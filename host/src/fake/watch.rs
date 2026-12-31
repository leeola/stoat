use crate::{
    fake::fs::FakeFs,
    watch::{FsEventKind, FsWatchEvent, FsWatchHost, WakeFn, WatchToken, merge_event_kind},
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
};

/// Called with each path that a watch is about to be made of, installed through
/// [`FakeFsWatcher::set_watch_hook`].
pub type WatchHook = Box<dyn Fn(&Path) + Send + Sync>;

/// In-memory [`FsWatchHost`] for tests. Events are produced either by
/// explicit calls to [`Self::inject`] or, when paired with a [`FakeFs`]
/// via [`Self::install_on`], automatically when [`FsHost::write`]
/// (`crate::fs::FsHost::write`) lands on a watched path.
pub struct FakeFsWatcher {
    state: Mutex<FakeWatchState>,
    wake: Mutex<Option<WakeFn>>,
    watch_hook: Mutex<Option<WatchHook>>,
}

struct FakeWatchState {
    next_id: u64,
    tokens: BTreeMap<WatchToken, PathBuf>,
    paths: BTreeMap<PathBuf, Vec<WatchToken>>,
    recursive: BTreeSet<WatchToken>,
    failing: BTreeSet<PathBuf>,
    queue: VecDeque<FsWatchEvent>,
}

impl Default for FakeFsWatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeFsWatcher {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(FakeWatchState {
                next_id: 0,
                tokens: BTreeMap::new(),
                paths: BTreeMap::new(),
                recursive: BTreeSet::new(),
                failing: BTreeSet::new(),
                queue: VecDeque::new(),
            }),
            wake: Mutex::new(None),
            watch_hook: Mutex::new(None),
        }
    }

    /// Install a callback that runs before each watch is made. What it puts at
    /// the path comes too early for an event, as what another program makes at
    /// that moment does.
    pub fn set_watch_hook(&self, hook: WatchHook) {
        *self.watch_hook.lock().expect("FakeFsWatcher poisoned") = Some(hook);
    }

    /// Queue an event for `path` regardless of whether the path is
    /// currently watched. For a watcher that behaves like a paired
    /// [`FakeFs`] write, use [`Self::install_on`] instead.
    ///
    /// An event for a path already queued merges into that entry through
    /// [`merge_event_kind`], matching what the production watcher does, so
    /// a test that emits three writes to one file drains one event. The
    /// entry keeps its original position, so paths drain in the order they
    /// were first named.
    ///
    /// Also matching production, an event that fills an empty queue runs the
    /// wake from [`FsWatchHost::set_wake`], so a test drives the same
    /// idle-drain path a real burst does.
    pub fn inject(&self, path: impl AsRef<Path>, kind: FsEventKind) {
        let path = path.as_ref().to_path_buf();

        let opened = {
            let mut state = self.state.lock().expect("FakeFsWatcher poisoned");
            match state.queue.iter_mut().find(|e| e.path == path) {
                Some(queued) => {
                    queued.kind = merge_event_kind(Some(queued.kind), kind);
                    false
                },
                None => {
                    let was_empty = state.queue.is_empty();
                    state.queue.push_back(FsWatchEvent { path, kind });
                    was_empty
                },
            }
        };

        if opened && let Some(wake) = self.wake.lock().expect("FakeFsWatcher poisoned").as_ref() {
            wake();
        }
    }

    /// Events queued and not yet taken, so a test can wait on a drain it
    /// cannot observe through the editor.
    ///
    /// A caller running the editor's loop holds it borrowed for as long as the
    /// loop runs, and this side of the watcher is shared.
    pub fn pending(&self) -> usize {
        self.state
            .lock()
            .expect("FakeFsWatcher poisoned")
            .queue
            .len()
    }

    /// Arm a sticky failure for `path`. Every later watch of it fails, as every
    /// watch does once the platform's limit is reached.
    pub fn fail_watches_of(&self, path: impl AsRef<Path>) {
        let mut state = self.state.lock().expect("FakeFsWatcher poisoned");
        state.failing.insert(path.as_ref().to_path_buf());
    }

    /// Snapshot of currently-watched paths. Each path appears once
    /// regardless of how many tokens reference it.
    pub fn watched_paths(&self) -> Vec<PathBuf> {
        let state = self.state.lock().expect("FakeFsWatcher poisoned");
        state.paths.keys().cloned().collect()
    }

    /// Snapshot of the paths watched through [`FsWatchHost::watch_recursive`].
    ///
    /// [`Self::watched_paths`] lists these beside the flat ones, so this is
    /// what tells a whole-tree watch from a flat watch on the same path.
    pub fn recursive_paths(&self) -> Vec<PathBuf> {
        let state = self.state.lock().expect("FakeFsWatcher poisoned");
        let paths: BTreeSet<&PathBuf> = state
            .recursive
            .iter()
            .filter_map(|token| state.tokens.get(token))
            .collect();
        paths.into_iter().cloned().collect()
    }

    /// How many live tokens watch `path`, so a test sees a directory that was
    /// registered twice.
    pub fn watch_count(&self, path: &Path) -> usize {
        let state = self.state.lock().expect("FakeFsWatcher poisoned");
        state.paths.get(path).map_or(0, Vec::len)
    }

    /// Wire `fs` so every successful [`FsHost::write`]
    /// (`crate::fs::FsHost::write`) on a currently-watched path
    /// auto-emits a [`FsEventKind::Modified`] event. Holds a weak
    /// reference to `self`, so dropping the watcher disarms the hook
    /// silently.
    pub fn install_on(self: &Arc<Self>, fs: &FakeFs) {
        let weak = Arc::downgrade(self);
        fs.set_write_hook(Box::new(move |path: &Path| {
            let Some(watcher) = Weak::upgrade(&weak) else {
                return;
            };
            if watcher.is_watching(path) {
                watcher.inject(path, FsEventKind::Modified);
            }
        }));
    }
}

