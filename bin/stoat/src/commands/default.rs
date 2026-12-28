use clap::{ArgAction, CommandFactory, Parser, Subcommand, ValueHint, builder::FalseyValueParser};
use crossterm::event::Event;
use snafu::{ResultExt, Whatever, whatever};
use std::{
    future::Future,
    io, mem,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use stoat::{
    Axis, EventLoop, Settings, Stoat,
    host::{EnvHost, FsHost, LocalClipboard, LocalEnv, LocalFs, LocalFsWatcher},
    input_parse::{self, InputStep},
    lsp::hosts,
    table::scan::ScanLimits,
};
use stoat_cli::{CommonArgs, FixtureArgs, FixtureSub};
use stoat_scheduler::{Executor, TokioScheduler};
use tokio::{
    signal::unix::{self, SignalKind},
    sync::mpsc::UnboundedSender,
};

const VERSION_INFO: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("STOAT_BUILD_INFO"),
    ")",
);

#[derive(Parser)]
#[command(
    name = "stoat",
    about = "A modal text editor",
    version = VERSION_INFO,
    disable_version_flag = true,
)]
pub struct Args {
    #[command(subcommand)]
    command: Option<Command>,

    #[command(flatten)]
    pub common: CommonArgs,

    /// Set the initial workspace root and process working directory, so the
    /// git root and file positionals resolve against it. Defaults to the
    /// current directory when unset.
    #[arg(
        short = 'd',
        long = "working-dir",
        alias = "working-directory",
        value_name = "DIR",
        value_hint = ValueHint::DirPath
    )]
    working_dir: Option<PathBuf>,

    /// Start an editor of its own inside a Stoat terminal pane. Without it, a
    /// bare `stoat <files>` there opens the files in the instance that hosts
    /// the pane.
    #[arg(
        long = "nested",
        env = "STOAT_NESTED",
        action = ArgAction::SetTrue,
        value_parser = FalseyValueParser::new()
    )]
    nested: bool,

    /// Enable the LSP text-protocol transcript log. Overrides
    /// the stcfg `text_proto_log` setting when set.
    #[arg(long, env = "STOAT_TEXT_PROTO_LOG")]
    pub text_proto_log: Option<bool>,

    /// Route tracing output to stderr instead of the background log file. The
    /// raw-mode TUI is corrupted by stderr unless redirected, e.g. `2>log`.
    #[arg(long = "log-stderr")]
    pub log_stderr: bool,

    /// Run as a detachable session named NAME. It starts when none exists, and
    /// attaches to the one that does otherwise. The session survives its
    /// terminal going away, and the same command reattaches.
    #[arg(
        long = "attachable",
        value_name = "NAME",
        value_parser = crate::commands::attach::parse_name
    )]
    attachable: Option<String>,

    /// The server half of `--attachable`, which that flag starts for itself.
    #[arg(long = "attach-serve", hide = true, value_name = "NAME")]
    attach_serve: Option<String>,

    #[arg(
        short = 'v',
        long = "version",
        action = ArgAction::Version,
        help = "Print version info",
    )]
    _version: Option<bool>,
}

impl Args {
    /// Whether this invocation runs an editor session, which keeps a log file
    /// of its own.
    ///
    /// Every other invocation is a client that runs briefly on behalf of
    /// something else, and all clients share one log file. A hook or an
    /// external diff runs once per event, and a file per run fills the log
    /// directory. The `--attachable` client only pipes a terminal to its
    /// session, and `dump open` starts a child that logs itself.
    pub fn session_log(&self) -> bool {
        self.attachable.is_none()
            && matches!(
                self.command,
                None | Some(Command::Review | Command::Conflict | Command::Fixture(_))
            )
    }

    /// The files this invocation names, when it is the bare `stoat <files>`
    /// form that a stoat terminal pane's parent instance takes in place of a
    /// nested editor.
    ///
    /// The process entry tries the forward before its log opens and before
    /// anything takes over the terminal. A forwarded open then leaves the shell
    /// as it found it and no log file behind. `None` for every form that asks
    /// for a session of its own, `--nested` among them.
    pub fn forwardable_files(&self) -> Option<&[PathBuf]> {
        let forwards = !self.nested
            && self.attachable.is_none()
            && self.command.is_none()
            && forwardable(&TuiStart::Files, &self.common, self.working_dir.as_deref());
        forwards.then_some(self.common.files.as_slice())
    }
}

#[derive(Subcommand)]
enum Command {
    /// Open the first changed file with a diff against HEAD
    Review,
    /// Resolve merge conflicts in a three-way view
    Conflict,
    /// Manage workspace dumps (captured tarballs of the repo + stoat state).
    Dump {
        #[command(subcommand)]
        sub: crate::commands::dump::DumpCommand,
    },
    /// Render a structural diff to stdout. By default, scans the
    /// current repo for changes against HEAD and renders a diff
    /// for each changed path. With `--git`, acts as the
    /// `GIT_EXTERNAL_DIFF` adapter using the seven path arguments
    /// git supplies; positional args are not accepted in the
    /// default mode.
    Diff(crate::commands::diff::DiffArgs),
    /// Machine-facing commands for a live session. Every reply is one JSON
    /// line. The root commands are for people.
    Api(crate::commands::api::ApiArgs),
    /// Author and check the guided walkthroughs stored in this workspace under
    /// `.stoat/walkthroughs`.
    Walkthrough {
        #[command(subcommand)]
        sub: crate::commands::walkthrough::WalkthroughCommand,
    },
    /// Helpers for an agent that drives this editor. `plugin` writes the Claude
    /// Code plugin that holds the `stoat:api` skill and prints its directory.
    Agent {
        #[command(subcommand)]
        sub: crate::commands::agent::AgentCommand,
    },
    /// Materialize a deterministic fixture and open the editor inside it. `ls`
    /// lists the catalog.
    Fixture(FixtureArgs),

