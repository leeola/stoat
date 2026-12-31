pub mod apc;
pub mod editor;
pub mod keys;

pub use crate::render::draw_type_at_full_cell;
use crate::{
    agent_ipc::AgentControl,
    app::{Stoat, UpdateEffect},
    buffer::BufferId,
    buffer_lifecycle::OPEN_SYNC_MAX_BYTES,
    display_map::GutterNumbering,
    event_loop::EventLoop,
    host::{Database, DuckError, DuckHost, FsHost},
    keymap::resolve_config_action,
    keymap_state::arg_as_str,
    lsp::registry::ServerSelector,
    multi_buffer::ShownRange,
    term_session::TermId,
    window::{MAIN_WINDOW, WindowId},
};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use flate2::{Compression, read::GzEncoder};
use futures::FutureExt;
use ratatui::{
    buffer::Buffer,
    style::{Color, Modifier},
};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    fmt::Write,
    io::Read,
    sync::Arc,
    time::Duration,
};
use stoat_config::{Settings, TabBarMode};
use stoat_scheduler::TestScheduler;
use stoatty_protocol::{PROTOCOL_VERSION, command, window_ipc::WindowIpcEvent};
use tokio::sync::{Notify, oneshot};
use unicode_width::UnicodeWidthStr;

pub struct Frame {
    pub number: usize,
    pub actions: Vec<String>,
    pub mode: String,
    pub size: (u16, u16),
    pub pane_count: usize,
    /// 1-based position of the focused pane in visual traversal order
    /// (left-to-right, top-to-bottom).
    pub focused_pane: usize,
    pub content: String,
}

const DEFAULT_WIDTH: u16 = 80;
const DEFAULT_HEIGHT: u16 = 24;

/// `(sha, message, files)` triple consumed by [`TestHarness::seed_linear_history`].
/// `files` is itself a slice of `(rel_path, content)` pairs.
pub type CommitSpec<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);

/// Passes [`TestHarness::settle`] allows before it calls the run loop stuck.
///
/// A pump reports progress only while it has work left, so a settle converges in
/// a handful of passes: three is the most any test in this crate needs. A pump
/// that respawns the work it just finished never converges, and without a cap
/// that hangs the whole test binary rather than failing one test.
const SETTLE_MAX_PASSES: usize = 1000;

/// The moment a list that [`TestHarness::open_commits`] opens measures its
/// commits' ages against, in unix epoch seconds.
///
/// Three days and an hour past the time the fake repo dates its first commit
/// to, so the age column reads the same on every run rather than drifting with
/// the wall clock the test clock starts at.
pub const COMMITS_NOW_EPOCH: i64 = 1_700_000_000 + 3 * 86_400 + 3_600;

/// The rows of a [`large_text`] above its last one.
///
/// They hold 64 bytes each, so the last row starts at [`OPEN_SYNC_MAX_BYTES`].
pub const LARGE_TEXT_ROWS: u32 = (OPEN_SYNC_MAX_BYTES / 64) as u32;

/// The paths that lead to `/repo/sub/b.rs` once [`TestHarness::stage_links`]
/// ran.
///
/// The first is the file's own path. The others go through a link beside the
/// file, a link to its folder, and a link to the repository's folder.
pub const LINKED_PATHS: [&str; 4] = [
    "/repo/sub/b.rs",
    "/repo/sub/link.rs",
    "/repo/dlink/b.rs",
    "/alias/sub/b.rs",
];

/// The links of [`TestHarness::stage_links`] that lead to no file of `/repo`,
/// one to a file elsewhere and one nowhere.
pub const STRAY_LINKS: [&str; 2] = ["/repo/far.rs", "/repo/gone.rs"];

/// A Cmd that [`TestHarness::submit_run`] started, and the fake session its
/// process runs on.
pub struct CmdHandle {
    pub cmd: crate::run::CmdId,
    pub session: Arc<crate::host::FakeTerminalSession>,
}

pub struct TestHarness {
    pub stoat: Stoat,
    scheduler: Arc<TestScheduler>,
    pub fake_fs: Arc<crate::host::FakeFs>,
    pub(crate) fake_fs_watcher: Arc<crate::host::FakeFsWatcher>,
    pub fake_git: Arc<crate::host::FakeGit>,
    pub fake_duck: Arc<crate::host::MemoryDuckHost>,
    /// The DuckDB host installed on [`Stoat`], which opens the databases of
    /// [`Self::fake_duck`] and makes their files in [`Self::fake_fs`].
    duck_host: Arc<FileMakingDuck>,
    pub(crate) fake_env: Arc<crate::host::FakeEnv>,
    pub(crate) fake_lsp: Arc<crate::host::FakeLsp>,
    pub(crate) fake_clipboard: Arc<crate::host::FakeClipboard>,
    pub(crate) fake_terminal: Arc<crate::host::FakeTerminalSession>,
    pub(crate) fake_terminal_host: Arc<crate::host::FakeTerminalHost>,
    pub fake_shell: Arc<crate::host::FakeShell>,
    frames: Vec<Frame>,
    /// The last capture of each Extended Window, apart from [`Self::frames`].
    window_frames: BTreeMap<WindowId, Frame>,
    last_buffer: Option<Buffer>,
    step: usize,
    sub_frame: usize,
    /// When set, the on-drop [`TestHarness::assert_no_real_io`] check is skipped
    /// for a test that deliberately installed a different host.
    host_swap_allowed: std::cell::Cell<bool>,
}

/// A bare 80x24 [`Stoat`] with no fake hosts installed.
///
/// The lighter counterpart to [`TestHarness`], for tests that only dispatch
/// actions and read editor state, with no file, git, or LSP interaction to
/// fake. The resize is what gives the panes an area to lay out in.
pub fn stoat() -> Stoat {
    draw_type_at_full_cell();
    let scheduler = Arc::new(TestScheduler::new());
    let mut stoat = Stoat::new(
        scheduler.executor(),
        Settings::default(),
        std::path::PathBuf::new(),
    );
    stoat.update(Event::Resize(80, 24));
    stoat
}

/// A bare [`Stoat`] rooted at `git_root`, with persistence off, beside the
/// scheduler that runs its tasks.
///
/// For the tests that drive background work such as an index build by hand,
/// through `run_until_parked` and `advance_clock`. It sends no resize, unlike
/// [`stoat`].
pub fn stoat_rooted(git_root: &str) -> (Stoat, Arc<TestScheduler>) {
    draw_type_at_full_cell();
    let scheduler = Arc::new(TestScheduler::new());
    let mut stoat = Stoat::new(
        scheduler.executor(),
        Settings::default(),
        std::path::PathBuf::from(git_root),
    );
    stoat.persistence_disabled = true;
    (stoat, scheduler)
}

/// A text too large to read on the run loop, whose last row is `last`.
pub fn large_text(last: &str) -> String {
    let row = "x".repeat(63) + "\n";
    row.repeat(LARGE_TEXT_ROWS as usize) + last + "\n"
}

/// `bytes` as one gzip member, for a test that opens a compressed file.
pub fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    GzEncoder::new(bytes, Compression::default())
        .read_to_end(&mut out)
        .expect("gzip encodes in memory");
    out
}

impl TestHarness {
    fn new(width: u16, height: u16) -> Self {
        Self::new_with_settings(width, height, Settings::default())
    }

    pub fn new_with_settings(width: u16, height: u16, mut settings: Settings) -> Self {
        draw_type_at_full_cell();
        // The harness frames keep the top row for the panes until a second tab
        // opens, so their snapshots and row arithmetic hold under the shipped
        // `always`. A test that names a mode keeps it, since these settings
        // layer over the shipped config.
        settings.ui_tab_bar.get_or_insert(TabBarMode::Auto);
        let scheduler = Arc::new(TestScheduler::new());
        let executor = scheduler.executor();
        let fake_fs = Arc::new(crate::host::FakeFs::new());
        let fake_fs_watcher = Arc::new(crate::host::FakeFsWatcher::new());
        fake_fs_watcher.install_on(&fake_fs);
        let fake_git = Arc::new(crate::host::FakeGit::new());
        let fake_duck = Arc::new(crate::host::MemoryDuckHost::new());
        let duck_host = Arc::new(FileMakingDuck {
            duck: fake_duck.clone(),
            fs: fake_fs.clone(),
        });
        let fake_env = Arc::new(crate::host::FakeEnv::new());
        let fake_lsp = Arc::new(crate::host::FakeLsp::new());
        fake_lsp.set_executor(executor.clone());
        let fake_clipboard = Arc::new(crate::host::FakeClipboard::new());
        let fake_terminal = Arc::new(crate::host::FakeTerminalSession::new());
        let fake_terminal_host =
            Arc::new(crate::host::FakeTerminalHost::new(fake_terminal.clone()));
        let fake_shell = Arc::new(crate::host::FakeShell::new());
        let mut stoat = Stoat::new(executor, settings, std::path::PathBuf::new());
        stoat.persistence_disabled = true;
        // Stands in for the ident handshake a real session runs, so tests and
        // their APC snapshots see the rich output a stoatty session produces
        // rather than the foreign-terminal fallback. A test of that fallback
        // clears this.
        stoat.stoatty = true;
        stoat.active_workspace_mut().name = String::new();
        stoat.set_fs_host(fake_fs.clone());
        stoat.set_fs_watch_host(fake_fs_watcher.clone());
        stoat.set_git_host(fake_git.clone());
        stoat.set_duck_host(duck_host.clone());
        stoat.table_clock = None;
        stoat.set_env_host(fake_env.clone());
        stoat.set_lsp_host(fake_lsp.clone());
        stoat.set_clipboard_host(fake_clipboard.clone());
        stoat.terminal_host = fake_terminal_host.clone();
        stoat.set_shell_host(fake_shell.clone());
        stoat.update(Event::Resize(width, height));

        let mut harness = Self {
            stoat,
            scheduler,
            fake_fs,
            fake_fs_watcher,
            fake_git,
            fake_duck,
            duck_host,
            fake_env,
            fake_lsp,
            fake_clipboard,
            fake_terminal,
            fake_terminal_host,
            fake_shell,
            frames: Vec::new(),
            window_frames: BTreeMap::new(),
            last_buffer: None,
            step: 0,
            sub_frame: 0,
            host_swap_allowed: std::cell::Cell::new(false),
        };
        harness.capture("resize");
        harness
    }

    /// Expose the [`crate::host::FakeFs`] backing this harness so tests can
    /// seed file content directly. All open-file / read paths through
    /// [`Stoat`] route through this handle.
    pub fn fake_fs(&self) -> &Arc<crate::host::FakeFs> {
        &self.fake_fs
    }

    /// Expose the [`crate::host::FakeFsWatcher`] backing this
    /// harness. Already paired with `fake_fs()` via
    /// [`crate::host::FakeFsWatcher::install_on`], so writes through
    /// the fake fs auto-emit `Modified` events on watched paths;
    /// tests can also call `inject` directly for create/remove/rename
    /// scenarios.
    pub fn fake_fs_watcher(&self) -> &Arc<crate::host::FakeFsWatcher> {
        &self.fake_fs_watcher
    }

