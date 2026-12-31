pub mod diff;
mod name;
pub mod persist;
pub mod registry;

#[cfg(any(test, feature = "test-support"))]
use crate::diff_map::DiffMap;
use crate::{
    agent_ipc::BridgeOutcome,
    agent_status::AgentStatus,
    alloc_trim,
    auto_reload::ReloadFlash,
    badge::BadgeTray,
    blame::BlameState,
    buffer::{BufferId, SharedBuffer, TextBufferSnapshot},
    buffer_registry::{BufferRegistry, ReadOnly},
    cell_text,
    code_index::{
        build::{Extraction, IndexUpdate, ReindexTarget, indexable, reindex_buffer},
        files::IndexedFiles,
        nav::TrailState,
    },
    commit_list::{CommitListId, CommitListSnap, CommitListState},
    commit_message::CommitWait,
    conflict_session::ConflictSession,
    data_diff::{DataDiffId, DataDiffState},
    debounce::{INDEX_EDIT_DEBOUNCE, MissedEvents},
    diff_changes::{self, DiffChangesId, DiffChangesState, StackHold},
    display_map::{CachedHighlightEndpoints, DisplayPoint, syntax_theme::SyntaxStyles},
    editor_state::{EditorId, EditorState},
    git_status::Note,
    host::{
        FsHost, GitHost,
        git::{FileChange, HunkTallies, MergeState},
    },
    input_history::InputHistory,
    kit_syntax,
    pane::{DockId, DockPanel, DockSide, FocusTarget, Pane, PaneId, PaneTree, Placement, View},
    paths,
    rebase::{ActiveRebase, RebaseState},
    review_approval::ApprovedRows,
    run::{Cmd, CmdId, RunId, RunState},
    search_state::{LastSearch, SearchText},
    ssh::RemoteTarget,
    structured::StructuredDocs,
    syntax_parse::{ParseJobOutput, parse_buffer_step},
    table::{self, TableFocus, TableId, TableState, derived, relation::RelationRef},
    term_session::{TermId, TermSession, ViewLocation},
    view_lifecycle::{self, EditorDisposal},
    walkthrough::run::SlideParts,
    window::MAIN_WINDOW_NAME,
    workspace::diff::{
        BaseHighlightCache, ChangedRangesMemo, ChangedRangesScan, DiffBase, DiffLanding, DiffState,
        PairBase, RepoStatus, RevOrigin, WorktreeBase,
    },
};
use codegraph::{CodeGraph, FileId};
pub(crate) use persist::{SaveGate, anchor_state_dir, list_workspace_files, write_state_gated};
pub use persist::{find_resume_anchor, state_path_for};
use ratatui::layout::Rect;
use serde::{Deserialize, Serialize};
use slotmap::{SlotMap, new_key_type};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    future::Future,
    ops::Range,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use stoat_language::{LanguageRegistry, Tree, structural_diff::TreeCache};
use stoat_scheduler::{Executor, Task};
use stoat_text::Anchor;
use tokio::sync::{
    Notify,
    mpsc::{self, UnboundedReceiver, UnboundedSender},
};

new_key_type! {
    pub struct WorkspaceId;
}

/// The widest a terminal title or an agent title gets as a tab's name.
///
/// A shell commonly titles itself with its user, host, and directory, and a
/// few such titles uncut take the whole tab bar. 24 columns holds a typical
/// agent title. A file name and a `RenameTab` name are not cut.
const TAB_TITLE_MAX_COLS: usize = 24;

/// Stable-across-restart workspace identifier. [`WorkspaceId`] is a SlotMap
/// key whose generation is recycled each run, so it can't serve as an on-disk
/// filename. [`WorkspaceUid`] is assigned once at construction time from the
/// wall clock and serialized with the workspace's persisted state, so a
/// workspace keeps the same filename across sessions. The nanosecond timestamp
/// also gives a natural creation-order sort that complements mtime-based
/// "most recent" selection on load.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WorkspaceUid(pub u64);

impl WorkspaceUid {
    pub fn now(executor: &Executor) -> Self {
        let nanos = executor
            .system_now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        Self(nanos)
    }
}

impl std::fmt::Display for WorkspaceUid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

/// Which of a workspace's layouts [`Workspace::panes`] holds.
///
/// The main window's layout is the active tab's tree. Each Extended Window has
/// one layout of its own in each workspace, kept by the window's name, because
/// only the main window has tabs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LayoutSlot {
    #[default]
    Main,
    Window(String),
}

impl LayoutSlot {
    /// The name of the window whose layout this is.
    pub fn window_name(&self) -> &str {
        match self {
            Self::Main => MAIN_WINDOW_NAME,
            Self::Window(name) => name,
        }
    }
}

/// One tab in a workspace, owning a pane layout.
///
/// While the main window's layout is seated, the active tab's tree is not
/// stored here. It lives in [`Workspace::panes`], where every rendering, focus,
/// and layout site reads it, so exactly the entry at [`Workspace::active_tab`]
/// holds `None`. While an Extended Window's layout is seated, every entry holds
/// its tree. Switching parks the outgoing tree in its slot and takes the
/// incoming one out.
///
/// A parked tree's [`EditorId`]s and [`TermId`]s stay valid while parked,
/// because editors, terms, runs, and buffers belong to the workspace rather
/// than to a tree.
pub struct Tab {
    pub parked: Option<PaneTree>,
    /// A user-set title overriding the one derived from the tab's focused pane.
    /// `None` falls back to [`Workspace::tab_title`]'s derived name. Set and
    /// cleared by the `RenameTab` action and persisted with the workspace.
    pub name: Option<String>,
}

/// A session on disk that a restore brings into a workspace.
#[derive(Debug, Clone)]
pub struct SavedSession {
    pub uid: WorkspaceUid,
    /// The name that a list of sessions shows for it.
    pub name: String,
    /// The state file, which the restore reads.
    pub path: PathBuf,
}

