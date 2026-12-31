//! The debounce arms and drains that turn bursts of filesystem noise into work.
//!
//! A watcher reports every write a build makes, an editor's save reports several
//! events for one file, and a checkout reports thousands at once. Reacting to
//! each one directly would reindex, re-diff, and re-search far more than the user
//! changed, so each consumer here collects paths into a pending set and arms a
//! timer. The drains run from the app's update loop and hand over whatever the
//! window collected.
//!
//! Every function takes the app by reference and reads its channel, task, and
//! pending-set fields directly, which is the crate's shape for a subsystem that
//! drives the app rather than living inside it.

use crate::{
    app::Stoat,
    auto_reload,
    host::{FsEventKind, FsMetadata, GitRepo},
    lsp::util,
    window_state::WindowMemory,
    workspace::WorkspaceId,
};
use lsp_types::{DidChangeWatchedFilesParams, FileChangeType, FileEvent};
use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    sync::Arc,
};
use stoat_host::{fs, watch};

/// Quiet window after the last filesystem-watch event before the work that
/// event triggers runs.
///
/// Paces every consumer of the watch: a `.git` write stales the open diffs, and
/// an edited file is reindexed. Mirrors
/// [`crate::lsp::sync::LSP_DID_CHANGE_DEBOUNCE`] so a formatter-on-save burst
/// (or an agent edit chain) collapses into one pass rather than three.
pub const FS_WATCH_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(50);

/// Quiet window after the last parse of a buffer before its symbols are
/// extracted again.
///
/// An extract reads the whole file and its drain rebuilds the project's
/// adjacency, so a burst of keystrokes must collapse into one rather than
/// queue an extract each. Far longer than [`FS_WATCH_DEBOUNCE`], which is sized
/// for a formatter-on-save burst. Typing pauses less often than that, and
/// nothing reads the symbol index between keystrokes.
pub const INDEX_EDIT_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(500);

/// How long a session's work stays unpersisted before the active workspace is
/// written again.
///
/// A crash or a kill loses whatever happened inside the open window, so this is
/// the bound on that loss rather than a quiet period to wait out. It paces a
/// throttle, not a debounce. The window opens on the first input after a save
/// and later input does not push it back, because a reset-on-input debounce
/// never fires at all under sustained typing, which is when the loss costs
/// most.
pub const WORKSPACE_AUTOSAVE_THROTTLE: std::time::Duration = std::time::Duration::from_secs(5);

/// Watch events [`drain_fs_watch_events`] takes in one turn.
///
/// Each costs a set of debounce arms, and the drain runs on the loop that
/// paints, so a checkout naming thousands of paths is spread over turns
/// rather than stalling one. The drain wakes the loop again whenever it
/// stops here, so the pacing costs latency and never progress.
pub const FS_WATCH_DRAIN_CAP: usize = 256;

/// Buckets of the path-length bitmaps a drain turn's edit of the finder cache
/// keeps.
///
/// A listed path whose byte length lands in no marked bucket names no change,
/// so the one pass over the list skips hashing it. A turn marks only the
/// lengths its own changes have, so the check rules out almost every path.
const PATH_LENGTH_BUCKETS: usize = 512;

/// External-change paths [`drain_pending_index_edits`] hands to the
/// blocking pool in one pass.
///
/// Each costs only a spawn on the run loop, the read and the parse having moved
/// into the job. What the cap paces is the pool: a checkout naming thousands of
/// files queues them over several windows rather than in one turn.
const INDEX_EXTERNAL_DRAIN_CAP: usize = 256;

/// Directory verdicts [`Stoat::ignored_dir_cache`] holds before dropping the
/// lot.
///
/// Far above the directory count of any one build, so the bound is a backstop
/// against a pathological tree rather than a working limit.
const IGNORED_DIR_CACHE_MAX: usize = 8192;

/// Quiet window after the last code-search keystroke before the blocking
/// workspace scan spawns, so a burst of typing re-scans once rather than per
/// character.
pub const CODE_SEARCH_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(150);

/// Longer debounce for AST search, whose scan parses every same-language file
/// per query and so costs more than a regex sweep.
pub const CODE_SEARCH_AST_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(300);

/// Quiet window after the last resize event before the scroll pools fill the
/// pages they held back.
///
/// A resize arrives as a burst, and each event hands every pool a rectangle
/// that invalidates the slots of the one before, so the fills wait the burst
/// out rather than rendering a page per event. The window outlasts the gap
/// between a drag's events and still reads as immediate once the drag stops.
pub const POOL_SETTLE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(100);

/// Quiet window after an Extended Window's last resize report before the
/// windows file records its size.
///
/// A drag reports once per column or row it crosses, and each report would
/// otherwise be a file write. The window is long enough that a drag is one
/// write, and what a crash inside it loses is one size.
pub const WINDOWS_SAVE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(500);

/// The file events that a workspace missed while another one was active, one per
/// path.
///
/// The watcher raises an event once, and [`drain_fs_watch_events`] reads it for
/// the active workspace.
#[derive(Default)]
pub(crate) struct MissedEvents {
    /// What happened to each path, with the place of its last event among all.
    by_path: HashMap<PathBuf, (u64, FsEventKind)>,
    pushed: u64,
}

impl MissedEvents {
    /// Add an event as the last one, folded into what `path` holds already.
    fn push(&mut self, path: PathBuf, kind: FsEventKind) {
        let earlier = self.by_path.get(&path).map(|(_, kind)| *kind);
        let kind = watch::merge_event_kind(earlier, kind);
        self.pushed += 1;
        self.by_path.insert(path, (self.pushed, kind));
    }

    /// Take every event, in the order of each path's last one.
    ///
    /// The follow mode lands on the last file written, so the order says which
    /// one a returning reader sees.
    fn take(&mut self) -> Vec<(PathBuf, FsEventKind)> {
        let mut events: Vec<_> = std::mem::take(self).by_path.into_iter().collect();
        events.sort_unstable_by_key(|(_, (place, _))| *place);
        events
            .into_iter()
            .map(|(path, (_, kind))| (path, kind))
            .collect()
    }
}

/// One drain turn's edit of the cached finder paths.
struct PathEdit {
    /// Listed paths whose last event this turn took them away, or that lie
    /// below a path whose last event took it away.
    departing: HashSet<OsString>,
    /// The length buckets of the departing paths, which let the removal skip
    /// hashing almost every path it keeps.
    departing_lengths: [bool; PATH_LENGTH_BUCKETS],
    /// Paths whose last event this turn added them and that the list does not
    /// hold, in the order they first appeared.
    arriving: Vec<PathBuf>,
}

impl PathEdit {
    fn is_empty(&self) -> bool {
        self.departing.is_empty() && self.arriving.is_empty()
    }

