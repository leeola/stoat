//! Renders stoat's surfaces into stoatty's smooth-scroll pool slots.
//!
//! [`stoat_widgets::pool`] owns the state machine: which region is declared,
//! which pages are buffered, and where each pool's scroll target sits. This
//! module supplies the two things that machine has no way to know, the page
//! bytes for each of stoat's surfaces and the pool id a surface scrolls under.
//!
//! Editor pools are keyed by [`stoat_state::pane::Pane::index`], a stable per-pane id,
//! so a pane keeps the same pool across frames. The overlays and popups take
//! fixed ids from [`non_pane_pool`], reserved above every pane index so the two
//! never collide.
//!
//! A "page" is one region-sized screen of the document: `region.height` rows of
//! `region.width` columns, the page at index `p` starting at document row
//! `p * region.height`. [`page_top_row`] maps a page index to that row.

use crate::render::{
    blame,
    blame::{BLAME_COLUMN_CELLS, BlameLines},
    code_search::paint_match_rows,
    command_palette::{arg_rows, command_page_start, paint_palette_rows},
    commits::paint_commit_rows,
    completion::paint_completion_rows,
    conflict_view::{GridPaint, render_conflict_rows},
    editor::{
        ChipSpot, CursorLine, GutterInk, RowSeverity, chip_style, display_row_severity,
        draw_fallback_line_numbers, gutter_background, gutter_component_lines, gutter_diff_marks,
        gutter_fold_arrows, gutter_geometry, gutter_steps, gutter_width_digits, inked_signs,
        measure_gutter_width, paint_chunk_rows, paint_diagnostic_spans, paint_fold_chips,
        paint_hidden_run_rows, paint_line_diagnostics, paint_severity_column, pane_body,
        rich_gutter, severity_rows, value_preview_styles, visible_byte_ranges, wrap_mark_style,
    },
    file_finder::paint_finder_rows,
    help::{paint_help_detail_rows, paint_help_list_rows},
    line_marks::{self, GroundRun},
    paint::dim_rgb,
    picker::{NumberColumn, RowMarks, page_start, paint_preview_numbers, paint_target_row},
    pixel_rows::RowMetrics,
    review::{BufferNumbering, DiffDials, diff_gutter_digits, paint_diff_rows},
    serialize_buffer,
    symbol_finder::paint_symbol_rows,
    undercurl,
    undercurl::UndercurlBatch,
    walkthrough::Spotlight,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
};
use std::{
    collections::{BTreeMap, HashMap},
    mem,
    ops::Range,
    path::Path,
    sync::Arc,
};
use stoat_config::DataOpen;
pub(crate) use stoat_state::pool_state::non_pane_pool;
use stoat_state::{
    blame::{BlameBase, BlameRows},
    code_search::CodeSearchFinder,
    command_palette::{ArgPicker, Namespace, PaletteCommand},
    commit_list::CommitListState,
    completion::CompletionPopup,
    conflict_session::ConflictViewState,
    diagnostic_spans::{DiagnosticPaintScratch, EolCursor, ResolvedDiag},
    display_map::{
        DisplayPoint, DisplaySnapshot, GutterNumbering, Highlights, PreviewPart,
        highlights::HighlightEndpoints,
    },
    file_finder::FileFinder,
    help::Help,
    keymap::ActionKeys,
    line_marks::{LineMarks, MarkLayer, NoteKind},
    picker::RowStart,
    structured::ListTailFold,
    symbol_finder::SymbolFinder,
    theme_colors::{BlameColors, RichGutterColors, SeverityColors},
    user_command::run::CliSpecState,
};
use stoat_widgets::{
    ApcScene,
    bar::{Bar, BarBatch},
};
use stoatty_protocol::command::{encode_fill_decorations_scope, encode_fill_scope};

/// Display row page `index` starts at, for a pool whose regions are
/// `region_height` rows tall.
///
/// Shared with the callers that resolve highlights across a run of pages, so the
/// span they resolve and the rows the pages paint cannot come apart.
pub fn page_top_row(index: u64, region_height: u16) -> u32 {
    index
        .saturating_mul(region_height as u64)
        .min(u32::MAX as u64) as u32
}

/// Render page `index` from `snapshot` and wrap it in the pool fill frames, so the
/// returned bytes are a self-contained fill the terminal applies to slot `index`.
///
/// The asynchronous editor-fill path runs this on a blocking worker and delivers
/// the frame through the APC channel, off the run loop. The bytes are one
/// [`encode_fill_scope`] batch wrapping the [`render_page_from_snapshot`] page.
#[allow(clippy::too_many_arguments)]
pub fn render_page_fill(
    snapshot: &DisplaySnapshot,
    pool: u32,
    index: u64,
    fallback_style: Style,
    region_width: u16,
    region_height: u16,
    gutter: &PageGutter,
    diff_view: bool,
    dim: f32,
    dials: DiffDials,
    endpoints: Arc<HighlightEndpoints>,
    live: Option<&stoat_state::diff_map::LiveHunks<'_>>,
    spotlight: Option<&Spotlight>,
) -> Vec<u8> {
    let top_row = page_top_row(index, region_height);
    let bytes = render_page_from_snapshot(
        snapshot,
        top_row,
        fallback_style,
        region_width,
        region_height,
        gutter,
        diff_view,
        dim,
        dials,
        endpoints,
        live,
        spotlight,
    );

    let mut frame = Vec::with_capacity(bytes.len() + 16);
    encode_fill_scope(&mut frame, pool, index, |out| out.extend_from_slice(&bytes));
    frame
}

/// Render the rich gutter components of page `index` alone and wrap them in a
/// decorations-only fill, for a page whose cells the terminal already holds.
///
/// A plain editor page lays nothing over its cells but these components, the
/// fill of its cursor line, its fold chips, its line notes, its indent guides,
/// the corners of its tested grounds, and the hatch and labels of its
/// hidden-run rows, so the batch replaces everything [`render_page_fill`] put
/// there. Empty when `gutter` has no rich colors, since the fallback gutter
/// paints its numbers into the cells.
///
/// A diff page's decorations are its whole gutter: the numbers, the bars, and
/// the separators of both columns. They repaint together, because the terminal
/// replaces a page's decorations as one set and keeps its cells.
#[allow(clippy::too_many_arguments)]
pub fn render_page_decorations(
    snapshot: &DisplaySnapshot,
    pool: u32,
    index: u64,
    region_width: u16,
    region_height: u16,
    gutter: &PageGutter,
    diff_view: bool,
    fallback_style: Style,
    dim: f32,
    dials: DiffDials,
    live: Option<&stoat_state::diff_map::LiveHunks<'_>>,
) -> Vec<u8> {
    if gutter.rich.is_none() {
        return Vec::new();
    }

    let top_row = page_top_row(index, region_height);
    let area = Rect::new(0, 0, region_width, region_height);
    if diff_view {
        // The terminal keeps the cells this paint writes, so they go to a
        // buffer nothing reads.
        let mut scene = gutter.scene();
        paint_diff_rows(
            snapshot,
            top_row,
            area,
            diff_gutter_digits(snapshot),
            fallback_style,
            gutter.theme(),
            &mut page_buffer(area, gutter.theme()),
            Some(&mut scene),
            dim,
            dials,
            gutter
                .current_line
                .map_or(BufferNumbering::Absolute, BufferNumbering::FromLine),
            &[],
            None,
            None,
            false,
        );
        let mut frame = Vec::with_capacity(scene.bytes().len() + 32);
        encode_fill_decorations_scope(&mut frame, pool, index, |out| {
            out.extend_from_slice(scene.bytes())
        });
        return frame;
    }

    let end_row = top_row
        .saturating_add(region_height as u32)
        .min(snapshot.line_count());
    // The terminal keeps the page's cells, so the cells this paint writes go to
    // a buffer nothing reads. The rich gutter and the Blame Column write none.
    // Only the letters of a numberless gutter write any, in its one column,
    // which sits past the Blame Column on a blamed page.
    let mut cells = Buffer::empty(Rect {
        width: area.width.min(BLAME_COLUMN_CELLS + 1),
        ..area
    });
    let (gutter_w, components) = paint_page_gutter(
        snapshot,
        top_row,
        end_row,
        &mut cells,
        area,
        gutter,
        fallback_style,
        dim,
        live,
    );
    let notes = page_notes(snapshot, top_row..end_row, gutter);
    let line_fill = decoration_cursor_line(
        snapshot,
        top_row..end_row,
        area,
        gutter_w,
        gutter,
        &notes,
        fallback_style,
        dim,
    );
    let chips = decoration_fold_chips(
        snapshot,
        top_row..end_row,
        area,
        gutter_w,
        gutter,
        fallback_style,
        dim,
    );
    let note_frames = decoration_notes(
        &notes,
        snapshot,
        top_row..end_row,
        area,
        gutter_w,
        gutter,
        fallback_style,
        dim,
    );
    let guides = decoration_guides(
        snapshot,
        top_row..end_row,
        area,
        gutter_w,
        gutter,
        fallback_style,
        dim,
    );
    let corners = decoration_ground_corners(
        snapshot,
        top_row..end_row,
        area,
        gutter_w,
        gutter,
        fallback_style,
        dim,
    );
    let hidden_runs = decoration_hidden_runs(
        snapshot,
        top_row..end_row,
        area,
        gutter,
        fallback_style,
        dim,
    );

    let parts = [
        line_fill,
        components,
        chips,
        note_frames,
        guides,
        corners,
        hidden_runs,
    ];
    let mut frame = Vec::with_capacity(parts.iter().map(Vec::len).sum::<usize>() + 32);
    encode_fill_decorations_scope(&mut frame, pool, index, |out| {
        for part in &parts {
            out.extend_from_slice(part);
        }
    });
    frame
}

/// The bars that fill the cursor line of a page whose `rows` show their text
/// `gutter_w` cells into `area`, for a decorations-only batch.
///
/// The terminal keeps the page's cells, and the bars leave out those with a
/// background of their own. So the line's rows, and no others, paint only to
/// find where those stand, into cells nothing else reads.
///
/// `notes` are the notes of the whole page, as [`paint_page_rows`] takes them.
#[allow(clippy::too_many_arguments)]
fn decoration_cursor_line(
    snapshot: &DisplaySnapshot,
    rows: Range<u32>,
    area: Rect,
    gutter_w: u16,
    gutter: &PageGutter,
    notes: &[(u32, NoteKind, String, Option<String>)],
    pane: Style,
    dim: f32,
) -> Vec<u8> {
    let line = cursor_line_rows(snapshot, rows.clone(), gutter);
    if line.is_empty() {
        return Vec::new();
    }

    let line_area = Rect {
        y: area.y + (line.start - rows.start) as u16,
        height: (line.end - line.start) as u16,
        ..area
    };
    let mut cells = page_buffer(line_area, gutter.theme());
    paint_page_rows(
        snapshot,
        line.clone(),
        line_area,
        gutter_w,
        gutter,
        notes,
        pane,
        dim,
        snapshot.highlighted_endpoints(line),
        &mut cells,
        None,
    );
    cursor_line_bars(snapshot, rows, area, gutter, pane, dim, &cells)
}

