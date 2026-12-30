use crate::{
    ApcScene,
    bar::{Bar, BarBatch},
    cells,
    icon::{self, Icon},
    text_run::{self, TextRun, TextRunBatch},
};
use ratatui::{buffer::Buffer, layout::Rect, style::Style, widgets::StatefulWidget};
use std::{fmt, ops::Range};
use stoatty_protocol::command::IconKind;

/// Sixteenths between the line number's right edge and the icon cell, and the
/// least gap between the icon cell and the separator hairline.
///
/// A quarter cell, so every gutter gap stays a clean division of the cell
/// regardless of digit count.
const NUMBER_GAP: u16 = 4;

/// Sixteenths between the separator hairline and the editor body text.
///
/// Matches [`NUMBER_GAP`] so the hairline reads centered in balanced gaps.
const TEXT_GAP: u16 = 4;

/// The mark a hint draws in the icon cell, since a hint has no icon of its own.
const HINT_DOT: &str = "\u{b7}";

/// Sixteenths from a fold-lane gutter's left edge to the centre of its mark
/// lane, 4 px of a 9 px cell, the middle of the lane's 8 px.
const LANE_MARK_CENTRE: u16 = 7;

/// Where a number gutter's fold lane sets its parts.
///
/// The number ends 38 px in, the arrow centres at 48 px, the hairline stands
/// at 54 px, and the text starts at 63 px, seven cells in. The box holds four
/// digits.
const NUMBER_LANE: LanePlaces = LanePlaces {
    number_right: 68,
    arrow_centre: 85,
    separator: 96,
    text: 112,
    chars: 4,
};

/// Where a [`Gutter::labels`] gutter's fold lane sets its parts, around the
/// board's 44 px box, which holds six characters.
///
/// The label ends 48 px in, the arrow centres at 58 px, and the hairline
/// stands at 64 px. The text would start at 73 px, which no cell edge meets,
/// so it starts at the next edge, 81 px, nine cells in.
const LABEL_LANE: LanePlaces = LanePlaces {
    number_right: 85,
    arrow_centre: 103,
    separator: 114,
    text: 130,
    chars: 6,
};

/// Bytes a [`GutterLabel`] holds.
///
/// Fourteen hold the widest label a number column shows whole, ten line digits,
/// the colon, and three column digits. A longer label shows only its tail, so
/// its head is dropped on the way in.
const LABEL_CAPACITY: usize = 14;

/// An editor gutter composed of git lanes, sub-cell line numbers, diagnostic
/// icons, and a separator.
///
/// The widget is the showcase composite. It packs smaller-than-grid line
/// numbers (fractional [`TextRun`]s), thin git [`Bar`]s, diagnostic [`Icon`]s,
/// and a hairline separator into a few columns off the cell grid. For any other
/// terminal, it writes a degraded cell gutter (a right-aligned line number and
/// a one-column severity mark) into the buffer.
///
/// Left to right, the gutter holds its lead, the hunk and state lanes, the
/// right-aligned number, the icon cell, and the hairline. The icon cell is a
/// whole grid cell, because an icon anchors to a cell.
///
/// The geometry knobs are in **sixteenths of a cell** (16 = one cell), so the
/// gutter tracks live font zoom. The widget positions every element at an
/// absolute sixteenth offset to the render area.
///
/// Both halves clip to the area. Lines below its last row draw nothing, and a
/// line straddling the bottom keeps only the rows that fit, so a caller sizes
/// the area from its pane and passes however many lines it holds.
///
/// An area narrower than [`Self::cell_width`] leaves out each component that
/// passes its right edge. A number or a label is left out whole, since its
/// first digits alone read as another line's number.
pub struct Gutter<'a> {
    /// The lines to draw, top to bottom.
    pub lines: &'a [GutterLine],
    /// How many git lanes sit left of the number, zero to two: the hunk lane,
    /// then the state lane.
    pub left_bars: u16,
    /// Each left lane's width, in sixteenths.
    pub left_bar_width: u16,
    /// Padding between adjacent lanes, in sixteenths.
    pub pad: u16,
    /// Sixteenths before the first lane, which leave room for a frame the
    /// caller draws along the gutter's left edge.
    ///
    /// Without a [`Self::fold_lane`], the lead counts toward the run before
    /// the icon cell. A lead that pushes that run past a cell boundary moves
    /// the number, the icon cell, and the hairline a cell right.
    pub lead: u16,
    /// Line-number glyph size, in 256ths of a cell. A hint's dot draws at it
    /// too.
    pub number_scale: u16,
    /// Digit count of the widest line number, sizing the number column.
    pub width_digits: u16,
    pub number_fg: [u8; 3],
    /// The color a label's colon and column draw in, after its line in
    /// [`Self::number_fg`].
    pub column_fg: [u8; 3],
    pub separator: [u8; 3],
    /// Background the sub-cell runs composite over; must match the editor body.
    pub bg: [u8; 3],
    /// Whether the surface declares a line layout that binds the components.
    ///
    /// The protocol carries two ways to place a component under an inline
    /// expansion, and the surface picks one for every component on it. With a
    /// layout declared through [`crate::ApcScene::set_line_layout`], the widget
    /// emits each line at its logical row and the terminal folds in the
    /// expansions above it. Without one, the widget folds the heights itself
    /// and emits physical rows.
    ///
    /// [`Self::lines`] carries the heights either way. A bar's height is never
    /// resolved through the layout, so a state bar spanning an expanded line
    /// needs the emitter to measure it. The terminal folds no icon, so an icon
    /// takes its physical row in both models.
    pub bound_to_line_layout: bool,
    /// Whether the gutter holds a fold-arrow lane between the number and the
    /// hairline, for an editor whose text folds by its structure.
    ///
    /// A lane gutter sets its parts at fixed places, so its text column stays
    /// put as a file grows. The number box holds four digits, and each digit
    /// past four moves the number, the arrow, and the hairline right by one
    /// digit advance and widens the gutter to the next whole cell. A
    /// [`Self::labels`] gutter's box holds six characters in the same way.
    ///
    /// The places count from the gutter's left edge, so [`Self::lead`] moves
    /// only the git lanes. A diagnostic takes the gutter's first cell, since
    /// the icon cell of a gutter without the lane stands where the lane's
    /// number goes. There an error or a warning draws the glyph of
    /// [`lane_mark`] as a run centred 4 px in, where the board's mark lane
    /// sets it, rather than an icon.
    pub fold_lane: bool,
    /// Whether the lines carry `line:column` labels, which a
    /// [`Self::fold_lane`] gutter sets in a wider box.
    ///
    /// The label ends 48 px in, the arrow and the hairline stand 10 px right
    /// of a number gutter's, and the text starts nine cells in. A gutter
    /// without the lane sets a label where its number would go.
    pub labels: bool,
    /// The color a fold lane's arrows draw in.
    pub fold_fg: [u8; 3],
    /// The color a [`GutterLine::selected`] line's number draws in.
    pub selected_number_fg: [u8; 3],
}

/// A line's git marks, one bar color per lane, and whether the change is a
/// deletion seam.
///
/// Each slot has a fixed lane left of the number. Slot 0 is the hunk kind and
/// slot 1 the state. A gutter draws a slot only where it reserves the slot's
/// lane, per [`Gutter::left_bars`].
///
/// With [`Self::seam`] set, the hunk slot draws as a short top-aligned bar,
/// since a deletion occupies no line of its own and marks the row that now
/// sits below the removed content. A normal change fills the line's
/// [`GutterLine::text_rows`]. The state slot always spans the line height.
#[derive(Clone, Copy)]
pub struct GitMark {
    /// The bar color per slot, `None` for a slot that paints nothing on this
    /// row.
    pub slots: [Option<[u8; 3]>; 2],
    pub seam: bool,
}

