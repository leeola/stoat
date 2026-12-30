use crate::{ApcScene, cells};
use ratatui::{buffer::Buffer, layout::Rect, widgets::StatefulWidget};
use std::ops::Range;
use stoatty_protocol::command::{self, TextRunCommand, TextRunsCommand};

/// A run of text drawn at a fractional scale, off the cell grid.
///
/// The run is drawn off the cell grid, so it can be smaller than the grid (a
/// gutter line number) yet still line up with full-size rows. [`Self::col`] and
/// [`Self::row`] are the anchor in **sixteenths of a cell** relative to the
/// render area's top-left; [`Self::scale`] is the glyph size in **256ths of the
/// cell size** (256 = grid size). The run advances as far as [`text_advance`]
/// measures its text and is vertically centered within its row. There is no
/// cell fallback: the run is inherently sub-cell.
///
/// `text` is borrowed so a caller can pass a slice of a reused buffer (a gutter
/// formats line numbers into a stack buffer) rather than own a string per frame.
pub struct TextRun<'a> {
    /// Left anchor in sixteenths, from the area's left. A negative value
    /// starts the run left of the area.
    pub col: i16,
    /// Row anchor in sixteenths, from the area's top. A negative value lifts
    /// the run above the area.
    pub row: i16,
    /// Glyph size in 256ths of the cell size.
    pub scale: u16,
    pub color: [u8; 3],
    /// Opaque background box the run composites over, or `None` to blend the
    /// glyphs directly over the surface behind the run with no backing box.
    pub bg: Option<[u8; 3]>,
    /// Whether the glyphs draw in the bold face. The run advances as far in
    /// either face.
    pub bold: bool,
    /// Whether the glyphs draw in the italic face. The run advances as far in
    /// either face.
    pub italic: bool,
    pub text: &'a str,
    /// Hand-drawn mark whose reveal this run fades in with, by its id, so a
    /// label appears as the mark it names draws itself. Zero draws the run at
    /// full alpha the moment it is declared.
    pub follow: u32,
    /// Pool this run rides, and that pool's top row, so the run glides with a
    /// scrolling pane. `None` leaves it fixed to the screen.
    pub anchor: Option<(u32, f32)>,
}

/// Sixteenths a run of `cells` cells advances at `scale`, the glyph size in
/// 256ths of a cell.
///
/// Every component that measures scaled text shares this one rounding, so a
/// gutter number, a status segment, and a popup line placed against each other
/// agree on where the run ends. Half a sixteenth rounds up, which is the nearer
/// of the two positions.
///
/// The product overflows a u16 long before the quotient does, so the widening
/// matters even for advances that comfortably fit the result. Takes the count
/// as a usize rather than a narrowed one, since a truncated count corrupts the
/// answer before any arithmetic runs.
pub fn advance_sixteenths(cells: usize, scale: u16) -> u16 {
    let total = (cells as u64)
        .saturating_mul(u64::from(scale))
        .saturating_add(8)
        / 16;
    total.min(u64::from(u16::MAX)) as u16
}

/// Sixteenths a run of `text` advances at `scale`, as [`advance_sixteenths`]
/// rounds them.
///
/// The terminal steps a run by the cells of each char, so a wide glyph counts
/// two and a combining mark none.
pub fn text_advance(text: &str, scale: u16) -> u16 {
    advance_sixteenths(command::text_run::run_cells(text), scale)
}

impl StatefulWidget for TextRun<'_> {
    type State = ApcScene;

    fn render(self, area: Rect, _buf: &mut Buffer, scene: &mut ApcScene) {
        let col = cells::to_sixteenths(area.x, self.col);
        let row = cells::to_sixteenths(area.y, self.row);

        command::encode_text_run_into(
            scene.buffer(),
            &TextRunCommand {
                col,
                row,
                scale: self.scale,
                color: self.color,
                bg: self.bg,
                bold: self.bold,
                italic: self.italic,
                follow: self.follow,
                anchor: self.anchor,
                text: self.text,
            },
        );
    }
}

