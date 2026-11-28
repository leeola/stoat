use super::jump;
use crate::{
    agent_goto,
    app::{Stoat, UpdateEffect},
    buffer_lifecycle,
    buffer_registry::OpenOrigin,
    command_palette::{self, Availability, PaletteCommand, RunLine},
    commit_picker,
    file_finder::OpenIntent,
    host::{FsHost, OffsetEncoding},
    input_history::InputHistory,
    jobs,
    pane::{Axis, FocusTarget, PaneId, View},
    render::{self, paint::style_rgb},
    run::{
        cargo::CmdReport,
        kind::{self, CargoKind, RunKind},
        pty::{self, CmdEnv, CmdSink},
        vterm::Handoff,
        Cmd, CmdId, PromptInfo, RunId, RunState, VtermGrid,
    },
    term_session::{TermId, ViewLocation},
    theme::scope,
    user_command::{self, run::PlannedStep, CommandSet},
    workspace::{Workspace, WorkspaceId},
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};
use stoat_action::{registry, ActionKind};

pub(super) fn open_run(stoat: &mut Stoat) -> UpdateEffect {
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let focused = ws.panes.focus();

    let state = RunState::new(ws, executor.clone());
    let run_id = ws.runs.insert(state);

    buffer_lifecycle::replace_pane_view(ws, &executor, focused, View::Run(run_id));
    stoat.transition_mode("insert".into());
    UpdateEffect::Redraw
}

/// Run the line at the focused Run pane's prompt.
///
/// An Enter at an empty prompt goes to the newest block instead, as
/// [`block_enter`] takes it. A line whose program is `claude` starts an agent
/// in a tab of its own and leaves a Stub, as [`hand_off_agent`] starts it.
///
/// A line whose head names a command runs that command, as
/// [`command_palette::resolve_line`] reads it. An action dispatches and
/// leaves no block, and a config command starts with the typed line, as the
/// palette starts one. A bare `cd` goes to `~`. An argument that does not
/// parse sets the status line and leaves the line at the prompt. Any other
/// line runs as a shell line in a new Cmd.
pub(super) fn run_submit(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    let focused = ws.panes.focus();
    let View::Run(id) = ws.panes.pane(focused).view else {
        return UpdateEffect::None;
    };
    let text = {
        let Some(run_state) = ws.runs.get(id) else {
            return UpdateEffect::None;
        };
        run_state.input.text(ws)
    };
    if text.is_empty() {
        let newest = ws.runs.get(id).and_then(|run| run.blocks.last().copied());
        return match newest {
            Some(cmd) => block_enter(stoat, cmd),
            None => UpdateEffect::None,
        };
    }

    // A shell's bare `cd` goes home, and `SetCwd` takes a path.
    let line = match text.trim() {
        "cd" => "cd ~",
        _ => text.as_str(),
    };
    let agent = kind::run_kind(line) == RunKind::Agent;
    let ctx = Availability::from_stoat(stoat);
    let resolved = match agent {
        true => None,
        false => command_palette::resolve_line(line, &ctx, &stoat.commands),
    };
    let command = match resolved.transpose() {
        Ok(command) => command,
        Err(message) => {
            stoat.set_status(message);
            return UpdateEffect::Redraw;
        },
    };

    let entry = history_entry(&text, &ctx, &stoat.commands);
    let ran_at = commit_picker::now_epoch(&stoat.executor);
    let ws = stoat.active_workspace_mut();
    ws.palette_history.push_at(entry, Some(ran_at));
    ws.palette_history.reset();
    let Some(input) = ws.runs.get(id).map(|run_state| run_state.input.clone()) else {
        return UpdateEffect::None;
    };
    input.replace_text(ws, "");

    if agent {
        return hand_off_agent(stoat, &text, true);
    }
    match command {
        Some(RunLine::Action(entry, params)) => match (entry.create)(&params) {
            Ok(action) => super::dispatch(stoat, &*action),
            Err(err) => {
                tracing::warn!(
                    target: "stoat::command",
                    command = entry.def.name(),
                    %err,
                    "run prompt action rejected"
                );
                UpdateEffect::Redraw
            },
        },
        Some(RunLine::User(command, values)) => {
            user_command::run::start(stoat, &command, values, &text)
        },
        None => run_shell_line(stoat, id, focused, &text),
    }
}

/// Run `text` as a shell line in a new Cmd on the stack of the run `id`, which
/// the split pane `pane` shows.
fn run_shell_line(stoat: &mut Stoat, id: RunId, pane: PaneId, text: &str) -> UpdateEffect {
    let width = cmd_width(stoat.active_workspace(), pane, Some(id));
    let cmd = start_cmd(stoat, text, width);
    let Workspace { runs, cmds, .. } = stoat.active_workspace_mut();
    if let Some(run_state) = runs.get_mut(id) {
        run_state.blocks.push(cmd);
        // Submitting snaps the output back to the prompt, like a terminal.
        run_state.scroll_offset = 0;
        run_state.trim_blocks(cmds);
    }
    tracing::info!(target: "stoat::run", command = %text, "run pane command started");
    UpdateEffect::Redraw
}

/// Resolve the prompt of each Run pane of the active workspace whose text
/// changed since its last resolve, so the painter reads the command token
/// and the tag at its right without a lookup of its own.
///
/// One [`Availability`] snapshot and the configured commands serve every
/// prompt, as [`prompt_info`] reads a text.
///
/// Each prompt also learns on every pass whether it shows the line that the
/// active walk of the command history recalled, because a walk ends with no
/// prompt's text changing. A Run pane drops its record of a recalled line
/// once no walk is active.
pub(crate) fn sync_run_prompts(stoat: &mut Stoat) {
    let (texts, walking, changed) = {
        let ws = stoat.active_workspace();
        let texts: Vec<(RunId, String)> = ws
            .runs
            .iter()
            .map(|(id, run)| (id, run.input.text(ws)))
            .collect();
        let changed = texts
            .iter()
            .any(|(id, text)| ws.runs.get(*id).is_some_and(|run| run.prompt.text != *text));
        (texts, ws.palette_history.is_walking(), changed)
    };

    let resolve = changed.then(|| (Availability::from_stoat(stoat), stoat.commands.clone()));
    let runs = &mut stoat.active_workspace_mut().runs;
    for (id, text) in texts {
        let Some(run) = runs.get_mut(id) else {
            continue;
        };
        if !walking {
            run.recalled = None;
        }
        let recalled = run.recalled.as_deref() == Some(text.as_str());
        if let Some((ctx, commands)) = resolve.as_ref()
            && run.prompt.text != text
        {
            run.prompt = prompt_info(text, ctx, commands);
        }
        run.prompt.recalled = recalled;
    }
}