/// A self-contained editing context: its own buffers, editors, pane layout, and
/// git root. Workspaces are owned by the root [`crate::app::Stoat`]
/// and can run in the background; switching between workspaces is a render-target
/// swap rather than a lifecycle transition.
///
/// **`BufferId` is workspace-scoped.** [`BufferRegistry`] allocates ids from a
/// per-registry counter, so buffer ids from two different workspaces can collide.
/// Never pass a [`BufferId`] outside of its owning workspace.
///
/// **`EditorId` is workspace-scoped.** Each workspace owns its own
/// [`SlotMap<EditorId, EditorState>`], and [`PaneTree`] stores [`EditorId`]s from
/// that specific slotmap via [`View::Editor`]. A pane tree and its editor slotmap
/// must never be split across workspaces.
pub struct Workspace {
    /// Patched by [`crate::app::Stoat`] immediately after slotmap insertion.
    /// Reads between [`Workspace::new`] and that patch see [`WorkspaceId::default`].
    pub id: WorkspaceId,
    /// Stable identifier for this workspace across restarts. Assigned once in
    /// [`Workspace::new`] and preserved by [`crate::workspace::persist`] on
    /// save/load. Doubles as the on-disk filename.
    pub uid: WorkspaceUid,
    /// The saved session that this workspace takes in once its restore ends.
    ///
    /// The restore reads the session's file off the run loop, and a save writes
    /// the file under [`Self::uid`]. So the workspace keeps a uid and a name of
    /// its own until the session installs, and what the reader writes meanwhile
    /// saves beside the session rather than over it.
    pub restoring: Option<SavedSession>,
    /// User-facing display name. Defaults to a deterministic
    /// adjective+animal pair derived from [`Self::uid`] (see
    /// [`crate::workspace::name::default_workspace_name`]). Empty string opts
    /// the renderer into the `git_root.file_name()` fallback used by tests.
    pub name: String,
    /// The family root this session was created from, `None` for a session
    /// that a launch opened.
    ///
    /// A family is one level deep, so a session created from a sub-session
    /// takes that sub-session's root, never the sub-session itself. The picker's
    /// family scope and its delete cascade read it.
    pub parent: Option<WorkspaceUid>,
    /// Whether this workspace is the process's holder of Global Panes and not
    /// a session.
    ///
    /// The holder is never listed, counted, saved, closed or switched to,
    /// because its panes belong to windows and outlive every session.
    pub global_holder: bool,
    pub git_root: PathBuf,
    /// The instant the workspace was last focused.
    ///
    /// Wall-clock time, so the workspace picker orders open rows beside saved
    /// sessions, whose state files carry mtimes, by one clock.
    pub last_active: SystemTime,
    /// The working tree root of the repository that holds [`Self::git_root`],
    /// or `None` when the root is in no repository or has not been entered.
    ///
    /// A session started below the repository root has a `git_root` deeper
    /// than this. The diff view covers the whole repository, so the file watch
    /// and the follow of external writes read this root. The finder and the
    /// code index stay on `git_root`.
    pub repo_root: Option<PathBuf>,
    /// Where the repository of [`Self::repo_root`] keeps its git files, resolved
    /// together with it.
    pub(crate) git_dirs: Option<GitDirs>,
    /// What changed below [`Self::repo_root`] and in [`Self::git_dirs`] while
    /// another workspace was active, for this one to read when it is active
    /// again.
    pub(crate) missed_events: MissedEvents,
    /// The directories whose ignore files changed, until the drain of the file
    /// events looks for what the rules let in.
    pub(crate) changed_rules: Vec<PathBuf>,
    /// The [`Self::git_root`] that [`Self::repo_root`] was resolved for, or
    /// `None` before the first resolution.
    ///
    /// When `git_root` differs from it, the next input event resolves
    /// `repo_root` again. The `git` keymap predicate reads `repo_root`, so it
    /// follows a root that was assigned without a resolution.
    pub repo_root_for: Option<PathBuf>,
    /// The executor instant of the last resolution of [`Self::repo_root`], or
    /// `None` before the first one.
    ///
    /// A miss older than the retry interval resolves again on the next input
    /// event, so a repository made under the root after the miss still binds
    /// the git keys. The departure of [`Self::left_tree`] counts as a miss.
    pub(crate) repo_root_at: Option<Instant>,
    /// The working tree that [`Self::repo_root`] was when its root or its `.git`
    /// left the disk, until it is back.
    ///
    /// The repository around the root can stand in for it meanwhile. A linked
    /// worktree often lies inside the main checkout, and git takes its `.git`
    /// away before the files.
    pub(crate) left_tree: Option<PathBuf>,
    /// The workspace's resolved project environment, loaded from direnv.
    pub env: crate::project_env::WorkspaceEnv,
    /// Whether the background diff-cache warm has run for this workspace's
    /// current root. Set once by [`crate::diff_warm::ensure_diff_warm`], reset
    /// when the cwd changes so the new root warms afresh.
    pub diff_warmed: bool,
    /// Whether a session restore installed into this workspace while another
    /// one was active, so its restored buffers and terminal panes still wait to
    /// start.
    ///
    /// A server spawn and a terminal shell read the active workspace's root and
    /// environment, so they start only once this workspace is active. See
    /// `start_background_restore`.
    pub restored_in_background: bool,
    /// The order of this workspace's session writes, shared with each write
    /// the blocking pool holds, so a close or a delete stops the writes still
    /// queued before it removes the session files.
    pub save_gate: Arc<SaveGate>,
    /// Persisted name of the finder scope this workspace last closed in, so
    /// `space p` reopens where the user left off. Holds `"all"`, `"modified"`,
    /// or a named-scope key, and is `None` until a finder closes here. Buffers
    /// is never recorded (a dedicated picker, not a sticky mode). Resolved back
    /// to a scope at open time and validated against the current config, so a
    /// name whose scope has since been removed falls back to the default.
    pub last_finder_scope: Option<String>,
    /// The remote host this workspace's window was handed to and did not close
    /// cleanly, or `None` when the window is local. Persisted, so reopening the
    /// workspace reconnects to where it left off.
    ///
    /// A clean remote exit clears it, because the user closed that session on
    /// purpose. Every other ending keeps it, since a dropped link is exactly
    /// what a reconnect is for.
    pub remote: Option<RemoteTarget>,
    /// Fish-style recall history of the command lines that the palette and
    /// each Run pane prompt ran, as palette lines. Persisted per workspace.
    ///
    /// The palette walks it by Ctrl-Up/Ctrl-Down and Alt-Up/Alt-Down, and a
    /// Run pane prompt by Up/Down. A shell line from a Run pane is stored
    /// behind the head of the `run` command, so the palette runs it the same,
    /// and a Run pane prompt recalls it as the bare line.
    pub palette_history: InputHistory,
    /// Fish-style recall history of submitted search patterns, walked by
    /// Alt-Up/Alt-Down in the `/` and `?` prompts. Persisted per workspace.
    ///
    /// One list serves both directions. A pattern is worth recalling wherever
    /// it was typed, and the prompt that recalls it decides which way to run.
    pub search_history: InputHistory,
    /// Fish-style recall history of submitted code-search queries, walked by
    /// Alt-Up/Alt-Down in the code-search modal. Persisted per workspace.
    ///
    /// Separate from [`Self::search_history`] because the two take different
    /// languages: a buffer search takes a cursor regex, code search takes a
    /// regex or an AST pattern, and neither is worth recalling into the other.
    pub code_search_history: InputHistory,
    /// The queries that ran over each structured file, for an empty Query
    /// Editor over the file to recall. Persisted per workspace.
    ///
    /// A file goes by its path under [`Self::git_root`], or by its whole path
    /// outside of it.
    ///
    /// See also:
    /// - [`table::history`] for which queries join.
    pub query_history: BTreeMap<PathBuf, InputHistory>,
    /// The pattern `n` and `N` repeat, with the direction it was opened in.
    /// Each session keeps its own, so a repeat never searches for a pattern
    /// typed in another session. The state file carries it, so a repeat after a
    /// restart searches for the same pattern.
    pub last_search: Option<LastSearch>,
    /// The texts of the buffers a search last scanned, held across the
    /// prompt's keystrokes and each `n` and `N`. See [`SearchText`].
    pub search_text: Vec<SearchText>,
    /// Buffer-local marks keyed by `(BufferId, char)` -> stable [`Anchor`].
    /// Anchors resolve to the current byte offset through the fragment tree, so
    /// edits before a mark move it with the surrounding content.
    pub marks: HashMap<(BufferId, char), Anchor>,
    /// The seated pane layout. Every render, focus, and navigation site reads
    /// this and never sees the parked layouts.
    ///
    /// It is the active tab's tree while [`Self::seat`] is
    /// [`LayoutSlot::Main`], and the seated window's layout otherwise.
    pub panes: PaneTree,
    /// Ordered tabs, at least one, all of them the main window's.
    ///
    /// While the main window's layout is seated, the entry at
    /// [`Self::active_tab`] parks nothing because its tree is in
    /// [`Self::panes`]. While an Extended Window's layout is seated, every entry
    /// parks its tree.
    pub tabs: Vec<Tab>,
    pub active_tab: usize,
    /// The tab to return to on a toggle, a most-recently-used depth of one.
    /// `None` before the first switch, and cleared when the tab it names is
    /// closed. It persists with the workspace, so a toggle in a restored
    /// session returns to the tab the saved session last left.
    pub last_tab: Option<usize>,
    /// Which layout [`Self::panes`] holds, changed by [`Self::seat_layout`].
    pub seat: LayoutSlot,
    /// The parked layouts of Extended Windows, by window name.
    ///
    /// A name with no entry is a window the session never used. The seated
    /// window's name has no entry while it is seated.
    pub window_layouts: BTreeMap<String, PaneTree>,
    pub docks: SlotMap<DockId, DockPanel>,
    pub focus: FocusTarget,
    pub buffers: BufferRegistry,
    pub editors: SlotMap<EditorId, EditorState>,
    /// The reloads of this workspace's buffers whose wash still fades, at most
    /// one per buffer.
    ///
    /// The frame timer ages them and drops each one once its fade ends, and
    /// every editor of a buffer listed here paints the wash.
    pub reload_flashes: Vec<ReloadFlash>,
    pub runs: SlotMap<RunId, RunState>,
    /// Every Cmd of the workspace, whichever stack shows it.
    pub cmds: SlotMap<CmdId, Cmd>,
    /// The Job Tray, the ids of the Cmds whose placement is the tray, oldest
    /// first.
    ///
    /// A stack keeps the id of each Cmd it moved here, and [`Cmd::in_jobs`]
    /// marks that block as a Stub of the stack.
    pub jobs: Vec<CmdId>,
    /// The Job of the last Glance that the workspace opened, from which a
    /// later `Space J k` steps to the Job before it.
    pub glanced: Option<CmdId>,
    pub terms: SlotMap<TermId, TermSession>,
    /// The grid stoatty reported for each terminal pane it draws as a pool at
    /// the terminal font size, as `(rows, cols)` of that font.
    ///
    /// Only the terminal knows how many cells of its own font a pane holds, so
    /// a term listed here is sized to this grid rather than to its pane's
    /// content area, and its pane leaves the live grid blank beneath the pool.
    pub term_pool_grids: HashMap<TermId, (u16, u16)>,
    /// The split pane whose strip the single minimap band shows.
    ///
    /// Each paint stamps it through [`Self::refresh_band_pane`], and every
    /// reader of the band takes it from here. The band then stays on an
    /// editor, a changes view, or a data diff while focus moves to a pane or a
    /// dock with no strip. A table has none, and neither does an editor that
    /// shows a hosted `flatten` as a table in place of its text.
    pub band_pane: Option<PaneId>,
    /// The app's redraw handle, so editors created after construction reach it.
    ///
    /// Held here rather than passed per call because the two places editors are
    /// born, [`Self::new`]'s scratch tree and [`Self::seeded_editor`], have no
    /// access to [`crate::app::Stoat`]. An editor's display map needs it to wake
    /// the run loop when a background rewrap settles, which no version change
    /// announces.
    pub redraw_notify: Arc<Notify>,
    /// In-RAM symbol-and-call graph for this workspace, merged from the
    /// per-file shards the cold build and incremental reindex produce.
    pub code_graph: CodeGraph,
    /// Bumped each time a shard is merged into [`Self::code_graph`], so a
    /// consumer can tell whether the graph changed since it last read it.
    pub index_generation: u64,
    /// Workspace-relative path for each indexed [`FileId`], so navigation can
    /// recover a symbol's file from its graph id. The graph keys files by a
    /// one-way hash, so this is the only way back to a path.
    pub file_paths: IndexedFiles,
    /// Where each job that indexes files of this workspace sends what it finds,
    /// for [`crate::app::Stoat::drain_index_updates`] to merge into
    /// [`Self::code_graph`].
    ///
    /// Unbounded, so a build that streams a tree never blocks on a full channel.
    /// [`Self::reset_index`] puts another channel here, and a job of the root
    /// before it then sends to nobody.
    pub index_update_tx: UnboundedSender<IndexUpdate>,
    pub index_update_rx: UnboundedReceiver<IndexUpdate>,
    /// The build of the root's index, held on after its scan is over.
    ///
    /// [`crate::app::Stoat::start_index_build`] starts none for a root that has
    /// one.
    pub(crate) index_build: Option<Task<()>>,
    /// Byte ranges changed against HEAD for each file with a working-tree
    /// diff, in the working-tree text's byte space. Rebuilt by
    /// [`scan_changed_ranges`] so diff-filtered navigation asks whether a
    /// symbol's definition overlaps a change.
    pub changed_ranges: HashMap<FileId, Vec<Range<usize>>>,
    /// Per-file diff memo, so repeated diff-filtered navigation over an
    /// unchanged tree recomputes nothing. The memo persists across refreshes,
    /// while [`Self::changed_ranges`] is replaced by each scan.
    changed_ranges_memo: ChangedRangesMemo,
    /// Count of memo misses (actual diffs run) landed by
    /// [`Self::install_changed_ranges`], so a test proves the memo spares the
    /// recompute on an unchanged tree.
    #[cfg(any(test, feature = "test-support"))]
    pub changed_ranges_recomputes: u64,
    /// The active call-graph trail, if the user has marked a start. Holds
    /// the marked anchors and, once both ends are set, the cached path that
    /// [`crate::code_index::nav`]'s trail actions step along.
    pub trail: Option<TrailState>,
    /// The parts of the stop the reader just left, and when they started to go.
    ///
    /// A slide that simply stopped being re-declared would vanish between two
    /// frames, which reads as a glitch rather than as the reader moving on.
    /// These are re-declared with the exit phase until the stamp runs out.
    ///
    /// The emitted form rather than the geometry, because a retiring mark
    /// cannot be recomputed: it was measured against the old scroll position,
    /// and after a jump to another file against another buffer.
    pub walkthrough_exit: Option<(SlideParts, Instant)>,
    /// The session of the open conflict view, or `None` with no view open.
    ///
    /// One pane of any tab or window holds the view, in front or behind a shell
    /// or a commits list. The session ends when that pane loses the view, and
    /// the picks that no apply wrote go with it.
    pub conflict: Option<ConflictSession>,
    /// The note the git status panel gives each file that the conflict view
    /// resolved during the merge in progress, keyed by absolute path.
    ///
    /// The index records only that the file is staged, so the panel learns
    /// how it was resolved here. A tally that finds no merge clears it, so a
    /// later merge starts with no notes.
    pub resolved_conflicts: HashMap<PathBuf, Note>,
    /// Every open commits list in the workspace, keyed from the
    /// [`View::Commits`] pane that shows it.
    ///
    /// Held here rather than by the pane, as [`Self::terms`] holds a terminal,
    /// so each tab's list keeps its pages while the tab is parked.
    pub commit_lists: SlotMap<CommitListId, CommitListState>,
    /// The saved place of each commits list a restore brought back, keyed by
    /// the dead id its pane names, until
    /// `respawn_commits_panes`
    /// gives that pane a live list.
    pub restored_commit_lists: HashMap<CommitListId, CommitListSnap>,
    /// Every open changes view in the workspace, keyed from the
    /// [`View::DiffChanges`] pane that shows it.
    ///
    /// Held here rather than by the pane, as [`Self::commit_lists`] holds a
    /// list, so a parked tab's changes view keeps its cursor.
    pub diff_changes_views: SlotMap<DiffChangesId, DiffChangesState>,
    /// The stack of the changes view the reader last flipped away from with
    /// `Ctrl-t`, or `None`.
    ///
    /// The flip back takes it, so its excerpts keep their editors and buffers
    /// and no file reopens. While parked it covers no view and no pane shows
    /// it, so its buffers count as hidden.
    pub parked_diff_changes: Option<DiffChangesState>,
    /// The holds that an input released from the changes views whose excerpts
    /// rewrap on the pool, up to the end of that input.
    ///
    /// Held here rather than by the changes view, so a view that the input parks
    /// comes back with none.
    ///
    /// See also:
    /// - [`Stoat::drop_view_holds`](crate::app::Stoat::drop_view_holds) and
    ///   [`Stoat::settle_fit_holds`](crate::app::Stoat::settle_fit_holds), which run around the
    ///   input.
    pub(crate) rewrap_holds: Vec<(DiffChangesId, StackHold)>,
    /// The buffers a disposed changes view opened, which the stack's pump
    /// closes when nothing else needs them.
    ///
    /// A pane or a tab disposes its views with the workspace alone in hand,
    /// and a buffer's close reaches the language servers.
    pub(crate) diff_changes_released: Vec<BufferId>,
    /// Moves when the diff base, the git state, or the repository tally
    /// changes. That stales every changes view's list of files even where no
    /// diff map moved.
    pub(crate) diff_changes_epoch: u64,
    /// Every table view of the workspace, each reading one buffer's text as
    /// rows.
    ///
    /// Held here rather than by a pane, as [`Self::diff_changes_views`] holds
    /// a changes view, so a table keeps its rows while no pane shows it.
    pub tables: SlotMap<TableId, TableState>,
    /// Every data diff of the workspace, each a data file's diff in its own
    /// shape.
    ///
    /// Held here rather than by a pane, as [`Self::tables`] holds a table, so
    /// a parked tab's id stays valid while the tab is out of sight.
    pub data_diffs: SlotMap<DataDiffId, DataDiffState>,
    /// The last document of each structured data file a view of the workspace
    /// reads, which every view over the file shares.
    pub structured: StructuredDocs,
    /// The files whose table views have shown the Import Notice, so each file
    /// offers its import to DuckDB once in the workspace's life.
    ///
    /// The session saves the set, so a restored workspace offers none of them
    /// again.
    pub import_noticed: BTreeSet<PathBuf>,
    /// The walk of the workspace's data files that the catalog panels over
    /// each database wait on, by the database's path, until it lands.
    ///
    /// Held by database rather than by catalog, since a catalog moves to each
    /// view that a row of it shows. A walk lands on every catalog over its
    /// database when it ends, and the views of one database share one walk.
    pub(crate) catalog_listings: HashMap<PathBuf, Task<Vec<PathBuf>>>,
    /// Active commit-by-commit review walk (if any). Outlives the diff view
    /// it opens, so closing a diff leaves the walk in place and only
    /// `ReviewDone` ends it.
    pub review_walk: Option<crate::review_walk::ReviewWalk>,
    /// The walk whose return checkout waits in the git queue.
    ///
    /// It leaves [`Self::review_walk`] at the press, so steps and step landings
    /// find no walk. It stays here until the return's start takes it, so an
    /// amend that lands before then still moves its return ref.
    pub ending_walk: Option<crate::review_walk::ReviewWalk>,
    /// Whether [`Self::review_walk`] came back from a restore, and no git job
    /// has yet checked that HEAD still stands on its commit.
    pub walk_unchecked: bool,
    /// Walkthrough being played (if any). Opened by `WalkthroughOpen` and
    /// dropped only by `WalkthroughDone`, so moving away from a stop's file
    /// leaves the tour where it was.
    pub walkthrough: Option<crate::walkthrough::run::WalkthroughRun>,
    /// Active rebase plan (if any). Populated when the user enters
    /// `"rebase"` mode from the commit list; dropped on abort or after
    /// successful execution.
    pub rebase: Option<RebaseState>,
    /// In-flight rebase execution state. Present while the stepper is
    /// paused on reword/edit/conflict and during final execution;
    /// dropped when the plan completes, aborts, or fails a step, and when a
    /// restore finds it with no pause.
    pub rebase_active: Option<ActiveRebase>,
    /// The commit that the held COMMIT_EDITMSG buffer lands when it leaves the
    /// editor. Taken when the buffer leaves, and never saved with the session,
    /// because its channel does not outlive the process.
    pub commit_wait: Option<CommitWait>,
    pub parse_jobs: HashMap<BufferId, ParseJob>,
    /// The languages whose action queries a parse sent to the pool to compile.
    ///
    /// A language is warmed at the first parse of a buffer in it. The first
    /// Enter, bracket motion, or textobject press then finds its query
    /// compiled, and does not compile it on the run loop.
    pub warmed_languages: std::collections::HashSet<&'static str>,
    /// Buffers whose last parse captured only what was on screen.
    ///
    /// Their tree is current but their tokens describe the viewport alone, so
    /// the scheduling loop owes them one more parse however current their
    /// syntax version looks. Emptied when a whole-file walk lands.
    partial_token_buffers: std::collections::HashSet<BufferId>,
    /// The buffer version each grammarless buffer's tokens were lexed at, such
    /// as a `.kit` file's.
    ///
    /// Such a buffer has no syntax version for the parse driver to compare, so
    /// this is what says its tokens are current.
    lexed: HashMap<BufferId, u64>,
    /// How many buffer snapshots the parse driver cloned.
    ///
    /// A clone the gates then discard costs only time, so a test needs the
    /// count to say a settled buffer stops paying for one.
    #[cfg(any(test, feature = "test-support"))]
    pub parse_snapshot_clones: std::cell::Cell<u64>,
    /// Everything the git-diff pipeline remembers between passes, which
    /// [`Self::drive_diff_jobs`] reads to decide what is owed a recompute.
    pub diff: DiffState,
    /// The commit of each line of every buffer that a blamed pane shows.
    pub blame: BlameState,
    /// The buffer ids [`Self::collect_visible_buffer_ids`] last collected.
    ///
    /// Held rather than returned because both the parse and the diff driver
    /// collect them every redraw frame. Carries nothing between frames, and each
    /// user takes it out for the walk so its borrow never overlaps the rest of
    /// the workspace.
    visible_buffers: Vec<BufferId>,
    /// In-flight live-reindex jobs, one per buffer, held so the spawned
    /// extraction is not cancelled. Replaced when the buffer reparses.
    index_jobs: HashMap<BufferId, Task<()>>,
    /// Each open buffer's last extraction, which the buffer's next reindex
    /// starts from, so it re-runs the queries only where the text changed.
    index_extractions: HashMap<BufferId, Arc<Extraction>>,
    /// Timers waiting out a buffer's typing before its symbols are extracted.
    ///
    /// A parse replaces the buffer's timer, so a burst leaves one survivor and
    /// costs one extract. Dropping a timer cancels it, which is the whole point:
    /// once an extract reaches the blocking pool nothing can call it back, so
    /// the collapsing has to happen before it is spawned.
    index_debounce: HashMap<BufferId, Task<()>>,
    /// Buffers whose debounce elapsed, waiting for the next
    /// [`Self::drive_parse_jobs`] to extract them.
    index_fire_tx: UnboundedSender<BufferId>,
    index_fire_rx: UnboundedReceiver<BufferId>,
    pub badges: BadgeTray,
    /// Status of the owned Claude subshell for this workspace's session, or
    /// `None` until one is spawned. Owned here so the render process reads it
    /// on paint without touching the agent's IPC path. The per-session hook
    /// server drives it via [`AgentStatus::apply`].
    pub agent: Option<AgentStatus>,
    /// The commands parked on each buffer, in arrival order.
    ///
    /// When a command shells out to `$EDITOR`, the agent socket opens the file
    /// as a buffer and parks the connection here until
    /// [`Self::release_bridge_waiters`] tells it how the buffer left, or until
    /// [`Self::drop_client_waiters`] drops it for a command that went away. It
    /// is not persisted, because a channel does not outlive the process.
    pub editor_bridge_waiters: HashMap<BufferId, Vec<BridgeWaiter>>,
}

/// The directories that a commit, a `git add` and a branch switch write to.
///
/// A plain checkout has both in its one `.git`. A linked worktree has a
/// directory of its own below the main checkout's `.git`, and shares the
/// branches there.
#[derive(Clone, Debug)]
pub(crate) struct GitDirs {
    /// Holds HEAD and the index of the checkout.
    pub(crate) own: PathBuf,
    /// Holds the branches, `packed-refs` and `config`.
    pub(crate) common: PathBuf,
}

impl GitDirs {
    /// Whether `path` is a git file that the checkout reads.
    ///
    /// [`Self::common`] also holds HEAD and the index of the main checkout, which
    /// a linked worktree does not read. Only the branches, `packed-refs`, and the
    /// `config` with their upstreams count there.
    pub(crate) fn hold(&self, path: &Path) -> bool {
        path.starts_with(&self.own)
            || path.strip_prefix(&self.common).is_ok_and(|rest| {
                ["refs", "packed-refs", "config"]
                    .iter()
                    .any(|shared| rest.starts_with(shared))
            })
    }

    /// Whether the checkout at `tree` is another one, or none, once something
    /// else stands at `path`.
    ///
    /// Such a path is the root, its `.git`, or a directory of the git files.
    pub(crate) fn rest_on(&self, tree: &Path, path: &Path) -> bool {
        let in_tree = path
            .strip_prefix(tree)
            .is_ok_and(|rest| rest.as_os_str().is_empty() || rest.as_os_str() == ".git");
        in_tree || path == self.own || path == self.common
    }
}

/// One command parked on a buffer until the buffer closes.
pub struct BridgeWaiter {
    /// The connection that parked this waiter, which
    /// [`Workspace::drop_client_waiters`] matches when that command goes away.
    pub client: u64,
    /// The name the status line shows for what waits, such as `git` for a
    /// `git commit` that runs the editor.
    pub label: String,
    pub done: UnboundedSender<BridgeOutcome>,
}

/// A parse running for one buffer.
///
/// Carries no target version, unlike [`DiffJob`]. A buffer's next parse is
/// whatever is stale when this one lands, so which version it was spawned for
/// decides nothing once it is in flight.
pub struct ParseJob {
    pub task: Task<Option<ParseJobOutput>>,
    /// Set to stop the parse this job runs.
    ///
    /// Dropping the task cancels nothing: the closure is already with the
    /// blocking pool, so the drop takes only the channel the result would come
    /// back on. See [`Workspace::cancel_parse_job`].
    pub cancel: Arc<AtomicBool>,
}

/// One parse that [`Workspace::drive_parse_jobs`] installed.
pub(crate) struct ParseLanding {
    pub(crate) buffer_id: BufferId,
    /// The rows the parse changed, its edit's rows included, or `None` where
    /// that is unknown. A per-row consumer such as the minimap strip recolors
    /// these.
    pub(crate) changed_rows: Option<Range<u32>>,
    pub(crate) restyle: ParseRestyle,
}

/// What an installed parse changed on screen, which decides whether its
/// landing earns a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ParseRestyle {
    /// The new tokens paint exactly what the installed ones painted.
    Unchanged,
    /// The tokens restyled rows, and no editor that shows the buffer has one
    /// of them in its viewport.
    Offscreen,
    /// The tokens restyled a row in an editor's viewport, or which rows they
    /// restyled is unknown.
    Onscreen,
}

/// The conflict mark a tab's file carries in the tab bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabConflictMark {
    /// The index leaves the file unmerged.
    Conflicted,
    /// The conflict view applied the file's resolution.
    Resolved,
}

/// A one-pane tree showing a fresh scratch buffer, the shape a workspace and
/// every new tab start in.
///
/// Takes the registry and slotmap rather than a `Workspace` so
/// [`Workspace::new`] can call it while building its own fields.
fn scratch_tree(
    buffers: &mut BufferRegistry,
    editors: &mut SlotMap<EditorId, EditorState>,
    executor: &Executor,
    redraw: &Arc<Notify>,
) -> PaneTree {
    let (buffer_id, buffer) = buffers.new_scratch();
    let editor_id = editors.insert(EditorState::new(
        buffer_id,
        buffer,
        executor.clone(),
        redraw.clone(),
    ));
    let mut panes = PaneTree::new(Rect::default());
    let focus = panes.focus();
    panes.pane_mut(focus).view = View::Editor(editor_id);
    panes
}

