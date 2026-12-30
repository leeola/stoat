use crate::render::{
    picker::{FILTER_PROMPT, FilterHeader, Footer},
    text::{text_width, write_str, write_str_clipped},
};
use ratatui::{buffer::Buffer, layout::Rect};
use std::path::Path;
use stoat_state::{
    code_search::{CodeSearchFinder, SearchMode},
    paths,
    theme::{Theme, scope},
    workspace::Workspace,
};

/// The code search's key line, each a bound key and the word for what it does.
const CODE_SEARCH_HINTS: [(&str, &str); 3] = [
    ("Enter", "open"),
    ("C-d/C-u", "preview"),
    ("S-Tab", "regex/ast"),
];

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_code_search(
    finder: &mut CodeSearchFinder,
    ws: &mut Workspace,
    theme: &Theme,
    chrome: &crate::render::editor::ResolvedChrome,
    area: Rect,
    zoom: i8,
    list_share: u16,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    // Search hits are unbounded and each one is worth reading in context, so the
    // modal asks for the whole area rather than measuring a list it would only
    // ever outgrow.
    let Some(layout) = crate::render::file_finder::file_finder_layout(
        area,
        (u16::MAX, u16::MAX),
        zoom,
        list_share,
    ) else {
        return;
    };

    let git_root = ws.git_root.clone();
    let label = code_search_label(finder);
    let modal_style = theme.get(scope::UI_MODAL_PALETTE);
    crate::render::chrome::list_plate(buf, layout.modal, modal_style, theme, &mut *scene);

    let inner = layout.inner;
    let separator_style = theme.get(scope::UI_BORDER_INACTIVE);

    crate::render::picker::filter_header(
        buf,
        inner,
        &FilterHeader {
            label: &label,
            prompt: FILTER_PROMPT,
            count: None,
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
        crate::render::chrome::list_islands(layout.list, layout.preview, plate, theme, buf, scene);
    }
    finder.preview_rows = None;
    if let Some(preview_rect) = layout.preview {
        if plate.is_none() {
            crate::render::chrome::vline(
                buf,
                layout.list.x + layout.list.width,
                layout.list.y,
                layout.list.height,
                separator_style,
                scene,
            );
        }
        let rows = crate::render::picker::render_picker_preview(
            &mut finder.preview,
            preview_rect,
            theme,
            chrome,
            ws,
            buf,
            scene,
        );
        finder.preview_rows = Some(rows as usize);
    }

    finder.viewport_rows = Some(layout.list.height as usize);
    let start_row =
        crate::render::picker::window_start(finder.selected, layout.list.height as usize);
    paint_match_rows(
        finder,
        layout.list,
        start_row,
        &git_root,
        theme,
        true,
        buf,
        scene,
    );

    if let Some(footer) = layout.footer {
        let parts = Footer {
            hints: &CODE_SEARCH_HINTS,
            ..Footer::default()
        };
        crate::render::picker::modal_footer(buf, footer, &parts, plate, theme, scene);
    }
}

/// Paint the match list into `area`, starting at match `start_row`.
///
/// Each row shows a dim `path:line:col` location and the matched line's
/// snippet. The caller picks the window rather than the painter deriving it,
/// so a pooled page paints rows the selection is nowhere near.
///
/// The selected row draws through
/// [`chrome::selected_row`](crate::render::chrome::selected_row) with
/// `panels`, which a pool page passes false.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_match_rows(
    finder: &CodeSearchFinder,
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

    let dim_style = theme.get(scope::UI_TEXT_MUTED);
    if finder.invalid_pattern {
        write_str(buf, area.x + 1, area.y, "invalid pattern", dim_style);
        return;
    }

    let row_style = theme.get(scope::UI_TEXT);

    let end_x = area.x + area.width;
    let label_x = area.x + 1;

    for (row_idx, m) in finder.matches.iter().skip(start_row).take(rows).enumerate() {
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

        let location = format!(
            "{}:{}:{}",
            paths::display_relative(&m.path, git_root),
            m.line,
            m.column,
        );
        let location_style = if is_selected { style } else { dim_style };
        write_str_clipped(buf, label_x, row, &location, location_style, end_x);

        let snippet_x = label_x + text_width(&location) as u16 + 2;
        if snippet_x < end_x {
            write_str_clipped(buf, snippet_x, row, &m.snippet, style, end_x);
        }
    }
}

/// The header label, carrying the active search mode, and for AST the target
/// language.
fn code_search_label(finder: &CodeSearchFinder) -> String {
    match finder.mode {
        SearchMode::Regex => "Search \u{00B7} regex".to_string(),
        SearchMode::Ast => {
            let lang = finder.target_lang.as_ref().map(|l| l.name).unwrap_or("?");
            format!("Search \u{00B7} ast ({lang})")
        },
    }
}
