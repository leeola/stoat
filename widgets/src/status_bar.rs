use crate::{
    ApcScene,
    bar::Bar,
    cells,
    panel::Panel,
    text_run::{self, TextRun},
};
use ratatui::{buffer::Buffer, layout::Rect, widgets::StatefulWidget};
use std::ops::Range;
use stoatty_protocol::command;

/// A status bar composed of left- and right-anchored scaled text segments and a
/// top hairline separator that reads across the background between them.
///
/// A segment paints a full-row background box only where its background differs
/// from [`Self::bg`], and that box breaks the hairline where it sits. The
/// separator is emitted first so it can. A hairline painted over a segment
/// instead clips its top sliver, which reads as the segment starting below the
/// bar's own top edge.
///
/// A segment on the bar's own background paints no box, so the hairline reads
/// through it. The cell grid already carries that color under the whole row, so
/// such a box would be invisible apart from erasing the hairline over exactly
/// the segment's text.
///
/// Components-only, like [`TextRun`] and [`Bar`]: it emits off-grid APC frames
/// and writes no cell fallback, so the caller paints its own degraded cells for
/// any other terminal. [`Self::scale`] is the glyph size in 256ths of a cell
/// (256 = grid size), and every position is in sixteenths of a cell (16 = one
/// cell), so the bar tracks live font zoom.
///
/// Left segments pack rightward from the left edge, and the bar cuts the last
/// one to the glyphs that fit before the right edge. Right segments pack
/// leftward from the right edge, and a segment that overlaps the left run is
/// dropped. Neither run draws past the bar.
///
/// The left run is cut rather than dropped because the segments that outgrow a
/// bar are the informative ones, paths and branch names, and a caller's cell
/// fallback clips them the same way.
///
/// A [`SegmentBox`] gathers a run of left segments into one box of whole
/// cells, as an editor's mode chip and a tab bar's tabs are.
pub struct StatusBar<'a> {
    /// Segments packed left-to-right from the left edge.
    pub left: &'a [StatusSegment<'a>],
    /// Runs of [`Self::left`] that each draw in one box of whole cells, in
    /// order and apart.
    pub boxes: &'a [SegmentBox],
    /// Segments packed right-to-left from the right edge, in slice order.
    pub right: &'a [StatusSegment<'a>],
    /// Glyph size in 256ths of the cell size, for every segment outside a
    /// [`SegmentBox`] that states its own.
    pub scale: u16,
    /// Hairline separator color, drawn along the row's top edge.
    pub separator: [u8; 3],
    /// The row's own background, matching what the cell grid paints beneath it.
    /// A segment carrying this same background paints no box of its own.
    pub bg: [u8; 3],
}

/// A single segment of a [`StatusBar`], drawn as a box-less scaled text run over
/// a full-row background bar.
///
/// The text carries its own surrounding padding (a segment reads ` label `),
/// and that padded width sizes the background bar. The run stays box-less so the
/// background comes from the bar, which spans the row's full height and so
/// covers the hairline emitted before it.
///
/// [`Self::bg`] matching [`StatusBar::bg`] drops the bar, leaving the run over
/// the row's own background.
pub struct StatusSegment<'a> {
    pub text: &'a str,
    pub fg: [u8; 3],
    pub bg: [u8; 3],
    /// Whether the text draws in the bold face.
    pub bold: bool,
}

/// A run of a [`StatusBar`]'s left segments that draws in one box of whole
/// cells, such as a tab or an editor's mode chip.
///
/// The box starts on the first whole cell the run reaches, spans the fewest
/// whole cells that hold the run, and centers the run in it. A [`Panel`] takes
/// whole cells, so whole cells are what lets a panel draw the box exactly
/// where the run sits.
pub struct SegmentBox {
    /// The run, as indices into [`StatusBar::left`].
    pub segments: Range<usize>,
    /// The panels that draw the box behind the run, in order, or none for a
    /// box that only aligns the run. The bar places each panel on the box's
    /// cells.
    ///
    /// A box with panels draws no background bar for its segments, because
    /// the panels are their background.
    pub panels: Vec<Panel>,
    /// The glyph size of the run in 256ths of a cell, in place of
    /// [`StatusBar::scale`], or `None` for the bar's own.
    ///
    /// The box sizes and centers its run at this scale. An editor's mode chip
    /// uses it to draw its label smaller than the bar's other text.
    pub scale: Option<u16>,
}

/// One step of a left run's layout, in the order the bar draws it.
enum LeftItem<'t> {
    /// Box `index` of [`StatusBar::boxes`] covers `cells`, counted from the
    /// bar's left edge.
    Box { index: usize, cells: Range<u16> },
    /// Left segment `index` draws `text`, the part of its text that fits, from
    /// `x` sixteenths, its glyphs at `scale`.
    Segment {
        index: usize,
        x: u16,
        text: &'t str,
        scale: u16,
    },
}