/// What the prompt shows for `text`, its head resolved against `ctx` and
/// `commands` by the palette's rule for a head.
///
/// The command token runs from the text's start to the end of a head that
/// names a command, or to the end of the first word of a Parsed or Agent
/// line, so `cargo` takes the command color beside the `cargo test` chip.
/// Any other line has no token. The chip is the line's Kind Chip, and the
/// source is the Source Tag of the command that the head names.
fn prompt_info(text: String, ctx: &Availability, commands: &CommandSet) -> PromptInfo {
    let trimmed = text.trim_start();
    let lead = text.len() - trimmed.len();
    let first_word = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    let head = command_palette::line_head(&text);
    let command = Some(head)
        .filter(|head| !head.is_empty())
        .and_then(|head| command_palette::resolve_command(head, ctx, commands));

    let kind = kind::run_kind(&text);
    let token_end = match (&command, kind) {
        (Some(_), _) => lead + head.len(),
        (None, RunKind::Parsed(_) | RunKind::Agent) => lead + first_word,
        (None, _) => 0,
    };
    let source = command.as_ref().and_then(|command| match command {
        PaletteCommand::User(user) => Some(user.source_tag()),
        PaletteCommand::Action(_) => render::command_palette::source_tag(command),
    });
    PromptInfo {
        token_len: text[..token_end].chars().count(),
        chip: kind.chip(),
        source,
        recalled: false,
        text,
    }
}

/// Take an Enter to the Cmd `id`, the newest block of a Run pane's stack or the
/// Cmd that the palette's Run Block shows, and answer a redraw when the Enter
/// acted.
///
/// A finished Cmd whose report located a test failure or a build error goes
/// to the first of them, as [`CmdReport::first_location`] picks it and
/// [`go_to_location`] opens it. rustc counts a column in chars, so the column
/// lands as UTF-32. A finished block of matches goes to its first match,
/// whose column a search tool counts in bytes. A finished Cmd that the
/// palette shows with no located failure opens its output, as
/// [`open_cmd_output`] does. A Stub goes to its tab, as
/// [`super::terminal::show_terminal`] reveals it, which reports that the
/// terminal exited once the tab's session ended. A Cmd in Jobs opens the
/// Glance of its Job, as [`jobs::show_glance`] opens it, because the pane
/// shows a Stub of it and the Glance is the view of a Job. Every other Cmd
/// takes the Enter as nothing.
pub(super) fn block_enter(stoat: &mut Stoat, id: CmdId) -> UpdateEffect {
    if stoat
        .active_workspace()
        .cmds
        .get(id)
        .is_some_and(|cmd| cmd.in_jobs)
    {
        jobs::show_glance(stoat, id);
        return UpdateEffect::Redraw;
    }
    let stub = stoat
        .active_workspace()
        .cmds
        .get(id)
        .and_then(|cmd| cmd.handoff.as_ref())
        .map(|handoff| handoff.term);
    if let Some(term) = stub {
        return super::terminal::show_terminal(stoat, term, OpenIntent::Replace);
    }

    let found = stoat.active_workspace().cmds.get(id).and_then(|cmd| {
        if let Some(first) = cmd.finished_locations().and_then(<[_]>::first) {
            return Some((cmd.cwd.clone(), first.clone(), OffsetEncoding::Utf8));
        }
        let location = cmd.finished_report().and_then(CmdReport::first_location)?;
        Some((cmd.cwd.clone(), location.clone(), OffsetEncoding::Utf32))
    });
    if let Some((cwd, location, encoding)) = found {
        go_to_location(
            stoat,
            &cwd,
            &location.path,
            location.line,
            location.column,
            encoding,
        );
        return UpdateEffect::Redraw;
    }

    let shown = stoat.run_block_cmd() == Some(id);
    let finished = stoat
        .active_workspace()
        .cmds
        .get(id)
        .is_some_and(|cmd| cmd.finished);
    if !(shown && finished) {
        return UpdateEffect::None;
    }
    open_cmd_output(stoat, id);
    UpdateEffect::Redraw
}

/// Show the output of the Cmd `id` in a new scratch buffer, in the pane that
/// [`agent_goto::target_pane`] picks, which takes the focus.
fn open_cmd_output(stoat: &mut Stoat, id: CmdId) {
    let Some(text) = stoat.active_workspace().cmds.get(id).map(|cmd| {
        let grid = &cmd.grid;
        grid.text_in(0..usize::from(grid.width()), 0..grid.rendered_line_count())
    }) else {
        return;
    };
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let pane = agent_goto::target_pane(ws, executor);
    ws.focus = FocusTarget::SplitPane;
    ws.panes.set_focus(pane);
    buffer_lifecycle::show_scratch_with_text(stoat, &text);
}

/// Open the file at `path` with the cursor on `line` and `column`, both
/// counted from 1, and answer whether it opened.
///
/// The file opens in the pane that [`agent_goto::target_pane`] picks, since
/// the focused pane shows the Run pane, and that pane takes the focus. Its
/// jumplist records where it was. `column` counts in the units of `encoding`.
///
/// A path that names no file, as [`located_file`] reads it from `base`, sets
/// the status `no file <path>` and opens nothing.
fn go_to_location(
    stoat: &mut Stoat,
    base: &Path,
    path: &str,
    line: u32,
    column: u32,
    encoding: OffsetEncoding,
) -> bool {
    let Some(file) = located_file(&*stoat.fs_host, base, path) else {
        stoat.set_status(format!("no file {path}"));
        return false;
    };

    let target = {
        let executor = stoat.executor.clone();
        let ws = stoat.active_workspace_mut();
        let pane = agent_goto::target_pane(ws, executor);
        ws.focus = FocusTarget::SplitPane;
        ws.panes.set_focus(pane);
        pane
    };
    jump::push_jump(stoat);
    if buffer_lifecycle::open_file_in_pane_now(stoat, target, &file, OpenOrigin::Visited).is_none()
    {
        return false;
    }

    let Some(offset) =
        stoat.offset_for_focused_point(line.saturating_sub(1), column.saturating_sub(1), encoding)
    else {
        return false;
    };
    stoat.collapse_focused_cursor_to(offset);
    true
}

