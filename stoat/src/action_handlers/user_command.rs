//! Running a config command, and landing what its workers send back.
//!
//! A run starts Cmd steps, opens the Run Block, and dispatches its action steps as a key
//! binding does, so it sits among the handlers. The types of a run, and the jobs that run a
//! shell line on a worker, live in [`crate::user_command::run`].

use crate::{
    action_handlers, agent_goto,
    app::{MessageKind, Stoat, UpdateEffect},
    buffer_lifecycle,
    command_palette::{ArgRow, PickLoad},
    event_loop::EventLoop,
    host::ShellOutput,
    jobs,
    location_picker::{self, ParsedLocation},
    pane::{FocusTarget, View},
    picker::{self, PREVIEW_BYTE_LIMIT},
    user_command::{
        context, pick,
        run::{
            cli_line, first_line, planned_step, spawn_shell_job, CliSpecState, CommandEvent,
            CommandRun, LoadedCli, PlannedStep,
        },
        ArgKind, CommandSet, Output, RunSpec, TextDefault, UserCommand,
    },
};
use std::{
    collections::VecDeque,
    io, mem,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

/// The id of the next [`CommandRun`], unique in the process, so a shell result
/// finds the run that started it.
static NEXT_RUN: AtomicU64 = AtomicU64::new(0);

/// How a command run goes.
#[derive(Debug, PartialEq)]
enum Plan {
    /// The steps that run in order, each shell step on a worker.
    Steps(VecDeque<PlannedStep>),
    /// The steps of a Cmd that the palette's Run Block shows.
    Modal(Vec<PlannedStep>),
    /// The steps of a Cmd that joins a Run pane's stack.
    Pane(Vec<PlannedStep>),
}

/// Run `command` with `values`, one value for each of its arguments, for the
/// typed `line`.
///
/// A run with a shell step under the `block` or the `run_pane` output runs as
/// one Cmd whose line is `line`, and the Cmd runs the steps in order, as
/// [`action_handlers::run::run_steps`] runs them. Under the `block` output,
/// the palette that started it turns into the Cmd's Run Block, and with no
/// palette the Cmd joins a Run pane's stack. Under the `run_pane` output, the
/// Cmd joins a Run pane's stack and the focus stays where it is. A
/// `Ctrl-Enter` submit sends the Cmd of either output to the Job Tray
/// instead, as [`jobs::claim_for_jobs`] claims it. A
/// `locations` run that starts at a Run pane prompt, as [`at_run_prompt`]
/// reads it, runs as a Cmd on that pane's stack too, whose block shows its
/// matches.
///
/// Any other run goes step by step here, as [`plan`] lays it out. A shell
/// step runs on a worker with no terminal, so its stdout and its stderr stay
/// apart. An action step runs once the step before it exits 0, and the first
/// failure ends the run. A `cli` command runs as a shell step does, with its
/// tail as its one value.
///
/// An empty value of an argument with a default runs with the default, as
/// [`context::default_text`] reads it, and so does the default of a nested
/// command's argument that its caller does not declare. A `file` or `dir`
/// value that starts with `~/` runs with the `HOME` directory in place of the
/// `~`.
pub fn start(
    stoat: &mut Stoat,
    command: &UserCommand,
    values: Vec<String>,
    line: &str,
) -> UpdateEffect {
    let values = fill_defaults(stoat, command, values);
    let values = expand_home(command, values, stoat.env_host.var("HOME").as_deref());
    let set = stoat.commands.clone();
    let planned = plan(command, &set, &values, &mut |default| {
        context::default_text(stoat, default)
    });
    match planned {
        Plan::Modal(steps) => {
            let width = action_handlers::run_block_width(stoat);
            let source = Some(command.source_tag());
            let (id, effect) =
                action_handlers::run::start_cmd_steps(stoat, line, steps, source, width);
            action_handlers::open_run_block(stoat, id);
            effect.merge(UpdateEffect::Redraw)
        },
        Plan::Pane(steps) => {
            let width = crate::run::run_pane_width(stoat);
            let source = Some(command.source_tag());
            let (id, effect) =
                action_handlers::run::start_cmd_steps(stoat, line, steps, source, width);
            if !jobs::claim_for_jobs(stoat, id) {
                crate::run::append_to_run_pane(stoat, id, false);
            }
            effect.merge(UpdateEffect::Redraw)
        },
        Plan::Steps(steps) if command.output == Output::Locations && at_run_prompt(stoat) => {
            let width = crate::run::run_pane_width(stoat);
            let source = Some(command.source_tag());
            let (id, effect) =
                action_handlers::run::start_cmd_steps(stoat, line, steps.into(), source, width);
            if let Some(cmd) = stoat.active_workspace_mut().cmds.get_mut(id) {
                cmd.locations = Some(Vec::new());
            }
            crate::run::append_to_run_pane(stoat, id, false);
            effect.merge(UpdateEffect::Redraw)
        },
        Plan::Steps(steps) => {
            let run = CommandRun {
                id: NEXT_RUN.fetch_add(1, Ordering::Relaxed),
                name: command.name.clone(),
                output: command.output,
                plan: steps.iter().cloned().collect(),
                steps,
                stdout: String::new(),
                last_stdout: String::new(),
                last_was_action: false,
                workspace: stoat.active_workspace,
                line: line.to_owned(),
                tag: command.source_tag(),
                started: stoat.executor.now(),
            };
            advance(stoat, run)
        },
    }
}

/// Whether a run starts at a Run pane prompt, where no palette holds it and
/// the focused split pane shows a Run pane.
fn at_run_prompt(stoat: &Stoat) -> bool {
    let ws = stoat.active_workspace();
    stoat.palette_held.is_none()
        && ws.focus == FocusTarget::SplitPane
        && matches!(ws.panes.pane(ws.panes.focus()).view, View::Run(_))
}

/// Give the split focus to the pane that [`agent_goto::target_pane`] picks
/// when the focused pane shows a Run pane, so what opens in the focused pane
/// opens beside the stack and the stack stays.
fn focus_beside_a_run_pane(stoat: &mut Stoat) {
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    if !matches!(ws.panes.pane(ws.panes.focus()).view, View::Run(_)) {
        return;
    }
    let pane = agent_goto::target_pane(ws, executor);
    ws.focus = FocusTarget::SplitPane;
    ws.panes.set_focus(pane);
}

/// Take the results of the shell steps that finished, and carry each run on.
///
/// Answers whether a result landed. A step that exits 0 hands its stdout to
/// the rest of the run. Any other result ends the run with a message that
/// names the failure, except the step that ends a `locations` run, whose
/// stdout lists the locations whatever its exit code. The result of a pick
/// list's command goes to the palette's list, as [`land_pick`] reads it, and
/// a tool's help goes to [`Stoat::cli_specs`], as [`land_cli`] stores it.
pub fn pump(stoat: &mut Stoat) -> bool {
    let events = mem::take(&mut *stoat.command_events.lock().expect("command events mutex"));
    let landed = !events.is_empty();
    for event in events {
        let (run, result) = match event {
            CommandEvent::StepDone { run, result } => (run, result),
            CommandEvent::Locations { entries } => {
                match entries.is_empty() {
                    true => stoat.notify(MessageKind::Info, "no locations"),
                    false => {
                        stoat.location_picker =
                            Some(action_handlers::lsp::open_location_picker(stoat, entries));
                    },
                }
                continue;
            },
            CommandEvent::PickList { generation, result } => {
                land_pick(stoat, generation, result);
                continue;
            },
            CommandEvent::PickPreview {
                generation,
                line,
                result,
            } => {
                land_preview(stoat, generation, line, result);
                continue;
            },
            CommandEvent::CliSpec { name, loaded } => {
                land_cli(stoat, name, loaded);
                continue;
            },
        };
        let Some(index) = stoat.command_runs.iter().position(|held| held.id == run) else {
            continue;
        };
        let mut run = stoat.command_runs.remove(index);
        match result {
            Ok(output) if run.output == Output::Locations && run.steps.is_empty() => {
                run.stdout
                    .push_str(&String::from_utf8_lossy(&output.stdout));
                end_locations(stoat, run, output);
            },
            Ok(output) if output.exit_code == 0 => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                run.stdout.push_str(&stdout);
                run.last_stdout = stdout.into_owned();
                advance(stoat, run);
            },
            failed => stoat.set_status(failure(&run.name, &failed)),
        }
    }
    landed
}