/// The fold chips of a page whose `rows` show their text `gutter_w` cells into
/// `area`, for a decorations-only batch.
///
/// The terminal keeps the page's cells, so the rows' chunks are walked only to
/// find the placeholders, into cells nothing reads. A gutter with no
/// [`PageGutter::pixel_rows`] metrics or a snapshot with no fold walks nothing.
fn decoration_fold_chips(
    snapshot: &DisplaySnapshot,
    rows: Range<u32>,
    area: Rect,
    gutter_w: u16,
    gutter: &PageGutter,
    pane: Style,
    dim: f32,
) -> Vec<u8> {
    if gutter.pixel_rows.is_none() || rows.is_empty() || snapshot.fold_snapshot().fold_count() == 0
    {
        return Vec::new();
    }

    let mut cells = Buffer::empty(area);
    let mut spots = Vec::new();
    paint_chunk_rows(
        snapshot.chunks(rows, Highlights::default()),
        area.x + gutter_w,
        area.x + area.width,
        area.y,
        area.y + area.height,
        pane,
        pane,
        pane,
        pane,
        &mut spots,
        &[pane; PreviewPart::ALL.len()],
        &mut cells,
    );
    page_fold_chips(&spots, gutter, pane, dim, &mut cells)
}

/// The runs of `notes`, the notes of a page whose `rows` show their text
/// `gutter_w` cells into `area`, for a decorations-only batch.
///
/// The terminal keeps the page's cells, so a note the page keeps in cells
/// paints into cells nothing reads. A gutter with no
/// [`PageGutter::pixel_rows`] metrics draws its notes in cells alone and
/// answers nothing.
#[allow(clippy::too_many_arguments)]
fn decoration_notes(
    notes: &[(u32, NoteKind, String, Option<String>)],
    snapshot: &DisplaySnapshot,
    rows: Range<u32>,
    area: Rect,
    gutter_w: u16,
    gutter: &PageGutter,
    pane: Style,
    dim: f32,
) -> Vec<u8> {
    if gutter.pixel_rows.is_none() {
        return Vec::new();
    }

    let inner = Rect {
        x: area.x + gutter_w,
        width: area.width.saturating_sub(gutter_w),
        ..area
    };
    page_note_frames(
        notes,
        snapshot,
        rows,
        inner,
        gutter,
        pane,
        dim,
        &mut Buffer::empty(area),
    )
}

/// The indent guide bars of a page whose `rows` show their text `gutter_w`
/// cells into `area`, for a decorations-only batch.
///
/// The terminal keeps the page's cells, so a guide the page keeps in cells
/// paints into cells nothing reads. A gutter with no
/// [`PageGutter::pixel_rows`] metrics draws its guides in cells alone and
/// answers nothing.
fn decoration_guides(
    snapshot: &DisplaySnapshot,
    rows: Range<u32>,
    area: Rect,
    gutter_w: u16,
    gutter: &PageGutter,
    pane: Style,
    dim: f32,
) -> Vec<u8> {
    if gutter.pixel_rows.is_none() {
        return Vec::new();
    }

    let inner = Rect {
        x: area.x + gutter_w,
        width: area.width.saturating_sub(gutter_w),
        ..area
    };
    page_guide_frames(
        snapshot,
        rows,
        inner,
        gutter,
        pane,
        dim,
        &mut Buffer::empty(area),
    )
}

/// The corner bars of the rounded grounds of a page whose `rows` show their
/// text `gutter_w` cells into `area`, for a decorations-only batch.
///
/// The terminal keeps the page's cells, so the grounds paint only to find
/// where they stand, into cells nothing reads. A gutter with no
/// [`PageGutter::pixel_rows`] metrics or no layer with a ground paints none.
fn decoration_ground_corners(
    snapshot: &DisplaySnapshot,
    rows: Range<u32>,
    area: Rect,
    gutter_w: u16,
    gutter: &PageGutter,
    pane: Style,
    dim: f32,
) -> Vec<u8> {
    let layers = gutter.mark_layers();
    if gutter.pixel_rows.is_none() || layers.iter().all(|layer| layer.grounds.is_empty()) {
        return Vec::new();
    }

    let inner = Rect {
        x: area.x + gutter_w,
        width: area.width.saturating_sub(gutter_w),
        ..area
    };
    let mut cells = Buffer::empty(area);
    let runs = line_marks::paint_grounds(
        gutter.marks.as_deref(),
        &layers,
        snapshot,
        inner,
        rows.clone(),
        gutter.theme(),
        &mut cells,
    );
    page_ground_corners(&runs, snapshot, rows, inner, gutter, pane, dim, &cells)
}

/// The hatch and the label of each hidden-run row of a page whose `rows` show
/// in `area`, for a decorations-only batch.
///
/// The terminal keeps the page's cells, so what such a row writes there goes
/// into cells nothing reads. A snapshot that shows every line paints none.
fn decoration_hidden_runs(
    snapshot: &DisplaySnapshot,
    rows: Range<u32>,
    area: Rect,
    gutter: &PageGutter,
    pane: Style,
    dim: f32,
) -> Vec<u8> {
    if !snapshot.shows_ranges() {
        return Vec::new();
    }

    let mut scene = gutter.scene();
    paint_hidden_run_rows(
        snapshot,
        rows.start,
        rows.end,
        area,
        gutter.theme(),
        dim,
        pane,
        &mut Buffer::empty(area),
        Some(&mut scene),
    );
    mem::take(scene.buffer())
}

/// Paint `region_height` document rows starting at display row `top_row` from an
/// owned [`DisplaySnapshot`] into a self-contained VT byte stream.
///
/// Takes a snapshot rather than `&mut EditorState` so a page can render off the
/// run-loop thread. A [`DisplaySnapshot`] is `Send` and carries everything the
/// text needs.
///
/// `endpoints` may span more rows than this page, which is what lets the pages
/// of one refill share a single resolve. It must cover them, since anything it
/// omits paints unhighlighted.
///
/// Paints the line-number gutter, then the text and syntax highlights inset past
/// it, and each row standing for a run of lines the shown ranges hide across the
/// whole page, then the diagnostic spans of [`PageGutter::diagnostics()`] over
/// the text.
/// A page of the focused editor also prints each line's diagnostic message after
/// the text, and a line with a note of [`PageGutter::marks`] draws the note
/// there in place of a message. The same marks draw each line's indent guides
/// in its leading blanks. These are the cells the live grid paints for
/// these rows, minus the cursor and selection a pooled page never carries. Rows
/// past the document end stay blank, and the [`serialize_buffer`] bytes fully
/// repaint the slot regardless of its prior contents.
///
/// A page with a picker preview's number column then marks the row of the line
/// that [`PageGutter::target_line`] sets, as the live preview marks it.
///
/// Inside stoatty the fill of the gutter's cursor line, the rich gutter's
/// sub-cell components, and the hidden-run rows' hatch and labels ride as APC
/// frames appended after the serialized cells, so the terminal captures them
/// onto the page slot. Every other terminal gets degraded cell numbers in the
/// buffer.
///
/// The curly and dotted lines under the diagnostic spans follow the cells as
/// raw VT, ahead of those frames, since a ratatui cell holds no such line.
///
/// `live` offers hunks a caller already resolved, for a run of pages over one
/// snapshot that would otherwise each pay an anchor batch over every hunk in the
/// file. `None` resolves them here, which is what a lone page wants.
///
/// `spotlight` dims the page and lights the walkthrough annotation on it, as the
/// live grid does for the focused editor. A diff-view page takes none, since its
/// columns are not the display columns a spotlight's range maps to.
#[allow(clippy::too_many_arguments)]
pub fn render_page_from_snapshot(
    snapshot: &DisplaySnapshot,
    top_row: u32,
    fallback_style: Style,
    region_width: u16,
    region_height: u16,
    gutter: &PageGutter,
    diff_view: bool,
    dim: f32,
    dials: DiffDials,
    endpoints: Arc<HighlightEndpoints>,
    live: Option<&stoat_state::diff_map::LiveHunks<'_>>,
    spotlight: Option<&Spotlight>,
) -> Vec<u8> {
    let area = Rect::new(0, 0, region_width, region_height);
    let mut buf = page_buffer(area, gutter.theme());

    // A diff-view page paints the two columns itself, including both line-number
    // gutters, so it bypasses the single-column page gutter. Inside stoatty its
    // rich sub-cell components ride as APC frames appended after the serialized
    // cells, faded to match the dimmed grid.
    if diff_view {
        let mut scene = gutter.rich.is_some().then(|| gutter.scene());
        paint_diff_rows(
            snapshot,
            top_row,
            area,
            diff_gutter_digits(snapshot),
            fallback_style,
            gutter.theme(),
            &mut buf,
            scene.as_mut(),
            dim,
            dials,
            gutter
                .current_line
                .map_or(BufferNumbering::Absolute, BufferNumbering::FromLine),
            &[],
            None,
            None,
            false,
        );
        dim_page(&mut buf, area, gutter.theme(), dim);
        let mut bytes = serialize_buffer(&buf);
        if let Some(mut scene) = scene {
            bytes.extend_from_slice(scene.buffer());
        }
        return bytes;
    }

    let end_row = top_row
        .saturating_add(region_height as u32)
        .min(snapshot.line_count());

    let (gutter_w, apc) = paint_page_gutter(
        snapshot,
        top_row,
        end_row,
        &mut buf,
        area,
        gutter,
        fallback_style,
        dim,
        live,
    );

    let mut undercurls = UndercurlBatch::default();
    let overlays = paint_page_rows(
        snapshot,
        top_row..end_row,
        area,
        gutter_w,
        gutter,
        &page_notes(snapshot, top_row..end_row, gutter),
        fallback_style,
        dim,
        endpoints,
        &mut buf,
        Some(&mut undercurls),
    );
    let line_fill = cursor_line_bars(
        snapshot,
        top_row..end_row,
        area,
        gutter,
        fallback_style,
        dim,
        &buf,
    );

    // A text style that sets a background writes it into the cells the text
    // takes, so the mark comes after the text.
    let marked = gutter.number_column != NumberColumn::None && gutter.target_line.is_some();
    let mark = marked.then(|| {
        let mut scene = gutter.scene();
        paint_target_row(
            snapshot,
            top_row,
            area,
            gutter.target_line,
            gutter.number_column == NumberColumn::Scaled,
            gutter.theme(),
            &mut buf,
            &mut scene,
        );
        scene.buffer().clone()
    });

    dim_page(&mut buf, area, gutter.theme(), dim);
    if let Some(spotlight) = spotlight {
        dim_page(&mut buf, area, gutter.theme(), spotlight.dim);
        light_page_range(&mut buf, area, gutter_w, top_row, snapshot, spotlight);
    }
    undercurl::snapshot_cells(&buf, undercurls.spans_mut());
    let mut bytes = serialize_buffer(&buf);
    bytes.extend(undercurl::build(&buf, undercurls.spans()));
    // A later bar draws over an earlier one, so the cursor line's fill goes
    // under all the page lays. The gutter's components and the rows' overlays
    // follow it as a decorations-only batch lays them, so the batch that stands
    // in for them ends the same way.
    bytes.extend_from_slice(&line_fill);
    bytes.extend_from_slice(&apc);
    bytes.extend_from_slice(&overlays);
    if let Some(mark) = mark {
        bytes.extend_from_slice(&mark);
    }
    bytes
}

