use crate::render::{
    paint::paint_matches,
    picker::{FILTER_PROMPT, FilterHeader, Footer, PICKER_HINTS},
    text::{clip_to_last_cols, text_width, write_str_clipped},
};
use lsp_types::SymbolKind;
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Style,
    widgets::{Block, Borders},
};
use std::path::Path;
use stoat_language::LanguageRegistry;
use stoat_state::{
    markdown::StyledLine,
    paths,
    symbol_finder::{SymbolFinder, SymbolFinderScope, SymbolTarget},
    theme::{Theme, scope},
    workspace::Workspace,
};

/// Box rows the chrome takes around the list. Two borders, the prompt row, the
/// separator under it, and the key line's row inside the bottom border.
const CHROME_ROWS: u16 = 5;

/// Lay out the centered symbol finder modal within `area`, or `None` when
/// `area` is too small to host it.
///
/// Returns the modal box, its inner rect (prompt, separator, body, then the key
/// line's row), the result-list rect, and an optional preview pane rect. The
/// preview appears only when the body is wide enough, so a narrow modal stays
/// list-only. The key line is the modal's
/// [`footer_rect`](crate::render::picker::footer_rect).
///
/// `content_rows` is the symbols the list holds, which the box grows to fit past
/// its recommended 32 rows. `zoom` is the user's step count from
/// [`modal_zoom`](stoat_state::app::Stoat::modal_zoom), and `list_share` the width
/// the list takes from [`modal_split`](stoat_state::app::Stoat::modal_split).
pub fn symbol_finder_layout(
    area: Rect,
    content_rows: u16,
    zoom: i8,
    list_share: u16,
) -> Option<(Rect, Rect, Rect, Option<Rect>)> {
    let modal = crate::render::chrome::modal_box(
        area,
        (120, content_rows.saturating_add(CHROME_ROWS)),
        (crate::render::chrome::list_modal_width(area), 32),
        (40, 12),
        zoom,
    )?;
    let inner = Block::default().borders(Borders::ALL).inner(modal);

    let body_top = inner.y + 2;
    let body_height = crate::render::picker::footer_rect(modal)
        .y
        .saturating_sub(body_top);
    if body_height == 0 {
        return None;
    }
    let (list, preview) = crate::render::picker::split_list_preview(
        inner.x,
        body_top,
        inner.width,
        body_height,
        80,
        crate::render::picker::MIN_PANE_COLUMNS,
        list_share,
    );
    Some((modal, inner, list, preview))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_symbol_finder(
    finder: &mut SymbolFinder,
    ws: &mut Workspace,
    theme: &Theme,
    theme_epoch: u64,
    chrome: &crate::render::editor::ResolvedChrome,
    languages: &LanguageRegistry,
    area: Rect,
    zoom: i8,
    list_share: u16,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    let Some((modal, inner, list, preview)) =
        symbol_finder_layout(area, finder.content_rows, zoom, list_share)
    else {
        return;
    };

    let label = match finder.scope {
        SymbolFinderScope::Document => "Symbols \u{00B7} document",
        SymbolFinderScope::Changes => "Symbols \u{00B7} changes",
        SymbolFinderScope::Workspace => "Symbols \u{00B7} workspace",
    };
    let modal_style = theme.get(scope::UI_MODAL_PALETTE);
    crate::render::chrome::list_plate(buf, modal, modal_style, theme, &mut *scene);

    let separator_style = theme.get(scope::UI_BORDER_INACTIVE);

    crate::render::picker::filter_header(
        buf,
        inner,
        &FilterHeader {
            label,
            prompt: FILTER_PROMPT,
            count: Some((finder.filtered.len(), finder.entries.len())),
            chips: &[],
        },
        &finder.input,
        ws,
        theme,
        chrome,
        &mut *scene,
    );

    let plate = crate::render::chrome::plate_colors(theme, scene);
    if let Some(plate) = plate {
        crate::render::chrome::list_islands(list, preview, plate, theme, buf, scene);
    }
    if let Some(preview_rect) = preview {
        if plate.is_none() {
            crate::render::chrome::vline(
                buf,
                list.x + list.width,
                list.y,
                list.height,
                separator_style,
                scene,
            );
        }
        // Under the plate the rule sits inside the preview's Island, on the
        // editor surface, so it takes the color of a rule there.
        let doc_rule = match plate {
            Some(_) => theme
                .try_get(scope::UI_DIVIDER)
                .filter(|style| style.fg.is_some())
                .unwrap_or(separator_style),
            None => separator_style,
        };
        let source_rect = match finder.styled_doc_lines(theme_epoch, theme, languages) {
            Some(lines) => render_doc_pane(lines, preview_rect, doc_rule, buf, scene),
            None => preview_rect,
        };
        let rows = crate::render::picker::render_picker_preview(
            &mut finder.preview,
            source_rect,
            theme,
            chrome,
            ws,
            buf,
            scene,
        );
        finder.preview_rows = Some(rows as usize);
    }

    let git_root = ws.git_root.clone();
    finder.viewport_rows = Some(list.height as usize);
    let start_row = crate::render::picker::window_start(finder.selected, list.height as usize);
    paint_symbol_rows(finder, list, start_row, &git_root, theme, true, buf, scene);

    let parts = Footer {
        hints: &PICKER_HINTS,
        ..Footer::default()
    };
    let footer = crate::render::picker::footer_rect(modal);
    crate::render::picker::modal_footer(buf, footer, &parts, plate, theme, scene);
}

/// Paint the symbol list into `area`, starting at symbol `start_row`.
///
/// Each row shows the title with fuzzy-match highlighting on the left and a dim
/// kind and 1-based line suffix on the right. The caller picks the window
/// rather than the painter deriving it, so a pooled page paints rows the
/// selection is nowhere near.
///
/// The selected row draws through
/// [`chrome::selected_row`](crate::render::chrome::selected_row) with
/// `panels`, which a pool page passes false.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_symbol_rows(
    finder: &SymbolFinder,
    area: Rect,
    start_row: usize,
    git_root: &Path,
    theme: &Theme,
    panels: bool,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    let rows = area.height as usize;
    if rows == 0 {
        return;
    }

    let row_style = theme.get(scope::UI_TEXT);
    let match_style = theme.list_match();
    let dim_style = theme.get(scope::UI_TEXT_MUTED);

    let end_x = area.x + area.width;
    let label_x = area.x + 1;

    // Reused across the painted rows rather than allocated per row, since a row
    // past the indexed block derives its offsets here.
    let mut derived = Vec::new();
    let mut matching = stoat_state::fuzzy::Scratch::default();

    for (row_idx, &idx) in finder
        .filtered
        .iter()
        .skip(start_row)
        .take(rows)
        .enumerate()
    {
        let indices = finder.row_indices(start_row + row_idx, &mut derived, &mut matching);
        let row = area.y + row_idx as u16;
        let is_selected = start_row + row_idx == finder.selected;
        let style = match is_selected {
            true => crate::render::chrome::selected_row(
                Rect::new(area.x, row, area.width, 1),
                row_style,
                panels,
                theme,
                buf,
                scene,
            ),
            false => {
                for col in area.x..end_x {
                    buf[(col, row)].set_char(' ').set_style(row_style);
                }
                row_style
            },
        };

        let entry = &finder.entries[idx];

        let suffix = match &entry.target {
            SymbolTarget::Workspace { path, .. } | SymbolTarget::Excerpt { path, .. } => {
                format!(
                    " {}:{}",
                    paths::display_relative(path, git_root),
                    entry.line + 1
                )
            },
            SymbolTarget::Offset(_) => {
                format!(" {} :{}", symbol_kind_label(entry.kind), entry.line + 1)
            },
        };
        let suffix_x = end_x.saturating_sub(text_width(&suffix) as u16);
        if suffix_x > label_x {
            let suffix_style = if is_selected { style } else { dim_style };
            write_str_clipped(buf, suffix_x, row, &suffix, suffix_style, end_x);
        }

        let title = &entry.title;
        let width = suffix_x.saturating_sub(label_x) as usize;
        let (shown, text_x) = if text_width(title) > width && width > 1 {
            buf[(label_x, row)].set_char('\u{2026}').set_style(style);
            (clip_to_last_cols(title, width - 1), label_x + 1)
        } else {
            (title.as_str(), label_x)
        };
        let dropped = title[..title.len() - shown.len()].chars().count();

        write_str_clipped(buf, text_x, row, shown, style, suffix_x);
        paint_matches(
            buf,
            (text_x, row, suffix_x),
            shown,
            dropped,
            indices,
            match_style,
        );
    }
}

