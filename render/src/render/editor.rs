use crate::render::{
    TypeScale,
    blame::{self, BlamePaint, resolve_blame_colors},
    conflict_view::render_conflict_view,
    line_marks,
    paint::{dim_rgb, fitted_cells, floor_style, join_mark, style_rgb, write_cells, write_glyph},
    pixel_rows::{self, RowMetrics},
    review::{
        self, BufferNumbering, DIFF_TWO_COLUMN_MIN, DiffColumns, DiffDials, DiffLayout,
        render_diff_view,
    },
    undercurl::{UndercurlBatch, UnderlineKind},
};
use lsp_types::DiagnosticSeverity;
use ratatui::{
    buffer::{Buffer, Cell},
    layout::{Position, Rect},
    style::{Color, Modifier, Style},
    widgets::StatefulWidget,
};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, hash_map::DefaultHasher},
    fmt::Write,
    hash::{Hash, Hasher},
    mem,
    ops::Range,
    path::Path,
    sync::Arc,
};
use stoat_config::{LineNumbers, WrapMode};
use stoat_state::{
    app::Stoat,
    auto_reload::ReloadFlash,
    buffer::BufferId,
    diagnostic_spans::{
        DiagnosticPaintScratch, DiagnosticRowsCache, EolCursor, GutterSeverityCache, ResolvedDiag,
        build_diagnostic_span_cache, diagnostic_at_offset, line_start_diagnostics,
        row_severity_from_spans, severity_rank,
    },
    diff_map::{DiffHunkStatus, GutterMark},
    display_map::{
        BlockChunks, BlockRowKind, DisplayPoint, DisplaySnapshot, GutterNumbering, InlayKind,
        PaintVersion, PreviewPart, TabPoint, WRAP_MARK, display_width, tab_map,
    },
    editor_state::{EditorState, GutterGeometryCache, display_cell_to_offset},
    editor_view,
    kit::doc::token::TokenKind,
    line_marks::SignKind,
    multi_buffer::{LEAD_END, LIVE_LEAD_END},
    structured,
    theme::{Theme, TypeRole},
    theme_colors::{DiffMarkColors, RichGutterColors, SeverityColors},
};
pub(crate) use stoat_state::{diagnostic_spans::RowSeverity, theme_colors::ResolvedChrome};
use stoat_text::{Anchor, Point, Rope, cursor_offset};
use stoat_widgets::{
    ApcScene,
    bar::Bar,
    gutter::{self, Diagnostic, GitMark, Gutter, GutterLabel, GutterLine, GutterRow},
    icon::Icon,
    popover::Popover,
    text_run::{self, TextRun},
};
use stoatty_protocol::command::{IconKind, PopoverChrome, PopoverSpan};

/// Columns reserved on a pane's right edge for the minimap strip, matching the
/// width the terminal's GPU minimap pass paints there.
pub const MINIMAP_STRIP_COLS: u16 = 7;

/// Widest display row [`WrapMode::None`] produces, in columns.
///
/// Turning wrapping off asks for a display row per buffer line, which makes a
/// multi-megabyte line one row. A frame then walks the whole line to paint the
/// cells the pane shows, and the column of a cell past 65,535 does not fit the
/// coordinate the painter casts it to.
///
/// No pane is this wide, and no text pane scrolls sideways, so a row clips at
/// the pane edge well before this. Nothing a user sees in a pane changes, and
/// the rows the wrap layer builds stay bounded.
///
/// An input of one row that follows its cursor does reach this column. A longer
/// line goes on there in a row that opens with the Wrap Mark.
pub const MAX_UNWRAPPED_COLUMNS: u32 = 4096;

/// The wrap column of an editor that is not a pane.
///
/// [`WrapMode::None`] reads no column, and an editor whose wrap is toggled on
/// wraps at its own width.
const INPUT_WRAP_COLUMN: u32 = 80;

/// Sixteenths from a hidden-run row's left edge to its label.
///
/// The boards inset the label 64 px on a 9 px cell. Seven cells and two
/// sixteenths is the nearest the grid comes, and a plain terminal writes the
/// label seven cells in.
const HIDDEN_RUN_LABEL_COL: u16 = 114;

/// Sixteenths from a hidden-run row's left edge to its label where the row's
/// records still arrive.
///
/// The board insets that label 84 px on a 9 px cell, and a plain terminal
/// writes it nine cells in.
const LIVE_LABEL_COL: u16 = 149;

/// Sixteenths between the lead of a hidden-run label and the words after it,
/// the nearest the grid comes to the boards' 8 px on a 9 px cell.
const LEAD_GAP_COL: u16 = 14;

/// The column digits a `line:column` label column reserves at the least, so
/// a file of short lines keeps one width as its lines grow to 999 characters.
const MIN_COLUMN_DIGITS: u16 = 3;

/// Blank cells between a line's text and the diagnostic message after it.
///
/// The design sets the message 24 px past the text. At the 13 px face the
/// design draws with, three cells cover that distance.
pub(crate) const EOL_MESSAGE_GAP: u32 = 3;

/// Characters a diagnostic popover line holds before it clips.
const POPOVER_COLUMNS: usize = 56;

/// Narrowest pane, in columns, that still reserves a minimap strip.
///
/// At this width 100 text columns remain beside the 8-column strip. Anything
/// narrower is around half a screen or less, where the strip would crowd the
/// text, so those panes keep their full width instead.
///
/// The gates reading this measure slightly different widths. The per-pane gate
/// compares the width left after the gutter, while the Single-mode band
/// compares the whole window width and so runs a few columns looser. One
/// shared constant is worth that imprecision.
pub(super) const MINIMAP_MIN_PANE_COLS: u16 = 108;

/// The style of each part of a previewed value's text, each at the index
/// `part as usize`.
type PreviewStyles = [Style; PreviewPart::ALL.len()];

/// Paint an editor with none of a pane's decoration: no gutter, no diagnostics,
/// no minimap, no soft wrap.
///
/// For the editors that are not panes. Modal inputs, the dock, the finder
/// preview, and the rename and reword popups all paint their text this way.
///
/// The part of `inner` outside `buf` paints nothing. A popup keeps a row for
/// its input, and a low window can end above that row.
///
/// `chrome` is the frame's resolved theme colors. Passing them costs nothing
/// where a caller already holds a set, and resolving one is around thirty scope
/// lookups that a caller inside a frame has already paid for. `None` resolves a
/// fresh set, for a caller outside any frame.
pub fn render_editor(
    editor: &mut EditorState,
    inner: Rect,
    fallback_style: Style,
    theme: &Theme,
    chrome: Option<&ResolvedChrome>,
    buf: &mut Buffer,
    is_focused: bool,
) {
    let resolved;
    let chrome = match chrome {
        Some(chrome) => chrome,
        None => {
            resolved = resolve_chrome(theme);
            &resolved
        },
    };

    render_editor_with_overlay(
        editor,
        inner.intersection(buf.area),
        fallback_style,
        theme,
        chrome,
        buf,
        is_focused,
        false,
        LineNumbers::Off,
        false,
        None,
        None,
        None,
        None,
        true,
        None,
        0.0,
        // Not a pane, so it never paints the diff view the dials apply to.
        DiffDials::shipped(),
        WrapMode::None,
        INPUT_WRAP_COLUMN,
        0,
        &[],
        false,
        None,
        None,
        false,
    );
}

/// Paint `editor` as [`render_editor`] does into `row`, one row of cells that
/// keeps the cursor in view on a line longer than the row.
///
/// The row shows the cursor's line, from its start while the cursor fits. Past
/// that it shows the line from the first cell that leaves the cursor's own
/// inside, so the cursor stands at the right end. An unfocused editor draws no
/// cursor and shows the same part of the line.
///
/// A row that starts inside its line leaves [`EditorState::text_rect`] unset,
/// since the line's first cell lies off the screen. A huge line that waits for
/// its rewrap shows from its start while the cursor is more than [`u16::MAX`]
/// cells into it, which is past what a paint reaches.
pub(crate) fn render_editor_row(
    editor: &mut EditorState,
    row: Rect,
    fallback_style: Style,
    theme: &Theme,
    chrome: Option<&ResolvedChrome>,
    buf: &mut Buffer,
    is_focused: bool,
) {
    let row = row.intersection(buf.area);
    // The wrap decides where the cursor stands, so the width that the paint
    // sets is in force before the cursor is measured.
    editor.display_map.set_wrap_width(wrap_width_for(
        editor.wrap_override.unwrap_or(WrapMode::None),
        u32::from(row.width),
        INPUT_WRAP_COLUMN,
    ));
    let (cursor_row, end) = cursor_extent(editor);
    editor.scroll_row = cursor_row;

    let line = u16::try_from(end)
        .ok()
        .filter(|&end| end > row.width && !row.is_empty())
        .map(|end| Rect::new(0, 0, end, 1));
    let Some(line) = line else {
        render_editor(editor, row, fallback_style, theme, chrome, buf, is_focused);
        return;
    };

    // A style without a ground keeps the one of the cell it paints on, so the
    // text paints over the row's own cells.
    let mut cells = Buffer::empty(line);
    let shown = (line.width - row.width..line.width).zip(row.left()..row.right());
    for (at, x) in shown.clone() {
        mem::swap(&mut cells[(at, 0)], &mut buf[(x, row.y)]);
    }
    render_editor(
        editor,
        line,
        fallback_style,
        theme,
        chrome,
        &mut cells,
        is_focused,
    );
    for (at, x) in shown {
        mem::swap(&mut cells[(at, 0)], &mut buf[(x, row.y)]);
    }
    editor.text_rect = None;
}

/// The display row that the primary cursor of `editor` stands on, and the cells
/// of that row up to the end of the char that the cursor covers.
fn cursor_extent(editor: &mut EditorState) -> (u32, u32) {
    let snapshot = editor.display_map.snapshot();
    let buffer_snapshot = snapshot.buffer_snapshot();
    let rope = buffer_snapshot.rope();
    let sel = editor.selections.newest_anchor();
    let cursor = cursor_offset(
        rope,
        buffer_snapshot.resolve_anchor(&sel.tail()),
        buffer_snapshot.resolve_anchor(&sel.head()),
    );

    let display = snapshot.buffer_to_display(rope.offset_to_point(cursor));
    let covered = rope.chars_at(cursor).next().map_or(1, display_width);
    (display.row, display.column + covered.max(1))
}

/// Paint `editor` into `inner`, through its diff or conflict view when it shows
/// one.
///
/// `delegates_cursor` names whether the terminal draws the primary cursor over
/// this editor. With it and a live `scene`, the paint leaves the primary cell
/// to the terminal. Otherwise the paint draws the block itself.
///
/// The editor washes its buffer's entries of `reload_flashes` over the text
/// they changed, focused or not, under its selections and its cursor.
///
/// With `decorations_only` a diff view paints its rich gutter into `scene`
/// alone, for a page whose cells the terminal keeps. The other views ignore
/// the flag.
///
/// A changes view excerpt passes its entry of
/// [`step_origins`](stoat_state::diff_changes::step_origins) as `step_origin`.
/// Under relative numbering its diff view then numbers each row by the `j` or
/// `k` steps from the focused cursor across the whole stack, focused or not.
/// With no step origin, a focused diff view counts buffer lines from its
/// cursor line, and an unfocused one paints absolute numbers.
///
/// With `blame`, a plain editor shows the Blame Column left of its gutter,
/// when the pane has the room that [`blame::blame_cells`] asks for. The column
/// moves the text right, and `gutter_width` counts it.
///
/// With `cursor_line`, a focused plain editor fills every row of its cursor
/// line in `ui.cursorline`, from the pane's left edge to the text's right edge.
/// Under `line:column` numbering it fills the cursor's display row alone.
/// An editor that [`EditorState::data_chrome`] marks as showing a data file
/// fills it in `ui.cursorline.data` instead. A cell with a background of its
/// own keeps it, such as a selection wash, a search match, or an inlay hint.
#[allow(clippy::too_many_arguments)]
pub fn render_editor_with_overlay(
    editor: &mut EditorState,
    inner: Rect,
    fallback_style: Style,
    theme: &Theme,
    chrome: &ResolvedChrome,
    buf: &mut Buffer,
    is_focused: bool,
    minimap_enabled: bool,
    line_numbers: LineNumbers,
    insert_mode: bool,
    hover_cell: Option<(u16, u16)>,
    goto_word_labels: Option<&BTreeMap<String, (usize, usize)>>,
    diagnostic_info: Option<(&Path, &stoat_state::diagnostics::DiagnosticSet)>,
    mut scene: Option<&mut ApcScene>,
    delegates_cursor: bool,
    mut undercurls: Option<&mut UndercurlBatch>,
    dim: f32,
    dials: DiffDials,
    wrap: WrapMode,
    wrap_column: u32,
    scrolloff: u32,
    reload_flashes: &[ReloadFlash],
    decorations_only: bool,
    step_origin: Option<i64>,
    blame: Option<BlamePaint<'_>>,
    cursor_line: bool,
) {
    editor.viewport_rows = Some(inner.height as u32);
    editor.cursor_screen_cell = None;
    editor.ghost_cursor_cell = None;
    editor.minimap_rect = None;
    editor.text_rect = None;
    editor.fold_arrow_lane = None;
    editor.conflict_layout = None;
    editor.eol_cursor = None;

    if editor.diff_view {
        let inner = reserve_minimap_strip(editor, inner, minimap_enabled);
        let digits = review::diff_gutter_digits_for(editor);
        let rich = review::diff_rich_gutter_scale(scene.is_some(), theme, fallback_style);
        fit_diff_view(editor, inner, wrap, wrap_column, digits, rich);
        editor_view::apply_held_screen_row(editor, scrolloff);
        editor_view::keep_cursor_line(editor, scrolloff);
        editor_view::clamp_scroll_to_display(editor, scrolloff);
        editor_view::note_seat(editor);
        // A changes view excerpt counts the steps across its stack. Any other
        // diff view counts from the cursor line on the same condition the plain
        // gutter below counts from it.
        let numbering = match (
            line_numbers == LineNumbers::Relative && !insert_mode,
            step_origin,
        ) {
            (false, _) => BufferNumbering::Absolute,
            (true, Some(origin)) => BufferNumbering::FromSteps { origin },
            (true, None) if is_focused => editor_cursor_position(editor)
                .map_or(BufferNumbering::Absolute, |(line, _)| {
                    BufferNumbering::FromLine(line)
                }),
            (true, None) => BufferNumbering::Absolute,
        };
        render_diff_view(
            editor,
            inner,
            fallback_style,
            theme,
            buf,
            is_focused,
            goto_word_labels,
            scene,
            delegates_cursor,
            dials,
            numbering,
            reload_flashes,
            decorations_only,
        );
        return;
    }

    if editor.conflict_view.is_some() {
        let inner = reserve_minimap_strip(editor, inner, minimap_enabled);
        editor.display_map.set_wrap_width(None);
        // The terminal draws the cursor on the same condition the main editor
        // path delegates on.
        render_conflict_view(
            editor,
            inner,
            fallback_style,
            theme,
            buf,
            scene,
            delegates_cursor,
            scrolloff,
        );
        return;
    }

    // The gutter measurement and the wrap-width decision ask only buffer-level
    // questions, so they run off a buffer snapshot. A display snapshot taken
    // here would be wasted work, since set_wrap_width below invalidates it and
    // the one the gutter and text paint from re-syncs the wrap from scratch.
    let rich_number_scale = chrome
        .rich_gutter
        .as_ref()
        .filter(|_| scene.is_some())
        .map(|rich| rich.number_scale);
    let fold_lane = editor.has_data_folds();
    let (measured_gutter_w, arrow_lane) = if line_numbers != LineNumbers::Off {
        measure_line_gutter(editor, rich_number_scale, fold_lane)
    } else {
        let severity_column = match diagnostic_info {
            Some((path, set)) if !set.get(path).is_empty() => 1,
            _ => 0,
        };
        (severity_column, None)
    };

    let blame_w = blame
        .as_ref()
        .map_or(0, |_| blame::blame_cells(inner.width, measured_gutter_w));

    let after_gutter = inner
        .width
        .saturating_sub(measured_gutter_w)
        .saturating_sub(blame_w);
    let minimap_cols = if minimap_enabled && after_gutter >= MINIMAP_MIN_PANE_COLS {
        MINIMAP_STRIP_COLS
    } else {
        0
    };
    let text_width = after_gutter.saturating_sub(minimap_cols);
    // A per-editor ToggleWrap override wins over the frame's configured mode.
    editor.display_map.set_wrap_width(wrap_width_for(
        editor.wrap_override.unwrap_or(wrap),
        u32::from(text_width),
        wrap_column,
    ));
    editor_view::apply_held_screen_row(editor, scrolloff);
    editor_view::keep_cursor_line(editor, scrolloff);

    let snapshot = editor.display_map.snapshot();
    let visible_rows = inner.height as u32;
    let total_rows = snapshot.line_count();
    let end_row = (editor.scroll_row + visible_rows).min(total_rows);
    if end_row <= editor.scroll_row {
        return;
    }

    let empty_severity = RowSeverity::default();
    let (row_severity, severity_spans): (&RowSeverity, &[ResolvedDiag]) = match diagnostic_info {
        Some((path, set)) => {
            let version = set.version_for(path);
            let buffer_snapshot = snapshot.buffer_snapshot();
            let buffer_version = buffer_snapshot.version();
            let stale = match &editor.gutter_severity_cache {
                Some(cache) => cache.version != version || cache.buffer_version != buffer_version,
                None => true,
            };
            if stale {
                // The marks and the underline read the same resolution, so they
                // cannot disagree about where a diagnostic sits.
                build_diagnostic_span_cache(editor, set, path, buffer_snapshot);
                let spans: Arc<[ResolvedDiag]> = editor
                    .diagnostic_span_cache
                    .as_ref()
                    .map(|cache| cache.resolve_all(buffer_snapshot).into())
                    .unwrap_or_default();
                editor.gutter_severity_cache = Some(GutterSeverityCache {
                    version,
                    buffer_version,
                    map: Arc::new(row_severity_from_spans(&spans)),
                    spans,
                });
            }
            let cache = editor.gutter_severity_cache.as_ref().expect("set above");
            (&cache.map, &cache.spans)
        },
        None => (&empty_severity, &[]),
    };
    let severity = chrome.severity.clone();
    // The pane content area before the gutter inset below, used to resolve a
    // mouse hover cell back to a buffer offset for the diagnostic popover.
    let content_area = inner;

    // Relative numbering counts each line from the cursor's, and only for the
    // focused pane outside insert mode. Every other case paints absolute.
    // Resolved here so the digits track the cursor.
    let current_line =
        (line_numbers == LineNumbers::Relative && is_focused && !insert_mode).then(|| {
            let buffer_snapshot = snapshot.buffer_snapshot();
            let rope = buffer_snapshot.rope();
            let sel = editor.selections.newest_anchor();
            let cursor = cursor_offset(
                rope,
                buffer_snapshot.resolve_anchor(&sel.tail()),
                buffer_snapshot.resolve_anchor(&sel.head()),
            );
            let display = snapshot.buffer_to_display(rope.offset_to_point(cursor));
            snapshot.shown_lines_above(display.row)
        });
    let line_fill = match editor.data_chrome {
        true => chrome.data_cursor_line,
        false => chrome.cursor_line,
    };
    // The cursor line the paint fills and its fill, which the gutter's runs
    // composite over.
    let fill_line = line_fill
        .filter(|_| cursor_line && is_focused)
        .and_then(|fill| CursorLine::of(editor, &snapshot).map(|cursor| (cursor, fill)));

    let severity_version = diagnostic_info.map_or(0, |(path, set)| set.version_for(path));

    let gutter_area = Rect {
        x: inner.x + blame_w,
        width: inner.width - blame_w,
        ..inner
    };
    if let Some(paint) = blame.as_ref().filter(|_| blame_w > 0) {
        let colors = match chrome.gutter_bg {
            Some(bg) => paint.colors.dim(bg, dim),
            None => paint.colors.clone(),
        };
        let (folded, _) =
            gutter_geometry(&snapshot, editor.scroll_row, end_row - editor.scroll_row);
        blame::paint_blame_column(
            paint.lines.as_ref(),
            &folded,
            Rect {
                width: blame_w,
                ..inner
            },
            &colors,
            buf,
            scene.as_deref_mut(),
        );
    }

    let gutter_w = if line_numbers != LineNumbers::Off {
        let signs =
            line_marks::sign_rows(&editor.mark_layers(), &snapshot, editor.scroll_row..end_row);
        draw_line_number_gutter(
            &snapshot,
            editor.scroll_row,
            gutter_area,
            end_row,
            (row_severity, severity_spans),
            theme,
            chrome,
            current_line,
            fill_line,
            &editor.line_fills,
            severity_version,
            fold_lane,
            &signs,
            &mut editor.gutter_geometry_cache,
            scene.as_deref_mut(),
            buf,
            dim,
        )
    } else if row_severity.is_empty() {
        0
    } else {
        let rows = diagnostic_rows(
            &snapshot,
            row_severity,
            editor.scroll_row,
            gutter_area,
            end_row,
            severity_version,
            &mut editor.diagnostic_rows_cache,
        );
        let column = Rect {
            width: 1,
            ..gutter_area
        };
        paint_severity_column(
            rows,
            column,
            severity.as_ref(),
            gutter_background(theme, fallback_style),
            dim,
            theme,
            buf,
            scene.as_deref_mut(),
        );
        1
    };

    // The wrap width stamped above subtracted `measured_gutter_w` from the pane;
    // the painted gutter must reserve exactly that so the text rect and the wrap
    // width agree.
    debug_assert_eq!(
        gutter_w, measured_gutter_w,
        "painted gutter width matches the measured width the wrap used",
    );

    // Inset the text rect by the column and the gutter, and record the width so
    // click-to-offset subtracts the same shift. Written after the
    // `row_severity` borrow ends.
    //
    // The paints below run up to the rect's right edge. In a pane narrower than
    // its gutter the rect is empty, and it ends where the pane does.
    let text_inset = (blame_w + gutter_w).min(inner.width);
    let inner = Rect {
        x: inner.x + text_inset,
        y: inner.y,
        width: inner.width.saturating_sub(text_inset),
        height: inner.height,
    };
    editor.gutter_width = text_inset;
    editor.fold_arrow_lane = arrow_lane.map(|lane| {
        let gutter_left = u32::from(blame_w) * 16;
        gutter_left + lane.start..gutter_left + lane.end
    });

    let inner = reserve_minimap_strip(editor, inner, minimap_enabled);
    editor.text_rect = Some(inner);

    let right = inner.x + inner.width;
    let bottom = inner.y + inner.height;

    let mut chips = Vec::new();
    paint_chunk_rows(
        snapshot.highlighted_chunks_cached(
            editor.scroll_row..end_row,
            &mut editor.highlight_endpoint_cache,
        ),
        inner.x,
        right,
        inner.y,
        bottom,
        fallback_style,
        fallback_style.patch(theme.get(stoat_state::theme::scope::UI_VIRTUAL_INLAY)),
        fallback_style.patch(wrap_mark_style(theme)),
        fallback_style.patch(chip_style(theme)),
        &mut chips,
        &value_preview_styles(theme).map(|style| fallback_style.patch(style)),
        buf,
    );
    let pixels = scene
        .as_deref_mut()
        .and_then(|scene| pixel_rows::row_metrics_of(theme, scene).map(|metrics| (metrics, scene)));
    paint_fold_chips(&chips, fallback_style, dim, theme, buf, pixels);
    paint_hidden_run_rows(
        &snapshot,
        editor.scroll_row,
        end_row,
        Rect {
            x: content_area.x,
            width: right.saturating_sub(content_area.x).min(content_area.width),
            ..inner
        },
        theme,
        dim,
        fallback_style,
        buf,
        scene.as_deref_mut(),
    );

    let buffer_snapshot = snapshot.buffer_snapshot();
    let visible = visible_byte_ranges(&snapshot, editor.scroll_row, end_row);

    if let Some((path, set)) = diagnostic_info {
        let rope = buffer_snapshot.rope();
        build_diagnostic_span_cache(editor, set, path, buffer_snapshot);
        // The cache and the scratch are disjoint fields, so the paint borrows one
        // of each rather than the editor twice.
        let EditorState {
            diagnostic_span_cache,
            diagnostic_paint_scratch,
            scroll_row,
            ..
        } = editor;
        if let Some(cache) = diagnostic_span_cache.as_ref() {
            for range in &visible {
                paint_diagnostic_spans(
                    cache.resolve_overlapping(range, buffer_snapshot),
                    diagnostic_paint_scratch,
                    range.clone(),
                    rope,
                    &snapshot,
                    theme,
                    fallback_style,
                    *scroll_row,
                    end_row,
                    inner,
                    right,
                    bottom,
                    buf,
                    undercurls.as_deref_mut(),
                    severity.as_ref(),
                    dim,
                );
            }
        }
    }

    let layers = editor.mark_layers();
    let grounds = line_marks::paint_grounds(
        editor.marks.as_deref(),
        &layers,
        &snapshot,
        inner,
        editor.scroll_row..end_row,
        theme,
        buf,
    );
    let by_display_row = snapshot.gutter_numbering() == GutterNumbering::LineColumn;
    let notes = line_marks::notes_in_view(
        editor.marks.as_deref(),
        &layers,
        &editor.list_tails,
        is_focused
            .then(|| structured::cursor_note(editor))
            .flatten(),
        editor.sort_target,
        &snapshot,
        editor.scroll_row..end_row,
    );
    line_marks::paint_notes(
        &notes,
        by_display_row,
        &snapshot,
        inner,
        editor.scroll_row,
        end_row,
        fallback_style,
        dim,
        theme,
        buf,
        scene.as_deref_mut().and_then(|scene| {
            pixel_rows::row_metrics_of(theme, scene).map(|metrics| (metrics, scene))
        }),
    );
    if let Some(marks) = editor.marks.as_deref() {
        line_marks::paint_guides(
            marks,
            &snapshot,
            inner,
            editor.scroll_row,
            end_row,
            fallback_style,
            dim,
            theme,
            buf,
            scene.as_deref_mut().and_then(|scene| {
                pixel_rows::row_metrics_of(theme, scene).map(|metrics| (metrics, scene))
            }),
        );
    }
    let noted = line_marks::noted_lines(&notes, by_display_row, &snapshot);

    paint_reload_flash(
        reload_flashes,
        editor.buffer_id,
        &snapshot,
        inner,
        editor.scroll_row,
        end_row,
        &visible,
        theme,
        fallback_style,
        buf,
    );

    if is_focused {
        // With a scene and `delegates_cursor` the terminal draws the primary cursor,
        // so the pass records its cell and leaves it unpainted. Otherwise nothing
        // downstream draws it, as in an input view, a dock, or a pane under an open
        // prompt, so the pass paints it.
        paint_selections(
            editor,
            &snapshot,
            inner,
            end_row,
            &visible,
            theme,
            buf,
            scene.is_some() && delegates_cursor,
        );
    }

    let body = gutter_background(theme, fallback_style);
    let filled = fill_line.map(|(cursor, fill)| (cursor.rows(&snapshot), style_rgb(Some(fill))));
    let scroll_row = editor.scroll_row;
    line_marks::paint_ground_corners(
        &grounds,
        |y| match &filled {
            Some((rows, fill)) if rows.contains(&(scroll_row + u32::from(y - inner.y))) => {
                Some(dim_rgb((*fill)?, body?, dim))
            },
            _ => body,
        },
        buf,
        scene.as_deref_mut().and_then(|scene| {
            pixel_rows::row_metrics_of(theme, scene).map(|metrics| (metrics, scene))
        }),
    );

    if !is_focused {
        return;
    }

    if let Some((cursor, fill)) = fill_line {
        let rows = cursor.rows(&snapshot);
        let shown = rows.start.max(editor.scroll_row)..rows.end.min(end_row);
        let top = |row: u32| content_area.y + (row - editor.scroll_row) as u16;
        fill_cursor_line(
            buf,
            content_area.x..right,
            top(shown.start)..top(shown.end.max(shown.start)),
            pane_body(theme, fallback_style),
            fill,
        );
    }

    if let Some((path, set)) = diagnostic_info {
        let rope = buffer_snapshot.rope();
        build_diagnostic_span_cache(editor, set, path, buffer_snapshot);
        let sel = editor.selections.newest_anchor();
        let tail_off = buffer_snapshot.resolve_anchor(&sel.tail());
        let head_off = buffer_snapshot.resolve_anchor(&sel.head());
        let cursor = cursor_offset(rope, tail_off, head_off);
        let (cursor_diag, hover_diag) = match editor.diagnostic_span_cache.as_ref() {
            Some(cache) => {
                let hover = hover_cell.and_then(|(hx, hy)| {
                    let col = hx.checked_sub(content_area.x)?;
                    let row = hy.checked_sub(content_area.y)?;
                    if col >= content_area.width || row >= content_area.height {
                        return None;
                    }
                    let offset =
                        display_cell_to_offset(&snapshot, editor.scroll_row, text_inset, col, row)?;
                    diagnostic_at_offset(cache, offset, buffer_snapshot)
                });
                (diagnostic_at_offset(cache, cursor, buffer_snapshot), hover)
            },
            None => (None, None),
        };

        // The mouse hover wins over the cursor when both land in a span. The
        // popover needs a scene plus the severity and background colors resolved
        // to RGB, and its presence suppresses the same diagnostic's redundant
        // EOL message. A blamed pane's Blame Card claims the row under the
        // cursor's line, so there the cursor's diagnostic opens no popover.
        let mut suppress = None;
        if let Some(found) = hover_diag.or(cursor_diag.filter(|_| blame.is_none())) {
            let bg = style_rgb(fallback_style.bg.or_else(|| {
                theme
                    .try_get(stoat_state::theme::scope::UI_BACKGROUND)
                    .and_then(|style| style.bg)
            }));
            if let (Some(scene), Some(colors), Some(bg)) = (scene, severity.as_ref(), bg) {
                let diag = &set.get(path)[found.index];
                let sev = diag.severity.unwrap_or(DiagnosticSeverity::ERROR);
                // The span the query resolved, rather than the offset re-derived
                // from this diagnostic's raw character column under its server's
                // encoding.
                let display = snapshot.buffer_to_display(rope.offset_to_point(found.start));
                let rel_col = display.column.min(u32::from(content_area.width)) as u16;
                let rel_row = display
                    .row
                    .saturating_sub(editor.scroll_row)
                    .min(u32::from(content_area.height)) as u16;
                let anchor_col = content_area
                    .x
                    .saturating_add(text_inset)
                    .saturating_add(rel_col);
                let anchor_row = content_area.y.saturating_add(rel_row);
                if render_diagnostic_popover(
                    scene,
                    buf,
                    diag,
                    &popover_colors(theme, severity_color(sev, colors), bg),
                    anchor_col,
                    anchor_row,
                    content_area,
                    editor.cursor_screen_cell,
                ) {
                    suppress = Some(found.index);
                }
            }
        }

        if let (Some(cache), Some(gutter_cache)) = (
            editor.diagnostic_span_cache.as_mut(),
            editor.gutter_severity_cache.as_ref(),
        ) {
            let line = rope.offset_to_point(cursor).row;
            let eol = EolCursor {
                line,
                readout: cache.cursor_line_diagnostic(line, buffer_snapshot),
                suppress,
            };
            editor.eol_cursor = Some(eol);
            paint_line_diagnostics(
                &gutter_cache.spans,
                &cache.messages,
                eol,
                &noted,
                theme,
                &snapshot,
                editor.scroll_row,
                end_row,
                inner,
                right,
                buf,
            );
        }
    }

    if let Some(labels) = goto_word_labels {
        paint_goto_word_labels(
            labels,
            &snapshot,
            inner,
            editor.scroll_row,
            end_row,
            fallback_style,
            buf,
        );
    }
}