    /// Seed a fixture file into the fake filesystem at `path` with the
    /// given `contents`. Convenience over `fake_fs().insert_file(...)` for
    /// the common test pattern of pre-populating one file before driving
    /// the harness; see [`crate::host::FakeFs::insert_file`] for the
    /// underlying semantics including ancestor-directory creation.
    pub fn seed_fixture(&self, path: impl AsRef<std::path::Path>, contents: impl AsRef<[u8]>) {
        self.fake_fs.insert_file(path, contents);
    }

    /// Expose the [`crate::host::FakeGit`] backing this harness. Use its
    /// `add_repo(...).with_fs(&self.fake_fs)` to populate a repository plus
    /// working-tree state for review-mode tests.
    pub fn fake_git(&self) -> &Arc<crate::host::FakeGit> {
        &self.fake_git
    }

    /// Expose the [`crate::host::FakeEnv`] backing this harness so tests
    /// can seed env-var values before driving code that reads them
    /// through `stoat.env_host()`.
    pub fn fake_env(&self) -> &Arc<crate::host::FakeEnv> {
        &self.fake_env
    }

    /// Expose the [`crate::host::FakeLsp`] backing this harness so
    /// tests can seed hovers, completions, definitions, diagnostics,
    /// etc. before driving code that reads them through
    /// `crate::lsp::hosts::lsp_host(stoat)`.
    pub fn fake_lsp(&self) -> &Arc<crate::host::FakeLsp> {
        &self.fake_lsp
    }

    /// Install an additional named [`crate::host::FakeLsp`] serving `language`,
    /// returning it so the test can seed and inspect it.
    ///
    /// The default sole fake from [`Self::fake_lsp`] stays, but the named servers
    /// take priority for buffers of `language`, because document sync and feature
    /// routing prefer per-language clients over the sole host. A test can thus run
    /// several servers against one language. Install order is routing priority.
    pub fn install_lsp_server(&mut self, language: &str, name: &str) -> Arc<crate::host::FakeLsp> {
        let fake = Arc::new(crate::host::FakeLsp::new());
        fake.set_executor(self.scheduler.executor());
        self.stoat
            .lsp_registry
            .insert(name.to_string(), fake.clone());
        self.stoat
            .lsp_registry
            .push_selector(language, ServerSelector::all(name.to_string()));
        fake
    }

    /// Drives a notification drain so tests that pushed onto
    /// [`crate::host::FakeLsp`] before any `update` event still see
    /// the dispatched state in the next snapshot.
    pub fn drain_lsp(&mut self) {
        crate::lsp::drain::drain_lsp_notifications(&mut self.stoat);
    }

    /// Expose the [`crate::host::FakeClipboard`] backing this harness
    /// so tests can read writes that flowed through
    /// `stoat.clipboard_host()`.
    pub fn fake_clipboard(&self) -> &Arc<crate::host::FakeClipboard> {
        &self.fake_clipboard
    }

    /// Expose the [`crate::host::FakeTerminalSession`] the harness installs as
    /// the default terminal host, so tests can read the bytes the run shell
    /// and terminal panes wrote to their PTY.
    pub fn fake_terminal(&self) -> &Arc<crate::host::FakeTerminalSession> {
        &self.fake_terminal
    }

    /// Expose the [`crate::host::FakeTerminalHost`] backing this harness so tests
    /// can read the [`crate::host::SpawnArgs`] of terminal spawns via its
    /// `spawns()`, asserting what program and arguments a spawn resolved to.
    pub fn fake_terminal_host(&self) -> &Arc<crate::host::FakeTerminalHost> {
        &self.fake_terminal_host
    }

    /// Assert that every host installed on [`Stoat`] still points at the
    /// fake originally constructed by this harness. Detects test code that
    /// swaps a real host (e.g. [`crate::host::LocalFs`]) back in via the public
    /// `set_*_host` setters or a direct field assignment. Comparison is by `Arc`
    /// allocation pointer, so a fresh fake of the same type would still trigger
    /// the panic.
    ///
    /// Runs automatically on every harness drop, so a test never has to call it
    /// explicitly. A test that installs a different host on purpose opts out
    /// with [`Self::allow_host_swap`].
    ///
    /// Does not detect direct `std::fs::*` / `std::env::*` calls in production
    /// code that bypass the `*Host` traits entirely. The clippy disallowed-
    /// methods lint on the `stoat` crate forbids those at their call sites.
    pub fn assert_no_real_io(&self) {
        fn alloc_ptr<T: ?Sized>(arc: &Arc<T>) -> *const () {
            Arc::as_ptr(arc) as *const ()
        }
        assert_eq!(
            alloc_ptr(&self.stoat.fs_host),
            alloc_ptr(&self.fake_fs),
            "FsHost was replaced during the test; real filesystem IO may have escaped"
        );
        assert_eq!(
            alloc_ptr(&self.stoat.fs_watch_host),
            alloc_ptr(&self.fake_fs_watcher),
            "FsWatchHost was replaced during the test; real filesystem watches may have escaped"
        );
        assert_eq!(
            alloc_ptr(&self.stoat.env_host),
            alloc_ptr(&self.fake_env),
            "EnvHost was replaced during the test; real env reads may have escaped"
        );
        assert_eq!(
            alloc_ptr(&self.stoat.git_host),
            alloc_ptr(&self.fake_git),
            "GitHost was replaced during the test; real git operations may have escaped"
        );
        assert_eq!(
            alloc_ptr(&self.stoat.duck_host),
            alloc_ptr(&self.duck_host),
            "DuckHost was replaced during the test; a real database may have been opened"
        );
        assert_eq!(
            alloc_ptr(&crate::lsp::hosts::lsp_host(&self.stoat)),
            alloc_ptr(&self.fake_lsp),
            "LspHost was replaced during the test; real LSP traffic may have escaped"
        );
        assert_eq!(
            alloc_ptr(&self.stoat.clipboard_host),
            alloc_ptr(&self.fake_clipboard),
            "ClipboardHost was replaced during the test; real clipboard writes may have escaped"
        );
        assert_eq!(
            alloc_ptr(&self.stoat.terminal_host),
            alloc_ptr(&self.fake_terminal_host),
            "TerminalHost was replaced during the test; real PTY spawns may have escaped"
        );
        assert_eq!(
            alloc_ptr(&self.stoat.shell_host),
            alloc_ptr(&self.fake_shell),
            "ShellHost was replaced during the test; real shell commands may have escaped"
        );
    }

    /// Opt out of the on-drop [`Self::assert_no_real_io`] check for a test that
    /// deliberately installs a different host, such as [`crate::host::NoopLsp`]
    /// to model "no server configured" or a fresh terminal host it inspects.
    pub fn allow_host_swap(&self) {
        self.host_swap_allowed.set(true);
    }

    /// Stage a working-tree review scenario in one call.
    ///
    /// Registers `workdir` as the active workspace's `git_root`, populates
    /// the fake git repo with HEAD content for each `(rel_path, head, working)`
    /// tuple, and writes the working version into the fake filesystem so
    /// the review handler reads consistent state. Every entry must have
    /// `head != working`: equal content is not a change and would silently
    /// produce a review with zero hunks.
    pub fn stage_review_scenario(
        &mut self,
        workdir: impl Into<std::path::PathBuf>,
        files: &[(&str, &str, &str)],
    ) {
        let workdir = workdir.into();
        self.stoat.active_workspace_mut().git_root = workdir.clone();
        let mut builder = self.fake_git.add_repo(workdir).with_fs(&self.fake_fs);
        for (rel, head, working) in files {
            builder.modified(rel, head, working);
        }
    }

    /// Lay the links of [`LINKED_PATHS`] and [`STRAY_LINKS`] in and around the
    /// repository at `/repo`.
    ///
    /// HEAD holds each link of the repository as git does, as the path that it
    /// points at.
    pub fn stage_links(&mut self) {
        self.fake_fs.insert_file("/far/b.rs", "far\n");
        self.fake_fs.insert_symlink("/alias", "/repo");

        let mut repo = self.fake_git.add_repo("/repo");
        for (link, target) in [
            ("sub/link.rs", "b.rs"),
            ("dlink", "sub"),
            ("far.rs", "/far/b.rs"),
            ("gone.rs", "nowhere.rs"),
        ] {
            self.fake_fs
                .insert_symlink(std::path::Path::new("/repo").join(link), target);
            repo.head_file(link, target);
        }
    }

    /// Seed a repo where `old_rel` moved to `new_rel`, the way `git mv` leaves
    /// it. HEAD holds `head` under the old path only, and the working tree
    /// holds `working` at the new one.
    ///
    /// Pass the same text for both to model a pure move. Pass different text to
    /// model a move that also edits.
    pub fn stage_rename_scenario(
        &mut self,
        workdir: impl Into<std::path::PathBuf>,
        old_rel: &str,
        new_rel: &str,
        head: &str,
        working: &str,
    ) {
        let workdir = workdir.into();
        self.stoat.active_workspace_mut().git_root = workdir.clone();
        let new_abs = workdir.join(new_rel);
        self.fake_git
            .add_repo(workdir)
            .with_fs(&self.fake_fs)
            .renamed(old_rel, new_rel, head);
        self.fake_fs.insert_file(&new_abs, working.as_bytes());
    }

    /// Seed a repo where each file carries distinct HEAD, INDEX (staged), and
    /// working-tree text, so a diff populated over it distinguishes staged
    /// from unstaged hunks. Tuple order is `(rel, head, index, working)`.
    pub fn stage_index_scenario(
        &mut self,
        workdir: impl Into<std::path::PathBuf>,
        files: &[(&str, &str, &str, &str)],
    ) {
        let workdir = workdir.into();
        self.stoat.active_workspace_mut().git_root = workdir.clone();
        let mut builder = self.fake_git.add_repo(workdir).with_fs(&self.fake_fs);
        for (rel, head, index, working) in files {
            builder.head_file(rel, head);
            builder.index_file(rel, index);
            builder.unstaged_file(rel, working);
        }
    }

    /// Variant of [`Self::stage_review_scenario`] that additionally seeds
    /// pre-existing staged files into the fake git repo. Modified files
    /// populate HEAD + unstaged working-tree state; staged entries are
    /// marked staged in the index without a HEAD record.
    pub fn stage_review_scenario_with_staged(
        &mut self,
        workdir: impl Into<std::path::PathBuf>,
        modified: &[(&str, &str, &str)],
        staged: &[(&str, &str)],
    ) {
        let workdir = workdir.into();
        self.stoat.active_workspace_mut().git_root = workdir.clone();
        let mut builder = self.fake_git.add_repo(workdir).with_fs(&self.fake_fs);
        for (rel, head, working) in modified {
            builder.modified(rel, head, working);
        }
        for (rel, working) in staged {
            builder.staged_file(rel, working);
        }
    }

