//! The Commit Preview's box, painted as the BlamePreview board draws it.
//!
//! The box is the boards' L modal. It takes the window less one column on each
//! side, from the first row under the tab bar to the window's last row, so it
//! covers the panes and the status rows and leaves the tab bar in view.
//!
//! Inside the box, a header row names the commit, with its meta and a
//! read-only chip at its right. One Island holds the patch, and the key line
//! lists the preview's keys. A terminal without the plate look draws the same
//! cells inside a bordered frame.

use crate::render::{
    TypeScale,
    chrome::{self, ISLAND_BOTTOM, ISLAND_SIDE, ISLAND_TOP},
    commit_patch,
    commits::PreviewDials,
    paint,
    picker::{self, Footer, PlateHeader},
    text,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    widgets::{Block, Borders, StatefulWidget},
};
use std::mem;
use stoat_state::{
    blame,
    commit_preview::{self, CommitPreview},
    theme::{Theme, TypeRole, scope},
};
use stoat_widgets::{
    ApcScene,
    panel::Panel,
    text_run::{self, TextRun},
};
use stoatty_protocol::command::{BorderStyle, Edge, PanelShadow};

/// The modal's name, which leads the header.
const LABEL: &str = "Commit";

/// The read-only chip's text.
const CHIP: &str = "preview \u{b7} read-only";

/// The word the patch's rows show while the patch builds.
const LOADING: &str = "loading\u{2026}";

/// Where the preview's parts go in a window.
pub(crate) struct PreviewLayout {
    /// The cells of the box, with its border rows and columns.
    modal: Rect,
    /// The rows inside the border.
    inner: Rect,
    /// The rows the patch scrolls in.
    pub(crate) body: Rect,
    /// The key line's rows, the inner rect's last row and the border row under
    /// it.
    footer: Rect,
}

/// The preview's layout in the window `full` under `tab_rows` rows of tab bar,
/// or `None` for a window with no row for the patch.
///
/// The header takes the inner rect's first two rows, and the key line takes
/// its last row, so the patch scrolls in the rows between them.
pub(crate) fn commit_preview_layout(full: Rect, tab_rows: u16) -> Option<PreviewLayout> {
    let modal = Rect::new(
        full.x + 1,
        full.y + tab_rows,
        full.width.saturating_sub(2),
        full.height.saturating_sub(tab_rows),
    );
    let inner = Block::default().borders(Borders::ALL).inner(modal);
    if inner.width == 0 || inner.height <= 3 {
        return None;
    }
    Some(PreviewLayout {
        modal,
        inner,
        body: Rect::new(inner.x, inner.y + 2, inner.width, inner.height - 3),
        footer: picker::footer_rect(modal),
    })
}

/// Paint the preview over the window `full`, under `tab_rows` rows of tab bar.
///
/// The paint clamps the preview's scroll to the patch's last page, since only
/// a built patch knows how many rows it has.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_commit_preview_modal(
    preview: &mut CommitPreview,
    now_epoch: i64,
    theme: &Theme,
    dials: PreviewDials,
    full: Rect,
    tab_rows: u16,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let Some(layout) = commit_preview_layout(full, tab_rows) else {
        return;
    };
    let style = theme.get(scope::UI_MODAL_PICKER);
    chrome::list_plate(buf, layout.modal, style, theme, scene);
    let plate = chrome::plate_colors(theme, scene);
    if let Some(plate) = plate {
        let edges = [ISLAND_TOP, ISLAND_SIDE, ISLAND_BOTTOM, ISLAND_SIDE];
        chrome::modal_island(layout.body, edges, plate, theme, buf, scene);
    }

    let meta = meta_spans(preview, now_epoch, theme);
    let title = [(
        preview.commit.info.summary.clone(),
        theme.get(scope::UI_TEXT).add_modifier(Modifier::BOLD),
    )];
    let header = PlateHeader {
        label: LABEL,
        title: &title,
        meta: &meta,
        chip: Some(CHIP),
    };
    picker::plate_header(buf, layout.inner, &header, theme, scene);
    paint_body(preview, theme, dials, layout.body, buf, scene);

    let hints: Vec<(&str, &str)> = preview
        .hints
        .iter()
        .map(|(key, label)| (key.as_str(), label.as_str()))
        .collect();
    let footer = Footer {
        hints: &hints,
        ..Footer::default()
    };
    picker::modal_footer(buf, layout.footer, &footer, plate, theme, scene);
}

/// The header's meta, which names the author, the date, the parent the patch
/// is against, and the change size once the build lands.
fn meta_spans(preview: &CommitPreview, now_epoch: i64, theme: &Theme) -> Vec<(String, Style)> {
    let info = &preview.commit.info;
    let muted = theme.get(scope::UI_TEXT_MUTED);
    let dot = || (" \u{b7} ".to_owned(), muted);
    let mut parts = vec![
        (info.author_name.clone(), muted),
        dot(),
        (
            blame::date_time(info.time, preview.commit.utc_offset_minutes, now_epoch),
            muted,
        ),
        dot(),
    ];
    match info.parents.get(preview.parent) {
        Some(parent) => {
            parts.push(("against parent ".to_owned(), muted));
            parts.push((
                parent.chars().take(7).collect(),
                theme.get(scope::VCS_COMMIT_SHA),
            ));
        },
        None => parts.push(("root commit".to_owned(), muted)),
    }
    if let Some((files, added, removed)) = preview.summary {
        let files = match files {
            1 => "1 file".to_owned(),
            files => format!("{files} files"),
        };
        parts.extend([
            dot(),
            (format!("{files} "), muted),
            (format!("+{added}"), theme.get(scope::DIFF_ADDED)),
            (" ".to_owned(), muted),
            (format!("\u{2212}{removed}"), theme.get(scope::DIFF_DELETED)),
        ]);
    }
    parts
}

