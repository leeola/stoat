//! The text-run command draws a run of text off the cell grid at a fractional
//! scale.
//!
//! Its glyphs stream between the open and close markers, as a popover's content
//! does. The run can be smaller than the grid yet still line up with full-size
//! rows, which is how a gutter draws small line numbers.

use crate::{frame, plain};
use std::{
    io::{self, Write},
    iter,
};
use unicode_width::UnicodeWidthChar;

/// The bit of a run's flags byte that draws its glyphs in the bold face.
const BOLD: u8 = 1;

/// The bit of a run's flags byte that draws its glyphs in the italic face.
const ITALIC: u8 = 2;

/// Bytes a `text_run` head takes, which hold the position, the scale, the
/// colors, the sketch the run follows, its anchor, and the flags byte.
const TEXT_RUN_HEAD: usize = 27;

/// Draw a run of text at a fractional scale, vertically centered on a cell row.
///
/// A non-cell component primitive: the run is drawn off the cell grid, so it can
/// be smaller than the grid (a gutter line number) yet still line up with
/// full-size rows. `col` and `row` are the anchor in **sixteenths of a cell**
/// (16 = one cell), so the run can sit at a fractional position; `scale` is the
/// glyph size in **256ths of the cell size** (256 = grid size), so it can be
/// fractional. The run advances one scaled cell width for each cell of its
/// text, as [`run_cells`] counts them, and is vertically centered within the
/// target row.
///
/// `bg`, when `Some`, is an opaque background box the renderer paints across the
/// run's full width (spaces included) before the glyphs alpha-blend over it, so
/// it need not match whatever lies beneath. `None` draws the glyphs with no
/// backing box, blending them directly over the surface behind the run.
///
/// The text is generic over its container so an emitter formatting a run every
/// frame can hand a borrowed slice, while a decoded command owns its copy. It
/// defaults to the owned form, so a holder that is not encoding writes the type
/// with no parameter. A scope encoder takes its text from a closure instead and
/// reads only the head fields, so `TextRunCommand<()>` names a head with no
/// text of its own.
// `Eq` is absent because the anchor carries a fractional row offset and
// `f32` is only `PartialEq`. Nothing keys a collection on a run.
#[derive(Clone, PartialEq, Debug)]
pub struct TextRunCommand<S = String> {
    pub col: i16,
    pub row: i16,
    pub scale: u16,
    pub color: [u8; 3],
    pub bg: Option<[u8; 3]>,
    /// Whether the glyphs draw in the bold face, the face a cell's bold
    /// attribute draws in. The run advances as far in either face.
    pub bold: bool,
    /// Whether the glyphs draw in the italic face, the face a cell's italic
    /// attribute draws in. A terminal before [`crate::ITALIC_RUN_PROTOCOL`]
    /// draws the run upright.
    pub italic: bool,
    /// Sketch whose reveal and opacity this run takes, so a label appears as
    /// the box it sits in draws itself and recedes with it as it dims. Zero
    /// fades the run in on its own and leaves it at full strength.
    pub follow: u32,
    /// Pool this run rides, and the pool's top row, so the run glides with a
    /// scrolling pane the way a panel does. `None` leaves it screen-fixed.
    pub anchor: Option<(u32, f32)>,
    pub text: S,
}

/// Encode a [`TextRunCommand`] as a full `Gstoatty;text_run` frame for an
/// emitter.
///
/// The position, scale, colors, the sketch this run follows, its optional
/// anchor, and a flags byte ride in a fixed head on the open marker. The run
/// text streams between the markers.
pub fn encode_text_run<S: AsRef<str>>(command: &TextRunCommand<S>) -> Vec<u8> {
    let mut out = Vec::new();
    encode_text_run_into(&mut out, command);
    out
}