/// Paint the text of a page's `rows` into `buf` and answer the frames that
/// draw over it.
///
/// The first of `rows` stands at the top of `area`, and the text starts
/// `gutter_w` cells into it. The cells and the frames are those that
/// [`render_page_from_snapshot`] describes past the gutter. The frames hold
/// the fold chips, the line notes, the indent guides, the corners of the tested
/// grounds, and the hidden-run rows, in that order.
///
/// `notes` are the notes of the whole page. One that stands outside `rows`
/// draws nothing, and still holds back the diagnostic messages of its line.
///
/// The lines under the diagnostic spans go to `undercurls`, or nowhere for a
/// caller that reads the cells alone.
#[allow(clippy::too_many_arguments)]
fn paint_page_rows(
    snapshot: &DisplaySnapshot,
    rows: Range<u32>,
    area: Rect,
    gutter_w: u16,
    gutter: &PageGutter,
    notes: &[(u32, NoteKind, String, Option<String>)],
    pane: Style,
    dim: f32,
    endpoints: Arc<HighlightEndpoints>,
    buf: &mut Buffer,
    mut undercurls: Option<&mut UndercurlBatch>,
) -> Vec<u8> {
    if rows.is_empty() {
        return Vec::new();
    }

    let mut spots = Vec::new();
    paint_chunk_rows(
        snapshot.highlighted_chunks_with_endpoints(rows.clone(), endpoints),
        area.x + gutter_w,
        area.x + area.width,
        area.y,
        area.y + area.height,
        pane,
        pane.patch(
            gutter
                .theme()
                .get(stoat_state::theme::scope::UI_VIRTUAL_INLAY),
        ),
        pane.patch(wrap_mark_style(gutter.theme())),
        pane.patch(chip_style(gutter.theme())),
        &mut spots,
        &value_preview_styles(gutter.theme()).map(|style| pane.patch(style)),
        buf,
    );
    let mut frames = page_fold_chips(&spots, gutter, pane, dim, buf);

    let mut hidden_runs = gutter.rich.is_some().then(|| gutter.scene());
    paint_hidden_run_rows(
        snapshot,
        rows.start,
        rows.end,
        area,
        gutter.theme(),
        dim,
        pane,
        buf,
        hidden_runs.as_mut(),
    );

    let inner = Rect {
        x: area.x + gutter_w,
        width: area.width.saturating_sub(gutter_w),
        ..area
    };
    if !gutter.diagnostics.spans.is_empty() {
        let rope = snapshot.buffer_snapshot().rope();
        let mut scratch = DiagnosticPaintScratch::default();
        for visible in visible_byte_ranges(snapshot, rows.start, rows.end) {
            paint_diagnostic_spans(
                gutter.diagnostics.overlapping(&visible),
                &mut scratch,
                visible,
                rope,
                snapshot,
                gutter.theme(),
                pane,
                rows.start,
                rows.end,
                inner,
                area.x + area.width,
                area.y + area.height,
                buf,
                undercurls.as_deref_mut(),
                gutter.diagnostics.colors.as_ref(),
                dim,
            );
        }
        if let Some(cursor) = gutter.diagnostics.eol {
            let by_display_row = snapshot.gutter_numbering() == GutterNumbering::LineColumn;
            let noted = line_marks::noted_lines(notes, by_display_row, snapshot);
            paint_line_diagnostics(
                &gutter.diagnostics.spans,
                &gutter.diagnostics.messages,
                cursor,
                &noted,
                gutter.theme(),
                snapshot,
                rows.start,
                rows.end,
                inner,
                area.x + area.width,
                buf,
            );
        }
    }

    let grounds = line_marks::paint_grounds(
        gutter.marks.as_deref(),
        &gutter.mark_layers(),
        snapshot,
        inner,
        rows.clone(),
        gutter.theme(),
        buf,
    );
    frames.extend(page_note_frames(
        notes,
        snapshot,
        rows.clone(),
        inner,
        gutter,
        pane,
        dim,
        buf,
    ));
    frames.extend(page_guide_frames(
        snapshot,
        rows.clone(),
        inner,
        gutter,
        pane,
        dim,
        buf,
    ));
    frames.extend(page_ground_corners(
        &grounds, snapshot, rows, inner, gutter, pane, dim, buf,
    ));
    if let Some(mut scene) = hidden_runs {
        frames.append(scene.buffer());
    }
    frames
}

/// The frames of the chips over the fold placeholders `spots`, which a page's
/// text paint left in `buf`, at the gutter's [`PageGutter::pixel_rows`]
/// metrics.
///
/// Empty for a gutter with no metrics and for a page with no placeholder. The
/// cells under each chip clear in `buf` as the live grid clears them.
fn page_fold_chips(
    spots: &[ChipSpot],
    gutter: &PageGutter,
    pane: Style,
    dim: f32,
    buf: &mut Buffer,
) -> Vec<u8> {
    let Some(metrics) = gutter.pixel_rows.filter(|_| !spots.is_empty()) else {
        return Vec::new();
    };
    let mut scene = gutter.scene();
    paint_fold_chips(
        spots,
        pane,
        dim,
        gutter.theme(),
        buf,
        Some((metrics, &mut scene)),
    );
    mem::take(scene.buffer())
}

/// The notes of the gutter's [`PageGutter::marks`], its mark layers, and its
/// folded list tails on the lines that display rows `rows` of a page end, in
/// line order, or on the display rows that show them under `line:column`
/// numbering, as the live grid keys them.
///
/// A page carries no cursor, so it draws no cursor's note and no sort target.
fn page_notes(
    snapshot: &DisplaySnapshot,
    rows: Range<u32>,
    gutter: &PageGutter,
) -> Vec<(u32, NoteKind, String, Option<String>)> {
    line_marks::notes_in_view(
        gutter.marks.as_deref(),
        &gutter.mark_layers(),
        &gutter.list_tails,
        None,
        None,
        snapshot,
        rows,
    )
}

/// The frames of `notes`, the notes of a page whose `rows` show their text in
/// `inner`, at the gutter's [`PageGutter::pixel_rows`] metrics.
///
/// A gutter with no metrics paints the notes into the cells of `buf` and
/// answers no frame, as does a page with no note.
#[allow(clippy::too_many_arguments)]
fn page_note_frames(
    notes: &[(u32, NoteKind, String, Option<String>)],
    snapshot: &DisplaySnapshot,
    rows: Range<u32>,
    inner: Rect,
    gutter: &PageGutter,
    pane: Style,
    dim: f32,
    buf: &mut Buffer,
) -> Vec<u8> {
    if notes.is_empty() {
        return Vec::new();
    }

    let mut scene = gutter.scene();
    line_marks::paint_notes(
        notes,
        snapshot.gutter_numbering() == GutterNumbering::LineColumn,
        snapshot,
        inner,
        rows.start,
        rows.end,
        pane,
        dim,
        gutter.theme(),
        buf,
        gutter.pixel_rows.map(|metrics| (metrics, &mut scene)),
    );
    mem::take(scene.buffer())
}

/// The frames of the indent guides of the gutter's [`PageGutter::marks`] on a
/// page whose `rows` show their text in `inner`, at the gutter's
/// [`PageGutter::pixel_rows`] metrics.
///
/// A gutter with no metrics paints the guides into the cells of `buf` and
/// answers no frame, as does a gutter with no marks.
fn page_guide_frames(
    snapshot: &DisplaySnapshot,
    rows: Range<u32>,
    inner: Rect,
    gutter: &PageGutter,
    pane: Style,
    dim: f32,
    buf: &mut Buffer,
) -> Vec<u8> {
    let Some(marks) = gutter.marks.as_deref() else {
        return Vec::new();
    };

    let mut scene = gutter.scene();
    line_marks::paint_guides(
        marks,
        snapshot,
        inner,
        rows.start,
        rows.end,
        pane,
        dim,
        gutter.theme(),
        buf,
        gutter.pixel_rows.map(|metrics| (metrics, &mut scene)),
    );
    mem::take(scene.buffer())
}

/// The frames that round the grounds `runs` of a page whose `rows` show their
/// text in `inner` of `buf`, at the gutter's [`PageGutter::pixel_rows`]
/// metrics.
///
/// The corners take the fill of the gutter's cursor line on its rows and the
/// body of `pane` on every other. A gutter with no metrics keeps the ends
/// square and answers no frame, as does a page with no run.
#[allow(clippy::too_many_arguments)]
fn page_ground_corners(
    runs: &[GroundRun],
    snapshot: &DisplaySnapshot,
    rows: Range<u32>,
    inner: Rect,
    gutter: &PageGutter,
    pane: Style,
    dim: f32,
    buf: &Buffer,
) -> Vec<u8> {
    if runs.is_empty() {
        return Vec::new();
    }

    let body = gutter_background(gutter.theme(), pane);
    let filled = gutter
        .cursor_line
        .map(|(cursor, fill)| (cursor.rows(snapshot), fill));
    let mut scene = gutter.scene();
    line_marks::paint_ground_corners(
        runs,
        |y| match &filled {
            Some((lines, fill)) if lines.contains(&(rows.start + u32::from(y - inner.y))) => {
                Some(dim_rgb(*fill, body?, dim))
            },
            _ => body,
        },
        buf,
        gutter.pixel_rows.map(|metrics| (metrics, &mut scene)),
    );
    mem::take(scene.buffer())
}

