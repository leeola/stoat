#[cfg(any(test, feature = "test-support"))]
use crate::keymap;
use crate::{
    agent_ipc::{AgentControl, AgentEvent},
    agent_status::AgentStatus,
    auto_reload::{self, FLASH_FADE, FLASH_HOLD, PendingAutoReload},
    badge::BadgeTray,
    blame::{ParentLanding, RestKey},
    buffer::BufferId,
    buffer_registry::{PendingFormatOnSave, PendingSave},
    checkout_confirm::CheckoutConfirm,
    code_index::{
        build::IndexUpdate,
        store::{IndexWrites, ManifestEdit},
    },
    command_palette::CommandPalette,
    commit_preview::CommitPreview,
    conflict_session::{ConflictHover, PendingConflictFile},
    cursor_motion,
    data_view::{self, DataFormat, Presentation},
    debounce,
    diff_changes::{self, REVEAL_FADE, REVEAL_HOLD},
    display_map::{
        DisplaySnapshot,
        syntax_theme::{self, SyntaxStyles},
    },
    editor_state::{EditorId, EditorState, ScrollGlide},
    editor_view, emoji_expand,
    file_finder::{FileFinder, FinderPathCache},
    git_jobs::GitJobs,
    git_status::{GitStatusPanel, StatusView},
    help::Help,
    host::{
        DuckHost, EnvHost, FsEventKind, FsHost, FsWatchHost, GitHost, GitRepo, LocalDuck, LocalEnv,
        LocalFs, LocalGit, LspHost, NoopFsWatcher,
    },
    input_view::InputView,
    keymap::{Keymap, ResolvedAction, StateValue},
    keymap_state::{
        self, ActiveModal, PANE_PICKER_MODE, PRIMARY_MODES, StoatKeymapState, active_modal,
    },
    kit_syntax,
    lsp::{
        pending::{LabeledPending, Pending, StampedPending},
        requests::{
            CodeActionPicker, FormatResponse, InlayHintResponse, RenameInputState, RenamePrep,
            WorkspaceSymbolEntry,
        },
        watched_files::FileWatchers,
    },
    minimap::{
        MinimapDrag,
        emit::{self},
    },
    pane::{DockId, DockVisibility, FocusTarget, NodeId, Pane, PaneId, PaneTree, Placement, View},
    pending_chord::{FindKind, LastMotion, MarkRequest, SurroundReplaceStage, TextobjectMode},
    picker::{DisplayCache, RowMetrics},
    pool_state::{GLOBAL_PANE_INDEX_BASE, non_pane_pool},
    query_finder::QueryFinder,
    quit_all_confirm::QuitAllConfirm,
    rebase::RebasePause,
    register,
    register::MacroRecording,
    review_walk::{ReviewWalk, WalkOrigin},
    run::{CmdId, PtyNotification, RunId},
    sanitize,
    search_state::{
        FilterSelectionsInputState, SearchInputState, ShellInputState, SplitSelectionInputState,
    },
    selection::{SpanLanding, merge_overlapping_spans},
    session_log::SessionLog,
    ssh,
    surface::Surface,
    symbol_finder::SymbolFinder,
    table::{self, TableState, catalog::TableDrop, derived, scan::ScanLimits},
    term_session::{TermId, ViewLocation},
    theme::PanelRole,
    theme_colors::{self, ResolvedChrome},
    theme_pool::{ThemePool, VscodeSource},
    ui::{ApcBatch, ApcSender, FrameBatchesHold, StoattyPeer},
    window::{MAIN_WINDOW, PaneRef, Window, WindowId, Windows},
    window_state::{self, RememberedWindow, WindowMemory, WindowsStateV1},
    workspace::{
        GitDirs, LayoutSlot, ParseRestyle, SaveGate, SavedSession, Workspace, WorkspaceId,
        WorkspaceUid, diff::PendingChangedFileJump, registry,
    },
    workspace_picker::WorkspacePicker,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};
use futures::FutureExt;
use ratatui::layout::Rect;
use serde_json::{Value, json};
use slotmap::SlotMap;
use std::{
    borrow::Cow,
    collections::BTreeSet,
    io,
    ops::Range,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};
use stoat_action::Action;
use stoat_config::{LineNumbers, MinimapMode, Settings, TabBarMode, WrapMode};
use stoat_language::{self as language, LanguageRegistry};
use stoat_scheduler::Executor;
use stoat_text::{
    Anchor, Bias, IndentStyle, Rope, Selection, SelectionGoal,
    auto_pairs::{self, AutoPairs, PairAction},
};
use stoatty_protocol::{
    BACKDROP_PANEL_PROTOCOL, NUDGE_PROTOCOL, PAGE_NUDGE_PROTOCOL, POOL_INSET_PROTOCOL,
    POOL_SCALE_PROTOCOL, SCRIM_PROTOCOL, WINDOW_STREAM_PROTOCOL,
    command::{self, PanelShadow, WindowCloseCommand, WindowOpenCommand},
    window_ipc::{MouseKind, WindowIpcEvent},
};
use tokio::{
    io::AsyncBufReadExt,
    sync::mpsc::{Receiver, Sender, UnboundedReceiver, UnboundedSender},
};

pub const DEFAULT_KEYMAP: &str = include_str!("../../config.stcfg");

/// The text `:config` writes to a missing stoat user config.
///
/// It holds only comments, so it parses to a config that states nothing. The
/// user config layers over [`DEFAULT_KEYMAP`], and a copy of that pins every
/// binding of the release that wrote it. A later release that drops a verb
/// then leaves the user's file binding it.
pub const USER_CONFIG_SEED: &str = r#"# This is your stoat config. It layers over the config stoat ships and does
# not replace it.
#
# Only what this file states changes. Every key it never binds, every setting
# it never sets, and every theme it never defines keeps the shipped value. A
# later release that changes the shipped config therefore leaves this file
# usable.
#
# To start, uncomment an example below and change it.
#
# on init {
#     editor.scrolloff = 3;
# }
#
# on key {
#     mode == normal {
#         Ctrl-s -> SaveBuffer();
#     }
# }
#
# command hello {
#     doc = "say hello";
#     run = shell("echo hello");
#     output = notify;
# }
#
# docs/commands.md in the stoat repository documents commands.
#
# The command palette lists every action name. This editor completes setting
# names.
"#;

/// The text `:config stoatty` writes to a missing stoatty config.
///
/// It holds only comments, so it sets no key. stoatty layers the user config
/// over the `stoatty.toml` it ships, and a copy of that pins every value of
/// the release that wrote it. A default that a later release changes then
/// never reaches the user.
pub const STOATTY_CONFIG_SEED: &str = r#"# This is your stoatty config. It layers over the config stoatty ships and
# does not replace it.
#
# Only what this file sets changes. A value it sets replaces the shipped value.
# A [themes.<name>] table it defines merges field by field with the shipped
# table of that name. Fields it leaves out keep the shipped values, so the
# defaults of a later release apply to them.
#
# To start, uncomment an example below and change it.
#
# font_size = 14
# theme = "one-dark"
#
# [shell]
# program = "/bin/bash"
# args = ["--login"]
#
# The stoatty.toml file in the stoat repository documents every field.
"#;

/// [`DEFAULT_KEYMAP`] parsed, once for the process.
static EMBEDDED_CONFIG: OnceLock<stoat_config::Config> = OnceLock::new();

/// The embedded defaults, parsed on the first call and shared from there on.
///
/// Everything the defaults feed reads this one copy: the mouse capture policy a
/// launch resolves before the UI thread starts, the settings, keymap and theme
/// pool the editor compiles from them, and the rebuild a config reload runs.
/// The source is 55 KB, and parsing it is milliseconds a launch used to pay
/// twice before its first frame.
///
/// A parse failure is a defect in the file this binary was built from rather
/// than a runtime condition, so it takes the whole process down with the errors
/// logged rather than each caller inventing a fallback.
pub(crate) fn embedded_config() -> &'static stoat_config::Config {
    EMBEDDED_CONFIG.get_or_init(|| {
        let (config, errors) = stoat_config::parse(DEFAULT_KEYMAP);
        if !errors.is_empty() {
            tracing::error!(
                "default keymap parse errors: {}",
                stoat_config::format_errors(DEFAULT_KEYMAP, &errors)
            );
        }
        config.expect("the embedded config parses")
    })
}

/// Frame interval for scroll-animation ticks, about 60 fps to match a typical
/// display rather than shipping targets that can never be presented.
/// [`Stoat::run`] arms a timer at this cadence while a scroll glide is active,
/// advancing the inertial scroll one step per fire.
pub const SCROLL_FRAME: std::time::Duration = std::time::Duration::from_millis(16);

/// Terminal output bytes one run-loop turn parses before it returns to
/// `select!`, about six milliseconds of parse.
///
/// The VT parse runs on the app thread, which is the runtime's only thread, so
/// a command flooding its pty starves the frame timer and the key reader for as
/// long as the flood lasts. The reader relays 64 KiB at a time into a 256-slot
/// channel, which is 16 MiB of parse in one turn without a bound.
///
/// Nothing queued is lost. What is left wakes the `pty_rx.recv()` arm on the
/// next turn, and the frame timer paints between the two.
///
/// This bound alone does not buy that frame. The pty arm sits last in a biased
/// select, behind the timer and behind every other channel, and the turn ends
/// on a yield, without which a channel that refills never hands the runtime
/// back for the timer to come due.
/// Alacritty bounds the same loop the same way, releasing the terminal after a
/// fixed read so the renderer gets a turn.
pub const PTY_TURN_BUDGET_BYTES: usize = 1 << 20;

/// Frame interval for the LSP work-done spinner popout, about 10 fps. Fast enough
/// to read as motion, slow enough not to churn repaints while progress streams.
const SPINNER_FRAME_SECS: f32 = 0.1;

/// Braille glyphs cycled to animate an in-flight LSP work-done spinner, one per
/// [`SPINNER_FRAME_SECS`] window.
pub const SPINNER_FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// Everything a parsed config resolves into, rebuilt wholesale at startup and
/// again whenever the config is reloaded.
///
/// Grouping them keeps the two paths honest with each other. A field added here
/// is one the reload must swap, which the destructuring at both call sites
/// forces the author to confront.
struct ConfigArtifacts {
    keymap: Keymap,
    /// The action names `keymap` binds that no registered action answers to,
    /// sorted. Every one of them is a key that does nothing when pressed.
    unknown_actions: Vec<String>,
    settings: Settings,
    theme: crate::theme::Theme,
    theme_pool: ThemePool,
    syntax_styles: SyntaxStyles,
    minimap_class_table: crate::minimap::ClassTable,
    commands: crate::user_command::CommandSet,
    /// The errors of the user config's `command` items, each at its span in
    /// the user source. A command with an error is left out of `commands`.
    command_errors: Vec<stoat_config::ParseError>,
}

/// Resolve `embedded` and the optional `user` config into the artifacts the
/// editor runs on.
///
/// `user` layers over `embedded` rather than replacing it. A user config states
/// the keys, settings, and themes that user cares about, so everything it never
/// mentions keeps working from the shipped config. That is what lets a config
/// written against an older release stay usable.
///
/// `user_source` is the text that `user` parses from. It gives each user command
/// the line of its declaration.
///
/// `imported` are the VSCode themes, slotted between the embedded and user
/// blocks so a user config's own `theme` block still wins. They are carried as
/// unconverted sources, so only the theme resolved here is paid for.
///
/// `env_theme` names the theme inherited from the environment. It applies only
/// when neither `cli_settings` nor a user config picks one, and only when the
/// theme pool can resolve it. An inherited name is a hint the user never typed,
/// so one naming no known theme is ignored with a warning and the default look
/// survives. A reload passes [`None`], since the environment is read once at
/// startup.
fn build_config_artifacts(
    user: Option<stoat_config::Config>,
    user_source: Option<&str>,
    embedded: &stoat_config::Config,
    imported: &[Arc<VscodeSource>],
    cli_settings: Settings,
    env_theme: Option<String>,
) -> ConfigArtifacts {
    // The whole pool is retained so SetTheme can re-resolve any theme at
    // runtime, and so an `inherits PARENT` sees every candidate parent.
    let theme_pool = {
        let mut pool = ThemePool::default();
        for block in &embedded.themes {
            pool.push_parsed(block.clone());
        }
        for source in imported {
            pool.push_vscode(source.clone());
        }
        if let Some(c) = user.as_ref() {
            for block in &c.themes {
                pool.push_parsed(block.clone());
            }
        }
        pool
    };

    let settings = {
        let cli_theme_set = cli_settings.theme.is_some();
        let from_user = user.as_ref().map(Settings::from_config);
        // The embedded default sets a theme unconditionally, which an
        // inherited theme is meant to beat. Only a theme the user's
        // own config names counts as the explicit choice that outranks it.
        let user_theme_set = from_user.as_ref().is_some_and(|s| s.theme.is_some());

        let mut settings = Settings::from_config(embedded)
            .merge(from_user.unwrap_or_default())
            .merge(cli_settings);
        if !cli_theme_set
            && !user_theme_set
            && let Some(name) = env_theme
        {
            if theme_pool.contains(&name) {
                settings.theme = Some(name);
            } else {
                tracing::warn!("STOAT_THEME '{name}' names no known theme; using the default");
            }
        }

        settings
    };

    let theme = {
        let name = settings.theme.as_deref().unwrap_or("ermine_night");
        if theme_pool.is_empty() {
            crate::theme::Theme::empty()
        } else {
            theme_pool.resolve(name).unwrap_or_else(|e| {
                tracing::error!("theme '{name}' load failed: {e}");
                crate::theme::Theme::empty()
            })
        }
    };

    let (commands, command_errors) = crate::user_command::CommandSet::build(
        (embedded, DEFAULT_KEYMAP),
        user.as_ref().zip(user_source),
    );

    let (keymap, unknown_actions) = {
        let (default_keymap, warnings) = Keymap::compile_with_warnings(embedded);
        for warning in warnings {
            tracing::warn!(target: "stoat::keymap", "{warning}");
        }

        match user {
            None => (default_keymap, Vec::new()),
            Some(user) => {
                let (user_keymap, warnings) = Keymap::compile_with_warnings(&user);
                for warning in warnings {
                    tracing::warn!(target: "stoat::keymap", "{warning}");
                }

                // Counted before layering, because layering is what drops these
                // bindings. The layered keymap reports none of them.
                let unknown_actions = user_keymap.unknown_actions();
                for name in &unknown_actions {
                    tracing::warn!(
                        target: "stoat::keymap",
                        "config binds `{name}`, which is not a registered action",
                    );
                }

                (
                    Keymap::layered(user_keymap, default_keymap),
                    unknown_actions,
                )
            },
        }
    };

    let syntax_styles = SyntaxStyles::from_theme(&theme);
    let minimap_class_table = crate::minimap::ClassTable::from_theme(&theme);

    ConfigArtifacts {
        keymap,
        unknown_actions,
        settings,
        theme,
        theme_pool,
        syntax_styles,
        minimap_class_table,
        commands,
        command_errors,
    }
}

/// Point the session log at the level the settings name, or at `debug` when
/// they name none.
///
/// A level that does not parse keeps the running level and logs a warning, so
/// a typo in a reloaded config never turns the log off. `STOAT_LOG` or
/// `RUST_LOG` at launch keeps its own filter, as [`stoat_log::set_level`]
/// documents.
fn apply_log_level(settings: &Settings) {
    if let Err(err) = stoat_log::set_level(settings.log_level.as_deref().unwrap_or("debug")) {
        tracing::warn!(
            target: "stoat::app",
            %err,
            "log.level did not parse, so the running level stays"
        );
    }
}

/// The status that names the first parse error of the user config `source`
/// by its line, as `config.stcfg:<line>: <message>`.
///
/// The first error is the one that starts earliest in `source`, and its line
/// counts from 1. When `errors` holds more than one, ` (+<n> more)` follows
/// with the count of the rest. `errors` holds at least one error.
fn config_error_status(source: &str, errors: &[stoat_config::ParseError]) -> String {
    let first = errors
        .iter()
        .min_by_key(|error| error.span.start)
        .expect("a config with errors names one");
    let before = &source.as_bytes()[..first.span.start.min(source.len())];
    let line = before.iter().filter(|&&byte| byte == b'\n').count() + 1;
    let more = match errors.len() {
        1 => String::new(),
        count => format!(" (+{} more)", count - 1),
    };
    format!("config.stcfg:{line}: {}{more}", first.message)
}

/// The status that names the first error of the user config `source`.
///
/// The first error is the earliest among the parse errors and the errors of
/// the `command` items. A source with no error gives `None`. The command
/// errors go to the log, as the parse logs its own.
fn config_errors_status(
    source: &str,
    parse_errors: Vec<stoat_config::ParseError>,
    command_errors: Vec<stoat_config::ParseError>,
) -> Option<String> {
    if !command_errors.is_empty() {
        tracing::error!(
            "user config has invalid commands; leaving them out: {}",
            stoat_config::format_errors(source, &command_errors)
        );
    }
    let errors: Vec<stoat_config::ParseError> =
        parse_errors.into_iter().chain(command_errors).collect();
    (!errors.is_empty()).then(|| config_error_status(source, &errors))
}

/// Register one non-recursive watch per directory of the workspace at `root`.
///
/// One recursive watch on the root instead covers `target/`, `node_modules/`,
/// and `.git/`, which the file walker excludes and nothing else in the editor
/// reads. On a repo that has been built, those trees hold most of the
/// directories, enough to exhaust the platform's watch limit and so leave the
/// workspace unwatched entirely.
///
/// The directories in `git_dirs` and the `refs` tree are added back on purpose.
/// `HEAD`, `index`, `packed-refs`, and branch-tip writes all land in them, and
/// those are what stale every diff base. In a linked worktree and a submodule
/// they lie outside `root`.
///
/// The git directories are watched flat, so the object store below them costs no
/// watches. The `refs` tree is watched whole, because a branch ref lives at the
/// depth of its name. The ref of a `lee/topic` branch sits in `refs/heads/lee`.
///
/// Each directory of the tree gets its watch before its entries are read. So
/// none is left out that another program makes meanwhile. It is among those
/// entries, or it raises an event.
///
/// Reads the tree, so it belongs on the blocking pool rather than the run loop.
/// Failures are counted rather than reported one by one, since a watch limit
/// reached partway through fails for every remaining directory.
///
/// Returns the directories of the workspace, and whether the watch is whole,
/// with no directory left out that a walk reads. One that left since the walk,
/// or that the user cannot read, holds nothing for a walk to find.
fn watch_workspace_dirs(
    fs: &dyn FsHost,
    watcher: &dyn FsWatchHost,
    root: &Path,
    git_dirs: &GitDirs,
) -> (Vec<PathBuf>, bool) {
    let (mut dirs, mut failed) = (Vec::new(), Vec::new());
    let mut watched = 0usize;
    let mut watch = |dir: &Path| match watcher.watch(dir) {
        Ok(_) => watched += 1,
        Err(_) => failed.push(dir.to_path_buf()),
    };
    fs.walk_workspace_dirs_streaming(root, &mut |dir| {
        watch(&dir);
        dirs.push(dir);
    });
    watch(&git_dirs.own);
    watch(&git_dirs.common);

    let refs = git_dirs.common.join("refs");
    match watcher.watch_recursive(&refs) {
        Ok(_) => watched += 1,
        Err(_) => failed.push(refs),
    }

    if !failed.is_empty() {
        tracing::warn!(
            target: "stoat::app",
            watched,
            failed = failed.len(),
            root = %root.display(),
            "some workspace directories could not be watched; external edits under them go untracked",
        );
    }
    let whole = !failed.iter().any(|dir| fs.list_dir(dir).is_ok());
    (dirs, whole)
}

/// The watches of one working tree.
///
/// A walk that passes a directory before its watch misses what arrives there in
/// between, and no event tells of that. So a list outlives its walk only when
/// the walk starts after the watches are made. A job that walks for such a list
/// waits for them in [`Self::make`].
pub(crate) struct TreeWatch {
    fs: Arc<dyn FsHost>,
    watcher: Arc<dyn FsWatchHost>,
    tree: PathBuf,
    git_dirs: GitDirs,
    made: OnceLock<MadeWatches>,
    /// Whether a directory that arrived by an event got no watch.
    gap: AtomicBool,
    /// The directories that arrived since the walk of [`MadeWatches::dirs`].
    arrived: std::sync::Mutex<BTreeSet<PathBuf>>,
}

impl TreeWatch {
    /// Makes the watches, or waits for another job that is making them.
    ///
    /// Reads the tree, so it belongs on the blocking pool rather than the run
    /// loop.
    pub(crate) fn make(&self) -> &MadeWatches {
        self.made.get_or_init(|| {
            let (dirs, whole) = watch_workspace_dirs(
                self.fs.as_ref(),
                self.watcher.as_ref(),
                &self.tree,
                &self.git_dirs,
            );
            MadeWatches {
                whole,
                dirs: std::sync::Mutex::new(dirs.into_iter().collect()),
            }
        })
    }

    /// Whether every file that comes or goes in the tree raises an event.
    fn is_whole(&self) -> bool {
        self.made.get().is_some_and(|made| made.whole) && !self.gap.load(Ordering::Relaxed)
    }
}

/// What [`TreeWatch::make`] did.
pub(crate) struct MadeWatches {
    /// Whether every directory of the tree got its watch.
    whole: bool,
    /// The directories that the last walk for the watches found.
    ///
    /// A directory that the ignore rules hide keeps its watch, but nobody reads
    /// what happens in it. So this record and not the watch tells what a change
    /// of the rules lets in.
    ///
    /// A job holds the lock for as long as it walks, so the run loop never
    /// takes it.
    dirs: std::sync::Mutex<BTreeSet<PathBuf>>,
}

/// Bring the record `dirs` of a tree below `top` to what a walk of `top` found,
/// and return the directories that are new in a recorded one.
///
/// One in a directory that is new itself is left out, because whoever reads the
/// upper one reads what it holds.
fn renew_dirs_below(
    dirs: &mut BTreeSet<PathBuf>,
    top: &Path,
    walked: Vec<PathBuf>,
) -> Vec<PathBuf> {
    let recorded = |dir: &Path| dirs.contains(dir);
    let found = walked
        .iter()
        .filter(|dir| !recorded(dir) && dir.parent().is_some_and(recorded))
        .cloned()
        .collect();

    dirs.retain(|dir| !dir.starts_with(top));
    dirs.extend(walked);
    found
}

/// The ancestor of `root` that is the repository's working tree root, spelled
/// as `root` spells it.
///
/// The watcher names an event by the watched directory joined with the entry
/// name, and the finder and the index match events against the workspace root
/// by prefix. Through a symlink, git reads the root back in another spelling,
/// and no event under that spelling matches. `root` itself answers when no
/// ancestor equals `workdir`.
fn repo_tree_root(root: &Path, workdir: Option<&Path>) -> PathBuf {
    root.ancestors()
        .find(|ancestor| Some(*ancestor) == workdir)
        .unwrap_or(root)
        .to_path_buf()
}

/// Where `repo`, whose working tree root is `tree`, keeps its git files.
///
/// Where `.git` in `tree` is a directory, it answers in the spelling of `tree`,
/// for the reason that [`repo_tree_root`] gives. A linked worktree and a
/// submodule have a file there, and git resolves where it points.
///
/// A bare repository has its git files in `tree` itself, where a reader opens
/// them like any other file. No diff compares with them, so none of them counts.
fn repo_git_dirs(fs: &dyn FsHost, repo: &dyn GitRepo, tree: &Path) -> GitDirs {
    let dot_git = tree.join(".git");
    let is_dir = matches!(fs.metadata(&dot_git), Ok(Some(meta)) if meta.is_dir);
    if is_dir || repo.workdir().is_none() {
        return GitDirs {
            own: dot_git.clone(),
            common: dot_git,
        };
    }

    GitDirs {
        own: repo.git_dir(),
        common: repo.common_dir(),
    }
}

/// Whether an index drain that has merged `drained` updates in `elapsed` has
/// used up its turn.
///
/// Either bound ends it. The count guards against a flood of updates too
/// cheap for the clock to notice, and the time against the handful that are
/// expensive enough that a count says nothing about what they cost.
fn index_turn_spent(drained: usize, elapsed: std::time::Duration) -> bool {
    drained >= INDEX_DRAIN_CAP || elapsed >= INDEX_DRAIN_BUDGET
}

/// Index into [`SPINNER_FRAMES`] for a spinner that has animated for `clock`
/// seconds, wrapping once per full cycle.
pub fn spinner_phase(clock: f32) -> u8 {
    ((clock / SPINNER_FRAME_SECS) as u64 % SPINNER_FRAMES.len() as u64) as u8
}

/// Poll cadence for auto-reloading buffers. While any buffer is flagged, a
/// timer at this interval wakes [`Stoat::drive_background`] so
/// [`crate::auto_reload::pump_auto_reload`] can re-read files whose
/// on-disk mtime advanced.
pub(crate) const AUTO_RELOAD_POLL: std::time::Duration = std::time::Duration::from_millis(500);

/// How long a transient status message stays visible before it self-retires.
/// [`Stoat::set_status`] stamps a deadline this far ahead and arms a timer that
/// wakes the run loop so render's `frame` can clear the expired message.
pub const STATUS_MESSAGE_TTL: std::time::Duration = std::time::Duration::from_secs(4);

/// The least wait of the tick that advances a running Cmd's elapsed seconds.
///
/// A timer can fire a hair before the second it was set for turns, and the
/// turn is then microseconds out. The floor wakes the run loop just past that
/// turn rather than again at once.
const CMD_TICK_FLOOR: std::time::Duration = std::time::Duration::from_millis(20);

/// The kind of a status message, which picks its color in the status bar.
///
/// [`Stoat::set_status`] gives every message the alert kind. The info kind
/// marks plain news, such as the text of a `Notify` step. The success kind
/// marks a command run that worked, such as a `notify` run that exits 0. A
/// theme that leaves the scope of a kind unset draws it as an alert.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MessageKind {
    #[default]
    Alert,
    Info,
    Success,
}

/// Shortest gap between two `stoat::session` snapshot lines that saves log.
///
/// A save follows every pause in the user's input, far too often for a line
/// each. One line a minute still lets a reader find what was open at any moment
/// from the nearest line.
const SESSION_SNAPSHOT_MIN_GAP: std::time::Duration = std::time::Duration::from_secs(60);

/// How long a root found in no repository waits before an event looks for one
/// again.
///
/// Nothing watches a root outside a repository. A repository that `git init`
/// makes under a running session's root therefore reaches the `git` keymap
/// predicate only through a look. The wait bounds the ancestor walk of a look
/// to one per interval while the reader types outside a repository.
///
/// The look for a working tree that left the disk waits as long, and a timer
/// starts it when no event does.
pub const REPO_RETRY: std::time::Duration = std::time::Duration::from_secs(1);

/// Shortest gap between two wheel notches that both run a keymap binding.
///
/// A trackpad flick emits a stream of per-line reports far faster than this,
/// so one flick walks a handful of jumps rather than a hundred. A deliberate
/// notch cadence runs near 150ms, so every intended gesture still lands.
pub const WHEEL_BINDING_COOLDOWN: std::time::Duration = std::time::Duration::from_millis(80);

/// Maximum index updates [`Stoat::drain_index_updates`] processes in one call.
/// Bounds the graph work per event-loop turn so a large reindex burst cannot
/// stall input. On hitting the cap the drain reschedules itself to finish the
/// remainder on the next turn.
pub const INDEX_DRAIN_CAP: usize = 512;

/// Time [`Stoat::drain_index_updates`] spends merging before it returns to the
/// event loop, about half a frame.
///
/// The count alone is no bound on cost. One update is 95 us for a cold shard
/// and tens of milliseconds for a reindex of a large file, and the update
/// channel is unbounded, so a cold build queues every shard at once and a cap
/// of five hundred never engages. One turn then merges the whole build.
///
/// Nothing queued is lost. What is left wakes the next turn through the redraw
/// notify, and the frame timer paints between the two, which is how the pty
/// drain in the same function bounds itself.
const INDEX_DRAIN_BUDGET: std::time::Duration = std::time::Duration::from_millis(8);

/// Hidden buffers that keep their full highlight state when `editor.highlight_retention`
/// is unset. Beyond this many, the least-recently-shown hidden buffers are evicted.
const DEFAULT_HIGHLIGHT_RETENTION: u32 = 64;

/// One [`Stoat::drain_index_updates`] pass slower than this warns, naming the
/// drained update count. A drain this slow blocks the event loop, the mechanism
/// behind an index-driven wedge.
const SLOW_DRAIN_THRESHOLD: std::time::Duration = std::time::Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateEffect {
    Redraw,
    Quit,
    None,
}

/// A focusable panel resolved by hit-testing a point, carrying the concrete pane
/// id under the cursor.
///
/// Distinct from [`FocusTarget`], whose `SplitPane` is a unit variant: a hit
/// names the specific pane at the point, which is not necessarily the focused
/// one, so [`Stoat::target_at`] must return the id even though `ws.focus` no
/// longer stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelHit {
    Pane(PaneId),
    Dock(DockId),
}

/// The press a repeat replays, in the shape of the entry it arrived through.
#[derive(Clone, Copy)]
pub enum PressSource {
    /// A press the terminal reported in-band.
    Terminal(MouseEvent),
    /// A press stoatty reported over the window socket.
    Window {
        window: u32,
        kind: MouseKind,
        col: u16,
        row: u16,
        mods: u8,
    },
}

/// The armed repeat of a held button.
pub struct ButtonRepeat {
    pub source: PressSource,
    /// When the next replay is due, on the scheduler clock.
    pub due: std::time::Instant,
    /// Wakes the run loop at `due`. Dropping it cancels the wake.
    pub _timer: stoat_scheduler::Task<()>,
}

/// The last left press, held so the next one can be told as the second press
/// of a double click.
pub struct Click {
    /// The Extended Window the press arrived in, `None` for the terminal's own
    /// grid, and the cell it landed on there.
    pub cell: (Option<u32>, u16, u16),
    /// When the press arrived, on the scheduler clock.
    pub at: std::time::Instant,
    /// The editor and buffer offset the press put a cursor on, or `None` when
    /// it put none.
    pub placed: Option<(EditorId, usize)>,
}

impl UpdateEffect {
    /// Combine two effects, keeping the more urgent outcome.
    ///
    /// A coalesced batch applies several messages in one loop iteration and
    /// must act on the strongest result. Quit outranks Redraw, which outranks
    /// None. The result does not depend on argument order.
    pub fn merge(self, other: UpdateEffect) -> UpdateEffect {
        match (self, other) {
            (UpdateEffect::Quit, _) | (_, UpdateEffect::Quit) => UpdateEffect::Quit,
            (UpdateEffect::Redraw, _) | (_, UpdateEffect::Redraw) => UpdateEffect::Redraw,
            _ => UpdateEffect::None,
        }
    }
}

/// Shared landing queue for detached LSP spawn tasks, one entry per server.
/// See [`Stoat::pending_lsp_host`].
type PendingLspHost = Arc<std::sync::Mutex<Vec<PendingSpawn>>>;

/// A language server whose spawn task finished, waiting for [`Stoat::update`]
/// to install it.
///
/// Carries the resolved `server` command name and the `scope` it was spawned
/// for, so the registry keys the ready host and installs it into the right
/// routing list. `result` is the ready host, or the failure string to surface
/// in the message row when the spawn or handshake failed.
pub struct PendingSpawn {
    pub server: String,
    pub scope: SpawnScope,
    pub result: Result<Arc<dyn LspHost>, String>,
}

/// Which routing list a spawning server belongs to.
///
/// A server is spawned either because a buffer's language calls for it or
/// because it serves every buffer. The install has to know which, since the two
/// land in separate registry lists and reopen different sets of documents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpawnScope {
    Language(String),
    Global,
}

/// A finished off-thread workspace restore, produced by the blocking task and
/// drained by `install_pending_workspace_restores`.
///
/// `outcome` carries the replayed buffer registry and the remaining workspace
/// state, or the read/parse error. `path` names the session file that a
/// `--continue` or picker restore read, for the log line. A workspace copy reads
/// no file, so it holds `None` there. `workspace` identifies the restore target,
/// which the install confirms is still fresh before it clobbers it.
pub struct PendingWorkspaceRestore {
    pub workspace: WorkspaceId,
    pub path: Option<PathBuf>,
    pub outcome: io::Result<(
        crate::buffer_registry::BufferRegistry,
        crate::workspace::persist::WorkspaceStateV1,
    )>,
}

/// What the command line asks a start to open, such as its files.
pub type StartOpen = Box<dyn FnOnce(&mut Stoat)>;

/// A message from the window-event socket reader task to the main loop.
///
/// The socket connection lives on a background task. Connection state and each
/// decoded [`WindowIpcEvent`] cross to the main thread as one of these, so the
/// flag and pane routing only ever mutate on the loop.
pub enum WindowIpc {
    Connected,
    Disconnected,
    Event(WindowIpcEvent),
}

/// A modal that sizes itself to its content, and so carries its own zoom level.
///
/// The zoom combo is context-relative, so a step has to land on whichever modal
/// the user is looking at rather than on a single global level. This names that
/// target. The workspace picker sizes entirely to its content and has nothing
/// to zoom, so it is absent.
///
/// Every kind here sizes its box against its own [`Stoat::modal_zoom`] entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ModalKind {
    FileFinder,
    CodeSearch,
    CommitPicker,
    Palette,
    Help,
    SymbolFinder,
    LocationPicker,
    DiagnosticsPicker,
    JumplistPicker,
    WalkthroughPicker,
    PaneFinder,
}

/// Rows one wheel notch moves a patch preview, the commit picker's or the git
/// status modal's.
///
/// More than the single row a notch moves the list, because a diff is read by
/// the screenful while a commit list is walked one commit at a time.
pub const PREVIEW_WHEEL_ROWS: usize = 3;

/// Rows a dragged separator leaves the pane below it.
///
/// A floor on the gesture rather than on the layout, which is free to render a
/// shorter preview when the modal itself is short. Dragging the separator to the
/// modal's bottom edge should leave a diff still worth looking at instead of a
/// sliver.
pub const MIN_PREVIEW_ROWS: u16 = 3;

/// The logical px of ground above and below a status row's cell row inside
/// its band.
///
/// The boards draw a status row 24 px tall over an 18 px cell row. A band
/// states its height as one cell row plus this pad on each side, so it keeps
/// the text centered at any font size.
pub const STATUS_ROW_PAD: u8 = 3;

/// The logical px of ground above and below the tab bar's cell row inside its
/// band.
///
/// The boards draw the tab bar 32 px tall over an 18 px cell row. The band
/// states its height as one cell row plus this pad on each side, as a status
/// row's band does with [`STATUS_ROW_PAD`].
pub const TAB_BAR_PAD: u8 = 7;

/// The logical px the checkout banner's box stands outside its cell row at
/// the top and the bottom.
///
/// The boards draw the banner 26 px tall over an 18 px cell row. The box
/// states its height as the cell row plus this pad on each side, so it keeps
/// its height at any font size.
pub const BANNER_PAD: u8 = 4;

/// Which way a modal's list/preview separator runs, and so which pointer
/// coordinate a drag along it reads.
#[derive(Copy, Clone)]
pub enum SeparatorAxis {
    /// A row between a list above and a preview below, as the commit picker
    /// stacks them. A drag reads the pointer's row.
    Rows,
    /// A column between a list and a preview beside it, as the finder family
    /// splits them. A drag reads the pointer's column.
    Columns,
}

impl SeparatorAxis {
    /// The pointer coordinate a drag along this axis moves.
    fn along(self, mouse: &MouseEvent) -> u16 {
        match self {
            Self::Rows => mouse.row,
            Self::Columns => mouse.column,
        }
    }

    /// The pointer coordinate the separator runs across, which a hit-test bounds
    /// so a press level with the separator but off the modal never arms.
    fn across(self, mouse: &MouseEvent) -> u16 {
        match self {
            Self::Rows => mouse.column,
            Self::Columns => mouse.row,
        }
    }
}

/// A list/preview separator: where it sits, and what a drag along it
/// redistributes.
///
/// Every split surface in the app has the same shape. The pane on one side
/// takes a share of the body, the separator takes a cell of its own, and the
/// other pane takes the rest. Only the axis and the floors differ, so
/// resolving a surface into this descriptor lets one hit-test and one clamp
/// serve them all.
///
/// The descriptor carries geometry alone. Where a drag's resulting share is
/// stored is the caller's business, which is what lets a non-modal surface
/// reuse it.
pub struct SplitSeparator {
    pub axis: SeparatorAxis,
    /// The separator's own line, in the axis's units.
    pub line: u16,
    /// How far the separator runs across the other axis.
    pub span: Range<u16>,
    /// The extent a drag redistributes, in the axis's units.
    pub body: Range<u16>,
    /// What the list keeps however far the separator is dragged toward it.
    pub min_list: u16,
    /// What the preview keeps, the counterpart floor on the other side.
    pub min_preview: u16,
}

impl SplitSeparator {
    /// Whether `mouse` presses the separator itself rather than a pane beside it.
    pub fn hit(&self, mouse: &MouseEvent) -> bool {
        self.axis.along(mouse) == self.line && self.span.contains(&self.axis.across(mouse))
    }

    /// The list's share of the body once the separator lands at `mouse`, in
    /// [`SHARE_SCALE`](crate::picker::SHARE_SCALE) units, or `None` when
    /// the body is too narrow to hold both floors and so has no split.
    ///
    /// Clamping happens in the axis's own units rather than in shares, because a
    /// share that round-trips through the layout's truncating division lands
    /// the separator a cell short of the pointer. The extent is clamped to leave
    /// both panes their floor, and the share is rounded up so the layout
    /// recovers exactly that extent on a body under 10,000 cells.
    pub fn share_at(&self, mouse: &MouseEvent) -> Option<u16> {
        let extent = self.body.end.saturating_sub(self.body.start);
        let widest_list = extent.saturating_sub(self.min_preview + 1);
        if widest_list < self.min_list {
            return None;
        }

        let list = self
            .axis
            .along(mouse)
            .saturating_sub(self.body.start)
            .clamp(self.min_list, widest_list);

        let share = (u32::from(list) * crate::picker::SHARE_SCALE).div_ceil(u32::from(extent));
        Some(u16::try_from(share).unwrap_or(u16::MAX))
    }
}

/// Furthest a modal may be zoomed out, in steps of a tenth of the screen.
///
/// Shallower than the grow limit because a modal shrinks toward a minimum size
/// it reaches quickly, while growing has most of the screen to cross.
pub const MODAL_ZOOM_MIN: i8 = -4;

/// Furthest a modal may be zoomed in, in steps of a tenth of the screen. Enough
/// to reach the screen edge from any starting size.
pub const MODAL_ZOOM_MAX: i8 = 8;

/// Furthest the diff view's soften may be turned down. Lands the scale on zero,
/// which disables softening outright and restores the paint from before it.
pub const DIFF_SOFTEN_MIN: i8 = -2;

/// Furthest the soften turns up, landing the context blend on [`SOFTEN_CAP`].
///
/// The largest level that still moves a context row. One step further scales
/// past the cap, where the trim takes the excess back and the row paints
/// exactly as it did a step earlier.
pub const DIFF_SOFTEN_MAX: i8 = 3;

/// Zoom steps the user has applied to `kind`, zero for a kind they never zoomed.
///
/// Free rather than a [`Stoat`] method because the render dispatch reads this
/// while already holding a mutable borrow of the open modal. The two are
/// disjoint fields, which the borrow checker only sees through direct field
/// access.
pub fn modal_zoom_steps(zooms: &std::collections::BTreeMap<ModalKind, i8>, kind: ModalKind) -> i8 {
    zooms.get(&kind).copied().unwrap_or(0)
}

/// Share of its body `kind`'s list pane takes, in
/// [`SHARE_SCALE`](crate::picker::SHARE_SCALE) units.
///
/// A kind whose separator the user never dragged reads the layout family's own
/// default. Free rather than a [`Stoat`] method for the same reason
/// [`modal_zoom_steps`] is.
pub fn modal_split_share(
    splits: &std::collections::BTreeMap<ModalKind, u16>,
    kind: ModalKind,
) -> u16 {
    splits
        .get(&kind)
        .copied()
        .unwrap_or(crate::picker::DEFAULT_LIST_SHARE)
}

/// One key press's keymap lookup, derived on demand.
///
/// The outer `Option` is whether the lookup has run, the inner one its answer,
/// so a press that matched no binding is still only looked up once.
///
/// A press mutates the app as it falls through the readers, and every one of
/// those mutations is outside what a keymap predicate reads, which is what lets
/// the derivation happen at whichever reader gets there first rather than up
/// front. See [`Stoat::handle_key`], where that is spelled out against the
/// readers themselves.
#[derive(Default)]
pub struct KeymapLookup(Option<Option<BoundActions>>);

/// The actions a key press's binding names, with the digit a counted binding
/// captured out of the key itself.
type BoundActions = (Arc<[ResolvedAction]>, Option<f64>);

/// One cursor's part of an edit that differs per cursor.
struct CursorEdit {
    /// The selection this edit belongs to, which is how it finds its cursor
    /// again once the whole batch has moved every offset.
    id: usize,
    /// The bytes `text` replaces. Empty for an ordinary insertion, and wider
    /// for one that takes something out on its way in.
    range: Range<usize>,
    text: String,
    /// Bytes past `range.start` the cursor lands on once the edit is written.
    /// The text's own length for an ordinary insertion, shorter for a cursor
    /// landing inside what it wrote, longer for one stepping over text it left
    /// alone.
    caret: usize,
}

/// One selection under a delete at every cursor, in offsets that map through
/// the deletions together.
#[derive(Clone, Copy)]
struct CursorDelete {
    id: usize,
    start: usize,
    /// Where the cursor's own cell starts. It is the last cell of a forward
    /// selection, whose text ahead of the cursor is `start..cursor`.
    cursor: usize,
    end: usize,
    reversed: bool,
}

impl CursorDelete {
    /// True when a delete took the cursor's cell, or when the cursor stands at
    /// the rope end and had none.
    fn lost_cell(&self) -> bool {
        self.cursor == self.end
    }
}

/// Where the user is, compared before and after a call to log a move.
///
/// See also:
/// - [`Stoat::log_focus_change`] for the compare and the line it logs.
#[derive(PartialEq, Eq)]
pub struct FocusSnapshot {
    workspace: WorkspaceId,
    tab: usize,
    /// The focused split pane's [`Pane::index`](crate::pane::Pane::index).
    pane: u32,
    /// The dock with focus. A dock takes focus without a change to the split
    /// pane's focus, so `pane` alone misses a move into a dock.
    dock: Option<DockId>,
    buffer: Option<BufferId>,
    mode: String,
}

/// A `stoat api watch` connection that follows what one session shows.
///
/// [`Stoat::notify_view_watchers`] sends the session's `focus` and `selection`
/// reports to `tx` each time they differ from `last`, the view the watcher got
/// last.
pub struct ViewWatcher {
    pub uid: WorkspaceUid,
    /// The connection that asked, which an [`AgentControl::ClientGone`] names
    /// when it ends.
    pub client: u64,
    pub tx: UnboundedSender<Value>,
    pub last: Value,
}

pub struct Stoat {
    /// The surface of the window whose layout the active workspace has seated.
    pub surface: Surface,
    /// The registry of the process's windows, in Window order.
    ///
    /// The seated window's surface lives in [`Self::surface`], and every other
    /// window's lives in its entry here.
    pub windows: Windows,
    /// Where the start's reopen of the remembered windows stands, and the
    /// windows file the registry belongs in once it ran.
    ///
    /// Born [`WindowMemory::Off`], so a process that never calls
    /// [`Self::load_windows_state`] neither reopens windows nor writes the file.
    pub window_memory: WindowMemory,
    /// Fallback mode store, read and written only when the focused target has
    /// no mode of its own -- no focused editor, run, or terminal pane, and no
    /// open input modal. The live mode for those targets lives on the target
    /// itself; [`Self::focused_mode`] resolves which store applies.
    fallback_mode: String,
    /// What [`Self::focused_mode`] answered when [`Self::refresh_frame_mode`]
    /// last ran, held so a frame can read the mode as a field.
    ///
    /// [`Self::focused_mode`] borrows the whole app, which a paint holding the
    /// active workspace mutably cannot do. Rewritten only when the mode string
    /// actually differs, so the steady frame reads it without copying it.
    ///
    /// A paint settles it for the window it paints. Every window is painted
    /// before any window emits, so an emit settles it again for the window it
    /// runs in.
    pub frame_mode: String,
    /// Config-defined session variables set by `SetVar`. Session-local and never
    /// persisted. The keymap reads them after its built-in predicate fields.
    pub user_vars: std::collections::HashMap<String, StateValue>,
    pub executor: Executor,
    pub keymap: Keymap,
    /// The user commands that the config declares, rebuilt with the keymap on
    /// each load. The palette runs them as it runs a built-in command.
    pub commands: Arc<crate::user_command::CommandSet>,
    pub settings: Settings,
    /// The CLI and environment overrides that layered over the config at
    /// startup, retained so a mid-session config reload can re-apply them. A
    /// flag passed on the command line outranks the file both times.
    pub(crate) cli_settings: Settings,
    pub theme: Arc<crate::theme::Theme>,
    /// Every theme the session can switch to, the active one among them,
    /// retained so [`ActionKind::SetTheme`] can re-resolve a different theme at
    /// runtime without reparsing the config.
    pub theme_pool: ThemePool,
    /// The VSCode themes read at startup, both built-in and from the user's
    /// theme directory, held as their unconverted JSON. Retained so a config
    /// reload rebuilds the same pool without re-reading the theme files, and so
    /// a theme converted before the reload stays converted after it.
    pub imported_themes: Vec<Arc<VscodeSource>>,
    /// How far the user has zoomed each modal past the size its content asks
    /// for, in steps of a tenth of the screen. An absent kind sits at zero.
    ///
    /// Steps live here rather than on the modal state itself so a level outlives
    /// the modal it belongs to. Reopening the file finder brings back the size
    /// the user last chose for it. They are session-scoped and deliberately not
    /// persisted, because a zoom is a reaction to what is on screen right now.
    /// Every entry sits within [`MODAL_ZOOM_MIN`]`..=`[`MODAL_ZOOM_MAX`], and
    /// usually within the narrower band that moves the box at the terminal's
    /// current size, which `handle_zoom_step` enforces as the only
    /// writer. An entry can still sit outside that band after the terminal
    /// shrinks, since nothing rewrites the ledger on resize.
    pub modal_zoom: std::collections::BTreeMap<ModalKind, i8>,
    /// Steps the user has applied to how far the diff view recedes unchanged
    /// syntax behind changed content, scaling the shipped fractions per
    /// render's `diff_soften_scale`.
    ///
    /// A higher level recedes further, which is less unchanged code on screen,
    /// so the shrink half of the zoom combo raises it and the grow half lowers
    /// it. `handle_zoom_step` is the only writer.
    ///
    /// Session-scoped and deliberately not persisted, for [`Self::modal_zoom`]'s
    /// reason: the level answers what is on screen right now. One level for the
    /// whole session rather than one per editor, because how hard to recede is
    /// a reading preference rather than a property of any one file.
    pub diff_soften: i8,
    /// Whether the diff view paints syntax color, in both of its columns.
    ///
    /// The diff view marks a change by contrast: the chars around it recede and
    /// a prose change bolds. Syntax color competes with that, since a row
    /// carries several colors before the diff says anything. Turning it off
    /// leaves the soften and the bold as the only cues on screen.
    ///
    /// Scoped to the diff view alone. [`stoat_action::ToggleSyntaxHighlight`]
    /// keeps its own session-wide meaning, and this cannot color a plain pane
    /// that toggle left plain.
    ///
    /// Session-scoped and deliberately not persisted, for [`Self::diff_soften`]'s
    /// reason: it answers what is on screen right now.
    pub diff_syntax: bool,
    /// Whether the diff view bolds every change span, in both of its columns.
    ///
    /// Off, only a prose replacement bolds, because there the receding alone
    /// does not show which char changed. On, every span of any kind bolds on
    /// any theme, so weight marks each change as the receding does.
    ///
    /// [`stoat_action::DiffBold`] is the only writer, and it answers only on a
    /// diff surface.
    ///
    /// Session-scoped and deliberately not persisted, for the same reason as
    /// [`Self::diff_soften`]. It answers what is on screen right now.
    pub diff_bold: bool,
    /// Whether the diff view underlines every change span, in both of its
    /// columns.
    ///
    /// Off, a span underlines only on a theme that does not blend, since such a
    /// theme has no receding to lead against, and where it marks a changed part
    /// of unstructured text, such as a string or a comment. On, every theme
    /// underlines every span, so a change stays marked when its color does not
    /// stand out.
    ///
    /// [`stoat_action::DiffUnderline`] is the only writer, and it answers only
    /// on a diff surface.
    ///
    /// Session-scoped and deliberately not persisted, for the same reason as
    /// [`Self::diff_soften`]. It answers what is on screen right now.
    pub diff_underline: bool,
    /// The view the git status panel opens on, the changes stack or the
    /// selected file alone.
    ///
    /// [`stoat_action::GitStatusView`] is the only writer, and it answers only
    /// while the panel is open.
    ///
    /// Session-scoped and deliberately not persisted, for the same reason as
    /// [`Self::diff_soften`].
    pub git_status_view: StatusView,
    /// Share of its body each modal's list pane takes, in
    /// [`crate::picker::SHARE_SCALE`] units, for the kinds whose
    /// list/preview separator the user has dragged. An absent kind sits at
    /// [`crate::picker::DEFAULT_LIST_SHARE`], except the File Finder,
    /// whose list then fits its labels.
    ///
    /// Stored per kind and session-scoped for [`Self::modal_zoom`]'s reasons. A
    /// share the user chose outlives the modal it was chosen in, so reopening
    /// that modal restores the split. The File Finder's share is the exception.
    /// It holds until the finder closes, so the next open fits the list to its
    /// labels again. No share is persisted, because the choice answers what is
    /// on screen right now.
    pub modal_split: std::collections::BTreeMap<ModalKind, u16>,
    /// Share of its body the commits screen's list pane takes, in
    /// [`crate::picker::SHARE_SCALE`] units, once the reader has
    /// dragged the list/detail separator.
    ///
    /// `None` until the first drag, which leaves the width to the renderer's
    /// own formula. Session-scoped for [`Self::modal_split`]'s reasons: a
    /// share the reader chose outlives the screen it was chosen on, and it is
    /// never persisted, because the choice answers what is on screen now.
    pub commits_split: Option<u16>,
    pub command_palette: Option<CommandPalette>,
    /// The palette while a config command of its own submit starts, taken out
    /// of [`Self::command_palette`] for the start.
    ///
    /// A start that shows its Cmd as the Run Block puts the palette back, and
    /// the submit closes a palette that is still held when the start ends.
    pub palette_held: Option<CommandPalette>,
    pub help: Option<Help>,
    pub file_finder: Option<FileFinder>,
    /// The workspace file list the last finder close left behind, so reopening
    /// does not re-walk a tree that has not changed.
    ///
    /// A full ignore-aware walk is seconds of visibly repopulating rows on a
    /// large repo, and the overwhelmingly common case is a finder reopened over
    /// an unchanged tree. Open moves the list out and close moves it back, so
    /// the seed costs nothing to hand over. `None` whenever no finder has closed
    /// yet, or the list was seeded into one that is open right now.
    ///
    /// File events keep the list true to the disk, so a finder over a root that
    /// raises none leaves `None` too. [`Self::root_is_watched`] tells the two
    /// kinds of root apart. A list can outlive that, so each reader asks
    /// [`Self::finder_list_stands`].
    ///
    /// A finder that closes before its walk ends also leaves `None`, because no
    /// event adds the files that the walk had yet to find. So does one whose walk
    /// has no stamp from [`Self::walk_epoch`], unless the index build filed its
    /// list meanwhile.
    pub finder_path_cache: Option<FinderPathCache>,
    /// Counts the changes that would make a cached workspace file list wrong.
    ///
    /// Bumped by [`debounce::drain_fs_watch_events`] for anything that moves the set
    /// of paths a walk would yield, meaning a create, a delete, a rename, or a
    /// `.gitignore` write under the root. Plain content edits leave it alone,
    /// since they change what a file holds and not whether it is listed.
    ///
    /// A `:cd` bumps it as well, since the workspace hears nothing of the root
    /// it leaves until it is back there.
    pub finder_path_epoch: u64,
    /// Open document-symbol finder modal, or `None`. Fed by
    /// `pump_lsp_symbol_picker` and refiltered on the
    /// render path.
    pub symbol_finder: Option<SymbolFinder>,
    pub workspace_picker: Option<WorkspacePicker>,
    /// The git status panel, or `None` while it is closed.
    pub git_status: Option<GitStatusPanel>,
    /// The Glance of a Job, or `None` while it is closed.
    pub job_glance: Option<crate::jobs::Glance>,
    /// The Job List, or `None` while it is closed.
    pub job_list: Option<crate::job_list::JobList>,
    /// Whether a `Ctrl-Enter` submit of the palette is in dispatch, so the Cmd
    /// that it starts goes to the Job Tray, as [`crate::jobs::claim_for_jobs`]
    /// claims it.
    pub job_submit: bool,
    /// The Commit Preview, or `None` while it is closed.
    pub commit_preview: Option<CommitPreview>,
    /// The confirm that asks before a blame checkout stashes the working
    /// tree's changes, or `None` while it is closed.
    pub checkout_confirm: Option<CheckoutConfirm>,
    /// The confirm that asks before the catalog panel's `d` drops a table or a
    /// view from its database, or `None` while it is closed.
    pub table_drop: Option<TableDrop>,
    /// Confirmation modal shown when [`stoat_action::QuitAll`] fires
    /// with at least one dirty buffer in any workspace. `Some` while
    /// the user is being prompted to discard or cancel; cleared on
    /// cancel and stays `Some` on confirm (the app exits anyway).
    pub quit_all_confirm: Option<QuitAllConfirm>,
    /// Modal listing the focused editor's jumplist entries; opened by
    /// [`stoat_action::OpenJumplistPicker`] and dismissed on jump or
    /// cancel.
    pub jumplist_picker: Option<crate::jumplist_picker::JumplistPicker>,
    /// Modal listing the workspace's stored walkthroughs, opened by
    /// [`stoat_action::OpenWalkthroughPicker`] and dismissed when a tour plays or
    /// on cancel.
    pub walkthrough_picker: Option<crate::walkthrough_picker::WalkthroughPicker>,
    /// The list of the workspace's saved queries. [`stoat_action::OpenQueryFinder`]
    /// opens it, and a pick or a cancel closes it.
    pub query_finder: Option<QueryFinder>,
    /// The modal that lists every view the workspace holds.
    /// [`stoat_action::OpenPaneFinder`] opens it, and a pick or a cancel
    /// closes it.
    pub pane_finder: Option<crate::pane_finder::PaneFinder>,
    /// Active diagnostics picker modal (`space l d`). `Some` while
    /// the modal is open; cleared on Esc, on selection (after
    /// jumping the focused editor's cursor), and on Ctrl-C.
    pub diagnostics_picker: Option<crate::diagnostics_picker::DiagnosticsPicker>,
    /// Active commit picker modal, opened by `:git review` to choose the
    /// commit a review walk starts from. `Some` while the modal is open;
    /// cleared on Esc, on selection, and on Ctrl-C.
    pub commit_picker: Option<crate::commit_picker::CommitPicker>,
    /// Active multi-location goto picker modal. `Some` while a goto
    /// request that resolved to two or more locations is awaiting the
    /// user's choice. Cleared on Esc (restoring the prior mode), on
    /// selection (after jumping), and on Ctrl-C.
    pub location_picker: Option<crate::location_picker::LocationPicker>,
    /// Name of the action that most recently opened a picker
    /// successfully. Used by `OpenLastPicker` (`space '`) to
    /// re-fire the same action and rebuild the picker fresh.
    /// Only set when an opening dispatch returned `Redraw`;
    /// no-op opens do not overwrite the prior recall target.
    pub last_picker_action: Option<&'static str>,
    pub code_search: Option<crate::code_search::CodeSearchFinder>,
    /// Active input modal for typing the regex passed to
    /// [`stoat_action::SplitSelection`]. `Some` while the user
    /// composes the pattern; cleared on submit or cancel.
    pub split_selection_input: Option<SplitSelectionInputState>,
    /// Active input modal for typing the keep- / remove-selections
    /// regex. `Some` while the user composes the pattern; cleared
    /// on submit or cancel.
    pub filter_selections_input: Option<FilterSelectionsInputState>,
    /// Active macro recording. `Some` between two `Q` presses;
    /// every key dispatched in the meantime is appended via
    /// `capture`.
    pub macro_recording: Option<MacroRecording>,
    /// How many times the armed replay chord runs its macro, `None` while no
    /// chord is armed.
    ///
    /// [`stoat_action::ReplayMacro`] arms it, and the next char keypress in
    /// normal/select mode names a register and replays the stored macro that
    /// many times. A non-char keypress disarms it instead.
    ///
    /// The count rides here rather than in [`Self::pending_count`] because the
    /// dispatch that arms the chord clears that one before the register char
    /// arrives, and a count typed for the replay belongs to the whole macro
    /// rather than to whichever key the macro happens to start with.
    pub pending_macro_replay: Option<u32>,
    /// Active input modal for typing a shell command. `Some` while
    /// the user composes the command; cleared on submit or cancel.
    pub shell_input: Option<ShellInputState>,
    /// Subprocess executor used by the shell-integration actions.
    /// Tests install [`crate::host::FakeShell`].
    pub shell_host: Arc<dyn crate::host::ShellHost>,
    /// Opens owned agent (Claude) PTY sessions. Production wires
    /// [`crate::host::LocalTerminalHost`]. Tests can install
    /// [`crate::host::FakeTerminalHost`].
    pub terminal_host: Arc<dyn crate::host::TerminalHost>,
    /// When true, [`Self::save_workspace`] and the startup load path become
    /// no-ops. Set by the test harness so test runs can't read or write the
    /// real `$XDG_STATE_HOME/stoat/workspaces/` directory.
    pub persistence_disabled: bool,
    pub language_registry: Arc<LanguageRegistry>,
    pub syntax_styles: SyntaxStyles,
    pub workspaces: SlotMap<WorkspaceId, Workspace>,
    pub active_workspace: WorkspaceId,
    /// The hidden workspace that owns every Global Pane, created by
    /// [`Self::ensure_global_holder`].
    pub global_holder: Option<WorkspaceId>,
    /// The shown session while [`Self::in_global`] runs with the holder as the
    /// active workspace, and `None` outside it.
    pub global_scope: Option<WorkspaceId>,
    /// Whether a Global Pane of the focused window holds the process's one
    /// focus.
    ///
    /// See also:
    /// - [`Self::pane_focus_here`] for which paint pass marks a pane focused.
    pub global_focus: bool,
    /// Actions an input bound inside [`Self::in_global`], waiting to run in the
    /// shown session once the holder scope ends.
    ///
    /// A session action must not run with the holder as the active workspace.
    /// Only an action whose subject is the Global Pane's own view runs inside
    /// the scope.
    pub global_deferred: Vec<Box<dyn Action>>,
    /// Where a terminal that moved between workspaces is now, keyed by the
    /// workspace and id its reader task reports with.
    ///
    /// See also:
    /// - [`Self::move_term`], which records each move here.
    /// - [`Self::term_route`] to resolve a reader's report.
    pub term_routes: std::collections::HashMap<(WorkspaceId, TermId), (WorkspaceId, TermId)>,
    /// Whether restored Global Panes hold terminals that still need a shell.
    ///
    /// See also:
    /// - [`Self::restore_global`], which sets it.
    pub global_respawn_pending: bool,
    /// App-level badge tray for cross-workspace notifications. Badges here
    /// render regardless of which workspace is active, complementing each
    /// workspace's own [`Workspace::badges`]. The tray the badge lives in
    /// is the source of truth for its scope.
    pub badges: BadgeTray,
    pub pty_tx: Sender<PtyNotification>,
    pub pty_rx: Receiver<PtyNotification>,
    /// Hook events from the per-session agent IPC servers. Each
    /// [`crate::agent_ipc::serve_agent_hooks`] task holds a clone of the
    /// sender; [`Self::run`] drains the receiver and applies events to the
    /// owning workspace's [`AgentStatus`] off the paint path.
    pub(crate) agent_event_tx: Sender<AgentEvent>,
    pub agent_event_rx: Receiver<AgentEvent>,
    /// Control requests from the per-session agent IPC servers that expect a
    /// reply, kept separate from [`Self::agent_event_tx`] because each carries a
    /// oneshot the event loop fires on completion. [`Self::run`] drains the
    /// receiver and routes each to [`Self::handle_agent_control`].
    pub(crate) agent_control_tx: Sender<AgentControl>,
    pub agent_control_rx: Receiver<AgentControl>,
    /// Window focus, resize, and close events forwarded by the reader task that
    /// connects to stoatty's `STOATTY_WINDOW_SOCKET`. Drained each tick into
    /// [`Self::handle_window_ipc`].
    window_ipc_tx: UnboundedSender<WindowIpc>,
    pub window_ipc_rx: UnboundedReceiver<WindowIpc>,
    /// The UI thread's reports of whether a stoatty answered the ident handshake,
    /// drained into the run loop's `handle_stoatty_present`.
    ///
    /// Unlike the side channels above, whose senders this struct holds, the
    /// sender lives on the UI thread and so goes away when that thread exits.
    /// [`Self::run`] matches `Some` on this arm rather than testing for a closed
    /// channel, which parks the arm once it closes instead of waking the loop on
    /// every poll. Born closed, since a process with no UI thread never reports.
    pub stoatty_rx: UnboundedReceiver<Option<StoattyPeer>>,
    /// A client attached to this session, so the terminal on fd 0 is a new one
    /// that holds nothing this process sent. Born closed like [`Self::stoatty_rx`],
    /// since a run with no attach server never reports.
    pub attached_rx: UnboundedReceiver<()>,
    /// Whether the UI thread has answered the startup ident handshake, either
    /// way. Distinct from [`Self::stoatty`], which says a stoatty answered:
    /// a plain terminal reports too, and a reconnect waits on the report
    /// rather than on the protocol.
    pub terminal_reported: bool,
    /// Whether an active workspace carries a remote target that has not been
    /// reconnected to yet. Set when a restore or a switch makes such a
    /// workspace active, cleared by the ssh session's `reconnect_when_ready` once
    /// the terminal report lets the handoff run.
    pub remote_pending: bool,
    /// Carries [`Surface::cell_pixels`] from the ui thread, which owns the tty this
    /// is read from.
    pub cell_pixels_rx: UnboundedReceiver<Option<(u16, u16)>>,
    /// Whether stoatty's window socket is connected.
    ///
    /// Extended Windows and the pointer reports of pools both come back over
    /// that socket, so neither is asked for without it.
    pub window_ipc_connected: bool,
    /// Whether the zoom combo is currently claimed from the hosting terminal.
    ///
    /// The claim needs both a stoatty and a window socket reaching this process,
    /// which arrive independently and in either order, so this keeps whichever
    /// lands second from claiming twice and the release from going out unclaimed.
    pub zoom_claimed: bool,
    /// Wake-up signal for [`Self::run`]'s `tokio::select!`. Background
    /// tasks call `notify_one()` to kick the loop into a fresh
    /// `UpdateEffect::Redraw` once their result is ready, so the user
    /// does not have to type a key to see asynchronous output land
    /// (e.g. the file finder's workspace walk completing on the
    /// blocking pool). Multiple notifications collapse into one
    /// pending wake-up.
    pub redraw_notify: Arc<tokio::sync::Notify>,
    /// The same wake-up for a task whose result is not on screen.
    ///
    /// [`Self::run`] drains the debounce channels on it and paints only when
    /// that drain reports something visible moved. A workspace autosave is the
    /// case in point. Its throttle expiring has a file to write and a grid that
    /// did not change, so waking through [`Self::redraw_notify`] repaints every
    /// pane and re-emits every decoration stream for nothing.
    pub drain_notify: Arc<tokio::sync::Notify>,
    /// The wake-up for a finished syntax parse.
    ///
    /// [`Self::run`] installs the landed tokens on it and paints only when they
    /// restyle what a pane or a minimap strip shows. A keystroke inside a
    /// comment parses to the tokens already on screen, and a wake through
    /// [`Self::redraw_notify`] repaints every pane on the buffer for nothing.
    pub parse_notify: Arc<tokio::sync::Notify>,
    /// Notified once to make [`Self::run`] quit at the next loop turn,
    /// regardless of editor state. The `--timeout` self-driver uses it to
    /// auto-close a scripted session after a fixed delay. A notification
    /// fired before the loop first polls it is retained, so the quit is not
    /// lost in a race with the timer.
    pub shutdown_notify: Arc<tokio::sync::Notify>,
    /// Main-thread latency metrics, recorded around the run loop's per-frame
    /// steps. Only present under the `perf` feature.
    #[cfg(feature = "perf")]
    pub perf: crate::perf::PerfStats,
    /// A cross-file changed-file hop scanning off the UI thread, applied by
    /// `pump_changed_file_jump` when it lands.
    pub pending_changed_file_jump: Option<PendingChangedFileJump>,
    /// The conflicted files an open reads and aligns off the UI thread, applied
    /// by `pump_conflict_file` when they land.
    ///
    /// An open discovers the repository and lists its conflicts, which loads
    /// the whole index. Each file then reads its three stages, and its
    /// alignment runs two structural diffs against the ancestor.
    pub pending_conflict_file: Option<PendingConflictFile>,
    /// The git writes the loop started, run one at a time in press order.
    ///
    /// Two writes on the pool race, so every write the loop starts waits here
    /// for the one before it to land. See [`git_jobs`].
    pub git_jobs: GitJobs,
    /// A diff-filtered call-graph hop whose working-tree scan runs off the UI
    /// thread, applied by [`crate::code_index::nav::pump_diff_nav_jump`] when it
    /// lands.
    pub pending_diff_nav_jump: Option<crate::code_index::nav::PendingDiffNavJump>,
    /// In-flight code-search scan streaming match batches from the blocking pool.
    pub pending_code_search: Option<crate::code_search::PendingCodeSearch>,
    /// Timer that forwards the latest code-search query on
    /// [`Self::code_search_query_tx`] after [`debounce::CODE_SEARCH_DEBOUNCE`]. A new
    /// keystroke drops it, cancelling the pending scan trigger.
    pub(crate) code_search_debounce: Option<stoat_scheduler::Task<()>>,
    pub(crate) code_search_query_tx: Sender<String>,
    pub(crate) code_search_query_rx: Receiver<String>,
    /// An in-flight background diff-cache warm pass, drained by
    /// [`crate::diff_warm::install_finished`] in [`Self::drive_background`].
    pub pending_diff_warm: Option<crate::diff_warm::PendingDiffWarm>,
    /// Session-wide toggle for tree-sitter syntax coloring, applied to every
    /// editor at paint time. Not a [`crate::config::Settings`] field:
    /// persistence can come later. Defaults to on.
    pub syntax_highlight: bool,
    /// Runtime override for the minimap strip's visibility, set by
    /// `ToggleMinimap`. `None` follows the `editor.minimap` setting; `Some`
    /// wins for the session. Not persisted.
    pub minimap_override: Option<bool>,
    /// Session-only override of the `ui.tab_bar` setting, set by `:tabs`.
    /// `None` leaves the configured mode in force.
    pub tab_bar_override: Option<TabBarMode>,
    /// Session-only override of the `ui.inactive_dim` setting, set by
    /// `:pane-fade`. `None` leaves the configured fade in force.
    pub pane_fade_override: Option<bool>,
    /// Session-only override of the `editor.line_numbers` setting, set by
    /// `:relative-numbers`. `None` leaves the configured mode in force.
    pub line_numbers_override: Option<LineNumbers>,
    /// Whether the terminal window holds OS focus, as its focus reports last
    /// said.
    ///
    /// True at startup, because a terminal sends no report when the reports
    /// turn on, and the first report corrects it. [`Self::painted_inactive_dim`]
    /// reads it.
    pub window_focused: bool,
    /// Whether the detailed LSP status popout is pinned open, toggled by
    /// `ToggleLspStatus`. Off by default. A runtime session flag, not persisted.
    pub lsp_status_pinned: bool,
    /// Whether the keybinding hints overlay is force-shown in a primary mode,
    /// toggled by `ToggleKeyHints`, off by default. A runtime session flag like
    /// [`Self::syntax_highlight`], not persisted. Contexts that already
    /// auto-show the overlay are unaffected.
    pub key_hints_visible: bool,
    /// Whether the reader hid the hints box that a screen keeps up, toggled by
    /// `ToggleKeyHints` over such a screen, off by default and not persisted.
    ///
    /// The conflict screen and the diff view keep their box up through every
    /// key, so [`Self::key_hints_visible`] has nothing to show there, and the
    /// toggle flips this flag instead. It holds across screens, so the next
    /// screen that keeps a box up opens with its box hidden too.
    pub screen_hints_hidden: bool,
    /// Grouped hint rows cached for the current keymap-state hash, letting an
    /// unchanged frame skip the full keybinding walk and regrouping.
    pub hints_cache: Option<crate::key_hints::HintsCache>,
    /// Whether LSP inlay hints are requested and rendered for the focused
    /// editor. Toggled by `ToggleInlayHints`, off by default. Not persisted.
    pub inlay_hints_enabled: bool,
    /// In-flight viewport inlay-hint request, armed by
    /// `inlay_hints_trigger` behind a debounce and
    /// applied by `pump_lsp_inlay_hints`.
    pub pending_inlay_hint_request: Pending<Option<InlayHintResponse>>,
    /// `(editor, buffer, version, first row, last row)` the inlay-hint trigger
    /// last requested for, so an unchanged tick does not re-request.
    pub last_inlay_hint_key: Option<(EditorId, BufferId, u64, u32, u32)>,
    /// In-flight document-highlight request, armed by
    /// [`crate::lsp::document_highlight::document_highlight_trigger`] behind a
    /// debounce and applied by
    /// [`crate::lsp::document_highlight::pump_lsp_document_highlight`].
    pub(crate) pending_document_highlight_request:
        Pending<Option<crate::lsp::document_highlight::DocumentHighlightResponse>>,
    /// `(editor, buffer, version, cursor offset)` the document-highlight trigger
    /// last requested for, so an unchanged tick does not re-request.
    pub(crate) last_document_highlight_key: Option<(EditorId, BufferId, u64, usize)>,
    /// `(editor, buffer, version, cursor offset)` at the document-highlight
    /// trigger's last run, with or without a request, so a frame can tell that
    /// the cursor or the focus has moved since.
    pub(crate) seen_document_highlight_key: Option<(EditorId, BufferId, u64, usize)>,
    /// The timer that opens the Blame Card once the cursor rests on a line of a
    /// blamed pane, armed by `sync_card` and polled by
    /// `pump_rest`.
    pub blame_rest: Pending<RestKey>,
    /// The rest key the Blame Card timer last started for, so an event that
    /// keeps the key keeps the timer.
    pub last_blame_rest: Option<RestKey>,
    /// The read of a blamed file at its commit's parent, which `BlameParent`
    /// arms and `pump_blame_parent` polls.
    pub pending_blame_parent: Pending<ParentLanding>,
    /// Last diagnostic `result_id` per buffer and server name, sent to that
    /// server as `previous_result_id` on the next pull so it may answer
    /// Unchanged.
    pub pull_diagnostic_result_ids: std::collections::HashMap<(BufferId, String), String>,
    /// In-flight pull-diagnostic requests per buffer and server name, armed by
    /// [`crate::lsp::pull_diagnostics::pull_diagnostics_trigger`] behind a
    /// debounce and applied by
    /// [`crate::lsp::pull_diagnostics::pump_lsp_pull_diagnostics`].
    pub pending_pull_diagnostics: std::collections::HashMap<
        (BufferId, String),
        stoat_scheduler::Task<Option<crate::lsp::pull_diagnostics::PullDiagnosticsOutcome>>,
    >,
    /// Buffer version and generation of [`Self::lsp_registry`] the
    /// pull-diagnostic trigger last requested for, per buffer, so an unchanged
    /// tick does not re-request.
    pub last_pull_diagnostic_key: std::collections::HashMap<BufferId, (u64, u64)>,
    /// In-flight semantic-token request for the focused editor, armed by
    /// [`crate::lsp::semantic_tokens::semantic_tokens_trigger`] behind a
    /// debounce and applied by
    /// [`crate::lsp::semantic_tokens::pump_lsp_semantic_tokens`].
    pub pending_semantic_tokens:
        Pending<Option<crate::lsp::semantic_tokens::SemanticTokensOutcome>>,
    /// `(buffer, version)` the semantic-token trigger last requested for, so an
    /// unchanged tick does not re-request.
    pub last_semantic_tokens_key: Option<(BufferId, u64)>,
    /// In-flight folding-range request for the focused editor, armed by
    /// [`crate::lsp::folding::folding_ranges_trigger`] behind a debounce and
    /// applied by [`crate::lsp::folding::pump_lsp_folding_ranges`].
    pub(crate) pending_folding_ranges: Pending<Option<crate::lsp::folding::FoldingRangesOutcome>>,
    /// `(editor, buffer, version)` the folding-range trigger last requested for,
    /// so an unchanged tick does not re-request.
    pub(crate) last_folding_range_key: Option<(EditorId, BufferId, u64)>,
    pub render_tick: u64,
    /// The completion popup's geometry for the frame being painted, so the
    /// paint and the pool emit compute it once between them. Stamped with the
    /// [`Self::render_tick`] it was built for, which is what makes a memo left
    /// by an earlier frame recognizable. Transient render state, not persisted.
    pub completion_layout: Option<crate::completion::CompletionLayoutMemo>,
    /// Transient one-line message painted in a reserved bottom row,
    /// such as a failed-save error. Set through [`Self::set_status`],
    /// which stamps [`Self::pending_message_deadline`]. The message
    /// stays visible until that deadline passes or a newer message
    /// replaces it, and input no longer clears it.
    pub pending_message: Option<String>,
    /// The kind of [`Self::pending_message`], which picks its color.
    /// [`Self::set_status`] sets [`MessageKind::Alert`], and
    /// [`Self::notify`] sets the kind it takes.
    pub pending_message_kind: MessageKind,
    /// When the current [`Self::pending_message`] expires, on the
    /// scheduler clock. Render's `frame` clears the message
    /// once [`Executor::now`] reaches this.
    pub pending_message_deadline: Option<std::time::Instant>,
    /// The timer task that wakes the run loop at the deadline so an
    /// idle screen retires the message without waiting for input.
    /// Replacing it cancels the prior timer.
    pub pending_message_expiry: Option<stoat_scheduler::Task<()>>,
    /// The timer task that wakes the run loop at the latest notice badge's
    /// deadline, so an idle screen retires the badge without waiting for
    /// input. Replacing it cancels the prior timer.
    pub badge_expiry: Option<stoat_scheduler::Task<()>>,
    /// The timer that wakes the run loop when a retiring walkthrough slide has
    /// finished un-drawing itself, so an idle screen drops it without a key
    /// press. Replacing it cancels the prior timer.
    pub walkthrough_exit_timer: Option<stoat_scheduler::Task<()>>,
    /// The timer that wakes the run loop at the next whole second of a running
    /// Cmd on show, so its elapsed time ticks while it prints nothing.
    ///
    /// It is armed only while a running Cmd is on show, so an idle app or a
    /// parked Run pane wakes nothing. A running Job of the active workspace is
    /// on show, because the Job Tray shows its time. Replacing it cancels the
    /// prior timer.
    pub cmd_tick: Option<stoat_scheduler::Task<()>>,
    /// When [`Self::cmd_tick`] fires, on the scheduler clock.
    cmd_tick_due: Option<std::time::Instant>,
    /// When a modified wheel notch last ran a keymap binding, on the
    /// scheduler clock.
    ///
    /// A trackpad flick arrives as a burst of per-line reports, and an ungated
    /// burst walks a hundred jumps. A notch inside [`WHEEL_BINDING_COOLDOWN`]
    /// of this scrolls instead of dispatching.
    pub wheel_binding_last: Option<std::time::Instant>,
    /// The repeat a held listed pointer button armed, or `None` when no such
    /// button is held.
    ///
    /// A key press and a window-socket disconnect end it, as do the gestures
    /// `note_press` reads. Its timer only wakes the run loop.
    /// `drain` reads the due time on the scheduler clock, and
    /// dropping the repeat cancels the wake, as replacing
    /// [`Self::pending_message_expiry`] does.
    pub button_repeat: Option<ButtonRepeat>,
    /// The last left press, while the next one may still pair with it as a
    /// double click. `None` when no pair is pending.
    ///
    /// A key press, a wheel notch, a press of another button, and a left drag
    /// to another cell clear it, and a completed pair spends it.
    pub click: Option<Click>,
    /// The cursor place the first press of a pair landed on, set only while
    /// the second press of that pair is routed.
    ///
    /// The press that lands on this place completes the double click.
    pub double_press: Option<(EditorId, usize)>,
    /// Sub-notch wheel travel held for the consumers that step by whole
    /// notches: a keymap wheel binding, the boxed modals, the hover popup, and
    /// a run pane.
    ///
    /// A trackpad reports travel worth a fraction of a line, which those
    /// surfaces have no smaller unit to spend. Accruing it here is what turns a
    /// stream of small reports into the notch they each expect, rather than
    /// dropping every one of them. An editor pane never reads this: it consumes
    /// the fraction directly and rests between rows.
    pub wheel_line_remainder: f32,
    /// Whether the change walk wraps from the last changed file to the first and
    /// back.
    ///
    /// The `ChangeWalkWrap` action is the only writer. Session-scoped and on at
    /// start, never persisted, because it answers how the reader reads the
    /// diff now.
    pub change_walk_wrap: bool,
    /// Accumulated digit prefix for the next motion (Vim-style
    /// `<count>j` etc.). Filled by `handle_key` when a digit press
    /// hits an unbound key in normal or select mode, or in the held review
    /// and walkthrough modes. Consumed once via `take_pending_count` and
    /// cleared after every action dispatch.
    pub pending_count: Option<u32>,
    /// Pending Vim-style find-char prefix (`f`/`F`/`t`/`T`). When
    /// Some, the next printable char keypress runs the matching
    /// find on the focused editor and clears this field. The
    /// trailing `u32` is the count captured from `pending_count`
    /// at the time the chord was armed; defaults to 1.
    pub pending_find: Option<(FindKind, bool, u32)>,
    /// Pending mark chord (`m`/`'`/`` ` ``). When `Some`, the next
    /// printable char keypress in normal mode either stores or jumps
    /// to the named mark per `execute_mark`
    /// and clears this field. A non-char keypress also clears it.
    pub pending_mark: Option<MarkRequest>,
    /// Global marks keyed by uppercase char -> `(path, byte offset)`.
    /// Cross-buffer: `goto` opens the file in the focused pane and
    /// seeks to the stored offset. Offsets are not anchor-tracked --
    /// `Anchor`s tie to a buffer session, while global marks must
    /// survive buffer close+reopen.
    pub global_marks: std::collections::HashMap<char, (PathBuf, usize)>,
    /// Active label set for an in-progress `goto_word` jump. `Some`
    /// after `GotoWord` is dispatched until the user types a unique
    /// label or types a non-matching prefix. Renderer overlays the
    /// label strings on their target positions while this is set.
    pub pending_goto_word: Option<std::collections::BTreeMap<String, (usize, usize)>>,
    /// Characters typed so far to disambiguate the active goto-word
    /// label. Always paired with [`Self::pending_goto_word`]: when
    /// that field is `None` this is empty.
    pub pending_goto_word_input: String,
    /// The primary's span when the labels went up, set only where the
    /// arming was `ExtendToWord`. The landing grows from this rather
    /// than replacing the selection, and `None` means it replaces.
    pub pending_goto_word_extend: Option<(usize, usize)>,
    /// Set after a `ReplaceChar` action arms the one-shot prompt.
    /// While true, the next printable char keypress in normal/select
    /// mode replaces every character in every non-empty selection
    /// with that char and clears the flag.
    pub pending_replace: bool,
    /// Set after a `SurroundAdd` action arms the chord. While true,
    /// the next printable char keypress in normal/select mode wraps
    /// every non-empty selection with that char's surround pair via
    /// `execute_surround_add` and clears
    /// the flag. Non-char keypresses also clear the flag.
    pub pending_surround_add: bool,
    /// Two-step capture state for `SurroundReplace`: the action arms
    /// `AwaitFrom`; the next char keypress transitions to
    /// `AwaitTo(from)`; the following char keypress applies the edit
    /// via `execute_surround_replace`
    /// and clears the state. Non-char keypresses also clear the
    /// state.
    pub pending_surround_replace: SurroundReplaceStage,
    /// Set after a `SurroundDelete` action arms the chord. While
    /// true, the next printable char keypress in normal/select mode
    /// finds the enclosing surround pair for that char around every
    /// cursor and removes it via
    /// `execute_surround_delete`.
    /// Non-char keypresses also clear the flag.
    pub pending_surround_delete: bool,
    /// How far out the armed surround chord reaches, as the count typed
    /// in front of it. One means the pair nearest each cursor.
    ///
    /// `SurroundDelete` and `SurroundReplace` both write it as they arm,
    /// and neither runs until the other clears, so the one field serves
    /// both. Dispatching those actions consumes the pending count
    /// before the chars completing the chord arrive, which is why the
    /// count is captured here rather than read where the edit runs.
    pub pending_surround_count: usize,
    /// Set after `SelectTextobjectAround` or `SelectTextobjectInner`
    /// arms the chord. The next printable char keypress in normal /
    /// select mode names the textobject type (`f` function, `t`
    /// class, `p` paragraph, `a` parameter, `c` comment) and is
    /// resolved via
    /// `execute_select_textobject`.
    /// Non-char keypresses also clear the state.
    ///
    /// The count rides along because dispatching the arming action consumes
    /// the pending count, leaving the type char's keypress nothing to read.
    pub pending_textobject_select: Option<(TextobjectMode, usize)>,
    /// Active search input modal. Some while the user is typing a
    /// `/` (forward) or `?` (reverse) search query; cleared by
    /// `search_submit` or
    /// `search_cancel`.
    pub search_input: Option<SearchInputState>,
    /// The editor that takes an input and the version of its text ahead of that
    /// input, up to the end of the input.
    ///
    /// Each key that a macro replays is an input of its own and takes this at its
    /// end, so the key that replays the macro finds `None`.
    ///
    /// See also:
    /// - [`Self::drop_view_holds`] and [`Self::settle_fit_holds`], which run around an input.
    pub(crate) input_view: Option<(WorkspaceId, EditorId, u64)>,
    /// Whether a prompt gave the view back since the last key press began.
    ///
    /// The view then shows what the prompt opened over, which can be without its
    /// cursor. So the follow behind a key press leaves such a view where it is.
    pub view_returned: bool,
    /// Buffer accumulating text typed during the current
    /// insert-mode session. `Some` while `mode == "insert"` (or
    /// equivalent), `None` outside.
    ///
    /// Read on insert-mode exit to tell a session that typed nothing from one
    /// that did, which is what decides whether an auto-indent the reader never
    /// filled in is left behind.
    pub(crate) current_insert_run: Option<String>,
    /// Set by `a` so leaving insert moves each block cursor back one grapheme,
    /// landing on the last typed (or appended-over) char rather than one cell
    /// past it. It is cleared on the insert-to-normal transition.
    ///
    /// `a` is the only entry that sets it. It is the one that reaches a cursor
    /// out past where it started, so it is the one with something to give back.
    /// `A` and `I` move a cursor without extending it.
    pub restore_cursor: bool,
    /// Set while dispatching a key whose action list switches to insert mode,
    /// so an editing action in that list leaves its undo group open for the
    /// insert session to adopt.
    ///
    /// The insert-entry keys are `[Action(), SetMode(insert)]` pairs, and the
    /// user made one change, not two. Sealing between the two halves puts the
    /// edit and the typing in separate revisions, so one undo takes back only
    /// the typing.
    ///
    /// Only the key-dispatch loop sets it, since it is the only caller that
    /// sees a whole action list before running it. An action dispatched from
    /// the palette keeps the per-action grouping.
    pub group_held_for_insert: bool,
    /// Selection IDs whose line was auto-indented by the insert entry
    /// (`o`/`O`/`I`/`A` on an empty line). The insert-to-normal transition
    /// takes it and, when the session typed nothing, strips each recorded
    /// line's untouched indentation back to a clean empty line. Other insert
    /// entries never set it.
    pub auto_indent_cursors: Vec<usize>,
    /// Process-wide register store for yank, paste, and (later)
    /// macros and `insert_register`. Unnamed and named registers
    /// live in-process; system / primary clipboard variants are
    /// stubbed until the `arboard` backend lands.
    pub registers: register::RegisterStore,
    /// Set after `SelectRegister` arms the chord. The next
    /// printable char in normal/select mode is captured as the
    /// register name and stored in [`Self::selected_register`].
    pub pending_register_select: bool,
    /// Register named by `SelectRegister`, waiting for the command that spends
    /// it. `None` means the unnamed register is the implicit target.
    ///
    /// Moved into [`Self::command_register`] by the next dispatch, so whatever
    /// command ran next is what spent the selection.
    pub selected_register: Option<register::Register>,
    /// Register the command being dispatched right now reads, taken off
    /// [`Self::selected_register`] before its handler runs.
    ///
    /// Every command takes it, so a command with no use for a register still
    /// spends the selection and the one after it starts clean.
    command_register: Option<register::Register>,
    /// Set after `InsertRegister` arms the chord in insert mode.
    /// The next char keypress is captured as the register name;
    /// that register's content is inserted at the cursor and the
    /// flag clears. Non-char keypresses also clear the flag.
    pub pending_insert_register: bool,
    /// Registers whose macros are being replayed right now, innermost last.
    ///
    /// A replay re-feeds its keys through the same path a real keypress takes,
    /// which without this would record the expansion into whatever macro is
    /// recording, and would let a macro naming itself run forever.
    pub replaying_registers: Vec<register::Register>,
    /// Set on `MouseEventKind::Down(Left)` over a focused editor pane or a
    /// changes view excerpt, as `(editor, buffer, moved)`. While `Some`,
    /// `Drag(Left)` events extend the matching editor's primary selection head
    /// and set `moved`. `Up(Left)` copies the selection to the clipboard only
    /// when `moved`, then clears the field. The flag keeps a plain click, which
    /// lands a 1-wide block cursor, from copying a character.
    pub editor_drag: Option<(EditorId, BufferId, bool)>,
    /// The in-flight terminal-pane selection drag, or `None` when no drag is
    /// active. Holds the dragged pane's [`TermId`] and whether the pointer has
    /// moved since the press, so `Up(Left)` copies the selection only for a real
    /// drag and a plain click leaves no selection behind.
    pub terminal_drag: Option<(TermId, bool)>,
    /// The pool id and the pool's own cell of the `pool_mouse` event being
    /// routed, or `None` outside one.
    ///
    /// A terminal pool's cell is at the terminal font size. A pixel list's pool
    /// reports the pointer's pixel offset from its region's top-left, since the
    /// grid cell under the pointer names two of its rows. The pool of a Run
    /// pane at the board's pixels reports the pixel too, since a char of its
    /// body is narrower than a cell, and the press maps through the box its
    /// paint stored.
    pub pool_pointer: Option<(u32, u16, u16)>,
    /// Terminal cell the mouse last rested over a focused editor pane, or
    /// `None` before any motion. The render resolves the diagnostic under it
    /// to raise a hover popover. Motion events only arrive with mouse capture
    /// enabled, so with capture off this stays `None` and only the cursor
    /// trigger fires. A cell where a float covers the focused pane is `None`
    /// too, since the float hides the pane there.
    pub hover_cell: Option<(u16, u16)>,
    /// Index of the diagnostic the mouse last resolved to, used to redraw only
    /// when the hovered diagnostic changes rather than on every motion event.
    pub hover_diag: Option<usize>,
    /// The open conflict chunk's side the pointer last rested over, which the
    /// conflict view rings, or `None` off every open side.
    pub conflict_hover: Option<ConflictHover>,
    /// Set on `MouseEventKind::Down(Left)` over a split divider. While `Some`,
    /// `Drag(Left)` moves that boundary via `set_divider` and `Up(Left)` clears
    /// it. Takes over the pointer so pane handlers never see the drag.
    pub divider_drag: Option<(NodeId, usize)>,
    /// Which open modal's list/preview separator the pointer is moving, set on
    /// `MouseEventKind::Down(Left)` over that separator and cleared on
    /// `Up(Left)`. While `Some`, `Drag(Left)` writes the pointer's position back
    /// as that kind's [`Self::modal_split`] share.
    ///
    /// Named by kind rather than held as a bare flag because the share it writes
    /// is stored per kind, and the modal that armed the drag is the one it has to
    /// land on.
    pub modal_separator_drag: Option<ModalKind>,
    /// Whether the pointer moves the commits screen's list/detail separator,
    /// set on `MouseEventKind::Down(Left)` over that line and cleared on
    /// `Up(Left)`. While set, `Drag(Left)` writes the pointer's position back
    /// as [`Self::commits_split`].
    ///
    /// A bare flag rather than a kind, because only one screen carries this
    /// separator and its share has one home.
    pub commits_separator_drag: bool,
    /// Set on `MouseEventKind::Down(Left)` over a pane's minimap strip. While
    /// `Some`, `Drag(Left)` scrubs the named editor's viewport or changes view
    /// to the pointer position and `Up(Left)` clears it. Takes over the pointer
    /// so the press never reaches the text-area cursor, the selection handling,
    /// or a changes view's rows.
    pub minimap_drag: Option<MinimapDrag>,
    /// The workspace whose documents the language servers hold.
    ///
    /// Every workspace numbers its buffers from the same start, and the LSP
    /// state below is keyed by bare [`BufferId`], so the servers mirror one
    /// workspace at a time rather than a key per workspace and buffer. A server
    /// holds one document per URI, and `CopyWorkspace` puts one path in two
    /// workspaces. A switch closes the left workspace's documents and opens the
    /// entered one's, through [`crate::lsp::session::mirror_workspace`].
    ///
    /// Explicit rather than read from [`Self::active_workspace`], because
    /// [`Self::in_workspace`] swaps that field while a landing for a background
    /// workspace runs.
    pub lsp_workspace: WorkspaceId,
    /// Buffers for which `LspHost::did_open` has been dispatched.
    /// Dedupes re-opens of the same path: [`crate::buffer_registry::BufferRegistry::open`]
    /// returns the existing entry on second open, but the LSP
    /// notification must fire exactly once per buffer over its
    /// lifetime.
    pub lsp_opened: std::collections::HashSet<BufferId>,
    /// Scratch the per-event LSP drains refill instead of allocating.
    ///
    /// Both drains need the whole `&mut Stoat` in their loop bodies, so neither
    /// can walk what it is iterating borrowed. Reusing one buffer across events
    /// keeps that allocation off the keystroke path. Each is emptied before it
    /// is parked, so only its capacity carries over.
    pub(crate) lsp_drain_hosts: Vec<Arc<dyn LspHost>>,
    pub(crate) lsp_drain_buffers: Vec<BufferId>,
    /// The file watchers each language server registered, and the files on
    /// disk they name, keyed by the name that
    /// [`named_hosts_iter`](crate::lsp::registry::LspRegistry::named_hosts_iter)
    /// gives the server.
    ///
    /// A server that registers watchers turns its own watcher off, so
    /// [`debounce::drain_fs_watch_events`] sends it each change they name. A
    /// server holds an entry only while it watches something, so an empty map
    /// lets the drain skip the glob tests.
    pub lsp_file_watchers: std::collections::HashMap<String, FileWatchers>,
    /// Last buffer version a `did_change` debounce has been
    /// scheduled for. Bumped synchronously on the edit-detection
    /// tick so a buffer is never enqueued twice for the same
    /// version. Initialised on `did_open`.
    pub(crate) lsp_buffer_versions: std::collections::HashMap<BufferId, u64>,
    /// Pending `did_change` debounce timer per buffer. Replacing
    /// the entry drops the old [`stoat_scheduler::Task`] which
    /// cancels the spawned future before its 50ms timer fires;
    /// only the most recent edit's snapshot ever reaches the
    /// server.
    pub(crate) lsp_pending_changes: std::collections::HashMap<BufferId, stoat_scheduler::Task<()>>,
    /// Poll task re-reading auto-reload-flagged buffers, live only while at
    /// least one buffer is flagged. Dropping the task cancels its timer loop, so
    /// [`crate::auto_reload::pump_auto_reload`] clears this field to
    /// disarm the poll once no buffer wants following.
    pub auto_reload_poll: Option<stoat_scheduler::Task<()>>,
    /// Poll ticks from [`Self::auto_reload_poll`]'s timer, one per interval.
    ///
    /// The run loop receives them on its own select arm so a tick wakes it
    /// without implying a frame. Only [`crate::auto_reload::pump_auto_reload`]
    /// reporting a change turns one into a repaint, which is what keeps a
    /// buffer tailing an idle file from painting twice a second. The single
    /// slot coalesces ticks that arrive while the loop is busy.
    pub(crate) auto_reload_tx: Sender<()>,
    pub auto_reload_rx: Receiver<()>,
    /// LSP-protocol document version per buffer. Starts at 0 from
    /// `did_open` and increments at `did_change` spawn time. Gaps
    /// (e.g. the prior task was cancelled before fire) are allowed
    /// per LSP spec which only requires monotonicity.
    pub lsp_doc_versions: std::collections::HashMap<BufferId, i32>,
    /// Full document text the server most recently received via a
    /// successful `did_open` or `did_change`. Used by the
    /// Incremental-mode dispatch path to compute LSP positions for
    /// the bytes the server is about to delete; cancelled tasks
    /// never reach the server, so the prior delivered snapshot
    /// remains the right basis for the next patch. Updated by the
    /// spawned dispatch task on success.
    pub lsp_last_delivered_text: Arc<std::sync::Mutex<std::collections::HashMap<BufferId, Rope>>>,
    /// Buffer version at the last successful `did_open` /
    /// `did_change` delivery, paired with `lsp_last_delivered_text`.
    /// `Buffer::edits_since(this)` produces the patch the next
    /// dispatch needs to encode.
    pub(crate) lsp_last_delivered_buffer_version:
        Arc<std::sync::Mutex<std::collections::HashMap<BufferId, u64>>>,
    /// LSP diagnostics keyed by file path. Updated as
    /// `LspNotification::Diagnostics` arrives during
    /// [`Self::drain_lsp_notifications`]; surfaced by the status bar
    /// for the focused buffer.
    pub diagnostics: crate::diagnostics::DiagnosticSet,
    /// Most recent motion worth stepping through, recorded by the handler that
    /// ran it. `RepeatLastMotion` (Alt-.) replays it without reading another
    /// keypress.
    pub last_motion: Option<LastMotion>,
    /// Filesystem the UI layer reads through. Swapped to
    /// [`crate::host::FakeFs`] in tests; all IO outside the host module
    /// itself must route through this field.
    pub fs_host: Arc<dyn FsHost>,
    /// Filesystem-change subscription host. Defaults to
    /// [`NoopFsWatcher`]; the bin layer installs
    /// [`crate::host::LocalFsWatcher`] and tests install
    /// [`crate::host::FakeFsWatcher`]. Drained per-tick by
    /// [`debounce::drain_fs_watch_events`] so an external edit stales the
    /// diffs it affects.
    pub fs_watch_host: Arc<dyn FsWatchHost>,
    /// The roots whose directories [`Self::fs_watch_host`] watches.
    ///
    /// A workspace entered again, or a second workspace on one root, then
    /// costs no walk of the tree.
    ///
    /// A tree that leaves the disk takes its watches along, so
    /// [`Self::note_left_trees`] takes its root out.
    pub(crate) watched_roots: std::collections::HashMap<PathBuf, Arc<TreeWatch>>,
    /// The wait before the next look for [`Workspace::left_tree`].
    pub(crate) left_tree_timer: Option<stoat_scheduler::Task<()>>,
    /// Events for the active workspace that the host's queue does not hold.
    ///
    /// [`debounce::drain_fs_watch_events`] makes one for each entry of a
    /// directory that arrived with content, and
    /// [`debounce::hand_over_file_events`] adds what the workspace missed while
    /// another one was active.
    ///
    /// The drain takes these ahead of the host's queue, under the same cap per
    /// turn, so a large tree is adopted over several turns and not in one.
    pub fs_watch_backlog: std::collections::VecDeque<(PathBuf, FsEventKind)>,
    /// Single-slot debounce for staling every open diff at once. A commit
    /// writes many `.git` files in a burst, and one HEAD move stales them all,
    /// so this collapses the burst into one invalidation. Re-arming replaces
    /// the task, cancelling the prior timer.
    pub pending_diff_refresh: Option<stoat_scheduler::Task<()>>,
    /// Channel the debounce task pushes onto once its timer fires, drained by
    /// [`debounce::drain_pending_diff_refresh`].
    pub(crate) diff_refresh_tx: Sender<()>,
    pub(crate) diff_refresh_rx: Receiver<()>,
    /// Channel the autosave throttle task pushes onto once its window closes,
    /// drained by [`debounce::drain_pending_workspace_autosave`].
    pub workspace_autosave_tx: Sender<()>,
    pub(crate) workspace_autosave_rx: Receiver<()>,
    /// Channel the windows-file debounce task pushes onto once its timer
    /// fires, drained by [`debounce::drain_pending_windows_save`].
    pub(crate) windows_save_tx: Sender<()>,
    pub(crate) windows_save_rx: Receiver<()>,
    /// Large files reading on the blocking pool, awaiting install by
    /// [`crate::buffer_lifecycle::install_pending_opens`] in
    /// [`Self::drive_background`]. Holding the task here keeps the read alive;
    /// dropping it (on quit) cancels it.
    pub pending_file_opens: Vec<crate::buffer_lifecycle::PendingFileOpen>,
    /// Followed files reading on the blocking pool, awaiting the edit they
    /// describe from [`crate::auto_reload::pump_auto_reload_install`].
    ///
    /// A followed build log is re-read at the poll cadence, and the read plus
    /// the comparison walk the whole file, so both sit here rather than on the
    /// thread that paints. Holding the task keeps the read alive. Dropping it
    /// on quit cancels it.
    pub(crate) pending_auto_reloads: Vec<PendingAutoReload>,
    /// Files changed outside the editor, waiting on the shared debounce window
    /// to be reindexed into the code graph.
    ///
    /// A set covered by one timer rather than a task per path. A checkout or a
    /// formatter run names thousands of files at once, and the burst is what
    /// this has to survive.
    pub index_pending_external_edits: std::collections::HashSet<PathBuf>,
    /// The one debounce timer covering whatever
    /// [`Self::index_pending_external_edits`] holds.
    ///
    /// Armed when the set goes from empty to occupied, so the window closes a
    /// fixed [`debounce::FS_WATCH_DEBOUNCE`] after a burst starts. Under a
    /// reset-per-event timer, a build emitting events faster than that window
    /// holds the index off for as long as it runs.
    pub(crate) index_external_edit_timer: Option<stoat_scheduler::Task<()>>,
    /// Memoized [`GitRepo::is_path_ignored`] verdicts, keyed by the directory
    /// asked about rather than the file, so an fs-event storm out of a build
    /// directory costs one libgit2 query instead of one per file.
    ///
    /// Cleared on any `.git` write or `.gitignore` edit, the two events that can
    /// change an answer already in here.
    pub(crate) ignored_dir_cache: std::collections::HashMap<PathBuf, bool>,
    /// The repository root that the verdicts in [`Self::ignored_dir_cache`] hold
    /// for.
    ///
    /// A worktree can lie in a directory that the checkout around it ignores, so
    /// a directory can have one verdict per root. A question for another root
    /// clears the cache.
    pub(crate) ignored_dir_root: PathBuf,
    /// Channel [`Self::index_external_edit_timer`] signals when its window
    /// closes, waking [`debounce::drain_pending_index_edits`].
    ///
    /// Carries no path. The window covers whichever paths
    /// [`Self::index_pending_external_edits`] has collected by the time it
    /// fires, so the signal only has to say that it fired.
    pub(crate) index_external_edit_tx: Sender<()>,
    pub(crate) index_external_edit_rx: Receiver<()>,
    /// The last working-tree path a write reached while [`Self::follow_changes`]
    /// is on, waiting for [`Self::follow_timer`] to close its window.
    ///
    /// One slot rather than a set. The pane shows one file at a time, so a burst
    /// of writes follows the last path it wrote, and the diff view's n and p walk
    /// the rest.
    ///
    /// The slot also holds a write whose window closed while
    /// [`crate::auto_reload::follow_target`] had no place for it, until it has
    /// one.
    pub follow_pending: Option<PathBuf>,
    /// The debounce timer covering [`Self::follow_pending`].
    ///
    /// Armed when the slot fills from empty, so the window closes a fixed
    /// [`debounce::FS_WATCH_DEBOUNCE`] after a burst starts, for the reason
    /// [`Self::index_external_edit_timer`] gives.
    pub follow_timer: Option<stoat_scheduler::Task<()>>,
    /// Channel [`Self::follow_timer`] signals when its window closes, waking
    /// `drain_followed_change`.
    pub follow_tx: Sender<()>,
    pub follow_rx: Receiver<()>,
    /// The written files of open buffers, waiting for
    /// [`Self::live_reload_timer`] to close their window.
    ///
    /// A set where [`Self::follow_pending`] is one slot, because every written
    /// buffer reloads.
    pub live_reload_pending: std::collections::HashSet<PathBuf>,
    /// The debounce timer covering [`Self::live_reload_pending`].
    ///
    /// Armed when the set fills from empty, for the reason
    /// [`Self::index_external_edit_timer`] gives.
    pub live_reload_timer: Option<stoat_scheduler::Task<()>>,
    /// Channel [`Self::live_reload_timer`] signals when its window closes,
    /// waking [`crate::auto_reload::drain_live_reload`].
    pub(crate) live_reload_tx: Sender<()>,
    pub(crate) live_reload_rx: Receiver<()>,
    /// Git operations flow through this trait so tests can use
    /// [`crate::host::FakeGit`] without a real repository.
    pub git_host: Arc<dyn GitHost>,
    /// DuckDB databases open through this trait so tests can seed
    /// [`crate::host::MemoryDuckHost`] and open no file.
    pub duck_host: Arc<dyn DuckHost>,
    /// The clock that a table's run times the steps of its query with, to warn of
    /// a slow one.
    ///
    /// Tests install `None`, or a clock of their own, so what a run sends never
    /// depends on the real time. A run with no clock reports no scan unless
    /// [`Self::scan_limits`] holds it at one.
    pub table_clock: Option<fn() -> std::time::Duration>,
    /// The size past which a table's run reads its file as a stream and reports
    /// how far it has read.
    ///
    /// Tests and fixtures set limits of their own, so a text of a few bytes streams
    /// and a run stays out in the middle of its scan.
    pub scan_limits: ScanLimits,
    /// Environment-variable lookups go through this trait so tests can
    /// install [`crate::host::FakeEnv`] without leaking real env state.
    pub env_host: Arc<dyn EnvHost>,
    /// The user home directory, resolved from [`Self::env_host`] once at
    /// construction and refreshed by [`Self::set_env_host`]. Lets the per-frame
    /// paint paths abbreviate `~` without an env lookup and allocation each
    /// frame.
    pub home: Option<PathBuf>,
    /// Language-server requests route through this trait. Defaults to
    /// Language servers keyed by name. Reached through
    /// [`crate::lsp::hosts::lsp_host`] and [`crate::lsp::hosts::lsp_for`],
    /// never directly, and empty until a real `LocalLsp` is
    /// wired in. Tests install [`crate::host::FakeLsp`] as the sole client to
    /// drive end-to-end LSP scenarios.
    pub lsp_registry: crate::lsp::registry::LspRegistry,
    /// Whether opening a buffer whose language has a known server
    /// command may spawn a real language server, replacing the
    /// [`NoopLsp`] placeholder. Off by default so [`NoopLsp`] stays
    /// side-effect-free for tests. The binary turns it on for a live
    /// session via [`Self::set_lsp_auto_spawn`].
    pub(crate) lsp_auto_spawn: bool,
    /// The spawn or initialize failure of each server that never came up,
    /// keyed by the server's name and retained so a later LSP action can
    /// restate why its server is not up. [`Self::pending_lsp_host`] is drained
    /// after one tick, so without this the failure and an in-flight spawn are
    /// indistinguishable.
    pub(crate) lsp_spawn_failed: std::collections::HashMap<String, String>,
    /// Buffer whose language-server spawn was deferred because the
    /// workspace's direnv env was still loading when it opened. Re-fired
    /// by [`crate::project_env::install_pending`] once the env lands, so
    /// the server starts with the project environment rather than racing
    /// the load.
    pub lsp_spawn_deferred: Option<BufferId>,
    /// Landing slot for the detached language-server spawn task's outcome.
    /// Drained by [`Self::install_pending_lsp_host`] in [`Self::update`]:
    /// `Ok` swaps the ready host in for the [`NoopLsp`] placeholder, `Err`
    /// carries the failure string to surface in the message row while the
    /// placeholder stays. Shared rather than returned because the spawn runs
    /// detached on [`Self::executor`] and cannot borrow `self`.
    pub pending_lsp_host: PendingLspHost,
    /// Whether workspaces automatically load their direnv environment. Off
    /// by default so the test harness never spawns direnv. The binary
    /// turns it on for a live session via [`Self::set_env_auto_load`].
    pub env_auto_load: bool,
    /// Whether workspaces warm their diff cache in the background at open. Off
    /// by default so the test harness never spawns a warm pass. The binary
    /// turns it on for a live session via [`Self::set_diff_warm_auto`].
    pub(crate) diff_warm_auto: bool,
    /// Whether the focused pane follows every working-tree change in the repo.
    ///
    /// On, a file written outside the editor opens in the focused pane's diff
    /// view with the cursor on the change, whichever file it is. In a changes
    /// view the written file's excerpt takes the focus with the cursor on the
    /// change. A buffer with unsaved edits is skipped, never clobbered.
    ///
    /// The `FollowChanges` and `FollowReload` actions are its only writers.
    /// Session-scoped and off at start, never persisted, because it answers
    /// what the reader watches now.
    pub follow_changes: bool,
    /// Whether every open buffer re-reads its file when the file is written
    /// outside the editor.
    ///
    /// The pane, the view, and each cursor stay where they are, and a buffer
    /// with unsaved edits is skipped.
    ///
    /// The `LiveReload` and `FollowReload` actions are its only writers.
    /// Session-scoped, off at start, and never persisted.
    pub live_reload: bool,
    /// Directory holding the per-workspace agent sockets, the single source of
    /// the path both [`Self::serve_term_session`] binds and an owned child's
    /// `STOAT_AGENT_SOCK` names.
    ///
    /// `None` by default, which serves no socket and injects no session
    /// environment, so a test drives the spawn paths without binding a
    /// listener or reading the developer's own state directory. The binary and
    /// the fixture harness set it via [`Self::set_agent_socket_dir`].
    pub agent_socket_dir: Option<PathBuf>,
    /// Whether [`Self::serve_term_session`] actually binds a listener.
    ///
    /// Separate from [`Self::agent_socket_dir`] because the two grant
    /// different things. A directory alone lets an owned child's environment
    /// name a socket, which a test sets to check that naming. Binding one
    /// needs a live Tokio reactor, which only the binary and the fixture
    /// harness run, so no test ever enqueues the server task.
    pub(crate) serve_agent_sockets: bool,
    /// The log file this session writes.
    ///
    /// `None` by default, which is what a test and a `--log-stderr` run have.
    /// The binary sets it via [`Self::set_session_log`]. The session renames
    /// the file as the active workspace's name changes.
    pub session_log: Option<SessionLog>,
    /// The hook server of each workspace whose socket is served.
    ///
    /// The key lets the spawn paths call [`Self::serve_term_session`] freely
    /// without stacking listeners on one path. A second bind of a live socket
    /// replaces the file and orphans the children already connected through it.
    /// Dropping a task stops its server, which removes its socket file.
    pub agent_servers: std::collections::HashMap<WorkspaceUid, stoat_scheduler::Task<()>>,
    /// The live `stoat api watch` connections, in the order they registered.
    ///
    /// The run loop calls [`Self::notify_view_watchers`] after each turn that
    /// redraws. A watcher costs one `focus` and one `selection` report per
    /// redraw, and an empty list costs nothing.
    pub view_watchers: Vec<ViewWatcher>,
    /// Finished direnv loads in the order they landed, drained by
    /// [`crate::project_env::install_pending`] in [`Self::drive_background`].
    ///
    /// A queue rather than one slot, because a `:cd` starts a load while the
    /// old root's load still runs, and both land. Shared rather than returned
    /// because a load runs detached on [`Self::executor`], with no borrow of
    /// `self`.
    pub pending_env: Arc<std::sync::Mutex<Vec<crate::project_env::PendingEnvLoad>>>,
    /// The command runs with a shell step out on a worker, which
    /// `pump` carries on as each result lands.
    pub command_runs: Vec<crate::user_command::run::CommandRun>,
    /// Landing slot for the shell steps of command runs, drained by
    /// `pump`. Shared rather than returned,
    /// because a step runs detached on [`Self::executor`], as a load of
    /// [`Self::pending_env`] does.
    pub command_events: Arc<std::sync::Mutex<Vec<crate::user_command::run::CommandEvent>>>,
    /// The help of each `cli` command's tool, by command name, loaded once for
    /// the session when the palette first opens that command's argument entry.
    ///
    /// A config reload clears it, because the reloaded config may wrap other
    /// tools under the same names.
    pub cli_specs: std::collections::HashMap<String, crate::user_command::run::CliSpecState>,
    /// Finished session restores in the order they ended, drained by
    /// `install_pending_workspace_restores` in [`Self::drive_background`].
    ///
    /// A queue rather than one slot, because a session can be picked while the
    /// one of the start still restores, and both can end between two drains.
    /// Shared rather than returned because a restore runs detached on
    /// [`Self::executor`] and cannot borrow `self`, like [`Self::pending_env`].
    pub pending_workspace_restores: Arc<std::sync::Mutex<Vec<PendingWorkspaceRestore>>>,
    /// What the command line asks to open, held while the start restores a
    /// session into the workspace beside it.
    ///
    /// A restore installs only into a workspace that nobody has touched, so an
    /// open ahead of it drops the session.
    pub start_open: Option<(WorkspaceId, StartOpen)>,
    /// In-flight session-state writes, one slot per workspace.
    ///
    /// Holding the task is what keeps the write scheduled. Keying by workspace
    /// makes a second save of the same workspace replace the first, so a run of
    /// switches leaves one write per workspace rather than a queue of them.
    pub pending_workspace_saves: std::collections::HashMap<WorkspaceId, stoat_scheduler::Task<()>>,
    /// The gate that keeps the windows file's writes in the order their saves
    /// were taken.
    ///
    /// Never retired, since the file belongs to no workspace.
    windows_save_gate: Arc<SaveGate>,
    /// The open autosave window, armed by user input and cleared when its
    /// drain saves. `Some` means a save is already scheduled, which is what
    /// [`debounce::arm_workspace_autosave`] reads to leave the window alone
    /// rather than pushing it back.
    pub pending_workspace_autosave: Option<stoat_scheduler::Task<()>>,
    /// Single-slot debounce for writing the windows file once an Extended
    /// Window's resize settles.
    ///
    /// Re-arming replaces the task, cancelling the prior timer, so a drag is
    /// one write. Armed by [`debounce::arm_windows_save`].
    pub pending_windows_save: Option<stoat_scheduler::Task<()>>,
    /// When the last `stoat::session` snapshot line logged, on the scheduler
    /// clock, so a save logs one at most every [`SESSION_SNAPSHOT_MIN_GAP`].
    last_session_snapshot: Option<std::time::Instant>,
    /// When the grid's geometry counts as settled after a resize, and the timer
    /// that wakes the run loop at that moment.
    ///
    /// A scroll pool renders no page for a rectangle that moves before the
    /// deadline, since the next resize event would drop it, and the settled
    /// geometry raises no event of its own to fill it. Armed by
    /// [`debounce::arm_pool_settle`], whose replacement cancels the prior timer.
    pub pool_settle: Option<(std::time::Instant, stoat_scheduler::Task<()>)>,
    /// System-clipboard writes route through this trait. Defaults to
    /// [`NoopClipboard`] so headless or display-less environments do
    /// not error on the first clipboard event; tests install
    /// [`crate::host::FakeClipboard`] to assert on writes.
    pub clipboard_host: Arc<dyn crate::host::ClipboardHost>,
    /// Cache of pre-computed review hunks keyed by content hash plus
    /// language. Populated when the editor itself runs
    /// [`crate::review::extract_review_hunks_changeset`]; consulted by
    /// the viewport-socket diff RPC handler so a `stoat diff` CLI
    /// invocation can reuse already-computed work instead of running
    /// the structural diff twice.
    pub(crate) diff_cache: Arc<std::sync::Mutex<crate::diff_cache::DiffCache>>,
    /// Memoized tree-sitter parses of git-base texts, so the diff view's
    /// syntax-highlighted left column parses each base once across edits.
    pub(crate) base_highlights_cache: crate::workspace::diff::BaseHighlightCache,
    /// Tracks `$/progress` notifications so the status bar can show
    /// the freshest in-progress operation. Drained from
    /// [`crate::host::LspHost::try_recv_notification`] inside
    /// [`Stoat::update`].
    pub lsp_progress: crate::lsp::progress::LspProgressMap,
    /// The status bar's server list for the focused buffer, held across frames
    /// so a steady frame refreshes the busy flags rather than re-deriving the
    /// names. Transient render state, not persisted.
    pub lsp_server_list: crate::lsp::status_servers::LspServerList,
    /// Freshest `window/showMessage` text from the language server,
    /// shown in the status line until the next key press. Set by
    /// [`Self::drain_lsp_notifications`] and cleared at the top of
    /// [`Self::handle_key`]. `MessageType::ERROR` renders as a wrapped popout
    /// card above the status bar. Other levels paint in the bar itself.
    pub lsp_message: Option<(lsp_types::MessageType, String)>,
    /// In-flight goto-style LSP request, paired with the user-facing
    /// label of the jump kind ("definition", "references", ...) so the
    /// pump can name it in a zero-result message. Replacing the entry
    /// drops the prior task, cancelling its spawned future before the
    /// response can land. Polled by `pump_lsp_jumps`
    /// at the top of each render tick. `Ready(Some)` opens the target
    /// file in the focused pane (when cross-file) and jumps the primary
    /// cursor. A zero-result `Ready` reports "lsp: no {label} found" in
    /// the status bar instead of dropping silently.
    pub pending_lsp_jump: LabeledPending<Vec<crate::location_picker::LocationEntry>>,

    /// In-flight `textDocument/hover` request. Replacing the entry
    /// drops the prior task, cancelling its spawned future before the
    /// response can land. Polled by
    /// `pump_lsp_hover` at the top of each render
    /// tick, which resolves the [`HoverOutcome`] into a popup or an
    /// honest status message.
    pub pending_hover_request: Pending<crate::lsp::hover::HoverOutcome>,

    /// Hover popup content waiting to be painted. Set by
    /// `pump_lsp_hover` when a hover response lands.
    ///
    /// In normal or select mode the next key press closes it (the auto-close
    /// intercept in [`Self::handle_key`]): Escape and Ctrl-c are consumed by the
    /// close, every other key closes it and then dispatches. Any non-Hover action
    /// also clears it, so the popup vanishes on cursor motion.
    ///
    /// The mouse follows the same rule. A press outside the popup's rect closes
    /// it and then falls through, so the click still lands where it was aimed.
    pub pending_hover: Option<crate::lsp::hover::HoverPopup>,

    /// The commit card of the cursor line in a blamed pane, opened by `K`.
    ///
    /// `sync_card` closes it after an event when the
    /// cursor leaves its line, the pane stops blaming, the focus moves, or a
    /// modal opens. The card and the hover popup never show together.
    pub blame_card: Option<crate::blame::BlameCard>,

    /// In-flight `textDocument/signatureHelp` request, armed by
    /// [`crate::lsp::signature_help::signature_help_trigger`] on a trigger
    /// character and polled by
    /// [`crate::lsp::signature_help::pump_lsp_signature_help`].
    pub(crate) pending_signature_help_request:
        Pending<Option<crate::lsp::signature_help::SignatureHelpPopup>>,

    /// Single-slot debounce window for the signature-help request.
    ///
    /// Typing an argument list emits a trigger character per argument, and each
    /// one both flushes the didChange window and asks the server. Re-arming
    /// replaces the task, cancelling the prior timer, so a burst costs one of
    /// each.
    pub(crate) pending_signature_help_timer: Option<stoat_scheduler::Task<()>>,
    /// Channel the debounce task pushes onto once its timer fires, drained by
    /// [`debounce::drain_pending_signature_help`].
    pub(crate) signature_help_tx: Sender<()>,
    pub(crate) signature_help_rx: Receiver<()>,

    /// Signature-help popup content waiting to be painted. Cleared when the
    /// editor leaves insert mode, when a prompt or the completion popup opens,
    /// and when another workspace shows.
    pub pending_signature_help: Option<crate::lsp::signature_help::SignatureHelpPopup>,

    /// `(buffer, version)` the signature-help trigger last acted on, so a
    /// cursor-only tick does not re-request. Mirrors [`Self::last_completion_signature`].
    pub(crate) last_signature_help_key: Option<(BufferId, u64)>,

    /// In-flight `textDocument/codeAction` request. Replacing the
    /// entry drops the prior task, cancelling its spawned future.
    /// Polled by `pump_lsp_code_actions` each
    /// render tick; on `Ready(Some)` populates
    /// [`Self::pending_code_action_picker`].
    pub pending_code_action_request: Pending<Option<Vec<lsp_types::CodeActionOrCommand>>>,

    /// Selectable code-action picker waiting for the user to choose
    /// (number keys 1-9) or cancel (Escape / any other action).
    pub pending_code_action_picker: Option<CodeActionPicker>,

    /// In-flight `codeAction/resolve` request triggered after the
    /// user picks an unresolved code action. Polled by
    /// `pump_lsp_code_action_resolve`; on
    /// `Ready(Some(edit))` the edit is applied via
    /// [`crate::lsp::edit_apply::apply_workspace_edit`].
    pub pending_code_action_resolve: StampedPending<Option<lsp_types::WorkspaceEdit>>,

    /// In-flight preparation of a rename, which sends
    /// `textDocument/prepareRename` to a server that has it. Once it is done,
    /// `pump_lsp_prepare_rename` opens [`Self::rename_input`] seeded with the
    /// start of the name.
    pub pending_prepare_rename: Pending<Result<RenamePrep, String>>,

    /// One-line input modal for entering a new symbol name. Created
    /// by the prepare-rename pump after a successful preparation;
    /// consumed by `rename_input_submit` (Enter) which fires the
    /// rename request, or `rename_input_cancel` (Escape) which discards.
    pub rename_input: Option<RenameInputState>,

    /// One-line input modal for the name of a table the focused table view's
    /// query writes its rows into. Opened empty by `n` on the catalog panel.
    /// A name the query checker accepts becomes an `into` step of the query,
    /// and a blank one or Escape closes the modal with the query unchanged.
    pub table_name_input: Option<InputView>,

    /// In-flight `textDocument/rename` request issued after the user
    /// submits the rename input. Polled by
    /// `pump_lsp_rename`; on `Ready(Ok(Some(edit)))`
    /// the edit is applied via
    /// [`crate::lsp::edit_apply::apply_workspace_edit`]. An `Err` holds what
    /// the status row says of a refusal.
    pub pending_rename: StampedPending<Result<Option<lsp_types::WorkspaceEdit>, String>>,

    /// In-flight `textDocument/documentSymbol` request. Polled by
    /// `pump_lsp_symbol_picker`, which installs the
    /// entries into [`Self::symbol_finder`] on response.
    pub pending_symbol_picker_request: Pending<Vec<crate::symbol_finder::SymbolFinderEntry>>,

    /// Selectable code-graph navigation picker waiting for the user to
    /// choose a symbol to jump to (number keys 1-9) or cancel.
    pub pending_symbol_picker: Option<crate::symbol_finder::SymbolPicker>,

    /// In-flight `workspace/symbol` request for the [`Self::symbol_finder`]
    /// modal's workspace scope, re-issued as the query changes. Polled by
    /// `pump_lsp_workspace_symbol`, which installs the
    /// merged entries into the finder.
    pub pending_workspace_symbol_request: Pending<Vec<WorkspaceSymbolEntry>>,

    /// In-flight `textDocument/formatting` or `textDocument/rangeFormatting`
    /// request, triggered by `Format` and by `FormatSelections`. Polled by
    /// `pump_lsp_format`; on `Ready(Ok(Some))`
    /// the returned text edits are applied via
    /// [`crate::lsp::edit_apply::apply_workspace_edit`]. An `Err` holds what
    /// the status row says of a refusal.
    pub pending_format_request: StampedPending<Result<Option<FormatResponse>, String>>,
    /// In-flight format-on-save requests, one per buffer that a save formats.
    ///
    /// A save with `format_on_save` enabled arms a formatting request bounded
    /// by a save-time budget, and `pump_format_on_save`
    /// applies any edits and writes the buffer. While an entry names a buffer,
    /// further saves of that buffer are dropped so a burst does not queue
    /// duplicate writes. A save of any other buffer goes ahead.
    pub pending_format_on_save: Vec<PendingFormatOnSave>,
    /// In-flight writes of buffers to disk, one per buffer.
    ///
    /// The bytes stream from a clone of the rope on a blocking thread, so a
    /// slow disk costs the run loop nothing, and
    /// `pump_pending_save` lands each outcome. While an
    /// entry names a buffer, further saves of that buffer are dropped so a
    /// burst does not queue duplicate writes.
    pub pending_saves: Vec<PendingSave>,
    /// The pane a `:wq` (`write_quit`) was pressed in,
    /// with its workspace and window, the buffer it saves, and whether it is
    /// the forced `:wq!`, while that buffer's write is on its way.
    ///
    /// The pump that lands that buffer's write takes it and closes the pane,
    /// and sets [`Self::quit_requested`] only when the pane is the last and
    /// the quit is forced or no other buffer holds unsaved edits. The write of
    /// any other buffer leaves it alone. A buffer still dirty when its write
    /// lands saves again first, so the quit waits for its latest text. A
    /// failed write or a pane that is gone drops the quit and leaves the
    /// buffer for the user.
    ///
    /// The window is the one that held the focus when the quit was deferred.
    /// A pane id identifies a pane only within one window's layout, so a
    /// focus that has left that window drops the quit.
    pub quit_after_save: Option<(WorkspaceId, WindowId, PaneId, BufferId, bool)>,
    /// Set once a `:wq`-driven write has landed and the pane it closes is the
    /// last, as [`Self::quit_after_save`] describes. The run loop takes it right
    /// after [`Self::drive_background`] and quits, so a quit deferred behind a
    /// write happens on the frame it completes.
    pub quit_requested: bool,

    /// Editor autocomplete popup waiting to be painted. Set by the
    /// trigger pipeline (item 83) when a completion request resolves;
    /// cleared by `Esc` or `Ctrl-c` in insert mode, by motion that leaves
    /// the text that its items replace, by acceptance, or by a switch of
    /// the workspace.
    pub pending_completion: Option<crate::completion::CompletionPopup>,

    /// The buffer write that shows the selected completion row, which the next
    /// selection key, an accept, or an abort reverts. Set by
    /// [`crate::completion::preview::show`].
    pub(crate) completion_preview: Option<crate::completion::preview::CompletionPreview>,

    /// Monotonic counter bumped each time a popup is installed into
    /// [`Self::pending_completion`], so the pooled list region detects a re-query
    /// by comparing one `u64` rather than hashing every label each emit.
    ///
    /// Installing is the only site that bumps it, so it always matches the shown
    /// popup and can serve as that popup's pool content version.
    pub completion_generation: u64,

    /// In-flight debounced completion request. Replacing the entry
    /// drops the prior task, cancelling its spawned future before its
    /// debounce timer or downstream LSP request can land. Polled by
    /// [`crate::completion::request::pump`] each render tick, which resolves
    /// its outcome against [`Self::pending_completion`].
    pub pending_completion_request: Pending<crate::completion::request::RequestOutcome>,

    /// The question an in-flight narrow was armed with.
    ///
    /// Held so a keystroke that must not wait for the pool answers it here
    /// instead. It stays when a request to the servers takes the narrow's place
    /// in [`Self::pending_completion_request`], because the popup keeps its
    /// wider rows until they answer. The next edit clears it.
    pub(crate) pending_narrow: Option<crate::completion::request::NarrowRequest>,

    /// In-flight debounced `completionItem/resolve` for the popup's
    /// selected row. Replacing the entry drops the prior task, so
    /// navigating past a row cancels its resolve. Polled by
    /// [`crate::completion::resolve::pump_completion_resolve`], which
    /// patches the resolved detail/documentation back into
    /// [`Self::pending_completion`].
    pub(crate) pending_completion_resolve:
        Pending<Option<crate::completion::resolve::ResolvedCompletion>>,

    /// In-flight `completionItem/resolve` fired when an LSP completion is
    /// accepted, resolving its `additionalTextEdits` (imports) under a
    /// 300ms timeout. Polled by
    /// [`crate::completion::accept::pump_completion_accept`], which
    /// applies the resolved edits to the captured buffer.
    pub pending_completion_accept:
        StampedPending<Option<crate::completion::accept::AcceptedImports>>,

    /// Buffer signature `(BufferId, version)` recorded at the most
    /// recent completion-trigger call. The trigger pipeline returns
    /// early when this matches the focused buffer's current
    /// signature so a no-op event tick (Esc-dismiss, cursor-only
    /// motion) does not re-arm the request that was just dismissed.
    /// Cleared whenever insert mode exits, so re-entering insert
    /// starts from a clean slate.
    ///
    /// The offsets of [`Self::pending_completion`] are places in the
    /// text of this version. The edits since then are what the next
    /// trigger moves them by.
    pub last_completion_signature: Option<(BufferId, u64)>,

    /// The cursor context the completion trigger last computed, keyed by the
    /// `(BufferId, version, cursor offset)` it was computed at.
    ///
    /// Signature help triggers on the same event and asks the same question, so
    /// it reads this rather than walking the rope a second time per keystroke.
    /// Transient, not persisted.
    pub(crate) completion_context: Option<(
        (BufferId, u64, usize),
        crate::completion::request::ContextOwned,
    )>,

    /// In-flight snippet expansion. Populated by
    /// [`crate::completion::accept::execute`] when accepting a
    /// snippet completion item; consumed by
    /// [`crate::completion::snippet::advance`] from the Tab
    /// arbitration arm in `handle_insert_key`. Cleared when insert
    /// mode exits so re-entering insert is not stuck mid-snippet.
    pub active_snippet: Option<crate::completion::snippet::ActiveSnippet>,

    /// stoat's own `<semver> (<hash>[-dirty] <date>)` version string, shown by
    /// the `ShowVersion` action. Injected by the binary via
    /// [`Self::set_version_info`]. Defaults to "unknown" so tests are
    /// deterministic without a build stamp.
    pub version_info: &'static str,
    /// Ordered, non-dropping sender of stoatty APC byte batches, stamped with
    /// the window they belong to.
    ///
    /// The main window's batches reach the UI thread, which writes them to
    /// stdout right after each rendered frame. Separate from the latest-wins
    /// render watch because `fill` page content must not be coalesced or
    /// dropped. `None` until [`Self::set_apc_tx`] installs it, which startup
    /// does after construction and a test need not do at all.
    ///
    /// An Extended Window's batches go nowhere until
    /// [`Self::set_window_apc_tx`] installs their channel.
    pub apc_tx: Option<ApcSender>,
    /// The hold on the APC batches of the frame that [`Self::run`] publishes,
    /// from the publish until the frame's emits end.
    ///
    /// `apc_emit::emit_smooth_scroll` gives a clone to each pool job it
    /// starts, so the UI thread waits for the job's batches with the frame's
    /// own. It is `None` outside a publish, so the jobs of a glide tick hold no
    /// frame.
    pub frame_batches: Option<FrameBatchesHold>,
    /// The remote `:ssh` or `:mosh` session that owns the screen, or `None`
    /// while this process draws it. Set while the window belongs to a remote
    /// stoat, which is what holds back every frame, scene, image, window, pool,
    /// and minimap batch for the duration.
    pub passthrough: Option<ssh::Passthrough>,
    /// The app's ends of the passthrough plumbing, installed by the bin layer
    /// after construction. `None` in a headless or embedded run, where `:ssh`
    /// and `:mosh` refuse because there is no terminal to hand over.
    pub passthrough_link: Option<ssh::PassthroughLink>,
    /// Whether a stoatty answered the startup ident handshake.
    ///
    /// False until the run loop's `handle_stoatty_present` hears otherwise, and that
    /// default carries weight. The rich protocol is only safe to emit once a
    /// listener is confirmed, because a foreign terminal prints the parts of it
    /// that are not APC-wrapped rather than dropping them. No frame may assume
    /// rich output before this is set.
    pub stoatty: bool,
    /// The protocol version the stoatty on the other end announced, or zero
    /// while none has, which is also what a stoatty predating the version field
    /// reports.
    ///
    /// Read before emitting anything a peer might not understand. Meaningless
    /// unless [`Self::stoatty`] is set, since a foreign terminal answers no
    /// handshake at all.
    pub stoatty_protocol: u32,
    /// Walkthroughs opened this session, which distinguishes one run's mark ids
    /// from the last one's.
    ///
    /// A tour opened while the previous one's strokes are still settling would
    /// otherwise reuse its ids, and the terminal would read the new marks as
    /// the old ones mid-draw.
    pub walkthrough_runs_opened: u32,
    /// Counter bumped every time the active theme changes.
    ///
    /// Every pooled surface paints theme colors, so a page buffered in the
    /// terminal goes stale the moment the theme does. The pool content versions
    /// hash this in, which is what makes a `:theme` switch or a saved config
    /// refill them instead of gliding old-theme pixels back onto the screen.
    pub theme_epoch: u64,
    /// Counts the changes to what a pane paints from outside its display map.
    ///
    /// A pane's own content is answered by
    /// [`DisplaySnapshot::paint_version`](crate::display_map::DisplaySnapshot::paint_version),
    /// but the theme and the settings the renderer reads straight off this
    /// struct reach the screen without passing through any display layer.
    /// Without this count, a cache keyed on the snapshot alone holds a pane
    /// still through a theme switch.
    ///
    /// Distinct from [`Self::theme_epoch`], which answers the narrower question
    /// of whether the theme itself moved and is hashed into the pooled page
    /// versions.
    pub paint_generation: u64,
    /// How many panes this session has actually painted, as opposed to
    /// replayed.
    ///
    /// The whole point of the cache is a paint that does not happen, which
    /// leaves no trace in the frame it skipped. Counting is what lets a test
    /// say the skip occurred rather than that the output happened to match.
    pub pane_paints: u64,
    /// How many pane paints this session captured for a later replay.
    ///
    /// A pane skips the capture through a run of frames that move its key, and
    /// a copy that does not happen leaves no trace either.
    pub pane_captures: u64,
    /// How many pane replays this session left to the cells a held capture had
    /// already put back into the frame buffer.
    ///
    /// A copy that does not happen leaves no trace in the frame either, which
    /// is why a test counts it.
    pub pane_replays_held: u64,
    /// How many key presses derived a keymap lookup.
    ///
    /// Whether a press consults the keymap is otherwise invisible, since the
    /// derivation only costs time. Counting it is what lets a test say the
    /// busiest keys still skip it.
    #[cfg(any(test, feature = "test-support"))]
    pub keymap_lookups: std::cell::Cell<u64>,
    /// How many times an editor's selection set was copied for an undo group.
    ///
    /// A copy nobody reads costs only time, so a test needs the count to say
    /// that an action which edits nothing stops paying for one.
    #[cfg(any(test, feature = "test-support"))]
    pub selection_snapshots: std::cell::Cell<u64>,
    /// How many times the focused mode was resolved.
    ///
    /// Resolving walks the modal stack and clones a pane-tree view, and costs
    /// nothing else, so a test needs the count to say the key guards ask once
    /// rather than once each.
    #[cfg(any(test, feature = "test-support"))]
    pub focused_mode_reads: std::cell::Cell<u64>,
    /// How many times the completion popup's geometry was computed.
    ///
    /// Computing it locks the focused buffer to read the match prefix and
    /// measures every visible label, and the frame has two consumers, so a test
    /// needs the count to say the frame lays out once rather than once each.
    #[cfg(any(test, feature = "test-support"))]
    pub completion_layouts: std::cell::Cell<u64>,
    /// The editor chrome resolved from [`Self::theme`], rebuilt by
    /// render's `refresh_chrome` when the theme has been replaced.
    ///
    /// Keyed on the theme's identity rather than [`Self::theme_epoch`], because
    /// the epoch tracks pooled-surface staleness rather than the theme itself.
    pub chrome: Option<(Arc<crate::theme::Theme>, ResolvedChrome)>,
    /// The palettes the minimap strips declare beside
    /// [`Self::minimap_class_table`]'s own, or `None` while the minimap is off.
    ///
    /// Every strip of a kind declares the same palette, so the palettes are kept
    /// rather than built again per frame.
    ///
    /// Keyed on the theme's identity, the way [`Self::chrome`] is keyed. That
    /// covers the class table too, since a config install replaces
    /// [`Self::theme`] and [`Self::minimap_class_table`] together.
    pub minimap_palettes: Option<emit::MinimapPalettes>,
    /// Monotonic source of the `content_id`s naming minimap content stores on the
    /// terminal, global so ids stay unique across workspaces.
    pub(crate) minimap_next_content_id: u32,
    /// Whether any visible strip's chunked build has lines left to summarize,
    /// recomputed by [`Self::emit_minimap`]. Keeps the run loop's frame timer
    /// firing so idle frames drive the build to completion.
    pub minimap_build_pending: bool,
    /// Whether a visible run or terminal fed output since the last frame tick, so
    /// the tick repaints once rather than the output arm repainting per PTY chunk.
    /// A terminal that changed its title sets it too, visible or not.
    pub pty_dirty: bool,
    /// Wall-clock seconds an in-flight LSP work-done spinner has animated, mapped
    /// to a [`SPINNER_FRAMES`] glyph by [`spinner_phase`]. Advanced by the frame
    /// tick while progress is live and reset to zero when it ends, so each fresh
    /// progress starts at frame zero.
    pub spinner_clock: f32,
    /// Syntax-scope palette the minimap strips declare and their run summaries
    /// index, resolved from [`Self::theme`].
    pub minimap_class_table: crate::minimap::ClassTable,
}

impl Stoat {
    #[cfg(any(test, feature = "test-support"))]
    pub fn active_keys_for_mode(
        &self,
        mode: &str,
    ) -> Vec<(&keymap::CompiledKey, &[ResolvedAction])> {
        let state = StoatKeymapState::from_stoat(self).with_mode(mode);
        self.keymap.active_keys(&state)
    }

    pub fn active_bindings_for_current_mode(&self) -> Vec<(String, Vec<ResolvedAction>)> {
        let state = StoatKeymapState::from_stoat(self);
        self.keymap
            .active_bindings(&state)
            .into_iter()
            .map(|(label, actions)| (label, actions.to_vec()))
            .collect()
    }

    pub fn new(executor: Executor, cli_settings: Settings, initial_git_root: PathBuf) -> Self {
        Self::new_with_user_config(
            executor,
            cli_settings,
            initial_git_root,
            None,
            Vec::new(),
            None,
        )
    }

    /// Construct a [`Stoat`], layering `user_config` over the embedded default
    /// when it parses.
    ///
    /// `user_config` is the raw text of the user's `config.stcfg` (located via
    /// [`user_config_path`](crate::user_config_path)), or [`None`] to use only the
    /// built-in default. A user source that parses without errors ranks ahead of
    /// the embedded config, which still supplies every key and setting the user
    /// never mentions. A source whose only errors sit in `command` items applies
    /// with those items left out. A transient status then names the first
    /// error by its line. Any other source that fails to parse is discarded in
    /// favor of the embedded default, logged, and surfaced as a transient
    /// status message. CLI settings layer over the resolved config either way.
    ///
    /// `user_themes` are `(stem, JSON)` pairs of VSCode color themes from the
    /// user's theme dir. They join the pool after the built-in themes and before
    /// the user config's own `theme` blocks. One that fails to parse is skipped
    /// and surfaced in the same transient status.
    ///
    /// `env_theme` is the theme named by the environment (stoatty exports its
    /// own theme as `STOAT_THEME` so a child stoat matches the terminal). It
    /// applies only when neither `cli_settings` nor the user config names a
    /// theme, so an explicit choice always outranks the inherited one. A name
    /// matching no theme block is ignored with a warning, leaving the default
    /// theme in place, since the environment is inherited rather than chosen.
    pub fn new_with_user_config(
        executor: Executor,
        cli_settings: Settings,
        initial_git_root: PathBuf,
        user_config: Option<String>,
        user_themes: Vec<(String, String)>,
        env_theme: Option<String>,
    ) -> Self {
        // The parse errors wait for the command errors of the same source. One
        // status then names the first error of either kind.
        let (config, parse_errors, config_error) = match user_config.as_deref() {
            Some(source) => match stoat_config::parse(source) {
                (parsed, errors) if errors.is_empty() => (parsed, errors, None),
                (Some(parsed), errors) => {
                    tracing::error!(
                        "user config has errors; applying the items that parse: {}",
                        stoat_config::format_errors(source, &errors)
                    );
                    (Some(parsed), errors, None)
                },
                (None, errors) => {
                    tracing::error!(
                        "user config parse failed; using built-in defaults: {}",
                        stoat_config::format_errors(source, &errors)
                    );
                    (
                        None,
                        Vec::new(),
                        Some("user config parse failed; using built-in defaults".to_string()),
                    )
                },
            },
            None => (None, Vec::new(), None),
        };
        let embedded = embedded_config();

        // Retaining the sources lets a mid-session reload rebuild the identical
        // pool without re-reading the theme directory, and lets a theme already
        // converted stay converted across the reload.
        let imported_themes: Vec<Arc<VscodeSource>> = {
            vscode_theme::builtin_sources()
                .into_iter()
                .chain(user_themes)
                .map(|(stem, source)| Arc::new(VscodeSource::new(stem, source)))
                .collect()
        };

        let ConfigArtifacts {
            keymap,
            unknown_actions,
            settings,
            theme,
            theme_pool,
            syntax_styles,
            minimap_class_table,
            commands,
            command_errors,
        } = build_config_artifacts(
            config,
            user_config.as_deref(),
            embedded,
            &imported_themes,
            cli_settings.clone(),
            env_theme,
        );
        let config_error = config_error.or_else(|| {
            let source = user_config.as_deref()?;
            config_errors_status(source, parse_errors, command_errors)
        });

        let highlight_retention = settings
            .highlight_retention
            .unwrap_or(DEFAULT_HIGHLIGHT_RETENTION);
        tracing::info!(
            target: "stoat::app",
            highlight_retention,
            configured = settings.highlight_retention.is_some(),
            "highlight retention: caching syntax trees and token sets for hidden buffers"
        );
        apply_log_level(&settings);

        let language_registry = Arc::new(LanguageRegistry::standard());
        syntax_theme::install_highlight_maps(&language_registry, &syntax_styles);

        // Built before the first workspace, since an editor needs it at
        // construction to wake the run loop when its background rewrap settles.
        let redraw_notify = Arc::new(tokio::sync::Notify::new());
        let drain_notify = Arc::new(tokio::sync::Notify::new());

        let mut workspaces = SlotMap::with_key();
        let workspace = Workspace::new(initial_git_root.clone(), &executor, redraw_notify.clone());
        let active_workspace = workspaces.insert(workspace);
        workspaces[active_workspace].id = active_workspace;

        let (pty_tx, pty_rx) = tokio::sync::mpsc::channel(256);
        let (agent_event_tx, agent_event_rx) = tokio::sync::mpsc::channel(256);
        let (agent_control_tx, agent_control_rx) = tokio::sync::mpsc::channel(256);
        let (window_ipc_tx, window_ipc_rx) = tokio::sync::mpsc::unbounded_channel();
        let (diff_refresh_tx, diff_refresh_rx) = tokio::sync::mpsc::channel(256);
        let (signature_help_tx, signature_help_rx) = tokio::sync::mpsc::channel(256);
        let (workspace_autosave_tx, workspace_autosave_rx) = tokio::sync::mpsc::channel(256);
        let (windows_save_tx, windows_save_rx) = tokio::sync::mpsc::channel(256);
        let (code_search_query_tx, code_search_query_rx) = tokio::sync::mpsc::channel(256);
        let (index_external_edit_tx, index_external_edit_rx) = tokio::sync::mpsc::channel(256);
        let (follow_tx, follow_rx) = tokio::sync::mpsc::channel(256);
        let (live_reload_tx, live_reload_rx) = tokio::sync::mpsc::channel(256);
        let (auto_reload_tx, auto_reload_rx) = tokio::sync::mpsc::channel(1);
        // Dropped at once, leaving the channel closed until `set_stoatty_rx`
        // installs the UI thread's end. Closed is the truthful state for a
        // process that has no UI thread to hear from.
        let (_, stoatty_rx) = tokio::sync::mpsc::unbounded_channel::<Option<StoattyPeer>>();
        let (_, attached_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (_, cell_pixels_rx) = tokio::sync::mpsc::unbounded_channel::<Option<(u16, u16)>>();

        let env_host: Arc<dyn EnvHost> = Arc::new(LocalEnv);
        let home = env_host.var("HOME").map(PathBuf::from);

        let mut stoat = Self {
            surface: Surface::default(),
            windows: Windows::new(),
            fallback_mode: "normal".into(),
            frame_mode: String::new(),
            user_vars: std::collections::HashMap::new(),
            executor,
            keymap,
            commands: Arc::new(commands),
            settings,
            cli_settings,
            theme: Arc::new(theme),
            theme_pool,
            imported_themes,
            modal_zoom: std::collections::BTreeMap::new(),
            diff_soften: 0,
            diff_syntax: true,
            diff_bold: false,
            diff_underline: false,
            git_status_view: StatusView::Changes,
            modal_split: std::collections::BTreeMap::new(),
            commits_split: None,
            command_palette: None,
            palette_held: None,
            help: None,
            file_finder: None,
            finder_path_cache: None,
            finder_path_epoch: 0,
            symbol_finder: None,
            workspace_picker: None,
            git_status: None,
            job_glance: None,
            job_list: None,
            job_submit: false,
            commit_preview: None,
            checkout_confirm: None,
            table_drop: None,
            quit_all_confirm: None,
            jumplist_picker: None,
            walkthrough_picker: None,
            query_finder: None,
            pane_finder: None,
            diagnostics_picker: None,
            commit_picker: None,
            location_picker: None,
            last_picker_action: None,
            code_search: None,
            split_selection_input: None,
            filter_selections_input: None,
            macro_recording: None,
            pending_macro_replay: None,
            shell_input: None,
            shell_host: Arc::new(crate::host::LocalShell),
            terminal_host: Arc::new(crate::host::LocalTerminalHost),
            persistence_disabled: false,
            language_registry,
            syntax_styles,
            workspaces,
            active_workspace,
            global_holder: None,
            global_scope: None,
            global_focus: false,
            global_deferred: Vec::new(),
            term_routes: std::collections::HashMap::new(),
            global_respawn_pending: false,
            badges: BadgeTray::new(),
            pty_tx,
            pty_rx,
            agent_event_tx,
            agent_event_rx,
            agent_control_tx,
            agent_control_rx,
            window_ipc_tx,
            window_ipc_rx,
            stoatty_rx,
            attached_rx,
            terminal_reported: false,
            remote_pending: false,
            cell_pixels_rx,
            window_ipc_connected: false,
            window_memory: WindowMemory::Off,
            zoom_claimed: false,
            redraw_notify,
            drain_notify,
            parse_notify: Arc::new(tokio::sync::Notify::new()),
            shutdown_notify: Arc::new(tokio::sync::Notify::new()),
            #[cfg(feature = "perf")]
            perf: crate::perf::PerfStats::default(),
            pending_changed_file_jump: None,
            pending_conflict_file: None,
            git_jobs: GitJobs::default(),
            pending_diff_nav_jump: None,
            pending_code_search: None,
            code_search_debounce: None,
            code_search_query_tx,
            code_search_query_rx,
            pending_diff_warm: None,
            syntax_highlight: true,
            minimap_override: None,
            tab_bar_override: None,
            pane_fade_override: None,
            line_numbers_override: None,
            window_focused: true,
            lsp_status_pinned: false,
            key_hints_visible: false,
            screen_hints_hidden: false,
            hints_cache: None,
            inlay_hints_enabled: false,
            pending_inlay_hint_request: Pending::default(),
            last_inlay_hint_key: None,
            pending_document_highlight_request: Pending::default(),
            last_document_highlight_key: None,
            seen_document_highlight_key: None,
            blame_rest: Pending::default(),
            last_blame_rest: None,
            pending_blame_parent: Pending::default(),
            pull_diagnostic_result_ids: std::collections::HashMap::new(),
            pending_pull_diagnostics: std::collections::HashMap::new(),
            last_pull_diagnostic_key: std::collections::HashMap::new(),
            pending_semantic_tokens: Pending::default(),
            last_semantic_tokens_key: None,
            pending_folding_ranges: Pending::default(),
            last_folding_range_key: None,
            render_tick: 0,
            completion_layout: None,
            pending_message: None,
            pending_message_kind: MessageKind::Alert,
            pending_message_deadline: None,
            pending_message_expiry: None,
            badge_expiry: None,
            walkthrough_exit_timer: None,
            cmd_tick: None,
            cmd_tick_due: None,
            wheel_binding_last: None,
            button_repeat: None,
            click: None,
            double_press: None,
            wheel_line_remainder: 0.0,
            change_walk_wrap: true,
            pending_count: None,
            pending_find: None,
            pending_mark: None,
            global_marks: std::collections::HashMap::new(),
            pending_goto_word: None,
            pending_goto_word_input: String::new(),
            pending_goto_word_extend: None,
            pending_replace: false,
            pending_surround_add: false,
            pending_surround_replace: SurroundReplaceStage::Idle,
            pending_surround_delete: false,
            pending_surround_count: 1,
            pending_textobject_select: None,
            search_input: None,
            input_view: None,
            view_returned: false,
            current_insert_run: None,
            restore_cursor: false,
            group_held_for_insert: false,
            auto_indent_cursors: Vec::new(),
            registers: register::RegisterStore::new(),
            pending_register_select: false,
            selected_register: None,
            command_register: None,
            pending_insert_register: false,
            replaying_registers: Vec::new(),
            editor_drag: None,
            terminal_drag: None,
            pool_pointer: None,
            hover_cell: None,
            hover_diag: None,
            conflict_hover: None,
            divider_drag: None,
            modal_separator_drag: None,
            commits_separator_drag: false,
            minimap_drag: None,
            lsp_workspace: active_workspace,
            lsp_opened: std::collections::HashSet::new(),
            lsp_drain_hosts: Vec::new(),
            lsp_drain_buffers: Vec::new(),
            lsp_file_watchers: std::collections::HashMap::new(),
            lsp_buffer_versions: std::collections::HashMap::new(),
            lsp_pending_changes: std::collections::HashMap::new(),
            auto_reload_poll: None,
            auto_reload_tx,
            auto_reload_rx,
            lsp_doc_versions: std::collections::HashMap::new(),
            lsp_last_delivered_text: Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            lsp_last_delivered_buffer_version: Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            diagnostics: crate::diagnostics::DiagnosticSet::new(),
            last_motion: None,
            fs_host: Arc::new(LocalFs),
            fs_watch_host: Arc::new(NoopFsWatcher::new()),
            watched_roots: std::collections::HashMap::new(),
            left_tree_timer: None,
            fs_watch_backlog: std::collections::VecDeque::new(),
            pending_diff_refresh: None,
            diff_refresh_tx,
            diff_refresh_rx,
            workspace_autosave_tx,
            workspace_autosave_rx,
            windows_save_tx,
            windows_save_rx,
            pending_file_opens: Vec::new(),
            pending_auto_reloads: Vec::new(),
            index_pending_external_edits: std::collections::HashSet::new(),
            index_external_edit_timer: None,
            ignored_dir_cache: std::collections::HashMap::new(),
            ignored_dir_root: PathBuf::new(),
            index_external_edit_tx,
            index_external_edit_rx,
            follow_pending: None,
            follow_timer: None,
            follow_tx,
            follow_rx,
            live_reload_pending: std::collections::HashSet::new(),
            live_reload_timer: None,
            live_reload_tx,
            live_reload_rx,
            git_host: Arc::new(LocalGit::new()),
            duck_host: Arc::new(LocalDuck::new()),
            table_clock: Some(table::monotonic),
            scan_limits: ScanLimits::default(),
            env_host,
            home,
            lsp_registry: crate::lsp::registry::LspRegistry::new(),
            lsp_auto_spawn: false,
            lsp_spawn_failed: std::collections::HashMap::new(),
            lsp_spawn_deferred: None,
            pending_lsp_host: Arc::new(std::sync::Mutex::new(Vec::new())),
            env_auto_load: false,
            diff_warm_auto: false,
            follow_changes: false,
            live_reload: false,
            agent_socket_dir: None,
            serve_agent_sockets: false,
            session_log: None,
            agent_servers: std::collections::HashMap::new(),
            view_watchers: Vec::new(),
            pending_env: Arc::new(std::sync::Mutex::new(Vec::new())),
            command_runs: Vec::new(),
            command_events: Arc::new(std::sync::Mutex::new(Vec::new())),
            cli_specs: std::collections::HashMap::new(),
            pending_workspace_restores: Arc::new(std::sync::Mutex::new(Vec::new())),
            start_open: None,
            pending_workspace_saves: std::collections::HashMap::new(),
            windows_save_gate: Arc::default(),
            pending_workspace_autosave: None,
            pending_windows_save: None,
            last_session_snapshot: None,
            pool_settle: None,
            clipboard_host: Arc::new(crate::host::NoopClipboard),
            diff_cache: Arc::new(std::sync::Mutex::new(crate::diff_cache::DiffCache::new(
                256,
            ))),
            base_highlights_cache: Arc::new(std::sync::Mutex::new(
                crate::workspace::diff::BaseHighlightMemo::default(),
            )),
            lsp_progress: crate::lsp::progress::LspProgressMap::new(),
            lsp_server_list: crate::lsp::status_servers::LspServerList::default(),
            lsp_message: None,
            pending_lsp_jump: LabeledPending::default(),
            pending_hover_request: Pending::default(),
            pending_hover: None,
            blame_card: None,
            pending_signature_help_request: Pending::default(),
            pending_signature_help_timer: None,
            signature_help_tx,
            signature_help_rx,
            pending_signature_help: None,
            last_signature_help_key: None,
            pending_code_action_request: Pending::default(),
            pending_code_action_picker: None,
            pending_code_action_resolve: StampedPending::default(),
            pending_prepare_rename: Pending::default(),
            rename_input: None,
            table_name_input: None,
            pending_rename: StampedPending::default(),
            pending_symbol_picker_request: Pending::default(),
            pending_symbol_picker: None,
            pending_workspace_symbol_request: Pending::default(),
            pending_format_request: StampedPending::default(),
            pending_format_on_save: Vec::new(),
            pending_saves: Vec::new(),
            quit_after_save: None,
            quit_requested: false,
            pending_completion: None,
            completion_preview: None,
            completion_generation: 0,
            pending_completion_request: Pending::default(),
            pending_narrow: None,
            pending_completion_resolve: Pending::default(),
            pending_completion_accept: StampedPending::default(),
            last_completion_signature: None,
            completion_context: None,
            active_snippet: None,
            version_info: "unknown",
            apc_tx: None,
            frame_batches: None,
            passthrough: None,
            passthrough_link: None,
            stoatty: false,
            stoatty_protocol: 0,
            walkthrough_runs_opened: 0,
            theme_epoch: 0,
            paint_generation: 0,
            pane_paints: 0,
            pane_captures: 0,
            pane_replays_held: 0,
            #[cfg(any(test, feature = "test-support"))]
            keymap_lookups: std::cell::Cell::new(0),
            #[cfg(any(test, feature = "test-support"))]
            selection_snapshots: std::cell::Cell::new(0),
            #[cfg(any(test, feature = "test-support"))]
            focused_mode_reads: std::cell::Cell::new(0),
            #[cfg(any(test, feature = "test-support"))]
            completion_layouts: std::cell::Cell::new(0),
            chrome: None,
            minimap_palettes: None,
            minimap_next_content_id: 0,
            minimap_build_pending: false,
            pty_dirty: false,
            spinner_clock: 0.0,
            minimap_class_table,
        };

        if let Some(message) = config_error {
            stoat.set_status(message);
        }
        stoat.raise_config_actions_badge(&unknown_actions);

        stoat
    }

    /// Re-resolve the user config from `source` and swap the running keymap,
    /// settings, theme, and theme-derived tables.
    ///
    /// A source that fails to parse leaves everything as it was and reports the
    /// failure. Falling back to the built-in defaults is right at startup, where
    /// there is nothing to lose, but mid-session it would tear down a working
    /// setup over a half-typed edit. A source whose only errors sit in
    /// `command` items applies with those items left out, and the status names
    /// the first error by its line.
    ///
    /// CLI overrides are re-applied on top, so a flag passed at launch keeps
    /// outranking the file. Runtime state (open buffers, the current mode, user
    /// variables) is untouched, but the loaded help of each `cli` command drops,
    /// because a reloaded command may wrap another tool. Settings read per use
    /// follow the new values immediately, while those consumed once at launch
    /// (mouse capture, the terminal shell, direnv) wait for the next start.
    pub fn reload_user_config(&mut self, source: &str) {
        let (config, errors) = stoat_config::parse(source);
        let Some(config) = config else {
            tracing::error!(
                "config reload parse failed; keeping the current config: {}",
                stoat_config::format_errors(source, &errors)
            );
            self.set_status("config parse failed; keeping the current config");
            return;
        };
        if !errors.is_empty() {
            tracing::error!(
                "config reload has errors; applying the items that parse: {}",
                stoat_config::format_errors(source, &errors)
            );
        }

        let ConfigArtifacts {
            keymap,
            unknown_actions,
            settings,
            theme,
            theme_pool,
            syntax_styles,
            minimap_class_table,
            commands,
            command_errors,
        } = build_config_artifacts(
            Some(config),
            Some(source),
            embedded_config(),
            &self.imported_themes,
            self.cli_settings.clone(),
            None,
        );

        self.keymap = keymap;
        self.commands = Arc::new(commands);
        self.cli_specs.clear();
        self.settings = settings;
        apply_log_level(&self.settings);
        self.theme = Arc::new(theme);
        self.theme_pool = theme_pool;
        self.syntax_styles = syntax_styles;
        self.minimap_class_table = minimap_class_table;

        syntax_theme::install_highlight_maps(&self.language_registry, &self.syntax_styles);
        self.recolor_syntax();
        // The theme, the syntax styles, and the settings the renderer reads
        // directly all just moved, and a parse failure returned above without
        // touching any of them.
        self.paint_generation += 1;
        self.raise_config_actions_badge(&unknown_actions);
        match config_errors_status(source, errors, command_errors) {
            None => self.set_status("config reloaded"),
            Some(status) => self.set_status(status),
        }
    }

    /// Give the colors of [`Self::syntax_styles`] to everything that holds
    /// others.
    ///
    /// The tokens of a buffer hold theme keys, so they take the style table at
    /// once, with no parse and no request to a server. A diff's base text and a
    /// commit's patch hold resolved colors, so these build again off the run
    /// loop. A diff shows its old colors until then.
    pub fn recolor_syntax(&mut self) {
        let interner = self.syntax_styles.interner.clone();
        for (_, ws) in self.workspaces.iter_mut() {
            ws.buffers.swap_token_interners(&interner);
            ws.structured.swap_token_interners(&interner);
            for editor in ws.editors.values_mut() {
                editor.display_map.swap_style_interner(&interner);
            }
            ws.recolor_diffs();

            // A preview session bakes its per-line styles at build, so the
            // cached ones and any build already in flight carry the old theme.
            for commits in ws.commit_lists.values_mut() {
                commits.preview_sessions.clear();
                commits.pending_preview = None;
                commits.requested_preview = None;
            }
        }

        if let Some(picker) = self.commit_picker.as_mut() {
            picker.preview_sessions.clear();
            picker.pending_preview = None;
            picker.requested_preview = None;
        }
        if let Some(panel) = self.git_status.as_mut() {
            panel.invalidate_stack();
        }
        crate::commit_preview::reload(self);

        self.theme_epoch += 1;
    }

    /// Stand up the notice that the config binds `unknown_actions`, replacing
    /// whatever the previous config raised.
    ///
    /// A stale binding is a standing fault. The key does nothing every time
    /// the user presses it, and a timed status message retires long before the
    /// user meets that key. The badge stays until a reload finds the config
    /// repaired, which an empty `unknown_actions` expresses by leaving none.
    ///
    /// The label names the verbs, so the user finds each binding without the
    /// log. A badge paints one label line, so past three names the list ends
    /// in `, ...`. The log names every one, and `:logs` opens it.
    fn raise_config_actions_badge(&mut self, unknown_actions: &[String]) {
        const SHOWN: usize = 3;

        self.badges
            .remove_by_source(crate::badge::BadgeSource::ConfigActions);
        if unknown_actions.is_empty() {
            return;
        }

        let label = match unknown_actions {
            [name] => format!("config binds unknown action {name}"),
            names => {
                let shown = names[..names.len().min(SHOWN)].join(", ");
                let more = if names.len() > SHOWN { ", ..." } else { "" };
                format!(
                    "config binds {} unknown actions: {shown}{more}",
                    names.len()
                )
            },
        };
        self.badges.insert(crate::badge::Badge {
            source: crate::badge::BadgeSource::ConfigActions,
            anchor: crate::badge::Anchor::BottomRight,
            state: crate::badge::BadgeState::Error,
            label,
            detail: None,
        });
    }

    /// Look up a previously-cached diff by content hashes plus
    /// language. Returns the serialized hunk payload on cache hit, or
    /// `None` on miss. Called by the viewport-socket diff RPC handler
    /// to translate `ToMain::DiffRequest` into `ToViewport::DiffResponse`.
    pub fn handle_diff_lookup(&self, key: &crate::diff_cache::DiffCacheKey) -> Option<Vec<u8>> {
        let mut cache = self.diff_cache.lock().expect("diff_cache poisoned");
        let (hunks, _move_aware) = cache.lookup(key)?;
        Some(crate::diff_cache::serialize_hunks(&hunks))
    }

    /// Shared handle on the in-memory diff cache. A diff build inserts its
    /// post-extraction hunks here so subsequent
    /// [`Stoat::handle_diff_lookup`] calls hit instead of recomputing.
    pub fn diff_cache(&self) -> Arc<std::sync::Mutex<crate::diff_cache::DiffCache>> {
        self.diff_cache.clone()
    }

    /// Enable the stoatty smooth-scroll APC path.
    ///
    /// `apc_tx` is the ordered channel the app loop pushes the main window's APC
    /// byte batches onto for the UI thread to write after each frame. The bin
    /// layer calls this once at startup, before [`Self::run`].
    ///
    /// The installed sender is stamped with the main window, and keeps the
    /// channel an earlier [`Self::set_window_apc_tx`] installed.
    pub fn set_apc_tx(&mut self, apc_tx: UnboundedSender<Vec<u8>>) {
        let mut sender = ApcSender::new(apc_tx);
        sender.extended = self.apc_tx.take().and_then(|installed| installed.extended);
        self.apc_tx = Some(sender);
    }

    /// Install the channel an Extended Window's APC batches ride.
    ///
    /// The channel goes on the sender [`Self::set_apc_tx`] installed, so this
    /// is called after it, and before it this does nothing.
    pub fn set_window_apc_tx(&mut self, tx: UnboundedSender<ApcBatch>) {
        if let Some(sender) = &mut self.apc_tx {
            sender.extended = Some(tx);
        }
    }

    /// Install the app's ends of the `:ssh` and `:mosh` passthrough plumbing.
    ///
    /// The bin layer creates the slot and the control channel before spawning
    /// the UI thread, which needs the other ends, and hands these over once the
    /// app exists. Left uncalled, both commands refuse for want of a terminal
    /// to give away.
    pub fn set_passthrough_link(&mut self, link: ssh::PassthroughLink) {
        self.passthrough_link = Some(link);
    }

    /// Listen for the UI thread's report of the startup ident handshake.
    ///
    /// The bin layer creates the channel before spawning that thread and hands
    /// this end over once the app exists. Left uncalled, [`Self::stoatty`] stays
    /// false for the process's life, which is what a headless or embedded run
    /// wants.
    pub fn set_stoatty_rx(&mut self, stoatty_rx: UnboundedReceiver<Option<StoattyPeer>>) {
        self.stoatty_rx = stoatty_rx;
    }

    /// Listen for a client attaching to this session.
    ///
    /// Installed by an attach server, which is the only thing that reports one.
    /// Left uncalled, the channel stays closed and nothing ever re-declares the
    /// terminal, which is right for a session no client attaches to.
    pub fn set_attached_rx(&mut self, attached_rx: UnboundedReceiver<()>) {
        self.attached_rx = attached_rx;
    }

    /// Listen for the UI thread's reports of the tty's cell pixel size.
    ///
    /// Handed over the same way and for the same reason as
    /// [`Self::set_stoatty_rx`]: the ui thread owns the tty. Left uncalled,
    /// [`Surface::cell_pixels`] stays absent, which is what a run with no terminal
    /// under it should see.
    pub fn set_cell_pixels_rx(&mut self, cell_pixels_rx: UnboundedReceiver<Option<(u16, u16)>>) {
        self.cell_pixels_rx = cell_pixels_rx;
    }

    /// Connect to stoatty's window-event socket at `socket`, if set, so the
    /// focus, resize, close, and pointer events of the Extended Windows reach
    /// this process.
    ///
    /// A detached reader task forwards decoded events over the channel
    /// [`Self::run`] drains. A `None` path (not launched from stoatty, or over
    /// ssh) leaves the connection closed and the Extended Windows unavailable.
    pub fn set_window_ipc(&mut self, socket: Option<PathBuf>) {
        let Some(path) = socket else {
            return;
        };
        let tx = self.window_ipc_tx.clone();
        self.executor.spawn(connect_window_ipc(path, tx)).detach();
    }

    /// Record the `rows` by `cols` grid stoatty reported for terminal pool
    /// `pool`, which sizes that pane's emulator from the next frame on.
    ///
    /// The pool id is the index of the split pane it draws. An id from
    /// [`GLOBAL_PANE_INDEX_BASE`] up sizes a pane of the seated window's global
    /// column. A report that names no split pane showing a terminal or an agent
    /// raced a close or a view change, and does nothing. So does a grid with no
    /// cells, since an emulator holds at least one.
    pub fn handle_pool_sized(&mut self, pool: u32, cols: u16, rows: u16) -> UpdateEffect {
        if rows == 0 || cols == 0 {
            return UpdateEffect::None;
        }
        if self.global_scope.is_none()
            && (GLOBAL_PANE_INDEX_BASE..non_pane_pool::BASE).contains(&pool)
        {
            return self
                .in_global(|stoat| stoat.handle_pool_sized(pool, cols, rows))
                .unwrap_or(UpdateEffect::None);
        }

        let ws = self.active_workspace_mut();
        let term_id = ws
            .panes
            .split_panes()
            .find_map(|(_, pane)| match pane.view {
                View::Terminal(id) | View::Agent(id)
                    if pane.index == pool && pane.placement == Placement::Split =>
                {
                    Some(id)
                },
                _ => None,
            });
        let Some(term_id) = term_id else {
            return UpdateEffect::None;
        };

        let grid = (rows, cols);
        match ws.term_pool_grids.insert(term_id, grid) == Some(grid) {
            true => UpdateEffect::None,
            false => UpdateEffect::Redraw,
        }
    }

    /// Flip the syntax coloring of whichever diff surface is on screen, or do
    /// nothing where none is.
    ///
    /// The diff view and the commits screen both answer, because both paint
    /// their rows through the same painter and read the same flag. One key
    /// therefore means one thing wherever a diff is in front of the reader.
    ///
    /// Backs [`stoat_action::DiffSyntax`], which the command line runs
    /// whatever is on screen. Elsewhere there is nothing to toggle, so the flag
    /// holds and the frame is left alone.
    pub fn handle_diff_syntax_toggle(&mut self) -> UpdateEffect {
        if !self.on_a_diff_surface() {
            return UpdateEffect::None;
        }
        self.diff_syntax = !self.diff_syntax;
        UpdateEffect::Redraw
    }

    /// Flip the bold of every change span on whichever diff surface is on
    /// screen, or do nothing where none is.
    ///
    /// Backs [`stoat_action::DiffBold`]. The command line runs it whatever is
    /// on screen, so the flag defends its own scope exactly as
    /// [`Self::handle_diff_syntax_toggle`] does.
    pub fn handle_diff_bold_toggle(&mut self) -> UpdateEffect {
        if !self.on_a_diff_surface() {
            return UpdateEffect::None;
        }
        self.diff_bold = !self.diff_bold;
        UpdateEffect::Redraw
    }

    /// Flip the underline of every change span on whichever diff surface is on
    /// screen, or do nothing where none is.
    ///
    /// Backs [`stoat_action::DiffUnderline`]. The command line runs it
    /// whatever is on screen, so the flag defends its own scope exactly as
    /// [`Self::handle_diff_syntax_toggle`] does.
    pub fn handle_diff_underline_toggle(&mut self) -> UpdateEffect {
        if !self.on_a_diff_surface() {
            return UpdateEffect::None;
        }
        self.diff_underline = !self.diff_underline;
        UpdateEffect::Redraw
    }

    /// Whether the screen in front of the reader paints diff rows, which is
    /// what the styling dials act on.
    ///
    /// The diff view, the changes view, a data diff, and the commits screen
    /// qualify. A commit preview runs the diff view's own row painter, so a
    /// dial stepped on either shows on both.
    pub fn on_a_diff_surface(&self) -> bool {
        matches!(
            keymap_state::view_predicate(self.active_workspace()),
            Some("diff" | "commits" | "diff_changes" | "data_diff")
        )
    }

    /// Inject the version string the `ShowVersion` action reports. The binary
    /// passes its build-stamped `VERSION_INFO`. Tests leave the default.
    pub fn set_version_info(&mut self, info: &'static str) {
        self.version_info = info;
    }

    /// The active minimap mode, resolving the runtime visibility override
    /// against the `editor.minimap` setting.
    ///
    /// [`Self::minimap_override`] `Some(false)` forces [`MinimapMode::Off`].
    /// `Some(true)` shows the setting's mode, falling back to
    /// [`MinimapMode::Single`] when the setting itself is `Off`. With no
    /// override the setting wins, defaulting to [`MinimapMode::Single`].
    ///
    /// Single mode reserves no band while no split pane shows an editor or a
    /// changes view, so a window of terminals gives every column to the panes.
    pub fn minimap_mode(&self) -> MinimapMode {
        let setting = self.settings.editor_minimap.unwrap_or(MinimapMode::Single);
        match self.minimap_override {
            Some(false) => MinimapMode::Off,
            Some(true) if setting == MinimapMode::Off => MinimapMode::Single,
            _ => setting,
        }
    }

    /// The Thumb Minimum, the fewest strip rows the minimap's viewport thumb
    /// takes, from the `editor.minimap.thumb_min_rows` setting or 2.
    ///
    /// It caps the lines one strip row stands for at the viewport's lines over
    /// it, so a lower value fits more of a long file at a smaller thumb.
    pub fn minimap_thumb_min_rows(&self) -> u32 {
        self.settings.editor_minimap_thumb_min_rows.unwrap_or(2)
    }

    /// Whether any minimap strip is currently shown.
    pub fn minimap_enabled(&self) -> bool {
        self.minimap_mode() != MinimapMode::Off
    }

    /// Flip the minimap's visibility for the session, overriding the setting.
    pub fn toggle_minimap(&mut self) {
        self.minimap_override = Some(!self.minimap_enabled());
    }

    /// Flip the focused editor's soft-wrap override.
    ///
    /// A first toggle overrides the configured `editor.wrap` mode with its
    /// opposite (wrapping the other way); a second clears the override so the
    /// editor follows the setting again.
    pub fn toggle_wrap(&mut self) {
        let flipped = match self.settings.editor_wrap.unwrap_or(WrapMode::EditorWidth) {
            WrapMode::None => WrapMode::EditorWidth,
            _ => WrapMode::None,
        };
        if let Some(editor) = focused_editor_mut(self) {
            editor.wrap_override = match editor.wrap_override {
                Some(_) => None,
                None => Some(flipped),
            };
        }
    }

    /// Swap in an alternative [`FsHost`]. The default is [`LocalFs`]; the
    /// test harness installs [`crate::host::FakeFs`] so review, open-file,
    /// and other IO paths run in-memory.
    pub fn set_fs_host(&mut self, host: Arc<dyn FsHost>) {
        self.fs_host = host;
    }

    /// Swap in an alternative [`FsWatchHost`]. The default is
    /// [`NoopFsWatcher`] (no events ever fire); the bin layer
    /// installs [`crate::host::LocalFsWatcher`] and tests install
    /// [`crate::host::FakeFsWatcher`].
    ///
    /// Arms the host's wake against [`Self::drain_notify`], so a burst that
    /// arrives while the user sits idle still reaches
    /// [`debounce::drain_fs_watch_events`]. Wiring it here rather than in
    /// [`Self::new`] is what makes it reach every host, since the one `new`
    /// installs produces no events at all.
    ///
    /// The installed host holds no watch, so every root is watched again on
    /// its next entry.
    pub fn set_fs_watch_host(&mut self, host: Arc<dyn FsWatchHost>) {
        host.set_wake(Box::new({
            let drain = self.drain_notify.clone();
            move || drain.notify_one()
        }));
        self.fs_watch_host = host;
        self.watched_roots.clear();
    }

    /// Returns the active [`FsWatchHost`].
    pub fn fs_watch_host(&self) -> &Arc<dyn FsWatchHost> {
        &self.fs_watch_host
    }

    /// Swap in an alternative [`GitHost`]. The default is [`LocalGit`];
    /// tests inject [`crate::host::FakeGit`] to drive the review flow
    /// without a real repository.
    pub fn set_git_host(&mut self, host: Arc<dyn GitHost>) {
        self.git_host = host;
    }

    /// Swap in an alternative [`DuckHost`].
    ///
    /// The default is [`LocalDuck`]. The test harness installs
    /// [`crate::host::MemoryDuckHost`] so a table's query opens no database
    /// file.
    pub fn set_duck_host(&mut self, host: Arc<dyn DuckHost>) {
        self.duck_host = host;
    }

    /// Swap in an alternative [`EnvHost`]. The default is [`LocalEnv`];
    /// the test harness installs [`crate::host::FakeEnv`] so env-var
    /// reads do not pull in real process state.
    pub fn set_env_host(&mut self, host: Arc<dyn EnvHost>) {
        self.home = host.var("HOME").map(PathBuf::from);
        self.env_host = host;
    }

    /// Returns the active [`EnvHost`].
    pub fn env_host(&self) -> &Arc<dyn EnvHost> {
        &self.env_host
    }

    /// Swap in an alternative [`crate::host::ClipboardHost`]. The default
    /// is [`crate::host::NoopClipboard`]; production binaries install
    /// [`crate::host::LocalClipboard`] (arboard-backed) and tests
    /// install [`crate::host::FakeClipboard`].
    pub fn set_clipboard_host(&mut self, host: Arc<dyn crate::host::ClipboardHost>) {
        self.clipboard_host = host;
    }

    /// Returns the active [`crate::host::ClipboardHost`].
    pub fn clipboard_host(&self) -> &Arc<dyn crate::host::ClipboardHost> {
        &self.clipboard_host
    }

    /// Swap in an alternative [`crate::host::ShellHost`]. The default
    /// is [`crate::host::LocalShell`]; the test harness installs
    /// [`crate::host::FakeShell`].
    pub fn set_shell_host(&mut self, host: Arc<dyn crate::host::ShellHost>) {
        self.shell_host = host;
    }

    /// Swap in an alternative [`LspHost`]. The default is [`NoopLsp`]
    /// (every request returns the empty success response); the test
    /// harness installs [`crate::host::FakeLsp`] so LSP-driven flows
    /// run against programmed responses.
    pub fn set_lsp_host(&mut self, host: Arc<dyn LspHost>) {
        self.lsp_registry.set_sole_client(host);
    }

    /// Enable or disable lazily spawning a real language server on the
    /// first open of a buffer whose language has a known server command.
    /// The binary enables it for a live session. Tests leave it off so
    /// the [`NoopLsp`] placeholder performs no IO.
    pub fn set_lsp_auto_spawn(&mut self, enabled: bool) {
        self.lsp_auto_spawn = enabled;
    }

    /// Enable or disable automatic direnv environment loading. Off by
    /// default so tests never spawn direnv. The binary enables it for a
    /// live session.
    pub fn set_env_auto_load(&mut self, enabled: bool) {
        self.env_auto_load = enabled;
    }

    /// Enable background diff-cache warming at workspace open. Off by default so
    /// the test harness never spawns a warm pass. The binary turns it on.
    pub fn set_diff_warm_auto(&mut self, enabled: bool) {
        self.diff_warm_auto = enabled;
    }

    /// Point the per-workspace agent sockets at `dir`, enabling both socket
    /// serving and session-environment injection for owned children.
    ///
    /// Unset by default, which leaves both off. The binary passes
    /// [`crate::run::agent_socket_bind_dir`], and the fixture harness passes a
    /// temporary directory.
    pub fn set_agent_socket_dir(&mut self, dir: PathBuf) {
        self.agent_socket_dir = Some(dir);
    }

    /// Allow [`Self::serve_term_session`] to bind listeners.
    ///
    /// Off by default, since the server task needs a live Tokio reactor. The
    /// binary and the fixture harness turn it on alongside the directory.
    pub fn set_serve_agent_sockets(&mut self, enabled: bool) {
        self.serve_agent_sockets = enabled;
    }

    /// Name the log file this session writes, which `:logs` opens.
    pub fn set_session_log(&mut self, path: PathBuf) {
        self.session_log = Some(SessionLog::new(path));
    }

    pub fn active_workspace(&self) -> &Workspace {
        &self.workspaces[self.active_workspace]
    }

    pub fn active_workspace_mut(&mut self) -> &mut Workspace {
        &mut self.workspaces[self.active_workspace]
    }

    /// Run `f` with `workspace` active, then put the active workspace back.
    ///
    /// Background work lands through this in the workspace that started it,
    /// because buffer and pane ids repeat across workspaces. Returns `None` if
    /// `workspace` closed, since nothing is left for the work to act on. The
    /// workspace that was active before the call stays active after it, unless
    /// it closed during `f`.
    pub fn in_workspace<R>(
        &mut self,
        workspace: WorkspaceId,
        f: impl FnOnce(&mut Self) -> R,
    ) -> Option<R> {
        if !self.workspaces.contains_key(workspace) {
            return None;
        }
        let front = std::mem::replace(&mut self.active_workspace, workspace);
        let result = f(self);
        if self.workspaces.contains_key(front) {
            self.active_workspace = front;
        }
        Some(result)
    }

    /// Run `f` on the first pane of the active workspace that `holds` accepts,
    /// with the layout of that pane seated, then seat the layout that was seated
    /// before.
    ///
    /// Late work lands in its pane through this, because the reader can have gone
    /// to another tab or window by then, and a [`PaneId`] is good only in its own
    /// layout. Returns `None` without a call of `f` when no pane is accepted.
    ///
    /// `f` must leave the focus and the tabs as they are, since both are the
    /// reader's and belong to the layout that is seated again after it.
    pub(crate) fn with_pane_seated<R>(
        &mut self,
        holds: impl Fn(&Pane) -> bool,
        f: impl FnOnce(&mut Self, PaneId) -> R,
    ) -> Option<R> {
        let executor = self.executor.clone();
        let ws = self.active_workspace_mut();
        let (slot, tab, pane) = match ws.pane_location(holds)? {
            ViewLocation::Pane { tab, pane } => (LayoutSlot::Main, tab, pane),
            ViewLocation::Window { window, pane } => {
                (LayoutSlot::Window(window), ws.active_tab, pane)
            },
            ViewLocation::Dock(_) => return None,
        };
        if ws.seat == slot && ws.active_tab == tab {
            return Some(f(self, pane));
        }

        let (front, front_tab, last_tab) = (ws.seat.clone(), ws.active_tab, ws.last_tab);
        ws.seat_layout(LayoutSlot::Main, &executor);
        ws.switch_tab(tab);
        ws.seat_layout(slot, &executor);

        let result = f(self, pane);

        let ws = self.active_workspace_mut();
        ws.seat_layout(LayoutSlot::Main, &executor);
        ws.switch_tab(front_tab);
        ws.last_tab = last_tab;
        ws.seat_layout(front, &executor);
        Some(result)
    }

    /// Settle [`Self::minimap_palettes`] for the theme and the dim now in force.
    ///
    /// Separate from reading them for the same reason
    /// render's `refresh_chrome` is. A caller passes `wanted` as
    /// `false` to keep them from being built at all, which is what the minimap being off means.
    pub fn refresh_minimap_palettes(&mut self, wanted: bool, dim: f32) {
        if !wanted {
            self.minimap_palettes = None;
            return;
        }
        let fresh = self
            .minimap_palettes
            .as_ref()
            .is_some_and(|palettes| palettes.built_from(&self.theme, dim));
        if fresh {
            return;
        }

        self.minimap_palettes = Some(emit::MinimapPalettes::new(
            &self.minimap_class_table,
            &self.theme,
            dim,
        ));
    }

    pub fn size(&self) -> Rect {
        self.surface.size
    }

    /// The main window's surface, whether it is seated or parked.
    fn main_surface(&self) -> &Surface {
        match self.windows.seated == MAIN_WINDOW {
            true => &self.surface,
            false => {
                &self
                    .windows
                    .get(MAIN_WINDOW)
                    .expect("the registry always holds the main window")
                    .surface
            },
        }
    }

    /// The main window's surface, whether it is seated or parked.
    ///
    /// A report that describes the terminal the process runs in writes here,
    /// since that terminal is the main window whichever window is seated.
    pub fn main_surface_mut(&mut self) -> &mut Surface {
        match self.windows.seated == MAIN_WINDOW {
            true => &mut self.surface,
            false => {
                &mut self
                    .windows
                    .get_mut(MAIN_WINDOW)
                    .expect("the registry always holds the main window")
                    .surface
            },
        }
    }

    /// Seat `window`, so [`Self::surface`] and the active workspace's
    /// [`Workspace::panes`] are its own.
    ///
    /// The outgoing window's surface parks in its entry of [`Self::windows`] and
    /// its layout parks in the active workspace. The APC sender is stamped with
    /// `window`, so a batch sent while it is seated reaches its terminal. A no-op
    /// for the seated window and for a window the registry does not hold.
    pub fn seat_window(&mut self, window: WindowId) {
        if window == self.windows.seated {
            return;
        }
        let Some(name) = self.windows.get(window).map(|entry| entry.name.clone()) else {
            return;
        };

        if let Some(outgoing) = self.windows.get_mut(self.windows.seated) {
            std::mem::swap(&mut self.surface, &mut outgoing.surface);
        }
        if let Some(incoming) = self.windows.get_mut(window) {
            std::mem::swap(&mut self.surface, &mut incoming.surface);
        }
        self.windows.seated = window;

        if let Some(tx) = &mut self.apc_tx {
            tx.window = window;
        }

        let slot = match window == MAIN_WINDOW {
            true => LayoutSlot::Main,
            false => LayoutSlot::Window(name),
        };
        let executor = self.executor.clone();
        self.active_workspace_mut().seat_layout(slot, &executor);
    }

    /// Run `f` with `window` seated, then seat the window that was seated before.
    ///
    /// One paint or one handler serves any window this way, since it reads the
    /// surface and the layout of the window seated around it. For a window the
    /// registry does not hold, `f` runs in the seated window. The window seated
    /// before the call is seated after it, unless it closed during `f`.
    pub fn in_window<R>(&mut self, window: WindowId, f: impl FnOnce(&mut Self) -> R) -> R {
        let front = self.windows.seated;
        self.seat_window(window);
        let result = f(self);
        self.seat_window(front);
        result
    }

    /// Give `window` the process's one focused pane and seat it.
    ///
    /// Outside [`Self::in_window`] the seated window is the focused one. A no-op
    /// for a window the registry does not hold.
    ///
    /// A move to another window takes the focus back from a Global Pane of the
    /// window left, and ends that window's pointer gestures and hover. The move
    /// also returns a dock focus to the split layout when its dock is gone or
    /// stands in another window, since one focus target serves every window of
    /// the workspace.
    pub fn focus_window(&mut self, window: WindowId) {
        if self.windows.get(window).is_none() {
            return;
        }
        let moved = window != self.windows.focused;
        if moved {
            self.leave_global_focus();
            self.end_pointer_gestures();
        }
        self.windows.focused = window;
        self.seat_window(window);

        if moved {
            self.active_workspace_mut().fit_dock_focus_to_seat();
        }
    }

    /// End every pointer gesture and close the hover.
    ///
    /// A gesture and a hover belong to the window that held the focus when
    /// they began, so they end when the focus leaves it. [`Self::focus_window`]
    /// calls this on a move to another window.
    fn end_pointer_gestures(&mut self) {
        self.button_repeat = None;
        self.click = None;
        self.editor_drag = None;
        self.terminal_drag = None;
        self.divider_drag = None;
        self.modal_separator_drag = None;
        self.commits_separator_drag = false;
        self.minimap_drag = None;

        self.hover_cell = None;
        self.hover_diag = None;
        self.conflict_hover = None;
        self.pending_hover = None;
        self.pending_hover_request.clear();
    }

    /// Whether the window being painted or handled holds the process's one
    /// focused pane.
    pub fn seat_has_focus(&self) -> bool {
        self.windows.seated == self.windows.focused
    }

    /// The layout slot that the seated window shows in every workspace.
    ///
    /// The active workspace holds this slot in [`Workspace::panes`], and a
    /// switch seats it in the workspace it enters.
    pub fn seated_slot(&self) -> LayoutSlot {
        self.windows
            .get(self.windows.seated)
            .map_or(LayoutSlot::Main, Window::slot)
    }

    /// Merges into the main layout of `workspace` every window layout whose
    /// window is not open.
    ///
    /// A restore calls this because a session file can hold a layout for a
    /// window that was closed or renamed while the session was not loaded, and
    /// no window would show it. A layout saved under the main window's name
    /// merges too, because the main window shows only the main layout.
    ///
    /// A call for the holder of Global Panes changes nothing.
    ///
    /// See also:
    /// - [`Workspace::merge_window_layout`] for where the merged panes land.
    /// - [`Self::window_layouts_settled`], which a restore checks first, since the start's reopen
    ///   may be about to open a window.
    pub fn merge_unopened_window_layouts(&mut self, workspace: WorkspaceId) {
        // The holder's layouts are global columns, which never merge into a
        // session layout.
        if Some(workspace) == self.global_holder {
            return;
        }

        let executor = self.executor.clone();
        let Some(ws) = self.workspaces.get_mut(workspace) else {
            return;
        };

        let unopened: Vec<String> = ws
            .window_layouts
            .keys()
            .filter(|name| {
                self.windows
                    .by_name(name)
                    .is_none_or(|id| id == MAIN_WINDOW)
            })
            .cloned()
            .collect();
        for name in unopened {
            ws.merge_window_layout(&name, &executor);
        }
    }

    /// The layout `window` shows in the shown session, seated or parked.
    ///
    /// Serves [`Self::pane_numbers`] and [`Self::focus_pane`], which reach
    /// every window without seating one. Inside [`Self::in_global`] the shown
    /// session is not the active workspace, and the holder's columns are no
    /// session layouts.
    fn window_tree(&self, window: &Window) -> Option<&PaneTree> {
        self.workspaces[self.shown_workspace()].layout_tree(&window.slot())
    }

    /// Every session pane a Pane Number reaches, in number order, so position
    /// `n - 1` holds pane `n`.
    ///
    /// The windows come in Window order, each with its split panes in layout
    /// order and then its floats. The main window counts its active tab only,
    /// as a digit reaches only what is on screen. The answer is the same
    /// whichever window is seated, and inside [`Self::in_global`]. A window
    /// never seated in the shown session has no layout there and adds nothing.
    /// A Global Pane is no session pane and takes no number.
    pub fn pane_numbers(&self) -> Vec<PaneRef> {
        self.windows
            .iter()
            .flat_map(|window| {
                let panes = self
                    .window_tree(window)
                    .map(PaneTree::selectable_pane_ids)
                    .unwrap_or_default();
                panes.into_iter().map(move |pane| PaneRef {
                    window: window.id,
                    pane,
                })
            })
            .collect()
    }

    /// How many Pane Numbers the windows ahead of the seated one take.
    ///
    /// The seated window's panes continue the count, so its first pane is
    /// number one past the answer.
    pub fn pane_number_base(&self) -> usize {
        let seated = self.windows.seated;
        self.pane_numbers()
            .iter()
            .take_while(|at| at.window != seated)
            .count()
    }

    /// Whether the Pane Picker is up.
    ///
    /// The answer is the same whichever window is seated. The picker numbers
    /// every window, and its mode lives on the view of the pane that holds the
    /// focus, so the read seats the window that holds the focus and then seats
    /// the window seated before. While a Global Pane holds the focus, the mode
    /// is that pane's.
    pub fn pane_picker_up(&mut self) -> bool {
        let focused = self.windows.focused;
        self.in_window(focused, |stoat| match stoat.global_focus {
            true => stoat
                .in_global(|stoat| stoat.focused_mode() == PANE_PICKER_MODE)
                .unwrap_or(false),
            false => stoat.focused_mode() == PANE_PICKER_MODE,
        })
    }

    /// Move the focus to the pane `at`, raising its window when the focus
    /// changes window.
    ///
    /// Returns whether the focus moved. The answer is `false` for the pane
    /// that already holds the focus, for a window that is gone, and for a pane
    /// its window's layout does not hold. A window laid out by its last frame
    /// keeps its rects, so no layout pass runs here.
    pub fn focus_pane(&mut self, at: PaneRef) -> bool {
        let holds = self
            .windows
            .get(at.window)
            .and_then(|window| self.window_tree(window))
            .is_some_and(|tree| tree.selectable_pane_ids().contains(&at.pane));
        // Outside `in_window` the seated layout is the focused window's.
        let here = self.windows.focused == at.window
            && self.active_workspace().focus == FocusTarget::SplitPane
            && self.active_workspace().panes.focus() == at.pane;
        if !holds || here {
            return false;
        }

        let crossed = self.windows.focused != at.window;
        if crossed {
            self.focus_window(at.window);
        }
        let ws = self.active_workspace_mut();
        ws.panes.set_focus(at.pane);
        ws.focus = FocusTarget::SplitPane;

        if crossed {
            self.raise_window(at.window);
        }
        true
    }

    /// The grid cell's pixel size `[width, height]` while the terminal draws
    /// scaled pools, or `None` when it draws none or has not said how large a
    /// cell is.
    ///
    /// A stoatty at [`POOL_SCALE_PROTOCOL`] or later draws them. A preview lays
    /// its scaled grid out from this, so it lays out the cells the terminal
    /// draws.
    pub fn scaled_cell(&self) -> Option<[u16; 2]> {
        let capable = self.stoatty && self.stoatty_protocol >= POOL_SCALE_PROTOCOL;
        self.surface
            .cell_pixels
            .filter(|_| capable)
            .map(|(width, height)| [width, height])
    }

    /// The cell and display scale that a result list lays its rows out by
    /// pixels with, or `None` while the terminal cannot draw such a list.
    ///
    /// A stoatty at [`PAGE_NUDGE_PROTOCOL`] or later nudges the runs of a page,
    /// which a row set off the cell grid needs. The layout also needs the cell
    /// that [`Self::scaled_cell`] gives and the scale of the ident reply, since
    /// a nudge is in logical px.
    pub fn pixel_rows(&self) -> Option<RowMetrics> {
        let cell = self
            .scaled_cell()
            .filter(|_| self.stoatty_protocol >= PAGE_NUDGE_PROTOCOL)?;
        let scale = self.surface.display_scale?;
        Some(RowMetrics { cell, scale })
    }

    /// Whether the terminal starts a pool's pages at the pixel inset that its
    /// region states.
    ///
    /// A stoatty at [`POOL_INSET_PROTOCOL`] or later does. An earlier one
    /// places the pages on the region's first cell, so a surface that needs a
    /// page between two cell edges keeps its cell layout there.
    pub fn pool_insets(&self) -> bool {
        self.stoatty && self.stoatty_protocol >= POOL_INSET_PROTOCOL
    }

    /// Whether this process may open an Extended Window.
    ///
    /// Every path that opens, closes or addresses one checks this one gate. A
    /// stoatty at [`WINDOW_STREAM_PROTOCOL`] or later gives each window a
    /// screen of its own, which an earlier one does not. The window socket
    /// carries each window's events back.
    pub fn extended_windows_on(&self) -> bool {
        self.stoatty && self.stoatty_protocol >= WINDOW_STREAM_PROTOCOL && self.window_ipc_connected
    }

    /// Open an Extended Window named `name` at the main window's size, and
    /// save the registry.
    ///
    /// See also:
    /// - [`Self::open_window_sized`] for what an open does.
    /// - [`Self::extended_windows_on`], the gate a caller checks first.
    /// - [`Self::save_windows_state`] for when the save writes.
    pub fn open_window(&mut self, name: String) -> WindowId {
        let size = self.main_surface().size;
        let id = self.open_window_sized(name, size.width, size.height);
        self.save_windows_state();
        id
    }

    /// Open an Extended Window named `name` of `cols` by `rows` cells and ask
    /// the terminal for its screen.
    ///
    /// The window takes the main window's cell pixels and display scale until
    /// the window's own reports correct them. The focus stays where it is. The
    /// open goes out on the main window's stream ahead of the next frame, so
    /// the terminal hears of the window before any span of it.
    ///
    /// The registry is not saved, so the start's reopen of the remembered
    /// windows writes nothing back.
    ///
    /// See also:
    /// - [`Self::extended_windows_on`], the gate a caller checks first.
    pub fn open_window_sized(&mut self, name: String, cols: u16, rows: u16) -> WindowId {
        let (cell_pixels, display_scale) = {
            let main = self.main_surface();
            (main.cell_pixels, main.display_scale)
        };

        let id = self.windows.open(name.clone());
        if let Some(window) = self.windows.get_mut(id) {
            window.surface.size = Rect::new(0, 0, cols, rows);
            window.surface.cell_pixels = cell_pixels;
            window.surface.display_scale = display_scale;
        }

        if let Some(apc_tx) = &self.apc_tx {
            let mut out = Vec::new();
            command::encode_window_open_into(
                &mut out,
                &WindowOpenCommand {
                    window: id.0,
                    cols,
                    rows,
                    title: format!("stoat {name}"),
                },
            );
            let _ = apc_tx.to(MAIN_WINDOW).send(out);
        }

        id
    }

    /// Forget the Extended Window `id` without telling the terminal.
    ///
    /// The window's layout in every loaded workspace is merged into that
    /// workspace's main layout first, so no pane is lost. The focus moves to
    /// the main window when `id` held it, and lands on the pane that held it
    /// in the closed window. The main window is seated when `id` was, and the
    /// window's surface goes with it.
    ///
    /// The window's Global Panes move to the bottom of the main window's
    /// column in their order, and no session layout takes them.
    ///
    /// Returns `false` and changes nothing for the main window, which never
    /// closes, and for an id the registry does not hold. A terminal that was
    /// replaced holds no window to close, so its windows are forgotten this
    /// way and nothing reaches the wire.
    ///
    /// The registry is not saved, since the windows of a replaced terminal are
    /// still the ones the next start reopens.
    ///
    /// See also:
    /// - [`Self::close_window`], which also tells the terminal.
    /// - [`Workspace::merge_window_layout`] for how a layout merges.
    pub fn forget_window(&mut self, id: WindowId) -> bool {
        if id == MAIN_WINDOW {
            return false;
        }
        let Some(name) = self.windows.get(id).map(|window| window.name.clone()) else {
            return false;
        };

        // A Global Pane that holds the focus rests here, in the closing window's
        // column. The column moves to the main window below, ahead of the focus
        // move, which then finds no column to rest.
        if self.windows.focused == id {
            self.leave_global_focus();
        }

        // The merge reads each workspace's seat to tell whether the closing
        // layout held the focus, so it runs before the focus move seats main.
        let executor = self.executor.clone();
        for ws in self.workspaces.values_mut().filter(|ws| !ws.global_holder) {
            ws.merge_window_layout(&name, &executor);
        }
        self.move_global_column_to_main(&name);

        if self.windows.focused == id {
            self.focus_window(MAIN_WINDOW);
        }
        if self.windows.seated == id {
            self.seat_window(MAIN_WINDOW);
        }
        self.windows.close(id);
        true
    }

    /// Close the Extended Window `id` and ask the terminal to close its
    /// screen.
    ///
    /// The window is forgotten as [`Self::forget_window`] forgets it, with the
    /// same answer. Only a window that was forgotten sends the terminal a
    /// close, which goes out on the main window's stream, and saves the
    /// registry.
    pub fn close_window(&mut self, id: WindowId) -> bool {
        if !self.forget_window(id) {
            return false;
        }

        if let Some(apc_tx) = &self.apc_tx {
            let mut out = Vec::new();
            command::encode_window_close_into(&mut out, &WindowCloseCommand { window: id.0 });
            let _ = apc_tx.to(MAIN_WINDOW).send(out);
        }
        self.save_windows_state();
        true
    }

    /// Ask the terminal to bring `window` to the front.
    ///
    /// Keys follow the focused pane, so a window that takes the focus behind
    /// other windows would take keys out of the reader's sight.
    pub fn raise_window(&self, window: WindowId) {
        if let Some(tx) = &self.apc_tx {
            let _ = tx.to(MAIN_WINDOW).send(command::encode_window_focus(
                &command::WindowFocusCommand { window: window.0 },
            ));
        }
    }

    /// Rename the Extended Window `id` to `name`, and rekey what each loaded
    /// workspace keeps under the window's name.
    ///
    /// The window's OS title follows the name. It reads `stoat <name>`, as
    /// [`Self::open_window`] titles a window, with any control character of
    /// the name left out.
    ///
    /// Returns `false` and changes nothing for the main window, for an id the
    /// registry does not hold, and for a name another window has. A layout
    /// already parked under `name` in a workspace is replaced, so a caller
    /// renames only to a name no workspace parks a layout under.
    ///
    /// See also:
    /// - [`Windows::rename`] for the refusals.
    /// - [`Workspace::rename_window`] for what follows the name.
    pub fn rename_window(&mut self, id: WindowId, name: String) -> bool {
        let Some(previous) = self.windows.rename(id, name.clone()) else {
            return false;
        };

        for ws in self.workspaces.values_mut() {
            ws.rename_window(&previous, &name);
        }

        if let Some(tx) = &self.apc_tx {
            // A control character in the name would end the title sequence early.
            let title: String = name.chars().filter(|c| !c.is_control()).collect();
            let _ = tx
                .to(id)
                .send(format!("\x1b]0;stoat {title}\x07").into_bytes());
        }
        true
    }

    /// The pixel widths of a Preview Scale cell and of a grid cell while the
    /// terminal draws the finder's preview at Preview Scale, or `None` while it
    /// draws the preview at the grid size.
    ///
    /// A terminal that draws scaled pools draws the preview at Preview Scale,
    /// so a fitted preview fits its scaled cells of text into grid columns by
    /// this pair, as [`preview_columns`](crate::picker::preview_columns)
    /// does.
    pub fn preview_scale(&self) -> Option<(u16, u16)> {
        self.scaled_cell().map(|[width, _]| {
            let scaled_width = command::scaled_cell_side(width, crate::picker::PREVIEW_SCALE);
            (scaled_width, width)
        })
    }

    /// The area the last paint laid the workspace split panes out in.
    ///
    /// This is the full terminal ([`Self::size`]) minus the single-minimap band
    /// when one is reserved, so the panes never overlap the strip. Pane paint,
    /// smooth-scroll pool emit, and pane mouse hit-tests all derive from it so a
    /// pooled region lines up with the painted grid instead of tearing a few
    /// columns off. The stamped [`Surface::single_minimap_rect`] records what
    /// that paint reserved.
    ///
    /// While islands are on, the area also stops [`Self::island_margin`]
    /// columns short of each side of the window, so the window ground shows
    /// along both edges. It stops the same number of columns short of a
    /// reserved band. That gap column parts the band from the panes, so the
    /// band stands as an island of its own. It stops [`Self::status_rows`]
    /// rows short of the bottom too, the rows that hold the bottom panes'
    /// status rows. The last is [`Self::status_bar_rect`], and a band's spare
    /// row sits above it. It starts under the [`Self::tab_bar_rows`] rows of
    /// the tab bar and the [`Self::banner_rows`] rows of the checkout banner.
    ///
    /// A window that shows a global column gives the column its right half.
    /// The area is then [`Self::global_column_reserve`] columns narrower, the
    /// columns of the global column and of the free column beside it, and a
    /// reserved band stands left of them. While [`Self::in_global`] runs it
    /// answers the seated window's global column instead.
    ///
    /// Centered modals do not lay out here. They take the full [`Self::size`]
    /// and the strip yields to them, so their paint, pools, and mouse hit-tests
    /// derive from `size` instead.
    pub fn layout_size(&self) -> Rect {
        match (self.global_scope, self.global_column_rect()) {
            (Some(_), Some(column)) => column,
            _ => self.session_layout_rect(),
        }
    }

    /// The area the seated window's session layout takes, which
    /// [`Self::layout_size`] answers outside [`Self::in_global`].
    pub(crate) fn session_layout_rect(&self) -> Rect {
        let margin = self.island_margin();
        let size = match self.surface.single_minimap_rect {
            Some(band) => Rect {
                width: self.size().width.saturating_sub(band.width + margin),
                ..self.size()
            },
            None => self.size(),
        };
        let size = Rect {
            x: size.x + margin,
            width: size.width.saturating_sub(2 * margin),
            ..size
        };
        let size = match self.status_bar_rect() {
            Some(_) => Rect {
                height: size.height - self.status_rows(),
                ..size
            },
            None => size,
        };
        let top_rows = self.tab_bar_rows() + self.banner_rows();
        Rect {
            y: size.y + top_rows,
            width: size.width.saturating_sub(self.global_column_reserve()),
            height: size.height.saturating_sub(top_rows),
            ..size
        }
    }

    /// The row under the pane tree, which holds the status rows of the panes
    /// at the tree's bottom.
    ///
    /// The row is the window's last, under the pane tree and the minimap band
    /// alike, and stops at the island margins as the panes do. With chrome
    /// bands on, [`Self::layout_size`] also leaves the row above it free, as
    /// the band's spare row. A pane above a stacked sibling takes the gap
    /// between them for its status, so no pane gives up a row of its own.
    /// `None` for a window too short to hold the status rows and one row of
    /// panes, which keeps its rows for the panes.
    pub fn status_bar_rect(&self) -> Option<Rect> {
        if self.size().height < self.status_rows() + 1 {
            return None;
        }
        let margin = self.island_margin();
        Some(Rect {
            x: self.size().x + margin,
            y: self.size().y + self.size().height - 1,
            width: self.size().width.saturating_sub(2 * margin),
            height: 1,
        })
    }

    /// Whether the panes lay out as islands on the window ground.
    ///
    /// The island look needs the halo, a borderless backdrop panel that only
    /// stoatty draws, from [`BACKDROP_PANEL_PROTOCOL`] on. A plain terminal and
    /// an older stoatty keep the flush layout. A theme with no RGB ground
    /// surface sets no ground apart from the panes, so it keeps the flush layout
    /// too.
    pub fn islands_on(&self) -> bool {
        self.stoatty
            && self.stoatty_protocol >= BACKDROP_PANEL_PROTOCOL
            && theme_colors::style_rgb(theme_colors::ground_surface(&self.theme)).is_some()
    }

    /// Whether the chrome rows draw as bands at the boards' heights.
    ///
    /// A band takes two grid rows, and its elements draw off the cell grid at a
    /// nudge, which a terminal reads from [`NUDGE_PROTOCOL`] on. The bands
    /// stand on the window ground, so they need the islands too.
    pub fn chrome_bands_on(&self) -> bool {
        self.islands_on() && self.stoatty_protocol >= NUDGE_PROTOCOL
    }

    /// The grid rows a status row takes, two for a band and one without.
    pub fn status_rows(&self) -> u16 {
        match self.chrome_bands_on() {
            true => 2,
            false => 1,
        }
    }

    /// The grid rows the tab bar takes at the window's top this frame.
    ///
    /// A hidden bar takes none. A shown bar takes two as a band and one
    /// without, and its cells stay on the first of them.
    pub fn tab_bar_rows(&self) -> u16 {
        match (self.tab_bar_visible(), self.chrome_bands_on()) {
            (false, _) => 0,
            (true, true) => 2,
            (true, false) => 1,
        }
    }

    /// Whether the checkout banner shows under the tab bar this frame.
    ///
    /// The banner shows while the review walk of [`Self::shown_workspace`] is
    /// one that a blame checkout opened. Every other walk shows no banner.
    ///
    /// The banner stands in the main window, so a frame seated on another
    /// window reserves no row for it.
    pub fn banner_shown(&self) -> bool {
        self.windows.seated == MAIN_WINDOW
            && matches!(
                self.workspaces[self.shown_workspace()].review_walk,
                Some(ReviewWalk {
                    origin: WalkOrigin::Blame { .. },
                    ..
                })
            )
    }

    /// The grid rows the checkout banner takes under the tab bar this frame.
    ///
    /// A hidden banner takes none. A shown banner takes two as a band and one
    /// without, as the tab bar does, and its cells stay on the first of them.
    pub fn banner_rows(&self) -> u16 {
        match (self.banner_shown(), self.chrome_bands_on()) {
            (false, _) => 0,
            (true, true) => 2,
            (true, false) => 1,
        }
    }

    /// The chrome columns between each side of the window and the pane tree,
    /// one while islands are on and none otherwise.
    ///
    /// A whole cell carries the margin the Ermine boards draw as 8 px, because
    /// the panes lay out in whole cells. Each island reaches into the cell
    /// until 8 px of it stay on the window ground.
    pub fn island_margin(&self) -> u16 {
        u16::from(self.islands_on())
    }

    /// Whether the tab bar occupies the window's top row this frame.
    ///
    /// [`TabBarMode::Auto`] reveals it only while [`Self::shown_workspace`]
    /// holds a second tab or a Job, or while the process has more than one
    /// window. A single-tab session in one window keeps the whole window until
    /// it has a tab to switch to or a Tray Chip to show. With a second window
    /// open the bar is what tells the windows apart, so every window shows it.
    /// `:tabs` overrides the configured mode for the session.
    pub fn tab_bar_visible(&self) -> bool {
        let mode = self
            .tab_bar_override
            .or(self.settings.ui_tab_bar)
            .unwrap_or(TabBarMode::Auto);
        match mode {
            TabBarMode::Always => true,
            TabBarMode::Never => false,
            TabBarMode::Auto => {
                self.windows.len() > 1 || {
                    let ws = &self.workspaces[self.shown_workspace()];
                    ws.tabs.len() > 1 || !ws.jobs.is_empty()
                }
            },
        }
    }

    /// The fraction an unfocused pane's colors blend toward the theme
    /// background, resolving `:pane-fade` against the `ui.inactive_dim`
    /// setting.
    ///
    /// [`Self::pane_fade_override`] `Some(false)` answers `0.0`, which paints
    /// no fade. Otherwise the setting answers, clamped to `0.0..=1.0` and
    /// `0.25` when unset. `Some(true)` over a setting of `0.0` answers `0.25`,
    /// so turning the fade on fades the panes.
    pub fn inactive_dim(&self) -> f32 {
        let setting = self
            .settings
            .ui_inactive_dim
            .unwrap_or(0.25)
            .clamp(0.0, 1.0) as f32;
        match self.pane_fade_override {
            Some(false) => 0.0,
            Some(true) if setting == 0.0 => 0.25,
            _ => setting,
        }
    }

    /// Whether unfocused panes fade this frame.
    pub fn pane_fade_enabled(&self) -> bool {
        self.inactive_dim() > 0.0
    }

    /// The fade a frame paints the unfocused panes with.
    ///
    /// The configured fade while the terminal window has OS focus, and none
    /// while it is in the background with `ui.inactive_dim_follows_focus` on.
    /// [`Self::pane_fade_enabled`] and `:pane-fade` read the configured fade, so
    /// a toggle in the background still flips it.
    pub fn painted_inactive_dim(&self) -> f32 {
        let follows_focus = self.settings.ui_inactive_dim_follows_focus.unwrap_or(true);
        if !self.window_focused && follows_focus {
            return 0.0;
        }
        self.inactive_dim()
    }

    /// The fade a frame paints every pane with, focused or not, while a modal
    /// dims the window behind its box.
    ///
    /// The `ui.modal_dim` setting answers, clamped to `0.0..=1.0` and `0.0`
    /// when unset. A transient input such as the search prompt paints no box,
    /// so it leaves the panes at `0.0` and the editor it works on in full, and
    /// a Glance leaves them too, as [`ActiveModal::dims_window`] rules.
    ///
    /// The window dims in one of two looks. Where [`Self::modal_scrim`] lays
    /// the theme's overlay over the window, this answers `0.0`, since the
    /// overlay dims the panes already. Elsewhere each pane fades by this.
    pub fn modal_dim(&self) -> f32 {
        if !active_modal(self).is_some_and(ActiveModal::dims_window) || self.modal_scrim().is_some()
        {
            return 0.0;
        }
        self.settings.ui_modal_dim.unwrap_or(0.0).clamp(0.0, 1.0) as f32
    }

    /// The overlay a boxed modal lays over the window behind it, as its color
    /// and its alpha out of 255, or `None` where the panes fade by
    /// [`Self::modal_dim`] instead.
    ///
    /// The overlay needs a modal that dims the window, a stoatty at
    /// [`SCRIM_PROTOCOL`] or later, a `ui.modal_scrim` above 0, a theme that
    /// gives `ui.modal.scrim` an RGB background, and an Overlay role whose
    /// shadow is a drop or a halo. The terminal keeps the box of such a panel
    /// clear of the overlay, and every boxed modal frames with that role's
    /// shadow.
    pub fn modal_scrim(&self) -> Option<([u8; 3], u8)> {
        let floats = matches!(
            self.theme.panel(PanelRole::Overlay).shadow,
            PanelShadow::Drop | PanelShadow::Halo
        );
        let shown = active_modal(self).is_some_and(ActiveModal::dims_window)
            && self.stoatty
            && self.stoatty_protocol >= SCRIM_PROTOCOL
            && floats;
        if !shown {
            return None;
        }

        let alpha = self.settings.ui_modal_scrim.filter(|alpha| *alpha > 0.0)?;
        let color =
            theme_colors::style_rgb(self.theme.try_get(crate::theme::scope::UI_MODAL_SCRIM)?.bg)?;
        Some((color, (alpha.clamp(0.0, 1.0) * 255.0).round() as u8))
    }

    /// The line numbering the gutter takes, resolving `:relative-numbers`
    /// against the `editor.line_numbers` setting.
    ///
    /// [`Self::line_numbers_override`] answers when it is set. Otherwise the
    /// setting answers, and relative numbering when it is unset.
    pub(crate) fn line_numbers(&self) -> LineNumbers {
        self.line_numbers_override
            .or(self.settings.editor_line_numbers)
            .unwrap_or(LineNumbers::Relative)
    }

    /// Whether the gutter counts from the cursor line, as `:relative-numbers`
    /// reads it.
    pub fn relative_numbers_enabled(&self) -> bool {
        self.line_numbers() == LineNumbers::Relative
    }

    /// The line numbering a frame paints the gutter with.
    ///
    /// The mode [`Self::line_numbers`] resolves, except that relative numbers
    /// paint as absolute while the terminal window is in the background with
    /// `ui.relative_numbers_follow_focus` on. Relative numbers count from a
    /// cursor that no keystroke reaches while the window has no focus, so only
    /// they change. `off` and `absolute` never do.
    ///
    /// The `:relative-numbers` override and the setting both pass through this
    /// rule. [`Self::relative_numbers_enabled`] and `:relative-numbers` read
    /// the mode before the rule, so a toggle in the background still flips it.
    pub fn painted_line_numbers(&self) -> LineNumbers {
        let configured = self.line_numbers();
        let follows_focus = self
            .settings
            .ui_relative_numbers_follow_focus
            .unwrap_or(true);
        if configured == LineNumbers::Relative && !self.window_focused && follows_focus {
            return LineNumbers::Absolute;
        }
        configured
    }

    /// Handle that makes [`Self::run`] quit at its next loop turn when
    /// notified via [`tokio::sync::Notify::notify_one`], regardless of the
    /// editor's current mode or focus. The `--timeout` self-driver and the
    /// binary's termination-signal task each hold a clone. The self-driver
    /// fires it after the delay, and the task fires it on SIGHUP, SIGINT, or
    /// SIGTERM.
    pub fn shutdown_handle(&self) -> Arc<tokio::sync::Notify> {
        self.shutdown_notify.clone()
    }

    /// Log every main-thread perf metric's percentiles to `stoat::perf` when
    /// the run loop exits, so a session's latency profile lands in the log.
    #[cfg(feature = "perf")]
    pub fn log_perf_table(&self) {
        let metrics = [
            ("update", self.perf.update_stats()),
            ("paint", self.perf.paint_stats()),
            ("input_to_publish", self.perf.input_to_publish_stats()),
            ("coalesced", self.perf.coalesced_stats()),
            ("anim_tick", self.perf.anim_tick_stats()),
        ];
        for (metric, stats) in metrics {
            if let Some(s) = stats {
                tracing::info!(
                    target: "stoat::perf",
                    metric,
                    last = s.last,
                    p50 = s.p50,
                    p95 = s.p95,
                    worst = s.worst,
                    "perf percentiles",
                );
            }
        }
    }

    /// Whether an in-flight animation needs a per-frame tick.
    ///
    /// True while any editor of the active workspace is mid scroll-glide, and
    /// while [`Self::is_flashing`] holds. OR each new animation source's
    /// condition in here, so that [`Self::run`]'s frame timer covers it.
    pub fn is_animating(&self) -> bool {
        self.is_gliding() || self.is_flashing()
    }

    /// Whether any workspace holds a reload flash, or any editor a reveal
    /// flash, that has not faded out.
    fn is_flashing(&self) -> bool {
        self.workspaces.values().any(|ws| {
            !ws.reload_flashes.is_empty()
                || ws
                    .editors
                    .values()
                    .any(|editor| !editor.reveal_flashes.is_empty())
        })
    }

    /// Whether any editor of the active workspace is mid scroll-glide.
    pub fn is_gliding(&self) -> bool {
        self.active_workspace()
            .editors
            .values()
            .any(|editor| editor.scroll_glide != ScrollGlide::None)
    }

    /// Age every workspace's reload flashes and every editor's reveal flashes
    /// by `dt` seconds and drop the ones whose fade ended, answering whether
    /// any flash was live before the step.
    ///
    /// The step that drops the last flash still answers true, so the frame
    /// after it repaints the text without the wash or the mark.
    pub fn tick_flashes(&mut self, dt: f32) -> bool {
        let mut live = false;
        for ws in self.workspaces.values_mut() {
            live |= !ws.reload_flashes.is_empty();
            for flash in &mut ws.reload_flashes {
                flash.age += dt;
            }
            ws.reload_flashes
                .retain(|flash| flash.age < FLASH_HOLD + FLASH_FADE);

            for editor in ws.editors.values_mut() {
                live |= !editor.reveal_flashes.is_empty();
                for flash in &mut editor.reveal_flashes {
                    flash.age += dt;
                }
                editor
                    .reveal_flashes
                    .retain(|flash| flash.age < REVEAL_HOLD + REVEAL_FADE);
            }
        }
        live
    }

    /// Advance every animating editor's scroll glide by `dt` seconds, the real
    /// time elapsed since the previous tick. Returns whether any editor is still
    /// gliding after the step.
    ///
    /// A glide eases `scroll_offset` toward the `scroll_row` target the wheel or
    /// page motion already set, clearing [`ScrollGlide`] on settle. It never
    /// writes `scroll_row` -- that is the fixed target the offset eases up to. A
    /// wheel glide eases slower than a page glide, so a stream of reports at
    /// wheel rates overlaps into continuous motion instead of pulsing. A gap
    /// wider than three viewports (a big count-jump or a jump landing mid-glide)
    /// snaps instead so the offset never drags across the pool's buffered window.
    ///
    /// A wheel glide keeps the cursor anchored to its origin line while it moves
    /// fast. Once the glide slows below a velocity threshold the cursor re-homes
    /// into the scrolloff band mid-flight, repeating as a slow crawl drifts the
    /// viewport, so it comes into frame before the glide settles. A cursor that a
    /// key or the pointer has placed since the last wheel report stays.
    pub fn tick_scroll_anim(&mut self, dt: f32) -> bool {
        const PAGE_EASE: f32 = 0.35;
        // Slow enough that >=10Hz wheel report trains overlap into continuous
        // motion instead of pulse-stall-pulse, fast enough that a lone notch's
        // three-row glide completes in about 200ms.
        const WHEEL_EASE: f32 = 0.13;
        // Below this glide velocity in rows per second the cursor re-homes into
        // the scrolloff band mid-flight rather than waiting for the settle, so
        // it comes into frame while content still visibly moves. With WHEEL_EASE
        // the per-tick velocity is roughly the remaining gap in rows times a
        // fixed factor, so 15 rows/s lands the cursor once under about one row of
        // glide remains. Raise it to bring the cursor in earlier.
        const WHEEL_REHOME_MAX_VELOCITY: f32 = 15.0;

        // Read before the workspace borrow so the settle clamp below can use it.
        let scrolloff = self.settings.scrolloff.unwrap_or(3);
        let mut animating = false;
        for editor in self.active_workspace_mut().editors.values_mut() {
            let ease = match editor.scroll_glide {
                ScrollGlide::None => continue,
                ScrollGlide::Page => PAGE_EASE,
                ScrollGlide::Wheel => WHEEL_EASE,
            };
            let was = editor.scroll_glide;
            let target = editor.scroll_row as f32 + editor.scroll_frac;
            let viewport = editor
                .viewport_rows
                .unwrap_or(editor_view::DEFAULT_VIEWPORT_ROWS)
                .max(1);
            let mut closed = 0.0;
            if (target - editor.scroll_offset).abs() > viewport as f32 * 3.0 {
                editor.scroll_offset = target;
                editor.scroll_glide = ScrollGlide::None;
            } else {
                let (offset, settled) =
                    editor_view::step_scroll_ease(editor.scroll_offset, target, dt, ease);
                closed = (offset - editor.scroll_offset).abs();
                editor.scroll_offset = offset;
                if settled {
                    editor.scroll_glide = ScrollGlide::None;
                }
            }
            // A wheel glide defers its cursor follow to the settle, so when it
            // just cleared, clamp the anchored cursor into the landing band.
            if was == ScrollGlide::Wheel && editor.scroll_glide == ScrollGlide::None {
                editor_view::rehome_cursor(editor, scrolloff);
            }
            // While the glide is still in flight but has slowed below the re-home
            // velocity, land the cursor in the band now rather than at the settle.
            // Each report defers one follow, so this re-homes once per notch as the
            // viewport drifts on.
            if was == ScrollGlide::Wheel
                && editor.scroll_glide == ScrollGlide::Wheel
                && closed / dt.max(1e-6) <= WHEEL_REHOME_MAX_VELOCITY
            {
                editor_view::rehome_cursor(editor, scrolloff);
            }
            animating |= editor.scroll_glide != ScrollGlide::None;
        }
        animating
    }

    /// Watches the working tree of the repository that holds the active
    /// workspace's root, and reports whether there is one.
    ///
    /// Records that tree's root as [`Workspace::repo_root`]. A tree already
    /// watched costs nothing. A root outside a repository gets no watch, for
    /// the reason [`Self::start_index_build`] gives.
    pub fn watch_active_root(&mut self) -> bool {
        let Some((tree, git_dirs)) = self.resolve_repo_root() else {
            return false;
        };
        self.watch_tree(tree, git_dirs);
        true
    }

    /// Watches the working tree at `tree`, unless it is watched already.
    ///
    /// The watches are made on the blocking pool, because that reads the tree.
    fn watch_tree(&mut self, tree: PathBuf, git_dirs: GitDirs) {
        if self.watched_roots.contains_key(&tree) {
            return;
        }
        let watch = Arc::new(TreeWatch {
            fs: self.fs_host.clone(),
            watcher: self.fs_watch_host.clone(),
            tree: tree.clone(),
            git_dirs,
            made: OnceLock::new(),
            gap: AtomicBool::new(false),
            arrived: std::sync::Mutex::default(),
        });
        self.watched_roots.insert(tree, watch.clone());
        self.executor
            .spawn_blocking(move || {
                watch.make();
            })
            .detach();
    }

    /// The watches of the working tree that holds the root of `workspace`, or
    /// `None` when that tree is not watched.
    pub(crate) fn tree_watch(&self, workspace: WorkspaceId) -> Option<Arc<TreeWatch>> {
        let tree = self.workspaces[workspace].repo_root.as_ref()?;
        self.watched_roots.get(tree).cloned()
    }

    /// Reports the directories that a change of the ignore files in `changed`
    /// let into the active workspace's tree, as [`FsEventKind::Found`].
    ///
    /// Such a directory stood there before the change, so no event tells that it
    /// has to be read. What lies below it comes along, as it does with a
    /// directory that arrives.
    ///
    /// The look for it waits on the blocking pool while the watches of the tree
    /// are being made.
    pub(crate) fn report_let_in_directories(&self, changed: Vec<PathBuf>) {
        let Some(watch) = self.tree_watch(self.active_workspace) else {
            return;
        };

        self.executor
            .spawn_blocking(move || {
                let mut dirs = watch.make().dirs.lock().expect("tree directories mutex");
                dirs.append(&mut watch.arrived.lock().expect("arrived directories mutex"));

                for rules in changed {
                    let walked = watch.fs.walk_workspace_dirs(&rules);
                    for dir in renew_dirs_below(&mut dirs, &rules, walked) {
                        watch.watcher.report_found(&dir);
                    }
                }
            })
            .detach();
    }

    /// Records that `dir` arrived in the active workspace's tree, so that
    /// [`Self::report_let_in_directories`] passes it by.
    pub(crate) fn note_arrived_directory(&self, dir: &Path) {
        if let Some(watch) = self.tree_watch(self.active_workspace) {
            let mut arrived = watch.arrived.lock().expect("arrived directories mutex");
            arrived.insert(dir.to_path_buf());
        }
    }

    /// Records that a directory of the active workspace's tree has no watch.
    pub(crate) fn note_unwatched_directory(&self) {
        if let Some(watch) = self.tree_watch(self.active_workspace) {
            watch.gap.store(true, Ordering::Relaxed);
        }
    }

    /// Records which watched trees left the disk with an event of `kind` on
    /// `path`, or gave their place to another one.
    ///
    /// A watch belongs to the directory that stood there when it was made, so
    /// such a root counts as unwatched. No event says when the tree is back,
    /// because nothing watches the directory above a root. Each workspace in it
    /// looks for it instead, through [`Self::sync_repo_root`].
    pub(crate) fn note_left_trees(&mut self, path: &Path, kind: FsEventKind) {
        if kind == FsEventKind::Modified {
            return;
        }
        let left: Vec<PathBuf> = self
            .watched_roots
            .extract_if(|tree, watch| watch.git_dirs.rest_on(tree, path))
            .map(|(tree, _)| tree)
            .collect();
        if left.is_empty() {
            return;
        }

        let now = self.executor.now();
        for ws in self.workspaces.values_mut() {
            if let Some(tree) = ws.repo_root.as_ref().filter(|root| left.contains(root)) {
                ws.left_tree.get_or_insert_with(|| tree.clone());
                ws.repo_root_at = Some(now);
            }
        }
        if self.active_workspace().left_tree.is_some() {
            self.arm_left_tree_timer();
        }
    }

    /// Wake the run loop for the next look for [`Workspace::left_tree`], which
    /// no event announces.
    fn arm_left_tree_timer(&mut self) {
        let executor = self.executor.clone();
        let wait = async move { executor.timer(REPO_RETRY).await };
        self.left_tree_timer = Some(
            self.executor
                .spawn_with_redraw(self.drain_notify.clone(), wait),
        );
    }

    /// Whether the files under the active workspace's root raise events when they
    /// come and go.
    ///
    /// Only then does a list of them stay true after the walk that made it. A
    /// root outside a repository has no watch, and neither has one whose
    /// repository was made after [`Self::watch_active_root`] looked for it.
    ///
    /// The watch covers what a walk from the repository's root finds, so a root
    /// that the repository ignores raises no event. Neither does a file in a
    /// directory whose watch failed, as each one does at the platform's limit.
    pub fn root_is_watched(&mut self) -> bool {
        let ws = &self.workspaces[self.active_workspace];
        let Some(tree) = ws.repo_root.as_ref() else {
            return false;
        };
        let whole = self
            .watched_roots
            .get(tree)
            .is_some_and(|watch| watch.is_whole());
        if !whole || ws.git_root == *tree {
            return whole;
        }

        let (root, tree) = (ws.git_root.clone(), tree.clone());
        !debounce::dir_ignored(self, &root, &tree, &mut None)
    }

    /// Whether [`Self::finder_path_cache`] lists the files that a walk of the
    /// active workspace's root would find.
    ///
    /// Each reader of the list asks, because nothing can settle this as the list
    /// is made. A directory that arrives later can fail to get a watch.
    pub fn finder_list_stands(&mut self) -> bool {
        let root = &self.active_workspace().git_root;
        let filed = self
            .finder_path_cache
            .as_ref()
            .is_some_and(|cache| cache.root == *root && cache.epoch == self.finder_path_epoch);
        filed && self.root_is_watched()
    }

    /// The files under the active workspace's root, or `None` when no list on
    /// hand stands for the disk and the caller has to walk.
    ///
    /// A copy of the `Arc` is all it costs, and the walk it replaces takes
    /// seconds on a large tree.
    pub fn finder_list(&mut self) -> Option<Arc<Vec<PathBuf>>> {
        if !self.finder_list_stands() {
            return None;
        }
        let cache = self.finder_path_cache.as_ref()?;
        Some(Arc::clone(&cache.paths))
    }

    /// The stamp for the list of a walk that starts at this moment, or `None`
    /// when that list must not outlive the finder that shows it.
    ///
    /// In a tree that is not watched, or not yet, the walk can miss a file that
    /// no event tells of. The index build waits for the watches. A finder does
    /// not, because the user looks at its rows.
    pub fn walk_epoch(&mut self) -> Option<u64> {
        self.root_is_watched().then_some(self.finder_path_epoch)
    }

    /// Resolves [`Workspace::repo_root`] again when the active workspace's root
    /// moved since the last resolution, or when a miss is [`REPO_RETRY`] old.
    ///
    /// [`Self::update`] runs it for each event. A reader that also runs outside
    /// an event, as the changes view's pump does, runs it before it reads the
    /// root. An unchanged root inside a repository costs one path comparison.
    ///
    /// A tree that left the disk counts as a miss until it is back, and the
    /// workspace keeps it until the first look. Whatever repository a look finds
    /// in its place is watched, indexed and read like one that is entered.
    pub fn sync_repo_root(&mut self) {
        let ws = self.active_workspace();
        let resolved = ws.repo_root_for.as_deref() == Some(ws.git_root.as_path());
        let left = ws.left_tree.is_some();
        let fresh = (ws.repo_root.is_some() && !left)
            || ws
                .repo_root_at
                .is_some_and(|at| self.executor.now().duration_since(at) < REPO_RETRY);
        if resolved && fresh {
            return;
        }

        let found = self.resolve_repo_root().is_some();
        if left && found {
            self.start_index_build();
        }
    }

    /// Records the working tree root of the repository that holds the active
    /// workspace's root as [`Workspace::repo_root`], and where it keeps its git
    /// files as [`Workspace::git_dirs`]. Returns both.
    ///
    /// `None` when the root is in no repository. Either way the root counts as
    /// resolved. [`Self::sync_repo_root`] skips it until it moves, or for a miss
    /// until [`REPO_RETRY`] passes.
    ///
    /// The tally of a working tree that the workspace leaves goes at once, so
    /// nothing of it shows under the root of another.
    ///
    /// A repository that takes the place of [`Workspace::left_tree`] is watched
    /// at once. It leaves the workspace without an index, for
    /// [`Self::start_index_build`] to make.
    fn resolve_repo_root(&mut self) -> Option<(PathBuf, GitDirs)> {
        let root = self.active_workspace().git_root.clone();
        let found = self.git_host.discover(&root).map(|repo| {
            let tree = repo_tree_root(&root, repo.workdir().as_deref());
            let git_dirs = repo_git_dirs(&*self.fs_host, &*repo, &tree);
            (tree, git_dirs)
        });

        let now = self.executor.now();
        let ws = self.active_workspace_mut();
        let left = ws.left_tree.take().filter(|left| root.starts_with(left));
        let tree = found.as_ref().map(|(tree, _)| tree);
        let back = tree == left.as_ref();
        let moved = tree != ws.repo_root.as_ref();
        let replaced = left.is_some() && (back || moved);
        if moved && ws.repo_root.is_some() {
            ws.diff.leave_tree();
        }

        ws.left_tree = left.filter(|_| !back);
        (ws.repo_root, ws.git_dirs) = found.clone().unzip();
        ws.repo_root_for = Some(root);
        ws.repo_root_at = Some(now);

        if ws.left_tree.is_some() {
            self.arm_left_tree_timer();
        }
        if replaced {
            self.redraw_notify.notify_one();
        }
        if replaced && let Some((tree, git_dirs)) = &found {
            // Ahead of the walks of the tree, which wait for its watches.
            self.watch_tree(tree.clone(), git_dirs.clone());
            self.forget_tree();
        }
        found
    }

    /// Drop what the active workspace read of its tree, for another one that
    /// stands in its place.
    ///
    /// The events that wait are of the tree before, and the walks of this one
    /// find all that they can tell of it.
    fn forget_tree(&mut self) {
        let (executor, redraw) = (self.executor.clone(), self.redraw_notify.clone());
        let ws = self.active_workspace_mut();
        ws.reset_index(&executor, &redraw);
        ws.invalidate_all_diffs();
        ws.diff_warmed = false;

        self.fs_watch_backlog.clear();
        self.ignored_dir_cache.clear();
        self.finder_path_epoch += 1;
        if self.live_reload || !self.active_workspace().diff_changes_views.is_empty() {
            auto_reload::catch_up_live_reload(self);
        }
        crate::lsp::drain::report_replaced_tree(self);
    }

    /// Kick off a background build of the active workspace's code index, unless
    /// its root has one.
    ///
    /// The scan runs on the blocking pool and streams shards back through
    /// [`Workspace::index_update_rx`], which [`Self::drain_index_updates`]
    /// merges each tick. It goes on when another workspace becomes active.
    ///
    /// Indexing and the recursive fs-watch only run when the workspace root is
    /// inside a git repository. A non-repo root, such as stoat launched from a
    /// bare home directory, returns early without building or watching, so the
    /// index never spans an unbounded tree. The next call looks for a repository
    /// again.
    ///
    /// See also:
    /// - [`Workspace::reset_index`] for a root that moved, before this builds the index of the
    ///   other one.
    pub fn start_index_build(&mut self) {
        let watched = self.watch_active_root();
        if self.active_workspace().index_build.is_some() {
            return;
        }

        let git_root = self.active_workspace().git_root.clone();
        if !watched {
            tracing::info!(
                target: "stoat::app",
                root = %git_root.display(),
                "workspace root is not in a git repository; code indexing and fs-watching disabled",
            );
            return;
        }
        let index_dir = self.index_dir_for_build(&git_root);

        let handles = crate::code_index::build::IndexBuild {
            fs: self.fs_host.clone(),
            languages: self.language_registry.clone(),
            tx: self.active_workspace().index_update_tx.clone(),
            redraw: self.redraw_notify.clone(),
            drain: self.drain_notify.clone(),
        };
        let build = crate::code_index::build::build_index(
            &self.executor,
            handles,
            git_root,
            index_dir,
            self.tree_watch(self.active_workspace),
            self.finder_path_epoch,
        );
        self.active_workspace_mut().index_build = Some(build);
    }

    /// File a completed index build's walk as the finder's cached path list.
    ///
    /// The build walks the whole workspace tree, and the finder walks the same
    /// one on its first open. Filing it here is what makes that first open
    /// instant on a repository large enough for the walk to be felt.
    ///
    /// Takes only what nothing else holds. An open finder files its own list as
    /// it closes, when its walk has a stamp. The events overtook a list whose
    /// epoch the tree moved past since the build spawned. There is one cache for
    /// all workspaces, and it stands while a finder over the active one can read
    /// it.
    ///
    /// `display` holds the rows the build derived for `walked`, which spares
    /// the first open a row per path on the loop.
    fn seed_finder_paths(
        &mut self,
        workspace: WorkspaceId,
        walked: Vec<PathBuf>,
        epoch: u64,
        display: Option<DisplayCache>,
    ) {
        let finder_files_its_own = self
            .file_finder
            .as_ref()
            .is_some_and(|finder| finder.walk_epoch.is_some());
        if finder_files_its_own || epoch != self.finder_path_epoch || self.finder_list_stands() {
            return;
        }
        let Some(ws) = self.workspaces.get(workspace) else {
            return;
        };

        self.finder_path_cache = Some(FinderPathCache {
            root: ws.git_root.clone(),
            paths: Arc::new(walked),
            epoch,
            display,
        });
    }

    /// Where the index for `git_root` persists, or `None` when it does not.
    ///
    /// Only resolves the directory. Whether a usable manifest sits in it, and so
    /// whether the build runs warm or cold, is the build job's to discover, the
    /// read being the part worth keeping off this thread.
    fn index_dir_for_build(&self, git_root: &Path) -> Option<PathBuf> {
        if self.persistence_disabled {
            return None;
        }
        crate::code_index::store::index_dir_for(git_root, self.fs_host.as_ref()).ok()
    }

    /// A workspace's index directory, resolved once per drain.
    ///
    /// Resolution canonicalizes the git root, so a drain touching hundreds of
    /// files would otherwise repeat that syscall per update. `memo` carries the
    /// answers, `None` meaning this workspace persists nothing.
    fn index_dir_for_workspace(
        &self,
        workspace: WorkspaceId,
        memo: &mut std::collections::HashMap<WorkspaceId, Option<PathBuf>>,
    ) -> Option<PathBuf> {
        if let Some(dir) = memo.get(&workspace) {
            return dir.clone();
        }
        let dir = self
            .workspaces
            .get(workspace)
            .map(|ws| ws.git_root.clone())
            .and_then(|git_root| self.index_dir_for_build(&git_root));
        memo.insert(workspace, dir.clone());
        dir
    }

    /// Merge pending index updates into their workspace graphs, those of the
    /// active workspace first.
    ///
    /// Reindex and remove updates apply without re-resolving inline. Every
    /// touched workspace has its cross-file references re-resolved once after
    /// the drain, so N queued updates cost one graph sweep rather than N.
    ///
    /// Nothing here touches the disk. Shards to write, shards to delete and
    /// manifest edits are gathered as the updates are merged, then handed to a
    /// blocking thread once, which is what keeps a drain covering a whole
    /// checkout from performing a write per file between two frames.
    ///
    /// The turn ends at [`INDEX_DRAIN_CAP`] updates or [`INDEX_DRAIN_BUDGET`]
    /// of merging, whichever comes first. On either the drain schedules a
    /// redraw and returns, leaving the remainder queued for the next turn.
    ///
    /// The re-resolution after the loop is outside both bounds. It runs once
    /// and has to see every update the loop merged.
    pub fn drain_index_updates(&mut self) {
        let started = self.executor.now();
        let mut resolve_pending: std::collections::HashSet<WorkspaceId> =
            std::collections::HashSet::new();
        let mut completed: std::collections::HashSet<WorkspaceId> =
            std::collections::HashSet::new();
        let mut drained: usize = 0;
        let mut dirs: std::collections::HashMap<WorkspaceId, Option<PathBuf>> =
            std::collections::HashMap::new();
        let mut writes: std::collections::HashMap<PathBuf, IndexWrites> =
            std::collections::HashMap::new();
        while let Some((workspace, update)) = self.next_index_update() {
            drained += 1;
            let ws = &mut self.workspaces[workspace];
            match update {
                IndexUpdate::Shard { rel_path, shard } => {
                    // Merged on top of a reindex, the shard would double each
                    // name of the file, and a call to a doubled name links to
                    // nothing.
                    let file = crate::code_index::build::file_id(&rel_path);
                    if ws.file_paths.get(&file).is_none() {
                        ws.code_graph.insert_shard(shard);
                        ws.file_paths.insert(file, PathBuf::from(&rel_path));
                        ws.index_generation += 1;
                    }
                },
                IndexUpdate::Complete {
                    manifest,
                    walked,
                    walk_epoch,
                    display,
                } => {
                    resolve_pending.insert(workspace);
                    completed.insert(workspace);
                    self.seed_finder_paths(workspace, walked, walk_epoch, display);
                    if let Some(dir) = self.index_dir_for_workspace(workspace, &mut dirs) {
                        writes.entry(dir).or_default().completed = Some(manifest);
                    }
                },
                IndexUpdate::Reindex {
                    file,
                    rel_path,
                    shard,
                    persist,
                    extraction,
                } => {
                    let to_persist =
                        persist.then(|| (codegraph::encode_shard(&shard), shard.content_hash));
                    if let Some(extraction) = extraction {
                        ws.store_index_extraction(extraction);
                    }
                    ws.code_graph.apply_reindex(file, shard);
                    ws.file_paths.insert(file, PathBuf::from(&rel_path));
                    ws.index_generation += 1;
                    resolve_pending.insert(workspace);
                    if let Some((bytes, content_hash)) = to_persist
                        && let Some(dir) = self.index_dir_for_workspace(workspace, &mut dirs)
                    {
                        let entry = writes.entry(dir).or_default();
                        entry.shards.push((rel_path.clone(), bytes));
                        entry.manifest_edits.push(ManifestEdit::Set {
                            rel_path,
                            content_hash,
                        });
                    }
                },
                IndexUpdate::Remove { file, rel_path } => {
                    ws.code_graph.apply_remove(file);
                    ws.file_paths.remove(&file);
                    ws.index_generation += 1;
                    resolve_pending.insert(workspace);
                    if let Some(dir) = self.index_dir_for_workspace(workspace, &mut dirs) {
                        let entry = writes.entry(dir).or_default();
                        entry.deleted_shards.push(rel_path.clone());
                        entry.manifest_edits.push(ManifestEdit::Remove { rel_path });
                    }
                },
            }

            if index_turn_spent(drained, self.executor.now().duration_since(started)) {
                // The remainder merges on the next turn, and merging it shows
                // nothing, so the wake asks for the turn and not for a frame.
                self.drain_notify.notify_one();
                break;
            }
        }

        if !writes.is_empty() {
            let fs = self.fs_host.clone();
            self.executor
                .spawn_blocking(move || {
                    for (dir, batch) in writes {
                        match crate::code_index::store::apply_index_writes(&dir, batch, fs.as_ref())
                        {
                            Ok(pruned) if pruned > 0 => tracing::info!(
                                target: "stoat::app",
                                pruned,
                                "pruned stale index shards",
                            ),
                            Ok(_) => {},
                            Err(err) => tracing::warn!(
                                target: "stoat::app",
                                %err,
                                dir = %dir.display(),
                                "index writes failed",
                            ),
                        }
                    }
                })
                .detach();
        }

        for workspace in resolve_pending {
            if let Some(ws) = self.workspaces.get_mut(workspace) {
                ws.code_graph.reresolve_unresolved();
                // Counting the edges walks every live one of them twice, which
                // is the whole graph for a line no subscriber takes.
                if completed.contains(&workspace)
                    && tracing::enabled!(target: "stoat::app", tracing::Level::INFO)
                {
                    let stats = ws.code_graph.stats();
                    tracing::info!(
                        target: "stoat::app",
                        symbols = stats.symbols,
                        edges = stats.edges,
                        unresolved = stats.unresolved_edges,
                        "code graph resolved after index build",
                    );
                }
            }
        }

        let elapsed = self.executor.now().duration_since(started);
        if drained > 0 && elapsed > SLOW_DRAIN_THRESHOLD {
            tracing::warn!(
                target: "stoat::app",
                drained,
                elapsed_ms = elapsed.as_millis() as u64,
                "index update drain exceeded the slow threshold",
            );
        }
    }

    /// The next update to merge and the workspace it is for.
    ///
    /// The active workspace goes first, since that is where a hop waits for the
    /// graph.
    fn next_index_update(&mut self) -> Option<(WorkspaceId, IndexUpdate)> {
        if let Ok(update) = self.active_workspace_mut().index_update_rx.try_recv() {
            return Some((self.active_workspace, update));
        }
        self.workspaces
            .iter_mut()
            .find_map(|(id, ws)| Some((id, ws.index_update_rx.try_recv().ok()?)))
    }

    /// Load the windows file at `path` for the start's reopen of the
    /// remembered windows.
    ///
    /// The reopen waits until the terminal says whether it can show Extended
    /// Windows. A missing file reopens nothing. An unreadable or malformed file
    /// reopens nothing, logs a warning, and stays as it is until the registry is
    /// saved over it. With persistence disabled this does nothing.
    ///
    /// The read blocks. The file is a few short rows read once before the run
    /// loop, and a read on the pool would let a frame run before the reopen has
    /// anything to decide.
    ///
    /// See also:
    /// - [`Self::reopen_remembered_windows`], which reopens what this loads.
    pub fn load_windows_state(&mut self, path: PathBuf) {
        if self.persistence_disabled {
            return;
        }

        let remembered = match window_state::read_windows_state(&path, &*self.fs_host) {
            Ok(state) => state,
            Err(err) if err.kind() == io::ErrorKind::NotFound => WindowsStateV1::default(),
            Err(err) => {
                tracing::warn!(
                    target: "stoat::app",
                    ?path,
                    %err,
                    "remembered windows unreadable, starting with the main window",
                );
                WindowsStateV1::default()
            },
        };
        self.window_memory = WindowMemory::Pending { path, remembered };
    }

    /// Reopen the windows the loaded windows file remembers, once the terminal
    /// can show them.
    ///
    /// Returns whether this call settled the start's reopen. The reopen waits
    /// until a stoatty at [`WINDOW_STREAM_PROTOCOL`] or later and its window
    /// socket are both there. A terminal that answers that it cannot show
    /// Extended Windows settles it with nothing reopened and turns the memory
    /// off, so this process never writes over the file.
    ///
    /// Each Extended Window opens by name at its remembered size, in the file's
    /// order, and the main window returns to its remembered place in Window
    /// order. The main window's row gives that place alone, since the main
    /// window keeps its name. A row with a blank name, or with a name a window
    /// already has, opens nothing and takes no place. A row missing either
    /// dimension opens at the main window's size. The terminal focuses the
    /// window it opened last, so it is asked to raise the main window after
    /// the opens, which keeps the focus there.
    ///
    /// Each row's Global Panes return to the column of the window the row
    /// opened. A row that opened nothing gives them to the main window's
    /// column, below the main window's own, as a closed window does. A
    /// remembered terminal returns without a shell, and
    /// [`Self::global_respawn_pending`] asks for a fresh one.
    ///
    /// Settling the reopen, whether or not it opened anything, merges each
    /// loaded workspace's layouts for windows that are not open into its main
    /// layout. A session restored while the reopen waited keeps those layouts
    /// parked until then, since their windows may be about to open.
    ///
    /// See also:
    /// - [`Self::load_windows_state`], which loads what this reopens.
    /// - [`Self::abandon_window_memory`] for a window socket that never connects.
    pub fn reopen_remembered_windows(&mut self) -> bool {
        if !matches!(self.window_memory, WindowMemory::Pending { .. }) {
            return false;
        }
        if !self.extended_windows_on() {
            let capable = self.stoatty && self.stoatty_protocol >= WINDOW_STREAM_PROTOCOL;
            if !self.terminal_reported || capable {
                return false;
            }
            self.window_memory = WindowMemory::Off;
            self.merge_unopened_layouts_everywhere();
            return true;
        }

        let WindowMemory::Pending { path, remembered } =
            std::mem::replace(&mut self.window_memory, WindowMemory::Off)
        else {
            return false;
        };
        self.window_memory = WindowMemory::Live { path };

        let main_at = remembered.windows.iter().position(|row| row.main);
        let mut opened = 0;
        let mut before_main = 0;
        let mut homes = vec![MAIN_WINDOW; remembered.windows.len()];
        for (index, row) in remembered.windows.iter().enumerate() {
            let name = row.name.trim();
            if row.main || name.is_empty() || self.windows.by_name(name).is_some() {
                continue;
            }

            let (cols, rows) = match (row.cols, row.rows) {
                (0, _) | (_, 0) => {
                    let main = self.main_surface().size;
                    (main.width, main.height)
                },
                size => size,
            };
            homes[index] = self.open_window_sized(name.to_owned(), cols, rows);
            opened += 1;
            if main_at.is_some_and(|at| index < at) {
                before_main += 1;
            }
        }

        if before_main > 0 {
            self.windows.set_order(MAIN_WINDOW, before_main + 1);
        }
        if opened > 0 {
            self.raise_window(MAIN_WINDOW);
        }

        // The main row restores first, so a row that opened nothing appends
        // below the main window's own panes, wherever its row sits.
        let mut placed: Vec<_> = remembered.windows.into_iter().zip(homes).collect();
        placed.sort_by_key(|(row, _)| !row.main);
        for (row, home) in placed {
            self.restore_global(home, row.global);
        }

        self.merge_unopened_layouts_everywhere();
        true
    }

    /// Turn the window memory off while the start's reopen still waits.
    ///
    /// A window socket that fails to connect never will, so nothing could
    /// reopen after it. Returns whether this call settled the reopen. Settling
    /// it merges the window layouts that waited for it, as a reopen that opens
    /// nothing does.
    pub fn abandon_window_memory(&mut self) -> bool {
        if !matches!(self.window_memory, WindowMemory::Pending { .. }) {
            return false;
        }
        self.window_memory = WindowMemory::Off;
        self.merge_unopened_layouts_everywhere();
        true
    }

    /// Whether this process knows which windows it shows.
    ///
    /// A restored layout for a window that is not open waits on this, since
    /// the start's reopen of the remembered windows may be about to open that
    /// window. A process that loaded no windows file knows from the start.
    ///
    /// See also:
    /// - [`Self::reopen_remembered_windows`], which settles it and merges the layouts that waited.
    pub fn window_layouts_settled(&self) -> bool {
        !matches!(self.window_memory, WindowMemory::Pending { .. })
    }

    /// Merge each loaded workspace's layouts for windows that are not open
    /// into that workspace's main layout.
    ///
    /// A restore that lands while the start's reopen waits leaves its layouts
    /// parked, so settling the reopen runs this for every workspace.
    fn merge_unopened_layouts_everywhere(&mut self) {
        let ids: Vec<WorkspaceId> = self.workspaces.keys().collect();
        for id in ids {
            self.merge_unopened_window_layouts(id);
        }
    }

    /// Rehydrate the active workspace from its most-recently-modified
    /// persisted file under `$XDG_STATE_HOME/stoat/workspaces/<hash>/`. The
    /// binary only invokes this when the user passes `--continue`; a bare
    /// `stoat` launch leaves the default fresh workspace in place so each
    /// session starts clean. Tests intentionally skip this to stay isolated
    /// from the real state directory.
    ///
    /// Returns the file the restore reads, or `None` when there is none. The
    /// read runs off the main thread, so [`Self::sweep_stale_state`] keeps that
    /// file out of its sweep. The workspace stands for the session meanwhile, as
    /// [`Workspace::restoring`] describes.
    pub fn load_active_workspace_state(&mut self) -> Option<PathBuf> {
        let git_root = self.active_workspace().git_root.clone();
        let files = match crate::workspace::list_workspace_files(&git_root, &*self.fs_host) {
            Ok(files) => files,
            Err(err) => {
                tracing::warn!(?err, "could not resolve workspace state directory");
                return None;
            },
        };
        let path = files.into_iter().next()?;
        let workspace = self.active_workspace;
        if let Some(meta) = registry::read_meta(&registry::meta_path_for(&path), &*self.fs_host) {
            let ws = self.active_workspace_mut();
            ws.parent = meta.parent;
            ws.restoring = Some(SavedSession {
                uid: meta.uid,
                name: meta.name,
                path: path.clone(),
            });
        }
        self.spawn_workspace_restore(workspace, path.clone());
        Some(path)
    }

    /// Remove the session files and hook sockets in the state directory that
    /// have gone unused for longer than `session.retention_days`.
    ///
    /// A start of stoat runs this once, after the restore is scheduled. `keep`
    /// names the file that restore reads, which stays whatever its age.
    /// `socket_is_live` reports whether a server still answers on a socket, so
    /// the socket of another running instance stays. A retention of 0 turns the
    /// sweep off.
    ///
    /// Every failure is logged and skipped, so a start never aborts here.
    pub fn sweep_stale_state(&self, keep: Option<&Path>, socket_is_live: &dyn Fn(&Path) -> bool) {
        let days = self
            .settings
            .session_retention_days
            .unwrap_or(crate::state_sweep::DEFAULT_RETENTION_DAYS);
        if days == 0 {
            return;
        }
        let retention = std::time::Duration::from_secs(u64::from(days) * 86_400);

        let dirs = stoat_log::state_dir().and_then(|state_dir| {
            Ok((
                state_dir,
                crate::run::agent_socket_dir()?,
                stoat_log::workspace_state_dir()?,
            ))
        });
        let (state_dir, socket_dir, workspaces_dir) = match dirs {
            Ok(dirs) => dirs,
            Err(err) => {
                tracing::warn!(
                    target: "stoat::state_sweep",
                    %err,
                    "state directory unresolved; stale state stays",
                );
                return;
            },
        };

        let report = crate::state_sweep::sweep(
            &*self.fs_host,
            &[state_dir, socket_dir],
            &workspaces_dir,
            self.executor.system_now(),
            retention,
            keep,
            socket_is_live,
        );
        if report.removed_files > 0 || report.removed_dirs > 0 {
            tracing::info!(
                target: "stoat::state_sweep",
                removed_files = report.removed_files,
                removed_dirs = report.removed_dirs,
                "swept stale state",
            );
        }
    }

    /// Kick off an off-thread restore of `workspace` from `path`.
    ///
    /// Shows a "restoring session" badge and replays the persisted buffers on
    /// the blocking pool. `install_pending_workspace_restores` installs
    /// the result on the next [`Self::drive_background`], or drops it if the
    /// workspace stopped being fresh while the restore ran. Keeping the read and
    /// op-log replay off the main thread lets the first frame paint immediately.
    pub fn spawn_workspace_restore(&mut self, workspace: WorkspaceId, path: PathBuf) {
        self.show_restore_badge(workspace);

        let executor = self.executor.clone();
        let fs_host = self.fs_host.clone();
        let pending = self.pending_workspace_restores.clone();
        self.spawn_woken(async move {
            let outcome = executor
                .spawn_blocking({
                    let path = path.clone();
                    move || crate::workspace::persist::read_restore_parts(&path, &*fs_host)
                })
                .await;
            pending
                .lock()
                .expect("pending workspace restores mutex")
                .push(PendingWorkspaceRestore {
                    workspace,
                    path: Some(path),
                    outcome,
                });
        })
        .detach();
    }

    /// Kick off an off-thread install of `state` into `workspace`, which a copy
    /// of a live workspace makes.
    ///
    /// Shows the "restoring session" badge and replays the buffers on the
    /// blocking pool. `install_pending_workspace_restores` installs the
    /// result as it installs a session restore, so the run loop pays for no op
    /// log replay.
    pub fn spawn_state_restore(
        &mut self,
        workspace: WorkspaceId,
        state: crate::workspace::persist::WorkspaceStateV1,
    ) {
        self.show_restore_badge(workspace);

        let executor = self.executor.clone();
        let pending = self.pending_workspace_restores.clone();
        self.spawn_woken(async move {
            let parts = executor
                .spawn_blocking(move || crate::workspace::persist::restore_parts(state))
                .await;
            pending
                .lock()
                .expect("pending workspace restores mutex")
                .push(PendingWorkspaceRestore {
                    workspace,
                    path: None,
                    outcome: Ok(parts),
                });
        })
        .detach();
    }

    /// Show the "restoring session" badge on `workspace`, in place of any
    /// earlier one.
    fn show_restore_badge(&mut self, workspace: WorkspaceId) {
        let Some(ws) = self.workspaces.get_mut(workspace) else {
            return;
        };
        ws.badges
            .remove_by_source(crate::badge::BadgeSource::SessionRestore);
        ws.badges.insert(crate::badge::Badge {
            source: crate::badge::BadgeSource::SessionRestore,
            anchor: crate::badge::Anchor::BottomRight,
            state: crate::badge::BadgeState::Active,
            label: "restoring session".to_string(),
            detail: None,
        });
    }

    /// Persist a workspace's state, serializing it off this thread.
    ///
    /// Runs on every workspace switch, open and close, and on the input-armed
    /// throttle that bounds how much of a live session a crash costs, so the
    /// snapshot is taken here and the RON encoding and writes happen on the
    /// blocking pool. What lands on disk is the workspace as it stood at this
    /// call, whatever it does afterwards.
    ///
    /// A second save of the same workspace replaces the first's task in
    /// [`Self::pending_workspace_saves`], but the pool still runs the first.
    /// Each save takes a sequence number from the workspace's
    /// [`crate::workspace::SaveGate`] with its snapshot, so a write that lands
    /// after a newer one writes nothing, and none lands once a close or a
    /// delete retires the gate.
    ///
    /// No-op when [`Self::persistence_disabled`] is set (used by the test
    /// harness to keep the real `$XDG_STATE_HOME` pristine) or when the
    /// workspace is still in its freshly-created state per
    /// [`Workspace::is_fresh`], so launches without `--continue` do not
    /// write a throwaway session file. The holder of Global Panes is never
    /// saved, since it is no session.
    pub fn save_workspace(&mut self, workspace: WorkspaceId) {
        let ws = self.workspaces.get(workspace);
        let Some(path) = ws.and_then(|ws| self.workspace_save_path(ws)) else {
            return;
        };

        let ws = &mut self.workspaces[workspace];
        let (state, meta) = (ws.to_state(), ws.meta());
        let gate = Arc::clone(&ws.save_gate);
        let seq = gate.issue();

        let fs = self.fs_host.clone();
        let task = self.executor.spawn_blocking(move || {
            // The snapshot resolved its selection endpoints on the run loop.
            // Re-taking them rebuilds a buffer per compacted one an editor
            // shows, which is why that half happens here.
            let mut state = state;
            state.resolve_reanchors();
            let written =
                crate::workspace::write_state_gated(&gate, seq, &state, &meta, &path, fs.as_ref());
            if let Err(err) = written {
                tracing::warn!(?path, ?err, "failed to save workspace state");
            }
        });
        self.pending_workspace_saves.insert(workspace, task);

        let snapshot_due = self
            .last_session_snapshot
            .is_none_or(|last| self.executor.now() >= last + SESSION_SNAPSHOT_MIN_GAP);
        if snapshot_due {
            self.log_session_snapshot("save");
        }
    }

    /// Persist a workspace's state before returning.
    ///
    /// For callers whose next statement depends on the write having happened.
    /// Quit breaks out of the run loop immediately after, and closing a
    /// workspace deletes the files this writes. A deferred write would lose the
    /// race in the first case and win it in the second, resurrecting the state
    /// of a workspace that was just closed.
    pub fn save_workspace_now(&mut self, workspace: WorkspaceId) {
        let ws = self.workspaces.get(workspace);
        let Some(path) = ws.and_then(|ws| self.workspace_save_path(ws)) else {
            return;
        };
        if let Err(err) = self.workspaces[workspace].save_state(&path, &*self.fs_host) {
            tracing::warn!(?path, ?err, "failed to save workspace state");
        }
    }

    /// Where `ws` persists, or `None` when it is not persisted at all.
    ///
    /// The holder of Global Panes is never persisted, since it is no session.
    pub fn workspace_save_path(&self, ws: &Workspace) -> Option<PathBuf> {
        if self.persistence_disabled || ws.global_holder || ws.is_fresh() {
            return None;
        }
        match crate::workspace::state_path_for(&ws.git_root, ws.uid, &*self.fs_host) {
            Ok(path) => Some(path),
            Err(err) => {
                tracing::warn!(?err, "could not resolve workspace state path");
                None
            },
        }
    }

    /// Persist every open workspace. Invoked on quit so workspaces that were
    /// left in the background get their latest state written out.
    pub fn save_all_workspaces(&mut self) {
        for id in self.workspaces.keys().collect::<Vec<_>>() {
            self.save_workspace_now(id);
        }
    }

    /// The registry as the windows file remembers it, in Window order.
    ///
    /// Each window's size is its surface's, so the seated window's comes from
    /// [`Self::surface`]. Each row holds its window's Global Panes, as
    /// [`Self::remembered_global`] gives them.
    pub fn windows_state(&self) -> WindowsStateV1 {
        let windows = self
            .windows
            .iter()
            .map(|window| {
                let size = match window.id == self.windows.seated {
                    true => self.surface.size,
                    false => window.surface.size,
                };
                RememberedWindow {
                    name: window.name.clone(),
                    main: window.id == MAIN_WINDOW,
                    cols: size.width,
                    rows: size.height,
                    global: self.remembered_global(window.id),
                }
            })
            .collect();
        WindowsStateV1 { windows }
    }

    /// Save the registry to the windows file, writing on the blocking pool.
    ///
    /// Every open, close, rename and reorder of a window saves through here,
    /// and so do a change to a window's Global Panes and a window's resize
    /// once it settles. The snapshot is taken at this call, so what lands is
    /// the registry as it stood then. Each save takes a sequence number with
    /// its snapshot, so a write that lands after a newer one writes nothing.
    ///
    /// Saves only after the start's reopen ran under a terminal that shows
    /// Extended Windows, and never with persistence disabled. A process on a
    /// plain terminal leaves the file for the next start under stoatty.
    ///
    /// See also:
    /// - [`Self::save_windows_state_now`] for the save of a quit.
    /// - [`debounce::arm_windows_save`] for the wait a resize takes.
    pub fn save_windows_state(&self) {
        let Some((path, state)) = self.windows_state_snapshot() else {
            return;
        };
        let gate = Arc::clone(&self.windows_save_gate);
        let seq = gate.issue();

        // The pool holds the write from this call on, so the task that reports
        // its end keeps nothing alive.
        let fs = self.fs_host.clone();
        self.executor
            .spawn_blocking(move || {
                Self::write_windows_in_order(&gate, seq, &path, &state, fs.as_ref());
            })
            .detach();
    }

    /// Save the registry to the windows file before returning.
    ///
    /// The save of a quit, which breaks out of the run loop before a write on
    /// the pool is sure to land. It records the last size of every window, and
    /// a save still queued on the pool lands nothing after it.
    pub fn save_windows_state_now(&self) {
        let Some((path, state)) = self.windows_state_snapshot() else {
            return;
        };
        let seq = self.windows_save_gate.issue();
        Self::write_windows_in_order(&self.windows_save_gate, seq, &path, &state, &*self.fs_host);
    }

    /// Where the windows file is and what it should hold, or `None` while this
    /// process does not save it.
    fn windows_state_snapshot(&self) -> Option<(PathBuf, WindowsStateV1)> {
        if self.persistence_disabled {
            return None;
        }
        let WindowMemory::Live { path } = &self.window_memory else {
            return None;
        };
        Some((path.clone(), self.windows_state()))
    }

    /// Write `state` to the windows file at `path` as the save numbered `seq`
    /// of `gate`, and log a failure.
    fn write_windows_in_order(
        gate: &SaveGate,
        seq: u64,
        path: &Path,
        state: &WindowsStateV1,
        fs: &dyn FsHost,
    ) {
        let written =
            gate.write_in_order(seq, || window_state::write_windows_state(path, state, fs));
        if let Err(err) = written {
            tracing::warn!(?path, ?err, "failed to save the remembered windows");
        }
    }

    /// Log one `debug` line on `stoat::session` that says what the user has
    /// open and where they are, so a reader of the session log finds the open
    /// files of any moment from the nearest line.
    ///
    /// `reason` names the event that asked for the line. The line lists every
    /// open path, so it is built only when the target logs at `debug`.
    pub fn log_session_snapshot(&mut self, reason: &str) {
        if !tracing::enabled!(target: "stoat::session", tracing::Level::DEBUG) {
            return;
        }
        self.last_session_snapshot = Some(self.executor.now());

        let cursor = self.focused_cursor_pos().map(|(_, offset)| offset);
        let focused = self.focused_editor_ids().map(|(_, buffer)| buffer);
        let ws = self.active_workspace();
        tracing::debug!(
            target: "stoat::session",
            reason,
            workspace = %ws.display_name(),
            root = %ws.git_root.display(),
            tabs = ws.tabs.len(),
            tab = ws.active_tab,
            buffers = ws.buffers.len(),
            open = ?ws.buffers.open_paths(),
            focused = ?focused.and_then(|buffer| ws.buffers.path_for(buffer)),
            ?cursor,
            mode = %self.focused_mode(),
            "session snapshot"
        );
    }

    /// Apply what the outside world pushed at the editor since the last pass,
    /// and report whether any of it dispatched.
    ///
    /// Language servers and the debounce timers both deliver on their own
    /// schedule, so every entry point that is about to act on editor state
    /// drains them first. Written once here because a drain enumerated in one
    /// entry point and not another silently never runs there.
    ///
    /// [`debounce::drain_fs_watch_events`] is deliberately absent. It arms the
    /// debounce windows rather than dispatching them, so it has nothing to
    /// report and belongs at the event edge.
    pub fn drain_external(&mut self) -> bool {
        crate::lsp::drain::drain_lsp_notifications(self);
        crate::lsp::drain::drain_lsp_incoming_requests(self);
        crate::lsp::drain::install_pending_lsp_host(self);

        let diff_refresh = debounce::drain_pending_diff_refresh(self);
        let code_search = debounce::drain_pending_code_search(self);
        let index_edits = debounce::drain_pending_index_edits(self);
        let autosave = debounce::drain_pending_workspace_autosave(self);
        let windows_save = debounce::drain_pending_windows_save(self);
        let signature_help = debounce::drain_pending_signature_help(self);
        let watched_file_walks = debounce::drain_watched_file_walks(self);
        if self.active_workspace().left_tree.is_some() {
            self.sync_repo_root();
        }

        diff_refresh
            || code_search
            || index_edits
            || autosave
            || windows_save
            || signature_help
            || watched_file_walks
    }

    /// Where the user is before a call that moves focus, for
    /// [`Self::log_focus_change`] to compare against after the call.
    ///
    /// `None` when the `stoat::focus` log is off, so a run without the line
    /// takes no snapshot and no copy of the mode.
    pub fn focus_before_change(&self) -> Option<FocusSnapshot> {
        tracing::enabled!(target: "stoat::focus", tracing::Level::DEBUG)
            .then(|| self.focus_snapshot())
    }

    fn focus_snapshot(&self) -> FocusSnapshot {
        let ws = self.active_workspace();
        FocusSnapshot {
            workspace: self.active_workspace,
            tab: ws.active_tab,
            pane: ws.panes.pane(ws.panes.focus()).index,
            dock: match ws.focus {
                FocusTarget::Dock(dock) => Some(dock),
                FocusTarget::SplitPane => None,
            },
            buffer: self.focused_editor_ids().map(|(_, buffer)| buffer),
            mode: self.focused_mode().to_owned(),
        }
    }

    /// Log one `debug` line on `stoat::focus` when the user is no longer where
    /// `before` says.
    ///
    /// The line comes from a compare, not from the setters. The mode and the
    /// pane focus change at many sites, and some of them go around the setters,
    /// so a line per setter misses some moves and repeats others.
    pub fn log_focus_change(&mut self, before: Option<FocusSnapshot>) {
        let Some(before) = before else {
            return;
        };
        let after = self.focus_snapshot();
        if after == before {
            return;
        }

        let cursor = self.focused_cursor_pos().map(|(_, offset)| offset);
        let ws = self.active_workspace();
        let path = match after.buffer {
            Some(buffer) => ws
                .buffers
                .path_for(buffer)
                .map_or(Cow::Borrowed("scratch"), Path::to_string_lossy),
            None => Cow::Borrowed("none"),
        };
        tracing::debug!(
            target: "stoat::focus",
            workspace = %ws.display_name(),
            tab = after.tab,
            pane = after.pane,
            dock = ?after.dock,
            %path,
            mode = %after.mode,
            ?cursor,
            "focus changed"
        );
    }

    /// Spawn `future` on the executor and wake the run loop once it
    /// resolves, so a background result that drives a render lands
    /// without waiting for the next keystroke.
    ///
    /// Binds [`Executor::spawn_with_redraw`] to this app's
    /// [`Self::redraw_notify`]. The wake fires inside the returned task's
    /// final poll, before the task holds its value, so the pass it starts
    /// sometimes finds the task still pending. A pump that polls the task with
    /// [`stoat_scheduler::notify_waker`] of the same notify gets another pass when
    /// the value lands.
    pub fn spawn_woken<F>(&self, future: F) -> stoat_scheduler::Task<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.executor
            .spawn_with_redraw(self.redraw_notify.clone(), future)
    }

    /// Show `text` as the transient status message for [`STATUS_MESSAGE_TTL`].
    ///
    /// Stamps a fresh deadline and arms a timer that wakes the run loop when it
    /// elapses, so an idle screen retires the message on its own. A later call
    /// replaces the message and cancels the prior timer.
    ///
    /// The status row paints one line, so `text` is flattened into one. A
    /// message carrying the output of a failed command reaches here with the
    /// newlines and control characters that output had.
    ///
    /// Each call logs the flattened text at `info` on `stoat::status`, so the
    /// session log holds every message the user saw.
    ///
    /// The message takes the alert kind. [`Self::notify`] shows a message of
    /// another kind.
    pub fn set_status(&mut self, text: impl Into<String>) {
        let shown = self
            .pending_message
            .insert(sanitize::sanitize_status_text(&text.into()));
        tracing::info!(target: "stoat::status", text = %shown, "status message");
        self.pending_message_kind = MessageKind::Alert;
        self.pending_message_deadline = Some(self.executor.now() + STATUS_MESSAGE_TTL);

        let timer = self.executor.timer(STATUS_MESSAGE_TTL);
        self.pending_message_expiry = Some(self.spawn_woken(async move {
            timer.await;
        }));
    }

    /// Show `text` as the transient status message, in the color of `kind`.
    ///
    /// The message expires, logs, and flattens as a [`Self::set_status`]
    /// message does.
    pub fn notify(&mut self, kind: MessageKind, text: impl Into<String>) {
        self.set_status(text);
        self.pending_message_kind = kind;
    }

    /// Raise `badge` in the active workspace's tray for [`STATUS_MESSAGE_TTL`],
    /// after which the next frame takes it down.
    ///
    /// A timer wakes the run loop at the deadline, so an idle screen retires
    /// the badge without waiting for input.
    pub fn raise_notice(&mut self, badge: crate::badge::Badge) {
        let deadline = self.executor.now() + STATUS_MESSAGE_TTL;
        self.active_workspace_mut()
            .badges
            .insert_until(badge, deadline);

        let timer = self.executor.timer(STATUS_MESSAGE_TTL);
        self.badge_expiry = Some(self.spawn_woken(async move {
            timer.await;
        }));
    }

    /// Whether any background diff warm is in flight, driving the status bar's
    /// transient diff spinner segment and keeping the frame clock ticking so it
    /// animates.
    pub fn diff_warm_busy(&self) -> bool {
        self.pending_diff_warm.is_some()
    }

    /// The binding `key` resolves to, deriving it on the first reader and
    /// answering the rest from `memo`.
    ///
    /// Takes the memo by reference rather than holding it on the pass, because
    /// it is only good for the one key press it was derived for and a field
    /// would outlive that.
    pub fn keymap_lookup<'memo>(
        &self,
        key: &KeyEvent,
        memo: &'memo mut KeymapLookup,
    ) -> &'memo Option<BoundActions> {
        memo.0.get_or_insert_with(|| {
            #[cfg(any(test, feature = "test-support"))]
            self.keymap_lookups.set(self.keymap_lookups.get() + 1);

            let state = StoatKeymapState::from_stoat(self);
            self.keymap.lookup_with_capture(&state, key)
        })
    }

    /// The terminal or agent session that takes raw keystrokes, if any.
    ///
    /// `Some` for a focused `View::Agent` or `View::Terminal` split pane in
    /// normal mode, the mode such a pane rests in. The pane has no text to
    /// edit, so its normal mode sends each key to the child. Any other mode is
    /// a chord in progress, and its keys go to the keymap.
    ///
    /// An open modal outranks passthrough whether or not it has an input, and
    /// so does the reword input of a paused rebase. The Ctrl-C branch in
    /// [`Self::handle_key`] encodes the same order.
    ///
    /// A pane with a file open still on its way answers `None`, so the keys
    /// typed before the buffer shows do not reach the shell it covers.
    ///
    /// A binding that names the pane kind outranks passthrough for a key that
    /// types no character. See [`Self::passthrough_binding`].
    pub fn term_input_target(&self) -> Option<TermId> {
        if self.focused_editor_ids().is_some() || active_modal(self).is_some() {
            return None;
        }
        let term_id = self.focused_term_id()?;
        if self.focused_mode() != "normal" {
            return None;
        }

        let panes = &self.active_workspace().panes;
        let pane = panes.pane(panes.focus());
        pane.awaits.is_none().then_some(term_id)
    }

    /// The binding that takes `key` away from the child of a pane in
    /// passthrough, if one does.
    ///
    /// Only a binding that names the pane kind is a candidate. A binding that
    /// names the mode alone, such as normal-mode Escape, is an editor key that
    /// a terminal at rest also matches. A printable key is never looked up, so
    /// typing derives no keymap state.
    pub fn passthrough_binding(&self, key: &KeyEvent) -> Option<BoundActions> {
        if is_printable_key(key) {
            return None;
        }
        let pane = keymap_state::pane_predicate(self.active_workspace())?;

        #[cfg(any(test, feature = "test-support"))]
        self.keymap_lookups.set(self.keymap_lookups.get() + 1);

        self.keymap
            .lookup_scoped(&StoatKeymapState::from_stoat(self), key, "pane", pane)
    }

    /// Return the terminal's view to the live screen, so input sent to the
    /// child lands in sight.
    ///
    /// Answers [`UpdateEffect::Redraw`] when the view was back in history,
    /// because the jump shows before the child echoes anything, and a key the
    /// child does not echo asks for no repaint at all.
    pub fn show_term_live_screen(&mut self, term_id: TermId) -> UpdateEffect {
        let moved = self
            .active_workspace_mut()
            .terms
            .get_mut(term_id)
            .is_some_and(|session| session.term.scroll_to_bottom());
        match moved {
            true => UpdateEffect::Redraw,
            false => UpdateEffect::None,
        }
    }

    /// Write raw bytes to an agent's PTY.
    ///
    /// Uses `now_or_never` because both the local PTY and the test fake finish
    /// the moment the bytes are queued, so keystrokes reach the agent in order
    /// without spawning a task. The local session hands them to a writer
    /// thread, so a child that has stopped reading parks that thread rather
    /// than this one, and nothing here can stall input.
    ///
    /// An error means the session can no longer take bytes at all, which for
    /// the local one means its writer thread has exited. It is warned about and
    /// dropped, since a keystroke has nowhere else to go.
    pub fn write_to_term(&self, agent_id: TermId, bytes: &[u8]) {
        let Some(session) = self
            .active_workspace()
            .terms
            .get(agent_id)
            .map(|agent| agent.session.clone())
        else {
            return;
        };

        match session.write(bytes).now_or_never() {
            Some(Ok(())) => {},
            Some(Err(err)) => {
                tracing::warn!(target: "stoat::agent", %err, "failed to write to agent pty");
            },
            None => {
                tracing::warn!(target: "stoat::agent", "agent pty write did not complete synchronously");
            },
        }
    }

    pub fn take_pending_count(&mut self) -> Option<u32> {
        self.pending_count.take()
    }

    /// Move any armed register selection onto the command about to run.
    ///
    /// Called once per dispatch, before the handler, so the selection belongs
    /// to exactly one command and the command after it reads the unnamed
    /// register again.
    pub fn take_selected_register(&mut self) {
        self.command_register = self.selected_register.take();
    }

    /// The register the running command reads, which is the unnamed one unless
    /// `SelectRegister` named another.
    ///
    /// A handler asking twice gets the same answer, since the dispatch that
    /// called it already spent the selection on its behalf.
    pub fn active_register(&self) -> register::Register {
        self.command_register.unwrap_or(register::Register::Unnamed)
    }

    /// The register a macro records into or replays from, `@` when the command
    /// named none.
    ///
    /// Macros default away from the unnamed register because that one is where
    /// every yank and delete lands. Sharing it lets any edit between recording
    /// a macro and replaying it destroy the macro.
    pub fn macro_register(&self) -> register::Register {
        self.command_register
            .unwrap_or(register::Register::Named('@'))
    }

    /// The focused document editor's buffer and primary cursor offset, or `None`
    /// when no document editor has focus.
    ///
    /// Sampled before and after a key so the post-key view-follow can tell when
    /// the key moved the cursor and the view must follow it.
    pub fn focused_cursor_pos(&mut self) -> Option<(BufferId, usize)> {
        let editor = focused_editor_mut(self)?;
        let snapshot = editor.display_map.snapshot();
        let buffer_snapshot = snapshot.buffer_snapshot();
        let sel = editor.selections.newest_anchor();
        let offset = stoat_text::cursor_offset(
            buffer_snapshot.rope(),
            buffer_snapshot.resolve_anchor(&sel.tail()),
            buffer_snapshot.resolve_anchor(&sel.head()),
        );
        Some((editor.buffer_id, offset))
    }

    /// The Cmd that the palette's Run Block shows, or `None` while no Run Block
    /// shows.
    pub fn run_block_cmd(&self) -> Option<CmdId> {
        self.command_palette
            .as_ref()?
            .block
            .as_ref()
            .map(|block| block.cmd)
    }

    /// The scratch editor the open modal types into, or `None` when no modal is
    /// open or the open one has no input of its own.
    ///
    /// A picker without an input (the jumplist, diagnostics, and location pickers,
    /// the quit prompt, the git status panel, the Commit Preview)
    /// answers `None` so the caller keeps resolving through the panes behind it,
    /// which is where the keys it does handle land.
    pub fn active_modal_input(&self) -> Option<(EditorId, BufferId)> {
        let input = match active_modal(self)? {
            ActiveModal::WorkspacePicker => &self.workspace_picker.as_ref()?.input,
            ActiveModal::JobList => &self.job_list.as_ref()?.input,
            ActiveModal::CommitPicker => &self.commit_picker.as_ref()?.input,
            ActiveModal::FileFinder => &self.file_finder.as_ref()?.input,
            ActiveModal::SymbolFinder => &self.symbol_finder.as_ref()?.input,
            ActiveModal::CodeSearch => &self.code_search.as_ref()?.input,
            ActiveModal::Palette | ActiveModal::RunBlock => {
                self.command_palette.as_ref()?.focused_input()?
            },
            ActiveModal::Help => &self.help.as_ref()?.input,
            ActiveModal::Rename => &self.rename_input.as_ref()?.input,
            ActiveModal::TableName => self.table_name_input.as_ref()?,
            ActiveModal::Search => &self.search_input.as_ref()?.input,
            ActiveModal::SplitSelection => &self.split_selection_input.as_ref()?.input,
            ActiveModal::FilterSelections => &self.filter_selections_input.as_ref()?.input,
            ActiveModal::ShellInput => &self.shell_input.as_ref()?.input,
            ActiveModal::Location => &self.location_picker.as_ref()?.input,
            ActiveModal::Diagnostics => &self.diagnostics_picker.as_ref()?.picker.input,
            ActiveModal::Jumplist => &self.jumplist_picker.as_ref()?.picker.input,
            ActiveModal::WalkthroughPicker => &self.walkthrough_picker.as_ref()?.picker.input,
            ActiveModal::QueryFinder => &self.query_finder.as_ref()?.picker.input,
            ActiveModal::PaneFinder => &self.pane_finder.as_ref()?.picker.input,
            ActiveModal::QuitConfirm
            | ActiveModal::CheckoutConfirm
            | ActiveModal::TableDrop
            | ActiveModal::CommitPreview
            | ActiveModal::GitStatus
            | ActiveModal::JobGlance => return None,
        };

        Some((input.editor_id, input.buffer_id))
    }

    pub fn focused_editor_ids(&self) -> Option<(EditorId, BufferId)> {
        let ws = self.active_workspace();

        if let Some(ids) = self.active_modal_input() {
            return Some(ids);
        }

        if let Some((editor_id, buffer_id)) = ws
            .rebase_active
            .as_ref()
            .and_then(|a| a.pause.as_ref())
            .and_then(|p| match p {
                RebasePause::Reword { input, .. } => Some((input.editor_id, input.buffer_id)),
                _ => None,
            })
        {
            return Some((editor_id, buffer_id));
        }

        ws.focused_editor()
    }

    /// Absolute terminal cell `(col, row)` of the primary cursor when the
    /// focused pane is a document editor, a changes view, or a table view or a
    /// Structured Text whose query holds the focus, else `None`.
    ///
    /// Returns the position render's `render_editor_with_overlay`
    /// recorded while painting the current frame, so it is exactly where the
    /// cursor cell would otherwise be drawn. `None` for finder/palette/dock/run
    /// focus and a table's cell editor, where the editor paints its own cursor
    /// cell and the terminal cursor stays hidden. A grid paints its cursor cell
    /// too, also one that shows in place of a Structured Text. `None` too while
    /// the Commit Preview is open, since its box covers the pane and has no
    /// input of its own. Must be called after a render.
    ///
    /// For a changes view, returns the cursor cell of the focused excerpt. While
    /// that excerpt is outside the window, returns `None`.
    ///
    /// It answers `None` while the seated window does not hold the focus,
    /// because the terminal cursor stands in the focused window alone.
    pub fn primary_cursor_screen_pos(&self) -> Option<(u16, u16)> {
        if !self.seat_has_focus() {
            return None;
        }
        if self.commit_preview.is_some() {
            return None;
        }
        let (focused_id, _) = self.focused_editor_ids()?;
        let ws = self.active_workspace();
        let FocusTarget::SplitPane = ws.focus else {
            return None;
        };
        let focused_pane = ws.panes.pane(ws.panes.focus());
        let pane_editor = match focused_pane.view {
            View::Editor(id) => ws.pane_editor(id)?,
            View::DiffChanges(id) => ws.diff_changes_views.get(id)?.focused_excerpt()?.editor_id,
            View::Table(id) => ws.tables.get(id)?.focused_editor()?,
            _ => return None,
        };
        if focused_id != pane_editor {
            return None;
        }
        ws.editors.get(pane_editor)?.cursor_screen_cell
    }

    /// True when every cursor in `editor_id` has nothing but whitespace behind
    /// it on its line.
    ///
    /// Every cursor, because one cursor mid-word is enough to make the Tab key
    /// mean something other than indentation. A reader with cursors in two
    /// places wants one answer for the keystroke, not two.
    pub fn cursors_after_only_whitespace(
        &mut self,
        editor_id: EditorId,
        buffer_id: BufferId,
    ) -> bool {
        let ws = self.active_workspace_mut();
        let Some(editor) = ws.editors.get_mut(editor_id) else {
            return false;
        };
        if ws.buffers.get(buffer_id).is_none() {
            return false;
        }
        let display_snapshot = editor.display_map.snapshot();
        let buf_snapshot = display_snapshot.buffer_snapshot();
        let rope = buf_snapshot.rope();

        let ends = {
            let anchors: Vec<Anchor> = editor
                .selections
                .all_anchors()
                .iter()
                .flat_map(|sel| [sel.tail(), sel.head()])
                .collect();
            buf_snapshot.resolve_anchors_batch(&anchors)
        };

        ends.as_chunks::<2>().0.iter().all(|ends| {
            let offset = stoat_text::cursor_offset(rope, ends[0], ends[1]);
            rope.reversed_chars_at(offset)
                .take_while(|&ch| ch != '\n')
                .all(char::is_whitespace)
        })
    }

    /// The mode of the focused input target.
    ///
    /// The target is resolved the way [`Self::focused_editor_ids`] resolves it.
    /// A topmost open input modal, or else a focused editor, run pane, or
    /// changes view, supplies its editor's [`EditorState::mode`]. A changes
    /// view's editor is its focused excerpt's. A focused commits pane supplies
    /// its list's mode, a focused data diff or the table of
    /// [`Workspace::focused_grid`] its own, and a focused terminal or agent
    /// pane its [`TermSession::mode`]. With no such target the mode falls back
    /// to [`Self::fallback_mode`].
    pub fn focused_mode(&self) -> &str {
        #[cfg(any(test, feature = "test-support"))]
        self.focused_mode_reads
            .set(self.focused_mode_reads.get() + 1);

        let ws = self.active_workspace();
        if let Some((editor_id, _)) = self.focused_editor_ids()
            && let Some(editor) = ws.editors.get(editor_id)
        {
            return &editor.mode;
        }
        if let Some(list) = ws.focused_commits() {
            return &list.mode;
        }
        if let Some(diff) = ws.focused_data_diff() {
            return &diff.mode;
        }
        if let Some(table) = ws.focused_grid() {
            return &table.mode;
        }
        if let Some(term_id) = self.focused_term_id()
            && let Some(term) = ws.terms.get(term_id)
        {
            return &term.mode;
        }
        &self.fallback_mode
    }

    /// The data format of the focused pane's file and how it shows, or `None`
    /// when the pane shows no data file.
    ///
    /// The file is the one [`Workspace::focused_buffer`] resolves, so a table
    /// view answers for the file it reads whichever of its parts holds the
    /// focus, a data diff answers for the file it diffs, and a modal over the
    /// pane leaves the answer as it was.
    pub fn focused_presentation(&self) -> Option<(DataFormat, Presentation)> {
        let ws = self.active_workspace();
        data_view::presented(
            &ws.buffers,
            &self.settings.data_view_open,
            ws.focused_buffer()?,
        )
    }

    /// The buffer of the file the focused pane or dock shows, which the commands
    /// that save, reload and close the focused file act on.
    ///
    /// The keys of a pane do not always go to its file. A grid and a data diff
    /// have no editor to take them, and a query or a cell editor holds a text of
    /// its own with no path. Such a command means the file behind them, where a
    /// cell edit or an applied query leaves its unsaved text. A close of a
    /// query's own text would leave its table with no query to read.
    ///
    /// The text that a query shows in place of the file's, its result or what its
    /// `into` would write, has no path too. The query means the file behind it, and
    /// that text answers its own buffer while it has the keys itself.
    ///
    /// A table over a database and a Run pane answer `None`, since neither
    /// shows a file's text. So does a paused reword, which takes the keys ahead
    /// of the pane. A close of its message would leave the confirm with an empty
    /// one, which ends the rebase.
    ///
    /// See also:
    /// - [`focused_editor_mut`] for the editor that takes the keys.
    pub fn focused_file_buffer(&self) -> Option<BufferId> {
        let ws = self.active_workspace();
        let rewording = ws
            .rebase_active
            .as_ref()
            .is_some_and(|active| matches!(active.pause, Some(RebasePause::Reword { .. })));
        if rewording {
            return None;
        }

        match keymap_state::focused_view(ws)? {
            View::Editor(shown) => {
                let text = match ws.pane_editor(*shown) == Some(*shown) {
                    true => *shown,
                    false => derived::file_editor(ws, *shown),
                };
                ws.editors.get(text).map(|editor| editor.buffer_id)
            },
            View::Run(_) => None,
            _ => ws.focused_buffer(),
        }
    }

    /// Whether the focused pane builds a selection, which a motion reads to
    /// decide between growing one and replacing it.
    ///
    /// True for `select` and for the submodes a key reaches from it. Those are
    /// named `select_*` by convention, so a chord like `]f` still answers yes
    /// while it sits in `select_bracket_next` waiting for its second key. A
    /// bare comparison against `select` says no there, which turns a motion the
    /// user asked to extend into one that replaces.
    pub fn in_select_mode(&self) -> bool {
        let mode = self.focused_mode();
        mode == "select" || mode.starts_with("select_")
    }

    /// Whether the focused editor sits in a chord menu that select mode opened.
    ///
    /// The one space menu serves every primary mode under one mode name, so
    /// [`Self::in_select_mode`] answers no inside it even when select mode
    /// opened it. Only a chord counts, so a stale record under a primary mode
    /// answers no.
    pub fn in_chord_from_select(&self) -> bool {
        let ws = self.active_workspace();
        self.focused_editor_ids()
            .and_then(|(editor_id, _)| ws.editors.get(editor_id))
            .is_some_and(|editor| {
                !PRIMARY_MODES.contains(&editor.mode.as_str())
                    && editor.chord_origin == Some("select")
            })
    }

    /// Settle [`Self::frame_mode`] onto what [`Self::focused_mode`] answers now.
    ///
    /// Separate from reading it, the way
    /// render's `refresh_chrome` is, so a caller that goes on to
    /// borrow the workspace mutably can settle the copy first and then read it as an ordinary
    /// field.
    pub fn refresh_frame_mode(&mut self) {
        let mode = self.focused_mode();
        if self.frame_mode != mode {
            let mode = mode.to_string();
            self.frame_mode = mode;
        }
    }

    /// Set the mode of the focused input target.
    ///
    /// Writes to the same target [`Self::focused_mode`] reads, so a value
    /// written is read back while focus and open modals are unchanged. This is
    /// the raw setter, without the insert-run bookkeeping
    /// [`Self::transition_mode`] layers on top.
    pub fn set_focused_mode(&mut self, mode: String) {
        if let Some((editor_id, _)) = self.focused_editor_ids()
            && let Some(editor) = self.active_workspace_mut().editors.get_mut(editor_id)
        {
            editor.chord_origin = chord_origin_after(&editor.mode, &mode, editor.chord_origin);
            editor.mode = mode;
            return;
        }
        if let Some(list) = self.active_workspace_mut().focused_commits_mut() {
            list.mode = mode;
            return;
        }
        if let Some(diff) = self.active_workspace_mut().focused_data_diff_mut() {
            diff.mode = mode;
            return;
        }
        if let Some(table) = self.active_workspace_mut().focused_grid_mut() {
            table.mode = mode;
            return;
        }
        if let Some(term_id) = self.focused_term_id()
            && let Some(term) = self.active_workspace_mut().terms.get_mut(term_id)
        {
            term.mode = mode;
            return;
        }
        self.fallback_mode = mode;
    }

    /// Whether the focused editor holds its mode against a chained switch.
    ///
    /// A focused terminal, or nothing focused at all, reports `false`. Only an
    /// editor's bindings chain a mode switch onto real work, so only an editor
    /// carries a pin.
    pub fn focused_editor_pinned(&self) -> bool {
        self.focused_editor_ids()
            .and_then(|(editor_id, _)| self.active_workspace().editors.get(editor_id))
            .is_some_and(|editor| editor.pinned)
    }

    /// Pin or release the focused editor's mode, reporting whether an editor
    /// took the value.
    ///
    /// Reads the same target [`Self::set_focused_mode`] writes, so a pin and
    /// the mode it holds always belong to one editor.
    pub fn set_focused_pinned(&mut self, pinned: bool) -> bool {
        let Some((editor_id, _)) = self.focused_editor_ids() else {
            return false;
        };
        let Some(editor) = self.active_workspace_mut().editors.get_mut(editor_id) else {
            return false;
        };
        editor.pinned = pinned;
        true
    }

    /// The foreground app screen as the `view` predicate reports it, or `None`
    /// for a plain editor with nothing focused. Screens (review/commits/rebase/
    /// reword/conflict) are derived from session state rather than the mode.
    #[cfg(any(test, feature = "test-support"))]
    pub fn current_view(&self) -> Option<&'static str> {
        keymap_state::view_predicate(self.active_workspace())
    }

    /// The focused terminal or agent pane's [`TermId`], if the focused pane is
    /// one. Unlike [`Self::term_input_target`] this does not gate on the mode,
    /// so [`Self::focused_mode`] can consult it without recursing.
    pub fn focused_term_id(&self) -> Option<TermId> {
        let ws = self.active_workspace();
        let FocusTarget::SplitPane = ws.focus else {
            return None;
        };
        match &ws.panes.pane(ws.panes.focus()).view {
            View::Agent(id) | View::Terminal(id) => Some(*id),
            _ => None,
        }
    }

    /// Move focus to `at` in the window that shows it.
    ///
    /// A place in a parked tab switches to that tab first. A move that
    /// changes window raises the window that takes the focus.
    ///
    /// Returns whether focus moved. The answer is `false` for the place focus
    /// already sits, a closed pane, a dropped dock, a tab that is gone, or a
    /// window that is gone.
    pub(crate) fn focus_location(&mut self, at: ViewLocation) -> bool {
        match at {
            ViewLocation::Dock(id) => {
                let ws = self.active_workspace_mut();
                if ws.focus == FocusTarget::Dock(id) || !ws.docks.contains_key(id) {
                    return false;
                }
                ws.focus = FocusTarget::Dock(id);
                true
            },
            ViewLocation::Pane { tab, pane } => {
                let ws = self.active_workspace();
                let holds = ws
                    .tab_tree(tab)
                    .is_some_and(|tree| tree.selectable_pane_ids().contains(&pane));
                if !holds {
                    return false;
                }
                if tab == ws.active_tab {
                    return self.focus_pane(PaneRef {
                        window: MAIN_WINDOW,
                        pane,
                    });
                }

                // The main layout is seated first, so the tab switch and the
                // layout pass act on main's trees.
                let crossed = self.windows.focused != MAIN_WINDOW;
                self.focus_window(MAIN_WINDOW);
                self.active_workspace_mut().switch_tab(tab);

                // A parked tree keeps zero-sized rects, so a layout pass fits it
                // to the screen before focus moves into it.
                let size = self.layout_size();
                let ws = self.active_workspace_mut();
                ws.layout(size);
                ws.panes.set_focus(pane);
                ws.focus = FocusTarget::SplitPane;

                if crossed {
                    self.raise_window(MAIN_WINDOW);
                }
                true
            },
            ViewLocation::Window { window, pane } => {
                let Some(id) = self.windows.by_name(&window) else {
                    return false;
                };
                let (held, focused) = self.in_window(id, |stoat| {
                    let panes = &stoat.active_workspace().panes;
                    (
                        panes.selectable_pane_ids().contains(&pane),
                        panes.focus() == pane,
                    )
                });
                if !held || (self.windows.focused == id && focused) {
                    return false;
                }

                self.focus_window(id);
                let ws = self.active_workspace_mut();
                ws.panes.set_focus(pane);
                ws.focus = FocusTarget::SplitPane;
                self.raise_window(id);
                true
            },
        }
    }

    /// Move focus to `at`, and open its dock first when the dock is hidden.
    ///
    /// Returns whether focus moved, as [`Self::focus_location`] does.
    pub fn reveal_location(&mut self, at: ViewLocation) -> bool {
        if let ViewLocation::Dock(id) = at
            && let Some(dock) = self.active_workspace_mut().docks.get_mut(id)
            && dock.visibility == DockVisibility::Hidden
        {
            dock.visibility = DockVisibility::Open {
                width: dock.default_width,
            };
        }
        self.focus_location(at)
    }

    /// Release the holds on every view and changes view stack of the active
    /// workspace, since the reader acted and the view follows them again.
    ///
    /// The reader acts on the text that the last paint showed. So a view that an
    /// edit from elsewhere changed since then puts that text back on its row first.
    pub fn drop_view_holds(&mut self) {
        let scrolloff = self.settings.scrolloff.unwrap_or(3);
        let workspace = self.active_workspace;
        let ws = self.active_workspace_mut();
        ws.each_shown_editor(|editor| editor_view::hold_over_edit(editor, scrolloff));
        let input_view = ws.focused_editor().and_then(|(id, _)| {
            let buffer = ws.editors.get(id)?.display_map.buffer_snapshot();
            Some((workspace, id, buffer.version()))
        });

        for (_, editor) in ws.editors.iter_mut() {
            editor_view::release_holds(editor, scrolloff);
        }
        ws.rewrap_holds = ws
            .diff_changes_views
            .iter_mut()
            .filter_map(|(id, state)| {
                let hold = diff_changes::release_hold(state, &mut ws.editors, scrolloff)?;
                Some((id, hold))
            })
            .collect();
        self.input_view = input_view;
    }

    /// Hold the place that an input gave each view and changes view stack of the
    /// active workspace whose rewrap still runs.
    ///
    /// A view follows its cursor over an edit that the reader makes in it, so the
    /// place that the edit gave it is the one that the next paint keeps.
    ///
    /// Call it after the input that [`Self::drop_view_holds`] came before.
    pub fn settle_fit_holds(&mut self) {
        let scrolloff = self.settings.scrolloff.unwrap_or(3);
        if let Some((workspace, id, version)) = self.input_view.take()
            && let Some(ws) = self.workspaces.get_mut(workspace)
            && let Some(editor) = ws.editors.get_mut(id)
            && editor.display_map.buffer_snapshot().version() != version
        {
            editor.text_seats.clear();
        }

        let ws = self.active_workspace_mut();
        ws.each_shown_editor(|editor| editor_view::hold_over_edit(editor, scrolloff));
        for (_, editor) in ws.editors.iter_mut() {
            editor_view::settle_fit_hold(editor, scrolloff);
        }
        ws.each_shown_editor(|editor| editor_view::note_text(editor, scrolloff));
        for (id, hold) in std::mem::take(&mut ws.rewrap_holds) {
            if let Some(state) = ws.diff_changes_views.get_mut(id) {
                diff_changes::settle_hold(state, &mut ws.editors, hold, scrolloff);
            }
        }
    }

    /// Put the view that held focus before an event back in normal mode when
    /// the event moved focus off it.
    ///
    /// A chord mode on that view ends when focus leaves, because a view without
    /// focus takes no keys. A binding that moves focus before it switches the
    /// mode leaves the switch on the view that took focus, and a click moves
    /// focus with no switch at all. Without this reset, the view it left keeps
    /// the chord mode, and the chord comes back with focus.
    ///
    /// `workspace`, `window`, `focus`, and `pane` are the active workspace, the
    /// window that held the focus, its focus target, and its focused split
    /// pane, all read before the event.
    ///
    /// See also:
    /// - [`Self::rest_pane`] for which modes end.
    pub fn rest_left_pane(
        &mut self,
        workspace: WorkspaceId,
        window: WindowId,
        focus: FocusTarget,
        pane: PaneId,
    ) {
        if self.active_workspace == workspace && self.windows.focused == window {
            let ws = self.active_workspace();
            if ws.focus == focus && (focus != FocusTarget::SplitPane || ws.panes.focus() == pane) {
                return;
            }
        }
        self.rest_pane(workspace, window, focus, pane);
    }

    /// Put the view at `focus` in `window`'s layout of `workspace` back in
    /// normal mode, as a view rests when the focus leaves it.
    ///
    /// An editor, a run pane, a changes view's focused excerpt, or a table's
    /// query or cell editor while it holds the focus keeps a primary mode,
    /// `insert` or `select`, and a pinned chord, which the reader holds on
    /// purpose. A commits, terminal, agent, or data diff view, or a table's
    /// grid, has no primary mode but normal, so any other mode ends. A changes
    /// view with no excerpt holds its chord on the fallback mode, which ends
    /// the same way.
    ///
    /// In an editor pane, a query hosted behind the text and a table that shows
    /// in place of it each hold a chord of their own while they take the keys.
    /// So the one that [`Workspace::pane_editor`] answers rests.
    ///
    /// `pane` is that layout's focused split pane, read only when `focus` is
    /// the split layout.
    pub fn rest_pane(
        &mut self,
        workspace: WorkspaceId,
        window: WindowId,
        focus: FocusTarget,
        pane: PaneId,
    ) {
        let Some(slot) = self.windows.get(window).map(Window::slot) else {
            return;
        };
        let Some(ws) = self.workspaces.get_mut(workspace) else {
            return;
        };

        let left = match focus {
            FocusTarget::SplitPane => ws
                .layout_tree(&slot)
                .filter(|tree| tree.contains(pane))
                .map(|tree| tree.pane(pane).view.clone()),
            FocusTarget::Dock(id) => ws.docks.get(id).map(|dock| dock.view.clone()),
        };
        let grid = match left.as_ref() {
            Some(View::Table(id)) => Some(*id),
            Some(View::Editor(id)) => table::flattened_over(ws, *id),
            _ => None,
        };
        let editor = match left.as_ref() {
            Some(View::Editor(id)) => ws.pane_editor(*id),
            Some(View::Run(id)) => ws.runs.get(*id).map(|run| run.input.editor_id),
            Some(View::Commits(id)) => {
                if let Some(list) = ws.commit_lists.get_mut(*id)
                    && list.mode != "normal"
                {
                    list.mode = "normal".into();
                }
                None
            },
            Some(View::Table(id)) => ws.tables.get(*id).and_then(TableState::focused_editor),
            Some(View::DataDiff(id)) => {
                if let Some(diff) = ws.data_diffs.get_mut(*id)
                    && diff.mode != "normal"
                {
                    diff.mode = "normal".into();
                }
                None
            },
            Some(View::DiffChanges(id)) => {
                let editor = ws
                    .diff_changes_views
                    .get(*id)
                    .and_then(|state| state.focused_excerpt())
                    .map(|excerpt| excerpt.editor_id);
                if editor.is_none() && self.fallback_mode != "normal" {
                    self.fallback_mode = "normal".into();
                }
                editor
            },
            Some(View::Terminal(id) | View::Agent(id)) => {
                if let Some(term) = ws.terms.get_mut(*id)
                    && term.mode != "normal"
                {
                    term.mode = "normal".into();
                }
                None
            },
            Some(View::Label(_) | View::Image { .. } | View::Database { .. }) | None => None,
        };
        if editor.is_none()
            && let Some(table) = grid.and_then(|id| ws.tables.get_mut(id))
            && table.mode != "normal"
        {
            table.mode = "normal".into();
        }
        if let Some(editor) = editor.and_then(|id| ws.editors.get_mut(id))
            && !editor.pinned
            && !PRIMARY_MODES.contains(&editor.mode.as_str())
        {
            editor.mode = "normal".into();
        }
    }

    /// Switch the focused target's mode to `next`, opening or closing the
    /// insert-run buffer. Entering any insert-like mode (`insert`,
    /// `reword_insert`) starts a fresh run, and leaving discards it, having
    /// read whether it holds anything.
    ///
    /// An insert caret may rest at the start of a run of blanks View Format
    /// hides, where a block cursor may not, so leaving insert steps such a
    /// cursor onto the byte after the run.
    pub fn transition_mode(&mut self, next: String) {
        let was_insert = is_insert_run_mode(self.focused_mode());
        let now_insert = is_insert_run_mode(&next);
        let leaving_insert = was_insert && !now_insert;

        let typed_nothing = leaving_insert
            && self
                .current_insert_run
                .take()
                .is_none_or(|run| run.is_empty());

        if leaving_insert {
            let auto_indent_cursors = std::mem::take(&mut self.auto_indent_cursors);
            if typed_nothing && !auto_indent_cursors.is_empty() {
                self.strip_untouched_auto_indent(&auto_indent_cursors);
            }
        }
        if leaving_insert && std::mem::take(&mut self.restore_cursor) {
            self.restore_cursor_after_append();
        }
        if leaving_insert {
            self.seal_focused_undo_group();
        }
        if !was_insert && now_insert {
            self.current_insert_run = Some(String::new());
            self.begin_insert_undo_group();
        }
        // Every switch that reaches here releases the pin. The dispatch loop
        // drops the switches a pinned mode holds, so what arrives is a switch
        // the pin does not survive.
        self.set_focused_pinned(false);
        self.set_focused_mode(next);
        if leaving_insert && let Some(editor) = focused_editor_mut(self) {
            editor.leave_hidden_runs(None, false);
        }
    }

    /// Open an undo group so the whole insert session collapses into one undo
    /// step, capturing the pre-session selections to restore on undo.
    ///
    /// A group left open by the editing half of an insert-entry chord is
    /// adopted rather than sealed, so the change and the typing land in one
    /// revision. Its own pre-action selections are what undo restores, which is
    /// the selection the user had before the change.
    fn begin_insert_undo_group(&mut self) {
        let Some((buffer_id, before)) = self.focused_undo_snapshot() else {
            return;
        };
        if let Some(buffer) = self.active_workspace().buffers.get(buffer_id) {
            buffer.write().expect("poisoned").try_begin_group(|| before);
        }
    }

    /// Open an undo group for a paste unless one is already open, reporting
    /// whether it did so the caller knows to seal it.
    ///
    /// A paste is one thing to undo, and a multi-cursor one lands an edit record
    /// per cursor, so outside an insert session those records would undo one at
    /// a time. Inside one, the session's own group already covers them and
    /// opening another would split the session in two.
    pub fn begin_paste_undo_group(&mut self) -> bool {
        let Some((buffer_id, before)) = self.focused_undo_snapshot() else {
            return false;
        };
        let Some(buffer) = self.active_workspace().buffers.get(buffer_id) else {
            return false;
        };
        buffer.write().expect("poisoned").try_begin_group(|| before)
    }

    /// Seal the focused buffer's open undo group, capturing the selections to
    /// restore on redo. A group that took no edits was never materialized, so
    /// sealing one leaves no step behind.
    pub fn seal_focused_undo_group(&mut self) {
        let Some((buffer_id, after)) = self.focused_undo_snapshot() else {
            return;
        };
        if let Some(buffer) = self.active_workspace().buffers.get(buffer_id) {
            buffer.write().expect("poisoned").seal_group(after);
        }
    }

    /// The focused editor's buffer id paired with its current selections, for
    /// opening or sealing an undo group around an insert session.
    fn focused_undo_snapshot(&self) -> Option<(BufferId, Arc<[Selection<Anchor>]>)> {
        let (editor_id, buffer_id) = self.focused_editor_ids()?;
        let editor = self.active_workspace().editors.get(editor_id)?;
        Some((buffer_id, editor.selections.shared_anchors()))
    }

    /// Step each selection's head back one grapheme, undoing the reach
    /// `append_mode` added so leaving the insert
    /// lands on the last typed character rather than one cell past it.
    ///
    /// The anchor stays put, so what was selected before `a` comes back rather
    /// than collapsing to a cursor. Only a forward range steps back, which
    /// leaves the empty range at the buffer's end alone. Nothing was added to
    /// that one, so it has nothing to give back.
    ///
    /// A head at a line start stays put, since retreating across the newline
    /// would land it on the previous line. This covers the buffer start and an
    /// empty line whose auto-indent was stripped on the same transition.
    fn restore_cursor_after_append(&mut self) {
        let Some(editor) = focused_editor_mut(self) else {
            return;
        };
        let snapshot = editor.display_map.snapshot();
        let buf_snap = snapshot.buffer_snapshot();
        let rope = buf_snap.rope();
        editor
            .selections
            .transform_resolved(buf_snap, |sel, head_offset, tail_offset| {
                let (from, to) = (head_offset.min(tail_offset), head_offset.max(tail_offset));
                let back = rope.prev_grapheme_boundary(to);
                if from < back {
                    return Selection {
                        id: sel.id,
                        start: buf_snap.anchor_at(from, Bias::Right),
                        end: buf_snap.anchor_at(back, Bias::Right),
                        reversed: false,
                        goal: SelectionGoal::None,
                    };
                }

                // Stepping the head back empties this one, so it is a bare
                // cursor rather than a selection `a` reached out of. A cursor
                // covers a cell in this model, so the whole cell moves back.
                //
                // The guard peeks at the preceding scalar rather than the
                // cluster, since only a literal newline pins the cursor in
                // place. Any other cluster is stepped over whole.
                let cursor = stoat_text::cursor_offset(rope, tail_offset, head_offset);
                let landed = match rope.reversed_chars_at(cursor).next() {
                    Some(ch) if ch != '\n' => rope.prev_grapheme_boundary(cursor),
                    _ => cursor,
                };
                crate::selection::land_block_cursor(
                    sel.id,
                    landed,
                    SelectionGoal::None,
                    rope,
                    buf_snap,
                )
            });
    }

    /// Strip the untouched auto-indent from each recorded cursor's line, leaving
    /// a clean empty line.
    ///
    /// Called on the insert-to-normal transition when `o`/`O`/`I`/`A` entered
    /// insert on an empty line and nothing was typed. Only a recorded cursor
    /// whose line is entirely whitespace with the cursor at its end is stripped,
    /// so a cursor that moved onto real content, or one that was merely
    /// repositioned on a pre-existing whitespace line, is left alone.
    fn strip_untouched_auto_indent(&mut self, auto_indent_cursors: &[usize]) {
        let Some((editor_id, buffer_id)) = self.focused_editor_ids() else {
            return;
        };
        let ws = self.active_workspace_mut();
        let (Some(editor), Some(buffer)) =
            (ws.editors.get_mut(editor_id), ws.buffers.get(buffer_id))
        else {
            return;
        };
        let display_snapshot = editor.display_map.snapshot();
        let buf_snapshot = display_snapshot.buffer_snapshot();
        let rope = buf_snapshot.rope();

        let recorded = {
            let mut recorded = auto_indent_cursors.to_vec();
            recorded.sort_unstable();
            recorded
        };

        let mut ranges: Vec<(usize, usize)> = editor
            .selections
            .resolved_reads(buf_snapshot)
            .iter()
            .filter(|read| recorded.binary_search(&read.id).is_ok())
            .filter_map(|read| {
                let cursor = stoat_text::cursor_offset(rope, read.tail, read.head);
                let row = rope.offset_to_point(cursor).row;
                let line_start = rope.point_to_offset(stoat_text::Point::new(row, 0));
                let line_end =
                    rope.point_to_offset(stoat_text::Point::new(row, rope.line_len(row)));
                // Spaces and tabs are one byte each, so an all-whitespace line's
                // leading run spans its whole byte length.
                let all_whitespace =
                    language::line_leading_whitespace(rope, row).len() == line_end - line_start;
                (cursor == line_end && line_end > line_start && all_whitespace)
                    .then_some((line_start, line_end))
            })
            .collect();
        if ranges.is_empty() {
            return;
        }
        ranges.sort_unstable();
        ranges.dedup();

        {
            // Descending and disjoint, which is what the batch takes: the
            // ranges are whole lines, sorted ascending and deduped, so no two
            // that survive share a row.
            let edits: Vec<(Range<usize>, &str)> = ranges
                .iter()
                .rev()
                .map(|&(start, end)| (start..end, ""))
                .collect();
            buffer.write().expect("poisoned").edit_batch(&edits);
        }

        let new_display = editor.display_map.snapshot();
        let new_buf = new_display.buffer_snapshot();
        cursor_motion::move_cursors(&mut editor.selections, new_buf, false, |read| {
            let cursor = stoat_text::cursor_offset(new_buf.rope(), read.tail, read.head);
            Some((cursor, SelectionGoal::None))
        });
    }

    /// Apply a `SetVar(name, value)` action to [`Self::user_vars`].
    ///
    /// An action that [`keymap_state::user_var`] refuses warns and is dropped.
    pub fn set_user_var(&mut self, action: &ResolvedAction) {
        match keymap_state::user_var(action) {
            Ok((name, value)) => {
                self.user_vars.insert(name, value);
            },
            Err(reason) => {
                tracing::warn!(target: "stoat::keymap", "{reason} and was ignored");
            },
        }
    }

    pub fn editor_insert(&mut self, editor_id: EditorId, buffer_id: BufferId, text: &str) {
        let inserts = self.editor_cursor_offsets(editor_id);
        self.editor_insert_at(editor_id, buffer_id, text, inserts);
    }

    /// Insert `text` at each cursor in `inserts`, which the caller resolved.
    ///
    /// Split out for [`Self::editor_insert_char`], which resolves the cursors to
    /// ask the pair hook about them. Without the split it resolves them twice on
    /// every typed bracket.
    fn editor_insert_at(
        &mut self,
        editor_id: EditorId,
        buffer_id: BufferId,
        text: &str,
        mut inserts: Vec<(usize, usize)>,
    ) {
        if !text.is_empty()
            && let Some(run) = self.current_insert_run.as_mut()
        {
            run.push_str(text);
        }
        if inserts.is_empty() {
            return;
        }

        let tails = self.editor_selection_tails(editor_id);
        let ws = self.active_workspace_mut();
        let Some(buffer) = ws.buffers.get(buffer_id) else {
            return;
        };
        {
            let edits: Vec<(Range<usize>, &str)> = inserts
                .iter()
                .rev()
                .map(|(_, offset)| (*offset..*offset, text))
                .collect();
            buffer.write().expect("poisoned").edit_batch(&edits);
        }

        // Each cursor lands after its own inserted text. The k-th insertion in
        // offset order is shifted by the k insertions before it plus its own,
        // so its text ends at offset + (k + 1) * text.len(). Shifting in place
        // keeps that arithmetic on the offset ordering it depends on.
        let text_len = text.len();
        let written: Vec<(Range<usize>, usize)> = inserts
            .iter()
            .map(|&(_, offset)| (offset..offset, text_len))
            .collect();
        for (k, (_, offset)) in inserts.iter_mut().enumerate() {
            *offset += (k + 1) * text_len;
        }

        self.land_cursors_after_insert(editor_id, inserts, &tails, &written);
    }

    /// Insert one typed character at every cursor, completing or stepping over
    /// an auto-pair wherever the buffer's pair table calls for it.
    ///
    /// Typing is the only thing that pairs. A paste and an accepted completion
    /// both reach [`Self::editor_insert`] directly, and neither is a reader
    /// reaching for a bracket.
    pub fn editor_insert_char(&mut self, editor_id: EditorId, buffer_id: BufferId, ch: char) {
        let mut encoded = [0u8; 4];
        let text = ch.encode_utf8(&mut encoded);

        // A colon pairs with nothing, so this path owns it outright. Handing
        // back a cursor list leaves the bracket path resolving them a second
        // time on every typed colon.
        if ch == ':' && self.emoji_expansion_enabled() {
            self.editor_insert_colon(editor_id, buffer_id);
            return;
        }

        // Most typed characters open nothing, and the table answers that from a
        // six-entry scan before a single cursor is resolved.
        let Some(pairs) = self.auto_pairs_for(buffer_id) else {
            self.editor_insert(editor_id, buffer_id, text);
            return;
        };
        if pairs.get(ch).is_none() && !ch.is_whitespace() {
            self.editor_insert(editor_id, buffer_id, text);
            return;
        }

        let cursors = self.editor_cursor_offsets(editor_id);
        let actions = {
            let Some(editor) = self.active_workspace_mut().editors.get_mut(editor_id) else {
                return;
            };
            let display = editor.display_map.snapshot();
            cursors
                .iter()
                .map(|&(_, offset)| {
                    auto_pairs::hook_insert(&pairing_text(&display, offset), offset, ch, pairs)
                })
                .collect::<Vec<_>>()
        };

        if actions.iter().all(Option::is_none) {
            self.editor_insert_at(editor_id, buffer_id, text, cursors);
            return;
        }

        let insertions = cursors
            .iter()
            .zip(&actions)
            .map(|(&(id, offset), action)| match action {
                Some(PairAction::Close(pair)) => CursorEdit {
                    id,
                    range: offset..offset,
                    text: String::from_iter([pair.open, pair.close]),
                    caret: pair.open.len_utf8(),
                },
                Some(PairAction::Skip { width }) => CursorEdit {
                    id,
                    range: offset..offset,
                    text: String::new(),
                    caret: *width,
                },
                None => CursorEdit {
                    id,
                    range: offset..offset,
                    text: text.to_owned(),
                    caret: text.len(),
                },
            })
            .collect();

        // A bracket counts as typing even where it wrote nothing, since the run
        // is what decides whether an untouched auto-indent is stripped on the
        // way out of insert mode.
        if let Some(run) = self.current_insert_run.as_mut() {
            run.push(ch);
        }

        self.editor_edit_each(editor_id, buffer_id, insertions);
    }

    /// Type a colon at every cursor, swapping each `:name:` it closes for the
    /// emoji that name belongs to.
    ///
    /// A cursor with nothing to swap types the colon as written, so a
    /// multi-cursor session where only some cursors sit on a shortcode lands
    /// each of them correctly.
    ///
    /// The typed colon never reaches the buffer on a swap. One edit replaces
    /// the whole span, which is what makes a single undo take the glyph back
    /// rather than leaving the name behind.
    fn editor_insert_colon(&mut self, editor_id: EditorId, buffer_id: BufferId) {
        let cursors = self.editor_cursor_offsets(editor_id);
        let expansions = {
            let ws = self.active_workspace();
            let Some(buffer) = ws.buffers.get(buffer_id) else {
                return;
            };
            let guard = buffer.read().expect("buffer poisoned");
            let rope = guard.rope();
            cursors
                .iter()
                .map(|&(_, offset)| emoji_expand::hook_insert(rope, offset))
                .collect::<Vec<_>>()
        };

        if expansions.iter().all(Option::is_none) {
            self.editor_insert_at(editor_id, buffer_id, ":", cursors);
            return;
        }

        let insertions = cursors
            .iter()
            .zip(&expansions)
            .map(|(&(id, offset), expansion)| match expansion {
                Some(swap) => CursorEdit {
                    id,
                    range: swap.open..offset,
                    text: swap.emoji.to_owned(),
                    caret: swap.emoji.len(),
                },
                None => CursorEdit {
                    id,
                    range: offset..offset,
                    text: ":".to_owned(),
                    caret: 1,
                },
            })
            .collect();

        // The colon counts as typing even where it wrote something else, since
        // the run is what decides whether an untouched auto-indent is stripped
        // on the way out of insert mode.
        if let Some(run) = self.current_insert_run.as_mut() {
            run.push(':');
        }

        self.editor_edit_each(editor_id, buffer_id, insertions);
    }

    /// Whether a typed closing colon swaps its shortcode for an emoji.
    ///
    /// A modal input answers `false` for the same reason it declines pairing.
    /// The command prompt is spelled with colons, and swapping one out from
    /// under a command is a nuisance rather than a convenience.
    fn emoji_expansion_enabled(&self) -> bool {
        self.settings.editor_emoji_expansion.unwrap_or(true) && self.active_modal_input().is_none()
    }

    /// The pair table for `buffer_id`, or `None` where nothing pairs.
    ///
    /// A modal input answers `None`. The search bar and the shell prompt both
    /// resolve as editors, and a prompt completing brackets is a nuisance rather
    /// than a convenience.
    ///
    /// A `.kit` file and a table's Query Editor hold Kit, so their table is told
    /// of its strings.
    fn auto_pairs_for(&self, buffer_id: BufferId) -> Option<AutoPairs> {
        if !self.settings.editor_auto_pairs.unwrap_or(true) {
            return None;
        }
        if self.active_modal_input().is_some() {
            return None;
        }

        let ws = self.active_workspace();
        let table = ws
            .buffers
            .language_for(buffer_id)
            .map(|lang| lang.pairs)
            .unwrap_or(auto_pairs::DEFAULT_PAIRS);
        let pairs = AutoPairs::new(table);

        let mut queries = ws.tables.values().map(|table| table.query_buffer);
        let kit_file = ws
            .buffers
            .path_for(buffer_id)
            .is_some_and(kit_syntax::is_kit_path);
        Some(match kit_file || queries.any(|query| query == buffer_id) {
            true => pairs.with_f_strings(kit_syntax::string_syntax),
            false => pairs,
        })
    }

    /// Every cursor in `editor_id` as `(selection id, byte offset)`, sorted by
    /// offset then id. Empty when the editor is gone.
    ///
    /// One walk for every cursor's endpoints rather than a root descent per
    /// anchor, which a multi-cursor session pays on every typed character.
    pub fn editor_cursor_offsets(&mut self, editor_id: EditorId) -> Vec<(usize, usize)> {
        let ws = self.active_workspace_mut();
        let Some(editor) = ws.editors.get_mut(editor_id) else {
            return Vec::new();
        };
        let display_snapshot = editor.display_map.snapshot();
        let buf_snapshot = display_snapshot.buffer_snapshot();
        let rope = buf_snapshot.rope();

        let ends = {
            let anchors: Vec<Anchor> = editor
                .selections
                .all_anchors()
                .iter()
                .flat_map(|sel| [sel.tail(), sel.head()])
                .collect();
            buf_snapshot.resolve_anchors_batch(&anchors)
        };

        let mut cursors: Vec<(usize, usize)> = editor
            .selections
            .all_anchors()
            .iter()
            .zip(ends.as_chunks::<2>().0.iter())
            .map(|(sel, ends)| (sel.id, stoat_text::cursor_offset(rope, ends[0], ends[1])))
            .collect();
        cursors.sort_by_key(|(id, offset)| (*offset, *id));
        cursors
    }

    /// Every selection in `editor_id` as `(selection id, tail offset, reversed,
    /// empty)`, sorted by id. Empty when the editor is gone.
    ///
    /// An insert-mode edit reads these before it writes, and
    /// [`Self::land_cursors_after_insert`] maps each tail through the edit. One
    /// walk for every endpoint, as in [`Self::editor_cursor_offsets`].
    pub(crate) fn editor_selection_tails(
        &mut self,
        editor_id: EditorId,
    ) -> Vec<(usize, usize, bool, bool)> {
        let ws = self.active_workspace_mut();
        let Some(editor) = ws.editors.get_mut(editor_id) else {
            return Vec::new();
        };
        let display_snapshot = editor.display_map.snapshot();
        let buf_snapshot = display_snapshot.buffer_snapshot();

        let ends = {
            let anchors: Vec<Anchor> = editor
                .selections
                .all_anchors()
                .iter()
                .flat_map(|sel| [sel.tail(), sel.head()])
                .collect();
            buf_snapshot.resolve_anchors_batch(&anchors)
        };

        let mut tails: Vec<(usize, usize, bool, bool)> = editor
            .selections
            .all_anchors()
            .iter()
            .zip(ends.as_chunks::<2>().0.iter())
            .map(|(sel, ends)| (sel.id, ends[0], sel.reversed, ends[0] == ends[1]))
            .collect();
        tails.sort_unstable_by_key(|&(id, ..)| id);
        tails
    }

    /// Land each selection that `landings` names with its head on the caret the
    /// list gives for its id, leaving any selection the list does not name
    /// alone.
    ///
    /// The tail maps through `edits`, the batch's ascending `(replaced range,
    /// text length)` pairs in offsets from before the edit, starting from
    /// `tails` as [`Self::editor_selection_tails`] read them before the write.
    /// A forward or empty selection's tail moves past text written at it, and a
    /// reversed one's stays before it, as Helix maps a range through a change.
    /// So a selection survives typing, and a one-cell block cursor lands as a
    /// one-cell block on the caret.
    ///
    /// `landings` is re-keyed by id here rather than by the caller, which holds
    /// it in offset order to compute the shifts. A binary search over a list
    /// already in hand beats hashing a fresh map into existence for every typed
    /// character.
    pub(crate) fn land_cursors_after_insert(
        &mut self,
        editor_id: EditorId,
        mut landings: Vec<(usize, usize)>,
        tails: &[(usize, usize, bool, bool)],
        edits: &[(Range<usize>, usize)],
    ) {
        landings.sort_unstable_by_key(|(id, _)| *id);

        // A tail maps through what the batch took out, then through what it
        // wrote. Each text lands at its range's start once the deletions before
        // that range are gone.
        let deletions: Vec<(usize, usize)> = edits
            .iter()
            .filter(|(range, _)| !range.is_empty())
            .map(|(range, _)| (range.start, range.end))
            .collect();
        let mut deleted_before = Vec::with_capacity(deletions.len() + 1);
        let mut running = 0;
        for (start, end) in &deletions {
            deleted_before.push(running);
            running += end - start;
        }
        deleted_before.push(running);
        let mut taken = 0;
        let inserts: Vec<(usize, usize)> = edits
            .iter()
            .map(|(range, len)| {
                let at = range.start - taken;
                taken += range.len();
                (at, *len)
            })
            .collect();

        let ws = self.active_workspace_mut();
        let Some(editor) = ws.editors.get_mut(editor_id) else {
            return;
        };
        let new_display = editor.display_map.snapshot();
        let new_buf = new_display.buffer_snapshot();
        let forwards = {
            let carets: Vec<usize> = landings.iter().map(|&(_, caret)| caret).collect();
            stoat_text::next_char_boundaries_batch(new_buf.rope(), &carets)
        };

        let spans: Vec<SpanLanding> = landings
            .iter()
            .zip(forwards)
            .map(|(&(id, caret), forward)| {
                let tail = tails
                    .binary_search_by_key(&id, |&(id, ..)| id)
                    .ok()
                    .map(|found| {
                        let (_, tail, reversed, empty) = tails[found];
                        let tail = Self::offset_after_deletions(tail, &deletions, &deleted_before);
                        let after = !reversed || empty;
                        let tail = stoat_text::map_offset_through_inserts(tail, &inserts, after);
                        (tail, reversed)
                    });
                // The forward span ends one cell past the caret, which is where
                // the block cursor sits. At the rope end there is no next cell,
                // so `forward` is the caret itself and the span stays empty.
                let (start, end, reversed) = match tail {
                    Some((tail, true)) if tail > caret => (caret, tail, true),
                    Some((tail, _)) => (tail.min(caret), forward, false),
                    None => (caret, forward, false),
                };
                SpanLanding {
                    id,
                    start,
                    end,
                    reversed,
                    goal: SelectionGoal::None,
                }
            })
            .collect();
        editor.selections.replace_from_offsets(&spans, new_buf);
    }

    /// Insert one indent step at every cursor.
    ///
    /// A tab style writes a tab, which is a tab stop wherever it lands. A space
    /// style writes only the spaces that reach the next stop, so a cursor at
    /// column 6 under a width of 4 gets two spaces and lands on 8. Writing a
    /// whole unit from an off-grid column keeps the indentation off the grid
    /// for good.
    pub fn editor_insert_indent(&mut self, editor_id: EditorId, buffer_id: BufferId) {
        let style = self.buffer_indent_style(buffer_id);
        let IndentStyle::Spaces(width) = style else {
            self.editor_insert(editor_id, buffer_id, style.as_str());
            return;
        };
        let width = (width as usize).max(1);

        let cursors = self.editor_cursor_offsets(editor_id);
        let insertions = {
            let ws = self.active_workspace();
            let Some(buffer) = ws.buffers.get(buffer_id) else {
                return;
            };
            let guard = buffer.read().expect("buffer poisoned");
            let rope = guard.rope();

            cursors
                .into_iter()
                .map(|(id, offset)| {
                    // Characters rather than bytes, since the grid a tab stop
                    // sits on counts cells and not the storage behind them.
                    let column = rope
                        .reversed_chars_at(offset)
                        .take_while(|&ch| ch != '\n')
                        .count();
                    let text = " ".repeat(width - column % width);
                    (id, offset, text)
                })
                .collect()
        };

        self.editor_insert_each(editor_id, buffer_id, insertions);
    }

    /// Insert a string per cursor in one multi-edit, mirroring
    /// [`Self::editor_insert`]. `insertions` pairs each selection id with its
    /// cursor offset and the text that cursor inserts, in offset order.
    ///
    /// The uniform [`Self::editor_insert`] stays separate rather than
    /// delegating here. It runs on every typed character, where a string per
    /// cursor would be an allocation per cursor per keystroke that a uniform
    /// insertion has no use for.
    fn editor_insert_each(
        &mut self,
        editor_id: EditorId,
        buffer_id: BufferId,
        insertions: Vec<(usize, usize, String)>,
    ) {
        let insertions = insertions
            .into_iter()
            .map(|(id, offset, text)| CursorEdit {
                id,
                caret: text.len(),
                range: offset..offset,
                text,
            })
            .collect();
        self.editor_edit_each(editor_id, buffer_id, insertions);
    }

    /// Write one edit per cursor in a single multi-edit, landing each cursor
    /// where its own [`CursorEdit::caret`] names rather than after its text.
    ///
    /// Both departures from a plain insertion have callers. Auto-pairing lands
    /// the cursor between the halves it wrote, and steps a cursor over a closer
    /// it left alone. Enter takes out the whitespace it breaks after.
    ///
    /// The ranges must be sorted and must not overlap, which is what lets one
    /// running total carry every cursor's landing.
    fn editor_edit_each(
        &mut self,
        editor_id: EditorId,
        buffer_id: BufferId,
        insertions: Vec<CursorEdit>,
    ) {
        if insertions.is_empty() {
            return;
        }

        let tails = {
            let mut tails = self.editor_selection_tails(editor_id);
            Self::carry_stepped_cells(&mut tails, &insertions);
            tails
        };
        let ws = self.active_workspace_mut();
        let Some(buffer) = ws.buffers.get(buffer_id) else {
            return;
        };
        {
            let edits: Vec<(Range<usize>, &str)> = insertions
                .iter()
                .rev()
                .map(|edit| (edit.range.clone(), edit.text.as_str()))
                .collect();
            buffer.write().expect("poisoned").edit_batch(&edits);
        }

        // Each cursor is shifted by the net of everything written before it,
        // then by its own caret. The net differs per cursor, so this is a
        // running total where the uniform path multiplies one length by the
        // insertion's index.
        let mut shift = 0isize;
        let landings: Vec<(usize, usize)> = insertions
            .iter()
            .map(|edit| {
                let landing = (edit.range.start as isize + shift) as usize + edit.caret;
                shift += edit.text.len() as isize - edit.range.len() as isize;
                (edit.id, landing)
            })
            .collect();
        let written: Vec<(Range<usize>, usize)> = insertions
            .iter()
            .map(|edit| (edit.range.clone(), edit.text.len()))
            .collect();

        self.land_cursors_after_insert(editor_id, landings, &tails, &written);
    }

    /// Move the tail of each cursor cell whose edit only steps over text, so
    /// the cell travels with its caret as it does past typed text.
    ///
    /// A step writes nothing, so mapping a tail through the batch leaves it on
    /// the text stepped over, and the selection would grow by that text
    /// instead. At the end of the text the grown selection's insertion point
    /// falls back in front of what was stepped over. A tail further back
    /// belongs to a selection the reader extended, which keeps it there, as
    /// typing does. A reversed cursor's tail already lies past the step.
    fn carry_stepped_cells(tails: &mut [(usize, usize, bool, bool)], edits: &[CursorEdit]) {
        let steps = edits
            .iter()
            .filter(|edit| edit.range.is_empty() && edit.text.is_empty());
        for edit in steps {
            let Ok(found) = tails.binary_search_by_key(&edit.id, |&(id, ..)| id) else {
                continue;
            };
            let tail = &mut tails[found].1;
            if *tail == edit.range.start {
                *tail += edit.caret;
            }
        }
    }

    /// Byte offset of the focused editor's newest cursor.
    pub fn newest_cursor_offset(&mut self, editor_id: EditorId) -> Option<usize> {
        let ws = self.active_workspace_mut();
        let editor = ws.editors.get_mut(editor_id)?;
        let snapshot = editor.display_map.snapshot();
        let buf = snapshot.buffer_snapshot();
        let sel = editor.selections.newest_anchor();
        let tail_off = buf.resolve_anchor(&sel.tail());
        let head_off = buf.resolve_anchor(&sel.head());
        Some(stoat_text::cursor_offset(buf.rope(), tail_off, head_off))
    }

    /// Leading whitespace to give a new line inserted at `cursor_offset`.
    ///
    /// Uses the buffer's `indents.scm` query against a fresh syntax tree. When
    /// the tree is stale or the language has no indent query, it copies the
    /// cursor row's own leading whitespace instead.
    pub fn newline_indent_string(&self, buffer_id: BufferId, cursor_offset: usize) -> String {
        let buffers = &self.active_workspace().buffers;
        let Some(buffer) = buffers.get(buffer_id) else {
            return String::new();
        };
        let guard = buffer.read().expect("buffer poisoned");
        let rope = guard.rope();
        let row = rope.offset_to_point(cursor_offset).row;

        let fresh_tree = buffers
            .language_for(buffer_id)
            .and_then(|lang| lang.newline_indent_queries().is_some().then_some(lang))
            .zip(buffers.syntax(buffer_id))
            .filter(|(_, syntax)| syntax.version == guard.version());

        match fresh_tree {
            Some((lang, syntax)) => language::newline_indent(
                lang.newline_indent_queries()
                    .expect("indent queries present"),
                syntax.tree.root_node(),
                &syntax.rope_snapshot,
                cursor_offset,
                guard.indent_style().as_str(),
            ),
            None => language::line_leading_whitespace(rope, row),
        }
    }

    /// The text one Enter writes at `cursor_offset`, and how far into it the
    /// cursor lands.
    ///
    /// On a line whose first non-whitespace run is one of the language's
    /// line-comment tokens, the new line carries that token forward (indented to
    /// the line's own leading whitespace) so a comment block continues.
    /// Otherwise the indent is the syntax-derived one from
    /// [`Self::newline_indent_string`].
    ///
    /// The cursor must sit past the token for the continuation to apply. A
    /// cursor still inside the leading whitespace has no comment behind it to
    /// continue, and a token carried there lands ahead of the token already on
    /// the line.
    /// A cursor between the halves of a pair opens two lines rather than one.
    /// The first carries an extra indent level and takes the cursor, and the
    /// closing half lands on the second at the outer level.
    fn newline_continuation(
        &self,
        buffer_id: BufferId,
        display: &DisplaySnapshot,
        cursor_offset: usize,
    ) -> (String, usize) {
        if let Some(prefix) = self.continued_comment_prefix(buffer_id, cursor_offset) {
            let text = format!("\n{prefix}");
            let caret = text.len();
            return (text, caret);
        }

        let indent = self.newline_indent_string(buffer_id, cursor_offset);
        if self.cursor_inside_pair(buffer_id, display, cursor_offset) {
            let unit = self.buffer_indent_style(buffer_id).as_str();
            let caret = "\n".len() + indent.len() + unit.len();
            return (format!("\n{indent}{unit}\n{indent}"), caret);
        }

        let text = format!("\n{indent}");
        let caret = text.len();
        (text, caret)
    }

    /// The indent and comment token a new line carries to continue the comment
    /// `cursor_offset` sits in, or `None` outside one.
    fn continued_comment_prefix(
        &self,
        buffer_id: BufferId,
        cursor_offset: usize,
    ) -> Option<String> {
        let buffers = &self.active_workspace().buffers;
        let tokens = buffers
            .language_for(buffer_id)
            .map_or(&[][..], |lang| lang.line_comments);
        let buffer = buffers.get(buffer_id)?;

        let guard = buffer.read().expect("buffer poisoned");
        let rope = guard.rope();
        let row = rope.offset_to_point(cursor_offset).row;
        let line_start = rope.point_to_offset(stoat_text::Point::new(row, 0));
        let line_end = rope.point_to_offset(stoat_text::Point::new(row, rope.line_len(row)));

        cursor_motion::line_comment_continues(rope, line_start, line_end, tokens)
            .filter(|&(start, _)| start < cursor_offset)
            .map(|(_, token)| format!("{}{token} ", language::line_leading_whitespace(rope, row)))
    }

    /// True when `cursor_offset` sits between the two halves of a pair.
    ///
    /// Answered through [`Self::auto_pairs_for`], so a reader who turned
    /// pairing off gets none of what it implies either.
    fn cursor_inside_pair(
        &self,
        buffer_id: BufferId,
        display: &DisplaySnapshot,
        cursor_offset: usize,
    ) -> bool {
        let Some(pairs) = self.auto_pairs_for(buffer_id) else {
            return false;
        };
        let rope = pairing_text(display, cursor_offset);
        auto_pairs::enclosing_pair(&rope, cursor_offset, pairs).is_some()
    }

    /// The leading whitespace of `row` in `buffer_id`, for opening a line at the
    /// same indentation as an existing one.
    pub fn line_indent_string(&self, buffer_id: BufferId, row: u32) -> String {
        let buffers = &self.active_workspace().buffers;
        let Some(buffer) = buffers.get(buffer_id) else {
            return String::new();
        };
        let guard = buffer.read().expect("buffer poisoned");
        language::line_leading_whitespace(guard.rope(), row)
    }

    /// The indentation unit `buffer_id` uses, detected from its content, for
    /// inserting or removing one indent level. Falls back to the default for a
    /// missing buffer.
    pub(crate) fn buffer_indent_style(&self, buffer_id: BufferId) -> IndentStyle {
        self.active_workspace()
            .buffers
            .get(buffer_id)
            .map(|buffer| buffer.read().expect("buffer poisoned").indent_style())
            .unwrap_or_default()
    }

    /// What a formatting request should tell a server about `buffer_id`'s
    /// indentation.
    ///
    /// A server is entitled to take these literally, and the spec's own default
    /// is a tab size of zero with spaces off, which describes no indentation at
    /// all. Answering from the style the buffer was detected to use is also what
    /// keeps a tab-indented file from coming back in spaces.
    pub fn buffer_formatting_options(&self, buffer_id: BufferId) -> lsp_types::FormattingOptions {
        let style = self.buffer_indent_style(buffer_id);
        lsp_types::FormattingOptions {
            tab_size: style.indent_width(TAB_WIDTH) as u32,
            insert_spaces: matches!(style, IndentStyle::Spaces(_)),
            ..lsp_types::FormattingOptions::default()
        }
    }

    /// The leading whitespace `row` in `buffer_id` should carry given its
    /// enclosing syntax, for re-indenting a blank line to its block depth.
    ///
    /// Unlike [`Self::newline_indent_string`], which derives the indent of a new
    /// line from the row it is opened after, this resolves the indent the row
    /// itself belongs at via the buffer's `indents.scm` query. Falls back to the
    /// row's own leading whitespace when the tree is stale, the language has no
    /// indent query, or the query offers no suggestion.
    pub fn suggested_indent_string(&self, buffer_id: BufferId, row: u32) -> String {
        let buffers = &self.active_workspace().buffers;
        let Some(buffer) = buffers.get(buffer_id) else {
            return String::new();
        };
        let guard = buffer.read().expect("buffer poisoned");
        let rope = guard.rope();

        let fresh_tree = buffers
            .language_for(buffer_id)
            .and_then(|lang| lang.indent_query().is_some().then_some(lang))
            .zip(buffers.syntax(buffer_id))
            .filter(|(_, syntax)| syntax.version == guard.version());

        match fresh_tree {
            Some((lang, syntax)) => language::suggested_indent(
                lang.indent_query().expect("indent query present"),
                syntax.tree.root_node(),
                &syntax.rope_snapshot,
                row,
                guard.indent_style().as_str(),
            )
            .unwrap_or_else(|| language::line_leading_whitespace(rope, row)),
            None => language::line_leading_whitespace(rope, row),
        }
    }

    pub fn editor_backspace(&mut self, editor_id: EditorId, buffer_id: BufferId) {
        let indent_width = self.buffer_indent_style(buffer_id).indent_width(TAB_WIDTH);
        let pairs = self.auto_pairs_for(buffer_id);
        let Some(editor) = self.active_workspace_mut().editors.get_mut(editor_id) else {
            return;
        };
        let display = editor.display_map.snapshot();

        self.editor_delete_ranges(editor_id, buffer_id, |_, cursor| {
            backspace_range(&pairing_text(&display, cursor), cursor, indent_width, pairs)
        });
    }

    pub fn editor_delete_word_backward(&mut self, editor_id: EditorId, buffer_id: BufferId) {
        self.editor_delete_ranges(editor_id, buffer_id, |rope, cursor| {
            (stoat_text::prev_word_start(rope, cursor), cursor)
        });
    }

    pub fn editor_delete(&mut self, editor_id: EditorId, buffer_id: BufferId) {
        self.editor_delete_ranges(editor_id, buffer_id, |rope, cursor| {
            (cursor, rope.next_grapheme_boundary(cursor))
        });
    }

    pub fn editor_delete_word_forward(&mut self, editor_id: EditorId, buffer_id: BufferId) {
        self.editor_delete_ranges(editor_id, buffer_id, |rope, cursor| {
            (cursor, stoat_text::next_word_end(rope, cursor))
        });
    }

    pub fn editor_kill_to_line_start(&mut self, editor_id: EditorId, buffer_id: BufferId) {
        self.editor_delete_ranges(editor_id, buffer_id, |rope, cursor| {
            (kill_to_line_start_target(rope, cursor), cursor)
        });
    }

    pub fn editor_kill_to_line_end(&mut self, editor_id: EditorId, buffer_id: BufferId) {
        self.editor_delete_ranges(editor_id, buffer_id, |rope, cursor| {
            let row = rope.offset_to_point(cursor).row;
            let line_end = rope.point_to_offset(stoat_text::Point::new(row, rope.line_len(row)));
            if cursor < line_end {
                return (cursor, line_end);
            }
            (cursor, rope.next_grapheme_boundary(cursor))
        });
    }

    /// Insert a register's fragments at the cursors, one fragment per cursor in
    /// offset order.
    ///
    /// A register holds one fragment per selection because that is how a
    /// multi-cursor yank recorded what each cursor took, so each fragment goes
    /// back to the cursor in its position. Cursors past the fragment count
    /// repeat the last, which is what pasting the same register does.
    pub fn editor_insert_register(
        &mut self,
        editor_id: EditorId,
        buffer_id: BufferId,
        fragments: &[String],
    ) {
        let Some(last) = fragments.last() else {
            return;
        };

        let cursors = self.editor_cursor_offsets(editor_id);
        let insertions: Vec<(usize, usize, String)> = cursors
            .into_iter()
            .enumerate()
            .map(|(idx, (id, offset))| (id, offset, fragments.get(idx).unwrap_or(last).clone()))
            .collect();

        // Repeat replays one string, and the newest cursor's fragment is one
        // that was actually inserted, where the blob the fragments used to be
        // joined into is now inserted nowhere.
        let newest = self
            .active_workspace()
            .editors
            .get(editor_id)
            .map(|editor| editor.selections.newest_anchor().id);
        if let Some(newest) = newest
            && let Some((_, _, text)) = insertions.iter().find(|(id, _, _)| *id == newest)
        {
            let text = text.clone();
            if let Some(run) = self.current_insert_run.as_mut() {
                run.push_str(&text);
            }
        }

        self.editor_insert_each(editor_id, buffer_id, insertions);
    }

    pub fn editor_insert_newline(&mut self, editor_id: EditorId, buffer_id: BufferId) {
        let cursors = self.editor_cursor_offsets(editor_id);
        let Some(editor) = self.active_workspace_mut().editors.get_mut(editor_id) else {
            return;
        };
        let display = editor.display_map.snapshot();

        let breaks = {
            let ws = self.active_workspace();
            let Some(buffer) = ws.buffers.get(buffer_id) else {
                return;
            };
            let guard = buffer.read().expect("buffer poisoned");
            let rope = guard.rope();

            // A cursor whose break trims whitespace bounds the next cursor's
            // trim, so two cursors on one line take the run between them once.
            let mut floor = 0;
            cursors
                .iter()
                .map(|&(_, cursor)| {
                    let brk = line_break_at(rope, cursor, floor);
                    if matches!(brk, LineBreak::Continue { .. }) {
                        floor = cursor;
                    }
                    brk
                })
                .collect::<Vec<_>>()
        };

        let edits: Vec<CursorEdit> = cursors
            .iter()
            .zip(&breaks)
            .map(|(&(id, cursor), brk)| match *brk {
                LineBreak::Continue { from } => {
                    let (text, caret) = self.newline_continuation(buffer_id, &display, cursor);
                    CursorEdit {
                        id,
                        range: from..cursor,
                        caret,
                        text,
                    }
                },
                LineBreak::PushDown { line_start } => CursorEdit {
                    id,
                    range: line_start..line_start,
                    text: "\n".to_string(),
                    caret: 1 + cursor - line_start,
                },
            })
            .collect();

        // Repeat replays one string, and there is no one string when every
        // cursor continues its own line. The newest cursor's is what the
        // uniform insertion recorded before the others had their own.
        let newest = self.newest_cursor_offset(editor_id);
        if let Some(text) = cursors
            .iter()
            .position(|&(_, offset)| Some(offset) == newest)
            .and_then(|idx| edits.get(idx))
            .map(|edit| edit.text.clone())
            && let Some(run) = self.current_insert_run.as_mut()
        {
            run.push_str(&text);
        }

        self.editor_edit_each(editor_id, buffer_id, edits);
    }

    /// Delete a per-selection range at every cursor in one multi-edit, mirroring
    /// [`Self::editor_insert`]. `range_for` maps each cursor offset to its
    /// `[start, end)` deletion span. An empty span means the cursor sits at a
    /// no-op boundary (buffer start, buffer end, or word start), so it deletes
    /// nothing and only follows the leftward shift.
    ///
    /// Overlapping spans merge before the edit, so two cursors inside one word
    /// remove the shared span once rather than double-deleting it. Both ends of
    /// each selection then map through the deletions, so a selection shrinks
    /// where a deletion ate into it and otherwise shifts whole.
    ///
    /// A cursor whose own cell went covers the next cell, so the text ahead of
    /// the cursor in its selection stays ahead of it. Where the deletions leave
    /// no next cell, a line end is written for the cursor to stand on, as `a`
    /// writes one, since the cursor would otherwise step back onto that text. A
    /// cursor with no text ahead of it stands past the last character instead.
    ///
    /// Selections that land on one another, or overlap because only deleted
    /// text kept them apart, merge when the set is rebuilt.
    fn editor_delete_ranges<F>(&mut self, editor_id: EditorId, buffer_id: BufferId, range_for: F)
    where
        F: Fn(&Rope, usize) -> (usize, usize),
    {
        let ws = self.active_workspace_mut();
        let editor = match ws.editors.get_mut(editor_id) {
            Some(e) => e,
            None => return,
        };
        let buffer = match ws.buffers.get(buffer_id) {
            Some(b) => b,
            None => return,
        };
        let display_snapshot = editor.display_map.snapshot();
        let buf_snapshot = display_snapshot.buffer_snapshot();
        let rope = buf_snapshot.rope();

        let ends = {
            let anchors: Vec<Anchor> = editor
                .selections
                .all_anchors()
                .iter()
                .flat_map(|sel| [sel.tail(), sel.head()])
                .collect();
            buf_snapshot.resolve_anchors_batch(&anchors)
        };

        let per_sel: Vec<(CursorDelete, (usize, usize))> = editor
            .selections
            .all_anchors()
            .iter()
            .zip(ends.as_chunks::<2>().0.iter())
            .map(|(sel, ends)| {
                let cursor = stoat_text::cursor_offset(rope, ends[0], ends[1]);
                let (start, end) = range_for(rope, cursor);
                // Word motions stop mid-cluster deliberately, leaving the snap to
                // wherever their answer lands. This path writes bytes rather than
                // selections, so `SelectionsCollection::replace_with`'s snap never
                // runs. The same rule applies here, so a deletion only ever grows out
                // to the character it was cutting and never splits one.
                let start = rope.clip_to_grapheme_boundary(start, Bias::Left);
                let end = rope.clip_to_grapheme_boundary(end, Bias::Right);
                let selection = CursorDelete {
                    id: sel.id,
                    start: ends[0].min(ends[1]),
                    cursor,
                    end: ends[0].max(ends[1]),
                    reversed: sel.reversed,
                };
                (selection, (start, end))
            })
            .collect();

        let ranges: Vec<(usize, usize)> = per_sel
            .iter()
            .map(|&(_, range)| range)
            .filter(|(start, end)| start < end)
            .collect();
        if ranges.is_empty() {
            return;
        }

        let merged = merge_overlapping_spans(ranges);

        // Bytes deleted by everything before each range, computed once for the
        // whole selection set rather than re-accumulated per selection.
        let mut deleted_before = Vec::with_capacity(merged.len() + 1);
        let mut running = 0;
        for (start, end) in &merged {
            deleted_before.push(running);
            running += end - start;
        }
        deleted_before.push(running);

        let mapped: Vec<CursorDelete> = per_sel
            .iter()
            .map(|&(sel, _)| {
                let map = |offset| Self::offset_after_deletions(offset, &merged, &deleted_before);
                CursorDelete {
                    start: map(sel.start),
                    cursor: map(sel.cursor),
                    end: map(sel.end),
                    ..sel
                }
            })
            .collect();

        let text_end = rope.len() - running;
        let opens_line = mapped
            .iter()
            .any(|sel| sel.start < sel.cursor && sel.cursor == text_end);

        {
            let mut edits: Vec<(Range<usize>, &str)> = merged
                .iter()
                .rev()
                .map(|(start, end)| (*start..*end, ""))
                .collect();
            // The edits run last to first. Nothing is left after a cursor that
            // opens a line, so the first edit is the one that reaches the end of
            // the text.
            if opens_line {
                edits[0].1 = "\n";
            }
            buffer.write().expect("poisoned").edit_batch(&edits);
        }

        let new_display = editor.display_map.snapshot();
        let new_buf = new_display.buffer_snapshot();
        let forwards = {
            let cursors: Vec<usize> = mapped.iter().map(|sel| sel.cursor).collect();
            stoat_text::next_char_boundaries_batch(new_buf.rope(), &cursors)
        };

        // A cursor that lost its cell covers the one after it. At the rope end
        // there is no such cell, and the boundary is the offset itself.
        let mut spans: Vec<SpanLanding> = mapped
            .into_iter()
            .zip(forwards)
            .map(|(sel, forward)| {
                let (end, reversed) = match sel.lost_cell() {
                    true => (forward, false),
                    false => (sel.end, sel.reversed),
                };
                SpanLanding {
                    id: sel.id,
                    start: sel.start,
                    end,
                    reversed,
                    goal: SelectionGoal::None,
                }
            })
            .collect();
        // Sorted by id, so the landing finds each span by binary search and
        // builds no map for one pass over the selections.
        spans.sort_unstable_by_key(|span| span.id);
        editor.selections.replace_from_offsets(&spans, new_buf);
    }

    /// New offset of `target` after deleting the ascending, disjoint `ranges`.
    /// A target inside a deleted range collapses to that range's start.
    ///
    /// `deleted_before[i]` is the total bytes `ranges[..i]` remove, with one
    /// trailing entry for the whole list. The caller builds it once for every
    /// selection it has to move, which is what keeps a delete over many cursors
    /// from walking the range list per cursor.
    pub fn offset_after_deletions(
        target: usize,
        ranges: &[(usize, usize)],
        deleted_before: &[usize],
    ) -> usize {
        // Ends ascend, so this is the count of ranges lying entirely before
        // `target`, and the first range that could straddle it.
        let ix = ranges.partition_point(|&(_, end)| end <= target);
        let deleted = deleted_before[ix];
        match ranges.get(ix) {
            Some(&(start, _)) if start < target => start - deleted,
            _ => target - deleted,
        }
    }

    /// Apply one agent hook event to the workspace whose session matches
    /// `ev.uid`, creating the [`AgentStatus`] on first contact. Returns
    /// [`UpdateEffect::None`] when no live workspace owns that session, e.g.
    /// the workspace closed before its agent's events drained.
    pub fn handle_agent_event(&mut self, ev: AgentEvent) -> UpdateEffect {
        let Some((_, ws)) = self.workspaces.iter_mut().find(|(_, ws)| ws.uid == ev.uid) else {
            return UpdateEffect::None;
        };
        ws.agent
            .get_or_insert_with(AgentStatus::new)
            .apply(ev.event);
        UpdateEffect::Redraw
    }

    /// Send each view watcher the `focus` and `selection` reports of its
    /// session when they differ from the view it got last.
    ///
    /// A watcher whose connection is gone fails its send and goes.
    pub fn notify_view_watchers(&mut self) {
        // The reports borrow all of `self`, so the list leaves it for the pass.
        let mut watchers = std::mem::take(&mut self.view_watchers);
        watchers.retain_mut(|watcher| {
            let view = json!({
                "focus": crate::session_report::focus(self, watcher.uid, false),
                "selection": crate::session_report::selection(self, watcher.uid, false),
            });
            if view == watcher.last {
                return true;
            }
            watcher.last = view;
            watcher.tx.send(watcher.last.clone()).is_ok()
        });
        self.view_watchers = watchers;
    }

    /// The split or floating pane showing the terminal session named by
    /// `token`, with that session's id.
    ///
    /// `None` when no session carries the token, or when the one that does
    /// shows only in a dock, which holds no buffer to open into.
    pub fn terminal_pane_for_token(ws: &Workspace, token: u64) -> Option<(PaneId, TermId)> {
        let term_id = ws
            .terms
            .iter()
            .find(|(_, session)| session.token == token)
            .map(|(id, _)| id)?;
        let pane = ws
            .panes
            .shown_pane_ids()
            .into_iter()
            .find(|&id| matches!(ws.panes.pane(id).view, View::Terminal(t) if t == term_id))?;
        Some((pane, term_id))
    }

    /// Start the per-session agent hook server for `uid` on the executor.
    ///
    /// Binds the session's hook socket under [`Self::agent_socket_dir`] and
    /// forwards decoded events to [`Self::handle_agent_event`] through the
    /// shared channel. Callers spawn this alongside the owned Claude subshell,
    /// which reaches it by `STOAT_AGENT_SOCK`, and a terminal pane's own shell
    /// carries the same variable.
    ///
    /// Every workspace calls this as it enters the instance, and every spawn
    /// into one does too. A `uid` is served once, and later calls for it do
    /// nothing. Serves nothing and reports success without
    /// [`Self::set_serve_agent_sockets`] or a directory, which is the default a
    /// test runs under.
    pub fn serve_term_session(&mut self, uid: WorkspaceUid) -> io::Result<()> {
        if !self.serve_agent_sockets {
            return Ok(());
        }
        let socket_path = {
            let Some(dir) = self.agent_socket_dir.as_deref() else {
                return Ok(());
            };
            crate::run::agent_socket_path_in(dir, uid)
        };
        if self.agent_servers.contains_key(&uid) {
            return Ok(());
        }

        let tx = self.agent_event_tx.clone();
        let control_tx = self.agent_control_tx.clone();
        let task = self.executor.spawn(crate::agent_ipc::serve_agent_hooks(
            socket_path,
            uid,
            tx,
            control_tx,
        ));
        self.agent_servers.insert(uid, task);
        Ok(())
    }

    /// Serve the session socket of `to` in place of the one of `from`.
    ///
    /// A workspace waits for a saved session under a uid of its own, so its
    /// socket moves when the session installs. Nothing changes when `from` is
    /// not served.
    pub fn move_term_session(&mut self, from: WorkspaceUid, to: WorkspaceUid) -> io::Result<()> {
        if from == to || self.agent_servers.remove(&from).is_none() {
            return Ok(());
        }
        self.serve_term_session(to)
    }

    /// Whether another process answers on the socket of the session `uid`, as
    /// one does for every session that it has open.
    ///
    /// The system accepts the connection for that process, so one that is busy
    /// or stopped counts too and holds up no caller. Always false without
    /// [`Self::set_serve_agent_sockets`].
    pub fn session_is_open_elsewhere(&self, uid: WorkspaceUid) -> bool {
        self.serve_agent_sockets
            && !self.agent_servers.contains_key(&uid)
            && self.agent_socket_dir.as_deref().is_some_and(|dir| {
                UnixStream::connect(crate::run::agent_socket_path_in(dir, uid)).is_ok()
            })
    }

    /// Whether any visible surface shows run `run_id`.
    ///
    /// A split or floating pane counts when the active tab's tree or any
    /// window's layout holds it, since every open window paints each frame. A
    /// dock counts only when not hidden. Gates a run block's output-driven
    /// repaint.
    pub fn run_visible(ws: &Workspace, run_id: RunId) -> bool {
        ws.on_screen_trees().any(|tree| {
            tree.shown_panes()
                .any(|(_, pane)| matches!(pane.view, View::Run(id) if id == run_id))
        }) || ws.docks.values().any(|dock| {
            dock.visibility != DockVisibility::Hidden
                && matches!(dock.view, View::Run(id) if id == run_id)
        })
    }

    /// Whether any visible surface shows terminal `term_id`, as either a terminal
    /// or an agent view.
    ///
    /// A split or floating pane counts when the active tab's tree or any
    /// window's layout holds it, since every open window paints each frame. A
    /// dock counts only when not hidden. Gates a terminal's output-driven
    /// repaint.
    pub fn term_visible(ws: &Workspace, term_id: TermId) -> bool {
        ws.on_screen_trees().any(|tree| {
            tree.shown_panes().any(
                |(_, pane)| matches!(pane.view, View::Agent(id) | View::Terminal(id) if id == term_id),
            )
        }) || ws.docks.values().any(|dock| {
            dock.visibility != DockVisibility::Hidden
                && matches!(dock.view, View::Agent(id) | View::Terminal(id) if id == term_id)
        })
    }

    /// Drive background parse jobs: poll any in-flight tasks for completion,
    /// install their results, then spawn new jobs for visible buffers whose
    /// stored syntax version is stale.
    ///
    /// At most one job per buffer is in flight at a time. If a buffer advances
    /// past the in-flight job's `target_version`, the new job is queued only
    /// after the old one completes. Anchors in the result are computed using
    /// the parsed snapshot, so they remain valid even if the buffer has been
    /// edited further while the parse was running.
    ///
    /// Returns whether an installed parse earned a frame. It does when its
    /// tokens restyled a row an editor shows, or any row of a buffer with a
    /// minimap strip, since the strip shows the whole file.
    pub fn drive_parse_jobs(&mut self) -> bool {
        let retention = self
            .settings
            .highlight_retention
            .unwrap_or(DEFAULT_HIGHLIGHT_RETENTION) as usize;
        let installed = {
            let Self {
                workspaces,
                active_workspace,
                executor,
                syntax_styles,
                redraw_notify,
                parse_notify,
                ..
            } = self;
            workspaces[*active_workspace].drive_parse_jobs(
                executor,
                syntax_styles,
                redraw_notify,
                parse_notify,
                retention,
            )
        };

        // Tell each strip which rows the parse restained, so its recolor sweep
        // covers those instead of re-summarizing the whole file. A buffer with
        // no strip yet needs nothing, since a strip's initial build reads
        // whatever tokens are current by the time it runs. The diff strips
        // draw every row in one gray, so a parse recolors none of them.
        let ws_id = self.active_workspace;
        let mut earned = false;
        for landing in installed {
            let strip = self
                .surface
                .ledger
                .minimap_content
                .get_mut(&(ws_id, landing.buffer_id));
            earned |= match landing.restyle {
                ParseRestyle::Unchanged => false,
                ParseRestyle::Offscreen => strip.is_some(),
                ParseRestyle::Onscreen => true,
            };
            if let Some(content) = strip {
                content.note_syntax_rows(landing.changed_rows);
            }
        }
        earned
    }

    /// Populate the active workspace's visible git-tracked buffers' diff maps.
    ///
    /// Gated on [`Self::diff_warm_auto`] like the diff-cache warm, so the test
    /// harness never spawns git diff jobs unbidden. Production enables it at
    /// startup.
    pub fn drive_diff_jobs(&mut self) {
        if !self.diff_warm_auto {
            return;
        }
        let Self {
            workspaces,
            active_workspace,
            executor,
            fs_host,
            git_host,
            language_registry,
            syntax_styles,
            base_highlights_cache,
            redraw_notify,
            ..
        } = self;
        workspaces[*active_workspace].drive_diff_jobs(
            executor,
            fs_host,
            git_host,
            language_registry,
            syntax_styles,
            base_highlights_cache,
            redraw_notify,
        );
    }

    /// Write the elapsed seconds of every running Cmd, and keep
    /// [`Self::cmd_tick`] armed while a running Cmd is on show.
    ///
    /// A Cmd in a hidden pane, a parked tab, or a background workspace keeps
    /// its count current on any pass but arms no timer. The Cmd of the
    /// palette's Run Block is on show, and so is each Job of the active
    /// workspace, whose time the Job Tray shows whether or not a Run pane
    /// shows its Stub. While the Job List is open, each Cmd of the active
    /// workspace is on show, because a row of a parked tab's Run pane shows
    /// its time there alone. The timer fires at the soonest next whole second
    /// among the shown Cmds, so each second's count lands on the frame the
    /// wake starts.
    pub fn tick_cmds(&mut self) {
        let now = self.executor.now();
        for ws in self.workspaces.values_mut() {
            for cmd in ws.cmds.values_mut() {
                if let Some(started) = cmd.started.filter(|_| !cmd.finished) {
                    cmd.elapsed_secs = now.saturating_duration_since(started).as_secs();
                }
            }
        }

        let palette_cmd = self.run_block_cmd();
        let ws = self.active_workspace();
        let listed = self
            .job_list
            .is_some()
            .then(|| ws.cmds.values())
            .into_iter()
            .flatten();
        let next_second = ws
            .runs
            .iter()
            .filter(|&(run_id, _)| Self::run_visible(ws, run_id))
            .flat_map(|(_, run)| run.blocks.iter().filter_map(|id| ws.cmds.get(*id)))
            .chain(palette_cmd.and_then(|id| ws.cmds.get(id)))
            .chain(ws.jobs.iter().filter_map(|id| ws.cmds.get(*id)))
            .chain(listed)
            .filter(|cmd| !cmd.finished)
            .filter_map(|cmd| cmd.started)
            .map(|started| {
                let into = now.saturating_duration_since(started).subsec_nanos();
                std::time::Duration::from_nanos(u64::from(1_000_000_000 - into))
            })
            .min();
        let Some(delay) = next_second else {
            self.cmd_tick = None;
            self.cmd_tick_due = None;
            return;
        };
        if self.cmd_tick.is_some() && self.cmd_tick_due.is_some_and(|due| now < due) {
            return;
        }

        let delay = delay.max(CMD_TICK_FLOOR);
        self.cmd_tick_due = Some(now + delay);
        let timer = self.executor.timer(delay);
        self.cmd_tick = Some(self.spawn_woken(async move {
            timer.await;
        }));
    }

    /// Resolve a `(line, column)` 0-based point to a byte
    /// offset in the focused editor's rope. Returns `None`
    /// when the focused pane shows no editor.
    ///
    /// A changes view resolves the point in its focused excerpt's file.
    pub fn offset_for_focused_point(
        &mut self,
        line: u32,
        column: u32,
        encoding: crate::host::OffsetEncoding,
    ) -> Option<usize> {
        let ws = self.active_workspace_mut();
        let editor_id = match ws.focus {
            FocusTarget::SplitPane => pane_editor_ids(ws)?.0,
            FocusTarget::Dock(_) => return None,
        };
        let editor = ws.editors.get_mut(editor_id)?;
        let snapshot = editor.display_map.snapshot();
        let buf_snap = snapshot.buffer_snapshot();
        let rope = buf_snap.rope();
        let pos = lsp_types::Position::new(line, column);
        Some(crate::lsp::util::lsp_pos_to_byte_offset(
            rope, pos, encoding,
        ))
    }

    /// Collapse the focused editor's primary selection at
    /// `offset`. Used by non-jumplist navigation flows (e.g. the
    /// diagnostics picker) that need to move the cursor without
    /// touching jumplist state.
    ///
    /// A changes view moves the cursor of its focused excerpt.
    pub fn collapse_focused_cursor_to(&mut self, offset: usize) {
        let ws = self.active_workspace_mut();
        let editor_id = match ws.focus {
            FocusTarget::SplitPane => match pane_editor_ids(ws) {
                Some((id, _)) => id,
                None => return,
            },
            FocusTarget::Dock(_) => return,
        };
        let editor = match ws.editors.get_mut(editor_id) {
            Some(e) => e,
            None => return,
        };
        let snapshot = editor.display_map.snapshot();
        let buf_snap = snapshot.buffer_snapshot();
        editor.selections.transform(buf_snap, |s| {
            crate::selection::land_block_cursor(
                s.id,
                offset,
                SelectionGoal::None,
                buf_snap.rope(),
                buf_snap,
            )
        });
    }
}

/// Selections of `editor_id` as a shared handle, empty when it is gone.
pub fn editor_selection_snapshot(stoat: &Stoat, editor_id: EditorId) -> Arc<[Selection<Anchor>]> {
    #[cfg(any(test, feature = "test-support"))]
    stoat
        .selection_snapshots
        .set(stoat.selection_snapshots.get() + 1);

    stoat
        .active_workspace()
        .editors
        .get(editor_id)
        .map(|editor| editor.selections.shared_anchors())
        .unwrap_or_else(|| Arc::from([]))
}

/// Selections of the focused editor when it still shows `buffer_id`, else empty.
/// An action that changed focus away from the grouped buffer seals with no
/// post-selections, so redo revalidates rather than restoring a foreign set.
pub fn focused_selection_snapshot(stoat: &Stoat, buffer_id: BufferId) -> Arc<[Selection<Anchor>]> {
    match stoat.focused_editor_ids() {
        Some((editor_id, focused_buffer)) if focused_buffer == buffer_id => {
            editor_selection_snapshot(stoat, editor_id)
        },
        _ => Arc::from([]),
    }
}

/// Return a mutable reference to the effective focused editor, respecting
/// the reword-pause override. Shared by every movement handler plus the
/// move-navigation summary lookup.
pub fn focused_editor_mut(stoat: &mut Stoat) -> Option<&mut EditorState> {
    focused_editor_entry(stoat).map(|(_, editor)| editor)
}

/// The editor of [`focused_editor_mut`], with its id in the active workspace.
///
/// [`Stoat::focused_editor_ids`] answers the input of an open prompt ahead of
/// the pane, so its id does not go with the text that a caller reads here.
pub fn focused_editor_entry(stoat: &mut Stoat) -> Option<(EditorId, &mut EditorState)> {
    use crate::rebase::RebasePause;
    let ws = stoat.active_workspace_mut();

    // While a reword pause is active, the "focused" editor for motion
    // and insertion purposes is the reword scratch editor, regardless
    // of which pane had focus when rebase started.
    if let Some(editor_id) = ws
        .rebase_active
        .as_ref()
        .and_then(|a| a.pause.as_ref())
        .and_then(|p| match p {
            RebasePause::Reword { input, .. } => Some(input.editor_id),
            _ => None,
        })
    {
        return Some((editor_id, ws.editors.get_mut(editor_id)?));
    }

    let view = match ws.focus {
        FocusTarget::SplitPane => {
            let focused = ws.panes.focus();
            ws.panes.pane(focused).view.clone()
        },
        FocusTarget::Dock(dock_id) => {
            let dock = ws.docks.get(dock_id)?;
            dock.view.clone()
        },
    };
    let editor_id = match view {
        View::Editor(id) => ws.pane_editor(id)?,
        View::DiffChanges(id) => ws.diff_changes_views.get(id)?.focused_excerpt()?.editor_id,
        View::Table(id) => ws.tables.get(id)?.focused_editor()?,
        _ => return None,
    };
    Some((editor_id, ws.editors.get_mut(editor_id)?))
}

/// The editor that the focused split pane's editing keys act on, and the buffer
/// it shows.
///
/// A plain editor pane answers its editor, or the query hosted behind its text
/// while the query holds the focus. A changes view answers its focused
/// excerpt's editor, folded or not, so an edit there changes the excerpt's
/// file. A table view answers its query's editor or its cell editor while
/// either holds the focus, and so does an editor pane while a table shows in
/// place of its text. A run pane's input editor and a dock take no editing key
/// from the handlers that read this, so they answer `None`, as every other view
/// does.
///
/// See also:
/// - [`focused_editor_mut`] for the editor that motions move, which also answers for a paused
///   reword and a focused dock.
pub fn pane_editor_ids(ws: &Workspace) -> Option<(EditorId, BufferId)> {
    match ws.panes.pane(ws.panes.focus()).view {
        View::Editor(id) => {
            let id = ws.pane_editor(id)?;
            Some((id, ws.editors.get(id)?.buffer_id))
        },
        View::DiffChanges(id) => {
            let excerpt = ws.diff_changes_views.get(id)?.focused_excerpt()?;
            Some((excerpt.editor_id, excerpt.buffer_id))
        },
        View::Table(id) => {
            let editor = ws.tables.get(id)?.focused_editor()?;
            Some((editor, ws.editors.get(editor)?.buffer_id))
        },
        _ => None,
    }
}

/// Run `f` on the focused editor, or answer [`UpdateEffect::None`] when no
/// editor has focus.
///
/// A handler that reads only the focused editor takes it as its argument and
/// is wired through here, so a unit test drives it on an [`EditorState`]
/// without a [`Stoat`].
pub fn with_focused_editor(
    stoat: &mut Stoat,
    f: impl FnOnce(&mut EditorState) -> UpdateEffect,
) -> UpdateEffect {
    match focused_editor_mut(stoat) {
        Some(editor) => f(editor),
        None => UpdateEffect::None,
    }
}

/// Modes whose `editor_insert` calls accumulate into the `.`
/// register's insert run. Helix tracks this for `insert` and
/// `reword_insert` only; `prompt` and `run` write to scratch
/// inputs that should not surface in the dot register.
fn is_insert_run_mode(mode: &str) -> bool {
    mode == "insert"
}

/// Whether `mode` is named as a pinned chord, which holds until Escape rather
/// than releasing after one key.
///
/// [`EditorState::pinned`] is the primary mark, set by the `PinMode` action.
/// This is the compat path for a user config that still ships a copied `*_pin`
/// mode block, whose bindings hold the mode by leaving the switch out rather
/// than by setting the flag.
///
/// A pinned chord outlives the editor that was focused when the user entered
/// it. A goto chord walks changes across files and a git chord stages hunks
/// across them, so both routinely hop to another file mid-chord, and the swap
/// that opens it must not drop the mode.
///
/// Keyed on the `_pin` naming convention rather than a list, the way
/// [`Stoat::in_select_mode`] keys on the `select_` prefix. A named chord gets
/// the behavior by being named for it.
pub fn is_pinned_mode(mode: &str) -> bool {
    mode.ends_with("_pin")
}

/// The primary mode a chord opened from, once an editor in `current` switches
/// to `next` with `origin` on record.
///
/// A switch into a primary mode ends the chord. A switch out of a primary mode
/// records that mode, and a switch from one chord to another keeps the record,
/// so the nested `space "` menu still knows which mode opened `space`.
fn chord_origin_after(
    current: &str,
    next: &str,
    origin: Option<&'static str>,
) -> Option<&'static str> {
    if PRIMARY_MODES.contains(&next) {
        return None;
    }
    PRIMARY_MODES
        .iter()
        .copied()
        .find(|mode| *mode == current)
        .or(origin)
}

/// Visual columns a tab advances, for the column math in [`backspace_range`].
/// Matches the editor's default render tab size.
const TAB_WIDTH: usize = 4;

/// Where one insert-mode Enter writes its line ending.
enum LineBreak {
    /// Break the line at the cursor, continuing it below. `from` is where the
    /// line's trailing whitespace starts, and the continuation replaces it, so
    /// breaking after `foo   ` leaves `foo` rather than a line ending in
    /// spaces.
    Continue { from: usize },
    /// Write the line ending at `line_start` instead, which moves the whole
    /// line down and leaves an empty one above it.
    ///
    /// The case is a cursor with nothing but whitespace behind it on its line.
    /// Breaking there splits the indent and re-indents what follows, where what
    /// a reader means is to open a line above the one they are on.
    PushDown { line_start: usize },
}

/// Where one insert-mode Enter at `cursor` writes, given the `floor` a cursor
/// earlier in the same batch already claimed.
///
/// `floor` is the previous trimming cursor's own offset. Without it, two
/// cursors in one run of whitespace both claim the run and their edits overlap.
fn line_break_at(rope: &Rope, cursor: usize, floor: usize) -> LineBreak {
    let row = rope.offset_to_point(cursor).row;
    let line_start = rope.point_to_offset(stoat_text::Point::new(row, 0));

    let mut from = cursor;
    for ch in rope.reversed_chars_at(cursor) {
        if from <= line_start || !ch.is_whitespace() {
            break;
        }
        from -= ch.len_utf8();
    }

    match from > line_start {
        true => LineBreak::Continue {
            from: from.max(floor),
        },
        false => LineBreak::PushDown { line_start },
    }
}

/// The text that bracket and quote pairing reads for a cursor at `cursor`.
///
/// The reader does not see the text that a fold draws its label over, so a quote typed in
/// front of the label must not step over one in that text, and Backspace must not take one
/// along. The text ends at such a cursor, and pairing does what it does at the end of a file.
///
/// A cursor inside the hidden text reads the whole of it. The closer that a key typed there
/// is hidden too, and Backspace has to find it.
fn pairing_text(display: &DisplaySnapshot, cursor: usize) -> Rope {
    let rope = display.buffer_snapshot().rope();
    if display.placeholder_over(cursor) == Some(cursor) {
        return rope.slice(0..cursor);
    }
    rope.clone()
}

/// The backward-delete span for one insert-mode backspace at `cursor`.
///
/// When the cursor follows only whitespace on its line, backspace works by
/// indent level. A preceding tab is removed on its own, and a run of spaces is
/// trimmed back to the previous `indent_width` column (a full unit when already
/// aligned). A cursor between the halves of a pair in `pairs` removes both.
/// Anywhere else it removes a single grapheme. Returns `(start, end)` with
/// `start == end` for a no-op at the buffer start.
///
/// The indent rule is tried before the pair rule, since an indent run holds no
/// bracket for the pair rule to answer anyway and a dedent is the larger claim.
fn backspace_range(
    rope: &Rope,
    cursor: usize,
    indent_width: usize,
    pairs: Option<AutoPairs>,
) -> (usize, usize) {
    if cursor == 0 {
        return (0, 0);
    }

    let prev = rope.reversed_chars_at(cursor).next();
    let one_back = (rope.prev_grapheme_boundary(cursor), cursor);

    let row = rope.offset_to_point(cursor).row;
    let line_start = rope.point_to_offset(stoat_text::Point::new(row, 0));

    // Visual width of the leading run before the cursor, if it is all whitespace.
    let mut width = 0usize;
    let mut pos = line_start;
    let mut indent_only = line_start < cursor;
    for ch in rope.chars_at(line_start) {
        if pos >= cursor {
            break;
        }
        match ch {
            ' ' => width += 1,
            '\t' => width += TAB_WIDTH,
            _ => {
                indent_only = false;
                break;
            },
        }
        pos += ch.len_utf8();
    }

    if !indent_only || prev == Some('\t') {
        return pairs
            .and_then(|pairs| auto_pairs::hook_delete(rope, cursor, pairs))
            .unwrap_or(one_back);
    }

    let mut drop = width % indent_width;
    if drop == 0 {
        drop = indent_width;
    }
    let mut start = cursor;
    for ch in rope.reversed_chars_at(cursor).take(drop) {
        if ch != ' ' {
            break;
        }
        start -= 1;
    }
    (start, cursor)
}

/// The deletion target for one insert-mode kill-to-line-start at `cursor`,
/// matching Helix's `kill_to_line_start`.
///
/// A cursor already at its line start (below the first line) targets the
/// previous line's content end, so the kill removes the separator and joins
/// the lines. A cursor after the line's first non-whitespace char targets that
/// char, preserving the indent. Anywhere else it targets the line start.
/// Returns `cursor` itself for a no-op at the buffer start.
fn kill_to_line_start_target(rope: &Rope, cursor: usize) -> usize {
    let row = rope.offset_to_point(cursor).row;
    let line_start = rope.point_to_offset(stoat_text::Point::new(row, 0));

    if cursor == line_start {
        if row == 0 {
            return cursor;
        }
        return rope.point_to_offset(stoat_text::Point::new(row - 1, rope.line_len(row - 1)));
    }

    let line_end = rope.point_to_offset(stoat_text::Point::new(row, rope.line_len(row)));
    let mut pos = line_start;
    for ch in rope.chars_at(line_start) {
        if pos >= line_end || !ch.is_whitespace() {
            break;
        }
        pos += ch.len_utf8();
    }

    if pos < line_end && pos < cursor {
        pos
    } else {
        line_start
    }
}

/// Whether `key` types a character, which is a `Char` with no modifier or with
/// Shift alone.
pub fn is_printable_key(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char(_))
        && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
}

/// Dispatch every notification `host` has queued, up to a per-tick cap.
///
/// `Progress` updates the [`crate::lsp::progress::LspProgressMap`]. Other
/// variants log via tracing for now and become future per-feature consumer
/// hooks. The cap keeps a pathological notification burst from starving the
/// event loop, and the remainder drains on the next update.
///
/// Takes the three fields it writes rather than the whole [`Stoat`], so
/// [`Stoat::drain_lsp_notifications`] can walk the registry borrowed instead of
/// collecting it per event.
/// Read stoatty's window-event socket, forwarding each event over `tx`.
///
/// Sends [`WindowIpc::Connected`] once the stream opens, then a
/// [`WindowIpc::Event`] per decoded line, and [`WindowIpc::Disconnected`] when
/// the stream ends or errors (stoatty exited, so the Extended Windows are
/// unavailable again). Unparseable lines are skipped so the format can grow.
async fn connect_window_ipc(path: PathBuf, tx: UnboundedSender<WindowIpc>) {
    let stream = match tokio::net::UnixStream::connect(&path).await {
        Ok(stream) => stream,
        Err(error) => {
            tracing::warn!(?path, %error, "window-event socket connect failed");
            let _ = tx.send(WindowIpc::Disconnected);
            return;
        },
    };

    let _ = tx.send(WindowIpc::Connected);

    let mut lines = tokio::io::BufReader::new(stream).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(event) = stoatty_protocol::window_ipc::parse_line(&line)
            && tx.send(WindowIpc::Event(event)).is_err()
        {
            return;
        }
    }

    let _ = tx.send(WindowIpc::Disconnected);
}

/// Step the scroll glides and the flashes by `dt` seconds, reporting whether
/// any still runs.
#[cfg(any(test, feature = "test-support"))]
pub fn tick_animation(stoat: &mut Stoat, dt: f32) -> bool {
    let gliding = stoat.tick_scroll_anim(dt);
    stoat.tick_flashes(dt);
    gliding || stoat.is_flashing()
}

/// Whether any scroll glide, reload flash, or reveal flash is still running.
#[cfg(any(test, feature = "test-support"))]
pub fn animating(stoat: &Stoat) -> bool {
    stoat.is_animating()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A launch resolves the mouse capture policy before the UI thread starts,
    /// then builds the settings, keymap and theme pool, and a config reload
    /// builds them again. Each reads the 55 KB source, so each parsing it
    /// separately puts milliseconds between the launch and its first frame.
    #[test]
    fn every_caller_of_the_embedded_config_reads_one_parse() {
        assert!(
            std::ptr::eq(embedded_config(), embedded_config()),
            "the defaults are parsed once and shared from there on",
        );
    }

    #[test]
    fn the_repository_root_keeps_the_workspace_roots_spelling() {
        let cases = [
            ("/repo/sub", Some("/repo/"), "/repo"),
            ("/repo", Some("/repo"), "/repo"),
            ("/link/sub", Some("/real"), "/link/sub"),
            ("/repo/sub", None, "/repo/sub"),
        ];
        let roots: Vec<PathBuf> = cases
            .iter()
            .map(|&(root, workdir, _)| repo_tree_root(Path::new(root), workdir.map(Path::new)))
            .collect();
        let expected: Vec<PathBuf> = cases
            .iter()
            .map(|&(_, _, tree)| PathBuf::from(tree))
            .collect();
        assert_eq!(roots, expected);
    }

    /// A cold build queues every shard at once, so the count never engages and
    /// one turn merges the whole thing. The time bound is what ends that turn,
    /// and it has to end it on its own rather than only alongside the count.
    ///
    /// The bound is read here rather than driven through a drain, since a wall
    /// clock does not advance on command, and eight milliseconds of real
    /// merging ties the answer to how fast the machine is.
    #[test]
    fn an_index_turn_ends_on_either_bound() {
        let under = INDEX_DRAIN_BUDGET - std::time::Duration::from_millis(1);

        assert!(
            !index_turn_spent(INDEX_DRAIN_CAP - 1, under),
            "inside both bounds the turn continues",
        );
        assert!(
            index_turn_spent(INDEX_DRAIN_CAP, under),
            "the count ends a turn of updates too cheap for the clock to see",
        );
        assert!(
            index_turn_spent(1, INDEX_DRAIN_BUDGET),
            "and the time ends a turn of one update the count would let run on",
        );
    }

    /// Watches are registered per directory, so which directories get one is
    /// the whole question. A recursive watch on the root covered `target/`,
    /// `node_modules/`, and the object store, which on a built repo is most of
    /// the tree and enough to exhaust the platform's watch limit.
    ///
    /// Stated as the watch set rather than as events, since whether a write
    /// under an unwatched directory reports anything is the platform's
    /// behavior rather than this code's.
    #[test]
    fn workspace_watches_cover_the_source_tree_and_the_git_refs() {
        use crate::host::{FakeFs, FakeFsWatcher};

        let fs = FakeFs::new();
        fs.insert_files([
            ("/repo/src/a.rs", "fn a() {}".as_bytes()),
            ("/repo/src/deep/b.rs", "fn b() {}".as_bytes()),
            ("/repo/target/debug/gen.rs", "gen".as_bytes()),
            ("/repo/node_modules/pkg/i.js", "js".as_bytes()),
            ("/repo/.git/refs/heads/main", "sha".as_bytes()),
            ("/repo/.git/refs/heads/lee/topic", "sha".as_bytes()),
            ("/repo/.git/objects/ab/cdef", "obj".as_bytes()),
            ("/side/.git", "gitdir: /repo/.git/worktrees/side".as_bytes()),
            ("/side/src/a.rs", "fn a() {}".as_bytes()),
        ]);
        let watches = |root: &str, own: &str| {
            let watcher = FakeFsWatcher::new();
            let git_dirs = GitDirs {
                own: PathBuf::from(own),
                common: PathBuf::from("/repo/.git"),
            };
            watch_workspace_dirs(&fs, &watcher, Path::new(root), &git_dirs);
            (watcher.watched_paths(), watcher.recursive_paths())
        };

        assert_eq!(
            watches("/repo", "/repo/.git"),
            (
                vec![
                    PathBuf::from("/repo"),
                    PathBuf::from("/repo/.git"),
                    PathBuf::from("/repo/.git/refs"),
                    PathBuf::from("/repo/src"),
                    PathBuf::from("/repo/src/deep"),
                ],
                vec![PathBuf::from("/repo/.git/refs")],
            ),
            "the source tree, .git flat for HEAD and the index, and the whole \
                 refs tree for every branch tip, with nothing from a built tree or \
                 the object store",
        );
        assert_eq!(
            watches("/side", "/repo/.git/worktrees/side"),
            (
                vec![
                    PathBuf::from("/repo/.git"),
                    PathBuf::from("/repo/.git/refs"),
                    PathBuf::from("/repo/.git/worktrees/side"),
                    PathBuf::from("/side"),
                    PathBuf::from("/side/src"),
                ],
                vec![PathBuf::from("/repo/.git/refs")],
            ),
            "a linked worktree should watch its own git directory and the branches it shares",
        );
    }

    /// A directory can leave between the walk that lists it and its watch.
    #[test]
    fn a_directory_without_a_watch_leaves_a_gap_while_it_stands() {
        use crate::host::{FakeFs, FakeFsWatcher};

        let whole = ["/other", "/repo/src", "/repo/.git/refs", "/gone/.git"].map(|failing| {
            let fs = FakeFs::new();
            fs.insert_files([
                ("/repo/src/a.rs", "fn a() {}"),
                ("/repo/.git/refs/heads/main", "sha"),
            ]);
            let watcher = FakeFsWatcher::new();
            watcher.fail_watches_of(failing);
            let git_dirs = GitDirs {
                own: PathBuf::from("/gone/.git"),
                common: PathBuf::from("/repo/.git"),
            };
            watch_workspace_dirs(&fs, &watcher, Path::new("/repo"), &git_dirs).1
        });

        assert_eq!(whole, [true, false, false, true]);
    }

    /// A directory that arrives before the one around it has a watch raises no
    /// event, and a walk that read that one before has missed it.
    #[test]
    fn a_directory_that_arrives_among_the_watches_gets_one() {
        use crate::host::{FakeFs, FakeFsWatcher};

        let fs = Arc::new(FakeFs::new());
        fs.insert_files([
            ("/repo/src/a.rs", "fn a() {}"),
            ("/repo/.git/refs/heads/main", "sha"),
        ]);
        let watcher = FakeFsWatcher::new();
        watcher.set_watch_hook(Box::new({
            let fs = fs.clone();
            move |dir| {
                if dir == Path::new("/repo/src") {
                    fs.insert_file("/repo/src/young/b.rs", "fn b() {}");
                }
            }
        }));
        let git_dirs = GitDirs {
            own: PathBuf::from("/repo/.git"),
            common: PathBuf::from("/repo/.git"),
        };
        watch_workspace_dirs(&*fs, &watcher, Path::new("/repo"), &git_dirs);

        let watched = [
            "/repo",
            "/repo/.git",
            "/repo/.git/refs",
            "/repo/src",
            "/repo/src/young",
        ];
        assert_eq!(watcher.watched_paths(), watched.map(PathBuf::from));
    }

    /// The job that watches a tree knows nothing of a directory that arrives
    /// while it runs.
    #[test]
    fn an_unwatched_directory_outlasts_the_job_that_watches_its_tree() {
        use crate::host::{FakeFs, FakeFsWatcher, FakeGit};
        use stoat_scheduler::TestScheduler;

        let whole = [false, true].map(|unwatched| {
            let scheduler = Arc::new(TestScheduler::new());
            let mut stoat = Stoat::new(scheduler.executor(), Settings::default(), "/repo".into());
            let git = FakeGit::new();
            git.add_repo("/repo");
            stoat.set_git_host(Arc::new(git));
            stoat.set_fs_host(Arc::new(FakeFs::new()));
            stoat.set_fs_watch_host(Arc::new(FakeFsWatcher::new()));

            scheduler.hold_blocking();
            stoat.watch_active_root();
            if unwatched {
                stoat.note_unwatched_directory();
            }
            scheduler.run_held_blocking();
            stoat.root_is_watched()
        });

        assert_eq!(whole, [true, false]);
    }

    #[test]
    fn spinner_phase_advances_and_wraps() {
        assert_eq!(spinner_phase(0.0), 0);
        assert_eq!(spinner_phase(0.05), 0, "within the first frame window");
        assert_eq!(spinner_phase(0.15), 1, "second frame");
        assert_eq!(spinner_phase(0.95), 9, "last frame of the cycle");
        assert_eq!(spinner_phase(1.05), 0, "wraps to the first frame");
        assert_eq!(spinner_phase(1.15), 1);
    }

    /// The config error status names the error that starts first, by its line,
    /// and counts the rest.
    #[test]
    fn the_config_error_status_names_the_earliest_error_and_counts_the_rest() {
        let source = "line one\nline two\nline three";
        let errors = [
            stoat_config::ParseError::new(20..21, "later"),
            stoat_config::ParseError::new(12..13, "earlier"),
        ];
        assert_eq!(
            [
                config_error_status(source, &errors),
                config_error_status(source, &errors[..1]),
            ],
            ["config.stcfg:2: earlier (+1 more)", "config.stcfg:3: later"],
        );
    }

    #[test]
    fn update_effect_merge_keeps_most_urgent() {
        let none = UpdateEffect::None;
        let redraw = UpdateEffect::Redraw;
        let quit = UpdateEffect::Quit;
        assert_eq!(none.merge(redraw), redraw);
        assert_eq!(redraw.merge(none), redraw);
        assert_eq!(redraw.merge(quit), quit);
        assert_eq!(quit.merge(redraw), quit);
        assert_eq!(none.merge(none), none);
    }
}