impl Workspace {
    pub fn new(git_root: PathBuf, executor: &Executor, redraw: Arc<Notify>) -> Self {
        let mut buffers = BufferRegistry::new();
        let mut editors = SlotMap::with_key();
        let panes = scratch_tree(&mut buffers, &mut editors, executor, &redraw);

        let uid = WorkspaceUid::now(executor);
        let name = name::default_workspace_name(uid);
        let (index_fire_tx, index_fire_rx) = mpsc::unbounded_channel();
        let (index_update_tx, index_update_rx) = mpsc::unbounded_channel();

        Self {
            id: WorkspaceId::default(),
            uid,
            restoring: None,
            name,
            parent: None,
            global_holder: false,
            git_root,
            last_active: executor.system_now(),
            repo_root: None,
            git_dirs: None,
            missed_events: MissedEvents::default(),
            changed_rules: Vec::new(),
            repo_root_for: None,
            repo_root_at: None,
            left_tree: None,
            env: crate::project_env::WorkspaceEnv::default(),
            diff_warmed: false,
            restored_in_background: false,
            save_gate: Arc::default(),
            last_finder_scope: None,
            remote: None,
            palette_history: InputHistory::default(),
            search_history: InputHistory::default(),
            code_search_history: InputHistory::default(),
            query_history: BTreeMap::new(),
            last_search: None,
            search_text: Vec::new(),
            marks: HashMap::new(),
            panes,
            tabs: vec![Tab {
                parked: None,
                name: None,
            }],
            active_tab: 0,
            last_tab: None,
            seat: LayoutSlot::Main,
            window_layouts: BTreeMap::new(),
            docks: SlotMap::with_key(),
            focus: FocusTarget::SplitPane,
            buffers,
            editors,
            reload_flashes: Vec::new(),
            runs: SlotMap::with_key(),
            cmds: SlotMap::with_key(),
            jobs: Vec::new(),
            glanced: None,
            terms: SlotMap::with_key(),
            term_pool_grids: HashMap::new(),
            band_pane: None,
            redraw_notify: redraw,
            code_graph: CodeGraph::new(),
            index_generation: 0,
            file_paths: IndexedFiles::default(),
            index_update_tx,
            index_update_rx,
            index_build: None,
            changed_ranges: HashMap::new(),
            changed_ranges_memo: HashMap::new(),
            #[cfg(any(test, feature = "test-support"))]
            changed_ranges_recomputes: 0,
            trail: None,
            walkthrough_exit: None,
            conflict: None,
            resolved_conflicts: HashMap::new(),
            commit_lists: SlotMap::with_key(),
            restored_commit_lists: HashMap::new(),
            diff_changes_views: SlotMap::with_key(),
            parked_diff_changes: None,
            rewrap_holds: Vec::new(),
            diff_changes_released: Vec::new(),
            diff_changes_epoch: 0,
            tables: SlotMap::with_key(),
            data_diffs: SlotMap::with_key(),
            structured: StructuredDocs::default(),
            import_noticed: BTreeSet::new(),
            catalog_listings: HashMap::new(),
            review_walk: None,
            ending_walk: None,
            walk_unchecked: false,
            walkthrough: None,
            rebase: None,
            rebase_active: None,
            commit_wait: None,
            parse_jobs: HashMap::new(),
            warmed_languages: std::collections::HashSet::new(),
            partial_token_buffers: std::collections::HashSet::new(),
            lexed: HashMap::new(),
            #[cfg(any(test, feature = "test-support"))]
            parse_snapshot_clones: std::cell::Cell::new(0),
            diff: DiffState::default(),
            blame: BlameState::default(),
            visible_buffers: Vec::new(),
            index_jobs: HashMap::new(),
            index_extractions: HashMap::new(),
            index_debounce: HashMap::new(),
            index_fire_tx,
            index_fire_rx,
            badges: BadgeTray::new(),
            agent: None,
            editor_bridge_waiters: HashMap::new(),
        }
    }

    /// Remove the run `id`, with every Cmd of its stack, and dispose the
    /// input of its prompt.
    ///
    /// Each Cmd that still runs has its process killed, since no pane can show
    /// it once the run is gone. A Cmd in the Job Tray stays in the store with
    /// its process, because the tray carries it.
    pub(crate) fn remove_run(&mut self, id: RunId) {
        let Some(state) = self.runs.remove(id) else {
            return;
        };
        for id in &state.blocks {
            if self.cmds.get(*id).is_some_and(|cmd| cmd.in_jobs) {
                continue;
            }
            if let Some(cmd) = self.cmds.remove(*id)
                && let Some(process) = &cmd.process
            {
                process.kill();
            }
        }
        state.dispose(self);
    }

    /// Make tab `idx` active, parking the outgoing tree and taking the
    /// incoming one out. Returns whether the switch happened.
    ///
    /// A no-op for an out-of-range index or the already-active tab. Pane focus
    /// rides along inside each tree, and docks are workspace-level, so nothing
    /// outside the tree needs restoring.
    ///
    /// While an Extended Window's layout is seated, the switch moves the index
    /// alone, and the tab shows once the main window's layout is seated again.
    pub fn switch_tab(&mut self, idx: usize) -> bool {
        if idx == self.active_tab || idx >= self.tabs.len() {
            return false;
        }
        if self.seat != LayoutSlot::Main {
            // Every tab is parked while a window's layout is seated, so the
            // switch moves the index alone.
            if self.tabs[idx].parked.is_none() {
                return false;
            }
            self.last_tab = Some(self.active_tab);
            self.active_tab = idx;
            return true;
        }
        let Some(incoming) = self.tabs[idx].parked.take() else {
            return false;
        };

        let outgoing = std::mem::replace(&mut self.panes, incoming);
        self.tabs[self.active_tab].parked = Some(outgoing);
        self.last_tab = Some(self.active_tab);
        self.active_tab = idx;
        tracing::debug!(
            target: "stoat::pane",
            from = self.last_tab,
            to = idx,
            tabs = self.tabs.len(),
            "switched tab"
        );
        true
    }

    /// Append a tab showing a fresh scratch buffer and switch to it.
    pub fn new_tab(&mut self, executor: &Executor) {
        let redraw = self.redraw_notify.clone();
        let tree = scratch_tree(&mut self.buffers, &mut self.editors, executor, &redraw);
        self.tabs.push(Tab {
            parked: Some(tree),
            name: None,
        });
        self.switch_tab(self.tabs.len() - 1);
        tracing::debug!(target: "stoat::pane", tab = self.tabs.len() - 1, "opened tab");
    }

    /// Remove tab `idx`, returning its pane tree for the caller to dispose of.
    ///
    /// `None` when the index is out of range or only one tab is left, since a
    /// workspace always has somewhere to show panes. Closing the active tab
    /// first moves to the most recently used tab, or the nearest neighbour when
    /// there is none.
    pub fn close_tab(&mut self, idx: usize) -> Option<PaneTree> {
        if idx >= self.tabs.len() || self.tabs.len() == 1 {
            return None;
        }

        if idx == self.active_tab {
            let target = match self.last_tab {
                Some(prev) if prev != idx && prev < self.tabs.len() => prev,
                _ => {
                    if idx + 1 < self.tabs.len() {
                        idx + 1
                    } else {
                        idx - 1
                    }
                },
            };
            self.switch_tab(target);
        }

        let removed = self.tabs.remove(idx).parked;

        // Indices above the hole all shift down by one, and a toggle target
        // that named the closed tab no longer refers to anything.
        if self.active_tab > idx {
            self.active_tab -= 1;
        }
        self.last_tab = match self.last_tab {
            Some(prev) if prev == idx => None,
            Some(prev) if prev > idx => Some(prev - 1),
            other => other,
        };

        tracing::debug!(target: "stoat::pane", idx, tabs = self.tabs.len(), "closed tab");
        removed
    }

    /// Switch back to the most recently used tab. Returns whether it happened.
    pub fn toggle_tab(&mut self) -> bool {
        match self.last_tab {
            Some(prev) => self.switch_tab(prev),
            None => false,
        }
    }

    /// Move the active tab to place `to` in display order, so it trades places
    /// with the tab there and stays active. Returns whether it moved.
    ///
    /// A tab keeps its tree and its name through the trade, and the toggle
    /// target follows the tab it names. A no-op for an out-of-range place or
    /// the active tab's own.
    pub fn move_tab(&mut self, to: usize) -> bool {
        let from = self.active_tab;
        if to >= self.tabs.len() || to == from {
            return false;
        }

        self.tabs.swap(from, to);
        self.last_tab = self.last_tab.map(|tab| match tab {
            tab if tab == to => from,
            tab if tab == from => to,
            tab => tab,
        });
        self.active_tab = to;
        tracing::debug!(
            target: "stoat::pane",
            from,
            to,
            tabs = self.tabs.len(),
            "moved tab"
        );
        true
    }

    /// Seat the layout `slot` in [`Self::panes`], parking the one it replaces.
    ///
    /// The main window's layout parks in the active tab's slot and comes back
    /// from there. A window's layout parks under the window's name, and a window
    /// whose layout was never seated starts on a fresh scratch pane, as a new tab
    /// does. A no-op when `slot` is already seated.
    pub fn seat_layout(&mut self, slot: LayoutSlot, executor: &Executor) {
        if slot == self.seat {
            return;
        }

        let incoming = match &slot {
            LayoutSlot::Main => self.tabs[self.active_tab]
                .parked
                .take()
                .expect("a seated window layout leaves every tab parked"),
            LayoutSlot::Window(name) => self.window_layouts.remove(name).unwrap_or_else(|| {
                scratch_tree(
                    &mut self.buffers,
                    &mut self.editors,
                    executor,
                    &self.redraw_notify.clone(),
                )
            }),
        };

        let outgoing = std::mem::replace(&mut self.panes, incoming);
        match std::mem::replace(&mut self.seat, slot) {
            LayoutSlot::Main => self.tabs[self.active_tab].parked = Some(outgoing),
            LayoutSlot::Window(name) => {
                self.window_layouts.insert(name, outgoing);
            },
        }
    }

    /// Return a dock focus to the split layout when its dock is gone or stands
    /// in a window other than the seated one.
    ///
    /// One focus target serves every window of the workspace, and the seated
    /// window is the one that holds the focus. A focus left on a dock in another
    /// window would send keys to a dock the focused window does not show.
    pub fn fit_dock_focus_to_seat(&mut self) {
        if let FocusTarget::Dock(id) = self.focus
            && self
                .docks
                .get(id)
                .is_none_or(|dock| dock.window != self.seat.window_name())
        {
            self.focus = FocusTarget::SplitPane;
        }
    }

    /// Move everything the workspace keeps under the window name `from` to
    /// the name `to`.
    ///
    /// The window's parked layout, the seat while its layout is seated, and
    /// each dock that stands in the window follow the window to its new name.
    ///
    /// A layout already parked under `to` is replaced and its panes are lost,
    /// so a caller renames only to a name no layout is parked under.
    pub fn rename_window(&mut self, from: &str, to: &str) {
        if matches!(&self.seat, LayoutSlot::Window(name) if name == from) {
            self.seat = LayoutSlot::Window(to.to_owned());
        }
        if let Some(tree) = self.window_layouts.remove(from) {
            self.window_layouts.insert(to.to_owned(), tree);
        }
        for dock in self.docks.values_mut() {
            if dock.window == from {
                dock.window = to.to_owned();
            }
        }
    }

    /// The pane tree of tab `idx`, or `None` past the last tab.
    ///
    /// The answer is the same whichever window's layout is seated, so a reader
    /// of a tab's tree takes it here rather than from [`Self::panes`].
    pub fn tab_tree(&self, idx: usize) -> Option<&PaneTree> {
        let tab = self.tabs.get(idx)?;
        match idx == self.active_tab && self.seat == LayoutSlot::Main {
            true => Some(&self.panes),
            false => tab.parked.as_ref(),
        }
    }

    /// The layout of `slot`, whether it is seated or parked.
    ///
    /// The main slot answers its active tab's tree. A window this session has
    /// not shown answers `None`, since its layout is made the first time the
    /// window is seated.
    pub fn layout_tree(&self, slot: &LayoutSlot) -> Option<&PaneTree> {
        if *slot == self.seat {
            return Some(&self.panes);
        }
        match slot {
            LayoutSlot::Main => self.tabs[self.active_tab].parked.as_ref(),
            LayoutSlot::Window(name) => self.window_layouts.get(name),
        }
    }

    /// The list the focused split pane shows, or `None` when focus sits on a
    /// dock or the focused pane shows something else.
    pub fn focused_commits_id(&self) -> Option<CommitListId> {
        let FocusTarget::SplitPane = self.focus else {
            return None;
        };
        match self.panes.pane(self.panes.focus()).view {
            View::Commits(id) => Some(id),
            _ => None,
        }
    }

    /// The state of the list the focused split pane shows.
    pub fn focused_commits(&self) -> Option<&CommitListState> {
        self.commit_lists.get(self.focused_commits_id()?)
    }

    /// The state of the list the focused split pane shows, to change.
    pub fn focused_commits_mut(&mut self) -> Option<&mut CommitListState> {
        let id = self.focused_commits_id()?;
        self.commit_lists.get_mut(id)
    }

    /// The table the focused split pane shows, or `None` when focus sits on a
    /// dock or the focused pane shows something else.
    pub fn focused_table_id(&self) -> Option<TableId> {
        let FocusTarget::SplitPane = self.focus else {
            return None;
        };
        match self.panes.pane(self.panes.focus()).view {
            View::Table(id) => Some(id),
            _ => None,
        }
    }

    /// The state of the table the focused split pane shows.
    pub fn focused_table(&self) -> Option<&TableState> {
        self.tables.get(self.focused_table_id()?)
    }

    /// The state of the table the focused split pane shows, to change.
    pub fn focused_table_mut(&mut self) -> Option<&mut TableState> {
        let id = self.focused_table_id()?;
        self.tables.get_mut(id)
    }

    /// The table whose grid the focused split pane shows, a table view's or the
    /// one a `flatten` draws in place of a hosted query's text.
    ///
    /// It answers the same table whichever of its parts holds the focus.
    ///
    /// See also:
    /// - [`Self::focused_table_id`] for a table view alone.
    /// - [`table::query_table_id`] for the table hosted behind a text that shows.
    pub fn focused_grid_id(&self) -> Option<TableId> {
        let FocusTarget::SplitPane = self.focus else {
            return None;
        };
        match self.panes.pane(self.panes.focus()).view {
            View::Table(id) => Some(id),
            View::Editor(id) => table::flattened_over(self, id),
            _ => None,
        }
    }

    /// The state of the table [`Self::focused_grid_id`] answers.
    pub fn focused_grid(&self) -> Option<&TableState> {
        self.tables.get(self.focused_grid_id()?)
    }

    /// The state of the table [`Self::focused_grid_id`] answers, to change.
    pub fn focused_grid_mut(&mut self) -> Option<&mut TableState> {
        let id = self.focused_grid_id()?;
        self.tables.get_mut(id)
    }

    /// The table that shows in place of the focused split pane's text, as the
    /// rows of a hosted query's `flatten` do.
    ///
    /// A table view answers `None`, since it is a view of its own rather than a
    /// file's text.
    pub fn focused_flatten(&self) -> Option<&TableState> {
        match self.focused_table_id() {
            Some(_) => None,
            None => self.focused_grid(),
        }
    }

    /// The data diff the focused split pane shows, or `None` when focus sits
    /// on a dock or the focused pane shows something else.
    pub fn focused_data_diff_id(&self) -> Option<DataDiffId> {
        let FocusTarget::SplitPane = self.focus else {
            return None;
        };
        match self.panes.pane(self.panes.focus()).view {
            View::DataDiff(id) => Some(id),
            _ => None,
        }
    }

    /// The state of the data diff the focused split pane shows.
    pub fn focused_data_diff(&self) -> Option<&DataDiffState> {
        self.data_diffs.get(self.focused_data_diff_id()?)
    }

    /// The state of the data diff the focused split pane shows, to change.
    pub fn focused_data_diff_mut(&mut self) -> Option<&mut DataDiffState> {
        let id = self.focused_data_diff_id()?;
        self.data_diffs.get_mut(id)
    }

    /// The editor that takes the keys of a pane that shows `editor`, or `None`
    /// where a grid takes them.
    ///
    /// The query [`table::hosted`] behind a Structured Text editor takes them
    /// while it holds the focus, and the text keeps its own cursor and mode
    /// under it. Any other editor takes its own keys.
    ///
    /// A table that a `flatten` draws in place of the text takes them as a
    /// table view does, so no key moves or edits a text that does not show.
    pub fn pane_editor(&self, editor: EditorId) -> Option<EditorId> {
        if let Some(id) = table::flattened_over(self, editor) {
            return self.tables.get(id)?.focused_editor();
        }
        let query = table::hosted(self, editor)
            .and_then(|id| self.tables.get(id))
            .filter(|table| table.focus == TableFocus::Query)
            .map(|table| table.query_editor);
        Some(query.unwrap_or(editor))
    }

    /// The changes view the focused split pane shows, or `None` when focus sits
    /// on a dock or the focused pane shows something else.
    pub fn focused_diff_changes_id(&self) -> Option<DiffChangesId> {
        let FocusTarget::SplitPane = self.focus else {
            return None;
        };
        match self.panes.pane(self.panes.focus()).view {
            View::DiffChanges(id) => Some(id),
            _ => None,
        }
    }

    /// The state of the changes view the focused split pane shows.
    pub fn focused_diff_changes(&self) -> Option<&DiffChangesState> {
        self.diff_changes_views.get(self.focused_diff_changes_id()?)
    }

    /// The state of the changes view the focused split pane shows, to change.
    pub fn focused_diff_changes_mut(&mut self) -> Option<&mut DiffChangesState> {
        let id = self.focused_diff_changes_id()?;
        self.diff_changes_views.get_mut(id)
    }