/// Append a `Gstoatty;text_run` frame to `out` without allocating.
///
/// Append a `Gstoatty;text_run` open marker, its streamed `text`, and a
/// `Gstoatty;text_run_end` close marker to `out`.
///
/// The fixed head fields ride in the open marker's single argument; `text`
/// streams as the raw bytes between the two markers, so it is not bounded by the
/// per-frame size cap. The text's container is generic, so an emitter passes a
/// slice of a reused buffer (a gutter formats line numbers into a stack buffer)
/// rather than building an owned [`String`] per frame.
///
/// The text goes out as plain text whatever it holds. Riding outside the APC
/// wrapper frees it from the size cap and also makes it indistinguishable from
/// terminal control bytes, so the terminal cuts the capture at the first `ESC`
/// and keeps only what came before. Each control char goes out as its picture
/// instead, a C0 control or DEL as its Control Pictures glyph and a C1 control
/// as U+FFFD, the way a cell draws one. One char stands for one, so the run
/// advances as far as [`run_cells`] counts for the text as given. An emitter
/// that wants a styled run sets `color` and `bg`, since an escape sequence in
/// the text draws as pictures.
pub fn encode_text_run_into<S: AsRef<str>>(out: &mut Vec<u8>, command: &TextRunCommand<S>) {
    let text = command.text.as_ref();
    encode_text_run_scope(out, command, |out| out.extend_from_slice(text.as_bytes()));
}

/// Append a whole text run to `out`, being the open marker, whatever `text`
/// writes, then the close marker.
///
/// The streaming form of [`encode_text_run_into`], for a caller that formats
/// its text into the output buffer rather than holding it as one string. Both
/// emit the same bytes and neither has a way to leave the close marker out,
/// which matters because an unclosed run keeps capturing until the next marker
/// and swallows whatever the emitter writes next.
///
/// Only `command`'s head fields are read, so its text container is
/// unconstrained. Write `TextRunCommand<()>` with `text: ()` to say the closure
/// supplies the text.
///
/// What `text` writes goes out as plain text too, each control char as its
/// picture and any bytes that are not UTF-8 as U+FFFD, so the closure cannot
/// cut the capture either. A text with neither goes out as written. One that
/// holds one costs a copy of the text, which the encoder rewrites.
pub fn encode_text_run_scope<S>(
    out: &mut Vec<u8>,
    command: &TextRunCommand<S>,
    text: impl FnOnce(&mut Vec<u8>),
) {
    frame::begin(out, "text_run");
    frame::push_arg(out, |w| {
        w.write_all(&command.col.to_be_bytes())?;
        w.write_all(&command.row.to_be_bytes())?;
        w.write_all(&command.scale.to_be_bytes())?;
        w.write_all(&command.color)?;
        w.write_all(&command.bg.unwrap_or([0, 0, 0]))?;
        w.write_all(&[command.bg.is_some() as u8])?;
        w.write_all(&command.follow.to_be_bytes())?;
        w.write_all(&[command.anchor.is_some() as u8])?;
        let (host, top_rows) = command.anchor.unwrap_or((0, 0.0));
        w.write_all(&host.to_be_bytes())?;
        w.write_all(&top_rows.to_be_bytes())?;
        w.write_all(&[flags(command.bold, command.italic)])
    });
    frame::end(out);
    let start = out.len();
    text(out);
    plain::picture_tail(out, start, None);
    encode_text_run_end_into(out);
}

/// The cells that a run of `text` advances by, before its scale.
///
/// The terminal places the chars of a run by this count and an emitter measures
/// the run by it, so what an emitter puts behind a run stands clear of the
/// run's last glyph.
///
/// See also:
/// - [`char_cells`] for what each char adds.
pub fn run_cells(text: &str) -> usize {
    text.chars().map(char_cells).sum()
}

/// The clusters of a run of `text`, each a char with the marks over it, with
/// the cells of the run before it.
///
/// A mark that starts the text is a cluster of its own, since the char it draws
/// over stands in the run before.
pub fn run_clusters(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut rest = text;
    let mut cells = 0;
    iter::from_fn(move || {
        let mut chars = rest.char_indices();
        chars.next()?;
        let end = chars
            .find(|&(_, ch)| char_cells(ch) > 0)
            .map_or(rest.len(), |(at, _)| at);

        let (cluster, tail) = rest.split_at(end);
        rest = tail;
        let cell = cells;
        cells += run_cells(cluster);
        Some((cell, cluster))
    })
}