/// Fills each cell of `rows` across `columns` that shows the editor surface
/// `body` with `fill`.
///
/// A cell that carries a background of its own keeps it, so a selection wash,
/// a search match, an inlay hint, and the Blame Column stay as they paint.
fn fill_cursor_line(
    buf: &mut Buffer,
    columns: Range<u16>,
    rows: Range<u16>,
    body: Color,
    fill: Color,
) {
    for y in rows {
        for x in columns.clone() {
            let cell = &mut buf[(x, y)];
            if cell.bg == body {
                cell.set_bg(fill);
            }
        }
    }
}

/// The background an editor's text cells take where nothing marks them, the
/// pane's own before the theme's.
///
/// [`fill_cursor_line`] fills the cells that show it, and so do the bars of a
/// pooled page, so a cell cleared to it takes the cursor line's fill as the
/// text around it does.
pub(crate) fn pane_body(theme: &Theme, pane: Style) -> Color {
    pane.bg
        .or_else(|| {
            theme
                .try_get(stoat_state::theme::scope::UI_BACKGROUND)
                .and_then(|style| style.bg)
        })
        .unwrap_or(Color::Reset)
}

/// Settle the display settings a diff-view editor takes from the width of
/// `inner`, so the rows a caller measures before the paint are the rows it
/// paints.
///
/// Both columns wrap at the narrower one, so a mirrored segment always fits
/// the side that shows it. A width that fits two columns pairs each modified
/// line with the base line it replaced, on one row.
///
/// `digits` and `rich`, the rich gutter's number scale or `None` for a cell
/// gutter, size the gutters, as the paint that follows sizes them.
pub(crate) fn fit_diff_view(
    editor: &mut EditorState,
    inner: Rect,
    wrap: WrapMode,
    wrap_column: u32,
    digits: u16,
    rich: Option<u16>,
) {
    let cols = DiffColumns::compute(inner, DiffLayout::diff_view(digits, rich));
    let text_width = cols.left_content_w.min(cols.right_content_w) as u32;
    editor.display_map.set_wrap_width(wrap_width_for(
        editor.wrap_override.unwrap_or(wrap),
        text_width,
        wrap_column,
    ));
    editor
        .display_map
        .set_pair_modified_hunks(inner.width >= DIFF_TWO_COLUMN_MIN);
}

/// Reserve the right-edge minimap strip out of `inner`, and return the rect
/// the text keeps.
///
/// The strip's screen rect lands on [`EditorState::minimap_rect`] for pointer
/// mapping.
fn reserve_minimap_strip(editor: &mut EditorState, inner: Rect, minimap_enabled: bool) -> Rect {
    let (inner, strip) = split_minimap_strip(inner, minimap_enabled);
    editor.minimap_rect = strip;
    inner
}

/// Split `inner` into the rect the pane's content keeps and the right-edge
/// minimap strip, [`MINIMAP_STRIP_COLS`] wide.
///
/// The reserved cells stay blank, so the terminal's GPU minimap pass owns
/// them. A pane narrower than [`MINIMAP_MIN_PANE_COLS`], or one with the
/// minimap off, keeps all of `inner` and reserves no strip.
pub(crate) fn split_minimap_strip(inner: Rect, minimap_enabled: bool) -> (Rect, Option<Rect>) {
    if !minimap_enabled || inner.width < MINIMAP_MIN_PANE_COLS {
        return (inner, None);
    }
    let strip = Rect {
        x: inner.x + inner.width - MINIMAP_STRIP_COLS,
        y: inner.y,
        width: MINIMAP_STRIP_COLS,
        height: inner.height,
    };
    let content = Rect {
        width: inner.width - MINIMAP_STRIP_COLS,
        ..inner
    };
    (content, Some(strip))
}

/// Paint every selection of `editor` that reaches the display rows
/// `scroll_row..end_row` into `inner`.
///
/// Each selection's range washes in `ui.selection.editor`, and each cursor draws
/// as a block over the whole character it covers. A foreground too close to the
/// wash to read lifts to the floor per [`floor_style`].
///
/// `visible` holds the bytes of those rows, as [`visible_byte_ranges`] answers
/// them. A selection washes its part of each range and none of the text it
/// spans on a hidden row, and a cursor draws only where a range holds it.
///
/// With `delegates_cursor` the terminal draws the primary cursor, so its cell
/// goes into [`EditorState::cursor_screen_cell`] and the pass paints no block
/// there. Without it, or with the primary cursor off the rows,
/// `cursor_screen_cell` ends `None`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_selections(
    editor: &mut EditorState,
    snapshot: &DisplaySnapshot,
    inner: Rect,
    end_row: u32,
    visible: &[Range<usize>],
    theme: &Theme,
    buf: &mut Buffer,
    delegates_cursor: bool,
) {
    let right = inner.x + inner.width;
    let bottom = inner.y + inner.height;
    let buffer_snapshot = snapshot.buffer_snapshot();

    let selection_style = theme.get(stoat_state::theme::scope::UI_SELECTION_EDITOR);
    let wash = style_rgb(selection_style.bg);
    let cursor_style = theme.cursor_style();
    let primary_id = editor.selections.newest_anchor().id;
    let mut primary_cell: Option<(u16, u16)> = None;
    let rope = buffer_snapshot.rope();

    // Where the cursor cells this frame draws land, filled by the pass below.
    // The character each one covers is read afterwards, since only these few
    // are wanted and reading them all would cost more than it saves.
    //
    // Deferring them also puts every cursor on top of every selection range
    // rather than only its own. Selections are disjoint, so the two orders
    // differ solely where a fold collapses two of them onto the same cells, and
    // there a visible cursor is the better of the two answers.
    let mut cursor_cells: Vec<(usize, u16, u16)> = Vec::new();

    for range in visible {
        // The selections that can reach this range. `disjoint` is start-sorted
        // and non-overlapping, so ends ascend with starts and both bounds are
        // monotone over it. Every selection outside this window paints nothing
        // here and has no cursor here to draw, which a set far longer than the
        // screen is mostly made of.
        //
        // The bounds touch rather than exclude, since a zero-width selection
        // sitting on either edge still has a cursor there. That over-includes by
        // at most one selection per side, and an over-included one costs the
        // same display conversion every selection used to pay.
        let visible_selections = {
            let all = editor.selections.all_anchors();
            let first =
                all.partition_point(|sel| buffer_snapshot.resolve_anchor(&sel.end) < range.start);
            let last =
                all.partition_point(|sel| buffer_snapshot.resolve_anchor(&sel.start) <= range.end);
            &all[first..last.max(first)]
        };

        // Every endpoint in one walk. Per-anchor resolution descends the
        // fragment tree from the root, so a few hundred cursors would otherwise
        // cost a thousand descents on every frame painted.
        let endpoints = {
            let anchors: Vec<Anchor> = visible_selections
                .iter()
                .flat_map(|sel| [sel.start, sel.end, sel.tail(), sel.head()])
                .collect();
            buffer_snapshot.resolve_anchors_batch(&anchors)
        };
        // The block-cursor cell of every selection, and its buffer point, each
        // in one walk for the same reason the anchors above are resolved in one.
        let cursors = {
            let pairs: Vec<(usize, usize)> = endpoints
                .as_chunks::<4>()
                .0
                .iter()
                .map(|ends| (ends[2], ends[3]))
                .collect();
            stoat_text::cursor_offsets(rope, &pairs)
        };
        let cursor_points = rope.offsets_to_points_batch(&cursors);

        for ((selection, ends), (&cursor, &cursor_point)) in visible_selections
            .iter()
            .zip(endpoints.as_chunks::<4>().0.iter())
            .zip(cursors.iter().zip(cursor_points.iter()))
        {
            let &[start_offset, end_offset, _, _] = ends;

            let lo = start_offset.max(range.start);
            let hi = end_offset.min(range.end);
            if lo < hi {
                paint_offset_range(
                    rope,
                    snapshot,
                    lo..hi,
                    Some(cursor),
                    &mut |_, _, cell| {
                        cell.set_style(selection_style);
                        if let Some(bg) = wash {
                            cell.set_style(floor_style(cell.style(), bg));
                        }
                    },
                    editor.scroll_row,
                    end_row,
                    inner,
                    right,
                    bottom,
                    buf,
                    None,
                );
            }

            // Within one range display rows rise with buffer offsets, a fold
            // hiding bytes without reordering them, so a cursor outside the
            // range's bytes is on none of the rows it draws. Answering that here
            // is what keeps the descent below off the cursors no frame can show.
            if !cursor_reaches_viewport(cursor, range, rope.len()) {
                continue;
            }

            let display = snapshot.buffer_to_display(cursor_point);
            if let Some((x, y)) = screen_cell(display, editor.scroll_row, end_row, inner) {
                if delegates_cursor && selection.id == primary_id {
                    primary_cell = Some((x, y));
                } else {
                    cursor_cells.push((cursor, x, y));
                }
            }
        }
    }

    let covered = rope.chars_at_batch(&cursor_cells.iter().map(|&(o, _, _)| o).collect::<Vec<_>>());
    for (&(_, x, y), covered) in cursor_cells.iter().zip(covered) {
        let cell = &mut buf[(x, y)];
        let existing_char = cell.symbol().chars().next().unwrap_or(' ');
        let char_to_paint = if existing_char == '\0' {
            ' '
        } else {
            existing_char
        };
        cell.set_char(char_to_paint);
        cell.set_style(cursor_style);
        // A block cursor covers the character it sits on, so a wide one takes
        // both of its columns rather than reading as half covered. The trailing
        // column carries no character of its own, so only its style changes.
        let width = covered.map_or(1, display_width);
        for extra in 1..width as u16 {
            if x + extra < right {
                buf[(x + extra, y)].set_style(cursor_style);
            }
        }
    }

    editor.cursor_screen_cell = primary_cell;
}

/// Wash the text each of `buffer`'s reload flashes changed, on the display rows
/// `scroll_row..end_row` of `inner`.
///
/// Each cell's background blends toward the theme's `diff.modified` color by
/// the flash's [`ReloadFlash::strength`], so the wash fades as the flash ages
/// and leaves the cell as it was once the fade ends. A cell with no background
/// of its own blends against `fallback_style`'s. A theme whose modified color is
/// not RGB, or a cell with no RGB background to blend against, takes no wash.
///
/// `visible` holds the bytes of the rows, as [`visible_byte_ranges`] answers
/// them. A span washes its part of each range and none of the text it changed
/// on a hidden row.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_reload_flash(
    flashes: &[ReloadFlash],
    buffer: BufferId,
    snapshot: &DisplaySnapshot,
    inner: Rect,
    scroll_row: u32,
    end_row: u32,
    visible: &[Range<usize>],
    theme: &Theme,
    fallback_style: Style,
    buf: &mut Buffer,
) {
    let Some(flash_rgb) = style_rgb(theme.get(stoat_state::theme::scope::DIFF_MODIFIED).fg) else {
        return;
    };
    let editor_bg = style_rgb(fallback_style.bg);
    let right = inner.x + inner.width;
    let bottom = inner.y + inner.height;
    let buffer_snapshot = snapshot.buffer_snapshot();
    let rope = buffer_snapshot.rope();

    for flash in flashes.iter().filter(|flash| flash.buffer == buffer) {
        let keep = 1.0 - flash.strength();
        let ends = {
            let anchors: Vec<Anchor> = flash
                .spans
                .iter()
                .flat_map(|&(start, end)| [start, end])
                .collect();
            buffer_snapshot.resolve_anchors_batch(&anchors)
        };
        for &[start, end] in ends.as_chunks::<2>().0 {
            for range in visible {
                let lo = start.max(range.start);
                let hi = end.min(range.end);
                if lo >= hi {
                    continue;
                }
                paint_offset_range(
                    rope,
                    snapshot,
                    lo..hi,
                    None,
                    &mut |_, _, cell| {
                        if let Some(bg) = style_rgb(cell.style().bg).or(editor_bg) {
                            let [r, g, b] = dim_rgb(flash_rgb, bg, keep);
                            cell.set_bg(Color::Rgb(r, g, b));
                        }
                    },
                    scroll_row,
                    end_row,
                    inner,
                    right,
                    bottom,
                    buf,
                    None,
                );
            }
        }
    }
}

/// The screen cell of display point `display` in an editor painted from display
/// row `scroll_row` into `text`, or `None` off the rows `scroll_row..end_row` or
/// off `text`.
///
/// [`paint_selections`] places its cursors by this, and a changes view that
/// replays its last paint places the recorded cursor by it, so the two land on
/// one cell.
pub(crate) fn screen_cell(
    display: DisplayPoint,
    scroll_row: u32,
    end_row: u32,
    text: Rect,
) -> Option<(u16, u16)> {
    if display.row < scroll_row || display.row >= end_row {
        return None;
    }
    let y = text.y + (display.row - scroll_row) as u16;
    let x = text.x + display.column as u16;
    (x < text.x + text.width && y < text.y + text.height).then_some((x, y))
}

/// Draw each goto-word label over the start of the word it names, for the
/// words on the display rows `scroll_row..end_row` of `inner`.
///
/// A label paints in `fallback_style`, reversed and bold, and stops at the right
/// edge of `inner`.
pub(crate) fn paint_goto_word_labels(
    labels: &BTreeMap<String, (usize, usize)>,
    snapshot: &DisplaySnapshot,
    inner: Rect,
    scroll_row: u32,
    end_row: u32,
    fallback_style: Style,
    buf: &mut Buffer,
) {
    let right = inner.x + inner.width;
    let bottom = inner.y + inner.height;
    let buffer_snapshot = snapshot.buffer_snapshot();

    let label_style = fallback_style.add_modifier(Modifier::REVERSED | Modifier::BOLD);
    // Drawn at the word's start, which is where the user reads the label
    // against the word it names.
    for (label, &(start, _)) in labels {
        let rope = buffer_snapshot.rope();
        if start > rope.len() {
            continue;
        }
        let point = rope.offset_to_point(start);
        let display = snapshot.buffer_to_display(point);
        if display.row < scroll_row || display.row >= end_row {
            continue;
        }
        let y = inner.y + (display.row - scroll_row) as u16;
        for (i, ch) in label.chars().enumerate() {
            let x = inner.x + display.column as u16 + i as u16;
            if x >= right || y >= bottom {
                break;
            }
            buf[(x, y)].set_char(ch).set_style(label_style);
        }
    }
}

/// The wrap width `mode` gives a text area `text_width` columns wide.
///
/// [`WrapMode::EditorWidth`] leaves the last column of the area free. A row
/// that the wrap fills puts its newline cell one column past its text, and the
/// end-of-line caret shows on that cell. [`WrapMode::Bounded`] does the same,
/// and caps the width at `wrap_column`. [`WrapMode::None`] still answers a
/// width, [`MAX_UNWRAPPED_COLUMNS`], which keeps a huge line's rows bounded.
fn wrap_width_for(mode: WrapMode, text_width: u32, wrap_column: u32) -> Option<u32> {
    let width = text_width.saturating_sub(1).max(1);
    match mode {
        WrapMode::None => Some(MAX_UNWRAPPED_COLUMNS),
        WrapMode::EditorWidth => Some(width),
        WrapMode::Bounded => Some(width.min(wrap_column)),
    }
}

/// A fold placeholder that [`paint_chunk_rows`] painted whole, as the cells
/// its text took.
///
/// [`paint_fold_chips`] draws the chip over these cells.
pub(crate) struct ChipSpot {
    /// The column of the placeholder's first cell.
    x: u16,
    y: u16,
    /// The cells the placeholder's text takes.
    cells: u16,
    /// The placeholder's text, with the spaces around its label.
    text: String,
}

/// Paint `chunks` into `buf` as rows of cells, from `left`, `top` up to but
/// not including `right` and `bottom`.
///
/// The live editor and a pooled smooth-scroll page both paint their text
/// through this, so a glide and the grid it settles onto agree cell for cell.
/// They differ only in what they hand over, which is why the chunk iterator,
/// the inlay, wrap, chip, and preview styles, and the geometry all arrive as
/// arguments.
///
/// `left` is both the first column and the column a newline returns to, so a
/// caller reserving a gutter passes the column just past it.
///
/// An inlay takes `inlay_style`, except a [`InlayKind::Layout`] inlay, whose
/// blanks take `fallback_style` as the text around them does.
///
/// A fold placeholder takes `chip_style`. One that fits whole before `right`
/// also lands in `chips`, which [`paint_fold_chips`] draws over. One that the
/// edge cuts keeps the chip's colors in its cells alone.
///
/// A chunk of a value preview's placeholder draws the value a `set` will
/// write, so it lands in no spot. It takes the style of its
/// [`PreviewPart`] from `preview`.
// Twelve arguments, because the geometry is four independent columns and rows
// rather than a Rect. `left` is the newline reset column, which a region's own
// left edge is not once a gutter is reserved.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_chunk_rows(
    chunks: BlockChunks<'_>,
    left: u16,
    right: u16,
    top: u16,
    bottom: u16,
    fallback_style: Style,
    inlay_style: Style,
    wrap_style: Style,
    chip_style: Style,
    chips: &mut Vec<ChipSpot>,
    preview: &PreviewStyles,
    buf: &mut Buffer,
) {
    let mut x = left;
    let mut y = top;
    // Cell holding the character a combining mark would attach to. It
    // cannot be derived from `x` once that has advanced, since how far back
    // the base sits depends on how wide it was.
    //
    // Cleared at a row's start, where a mark has nothing before it to join,
    // and at a base that the right edge leaves out, whose marks would
    // otherwise join the last one that fit.
    let mut base_cell: Option<u16> = None;
    'chunks: for chunk in chunks {
        let style = if chunk.is_wrap_mark {
            wrap_style
        } else if chunk.inlay_kind == Some(InlayKind::Layout) {
            fallback_style
        } else if chunk.is_inlay {
            inlay_style
        } else if let Some(part) = chunk.preview {
            preview[part as usize]
        } else if chunk.renderer.is_some() {
            chip_style
        } else {
            chunk
                .highlight_style
                .as_ref()
                .map(|hs| hs.to_ratatui_style())
                .unwrap_or(fallback_style)
        };

        if chunk.renderer.is_some() && chunk.preview.is_none() {
            let cells: u32 = chunk.text.chars().map(display_width).sum();
            if cells > 0 && u32::from(x) + cells <= u32::from(right) {
                chips.push(ChipSpot {
                    x,
                    y,
                    cells: cells as u16,
                    text: chunk.text.to_string(),
                });
            }
        }

        let mut rest: &str = &chunk.text;
        while let Some(ch) = rest.chars().next() {
            rest = &rest[ch.len_utf8()..];
            if ch == '\n' {
                y += 1;
                x = left;
                base_cell = None;
                if y >= bottom {
                    break 'chunks;
                }
                continue;
            }
            let w = display_width(ch) as u16;
            // A mark joins the cell its base went into rather than being
            // dropped, which would leave the screen saying something the
            // buffer does not.
            if w == 0 {
                if let Some(base) = base_cell {
                    join_mark(buf, base, y, ch);
                }
                continue;
            }
            // `x` only grows within a line and only resets on a newline, so
            // once it reaches the right edge no glyph on the rest of the line
            // can paint. Jump straight to the newline rather than stepping
            // an over-wide line's remainder every frame. A chunk holding no
            // newline ends here, and the line's next chunk repeats the check.
            if x >= right {
                base_cell = None;
                match memchr::memchr(b'\n', rest.as_bytes()) {
                    Some(nl) => rest = &rest[nl..],
                    None => break,
                }
                continue;
            }
            if x + w <= right {
                write_glyph(buf, x, y, ch, w, style);
                base_cell = Some(x);
            } else {
                base_cell = None;
            }
            x += w;
        }
    }
}

/// Draw the chip of each fold placeholder in `spots` as a bar and a run, at
/// the board's px under a terminal that reads pixel rows.
///
/// The bar is 14 px tall with a 4 px radius, and it stands 2 px under its
/// row's top and 4 px into its first cell. It is as wide as the label's
/// advance at the small type plus 10 px, and the label, the placeholder's text
/// less its spaces, runs 5 px inside it. The cell grid holds the chip at the
/// left of the cells its text reserves, so part of them stays blank after it.
///
/// The cells under a chip clear to the body of `pane`, so the cursor line
/// fills them as it fills the text. The bar and the run fade toward that body
/// by `dim`, as the pane's cells fade.
///
/// Without `pixels`, or under a chip color that is not RGB, the placeholders
/// keep the chip's colors that [`paint_chunk_rows`] gave their cells.
pub(crate) fn paint_fold_chips(
    spots: &[ChipSpot],
    pane: Style,
    dim: f32,
    theme: &Theme,
    buf: &mut Buffer,
    pixels: Option<(RowMetrics, &mut ApcScene)>,
) {
    let Some((metrics, scene)) = pixels.filter(|_| !spots.is_empty()) else {
        return;
    };
    let chip = chip_style(theme);
    let (Some(fg), Some(bg)) = (style_rgb(chip.fg), style_rgb(chip.bg)) else {
        return;
    };

    let body = pane_body(theme, pane);
    let ground = gutter_background(theme, pane);
    let fade = |color: [u8; 3]| match ground {
        Some(bg) if dim > 0.0 => dim_rgb(color, bg, dim),
        _ => color,
    };
    let scale = theme.type_scale(TypeRole::Small);
    let blank = pane.bg(body);
    for spot in spots {
        let row = Rect::new(spot.x, spot.y, spot.cells, 1);
        for x in row.left()..row.right() {
            let cell = &mut buf[(x, row.y)];
            cell.reset();
            cell.set_style(blank);
        }

        let label = spot.text.trim();
        let advance = text_run::advance_sixteenths(label.chars().count(), scale);
        Bar {
            x: metrics.cols(4) as i16,
            y: metrics.rows16(2) as i16,
            width: advance.saturating_add(metrics.cols(10)),
            height: metrics.rows16(14),
            color: fade(bg),
            radius: 4,
            corners: 0,
        }
        .render(row, buf, scene);
        TextRun {
            col: metrics.cols(9) as i16,
            row: 0,
            scale,
            color: fade(fg),
            bg: None,
            bold: false,
            italic: false,
            text: label,
            follow: 0,
            anchor: None,
        }
        .render(row, buf, scene);
    }
}

/// The style a continuation row's Wrap Mark paints with.
///
/// A theme that gives `ui.virtual.wrap` no foreground paints the mark in
/// `ui.text.disabled`. Every theme draws the mark, because the mark is how a
/// reader tells a continuation row from a new line.
pub fn wrap_mark_style(theme: &Theme) -> Style {
    let style = theme.get(stoat_state::theme::scope::UI_VIRTUAL_WRAP);
    if style.fg.is_some() {
        return style;
    }
    theme.get(stoat_state::theme::scope::UI_TEXT_DISABLED)
}

