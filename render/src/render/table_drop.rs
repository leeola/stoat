//! The drop confirm's box, which asks before the catalog panel's `d` drops a
//! table or a view.
//!
//! The box shows the relation's kind and its name, counts a table's rows beside
//! the database file's name, and ends in its keys.

use crate::render::{self, checkout_confirm, chrome};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Modifier,
    widgets::{Block, Borders},
};
use stoat_state::{
    table::catalog::TableDrop,
    theme::{Theme, scope},
};
use stoat_widgets::ApcScene;

/// The cells the box takes inside its border on each side of its text.
const PAD: u16 = 1;

/// Paint the confirm in a box centered over `area`.
///
/// The box takes the checkout confirm's size, 56 cells wide as the board's
/// 500 px are and 6 rows high. The heading and the body take its first two
/// rows, and the keys stand on its last row. The keys draw at the caption
/// scale under a live scene and as cells otherwise. An area too small for the
/// box paints nothing.
///
/// Under the plate look of [`chrome::plate_colors`], the box is a plate whose
/// edges stand at [`chrome::CONFIRM_EDGES`] around its text, and the keys draw
/// on the plate's ground. Otherwise it is a frame over `ui.modal.picker`.
pub(crate) fn render_table_drop(
    confirm: &TableDrop,
    theme: &Theme,
    area: Rect,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let Some(modal) = chrome::modal_box(area, (0, 5), (56, 6), (40, 6), 0) else {
        return;
    };

    let style = theme.get(scope::UI_MODAL_PICKER);
    let inner = Block::default().borders(Borders::ALL).inner(modal);
    let (x, end) = (inner.x + PAD, inner.right().saturating_sub(PAD));
    let plate = chrome::plate_colors(theme, scene);
    match plate {
        Some(plate) => {
            let text = Rect::new(x, inner.y, end.saturating_sub(x), inner.height);
            chrome::modal_plate(buf, text, chrome::CONFIRM_EDGES, plate, theme, scene);
        },
        None => {
            render::clear_modal(modal, buf, theme, style);
            chrome::modal_frame_above_pools(buf, modal, None, style, theme, scene);
        },
    }

    let heading = theme.get(scope::UI_TEXT).add_modifier(Modifier::BOLD);
    checkout_confirm::paint_cells(buf, x, inner.y, end, &[(confirm.heading(), heading)]);
    let body = theme.get(scope::UI_TEXT_DIM);
    checkout_confirm::paint_cells(buf, x, inner.y + 1, end, &[(confirm.body(), body)]);

    let keys = inner.bottom().saturating_sub(1);
    let hints = checkout_confirm::hint_parts(&confirm.hints, theme);
    let runs_bg = match plate {
        Some(plate) => Some(plate.ground),
        None => render::modal_fill(theme, style).filter(|_| scene.live()),
    };
    match runs_bg {
        Some(bg) => checkout_confirm::paint_runs(&hints, x, keys, bg, theme, buf, scene),
        None => checkout_confirm::paint_cells(buf, x, keys, end, &hints),
    }
}