/// The cells that `ch` takes in a run, which are the cells that it takes in the
/// text grid.
///
/// An East Asian wide char takes two. A combining mark, a joiner, and a
/// variation selector take none, since each changes the char that it follows.
/// A control char takes the one cell of the picture it streams as.
pub fn char_cells(ch: char) -> usize {
    plain::picture(ch).width().unwrap_or(0)
}

/// The flags byte of a run, or of a batch's shared style, with the bit of each
/// face that `bold` and `italic` ask for.
fn flags(bold: bool, italic: bool) -> u8 {
    let mut flags = 0;
    if bold {
        flags |= BOLD;
    }
    if italic {
        flags |= ITALIC;
    }
    flags
}

/// Encode a [`Command::TextRunEnd`] as a full `Gstoatty;text_run_end`
/// close-marker frame.
///
/// The frame carries no arguments; receiving it commits the text streamed since
/// the matching [`Command::TextRun`] into the run's `text`.
pub fn encode_text_run_end() -> Vec<u8> {
    let mut out = Vec::new();
    encode_text_run_end_into(&mut out);
    out
}

/// Append an argument-less `Gstoatty;text_run_end` close-marker frame to `out`.
pub fn encode_text_run_end_into(out: &mut Vec<u8>) {
    frame::begin(out, "text_run_end");
    frame::end(out);
}

/// Decode a `Gstoatty;text_run` open marker's head, or `None` for a head short
/// of [`TEXT_RUN_HEAD`] bytes. The `text` streams as the bytes after this frame
/// and is captured by the terminal between the open marker and
/// [`Command::TextRunEnd`], so it is empty here.
pub(super) fn decode_text_run(args: &[Vec<u8>]) -> Option<TextRunCommand> {
    let arg: &[u8; TEXT_RUN_HEAD] = args.first()?.get(..TEXT_RUN_HEAD)?.try_into().ok()?;

    Some(TextRunCommand {
        col: i16::from_be_bytes([arg[0], arg[1]]),
        row: i16::from_be_bytes([arg[2], arg[3]]),
        scale: u16::from_be_bytes([arg[4], arg[5]]),
        color: [arg[6], arg[7], arg[8]],
        bg: (arg[12] != 0).then_some([arg[9], arg[10], arg[11]]),
        bold: arg[26] & BOLD != 0,
        italic: arg[26] & ITALIC != 0,
        follow: u32::from_be_bytes([arg[13], arg[14], arg[15], arg[16]]),
        anchor: (arg[17] != 0).then(|| {
            (
                u32::from_be_bytes([arg[18], arg[19], arg[20], arg[21]]),
                f32::from_be_bytes([arg[22], arg[23], arg[24], arg[25]]),
            )
        }),
        text: String::new(),
    })
}

/// Draw several text runs that share one scale, color, background, follow,
/// and anchor, in one frame.
///
/// A gutter numbers each row with a run of its own, and a frame per number
/// spends most of its bytes on the head rather than the digits. Each entry of
/// [`Self::runs`] is one run's `col`, `row`, and text, and the fields the runs
/// share are written once. A terminal stores each entry as the
/// [`TextRunCommand`] it stands for, in order, so a batch draws what its runs
/// draw as separate frames.
///
/// The texts ride inside the frame's argument rather than streaming after it,
/// so the frame cap bounds them, and [`encode_text_runs_into`] splits a batch
/// past it. The text is generic over its container for the same reason
/// [`TextRunCommand`]'s is.
#[derive(Clone, PartialEq, Debug)]
pub struct TextRunsCommand<S = String> {
    pub scale: u16,
    pub color: [u8; 3],
    pub bg: Option<[u8; 3]>,
    /// Whether every run of the batch draws in the bold face, as
    /// [`TextRunCommand::bold`] draws one.
    pub bold: bool,
    /// Whether every run of the batch draws in the italic face, as
    /// [`TextRunCommand::italic`] draws one.
    pub italic: bool,
    pub follow: u32,
    pub anchor: Option<(u32, f32)>,
    pub runs: Vec<(i16, i16, S)>,
}