/// The style a fold's placeholder paints its cells with.
///
/// A theme that leaves `ui.fold.chip` unset gives no style, so the placeholder
/// paints as the text around it.
pub(crate) fn chip_style(theme: &Theme) -> Style {
    theme.get(stoat_state::theme::scope::UI_FOLD_CHIP)
}

/// The styles a fold that previews a value paints the parts of its text in.
///
/// Each takes the style a structured file's token of that kind draws in, on
/// the background of `ui.data.ground.written`. A theme that leaves that
/// background unset draws a preview on the ground its token takes.
pub(crate) fn value_preview_styles(theme: &Theme) -> PreviewStyles {
    let ground = theme
        .get(stoat_state::theme::scope::UI_DATA_GROUND_WRITTEN)
        .bg;
    PreviewPart::ALL.map(|part| {
        let kind = match part {
            PreviewPart::Key => TokenKind::Key,
            PreviewPart::KeyQuote => TokenKind::KeyQuote,
            PreviewPart::String => TokenKind::String,
            PreviewPart::Quote => TokenKind::StringQuote,
            PreviewPart::Escape => TokenKind::Escape,
            PreviewPart::Number => TokenKind::Number,
            PreviewPart::Literal => TokenKind::Literal,
            PreviewPart::Punct => TokenKind::Punct,
            PreviewPart::TypeName => TokenKind::TypeName,
            PreviewPart::Comment => TokenKind::Comment,
        };
        let style = theme.get(&structured::token_scope(kind));
        match ground {
            Some(ground) => style.bg(ground),
            None => style,
        }
    })
}

/// Paints the Wrap Mark of a continuation row whose text starts `indent` cells
/// past `text_x`, for a painter that lays out its own rows rather than reading
/// the chunk stream.
///
/// The mark takes the indent's second-to-last cell, as the chunk stream places
/// it. An indent under two cells takes no mark, and a mark cell at or past
/// `right` is not painted.
pub(crate) fn paint_wrap_mark(
    buf: &mut Buffer,
    text_x: u16,
    y: u16,
    indent: u16,
    right: u16,
    style: Style,
) {
    if indent < 2 {
        return;
    }
    let x = text_x + indent - 2;
    if x >= right {
        return;
    }
    buf[(x, y)].set_symbol(WRAP_MARK).set_style(style);
}

/// Blend a syntax foreground 9:11 toward the pane background, keeping the hue but
/// reading muted. Used to dim Unnecessary-tagged (inactive-code) regions without
/// discarding their per-token syntax colors.
///
/// The 45 percent that the foreground keeps matches the opacity the design
/// gives unused code, and the dotted line under it blends as far.
pub fn mute_rgb(fg: [u8; 3], bg: [u8; 3]) -> [u8; 3] {
    let mix = |f: u8, b: u8| ((f as u16 * 9 + b as u16 * 11) / 20) as u8;
    [mix(fg[0], bg[0]), mix(fg[1], bg[1]), mix(fg[2], bg[2])]
}

fn severity_scope(sev: DiagnosticSeverity) -> &'static str {
    use stoat_state::theme::scope as s;
    match sev {
        DiagnosticSeverity::ERROR => s::UI_DIAGNOSTIC_ERROR,
        DiagnosticSeverity::WARNING => s::UI_DIAGNOSTIC_WARNING,
        DiagnosticSeverity::INFORMATION => s::UI_DIAGNOSTIC_INFO,
        DiagnosticSeverity::HINT => s::UI_DIAGNOSTIC_HINT,
        _ => s::UI_DIAGNOSTIC_ERROR,
    }
}

/// Extract every diagnostic-severity color as RGB, or `None` if any is missing
/// or not an RGB color. A `None` here disables the sub-cell gutter for the whole
/// frame, so it falls back to the ASCII glyphs rather than mixing the two.
pub fn severity_colors(theme: &Theme) -> Option<SeverityColors> {
    use stoat_state::theme::scope as s;
    Some(SeverityColors {
        error: style_rgb(theme.get(s::UI_DIAGNOSTIC_ERROR).fg)?,
        warning: style_rgb(theme.get(s::UI_DIAGNOSTIC_WARNING).fg)?,
        info: style_rgb(theme.get(s::UI_DIAGNOSTIC_INFO).fg)?,
        hint: style_rgb(theme.get(s::UI_DIAGNOSTIC_HINT).fg)?,
    })
}

fn severity_color(sev: DiagnosticSeverity, colors: &SeverityColors) -> [u8; 3] {
    match sev {
        DiagnosticSeverity::ERROR => colors.error,
        DiagnosticSeverity::WARNING => colors.warning,
        DiagnosticSeverity::INFORMATION => colors.info,
        DiagnosticSeverity::HINT => colors.hint,
        _ => colors.error,
    }
}

fn severity_underline(sev: DiagnosticSeverity) -> UnderlineKind {
    match sev {
        DiagnosticSeverity::HINT => UnderlineKind::Dotted,
        _ => UnderlineKind::Curly,
    }
}

/// Resolve the rich page-gutter colors, or `None` when a gutter color is not
/// RGB.
///
/// Mirrors the live gutter's rich gate so an off-run-loop page render and the
/// live render agree on rich versus fallback for the same theme.
pub fn resolve_rich_gutter(theme: &Theme, fallback_style: Style) -> Option<RichGutterColors> {
    use stoat_state::theme::scope as s;
    let colors = severity_colors(theme)?;
    let diff = DiffMarkColors::resolve(theme);
    let number_fg = style_rgb(theme.get(s::UI_TEXT_MUTED).fg)?;
    // The rule is a divider, so it takes the theme's divider color. A theme
    // with no divider keeps the inactive border.
    let separator = theme
        .try_get(s::UI_DIVIDER)
        .and_then(|style| style.fg)
        .or(theme.get(s::UI_BORDER_INACTIVE).fg);
    let separator = style_rgb(separator).unwrap_or(number_fg);
    // Each gutter scope is read alone, since the cursor line's number would
    // otherwise broaden to the arrows' color. A theme that sets none draws
    // each as the other numbers.
    let own_fg = |scope| {
        theme
            .try_get_own(scope)
            .and_then(|style| style_rgb(style.fg))
            .unwrap_or(number_fg)
    };
    let bg = style_rgb(
        fallback_style
            .bg
            .or_else(|| theme.try_get(s::UI_BACKGROUND).and_then(|st| st.bg)),
    )?;
    Some(RichGutterColors {
        colors,
        diff,
        number_fg,
        column_fg: own_fg(s::UI_GUTTER_COLUMN),
        selected_number_fg: own_fg(s::UI_GUTTER_FOLD_SELECTED),
        fold_fg: own_fg(s::UI_GUTTER_FOLD),
        moved_fg: own_fg(s::UI_GUTTER_MOVED),
        written_fg: style_rgb(theme.get(s::UI_TABLE_CHIP_SET).fg).unwrap_or(number_fg),
        separator,
        bg,
        number_scale: theme.type_scale(TypeRole::Small),
    })
}

pub fn resolve_chrome(theme: &Theme) -> ResolvedChrome {
    let fallback_style = theme.get(stoat_state::theme::scope::UI_TEXT);
    ResolvedChrome {
        rich_gutter: resolve_rich_gutter(theme, fallback_style),
        severity: severity_colors(theme),
        diff_marks: DiffMarkColors::resolve(theme),
        gutter_bg: gutter_background(theme, fallback_style),
        blame: resolve_blame_colors(theme),
        cursor_line: theme
            .try_get(stoat_state::theme::scope::UI_CURSORLINE)
            .and_then(|style| style.bg),
        data_cursor_line: theme
            .try_get(stoat_state::theme::scope::UI_CURSORLINE_DATA)
            .and_then(|style| style.bg),
    }
}

/// Resolve [`Stoat::chrome`] against the active theme when it has not been.
///
/// Separate from reading it, so a caller that goes on to borrow the rest of
/// the state it paints from can settle the rebuild first.
pub fn refresh_chrome(stoat: &mut Stoat) {
    // Keyed on the theme handle rather than its contents, and the handle is
    // retained so its allocation cannot be freed and reused by a later
    // theme that would then read as unchanged.
    let fresh = stoat
        .chrome
        .as_ref()
        .is_some_and(|(theme, _)| Arc::ptr_eq(theme, &stoat.theme));
    if !fresh {
        let chrome = resolve_chrome(&stoat.theme);
        stoat.chrome = Some((stoat.theme.clone(), chrome));
    }
}

/// The background the gutter fills, preferring the pane's own over the theme's.
pub(crate) fn gutter_background(theme: &Theme, fallback_style: Style) -> Option<[u8; 3]> {
    style_rgb(fallback_style.bg.or_else(|| {
        theme
            .try_get(stoat_state::theme::scope::UI_BACKGROUND)
            .and_then(|st| st.bg)
    }))
}

/// The visible rows carrying a diagnostic, rebuilding `cache` only when the
/// viewport's row mapping could have moved.
///
/// Keyed by [`gutter_geometry_key`], which already asks that question for the
/// line-numbers-on gutter. It folds in the width, since that sets the wrap, and
/// the diff version, which this does not read but which only ever costs a spare
/// rebuild of a viewport-sized list.
pub fn diagnostic_rows<'c>(
    snapshot: &DisplaySnapshot,
    row_severity: &RowSeverity,
    scroll_row: u32,
    inner: Rect,
    end_row: u32,
    severity_version: u64,
    cache: &'c mut Option<DiagnosticRowsCache>,
) -> &'c [(u16, DiagnosticSeverity)] {
    let key = gutter_geometry_key(
        scroll_row,
        inner.width,
        end_row.saturating_sub(scroll_row),
        snapshot.buffer_snapshot().version(),
        snapshot.paint_version(),
        snapshot.diff_map().map_or(0, |dm| dm.version()),
        severity_version,
    );
    if cache.as_ref().is_none_or(|c| c.key != key) {
        let rows = severity_rows(snapshot, row_severity, scroll_row..end_row, inner.height);
        *cache = Some(DiagnosticRowsCache { key, rows });
    }
    &cache.as_ref().expect("filled just above").rows
}

/// The display rows of `rows` that carry a diagnostic, each as its offset from
/// the first of `rows` and its severity, for the gutter with line numbers off.
///
/// Stops after `height` rows, the height of the column the marks go in.
pub(crate) fn severity_rows(
    snapshot: &DisplaySnapshot,
    row_severity: &RowSeverity,
    rows: Range<u32>,
    height: u16,
) -> Vec<(u16, DiagnosticSeverity)> {
    let top = rows.start;
    rows.map_while(|display_row| {
        let offset = (display_row - top) as u16;
        (offset < height).then_some((display_row, offset))
    })
    .filter_map(|(display_row, offset)| {
        let row = buffer_row_of(snapshot, display_row)?;
        Some((offset, row_severity.at(row)?))
    })
    .collect()
}

/// Paint the one-column severity gutter of an editor with line numbers off,
/// a mark on each of `rows` in `column`.
///
/// With a scene and RGB severity colors, each row takes a sub-cell bar in its
/// severity color, faded toward `ground` by `dim`. Otherwise each row takes
/// its severity letter in the cell, styled from `theme`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_severity_column(
    rows: &[(u16, DiagnosticSeverity)],
    column: Rect,
    colors: Option<&SeverityColors>,
    ground: Option<[u8; 3]>,
    dim: f32,
    theme: &Theme,
    buf: &mut Buffer,
    scene: Option<&mut ApcScene>,
) {
    let Some((scene, colors)) = scene.zip(colors) else {
        paint_diagnostic_gutter(rows, column.x, column.y, theme, buf);
        return;
    };

    for &(row_offset, sev) in rows {
        let color = match ground {
            Some(bg) if dim > 0.0 => dim_rgb(severity_color(sev, colors), bg, dim),
            _ => severity_color(sev, colors),
        };
        Bar {
            x: 0,
            y: (row_offset * 16) as i16,
            width: 6,
            height: 16,
            color,
            radius: 0,
            corners: 0,
        }
        .render(column, buf, &mut *scene);
    }
}

/// Paint each row of `top_row..end_row` that stands for a run of lines the
/// shown ranges hide, with its label, across the whole width of `pane`.
///
/// `pane` runs from the pane's left edge, the Blame Column and the gutter
/// included, to the text's right edge, and its top row shows `top_row`. The
/// row takes `ui.hidden_run`'s surface as [`review::paint_hatch_cells`]
/// resolves it, so a live scene hatches it and a plain terminal fills it solid.
///
/// Under a live scene the hatch and the label draw as components, faded by
/// `dim` toward the gutter's background as the grid's cells are. The label is
/// a caption run cut to the row, as far in as [`label_parts`] sets it. In
/// cells the label writes from the column that holds that offset, in
/// `ui.hidden_run.label`'s foreground over the row's fill.
///
/// A label with a lead draws in two parts, each cut to the room it has left.
/// The lead takes the foreground of the scope [`label_parts`] gives it, or the
/// label's where the theme sets none. The words after it start
/// [`LEAD_GAP_COL`] sixteenths past the lead, or one blank cell past it in
/// cells.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_hidden_run_rows(
    snapshot: &DisplaySnapshot,
    top_row: u32,
    end_row: u32,
    pane: Rect,
    theme: &Theme,
    dim: f32,
    fallback_style: Style,
    buf: &mut Buffer,
    mut scene: Option<&mut ApcScene>,
) {
    let live = scene.as_ref().is_some_and(|scene| scene.live());
    let ground = gutter_background(theme, fallback_style);
    let fade = |color: [u8; 3]| match ground {
        Some(bg) if dim > 0.0 => dim_rgb(color, bg, dim),
        _ => color,
    };

    // Most panes show no ranges, so their frames resolve none of the scopes.
    let mut styles = None;
    for display_row in top_row..end_row {
        let Some(label) = snapshot.hidden_run_label(display_row) else {
            continue;
        };
        let (surface, label_fg, path_fg, live_fg) = *styles.get_or_insert_with(|| {
            let label_fg = theme.get(stoat_state::theme::scope::UI_HIDDEN_RUN_LABEL).fg;
            // The scope of a lead is read alone, since it would otherwise
            // broaden to the hatch's color.
            let lead_fg = |scope| {
                theme
                    .try_get_own(scope)
                    .and_then(|style| style.fg)
                    .or(label_fg)
            };

            (
                theme.get(stoat_state::theme::scope::UI_HIDDEN_RUN),
                label_fg,
                lead_fg(stoat_state::theme::scope::UI_HIDDEN_RUN_PATH),
                lead_fg(stoat_state::theme::scope::UI_HIDDEN_RUN_LIVE),
            )
        });
        let row = Rect {
            y: pane.y + (display_row - top_row) as u16,
            height: 1,
            ..pane
        }
        .intersection(pane)
        .intersection(buf.area);
        if row.is_empty() {
            continue;
        }

        let hatch = review::paint_hatch_cells(row, surface, live, buf);
        if let (Some(scene), Some((fill, lines))) = (scene.as_deref_mut(), hatch) {
            review::hatch_rect(row, (fade(fill), fade(lines)), scene);
        }

        let (inset, lead, words) = label_parts(label);
        let lead = lead.map(|(lead, scope)| match scope {
            stoat_state::theme::scope::UI_HIDDEN_RUN_LIVE => (lead, live_fg),
            _ => (lead, path_fg),
        });
        let parts = lead.into_iter().chain([(words, label_fg)]);

        match scene
            .as_deref_mut()
            .filter(|_| live)
            .zip(style_rgb(label_fg))
        {
            Some((scene, label_color)) => {
                let scale = theme.type_scale(TypeRole::Caption);
                let mut col = inset;
                for (text, fg) in parts {
                    let room = (row.width * 16).saturating_sub(col);
                    let text = clip_chars(text, pixel_rows::chars_within(room, scale));
                    TextRun {
                        col: col as i16,
                        row: 0,
                        scale,
                        color: fade(style_rgb(fg).unwrap_or(label_color)),
                        bg: None,
                        bold: false,
                        italic: false,
                        text,
                        follow: 0,
                        anchor: None,
                    }
                    .render(row, buf, scene);

                    col += text_run::advance_sixteenths(text.chars().count(), scale) + LEAD_GAP_COL;
                }
            },
            None => {
                let mut x = row.x + inset / 16;
                for (text, fg) in parts {
                    let style = fg.map_or_else(Style::default, |fg| Style::default().fg(fg));
                    let room = usize::from(row.right().saturating_sub(x));
                    x = buf.set_stringn(x, row.y, text, room, style).0 + 1;
                }
            },
        }
    }
}

/// The sixteenths before a hidden-run row's `label`, its lead with the scope
/// that colors the lead, and the words that follow.
///
/// A [`LEAD_END`] ends the path of the value under the row. A [`LIVE_LEAD_END`]
/// ends the lead of a row whose records still arrive, which stands further in.
/// A label with neither is all words.
fn label_parts(label: &str) -> (u16, Option<(&str, &'static str)>, &str) {
    // A path and an id come from the file and can hold any char, so a
    // LIVE_LEAD_END counts only in a label with no LEAD_END.
    //
    // FIXME: A path with no id after it draws as a live lead where a key in it
    // holds a LIVE_LEAD_END.
    if let Some((path, words)) = label.split_once(LEAD_END) {
        let lead = (path, stoat_state::theme::scope::UI_HIDDEN_RUN_PATH);
        return (HIDDEN_RUN_LABEL_COL, Some(lead), words);
    }
    if let Some((live, words)) = label.split_once(LIVE_LEAD_END) {
        let lead = (live, stoat_state::theme::scope::UI_HIDDEN_RUN_LIVE);
        return (LIVE_LABEL_COL, Some(lead), words);
    }

    (HIDDEN_RUN_LABEL_COL, None, label)
}

/// The buffer row shown at `display_row`, or `None` when the row is a block's
/// own and belongs to no buffer line.
///
/// Severity is recorded per buffer row, and soft wrap and blocks both put more
/// display rows on screen than the buffer has, so the two spaces diverge by
/// however many extra rows sit above the viewport.
fn buffer_row_of(snapshot: &DisplaySnapshot, display_row: u32) -> Option<u32> {
    snapshot
        .display_to_buffer(DisplayPoint::new(display_row, 0))
        .map(|point| point.row)
}

pub fn paint_diagnostic_gutter(
    rows: &[(u16, DiagnosticSeverity)],
    x: u16,
    y: u16,
    theme: &Theme,
    buf: &mut Buffer,
) {
    for &(row_offset, sev) in rows {
        let style = theme.get(severity_scope(sev));
        buf[(x, y + row_offset)]
            .set_char(severity_mark(sev))
            .set_style(style);
    }
}

/// The single-letter severity mark drawn in the cell-fallback gutter.
fn severity_mark(sev: DiagnosticSeverity) -> char {
    match sev {
        DiagnosticSeverity::ERROR => 'E',
        DiagnosticSeverity::WARNING => 'W',
        DiagnosticSeverity::INFORMATION => 'I',
        DiagnosticSeverity::HINT => 'H',
        _ => 'E',
    }
}

/// The icon the rich gutter draws for a severity, or `None` for a hint, which
/// the gutter marks with a dot instead.
fn gutter_icon(sev: DiagnosticSeverity) -> Option<IconKind> {
    match sev {
        DiagnosticSeverity::HINT => None,
        _ => Some(icon_kind(sev)),
    }
}

/// One display row's role when folding the gutter.
///
/// A row is the first row of a buffer line, a soft-wrap row or a block row
/// belonging to the line above it, or a hidden-run row, which belongs to no
/// line.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum RowKind {
    LineStart(u32),
    /// A soft-wrap row, which shows more of the line above it.
    Wrap,
    /// A block row under the line above it, which shows none of that line's
    /// text.
    Block,
    Detached,
}

pub(crate) fn row_kind(snapshot: &DisplaySnapshot, display_row: u32) -> RowKind {
    if snapshot.hidden_run_label(display_row).is_some() {
        return RowKind::Detached;
    }
    if snapshot.is_wrap_continuation(display_row) {
        return RowKind::Wrap;
    }
    match snapshot.classify_row(display_row) {
        BlockRowKind::BufferRow { buffer_row } => RowKind::LineStart(buffer_row),
        BlockRowKind::Block { .. } => RowKind::Block,
    }
}

/// Fold per-display-row classifications into one gutter entry per logical line.
///
/// Each `LineStart(buffer_row)` opens an entry numbered `buffer_row + 1`. A
/// `Wrap` or `Block` row extends the current entry's height, so the number
/// sits at the top and a severity bar spans the whole line. A `Wrap` row also
/// adds to the entry's text rows, which a hunk mark spans. A `Block` row shows
/// none of the line's text, so it does not.
///
/// Rows before the first `LineStart` attach to `lead_number`, the buffer line
/// they belong to, as when a viewport opens mid-line or on a block row.
///
/// A `Detached` row takes an unnumbered entry of its own. No row extends one,
/// since the row stands for no line, so a `Wrap` or `Block` row right after it
/// opens another unnumbered entry.
pub(crate) fn fold_gutter_lines(rows: &[RowKind], lead_number: u32) -> Vec<GutterRow> {
    let mut out: Vec<GutterRow> = Vec::new();
    for kind in rows {
        let number = match kind {
            RowKind::LineStart(buffer_row) => Some(buffer_row + 1),
            RowKind::Detached => None,
            RowKind::Wrap | RowKind::Block => match out.last_mut() {
                Some(last) if last.number.is_some() => {
                    last.height += 1;
                    if *kind == RowKind::Wrap {
                        last.text_rows += 1;
                    }
                    continue;
                },
                Some(_) => None,
                None => Some(lead_number),
            },
        };
        out.push(GutterRow {
            number,
            height: 1,
            text_rows: 1,
            label: None,
        });
    }
    out
}

/// Decimal digit count of `n`, at least 1.
fn decimal_digits(mut n: u32) -> u16 {
    let mut digits = 1;
    while n >= 10 {
        n /= 10;
        digits += 1;
    }
    digits
}

/// The folded gutter lines and digit width for `visible` display rows from
/// `scroll_row`.
///
/// Shared by the live gutter and the pooled-page gutter so both number and fold
/// wrap and block rows identically, keeping the settle handoff pixel-identical.
///
/// A trailing newline leaves a final empty line, and the cursor reaches it, so
/// it numbers like any other. A bare `"\n"` scratch shows two numbered rows.
///
/// Under [`GutterNumbering::LineColumn`] every row takes an entry of its own,
/// labeled by [`line_column_rows`]. Under [`GutterNumbering::Records`] the lines
/// keep their entries, labeled by [`label_records`].
pub(crate) fn gutter_geometry(
    snapshot: &DisplaySnapshot,
    scroll_row: u32,
    visible: u32,
) -> (Vec<GutterRow>, u16) {
    let rows = scroll_row..scroll_row + visible;
    let numbering = snapshot.gutter_numbering();
    let mut folded = match numbering {
        GutterNumbering::Line | GutterNumbering::Records => {
            let kinds: Vec<RowKind> = rows
                .map(|display_row| row_kind(snapshot, display_row))
                .collect();
            let lead_number = snapshot
                .display_to_buffer(DisplayPoint::new(scroll_row, 0))
                .map(|point| point.row + 1)
                .unwrap_or(1);
            fold_gutter_lines(&kinds, lead_number)
        },
        GutterNumbering::LineColumn => line_column_rows(snapshot, rows),
    };
    if numbering == GutterNumbering::Records {
        label_records(&mut folded, snapshot.buffer_line_count());
    }

    (folded, gutter_width_digits(snapshot))
}

/// Labels each line's entry in `rows` with the number of the record on the line,
/// for a buffer of `line_count` lines.
///
/// The first line and the last hold no record. They take an empty label, which
/// draws nothing, since an entry with no label draws the number of its line.
fn label_records(rows: &mut [GutterRow], line_count: u32) {
    let mut text = String::new();
    for row in rows {
        let Some(number) = row.number else {
            continue;
        };

        text.clear();
        if (2..line_count).contains(&number) {
            write!(text, "{}", number - 1).expect("writing to a String is infallible");
        }
        row.label = Some(GutterLabel::new(&text));
    }
}

/// One gutter entry for each text row of `rows`, labeled with the
/// `line:column` of the first character the row shows.
///
/// A hidden-run row takes an unnumbered entry, as it does under line numbers.
/// Any other block row shows no character of its own, so it extends the entry
/// above it, and one at the top of the window takes an unnumbered entry.
fn line_column_rows(snapshot: &DisplaySnapshot, rows: Range<u32>) -> Vec<GutterRow> {
    let rope = snapshot.buffer_snapshot().rope();
    let mut out: Vec<GutterRow> = Vec::new();
    let mut text = String::new();
    for display_row in rows {
        let detached = row_kind(snapshot, display_row) == RowKind::Detached;
        let point = if detached {
            None
        } else {
            snapshot.display_to_buffer(DisplayPoint::new(display_row, 0))
        };
        let Some(point) = point else {
            match out.last_mut() {
                Some(last) if !detached && last.number.is_some() => last.height += 1,
                _ => out.push(GutterRow {
                    number: None,
                    height: 1,
                    text_rows: 1,
                    label: None,
                }),
            }
            continue;
        };

        // A row a layout inlay opens starts at the inlay's offset, which is
        // where the blank run an empty fold hides begins, so the row's first
        // shown character is the one at the run's end.
        let offset = {
            let offset = rope.point_to_offset(point);
            snapshot
                .hidden_span_at(offset)
                .map_or(offset, |span| span.end)
        };
        let point = rope.offset_to_point(offset);
        let line_start = rope.point_to_offset(Point::new(point.row, 0));
        let column = rope.text_summary_for_range(line_start..offset).chars;
        text.clear();
        write!(text, "{}:{}", point.row + 1, column + 1)
            .expect("writing to a String is infallible");
        out.push(GutterRow {
            number: Some(point.row + 1),
            height: 1,
            text_rows: 1,
            label: Some(GutterLabel::new(&text)),
        });
    }
    out
}

/// [`number_column_digits`] for a snapshot the caller already holds.
pub fn gutter_width_digits(snapshot: &DisplaySnapshot) -> u16 {
    let longest = snapshot
        .buffer_snapshot()
        .rope()
        .summary()
        .longest_row_chars;
    number_column_digits(
        snapshot.buffer_line_count(),
        longest,
        snapshot.gutter_numbering(),
    )
}

/// The characters the gutter's number column reserves for a buffer of
/// `line_count` lines, the longest `longest_row_chars` characters long, under
/// `numbering`.
///
/// A `line:column` label takes the colon and the digits of the column after
/// the longest line's last character, at least [`MIN_COLUMN_DIGITS`]. The
/// column holds still while a scroll passes wider columns, and no label is
/// cut.
pub(crate) fn number_column_digits(
    line_count: u32,
    longest_row_chars: u32,
    numbering: GutterNumbering,
) -> u16 {
    let line = gutter_digits(line_count);
    match numbering {
        GutterNumbering::Line | GutterNumbering::Records => line,
        GutterNumbering::LineColumn => {
            let column = decimal_digits(longest_row_chars.saturating_add(1));
            line + 1 + column.max(MIN_COLUMN_DIGITS)
        },
    }
}

