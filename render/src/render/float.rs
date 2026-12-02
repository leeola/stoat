//! A floating pane, drawn over the split layout on a modal's plate.
//!
//! A float is a real pane with its own view, status row, and number that sits
//! over the panes rather than among them. The boards draw it on a Float Plate,
//! with a modal's plate, radius, and shadow but no dimming, so the panes behind
//! stay live. One Island holds the pane's view, under a header band and over a
//! status band.
//!
//! The box lays out in the cells of [`float_rects`], which the plate look and
//! the bordered box share. The boards size a plate in px that its cells round
//! up, so [`FloatFit`] sets how far inside those cells the plate and the Island
//! stand to keep the boards' px.

use crate::render::{self, chrome, pane, FrameCtx, PaneCtx};
use ratatui::{buffer::Buffer, layout::Rect};
use stoat_state::{
    pane::{float_rects, FloatSize, Pane},
    theme::{scope, PanelRole},
    undercurl::{self, UndercurlBatch},
};
use stoat_widgets::ApcScene;
use stoatty_protocol::command::{Edge, PanelShadow};

/// Where a float's plate and Island stand against its cells, in logical px at
/// the boards' 9 by 18 cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FloatFit {
    /// The px the plate stands inside the box's top and bottom cell rows.
    pub band: u8,
    /// The px the plate stands inside the box's side columns.
    pub side: u8,
}

impl FloatFit {
    /// The plate's sides around the box's `inner` rect, in [`Edge`] order: top,
    /// right, bottom, then left.
    pub fn plate_edges(self) -> [Edge; 4] {
        let (band, side) = (Edge::Margin(self.band), Edge::Margin(self.side));
        [band, side, band, side]
    }

    /// The Island's sides around the box's `body` rect, in [`Edge`] order.
    ///
    /// The Island stands 8 px inside the plate's sides, 28 px under its top,
    /// where the header's band ends, and 24 px over its bottom, where the
    /// status row's band starts.
    pub fn island_edges(self) -> [Edge; 4] {
        let side = match self.side <= 1 {
            true => Edge::Outset(1 - self.side),
            false => Edge::Inset(self.side - 1),
        };
        [
            Edge::Margin(10 + self.band),
            side,
            Edge::Outset(12 - self.band),
            side,
        ]
    }
}

/// The plate and Island fit of a float of `size`.
///
/// `Medium`, 80 by 36 cells, takes band 4 and side 0 for the boards' 720 by
/// 640 px plate, and `Largest`, 116 by 44 cells, takes band 6 and side 2 for
/// their 1040 by 780 px plate.
pub fn float_fit(size: FloatSize) -> FloatFit {
    match size {
        FloatSize::Medium => FloatFit { band: 4, side: 0 },
        FloatSize::Largest => FloatFit { band: 6, side: 2 },
    }
}