/// Bytes a `text_runs` argument spends ahead of its runs, the shared fields, a
/// flags byte, and the run count.
const TEXT_RUNS_HEAD: usize = 25;

/// Bytes a run spends ahead of its text, its column, row, and text length.
const TEXT_RUNS_ENTRY: usize = 6;

/// Encode a [`TextRunsCommand`] as `Gstoatty;text_runs` frames for an emitter.
pub fn encode_text_runs<S: AsRef<str>>(command: &TextRunsCommand<S>) -> Vec<u8> {
    let mut out = Vec::new();
    encode_text_runs_into(&mut out, command);
    out
}

/// Append the `Gstoatty;text_runs` frames for `command` to `out`.
///
/// The terminal drops a payload past [`frame::MAX_APC_PAYLOAD`] whole, so a
/// batch whose runs overrun it is split across as many frames as it takes, each
/// carrying the shared fields. Applied in order, the frames store the runs one
/// frame stores. A batch with no runs emits nothing, and a run whose text
/// alone overruns the cap goes out in a frame of its own, which the terminal
/// drops.
///
/// Each control char of a run's text goes out as its picture, as
/// [`encode_text_run_into`] writes one, so a run draws the same in a batch as
/// on its own.
pub fn encode_text_runs_into<S: AsRef<str>>(out: &mut Vec<u8>, command: &TextRunsCommand<S>) {
    let mut rest = &command.runs[..];
    while !rest.is_empty() {
        let take = frame::fitting(rest, frame::MAX_RAW_ARG - TEXT_RUNS_HEAD, |(_, _, text)| {
            TEXT_RUNS_ENTRY + pictured_len(text.as_ref())
        });
        let (runs, tail) = rest.split_at(take);
        rest = tail;

        frame::begin(out, "text_runs");
        frame::push_arg(out, |w| {
            w.write_all(&command.scale.to_be_bytes())?;
            w.write_all(&command.color)?;
            w.write_all(&command.bg.unwrap_or([0, 0, 0]))?;
            w.write_all(&[command.bg.is_some() as u8])?;
            w.write_all(&command.follow.to_be_bytes())?;
            w.write_all(&[command.anchor.is_some() as u8])?;
            let (host, top_rows) = command.anchor.unwrap_or((0, 0.0));
            w.write_all(&host.to_be_bytes())?;
            w.write_all(&top_rows.to_be_bytes())?;
            w.write_all(&[flags(command.bold, command.italic)])?;
            w.write_all(&(runs.len() as u16).to_be_bytes())?;
            for (col, row, text) in runs {
                let text = text.as_ref();
                w.write_all(&col.to_be_bytes())?;
                w.write_all(&row.to_be_bytes())?;
                w.write_all(&(pictured_len(text) as u16).to_be_bytes())?;
                write_pictured(w, text)?;
            }
            Ok(())
        });
        frame::end(out);
    }
}

/// The bytes `text` takes once [`write_pictured`] writes it.
fn pictured_len(text: &str) -> usize {
    let growth: usize = text
        .chars()
        .filter(|c| c.is_control())
        .map(|c| plain::picture(c).len_utf8() - c.len_utf8())
        .sum();
    text.len() + growth
}

/// Write `text` into `w` with each control char as its picture.
fn write_pictured(w: &mut dyn Write, text: &str) -> io::Result<()> {
    let bytes = text.as_bytes();
    let mut clean = 0;
    for (at, c) in text.char_indices().filter(|(_, c)| c.is_control()) {
        w.write_all(&bytes[clean..at])?;
        w.write_all(plain::picture(c).encode_utf8(&mut [0; 4]).as_bytes())?;
        clean = at + c.len_utf8();
    }
    w.write_all(&bytes[clean..])
}