/// The digit width the gutter reserves for a buffer's line numbers, at least
/// two.
///
/// `line_count` is a buffer fact, never wrap or block rows, which is what lets
/// the paint size the gutter and resolve the wrap width before the display
/// snapshot it is otherwise read from exists.
pub(crate) fn gutter_digits(line_count: u32) -> u16 {
    decimal_digits(line_count).max(2)
}

/// The cell columns `editor`'s line-number gutter reserves, and the lane its
/// fold arrows take when `fold_lane` holds, measured from buffer facts alone.
///
/// `rich` and `fold_lane` are as [`measure_gutter_width`] takes them. The
/// paint sets the wrap width from this measure before the display snapshot
/// exists, and the gutter it paints from that snapshot must take the same
/// width.
fn measure_line_gutter(
    editor: &EditorState,
    rich: Option<u16>,
    fold_lane: bool,
) -> (u16, Option<Range<u32>>) {
    let numbering = editor.display_map.gutter_numbering();
    let digits = {
        let buffer = editor.display_map.buffer_snapshot();
        let longest = buffer.rope().summary().longest_row_chars;
        number_column_digits(buffer.line_count(), longest, numbering)
    };
    (
        measure_gutter_width(digits, rich, fold_lane, numbering),
        fold_lane.then(|| measure_fold_arrow_lane(digits, rich, numbering)),
    )
}

/// The cell columns the line-number gutter reserves, measured without painting.
///
/// `rich` is the number scale of a sub-cell [`Gutter::cell_width`] layout, or
/// `None` for the degraded gutter, which reserves a mark column, the digits,
/// one git glyph, and a gap. The result matches what
/// [`draw_line_number_gutter`] paints for the same digit count, so the paint
/// resolves the wrap width before the wrapped snapshot exists.
///
/// A `fold_lane` gutter holds a fold-arrow lane, which the degraded gutter
/// draws as one more cell after the digits. Under `line:column` `numbering`,
/// the sub-cell lane sets its parts around a label's box.
pub fn measure_gutter_width(
    width_digits: u16,
    rich: Option<u16>,
    fold_lane: bool,
    numbering: GutterNumbering,
) -> u16 {
    match rich {
        Some(number_scale) => rich_gutter(
            &[],
            width_digits,
            GutterInk::default(),
            number_scale,
            fold_lane,
            numbering,
        )
        .cell_width(),
        None => width_digits + 3 + u16::from(fold_lane),
    }
}

/// The left and right edges of the lane a fold-lane gutter of `width_digits`
/// draws its arrows in, in sixteenths from the gutter's left edge.
///
/// `rich` and `numbering` are as [`measure_gutter_width`] takes them. The
/// sub-cell gutter draws its arrows between the line number and the rule, and
/// the degraded gutter draws each in the cell after the digits.
fn measure_fold_arrow_lane(
    width_digits: u16,
    rich: Option<u16>,
    numbering: GutterNumbering,
) -> Range<u32> {
    match rich {
        Some(number_scale) => {
            let gutter = rich_gutter(
                &[],
                width_digits,
                GutterInk::default(),
                number_scale,
                true,
                numbering,
            );
            u32::from(gutter.number_right_edge())..u32::from(gutter.separator_x())
        },
        None => {
            let left = u32::from(width_digits + 1) * 16;
            left..left + 16
        },
    }
}

/// The number the gutter paints for an absolute 1-based line that stands `steps`
/// lines below the cursor's, or above it where `steps` is negative.
///
/// With `steps` set (relative numbering active), every line but the cursor's
/// shows how many lines away it stands. The cursor line, and the `None` case of
/// absolute numbering, show the absolute number. Severity keying stays on the
/// absolute number, so only the painted digits change.
pub(crate) fn gutter_display_number(absolute: u32, steps: Option<i64>) -> u32 {
    match steps {
        Some(steps) if steps != 0 => u32::try_from(steps.unsigned_abs()).unwrap_or(u32::MAX),
        _ => absolute,
    }
}

/// The steps from the cursor's line to the first line of a gutter that starts on
/// display row `top_row`, for a cursor with `cursor` lines above its own.
///
/// Each numbered entry after the first stands one step further down.
pub(crate) fn gutter_steps(snapshot: &DisplaySnapshot, top_row: u32, cursor: u32) -> i64 {
    // The rows of a block belong to the line above them.
    let block = row_kind(snapshot, top_row) == RowKind::Block;
    i64::from(snapshot.shown_lines_above(top_row)) - i64::from(block) - i64::from(cursor)
}

/// Map each folded row a diff hunk marks to its [`GutterMark`], for the
/// gutter's git bar. Rows outside any hunk are absent from the result.
pub fn gutter_diff_marks(
    snapshot: &DisplaySnapshot,
    folded: &[GutterRow],
) -> BTreeMap<u32, GutterMark> {
    let Some(diff_map) = snapshot.diff_map() else {
        return BTreeMap::new();
    };
    // Where the hunks sit now, not where the last diff job left them. It runs
    // in the background per buffer version, so its rows are already behind.
    let live = diff_map.live_hunks(snapshot.buffer_snapshot());
    gutter_diff_marks_from(&live, folded)
}

/// The marks `folded`'s rows take from `live`.
///
/// Split from [`gutter_diff_marks`] for a caller painting several windows of one
/// snapshot. Resolving the hunks costs an anchor batch over every hunk in the
/// file plus a sort, and every window of that snapshot would otherwise pay it
/// again for the same answer.
pub(crate) fn gutter_diff_marks_from(
    live: &stoat_state::diff_map::LiveHunks<'_>,
    folded: &[GutterRow],
) -> BTreeMap<u32, GutterMark> {
    folded
        .iter()
        .filter_map(|entry| {
            let row = entry.number? - 1;
            live.gutter_mark_for_line(row).map(|mark| (row, mark))
        })
        .collect()
}

/// Build the rich gutter's [`GutterLine`]s from `folded`, coloring each line's
/// diagnostic mark from `colors`.
///
/// A marked line's hunk lane takes its change kind's color from `diff_colors`,
/// and its state lane the color of the hunk's staged state.
///
/// `steps` selects relative numbering per [`gutter_display_number`]. It is the
/// first line's count, as [`gutter_steps`] finds it. The diagnostic mark stays
/// keyed to the absolute buffer line.
///
/// `row_marks` holds the marks by display row under `line:column` numbering,
/// as [`display_row_severity`] finds them, in place of `row_severity`'s marks
/// by line. A line that layout breaks over several rows then marks only the
/// row that shows where each diagnostic starts.
///
/// `cursor_fill` holds the cursor line that the editor fills, with the fill's
/// color. The entries of that line's filled rows composite their runs over the
/// fill, so their boxes match the row beneath them. `top_row` is the display
/// row the first entry starts on, which places each entry against the
/// cursor's display row under `line:column` numbering.
///
/// `line_fills` holds runs of buffer lines from 0 that another paint fills,
/// each with its fill. The entries of a line composite over the fill of the
/// first run that holds it, unless `cursor_fill` takes them.
///
/// An entry with no number becomes a [`GutterLine::detached`] line, which draws
/// nothing. An entry's label carries over and draws in place of its number,
/// which relative numbering then leaves alone.
///
/// `fold_arrows` holds a fold-lane gutter's arrows by display row, as
/// [`gutter_fold_arrows`] finds them, or is `None` for a gutter without the
/// lane. A lane gutter's filled cursor line draws its number
/// [`GutterLine::selected`].
///
/// `signs` holds the rows that carry a sign, each with the glyph and the color
/// it sets, sorted and keyed as the severity marks are, by display row where
/// `row_marks` stands and by buffer line otherwise, as [`inked_signs`] gives
/// them.
#[allow(clippy::too_many_arguments)]
pub(crate) fn gutter_component_lines(
    folded: &[GutterRow],
    top_row: u32,
    row_severity: &RowSeverity,
    row_marks: Option<&RowSeverity>,
    diff_marks: &BTreeMap<u32, GutterMark>,
    (diff_colors, colors): (&DiffMarkColors, &SeverityColors),
    mut steps: Option<i64>,
    cursor_fill: Option<(CursorLine, [u8; 3])>,
    line_fills: &[(Range<u32>, [u8; 3])],
    fold_arrows: Option<&BTreeMap<u32, bool>>,
    signs: &[(u32, char, [u8; 3])],
) -> Vec<GutterLine> {
    let mut next_row = top_row;
    folded
        .iter()
        .map(|entry| {
            let entry_row = next_row;
            next_row += u32::from(entry.height);
            let Some(number) = entry.number else {
                return GutterLine {
                    number: 0,
                    label: None,
                    height: entry.height,
                    text_rows: 1,
                    git: None,
                    diagnostic: None,
                    sign: None,
                    bg: None,
                    detached: true,
                    fold: None,
                    selected: false,
                };
            };
            let filled = cursor_fill.filter(|(cursor, _)| {
                cursor.line == number && cursor.row.is_none_or(|row| row == entry_row)
            });
            let line_fill = || {
                let (_, fill) = line_fills
                    .iter()
                    .find(|(lines, _)| lines.contains(&(number - 1)))?;
                Some(*fill)
            };
            let sign_row = match row_marks {
                Some(_) => entry_row,
                None => number - 1,
            };
            let painted = gutter_display_number(number, steps);
            steps = steps.map(|steps| steps + 1);
            GutterLine {
                number: painted,
                label: entry.label,
                height: entry.height,
                text_rows: entry.text_rows,
                git: diff_marks.get(&(number - 1)).map(|mark| GitMark {
                    slots: [
                        Some(diff_colors.for_status(mark.status)),
                        Some(diff_colors.for_state(mark.state)),
                    ],
                    seam: mark.status == DiffHunkStatus::Deleted,
                }),
                diagnostic: match row_marks {
                    Some(marks) => marks.at(entry_row),
                    None => row_severity.at(number - 1),
                }
                .map(|sev| Diagnostic {
                    color: severity_color(sev, colors),
                    kind: gutter_icon(sev),
                }),
                sign: signs
                    .binary_search_by_key(&sign_row, |&(row, ..)| row)
                    .ok()
                    .map(|at| (signs[at].1, signs[at].2)),
                bg: filled.map(|(_, fill)| fill).or_else(line_fill),
                detached: false,
                fold: fold_arrows.and_then(|arrows| arrows.get(&entry_row).copied()),
                selected: fold_arrows.is_some() && filled.is_some(),
            }
        })
        .collect()
}

/// Each of `signs`, rows as [`line_marks::sign_rows`] finds them, with the
/// glyph its kind sets and its color, `moved` for a line a sort wrote and
/// `written` for a line a `set` would write.
pub(crate) fn inked_signs(
    signs: &[(u32, SignKind)],
    [moved, written]: [[u8; 3]; 2],
) -> Vec<(u32, char, [u8; 3])> {
    signs
        .iter()
        .map(|&(row, kind)| {
            let color = match kind {
                SignKind::Moved => moved,
                SignKind::Written => written,
            };
            (row, sign_glyph(kind), color)
        })
        .collect()
}

/// The glyph the gutter sets on a row whose sign is of `kind`.
///
/// A line that a sort moved takes an up-down arrow, and a line that a `set`
/// would write takes a plus.
fn sign_glyph(kind: SignKind) -> char {
    match kind {
        SignKind::Moved => '\u{2195}',
        SignKind::Written => '+',
    }
}

/// The severity of each display row in `rows` of `snapshot` that shows the
/// first byte of one of `spans`, the most severe where several start on one
/// row.
///
/// Under `line:column` numbering each row carries a label of its own, so a
/// diagnostic marks the row that shows where it starts. Under line numbering
/// [`row_severity_from_spans`] marks every line a diagnostic covers.
///
/// `spans` stand in start order, as the gutter refresh resolves them. Only the
/// spans that start in the bytes `rows` show are mapped to a row.
pub(crate) fn display_row_severity(
    snapshot: &DisplaySnapshot,
    spans: &[ResolvedDiag],
    rows: Range<u32>,
) -> RowSeverity {
    let rope = snapshot.buffer_snapshot().rope();
    let mut marks: BTreeMap<u32, DiagnosticSeverity> = BTreeMap::new();
    for bytes in visible_byte_ranges(snapshot, rows.start, rows.end) {
        let first = spans.partition_point(|span| span.start < bytes.start);
        let starting = spans[first..]
            .iter()
            .take_while(|span| span.start < bytes.end);
        for span in starting {
            let row = snapshot
                .buffer_to_display(rope.offset_to_point(span.start))
                .row;
            marks
                .entry(row)
                .and_modify(|held| {
                    if severity_rank(span.severity) < severity_rank(*held) {
                        *held = span.severity;
                    }
                })
                .or_insert(span.severity);
        }
    }
    RowSeverity::for_rows(marks)
}

/// The fold arrow of each display row of `rows` that an inline crease opens
/// on, `true` while the row is open and `false` once a fold covers it.
///
/// `folded` holds the gutter entries of `rows`. Under line numbering a crease
/// opens on the first row of the line it starts on. Under `line:column`
/// numbering a layout draws one line over many rows, so a crease opens on the
/// row that shows its bracket, as [`DisplaySnapshot::crease_rows`] places it.
/// A crease that [`DisplaySnapshot::shows_span`] refuses draws no arrow, since
/// a press on it would fold nothing the reader can see.
///
/// A row that opens two containers holds two creases, and its arrow points
/// right while either is folded, since a toggle on the row unfolds it first.
pub(crate) fn gutter_fold_arrows(
    snapshot: &DisplaySnapshot,
    folded: &[GutterRow],
    rows: Range<u32>,
) -> BTreeMap<u32, bool> {
    if snapshot.gutter_numbering() == GutterNumbering::LineColumn {
        let mut arrows = BTreeMap::new();
        for crease in snapshot.crease_rows(rows) {
            *arrows.entry(crease.row).or_insert(true) &= crease.open;
        }
        return arrows;
    }

    let creases = snapshot.crease_snapshot();
    let buffer = snapshot.buffer_snapshot();
    let point = |anchor: &Anchor| buffer.rope().offset_to_point(buffer.resolve_anchor(anchor));
    let mut entry_row = rows.start;
    folded
        .iter()
        .filter_map(|entry| {
            let at = entry_row;
            entry_row += u32::from(entry.height);
            let row = entry.number? - 1;
            creases
                .inline_creases_starting_on(row, &point)
                .any(|crease| snapshot.shows_span(crease.range()))
                .then(|| (at, !snapshot.is_line_folded(row)))
        })
        .collect()
}

/// The width of every rich gutter lane, in sixteenths.
///
/// A cell is half as wide as it is tall, so 6 sixteenths draw the boards' 3 px
/// lane in a 9 px cell.
const GUTTER_LANE_WIDTH: u16 = 6;

/// The gap between the two rich gutter lanes, in sixteenths.
///
/// Each lane's edges round to whole pixels. In a 9 px cell the first lane ends
/// at 3.4 px and the second starts at 3.9 px, which round to 3 and 4, so the
/// lanes take pixel columns 0 to 2 and 4 to 6 with one pixel between them.
const GUTTER_LANE_GAP: u16 = 1;

/// The sub-cell [`Gutter`] widget for `lines`, carrying the geometry the live
/// and pooled-page renders share.
///
/// The hunk and state lanes sit left of the number, each [`GUTTER_LANE_WIDTH`]
/// wide and [`GUTTER_LANE_GAP`] apart. The diff view lays its sides out from
/// the same widget, with its lanes [`review::DIFF_GUTTER_LANE_GAP`] apart.
///
/// The numbers draw at `number_scale`, which also sets the gutter's width, so a
/// measure and the paint it sizes pass the same scale, the same `fold_lane`,
/// and the same `numbering`. Under `line:column` numbering the lane sets its
/// parts around a label's box.
pub(crate) fn rich_gutter(
    lines: &[GutterLine],
    width_digits: u16,
    ink: GutterInk,
    number_scale: u16,
    fold_lane: bool,
    numbering: GutterNumbering,
) -> Gutter<'_> {
    Gutter {
        lines,
        left_bars: 2,
        left_bar_width: GUTTER_LANE_WIDTH,
        pad: GUTTER_LANE_GAP,
        lead: 0,
        number_scale,
        width_digits,
        number_fg: ink.number,
        column_fg: ink.column,
        separator: ink.separator,
        bg: ink.bg,
        bound_to_line_layout: false,
        fold_lane,
        labels: numbering == GutterNumbering::LineColumn,
        fold_fg: ink.fold,
        selected_number_fg: ink.selected_number,
    }
}

/// The colors a rich gutter's encoding reads from the [`Gutter`] itself, as
/// opposed to those baked into its lines.
///
/// A measure reads no color and passes the [`Default`].
#[derive(Clone, Copy, Default, Hash)]
pub(crate) struct GutterInk {
    pub(crate) number: [u8; 3],
    pub(crate) column: [u8; 3],
    pub(crate) selected_number: [u8; 3],
    pub(crate) fold: [u8; 3],
    pub(crate) separator: [u8; 3],
    pub(crate) bg: [u8; 3],
}

impl GutterInk {
    /// The ink of a gutter drawn in `rich`'s colors.
    pub(crate) fn of(rich: &RichGutterColors) -> GutterInk {
        GutterInk {
            number: rich.number_fg,
            column: rich.column_fg,
            selected_number: rich.selected_number_fg,
            fold: rich.fold_fg,
            separator: rich.separator,
            bg: rich.bg,
        }
    }
}

/// Hash the inputs the cached gutter geometry is built from into a cache key.
///
/// Any change here misses [`GutterGeometryCache`]'s geometry layer and rebuilds
/// the folded lines, digit width, and diff marks. A repaint that changes none
/// of them reuses all three. The relative-numbering line and the resolved
/// colors are deliberately absent, since none of the three collections reads
/// either.
///
/// `paint_version` carries every display transform rather than the folds
/// alone, because the rows the geometry counts are what the whole mapping
/// produces. A background rewrap makes the distinction matter: it settles
/// moving no version but its own, so a key without it serves the row mapping
/// from before the file was wrapped.
///
/// The paint version also moves on every crease change, which covers the fold
/// arrows. An editor's fold lane turns on and off only as its data creases
/// come and go, so it needs no part of its own.
fn gutter_geometry_key(
    scroll_row: u32,
    width: u16,
    visible: u32,
    buffer_version: u64,
    paint_version: PaintVersion,
    diff_version: usize,
    severity_version: u64,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    scroll_row.hash(&mut hasher);
    width.hash(&mut hasher);
    visible.hash(&mut hasher);
    buffer_version.hash(&mut hasher);
    paint_version.hash(&mut hasher);
    diff_version.hash(&mut hasher);
    severity_version.hash(&mut hasher);
    hasher.finish()
}

/// Hash the inputs the rich component lines are built from into a cache key.
///
/// `geometry_key` is folded in because the lines are built from the geometry it
/// guards, so a geometry rebuild has to rebuild them too. The inputs of their
/// own are the relative-numbering line, the filled cursor line, the lines that
/// another paint fills, the signs with their glyphs, and the colors they bake
/// in, which is what makes a theme change, a cursor move, and the marks of a
/// sort or a `set` all show up here.
fn gutter_lines_key(
    geometry_key: u64,
    current_line: Option<u32>,
    cursor_fill: Option<(CursorLine, [u8; 3])>,
    line_fills: &[(Range<u32>, [u8; 3])],
    colors: (DiffMarkColors, &SeverityColors),
    signs: &[(u32, char, [u8; 3])],
) -> u64 {
    let mut hasher = DefaultHasher::new();
    geometry_key.hash(&mut hasher);
    current_line.hash(&mut hasher);
    cursor_fill.hash(&mut hasher);
    line_fills.hash(&mut hasher);
    colors.hash(&mut hasher);
    signs.hash(&mut hasher);
    hasher.finish()
}

/// Hash everything the rich gutter's APC frame is encoded from into a cache key.
///
/// The frame is positioned against the pane rect in absolute cells, so the rect
/// belongs here whole rather than as the width and height the geometry key
/// already covers. The ink is the colors the encoding reads directly, as
/// opposed to those the lines key covers by having baked them into the lines.
/// `rise` is the scene's cell rise, which the frame's icons carry as their
/// offset.
///
/// The fold lane moves the frame's parts, and the lines key covers it through
/// the geometry key, which moves whenever the lane turns on or off. The
/// numbering moves them too, under `line:column` labels, and the geometry key
/// covers it through the paint version, whose settings part moves with it.
fn gutter_scene_key(
    lines_key: Option<u64>,
    inner: Rect,
    ink: GutterInk,
    number_scale: u16,
    rise: i16,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    lines_key.hash(&mut hasher);
    (inner.x, inner.y, inner.width, inner.height).hash(&mut hasher);
    ink.hash(&mut hasher);
    number_scale.hash(&mut hasher);
    rise.hash(&mut hasher);
    hasher.finish()
}

/// Draw the absolute-line-number gutter and return the cell columns it reserves.
///
/// With a scene and every gutter color resolved to RGB, draws the rich
/// sub-cell gutter (scaled numbers, severity bars, hairline separator). Without
/// one, or with a theme whose colors are not RGB, gets right-aligned cell
/// numbers and a one-column severity mark styled from the theme, so the numbers
/// still show.
///
/// `fill_line` is the cursor line the editor fills and the color it fills it
/// in. The rich runs of its filled rows composite over that fill. `line_fills`
/// is the editor's [`EditorState::line_fills`], and the runs of any other line
/// it holds composite over that line's fill.
///
/// The severity marks come from `row_severity`, the marks by line, except
/// under `line:column` numbering, where each row's mark comes from the spans
/// that start on it, as [`display_row_severity`] finds them.
///
/// `signs` holds the rows that carry a sign, each with its sign's kind, as
/// [`line_marks::sign_rows`] finds them.
#[allow(clippy::too_many_arguments)]
fn draw_line_number_gutter(
    snapshot: &DisplaySnapshot,
    scroll_row: u32,
    inner: Rect,
    end_row: u32,
    (row_severity, spans): (&RowSeverity, &[ResolvedDiag]),
    theme: &Theme,
    chrome: &ResolvedChrome,
    current_line: Option<u32>,
    fill_line: Option<(CursorLine, Color)>,
    line_fills: &[(Range<u32>, Color)],
    severity_version: u64,
    fold_lane: bool,
    signs: &[(u32, SignKind)],
    cache: &mut Option<GutterGeometryCache>,
    scene: Option<&mut ApcScene>,
    buf: &mut Buffer,
    dim: f32,
) -> u16 {
    let visible = end_row.saturating_sub(scroll_row).min(inner.height as u32);
    // Built only where the lines are, since the lines key moves with every
    // input. The spans move with the set and buffer versions, the rows with
    // the scroll, and the layout with the paint version.
    let row_marks = || {
        (snapshot.gutter_numbering() == GutterNumbering::LineColumn)
            .then(|| display_row_severity(snapshot, spans, scroll_row..end_row))
    };

    // Dimmed owned gutter colors, borrowed by the Copy `gutter_rgb` tuple and the
    // lines key below. That key hashes them, so a dim change refills the lines.
    // The undimmed colors come from the chrome, which resolved them once for
    // the theme. Only the per-pane shading happens here.
    let diff_colors = match chrome.gutter_bg {
        Some(bg) => chrome.diff_marks.dim(bg, dim),
        None => chrome.diff_marks,
    };
    let dimmed = chrome.rich_gutter.as_ref().map(|rich| rich.dim(dim));

    // Rich mode needs a scene and every gutter color as RGB, which is exactly
    // when the chrome resolved a rich set at all.
    let gutter_rgb = dimmed.as_ref().map(|rich| {
        (
            &rich.colors,
            GutterInk::of(rich),
            rich.number_scale,
            [rich.moved_fg, rich.written_fg],
        )
    });
    let rich = scene.zip(gutter_rgb);

    let geometry_key = gutter_geometry_key(
        scroll_row,
        inner.width,
        visible,
        snapshot.buffer_snapshot().version(),
        snapshot.paint_version(),
        snapshot.diff_map().map_or(0, |dm| dm.version()),
        severity_version,
    );

    if cache
        .as_ref()
        .is_none_or(|c| c.geometry_key != geometry_key)
    {
        let (folded, width_digits) = gutter_geometry(snapshot, scroll_row, visible);
        let marks = gutter_diff_marks(snapshot, &folded);
        let fold_arrows = match fold_lane {
            true => gutter_fold_arrows(snapshot, &folded, scroll_row..scroll_row + visible),
            false => BTreeMap::new(),
        };
        *cache = Some(GutterGeometryCache {
            geometry_key,
            folded,
            width_digits,
            marks,
            fold_arrows,
            lines_key: None,
            lines: Vec::new(),
            scene_key: None,
            scene_bytes: Vec::new(),
        });
    }
    let geometry = cache.as_mut().expect("set above");

    // Only the rich path paints from the lines, so the fallback never builds
    // them and its cache keeps the empty vec the geometry rebuild left.
    if let Some((colors, ink, _, sign_colors)) = gutter_rgb {
        // The pane's fade dims the filled cells toward the gutter background
        // as `dimmed` dims the gutter's colors, so the runs' boxes fade alike.
        let cursor_fill = fill_line.and_then(|(cursor, fill)| {
            style_rgb(Some(fill)).map(|fill| (cursor, dim_rgb(fill, ink.bg, dim)))
        });
        let line_fills: Vec<_> = line_fills
            .iter()
            .filter_map(|(lines, fill)| {
                Some((lines.clone(), dim_rgb(style_rgb(Some(*fill))?, ink.bg, dim)))
            })
            .collect();
        let signs = inked_signs(signs, sign_colors);
        let lines_key = gutter_lines_key(
            geometry_key,
            current_line,
            cursor_fill,
            &line_fills,
            (diff_colors, colors),
            &signs,
        );
        if geometry.lines_key != Some(lines_key) {
            geometry.lines = gutter_component_lines(
                &geometry.folded,
                scroll_row,
                row_severity,
                row_marks().as_ref(),
                &geometry.marks,
                (&diff_colors, colors),
                current_line.map(|cursor| gutter_steps(snapshot, scroll_row, cursor)),
                cursor_fill,
                &line_fills,
                fold_lane.then_some(&geometry.fold_arrows),
                &signs,
            );
            geometry.lines_key = Some(lines_key);
        }
    }

    match rich {
        Some((scene, (_colors, ink, number_scale, _))) => {
            let numbering = snapshot.gutter_numbering();
            draw_rich_gutter(
                geometry,
                inner,
                ink,
                number_scale,
                fold_lane,
                numbering,
                buf,
                scene,
            )
        },
        None => draw_fallback_line_numbers(
            &geometry.folded,
            scroll_row,
            geometry.width_digits,
            row_severity,
            row_marks().as_ref(),
            &geometry.marks,
            fold_lane.then_some(&geometry.fold_arrows),
            signs,
            current_line.map(|cursor| gutter_steps(snapshot, scroll_row, cursor)),
            inner,
            theme,
            buf,
        ),
    }
}