/// The file that a location's `path` names, read from `base`.
///
/// An absolute path names itself. A relative one names the first file it
/// joins to from `base` or from an ancestor of `base`, since cargo names a
/// path from the workspace root and a Cmd can run in a member's directory.
/// `None` when no path it names is a file.
fn located_file(fs: &dyn FsHost, base: &Path, path: &str) -> Option<PathBuf> {
    let is_file =
        |candidate: &Path| matches!(fs.metadata(candidate), Ok(Some(meta)) if !meta.is_dir);
    if Path::new(path).is_absolute() {
        return Some(PathBuf::from(path)).filter(|file| is_file(file));
    }
    base.ancestors()
        .map(|dir| dir.join(path))
        .find(|file| is_file(file))
}

/// Flip a block between its report or its matches and its raw output, the Cmd
/// that the palette's Run Block shows or else the newest block of the focused
/// Run pane that is not in Jobs.
///
/// Only a block with a [`Cmd::finished_report`] or
/// [`Cmd::finished_locations`] flips, so the key does nothing while the Cmd
/// runs and for a Cmd that keeps neither. A Cmd in Jobs is passed, because
/// the pane shows a Stub of it.
pub(super) fn run_toggle_view(stoat: &mut Stoat) -> UpdateEffect {
    let shown = stoat.run_block_cmd();
    let ws = stoat.active_workspace_mut();
    let newest = || {
        let View::Run(run) = ws.panes.pane(ws.panes.focus()).view else {
            return None;
        };
        ws.runs
            .get(run)?
            .blocks
            .iter()
            .rev()
            .copied()
            .find(|id| ws.cmds.get(*id).is_some_and(|cmd| !cmd.in_jobs))
    };
    let Some(id) = shown.or_else(newest) else {
        return UpdateEffect::None;
    };
    let Some(cmd) = ws
        .cmds
        .get_mut(id)
        .filter(|cmd| cmd.finished_report().is_some() || cmd.finished_locations().is_some())
    else {
        return UpdateEffect::None;
    };
    cmd.raw_view = !cmd.raw_view;
    UpdateEffect::Redraw
}

/// Open the matches of the newest finished block of matches on the focused
/// Run pane's stack as a location list.
///
/// The matches resolve on a worker against the Cmd's cwd, as the matches of
/// a `locations` run from the palette resolve, and the list opens once they
/// land. A location picked from the list opens beside the Run pane, so the
/// stack stays. A block in Jobs is passed, because the pane shows a Stub of
/// it.
pub(super) fn run_location_list(stoat: &mut Stoat) -> UpdateEffect {
    let found = {
        let ws = stoat.active_workspace();
        let View::Run(run) = ws.panes.pane(ws.panes.focus()).view else {
            return UpdateEffect::None;
        };
        ws.runs.get(run).and_then(|run_state| {
            run_state
                .blocks
                .iter()
                .rev()
                .filter_map(|id| ws.cmds.get(*id))
                .filter(|cmd| !cmd.in_jobs)
                .find_map(|cmd| {
                    let locations = cmd.finished_locations()?;
                    Some((locations.to_vec(), cmd.cwd.clone()))
                })
        })
    };
    let Some((locations, cwd)) = found else {
        return UpdateEffect::None;
    };
    user_command::run::spawn_resolve_locations(stoat, locations, cwd);
    UpdateEffect::Redraw
}

/// Run a finished Cmd again in place, the Cmd of the palette's Run Block when
/// the stage shows, else the newest finished Cmd of the focused Run pane's
/// stack that is not in Jobs.
///
/// A running Cmd of the Run Block stays as it is, and so does a Run pane with
/// no such Cmd. A Stub whose tab's session lives counts as running, because
/// its program runs on in that tab. A Cmd in Jobs is passed, because the pane
/// shows a Stub of it and the tray carries it. The Cmd keeps its place, as
/// [`restart_cmd`] starts it.
pub(super) fn run_again(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace();
    let finished = |id: &CmdId| {
        ws.cmds.get(*id).is_some_and(|cmd| {
            let tab_lives = cmd
                .handoff
                .as_ref()
                .is_some_and(|handoff| ws.terms.contains_key(handoff.term));
            cmd.finished && !tab_lives
        })
    };
    let id = match stoat.run_block_cmd() {
        Some(shown) => Some(shown).filter(finished),
        None => {
            let View::Run(run) = ws.panes.pane(ws.panes.focus()).view else {
                return UpdateEffect::None;
            };
            ws.runs.get(run).and_then(|run_state| {
                run_state
                    .blocks
                    .iter()
                    .rev()
                    .copied()
                    .filter(|id| ws.cmds.get(*id).is_some_and(|cmd| !cmd.in_jobs))
                    .find(finished)
            })
        },
    };
    let Some(id) = id else {
        return UpdateEffect::None;
    };
    restart_cmd(stoat, id).merge(UpdateEffect::Redraw)
}