/// `values` with each empty value of an argument with a default replaced by
/// that default.
fn fill_defaults(stoat: &mut Stoat, command: &UserCommand, mut values: Vec<String>) -> Vec<String> {
    for (value, arg) in values.iter_mut().zip(&command.args) {
        if let Some(default) = arg.default().filter(|_| value.is_empty()) {
            *value = context::default_text(stoat, default);
        }
    }
    values
}

/// `values` with the leading `~/` of each `file` or `dir` value written as
/// the directory `home`. With no `home`, each value stays as typed.
///
/// A shell step writes each value as a quoted word, and the shell expands no
/// `~` in a quoted word. The tail of a `cli` command stands past the
/// arguments and stays as typed, because the shell reads it unquoted and
/// expands its `~` itself.
fn expand_home(command: &UserCommand, mut values: Vec<String>, home: Option<&str>) -> Vec<String> {
    let Some(home) = home else {
        return values;
    };
    for (value, arg) in values.iter_mut().zip(&command.args) {
        let path = matches!(arg.kind, ArgKind::File | ArgKind::Dir);
        if let Some(rest) = value.strip_prefix("~/").filter(|_| path) {
            *value = Path::new(home).join(rest).to_string_lossy().into_owned();
        }
    }
    values
}

/// The steps of `command` with each placeholder written, and how they run.
///
/// The steps are the command's run as [`UserCommand::flatten`] reads it from
/// `set`. Each step's placeholders read the values of its own command, as
/// [`chain_values`] gives them from `values`, which stand in the order of the
/// arguments of `command`. A nested default reads as `default` writes it. A
/// `cli` command runs the line that [`cli_line`] writes from its tool and its
/// tail.
///
/// Under the `block` and the `run_pane` outputs, a run that holds a shell step
/// is the steps of one Cmd, in order. A run of action steps alone goes step by
/// step under them, as a `notify` run does, because it starts no process for
/// a Cmd to show.
///
/// [`chain_values`]: crate::user_command::run::chain_values
fn plan(
    command: &UserCommand,
    set: &CommandSet,
    values: &[String],
    default: &mut dyn FnMut(&TextDefault) -> String,
) -> Plan {
    if let RunSpec::Cli { tool, .. } = &command.run {
        return shell_plan(cli_line(tool, values), command.output);
    }
    let steps: VecDeque<PlannedStep> = command
        .flatten(set)
        .iter()
        .filter_map(|flat| planned_step(flat, values, default))
        .collect();
    let has_shell = steps
        .iter()
        .any(|step| matches!(step, PlannedStep::Shell(_)));
    match (command.output, has_shell) {
        (Output::Block, true) => Plan::Modal(steps.into()),
        (Output::RunPane, true) => Plan::Pane(steps.into()),
        _ => Plan::Steps(steps),
    }
}