/// Emit the rich gutter's APC frame, and return the cell columns it reserves.
///
/// The frame is spliced from [`GutterGeometryCache::scene_bytes`] whenever the
/// cached run encodes the same frame, rather than re-encoded a command at a
/// time. Splicing is only sound because [`Gutter::draw_components`] reads
/// nothing outside what [`gutter_scene_key`] covers, and writes nothing but the
/// scene, so a skipped emit leaves no cell unpainted.
#[allow(clippy::too_many_arguments)]
fn draw_rich_gutter(
    geometry: &mut GutterGeometryCache,
    inner: Rect,
    ink: GutterInk,
    number_scale: u16,
    fold_lane: bool,
    numbering: GutterNumbering,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) -> u16 {
    let scene_key = gutter_scene_key(
        geometry.lines_key,
        inner,
        ink,
        number_scale,
        scene.cell_rise(),
    );

    let gutter = rich_gutter(
        &geometry.lines,
        geometry.width_digits,
        ink,
        number_scale,
        fold_lane,
        numbering,
    );
    let cell_width = gutter.cell_width();

    if geometry.scene_key == Some(scene_key) {
        scene.buffer().extend_from_slice(&geometry.scene_bytes);
        return cell_width;
    }

    let start = scene.bytes().len();
    gutter.draw_components(inner, buf, scene);

    // A dead scene routes the appends to a scratch it clears per handout, so the
    // slice below is empty and records a frame that paints nothing.
    if scene.live() {
        geometry.scene_bytes.clear();
        geometry
            .scene_bytes
            .extend_from_slice(&scene.bytes()[start..]);
        geometry.scene_key = Some(scene_key);
    }

    cell_width
}

/// Paint right-aligned cell line numbers, a one-column severity mark left of the
/// number, and one git glyph cell right of it, for a terminal without the
/// sub-cell components. Returns the reserved cell columns.
///
/// The glyph takes the row's change kind scope. A marked row paints `▎`, and a
/// deletion paints `▔`, since the row it marks is the one below the removed
/// text.
///
/// An entry with no number leaves its cells blank. An entry with a label writes
/// the label's last `width_digits` characters in its number's place.
///
/// `fold_arrows` holds a fold-lane gutter's arrows by display row, or is
/// `None` for a gutter without the lane. A lane gutter writes each arrow in a
/// cell of its own between the number and the git glyph, in the lane's scope,
/// or as the numbers where the theme leaves the scope unset. Its severity mark
/// is the glyph of [`gutter::lane_mark`] where the severity has one.
///
/// `top_row` is the display row the first entry starts on. `row_marks` holds
/// the marks by display row in place of `row_severity`'s marks by line, as
/// [`gutter_component_lines`] reads them.
///
/// A row with no severity mark that `signs` holds, keyed as
/// [`gutter_component_lines`] keys it, writes its sign's glyph in the mark's
/// cell. A sort's sign takes `ui.gutter.moved` and a `set`'s the foreground
/// of `ui.table.chip.set`, each as the numbers where the theme leaves it
/// unset.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_fallback_line_numbers(
    folded: &[GutterRow],
    top_row: u32,
    width_digits: u16,
    row_severity: &RowSeverity,
    row_marks: Option<&RowSeverity>,
    diff_marks: &BTreeMap<u32, GutterMark>,
    fold_arrows: Option<&BTreeMap<u32, bool>>,
    signs: &[(u32, SignKind)],
    mut steps: Option<i64>,
    inner: Rect,
    theme: &Theme,
    buf: &mut Buffer,
) -> u16 {
    use stoat_state::theme::scope as s;
    let mark_w = 1u16;
    let gap = 1u16;
    let arrow_x = inner.x + mark_w + width_digits;
    let glyph_x = arrow_x + u16::from(fold_arrows.is_some());
    let width = glyph_x - inner.x + 1 + gap;
    let number_style = theme.get(s::UI_TEXT_MUTED);

    // A pane as narrow as two columns is smaller than the gutter it reserves,
    // and a cell past its right edge belongs to a neighbour or lies off the
    // screen.
    let right = inner.x + inner.width;

    // A scope resolves by walking progressively broadening keys, so a gutter
    // repeating a mark down fifty rows would pay that walk fifty times. Each
    // scope resolves on the first row that wants it and is remembered for the
    // rest, which also leaves an unmarked gutter resolving none of them.
    //
    // Eight slots hold every scope a row paints. A row paints one of four
    // severities and one of four diff statuses.
    let mut resolved: [Option<(&'static str, Style)>; 8] = [None; 8];
    let mut style_for =
        |scope: &'static str| match resolved.iter().flatten().find(|(known, _)| *known == scope) {
            Some(&(_, style)) => style,
            None => {
                let style = theme.get(scope);
                let free = resolved
                    .iter_mut()
                    .find(|slot| slot.is_none())
                    .expect("a gutter paints at most eight distinct mark scopes");
                *free = Some((scope, style));
                style
            },
        };

    let mut number = String::new();
    let mut top = 0u16;
    for &GutterRow {
        number: line,
        height,
        text_rows,
        label,
    } in folded
    {
        let y = inner.y + top;
        if y >= inner.y + inner.height {
            break;
        }
        let Some(line) = line else {
            top += height;
            continue;
        };
        let mark_row = match row_marks {
            Some(_) => top_row + u32::from(top),
            None => line - 1,
        };
        let severity = match row_marks {
            Some(marks) => marks.at(mark_row),
            None => row_severity.at(mark_row),
        };
        if let Some(sev) = severity
            && inner.x < right
        {
            let cell = &mut buf[(inner.x, y)];
            match fold_arrows.and_then(|_| gutter::lane_mark(icon_kind(sev))) {
                Some(mark) => cell.set_symbol(mark),
                None => cell.set_char(severity_mark(sev)),
            }
            .set_style(style_for(severity_scope(sev)));
        } else if severity.is_none()
            && inner.x < right
            && let Ok(at) = signs.binary_search_by_key(&mark_row, |&(row, _)| row)
        {
            let kind = signs[at].1;
            let style = match kind {
                SignKind::Moved => theme.try_get_own(s::UI_GUTTER_MOVED),
                SignKind::Written => theme
                    .get(s::UI_TABLE_CHIP_SET)
                    .fg
                    .map(|fg| Style::default().fg(fg)),
            };
            let mut glyph = [0; 4];
            buf[(inner.x, y)]
                .set_symbol(sign_glyph(kind).encode_utf8(&mut glyph))
                .set_style(style.unwrap_or(number_style));
        }

        number.clear();
        match label {
            Some(label) => number.push_str(label.tail(usize::from(width_digits))),
            None => write!(number, "{}", gutter_display_number(line, steps))
                .expect("writing to a String is infallible"),
        }
        steps = steps.map(|steps| steps + 1);
        let start = inner.x + mark_w + width_digits.saturating_sub(number.len() as u16);
        if start < right {
            let max_width = usize::from(right - start).min(number.len());
            buf.set_stringn(start, y, &number, max_width, number_style);
        }

        if let Some(&open) = fold_arrows.and_then(|arrows| arrows.get(&(top_row + u32::from(top))))
            && arrow_x < right
        {
            let style = theme.try_get_own(s::UI_GUTTER_FOLD).unwrap_or(number_style);
            buf[(arrow_x, y)]
                .set_symbol(gutter::fold_arrow(open))
                .set_style(style);
        }

        if let Some(&GutterMark { status, .. }) = diff_marks.get(&(line - 1))
            && glyph_x < right
        {
            let scope = match status {
                DiffHunkStatus::Deleted => s::DIFF_DELETED,
                DiffHunkStatus::Added => s::DIFF_ADDED,
                DiffHunkStatus::Modified => s::DIFF_MODIFIED,
                DiffHunkStatus::Moved => s::DIFF_MOVED,
            };
            let glyph = match status {
                DiffHunkStatus::Deleted => '▔',
                _ => '▎',
            };
            let rows = if status == DiffHunkStatus::Deleted {
                1
            } else {
                text_rows
            };
            let style = style_for(scope);
            for row in y..y.saturating_add(rows).min(inner.y + inner.height) {
                buf[(glyph_x, row)].set_char(glyph).set_style(style);
            }
        }
        top += height;
    }
    width
}

/// Underline every visible diagnostic's text span in its severity color.
///
/// `spans` are resolved diagnostics in start order. `visible` is one of the
/// ranges [`visible_byte_ranges`] answers, and a frame of several shown ranges
/// paints each through a call of its own. A span that ends before
/// `visible` or is empty paints nothing, and the rest clip to `visible`. Each
/// paints through [`paint_offset_range`], which merges the style so the
/// underlined span keeps its syntax background.
///
/// The live grid passes the spans that the cache bounds keep for the viewport.
/// A pooled page passes the spans of its own rows from the list that the gutter
/// refresh resolved, since a page renders off the run loop.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_diagnostic_spans(
    spans: Vec<ResolvedDiag>,
    scratch: &mut DiagnosticPaintScratch,
    visible: Range<usize>,
    rope: &Rope,
    snapshot: &DisplaySnapshot,
    theme: &Theme,
    fallback_style: Style,
    scroll_row: u32,
    end_row: u32,
    inner: Rect,
    right: u16,
    bottom: u16,
    buf: &mut Buffer,
    mut undercurls: Option<&mut UndercurlBatch>,
    colors: Option<&SeverityColors>,
    dim: f32,
) {
    // An Unnecessary-tagged span below error severity blends the cell's syntax
    // fg toward this background rather than overwriting it. It resolves once,
    // and the dedup set keeps overlapping muted spans from double-blending a
    // shared cell.
    let mute_bg = style_rgb(fallback_style.bg.or_else(|| {
        theme
            .try_get(stoat_state::theme::scope::UI_BACKGROUND)
            .and_then(|s| s.bg)
    }));
    let DiagnosticPaintScratch {
        ordered,
        muted_cells,
        runs,
    } = scratch;
    muted_cells.clear();

    // Only the spans that overlap the viewport paint a cell, and the caller bounds
    // which those are at both ends. Paint them least-severe first so the worst
    // severity lands last, on top, for both the cell foreground and the
    // collected undercurl spans. rust-analyzer can publish a WARNING and a HINT
    // over the same `unused` in any order, and publish order alone would let the
    // hint's grey win.
    ordered.clear();
    ordered.extend(
        spans
            .into_iter()
            .filter(|s| s.start < s.end && s.end > visible.start),
    );
    ordered.sort_by_key(|s| Reverse(severity_rank(s.severity)));

    // Collect the painted runs only when the undercurl overlay is live. The
    // overlay re-stamps each run with the line its span draws.
    let collect = undercurls.is_some() && colors.is_some();

    for diag in &*ordered {
        let sev = diag.severity;
        // Clip to the visible bytes so offscreen columns are never walked. The
        // clamped range paints exactly the on-screen cells `paint_offset_range`
        // would have kept anyway.
        let start = diag.start.max(visible.start);
        let end = diag.end.min(visible.end);
        if start >= end {
            continue;
        }
        if diag.unnecessary
            && matches!(
                sev,
                DiagnosticSeverity::HINT
                    | DiagnosticSeverity::INFORMATION
                    | DiagnosticSeverity::WARNING
            )
        {
            // Unused or inactive code mutes each cell's syntax fg toward the
            // background rather than recoloring it, a tagged warning such as an
            // unused variable included. The overlay draws a dotted line under
            // it in the hint color, muted as far as the text. The dedup set
            // blends a cell shared by overlapping Unnecessary spans exactly once.
            let grey = theme.get(severity_scope(sev));
            runs.clear();
            paint_offset_range(
                rope,
                snapshot,
                start..end,
                None,
                &mut |x, y, cell| {
                    if !muted_cells.insert((x, y)) {
                        return;
                    }
                    match (mute_bg, cell.fg) {
                        (Some(bg), Color::Rgb(r, g, b)) => {
                            let [mr, mg, mb] = mute_rgb([r, g, b], bg);
                            cell.set_fg(Color::Rgb(mr, mg, mb));
                        },
                        _ => {
                            cell.set_style(grey);
                        },
                    }
                },
                scroll_row,
                end_row,
                inner,
                right,
                bottom,
                buf,
                collect.then_some(&mut *runs),
            );
            if let (Some(undercurls), Some(colors)) = (undercurls.as_deref_mut(), colors) {
                let hint = match mute_bg {
                    Some(bg) => mute_rgb(colors.hint, bg),
                    None => colors.hint,
                };
                push_undercurl_runs(undercurls, runs, hint, mute_bg, dim, UnderlineKind::Dotted);
            }
            continue;
        }

        let style = theme
            .get(severity_scope(sev))
            .add_modifier(Modifier::UNDERLINED);

        runs.clear();
        paint_offset_range(
            rope,
            snapshot,
            start..end,
            None,
            &mut |_, _, cell| {
                cell.set_style(style);
            },
            scroll_row,
            end_row,
            inner,
            right,
            bottom,
            buf,
            collect.then_some(&mut *runs),
        );
        if let (Some(undercurls), Some(colors)) = (undercurls.as_deref_mut(), colors) {
            push_undercurl_runs(
                undercurls,
                runs,
                severity_color(sev, colors),
                mute_bg,
                dim,
                severity_underline(sev),
            );
        }
    }
}

/// Queue each of `runs` as an undercurl span that draws `style` in `color`,
/// blended toward `bg` by `dim` for an unfocused pane.
fn push_undercurl_runs(
    undercurls: &mut UndercurlBatch,
    runs: &[(u16, u16, u16)],
    color: [u8; 3],
    bg: Option<[u8; 3]>,
    dim: f32,
    style: UnderlineKind,
) {
    let color = match bg {
        Some(bg) if dim > 0.0 => dim_rgb(color, bg, dim),
        _ => color,
    };
    for &(x, y, len) in runs {
        undercurls.push(x, y, len, color, style);
    }
}

/// Paint each visible line's diagnostic as a message after the line's text.
///
/// A line shows the first message line of the worst diagnostic that starts on
/// it, italic in the severity color, [`EOL_MESSAGE_GAP`] cells past its text.
/// A span over many lines prints once, on the line it starts. The cursor's line
/// reads `cursor.readout` instead, so a span the cursor sits inside still reads
/// out there.
///
/// `spans` are the buffer's resolved diagnostics in start order, and `messages`
/// holds the first message line of each by its index. A soft-wrapped line
/// prints after its last row, and a message that reaches the pane's right edge
/// ends in an ellipsis.
///
/// A line of `noted`, sorted, prints no message, since its line-end note
/// stands where the message would.
///
/// Under `line:column` numbering each row that a layout inlay opens prints as
/// a line of its own. A message prints after the row that shows its
/// diagnostic's first byte, so a span prints once however many rows its line
/// takes. A span reaching the cursor's line from above reads out after the
/// row that shows the line's first byte. `noted` holds buffer lines under
/// both numberings, so a note on any row of a line holds back the messages of
/// all its rows.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_line_diagnostics(
    spans: &[ResolvedDiag],
    messages: &[Box<str>],
    cursor: EolCursor,
    noted: &[u32],
    theme: &Theme,
    snapshot: &DisplaySnapshot,
    scroll_row: u32,
    end_row: u32,
    inner: Rect,
    right: u16,
    buf: &mut Buffer,
) {
    let picks = match snapshot.gutter_numbering() {
        GutterNumbering::Line | GutterNumbering::Records => {
            line_end_diagnostics(spans, cursor, snapshot, scroll_row, end_row)
        },
        GutterNumbering::LineColumn => {
            row_end_diagnostics(spans, cursor, snapshot, scroll_row, end_row)
        },
    };

    for (display_row, line, found) in picks {
        if noted.binary_search(&line).is_ok() {
            continue;
        }
        let Some(found) = found.filter(|found| Some(found.index) != cursor.suppress) else {
            continue;
        };

        let message = messages.get(found.index).map_or("", AsRef::as_ref);
        let style = theme
            .get(severity_scope(found.severity))
            .add_modifier(Modifier::ITALIC);
        let x = u32::from(inner.x) + snapshot.line_len(display_row) + EOL_MESSAGE_GAP;
        let y = inner.y + (display_row - scroll_row) as u16;
        paint_clipped_message(buf, message, x, y, right, style);
    }
}

/// The diagnostic that each line in `scroll_row..end_row` prints under line
/// numbering, with the display row that ends the line and the line.
///
/// A line prints the worst diagnostic that starts on it, and the cursor's line
/// prints `cursor.readout`. See [`paint_line_diagnostics`] for the painting.
fn line_end_diagnostics(
    spans: &[ResolvedDiag],
    cursor: EolCursor,
    snapshot: &DisplaySnapshot,
    scroll_row: u32,
    end_row: u32,
) -> Vec<(u32, u32, Option<ResolvedDiag>)> {
    let line_ends = line_end_rows(snapshot, scroll_row, end_row);
    let lines: Vec<u32> = line_ends.iter().map(|&(_, line)| line).collect();
    let starts = line_start_diagnostics(spans, &lines);

    line_ends
        .into_iter()
        .zip(starts)
        .map(|((row, line), start)| {
            // Containment is by line rather than by offset, so a diagnostic
            // reaching the cursor's line from anywhere on it wins the readout.
            let found = match line == cursor.line {
                true => cursor.readout,
                false => start,
            };
            (row, line, found)
        })
        .collect()
}

/// The diagnostic that each row in `scroll_row..end_row` prints under
/// `line:column` numbering, with the display row that ends the row and the
/// buffer line it shows.
///
/// A row prints the worst diagnostic whose first byte it shows, and a tie
/// goes to the earliest span. A row that soft-wraps prints after its last wrap
/// row. A span reaching the cursor's line from above prints in place of the
/// pick of the row that shows the line's first byte.
///
/// A message's row depends on the snapshot alone and not on
/// `scroll_row..end_row`, so a pooled page prints each message on the row
/// the live grid prints it on.
fn row_end_diagnostics(
    spans: &[ResolvedDiag],
    cursor: EolCursor,
    snapshot: &DisplaySnapshot,
    scroll_row: u32,
    end_row: u32,
) -> Vec<(u32, u32, Option<ResolvedDiag>)> {
    // A view that opens partway into a soft-wrapped row ends that row in
    // view, so the scan reaches back to the row's first wrap row for the spans
    // it prints. Rows past the last read as wrap continuations, so the walk
    // starts at the last row at most.
    let first_row = {
        let last = snapshot.line_count().saturating_sub(1);
        (0..=scroll_row.min(last))
            .rev()
            .find(|&row| !snapshot.is_wrap_continuation(row))
            .unwrap_or(0)
    };
    let mut starts: BTreeMap<u32, ResolvedDiag> = BTreeMap::new();
    for bytes in visible_byte_ranges(snapshot, first_row, end_row) {
        let first = spans.partition_point(|span| span.start < bytes.start);
        let starting = spans[first..]
            .iter()
            .take_while(|span| span.start < bytes.end);
        for span in starting {
            starts
                .entry(line_marks::row_end_of(snapshot, span.start))
                .and_modify(|held| {
                    if severity_rank(span.severity) < severity_rank(held.severity) {
                        *held = *span;
                    }
                })
                .or_insert(*span);
        }
    }

    // A readout that starts on the cursor's line is the worst span starting
    // there, so the row that shows its first byte picks it already.
    let readout_row = cursor
        .readout
        .filter(|readout| readout.start_line < cursor.line)
        .map(|_| {
            let line_start = snapshot
                .buffer_snapshot()
                .rope()
                .point_to_offset(Point::new(cursor.line, 0));
            line_marks::row_end_of(snapshot, line_start)
        });

    line_end_rows(snapshot, scroll_row, end_row)
        .into_iter()
        .map(|(row, line)| {
            let found = match Some(row) == readout_row {
                true => cursor.readout,
                false => starts.get(&row).copied(),
            };
            (row, line, found)
        })
        .collect()
}

/// The display rows in `scroll_row..end_row` that end a buffer line, each with
/// the line it ends.
///
/// A soft-wrapped line ends on its last row, and a block row ends no line.
pub(crate) fn line_end_rows(
    snapshot: &DisplaySnapshot,
    scroll_row: u32,
    end_row: u32,
) -> Vec<(u32, u32)> {
    let last_row = snapshot.line_count().saturating_sub(1);
    (scroll_row..end_row)
        .filter_map(|row| match snapshot.classify_row(row) {
            BlockRowKind::BufferRow { buffer_row } => Some((row, buffer_row)),
            BlockRowKind::Block { .. } => None,
        })
        .filter(|&(row, _)| row >= last_row || !snapshot.is_wrap_continuation(row + 1))
        .collect()
}

/// Write `message` from the cell at `(x, y)` up to `right`, with an ellipsis in
/// the last cell when the message does not fit.
///
/// A control char of the message, which a server's diagnostic can hold, draws
/// as its picture.
pub(crate) fn paint_clipped_message(
    buf: &mut Buffer,
    message: &str,
    x: u32,
    y: u16,
    right: u16,
    style: Style,
) {
    let Some(room) = u32::from(right).checked_sub(x) else {
        return;
    };
    let shown = fitted_cells(message, room as usize);
    write_cells(&shown, x as u16..right, y, style, buf);
}

/// Place a `w`x`h` popover for a span whose start sits at cell `(anchor_col,
/// anchor_row)`, clamped inside `pane`.
///
/// The box sits one row below the span, flipping to sit above it when it would
/// cross the pane's bottom edge, and shifts left to stay within the right edge.
fn popover_rect(anchor_col: u16, anchor_row: u16, w: u16, h: u16, pane: Rect) -> Rect {
    let w = w.min(pane.width);
    let h = h.min(pane.height);

    let max_x = (pane.x + pane.width).saturating_sub(w);
    let x = anchor_col.clamp(pane.x, max_x.max(pane.x));

    let below = anchor_row.saturating_add(1);
    let y = if below.saturating_add(h) <= pane.y + pane.height {
        below
    } else {
        anchor_row.saturating_sub(h)
    };
    let max_y = (pane.y + pane.height).saturating_sub(h);
    let y = y.clamp(pane.y, max_y.max(pane.y));

    Rect {
        x,
        y,
        width: w,
        height: h,
    }
}

/// Place a `w` by `h` popover near `(anchor_col, anchor_row)` within `pane`
/// without covering the `cursor` cell.
///
/// Tries [`popover_rect`]'s below-the-anchor placement first, then above the
/// anchor, then a horizontal dodge to the left and right of the cursor column
/// at the below placement's row. Returns [`None`] when every candidate still
/// covers the cursor, since keeping the cursor visible outranks showing the
/// popover. With no `cursor`, this is [`popover_rect`].
fn popover_rect_avoiding(
    anchor_col: u16,
    anchor_row: u16,
    w: u16,
    h: u16,
    pane: Rect,
    cursor: Option<(u16, u16)>,
) -> Option<Rect> {
    let below = popover_rect(anchor_col, anchor_row, w, h, pane);
    let Some((cursor_col, cursor_row)) = cursor else {
        return Some(below);
    };
    let cursor = Position::new(cursor_col, cursor_row);
    if !below.contains(cursor) {
        return Some(below);
    }

    let w = w.min(pane.width);
    let h = h.min(pane.height);

    let above = {
        let max_y = (pane.y + pane.height).saturating_sub(h);
        Rect {
            x: below.x,
            y: anchor_row
                .saturating_sub(h)
                .clamp(pane.y, max_y.max(pane.y)),
            width: w,
            height: h,
        }
    };
    if !above.contains(cursor) {
        return Some(above);
    }

    let max_x = (pane.x + pane.width).saturating_sub(w);
    let left = Rect {
        x: cursor_col
            .saturating_sub(w)
            .clamp(pane.x, max_x.max(pane.x)),
        y: below.y,
        width: w,
        height: h,
    };
    if !left.contains(cursor) {
        return Some(left);
    }

    if cursor_col.saturating_add(1).saturating_add(w) <= pane.x + pane.width {
        let right = Rect {
            x: cursor_col + 1,
            y: below.y,
            width: w,
            height: h,
        };
        if !right.contains(cursor) {
            return Some(right);
        }
    }

    None
}

/// Scale each channel of `rgb` to 82% to darken a fill roughly 18% below the
/// editor background, so a popover reads as a raised surface over the text.
fn darken(rgb: [u8; 3]) -> [u8; 3] {
    rgb.map(|c| (c as u16 * 82 / 100) as u8)
}

/// The `IconKind` for a severity. Hint has no icon of its own and shares Info's.
fn icon_kind(sev: DiagnosticSeverity) -> IconKind {
    match sev {
        DiagnosticSeverity::ERROR => IconKind::Error,
        DiagnosticSeverity::WARNING => IconKind::Warning,
        DiagnosticSeverity::INFORMATION | DiagnosticSeverity::HINT => IconKind::Info,
        _ => IconKind::Error,
    }
}

/// The `&str` prefix of `s` up to `max` characters, respecting UTF-8 boundaries.
fn clip_chars(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((byte, _)) => &s[..byte],
        None => s,
    }
}

/// The colors a diagnostic popover draws in.
struct PopoverColors {
    fill: [u8; 3],
    border: [u8; 3],
    /// The message lines.
    text: [u8; 3],
    /// The severity word at the right of the header.
    muted: [u8; 3],
    /// The header's name for the diagnostic, and the icon beside it.
    severity: [u8; 3],
}

/// Render `diag` as a floating popover anchored at `(anchor_col, anchor_row)`,
/// with a severity icon in its first cell. Returns whether it rendered.
///
/// A header row names the diagnostic by [`popover_title`] in the severity
/// color at bold weight, with the severity word at its right in the muted
/// color. The first four message lines follow in the text color. Every line
/// clips at [`POPOVER_COLUMNS`] characters.
///
/// The box is sized to fit and placed by [`popover_rect_avoiding`] so it never
/// covers `cursor_cell`. A message with no text, or a popover with nowhere to
/// go that clears the cursor, draws nothing.
#[allow(clippy::too_many_arguments)]
fn render_diagnostic_popover(
    scene: &mut ApcScene,
    buf: &mut Buffer,
    diag: &lsp_types::Diagnostic,
    colors: &PopoverColors,
    anchor_col: u16,
    anchor_row: u16,
    pane: Rect,
    cursor_cell: Option<(u16, u16)>,
) -> bool {
    let lines: Vec<&str> = diag
        .message
        .lines()
        .take(4)
        .map(|l| clip_chars(l, POPOVER_COLUMNS))
        .collect();
    if lines.iter().all(|l| l.is_empty()) {
        return false;
    }

    let sev = diag.severity.unwrap_or(DiagnosticSeverity::ERROR);
    let word = severity_word(sev);
    // Two blank cells at least keep the name off the severity word.
    let title = popover_title(diag);
    let title = clip_chars(&title, POPOVER_COLUMNS.saturating_sub(word.len() + 2));
    let title_len = title.chars().count();
    let longest = lines
        .iter()
        .map(|l| l.chars().count())
        .chain([title_len + 2 + word.len()])
        .max()
        .unwrap_or(0);

    // Prefix each line with the icon cell and a one-cell gap. The box is still
    // sized from the unprefixed longest line, so w and h stay unchanged and the
    // icon cell falls inside the one-cell content inset.
    let gap = longest - title_len - word.len();
    let mut content = format!("  {title}{:gap$}{word}", "");
    for line in &lines {
        content.push_str("\n  ");
        content.push_str(line);
    }
    let spans = [
        PopoverSpan {
            line: 0,
            start: 2,
            len: title_len as u16,
            fg: colors.severity,
            bold: true,
        },
        PopoverSpan {
            line: 0,
            start: (2 + longest - word.len()) as u16,
            len: word.len() as u16,
            fg: colors.muted,
            bold: false,
        },
    ];

    let w = (longest as u16).saturating_add(4);
    let h = (lines.len() as u16).saturating_add(3);
    let Some(rect) = popover_rect_avoiding(anchor_col, anchor_row, w, h, pane, cursor_cell) else {
        return false;
    };
    if rect.width < 3 || rect.height < 3 {
        return false;
    }

    // A popover and an icon take no nudge, so over a pane's risen rows each
    // lifts its own offset as far as the rows rise.
    let rise = scene.cell_rise();
    let lift = scene
        .pixel_rows()
        .map_or(0, |(_, scale)| (f32::from(rise) / scale).round() as i16);
    Popover {
        fill: colors.fill,
        border: colors.border,
        content_fg: colors.text,
        scale: 1,
        offset: [3, 6 - lift],
        bold: false,
        chrome: PopoverChrome::CARD,
        center: false,
        content: &content,
        spans: &spans,
    }
    .render(rect, buf, scene);
    Icon {
        kind: icon_kind(sev),
        color: colors.severity,
        size: 1,
        offset: [3, 6 - rise],
    }
    .render(
        Rect {
            x: rect.x + 1,
            y: rect.y + 1,
            width: 1,
            height: 1,
        },
        buf,
        scene,
    );
    true
}