impl StatusBar<'_> {
    /// Draw the scaled segments and the top hairline as off-grid components.
    ///
    /// The caller passes the on-screen status [`Rect`]. [`TextRun`] and [`Bar`]
    /// offset by the area, so positions here are area-relative sixteenths.
    pub fn draw_components(&self, area: Rect, buf: &mut Buffer, scene: &mut ApcScene) {
        self.draw_components_within(area, area.width, buf, scene);
    }

    /// Draw the bar across `area` with its segments inside the row's first
    /// `segments_width` cells.
    ///
    /// The hairline still runs the whole row. The cells past `segments_width`
    /// belong to something drawn over the bar, such as a badge box, and a
    /// segment placed there sits under it. A width past the row's counts as
    /// the row's.
    pub fn draw_components_within(
        &self,
        area: Rect,
        segments_width: u16,
        buf: &mut Buffer,
        scene: &mut ApcScene,
    ) {
        let limit = cells::span_sixteenths(segments_width.min(area.width));
        let layout = layout_left(
            self.left.len(),
            |index| self.left[index].text,
            self.boxes
                .iter()
                .map(|segment_box| (segment_box.segments.clone(), segment_box.scale)),
            self.scale,
            limit,
        );

        // A panel hides the hairline only inside its rounded box, so a whole
        // one would show at the box's corners and over a box that stands inside
        // the row. The hairline breaks over each box with a panel, as a
        // segment's background bar breaks it.
        let mut from = 0;
        for item in &layout {
            if let LeftItem::Box { index, cells } = item
                && !self.boxes[*index].panels.is_empty()
            {
                self.draw_hairline(from..cells.start, area, buf, scene);
                from = cells.end;
            }
        }
        self.draw_hairline(from..area.width, area, buf, scene);

        let mut cursor = 0u16;
        let mut paneled = 0..0;
        for item in layout {
            match item {
                LeftItem::Box { index, cells } => {
                    let segment_box = &self.boxes[index];
                    paneled = 0..0;
                    if !segment_box.panels.is_empty() {
                        let rect = Rect::new(area.x + cells.start, area.y, cells.len() as u16, 1);
                        for panel in &segment_box.panels {
                            panel.draw_components(rect, scene);
                        }
                        paneled = segment_box.segments.clone();
                    }
                    cursor = cursor.max(cells::span_sixteenths(cells.end));
                },
                LeftItem::Segment {
                    index,
                    x,
                    text,
                    scale,
                } => {
                    let seg = &self.left[index];
                    let advance = text_run::text_advance(text, scale);
                    if !paneled.contains(&index) {
                        self.draw_backing(x, advance, seg.bg, area, buf, scene);
                    }
                    let fitted = StatusSegment {
                        text,
                        fg: seg.fg,
                        bg: seg.bg,
                        bold: seg.bold,
                    };
                    self.draw_run(x, &fitted, scale, area, buf, scene);
                    cursor = cursor.max(x + advance);
                },
            }
        }

        let mut anchor = limit;
        for seg in self.right {
            let advance = text_run::text_advance(seg.text, self.scale);
            let start = anchor.saturating_sub(advance);
            if start < cursor {
                continue;
            }
            self.draw_backing(start, advance, seg.bg, area, buf, scene);
            self.draw_run(start, seg, self.scale, area, buf, scene);
            anchor = start;
        }
    }

    /// Draw the hairline along the top of `cells`, counted from the bar's left
    /// edge, or nothing for an empty range.
    fn draw_hairline(&self, cells: Range<u16>, area: Rect, buf: &mut Buffer, scene: &mut ApcScene) {
        if cells.is_empty() {
            return;
        }

        Bar {
            x: cells::signed_sixteenths(cells::span_sixteenths(cells.start)),
            y: 0,
            width: cells::span_sixteenths(cells.end - cells.start),
            height: 1,
            color: self.separator,
            radius: 0,
            corners: 0,
        }
        .render(area, buf, scene);
    }

    /// Draw a full-row bar in `bg` behind the segment `advance` sixteenths wide
    /// at `x`, when `bg` differs from the bar's own.
    ///
    /// The bar carries the segment background and spans the row's full height,
    /// so it covers the top hairline emitted before it and the segment reads
    /// flush with the bar's top edge. A box on the run paints from the later
    /// text pass instead, and it buries the segment's own background.
    ///
    /// A segment matching [`StatusBar::bg`] emits no bar. The cell grid already
    /// paints that color under the whole row, so such a bar only erases the
    /// hairline over the segment's text.
    fn draw_backing(
        &self,
        x: u16,
        advance: u16,
        bg: [u8; 3],
        area: Rect,
        buf: &mut Buffer,
        scene: &mut ApcScene,
    ) {
        if bg == self.bg {
            return;
        }

        Bar {
            x: cells::signed_sixteenths(x),
            y: 0,
            width: advance,
            height: 16,
            color: bg,
            radius: 0,
            corners: 0,
        }
        .render(area, buf, scene);
    }

    /// Draw `seg`'s text as a box-less run in its foreground at `x`, its glyphs
    /// at `scale`.
    fn draw_run(
        &self,
        x: u16,
        seg: &StatusSegment<'_>,
        scale: u16,
        area: Rect,
        buf: &mut Buffer,
        scene: &mut ApcScene,
    ) {
        TextRun {
            col: cells::signed_sixteenths(x),
            row: 0,
            scale,
            color: seg.fg,
            bg: None,
            bold: seg.bold,
            italic: false,
            text: seg.text,
            follow: 0,
            anchor: None,
        }
        .render(area, buf, scene);
    }
}