/// Paint the hover doc `lines` into the top half of `area`, with an hline below
/// them, and return the rect the source preview should fill in the lower rows.
/// Lines beyond the pane width are clipped, and a control char of the server's
/// doc draws as its picture.
///
/// Takes the lines already styled rather than the markdown behind them. This
/// runs on every paint the modal is up for, and rendering markdown parses each
/// fenced code block and builds a style per byte.
fn render_doc_pane(
    lines: &[StyledLine],
    area: Rect,
    separator_style: Style,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) -> Rect {
    let max_doc_rows = (area.height / 2).max(1);
    let doc_rows = (lines.len() as u16).min(max_doc_rows);
    if doc_rows == 0 {
        return area;
    }

    let end_x = area.x + area.width;
    for (row_idx, line) in lines.iter().take(doc_rows as usize).enumerate() {
        let y = area.y + row_idx as u16;
        let mut x = area.x;
        for (text, style) in line {
            write_str_clipped(buf, x, y, text, *style, end_x);
            x = x.saturating_add(text_width(text) as u16);
        }
    }

    let separator_row = area.y + doc_rows;
    crate::render::chrome::hline(
        buf,
        area.x,
        separator_row,
        area.width,
        separator_style,
        scene,
    );
    let source_y = separator_row + 1;
    let source_height = (area.y + area.height).saturating_sub(source_y);
    Rect::new(area.x, source_y, area.width, source_height)
}