    fn departs(&self, held: &Path) -> bool {
        let bytes = held.as_os_str();
        self.departing_lengths[bytes.len() % PATH_LENGTH_BUCKETS] && self.departing.contains(bytes)
    }
}

/// The paths that a drain turn's last events took off the disk, tested as the
/// directories of listed paths.
///
/// A directory that moves away raises one event, on the directory, and no event
/// names the files it held. A listed path below one of these left with it.
struct DepartedPaths<'a> {
    paths: HashSet<&'a [u8]>,
    /// The distinct byte lengths of `paths`, ascending.
    ///
    /// A departed path holds a listed one only where a separator ends a prefix
    /// of the listed path. So a test costs one probe per length, and not one per
    /// departed path, which a checkout's turn names by the hundred.
    lengths: Vec<usize>,
}

impl<'a> DepartedPaths<'a> {
    fn new(last: &'a HashMap<OsString, bool>) -> Self {
        let paths: HashSet<&[u8]> = last
            .iter()
            .filter(|(_, arrived)| !**arrived)
            .map(|(path, _)| path.as_encoded_bytes())
            .collect();
        let mut lengths: Vec<usize> = paths.iter().map(|path| path.len()).collect();
        lengths.sort_unstable();
        lengths.dedup();
        Self { paths, lengths }
    }

    fn hold_ancestor_of(&self, held: &OsStr) -> bool {
        let held = held.as_encoded_bytes();
        self.lengths
            .iter()
            .take_while(|&&len| len < held.len())
            .any(|&len| {
                std::path::is_separator(char::from(held[len])) && self.paths.contains(&held[..len])
            })
    }
}

