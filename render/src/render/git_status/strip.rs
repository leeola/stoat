//! The strip row over the git status stack.
//!
//! The row leads with the view tabs and the key that switches them, then the
//! panel's look and the keys that turn its dials, and ends with the stack's
//! caption. One row cannot hold every part beside a long caption, so each part
//! carries a drop rank, and the parts of the lowest rank still shown leave
//! until the rest fit.

use super::{Painter, PAD};
use crate::render::{paint::style_rgb, text::write_str};
use ratatui::{layout::Rect, style::Style, widgets::StatefulWidget};
use stoat_state::{
    git_status::{StatusDials, StatusView},
    keymap,
    theme::{scope, Theme},
};
use stoat_widgets::{bar::Bar, text_run};

/// The board's 10 px gap between the strip's parts, in sixteenths.
const GAP: u16 = 18;

/// The board's 6 px padding at each side of a tab, in sixteenths.
const CHIP_PAD: u16 = 11;

/// The board's 2 px gap between the two tabs, in sixteenths.
const TAB_GAP: u16 = 4;

/// The rank of `Tab switch`, which leaves first, since the key line shows the
/// same key.
pub(super) const DROP_SWITCH: u8 = 0;

/// The rank of the keys that turn the dials and step the font, which leave
/// after `Tab switch`.
pub(super) const DROP_KEYS: u8 = 1;

/// The rank of the files view's path, which leaves whole after the dial keys,
/// so the strip never shows a path cut short.
pub(super) const DROP_PATH: u8 = 2;

/// The rank of the divider and the chip that shows the panel's look, which
/// leave together.
pub(super) const DROP_DIAL: u8 = 3;

/// The rank of the caption, which leaves after every other part that leaves.
pub(super) const DROP_CAPTION: u8 = 4;

/// The rank of a part that never leaves, as the tabs do not.
pub(super) const KEEP: u8 = u8::MAX;

/// One part of the strip row, its text in one or more styles.
pub(super) struct Part {
    pub(super) spans: Vec<(String, Style)>,
    /// The style whose background boxes the part, as the lit tab's chip does.
    pub(super) chip: Option<Style>,
    /// Whether the text stands a chip's padding in from each side, with a box
    /// or without one, so the two tabs keep one padding whichever is lit.
    pub(super) padded: bool,
    /// Whether the part follows the part before it at the tabs' gap rather
    /// than the strip's.
    pub(super) tight: bool,
    /// Whether the part stands against the row's right end.
    pub(super) right: bool,
    /// The part's drop rank. The parts of the lowest rank still shown leave
    /// first, and a part of rank [`KEEP`] never leaves.
    pub(super) drop: u8,
}

impl Part {
    /// A left part of `spans` ranked `drop`, with no box and no padding.
    pub(super) fn plain(spans: Vec<(String, Style)>, drop: u8) -> Self {
        Self {
            spans,
            chip: None,
            padded: false,
            tight: false,
            right: false,
            drop,
        }
    }
}

/// The strip's spacing in sixteenths, for a live paint or a cell one.
struct Metrics {
    gap: u16,
    tab_gap: u16,
    pad: u16,
    /// The room the right parts leave after them, short of the row's end.
    edge: u16,
    /// The text runs' scale, or `None` for cell text at a cell a char.
    scale: Option<u16>,
}

impl Metrics {
    /// The board's spacing for text runs at `scale`.
    fn live(scale: u16) -> Self {
        Self {
            gap: GAP,
            tab_gap: TAB_GAP,
            pad: CHIP_PAD,
            edge: PAD,
            scale: Some(scale),
        }
    }

    /// The spacing of a cell paint, a cell between parts and around a tab's
    /// text, and none between the tabs.
    fn cells() -> Self {
        Self {
            gap: 16,
            tab_gap: 0,
            pad: 16,
            edge: 0,
            scale: None,
        }
    }

    /// The sixteenths `part` takes, its text and its padding.
    fn width(&self, part: &Part) -> u16 {
        let text: u16 = part.spans.iter().map(|(text, _)| self.advance(text)).sum();
        match part.padded {
            true => text + 2 * self.pad,
            false => text,
        }
    }

    /// The sixteenths `text` advances.
    fn advance(&self, text: &str) -> u16 {
        let chars = text.chars().count();
        match self.scale {
            Some(scale) => text_run::advance_sixteenths(chars, scale),
            None => u16::try_from(chars * 16).unwrap_or(u16::MAX),
        }
    }

    /// The gap before `part` when a left part stands before it.
    fn lead(&self, part: &Part) -> u16 {
        match part.tight {
            true => self.tab_gap,
            false => self.gap,
        }
    }
}

