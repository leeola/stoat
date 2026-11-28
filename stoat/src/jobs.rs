//! The Job Tray of a workspace, the Cmds whose placement is the tray rather
//! than a Run pane's stack.
//!
//! A Job is a placement of one Cmd, which stays in [`Workspace::cmds`] with its
//! process, its grid, and its report, so its output and its exit reach it as
//! they reach any Cmd. [`Workspace::jobs`] lists the ids, and
//! [`Cmd::in_jobs`] marks the block of each one as a Stub of the stack that
//! holds its id. [`push`] and [`take`] are the only writers of the two.

use crate::{
    action_handlers,
    app::{Stoat, UpdateEffect},
    pane::View,
    run::{self, kind::RunKind, Cmd, CmdId, RunId},
    theme::{scope, Theme},
    workspace::Workspace,
};
use ratatui::style::Style;
use std::ops::Range;

/// The state of a Job, one of the four that a Cmd reaches, which colors the
/// Job wherever it shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobState {
    Running,
    Ok,
    Failed,
    Stopped,
}

impl JobState {
    /// The mark that leads the text of the state.
    ///
    /// It is U+25CF while the Cmd runs, and U+2713, U+2717, or U+25A0 for a
    /// Cmd that ended ok, failed, or stopped.
    pub(crate) fn mark(self) -> char {
        match self {
            JobState::Running => '\u{25cf}',
            JobState::Ok => '\u{2713}',
            JobState::Failed => '\u{2717}',
            JobState::Stopped => '\u{25a0}',
        }
    }

    /// The word that names the state, such as `running`.
    pub(crate) fn word(self) -> &'static str {
        match self {
            JobState::Running => "running",
            JobState::Ok => "ok",
            JobState::Failed => "failed",
            JobState::Stopped => "stopped",
        }
    }
}

/// The Glance of a Job, a modal under the Job's Tray Chip that reads the Job
/// at a glance and takes the keys that act on it.
pub struct Glance {
    /// The Cmd of the Job that the Glance shows.
    pub cmd: CmdId,
}

/// Where the tab bar drew the Tray Chip of a Job, which a press on the bar and
/// the Glance under the chip read.
pub struct TraySpan {
    pub cmd: CmdId,
    /// The columns of the cells that the chip draws over on the bar's row.
    pub cells: Range<u16>,
    /// The physical px columns of the chip's box from the window's left edge,
    /// where the bar drew it at the board's pixels.
    ///
    /// Such a box ends inside a cell, and two chips can share the cell that
    /// holds the 3 px between them, so a press there reads the pixel.
    pub px: Option<Range<u32>>,
}

impl TraySpan {
    /// The window column of the cell edge nearest the chip's right edge, with
    /// `cell_width` the physical px of a cell where the bar laid out by
    /// pixels.
    ///
    /// A Glance in cells ends there, under the chip's right edge. A chip in
    /// cells ends on a cell edge, and a chip at the board's pixels ends at
    /// most half a cell from the nearest one.
    pub(crate) fn right_edge(&self, cell_width: Option<u16>) -> u16 {
        match (&self.px, cell_width) {
            (Some(px), Some(width)) => {
                let width = u32::from(width);
                ((px.end + width / 2) / width) as u16
            },
            _ => self.cells.end,
        }
    }
}

/// What a Job shows of its Cmd wherever the Job draws, such as its Tray Chip.
pub(crate) struct JobView {
    /// The Cmd of the Job.
    pub(crate) id: CmdId,
    pub(crate) state: JobState,
    /// The first two words of the Cmd's line, one space apart, which name
    /// the program and its first argument, such as `cargo test`.
    pub(crate) name: String,
    /// The done and the total count of a running Cmd's progress, as
    /// [`Cmd::progress`] reads them.
    pub(crate) progress: Option<(u32, u32)>,
    /// The time of the Cmd, as [`time_text`] reads it.
    pub(crate) time: String,
}

/// Put the Cmd `id` in the tray, and answer whether it went in.
///
/// A Cmd that the store does not hold, or that the tray holds, stays as it is.
pub fn push(ws: &mut Workspace, id: CmdId) -> bool {
    if ws.jobs.contains(&id) {
        return false;
    }
    let Some(cmd) = ws.cmds.get_mut(id) else {
        return false;
    };
    cmd.in_jobs = true;
    ws.jobs.push(id);
    true
}