/// The popover colors `theme` gives a diagnostic of `severity` color over an
/// editor background of `editor_bg`.
///
/// A theme without `ui.popover` fills the box a shade darker than the editor
/// and borders it in the severity color. Text that the theme leaves without an
/// RGB color takes the severity color.
fn popover_colors(theme: &Theme, severity: [u8; 3], editor_bg: [u8; 3]) -> PopoverColors {
    let popover = theme.try_get(stoat_state::theme::scope::UI_POPOVER);
    let text = style_rgb(theme.get(stoat_state::theme::scope::UI_TEXT_DIM).fg).unwrap_or(severity);
    PopoverColors {
        fill: popover
            .and_then(|style| style_rgb(style.bg))
            .unwrap_or_else(|| darken(editor_bg)),
        border: popover
            .and_then(|style| style_rgb(style.fg))
            .unwrap_or(severity),
        text,
        muted: style_rgb(theme.get(stoat_state::theme::scope::UI_TEXT_MUTED).fg).unwrap_or(text),
        severity,
    }
}

/// The name a diagnostic's popover header gives it, from its source and code.
///
/// The two join as `source::code`, unless the code already leads with the
/// source that way, as a clippy lint's code does. A diagnostic with one of the
/// two shows that one, and one with neither shows no name.
fn popover_title(diag: &lsp_types::Diagnostic) -> String {
    let code = diag.code.as_ref().map(|code| match code {
        lsp_types::NumberOrString::Number(number) => number.to_string(),
        lsp_types::NumberOrString::String(text) => text.clone(),
    });
    match (diag.source.as_deref(), code) {
        (Some(source), Some(code))
            if code
                .strip_prefix(source)
                .is_some_and(|rest| rest.starts_with("::")) =>
        {
            code
        },
        (Some(source), Some(code)) => format!("{source}::{code}"),
        (Some(source), None) => source.to_owned(),
        (None, code) => code.unwrap_or_default(),
    }
}

/// The word a popover header names `sev` by.
fn severity_word(sev: DiagnosticSeverity) -> &'static str {
    match sev {
        DiagnosticSeverity::WARNING => "warning",
        DiagnosticSeverity::INFORMATION => "info",
        DiagnosticSeverity::HINT => "hint",
        _ => "error",
    }
}

/// Paint `style` over every character cell in the buffer byte range `range`,
/// skipping newlines, the rows that shown ranges hide, and `skip_offset` when
/// it is set.
///
/// `skip_offset` is the cursor offset during selection painting, which the
/// caller renders separately. Diagnostic painting passes `None`.
///
/// The display anchor is resolved once per buffer-row segment via
/// [`DisplaySnapshot::buffer_to_display`]. On a row with no folds, inlays, or
/// soft wrap the display column is the tab-expanded buffer column, so the
/// segment advances one cell at a time through
/// [`tab_map::advance_column_for_char`] instead of re-resolving each character.
/// Re-resolving walks the whole row prefix, so the per-character path is
/// quadratic in the row length. It is kept only for rows carrying folds,
/// inlays, or soft wrap, where the display column is not a simple accumulation.
///
/// `runs` collects the painted cells as `(x, y, len)` runs of horizontally
/// adjacent same-row cells, appended as they are painted. Cells arrive left to
/// right within each display row and cover every column a character occupies,
/// so adjacency breaks only where the paint itself does. That is a row change
/// or `skip_offset`, and both are where an undercurl drawn from these runs
/// should break too. A wide character or a tab contributes all of its columns
/// to one run rather than starting a new one after each.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_offset_range(
    rope: &Rope,
    snapshot: &DisplaySnapshot,
    range: Range<usize>,
    skip_offset: Option<usize>,
    apply: &mut dyn FnMut(u16, u16, &mut Cell),
    scroll_row: u32,
    end_row: u32,
    inner: Rect,
    right: u16,
    bottom: u16,
    buf: &mut Buffer,
    mut runs: Option<&mut Vec<(u16, u16, u16)>>,
) {
    // A fold moves everything after it, so rows from the first one on go the
    // general way whether or not they hold a fold themselves. Rows above it are
    // untouched. Inlays only shift the row they sit on, so that check is per
    // segment rather than against the whole buffer.
    let first_fold_row = snapshot.fold_snapshot().first_fold_row();
    let inlay_snapshot = snapshot.inlay_snapshot();
    let any_inlays = inlay_snapshot.has_inlays();
    let tab_size = snapshot.tab_snapshot().tab_size();
    let max_expansion_column = snapshot.tab_snapshot().max_expansion_column();
    let line_count = snapshot.line_count();

    // `cells` is how far the character moves the column, so a wide glyph
    // washes both of its columns rather than leaving the right one bare, and a
    // tab covers every column up to its stop. A combining mark moves it none
    // and paints none, the cell it shares having been covered by the character
    // it sits on.
    let mut paint = |display_row: u32, display_col: u32, cells: u32| {
        if display_row < scroll_row || display_row >= end_row {
            return;
        }
        let y = inner.y + (display_row - scroll_row) as u16;
        for step in 0..cells {
            // Widened, since a caller is free to hand in a column past what the
            // coordinate holds. Narrowing first would wrap it onto a cell the
            // pane does show.
            let x = u32::from(inner.x) + display_col + step;
            if x < u32::from(right) && y < bottom {
                let x = x as u16;
                apply(x, y, &mut buf[(x, y)]);
                if let Some(runs) = runs.as_deref_mut() {
                    match runs.last_mut() {
                        Some(last) if last.1 == y && last.0 + last.2 == x => last.2 += 1,
                        _ => runs.push((x, y, 1)),
                    }
                }
            }
        }
    };

    let mut offset = range.start;
    let mut chars = rope.chars_at(offset);

    'segments: while offset < range.end {
        let point = rope.offset_to_point(offset);
        // The fold and inlay layers count the rows of the shown text, and a
        // hidden row has no cell to paint.
        let Some(layer_row) = snapshot.layer_row(point.row) else {
            offset += (rope.line_len(point.row) - point.column) as usize + 1;
            if offset < range.end {
                chars = rope.chars_at(offset);
            }
            continue;
        };
        let display = snapshot.buffer_to_display(point);
        let single_display_row = !snapshot.is_wrap_continuation(display.row)
            && (display.row + 1 >= line_count || !snapshot.is_wrap_continuation(display.row + 1));

        // Neither a fold before this row nor an inlay on it, so the row's
        // characters land where the buffer says and the column can be
        // accumulated rather than resolved.
        let accumulable_row = first_fold_row.is_none_or(|fold_row| layer_row < fold_row)
            && !(any_inlays && inlay_snapshot.has_inlays_in_row_range(layer_row..layer_row + 1));
        if accumulable_row && single_display_row {
            let row = display.row;
            let mut col = display.column;
            loop {
                if offset >= range.end {
                    break 'segments;
                }
                let Some(ch) = chars.next() else {
                    break 'segments;
                };
                if ch == '\n' {
                    offset += 1;
                    continue 'segments;
                }
                let start_col = col;
                tab_map::advance_column_for_char(&mut col, ch, tab_size, max_expansion_column);
                if Some(offset) != skip_offset {
                    paint(row, start_col, col - start_col);
                }
                offset += ch.len_utf8();
            }
        } else if accumulable_row {
            // A soft-wrapped row rebases its columns per display row, so the
            // accumulated column is not the display one and each character has
            // to be placed. The accumulation still pays off: it is the
            // tab-expanded column, which is the leg of the resolution that
            // walks the row from its start.
            let tab_point = snapshot.buffer_to_tab_point(point);
            let tab_row = tab_point.row();
            let mut tab_col = tab_point.column();
            let mut char_point = point;
            loop {
                if offset >= range.end {
                    break 'segments;
                }
                let Some(ch) = chars.next() else {
                    break 'segments;
                };
                if ch == '\n' {
                    offset += 1;
                    continue 'segments;
                }
                let start_col = tab_col;
                tab_map::advance_column_for_char(&mut tab_col, ch, tab_size, max_expansion_column);
                if Some(offset) != skip_offset {
                    let display = snapshot.tab_to_display(TabPoint::new(tab_row, start_col));
                    debug_assert_eq!(
                        display,
                        snapshot.buffer_to_display(char_point),
                        "the accumulated tab column places the character where its buffer point does"
                    );
                    let mut end_col = display.column;
                    tab_map::advance_column_for_char(
                        &mut end_col,
                        ch,
                        tab_size,
                        max_expansion_column,
                    );
                    paint(display.row, display.column, end_col - display.column);
                }
                offset += ch.len_utf8();
                char_point.column += ch.len_utf8() as u32;
            }
        } else {
            // Carried from the segment head rather than re-derived per
            // character. A point's column counts bytes, so a character moves it
            // by its own encoded length. A newline ends the segment, so the
            // row never has to advance here.
            let mut char_point = point;
            loop {
                if offset >= range.end {
                    break 'segments;
                }
                let Some(ch) = chars.next() else {
                    break 'segments;
                };
                if ch == '\n' {
                    offset += 1;
                    continue 'segments;
                }
                if Some(offset) != skip_offset {
                    let display = snapshot.buffer_to_display(char_point);
                    // Advanced from the character's own column rather than from
                    // zero, since a tab's width is the distance to its stop.
                    let mut end_col = display.column;
                    tab_map::advance_column_for_char(
                        &mut end_col,
                        ch,
                        tab_size,
                        max_expansion_column,
                    );
                    paint(display.row, display.column, end_col - display.column);
                }
                offset += ch.len_utf8();
                char_point.column += ch.len_utf8() as u32;
            }
        }
    }
}

/// Whether a cursor at `cursor` can land on a row drawn from `visible`, one of
/// the ranges [`visible_byte_ranges`] answers.
///
/// `visible.end` is the offset where the row after the range begins, so a
/// cursor sitting exactly there is on that row and not drawn from this range.
/// Unless the range runs past the last row, where that offset is the rope's
/// end instead and a cursor there is on the range's last row.
///
/// Answering yes for a cursor that turns out to be off screen costs a display
/// conversion and paints nothing, which is what the caller did for every cursor
/// before. Answering no for one that is on screen would lose it, so the buffer
/// end is the case to get right.
fn cursor_reaches_viewport(cursor: usize, visible: &Range<usize>, rope_len: usize) -> bool {
    if cursor < visible.start {
        return false;
    }
    cursor < visible.end || (cursor == visible.end && visible.end == rope_len)
}

/// The real bytes that display rows `scroll_row..end_row` show, one range per
/// shown range they reach, in display order.
///
/// With no ranges shown this is the one range from the start of the first row
/// to the start of the row after the last. Rows beyond the buffer resolve to
/// the rope length, so every range is valid to slice. A row inside a block
/// resolves to the first buffer row below it, since a block holds no buffer
/// bytes.
///
/// See also:
/// - [`DisplaySnapshot::shown_byte_ranges`] for where each range ends.
pub fn visible_byte_ranges(
    snapshot: &DisplaySnapshot,
    scroll_row: u32,
    end_row: u32,
) -> Vec<Range<usize>> {
    snapshot.shown_byte_ranges(scroll_row..end_row)
}

/// The rows of the cursor's line that the editor fills behind its text.
///
/// Under line numbering the fill covers every display row of the cursor's
/// buffer line, so a soft-wrapped line fills whole beside its one number.
/// Under `line:column` numbering every row carries a label of its own, so the
/// fill covers the cursor's display row alone, beside the label it belongs to.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct CursorLine {
    /// The cursor's 1-based buffer line.
    pub line: u32,
    /// The cursor's display row under `line:column` numbering, or `None` under
    /// line numbering, where the fill covers the whole line.
    pub row: Option<u32>,
}

impl CursorLine {
    /// The cursor line of `editor`, with its display row read from
    /// `snapshot`, or `None` where [`editor_cursor_position`] reports no
    /// cursor.
    pub(crate) fn of(editor: &EditorState, snapshot: &DisplaySnapshot) -> Option<CursorLine> {
        let (line, column) = editor_cursor_position(editor)?;
        let row = (snapshot.gutter_numbering() == GutterNumbering::LineColumn).then(|| {
            snapshot
                .buffer_to_display(Point::new(line - 1, column - 1))
                .row
        });
        Some(CursorLine { line, row })
    }

    /// The display rows the fill covers.
    pub(crate) fn rows(self, snapshot: &DisplaySnapshot) -> Range<u32> {
        match self.row {
            Some(row) => row..row + 1,
            None => line_display_rows(snapshot, self.line),
        }
    }
}

/// The 1-based line and column of `editor`'s newest cursor, or `None` for a
/// review view, which has no single cursor to report.
///
/// Reads the buffer rather than a display snapshot. Where an anchor lands and
/// what row an offset is on are buffer facts, so the fold, wrap, and block
/// mapping a display snapshot would sync are all beside the point. That matters
/// because this runs per pane per frame from the status bar.
pub fn editor_cursor_position(editor: &EditorState) -> Option<(u32, u32)> {
    let buffer = editor.display_map.buffer_snapshot();
    let sel = editor.selections.newest_anchor();
    let rope = buffer.rope();
    let cursor = cursor_offset(
        rope,
        buffer.resolve_anchor(&sel.tail()),
        buffer.resolve_anchor(&sel.head()),
    );
    let point = rope.offset_to_point(cursor);
    Some((point.row + 1, point.column + 1))
}

/// The display rows that 1-based buffer line `line` shows on, from the row of
/// its first character to the row of its last.
///
/// A folded line is the one row its fold shows on, and the block rows below a
/// line are not its own.
pub(crate) fn line_display_rows(snapshot: &DisplaySnapshot, line: u32) -> Range<u32> {
    let row = line.saturating_sub(1);
    let len = snapshot.buffer_snapshot().rope().line_len(row);
    let first = snapshot.buffer_to_display(Point::new(row, 0)).row;
    let last = snapshot.buffer_to_display(Point::new(row, len)).row;
    first..last + 1
}

#[cfg(test)]
mod tests {
    use super::RowSeverity;
    use lsp_types::{Diagnostic, DiagnosticSeverity, NumberOrString};
    use ratatui::{
        buffer::{Buffer, Cell},
        layout::Rect,
        style::{Color, Modifier, Style},
    };
    use std::{
        array, iter,
        ops::{Range, RangeInclusive},
        sync::{Arc, RwLock},
    };
    use stoat_config::WrapMode;
    use stoat_scheduler::{Executor, TestScheduler};
    use stoat_state::{
        buffer::{BufferId, TextBuffer},
        diagnostic_spans::{EolCursor, ResolvedDiag},
        diff_map::{DiffHunkStatus, GutterMark},
        display_map::{
            BlockPlacement, BlockProperties, BlockStyle, Crease, FoldPlaceholder, GutterNumbering,
            HighlightKey, HighlightLayer, HighlightStyle, InlayKind, PreviewPart, PreviewText,
        },
        editor_state::EditorState,
        multi_buffer::ShownRange,
        test_fixture::mark,
        theme_colors::SeverityColors,
    };
    use stoat_text::{Bias, Point, SelectionGoal};
    use stoat_widgets::{
        ApcScene,
        gutter::{GutterLabel, GutterRow},
    };
    use stoatty_protocol::command::{Command, IconKind, decode_stream};

    /// The fill the cursor line tests paint in.
    const CURSOR_FILL: [u8; 3] = [27, 30, 36];

    /// A gutter entry for line `number`, `height` rows tall.
    fn numbered(number: u32, height: u16) -> GutterRow {
        GutterRow {
            number: Some(number),
            height,
            text_rows: 1,
            label: None,
        }
    }

    /// One single-row entry for each line in `numbers`.
    fn single_rows(numbers: RangeInclusive<u32>) -> Vec<GutterRow> {
        numbers.map(|number| numbered(number, 1)).collect()
    }

    /// Line 1, then line 2 soft-wrapped onto a second row with a block row
    /// under it, then line 3. The wrap row adds a text row and the block row
    /// adds only height.
    #[test]
    fn fold_gutter_lines_numbers_and_folds_wraps_and_blocks() {
        use super::RowKind::{Block, LineStart, Wrap};
        let rows = [LineStart(0), LineStart(1), Wrap, Block, LineStart(2)];
        assert_eq!(
            super::fold_gutter_lines(&rows, 1),
            [
                numbered(1, 1),
                GutterRow {
                    text_rows: 2,
                    ..numbered(2, 3)
                },
                numbered(3, 1),
            ]
        );
    }

    /// A viewport opening on wrap rows of buffer line 7 attaches them to the
    /// lead entry, number 8, as its text rows.
    #[test]
    fn fold_gutter_lines_attaches_leading_continuations_to_lead() {
        use super::RowKind::{LineStart, Wrap};
        let rows = [Wrap, Wrap, LineStart(8)];
        assert_eq!(
            super::fold_gutter_lines(&rows, 8),
            [
                GutterRow {
                    text_rows: 2,
                    ..numbered(8, 2)
                },
                numbered(9, 1),
            ]
        );
    }

    /// A hidden-run row takes an unnumbered entry, and a block row under it
    /// opens another rather than joining a line.
    #[test]
    fn fold_gutter_lines_gives_a_detached_row_its_own_entry() {
        use super::RowKind::{Block, Detached, LineStart, Wrap};
        let rows = [LineStart(4), Wrap, Detached, Block, LineStart(0), Detached];
        let unnumbered = GutterRow {
            number: None,
            height: 1,
            text_rows: 1,
            label: None,
        };
        assert_eq!(
            super::fold_gutter_lines(&rows, 1),
            [
                GutterRow {
                    text_rows: 2,
                    ..numbered(5, 2)
                },
                unnumbered,
                unnumbered,
                numbered(1, 1),
                unnumbered,
            ]
        );
    }

    #[test]
    fn decimal_digits_counts_digits() {
        assert_eq!(
            [0, 9, 10, 99, 100, 1000].map(super::decimal_digits),
            [1, 1, 2, 2, 3, 4]
        );
    }