    /// Open a review over a list of agent-proposed edits without touching git.
    /// Each entry is `(rel_path, base_text, proposed_text)`.
    pub fn open_agent_edit_review(&mut self, edits: &[(&str, &str, &str)]) {
        use std::sync::Arc;
        let action = stoat_action::OpenReviewAgentEdits {
            edits: edits
                .iter()
                .map(|(p, base, proposed)| stoat_action::AgentEdit {
                    path: std::path::PathBuf::from(p),
                    base_text: Arc::new((*base).to_string()),
                    proposed_text: Arc::new((*proposed).to_string()),
                })
                .collect(),
        };
        crate::action_handlers::dispatch(&mut self.stoat, &action);
    }

    /// Enter commits mode against `workdir`. Updates the active
    /// workspace's `git_root` so the handler finds the fake repo, then
    /// dispatches `OpenCommits` and settles any async page/preview
    /// loads so the next snapshot sees resolved state.
    ///
    /// The list measures its ages against [`COMMITS_NOW_EPOCH`].
    pub fn open_commits(&mut self, workdir: impl Into<std::path::PathBuf>) {
        let workdir = workdir.into();
        self.stoat.active_workspace_mut().git_root = workdir;
        crate::action_handlers::dispatch(&mut self.stoat, &stoat_action::OpenCommits);
        if let Some(list) = self.stoat.active_workspace_mut().focused_commits_mut() {
            list.now_epoch = COMMITS_NOW_EPOCH;
        }
        self.settle();
        self.capture("open_commits");
    }

    /// Turn the focused pane into a changes view over the view it shows,
    /// widened as a full-window screen, with its stack listed.
    ///
    /// `covered_diff` records that the covered editor showed the diff view, so
    /// a close returns to it. The tally and the excerpts' diff maps are still
    /// on the pool, so a test settles when it wants the excerpts folded.
    pub fn cover_with_diff_changes(
        &mut self,
        covered_diff: bool,
    ) -> crate::diff_changes::DiffChangesId {
        let ws = self.stoat.active_workspace_mut();
        let focus = ws.panes.focus();
        let pane = ws.panes.pane(focus);
        let (covered, viewport_rows) = (pane.view.clone(), usize::from(pane.area.height));
        let id = ws
            .diff_changes_views
            .insert(crate::diff_changes::DiffChangesState {
                covered: Some(covered),
                covered_diff,
                viewport_rows,
                ..Default::default()
            });
        ws.panes.pane_mut(focus).view = crate::pane::View::DiffChanges(id);
        ws.panes.widen(focus);
        crate::diff_changes::pump_diff_changes_stack(&mut self.stoat);
        id
    }

    pub fn with_size(width: u16, height: u16) -> Self {
        Self::new(width, height)
    }

    pub fn with_settings(settings: Settings) -> Self {
        Self::new_with_settings(DEFAULT_WIDTH, DEFAULT_HEIGHT, settings)
    }

    pub fn open_file(&mut self, path: &std::path::Path) {
        self.stoat.open_file(path);
        self.capture("open_file");
    }

    /// Seed two files and open them in two panes, `left` in the first pane and
    /// `right` in a split to its right, which holds the focus.
    ///
    /// Each argument is a `(path, text)` pair.
    pub fn open_side_by_side(&mut self, left: (&str, &str), right: (&str, &str)) {
        self.fake_fs.insert_file(left.0, left.1);
        self.fake_fs.insert_file(right.0, right.1);
        self.open_file(std::path::Path::new(left.0));
        self.type_action("SplitRight()");
        self.open_file(std::path::Path::new(right.0));
    }

    pub fn type_keys(&mut self, seq: &str) {
        self.step += 100;
        self.sub_frame = 0;

        for key in parse_keys(seq) {
            let desc = key_description(&key);
            if self.stoat.update(Event::Key(key)) == UpdateEffect::Redraw {
                self.maybe_capture(&desc);
            }
        }
    }