impl FsWatchHost for FakeFsWatcher {
    fn watch(&self, path: &Path) -> io::Result<WatchToken> {
        if let Some(hook) = &*self.watch_hook.lock().expect("FakeFsWatcher poisoned") {
            hook(path);
        }

        let mut state = self.state.lock().expect("FakeFsWatcher poisoned");
        if state.failing.contains(path) {
            return Err(io::Error::other("the watch limit is reached"));
        }

        let token = WatchToken(state.next_id);
        state.next_id += 1;
        state.tokens.insert(token, path.to_path_buf());
        state
            .paths
            .entry(path.to_path_buf())
            .or_default()
            .push(token);
        Ok(token)
    }

    fn watch_recursive(&self, path: &Path) -> io::Result<WatchToken> {
        let token = self.watch(path)?;
        self.state
            .lock()
            .expect("FakeFsWatcher poisoned")
            .recursive
            .insert(token);
        Ok(token)
    }

    fn unwatch(&self, token: WatchToken) {
        let mut state = self.state.lock().expect("FakeFsWatcher poisoned");
        let Some(path) = state.tokens.remove(&token) else {
            return;
        };
        state.recursive.remove(&token);
        let now_empty = match state.paths.get_mut(&path) {
            Some(tokens) => {
                tokens.retain(|t| *t != token);
                tokens.is_empty()
            },
            None => false,
        };
        if now_empty {
            state.paths.remove(&path);
        }
    }

    fn is_watching(&self, path: &Path) -> bool {
        let state = self.state.lock().expect("FakeFsWatcher poisoned");
        state.paths.contains_key(path)
    }

    fn try_recv(&self) -> Option<FsWatchEvent> {
        self.state
            .lock()
            .expect("FakeFsWatcher poisoned")
            .queue
            .pop_front()
    }

    fn report_found(&self, path: &Path) {
        self.inject(path, FsEventKind::Found);
    }

