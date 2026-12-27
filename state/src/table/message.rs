//! What the head of a query hosted over a file's text says of the query's last
//! run, in a block under its chip row.
//!
//! A query that does not parse gives no rows, so the text under the head stays as
//! the run before shaped it, and nothing in it tells the reader what is wrong. An
//! apply over a file that changed under its preview writes nothing, and the text
//! does not show that either. A query that keeps no record leaves a text without any, which
//! does not tell which of its steps to look at. A test for null leaves out the records that
//! lack its path, and the text of those it kept does not tell that there are others. A step
//! that reads all of a large file gives the right rows, and those do not tell which step makes
//! the reader wait.
//!
//! The JsonQueryErrors and the JsonQueryLarge boards put the reason between the chip row and
//! the text. The words and the scopes they draw in come from here, so that one painter draws
//! the block of any reason.

use crate::{
    buffer_registry::BufferRegistry,
    cell_text,
    editor_state::EditorId,
    kit_syntax,
    structured::FIX_CHORD,
    table::{
        self, TableId, TableState,
        report::{Missing, RunReport},
        values::ValueCounts,
    },
    theme::scope,
};
use slotmap::SlotMap;
use std::{borrow::Cow, iter};
use stoat_kit::diag::{Code, Diagnostic, Fix};

/// The runs of the line that gives the keys over a preview that its file outran, each in
/// its scope's foreground. One key runs the query again, and the other drops the preview.
///
/// The chord spells out `RunQueryAgain`'s binding in the data chord, so a rebinding of it
/// has to change it here too.
const RERUN: [(&str, &str); 4] = [
    ("Space T r", scope::UI_DATA_STRIP_KEY),
    (" re-run the preview \u{b7} ", scope::UI_TEXT_DIM),
    ("Esc", scope::UI_DATA_STRIP_KEY),
    (" drop it", scope::UI_TEXT_DIM),
];

/// The chord that shows the skipped records in the text, or hides them again.
///
/// It spells out `ToggleSkippedRecords`'s binding in the data chord, so a rebinding of it
/// has to change it here too.
const SKIPPED_CHORD: &str = "Space T k";

/// The words ahead of the filter that keeps the records without a path beside the null ones.
const TO_INCLUDE: &str = "missing equals nothing; to include them: ";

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
    /// The count that belongs to the words, or `None` for a line with none.
    ///
    /// It draws in a column of its own after the words, in which the counts of the lines under
    /// each other end at the same place.
    pub count: Option<Run>,
    /// The chord that repairs the query and what it does, such as
    /// `Space T a use ==`, which draws as a fix chip after the runs, or `None` for a
    /// line that offers no key or gives its keys in the runs.
    pub chip: Option<String>,
}