/// Drain queued [`crate::host::FsWatchEvent`]s from the active
/// [`FsWatchHost`], routing each to the debounce its path calls for.
///
/// A `.git` write goes to [`arm_diff_refresh_debounce`] and a working-tree file
/// to [`arm_index_external_edit_debounce`]. While [`Stoat::follow_changes`] is
/// on, a written working-tree file also goes to
/// [`auto_reload::note_followed_change`]. While [`Stoat::live_reload`] is on, a
/// written file with an open buffer also goes to
/// [`auto_reload::note_live_reload`]. None of them does the work here. Each
/// arms a timer whose drain lands on the main loop later.
///
/// An open changes view takes the live reload's re-read with the mode off,
/// since each excerpt diffs its buffer's text and a file's first change brings
/// its open buffer onto the stack.
///
/// A write under the repository outside `.git` stales the repository tally once
/// per drain. Another tool's write moves the counts that the changes view and
/// the status bar read, also for a file with no open buffer.
///
/// A path that arrives or departs diffs the blank buffers at or below it again,
/// since such a buffer shows a removal for as long as its file is missing.
///
/// A file that a language server's registered watchers name also goes to that
/// server, in one `workspace/didChangeWatchedFiles` notification at the end of
/// the turn. The server turned its own watcher off when it registered them, so
/// these notifications are its only view of the disk.
///
/// The watcher raises no event for the files that a departed directory held, so
/// each consumer finds them in its own record. The code index reindexes each
/// file that its [`IndexedFiles`](crate::code_index::files::IndexedFiles) record
/// holds below the directory, and each reindex finds its file gone. The cached
/// finder list drops each listed path below the directory. Each server hears a
/// deletion of every file below it that the server's
/// [`FileWatchers`](crate::lsp::watched_files::FileWatchers) record holds.
///
/// What arrives at a path can have taken the place of a directory, since a path
/// has one event per turn, and one for all the time its workspace was behind
/// another. So the index and the servers look below each arrival too. A file
/// that stands there reindexes, and no server hears of its deletion. The cached
/// finder list retires when the path is or was a directory.
///
/// A removal is left out while something stands at its path. It tells of what
/// was there before, and what stands there arrived in an event of its own or
/// with the directory around it.
///
/// A save's temporary file reaches no consumer. Its rename raises an event on
/// the target too, and that event stands for the save. On a slow disk the file
/// outlasts the follow window, and a follow of it leaves the reader in a file
/// that the rename has taken away.
///
/// Takes at most [`FS_WATCH_DRAIN_CAP`] events per turn and wakes the loop
/// again when it stops there, so a checkout's worth of paths drains over
/// several turns instead of stalling one.
///
/// A directory that arrives is watched and its entries are queued as events of
/// the same kind, which the next turn takes ahead of the host's queue under the
/// same cap.
///
/// The root of a working tree is the exception. An event there, or on the
/// tree's git directory, can be the last one of that tree. Its workspaces look
/// for the tree again from then on, and read all of it once it is back.
///
/// A directory that a change of the ignore rules lets in stood there before, so
/// [`Stoat::report_let_in_directories`] looks for it. It is found rather than
/// created, and no follow lands on a file in it, since nobody wrote one.
///
/// The follow test, the ignore verdict, and the `.git` test read
/// [`repo_root`](crate::workspace::Workspace::repo_root), and the finder and
/// the index read the workspace root, which sits at or below it. A linked
/// worktree and a submodule keep their git files outside it, so the `.git` test
/// takes those too.
///
/// All of these are the active workspace's. An event that concerns another
/// workspace is kept for it as well, and [`hand_over_file_events`] queues it
/// once that workspace is active.
pub fn drain_fs_watch_events(stoat: &mut Stoat) {
    let host = stoat.fs_watch_host.clone();
    let mut events: Vec<(PathBuf, FsEventKind)> = Vec::new();
    for _ in 0..FS_WATCH_DRAIN_CAP {
        let queued = stoat.fs_watch_backlog.pop_front();
        let Some((path, kind)) = queued.or_else(|| {
            let event = host.try_recv()?;
            stoat.note_left_trees(&event.path, event.kind);
            keep_for_workspaces_behind(stoat, &event.path, event.kind);
            Some((event.path, event.kind))
        }) else {
            break;
        };
        tracing::trace!(
            target: "stoat::app",
            path = %path.display(),
            kind = ?kind,
            "fs watch event observed",
        );
        events.push((path, kind));
    }

    // The cap is the only thing that stops the loop early, so hitting it
    // means more paths are queued. Waking the loop again is what carries a
    // burst past one turn without a keystroke to drive it.
    if events.len() == FS_WATCH_DRAIN_CAP {
        stoat.drain_notify.notify_one();
    }

    if events.is_empty() {
        return;
    }
    let (git_root, repo_root) = {
        let ws = stoat.active_workspace();
        (ws.git_root.clone(), ws.tree_root().to_path_buf())
    };
    let lsp_root = stoat.workspaces[stoat.lsp_workspace].git_root.clone();
    let dot_git = repo_root.join(".git");
    let git_dirs = stoat.active_workspace().git_dirs.clone();
    // Opened at most once for the batch, and only where a verdict is needed.
    let mut repo: Option<Option<Arc<dyn GitRepo>>> = None;
    let mut finder_changes = Vec::new();
    let mut tally_stale = false;
    let mut lsp_changes: HashMap<String, Vec<FileEvent>> = HashMap::new();
    let mut departed = Vec::new();
    for (path, kind) in events {
        if fs::is_save_temp(&path) {
            continue;
        }

        let in_git_dir =
            path.starts_with(&dot_git) || git_dirs.as_ref().is_some_and(|dirs| dirs.hold(&path));
        let is_ignore_file = path
            .file_name()
            .is_some_and(|name| fs::IGNORE_FILE_NAMES.iter().any(|ignore| name == *ignore));

        // Invalidate before reading any verdict, so an ignore file edit drained
        // alongside later paths in the same batch does not leave them resolving
        // against the rules it replaced.
        if in_git_dir || is_ignore_file {
            stoat.ignored_dir_cache.clear();
        }

        // The rules deciding which files a walk yields just moved, so the
        // cached list was built under different ones.
        if is_ignore_file {
            stoat.finder_path_epoch += 1;
        }

        // A whole ignored directory is build churn, so none of the three arms
        // below want it. The initial index walk filters these out too, so
        // reindexing one here would put generated files in the code graph
        // that a rebuild drops.
        if !in_git_dir && parent_dir_ignored(stoat, &path, &repo_root, &mut repo) {
            continue;
        }
        if kind == FsEventKind::Removed && stoat.fs_host.exists(&path) {
            continue;
        }

        if !in_git_dir && !stoat.lsp_file_watchers.is_empty() && path.starts_with(&lsp_root) {
            note_watched_file_change(stoat, &path, kind, &mut lsp_changes, &mut departed);
        }

        // A save that writes a temp file and renames it over its target reaches
        // the watcher as a rename onto the path. The stat tells that
        // destination from the source the rename left.
        if stoat.follow_changes
            && !in_git_dir
            && path.starts_with(&repo_root)
            && matches!(
                kind,
                FsEventKind::Modified | FsEventKind::Created | FsEventKind::Renamed
            )
            && stoat
                .fs_host
                .metadata(&path)
                .ok()
                .flatten()
                .is_some_and(|meta| !meta.is_dir)
            && !file_ignored(stoat, &path, &repo_root, &mut repo)
        {
            auto_reload::note_followed_change(stoat, path.clone());
        }

        if (stoat.live_reload || !stoat.active_workspace().diff_changes_views.is_empty())
            && kind != FsEventKind::Removed
            && stoat
                .active_workspace()
                .buffers
                .id_for_path(&path)
                .is_some()
        {
            auto_reload::note_live_reload(stoat, path.clone());
        }

        // Past the ignored-directory filter, so what is left is a real
        // source-tree change rather than build churn. Anything that adds or
        // removes a path moves the set a walk lists, and a plain content edit
        // does not.
        if !in_git_dir && path.starts_with(&repo_root) && kind != FsEventKind::Modified {
            // Read before anything decides what to do with the path, since a
            // directory and a file lead in different directions below. The
            // stat is affordable here because the ignored-directory filter
            // above already dropped build churn, leaving source-tree changes,
            // which are rare. A removal has nothing left to stat.
            let arrived = match kind {
                FsEventKind::Removed => None,
                _ => stoat.fs_host.metadata(&path).ok().flatten(),
            };

            // Watches are per directory, so one that arrives after startup is
            // invisible until it gets its own, and what it already holds raised
            // no event.
            if kind != FsEventKind::Removed
                && arrived.as_ref().is_some_and(|meta| meta.is_dir)
                && path != repo_root
                && !dir_ignored(stoat, &path, &repo_root, &mut repo)
            {
                adopt_directory(stoat, &path, kind);
            }

            if path.starts_with(&git_root)
                && !note_finder_change(
                    stoat,
                    &path,
                    &git_root,
                    arrived.as_ref(),
                    &mut repo,
                    &mut finder_changes,
                )
            {
                stoat.finder_path_epoch += 1;
            }

            if path.starts_with(&git_root) {
                reindex_departed_files(stoat, &path, &git_root);
            }

            stoat.active_workspace_mut().stale_blank_diffs(&path);
        }

        if in_git_dir {
            // A .git write (a commit, reset, rebase step, or branch switch)
            // moved HEAD and staled every diff base, so it invalidates through
            // the shared debounce. Its drain clears the diff_warmed flag and
            // stales every open buffer's diff map.
            arm_diff_refresh_debounce(stoat);
        }
        if !in_git_dir && path.starts_with(&repo_root) {
            tally_stale = true;
            if is_ignore_file && let Some(dir) = path.parent() {
                let ws = stoat.active_workspace_mut();
                ws.changed_rules.push(dir.to_path_buf());
            }
        }
        if path.starts_with(&git_root) && stoat.language_registry.for_path(&path).is_some() {
            arm_index_external_edit_debounce(stoat, path);
        }
    }

    if tally_stale {
        stoat.active_workspace_mut().stale_hunk_tally();
    }
    apply_finder_changes(stoat, &git_root, finder_changes);

    report_departed_files(stoat, &departed, &mut lsp_changes);
    for (server, changes) in lsp_changes {
        notify_watched_files(stoat, &server, changes);
    }

    // The entries queued this turn raise no watch event, so nothing else wakes
    // the loop for them.
    if !stoat.fs_watch_backlog.is_empty() {
        stoat.drain_notify.notify_one();
        return;
    }

    // A directory that waits in the backlog is not on the record of the tree
    // yet, and the look takes it for one that the rules let in.
    let changed = std::mem::take(&mut stoat.active_workspace_mut().changed_rules);
    if !changed.is_empty() {
        stoat.report_let_in_directories(changed);
    }
}

/// Keep the watcher's event on `path` for each workspace behind the active one
/// that reads it.
///
/// A worktree can lie below the main checkout, so one event can concern the
/// active workspace and another one.
///
/// An event out of [`Stoat::fs_watch_backlog`] never comes here. Each workspace
/// got its copy when the watcher raised the event, and with a second one two
/// nested workspaces hand the event to each other at every switch.
fn keep_for_workspaces_behind(stoat: &mut Stoat, path: &Path, kind: FsEventKind) {
    let active = stoat.active_workspace;
    for (id, ws) in &mut stoat.workspaces {
        let below_root = ws
            .repo_root
            .as_ref()
            .is_some_and(|root| path.starts_with(root));
        let in_git_dirs = ws.git_dirs.as_ref().is_some_and(|dirs| dirs.hold(path));
        if id != active && (below_root || in_git_dirs) {
            ws.missed_events.push(path.to_path_buf(), kind);
        }
    }
}

