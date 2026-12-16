//! The minimap strip of the git status modal's stack, one line per stack row.
//!
//! The strip holds the rows of the stack on show, every listed file's diff
//! in the changes view and the selected file's in the files view, and draws
//! them as the changes view's strip draws a diff. A File Header is a bar across the strip
//! in the diff text's gray, and a diff row is its text in that gray under one
//! Change Mark, added for a row with a new side and removed for a base line
//! alone. A Fold Row and a note row stay blank.
//!
//! The strip keeps one line per row at any length. The terminal slides it over
//! a stack longer than the strip, as it slides an editor's strip at the Line
//! tier.

use super::{
    ClassTable, EdgeClass, LineRuns, RowMark, SINGLE_MINIMAP_STRIP_ID, SYNC_BUDGET, SYNC_SLICE,
    diff_changes::{header_bar, mark_run},
    emit::{WEIGHTED_RUN_PROTOCOL, convert_minimap_runs},
    grey_row, summarize_line,
};
use crate::{
    app::Stoat,
    git_status::{
        GitStatusPanel, RowSource,
        stack::{StackRow, StackWindow, StatusStack},
    },
    pool_state::non_pane_pool,
    review::ReviewRow,
    review_session::ReviewChunkId,
};
use std::{ops::Range, time::Duration};
use stoat_widgets::pool::{MinimapWindowInputs, SmoothScrollState};
use stoatty_protocol::command::{self, MinimapDropCommand, MinimapLinesCommand};

/// The strip id the git status modal declares its stack's strip under.
///
/// Bit 31 is set, so it equals no pane index. No Coverage Rail's id equals it
/// either, since a rail flips bit 31 of its own strip's id.
pub const GIT_STATUS_STRIP_ID: u32 = SINGLE_MINIMAP_STRIP_ID - 1;

/// The minimap strip of the git status modal's stack, kept in step with the
/// stack on show.
///
/// The terminal holds `held` lines. A current stack on show from another
/// source, or a new class table, starts a pass that sends every row a slice at
/// a time under the sync budget. The pass ends by cutting the held lines past the stack's last
/// row.
pub struct GitStatusStrip {
    content_id: u32,
    /// Time one sync spends summarizing before it leaves the rest of a pass
    /// for the next frame.
    pub budget: Duration,
    /// The source of the rows on show and the class table version the last
    /// pass started for, or `None` before the first.
    key: Option<(RowSource, u64)>,
    /// The lines the terminal holds.
    held: u32,
    /// The first row the pass in flight has not sent yet, or `None` once the
    /// held lines show the stack.
    next: Option<u32>,
}

impl GitStatusStrip {
    /// A strip on content store `content_id`, holding no line.
    pub(crate) fn new(content_id: u32) -> Self {
        Self {
            content_id,
            budget: SYNC_BUDGET,
            key: None,
            held: 0,
            next: None,
        }
    }

    /// The id naming the strip's content store on the terminal.
    pub fn content_id(&self) -> u32 {
        self.content_id
    }

    /// Whether the last sync left rows of a pass unsent.
    pub fn build_pending(&self) -> bool {
        self.next.is_some()
    }
}

/// The minimap lines of `stack`'s rows in `rows`, one per row.
///
/// A File Header is the changes view's header bar, and a Fold Row or a note
/// row is blank. A diff row summarizes the new side's text, or the base side's
/// for a removal, in the diff text's gray under one Change Mark across the
/// text. The mark is added for a changed row with a new side, removed for one
/// with a base side alone, and absent for context.
pub fn stack_lines(stack: &StatusStack, rows: Range<usize>, table: &ClassTable) -> Vec<LineRuns> {
    stack
        .rows
        .get(rows)
        .unwrap_or(&[])
        .iter()
        .map(|row| match row {
            StackRow::Header { .. } => header_bar(table),
            StackRow::Fold { .. } | StackRow::Note { .. } => LineRuns::default(),
            StackRow::Line { chunk, row, .. } => line_row(stack, *chunk, *row, table),
        })
        .collect()
}

