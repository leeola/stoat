//! The header strip of a data file's editor, over its Text or its Structured
//! Text.
//!
//! A data file opens in Data View, and the reader can flip its buffer to plain
//! Text. Text shows every byte as written, so a strip at the head of the pane
//! says what the text leaves out of Data View and which chord returns to it. A
//! gzip file's text is a decompressed copy held in memory, which the strip
//! says too, in place of the ring a read-only pane draws around its text.
//!
//! A JSON, RON, or YAML file in Data View shows as Structured Text, its own
//! editable text. Its strip reads the file's format, the view the pane shows,
//! and what the last parse of the text found.
//!
//! Under pixel rows the strip, its box, and its rule stand at the board's px
//! from the pane's top, and the text starts on the first cell edge under
//! [`HEAD_PX`]. Otherwise the strip takes one cell row.

use crate::render::{
    TypeScale,
    paint::{dim_rgb, style_rgb},
    pixel_rows::{self, PixelBar, Placer, RowMetrics, row_metrics_of},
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
    buffer_registry::{BufferRegistry, ReadOnly},
    data_view::{self, DataFormat, DataKind, Presentation},
    editor_state::EditorState,
    structured::ParseFacts,
    table,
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
const SWITCH: [&str; 3] = ["text", "tree", "table"];

/// The tail of a Structured strip before the first document of its buffer
/// lands.
const PARSING: &str = "parsing";

/// The hints at the right end of a Structured strip, each a chord or the words
/// after it, which the chord's flag tells apart.
const HINTS: [(&str, bool); 6] = [
    ("z a", true),
    (" fold \u{b7} ", false),
    ("]d", true),
    (" next error \u{b7} ", false),
    ("Space T c", true),
    (" view", false),
];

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
    /// Whether the buffer is a gzip file's decompressed text, which the strip
    /// calls read only.
    gzip: bool,
}

/// What the strip over a structured file's Structured Text, its editor in
/// Data View, says.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct StructuredStrip {
    format: DataFormat,
    /// The facts of the last document parsed from the buffer, or `None` before
    /// the first lands.
    facts: Option<Arc<ParseFacts>>,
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
    gzip: u32,
    rule: u32,
    /// The chord with the words after it.
    key: u32,
}

/// The parts that a row of the strip keeps, past the chip, which it always
/// keeps.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Kept {
    note: bool,
    /// The gzip words and the rule after them.
    gzip: bool,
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
}

impl Measure {
    /// The parts that fit a row `width` wide, for a strip that holds the gzip
    /// words under `gzip`, or `None` for a row too narrow for the chip alone.
    ///
    /// A row too narrow for every part drops the gzip words with their rule
    /// first, then the note, then the chord. A row too narrow for the chip
    /// draws no part, so the strip never draws past its pane.
    fn kept(&self, width: u32, gzip: bool) -> Option<Kept> {
        [
            Kept {
                note: true,
                gzip,
                key: true,
            },
            Kept {
                note: true,
                gzip: false,
                key: true,
            },
            Kept {
                note: false,
                gzip: false,
                key: true,
            },
            Kept {
                note: false,
                gzip: false,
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
            + part(kept.gzip, self.gzip)
            + part(kept.gzip, self.rule)
            + part(kept.key, self.key)
    }

    /// The width of the parts `kept` at the strip's right end, the gaps
    /// between them included.
    fn tail(&self, kept: Kept) -> u32 {
        let gzip = match kept.gzip {
            true => self.gzip + self.gap + self.rule + self.gap,
            false => 0,
        };
        gzip + if kept.key { self.key } else { 0 }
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
        })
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
            gzip: buffers.read_only(editor.buffer_id) == Some(ReadOnly::Compressed),
        })),
        (Presentation::DataView, DataKind::StructuredText) => {
            Some(StripModel::Structured(StructuredStrip {
                format,
                facts: editor.parse.clone(),
            }))
        },
        (Presentation::DataView, DataKind::Table) => None,
    }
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