/// One gutter line: its number, the rows it occupies, and its status marks.
#[derive(Clone, Copy)]
pub struct GutterLine {
    pub number: u32,
    /// The text drawn in place of [`Self::number`], or `None` to draw the
    /// number.
    ///
    /// A label longer than [`Gutter::width_digits`] draws its last characters.
    pub label: Option<GutterLabel>,
    /// Rows the line occupies, its text rows and then any inline-expansion
    /// rows beneath them.
    pub height: u16,
    /// The leading rows of [`Self::height`] that show the line's own text,
    /// which are its first row and its soft-wrap rows.
    ///
    /// A [`GitMark`]'s hunk bar spans them, since a change marks the whole
    /// line. The rows below them belong to blocks under the line, so the bar
    /// leaves them unmarked.
    pub text_rows: u16,
    /// Git-diff mark, or `None` for an unchanged line.
    pub git: Option<GitMark>,
    /// The diagnostic drawn in the icon cell of the line's first row, or
    /// `None` for a line without one.
    pub diagnostic: Option<Diagnostic>,
    /// The glyph the line sets in its mark cell and its color, such as the
    /// arrow of a line that a sort moved, or `None` for a line without one.
    ///
    /// A fold lane centres the sign 4 px in, as it sets a diagnostic's mark,
    /// and a gutter without the lane centres it in its icon cell. A
    /// [`Self::diagnostic`] takes the cell in its place.
    pub sign: Option<(char, [u8; 3])>,
    /// The background the line's runs composite over in place of
    /// [`Gutter::bg`], or `None` for the gutter's own.
    ///
    /// A run's box must match the row beneath it, so a row the editor fills,
    /// such as the cursor line, hands its fill here.
    pub bg: Option<[u8; 3]>,
    /// Whether the line stands apart from the text, such as the row an editor
    /// draws for a run of lines its shown ranges hide.
    ///
    /// A detached line draws no number, no mark, and no separator, so nothing
    /// plain draws over the surface its row paints under the gutter.
    pub detached: bool,
    /// The arrow a [`Gutter::fold_lane`] draws on the line's first row.
    ///
    /// `Some(true)` points down on the first line of an open fold range,
    /// `Some(false)` points right on a folded one, and `None` draws nothing on
    /// a line no range starts on.
    pub fold: Option<bool>,
    /// Whether the line holds the cursor, whose number draws in
    /// [`Gutter::selected_number_fg`].
    pub selected: bool,
}

/// The line a run of display rows shows in a gutter, and how many rows it
/// takes.
///
/// `number` is the 1-based line, or `None` for a row that shows no line, such
/// as the row an editor draws for a run of lines its shown ranges hide. The
/// paint marks that row [`GutterLine::detached`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GutterRow {
    pub number: Option<u32>,
    pub height: u16,
    /// The leading rows of [`Self::height`] that show the line's own text. See
    /// [`GutterLine::text_rows`].
    pub text_rows: u16,
    /// The text the row draws in place of its number. See
    /// [`GutterLine::label`].
    pub label: Option<GutterLabel>,
}

/// A short text a gutter draws in place of a line number, such as the
/// `line:column` of the first character a row shows.
///
/// Held inline so a [`GutterLine`] stays `Copy` and a gutter allocates nothing
/// per row. It keeps the last fourteen bytes of a longer text, since a column
/// too narrow for a label shows its tail.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct GutterLabel {
    bytes: [u8; LABEL_CAPACITY],
    len: u8,
}

impl GutterLabel {
    /// The label for `text`, cut to its last fourteen bytes where it is longer.
    ///
    /// A cut that would split a character keeps from the next one.
    pub fn new(text: &str) -> Self {
        let mut start = text.len().saturating_sub(LABEL_CAPACITY);
        while !text.is_char_boundary(start) {
            start += 1;
        }

        let kept = &text.as_bytes()[start..];
        let mut bytes = [0; LABEL_CAPACITY];
        bytes[..kept.len()].copy_from_slice(kept);
        Self {
            bytes,
            len: kept.len() as u8,
        }
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..usize::from(self.len)])
            .expect("a label is cut on a character boundary")
    }

    /// The label's last `chars` characters, or the whole label when it is no
    /// longer.
    ///
    /// This is what a column `chars` characters wide shows of it.
    pub fn tail(&self, chars: usize) -> &str {
        let text = self.as_str();
        if chars == 0 {
            return "";
        }
        text.char_indices()
            .rev()
            .nth(chars - 1)
            .map_or(text, |(start, _)| &text[start..])
    }
}

impl fmt::Debug for GutterLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("GutterLabel").field(&self.as_str()).finish()
    }
}

/// A line's diagnostic: the mark color and the icon kind.
///
/// `kind` is `None` for a hint, which has no icon and draws a small dot.
#[derive(Clone, Copy)]
pub struct Diagnostic {
    pub color: [u8; 3],
    pub kind: Option<IconKind>,
}

/// Where a fold-lane gutter sets its parts, in sixteenths from its left edge,
/// before a long number or label widens its box.
///
/// Each place is the board's px at a 9 px cell, rounded to the nearest
/// sixteenth.
struct LanePlaces {
    /// Where the number or the label ends.
    number_right: u16,
    arrow_centre: u16,
    separator: u16,
    /// Where the text starts, before [`Gutter::cell_width`] rounds it up to a
    /// whole cell.
    text: u16,
    /// The characters the box holds before it widens.
    chars: u16,
}

impl StatefulWidget for Gutter<'_> {
    type State = ApcScene;

    fn render(self, area: Rect, buf: &mut Buffer, scene: &mut ApcScene) {
        self.draw_fallback(area, buf);
        self.draw_components(area, buf, scene);
    }
}