impl MessageLine {
    /// The line that reads `runs` alone, with no count and no chip.
    pub fn of(runs: Vec<Run>) -> MessageLine {
        MessageLine {
            runs,
            count: None,
            chip: None,
        }
    }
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

/// What the block says of a run that was not refused.
enum Subject<'a> {
    Missing(&'a Missing),
    Steps(&'a RunReport),
    Warning(&'a Diagnostic),
}

impl TableState {
    /// The block that the head of the table's hosted query shows for its last run,
    /// or `None` for a run that it has nothing to say of there.
    ///
    /// A query that does not parse reads where parsing stopped, by the line and the
    /// column of the text the run read, and why. A fix with an edit adds the chord
    /// that applies it.
    ///
    /// A preview whose file changed before the apply reads the line that changed. A
    /// second line gives the keys that run the query again and that drop the preview.
    ///
    /// A query whose null test left out the records without its path counts them, after the
    /// null ones that it kept. A second line reads the filter that keeps both, with the chord
    /// that writes it as long as the run offers that edit.
    ///
    /// Any other query that kept no record reads its source and its steps, a line each with
    /// the count of the records it left, down to the first that left none. The line under
    /// them says that nothing matches. Where that step is a filter which compares a path,
    /// the line goes on with the values that the records hold there, once the run has
    /// counted them.
    ///
    /// A run that warns of a step which reads all of a large file, or which takes most of the
    /// run's time, reads the first of its warnings in one line. The chord that applies the fix
    /// ends it. Where the chord has no edit to apply, the words of the fix end the message
    /// instead. The counts of the same run take its place, while the counts of a run before
    /// give way to it.
    ///
    /// The block stands for as long as [`Self::refusal`] answers the run's refusal,
    /// [`Self::run_report`] the report of the run, or [`table::TableResult::warnings`] what it
    /// warned of, so it holds still until the next run has something to say, shows a match in
    /// the text, or is stopped. Any other refusal has a place of its own, in the head's query
    /// box or in a box under the text.
    pub fn head_message(&self) -> Option<HeadMessage> {
        let Some(refusal) = self.refusal() else {
            return match self.subject()? {
                Subject::Missing(missing) => missing_block(missing, self.head_fix()),
                Subject::Steps(report) => Some(step_block(report)),
                Subject::Warning(warning) => Some(warning_block(warning, self.warned_fix())),
            };
        };
        if !in_block(refusal.code) {
            return None;
        }
        let (over, lines) = match refusal.code {
            Code::Stale => (8, stale_lines(refusal)),
            _ => (6, vec![parse_line(refusal, self.refused_at?)]),
        };

        Some(HeadMessage {
            pad: [over, 8],
            pitch: 18,
            lines,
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

    /// What the block says while no refusal stands, or `None` where it has nothing to say.
    ///
    /// The counts of a run come ahead of what it warned of, since they tell of its rows. A
    /// run warns before it counts, so while the counts are of a run before, the warning is the
    /// newer of the two and comes first.
    fn subject(&self) -> Option<Subject<'_>> {
        let warned = self.result.warnings.first().map(Subject::Warning);
        let counted = self.run_report().and_then(|report| match &report.missing {
            Some(missing) => Some(Subject::Missing(missing)),
            None => (!report.steps.is_empty()).then_some(Subject::Steps(report)),
        });

        match self.report_outrun {
            true => warned.or(counted),
            false => counted.or(warned),
        }
    }

    /// The repair of the table's query that its last run offers as an edit, or `None` for a
    /// run with none.
    ///
    /// A run that was not refused can have several, and one key applies them. The one that
    /// belongs to the block of [`Self::head_message`] comes first, since the block stands over
    /// the comparison at the foot of the pane.
    ///
    /// The query can hold another text than that run read, so [`Self::query_fix`] checks for
    /// that before it answers the edit.
    pub(super) fn head_fix(&self) -> Option<&Fix> {
        if !self.result.diagnostics.is_empty() {
            return self.refusal()?.fix.as_ref().filter(writes);
        }

        let shown = match self.subject() {
            Some(Subject::Missing(missing)) => Some(&missing.fix),
            Some(Subject::Warning(warning)) => warning.fix.as_ref(),
            Some(Subject::Steps(_)) | None => None,
        };
        let cast = self.run_report().and_then(|report| report.cast.as_ref());
        shown.filter(writes).or(cast.filter(writes))
    }

    /// The repair of what the block of [`Self::head_message`] warns of, or `None` for a block
    /// of anything else, for a refused run, and for a warning that no edit repairs.
    ///
    /// A run warns ahead of its rows, so the repair stands while the run is out. An edit holds
    /// the offsets of the text that its run read, so there is none until the run that is out
    /// has dropped the warnings of the run before.
    pub(super) fn warned_fix(&self) -> Option<&Fix> {
        let own = self.pending.as_ref().is_none_or(|pending| pending.cleared);
        match self.subject()? {
            Subject::Warning(warning) if own && self.result.diagnostics.is_empty() => {
                warning.fix.as_ref().filter(writes)
            },
            _ => None,
        }
    }

    /// The lines at the foot of the pane that hosts the table's query, which count the
    /// records that the last run could not judge, or none for a run that judged them all.
    ///
    /// The first counts the records that matched, where the run has a count of them, and
    /// then the skipped ones by the reason. A second gives the key that shows them in the
    /// text or hides them again, where the text can show them, and then the fix key and the
    /// comparison that reads them. It leaves off after a refused run, since the text keeps
    /// its shape then and the fix key repairs the refusal.
    ///
    /// The second line leaves the fix key and the comparison out where the block of
    /// [`Self::head_message`] offers another repair by that key.
    ///
    /// The lines hold still while the next run is out, as [`Self::run_report`] does.
    pub fn foot_lines(&self) -> Vec<MessageLine> {
        let report = self.run_report();
        let Some(report) = report.filter(|report| !report.skipped.is_empty()) else {
            return Vec::new();
        };

        let mut lines = vec![count_line(report)];
        if self.result.diagnostics.is_empty() {
            let cast = self
                .head_fix()
                .filter(|&fix| report.cast.as_ref() == Some(fix));
            let keys: Vec<Vec<Run>> = self
                .skips_shown()
                .map(toggle_runs)
                .into_iter()
                .chain(cast.and_then(cast_runs))
                .collect();
            lines.extend((!keys.is_empty()).then(|| foot_line(&keys)));
        }
        lines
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
/// a file that no run has ended on, since the text under it is no result, but for the matches
/// that a run had found there before its end.
pub fn holds_result(
    tables: &SlotMap<TableId, TableState>,
    buffers: &BufferRegistry,
    editor: EditorId,
) -> bool {
    table::hosted_head(tables, buffers, editor).is_some_and(|id| {
        let table = &tables[id];
        let result = table.query_facts().is_some() || table.shows_partial();
        table.parse_refusal().is_some() && result
    })
}

/// Whether a refusal with `code` reads in the block of [`TableState::head_message`], and so
/// on no line of the head's query box.
pub fn in_block(code: Code) -> bool {
    matches!(code, Code::Syntax | Code::Stale)
}

/// The words of the chip that offers the fix of `refusal`, such as `Space T a use ==`, or
/// `None` where the chord has no edit to apply.
///
/// A fix without an edit leaves a choice to the reader, such as a name for an alias, so no
/// key makes it.
pub fn fix_chip(refusal: &Diagnostic) -> Option<String> {
    refusal.fix.as_ref().filter(writes).map(chip_words)
}

/// Whether the fix key can apply `fix`, which takes an edit.
fn writes(fix: &&Fix) -> bool {
    fix.edit.is_some()
}

/// The words of the chip that offers `fix`, its key and what it does.
fn chip_words(fix: &Fix) -> String {
    format!("{FIX_CHORD} {}", fix.label)
}

/// The line that says why a query does not parse, by the line and the column that
/// parsing stopped at.
fn parse_line(refusal: &Diagnostic, (line, column): (usize, usize)) -> MessageLine {
    let reason = format!(" {line}:{column} \u{b7} {}", refusal.message);
    MessageLine {
        runs: vec![
            ("\u{25cf} parse".into(), scope::UI_DIAGNOSTIC_ERROR.into()),
            (reason.into(), scope::UI_TEXT_DIM.into()),
        ],
        count: None,
        chip: fix_chip(refusal),
    }
}

/// The lines over a preview that its file outran, what changed and then [`RERUN`].
fn stale_lines(refusal: &Diagnostic) -> Vec<MessageLine> {
    let opening = format!("\u{25cf} {}", refusal.code.as_str());
    let reason = format!(" {}", refusal.message);
    let changed = vec![
        (opening.into(), scope::UI_DIAGNOSTIC_ERROR.into()),
        (reason.into(), scope::UI_TEXT_DIM.into()),
    ];
    let keys = RERUN.map(|(text, scope)| (text.into(), scope.into()));

    [changed, keys.into()].map(MessageLine::of).into()
}

/// The block under a query whose null test left the records of `missing` out, or `None` where
/// no edit adds them.
///
/// The first line counts them after the ones that are null at the path, or alone where the
/// run has no count of those. The second reads the filter that keeps both, and ends in the
/// chip of `fix`, the repair that the fix key applies.
fn missing_block(missing: &Missing, fix: Option<&Fix>) -> Option<HeadMessage> {
    let nulls = missing.nulls.map(|nulls| -> Vec<Run> {
        vec![
            (grouped(nulls).into(), scope::UI_TEXT.into()),
            (" matched (null) \u{b7} ".into(), scope::UI_TEXT_DIM.into()),
        ]
    });
    let (have, close) = match missing.count {
        1 => ("record has", " and is not null"),
        _ => ("records have", " and are not null"),
    };
    let left_out = format!(
        "{} {have} no {} at all",
        grouped(missing.count),
        missing.path
    );
    let counted = nulls.into_iter().flatten().chain([
        (left_out.into(), scope::UI_TABLE_CELL_MIXED.into()),
        (close.into(), scope::UI_TEXT_DIM.into()),
    ]);

    let filter = format!("filter {}", bare_edit(&missing.fix)?);
    let advice = iter::once((TO_INCLUDE.into(), scope::UI_TEXT_MUTED.into()))
        .chain(kit_syntax::runs(&filter));

    Some(HeadMessage {
        pad: [6, 8],
        pitch: 18,
        lines: vec![
            MessageLine::of(counted.collect()),
            MessageLine {
                chip: fix.map(chip_words),
                ..MessageLine::of(advice.collect())
            },
        ],
    })
}

/// The block over what a run warned of, a line that ends in the chip of `fix`, the repair of
/// `warning` that the fix key applies.
///
/// Where the key applies none, the words of the warning's own fix end the message, since the
/// reader then has to make that repair by hand.
fn warning_block(warning: &Diagnostic, fix: Option<&Fix>) -> HeadMessage {
    let code = format!("\u{25cf} {}", warning.code.as_str());
    let message = match (fix, &warning.fix) {
        (None, Some(by_hand)) => {
            format!(" \u{b7} {} \u{b7} {}", warning.message, by_hand.label)
        },
        _ => format!(" \u{b7} {}", warning.message),
    };

    HeadMessage {
        pad: [4, 6],
        pitch: 18,
        lines: vec![MessageLine {
            chip: fix.map(chip_words),
            ..MessageLine::of(vec![
                (code.into(), scope::UI_DIAGNOSTIC_WARNING.into()),
                (message.into(), scope::UI_TEXT_DIM.into()),
            ])
        }],
    }
}

/// The block under a query that kept no record, a line for each of the [`RunReport::steps`]
/// of its `report`, and one that says so and goes on with the [`RunReport::values`].
///
/// A count of 0 draws as an error does, since its step is the one that emptied the result.
fn step_block(report: &RunReport) -> HeadMessage {
    let closing: Vec<Run> = iter::once(("no matches".into(), scope::UI_TEXT_MUTED.into()))
        .chain(report.values.iter().flat_map(value_runs))
        .collect();
    let counted = report.steps.iter().map(|(text, count)| MessageLine {
        count: count.map(|count| {
            let ink = match count {
                0 => scope::UI_DIAGNOSTIC_ERROR,
                _ => scope::UI_TEXT,
            };
            (grouped(count).into(), ink.into())
        }),
        ..MessageLine::of(vec![(text.clone().into(), scope::UI_TEXT_DIM.into())])
    });

    HeadMessage {
        pad: [6, 8],
        pitch: 20,
        lines: counted.chain([MessageLine::of(closing)]).collect(),
    }
}

/// The words that go on from `no matches` with `values`, such as
/// ` · customer.tier has 3 values here: "gold" 412 · "silver" 389 · "bronze" 233`.
fn value_runs(values: &ValueCounts) -> Vec<Run> {
    let noun = match values.distinct {
        1 => "value",
        _ => "values",
    };
    let opening = format!(
        " \u{b7} {} has {} {noun} here: ",
        values.path,
        grouped(values.distinct)
    );
    let top: Vec<Vec<Run>> = values
        .top
        .iter()
        .map(|(text, count)| {
            let mut runs = kit_syntax::expr_runs(text);
            let count = format!(" {}", grouped(*count));
            runs.push((count.into(), scope::UI_TEXT_MUTED.into()));
            runs
        })
        .collect();

    iter::once((opening.into(), scope::UI_TEXT_MUTED.into()))
        .chain(dotted(&top))
        .collect()
}

/// The line that counts the records of `report`, such as `611 matched` and then
/// `3 skipped: total is a string`.
fn count_line(report: &RunReport) -> MessageLine {
    let matched = report.matched.map(|matched| -> Vec<Run> {
        vec![
            (grouped(matched).into(), scope::UI_TEXT.into()),
            (" matched".into(), scope::UI_TEXT_MUTED.into()),
        ]
    });
    let skipped = report.skipped.iter().map(|(count, text)| -> Vec<Run> {
        let words = format!("{} {text}", grouped(*count));
        vec![(words.into(), scope::UI_TABLE_CELL_MIXED.into())]
    });

    let pieces: Vec<Vec<Run>> = matched.into_iter().chain(skipped).collect();
    foot_line(&pieces)
}

/// The line at the foot that reads `pieces` as [`dotted`] joins them.
fn foot_line(pieces: &[Vec<Run>]) -> MessageLine {
    MessageLine::of(dotted(pieces))
}

/// The runs of `pieces` one after another, with a dot between two.
fn dotted(pieces: &[Vec<Run>]) -> Vec<Run> {
    let gap: Run = (" \u{b7} ".into(), scope::UI_TEXT_MUTED.into());
    pieces.join(&gap)
}

/// `count` with its digits in groups of three, such as `1,034`.
fn grouped(count: u64) -> String {
    cell_text::grouped(usize::try_from(count).unwrap_or(usize::MAX))
}

/// The words that offer the skipped records by their key, `Space T k show skipped`, or
/// `Space T k hide skipped` where the text shows them.
fn toggle_runs(shown: bool) -> Vec<Run> {
    let words = match shown {
        true => " hide skipped",
        false => " show skipped",
    };
    vec![
        (SKIPPED_CHORD.into(), scope::UI_DATA_STRIP_KEY.into()),
        (words.into(), scope::UI_TEXT_MUTED.into()),
    ]
}

/// The words that offer `fix` by its key, such as
/// `Space T a compare as number: as float total`, or `None` for a fix with no edit.
fn cast_runs(fix: &Fix) -> Option<Vec<Run>> {
    let cast = bare_edit(fix)?;
    let mut runs: Vec<Run> = vec![
        (FIX_CHORD.into(), scope::UI_DATA_STRIP_KEY.into()),
        (
            format!(" {}: ", fix.label).into(),
            scope::UI_TEXT_MUTED.into(),
        ),
    ];
    runs.extend(kit_syntax::expr_runs(cast));
    Some(runs)
}

/// What the edit of `fix` writes, or `None` for a fix with none.
///
/// The parentheses that hold the expression together in the query are left off, since it
/// stands alone in a line of words.
fn bare_edit(fix: &Fix) -> Option<&str> {
    let written = fix.edit.as_ref()?.text.as_str();
    let bare = written
        .strip_prefix('(')
        .and_then(|rest| rest.strip_suffix(')'));
    Some(bare.unwrap_or(written))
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
