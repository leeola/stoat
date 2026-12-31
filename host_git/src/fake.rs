mod rebase;

use crate::{
    BackendSnafu, BlameCommit, BlameRun, ChangeLineStats, ChangedFile, CherryPickOutcome,
    CommitFileChange, CommitFileChangeKind, CommitInfo, ConflictedFile, DeletedBy, FileBlame,
    FileChange, FileKind, GitApplyError, GitHost, GitRepo, HunkTallies, MergeOutcome, MergeState,
    RebaseError, RebaseTodo, RewriteResult, StagedKind,
};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet},
    mem,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use stoat_host::FakeFs;
use stoat_language::structural_diff;
use stoat_text::LineEnding;

/// The reason libgit2 gives when a commit meets an index that still holds an
/// unmerged file, which the fake's commit gives too.
const UNMERGED_INDEX: &str = "cannot create a tree from a not fully merged index.";

/// In-memory [`GitHost`] for tests.
///
/// Populate with repos via [`FakeGit::add_repo`]; each call returns a
/// [`FakeRepoBuilder`] with a chainable `push_*` API. When a [`FakeFs`]
/// reference is supplied to the builder, the builder also writes
/// working-tree content into it so the application code (which reads via
/// `FsHost`) sees consistent state.
pub struct FakeGit {
    state: Mutex<FakeGitState>,
    discover_calls: AtomicUsize,
}

struct FakeGitState {
    repos: HashMap<PathBuf, Arc<FakeGitRepo>>,
    /// Descendant-path to workdir. Populated when a repo is registered so
    /// `discover` can walk up from any child path the way
    /// `git2::Repository::discover` would. Most-specific prefix wins.
    discover_index: Vec<(PathBuf, PathBuf)>,
}

impl Default for FakeGit {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeGit {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(FakeGitState {
                repos: HashMap::new(),
                discover_index: Vec::new(),
            }),
            discover_calls: AtomicUsize::new(0),
        }
    }

    /// Register a repository rooted at `workdir`. Returns a builder for
    /// populating HEAD contents and changed-file entries. Calling this
    /// again with the same workdir returns a builder that appends to the
    /// existing state.
    pub fn add_repo(&self, workdir: impl Into<PathBuf>) -> FakeRepoBuilder<'_> {
        let workdir = workdir.into();
        {
            let mut state = self.state.lock().expect("FakeGit lock poisoned");
            state.repos.entry(workdir.clone()).or_insert_with(|| {
                Arc::new(FakeGitRepo {
                    workdir: workdir.clone(),
                    state: Mutex::new(FakeRepoState::default()),
                    tally_calls: AtomicUsize::new(0),
                    rename_source_calls: AtomicUsize::new(0),
                })
            });
            if !state
                .discover_index
                .iter()
                .any(|(start, _)| start == &workdir)
            {
                state
                    .discover_index
                    .push((workdir.clone(), workdir.clone()));
            }
        }
        FakeRepoBuilder {
            host: self,
            workdir,
            fs: None,
        }
    }

    /// Take the repository at `workdir` away, as the deletion of its `.git` does.
    ///
    /// A look below `workdir` finds the repository around it from then on, or
    /// none. A handle opened before keeps its contents.
    pub fn remove_repo(&self, workdir: impl AsRef<Path>) {
        let workdir = workdir.as_ref();
        let mut state = self.state.lock().expect("FakeGit lock poisoned");
        state.repos.remove(workdir);
        state.discover_index.retain(|(_, found)| found != workdir);
    }

    /// Read the full (possibly multi-line) commit message for `sha`
    /// in `workdir`, or `None` if the repo or commit is unknown. Used
    /// by tests that need to verify the complete body, not just the
    /// first-line summary returned by `log_commits`.
    pub fn commit_message(&self, workdir: &Path, sha: &str) -> Option<String> {
        let state = self.state.lock().expect("FakeGit lock poisoned");
        let repo = state.repos.get(workdir)?;
        let repo_state = repo.state.lock().expect("FakeGit lock poisoned");
        repo_state.commits.get(sha).map(|c| c.message.clone())
    }

    /// Snapshot the rebase plans executed against `workdir`, in call
    /// order. Each entry captures the onto sha, the exact todo list,
    /// and the new HEAD sha minted by the fake.
    pub fn applied_rebases(&self, workdir: &Path) -> Vec<RecordedRebase> {
        let state = self.state.lock().expect("FakeGit lock poisoned");
        state
            .repos
            .get(workdir)
            .map(|repo| {
                repo.state
                    .lock()
                    .expect("FakeGit lock poisoned")
                    .applied_rebases
                    .clone()
            })
            .unwrap_or_default()
    }

    /// Snapshot the amend-head calls against `workdir`, in call order.
    pub fn amend_history(&self, workdir: &Path) -> Vec<RecordedAmend> {
        let state = self.state.lock().expect("FakeGit lock poisoned");
        state
            .repos
            .get(workdir)
            .map(|repo| {
                repo.state
                    .lock()
                    .expect("FakeGit lock poisoned")
                    .amend_history
                    .clone()
            })
            .unwrap_or_default()
    }

    /// Snapshot the patches applied to a repo via `apply_to_index`. Useful
    /// for asserting the review-apply flow wrote the expected unified-diff
    /// patch. Empty when no patches have been applied or the repo is unknown.
    /// How many HEAD or index blobs have been read out of `workdir`'s repo.
    ///
    /// Each is a repo-mutex acquisition and a decompression against a real
    /// backend, so a caller that caches them shows up here as a flat count.
    pub fn blob_reads(&self, workdir: &Path) -> usize {
        let state = self.state.lock().expect("FakeGit lock poisoned");
        state
            .repos
            .get(workdir)
            .map(|repo| repo.state.lock().expect("FakeGit lock poisoned").blob_reads)
            .unwrap_or_default()
    }

    pub fn applied_patches(&self, workdir: &Path) -> Vec<String> {
        let state = self.state.lock().expect("FakeGit lock poisoned");
        state
            .repos
            .get(workdir)
            .map(|repo| {
                repo.state
                    .lock()
                    .expect("FakeGit lock poisoned")
                    .applied_patches
                    .clone()
            })
            .unwrap_or_default()
    }

    /// Snapshot the checkouts performed against `workdir`, in call order, each
    /// `detached:<sha>` or `ref:<name>`.
    ///
    /// Only successful calls appear, so an empty list is proof the working tree
    /// never moved. Empty when the repo is unknown.
    pub fn checkouts(&self, workdir: &Path) -> Vec<String> {
        let state = self.state.lock().expect("FakeGit lock poisoned");
        state
            .repos
            .get(workdir)
            .map(|repo| {
                repo.state
                    .lock()
                    .expect("FakeGit lock poisoned")
                    .checkouts
                    .clone()
            })
            .unwrap_or_default()
    }

    /// Snapshot the upstream of each branch [`GitRepo::checkout_tracking_branch`]
    /// created in `workdir`'s repo, keyed by the local branch. Empty when the
    /// repo is unknown.
    pub fn tracking(&self, workdir: &Path) -> BTreeMap<String, String> {
        let state = self.state.lock().expect("FakeGit lock poisoned");
        state
            .repos
            .get(workdir)
            .map(|repo| {
                repo.state
                    .lock()
                    .expect("FakeGit lock poisoned")
                    .tracking
                    .clone()
            })
            .unwrap_or_default()
    }

    /// Snapshot the branches merged into `workdir`'s repo through
    /// [`GitRepo::merge_branch`], in call order. A refused merge and an
    /// up-to-date one do not appear. Empty when the repo is unknown.
    pub fn merges(&self, workdir: &Path) -> Vec<String> {
        let state = self.state.lock().expect("FakeGit lock poisoned");
        state
            .repos
            .get(workdir)
            .map(|repo| {
                repo.state
                    .lock()
                    .expect("FakeGit lock poisoned")
                    .merges
                    .clone()
            })
            .unwrap_or_default()
    }

    /// Snapshot the absolute paths marked resolved via
    /// [`GitRepo::mark_resolved`] against `workdir`, in call order. Empty when
    /// none were marked or the repo is unknown.
    pub fn resolved_paths(&self, workdir: &Path) -> Vec<PathBuf> {
        let state = self.state.lock().expect("FakeGit lock poisoned");
        state
            .repos
            .get(workdir)
            .map(|repo| {
                repo.state
                    .lock()
                    .expect("FakeGit lock poisoned")
                    .resolved_paths
                    .clone()
            })
            .unwrap_or_default()
    }

    /// Snapshot applied patches grouped by the target path parsed out of
    /// their `+++ b/<rel>` header. Returns absolute paths by joining the
    /// relative target against `workdir`. Patches whose target cannot be
    /// parsed (or that target `/dev/null`) map to `workdir` itself.
    pub fn applied_patches_by_path(&self, workdir: &Path) -> Vec<(PathBuf, String)> {
        self.applied_patches(workdir)
            .into_iter()
            .map(|patch| {
                let rel = parse_patch_target(&patch);
                let abs = match rel {
                    Some(r) => workdir.join(r),
                    None => workdir.to_path_buf(),
                };
                (abs, patch)
            })
            .collect()
    }

    /// How many times [`GitHost::discover`] has run, against any path.
    ///
    /// The local backend opens a repository per call, so a test of a path
    /// that runs per frame or per landing counts it.
    pub fn discover_calls(&self) -> usize {
        self.discover_calls.load(Ordering::Relaxed)
    }

    /// How many repo-wide tallies have run against the repo at `workdir`.
    ///
    /// A tally is the most expensive read the trait offers, so a test that
    /// cares how often it runs counts it rather than timing it.
    pub fn tally_calls(&self, workdir: &Path) -> usize {
        let state = self.state.lock().expect("FakeGit lock poisoned");
        state
            .repos
            .get(workdir)
            .map_or(0, |repo| repo.tally_calls.load(Ordering::Relaxed))
    }

    /// How many rename lookups have run against the repo at `workdir`.
    pub fn rename_source_calls(&self, workdir: &Path) -> usize {
        let state = self.state.lock().expect("FakeGit lock poisoned");
        state
            .repos
            .get(workdir)
            .map_or(0, |repo| repo.rename_source_calls.load(Ordering::Relaxed))
    }
}

fn parse_patch_target(patch: &str) -> Option<PathBuf> {
    let mut buffer_target: Option<PathBuf> = None;
    let mut base_target: Option<PathBuf> = None;
    let mut buffer_is_dev_null = false;
    for line in patch.lines() {
        if let Some(rest) = line.strip_prefix("+++ b/") {
            buffer_target = Some(PathBuf::from(rest));
        } else if line == "+++ /dev/null" {
            buffer_is_dev_null = true;
        } else if let Some(rest) = line.strip_prefix("--- a/") {
            base_target = Some(PathBuf::from(rest));
        }
    }
    if buffer_is_dev_null {
        base_target
    } else {
        buffer_target.or(base_target)
    }
}

impl GitHost for FakeGit {
    fn discover(&self, path: &Path) -> Option<Arc<dyn GitRepo>> {
        self.discover_calls.fetch_add(1, Ordering::Relaxed);
        let state = self.state.lock().expect("FakeGit lock poisoned");
        let workdir = state
            .discover_index
            .iter()
            .filter(|(start, _)| path.starts_with(start))
            .max_by_key(|(start, _)| start.components().count())
            .map(|(_, wd)| wd.clone())?;
        state
            .repos
            .get(&workdir)
            .map(|arc| arc.clone() as Arc<dyn GitRepo>)
    }
}

/// Builder returned by [`FakeGit::add_repo`]. Method chaining style: each
/// `push_*` call returns `&mut Self` so a test can line up fixtures in a
/// single statement.
pub struct FakeRepoBuilder<'a> {
    host: &'a FakeGit,
    workdir: PathBuf,
    fs: Option<&'a FakeFs>,
}

impl<'a> FakeRepoBuilder<'a> {
    /// Attach a [`FakeFs`] to this builder. Subsequent calls that accept a
    /// working-tree content string will also write the file into this
    /// filesystem so `FsHost::read` sees the same content the application
    /// code expects.
    pub fn with_fs(mut self, fs: &'a FakeFs) -> Self {
        self.fs = Some(fs);
        self
    }

    /// Register `rel_path` as present in HEAD with the given content.
    /// Does not write to any attached [`FakeFs`]; use [`Self::unstaged_file`],
    /// [`Self::staged_file`], or [`Self::modified`] for working-tree state.
    pub fn head_file(&mut self, rel_path: impl AsRef<Path>, content: &str) -> &mut Self {
        self.mutate_repo(|state| {
            state
                .head_contents
                .insert(rel_path.as_ref().to_path_buf(), content.to_string());
        });
        self
    }

    /// Seed the index (staged) blob for a path, read by
    /// [`GitRepo::index_content`]. Combine with [`Self::head_file`] and
    /// [`Self::unstaged_file`] to model a half-staged file (HEAD, INDEX, and
    /// working text all distinct).
    pub fn index_file(&mut self, rel_path: impl AsRef<Path>, content: &str) -> &mut Self {
        self.mutate_repo(|state| {
            state
                .index_contents
                .insert(rel_path.as_ref().to_path_buf(), content.to_string());
        });
        self
    }

    /// Drop `rel_path`'s index entry, so [`GitRepo::index_content`] reports
    /// it absent instead of falling back to HEAD.
    ///
    /// Combined with [`Self::head_file`] this models a staged deletion: the
    /// file is in HEAD, `git rm` took it out of the index, and the working
    /// tree no longer holds it.
    pub fn remove_index_file(&mut self, rel_path: impl AsRef<Path>) -> &mut Self {
        self.mutate_repo(|state| {
            state
                .removed_index_entries
                .insert(rel_path.as_ref().to_path_buf());
        });
        self
    }

    /// Set how many hunks the registration for `rel_path` stands for, which is
    /// what [`GitRepo::hunk_tallies`] counts.
    ///
    /// A registration means one edit until this says otherwise, so a fixture
    /// written before hunks were counted reads the same. Silently does nothing
    /// for a path with no registration, since the builder's other methods are
    /// what create one.
    pub fn hunks(&mut self, rel_path: impl AsRef<Path>, count: usize) -> &mut Self {
        let abs = self.workdir.join(rel_path.as_ref());
        self.mutate_repo(|state| {
            if let Some(change) = state.changed.iter_mut().find(|c| c.file.path == abs) {
                change.hunks = count;
            }
        });
        self
    }

    /// Set how alike the move registered at `rel_path` is to the file it left,
    /// in percent, which [`GitRepo::hunk_tallies`] reports.
    ///
    /// A move reads 100 until this says otherwise. Silently does nothing for a
    /// path with no registration, as [`Self::hunks`] does.
    pub fn similarity(&mut self, rel_path: impl AsRef<Path>, percent: u8) -> &mut Self {
        let abs = self.workdir.join(rel_path.as_ref());
        self.mutate_repo(|state| {
            if let Some(change) = state.changed.iter_mut().find(|c| c.file.path == abs) {
                change.similarity = percent;
            }
        });
        self
    }

    /// Set the lines `rel_path` adds and deletes, as
    /// [`GitRepo::change_line_stats`] reports them.
    ///
    /// The path's registration counts none until this sets them. An untracked
    /// path takes `added` as the lines its content holds, since a file with no
    /// index entry has nothing to delete.
    ///
    /// Silently does nothing for a path that is neither registered nor
    /// untracked, since the builder's other methods are what create one.
    ///
    /// # Panics
    ///
    /// Panics when `deleted` is not zero for an untracked path.
    pub fn lines(&mut self, rel_path: impl AsRef<Path>, added: u32, deleted: u32) -> &mut Self {
        let abs = self.workdir.join(rel_path.as_ref());
        self.mutate_repo(|state| {
            if let Some(change) = state.changed.iter_mut().find(|c| c.file.path == abs) {
                change.lines = (added, deleted);
            } else if state.untracked.contains(&abs) {
                assert_eq!(deleted, 0, "an untracked file deletes no line");
                state.untracked_lines.insert(abs, added);
            }
        });
        self
    }

    /// Record `rel_path` as modified in the working tree. Writes `working`
    /// to the attached [`FakeFs`] at the absolute path if one was attached.
    pub fn unstaged_file(&mut self, rel_path: impl AsRef<Path>, working: &str) -> &mut Self {
        let rel = rel_path.as_ref().to_path_buf();
        let abs = self.workdir.join(&rel);
        self.mutate_repo(|state| {
            state.changed.retain(|c| c.file.path != abs);
            state.changed.push(FakeChange::new(ChangedFile {
                path: abs.clone(),
                staged: false,
                staged_kind: None,
                untracked: false,
                renamed_from: None,
            }));
        });
        if let Some(fs) = self.fs {
            fs.insert_file(&abs, working.as_bytes());
        }
        self
    }

    /// Record `rel_path` as staged in the index. Behaves like
    /// [`Self::unstaged_file`] but marks the entry staged.
    pub fn staged_file(&mut self, rel_path: impl AsRef<Path>, working: &str) -> &mut Self {
        let rel = rel_path.as_ref().to_path_buf();
        let abs = self.workdir.join(&rel);
        self.mutate_repo(|state| {
            state.changed.retain(|c| c.file.path != abs);
            state.changed.push(FakeChange::new(ChangedFile {
                path: abs.clone(),
                staged: true,
                staged_kind: None,
                untracked: false,
                renamed_from: None,
            }));
        });
        if let Some(fs) = self.fs {
            fs.insert_file(&abs, working.as_bytes());
        }
        self
    }

    /// Record `rel_path` as staged with more edits on top in the working tree,
    /// as git status lists a file under both staged and unstaged. Writes
    /// `working` to the attached [`FakeFs`] if one was attached.
    ///
    /// Git lists such a file once among the changed files, as staged, and
    /// counts lines for it on both sides. The unstaged side counts none here,
    /// and the staged side what [`Self::lines`] sets.
    pub fn staged_and_unstaged_file(
        &mut self,
        rel_path: impl AsRef<Path>,
        working: &str,
    ) -> &mut Self {
        let abs = self.workdir.join(rel_path.as_ref());
        self.staged_file(rel_path, working);
        self.mutate_repo(|state| {
            if let Some(change) = state.changed.iter_mut().find(|c| c.file.path == abs) {
                change.also_unstaged = true;
            }
        });
        self
    }

    /// Convenience: the common "modified file" case. Registers HEAD content
    /// plus an unstaged working-tree version in one call. The two contents
    /// must differ; equal contents indicate the caller meant
    /// [`Self::head_file`] and this panics to catch the mistake.
    pub fn modified(&mut self, rel_path: impl AsRef<Path>, head: &str, working: &str) -> &mut Self {
        assert_ne!(
            head, working,
            "FakeRepoBuilder::modified expects head != working; use head_file() for unchanged files"
        );
        let rel = rel_path.as_ref().to_path_buf();
        self.head_file(&rel, head);
        self.unstaged_file(&rel, working);
        self
    }

    /// Convenience: a newly added file with no HEAD blob.
    pub fn added(&mut self, rel_path: impl AsRef<Path>, working: &str) -> &mut Self {
        self.unstaged_file(rel_path, working);
        self
    }

    /// Record `rel_path` as deleted in the working tree: present in HEAD,
    /// absent from the filesystem. Mirrors `git status` reporting a deleted
    /// path. Does not write to any attached [`FakeFs`]; callers that
    /// previously seeded the file there should remove it themselves.
    pub fn deleted(&mut self, rel_path: impl AsRef<Path>, head: &str) -> &mut Self {
        let rel = rel_path.as_ref().to_path_buf();
        let abs = self.workdir.join(&rel);
        self.head_file(&rel, head);
        self.mutate_repo(|state| {
            state.changed.retain(|c| c.file.path != abs);
            state.changed.push(FakeChange {
                deleted: true,
                ..FakeChange::new(ChangedFile {
                    path: abs,
                    staged: false,
                    staged_kind: None,
                    untracked: false,
                    renamed_from: None,
                })
            });
        });
        self
    }