/// Blend the page's cells toward the theme background, dimming a pooled page for
/// an unfocused pane the same way the live grid dims. A no-op when `dim` is zero
/// or the theme background is not RGB.
pub fn dim_page(buf: &mut Buffer, area: Rect, theme: &stoat_state::theme::Theme, dim: f32) {
    if dim > 0.0
        && let Some(bg) = crate::render::paint::style_rgb(
            theme
                .try_get(stoat_state::theme::scope::UI_BACKGROUND)
                .and_then(|s| s.bg),
        )
    {
        crate::render::pane::dim_pane_content(buf, area, bg, dim);
    }
}

/// Recolor the cells of `spotlight`'s range that fall on this page, which
/// starts at display row `top_row` with its text `gutter_w` cells in.
///
/// This is the rule the live walkthrough spotlight paints on the grid, so the
/// composite a glide shows matches it. The first row lights from the range's
/// start and the last up to its end, and every row between lights from the
/// line's start to its end.
pub fn light_page_range(
    buf: &mut Buffer,
    area: Rect,
    gutter_w: u16,
    top_row: u32,
    snapshot: &DisplaySnapshot,
    spotlight: &Spotlight,
) {
    let (start, end) = spotlight_display_span(snapshot, spotlight);
    let [r, g, b] = spotlight.color;

    let text_x = u32::from(area.x + gutter_w);
    let right = u32::from(area.x + area.width);
    let page_end = top_row.saturating_add(u32::from(area.height));
    for row in start.row.max(top_row)..end.row.saturating_add(1).min(page_end) {
        let from = if row == start.row { start.column } else { 0 };
        let to = if row == end.row {
            end.column + 1
        } else {
            snapshot.line_len(row)
        };
        let y = area.y + (row - top_row) as u16;
        let columns = (text_x + from).min(right)..(text_x + to).min(right);
        for x in columns {
            buf[(x as u16, y)].set_fg(Color::Rgb(r, g, b));
        }
    }
}

/// The display points of the first and last character `spotlight` lights.
///
/// A page lights the rows between the two, which is also what decides whether a
/// spotlight move changes that page.
pub(crate) fn spotlight_display_span(
    snapshot: &DisplaySnapshot,
    spotlight: &Spotlight,
) -> (DisplayPoint, DisplayPoint) {
    let rope = snapshot.buffer_snapshot().rope();
    let display = |offset: usize| snapshot.buffer_to_display(rope.offset_to_point(offset));
    (
        display(*spotlight.range.start()),
        display(*spotlight.range.end()),
    )
}

/// The gutter inputs an off-run-loop editor page render needs to paint the
/// line-number gutter identically to the live render.
///
/// [`Self::rich`] is `Some` only inside stoatty with every gutter color RGB. The
/// page then emits sub-cell components as APC frames. Otherwise it paints
/// degraded cell numbers styled from [`Self::theme`].
#[derive(Clone)]
pub struct PageGutter {
    line_numbers: bool,
    /// The line that Helix-style relative numbering counts from, or `None` to
    /// paint absolute numbers. Resolved on the run loop so a pooled page
    /// numbers relative to the cursor exactly as the live render does.
    ///
    /// A diff page takes the cursor's 1-based buffer line, and any other page
    /// the count of lines that show above the cursor's.
    current_line: Option<u32>,
    severity: Arc<RowSeverity>,
    pub theme: Arc<stoat_state::theme::Theme>,
    pub rich: Option<RichGutterColors>,
    /// Whether the terminal reads `text_runs` and `bars` batches, which the
    /// scene a page paints its rich gutter into takes from [`Self::scene`].
    batch: bool,
    /// Whether the terminal stores an icon a page declares, which a terminal
    /// at [`stoatty_protocol::PAGE_ICONS_PROTOCOL`] or later does. A page for
    /// an earlier one marks each diagnostic with the hint's dot.
    icons: bool,
    /// The diagnostics a plain editor page paints over its text.
    diagnostics: PageDiagnostics,
    /// The column the page numbers its lines in as a picker preview does, in
    /// place of the line-number gutter and the severity column.
    number_column: NumberColumn,
    /// The 0-based line a picker preview's result lands on, which a page with
    /// a number column marks, or `None` for no mark.
    target_line: Option<u32>,
    /// The Blame Column of a blamed pane's page, or `None` for a page that
    /// shows no column.
    blame: Option<PageBlame>,
    /// The cursor line a plain editor's page fills, with the fill color, or
    /// `None` for a page that fills no line.
    cursor_line: Option<(CursorLine, [u8; 3])>,
    /// The metrics a plain editor's page draws its fold chips and its line
    /// notes at and rounds its tested grounds by, or `None` for a page that
    /// leaves its placeholders in the chip's cell colors, its notes in cells,
    /// and its grounds square.
    pixel_rows: Option<RowMetrics>,
    /// Whether the page's line-number gutter holds a fold-arrow lane, as the
    /// live gutter of an editor with data folds does.
    fold_lane: bool,
    /// The notes a plain editor's page draws after the ends of its lines, or
    /// `None` for a page that draws none.
    marks: Option<Arc<LineMarks>>,
    /// The mark layers a plain editor's page draws over [`Self::marks`], such
    /// as the notes of unsaved edits in View Format.
    layers: Vec<Arc<MarkLayer>>,
    /// The lists of a plain editor whose tails stand folded, whose counts a
    /// page notes over [`Self::marks`].
    list_tails: Vec<ListTailFold>,
}

/// The Blame Column inputs that a blamed pane's page paints from, resolved on
/// the run loop.
///
/// A page shows the column when the live grid does, which is when the pane
/// blames and the theme resolves the column's colors.
#[derive(Clone)]
pub struct PageBlame {
    /// The colors as the live grid paints them, dimmed by the pane's fade.
    pub colors: BlameColors,
    /// The runs as the live grid last resolved them, or `None` before a blame
    /// of the buffer lands.
    pub rows: Option<Arc<BlameRows>>,
    /// HEAD's text and blame of the file, or `None` for a file HEAD does not
    /// hold.
    pub base: Option<Arc<BlameBase>>,
    /// The moment the run loop built the page, which a run's date measures its
    /// age against.
    pub now_epoch: i64,
    /// The index of the commit under the focused pane's cursor, whose runs
    /// draw as the selection, or `None` to select nothing.
    pub selected: Option<u32>,
}

impl PageGutter {
    /// Bundle the gutter inputs resolved on the run loop for an editor page fill.
    ///
    /// `line_numbers` off yields a page with no number gutter, matching a live
    /// render with the gutter disabled. Its text starts at column zero, or at
    /// column one where `severity` holds a diagnostic, which takes the
    /// one-column severity gutter. `current_line` selects relative numbering,
    /// and `None` paints absolute.
    pub fn new(
        line_numbers: bool,
        severity: Arc<RowSeverity>,
        theme: Arc<stoat_state::theme::Theme>,
        rich: Option<RichGutterColors>,
        current_line: Option<u32>,
    ) -> PageGutter {
        PageGutter {
            line_numbers,
            current_line,
            severity,
            theme,
            rich,
            batch: false,
            icons: false,
            diagnostics: PageDiagnostics::default(),
            number_column: NumberColumn::None,
            target_line: None,
            blame: None,
            cursor_line: None,
            pixel_rows: None,
            fold_lane: false,
            marks: None,
            layers: Vec::new(),
            list_tails: Vec::new(),
        }
    }

    /// This gutter at the terminal's batch protocol.
    ///
    /// Off until set, so a page sends one frame per run and bar unless the run
    /// loop learned that the terminal reads batches.
    pub(crate) fn batched(self, batch: bool) -> PageGutter {
        PageGutter { batch, ..self }
    }

    /// This gutter at the terminal's page icon protocol.
    ///
    /// Off until set, so a page marks a diagnostic with a dot unless the run
    /// loop learned that the terminal stores page icons.
    pub fn page_icons(self, icons: bool) -> PageGutter {
        PageGutter { icons, ..self }
    }

    /// This gutter with the Blame Column of `blame` left of it.
    ///
    /// The column takes its cells only when the page has the room that
    /// [`blame::blame_cells`] asks for, as the live grid does.
    pub fn blamed(self, blame: Option<PageBlame>) -> PageGutter {
        PageGutter { blame, ..self }
    }

    /// This gutter filling the rows of `cursor_line` in its fill color, with
    /// bars under the page's text.
    ///
    /// Off until set. Only a page whose gutter draws rich runs draws the bars,
    /// and the line's number composites over the fill. A cell of the line with
    /// a background of its own keeps it, as on the live grid.
    pub fn cursor_line(self, cursor_line: Option<(CursorLine, [u8; 3])>) -> PageGutter {
        PageGutter {
            cursor_line,
            ..self
        }
    }

    /// This gutter drawing each fold placeholder of a plain editor's page as a
    /// chip at `metrics`, each line note as a run, and each tested ground with
    /// round corners, as the live grid draws them under a terminal that reads
    /// pixel rows.
    ///
    /// `None` until set, so a page leaves its placeholders in the chip's cell
    /// colors, its notes in cells, and its grounds square. A page's own scene
    /// states no pixel rows, so the run loop reads the metrics off the frame's
    /// scene and hands them over here.
    pub fn pixel_rows(self, metrics: Option<RowMetrics>) -> PageGutter {
        PageGutter {
            pixel_rows: metrics,
            ..self
        }
    }

    /// This gutter with the notes a plain editor's page draws after the ends
    /// of its lines, as the live grid draws them.
    ///
    /// `None` until set, so a page draws no note. A line with a note prints no
    /// diagnostic message.
    pub fn marks(self, marks: Option<Arc<LineMarks>>) -> PageGutter {
        PageGutter { marks, ..self }
    }

    /// This gutter with the mark layers a plain editor's page draws over its
    /// marks, as the live grid draws them.
    ///
    /// Empty until set.
    pub fn layers(self, layers: Vec<Arc<MarkLayer>>) -> PageGutter {
        PageGutter { layers, ..self }
    }

    /// This gutter with the lists whose tails stand folded in a plain editor,
    /// so a page notes their counts on their opening and closing lines as the
    /// live grid does.
    ///
    /// Empty until set.
    pub fn list_tails(self, list_tails: Vec<ListTailFold>) -> PageGutter {
        PageGutter { list_tails, ..self }
    }

    /// This gutter with a fold-arrow lane before its rule, laid out and drawn
    /// as the live gutter of an editor with data folds.
    ///
    /// Off until set, so a page keeps the plain gutter's width.
    pub fn fold_lane(self, fold_lane: bool) -> PageGutter {
        PageGutter { fold_lane, ..self }
    }