    /// Print a shell completion script to stdout, e.g. `stoat completions fish >
    /// ~/.config/fish/completions/stoat.fish` (zsh and bash install the same
    /// way).
    Completions {
        /// The shell to generate completions for.
        shell: clap_complete::Shell,
    },
}

/// Run the invocation `args` names.
///
/// `session_log` is the file this process logs to, `None` under
/// `--log-stderr`. Only an editor session reads it.
pub fn run(args: Args, session_log: Option<PathBuf>) -> Result<(), Whatever> {
    let Args {
        command,
        common,
        working_dir,
        text_proto_log,
        attachable,
        attach_serve,
        ..
    } = args;

    // Before anything else, because the client half never starts an editor at
    // all. It pipes this terminal to the session that does.
    if let Some(name) = attachable {
        return crate::commands::attach::attach_or_start(&name);
    }

    match command {
        Some(Command::Dump { sub }) => crate::commands::dump::run(sub),
        Some(Command::Diff(args)) => crate::commands::diff::run(args),
        Some(Command::Api(args)) => crate::commands::api::run(args),
        Some(Command::Walkthrough { sub }) => crate::commands::walkthrough::run(sub),
        Some(Command::Agent { sub }) => crate::commands::agent::run(sub),
        Some(Command::Fixture(fixture)) => {
            run_fixture(fixture, text_proto_log, common, session_log)
        },
        Some(Command::Completions { shell }) => {
            clap_complete::generate(shell, &mut Args::command(), "stoat", &mut io::stdout());
            Ok(())
        },
        Some(Command::Review) => run_tui(
            text_proto_log,
            common,
            working_dir,
            TuiStart::Review,
            attach_serve,
            session_log,
        ),
        Some(Command::Conflict) => run_tui(
            text_proto_log,
            common,
            working_dir,
            TuiStart::Conflict,
            attach_serve,
            session_log,
        ),
        None => run_tui(
            text_proto_log,
            common,
            working_dir,
            TuiStart::Files,
            attach_serve,
            session_log,
        ),
    }
}

/// Run the `fixture` subcommand. `ls` prints the catalog. A bare fixture name
/// materializes and opens it through the same startup path as `--fixture`.
///
/// A name given both as the positional and via `--fixture` is rejected rather
/// than silently picking one.
fn run_fixture(
    args: FixtureArgs,
    text_proto_log: Option<bool>,
    mut common: CommonArgs,
    session_log: Option<PathBuf>,
) -> Result<(), Whatever> {
    match (args.sub, args.name) {
        (Some(FixtureSub::Ls), _) => {
            crate::commands::fixture::run_ls();
            Ok(())
        },
        (None, Some(name)) => {
            if common.fixture.is_some() {
                whatever!("`--fixture` conflicts with the fixture subcommand");
            }
            common.fixture = Some(name);
            run_tui(
                text_proto_log,
                common,
                None,
                TuiStart::Files,
                None,
                session_log,
            )
        },
        (None, None) => whatever!("specify a fixture name or `ls`"),
    }
}

enum TuiStart {
    Review,
    Conflict,
    Files,
}

/// Whether this invocation is the plain "show me these files" form that a
/// terminal pane's parent instance handles better than a nested editor.
///
/// Every other form asks for a session of its own. A subcommand starts
/// somewhere other than a file list, a restore flag names a workspace to
/// reopen, `--inputs` and `--timeout` drive a scripted run, `--fixture` builds
/// a throwaway repo, and `--working-dir` names a root other than the parent's.
fn forwardable(start: &TuiStart, common: &CommonArgs, working_dir: Option<&Path>) -> bool {
    matches!(start, TuiStart::Files)
        && !common.files.is_empty()
        && working_dir.is_none()
        && !common.continue_
        && !common.resume
        && common.inputs.is_none()
        && common.timeout.is_none()
        && common.fixture.is_none()
}

/// Whether this launch names nothing to start on, so the workspace finder asks
/// which project to enter instead of dropping onto the scratch.
///
/// A subcommand, a file list, a restore flag, a scripted `--inputs` run, a
/// `--fixture` repo, and `--working-dir` each answer that question already.
/// `--timeout` does not. It says when to stop rather than where to start, so a
/// timed bare launch still gets the finder.
fn bare_launch(start: &TuiStart, common: &CommonArgs, working_dir: Option<&Path>) -> bool {
    matches!(start, TuiStart::Files)
        && common.files.is_empty()
        && working_dir.is_none()
        && !common.continue_
        && !common.resume
        && common.inputs.is_none()
        && common.fixture.is_none()
}

/// Whether this launch reopens the windows of the last one and records its
/// own.
///
/// Only a session a person drives, in a terminal that opens windows, does. A
/// scripted `--inputs`, `--timeout` or `--fixture` run opens exactly the
/// windows its script opens and leaves the person's own untouched. An
/// `--attach-serve` session starts with the main window alone, whichever
/// client attaches. The restore flags have no say, since windows belong to
/// stoat and not to a session.
fn remembers_windows(
    common: &CommonArgs,
    attach_serve: Option<&str>,
    window_socket: Option<&Path>,
) -> bool {
    window_socket.is_some()
        && attach_serve.is_none()
        && common.inputs.is_none()
        && common.timeout.is_none()
        && common.fixture.is_none()
}

