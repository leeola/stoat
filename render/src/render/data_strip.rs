//! The header strip of a data file's editor, over its Text or its Structured
//! Text.
//!
//! A data file opens in Data View, and the reader can flip its buffer to plain
//! Text. Text shows every byte as written, so a strip at the head of the pane
//! says what the text leaves out of Data View and which chord returns to it.
//! The strip also says when the buffer refuses edits, in place of the ring a
//! read-only pane draws around its text, and a gzip file's text says that it
//! is a decompressed copy held in memory.
//!
//! A JSON, RON, or YAML file in Data View shows as Structured Text, its own
//! editable text. Its strip reads the file's format, the view the pane shows,
//! whether the buffer refuses edits, and what the last parse of the text
//! found. A parse with problems counts them, since the text saves as typed
//! whatever the parse found.
//!
//! A pane that draws Structured Text in View Format lays the document out
//! without changing a byte. Its strip says so in a chip in place of the
//! parse's facts, counts the lines and bytes a save writes, and offers the
//! chords that show the text as written and rewrite the file in the layout.
//!
//! Under pixel rows the strip, its box, and its rule stand at the board's px
//! from the pane's top, and the text starts on the first cell edge under
//! [`HEAD_PX`]. Otherwise the strip takes one cell row.

use crate::render::{
    TypeScale,
    paint::{dim_rgb, style_rgb},
    pane,
    pixel_rows::{self, PixelBar, Placer, RowMetrics, row_metrics_of},
    text::text_width,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    hash::{DefaultHasher, Hash, Hasher},
    sync::Arc,
};
use stoat_config::DataOpen;
use stoat_state::{
    buffer::BufferId,
    buffer_registry::{BufferRegistry, ReadOnly},
    data_view::{self, DataFormat, DataKind, Presentation},
    editor_state::EditorState,
    structured::ParseFacts,
    table::{self, TableLayout},
    theme::{Theme, TypeRole, scope},
};
use stoat_widgets::{ApcScene, text_run};
use stoatty_protocol::command::panel::{CORNER_BOTTOM_LEFT, CORNER_TOP_LEFT};

/// The logical px the strip keeps at the head of its pane, which are the
/// board's 22 px strip, its 1 px rule, and the 4 px pad above the text.
pub(crate) const HEAD_PX: u16 = 27;

/// The note of a csv or tsv file, whose grid Text leaves out.
const TABLE_NOTE: &str = "raw bytes, no grid";

/// The note of a Structured Text file, whose Data View marks Text leaves out.
const STRUCTURED_NOTE: &str =
    "every byte as written: no parse notes, fold chips, guides or View Format";

const CHIP: &str = "text";
const GZIP: &str = "gzip \u{b7} decompressed in memory \u{b7} read only";
const GAP: &str = "\u{2502}";
const CHORD: &str = "Space T t";
const CHORD_LABEL: &str = " data view";

const VIEW: &str = "view";

/// The words of the Structured strip's view switch, the views of a structured
/// file, with the one Structured Text shows first.
///
/// Each word after the first comes with the layout of the summary table it
/// shows, which a press on the word opens.
const SWITCH: [(&str, Option<TableLayout>); 3] = [
    ("text", None),
    ("tree", Some(TableLayout::Tree)),
    ("table", Some(TableLayout::Grid)),
];

/// The tail of a Structured strip before the first document of its buffer
/// lands.
const PARSING: &str = "parsing";

/// The status of a Structured strip whose parse found no problem.
const CLEAN: &str = "parsed \u{b7} 0 errors";

/// The words that say a buffer refuses edits, after a Structured strip's view
/// switch and before the chord of a Text strip over any text but a gzip
/// file's.
const READ_ONLY: &str = "read only";

/// What a narrow Structured strip says after its buffer's errors, since a save
/// writes the text as typed whatever the parse found.
const SAVES_AS_TYPED: &str = "saves as typed";

/// The hints at the right end of a Structured strip over an editable buffer
/// whose parse found no problem, each a chord or the words after it, which the
/// chord's flag tells apart.
const CLEAN_HINTS: [(&str, bool); 6] = [
    ("z a", true),
    (" fold \u{b7} ", false),
    ("]d", true),
    (" next error \u{b7} ", false),
    ("Space T c", true),
    (" view", false),
];

/// The hints of a Structured strip over an editable buffer whose parse found
/// problems, which walk the problems and fix them.
const PROBLEM_HINTS: [(&str, bool); 6] = [
    ("]d [d", true),
    (" next / prev \u{b7} ", false),
    ("Space T a", true),
    (" fix \u{b7} ", false),
    ("Space T A", true),
    (" fix all", false),
];

/// The hints of a Structured strip whose buffer refuses edits, which offer the
/// views that read the text without changing it.
const READ_ONLY_HINTS: [(&str, bool); 4] = [
    ("Space T c", true),
    (" tree \u{b7} ", false),
    ("Space T y", true),
    (" copy path", false),
];

/// The chip that opens the right end of a Structured strip whose pane draws
/// its text in View Format.
const VIEW_FORMATTED: &str = "view formatted";

/// The hints at the right end of a View Format strip, which show the text as
/// written and rewrite the file in the layout.
const VIEW_FORMAT_HINTS: [(&str, bool); 4] = [
    ("Space T v", true),
    (" view as written \u{b7} ", false),
    ("Space T f", true),
    (" format file", false),
];

/// A run of spans that a Structured strip's tail draws as one stretch.
type Piece<'a> = Vec<(Cow<'a, str>, Style)>;

/// A stretch of a Structured strip's tail that the strip keeps or drops whole,
/// as pieces a gap apart.
type Unit<'a> = Vec<Piece<'a>>;

/// What the strip over a pane says, which the pane's cache key holds.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum StripModel {
    Text(TextStrip),
    Structured(StructuredStrip),
}

/// What the strip over a data file shown as Text says.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TextStrip {
    /// What the text leaves out of Data View, by the file's kind.
    note: &'static str,
    /// The words that say the buffer refuses edits, or `None` for a buffer that
    /// takes them.
    ///
    /// A gzip file's decompressed text says why in its gzip words, and every
    /// other read-only buffer reads `read only`.
    read_only: Option<&'static str>,
}

/// What the strip over a structured file's Structured Text, its editor in
/// Data View, says.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct StructuredStrip {
    format: DataFormat,
    /// The facts of the last document parsed from the buffer, or `None` before
    /// the first lands.
    facts: Option<Arc<ParseFacts>>,
    /// Whether the buffer refuses edits, which the strip says after its view
    /// switch.
    read_only: bool,
    /// The lines and bytes of the buffer's text while the pane draws it in
    /// View Format, which the strip reads in place of the parse's facts, or
    /// `None` while the pane shows the text as written.
    view: Option<(u32, u64)>,
}

/// The widths the strip lays its parts out by, all in one unit, which is
/// sixteenths of a cell in px and cells otherwise.
struct Measure {
    /// The room between the strip's edges and its first and last parts.
    pad: u32,
    /// The room between two parts.
    gap: u32,
    chip: u32,
    note: u32,
    /// The read-only words.
    read_only: u32,
    rule: u32,
    /// The chord with the words after it.
    key: u32,
}