/// Bring the strip of the git status modal's stack in step with the stack on
/// show, and append its splices to `out`.
///
/// With the panel closed it drops the strip's store and forgets the strip's
/// thumb, so a panel that opens again places its thumb again. A stale stack
/// starts no pass, so the strip keeps the last read's lines while the next
/// read's stack builds, and with no stack on show, as while the files view's
/// stack builds, the strip keeps the lines it holds.
///
/// A window without the focus sends its strip nothing while the panel is
/// open, since only the window that holds the focus paints the panel. It
/// still drops the store once the panel closes, and a window that regains the
/// focus resumes from the strip's key.
pub(crate) fn sync_git_status_strip(stoat: &mut Stoat, out: &mut Vec<u8>) {
    let weighted = stoat.stoatty_protocol >= WEIGHTED_RUN_PROTOCOL;
    let focus = stoat.seat_has_focus();
    let Stoat {
        git_status,
        minimap_class_table,
        executor,
        surface,
        ..
    } = stoat;
    let smooth_scroll = &mut surface.ledger.smooth_scroll;
    let git_status_strip = &mut surface.ledger.git_status_strip;
    let Some(panel) = git_status.as_ref() else {
        if let Some(strip) = git_status_strip.take() {
            let drop = MinimapDropCommand {
                content_id: strip.content_id,
            };
            command::encode_minimap_drop_into(out, &drop);
            smooth_scroll.forget_minimap_view(GIT_STATUS_STRIP_ID);
        }
        return;
    };
    if !focus {
        return;
    }
    let Some(strip) = git_status_strip.as_mut() else {
        return;
    };

    let started = executor.now();
    let budget = strip.budget;
    let spent = || executor.now().duration_since(started) >= budget;
    sync_panel(strip, panel, minimap_class_table, weighted, spent, out);
}

/// Place the thumb of the git status modal's strip over the rows the pane
/// shows in `window`, a window of the stack on show whose pool holds content
/// version `version`.
///
/// The thumb passes the change gate the editor thumbs pass, under the stack
/// pool's id, so a window that holds over the same rows sends nothing.
pub fn emit_git_status_thumb(
    state: &mut SmoothScrollState,
    version: u64,
    window: StackWindow,
    out: &mut Vec<u8>,
) {
    let top = window.scroll as f32;
    let rows = u32::from(window.body_rows);
    state.emit_minimap_view(
        out,
        GIT_STATUS_STRIP_ID,
        non_pane_pool::GIT_STATUS_PREVIEW,
        MinimapWindowInputs::new(top, version, rows),
        || (top, rows.saturating_mul(256)),
    );
}

/// Run `strip`'s pass over the stack `panel` shows, when it belongs to the
/// current read, keyed to its source and the class table's version.
fn sync_panel(
    strip: &mut GitStatusStrip,
    panel: &GitStatusPanel,
    table: &ClassTable,
    weighted: bool,
    spent: impl Fn() -> bool,
    out: &mut Vec<u8>,
) {
    let Some((stack, source)) = panel.shown_stack().filter(|(_, source)| source.current) else {
        return;
    };
    let key = (source, table.class_version);
    sync_strip(strip, stack, key, table, weighted, spent, out);
}