/// How the shell line `line` runs under `output`.
fn shell_plan(line: String, output: Output) -> Plan {
    match output {
        Output::Block => Plan::Modal(vec![PlannedStep::Shell(line)]),
        Output::RunPane => Plan::Pane(vec![PlannedStep::Shell(line)]),
        Output::Notify | Output::Buffer | Output::Locations => {
            Plan::Steps(VecDeque::from([PlannedStep::Shell(line)]))
        },
    }
}

/// Run the steps of `run` up to its next shell step, which parks the run
/// until the step's result lands, or to its end.
///
/// An action step runs only while the workspace that was active when the run
/// started still is. Otherwise the run stops with a message that says so.
///
/// A run that ends on a shell step shows a message under the `notify`
/// output. The message is the first line of that step's stdout, or `<name>
/// done` for a step with none. A run of the `buffer` output that ends on a
/// shell step opens the stdout of every shell step in a scratch buffer,
/// beside a focused Run pane, as [`focus_beside_a_run_pane`] moves the focus.
/// The `block` and `run_pane` outputs hand this walk a run of action steps
/// alone, which shows no message of its own.
fn advance(stoat: &mut Stoat, mut run: CommandRun) -> UpdateEffect {
    let mut effect = UpdateEffect::Redraw;
    while let Some(step) = run.steps.pop_front() {
        match step {
            PlannedStep::Act(_) if stoat.active_workspace != run.workspace => {
                stoat.set_status(format!("{}: stopped, the workspace changed", run.name));
                return effect;
            },
            PlannedStep::Act(action) => {
                effect =
                    effect.merge(stoat.run_bound_actions(&Arc::from(vec![action]), None, false));
                run.last_was_action = true;
            },
            PlannedStep::Shell(line) => {
                let id = run.id;
                run.last_was_action = false;
                spawn_shell_job(stoat, line, move |result| CommandEvent::StepDone {
                    run: id,
                    result,
                });
                stoat.command_runs.push(run);
                return effect;
            },
        }
    }

    match run.output {
        _ if run.last_was_action => {},
        Output::Notify => {
            let text = first_line(&run.last_stdout)
                .map_or_else(|| format!("{} done", run.name), str::to_owned);
            stoat.notify(MessageKind::Success, text);
        },
        Output::Buffer => {
            focus_beside_a_run_pane(stoat);
            buffer_lifecycle::show_scratch_with_text(stoat, &run.stdout);
        },
        Output::Block | Output::RunPane | Output::Locations => {},
    }
    effect
}