    /// Record `old_rel` as moved to `new_rel` with `content` unchanged, the way
    /// `git mv` leaves a staged rename.
    ///
    /// HEAD holds `content` under the old path only, and the one staged entry
    /// sits at the new path carrying the old one in `renamed_from`. Its hunk
    /// count is zero, because a pure move edits no line. To model a move that
    /// also edits, follow this with [`Self::hunks`] on the new path.
    pub fn renamed(
        &mut self,
        old_rel: impl AsRef<Path>,
        new_rel: impl AsRef<Path>,
        content: &str,
    ) -> &mut Self {
        let old_abs = self.workdir.join(old_rel.as_ref());
        let new_abs = self.workdir.join(new_rel.as_ref());
        self.head_file(old_rel.as_ref(), content);
        self.mutate_repo(|state| {
            state.changed.retain(|c| c.file.path != new_abs);
            state.changed.push(FakeChange {
                file: ChangedFile {
                    path: new_abs.clone(),
                    staged: true,
                    staged_kind: None,
                    untracked: false,
                    renamed_from: Some(old_abs),
                },
                hunks: 0,
                lines: (0, 0),
                similarity: 100,
                deleted: false,
                also_unstaged: false,
            });
        });
        if let Some(fs) = self.fs {
            fs.insert_file(&new_abs, content.as_bytes());
        }
        self
    }

    /// Clear every recorded working-tree change, so the repo reports a clean
    /// tree. Simulates the tree having been fully committed.
    pub fn clear_changes(&mut self) -> &mut Self {
        self.mutate_repo(|state| state.changed.clear());
        self
    }

    /// Seed `rel_path` as unmerged in the index with the given base, ours, and
    /// theirs blobs (each `None` for an absent stage). Read back via
    /// [`GitRepo::conflicted_paths`] and [`GitRepo::conflict_stages`].
    ///
    /// The path has no stage 0 entry, as in a real conflicted index, so
    /// [`GitRepo::index_content`] answers `None` for it until the conflict
    /// resolves.
    ///
    /// Does not write a working copy to any attached [`FakeFs`]. A conflict's
    /// marker-bearing working file is the caller's to seed when a test needs
    /// one.
    pub fn conflicted_file(
        &mut self,
        rel_path: impl AsRef<Path>,
        ancestor: Option<&str>,
        ours: Option<&str>,
        theirs: Option<&str>,
    ) -> &mut Self {
        let abs = self.workdir.join(rel_path.as_ref());
        self.mutate_repo(|state| {
            state.conflicts.retain(|f| f.path != abs);
            state.conflicts.push(ConflictedFile {
                path: abs.clone(),
                ancestor: ancestor.map(String::from),
                ours: ours.map(String::from),
                theirs: theirs.map(String::from),
            });
        });
        self
    }

    /// Mark `rel_path` as gitignored, so [`GitRepo::is_path_ignored`] reports
    /// its absolute path ignored. Models a `target/` build artifact.
    /// Record `rel_path` as an untracked working-tree file, so
    /// [`GitRepo::changed_files`] reports it but [`GitRepo::has_tracked_changes`]
    /// does not. Models a new file `git add` has not yet seen.
    pub fn untracked(&mut self, rel_path: impl AsRef<Path>) -> &mut Self {
        let abs = self.workdir.join(rel_path);
        self.mutate_repo(move |state| {
            state.untracked.insert(abs);
        });
        self
    }

    /// Record `rel_path` as an empty untracked file, and write it empty to the
    /// attached [`FakeFs`] if one was attached.
    ///
    /// [`GitRepo::hunk_tallies`] names the file among its changes and counts no
    /// hunk for it, as a real tally does for a file with no line. Unlike a path
    /// of [`Self::untracked`], no other read sees it.
    pub fn empty_untracked(&mut self, rel_path: impl AsRef<Path>) -> &mut Self {
        let abs = self.workdir.join(rel_path);
        self.mutate_repo(|state| {
            state.empty_untracked.insert(abs.clone());
        });
        if let Some(fs) = self.fs {
            fs.insert_file(&abs, b"");
        }
        self
    }

    pub fn ignored(&mut self, rel_path: impl AsRef<Path>) -> &mut Self {
        let abs = self.workdir.join(rel_path);
        self.mutate_repo(move |state| {
            state.ignored.insert(abs);
        });
        self
    }

    /// Report `own` as [`GitRepo::git_dir`] and `common` as
    /// [`GitRepo::common_dir`], as a linked worktree does. Both are the `.git`
    /// under the workdir otherwise.
    pub fn git_dirs(&mut self, own: impl Into<PathBuf>, common: impl Into<PathBuf>) -> &mut Self {
        let dirs = (own.into(), common.into());
        self.mutate_repo(|state| state.git_dirs = Some(dirs));
        self
    }

    /// Make the repository bare, so [`GitRepo::workdir`] reports none and its git
    /// files lie in the directory it was added at.
    pub fn bare(&mut self) -> &mut Self {
        self.mutate_repo(|state| state.bare = true);
        self.git_dirs(self.workdir.clone(), self.workdir.clone())
    }

    /// Seed a root (no-parent) commit identified by `sha` with the given
    /// tree. `files` is a slice of `(rel_path, content)` pairs; entries
    /// are stored as the commit's full tree snapshot.
    pub fn commit(&mut self, sha: &str, files: &[(&str, &str)]) -> &mut Self {
        self.commit_full(sha, None, None, None, files)
    }

    /// Seed a commit with a given first-parent. The parent sha does not
    /// need to exist at the time of this call; the lookup happens only
    /// when [`GitRepo::parent_sha`] or [`GitRepo::commit_tree`] is
    /// invoked.
    pub fn commit_with_parent(
        &mut self,
        sha: &str,
        parent: &str,
        files: &[(&str, &str)],
    ) -> &mut Self {
        self.commit_full(sha, Some(parent.to_string()), None, None, files)
    }

    /// Seed a commit with an explicit message. Writers for commit-list
    /// tests prefer this over [`Self::commit`] because the summary line
    /// shows up in the rendered UI.
    pub fn commit_with_message(
        &mut self,
        sha: &str,
        message: &str,
        files: &[(&str, &str)],
    ) -> &mut Self {
        self.commit_full(sha, None, None, Some(message.to_string()), files)
    }

    /// Seed a commit with both a parent and an explicit message.
    pub fn commit_with_parent_message(
        &mut self,
        sha: &str,
        parent: &str,
        message: &str,
        files: &[(&str, &str)],
    ) -> &mut Self {
        self.commit_full(
            sha,
            Some(parent.to_string()),
            None,
            Some(message.to_string()),
            files,
        )
    }

    /// Seed a merge of `second_parent` into the most recently seeded commit,
    /// which becomes the merge's first parent.
    ///
    /// Taking only the second parent mirrors `git merge <branch>`, which
    /// merges into wherever HEAD already is. Seed the branch being merged
    /// first, advance the mainline, then call this.
    pub fn merge_commit(
        &mut self,
        sha: &str,
        second_parent: &str,
        files: &[(&str, &str)],
    ) -> &mut Self {
        let first_parent = self.head_sha();
        self.commit_full(
            sha,
            first_parent,
            Some(second_parent.to_string()),
            None,
            files,
        )
    }

    fn commit_full(
        &mut self,
        sha: &str,
        parent: Option<String>,
        merge_parent: Option<String>,
        message: Option<String>,
        files: &[(&str, &str)],
    ) -> &mut Self {
        let tree: BTreeMap<PathBuf, String> = files
            .iter()
            .map(|(p, c)| (PathBuf::from(p), (*c).to_string()))
            .collect();
        let sha = sha.to_string();
        self.mutate_repo(|state| {
            let seq = state.commits.len() as i64;
            let commit = FakeCommit {
                parents: parent.into_iter().chain(merge_parent).collect(),
                tree,
                message: message.unwrap_or_else(|| format!("commit {sha}")),
                author_name: "fake".into(),
                author_email: "fake@example.invalid".into(),
                time: 1_700_000_000 + seq,
            };
            state.commits.insert(sha.clone(), commit);
            state.head = Some(sha);
        });
        self
    }

    /// Give the seeded commit `sha` the author `name` and the author time
    /// `time`, in unix epoch seconds.
    ///
    /// A seeded commit is otherwise authored by `fake`, one second after the
    /// commit seeded before it. The log lists the newest commit whose children
    /// it has already listed, so a time out of step with the seeding order
    /// reorders the log.
    ///
    /// # Panics
    ///
    /// Panics when no commit `sha` is seeded yet.
    pub fn authored(&mut self, sha: &str, name: &str, time: i64) -> &mut Self {
        self.mutate_repo(|state| {
            let commit = state
                .commits
                .get_mut(sha)
                .unwrap_or_else(|| panic!("authored: no seeded commit {sha}"));
            commit.author_name = name.to_string();
            commit.time = time;
        });
        self
    }

    /// Give the seeded commit `sha` the full message `message`, such as a merge
    /// that [`Self::merge_commit`] seeds with a placeholder message.
    ///
    /// # Panics
    ///
    /// Panics when no commit `sha` is seeded yet.
    pub fn set_message(&mut self, sha: &str, message: &str) -> &mut Self {
        self.mutate_repo(|state| {
            let commit = state
                .commits
                .get_mut(sha)
                .unwrap_or_else(|| panic!("set_message: no seeded commit {sha}"));
            commit.message = message.to_string();
        });
        self
    }

    /// Point HEAD at `sha` explicitly. Useful when a test seeds several
    /// independent branches; the last [`Self::commit_full`] invocation
    /// wins by default, which is the common case.
    pub fn set_head(&mut self, sha: &str) -> &mut Self {
        let sha = sha.to_string();
        self.mutate_repo(|state| state.head = Some(sha));
        self
    }

    /// Point local branch `name` at `sha`, as [`GitRepo::local_branches`] and
    /// [`GitRepo::resolve_rev`] report it. The commit need not exist yet.
    pub fn branch(&mut self, name: &str, sha: &str) -> &mut Self {
        let (name, sha) = (name.to_string(), sha.to_string());
        self.mutate_repo(|state| {
            state.branches.insert(name, sha);
        });
        self
    }

    /// Point remote-tracking branch `name`, such as `origin/main`, at `sha`, as
    /// [`GitRepo::remote_branches`] reports it.
    pub fn remote_branch(&mut self, name: &str, sha: &str) -> &mut Self {
        let (name, sha) = (name.to_string(), sha.to_string());
        self.mutate_repo(|state| {
            state.remotes.insert(name, sha);
        });
        self
    }

    /// Tag the commit `sha` as `name`, as [`GitRepo::tags`] reports it.
    pub fn tag(&mut self, name: &str, sha: &str) -> &mut Self {
        let (name, sha) = (name.to_string(), sha.to_string());
        self.mutate_repo(|state| {
            state.tags.insert(name, sha);
        });
        self
    }

    /// Attach HEAD to branch `name`, as [`GitRepo::head_branch`] reports it.
    /// Independent of [`Self::set_head`], so a test wanting both an attached
    /// branch and a matching head sha sets both.
    pub fn set_head_branch(&mut self, name: &str) -> &mut Self {
        let name = name.to_string();
        self.mutate_repo(|state| state.head_branch = Some(name));
        self
    }

    /// Give HEAD's branch the upstream `name`, which it is `ahead` of and
    /// `behind`, as [`GitRepo::upstream_name`] and
    /// [`GitRepo::upstream_divergence`] report it.
    ///
    /// [`GitRepo::divergence`] answers the same counts between `HEAD` and
    /// `name`, with no commit graph behind them.
    pub fn upstream(&mut self, name: &str, ahead: usize, behind: usize) -> &mut Self {
        let name = name.to_string();
        self.mutate_repo(|state| state.upstream = Some((name, ahead, behind)));
        self
    }

    /// Record that HEAD's branch was last pushed at `time`, in unix epoch
    /// seconds, as [`GitRepo::last_push_time`] reports it once
    /// [`Self::upstream`] seeds an upstream.
    pub fn last_push(&mut self, time: i64) -> &mut Self {
        self.mutate_repo(|state| state.last_push = Some(time));
        self
    }

    /// Set git config `key` to `value`, as [`GitRepo::config_string`] reports
    /// it.
    ///
    /// Keys match as written, where git matches the section and variable in
    /// any case, so a test seeds the spelling its caller reads.
    pub fn config(&mut self, key: &str, value: &str) -> &mut Self {
        let (key, value) = (key.to_string(), value.to_string());
        self.mutate_repo(|state| {
            state.config.insert(key, value);
        });
        self
    }

    /// Program the repo to return `Err(GitApplyError::Backend(message))`
    /// for every subsequent call to [`GitRepo::apply_to_index`] until
    /// [`Self::clear_apply_failure`] is called. The failing calls still
    /// record into `applied_patches` so tests can assert what was
    /// attempted.
    pub fn fail_apply_with(&mut self, message: &str) -> &mut Self {
        let msg = message.to_string();
        self.mutate_repo(|state| state.apply_error = Some(msg));
        self
    }

    /// Force the next [`GitRepo::rewrite_commit`] or
    /// [`GitRepo::run_rebase`] to surface a conflict at the given sha.
    /// The operation aborts atomically without mutating state.
    pub fn simulate_conflict_at(&mut self, sha: &str) -> &mut Self {
        let s = sha.to_string();
        self.mutate_repo(|state| state.conflict_at = Some(s));
        self
    }

    /// Clear any previously installed conflict simulation.
    pub fn clear_conflict_simulation(&mut self) -> &mut Self {
        self.mutate_repo(|state| state.conflict_at = None);
        self
    }

    /// Make [`GitRepo::rebase_in_progress`] report `in_progress`, simulating a
    /// repo paused mid-rebase (e.g. stopped at an `edit`/`break` step).
    pub fn set_rebase_in_progress(&mut self, in_progress: bool) -> &mut Self {
        self.mutate_repo(|state| state.rebase_in_progress = in_progress);
        self
    }

    /// Leave the repo mid-merge of the commit `sha`, the tip of `branch` when
    /// one is named, as [`GitRepo::merge_state`] reports it. The merge commit
    /// takes `message`.
    pub fn merge_in_progress(
        &mut self,
        sha: &str,
        branch: Option<&str>,
        message: &str,
    ) -> &mut Self {
        let head = (
            sha.to_string(),
            branch.map(String::from),
            message.to_string(),
        );
        self.mutate_repo(|state| state.merge_head = Some(head));
        self
    }

    /// Make the next [`GitRepo::merge_branch`] stop on a conflict in `rel_path`
    /// with the given base, ours, and theirs blobs (each `None` for an absent
    /// stage), as [`Self::conflicted_file`] seeds one. Each call adds a file.
    pub fn merge_conflict(
        &mut self,
        rel_path: impl AsRef<Path>,
        ancestor: Option<&str>,
        ours: Option<&str>,
        theirs: Option<&str>,
    ) -> &mut Self {
        let file = ConflictedFile {
            path: self.workdir.join(rel_path.as_ref()),
            ancestor: ancestor.map(String::from),
            ours: ours.map(String::from),
            theirs: theirs.map(String::from),
        };
        self.mutate_repo(|state| state.merge_conflicts.push(file));
        self
    }

    /// Remove any injected apply failure so subsequent
    /// [`GitRepo::apply_to_index`] calls succeed again.
    pub fn clear_apply_failure(&mut self) -> &mut Self {
        self.mutate_repo(|state| state.apply_error = None);
        self
    }

    /// The sha of the most recently seeded commit, which every `commit*`
    /// builder leaves as HEAD. `None` before any commit is seeded.
    fn head_sha(&self) -> Option<String> {
        let mut head = None;
        self.mutate_repo(|state| head = state.head.clone());
        head
    }

    fn mutate_repo<F: FnOnce(&mut FakeRepoState)>(&self, f: F) {
        let state = self
            .host
            .state
            .lock()
            .expect("FakeRepoBuilder lock poisoned");
        let repo = state
            .repos
            .get(&self.workdir)
            .expect("FakeRepoBuilder: repo must be registered");
        let mut inner = repo.state.lock().expect("FakeRepoBuilder lock poisoned");
        f(&mut inner);
    }
}

pub struct FakeGitRepo {
    workdir: PathBuf,
    state: Mutex<FakeRepoState>,
    /// How many times [`GitRepo::hunk_tallies`] has run against this repo.
    ///
    /// A repo-wide tally is the most expensive read the trait offers, so a test
    /// that cares how often it runs counts it here rather than timing it.
    tally_calls: AtomicUsize,
    /// How many times [`GitRepo::rename_source`] has run against this repo.
    ///
    /// Counted for the same reason as [`Self::tally_calls`]. The local backend
    /// answers it with a working-tree stat walk and two rename passes.
    rename_source_calls: AtomicUsize,
}

/// A changed-file registration and the hunks and lines it stands for.
///
/// The tallies count hunks, so a fixture meaning "two separated edits in one
/// file" has to say so through [`FakeRepoBuilder::hunks`]. Every registration
/// means one until then, which keeps a fixture written before hunks were
/// counted reading exactly as it did.
///
/// `lines` is the added and deleted line counts that
/// [`GitRepo::change_line_stats`] reports. A registration holds no text to
/// count, so it counts none until [`FakeRepoBuilder::lines`] sets them.
#[derive(Clone, Debug)]
struct FakeChange {
    file: ChangedFile,
    hunks: usize,
    lines: (u32, u32),
    /// How alike a move is to the file it left, in percent, which
    /// [`GitRepo::hunk_tallies`] reports. 100 until
    /// [`FakeRepoBuilder::similarity`] sets it.
    similarity: u8,
    /// Whether the registration takes the file out of the working tree, as
    /// [`FakeRepoBuilder::deleted`] records it.
    deleted: bool,
    /// Whether the working tree also differs from the index under a staged
    /// registration, as [`FakeRepoBuilder::staged_and_unstaged_file`] records
    /// it, so [`GitRepo::change_line_stats`] reports the file on the unstaged
    /// side too.
    also_unstaged: bool,
}

impl FakeChange {
    fn new(file: ChangedFile) -> FakeChange {
        FakeChange {
            file,
            hunks: 1,
            lines: (0, 0),
            similarity: 100,
            deleted: false,
            also_unstaged: false,
        }
    }
}

/// A stash, with the registrations, index texts, and untracked paths it took
/// from the working tree, so a pop puts back exactly what the save took.
struct FakeStash {
    sha: String,
    message: String,
    changed: Vec<FakeChange>,
    index_contents: HashMap<PathBuf, String>,
    /// The untracked paths and their line counts. Only a save that takes
    /// untracked files fills them.
    untracked: BTreeSet<PathBuf>,
    untracked_lines: HashMap<PathBuf, u32>,
    time: i64,
}