impl Gutter<'_> {
    /// The whole-cell columns the gutter reserves, from its sixteenth layout.
    ///
    /// The cells before the icon cell fit the left lanes, the number column,
    /// and a quarter-cell gap. The cells after it fit a quarter-cell gap on
    /// each side of the hairline. Each part rounds up on its own, so the slack
    /// lands left of the right-aligned numbers and right of the icon cell
    /// rather than around the hairline.
    ///
    /// A [`Self::fold_lane`] gutter takes seven cells, or nine with
    /// [`Self::labels`], and more for a number or a label longer than its box
    /// holds.
    pub fn cell_width(&self) -> u16 {
        if self.fold_lane {
            return (self.places().text + self.lane_shift()).div_ceil(16);
        }
        let tail = NUMBER_GAP + 1 + TEXT_GAP;
        self.icon_x() / 16 + 1 + tail.div_ceil(16)
    }

    /// The icon cell's left edge, in sixteenths from the gutter's left edge.
    ///
    /// Always a whole cell, because an icon anchors to a grid cell. A
    /// [`Self::fold_lane`] gutter's icon cell is its first.
    pub fn icon_x(&self) -> u16 {
        if self.fold_lane {
            return 0;
        }
        let lead = self.left_bars_span()
            + self.number_advance(usize::from(self.width_digits))
            + NUMBER_GAP;
        lead.div_ceil(16) * 16
    }

    /// Slot `slot`'s left edge, in sixteenths from the gutter's left edge.
    ///
    /// Slots 0 and 1 are the hunk and state lanes, which start
    /// [`Self::lead`] in from the gutter's left edge, and no other slot
    /// exists.
    pub fn bar_x(&self, slot: u16) -> u16 {
        debug_assert!(
            slot < 2,
            "a gutter has two lanes, and slot {slot} is neither"
        );
        self.lead + slot * (self.left_bar_width + self.pad)
    }

    /// Where a right-aligned line number ends, in sixteenths from the gutter's left edge.
    pub fn number_right_edge(&self) -> u16 {
        match self.fold_lane {
            true => self.places().number_right + self.lane_shift(),
            false => self.icon_x() - NUMBER_GAP,
        }
    }

    /// The separator hairline's left edge, in sixteenths from the gutter's left edge.
    pub fn separator_x(&self) -> u16 {
        match self.fold_lane {
            true => self.places().separator + self.lane_shift(),
            false => self.cell_width() * 16 - 1 - TEXT_GAP,
        }
    }

    /// Where a fold lane's arrow centres, in sixteenths from the gutter's left
    /// edge.
    fn arrow_centre(&self) -> u16 {
        self.places().arrow_centre + self.lane_shift()
    }

    /// Sixteenths a fold lane's parts sit right of their places, the advance of
    /// the characters past those its box holds.
    fn lane_shift(&self) -> u16 {
        let held = self.places().chars;
        self.number_advance(usize::from(self.width_digits.saturating_sub(held)))
    }

    /// The places a fold lane sets its parts at, around a label's box or a
    /// number's.
    fn places(&self) -> &'static LanePlaces {
        match self.labels {
            true => &LABEL_LANE,
            false => &NUMBER_LANE,
        }
    }

    /// Sixteenths the lead, the left lanes, and the pad between them span.
    fn left_bars_span(&self) -> u16 {
        self.lead
            + self.left_bars * self.left_bar_width
            + self.left_bars.saturating_sub(1) * self.pad
    }

    /// Sixteenths a run of `digits` numerals advances at [`Self::number_scale`].
    fn number_advance(&self, digits: usize) -> u16 {
        text_run::advance_sixteenths(digits, self.number_scale)
    }

    /// Draw only the off-grid components (sub-cell numbers, bars, icons, and
    /// the separator).
    ///
    /// An app that composites rich chrome itself calls this instead of the
    /// [`StatefulWidget`] render, which also lays down the degraded cell
    /// gutter. Inside a rich terminal, that gutter doubles under the
    /// components.
    pub fn draw_components(&self, area: Rect, _buf: &mut Buffer, scene: &mut ApcScene) {
        let number_right = self.number_right_edge();
        // The lanes sit left of the numbers, the icon cell right of them, and
        // the separator right of that. Nothing overlaps, so a batch that
        // groups by style leaves what shows as it is.
        let mut numbers = TextRunBatch::default();
        let mut bars = BarBatch::default();

        let limit = cells::span_sixteenths(area.height);
        // A label draws as two runs and the first alone reads as a number, so
        // both go by the label's end.
        let numbered = cells::within_sides(area, 0, number_right);

        let mut top = 0u16;
        let mut logical = 0u16;
        for line in self.lines {
            // Clipping is physical in both models, because the area holds the
            // rows the expansions actually consume.
            let physical = cells::span_sixteenths(top);
            if physical >= limit {
                break;
            }
            let remaining = limit - physical;
            if line.detached {
                top += line.height;
                logical = logical.saturating_add(1);
                continue;
            }

            let row = cells::signed_sixteenths(match self.bound_to_line_layout {
                true => cells::span_sixteenths(logical),
                false => physical,
            });

            let mut digits = [0u8; 10];
            let text = match &line.label {
                Some(label) => label.tail(usize::from(self.width_digits)),
                None => format_u32(&mut digits, line.number),
            };
            let bg = line.bg.unwrap_or(self.bg);

            let (head, column) = split_column(text);
            let advance = |text| text_run::text_advance(text, self.number_scale);
            let column_left = number_right.saturating_sub(advance(column));
            let head_left = column_left.saturating_sub(advance(head));
            for (left, text, color) in [
                (head_left, head, self.number_color(line)),
                (column_left, column, self.column_color(line)),
            ] {
                if text.is_empty() || !numbered {
                    continue;
                }
                numbers.push(
                    area,
                    TextRun {
                        col: cells::signed_sixteenths(left),
                        row,
                        scale: self.number_scale,
                        color,
                        bg: Some(bg),
                        text,
                        bold: false,
                        italic: false,
                        follow: 0,
                        anchor: None,
                    },
                );
            }

            if let Some(open) = line.fold.filter(|_| self.fold_lane) {
                let advance = self.number_advance(1);
                numbers.push_within(
                    area,
                    TextRun {
                        col: cells::signed_sixteenths(self.arrow_centre() - advance / 2),
                        row,
                        scale: self.number_scale,
                        color: self.fold_fg,
                        bg: Some(bg),
                        text: fold_arrow(open),
                        bold: false,
                        italic: false,
                        follow: 0,
                        anchor: None,
                    },
                );
            }
            if let Some(diag) = line.diagnostic {
                self.draw_diagnostic(diag, bg, area, (top, row), &mut numbers, scene);
            } else if let Some(sign) = line.sign {
                self.draw_sign(sign, bg, area, row, &mut numbers);
            }
            if let Some(git) = line.git {
                for (slot, color) in (0u16..).zip(git.slots) {
                    let Some(color) = color.filter(|_| slot < self.left_bars) else {
                        continue;
                    };
                    let height = match slot {
                        1 => cells::span_sixteenths(line.height),
                        _ if git.seam => 6,
                        _ => cells::span_sixteenths(line.text_rows),
                    };
                    bars.push_within(
                        area,
                        Bar {
                            x: cells::signed_sixteenths(self.bar_x(slot)),
                            y: row,
                            width: self.left_bar_width,
                            height: height.min(remaining),
                            color,
                            radius: 0,
                            corners: 0,
                        },
                    );
                }
            }

            top += line.height;
            logical = logical.saturating_add(1);
        }

        self.attached_runs(area.height, |rows| {
            bars.push_within(
                area,
                Bar {
                    x: cells::signed_sixteenths(self.separator_x()),
                    y: cells::signed_sixteenths(cells::span_sixteenths(rows.start)),
                    width: 1,
                    height: cells::span_sixteenths(rows.end - rows.start),
                    color: self.separator,
                    radius: 0,
                    corners: 0,
                },
            );
        });
        numbers.flush(scene);
        bars.flush(scene);
    }

    /// Call `each` with every run of physical rows that attached lines take,
    /// top first, clipped to the first `limit` rows.
    ///
    /// The separator draws down each run, so it breaks at every detached line.
    fn attached_runs(&self, limit: u16, mut each: impl FnMut(Range<u16>)) {
        let mut start = 0u16;
        let mut top = 0u16;
        for line in self.lines {
            if line.detached {
                if start < top.min(limit) {
                    each(start..top.min(limit));
                }
                start = top + line.height;
            }
            top += line.height;
        }
        if start < top.min(limit) {
            each(start..top.min(limit));
        }
    }

    /// Draw `diag` in the icon cell of the line whose first row sits `top`
    /// rows into `area`, and whose runs draw at sixteenth row `row`.
    ///
    /// An icon command names an absolute grid cell and takes no nudge, so the
    /// icon takes the physical row and rises by the scene's cell rise in its
    /// offset. A hint's dot is a run, so it takes `row` as the numbers do, and
    /// so does a fold lane's mark.
    ///
    /// A fold lane's mark centres on [`LANE_MARK_CENTRE`]. A glyph wider than
    /// the lane starts at the gutter's left edge instead, as a centred line
    /// too wide for its box starts at the box's edge.
    fn draw_diagnostic(
        &self,
        diag: Diagnostic,
        bg: [u8; 3],
        area: Rect,
        (top, row): (u16, i16),
        numbers: &mut TextRunBatch,
        scene: &mut ApcScene,
    ) {
        if let Some(mark) = diag.kind.and_then(lane_mark).filter(|_| self.fold_lane) {
            let advance = self.number_advance(1);
            numbers.push_within(
                area,
                TextRun {
                    col: cells::signed_sixteenths(LANE_MARK_CENTRE.saturating_sub(advance / 2)),
                    row,
                    scale: self.number_scale,
                    color: diag.color,
                    bg: Some(bg),
                    text: mark,
                    bold: false,
                    italic: false,
                    follow: 0,
                    anchor: None,
                },
            );
            return;
        }

        let icon_x = self.icon_x();
        match diag.kind {
            Some(_) if icon_x / 16 >= area.width => {},
            Some(kind) => Icon {
                kind,
                color: diag.color,
                size: 1,
                offset: [0, -scene.cell_rise()],
            }
            .draw_components(
                Rect {
                    x: area.x + icon_x / 16,
                    y: area.y + top,
                    width: 1,
                    height: 1,
                },
                scene,
            ),
            None => {
                let advance = text_run::advance_sixteenths(1, self.number_scale);
                numbers.push_within(
                    area,
                    TextRun {
                        col: cells::signed_sixteenths(icon_x + 16u16.saturating_sub(advance) / 2),
                        row,
                        scale: self.number_scale,
                        color: diag.color,
                        bg: Some(bg),
                        text: HINT_DOT,
                        bold: false,
                        italic: false,
                        follow: 0,
                        anchor: None,
                    },
                );
            },
        }
    }

    /// Draw `glyph` in `color` in the mark cell of the line whose runs draw at
    /// sixteenth row `row`.
    ///
    /// A fold lane's sign centres on [`LANE_MARK_CENTRE`] and starts at the
    /// gutter's left edge where the glyph is wider than the lane, as the
    /// lane's marks do. A gutter without the lane centres the sign in its icon
    /// cell, as it sets a hint's dot.
    fn draw_sign(
        &self,
        (glyph, color): (char, [u8; 3]),
        bg: [u8; 3],
        area: Rect,
        row: i16,
        numbers: &mut TextRunBatch,
    ) {
        let advance = self.number_advance(1);
        let col = match self.fold_lane {
            true => LANE_MARK_CENTRE.saturating_sub(advance / 2),
            false => self.icon_x() + 16u16.saturating_sub(advance) / 2,
        };
        let mut text = [0; 4];
        numbers.push_within(
            area,
            TextRun {
                col: cells::signed_sixteenths(col),
                row,
                scale: self.number_scale,
                color,
                bg: Some(bg),
                text: glyph.encode_utf8(&mut text),
                bold: false,
                italic: false,
                follow: 0,
                anchor: None,
            },
        );
    }

    /// Draw only the degraded cell gutter (a right-aligned number and a
    /// one-column severity mark) into the buffer, for a terminal without the
    /// off-grid components.
    ///
    /// The mark takes the icon cell, and the number ends against it. A line
    /// with no diagnostic writes its sign there. A label wider than the cells
    /// left of the icon cell draws the tail that fits, its colon and column in
    /// [`Self::column_fg`].
    ///
    /// A [`Self::fold_lane`] gutter writes the mark in its first cell and the
    /// number right-aligned in a box of four cells after it, six for a label,
    /// a cell wider for each character past those. The arrow takes the cell
    /// after the box.
    pub fn draw_fallback(&self, area: Rect, buf: &mut Buffer) {
        let icon_col = area.x + self.icon_x() / 16;
        let (number_left, number_end) = match self.fold_lane {
            true => (
                area.x + 1,
                area.x + 1 + self.width_digits.max(self.places().chars),
            ),
            false => (area.x, icon_col),
        };

        let mut top = 0u16;
        for line in self.lines {
            if top >= area.height {
                break;
            }
            if line.detached {
                top += line.height;
                continue;
            }
            let y = area.y + top;

            if let Some(diag) = line.diagnostic {
                let mark = diag.kind.and_then(lane_mark).filter(|_| self.fold_lane);
                cells::put(
                    buf,
                    icon_col,
                    y,
                    mark.unwrap_or_else(|| diag.kind.map_or("H", icon::sigil)),
                    Style::default().fg(cells::rgb(diag.color)),
                );
            } else if let Some((glyph, color)) = line.sign {
                let mut text = [0; 4];
                cells::put(
                    buf,
                    icon_col,
                    y,
                    glyph.encode_utf8(&mut text),
                    Style::default().fg(cells::rgb(color)),
                );
            }

            let mut digits = [0u8; 10];
            let text = match &line.label {
                Some(label) => {
                    let room = number_end.saturating_sub(number_left);
                    label.tail(usize::from(self.width_digits.min(room)))
                },
                None => format_u32(&mut digits, line.number),
            };
            let start = number_end
                .saturating_sub(text.chars().count() as u16)
                .max(number_left);
            let style = Style::default().bg(cells::rgb(line.bg.unwrap_or(self.bg)));
            let (head, column) = split_column(text);
            let (after, _) = buf.set_stringn(
                start,
                y,
                head,
                usize::from(number_end.saturating_sub(start)),
                style.fg(cells::rgb(self.number_color(line))),
            );
            buf.set_stringn(
                after,
                y,
                column,
                usize::from(number_end.saturating_sub(after)),
                style.fg(cells::rgb(self.column_color(line))),
            );

            if let Some(open) = line.fold.filter(|_| self.fold_lane) {
                cells::put(
                    buf,
                    number_end,
                    y,
                    fold_arrow(open),
                    Style::default().fg(cells::rgb(self.fold_fg)),
                );
            }

            top += line.height;
        }
    }

    /// The color `line`'s number draws in.
    fn number_color(&self, line: &GutterLine) -> [u8; 3] {
        match line.selected {
            true => self.selected_number_fg,
            false => self.number_fg,
        }
    }

    /// The color `line`'s label draws its colon and column in.
    fn column_color(&self, line: &GutterLine) -> [u8; 3] {
        match line.selected {
            true => self.selected_number_fg,
            false => self.column_fg,
        }
    }
}

