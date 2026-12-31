use notify::{
    RecommendedWatcher, RecursiveMode, Watcher,
    event::{EventKind as NotifyEventKind, ModifyKind},
};
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct WatchToken(pub(crate) u64);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum FsEventKind {
    Modified,
    Created,
    /// Something left the path.
    ///
    /// Something else can stand there. A tree that moved away goes on to report
    /// under the paths that it had, so its deletion can follow the arrival of
    /// another tree.
    Removed,
    Renamed,
    /// A path that stands there, although no event told of its arrival.
    ///
    /// Nobody is known to have written it, so a caller that looks for writes
    /// passes it by. No platform reports this kind. It comes from
    /// [`FsWatchHost::report_found`].
    Found,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FsWatchEvent {
    pub path: PathBuf,
    pub kind: FsEventKind,
}

/// The callback a host runs when its queue goes from empty to occupied,
/// installed through [`FsWatchHost::set_wake`].
pub type WakeFn = Box<dyn Fn() + Send + Sync>;

/// Filesystem-change subscription, modelled as a queue the host fills
/// in the background and the application drains synchronously.
///
/// Implementations may collapse repeated events for a single path into
/// fewer queue entries (notify backends differ in granularity); callers
/// must not assume one production-side write yields exactly one event.
/// Watching the same path twice and then unwatching one of the
/// resulting tokens leaves the remaining watch in place.
pub trait FsWatchHost: Send + Sync {
    /// Begin watching `path` non-recursively. The returned token
    /// identifies the watch for [`Self::unwatch`]; ignoring it leaves
    /// the watch active for the host's lifetime.
    ///
    /// Fails when no event for `path` would arrive, so that a caller that
    /// mirrors the disk does not count on one.
    ///
    /// A watch can end with its directory, when that is deleted or moved away.
    /// A directory that is made at `path` again needs another call, also while
    /// the path still has a token. The events for `path` are those of the
    /// directory that stood there at the last call.
    fn watch(&self, path: &Path) -> io::Result<WatchToken>;

    /// Begin watching `path` and everything beneath it. Like
    /// [`Self::watch`] but recursive, for subscribing to a whole
    /// directory tree from its root in a single call.
    fn watch_recursive(&self, path: &Path) -> io::Result<WatchToken>;

    /// Drop the watch for `token`. Tokens from another host or
    /// already-released tokens are silently ignored.
    fn unwatch(&self, token: WatchToken);

    /// Whether the host holds a watch on `path` itself.
    ///
    /// The watch of a directory that left the disk still counts, so this tells
    /// that a directory stood where a file stands.
    fn is_watching(&self, path: &Path) -> bool;

    /// Pop one queued event, or `None` if the queue is empty. Drives
    /// from a synchronous polling site (e.g. the editor's per-tick
    /// drain loop); does not block.
    fn try_recv(&self) -> Option<FsWatchEvent>;

    /// Queue `path` as [`FsEventKind::Found`].
    ///
    /// A caller that looks through the tree on another thread reports here what
    /// it finds, so that the drain reads it in line with the other events.
    fn report_found(&self, path: &Path);

    /// Install a callback the host runs when the queue goes from empty
    /// to occupied.
    ///
    /// A polling drain sees events only when something else already woke
    /// the caller. An editor that nobody types into therefore accumulates
    /// a checkout's worth of events until the next keystroke. The wake is
    /// what lets the caller drain while the user is idle.
    ///
    /// Runs on the host's background thread, so it must not block. Hosts
    /// that never produce events ignore it.
    fn set_wake(&self, wake: WakeFn) {
        let _ = wake;
    }
}

/// Fold `next` into the kind already queued for a path.
///
/// A creation or a rename followed by a modification keeps its kind. Both
/// can bring a path into the tree, and the caller acts on the arrival itself,
/// since a new directory needs its own watch. A merged event reported as a
/// modification leaves that directory unwatched.
///
/// A path that is found adds nothing to an arrival. With a modification, before
/// or after it, it makes a creation, which is both an arrival and a write.
///
/// A removal after one of these three kinds is a rename, which gives no direction
/// and sends the caller to the disk. It can be the removal of an earlier file or
/// directory at the path, see [`FsEventKind::Removed`].
///
/// Every other pair takes the later kind, which is the one that describes
/// the file's present state.
pub fn merge_event_kind(prev: Option<FsEventKind>, next: FsEventKind) -> FsEventKind {
    match (prev, next) {
        (Some(FsEventKind::Created), FsEventKind::Modified | FsEventKind::Found) => {
            FsEventKind::Created
        },
        (Some(FsEventKind::Renamed), FsEventKind::Modified | FsEventKind::Found) => {
            FsEventKind::Renamed
        },
        (Some(FsEventKind::Modified), FsEventKind::Found)
        | (Some(FsEventKind::Found), FsEventKind::Modified) => FsEventKind::Created,
        (
            Some(FsEventKind::Created | FsEventKind::Renamed | FsEventKind::Found),
            FsEventKind::Removed,
        ) => FsEventKind::Renamed,
        _ => next,
    }
}

/// Production [`FsWatchHost`] backed by [`notify::RecommendedWatcher`].
///
/// notify's recommended watcher spawns its own platform-specific
/// background thread (FSEvents on macOS, inotify on Linux,
/// ReadDirectoryChangesW on Windows); the closure passed to
/// [`notify::recommended_watcher`] runs there and merges into the
/// shared map drained by [`Self::try_recv`].
pub struct LocalFsWatcher {
    inner: Mutex<LocalFsWatcherInner>,
    /// One entry per path, so a burst of writes to a file costs the drain
    /// one event however many the platform reports. Ordered so the drain
    /// walks a directory's files together rather than in arrival order.
    queue: Arc<Mutex<BTreeMap<PathBuf, FsEventKind>>>,
    wake: Arc<Mutex<Option<WakeFn>>>,
}

struct LocalFsWatcherInner {
    watcher: RecommendedWatcher,
    next_id: u64,
    tokens: BTreeMap<WatchToken, PathBuf>,
    refs: BTreeMap<PathBuf, PathWatch>,
}

/// What the tokens of one path share.
#[derive(Clone, Copy)]
struct PathWatch {
    /// How many tokens the path has.
    count: usize,
    /// The mode that serves all of them. notify itself keeps the mode of the
    /// last call.
    mode: RecursiveMode,
    /// The [`directory_id`] that `path` had at the last call.
    dir: Option<(u64, u64)>,
}

impl LocalFsWatcher {
    pub fn new() -> io::Result<Self> {
        let queue: Arc<Mutex<BTreeMap<PathBuf, FsEventKind>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let wake: Arc<Mutex<Option<WakeFn>>> = Arc::new(Mutex::new(None));

        let queue_for_handler = queue.clone();
        let wake_for_handler = wake.clone();
        let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            let Ok(event) = res else {
                return;
            };
            let Some(kind) = translate_event_kind(&event.kind) else {
                return;
            };

            enqueue(&queue_for_handler, &wake_for_handler, event.paths, kind);
        })
        .map_err(notify_to_io)?;

        Ok(Self {
            inner: Mutex::new(LocalFsWatcherInner {
                watcher,
                next_id: 0,
                tokens: BTreeMap::new(),
                refs: BTreeMap::new(),
            }),
            queue,
            wake,
        })
    }

    fn watch_with_mode(&self, path: &Path, mode: RecursiveMode) -> io::Result<WatchToken> {
        let mut inner = self.inner.lock().expect("LocalFsWatcher poisoned");
        let dir = directory_id(path);
        let held = inner.refs.get(path).copied();
        let mode = match held {
            Some(held) if held.mode == RecursiveMode::Recursive => held.mode,
            _ => mode,
        };

        // An inotify watch belongs to a directory and not to its path, so the
        // count cannot tell whether the directory that stands there has one.
        // Where it does, the call changes nothing. FSEvents watches the path,
        // and each call there restarts its stream.
        if held.is_none() || cfg!(target_os = "linux") {
            // A directory that moved away keeps its watch. notify goes on to
            // report it under this path, and its deletion ends the watch that
            // the path has by then.
            if held.is_some_and(|held| held.dir != dir) {
                let _ = inner.watcher.unwatch(path);
            }
            inner.watcher.watch(path, mode).map_err(notify_to_io)?;
        }

        let count = held.map_or(0, |held| held.count) + 1;
        inner
            .refs
            .insert(path.to_path_buf(), PathWatch { count, mode, dir });
        let token = WatchToken(inner.next_id);
        inner.next_id += 1;
        inner.tokens.insert(token, path.to_path_buf());
        Ok(token)
    }
}

