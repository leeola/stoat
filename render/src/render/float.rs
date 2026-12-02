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

use crate::render::{
    self,
    chrome::{self, PlateColors},
    paint::style_rgb,
    pane, picker,
    text::{clip_to_width, write_str, write_str_clipped},
    FrameCtx, PaneCtx, TypeScale,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    widgets::StatefulWidget,
};
use stoat_state::{
    pane::{float_rects, FloatSize, Pane},
    theme::{scope, PanelRole, Theme, TypeRole},
    undercurl::{self, UndercurlBatch},
};
use stoat_widgets::{bar::Bar, text_run, ApcScene};
use stoatty_protocol::command::{Edge, PanelShadow};

/// The pane keys a float's header lists at its right, each a key chord and
/// the word for what it does.
///
/// U+2423 is the open box the boards draw for the space key.
const FLOAT_KEYS: [(&str, &str); 2] = [("\u{2423}a t", "dock"), ("\u{2423}a e", "panes")];

/// Cells between two keys of a float's header in the cell look, and between
/// the title and the first key.
const CELL_KEY_GAP: u16 = 2;

/// Where a float's plate and Island stand against its cells, in logical px at
/// the boards' 9 by 18 cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FloatFit {
    /// The px the plate stands inside the box's top and bottom cell rows.
    pub band: u8,
    /// The px the plate stands inside the box's side columns.
    pub side: u8,
}

/// What a float's header row shows, its pane number on a chip and the name of
/// what it shows.
pub struct FloatHeader<'a> {
    /// The digit the Pane Picker's badge gives the float, or `None` past the
    /// tenth pane.
    pub number: Option<char>,
    /// The name of the float's view, as its tab would read.
    pub title: &'a str,
}

impl FloatFit {
    /// The logical px the header row's runs draw right and down of its cells.
    ///
    /// The header's band runs from the plate's top, `18 - band` px over the
    /// row, to the Island's top, `8 - band` px over the body, so its middle
    /// stands `band - 13` px from the row's middle. The text starts 10 px
    /// inside the plate, which is `1 + side` px right of the row's first cell.
    pub(crate) fn header_nudge(self) -> [i16; 2] {
        [1 + i16::from(self.side), i16::from(self.band) - 13]
    }