/// Draw the strip of `model` over `area`, the head rows its pane keeps.
///
/// Under `metrics` the strip stands at the board's px, its colors faded toward
/// the editor surface by `dim` as the pane's cells fade. Otherwise it takes the
/// first row of `area` in cells, which the pane's own fade covers.
pub(crate) fn render(
    model: &StripModel,
    area: Rect,
    metrics: Option<RowMetrics>,
    dim: f32,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    match (model, metrics.zip(Inks::of(theme, dim))) {
        (StripModel::Text(strip), Some((m, inks))) => {
            text_pixels(strip, area, m, &inks, theme, buf, scene);
        },
        (StripModel::Text(strip), None) => text_cells(strip, area, theme, buf),
        (StripModel::Structured(strip), Some((m, inks))) => {
            structured_pixels(strip, area, m, &inks, theme, buf, scene);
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
        gzip: advance(count(GZIP)),
        rule: advance(count(GAP)),
        // The chord and its words draw as one stretch of runs, whose end
        // rounds the advance of all their chars at once.
        key: advance(count(CHORD) + count(CHORD_LABEL)),
    };
    let width = u32::from(area.width) * 16;
    let col = |x: u32| u16::try_from(x).unwrap_or(u16::MAX);

    let mut placer = Placer::default();
    if let Some(kept) = measure.kept(width, strip.gzip) {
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
        if kept.gzip {
            words(&[(GZIP, ink(inks.muted))], x);
            x += measure.gzip + measure.gap;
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
/// The format word, `view`, and the view switch stand from the strip's left,
/// and the units of [`tail_units`] against its right end, parted by rules. The
/// lit word's box stands where the Text strip's chip does, with only its left
/// corners round, since it opens the switch's joined box. A strip too narrow
/// for the switch draws only its rule, and one too narrow for the whole tail
/// drops its units from the left.
fn structured_pixels(
    strip: &StructuredStrip,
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
            .map(|word| 2 * word_pad + advance(count(word)))
            .sum::<u32>();

    let mut placer = Placer::default();
    if switch_end + pad <= width {
        pixel_rows::bar(
            &mut placer,
            &m,
            area,
            &PixelBar {
                x: i16::try_from(switch_x).unwrap_or(i16::MAX),
                y: m.px(3),
                width: col(2 * word_pad + advance(count(SWITCH[0]))),
                height: m.rows16(16),
                color: inks.lit_box,
                radius: 4,
                corners: CORNER_TOP_LEFT | CORNER_BOTTOM_LEFT,
            },
            buf,
            scene,
        );

        let line = placer.line(&m, area, m.px(2), scene);
        let ink = |[r, g, b]: [u8; 3]| Style::default().fg(Color::Rgb(r, g, b));
        let bold = theme.get(scope::UI_DATA_STRIP_FORMAT).add_modifier;
        let mut words = |spans: &[(&str, Style)], x: u32| {
            pixel_rows::emit_spans(spans, col(x), scale, line, inks.muted, buf, scene);
        };
        words(&[(label, ink(inks.format).add_modifier(bold))], pad);
        words(&[(VIEW, ink(inks.muted))], view_x);
        let mut x = switch_x;
        for (nth, word) in SWITCH.into_iter().enumerate() {
            let color = if nth == 0 { inks.lit } else { inks.view };
            words(&[(word, ink(color))], x + word_pad);
            x += 2 * word_pad + advance(count(word));
        }

        let units = tail_units(strip.facts.as_deref(), ink(inks.muted), ink(inks.key));
        let widths: Vec<u32> = units
            .iter()
            .map(|unit| advance(unit.iter().map(|(text, _)| count(text)).sum()))
            .collect();
        let rule = advance(count(GAP));
        let room = width.saturating_sub(switch_end + gap + pad);
        let (first, span) = kept_tail(&widths, rule, gap, room);
        let mut x = width - pad - span;
        for (nth, (unit, unit_width)) in units[first..].iter().zip(&widths[first..]).enumerate() {
            if nth > 0 {
                let spans = [(GAP, ink(inks.gap))];
                pixel_rows::emit_spans(&spans, col(x), scale, line, inks.muted, buf, scene);
                x += rule + gap;
            }
            pixel_rows::emit_spans(unit, col(x), scale, line, inks.muted, buf, scene);
            x += unit_width + gap;
        }
    }

    rule_bar(&mut placer, &m, area, inks.rule, buf, scene);
    placer.end(scene);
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
        gzip: chars(GZIP),
        rule: chars(GAP),
        key: chars(CHORD) + chars(CHORD_LABEL),
    };
    let Some(kept) = measure.kept(u32::from(area.width), strip.gzip) else {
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
    if kept.gzip {
        buf.set_string(at(x), y, GZIP, muted);
        x += measure.gzip + measure.gap;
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
/// The row holds a blank, then the format word, `view`, and the switch a blank
/// apart, its lit word boxed with a blank each side. The units of
/// [`tail_units`] stand against the row's right end with one blank after
/// them. A row too narrow for the switch draws no part, and one too narrow for
/// the whole tail drops its units from the left.
fn structured_cells(strip: &StructuredStrip, area: Rect, theme: &Theme, buf: &mut Buffer) {
    let chars = |text: &str| text.chars().count() as u32;
    let label = strip.format.label();
    let lit = chars(SWITCH[0]) + 2;
    let switch_x = 1 + chars(label) + 1 + chars(VIEW) + 1;
    let switch_end = switch_x + lit + SWITCH[1..].iter().map(|word| 1 + chars(word)).sum::<u32>();
    let width = u32::from(area.width);
    if switch_end + 1 > width {
        return;
    }
    let muted = theme.get(scope::UI_TEXT_MUTED);
    let at = |x: u32| area.x + u16::try_from(x).unwrap_or(u16::MAX);
    let y = area.y;

    buf.set_string(at(1), y, label, theme.get(scope::UI_DATA_STRIP_FORMAT));
    buf.set_string(at(1 + chars(label) + 1), y, VIEW, muted);
    let lit_style = theme.get(scope::UI_DATA_STRIP_VIEW_LIT);
    buf.set_style(Rect::new(at(switch_x), y, lit as u16, 1), lit_style);
    buf.set_string(at(switch_x + 1), y, SWITCH[0], lit_style);
    let mut x = switch_x + lit;
    for word in &SWITCH[1..] {
        buf.set_string(at(x + 1), y, word, theme.get(scope::UI_DATA_STRIP_VIEW));
        x += 1 + chars(word);
    }

    let units = tail_units(
        strip.facts.as_deref(),
        muted,
        theme.get(scope::UI_DATA_STRIP_KEY),
    );
    let widths: Vec<u32> = units
        .iter()
        .map(|unit| unit.iter().map(|(text, _)| chars(text)).sum())
        .collect();
    let (first, span) = kept_tail(&widths, chars(GAP), 1, width.saturating_sub(switch_end + 2));
    let mut x = width - 1 - span;
    for (nth, (unit, unit_width)) in units[first..].iter().zip(&widths[first..]).enumerate() {
        if nth > 0 {
            buf.set_string(at(x), y, GAP, theme.get(scope::UI_DATA_STRIP_GAP));
            x += chars(GAP) + 1;
        }
        let mut word_x = x;
        for (text, style) in unit {
            buf.set_string(at(word_x), y, text, *style);
            word_x += chars(text);
        }
        x += unit_width + 1;
    }
}

/// The units at the right end of a Structured strip whose buffer has `facts`,
/// left to right, each a stretch of spans the strip keeps or drops whole.
///
/// Before the first document lands the tail reads `parsing` alone. After, it
/// reads the parse's status, the document's shape, and the hints, which the
/// strip parts with rules. The hints' chords draw in `key` and every other
/// word in `words`.
fn tail_units(
    facts: Option<&ParseFacts>,
    words: Style,
    key: Style,
) -> Vec<Vec<(Cow<'_, str>, Style)>> {
    let Some(facts) = facts else {
        return vec![vec![(Cow::Borrowed(PARSING), words)]];
    };
    let status = format!("parsed \u{b7} {}", table::counted(facts.errors, "error"));
    let hints = HINTS
        .iter()
        .map(|&(text, chord)| (Cow::Borrowed(text), if chord { key } else { words }))
        .collect();
    vec![
        vec![(Cow::Owned(status), words)],
        vec![(Cow::Borrowed(facts.shape.as_str()), words)],
        hints,
    ]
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
    use super::{Kept, Measure, StripModel, StructuredStrip, kept_tail, render};
    use ratatui::{buffer::Buffer, layout::Rect, style::Color};
    use std::sync::Arc;
    use stoat_state::{
        app::DEFAULT_KEYMAP, data_view::DataFormat, structured::ParseFacts, theme::Theme,
    };
    use stoat_widgets::ApcScene;

    /// The left of a json file's Structured strip in cells, whose lit word
    /// takes cells 11 through 16.
    const LEFT: &str = " json view  text  tree table";

    /// The hints at the right end of a Structured strip in cells.
    const HINT_ROW: &str = "z a fold \u{b7} ]d next error \u{b7} Space T c view";

    /// The strip keeps every part on a row 48 wide, and each narrower row
    /// drops the gzip words with their rule, then the note, then the chord.
    /// A row narrower than the chip with its pads keeps nothing.
    #[test]
    fn a_narrowing_row_drops_the_gzip_words_then_the_note_then_the_chord() {
        let measure = Measure {
            pad: 1,
            gap: 1,
            chip: 6,
            note: 10,
            gzip: 20,
            rule: 1,
            key: 5,
        };
        let kept = |note, gzip, key| Some(Kept { note, gzip, key });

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
        let buf = structured_row(120, records());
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
            [107, 106].map(|width| row_text(&structured_row(width, records()))),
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

    /// Before the first document lands the tail reads `parsing` alone.
    #[test]
    fn the_strip_reads_parsing_before_a_document() {
        assert_eq!(
            row_text(&structured_row(60, None)),
            padded(LEFT, "parsing", 60)
        );
    }

    /// A row with no blank after the switch draws no part, so the strip never
    /// draws past its pane.
    #[test]
    fn a_row_too_narrow_for_the_switch_draws_no_part() {
        assert_eq!(row_text(&structured_row(28, None)), " ".repeat(28));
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
        Some(ParseFacts {
            format: DataFormat::Json,
            errors: 0,
            warnings: 0,
            shape: "1,200 records".to_string(),
            read_only: false,
        })
    }

    /// The Structured strip of a json file whose buffer has `facts`, drawn in
    /// cells on a row `width` wide under ermine_night.
    fn structured_row(width: u16, facts: Option<ParseFacts>) -> Buffer {
        let (config, _) = stoat_config::parse(DEFAULT_KEYMAP);
        let theme = Theme::from_config(&config.expect("the shipped config parses"), "ermine_night")
            .expect("ermine_night loads");
        let model = StripModel::Structured(StructuredStrip {
            format: DataFormat::Json,
            facts: facts.map(Arc::new),
        });
        let mut buf = Buffer::empty(Rect::new(0, 0, width, 1));
        render(
            &model,
            buf.area,
            None,
            0.0,
            &theme,
            &mut buf,
            &mut ApcScene::new(),
        );
        buf
    }

    fn row_text(buf: &Buffer) -> String {
        (0..buf.area.width).map(|x| buf[(x, 0)].symbol()).collect()
    }

    /// `left` and `right` on a row `width` wide, with `right` ending one cell
    /// inside the row's right end.
    fn padded(left: &str, right: &str, width: usize) -> String {
        let room = width - left.chars().count() - right.chars().count() - 1;
        format!("{left}{}{right} ", " ".repeat(room))
    }
}