/// Take the Cmd `id` out of the tray, and answer whether the tray held it.
pub fn take(ws: &mut Workspace, id: CmdId) -> bool {
    let Some(at) = ws.jobs.iter().position(|job| *job == id) else {
        return false;
    };
    ws.jobs.remove(at);
    if let Some(cmd) = ws.cmds.get_mut(id) {
        cmd.in_jobs = false;
    }
    true
}

/// Move the newest block of the run `run` that still runs and is not in the
/// tray to the tray, and answer whether one moved.
///
/// A Run pane has no block cursor, so the newest such block is the one the
/// move takes.
pub(crate) fn push_from_run(ws: &mut Workspace, run: RunId) -> bool {
    let newest = ws.runs.get(run).and_then(|run_state| {
        run_state.blocks.iter().rev().copied().find(|id| {
            ws.cmds
                .get(*id)
                .is_some_and(|cmd| !cmd.finished && !cmd.in_jobs)
        })
    });
    newest.is_some_and(|id| push(ws, id))
}

/// Take the newest block of the run `run` that the tray holds back to its
/// stack, running or ended, and answer whether one came back.
pub(crate) fn return_to_run(ws: &mut Workspace, run: RunId) -> bool {
    let newest = ws.runs.get(run).and_then(|run_state| {
        run_state
            .blocks
            .iter()
            .rev()
            .copied()
            .find(|id| ws.cmds.get(*id).is_some_and(|cmd| cmd.in_jobs))
    });
    newest.is_some_and(|id| take(ws, id))
}

/// Put the Cmd `id` that a start just made in the tray of the active
/// workspace while a `Ctrl-Enter` submit runs, as [`Stoat::job_submit`] marks
/// it, and answer whether it went in.
///
/// A start that answers true gives the Cmd no other place, so no Run Block
/// shows it and no Run pane opens for it. A Cmd whose program needs a full
/// terminal stays out, so it takes the place that `Enter` gives it, and its
/// hand-off to a terminal tab reads that place.
pub(crate) fn claim_for_jobs(stoat: &mut Stoat, id: CmdId) -> bool {
    if !stoat.job_submit {
        return false;
    }
    let ws = stoat.active_workspace_mut();
    let full_terminal = ws
        .cmds
        .get(id)
        .is_some_and(|cmd| cmd.kind == RunKind::FullTerminal);
    !full_terminal && push(ws, id)
}

/// The state of `cmd`.
///
/// A run that exits 0 is ok even when the user interrupted it, since its
/// program finished. A run that the user interrupted and that exits with
/// another code is stopped, because the exit code of an interrupted process
/// differs from program to program. A run that ended with no exit status
/// is stopped too, and every other ended run failed.
pub fn state_of(cmd: &Cmd) -> JobState {
    if !cmd.finished {
        return JobState::Running;
    }
    match cmd.exit_status {
        Some(0) => JobState::Ok,
        Some(_) if !cmd.stopped => JobState::Failed,
        _ => JobState::Stopped,
    }
}

/// The style that draws `state`, the foreground of its `ui.job` scope alone.
///
/// A theme that leaves that scope unset draws the state in the foreground of
/// `ui.statusline.run`, `ui.badge.complete`, `ui.badge.error`, or
/// `ui.text.muted`. A Job's text stands on the surface under it, so the style
/// carries no background.
pub fn state_style(theme: &Theme, state: JobState) -> Style {
    let (job, fallback) = match state {
        JobState::Running => (scope::UI_JOB_RUNNING, scope::UI_STATUSLINE_RUN),
        JobState::Ok => (scope::UI_JOB_OK, scope::UI_BADGE_COMPLETE),
        JobState::Failed => (scope::UI_JOB_FAILED, scope::UI_BADGE_ERROR),
        JobState::Stopped => (scope::UI_JOB_STOPPED, scope::UI_TEXT_MUTED),
    };
    let fg = theme.try_get(job).unwrap_or_else(|| theme.get(fallback)).fg;
    Style {
        fg,
        ..Style::default()
    }
}

/// The time that the text of a Job reads for `cmd`.
///
/// A running Cmd reads the whole seconds it has run, as
/// [`run::format_elapsed`] gives them, and a failed Cmd reads `exit N`. Any
/// other ended Cmd reads its runtime, as [`run::format_runtime`] gives it, or
/// the empty text when it lacks a start or an end.
pub fn time_text(cmd: &Cmd) -> String {
    match (state_of(cmd), cmd.exit_status) {
        (JobState::Running, _) => run::format_elapsed(cmd.elapsed_secs),
        (JobState::Failed, Some(code)) => format!("exit {code}"),
        _ => cmd
            .started
            .zip(cmd.ended)
            .map(|(started, ended)| run::format_runtime(ended.saturating_duration_since(started)))
            .unwrap_or_default(),
    }
}

