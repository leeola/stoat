//! The Job List, one Overlay over every Cmd that a user may want to find
//! again.
//!
//! It holds each Job of the Job Tray and each Cmd of the workspace's Run
//! panes.
//!
//! The list owns no Cmd. [`JobList::sync`] rebuilds its rows from the store on
//! each pass, so a Cmd that starts, ends, or leaves its place shows in the
//! rows at once, and the keys of the list act on the Cmd of the selected row
//! where it stands. The filter input and the ranking follow the session
//! finder's, through [`picker::rank_into`].

use crate::{
    fuzzy,
    input_view::InputView,
    picker,
    render::pixel_rows::RowMetrics,
    run::{CmdId, RunId},
    workspace::Workspace,
};
use std::{cmp::Reverse, time::Instant};

/// Where the Cmd of a row stands, which is where the row's keys act on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobPlace {
    /// The Job Tray, whose Tray Chip carries the Cmd.
    Tray,
    /// The stack of the Run pane that shows the run.
    RunPane(RunId),
}

/// One row of the Job List.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobEntry {
    pub cmd: CmdId,
    pub place: JobPlace,
    /// The line of the Cmd, which the filter matches.
    pub line: String,
    /// Whether the Cmd still runs, which the `running` scope keeps.
    pub(crate) running: bool,
}

/// The rows that the Job List keeps, which `S-Tab` cycles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JobScope {
    All,
    Running,
}

/// The open Job List, its filter input, and the ranking of its rows.
pub struct JobList {
    pub input: InputView,
    entries: Vec<JobEntry>,
    /// Indices into `entries` in display order after the filter and the
    /// scope.
    filtered: Vec<usize>,
    /// Matched character offsets in each filtered row's line, parallel to
    /// `filtered`, for the line's highlights.
    match_indices: Vec<Vec<u32>>,
    /// The parse behind the ranking, so a painted row past the indexed block
    /// derives its offsets rather than going unhighlighted.
    last_pattern: Option<fuzzy::Pattern>,
    /// Cursor into `filtered`.
    selected: usize,
    /// Rows the last render painted, stamped by the renderer and read by
    /// [`Self::page`].
    pub viewport_rows: Option<usize>,
    /// The cell and the scale that the last render laid the rows out by at
    /// the board's pixels, or `None` for rows on whole cells.
    ///
    /// A press and the pointer region read it, because the rows stand off the
    /// cell grid and the paint's layout follows the metrics.
    pub row_metrics: Option<RowMetrics>,
    scope: JobScope,
    /// The query that the ranking came from, `None` until the first ranking.
    /// With unchanged rows, a pass of the same query ranks nothing, and
    /// [`Self::toggle_scope`] ranks at once.
    last_query: Option<String>,
}

impl JobList {
    /// An empty list over `input`, whose first [`Self::sync`] lists the rows.
    ///
    /// The caller builds the input, because creating it needs the active
    /// workspace mutably.
    pub(crate) fn new(input: InputView) -> Self {
        Self {
            input,
            entries: Vec::new(),
            filtered: Vec::new(),
            match_indices: Vec::new(),
            last_pattern: None,
            selected: 0,
            viewport_rows: None,
            row_metrics: None,
            scope: JobScope::All,
            last_query: None,
        }
    }

    /// Rebuild the rows from the store of `ws` and rank them for `query`.
    ///
    /// The rows are each Job of the tray, as [`JobPlace::Tray`], and each Cmd
    /// of each stack that is not in the tray and did not hand off to a terminal
    /// tab, as [`JobPlace::RunPane`], newest first by start time. A Cmd that
    /// handed off makes no row, because its run is a terminal tab. The
    /// selection stays on the same Cmd while the list still holds it. Rows and
    /// a query that the last ranking already saw rank nothing.
    pub(crate) fn sync(&mut self, ws: &Workspace, query: &str) {
        let entries = entries_of(ws);
        if self.last_query.as_deref() == Some(query) && entries == self.entries {
            return;
        }

        let kept = self.selected_entry().map(|entry| entry.cmd);
        self.entries = entries;
        self.rank(query, kept);
    }

    pub fn entries(&self) -> &[JobEntry] {
        &self.entries
    }