/// The parts that a row of the strip keeps, past the chip, which it always
/// keeps.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Kept {
    note: bool,
    /// The read-only words and the rule after them.
    read_only: bool,
    key: bool,
}

/// The colors the pixel form draws in, faded toward the editor surface with
/// the pane.
struct Inks {
    chip: [u8; 3],
    chip_box: [u8; 3],
    rule: [u8; 3],
    gap: [u8; 3],
    key: [u8; 3],
    muted: [u8; 3],
    format: [u8; 3],
    /// The view switch's words for the views the pane does not show.
    view: [u8; 3],
    /// The view switch's word for the view the pane shows.
    lit: [u8; 3],
    lit_box: [u8; 3],
    /// The count of a parse's errors.
    error: [u8; 3],
    /// The count of a parse's warnings.
    warning: [u8; 3],
    /// The View Format chip's words.
    state: [u8; 3],
    state_box: [u8; 3],
}

/// The styles that a Structured strip's tail draws its words in.
#[derive(Clone, Copy)]
struct TailStyles {
    words: Style,
    /// The hints' chords.
    key: Style,
    error: Style,
    warning: Style,
}

/// The widths a View Format strip lays its right group out by, in the unit of
/// [`Measure`].
struct ViewMeasure {
    /// The room between two parts and each side of the rule.
    gap: u32,
    /// The chip with its two pads.
    chip: u32,
    /// The words that count the buffer's lines and bytes.
    sizes: u32,
    rule: u32,
    /// The chords with the words after them.
    hints: u32,
}

/// The parts of a View Format strip's right group that a row keeps past its
/// chip, which it keeps wherever the chip fits.
#[derive(Clone, Copy)]
struct ViewKept {
    sizes: bool,
    /// The hints with the rule before them.
    hints: bool,
}

impl Measure {
    /// The parts that fit a row `width` wide, for a strip that holds the
    /// read-only words under `read_only`, or `None` for a row too narrow
    /// for the chip alone.
    ///
    /// A row too narrow for every part drops the read-only words with their
    /// rule first, then the note, then the chord. A row too narrow for the
    /// chip draws no part, so the strip never draws past its pane.
    fn kept(&self, width: u32, read_only: bool) -> Option<Kept> {
        [
            Kept {
                note: true,
                read_only,
                key: true,
            },
            Kept {
                note: true,
                read_only: false,
                key: true,
            },
            Kept {
                note: false,
                read_only: false,
                key: true,
            },
            Kept {
                note: false,
                read_only: false,
                key: false,
            },
        ]
        .into_iter()
        .find(|kept| self.span(*kept) <= width)
    }

    /// The width that a strip of the parts `kept` takes, its pads included.
    fn span(&self, kept: Kept) -> u32 {
        let part = |on: bool, width: u32| if on { self.gap + width } else { 0 };
        2 * self.pad
            + self.chip
            + part(kept.note, self.note)
            + part(kept.read_only, self.read_only)
            + part(kept.read_only, self.rule)
            + part(kept.key, self.key)
    }

    /// The width of the parts `kept` at the strip's right end, the gaps
    /// between them included.
    fn tail(&self, kept: Kept) -> u32 {
        let read_only = match kept.read_only {
            true => self.read_only + self.gap + self.rule + self.gap,
            false => 0,
        };
        read_only + if kept.key { self.key } else { 0 }
    }
}

impl Inks {
    /// The strip's colors under `theme`, blended toward the editor surface by
    /// `dim`, or `None` for a theme where any of them or the surface has no
    /// RGB color.
    fn of(theme: &Theme, dim: f32) -> Option<Inks> {
        let surface = style_rgb(theme.get(scope::UI_BACKGROUND).bg)?;
        let ink = |color| style_rgb(color).map(|rgb| dim_rgb(rgb, surface, dim));
        let chip = theme.get(scope::UI_DATA_STRIP_CHIP);
        let lit = theme.get(scope::UI_DATA_STRIP_VIEW_LIT);
        let state = theme.get(scope::UI_DATA_STRIP_STATE);
        Some(Inks {
            chip: ink(chip.fg)?,
            chip_box: ink(chip.bg)?,
            rule: ink(theme.get(scope::UI_DATA_STRIP_RULE).fg)?,
            gap: ink(theme.get(scope::UI_DATA_STRIP_GAP).fg)?,
            key: ink(theme.get(scope::UI_DATA_STRIP_KEY).fg)?,
            muted: ink(theme.get(scope::UI_TEXT_MUTED).fg)?,
            format: ink(theme.get(scope::UI_DATA_STRIP_FORMAT).fg)?,
            view: ink(theme.get(scope::UI_DATA_STRIP_VIEW).fg)?,
            lit: ink(lit.fg)?,
            lit_box: ink(lit.bg)?,
            error: ink(theme.get(scope::UI_DIAGNOSTIC_ERROR).fg)?,
            warning: ink(theme.get(scope::UI_DIAGNOSTIC_WARNING).fg)?,
            state: ink(state.fg)?,
            state_box: ink(state.bg)?,
        })
    }
}

impl ViewMeasure {
    /// The widths of a View Format group whose size words read `sizes`, where
    /// `text` gives the width of a run of chars, the chip's two pads take
    /// `pads`, and `gap` parts two parts.
    ///
    /// The hints draw as one stretch of runs, whose end rounds the advance of
    /// all their chars at once.
    fn of(sizes: &str, text: impl Fn(usize) -> u32, pads: u32, gap: u32) -> ViewMeasure {
        let count = |words: &str| words.chars().count();
        ViewMeasure {
            gap,
            chip: pads + text(count(VIEW_FORMATTED)),
            sizes: text(count(sizes)),
            rule: text(count(GAP)),
            hints: text(VIEW_FORMAT_HINTS.iter().map(|(hint, _)| count(hint)).sum()),
        }
    }

    /// The parts that fit in `room`, or `None` for a room too narrow for the
    /// chip.
    ///
    /// A room too narrow for every part drops the hints with their rule first,
    /// then the size words, so the chip stays wherever it fits.
    fn kept(&self, room: u32) -> Option<ViewKept> {
        [(true, true), (true, false), (false, false)]
            .into_iter()
            .map(|(sizes, hints)| ViewKept { sizes, hints })
            .find(|kept| self.span(*kept) <= room)
    }

    /// The width of the parts `kept`, the chip and the gaps between them
    /// included.
    fn span(&self, kept: ViewKept) -> u32 {
        let part = |on: bool, width: u32| if on { self.gap + width } else { 0 };
        self.chip
            + part(kept.sizes, self.sizes)
            + part(kept.hints, self.rule + self.gap + self.hints)
    }
}