/// Text runs gathered across a widget's rows, to go out as one `text_runs`
/// frame per style.
///
/// A gutter numbers every row with a run of its own, and a frame per number
/// spends most of its bytes on the head. The batch groups the runs pushed into
/// it by the fields they share, the scale, color, background, weight, slant,
/// follow, and anchor, and [`Self::flush`] writes each group as one frame. The groups go
/// out in the order their first runs arrived, so the draw order between styles
/// changes. Batch only runs that do not overlap one another.
///
/// A scene without the batch protocol, as [`ApcScene::set_batch_protocol`]
/// declares it, takes one `text_run` per run, in the same group order.
#[derive(Default)]
pub struct TextRunBatch {
    groups: Vec<RunGroup>,
    /// Every pushed run's text end to end. Each grouped run names its span.
    text: String,
}

/// The runs of one style in a [`TextRunBatch`], each at its position in
/// absolute sixteenths with its span of the batch's text.
struct RunGroup {
    style: RunStyle,
    runs: Vec<(i16, i16, Range<usize>)>,
}

/// The fields every run of one `text_runs` frame shares.
#[derive(Clone, Copy, PartialEq)]
struct RunStyle {
    scale: u16,
    color: [u8; 3],
    bg: Option<[u8; 3]>,
    bold: bool,
    italic: bool,
    follow: u32,
    anchor: Option<(u32, f32)>,
}

impl TextRunBatch {
    /// Add `run`, placed in `area` as the [`TextRun`] render places it.
    pub fn push(&mut self, area: Rect, run: TextRun<'_>) {
        let style = RunStyle {
            scale: run.scale,
            color: run.color,
            bg: run.bg,
            bold: run.bold,
            italic: run.italic,
            follow: run.follow,
            anchor: run.anchor,
        };
        let start = self.text.len();
        self.text.push_str(run.text);
        let entry = (
            cells::to_sixteenths(area.x, run.col),
            cells::to_sixteenths(area.y, run.row),
            start..self.text.len(),
        );

        match self.groups.iter_mut().find(|group| group.style == style) {
            Some(group) => group.runs.push(entry),
            None => self.groups.push(RunGroup {
                style,
                runs: vec![entry],
            }),
        }
    }

    /// Add `run` as [`Self::push`] does, or leave it out where it passes the
    /// left or the right edge of `area`.
    ///
    /// The terminal clips no run to its area, so a run that passes an edge
    /// draws over what stands beside the area. It is left out whole, since the
    /// first digits of a number alone read as another number.
    pub fn push_within(&mut self, area: Rect, run: TextRun<'_>) {
        let advance = text_advance(run.text, run.scale);
        if cells::within_sides(area, run.col, advance) {
            self.push(area, run);
        }
    }