    /// The logical px the status row's runs draw down of its cells.
    ///
    /// The row's band runs from the Island's bottom, `12 - band` px under the
    /// body, to the plate's bottom, `18 - band` px under the row, so the band
    /// is the boards' 24 px and its middle stands `15 - band` px under the
    /// row's middle.
    pub(crate) fn status_nudge(self) -> [i16; 2] {
        [0, 15 - i16::from(self.band)]
    }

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
/// 640 px plate, and `Largest` takes band 0 and side 0, so its plate fills its
/// box, which the boards size from the window, 128 columns their 1152 px in a
/// 160 column window and 48 rows their 864 px in a 60 row window.
pub fn float_fit(size: FloatSize) -> FloatFit {
    match size {
        FloatSize::Medium => FloatFit { band: 4, side: 0 },
        FloatSize::Largest => FloatFit { band: 0, side: 0 },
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
/// The first row holds the float's `header`. The view paints into the body
/// through [`pane::render_pane`] unless `skip_content`, for a pane that a
/// screen covers. The float's own undercurls stamp their cells, so a later
/// float's cells drop them. No dim and no scrim are added, and the pane keeps
/// the fade any pane takes.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_float(
    pane: &Pane,
    outer: Rect,
    size: FloatSize,
    header: &FloatHeader<'_>,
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
    float_header(rects.header, header, fit, plate, theme, buf, scene);
    if skip_content || rects.body.is_empty() {
        return;
    }

    let mark = undercurls.spans().len();
    let content = content_frame(frame, fit, plate.is_some());
    pane::render_pane(pane, is_focused, ctx, content, buf, scene, undercurls);
    undercurl::snapshot_cells(buf, &mut undercurls.spans_mut()[mark..]);
}

/// Paint the Float Header in `row`, the float's number on a chip at the left,
/// its title after the chip, and the pane keys at the right.
///
/// Either look drops the keys, the last first, while the title would keep
/// fewer than [`picker::MIN_QUERY_COLUMNS`] cells, and the title clips short of
/// the first key that stays.
fn float_header(
    row: Rect,
    header: &FloatHeader<'_>,
    fit: FloatFit,
    plate: Option<PlateColors>,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    if row.is_empty() {
        return;
    }
    match plate {
        Some(colors) => plate_header_row(row, header, fit, colors.ground, theme, buf, scene),
        None => cell_header_row(row, header, theme, buf, scene),
    }
}

/// The plate look's Float Header, runs off `row`'s cells on the plate's
/// `ground`.
///
/// The runs draw by [`FloatFit::header_nudge`], centered in the band between
/// the plate's top and the Island's, from the boards' 2 px padding. The chip
/// is a bar in `ui.chip`'s background, 4 px round, with the number in its
/// foreground. The title is bold in `ui.text`, and each key reads in
/// `ui.key_label` with its word in `ui.text.muted`, the keys ending 10 px
/// inside the plate. A part whose color has no RGB value draws nothing, as
/// the plate's other rows do.
fn plate_header_row(
    row: Rect,
    header: &FloatHeader<'_>,
    fit: FloatFit,
    ground: [u8; 3],
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    picker::blank_plate_row(buf, row, ground);
    let (ui, caption) = (
        theme.type_scale(TypeRole::Ui),
        theme.type_scale(TypeRole::Caption),
    );
    let advance = |text: &str, scale| text_run::advance_sixteenths(text.chars().count(), scale);
    let chip = theme.get(scope::UI_CHIP);
    let chip_fill = style_rgb(chip.bg);
    let number = header.number.map(String::from);
    let chip_width = number
        .as_deref()
        .map(|digit| advance(digit, caption) + 2 * picker::CHIP_PAD);
    let title_x = chip_width.map_or(0, |width| width + picker::PLATE_HEADER_GAP);

    let end = (row.width * 16).saturating_sub(4 * (1 + u16::from(fit.side)));
    let widths = FLOAT_KEYS
        .map(|(key, word)| advance(key, caption) + advance(" ", caption) + advance(word, caption));
    let starts = place_keys(
        &widths,
        end,
        picker::PLATE_HINT_GAP,
        title_x + picker::MIN_QUERY_COLUMNS * 16,
    );
    let title_end = starts
        .first()
        .map_or(end, |&first| first.saturating_sub(picker::PLATE_HEADER_GAP));
    let room = usize::from(title_end.saturating_sub(title_x)) * 16 / usize::from(ui.max(1));
    let title = clip_to_width(header.title, room);

    scene.nudge(fit.header_nudge());
    if let (Some(width), Some(fill)) = (chip_width, chip_fill) {
        Bar {
            x: 0,
            y: 0,
            width,
            height: 16,
            color: fill,
            radius: 4,
            corners: 0,
        }
        .render(row, buf, scene);
    }
    let origin = Rect::new(row.x, row.y, 1, 1);
    let mut run = |col: u16, text: &str, scale: u16, color: Option<[u8; 3]>, bg, bold| {
        if let (Some(color), false) = (color, text.is_empty()) {
            picker::plate_run(col, text, scale, color, bg, bold).render(origin, buf, scene);
        }
    };
    if let Some(digit) = number.as_deref() {
        let bg = chip_fill.unwrap_or(ground);
        run(
            picker::CHIP_PAD,
            digit,
            caption,
            style_rgb(chip.fg),
            bg,
            false,
        );
    }
    let text = style_rgb(theme.get(scope::UI_TEXT).fg);
    run(title_x, title, ui, text, ground, true);
    let key_label = style_rgb(theme.get(scope::UI_KEY_LABEL).fg);
    let muted = style_rgb(theme.get(scope::UI_TEXT_MUTED).fg);
    for (&(key, word), &start) in FLOAT_KEYS.iter().zip(&starts) {
        run(start, key, caption, key_label, ground, false);
        let word_x = start + advance(key, caption) + advance(" ", caption);
        run(word_x, word, caption, muted, ground, false);
    }
    scene.nudge([0, 0]);
}

/// The cell look's Float Header, in `row` inside the box's border.
///
/// The number reads as ` n ` on a chip in `ui.chip`, the title follows one
/// cell on in bold `ui.text`, and the keys end flush with the row's right,
/// [`CELL_KEY_GAP`] cells apart, each in `ui.key_label` with its word in
/// `ui.text.muted`.
fn cell_header_row(
    row: Rect,
    header: &FloatHeader<'_>,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let mut x = row.x;
    if let Some(number) = header.number {
        let chip = format!(" {number} ");
        let cells = Rect::new(x, row.y, char_count(&chip).min(row.width), 1);
        let style = chrome::chip_cells(cells, theme.get(scope::UI_CHIP), scene);
        write_str_clipped(buf, x, row.y, &chip, style, row.right());
        x += cells.width + 1;
    }

    let widths = FLOAT_KEYS.map(|(key, word)| char_count(key) + 1 + char_count(word));
    let starts = place_keys(
        &widths,
        row.right(),
        CELL_KEY_GAP,
        x + picker::MIN_QUERY_COLUMNS,
    );
    let title_end = starts
        .first()
        .map_or(row.right(), |&first| first.saturating_sub(CELL_KEY_GAP));
    let title = theme.get(scope::UI_TEXT).add_modifier(Modifier::BOLD);
    write_str_clipped(buf, x, row.y, header.title, title, title_end);

    let (key_label, muted): (Style, Style) = (
        theme.get(scope::UI_KEY_LABEL),
        theme.get(scope::UI_TEXT_MUTED),
    );
    for (&(key, word), &start) in FLOAT_KEYS.iter().zip(&starts) {
        write_str(buf, start, row.y, key, key_label);
        write_str(buf, start + char_count(key) + 1, row.y, word, muted);
    }
}

/// The start of each of the first keys of `widths` that the header keeps,
/// laid out right to left so the last kept ends at `end`, `gap` apart.
///
/// The keys drop, the last first, while the first kept would start before
/// `title_end`, the least end the title keeps, plus `gap`.
fn place_keys(widths: &[u16], end: u16, gap: u16, title_end: u16) -> Vec<u16> {
    (0..=widths.len())
        .rev()
        .find_map(|kept| {
            let mut starts = Vec::with_capacity(kept);
            let mut right = end;
            for &width in widths[..kept].iter().rev() {
                let start = right.checked_sub(width)?;
                starts.push(start);
                right = start.saturating_sub(gap);
            }
            starts.reverse();
            starts
                .first()
                .is_none_or(|&first| first >= title_end.saturating_add(gap))
                .then_some(starts)
        })
        .unwrap_or_default()
}

fn char_count(text: &str) -> u16 {
    u16::try_from(text.chars().count()).unwrap_or(u16::MAX)
}

#[cfg(test)]
mod tests {
    use super::float_fit;
    use crate::render::chrome::edge_reach;
    use ratatui::layout::Rect;
    use stoat_state::pane::{float_rects, FloatSize};
    use stoatty_protocol::command::Edge;

    /// The logical px that a float of `size` gives its plate and its Island at
    /// the boards' 9 by 18 cell, in a window of `window` columns and rows.
    ///
    /// The tuple holds the plate's width and height, the Island's width and
    /// height, then the header band between their tops and the status band
    /// between their bottoms.
    fn plate_px(size: FloatSize, window: (u16, u16)) -> (i32, i32, i32, i32, i32, i32) {
        let (cols, rows) = size.cells(window);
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
        assert_eq!(
            plate_px(FloatSize::Medium, (160, 50)),
            (720, 640, 704, 588, 28, 24)
        );
    }

    #[test]
    fn the_largest_plate_fills_its_box_at_1152_by_864_px_in_a_160_by_60_window() {
        assert_eq!(
            plate_px(FloatSize::Largest, (160, 60)),
            (1152, 864, 1136, 812, 28, 24)
        );
    }
}