/// The strip that `editor`'s pane draws, or `None` for a pane with none.
///
/// A plain editor of a data file that shows as Text draws the Text strip, and
/// one of a structured file in Data View draws the Structured strip over its
/// Structured Text.
pub(crate) fn model(
    editor: &EditorState,
    buffers: &BufferRegistry,
    open: &BTreeMap<String, DataOpen>,
) -> Option<StripModel> {
    let (format, shown) = presented(editor, buffers, open)?;
    match (shown, format.kind()) {
        (Presentation::Text, kind) => Some(StripModel::Text(TextStrip {
            note: match kind {
                DataKind::Table => TABLE_NOTE,
                DataKind::StructuredText => STRUCTURED_NOTE,
            },
            read_only: buffers.read_only(editor.buffer_id).map(|kind| match kind {
                ReadOnly::Compressed => GZIP,
                ReadOnly::Permission
                | ReadOnly::Revision
                | ReadOnly::Derived
                | ReadOnly::Output(_) => READ_ONLY,
            }),
        })),
        (Presentation::DataView, DataKind::StructuredText) => {
            Some(StripModel::Structured(StructuredStrip {
                format,
                facts: editor.parse.clone(),
                read_only: buffers.read_only(editor.buffer_id).is_some(),
                view: editor
                    .view_formatted()
                    .then(|| text_sizes(buffers, editor.buffer_id))
                    .flatten(),
            }))
        },
        (Presentation::DataView, DataKind::Table) => None,
    }
}

/// The lines and bytes of `buffer`'s text, or `None` for an unknown buffer.
///
/// A line break at the text's end closes its last line rather than opening an
/// empty one, so a file of 60 newline-ended rows counts 60.
fn text_sizes(buffers: &BufferRegistry, buffer: BufferId) -> Option<(u32, u64)> {
    let source = buffers.get(buffer)?;
    let guard = source.read().ok()?;
    let summary = guard.rope().summary();
    let lines = summary.lines.row + u32::from(summary.lines.column > 0);
    Some((lines, summary.len as u64))
}

/// The data format of the file `editor` shows and the presentation it shows
/// it in, or `None` for a file that is not data.
///
/// A diff view and a conflict view show a diff of the file rather than either
/// presentation, so they answer `None`. The status row reads the answer too.
pub(crate) fn presented(
    editor: &EditorState,
    buffers: &BufferRegistry,
    open: &BTreeMap<String, DataOpen>,
) -> Option<(DataFormat, Presentation)> {
    if editor.diff_view || editor.conflict_view.is_some() {
        return None;
    }
    data_view::presented(buffers, open, editor.buffer_id)
}

/// The metrics the strip lays its pixel form out by under `scene`, or `None`
/// where it keeps the cell form.
///
/// The pixel form needs [`row_metrics_of`] and every color of the strip in
/// RGB, so a theme with an indexed color keeps the strip on one cell row.
pub(crate) fn metrics(theme: &Theme, scene: &ApcScene) -> Option<RowMetrics> {
    row_metrics_of(theme, scene).filter(|_| Inks::of(theme, 0.0).is_some())
}

/// A hash of the strip `model` drawn at `metrics`, as a pane's cache key holds
/// it, and 0 for a pane with no strip.
///
/// The cell and the scale move the pixel form's bars and runs and the rows
/// the strip keeps, so the hash holds them with the model.
pub(crate) fn head_key(model: Option<StripModel>, metrics: Option<RowMetrics>) -> u64 {
    model.map_or(0, |model| {
        let mut hasher = DefaultHasher::new();
        (model, metrics.map(|m| (m.cell, m.scale.to_bits()))).hash(&mut hasher);
        hasher.finish()
    })
}

/// Draw the strip of `model` over `area`, the head rows its pane keeps, and
/// answer the words of its view switch that a press takes.
///
/// Under `metrics` the strip stands at the board's px, its colors faded toward
/// the editor surface by `dim` as the pane's cells fade. Otherwise it takes the
/// first row of `area` in cells, which the pane's own fade covers.
///
/// Each word comes with the layout of the summary table it shows and the left
/// and right edges a press takes it between, the right one past its last, in
/// sixteenths of a cell from the left of `area`. A Text strip and a strip too
/// narrow for its switch answer none.
pub(crate) fn render(
    model: &StripModel,
    area: Rect,
    metrics: Option<RowMetrics>,
    dim: f32,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) -> Vec<(TableLayout, u32, u32)> {
    match (model, metrics.zip(Inks::of(theme, dim))) {
        (StripModel::Text(strip), Some((m, inks))) => {
            text_pixels(strip, area, m, &inks, theme, buf, scene);
            Vec::new()
        },
        (StripModel::Text(strip), None) => {
            text_cells(strip, area, theme, buf);
            Vec::new()
        },
        (StripModel::Structured(strip), Some((m, inks))) => {
            structured_pixels(strip, area, m, &inks, theme, buf, scene)
        },
        (StripModel::Structured(strip), None) => structured_cells(strip, area, theme, buf),
    }
}

/// Draw the Text strip `strip` over `area` in px at `m`.
///
/// The chip's box stands 3 px down and 16 px tall, centered in the 22 px strip
/// as the board's 18 px line is, and the rule takes the px under the strip.
/// The words draw at the caption scale.
fn text_pixels(
    strip: &TextStrip,
    area: Rect,
    m: RowMetrics,
    inks: &Inks,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let scale = theme.type_scale(TypeRole::Caption);
    let advance = |chars: usize| u32::from(text_run::advance_sixteenths(chars, scale));
    let count = |text: &str| text.chars().count();
    let chip_pad = u32::from(m.cols(6));
    let measure = Measure {
        pad: u32::from(m.cols(10)),
        gap: u32::from(m.cols(8)),
        chip: 2 * chip_pad + advance(count(CHIP)),
        note: advance(count(strip.note)),
        read_only: advance(strip.read_only.map_or(0, count)),
        rule: advance(count(GAP)),
        // The chord and its words draw as one stretch of runs, whose end
        // rounds the advance of all their chars at once.
        key: advance(count(CHORD) + count(CHORD_LABEL)),
    };
    let width = u32::from(area.width) * 16;
    let col = |x: u32| u16::try_from(x).unwrap_or(u16::MAX);

    let mut placer = Placer::default();
    if let Some(kept) = measure.kept(width, strip.read_only.is_some()) {
        pixel_rows::bar(
            &mut placer,
            &m,
            area,
            &PixelBar {
                x: i16::try_from(measure.pad).unwrap_or(i16::MAX),
                y: m.px(3),
                width: col(measure.chip),
                height: m.rows16(16),
                color: inks.chip_box,
                radius: 4,
                corners: 0,
            },
            buf,
            scene,
        );

        let line = placer.line(&m, area, m.px(2), scene);
        let ink = |[r, g, b]: [u8; 3]| Style::default().fg(Color::Rgb(r, g, b));
        let mut words = |spans: &[(&str, Style)], x: u32| {
            pixel_rows::emit_spans(spans, col(x), scale, line, inks.muted, buf, scene);
        };
        words(&[(CHIP, ink(inks.chip))], measure.pad + chip_pad);
        if kept.note {
            words(
                &[(strip.note, ink(inks.muted))],
                measure.pad + measure.chip + measure.gap,
            );
        }
        let mut x = width.saturating_sub(measure.pad + measure.tail(kept));
        if let Some(read_only) = strip.read_only.filter(|_| kept.read_only) {
            words(&[(read_only, ink(inks.muted))], x);
            x += measure.read_only + measure.gap;
            words(&[(GAP, ink(inks.gap))], x);
            x += measure.rule + measure.gap;
        }
        if kept.key {
            words(&[(CHORD, ink(inks.key)), (CHORD_LABEL, ink(inks.muted))], x);
        }
    }

    rule_bar(&mut placer, &m, area, inks.rule, buf, scene);
    placer.end(scene);
}