/// Start the next run of the Cmd `id` with an empty output, in the directory
/// and in the place where it ran before, and answer the effect of the action
/// steps that ran before its first process.
///
/// A Stub runs in its block again, with the kind that [`steps_kind`] reads
/// from its line and its steps. An agent's Stub starts no process. It starts
/// the agent again in a new tab, as [`open_agent_tab`] opens it, and stays a
/// Stub of that tab.
pub(crate) fn restart_cmd(stoat: &mut Stoat, id: CmdId) -> UpdateEffect {
    let agent_line = stoat
        .active_workspace()
        .cmds
        .get(id)
        .filter(|cmd| cmd.handoff.as_ref().is_some_and(|handoff| handoff.agent))
        .map(|cmd| cmd.run_text().to_owned());
    if let Some(line) = agent_line {
        if let Some(handoff) = open_agent_tab(stoat, &line)
            && let Some(cmd) = stoat.active_workspace_mut().cmds.get_mut(id)
        {
            cmd.handoff = Some(handoff);
        }
        return UpdateEffect::None;
    }

    let Some(cmd) = stoat.active_workspace_mut().cmds.get_mut(id) else {
        return UpdateEffect::None;
    };
    cmd.grid = VtermGrid::new(cmd.grid.width());
    cmd.selection = None;
    cmd.handoff = None;
    cmd.kind = steps_kind(&cmd.command, &cmd.steps);
    start_process(stoat, id)
}

/// Hand the Cmd `id`, whose output asked for the alternate screen, to a new
/// terminal tab that runs its text again, and leave the Cmd as a Stub.
///
/// The Cmd's process is killed and the Cmd ends. The tab runs `bash -c` of
/// the Cmd's text in the Cmd's cwd and takes the focus, because the program
/// needs the keys. It goes by the text's program word until the program sets
/// a title, and it closes when the program ends, as [`retire_handoff`] closes
/// it. The Cmd of the palette's Run Block closes the palette and leaves the
/// store, because a Stub is a row of a Run pane. A Job leaves the Job Tray,
/// and a Job that no stack holds leaves the store too. A spawn that fails
/// ends the Cmd with the error line `handoff failed`.
pub(crate) fn hand_off(stoat: &mut Stoat, id: CmdId) {
    let now = stoat.executor.now();
    let Some(cmd) = stoat.active_workspace_mut().cmds.get_mut(id) else {
        return;
    };
    if let Some(process) = cmd.process.take() {
        process.kill();
    }
    cmd.finished = true;
    cmd.ended = Some(now);
    cmd.kind = RunKind::FullTerminal;
    let (text, cwd) = (cmd.run_text().to_owned(), cmd.cwd.clone());

    // A line of assignments alone names no program, so the tab goes by the
    // whole line.
    let label = kind::program_word(&text).unwrap_or(&text).to_owned();
    let args = ["-c".to_owned(), text];
    let view =
        super::terminal::spawn_terminal_view_with(stoat, "bash", &args, &cwd, Some(label.clone()));
    let View::Terminal(term) = view else {
        if let Some(cmd) = stoat.active_workspace_mut().cmds.get_mut(id) {
            cmd.error = Some("handoff failed".into());
        }
        return;
    };
    if let Some(session) = stoat.active_workspace_mut().terms.get_mut(term) {
        session.closes_tab_on_exit = true;
    }
    open_tab_on(stoat, view);

    if stoat.run_block_cmd() == Some(id) {
        if let Some(palette) = stoat.command_palette.take() {
            super::palette::dispose_palette(stoat, palette);
        }
        stoat.active_workspace_mut().cmds.remove(id);
        return;
    }
    let ws = stoat.active_workspace_mut();
    if let Some(cmd) = ws.cmds.get_mut(id) {
        cmd.handoff = Some(Handoff {
            term,
            label,
            agent: false,
        });
    }
    if jobs::take(ws, id) && !ws.runs.values().any(|run| run.blocks.contains(&id)) {
        ws.cmds.remove(id);
    }
}

/// Hand each Cmd that waits on a hand-off to a terminal tab, as [`hand_off`]
/// hands it, in the workspace that holds the Cmd.
///
/// A Cmd waits on a hand-off when its start found that its program needs a
/// full terminal. Its kind is then `FullTerminal`, and it has not finished
/// and holds no process and no handoff. The frame's background pass runs
/// this, because a Cmd takes its place in a stack or in the palette's Run
/// Block after its start, and the hand-off reads that place.
pub(crate) fn pump_handoffs(stoat: &mut Stoat) {
    let waiting: Vec<(WorkspaceId, Vec<CmdId>)> = stoat
        .workspaces
        .iter()
        .map(|(workspace, ws)| {
            let ids = ws
                .cmds
                .iter()
                .filter(|(_, cmd)| {
                    cmd.kind == RunKind::FullTerminal
                        && !cmd.finished
                        && cmd.process.is_none()
                        && cmd.handoff.is_none()
                })
                .map(|(id, _)| id)
                .collect();
            (workspace, ids)
        })
        .collect();
    for (workspace, ids) in waiting {
        stoat.in_workspace(workspace, |stoat| {
            for id in ids {
                hand_off(stoat, id);
            }
        });
    }
}

/// Start the agent that `line` runs in a new tab, and with `stub`, leave a
/// Stub of the line on the stack of the focused Run pane.
///
/// The line starts no Cmd process, because a Cmd runs under `TERM=dumb`,
/// where the agent's terminal UI does not draw, and without the agent's
/// environment. The Run pane is read before the tab opens, because the new
/// tab takes the focus. A spawn that fails leaves no Stub, as
/// [`open_agent_tab`] reports it.
pub fn hand_off_agent(stoat: &mut Stoat, line: &str, stub: bool) -> UpdateEffect {
    let stack = {
        let ws = stoat.active_workspace();
        match ws.panes.pane(ws.panes.focus()).view {
            View::Run(run) if stub => Some((run, run_pane_width(stoat))),
            _ => None,
        }
    };
    let Some(handoff) = open_agent_tab(stoat, line) else {
        return UpdateEffect::Redraw;
    };
    let Some((run, width)) = stack else {
        return UpdateEffect::Redraw;
    };

    let ws = stoat.active_workspace_mut();
    let mut cmd = Cmd::new(line.to_owned(), ws.git_root.clone(), width);
    cmd.finished = true;
    cmd.handoff = Some(handoff);
    let id = ws.cmds.insert(cmd);
    let Workspace { runs, cmds, .. } = ws;
    if let Some(run_state) = runs.get_mut(run) {
        run_state.blocks.push(id);
        run_state.scroll_offset = 0;
        run_state.trim_blocks(cmds);
    }
    UpdateEffect::Redraw
}