/// Run `strip`'s pass over `stack`, starting a pass at row 0 when `key`
/// differs from the one the strip holds, and append its splices to `out`.
///
/// Each slice of at most [`SYNC_SLICE`] rows replaces the held lines it lands
/// on and extends them past their end. A pass leaves the rest for the next
/// sync once `spent` answers true after a slice, and ends by cutting the held
/// lines past the stack's last row.
fn sync_strip(
    strip: &mut GitStatusStrip,
    stack: &StatusStack,
    key: (RowSource, u64),
    table: &ClassTable,
    weighted: bool,
    spent: impl Fn() -> bool,
    out: &mut Vec<u8>,
) {
    if strip.key != Some(key) {
        strip.key = Some(key);
        strip.next = Some(0);
    }
    let Some(mut row) = strip.next else {
        return;
    };
    let target = u32::try_from(stack.rows.len()).unwrap_or(u32::MAX);
    let content_id = strip.content_id;
    let mut send = |start: u32, removed: u32, lines: Vec<LineRuns>| {
        let splice = MinimapLinesCommand {
            content_id,
            start,
            removed,
            lines: lines.into_iter().map(convert_minimap_runs).collect(),
        };
        match weighted {
            true => command::encode_minimap_runs_into(out, &splice),
            false => command::encode_minimap_lines_into(out, &splice),
        }
    };

    loop {
        let end = row.saturating_add(SYNC_SLICE).min(target);
        if end > row {
            let removed = (end - row).min(strip.held.saturating_sub(row));
            let lines = stack_lines(stack, row as usize..end as usize, table);
            send(row, removed, lines);
            strip.held = strip.held - removed + (end - row);
        }
        row = end;

        if row >= target {
            let excess = strip.held.saturating_sub(target);
            if excess > 0 {
                send(target, excess, Vec::new());
                strip.held = target;
            }
            strip.next = None;
            return;
        }
        if spent() {
            strip.next = Some(row);
            return;
        }
    }
}

/// The minimap line of row `row` of the hunk of chunk `chunk` of `stack`, or
/// a blank line for a row the stack's document does not hold.
fn line_row(stack: &StatusStack, chunk: ReviewChunkId, row: usize, table: &ClassTable) -> LineRuns {
    let review_row = stack
        .document
        .chunks
        .get(&chunk)
        .and_then(|chunk| chunk.hunk.rows.get(row));
    let (side, mark) = match review_row {
        Some(ReviewRow::Context { right, .. }) => (right, None),
        Some(ReviewRow::Changed {
            right: Some(right), ..
        }) => (right, Some(EdgeClass::MarkAdded)),
        Some(ReviewRow::Changed {
            left: Some(left),
            right: None,
        }) => (left, Some(EdgeClass::MarkRemoved)),
        Some(ReviewRow::Changed {
            left: None,
            right: None,
        })
        | None => return LineRuns::default(),
    };

    let text = summarize_line(&side.text, &[], RowMark::NONE);
    let runs = text.as_slice();
    let start = runs.first().map_or(0, |run| u32::from(run.start_col));
    let end = runs
        .last()
        .map_or(0, |run| u32::from(run.start_col) + u32::from(run.len));
    let mut marks = LineRuns::default();
    if let Some(run) = mark.and_then(|class| mark_run(class, start, end, table)) {
        marks.push(run);
    }
    grey_row(text, &marks, table)
}

#[cfg(test)]
mod tests {
    use super::{GitStatusStrip, stack_lines, sync_panel, sync_strip};
    use crate::{
        git_status::{
            Divergence, FileRow, GitStatusModel, GitStatusPanel, LineCount, Note, RowKind,
            RowSource, Section, SectionKind, StatusView,
            stack::{STACK_CONTEXT, SideText, StackEntry, StatusStack},
        },
        minimap::{
            ClassTable, EdgeClass, LineRuns, RowMark, SYNC_SLICE,
            diff_changes::{header_bar, mark_run},
            grey_row, summarize_line,
        },
        theme::Theme,
    };
    use std::path::{Path, PathBuf};
    use stoat_language::LanguageRegistry;
    use stoatty_protocol::command::{Command, decode_stream};

    /// A File Header is the changes view's header bar, and a Fold Row over
    /// unchanged lines is blank. A 40 line file changed at line 30 opens with
    /// its header and then the fold over the lines before its hunk.
    #[test]
    fn a_header_row_is_the_header_bar_and_a_fold_row_is_empty() {
        let base: String = (1..=40).map(|line| format!("line {line}\n")).collect();
        let new = base.replace("line 30\n", "thirty\n");
        let stack = stack_of(&[(&base, &new)]);
        let table = table();

        assert_eq!(
            stack_lines(&stack, 0..2, &table),
            [header_bar(&table), LineRuns::default()],
        );
    }