    /// The fallback gutter paints one glyph right of the number on every
    /// marked row. A change takes `▎`, and a deletion `▔`.
    #[test]
    fn fallback_gutter_paints_the_git_glyph_cell() {
        let theme = stoat_state::theme::Theme::empty();
        let folded = single_rows(1..=5);
        let diff_marks: std::collections::BTreeMap<u32, GutterMark> = (0u32..)
            .zip([
                mark(DiffHunkStatus::Modified),
                mark(DiffHunkStatus::Modified),
                mark(DiffHunkStatus::Modified),
                mark(DiffHunkStatus::Deleted),
                mark(DiffHunkStatus::Deleted),
            ])
            .collect();
        let area = Rect::new(0, 0, 12, 5);
        let mut buf = Buffer::empty(area);

        let width = super::draw_fallback_line_numbers(
            &folded,
            0,
            1,
            &RowSeverity::default(),
            None,
            &diff_marks,
            None,
            &[],
            None,
            area,
            &theme,
            &mut buf,
        );

        let row = |y: u16| (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>();
        assert_eq!(width, 4, "mark cell, one digit, the git glyph, and a gap");
        assert_eq!(
            (0..5).map(row).collect::<Vec<_>>(),
            [" 1▎ ", " 2▎ ", " 3▎ ", " 4▔ ", " 5▔ "],
            "the change glyph on each changed row and the deletion glyph on each deletion",
        );
    }

    /// An entry with no number leaves its row blank between two marked lines,
    /// and the line under it keeps its own row.
    #[test]
    fn fallback_gutter_leaves_an_unnumbered_row_blank() {
        let theme = stoat_state::theme::Theme::empty();
        let folded = [
            numbered(1, 1),
            GutterRow {
                number: None,
                height: 1,
                text_rows: 1,
                label: None,
            },
            numbered(2, 1),
        ];
        let diff_marks: std::collections::BTreeMap<u32, GutterMark> = (0u32..)
            .zip([
                mark(DiffHunkStatus::Modified),
                mark(DiffHunkStatus::Modified),
            ])
            .collect();
        let area = Rect::new(0, 0, 4, 3);
        let mut buf = Buffer::empty(area);

        super::draw_fallback_line_numbers(
            &folded,
            0,
            1,
            &RowSeverity::default(),
            None,
            &diff_marks,
            None,
            &[],
            None,
            area,
            &theme,
            &mut buf,
        );

        let row = |y: u16| (0..4).map(|x| buf[(x, y)].symbol()).collect::<String>();
        assert_eq!(
            (0..3).map(row).collect::<Vec<_>>(),
            [" 1▎ ", "    ", " 2▎ "]
        );
    }

    /// An editor over `text`, in a buffer of its own.
    fn editor_over(text: &str) -> EditorState {
        EditorState::new(
            BufferId::new(0),
            Arc::new(RwLock::new(TextBuffer::with_text(BufferId::new(0), text))),
            Executor::new(Arc::new(TestScheduler::new())),
            stoat_state::test_notify(),
        )
    }

    /// An editor over `text` under `line:column` numbering, with a layout
    /// inlay opening a row at each of `offsets`.
    fn laid_out_over(text: &str, offsets: &[usize]) -> EditorState {
        let mut editor = editor_over(text);
        let inlays = {
            let buffer = editor.display_map.buffer_snapshot();
            offsets
                .iter()
                .map(|&offset| {
                    let anchor = buffer.anchor_at(offset, Bias::Right);
                    (anchor, "\n".to_string(), InlayKind::Layout)
                })
                .collect()
        };
        editor.display_map.splice_inlays(Vec::new(), inlays);
        editor
            .display_map
            .set_gutter_numbering(GutterNumbering::LineColumn);
        editor
    }

    /// A one-row gutter entry for line `number`, labeled `label`.
    fn labeled(number: u32, label: &str) -> GutterRow {
        GutterRow {
            number: Some(number),
            height: 1,
            text_rows: 1,
            label: Some(GutterLabel::new(label)),
        }
    }

    /// Each row of a soft-wrapped line takes an entry of its own, labeled with
    /// the line and the character its first cell shows.
    ///
    /// At width 10 a continuation row stands four cells in, so it holds six
    /// characters. The first ten characters take two bytes each, so a byte
    /// column would label the later rows 21, 27, and 33.
    #[test]
    fn line_column_numbering_labels_each_wrap_row() {
        let mut editor = editor_over(&format!("{}abcdefghijklmno\nend", "\u{e9}".repeat(10)));
        editor.display_map.set_wrap_width(Some(10));
        editor
            .display_map
            .set_gutter_numbering(GutterNumbering::LineColumn);

        assert_eq!(
            super::gutter_geometry(&editor.display_map.snapshot(), 0, 5).0,
            [
                labeled(1, "1:1"),
                labeled(1, "1:11"),
                labeled(1, "1:17"),
                labeled(1, "1:23"),
                labeled(2, "2:1"),
            ]
        );
    }

    /// The number column reserves four characters past the line count's digits
    /// for a `line:column` label of a file of short lines, which are the colon
    /// and three column digits.
    #[test]
    fn line_column_numbering_widens_the_number_column() {
        let mut editor = editor_over(&"line\n".repeat(120));
        let mut digits = |numbering| {
            editor.display_map.set_gutter_numbering(numbering);
            super::gutter_width_digits(&editor.display_map.snapshot())
        };

        assert_eq!(
            [
                digits(GutterNumbering::Line),
                digits(GutterNumbering::LineColumn),
            ],
            [3, 7]
        );
    }

    /// Record numbering counts the lines between the brackets of an array from
    /// 1, in a column as wide as the numbers of its lines take.
    #[test]
    fn record_numbering_leaves_the_bracket_lines_blank() {
        let mut editor = editor_over("[\n  1,\n  2\n]");
        editor
            .display_map
            .set_gutter_numbering(GutterNumbering::Records);

        assert_eq!(
            super::gutter_geometry(&editor.display_map.snapshot(), 0, 4),
            (
                vec![
                    labeled(1, ""),
                    labeled(2, "1"),
                    labeled(3, "2"),
                    labeled(4, ""),
                ],
                2,
            )
        );
    }

    /// A `line:column` label column takes the digits of the column after the
    /// longest line, so a 999-character line and a 1,200-character line each
    /// widen it a character past a file of short lines, and a hundredth line
    /// widens it one more.
    #[test]
    fn a_long_line_widens_the_label_column() {
        let digits = |text: &str| {
            let mut editor = editor_over(text);
            editor
                .display_map
                .set_gutter_numbering(GutterNumbering::LineColumn);
            super::gutter_width_digits(&editor.display_map.snapshot())
        };
        let long = "x".repeat(1200);

        assert_eq!(
            [
                digits("ab\n"),
                digits(&"x".repeat(999)),
                digits(&long),
                digits(&format!("{long}{}", "\n".repeat(99))),
            ],
            [6, 7, 7, 8]
        );
    }

    /// Under line numbering a soft-wrapped line's wrap row counts toward its
    /// text rows, and the block row under the line adds height alone.
    #[test]
    fn line_numbering_counts_wrap_rows_as_text_rows() {
        let mut editor = editor_over("abcdefghijklmno\nend");
        editor.display_map.set_wrap_width(Some(10));
        editor
            .display_map
            .insert_blocks(vec![BlockProperties::from_text(
                BlockPlacement::Below(0),
                vec![String::new()],
                BlockStyle::Fixed,
            )]);

        assert_eq!(
            super::gutter_geometry(&editor.display_map.snapshot(), 0, 4).0,
            [
                GutterRow {
                    text_rows: 2,
                    ..numbered(1, 3)
                },
                numbered(2, 1),
            ]
        );
    }

    /// A gutter line takes its entry's text rows, which its hunk bar spans.
    #[test]
    fn a_component_line_carries_its_entry_text_rows() {
        let lines = super::gutter_component_lines(
            &[GutterRow {
                text_rows: 2,
                ..numbered(1, 3)
            }],
            0,
            &RowSeverity::default(),
            None,
            &Default::default(),
            (&distinct_mark_colors(), &no_severity()),
            None,
            None,
            &[],
            None,
            &[],
        );
        assert_eq!(
            lines
                .iter()
                .map(|line| (line.height, line.text_rows))
                .collect::<Vec<_>>(),
            [(3, 2)],
        );
    }

    /// Under relative numbering each line that shows takes one step, wherever
    /// the window opens.
    ///
    /// Lines 5 to 8 show above lines 1 to 4, with a hidden-run row between them.
    /// Line 5 wraps onto three rows, a block row stands under line 6, the cursor
    /// is on line 7, and a fold closes lines 2 to 4.
    #[test]
    fn relative_numbers_count_the_lines_that_show() {
        let text = "one\ntwo\nthree\nfour\na line that wraps\nsix\nseven\neight\n";
        let fifth = text.find("a line").expect("line 5");
        let shown = |range: Range<usize>, label: Option<&str>| ShownRange {
            range,
            label_above: label.map(Arc::from),
        };
        let mut editor = editor_over(text);
        let map = &mut editor.display_map;
        map.set_wrap_width(Some(10));
        map.set_shown_ranges(
            vec![
                shown(fifth..text.len(), None),
                shown(0..fifth, Some("hidden")),
            ],
            None,
        );
        map.fold(vec![Point::new(1, 1)..Point::new(3, 2)]);
        // The snapshot takes the ranges in first, since a block placed before
        // that falls to the first row.
        map.snapshot();
        map.insert_blocks(vec![BlockProperties::from_text(
            BlockPlacement::Below(1),
            vec![String::new()],
            BlockStyle::Fixed,
        )]);
        let snapshot = map.snapshot();

        let rows = snapshot.line_count();
        let numbers = |top: u32| -> Vec<u32> {
            super::gutter_component_lines(
                &super::gutter_geometry(&snapshot, top, rows - top).0,
                top,
                &RowSeverity::default(),
                None,
                &Default::default(),
                (&distinct_mark_colors(), &no_severity()),
                Some(super::gutter_steps(&snapshot, top, 2)),
                None,
                &[],
                None,
                &[],
            )
            .iter()
            .flat_map(|line| vec![line.number; usize::from(line.height)])
            .collect()
        };
        let whole = [2, 2, 2, 1, 1, 7, 1, 0, 2, 3];
        assert_eq!(
            (0..rows).map(numbers).collect::<Vec<_>>(),
            (0..whole.len())
                .map(|top| whole[top..].to_vec())
                .collect::<Vec<_>>(),
        );
    }

    /// A block row shows no character, so it lengthens the labeled entry above
    /// it, and a window opening on it gives it an unnumbered entry.
    #[test]
    fn line_column_numbering_folds_a_block_row_into_the_row_above() {
        let mut editor = editor_over("one\ntwo");
        editor
            .display_map
            .insert_blocks(vec![BlockProperties::from_text(
                BlockPlacement::Below(0),
                vec![String::new()],
                BlockStyle::Fixed,
            )]);
        editor
            .display_map
            .set_gutter_numbering(GutterNumbering::LineColumn);
        let snapshot = editor.display_map.snapshot();

        assert_eq!(
            [0, 1].map(|top| super::gutter_geometry(&snapshot, top, 3 - top).0),
            [
                vec![
                    GutterRow {
                        height: 2,
                        ..labeled(1, "1:1")
                    },
                    labeled(2, "2:1"),
                ],
                vec![
                    GutterRow {
                        number: None,
                        height: 1,
                        text_rows: 1,
                        label: None,
                    },
                    labeled(2, "2:1"),
                ],
            ]
        );
    }

    /// A hidden-run row takes an unnumbered entry of its own, so the gutter
    /// draws nothing over its hatch, where any other block row would lengthen
    /// the labeled entry above it.
    #[test]
    fn line_column_numbering_leaves_a_hidden_run_row_unnumbered() {
        let mut editor = editor_over("zero\none\ntwo\nthree");
        editor.display_map.set_shown_ranges(
            vec![
                ShownRange {
                    range: 0..5,
                    label_above: None,
                },
                ShownRange {
                    range: 9..13,
                    label_above: Some("line 3".into()),
                },
            ],
            None,
        );
        editor
            .display_map
            .set_gutter_numbering(GutterNumbering::LineColumn);

        assert_eq!(
            super::gutter_geometry(&editor.display_map.snapshot(), 0, 3).0,
            [
                labeled(1, "1:1"),
                GutterRow {
                    number: None,
                    height: 1,
                    text_rows: 1,
                    label: None,
                },
                labeled(3, "3:1"),
            ]
        );
    }

    /// The words after a lead are cut to the room the lead leaves in the pane,
    /// as a run and in cells. Both runs fade with the pane, and a theme with no
    /// color for a lead draws it in the label's.
    #[test]
    fn the_words_after_a_lead_take_the_room_it_leaves() {
        assert_label_draws(
            "$[0].items[1]\u{1f}order 10241",
            &[(114, "$[0].items[1]"), (336, "order 102")],
            "       $[0].items[1] order 102",
        );
        assert_label_draws(
            "streaming\u{1e}\u{b7} records arrive",
            &[(149, "streaming"), (307, "\u{b7} records ")],
            "         streaming \u{b7} records a",
        );
    }

    /// A record's id can hold any char, the one that ends a live lead too, and
    /// the path before it is the lead all the same.
    #[test]
    fn a_path_leads_an_id_that_holds_the_end_of_a_live_lead() {
        assert_label_draws(
            "$[0]\u{1f}order a\u{1e}b",
            &[(114, "$[0]"), (192, "order a\u{241e}b")],
            "       $[0] order ab",
        );
    }

    /// Assert that a pane 30 cells wide draws a hidden-run row under `label` as
    /// `runs`, each the column and the text of one, and that a plain terminal
    /// writes it as `cells`.
    ///
    /// The pane is half dimmed over black, and its theme colors the hatch and
    /// the label but no lead.
    #[track_caller]
    fn assert_label_draws(label: &str, runs: &[(i16, &str)], cells: &str) {
        let theme = {
            let src = r##"theme t { ui.hidden_run.fg = "#1b1d22"; ui.hidden_run.label.fg = "#838a98"; }"##;
            let (config, _) = stoat_config::parse(src);
            stoat_state::theme::Theme::from_config(&config.expect("theme parses"), "t")
                .expect("theme loads")
        };
        let mut editor = editor_over("zero\none");
        editor.display_map.set_shown_ranges(
            vec![ShownRange {
                range: 5..8,
                label_above: Some(label.into()),
            }],
            None,
        );

        let mut buf = Buffer::empty(Rect::new(0, 0, 40, 1));
        let mut scene = ApcScene::new();
        for scene in [Some(&mut scene), None] {
            super::paint_hidden_run_rows(
                &editor.display_map.snapshot(),
                0,
                1,
                Rect::new(0, 0, 30, 1),
                &theme,
                0.5,
                Style::default().bg(Color::from([0; 3])),
                &mut buf,
                scene,
            );
        }

        let drawn: Vec<_> = decode_stream(scene.bytes())
            .into_iter()
            .filter_map(|command| match command {
                Command::TextRun(run) => Some((run.col, run.color, run.text)),
                _ => None,
            })
            .collect();
        let written: String = buf.content.iter().map(|cell| cell.symbol()).collect();
        let lead_col = cells.len() - cells.trim_start().len();
        let ink = [0x83, 0x8a, 0x98];
        let faded = super::dim_rgb(ink, [0; 3], 0.5);

        assert_eq!(
            drawn,
            runs.iter()
                .map(|&(col, text)| (col, faded, text.to_owned()))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            (written.trim_end(), buf[(lead_col as u16, 0)].fg),
            (cells, Color::from(ink))
        );
    }

    /// A row a layout inlay opens over a blank run that an empty fold hides
    /// labels the character past the run, which is the first one it shows.
    #[test]
    fn a_row_label_reads_the_end_of_a_hidden_blank_run() {
        let mut editor = editor_over("[1,   2]");
        let buffer = editor.display_map.buffer_snapshot();
        editor.display_map.fold_anchored(
            vec![buffer.anchor_at(3, Bias::Right)..buffer.anchor_at(6, Bias::Left)],
            FoldPlaceholder {
                text: Arc::from(""),
                ..FoldPlaceholder::default()
            },
        );
        editor.display_map.splice_inlays(
            Vec::new(),
            vec![(
                buffer.anchor_at(3, Bias::Right),
                "\n  ".to_string(),
                InlayKind::Layout,
            )],
        );
        editor
            .display_map
            .set_gutter_numbering(GutterNumbering::LineColumn);

        assert_eq!(
            super::gutter_geometry(&editor.display_map.snapshot(), 0, 2).0,
            [labeled(1, "1:1"), labeled(1, "1:7")]
        );
    }

    /// Under `line:column` numbering the fill covers the cursor's display row
    /// alone, here the last of three that layout inlays open in one line, and
    /// only that row's entry takes the fill.
    #[test]
    fn the_cursor_fill_covers_one_display_row_under_line_column_numbering() {
        let mut editor = laid_out_over("abc", &[1, 2]);

        assert_eq!(
            cursor_fill(&mut editor, 2, 3),
            (2..3, vec![None, None, Some(CURSOR_FILL)])
        );
    }

    /// Under `line:column` numbering a diagnostic marks only the row that
    /// shows its first byte, here the last of three rows that layout inlays
    /// open in one line, though the marks by line hold the whole line. Of a
    /// warning and an error that start there, the error marks the row.
    #[test]
    fn a_diagnostic_marks_only_the_display_row_that_shows_it() {
        let mut editor = laid_out_over("abc", &[1, 2]);
        let snapshot = editor.display_map.snapshot();
        let span = |severity| ResolvedDiag {
            start: 2,
            end: 3,
            severity,
            unnecessary: false,
            start_line: 0,
            end_line: 0,
            index: 0,
        };
        let spans = [
            span(DiagnosticSeverity::WARNING),
            span(DiagnosticSeverity::ERROR),
        ];
        let colors = SeverityColors {
            error: [1, 0, 0],
            warning: [0, 1, 0],
            info: [0, 0, 1],
            hint: [1, 1, 1],
        };

        let lines = super::gutter_component_lines(
            &super::gutter_geometry(&snapshot, 0, 3).0,
            0,
            &super::row_severity_from_spans(&spans),
            Some(&super::display_row_severity(&snapshot, &spans, 0..3)),
            &Default::default(),
            (&distinct_mark_colors(), &colors),
            None,
            None,
            &[],
            None,
            &[],
        );
        assert_eq!(
            lines
                .iter()
                .map(|line| line.diagnostic.map(|mark| (mark.color, mark.kind)))
                .collect::<Vec<_>>(),
            [None, None, Some(([1, 0, 0], Some(IconKind::Error)))],
        );
    }

    /// Under `line:column` numbering a message prints once, after the row
    /// that shows its diagnostic's first byte, though layout inlays open three
    /// rows in its line and the cursor's line reads the error out. Of the spans
    /// starting on the last row the errors outrank the warning, and the
    /// earlier error prints.
    #[test]
    fn a_laid_out_line_prints_each_message_after_the_row_of_its_first_byte() {
        let mut editor = laid_out_over("abc", &[1, 2]);
        let spans = indexed_spans(&[
            (1..2, 0..=0, DiagnosticSeverity::WARNING),
            (2..3, 0..=0, DiagnosticSeverity::WARNING),
            (2..3, 0..=0, DiagnosticSeverity::ERROR),
            (2..3, 0..=0, DiagnosticSeverity::ERROR),
        ]);

        assert_eq!(
            line_end_messages(&mut editor, &spans, (0, Some(spans[2])), &[], 0..3),
            ["", "m0", "m2"],
        );
    }

    /// Under `line:column` numbering a span reaching the cursor's line from
    /// above reads out after the row that shows the line's first byte, past
    /// that row's soft wrap and in place of the hint that starts there. The
    /// line's later row keeps its own message.
    #[test]
    fn a_span_reaching_a_laid_out_cursor_line_reads_out_after_its_first_row() {
        let mut editor = laid_out_over("ab\ncdefghijklmnoXY", &[16]);
        editor.display_map.set_wrap_width(Some(10));
        let spans = indexed_spans(&[
            (1..4, 0..=1, DiagnosticSeverity::WARNING),
            (3..4, 1..=1, DiagnosticSeverity::HINT),
            (16..17, 1..=1, DiagnosticSeverity::INFORMATION),
        ]);

        assert_eq!(
            line_end_messages(&mut editor, &spans, (1, Some(spans[0])), &[], 0..4),
            ["m0", "", "m0", "m2"],
        );
    }

    /// Under `line:column` numbering a message whose row soft-wraps prints
    /// after the row's last wrap row, from a view that opens on that wrap row
    /// below the diagnostic's first byte as well.
    #[test]
    fn a_message_on_a_wrapped_layout_row_prints_after_its_last_wrap_row() {
        let mut editor = laid_out_over("abcdefghijklmnop\nz", &[2]);
        editor.display_map.set_wrap_width(Some(10));
        let spans = indexed_spans(&[(2..3, 0..=0, DiagnosticSeverity::WARNING)]);

        assert_eq!(
            [0..3, 2..3].map(|rows| line_end_messages(&mut editor, &spans, (1, None), &[], rows)),
            [vec!["", "", "m0"], vec!["m0"]],
        );
    }

    /// Under `line:column` numbering a note on one row of a line holds back
    /// the messages of every row of that line, and the next line keeps its
    /// own.
    #[test]
    fn a_note_holds_back_the_messages_of_every_row_of_its_line() {
        let mut editor = laid_out_over("abc\nz", &[1, 2]);
        let spans = indexed_spans(&[
            (1..2, 0..=0, DiagnosticSeverity::WARNING),
            (4..5, 1..=1, DiagnosticSeverity::WARNING),
        ]);

        assert_eq!(
            line_end_messages(&mut editor, &spans, (1, None), &[0], 0..4),
            ["", "", "", "m1"],
        );
    }

    /// A diagnostic on a line that a fold hides prints no message under line
    /// or record numbering, where a line prints what starts on it. Under
    /// `line:column` numbering it prints after the fold's row, which stands for
    /// its first byte, as its gutter mark does.
    #[test]
    fn a_folded_diagnostic_prints_after_the_fold_row_under_line_column_numbering() {
        let mut editor = editor_over("ab\ncd\nef");
        let buffer = editor.display_map.buffer_snapshot();
        editor.display_map.fold_anchored(
            vec![buffer.anchor_at(2, Bias::Right)..buffer.anchor_at(5, Bias::Left)],
            FoldPlaceholder::default(),
        );
        let spans = indexed_spans(&[(4..5, 1..=1, DiagnosticSeverity::ERROR)]);
        let mut messages = |numbering| {
            editor.display_map.set_gutter_numbering(numbering);
            line_end_messages(&mut editor, &spans, (2, None), &[], 0..2)
        };

        assert_eq!(
            [
                GutterNumbering::Line,
                GutterNumbering::Records,
                GutterNumbering::LineColumn,
            ]
            .map(&mut messages),
            [["", ""], ["", ""], ["m0", ""]],
        );
    }

    /// A message that takes the whole room shows whole. A longer one ends in an
    /// ellipsis, behind the last glyph whose cells leave room for it.
    #[test]
    fn a_message_is_cut_by_the_cells_of_its_glyphs() {
        let shown = |room: u16| -> String {
            let mut buf = Buffer::empty(Rect::new(0, 0, 9, 1));
            let message = "\u{672a}\u{77e5}e\u{301}y";
            super::paint_clipped_message(&mut buf, message, 2, 0, 2 + room, Style::default());
            buf.content.iter().map(Cell::symbol).collect()
        };
        assert_eq!(
            [6, 5, 4, 0].map(shown),
            [
                "  \u{672a} \u{77e5} e\u{301}y ",
                "  \u{672a} \u{77e5} \u{2026}  ",
                "  \u{672a} \u{2026}    ",
                "         ",
            ]
        );
    }

    /// Under `line:column` numbering a span that starts on a row no shown
    /// range holds prints no message, though its start maps to the first row
    /// of the next shown range.
    #[test]
    fn a_span_starting_on_a_hidden_row_prints_no_message() {
        let mut editor = seven_line_editor(&[(0, 2), (4, 6)]);
        editor
            .display_map
            .set_gutter_numbering(GutterNumbering::LineColumn);
        let spans = indexed_spans(&[(9..12, 2..=2, DiagnosticSeverity::ERROR)]);

        assert_eq!(
            line_end_messages(&mut editor, &spans, (0, None), &[], 0..4),
            ["", "", "", ""],
        );
    }

    /// Each row of `rows` of `editor` past its text, trimmed, as
    /// [`super::paint_line_diagnostics`] paints `spans` for a cursor on the
    /// line of `cursor` with its readout, holding back the lines of `noted`.
    /// Span `i` reads `m{i}`.
    fn line_end_messages(
        editor: &mut EditorState,
        spans: &[ResolvedDiag],
        (line, readout): (u32, Option<ResolvedDiag>),
        noted: &[u32],
        rows: Range<u32>,
    ) -> Vec<String> {
        let snapshot = editor.display_map.snapshot();
        let messages: Vec<Box<str>> = (0..spans.len())
            .map(|index| format!("m{index}").into())
            .collect();
        let area = Rect::new(0, 0, 20, (rows.end - rows.start) as u16);
        let mut buf = Buffer::empty(area);
        let cursor = EolCursor {
            line,
            readout,
            suppress: None,
        };

        super::paint_line_diagnostics(
            spans,
            &messages,
            cursor,
            noted,
            &stoat_state::theme::Theme::empty(),
            &snapshot,
            rows.start,
            rows.end,
            area,
            area.width,
            &mut buf,
        );
        (0..area.height)
            .map(|y| {
                let row: String = (0..area.width).map(|x| buf[(x, y)].symbol()).collect();
                row.trim().to_string()
            })
            .collect()
    }

    /// Resolved spans, each over its bytes and lines with its severity, the
    /// one at position `i` holding index `i`.
    fn indexed_spans(
        spans: &[(Range<usize>, RangeInclusive<u32>, DiagnosticSeverity)],
    ) -> Vec<ResolvedDiag> {
        spans
            .iter()
            .enumerate()
            .map(|(index, (bytes, lines, severity))| ResolvedDiag {
                start: bytes.start,
                end: bytes.end,
                severity: *severity,
                unnecessary: false,
                start_line: *lines.start(),
                end_line: *lines.end(),
                index,
            })
            .collect()
    }

    /// Under line numbering the fill covers every row of the cursor's line
    /// from a cursor on its soft-wrap row, and the line's one entry takes it.
    #[test]
    fn the_cursor_fill_covers_every_wrap_row_under_line_numbering() {
        let mut editor = editor_over("abcdefghijklmno\nz");
        editor.display_map.set_wrap_width(Some(10));

        assert_eq!(
            cursor_fill(&mut editor, 12, 3),
            (0..2, vec![Some(CURSOR_FILL), None])
        );
    }

    /// The display rows the cursor fill covers with the cursor on `offset`,
    /// and the fill each gutter entry of the first `rows` display rows takes.
    fn cursor_fill(
        editor: &mut EditorState,
        offset: usize,
        rows: u32,
    ) -> (Range<u32>, Vec<Option<[u8; 3]>>) {
        let buffer = editor.display_map.buffer_snapshot();
        editor.selections.set_single_range(
            buffer.anchor_at(offset, Bias::Left),
            buffer.anchor_at(offset + 1, Bias::Right),
            false,
            SelectionGoal::None,
        );
        let snapshot = editor.display_map.snapshot();
        let cursor = super::CursorLine::of(editor, &snapshot).expect("an editor has a cursor");

        let lines = super::gutter_component_lines(
            &super::gutter_geometry(&snapshot, 0, rows).0,
            0,
            &RowSeverity::default(),
            None,
            &Default::default(),
            (&distinct_mark_colors(), &no_severity()),
            None,
            Some((cursor, CURSOR_FILL)),
            &[],
            None,
            &[],
        );
        (
            cursor.rows(&snapshot),
            lines.iter().map(|line| line.bg).collect(),
        )
    }

    /// Given marks by display row, the fallback gutter reads each entry's mark
    /// at the display row the entry stands on, counted from `top_row`, and
    /// ignores the marks by line.
    #[test]
    fn fallback_gutter_reads_row_marks_from_its_top_row() {
        let theme = stoat_state::theme::Theme::empty();
        let area = Rect::new(0, 0, 4, 3);
        let mut buf = Buffer::empty(area);

        super::draw_fallback_line_numbers(
            &[numbered(1, 1), numbered(1, 1), numbered(1, 1)],
            4,
            1,
            &RowSeverity::for_rows([(0, DiagnosticSeverity::WARNING)]),
            Some(&RowSeverity::for_rows([(5, DiagnosticSeverity::ERROR)])),
            &Default::default(),
            None,
            &[],
            None,
            area,
            &theme,
            &mut buf,
        );

        let row = |y: u16| (0..4).map(|x| buf[(x, y)].symbol()).collect::<String>();
        assert_eq!(
            (0..3).map(row).collect::<Vec<_>>(),
            [" 1  ", "E1  ", " 1  "]
        );
    }

    /// A label wider than the number column writes its last characters, which
    /// keeps the column digits beside the text.
    #[test]
    fn fallback_gutter_writes_the_tail_of_a_long_label() {
        let theme = stoat_state::theme::Theme::empty();
        let area = Rect::new(0, 0, 9, 1);
        let mut buf = Buffer::empty(area);

        super::draw_fallback_line_numbers(
            &[labeled(1, "1:12345")],
            0,
            6,
            &RowSeverity::default(),
            None,
            &Default::default(),
            None,
            &[],
            None,
            area,
            &theme,
            &mut buf,
        );

        let row: String = (0..9).map(|x| buf[(x, 0)].symbol()).collect();
        assert_eq!(row, " :12345  ");
    }

    /// A pane 3 columns wide at the screen's right edge holds the mark and the
    /// number, and its glyph cell falls past the edge.
    #[test]
    fn fallback_gutter_clips_to_a_pane_narrower_than_itself() {
        use stoat_state::diff_map::DiffHunkStatus;
        let theme = stoat_state::theme::Theme::empty();
        let folded = single_rows(1..=2);
        let mut diff_marks = std::collections::BTreeMap::new();
        diff_marks.insert(0u32, mark(DiffHunkStatus::Modified));
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 2));

        let width = super::draw_fallback_line_numbers(
            &folded,
            0,
            2,
            &RowSeverity::for_rows([(0, DiagnosticSeverity::ERROR)]),
            None,
            &diff_marks,
            None,
            &[],
            None,
            Rect::new(7, 0, 3, 2),
            &theme,
            &mut buf,
        );