/// Start the agent that `line` runs in a new tab, and answer the handoff
/// that a Stub of the line keeps, or `None` when the agent did not start.
///
/// The session runs `bash -c` of the line with the agent's environment, as
/// [`super::agent::spawn_claude_term`] spawns it, and the tab goes by
/// `claude` until the agent sets a title. A spawn that fails reports `claude
/// did not start` in the status line.
fn open_agent_tab(stoat: &mut Stoat, line: &str) -> Option<Handoff> {
    let Some(term) = super::agent::spawn_claude_term(stoat, Some(line)) else {
        stoat.set_status("claude did not start");
        return None;
    };
    let label = "claude".to_owned();
    if let Some(session) = stoat.active_workspace_mut().terms.get_mut(term) {
        session.label = Some(label.clone());
    }
    open_tab_on(stoat, View::Agent(term));
    Some(Handoff {
        term,
        label,
        agent: true,
    })
}

/// Open a new tab whose one pane shows `view`, and give that pane the focus,
/// because the program it runs needs the keys.
fn open_tab_on(stoat: &mut Stoat, view: View) {
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    ws.new_tab(&executor);
    let pane = ws.panes.focus();
    buffer_lifecycle::replace_pane_view(ws, &executor, pane, view);
    ws.focus = FocusTarget::SplitPane;
    super::tab::relayout(stoat);
}

/// Close the tab that a handoff opened for the ended session `term`, and
/// answer whether it closed.
///
/// The tab closes when the session's
/// [`TermSession::closes_tab_on_exit`](crate::term_session::TermSession::closes_tab_on_exit)
/// is set, its pane is the tab's only split pane, and the workspace has
/// another tab. The tab exists for that program, and its last pane turns
/// into a scratch buffer otherwise. The workspace goes back to the tab it
/// left, as [`super::tab::close_tab_at`] moves it.
pub(crate) fn retire_handoff(stoat: &mut Stoat, term: TermId) -> bool {
    let ws = stoat.active_workspace();
    let handed_off = ws
        .terms
        .get(term)
        .is_some_and(|session| session.closes_tab_on_exit);
    let Some(ViewLocation::Pane { tab, pane }) = ws.term_location(term) else {
        return false;
    };
    let tree = match tab == ws.active_tab {
        true => Some(&ws.panes),
        false => ws.tabs.get(tab).and_then(|slot| slot.parked.as_ref()),
    };
    let alone = tree.is_some_and(|tree| tree.split_pane_ids() == [pane]);
    if !(handed_off && alone && ws.tabs.len() > 1) {
        return false;
    }
    super::tab::close_tab_at(stoat, tab);
    true
}

/// Move the Cmd of the palette's Run Block, running or finished, onto a Run
/// pane's stack, and close the palette.
///
/// The Cmd stays in the store and its process runs on. The Run pane, as
/// [`append_to_run_pane`] picks it, takes the focus and its prompt takes
/// typing.
pub(super) fn run_block_to_pane(stoat: &mut Stoat) -> UpdateEffect {
    let Some(cmd) = stoat.run_block_cmd() else {
        return UpdateEffect::None;
    };
    let Some(palette) = stoat.command_palette.take() else {
        return UpdateEffect::None;
    };
    super::palette::dispose_palette(stoat, palette);
    append_to_run_pane(stoat, cmd, true);
    UpdateEffect::Redraw
}

/// Interrupt the newest running Cmd of the focused Run pane, and mark the run
/// as one that the user stopped.
///
/// A Cmd in Jobs is passed, because the pane shows a Stub of it and the tray
/// carries it.
pub(super) fn run_interrupt(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    let focused = ws.panes.focus();
    let View::Run(id) = ws.panes.pane(focused).view else {
        return UpdateEffect::None;
    };
    let Some(run_state) = ws.runs.get(id) else {
        return UpdateEffect::None;
    };
    let newest_running = run_state.blocks.iter().rev().copied().find(|id| {
        ws.cmds
            .get(*id)
            .is_some_and(|cmd| !cmd.finished && !cmd.in_jobs)
    });
    if let Some(cmd) = newest_running.and_then(|id| ws.cmds.get_mut(id))
        && let Some(process) = &cmd.process
    {
        process.send_interrupt();
        cmd.stopped = true;
    }
    UpdateEffect::Redraw
}

/// Recall the previous command in the focused run pane's prompt.
pub(super) fn run_history_prev(stoat: &mut Stoat) -> UpdateEffect {
    walk_focused_run(stoat, InputHistory::prev)
}

/// Recall the next command toward the newest in the focused run pane's prompt.
pub(super) fn run_history_next(stoat: &mut Stoat) -> UpdateEffect {
    walk_focused_run(stoat, InputHistory::next)
}

/// Walk the workspace's command history with `step` from the focused Run
/// pane's prompt, and write the recalled line into the prompt. No-op when
/// focus is not on a Run pane.
///
/// The history holds palette lines, and a recalled entry comes back as
/// [`prompt_form`] reads it. A step past the newest match ends the walk and
/// writes back the typed text as it was typed, since that text is no entry.
///
/// The prompt records the line it shows, so its status names the recall. The
/// walk goes on while the prompt still shows that line, and any other text
/// starts a fresh walk with that text as its needle. The check reads the
/// record, not the entry of the prompt's text, because a prompt form need not
/// map back to its entry. The entry `run make` shows as `make`, which
/// [`history_entry`] stores as `r make`. A walk runs at a time, so every
/// other Run pane drops its record.
fn walk_focused_run(
    stoat: &mut Stoat,
    step: fn(&mut InputHistory, &str) -> Option<String>,
) -> UpdateEffect {
    let ctx = Availability::from_stoat(stoat);
    let commands = stoat.commands.clone();
    let ws = stoat.active_workspace_mut();
    let focused = ws.panes.focus();
    let View::Run(id) = ws.panes.pane(focused).view else {
        return UpdateEffect::None;
    };
    let Some(input) = ws.runs.get(id).map(|run_state| run_state.input.clone()) else {
        return UpdateEffect::None;
    };

    let current = input.text(ws);
    let walks_on = ws
        .runs
        .get(id)
        .and_then(|run_state| run_state.recalled.as_deref())
        == Some(current.as_str());
    if !walks_on {
        ws.palette_history.reset();
    }
    let Some(recalled) = step(&mut ws.palette_history, &current) else {
        return UpdateEffect::Redraw;
    };
    let shown = match ws.palette_history.is_walking() {
        true => prompt_form(&recalled, &ctx, &commands),
        false => recalled,
    };
    input.replace_text(ws, &shown);
    for (run_id, run_state) in ws.runs.iter_mut() {
        run_state.recalled = (run_id == id).then(|| shown.clone());
    }
    UpdateEffect::Redraw
}