/// The extent of each box of `boxes` that a bar of left segments `texts`
/// draws in `segments_width` cells, in sixteenths from the bar's left edge.
///
/// Each segment advances at `scale`, and a box sizes at its own scale where it
/// states one, as [`SegmentBox::scale`] does. These are the boxes
/// [`StatusBar::draw_components_within`] draws, so a press hit-tests against
/// what is on screen. A box past the bar's edge has no entry, and one that the
/// edge cuts ends there.
pub fn box_spans(
    texts: &[&str],
    boxes: &[(Range<usize>, Option<u16>)],
    scale: u16,
    segments_width: u16,
) -> Vec<Range<u16>> {
    layout_left(
        texts.len(),
        |index| texts[index],
        boxes.iter().cloned(),
        scale,
        cells::span_sixteenths(segments_width),
    )
    .into_iter()
    .filter_map(|item| match item {
        LeftItem::Box { cells, .. } => {
            Some(cells::span_sixteenths(cells.start)..cells::span_sixteenths(cells.end))
        },
        LeftItem::Segment { .. } => None,
    })
    .collect()
}

/// Lay out a left run of `count` segments in `limit` sixteenths, with each run
/// of `boxes` in one box of whole cells.
///
/// `text` gives each segment's text. A plain segment advances at `scale`, and
/// a boxed run at its box's own scale where the box states one. A plain
/// segment packs at the cursor. A box starts on the next whole cell, spans the
/// fewest whole cells that hold its run, and centers the run. A segment or a
/// box that crosses `limit` is cut there and ends the layout.
fn layout_left<'t>(
    count: usize,
    text: impl Fn(usize) -> &'t str,
    boxes: impl Iterator<Item = (Range<usize>, Option<u16>)>,
    scale: u16,
    limit: u16,
) -> Vec<LeftItem<'t>> {
    let mut items = Vec::new();
    let mut boxes = boxes.enumerate().peekable();
    let mut cursor = 0u16;
    let mut index = 0;
    while index < count {
        let Some((box_index, (run, own))) = boxes.next_if(|(_, (run, _))| run.start == index)
        else {
            let full = text(index);
            let fitted = clip_to_room(full, limit - cursor, scale);
            if fitted.is_empty() && !full.is_empty() {
                break;
            }
            items.push(LeftItem::Segment {
                index,
                x: cursor,
                text: fitted,
                scale,
            });
            cursor += text_run::text_advance(fitted, scale);
            if fitted.len() < full.len() {
                break;
            }
            index += 1;
            continue;
        };

        let start = cursor.div_ceil(16).saturating_mul(16);
        if start >= limit {
            break;
        }
        let run_scale = own.unwrap_or(scale);
        let natural = run.clone().fold(0u16, |sum, segment| {
            sum.saturating_add(text_run::text_advance(text(segment), run_scale))
        });
        let span = natural.div_ceil(16).saturating_mul(16);
        let end = start.saturating_add(span).min(limit);
        items.push(LeftItem::Box {
            index: box_index,
            cells: start / 16..end / 16,
        });

        let mut x = start + (span - natural) / 2;
        for segment in run.clone() {
            let full = text(segment);
            let fitted = clip_to_room(full, limit.saturating_sub(x), run_scale);
            if fitted.is_empty() && !full.is_empty() {
                return items;
            }
            items.push(LeftItem::Segment {
                index: segment,
                x,
                text: fitted,
                scale: run_scale,
            });
            x += text_run::text_advance(fitted, run_scale);
            if fitted.len() < full.len() {
                return items;
            }
        }
        cursor = end;
        index = run.end;
    }
    items
}

/// The prefix of `text` that advances no further than `room` sixteenths at
/// `scale`.
///
/// Inverts [`text_run::text_advance`], so the prefix ends on the last glyph
/// that starts and finishes inside the room rather than one past it. A zero
/// scale advances nothing, so every segment fits.
fn clip_to_room(text: &str, room: u16, scale: u16) -> &str {
    if scale == 0 {
        return text;
    }

    let fits = (u32::from(room) * 16 / u32::from(scale)) as usize;
    let mut cells = 0;
    let end = text.char_indices().find_map(|(at, ch)| {
        cells += command::text_run::char_cells(ch);
        (cells > fits).then_some(at)
    });
    &text[..end.unwrap_or(text.len())]
}