    fn set_wake(&self, wake: WakeFn) {
        *self.wake.lock().expect("FakeFsWatcher poisoned") = Some(wake);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::FsHost;

    #[test]
    fn inject_and_drain() {
        let watcher = FakeFsWatcher::new();
        watcher.inject("/a", FsEventKind::Modified);
        watcher.inject("/b", FsEventKind::Created);
        assert_eq!(
            watcher.try_recv(),
            Some(FsWatchEvent {
                path: PathBuf::from("/a"),
                kind: FsEventKind::Modified,
            }),
        );
        assert_eq!(
            watcher.try_recv(),
            Some(FsWatchEvent {
                path: PathBuf::from("/b"),
                kind: FsEventKind::Created,
            }),
        );
        assert_eq!(watcher.try_recv(), None);
    }

    #[test]
    fn watch_records_path() {
        let watcher = FakeFsWatcher::new();
        watcher.watch(Path::new("/x")).unwrap();
        watcher.watch(Path::new("/y")).unwrap();
        let mut paths = watcher.watched_paths();
        paths.sort();
        assert_eq!(paths, [PathBuf::from("/x"), PathBuf::from("/y")]);
    }

    #[test]
    fn watch_recursive_records_path() {
        let watcher = FakeFsWatcher::new();
        watcher.watch(Path::new("/flat")).unwrap();
        let token = watcher.watch_recursive(Path::new("/root")).unwrap();
        assert_eq!(
            (watcher.watched_paths(), watcher.recursive_paths()),
            (
                vec![PathBuf::from("/flat"), PathBuf::from("/root")],
                vec![PathBuf::from("/root")],
            ),
        );

        watcher.unwatch(token);
        assert_eq!(watcher.recursive_paths(), Vec::<PathBuf>::new());
    }

    #[test]
    fn unwatch_removes_only_matching_token() {
        let watcher = FakeFsWatcher::new();
        let t1 = watcher.watch(Path::new("/x")).unwrap();
        let t2 = watcher.watch(Path::new("/x")).unwrap();
        assert_ne!(t1, t2);
        watcher.unwatch(t1);
        assert!(watcher.is_watching(Path::new("/x")));
        watcher.unwatch(t2);
        assert!(!watcher.is_watching(Path::new("/x")));
    }

    #[test]
    fn unwatch_unknown_token_is_noop() {
        let watcher = FakeFsWatcher::new();
        watcher.unwatch(WatchToken(99));
        let token = watcher.watch(Path::new("/x")).unwrap();
        watcher.unwatch(token);
        assert!(watcher.watched_paths().is_empty());
    }

    #[test]
    fn install_on_emits_modified_for_watched_writes() {
        let fs = FakeFs::new();
        let watcher = Arc::new(FakeFsWatcher::new());
        watcher.install_on(&fs);
        watcher.watch(Path::new("/a/b.txt")).unwrap();

        fs.write(Path::new("/a/b.txt"), b"hello").unwrap();
        assert_eq!(
            watcher.try_recv(),
            Some(FsWatchEvent {
                path: PathBuf::from("/a/b.txt"),
                kind: FsEventKind::Modified,
            }),
        );
        assert_eq!(watcher.try_recv(), None);
    }

    #[test]
    fn install_on_skips_unwatched_writes() {
        let fs = FakeFs::new();
        let watcher = Arc::new(FakeFsWatcher::new());
        watcher.install_on(&fs);

        fs.write(Path::new("/untracked"), b"hi").unwrap();
        assert_eq!(watcher.try_recv(), None);
    }

    #[test]
    fn install_on_skips_after_watcher_dropped() {
        let fs = FakeFs::new();
        let watcher = Arc::new(FakeFsWatcher::new());
        watcher.install_on(&fs);
        watcher.watch(Path::new("/a")).unwrap();
        drop(watcher);
        fs.write(Path::new("/a"), b"x").unwrap();
        // Hook upgrades a Weak; once the last Arc is dropped the hook
        // becomes a no-op without crashing FakeFs::write.
    }

    #[test]
    fn write_failure_skips_hook() {
        use std::io;
        let fs = FakeFs::new();
        let watcher = Arc::new(FakeFsWatcher::new());
        watcher.install_on(&fs);
        watcher.watch(Path::new("/locked")).unwrap();
        fs.fail_writes_to("/locked", io::ErrorKind::PermissionDenied);
        let _ = fs.write(Path::new("/locked"), b"x");
        assert_eq!(watcher.try_recv(), None);
    }
}