/// The palette line that stores the Run pane line `line` in the workspace's
/// command history.
///
/// A line whose head names a command is stored as typed, because the palette
/// runs it the same. Any other line is stored behind the head of the `run`
/// command, so the palette lists it as that command with the line as its
/// argument.
fn history_entry(line: &str, ctx: &Availability, commands: &CommandSet) -> String {
    let head = command_palette::line_head(line);
    if !head.is_empty() && command_palette::resolve_command(head, ctx, commands).is_some() {
        return line.to_owned();
    }
    registry::lookup("Run").map_or_else(
        || line.to_owned(),
        |run| {
            let head = command_palette::history_head(&PaletteCommand::Action(run));
            format!("{head} {line}")
        },
    )
}

/// The Run pane prompt's form of the command history's entry `entry`.
///
/// An entry that stores a shell line behind the head of the `run` command
/// shows as the bare line, because the bare line runs the same at the prompt.
/// The head stays when the line's own head names a command, since the bare
/// line would run that command. Any other entry shows as stored.
fn prompt_form(entry: &str, ctx: &Availability, commands: &CommandSet) -> String {
    let Some((first, rest)) = entry.split_once(' ') else {
        return entry.to_owned();
    };
    let names_run = matches!(
        command_palette::resolve_command(first, ctx, commands),
        Some(PaletteCommand::Action(found)) if found.def.kind() == ActionKind::Run
    );
    let rest_head = command_palette::line_head(rest);
    let rest_names_command = !rest_head.is_empty()
        && command_palette::resolve_command(rest_head, ctx, commands).is_some();
    match names_run && !rest_names_command {
        true => rest.to_owned(),
        false => entry.to_owned(),
    }
}

/// Run `line` as the `run` command runs it, as a Cmd on a Run pane's stack.
///
/// The Cmd joins the Run pane that [`append_to_run_pane`] picks, and the
/// focus stays where it is, so a user who ran the line from the palette works
/// on in the pane behind. A Cmd that a `Ctrl-Enter` submit starts goes to the
/// Job Tray instead, as [`jobs::claim_for_jobs`] claims it. A line of the
/// Agent kind starts its agent tab and leaves no Stub, because no stack holds
/// it.
pub(super) fn run_line(stoat: &mut Stoat, line: &str) -> UpdateEffect {
    if kind::run_kind(line) == RunKind::Agent {
        return hand_off_agent(stoat, line, false);
    }

    let width = run_pane_width(stoat);
    let id = start_cmd(stoat, line, width);
    if !jobs::claim_for_jobs(stoat, id) {
        append_to_run_pane(stoat, id, false);
    }
    tracing::info!(target: "stoat::run", command = %line, ?id, "run started");
    UpdateEffect::Redraw
}

/// Insert a Cmd of `line` in the active workspace's store, with the workspace
/// root as its cwd, and start its process.
fn start_cmd(stoat: &mut Stoat, line: &str, width: u16) -> CmdId {
    // A line with no step dispatches no action, so its start has no effect
    // to pass on.
    let (id, _) = start_cmd_steps(stoat, line, Vec::new(), None, width);
    id
}

/// Insert a Cmd of `line` in the active workspace's store, with the workspace
/// root as its cwd and a grid `width` cells wide, start its run of `steps`,
/// and answer the effect of the action steps that ran before its first
/// process.
///
/// A config command's line names the command, and its planned steps are its
/// run, as [`run_steps`] runs them. A Cmd with no step runs its line. The
/// Run Kind is the one that [`steps_kind`] reads, and `source` is the Source
/// Tag that the Cmd's header shows.
pub(crate) fn start_cmd_steps(
    stoat: &mut Stoat,
    line: &str,
    steps: Vec<PlannedStep>,
    source: Option<(&'static str, &'static str)>,
    width: u16,
) -> (CmdId, UpdateEffect) {
    let ws = stoat.active_workspace_mut();
    let mut cmd = Cmd::new(line.to_owned(), ws.git_root.clone(), width);
    cmd.kind = steps_kind(line, &steps);
    cmd.steps = steps;
    cmd.source = source;
    let id = ws.cmds.insert(cmd);
    (id, start_process(stoat, id))
}

/// The Run Kind of a Cmd of `line` that runs `steps`.
///
/// A plan of one shell step reads as its shell text, and a longer plan as a
/// plain line, because a report reads the output of one program. A Cmd with
/// no step reads as its line.
fn steps_kind(line: &str, steps: &[PlannedStep]) -> RunKind {
    match steps {
        [] => kind::run_kind(line),
        [PlannedStep::Shell(shell)] => kind::run_kind(shell),
        _ => RunKind::Line,
    }
}