/// Short display label for a symbol's [`SymbolKind`], or empty when the server
/// gave none.
fn symbol_kind_label(kind: Option<SymbolKind>) -> &'static str {
    let Some(kind) = kind else {
        return "";
    };
    match kind {
        SymbolKind::FILE => "file",
        SymbolKind::MODULE => "mod",
        SymbolKind::NAMESPACE => "ns",
        SymbolKind::PACKAGE => "pkg",
        SymbolKind::CLASS => "class",
        SymbolKind::METHOD => "method",
        SymbolKind::PROPERTY => "prop",
        SymbolKind::FIELD => "field",
        SymbolKind::CONSTRUCTOR => "ctor",
        SymbolKind::ENUM => "enum",
        SymbolKind::INTERFACE => "iface",
        SymbolKind::FUNCTION => "fn",
        SymbolKind::VARIABLE => "var",
        SymbolKind::CONSTANT => "const",
        SymbolKind::STRUCT => "struct",
        SymbolKind::ENUM_MEMBER => "variant",
        SymbolKind::TYPE_PARAMETER => "type",
        _ => "sym",
    }
}

#[cfg(test)]
mod tests {
    use super::{paint_symbol_rows, render_doc_pane, symbol_finder_layout};
    use crate::render::picker::test_support::{
        ROW_SELECT, rounded_row_boxes, rounded_row_theme, row_boxes,
    };
    use ratatui::{
        buffer::{Buffer, Cell},
        layout::Rect,
        style::{Color, Style},
    };
    use std::path::Path;
    use stoat_state::{
        buffer::BufferId,
        picker::DEFAULT_LIST_SHARE,
        symbol_finder::{SymbolTarget, test_support::finder},
        theme::Theme,
    };

    /// The doc pane used to pass no scene, so its separator fell back to dash
    /// glyphs while every sibling separator in the same modal drew a hairline.
    /// A hairline writes no glyphs at all, so the absence of dashes is what
    /// says the scene arrived.
    #[test]
    fn the_doc_separator_is_a_hairline_when_the_style_resolves() {
        let area = Rect::new(0, 0, 40, 10);
        let mut buf = Buffer::empty(area);
        let mut scene = stoat_widgets::ApcScene::new();
        let rgb = Style::default().fg(Color::Rgb(1, 2, 3));

        let doc = vec![vec![("one line of doc".to_string(), Style::default())]];
        let source = render_doc_pane(&doc, area, rgb, &mut buf, &mut scene);

        let separator_row = source.y - 1;
        let painted: String = (area.x..area.x + area.width)
            .map(|x| buf[(x, separator_row)].symbol())
            .collect();
        assert!(
            !painted.contains('\u{2500}'),
            "the separator row holds no dash glyphs: {painted:?}"
        );
        assert!(
            !scene.buffer().is_empty(),
            "and the hairline reached the scene"
        );
    }

    #[test]
    fn a_short_symbol_list_keeps_the_recommended_box() {
        let (modal, ..) = symbol_finder_layout(Rect::new(0, 0, 200, 60), 5, 0, DEFAULT_LIST_SHARE)
            .expect("the area hosts the finder");
        assert_eq!(
            modal,
            Rect::new(20, 14, 160, 32),
            "content under the recommended size leaves the box at 160x32, centered"
        );
    }