#[cfg(test)]
mod tests {
    use super::{SegmentBox, StatusBar, StatusSegment, box_spans};
    use crate::{ApcScene, panel::Panel};
    use ratatui::{buffer::Buffer, layout::Rect};
    use stoatty_protocol::command::{
        BarCommand, BorderStyle, Edge, PanelCommand, PanelShadow, TextRunCommand, encode_bar,
        encode_panel, encode_text_run,
    };

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        position(haystack, needle).is_some()
    }

    fn position(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    #[test]
    fn left_segments_pack_from_the_left_edge() {
        let left = [
            StatusSegment {
                text: "\u{65e5}",
                fg: [1, 2, 3],
                bg: [4, 5, 6],
                bold: false,
            },
            StatusSegment {
                text: "c",
                fg: [7, 8, 9],
                bg: [10, 11, 12],
                bold: true,
            },
        ];
        let status = StatusBar {
            left: &left,
            boxes: &[],
            right: &[],
            scale: 160,
            separator: [60, 66, 77],
            bg: [0, 0, 0],
        };
        let area = Rect::new(0, 0, 20, 1);
        let mut buf = Buffer::empty(area);
        let mut scene = ApcScene::new();

        status.draw_components(area, &mut buf, &mut scene);

        // The wide glyph takes two cells, 2 * 160 / 16 = 20, and "c" takes one,
        // 1 * 160 / 16 = 10.
        let first_bar = encode_bar(&BarCommand {
            x: 0,
            y: 0,
            width: 20,
            height: 16,
            color: [4, 5, 6],
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        });
        let first = encode_text_run(&TextRunCommand {
            col: 0,
            row: 0,
            scale: 160,
            color: [1, 2, 3],
            bg: None,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: "\u{65e5}".to_owned(),
        });
        let second_bar = encode_bar(&BarCommand {
            x: 20,
            y: 0,
            width: 10,
            height: 16,
            color: [10, 11, 12],
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        });
        let second = encode_text_run(&TextRunCommand {
            col: 20,
            row: 0,
            scale: 160,
            color: [7, 8, 9],
            bg: None,
            bold: true,
            italic: false,
            follow: 0,
            anchor: None,
            text: "c".to_owned(),
        });
        assert!(
            contains(scene.buffer(), &first_bar),
            "first segment background bar at col 0"
        );
        assert!(
            contains(scene.buffer(), &first),
            "first box-less run at col 0"
        );
        assert!(
            contains(scene.buffer(), &second_bar),
            "second segment background bar at the first's advance"
        );
        assert!(
            contains(scene.buffer(), &second),
            "second box-less run at the first's advance, in bold"
        );
    }

    #[test]
    fn a_right_segment_anchors_to_the_right_edge() {
        let right = [StatusSegment {
            text: "xy",
            fg: [1, 2, 3],
            bg: [4, 5, 6],
            bold: false,
        }];
        let status = StatusBar {
            left: &[],
            boxes: &[],
            right: &right,
            scale: 160,
            separator: [60, 66, 77],
            bg: [0, 0, 0],
        };
        let area = Rect::new(0, 0, 20, 1);
        let mut buf = Buffer::empty(area);
        let mut scene = ApcScene::new();

        status.draw_components(area, &mut buf, &mut scene);

        // width*16 = 320; advance("xy") = 20; start = 300
        let bar = encode_bar(&BarCommand {
            x: 300,
            y: 0,
            width: 20,
            height: 16,
            color: [4, 5, 6],
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        });
        let run = encode_text_run(&TextRunCommand {
            col: 300,
            row: 0,
            scale: 160,
            color: [1, 2, 3],
            bg: None,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: "xy".to_owned(),
        });
        assert!(
            contains(scene.buffer(), &bar),
            "right segment background bar at width*16 - advance"
        );
        assert!(
            contains(scene.buffer(), &run),
            "right box-less run at width*16 - advance"
        );
    }

    /// A badge over the bar's right end owns the cells under it, so the right
    /// run ends where the badge starts while the hairline still runs the row.
    #[test]
    fn right_segments_anchor_at_the_given_width() {
        let right = [StatusSegment {
            text: "xy",
            fg: [1, 2, 3],
            bg: [4, 5, 6],
            bold: false,
        }];
        let status = StatusBar {
            left: &[],
            boxes: &[],
            right: &right,
            scale: 160,
            separator: [60, 66, 77],
            bg: [0, 0, 0],
        };
        let area = Rect::new(0, 0, 20, 1);
        let mut buf = Buffer::empty(area);
        let mut scene = ApcScene::new();

        status.draw_components_within(area, 8, &mut buf, &mut scene);

        // The hairline spans 20 * 16 = 320. The segments end at 8 * 16 = 128,
        // and advance("xy") = 20 starts the run at 108.
        let hairline = encode_bar(&BarCommand {
            x: 0,
            y: 0,
            width: 320,
            height: 1,
            color: [60, 66, 77],
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        });
        let run = encode_text_run(&TextRunCommand {
            col: 108,
            row: 0,
            scale: 160,
            color: [1, 2, 3],
            bg: None,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: "xy".to_owned(),
        });
        assert!(
            contains(scene.buffer(), &hairline),
            "the hairline spans the whole row"
        );
        assert!(
            contains(scene.buffer(), &run),
            "the right run ends at the segments width"
        );
    }

    /// The left run stops where the badge starts too, rather than at the row's
    /// end under the badge.
    #[test]
    fn the_left_run_stops_at_the_given_width() {
        let left = [StatusSegment {
            text: "ABCDEFGHIJKLMN",
            fg: [1, 2, 3],
            bg: [4, 5, 6],
            bold: false,
        }];
        let status = StatusBar {
            left: &left,
            boxes: &[],
            right: &[],
            scale: 160,
            separator: [60, 66, 77],
            bg: [0, 0, 0],
        };
        let area = Rect::new(0, 0, 20, 1);
        let mut buf = Buffer::empty(area);
        let mut scene = ApcScene::new();

        status.draw_components_within(area, 8, &mut buf, &mut scene);

        // 8 * 16 = 128 sixteenths fit 12 glyphs at 10 each, so the run is cut
        // there. The row's 320 holds all 14.
        let cut = encode_text_run(&TextRunCommand {
            col: 0,
            row: 0,
            scale: 160,
            color: [1, 2, 3],
            bg: None,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: "ABCDEFGHIJKL".to_owned(),
        });
        assert!(
            contains(scene.buffer(), &cut),
            "the left run is cut at the segments width"
        );
    }

    /// Paths and branch names grow without bound, so a left run outgrowing a
    /// narrow bar is ordinary. Past the edge it draws over the neighboring
    /// pane, not over its own right segments.
    #[test]
    fn the_left_run_stops_at_the_right_edge() {
        let left = [
            StatusSegment {
                text: "ab",
                fg: [1, 2, 3],
                bg: [4, 5, 6],
                bold: false,
            },
            StatusSegment {
                text: "LONGISH",
                fg: [7, 8, 9],
                bg: [10, 11, 12],
                bold: false,
            },
        ];
        let status = StatusBar {
            left: &left,
            boxes: &[],
            right: &[],
            scale: 160,
            separator: [60, 66, 77],
            bg: [0, 0, 0],
        };
        let area = Rect::new(0, 0, 3, 1);
        let mut buf = Buffer::empty(area);
        let mut scene = ApcScene::new();

        status.draw_components(area, &mut buf, &mut scene);

        // width*16 = 48; advance("ab") = 20 leaves 28 sixteenths, which fits
        // two more glyphs at 10 each. The whole of "LONGISH" advances 70.
        let fits = encode_text_run(&TextRunCommand {
            col: 0,
            row: 0,
            scale: 160,
            color: [1, 2, 3],
            bg: None,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: "ab".to_owned(),
        });
        let cut = encode_text_run(&TextRunCommand {
            col: 20,
            row: 0,
            scale: 160,
            color: [7, 8, 9],
            bg: None,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: "LO".to_owned(),
        });
        let cut_bar = encode_bar(&BarCommand {
            x: 20,
            y: 0,
            width: 20,
            height: 16,
            color: [10, 11, 12],
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        });
        let overruns = encode_text_run(&TextRunCommand {
            col: 20,
            row: 0,
            scale: 160,
            color: [7, 8, 9],
            bg: None,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: "LONGISH".to_owned(),
        });
        let overrun_bar = encode_bar(&BarCommand {
            x: 20,
            y: 0,
            width: 70,
            height: 16,
            color: [10, 11, 12],
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        });
        assert!(
            contains(scene.buffer(), &fits),
            "the segment that fits draws"
        );
        assert!(
            contains(scene.buffer(), &cut),
            "the overrunning segment keeps the glyphs that fit"
        );
        assert!(
            contains(scene.buffer(), &cut_bar),
            "and its background bar stops with them"
        );
        assert!(
            !contains(scene.buffer(), &overruns),
            "the segment past the edge emits no whole run"
        );
        assert!(
            !contains(scene.buffer(), &overrun_bar),
            "and no background bar"
        );
    }

    #[test]
    fn a_colliding_right_segment_is_dropped() {
        let left = [StatusSegment {
            text: "LEFT",
            fg: [1, 1, 1],
            bg: [2, 2, 2],
            bold: false,
        }];
        let right = [StatusSegment {
            text: "R",
            fg: [3, 3, 3],
            bg: [4, 4, 4],
            bold: false,
        }];
        let status = StatusBar {
            left: &left,
            boxes: &[],
            right: &right,
            scale: 160,
            separator: [60, 66, 77],
            bg: [0, 0, 0],
        };
        let area = Rect::new(0, 0, 3, 1);
        let mut buf = Buffer::empty(area);
        let mut scene = ApcScene::new();

        status.draw_components(area, &mut buf, &mut scene);

        // cursor after "LEFT" = 4 * 160 / 16 = 40; width*16 = 48; advance("R") = 10;
        // start = 38 < 40, so the right segment is skipped.
        let dropped_run = encode_text_run(&TextRunCommand {
            col: 38,
            row: 0,
            scale: 160,
            color: [3, 3, 3],
            bg: None,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: "R".to_owned(),
        });
        let dropped_bar = encode_bar(&BarCommand {
            x: 38,
            y: 0,
            width: 10,
            height: 16,
            color: [4, 4, 4],
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        });
        assert!(
            !contains(scene.buffer(), &dropped_run),
            "the colliding right segment emits no run"
        );
        assert!(
            !contains(scene.buffer(), &dropped_bar),
            "the colliding right segment emits no bar"
        );
    }

    #[test]
    fn the_top_hairline_separator_is_emitted() {
        let status = StatusBar {
            left: &[],
            boxes: &[],
            right: &[],
            scale: 160,
            separator: [60, 66, 77],
            bg: [0, 0, 0],
        };
        let area = Rect::new(0, 0, 20, 1);
        let mut buf = Buffer::empty(area);
        let mut scene = ApcScene::new();

        status.draw_components(area, &mut buf, &mut scene);

        let separator = encode_bar(&BarCommand {
            x: 0,
            y: 0,
            width: 320,
            height: 1,
            color: [60, 66, 77],
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        });
        assert!(
            contains(scene.buffer(), &separator),
            "top hairline separator bar frame"
        );
    }

    #[test]
    fn the_hairline_is_emitted_before_the_segments_that_cover_it() {
        let left = [StatusSegment {
            text: " NOR ",
            fg: [1, 2, 3],
            bg: [4, 5, 6],
            bold: false,
        }];
        let right = [StatusSegment {
            text: " 1:1 ",
            fg: [7, 8, 9],
            bg: [10, 11, 12],
            bold: false,
        }];
        let status = StatusBar {
            left: &left,
            boxes: &[],
            right: &right,
            scale: 160,
            separator: [60, 66, 77],
            bg: [0, 0, 0],
        };
        let area = Rect::new(0, 0, 20, 1);
        let mut buf = Buffer::empty(area);
        let mut scene = ApcScene::new();

        status.draw_components(area, &mut buf, &mut scene);

        let separator = encode_bar(&BarCommand {
            x: 0,
            y: 0,
            width: 320,
            height: 1,
            color: [60, 66, 77],
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        });
        // advance(" NOR ") = 5 * 160 / 16 = 50; right start = 320 - 50 = 270.
        let left_bar = encode_bar(&BarCommand {
            x: 0,
            y: 0,
            width: 50,
            height: 16,
            color: [4, 5, 6],
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        });
        let right_bar = encode_bar(&BarCommand {
            x: 270,
            y: 0,
            width: 50,
            height: 16,
            color: [10, 11, 12],
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        });

        let frames = scene.buffer();
        let separator_at = position(frames, &separator).expect("hairline emitted");
        let left_at = position(frames, &left_bar).expect("left segment bar emitted");
        let right_at = position(frames, &right_bar).expect("right segment bar emitted");

        assert!(
            separator_at < left_at,
            "the hairline precedes the left segment bar that covers it"
        );
        assert!(
            separator_at < right_at,
            "the hairline precedes the right segment bar that covers it"
        );
    }

    /// A bar whose segments all sit on its own background carries no visible
    /// boxes, so a covering bar per segment would show up only as gaps chewed
    /// out of the hairline over exactly the segment texts.
    #[test]
    fn a_segment_on_the_bar_background_emits_no_covering_bar() {
        let bar_bg = [30, 31, 32];
        let left = [StatusSegment {
            text: "ab",
            fg: [1, 2, 3],
            bg: bar_bg,
            bold: false,
        }];
        let right = [StatusSegment {
            text: "xy",
            fg: [7, 8, 9],
            bg: [10, 11, 12],
            bold: false,
        }];
        let status = StatusBar {
            left: &left,
            boxes: &[],
            right: &right,
            scale: 160,
            separator: [60, 66, 77],
            bg: bar_bg,
        };
        let area = Rect::new(0, 0, 20, 1);
        let mut buf = Buffer::empty(area);
        let mut scene = ApcScene::new();

        status.draw_components(area, &mut buf, &mut scene);

        // advance("ab") = advance("xy") = 20; right start = 320 - 20 = 300.
        let base_bar = encode_bar(&BarCommand {
            x: 0,
            y: 0,
            width: 20,
            height: 16,
            color: bar_bg,
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        });
        let base_run = encode_text_run(&TextRunCommand {
            col: 0,
            row: 0,
            scale: 160,
            color: [1, 2, 3],
            bg: None,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: "ab".to_owned(),
        });
        let separator = encode_bar(&BarCommand {
            x: 0,
            y: 0,
            width: 320,
            height: 1,
            color: [60, 66, 77],
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        });
        let distinct_bar = encode_bar(&BarCommand {
            x: 300,
            y: 0,
            width: 20,
            height: 16,
            color: [10, 11, 12],
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        });

        let frames = scene.buffer();
        assert!(
            !contains(frames, &base_bar),
            "a segment on the bar background emits no covering bar"
        );
        assert!(contains(frames, &base_run), "but still emits its text run");
        assert!(
            contains(frames, &separator),
            "so the hairline still reads across it"
        );
        assert!(
            contains(frames, &distinct_bar),
            "a distinct-background segment keeps covering the hairline"
        );
    }

    /// A box takes the fewest whole cells that hold its run and centers the run
    /// in them. Its panel breaks the hairline and comes before its run, and the
    /// left run packs on from the box's end. A bar too narrow for the box cuts
    /// it at the edge.
    #[test]
    fn a_box_holds_its_run_in_whole_cells() {
        let left = [
            StatusSegment {
                text: " NOR ",
                fg: [1, 2, 3],
                bg: [4, 5, 6],
                bold: false,
            },
            StatusSegment {
                text: "ab",
                fg: [7, 8, 9],
                bg: [0, 0, 0],
                bold: false,
            },
        ];
        let boxes = [SegmentBox {
            segments: 0..1,
            panels: vec![Panel::chip([4, 5, 6])],
            scale: None,
        }];
        let draw = |width: u16| {
            let status = StatusBar {
                left: &left,
                boxes: &boxes,
                right: &[],
                scale: 232,
                separator: [60, 66, 77],
                bg: [0, 0, 0],
            };
            let area = Rect::new(2, 3, width, 1);
            let mut buf = Buffer::empty(area);
            let mut scene = ApcScene::new();
            status.draw_components(area, &mut buf, &mut scene);
            scene.bytes().to_vec()
        };
        let hairline = |from: u16, to: u16| {
            encode_bar(&BarCommand {
                x: 32 + from as i16 * 16,
                y: 48,
                width: (to - from) * 16,
                height: 1,
                color: [60, 66, 77],
                occludes: false,
                hatch: None,
                radius: 0,
                corners: 0,
            })
        };
        let panel = |width: u16| {
            encode_panel(&PanelCommand {
                top: 3,
                left: 2,
                width,
                height: 1,
                style: BorderStyle::None_,
                border: [4, 5, 6],
                corner_radius: 4,
                fill: Some([4, 5, 6]),
                shadow: PanelShadow::None_,
                edges: Edge::symmetric(0, 1),
                corners: 0,
                fillets: 0,
                fillet_radius: 2,
                hatch: None,
                above_pools: false,
                backdrop: false,
                anchor: None,
            })
        };
        let run = |col: i16, text: &str, color: [u8; 3]| {
            encode_text_run(&TextRunCommand {
                col,
                row: 48,
                scale: 232,
                color,
                bg: None,
                bold: false,
                italic: false,
                follow: 0,
                anchor: None,
                text: text.to_owned(),
            })
        };

        // " NOR " advances 73 sixteenths at scale 232, so the box takes five
        // cells and its run sits (80 - 73) / 2 = 3 sixteenths in. The left run
        // goes on at the box's end, 32 + 80. Four cells hold the box's first
        // 61 sixteenths of text, four glyphs.
        assert_eq!(
            [draw(20), draw(4)],
            [
                [
                    hairline(5, 20),
                    panel(5),
                    run(35, " NOR ", [1, 2, 3]),
                    run(112, "ab", [7, 8, 9]),
                ]
                .concat(),
                [panel(4), run(35, " NOR", [1, 2, 3])].concat(),
            ],
        );
    }

    /// A box after a plain segment starts on the next whole cell and centers
    /// its whole run. A box with a panel breaks the hairline and draws no
    /// background bar for its segments.
    #[test]
    fn a_box_aligns_its_run() {
        let segment = |text, fg, bg| StatusSegment {
            text,
            fg,
            bg,
            bold: false,
        };
        let left = [
            segment("a", [1, 1, 1], [0, 0, 0]),
            segment("bc", [2, 2, 2], [9, 9, 9]),
            segment(".", [3, 3, 3], [9, 9, 9]),
            segment("d", [4, 4, 4], [9, 9, 9]),
        ];
        let boxes = [SegmentBox {
            segments: 1..4,
            panels: vec![Panel::chip([9, 9, 9])],
            scale: None,
        }];
        let status = StatusBar {
            left: &left,
            boxes: &boxes,
            right: &[],
            scale: 160,
            separator: [60, 66, 77],
            bg: [0, 0, 0],
        };
        let area = Rect::new(0, 0, 20, 1);
        let mut buf = Buffer::empty(area);
        let mut scene = ApcScene::new();
        status.draw_components(area, &mut buf, &mut scene);

        let run = |col: i16, text: &str, color: [u8; 3]| {
            encode_text_run(&TextRunCommand {
                col,
                row: 0,
                scale: 160,
                color,
                bg: None,
                bold: false,
                italic: false,
                follow: 0,
                anchor: None,
                text: text.to_owned(),
            })
        };
        let bar = |x: i16, y: i16, width: u16, height: u16, color: [u8; 3]| {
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
        };
        // "a" advances 10 sixteenths at scale 160, so the box starts on cell 1.
        // Its run advances 20 + 10 + 10 = 40, so it takes three cells and starts
        // 4 in: "bc" at 20, "." at 40, and "d" at 50.
        let panel = encode_panel(&PanelCommand {
            top: 0,
            left: 1,
            width: 3,
            height: 1,
            style: BorderStyle::None_,
            border: [9, 9, 9],
            corner_radius: 4,
            fill: Some([9, 9, 9]),
            shadow: PanelShadow::None_,
            edges: Edge::symmetric(0, 1),
            corners: 0,
            fillets: 0,
            fillet_radius: 2,
            hatch: None,
            above_pools: false,
            backdrop: false,
            anchor: None,
        });
        assert_eq!(
            scene.bytes(),
            [
                bar(0, 0, 16, 1, [60, 66, 77]),
                bar(64, 0, 256, 1, [60, 66, 77]),
                run(0, "a", [1, 1, 1]),
                panel,
                run(20, "bc", [2, 2, 2]),
                run(40, ".", [3, 3, 3]),
                run(50, "d", [4, 4, 4]),
            ]
            .concat(),
        );
    }

    /// A box that states its own scale sizes, centers, and draws its run at
    /// that scale, and the segment after the box keeps the bar's scale.
    #[test]
    fn a_box_draws_its_run_at_its_own_scale() {
        let segment = |text, bg| StatusSegment {
            text,
            fg: [1, 2, 3],
            bg,
            bold: false,
        };
        let left = [segment(" NOR ", [4, 5, 6]), segment("ab", [0, 0, 0])];
        let boxes = [SegmentBox {
            segments: 0..1,
            panels: vec![Panel::chip([4, 5, 6])],
            scale: Some(208),
        }];
        let status = StatusBar {
            left: &left,
            boxes: &boxes,
            right: &[],
            scale: 256,
            separator: [60, 66, 77],
            bg: [0, 0, 0],
        };
        let area = Rect::new(0, 0, 10, 1);
        let mut buf = Buffer::empty(area);
        let mut scene = ApcScene::new();
        status.draw_components(area, &mut buf, &mut scene);

        let mut panel = ApcScene::new();
        Panel::chip([4, 5, 6]).draw_components(Rect::new(0, 0, 5, 1), &mut panel);
        let hairline = encode_bar(&BarCommand {
            x: 80,
            y: 0,
            width: 80,
            height: 1,
            color: [60, 66, 77],
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        });
        let run = |col: i16, text: &str, scale: u16| {
            encode_text_run(&TextRunCommand {
                col,
                row: 0,
                scale,
                color: [1, 2, 3],
                bg: None,
                bold: false,
                italic: false,
                follow: 0,
                anchor: None,
                text: text.to_owned(),
            })
        };
        // " NOR " advances 65 sixteenths at 208, so the box takes cells 0..5
        // and its run sits (80 - 65) / 2 = 7 sixteenths in. "ab" packs at the
        // box's end at the bar's 256.
        assert_eq!(
            scene.bytes(),
            [
                hairline,
                panel.bytes().to_vec(),
                run(7, " NOR ", 208),
                run(80, "ab", 256),
            ]
            .concat(),
        );
    }

    /// The spans are the boxes the bar draws. A plain segment takes no span, a
    /// box rounds out to whole cells at any scale, and the bar's edge cuts the
    /// box it crosses and drops the boxes past it.
    #[test]
    fn box_spans_are_the_boxes_the_bar_draws() {
        let texts = ["ab", "cde", "fghij", "k"];
        let boxes = [(1..3, None), (3..4, None)];
        let spans = |scale: u16, width: u16| {
            box_spans(&texts, &boxes, scale, width)
                .into_iter()
                .map(|span| (span.start, span.end))
                .collect::<Vec<_>>()
        };

        // At 160 "ab" advances 20, "cde" and "fghij" 30 and 50, and "k" 10. At
        // 256 each glyph takes a cell.
        assert_eq!(
            [spans(160, 20), spans(256, 20), spans(160, 6), spans(160, 2)],
            [
                vec![(32, 112), (112, 128)],
                vec![(32, 160), (160, 176)],
                vec![(32, 96)],
                vec![],
            ],
        );
    }

    /// A box that states its own scale spans what its run takes at that scale,
    /// and the box after it starts where it ends.
    #[test]
    fn a_box_with_its_own_scale_spans_what_its_run_takes_at_that_scale() {
        assert_eq!(
            box_spans(
                &["ab", "cde", "k"],
                &[(1..2, Some(256)), (2..3, None)],
                160,
                20
            ),
            [32..80, 80..96],
            "ab advances 20, so the first box starts on cell 2 and takes three cells at 256, \
             and the second takes one cell at 160",
        );
    }
}