/// Draw the Structured strip `strip` over `area` in px at `m`.
///
/// The format word, `view`, the view switch, and a read-only buffer's
/// `read only` stand from the strip's left, and the units of [`kept_units`]
/// against its right end, parted by rules. The lit word's box stands where the
/// Text strip's chip does, with only its left corners round, since it opens
/// the switch's joined box. A strip too narrow for its left words draws only
/// its rule.
///
/// A View Format strip stands its chip, its size words, and its hints against
/// the right end in place of the units, as [`ViewMeasure::kept`] keeps them.
/// The chip's box stands as the lit word's does, with every corner round.
///
/// Each switch word a press takes answers its box, the word with its 6 px pad
/// each side, as [`render`] answers it.
fn structured_pixels(
    strip: &StructuredStrip,
    area: Rect,
    m: RowMetrics,
    inks: &Inks,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) -> Vec<(TableLayout, u32, u32)> {
    let scale = theme.type_scale(TypeRole::Caption);
    let advance = |chars: usize| u32::from(text_run::advance_sixteenths(chars, scale));
    let count = |text: &str| text.chars().count();
    let (pad, gap, word_pad) = (
        u32::from(m.cols(10)),
        u32::from(m.cols(8)),
        u32::from(m.cols(6)),
    );
    let width = u32::from(area.width) * 16;
    let col = |x: u32| u16::try_from(x).unwrap_or(u16::MAX);

    let label = strip.format.label();
    let view_x = pad + advance(count(label)) + gap;
    let switch_x = view_x + advance(count(VIEW)) + gap;
    let switch_end = switch_x
        + SWITCH
            .iter()
            .map(|(word, _)| 2 * word_pad + advance(count(word)))
            .sum::<u32>();
    let left_end = match strip.read_only {
        true => switch_end + gap + advance(count(READ_ONLY)),
        false => switch_end,
    };

    let mut placer = Placer::default();
    let mut hits = Vec::new();
    if left_end + pad <= width {
        let room = width.saturating_sub(left_end + gap + pad);
        let view = strip.view.map(|(lines, bytes)| {
            let sizes = size_words(lines, bytes);
            let measure = ViewMeasure::of(&sizes, advance, 2 * word_pad, gap);
            let kept = measure.kept(room);
            (sizes, measure, kept)
        });

        pixel_rows::bar(
            &mut placer,
            &m,
            area,
            &PixelBar {
                x: i16::try_from(switch_x).unwrap_or(i16::MAX),
                y: m.px(3),
                width: col(2 * word_pad + advance(count(SWITCH[0].0))),
                height: m.rows16(16),
                color: inks.lit_box,
                radius: 4,
                corners: CORNER_TOP_LEFT | CORNER_BOTTOM_LEFT,
            },
            buf,
            scene,
        );
        // The chip's box draws before the words' line, since a bar sets the
        // nudge that the runs after it draw under.
        if let Some((_, measure, Some(kept))) = &view {
            pixel_rows::bar(
                &mut placer,
                &m,
                area,
                &PixelBar {
                    x: i16::try_from(width - pad - measure.span(*kept)).unwrap_or(i16::MAX),
                    y: m.px(3),
                    width: col(measure.chip),
                    height: m.rows16(16),
                    color: inks.state_box,
                    radius: 4,
                    corners: 0,
                },
                buf,
                scene,
            );
        }

        let line = placer.line(&m, area, m.px(2), scene);
        let ink = |[r, g, b]: [u8; 3]| Style::default().fg(Color::Rgb(r, g, b));
        let bold = theme.get(scope::UI_DATA_STRIP_FORMAT).add_modifier;
        let mut words = |spans: &[(&str, Style)], x: u32| {
            pixel_rows::emit_spans(spans, col(x), scale, line, inks.muted, buf, scene);
        };
        words(&[(label, ink(inks.format).add_modifier(bold))], pad);
        words(&[(VIEW, ink(inks.muted))], view_x);
        let mut x = switch_x;
        for (nth, (word, shows)) in SWITCH.into_iter().enumerate() {
            let color = if nth == 0 { inks.lit } else { inks.view };
            words(&[(word, ink(color))], x + word_pad);
            let end = x + 2 * word_pad + advance(count(word));
            if let Some(layout) = shows {
                hits.push((layout, x, end));
            }
            x = end;
        }
        if strip.read_only {
            words(&[(READ_ONLY, ink(inks.muted))], switch_end + gap);
        }

        let styles = TailStyles {
            words: ink(inks.muted),
            key: ink(inks.key),
            error: ink(inks.error),
            warning: ink(inks.warning),
        };
        match view {
            Some((sizes, measure, Some(kept))) => {
                let mut x = width - pad - measure.span(kept);
                words(&[(VIEW_FORMATTED, ink(inks.state))], x + word_pad);
                x += measure.chip + gap;
                if kept.sizes {
                    words(&[(sizes.as_str(), ink(inks.muted))], x);
                    x += measure.sizes + gap;
                }
                if kept.hints {
                    words(&[(GAP, ink(inks.gap))], x);
                    words(&view_hints(styles), x + measure.rule + gap);
                }
            },
            Some((.., None)) => {},
            None => {
                let rule = advance(count(GAP));
                // A piece's spans draw as one stretch of runs, whose end rounds
                // the advance of all their chars at once.
                let piece_width =
                    |piece: &Piece<'_>| advance(piece.iter().map(|(text, _)| count(text)).sum());
                let (units, span) = kept_units(strip, styles, piece_width, rule, gap, room);
                let mut x = width - pad - span;
                for (nth, unit) in units.iter().enumerate() {
                    if nth > 0 {
                        let spans = [(GAP, ink(inks.gap))];
                        pixel_rows::emit_spans(&spans, col(x), scale, line, inks.muted, buf, scene);
                        x += rule + gap;
                    }
                    for piece in unit {
                        pixel_rows::emit_spans(piece, col(x), scale, line, inks.muted, buf, scene);
                        x += piece_width(piece) + gap;
                    }
                }
            },
        }
    }

    rule_bar(&mut placer, &m, area, inks.rule, buf, scene);
    placer.end(scene);
    hits
}