/// Give the file events to the active workspace, which took the place of
/// `left`.
///
/// The backlog, each debounce window and a held follow land on the workspace
/// that is active at their turn. So the paths that wait there go back to `left`
/// for its return, and what the active workspace missed is queued for the next
/// turns of [`drain_fs_watch_events`]. A refresh of `left`'s diffs runs at once,
/// since it only marks them stale.
///
/// What waits is dropped when `left` is closed.
pub fn hand_over_file_events(stoat: &mut Stoat, left: WorkspaceId) {
    // The drain read these paths once, and what waits is a read of their text.
    let waiting = std::mem::take(&mut stoat.index_pending_external_edits)
        .into_iter()
        .chain(std::mem::take(&mut stoat.live_reload_pending))
        .chain(stoat.follow_pending.take())
        .map(|path| (path, FsEventKind::Modified));
    let unread = std::mem::take(&mut stoat.fs_watch_backlog);

    stoat.index_external_edit_timer = None;
    stoat.live_reload_timer = None;
    stoat.follow_timer = None;
    let refresh_due = stoat.pending_diff_refresh.take().is_some();

    if let Some(ws) = stoat.workspaces.get_mut(left) {
        for (path, kind) in waiting.chain(unread) {
            ws.missed_events.push(path, kind);
        }
        if refresh_due {
            ws.invalidate_all_diffs();
            ws.diff_warmed = false;
        }
    }

    stoat.fs_watch_backlog = stoat.active_workspace_mut().missed_events.take().into();
    if !stoat.fs_watch_backlog.is_empty() {
        stoat.drain_notify.notify_one();
    }
}

/// Watch a directory that arrived in the tree, and queue an event of `kind` for
/// each entry it holds.
///
/// A tool that makes a directory and writes into it at once is done before this
/// watch lands, so no event names what it wrote. The queued events stand in for
/// those. The watch goes first, so an entry made after it raises its own event
/// and an entry made before it is in the listing.
///
/// An entry that is a directory comes back through here on a later turn, which
/// adopts a whole tree without a walk in one turn. A symlink is skipped, as the
/// workspace walk skips it.
///
/// A directory that gets no watch raises no event for what is made in it later,
/// so its tree counts as unwatched from then on. One that cannot be read holds
/// nothing that a walk finds, and changes nothing.
fn adopt_directory(stoat: &mut Stoat, dir: &Path, kind: FsEventKind) {
    let watched = stoat.fs_watch_host.watch(dir).is_ok();
    let Ok(entries) = stoat.fs_host.list_dir(dir) else {
        return;
    };
    stoat.note_arrived_directory(dir);
    if !watched {
        stoat.note_unwatched_directory();
    }
    stoat.fs_watch_backlog.extend(
        entries
            .into_iter()
            .filter(|entry| !entry.is_symlink)
            .map(|entry| (dir.join(entry.name.as_str()), kind)),
    );
}

/// Record a source-tree change for the turn's one edit of the cached finder
/// paths, reporting whether the cache takes it.
///
/// The cache is one root's own walk output, so a change to that root's tree
/// edits it in place instead of retiring it. The drain collects its turn's
/// changes and [`apply_finder_changes`] lands them in one pass over the list. A
/// caller that gets `false` bumps [`Stoat::finder_path_epoch`], which retires
/// the list on the next open and costs a full ignore-aware walk of the tree.
///
/// `arrived` is the stat of `path`, or `None` when nothing is there. A rename
/// carries one path and no direction, so the stat is what says whether it is
/// the name the file took or the one it left.
///
/// A created directory reports `false`. What a walk finds inside it is exactly
/// the question this cache exists to avoid asking. So does a file at the path of
/// a watched directory, because the list still holds what that directory held.
fn note_finder_change(
    stoat: &Stoat,
    path: &Path,
    git_root: &Path,
    arrived: Option<&FsMetadata>,
    repo: &mut Option<Option<Arc<dyn GitRepo>>>,
    changes: &mut Vec<(PathBuf, bool)>,
) -> bool {
    if arrived.is_some_and(|meta| meta.is_dir || stoat.fs_watch_host.is_watching(path)) {
        return false;
    }
    if stoat
        .finder_path_cache
        .as_ref()
        .is_none_or(|cache| cache.root != git_root)
    {
        return false;
    }

    // The ignored-directory filter above cleared the parent, which leaves the
    // file's own verdict. A walk applies both, so a list standing in for one
    // has to as well.
    if arrived.is_some() && file_ignored(stoat, path, git_root, repo) {
        return true;
    }

    changes.push((path.to_path_buf(), arrived.is_some()));
    true
}

/// Land a drain turn's changes on the cached finder paths in one pass over the
/// list, reporting whether any path left it.
///
/// A turn that changes nothing the list shows copies and writes nothing, which
/// is what a save through a temp name comes to.
fn apply_finder_changes(stoat: &mut Stoat, git_root: &Path, changes: Vec<(PathBuf, bool)>) -> bool {
    if changes.is_empty() {
        return false;
    }
    let Some(cache) = stoat
        .finder_path_cache
        .as_mut()
        .filter(|cache| cache.root == git_root)
    else {
        return false;
    };
    let edit = plan_path_edit(&cache.paths, changes);
    if edit.is_empty() {
        return false;
    }

    // A code-search modal reading the same list gets its own copy here rather
    // than the tree moving under the scan it started.
    let paths = Arc::make_mut(&mut cache.paths);
    let departed = !edit.departing.is_empty();
    if departed {
        paths.retain(|held| !edit.departs(held));
        // The rows past a departed path no longer line up with their paths. An
        // arrival appends past the rows, so it leaves them standing.
        cache.display = None;
    }
    paths.extend(edit.arriving);
    departed
}