    /// This gutter numbering a picker preview's lines in `column`.
    ///
    /// [`NumberColumn::None`] until set. With any other column the page paints
    /// the column the live preview paints and no line-number gutter or
    /// severity column, whatever [`Self::new`] took.
    ///
    /// See also:
    /// - [`paint_preview_numbers`] for the column's numbers.
    pub fn number_column(self, column: NumberColumn) -> PageGutter {
        PageGutter {
            number_column: column,
            ..self
        }
    }

    /// This gutter marking 0-based `line` as the row a picker preview's result
    /// lands on.
    ///
    /// `None` until set. A page with a [`Self::number_column`] marks the row
    /// as the live preview marks it, and any other page ignores the line.
    ///
    /// See also:
    /// - [`paint_target_row`] for the mark.
    pub fn target_line(self, line: Option<u32>) -> PageGutter {
        PageGutter {
            target_line: line,
            ..self
        }
    }

    /// This gutter with the `diagnostics` that a plain editor page paints over
    /// its text, as the live grid paints them.
    ///
    /// Empty until set, so a page paints no diagnostic span. A diff page
    /// ignores it, since a diff view paints no diagnostics.
    pub fn diagnostics(self, diagnostics: PageDiagnostics) -> PageGutter {
        PageGutter {
            diagnostics,
            ..self
        }
    }

    /// A scene for a page's rich gutter to paint into, at this gutter's batch
    /// protocol.
    fn scene(&self) -> ApcScene {
        let mut scene = ApcScene::new();
        scene.set_batch_protocol(self.batch);
        scene
    }

    /// The theme resolved on the run loop, reused by a diff-view page to style
    /// its two columns off the loop.
    pub fn theme(&self) -> &stoat_state::theme::Theme {
        &self.theme
    }

    /// The gutter's [`Self::layers`], in the order they join a row.
    fn mark_layers(&self) -> Vec<&MarkLayer> {
        self.layers.iter().map(Arc::as_ref).collect()
    }
}

/// The diagnostics a plain editor page paints over its text, resolved on the
/// run loop.
///
/// A page renders off the loop from a [`DisplaySnapshot`], where the editor's
/// anchored span cache does not reach. The spans come from the list that the
/// gutter refresh resolves for each set and buffer version, so a page costs no
/// resolve of its own.
///
/// `colors` is `None` when a severity color is not RGB. The page then paints
/// each span's severity style alone and stamps no curly or dotted line over
/// it, as the live grid does.
///
/// A page prints each line's message after its text only with an `eol`
/// record, which the last live paint leaves when it printed the messages.
#[derive(Clone, Default)]
pub struct PageDiagnostics {
    /// Every diagnostic of the buffer, in start order.
    pub spans: Arc<[ResolvedDiag]>,
    pub colors: Option<SeverityColors>,
    /// The first line of each diagnostic's message, by its index.
    pub messages: Arc<[Box<str>]>,
    /// The cursor inputs of the last live paint's messages, or `None` where
    /// that paint printed none, as the live grid of an unfocused pane prints
    /// none.
    pub eol: Option<EolCursor>,
}

impl PageDiagnostics {
    /// The spans that start before the end of `bytes` and end past its start,
    /// in start order.
    fn overlapping(&self, bytes: &Range<usize>) -> Vec<ResolvedDiag> {
        let starts_before_end = self.spans.partition_point(|span| span.start < bytes.end);
        self.spans[..starts_before_end]
            .iter()
            .filter(|span| span.end > bytes.start)
            .copied()
            .collect()
    }
}

/// Paint the page's gutter, returning the cell columns it reserves and the rich
/// APC frames to append after the page cells.
///
/// A blamed page paints the Blame Column first and the line gutter past it, as
/// [`paint_page_line_gutter`] paints it. The column's surface is a bar in the
/// returned frames, as the live grid draws it under stoatty.
///
/// A gutter with [`PageGutter::number_column`] set paints a picker preview's
/// number column in its place, with the numbers in the returned frames.
///
/// The fill of a [`PageGutter::cursor_line`] is not among the frames, since it
/// depends on the page's text. The number of its line composites over it.
#[allow(clippy::too_many_arguments)]
pub fn paint_page_gutter(
    snapshot: &DisplaySnapshot,
    top_row: u32,
    end_row: u32,
    buf: &mut Buffer,
    area: Rect,
    gutter: &PageGutter,
    fallback_style: Style,
    dim: f32,
    live: Option<&stoat_state::diff_map::LiveHunks<'_>>,
) -> (u16, Vec<u8>) {
    if gutter.number_column != NumberColumn::None {
        let mut scene = gutter.scene();
        let scaled = gutter.number_column == NumberColumn::Scaled;
        let width = paint_preview_numbers(
            snapshot,
            top_row,
            area,
            gutter.theme(),
            buf,
            &mut scene,
            scaled,
            gutter.target_line,
        );
        return (width, scene.buffer().clone());
    }

    let blame_w = gutter.blame.as_ref().map_or(0, |_| {
        blame::blame_cells(area.width, line_gutter_width(snapshot, gutter))
    });
    let Some(blame) = gutter.blame.as_ref().filter(|_| blame_w > 0) else {
        return paint_page_line_gutter(
            snapshot,
            top_row,
            end_row,
            buf,
            area,
            gutter,
            fallback_style,
            dim,
            live,
        );
    };

    let mut scene = gutter.scene();
    let visible = end_row.saturating_sub(top_row).min(u32::from(area.height));
    let (folded, _) = gutter_geometry(snapshot, top_row, visible);
    let lines = blame.rows.as_deref().map(|rows| BlameLines {
        rows,
        base: blame.base.as_deref(),
        now_epoch: blame.now_epoch,
        selected: blame.selected,
    });
    blame::paint_blame_column(
        lines.as_ref(),
        &folded,
        Rect {
            width: blame_w,
            ..area
        },
        &blame.colors,
        buf,
        Some(&mut scene),
    );

    let past_column = Rect {
        x: area.x + blame_w,
        width: area.width - blame_w,
        ..area
    };
    let (width, components) = paint_page_line_gutter(
        snapshot,
        top_row,
        end_row,
        buf,
        past_column,
        gutter,
        fallback_style,
        dim,
        live,
    );
    let mut frames = mem::take(scene.buffer());
    frames.extend_from_slice(&components);
    (blame_w + width, frames)
}

/// The rows of `rows` that the gutter's cursor line fills on a page.
///
/// Empty for a gutter with no cursor line or no rich colors, and for a line
/// outside `rows`.
fn cursor_line_rows(
    snapshot: &DisplaySnapshot,
    rows: Range<u32>,
    gutter: &PageGutter,
) -> Range<u32> {
    let Some((cursor, _)) = gutter.cursor_line.filter(|_| gutter.rich.is_some()) else {
        return rows.start..rows.start;
    };
    let line = cursor.rows(snapshot);
    line.start.max(rows.start)..line.end.min(rows.end)
}

/// The frames of the bars that fill the gutter's cursor line on a page whose
/// `rows` stand in `area` of `buf`, under the cells that show the body of
/// `pane`.
///
/// The terminal draws a page's bars over the backgrounds of its cells. A cell
/// that carries a background of its own, such as a tested value's or an inlay
/// hint's, takes no bar and keeps it, as it does on the live grid. Neighboring
/// rows that fill the same columns share their bars, so a line with no such
/// cell takes one bar across the page.
///
/// The bars fade toward the gutter's background by `dim`, as the gutter's
/// other colors fade.
fn cursor_line_bars(
    snapshot: &DisplaySnapshot,
    rows: Range<u32>,
    area: Rect,
    gutter: &PageGutter,
    pane: Style,
    dim: f32,
    buf: &Buffer,
) -> Vec<u8> {
    let (Some((_, fill)), Some(rich)) = (gutter.cursor_line, gutter.rich.as_ref()) else {
        return Vec::new();
    };
    let body = pane_body(gutter.theme(), pane);
    let color = dim_rgb(fill, rich.bg, dim);

    let filled: Vec<(u16, Vec<Range<u16>>)> = cursor_line_rows(snapshot, rows.clone(), gutter)
        .map(|row| area.y + (row - rows.start) as u16)
        .map(|y| (y, runs_showing(body, y, area, buf)))
        .collect();

    let mut bars = BarBatch::default();
    for alike in filled.chunk_by(|(_, above), (_, below)| above == below) {
        let (y, runs) = &alike[0];
        for run in runs {
            let cells = Rect::new(run.start, *y, run.end - run.start, alike.len() as u16);
            let bar = Bar {
                x: 0,
                y: 0,
                width: cells.width * 16,
                height: cells.height * 16,
                color,
                radius: 0,
                corners: 0,
            };
            bars.push(cells, bar);
        }
    }

    let mut scene = gutter.scene();
    bars.flush(&mut scene);
    mem::take(scene.buffer())
}

/// The runs of columns in `area` whose cells on row `y` of `buf` show the
/// background `body`.
fn runs_showing(body: Color, y: u16, area: Rect, buf: &Buffer) -> Vec<Range<u16>> {
    let columns: Vec<u16> = (area.left()..area.right())
        .filter(|&x| buf[(x, y)].bg == body)
        .collect();
    columns
        .chunk_by(|left, right| left + 1 == *right)
        .map(|run| run[0]..run[run.len() - 1] + 1)
        .collect()
}

/// The cells that the line-number gutter or the severity column of `gutter`
/// reserves on a page of `snapshot`, measured before the paint as the live
/// grid measures them.
fn line_gutter_width(snapshot: &DisplaySnapshot, gutter: &PageGutter) -> u16 {
    match (gutter.line_numbers, gutter.severity.is_empty()) {
        (true, _) => measure_gutter_width(
            gutter_width_digits(snapshot),
            gutter.rich.as_ref().map(|rich| rich.number_scale),
            gutter.fold_lane,
            snapshot.gutter_numbering(),
        ),
        (false, true) => 0,
        (false, false) => 1,
    }
}