    pub fn filtered(&self) -> &[usize] {
        &self.filtered
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub(crate) fn scope(&self) -> JobScope {
        self.scope
    }

    /// The row under the selection, or `None` for an empty list.
    pub fn selected_entry(&self) -> Option<&JobEntry> {
        self.entries.get(*self.filtered.get(self.selected)?)
    }

    /// Matched offsets to highlight in filtered `row`'s line.
    ///
    /// See [`picker::row_indices`] for what `scratch` and `matching` are for.
    pub(crate) fn row_indices<'a>(
        &'a self,
        row: usize,
        scratch: &'a mut Vec<u32>,
        matching: &mut fuzzy::Scratch,
    ) -> &'a [u32] {
        let line = self
            .filtered
            .get(row)
            .and_then(|&idx| self.entries.get(idx))
            .map(|entry| entry.line.as_str())
            .unwrap_or_default();
        picker::row_indices(
            &self.match_indices,
            self.last_pattern.as_ref(),
            row,
            line,
            scratch,
            matching,
        )
    }

    pub(crate) fn move_selection(&mut self, delta: i32) {
        picker::nav_move(self.filtered.len(), &mut self.selected, delta);
    }

    /// Page the selection by half the rendered list height in `dir`, or by one
    /// row before the first render.
    pub(crate) fn page(&mut self, dir: i32) {
        let step = dir * picker::nav_page_step(self.viewport_rows);
        picker::nav_move(self.filtered.len(), &mut self.selected, step);
    }

    /// Flip the list between every row and the rows whose Cmd still runs, and
    /// rank again for the last query, keeping the selection on its Cmd.
    pub(crate) fn toggle_scope(&mut self) {
        self.scope = match self.scope {
            JobScope::All => JobScope::Running,
            JobScope::Running => JobScope::All,
        };
        let query = self.last_query.take().unwrap_or_default();
        let kept = self.selected_entry().map(|entry| entry.cmd);
        self.rank(&query, kept);
    }

    /// Free the filter input's editor and scratch buffer, so the closed list
    /// leaves no unsaved buffer behind.
    pub(crate) fn dispose(&self, ws: &mut Workspace) {
        self.input.dispose(ws);
    }

    /// Rank the rows in scope for `query`, and select the row of `kept` while
    /// the ranking keeps it.
    fn rank(&mut self, query: &str, kept: Option<CmdId>) {
        let scope = self.scope;
        let entries = &self.entries;
        let in_scope = |idx: &usize| scope == JobScope::All || entries[*idx].running;
        let items = entries
            .iter()
            .enumerate()
            .filter(|(idx, _)| in_scope(idx))
            .map(|(idx, entry)| (idx, entry.line.as_str()));

        self.last_pattern = picker::rank_into(
            query,
            items,
            entries.len(),
            &mut self.filtered,
            &mut self.match_indices,
        );
        // An unusable query lists every row without walking `items`, so the
        // scope narrows that list here. Its rows hold no offsets, so the
        // offset list only shrinks to stay parallel.
        if self.last_pattern.is_none() {
            self.filtered.retain(in_scope);
            self.match_indices.truncate(self.filtered.len());
        }
        self.last_query = Some(query.to_owned());

        if let Some(at) = kept.and_then(|cmd| {
            self.filtered
                .iter()
                .position(|&idx| self.entries[idx].cmd == cmd)
        }) {
            self.selected = at;
        }
        picker::nav_clamp(self.filtered.len(), &mut self.selected);
    }
}

/// The rows of `ws`, as [`JobList::sync`] lists them.
///
/// The sort is stable, so rows of one start time keep the tray's rows first.
fn entries_of(ws: &Workspace) -> Vec<JobEntry> {
    let tray = ws.jobs.iter().map(|&id| (id, JobPlace::Tray));
    let stacks = ws.runs.iter().flat_map(|(run, state)| {
        state
            .blocks
            .iter()
            .map(move |&id| (id, JobPlace::RunPane(run)))
    });

    let mut rows: Vec<(Option<Instant>, JobEntry)> = tray
        .chain(stacks)
        .filter_map(|(id, place)| {
            let cmd = ws.cmds.get(id)?;
            let listed = match place {
                JobPlace::Tray => true,
                JobPlace::RunPane(_) => !cmd.in_jobs && cmd.handoff.is_none(),
            };
            let entry = JobEntry {
                cmd: id,
                place,
                line: cmd.command.clone(),
                running: !cmd.finished,
            };
            listed.then_some((cmd.started, entry))
        })
        .collect();
    rows.sort_by_key(|(started, _)| Reverse(*started));
    rows.into_iter().map(|(_, entry)| entry).collect()
}