/// Decode a `Gstoatty;text_runs` frame, or `None` when its runs do not fill the
/// argument exactly.
pub(super) fn decode_text_runs(args: &[Vec<u8>]) -> Option<TextRunsCommand> {
    let arg = args.first()?;
    let head: &[u8; TEXT_RUNS_HEAD] = arg.get(..TEXT_RUNS_HEAD)?.try_into().ok()?;
    let count = u16::from_be_bytes([head[23], head[24]]);

    // Grown by push rather than pre-allocated, so an inflated count forces no
    // huge allocation before the run bytes prove short.
    let mut runs = Vec::new();
    let mut cursor = TEXT_RUNS_HEAD;
    for _ in 0..count {
        let fixed = arg.get(cursor..cursor + TEXT_RUNS_ENTRY)?;
        let start = cursor + TEXT_RUNS_ENTRY;
        let end = start + usize::from(u16::from_be_bytes([fixed[4], fixed[5]]));
        runs.push((
            i16::from_be_bytes([fixed[0], fixed[1]]),
            i16::from_be_bytes([fixed[2], fixed[3]]),
            String::from_utf8_lossy(arg.get(start..end)?).into_owned(),
        ));
        cursor = end;
    }
    if cursor != arg.len() {
        return None;
    }

    Some(TextRunsCommand {
        scale: u16::from_be_bytes([head[0], head[1]]),
        color: [head[2], head[3], head[4]],
        bg: (head[8] != 0).then_some([head[5], head[6], head[7]]),
        bold: head[22] & BOLD != 0,
        italic: head[22] & ITALIC != 0,
        follow: u32::from_be_bytes([head[9], head[10], head[11], head[12]]),
        anchor: (head[13] != 0).then(|| {
            (
                u32::from_be_bytes([head[14], head[15], head[16], head[17]]),
                f32::from_be_bytes([head[18], head[19], head[20], head[21]]),
            )
        }),
        runs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{Command, decode, decode_stream};

    /// A bold run that follows a sketch and rides a pool has to survive the
    /// wire, since those are what put a label on a mark that glides with its
    /// pane.
    #[test]
    fn a_bold_following_anchored_run_round_trips() {
        let command = TextRunCommand {
            col: -3,
            row: 8,
            scale: 160,
            color: [1, 2, 3],
            bg: Some([4, 5, 6]),
            bold: true,
            italic: false,
            follow: 42,
            anchor: Some((7, 2.5)),
            text: "label".to_string(),
        };

        // The whole run is three frames, so it decodes as a stream rather
        // than as one, which also stitches the text back onto the head.
        assert_eq!(
            decode_stream(&encode_text_run(&command)),
            vec![Command::TextRun(command), Command::TextRunEnd],
        );
    }

    /// A control char streams as its picture, since a raw `ESC` would cut the
    /// terminal's capture short. A run is one line, so its line feed does too.
    #[test]
    fn a_control_char_in_a_run_streams_as_its_picture() {
        assert_eq!(
            decode_stream(&encode_text_run(&run_of(
                "a\u{1b}b\u{7}c\u{7f}d\u{9b}e\nf".to_string()
            ))),
            vec![
                Command::TextRun(run_of(
                    "a\u{241b}b\u{2407}c\u{2421}d\u{fffd}e\u{240a}f".to_string()
                )),
                Command::TextRunEnd,
            ],
            "each control char should stream as its picture",
        );
    }

    /// A run takes the cells of its text in the text grid. The marks, the
    /// joiner and the selector add none, and a control char counts as the
    /// picture it streams as.
    #[test]
    fn a_run_takes_the_cells_of_its_chars() {
        let cells = [
            "",
            "ab",
            "a\u{65e5}b",
            "e\u{301}\u{323}",
            "\u{2764}\u{fe0f}\u{200d}",
            "\u{1b}\u{7f}\u{9b}\n",
        ]
        .map(run_cells);
        assert_eq!(cells, [0, 2, 4, 1, 1, 4]);
    }

    /// The text a streaming closure writes goes out as plain as a string's, a
    /// byte that is not UTF-8 included.
    #[test]
    fn a_streamed_control_char_goes_out_as_its_picture() {
        let mut streamed = Vec::new();
        encode_text_run_scope(&mut streamed, &run_of(()), |out| {
            out.extend_from_slice(b"a\x1bb\xffc")
        });

        assert_eq!(
            streamed,
            encode_text_run(&run_of("a\u{241b}b\u{fffd}c")),
            "the closure's text should go out as the pictured string does",
        );
    }

    /// A run of `text` at the grid's origin and size, for the tests of what
    /// its text goes out as.
    fn run_of<S>(text: S) -> TextRunCommand<S> {
        TextRunCommand {
            col: 0,
            row: 0,
            scale: 256,
            color: [1, 2, 3],
            bg: None,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text,
        }
    }

    /// The head is fixed, so a head that stops short of its flags byte decodes
    /// to nothing, as the heads of older builds stop after the background, its
    /// presence byte, the sketch, or the anchor.
    #[test]
    fn a_head_short_of_its_flags_byte_is_dropped() {
        assert_eq!(
            [12, 13, 17, 26, 27].map(|len| decode_text_run(&[vec![0; len]]).is_some()),
            [false, false, false, false, true],
        );
    }

    /// An anchor is written whether or not it is set, so the presence byte is
    /// the only thing separating a screen-fixed run from one riding pool zero
    /// at row zero.
    #[test]
    fn an_absent_anchor_stays_absent() {
        let command = TextRunCommand {
            col: 0,
            row: 0,
            scale: 256,
            color: [0, 0, 0],
            bg: None,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: String::new(),
        };

        let decoded = decode_stream(&encode_text_run(&command));
        let [Command::TextRun(run), Command::TextRunEnd] = decoded.as_slice() else {
            panic!("a run decodes as its open and close markers, got {decoded:?}");
        };
        assert_eq!(run.anchor, None);
    }

    #[test]
    fn text_run_end_round_trips() {
        // The text_run head and its streamed text round-trip at the terminal
        // layer (the text streams between the open and text_run_end markers, so a
        // single-frame decode cannot recover it); see the tty_term text_run
        // tests. Here we cover the close marker.
        assert_eq!(decode(&encode_text_run_end()), Some(Command::TextRunEnd));
    }

    #[test]
    fn rejects_wrong_length_text_run_payload() {
        // The first arg here decodes to 3 bytes, short of a text run's head.
        assert!(decode(b"Gstoatty;text_run;YWJj").is_none());
    }

    /// An italic run and an italic batch keep the italic bit across the wire,
    /// apart from the bold bit, which both leave clear.
    #[test]
    fn an_italic_run_and_an_italic_batch_round_trip() {
        let run = TextRunCommand {
            col: 1,
            row: 2,
            scale: 192,
            color: [1, 2, 3],
            bg: None,
            bold: false,
            italic: true,
            follow: 0,
            anchor: None,
            text: "uncommitted".to_string(),
        };
        let runs = TextRunsCommand {
            bold: false,
            italic: true,
            ..batch(vec![(0, 0, "a".into())])
        };
        assert_eq!(
            [
                decode_stream(&encode_text_run(&run)),
                decode_stream(&encode_text_runs(&runs)),
            ],
            [
                vec![Command::TextRun(run), Command::TextRunEnd],
                vec![Command::TextRuns(runs)],
            ],
        );
    }

    /// A flags byte with the bold bit alone, as every emitter before the
    /// italic bit wrote it, reads as an upright bold run.
    #[test]
    fn a_bold_only_flags_byte_decodes_upright() {
        let mut head = vec![0; TEXT_RUN_HEAD];
        head[TEXT_RUN_HEAD - 1] = BOLD;
        let run = decode_text_run(&[head]).expect("a whole head decodes");
        assert_eq!((run.bold, run.italic), (true, false));
    }

    fn batch(runs: Vec<(i16, i16, String)>) -> TextRunsCommand {
        TextRunsCommand {
            scale: 160,
            color: [1, 2, 3],
            bg: Some([4, 5, 6]),
            bold: true,
            italic: false,
            follow: 9,
            anchor: Some((7, 2.5)),
            runs,
        }
    }

    /// A batch carries each run's position and text, and the shared fields
    /// once, and comes back whole. An empty batch sends nothing.
    #[test]
    fn a_text_runs_batch_round_trips() {
        let runs = batch(vec![
            (0, 0, "1".into()),
            (-2, 16, "42".into()),
            (5, 32, "".into()),
        ]);
        assert_eq!(
            decode_stream(&encode_text_runs(&runs)),
            vec![Command::TextRuns(runs)],
        );
        assert_eq!(encode_text_runs(&batch(Vec::new())), Vec::<u8>::new());
    }

    /// A batch past the frame cap goes out as several frames, each under the
    /// cap and each with the shared fields, which together carry every run in
    /// order.
    #[test]
    fn a_text_runs_batch_past_the_cap_splits_across_frames() {
        let runs = batch((0..9000).map(|i| (i, 0, i.to_string())).collect());
        let encoded = encode_text_runs(&runs);

        let payloads = payload_lens(&encoded);
        assert!(
            payloads.len() > 1 && payloads.iter().all(|&len| len <= frame::MAX_APC_PAYLOAD),
            "several frames under the cap, got {payloads:?}",
        );

        let frames: Vec<TextRunsCommand> = decode_stream(&encoded)
            .into_iter()
            .map(|command| match command {
                Command::TextRuns(frame) => frame,
                other => panic!("a text_runs frame, got {other:?}"),
            })
            .collect();
        assert_eq!(
            frames
                .iter()
                .flat_map(|frame| frame.runs.clone())
                .collect::<Vec<_>>(),
            runs.runs,
        );
        assert!(
            frames
                .iter()
                .all(|frame| batch(frame.runs.clone()) == *frame),
            "every frame carries the shared fields",
        );
    }

    /// A batched run's control char goes out as its picture, so a run draws
    /// the same in a batch as on its own.
    #[test]
    fn a_control_char_in_a_batched_run_goes_out_as_its_picture() {
        let encoded = encode_text_runs(&batch(vec![
            (0, 0, "a\u{1b}b".to_string()),
            (16, 0, "\u{85}".to_string()),
        ]));

        assert_eq!(
            decode_stream(&encoded),
            vec![Command::TextRuns(batch(vec![
                (0, 0, "a\u{241b}b".to_string()),
                (16, 0, "\u{fffd}".to_string()),
            ]))],
            "each control char should go out as its picture",
        );
    }

    /// A batch splits by what its texts take once pictured, so control chars
    /// whose raw bytes would fit one frame still split under the cap.
    #[test]
    fn a_batch_of_control_chars_splits_by_their_pictures() {
        let runs = batch((0..3000).map(|i| (i, 0, "\u{1b}".repeat(10))).collect());
        let payloads = payload_lens(&encode_text_runs(&runs));

        assert_eq!(
            (
                payloads.len(),
                payloads.iter().all(|&len| len <= frame::MAX_APC_PAYLOAD)
            ),
            (3, true),
            "the batch should split into three frames under the cap",
        );
    }

    /// The payload length of each frame of `encoded`, in order.
    fn payload_lens(encoded: &[u8]) -> Vec<usize> {
        let mut payloads = Vec::new();
        let mut rest = encoded;
        while let Some(span) = frame::apc_span(rest) {
            payloads.push(frame::payload_len(span.len()));
            rest = &rest[span.end..];
        }
        payloads
    }

    /// A payload whose runs stop short of their count, or one with bytes past
    /// the last run, decodes to nothing rather than to a guess.
    #[test]
    fn a_text_runs_payload_that_misses_its_count_is_rejected() {
        let encoded = encode_text_runs(&batch(vec![(1, 2, "ab".into())]));
        let mut arg = frame::decode(&encoded).expect("one frame").args.remove(0);

        arg.push(0);
        assert_eq!(
            decode_text_runs(&[arg.clone()]),
            None,
            "a byte past the run"
        );
        arg.truncate(arg.len() - 2);
        assert_eq!(decode_text_runs(&[arg]), None, "a text cut short");
    }
}