/// Paint the page's line-number gutter into `area`, returning the cell columns
/// it reserves and the rich APC frames to append after the page cells.
///
/// In rich mode the sub-cell components draw into a scratch scene whose bytes
/// ride the fill, leaving the gutter cells in `buf` at the page background. In
/// fallback mode the degraded numbers paint into `buf` and no bytes are
/// returned.
///
/// With line numbers off, a page whose rows carry a diagnostic keeps the
/// one-column severity gutter of the live grid. It marks each diagnostic row
/// with a bar in the returned frames under RGB severity colors, and with a
/// letter in `buf` otherwise. A page with no diagnostic answers `(0, empty)`,
/// so its text starts at the left of `area`.
#[allow(clippy::too_many_arguments)]
fn paint_page_line_gutter(
    snapshot: &DisplaySnapshot,
    top_row: u32,
    end_row: u32,
    buf: &mut Buffer,
    area: Rect,
    gutter: &PageGutter,
    fallback_style: Style,
    dim: f32,
    live: Option<&stoat_state::diff_map::LiveHunks<'_>>,
) -> (u16, Vec<u8>) {
    if !gutter.line_numbers {
        if gutter.severity.is_empty() {
            return (0, Vec::new());
        }
        let rows = severity_rows(snapshot, &gutter.severity, top_row..end_row, area.height);
        let mut scene = gutter.diagnostics.colors.is_some().then(|| gutter.scene());
        paint_severity_column(
            &rows,
            Rect { width: 1, ..area },
            gutter.diagnostics.colors.as_ref(),
            gutter_background(gutter.theme(), fallback_style),
            dim,
            gutter.theme(),
            buf,
            scene.as_mut(),
        );
        return (
            1,
            scene.map_or_else(Vec::new, |mut scene| scene.buffer().clone()),
        );
    }

    let visible = end_row.saturating_sub(top_row).min(area.height as u32);
    let (folded, width_digits) = gutter_geometry(snapshot, top_row, visible);

    let diff_marks = match live {
        Some(live) => crate::render::editor::gutter_diff_marks_from(live, &folded),
        None => gutter_diff_marks(snapshot, &folded),
    };
    let fold_arrows = gutter
        .fold_lane
        .then(|| gutter_fold_arrows(snapshot, &folded, top_row..top_row + visible));
    let row_marks = (snapshot.gutter_numbering() == GutterNumbering::LineColumn)
        .then(|| display_row_severity(snapshot, &gutter.diagnostics.spans, top_row..end_row));
    let signs = line_marks::sign_rows(&gutter.mark_layers(), snapshot, top_row..end_row);

    match &gutter.rich {
        Some(rich) => {
            let mut lines = gutter_component_lines(
                &folded,
                top_row,
                &gutter.severity,
                row_marks.as_ref(),
                &diff_marks,
                (&rich.diff, &rich.colors),
                gutter
                    .current_line
                    .map(|cursor| gutter_steps(snapshot, top_row, cursor)),
                gutter
                    .cursor_line
                    .map(|(cursor, fill)| (cursor, dim_rgb(fill, rich.bg, dim))),
                &[],
                fold_arrows.as_ref(),
                &inked_signs(&signs, [rich.moved_fg, rich.written_fg]),
            );
            // A terminal before the page icon protocol drops the icons a page
            // declares. A page for such a terminal marks each diagnostic with
            // the hint's dot run in place of its icon.
            if !gutter.icons {
                for diagnostic in lines.iter_mut().filter_map(|line| line.diagnostic.as_mut()) {
                    diagnostic.kind = None;
                }
            }
            let widget = rich_gutter(
                &lines,
                width_digits,
                GutterInk::of(rich),
                rich.number_scale,
                gutter.fold_lane,
                snapshot.gutter_numbering(),
            );
            let mut scene = gutter.scene();
            // The components write only the scene, so `buf` keeps its cells.
            widget.draw_components(area, buf, &mut scene);
            (widget.cell_width(), scene.buffer().clone())
        },
        None => {
            let width = draw_fallback_line_numbers(
                &folded,
                top_row,
                width_digits,
                &gutter.severity,
                row_marks.as_ref(),
                &diff_marks,
                fold_arrows.as_ref(),
                &signs,
                gutter
                    .current_line
                    .map(|cursor| gutter_steps(snapshot, top_row, cursor)),
                area,
                &gutter.theme,
                buf,
            );
            (width, Vec::new())
        },
    }
}

/// Render conflict-view page `index` from owned parts and wrap it in the pool
/// fill frames, so the returned bytes are a self-contained fill the terminal
/// applies to slot `index`.
///
/// The conflict analogue of [`render_review_page_from_parts`]. It calls the same
/// [`render_conflict_rows`] the live grid calls, so a wheel glide keeps all
/// three columns rather than dropping to the bare center buffer the plain-editor
/// page would paint.
///
/// A page only exists inside stoatty, so it paints the MergeGrid the live grid
/// paints there. The grid's bars, numbers, and chip runs ride as APC frames
/// after the serialized cells, the way the diff gutter's components reach a
/// page.
#[allow(clippy::too_many_arguments)]
pub fn render_conflict_page_from_parts(
    snapshot: &DisplaySnapshot,
    state: &ConflictViewState,
    theme: &stoat_state::theme::Theme,
    pool: u32,
    index: u64,
    fallback_style: Style,
    region_width: u16,
    region_height: u16,
) -> Vec<u8> {
    let scroll_row = index
        .saturating_mul(region_height as u64)
        .min(u32::MAX as u64) as u32;
    let area = Rect::new(0, 0, region_width, region_height);
    let mut buf = page_buffer(area, theme);

    // The live paint of the same frame leaves the layout current, so a page
    // reads the state it shares with the editor. One arriving without a current
    // layout builds its own copy, which is what every page used to do.
    let mut built = None;
    if state.derived_current(snapshot).is_none() {
        let mut copy = state.clone();
        copy.derived(snapshot);
        built = Some(copy);
    }
    let source = built.as_ref().unwrap_or(state);
    let (doc, derived) = source
        .derived_current(snapshot)
        .expect("the layout is current or was just built");

    let mut scene = ApcScene::new();
    render_conflict_rows(
        snapshot,
        doc,
        derived,
        scroll_row,
        area,
        fallback_style,
        theme,
        &mut buf,
        None,
        None,
        Some(GridPaint {
            scene: &mut scene,
            cursor_row: None,
            chip_menu: state.chip_menu,
            layout: None,
            hover: None,
        }),
    );
    let mut bytes = serialize_buffer(&buf);
    bytes.extend_from_slice(scene.buffer());

    let mut frame = Vec::with_capacity(bytes.len() + 16);
    encode_fill_scope(&mut frame, pool, index, |out| out.extend_from_slice(&bytes));
    frame
}

/// Render one page of a row-oriented surface into a fresh region-sized
/// [`Buffer`], returning the page's self-contained VT byte stream.
///
/// `paint` receives the page buffer, the page's area, the document row the page
/// starts at, and a scene. Every list and popup page below shares that shape and
/// differs only in which painter runs, so each one adapts to this rather than
/// keeping its own copy.
///
/// The scene's frames follow the serialized cells inside the page's fill, the
/// way the diff gutter's rich components reach a page. That is what makes a
/// list's selection bar or a commit graph glide with the rows instead of
/// staying pinned to the live grid.
fn render_rows_page(
    region_width: u16,
    region_height: u16,
    page: u64,
    theme: &stoat_state::theme::Theme,
    paint: impl FnOnce(&mut Buffer, Rect, usize, &mut ApcScene),
) -> Vec<u8> {
    let area = Rect::new(0, 0, region_width, region_height);
    let mut buf = page_buffer(area, theme);
    let mut scene = ApcScene::new();

    let start_row = page
        .saturating_mul(region_height as u64)
        .min(usize::MAX as u64) as usize;
    paint(&mut buf, area, start_row, &mut scene);

    let mut bytes = serialize_buffer(&buf);
    bytes.extend_from_slice(scene.buffer());
    bytes
}

/// Render `region_height` rows of the file finder list starting at document
/// row `page * region_height` into a fresh region-sized [`Buffer`], returning
/// the page's self-contained VT byte stream.
///
/// Mirrors [`render_editor_page`] but paints finder result rows, so a pooled
/// page matches the live list at that scroll position. A wrapped label takes
/// more than one row, so `tops`, the document row of each measured result from
/// [`row_tops`], places the page's first row, and a page past them paints no
/// row. The finder is read-only here.
///
/// With `pixels` the page is a page of a pixel list, which starts at the
/// page's first physical px row and draws its rows as nudged runs and bars.
/// `data_open` decides the `opens as` tags of the rows of data files.
///
/// [`row_tops`]: crate::render::picker::row_tops
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_finder_page(
    finder: &FileFinder,
    home: Option<&Path>,
    data_open: &BTreeMap<String, DataOpen>,
    tops: &[u32],
    page: u64,
    theme: &stoat_state::theme::Theme,
    region_width: u16,
    region_height: u16,
    pixels: Option<RowMetrics>,
) -> Vec<u8> {
    render_rows_page(
        region_width,
        region_height,
        page,
        theme,
        |buf, area, _, scene| {
            let Some(start) = list_page_start(tops, page, region_height, pixels) else {
                return;
            };
            paint_finder_rows(
                finder, home, data_open, area, start, theme, false, pixels, buf, scene,
            )
        },
    )
}

/// Where page `index` of a path list's pool starts, from the document rows
/// `tops` of each measured result, or `None` past the last of them.
///
/// The page of a pixel list starts at its first physical px row, as `pixels`
/// measures one.
fn list_page_start(
    tops: &[u32],
    index: u64,
    region_height: u16,
    pixels: Option<RowMetrics>,
) -> Option<RowStart> {
    let row = page_top_row(index, region_height);
    match pixels {
        Some(metrics) => metrics.start(tops, row.saturating_mul(u32::from(metrics.cell[1]))),
        None => page_start(tops, row),
    }
}

/// Render `region_height` rows of the code-search match list starting at row
/// `page * region_height` into a fresh region-sized [`Buffer`], returning the
/// page's self-contained VT byte stream.
///
/// Mirrors [`render_finder_page`] but paints match rows. The finder is
/// read-only here -- the page index alone selects the rows.
pub(crate) fn render_code_search_page(
    finder: &CodeSearchFinder,
    git_root: &Path,
    page: u64,
    theme: &stoat_state::theme::Theme,
    region_width: u16,
    region_height: u16,
) -> Vec<u8> {
    render_rows_page(
        region_width,
        region_height,
        page,
        theme,
        |buf, area, start_row, scene| {
            paint_match_rows(finder, area, start_row, git_root, theme, false, buf, scene)
        },
    )
}

/// Render `region_height` rows of the symbol finder list starting at row
/// `page * region_height` into a fresh region-sized [`Buffer`], returning the
/// page's self-contained VT byte stream.
///
/// Mirrors [`render_finder_page`] but paints symbol rows. The finder is
/// read-only here -- the page index alone selects the rows.
pub(crate) fn render_symbol_finder_page(
    finder: &SymbolFinder,
    git_root: &Path,
    page: u64,
    theme: &stoat_state::theme::Theme,
    region_width: u16,
    region_height: u16,
) -> Vec<u8> {
    render_rows_page(
        region_width,
        region_height,
        page,
        theme,
        |buf, area, start_row, scene| {
            paint_symbol_rows(finder, area, start_row, git_root, theme, false, buf, scene)
        },
    )
}