/// Fold a drain turn's changes into one edit of `paths`, reading the list once.
///
/// A path's last event in the turn decides whether it arrives or departs, so a
/// create that a later remove undoes changes nothing. A burst naming one create
/// twice adds it once, since a path listed twice is a row the finder shows
/// twice. A save writes a temp name and renames it over the target, which comes
/// out as a departure of a name the list never held and an arrival of one it
/// already holds, so it plans no edit at all.
///
/// A listed path with no event of its own departs when it lies below a path
/// that departs, because a directory that moves away raises no event for the
/// files it held. A path's own event outranks its directory's. The stat behind
/// an arrival is newer than a removal, which carries none.
fn plan_path_edit(paths: &[PathBuf], changes: Vec<(PathBuf, bool)>) -> PathEdit {
    // Keyed by bytes, not by `Path` components. The watcher names a file as its
    // watched directory joined with the entry name, and the walk names it as
    // the root joined with each name, so a listed file and its event carry
    // identical bytes. A byte comparison then skips the component parse that
    // `Path` equality runs for every unequal pair.
    let mut last: HashMap<OsString, bool> = HashMap::with_capacity(changes.len());
    let mut order: Vec<OsString> = Vec::with_capacity(changes.len());
    let mut lengths = [false; PATH_LENGTH_BUCKETS];
    for (path, arrived) in changes {
        let key = path.into_os_string();
        lengths[key.len() % PATH_LENGTH_BUCKETS] = true;
        if last.insert(key.clone(), arrived).is_none() {
            order.push(key);
        }
    }

    let departed = DepartedPaths::new(&last);
    let mut departing = HashSet::new();
    let mut departing_lengths = [false; PATH_LENGTH_BUCKETS];
    let mut listed = HashSet::new();
    for held in paths {
        let bytes = held.as_os_str();
        let bucket = bytes.len() % PATH_LENGTH_BUCKETS;
        let own = if lengths[bucket] {
            last.get(bytes).copied()
        } else {
            None
        };

        if own == Some(true) {
            listed.insert(bytes);
        } else if own == Some(false) || departed.hold_ancestor_of(bytes) {
            departing_lengths[bucket] = true;
            departing.insert(bytes.to_os_string());
        }
    }

    let arriving = order
        .into_iter()
        .filter(|key| last[key] && !listed.contains(key.as_os_str()))
        .map(PathBuf::from)
        .collect();
    PathEdit {
        departing,
        departing_lengths,
        arriving,
    }
}