impl FsWatchHost for LocalFsWatcher {
    fn watch(&self, path: &Path) -> io::Result<WatchToken> {
        self.watch_with_mode(path, RecursiveMode::NonRecursive)
    }

    fn watch_recursive(&self, path: &Path) -> io::Result<WatchToken> {
        self.watch_with_mode(path, RecursiveMode::Recursive)
    }

    fn unwatch(&self, token: WatchToken) {
        let mut inner = self.inner.lock().expect("LocalFsWatcher poisoned");
        let Some(path) = inner.tokens.remove(&token) else {
            return;
        };
        let drop_path = match inner.refs.get_mut(&path) {
            Some(held) => {
                held.count = held.count.saturating_sub(1);
                held.count == 0
            },
            None => false,
        };
        if drop_path {
            inner.refs.remove(&path);
            let _ = inner.watcher.unwatch(&path);
        }
    }

    fn is_watching(&self, path: &Path) -> bool {
        let inner = self.inner.lock().expect("LocalFsWatcher poisoned");
        inner.refs.contains_key(path)
    }

    fn try_recv(&self) -> Option<FsWatchEvent> {
        self.queue
            .lock()
            .expect("LocalFsWatcher queue poisoned")
            .pop_first()
            .map(|(path, kind)| FsWatchEvent { path, kind })
    }