#[derive(Default)]
struct FakeRepoState {
    head_contents: HashMap<PathBuf, String>,
    /// Repo-relative path to its index (staged) blob text. Read by
    /// [`GitRepo::index_content`], which falls back to `head_contents` for
    /// paths absent here, so an unstaged file reads as its HEAD content.
    index_contents: HashMap<PathBuf, String>,
    /// Repo-relative paths with no index entry at all, seeded via
    /// [`FakeRepoBuilder::remove_index_file`]. Checked ahead of both maps, so
    /// these read as absent rather than falling back to HEAD. This is what a
    /// staged deletion looks like to [`GitRepo::index_content`].
    removed_index_entries: HashSet<PathBuf>,
    changed: Vec<FakeChange>,
    /// Absolute paths reported as untracked (working-tree new files), seeded via
    /// [`FakeRepoBuilder::untracked`]. Kept apart from `changed` so
    /// [`GitRepo::has_tracked_changes`] can exclude them while
    /// [`GitRepo::changed_files`] still reports them.
    untracked: BTreeSet<PathBuf>,
    /// Lines each untracked path holds, as [`FakeRepoBuilder::lines`] sets
    /// them. A path with no entry holds none, so a fixture that seeds an
    /// untracked path and never counts its lines reads as it always did.
    untracked_lines: HashMap<PathBuf, u32>,
    /// Absolute paths of empty untracked files, seeded via
    /// [`FakeRepoBuilder::empty_untracked`]. Kept apart from `untracked`,
    /// whose every path counts as one hunk, and read by
    /// [`GitRepo::hunk_tallies`] alone.
    empty_untracked: BTreeSet<PathBuf>,
    /// Absolute paths [`GitRepo::is_path_ignored`] reports as gitignored, seeded
    /// via [`FakeRepoBuilder::ignored`]. Empty by default.
    ignored: HashSet<PathBuf>,
    /// What [`GitRepo::git_dir`] and [`GitRepo::common_dir`] report, seeded via
    /// [`FakeRepoBuilder::git_dirs`]. `None` stands for the `.git` under the
    /// workdir.
    git_dirs: Option<(PathBuf, PathBuf)>,
    /// Whether the repository has no working tree, seeded via
    /// [`FakeRepoBuilder::bare`].
    bare: bool,
    /// What [`GitRepo::rebase_in_progress`] reports, seeded via
    /// [`FakeRepoBuilder::set_rebase_in_progress`]. False by default.
    rebase_in_progress: bool,
    /// The merge in progress as `(sha, branch, message)`, seeded via
    /// [`FakeRepoBuilder::merge_in_progress`] or left by a merge that
    /// conflicts. `None` outside a merge.
    merge_head: Option<(String, Option<String>, String)>,
    /// The files the next [`GitRepo::merge_branch`] leaves unmerged, seeded via
    /// [`FakeRepoBuilder::merge_conflict`]. Empty merges cleanly.
    merge_conflicts: Vec<ConflictedFile>,
    /// The branches merged through [`GitRepo::merge_branch`], in call order.
    /// Read via [`FakeGit::merges`].
    merges: Vec<String>,
    applied_patches: Vec<String>,
    /// How many times a HEAD or index blob has been read out of this repo.
    ///
    /// A real repo pays the repo mutex and a decompression per read, so a test
    /// asserting a caller caches its blobs needs to see the reads themselves,
    /// not just the answers.
    blob_reads: usize,
    /// When `Some`, the next [`GitRepo::apply_to_index`] call returns
    /// `Err(GitApplyError::Backend(_))` with this message. The failing
    /// patch is still pushed to `applied_patches`.
    apply_error: Option<String>,
    /// Commit objects keyed by opaque sha. Populated via
    /// [`FakeRepoBuilder::commit`] and friends.
    commits: HashMap<String, FakeCommit>,
    /// Trees by synthetic oid, so a tree named by
    /// [`GitRepo::tree_with_updates`] outlives the call that built it.
    ///
    /// A real backend writes the tree object and hands back its hash. The fake
    /// keeps its map model and hands back a key into this one, which is what
    /// lets a caller carry a tree it never has to materialize.
    trees: HashMap<String, BTreeMap<PathBuf, String>>,
    /// Number for the next tree this repo writes, so each gets its own oid.
    next_tree: usize,
    /// The tip of the simulated branch. Defaults to the last inserted
    /// commit, overridable via [`FakeRepoBuilder::set_head`].
    head: Option<String>,
    /// Local branch short name to tip sha, seeded via
    /// [`FakeRepoBuilder::branch`]. Ordered so [`GitRepo::local_branches`]
    /// reports the same sequence every run, which keeps tests asserting on the
    /// whole list rather than sorting it first.
    branches: BTreeMap<String, String>,
    /// Remote-tracking branch name to tip sha, seeded via
    /// [`FakeRepoBuilder::remote_branch`], ordered as `branches` is.
    remotes: BTreeMap<String, String>,
    /// Local branch name to the remote-tracking branch it tracks, for each
    /// branch [`GitRepo::checkout_tracking_branch`] created. Read via
    /// [`FakeGit::tracking`].
    tracking: BTreeMap<String, String>,
    /// Tag name to commit sha, seeded via [`FakeRepoBuilder::tag`], ordered as
    /// `branches` is.
    tags: BTreeMap<String, String>,
    /// The branch [`GitRepo::head_branch`] reports, seeded via
    /// [`FakeRepoBuilder::set_head_branch`]. `None` models a detached HEAD,
    /// which is the default because a seeded repo has no branch until a test
    /// asks for one.
    head_branch: Option<String>,
    /// The upstream's name and the `(ahead, behind)` counts against it, as set
    /// by [`FakeRepoBuilder::upstream`]. `None` models a branch with no
    /// upstream.
    upstream: Option<(String, usize, usize)>,
    /// The push time [`GitRepo::last_push_time`] reports while an upstream is
    /// seeded, set by [`FakeRepoBuilder::last_push`].
    last_push: Option<i64>,
    /// Git config key to value, as set by [`FakeRepoBuilder::config`].
    config: BTreeMap<String, String>,
    /// When set, rewrite/rebase calls that touch this sha return a
    /// conflict error without mutating state. Used by error-path tests.
    conflict_at: Option<String>,
    /// Counter used to mint synthetic shas for amend/rewrite/rebase.
    synth_counter: u64,
    /// Record of every rebase plan executed against this repo, oldest
    /// first. Tests assert on this to check plan correctness.
    applied_rebases: Vec<RecordedRebase>,
    /// Record of every amend_head invocation, in call order.
    amend_history: Vec<RecordedAmend>,
    /// Files seeded as unmerged, read by [`GitRepo::conflicted_paths`] and
    /// [`GitRepo::conflict_stages`]. Each carries an absolute path.
    conflicts: Vec<ConflictedFile>,
    /// Absolute paths passed to [`GitRepo::mark_resolved`], in call order, so
    /// tests can assert the git-add happened.
    resolved_paths: Vec<PathBuf>,
    /// Successful checkouts in call order, each `detached:<sha>` or
    /// `ref:<name>`. Read via [`FakeGit::checkouts`], which is how a walk test
    /// asserts which commits the working tree visited and in what order.
    checkouts: Vec<String>,
    /// Stashes, oldest first. [`GitRepo::stash_list`] reports them newest first.
    stashes: Vec<FakeStash>,
}

impl FakeRepoState {
    /// How the index changes the staged `file` against HEAD, under a working
    /// tree at `workdir`.
    ///
    /// A registration records a rename, and [`FakeRepoBuilder::remove_index_file`]
    /// records a staged deletion. Otherwise the path is modified when HEAD holds
    /// it, as a seeded blob or in the HEAD commit's tree, and added when not.
    fn staged_kind(&self, workdir: &Path, file: &ChangedFile) -> StagedKind {
        let rel = file.path.strip_prefix(workdir).unwrap_or(&file.path);
        if file.renamed_from.is_some() {
            StagedKind::Renamed
        } else if self.removed_index_entries.contains(rel) {
            StagedKind::Deleted
        } else if self.in_head(rel) {
            StagedKind::Modified
        } else {
            StagedKind::Added
        }
    }

    /// Whether HEAD holds the repo-relative `rel`, as a seeded blob or in the
    /// HEAD commit's tree.
    fn in_head(&self, rel: &Path) -> bool {
        self.head_contents.contains_key(rel)
            || self
                .head
                .as_ref()
                .and_then(|head| self.commits.get(head))
                .is_some_and(|commit| commit.tree.contains_key(rel))
    }

    /// How each registration and untracked path of a working tree at
    /// `workdir` stands against HEAD, as [`GitRepo::hunk_tallies`] names them.
    ///
    /// A registration is a move when it records the path it left, a deletion
    /// when [`FakeRepoBuilder::deleted`] made it, and modified when HEAD holds
    /// its path. Otherwise it is new when it is staged or the index holds its
    /// path, and untracked when not. A registration with no hunk keeps an entry
    /// only as a move, an untracked file, or a new file, as a real tally does.
    fn file_changes(&self, workdir: &Path) -> Vec<FileChange> {
        let relative = |path: &Path| path.strip_prefix(workdir).unwrap_or(path).to_path_buf();
        let registered = self.changed.iter().filter_map(|change| {
            let path = relative(&change.file.path);
            let kind = match &change.file.renamed_from {
                Some(from) => FileKind::Moved {
                    from: relative(from),
                    similarity: change.similarity,
                },
                None if change.deleted => FileKind::Deleted,
                None if self.in_head(&path) => FileKind::Modified,
                None if change.file.staged || self.index_contents.contains_key(&path) => {
                    FileKind::New
                },
                None => FileKind::Untracked,
            };
            let holds_no_line = matches!(
                kind,
                FileKind::Moved { .. } | FileKind::Untracked | FileKind::New
            );
            (holds_no_line || change.hunks > 0).then_some(FileChange {
                path,
                kind,
                unstaged: !change.file.staged,
            })
        });
        let untracked = self
            .untracked
            .iter()
            .chain(&self.empty_untracked)
            .map(|path| FileChange {
                path: relative(path),
                kind: FileKind::Untracked,
                unstaged: true,
            });

        let mut changes: Vec<FileChange> = registered.chain(untracked).collect();
        changes.sort_by(|a, b| a.path.cmp(&b.path));
        changes.dedup_by(|a, b| a.path == b.path);
        changes
    }

    /// Follow parent links from `start`, newest first, yielding at most `limit`
    /// commits. Stops early at a root commit or a sha with no seeded commit,
    /// which is how a test seeding a partial chain gets a bounded walk.
    ///
    /// A sha in `exclude` ends the walk before it is yielded, which is how a
    /// range walk stops at a branch's fork point.
    fn walk_first_parent(
        &self,
        start: String,
        exclude: &HashSet<String>,
        limit: usize,
    ) -> Vec<CommitInfo> {
        let mut cursor = start;
        let mut out: Vec<CommitInfo> = Vec::with_capacity(limit.min(4096));

        while out.len() < limit {
            if exclude.contains(&cursor) {
                break;
            }
            let Some(commit) = self.commits.get(&cursor) else {
                break;
            };
            out.push(commit_info(&cursor, commit));
            match commit.parents.first() {
                Some(p) => cursor = p.clone(),
                None => break,
            }
        }

        out
    }

    /// Walk every parent from `start`, newest first, yielding at most `limit`
    /// commits, each once however many paths reach it.
    ///
    /// A commit waits until every child of it in the walk is out, as the real
    /// backend's topological walk does. Among the commits free to go, the newest
    /// by seeded time goes first, which the builder stamps from the commit count
    /// and so tracks seeding order. Ties break on sha, since a synthesized
    /// commit's counter sometimes matches a seeded commit's time and the order
    /// still has to be the same on every run. Without the wait, such a tie lists
    /// a commit before the child that names it.
    fn walk_graph(&self, start: String, limit: usize) -> Vec<CommitInfo> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut pending = vec![start];

        while let Some(sha) = pending.pop() {
            let Some(commit) = self.commits.get(&sha) else {
                continue;
            };
            if !seen.insert(sha) {
                continue;
            }
            pending.extend(commit.parents.iter().cloned());
        }

        let mut children: HashMap<&str, usize> = seen.iter().map(|sha| (sha.as_str(), 0)).collect();
        for parent in seen.iter().flat_map(|sha| &self.commits[sha].parents) {
            if let Some(count) = children.get_mut(parent.as_str()) {
                *count += 1;
            }
        }
        let mut free: BinaryHeap<(i64, Reverse<&str>)> = children
            .iter()
            .filter(|&(_, &count)| count == 0)
            .map(|(&sha, _)| (self.commits[sha].time, Reverse(sha)))
            .collect();

        let mut reached = Vec::new();
        while reached.len() < limit
            && let Some((_, Reverse(sha))) = free.pop()
        {
            let commit = &self.commits[sha];
            reached.push(commit_info(sha, commit));
            for parent in &commit.parents {
                if let Some(count) = children.get_mut(parent.as_str()) {
                    *count -= 1;
                    if *count == 0 {
                        free.push((self.commits[parent].time, Reverse(parent.as_str())));
                    }
                }
            }
        }

        reached
    }

    /// `start` plus every commit reachable from it, which is the set a range
    /// walk has to skip to stay on one branch.
    ///
    /// Unseeded shas are collected too. They can never appear in a walk, so
    /// carrying them costs nothing and keeps the sweep total.
    fn ancestors_inclusive(&self, start: &str) -> HashSet<String> {
        let mut seen = HashSet::new();
        let mut pending = vec![start.to_string()];

        while let Some(sha) = pending.pop() {
            let Some(commit) = self.commits.get(&sha) else {
                seen.insert(sha);
                continue;
            };
            if !seen.insert(sha) {
                continue;
            }
            pending.extend(commit.parents.iter().cloned());
        }

        seen
    }

    /// `base` with the index's texts over it and its removed entries taken out,
    /// which is the tree a commit of the index records.
    fn tree_over_index(&self, mut base: BTreeMap<PathBuf, String>) -> BTreeMap<PathBuf, String> {
        base.extend(
            self.index_contents
                .iter()
                .map(|(path, text)| (path.clone(), text.clone())),
        );
        for path in &self.removed_index_entries {
            base.remove(path);
        }
        base
    }

    /// Move the index into HEAD, as a real commit leaves the two equal, so
    /// staged entries leave `changed` and the index texts become HEAD's.
    fn settle_index_into_head(&mut self) {
        self.changed.retain(|change| !change.file.staged);
        let index = mem::take(&mut self.index_contents);
        self.head_contents.extend(index);
        for path in mem::take(&mut self.removed_index_entries) {
            self.head_contents.remove(&path);
        }
    }

    /// The branch whose tip is `sha`, as [`MergeState::head_name`] reads it.
    ///
    /// Both maps iterate in name order, so the first match is the least name.
    fn branch_at(&self, sha: &str) -> Option<String> {
        let first_at = |branches: &BTreeMap<String, String>| {
            branches
                .iter()
                .find(|(_, tip)| *tip == sha)
                .map(|(name, _)| name.clone())
        };
        first_at(&self.branches).or_else(|| first_at(&self.remotes))
    }
}

/// The row a seeded commit reports through any of the log walks.
fn commit_info(sha: &str, commit: &FakeCommit) -> CommitInfo {
    CommitInfo {
        sha: sha.to_string(),
        short_sha: sha.chars().take(7).collect(),
        summary: commit.message.lines().next().unwrap_or("").to_string(),
        author_name: commit.author_name.clone(),
        author_email: commit.author_email.clone(),
        time: commit.time,
        parents: commit.parents.clone(),
    }
}

#[derive(Clone, Debug)]
pub struct RecordedRebase {
    pub onto: String,
    pub todo: Vec<RebaseTodo>,
    pub new_head: String,
}

#[derive(Clone, Debug)]
pub struct RecordedAmend {
    pub old_head: String,
    pub new_head: String,
}

#[derive(Clone)]
struct FakeCommit {
    /// Every parent, first parent first. More than one entry makes the commit
    /// a merge, and the first-parent walk still follows only the head of this
    /// list.
    parents: Vec<String>,
    tree: BTreeMap<PathBuf, String>,
    message: String,
    author_name: String,
    author_email: String,
    time: i64,
}

impl GitRepo for FakeGitRepo {
    fn workdir(&self) -> Option<PathBuf> {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        (!state.bare).then(|| self.workdir.clone())
    }

    fn git_dir(&self) -> PathBuf {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        match &state.git_dirs {
            Some((own, _)) => own.clone(),
            None => self.workdir.join(".git"),
        }
    }

    fn common_dir(&self) -> PathBuf {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        match &state.git_dirs {
            Some((_, common)) => common.clone(),
            None => self.workdir.join(".git"),
        }
    }

    fn is_path_ignored(&self, path: &Path) -> bool {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state.ignored.contains(path)
    }

    fn rebase_in_progress(&self) -> bool {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state.rebase_in_progress
    }

    fn merge_state(&self) -> Option<MergeState> {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        let (head_sha, head_name, message) = state.merge_head.clone()?;
        Some(MergeState {
            head_sha,
            head_name,
            message,
            conflicted: state.conflicts.len(),
        })
    }

    /// Merges over the seeded local and remote-tracking branches, with the
    /// refusals the trait states.
    ///
    /// The fake models no ancestry past equality. A branch whose tip is HEAD
    /// is up to date. A conflict seeded through
    /// [`FakeRepoBuilder::merge_conflict`] stops the merge on the seeded
    /// files. Any other branch merges into a commit whose tree lays the
    /// branch tip's files over HEAD's.
    ///
    /// A local branch wins over a remote-tracking branch of the same name, as
    /// git resolves the name. A stopped merge takes the branch at its head as
    /// its head name, as [`MergeState::head_name`] states.
    fn merge_branch(&self, name: &str) -> Result<MergeOutcome, GitApplyError> {
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        let refusal = if state.merge_head.is_some() {
            Some("a merge is in progress".to_string())
        } else if state.rebase_in_progress {
            Some("a rebase is in progress".to_string())
        } else if !state.changed.is_empty() {
            Some("working tree has changes".to_string())
        } else {
            None
        };
        if let Some(reason) = refusal {
            return BackendSnafu { reason }.fail();
        }
        let (tip, remote) = match (state.branches.get(name), state.remotes.get(name)) {
            (Some(tip), _) => (tip.clone(), false),
            (None, Some(tip)) => (tip.clone(), true),
            (None, None) => {
                return BackendSnafu {
                    reason: format!("no branch named {name}"),
                }
                .fail();
            },
        };
        if state.head.as_deref() == Some(tip.as_str()) {
            return Ok(MergeOutcome::UpToDate);
        }
        state.merges.push(name.to_string());

        let message = if remote {
            format!("Merge remote-tracking branch '{name}'")
        } else {
            format!("Merge branch '{name}'")
        };
        if !state.merge_conflicts.is_empty() {
            state.conflicts = mem::take(&mut state.merge_conflicts);
            let head_name = state.branch_at(&tip);
            state.merge_head = Some((tip, head_name, message));
            return Ok(MergeOutcome::Conflicts {
                files: state.conflicts.len(),
            });
        }

        let head = state.head.clone();
        let tree = {
            let mut tree = head
                .as_ref()
                .and_then(|sha| state.commits.get(sha))
                .map(|commit| commit.tree.clone())
                .unwrap_or_default();
            if let Some(theirs) = state.commits.get(&tip) {
                tree.extend(theirs.tree.clone());
            }
            tree
        };
        state.synth_counter += 1;
        let sha = format!("merge-{}-{}", &tip[..tip.len().min(6)], state.synth_counter);
        let commit = FakeCommit {
            parents: head.into_iter().chain([tip]).collect(),
            tree,
            message,
            author_name: "fake".into(),
            author_email: "fake@example.invalid".into(),
            time: 1_700_000_000 + state.synth_counter as i64,
        };
        state.commits.insert(sha.clone(), commit);
        state.head = Some(sha.clone());
        if let Some(branch) = state.head_branch.clone() {
            state.branches.insert(branch, sha.clone());
        }
        Ok(MergeOutcome::Merged { sha })
    }

    fn abort_merge(&self) -> Result<(), GitApplyError> {
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        if state.merge_head.take().is_none() {
            return BackendSnafu {
                reason: "no merge in progress",
            }
            .fail();
        }
        state.conflicts.clear();
        Ok(())
    }

    fn changed_files(&self) -> Vec<ChangedFile> {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        let mut staged: Vec<ChangedFile> = state
            .changed
            .iter()
            .filter(|c| c.file.staged)
            .map(|c| ChangedFile {
                staged_kind: Some(state.staged_kind(&self.workdir, &c.file)),
                ..c.file.clone()
            })
            .collect();
        let mut unstaged: Vec<ChangedFile> = state
            .changed
            .iter()
            .filter(|c| !c.file.staged)
            .map(|c| c.file.clone())
            .collect();
        unstaged.extend(state.untracked.iter().map(|path| ChangedFile {
            path: path.clone(),
            staged: false,
            staged_kind: None,
            untracked: true,
            renamed_from: None,
        }));
        staged.sort_by(|a, b| a.path.cmp(&b.path));
        unstaged.sort_by(|a, b| a.path.cmp(&b.path));
        staged.extend(unstaged);
        staged
    }