/// `frame` for the content of a float of `fit`.
///
/// Its Island takes the float's sides under the plate look, and it draws no
/// minimap strip, since the boards draw none in a float.
pub(crate) fn content_frame(frame: FrameCtx<'_>, fit: FloatFit, plate: bool) -> FrameCtx<'_> {
    FrameCtx {
        islands: plate,
        float_island: Some(fit.island_edges()),
        minimap_enabled: false,
        ..frame
    }
}

/// Paint the floating `pane` of `size` over the box `outer`, with its plate,
/// its Island, and its view.
///
/// Under the plate look, a cover over the whole box leaves its cells to the
/// live grid above every pane pool. The plate casts the Overlay shadow, or
/// none while `under_modal`, since the terminal keeps a drop-shadowed box
/// clear of a modal's scrim and a float behind a modal dims with the panes.
/// Without the plate look, the box is a frame in the focused or the inactive
/// border color, as a dock's is.
///
/// The view paints into the body through [`pane::render_pane`] unless
/// `skip_content`, for a pane that a screen covers. The float's own undercurls
/// stamp their cells, so a later float's cells drop them. No dim and no scrim
/// are added, and the pane keeps the fade any pane takes.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_float(
    pane: &Pane,
    outer: Rect,
    size: FloatSize,
    is_focused: bool,
    skip_content: bool,
    under_modal: bool,
    ctx: PaneCtx<'_>,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
    undercurls: &mut UndercurlBatch,
) {
    let theme = frame.theme;
    let rects = float_rects(outer);
    let fit = float_fit(size);
    let plate = chrome::plate_colors(theme, scene);
    match plate {
        Some(colors) => {
            chrome::cover_cells(rects.outer, false, PanelShadow::None_, scene);
            let shadow = match under_modal {
                true => PanelShadow::None_,
                false => theme.panel(PanelRole::Overlay).shadow,
            };
            chrome::plate(
                buf,
                rects.inner,
                fit.plate_edges(),
                shadow,
                colors,
                theme,
                scene,
            );
        },
        None => {
            render::clear_themed(rects.outer, buf, theme);
            let border = theme.get(match is_focused {
                true => scope::UI_BORDER_FOCUSED,
                false => scope::UI_BORDER_INACTIVE,
            });
            chrome::modal_frame(buf, rects.outer, None, border, theme, scene);
        },
    }
    if skip_content || rects.body.is_empty() {
        return;
    }

    let mark = undercurls.spans().len();
    let content = content_frame(frame, fit, plate.is_some());
    pane::render_pane(pane, is_focused, ctx, content, buf, scene, undercurls);
    undercurl::snapshot_cells(buf, &mut undercurls.spans_mut()[mark..]);
}

#[cfg(test)]
mod tests {
    use super::float_fit;
    use crate::render::chrome::edge_reach;
    use ratatui::layout::Rect;
    use stoat_state::pane::{float_rects, FloatSize};
    use stoatty_protocol::command::Edge;

    /// The logical px that a float of `size` gives its plate and its Island at
    /// the boards' 9 by 18 cell.
    ///
    /// The tuple holds the plate's width and height, the Island's width and
    /// height, then the header band between their tops and the status band
    /// between their bottoms.
    fn plate_px(size: FloatSize) -> (i32, i32, i32, i32, i32, i32) {
        let (cols, rows) = size.cells();
        let rects = float_rects(Rect::new(0, 0, cols, rows));
        let fit = float_fit(size);
        let across = |cells: u16, [left, right]: [Edge; 2]| {
            i32::from(cells) * 9 + edge_reach(left, 9, true) + edge_reach(right, 9, false)
        };
        let [plate_top, plate_right, plate_bottom, plate_left] = fit.plate_edges();
        let [island_top, island_right, island_bottom, island_left] = fit.island_edges();

        let plate_y = i32::from(rects.inner.y) * 18 - edge_reach(plate_top, 18, true);
        let plate_end = i32::from(rects.inner.bottom()) * 18 + edge_reach(plate_bottom, 18, false);
        let island_y = i32::from(rects.body.y) * 18 - edge_reach(island_top, 18, true);
        let island_end = i32::from(rects.body.bottom()) * 18 + edge_reach(island_bottom, 18, false);
        (
            across(rects.inner.width, [plate_left, plate_right]),
            plate_end - plate_y,
            across(rects.body.width, [island_left, island_right]),
            island_end - island_y,
            island_y - plate_y,
            plate_end - island_end,
        )
    }

    #[test]
    fn the_medium_plate_is_720_by_640_px_and_its_island_588_px_high() {
        assert_eq!(plate_px(FloatSize::Medium), (720, 640, 704, 588, 28, 24));
    }

    #[test]
    fn the_largest_plate_is_1040_by_780_px_and_its_island_728_px_high() {
        assert_eq!(plate_px(FloatSize::Largest), (1040, 780, 1024, 728, 28, 24));
    }
}