/// The view of each Job of `ws`, oldest first, one for each id of the tray
/// that the store holds.
pub(crate) fn views(ws: &Workspace) -> Vec<JobView> {
    ws.jobs
        .iter()
        .filter_map(|id| ws.cmds.get(*id).map(|cmd| view_of(*id, cmd)))
        .collect()
}

/// The view of the Job of `cmd`, whose id is `id`.
fn view_of(id: CmdId, cmd: &Cmd) -> JobView {
    JobView {
        id,
        state: state_of(cmd),
        name: cmd
            .command
            .split_whitespace()
            .take(2)
            .collect::<Vec<_>>()
            .join(" "),
        progress: cmd.progress(),
        time: time_text(cmd),
    }
}

/// Open the Glance of the Job `id`, and remember the Job as the workspace's
/// last Glance.
///
/// The Glance takes no input, so the focused mode goes to normal, where its
/// keys bind, as the git status panel's do.
pub(crate) fn show_glance(stoat: &mut Stoat, id: CmdId) {
    stoat.set_focused_mode("normal".into());
    stoat.job_glance = Some(Glance { cmd: id });
    stoat.active_workspace_mut().glanced = Some(id);
}

/// Take the Job `id` out of the tray, show it as a block of a Run pane that
/// takes the focus, as [`show_block`] shows it, and close the Glance.
pub fn open(stoat: &mut Stoat, id: CmdId) -> UpdateEffect {
    stoat.job_glance = None;
    take(stoat.active_workspace_mut(), id);
    show_block(stoat, id);
    UpdateEffect::Redraw
}

/// Show the Cmd `id` as a block of a Run pane that takes the focus.
///
/// A Run pane on show whose stack holds the id shows the block in place,
/// scrolled so that the block's last row is the pane's last output row. A
/// stack that no pane shows, as one under a terminal that covers its pane,
/// drops the id, and the Cmd goes to the end of a Run pane's stack as a Cmd
/// with no stack does.
pub(crate) fn show_block(stoat: &mut Stoat, id: CmdId) {
    let ws = stoat.active_workspace_mut();
    let holder = ws
        .runs
        .iter()
        .find(|(_, run)| run.blocks.contains(&id))
        .map(|(run, _)| run);
    let shown = holder.and_then(|run| Some((run, ws.view_location(&View::Run(run))?)));
    match shown {
        Some((run, at)) => {
            scroll_to_block(ws, run, id);
            stoat.reveal_location(at);
        },
        None => {
            if let Some(run) = holder {
                ws.runs[run].blocks.retain(|block| *block != id);
            }
            action_handlers::run::append_to_run_pane(stoat, id, true);
        },
    }
}

/// Take the ended Job `id` out of the tray and close the Glance.
///
/// A stack that holds the id keeps the Cmd as an ended block, because the
/// stack of a Run pane is the record of that pane. With no such stack the
/// Cmd leaves the store. A Job that still runs stays, and the status says so.
pub(crate) fn dismiss(stoat: &mut Stoat, id: CmdId) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    if ws.cmds.get(id).is_some_and(|cmd| !cmd.finished) {
        stoat.set_status("still running");
        return UpdateEffect::Redraw;
    }
    take(ws, id);
    if !ws.runs.values().any(|run| run.blocks.contains(&id)) {
        ws.cmds.remove(id);
    }
    stoat.job_glance = None;
    UpdateEffect::Redraw
}

/// Close the Glance when the tray of the active workspace does not hold its
/// Job, as after the Job comes back to its block or its workspace leaves the
/// screen.
pub(crate) fn sync_glance(stoat: &mut Stoat) {
    let Some(glance) = &stoat.job_glance else {
        return;
    };
    if !stoat.active_workspace().jobs.contains(&glance.cmd) {
        stoat.job_glance = None;
    }
}

/// Scroll the stack of the run `run` so that the last row of the block `id` is
/// its last output row, which is no scroll for the newest block.
fn scroll_to_block(ws: &mut Workspace, run: RunId, id: CmdId) {
    let Some(run_state) = ws.runs.get(run) else {
        return;
    };
    let offset = match run_state.blocks.last() == Some(&id) {
        true => 0,
        false => {
            let through: usize = run_state
                .blocks
                .iter()
                .take_while(|block| **block != id)
                .chain(std::iter::once(&id))
                .filter_map(|block| ws.cmds.get(*block))
                .map(Cmd::rendered_line_span)
                .sum();
            run_state
                .output_line_total(&ws.cmds)
                .saturating_sub(through)
        },
    };
    if let Some(run_state) = ws.runs.get_mut(run) {
        run_state.scroll_offset = offset;
    }
}