/// Whether `path` sits in a directory that the workspace walk or git excludes,
/// answering from [`Stoat::ignored_dir_cache`] when the directory has been
/// asked about before.
///
/// Asks about the parent rather than `path` itself, which is what makes the
/// answer reusable, since one query then covers every file a build writes
/// into that directory. A file individually ignored inside a clean directory
/// is not caught here, so the callers that care keep their own per-file
/// check.
///
/// Paths outside `repo_root` have no verdict and report false.
pub(crate) fn parent_dir_ignored(
    stoat: &mut Stoat,
    path: &Path,
    repo_root: &Path,
    repo: &mut Option<Option<Arc<dyn GitRepo>>>,
) -> bool {
    if !path.starts_with(repo_root) {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    dir_ignored(stoat, parent, repo_root, repo)
}

/// Whether the workspace walk from `root` or git excludes the file `path`
/// itself.
///
/// [`parent_dir_ignored`] answers for the directory that holds the file, and
/// this answers for the file. A walk applies both, so a caller that stands in
/// for a walk asks both. No cache backs this, because the directory filter
/// drops build churn first and a file past it is rare.
///
/// `repo` memoizes the repository discovery across one drain batch.
pub(crate) fn file_ignored(
    stoat: &Stoat,
    path: &Path,
    root: &Path,
    repo: &mut Option<Option<Arc<dyn GitRepo>>>,
) -> bool {
    fs::walk_excludes(&*stoat.fs_host, root, path, false) || {
        let git_host = stoat.git_host.clone();
        let repo = repo.get_or_insert_with(|| git_host.discover(root));
        repo.as_ref().is_some_and(|r| r.is_path_ignored(path))
    }
}

/// Whether the workspace walk or git excludes `dir`, answering from
/// [`Stoat::ignored_dir_cache`] when it has been asked about before for the same
/// `repo_root`.
///
/// The walk decides the watch set, the finder's list, and the index, so a
/// directory it skips earns none of those when it arrives. Its rules include
/// `.stoatignore`, `.ignore`, and the baked-in `node_modules/` and `target/`,
/// which git does not read. Git adds its global and `.git/info/exclude` rules.
///
/// `repo` memoizes the repository discovery across one drain batch.
pub(crate) fn dir_ignored(
    stoat: &mut Stoat,
    dir: &Path,
    repo_root: &Path,
    repo: &mut Option<Option<Arc<dyn GitRepo>>>,
) -> bool {
    if stoat.ignored_dir_root != repo_root {
        stoat.ignored_dir_cache.clear();
        stoat.ignored_dir_root = repo_root.to_path_buf();
    }
    if let Some(ignored) = stoat.ignored_dir_cache.get(dir) {
        return *ignored;
    }

    let ignored = fs::walk_excludes(&*stoat.fs_host, repo_root, dir, true) || {
        let git_host = stoat.git_host.clone();
        let repo = repo.get_or_insert_with(|| git_host.discover(repo_root));
        repo.as_ref().is_some_and(|r| r.is_path_ignored(dir))
    };

    // A bound rather than an eviction policy, because the working set here is
    // the directories one build touches. Dropping all of it costs at most one
    // query per directory the next batch revisits.
    if stoat.ignored_dir_cache.len() >= IGNORED_DIR_CACHE_MAX {
        stoat.ignored_dir_cache.clear();
    }
    stoat.ignored_dir_cache.insert(dir.to_path_buf(), ignored);
    ignored
}

/// Record a change to `path` for each language server whose file watchers name
/// it, in the turn's batch of watched-files notifications.
///
/// A directory that arrives is left out, because its entries arrive as events
/// of their own. A path that leaves the disk also goes on `departed`, because a
/// directory that moves away raises no event for the files it held. So does a
/// path that something arrives at, which can have held a directory before.
///
/// A path that the disk does not hold is reported as a deletion, whatever its
/// event says. A rename gives no direction, and a file can leave between its
/// event and this turn. This report is the only one that the file gets, because
/// it leaves the record here, and a directory that moves away reports the
/// recorded files alone.
fn note_watched_file_change(
    stoat: &mut Stoat,
    path: &Path,
    kind: FsEventKind,
    changes: &mut HashMap<String, Vec<FileEvent>>,
    departed: &mut Vec<PathBuf>,
) {
    let arrived = match kind {
        FsEventKind::Removed => None,
        _ => stoat.fs_host.metadata(path).ok().flatten(),
    };
    if arrived.is_none() || kind != FsEventKind::Modified {
        departed.push(path.to_path_buf());
        for watchers in stoat.lsp_file_watchers.values_mut() {
            watchers.note_departure(path);
        }
    }
    if arrived.as_ref().is_some_and(|meta| meta.is_dir) {
        return;
    }

    let change = match (&arrived, kind) {
        (None, _) => FileChangeType::DELETED,
        (Some(_), FsEventKind::Modified) => FileChangeType::CHANGED,
        (Some(_), _) => FileChangeType::CREATED,
    };
    if change == FileChangeType::CREATED {
        for watchers in stoat.lsp_file_watchers.values_mut() {
            watchers.note_arrival(path);
        }
    }

    let mut watching = stoat
        .lsp_file_watchers
        .iter()
        .filter(|(_, watchers)| watchers.matches(path, change))
        .map(|(server, _)| server)
        .peekable();
    if watching.peek().is_none() {
        return;
    }
    let Some(uri) = util::path_to_uri(path) else {
        return;
    };
    for server in watching {
        changes.entry(server.clone()).or_default().push(FileEvent {
            uri: uri.clone(),
            typ: change,
        });
    }
}

/// Add a deletion to the turn's batch for each recorded file below a path in
/// `departed` that the disk does not hold, for each server whose delete
/// watchers name the file.
///
/// Runs after the turn's own events, and each of those took the file it named
/// out of the record. A removal that reports each of its files and then their
/// directory in one turn therefore reports each file once.
fn report_departed_files(
    stoat: &mut Stoat,
    departed: &[PathBuf],
    changes: &mut HashMap<String, Vec<FileEvent>>,
) {
    let fs = stoat.fs_host.clone();
    for (server, watchers) in &mut stoat.lsp_file_watchers {
        let mut gone = departed
            .iter()
            .flat_map(|dir| watchers.take_departed_below(dir, |path| fs.exists(path)))
            .map(|path| (path, FileChangeType::DELETED))
            .peekable();
        if gone.peek().is_some() {
            changes
                .entry(server.clone())
                .or_default()
                .extend(file_events(gone));
        }
    }
}

/// Land each language server's finished walk of the files its watchers name.
///
/// The server hears here of the changes that the drain leaves to the landing,
/// see [`FileWatchers::land_walk`](crate::lsp::watched_files::FileWatchers::land_walk).
/// Reports whether a notification went out, which is work a settle waits on.
pub(crate) fn drain_watched_file_walks(stoat: &mut Stoat) -> bool {
    let fs = stoat.fs_host.clone();
    let mut reports = Vec::new();
    for (server, watchers) in &mut stoat.lsp_file_watchers {
        let Some(unheard) = watchers.land_walk(|path| fs.exists(path)) else {
            continue;
        };
        if !unheard.is_empty() {
            reports.push((server.clone(), file_events(unheard)));
        }
    }

    let reported = !reports.is_empty();
    for (server, changes) in reports {
        notify_watched_files(stoat, &server, changes);
    }
    reported
}

/// An event for each of `changes`, leaving out a path that no URI names.
fn file_events(changes: impl IntoIterator<Item = (PathBuf, FileChangeType)>) -> Vec<FileEvent> {
    changes
        .into_iter()
        .filter_map(|(path, typ)| {
            Some(FileEvent {
                uri: util::path_to_uri(&path)?,
                typ,
            })
        })
        .collect()
}

/// Send `server` the watched-files changes that one drain turn collected for it.
///
/// The changes go out at once, with no debounce. The watcher already merged
/// each path's queued events into one, and a burst too large for one turn
/// reaches the server as one notification per turn.
///
/// The injected sole client has no client entry, so its `default` name
/// resolves through [`sole_or_noop`](crate::lsp::registry::LspRegistry::sole_or_noop).
fn notify_watched_files(stoat: &Stoat, server: &str, changes: Vec<FileEvent>) {
    let host = match stoat.lsp_registry.client(server) {
        Some(host) => host,
        None if server == "default" => stoat.lsp_registry.sole_or_noop(),
        None => return,
    };
    stoat
        .executor
        .spawn(async move {
            let params = DidChangeWatchedFilesParams { changes };
            if let Err(err) = host.did_change_watched_files(params).await {
                tracing::warn!(
                    target: "stoat::lsp",
                    ?err,
                    "didChangeWatchedFiles notification failed"
                );
            }
        })
        .detach();
}

/// Point the code-search scan at `query`, debounced.
///
/// Drops any in-flight scan and arms a timer that forwards `query` on
/// [`Stoat::code_search_query_tx`] after [`CODE_SEARCH_DEBOUNCE`], so a burst
/// of typing spawns one scan. An empty or invalid pattern cancels without
/// arming, since an empty regex would otherwise match every position.
pub fn set_code_search_query(stoat: &mut Stoat, query: String) {
    stoat.pending_code_search = None;
    let Some(finder) = stoat.code_search.as_ref() else {
        stoat.code_search_debounce = None;
        return;
    };
    let is_ast = matches!(finder.mode, crate::code_search::SearchMode::Ast);
    let valid = finder.pattern_valid(&query);

    // AST mode surfaces a non-empty, unparseable query as a placeholder;
    // regex validity is silent, since an invalid regex just clears the list.
    if is_ast && let Some(finder) = stoat.code_search.as_mut() {
        finder.invalid_pattern = !query.is_empty() && !valid;
    }
    if !valid {
        stoat.code_search_debounce = None;
        return;
    }

    let debounce = if is_ast {
        CODE_SEARCH_AST_DEBOUNCE
    } else {
        CODE_SEARCH_DEBOUNCE
    };
    let executor = stoat.executor.clone();
    let tx = stoat.code_search_query_tx.clone();
    let redraw = stoat.redraw_notify.clone();
    stoat.code_search_debounce = Some(stoat.executor.spawn_with_redraw(redraw, async move {
        executor.timer(debounce).await;
        let _ = tx.send(query).await;
    }));
}

/// Drain the debounced code-search query and spawn its scan.
///
/// The debounce timer forwards the settled query here. Spawning the blocking
/// walk on the main loop lets its batches stream into the open finder.
pub(crate) fn drain_pending_code_search(stoat: &mut Stoat) -> bool {
    let mut progressed = false;
    for _ in 0..256 {
        let Ok(query) = stoat.code_search_query_rx.try_recv() else {
            break;
        };
        if stoat.code_search.is_none() {
            continue;
        }
        let git_root = stoat.active_workspace().git_root.clone();
        if let Some(pending) = crate::code_search::spawn_code_search(stoat, git_root, &query) {
            stoat.pending_code_search = Some(pending);
            tracing::info!(
                target: "stoat::search",
                query = %query,
                root = %stoat.active_workspace().git_root.display(),
                "code search started"
            );
            progressed = true;
        }
    }
    progressed
}

/// Schedule a debounced diff invalidation after a git-state change of the
/// active workspace's repository.
///
/// The debounce is single-slot rather than per-path, so re-arming drops the
/// prior task, which cancels its future at the [`Executor::timer`] await. A
/// burst of `.git` writes from one commit then fires a single invalidation once
/// the [`FS_WATCH_DEBOUNCE`] window elapses. The main loop drains it via
/// [`drain_pending_diff_refresh`], since async tasks cannot mutate `Stoat`.
fn arm_diff_refresh_debounce(stoat: &mut Stoat) {
    let executor = stoat.executor.clone();
    let tx = stoat.diff_refresh_tx.clone();
    let redraw = stoat.redraw_notify.clone();
    let task = stoat.executor.spawn_with_redraw(redraw, async move {
        executor.timer(FS_WATCH_DEBOUNCE).await;
        let _ = tx.send(()).await;
    });
    stoat.pending_diff_refresh = Some(task);
}

/// Open the autosave window if it is closed, so the active workspace is
/// persisted [`WORKSPACE_AUTOSAVE_THROTTLE`] from now.
///
/// Returns without touching an already-armed slot, which is what makes this a
/// throttle rather than a debounce. Re-arming pushes the write back for as long
/// as the user keeps typing, and a save that never lands under sustained work is
/// the case this exists to cover.
///
/// The main loop does the save via [`drain_pending_workspace_autosave`], since
/// async tasks cannot mutate `Stoat`.
pub fn arm_workspace_autosave(stoat: &mut Stoat) {
    if stoat.pending_workspace_autosave.is_some() {
        return;
    }

    let executor = stoat.executor.clone();
    let tx = stoat.workspace_autosave_tx.clone();
    // The drain wake rather than the redraw one, since the expiry has a file to
    // write and a grid that did not move.
    let drain = stoat.drain_notify.clone();
    let task = stoat.executor.spawn_with_redraw(drain, async move {
        executor.timer(WORKSPACE_AUTOSAVE_THROTTLE).await;
        let _ = tx.send(()).await;
    });
    stoat.pending_workspace_autosave = Some(task);
}

/// Push the geometry's settle deadline out to [`POOL_SETTLE_DEBOUNCE`] from
/// now, and wake the run loop when it arrives.
///
/// Until the deadline, a scroll pool whose rectangle moves renders no page for
/// it, since the next resize event would drop the page anyway. The settled
/// geometry raises no event of its own, which is why the wake has to be
/// scheduled. Replacing the task cancels the prior timer, so a burst of resize
/// events arms one settle frame after its last event rather than one per event.
///
/// The settle frame needs no drain of its own. It finds each rectangle
/// unchanged and the pool's window unrequested, so the ordinary emit fills it.
pub fn arm_pool_settle(stoat: &mut Stoat) {
    let at = stoat.executor.now() + POOL_SETTLE_DEBOUNCE;
    let executor = stoat.executor.clone();
    let task = stoat.spawn_woken(async move {
        executor.timer(POOL_SETTLE_DEBOUNCE).await;
    });
    stoat.pool_settle = Some((at, task));
}

/// Push the windows file's save out to [`WINDOWS_SAVE_DEBOUNCE`] from now.
///
/// The size worth keeping is the one a drag ends on, and a drag always ends,
/// so the save waits the drag out. Replacing the task cancels the prior timer,
/// which is what makes this a debounce.
///
/// Arms nothing unless the windows file is live, so a stoat that saves no
/// windows schedules no timer.
///
/// The main loop does the save via [`drain_pending_windows_save`], since async
/// tasks cannot mutate `Stoat`.
pub fn arm_windows_save(stoat: &mut Stoat) {
    if !matches!(stoat.window_memory, WindowMemory::Live { .. }) {
        return;
    }

    let executor = stoat.executor.clone();
    let tx = stoat.windows_save_tx.clone();
    // The drain wake rather than the redraw one, since the expiry has a file to
    // write and no cell to move.
    let drain = stoat.drain_notify.clone();
    let task = stoat.executor.spawn_with_redraw(drain, async move {
        executor.timer(WINDOWS_SAVE_DEBOUNCE).await;
        let _ = tx.send(()).await;
    });
    stoat.pending_windows_save = Some(task);
}

/// Drain the diff-refresh debounce marker, staling every diff the moved HEAD
/// left describing a base that no longer exists.
///
/// Diff maps are keyed by buffer version alone, so nothing else notices that a
/// commit, reset, or branch switch moved the base under them. Gutter marks and
/// the per-file `:diff-files` view then follow each rebase step instead of
/// freezing at the pre-rebase base.
///
/// The background warm is re-armed with them, since every cached base moved.
///
/// Returns `false` always: the work here stales state for the next render
/// rather than producing anything a settle loop waits on.
pub fn drain_pending_diff_refresh(stoat: &mut Stoat) -> bool {
    for _ in 0..256 {
        let Ok(()) = stoat.diff_refresh_rx.try_recv() else {
            break;
        };
        stoat.pending_diff_refresh = None;
        stoat.active_workspace_mut().invalidate_all_diffs();
        stoat.active_workspace_mut().diff_warmed = false;
    }
    false
}

/// Drain the signature-help debounce marker, asking the server about the
/// argument list the cursor sits in.
///
/// The request also flushes the buffer's pending didChange, since a server
/// places a position only in text it has been sent. Both happen once per window
/// rather than once per trigger character.
///
/// Returns `true` when a window closed, so the harness settle loop re-iterates
/// and reaches the pump that collects the request this armed.
pub(crate) fn drain_pending_signature_help(stoat: &mut Stoat) -> bool {
    let mut fired = false;
    while stoat.signature_help_rx.try_recv().is_ok() {
        fired = true;
    }
    if fired {
        stoat.pending_signature_help_timer = None;
        crate::lsp::signature_help::request_signature_help(stoat);
    }
    fired
}

/// Drain the autosave throttle marker, persisting the active workspace and
/// closing the window so the next input opens a fresh one.
///
/// Only the active workspace, because a background one was already saved when
/// the user switched away from it, and quit saves them all. Routing through
/// [`Stoat::save_workspace`] is what keeps the write async and keeps the
/// fresh-session and persistence-disabled gates in one place.
///
/// Returns `false` always: the write lands on the blocking pool and produces
/// nothing a settle loop waits on.
pub fn drain_pending_workspace_autosave(stoat: &mut Stoat) -> bool {
    while stoat.workspace_autosave_rx.try_recv().is_ok() {
        stoat.pending_workspace_autosave = None;
        stoat.save_workspace(stoat.active_workspace);
    }
    false
}

/// Drain the windows-file debounce marker, saving the registry with the size
/// each window settled on.
///
/// Always returns `false`, since the write lands on the blocking pool and
/// produces nothing a settle loop waits on.
pub(crate) fn drain_pending_windows_save(stoat: &mut Stoat) -> bool {
    while stoat.windows_save_rx.try_recv().is_ok() {
        stoat.pending_windows_save = None;
        stoat.save_windows_state();
    }
    false
}

/// Arm a reindex for each file that the code index records below `dir`, a path
/// that left the disk or that something else took.
///
/// A directory that moves away raises one event, on the directory, and no event
/// names the files it held. Each reindex finds its file gone and takes it out of
/// the graph, and a file that is back on disk by then reindexes instead. A path
/// that was a file has nothing recorded below it.
fn reindex_departed_files(stoat: &mut Stoat, dir: &Path, git_root: &Path) {
    let Some(rel_dir) = crate::code_index::build::relpath(git_root, dir) else {
        return;
    };
    let departed: Vec<PathBuf> = stoat
        .active_workspace()
        .file_paths
        .below(Path::new(&rel_dir))
        .map(|rel| git_root.join(rel))
        .collect();
    for path in departed {
        arm_index_external_edit_debounce(stoat, path);
    }
}

/// Collect `path` for a debounced reindex after an external change.
///
/// A burst shares one window rather than getting a timer each. The window opens
/// on the first path and covers every path that arrives before it closes, so a
/// checkout costs one task however many files it touches.
fn arm_index_external_edit_debounce(stoat: &mut Stoat, path: PathBuf) {
    let opening = stoat.index_pending_external_edits.is_empty();
    stoat.index_pending_external_edits.insert(path);
    if opening {
        arm_index_external_edit_timer(stoat);
    }
}

/// Start the shared debounce window, replacing any timer already held.
fn arm_index_external_edit_timer(stoat: &mut Stoat) {
    let executor = stoat.executor.clone();
    let tx = stoat.index_external_edit_tx.clone();
    let redraw = stoat.redraw_notify.clone();
    stoat.index_external_edit_timer = Some(stoat.executor.spawn_with_redraw(redraw, async move {
        executor.timer(FS_WATCH_DEBOUNCE).await;
        let _ = tx.send(()).await;
    }));
}

/// Reindex the external-change paths whose debounce window has closed.
/// Returns `true` if any path was handled so the harness settle loop
/// re-iterates.
///
/// Takes at most [`INDEX_EXTERNAL_DRAIN_CAP`] paths per pass and re-arms
/// the window on whatever is left, so a checkout's worth of files reaches
/// the blocking pool in paced batches rather than all in one turn.
pub fn drain_pending_index_edits(stoat: &mut Stoat) -> bool {
    if stoat.index_external_edit_rx.try_recv().is_err() {
        return false;
    }

    let mut pending = std::mem::take(&mut stoat.index_pending_external_edits);
    let batch: Vec<PathBuf> = pending
        .iter()
        .take(INDEX_EXTERNAL_DRAIN_CAP)
        .cloned()
        .collect();
    for path in &batch {
        pending.remove(path);
    }
    stoat.index_pending_external_edits = pending;

    for path in batch {
        reindex_external_path(stoat, path);
    }

    if !stoat.index_pending_external_edits.is_empty() {
        arm_index_external_edit_timer(stoat);
    }
    true
}

/// Reindex a file changed outside the editor.
///
/// A still-present file whose on-disk content matches the graph's
/// recorded hash is skipped, since the editor's own save already
/// indexed it. A changed file is re-extracted from disk. A file that no
/// longer exists is removed from the graph.
///
/// All three decisions are the job's, because telling them apart means
/// reading the file. What stays here is the graph lookup naming what the
/// job expects to find, which costs one map read.
fn reindex_external_path(stoat: &mut Stoat, path: PathBuf) {
    let git_root = stoat.active_workspace().git_root.clone();
    let Some(rel_path) = crate::code_index::build::relpath(&git_root, &path) else {
        return;
    };
    let file = crate::code_index::build::file_id(&rel_path);

    let handles = crate::code_index::build::IndexBuild {
        fs: stoat.fs_host.clone(),
        languages: stoat.language_registry.clone(),
        tx: stoat.active_workspace().index_update_tx.clone(),
        redraw: stoat.redraw_notify.clone(),
        drain: stoat.drain_notify.clone(),
    };
    let target = crate::code_index::build::ExternalReindex {
        git_root,
        path,
        rel_path,
        file,
        expected: stoat.active_workspace().code_graph.content_hash(file),
    };
    crate::code_index::build::reindex_path(&stoat.executor, handles, target).detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every path comes back once, at the place of its last event, and a file
    /// that was made and then written is still a new one.
    #[test]
    fn missed_events_come_back_in_the_order_they_came_in() {
        let mut missed = MissedEvents::default();
        for (path, kind) in [
            ("b", FsEventKind::Created),
            ("c", FsEventKind::Modified),
            ("b", FsEventKind::Modified),
            ("a", FsEventKind::Modified),
            ("c", FsEventKind::Removed),
        ] {
            missed.push(PathBuf::from(path), kind);
        }

        let expected = [
            ("b", FsEventKind::Created),
            ("a", FsEventKind::Modified),
            ("c", FsEventKind::Removed),
        ]
        .map(|(path, kind)| (PathBuf::from(path), kind));
        assert_eq!(
            (missed.take(), missed.take()),
            (expected.to_vec(), Vec::new())
        );
    }

    /// A path's last event in a turn decides it, whatever came before.
    #[test]
    fn a_turns_changes_plan_one_edit_with_the_last_event_winning() {
        let paths = ["a", "b", "c"].map(PathBuf::from);
        let changes = [
            ("d", true),
            ("b", false),
            ("a", true),
            ("e", true),
            ("e", false),
            ("c", false),
            ("c", true),
        ]
        .map(|(path, arrived)| (PathBuf::from(path), arrived))
        .to_vec();

        let edit = plan_path_edit(&paths, changes);
        assert_eq!(
            (edit.departing, edit.arriving),
            (
                HashSet::from([OsString::from("b")]),
                vec![PathBuf::from("d")]
            ),
        );
    }

    /// A save writes a temp name and renames it over the target. The list never
    /// held the temp name and already holds the target, so nothing changes.
    #[test]
    fn a_save_through_a_temp_name_plans_no_edit() {
        let paths = ["a", "b"].map(PathBuf::from);
        let changes = vec![(PathBuf::from("tmp"), false), (PathBuf::from("b"), true)];

        let edit = plan_path_edit(&paths, changes);
        assert_eq!(
            (edit.departing, edit.arriving),
            (HashSet::new(), Vec::new())
        );
    }

    /// A departed directory takes the listed paths below it, and not a sibling
    /// whose name extends its own. A path's own arrival outranks the departure
    /// of its directory.
    #[test]
    fn a_departed_directory_takes_the_listed_paths_below_it() {
        let paths = ["d/a", "d/sub/b", "d/c", "d.rs", "dx/e"].map(PathBuf::from);
        let changes = vec![(PathBuf::from("d"), false), (PathBuf::from("d/c"), true)];

        let edit = plan_path_edit(&paths, changes);
        assert_eq!(
            (edit.departing, edit.arriving),
            (
                HashSet::from(["d/a", "d/sub/b"].map(OsString::from)),
                Vec::new()
            ),
        );
    }
}