/// Insert a finished Cmd of `line` whose run of `steps` went on a worker and
/// printed `output`, in the active workspace's store, and answer its id.
///
/// The Cmd is built as [`start_cmd_steps`] builds one, at the width that
/// [`run_pane_width`] gives, and keeps a list of locations, so a run again on
/// its own PTY reads its matches. Its output reaches its grid as a PTY writes
/// it, a carriage return before each line feed. It ends with `exit_status`,
/// ran from `started` to now, and counts one run.
pub(crate) fn finished_cmd(
    stoat: &mut Stoat,
    line: &str,
    steps: Vec<PlannedStep>,
    source: Option<(&'static str, &'static str)>,
    output: &[u8],
    exit_status: Option<i32>,
    started: Instant,
) -> CmdId {
    let width = run_pane_width(stoat);
    let now = stoat.executor.now();
    let ws = stoat.active_workspace_mut();
    let mut cmd = Cmd::new(line.to_owned(), ws.git_root.clone(), width);
    cmd.kind = steps_kind(line, &steps);
    cmd.reset_report();
    cmd.steps = steps;
    cmd.source = source;
    cmd.locations = Some(Vec::new());

    let mut written = Vec::with_capacity(output.len());
    for &byte in output {
        if byte == b'\n' {
            written.push(b'\r');
        }
        written.push(byte);
    }
    cmd.feed(&written);

    cmd.finished = true;
    cmd.exit_status = exit_status;
    cmd.started = Some(started);
    cmd.ended = Some(now);
    cmd.run_count = 1;
    ws.cmds.insert(cmd)
}

/// The grid width of a Cmd that [`append_to_run_pane`] places, in chars.
///
/// It is the width that [`cmd_width`] gives the Run pane that takes the Cmd,
/// or the focused pane when a new pane splits it.
pub fn run_pane_width(stoat: &Stoat) -> u16 {
    let ws = stoat.active_workspace();
    let (pane, run) = run_pane_on_show(ws)
        .map_or_else(|| (ws.panes.focus(), None), |(pane, run)| (pane, Some(run)));
    cmd_width(ws, pane, run)
}

/// The grid width of a new Cmd on the stack of the run `run` that the split
/// pane `pane` shows, in chars, at least 20.
///
/// A run that last drew at the board's pixels holds the chars that its body
/// line holds at the Ui size, as [`RunBox::columns`] counts them. Any other
/// pane, and a pane with no run yet, holds its cells less three: the body
/// draws one column inside the stack, which stands one column inside each
/// side of the pane.
///
/// [`RunBox::columns`]: crate::run::RunBox::columns
fn cmd_width(ws: &Workspace, pane: PaneId, run: Option<RunId>) -> u16 {
    let pixel_box = run.and_then(|run| ws.runs.get(run)?.pixel_box);
    let columns = match pixel_box {
        Some(b) => b.columns(),
        None => ws.panes.pane(pane).area.width.saturating_sub(3),
    };
    columns.max(20)
}

/// Push the Cmd `cmd` onto a Run pane's stack, and answer that pane's run.
///
/// The focused split pane takes the Cmd when it shows a Run pane, else the
/// first split pane that shows one, else a new Run pane that splits the
/// focused pane downward, as `SplitDown` does. The stack snaps back to its
/// prompt. With `focus`, the pane takes the focus and its prompt takes
/// typing. Without it, the focus stays where it is.
pub(crate) fn append_to_run_pane(stoat: &mut Stoat, cmd: CmdId, focus: bool) -> RunId {
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let (pane, run) = match run_pane_on_show(ws) {
        Some(shown) => shown,
        None => {
            let focused = ws.panes.focus();
            let state = RunState::new(ws, executor);
            let run = ws.runs.insert(state);
            let pane = ws.panes.split(Axis::Horizontal);
            ws.panes.pane_mut(pane).view = View::Run(run);
            ws.panes.set_focus(focused);
            (pane, run)
        },
    };

    let Workspace { runs, cmds, .. } = &mut *ws;
    if let Some(run_state) = runs.get_mut(run) {
        run_state.blocks.push(cmd);
        run_state.scroll_offset = 0;
        run_state.trim_blocks(cmds);
    }
    if focus {
        ws.focus = FocusTarget::SplitPane;
        ws.panes.set_focus(pane);
        stoat.transition_mode("insert".into());
    }
    run
}

/// The split pane that shows a Run pane and its run, the focused pane when it
/// shows one and else the first such pane, or `None` with no Run pane on
/// show.
fn run_pane_on_show(ws: &Workspace) -> Option<(PaneId, RunId)> {
    let focused = ws.panes.focus();
    if let View::Run(run) = ws.panes.pane(focused).view {
        return Some((focused, run));
    }
    ws.panes
        .split_panes()
        .find_map(|(pane, shown)| match shown.view {
            View::Run(run) => Some((pane, run)),
            _ => None,
        })
}

/// Start the next run of the Cmd `id` of the active workspace from its first
/// step, as [`run_steps`] runs it, and answer the effect of the action steps
/// that ran before its first process.
///
/// The run counts one more, starts now, and clears the end, the elapsed
/// seconds, the status, the stop, the report, and the matches of the run
/// before it.
fn start_process(stoat: &mut Stoat, id: CmdId) -> UpdateEffect {
    let now = stoat.executor.now();
    let Some(cmd) = stoat.active_workspace_mut().cmds.get_mut(id) else {
        return UpdateEffect::None;
    };

    cmd.run_count += 1;
    cmd.started = Some(now);
    cmd.ended = None;
    cmd.elapsed_secs = 0;
    cmd.finished = false;
    cmd.exit_status = None;
    cmd.stopped = false;
    cmd.error = None;
    cmd.reset_report();
    if let Some(locations) = cmd.locations.as_mut() {
        locations.clear();
    }
    cmd.raw_view = false;
    cmd.step = 0;
    run_steps(stoat, id, true)
}