/// Draw the rule along the foot of a strip over `area`, the px under its
/// 22 px, in `color`.
fn rule_bar(
    placer: &mut Placer,
    m: &RowMetrics,
    area: Rect,
    color: [u8; 3],
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    pixel_rows::bar(
        placer,
        m,
        area,
        &PixelBar {
            x: 0,
            y: m.px(22),
            width: area.width.saturating_mul(16),
            height: m.rows16(1),
            color,
            radius: 0,
            corners: 0,
        },
        buf,
        scene,
    );
}

/// Draw the Text strip `strip` on the first row of `area` in cells.
///
/// The row holds a blank, the chip, a blank, and the note, and the tail stands
/// against the row's right end with one blank after it.
fn text_cells(strip: &TextStrip, area: Rect, theme: &Theme, buf: &mut Buffer) {
    let chars = |text: &str| text.chars().count() as u32;
    let measure = Measure {
        pad: 1,
        gap: 1,
        chip: chars(CHIP) + 2,
        note: chars(strip.note),
        read_only: strip.read_only.map_or(0, chars),
        rule: chars(GAP),
        key: chars(CHORD) + chars(CHORD_LABEL),
    };
    let Some(kept) = measure.kept(u32::from(area.width), strip.read_only.is_some()) else {
        return;
    };
    let muted = theme.get(scope::UI_TEXT_MUTED);
    let at = |x: u32| area.x + u16::try_from(x).unwrap_or(u16::MAX);
    let y = area.y;

    let chip = theme.get(scope::UI_DATA_STRIP_CHIP);
    let chip_x = at(measure.pad);
    buf.set_style(Rect::new(chip_x, y, measure.chip as u16, 1), chip);
    buf.set_string(chip_x + 1, y, CHIP, chip);
    if kept.note {
        buf.set_string(
            at(measure.pad + measure.chip + measure.gap),
            y,
            strip.note,
            muted,
        );
    }

    let mut x = u32::from(area.width).saturating_sub(measure.pad + measure.tail(kept));
    if let Some(read_only) = strip.read_only.filter(|_| kept.read_only) {
        buf.set_string(at(x), y, read_only, muted);
        x += measure.read_only + measure.gap;
        buf.set_string(at(x), y, GAP, theme.get(scope::UI_DATA_STRIP_GAP));
        x += measure.rule + measure.gap;
    }
    if kept.key {
        buf.set_string(at(x), y, CHORD, theme.get(scope::UI_DATA_STRIP_KEY));
        buf.set_string(at(x + chars(CHORD)), y, CHORD_LABEL, muted);
    }
}

/// Draw the Structured strip `strip` on the first row of `area` in cells.
///
/// The row holds a blank, then the format word, `view`, the switch, and a
/// read-only buffer's `read only` a blank apart, the switch's lit word boxed
/// with a blank each side. The units of [`kept_units`] stand against the row's
/// right end with one blank after them. A row too narrow for the left words
/// draws no part.
///
/// A View Format strip stands its chip, its size words, and its hints there in
/// place of the units, a blank apart, as [`ViewMeasure::kept`] keeps them. The
/// chip's box takes its words and a blank each side.
///
/// Each switch word a press takes answers its cells and a blank each side,
/// as [`render`] answers it.
fn structured_cells(
    strip: &StructuredStrip,
    area: Rect,
    theme: &Theme,
    buf: &mut Buffer,
) -> Vec<(TableLayout, u32, u32)> {
    let cells = |text: &str| text_width(text) as u32;
    let label = strip.format.label();
    let lit = cells(SWITCH[0].0) + 2;
    let switch_x = 1 + cells(label) + 1 + cells(VIEW) + 1;
    let switch_end = switch_x
        + lit
        + SWITCH[1..]
            .iter()
            .map(|(word, _)| 1 + cells(word))
            .sum::<u32>();
    let left_end = match strip.read_only {
        true => switch_end + 1 + cells(READ_ONLY),
        false => switch_end,
    };
    let width = u32::from(area.width);
    if left_end + 1 > width {
        return Vec::new();
    }
    let muted = theme.get(scope::UI_TEXT_MUTED);
    let at = |x: u32| area.x + u16::try_from(x).unwrap_or(u16::MAX);
    let y = area.y;

    buf.set_string(at(1), y, label, theme.get(scope::UI_DATA_STRIP_FORMAT));
    buf.set_string(at(1 + cells(label) + 1), y, VIEW, muted);
    let lit_style = theme.get(scope::UI_DATA_STRIP_VIEW_LIT);
    buf.set_style(Rect::new(at(switch_x), y, lit as u16, 1), lit_style);
    buf.set_string(at(switch_x + 1), y, SWITCH[0].0, lit_style);
    let mut hits = Vec::new();
    let mut x = switch_x + lit;
    for (word, shows) in &SWITCH[1..] {
        buf.set_string(at(x + 1), y, word, theme.get(scope::UI_DATA_STRIP_VIEW));
        let end = x + 1 + cells(word);
        if let Some(layout) = shows {
            hits.push((*layout, 16 * x, 16 * (end + 1)));
        }
        x = end;
    }
    if strip.read_only {
        buf.set_string(at(switch_end + 1), y, READ_ONLY, muted);
    }

    let styles = TailStyles {
        words: muted,
        key: theme.get(scope::UI_DATA_STRIP_KEY),
        error: theme.get(scope::UI_DIAGNOSTIC_ERROR),
        warning: theme.get(scope::UI_DIAGNOSTIC_WARNING),
    };
    let room = width.saturating_sub(left_end + 2);
    match strip.view {
        Some((lines, bytes)) => {
            let sizes = size_words(lines, bytes);
            let view = ViewMeasure::of(&sizes, |count| count as u32, 2, 1);
            let Some(kept) = view.kept(room) else {
                return hits;
            };
            let mut x = width - 1 - view.span(kept);
            let chip = theme.get(scope::UI_DATA_STRIP_STATE);
            buf.set_style(Rect::new(at(x), y, view.chip as u16, 1), chip);
            buf.set_string(at(x + 1), y, VIEW_FORMATTED, chip);
            x += view.chip + 1;
            if kept.sizes {
                buf.set_string(at(x), y, &sizes, muted);
                x += view.sizes + 1;
            }
            if kept.hints {
                buf.set_string(at(x), y, GAP, theme.get(scope::UI_DATA_STRIP_GAP));
                x += view.rule + 1;
                for (text, style) in view_hints(styles) {
                    buf.set_string(at(x), y, text, style);
                    x += cells(text);
                }
            }
        },
        None => {
            let piece_cells = |piece: &Piece<'_>| piece.iter().map(|(text, _)| cells(text)).sum();
            let (units, span) = kept_units(strip, styles, piece_cells, cells(GAP), 1, room);
            let mut x = width - 1 - span;
            for (nth, unit) in units.iter().enumerate() {
                if nth > 0 {
                    buf.set_string(at(x), y, GAP, theme.get(scope::UI_DATA_STRIP_GAP));
                    x += cells(GAP) + 1;
                }
                for piece in unit {
                    for (text, style) in piece {
                        buf.set_string(at(x), y, text, *style);
                        x += cells(text);
                    }
                    x += 1;
                }
            }
        },
    }
    hits
}