fn run_tui(
    text_proto_log: Option<bool>,
    common: CommonArgs,
    working_dir: Option<PathBuf>,
    start: TuiStart,
    attach_serve: Option<String>,
    session_log: Option<PathBuf>,
) -> Result<(), Whatever> {
    // Read before `common` is spent, since the answers depend on flags the
    // destructure moves out.
    let bare = bare_launch(&start, &common, working_dir.as_deref());
    let window_socket = window_socket_path();
    let remember_windows =
        remembers_windows(&common, attach_serve.as_deref(), window_socket.as_deref());

    let CommonArgs {
        files,
        continue_,
        resume,
        inputs,
        timeout,
        input_speed,
        fixture,
    } = common;

    // Parse `--inputs` before taking over the terminal, so a malformed
    // sequence fails the invocation with a plain error instead of after a
    // UI takeover that must then be unwound.
    let inputs = inputs
        .or_else(|| fixture.as_deref().and_then(fixture_inputs))
        .as_deref()
        .map(input_parse::parse_input_sequence)
        .transpose()
        .with_whatever_context(|e| format!("parse --inputs sequence: {e}"))?;

    // Before the panic hook, because this moves fd 0 and fd 1 onto a pty of
    // this process's own and the hook restores whatever they end up being.
    let mut attach_server = attach_serve
        .as_deref()
        .map(crate::commands::attach::serve)
        .transpose()?;
    let attached_rx = attach_server
        .as_mut()
        .and_then(crate::commands::attach::AttachServer::attached_rx);

    stoat::ui::install_panic_hook();

    // Unbounded because the UI thread forwards onto this inside the same loop
    // that flushes frames and polls stdin. A bound parks that thread once the
    // main thread stalls with the queue full, and nothing reads fd 0 while it is
    // parked, so backpressure lands in the kernel's tty buffer where an
    // overflow tears escape sequences into garbage input. Input events are
    // small and human-rate, and `drain_pending` applies a whole backlog before
    // one render, so a queue grown during a stall collapses on the next wake.
    let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
    // Latest-frame-wins: the main loop ships frames without ever parking on a
    // slow flush, so input acceptance is never stalled behind rendering.
    // Redundant frames coalesce; only the most recently sent frame is drawn.
    let (render_tx, render_rx) = tokio::sync::watch::channel(None);
    // Ordered, lossless side channel for stoatty APC byte batches. Separate
    // from the render watch because `fill` page content must not coalesce or
    // drop; written to stdout by the UI thread right after each grid frame.
    let (apc_tx, apc_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    // The Extended Windows' batches, which the UI thread writes into each
    // window's own span of the stream.
    let (window_apc_tx, window_apc_rx) =
        tokio::sync::mpsc::unbounded_channel::<stoat::ui::ApcBatch>();
    // The UI thread's reports of whether a stoatty answered the ident handshake,
    // which only it can run: the reply arrives on raw stdin, which that thread
    // owns.
    let (stoatty_tx, stoatty_rx) =
        tokio::sync::mpsc::unbounded_channel::<Option<stoat::ui::StoattyPeer>>();
    // The tty's cell size, for the same reason: only that thread can ask it.
    let (cell_pixels_tx, cell_pixels_rx) =
        tokio::sync::mpsc::unbounded_channel::<Option<(u16, u16)>>();

    // What fd 0 feeds while `:ssh` hands the window to a remote stoat, plus the
    // control lane back to the UI thread. Both ends exist from startup so the
    // app can refuse `:ssh` on the one condition that matters, a run with no
    // terminal at all, rather than on whether a channel happens to be wired.
    let (passthrough_slot, ack_rx) = stoat::ssh::PassthroughSlot::new();
    let (ui_tx, ui_rx) = tokio::sync::mpsc::unbounded_channel::<stoat::ssh::UiControl>();

    let mouse_capture_policy = stoat::default_mouse_capture_policy();
    let mouse_captured = stoat::resolve_mouse_captured(mouse_capture_policy, &LocalEnv);

    // Cloned only when a sequence will be driven. A lingering extra sender
    // would hold the event channel open past a natural shutdown.
    let driver_tx = inputs.is_some().then(|| event_tx.clone());

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .whatever_context("build tokio runtime")?;
    let scheduler = Arc::new(TokioScheduler::new(rt.handle().clone()));
    let executor = scheduler.executor();

    let ui_handle = stoat::ui::spawn(
        stoat::ui::UiChannels {
            event_tx,
            render_rx,
            apc_rx,
            window_apc_rx,
            stoatty_tx,
            cell_pixels_tx,
            slot: passthrough_slot.clone(),
            ui_rx,
            #[cfg(feature = "perf")]
            clock: executor.clone(),
        },
        mouse_captured,
    );

    let cli_settings = Settings {
        text_proto_log,
        log_level: None,
        format_on_save: None,
        search_smart_case: None,
        config_auto_reload: None,
        theme: None,
        mouse_capture: None,
        mouse_repeat_buttons: None,
        mouse_repeat_delay: None,
        mouse_repeat_interval: None,
        mouse_double_click_interval: None,
        scrolloff: None,
        jump_scrolloff: None,
        editor_line_numbers: None,
        editor_minimap: None,
        editor_minimap_thumb_min_rows: None,
        editor_auto_pairs: None,
        editor_emoji_expansion: None,
        editor_wrap: None,
        editor_wrap_column: None,
        ui_tab_bar: None,
        ui_inactive_dim: None,
        ui_inactive_dim_follows_focus: None,
        ui_modal_dim: None,
        ui_modal_scrim: None,
        ui_relative_numbers_follow_focus: None,
        ui_pin_hides_hints: None,
        highlight_retention: None,
        session_retention_days: None,
        terminal_shell: None,
        terminal_args: None,
        run_full_terminal: None,
        ssh_program: None,
        mosh_server: None,
        direnv_load: None,
        direnv_reload_on_cd: None,
        direnv_unset_on_exit: None,
        review_precompute: None,
        mode_badges: std::collections::BTreeMap::new(),
        lsp_servers: std::collections::BTreeMap::new(),
        lsp_server_lists: std::collections::BTreeMap::new(),
        lsp_commands: std::collections::BTreeMap::new(),
        lsp_only: std::collections::BTreeMap::new(),
        lsp_except: std::collections::BTreeMap::new(),
        lsp_globals: None,
        finder_scopes: std::collections::BTreeMap::new(),
        finder_default_scope: None,
        data_view_open: std::collections::BTreeMap::new(),
    };

    // Materialize a requested fixture and switch into it before resolving the
    // cwd below, so the git root, LSP root, and file positionals all land
    // inside the fixture. The temp dir is kept (leaked) for the session.
    if let Some(name) = &fixture {
        #[cfg(feature = "fixture")]
        {
            let dir = tempfile::Builder::new()
                .prefix("stoat-fixture-")
                .tempdir()
                .whatever_context("create fixture temp dir")?;
            stoat::fixture::materialize(name, dir.path())
                .with_whatever_context(|_| format!("materialize fixture `{name}`"))?;
            // Canonicalize because macOS /tmp is a symlink to /private/tmp, and
            // an uncanonicalized cwd breaks path-comparing consumers.
            let root = dir
                .keep()
                .canonicalize()
                .whatever_context("canonicalize fixture dir")?;
            tracing::info!(
                target: "stoat::bin",
                fixture = %name,
                path = %root.display(),
                "materialized fixture into temp dir",
            );
            std::env::set_current_dir(&root).whatever_context("set cwd to fixture dir")?;
        }
        #[cfg(not(feature = "fixture"))]
        {
            whatever!(
                "requested fixture `{name}`, but stoat was built without the \
                 fixture feature (rebuild with --features fixture)"
            );
        }
    }

    // Applied after the fixture block so an explicit --working-dir wins over the
    // degenerate --fixture plus --working-dir combination, and before the cwd is
    // resolved so the git root and file positionals all land inside it.
    if let Some(dir) = working_dir {
        std::env::set_current_dir(&dir)
            .with_whatever_context(|_| format!("set working directory to {}", dir.display()))?;
    }

    let cwd = std::env::current_dir().unwrap_or_default();
    // Absolute before the root is chosen, because `--resume` can root the
    // session in a folder above the one the command was typed in.
    let files: Vec<PathBuf> = files.iter().map(|file| cwd.join(file)).collect();
    let initial_git_root = if resume {
        stoat::workspace::find_resume_anchor(&cwd, &LocalFs)
            .ok()
            .flatten()
            .unwrap_or_else(|| cwd.clone())
    } else {
        cwd
    };

    rt.block_on(async {
        let user_config = stoat::user_config_path().and_then(|path| read_config(&path));
        let user_themes = stoat::user_themes_dir()
            .map(|dir| vscode_theme::discover(&dir))
            .unwrap_or_default();
        let env_theme = LocalEnv.var("STOAT_THEME").filter(|s| !s.is_empty());
        let mut stoat = Stoat::new_with_user_config(
            executor.clone(),
            cli_settings,
            initial_git_root,
            user_config,
            user_themes,
            env_theme,
        );
        if fixture.is_some() {
            // A step that a busy machine slows down would put a warning above the text, and a
            // fixture has to show the same on every machine.
            stoat.table_clock = None;
        }
        if let Some(limits) = fixture.as_deref().and_then(fixture_scan_limits) {
            stoat.scan_limits = limits;
        }
        stoat.set_apc_tx(apc_tx.clone());
        stoat.set_window_apc_tx(window_apc_tx);
        stoat.set_passthrough_link(stoat::ssh::PassthroughLink {
            slot: passthrough_slot,
            ui_tx,
            ack_rx,
        });
        stoat.set_stoatty_rx(stoatty_rx);
        if let Some(attached_rx) = attached_rx {
            stoat.set_attached_rx(attached_rx);
        }
        stoat.set_cell_pixels_rx(cell_pixels_rx);
        stoat.set_window_ipc(window_socket);
        stoat.set_version_info(VERSION_INFO);
        if let Some(path) = session_log {
            stoat.set_session_log(path);
        }
        stoat.set_lsp_auto_spawn(true);
        stoat.set_env_auto_load(true);
        stoat.set_diff_warm_auto(true);
        // OSC 52 rides the same ordered channel the UI thread drains to stdout,
        // so a large yank over SSH never blocks the event loop on the pipe and
        // never lands mid-frame.
        stoat.set_clipboard_host(Arc::new(LocalClipboard::new(Some(apc_tx))));
        let restoring = if continue_ || resume {
            stoat.load_active_workspace_state()
        } else {
            None
        };
        if remember_windows {
            match stoat::log::state_dir() {
                Ok(dir) => {
                    stoat.load_windows_state(stoat::window_state::windows_state_path(&dir));
                },
                Err(err) => tracing::warn!(
                    target: "stoat::bin",
                    %err,
                    "state directory unresolved, so windows are not remembered this session",
                ),
            }
        }

        // Bind the active session's agent hook socket so an owned agent's hooks
        // and runtime queries reach this process. A workspace opened later
        // binds its own on the spawn that needs it. Deferred until after state
        // restore, which adopts the persisted session uid. Production-only like
        // set_lsp_auto_spawn, since binding needs the reactor only a real run
        // has.
        match stoat::run::agent_socket_bind_dir() {
            Ok(dir) => {
                stoat.set_agent_socket_dir(dir);
                stoat.set_serve_agent_sockets(true);
            },
            Err(err) => tracing::warn!(
                target: "stoat::bin",
                %err,
                "agent socket directory unavailable; agent hooks and runtime queries disabled this session",
            ),
        }
        let active_uid = stoat.active_workspace().uid();
        if let Err(err) = stoat.serve_term_session(active_uid) {
            tracing::warn!(
                target: "stoat::bin",
                %err,
                "session hook socket bind failed; agent hooks and runtime queries disabled this session",
            );
        }

        // The probe opens a real socket, so it lives here rather than in the
        // sweep, the way the attach command's connect does.
        stoat.sweep_stale_state(restoring.as_deref(), &|path| {
            UnixStream::connect(path).is_ok()
        });

        match LocalFsWatcher::new() {
            Ok(watcher) => stoat.set_fs_watch_host(Arc::new(watcher)),
            Err(err) => tracing::warn!(
                target: "stoat::bin",
                %err,
                "LocalFsWatcher init failed; review modification tracker disabled this session",
            ),
        }

        let open_start = move |stoat: &mut Stoat| match start {
            TuiStart::Review => stoat.open_working_tree_diff(),
            TuiStart::Conflict => stoat.open_conflict_view(),
            TuiStart::Files => {
                for (i, path) in files.iter().enumerate() {
                    if i > 0 {
                        stoat.active_workspace_mut().panes.split(Axis::Vertical);
                    }
                    stoat.open_file(path);
                }
            },
        };
        match restoring {
            Some(_) => {
                stoat.start_open = Some((stoat.active_workspace, Box::new(open_start)));
            },
            None => open_start(&mut stoat),
        }

        let hydrated = match stoat.env_host().var("STOAT_DUMP_LOAD") {
            Some(raw) => {
                let dump_path = PathBuf::from(&raw);
                match dump_path.exists() {
                    true => match stoat::dump::hydrate(&mut stoat, &dump_path, &LocalFs) {
                        Ok(()) => {
                            tracing::info!(path = %raw, "hydrated workspace from dump");
                            true
                        },
                        Err(e) => {
                            tracing::error!(error = %e, path = %raw, "failed to hydrate dump");
                            false
                        },
                    },
                    false => {
                        tracing::warn!(path = %raw, "STOAT_DUMP_LOAD points at missing file");
                        false
                    },
                }
            },
            None => false,
        };

        // After the hydrate, never before it. The finder's input view lives in
        // the active workspace, which a hydrate replaces wholesale. A hydrated
        // dump is also a start state the caller chose, so it skips the finder.
        if bare && !hydrated {
            stoat.open_workspace_picker();
        }

        if let (Some(keys), Some(tx)) = (inputs, driver_tx) {
            let speed = input_speed.unwrap_or(1.0);
            executor
                .spawn(drive_inputs(tx, keys, speed, executor.clone()))
                .detach();
        }

        if let Some(seconds) = timeout {
            let shutdown = stoat.shutdown_handle();
            let timer_exec = executor.clone();
            executor
                .spawn(async move {
                    timer_exec.timer(Duration::from_secs_f64(seconds)).await;
                    shutdown.notify_one();
                })
                .detach();
        }

        // A signal's default action skips every drop, which strands the
        // session's socket files and its unsaved workspace state.
        match termination_signal() {
            Ok(signal) => {
                let shutdown = stoat.shutdown_handle();
                executor
                    .spawn(async move {
                        signal.await;
                        tracing::info!(
                            target: "stoat::bin",
                            "the session quits on a termination signal"
                        );
                        shutdown.notify_one();
                    })
                    .detach();
            },
            Err(err) => {
                tracing::warn!(
                    target: "stoat::bin",
                    %err,
                    "termination signals keep their default action, so a signal ends this \
                     session with no cleanup"
                );
            },
        }

        let outcome = stoat.run(event_rx, render_tx).await;
        hosts::shutdown_lsp(&stoat).await;
        // The drop of the editor takes nearly all of the quit time. Its syntax
        // trees alone take tens of milliseconds for one source file and most
        // of a second for a large one. The process exit releases that memory.
        // Nothing else in the drop has an effect past the process, because
        // `run` closes the background walks and the agent sockets, and the LSP
        // shutdown writes out the transcripts.
        mem::forget(stoat);
        outcome
    })
    .whatever_context("stoat event loop")?;

    ui_handle
        .join()
        .expect("ui thread panicked")
        .whatever_context("ui thread")?;

    // After the join, because the terminal-restore bytes it writes are the last
    // thing the attached client needs.
    if let Some(server) = attach_server {
        server.finish();
    }

    Ok(())
}

/// The user config file's contents, or `None` when it is absent or holds
/// bytes that are not UTF-8.
///
/// A missing or unreadable config is not an error. The editor starts on its
/// built-in defaults, which is what a first run does anyway.
fn read_config(path: &Path) -> Option<String> {
    let mut bytes = Vec::new();
    LocalFs.read(path, &mut bytes).ok()?;
    String::from_utf8(bytes).ok()
}

/// The window-event socket stoatty passes down through `STOATTY_WINDOW_SOCKET`,
/// or `None` when the editor was not launched by one.
// The value is a filesystem path, and EnvHost::var yields only UTF-8. Routing
// this through the host silently drops a path that carries other bytes.
#[allow(clippy::disallowed_methods)]
fn window_socket_path() -> Option<PathBuf> {
    std::env::var_os("STOATTY_WINDOW_SOCKET").map(PathBuf::from)
}

/// Takes over SIGHUP, SIGINT, and SIGTERM, and returns a future that completes
/// on the first one.
///
/// The call registers the three signals itself, so a signal sent between the
/// call and the first poll is kept, and the call must run inside the runtime.
///
/// Registration replaces the default action of each signal for the rest of the
/// process, so none of them ends the process by itself after this call.
fn termination_signal() -> io::Result<impl Future<Output = ()>> {
    let mut hangup = unix::signal(SignalKind::hangup())?;
    let mut interrupt = unix::signal(SignalKind::interrupt())?;
    let mut terminate = unix::signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = hangup.recv() => {},
            _ = interrupt.recv() => {},
            _ = terminate.recv() => {},
        }
    })
}