    /// Composes the two things this fake knows into what happened since the
    /// named commit: the paths its tree disagrees with, and the paths
    /// registered as uncommitted.
    ///
    /// The tree comparison catches what was committed on top of the base and
    /// what was dropped since. It reads the index blob where one is registered
    /// and the HEAD blob otherwise, which is what [`GitRepo::index_content`]
    /// answers and all this fake records for a committed file.
    ///
    /// The registrations catch the rest. A working-tree edit is seeded here as
    /// a registration rather than as text, so no comparison could find it, and
    /// it differs from the base whatever the commit held.
    fn changed_files_from(&self, base_sha: &str) -> Vec<ChangedFile> {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        let Some(commit) = state.commits.get(base_sha) else {
            return Vec::new();
        };

        let committed_text = |rel: &PathBuf| -> Option<&String> {
            match state.removed_index_entries.contains(rel) {
                true => None,
                false => state
                    .index_contents
                    .get(rel)
                    .or_else(|| state.head_contents.get(rel)),
            }
        };
        let paths: BTreeSet<&PathBuf> = commit
            .tree
            .keys()
            .chain(state.index_contents.keys())
            .chain(state.head_contents.keys())
            .collect();

        let mut files: Vec<ChangedFile> = paths
            .into_iter()
            .filter(|rel| {
                committed_text(rel).map(String::as_str) != commit.tree.get(*rel).map(String::as_str)
            })
            .map(|rel| ChangedFile {
                path: self.workdir.join(rel),
                staged: false,
                staged_kind: None,
                untracked: false,
                renamed_from: None,
            })
            .collect();
        files.extend(
            state
                .changed
                .iter()
                .map(|c| &c.file)
                .map(|file| ChangedFile {
                    staged: false,
                    staged_kind: None,
                    ..file.clone()
                }),
        );
        files.extend(state.untracked.iter().map(|path| ChangedFile {
            path: path.clone(),
            staged: false,
            staged_kind: None,
            untracked: true,
            renamed_from: None,
        }));
        files.sort_by(|a, b| a.path.cmp(&b.path));
        files.dedup_by(|a, b| a.path == b.path);
        files
    }

    /// Counted off the same `changed` and `untracked` registrations
    /// [`Self::changed_files`] reports, so the two never disagree. A
    /// registration carries one side and a hunk count, one by default, so no
    /// fake file counts in both and every fixture reads as one edit until it
    /// says otherwise.
    ///
    /// The changes also name each path of
    /// [`FakeRepoBuilder::empty_untracked`], which no other read sees.
    fn hunk_tallies(&self) -> HunkTallies {
        self.tally_calls.fetch_add(1, Ordering::Relaxed);
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        let side = |staged: bool| {
            state
                .changed
                .iter()
                .filter(|c| c.file.staged == staged)
                .map(|c| c.hunks)
                .sum::<usize>()
        };

        // The trait reports these repo-relative while the fake registers
        // absolute paths, so the workdir prefix comes off here.
        let relative = |path: &Path| {
            path.strip_prefix(&self.workdir)
                .unwrap_or(path)
                .to_path_buf()
        };
        let mut per_file: BTreeMap<PathBuf, usize> = BTreeMap::new();
        let mut unstaged_per_file: BTreeMap<PathBuf, usize> = BTreeMap::new();
        for change in &state.changed {
            *per_file.entry(relative(&change.file.path)).or_default() += change.hunks;
            if !change.file.staged {
                *unstaged_per_file
                    .entry(relative(&change.file.path))
                    .or_default() += change.hunks;
            }
        }
        for path in &state.untracked {
            *per_file.entry(relative(path)).or_default() += 1;
            *unstaged_per_file.entry(relative(path)).or_default() += 1;
        }

        let mut untracked: Vec<PathBuf> =
            state.untracked.iter().map(|path| relative(path)).collect();
        untracked.sort();
        let mut conflicted: Vec<PathBuf> = state
            .conflicts
            .iter()
            .map(|file| relative(&file.path))
            .collect();
        conflicted.sort();
        let mut deleted_in_conflict: Vec<(PathBuf, DeletedBy)> = state
            .conflicts
            .iter()
            .filter_map(|file| {
                let side = DeletedBy::from_stages(file.ours.is_some(), file.theirs.is_some())?;
                Some((relative(&file.path), side))
            })
            .collect();
        deleted_in_conflict.sort_by(|(a, _), (b, _)| a.cmp(b));

        HunkTallies {
            staged: side(true),
            unstaged: side(false) + state.untracked.len(),
            per_file: per_file.into_iter().collect(),
            unstaged_per_file: unstaged_per_file.into_iter().collect(),
            untracked,
            conflicted,
            deleted_in_conflict,
            changes: state.file_changes(&self.workdir),
        }
    }

    fn has_tracked_changes(&self) -> bool {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        !state.changed.is_empty()
    }

    fn head_contents(&self, paths: &[&Path]) -> Vec<Option<String>> {
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state.blob_reads += paths.len();
        paths
            .iter()
            .map(|path| {
                let rel = path.strip_prefix(&self.workdir).ok()?;
                let text = state.head_contents.get(rel)?;
                Some(LineEnding::normalize(text).into_owned())
            })
            .collect()
    }

    fn content_at(&self, sha: &str, path: &Path) -> Option<String> {
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state.blob_reads += 1;
        let rel = path.strip_prefix(&self.workdir).ok()?;
        let text = state.commits.get(sha)?.tree.get(rel)?;
        Some(LineEnding::normalize(text).into_owned())
    }

    fn index_content(&self, path: &Path) -> Option<String> {
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state.blob_reads += 1;
        let rel = path.strip_prefix(&self.workdir).ok()?;
        if state.removed_index_entries.contains(rel) {
            return None;
        }
        // An unmerged path holds stages 1 to 3 and no stage 0 entry.
        if state.conflicts.iter().any(|conflict| conflict.path == path) {
            return None;
        }
        let text = state
            .index_contents
            .get(rel)
            .or_else(|| state.head_contents.get(rel))?;
        Some(LineEnding::normalize(text).into_owned())
    }

    fn rename_source(&self, path: &Path) -> Option<PathBuf> {
        self.rename_source_calls.fetch_add(1, Ordering::Relaxed);
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state
            .changed
            .iter()
            .find(|c| c.file.path == path)
            .and_then(|c| c.file.renamed_from.clone())
    }

    fn conflicted_paths(&self) -> Vec<PathBuf> {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state.conflicts.iter().map(|f| f.path.clone()).collect()
    }