/// The view tabs, the one `view` shows on a `ui.chip` box and the other
/// muted, and then `Tab switch`.
pub(super) fn tab_parts(view: StatusView, theme: &Theme) -> Vec<Part> {
    let chip = theme.get(scope::UI_CHIP);
    let muted = theme.get(scope::UI_TEXT_MUTED);
    let tab = |label: &str, shows: StatusView, tight: bool| {
        let lit = shows == view;
        let style = match lit {
            true => Style {
                fg: chip.fg,
                ..Style::default()
            },
            false => muted,
        };
        Part {
            spans: vec![(label.to_owned(), style)],
            chip: lit.then_some(chip),
            padded: true,
            tight,
            right: false,
            drop: KEEP,
        }
    };

    vec![
        tab("changes", StatusView::Changes, false),
        tab("files", StatusView::Files, true),
        Part::plain(
            vec![
                ("Tab".to_owned(), theme.get(scope::UI_KEY_LABEL)),
                (" switch".to_owned(), muted),
            ],
            DROP_SWITCH,
        ),
    ]
}

/// The divider in the modal's border color, the chip that shows the look of
/// `dials`, and the keys that turn the dials and step the font.
///
/// The dial keys take the platform modifier's label, as the key hints do. The
/// font chords are Ctrl on every platform.
pub(super) fn dial_parts(dials: StatusDials, theme: &Theme) -> Vec<Part> {
    let chip = theme.get(scope::UI_CHIP);
    let key = theme.get(scope::UI_KEY_LABEL);
    let muted = theme.get(scope::UI_TEXT_MUTED);
    let border = Style {
        fg: theme.get(scope::UI_MODAL_PICKER).fg,
        ..Style::default()
    };
    let label = Style {
        fg: chip.fg,
        ..Style::default()
    };
    let modifier = keymap::platform_modifier_label(cfg!(target_os = "macos"));

    vec![
        Part::plain(vec![("\u{2502}".to_owned(), border)], DROP_DIAL),
        Part {
            chip: Some(chip),
            padded: true,
            ..Part::plain(vec![(dials.label().to_owned(), label)], DROP_DIAL)
        },
        Part::plain(
            vec![
                (format!("{modifier}-9"), key),
                (" \u{b7} ".to_owned(), muted),
                (format!("{modifier}-0"), key),
                (" syntax \u{b7} ".to_owned(), muted),
                ("C-_ C-+".to_owned(), key),
                (" size".to_owned(), muted),
            ],
            DROP_KEYS,
        ),
    ]
}

/// Paint `parts` into `row`, the left parts from its left end and the right
/// parts against its right end, less the parts the row has no room for.
///
/// A live paint boxes a chip part on a rounded bar and writes text runs at the
/// Caption scale. A cell paint writes cell text a cell apart, and a chip part
/// takes its chip's style on every cell it covers.
pub(super) fn paint(painter: &mut Painter<'_>, row: Rect, parts: &[Part]) {
    let metrics = match painter.live {
        true => Metrics::live(painter.caption),
        false => Metrics::cells(),
    };
    let widths: Vec<u16> = parts.iter().map(|part| metrics.width(part)).collect();
    let room = row.width * 16;
    let keep = kept(parts, &widths, room, &metrics);

    let mut col = 0;
    for (at, (part, width)) in shown(parts, &widths, &keep)
        .filter(|(part, _)| !part.right)
        .enumerate()
    {
        if at > 0 {
            col += metrics.lead(part);
        }
        draw(painter, row, col, part, width, &metrics);
        col += width;
    }

    let right: u16 = shown(parts, &widths, &keep)
        .filter(|(part, _)| part.right)
        .map(|(_, width)| width)
        .sum();
    let mut col = room.saturating_sub(right + metrics.edge);
    for (part, width) in shown(parts, &widths, &keep).filter(|(part, _)| part.right) {
        draw(painter, row, col, part, width, &metrics);
        col += width;
    }
}

/// Which of `parts`, each `widths` sixteenths wide, the `room` sixteenths of
/// the row hold.
///
/// Every part starts kept. While the kept parts overrun the row, every part of
/// the lowest rank still kept leaves at once. The parts of rank [`KEEP`] stay
/// even when they alone overrun it.
fn kept(parts: &[Part], widths: &[u16], room: u16, metrics: &Metrics) -> Vec<bool> {
    let mut keep = vec![true; parts.len()];
    while span(parts, widths, &keep, metrics) > room {
        let lowest = shown(parts, widths, &keep)
            .map(|(part, _)| part.drop)
            .filter(|&drop| drop != KEEP)
            .min();
        let Some(lowest) = lowest else {
            break;
        };
        for (kept, part) in keep.iter_mut().zip(parts) {
            *kept &= part.drop != lowest;
        }
    }
    keep
}