    /// Send each char of `text` as an individual `Char(c)` KeyEvent. Bypasses
    /// `parse_keys`, so chars like `-`, `:`, `/` that have special meaning in
    /// the key-token grammar are typed literally.
    pub fn type_text(&mut self, text: &str) {
        self.step += 100;
        self.sub_frame = 0;
        for ch in text.chars() {
            let key = KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE);
            let desc = key_description(&key);
            if let UpdateEffect::Redraw = self.stoat.update(Event::Key(key)) {
                self.maybe_capture(&desc);
            }
        }
    }

    pub fn tick(&mut self) -> bool {
        self.scheduler.tick()
    }

    /// How many spawned tasks are queued and not yet run.
    ///
    /// For a task a test must not run at all, such as one whose future needs a
    /// real Tokio reactor, this is what says whether it was spawned.
    pub fn pending_runnables(&self) -> usize {
        self.scheduler.pending_runnables()
    }

    /// How many jobs the app has handed to the blocking pool.
    ///
    /// The scheduler runs them inline here, so a job's effects are the same as a
    /// spawned future's. This is the only way a test tells apart work that was
    /// kept off the run loop from work that was not.
    pub fn blocking_calls(&self) -> usize {
        self.scheduler.blocking_calls()
    }

    /// Queue later blocking jobs instead of running them inline, until
    /// [`Self::run_held_blocking`] runs them.
    pub fn hold_blocking(&self) {
        self.scheduler.hold_blocking();
    }

    /// Run the held blocking jobs, and run later ones inline again.
    pub fn run_held_blocking(&self) {
        self.scheduler.run_held_blocking();
    }

    /// [`Self::run_held_blocking`] from the job at `first` on, with what was
    /// scheduled before it at the end.
    pub fn run_held_blocking_from(&self, first: usize) {
        self.scheduler.run_held_blocking_from(first);
    }

    /// Put an empty file at `path` right before its directory gets a watch, as
    /// another program can do while the watches of a tree are made. No event
    /// tells of it, and a walk that read the directory before has missed it.
    pub fn make_file_among_watches(&self, path: impl Into<std::path::PathBuf>) {
        let (fs, path) = (self.fake_fs().clone(), path.into());
        self.fake_fs_watcher().set_watch_hook(Box::new(move |dir| {
            if path.parent() == Some(dir) {
                fs.insert_file(&path, "");
            }
        }));
    }

    /// Advance the fake clock by `duration`, firing every timer that
    /// expires inside the window, then settle the harness so any pending
    /// commit produced by those wake-ups is routed through the main dispatch
    /// path before returning.
    pub fn advance_clock(&mut self, duration: Duration) {
        self.scheduler.advance_clock(duration);
        self.settle();
    }

    /// Poll every spawned task to suspension without driving the pumps.
    ///
    /// For a test that wants a background job finished and then drives the
    /// pump that takes its result itself, so the pump's own answer is the
    /// test's to read rather than one [`Self::settle`] already consumed.
    pub fn run_until_parked(&mut self) {
        self.scheduler.run_until_parked();
    }

    /// Run the scheduler to rest and report whether that woke `notify`.
    ///
    /// A wake from before the run is drained first, so only a task that lands
    /// during the run counts. A test polls a task before it lands and then
    /// asks this whether the landing asks for the pass that collects it.
    pub fn wakes_when_parked(&mut self, notify: Arc<Notify>) -> bool {
        let _ = notify.notified().now_or_never();
        self.run_until_parked();
        notify.notified().now_or_never().is_some()
    }

    /// Drive the scheduler and async pump pipeline to a fixed point. After
    /// returning, every spawned task has been polled to suspension, every
    /// notification that a PTY reader queued has been handled as the run loop
    /// handles it, and every queued pump result has been routed through the
    /// main dispatch path.
    pub fn settle(&mut self) {
        for _ in 0..SETTLE_MAX_PASSES {
            self.scheduler.run_until_parked();
            let handled = self.stoat.handle_queued_pty();
            if !self.stoat.drive_pumps() && !handled {
                return;
            }
        }
        panic!(
            "settle did not converge in {SETTLE_MAX_PASSES} passes: a pump keeps reporting \
             progress, which usually means one respawns the work it just finished"
        );
    }

    /// Want `buffer_id`'s hunks on the pool, as a diff open does, and settle
    /// until they land.
    pub fn settle_diff_map(&mut self, buffer_id: BufferId) {
        crate::action_handlers::review::ensure_diff_map(&mut self.stoat, buffer_id, None);
        self.settle();
    }

    /// Drive the background diff-populate job to completion for visible buffers.
    ///
    /// One pass spawns the blocking jobs, [`Self::settle`] runs them, and the
    /// second pass installs the resulting diff maps. Requires `diff_warm_auto`.
    pub fn settle_diff_jobs(&mut self) {
        // A diff waits out a settle window before it is spawned, so the first
        // drive only opens that window. The clock has to clear it before the
        // drive that spawns the job.
        self.stoat.drive_background();
        self.advance_clock(crate::workspace::diff::DIFF_SETTLE + Duration::from_millis(1));
        // Three, because the repo-wide tally is a job of its own: one pass
        // spawns it, and it lands a pass behind the per-buffer maps.
        for _ in 0..3 {
            self.stoat.drive_background();
            self.settle();
        }
    }

    pub fn snapshot(&mut self) -> &Frame {
        self.capture("snapshot");
        self.frames.last().expect("no frames captured")
    }

    /// Open an Extended Window named `name` of `cols` by `rows` cells, as
    /// `:window-new` opens one under a stoatty that gives each window a screen.
    ///
    /// The stoatty, its protocol and the window socket are set so the command
    /// passes [`Stoat::extended_windows_on`]. The window then takes the size
    /// report that stoatty sends for a window it opens, with the main window's
    /// cell pixels and display scale.
    pub fn open_window(&mut self, name: &str, cols: u16, rows: u16) -> WindowId {
        self.stoat.stoatty = true;
        self.stoat.stoatty_protocol = PROTOCOL_VERSION;
        self.stoat.window_ipc_connected = true;
        crate::action_handlers::dispatch(
            &mut self.stoat,
            &stoat_action::NewWindow {
                name: Some(name.to_owned()),
            },
        );

        let id = self.stoat.windows.by_name(name).expect("the window opened");
        let (cell, scale) = self.stoat.in_window(MAIN_WINDOW, |stoat| {
            (stoat.surface.cell_pixels, stoat.surface.display_scale)
        });
        crate::event_loop::deliver_window_event(
            &mut self.stoat,
            WindowIpcEvent::Resized {
                window: id.0,
                cols,
                rows,
                cell: cell.unwrap_or((0, 0)),
                scale: scale.map_or(0, |scale| (scale * 1000.0).round() as u32),
            },
        );
        id
    }

    /// Paint `window` from its own seat and capture the frame it shows.
    ///
    /// The window seated before the call is seated after it. Each window keeps
    /// its last capture apart from [`Self::frames`], so a window's capture never
    /// lands among the main window's.
    pub fn snapshot_window(&mut self, window: WindowId) -> &Frame {
        self.stoat.drive_background();
        let seated = self.stoat.windows.seated;
        self.stoat.seat_window(window);
        let buf = self.render_composited();
        let (pane_count, focused_pane) = self.pane_metadata();
        let mode = self.stoat.focused_mode().to_string();
        self.stoat.seat_window(seated);

        let frame = Frame {
            number: self.step + self.sub_frame,
            actions: vec!["snapshot_window".to_string()],
            mode,
            size: (buf.area.width, buf.area.height),
            pane_count,
            focused_pane,
            content: buffer_to_text(&buf),
        };
        self.window_frames.insert(window, frame);
        &self.window_frames[&window]
    }

    /// The text `window` paints, rows joined by newlines.
    pub fn window_text(&mut self, window: WindowId) -> String {
        self.snapshot_window(window).content.clone()
    }

    /// The most recently rendered terminal buffer, styles included. Populated by
    /// [`Self::snapshot`] and the other capture paths, so call one first.
    pub fn rendered_buffer(&self) -> &Buffer {
        self.last_buffer.as_ref().expect("no rendered buffer yet")
    }

    /// The last rendered frame as plain text, rows joined by newlines, for
    /// targeted assertions on painted content.
    pub fn rendered_text(&self) -> String {
        buffer_to_text(self.rendered_buffer())
    }

    /// How many cells of the last rendered frame hold a control char, which a
    /// terminal reads as a control rather than draws.
    pub fn control_cells(&self) -> usize {
        self.rendered_buffer()
            .content
            .iter()
            .filter(|cell| cell.symbol().contains(char::is_control))
            .count()
    }

    pub fn resize(&mut self, width: u16, height: u16) {
        self.step += 100;
        self.sub_frame = 0;
        self.stoat.update(Event::Resize(width, height));
        self.capture("resize");
    }

    pub fn frames(&self) -> &[Frame] {
        &self.frames
    }

    /// Snapshot the rendered pane: characters plus inline ANSI SGR escapes
    /// for foreground/background color, modifiers (bold, reverse, etc.),
    /// and the cursor cell. Asserts positioning, style, and cursor state
    /// together.
    pub fn assert_snapshot(&mut self, name: &str) {
        self.capture("snapshot");
        let frame = self.frames.last().expect("no frames");
        let buf = self.last_buffer.as_ref().expect("no buffer");
        let text = format_styled(frame, buf);
        insta::assert_snapshot!(name, text);
    }

    /// Snapshot one production-style frame from a single `drive_background`
    /// and one `render`, with no settle loop or second frame.
    ///
    /// The real event loop runs one `drive_background` plus one paint per
    /// redraw, so this reflects what the user sees on the first idle frame
    /// after a state change. [`Self::assert_snapshot`] instead settles the
    /// scheduler and renders twice, which hides work that only completes once
    /// the parse scheduler has been pumped past the first frame.
    pub fn assert_snapshot_one_frame(&mut self, name: &str) {
        self.stoat.drive_background();
        let buf = self.render_composited();
        let (pane_count, focused_pane) = self.pane_metadata();
        let frame = Frame {
            number: self.step + self.sub_frame,
            actions: vec!["one_frame".to_string()],
            mode: self.stoat.focused_mode().to_string(),
            size: (buf.area.width, buf.area.height),
            pane_count,
            focused_pane,
            content: buffer_to_text(&buf),
        };
        let text = format_styled(&frame, &buf);
        insta::assert_snapshot!(name, text);
    }

    /// Edit the focused buffer at the given byte range, replacing it with
    /// `text`. Triggers a capture so the next render reflects the edit.
    /// Test-only helper for exercising the incremental reparse path.
    ///
    /// In a changes view the focused buffer is the focused excerpt's file.
    pub fn edit_focused(&mut self, range: std::ops::Range<usize>, text: &str) {
        let ws = self.stoat.active_workspace_mut();
        let (_, buffer_id) = crate::app::pane_editor_ids(ws)
            .expect("edit_focused: the focused pane shows no editor");
        let buffer = ws.buffers.get(buffer_id).expect("buffer exists");
        {
            let mut guard = buffer.write().expect("buffer poisoned");
            guard.edit(range, text);
        }
        self.capture("edit");
    }

    /// Fold the given buffer-point range on the focused editor's display
    /// map, triggering a capture afterward. Test-only helper for exercising
    /// the fold path of the chunks pipeline.
    pub fn fold_focused(&mut self, range: std::ops::Range<stoat_text::Point>) {
        let ws = self.stoat.active_workspace_mut();
        let focused = ws.panes.focus();
        let editor_id = match ws.panes.pane(focused).view {
            crate::pane::View::Editor(id) => id,
            _ => panic!("fold_focused: focused pane is not an editor"),
        };
        let editor = ws
            .editors
            .get_mut(editor_id)
            .expect("focused editor exists");
        editor.display_map.fold(vec![range]);
        self.capture("fold");
    }

    pub fn open_run(&mut self) -> crate::run::RunId {
        use crate::pane::View;
        self.type_action("OpenRun()");
        let ws = self.stoat.active_workspace();
        let focused = ws.panes.focus();
        match ws.panes.pane(focused).view {
            View::Run(id) => id,
            _ => panic!("open_run: focused pane is not a Run"),
        }
    }

    /// Submit `text` at the prompt of the focused Run pane, with a fresh fake
    /// session queued for the process that the submit starts.
    ///
    /// Answers the Cmd that the submit pushed and its session. A submit that
    /// starts no process, such as a `cd`, takes the session back from the
    /// queue and answers the default id.
    pub fn submit_run(&mut self, text: &str) -> CmdHandle {
        use crate::pane::View;
        let ws = self.stoat.active_workspace();
        let View::Run(id) = ws.panes.pane(ws.panes.focus()).view else {
            panic!("submit_run: focused pane is not a Run");
        };
        let newest_before = ws.runs[id].blocks.last().copied();
        let input = ws.runs[id].input.clone();
        let session = Arc::new(crate::host::FakeTerminalSession::new());
        self.fake_terminal_host().push_session(session.clone());
        let spawns = self.fake_terminal_host().spawns().len();

        input.replace_text(self.stoat.active_workspace_mut(), text);
        crate::action_handlers::dispatch(&mut self.stoat, &stoat_action::RunSubmit);
        if self.fake_terminal_host().spawns().len() == spawns {
            self.fake_terminal_host().unqueue();
        }
        self.capture("submit_run");

        // The submit's trim can drop an older Cmd and keep the stack's length,
        // so a new newest id is what tells a pushed Cmd apart.
        let cmd = self.stoat.active_workspace().runs[id]
            .blocks
            .last()
            .copied()
            .filter(|&newest| Some(newest) != newest_before)
            .unwrap_or_default();
        CmdHandle { cmd, session }
    }

    /// Submit `line` at the prompt of a Run pane and press `ctrl-j`, which
    /// moves the Cmd that the submit started to the Job Tray.
    ///
    /// Opens a Run pane first when the focused pane shows none.
    pub fn push_job(&mut self, line: &str) -> CmdHandle {
        use crate::pane::View;
        let ws = self.stoat.active_workspace();
        if !matches!(ws.panes.pane(ws.panes.focus()).view, View::Run(_)) {
            self.open_run();
        }
        let job = self.submit_run(line);
        self.type_keys("ctrl-j");
        job
    }

    /// Send output for the newest Cmd of the run `run_id`, as its reader does.
    pub fn inject_run_output(&mut self, run_id: crate::run::RunId, data: &[u8]) {
        let cmd = self.newest_cmd(run_id);
        self.inject_cmd_output(cmd, data);
    }

    /// End the newest Cmd of the run `run_id` with `exit_code`, as its reader
    /// does at the PTY's end.
    pub fn inject_run_done(&mut self, run_id: crate::run::RunId, exit_code: i32) {
        let cmd = self.newest_cmd(run_id);
        self.inject_cmd_done(cmd, exit_code);
    }

    /// Send output for the current run of the Cmd `cmd`.
    pub fn inject_cmd_output(&mut self, cmd: crate::run::CmdId, data: &[u8]) {
        let notif = crate::run::PtyNotification::CmdOutput {
            workspace: self.stoat.active_workspace,
            cmd,
            run: self.run_count(cmd),
            data: data.to_vec(),
        };
        self.stoat.handle_pty_notification(notif);
        self.capture("inject_output");
    }

    /// End the current run of the Cmd `cmd` with `exit_code`.
    pub fn inject_cmd_done(&mut self, cmd: crate::run::CmdId, exit_code: i32) {
        let notif = crate::run::PtyNotification::CmdExited {
            workspace: self.stoat.active_workspace,
            cmd,
            run: self.run_count(cmd),
            exit_status: Some(exit_code),
        };
        self.stoat.handle_pty_notification(notif);
        self.capture("inject_done");
    }

    /// Open a shell in the focused pane and answer its session.
    pub fn open_shell(&mut self) -> TermId {
        use crate::pane::View;
        crate::action_handlers::dispatch(&mut self.stoat, &stoat_action::Terminal);
        self.capture("open_shell");
        let ws = self.stoat.active_workspace();
        let View::Terminal(shell) = ws.panes.pane(ws.panes.focus()).view else {
            panic!("open_shell: focused pane is not a terminal");
        };
        shell
    }

    /// End the shell `shell`, as its reader does at the PTY's end.
    pub fn exit_shell(&mut self, shell: TermId) {
        let notif = crate::run::PtyNotification::TermExited {
            workspace: self.stoat.active_workspace,
            term_id: shell,
        };
        self.stoat.handle_pty_notification(notif);
        self.capture("exit_shell");
    }

    /// Open `path` as `stoat <path>` typed in the shell `shell` does.
    pub fn open_from_shell(&mut self, shell: TermId, path: &std::path::Path) {
        let ws = self.stoat.active_workspace();
        let request = AgentControl::Open {
            uid: ws.uid(),
            client: 0,
            term: Some(ws.terms[shell].token),
            paths: vec![path.to_path_buf()],
            split: false,
            hold: None,
            done: oneshot::channel().0,
        };
        self.stoat.handle_agent_control(request);
        self.settle();
    }

    /// The status of the Cmd `cmd` of the active workspace as its Run Block's
    /// header reads it, the texts of its parts one space apart.
    pub fn cmd_status(&self, cmd: crate::run::CmdId) -> String {
        let ws = self.stoat.active_workspace();
        let parts =
            crate::render::run_pane::status_parts(&ws.cmds[cmd], &ws.terms, &self.stoat.theme);
        parts
            .iter()
            .map(|part| part.text.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The newest Cmd of the run `run_id`, or the default id for a run with
    /// none.
    fn newest_cmd(&self, run_id: crate::run::RunId) -> crate::run::CmdId {
        self.stoat
            .active_workspace()
            .runs
            .get(run_id)
            .and_then(|run| run.blocks.last().copied())
            .unwrap_or_default()
    }

    /// The run count of the Cmd `cmd`, or 0 for a Cmd the store lacks.
    fn run_count(&self, cmd: crate::run::CmdId) -> u32 {
        self.stoat
            .active_workspace()
            .cmds
            .get(cmd)
            .map_or(0, |cmd| cmd.run_count)
    }

    pub fn type_action(&mut self, action_expr: &str) {
        let parsed = stoat_config::parse_action(action_expr)
            .unwrap_or_else(|e| panic!("failed to parse action {action_expr:?}: {e:?}"));
        let target = resolve_config_action(&parsed);
        let tokens = self.find_action_keys(&target, action_expr);
        self.type_keys(&tokens.join(" "));
    }

    fn find_action_keys(
        &self,
        target: &crate::keymap::ResolvedAction,
        action_expr: &str,
    ) -> Vec<String> {
        let mut queue: VecDeque<(String, Vec<String>)> = VecDeque::new();
        let mut visited: HashSet<String> = HashSet::new();

        let start = self.stoat.focused_mode().to_string();
        queue.push_back((start.clone(), Vec::new()));
        visited.insert(start);

        while let Some((mode, path)) = queue.pop_front() {
            let bindings = self.stoat.active_keys_for_mode(&mode);

            for (key, actions) in &bindings {
                if actions.iter().any(|a| a == target) {
                    let mut full_path = path.clone();
                    full_path.push(key.to_key_token());
                    return full_path;
                }

                for action in *actions {
                    if action.name == "SetMode"
                        && let Some(target_mode) = action.args.first().and_then(arg_as_str)
                        && visited.insert(target_mode.clone())
                    {
                        let mut new_path = path.clone();
                        new_path.push(key.to_key_token());
                        queue.push_back((target_mode, new_path));
                    }
                }
            }
        }

        panic!(
            "action {action_expr:?} is unreachable from mode {:?}",
            self.stoat.focused_mode()
        );
    }

    fn pane_metadata(&self) -> (usize, usize) {
        let ws = self.stoat.active_workspace();
        let focused_id = ws.panes.focus();
        let pane_count = ws.panes.pane_count();
        let focused_pos = ws
            .panes
            .shown_panes()
            .position(|(id, _)| id == focused_id)
            .map(|i| i + 1)
            .unwrap_or(0);
        (pane_count, focused_pos)
    }

    fn maybe_capture(&mut self, action: &str) {
        self.stoat.drive_background();
        let _ = self.stoat.render();
        self.scheduler.run_until_parked();
        self.stoat.drive_background();
        let buf = self.render_composited();
        if self.last_buffer.as_ref() == Some(&buf) {
            if let Some(last) = self.frames.last_mut() {
                last.actions.push(action.to_string());
            }
            return;
        }
        let (pane_count, focused_pane) = self.pane_metadata();
        self.last_buffer = Some(buf.clone());
        self.frames.push(Frame {
            number: self.step + self.sub_frame,
            actions: vec![action.to_string()],
            mode: self.stoat.focused_mode().to_string(),
            size: (buf.area.width, buf.area.height),
            pane_count,
            focused_pane,
            content: buffer_to_text(&buf),
        });
        self.sub_frame += 1;
    }

    /// Insert a fresh workspace into the app's slot map and return its id.
    /// The new workspace is not automatically made active; call
    /// [`Self::set_active_workspace`] to switch.
    pub fn create_workspace(&mut self) -> crate::workspace::WorkspaceId {
        let mut ws = crate::workspace::Workspace::new(
            std::path::PathBuf::new(),
            &self.stoat.executor,
            crate::test_notify(),
        );
        ws.name = String::new();
        let id = self.stoat.workspaces.insert(ws);
        self.stoat.workspaces[id].id = id;
        id
    }

    pub fn set_active_workspace(&mut self, id: crate::workspace::WorkspaceId) {
        self.stoat.active_workspace = id;
    }

    /// Seed a file in the harness' fake filesystem under `/test/<name>`
    /// and return its absolute path. All open-file / read paths through
    /// [`Stoat`] route through [`crate::host::FakeFs`].
    pub fn write_file(&self, name: &str, content: &str) -> std::path::PathBuf {
        let path = std::path::PathBuf::from("/test").join(name);
        self.fake_fs.insert_file(&path, content.as_bytes());
        path
    }

    /// Show only the rows `ranges` covers in the focused editor, joined in
    /// list order, and capture a frame.
    ///
    /// Each range holds 0-based rows, end exclusive, with the label of the
    /// hidden-run row drawn above it. An end past the last row reaches the end
    /// of the buffer. An editor that refuses ranges, such as a diff view, is
    /// left as it was.
    pub fn show_line_ranges(
        &mut self,
        ranges: &[(std::ops::Range<u32>, Option<&str>)],
        tail_label: Option<&str>,
    ) {
        let editor = crate::app::focused_editor_mut(&mut self.stoat)
            .expect("show_line_ranges: no focused editor");
        let shown = {
            let snapshot = editor.display_map.buffer_snapshot();
            let rope = snapshot.rope();
            let offset = |row: u32| rope.point_to_offset(stoat_text::Point::new(row, 0));
            ranges
                .iter()
                .map(|(rows, label)| ShownRange {
                    range: offset(rows.start)..offset(rows.end),
                    label_above: label.map(Arc::from),
                })
                .collect()
        };
        editor.set_shown_ranges(shown, tail_label.map(Arc::from));
        self.capture("show_line_ranges");
    }

    /// Show the whole buffer in the focused editor again, and capture a frame.
    pub fn clear_shown_ranges(&mut self) {
        crate::app::focused_editor_mut(&mut self.stoat)
            .expect("clear_shown_ranges: no focused editor")
            .clear_shown_ranges();
        self.capture("clear_shown_ranges");
    }

    /// Choose what the focused editor's gutter shows beside each row, and
    /// capture a frame.
    pub fn set_gutter_numbering(&mut self, numbering: GutterNumbering) {
        crate::app::focused_editor_mut(&mut self.stoat)
            .expect("set_gutter_numbering: no focused editor")
            .display_map
            .set_gutter_numbering(numbering);
        self.capture("set_gutter_numbering");
    }

    /// Seed an N-line text file (`line 001`, `line 002`, ...) into the
    /// fake filesystem at `/test/<name>`. Convenient for scenarios that
    /// need a file long enough to scroll.
    pub fn seed_long_file(&self, name: &str, lines: usize) -> std::path::PathBuf {
        let content: String = (1..=lines)
            .map(|i| format!("line {i:03}"))
            .collect::<Vec<_>>()
            .join("\n");
        self.write_file(name, &content)
    }

    /// Seed a linear chain of commits into the fake git repo at `workdir`.
    /// Each entry is `(sha, message, files)` where `files` is a list of
    /// `(rel_path, content)`. Each commit's parent is the previous entry.
    pub fn seed_linear_history(&self, workdir: &str, commits: &[CommitSpec<'_>]) {
        let mut builder = self.fake_git.add_repo(workdir);
        let mut prev: Option<&str> = None;
        for (sha, message, files) in commits {
            match prev {
                None => builder.commit_with_message(sha, message, files),
                Some(parent) => builder.commit_with_parent_message(sha, parent, message, files),
            };
            prev = Some(sha);
        }
    }

    /// Append `text` at offset 0 in the focused editor's buffer. Panics
    /// if the focused pane is not an editor.
    pub fn seed_focused_buffer(&mut self, text: &str) {
        editor::seed_focused_buffer(&mut self.stoat, text);
    }

    /// Install a diff map against `base` on the focused buffer, recorded as
    /// computed for that buffer's current version so it reads as current.
    ///
    /// A test that wants to observe a map going stale has to start from a
    /// current one, and neither settling nor the synchronous install produces
    /// one for a file with a language. That install is line-only by design: it
    /// skips the base parse the background pass owes, so the map it leaves is
    /// genuinely incomplete and every reader is right to treat it as stale.
    ///
    /// Panics if the focused pane is not an editor.
    pub fn seed_current_diff_map(&mut self, base: &str) {
        editor::seed_current_diff_map(&mut self.stoat, base);
    }

    /// Publish `diagnostics` for `path` as one unnamed server would, resolving
    /// each span against the buffer open there.
    ///
    /// Spans are resolved when a publish lands, so a test seeding the store
    /// directly has to do the same or its diagnostics carry no position at all.
    /// Routing through the production resolution keeps the two in step.
    pub fn seed_diagnostics(
        &mut self,
        path: impl AsRef<std::path::Path>,
        diagnostics: Vec<lsp_types::Diagnostic>,
    ) {
        let path = path.as_ref();
        let spans = crate::lsp::util::publish_spans(
            path,
            &diagnostics,
            crate::host::OffsetEncoding::Utf16,
            &self.stoat.active_workspace().buffers,
        );
        self.stoat.diagnostics.replace_from_server(
            path.to_path_buf(),
            "lsp".to_string(),
            diagnostics,
            spans,
        );
    }

    /// Resolved byte offsets for each selection's head in the focused
    /// editor.
    pub fn head_offsets(&mut self) -> Vec<usize> {
        editor::head_offsets(&mut self.stoat)
    }

    /// Resolved `(start, end, reversed)` byte offsets for each selection
    /// in the focused editor.
    pub fn selection_spans(&mut self) -> Vec<(usize, usize, bool)> {
        editor::selection_spans(&mut self.stoat)
    }

    /// The number of entries on the focused pane's jumplist.
    pub fn jumplist_len(&self) -> usize {
        let ws = self.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).jumplist.entries().len()
    }

    /// Byte offset of the primary selection's head in the focused editor.
    pub fn primary_head_offset(&mut self) -> usize {
        editor::primary_head_offset(&mut self.stoat)
    }

    /// Text of buffer `id` in the active workspace.
    pub fn buffer_text(&self, id: BufferId) -> String {
        editor::buffer_text(&self.stoat, id)
    }

    /// Text of the buffer open at `path` in the active workspace.
    pub fn buffer_text_at(&self, path: &std::path::Path) -> String {
        editor::buffer_text_at(&self.stoat, path)
    }

    /// Text of the focused editor's buffer.
    pub fn focused_buffer_text(&mut self) -> String {
        editor::focused_buffer_text(&mut self.stoat)
    }

    /// Display-grid `(row, column)` for each selection's head in the
    /// focused editor.
    pub fn cursor_display_positions(&mut self) -> Vec<(u32, u32)> {
        editor::cursor_display_positions(&mut self.stoat)
    }

    /// `scroll_row` for every editor in the active workspace.
    pub fn editor_scroll_rows(&self) -> Vec<u32> {
        editor::editor_scroll_rows(&self.stoat)
    }

    /// Render one frame and composite its APC scene into the returned buffer, so
    /// rich chrome shows up in the same cells the fallback paints.
    ///
    /// Tests that scan for chrome (bars, badges, overlay boxes) must render
    /// through this rather than [`Stoat::render`], whose returned grid no longer
    /// carries the chrome the scene draws off-grid.
    pub fn render_composited(&mut self) -> Buffer {
        let mut buf = self.stoat.render();
        let cmds = command::decode_stream(&self.stoat.surface.apc_scene.all_bytes());
        apc::composite_scene(&mut buf, &cmds);
        buf
    }

    /// The composited frame of `window`, for a test that reads the styles of
    /// its cells.
    ///
    /// The window is seated for the frame, and the window seated before it is
    /// seated again afterwards.
    pub fn window_buffer(&mut self, window: WindowId) -> Buffer {
        let seated = self.stoat.windows.seated;
        self.stoat.seat_window(window);
        let buf = self.render_composited();
        self.stoat.seat_window(seated);
        buf
    }

    pub fn capture(&mut self, action: &str) {
        // First render spawns any pending parse jobs. Settling the test
        // scheduler runs them to completion. The second render polls the
        // results and installs them so the snapshot reflects them.
        self.stoat.drive_background();
        let _ = self.stoat.render();
        self.scheduler.run_until_parked();
        self.stoat.drive_background();
        let buf = self.render_composited();
        let is_different = self.last_buffer.as_ref() != Some(&buf);
        self.last_buffer = Some(buf.clone());
        if is_different {
            let (pane_count, focused_pane) = self.pane_metadata();
            self.frames.push(Frame {
                number: self.step + self.sub_frame,
                actions: vec![action.to_string()],
                mode: self.stoat.focused_mode().to_string(),
                size: (buf.area.width, buf.area.height),
                pane_count,
                focused_pane,
                content: buffer_to_text(&buf),
            });
            self.sub_frame += 1;
        }
    }
}

impl Default for TestHarness {
    fn default() -> Self {
        Self::new(DEFAULT_WIDTH, DEFAULT_HEIGHT)
    }
}

impl Drop for TestHarness {
    /// Enforce host purity when the harness goes out of scope. A test that let a
    /// real host escape fails here even if it never called
    /// [`TestHarness::assert_no_real_io`] itself. The panicking guard keeps a
    /// test already unwinding (including the `assert_no_real_io` self-tests) from
    /// double-panicking, and [`TestHarness::allow_host_swap`] opts out a
    /// deliberate swap.
    fn drop(&mut self) {
        if !std::thread::panicking() && !self.host_swap_allowed.get() {
            self.assert_no_real_io();
        }
    }
}

/// The harness's DuckDB host, which keeps each database in memory and makes an
/// empty file in the fake filesystem for each database it creates.
///
/// A query attaches a database only when its file exists, and
/// [`crate::host::MemoryDuckHost`] writes none, so without the file a query
/// could never read a database a test creates. A seed through
/// [`TestHarness::fake_duck`] reaches the memory host directly and makes no
/// file.
struct FileMakingDuck {
    duck: Arc<crate::host::MemoryDuckHost>,
    fs: Arc<crate::host::FakeFs>,
}

impl DuckHost for FileMakingDuck {
    fn open(&self, path: &std::path::Path, create: bool) -> Result<Arc<dyn Database>, DuckError> {
        let database = self.duck.open(path, create)?;
        if create && !self.fs.exists(path) {
            self.fs.insert_file(path, b"");
        }
        Ok(database)
    }
}

/// A Rust file of 55 lines, an `impl Greeter` of the methods `greet` and
/// `part`, as its base text and its edited text.
///
/// Each method's body changes lines 7 to 21 of its 24, which are buffer rows 8
/// to 22 in `greet` and 35 to 49 in `part`. A changes view folds the rows more
/// than three rows from a change, so a fold row naming each method's Scope
/// sits above each hunk.
pub fn greeter_rust_file() -> (String, String) {
    let file = |edit: bool| {
        let method = |name: &str| {
            let body: String = (1..=24)
                .map(|n| match edit && (7..=21).contains(&n) {
                    true => format!("        let x{n} = {n} + 1;\n"),
                    false => format!("        let x{n} = {n};\n"),
                })
                .collect();
            format!("    fn {name}(&self) {{\n{body}    }}\n")
        };
        format!(
            "impl Greeter {{\n{}\n{}}}\n",
            method("greet"),
            method("part")
        )
    };
    (file(false), file(true))
}

fn buffer_to_text(buf: &Buffer) -> String {
    let area = buf.area;
    let mut lines = Vec::with_capacity(area.height as usize);
    for y in area.y..area.y + area.height {
        let mut line = String::with_capacity(area.width as usize);
        for x in area.x..area.x + area.width {
            let symbol = buf[(x, y)].symbol();
            if symbol.is_empty() {
                continue;
            }
            line.push_str(symbol);
        }
        lines.push(line.trim_end().to_string());
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

fn format_header(frame: &Frame) -> String {
    let mut pairs = BTreeMap::new();
    pairs.insert("actions", frame.actions.join(", "));
    pairs.insert(
        "focused",
        format!("#{} of {}", frame.focused_pane, frame.pane_count),
    );
    pairs.insert("mode", frame.mode.clone());
    pairs.insert("size", format!("{}x{}", frame.size.0, frame.size.1));
    pairs
        .iter()
        .map(|(k, v)| format!("{k}: {v}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_styled(frame: &Frame, buf: &Buffer) -> String {
    let header = format_header(frame);
    let ansi = buffer_to_ansi(buf);
    format!("{header}\n---\n{ansi}")
}

fn buffer_to_ansi(buf: &Buffer) -> String {
    let area = buf.area;
    let default_style = (Color::Reset, Color::Reset, Modifier::empty());
    let mut current = default_style;
    let mut lines: Vec<String> = Vec::with_capacity(area.height as usize);

    for y in area.y..area.y + area.height {
        let rightmost = find_rightmost_visible(buf, y);
        let mut line = String::new();
        let mut skip = 0u16;

        for x in area.x..rightmost {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            let cell = &buf[(x, y)];
            let cell_style = (cell.fg, cell.bg, cell.modifier);

            if cell_style != current {
                line.push_str("\x1b[0m");
                push_sgr(&mut line, cell.fg, cell.bg, cell.modifier);
                current = cell_style;
            }

            let symbol = cell.symbol();
            line.push_str(symbol);
            let w = UnicodeWidthStr::width(symbol);
            if w > 1 {
                skip = (w as u16) - 1;
            }
        }

        if current != default_style {
            line.push_str("\x1b[0m");
            current = default_style;
        }

        lines.push(line);
    }

    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

fn find_rightmost_visible(buf: &Buffer, y: u16) -> u16 {
    let area = buf.area;
    let mut rightmost = area.x;
    for x in area.x..area.x + area.width {
        let cell = &buf[(x, y)];
        let is_default_space = cell.symbol() == " "
            && cell.fg == Color::Reset
            && cell.bg == Color::Reset
            && cell.modifier.is_empty();
        if !is_default_space {
            rightmost = x + 1;
        }
    }
    rightmost
}

fn push_sgr(out: &mut String, fg: Color, bg: Color, modifier: Modifier) {
    if modifier.contains(Modifier::BOLD) {
        out.push_str("\x1b[1m");
    }
    if modifier.contains(Modifier::DIM) {
        out.push_str("\x1b[2m");
    }
    if modifier.contains(Modifier::ITALIC) {
        out.push_str("\x1b[3m");
    }
    if modifier.contains(Modifier::UNDERLINED) {
        out.push_str("\x1b[4m");
    }
    if modifier.contains(Modifier::SLOW_BLINK) {
        out.push_str("\x1b[5m");
    }
    if modifier.contains(Modifier::RAPID_BLINK) {
        out.push_str("\x1b[6m");
    }
    if modifier.contains(Modifier::REVERSED) {
        out.push_str("\x1b[7m");
    }
    if modifier.contains(Modifier::HIDDEN) {
        out.push_str("\x1b[8m");
    }
    if modifier.contains(Modifier::CROSSED_OUT) {
        out.push_str("\x1b[9m");
    }
    push_color_fg(out, fg);
    push_color_bg(out, bg);
}

fn push_color_fg(out: &mut String, color: Color) {
    match color {
        Color::Reset => {},
        Color::Black => out.push_str("\x1b[30m"),
        Color::Red => out.push_str("\x1b[31m"),
        Color::Green => out.push_str("\x1b[32m"),
        Color::Yellow => out.push_str("\x1b[33m"),
        Color::Blue => out.push_str("\x1b[34m"),
        Color::Magenta => out.push_str("\x1b[35m"),
        Color::Cyan => out.push_str("\x1b[36m"),
        Color::Gray => out.push_str("\x1b[37m"),
        Color::DarkGray => out.push_str("\x1b[90m"),
        Color::LightRed => out.push_str("\x1b[91m"),
        Color::LightGreen => out.push_str("\x1b[92m"),
        Color::LightYellow => out.push_str("\x1b[93m"),
        Color::LightBlue => out.push_str("\x1b[94m"),
        Color::LightMagenta => out.push_str("\x1b[95m"),
        Color::LightCyan => out.push_str("\x1b[96m"),
        Color::White => out.push_str("\x1b[97m"),
        Color::Indexed(n) => {
            let _ = write!(out, "\x1b[38;5;{n}m");
        },
        Color::Rgb(r, g, b) => {
            let _ = write!(out, "\x1b[38;2;{r};{g};{b}m");
        },
    }
}

fn push_color_bg(out: &mut String, color: Color) {
    match color {
        Color::Reset => {},
        Color::Black => out.push_str("\x1b[40m"),
        Color::Red => out.push_str("\x1b[41m"),
        Color::Green => out.push_str("\x1b[42m"),
        Color::Yellow => out.push_str("\x1b[43m"),
        Color::Blue => out.push_str("\x1b[44m"),
        Color::Magenta => out.push_str("\x1b[45m"),
        Color::Cyan => out.push_str("\x1b[46m"),
        Color::Gray => out.push_str("\x1b[47m"),
        Color::DarkGray => out.push_str("\x1b[100m"),
        Color::LightRed => out.push_str("\x1b[101m"),
        Color::LightGreen => out.push_str("\x1b[102m"),
        Color::LightYellow => out.push_str("\x1b[103m"),
        Color::LightBlue => out.push_str("\x1b[104m"),
        Color::LightMagenta => out.push_str("\x1b[105m"),
        Color::LightCyan => out.push_str("\x1b[106m"),
        Color::White => out.push_str("\x1b[107m"),
        Color::Indexed(n) => {
            let _ = write!(out, "\x1b[48;5;{n}m");
        },
        Color::Rgb(r, g, b) => {
            let _ = write!(out, "\x1b[48;2;{r};{g};{b}m");
        },
    }
}

fn parse_keys(seq: &str) -> Vec<KeyEvent> {
    seq.split_whitespace().map(parse_single_key).collect()
}

fn parse_single_key(token: &str) -> KeyEvent {
    let parts: Vec<&str> = token.split('-').collect();
    if parts.len() == 1 {
        let (code, mods) = resolve_token(parts[0]);
        return KeyEvent::new(code, mods);
    }

    let mut modifiers = KeyModifiers::empty();
    for &part in &parts[..parts.len() - 1] {
        match part.to_lowercase().as_str() {
            "ctrl" | "c" => modifiers |= KeyModifiers::CONTROL,
            "shift" | "s" => modifiers |= KeyModifiers::SHIFT,
            "alt" | "a" => modifiers |= KeyModifiers::ALT,
            _ => {},
        }
    }
    let (code, extra_mods) = resolve_token(parts[parts.len() - 1]);
    KeyEvent::new(code, modifiers | extra_mods)
}

fn resolve_token(token: &str) -> (KeyCode, KeyModifiers) {
    match token.to_lowercase().as_str() {
        "space" => (KeyCode::Char(' '), KeyModifiers::NONE),
        "escape" | "esc" => (KeyCode::Esc, KeyModifiers::NONE),
        "enter" | "return" => (KeyCode::Enter, KeyModifiers::NONE),
        "tab" => (KeyCode::Tab, KeyModifiers::NONE),
        "backtab" => (KeyCode::BackTab, KeyModifiers::SHIFT),
        "backspace" => (KeyCode::Backspace, KeyModifiers::NONE),
        "delete" | "del" => (KeyCode::Delete, KeyModifiers::NONE),
        "up" => (KeyCode::Up, KeyModifiers::NONE),
        "down" => (KeyCode::Down, KeyModifiers::NONE),
        "left" => (KeyCode::Left, KeyModifiers::NONE),
        "right" => (KeyCode::Right, KeyModifiers::NONE),
        "home" => (KeyCode::Home, KeyModifiers::NONE),
        "end" => (KeyCode::End, KeyModifiers::NONE),
        "pageup" => (KeyCode::PageUp, KeyModifiers::NONE),
        "pagedown" => (KeyCode::PageDown, KeyModifiers::NONE),
        "plus" => (KeyCode::Char('+'), KeyModifiers::NONE),
        "minus" => (KeyCode::Char('-'), KeyModifiers::NONE),
        s if s.starts_with('f') && s.len() > 1 => {
            if let Ok(n) = s[1..].parse::<u8>() {
                return (KeyCode::F(n), KeyModifiers::NONE);
            }
            (
                KeyCode::Char(token.chars().next().expect("empty token")),
                KeyModifiers::NONE,
            )
        },
        _ => {
            let ch = token.chars().next().expect("empty token");
            (KeyCode::Char(ch), KeyModifiers::NONE)
        },
    }
}

fn key_description(event: &KeyEvent) -> String {
    let mut parts = Vec::new();
    if event.modifiers.contains(KeyModifiers::CONTROL) {
        parts.push("ctrl".to_string());
    }
    if event.modifiers.contains(KeyModifiers::SHIFT) {
        parts.push("shift".to_string());
    }
    if event.modifiers.contains(KeyModifiers::ALT) {
        parts.push("alt".to_string());
    }
    let key_name = match event.code {
        KeyCode::Char(' ') => "space".to_string(),
        KeyCode::Char(c) => c.to_string(),
        KeyCode::Esc => "esc".to_string(),
        KeyCode::Enter => "enter".to_string(),
        KeyCode::Tab => "tab".to_string(),
        KeyCode::BackTab => "backtab".to_string(),
        KeyCode::Backspace => "backspace".to_string(),
        KeyCode::Delete => "delete".to_string(),
        KeyCode::Up => "up".to_string(),
        KeyCode::Down => "down".to_string(),
        KeyCode::Left => "left".to_string(),
        KeyCode::Right => "right".to_string(),
        KeyCode::Home => "home".to_string(),
        KeyCode::End => "end".to_string(),
        KeyCode::F(n) => format!("f{n}"),
        _ => "?".to_string(),
    };
    parts.push(key_name);
    parts.join("-")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{pane::View, ui::ApcBatch};
    use ratatui::layout::Rect;
    use stoatty_protocol::{command::WindowOpenCommand, stream::StreamSplitter};
    use tokio::sync::mpsc::UnboundedReceiver;

    #[test]
    fn parse_keys_single_char() {
        let keys = parse_keys("s");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].code, KeyCode::Char('s'));
        assert_eq!(keys[0].modifiers, KeyModifiers::NONE);
    }

    #[test]
    fn parse_keys_space() {
        let keys = parse_keys("space");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].code, KeyCode::Char(' '));
    }

    #[test]
    fn parse_keys_sequence() {
        let keys = parse_keys("space s r");
        assert_eq!(keys.len(), 3);
        assert_eq!(keys[0].code, KeyCode::Char(' '));
        assert_eq!(keys[1].code, KeyCode::Char('s'));
        assert_eq!(keys[2].code, KeyCode::Char('r'));
    }

    #[test]
    fn parse_keys_ctrl() {
        let keys = parse_keys("ctrl-c");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].code, KeyCode::Char('c'));
        assert!(keys[0].modifiers.contains(KeyModifiers::CONTROL));
    }

    #[test]
    fn parse_keys_shorthand() {
        let keys = parse_keys("C-k");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].code, KeyCode::Char('k'));
        assert!(keys[0].modifiers.contains(KeyModifiers::CONTROL));
    }

    #[test]
    fn parse_keys_named() {
        let esc = parse_keys("escape");
        assert_eq!(esc[0].code, KeyCode::Esc);

        let enter = parse_keys("enter");
        assert_eq!(enter[0].code, KeyCode::Enter);
    }

    #[test]
    fn buffer_to_text_basic() {
        let buf = Buffer::with_lines(["hello", "world"]);
        let text = buffer_to_text(&buf);
        assert_eq!(text, "hello\nworld");
    }

    #[test]
    fn buffer_to_text_trims() {
        let buf = Buffer::with_lines(["hi   ", "     "]);
        let text = buffer_to_text(&buf);
        assert_eq!(text, "hi");
    }

    #[test]
    fn harness_initial_frame() {
        let h = TestHarness::default();
        assert_eq!(h.frames().len(), 1);
        assert_eq!(h.frames()[0].mode, "normal");
        assert_eq!(h.frames()[0].size, (80, 24));
        assert_eq!(h.frames()[0].number, 0);
    }

    #[test]
    fn harness_type_keys_mode_change() {
        let mut h = TestHarness::default();
        h.type_keys("space");
        assert!(h.frames().len() >= 2);
        let last = h.frames().last().expect("no frames");
        assert_eq!(last.mode, "space");
    }

    #[test]
    fn harness_escape_returns() {
        let mut h = TestHarness::default();
        h.type_keys("space");
        h.type_keys("escape");
        let last = h.frames().last().expect("no frames");
        assert_eq!(last.mode, "normal");
    }

    #[test]
    fn harness_frame_numbering() {
        let mut h = TestHarness::default();
        h.type_keys("space");
        h.type_keys("escape");
        let nums: Vec<_> = h.frames().iter().map(|f| f.number).collect();
        assert_eq!(nums[0], 0);
        assert!(nums[1] >= 100 && nums[1] < 200);
        assert!(nums[2] >= 200 && nums[2] < 300);
    }

    #[test]
    fn harness_no_duplicate_frame() {
        let mut h = TestHarness::default();
        let before = h.frames().len();
        h.type_keys("f12");
        assert_eq!(h.frames().len(), before);
    }

    #[test]
    fn harness_resize() {
        let mut h = TestHarness::default();
        h.resize(100, 30);
        let last = h.frames().last().expect("no frames");
        assert_eq!(last.size, (100, 30));
    }

    #[test]
    fn harness_custom_size() {
        let h = TestHarness::with_size(120, 40);
        assert_eq!(h.frames()[0].size, (120, 40));
    }

    #[test]
    fn to_key_token_round_trips() {
        use crate::keymap::CompiledKey;

        let cases = [
            (KeyCode::Char('q'), KeyModifiers::NONE, "q"),
            (KeyCode::Char(' '), KeyModifiers::NONE, "space"),
            (KeyCode::Esc, KeyModifiers::NONE, "escape"),
            (KeyCode::Enter, KeyModifiers::NONE, "enter"),
            (KeyCode::Char('s'), KeyModifiers::CONTROL, "ctrl-s"),
            (KeyCode::F(1), KeyModifiers::NONE, "f1"),
        ];
        for (code, modifiers, expected) in cases {
            let ck = CompiledKey {
                code,
                modifiers,
                any_digit: false,
                wheel: None,
                side_button: None,
            };
            let token = ck.to_key_token();
            assert_eq!(token, expected);
            let parsed = parse_single_key(&token);
            assert_eq!(parsed.code, code);
            assert_eq!(parsed.modifiers, modifiers);
        }
    }

    #[test]
    fn assert_no_real_io_passes_for_default_harness() {
        let h = TestHarness::with_size(80, 24);
        h.assert_no_real_io();
    }

    #[test]
    #[should_panic(expected = "FsHost was replaced")]
    fn assert_no_real_io_panics_when_fs_host_swapped() {
        let mut h = TestHarness::with_size(80, 24);
        h.stoat.set_fs_host(Arc::new(crate::host::LocalFs));
        h.assert_no_real_io();
    }

    #[test]
    #[should_panic(expected = "EnvHost was replaced")]
    fn assert_no_real_io_panics_when_env_host_swapped() {
        let mut h = TestHarness::with_size(80, 24);
        h.stoat.set_env_host(Arc::new(crate::host::LocalEnv));
        h.assert_no_real_io();
    }

    #[test]
    #[should_panic(expected = "GitHost was replaced")]
    fn assert_no_real_io_panics_when_git_host_swapped() {
        let mut h = TestHarness::with_size(80, 24);
        h.stoat.set_git_host(Arc::new(crate::host::LocalGit::new()));
        h.assert_no_real_io();
    }

    #[test]
    #[should_panic(expected = "DuckHost was replaced")]
    fn assert_no_real_io_panics_when_duck_host_swapped() {
        let mut h = TestHarness::with_size(80, 24);
        h.stoat
            .set_duck_host(Arc::new(crate::host::LocalDuck::new()));
        h.assert_no_real_io();
    }

    #[test]
    #[should_panic(expected = "LspHost was replaced")]
    fn assert_no_real_io_panics_when_lsp_host_swapped() {
        let mut h = TestHarness::with_size(80, 24);
        h.stoat.set_lsp_host(Arc::new(crate::host::NoopLsp));
        h.assert_no_real_io();
    }

    #[test]
    #[should_panic(expected = "TerminalHost was replaced")]
    fn assert_no_real_io_panics_when_terminal_host_swapped() {
        let mut h = TestHarness::with_size(80, 24);
        let fake = Arc::new(crate::host::FakeTerminalSession::new());
        h.stoat.terminal_host = Arc::new(crate::host::FakeTerminalHost::new(fake));
        h.assert_no_real_io();
    }

    #[test]
    #[should_panic(expected = "ShellHost was replaced")]
    fn assert_no_real_io_panics_when_shell_host_swapped() {
        let mut h = TestHarness::with_size(80, 24);
        h.stoat.set_shell_host(Arc::new(crate::host::LocalShell));
        h.assert_no_real_io();
    }

    #[test]
    fn allow_host_swap_suppresses_the_drop_check() {
        let mut h = TestHarness::with_size(80, 24);
        h.stoat.set_lsp_host(Arc::new(crate::host::NoopLsp));
        h.allow_host_swap();
        // The harness drops here with a replaced LspHost. With the swap allowed,
        // the on-drop assert is suppressed, so reaching the end without a panic
        // is the assertion.
    }

    #[test]
    fn a_publish_behind_the_document_stoat_sent_is_dropped() {
        use crate::host::LspNotification;
        use lsp_types::{Diagnostic, Position, Range};

        let mut h = TestHarness::with_size(80, 24);
        let ra = h.install_lsp_server("rust", "ra");
        let path = h.write_file("a.rs", "fn a() {}\n");
        h.open_file(&path);

        let uri = ra.observed_opens()[0].text_document.uri.clone();
        let diag = |message: &str| {
            Diagnostic::new_simple(
                Range::new(Position::new(0, 0), Position::new(0, 1)),
                message.to_string(),
            )
        };

        let buffer_id = h
            .stoat
            .active_workspace()
            .buffers
            .id_for_path(&path)
            .expect("buffer open");
        h.stoat.lsp_doc_versions.insert(buffer_id, 7);

        ra.push_notification(LspNotification::Diagnostics {
            uri: uri.clone(),
            diagnostics: vec![diag("measured against current text")],
            version: Some(7),
        });
        h.drain_lsp();

        ra.push_notification(LspNotification::Diagnostics {
            uri,
            diagnostics: vec![diag("measured against text since replaced")],
            version: Some(3),
        });
        h.drain_lsp();

        let messages: Vec<String> = h
            .stoat
            .diagnostics
            .get(&path)
            .iter()
            .map(|d| d.message.clone())
            .collect();
        assert_eq!(
            messages,
            vec!["measured against current text".to_string()],
            "a publish for an older document overwrote the fresher marks",
        );
    }

    #[test]
    fn install_lsp_server_routes_to_named_servers_and_merges_diagnostics() {
        use crate::host::LspNotification;
        use lsp_types::{Diagnostic, Position, Range};

        let mut h = TestHarness::with_size(80, 24);
        let ra1 = h.install_lsp_server("rust", "ra1");
        let ra2 = h.install_lsp_server("rust", "ra2");

        let path = h.write_file("a.rs", "fn a() {}\n");
        h.open_file(&path);

        assert_eq!(
            ra1.observed_opens().len(),
            1,
            "first named server saw the open"
        );
        assert_eq!(
            ra2.observed_opens().len(),
            1,
            "second named server saw the open"
        );
        assert!(
            h.fake_lsp().observed_opens().is_empty(),
            "the sole fake is bypassed once named servers serve the language",
        );

        let uri = ra1.observed_opens()[0].text_document.uri.clone();
        let diag = |message: &str| {
            Diagnostic::new_simple(
                Range::new(Position::new(0, 0), Position::new(0, 1)),
                message.to_string(),
            )
        };
        ra1.push_notification(LspNotification::Diagnostics {
            uri: uri.clone(),
            diagnostics: vec![diag("from ra1")],
            version: None,
        });
        ra2.push_notification(LspNotification::Diagnostics {
            uri,
            diagnostics: vec![diag("from ra2")],
            version: None,
        });
        h.drain_lsp();

        let mut messages: Vec<String> = h
            .stoat
            .diagnostics
            .get(&path)
            .iter()
            .map(|d| d.message.clone())
            .collect();
        messages.sort();
        assert_eq!(
            messages,
            vec!["from ra1".to_string(), "from ra2".to_string()],
            "diagnostics from both servers merge in the store",
        );
    }

    /// An 80x24 harness whose workspace is `kit`, with both APC channels
    /// installed and `w2` open at 40x10.
    fn kit_with_w2() -> (
        TestHarness,
        UnboundedReceiver<Vec<u8>>,
        UnboundedReceiver<ApcBatch>,
        WindowId,
    ) {
        let mut h = TestHarness::with_size(80, 24);
        let (main_tx, main_rx) = tokio::sync::mpsc::unbounded_channel();
        let (window_tx, window_rx) = tokio::sync::mpsc::unbounded_channel();
        h.stoat.set_apc_tx(main_tx);
        h.stoat.set_window_apc_tx(window_tx);
        h.stoat.active_workspace_mut().name = "kit".to_owned();
        let w = h.open_window("w2", 40, 10);
        (h, main_rx, window_rx, w)
    }

    /// `bytes` as text, with each CSI sequence from `ESC [` through its final
    /// byte dropped.
    fn visible_text(bytes: &[u8]) -> String {
        let mut text = Vec::new();
        let mut rest = bytes;
        while let Some((&byte, tail)) = rest.split_first() {
            if byte == 0x1b && tail.first() == Some(&b'[') {
                let end = tail[1..]
                    .iter()
                    .position(|b| (0x40..=0x7e).contains(b))
                    .map_or(tail.len(), |final_at| final_at + 2);
                rest = &tail[end..];
                continue;
            }
            text.push(byte);
            rest = tail;
        }
        String::from_utf8(text).expect("the cells are UTF-8")
    }

    #[test]
    fn an_extended_window_paints_the_session_row_and_one_scratch_pane() {
        let (mut h, _main_rx, _window_rx, w) = kit_with_w2();
        crate::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);

        insta::assert_snapshot!("extended_window_scratch", h.window_text(w));
        let frame = h.snapshot_window(w);
        let shape = (frame.size, frame.pane_count);
        assert_eq!(
            (shape, h.stoat.windows.seated),
            (((40, 10), 1), MAIN_WINDOW)
        );
    }

    /// An Extended Window paints its global column right of its session area,
    /// under the bar row that spans both.
    #[test]
    fn an_extended_window_paints_its_global_column() {
        let mut h = TestHarness::with_size(80, 24);
        let w = h.open_window("dash", 80, 24);
        h.stoat
            .add_global_pane(w, View::Label("pinned".into()))
            .expect("dash is open");

        insta::assert_snapshot!("extended_window_global_column", h.window_text(w));
    }

    /// A switch shows the entered session's layout in each window by the
    /// window's name, and a switch back shows the first session's layouts again.
    ///
    /// The frames paint in cells, so an editor's first line reads in its pane
    /// rather than under the border that the scene composite draws there.
    #[test]
    fn a_session_switch_swaps_every_windows_layout_by_name() {
        let (mut h, _main_rx, _window_rx, w) = kit_with_w2();
        h.stoat.stoatty = false;
        h.stoat.active_workspace_mut().name = "ermine design".to_owned();
        let chrome = h.write_file("chrome.rs", "fn chrome() {}\n");
        let orders = h.write_file("orders.json", "{\"order_id\": 1}\n");
        let parser = h.write_file("parser.rs", "fn parser() {}\n");
        h.open_file(&chrome);
        h.stoat.focus_window(w);
        h.open_file(&orders);
        h.stoat.focus_window(MAIN_WINDOW);

        let texts = |h: &mut TestHarness| [h.window_text(MAIN_WINDOW), h.window_text(w)];
        let first = h.stoat.active_workspace;
        let before = texts(&mut h);
        crate::action_handlers::dispatch(&mut h.stoat, &stoat_action::NewWorkspace);
        h.stoat.active_workspace_mut().name = "kit spec".to_owned();
        h.open_file(&parser);
        let after = texts(&mut h);
        crate::action_handlers::workspace::switch_active_workspace(&mut h.stoat, first);
        let back = texts(&mut h);

        insta::assert_snapshot!("session_switch_first_main", before[0]);
        insta::assert_snapshot!("session_switch_first_w2", before[1]);
        insta::assert_snapshot!("session_switch_second_main", after[0]);
        insta::assert_snapshot!("session_switch_second_w2", after[1]);
        assert_eq!(back, before);
    }

    /// A Global Pane stays in its window's column across a session switch,
    /// beside the entered session's layout for that window.
    #[test]
    fn a_global_pane_stays_put_across_a_session_switch() {
        let mut h = TestHarness::with_size(80, 24);
        h.stoat.active_workspace_mut().name = "kit".to_owned();
        let dash = h.open_window("dash", 80, 24);
        h.stoat.stoatty = false;
        let orders = h.write_file("orders.json", "{\"order_id\": 1}\n");
        h.stoat.focus_window(dash);
        h.open_file(&orders);
        h.stoat.focus_window(MAIN_WINDOW);
        h.stoat
            .add_global_pane(dash, View::Label("pinned".into()))
            .expect("dash is open");

        let first = h.window_text(dash);
        crate::action_handlers::dispatch(&mut h.stoat, &stoat_action::NewWorkspace);
        h.stoat.active_workspace_mut().name = "kit spec".to_owned();
        let second = h.window_text(dash);

        insta::assert_snapshot!("session_switch_global_first_dash", first);
        insta::assert_snapshot!("session_switch_global_second_dash", second);
        assert_eq!(
            (
                h.stoat
                    .global_column(dash)
                    .map(|tree| tree.split_pane_ids().len()),
                h.stoat.session_count(),
            ),
            (Some(1), 2),
        );
    }

    #[test]
    fn open_window_sizes_the_window_by_its_report() {
        let mut h = TestHarness::with_size(80, 24);
        h.stoat.surface.cell_pixels = Some((9, 18));
        h.stoat.surface.display_scale = Some(1.5);

        let w = h.open_window("w2", 40, 10);

        let window = h.stoat.in_window(w, |stoat| {
            (
                stoat.size(),
                stoat.surface.cell_pixels,
                stoat.surface.display_scale,
            )
        });
        assert_eq!(
            (window, h.stoat.pool_settle.is_some()),
            ((Rect::new(0, 0, 40, 10), Some((9, 18)), Some(1.5)), true)
        );
    }

    #[test]
    fn an_extended_window_s_first_frame_streams_every_cell_in_one_span() {
        let (mut h, _main_rx, _window_rx, _w) = kit_with_w2();

        let frames = crate::event_loop::paint_extended_windows(&mut h.stoat);
        let bytes = crate::ui::window_stream_bytes(&frames, Vec::new());
        let mut segments: Vec<(u32, Vec<u8>)> = Vec::new();
        StreamSplitter::default().split(&bytes, &mut |window, segment| {
            segments.push((window, segment.to_vec()));
        });

        let windows: Vec<u32> = segments.iter().map(|(window, _)| *window).collect();
        let cells: String = frames[0]
            .buffer
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert_eq!((windows, visible_text(&segments[0].1)), (vec![1], cells));
    }

    #[test]
    fn opening_a_window_sends_window_open_before_its_stream() {
        let (mut h, mut main_rx, mut window_rx, w) = kit_with_w2();
        let opens: Vec<WindowOpenCommand> = crate::test_fixture::drain_apc(&mut main_rx)
            .into_iter()
            .filter_map(|sent| match sent {
                command::Command::WindowOpen(open) => Some(open),
                _ => None,
            })
            .collect();

        crate::event_loop::paint_extended_windows(&mut h.stoat);
        h.stoat.in_window(w, crate::apc_emit::emit_smooth_scroll);
        h.settle();

        let pane_index = h.stoat.in_window(w, |stoat| {
            let ws = stoat.active_workspace();
            ws.panes.pane(ws.panes.focus()).index
        });
        let pools: Vec<u32> = crate::test_fixture::drain_apc_window(&mut window_rx, w)
            .into_iter()
            .filter_map(|sent| match sent {
                command::Command::PoolRegion(region) => Some(region.pool),
                _ => None,
            })
            .collect();
        assert_eq!(
            (opens, pools),
            (
                vec![WindowOpenCommand {
                    window: 1,
                    cols: 80,
                    rows: 24,
                    title: "stoat w2".into(),
                }],
                vec![pane_index]
            )
        );
    }
}
