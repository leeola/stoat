use super::{
    context, pick, ArgKind, CommandSet, FlatStep, Output, RunSpec, Step, TextDefault, UserCommand,
};
use crate::{
    action_handlers, agent_goto,
    app::{MessageKind, Stoat, UpdateEffect},
    buffer_lifecycle,
    cli_spec::{self, CliSpec},
    command_palette::{ArgRow, PickLoad},
    host::{ShellHost, ShellOutput},
    jobs,
    keymap::ResolvedAction,
    location_picker::{self, LocationEntry, ParsedLocation},
    pane::{FocusTarget, View},
    picker::{self, PREVIEW_BYTE_LIMIT},
    workspace::WorkspaceId,
};
use std::{
    collections::VecDeque,
    io, mem,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Instant,
};
use stoat_config::{Template, Value};

/// The exit code that `sh` gives a command that it does not find on `PATH`.
const NOT_FOUND_EXIT: i32 = 127;

/// The id of the next [`CommandRun`], unique in the process, so a shell result
/// finds the run that started it.
static NEXT_RUN: AtomicU64 = AtomicU64::new(0);

/// A step of a command run, with each placeholder written.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PlannedStep {
    /// A shell line, which runs in the workspace root.
    Shell(String),
    /// An action, which dispatches as a key binding of it does.
    Act(ResolvedAction),
}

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

/// A command run with steps left, or with a shell step out on a worker.
pub(crate) struct CommandRun {
    id: u64,
    name: String,
    output: Output,
    steps: VecDeque<PlannedStep>,
    /// The stdout of every shell step that ran, in order, which a `buffer`
    /// and a `locations` run read.
    stdout: String,
    /// The stdout of the last shell step, which the success message reads.
    last_stdout: String,
    /// Whether the last step was an action. A run that ends on an action
    /// shows no message of its own.
    last_was_action: bool,
    /// The workspace that was active when the run started. An action acts on
    /// the active workspace, so an action step runs only while this one is.
    workspace: WorkspaceId,
    /// The typed line that started the run, the line of a Cmd that the run
    /// ends in.
    line: String,
    /// The Source Tag of the run's command.
    tag: (&'static str, &'static str),
    /// Every step of the run in order, which a Cmd that the run ends in runs
    /// again on its own PTY.
    plan: Vec<PlannedStep>,
    /// When the run started, the start of a Cmd that the run ends in.
    started: Instant,
}

/// What a shell step of a command run sends back to the UI thread.
pub enum CommandEvent {
    StepDone {
        run: u64,
        result: io::Result<ShellOutput>,
    },
    /// The entries that the stdout of a `locations` run resolved to.
    Locations { entries: Vec<LocationEntry> },
    /// The result of the list command of a `pick` argument, with the
    /// generation of the palette's list that started it.
    PickList {
        generation: u64,
        result: io::Result<ShellOutput>,
    },
    /// The result of the preview `line` of a pick row, with the generation of
    /// the palette's list that started it.
    PickPreview {
        generation: u64,
        line: String,
        result: io::Result<ShellOutput>,
    },
    /// The help of the wrapped tool of the `cli` command `name`.
    CliSpec { name: String, loaded: LoadedCli },
}

/// The help of a wrapped tool, as one load reads it.
#[derive(Debug, PartialEq)]
pub struct LoadedCli {
    pub spec: CliSpec,
    /// Where the help came from, as the doc island names it, the line of
    /// [`help_source`].
    pub source: String,
    /// The first line of the tool's `--version` output, or `None` for a
    /// version run that failed or printed nothing.
    pub version: Option<String>,
    /// Whether the shell found no tool. The spec of a missing tool is empty,
    /// and its command still runs lines as typed.
    pub missing: bool,
}