/// The sixteenths the kept parts take across the row, with the gaps between
/// them and the room the right parts leave after them.
fn span(parts: &[Part], widths: &[u16], keep: &[bool], metrics: &Metrics) -> u16 {
    let (mut left, mut right) = (None, None);
    for (part, width) in shown(parts, widths, keep) {
        match part.right {
            true => right = Some(right.unwrap_or(0) + width),
            false => left = Some(left.map_or(width, |left| left + metrics.lead(part) + width)),
        }
    }

    match (left, right) {
        (Some(left), Some(right)) => left + metrics.gap + right + metrics.edge,
        (Some(left), None) => left,
        (None, Some(right)) => right + metrics.edge,
        (None, None) => 0,
    }
}

/// The kept parts of `parts`, each with its width.
fn shown<'a>(
    parts: &'a [Part],
    widths: &'a [u16],
    keep: &'a [bool],
) -> impl Iterator<Item = (&'a Part, u16)> {
    parts
        .iter()
        .zip(widths)
        .zip(keep)
        .filter(|(_, kept)| **kept)
        .map(|((part, width), _)| (part, *width))
}

/// Draw `part`, `width` sixteenths wide, `col` sixteenths into `row`.
///
/// A chip whose background is not RGB draws no box and keeps its text.
fn draw(
    painter: &mut Painter<'_>,
    row: Rect,
    col: u16,
    part: &Part,
    width: u16,
    metrics: &Metrics,
) {
    let fill = part.chip.and_then(|chip| style_rgb(chip.bg));
    match (painter.live, part.chip) {
        (true, _) => {
            if let Some(color) = fill {
                Bar {
                    x: i16::try_from(col).unwrap_or(i16::MAX),
                    y: 0,
                    width,
                    height: 16,
                    color,
                    radius: 4,
                    corners: 0,
                }
                .render(row, painter.buf, painter.scene);
            }
        },
        (false, Some(chip)) => {
            for x in row.x + col / 16..row.x + (col + width) / 16 {
                write_str(painter.buf, x, row.y, " ", chip);
            }
        },
        (false, None) => {},
    }

    let mut at = match part.padded {
        true => col + metrics.pad,
        false => col,
    };
    for (text, style) in &part.spans {
        if painter.live {
            painter.run(row, at, painter.caption, text, *style, fill);
        } else {
            write_str(painter.buf, row.x + at / 16, row.y, text, *style);
        }
        at += metrics.advance(text);
    }
}

#[cfg(test)]
mod tests {
    use super::{kept, Metrics, Part, DROP_CAPTION, DROP_DIAL, DROP_KEYS, DROP_SWITCH, KEEP};

    /// A part of no text, ranked `drop`.
    fn part(drop: u8, tight: bool, right: bool) -> Part {
        Part {
            spans: Vec::new(),
            chip: None,
            padded: false,
            tight,
            right,
            drop,
        }
    }

    /// The parts leave in rank order, lowest first, until the rest fit, which
    /// neither their width nor their place decides. The tabs stay when they
    /// alone overrun the row.
    #[test]
    fn parts_leave_lowest_rank_first_until_the_row_fits() {
        let parts = [
            part(KEEP, false, false),
            part(KEEP, true, false),
            part(DROP_SWITCH, false, false),
            part(DROP_DIAL, false, false),
            part(DROP_KEYS, false, false),
            part(DROP_CAPTION, false, true),
        ];
        let widths = [100, 80, 150, 200, 400, 300];
        let metrics = Metrics::live(216);

        assert_eq!(
            [2000, 1300, 900, 600, 150].map(|room| kept(&parts, &widths, room, &metrics)),
            [
                [true, true, true, true, true, true],
                [true, true, false, true, true, true],
                [true, true, false, true, false, true],
                [true, true, false, false, false, true],
                [true, true, false, false, false, false],
            ]
            .map(Vec::from),
        );
    }

    /// Every part of a rank leaves with the first of them, though the row
    /// would hold the rest with one of them gone.
    #[test]
    fn a_rank_leaves_whole() {
        let parts = [
            part(KEEP, false, false),
            part(DROP_KEYS, false, false),
            part(DROP_KEYS, false, false),
        ];

        assert_eq!(
            kept(&parts, &[100, 100, 100], 250, &Metrics::live(216)),
            [true, false, false],
        );
    }
}