    /// Stamp [`Self::band_pane`] for this paint.
    ///
    /// The focused split pane wins when it shows an editor, a changes view, or
    /// a data diff. Otherwise the band keeps the pane it tracked while that
    /// pane still shows one on screen, and else takes the first such pane in
    /// pane order. A dock that takes focus leaves the pane tree's focus in
    /// place, so it does not move the band.
    ///
    /// An editor whose hosted table is [`TableState::flattened`] is no such
    /// pane. A strip would map the text under the table, and a press on it
    /// would scroll that text unseen.
    pub fn refresh_band_pane(&mut self) {
        let flattened = |editor: EditorId| {
            table::hosted(self, editor).is_some_and(|id| self.tables[id].flattened)
        };
        let strip_pane = |id: PaneId| {
            self.panes.contains(id) && {
                let pane = self.panes.pane(id);
                pane.placement == Placement::Split
                    && match pane.view {
                        View::Editor(editor) => !flattened(editor),
                        View::DiffChanges(_) | View::DataDiff(_) => true,
                        _ => false,
                    }
            }
        };
        let shown = |id: PaneId| strip_pane(id) && !self.panes.pane(id).area.is_empty();

        let tracked = Some(self.panes.focus())
            .filter(|&id| strip_pane(id))
            .or_else(|| self.band_pane.filter(|&id| shown(id)))
            .or_else(|| {
                self.panes
                    .split_panes()
                    .map(|(id, _)| id)
                    .find(|&id| shown(id))
            });
        self.band_pane = tracked;
    }

    /// The view of the pane [`Self::band_pane`] names, while that pane lives.
    ///
    /// A close between two paints leaves the stamped id behind, so the lookup
    /// asks the pane tree before it reads the pane.
    pub fn band_view(&self) -> Option<&View> {
        let id = self.band_pane.filter(|&id| self.panes.contains(id))?;
        Some(&self.panes.pane(id).view)
    }

    /// The editor the single minimap band shows, `None` while it tracks a
    /// changes view, a data diff, or no pane.
    pub fn band_editor_id(&self) -> Option<EditorId> {
        match self.band_view()? {
            View::Editor(id) => Some(*id),
            _ => None,
        }
    }

    /// The changes view the single minimap band shows, `None` while it tracks
    /// an editor, a data diff, or no pane.
    pub fn band_diff_changes_id(&self) -> Option<DiffChangesId> {
        match self.band_view()? {
            View::DiffChanges(id) => Some(*id),
            _ => None,
        }
    }

    /// The data diff the single minimap band shows, `None` while it tracks an
    /// editor, a changes view, or no pane.
    pub fn band_data_diff_id(&self) -> Option<DataDiffId> {
        match self.band_view()? {
            View::DataDiff(id) => Some(*id),
            _ => None,
        }
    }

    /// What tab `idx` calls itself in the tab bar, taken from its focused
    /// pane's view.
    ///
    /// A pane on a revision buffer names the file and the commit, as
    /// `main.rs @ a1b2c3d`. A pane in the diff view names its file after a `±`,
    /// as `± main.rs`. A file measured against another file names the file the
    /// pane edits. A
    /// changes view counts the files its stack holds, as `± changes · 2
    /// files`. The conflict view counts the files its session resolves, as
    /// `conflicts U+00B7 2 files`, since the view steps through them all. Any
    /// other pane reads as [`Self::view_title`] names its view. An
    /// out-of-range index is empty.
    ///
    /// A `RenameTab` override wins over the derived name, so a renamed tab keeps
    /// its title no matter what its focused pane shows.
    pub fn tab_title(&self, idx: usize) -> String {
        if let Some(name) = self.tabs.get(idx).and_then(|tab| tab.name.as_ref()) {
            return name.clone();
        }
        if let Some(session) = self.conflict_tab(idx) {
            let files = session.files.len();
            let noun = if files == 1 { "file" } else { "files" };
            return format!("conflicts \u{b7} {files} {noun}");
        }

        let Some(tree) = self.tab_tree(idx) else {
            return String::new();
        };

        let view = &tree.pane(tree.focus()).view;
        if let View::Editor(id) = view
            && let Some(source) = self
                .editors
                .get(*id)
                .and_then(|editor| self.buffers.revision(editor.buffer_id))
        {
            let name = source
                .path
                .file_name()
                .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
            return format!("{name} @ {}", diff::short_sha(&source.sha));
        }
        match view {
            View::Editor(id) if self.editors.get(*id).is_some_and(|editor| editor.diff_view) => {
                format!("\u{b1} {}", self.view_title(view))
            },
            View::DiffChanges(id) => {
                let files = self
                    .diff_changes_views
                    .get(*id)
                    .map_or(0, |state| state.excerpts.len());
                let noun = if files == 1 { "file" } else { "files" };
                format!("\u{b1} changes \u{b7} {files} {noun}")
            },
            View::DataDiff(_) => format!("\u{b1} {}", self.view_title(view)),
            _ => self.view_title(view),
        }
    }

    /// The label tab `idx` shows in the tab bar, with the extension that
    /// follows it and the theme scope that colors that extension.
    ///
    /// A tab whose focused pane edits a file with a
    /// [`crate::file_tag::type_tag`], or shows such a file as a table, reads
    /// as the file's stem, then its extension as a suffix in the tag's scope.
    /// A gzip file's suffix holds both extensions, so `CHANGELOG.md.gz` reads
    /// `CHANGELOG` then `.md.gz`. A data diff's tab reads the same with `±`
    /// before the stem, as its title leads. A query's result has no file, and
    /// its tab reads `result` then `.json`. The text that a query's `into` would
    /// write keeps the tab of the file the query reads. Every other tab reads as
    /// [`Self::tab_title`] names it, with no suffix. So does a renamed tab,
    /// whose name is the user's, and a diff view, whose title leads with `±`.
    pub fn tab_label(&self, idx: usize) -> (String, Option<(String, &'static str)>) {
        let Some(name) = self.tab_file(idx).and_then(crate::file_tag::tagged_name) else {
            return (self.tab_title(idx), None);
        };
        let stem = match self.tab_focused_view(idx) {
            Some(View::DataDiff(_)) => format!("\u{b1} {}", name.stem),
            _ => name.stem,
        };
        (stem, Some((name.suffix, name.tag.scope)))
    }

    /// The conflict mark tab `idx` carries, or `None` for a tab whose file is
    /// neither unmerged nor resolved in the conflict view.
    ///
    /// The conflict view's own tab reads as unmerged until the view closes,
    /// whatever its files' states. A file the view applied reads as resolved
    /// before the next tally drops it from the unmerged list, since the
    /// apply's index write lands first.
    pub fn tab_conflict_mark(&self, idx: usize) -> Option<TabConflictMark> {
        if self.conflict_tab(idx).is_some() {
            return Some(TabConflictMark::Conflicted);
        }

        let shown = self.diff.linked_files.file_behind(self.tab_file(idx)?)?;
        let applied = self.conflict.as_ref().is_some_and(|session| {
            session
                .applied
                .iter()
                .any(|&index| session.files.get(index).is_some_and(|file| file == shown))
        });
        if applied {
            return Some(TabConflictMark::Resolved);
        }

        let relative = shown.strip_prefix(self.tree_root()).ok()?;
        self.repo_conflicted_files()?
            .binary_search_by(|file| file.as_path().cmp(relative))
            .ok()
            .map(|_| TabConflictMark::Conflicted)
    }

    /// The file the focused editor, table, or data diff of tab `idx` shows, or
    /// `None` for a renamed tab, a diff view, the conflict view, or a pane
    /// that is none of those.
    ///
    /// The conflict view's tab names its session, so it takes no file's
    /// extension and no file's mark. A table's tab is its source file's, as
    /// the file's own editor's tab would be, since the grid is that file shown
    /// as data, and so is a data diff's. A database's table answers `None`, so
    /// its tab reads the relation's name with no extension. An editor on a
    /// query's result answers as [`Self::editor_file`] does, so its tab takes
    /// the extension and no file's mark.
    fn tab_file(&self, idx: usize) -> Option<&Path> {
        if self.conflict_tab(idx).is_some() {
            return None;
        }
        self.tabs.get(idx).filter(|tab| tab.name.is_none())?;
        match self.tab_focused_view(idx)? {
            View::Editor(id) => {
                self.editors.get(*id).filter(|editor| !editor.diff_view)?;
                self.editor_file(*id)
            },
            View::Table(id) => self
                .buffers
                .path_for(self.tables.get(*id)?.source.buffer()?),
            View::DataDiff(id) => self.buffers.path_for(self.data_diffs.get(*id)?.buffer),
            _ => None,
        }
    }

    /// The view the focused pane of tab `idx` shows, or `None` for an index
    /// past the last tab.
    fn tab_focused_view(&self, idx: usize) -> Option<&View> {
        let tree = self.tab_tree(idx)?;
        Some(&tree.pane(tree.focus()).view)
    }

    /// The conflict session whose view tab `idx` shows, or `None` for a tab
    /// whose focused pane shows no conflict view.
    ///
    /// The view shows the session's current file in that file's own editor,
    /// so a focused pane on that editor shows the view, in a parked tab too.
    fn conflict_tab(&self, idx: usize) -> Option<&ConflictSession> {
        let tree = self.tab_tree(idx)?;
        let View::Editor(id) = tree.pane(tree.focus()).view else {
            return None;
        };
        self.conflict
            .as_ref()
            .filter(|session| session.file.editor_id == id)
    }

    /// The file editor `id` shows, or `None` for one with no file.
    ///
    /// The conflict view's merged column edits a scratch buffer, so its editor
    /// answers the file the view resolves. An editor on a query's result
    /// answers the result's name with no directory, so no file of the
    /// repository matches it. One on the text that a query's `into` would write
    /// answers the file the query reads, since that text is a preview in the pane
    /// of the file.
    fn editor_file(&self, id: EditorId) -> Option<&Path> {
        if let Some(session) = self
            .conflict
            .as_ref()
            .filter(|session| session.file.editor_id == id)
        {
            return Some(&session.file.path);
        }

        let buffer = self.editors.get(id)?.buffer_id;
        match self.buffers.read_only(buffer) {
            Some(ReadOnly::Output(_)) => {
                let (table, _) = derived::result_of(self, id)?;
                self.buffers.path_for(self.tables[table].source.buffer()?)
            },
            _ => self.buffers.data_name(buffer),
        }
    }

    /// What a pane that shows `view` calls itself in the tab bar.
    ///
    /// An editor names its file, or reads as scratch when it has none. A
    /// query's result has none either, and its editor reads as `result.json`.
    /// The text that a query's `into` would write reads as the file the query
    /// reads. The conflict view's merged column names the file the view resolves. A
    /// terminal or an agent names itself by the title its child set, cut to
    /// [`TAB_TITLE_MAX_COLS`], and by its kind until the child sets one. A
    /// commits list reads `commits`, in a parked tab too, and so does a rebase
    /// screen opened over that list. A table reads as its name, or as its
    /// database file's name while it shows the database's catalog. A saved
    /// relation's view reads as the table a restore makes of it reads, which
    /// is the database file's name when the table held the catalog or the view
    /// holds no relation, and the relation's qualified name otherwise. A data
    /// diff reads as its file's name. A run pane names its kind, an image
    /// names its file, and a label reads `pane`.
    pub fn view_title(&self, view: &View) -> String {
        match view {
            View::Editor(id) => self
                .editor_file(*id)
                .and_then(|path| path.file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "scratch".to_string()),
            View::Agent(id) => self.session_tab_title(*id, "agent"),
            View::Terminal(id) => self.session_tab_title(*id, "term"),
            View::Commits(_) => "commits".to_string(),
            View::DiffChanges(_) => "diff-changes".to_string(),
            View::Table(id) => self.tables.get(*id).map_or_else(
                || "table".to_string(),
                |table| match &table.catalog {
                    Some(catalog) => paths::display_name(&catalog.database),
                    None => table.name.clone(),
                },
            ),
            View::Database {
                path,
                relation,
                catalog,
            } => relation
                .as_ref()
                .filter(|_| !catalog)
                .map_or_else(|| paths::display_name(path), RelationRef::qualified),
            View::DataDiff(id) => self
                .data_diffs
                .get(*id)
                .map_or_else(|| "diff".to_string(), |state| state.name.clone()),
            View::Run(_) => "run".to_string(),
            View::Image { path, .. } => path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "image".to_string()),
            View::Label(_) => "pane".to_string(),
        }
    }

    /// The tab name of session `id`, which is its
    /// [`TermSession::display_title`], or `kind` while it has none.
    fn session_tab_title(&self, id: TermId, kind: &str) -> String {
        self.terms
            .get(id)
            .and_then(TermSession::display_title)
            .map(|title| cell_text::truncate_to_cols(title, TAB_TITLE_MAX_COLS))
            .unwrap_or_else(|| kind.to_string())
    }

    /// The editor in the focused pane or dock, and the buffer it shows.
    ///
    /// A run pane counts through its input editor, a changes view through its
    /// focused excerpt, so an empty stack has none, and a table view through its
    /// query or its cell editor while either holds the focus. An editor counts
    /// through the query hosted behind its text while the query holds the
    /// focus, and as a table view does while a table shows in place of its
    /// text, as [`Self::pane_editor`] answers. A modal or a paused rebase
    /// takes input ahead of the pane but is not part of it, so
    /// [`crate::app::Stoat::focused_editor_ids`] checks those first.
    pub fn focused_editor(&self) -> Option<(EditorId, BufferId)> {
        let view = match self.focus {
            FocusTarget::SplitPane => &self.panes.pane(self.panes.focus()).view,
            FocusTarget::Dock(dock_id) => &self.docks.get(dock_id)?.view,
        };
        match view {
            View::Editor(id) => {
                let editor = self.pane_editor(*id)?;
                Some((editor, self.editors.get(editor)?.buffer_id))
            },
            View::Run(id) => {
                let input = &self.runs.get(*id)?.input;
                Some((input.editor_id, input.buffer_id))
            },
            View::DiffChanges(id) => {
                let excerpt = self.diff_changes_views.get(*id)?.focused_excerpt()?;
                Some((excerpt.editor_id, excerpt.buffer_id))
            },
            View::Table(id) => {
                let editor = self.tables.get(*id)?.focused_editor()?;
                Some((editor, self.editors.get(editor)?.buffer_id))
            },
            _ => None,
        }
    }

    /// The buffer of the file the focused pane or dock shows.
    ///
    /// A table view answers its source's buffer whichever of its parts holds
    /// the focus, as does a table that shows in place of a file's text, and a
    /// database's table, which no buffer backs, answers `None`. A data diff
    /// answers the buffer of the file it diffs. Any other view answers the
    /// buffer of [`Self::focused_editor`].
    pub fn focused_buffer(&self) -> Option<BufferId> {
        if let Some(diff) = self.focused_data_diff() {
            return Some(diff.buffer);
        }
        match self.focused_grid() {
            Some(table) => table.source.buffer(),
            None => self.focused_editor().map(|(_, buffer)| buffer),
        }
    }

    /// Every pane tree of every tab and every window, the seated one first.
    ///
    /// Use this for questions about whether anything still references an
    /// editor, term, or buffer, since a pane in a parked tab or window layout
    /// references it just as much as a visible one. Rendering, focus, and
    /// layout want [`Self::panes`] instead.
    pub fn pane_trees(&self) -> impl Iterator<Item = &PaneTree> {
        std::iter::once(&self.panes)
            .chain(self.tabs.iter().filter_map(|t| t.parked.as_ref()))
            .chain(self.window_layouts.values())
    }

    /// Every pane tree of every tab and every window mutably, the seated one
    /// first. The read-only [`Self::pane_trees`] explains when to reach for
    /// this.
    pub fn pane_trees_mut(&mut self) -> impl Iterator<Item = &mut PaneTree> {
        std::iter::once(&mut self.panes)
            .chain(self.tabs.iter_mut().filter_map(|t| t.parked.as_mut()))
            .chain(self.window_layouts.values_mut())
    }

    /// Every Extended Window layout of the workspace, by window name.
    ///
    /// The seated window's layout is included. While a window is seated, its
    /// layout is [`Self::panes`] and its name has no entry in
    /// [`Self::window_layouts`].
    pub fn window_trees(&self) -> BTreeMap<&str, &PaneTree> {
        let mut trees: BTreeMap<&str, &PaneTree> = self
            .window_layouts
            .iter()
            .map(|(name, tree)| (name.as_str(), tree))
            .collect();
        if let LayoutSlot::Window(name) = &self.seat {
            trees.insert(name, &self.panes);
        }
        trees
    }

    /// The pane trees a frame of this workspace paints.
    ///
    /// Every open window paints each frame, the main window its active tab's
    /// tree and each Extended Window its layout, so this holds both whichever
    /// layout is seated. A parked tab's tree stays hidden and is left out.
    ///
    /// A window layout counts whether or not its window is open, since a
    /// workspace does not know which windows are.
    pub fn on_screen_trees(&self) -> impl Iterator<Item = &PaneTree> {
        self.tab_tree(self.active_tab)
            .into_iter()
            .chain(self.window_trees().into_values())
    }

    /// Run `act` on the editor of each pane that an input can reach.
    pub(crate) fn each_shown_editor(&mut self, mut act: impl FnMut(&mut EditorState)) {
        for (_, pane) in self.panes.shown_panes() {
            if let View::Editor(id) = pane.view
                && let Some(editor) = self.editors.get_mut(id)
            {
                act(editor);
            }
        }
    }

    /// The view of `tree` when it is one pane on a scratch buffer nobody used.
    ///
    /// That is the layout a window shows for a session that never used it.
    /// [`Self::merge_window_layout`] drops such a layout where it keeps
    /// another.
    pub fn untouched_scratch_view(&self, tree: &PaneTree) -> Option<View> {
        if tree.pane_count() != 1 {
            return None;
        }
        let (_, pane) = tree.shown_panes().next()?;
        let View::Editor(editor_id) = pane.view else {
            return None;
        };
        if pane.prev_view.is_some() {
            return None;
        }

        let editor = self.editors.get(editor_id)?;
        self.buffers
            .is_empty_scratch(editor.buffer_id)
            .then(|| pane.view.clone())
    }