    fn conflict_stages(&self, path: &Path) -> Option<ConflictedFile> {
        let target = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.workdir.join(path)
        };
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state.conflicts.iter().find(|f| f.path == target).cloned()
    }

    /// Stages the path within what the fake records, as `git add` does. A
    /// conflict leaves the conflicts, an unstaged registration turns staged,
    /// and an untracked path turns a staged addition with its lines.
    ///
    /// The fake holds no working text, so a registration seeded as a deletion
    /// stages as an edit.
    fn mark_resolved(&self, path: &Path) -> Result<(), GitApplyError> {
        let target = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.workdir.join(path)
        };
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state.conflicts.retain(|f| f.path != target);
        if state.untracked.remove(&target) {
            let added = state.untracked_lines.remove(&target).unwrap_or(0);
            let mut change = FakeChange::new(ChangedFile {
                path: target.clone(),
                staged: true,
                staged_kind: None,
                untracked: false,
                renamed_from: None,
            });
            change.lines = (added, 0);
            state.changed.push(change);
        } else if let Some(change) = state.changed.iter_mut().find(|c| c.file.path == target) {
            change.file.staged = true;
        }
        state.resolved_paths.push(target);
        Ok(())
    }

    fn apply_to_index(&self, patch: &str) -> Result<(), GitApplyError> {
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state.applied_patches.push(patch.to_string());
        match &state.apply_error {
            Some(msg) => BackendSnafu {
                reason: msg.clone(),
            }
            .fail(),
            None => Ok(()),
        }
    }

    /// Flips every tracked registration to staged, as a real stage moves each
    /// tracked file's working text into the index.
    ///
    /// The fake registers no working text, so the index texts stay as they
    /// were and only the staged flags move. Untracked paths stay untracked.
    /// The apply failure knob fails it as it fails [`GitRepo::commit_index`].
    fn stage_tracked(&self) -> Result<usize, GitApplyError> {
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        if let Some(reason) = &state.apply_error {
            return BackendSnafu {
                reason: reason.clone(),
            }
            .fail();
        }

        let mut staged = 0;
        for change in &mut state.changed {
            if !change.file.untracked && !change.file.staged {
                change.file.staged = true;
                staged += 1;
            }
        }
        Ok(staged)
    }

    fn commit_tree(&self, sha: &str) -> Option<BTreeMap<PathBuf, String>> {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state.commits.get(sha).map(|c| c.tree.clone())
    }

    fn tree_oid(&self, sha: &str) -> Option<String> {
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        let tree = state.commits.get(sha)?.tree.clone();
        let oid = format!("tree-of-{sha}");
        state.trees.insert(oid.clone(), tree);
        Some(oid)
    }

    fn tree_with_updates(
        &self,
        base_sha: &str,
        updates: &[(PathBuf, Option<String>)],
    ) -> Result<String, GitApplyError> {
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        let Some(commit) = state.commits.get(base_sha) else {
            return BackendSnafu {
                reason: format!("unknown commit {base_sha}"),
            }
            .fail();
        };

        let mut tree = commit.tree.clone();
        for (path, content) in updates {
            match content {
                Some(content) => tree.insert(path.clone(), content.clone()),
                None => tree.remove(path),
            };
        }

        state.next_tree += 1;
        let oid = format!("tree-{}", state.next_tree);
        state.trees.insert(oid.clone(), tree);
        Ok(oid)
    }

    fn parent_sha(&self, sha: &str) -> Option<String> {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state
            .commits
            .get(sha)
            .and_then(|c| c.parents.first().cloned())
    }

    fn parent_shas(&self, sha: &str) -> Vec<String> {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state
            .commits
            .get(sha)
            .map(|c| c.parents.clone())
            .unwrap_or_default()
    }

    fn log_commits(&self, after: Option<&str>, limit: usize) -> Vec<CommitInfo> {
        if limit == 0 {
            return Vec::new();
        }
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        let start = match after {
            Some(sha) => state
                .commits
                .get(sha)
                .and_then(|c| c.parents.first().cloned()),
            None => state.head.clone(),
        };
        let Some(cursor) = start else {
            return Vec::new();
        };
        state.walk_first_parent(cursor, &HashSet::new(), limit)
    }

    fn log_from(&self, start_sha: &str, limit: usize) -> Vec<CommitInfo> {
        if limit == 0 {
            return Vec::new();
        }
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state.walk_first_parent(start_sha.to_string(), &HashSet::new(), limit)
    }

    fn log_range(&self, tip_sha: &str, exclude_sha: &str, limit: usize) -> Vec<CommitInfo> {
        if limit == 0 {
            return Vec::new();
        }
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        if !state.commits.contains_key(tip_sha) || !state.commits.contains_key(exclude_sha) {
            return Vec::new();
        }
        let exclude = state.ancestors_inclusive(exclude_sha);

        state.walk_first_parent(tip_sha.to_string(), &exclude, limit)
    }

    fn log_graph(&self, start_sha: &str, limit: usize) -> Vec<CommitInfo> {
        if limit == 0 {
            return Vec::new();
        }
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");

        state.walk_graph(start_sha.to_string(), limit)
    }

    fn resolve_rev(&self, rev: &str) -> Option<String> {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        if state.commits.contains_key(rev) {
            return Some(rev.to_string());
        }

        // An ambiguous prefix resolves to nothing rather than picking a side,
        // matching git's own refusal to guess between candidates.
        let mut prefixed = state.commits.keys().filter(|sha| sha.starts_with(rev));
        if let (Some(sha), None) = (prefixed.next(), prefixed.next()) {
            return Some(sha.clone());
        }

        if let Some(tip) = state.branches.get(rev) {
            return Some(tip.clone());
        }
        if let Some(tip) = state.remotes.get(rev) {
            return Some(tip.clone());
        }
        if rev == "HEAD" {
            return state.head.clone();
        }
        None
    }

    fn merge_base(&self, a: &str, b: &str) -> Option<String> {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        if !state.commits.contains_key(a) || !state.commits.contains_key(b) {
            return None;
        }
        let reachable = state.ancestors_inclusive(b);

        // The walk lists newer commits first, so the first shared commit is the
        // one nearest both tips of a fork.
        state
            .walk_graph(a.to_string(), usize::MAX)
            .into_iter()
            .find(|commit| reachable.contains(&commit.sha))
            .map(|commit| commit.sha)
    }

    fn local_branches(&self) -> Vec<(String, String)> {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state
            .branches
            .iter()
            .map(|(name, sha)| (name.clone(), sha.clone()))
            .collect()
    }

    fn remote_branches(&self) -> Vec<(String, String)> {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state
            .remotes
            .iter()
            .map(|(name, sha)| (name.clone(), sha.clone()))
            .collect()
    }

    fn tags(&self) -> Vec<(String, String)> {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state
            .tags
            .iter()
            .map(|(name, sha)| (name.clone(), sha.clone()))
            .collect()
    }

    fn head_branch(&self) -> Option<String> {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state.head_branch.clone()
    }

    fn upstream_divergence(&self) -> Option<(usize, usize)> {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state
            .upstream
            .as_ref()
            .map(|(_, ahead, behind)| (*ahead, *behind))
    }

    fn upstream_name(&self) -> Option<String> {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state.upstream.as_ref().map(|(name, ..)| name.clone())
    }

    fn last_push_time(&self) -> Option<i64> {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state.upstream.as_ref().and(state.last_push)
    }

    /// The seeded upstream answers against `HEAD` with its seeded counts,
    /// which stand in for a graph the fake never holds. Any other pair walks
    /// the seeded commits, and both sides must resolve to one.
    fn divergence(&self, from: &str, to: &str) -> Option<(usize, usize)> {
        {
            let state = self.state.lock().expect("FakeGitRepo lock poisoned");
            if let Some((name, ahead, behind)) = &state.upstream {
                if from == "HEAD" && to == name {
                    return Some((*ahead, *behind));
                }
                if from == name && to == "HEAD" {
                    return Some((*behind, *ahead));
                }
            }
        }

        let from = self.resolve_rev(from)?;
        let to = self.resolve_rev(to)?;
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        if !state.commits.contains_key(&from) || !state.commits.contains_key(&to) {
            return None;
        }
        let from_reach = state.ancestors_inclusive(&from);
        let to_reach = state.ancestors_inclusive(&to);

        Some((
            from_reach.difference(&to_reach).count(),
            to_reach.difference(&from_reach).count(),
        ))
    }

    fn config_string(&self, key: &str) -> Option<String> {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state.config.get(key).cloned()
    }

    /// Reports each registration's seeded lines on its own side, and each
    /// untracked path's lines as unstaged additions.
    fn change_line_stats(&self) -> ChangeLineStats {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        let relative = |path: &Path| {
            path.strip_prefix(&self.workdir)
                .unwrap_or(path)
                .to_path_buf()
        };

        let mut stats = ChangeLineStats::default();
        for change in &state.changed {
            let (added, deleted) = change.lines;
            let side = if change.file.staged {
                &mut stats.staged
            } else {
                &mut stats.unstaged
            };
            side.push((relative(&change.file.path), added, deleted));
            if change.also_unstaged {
                stats.unstaged.push((relative(&change.file.path), 0, 0));
            }
        }
        for path in &state.untracked {
            let added = state.untracked_lines.get(path).copied().unwrap_or(0);
            stats.unstaged.push((relative(path), added, 0));
        }

        stats.staged.sort();
        stats.unstaged.sort();
        stats
    }

    /// Moves a staged registration to the working-tree side, as a reset leaves
    /// it. A path HEAD lacks turns untracked with its added lines, and a move
    /// splits into its untracked new path and a staged deletion of its source.
    ///
    /// The apply failure knob fails it as it fails [`GitRepo::stage_tracked`].
    fn unstage_path(&self, path: &Path) -> Result<(), GitApplyError> {
        let target = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.workdir.join(path)
        };
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        if let Some(reason) = &state.apply_error {
            return BackendSnafu {
                reason: reason.clone(),
            }
            .fail();
        }
        let Some(at) = state
            .changed
            .iter()
            .position(|c| c.file.path == target && c.file.staged)
        else {
            return Ok(());
        };

        let relative = |path: &Path| {
            path.strip_prefix(&self.workdir)
                .unwrap_or(path)
                .to_path_buf()
        };
        state.index_contents.remove(&relative(&target));
        let kind = state.staged_kind(&self.workdir, &state.changed[at].file);
        match kind {
            StagedKind::Modified => state.changed[at].file.staged = false,
            StagedKind::Deleted => {
                state.removed_index_entries.remove(&relative(&target));
                state.changed[at].file.staged = false;
            },
            StagedKind::Added | StagedKind::Renamed => {
                let change = state.changed.remove(at);
                if let Some(source) = change.file.renamed_from {
                    state.removed_index_entries.insert(relative(&source));
                    state.changed.push(FakeChange::new(ChangedFile {
                        path: source,
                        staged: true,
                        staged_kind: None,
                        untracked: false,
                        renamed_from: None,
                    }));
                }
                state.untracked_lines.insert(target.clone(), change.lines.0);
                state.untracked.insert(target);
            },
        }
        Ok(())
    }

    fn amend_head(&self, tree_oid: &str, message: Option<&str>) -> Result<String, GitApplyError> {
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        let Some(tree) = state.trees.get(tree_oid).cloned() else {
            return BackendSnafu {
                reason: format!("unknown tree oid: {tree_oid}"),
            }
            .fail();
        };
        let Some(head_sha) = state.head.clone() else {
            return BackendSnafu {
                reason: "HEAD has no commit",
            }
            .fail();
        };
        let Some(head_commit) = state.commits.get(&head_sha).cloned() else {
            return BackendSnafu {
                reason: "HEAD commit missing",
            }
            .fail();
        };
        state.synth_counter += 1;
        let new_sha = format!(
            "amended-{}-{}",
            &head_sha[..head_sha.len().min(6)],
            state.synth_counter
        );
        let new_msg = message
            .map(str::to_string)
            .unwrap_or(head_commit.message.clone());
        let new_commit = FakeCommit {
            parents: head_commit.parents.clone(),
            tree,
            message: new_msg,
            author_name: head_commit.author_name.clone(),
            author_email: head_commit.author_email.clone(),
            time: head_commit.time,
        };
        state.commits.insert(new_sha.clone(), new_commit);
        state.head = Some(new_sha.clone());
        // An amend writes the ref HEAD points at, so an attached branch moves
        // with it. A branch left behind reports a tip with the replaced commit
        // still on it, which reads as work stacked on top of HEAD.
        if let Some(branch) = state.head_branch.clone() {
            state.branches.insert(branch, new_sha.clone());
        }
        state.amend_history.push(RecordedAmend {
            old_head: head_sha,
            new_head: new_sha.clone(),
        });
        Ok(new_sha)
    }

    fn rewrite_commit(
        &self,
        sha: &str,
        tree: &BTreeMap<PathBuf, String>,
        message: Option<&str>,
        descendants: &[String],
    ) -> Result<RewriteResult, GitApplyError> {
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        rebase::rewrite_commit(&mut state, sha, tree, message, descendants)
    }

    fn run_rebase(&self, onto: &str, todo: &[RebaseTodo]) -> Result<String, RebaseError> {
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        rebase::run_rebase(&mut state, onto, todo)
    }

    fn cherry_pick_tree(
        &self,
        source_sha: &str,
        onto_sha: &str,
    ) -> Result<CherryPickOutcome, GitApplyError> {
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        rebase::cherry_pick_tree(&mut state, source_sha, onto_sha)
    }

    fn create_commit(
        &self,
        parent_sha: Option<&str>,
        tree_oid: &str,
        message: &str,
        author_name: &str,
        author_email: &str,
    ) -> Result<String, GitApplyError> {
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        if let Some(p) = parent_sha
            && !state.commits.contains_key(p)
        {
            return BackendSnafu {
                reason: format!("unknown parent sha: {p}"),
            }
            .fail();
        }
        let Some(tree) = state.trees.get(tree_oid).cloned() else {
            return BackendSnafu {
                reason: format!("unknown tree oid: {tree_oid}"),
            }
            .fail();
        };
        state.synth_counter += 1;
        let parent_frag = parent_sha.unwrap_or("root");
        let new_sha = format!(
            "commit-{}-{}",
            &parent_frag[..parent_frag.len().min(6)],
            state.synth_counter
        );
        let commit = FakeCommit {
            parents: parent_sha.map(str::to_string).into_iter().collect(),
            tree,
            message: message.to_string(),
            author_name: author_name.to_string(),
            author_email: author_email.to_string(),
            time: 1_700_000_000 + state.synth_counter as i64,
        };
        state.commits.insert(new_sha.clone(), commit);
        Ok(new_sha)
    }

    /// Commits the index over the head commit's tree, under the identity every
    /// seeded commit carries.
    ///
    /// A real commit leaves the index and HEAD equal, so staged entries leave
    /// `changed` and the index texts become HEAD's. The apply failure knob
    /// fails it as it fails [`GitRepo::apply_to_index`], which is how a test
    /// reaches the failure a real repository reports.
    ///
    /// During a merge the merge head is the second parent, an empty index
    /// still commits, and the commit ends the merge. A file still unmerged
    /// fails the commit with the reason a real index gives.
    fn commit_index(&self, message: &str) -> Result<String, GitApplyError> {
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        if let Some(reason) = &state.apply_error {
            return BackendSnafu {
                reason: reason.clone(),
            }
            .fail();
        }
        if !state.conflicts.is_empty() {
            return BackendSnafu {
                reason: UNMERGED_INDEX,
            }
            .fail();
        }
        let merge_head = state.merge_head.take().map(|(sha, _, _)| sha);
        let staged = state.changed.iter().any(|change| change.file.staged);
        if merge_head.is_none()
            && !staged
            && state.index_contents.is_empty()
            && state.removed_index_entries.is_empty()
        {
            return BackendSnafu {
                reason: "nothing staged",
            }
            .fail();
        }

        let head = state.head.clone();
        let tree = {
            let base = head
                .as_ref()
                .and_then(|sha| state.commits.get(sha))
                .map(|commit| commit.tree.clone())
                .unwrap_or_default();
            state.tree_over_index(base)
        };

        state.synth_counter += 1;
        let parent_frag = head.as_deref().unwrap_or("root");
        let new_sha = format!(
            "commit-{}-{}",
            &parent_frag[..parent_frag.len().min(6)],
            state.synth_counter
        );
        let commit = FakeCommit {
            parents: head.into_iter().chain(merge_head).collect(),
            tree,
            message: message.to_string(),
            author_name: "fake".into(),
            author_email: "fake@example.invalid".into(),
            time: 1_700_000_000 + state.synth_counter as i64,
        };
        state.commits.insert(new_sha.clone(), commit);
        state.head = Some(new_sha.clone());
        if let Some(branch) = state.head_branch.clone() {
            state.branches.insert(branch, new_sha.clone());
        }

        state.settle_index_into_head();
        Ok(new_sha)
    }

    fn commit_message(&self, sha: &str) -> Option<String> {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state.commits.get(sha).map(|commit| commit.message.clone())
    }

    /// Replaces the head commit with one over the index, keeping the head
    /// commit's parents, author, and time.
    ///
    /// The index settles into HEAD as it does after [`GitRepo::commit_index`],
    /// and the amend lands in `amend_history`, as one through
    /// [`GitRepo::amend_head`] does.
    fn amend_index(&self, message: &str) -> Result<String, GitApplyError> {
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        let head = state
            .head
            .clone()
            .and_then(|sha| state.commits.get(&sha).cloned().map(|commit| (sha, commit)));
        let Some((head_sha, head_commit)) = head else {
            return BackendSnafu {
                reason: "no commit to amend",
            }
            .fail();
        };

        state.synth_counter += 1;
        let new_sha = format!(
            "amended-{}-{}",
            &head_sha[..head_sha.len().min(6)],
            state.synth_counter
        );
        let commit = FakeCommit {
            parents: head_commit.parents,
            tree: state.tree_over_index(head_commit.tree),
            message: message.to_string(),
            author_name: head_commit.author_name,
            author_email: head_commit.author_email,
            time: head_commit.time,
        };
        state.commits.insert(new_sha.clone(), commit);
        state.head = Some(new_sha.clone());
        if let Some(branch) = state.head_branch.clone() {
            state.branches.insert(branch, new_sha.clone());
        }
        state.amend_history.push(RecordedAmend {
            old_head: head_sha,
            new_head: new_sha.clone(),
        });

        state.settle_index_into_head();
        Ok(new_sha)
    }

    /// Moves every registration and the index texts into a new stash, under the
    /// message libgit2 writes.
    ///
    /// That message is `On <branch>: <message>` for a given message, and `WIP
    /// on <branch>: <head6> <summary>` without one, with `(no branch)` for a
    /// detached HEAD. Untracked paths live in their own set, so every
    /// registration is tracked. The untracked paths and their line counts stay
    /// unless `untracked` is set. The apply failure knob fails it as it fails
    /// [`GitRepo::commit_index`].
    fn stash_save(&self, message: Option<&str>, untracked: bool) -> Result<String, GitApplyError> {
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        if let Some(reason) = &state.apply_error {
            return BackendSnafu {
                reason: reason.clone(),
            }
            .fail();
        }
        if state.changed.is_empty() && (!untracked || state.untracked.is_empty()) {
            return BackendSnafu {
                reason: "nothing to stash",
            }
            .fail();
        }

        let branch = state.head_branch.as_deref().unwrap_or("(no branch)");
        let message = match message {
            Some(message) => format!("On {branch}: {message}"),
            None => {
                let head = state.head.as_deref().unwrap_or("");
                let summary = state
                    .commits
                    .get(head)
                    .and_then(|commit| commit.message.lines().next())
                    .unwrap_or("");
                format!("WIP on {branch}: {} {summary}", &head[..head.len().min(6)])
            },
        };
        state.synth_counter += 1;
        let sha = format!("stash-{}", state.synth_counter);
        let mut stash = FakeStash {
            sha: sha.clone(),
            message,
            changed: mem::take(&mut state.changed),
            index_contents: mem::take(&mut state.index_contents),
            untracked: BTreeSet::new(),
            untracked_lines: HashMap::new(),
            time: 1_700_000_000 + state.synth_counter as i64,
        };
        if untracked {
            stash.untracked = mem::take(&mut state.untracked);
            stash.untracked_lines = mem::take(&mut state.untracked_lines);
        }
        state.stashes.push(stash);
        Ok(sha)
    }

    fn stash_list(&self) -> Vec<CommitInfo> {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        state
            .stashes
            .iter()
            .rev()
            .map(|stash| CommitInfo {
                sha: stash.sha.clone(),
                short_sha: stash.sha.chars().take(7).collect(),
                summary: stash.message.clone(),
                author_name: "fake".into(),
                author_email: "fake@example.invalid".into(),
                time: stash.time,
                parents: Vec::new(),
            })
            .collect()
    }

    /// Restores the stash's registrations, index texts, and untracked paths,
    /// and removes it.
    ///
    /// Each registration keeps its staged flag, so the staged changes return
    /// staged under either `index` value. The apply failure knob fails it as it
    /// fails [`GitRepo::commit_index`].
    fn stash_pop(&self, sha: &str, _index: bool) -> Result<(), GitApplyError> {
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        if let Some(reason) = &state.apply_error {
            return BackendSnafu {
                reason: reason.clone(),
            }
            .fail();
        }
        let Some(at) = state.stashes.iter().position(|stash| stash.sha == sha) else {
            return BackendSnafu {
                reason: "no such stash",
            }
            .fail();
        };
        let stash = state.stashes.remove(at);
        state.changed.extend(stash.changed);
        state.index_contents.extend(stash.index_contents);
        state.untracked.extend(stash.untracked);
        state.untracked_lines.extend(stash.untracked_lines);
        Ok(())
    }

    /// Records the checkout and moves head, without modelling libgit2's refusal
    /// to overwrite a dirty working tree.
    ///
    /// Seeded `changed` entries are ignored. The review walk guards on
    /// [`GitRepo::has_tracked_changes`] before it ever calls this, and a fake
    /// that refused too would leave that guard untestable in isolation.
    fn checkout_detached(&self, sha: &str) -> Result<(), GitApplyError> {
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        if !state.commits.contains_key(sha) {
            return BackendSnafu {
                reason: format!("unknown sha: {sha}"),
            }
            .fail();
        }

        state.checkouts.push(format!("detached:{sha}"));
        state.head = Some(sha.to_string());
        state.head_branch = None;
        Ok(())
    }

    fn checkout_ref(&self, name: &str) -> Result<(), GitApplyError> {
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        let Some(tip) = state.branches.get(name).cloned() else {
            return BackendSnafu {
                reason: format!("unknown branch: {name}"),
            }
            .fail();
        };

        state.checkouts.push(format!("ref:{name}"));
        state.head = Some(tip);
        state.head_branch = Some(name.to_string());
        Ok(())
    }

    fn checkout_tracking_branch(&self, name: &str, upstream: &str) -> Result<(), GitApplyError> {
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        let Some(tip) = state.remotes.get(upstream).cloned() else {
            return BackendSnafu {
                reason: format!("unknown branch: {upstream}"),
            }
            .fail();
        };
        if state.branches.contains_key(name) {
            return BackendSnafu {
                reason: format!("branch exists: {name}"),
            }
            .fail();
        }

        state.branches.insert(name.to_string(), tip.clone());
        state
            .tracking
            .insert(name.to_string(), upstream.to_string());
        state.checkouts.push(format!("ref:{name}"));
        state.head = Some(tip);
        state.head_branch = Some(name.to_string());
        Ok(())
    }

    fn set_branch_target(&self, name: &str, sha: &str) -> Result<(), GitApplyError> {
        let mut state = self.state.lock().expect("FakeGitRepo lock poisoned");
        if !state.commits.contains_key(sha) {
            return BackendSnafu {
                reason: format!("unknown sha: {sha}"),
            }
            .fail();
        }

        state.branches.insert(name.to_string(), sha.to_string());
        Ok(())
    }

    fn commit_first_path(&self, sha: &str) -> Option<PathBuf> {
        self.commit_file_changes(sha)
            .into_iter()
            .next()
            .map(|change| change.rel_path)
    }

    /// Follows first parents only. Seeded commits carry no zone, so every
    /// offset is 0.
    fn blame(&self, path: &Path, at: Option<&str>) -> Option<FileBlame> {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        let rel = path.strip_prefix(&self.workdir).unwrap_or(path);
        let start = at.or(state.head.as_deref())?;
        let text = state.commits.get(start)?.tree.get(rel)?;

        // Each line still to place, as its line in the blamed text and its
        // line in the version of the file at `cursor`.
        let mut pending: Vec<(u32, u32)> = (0..text.split_inclusive('\n').count() as u32)
            .map(|line| (line, line))
            .collect();
        let mut owners: Vec<(u32, &str, u32)> = Vec::with_capacity(pending.len());
        let mut cursor = start;
        while !pending.is_empty() {
            let commit = &state.commits[cursor];
            let parent = commit.parents.first().and_then(|sha| {
                let text = state.commits.get(sha)?.tree.get(rel)?;
                Some((sha.as_str(), text))
            });
            let Some((parent_sha, parent_text)) = parent else {
                owners.extend(
                    pending
                        .drain(..)
                        .map(|(blamed, line)| (blamed, cursor, line)),
                );
                break;
            };

            let origins = structural_diff::line_origins(parent_text, &commit.tree[rel]);
            let mut kept = Vec::with_capacity(pending.len());
            for (blamed, line) in pending {
                match origins[line as usize] {
                    Some(origin) => kept.push((blamed, origin)),
                    None => owners.push((blamed, cursor, line)),
                }
            }
            pending = kept;
            cursor = parent_sha;
        }
        owners.sort_unstable_by_key(|&(blamed, _, _)| blamed);

        let mut index: HashMap<&str, u32> = HashMap::new();
        let mut commits: Vec<BlameCommit> = Vec::new();
        let mut runs: Vec<BlameRun> = Vec::new();
        for (blamed, sha, commit_line) in owners {
            let commit = *index.entry(sha).or_insert_with(|| {
                commits.push(BlameCommit {
                    info: commit_info(sha, &state.commits[sha]),
                    utc_offset_minutes: 0,
                });
                commits.len() as u32 - 1
            });
            if let Some(run) = runs.last_mut()
                && run.commit == commit
                && run.commit_line + run.lines == commit_line
            {
                run.lines += 1;
                continue;
            }

            runs.push(BlameRun {
                start_line: blamed,
                lines: 1,
                commit,
                commit_line,
                commit_path: rel.to_path_buf(),
            });
        }
        Some(FileBlame { runs, commits })
    }

    fn commit_file_changes(&self, sha: &str) -> Vec<CommitFileChange> {
        let state = self.state.lock().expect("FakeGitRepo lock poisoned");
        let Some(commit) = state.commits.get(sha) else {
            return Vec::new();
        };
        let parent_tree = commit
            .parents
            .first()
            .and_then(|p| state.commits.get(p))
            .map(|p| p.tree.clone())
            .unwrap_or_default();
        let new_tree = &commit.tree;

        let mut paths: BTreeSet<PathBuf> = BTreeSet::new();
        for p in parent_tree.keys().chain(new_tree.keys()) {
            paths.insert(p.clone());
        }

        let mut out: Vec<CommitFileChange> = Vec::with_capacity(paths.len());
        for rel_path in paths {
            let base = parent_tree.get(&rel_path);
            let new = new_tree.get(&rel_path);
            let (kind, additions, deletions) = match (base, new) {
                (None, Some(n)) => {
                    let adds = n.lines().count() as u32;
                    (CommitFileChangeKind::Added, adds, 0)
                },
                (Some(b), None) => {
                    let dels = b.lines().count() as u32;
                    (CommitFileChangeKind::Deleted, 0, dels)
                },
                (Some(b), Some(n)) => {
                    if b == n {
                        continue;
                    }
                    let (adds, dels) = line_delta(b, n);
                    (CommitFileChangeKind::Modified, adds, dels)
                },
                (None, None) => continue,
            };
            out.push(CommitFileChange {
                rel_path,
                kind,
                additions,
                deletions,
            });
        }
        out
    }
}

/// Crude add/delete counts for the fake git host: the total distinct
/// lines on each side. Matches the shape of a unified diff well enough
/// for UI tests that only care about "something changed".
fn line_delta(base: &str, new: &str) -> (u32, u32) {
    let base_lines: BTreeSet<&str> = base.lines().collect();
    let new_lines: BTreeSet<&str> = new.lines().collect();
    let adds = new_lines.difference(&base_lines).count() as u32;
    let dels = base_lines.difference(&new_lines).count() as u32;
    (adds, dels)
}

#[cfg(test)]
mod tests {
    /// A fixture means one edit per registration until it says otherwise, so
    /// the tallies read the count rather than the number of files.
    #[test]
    fn registered_hunk_counts_are_what_the_tallies_report() {
        let git = FakeGit::new();
        git.add_repo("/repo")
            .modified("a.rs", "one\n", "ONE\n")
            .staged_file("b.rs", "two\n")
            .hunks("a.rs", 3)
            .untracked("c.rs");
        let repo = git.discover(Path::new("/repo")).expect("repo");

        let tallies = repo.hunk_tallies();
        assert_eq!(
            (tallies.staged, tallies.unstaged),
            (1, 4),
            "the three edits in a.rs and the untracked file are unstaged work",
        );
        assert_eq!(
            tallies.per_file,
            vec![
                (PathBuf::from("a.rs"), 3),
                (PathBuf::from("b.rs"), 1),
                (PathBuf::from("c.rs"), 1),
            ],
            "and each path carries its own count, repo-relative",
        );
        assert_eq!(
            tallies.unstaged_per_file,
            vec![(PathBuf::from("a.rs"), 3), (PathBuf::from("c.rs"), 1)],
            "and the unstaged list leaves the staged b.rs out",
        );
    }

    use super::*;

    fn workdir() -> PathBuf {
        PathBuf::from("/work")
    }

    #[test]
    fn empty_host_discovers_nothing() {
        let host = FakeGit::new();
        assert!(host.discover(Path::new("/anywhere")).is_none());
    }

    #[test]
    fn conflicted_file_round_trips_through_stages_and_resolution() {
        let host = FakeGit::new();
        let wd = workdir();
        host.add_repo(&wd)
            .conflicted_file("f.txt", Some("base"), Some("ours"), Some("theirs"));

        let repo = host.discover(&wd).expect("repo discovered");
        let f = wd.join("f.txt");
        assert_eq!(repo.conflicted_paths(), vec![f.clone()]);

        let stages = repo.conflict_stages(&f).expect("f.txt conflicted");
        assert_eq!(
            (
                stages.ancestor.as_deref(),
                stages.ours.as_deref(),
                stages.theirs.as_deref(),
            ),
            (Some("base"), Some("ours"), Some("theirs")),
        );

        repo.mark_resolved(&f).expect("mark resolved");
        assert!(repo.conflicted_paths().is_empty());
        assert_eq!(host.resolved_paths(&wd), vec![f]);
    }

    #[test]
    fn discover_from_workdir() {
        let host = FakeGit::new();
        host.add_repo(workdir());
        let repo = host.discover(&workdir()).expect("repo");
        assert_eq!(repo.workdir().as_deref(), Some(workdir().as_path()));
    }

    #[test]
    fn discover_from_nested_path() {
        let host = FakeGit::new();
        host.add_repo(workdir());
        let repo = host
            .discover(Path::new("/work/src/a.rs"))
            .expect("repo via nested path");
        assert_eq!(repo.workdir().as_deref(), Some(workdir().as_path()));
    }

    #[test]
    fn discover_prefers_most_specific_workdir() {
        let host = FakeGit::new();
        host.add_repo("/outer");
        host.add_repo("/outer/inner");
        let repo = host.discover(Path::new("/outer/inner/sub/a.rs")).unwrap();
        assert_eq!(repo.workdir().as_deref(), Some(Path::new("/outer/inner")));
    }

    #[test]
    fn rebase_in_progress_reflects_the_builder_flag() {
        let host = FakeGit::new();
        host.add_repo(workdir());
        assert!(!host.discover(&workdir()).unwrap().rebase_in_progress());

        let host = FakeGit::new();
        host.add_repo(workdir()).set_rebase_in_progress(true);
        assert!(host.discover(&workdir()).unwrap().rebase_in_progress());
    }

    /// A seeded merge reads back with its conflicts as the count, and the
    /// tallies list the conflicted files.
    #[test]
    fn merge_state_reads_the_seeded_merge() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .merge_in_progress("m1", Some("feature"), "Merge branch 'feature'")
            .conflicted_file("b.rs", Some("base"), Some("ours"), Some("theirs"))
            .conflicted_file("a.rs", None, Some("ours"), Some("theirs"));
        let repo = host.discover(&workdir()).unwrap();

