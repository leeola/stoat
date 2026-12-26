//! What the head of a query hosted over a file's text says of the query's last
//! run, in a block under its chip row.
//!
//! A query that does not parse gives no rows, so the text under the head stays as
//! the run before shaped it, and nothing in it tells the reader what is wrong. The
//! JsonQueryErrors board words the reason between the chip row and the text. The
//! words and the scopes they draw in come from here, so that one painter draws the
//! block of any reason.

use crate::{
    buffer_registry::BufferRegistry,
    editor_state::EditorId,
    structured::FIX_CHORD,
    table::{self, TableId, TableState},
    theme::scope,
};
use slotmap::SlotMap;
use std::borrow::Cow;
use stoat_kit::diag::{Code, Diagnostic};

/// A run of text and the theme scope whose foreground it draws in.
pub type Run = (Cow<'static, str>, Cow<'static, str>);

/// One line that a hosted head says of its query's last run.
///
/// The lines of a [`HeadMessage`] stand under the chip row. A refusal that it leaves out
/// reads in a line of the query box, and so does what a `set` writes.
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
        let refusal = self.parse_refusal()?;
        let (line, column) = self.refused_at?;
        let reason = format!(" {line}:{column} \u{b7} {}", refusal.message);

        Some(HeadMessage {
            pad: [6, 8],
            pitch: 18,
            lines: vec![MessageLine {
                runs: vec![
                    ("\u{25cf} parse".into(), scope::UI_DIAGNOSTIC_ERROR.into()),
                    (reason.into(), scope::UI_TEXT_DIM.into()),
                ],
                chip: fix_chip(refusal),
            }],
        })
    }

    /// Why the query of the table's last run does not parse, or `None` for a query that
    /// parses, also where its run was refused.
    ///
    /// It holds still while the next run is out, as [`Self::refusal`] does.
    pub fn parse_refusal(&self) -> Option<&Diagnostic> {
        self.refusal()
            .filter(|refusal| refusal.code == Code::Syntax)
    }
}

/// Whether the text of `editor` stands as an earlier run left it, under a hosted query
/// that does not parse.
///
/// The JsonQueryErrors board keeps the last good result in view and dims it until the
/// query parses. The blank query's run ends in the whole text, so the first query that is
/// typed over a file holds that.
///
/// A query that parses holds nothing, also where its run was refused. Nor does a query over
/// a file that no run has ended on, since the text under it is no result.
pub fn holds_result(
    tables: &SlotMap<TableId, TableState>,
    buffers: &BufferRegistry,
    editor: EditorId,
) -> bool {
    table::hosted_head(tables, buffers, editor).is_some_and(|id| {
        let table = &tables[id];
        table.parse_refusal().is_some() && table.query_facts().is_some()
    })
}

/// The words of the chip that offers the fix of `refusal`, such as `Space T a use ==`, or
/// `None` where the chord has no edit to apply.
///
/// A fix without an edit leaves a choice to the reader, such as a name for an alias, so no
/// key makes it.
pub fn fix_chip(refusal: &Diagnostic) -> Option<String> {
    let fix = refusal.fix.as_ref().filter(|fix| fix.edit.is_some())?;
    Some(format!("{FIX_CHORD} {}", fix.label))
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