    /// Write the gathered runs into `scene` and empty the batch.
    pub fn flush(&mut self, scene: &mut ApcScene) {
        let batches = scene.batches;
        let out = scene.buffer();
        for group in self.groups.drain(..) {
            let RunStyle {
                scale,
                color,
                bg,
                bold,
                italic,
                follow,
                anchor,
            } = group.style;
            if batches {
                let runs = group
                    .runs
                    .iter()
                    .map(|(col, row, span)| (*col, *row, &self.text[span.clone()]))
                    .collect();
                command::encode_text_runs_into(
                    out,
                    &TextRunsCommand {
                        scale,
                        color,
                        bg,
                        bold,
                        italic,
                        follow,
                        anchor,
                        runs,
                    },
                );
                continue;
            }

            for (col, row, span) in group.runs {
                command::encode_text_run_into(
                    out,
                    &TextRunCommand {
                        col,
                        row,
                        scale,
                        color,
                        bg,
                        bold,
                        italic,
                        follow,
                        anchor,
                        text: &self.text[span],
                    },
                );
            }
        }
        self.text.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::{TextRun, TextRunBatch, advance_sixteenths};
    use crate::ApcScene;
    use ratatui::{buffer::Buffer, layout::Rect, widgets::StatefulWidget};
    use stoatty_protocol::command::{
        Command, TextRunCommand, TextRunsCommand, decode_stream, encode_text_run,
    };

    #[test]
    fn emits_a_run_at_absolute_sixteenths() {
        let mut scene = ApcScene::new();
        let mut buf = Buffer::empty(Rect::new(0, 0, 80, 24));

        TextRun {
            col: 4,
            row: 0,
            scale: 160,
            color: [99, 109, 131],
            bg: Some([40, 44, 52]),
            text: "42",
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
        }
        .render(Rect::new(3, 5, 2, 1), &mut buf, &mut scene);

        let expected = encode_text_run(&TextRunCommand {
            col: 3 * 16 + 4,
            row: 5 * 16,
            scale: 160,
            color: [99, 109, 131],
            bg: Some([40, 44, 52]),
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: "42".to_owned(),
        });
        assert_eq!(scene.buffer().as_slice(), expected.as_slice());
    }

    /// A label names its weight, its slant, the mark it fades in with, and the
    /// pool it rides. None of them is area-relative, so they reach the wire as
    /// declared.
    #[test]
    fn a_weight_a_follow_and_an_anchor_reach_the_wire_as_declared() {
        let mut scene = ApcScene::new();
        let mut buf = Buffer::empty(Rect::new(0, 0, 80, 24));

        TextRun {
            col: 0,
            row: 0,
            scale: 256,
            color: [99, 109, 131],
            bg: None,
            text: "42",
            bold: true,
            italic: true,
            follow: 7,
            anchor: Some((3, 12.5)),
        }
        .render(Rect::new(1, 1, 2, 1), &mut buf, &mut scene);

        let expected = encode_text_run(&TextRunCommand {
            col: 16,
            row: 16,
            scale: 256,
            color: [99, 109, 131],
            bg: None,
            bold: true,
            italic: true,
            follow: 7,
            anchor: Some((3, 12.5)),
            text: "42".to_owned(),
        });
        assert_eq!(scene.buffer().as_slice(), expected.as_slice());
    }

    #[test]
    fn a_negative_anchor_overhangs_the_area() {
        let mut scene = ApcScene::new();
        let mut buf = Buffer::empty(Rect::new(0, 0, 80, 24));

        TextRun {
            col: -8,
            row: -16,
            scale: 160,
            color: [99, 109, 131],
            bg: Some([40, 44, 52]),
            text: "42",
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
        }
        .render(Rect::new(3, 5, 2, 1), &mut buf, &mut scene);

        let expected = encode_text_run(&TextRunCommand {
            col: 3 * 16 - 8,
            row: 5 * 16 - 16,
            scale: 160,
            color: [99, 109, 131],
            bg: Some([40, 44, 52]),
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: "42".to_owned(),
        });
        assert_eq!(
            scene.buffer().as_slice(),
            expected.as_slice(),
            "the run starts left of and above the area origin"
        );
    }

    /// The product overflows a u16 well before the quotient does, so a legal
    /// advance is the interesting case, not a saturating one.
    #[test]
    fn a_long_run_advances_without_overflowing_the_product() {
        assert_eq!(
            advance_sixteenths(410, 160),
            4100,
            "65600 before the divide"
        );
        assert_eq!(
            advance_sixteenths(usize::MAX, 256),
            u16::MAX,
            "and saturates"
        );
    }

    #[test]
    fn half_a_sixteenth_rounds_up() {
        assert_eq!(advance_sixteenths(1, 218), 14, "218/16 is 13.625");
        assert_eq!(advance_sixteenths(1, 8), 1, "exactly half rounds up");
        assert_eq!(advance_sixteenths(1, 7), 0, "just under half rounds down");
    }

    /// A batch sends one `text_runs` frame per style, in the order each style
    /// first arrived, and a host without the batch protocol one `text_run` per
    /// run in that order. Each run sits where its own render puts it. A weight
    /// is part of the style, so a bold run in a color the batch holds goes out
    /// in a group of its own.
    #[test]
    fn a_batch_groups_its_runs_by_style() {
        let (grey, gold) = ([1, 1, 1], [9, 9, 0]);
        let flushed = |batches: bool| {
            let mut scene = ApcScene::new();
            scene.set_batch_protocol(batches);
            let mut batch = TextRunBatch::default();
            for (row, color, bold, text) in [
                (0, grey, false, "1"),
                (16, gold, false, "2"),
                (32, grey, false, "3"),
                (48, grey, true, "4"),
            ] {
                let run = TextRun {
                    col: 0,
                    row,
                    scale: 160,
                    color,
                    bg: None,
                    text,
                    bold,
                    italic: false,
                    follow: 0,
                    anchor: None,
                };
                batch.push(Rect::new(2, 1, 4, 4), run);
            }
            batch.flush(&mut scene);
            decode_stream(scene.buffer())
        };
        let batch_of = |color, bold, runs: &[(i16, &str)]| {
            Command::TextRuns(TextRunsCommand {
                scale: 160,
                color,
                bg: None,
                bold,
                italic: false,
                follow: 0,
                anchor: None,
                runs: runs
                    .iter()
                    .map(|&(row, text)| (32, row, text.to_owned()))
                    .collect(),
            })
        };
        let single = |row, color, bold, text: &str| {
            [
                Command::TextRun(TextRunCommand {
                    col: 32,
                    row,
                    scale: 160,
                    color,
                    bg: None,
                    bold,
                    italic: false,
                    follow: 0,
                    anchor: None,
                    text: text.to_owned(),
                }),
                Command::TextRunEnd,
            ]
        };

        assert_eq!(
            flushed(true),
            [
                batch_of(grey, false, &[(16, "1"), (48, "3")]),
                batch_of(gold, false, &[(32, "2")]),
                batch_of(grey, true, &[(64, "4")]),
            ],
        );
        assert_eq!(
            flushed(false),
            [
                single(16, grey, false, "1"),
                single(48, grey, false, "3"),
                single(32, gold, false, "2"),
                single(64, grey, true, "4"),
            ]
            .concat(),
        );
    }

    /// A run that passes a side of its area is left out whole, and one that
    /// ends at the side sits where a push puts it.
    #[test]
    fn a_run_past_a_side_of_its_area_is_left_out() {
        let mut scene = ApcScene::new();
        scene.set_batch_protocol(true);
        let mut batch = TextRunBatch::default();
        for (col, text) in [(-1, "10"), (0, "20"), (16, "30"), (17, "40")] {
            let run = TextRun {
                col,
                row: 0,
                scale: 128,
                color: [1, 1, 1],
                bg: None,
                text,
                bold: false,
                italic: false,
                follow: 0,
                anchor: None,
            };
            batch.push_within(Rect::new(3, 5, 2, 1), run);
        }
        batch.flush(&mut scene);

        assert_eq!(
            decode_stream(scene.buffer()),
            [Command::TextRuns(TextRunsCommand {
                scale: 128,
                color: [1, 1, 1],
                bg: None,
                bold: false,
                italic: false,
                follow: 0,
                anchor: None,
                runs: vec![(48, 80, "20".to_owned()), (64, 80, "30".to_owned())],
            })],
        );
    }

    /// A slant is part of the style, so an italic run in a style the batch
    /// holds goes out in a group of its own, as a frame per group and as a
    /// frame per run.
    #[test]
    fn a_batch_groups_its_italic_runs_apart() {
        let flushed = |batches: bool| {
            let mut scene = ApcScene::new();
            scene.set_batch_protocol(batches);
            let mut batch = TextRunBatch::default();
            for (row, italic, text) in [(0, false, "a"), (16, true, "b"), (32, false, "c")] {
                let run = TextRun {
                    col: 0,
                    row,
                    scale: 160,
                    color: [1, 1, 1],
                    bg: None,
                    text,
                    bold: false,
                    italic,
                    follow: 0,
                    anchor: None,
                };
                batch.push(Rect::new(0, 0, 4, 4), run);
            }
            batch.flush(&mut scene);
            decode_stream(scene.buffer())
                .into_iter()
                .filter_map(|command| match command {
                    Command::TextRuns(group) => Some((
                        group.italic,
                        group.runs.into_iter().map(|(_, _, text)| text).collect(),
                    )),
                    Command::TextRun(run) => Some((run.italic, vec![run.text])),
                    _ => None,
                })
                .collect::<Vec<(bool, Vec<String>)>>()
        };
        let texts = |texts: &[&str]| texts.iter().map(|&text| text.to_owned()).collect();

        assert_eq!(
            [flushed(true), flushed(false)],
            [
                vec![(false, texts(&["a", "c"])), (true, texts(&["b"]))],
                vec![
                    (false, texts(&["a"])),
                    (false, texts(&["c"])),
                    (true, texts(&["b"])),
                ],
            ],
        );
    }
}