/// The words of a View Format strip that count the `lines` lines and `bytes`
/// bytes a save writes, such as `file unchanged · 1 line · 223 B`.
fn size_words(lines: u32, bytes: u64) -> String {
    format!(
        "file unchanged \u{b7} {} \u{b7} {}",
        table::counted(lines as usize, "line"),
        pane::byte_size(bytes)
    )
}

/// The spans of a View Format strip's hints, each chord in the key style of
/// `styles` and the words after it in the muted style.
fn view_hints(styles: TailStyles) -> [(&'static str, Style); 4] {
    VIEW_FORMAT_HINTS.map(|(text, chord)| {
        let style = if chord { styles.key } else { styles.words };
        (text, style)
    })
}

/// The units of `strip`'s tail that a row keeps in `room`, left to right, and
/// the width they take.
///
/// `piece_width` gives the width of a piece, `rule` the width of a rule, and
/// `gap` the room between two pieces of a unit and each side of a rule. A tail
/// too wide for `room` drops whole units from its left, as [`kept_tail`] does.
/// Where even its last unit does not fit, the row keeps the unit of
/// [`narrow_unit`] alone if that fits, and no unit otherwise.
fn kept_units(
    strip: &StructuredStrip,
    styles: TailStyles,
    piece_width: impl Fn(&Piece<'_>) -> u32,
    rule: u32,
    gap: u32,
    room: u32,
) -> (Vec<Unit<'_>>, u32) {
    let width = |unit: &Unit<'_>| {
        let gaps = unit.len().saturating_sub(1) as u32 * gap;
        unit.iter().map(&piece_width).sum::<u32>() + gaps
    };
    let mut units = tail_units(strip, styles);
    let widths: Vec<u32> = units.iter().map(width).collect();
    let (first, span) = kept_tail(&widths, rule, gap, room);
    if first < units.len() {
        return (units.split_off(first), span);
    }
    narrow_unit(strip, styles)
        .map(|unit| (width(&unit), unit))
        .filter(|&(span, _)| span <= room)
        .map_or((Vec::new(), 0), |(span, unit)| (vec![unit], span))
}

/// The units at the right end of a Structured strip `strip`, left to right,
/// each a stretch the strip keeps or drops whole.
///
/// Before the first document lands the tail reads `parsing` alone. A parse
/// with no problem reads its status, the document's shape, and the hints. A
/// parse with problems reads the count of its errors and of its warnings in
/// their colors, each left out at zero, then what it recovered, then the
/// hints that walk and fix the problems. A buffer that refuses edits reads
/// the hints of the views that leave its text alone instead.
fn tail_units(strip: &StructuredStrip, styles: TailStyles) -> Vec<Unit<'_>> {
    let Some(facts) = strip.facts.as_deref() else {
        return vec![vec![vec![(Cow::Borrowed(PARSING), styles.words)]]];
    };
    let problems = facts.errors > 0 || facts.warnings > 0;
    let hints: &[(&str, bool)] = match (strip.read_only, problems) {
        (true, _) => &READ_ONLY_HINTS,
        (false, true) => &PROBLEM_HINTS,
        (false, false) => &CLEAN_HINTS,
    };
    let hints = vec![
        hints
            .iter()
            .map(|&(text, chord)| {
                let style = if chord { styles.key } else { styles.words };
                (Cow::Borrowed(text), style)
            })
            .collect(),
    ];
    let words = |text| vec![vec![(text, styles.words)]];
    if !problems {
        return vec![
            words(Cow::Borrowed(CLEAN)),
            words(Cow::Borrowed(facts.shape.as_str())),
            hints,
        ];
    }

    let counts = [
        (facts.errors, "error", styles.error),
        (facts.warnings, "warning", styles.warning),
    ]
    .into_iter()
    .filter(|&(count, ..)| count > 0)
    .map(|(count, noun, style)| vec![(Cow::Owned(table::counted(count, noun)), style)])
    .collect();
    let recovered = format!("recovered \u{b7} {} parsed", facts.shape);
    vec![counts, words(Cow::Owned(recovered)), hints]
}

/// The unit a Structured strip `strip` keeps alone where even the last unit of
/// its tail does not fit, or `None` for a strip with none.
///
/// A narrow strip over an editable buffer whose parse found errors still
/// counts them, and says that a save writes the text as typed whatever the
/// parse found. A buffer that refuses edits never saves, so its strip says
/// nothing of a save.
fn narrow_unit(strip: &StructuredStrip, styles: TailStyles) -> Option<Unit<'static>> {
    let errors = strip.facts.as_deref()?.errors;
    if strip.read_only || errors == 0 {
        return None;
    }
    let text = format!(
        "{} \u{b7} {SAVES_AS_TYPED}",
        table::counted(errors, "error")
    );
    Some(vec![vec![(Cow::Owned(text), styles.error)]])
}

/// The index of the first of the tail units `widths` wide that a tail kept in
/// `room` starts at, and the width of the units it keeps, as [`tail_width`]
/// measures them.
///
/// A tail too wide for `room` drops whole units from its left, so a room too
/// narrow for the last unit keeps none.
fn kept_tail(widths: &[u32], rule: u32, gap: u32, room: u32) -> (usize, u32) {
    (0..widths.len())
        .map(|first| (first, tail_width(&widths[first..], rule, gap)))
        .find(|&(_, width)| width <= room)
        .unwrap_or((widths.len(), 0))
}

/// The width of tail units `widths` wide, with a rule `gap` from each side
/// between each two.
fn tail_width(widths: &[u32], rule: u32, gap: u32) -> u32 {
    let rules = widths.len().saturating_sub(1) as u32;
    widths.iter().sum::<u32>() + rules * (rule + 2 * gap)
}

#[cfg(test)]
mod tests {
    use super::{Kept, Measure, RowMetrics, StripModel, StructuredStrip, kept_tail, render};
    use ratatui::{buffer::Buffer, layout::Rect, style::Color};
    use std::sync::Arc;
    use stoat_state::{
        app::DEFAULT_KEYMAP, data_view::DataFormat, structured::ParseFacts, table::TableLayout,
        theme::Theme,
    };
    use stoat_widgets::ApcScene;

    /// The left of a json file's Structured strip in cells, whose lit word
    /// takes cells 11 through 16.
    const LEFT: &str = " json view  text  tree table";

    /// The hints at the right end of a Structured strip in cells, over an
    /// editable buffer whose parse found no problem.
    const HINT_ROW: &str = "z a fold \u{b7} ]d next error \u{b7} Space T c view";

    /// The hints of a Structured strip in cells, over an editable buffer whose
    /// parse found problems.
    const PROBLEM_HINT_ROW: &str =
        "]d [d next / prev \u{b7} Space T a fix \u{b7} Space T A fix all";

