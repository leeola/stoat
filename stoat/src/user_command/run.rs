use super::{CommandSet, FlatStep, Output, RunSpec, Step, TextDefault, UserCommand};
use crate::{
    app::Stoat,
    cli_spec::{self, CliSpec},
    host::{ShellHost, ShellOutput},
    keymap::ResolvedAction,
    location_picker::LocationEntry,
    workspace::WorkspaceId,
};
use std::{collections::VecDeque, io, path::Path, sync::Arc, time::Instant};
use stoat_config::{Template, Value};

/// The exit code that `sh` gives a command that it does not find on `PATH`.
const NOT_FOUND_EXIT: i32 = 127;

/// A step of a command run, with each placeholder written.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PlannedStep {
    /// A shell line, which runs in the workspace root.
    Shell(String),
    /// An action, which dispatches as a key binding of it does.
    Act(ResolvedAction),
}

/// A command run with steps left, or with a shell step out on a worker.
pub(crate) struct CommandRun {
    pub(crate) id: u64,
    pub(crate) name: String,
    pub(crate) output: Output,
    pub(crate) steps: VecDeque<PlannedStep>,
    /// The stdout of every shell step that ran, in order, which a `buffer`
    /// and a `locations` run read.
    pub(crate) stdout: String,
    /// The stdout of the last shell step, which the success message reads.
    pub(crate) last_stdout: String,
    /// Whether the last step was an action. A run that ends on an action
    /// shows no message of its own.
    pub(crate) last_was_action: bool,
    /// The workspace that was active when the run started. An action acts on
    /// the active workspace, so an action step runs only while this one is.
    pub(crate) workspace: WorkspaceId,
    /// The typed line that started the run, the line of a Cmd that the run
    /// ends in.
    pub(crate) line: String,
    /// The Source Tag of the run's command.
    pub(crate) tag: (&'static str, &'static str),
    /// Every step of the run in order, which a Cmd that the run ends in runs
    /// again on its own PTY.
    pub(crate) plan: Vec<PlannedStep>,
    /// When the run started, the start of a Cmd that the run ends in.
    pub(crate) started: Instant,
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

/// The step of `flat` with each placeholder written from the values of the
/// command whose `run` holds it, or `None` for a command step, which adds no
/// step of its own.
///
/// A shell line writes each value as one shell word. A string argument of an
/// action writes each value as it is.
pub(crate) fn planned_step(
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

/// The shell line that runs the wrapped `tool` with the tail, the first of
/// `values`, trimmed.
///
/// The tail joins the line as typed, with no quoting, so its flags, quotes,
/// and globs keep their shell meaning. An empty tail runs the tool alone.
pub(crate) fn cli_line(tool: &str, values: &[String]) -> String {
    match values.first().map_or("", |tail| tail.trim()) {
        "" => tool.to_owned(),
        tail => format!("{tool} {tail}"),
    }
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
///
/// [`pump`]: crate::action_handlers::user_command::pump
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
///
/// [`plan`]: crate::action_handlers::user_command::plan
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

/// The first line of `text` that holds more than whitespace, trimmed.
pub(crate) fn first_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

#[cfg(test)]
mod tests {
    use super::{load_cli, LoadedCli};
    use crate::{
        cli_spec::{self, CliSpec, RG_HELP},
        test_fixture::user_command_run::{output, ran},
    };
    use std::path::Path;
    use stoat_host::FakeShell;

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