/// Store `loaded`, the help of the `cli` command `name`, for the session.
///
/// The help lands only over the command's `Loading` mark, so a load that was
/// out when the config reloaded drops. The open palette takes a new
/// generation, because the pool pages of its list read the loaded signature.
fn land_cli(stoat: &mut Stoat, name: String, loaded: LoadedCli) {
    let Some(state) = stoat
        .cli_specs
        .get_mut(&name)
        .filter(|state| matches!(state, CliSpecState::Loading))
    else {
        return;
    };
    *state = CliSpecState::Ready(Arc::new(loaded));
    if let Some(palette) = stoat.command_palette.as_mut() {
        palette.generation = picker::next_generation();
    }
}

/// Give the open palette's pick list of `generation` the rows of `result`, or
/// its failure.
///
/// A run that exits 0 gives a row for each row of its stdout, as
/// [`pick::parse_rows`] reads them. The spec's templates write the label and
/// the insert of each row. Any other result fails the list. A result for a
/// list that the palette does not hold drops, because a newer run took its
/// place.
fn land_pick(stoat: &mut Stoat, generation: u64, result: io::Result<ShellOutput>) {
    let Some(pick) = stoat
        .command_palette
        .as_mut()
        .and_then(|palette| palette.pick.as_mut())
        .filter(|pick| pick.generation == generation)
    else {
        return;
    };
    match result {
        Ok(output) if output.exit_code == 0 => {
            let spec = &pick.spec;
            let parsed = pick::parse_rows(&output.stdout);
            let rows = parsed
                .iter()
                .map(|row| {
                    let field = |name: &str| row.field(name).map(str::to_owned);
                    ArgRow {
                        label: spec.show.render(field),
                        insert: spec.value.render(field),
                        value_name: None,
                        description: String::new(),
                    }
                })
                .collect();
            pick.preview_lines = match &spec.preview {
                Some(template) => parsed
                    .iter()
                    .map(|row| template.render_shell(|name| row.field(name).map(str::to_owned)))
                    .collect(),
                None => Vec::new(),
            };
            pick.list.set_rows(rows);
            pick.load = PickLoad::Ready;
        },
        failed => pick.load = PickLoad::Failed(pick_failure(&failed)),
    }
}

/// Give the open palette's pick list of `generation` the preview text of
/// `line`.
///
/// A run that exits 0 gives its stdout, cut at [`PREVIEW_BYTE_LIMIT`] bytes.
/// Any other result gives its failure, as [`pick_failure`] words it. A result
/// for a list that the palette does not hold drops.
fn land_preview(stoat: &mut Stoat, generation: u64, line: String, result: io::Result<ShellOutput>) {
    let Some(pick) = stoat
        .command_palette
        .as_mut()
        .and_then(|palette| palette.pick.as_mut())
        .filter(|pick| pick.generation == generation)
    else {
        return;
    };
    let text: Arc<str> = match &result {
        Ok(output) if output.exit_code == 0 => {
            let shown = &output.stdout[..output.stdout.len().min(PREVIEW_BYTE_LIMIT)];
            Arc::from(String::from_utf8_lossy(shown).as_ref())
        },
        failed => Arc::from(pick_failure(failed)),
    };
    pick.previews.insert(line, Some(text));
}

/// The text that a failed pick list shows.
///
/// The text is the first line of the stderr that holds text, or `exit <code>`
/// for a run with none. A run that did not start shows its error.
fn pick_failure(result: &io::Result<ShellOutput>) -> String {
    match result {
        Ok(output) => first_line(&String::from_utf8_lossy(&output.stderr))
            .map_or_else(|| format!("exit {}", output.exit_code), str::to_owned),
        Err(error) => error.to_string(),
    }
}