/// Render `region_height` rows of the command-palette result list starting at
/// row `page * region_height` into a fresh region-sized [`Buffer`], returning
/// the page's self-contained VT byte stream.
///
/// Mirrors [`render_finder_page`] but paints palette result rows. The page
/// index alone selects the rows, and the list is read-only here. Each name
/// leaves out its first `name_offset` bytes, as the live list does under a
/// group. The rows of the `action` list that `namespace` names read their
/// keys from `keys`, and a `cli` command's row reads its help in `specs`, as
/// the live list reads them.
///
/// With `pixels` the page is a page of a pixel list, which starts at the
/// page's first physical px row as [`command_page_start`] places it. A page
/// past the list's end paints no row.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_palette_page(
    filtered: &[PaletteCommand],
    match_indices: &[Vec<u32>],
    selected: usize,
    name_offset: usize,
    namespace: Namespace,
    keys: &ActionKeys,
    specs: &HashMap<String, CliSpecState>,
    page: u64,
    theme: &stoat_state::theme::Theme,
    region_width: u16,
    region_height: u16,
    pixels: Option<RowMetrics>,
) -> Vec<u8> {
    render_rows_page(
        region_width,
        region_height,
        page,
        theme,
        |buf, area, start_row, scene| {
            let start = match pixels {
                Some(metrics) => {
                    let row = page_top_row(page, region_height);
                    let at = row.saturating_mul(u32::from(metrics.cell[1]));
                    let Some(start) = command_page_start(filtered, at, metrics) else {
                        return;
                    };
                    start
                },
                None => RowStart {
                    result: start_row,
                    skip: 0,
                },
            };
            paint_palette_rows(
                filtered,
                match_indices,
                selected,
                name_offset,
                namespace,
                keys,
                specs,
                area,
                start,
                theme,
                false,
                pixels,
                buf,
                scene,
            )
        },
    )
}

/// Render `region_height` rows of the palette's inline argument-picker list
/// starting at document row `page * region_height` into a fresh region-sized
/// [`Buffer`], returning the page's self-contained VT byte stream.
///
/// Mirrors [`render_finder_page`] but paints the picker's path rows through the
/// shared [`crate::render::picker::paint_path_rows`], so a pooled page matches
/// the live inline picker. `tops` places the page's first row, and `pixels`
/// makes it a page of a pixel list, and `data_open` decides the tags, as they
/// do for the finder. The picker is read-only here.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_arg_page(
    picker: &ArgPicker,
    home: Option<&Path>,
    data_open: &BTreeMap<String, DataOpen>,
    tops: &[u32],
    page: u64,
    theme: &stoat_state::theme::Theme,
    region_width: u16,
    region_height: u16,
    pixels: Option<RowMetrics>,
) -> Vec<u8> {
    render_rows_page(
        region_width,
        region_height,
        page,
        theme,
        |buf, area, _, scene| {
            let Some(start) = list_page_start(tops, page, region_height, pixels) else {
                return;
            };
            let row_style = if picker.fallback_active() {
                theme.get(stoat_state::theme::scope::UI_TEXT_MUTED)
            } else {
                theme.get(stoat_state::theme::scope::UI_TEXT)
            };
            crate::render::picker::paint_path_rows(
                &arg_rows(picker, home, data_open),
                RowMarks::Modified(picker.modified_paths()),
                area,
                start,
                theme,
                row_style,
                false,
                pixels,
                buf,
                scene,
            )
        },
    )
}

/// Render `region_height` rows of the completion popup list starting at row
/// `page * region_height` into a fresh region-sized [`Buffer`], returning the
/// page's self-contained VT byte stream.
///
/// Mirrors [`render_finder_page`] but paints completion rows; the page index
/// alone selects the rows, and the list is read-only here.
pub(crate) fn render_completion_page(
    popup: &CompletionPopup,
    selected_idx: Option<usize>,
    prefix: &str,
    page: u64,
    theme: &stoat_state::theme::Theme,
    region_width: u16,
    region_height: u16,
) -> Vec<u8> {
    render_rows_page(
        region_width,
        region_height,
        page,
        theme,
        |buf, area, start_row, scene| {
            paint_completion_rows(
                popup,
                selected_idx,
                prefix,
                start_row,
                area,
                theme,
                false,
                buf,
                scene,
            )
        },
    )
}

/// Render `region_height` rows of the help entry list starting at row
/// `page * region_height` into a fresh region-sized [`Buffer`], returning the
/// page's self-contained VT byte stream.
///
/// Mirrors [`render_finder_page`] but paints help list rows; the page index
/// alone selects the rows, and the list is read-only here.
pub fn render_help_list_page(
    help: &Help,
    page: u64,
    theme: &stoat_state::theme::Theme,
    region_width: u16,
    region_height: u16,
) -> Vec<u8> {
    render_rows_page(
        region_width,
        region_height,
        page,
        theme,
        |buf, area, start_row, scene| {
            paint_help_list_rows(help, area, start_row, theme, false, buf, scene)
        },
    )
}

/// Render `region_height` lines of the selected help entry's detail starting at
/// line `page * region_height` into a fresh region-sized [`Buffer`], returning
/// the page's self-contained VT byte stream.
///
/// Mirrors [`render_help_list_page`] but paints the detail body. The page index
/// alone selects the lines, and the detail is read-only here. `surface` picks
/// the editor surface over the raised fill, as [`paint_help_detail_rows`] reads
/// it.
pub(crate) fn render_help_detail_page(
    help: &Help,
    page: u64,
    theme: &stoat_state::theme::Theme,
    surface: bool,
    region_width: u16,
    region_height: u16,
) -> Vec<u8> {
    render_rows_page(
        region_width,
        region_height,
        page,
        theme,
        |buf, area, start_row, _| {
            paint_help_detail_rows(help, area, start_row, theme, surface, buf)
        },
    )
}

/// Render `region_height` rows of the commit list starting at row
/// `page * region_height` into a fresh region-sized [`Buffer`], returning the
/// page's self-contained VT byte stream.
///
/// Mirrors [`render_finder_page`] but paints commit rows; the page index alone
/// selects the rows, and the list is read-only here.
pub fn render_commits_page(
    state: &CommitListState,
    page: u64,
    theme: &stoat_state::theme::Theme,
    region_width: u16,
    region_height: u16,
) -> Vec<u8> {
    render_rows_page(
        region_width,
        region_height,
        page,
        theme,
        |buf, area, start_row, scene| {
            paint_commit_rows(state, area, start_row, theme, false, buf, scene)
        },
    )
}

/// Render `region_height` rows of the commit picker's table, graph column
/// included, starting at row `page * region_height`.
///
/// `lanes` is the graph's lane count from
/// [`CommitPicker::graph_lanes`](stoat_state::commit_picker::CommitPicker::graph_lanes),
/// or `None` when the column is hidden. The page splits its own region by that
/// count rather than taking the live rects, since a page sits at the origin and
/// would have to translate them back anyway.
///
/// The graph's stroked lines ride as APC frames appended after the serialized
/// cells, the same way the diff gutter's rich components reach a page. That is
/// what makes them glide with the rows instead of staying pinned to the live
/// grid.
pub fn render_commit_picker_list_page(
    picker: &stoat_state::commit_picker::CommitPicker,
    lanes: Option<u16>,
    page: u64,
    theme: &stoat_state::theme::Theme,
    region_width: u16,
    region_height: u16,
) -> Vec<u8> {
    use crate::render::commit_picker::{
        graph_width, paint_commit_graph, paint_commit_picker_rows, picker_graph,
    };

    let graph_cells = lanes.map(graph_width).unwrap_or(0).min(region_width);

    render_rows_page(
        region_width,
        region_height,
        page,
        theme,
        |buf, area, start_row, scene| {
            let table = Rect::new(
                graph_cells,
                0,
                area.width.saturating_sub(graph_cells),
                area.height,
            );
            // The column header sits above the pool region, so the page hands the
            // painter a zero-height rect it will never write into.
            let header = Rect::new(table.x, 0, table.width, 0);
            paint_commit_picker_rows(picker, start_row, header, table, theme, false, buf, scene);

            if graph_cells > 0 {
                let graph = Rect::new(0, 0, graph_cells, area.height);
                paint_commit_graph(
                    &picker_graph(picker, theme),
                    start_row,
                    graph,
                    theme,
                    buf,
                    scene,
                );
            }
        },
    )
}

/// Render `region_height` rows of the commit picker's diff preview starting at
/// row `page * region_height`.
///
/// Thin because [`crate::render::commits::render_commit_preview`] already takes
/// a row offset and a scene. The preview's per-row separator bars ride that
/// scene onto the page, so they glide with the diff rows rather than staying
/// pinned to the live grid.
pub fn render_commit_picker_preview_page(
    doc: &stoat_state::review_session::DiffDocument,
    page: u64,
    theme: &stoat_state::theme::Theme,
    dials: crate::render::commits::PreviewDials,
    region_width: u16,
    region_height: u16,
) -> Vec<u8> {
    render_rows_page(
        region_width,
        region_height,
        page,
        theme,
        |buf, area, skip_rows, scene| {
            crate::render::commits::render_commit_preview(
                doc, theme, area, skip_rows, dials, buf, scene,
            )
        },
    )
}

/// Render `region_height` rows of the git status modal's stack starting at
/// row `page * region_height`.
///
/// The stack's rows are the rows its pool scrolls by, so a page paints the
/// rows a live paint scrolled to its first row shows. The lanes, the numbers,
/// and the headers' rules and chips ride the page's scene, so they glide with
/// the rows.
pub fn render_git_status_stack_page(
    paint: &crate::render::git_status::stack::StackPaint<'_>,
    page: u64,
    region_width: u16,
    region_height: u16,
) -> Vec<u8> {
    render_rows_page(
        region_width,
        region_height,
        page,
        paint.theme,
        |buf, area, skip_rows, scene| {
            crate::render::git_status::stack::render_stack(paint, area, skip_rows, buf, scene)
        },
    )
}

/// A page-sized buffer blanked to the editor surface.
///
/// A page is composited beside the live grid, whose panes clear their content to
/// the same blank. A page left at Reset paints the hosting terminal's background
/// next to stoat's, and the two disagree for as long as the glide runs.
pub fn page_buffer(area: Rect, theme: &stoat_state::theme::Theme) -> Buffer {
    Buffer::filled(area, crate::render::surface_blank(theme))
}

#[cfg(test)]
mod tests {

    use super::non_pane_pool;
    use crate::render::{STATUS_LANE, content_lane, review::DiffDials};
    use std::sync::Arc;
    use stoat_state::{
        pool_state::GLOBAL_PANE_INDEX_BASE, test_fixture::smooth_scroll::page_endpoints,
    };