    /// The right of a View Format strip in cells over the StructViewFormat
    /// board's file, its chip with a blank each side, its size words, a rule,
    /// and its hints.
    const VIEW_ROW: &str = " view formatted  file unchanged \u{b7} 1 line \u{b7} 223 B \u{2502} \
                            Space T v view as written \u{b7} Space T f format file";

    /// ermine_night's colors for a parse's error and warning counts, the
    /// board's `#f2777f` and `#e8bd6a`.
    const ERROR: Color = Color::Rgb(0xf2, 0x77, 0x7f);
    const WARNING: Color = Color::Rgb(0xe8, 0xbd, 0x6a);

    /// ermine_night's `ui.data.strip.state`, the StructViewFormat board's
    /// `#6cc7d6` chip words over its `#1b2a2d` box. The strip's chords take the
    /// same `#6cc7d6`.
    const STATE: Color = Color::Rgb(0x6c, 0xc7, 0xd6);
    const STATE_BOX: Color = Color::Rgb(0x1b, 0x2a, 0x2d);

    /// The metrics of a 9 by 18 px cell at a display scale of 1.
    const M1: RowMetrics = RowMetrics {
        cell: [9, 18],
        scale: 1.0,
    };

    /// The strip keeps every part on a row 48 wide, and each narrower row
    /// drops the read-only words with their rule, then the note, then the
    /// chord. A row narrower than the chip with its pads keeps nothing.
    #[test]
    fn a_narrowing_row_drops_the_read_only_words_then_the_note_then_the_chord() {
        let measure = Measure {
            pad: 1,
            gap: 1,
            chip: 6,
            note: 10,
            read_only: 20,
            rule: 1,
            key: 5,
        };
        let kept = |note, read_only, key| {
            Some(Kept {
                note,
                read_only,
                key,
            })
        };

        assert_eq!(
            [48, 47, 25, 24, 14, 13, 8, 7].map(|width| measure.kept(width, true)),
            [
                kept(true, true, true),
                kept(true, false, true),
                kept(true, false, true),
                kept(false, false, true),
                kept(false, false, true),
                kept(false, false, false),
                kept(false, false, false),
                None,
            ],
        );
    }

    /// A Structured strip in cells reads the format word, `view`, and the
    /// switch from its left, and the status, the shape, and the hints against
    /// its right end, parted by rules. Only the lit word's cells take its box.
    #[test]
    fn a_structured_strip_reads_format_view_switch_and_facts_in_cells() {
        let buf = structured_row(120, records(), false);
        let lit = Color::Rgb(0x3e, 0x43, 0x4e);
        let tail = format!("parsed \u{b7} 0 errors \u{2502} 1,200 records \u{2502} {HINT_ROW}");

        assert_eq!(
            (
                row_text(&buf),
                (0..120).filter(|&x| buf[(x, 0)].bg == lit).collect(),
            ),
            (padded(LEFT, &tail, 120), (11..17).collect::<Vec<u16>>()),
        );
    }

    /// A row one cell too narrow for the switch, the whole tail, and the
    /// blanks around them drops the status with its rule.
    #[test]
    fn a_row_too_narrow_for_the_whole_tail_drops_its_status() {
        let shape = format!("1,200 records \u{2502} {HINT_ROW}");

        assert_eq!(
            [107, 106].map(|width| row_text(&structured_row(width, records(), false))),
            [
                padded(
                    LEFT,
                    &format!("parsed \u{b7} 0 errors \u{2502} {shape}"),
                    107
                ),
                padded(LEFT, &shape, 106),
            ],
        );
    }

    /// A wide glyph of a struct's name takes two cells of the tail.
    #[test]
    fn a_wide_shape_counts_its_cells() {
        let facts = || parsed(0, 0, "struct \u{65e5}T");
        let shape = format!("struct \u{65e5} T \u{2502} {HINT_ROW}");

        assert_eq!(
            [104, 103].map(|width| row_text(&structured_row(width, facts(), false))),
            [
                padded(
                    LEFT,
                    &format!("parsed \u{b7} 0 errors \u{2502} {shape}"),
                    104
                ),
                padded(LEFT, &shape, 103),
            ],
        );
    }

    /// Before the first document lands the tail reads `parsing` alone.
    #[test]
    fn the_strip_reads_parsing_before_a_document() {
        assert_eq!(
            row_text(&structured_row(60, None, false)),
            padded(LEFT, "parsing", 60)
        );
    }

    /// A row with no blank after the switch, or after a read-only buffer's
    /// `read only`, draws no part, so the strip never draws past its pane.
    #[test]
    fn a_row_too_narrow_for_the_left_words_draws_no_part() {
        assert_eq!(
            [(28, false), (38, true)]
                .map(|(width, read_only)| row_text(&structured_row(width, None, read_only))),
            [" ".repeat(28), " ".repeat(38)],
        );
    }

    /// A parse with problems reads the count of its errors and of its warnings
    /// in their colors a blank apart, then what it recovered, then the hints
    /// that walk and fix the problems. A parse with warnings alone reads the
    /// same way, its count of no errors left out.
    #[test]
    fn errors_and_warnings_read_in_their_colors_before_the_recovered_words() {
        let read = |errors, warnings| {
            let buf = structured_row(140, parsed(errors, warnings, "7 keys"), false);
            (row_text(&buf), inked(&buf, ERROR), inked(&buf, WARNING))
        };
        let row = |counts: &str| {
            let tail = format!(
                "{counts} \u{2502} recovered \u{b7} 7 keys parsed \u{2502} {PROBLEM_HINT_ROW}"
            );
            padded(LEFT, &tail, 140)
        };

        assert_eq!(
            [read(9, 1), read(0, 2)],
            [
                (
                    row("9 errors 1 warning"),
                    (37..45).collect(),
                    (46..55).collect()
                ),
                (row("2 warnings"), vec![], (45..55).collect()),
            ],
        );
    }

    /// A narrowing strip over an editable buffer with an error drops its units
    /// from the left, and where even its hints do not fit it reads the error
    /// in its color and that a save writes the text as typed, until that does
    /// not fit either. A count of no warnings stays out of the tail, and a
    /// strip whose parse found no error says nothing of a save.
    #[test]
    fn a_narrow_strip_ends_at_saves_as_typed() {
        let row = |width, errors, warnings| {
            structured_row(width, parsed(errors, warnings, "2 keys"), false)
        };
        let recovered = format!("recovered \u{b7} 2 keys parsed \u{2502} {PROBLEM_HINT_ROW}");
        let saves = "1 error \u{b7} saves as typed";

        assert_eq!(
            (
                [121, 120, 83, 82, 54, 53].map(|width| row_text(&row(width, 1, 0))),
                inked(&row(54, 1, 0), ERROR),
                row_text(&row(82, 0, 1)),
            ),
            (
                [
                    padded(LEFT, &format!("1 error \u{2502} {recovered}"), 121),
                    padded(LEFT, &recovered, 120),
                    padded(LEFT, PROBLEM_HINT_ROW, 83),
                    padded(LEFT, saves, 82),
                    padded(LEFT, saves, 54),
                    padded(LEFT, "", 53),
                ],
                (29..53).collect(),
                padded(LEFT, "", 82),
            ),
        );
    }