    /// The box has to carry exactly the chrome its list sits under, or a list
    /// sized to fit would still scroll by however far the count is off.
    #[test]
    fn a_long_symbol_list_grows_the_box_to_show_every_row() {
        let (modal, _, list, _) =
            symbol_finder_layout(Rect::new(0, 0, 200, 60), 40, 0, DEFAULT_LIST_SHARE)
                .expect("the area hosts the finder");
        assert_eq!(modal.height, 45, "forty symbols plus five chrome rows");
        assert_eq!(
            list.height, 40,
            "and the body then holds all forty without scrolling"
        );
    }

    #[test]
    fn a_list_larger_than_the_area_stops_at_the_margin() {
        let (modal, ..) =
            symbol_finder_layout(Rect::new(0, 0, 200, 60), u16::MAX, 0, DEFAULT_LIST_SHARE)
                .expect("the area hosts the finder");
        assert_eq!(modal.height, 56, "growth stops at the area less its margin");
    }

    /// A title and the path behind it take their cells. A title longer than its
    /// room shows its end behind an ellipsis, from the first glyph that fits
    /// whole. A match colors the cells of its chars in each.
    #[test]
    fn a_wide_title_is_cut_and_colored_by_its_cells() {
        let (config, _) = stoat_config::parse(r##"theme t { ui.list.match.fg = "#010203"; }"##);
        let theme = Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads");
        let mut f = finder(&[
            "\u{672c}a",
            "\u{65e5}\u{672c}ab",
            "\u{65e5}\u{672c}\u{8a9e}\u{65e5}\u{672c}a",
        ]);
        f.entries[0].target = SymbolTarget::Excerpt {
            buffer: BufferId::new(0),
            path: "/r/\u{65e5}.rs".into(),
            offset: 0,
        };
        f.refilter("\u{672c}a");
        let area = Rect::new(0, 0, 14, 3);
        let mut buf = Buffer::empty(area);
        paint_symbol_rows(
            &f,
            area,
            0,
            Path::new("/r"),
            &theme,
            true,
            &mut buf,
            &mut stoat_widgets::ApcScene::new(),
        );

        let row = |y: u16, lit: bool| -> String {
            (0..14)
                .map(|x| &buf[(x, y)])
                .filter(|cell| !lit || cell.fg == Color::Rgb(1, 2, 3))
                .map(Cell::symbol)
                .collect()
        };
        assert_eq!(
            [0, 1, 2].map(|y| (row(y, false), row(y, true))),
            [
                " \u{672c} a   \u{65e5} .rs:1",
                " \u{65e5} \u{672c} ab     :1",
                " \u{2026}\u{8a9e} \u{65e5} \u{672c} a   :1",
            ]
            .map(|row| (row.to_string(), "\u{672c} a".to_string())),
        );
    }

    /// The second span of a doc line stands behind the cells of the first.
    #[test]
    fn a_wide_span_of_a_doc_takes_its_cells() {
        let area = Rect::new(0, 0, 8, 4);
        let mut buf = Buffer::empty(area);
        let plain = Style::default();
        let spans = ["\u{65e5}\u{672c}", "ab\u{8a9e}x"].map(|text| (text.to_string(), plain));
        render_doc_pane(
            &[spans.to_vec()],
            area,
            plain,
            &mut buf,
            &mut stoat_widgets::ApcScene::new(),
        );

        let row: String = (0..8).map(|x| buf[(x, 0)].symbol()).collect();
        assert_eq!(row, "\u{65e5} \u{672c} ab\u{8a9e} ");
    }

    /// In a live scene the selected symbol's row draws as the rounded row's box
    /// across the list.
    #[test]
    fn the_selected_symbol_draws_the_rounded_row() {
        let mut f = finder(&["a", "b", "c"]);
        f.move_selection(1);
        let area = Rect::new(2, 1, 30, 3);
        let mut scene = stoat_widgets::ApcScene::new();
        paint_symbol_rows(
            &f,
            area,
            0,
            Path::new("/r"),
            &rounded_row_theme(),
            true,
            &mut Buffer::empty(Rect::new(0, 0, 34, 5)),
            &mut scene,
        );

        assert_eq!(
            row_boxes(scene.bytes(), Rect::new(2, 2, 30, 1)),
            rounded_row_boxes(ROW_SELECT),
        );
    }
}
