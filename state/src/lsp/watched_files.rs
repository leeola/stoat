//! The file watchers a language server registers with the editor.
//!
//! A server must learn about files that change on disk outside the editor: a
//! new source file, a deleted one, or a manifest edit. Stoat offers dynamic
//! registration of `workspace/didChangeWatchedFiles`, and a server that uses it
//! turns its own watcher off. From then on, the server learns about the disk
//! only through the notifications the editor sends. A registration that the
//! editor holds and never serves leaves the server blind to the disk after
//! startup.
//!
//! A registration's globs compile once, when the server sends them. Each
//! changed path is then tested against the compiled form.
//!
//! The editor also records the files on disk that each server's watchers cover.
//! A directory that moves away reaches the editor as one event on the
//! directory, and no event names the files it held. The record is what lets the
//! editor report each of those files deleted. It also shows how a tree differs
//! from the one whose place it took, which raises no event for any file.
//!
//! See also:
//! - [`crate::lsp::drain`] for the requests that hold and drop registrations.
//! - [`crate::debounce::drain_fs_watch_events`] for the changes sent to them.

use crate::{app::TreeWatch, host::FsHost, lsp::util};
use globset::{Glob, GlobMatcher};
use lsp_types::{
    DidChangeWatchedFilesRegistrationOptions, FileChangeType, FileSystemWatcher, GlobPattern,
    OneOf, Registration, WatchKind,
    notification::{DidChangeWatchedFiles, Notification},
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Bound,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use stoat_scheduler::{Executor, Task};
use tokio::sync::Notify;

/// One `workspace/didChangeWatchedFiles` registration of a language server,
/// with its globs compiled.
#[derive(Clone)]
pub struct WatchedFilesRegistration {
    /// The id the server registered under, which its unregistration names.
    pub id: String,
    watchers: Vec<CompiledWatcher>,
}

/// One glob of a registration and the change kinds the server wants for it.
#[derive(Clone)]
struct CompiledWatcher {
    matcher: GlobMatcher,
    /// The folder a relative pattern matches below, or `None` for a pattern
    /// that matches the whole absolute path.
    base: Option<PathBuf>,
    kind: WatchKind,
}

impl WatchedFilesRegistration {
    /// Whether the server asked to hear about a `change` to `path`.
    pub fn matches(&self, path: &Path, change: FileChangeType) -> bool {
        let wanted = watch_kind(change);
        self.watchers
            .iter()
            .any(|watcher| watcher.kind.contains(wanted) && watcher.matches(path))
    }

    /// Whether the server asked to hear about any kind of change to `path`.
    fn covers(&self, path: &Path) -> bool {
        self.watchers.iter().any(|watcher| watcher.matches(path))
    }
}

impl CompiledWatcher {
    fn matches(&self, path: &Path) -> bool {
        match &self.base {
            Some(base) => path
                .strip_prefix(base)
                .is_ok_and(|relative| self.matcher.is_match(relative)),
            None => self.matcher.is_match(path),
        }
    }
}

/// One language server's file watchers, and the files on disk they name.
///
/// The record holds the files below the language-server root that a watcher
/// covers, as the editor last saw the disk. A walk fills it when the server
/// registers watchers, and again when another tree takes the place of the one at
/// the root. The fs-watch drain keeps it current after that.
///
/// A directory that leaves the disk takes the recorded files below it, and that
/// is how they reach the server as deletions.
#[derive(Default)]
pub struct FileWatchers {
    pub registrations: Vec<WatchedFilesRegistration>,
    files: WatchedFiles,
}

impl FileWatchers {
    /// Whether a registration asks to hear about a `change` to `path`.
    pub(crate) fn matches(&self, path: &Path, change: FileChangeType) -> bool {
        self.registrations
            .iter()
            .any(|registration| registration.matches(path, change))
    }

    /// Record the file that arrived at `path`, when a watcher covers it.
    pub(crate) fn note_arrival(&mut self, path: &Path) {
        if self
            .registrations
            .iter()
            .any(|registration| registration.covers(path))
        {
            self.files.note(path, true);
        }
    }

    /// Record that `path` left the disk, as a file or as a directory, or that
    /// something else took its place.
    pub(crate) fn note_departure(&mut self, path: &Path) {
        self.files.note(path, false);
    }

    /// Take the recorded files that left the disk with `dir` and that a delete
    /// watcher names.
    ///
    /// Another directory can stand at `dir` and hold some of the files again, so
    /// `stands` says of each whether the disk holds it.
    ///
    /// Empty while a walk is out. Its landing reports them instead, together
    /// with the files the walk found there.
    pub(crate) fn take_departed_below(
        &mut self,
        dir: &Path,
        stands: impl Fn(&Path) -> bool,
    ) -> Vec<PathBuf> {
        if self.files.walk.is_some() {
            return Vec::new();
        }
        let below = take_below(&mut self.files.paths, dir);
        self.keep_standing(below, stands)
    }

    /// Refill the record from a walk of `root` on the blocking pool, which
    /// notifies `wake` when it finishes.
    ///
    /// The walk waits for `watch` to make the watches of the tree around `root`.
    /// A file that it misses then raises an event.
    ///
    /// A walk still out is dropped. The changes the drain kept for it carry
    /// over to this one, because the record has not taken them yet.
    ///
    /// With `replaced`, another tree stands at `root` than the one on record.
    /// No event tells how its files differ, so the landing returns that. A walk
    /// that is dropped before it lands leaves this to the next one.
    pub(crate) fn walk(
        &mut self,
        executor: &Executor,
        fs: Arc<dyn FsHost>,
        root: PathBuf,
        watch: Option<Arc<TreeWatch>>,
        wake: Arc<Notify>,
        replaced: bool,
    ) {
        let (changes, owed) = self
            .files
            .walk
            .take()
            .map(|walk| (walk.changes, walk.replaced))
            .unwrap_or_default();
        let replaced = replaced || owed;
        let recorded = replaced.then(|| self.files.paths.clone());

        let walked = Arc::new(Mutex::new(None));
        let task = executor.spawn_blocking({
            let walked = walked.clone();
            let registrations = self.registrations.clone();
            move || {
                if let Some(watch) = watch {
                    watch.make();
                }
                let mut files = list_watched_files(&*fs, &root, |path| {
                    registrations
                        .iter()
                        .any(|registration| registration.covers(path))
                });

                let mut unheard = recorded
                    .map(|recorded| compare(&recorded, &mut files, &root, |path| fs.exists(path)))
                    .unwrap_or_default();
                unheard.retain(|path, change| {
                    registrations
                        .iter()
                        .any(|registration| registration.matches(path, *change))
                });

                *walked.lock().expect("watched files walk mutex") =
                    Some(WalkedTree { files, unheard });
                wake.notify_one();
            }
        });

        self.files.walk = Some(FileWalk {
            _task: task,
            walked,
            changes,
            replaced,
        });
    }

    /// Land a finished walk, and return the changes that the server asked for
    /// and that the drain did not report. `stands` says of a file whether the
    /// disk holds it.
    ///
    /// Those are the files that left the disk while the walk was out, because
    /// the record that the drain reads waits on the walk. A replaced tree adds
    /// each file that differs from the record.
    ///
    /// `None` while no walk has finished.
    pub(crate) fn land_walk(
        &mut self,
        stands: impl Fn(&Path) -> bool,
    ) -> Option<Vec<(PathBuf, FileChangeType)>> {
        let WalkedTree { files, mut unheard } = self
            .files
            .walk
            .as_ref()?
            .walked
            .lock()
            .expect("watched files walk mutex")
            .take()?;
        let changes = self
            .files
            .walk
            .take()
            .map(|walk| walk.changes)
            .unwrap_or_default();

        for (path, _) in &changes {
            unheard.remove(path);
        }
        let departed = self.files.settle(files, &changes);
        let gone = self.keep_standing(departed, stands);
        unheard.extend(gone.into_iter().map(|path| (path, FileChangeType::DELETED)));
        Some(unheard.into_iter().collect())
    }

    /// Put each of `files` that `stands` on the disk back into the record, and
    /// return the rest that a delete watcher names.
    fn keep_standing(
        &mut self,
        files: Vec<PathBuf>,
        stands: impl Fn(&Path) -> bool,
    ) -> Vec<PathBuf> {
        let (standing, mut gone): (Vec<_>, Vec<_>) =
            files.into_iter().partition(|path| stands(path));
        self.files.paths.extend(standing);
        gone.retain(|path| self.matches(path, FileChangeType::DELETED));
        gone
    }
}

/// The record of a [`FileWatchers`], with the walk that refills it.
#[derive(Default)]
struct WatchedFiles {
    /// Ordered, so the files below a directory are one range.
    paths: BTreeSet<PathBuf>,
    /// A walk still out. Until it lands, the drain's changes wait in it and
    /// not in `paths`.
    walk: Option<FileWalk>,
}

impl WatchedFiles {
    /// Apply a file that arrived at `path` or a path that left the disk, or
    /// keep the change for the walk that is out.
    fn note(&mut self, path: &Path, arrived: bool) {
        if let Some(walk) = &mut self.walk {
            walk.changes.push((path.to_path_buf(), arrived));
        } else if arrived {
            self.paths.insert(path.to_path_buf());
        } else {
            self.paths.remove(path);
        }
    }

    /// Replace the record with what a walk read, with `changes` laid over it in
    /// order, and return the files below a departed directory that no event
    /// reported. The disk holds some of them when another directory took its
    /// place.
    ///
    /// A departed file comes from the walk or from the record it replaces. A
    /// walk that reads a directory after the directory left finds none of its
    /// files, and the record still holds them. A later change to the file takes
    /// it back out of the return. An arrival brings the file back, and its own
    /// departure went to the server as that event.
    fn settle(
        &mut self,
        mut walked: BTreeSet<PathBuf>,
        changes: &[(PathBuf, bool)],
    ) -> Vec<PathBuf> {
        let mut gone = BTreeSet::new();
        for (path, arrived) in changes {
            gone.remove(path);
            if *arrived {
                walked.insert(path.clone());
                continue;
            }
            walked.remove(path);
            self.paths.remove(path);
            gone.extend(take_below(&mut walked, path));
            gone.extend(take_below(&mut self.paths, path));
        }

        self.paths = walked;
        gone.into_iter().collect()
    }
}

/// A walk of the language-server root on the blocking pool.
struct FileWalk {
    _task: Task<()>,
    walked: Arc<Mutex<Option<WalkedTree>>>,
    /// Each path the drain saw arrive (`true`) or leave (`false`) since the
    /// walk started, in order.
    ///
    /// The walk reads each directory at some moment in that window, so its
    /// result does not show which of these came before that read.
    changes: Vec<(PathBuf, bool)>,
    /// Whether the record is of another tree that stood at the root.
    replaced: bool,
}

/// What a finished walk leaves for its landing.
struct WalkedTree {
    files: BTreeSet<PathBuf>,
    /// How a replaced tree differs from the record, as far as the server asked
    /// to hear of it. Empty for a tree that was not replaced.
    ///
    /// The job makes this and not the landing, because it tests each file
    /// against each glob. A server can register several globs per package.
    unheard: BTreeMap<PathBuf, FileChangeType>,
}

/// Compiles `registration` when it registers file watchers.
///
/// Returns `None` for a registration of any other method, and for options
/// that do not decode. A glob that does not compile, or a base that is not a
/// `file:` URI, is logged and skipped. The other watchers of the registration
/// stay in force.
pub fn compile(registration: &Registration) -> Option<WatchedFilesRegistration> {
    if registration.method != DidChangeWatchedFiles::METHOD {
        return None;
    }
    let options = DidChangeWatchedFilesRegistrationOptions::deserialize(
        registration.register_options.as_ref()?,
    )
    .ok()?;

    let watchers = options
        .watchers
        .into_iter()
        .filter_map(compile_watcher)
        .collect();
    Some(WatchedFilesRegistration {
        id: registration.id.clone(),
        watchers,
    })
}

fn compile_watcher(watcher: FileSystemWatcher) -> Option<CompiledWatcher> {
    let (pattern, base) = match watcher.glob_pattern {
        GlobPattern::String(pattern) => (pattern, None),
        GlobPattern::Relative(relative) => {
            let base_uri = match relative.base_uri {
                OneOf::Left(folder) => folder.uri,
                OneOf::Right(uri) => uri,
            };
            let Some(base) = util::lsp_uri_to_path(&base_uri) else {
                tracing::warn!(
                    target: "stoat::lsp",
                    base = base_uri.as_str(),
                    "file watcher base is not a file URI, skipping"
                );
                return None;
            };
            (relative.pattern, Some(base))
        },
    };

    let matcher = match Glob::new(&pattern) {
        Ok(glob) => glob.compile_matcher(),
        Err(err) => {
            tracing::warn!(
                target: "stoat::lsp",
                glob = %pattern,
                %err,
                "invalid file watcher glob, skipping"
            );
            return None;
        },
    };
    Some(CompiledWatcher {
        matcher,
        base,
        kind: watcher.kind.unwrap_or(WatchKind::all()),
    })
}

/// The [`WatchKind`] flag a watcher sets to hear about `change`.
fn watch_kind(change: FileChangeType) -> WatchKind {
    match change {
        FileChangeType::CREATED => WatchKind::Create,
        FileChangeType::CHANGED => WatchKind::Change,
        _ => WatchKind::Delete,
    }
}

/// Remove the paths strictly below `dir` from `paths`, and return them.
fn take_below(paths: &mut BTreeSet<PathBuf>, dir: &Path) -> Vec<PathBuf> {
    let below: Vec<PathBuf> = paths
        .range::<Path, _>((Bound::Excluded(dir), Bound::Unbounded))
        .take_while(|path| path.starts_with(dir))
        .cloned()
        .collect();
    for path in &below {
        paths.remove(path);
    }
    below
}

/// How the tree at `root` differs from the one on record, with the files that a
/// walk read there in `walked`.
///
/// A file on both sides counts as changed, since the record holds no text.
///
/// Two kinds of recorded files are not in `walked`, although they did not leave.
/// The walk reads nothing below another root, and it passes by a link to a file,
/// which only an event records. This adds them, for the record to keep them.
fn compare(
    recorded: &BTreeSet<PathBuf>,
    walked: &mut BTreeSet<PathBuf>,
    root: &Path,
    stands: impl Fn(&Path) -> bool,
) -> BTreeMap<PathBuf, FileChangeType> {
    let (kept, left): (Vec<_>, Vec<_>) = recorded
        .difference(walked)
        .cloned()
        .partition(|path| !path.starts_with(root) || stands(path));
    walked.extend(kept);

    let created = walked
        .difference(recorded)
        .map(|path| (path.clone(), FileChangeType::CREATED));
    let changed = walked
        .intersection(recorded)
        .filter(|path| path.starts_with(root))
        .map(|path| (path.clone(), FileChangeType::CHANGED));
    let left = left.into_iter().map(|path| (path, FileChangeType::DELETED));
    created.chain(changed).chain(left).collect()
}

/// The files that `keep` accepts, directly in each directory that the
/// workspace walk keeps below `root`.
///
/// Reads directories and not a walk of files, because the editor watches
/// exactly those directories. A file that only a per-file ignore rule drops
/// still raises events there, so it belongs in the record too.
fn list_watched_files(
    fs: &dyn FsHost,
    root: &Path,
    keep: impl Fn(&Path) -> bool,
) -> BTreeSet<PathBuf> {
    let mut files = BTreeSet::new();
    for dir in fs.walk_workspace_dirs(root) {
        let Ok(entries) = fs.list_dir(&dir) else {
            continue;
        };
        files.extend(
            entries
                .into_iter()
                .filter(|entry| !entry.is_dir && !entry.is_symlink)
                .map(|entry| dir.join(entry.name.as_str()))
                .filter(|path| keep(path)),
        );
    }
    files
}