/// End the `locations` run `run`, whose last shell step gave `output`,
/// whatever its exit code.
///
/// The lines of the stdout of every shell step that name a location open as
/// a location list, as [`spawn_resolve_locations`] resolves them. A run with
/// no location becomes a finished Cmd on a Run pane's stack, its output the
/// stdout of every shell step and then the last step's stderr, so its output
/// shows and it can run again on its own PTY. The focus stays where it is.
///
/// A run whose workspace left the screen opens no Run pane there. With no
/// location, its last step's failure with a stderr line shows as a message,
/// and any other run says that it found none.
fn end_locations(stoat: &mut Stoat, run: CommandRun, output: ShellOutput) {
    let parsed: Vec<ParsedLocation> = run
        .stdout
        .lines()
        .filter_map(location_picker::parse_location_line)
        .collect();
    if !parsed.is_empty() {
        let root = stoat.active_workspace().git_root.clone();
        spawn_resolve_locations(stoat, parsed, root);
        return;
    }

    if stoat.active_workspace == run.workspace {
        let mut text = run.stdout.into_bytes();
        text.extend_from_slice(&output.stderr);
        let id = action_handlers::run::finished_cmd(
            stoat,
            &run.line,
            run.plan,
            Some(run.tag),
            &text,
            Some(output.exit_code),
            run.started,
        );
        crate::run::append_to_run_pane(stoat, id, false);
        return;
    }
    let failed =
        output.exit_code != 0 && first_line(&String::from_utf8_lossy(&output.stderr)).is_some();
    match failed {
        true => stoat.set_status(failure(&run.name, &Ok(output))),
        false => stoat.notify(MessageKind::Info, "no locations"),
    }
}

/// Resolve the locations `parsed` against `root` on a worker, and open the
/// location picker over them once they land, as [`pump`] lands them.
///
/// A file that does not read drops its locations, and with none left the
/// message says that the run found no locations.
pub(crate) fn spawn_resolve_locations(stoat: &Stoat, parsed: Vec<ParsedLocation>, root: PathBuf) {
    let open = action_handlers::lsp::open_ropes(stoat);
    let fs = stoat.fs_host.clone();
    let executor = stoat.executor.clone();
    let events = stoat.command_events.clone();
    stoat
        .spawn_woken(async move {
            let entries = executor
                .spawn_blocking(move || {
                    location_picker::resolve_locations(parsed, &root, &open, &*fs)
                })
                .await;
            events
                .lock()
                .expect("command events mutex")
                .push(CommandEvent::Locations { entries });
        })
        .detach();
}

/// The message for the run of the command `name` that `result` ended.
///
/// A step that ran names the first line of its stderr and its exit code. A
/// step that did not start names the error.
fn failure(name: &str, result: &io::Result<ShellOutput>) -> String {
    match result {
        Ok(output) => match first_line(&String::from_utf8_lossy(&output.stderr)) {
            Some(line) => format!("{name}: {line} (exit {})", output.exit_code),
            None => format!("{name}: exit {}", output.exit_code),
        },
        Err(error) => format!("{name}: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{pick_failure, plan, Plan};
    use crate::{
        test_fixture::user_command_run::output,
        user_command::{
            run::PlannedStep, ArgKind, CommandArg, CommandSet, Output, RunSpec, Step, UserCommand,
        },
    };
    use stoat_config::Template;

    #[test]
    fn the_default_output_plans_the_run_block() {
        let command = UserCommand {
            name: "pr".to_owned(),
            doc: String::new(),
            line: 1,
            args: vec![CommandArg {
                name: "pr".to_owned(),
                kind: ArgKind::Text { default: None },
            }],
            run: RunSpec::Steps {
                steps: vec![Step::Shell(Template::parse("gh pr checkout {pr}"))],
                script: false,
            },
            output: Output::Block,
        };
        assert_eq!(
            plan(
                &command,
                &CommandSet::default(),
                &["412".to_owned()],
                &mut |_| String::new()
            ),
            Plan::Modal(vec![PlannedStep::Shell("gh pr checkout 412".to_owned())]),
        );
    }

    /// A failed pick list names the first stderr line that holds text, or the
    /// exit code of a run with none. A run that did not start names its error.
    #[test]
    fn a_pick_failure_names_its_stderr_or_its_exit_code() {
        assert_eq!(
            [
                pick_failure(&Ok(output(b"", b"\n  gh: offline \nmore\n", 1))),
                pick_failure(&Ok(output(b"rows\n", b" \n", 3))),
                pick_failure(&Err(std::io::Error::other("no shell"))),
            ],
            ["gh: offline", "exit 3", "no shell"],
        );
    }
}