    fn report_found(&self, path: &Path) {
        enqueue(
            &self.queue,
            &self.wake,
            [path.to_path_buf()],
            FsEventKind::Found,
        );
    }

    fn set_wake(&self, wake: WakeFn) {
        *self.wake.lock().expect("LocalFsWatcher wake poisoned") = Some(wake);
    }
}

/// Zero-event [`FsWatchHost`]. Every `watch` fails with
/// [`io::ErrorKind::Unsupported`], and `try_recv` always returns `None`.
/// Used as the default registered on `Stoat::new` so the editor
/// constructs without fallible IO; the bin layer swaps in
/// [`LocalFsWatcher`] and tests swap in [`crate::FakeFsWatcher`].
#[derive(Default)]
pub struct NoopFsWatcher;

impl NoopFsWatcher {
    pub fn new() -> Self {
        Self
    }
}

impl FsWatchHost for NoopFsWatcher {
    fn watch(&self, _path: &Path) -> io::Result<WatchToken> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn watch_recursive(&self, path: &Path) -> io::Result<WatchToken> {
        self.watch(path)
    }

    fn unwatch(&self, _token: WatchToken) {}

    fn is_watching(&self, _path: &Path) -> bool {
        false
    }

    fn try_recv(&self) -> Option<FsWatchEvent> {
        None
    }

    fn report_found(&self, _path: &Path) {}
}

/// Queue an event of `kind` for each of `paths`, and run the wake if they are
/// the first to wait.
///
/// Only the empty-to-occupied edge wakes, so a burst wakes the drain once
/// rather than per event. The drain empties the map, which is what arms the
/// next edge.
fn enqueue(
    queue: &Mutex<BTreeMap<PathBuf, FsEventKind>>,
    wake: &Mutex<Option<WakeFn>>,
    paths: impl IntoIterator<Item = PathBuf>,
    kind: FsEventKind,
) {
    let was_empty = {
        let mut q = queue.lock().expect("LocalFsWatcher queue poisoned");
        let was_empty = q.is_empty();
        for path in paths {
            let merged = merge_event_kind(q.get(&path).copied(), kind);
            q.insert(path, merged);
        }
        was_empty && !q.is_empty()
    };

    if was_empty && let Some(wake) = wake.lock().expect("LocalFsWatcher wake poisoned").as_ref() {
        wake();
    }
}