    /// Move every pane of the layout held for window `name` into the main
    /// layout.
    ///
    /// The panes dock right of the main layout's focus in the order they had,
    /// the split panes in traversal order, then the floats, then any detached
    /// pane, each a split pane beside the one before. The main layout is the
    /// active tab's tree, since only the main window has tabs.
    ///
    /// A layout that is one untouched scratch pane is dropped with its editor
    /// and its buffer instead. That pane is what a window shows for a session
    /// that never used it, and merging it would add an empty pane to the main
    /// layout at every close.
    ///
    /// When the window's layout was seated, the main layout is seated and its
    /// focus lands on the moved pane that held the window's focus. Otherwise
    /// the main layout keeps its focus, so a window closed elsewhere moves
    /// nothing under the reader.
    ///
    /// The window's docks move to the main window too, so a name the
    /// workspace holds no layout for moves only its docks.
    pub fn merge_window_layout(&mut self, name: &str, executor: &Executor) {
        let seated = self.seat == LayoutSlot::Window(name.to_owned());
        if seated {
            self.seat_layout(LayoutSlot::Main, executor);
        }
        for dock in self.docks.values_mut() {
            if dock.window == name {
                dock.window = MAIN_WINDOW_NAME.to_owned();
            }
        }

        let Some(tree) = self.window_layouts.remove(name) else {
            return;
        };
        if let Some(view) = self.untouched_scratch_view(&tree) {
            drop(tree);
            view_lifecycle::dispose_view(self, executor, view, EditorDisposal::GcIfUnreferenced);
            return;
        }

        let (panes, focused) = tree.into_panes();
        let main = match self.seat == LayoutSlot::Main {
            true => &mut self.panes,
            false => self.tabs[self.active_tab]
                .parked
                .as_mut()
                .expect("a seated window layout leaves every tab parked"),
        };
        let kept = main.focus();
        let mut landed = kept;
        for (at, pane) in panes.into_iter().enumerate() {
            let id = main.adopt(pane);
            if at == focused {
                landed = id;
            }
        }
        main.set_focus(match seated {
            true => landed,
            false => kept,
        });
    }

    /// The buffers an editor holds, in any tab or dock.
    ///
    /// The buffer picker lists these buffers. A save keeps them all, except the
    /// buffer of a window layout that is one untouched scratch pane, which the
    /// save leaves out.
    pub fn held_buffers(&self) -> std::collections::HashSet<BufferId> {
        self.editors
            .values()
            .map(|editor| editor.buffer_id)
            .collect()
    }

    /// Whether any pane, in any tab, shows `editor_id`, a changes view holds
    /// it as an excerpt, the parked one included, a table covers it or holds
    /// it as its query's editor or its cell editor, or a data diff covers it.
    ///
    /// A data diff over a table reaches that table's editor through the table,
    /// which stays in the workspace while the diff covers it.
    ///
    /// A parked table does not count for the editor it waits behind. It returns
    /// to that editor alone, so it goes once the editor does.
    pub fn editor_referenced(&self, editor_id: EditorId) -> bool {
        let in_pane = self.pane_trees().any(|tree| {
            tree.shown_panes()
                .any(|(_, p)| matches!(p.view, View::Editor(eid) if eid == editor_id))
        });
        in_pane
            || self
                .diff_changes_views
                .values()
                .chain(&self.parked_diff_changes)
                .any(|state| {
                    state
                        .excerpts
                        .iter()
                        .any(|excerpt| excerpt.editor_id == editor_id)
                })
            || self.tables.values().any(|table| {
                !table.parked && table.covered == Some(View::Editor(editor_id))
                    || table.query_editor == editor_id
                    || table
                        .cell_edit
                        .as_ref()
                        .is_some_and(|edit| edit.input.editor_id == editor_id)
            })
            || self
                .data_diffs
                .values()
                .any(|state| state.covered == Some(View::Editor(editor_id)))
    }

    /// Whether a split or floating pane of any tab or window layout, or a dock,
    /// shows `term_id`.
    pub fn term_shown(&self, term_id: TermId) -> bool {
        let shows =
            |view: &View| matches!(view, View::Terminal(t) | View::Agent(t) if *t == term_id);
        let in_tree = |tree: &PaneTree| tree.shown_panes().any(|(_, pane)| shows(&pane.view));
        self.pane_trees().any(in_tree) || self.docks.values().any(|dock| shows(&dock.view))
    }

    /// Whether the program of session `term_id` still runs.
    pub fn term_runs(&self, term_id: TermId) -> bool {
        self.terms
            .get(term_id)
            .is_some_and(|session| !session.exited)
    }

    /// Where a view shows `term_id`, or `None` for a session that no view
    /// shows.
    pub fn term_location(&self, term_id: TermId) -> Option<ViewLocation> {
        self.locate(|view| matches!(view, View::Terminal(t) | View::Agent(t) if *t == term_id))
    }

    /// Where a pane or a dock shows `view`, or `None` for a view no surface
    /// shows.
    pub fn view_location(&self, view: &View) -> Option<ViewLocation> {
        self.locate(|candidate| candidate == view)
    }

    /// Where a pane or a dock shows an editor of `buffer`, or `None` for a
    /// buffer no surface shows.
    pub fn buffer_location(&self, buffer: BufferId) -> Option<ViewLocation> {
        self.locate(|view| match view {
            View::Editor(id) => self
                .editors
                .get(*id)
                .is_some_and(|editor| editor.buffer_id == buffer),
            _ => false,
        })
    }

    /// The first place whose view `shows` accepts, the panes before the docks.
    fn locate(&self, shows: impl Fn(&View) -> bool) -> Option<ViewLocation> {
        self.pane_location(|pane| shows(&pane.view)).or_else(|| {
            self.docks
                .iter()
                .find(|(_, dock)| shows(&dock.view))
                .map(|(id, _)| ViewLocation::Dock(id))
        })
    }

    /// End the wait of each pane that awaits `path`, whose read gave nothing to
    /// show.
    pub(crate) fn end_waits(&mut self, path: &Path) {
        for tree in self.pane_trees_mut() {
            for (_, pane) in tree.all_panes_mut() {
                pane.awaits.take_if(|awaited| awaited == path);
            }
        }
    }

    /// The place of the first pane that `holds` accepts.
    ///
    /// The search reads the seated layout first, then each parked tab's tree
    /// with the active tab's first, then the parked layouts of Extended
    /// Windows in name order. A tree's split panes come first, then its floats.
    pub(crate) fn pane_location(&self, holds: impl Fn(&Pane) -> bool) -> Option<ViewLocation> {
        let in_tree = |tree: &PaneTree| {
            tree.shown_panes()
                .find(|(_, pane)| holds(pane))
                .map(|(id, _)| id)
        };
        if let Some(pane) = in_tree(&self.panes) {
            return Some(match &self.seat {
                LayoutSlot::Main => ViewLocation::Pane {
                    tab: self.active_tab,
                    pane,
                },
                LayoutSlot::Window(name) => ViewLocation::Window {
                    window: name.clone(),
                    pane,
                },
            });
        }

        let tabs = std::iter::once(self.active_tab)
            .chain((0..self.tabs.len()).filter(|&tab| tab != self.active_tab));
        for tab in tabs {
            if let Some(pane) = self.tab_tree(tab).and_then(in_tree) {
                return Some(ViewLocation::Pane { tab, pane });
            }
        }

        self.window_layouts.iter().find_map(|(name, tree)| {
            Some(ViewLocation::Window {
                window: name.clone(),
                pane: in_tree(tree)?,
            })
        })
    }

    /// Stable identifier for this session across restarts.
    ///
    /// Keys the workspace's on-disk state file and its per-session agent hook
    /// socket, so external tooling addresses a live session by this value.
    pub fn uid(&self) -> WorkspaceUid {
        self.uid
    }

    /// The name this workspace shows.
    ///
    /// That is [`Self::name`] when it is set, else the file name of
    /// [`Self::git_root`], else `(unnamed)`. While a session restores into the
    /// workspace, it shows that one's name.
    pub fn display_name(&self) -> &str {
        display_name_of(self.restoring.as_ref(), &self.name, &self.git_root)
    }

    /// The uid of the session that this workspace stands for.
    ///
    /// That is [`Self::uid`], or the uid of a session on disk while that one
    /// restores into the workspace. A list of sessions goes by this, because the
    /// two are one session to the reader.
    pub fn session_uid(&self) -> WorkspaceUid {
        self.restoring
            .as_ref()
            .map_or(self.uid, |session| session.uid)
    }

    /// The uid that names this workspace's family, its parent's or its session's.
    pub fn family_root(&self) -> WorkspaceUid {
        self.parent.unwrap_or(self.session_uid())
    }

    /// True when the user did nothing in this workspace.
    ///
    /// Such a workspace has one tab with one un-split pane on an empty scratch
    /// buffer. It has no file buffer and no auxiliary state (docks, commits,
    /// rebase, runs, terminals). [`crate::app::Stoat::save_workspace`] skips
    /// it, so the state directory does not fill with empty session files.
    ///
    /// A window layout that is one empty scratch pane does not count, because
    /// showing a session in a window makes one. Any other window layout makes
    /// the workspace not fresh.
    ///
    /// An open transient input, such as a picker, the palette, or a prompt,
    /// does not count. It owns an editor and a scratch buffer outside the pane
    /// tree, so a quit while one is open writes no session file.
    pub fn is_fresh(&self) -> bool {
        let Some(main) = self.tab_tree(self.active_tab) else {
            return false;
        };
        let Some((_, pane)) = main.split_panes().next() else {
            return false;
        };
        let View::Editor(eid) = pane.view else {
            return false;
        };
        let Some(editor) = self.editors.get(eid) else {
            return false;
        };

        self.commit_lists.is_empty()
            && self.rebase.is_none()
            && self.rebase_active.is_none()
            && self.runs.is_empty()
            && self.terms.is_empty()
            && self.docks.is_empty()
            && self.tabs.len() == 1
            && main.shown_panes().count() == 1
            && self.buffers.is_untouched_scratch(editor.buffer_id)
            && self
                .window_trees()
                .values()
                .all(|tree| self.untouched_scratch_view(tree).is_some())
    }

    /// Clear the preview buffer's syntax and cancel any in-flight parse for it.
    ///
    /// The file finder reuses one preview buffer id for every file it shows, so
    /// an unfinished parse of the previously-previewed file would otherwise
    /// complete and paint its anchored tokens onto the swapped-in content.
    /// Cancelling the parse job stops the work as well as dropping its result,
    /// so a held arrow key through the finder leaves no parse running over text
    /// nothing will paint.
    pub(crate) fn reset_preview_syntax(&mut self, id: BufferId) {
        self.buffers.clear_syntax(id);
        self.cancel_parse_job(id);
        self.diff.invalidate(id, None);
    }

    /// Stop `id`'s parse and forget the job.
    ///
    /// Dropping the task alone would leave the parse running: the closure is
    /// already with the blocking pool, so the drop takes only the channel the
    /// result would come back on. The parse reads the flag as it goes, so a
    /// superseded one stops partway rather than running the file out.
    fn cancel_parse_job(&mut self, id: BufferId) {
        if let Some(job) = self.parse_jobs.remove(&id) {
            job.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Drop every piece of per-buffer state this workspace holds for `id`,
    /// called when the buffer closes.
    ///
    /// Nothing else drops these. The parse, diff, and index drivers key their
    /// caches and in-flight jobs by buffer, and each keeps its entry until
    /// something replaces it, so a closed buffer's entries otherwise sit there
    /// for the rest of the session. Four of the collections hold a `Task`, and
    /// dropping it cancels work whose result nothing reads any more.
    ///
    /// `path` releases the file's cached HEAD and index blobs, which are the
    /// bulk of what a long browsing session accumulates.
    ///
    /// The buffer's parses ran on the pool, so the next run-loop turn returns
    /// the pages their trees held to the kernel.
    pub fn release_buffer(&mut self, id: BufferId, path: Option<&Path>) {
        self.cancel_parse_job(id);
        self.partial_token_buffers.remove(&id);
        self.lexed.remove(&id);
        self.index_jobs.remove(&id);
        self.index_extractions.remove(&id);
        self.index_debounce.remove(&id);
        self.diff.release(id, path);
        SearchText::forget(&mut self.search_text, id);
        self.marks.retain(|&(buffer, _), _| buffer != id);
        alloc_trim::request();
    }

    /// Keep `extraction` for its buffer's next reindex.
    ///
    /// A job that a later reindex replaced still runs to its end, so two
    /// extractions of one buffer land in either order and the later version
    /// stays. An extraction of a closed buffer is dropped, since nothing
    /// releases it after the close.
    pub(crate) fn store_index_extraction(&mut self, extraction: Arc<Extraction>) {
        if self.buffers.get(extraction.buffer).is_none() {
            return;
        }
        let kept = self.index_extractions.get(&extraction.buffer);
        if kept.is_some_and(|kept| kept.version > extraction.version) {
            return;
        }
        self.index_extractions.insert(extraction.buffer, extraction);
    }

    /// Park `waiter` on `buffer` until the buffer leaves the editor.
    pub fn hold_buffer(&mut self, buffer: BufferId, waiter: BridgeWaiter) {
        self.editor_bridge_waiters
            .entry(buffer)
            .or_default()
            .push(waiter);
    }

    /// The outcome `buffer` leaves the editor with at this moment.
    ///
    /// It is abandoned when the buffer holds unsaved edits, and closed
    /// otherwise.
    pub(crate) fn bridge_outcome(&self, buffer: BufferId) -> BridgeOutcome {
        let dirty = self
            .buffers
            .get(buffer)
            .is_some_and(|buffer| buffer.read().expect("buffer poisoned").dirty);
        if dirty {
            BridgeOutcome::Abandoned
        } else {
            BridgeOutcome::Closed
        }
    }

    /// Tell every command parked on `buffer` that it left the editor with
    /// `outcome`.
    ///
    /// A command that already went away ignores the outcome.
    pub(crate) fn release_bridge_waiters(&mut self, buffer: BufferId, outcome: BridgeOutcome) {
        let waiters = self
            .editor_bridge_waiters
            .remove(&buffer)
            .unwrap_or_default();
        for waiter in waiters {
            let _ = waiter.done.send(outcome);
        }
    }

    /// Drop every waiter that connection `client` parked, since the command
    /// that waited through it no longer runs.
    ///
    /// The buffers stay open with their edits. A buffer that no other command
    /// waits on is an ordinary buffer again, which a quit leaves open.
    pub fn drop_client_waiters(&mut self, client: u64) {
        self.editor_bridge_waiters.retain(|_, waiters| {
            waiters.retain(|waiter| waiter.client != client);
            !waiters.is_empty()
        });
    }

    /// Every buffer a command waits on, with the label of the first command
    /// that parked on it.
    pub fn held_buffer_labels(&self) -> Vec<(BufferId, String)> {
        self.editor_bridge_waiters
            .iter()
            .filter_map(|(&buffer, waiters)| Some((buffer, waiters.first()?.label.clone())))
            .collect()
    }

    /// The buffer of the open commit message, or `None` with no draft or while
    /// its file is not open.
    pub fn commit_draft_buffer(&self) -> Option<BufferId> {
        self.commit_wait
            .as_ref()
            .and_then(|wait| self.buffers.id_for_path(&wait.draft.path))
    }

    /// Whether `pane` shows the open commit message as plain text, which is
    /// where its tray draws.
    pub fn shows_commit_draft(&self, pane: PaneId) -> bool {
        let Some(buffer) = self.commit_draft_buffer() else {
            return false;
        };
        if !self.panes.contains(pane) {
            return false;
        }
        let pane = self.panes.pane(pane);
        let View::Editor(editor) = pane.view else {
            return false;
        };
        self.editors.get(editor).is_some_and(|editor| {
            editor.buffer_id == buffer && !editor.diff_view && editor.conflict_view.is_none()
        })
    }

    /// Give the first command parked on `buffer` under the label `from` the
    /// label `to`, which the status row reads.
    pub fn relabel_held_buffer(&mut self, buffer: BufferId, from: &str, to: &str) {
        if let Some(waiter) = self
            .editor_bridge_waiters
            .get_mut(&buffer)
            .and_then(|waiters| waiters.iter_mut().find(|waiter| waiter.label == from))
        {
            waiter.label = to.to_string();
        }
    }

    /// Whether any state [`Self::release_buffer`] drops still exists for `id`,
    /// `path`'s cached diff base included.
    ///
    /// Most of the collections are private to this module, so a close test
    /// outside it has no other way to say that nothing was left behind. Kept
    /// beside `release_buffer` so the two lists stay the same list.
    #[cfg(any(test, feature = "test-support"))]
    pub fn holds_buffer_state(&self, id: BufferId, path: Option<&Path>) -> bool {
        self.parse_jobs.contains_key(&id)
            || self.partial_token_buffers.contains(&id)
            || self.lexed.contains_key(&id)
            || self.index_jobs.contains_key(&id)
            || self.index_extractions.contains_key(&id)
            || self.index_debounce.contains_key(&id)
            || self.diff.holds(id, path)
            || self.search_text.iter().any(|text| text.buffer == id)
            || self.marks.keys().any(|&(buffer, _)| buffer == id)
    }

    /// The buffer version of the extraction that `id`'s next reindex starts
    /// from, for a test outside this module that drives settles through the
    /// drain.
    #[cfg(any(test, feature = "test-support"))]
    pub fn index_extraction_version(&self, id: BufferId) -> Option<u64> {
        self.index_extractions
            .get(&id)
            .map(|extraction| extraction.version)
    }

    /// Force the next [`Self::drive_diff_jobs`] pass to recompute `id`'s diff
    /// map against `path`'s fresh blobs. See [`DiffState::invalidate`].
    pub fn invalidate_diff(&mut self, id: BufferId, path: &Path) {
        self.diff.invalidate(id, Some(path));
        self.diff_changes_epoch += 1;
    }

    /// The rows the range review approved in `path`, `None` before its first
    /// approval.
    pub fn approved_rows(&self, path: &Path) -> Option<Arc<ApprovedRows>> {
        self.diff.approved.get(path).cloned()
    }

    /// Record `rows` as the rows the range review approved in `path`, and
    /// re-diff `id`, the file's buffer, so its hunks read them.
    ///
    /// The cached blobs stay, since an approval writes nothing to git. A base
    /// change drops every file's rows.
    pub fn set_approved_rows(&mut self, id: BufferId, path: &Path, rows: ApprovedRows) {
        self.diff
            .approved
            .insert(path.to_path_buf(), Arc::new(rows));
        self.diff.invalidate(id, None);
        self.diff_changes_epoch += 1;
    }

    /// Mark the repo-wide hunk tally as owed. See [`DiffState::stale_tally`].
    pub fn stale_hunk_tally(&mut self) {
        self.diff.stale_tally();
    }

    /// Diff each blank buffer again whose file lies at or below `path`, which
    /// arrived in the working tree or left it.
    ///
    /// Such a buffer shows a removal for as long as the disk lacks its file, so
    /// its diff goes stale with no edit of its text. See [`diff::file_removed`].
    pub fn stale_blank_diffs(&mut self, path: &Path) {
        for id in self.buffers.blank_below(path) {
            self.diff.invalidate(id, None);
        }
    }

    /// Stale every buffer's diff map and blame. See [`DiffState::invalidate_all`]
    /// and [`BlameState::invalidate_all`].
    pub fn invalidate_all_diffs(&mut self) {
        self.diff.invalidate_all();
        self.blame.invalidate_all();
        self.diff_changes_epoch += 1;
    }

    /// Owe every buffer's diff map the colors of the style table in use. See
    /// [`DiffState::recolor`].
    pub fn recolor_diffs(&mut self) {
        self.diff.recolor();
    }

    /// Whether `id`'s installed diff map was computed for the buffer's current
    /// content and the current git state.
    ///
    /// False for a buffer edited past its recorded version, one whose map was
    /// invalidated, one that never had a map, and one whose map still waits
    /// for its colors. Callers that need fresh hunks pair this with
    /// [`Self::hunks_installed`] and [`Self::want_diff_map`], since the
    /// presence of a map alone does not prove it is current.
    pub fn diff_map_current(&self, id: BufferId) -> bool {
        let Some(shared) = self.buffers.get(id) else {
            return false;
        };
        let version = shared.read().expect("buffer poisoned").snapshot.version;
        self.diff.current(id, version)
    }

    /// A counter that moves each time a diff map is installed on any of the
    /// workspace's buffers. See [`DiffState::maps_epoch`].
    pub(crate) fn diff_maps_epoch(&self) -> u64 {
        self.diff.maps_epoch
    }

    /// The memo of parsed trees that the workspace's diffs share, so a reader
    /// of a base text's parse finds the tree a diff already built.
    pub fn diff_tree_cache(&self) -> TreeCache {
        self.diff.tree_cache.clone()
    }

    /// Whether `id`'s installed map holds the hunks for the buffer's current
    /// content, with its colors still owed. See [`DiffState::hunks_installed`].
    pub fn hunks_installed(&self, id: BufferId) -> bool {
        let Some(shared) = self.buffers.get(id) else {
            return false;
        };
        let version = shared.read().expect("buffer poisoned").snapshot.version;
        self.diff.hunks_installed(id, version)
    }

    /// Whether `id`'s hunks are on the blocking pool. See
    /// [`DiffState::want_pending`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn diff_map_pending(&self, id: BufferId) -> bool {
        self.diff.want_pending(id)
    }

    /// Run `landing` once `id`'s hunks land, and answer whether any are on the
    /// pool. See [`DiffState::add_landing`].
    pub fn add_diff_landing(&mut self, id: BufferId, landing: DiffLanding) -> bool {
        self.diff.add_landing(id, landing)
    }

    /// Keep a latched switch from setting `editor`'s view when `id`'s hunks
    /// land. See [`DiffState::drop_latched_view`].
    pub fn drop_latched_view(&mut self, id: BufferId, editor: EditorId) {
        self.diff.drop_latched_view(id, editor);
    }

    /// Start `id`'s hunks on the blocking pool, with `landing` to run once they
    /// land. See [`DiffState::want`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn want_diff_map(
        &mut self,
        executor: &Executor,
        fs_host: &Arc<dyn FsHost>,
        git_host: &Arc<dyn GitHost>,
        language_registry: &LanguageRegistry,
        syntax_styles: &SyntaxStyles,
        base_cache: &BaseHighlightCache,
        redraw_notify: &Arc<Notify>,
        id: BufferId,
        landing: Option<DiffLanding>,
    ) -> Option<DiffLanding> {
        self.diff.want(
            &self.buffers,
            &self.git_root,
            executor,
            fs_host,
            git_host,
            language_registry,
            syntax_styles,
            base_cache,
            redraw_notify,
            id,
            landing,
        )
    }