    /// A row that adds a line draws the new side's text in the diff gray under
    /// one added mark across it, and the context row before it takes no mark.
    #[test]
    fn an_added_row_takes_the_added_mark_across_its_text() {
        let stack = stack_of(&[("kept\n", "kept\nadded line\n")]);
        let table = table();

        assert_eq!(
            stack_lines(&stack, 1..3, &table),
            [
                marked("kept", None, &table),
                marked("added line", Some(EdgeClass::MarkAdded), &table),
            ],
        );
    }

    /// A row that removes a line draws the base side's text under one removed
    /// mark across it.
    #[test]
    fn a_removed_row_takes_the_removed_mark() {
        let stack = stack_of(&[("kept\nremoved line\n", "kept\n")]);
        let table = table();

        assert_eq!(
            stack_lines(&stack, 2..3, &table),
            [marked("removed line", Some(EdgeClass::MarkRemoved), &table)],
        );
    }

    /// A pass sends every row of a stack once, as one splice over the lines
    /// the strip holds. A pass over a shorter stack replaces the held lines it
    /// lands on and then cuts the rest, and a sync with the key the strip
    /// holds sends nothing. A pass over an empty stack only cuts.
    #[test]
    fn a_pass_sends_every_row_once_and_cuts_the_tail_of_a_shorter_stack() {
        let long = stack_of(&[("a\n", "b\n"), ("c\n", "d\n")]);
        let short = stack_of(&[("a\n", "b\n")]);
        let empty = stack_of(&[]);
        let table = table();
        let mut strip = GitStatusStrip::new(7);
        let mut pass = |stack: &StatusStack, key| {
            let mut out = Vec::new();
            sync_strip(&mut strip, stack, key, &table, true, || false, &mut out);
            splices(&out)
        };

        assert_eq!(
            [
                pass(&long, (source(1), 0)),
                pass(&short, (source(2), 0)),
                pass(&short, (source(2), 0)),
                pass(&empty, (source(3), 0)),
            ],
            [
                vec![(0, 0, 4)],
                vec![(0, 2, 2), (2, 2, 0)],
                Vec::new(),
                vec![(0, 2, 0)],
            ],
        );
    }

    /// A pass whose budget runs out sends a slice and leaves the rest for the
    /// next sync, which goes on from the row it stopped at.
    #[test]
    fn a_pass_out_of_budget_goes_on_at_the_next_sync() {
        let base: String = (0..600).map(|line| format!("{line}\n")).collect();
        let stack = stack_of(&[("", &base)]);
        let table = table();
        let mut strip = GitStatusStrip::new(7);
        let mut sync = || {
            let mut out = Vec::new();
            sync_strip(
                &mut strip,
                &stack,
                (source(1), 0),
                &table,
                true,
                || true,
                &mut out,
            );
            (splices(&out), strip.build_pending())
        };

        assert_eq!(
            [sync(), sync()],
            [
                (vec![(0, 0, SYNC_SLICE as usize)], true),
                (vec![(SYNC_SLICE, 0, 601 - SYNC_SLICE as usize)], false),
            ],
        );
    }

    /// A switch of the view starts a pass over the stack on show. Over a strip
    /// that holds the 12 rows of the stack of every row, the files view's 5
    /// row stack goes out as one splice from row 0, which cuts the 7 lines held
    /// past it.
    #[test]
    fn a_view_switch_starts_a_pass_over_the_stack_on_show() {
        let mut panel = panel(stack_of(&[("a\n", "b\n"); 6]));
        panel.show_file(stack_of(&[("", "a\nb\nc\nd\n")]));
        let table = table();
        let mut strip = GitStatusStrip::new(7);
        let changes = sync(&mut strip, &panel, &table);
        panel.view = StatusView::Files;

        assert_eq!(
            [changes, sync(&mut strip, &panel, &table)],
            [vec![(0, 0, 12)], vec![(0, 5, 5), (5, 7, 0)]],
        );
    }