        assert_eq!(
            (repo.merge_state(), repo.hunk_tallies().conflicted),
            (
                Some(MergeState {
                    head_sha: "m1".to_string(),
                    head_name: Some("feature".to_string()),
                    message: "Merge branch 'feature'".to_string(),
                    conflicted: 2,
                }),
                vec![PathBuf::from("a.rs"), PathBuf::from("b.rs")],
            ),
        );
    }

    /// A merge with seeded conflicts stops mid-merge on them and records the
    /// branch. A commit then fails on the unmerged file, and an abort clears
    /// the merge.
    #[test]
    fn a_conflicting_merge_stops_until_an_abort_clears_it() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[("a.rs", "base")])
            .commit_with_parent("t1", "c1", &[("a.rs", "theirs")])
            .branch("feature", "t1")
            .commit_with_parent("o1", "c1", &[("a.rs", "ours")])
            .branch("main", "o1")
            .set_head_branch("main")
            .merge_conflict("a.rs", Some("base"), Some("ours"), Some("theirs"));
        let repo = host.discover(&workdir()).unwrap();

        let merged = repo.merge_branch("feature");
        let state = repo.merge_state();
        let paths = repo.conflicted_paths();
        let commit = repo.commit_index("merge").map_err(|err| err.to_string());
        let aborted = repo.abort_merge();
        assert_eq!(
            (
                merged,
                state,
                paths,
                commit,
                aborted,
                repo.merge_state(),
                repo.conflicted_paths(),
                host.merges(&workdir()),
            ),
            (
                Ok(MergeOutcome::Conflicts { files: 1 }),
                Some(MergeState {
                    head_sha: "t1".to_string(),
                    head_name: Some("feature".to_string()),
                    message: "Merge branch 'feature'".to_string(),
                    conflicted: 1,
                }),
                vec![workdir().join("a.rs")],
                Err(format!("git backend failure: {UNMERGED_INDEX}")),
                Ok(()),
                None,
                Vec::<PathBuf>::new(),
                vec!["feature".to_string()],
            ),
        );
    }

    /// A clean merge commits over HEAD and the branch tip, with the tip's files
    /// laid over HEAD's, and moves HEAD's branch. A commit during a seeded
    /// merge takes the merge head as its second parent with nothing staged,
    /// and ends the merge.
    #[test]
    fn a_clean_merge_and_a_merge_commit_take_two_parents() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[("a.rs", "base")])
            .commit_with_parent("t1", "c1", &[("b.rs", "theirs")])
            .branch("feature", "t1")
            .commit_with_parent("o1", "c1", &[("a.rs", "ours")])
            .branch("main", "o1")
            .set_head_branch("main");
        let repo = host.discover(&workdir()).unwrap();
        let Ok(MergeOutcome::Merged { sha }) = repo.merge_branch("feature") else {
            panic!("a clean merge commits");
        };

        let seeded = FakeGit::new();
        seeded
            .add_repo(workdir())
            .commit("c1", &[("a.rs", "base")])
            .merge_in_progress("t9", None, "merge");
        let seeded_repo = seeded.discover(&workdir()).unwrap();
        let merge_commit = seeded_repo.commit_index("merge t9").unwrap();

        assert_eq!(
            (
                repo.parent_shas(&sha),
                repo.commit_tree(&sha),
                repo.resolve_rev("main"),
                seeded_repo.parent_shas(&merge_commit),
                seeded_repo.merge_state(),
            ),
            (
                vec!["o1".to_string(), "t1".to_string()],
                Some(BTreeMap::from([
                    (PathBuf::from("a.rs"), "ours".to_string()),
                    (PathBuf::from("b.rs"), "theirs".to_string()),
                ])),
                Some(sha.clone()),
                vec!["c1".to_string(), "t9".to_string()],
                None,
            ),
        );
    }

    /// What `merge_branch(name)` answers over a repo at `c1` with `feature` at
    /// `t1`, after `seed` prepares it.
    fn merge_answer(
        seed: impl FnOnce(&mut FakeRepoBuilder<'_>),
        name: &str,
    ) -> Result<MergeOutcome, String> {
        let host = FakeGit::new();
        let mut builder = host.add_repo(workdir());
        builder.commit("c1", &[]).branch("feature", "t1");
        seed(&mut builder);
        host.discover(&workdir())
            .unwrap()
            .merge_branch(name)
            .map_err(|err| err.to_string())
    }

    /// The fake refuses a merge as the trait states, and a branch whose tip is
    /// HEAD is up to date. A local branch at HEAD holds its name over a
    /// remote-tracking branch of the same name, so the merge is up to date.
    #[test]
    fn merge_branch_refusals_and_a_branch_at_head() {
        assert_eq!(
            [
                merge_answer(
                    |repo| {
                        repo.merge_in_progress("m1", None, "merge");
                    },
                    "feature",
                ),
                merge_answer(
                    |repo| {
                        repo.set_rebase_in_progress(true);
                    },
                    "feature",
                ),
                merge_answer(
                    |repo| {
                        repo.unstaged_file("a.rs", "edit");
                    },
                    "feature",
                ),
                merge_answer(|_| {}, "nope"),
                merge_answer(
                    |repo| {
                        repo.branch("here", "c1");
                    },
                    "here",
                ),
                merge_answer(
                    |repo| {
                        repo.branch("origin/topic", "c1")
                            .remote_branch("origin/topic", "t1");
                    },
                    "origin/topic",
                ),
            ],
            [
                Err("git backend failure: a merge is in progress".to_string()),
                Err("git backend failure: a rebase is in progress".to_string()),
                Err("git backend failure: working tree has changes".to_string()),
                Err("git backend failure: no branch named nope".to_string()),
                Ok(MergeOutcome::UpToDate),
                Ok(MergeOutcome::UpToDate),
            ],
        );
    }

    /// A remote-tracking branch merges under the message git writes for one,
    /// and the merges log records it.
    #[test]
    fn merge_branch_merges_a_remote_tracking_branch() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[("a.rs", "base")])
            .commit_with_parent("t1", "c1", &[("b.rs", "theirs")])
            .remote_branch("origin/topic", "t1")
            .commit_with_parent("o1", "c1", &[("a.rs", "ours")])
            .branch("main", "o1")
            .set_head_branch("main");
        let repo = host.discover(&workdir()).unwrap();

        let Ok(MergeOutcome::Merged { sha }) = repo.merge_branch("origin/topic") else {
            panic!("a remote-tracking branch merges");
        };
        assert_eq!(
            (
                repo.parent_shas(&sha),
                repo.commit_message(&sha),
                host.merges(&workdir()),
            ),
            (
                vec!["o1".to_string(), "t1".to_string()],
                Some("Merge remote-tracking branch 'origin/topic'".to_string()),
                vec!["origin/topic".to_string()],
            ),
        );
    }

    /// A conflicting merge of a remote-tracking branch takes the local branch
    /// at the remote's tip as its head name, and the remote-tracking branch
    /// when no local branch is there.
    #[test]
    fn a_conflicting_remote_merge_reads_the_branch_at_its_tip() {
        let head_name = |local: bool| {
            let host = FakeGit::new();
            let mut builder = host.add_repo(workdir());
            builder
                .commit("c1", &[])
                .remote_branch("origin/topic", "t1")
                .merge_conflict("a.rs", Some("base"), Some("ours"), Some("theirs"));
            if local {
                builder.branch("topic", "t1");
            }
            let repo = host.discover(&workdir()).unwrap();
            repo.merge_branch("origin/topic").unwrap();
            repo.merge_state().and_then(|merge| merge.head_name)
        };

        assert_eq!(
            [head_name(false), head_name(true)],
            [Some("origin/topic".to_string()), Some("topic".to_string())],
        );
    }

    #[test]
    fn head_and_modified_round_trip() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .head_file("a.rs", "v1")
            .unstaged_file("a.rs", "v2");
        let repo = host.discover(&workdir()).unwrap();
        assert_eq!(
            repo.head_content(&workdir().join("a.rs")).as_deref(),
            Some("v1")
        );
        let changed = repo.changed_files();
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].path, workdir().join("a.rs"));
        assert!(!changed[0].staged);
    }

    #[test]
    fn modified_helper_writes_head_and_working() {
        let host = FakeGit::new();
        host.add_repo(workdir()).modified("a.rs", "v1", "v2");
        let repo = host.discover(&workdir()).unwrap();
        assert_eq!(
            repo.head_content(&workdir().join("a.rs")).as_deref(),
            Some("v1")
        );
        assert_eq!(repo.changed_files().len(), 1);
    }

    #[test]
    fn with_fs_populates_working_tree() {
        use stoat_host::FsHost;

        let fs = FakeFs::new();
        let host = FakeGit::new();
        host.add_repo(workdir())
            .with_fs(&fs)
            .modified("a.rs", "v1", "v2")
            .modified("b.rs", "B1", "B2");

        let mut buf = Vec::new();
        fs.read(&workdir().join("a.rs"), &mut buf).unwrap();
        assert_eq!(buf, b"v2");
        buf.clear();
        fs.read(&workdir().join("b.rs"), &mut buf).unwrap();
        assert_eq!(buf, b"B2");
    }

    #[test]
    fn staged_and_unstaged_in_one_repo() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .head_file("a.rs", "v1")
            .staged_file("a.rs", "v2")
            .head_file("b.rs", "v1")
            .unstaged_file("b.rs", "v2");
        let repo = host.discover(&workdir()).unwrap();
        let changed = repo.changed_files();
        assert_eq!(changed.len(), 2);
        // Staged sorts first, matching LocalGit's ordering.
        assert!(changed[0].staged);
        assert!(changed[0].path.ends_with("a.rs"));
        assert!(!changed[1].staged);
        assert!(changed[1].path.ends_with("b.rs"));
    }

    /// Mirrors the shape `LocalGit` reports for a `git mv`, so a fixture built
    /// on the fake exercises the same one-entry list the real host produces.
    #[test]
    fn a_move_lists_one_staged_entry_carrying_the_old_path() {
        let host = FakeGit::new();
        host.add_repo(workdir()).renamed("old.rs", "new.rs", "v1");
        let repo = host.discover(&workdir()).unwrap();

        let changed = repo.changed_files();

        assert_eq!(
            changed.len(),
            1,
            "a move is one entry, not a delete plus an add"
        );
        assert!(changed[0].staged);
        assert_eq!(changed[0].path, workdir().join("new.rs"));
        assert_eq!(
            changed[0].renamed_from.as_deref(),
            Some(workdir().join("old.rs").as_path())
        );
    }

    /// A conflict whose ours stage is absent names ours as the side that
    /// deleted the file, and one whose theirs stage is absent names theirs. A
    /// conflict that both sides hold names no side, though it stays unmerged.
    #[test]
    fn a_conflict_with_an_absent_stage_names_the_side_that_deleted_it() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .conflicted_file("c.rs", Some("base\n"), Some("ours\n"), Some("theirs\n"))
            .conflicted_file("b.rs", Some("base\n"), Some("ours\n"), None)
            .conflicted_file("a.rs", Some("base\n"), None, Some("theirs\n"));
        let tallies = host.discover(&workdir()).unwrap().hunk_tallies();

        let path = PathBuf::from;
        assert_eq!(
            (tallies.conflicted, tallies.deleted_in_conflict),
            (
                vec![path("a.rs"), path("b.rs"), path("c.rs")],
                vec![
                    (path("a.rs"), DeletedBy::Ours),
                    (path("b.rs"), DeletedBy::Theirs)
                ],
            ),
        );
    }

    #[test]
    fn a_pure_move_owes_no_hunks() {
        let host = FakeGit::new();
        host.add_repo(workdir()).renamed("old.rs", "new.rs", "v1");
        let repo = host.discover(&workdir()).unwrap();

        assert_eq!(
            repo.hunk_tallies(),
            HunkTallies {
                per_file: vec![(PathBuf::from("new.rs"), 0)],
                changes: vec![FileChange {
                    path: PathBuf::from("new.rs"),
                    kind: FileKind::Moved {
                        from: PathBuf::from("old.rs"),
                        similarity: 100,
                    },
                    unstaged: false,
                }],
                ..Default::default()
            },
            "moving a file edits no line, and the move keeps its entry",
        );
    }

    /// The tally names how each registration stands against HEAD. A path HEAD
    /// holds is modified, a staged path HEAD lacks is new, and an unstaged one
    /// is untracked. A move names the path it left and its similarity, and an
    /// empty untracked file holds no hunk but keeps an entry.
    #[test]
    fn the_tally_names_each_registration_s_kind() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .modified("a.rs", "v1", "v2")
            .added("b.rs", "v1")
            .staged_file("c.rs", "v1")
            .deleted("d.rs", "v1")
            .renamed("old.rs", "e.rs", "v1")
            .similarity("e.rs", 94)
            .untracked("f.rs")
            .empty_untracked("g.rs");
        let tallies = host.discover(&workdir()).unwrap().hunk_tallies();

        let change = |path: &str, kind, unstaged| FileChange {
            path: PathBuf::from(path),
            kind,
            unstaged,
        };
        let moved = FileKind::Moved {
            from: PathBuf::from("old.rs"),
            similarity: 94,
        };
        assert_eq!(
            (tallies.changes, tallies.untracked),
            (
                vec![
                    change("a.rs", FileKind::Modified, true),
                    change("b.rs", FileKind::Untracked, true),
                    change("c.rs", FileKind::New, false),
                    change("d.rs", FileKind::Deleted, true),
                    change("e.rs", moved, false),
                    change("f.rs", FileKind::Untracked, true),
                    change("g.rs", FileKind::Untracked, true),
                ],
                vec![PathBuf::from("f.rs")],
            ),
        );
    }

    #[test]
    fn rename_source_answers_only_for_the_new_side_of_a_move() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .renamed("old.rs", "new.rs", "v1")
            .modified("kept.rs", "v1", "v2");
        let repo = host.discover(&workdir()).unwrap();

        assert_eq!(
            repo.rename_source(&workdir().join("new.rs")),
            Some(workdir().join("old.rs"))
        );
        assert_eq!(
            repo.rename_source(&workdir().join("kept.rs")),
            None,
            "an edit is not a move"
        );
        assert_eq!(
            repo.rename_source(&workdir().join("old.rs")),
            None,
            "the old path is gone, not moved"
        );
    }

    #[test]
    fn index_content_reads_index_then_falls_back_to_head() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .head_file("a.rs", "head")
            .index_file("a.rs", "staged")
            .head_file("b.rs", "only-head");
        let repo = host.discover(&workdir()).unwrap();
        assert_eq!(
            repo.index_content(&workdir().join("a.rs")).as_deref(),
            Some("staged"),
            "seeded index text wins over HEAD"
        );
        assert_eq!(
            repo.index_content(&workdir().join("b.rs")).as_deref(),
            Some("only-head"),
            "an unseeded index falls back to HEAD content"
        );
    }

    /// A conflicted path has no stage 0 entry, so it has no index content
    /// until the conflict resolves, and then it reads HEAD's text again.
    #[test]
    fn a_conflicted_path_has_no_index_content() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .head_file("f.txt", "head\n")
            .conflicted_file("f.txt", Some("base\n"), Some("ours\n"), Some("theirs\n"));
        let repo = host.discover(&workdir()).unwrap();
        let path = workdir().join("f.txt");

        let conflicted = repo.index_content(&path);
        repo.mark_resolved(&path).expect("resolves");
        assert_eq!(
            (conflicted, repo.index_content(&path).as_deref()),
            (None, Some("head\n")),
        );
    }

    /// The list against a commit is the paths whose text differs from it, not
    /// every path the repo knows. A file matching the commit has nothing to
    /// show a reader, and listing it would send `n` to a diff with no hunks.
    #[test]
    fn changed_files_from_lists_only_what_differs_from_the_commit() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .head_file("same.rs", "unchanged")
            .head_file("committed.rs", "after")
            .modified("edited.rs", "after", "working")
            .commit(
                "base0",
                &[
                    ("same.rs", "unchanged"),
                    ("committed.rs", "before"),
                    ("edited.rs", "before"),
                ],
            );
        let repo = host.discover(&workdir()).unwrap();

        assert_eq!(
            repo.changed_files_from("base0")
                .iter()
                .map(|f| f.path.strip_prefix(workdir()).unwrap().to_path_buf())
                .collect::<Vec<_>>(),
            [PathBuf::from("committed.rs"), PathBuf::from("edited.rs"),],
            "the file matching the commit is left out",
        );
    }

    /// A path the commit held and the repo no longer does differs from it as
    /// much as an edit does, and a reader walking the base's changes has to be
    /// able to reach the deletion.
    #[test]
    fn changed_files_from_lists_a_path_the_commit_had_and_the_tree_lost() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .head_file("kept.rs", "same")
            .commit("base0", &[("kept.rs", "same"), ("gone.rs", "was here")]);
        let repo = host.discover(&workdir()).unwrap();

        assert_eq!(
            repo.changed_files_from("base0")
                .iter()
                .map(|f| f.path.strip_prefix(workdir()).unwrap().to_path_buf())
                .collect::<Vec<_>>(),
            [PathBuf::from("gone.rs")],
        );
    }

    /// A base the fake never recorded yields nothing, the same refusal the real
    /// host makes: answering against some other base would be a wrong list
    /// rather than a missing one.
    #[test]
    fn changed_files_from_an_unknown_commit_is_empty() {
        let host = FakeGit::new();
        host.add_repo(workdir()).modified("a.rs", "head", "working");
        let repo = host.discover(&workdir()).unwrap();

        assert!(!repo.changed_files().is_empty(), "the tree is dirty");
        assert!(repo.changed_files_from("nosuch").is_empty());
    }

    /// Staged text is what a committed file currently is, and HEAD is only the
    /// fallback for one with nothing staged. Reading them the other way round
    /// would call a file changed on the strength of a HEAD blob the index has
    /// already superseded.
    #[test]
    fn changed_files_from_reads_the_staged_text_over_head() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .head_file("a.rs", "older")
            .index_file("a.rs", "matches the base")
            .commit("base0", &[("a.rs", "matches the base")]);
        let repo = host.discover(&workdir()).unwrap();

        assert!(
            repo.changed_files_from("base0").is_empty(),
            "the staged text is the base's, so nothing has happened since it",
        );
    }

    /// A working-tree edit over a file the base already held is invisible to
    /// the tree comparison: the committed text still matches. The registration
    /// is the only evidence it happened, and a real repo reading the file off
    /// disk would see it plainly, so this fake has to report it too.
    #[test]
    fn changed_files_from_lists_a_working_tree_edit_the_commit_matches() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .modified("a.rs", "committed", "edited on disk")
            .commit("base0", &[("a.rs", "committed")]);
        let repo = host.discover(&workdir()).unwrap();

        assert_eq!(
            repo.changed_files_from("base0")
                .iter()
                .map(|f| f.path.strip_prefix(workdir()).unwrap().to_path_buf())
                .collect::<Vec<_>>(),
            [PathBuf::from("a.rs")],
            "the edit counts even though the commit holds what HEAD holds",
        );
    }

    /// An untracked file counts as added, the inclusion rule the trait states
    /// and the one [`GitRepo::changed_files`] already follows, so the two lists
    /// differ by their base and by nothing else.
    #[test]
    fn changed_files_from_counts_an_untracked_file_as_added() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .head_file("a.rs", "same")
            .untracked("new.rs")
            .commit("base0", &[("a.rs", "same")]);
        let repo = host.discover(&workdir()).unwrap();

        assert_eq!(
            repo.changed_files_from("base0")
                .iter()
                .map(|f| (
                    f.path.strip_prefix(workdir()).unwrap().to_path_buf(),
                    f.untracked
                ))
                .collect::<Vec<_>>(),
            [(PathBuf::from("new.rs"), true)],
        );
    }

    #[test]
    fn added_file_has_no_head_content() {
        let host = FakeGit::new();
        host.add_repo(workdir()).added("new.rs", "body");
        let repo = host.discover(&workdir()).unwrap();
        assert!(repo.head_content(&workdir().join("new.rs")).is_none());
        let changed = repo.changed_files();
        assert_eq!(changed.len(), 1);
    }

    #[test]
    fn untracked_file_is_not_a_tracked_change() {
        let host = FakeGit::new();
        host.add_repo(workdir()).untracked("u.rs");
        let repo = host.discover(&workdir()).unwrap();
        assert!(!repo.has_tracked_changes());
        let changed = repo.changed_files();
        assert_eq!(changed.len(), 1, "untracked file still reported as changed");
        assert!(changed[0].path.ends_with("u.rs"));
        assert!(!changed[0].staged);
        assert!(changed[0].untracked, "untracked file carries the flag");
    }

    #[test]
    fn tracked_modification_is_a_tracked_change() {
        let host = FakeGit::new();
        host.add_repo(workdir()).modified("a.rs", "v1", "v2");
        let repo = host.discover(&workdir()).unwrap();
        assert!(repo.has_tracked_changes());
    }

    #[test]
    fn apply_to_index_records_patches() {
        let host = FakeGit::new();
        host.add_repo(workdir());
        let repo = host.discover(&workdir()).unwrap();
        repo.apply_to_index("--- a\n+++ b\n").unwrap();
        repo.apply_to_index("--- c\n+++ d\n").unwrap();
        assert_eq!(
            host.applied_patches(&workdir()),
            vec!["--- a\n+++ b\n".to_string(), "--- c\n+++ d\n".to_string()],
        );
    }

    #[test]
    fn stage_tracked_stages_every_tracked_change_and_no_untracked_one() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .unstaged_file("a.rs", "edit")
            .staged_file("b.rs", "staged")
            .untracked("c.rs");
        let repo = host.discover(&workdir()).unwrap();
        let staged = repo.stage_tracked();

        let flags: Vec<(PathBuf, bool)> = repo
            .changed_files()
            .into_iter()
            .map(|file| (file.path, file.staged))
            .collect();
        assert_eq!(
            (staged, flags),
            (
                Ok(1),
                vec![
                    (workdir().join("a.rs"), true),
                    (workdir().join("b.rs"), true),
                    (workdir().join("c.rs"), false),
                ],
            ),
        );
    }

    #[test]
    fn applied_patches_empty_for_unknown_repo() {
        let host = FakeGit::new();
        assert!(host.applied_patches(Path::new("/none")).is_empty());
    }

    #[test]
    fn head_content_outside_workdir_is_none() {
        let host = FakeGit::new();
        host.add_repo(workdir()).head_file("a.rs", "v1");
        let repo = host.discover(&workdir()).unwrap();
        assert!(repo.head_content(Path::new("/elsewhere/a.rs")).is_none());
    }

    #[test]
    fn head_contents_reads_each_path_in_order() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .head_file("a.rs", "content a")
            .head_file("b.rs", "content b");
        let repo = host.discover(&workdir()).unwrap();

        let a = workdir().join("a.rs");
        let missing = workdir().join("missing.rs");
        let b = workdir().join("b.rs");
        let paths: Vec<&Path> = vec![a.as_path(), missing.as_path(), b.as_path()];

        assert_eq!(
            repo.head_contents(&paths),
            vec![
                Some("content a".to_string()),
                None,
                Some("content b".to_string()),
            ],
        );
    }

    #[test]
    fn blob_text_arrives_with_normalized_line_endings() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .head_file("a.rs", "one\r\ntwo\r\n")
            .index_file("a.rs", "one\r\nTWO\r\n");
        let repo = host.discover(&workdir()).unwrap();
        let path = workdir().join("a.rs");

        assert_eq!(
            repo.head_content(&path).as_deref(),
            Some("one\ntwo\n"),
            "a CRLF HEAD blob reads back as the buffer holds it"
        );
        assert_eq!(
            repo.index_content(&path).as_deref(),
            Some("one\nTWO\n"),
            "a CRLF index blob reads back as the buffer holds it"
        );
    }

    #[test]
    fn re_adding_file_replaces_entry() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .unstaged_file("a.rs", "v2")
            .staged_file("a.rs", "v3");
        let repo = host.discover(&workdir()).unwrap();
        let changed = repo.changed_files();
        assert_eq!(changed.len(), 1, "duplicate path not deduplicated");
        assert!(changed[0].staged);
    }

    #[test]
    fn fail_apply_with_returns_error_and_records_attempt() {
        let host = FakeGit::new();
        host.add_repo(workdir()).fail_apply_with("disk full");
        let repo = host.discover(&workdir()).unwrap();
        let err = repo
            .apply_to_index("--- a/x\n+++ b/x\n")
            .expect_err("must error");
        assert!(matches!(
            err,
            GitApplyError::Backend { reason, .. } if reason == "disk full"
        ));
        assert_eq!(
            host.applied_patches(&workdir()),
            vec!["--- a/x\n+++ b/x\n".to_string()],
            "failing patches are still recorded for introspection"
        );
    }

    #[test]
    fn clear_apply_failure_restores_ok() {
        let host = FakeGit::new();
        host.add_repo(workdir()).fail_apply_with("nope");
        let repo = host.discover(&workdir()).unwrap();
        repo.apply_to_index("p1").unwrap_err();

        host.add_repo(workdir()).clear_apply_failure();
        repo.apply_to_index("p2")
            .expect("clear restores ok behavior");
    }

    #[test]
    fn applied_patches_by_path_keys_on_plus_plus_target() {
        let host = FakeGit::new();
        host.add_repo(workdir());
        let repo = host.discover(&workdir()).unwrap();
        repo.apply_to_index("+++ b/a.rs\n").unwrap();
        repo.apply_to_index("+++ b/sub/b.rs\n").unwrap();

        let by_path = host.applied_patches_by_path(&workdir());
        assert_eq!(by_path.len(), 2);
        assert_eq!(by_path[0].0, workdir().join("a.rs"));
        assert_eq!(by_path[1].0, workdir().join("sub/b.rs"));
    }

    #[test]
    fn content_at_reads_one_path_out_of_a_commit() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("sha1", &[("a.rs", "A"), ("sub/b.rs", "B")]);
        let repo = host.discover(&workdir()).unwrap();

        assert_eq!(
            repo.content_at("sha1", &workdir().join("sub/b.rs"))
                .as_deref(),
            Some("B")
        );
        assert_eq!(
            repo.content_at("sha1", &workdir().join("missing.rs")),
            None,
            "a path absent from the tree reads as nothing"
        );
        assert_eq!(
            repo.content_at("nope", &workdir().join("a.rs")),
            None,
            "and so does an unknown sha"
        );
    }

    #[test]
    fn commit_tree_returns_seeded_entries() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("sha1", &[("a.rs", "A"), ("sub/b.rs", "B")]);
        let repo = host.discover(&workdir()).unwrap();
        let tree = repo.commit_tree("sha1").expect("tree");
        assert_eq!(tree.get(Path::new("a.rs")).map(String::as_str), Some("A"));
        assert_eq!(
            tree.get(Path::new("sub/b.rs")).map(String::as_str),
            Some("B")
        );
        assert_eq!(tree.len(), 2);
    }

    #[test]
    fn commit_tree_unknown_sha_is_none() {
        let host = FakeGit::new();
        host.add_repo(workdir());
        let repo = host.discover(&workdir()).unwrap();
        assert!(repo.commit_tree("nope").is_none());
    }

    /// The fake keeps its map model, so the oids it hands back are keys into a
    /// map rather than hashes of content. What a caller relies on either way is
    /// that a commit names one tree and every update names a new one.
    ///
    /// What each oid holds is checked where it is read, which is the caller that
    /// carries a tree through a commit rather than this one that builds it.
    #[test]
    fn tree_oid_is_stable_and_every_update_names_a_new_tree() {
        let host = FakeGit::new();
        host.add_repo(workdir()).commit("sha1", &[("a.rs", "A")]);
        let repo = host.discover(&workdir()).unwrap();
        let update = |content: &str| {
            repo.tree_with_updates(
                "sha1",
                &[(PathBuf::from("a.rs"), Some(content.to_string()))],
            )
        };

        assert_eq!(
            (repo.tree_oid("sha1"), repo.tree_oid("nope")),
            (repo.tree_oid("sha1"), None),
            "a commit names the same tree twice over, and an unknown sha names none",
        );

        let (first, second) = (update("B").unwrap(), update("C").unwrap());
        assert_ne!(first, second, "each update writes a tree of its own");
        assert!(
            repo.tree_with_updates("nope", &[]).is_err(),
            "an update over an unknown commit has no base to build on",
        );
    }

    #[test]
    fn parent_sha_returns_chain() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[("a.rs", "v1")])
            .commit_with_parent("c2", "c1", &[("a.rs", "v2")])
            .commit_with_parent("c3", "c2", &[("a.rs", "v3")]);
        let repo = host.discover(&workdir()).unwrap();
        assert_eq!(repo.parent_sha("c3").as_deref(), Some("c2"));
        assert_eq!(repo.parent_sha("c2").as_deref(), Some("c1"));
        assert!(repo.parent_sha("c1").is_none());
        assert!(repo.parent_sha("missing").is_none());
    }

    #[test]
    fn resolve_rev_reads_shas_branches_and_head() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("aaa111", &[])
            .commit_with_parent("bbb222", "aaa111", &[])
            .branch("feature", "bbb222")
            .remote_branch("origin/main", "aaa111")
            .set_head("bbb222");
        let repo = host.discover(&workdir()).unwrap();

        assert_eq!(repo.resolve_rev("aaa111").as_deref(), Some("aaa111"));
        assert_eq!(repo.resolve_rev("bbb").as_deref(), Some("bbb222"));
        assert_eq!(repo.resolve_rev("feature").as_deref(), Some("bbb222"));
        assert_eq!(repo.resolve_rev("origin/main").as_deref(), Some("aaa111"));
        assert_eq!(repo.resolve_rev("HEAD").as_deref(), Some("bbb222"));
        assert_eq!(repo.resolve_rev("nope"), None);
    }

    #[test]
    fn resolve_rev_refuses_an_ambiguous_prefix() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("aaa111", &[])
            .commit_with_parent("aaa222", "aaa111", &[]);
        let repo = host.discover(&workdir()).unwrap();

        assert_eq!(repo.resolve_rev("aaa"), None);
        assert_eq!(repo.resolve_rev("aaa1").as_deref(), Some("aaa111"));
    }

    #[test]
    fn log_from_starts_at_the_given_commit() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[])
            .commit_with_parent("c2", "c1", &[])
            .commit_with_parent("c3", "c2", &[]);
        let repo = host.discover(&workdir()).unwrap();

        let walked: Vec<String> = repo.log_from("c2", 10).into_iter().map(|c| c.sha).collect();
        assert_eq!(walked, ["c2", "c1"], "start included, root ends the walk");
        assert!(repo.log_from("missing", 10).is_empty());
        assert!(repo.log_from("c3", 0).is_empty());
    }

    #[test]
    fn parent_shas_reports_both_sides_of_a_merge() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[])
            .commit_with_parent("f1", "c1", &[])
            .commit_with_parent("c2", "c1", &[])
            .merge_commit("m1", "f1", &[]);
        let repo = host.discover(&workdir()).unwrap();

        assert_eq!(repo.parent_shas("m1"), ["c2", "f1"], "mainline first");
        assert_eq!(repo.parent_shas("c2"), ["c1"]);
        assert!(repo.parent_shas("c1").is_empty(), "a root has no parents");
        assert!(repo.parent_shas("missing").is_empty());

        let walked: Vec<Vec<String>> = repo
            .log_from("m1", 10)
            .into_iter()
            .map(|c| c.parents)
            .collect();
        assert_eq!(
            walked,
            [vec!["c2", "f1"], vec!["c1"], Vec::new()],
            "each row carries its own full parent list"
        );
    }

    #[test]
    fn log_range_lists_only_what_a_merge_brought_in() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[])
            .commit_with_parent("f1", "c1", &[])
            .commit_with_parent("f2", "f1", &[])
            .commit_with_parent("c2", "c1", &[])
            .merge_commit("m1", "f2", &[]);
        let repo = host.discover(&workdir()).unwrap();
        let parents = repo.parent_shas("m1");

        let walked: Vec<String> = repo
            .log_range(&parents[1], &parents[0], 10)
            .into_iter()
            .map(|c| c.sha)
            .collect();
        assert_eq!(walked, ["f2", "f1"], "the fork point bounds the walk");

        assert!(repo.log_range("missing", "c2", 10).is_empty());
        assert!(repo.log_range("f2", "missing", 10).is_empty());
        assert!(repo.log_range("f2", "c2", 0).is_empty());
    }

    #[test]
    fn merge_base_is_the_nearest_shared_commit() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[])
            .commit_with_parent("f1", "c1", &[])
            .commit_with_parent("f2", "f1", &[])
            .commit_with_parent("c2", "c1", &[])
            .commit("r1", &[]);
        let repo = host.discover(&workdir()).unwrap();

        assert_eq!(
            [
                repo.merge_base("f2", "c2"),
                repo.merge_base("f2", "f1"),
                repo.merge_base("f2", "r1"),
                repo.merge_base("f2", "zz"),
            ],
            [Some("c1".to_string()), Some("f1".to_string()), None, None],
            "a fork, an ancestor, a separate root, an unknown sha",
        );
    }

    #[test]
    fn log_graph_reaches_the_commits_a_first_parent_walk_hides() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[])
            .commit_with_parent("f1", "c1", &[])
            .commit_with_parent("f2", "f1", &[])
            .commit_with_parent("c2", "c1", &[])
            .merge_commit("m1", "f2", &[]);
        let repo = host.discover(&workdir()).unwrap();

        let first_parent: Vec<String> =
            repo.log_from("m1", 10).into_iter().map(|c| c.sha).collect();
        assert_eq!(first_parent, ["m1", "c2", "c1"], "the branch stays hidden");

        let graph: Vec<String> = repo
            .log_graph("m1", 10)
            .into_iter()
            .map(|c| c.sha)
            .collect();
        assert_eq!(
            graph,
            ["m1", "c2", "f2", "f1", "c1"],
            "every commit once, newest seeded first"
        );

        assert!(repo.log_graph("missing", 10).is_empty());
        assert!(repo.log_graph("m1", 0).is_empty());
    }

    #[test]
    fn branches_and_head_branch_report_seeded_state() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[])
            .branch("main", "c1")
            .branch("feature", "c1")
            .set_head_branch("feature");
        let repo = host.discover(&workdir()).unwrap();

        assert_eq!(
            repo.local_branches(),
            [
                ("feature".to_string(), "c1".to_string()),
                ("main".to_string(), "c1".to_string()),
            ]
        );
        assert_eq!(repo.head_branch().as_deref(), Some("feature"));
    }

    /// A repo reports the upstream its builder seeds by name and by the counts
    /// against it, from either side of `HEAD`, and none without one.
    #[test]
    fn upstream_reports_the_seeded_name_and_counts() {
        let host = FakeGit::new();
        host.add_repo(workdir()).upstream("origin/main", 2, 1);
        host.add_repo("/other");
        let read = |repo: Arc<dyn GitRepo>| {
            (
                repo.upstream_name(),
                repo.upstream_divergence(),
                repo.divergence("HEAD", "origin/main"),
                repo.divergence("origin/main", "HEAD"),
            )
        };

        assert_eq!(
            (
                read(host.discover(&workdir()).unwrap()),
                read(host.discover(Path::new("/other")).unwrap()),
            ),
            (
                (
                    Some("origin/main".to_string()),
                    Some((2, 1)),
                    Some((2, 1)),
                    Some((1, 2)),
                ),
                (None, None, None, None),
            ),
        );
    }

    /// A repo reports the push time its builder seeds while an upstream is
    /// seeded, and none for an upstream with no push or a push with no
    /// upstream.
    #[test]
    fn last_push_time_reports_the_seeded_time_under_an_upstream() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .upstream("origin/main", 2, 1)
            .last_push(1_700_000_000);
        host.add_repo("/bare").upstream("origin/main", 0, 0);
        host.add_repo("/alone").last_push(1_700_000_000);
        let read = |path: &Path| host.discover(path).unwrap().last_push_time();

        assert_eq!(
            (
                read(&workdir()),
                read(Path::new("/bare")),
                read(Path::new("/alone"))
            ),
            (Some(1_700_000_000), None, None),
        );
    }

    /// The seeded remotes and tags each report by name, in name order rather
    /// than the order the test seeds them in.
    #[test]
    fn remote_branches_and_tags_report_seeded_refs() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[])
            .commit("c2", &[])
            .remote_branch("origin/main", "c1")
            .tag("v2", "c2")
            .tag("v1", "c1");
        let repo = host.discover(&workdir()).unwrap();

        assert_eq!(
            (repo.remote_branches(), repo.tags()),
            (
                vec![("origin/main".to_string(), "c1".to_string())],
                vec![
                    ("v1".to_string(), "c1".to_string()),
                    ("v2".to_string(), "c2".to_string()),
                ],
            ),
        );
    }

    #[test]
    fn checkout_detached_records_the_move_and_drops_the_branch() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[])
            .commit_with_parent("c2", "c1", &[])
            .branch("main", "c2")
            .set_head_branch("main");
        let repo = host.discover(&workdir()).unwrap();

        repo.checkout_detached("c1").unwrap();
        assert_eq!(host.checkouts(&workdir()), ["detached:c1"]);
        assert_eq!(repo.resolve_rev("HEAD").as_deref(), Some("c1"));
        assert_eq!(repo.head_branch(), None, "a detached checkout leaves HEAD");
    }

    #[test]
    fn checkout_ref_attaches_head_to_the_branch_tip() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[])
            .commit_with_parent("c2", "c1", &[])
            .branch("main", "c2");
        let repo = host.discover(&workdir()).unwrap();

        repo.checkout_detached("c1").unwrap();
        repo.checkout_ref("main").unwrap();
        assert_eq!(host.checkouts(&workdir()), ["detached:c1", "ref:main"]);
        assert_eq!(repo.resolve_rev("HEAD").as_deref(), Some("c2"));
        assert_eq!(repo.head_branch().as_deref(), Some("main"));
    }

    /// The index commits over the head commit's tree, and HEAD and its branch
    /// move to the new commit. What was staged becomes HEAD's text, a staged
    /// deletion leaves the tree and HEAD, and an unstaged edit stays unstaged.
    #[test]
    fn commit_index_commits_the_index_over_the_head_tree() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[("a.rs", "old"), ("b.rs", "keep"), ("d.rs", "gone")])
            .branch("main", "c1")
            .set_head_branch("main")
            .head_file("a.rs", "old")
            .head_file("d.rs", "gone")
            .staged_file("a.rs", "new")
            .index_file("a.rs", "new")
            .remove_index_file("d.rs")
            .unstaged_file("c.rs", "edit");
        let repo = host.discover(&workdir()).unwrap();

        let sha = repo.commit_index("feat: new a").unwrap();
        let changed: Vec<(PathBuf, bool)> = repo
            .changed_files()
            .into_iter()
            .map(|file| (file.path, file.staged))
            .collect();
        assert_eq!(
            (
                repo.resolve_rev("HEAD"),
                repo.resolve_rev("main"),
                host.commit_message(&workdir(), &sha),
                repo.commit_tree(&sha),
                changed,
                repo.head_content(&workdir().join("a.rs")),
                repo.head_content(&workdir().join("d.rs")),
            ),
            (
                Some(sha.clone()),
                Some(sha.clone()),
                Some("feat: new a".to_string()),
                Some(BTreeMap::from([
                    (PathBuf::from("a.rs"), "new".to_string()),
                    (PathBuf::from("b.rs"), "keep".to_string()),
                ])),
                vec![(workdir().join("c.rs"), false)],
                Some("new".to_string()),
                None,
            ),
        );
    }

    /// An empty index has nothing to commit, and the apply failure knob fails a
    /// commit as it fails an apply. Neither moves HEAD.
    #[test]
    fn commit_index_refuses_an_empty_index_and_a_programmed_failure() {
        let commit = |fail: bool| {
            let host = FakeGit::new();
            let mut builder = host.add_repo(workdir());
            builder.commit("c1", &[]).unstaged_file("a.rs", "edit");
            if fail {
                builder
                    .staged_file("b.rs", "new")
                    .fail_apply_with("disk full");
            }
            let repo = host.discover(&workdir()).unwrap();
            (
                repo.commit_index("msg").map_err(|err| err.to_string()),
                repo.resolve_rev("HEAD"),
            )
        };
        assert_eq!(
            [commit(false), commit(true)],
            [
                (
                    Err("git backend failure: nothing staged".to_string()),
                    Some("c1".to_string()),
                ),
                (
                    Err("git backend failure: disk full".to_string()),
                    Some("c1".to_string()),
                ),
            ],
        );
    }

    /// An amend replaces the head commit with one over the index, on the head
    /// commit's parent. The branch moves, the index settles into HEAD, and
    /// the amend is recorded.
    #[test]
    fn amend_index_replaces_the_head_commit_with_the_index() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[("a.rs", "one")])
            .commit_with_parent("c2", "c1", &[("a.rs", "two")])
            .branch("main", "c2")
            .set_head_branch("main")
            .staged_file("a.rs", "three")
            .index_file("a.rs", "three");
        let repo = host.discover(&workdir()).unwrap();

        let sha = repo.amend_index("feat: three").unwrap();
        let amends: Vec<(String, String)> = host
            .amend_history(&workdir())
            .into_iter()
            .map(|amend| (amend.old_head, amend.new_head))
            .collect();
        assert_eq!(
            (
                repo.resolve_rev("main"),
                repo.parent_sha(&sha),
                repo.commit_message(&sha),
                repo.commit_tree(&sha),
                repo.changed_files(),
                amends,
            ),
            (
                Some(sha.clone()),
                Some("c1".to_string()),
                Some("feat: three".to_string()),
                Some(BTreeMap::from([(
                    PathBuf::from("a.rs"),
                    "three".to_string()
                )])),
                Vec::new(),
                vec![("c2".to_string(), sha.clone())],
            ),
        );
    }

    #[test]
    fn amend_index_with_no_head_fails() {
        let host = FakeGit::new();
        host.add_repo(workdir());
        let repo = host.discover(&workdir()).unwrap();
        assert_eq!(
            repo.amend_index("x").map_err(|err| err.to_string()),
            Err("git backend failure: no commit to amend".to_string()),
        );
    }

    /// A stash takes the registrations and index texts out under the message
    /// libgit2 writes, and a pop puts them back. A clean repository has nothing
    /// to stash, and a popped stash is gone.
    #[test]
    fn stash_save_lists_and_pop_restores_the_changes() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit_with_message("c1", "one", &[("a.rs", "a")])
            .branch("main", "c1")
            .set_head_branch("main")
            .unstaged_file("a.rs", "edit")
            .staged_file("b.rs", "new")
            .index_file("b.rs", "new")
            .untracked("c.rs");
        host.add_repo("/clean");
        let repo = host.discover(&workdir()).unwrap();
        let b = workdir().join("b.rs");
        let before = repo.changed_files();

        let sha = repo.stash_save(None, false).unwrap();
        let saved = (
            repo.changed_files(),
            repo.index_content(&b),
            repo.stash_list()
                .into_iter()
                .map(|row| (row.sha, row.summary))
                .collect::<Vec<_>>(),
        );
        repo.stash_pop(&sha, false).unwrap();
        let clean = host
            .discover(Path::new("/clean"))
            .unwrap()
            .stash_save(None, false)
            .map_err(|err| err.to_string());
        assert_eq!(
            (
                saved,
                repo.changed_files(),
                repo.index_content(&b),
                repo.stash_pop(&sha, false).map_err(|err| err.to_string()),
                clean,
            ),
            (
                (
                    vec![ChangedFile {
                        path: workdir().join("c.rs"),
                        staged: false,
                        staged_kind: None,
                        untracked: true,
                        renamed_from: None,
                    }],
                    None,
                    vec![(sha.clone(), "WIP on main: c1 one".to_string())],
                ),
                before,
                Some("new".to_string()),
                Err("git backend failure: no such stash".to_string()),
                Err("git backend failure: nothing to stash".to_string()),
            ),
        );
    }

    /// A stash takes the untracked paths and their line counts only on
    /// request, and a pop puts them back. A tree that holds nothing but an
    /// untracked file has something to stash only when the stash takes it.
    #[test]
    fn stash_takes_untracked_paths_on_request() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .unstaged_file("a.rs", "edit")
            .untracked("c.rs")
            .lines("c.rs", 3, 0);
        host.add_repo("/only").untracked("d.rs");
        let repo = host.discover(&workdir()).unwrap();
        let only = host.discover(Path::new("/only")).unwrap();
        let unstaged = |repo: &Arc<dyn GitRepo>| repo.change_line_stats().unstaged;

        let kept = repo.stash_save(None, false).unwrap();
        let after_default = unstaged(&repo);
        repo.stash_pop(&kept, false).unwrap();
        let taken = repo.stash_save(None, true).unwrap();
        let after_untracked = unstaged(&repo);
        repo.stash_pop(&taken, false).unwrap();

        assert_eq!(
            (
                after_default,
                after_untracked,
                unstaged(&repo),
                only.stash_save(None, false).map_err(|err| err.to_string()),
                only.stash_save(None, true)
                    .map(|_| unstaged(&only))
                    .map_err(|err| err.to_string()),
            ),
            (
                vec![(PathBuf::from("c.rs"), 3, 0)],
                Vec::new(),
                vec![(PathBuf::from("a.rs"), 0, 0), (PathBuf::from("c.rs"), 3, 0)],
                Err("git backend failure: nothing to stash".to_string()),
                Ok(Vec::new()),
            ),
        );
    }

    /// An amend writes the ref HEAD points at, so the branch moves with it. A
    /// detached HEAD has no branch to move, which is what `set_branch_target`
    /// covers instead.
    #[test]
    fn amend_head_carries_an_attached_branch() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[])
            .branch("main", "c1")
            .set_head_branch("main");
        let repo = host.discover(&workdir()).unwrap();

        let tree = repo.tree_oid("c1").expect("the commit HEAD is on");
        let amended = repo.amend_head(&tree, None).unwrap();
        assert_eq!(
            repo.local_branches(),
            [("main".to_string(), amended)],
            "main followed HEAD onto the amended commit",
        );
    }

    #[test]
    fn amend_head_leaves_every_branch_when_head_is_detached() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[])
            .commit_with_parent("c2", "c1", &[])
            .branch("main", "c2");
        let repo = host.discover(&workdir()).unwrap();
        repo.checkout_detached("c2").unwrap();

        let tree = repo.tree_oid("c2").expect("the commit HEAD is detached at");
        repo.amend_head(&tree, None).unwrap();
        assert_eq!(
            repo.local_branches(),
            [("main".to_string(), "c2".to_string())],
            "a detached amend moves no branch",
        );
    }

    #[test]
    fn set_branch_target_moves_one_branch_and_rejects_an_unknown_sha() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[])
            .commit_with_parent("c2", "c1", &[])
            .branch("main", "c2");
        let repo = host.discover(&workdir()).unwrap();

        repo.set_branch_target("main", "c1").unwrap();
        let refused = repo.set_branch_target("main", "nope");
        assert_eq!(
            (refused.is_ok(), repo.local_branches()),
            (false, vec![("main".to_string(), "c1".to_string())]),
            "the branch moved to c1 and the unknown sha left it there",
        );
    }

    /// A tracking checkout adds the branch at the remote tip, records what it
    /// tracks, and attaches HEAD. A taken name and a missing upstream are
    /// refused and record nothing.
    #[test]
    fn checkout_tracking_branch_attaches_a_new_branch_tracking_the_remote() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[])
            .commit_with_parent("c2", "c1", &[])
            .branch("main", "c2")
            .remote_branch("origin/topic", "c1")
            .set_head_branch("main");
        let repo = host.discover(&workdir()).unwrap();

        let refusals = [
            repo.checkout_tracking_branch("main", "origin/topic"),
            repo.checkout_tracking_branch("topic", "origin/nope"),
        ]
        .map(|refused| refused.map_err(|err| err.to_string()));
        let refused_state = (host.checkouts(&workdir()), host.tracking(&workdir()));
        repo.checkout_tracking_branch("topic", "origin/topic")
            .unwrap();

        assert_eq!(
            (
                refusals,
                refused_state,
                host.checkouts(&workdir()),
                host.tracking(&workdir()),
                repo.head_branch(),
                repo.resolve_rev("HEAD"),
                repo.local_branches(),
            ),
            (
                [
                    Err("git backend failure: branch exists: main".to_string()),
                    Err("git backend failure: unknown branch: origin/nope".to_string()),
                ],
                (Vec::new(), BTreeMap::new()),
                vec!["ref:topic".to_string()],
                BTreeMap::from([("topic".to_string(), "origin/topic".to_string())]),
                Some("topic".to_string()),
                Some("c1".to_string()),
                vec![
                    ("main".to_string(), "c2".to_string()),
                    ("topic".to_string(), "c1".to_string()),
                ],
            ),
        );
    }

    #[test]
    fn a_refused_checkout_records_nothing() {
        let host = FakeGit::new();
        host.add_repo(workdir()).commit("c1", &[]);
        let repo = host.discover(&workdir()).unwrap();

        assert!(repo.checkout_ref("nope").is_err());
        assert!(repo.checkout_detached("nope").is_err());
        assert!(host.checkouts(&workdir()).is_empty());
        assert_eq!(repo.resolve_rev("HEAD").as_deref(), Some("c1"));
    }

    #[test]
    fn head_branch_is_none_without_seeding() {
        let host = FakeGit::new();
        host.add_repo(workdir()).commit("c1", &[]);
        let repo = host.discover(&workdir()).unwrap();

        assert_eq!(repo.head_branch(), None);
        assert!(repo.local_branches().is_empty());
    }

    /// Each side counts the seeded commits it reaches that the other does not,
    /// and a side that names no seeded commit has no answer.
    #[test]
    fn divergence_walks_the_seeded_commit_graph() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[])
            .commit_with_parent("c2", "c1", &[])
            .commit_with_parent("c3", "c1", &[])
            .commit_with_parent("c4", "c3", &[])
            .branch("main", "c2")
            .branch("feature", "c4")
            .branch("ghost", "c9")
            .set_head("c2");
        let repo = host.discover(&workdir()).unwrap();

        assert_eq!(
            (
                repo.divergence("main", "feature"),
                repo.divergence("feature", "HEAD"),
                repo.divergence("main", "nope"),
                repo.divergence("ghost", "main"),
            ),
            (Some((1, 2)), Some((2, 1)), None, None),
        );
    }

    /// A seeded key reads its value, and a key no test seeds has no answer.
    #[test]
    fn config_string_reads_the_seeded_value() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .config("checkout.defaultRemote", "fork");
        let repo = host.discover(&workdir()).unwrap();

        assert_eq!(
            [
                repo.config_string("checkout.defaultRemote"),
                repo.config_string("remote.fork.url"),
            ],
            [Some("fork".to_string()), None],
        );
    }

    /// Each registration reports its seeded lines on its own side, an untracked
    /// path its lines as additions, and a path with no seeded lines none.
    #[test]
    fn change_line_stats_report_the_seeded_lines_on_each_side() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .staged_file("b.rs", "b")
            .lines("b.rs", 3, 1)
            .staged_file("a.rs", "a")
            .unstaged_file("z.rs", "z")
            .lines("z.rs", 2, 0)
            .untracked("new.rs")
            .lines("new.rs", 4, 0)
            .untracked("bare.rs");

        assert_eq!(
            host.discover(&workdir()).unwrap().change_line_stats(),
            ChangeLineStats {
                staged: vec![(PathBuf::from("a.rs"), 0, 0), (PathBuf::from("b.rs"), 3, 1)],
                unstaged: vec![
                    (PathBuf::from("bare.rs"), 0, 0),
                    (PathBuf::from("new.rs"), 4, 0),
                    (PathBuf::from("z.rs"), 2, 0),
                ],
            },
        );
    }

    /// Unstaging leaves each staged kind where a reset does. An edit and a
    /// deletion return to the working tree over HEAD's text, and an addition
    /// turns untracked with its lines. A move splits into an untracked new path
    /// and a staged deletion of its source. An unstaged path stays as it is.
    #[test]
    fn unstage_path_leaves_each_staged_kind_where_a_reset_does() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .head_file("a.rs", "a")
            .staged_file("a.rs", "edit")
            .index_file("a.rs", "edit")
            .staged_file("b.rs", "new")
            .lines("b.rs", 1, 0)
            .head_file("c.rs", "c")
            .staged_file("c.rs", "")
            .remove_index_file("c.rs")
            .renamed("d.rs", "e.rs", "d")
            .unstaged_file("f.rs", "edit");
        let repo = host.discover(&workdir()).unwrap();
        for path in ["a.rs", "b.rs", "c.rs", "e.rs", "f.rs"] {
            repo.unstage_path(Path::new(path)).unwrap();
        }

        let files: Vec<(PathBuf, bool, Option<StagedKind>, bool)> = repo
            .changed_files()
            .into_iter()
            .map(|file| (file.path, file.staged, file.staged_kind, file.untracked))
            .collect();
        let at = |rel: &str| workdir().join(rel);
        assert_eq!(
            files,
            [
                (at("d.rs"), true, Some(StagedKind::Deleted), false),
                (at("a.rs"), false, None, false),
                (at("b.rs"), false, None, true),
                (at("c.rs"), false, None, false),
                (at("e.rs"), false, None, true),
                (at("f.rs"), false, None, false),
            ],
        );
        assert_eq!(
            (
                repo.index_content(&at("a.rs")),
                repo.index_content(&at("c.rs")),
                repo.index_content(&at("d.rs")),
            ),
            (Some("a".to_string()), Some("c".to_string()), None),
            "the edit and the deletion read HEAD's text, and the source stays out",
        );
        assert_eq!(
            repo.change_line_stats().unstaged,
            [
                (PathBuf::from("a.rs"), 0, 0),
                (PathBuf::from("b.rs"), 1, 0),
                (PathBuf::from("c.rs"), 0, 0),
                (PathBuf::from("e.rs"), 0, 0),
                (PathBuf::from("f.rs"), 0, 0),
            ],
        );
    }

    /// Marking a path stages it as the fake records it. An unstaged
    /// registration turns staged, and an untracked path turns a staged
    /// addition that keeps its lines.
    #[test]
    fn mark_resolved_stages_registrations_and_untracked_paths() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .head_file("a.rs", "a")
            .unstaged_file("a.rs", "edit")
            .untracked("b.rs")
            .lines("b.rs", 2, 0);
        let repo = host.discover(&workdir()).unwrap();
        repo.mark_resolved(Path::new("a.rs")).unwrap();
        repo.mark_resolved(Path::new("b.rs")).unwrap();

        let files: Vec<(PathBuf, bool, Option<StagedKind>, bool)> = repo
            .changed_files()
            .into_iter()
            .map(|file| (file.path, file.staged, file.staged_kind, file.untracked))
            .collect();
        assert_eq!(
            (files, repo.change_line_stats().staged),
            (
                vec![
                    (
                        workdir().join("a.rs"),
                        true,
                        Some(StagedKind::Modified),
                        false
                    ),
                    (workdir().join("b.rs"), true, Some(StagedKind::Added), false),
                ],
                vec![(PathBuf::from("a.rs"), 0, 0), (PathBuf::from("b.rs"), 2, 0)],
            ),
        );
    }

    #[test]
    fn unstage_path_fails_under_the_apply_failure_knob() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .staged_file("a.rs", "a")
            .fail_apply_with("index locked");
        let repo = host.discover(&workdir()).unwrap();

        let failed = repo
            .unstage_path(Path::new("a.rs"))
            .map_err(|err| err.to_string());
        let staged: Vec<bool> = repo
            .changed_files()
            .iter()
            .map(|file| file.staged)
            .collect();
        assert_eq!(
            (failed, staged),
            (
                Err("git backend failure: index locked".to_string()),
                vec![true],
            ),
        );
    }

    #[test]
    fn git_dir_is_the_workdir_dot_git() {
        let host = FakeGit::new();
        host.add_repo(workdir());
        let repo = host.discover(&workdir()).unwrap();
        assert_eq!(repo.git_dir(), PathBuf::from("/work/.git"));
    }

    /// A staged entry names its index change against HEAD, and an unstaged one
    /// names none.
    #[test]
    fn changed_files_name_each_staged_change_kind() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[("a.rs", "a"), ("c.rs", "c")])
            .staged_file("a.rs", "edit")
            .staged_file("b.rs", "new")
            .staged_file("c.rs", "")
            .remove_index_file("c.rs")
            .renamed("d.rs", "e.rs", "d")
            .unstaged_file("f.rs", "edit");
        let repo = host.discover(&workdir()).unwrap();

        let kinds: Vec<(PathBuf, Option<StagedKind>)> = repo
            .changed_files()
            .into_iter()
            .map(|file| (file.path, file.staged_kind))
            .collect();
        assert_eq!(
            kinds,
            [
                (workdir().join("a.rs"), Some(StagedKind::Modified)),
                (workdir().join("b.rs"), Some(StagedKind::Added)),
                (workdir().join("c.rs"), Some(StagedKind::Deleted)),
                (workdir().join("e.rs"), Some(StagedKind::Renamed)),
                (workdir().join("f.rs"), None),
            ],
        );
    }

    #[test]
    fn applied_patches_by_path_uses_base_for_pure_deletion() {
        let host = FakeGit::new();
        host.add_repo(workdir());
        let repo = host.discover(&workdir()).unwrap();
        repo.apply_to_index("--- a/gone.rs\n+++ /dev/null\n")
            .unwrap();
        let by_path = host.applied_patches_by_path(&workdir());
        assert_eq!(by_path.len(), 1);
        assert_eq!(by_path[0].0, workdir().join("gone.rs"));
    }

    /// A host that reads a commit's summary and its contents from separate
    /// walks answers the pair, so a preview built on it sees what the two
    /// reads it stands for see.
    #[test]
    fn commit_changes_answers_the_pair_of_reads_it_stands_for() {
        let host = FakeGit::new();
        let wd = workdir();
        host.add_repo(&wd)
            .commit("aaaa1111", &[("a.rs", "one\n")])
            .commit_with_parent(
                "bbbb2222",
                "aaaa1111",
                &[("a.rs", "ONE\n"), ("b.rs", "two\n")],
            );
        let repo = host.discover(&wd).expect("repo discovered");

        assert_eq!(
            repo.commit_changes("bbbb2222"),
            Some((
                repo.commit_file_changes("bbbb2222"),
                repo.changed_contents(Some("aaaa1111"), "bbbb2222")
                    .expect("both commits are seeded"),
            )),
            "the pair is what one call answers",
        );
    }

    /// A line keeps the commit that wrote it until a later commit changes it,
    /// and a blame at an older commit reads the file as it stood there.
    #[test]
    fn blame_names_the_commit_that_last_changed_each_line() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[("a.txt", "one\ntwo\nthree\n")])
            .commit_with_parent("c2", "c1", &[("a.txt", "one\nTWO\nthree\n")])
            .commit_with_parent("c3", "c2", &[("a.txt", "zero\none\nTWO\nthree\n")]);
        let repo = host.discover(&workdir()).unwrap();

        let head = repo
            .blame(Path::new("a.txt"), None)
            .expect("HEAD holds a.txt");
        assert_eq!(
            runs(&head),
            [
                (0, 1, "c3", 0),
                (1, 1, "c1", 0),
                (2, 1, "c2", 1),
                (3, 1, "c1", 2)
            ],
            "each line at the line it had in its commit",
        );

        let root = repo
            .blame(Path::new("a.txt"), Some("c1"))
            .expect("c1 holds a.txt");
        assert_eq!(runs(&root), [(0, 3, "c1", 0)], "the root wrote every line");
        assert_eq!(repo.blame(Path::new("missing.txt"), None), None);
    }

    /// A last line with no newline belongs to the diff region that changes it,
    /// so the commit that changed it owns it.
    #[test]
    fn blame_gives_a_last_line_with_no_newline_to_the_commit_that_changed_it() {
        let host = FakeGit::new();
        host.add_repo(workdir())
            .commit("c1", &[("a.txt", "one\ntwo")])
            .commit_with_parent("c2", "c1", &[("a.txt", "one\nTWO")]);
        let repo = host.discover(&workdir()).unwrap();

        let head = repo
            .blame(Path::new("a.txt"), None)
            .expect("HEAD holds a.txt");
        assert_eq!(runs(&head), [(0, 1, "c1", 0), (1, 1, "c2", 1)]);
    }

    /// The runs of `blame` as `(start_line, lines, sha, commit_line)`.
    fn runs(blame: &FileBlame) -> Vec<(u32, u32, &str, u32)> {
        blame
            .runs
            .iter()
            .map(|run| {
                let sha = blame.commits[run.commit as usize].info.sha.as_str();
                (run.start_line, run.lines, sha, run.commit_line)
            })
            .collect()
    }
}