/// The glyph a fold lane's mark lane draws for a line's diagnostic of `kind`,
/// a dot for an error and an up triangle for a warning, or `None` for a kind
/// the lane draws as any gutter does.
///
/// A cell gutter drawn apart from [`Gutter`] writes the same glyphs with it.
pub fn lane_mark(kind: IconKind) -> Option<&'static str> {
    match kind {
        IconKind::Error => Some("\u{25cf}"),
        IconKind::Warning => Some("\u{25b2}"),
        IconKind::Info => None,
    }
}

/// The arrow a fold lane draws on the first line of an `open` fold range, or
/// of a folded one.
///
/// A cell gutter drawn apart from [`Gutter`] writes the same arrows with it.
pub fn fold_arrow(open: bool) -> &'static str {
    match open {
        true => "\u{25be}",
        false => "\u{25b8}",
    }
}

/// `text` split before its first colon, into the line a label draws in the
/// number color and the colon and column it draws after it.
///
/// A number holds no colon, so all of it stays in the first part.
fn split_column(text: &str) -> (&str, &str) {
    text.split_at(text.find(':').unwrap_or(text.len()))
}

/// Format `n` into `buf` and return the decimal string, avoiding a per-call
/// allocation in the per-row render path.
fn format_u32(buf: &mut [u8; 10], mut n: u32) -> &str {
    let mut start = buf.len();
    loop {
        start -= 1;
        buf[start] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    std::str::from_utf8(&buf[start..]).expect("ascii digits are valid utf-8")
}

#[cfg(test)]
mod tests {
    use super::{Diagnostic, GitMark, Gutter, GutterLabel, GutterLine, HINT_DOT};
    use crate::ApcScene;
    use ratatui::{buffer::Buffer, layout::Rect, style::Color, widgets::StatefulWidget};
    use std::ops::Range;
    use stoatty_protocol::command::{
        BarCommand, Command, IconCommand, IconKind, TextRunCommand, decode_stream, encode_bar,
        encode_icon, encode_text_run,
    };

    const RED: [u8; 3] = [224, 108, 117];
    const GREEN: [u8; 3] = [152, 195, 121];
    const GRAY: [u8; 3] = [80, 90, 100];
    const BLUE: [u8; 3] = [97, 175, 239];
    const YELLOW: [u8; 3] = [229, 192, 123];
    const ARROW: [u8; 3] = [91, 97, 109];
    const SELECTED: [u8; 3] = [223, 226, 232];
    const COLUMN: [u8; 3] = [70, 75, 85];

    /// Both lanes at scale 160 and two digits. The lanes 13, the number 20, and
    /// the gap 4 fill 37 sixteenths, so the icon cell lands at cell 3 and the
    /// number ends at 44. The tail (two gaps and the hairline) rounds up to one
    /// cell, so the gutter is five cells wide and the hairline sits at 75.
    fn config(lines: &[GutterLine]) -> Gutter<'_> {
        Gutter {
            lines,
            left_bars: 2,
            left_bar_width: 6,
            pad: 1,
            lead: 0,
            number_scale: 160,
            width_digits: 2,
            number_fg: [99, 109, 131],
            column_fg: COLUMN,
            separator: [60, 66, 77],
            bg: [40, 44, 52],
            bound_to_line_layout: false,
            fold_lane: false,
            labels: false,
            fold_fg: ARROW,
            selected_number_fg: SELECTED,
        }
    }

    /// The test gutter with the fold lane, its numbers at the Small scale.
    fn lane(lines: &[GutterLine]) -> Gutter<'_> {
        Gutter {
            fold_lane: true,
            number_scale: 208,
            ..config(lines)
        }
    }

    fn line(number: u32, git: Option<GitMark>, diagnostic: Option<Diagnostic>) -> GutterLine {
        GutterLine {
            number,
            label: None,
            height: 1,
            text_rows: 1,
            git,
            diagnostic,
            sign: None,
            bg: None,
            detached: false,
            fold: None,
            selected: false,
        }
    }

    /// `line` with a sort's sign, an up-down arrow in [`BLUE`].
    fn signed(line: GutterLine) -> GutterLine {
        GutterLine {
            sign: Some(('\u{2195}', BLUE)),
            ..line
        }
    }

    /// The runs `gutter` draws over `rows` rows in any color but its numbers',
    /// each as its col, its row, its scale, its text, and its color.
    fn mark_runs(gutter: &Gutter<'_>, rows: u16) -> Vec<(i16, i16, u16, String, [u8; 3])> {
        singles(&emit(gutter, rows))
            .into_iter()
            .filter_map(|command| match command {
                Command::TextRun(run) if run.color != gutter.number_fg => {
                    Some((run.col, run.row, run.scale, run.text, run.color))
                },
                _ => None,
            })
            .collect()
    }

    /// A plain one-row line that draws `text` in place of its number.
    fn labeled(text: &str) -> GutterLine {
        GutterLine {
            label: Some(GutterLabel::new(text)),
            ..line(1, None, None)
        }
    }

    /// The cells the fallback gutter writes into an area of `rows` rows as
    /// wide as the gutter, one string per row.
    fn cell_rows(gutter: &Gutter<'_>, rows: u16) -> Vec<String> {
        let area = Rect::new(0, 0, gutter.cell_width(), rows);
        let mut buf = Buffer::empty(area);
        gutter.draw_fallback(area, &mut buf);
        (0..rows)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf.cell((x, y)).expect("cell").symbol())
                    .collect()
            })
            .collect()
    }

    /// The test lane gutter with labels, its box six characters wide.
    fn label_lane(lines: &[GutterLine]) -> Gutter<'_> {
        Gutter {
            labels: true,
            width_digits: 6,
            ..lane(lines)
        }
    }

    /// The runs `gutter` draws on its first row, as each one's column, text,
    /// and color.
    fn first_row_runs(gutter: &Gutter<'_>) -> Vec<(i16, String, [u8; 3])> {
        singles(&emit(gutter, 1))
            .into_iter()
            .filter_map(|command| match command {
                Command::TextRun(run) => Some((run.col, run.text, run.color)),
                _ => None,
            })
            .collect()
    }

    /// The foreground of each of the `cols` cells the fallback gutter writes
    /// on its first row.
    fn first_row_fgs(gutter: &Gutter<'_>, cols: Range<u16>) -> Vec<Color> {
        let area = Rect::new(0, 0, gutter.cell_width(), 1);
        let mut buf = Buffer::empty(area);
        gutter.draw_fallback(area, &mut buf);
        cols.map(|x| buf[(x, 0)].fg).collect()
    }

    fn rgb([r, g, b]: [u8; 3]) -> Color {
        Color::Rgb(r, g, b)
    }

    /// A number run at `col` sixteenths and `row`, in the test gutter's colors.
    fn run_at(col: i16, row: i16, text: &str) -> Command {
        run_in([99, 109, 131], col, row, text)
    }

    /// A run at `col` sixteenths and `row` in `color`, at the test gutter's
    /// scale and over its background.
    fn run_in(color: [u8; 3], col: i16, row: i16, text: &str) -> Command {
        Command::TextRun(TextRunCommand {
            col,
            row,
            scale: 160,
            color,
            bg: Some([40, 44, 52]),
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: text.to_owned(),
        })
    }

    /// The test gutter's hairline from sixteenth `y`, `height` tall, on a
    /// gutter whose hairline sits at sixteenth `x`.
    fn hairline(x: i16, y: i16, height: u16) -> Command {
        Command::Bar(BarCommand {
            x,
            y,
            width: 1,
            height,
            color: [60, 66, 77],
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        })
    }

    fn marks(slots: [Option<[u8; 3]>; 2], seam: bool) -> Option<GitMark> {
        Some(GitMark { slots, seam })
    }

    fn error() -> Option<Diagnostic> {
        Some(Diagnostic {
            color: RED,
            kind: Some(IconKind::Error),
        })
    }

    fn warning() -> Option<Diagnostic> {
        Some(Diagnostic {
            color: YELLOW,
            kind: Some(IconKind::Warning),
        })
    }

    fn bar(x: i16, y: i16, width: u16, height: u16, color: [u8; 3]) -> Vec<u8> {
        encode_bar(&BarCommand {
            x,
            y,
            width,
            height,
            color,
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        })
    }

    fn icon_at(top: u16, left: u16, kind: IconKind, color: [u8; 3]) -> Vec<u8> {
        encode_icon(&IconCommand {
            top,
            left,
            kind,
            color,
            size: 1,
            offset: [0, 0],
        })
    }

    /// The scene `gutter` emits into an `area` of `rows` rows.
    fn emit(gutter: &Gutter<'_>, rows: u16) -> Vec<u8> {
        emit_in(gutter, Rect::new(0, 0, 10, rows))
    }

    /// The scene `gutter` emits into `area`.
    fn emit_in(gutter: &Gutter<'_>, area: Rect) -> Vec<u8> {
        let mut scene = ApcScene::new();
        gutter.draw_components(area, &mut Buffer::empty(area), &mut scene);
        scene.buffer().to_vec()
    }

    /// What `gutter` draws on one row as its area widens from no cells to the
    /// gutter's own width, each change after the first width that shows it.
    ///
    /// A run reads as its text, an icon as `icon`, and a bar as its left edge
    /// after a `|`.
    fn parts_by_width(gutter: &Gutter<'_>) -> Vec<String> {
        let parts = |width| -> Vec<String> {
            singles(&emit_in(gutter, Rect::new(0, 0, width, 1)))
                .into_iter()
                .map(|command| match command {
                    Command::TextRun(run) => run.text,
                    Command::Icon(_) => "icon".to_owned(),
                    Command::Bar(bar) => format!("|{}", bar.x),
                    other => format!("{other:?}"),
                })
                .collect()
        };

        let mut steps: Vec<(u16, Vec<String>)> = (0..=gutter.cell_width())
            .map(|width| (width, parts(width)))
            .collect();
        steps.dedup_by(|later, earlier| later.1 == earlier.1);
        steps
            .into_iter()
            .map(|(width, parts)| format!("{width}: {}", parts.join(" ")))
            .collect()
    }

    /// Whether every run and bar `needle` encodes is among those `haystack`
    /// draws, a batch read as the runs or bars it stands for.
    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        let drawn = singles(haystack);
        singles(needle)
            .iter()
            .all(|command| drawn.contains(command))
    }

    /// The commands `bytes` decode to, each batch expanded into the single
    /// runs or bars it stands for and the close markers dropped.
    fn singles(bytes: &[u8]) -> Vec<Command> {
        decode_stream(bytes)
            .into_iter()
            .flat_map(|command| match command {
                Command::TextRuns(batch) => batch
                    .runs
                    .into_iter()
                    .map(|(col, row, text)| {
                        Command::TextRun(TextRunCommand {
                            col,
                            row,
                            scale: batch.scale,
                            color: batch.color,
                            bg: batch.bg,
                            bold: false,
                            italic: false,
                            follow: batch.follow,
                            anchor: batch.anchor,
                            text,
                        })
                    })
                    .collect(),
                Command::Bars(batch) => batch
                    .bars
                    .into_iter()
                    .map(|(x, y, width, height)| {
                        Command::Bar(BarCommand {
                            x,
                            y,
                            width,
                            height,
                            color: batch.color,
                            occludes: false,
                            hatch: None,
                            radius: 0,
                            corners: 0,
                        })
                    })
                    .collect(),
                Command::TextRunEnd => Vec::new(),
                other => vec![other],
            })
            .collect()
    }

    /// Under the batch protocol the gutter sends one `text_runs` frame for its
    /// numbers and one `bars` frame per bar color, and they draw what the
    /// per-run frames draw.
    #[test]
    fn a_batching_host_takes_one_frame_per_style() {
        let lines = [1, 2].map(|number| line(number, marks([Some(GREEN), None], false), None));
        let emit = |batches: bool| {
            let area = Rect::new(0, 0, 10, 2);
            let mut scene = ApcScene::new();
            scene.set_batch_protocol(batches);
            config(&lines).draw_components(area, &mut Buffer::empty(area), &mut scene);
            scene.buffer().to_vec()
        };

        let batched = emit(true);
        let frames: Vec<&str> = decode_stream(&batched)
            .iter()
            .map(|command| match command {
                Command::TextRuns(_) => "text_runs",
                Command::Bars(_) => "bars",
                _ => "other",
            })
            .collect();
        assert_eq!(
            frames,
            ["text_runs", "bars", "bars"],
            "both numbers in one frame, then the hunk bars and the separator by color",
        );
        assert_eq!(singles(&batched), singles(&emit(false)));
    }

    #[test]
    fn cell_width_counts_the_lead_the_icon_cell_and_the_tail() {
        let gutter = config(&[]);
        assert_eq!(
            [
                gutter.cell_width(),
                Gutter {
                    width_digits: 4,
                    ..config(&[])
                }
                .cell_width(),
            ],
            [5, 6],
            "a 37-sixteenth lead takes three cells, and four digits (a 57-sixteenth lead) take four",
        );
    }

    #[test]
    fn the_offsets_derive_from_the_icon_cell_and_the_cell_width() {
        let gutter = config(&[]);
        assert_eq!(
            (
                gutter.icon_x(),
                gutter.number_right_edge(),
                [0, 1].map(|slot| gutter.bar_x(slot)),
                gutter.separator_x(),
            ),
            (48, 44, [0, 7], 75),
        );
    }

    /// A lead moves the lanes right. A lead of 12 pushes the 37-sixteenth run
    /// to 49, past three cells, so the number, the icon cell, and the hairline
    /// move a cell right too.
    #[test]
    fn a_lead_moves_the_lanes_and_the_parts_after_them() {
        let gutter = Gutter {
            lead: 12,
            ..config(&[])
        };
        assert_eq!(
            (
                [0, 1].map(|slot| gutter.bar_x(slot)),
                gutter.number_right_edge(),
                gutter.separator_x(),
                gutter.cell_width(),
            ),
            ([12, 19], 60, 91, 6),
        );
    }

    /// A lane gutter's number box holds four digits at the Small scale, so a
    /// two-digit file and a four-digit one both end the number at 38 px,
    /// centre the arrow on 48 px, and rule at 54 px in seven cells. A fifth
    /// digit moves all three right by a digit advance and takes an eighth
    /// cell.
    #[test]
    fn a_fold_lane_gutter_is_seven_cells_with_its_rule_at_54_px() {
        let geometry = |width_digits| {
            let gutter = Gutter {
                width_digits,
                ..lane(&[])
            };
            (
                gutter.cell_width(),
                gutter.number_right_edge(),
                gutter.arrow_centre(),
                gutter.separator_x(),
            )
        };

        assert_eq!(
            [2, 4, 5].map(geometry),
            [(7, 68, 85, 96), (7, 68, 85, 96), (8, 81, 98, 109)],
        );
    }

    /// The cell form widens a lane's number box past four digits a cell a
    /// digit, so a six-digit number shows whole before its arrow at the Small
    /// scale, which advances a digit less than a cell.
    #[test]
    fn a_six_digit_lane_number_shows_whole_in_cells() {
        let lines = [GutterLine {
            fold: Some(true),
            ..line(123_456, None, None)
        }];
        let gutter = Gutter {
            width_digits: 6,
            ..lane(&lines)
        };

        assert_eq!(cell_rows(&gutter, 1), [" 123456\u{25be} "]);
    }

    /// A gutter without the lane has no place for an arrow, so it draws none
    /// for a line that carries one, in either form.
    #[test]
    fn a_gutter_without_the_lane_draws_no_arrow() {
        let carried = [GutterLine {
            fold: Some(true),
            ..line(9, None, None)
        }];
        let plain = [line(9, None, None)];

        assert_eq!(
            (emit(&config(&carried), 1), cell_rows(&config(&carried), 1)),
            (emit(&config(&plain), 1), cell_rows(&config(&plain), 1)),
        );
    }

    /// The cell form writes a lane line's arrow in the cell after its digits,
    /// the sixth of seven, and its mark in the first.
    #[test]
    fn the_arrow_points_down_on_an_open_range_and_right_on_a_folded_one() {
        let lines = [
            GutterLine {
                fold: Some(true),
                ..line(9, None, None)
            },
            line(10, None, None),
            GutterLine {
                fold: Some(false),
                ..line(11, None, error())
            },
        ];

        assert_eq!(
            cell_rows(&lane(&lines), 3),
            ["    9\u{25be} ", "   10  ", "\u{25cf}  11\u{25b8} "],
        );
    }

    /// The cell form of a lane gutter writes a dot in the mark cell of an
    /// error's line and an up triangle in that of a warning's, and keeps the
    /// letter of any other diagnostic.
    #[test]
    fn a_lane_gutter_marks_an_error_line_with_a_dot_and_a_warning_line_with_a_triangle() {
        let info = Diagnostic {
            color: BLUE,
            kind: Some(IconKind::Info),
        };
        let lines = [
            line(1, None, error()),
            line(2, None, warning()),
            line(3, None, Some(info)),
        ];

        assert_eq!(
            cell_rows(&lane(&lines), 3),
            ["\u{25cf}   1  ", "\u{25b2}   2  ", "I   3  "],
        );
    }

    /// A lane gutter sets an error's dot and a warning's triangle as runs at
    /// the numbers' scale, centred on the lane's middle 7 sixteenths in, in
    /// place of an icon. At a full cell the glyph is wider than the lane, so
    /// it starts at the gutter's left edge.
    #[test]
    fn a_lane_mark_is_a_run_centred_on_the_lane() {
        let lines = [line(1, None, error()), line(2, None, warning())];
        let marks = |number_scale| {
            let gutter = Gutter {
                number_scale,
                ..lane(&lines)
            };
            singles(&emit(&gutter, 2))
                .into_iter()
                .filter_map(|command| match command {
                    Command::TextRun(run) if run.color != gutter.number_fg => {
                        Some((run.col, run.row, run.scale, run.text, run.color))
                    },
                    Command::Icon(icon) => Some((
                        icon.left as i16,
                        icon.top as i16,
                        0,
                        "icon".into(),
                        icon.color,
                    )),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let mark = |col, row, scale, text: &str, color| (col, row, scale, text.to_string(), color);

        assert_eq!(
            [marks(208), marks(256)],
            [
                vec![
                    mark(1, 0, 208, "\u{25cf}", RED),
                    mark(1, 16, 208, "\u{25b2}", YELLOW),
                ],
                vec![
                    mark(0, 0, 256, "\u{25cf}", RED),
                    mark(0, 16, 256, "\u{25b2}", YELLOW),
                ],
            ],
        );
    }

    /// A lane gutter sets a moved line's sign as it sets a diagnostic's mark,
    /// a run at the numbers' scale centred 7 sixteenths in, and writes it in
    /// its first cell in cells. A line with a diagnostic as well keeps the
    /// diagnostic's mark.
    #[test]
    fn a_moved_line_draws_its_mark_in_the_lane_and_a_diagnostic_wins() {
        let lines = [
            signed(line(1, None, None)),
            signed(line(2, None, error())),
            line(3, None, None),
        ];
        let gutter = lane(&lines);

        assert_eq!(
            (mark_runs(&gutter, 3), cell_rows(&gutter, 3)),
            (
                vec![
                    (1, 0, 208, "\u{2195}".to_string(), BLUE),
                    (1, 16, 208, "\u{25cf}".to_string(), RED),
                ],
                ["\u{2195}   1  ", "\u{25cf}   2  ", "    3  "]
                    .map(str::to_string)
                    .to_vec(),
            ),
        );
    }

    /// A sign draws the glyph it carries in its color, in runs and in cells,
    /// so two signs of one gutter can differ.
    #[test]
    fn a_sign_draws_the_glyph_it_carries() {
        let lines = [
            GutterLine {
                sign: Some(('+', GREEN)),
                ..line(1, None, None)
            },
            signed(line(2, None, None)),
        ];
        let gutter = lane(&lines);

        assert_eq!(
            (mark_runs(&gutter, 2), cell_rows(&gutter, 2)),
            (
                vec![
                    (1, 0, 208, "+".to_string(), GREEN),
                    (1, 16, 208, "\u{2195}".to_string(), BLUE),
                ],
                ["+   1  ", "\u{2195}   2  "].map(str::to_string).to_vec(),
            ),
        );
    }

    /// A gutter without the fold lane centres a moved line's sign in its icon
    /// cell, where a hint sets its dot, and writes it there in cells.
    #[test]
    fn a_plain_gutter_sets_a_moved_line_s_sign_in_its_icon_cell() {
        let lines = [signed(line(7, None, None))];
        let gutter = config(&lines);

        assert_eq!(
            (mark_runs(&gutter, 1), cell_rows(&gutter, 1)),
            (
                vec![(51, 0, 160, "\u{2195}".to_string(), BLUE)],
                vec!["  7\u{2195} ".to_string()],
            ),
        );
    }

    #[test]
    fn fallback_draws_the_mark_in_the_icon_column_after_the_number() {
        let lines = [
            line(7, None, error()),
            line(
                12,
                None,
                Some(Diagnostic {
                    color: BLUE,
                    kind: None,
                }),
            ),
        ];
        let gutter = config(&lines);
        let area = Rect::new(0, 0, gutter.cell_width(), 2);
        let mut buf = Buffer::empty(area);

        gutter.render(area, &mut buf, &mut ApcScene::new());

        let row = |y: u16| -> String {
            (0..area.width)
                .map(|x| buf.cell((x, y)).expect("cell").symbol())
                .collect()
        };
        assert_eq!([row(0), row(1)], ["  7E ", " 12H "]);
    }

    #[test]
    fn components_emit_the_separator_and_the_diagnostic_icon() {
        let lines = [line(1, None, error())];
        let scene = emit(&config(&lines), 1);

        assert!(
            contains(&scene, &bar(75, 0, 1, 16, [60, 66, 77])),
            "separator bar frame"
        );
        assert!(
            contains(&scene, &icon_at(0, 3, IconKind::Error, RED)),
            "an error icon in the icon cell"
        );
    }

    /// An icon takes no nudge, so a line's icon offsets itself by the rise of
    /// the cells under the scene's paint.
    #[test]
    fn a_diagnostic_icon_rises_with_the_scene() {
        let lines = [line(1, None, error())];
        let offsets = |rise| {
            let area = Rect::new(0, 0, 10, 1);
            let mut scene = ApcScene::new();
            scene.set_cell_rise(rise);
            config(&lines).draw_components(area, &mut Buffer::empty(area), &mut scene);
            singles(scene.buffer())
                .into_iter()
                .filter_map(|command| match command {
                    Command::Icon(icon) => Some(icon.offset),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        assert_eq!([offsets(9), offsets(0)], [vec![[0, -9]], vec![[0, 0]]]);
    }

    /// A hint has no icon, so it draws a dot run centered in the icon cell.
    #[test]
    fn a_hint_draws_a_dot_in_the_icon_cell() {
        let lines = [line(
            1,
            None,
            Some(Diagnostic {
                color: BLUE,
                kind: None,
            }),
        )];
        let scene = emit(&config(&lines), 1);

        // The dot advances 10 sixteenths at scale 160, so it starts 3 into the
        // cell at 48.
        let dot = encode_text_run(&TextRunCommand {
            col: 51,
            row: 0,
            scale: 160,
            color: BLUE,
            bg: Some([40, 44, 52]),
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: "\u{b7}".to_owned(),
        });
        assert_eq!(
            (
                contains(&scene, &dot),
                singles(&scene)
                    .iter()
                    .any(|command| matches!(command, Command::Icon(_))),
            ),
            (true, false),
            "the dot draws, and no icon does",
        );
    }

    /// A line's own background boxes its runs in place of the gutter's, so a
    /// row the editor fills keeps the fill behind its number and its hint dot.
    #[test]
    fn a_line_background_boxes_its_runs() {
        let fill = [27, 30, 36];
        let hint = Some(Diagnostic {
            color: BLUE,
            kind: None,
        });
        let lines = [
            line(1, None, hint),
            GutterLine {
                bg: Some(fill),
                ..line(2, None, hint)
            },
        ];
        let mut boxes: Vec<_> = singles(&emit(&config(&lines), 2))
            .into_iter()
            .filter_map(|command| match command {
                Command::TextRun(run) => Some((run.row, run.text, run.bg)),
                _ => None,
            })
            .collect();
        boxes.sort();
        let gutter = Some([40, 44, 52]);
        assert_eq!(
            boxes,
            [
                (0, "1".to_owned(), gutter),
                (0, HINT_DOT.to_owned(), gutter),
                (16, "2".to_owned(), Some(fill)),
                (16, HINT_DOT.to_owned(), Some(fill)),
            ],
        );
    }

    /// A line of two text rows over a block row takes a hunk bar down its text
    /// rows and a state bar down all three.
    #[test]
    fn the_state_lane_spans_the_line_height() {
        let lines = [GutterLine {
            height: 3,
            text_rows: 2,
            ..line(1, marks([Some(GREEN), Some(GRAY)], false), error())
        }];
        let scene = emit(&config(&lines), 3);

        assert!(
            contains(&scene, &bar(0, 0, 6, 32, GREEN)),
            "the hunk bar should span the line's text rows"
        );
        assert!(
            contains(&scene, &bar(7, 0, 6, 48, GRAY)),
            "the state bar spans the full line height"
        );
        assert!(
            contains(&scene, &icon_at(0, 3, IconKind::Error, RED)),
            "the icon marks the line's first row"
        );
    }

    /// The surface picks one placement model for every component on it, so the
    /// two models must not both fold the same expansion.
    #[test]
    fn a_bound_gutter_emits_logical_rows() {
        let lines = [
            GutterLine {
                height: 2,
                ..line(1, None, None)
            },
            line(2, marks([Some(RED), None], false), error()),
        ];
        let emit = |bound| {
            let mut gutter = config(&lines);
            gutter.bound_to_line_layout = bound;
            emit(&gutter, 3)
        };
        let icon = icon_at(2, 3, IconKind::Error, RED);

        assert!(
            contains(
                &emit(false),
                &[bar(0, 32, 6, 16, RED), icon.clone()].concat()
            ),
            "unbound, the widget folds the expansion into a physical row"
        );
        assert!(
            contains(&emit(true), &[bar(0, 16, 6, 16, RED), icon].concat()),
            "bound, the terminal folds the bar, and the icon keeps its physical cell"
        );
    }

    /// A caller sizes the gutter area from its pane, not from its line count,
    /// so more lines than rows is ordinary. ratatui panics outright on an
    /// out-of-buffer row, and the components clip nowhere at all.
    #[test]
    fn lines_below_the_area_are_dropped() {
        let lines = [1, 2, 3].map(|number| line(number, None, None));
        let scene = emit(&config(&lines), 2);

        let number_at = |row, text: &str| {
            encode_text_run(&TextRunCommand {
                col: 34,
                row,
                scale: 160,
                color: [99, 109, 131],
                bg: Some([40, 44, 52]),
                bold: false,
                italic: false,
                follow: 0,
                anchor: None,
                text: text.to_owned(),
            })
        };
        assert!(
            contains(&scene, &number_at(16, "2")),
            "the last line inside the area still draws"
        );
        assert!(
            !contains(&scene, &number_at(32, "3")),
            "the line past the bottom draws nothing"
        );
        assert!(
            contains(&scene, &bar(75, 0, 1, 32, [60, 66, 77])),
            "the separator spans the area, not the line total"
        );
    }

    /// Dropping only fully-below lines leaves the same overrun one row down. A
    /// tall line entered at the last row still spans its full height.
    #[test]
    fn a_line_straddling_the_bottom_clamps_its_bars() {
        let lines = [
            line(1, None, None),
            GutterLine {
                height: 2,
                ..line(2, marks([Some(GREEN), Some(GRAY)], false), error())
            },
        ];
        let scene = emit(&config(&lines), 2);

        assert!(
            contains(&scene, &bar(7, 16, 6, 16, GRAY)),
            "the state bar stops at the area bottom"
        );
        assert!(
            contains(&scene, &icon_at(1, 3, IconKind::Error, RED)),
            "the icon still marks the line's first row"
        );
    }

    /// On a deletion mark the hunk slot draws short, on a wrapped line too, and
    /// the state slot keeps its full height.
    #[test]
    fn seam_git_mark_draws_a_short_top_aligned_bar() {
        let lines = [
            line(4, marks([Some(RED), Some(GRAY)], true), None),
            GutterLine {
                height: 2,
                text_rows: 2,
                ..line(5, marks([Some(RED), None], true), None)
            },
        ];
        let scene = emit(&config(&lines), 3);

        assert_eq!(
            [
                contains(&scene, &bar(0, 0, 6, 6, RED)),
                contains(&scene, &bar(7, 0, 6, 16, GRAY)),
                contains(&scene, &bar(0, 16, 6, 6, RED)),
            ],
            [true; 3],
            "slot 0 should draw the short deletion bar on each line, and slot 1 fill the row"
        );
    }

    /// A detached line keeps its row but draws nothing on it in either form,
    /// so the separator breaks into a bar above it and a bar below.
    #[test]
    fn a_detached_line_draws_no_number_mark_or_separator() {
        let lines = [
            line(1, None, None),
            GutterLine {
                detached: true,
                ..line(2, marks([Some(GREEN), Some(GRAY)], false), error())
            },
            line(3, None, None),
        ];
        let gutter = config(&lines);
        let number_at = |row, text: &str| {
            Command::TextRun(TextRunCommand {
                col: 34,
                row,
                scale: 160,
                color: [99, 109, 131],
                bg: Some([40, 44, 52]),
                bold: false,
                italic: false,
                follow: 0,
                anchor: None,
                text: text.to_owned(),
            })
        };
        let separator_at = |y| {
            Command::Bar(BarCommand {
                x: 75,
                y,
                width: 1,
                height: 16,
                color: [60, 66, 77],
                occludes: false,
                hatch: None,
                radius: 0,
                corners: 0,
            })
        };

        let area = Rect::new(0, 0, gutter.cell_width(), 3);
        let mut buf = Buffer::empty(area);
        gutter.draw_fallback(area, &mut buf);
        let row = |y: u16| -> String {
            (0..area.width)
                .map(|x| buf.cell((x, y)).expect("cell").symbol())
                .collect()
        };

        assert_eq!(
            (singles(&emit(&gutter, 3)), [row(0), row(1), row(2)]),
            (
                vec![
                    number_at(0, "1"),
                    number_at(32, "3"),
                    separator_at(0),
                    separator_at(32),
                ],
                ["  1  ", "     ", "  3  "].map(String::from),
            ),
        );
    }

    /// A label draws where its line's number would, right-aligned at the
    /// number's edge, in both forms. Its colon and column draw in the column
    /// color, apart from its line.
    ///
    /// Six columns at scale 160 put the icon cell at cell 5, the number's edge
    /// at 76, and the hairline at 107. A label aligns by its characters, so the
    /// two-byte character of the last one takes one character's room.
    #[test]
    fn a_label_replaces_the_number() {
        let lines = [labeled("9:1"), labeled("10:24"), labeled("\u{e9}9")];
        let gutter = Gutter {
            width_digits: 6,
            ..config(&lines)
        };

        assert_eq!(
            (singles(&emit(&gutter, 3)), cell_rows(&gutter, 3)),
            (
                vec![
                    run_at(46, 0, "9"),
                    run_at(26, 16, "10"),
                    run_at(56, 32, "\u{e9}9"),
                    run_in(COLUMN, 56, 0, ":1"),
                    run_in(COLUMN, 46, 16, ":24"),
                    hairline(107, 0, 48),
                ],
                ["  9:1  ", "10:24  ", "   \u{e9}9  "]
                    .map(String::from)
                    .to_vec(),
            ),
        );
    }

    /// A label wider than the number column draws its last characters, and the
    /// cells draw as many as fit left of the icon cell.
    #[test]
    fn a_label_longer_than_the_column_draws_its_tail() {
        let lines = [labeled("9:12345")];
        let gutter = Gutter {
            width_digits: 6,
            ..config(&lines)
        };

        assert_eq!(
            (singles(&emit(&gutter, 1)), cell_rows(&gutter, 1)),
            (
                vec![run_in(COLUMN, 16, 0, ":12345"), hairline(107, 0, 16)],
                vec!["12345  ".to_owned()],
            ),
        );
    }

    /// A label keeps the end of a long text, cut where a whole character
    /// starts, and shows its last characters, all of a short one and none in
    /// no room.
    #[test]
    fn a_label_keeps_and_shows_its_tail() {
        let cut = GutterLabel::new("1234567890:12345");
        let split = GutterLabel::new("a\u{e9}1234567890123");
        let short = GutterLabel::new("9:1");

        assert_eq!(
            [
                cut.as_str(),
                split.as_str(),
                short.tail(2),
                short.tail(5),
                short.tail(0),
            ],
            ["34567890:12345", "1234567890123", ":1", "9:1", ""],
        );
    }

    /// A label gutter's lane ends a label of up to six characters at 48 px,
    /// centres the arrow at 58 px, stands the rule at 64 px, and starts the
    /// text nine cells in. Two characters more move each part two Small
    /// advances right and widen the gutter a cell.
    #[test]
    fn a_label_gutter_with_a_fold_lane_ends_its_label_at_48_px_and_rules_at_64() {
        let geometry = |width_digits| {
            let gutter = Gutter {
                width_digits,
                ..label_lane(&[])
            };
            (
                gutter.cell_width(),
                gutter.number_right_edge(),
                gutter.arrow_centre(),
                gutter.separator_x(),
            )
        };

        assert_eq!(
            [2, 6, 8].map(geometry),
            [(9, 85, 103, 114), (9, 85, 103, 114), (10, 111, 129, 140)],
        );
    }

    /// A label draws its line in the number color and its colon and column in
    /// the column color. The column ends where a number would, and the line
    /// ends where the column starts. The cell form colors the same parts.
    #[test]
    fn a_label_draws_its_line_and_its_column_in_two_colors() {
        let lines = [labeled("1:60")];
        let gutter = label_lane(&lines);
        let number = gutter.number_fg;

        assert_eq!(
            (
                first_row_runs(&gutter),
                cell_rows(&gutter, 1),
                first_row_fgs(&gutter, 3..7),
            ),
            (
                vec![
                    (33, "1".to_string(), number),
                    (46, ":60".to_string(), COLUMN)
                ],
                vec!["   1:60  ".to_string()],
                [number, COLUMN, COLUMN, COLUMN].map(rgb).to_vec(),
            ),
        );
    }

    /// An area narrower than the gutter draws the parts it holds whole and
    /// leaves the others out. A label's line and its column draw together.
    #[test]
    fn an_area_draws_the_parts_it_holds_whole() {
        let both = marks([Some(GREEN), Some(BLUE)], false);
        let hint = Some(Diagnostic {
            color: GRAY,
            kind: None,
        });
        let folds = |line: GutterLine| GutterLine {
            fold: Some(true),
            ..line
        };

        assert_eq!(
            [
                parts_by_width(&config(&[line(12, both, error())])),
                parts_by_width(&config(&[line(12, None, hint)])),
                parts_by_width(&config(&[signed(line(12, None, None))])),
                parts_by_width(&lane(&[folds(line(12, both, error()))])),
                parts_by_width(&lane(&[signed(line(12, None, None))])),
                parts_by_width(&label_lane(&[folds(labeled("1:60"))])),
            ],
            [
                vec![
                    "0: ",
                    "1: |0 |7",
                    "3: 12 |0 |7",
                    "4: icon 12 |0 |7",
                    "5: icon 12 |0 |7 |75",
                ],
                vec!["0: ", "3: 12", "4: 12 \u{b7}", "5: 12 \u{b7} |75"],
                vec!["0: ", "3: 12", "4: 12 \u{2195}", "5: 12 \u{2195} |75"],
                vec![
                    "0: ",
                    "1: \u{25cf} |0 |7",
                    "5: 12 \u{25cf} |0 |7",
                    "6: 12 \u{25be} \u{25cf} |0 |7",
                    "7: 12 \u{25be} \u{25cf} |0 |7 |96",
                ],
                vec!["0: ", "1: \u{2195}", "5: 12 \u{2195}", "7: 12 \u{2195} |96"],
                vec![
                    "0: ",
                    "6: 1 :60",
                    "7: 1 :60 \u{25be}",
                    "8: 1 :60 \u{25be} |114"
                ],
            ],
        );
    }

    /// The cursor row's label draws its line and its column in the selected
    /// number color, in both forms.
    #[test]
    fn the_cursor_rows_label_draws_in_the_selected_color() {
        let lines = [GutterLine {
            selected: true,
            ..labeled("1:60")
        }];
        let gutter = label_lane(&lines);

        assert_eq!(
            (first_row_runs(&gutter), first_row_fgs(&gutter, 3..7)),
            (
                vec![
                    (33, "1".to_string(), SELECTED),
                    (46, ":60".to_string(), SELECTED)
                ],
                [SELECTED; 4].map(rgb).to_vec(),
            ),
        );
    }
}