/// Where the load of the help of a `cli` command's tool stands.
///
/// The palette starts a load the first time it parses the command with its
/// argument entry open. The state lasts for the session, and a config reload
/// drops it.
pub enum CliSpecState {
    /// The load runs on a worker.
    Loading,
    Ready(Arc<LoadedCli>),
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
            let width = action_handlers::run::run_pane_width(stoat);
            let source = Some(command.source_tag());
            let (id, effect) =
                action_handlers::run::start_cmd_steps(stoat, line, steps, source, width);
            if !jobs::claim_for_jobs(stoat, id) {
                action_handlers::run::append_to_run_pane(stoat, id, false);
            }
            effect.merge(UpdateEffect::Redraw)
        },
        Plan::Steps(steps) if command.output == Output::Locations && at_run_prompt(stoat) => {
            let width = action_handlers::run::run_pane_width(stoat);
            let source = Some(command.source_tag());
            let (id, effect) =
                action_handlers::run::start_cmd_steps(stoat, line, steps.into(), source, width);
            if let Some(cmd) = stoat.active_workspace_mut().cmds.get_mut(id) {
                cmd.locations = Some(Vec::new());
            }
            action_handlers::run::append_to_run_pane(stoat, id, false);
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

/// The step of `flat` with each placeholder written from the values of the
/// command whose `run` holds it, or `None` for a command step, which adds no
/// step of its own.
///
/// A shell line writes each value as one shell word. A string argument of an
/// action writes each value as it is.
fn planned_step(
    flat: &FlatStep<'_>,
    values: &[String],
    default: &mut dyn FnMut(&TextDefault) -> String,
) -> Option<PlannedStep> {
    let values = chain_values(&flat.chain, values, default);
    let value = |name: &str| {
        flat.chain
            .last()
            .and_then(|command| arg_value(command, &values, name))
    };
    match flat.step {
        Step::Shell(template) => Some(PlannedStep::Shell(template.render_shell(value))),
        Step::Action(action) => {
            let mut action = action.clone();
            for arg in &mut action.args {
                if let Value::String(text) = &mut arg.value {
                    *text = Template::parse(text).render(value);
                }
            }
            Some(PlannedStep::Act(action))
        },
        Step::Command(_) => None,
    }
}

/// The values of the arguments of the last command of `chain`.
///
/// `values` stand in the order of the arguments of the first command, the
/// command that runs. Each command after it runs as a command step of the one
/// before it, so each of its arguments takes the value of its caller's
/// argument of the same name. An argument that its caller does not declare
/// takes its default, as `default` writes it.
fn chain_values(
    chain: &[&UserCommand],
    values: &[String],
    default: &mut dyn FnMut(&TextDefault) -> String,
) -> Vec<String> {
    let mut values = values.to_vec();
    for pair in chain.windows(2) {
        let [caller, nested] = pair else {
            continue;
        };
        values = nested
            .args
            .iter()
            .map(|arg| match arg_value(caller, &values, &arg.name) {
                Some(value) => value,
                None => match arg.default() {
                    Some(text) => default(text),
                    None => String::new(),
                },
            })
            .collect();
    }
    values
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

/// The shell line that runs the wrapped `tool` with the tail, the first of
/// `values`, trimmed.
///
/// The tail joins the line as typed, with no quoting, so its flags, quotes,
/// and globs keep their shell meaning. An empty tail runs the tool alone.
fn cli_line(tool: &str, values: &[String]) -> String {
    match values.first().map_or("", |tail| tail.trim()) {
        "" => tool.to_owned(),
        tail => format!("{tool} {tail}"),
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

/// Run `line` through the shell host on a worker, as [`spawn_job`] runs a
/// job.
///
/// The event that `done` makes of the result goes onto
/// [`Stoat::command_events`].
pub(crate) fn spawn_shell_job(
    stoat: &Stoat,
    line: String,
    done: impl FnOnce(io::Result<ShellOutput>) -> CommandEvent + Send + 'static,
) {
    spawn_job(stoat, move |shell, root, env| {
        done(shell.run(&line, b"", Some(root), env))
    });
}

/// Load the help of `tool`, the wrapped tool of the `cli` command `name`, on
/// a worker, from the command `completions` when the command declares one,
/// as [`load_cli`] reads it.
///
/// The help lands as a [`CommandEvent::CliSpec`], which [`pump`] stores.
pub(crate) fn spawn_cli_load(
    stoat: &Stoat,
    name: String,
    tool: String,
    completions: Option<String>,
) {
    spawn_job(stoat, move |shell, root, env| CommandEvent::CliSpec {
        name,
        loaded: load_cli(shell, &tool, completions.as_deref(), root, env),
    });
}

/// Run `job` on a worker with the shell host, the workspace root, and the
/// environment of a command's shell line, and push the event that it answers
/// onto [`Stoat::command_events`].
///
/// The environment is the project environment with `TERM=dumb`. A job runs
/// its lines with no terminal, because an output that reads stdout reads it
/// apart from stderr, and a terminal merges the two.
fn spawn_job(
    stoat: &Stoat,
    job: impl FnOnce(&dyn ShellHost, &Path, &[(String, Option<String>)]) -> CommandEvent
        + Send
        + 'static,
) {
    let ws = stoat.active_workspace();
    let root = ws.git_root.clone();
    let env: Vec<(String, Option<String>)> = ws
        .env
        .diff
        .iter()
        .cloned()
        .chain([("TERM".to_owned(), Some("dumb".to_owned()))])
        .collect();
    let shell_host = stoat.shell_host.clone();
    let executor = stoat.executor.clone();
    let events = stoat.command_events.clone();

    stoat
        .spawn_woken(async move {
            let event = executor
                .spawn_blocking(move || job(&*shell_host, &root, &env))
                .await;
            events.lock().expect("command events mutex").push(event);
        })
        .detach();
}

/// Read the help of the wrapped `tool` through `shell`, in `root` with `env`.
///
/// The load runs the line that [`help_source`] names and then
/// `<tool> --version`, and blocks until both end. That line is `<tool>
/// --help`, or the command `completions` when the tool declares one, whose
/// fish completion script reads as the help of the tool's first word.
///
/// A help run that does not start, or that exits 127 as `sh` does for a
/// command it does not find, marks the tool as missing and runs no version. A
/// help on stderr with nothing on stdout reads as the help, as an older tool
/// prints it. The version is the first line of the version run's stdout that
/// holds text, when that run exits 0.
pub fn load_cli(
    shell: &dyn ShellHost,
    tool: &str,
    completions: Option<&str>,
    root: &Path,
    env: &[(String, Option<String>)],
) -> LoadedCli {
    let source = help_source(tool, completions);
    let help = match shell.run(&source, b"", Some(root), env) {
        Ok(output) if output.exit_code != NOT_FOUND_EXIT => output,
        _ => {
            return LoadedCli {
                spec: CliSpec::default(),
                source,
                version: None,
                missing: true,
            };
        },
    };

    let stdout = String::from_utf8_lossy(&help.stdout);
    let text = match stdout.trim().is_empty() {
        true => String::from_utf8_lossy(&help.stderr),
        false => stdout,
    };
    let version = shell
        .run(&format!("{tool} --version"), b"", Some(root), env)
        .ok()
        .filter(|output| output.exit_code == 0)
        .and_then(|output| first_line(&String::from_utf8_lossy(&output.stdout)).map(str::to_owned));
    let spec = match completions {
        Some(_) => {
            let command = tool.split_whitespace().next().unwrap_or(tool);
            cli_spec::parse_fish_completions(&text, command)
        },
        None => cli_spec::parse_help(&text),
    };
    LoadedCli {
        spec,
        source,
        version,
        missing: false,
    }
}

/// The line whose output the load of the wrapped `tool`'s help reads, which
/// the doc island names as where the help comes from.
///
/// It is the command `completions` when the tool declares one, and
/// `<tool> --help` otherwise.
pub(crate) fn help_source(tool: &str, completions: Option<&str>) -> String {
    completions.map_or_else(|| format!("{tool} --help"), str::to_owned)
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

/// The first shell line that `command` runs with `values`, one for each
/// argument or the tail of a `cli` command, or `None` for a run with no shell
/// step.
///
/// The palette's key line names it. It reads the first shell step of the run
/// as [`UserCommand::flatten`] reads it from `set`, and writes each value as
/// [`plan`] does. A nested command's argument that its caller does not
/// declare writes a literal default's text, and a context default reads as
/// empty, because only the run reads the editor. A `file` or `dir` value
/// keeps its leading `~/`. Only the run expands it to the home directory, so
/// the line on show reads that path as typed.
pub(crate) fn run_line_preview(
    command: &UserCommand,
    set: &CommandSet,
    values: &[String],
) -> Option<String> {
    if let RunSpec::Cli { tool, .. } = &command.run {
        return Some(cli_line(tool, values));
    }
    command
        .flatten(set)
        .iter()
        .filter(|flat| matches!(flat.step, Step::Shell(_)))
        .find_map(
            |flat| match planned_step(flat, values, &mut literal_default)? {
                PlannedStep::Shell(line) => Some(line),
                PlannedStep::Act(_) => None,
            },
        )
}

/// The text of a literal default, or the empty string for a context value,
/// which only a run reads.
fn literal_default(default: &TextDefault) -> String {
    match default {
        TextDefault::Literal(text) => text.clone(),
        TextDefault::Context(_) => String::new(),
    }
}

/// The value in `values` of the argument of `command` named `name`, or `None`
/// for a name that no argument has.
fn arg_value(command: &UserCommand, values: &[String], name: &str) -> Option<String> {
    command
        .args
        .iter()
        .position(|arg| arg.name == name)
        .and_then(|index| values.get(index).cloned())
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

/// The first line of `text` that holds more than whitespace, trimmed.
fn first_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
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
        action_handlers::run::append_to_run_pane(stoat, id, false);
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
    use super::{load_cli, pick_failure, plan, LoadedCli, Plan, PlannedStep};
    use crate::{
        cli_spec::{self, CliSpec, RG_HELP},
        test_fixture::user_command_run::{output, ran},
        user_command::{ArgKind, CommandArg, CommandSet, Output, RunSpec, Step, UserCommand},
    };
    use std::path::Path;
    use stoat_config::Template;
    use stoat_host::FakeShell;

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

    /// The help of `tool`, which declares no completions, loaded through
    /// `shell` from `/repo`.
    fn loaded_help(shell: &FakeShell, tool: &str) -> LoadedCli {
        load_cli(shell, tool, None, Path::new("/repo"), &[])
    }

    /// The version is the first line of the version run's stdout.
    #[test]
    fn load_cli_reads_the_help_and_the_version() {
        let shell = FakeShell::new();
        shell.set_response("rg --help", output(RG_HELP.as_bytes(), b"", 0));
        shell.set_response(
            "rg --version",
            output(b"ripgrep 14.1.0\n\nfeatures:+pcre2\n", b"", 0),
        );
        assert_eq!(
            loaded_help(&shell, "rg"),
            LoadedCli {
                spec: cli_spec::parse_help(RG_HELP),
                source: "rg --help".to_owned(),
                version: Some("ripgrep 14.1.0".to_owned()),
                missing: false,
            },
        );
    }

    /// A help run that exits 127 marks the tool as missing, and no version
    /// run follows it.
    #[test]
    fn a_tool_that_is_not_installed_loads_as_missing() {
        let shell = FakeShell::new();
        shell.set_response("nope --help", output(b"", b"sh: nope: not found\n", 127));
        assert_eq!(
            (loaded_help(&shell, "nope"), ran(&shell)),
            (
                LoadedCli {
                    spec: CliSpec::default(),
                    source: "nope --help".to_owned(),
                    version: None,
                    missing: true,
                },
                vec!["nope --help".to_owned()],
            ),
        );
    }

    /// A help on stderr with an empty stdout reads as the help, whatever the
    /// exit code. A version run that prints nothing gives no version.
    #[test]
    fn help_on_stderr_is_read() {
        let shell = FakeShell::new();
        shell.set_response("old --help", output(b"\n", RG_HELP.as_bytes(), 2));
        assert_eq!(
            loaded_help(&shell, "old"),
            LoadedCli {
                spec: cli_spec::parse_help(RG_HELP),
                source: "old --help".to_owned(),
                version: None,
                missing: false,
            },
        );
    }
}