    /// Install every wanted map whose hunks landed. See
    /// [`DiffState::poll_wants`].
    pub fn poll_diff_wants(
        &mut self,
        language_registry: &LanguageRegistry,
    ) -> Vec<(BufferId, Vec<DiffLanding>)> {
        self.diff
            .poll_wants(&self.buffers, language_registry, &self.redraw_notify)
    }

    /// Point every buffer's diff at `base`, or back at the working tree's pick
    /// with `None`.
    ///
    /// The working tree's pick is the one the reader made through
    /// [`Self::set_worktree_base`], HEAD until they pick the index. A file
    /// measured against another file keeps its pair.
    ///
    /// Re-diffs the whole workspace. Every cached blob, and every diff still
    /// running, was read against the base being replaced, so none of them
    /// survive the change.
    pub fn set_diff_base(&mut self, base: Option<DiffBase>) {
        self.diff.base_override = base;
        self.diff.reset_for_new_base();
        self.diff_changes_epoch += 1;
    }

    /// Pick which of its two own bases the working tree diffs against.
    ///
    /// Installs the pick at once, so any revision, review, or proposal base
    /// gives way to it. The pick then holds through every later
    /// [`Self::set_diff_base`] with `None`.
    pub fn set_worktree_base(&mut self, base: WorktreeBase) {
        self.diff.worktree_base = base;
        self.set_diff_base(None);
    }

    /// Name `new_sha` as the commit under review where the base names `old_sha`.
    ///
    /// An amend rewrites the reviewed commit over the same parent. The base text
    /// does not change, so every diff map stays valid.
    pub fn follow_amended_commit(&mut self, old_sha: &str, new_sha: &str) {
        if let Some(DiffBase::Rev {
            origin: RevOrigin::ParentOf(commit),
            ..
        }) = &mut self.diff.base_override
            && *commit == old_sha
        {
            *commit = new_sha.to_string();
        }
    }

    /// What every file without a pair diffs against, `None` while the pick is
    /// the index and nothing displaces it.
    ///
    /// See also:
    /// - [`Self::pair_for`] for a file measured against another file.
    pub fn diff_base(&self) -> Option<&DiffBase> {
        self.diff.effective_base()
    }

    /// The other file that `path` measures against, `None` while it diffs
    /// against [`Self::diff_base`].
    pub fn pair_for(&self, path: &Path) -> Option<&PairBase> {
        self.diff.pairs.get(path)
    }

    /// Every file measured against another file, with its pair.
    pub fn pairs(&self) -> impl Iterator<Item = (&Path, &PairBase)> {
        self.diff
            .pairs
            .iter()
            .map(|(path, pair)| (path.as_path(), pair))
    }

    /// Measure `path` against `pair`, in place of any pair it had.
    ///
    /// Only `path` re-diffs. Every other file keeps its base, so the diffs in
    /// other tabs stay as they are.
    pub fn set_pair(&mut self, path: PathBuf, pair: PairBase) {
        let id = self.buffers.id_for_path(&path);
        self.diff.set_pair(path, pair, id);
    }

    /// Return `path` to [`Self::diff_base`], and answer whether it had a pair.
    ///
    /// Only `path` re-diffs.
    pub fn remove_pair(&mut self, path: &Path) -> bool {
        let id = self.buffers.id_for_path(path);
        self.diff.remove_pair(path, id)
    }

    /// Drop the base that displaces the working tree's pick, and answer
    /// whether one was installed.
    ///
    /// Closing one tab's diff view must not re-diff every other tab, so with
    /// nothing installed this resets nothing.
    pub fn drop_diff_base(&mut self) -> bool {
        if self.diff.base_override.is_none() {
            return false;
        }
        self.set_diff_base(None);
        true
    }

    /// The working tree's own base that [`Self::set_worktree_base`] picked.
    pub fn worktree_base(&self) -> WorktreeBase {
        self.diff.worktree_base
    }

    /// The repository's head, counts, and rebase state as the status bar reads
    /// them, or `None` before the first diff lands and for a root outside any
    /// repo.
    ///
    /// Refreshed by the diff pipeline rather than read on demand, since the
    /// counts cost a walk of every diff in the repository and the status bar
    /// asks every frame.
    pub fn repo_status(&self) -> Option<RepoStatus> {
        let tallies = self.diff.repo_hunk_tallies.as_ref()?;
        // The tally counts each untracked file as one unstaged hunk, and the
        // bar names the untracked files apart.
        let untracked = tallies.untracked.len();
        let (ahead, behind) = self.diff.upstream.unwrap_or_default();
        Some(RepoStatus {
            head: self.diff.repo_head.clone(),
            staged: tallies.staged,
            unstaged: tallies.unstaged.saturating_sub(untracked),
            untracked,
            ahead,
            behind,
            rebasing: self.diff.rebasing,
            merge_head: self.merge_state().map(|merge| {
                merge
                    .head_name
                    .clone()
                    .unwrap_or_else(|| diff::short_sha(&merge.head_sha))
            }),
        })
    }

    /// The merge in progress as the last tally read it, or `None` with no
    /// merge in progress, before the first tally lands, and outside a repo.
    pub(crate) fn merge_state(&self) -> Option<&MergeState> {
        self.diff.merge.as_ref()
    }

    /// The root of the working tree that holds [`Self::git_root`], or
    /// `git_root` itself while [`Self::repo_root`] is `None`.
    ///
    /// Every path of a tally starts here. A session that started in a folder of
    /// the repository has its `git_root` below this root, so a path relative to
    /// `git_root` matches no tally.
    pub(crate) fn tree_root(&self) -> &Path {
        self.repo_root.as_deref().unwrap_or(&self.git_root)
    }

    /// Hunks each changed file carries against HEAD, sorted by repo-relative
    /// path, or `None` before the first diff lands and outside a repo.
    ///
    /// The same tally [`Self::repo_status`] reads its totals from, so a
    /// list showing per-file counts and the bar showing the totals never
    /// disagree.
    pub fn repo_hunk_totals(&self) -> Option<&[(PathBuf, usize)]> {
        self.diff
            .repo_hunk_tallies
            .as_ref()
            .map(|tallies| tallies.per_file.as_slice())
    }

    /// Hunks each file carries over the index, sorted by repo-relative path, or
    /// `None` before the first tally lands and outside a repo.
    pub(crate) fn repo_unstaged_hunk_totals(&self) -> Option<&[(PathBuf, usize)]> {
        self.diff
            .repo_hunk_tallies
            .as_ref()
            .map(|tallies| tallies.unstaged_per_file.as_slice())
    }

    /// The files the index leaves unmerged, sorted by repo-relative path, or
    /// `None` before the first tally lands and outside a repo.
    pub(crate) fn repo_conflicted_files(&self) -> Option<&[PathBuf]> {
        self.diff
            .repo_hunk_tallies
            .as_ref()
            .map(|tallies| tallies.conflicted.as_slice())
    }

    /// The repository tally the diff pipeline last installed, or `None` before
    /// the first tally lands and outside a repo.
    ///
    /// The tally comes shared, so a caller holds it while it borrows the
    /// workspace mutably, as a frame does through its pane loop.
    pub fn repo_tallies(&self) -> Option<Arc<HunkTallies>> {
        self.diff.repo_hunk_tallies.clone()
    }

    /// How the file at the repo-relative `rel_path` stands against HEAD, as the
    /// installed tally names it.
    ///
    /// `None` before the first tally lands, outside a repo, and for a file the
    /// tally holds no change for.
    pub(crate) fn file_change(&self, rel_path: &Path) -> Option<&FileChange> {
        self.diff.repo_hunk_tallies.as_ref()?.change(rel_path)
    }

    /// Files changed since the revision base, absolute, as the last tally read
    /// them, or `None` under any other base.
    pub(crate) fn rev_changed_files(&self) -> Option<&[PathBuf]> {
        self.diff.rev_changed.as_deref()
    }

    /// Whether the repository tally is owed or on the pool, so the per-file
    /// totals are not yet the disk's.
    pub fn tally_pending(&self) -> bool {
        self.diff.tally_pending()
    }

    /// Install the repository tally when it lands and spawn one when a tally
    /// is owed, and report whether one landed.
    ///
    /// The changes view lists its files from the tally, so its pump drives the
    /// tally between frames as well as each frame's [`Self::drive_diff_jobs`].
    /// A landed tally stales every changes view's list.
    pub(crate) fn pump_tally(
        &mut self,
        executor: &Executor,
        git_host: &Arc<dyn GitHost>,
        redraw_notify: &Arc<Notify>,
    ) -> bool {
        let landed = self
            .diff
            .drive_tally(&self.git_root, executor, git_host, redraw_notify);
        if landed {
            self.land_tally();
        }
        landed
    }

    /// Bring the state read off the repository tally up to date with a tally
    /// that just landed.
    ///
    /// The changes view lists its files from the tally, so its lists go stale.
    /// The resolution notes belong to the merge the tally last saw, so a
    /// tally with no merge ends them. A root outside any repository has no
    /// tally, and the notes wait for the way back.
    fn land_tally(&mut self) {
        self.diff_changes_epoch += 1;
        if self.diff.repo_hunk_tallies.is_some() && self.diff.merge.is_none() {
            self.resolved_conflicts.clear();
        }
    }

