//! The header strip of a data file shown as Text.
//!
//! A data file opens in Data View, and the reader can flip its buffer to plain
//! Text. Text shows every byte as written, so a strip at the head of the pane
//! says what the text leaves out of Data View and which chord returns to it. A
//! gzip file's text is a decompressed copy held in memory, which the strip
//! says too, in place of the ring a read-only pane draws around its text.
//!
//! Under pixel rows the strip, its chip, and its rule stand at the board's px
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
    collections::BTreeMap,
    hash::{DefaultHasher, Hash, Hasher},
};
use stoat_config::DataOpen;
use stoat_state::{
    buffer_registry::{BufferRegistry, ReadOnly},
    data_view::{self, DataFormat, DataKind, Presentation},
    editor_state::EditorState,
    theme::{Theme, TypeRole, scope},
};
use stoat_widgets::{ApcScene, text_run};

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

/// What the strip over a pane says, which the pane's cache key holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct StripModel {
    /// What the text leaves out of Data View, by the file's kind.
    note: &'static str,
    /// Whether the buffer is a gzip file's decompressed text, which the strip
    /// calls read only.
    gzip: bool,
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
        Some(Inks {
            chip: ink(chip.fg)?,
            chip_box: ink(chip.bg)?,
            rule: ink(theme.get(scope::UI_DATA_STRIP_RULE).fg)?,
            gap: ink(theme.get(scope::UI_DATA_STRIP_GAP).fg)?,
            key: ink(theme.get(scope::UI_DATA_STRIP_KEY).fg)?,
            muted: ink(theme.get(scope::UI_TEXT_MUTED).fg)?,
        })
    }
}

/// The strip that `editor`'s pane draws, or `None` for a pane with none.
///
/// A plain editor of a data file that shows as Text draws the strip.
pub(crate) fn model(
    editor: &EditorState,
    buffers: &BufferRegistry,
    open: &BTreeMap<String, DataOpen>,
) -> Option<StripModel> {
    let (format, shown) = presented(editor, buffers, open)?;
    if shown != Presentation::Text {
        return None;
    }

    Some(StripModel {
        note: match format.kind() {
            DataKind::Table => TABLE_NOTE,
            DataKind::StructuredText => STRUCTURED_NOTE,
        },
        gzip: buffers.read_only(editor.buffer_id) == Some(ReadOnly::Compressed),
    })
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
    match metrics.zip(Inks::of(theme, dim)) {
        Some((metrics, inks)) => pixel_strip(model, area, metrics, &inks, theme, buf, scene),
        None => cell_strip(model, area, theme, buf),
    }
}

/// Draw the strip of `model` over `area` in px at `m`.
///
/// The chip's box stands 3 px down and 16 px tall, centered in the 22 px strip
/// as the board's 18 px line is, and the rule takes the px under the strip.
/// The words draw at the caption scale.
fn pixel_strip(
    model: &StripModel,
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
        note: advance(count(model.note)),
        gzip: advance(count(GZIP)),
        rule: advance(count(GAP)),
        // The chord and its words draw as one stretch of runs, whose end
        // rounds the advance of all their chars at once.
        key: advance(count(CHORD) + count(CHORD_LABEL)),
    };
    let width = u32::from(area.width) * 16;
    let col = |x: u32| u16::try_from(x).unwrap_or(u16::MAX);

    let mut placer = Placer::default();
    if let Some(kept) = measure.kept(width, model.gzip) {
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
                &[(model.note, ink(inks.muted))],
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

    pixel_rows::bar(
        &mut placer,
        &m,
        area,
        &PixelBar {
            x: 0,
            y: m.px(22),
            width: col(width),
            height: m.rows16(1),
            color: inks.rule,
            radius: 0,
            corners: 0,
        },
        buf,
        scene,
    );
    placer.end(scene);
}

/// Draw the strip of `model` on the first row of `area` in cells.
///
/// The row holds a blank, the chip, a blank, and the note, and the tail stands
/// against the row's right end with one blank after it.
fn cell_strip(model: &StripModel, area: Rect, theme: &Theme, buf: &mut Buffer) {
    let chars = |text: &str| text.chars().count() as u32;
    let measure = Measure {
        pad: 1,
        gap: 1,
        chip: chars(CHIP) + 2,
        note: chars(model.note),
        gzip: chars(GZIP),
        rule: chars(GAP),
        key: chars(CHORD) + chars(CHORD_LABEL),
    };
    let Some(kept) = measure.kept(u32::from(area.width), model.gzip) else {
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
            model.note,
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

#[cfg(test)]
mod tests {
    use super::{Kept, Measure};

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
}