        let row = |y: u16| (0..10u16).map(|x| buf[(x, y)].symbol()).collect::<String>();
        assert_eq!(
            (width, row(0), row(1)),
            (5, "       E 1".to_string(), "         2".to_string()),
            "the reserved width stays whole while every write stays inside the pane",
        );
    }

    /// A changed line's glyph runs down its text rows and stops above the block
    /// row under them, and a deletion's tick stays on the line's first row. A
    /// pane shorter than the line stops the glyph at its bottom edge.
    #[test]
    fn fallback_gutter_marks_each_text_row_of_a_changed_line() {
        use stoat_state::diff_map::DiffHunkStatus;
        let theme = stoat_state::theme::Theme::empty();
        let folded = [GutterRow {
            text_rows: 2,
            ..numbered(1, 3)
        }];
        let glyph_column = |status, pane_rows| {
            let diff_marks = std::collections::BTreeMap::from([(0u32, mark(status))]);
            let area = Rect::new(0, 0, 5, pane_rows);
            let mut buf = Buffer::empty(Rect::new(0, 0, 5, 3));
            super::draw_fallback_line_numbers(
                &folded,
                0,
                2,
                &RowSeverity::default(),
                None,
                &diff_marks,
                None,
                &[],
                None,
                area,
                &theme,
                &mut buf,
            );
            (0..3u16).map(|y| buf[(3, y)].symbol()).collect::<String>()
        };

        assert_eq!(
            [
                glyph_column(DiffHunkStatus::Modified, 3),
                glyph_column(DiffHunkStatus::Deleted, 3),
                glyph_column(DiffHunkStatus::Modified, 1),
            ],
            ["\u{258e}\u{258e} ", "\u{2594}  ", "\u{258e}  "],
        );
    }

    /// A mark's scope resolves on the first row that paints it and is reused by
    /// the rest, so a second row of the same kind has to come out in that kind's
    /// color rather than whatever the reuse hands back.
    #[test]
    fn fallback_gutter_reuses_a_resolved_mark_style_across_rows() {
        use stoat_state::{diff_map::DiffHunkStatus, theme::scope as s};

        let theme = {
            let src = r##"theme t { ui.text.fg = "#111111"; diff.modified.fg = "#22ff22"; diff.added.fg = "#3333ff"; }"##;
            let (config, _) = stoat_config::parse(src);
            stoat_state::theme::Theme::from_config(&config.expect("theme parses"), "t")
                .expect("theme loads")
        };

        let folded = single_rows(1..=3);
        let diff_marks: std::collections::BTreeMap<u32, GutterMark> = (0u32..)
            .zip(
                [
                    DiffHunkStatus::Modified,
                    DiffHunkStatus::Added,
                    DiffHunkStatus::Modified,
                ]
                .map(mark),
            )
            .collect();
        let area = Rect::new(0, 0, 12, 3);
        let mut buf = Buffer::empty(area);

        super::draw_fallback_line_numbers(
            &folded,
            0,
            1,
            &RowSeverity::default(),
            None,
            &diff_marks,
            None,
            &[],
            None,
            area,
            &theme,
            &mut buf,
        );

        let modified = theme.get(s::DIFF_MODIFIED).fg.expect("the fixture sets it");
        let added = theme.get(s::DIFF_ADDED).fg.expect("the fixture sets it");
        assert_ne!(
            modified,
            theme.get(s::UI_TEXT).fg.expect("the fixture sets it"),
            "the fixture must give the mark its own color"
        );
        assert_eq!(
            [0u16, 1, 2].map(|y| buf[(2u16, y)].fg),
            [modified, added, modified],
            "each row paints its mark in its kind's color",
        );
    }

    /// The cursor line's number and a label's column each read only their own
    /// scope, so a theme that colors the fold arrows alone leaves both in the
    /// numbers' color.
    #[test]
    fn a_theme_coloring_only_the_arrows_keeps_the_cursor_number_plain() {
        let theme = {
            let src = r##"theme t {
                ui.text.fg = "#111111";
                ui.background.bg = "#000000";
                ui.diagnostic.fg = "#ff0000";
                ui.gutter.fold.fg = "#5b616d";
            }"##;
            let (config, _) = stoat_config::parse(src);
            stoat_state::theme::Theme::from_config(&config.expect("theme parses"), "t")
                .expect("theme loads")
        };
        let rich = super::resolve_rich_gutter(&theme, Style::default())
            .expect("every gutter color resolves to RGB");

        assert_eq!(
            [
                rich.number_fg,
                rich.column_fg,
                rich.selected_number_fg,
                rich.fold_fg,
            ],
            [[0x11; 3], [0x11; 3], [0x11; 3], [0x5b, 0x61, 0x6d]],
        );
    }

    /// A fold-lane gutter writes each arrow in a cell of its own between the
    /// number and the git glyph, in the lane's color, and keeps that cell on a
    /// row no range starts on.
    #[test]
    fn fallback_gutter_writes_fold_arrows_between_number_and_glyph() {
        use stoat_state::{diff_map::DiffHunkStatus, theme::scope as s};

        let theme = {
            let src = r##"theme t { ui.text.fg = "#111111"; ui.gutter.fold.fg = "#5b616d"; }"##;
            let (config, _) = stoat_config::parse(src);
            stoat_state::theme::Theme::from_config(&config.expect("theme parses"), "t")
                .expect("theme loads")
        };
        let diff_marks: std::collections::BTreeMap<u32, GutterMark> = (0u32..3)
            .map(|row| (row, mark(DiffHunkStatus::Modified)))
            .collect();
        let arrows = std::collections::BTreeMap::from([(0, true), (2, false)]);
        let area = Rect::new(0, 0, 8, 3);
        let mut buf = Buffer::empty(area);

        let width = super::draw_fallback_line_numbers(
            &single_rows(1..=3),
            0,
            2,
            &RowSeverity::default(),
            None,
            &diff_marks,
            Some(&arrows),
            &[],
            None,
            area,
            &theme,
            &mut buf,
        );

        let row = |y: u16| (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>();
        let arrow = theme
            .get(s::UI_GUTTER_FOLD)
            .fg
            .expect("the fixture sets it");
        assert_eq!(
            (
                width,
                [0, 1, 2].map(row),
                [0u16, 2].map(|y| buf[(3u16, y)].fg)
            ),
            (
                6,
                [
                    "  1\u{25be}\u{258e} ",
                    "  2 \u{258e} ",
                    "  3\u{25b8}\u{258e} "
                ]
                .map(String::from),
                [arrow; 2],
            ),
        );
    }

    /// A sub-cell gutter's arrow lane runs from its number's right edge to its
    /// rule, both a digit's advance right for each digit past four, and the
    /// degraded gutter's lane is the cell after its digits. A label gutter's
    /// lane runs from the label's end at 48 px to its rule at 64 px.
    #[test]
    fn the_arrow_lane_spans_number_to_rule_or_the_cell_after_the_digits() {
        assert_eq!(
            [
                super::measure_fold_arrow_lane(2, Some(256), GutterNumbering::Line),
                super::measure_fold_arrow_lane(5, Some(208), GutterNumbering::Line),
                super::measure_fold_arrow_lane(2, None, GutterNumbering::Line),
                super::measure_fold_arrow_lane(6, Some(256), GutterNumbering::LineColumn),
            ],
            [68..96, 81..109, 48..64, 85..114],
        );
    }

    /// The live measure sets a fold lane around a label's box under
    /// `line:column` numbering. At the Small scale a seven-character label
    /// takes nine cells, and its arrows take the lane between the label's end
    /// and the rule, each a Small advance right of its place.
    #[test]
    fn the_live_measure_sets_a_label_lane() {
        let mut editor = editor_over(&"line\n".repeat(120));
        editor
            .display_map
            .set_gutter_numbering(GutterNumbering::LineColumn);

        assert_eq!(
            super::measure_line_gutter(&editor, Some(208), true),
            (9, Some(98..127))
        );
    }

    /// Mark colors with a different value per field, so a bar's color names
    /// the field it took.
    fn distinct_mark_colors() -> stoat_state::theme_colors::DiffMarkColors {
        stoat_state::theme_colors::DiffMarkColors {
            added: [10, 20, 30],
            modified: [40, 50, 60],
            moved: [70, 80, 90],
            deleted: [100, 110, 120],
            staged: [130, 140, 150],
            unstaged: [160, 170, 180],
            approved: [190, 200, 210],
            unapproved: [220, 230, 240],
            untracked: [250, 5, 15],
        }
    }

    /// Severity colors for a gutter test with no diagnostic in it.
    fn no_severity() -> SeverityColors {
        SeverityColors {
            error: [0, 0, 0],
            warning: [0, 0, 0],
            info: [0, 0, 0],
            hint: [0, 0, 0],
        }
    }

    /// The rich gutter's hunk lane takes the kind's full color on every marked
    /// row, and its state lane the hunk's state color. A deletion's line sets
    /// `seam`, which draws its hunk bar short.
    #[test]
    fn rich_gutter_hunk_lane_marks_every_row_of_a_hunk() {
        let folded = single_rows(1..=4);
        let diff_marks: std::collections::BTreeMap<u32, GutterMark> = (0u32..)
            .zip([
                mark(DiffHunkStatus::Modified),
                mark(DiffHunkStatus::Modified),
                mark(DiffHunkStatus::Modified),
                mark(DiffHunkStatus::Deleted),
            ])
            .collect();

        let lines = super::gutter_component_lines(
            &folded,
            0,
            &RowSeverity::default(),
            None,
            &diff_marks,
            (&distinct_mark_colors(), &no_severity()),
            None,
            None,
            &[],
            None,
            &[],
        );

        let modified = Some(([Some([40, 50, 60]), Some([160, 170, 180])], false));
        assert_eq!(
            lines
                .iter()
                .map(|line| line.git.map(|git| (git.slots, git.seam)))
                .collect::<Vec<_>>(),
            [
                modified,
                modified,
                modified,
                Some(([Some([100, 110, 120]), Some([160, 170, 180])], true)),
            ],
            "three modified rows at the full modified color, then the deletion with `seam` set",
        );
    }

    #[test]
    fn popover_rect_sits_below_then_flips_and_clamps() {
        use ratatui::layout::Rect;
        let pane = Rect::new(0, 0, 40, 10);
        // Fits below the anchor row.
        assert_eq!(
            super::popover_rect(5, 2, 12, 4, pane),
            Rect::new(5, 3, 12, 4)
        );
        // Would cross the bottom, so it flips above the anchor.
        assert_eq!(
            super::popover_rect(5, 8, 12, 4, pane),
            Rect::new(5, 4, 12, 4)
        );
        // Shifts left to stay within the right edge.
        assert_eq!(
            super::popover_rect(35, 2, 12, 4, pane),
            Rect::new(28, 3, 12, 4)
        );
    }

    #[test]
    fn popover_rect_avoiding_dodges_the_cursor() {
        use ratatui::layout::Rect;
        let pane = Rect::new(0, 0, 40, 10);

        // With no cursor it reproduces popover_rect's below/flip/clamp result.
        for &(col, row) in &[(5, 2), (5, 8), (35, 2)] {
            assert_eq!(
                super::popover_rect_avoiding(col, row, 12, 4, pane, None),
                Some(super::popover_rect(col, row, 12, 4, pane)),
            );
        }

        // Cursor inside the below rect flips the popover above the anchor.
        assert_eq!(
            super::popover_rect_avoiding(5, 2, 12, 4, pane, Some((8, 4))),
            Some(Rect::new(5, 0, 12, 4)),
        );

        // Cursor covered by both below and above, near the left edge, dodges right.
        assert_eq!(
            super::popover_rect_avoiding(5, 2, 12, 4, pane, Some((8, 3))),
            Some(Rect::new(9, 3, 12, 4)),
        );

        // Same, near the right edge, dodges left.
        assert_eq!(
            super::popover_rect_avoiding(35, 2, 12, 4, pane, Some((35, 3))),
            Some(Rect::new(23, 3, 12, 4)),
        );

        // A full-width popover cannot dodge, so a covered cursor drops it.
        let narrow = Rect::new(0, 0, 12, 10);
        assert_eq!(
            super::popover_rect_avoiding(0, 2, 12, 4, narrow, Some((5, 3))),
            None,
        );
    }

    #[test]
    fn darken_scales_channels_to_82_percent() {
        assert_eq!(super::darken([40, 44, 52]), [32, 36, 42]);
        assert_eq!(super::darken([0, 100, 200]), [0, 82, 164]);
    }

    /// A popover names a diagnostic `source::code`, the code alone when it
    /// already leads with its source and `::`, or whichever of the two it has.
    #[test]
    fn a_popover_title_joins_source_and_code() {
        let titled = |source: Option<&str>, code: Option<NumberOrString>| {
            super::popover_title(&Diagnostic {
                source: source.map(String::from),
                code,
                ..Default::default()
            })
        };
        let text = |code: &str| Some(NumberOrString::String(code.into()));
        assert_eq!(
            [
                titled(Some("rustc"), text("E0308")),
                titled(Some("clippy"), text("clippy::clone_on_copy")),
                titled(Some("clip"), text("clippy::x")),
                titled(Some("pyright"), Some(NumberOrString::Number(2304))),
                titled(Some("rust-analyzer"), None),
                titled(None, text("E0425")),
                titled(None, None),
            ],
            [
                "rustc::E0308",
                "clippy::clone_on_copy",
                "clip::clippy::x",
                "pyright::2304",
                "rust-analyzer",
                "E0425",
                "",
            ],
        );
    }

    #[test]
    fn clip_chars_respects_utf8_boundaries() {
        assert_eq!(super::clip_chars("hello", 3), "hel");
        assert_eq!(super::clip_chars("hi", 5), "hi");
        assert_eq!(super::clip_chars("café", 3), "caf");
    }

    #[test]
    fn icon_kind_maps_hint_to_info() {
        use stoatty_protocol::command::IconKind;
        assert!(matches!(
            super::icon_kind(DiagnosticSeverity::HINT),
            IconKind::Info
        ));
        assert!(matches!(
            super::icon_kind(DiagnosticSeverity::ERROR),
            IconKind::Error
        ));
    }

    /// An editor over seven one-word lines that shows, in list order, the rows
    /// of each of `shown` when any are given.
    fn seven_line_editor(shown: &[(u32, u32)]) -> EditorState {
        let mut editor = editor_over("zero\none\ntwo\nthree\nfour\nfive\nsix");

        let ranges: Vec<ShownRange> = {
            let whole = editor.display_map.buffer_snapshot();
            let row_start = |row: u32| whole.rope().point_to_offset(Point::new(row, 0));
            shown
                .iter()
                .map(|&(start, end)| ShownRange {
                    range: row_start(start)..row_start(end),
                    label_above: None,
                })
                .collect()
        };
        if !ranges.is_empty() {
            editor.display_map.set_shown_ranges(ranges, None);
        }
        editor
    }

    /// [`super::visible_byte_ranges`] of display rows `top..end`, each range as
    /// its two ends.
    fn byte_spans(editor: &mut EditorState, (top, end): (u32, u32)) -> Vec<(usize, usize)> {
        super::visible_byte_ranges(&editor.display_map.snapshot(), top, end)
            .into_iter()
            .map(|range| (range.start, range.end))
            .collect()
    }

    #[test]
    fn visible_byte_ranges_is_one_range_without_shown_ranges() {
        let mut editor = seven_line_editor(&[]);

        assert_eq!(
            [(1, 3), (5, 9)].map(|rows| byte_spans(&mut editor, rows)),
            [vec![(5, 13)], vec![(24, 32)]],
            "rows past the last one end at the rope's end"
        );
    }

    #[test]
    fn visible_byte_ranges_lists_each_shown_range_in_display_order() {
        let mut editor = seven_line_editor(&[(4, 6), (0, 2)]);

        assert_eq!(
            [(0, 4), (1, 3)].map(|rows| byte_spans(&mut editor, rows)),
            [vec![(19, 29), (0, 9)], vec![(24, 29), (0, 5)]],
            "each range runs to the start of the real row after its last"
        );
    }

    /// A crease that reaches from one shown range into another draws no arrow
    /// on the line it starts on, and takes none from a crease that starts
    /// after it on the same line and stays in the range.
    #[test]
    fn a_crease_past_its_shown_range_draws_no_arrow() {
        let arrows = |shown: &[(u32, u32)], numbering| {
            let mut editor = seven_line_editor(shown);
            let whole = editor.display_map.buffer_snapshot();
            let at = |(row, column), bias| {
                let offset = whole.rope().point_to_offset(Point::new(row, column));
                whole.anchor_at(offset, bias)
            };
            editor.display_map.insert_creases(
                [((0, 1), (6, 1)), ((2, 1), (6, 1)), ((2, 2), (3, 2))].map(|(start, end)| {
                    Crease::inline(
                        at(start, Bias::Right)..at(end, Bias::Left),
                        FoldPlaceholder::default(),
                    )
                }),
            );
            editor.display_map.set_gutter_numbering(numbering);

            let snapshot = editor.display_map.snapshot();
            let rows = snapshot.line_count();
            let (folded, _) = super::gutter_geometry(&snapshot, 0, rows);
            super::gutter_fold_arrows(&snapshot, &folded, 0..rows)
                .into_iter()
                .collect::<Vec<_>>()
        };
        let each_numbering = |shown: &[(u32, u32)]| {
            [GutterNumbering::Line, GutterNumbering::LineColumn]
                .map(|numbering| arrows(shown, numbering))
        };

        assert_eq!(
            [&[(0, 1), (2, 4), (6, 7)][..], &[]].map(each_numbering),
            [
                [vec![(1, true)], vec![(1, true)]],
                [vec![(0, true), (2, true)], vec![(0, true), (2, true)]],
            ],
        );
    }

    #[test]
    fn offset_painting_skips_hidden_rows() {
        let snapshot = seven_line_editor(&[(4, 6), (0, 2)]).display_map.snapshot();
        let area = Rect::new(0, 0, 8, 4);
        let mut painted = Vec::new();

        super::paint_offset_range(
            snapshot.buffer_snapshot().rope(),
            &snapshot,
            6..31,
            None,
            &mut |x, y, _| painted.push((x, y)),
            0,
            4,
            area,
            area.width,
            area.height,
            &mut Buffer::empty(area),
            None,
        );
        assert_eq!(
            painted,
            [
                (1, 3),
                (2, 3),
                (0, 0),
                (1, 0),
                (2, 0),
                (3, 0),
                (0, 1),
                (1, 1),
                (2, 1),
                (3, 1)
            ],
            "the n and e of one, then four and five, and nothing for two, three, or six"
        );
    }

    /// The terminal draws the primary cursor at the cell the pass records, which
    /// the cursor's own shown range holds wherever that range sits in the list.
    #[test]
    fn a_delegated_cursor_lands_in_the_shown_range_that_holds_it() {
        let cell = |cursor: usize| {
            let mut editor = seven_line_editor(&[(4, 6), (0, 2)]);
            let whole = editor.display_map.buffer_snapshot();
            editor.selections.set_single_range(
                whole.anchor_at(cursor, Bias::Left),
                whole.anchor_at(cursor + 1, Bias::Right),
                false,
                SelectionGoal::None,
            );

            let snapshot = editor.display_map.snapshot();
            let area = Rect::new(0, 0, 8, 4);
            super::paint_selections(
                &mut editor,
                &snapshot,
                area,
                4,
                &super::visible_byte_ranges(&snapshot, 0, 4),
                &stoat_state::theme::Theme::empty(),
                &mut Buffer::empty(area),
                true,
            );
            editor.cursor_screen_cell
        };

        assert_eq!(
            [20, 6, 10].map(cell),
            [Some((1, 0)), Some((1, 3)), None],
            "the o of four, the n of one, and the w of hidden two"
        );
    }

    /// An editor over `text` whose cursor stands at the head of `selection`.
    fn editor_at(text: &str, selection: Range<usize>) -> EditorState {
        let mut editor = editor_over(text);
        let buffer = editor.display_map.buffer_snapshot();
        editor.selections.set_single_range(
            buffer.anchor_at(selection.start, Bias::Left),
            buffer.anchor_at(selection.end, Bias::Right),
            false,
            SelectionGoal::None,
        );
        editor
    }

    /// A row of 12 dots on a ground of its own, after
    /// [`super::render_editor_row`] painted `editor` over the cells of `row`.
    ///
    /// The first string holds the symbols. The second marks the cursor's cells
    /// with `^`, washed ones with `~`, and ones off the ground with `!`.
    fn painted_row(editor: &mut EditorState, row: Rect, is_focused: bool) -> [String; 2] {
        let [ground, wash] = [1, 2].map(|level| Color::from([level; 3]));
        let theme = {
            let src = r##"theme t { ui.selection.editor.bg = "#020202"; }"##;
            let (config, _) = stoat_config::parse(src);
            stoat_state::theme::Theme::from_config(&config.expect("theme parses"), "t")
                .expect("theme loads")
        };
        let mut dot = Cell::new(".");
        dot.set_bg(ground);
        let mut buf = Buffer::filled(Rect::new(0, 0, 12, 1), dot);

        let text = Style::default();
        super::render_editor_row(editor, row, text, &theme, None, &mut buf, is_focused);

        let symbols = buf.content.iter().map(|cell| cell.symbol()).collect();
        let marks = buf.content.iter().map(|cell| match cell.bg {
            _ if cell.modifier.contains(Modifier::REVERSED) => '^',
            bg if bg == wash => '~',
            bg if bg == ground => ' ',
            _ => '!',
        });
        [symbols, marks.collect()]
    }

    /// A row shows the line under the cursor from its start while the cursor
    /// fits, and past that from the first cell that leaves the cursor's cells
    /// inside. Half of a wide char at the left edge shows blank. An unfocused
    /// editor shows the same part.
    ///
    /// Text whose style sets no ground keeps the row's. The editor records the
    /// row only where its line starts at the row's left.
    #[test]
    fn an_editor_row_shows_its_line_around_the_cursor() {
        let row = Rect::new(2, 0, 8, 1);
        let long = "0123456789".repeat(500);
        let cases = [
            ("0123456789", 0..0, "01234567", "^       ", Some(row)),
            ("0123456789", 7..8, "01234567", "       ^", Some(row)),
            ("0123456789", 8..9, "12345678", "       ^", None),
            ("0123456789", 10..10, "3456789.", "       ^", None),
            ("0123456789", 1..10, "23456789", "~~~~~~~^", None),
            ("0123456789\nab", 10..11, "3456789.", "       ^", None),
            ("ab\n0123456789", 13..13, "3456789.", "       ^", None),
            ("a\tbcdefgh", 8..9, " bcdefgh", "       ^", None),
            ("漢字仮名交じ", 15..18, "仮 名 交 じ ", "      ^^", None),
            ("漢字仮名交じ", 18..18, " 名 交 じ .", "       ^", None),
            (&long, 5000..5000, "3456789.", "       ^", None),
        ];

        for (text, selection, symbols, marks, rect) in cases {
            let mut editor = editor_at(text, selection.clone());
            let painted = [true, false].map(|focused| painted_row(&mut editor, row, focused));
            let shown = |marks: &str| [format!("..{symbols}.."), format!("  {marks}  ")];
            assert_eq!(
                (painted, editor.text_rect),
                ([shown(marks), shown("        ")], rect),
                "the row around {selection:?}",
            );
        }
    }

    /// An editor whose wrap is toggled on wraps at the row's width, and the row
    /// shows the part of the line that the cursor stands in.
    #[test]
    fn an_editor_row_shows_the_wrapped_part_under_the_cursor() {
        let mut editor = editor_at("0123456789", 10..10);
        editor.wrap_override = Some(WrapMode::EditorWidth);

        assert_eq!(
            painted_row(&mut editor, Rect::new(2, 0, 8, 1), true),
            [".. \u{21b3} 789....", "        ^   "],
        );
    }

    /// A row that runs off the screen keeps the cursor in its cells on the
    /// screen, and a row under the screen paints nothing.
    #[test]
    fn an_editor_row_off_the_screen_paints_the_cells_on_it() {
        let painted = [Rect::new(8, 0, 8, 1), Rect::new(2, 1, 8, 1)]
            .map(|row| painted_row(&mut editor_at("0123456789", 10..10), row, true));

        assert_eq!(
            painted,
            [
                ["........789.", "           ^"],
                ["............", "            "],
            ],
        );
    }

    /// The colors a fold placeholder takes in [`paint_folded`].
    const CHIP: (Color, Color) = (Color::Rgb(3, 3, 3), Color::Rgb(4, 4, 4));

    /// A recorded chip spot as its column, its row, its cells, and its text.
    type Spot = (u16, u16, u16, String);

    /// The columns that take the chip's colors and the spots recorded, for
    /// `a {b c} d` with `b c` folded under `label` and painted up to `right`.
    fn paint_folded(label: &str, right: u16) -> (Vec<u16>, Vec<Spot>) {
        let mut editor = editor_over("a {b c} d\n");
        editor.display_map.fold_with(vec![(
            Point::new(0, 3)..Point::new(0, 6),
            FoldPlaceholder {
                text: Arc::from(label),
                ..FoldPlaceholder::default()
            },
        )]);
        let snapshot = editor.display_map.snapshot();
        let text = Style::new().fg(Color::Rgb(1, 1, 1)).bg(Color::Rgb(2, 2, 2));
        let chip = Style::new().fg(CHIP.0).bg(CHIP.1);

        let mut buf = Buffer::empty(Rect::new(0, 0, 16, 1));
        let mut spots = Vec::new();
        super::paint_chunk_rows(
            snapshot.highlighted_chunks(0..1),
            0,
            right,
            0,
            1,
            text,
            text,
            text,
            chip,
            &mut spots,
            &[text; PreviewPart::ALL.len()],
            &mut buf,
        );

        let chipped = (0..16)
            .filter(|&x| (buf[(x, 0)].fg, buf[(x, 0)].bg) == CHIP)
            .collect();
        let spots = spots
            .into_iter()
            .map(|spot| (spot.x, spot.y, spot.cells, spot.text))
            .collect();
        (chipped, spots)
    }

    /// The row ends at the placeholder's last cell, so the placeholder fits
    /// whole and records the cells it took.
    #[test]
    fn a_fold_placeholder_takes_the_chip_style_in_cells() {
        assert_eq!(
            paint_folded(" 2 keys ", 11),
            ((3..11).collect(), vec![(3, 0, 8, " 2 keys ".to_string())])
        );
    }

    #[test]
    fn a_placeholder_the_edge_cuts_or_with_no_text_records_no_spot() {
        assert_eq!(
            [paint_folded(" 2 keys ", 10), paint_folded("", 11)],
            [((3..10).collect(), vec![]), (vec![], vec![])]
        );
    }

    /// A fold that previews a value paints each part of its text in the part's
    /// own style, where a fold's placeholder takes the chip's. It records no
    /// spot, so no chip draws over the value.
    #[test]
    fn a_value_preview_paints_its_token_styles_and_records_no_spot() {
        let runs = ["k", "K", "s", "q", "e", "n", "l", "p", "t", "c"];
        let mut editor = editor_over("a b\n");
        editor.display_map.set_value_previews(vec![(
            0..1,
            PreviewText::new(iter::zip(runs, PreviewPart::ALL)),
        )]);
        let snapshot = editor.display_map.snapshot();
        let ink = |n| Style::new().fg(Color::Rgb(n, n, n));

        let mut buf = Buffer::empty(Rect::new(0, 0, 12, 1));
        let mut spots = Vec::new();
        super::paint_chunk_rows(
            snapshot.highlighted_chunks(0..1),
            0,
            12,
            0,
            1,
            ink(1),
            ink(1),
            ink(1),
            ink(2),
            &mut spots,
            &array::from_fn(|index| ink(3 + index as u8)),
            &mut buf,
        );

        let row: String = (0..12).map(|x| buf[(x, 0)].symbol()).collect();
        let inks: Vec<Color> = (0..12).map(|x| buf[(x, 0)].fg).collect();
        assert_eq!(
            (row, inks, spots.len()),
            (
                "kKsqenlptc b".to_string(),
                [3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 1, 1]
                    .map(|n| Color::Rgb(n, n, n))
                    .to_vec(),
                0,
            ),
        );
    }

    /// A layout inlay's blanks paint in the text style, so the row it indents
    /// paints cell for cell like a row indented by real spaces. The inlay style
    /// here carries a background of its own, which would mark the blanks.
    #[test]
    fn a_layout_inlay_paints_in_the_text_style() {
        let mut editor = editor_over("ab\n  c\n");
        let anchor = editor
            .display_map
            .buffer_snapshot()
            .anchor_at(1, Bias::Right);
        editor.display_map.splice_inlays(
            Vec::new(),
            vec![(anchor, "\n  ".to_string(), InlayKind::Layout)],
        );
        let snapshot = editor.display_map.snapshot();
        let text = Style::new().fg(Color::Rgb(1, 1, 1)).bg(Color::Rgb(2, 2, 2));
        let inlay = Style::new().fg(Color::Rgb(5, 5, 5)).bg(Color::Rgb(6, 6, 6));

        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 3));
        super::paint_chunk_rows(
            snapshot.highlighted_chunks(0..3),
            0,
            8,
            0,
            3,
            text,
            inlay,
            text,
            text,
            &mut Vec::new(),
            &[text; PreviewPart::ALL.len()],
            &mut buf,
        );

        let styles = |y| (0..8).map(|x| buf[(x, y)].style()).collect::<Vec<Style>>();
        assert_eq!(
            (styles(1), buf[(0, 1)].bg),
            (styles(2), Color::Rgb(2, 2, 2)),
            "the inlay's blanks and b paint as the real blanks and c below them",
        );
    }

    /// The two rows of `text`, painted three cells wide, each with the cell
    /// past the edge at its end.
    ///
    /// With `split`, a highlight puts each mark into a chunk of its own.
    fn painted_three_wide(text: &str, split: bool) -> [String; 2] {
        let mut editor = editor_over(text);
        if split {
            let buffer = editor.display_map.buffer_snapshot();
            let marks = text
                .match_indices(['\u{301}', '\u{302}'])
                .map(|(at, mark)| {
                    buffer.anchor_at(at, Bias::Right)..buffer.anchor_at(at + mark.len(), Bias::Left)
                })
                .collect();
            let italic = HighlightStyle {
                italic: Some(true),
                ..HighlightStyle::default()
            };
            editor.display_map.highlight_text(
                HighlightKey::layer(HighlightLayer::DocumentHighlightRead),
                marks,
                italic,
            );
        }
        let snapshot = editor.display_map.snapshot();

        let style = Style::new();
        let mut buf = Buffer::empty(Rect::new(0, 0, 4, 2));
        super::paint_chunk_rows(
            snapshot.highlighted_chunks(0..2),
            0,
            3,
            0,
            2,
            style,
            style,
            style,
            style,
            &mut Vec::new(),
            &[style; PreviewPart::ALL.len()],
            &mut buf,
        );
        [0, 1].map(|y| (0..4).map(|x| buf[(x, y)].symbol()).collect())
    }

    /// A mark takes no cell, so one after the glyph in the last cell of a row
    /// still joins it. The mark of a glyph that the edge leaves out joins
    /// nothing, and neither does a mark at the start of a row.
    #[test]
    fn a_mark_joins_the_glyph_in_the_last_cell_of_a_row() {
        for split in [false, true] {
            let texts = [
                "abe\u{301}\n\u{302}x",
                "a\u{65e5}\u{301}\nx",
                "abe\u{301}c\u{302}d\nxyz",
                "ab\u{65e5}\u{301}c\nx",
            ];
            assert_eq!(
                texts.map(|text| painted_three_wide(text, split)),
                [
                    ["abe\u{301} ", "x   "],
                    ["a\u{65e5}\u{301}  ", "x   "],
                    ["abe\u{301} ", "xyz "],
                    ["ab  ", "x   "],
                ],
                "marks in chunks of their own: {split}",
            );
        }
    }
}