    /// A diff-view page must paint the same two columns as the live grid, so
    /// stoatty diff scrolling rides the pool path without a settle-handoff shift.
    #[test]
    fn diff_view_page_paints_the_two_column_body() {
        use super::{
            BufferNumbering, PageGutter, Rect, diff_gutter_digits, page_buffer, paint_diff_rows,
            render_page_from_snapshot, serialize_buffer,
        };
        use crate::render::editor::RowSeverity;
        use std::sync::RwLock;
        use stoat_language::structural_diff;
        use stoat_scheduler::{Executor, TestScheduler};
        use stoat_state::{
            buffer::{BufferId, TextBuffer},
            diff_map::DiffMap,
            display_map::DisplayMap,
            multi_buffer::MultiBuffer,
            theme::{Theme, scope},
        };

        let base = "keep\nold\ntail\n";
        let text = "keep\nnew\ntail\n";
        let mut tb = TextBuffer::with_text(BufferId::new(0), text);
        tb.diff_map = Some(DiffMap::from_structural_changes(
            structural_diff::diff(base, text),
            Arc::new(base.to_string()),
            text,
        ));
        let shared = Arc::new(RwLock::new(tb));
        let multi = MultiBuffer::singleton(shared);
        let executor = Executor::new(Arc::new(TestScheduler::new()));
        let mut display_map = DisplayMap::new(multi, executor, stoat_state::test_notify());
        display_map.set_show_deleted_blocks(true);
        let snapshot = display_map.snapshot();

        let theme = Theme::empty();
        let fallback = theme.get(scope::UI_TEXT);
        let gutter = PageGutter::new(
            true,
            Arc::new(RowSeverity::default()),
            Arc::new(theme.clone()),
            None,
            None,
        );
        let area = Rect::new(0, 0, 40, 8);

        let mut expected = page_buffer(area, &theme);
        paint_diff_rows(
            &snapshot,
            0,
            area,
            diff_gutter_digits(&snapshot),
            fallback,
            &theme,
            &mut expected,
            None,
            0.0,
            DiffDials::shipped(),
            BufferNumbering::Absolute,
            &[],
            None,
            None,
            false,
        );
        let expected = serialize_buffer(&expected);

        let got = render_page_from_snapshot(
            &snapshot,
            0,
            fallback,
            40,
            8,
            &gutter,
            true,
            0.0,
            DiffDials::shipped(),
            page_endpoints(&snapshot, 0, 8),
            None,
            None,
        );
        assert_eq!(
            got, expected,
            "the diff-view page paints the two-column body, not the single-column path"
        );
    }

    /// A page painted from the refill's shared hunks matches one that resolved
    /// its own.
    ///
    /// Sharing them is what spares a run of pages an anchor batch over every
    /// hunk in the file per page. It is only sound because the answer does not
    /// vary by page, and a divergence would show as a diff gutter marking the
    /// wrong rows on some pages and not others.
    ///
    /// The buffer is edited after the diff was taken, so the hunks' stored rows
    /// and their live rows differ. Without that the two paths would agree for
    /// the wrong reason, both reading rows that never moved.
    #[test]
    fn shared_hunks_paint_the_page_that_resolving_per_page_does() {
        use super::{PageGutter, page_top_row, render_page_fill};
        use crate::render::editor::RowSeverity;
        use std::sync::RwLock;
        use stoat_language::structural_diff;
        use stoat_scheduler::{Executor, TestScheduler};
        use stoat_state::{
            buffer::{BufferId, TextBuffer},
            diff_map::DiffMap,
            display_map::DisplayMap,
            multi_buffer::MultiBuffer,
            theme::{Theme, scope},
        };

        let base: String = (0..40).map(|i| format!("line {i}\n")).collect();
        let text: String = (0..40)
            .map(|i| {
                if i % 7 == 0 {
                    format!("edited {i}\n")
                } else {
                    format!("line {i}\n")
                }
            })
            .collect();

        let mut tb = TextBuffer::with_text(BufferId::new(0), &text);
        tb.diff_map = Some(DiffMap::from_structural_changes(
            structural_diff::diff(&base, &text),
            Arc::new(base),
            &text,
        ));
        // Inserting above every hunk drags each one's anchors down, so the live
        // rows are not the rows the diff recorded.
        tb.edit(0..0, "// header\n// header\n");
        let shared_buf = Arc::new(RwLock::new(tb));

        let multi = MultiBuffer::singleton(shared_buf);
        let executor = Executor::new(Arc::new(TestScheduler::new()));
        let mut display_map = DisplayMap::new(multi, executor, stoat_state::test_notify());
        let snapshot = display_map.snapshot();

        let theme = Theme::empty();
        let fallback = theme.get(scope::UI_TEXT);
        let gutter = PageGutter::new(
            true,
            Arc::new(RowSeverity::default()),
            Arc::new(theme.clone()),
            None,
            None,
        );

        let diff_map = snapshot.diff_map().expect("the fixture carries a diff");
        let live = diff_map.live_hunks(snapshot.buffer_snapshot());
        assert!(
            live.gutter_mark_for_line(7).is_some() || live.gutter_mark_for_line(9).is_some(),
            "the fixture must place a mark on a shifted row for this to test anything",
        );

        let height = 6u16;
        for index in 0..5u64 {
            let fill = |live| {
                render_page_fill(
                    &snapshot,
                    5,
                    index,
                    fallback,
                    40,
                    height,
                    &gutter,
                    false,
                    0.0,
                    DiffDials::shipped(),
                    page_endpoints(&snapshot, page_top_row(index, height), height),
                    live,
                    None,
                )
            };
            assert_eq!(
                fill(Some(&live)),
                fill(None),
                "page {index} painted differently from shared hunks",
            );
        }
    }

    #[test]
    fn non_pane_pool_ids_are_distinct_and_above_the_base() {
        use super::non_pane_pool::{
            BASE, COMMITS, COMPLETION, FINDER, GIT_STATUS_PREVIEW, HELP_DETAIL, HELP_LIST, HOVER,
            PALETTE, SYMBOL, WORKSPACE_SYMBOL,
        };
        use std::collections::BTreeSet;

        let ids = [
            COMMITS,
            FINDER,
            PALETTE,
            COMPLETION,
            HELP_LIST,
            HELP_DETAIL,
            SYMBOL,
            WORKSPACE_SYMBOL,
            HOVER,
            GIT_STATUS_PREVIEW,
        ];
        assert!(
            ids.iter().all(|&id| id >= BASE),
            "every non-pane pool id sits at or above the base"
        );

        let unique: BTreeSet<u32> = ids.iter().copied().collect();
        assert_eq!(
            unique.len(),
            ids.len(),
            "non-pane pool ids must be pairwise distinct: {ids:?}"
        );
    }

    #[test]
    fn global_pane_pool_ids_stay_under_the_non_pane_base() {
        assert_eq!(
            (
                GLOBAL_PANE_INDEX_BASE < non_pane_pool::BASE,
                content_lane(GLOBAL_PANE_INDEX_BASE) < STATUS_LANE,
            ),
            (true, true),
            "a global pane pool should sit under every non-pane id, and its lane under the status lane",
        );
    }

    /// A pooled palette page leaves the group token out of each name, as the
    /// live list does under a group.
    #[test]
    fn a_palette_page_leaves_the_group_token_out() {
        use super::render_palette_page;
        use std::collections::HashMap;
        use stoat_action::registry;
        use stoat_state::{
            command_palette::{Namespace, PaletteCommand},
            keymap::ActionKeys,
            theme::Theme,
        };

        let entry = registry::lookup_alias("git log").expect("git log is a command");
        let page = |name_offset| {
            let bytes = render_palette_page(
                &[PaletteCommand::Action(entry)],
                &[Vec::new()],
                0,
                name_offset,
                Namespace::Commands,
                &ActionKeys::new(),
                &HashMap::new(),
                0,
                &Theme::empty(),
                100,
                1,
                None,
            );
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let (whole, grouped) = (page(0), page("git ".len()));
        assert_eq!(
            (
                whole.contains("git log"),
                grouped.contains("git log"),
                grouped.contains(entry.def.short_desc()),
            ),
            (true, false, true),
        );
    }

    /// A page measures its line-number gutter as the live grid measures it,
    /// four label characters wider under `line:column` numbering and a cell
    /// wider with the fold-arrow lane, so at the pane width where the Blame
    /// Column stops fitting both paints leave it out. At the Small scale a
    /// sub-cell lane sets a seven-character label's box two cells wider than
    /// a three-digit number's.
    #[test]
    fn a_page_counts_labels_and_the_arrow_lane_in_its_gutter_width() {
        use super::{PageGutter, line_gutter_width};
        use crate::render::editor::{RowSeverity, resolve_rich_gutter};
        use ratatui::style::Style;
        use std::sync::RwLock;
        use stoat_scheduler::{Executor, TestScheduler};
        use stoat_state::{
            buffer::{BufferId, TextBuffer},
            display_map::{DisplayMap, GutterNumbering},
            multi_buffer::MultiBuffer,
            theme::Theme,
            theme_colors::RichGutterColors,
        };

        let rich = {
            let src = r##"theme t {
                ui.text.fg = "#111111";
                ui.background.bg = "#000000";
                ui.diagnostic.fg = "#ff0000";
            }"##;
            let (config, _) = stoat_config::parse(src);
            let theme =
                Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads");
            resolve_rich_gutter(&theme, Style::default())
                .expect("every gutter color resolves to RGB")
        };
        let gutter = |rich| {
            let severity = Arc::new(RowSeverity::default());
            PageGutter::new(true, severity, Arc::new(Theme::empty()), rich, None)
        };
        let cells = gutter(None);
        let sub_cell = gutter(Some(RichGutterColors {
            number_scale: 208,
            ..rich
        }));
        let width = |text: &str, gutter: &PageGutter, numbering, lane| {
            let buffer = TextBuffer::with_text(BufferId::new(0), text);
            let mut display_map = DisplayMap::new(
                MultiBuffer::singleton(Arc::new(RwLock::new(buffer))),
                Executor::new(Arc::new(TestScheduler::new())),
                stoat_state::test_notify(),
            );
            display_map.set_gutter_numbering(numbering);
            line_gutter_width(&display_map.snapshot(), &gutter.clone().fold_lane(lane))
        };
        let (short, long) = ("one\ntwo\n", "line\n".repeat(120));

        assert_eq!(
            [
                width(short, &cells, GutterNumbering::Line, false),
                width(short, &cells, GutterNumbering::LineColumn, false),
                width(short, &cells, GutterNumbering::Line, true),
                width(&long, &sub_cell, GutterNumbering::Line, true),
                width(&long, &sub_cell, GutterNumbering::LineColumn, true),
            ],
            [5, 9, 6, 7, 9]
        );
    }
}