    /// Install `diff_map` on `id` as if a job had produced it. See
    /// [`DiffState::install_test`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn install_test_diff_map(&mut self, id: BufferId, diff_map: DiffMap) {
        self.diff.install_test(&self.buffers, id, diff_map);
    }

    /// Populate visible git-tracked buffers' diff maps. See
    /// [`DiffState::drive`].
    ///
    /// The visible set is collected here, since which buffers are on screen is
    /// a question about panes and editors rather than about diffs.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn drive_diff_jobs(
        &mut self,
        executor: &Executor,
        fs_host: &Arc<dyn FsHost>,
        git_host: &Arc<dyn GitHost>,
        language_registry: &Arc<LanguageRegistry>,
        syntax_styles: &SyntaxStyles,
        base_cache: &BaseHighlightCache,
        redraw_notify: &Arc<Notify>,
    ) {
        let mut visible = std::mem::take(&mut self.visible_buffers);
        self.collect_visible_buffer_ids(&mut visible);

        let tally_landed = self.diff.drive(
            &self.buffers,
            &self.git_root,
            &visible,
            executor,
            fs_host,
            git_host,
            language_registry,
            syntax_styles,
            base_cache,
            redraw_notify,
        );
        if tally_landed {
            self.land_tally();
        }
        self.visible_buffers = visible;
    }

    /// Land and start the blames of the buffers that blamed panes show, and
    /// report whether one landed or started. See [`BlameState::pump`].
    pub fn pump_blame(
        &mut self,
        executor: &Executor,
        fs_host: &Arc<dyn FsHost>,
        git_host: &Arc<dyn GitHost>,
        redraw_notify: &Arc<Notify>,
    ) -> bool {
        let mut wanted = Vec::new();
        self.blamed_buffer_ids(&mut wanted);
        self.blame.pump(
            &self.buffers,
            &self.git_root,
            &wanted,
            executor,
            fs_host,
            git_host,
            redraw_notify,
        )
    }

    /// Resolve the blame rows of the buffers that blamed panes show. See
    /// [`BlameState::refresh_rows`].
    pub fn refresh_blame_rows(&mut self) {
        let mut wanted = Vec::new();
        self.blamed_buffer_ids(&mut wanted);
        self.blame.refresh_rows(&self.buffers, &wanted);
    }

    /// The buffers with a path or a revision that blamed split or floating panes
    /// of any layout on screen show, each once.
    fn blamed_buffer_ids(&self, out: &mut Vec<BufferId>) {
        for (_, pane) in self.on_screen_trees().flat_map(PaneTree::shown_panes) {
            let View::Editor(editor_id) = pane.view else {
                continue;
            };
            let Some(editor) = self.editors.get(editor_id) else {
                continue;
            };
            let id = editor.buffer_id;
            let blamable =
                self.buffers.path_for(id).is_some() || self.buffers.revision(id).is_some();
            if pane.blames(editor) && blamable && !out.contains(&id) {
                out.push(id);
            }
        }
    }

    /// Build a fresh [`EditorState`] for `buffer_id`, seeded with the buffer's
    /// retained tree-sitter and LSP tokens when the registry holds them.
    ///
    /// A re-shown buffer therefore paints styled on its first frame. Without the
    /// seed the fresh editor starts with empty highlight caches, and
    /// [`Self::drive_parse_jobs`] skips a version-current buffer, so it would
    /// otherwise stay unstyled until the next edit forces a reparse. The LSP
    /// tokens are seeded only while their cached version still matches the
    /// buffer, since a stale set would misplace the highlights.
    ///
    /// An editor of a data file in Data View seeds from
    /// [`StructuredDocs::colors`] in place of the tree-sitter tokens, since
    /// every other editor of the file draws those colors. An editor of a
    /// structured file the store holds a document of takes its
    /// [`StructuredDocs::facts`], which reach other editors only when a
    /// document lands.
    pub fn seeded_editor(
        &self,
        buffer_id: BufferId,
        buffer: SharedBuffer,
        executor: Executor,
    ) -> EditorState {
        let current_version = buffer.read().expect("buffer poisoned").snapshot.version;
        let mut editor = EditorState::new(buffer_id, buffer, executor, self.redraw_notify.clone());
        editor.parse = self.structured.facts(buffer_id).cloned();
        let channel = self
            .structured
            .colors(buffer_id)
            .or_else(|| self.buffers.tokens_for(buffer_id));
        if let Some(channel) = channel {
            editor
                .display_map
                .set_semantic_token_channel(buffer_id, channel.clone(), true);
        }
        if let Some(retained) = self.buffers.lsp_tokens_for(buffer_id)
            && retained.version == current_version
        {
            editor
                .display_map
                .set_lsp_token_channel(buffer_id, retained.channel);
        }
        editor
    }

    /// Drive background parse jobs: poll any in-flight tasks for completion,
    /// install their results, then spawn new jobs for visible buffers whose
    /// stored syntax version is stale.
    ///
    /// At most one job per buffer is in flight at a time. A buffer edited while
    /// its parse runs is not parsed again until that one lands, so the edit is
    /// picked up on the frame after. Anchors in the result are computed using
    /// the parsed snapshot, so they remain valid even if the buffer has been
    /// edited further while the parse was running.
    ///
    /// Returns each parse installed, with the rows it changed and what it
    /// restyled on screen. Callers holding per-buffer views of the tokens use
    /// the rows to bound their own re-coloring, as
    /// [`crate::minimap::MinimapContent::note_syntax_rows`] does, and the
    /// restyle to decide whether the landing earns a frame.
    ///
    /// A spawned job wakes the loop through `parse_notify` when it finishes,
    /// and the loop installs it without a frame unless it earns one.
    pub(crate) fn drive_parse_jobs(
        &mut self,
        executor: &Executor,
        syntax_styles: &SyntaxStyles,
        redraw_notify: &Arc<Notify>,
        parse_notify: &Arc<Notify>,
        retention: usize,
    ) -> Vec<ParseLanding> {
        // Ahead of this pass's parses, so a buffer that has gone quiet is
        // extracted before anything arms its timer again.
        self.drain_index_debounce(executor, redraw_notify);

        let mut installed: Vec<ParseLanding> = Vec::new();
        let waker = stoat_scheduler::notify_waker(parse_notify);
        let mut completed: Vec<ParseJobOutput> = Vec::new();
        self.parse_jobs.retain(|_, job| {
            let mut cx = Context::from_waker(&waker);
            match Pin::new(&mut job.task).poll(&mut cx) {
                Poll::Ready(Some(out)) => {
                    completed.push(out);
                    false
                },
                Poll::Ready(None) => false,
                Poll::Pending => true,
            }
        });
        for out in completed {
            self.install_parse_output(out, syntax_styles, executor, redraw_notify, &mut installed);
        }

        let mut visible = std::mem::take(&mut self.visible_buffers);
        self.collect_visible_buffer_ids(&mut visible);

        // The staleness checks come first so a settled buffer costs one lock
        // acquisition and nothing else. Its snapshot would otherwise be cloned
        // and dropped every frame, which is two rope clones per visible buffer
        // for an answer the version already gave.
        for &buffer_id in &visible {
            let Some(shared) = self.buffers.get(buffer_id) else {
                continue;
            };
            let cur_version = shared.read().expect("buffer poisoned").snapshot.version;

            // A buffer whose tokens cover only its viewport is not settled,
            // however current its tree is, so the version gate alone would
            // strand it there.
            if self.buffers.syntax_version(buffer_id) == Some(cur_version)
                && !self.partial_token_buffers.contains(&buffer_id)
            {
                continue;
            }
            // A job in flight owns this buffer's next parse whatever version it
            // targets, since only one runs per buffer at a time and the result
            // installs before another can start. A job left behind by an edit
            // it no longer covers is superseded on the frame after it lands.
            if self.parse_jobs.contains_key(&buffer_id) {
                continue;
            }
            let Some(lang) = self.buffers.language_for(buffer_id) else {
                installed.extend(self.lex_kit_buffer(buffer_id, cur_version, syntax_styles));
                continue;
            };

            // Detached, because a press that arrives first waits on the compile
            // in flight, which costs it no more than compiling the query itself.
            if self.warmed_languages.insert(lang.name) {
                executor
                    .spawn_blocking({
                        let lang = lang.clone();
                        move || lang.warm_queries()
                    })
                    .detach();
            }

            #[cfg(any(test, feature = "test-support"))]
            self.parse_snapshot_clones
                .set(self.parse_snapshot_clones.get() + 1);
            let snapshot = shared.read().expect("buffer poisoned").snapshot.clone();

            // Cloned rather than taken, so everything that reads the tree keeps
            // reading the last landed one while the job flies. Both clones are
            // refcount bumps. The spans are taken, since only the parse pipeline
            // reads them and at most one job per buffer is ever in flight.
            let prior = self.buffers.syntax(buffer_id).cloned();
            let prior_map = self.buffers.syntax_map(buffer_id).cloned();
            let prior_spans = self.buffers.take_token_spans(buffer_id);
            // The same parse's anchored tokens, index-aligned with the spans,
            // so the incremental path can hand a carried token back its anchor.
            let prior_anchors = self.buffers.tokens_for(buffer_id).cloned();

            // Only a parse with nothing to carry from takes the whole-file
            // capture walk, so only that one is worth narrowing.
            //
            // A buffer already owed a full walk is never narrowed again. It has
            // no spans either, so narrowing on that alone would re-run the
            // viewport forever and the rest of the file would never be styled.
            let viewport = (prior_spans.is_none()
                && !self.partial_token_buffers.contains(&buffer_id))
            .then(|| self.visible_rows(buffer_id))
            .flatten();

            // The result installs through the job poll a frame later. Until then
            // the registry still holds the last landed tree and token set, so
            // auto-indent, textobjects, and the highlight readers answer from
            // one edit ago rather than from nothing, and the carried tokens are
            // anchored so they stay on their text. A buffer opened for the first
            // time has no such state, and renders unstyled until its job lands.
            //
            // A blocking-pool run rather than a plain spawn, because the parse is
            // one non-yielding stretch of CPU and the app runs a current_thread
            // runtime. A spawned future would poll it on the run-loop thread and
            // freeze the UI until the whole file was done.
            let styles = syntax_styles.clone();
            let cancel = Arc::new(AtomicBool::new(false));
            let parse = executor.spawn_blocking({
                let cancel = cancel.clone();
                move || {
                    let mut prior = prior;
                    let mut prior_map = prior_map;
                    parse_buffer_step(
                        buffer_id,
                        snapshot,
                        &lang,
                        &mut prior,
                        &mut prior_map,
                        prior_spans.as_deref(),
                        prior_anchors.as_ref(),
                        &styles,
                        Some(&cancel),
                        viewport,
                    )
                }
            });
            let task = executor.spawn_with_redraw(parse_notify.clone(), parse);
            self.parse_jobs.insert(buffer_id, ParseJob { task, cancel });
        }

        // Cap retained highlight state, on the passes where a parse landed.
        // In-flight parse ids join the visible set so a completing job cannot
        // repopulate a just-evicted buffer.
        //
        // Tree-sitter state reaches the registry only through the install
        // above, so a pass that installed nothing has no new state to cap and
        // the walk over open buffers would find what the last one left. LSP
        // token sets are evictable too and install elsewhere, so a buffer
        // holding only those waits for some buffer's next parse.
        let mut protected = visible;
        protected.extend(self.parse_jobs.keys().copied());
        if !installed.is_empty() {
            let evicted = self.buffers.evict_hidden_highlights(&protected, retention);
            if !evicted.is_empty() {
                tracing::debug!(
                    target: "stoat::app",
                    evicted = evicted.len(),
                    cap = retention,
                    "evicted hidden highlight state"
                );
            }
        }
        // Handed back for its capacity alone. The eviction set grew past the
        // visible ids, and the next collect clears it before reading.
        self.visible_buffers = protected;

        installed
    }

    /// Color `buffer_id`'s text as Kit when it is a `.kit` file whose tokens
    /// are not of `version`, and answer the landing.
    ///
    /// A `.kit` file has no grammar for the parse pipeline, so its text is
    /// lexed here on the run loop, which [`kit_syntax::LEX_LIMIT`] keeps short.
    /// The tokens go where a parse's go, to the registry and to each editor of
    /// the buffer, so a later split seeds from them and a theme switch recolors
    /// them. An eviction drops the stored tokens and keeps the version, so a
    /// buffer shown again lexes again.
    fn lex_kit_buffer(
        &mut self,
        buffer_id: BufferId,
        version: u64,
        styles: &SyntaxStyles,
    ) -> Option<ParseLanding> {
        if !self
            .buffers
            .path_for(buffer_id)
            .is_some_and(kit_syntax::is_kit_path)
        {
            return None;
        }
        if self.lexed.get(&buffer_id) == Some(&version)
            && self.buffers.tokens_for(buffer_id).is_some()
        {
            return None;
        }
        let snapshot = {
            let shared = self.buffers.get(buffer_id)?;
            let buffer = shared.read().expect("buffer poisoned");
            if buffer.snapshot.visible_text.len() > kit_syntax::LEX_LIMIT {
                return None;
            }
            #[cfg(any(test, feature = "test-support"))]
            self.parse_snapshot_clones
                .set(self.parse_snapshot_clones.get() + 1);
            buffer.snapshot.clone()
        };

        let channel = kit_syntax::channel(&snapshot, styles);
        self.buffers.store_tokens(buffer_id, channel.clone());
        for editor in self.editors.values_mut() {
            if editor.buffer_id == buffer_id {
                editor
                    .display_map
                    .set_semantic_token_channel(buffer_id, channel.clone(), true);
            }
        }
        self.lexed.insert(buffer_id, version);
        Some(ParseLanding {
            buffer_id,
            changed_rows: None,
            restyle: ParseRestyle::Onscreen,
        })
    }

    /// Take one parse's result into the registry and every editor showing its
    /// buffer.
    ///
    /// Shared by the two ways a parse arrives, a completed background job and
    /// one the run loop ran inline, so the two cannot drift into installing
    /// different things.
    ///
    /// The tokens take the colors of `syntax_styles`. A background job brings
    /// the style table of its start, and the theme can change while it runs.
    fn install_parse_output(
        &mut self,
        out: ParseJobOutput,
        syntax_styles: &SyntaxStyles,
        executor: &Executor,
        redraw_notify: &Arc<Notify>,
        installed: &mut Vec<ParseLanding>,
    ) {
        // A narrowed walk's tokens describe the viewport alone, so its landing
        // counts as an on-screen restyle whatever its rows say.
        let restyled = out.captured.is_some()
            || out
                .restyled_rows
                .as_ref()
                .is_none_or(|rows| !rows.is_empty());
        let restyle = match restyled {
            true => self.restyle_reach(
                out.buffer_id,
                out.syntax.version,
                out.restyled_rows.clone().filter(|_| out.captured.is_none()),
            ),
            false => ParseRestyle::Unchanged,
        };
        installed.push(ParseLanding {
            buffer_id: out.buffer_id,
            changed_rows: out.changed_token_rows.clone(),
            restyle,
        });
        self.buffers
            .store_parse(out.buffer_id, out.syntax, out.syntax_map);

        // A viewport-only walk paints what is on screen but describes
        // nothing beyond it, so its spans are not kept. The next parse
        // would carry everything off screen forward as unchanged when it
        // was never captured. Without them that parse takes the whole-file
        // walk, which is exactly the follow-up this owes.
        if out.captured.is_some() {
            self.partial_token_buffers.insert(out.buffer_id);
        } else {
            self.partial_token_buffers.remove(&out.buffer_id);
            self.buffers
                .store_token_spans(out.buffer_id, out.token_spans.clone());
        }

        let token_channel = out
            .token_channel
            .with_interner(syntax_styles.interner.clone());
        self.buffers
            .store_tokens(out.buffer_id, token_channel.clone());
        // An editor of a data file in Data View draws the structured store's
        // channel, so the parse's tokens reach only the registry, which Text
        // and every reader of the tree take them from.
        let colored = self.structured.colors(out.buffer_id).is_some();
        for editor in self.editors.values_mut() {
            if editor.buffer_id == out.buffer_id && !colored {
                if !restyled {
                    CachedHighlightEndpoints::forget_if_collapsed(
                        &mut editor.highlight_endpoint_cache,
                    );
                }
                editor.display_map.set_semantic_token_channel(
                    out.buffer_id,
                    token_channel.clone(),
                    restyled,
                );
            }
        }
        self.arm_index_debounce(executor, redraw_notify, out.buffer_id);
    }

    /// Whether a restyle of `rows` in `buffer_id`, from a parse of its text at
    /// `version`, reaches a row an editor's viewport shows.
    ///
    /// Unknown rows count as on screen, and so do rows of a buffer edited since
    /// the parse started, whose row numbers no longer place them. A viewport
    /// whose edge falls on a block row has no buffer row there to compare, and
    /// it counts as on screen too.
    fn restyle_reach(
        &mut self,
        buffer_id: BufferId,
        version: u64,
        rows: Option<Range<u32>>,
    ) -> ParseRestyle {
        let Some(rows) = rows else {
            return ParseRestyle::Onscreen;
        };
        let current = self
            .buffers
            .get(buffer_id)
            .map(|shared| shared.read().expect("buffer poisoned").snapshot.version);
        if current != Some(version) {
            return ParseRestyle::Onscreen;
        }

        // A changes view paints each excerpt at the stack rows its layout gives
        // it, so an excerpt's editor shows the part of its rows inside the
        // stack's window, which its own viewport does not track.
        let Workspace {
            editors,
            diff_changes_views,
            ..
        } = self;
        let mut stacked: Vec<(EditorId, Option<Range<u32>>)> = Vec::new();
        for state in diff_changes_views.values() {
            for excerpt in &state.excerpts {
                if excerpt.buffer_id == buffer_id {
                    let rows = diff_changes::excerpt_rows(excerpt, editors);
                    let shown = diff_changes::shown_excerpt_rows(state, excerpt, rows);
                    stacked.push((excerpt.editor_id, shown));
                }
            }
        }

        for (id, editor) in editors.iter_mut() {
            if editor.buffer_id != buffer_id {
                continue;
            }
            let (first, last) = match stacked
                .iter()
                .find(|(excerpt_editor, _)| *excerpt_editor == id)
            {
                Some((_, Some(shown))) => (shown.start, shown.end - 1),
                Some((_, None)) => continue,
                None => {
                    let Some(height) = editor.viewport_rows else {
                        continue;
                    };
                    let last = editor.scroll_row.saturating_add(height.saturating_sub(1));
                    (editor.scroll_row, last)
                },
            };
            let snapshot = editor.display_map.snapshot();
            let last = last.min(snapshot.max_point().row);
            let shown = snapshot
                .display_to_buffer(DisplayPoint::new(first, 0))
                .zip(snapshot.display_to_buffer(DisplayPoint::new(last, 0)));
            match shown {
                Some((top, bottom)) if rows.start > bottom.row || rows.end <= top.row => {},
                _ => return ParseRestyle::Onscreen,
            }
        }
        ParseRestyle::Offscreen
    }

    /// The display rows an editor is currently showing of `buffer_id`.
    ///
    /// The first editor found on it, since a buffer shown twice is rare and
    /// either viewport is a reasonable place to style first. [`None`] when no
    /// editor shows it or none has been laid out yet, which is the preview and
    /// just-opened cases, and leaves the caller to walk the whole file.
    fn visible_rows(&self, buffer_id: BufferId) -> Option<Range<u32>> {
        self.editors
            .values()
            .find(|editor| editor.buffer_id == buffer_id)
            .and_then(|editor| {
                let rows = editor.viewport_rows?;
                Some(editor.scroll_row..editor.scroll_row.saturating_add(rows))
            })
    }

    /// The two panes a pair diff compares, in layout order, each with the
    /// buffer of its file.
    ///
    /// A pair is exactly two split panes that show an editor over a buffer with
    /// a file path, on two different buffers. A pane of any other kind is
    /// passed over, so two files beside a run pane are a pair. A third file
    /// pane leaves no pair, because nothing says which two to compare. A pane
    /// that shows a query's result counts as one of the file the query reads.
    ///
    /// The first entry is the pane earlier in [`PaneTree::split_panes`] order,
    /// the left pane of a side-by-side split and the top pane of a stacked one.
    /// A covered pane under a widen still counts, because the widen hides a
    /// pane and does not close it.
    pub fn pair_panes(&self) -> Option<[(PaneId, BufferId); 2]> {
        let mut files = self.panes.split_panes().filter_map(|(pane_id, pane)| {
            let View::Editor(editor_id) = pane.view else {
                return None;
            };
            let file = derived::file_editor(self, editor_id);
            let buffer_id = self.editors.get(file)?.buffer_id;
            self.buffers.path_for(buffer_id)?;
            Some((pane_id, buffer_id))
        });
        let pair = [files.next()?, files.next()?];
        (files.next().is_none() && pair[0].1 != pair[1].1).then_some(pair)
    }

    /// Buffer ids shown in the editor of a split or floating pane of any layout
    /// on screen or held as a preview, deduplicated. Drives which buffers the
    /// background parse and diff jobs keep current.
    fn collect_visible_buffer_ids(&self, visible: &mut Vec<BufferId>) {
        visible.clear();
        for (_, pane) in self.on_screen_trees().flat_map(PaneTree::shown_panes) {
            match pane.view {
                View::Editor(editor_id) => {
                    if let Some(editor) = self.editors.get(editor_id)
                        && !visible.contains(&editor.buffer_id)
                    {
                        visible.push(editor.buffer_id);
                    }
                },
                // An excerpt's diff map has to follow its buffer's edits and
                // stages, since the excerpt refolds when the map moves. A
                // dropped excerpt's map follows the undo that lists its file
                // again.
                View::DiffChanges(id) => {
                    let state = self.diff_changes_views.get(id);
                    let excerpts = state.map_or(&[][..], |state| &state.excerpts);
                    let dropped = state
                        .and_then(|state| state.dropped.as_ref())
                        .map(|dropped| &dropped.excerpt);
                    for excerpt in excerpts.iter().chain(dropped) {
                        if !visible.contains(&excerpt.buffer_id) {
                            visible.push(excerpt.buffer_id);
                        }
                    }
                },
                View::DataDiff(id) => {
                    if let Some(state) = self.data_diffs.get(id)
                        && !visible.contains(&state.buffer)
                    {
                        visible.push(state.buffer);
                    }
                },
                View::Label(_)
                | View::Run(_)
                | View::Agent(_)
                | View::Terminal(_)
                | View::Commits(_)
                | View::Table(_)
                | View::Image { .. }
                | View::Database { .. } => {},
            }
        }
        for id in self.buffers.preview_buffer_ids() {
            if !visible.contains(&id) {
                visible.push(id);
            }
        }
    }

    /// Detect and assign a language to every path-bearing buffer that
    /// lacks one, resolving the path's extension through `registry`.
    ///
    /// Session restore (via [`Self::restore_state`]) rebuilds buffers
    /// with no language, and the parse pipeline only highlights buffers
    /// that have one, so this runs once after a restore to re-detect
    /// them. Idempotent and safe to call unconditionally -- buffers that
    /// already have a language are left untouched, so buffers opened
    /// during the session are unaffected.
    pub fn assign_languages_from_paths(&mut self, registry: &LanguageRegistry) {
        for (id, path) in self.buffers.buffers_needing_language() {
            if let Some(lang) = registry.for_path(&path) {
                self.buffers.set_language(id, lang);
            }
        }
    }

    /// Wait out `buffer_id`'s typing before extracting its symbols again.
    ///
    /// Replaces any timer already waiting on this buffer, so a burst of parses
    /// leaves one survivor and costs one extract. The buffer id travels rather
    /// than its text, because the text a keystroke armed with is already stale
    /// by the time the window elapses.
    fn arm_index_debounce(
        &mut self,
        executor: &Executor,
        redraw_notify: &Arc<Notify>,
        buffer_id: BufferId,
    ) {
        let tx = self.index_fire_tx.clone();
        let timer_executor = executor.clone();
        let task = executor.spawn_with_redraw(redraw_notify.clone(), async move {
            timer_executor.timer(INDEX_EDIT_DEBOUNCE).await;
            let _ = tx.send(buffer_id);
        });
        self.index_debounce.insert(buffer_id, task);
    }

    /// Extract the symbols of every buffer whose debounce has elapsed.
    ///
    /// Reads each buffer's rope here rather than carrying it through the timer,
    /// so the extract sees the text as it stands now.
    fn drain_index_debounce(&mut self, executor: &Executor, redraw_notify: &Arc<Notify>) {
        let mut fired = Vec::new();
        while let Ok(buffer_id) = self.index_fire_rx.try_recv() {
            fired.push(buffer_id);
        }

        for buffer_id in fired {
            self.enqueue_reindex(executor, redraw_notify, buffer_id, false);
        }
    }

    /// The buffer's current snapshot paired with the parse tree describing it
    /// and the buffer's last extraction, or `None` once the buffer is gone.
    ///
    /// The tree comes back only when its version matches the text's. That is
    /// the common case, since a reindex is asked for after the parse for this
    /// version landed, and extraction then skips re-parsing the file. An edit
    /// since that parse leaves the versions apart, and a tree built from other
    /// text puts every symbol range somewhere else, so that case parses again.
    fn reindex_inputs(
        &self,
        buffer_id: BufferId,
    ) -> Option<(TextBufferSnapshot, Option<Tree>, Option<Arc<Extraction>>)> {
        let snapshot = self
            .buffers
            .get(buffer_id)
            .map(|shared| shared.read().expect("buffer poisoned").snapshot.clone())?;

        let tree = self
            .buffers
            .syntax(buffer_id)
            .filter(|syntax| syntax.version == snapshot.version)
            .map(|syntax| syntax.tree.clone());
        let previous = self.index_extractions.get(&buffer_id).cloned();

        Some((snapshot, tree, previous))
    }

    /// Spawn a live re-index of `buffer_id` from its current text.
    ///
    /// `persist` writes the shard and manifest entry when the update lands,
    /// which a save asks for and an edit does not. Skips buffers with no file
    /// path, no resolved language, a language the index takes nothing from, or
    /// no text left to read. The spawned job is stored so it is not cancelled,
    /// replacing any prior one for the buffer.
    ///
    /// Drops the buffer's pending edit debounce, since this extract covers the
    /// same text that timer fires to extract.
    pub fn enqueue_reindex(
        &mut self,
        executor: &Executor,
        redraw_notify: &Arc<Notify>,
        buffer_id: BufferId,
        persist: bool,
    ) {
        self.index_debounce.remove(&buffer_id);

        let Some(path) = self.buffers.path_for(buffer_id).map(|p| p.to_path_buf()) else {
            return;
        };
        let Some(language) = self.buffers.language_for(buffer_id) else {
            return;
        };
        if !indexable(&language) {
            return;
        }
        let Some((snapshot, tree, previous)) = self.reindex_inputs(buffer_id) else {
            return;
        };
        let target = ReindexTarget {
            git_root: self.git_root.clone(),
            language,
            path,
            snapshot,
            tree,
            previous,
            persist,
        };
        let task = reindex_buffer(
            executor,
            self.index_update_tx.clone(),
            redraw_notify.clone(),
            target,
        );
        self.index_jobs.insert(buffer_id, task);
    }

    /// Start the code index over, for a [`Self::git_root`] that moved, or that
    /// another working tree took the place of.
    ///
    /// The index knows a file by its path below the root, so nothing in it holds
    /// for another root, and neither does a trail over its symbols. A build adds
    /// to the index and takes nothing out, so what only the tree before held
    /// goes here. No job of the root before reaches the workspace from here on,
    /// and a build of that root stops its scan.
    ///
    /// Each open buffer is indexed again, by its own text. The files on disk
    /// take a [`crate::app::Stoat::start_index_build`].
    pub fn reset_index(&mut self, executor: &Executor, redraw_notify: &Arc<Notify>) {
        let (tx, rx) = mpsc::unbounded_channel();
        self.index_update_tx = tx;
        self.index_update_rx.close();
        let left = (
            std::mem::replace(&mut self.index_update_rx, rx),
            std::mem::take(&mut self.code_graph),
            std::mem::take(&mut self.file_paths),
        );
        // Freeing the index of a large tree takes longer than a frame.
        executor.spawn_blocking(move || drop(left)).detach();

        self.index_build = None;
        self.index_generation += 1;
        self.trail = None;

        for buffer in self.buffers.summaries() {
            self.enqueue_reindex(executor, redraw_notify, buffer.id, false);
        }
    }

    /// A copy of the diff memo for a scan that runs off the run loop.
    ///
    /// The scan decides per file whether the ranges it already has still hold.
    /// It runs with no borrow on the workspace, so it carries its own copy of
    /// what the memo knew when it started.
    pub fn changed_ranges_memo_snapshot(&self) -> ChangedRangesMemo {
        self.changed_ranges_memo.clone()
    }

    /// Replace [`Self::changed_ranges`] with what `scan` found, and take on the
    /// entries it had to diff.
    ///
    /// A scan armed before an edit lands after it, and installs ranges measured
    /// against text the tree has moved past. The next scan corrects them, which
    /// is the same staleness the synchronous path had against any change made
    /// during the scan itself.
    pub fn install_changed_ranges(&mut self, scan: ChangedRangesScan) {
        self.changed_ranges = scan.ranges;
        for (fid, base_hash, buffer_hash, ranges) in scan.computed {
            #[cfg(any(test, feature = "test-support"))]
            {
                self.changed_ranges_recomputes += 1;
            }
            self.changed_ranges_memo
                .insert(fid, (base_hash, buffer_hash, ranges));
        }
    }

    pub fn layout(&mut self, total_area: Rect) {
        self.panes.resize(total_area);

        // Inset the dock vertically so it reads as an edge-attached popover rather
        // than a full-height pane. One row of breathing space top and bottom puts
        // the dock at ~95% of the workspace height on typical terminals.
        let vertical_margin: u16 = 1;
        let dock_y = total_area.y + vertical_margin;
        let dock_height = total_area
            .height
            .saturating_sub(vertical_margin.saturating_mul(2));

        let Self { seat, docks, .. } = self;
        for dock in docks
            .values_mut()
            .filter(|dock| dock.window == seat.window_name())
        {
            let width = dock.effective_width().min(total_area.width);
            if width == 0 || dock_height == 0 {
                dock.area = Rect::default();
                continue;
            }
            let x = match dock.side {
                DockSide::Left => total_area.x,
                DockSide::Right => total_area.x + total_area.width - width,
            };
            dock.area = Rect::new(x, dock_y, width, dock_height);
        }

        self.fit_terms_to_panes();
    }

    /// Resize every hosted agent's emulator and PTY to its pane's content area,
    /// so an agent reflows whenever the layout that frames it changes.
    ///
    /// Runs on every [`Self::layout`], but [`TermSession::fit`] skips agents
    /// already at the right size, so a steady layout issues no PTY resizes. The
    /// content area is the pane's whole area, which is the rectangle the renderer
    /// composites the emulator into.
    ///
    /// Only the terms of the seated layout in [`Self::panes`] are fitted. A
    /// parked layout's terms keep their sizes until a layout pass runs with that
    /// layout seated.
    ///
    /// A term with a grid in [`Self::term_pool_grids`] takes that grid instead,
    /// since stoatty draws it at another font size than the content area's
    /// cells. A floating pane's term takes the pane's own rows and columns,
    /// because a float's terminal draws on the live grid at the cell size. A
    /// closed term's grid is dropped here.
    ///
    /// A term that several panes show takes the size of the first of them in
    /// [`PaneTree::shown_panes`] order.
    fn fit_terms_to_panes(&mut self) {
        // The walk reads the pane tree while the fit writes to the terms, so
        // both fields are borrowed apart rather than the ids being collected to
        // get one loop out of the way of the other.
        let Self {
            panes,
            terms,
            term_pool_grids,
            ..
        } = self;
        term_pool_grids.retain(|id, _| terms.contains_key(*id));
        // One PTY has one size, so a second fit for another pane changes it
        // back on every layout, and the child repaints for each change.
        let mut fitted: Vec<TermId> = Vec::new();
        for (_, pane) in panes.shown_panes() {
            let (View::Agent(id) | View::Terminal(id)) = pane.view else {
                continue;
            };
            if pane.area.width == 0 || pane.area.height == 0 || fitted.contains(&id) {
                continue;
            }
            let content = pane.area;
            let (rows, cols) = term_pool_grids
                .get(&id)
                .copied()
                .filter(|_| pane.placement == Placement::Split)
                .unwrap_or((content.height, content.width));
            if let Some(agent) = terms.get_mut(id) {
                agent.fit(rows, cols);
            }
            fitted.push(id);
        }
    }
}