#[cfg(test)]
mod tests {
    use super::{JobState, TraySpan};
    use crate::{
        run::{Cmd, CmdId},
        theme::Theme,
    };
    use ratatui::style::{Color, Style};
    use std::{ops::Range, path::PathBuf};

    /// A Cmd runs, or ended ok, failed, or stopped, and each state leads with
    /// its mark. An exit of 0 is ok even after an interrupt, and an end with
    /// no exit status is a stop.
    #[test]
    fn a_cmd_takes_one_of_four_states() {
        let state = |finished: bool, exit_status: Option<i32>, stopped: bool| {
            let mut cmd = Cmd::new("sleep 30".to_owned(), PathBuf::from("/w"), 40);
            cmd.finished = finished;
            cmd.exit_status = exit_status;
            cmd.stopped = stopped;
            let state = super::state_of(&cmd);
            (state, state.mark())
        };

        assert_eq!(
            [
                state(false, None, false),
                state(true, Some(0), false),
                state(true, Some(101), false),
                state(true, Some(130), true),
                state(true, None, false),
                state(true, Some(0), true),
            ],
            [
                (JobState::Running, '\u{25cf}'),
                (JobState::Ok, '\u{2713}'),
                (JobState::Failed, '\u{2717}'),
                (JobState::Stopped, '\u{25a0}'),
                (JobState::Stopped, '\u{25a0}'),
                (JobState::Ok, '\u{2713}'),
            ],
        );
    }

    /// A state draws in the foreground of its `ui.job` scope alone, and a
    /// theme that leaves that scope unset draws it in the scope that the state
    /// falls back to.
    #[test]
    fn a_state_draws_in_its_job_scope_or_its_fallback() {
        let theme = |job_scopes: &str| {
            let text = format!(
                r##"theme t {{
                    ui.statusline.run.fg = "#000001";
                    ui.badge.complete.fg = "#000002";
                    ui.badge.error.fg = "#000003";
                    ui.text.muted.fg = "#000004";
                    {job_scopes}
                }}"##
            );
            let (config, _) = stoat_config::parse(&text);
            Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads")
        };
        let styles = |theme: &Theme| {
            [
                JobState::Running,
                JobState::Ok,
                JobState::Failed,
                JobState::Stopped,
            ]
            .map(|state| super::state_style(theme, state))
        };
        let fg = |blue: u8| Style::default().fg(Color::Rgb(0, 0, blue));

        let fallback = styles(&theme(""));
        let set = styles(&theme(
            r##"ui.job.running = { fg: "#000011", bg: "#0000ff" };
                ui.job.ok.fg = "#000012";
                ui.job.failed.fg = "#000013";
                ui.job.stopped.fg = "#000014";"##,
        ));
        assert_eq!(
            (fallback, set),
            (
                [fg(1), fg(2), fg(3), fg(4)],
                [fg(0x11), fg(0x12), fg(0x13), fg(0x14)],
            ),
        );
    }

    /// A Job names its Cmd by the first two words of the line, one space apart.
    #[test]
    fn a_job_view_names_the_first_two_words_of_its_line() {
        let name = |line: &str| {
            super::view_of(
                CmdId::default(),
                &Cmd::new(line.to_owned(), PathBuf::from("/w"), 40),
            )
            .name
        };

        assert_eq!(
            [name("cargo test -p stoat"), name("htop"), name("sleep  30")],
            ["cargo test", "htop", "sleep 30"],
        );
    }

    /// A Glance in cells ends on the cell edge nearest its chip's right edge.
    /// A chip at the board's pixels that ends 1 px into the cell 79 sets that
    /// edge before the cell, one that ends 5 px into it after the cell, and a
    /// chip in cells sets the edge after its last cell.
    #[test]
    fn a_glance_ends_on_the_cell_edge_nearest_its_chip() {
        let span = |px: Option<Range<u32>>| TraySpan {
            cmd: CmdId::default(),
            cells: 63..80,
            px,
        };

        assert_eq!(
            [
                span(Some(570..712)).right_edge(Some(9)),
                span(Some(570..716)).right_edge(Some(9)),
                span(None).right_edge(Some(9)),
            ],
            [79, 80, 80],
        );
    }
}