/// Run the Cmd `id` of the active workspace from its current step, up to the
/// shell step whose process it waits on or to its end, and answer the effect
/// of the action steps that ran.
///
/// A Cmd with no step runs its line. A shell step runs as a `bash -c` of its
/// text, after a row of the text in `ui.text.muted` when the text is not the
/// Cmd's line, so each step's output reads under its text. An action step
/// dispatches as a key binding of it does, and the run goes on to the next
/// step. Past the last step, the Cmd ends with the status of the step before
/// it.
///
/// An action acts on the workspace on screen, so an action step that comes
/// due while the Cmd's workspace is not `on_screen` ends the Cmd with the line
/// `stopped, the workspace changed`.
pub(crate) fn run_steps(stoat: &mut Stoat, id: CmdId, on_screen: bool) -> UpdateEffect {
    let muted = style_rgb(stoat.theme.get(scope::UI_TEXT_MUTED).fg);
    let mut effect = UpdateEffect::None;
    loop {
        let now = stoat.executor.now();
        let Some(cmd) = stoat.active_workspace_mut().cmds.get_mut(id) else {
            return effect;
        };
        if cmd.steps.is_empty() {
            start_run_text(stoat, id);
            return effect;
        }
        let Some(step) = cmd.steps.get(cmd.step).cloned() else {
            cmd.finished = true;
            cmd.ended = Some(now);
            return effect;
        };

        match step {
            PlannedStep::Act(_) if !on_screen => {
                cmd.error = Some("stopped, the workspace changed".to_owned());
                cmd.exit_status = None;
                cmd.finished = true;
                cmd.ended = Some(now);
                return effect;
            },
            PlannedStep::Act(action) => {
                let ran = stoat.run_bound_actions(&Arc::from(vec![action]), None, false);
                effect = effect.merge(ran);
                let Some(cmd) = stoat.active_workspace_mut().cmds.get_mut(id) else {
                    return effect;
                };
                cmd.step += 1;
            },
            PlannedStep::Shell(text) => {
                if text != cmd.command {
                    let row = match muted {
                        Some([r, g, b]) => format!("\x1b[38;2;{r};{g};{b}m{text}\x1b[0m\r\n"),
                        None => format!("{text}\r\n"),
                    };
                    cmd.grid.feed(row.as_bytes());
                }
                cmd.shell = Some(text);
                start_run_text(stoat, id);
                return effect;
            },
        }
    }
}

/// Start the run text of the Cmd `id` of the active workspace as the process
/// of its current run, or leave the Cmd to a hand-off when its program needs
/// a full terminal.
///
/// A program that needs a full terminal, as [`needs_full_terminal`] reads the
/// setting `run.full_terminal`, starts no run under `TERM=dumb`, where it
/// draws no screen. The Cmd takes the kind `FullTerminal` instead, and
/// [`pump_handoffs`] hands it to a terminal tab once it holds its place.
fn start_run_text(stoat: &mut Stoat, id: CmdId) {
    let full_terminal = stoat
        .active_workspace()
        .cmds
        .get(id)
        .is_some_and(|cmd| needs_full_terminal(stoat, cmd.run_text()));
    if !full_terminal {
        spawn_run_text(stoat, id);
        return;
    }
    if let Some(cmd) = stoat.active_workspace_mut().cmds.get_mut(id) {
        cmd.kind = RunKind::FullTerminal;
    }
}

/// Whether `text` runs a program that needs a full terminal, one that the
/// setting `run.full_terminal` names, or with no setting one of
/// [`kind::FULL_TERMINAL_PROGRAMS`].
fn needs_full_terminal(stoat: &Stoat, text: &str) -> bool {
    match stoat.settings.run_full_terminal.as_deref() {
        Some(programs) => kind::needs_full_terminal(text, programs),
        None => kind::needs_full_terminal(text, &kind::FULL_TERMINAL_PROGRAMS),
    }
}

/// Spawn a `bash -c` of the run text of the Cmd `id` of the active workspace
/// in its cwd, as the process of its current run.
///
/// The process runs with the variables of the Cmd's Run Kind. A spawn that
/// fails ends the run at once with the error line `spawn failed: <error>`.
fn spawn_run_text(stoat: &mut Stoat, id: CmdId) {
    let now = stoat.executor.now();
    let executor = stoat.executor.clone();
    let host = stoat.terminal_host.clone();
    let tx = stoat.pty_tx.clone();
    let workspace = stoat.active_workspace;

    let ws = stoat.active_workspace_mut();
    let diff = ws.env.diff.clone();
    let Some(cmd) = ws.cmds.get_mut(id) else {
        return;
    };

    let sink = CmdSink {
        tx,
        workspace,
        cmd: id,
        run: cmd.run_count,
    };
    let width = cmd.grid.width();
    // TERM=dumb turns cargo's color off, and the block of a Parsed Cmd shows
    // cargo's colors and lets cargo erase its own status lines. Cargo draws
    // its progress bar to a dumb terminal only when asked, and only with a
    // width. Each redraw fills the grid's width and ends in a carriage return,
    // so the bar keeps to one row. A test run's progress counts its tests, so
    // it asks for no bar.
    let color = ("CARGO_TERM_COLOR".to_owned(), "always".to_owned());
    let vars = match cmd.kind {
        RunKind::Parsed(CargoKind::Test) => vec![color],
        RunKind::Parsed(CargoKind::Build | CargoKind::Check | CargoKind::Clippy) => vec![
            color,
            ("CARGO_TERM_PROGRESS_WHEN".to_owned(), "always".to_owned()),
            ("CARGO_TERM_PROGRESS_WIDTH".to_owned(), width.to_string()),
        ],
        RunKind::Line | RunKind::Agent | RunKind::FullTerminal => Vec::new(),
    };
    let env = CmdEnv {
        diff: &diff,
        vars: &vars,
    };
    match pty::spawn_cmd(
        &*host,
        &executor,
        cmd.run_text(),
        &cmd.cwd,
        width,
        sink,
        &env,
    ) {
        Ok(process) => cmd.process = Some(process),
        Err(error) => {
            cmd.error = Some(format!("spawn failed: {error}"));
            cmd.finished = true;
            cmd.ended = Some(now);
        },
    }
}

#[cfg(test)]
mod tests {
    use crate::{location_picker::MAX_LOCATIONS, run::Cmd};
    use std::path::PathBuf;

    /// A block keeps at most as many locations as a location list opens, so a
    /// search that matches every line of a large tree keeps the stack light.
    #[test]
    fn a_block_keeps_at_most_the_location_list_bound() {
        let mut cmd = Cmd::new("rg x".to_owned(), PathBuf::from("/work"), 80);
        cmd.locations = Some(Vec::new());
        let output: String = (1..=MAX_LOCATIONS + 1)
            .map(|line| format!("a.rs:{line}:1:x\r\n"))
            .collect();
        cmd.feed(output.as_bytes());

        assert_eq!(cmd.locations.map(|list| list.len()), Some(MAX_LOCATIONS));
    }
}