    /// A read-only buffer's strip reads `read only` after the switch, and the
    /// hints of the views that leave its text alone whether its parse found
    /// problems or not. It never says a save writes the text, since the buffer
    /// does not save.
    #[test]
    fn a_read_only_strip_says_so_and_offers_tree_and_copy_path() {
        let left = " json view  text  tree table read only";
        let hints = "Space T c tree \u{b7} Space T y copy path";
        let row = |width, facts| row_text(&structured_row(width, facts, true));

        assert_eq!(
            [
                row(120, records()),
                row(76, parsed(1, 0, "2 keys")),
                row(75, parsed(1, 0, "2 keys")),
            ],
            [
                padded(
                    left,
                    &format!("parsed \u{b7} 0 errors \u{2502} 1,200 records \u{2502} {hints}"),
                    120
                ),
                padded(left, hints, 76),
                padded(left, "", 75),
            ],
        );
    }

    /// The switch answers `tree` and `table` with the layouts they show and
    /// the edges a press takes them between, in sixteenths of a cell. Under
    /// px each takes its box, and in cells its word and a blank each side. The
    /// lit `text` answers nothing, and neither does a row too narrow for the
    /// left words.
    #[test]
    fn the_switch_answers_the_edges_of_tree_and_table() {
        let hits = |width, metrics| {
            paint(
                &mut Buffer::empty(Rect::new(0, 0, width, 2)),
                metrics,
                None,
                false,
                None,
            )
        };

        assert_eq!(
            [
                hits(120, None),
                hits(28, None),
                hits(120, Some(M1)),
                hits(29, Some(M1)),
            ],
            [
                vec![(TableLayout::Tree, 272, 368), (TableLayout::Grid, 352, 464)],
                vec![],
                vec![(TableLayout::Tree, 260, 346), (TableLayout::Grid, 346, 448)],
                vec![],
            ],
        );
    }

    /// A View Format strip in cells reads its chip, the lines and bytes of its
    /// buffer, a rule, and the chords that show the text as written and format
    /// the file, in place of the parse's facts. The chip's box takes its words
    /// and a blank each side, and its words and the chords read in the info
    /// color.
    #[test]
    fn a_view_format_strip_reads_chip_counts_and_chords_in_cells() {
        let buf = view_row(130);

        assert_eq!(
            (
                row_text(&buf),
                (0..130).filter(|&x| buf[(x, 0)].bg == STATE_BOX).collect(),
                inked(&buf, STATE),
            ),
            (
                padded(LEFT, VIEW_ROW, 130),
                (29..45).collect::<Vec<u16>>(),
                [29..45, 80..89, 108..117].into_iter().flatten().collect(),
            ),
        );
    }

    /// A row too narrow for the whole group drops the hints with their rule,
    /// then the size words, and keeps the chip until the chip itself does not
    /// fit.
    #[test]
    fn a_narrow_strip_keeps_the_chip() {
        let chip = " view formatted ";
        let sizes = format!("{chip} file unchanged \u{b7} 1 line \u{b7} 223 B");

        assert_eq!(
            [129, 78, 77, 46, 45].map(|width| row_text(&view_row(width))),
            [
                padded(LEFT, &sizes, 129),
                padded(LEFT, &sizes, 78),
                padded(LEFT, chip, 77),
                padded(LEFT, chip, 46),
                padded(LEFT, "", 45),
            ],
        );
    }

    /// A tail too wide for its room drops the status with its rule, then the
    /// shape with its rule, then the hints.
    #[test]
    fn a_narrowing_tail_drops_units_from_its_left() {
        let widths = [17, 13, 41];

        assert_eq!(
            [77, 76, 57, 56, 41, 40].map(|room| kept_tail(&widths, 1, 1, room)),
            [(0, 77), (1, 57), (1, 57), (2, 41), (2, 41), (3, 0)],
        );
    }

    /// The facts of a json list of 1,200 records that parsed with no problem.
    fn records() -> Option<ParseFacts> {
        parsed(0, 0, "1,200 records")
    }

    /// The facts of a json document of the shape `shape`, whose parse found
    /// `errors` errors and `warnings` warnings.
    fn parsed(errors: usize, warnings: usize, shape: &str) -> Option<ParseFacts> {
        Some(ParseFacts {
            format: DataFormat::Json,
            errors,
            warnings,
            shape: shape.to_string(),
            named: false,
        })
    }

    /// The Structured strip of a json file whose buffer has `facts` and refuses
    /// edits under `read_only`, drawn in cells on a row `width` wide under
    /// ermine_night.
    fn structured_row(width: u16, facts: Option<ParseFacts>, read_only: bool) -> Buffer {
        let mut buf = Buffer::empty(Rect::new(0, 0, width, 1));
        paint(&mut buf, None, facts, read_only, None);
        buf
    }

    /// The Structured strip of a json file in View Format whose buffer holds
    /// the StructViewFormat board's one line of 223 bytes, drawn in cells on a
    /// row `width` wide under ermine_night.
    fn view_row(width: u16) -> Buffer {
        let mut buf = Buffer::empty(Rect::new(0, 0, width, 1));
        paint(&mut buf, None, records(), false, Some((1, 223)));
        buf
    }

    /// Paint the Structured strip of a json file whose buffer has `facts`,
    /// refuses edits under `read_only`, and holds the lines and bytes of
    /// `view` in View Format over `buf` under ermine_night, in px at `metrics`
    /// or in cells without, and answer the switch's words.
    fn paint(
        buf: &mut Buffer,
        metrics: Option<RowMetrics>,
        facts: Option<ParseFacts>,
        read_only: bool,
        view: Option<(u32, u64)>,
    ) -> Vec<(TableLayout, u32, u32)> {
        let (config, _) = stoat_config::parse(DEFAULT_KEYMAP);
        let theme = Theme::from_config(&config.expect("the shipped config parses"), "ermine_night")
            .expect("ermine_night loads");
        let model = StripModel::Structured(StructuredStrip {
            format: DataFormat::Json,
            facts: facts.map(Arc::new),
            read_only,
            view,
        });
        render(
            &model,
            buf.area,
            metrics,
            0.0,
            &theme,
            buf,
            &mut ApcScene::new(),
        )
    }

    fn row_text(buf: &Buffer) -> String {
        (0..buf.area.width).map(|x| buf[(x, 0)].symbol()).collect()
    }

    /// The cells of `buf`'s row whose text draws in `color`.
    fn inked(buf: &Buffer, color: Color) -> Vec<u16> {
        (0..buf.area.width)
            .filter(|&x| buf[(x, 0)].fg == color)
            .collect()
    }

    /// `left` and `right` on a row `width` wide, with `right` ending one cell
    /// inside the row's right end.
    fn padded(left: &str, right: &str, width: usize) -> String {
        let room = width - left.chars().count() - right.chars().count() - 1;
        format!("{left}{}{right} ", " ".repeat(room))
    }
}
