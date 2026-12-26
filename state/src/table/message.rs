//! What the head of a query hosted over a file's text says of the query's last
//! run, in a block under its chip row.
//!
//! A query that does not parse gives no rows, so the text under the head stays as
//! the run before shaped it, and nothing in it tells the reader what is wrong. The
//! JsonQueryErrors board words the reason between the chip row and the text. The
//! words and the scopes they draw in come from here, so that one painter draws the
//! block of any reason.

use crate::{structured::FIX_CHORD, table::TableState, theme::scope};
use std::borrow::Cow;
use stoat_kit::diag::Code;

/// A run of text and the theme scope whose foreground it draws in.
pub type Run = (Cow<'static, str>, Cow<'static, str>);

/// One line of a [`HeadMessage`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MessageLine {
    /// The words of the line, its runs edge to edge.
    pub runs: Vec<Run>,
    /// The chord that repairs the query and what it does, such as
    /// `Space T a use ==`, which draws as a fix chip after the runs, or `None` for a
    /// line that offers no key.
    pub chip: Option<String>,
}

/// The block that a hosted head keeps between its chip row and the file's text.
///
/// It is measured in the px of the board that draws it. A cell terminal gives each
/// line a row and leaves the pads out.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HeadMessage {
    /// The board px over the first line and under the last.
    pub pad: [u16; 2],
    /// The board px from the top of a line to the top of the next.
    pub pitch: u16,
    pub lines: Vec<MessageLine>,
}

impl HeadMessage {
    /// The board px that the block takes from the text, its pads included.
    pub fn px(&self) -> u16 {
        let lines = u16::try_from(self.lines.len()).unwrap_or(u16::MAX);
        let [over, under] = self.pad;
        self.pitch
            .saturating_mul(lines)
            .saturating_add(over)
            .saturating_add(under)
    }
}

impl TableState {
    /// The block that the head of the table's hosted query shows for its last run,
    /// or `None` for a run that it has nothing to say of there.
    ///
    /// A query that does not parse reads where parsing stopped, by the line and the
    /// column of the text the run read, and why. A fix with an edit adds the chord
    /// that applies it. The block stands for as long as [`Self::refusal`] answers the
    /// run's refusal, so it holds still while the next run is out.
    ///
    /// Any other refusal has a place of its own, in the head's query box or in a box
    /// under the text.
    pub fn head_message(&self) -> Option<HeadMessage> {
        let refusal = self
            .refusal()
            .filter(|refusal| refusal.code == Code::Syntax)?;
        let (line, column) = self.refused_at?;
        let reason = format!(" {line}:{column} \u{b7} {}", refusal.message);
        let fix = refusal.fix.as_ref().filter(|fix| fix.edit.is_some());

        Some(HeadMessage {
            pad: [6, 8],
            pitch: 18,
            lines: vec![MessageLine {
                runs: vec![
                    ("\u{25cf} parse".into(), scope::UI_DIAGNOSTIC_ERROR.into()),
                    (reason.into(), scope::UI_TEXT_DIM.into()),
                ],
                chip: fix.map(|fix| format!("{FIX_CHORD} {}", fix.label)),
            }],
        })
    }
}

/// The line and the column of byte `offset` in `text`, each counted from one and the
/// column in chars.
///
/// An offset past the text reads as the text's end, and one inside a char as the
/// char's start.
pub(super) fn place(text: &str, offset: u32) -> (usize, usize) {
    let offset = usize::try_from(offset).unwrap_or(usize::MAX);
    let before = &text[..text.floor_char_boundary(offset)];
    let start = before.rfind('\n').map_or(0, |end| end + 1);

    (
        before.matches('\n').count() + 1,
        before[start..].chars().count() + 1,
    )
}

#[cfg(test)]
mod tests {
    use super::place;

    #[test]
    fn a_place_counts_lines_and_chars_from_one() {
        assert_eq!(
            [
                place("ab\ncd", 4),
                place("", 0),
                place("\u{e9}x", 9),
                place("\u{e9}x", 1),
                place("ab\n\ncd", 4),
            ],
            [(2, 2), (1, 1), (1, 3), (1, 1), (3, 1)],
        );
    }
}