/// The name a workspace with `restoring`, `name` and `git_root` shows, as
/// [`Workspace::display_name`] answers it.
///
/// It borrows the three fields alone. A frame holds the name while it paints the
/// panes, and that paint borrows the rest of the workspace mutably.
pub fn display_name_of<'a>(
    restoring: Option<&'a SavedSession>,
    name: &'a str,
    git_root: &'a Path,
) -> &'a str {
    let name = restoring.map_or(name, |session| &session.name);
    if !name.is_empty() {
        return name;
    }
    git_root
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("(unnamed)")
}

/// The kind of content `view` shows, by the name the `pane` keymap predicate
/// matches on.
///
/// The `stoat api` reports name a pane's kind with the same word, so a kind an
/// agent reads back works as a binding condition.
pub fn view_kind(view: &View) -> &'static str {
    match view {
        View::Label(_) => "label",
        View::Editor(_) => "editor",
        View::Run(_) => "run",
        View::Agent(_) => "agent",
        View::Terminal(_) => "terminal",
        View::Commits(_) => "commits",
        View::DiffChanges(_) => "diff_changes",
        View::Table(_) | View::Database { .. } => "table",
        View::DataDiff(_) => "data_diff",
        View::Image { .. } => "image",
    }
}

#[cfg(test)]
mod tests {
    use super::{ParseJob, Workspace};
    use crate::{buffer::BufferId, code_index::build::IndexUpdate};
    use std::{
        path::{Path, PathBuf},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };
    use stoat_language::LanguageRegistry;
    use stoat_scheduler::{Task, TestScheduler};

    #[test]
    fn assign_languages_from_paths_detects_rust() {
        let executor = Arc::new(TestScheduler::new()).executor();
        let mut ws = Workspace::new(PathBuf::new(), &executor, crate::test_notify());
        let (id, _) = ws.buffers.open(Path::new("/repo/foo.rs"), "fn main() {}");

        assert_eq!(ws.buffers.language_for(id).map(|l| l.name), None);

        ws.assign_languages_from_paths(&LanguageRegistry::standard());

        assert_eq!(ws.buffers.language_for(id).map(|l| l.name), Some("rust"));
    }

    /// A JSON grammar yields no symbol, so a settled edit of a JSON buffer
    /// spawns no extraction.
    #[test]
    fn a_json_buffer_settle_spawns_no_reindex() {
        let executor = Arc::new(TestScheduler::new()).executor();
        let mut ws = Workspace::new(PathBuf::from("/repo"), &executor, crate::test_notify());
        let (id, _) = ws
            .buffers
            .open(Path::new("/repo/data.json"), "{\"a\": 1}\n");
        ws.assign_languages_from_paths(&LanguageRegistry::standard());

        ws.enqueue_reindex(&executor, &crate::test_notify(), id, false);
        assert_eq!(
            (
                ws.buffers.language_for(id).map(|l| l.name),
                ws.index_jobs.contains_key(&id),
            ),
            (Some("json"), false),
            "a resolved json buffer takes no reindex job",
        );
    }

    /// A settle keeps what it extracted, and the next settle of the buffer
    /// starts from it. The newest settle's extraction stays when an older one
    /// lands after it, and nothing stays once the buffer closes.
    #[test]
    fn a_second_settle_starts_from_the_stored_extraction() {
        let scheduler = Arc::new(TestScheduler::new());
        let executor = scheduler.executor();
        let mut ws = Workspace::new(PathBuf::from("/repo"), &executor, crate::test_notify());
        let (id, buffer) = ws.buffers.open(Path::new("/repo/a.rs"), "fn a() {}\n");
        ws.assign_languages_from_paths(&LanguageRegistry::standard());

        let settle = |ws: &mut Workspace| {
            ws.enqueue_reindex(&executor, &crate::test_notify(), id, false);
            scheduler.run_until_parked();
            let Ok(IndexUpdate::Reindex {
                extraction: Some(extraction),
                ..
            }) = ws.index_update_rx.try_recv()
            else {
                panic!("a buffer settle sends its extraction");
            };
            extraction
        };
        let stored = |ws: &Workspace| -> Vec<(BufferId, u64)> {
            ws.index_extractions
                .iter()
                .map(|(&id, extraction)| (id, extraction.version))
                .collect()
        };

        let first = settle(&mut ws);
        ws.store_index_extraction(first.clone());
        buffer.write().unwrap().edit(9..9, "\nfn b() {}");
        let handed = ws
            .reindex_inputs(id)
            .and_then(|(_, _, previous)| previous)
            .map(|previous| previous.version);
        let second = settle(&mut ws);
        ws.store_index_extraction(second.clone());
        ws.store_index_extraction(first.clone());
        assert_eq!(
            (handed, stored(&ws)),
            (Some(first.version), vec![(id, second.version)]),
            "the second settle got the first, and a late first left the second in place",
        );

        let path = ws.buffers.remove(id);
        ws.release_buffer(id, path.as_deref());
        ws.store_index_extraction(second);
        assert_eq!(stored(&ws), [], "a closed buffer keeps no extraction");
    }

    #[test]
    fn reset_preview_syntax_cancels_in_flight_parse() {
        let executor = Arc::new(TestScheduler::new()).executor();
        let mut ws = Workspace::new(PathBuf::new(), &executor, crate::test_notify());
        let (id, _) = ws.buffers.new_scratch_preview();
        let cancel = Arc::new(AtomicBool::new(false));
        ws.parse_jobs.insert(
            id,
            ParseJob {
                task: Task::Ready(None),
                cancel: cancel.clone(),
            },
        );

        ws.reset_preview_syntax(id);

        assert!(
            !ws.parse_jobs.contains_key(&id),
            "swapping preview content drops the prior file's parse job"
        );
        // Dropping the task cancels nothing, the closure being with the pool
        // already. The flag is what the parse itself reads.
        assert!(
            cancel.load(Ordering::Relaxed),
            "and stops the parse rather than only dropping its result",
        );
    }
}