/// The input sequence the named fixture opens itself with, or `None` when it
/// names no fixture or the fixture has nothing to drive.
///
/// A build without the `fixture` feature rejects `--fixture` before any input
/// runs, so this half answers `None` for every name.
#[cfg(not(feature = "fixture"))]
fn fixture_inputs(_name: &str) -> Option<String> {
    None
}

/// The input sequence the named fixture opens itself with, or `None` when the
/// fixture has nothing to drive.
#[cfg(feature = "fixture")]
fn fixture_inputs(name: &str) -> Option<String> {
    stoat::fixture::default_inputs(name)
}

/// The scan limits that the session of the named fixture runs under, or `None` for a
/// fixture that shows no scan.
///
/// A build without the `fixture` feature rejects `--fixture` before its session starts, so
/// this half answers `None` for every name.
#[cfg(not(feature = "fixture"))]
fn fixture_scan_limits(_name: &str) -> Option<ScanLimits> {
    None
}

/// The scan limits that the session of the named fixture runs under, or `None` for a
/// fixture that shows no scan.
#[cfg(feature = "fixture")]
fn fixture_scan_limits(name: &str) -> Option<ScanLimits> {
    stoat::fixture::scan_limits(name)
}

/// Delay before the first driven key, so the workspace, UI thread, and
/// render wiring are live before input arrives.
const READINESS_DELAY: Duration = Duration::from_millis(300);