/// Ring `row`, the row of the patch that holds the origin's line, in the
/// focused border's color.
///
/// Without a live scene the row takes no ring. The ring is a panel, and a
/// panel hides the scene components declared before it inside its box, so it
/// goes before the row's lane, numbers, and rule.
fn paint_origin_ring(row: Rect, theme: &Theme, scene: &mut ApcScene) {
    let Some(border) =
        paint::style_rgb(theme.get(scope::UI_BORDER_FOCUSED).fg).filter(|_| scene.live())
    else {
        return;
    };
    Panel {
        style: BorderStyle::Light,
        border,
        corner_radius: 0,
        fill: None,
        shadow: PanelShadow::None_,
        edges: Edge::symmetric(0, 0),
        corners: 0,
        fillets: 0,
        fillet_radius: 2,
        hatch: None,
        above_pools: true,
        backdrop: false,
        anchor: None,
    }
    .draw_components(row, scene);
}

/// Name where the reader came from at the right end of `row`, in the focused
/// border's color, as `label` after a left-pointing triangle.
///
/// Under a live scene the name is a Caption-scale run that ends a cell short
/// of the row's right edge, on the background of the cell under it, so it
/// covers the code it overlaps. Without one it is cells that end at the same
/// place.
fn paint_origin_label(
    label: &str,
    row: Rect,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let text = format!("\u{25c2} {label}");
    let style = theme.get(scope::UI_BORDER_FOCUSED);
    let last = row.right() - 1;
    let Some(color) = paint::style_rgb(style.fg).filter(|_| scene.live()) else {
        let width = text::text_width(&text) as u16;
        text::write_str(buf, last.saturating_sub(width), row.y, &text, style);
        return;
    };

    let scale = theme.type_scale(TypeRole::Caption);
    let advance = text_run::advance_sixteenths(text.chars().count(), scale);
    TextRun {
        col: -(advance as i16),
        row: 0,
        scale,
        color,
        bg: paint::style_rgb(Some(buf[(last, row.y)].bg)),
        text: &text,
        bold: false,
        italic: false,
        follow: 0,
        anchor: None,
    }
    .render(Rect::new(last, row.y, 1, 1), buf, scene);
}

/// Paint the patch into `body`, or a word in its place: [`LOADING`] while the
/// patch builds, and `no changes` for a commit with no diff.
fn paint_body(
    preview: &mut CommitPreview,
    theme: &Theme,
    dials: PreviewDials,
    body: Rect,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let word = match &preview.document {
        Some(Some(doc)) => {
            let height = usize::from(body.height);
            if mem::take(&mut preview.seek)
                && let Some(origin) = preview.origin_row
            {
                preview.scroll = commit_preview::origin_scroll(&preview.rows, origin, height);
            }
            let last_page = preview.rows.len().saturating_sub(height);
            preview.scroll = preview.scroll.min(last_page);

            let origin = preview
                .origin_row
                .and_then(|row| row.checked_sub(preview.scroll))
                .filter(|&row| row < height)
                .map(|row| Rect::new(body.x, body.y + row as u16, body.width, 1));
            if let Some(row) = origin {
                paint_origin_ring(row, theme, scene);
            }
            commit_patch::render_commit_patch(
                doc,
                &preview.rows[preview.scroll..],
                theme,
                body,
                dials,
                buf,
                scene,
            );
            if let Some(row) = origin {
                paint_origin_label(&preview.origin.label, row, theme, buf, scene);
            }
            return;
        },
        Some(None) => "no changes",
        None => LOADING,
    };

    let width = word.chars().count() as u16;
    text::write_str_clipped(
        buf,
        body.x + body.width.saturating_sub(width) / 2,
        body.y + body.height.saturating_sub(1) / 2,
        word,
        theme.get(scope::UI_TEXT_MUTED),
        body.right(),
    );
}

#[cfg(test)]
mod tests {
    use super::commit_preview_layout;
    use ratatui::layout::Rect;

    /// The box takes the window less one column on each side, from the first
    /// row under the tab bar to the window's last row. The patch takes the
    /// rows between the header's two rows and the key line, which takes the
    /// inner rect's last row and the border row under it. A window that leaves
    /// the patch no row has no layout.
    #[test]
    fn the_box_takes_the_window_less_a_column_each_side_under_the_tab_bar() {
        let layout = |width, height, tab_rows| {
            commit_preview_layout(Rect::new(0, 0, width, height), tab_rows)
                .map(|layout| (layout.modal, layout.body, layout.footer))
        };
        assert_eq!(
            [
                layout(160, 50, 2),
                layout(80, 24, 0),
                layout(80, 7, 1),
                layout(80, 6, 1),
            ],
            [
                Some((
                    Rect::new(1, 2, 158, 48),
                    Rect::new(2, 5, 156, 43),
                    Rect::new(2, 48, 156, 2),
                )),
                Some((
                    Rect::new(1, 0, 78, 24),
                    Rect::new(2, 3, 76, 19),
                    Rect::new(2, 22, 76, 2),
                )),
                Some((
                    Rect::new(1, 1, 78, 6),
                    Rect::new(2, 4, 76, 1),
                    Rect::new(2, 5, 76, 2),
                )),
                None,
            ],
        );
    }
}