/// Map a [`notify::Event`] kind onto the smaller [`FsEventKind`] surface.
/// Returns `None` for events we don't propagate (`Access`, `Any`,
/// `Other`); access events especially are noise on Linux.
fn translate_event_kind(kind: &NotifyEventKind) -> Option<FsEventKind> {
    match kind {
        NotifyEventKind::Create(_) => Some(FsEventKind::Created),
        NotifyEventKind::Remove(_) => Some(FsEventKind::Removed),
        NotifyEventKind::Modify(ModifyKind::Name(_)) => Some(FsEventKind::Renamed),
        NotifyEventKind::Modify(_) => Some(FsEventKind::Modified),
        NotifyEventKind::Access(_) | NotifyEventKind::Any | NotifyEventKind::Other => None,
    }
}

fn notify_to_io(err: notify::Error) -> io::Error {
    io::Error::other(format!("notify: {err}"))
}

/// What tells the directory at `path` from another one that takes its place, or
/// `None` when nothing stands there.
///
/// A directory made after the other one is deleted can get the same answer. No
/// watch is left of that one.
#[cfg(unix)]
fn directory_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;

    let meta = std::fs::metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn directory_id(_path: &Path) -> Option<(u64, u64)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{AccessKind, CreateKind, DataChange, RemoveKind, RenameMode};
    use std::{
        fs, iter,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use tempfile::TempDir;

    #[test]
    fn translates_notify_kinds_to_fs_events() {
        let cases = [
            (
                NotifyEventKind::Create(CreateKind::File),
                Some(FsEventKind::Created),
            ),
            (
                NotifyEventKind::Remove(RemoveKind::File),
                Some(FsEventKind::Removed),
            ),
            (
                NotifyEventKind::Modify(ModifyKind::Name(RenameMode::To)),
                Some(FsEventKind::Renamed),
            ),
            (
                NotifyEventKind::Modify(ModifyKind::Data(DataChange::Content)),
                Some(FsEventKind::Modified),
            ),
            (
                NotifyEventKind::Modify(ModifyKind::Any),
                Some(FsEventKind::Modified),
            ),
            (NotifyEventKind::Access(AccessKind::Read), None),
            (NotifyEventKind::Any, None),
            (NotifyEventKind::Other, None),
        ];
        for (kind, expected) in cases {
            assert_eq!(translate_event_kind(&kind), expected, "kind: {kind:?}");
        }
    }

    #[test]
    fn a_watcher_without_events_takes_no_watch() {
        let (watcher, dir) = (NoopFsWatcher::new(), Path::new("/repo"));
        let refused = [watcher.watch(dir), watcher.watch_recursive(dir)]
            .map(|watch| watch.map_err(|err| err.kind()));

        assert_eq!(refused, [Err(io::ErrorKind::Unsupported); 2]);
    }

    #[test]
    fn a_watch_outlives_its_directory_until_it_is_dropped() {
        let root = TempDir::new().expect("a temporary directory");
        let dir = root.path().join("dir");
        fs::create_dir(&dir).expect("a directory");
        let watcher = LocalFsWatcher::new().expect("a watcher");

        let before = watcher.is_watching(&dir);
        let tokens = [(); 2].map(|()| watcher.watch(&dir).expect("a watch"));
        fs::remove_dir(&dir).expect("an empty directory");
        let gone = watcher.is_watching(&dir);
        let dropped = tokens.map(|token| {
            watcher.unwatch(token);
            watcher.is_watching(&dir)
        });

        assert_eq!((before, gone, dropped), (false, true, [true, false]));
    }

    /// The thread that finds a path is not the one that drains the queue, so the
    /// drain has to be woken for it.
    #[test]
    fn found_paths_wake_the_drain_once() {
        let watcher = LocalFsWatcher::new().expect("a watcher");
        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = wakes.clone();
        watcher.set_wake(Box::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        }));

        let paths = ["/a", "/b"].map(PathBuf::from);
        for path in &paths {
            watcher.report_found(path);
        }
        let queued: Vec<FsWatchEvent> = iter::from_fn(|| watcher.try_recv()).collect();

        let kind = FsEventKind::Found;
        assert_eq!(
            (wakes.load(Ordering::Relaxed), queued),
            (1, paths.map(|path| FsWatchEvent { path, kind }).to_vec()),
        );
    }

    /// An arrival is kept, because a caller that acts on it still has to see
    /// it. A removal after it leaves open which of the two the disk shows. A
    /// path that was found and written counts as created, since neither kind
    /// says both.
    #[test]
    fn merging_keeps_an_arrival_and_otherwise_takes_the_later_kind() {
        use FsEventKind::{Created, Found, Modified, Removed, Renamed};

        let cases = [
            (None, Modified, Modified),
            (None, Created, Created),
            (Some(Created), Modified, Created),
            (Some(Renamed), Modified, Renamed),
            (Some(Created), Removed, Renamed),
            (Some(Renamed), Removed, Renamed),
            (Some(Created), Renamed, Renamed),
            (Some(Created), Created, Created),
            (Some(Modified), Modified, Modified),
            (Some(Modified), Created, Created),
            (Some(Modified), Removed, Removed),
            (Some(Removed), Created, Created),
            (None, Found, Found),
            (Some(Created), Found, Created),
            (Some(Renamed), Found, Renamed),
            (Some(Modified), Found, Created),
            (Some(Found), Modified, Created),
            (Some(Removed), Found, Found),
            (Some(Found), Removed, Renamed),
        ];
        for (prev, next, expected) in cases {
            assert_eq!(
                merge_event_kind(prev, next),
                expected,
                "prev: {prev:?}, next: {next:?}",
            );
        }
    }

    /// The tests that wait for events from the disk. They run on Linux alone,
    /// because FSEvents does not deliver events reliably below the temporary
    /// directory.
    #[cfg(target_os = "linux")]
    mod inotify {
        use crate::watch::{FsEventKind, FsWatchHost, LocalFsWatcher};
        use std::{
            fs, iter,
            path::Path,
            thread,
            time::{Duration, Instant},
        };
        use tempfile::TempDir;

        /// The names below `root` that `watcher` reports as created, up to
        /// `last`. Gives up on that one after ten seconds.
        fn created_until(watcher: &LocalFsWatcher, root: &Path, last: &str) -> Vec<String> {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut names: Vec<String> = Vec::new();
            while Instant::now() < deadline && names.last().is_none_or(|name| name != last) {
                match watcher.try_recv() {
                    Some(event) if event.kind == FsEventKind::Created => {
                        let name = event.path.strip_prefix(root).expect("a path below root");
                        names.push(name.display().to_string());
                    },
                    Some(_) => {},
                    None => thread::sleep(Duration::from_millis(1)),
                }
            }
            names
        }

        /// Waits until `watcher` has queued an event on `path`, and gives up after
        /// ten seconds.
        ///
        /// Events come in order, so what the disk raised before that one is queued
        /// too. The return of a call to the watcher does not tell this, because
        /// notify's thread can answer it before it reads the events that wait.
        fn wait_until_queued(watcher: &LocalFsWatcher, path: &Path) {
            let deadline = Instant::now() + Duration::from_secs(10);
            let queued = || watcher.queue.lock().expect("the queue").contains_key(path);
            while Instant::now() < deadline && !queued() {
                thread::sleep(Duration::from_millis(1));
            }
        }

        /// The count of a path outlives its directory, and it must not stand in
        /// for a watch on the directory that takes the path next.
        #[test]
        fn a_directory_that_is_made_again_is_watched_again() {
            let root = TempDir::new().expect("a temporary directory");
            let dir = root.path().join("dir");
            let watcher = LocalFsWatcher::new().expect("a watcher");
            watcher.watch(root.path()).expect("a watch");
            let make_and_fill = || {
                fs::create_dir(&dir).expect("a directory");
                let mut names = created_until(&watcher, root.path(), "dir");
                watcher.watch(&dir).expect("a watch");
                fs::write(dir.join("file"), "").expect("a file");
                names.extend(created_until(&watcher, root.path(), "dir/file"));
                names
            };

            let first = make_and_fill();
            fs::remove_dir_all(&dir).expect("a directory to delete");
            let after_a_delete = make_and_fill();
            fs::rename(&dir, root.path().join("moved")).expect("a directory to move");
            let after_a_move = make_and_fill();

            assert_eq!(
                [first, after_a_delete, after_a_move],
                [["dir", "dir/file"]; 3]
            );
        }

        /// An inotify watch goes along with a directory that moves away. There it
        /// still reports under the path it was made for, and its deletion ends the
        /// watch that the path has by then.
        #[test]
        fn a_path_reports_the_directory_that_stands_there() {
            let root = TempDir::new().expect("a temporary directory");
            let [dir, moved] = ["dir", "moved"].map(|name| root.path().join(name));
            let watcher = LocalFsWatcher::new().expect("a watcher");
            fs::create_dir(&dir).expect("a directory");
            watcher.watch(&dir).expect("a watch");

            fs::rename(&dir, &moved).expect("a directory to move");
            fs::create_dir(&dir).expect("a directory");
            watcher.watch(&dir).expect("a watch");
            fs::write(moved.join("elsewhere"), "").expect("a file");
            fs::write(dir.join("one"), "").expect("a file");
            let mut names = created_until(&watcher, root.path(), "dir/one");

            fs::remove_dir_all(&moved).expect("a directory to delete");
            // notify's thread answers this call after it read the deletion.
            watcher.watch(root.path()).expect("a watch");
            fs::write(dir.join("two"), "").expect("a file");
            names.extend(created_until(&watcher, root.path(), "dir/two"));

            assert_eq!(names, ["dir/one", "dir/two"]);
        }

        /// A tree that moved away goes on to report its directories under the paths
        /// that they had. Another tree can hold a directory there by the time the
        /// first one is deleted.
        #[test]
        fn a_late_deletion_leaves_the_arrival_at_its_path_in_the_queue() {
            let root = TempDir::new().expect("a temporary directory");
            let [tree, moved] = ["tree", "moved"].map(|name| root.path().join(name));
            let [dir, last] = ["dir", "last"].map(|name| tree.join(name));
            let watcher = LocalFsWatcher::new().expect("a watcher");
            for made in [&tree, &dir] {
                fs::create_dir(made).expect("a directory");
                watcher.watch(made).expect("a watch");
            }

            fs::rename(&tree, &moved).expect("a tree to move");
            wait_until_queued(&watcher, &tree);
            fs::create_dir(&tree).expect("a directory");
            watcher.watch(&tree).expect("a watch");
            fs::create_dir(&dir).expect("a directory");
            fs::remove_dir_all(&moved).expect("a tree to delete");
            fs::create_dir(&last).expect("a directory");
            wait_until_queued(&watcher, &last);

            let queued: Vec<_> = iter::from_fn(|| watcher.try_recv())
                .map(|event| (event.path, event.kind))
                .collect();
            assert_eq!(
                queued,
                [
                    (tree, FsEventKind::Renamed),
                    (dir, FsEventKind::Renamed),
                    (last, FsEventKind::Created),
                ]
            );
        }

        /// A linked worktree of a bare repository watches `refs` whole, and the
        /// workspace of that repository watches the same directory flat.
        #[test]
        fn a_flat_watch_leaves_a_recursive_one_whole() {
            let reported = [false, true].map(|recursive| {
                let root = TempDir::new().expect("a temporary directory");
                let dir = root.path().join("dir");
                let watcher = LocalFsWatcher::new().expect("a watcher");
                if recursive {
                    watcher.watch_recursive(root.path()).expect("a watch");
                }
                watcher.watch(root.path()).expect("a watch");

                fs::create_dir(&dir).expect("a directory");
                let mut names = created_until(&watcher, root.path(), "dir");
                // notify's thread reports `dir` before it adds a watch there,
                // and it answers this call after that.
                watcher.watch(root.path()).expect("a watch");

                fs::write(dir.join("file"), "").expect("a file");
                fs::write(root.path().join("last"), "").expect("a file");
                names.extend(created_until(&watcher, root.path(), "last"));
                names
            });

            assert_eq!(
                reported,
                [vec!["dir", "last"], vec!["dir", "dir/file", "last"]]
            );
        }
    }
}