/// Gap between two keys a person types, so a scripted run reads at the speed
/// a viewer follows rather than arriving all at once.
const TYPING_GAP: Duration = Duration::from_millis(100);

/// Feed `steps` into the event channel as `Event::Key`s, paced like real
/// typing.
///
/// A readiness delay comes first so the workspace and render wiring are live,
/// then one key lands every [`TYPING_GAP`]. A script paces itself with
/// `<Wait:N>` between its typing bursts, which holds for that long before the
/// next key. This is the `--inputs` self-driver, run on the shared executor so
/// a scripted session exercises the same input path a human keyboard drives.
/// Stops early if the receiver has gone away.
///
/// `speed` divides both the typing gap and each `<Wait:N>`, so the whole script
/// slows or hurries with its proportions intact. The readiness delay does not
/// scale, because it waits on the app coming up rather than on the script.
async fn drive_inputs(
    tx: UnboundedSender<Event>,
    steps: Vec<InputStep>,
    speed: f64,
    executor: Executor,
) {
    executor.timer(READINESS_DELAY).await;
    for step in steps {
        match step {
            InputStep::Key(key) => {
                executor.timer(TYPING_GAP.div_f64(speed)).await;
                if tx.send(Event::Key(key)).is_err() {
                    break;
                }
            },
            InputStep::Wait(duration) => executor.timer(duration.div_f64(speed)).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::FromArgMatches;
    use stoat_scheduler::TestScheduler;
    use tokio::sync::mpsc::UnboundedReceiver;

    fn drain(rx: &mut UnboundedReceiver<Event>) -> Vec<Event> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    fn bare_files() -> CommonArgs {
        CommonArgs {
            files: vec![PathBuf::from("a.rs")],
            continue_: false,
            resume: false,
            inputs: None,
            timeout: None,
            input_speed: None,
            fixture: None,
        }
    }

    #[test]
    fn only_an_editor_session_keeps_a_log_of_its_own() {
        let cases: [(&[&str], bool); 15] = [
            (&[], true),
            (&["a.rs"], true),
            (&["review"], true),
            (&["conflict"], true),
            (&["fixture", "ls"], true),
            (&["--attach-serve", "main"], true),
            (&["--attachable", "main"], false),
            (&["diff"], false),
            (&["api", "lsp-status"], false),
            (&["api", "hook", "start"], false),
            (&["api", "open", "--wait", "a.rs"], false),
            (&["walkthrough", "list"], false),
            (&["agent", "plugin"], false),
            (&["completions", "fish"], false),
            (&["dump", "open", "id"], false),
        ];
        let sessions: Vec<(&[&str], bool)> = cases
            .iter()
            .map(|&(argv, _)| {
                let args = Args::try_parse_from(["stoat"].into_iter().chain(argv.iter().copied()))
                    .unwrap_or_else(|e| panic!("stoat {argv:?}: {e}"));
                (argv, args.session_log())
            })
            .collect();
        assert_eq!(sessions, cases);
    }

    #[test]
    fn only_a_bare_file_open_offers_its_files_to_the_parent() {
        let cases: [(&[&str], Option<&[&str]>); 8] = [
            (&["a.rs"], Some(&["a.rs"])),
            (&["a.rs", "b.rs"], Some(&["a.rs", "b.rs"])),
            (&[], None),
            (&["review"], None),
            (&["--attachable", "main", "a.rs"], None),
            (&["-d", "/elsewhere", "a.rs"], None),
            (&["--continue", "a.rs"], None),
            (&["--nested", "a.rs"], None),
        ];
        let offered: Vec<(&[&str], Option<Vec<PathBuf>>)> = cases
            .iter()
            .map(|&(argv, _)| {
                let args = parse_without_nested_env(argv);
                (argv, args.forwardable_files().map(<[PathBuf]>::to_vec))
            })
            .collect();
        let expected: Vec<(&[&str], Option<Vec<PathBuf>>)> = cases
            .iter()
            .map(|&(argv, files)| {
                (
                    argv,
                    files.map(|files| files.iter().map(PathBuf::from).collect()),
                )
            })
            .collect();
        assert_eq!(offered, expected);
    }

    /// Parse `argv` after `stoat` as if `STOAT_NESTED` were unset.
    ///
    /// A developer who nests on purpose exports the variable, and a plain
    /// parse then answers for that shell rather than for the arguments.
    fn parse_without_nested_env(argv: &[&str]) -> Args {
        let matches = Args::command()
            .mut_arg("nested", |arg| arg.env(None::<&str>))
            .try_get_matches_from(["stoat"].into_iter().chain(argv.iter().copied()))
            .unwrap_or_else(|e| panic!("stoat {argv:?}: {e}"));
        Args::from_arg_matches(&matches).expect("matches from the command Args builds")
    }

    #[test]
    fn only_a_bare_file_open_forwards_to_the_parent() {
        assert!(forwardable(&TuiStart::Files, &bare_files(), None));

        assert!(
            !forwardable(
                &TuiStart::Files,
                &CommonArgs {
                    files: Vec::new(),
                    ..bare_files()
                },
                None
            ),
            "with no files there is nothing to show",
        );
        assert!(
            !forwardable(&TuiStart::Review, &bare_files(), None),
            "a subcommand starts somewhere other than a file list",
        );
        assert!(
            !forwardable(&TuiStart::Conflict, &bare_files(), None),
            "a subcommand starts somewhere other than a file list",
        );
        assert!(
            !forwardable(
                &TuiStart::Files,
                &bare_files(),
                Some(Path::new("/elsewhere"))
            ),
            "--working-dir names a root other than the parent's",
        );
        assert!(
            !forwardable(
                &TuiStart::Files,
                &CommonArgs {
                    continue_: true,
                    ..bare_files()
                },
                None
            ),
            "--continue reopens a workspace of its own",
        );
        assert!(
            !forwardable(
                &TuiStart::Files,
                &CommonArgs {
                    resume: true,
                    ..bare_files()
                },
                None
            ),
            "--resume reopens a workspace of its own",
        );
        assert!(
            !forwardable(
                &TuiStart::Files,
                &CommonArgs {
                    inputs: Some("ifoo<Esc>".into()),
                    ..bare_files()
                },
                None,
            ),
            "--inputs drives a session of its own",
        );
        assert!(
            !forwardable(
                &TuiStart::Files,
                &CommonArgs {
                    timeout: Some(1.0),
                    ..bare_files()
                },
                None
            ),
            "--timeout ends a session of its own",
        );
        assert!(
            !forwardable(
                &TuiStart::Files,
                &CommonArgs {
                    fixture: Some("basic".into()),
                    ..bare_files()
                },
                None,
            ),
            "--fixture builds a repo of its own",
        );
    }

    /// Anything that names where to start answers the finder's question
    /// already, so only a launch carrying none of them is bare.
    #[test]
    fn only_a_launch_naming_nothing_opens_the_finder() {
        let empty = || CommonArgs {
            files: Vec::new(),
            ..bare_files()
        };
        assert!(bare_launch(&TuiStart::Files, &empty(), None));

        assert!(
            !bare_launch(&TuiStart::Files, &bare_files(), None),
            "a file list is what to show",
        );
        assert!(
            !bare_launch(&TuiStart::Review, &empty(), None),
            "a subcommand starts somewhere other than a file list",
        );
        assert!(
            !bare_launch(&TuiStart::Files, &empty(), Some(Path::new("/elsewhere"))),
            "--working-dir names the root to start in",
        );
        assert!(
            !bare_launch(
                &TuiStart::Files,
                &CommonArgs {
                    continue_: true,
                    ..empty()
                },
                None
            ),
            "--continue names the workspace to reopen",
        );
        assert!(
            !bare_launch(
                &TuiStart::Files,
                &CommonArgs {
                    resume: true,
                    ..empty()
                },
                None
            ),
            "--resume names the workspace to reopen",
        );
        assert!(
            !bare_launch(
                &TuiStart::Files,
                &CommonArgs {
                    inputs: Some("ifoo<Esc>".into()),
                    ..empty()
                },
                None
            ),
            "a scripted run expects the scratch as its start state",
        );
        assert!(
            !bare_launch(
                &TuiStart::Files,
                &CommonArgs {
                    fixture: Some("basic".into()),
                    ..empty()
                },
                None
            ),
            "--fixture builds the repo to start in",
        );
    }

    /// `--timeout` says when to stop, not where to start, so it leaves a bare
    /// launch bare.
    #[test]
    fn a_timeout_still_leaves_a_launch_bare() {
        assert!(bare_launch(
            &TuiStart::Files,
            &CommonArgs {
                files: Vec::new(),
                timeout: Some(1.0),
                ..bare_files()
            },
            None
        ));
    }

    /// A scripted run and an attach server leave the person's windows alone,
    /// and a restore flag has no say.
    #[test]
    fn windows_are_remembered_only_by_an_interactive_launch_with_a_window_socket() {
        let socket = Some(Path::new("/run/w.sock"));
        let with_socket = |common: CommonArgs| remembers_windows(&common, None, socket);
        let answers = [
            with_socket(bare_files()),
            remembers_windows(&bare_files(), None, None),
            remembers_windows(&bare_files(), Some("main"), socket),
            with_socket(CommonArgs {
                inputs: Some("ifoo<Esc>".into()),
                ..bare_files()
            }),
            with_socket(CommonArgs {
                timeout: Some(1.0),
                ..bare_files()
            }),
            with_socket(CommonArgs {
                fixture: Some("basic".into()),
                ..bare_files()
            }),
            with_socket(CommonArgs {
                continue_: true,
                ..bare_files()
            }),
        ];

        assert_eq!(
            answers,
            [true, false, false, false, false, false, true],
            "only an interactive launch with a window socket should remember windows",
        );
    }

    #[test]
    fn drive_inputs_paces_parsed_keys_onto_the_channel() {
        let scheduler = Arc::new(TestScheduler::new());
        let executor = scheduler.executor();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();

        let steps = input_parse::parse_input_sequence("if<Esc>").expect("parse");
        let expected: Vec<Event> = steps
            .iter()
            .filter_map(|step| match step {
                InputStep::Key(key) => Some(Event::Key(*key)),
                InputStep::Wait(_) => None,
            })
            .collect();

        executor
            .spawn(drive_inputs(tx, steps, 1.0, executor.clone()))
            .detach();

        scheduler.run_until_parked();
        assert!(
            rx.try_recv().is_err(),
            "no key arrives before the readiness delay"
        );

        scheduler.advance_clock(READINESS_DELAY + TYPING_GAP * 4);
        scheduler.run_until_parked();

        assert_eq!(drain(&mut rx), expected);
    }

    #[test]
    fn a_wait_token_holds_the_next_key() {
        let scheduler = Arc::new(TestScheduler::new());
        let executor = scheduler.executor();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();

        let steps = input_parse::parse_input_sequence("a<Wait:500>b").expect("parse");

        executor
            .spawn(drive_inputs(tx, steps, 1.0, executor.clone()))
            .detach();

        scheduler.advance_clock(READINESS_DELAY + TYPING_GAP);
        scheduler.run_until_parked();
        assert_eq!(drain(&mut rx).len(), 1, "keys after the first typing gap");

        scheduler.advance_clock(Duration::from_millis(500));
        scheduler.run_until_parked();
        assert_eq!(drain(&mut rx).len(), 0, "keys while the wait holds");

        scheduler.advance_clock(TYPING_GAP);
        scheduler.run_until_parked();
        assert_eq!(drain(&mut rx).len(), 1, "keys after the wait releases");
    }

    #[test]
    fn half_speed_doubles_every_gap() {
        let scheduler = Arc::new(TestScheduler::new());
        let executor = scheduler.executor();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();

        let steps = input_parse::parse_input_sequence("a<Wait:200>b").expect("parse");

        executor
            .spawn(drive_inputs(tx, steps, 0.5, executor.clone()))
            .detach();

        scheduler.advance_clock(READINESS_DELAY + TYPING_GAP);
        scheduler.run_until_parked();
        assert_eq!(drain(&mut rx).len(), 0, "keys after one unscaled gap");

        scheduler.advance_clock(TYPING_GAP);
        scheduler.run_until_parked();
        assert_eq!(drain(&mut rx).len(), 1, "keys after the doubled gap");

        scheduler.advance_clock(Duration::from_millis(400));
        scheduler.run_until_parked();
        assert_eq!(drain(&mut rx).len(), 0, "keys while the doubled wait holds");

        scheduler.advance_clock(TYPING_GAP * 2);
        scheduler.run_until_parked();
        assert_eq!(drain(&mut rx).len(), 1, "keys after the doubled wait");
    }

    #[test]
    fn fixture_subcommand_parses_ls_and_a_name() {
        let ls = Args::try_parse_from(["stoat", "fixture", "ls"]).expect("parse ls");
        let Some(Command::Fixture(args)) = ls.command else {
            panic!("expected fixture subcommand");
        };
        assert_eq!(args.sub, Some(FixtureSub::Ls));
        assert_eq!(args.name, None);

        let named = Args::try_parse_from(["stoat", "fixture", "rust-lsp"]).expect("parse name");
        let Some(Command::Fixture(args)) = named.command else {
            panic!("expected fixture subcommand");
        };
        assert_eq!(args.sub, None);
        assert_eq!(args.name.as_deref(), Some("rust-lsp"));
    }

    #[test]
    fn conflict_subcommand_parses() {
        let args = Args::try_parse_from(["stoat", "conflict"]).expect("parse conflict");
        assert!(matches!(args.command, Some(Command::Conflict)));
    }

    #[test]
    fn working_dir_flag_parses_all_spellings() {
        for flag in ["-d", "--working-dir", "--working-directory"] {
            let args = Args::try_parse_from(["stoat", flag, "/tmp"])
                .unwrap_or_else(|e| panic!("parse {flag}: {e}"));
            assert_eq!(
                args.working_dir,
                Some(PathBuf::from("/tmp")),
                "{flag} sets the working directory",
            );
        }
        assert_eq!(
            Args::try_parse_from(["stoat"])
                .expect("bare argv")
                .working_dir,
            None,
        );
    }

    #[test]
    fn fixture_subcommand_composes_with_top_level_flags() {
        let args = Args::try_parse_from(["stoat", "--timeout", "2", "fixture", "rust-lsp"])
            .expect("parse");
        assert_eq!(args.common.timeout, Some(2.0));
        let Some(Command::Fixture(fixture)) = args.command else {
            panic!("expected fixture subcommand");
        };
        assert_eq!(fixture.name.as_deref(), Some("rust-lsp"));
    }

    #[test]
    fn completions_carry_the_fixture_names() {
        let mut out = Vec::new();
        clap_complete::generate(
            clap_complete::Shell::Fish,
            &mut Args::command(),
            "stoat",
            &mut out,
        );
        let script = String::from_utf8(out).expect("fish script is utf8");
        assert!(
            script.contains("rust-lsp"),
            "generated completions must offer the fixture names"
        );
    }
}