    /// The files view sends no lines while its file's stack builds, so the
    /// strip keeps the lines it holds.
    #[test]
    fn a_building_file_stack_sends_no_lines() {
        let mut panel = panel(stack_of(&[("a\n", "b\n")]));
        let table = table();
        let mut strip = GitStatusStrip::new(7);
        let changes = sync(&mut strip, &panel, &table);
        panel.view = StatusView::Files;

        assert_eq!(
            [changes, sync(&mut strip, &panel, &table)],
            [vec![(0, 0, 2)], Vec::new()],
        );
    }

    /// The splices a sync of `strip` over the stack `panel` shows sends.
    fn sync(
        strip: &mut GitStatusStrip,
        panel: &GitStatusPanel,
        table: &ClassTable,
    ) -> Vec<(u32, u32, usize)> {
        let mut out = Vec::new();
        sync_panel(strip, panel, table, true, || false, &mut out);
        splices(&out)
    }

    /// A panel over one unstaged row that shows `all` as its stack of every
    /// row.
    fn panel(all: StatusStack) -> GitStatusPanel {
        let mut panel = GitStatusPanel::default();
        panel.land(GitStatusModel {
            root: PathBuf::from("/repo"),
            branch: None,
            divergence: Divergence::Unknown,
            upstream: String::new(),
            op: None,
            sections: vec![Section {
                kind: SectionKind::Unstaged,
                rows: vec![FileRow {
                    path: PathBuf::from("/repo/f0.txt"),
                    kind: RowKind::Modified,
                    note: Note::None,
                    lines: LineCount::default(),
                    also_in: None,
                    from_pause: false,
                }],
            }],
        });
        panel.show_stack(all);
        panel
    }

    /// The source of the changes view's current stack of read `read`.
    fn source(read: u64) -> RowSource {
        RowSource {
            view: StatusView::Changes,
            read,
            row: 0,
            current: true,
        }
    }

    /// The line of a diff row whose text is `text`, in the diff gray under a
    /// mark of `mark` across the text when there is one.
    fn marked(text: &str, mark: Option<EdgeClass>, table: &ClassTable) -> LineRuns {
        let text = summarize_line(text, &[], RowMark::NONE);
        let runs = text.as_slice();
        let start = runs.first().map_or(0, |run| u32::from(run.start_col));
        let end = runs
            .last()
            .map_or(0, |run| u32::from(run.start_col) + u32::from(run.len));
        let mut marks = LineRuns::default();
        if let Some(run) = mark.and_then(|class| mark_run(class, start, end, table)) {
            marks.push(run);
        }
        grey_row(text, &marks, table)
    }

    /// The `(start, removed, lines)` of every splice `out` holds.
    fn splices(out: &[u8]) -> Vec<(u32, u32, usize)> {
        decode_stream(out)
            .into_iter()
            .filter_map(|command| match command {
                Command::MinimapLines(splice) => {
                    Some((splice.start, splice.removed, splice.lines.len()))
                },
                _ => None,
            })
            .collect()
    }

    /// A stack of an unstaged file per pair, each its base text and its new
    /// text.
    fn stack_of(files: &[(&str, &str)]) -> StatusStack {
        let entries = files
            .iter()
            .enumerate()
            .map(|(index, &(base, new))| StackEntry {
                rel: PathBuf::from(format!("f{index}.txt")),
                section: SectionKind::Unstaged,
                kind: RowKind::Modified,
                sides: SectionKind::Unstaged.patch_sides(),
                base: SideText::Text(base.to_string()),
                new: SideText::Text(new.to_string()),
            })
            .collect();
        StatusStack::build(
            &LanguageRegistry::standard(),
            Path::new("/repo"),
            entries,
            STACK_CONTEXT,
            None,
        )
    }

    /// The class table of a theme that styles nothing.
    fn table() -> ClassTable {
        ClassTable::from_theme(&Theme::empty())
    }
}
