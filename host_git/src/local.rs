mod rebase;
mod tree;

use crate::{
    BackendSnafu, BlameCommit, BlameRun, ChangeLineStats, ChangedFile, CherryPickOutcome,
    CommitChanges, CommitFileChange, CommitFileChangeKind, CommitInfo, ConflictedFile, DeletedBy,
    FileBlame, FileChange, FileKind, GitApplyError, GitHost, GitRepo, HunkTallies, MergeOutcome,
    MergeState, RebaseError, RebaseTodo, RewriteResult, StagedKind,
};
use git2::{
    ApplyLocation, BlameOptions, Branch, BranchType, Commit, Delta, Diff, DiffDelta,
    DiffFindOptions, DiffFormat, DiffLineType, DiffOptions, ErrorCode, Index, IndexEntry,
    Repository, RepositoryState, Sort, StashApplyOptions, StashFlags, Status, StatusEntry,
    StatusOptions, build::CheckoutBuilder,
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, HashMap},
    fs, io,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};
use stoat_text::LineEnding;

/// Production [`GitHost`] wrapping libgit2.
pub struct LocalGit;

impl LocalGit {
    pub fn new() -> Self {
        Self
    }
}

impl Default for LocalGit {
    fn default() -> Self {
        Self::new()
    }
}

impl GitHost for LocalGit {
    fn discover(&self, path: &Path) -> Option<Arc<dyn GitRepo>> {
        let repo = Repository::discover(path).ok()?;

        // Git records a linked worktree by the path it was made at. Once a
        // folder on that path moves and leaves a link behind, no file's
        // resolved path starts with it.
        if let Some(workdir) = repo.workdir().map(Path::to_path_buf) {
            let _ = repo.set_workdir(&workdir, false);
        }

        Some(Arc::new(LocalGitRepo {
            repo: Mutex::new(repo),
        }))
    }
}

/// libgit2-backed [`GitRepo`]. Wraps [`Repository`] in a [`Mutex`] so
/// the trait object can be `Send + Sync` even though [`Repository`]
/// itself is `!Sync`.
struct LocalGitRepo {
    repo: Mutex<Repository>,
}

const STAGED: Status = Status::INDEX_NEW
    .union(Status::INDEX_MODIFIED)
    .union(Status::INDEX_DELETED)
    .union(Status::INDEX_RENAMED);

const UNSTAGED: Status = Status::WT_NEW
    .union(Status::WT_MODIFIED)
    .union(Status::WT_DELETED)
    .union(Status::WT_RENAMED);

/// Longest line quoted into an apply-failure reason. The reason reaches the
/// one-line status bar, so a long source line is truncated rather than
/// pushing the rest of the message out of view.
const QUOTED_LINE_MAX: usize = 80;

/// The mode of a file that git stores as executable.
const EXECUTABLE: u32 = 0o100755;

/// The start of the message git gives the reflog entry a push writes to a
/// remote-tracking ref.
const PUSH_REFLOG_PREFIX: &[u8] = b"update by push";

impl GitRepo for LocalGitRepo {
    fn workdir(&self) -> Option<PathBuf> {
        let repo = self.repo.lock().expect("git repo lock");
        repo.workdir().map(|p| p.to_path_buf())
    }

    fn git_dir(&self) -> PathBuf {
        let repo = self.repo.lock().expect("git repo lock");
        repo.path().to_path_buf()
    }

    fn common_dir(&self) -> PathBuf {
        let repo = self.repo.lock().expect("git repo lock");
        repo.commondir().to_path_buf()
    }

    fn is_path_ignored(&self, path: &Path) -> bool {
        let repo = self.repo.lock().expect("git repo lock");
        let rel = repo
            .workdir()
            .and_then(|wd| path.strip_prefix(wd).ok())
            .unwrap_or(path);
        // A libgit2 error (path outside the repo, unreadable ignore file) falls
        // back to not-ignored, so an uncertain path still refreshes the review.
        repo.is_path_ignored(rel).unwrap_or(false)
    }

    fn rebase_in_progress(&self) -> bool {
        let repo = self.repo.lock().expect("git repo lock");
        rebasing(&repo)
    }

    fn merge_state(&self) -> Option<MergeState> {
        let mut repo = self.repo.lock().expect("git repo lock");
        if repo.state() != RepositoryState::Merge {
            return None;
        }
        let head_sha = merge_heads(&mut repo).first()?.to_string();
        Some(MergeState {
            head_name: branch_at(&repo, &head_sha),
            message: repo.message().unwrap_or_default(),
            conflicted: conflicted_entries(&repo).map_or(0, |entries| entries.len()),
            head_sha,
        })
    }

    fn merge_branch(&self, name: &str) -> Result<MergeOutcome, GitApplyError> {
        let repo = self.repo.lock().expect("git repo lock");
        let refusal = if repo.state() == RepositoryState::Merge {
            Some("a merge is in progress".to_string())
        } else if rebasing(&repo) {
            Some("a rebase is in progress".to_string())
        } else if tracked_changes(&repo) {
            Some("working tree has changes".to_string())
        } else {
            None
        };
        if let Some(reason) = refusal {
            return BackendSnafu { reason }.fail();
        }
        let Ok(branch) = repo
            .find_reference(&format!("refs/heads/{name}"))
            .or_else(|_| repo.find_reference(&format!("refs/remotes/{name}")))
        else {
            return BackendSnafu {
                reason: format!("no branch named {name}"),
            }
            .fail();
        };

        let annotated = repo
            .reference_to_annotated_commit(&branch)
            .map_err(err_msg)?;
        let (analysis, _) = repo.merge_analysis(&[&annotated]).map_err(err_msg)?;
        if analysis.is_up_to_date() {
            return Ok(MergeOutcome::UpToDate);
        }
        let theirs = repo.find_commit(annotated.id()).map_err(err_msg)?;
        if analysis.is_fast_forward() {
            checkout_commit(&repo, &theirs)?;
            move_head_to(&repo, &theirs, &format!("merge {name}: Fast-forward"))?;
            return Ok(MergeOutcome::FastForward {
                sha: theirs.id().to_string(),
            });
        }

        repo.merge(&[&annotated], None, Some(&mut CheckoutBuilder::new()))
            .map_err(err_msg)?;
        if branch.is_remote() {
            shorten_remote_in_merge_msg(&repo, name)?;
        }
        let mut index = repo.index().map_err(err_msg)?;
        if index.has_conflicts() {
            let files = conflicted_entries(&repo)?.len();
            return Ok(MergeOutcome::Conflicts { files });
        }

        let sig = repo.signature().map_err(err_msg)?;
        let tree = {
            let tree_id = index.write_tree().map_err(err_msg)?;
            repo.find_tree(tree_id).map_err(err_msg)?
        };
        let head = repo
            .head()
            .and_then(|head| head.peel_to_commit())
            .map_err(err_msg)?;
        let message = repo.message().map_err(err_msg)?;
        let sha = repo
            .commit(Some("HEAD"), &sig, &sig, &message, &tree, &[&head, &theirs])
            .map_err(err_msg)?;
        repo.cleanup_state().map_err(err_msg)?;
        Ok(MergeOutcome::Merged {
            sha: sha.to_string(),
        })
    }

    fn abort_merge(&self) -> Result<(), GitApplyError> {
        let repo = self.repo.lock().expect("git repo lock");
        if repo.state() != RepositoryState::Merge {
            return BackendSnafu {
                reason: "no merge in progress",
            }
            .fail();
        }
        let head_tree = repo
            .head()
            .and_then(|head| head.peel_to_tree())
            .map_err(err_msg)?;
        let mut index = repo.index().map_err(err_msg)?;
        // A held handle keeps the index it loaded first, and the paths the
        // merge changed are read off the index on disk.
        index.read(false).map_err(err_msg)?;

        // Only the paths the merge touched go back to HEAD, so an edit the
        // user made to any other file while the merge was paused stays. The
        // diff reports each unmerged file as one conflicted delta, so the
        // conflicts are among these paths.
        let paths: Vec<PathBuf> = repo
            .diff_tree_to_index(Some(&head_tree), Some(&index), None)
            .map_err(err_msg)?
            .deltas()
            .filter_map(|delta| {
                delta
                    .new_file()
                    .path()
                    .or_else(|| delta.old_file().path())
                    .map(Path::to_path_buf)
            })
            .collect();
        if !paths.is_empty() {
            let mut checkout = CheckoutBuilder::new();
            // A pathspec reads `*`, `?`, and `[` as patterns, and a file name
            // that holds one names itself here.
            checkout.force().disable_pathspec_match(true);
            for path in &paths {
                checkout.path(path);
            }
            // The checkout puts HEAD's entry for each path in the index and
            // writes it, which leaves the index equal to HEAD's tree.
            repo.checkout_tree(head_tree.as_object(), Some(&mut checkout))
                .map_err(err_msg)?;
        }

        repo.cleanup_state().map_err(err_msg)
    }

    fn changed_files(&self) -> Vec<ChangedFile> {
        let repo = self.repo.lock().expect("git repo lock");
        let workdir = match repo.workdir() {
            Some(w) => w.to_path_buf(),
            None => return Vec::new(),
        };

        let statuses = match repo.statuses(Some(&mut rename_aware_status())) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };

        let mut staged: Vec<ChangedFile> = Vec::new();
        let mut unstaged: Vec<ChangedFile> = Vec::new();
        let mut staged_paths = std::collections::HashSet::new();

        for entry in statuses.iter() {
            let status = entry.status();
            let Some((abs, renamed_from)) = entry_paths(&entry, &workdir) else {
                continue;
            };

            if status.intersects(STAGED) {
                staged_paths.insert(abs.clone());
                staged.push(ChangedFile {
                    path: abs,
                    staged: true,
                    staged_kind: Some(staged_kind(status)),
                    untracked: false,
                    renamed_from,
                });
            } else if status.intersects(UNSTAGED) && !staged_paths.contains(&abs) {
                unstaged.push(ChangedFile {
                    path: abs,
                    staged: false,
                    staged_kind: None,
                    untracked: status.intersects(Status::WT_NEW),
                    renamed_from,
                });
            }
        }

        staged.sort_by(|a, b| a.path.cmp(&b.path));
        unstaged.sort_by(|a, b| a.path.cmp(&b.path));
        staged.extend(unstaged);
        staged
    }

    fn changed_files_from(&self, base_sha: &str) -> Vec<ChangedFile> {
        let repo = self.repo.lock().expect("git repo lock");
        let Some(workdir) = repo.workdir().map(Path::to_path_buf) else {
            return Vec::new();
        };
        let Ok(tree) = repo
            .revparse_single(base_sha)
            .and_then(|object| object.peel_to_commit())
            .and_then(|commit| commit.tree())
        else {
            return Vec::new();
        };

        // Through the index rather than the working tree alone, so a staged
        // change and the unstaged edit on top of it fold into the one entry
        // this list is about: whether the file differs from the base.
        let mut opts = DiffOptions::new();
        opts.include_untracked(true).recurse_untracked_dirs(true);
        let Ok(mut diff) = repo.diff_tree_to_workdir_with_index(Some(&tree), Some(&mut opts))
        else {
            return Vec::new();
        };
        let _ = diff.find_similar(Some(&mut rename_detection(true)));

        let mut files: Vec<ChangedFile> = diff
            .deltas()
            .filter_map(|delta| {
                let rel = delta
                    .new_file()
                    .path()
                    .or_else(|| delta.old_file().path())?;
                Some(ChangedFile {
                    path: workdir.join(rel),
                    // Staged-ness describes where an uncommitted change sits,
                    // which says nothing about a file's distance from a commit
                    // further back. Every entry here is simply changed.
                    staged: false,
                    staged_kind: None,
                    untracked: delta.status() == Delta::Untracked,
                    renamed_from: match delta.status() {
                        Delta::Renamed => delta.old_file().path().map(|old| workdir.join(old)),
                        _ => None,
                    },
                })
            })
            .collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        files.dedup_by(|a, b| a.path == b.path);
        files
    }

    fn hunk_tallies(&self) -> HunkTallies {
        let repo = self.repo.lock().expect("git repo lock");
        // An orphan branch has no tree to diff against, and `None` is how git2
        // spells the empty one, so everything reads as added.
        let head_tree = repo.head().ok().and_then(|head| head.peel_to_tree().ok());

        // Zero context, and every change in a file merged into one hunk, so
        // the lines between two edits arrive as context lines. [`count_hunks`]
        // reads them to join edits that only whitespace-only lines separate.
        // The bound is `i32::MAX` because xdiff keeps the value in a `long`,
        // which is 32 bits wide on some targets.
        let hunk_only = || {
            let mut opts = DiffOptions::new();
            opts.context_lines(0).interhunk_lines(i32::MAX as u32);
            opts
        };
        // No `show_untracked_content`. That flag reads and xdiffs every
        // untracked file's whole content just to learn it holds one hunk.
        // [`count_hunks`] counts such a delta from its size instead.
        let with_untracked = || {
            let mut opts = hunk_only();
            opts.include_untracked(true).recurse_untracked_dirs(true);
            opts
        };

        // Rename detection runs before every count, so a moved file pairs into
        // one Renamed delta and a pure move contributes no hunks at all.
        let staged = repo
            .diff_tree_to_index(head_tree.as_ref(), None, Some(&mut hunk_only()))
            .map_or(0, |mut diff| {
                let _ = diff.find_similar(Some(&mut rename_detection(false)));
                count_hunks(&diff, &mut |_, _| {})
            });
        let mut unstaged_per_file: BTreeMap<PathBuf, usize> = BTreeMap::new();
        let mut untracked: Vec<PathBuf> = Vec::new();
        let mut unstaged_paths: BTreeSet<PathBuf> = BTreeSet::new();
        let unstaged = repo
            .diff_index_to_workdir(None, Some(&mut with_untracked()))
            .map_or(0, |mut diff| {
                let _ = diff.find_similar(Some(&mut rename_detection(true)));
                untracked.extend(
                    diff.deltas()
                        .filter(|delta| delta.status() == Delta::Untracked)
                        .filter_map(|delta| delta.new_file().path().map(Path::to_path_buf)),
                );
                unstaged_paths.extend(
                    diff.deltas()
                        .filter(|delta| {
                            !matches!(delta.status(), Delta::Unmodified | Delta::Ignored)
                        })
                        .filter_map(|delta| delta_path(&delta)),
                );
                count_hunks(&diff, &mut |path, hunks| {
                    *unstaged_per_file.entry(path).or_default() += hunks;
                })
            });
        untracked.sort();

        let mut per_file: BTreeMap<PathBuf, usize> = BTreeMap::new();
        let mut changes: Vec<FileChange> = Vec::new();
        if let Ok(mut diff) =
            repo.diff_tree_to_workdir_with_index(head_tree.as_ref(), Some(&mut with_untracked()))
        {
            let _ = diff.find_similar(Some(&mut rename_detection(true)));
            count_hunks(&diff, &mut |path, hunks| {
                *per_file.entry(path).or_default() += hunks;
            });
            changes = file_changes(&diff, &per_file, &unstaged_paths);
        }
        // An empty untracked file holds no hunk, so `per_file` leaves it out.
        untracked.retain(|path| per_file.contains_key(path));

        let workdir = repo.workdir().map(Path::to_path_buf);
        let mut conflicted: Vec<PathBuf> = Vec::new();
        let mut deleted_in_conflict: Vec<(PathBuf, DeletedBy)> = Vec::new();
        for entry in conflicted_entries(&repo).unwrap_or_default() {
            let path = match &workdir {
                Some(workdir) => entry
                    .path
                    .strip_prefix(workdir)
                    .map_or(entry.path.clone(), Path::to_path_buf),
                None => entry.path,
            };
            if let Some(side) = DeletedBy::from_stages(entry.ours.is_some(), entry.theirs.is_some())
            {
                deleted_in_conflict.push((path.clone(), side));
            }
            conflicted.push(path);
        }
        conflicted.sort();
        deleted_in_conflict.sort_by(|(a, _), (b, _)| a.cmp(b));

        HunkTallies {
            staged,
            unstaged,
            per_file: per_file.into_iter().collect(),
            unstaged_per_file: unstaged_per_file.into_iter().collect(),
            untracked,
            conflicted,
            deleted_in_conflict,
            changes,
        }
    }

    fn has_tracked_changes(&self) -> bool {
        let repo = self.repo.lock().expect("git repo lock");
        tracked_changes(&repo)
    }

    fn head_contents(&self, paths: &[&Path]) -> Vec<Option<String>> {
        let repo = self.repo.lock().expect("git repo lock");
        let Some(workdir) = repo.workdir() else {
            return vec![None; paths.len()];
        };
        let Some(tree) = repo.head().ok().and_then(|h| h.peel_to_tree().ok()) else {
            return vec![None; paths.len()];
        };
        paths
            .iter()
            .map(|path| {
                let rel = path.strip_prefix(workdir).ok()?;
                let entry = tree.get_path(rel).ok()?;
                let blob = entry.to_object(&repo).ok()?.peel_to_blob().ok()?;
                std::str::from_utf8(blob.content())
                    .ok()
                    .map(|text| LineEnding::normalize(text).into_owned())
            })
            .collect()
    }

    fn content_at(&self, sha: &str, path: &Path) -> Option<String> {
        let repo = self.repo.lock().expect("git repo lock");
        let workdir = repo.workdir()?;
        let rel = path.strip_prefix(workdir).ok()?;
        let oid = git2::Oid::from_str(sha).ok()?;
        let tree = repo.find_commit(oid).ok()?.tree().ok()?;
        let entry = tree.get_path(rel).ok()?;
        let blob = entry.to_object(&repo).ok()?.peel_to_blob().ok()?;
        std::str::from_utf8(blob.content())
            .ok()
            .map(|text| LineEnding::normalize(text).into_owned())
    }

    fn index_content(&self, path: &Path) -> Option<String> {
        let repo = self.repo.lock().expect("git repo lock");
        let workdir = repo.workdir()?;
        let rel = path.strip_prefix(workdir).ok()?;
        let text = index_blob_text(&repo, rel)?;
        Some(LineEnding::normalize(&text).into_owned())
    }

    fn rename_source(&self, path: &Path) -> Option<PathBuf> {
        let repo = self.repo.lock().expect("git repo lock");
        let workdir = repo.workdir()?.to_path_buf();
        let statuses = repo.statuses(Some(&mut rename_aware_status())).ok()?;

        statuses.iter().find_map(|entry| {
            let (abs, renamed_from) = entry_paths(&entry, &workdir)?;
            (abs == path).then_some(renamed_from).flatten()
        })
    }

    fn conflicted_paths(&self) -> Vec<PathBuf> {
        let repo = self.repo.lock().expect("git repo lock");
        conflicted_entries(&repo)
            .map(|entries| entries.into_iter().map(|e| e.path).collect())
            .unwrap_or_default()
    }

    fn conflict_stages(&self, path: &Path) -> Option<ConflictedFile> {
        let repo = self.repo.lock().expect("git repo lock");
        let target = abs_in_workdir(&repo, path);
        let entry = conflicted_entries(&repo)
            .ok()?
            .into_iter()
            .find(|e| e.path == target)?;

        Some(read_stages(&repo, entry))
    }

    fn mark_resolved(&self, path: &Path) -> Result<(), GitApplyError> {
        let repo = self.repo.lock().expect("git repo lock");
        let workdir = repo.workdir().map(Path::to_path_buf);
        let rel = workdir
            .as_deref()
            .and_then(|wd| path.strip_prefix(wd).ok())
            .unwrap_or(path);
        let mut index = repo.index().map_err(err_msg)?;
        // A held handle keeps the index it loaded first. Without this reload,
        // the write puts stale entries back over any index change made since
        // that load.
        index.read(false).map_err(err_msg)?;
        // `add_path` refuses a file the working tree no longer holds, so a
        // file gone from disk stages its deletion instead, as `git add` does.
        let gone = workdir.as_deref().is_some_and(|wd| {
            matches!(wd.join(rel).symlink_metadata(), Err(err) if err.kind() == io::ErrorKind::NotFound)
        });
        if gone {
            index.remove_path(rel).map_err(err_msg)?;
        } else {
            index.add_path(rel).map_err(err_msg)?;
        }
        index.write().map_err(err_msg)?;
        Ok(())
    }

    fn stage_tracked(&self) -> Result<usize, GitApplyError> {
        let repo = self.repo.lock().expect("git repo lock");
        let staged = {
            let mut opts = StatusOptions::new();
            opts.include_untracked(false);
            let tracked_unstaged = UNSTAGED
                .difference(Status::WT_NEW)
                .union(Status::WT_TYPECHANGE);
            repo.statuses(Some(&mut opts))
                .map_err(err_msg)?
                .iter()
                .filter(|entry| entry.status().intersects(tracked_unstaged))
                .count()
        };

        let mut index = repo.index().map_err(err_msg)?;
        // A held handle keeps the index it loaded first. Without this reload,
        // the write puts stale entries back over any index change made since
        // that load.
        index.read(false).map_err(err_msg)?;
        index.update_all(["*"], None).map_err(err_msg)?;
        index.write().map_err(err_msg)?;
        Ok(staged)
    }

    fn apply_to_index(&self, patch: &str) -> Result<(), GitApplyError> {
        let repo = self.repo.lock().expect("git repo lock");

        // The patch states no mode but the 100644 of a file it adds, so libgit2
        // writes the post-image entry at 100644. A mode header needs the blob
        // ids of an `index` line, which the patch builder does not have, so the
        // mode is read here and set after the apply.
        let rel = patch_target_path(patch);
        let stored = match rel {
            Some(rel) => stored_in_index(&repo, rel).map_err(err_msg)?,
            None => StoredAs::default(),
        };

        // The patch builder works in normalized text, and the apply compares
        // the pre-image byte for byte against the blob, so a blob committed
        // with CRLF needs its endings in the hunk. A patch that already
        // carries `\r\n`, as a conflict resolution's does, goes as written.
        let crlf = !patch.contains("\r\n") && stored.ending == LineEnding::Crlf;
        let crlf_patch;
        let patch = match crlf {
            true => {
                crlf_patch = with_crlf_hunk_lines(patch);
                crlf_patch.as_str()
            },
            false => patch,
        };

        let diff = Diff::from_buffer(patch.as_bytes()).map_err(err_msg)?;
        if let Err(err) = repo.apply(&diff, ApplyLocation::Index, None) {
            return Err(apply_error(&repo, patch, &err));
        }
        if let Some(rel) = rel {
            restore_index_mode(&repo, rel, stored.mode).map_err(err_msg)?;
        }
        Ok(())
    }

    fn commit_tree(&self, sha: &str) -> Option<BTreeMap<PathBuf, String>> {
        let repo = self.repo.lock().expect("git repo lock");
        let oid = git2::Oid::from_str(sha).ok()?;
        let commit = repo.find_commit(oid).ok()?;
        let tree = commit.tree().ok()?;

        let mut out: BTreeMap<PathBuf, String> = BTreeMap::new();
        let mut utf8_violation = false;
        tree.walk(git2::TreeWalkMode::PreOrder, |dir, entry| {
            if entry.kind() != Some(git2::ObjectType::Blob) {
                return git2::TreeWalkResult::Ok;
            }
            let name = match entry.name() {
                Ok(n) => n,
                Err(_) => return git2::TreeWalkResult::Ok,
            };
            let rel = if dir.is_empty() {
                PathBuf::from(name)
            } else {
                PathBuf::from(dir).join(name)
            };
            let blob = match entry.to_object(&repo).and_then(|o| o.peel_to_blob()) {
                Ok(b) => b,
                Err(_) => return git2::TreeWalkResult::Ok,
            };
            match std::str::from_utf8(blob.content()) {
                Ok(s) => {
                    out.insert(rel, s.to_string());
                    git2::TreeWalkResult::Ok
                },
                Err(_) => {
                    utf8_violation = true;
                    git2::TreeWalkResult::Abort
                },
            }
        })
        .ok()?;
        if utf8_violation {
            return None;
        }
        Some(out)
    }

    fn tree_oid(&self, sha: &str) -> Option<String> {
        let repo = self.repo.lock().expect("git repo lock");
        let oid = git2::Oid::from_str(sha).ok()?;
        Some(repo.find_commit(oid).ok()?.tree_id().to_string())
    }

    fn tree_with_updates(
        &self,
        base_sha: &str,
        updates: &[(PathBuf, Option<String>)],
    ) -> Result<String, GitApplyError> {
        let repo = self.repo.lock().expect("git repo lock");
        let commit = git2::Oid::from_str(base_sha)
            .and_then(|oid| repo.find_commit(oid))
            .map_err(err_msg)?;
        let base = commit.tree().map_err(err_msg)?;

        // The blobs are written before the builder runs because upsert takes an
        // oid, and a blob written for an update the builder then rejects is
        // unreferenced rather than wrong: git gc collects it.
        let mut builder = git2::build::TreeUpdateBuilder::new();
        let mut written = Vec::with_capacity(updates.len());
        for (path, content) in updates {
            match content {
                Some(content) => {
                    let stored = stored_in_commit(&repo, &commit, path).map_err(err_msg)?;
                    let mode = match stored.mode {
                        EXECUTABLE => git2::FileMode::BlobExecutable,
                        _ => git2::FileMode::Blob,
                    };

                    // An update arrives as normalized text, so a file stored
                    // with CRLF gets its endings back. A text that already
                    // carries `\r\n` goes as written.
                    let ending = match content.contains("\r\n") {
                        true => LineEnding::Lf,
                        false => stored.ending,
                    };
                    let content = ending.restore(content);
                    let blob = repo.blob(content.as_bytes()).map_err(err_msg)?;
                    written.push((path, blob, mode));
                },
                None => {
                    builder.remove(path);
                },
            }
        }
        for (path, blob, mode) in written {
            builder.upsert(path, blob, mode);
        }

        builder
            .create_updated(&repo, &base)
            .map(|oid| oid.to_string())
            .map_err(err_msg)
    }

    /// Reads only the blobs the tree diff names, so the cost tracks the
    /// commit's size rather than the repository's.
    ///
    /// A changed file that is not UTF-8 is left out rather than failing the
    /// whole call, so a commit touching a binary alongside source still yields
    /// the source. That is the divergence from [`Self::commit_tree`], which
    /// refuses any tree holding such a blob at all.
    fn changed_contents(
        &self,
        base: Option<&str>,
        new: &str,
    ) -> Option<Vec<(PathBuf, String, String)>> {
        let repo = self.repo.lock().expect("git repo lock");

        let new_tree = {
            let oid = git2::Oid::from_str(new).ok()?;
            repo.find_commit(oid).ok()?.tree().ok()?
        };
        let base_tree = match base {
            Some(base) => {
                let oid = git2::Oid::from_str(base).ok()?;
                Some(repo.find_commit(oid).ok()?.tree().ok()?)
            },
            None => None,
        };

        let mut opts = DiffOptions::new();
        opts.include_typechange(true);
        let diff = repo
            .diff_tree_to_tree(base_tree.as_ref(), Some(&new_tree), Some(&mut opts))
            .ok()?;

        // A side with no blob reads as empty, which is how an addition and a
        // deletion each become one entry rather than a shape of their own.
        let blob_text = |id: git2::Oid| -> Option<String> {
            if id.is_zero() {
                return Some(String::new());
            }
            let blob = repo.find_blob(id).ok()?;
            std::str::from_utf8(blob.content()).ok().map(str::to_string)
        };

        let mut out = Vec::new();
        for delta in diff.deltas() {
            let Some(rel) = delta.new_file().path().or_else(|| delta.old_file().path()) else {
                continue;
            };
            let (Some(before), Some(after)) = (
                blob_text(delta.old_file().id()),
                blob_text(delta.new_file().id()),
            ) else {
                continue;
            };
            if before != after {
                out.push((rel.to_path_buf(), before, after));
            }
        }
        Some(out)
    }

    fn parent_sha(&self, sha: &str) -> Option<String> {
        let repo = self.repo.lock().expect("git repo lock");
        let oid = git2::Oid::from_str(sha).ok()?;
        let commit = repo.find_commit(oid).ok()?;
        let parent = commit.parents().next()?;
        Some(parent.id().to_string())
    }

    fn parent_shas(&self, sha: &str) -> Vec<String> {
        let repo = self.repo.lock().expect("git repo lock");
        let Ok(oid) = git2::Oid::from_str(sha) else {
            return Vec::new();
        };
        let Ok(commit) = repo.find_commit(oid) else {
            return Vec::new();
        };
        commit.parents().map(|p| p.id().to_string()).collect()
    }

    fn log_commits(&self, after: Option<&str>, limit: usize) -> Vec<CommitInfo> {
        if limit == 0 {
            return Vec::new();
        }
        let repo = self.repo.lock().expect("git repo lock");
        let start_oid = match after {
            Some(sha) => {
                let Ok(oid) = git2::Oid::from_str(sha) else {
                    return Vec::new();
                };
                let Ok(commit) = repo.find_commit(oid) else {
                    return Vec::new();
                };
                match commit.parents().next() {
                    Some(p) => p.id(),
                    None => return Vec::new(),
                }
            },
            None => match repo.head().and_then(|h| h.peel_to_commit()) {
                Ok(c) => c.id(),
                Err(_) => return Vec::new(),
            },
        };

        walk_history(&repo, start_oid, WalkMode::FirstParent, None, limit)
    }

    fn log_from(&self, start_sha: &str, limit: usize) -> Vec<CommitInfo> {
        if limit == 0 {
            return Vec::new();
        }
        let repo = self.repo.lock().expect("git repo lock");
        let Ok(oid) = git2::Oid::from_str(start_sha) else {
            return Vec::new();
        };
        if repo.find_commit(oid).is_err() {
            return Vec::new();
        }
        walk_history(&repo, oid, WalkMode::FirstParent, None, limit)
    }

    fn log_range(&self, tip_sha: &str, exclude_sha: &str, limit: usize) -> Vec<CommitInfo> {
        if limit == 0 {
            return Vec::new();
        }
        let repo = self.repo.lock().expect("git repo lock");
        let resolve = |sha: &str| {
            let oid = git2::Oid::from_str(sha).ok()?;
            repo.find_commit(oid).ok()?;
            Some(oid)
        };
        let (Some(tip), Some(exclude)) = (resolve(tip_sha), resolve(exclude_sha)) else {
            return Vec::new();
        };

        walk_history(&repo, tip, WalkMode::FirstParent, Some(exclude), limit)
    }

    fn log_graph(&self, start_sha: &str, limit: usize) -> Vec<CommitInfo> {
        if limit == 0 {
            return Vec::new();
        }
        let repo = self.repo.lock().expect("git repo lock");
        let Ok(oid) = git2::Oid::from_str(start_sha) else {
            return Vec::new();
        };
        if repo.find_commit(oid).is_err() {
            return Vec::new();
        }

        walk_history(&repo, oid, WalkMode::FullGraph, None, limit)
    }

    fn resolve_rev(&self, rev: &str) -> Option<String> {
        let repo = self.repo.lock().expect("git repo lock");
        let object = repo.revparse_single(rev).ok()?;
        let commit = object.peel_to_commit().ok()?;
        Some(commit.id().to_string())
    }

    fn merge_base(&self, a: &str, b: &str) -> Option<String> {
        let a = git2::Oid::from_str(a).ok()?;
        let b = git2::Oid::from_str(b).ok()?;
        let repo = self.repo.lock().expect("git repo lock");
        repo.merge_base(a, b).ok().map(|oid| oid.to_string())
    }

    fn local_branches(&self) -> Vec<(String, String)> {
        let repo = self.repo.lock().expect("git repo lock");
        let Ok(branches) = repo.branches(Some(BranchType::Local)) else {
            return Vec::new();
        };
        branches
            .filter_map(|entry| branch_tip(&entry.ok()?.0))
            .collect()
    }

    fn remote_branches(&self) -> Vec<(String, String)> {
        let repo = self.repo.lock().expect("git repo lock");
        let Ok(branches) = repo.branches(Some(BranchType::Remote)) else {
            return Vec::new();
        };
        branches
            .filter_map(|entry| {
                let (branch, _) = entry.ok()?;
                match branch.get().symbolic_target_bytes() {
                    Some(_) => None,
                    None => branch_tip(&branch),
                }
            })
            .collect()
    }

    fn tags(&self) -> Vec<(String, String)> {
        let repo = self.repo.lock().expect("git repo lock");
        let Ok(names) = repo.tag_names(None) else {
            return Vec::new();
        };
        names
            .iter()
            .filter_map(|name| {
                let name = name.ok().flatten()?;
                let tag = repo.find_reference(&format!("refs/tags/{name}")).ok()?;
                let commit = tag.peel_to_commit().ok()?;
                Some((name.to_string(), commit.id().to_string()))
            })
            .collect()
    }

    fn head_branch(&self) -> Option<String> {
        let repo = self.repo.lock().expect("git repo lock");
        let head = repo.head().ok()?;
        if !head.is_branch() {
            return None;
        }
        head.shorthand().ok().map(|name| name.to_string())
    }

    fn upstream_divergence(&self) -> Option<(usize, usize)> {
        let repo = self.repo.lock().expect("git repo lock");
        let head = repo.head().ok()?;
        if !head.is_branch() {
            return None;
        }
        let local = head.target()?;
        let upstream_name = repo.branch_upstream_name(head.name().ok()?).ok()?;
        let upstream = repo.refname_to_id(upstream_name.as_str().ok()?).ok()?;
        repo.graph_ahead_behind(local, upstream).ok()
    }

    fn upstream_name(&self) -> Option<String> {
        let repo = self.repo.lock().expect("git repo lock");
        let head = repo.head().ok()?;
        if !head.is_branch() {
            return None;
        }
        let branch = repo
            .find_branch(head.shorthand().ok()?, BranchType::Local)
            .ok()?;
        let upstream = branch.upstream().ok()?;
        upstream.name().ok().flatten().map(str::to_string)
    }

    fn last_push_time(&self) -> Option<i64> {
        let repo = self.repo.lock().expect("git repo lock");
        let head = repo.head().ok()?;
        if !head.is_branch() {
            return None;
        }
        let upstream = repo.branch_upstream_name(head.name().ok()?).ok()?;
        let reflog = repo.reflog(upstream.as_str().ok()?).ok()?;

        // libgit2 lists a reflog newest first, so the first push entry is the
        // latest push.
        reflog
            .iter()
            .find(|entry| {
                entry
                    .message_bytes()
                    .is_some_and(|message| message.starts_with(PUSH_REFLOG_PREFIX))
            })
            .map(|entry| entry.committer().when().seconds())
    }

    fn divergence(&self, from: &str, to: &str) -> Option<(usize, usize)> {
        let repo = self.repo.lock().expect("git repo lock");
        let commit = |rev: &str| Some(repo.revparse_single(rev).ok()?.peel_to_commit().ok()?.id());
        repo.graph_ahead_behind(commit(from)?, commit(to)?).ok()
    }

    fn config_string(&self, key: &str) -> Option<String> {
        let repo = self.repo.lock().expect("git repo lock");
        repo.config().ok()?.get_string(key).ok()
    }

    fn change_line_stats(&self) -> ChangeLineStats {
        let repo = self.repo.lock().expect("git repo lock");
        // `None` diffs against the empty tree, which is all an unborn branch
        // has, so every staged file reads as added.
        let head_tree = repo.head().ok().and_then(|head| head.peel_to_tree().ok());

        let mut staged_opts = DiffOptions::new();
        staged_opts.context_lines(0);
        let staged = repo
            .diff_tree_to_index(head_tree.as_ref(), None, Some(&mut staged_opts))
            .map_or_else(
                |_| Vec::new(),
                |mut diff| {
                    let _ = diff.find_similar(Some(&mut rename_detection(false)));
                    per_file_lines(&diff)
                },
            );

        let mut unstaged_opts = DiffOptions::new();
        unstaged_opts
            .context_lines(0)
            .include_untracked(true)
            .recurse_untracked_dirs(true)
            .show_untracked_content(true);
        let unstaged = repo
            .diff_index_to_workdir(None, Some(&mut unstaged_opts))
            .map_or_else(
                |_| Vec::new(),
                |mut diff| {
                    let _ = diff.find_similar(Some(&mut rename_detection(true)));
                    per_file_lines(&diff)
                },
            );

        ChangeLineStats { staged, unstaged }
    }

    fn unstage_path(&self, path: &Path) -> Result<(), GitApplyError> {
        let repo = self.repo.lock().expect("git repo lock");
        let workdir = repo.workdir().map(Path::to_path_buf);
        let rel = workdir
            .as_deref()
            .and_then(|wd| path.strip_prefix(wd).ok())
            .unwrap_or(path);

        // An unborn branch has no commit to reset to. `None` takes the path out
        // of the index, which is what a reset does before the first commit.
        let head = match repo.head() {
            Ok(head) => Some(head.peel_to_commit().map_err(err_msg)?),
            Err(err) if err.code() == ErrorCode::UnbornBranch => None,
            Err(err) => return Err(err_msg(err)),
        };

        // The reset diffs and writes the index this handle loaded first. Without
        // this reload, the write puts stale entries back over any index change
        // made since that load.
        repo.index()
            .map_err(err_msg)?
            .read(false)
            .map_err(err_msg)?;
        repo.reset_default(head.as_ref().map(Commit::as_object), [rel])
            .map_err(err_msg)
    }

    fn amend_head(&self, tree_oid: &str, message: Option<&str>) -> Result<String, GitApplyError> {
        let repo = self.repo.lock().expect("git repo lock");
        let head = repo
            .head()
            .and_then(|h| h.peel_to_commit())
            .map_err(err_msg)?;
        let new_tree = git2::Oid::from_str(tree_oid)
            .and_then(|oid| repo.find_tree(oid))
            .map_err(err_msg)?;

        // The index goes first, so a refused write leaves the commit alone.
        head.tree()
            .and_then(|tree| carry_index(&repo, &tree, &new_tree))
            .map_err(err_msg)?;
        let new_id = head
            .amend(Some("HEAD"), None, None, None, message, Some(&new_tree))
            .map_err(err_msg)?;
        Ok(new_id.to_string())
    }

    fn rewrite_commit(
        &self,
        sha: &str,
        tree: &BTreeMap<PathBuf, String>,
        message: Option<&str>,
        descendants: &[String],
    ) -> Result<RewriteResult, GitApplyError> {
        let repo = self.repo.lock().expect("git repo lock");
        let target_oid = git2::Oid::from_str(sha).map_err(err_msg)?;
        let target = repo.find_commit(target_oid).map_err(err_msg)?;

        let new_tree_oid = tree::build_tree_from_map(&repo, tree).map_err(err_msg)?;
        let new_tree = repo.find_tree(new_tree_oid).map_err(err_msg)?;

        let parents: Vec<_> = target.parents().collect();
        let parent_refs: Vec<_> = parents.iter().collect();
        let msg = message.unwrap_or_else(|| target.message().unwrap_or(""));
        let author = target.author();
        let committer = target.committer();

        let rewritten = repo
            .commit(None, &author, &committer, msg, &new_tree, &parent_refs)
            .map_err(err_msg)?;

        let mut mapping: HashMap<String, String> = HashMap::new();
        mapping.insert(sha.to_string(), rewritten.to_string());
        let mut current = rewritten;

        for desc_sha in descendants {
            let desc_oid = git2::Oid::from_str(desc_sha).map_err(err_msg)?;
            let desc_commit = repo.find_commit(desc_oid).map_err(err_msg)?;
            let onto_commit = repo.find_commit(current).map_err(err_msg)?;

            let mut index = repo
                .cherrypick_commit(&desc_commit, &onto_commit, 0, None)
                .map_err(err_msg)?;
            if index.has_conflicts() {
                return BackendSnafu {
                    reason: format!("cherry-pick conflict at {desc_sha}"),
                }
                .fail();
            }
            let picked_tree_oid = index.write_tree_to(&repo).map_err(err_msg)?;
            let picked_tree = repo.find_tree(picked_tree_oid).map_err(err_msg)?;
            let new_id = repo
                .commit(
                    None,
                    &desc_commit.author(),
                    &desc_commit.committer(),
                    desc_commit.message().unwrap_or(""),
                    &picked_tree,
                    &[&onto_commit],
                )
                .map_err(err_msg)?;
            mapping.insert(desc_sha.clone(), new_id.to_string());
            current = new_id;
        }

        repo.reference("HEAD", current, true, "rewrite_commit")
            .map_err(err_msg)?;

        Ok(RewriteResult {
            new_head: current.to_string(),
            mapping,
        })
    }

    fn run_rebase(&self, onto: &str, todo: &[RebaseTodo]) -> Result<String, RebaseError> {
        let repo = self.repo.lock().expect("git repo lock");
        rebase::run_rebase(&repo, onto, todo)
    }

    fn cherry_pick_tree(
        &self,
        source_sha: &str,
        onto_sha: &str,
    ) -> Result<CherryPickOutcome, GitApplyError> {
        let repo = self.repo.lock().expect("git repo lock");
        rebase::cherry_pick_tree(&repo, source_sha, onto_sha)
    }

    fn create_commit(
        &self,
        parent_sha: Option<&str>,
        tree_oid: &str,
        message: &str,
        author_name: &str,
        author_email: &str,
    ) -> Result<String, GitApplyError> {
        let repo = self.repo.lock().expect("git repo lock");
        let tree = git2::Oid::from_str(tree_oid)
            .and_then(|oid| repo.find_tree(oid))
            .map_err(err_msg)?;
        let sig = git2::Signature::now(author_name, author_email).map_err(err_msg)?;
        let parent_commit = match parent_sha {
            Some(sha) => {
                let oid = git2::Oid::from_str(sha).map_err(err_msg)?;
                Some(repo.find_commit(oid).map_err(err_msg)?)
            },
            None => None,
        };
        let parents: Vec<&Commit<'_>> = parent_commit.as_ref().into_iter().collect();
        let new_id = repo
            .commit(None, &sig, &sig, message, &tree, &parents)
            .map_err(err_msg)?;
        Ok(new_id.to_string())
    }

    fn commit_index(&self, message: &str) -> Result<String, GitApplyError> {
        let mut repo = self.repo.lock().expect("git repo lock");
        // Read before HEAD's commit, which borrows the repository the read
        // needs mutably.
        let merge_heads = merge_heads(&mut repo);
        let mut index = repo.index().map_err(err_msg)?;
        // A held handle keeps the index it loaded first. Without this reload,
        // the commit misses what was staged since that load.
        index.read(false).map_err(err_msg)?;
        let tree_id = index.write_tree().map_err(err_msg)?;

        let head = repo.head().and_then(|head| head.peel_to_commit()).ok();
        let unchanged = match &head {
            Some(commit) => commit.tree_id() == tree_id,
            None => index.is_empty(),
        };
        if unchanged && merge_heads.is_empty() {
            return BackendSnafu {
                reason: "nothing staged",
            }
            .fail();
        }

        let sig = repo.signature().map_err(err_msg)?;
        let tree = repo.find_tree(tree_id).map_err(err_msg)?;
        let merged: Vec<Commit<'_>> = merge_heads
            .iter()
            .map(|oid| repo.find_commit(*oid))
            .collect::<Result<_, _>>()
            .map_err(err_msg)?;
        let parents: Vec<&Commit<'_>> = head.iter().chain(&merged).collect();
        let new_id = repo
            .commit(Some("HEAD"), &sig, &sig, message, &tree, &parents)
            .map_err(err_msg)?;
        if !merge_heads.is_empty() {
            repo.cleanup_state().map_err(err_msg)?;
        }
        Ok(new_id.to_string())
    }

    fn commit_message(&self, sha: &str) -> Option<String> {
        let repo = self.repo.lock().expect("git repo lock");
        let oid = git2::Oid::from_str(sha).ok()?;
        let commit = repo.find_commit(oid).ok()?;
        commit.message().ok().map(str::to_string)
    }

    fn amend_index(&self, message: &str) -> Result<String, GitApplyError> {
        let repo = self.repo.lock().expect("git repo lock");
        let Some(head) = repo.head().and_then(|head| head.peel_to_commit()).ok() else {
            return BackendSnafu {
                reason: "no commit to amend",
            }
            .fail();
        };

        let mut index = repo.index().map_err(err_msg)?;
        // A held handle keeps the index it loaded first. Without this reload,
        // the amend misses what was staged since that load.
        index.read(false).map_err(err_msg)?;
        let tree = {
            let tree_id = index.write_tree().map_err(err_msg)?;
            repo.find_tree(tree_id).map_err(err_msg)?
        };

        let sig = repo.signature().map_err(err_msg)?;
        let new_id = head
            .amend(
                Some("HEAD"),
                None,
                Some(&sig),
                None,
                Some(message),
                Some(&tree),
            )
            .map_err(err_msg)?;
        Ok(new_id.to_string())
    }

    fn stash_save(&self, message: Option<&str>, untracked: bool) -> Result<String, GitApplyError> {
        let mut repo = self.repo.lock().expect("git repo lock");
        let sig = repo.signature().map_err(err_msg)?;
        let flags = if untracked {
            StashFlags::INCLUDE_UNTRACKED
        } else {
            StashFlags::DEFAULT
        };
        match repo.stash_save2(&sig, message, Some(flags)) {
            Ok(oid) => Ok(oid.to_string()),
            Err(err) if err.code() == ErrorCode::NotFound => BackendSnafu {
                reason: "nothing to stash",
            }
            .fail(),
            Err(err) => Err(err_msg(err)),
        }
    }

    fn stash_list(&self) -> Vec<CommitInfo> {
        let mut repo = self.repo.lock().expect("git repo lock");
        let mut stashes = Vec::new();
        let walked = repo.stash_foreach(|_, message, oid| {
            stashes.push((message.to_string(), *oid));
            true
        });
        if walked.is_err() {
            return Vec::new();
        }

        stashes
            .into_iter()
            .filter_map(|(message, oid)| {
                let commit = repo.find_commit(oid).ok()?;
                let author = commit.author();
                let sha = oid.to_string();
                Some(CommitInfo {
                    short_sha: sha.chars().take(7).collect(),
                    sha,
                    summary: message,
                    author_name: author.name().unwrap_or_default().to_string(),
                    author_email: author.email().unwrap_or_default().to_string(),
                    time: commit.time().seconds(),
                    parents: Vec::new(),
                })
            })
            .collect()
    }

    fn stash_pop(&self, sha: &str, index: bool) -> Result<(), GitApplyError> {
        let mut repo = self.repo.lock().expect("git repo lock");
        let mut found = None;
        repo.stash_foreach(|position, _, oid| {
            if oid.to_string() == sha {
                found = Some(position);
            }
            found.is_none()
        })
        .map_err(err_msg)?;
        let Some(position) = found else {
            return BackendSnafu {
                reason: "no such stash",
            }
            .fail();
        };

        let mut opts = StashApplyOptions::new();
        if index {
            opts.reinstantiate_index();
        }
        repo.stash_pop(position, Some(&mut opts)).map_err(err_msg)
    }

    fn checkout_detached(&self, sha: &str) -> Result<(), GitApplyError> {
        let repo = self.repo.lock().expect("git repo lock");
        let oid = git2::Oid::from_str(sha).map_err(err_msg)?;
        let commit = repo.find_commit(oid).map_err(err_msg)?;

        checkout_commit(&repo, &commit)?;
        repo.set_head_detached(oid).map_err(err_msg)
    }

    fn checkout_ref(&self, name: &str) -> Result<(), GitApplyError> {
        let repo = self.repo.lock().expect("git repo lock");
        let full_name = format!("refs/heads/{name}");
        let commit = repo
            .find_reference(&full_name)
            .and_then(|branch| branch.peel_to_commit())
            .map_err(err_msg)?;

        checkout_commit(&repo, &commit)?;
        repo.set_head(&full_name).map_err(err_msg)
    }

    fn checkout_tracking_branch(&self, name: &str, upstream: &str) -> Result<(), GitApplyError> {
        let repo = self.repo.lock().expect("git repo lock");
        if repo.find_branch(name, BranchType::Local).is_ok() {
            return BackendSnafu {
                reason: format!("a branch named {name} already exists"),
            }
            .fail();
        }
        let commit = repo
            .find_branch(upstream, BranchType::Remote)
            .and_then(|branch| branch.get().peel_to_commit())
            .map_err(err_msg)?;
        // `set_upstream` maps the ref back to the remote that fetches it. A ref
        // no configured remote fetches fails here, before the tree moves.
        repo.branch_remote_name(&format!("refs/remotes/{upstream}"))
            .map_err(err_msg)?;

        checkout_commit(&repo, &commit)?;
        repo.branch(name, &commit, false)
            .and_then(|mut branch| branch.set_upstream(Some(upstream)))
            .and_then(|()| repo.set_head(&format!("refs/heads/{name}")))
            .map_err(err_msg)
    }

    fn set_branch_target(&self, name: &str, sha: &str) -> Result<(), GitApplyError> {
        let repo = self.repo.lock().expect("git repo lock");
        let oid = git2::Oid::from_str(sha).map_err(err_msg)?;
        repo.find_commit(oid).map_err(err_msg)?;

        repo.reference(&format!("refs/heads/{name}"), oid, true, "stoat: amend")
            .map(|_| ())
            .map_err(err_msg)
    }

    fn commit_file_changes(&self, sha: &str) -> Vec<CommitFileChange> {
        let repo = self.repo.lock().expect("git repo lock");
        let Ok(oid) = git2::Oid::from_str(sha) else {
            return Vec::new();
        };
        let Ok(commit) = repo.find_commit(oid) else {
            return Vec::new();
        };
        let Ok(new_tree) = commit.tree() else {
            return Vec::new();
        };
        let parent_tree = commit.parents().next().and_then(|p| p.tree().ok());

        let mut opts = DiffOptions::new();
        opts.include_typechange(true);
        let mut diff =
            match repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&new_tree), Some(&mut opts)) {
                Ok(d) => d,
                Err(_) => return Vec::new(),
            };
        // Before the indexed patch reads below, which read the delta list this
        // rewrites in place. Without it a commit that moves a file lists a
        // deletion beside an addition.
        let _ = diff.find_similar(Some(&mut rename_detection(false)));

        let deltas = diff.deltas();
        let mut out: Vec<CommitFileChange> = Vec::with_capacity(deltas.len());
        for (i, delta) in deltas.enumerate() {
            let rel_path = match delta.new_file().path().or_else(|| delta.old_file().path()) {
                Some(p) => p.to_path_buf(),
                None => continue,
            };
            out.push(delta_summary(&diff, i, rel_path, delta.status()));
        }
        out
    }

    /// One `diff_tree_to_tree` answers both, where the pair of calls it stands
    /// for walks the same two trees one after the other.
    ///
    /// Rename detection runs before either answer is read, so the contents
    /// name a moved file once, at its destination, against the content it
    /// moved from.
    ///
    /// A changed file that is not UTF-8 stays in the summary and is left out
    /// of the contents, which is what each call answers alone.
    fn commit_changes(&self, sha: &str) -> Option<CommitChanges> {
        let repo = self.repo.lock().expect("git repo lock");
        let oid = git2::Oid::from_str(sha).ok()?;
        let commit = repo.find_commit(oid).ok()?;
        let new_tree = commit.tree().ok()?;
        let parent_tree = commit.parents().next().and_then(|p| p.tree().ok());

        let mut opts = DiffOptions::new();
        opts.include_typechange(true);
        let mut diff = repo
            .diff_tree_to_tree(parent_tree.as_ref(), Some(&new_tree), Some(&mut opts))
            .ok()?;
        // Before the indexed patch reads below, which read the delta list this
        // rewrites in place.
        let _ = diff.find_similar(Some(&mut rename_detection(false)));

        // A side with no blob reads as empty, which is how an addition and a
        // deletion each become one entry rather than a shape of their own.
        let blob_text = |id: git2::Oid| -> Option<String> {
            if id.is_zero() {
                return Some(String::new());
            }
            let blob = repo.find_blob(id).ok()?;
            std::str::from_utf8(blob.content()).ok().map(str::to_string)
        };

        let deltas = diff.deltas();
        let mut summary: Vec<CommitFileChange> = Vec::with_capacity(deltas.len());
        let mut contents: Vec<(PathBuf, String, String)> = Vec::new();
        for (i, delta) in deltas.enumerate() {
            let Some(rel_path) = delta.new_file().path().or_else(|| delta.old_file().path()) else {
                continue;
            };
            let rel_path = rel_path.to_path_buf();

            if let (Some(before), Some(after)) = (
                blob_text(delta.old_file().id()),
                blob_text(delta.new_file().id()),
            ) && before != after
            {
                contents.push((rel_path.clone(), before, after));
            }
            summary.push(delta_summary(&diff, i, rel_path, delta.status()));
        }
        Some((summary, contents))
    }

    fn commit_first_path(&self, sha: &str) -> Option<PathBuf> {
        let repo = self.repo.lock().expect("git repo lock");
        let commit = git2::Oid::from_str(sha)
            .and_then(|oid| repo.find_commit(oid))
            .ok()?;
        let new_tree = commit.tree().ok()?;
        let parent_tree = commit.parents().next().and_then(|p| p.tree().ok());

        let mut opts = DiffOptions::new();
        opts.include_typechange(true);
        let mut diff = repo
            .diff_tree_to_tree(parent_tree.as_ref(), Some(&new_tree), Some(&mut opts))
            .ok()?;
        // Same pairing the full listing does, so both name a moved file at the
        // path it moved to rather than at the one it left.
        let _ = diff.find_similar(Some(&mut rename_detection(false)));

        // No patch is built, so no delta is diffed. The delta list alone is
        // what makes this cheap enough to run on the run loop.
        diff.deltas().find_map(|delta| {
            delta
                .new_file()
                .path()
                .or_else(|| delta.old_file().path())
                .map(Path::to_path_buf)
        })
    }

    fn blame(&self, path: &Path, at: Option<&str>) -> Option<FileBlame> {
        let repo = self.repo.lock().expect("git repo lock");
        let rel = repo
            .workdir()
            .and_then(|wd| path.strip_prefix(wd).ok())
            .unwrap_or(path);

        let mut opts = BlameOptions::new();
        if let Some(sha) = at {
            opts.newest_commit(git2::Oid::from_str(sha).ok()?);
        }
        let blame = repo.blame_file(rel, Some(&mut opts)).ok()?;

        let mut index: HashMap<git2::Oid, u32> = HashMap::new();
        let mut commits: Vec<BlameCommit> = Vec::new();
        let mut runs: Vec<BlameRun> = Vec::with_capacity(blame.len());
        for hunk in blame.iter().filter(|hunk| hunk.lines_in_hunk() > 0) {
            let oid = hunk.final_commit_id();
            let commit = match index.get(&oid) {
                Some(&commit) => commit,
                None => {
                    let found = repo.find_commit(oid).ok()?;
                    commits.push(BlameCommit {
                        info: commit_info(&found),
                        utc_offset_minutes: found.time().offset_minutes(),
                    });
                    let commit = commits.len() as u32 - 1;
                    index.insert(oid, commit);
                    commit
                },
            };

            // libgit2 counts both start lines from 1.
            runs.push(BlameRun {
                start_line: hunk.final_start_line() as u32 - 1,
                lines: hunk.lines_in_hunk() as u32,
                commit,
                commit_line: hunk.orig_start_line() as u32 - 1,
                commit_path: hunk.path().unwrap_or(rel).to_path_buf(),
            });
        }
        Some(FileBlame { runs, commits })
    }
}

/// Which edges a history walk follows.
enum WalkMode {
    /// First parents only, so a merge reads as a single row and the branch it
    /// merged stays hidden.
    ///
    /// The walk queue holds one commit at a time, because each pop enqueues
    /// only the first parent. The yield order is the first-parent chain
    /// whatever the sort mode, so this arm runs unsorted and streams lazily.
    FirstParent,
    /// Every parent, so a merge's side branches appear as commits of their own.
    ///
    /// This arm sorts topologically, which a graph layout needs to place a
    /// child above every parent it points at.
    FullGraph,
}

/// Walk history from `start`, newest first, yielding at most `limit` commits.
///
/// Shared by every log method on [`GitRepo`], which differ only in how they
/// pick the starting commit, which edges they follow, and whether they bound
/// the walk. A commit the walk cannot read is skipped rather than truncating
/// the rest of the history.
///
/// A `hide` sha bounds the walk. That commit and everything reachable from it
/// are skipped, which is how a range walk stops at a branch's fork point.
///
/// Cost follows `mode`. A [`WalkMode::FirstParent`] page costs O(`limit`) and
/// touches no commit past the ones it returns, so a paged listing stays fast
/// on a history of any depth. A [`WalkMode::FullGraph`] walk sorts
/// topologically, and libgit2 satisfies that sort only after it traverses
/// every commit reachable from `start`, so even a small `limit` pays for the
/// whole history.
fn walk_history(
    repo: &Repository,
    start: git2::Oid,
    mode: WalkMode,
    hide: Option<git2::Oid>,
    limit: usize,
) -> Vec<CommitInfo> {
    let mut walk = match repo.revwalk() {
        Ok(w) => w,
        Err(_) => return Vec::new(),
    };
    if matches!(mode, WalkMode::FullGraph) && walk.set_sorting(Sort::TOPOLOGICAL).is_err() {
        return Vec::new();
    }
    if matches!(mode, WalkMode::FirstParent) && walk.simplify_first_parent().is_err() {
        return Vec::new();
    }
    if walk.push(start).is_err() {
        return Vec::new();
    }
    if let Some(hide) = hide
        && walk.hide(hide).is_err()
    {
        return Vec::new();
    }

    // Cap the reserved capacity so callers passing `usize::MAX` as
    // "unbounded" don't trigger an allocation overflow. The Vec grows on
    // demand if the walk actually yields more rows.
    let mut out: Vec<CommitInfo> = Vec::with_capacity(limit.min(4096));
    for oid_res in walk.take(limit) {
        let Ok(oid) = oid_res else { continue };
        let Ok(commit) = repo.find_commit(oid) else {
            continue;
        };
        out.push(commit_info(&commit));
    }
    out
}

/// The row `commit` reports through the log walks and through a blame.
fn commit_info(commit: &Commit<'_>) -> CommitInfo {
    let sha = commit.id().to_string();
    let short_sha = sha.chars().take(7).collect();
    let summary = commit
        .summary()
        .ok()
        .flatten()
        .unwrap_or_default()
        .trim()
        .to_string();
    let author = commit.author();
    let author_name = author.name().unwrap_or_default().to_string();
    let author_email = author.email().unwrap_or_default().to_string();
    let time = commit.time().seconds();
    let parents = commit.parent_ids().map(|id| id.to_string()).collect();
    CommitInfo {
        sha,
        short_sha,
        summary,
        author_name,
        author_email,
        time,
        parents,
    }
}

/// Update the working tree and index to `commit`'s tree without moving HEAD.
///
/// Safe mode means libgit2 refuses the whole checkout when a tracked file
/// carries local modifications it would have to overwrite. HEAD is left for the
/// caller to move afterwards, so a refusal leaves the repository exactly as it
/// was rather than stranding HEAD at a commit the files do not match.
fn checkout_commit(repo: &Repository, commit: &Commit<'_>) -> Result<(), GitApplyError> {
    let mut opts = CheckoutBuilder::new();
    opts.safe();
    repo.checkout_tree(commit.as_object(), Some(&mut opts))
        .map_err(err_msg)
}

/// The short name and tip sha of `branch`, or `None` for a name that is not
/// UTF-8 or a tip that peels to no commit.
fn branch_tip(branch: &Branch<'_>) -> Option<(String, String)> {
    let name = branch.name().ok().flatten()?.to_string();
    let tip = branch.get().peel_to_commit().ok()?.id().to_string();
    Some((name, tip))
}

/// The branch whose tip is `sha`, as [`MergeState::head_name`] reads it, or
/// `None` when no branch points at it.
///
/// libgit2 lists loose refs before packed ones, so the least name is taken
/// rather than the first listed. A symbolic ref such as `origin/HEAD` is left
/// out, since it only aliases a branch that answers under its own name.
fn branch_at(repo: &Repository, sha: &str) -> Option<String> {
    let least_at = |kind| {
        repo.branches(Some(kind))
            .ok()?
            .filter_map(|entry| {
                let (branch, _) = entry.ok()?;
                match branch.get().symbolic_target_bytes() {
                    Some(_) => None,
                    None => branch_tip(&branch),
                }
            })
            .filter(|(_, tip)| tip == sha)
            .map(|(name, _)| name)
            .min()
    };
    least_at(BranchType::Local).or_else(|| least_at(BranchType::Remote))
}

/// Point the branch HEAD names at `commit`, or HEAD itself when it is
/// detached.
///
/// HEAD's symbolic target names its branch even before the branch's first
/// commit, so an unborn branch comes into being at `commit`.
fn move_head_to(repo: &Repository, commit: &Commit<'_>, reflog: &str) -> Result<(), GitApplyError> {
    let head = repo.find_reference("HEAD").map_err(err_msg)?;
    match head.symbolic_target().map_err(err_msg)? {
        Some(branch) => repo
            .reference(branch, commit.id(), true, reflog)
            .map(drop)
            .map_err(err_msg),
        None => repo.set_head_detached(commit.id()).map_err(err_msg),
    }
}

/// Rewrite `MERGE_MSG` to call the remote-tracking branch `name` what git
/// calls it.
///
/// libgit2 writes the branch's full ref, `refs/remotes/origin/topic`, where git
/// writes `origin/topic`. A clean merge commits under the message, and a
/// stopped merge keeps it for the commit that ends the merge.
fn shorten_remote_in_merge_msg(repo: &Repository, name: &str) -> Result<(), GitApplyError> {
    let message = repo.message().map_err(err_msg)?.replacen(
        &format!("'refs/remotes/{name}'"),
        &format!("'{name}'"),
        1,
    );
    fs::write(repo.path().join("MERGE_MSG"), message).map_err(|err| {
        BackendSnafu {
            reason: err.to_string(),
        }
        .build()
    })
}

/// The commits `MERGE_HEAD` names, in its order. Empty outside a merge.
fn merge_heads(repo: &mut Repository) -> Vec<git2::Oid> {
    let mut heads = Vec::new();
    // Outside a merge there is no MERGE_HEAD, which fails the walk, and the
    // empty list is that answer.
    let _ = repo.mergehead_foreach(|oid| {
        heads.push(*oid);
        true
    });
    heads
}

/// Whether the repository is paused mid-rebase, in any state a rebase leaves.
fn rebasing(repo: &Repository) -> bool {
    matches!(
        repo.state(),
        RepositoryState::Rebase | RepositoryState::RebaseInteractive | RepositoryState::RebaseMerge
    )
}

/// Whether a tracked file carries a change in the index or the working tree.
/// An untracked file does not count.
fn tracked_changes(repo: &Repository) -> bool {
    let mut opts = StatusOptions::new();
    opts.include_untracked(false);
    let Ok(statuses) = repo.statuses(Some(&mut opts)) else {
        return false;
    };
    statuses
        .iter()
        .any(|entry| entry.status().intersects(STAGED.union(UNSTAGED)))
}

fn err_msg(e: git2::Error) -> GitApplyError {
    BackendSnafu {
        reason: e.message().to_string(),
    }
    .build()
}

/// Builds the error for a failed index apply, widening libgit2's message with
/// the file the patch targets and the first preimage line that diverges from
/// the index.
///
/// libgit2 reports only "hunk at line N did not apply", which names neither
/// the file nor what it found there, so a report of the failure carries
/// nothing to diagnose from. The full patch is warn-logged instead of folded
/// into the reason, because callers put the reason in the one-line status bar
/// while the log can hold a complete repro.
fn apply_error(repo: &Repository, patch: &str, err: &git2::Error) -> GitApplyError {
    let reason = err.message();
    tracing::warn!(
        target: "stoat::git",
        reason,
        patch,
        "applying patch to index failed",
    );

    let Some(rel) = patch_target_path(patch) else {
        return BackendSnafu {
            reason: reason.to_string(),
        }
        .build();
    };

    let detail = apply_mismatch_detail(patch, index_blob_text(repo, rel).as_deref());
    BackendSnafu {
        reason: format!("{reason} ({}: {detail})", rel.display()),
    }
    .build()
}

/// What git stores of a file besides its text.
///
/// The staging keys hand over normalized text, which carries neither the mode
/// nor the line ends, so each write adds both. The default is a plain file with
/// LF line ends.
struct StoredAs {
    mode: u32,
    ending: LineEnding,
}

impl Default for StoredAs {
    fn default() -> Self {
        Self {
            mode: git2::FileMode::Blob.into(),
            ending: LineEnding::Lf,
        }
    }
}

/// How the index stores the file at `rel`, or how `git add` would store it when
/// it has no entry.
fn stored_in_index(repo: &Repository, rel: &Path) -> Result<StoredAs, git2::Error> {
    let entry = {
        let mut index = repo.index()?;
        // A held handle keeps the index it loaded first, and another process
        // sometimes rewrites the file after that load.
        index.read(false)?;
        staged_entry(&index, rel)
    };
    let stored = stored_as(repo, entry.map(|entry| (entry.mode, entry.id)), rel)?;
    Ok(stored.unwrap_or_default())
}

/// How `commit` stores the file at `rel`, or how `git add` would store it when
/// the commit lacks it.
///
/// A file that is gone from the disk too is one that the commit deletes, so the
/// first parent answers for it.
fn stored_in_commit(
    repo: &Repository,
    commit: &Commit<'_>,
    rel: &Path,
) -> Result<StoredAs, git2::Error> {
    let entry_in = |commit: &Commit<'_>| {
        let entry = commit.tree().ok()?.get_path(rel).ok()?;
        Some((entry.filemode() as u32, entry.id()))
    };
    let stored = match stored_as(repo, entry_in(commit), rel)? {
        Some(stored) => Some(stored),
        None => {
            let parent = commit.parent(0).ok();
            stored_as(repo, parent.as_ref().and_then(entry_in), rel)?
        },
    };
    Ok(stored.unwrap_or_default())
}

/// How git stores the file at `rel`, or `None` when neither `entry` nor the disk
/// holds it.
///
/// `entry` is the mode and the blob of the entry that a write replaces. A blob
/// with no line end does not tell the ending, so the file on disk gives it, and
/// a file with no entry takes both from there.
fn stored_as(
    repo: &Repository,
    entry: Option<(u32, git2::Oid)>,
    rel: &Path,
) -> Result<Option<StoredAs>, git2::Error> {
    if let Some((mode, id)) = entry
        && let Some(ending) = blob_ending(repo, id)
    {
        return Ok(Some(StoredAs { mode, ending }));
    }

    let added = added_entry(repo, rel)?;
    let ending = added
        .as_ref()
        .and_then(|added| blob_ending(repo, added.id))
        .unwrap_or_default();
    let mode = match (entry, added) {
        (Some((mode, _)), _) => mode,
        (None, Some(added)) if added.mode == EXECUTABLE => EXECUTABLE,
        // Text stored under a link's mode would read as the link's target.
        (None, Some(_)) => git2::FileMode::Blob.into(),
        (None, None) => return Ok(None),
    };
    Ok(Some(StoredAs { mode, ending }))
}

/// The entry that `git add` stores for the file at `rel`, or `None` when the
/// disk holds no such file. The index keeps what it has.
///
/// git decides the mode and the line ends by the attributes and the settings of
/// the repository, so it is asked for the entry.
fn added_entry(repo: &Repository, rel: &Path) -> Result<Option<IndexEntry>, git2::Error> {
    let mut index = repo.index()?;
    let entry = index
        .add_path(rel)
        .ok()
        .and_then(|()| staged_entry(&index, rel));
    // Every `Index` of one `Repository` is the same index in memory. Without a
    // forced reload the entry goes to disk with the next write.
    index.read(true)?;
    Ok(entry)
}

/// The ending of the lines in the blob `id`, or `None` when it holds no line end
/// or is not UTF-8.
fn blob_ending(repo: &Repository, id: git2::Oid) -> Option<LineEnding> {
    let blob = repo.find_blob(id).ok()?;
    let text = std::str::from_utf8(blob.content()).ok()?;
    text.contains('\n').then(|| LineEnding::detect(text))
}

/// `patch` with each hunk line ending in `\r\n`, for a blob that uses CRLF.
///
/// A line the no-newline marker follows keeps its `\n`, because the parser
/// strips exactly one byte from that line. The headers, the `@@` lines, and
/// the markers keep their own endings.
fn with_crlf_hunk_lines(patch: &str) -> String {
    let mut out = String::with_capacity(patch.len() + patch.len() / 8);
    let mut in_hunk = false;
    let mut lines = patch.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        if line.starts_with("@@ ") {
            in_hunk = true;
            out.push_str(line);
            continue;
        }

        let before_marker = lines.peek().is_some_and(|next| next.starts_with('\\'));
        match line.strip_suffix('\n') {
            Some(text) if in_hunk && !line.starts_with('\\') && !before_marker => {
                out.push_str(text);
                out.push_str("\r\n");
            },
            _ => out.push_str(line),
        }
    }
    out
}

/// The stage-0 entry of `index` at `rel`, or `None` when it holds no such entry.
///
/// A path that leaves the repository has none. git2 panics on such a path, so it
/// is never asked for one.
fn staged_entry(index: &Index, rel: &Path) -> Option<IndexEntry> {
    match rel.components().next()? {
        Component::Normal(_) => index.get_path(rel, 0),
        _ => None,
    }
}

/// Put `mode` back on the index entry at `rel` after an apply that wrote it at
/// 100644. An entry the apply removed stays removed.
fn restore_index_mode(repo: &Repository, rel: &Path, mode: u32) -> Result<(), git2::Error> {
    let mut index = repo.index()?;
    index.read(false)?;
    let Some(mut entry) = staged_entry(&index, rel) else {
        return Ok(());
    };
    if entry.mode == mode {
        return Ok(());
    }
    entry.mode = mode;
    index.add(&entry)?;
    index.write()
}

/// Give the index `to`'s entry for each path where `from` and `to` differ, and
/// leave every other entry as it is.
///
/// git writes a commit from its index. Once HEAD moves from `from` to `to`, an
/// index left on `from` reads as a staged change that takes the move back.
fn carry_index(
    repo: &Repository,
    from: &git2::Tree<'_>,
    to: &git2::Tree<'_>,
) -> Result<(), git2::Error> {
    let mut index = repo.index()?;
    // A held handle keeps the index it loaded first. Without this reload, the
    // write puts stale entries back over any index change made since that load.
    index.read(false)?;

    let diff = repo.diff_tree_to_tree(Some(from), Some(to), None)?;
    for delta in diff.deltas() {
        let Some(path) = delta_path(&delta) else {
            continue;
        };
        let file = delta.new_file();
        match delta.status() {
            Delta::Deleted => index.remove_path(&path)?,
            _ => index.add(&tree::index_entry(&path, file.id(), file.mode().into()))?,
        }
    }
    index.write()
}

/// The file a unified-diff patch targets, read from its `+++ b/<path>` header
/// and falling back to `--- a/<path>` when the new side is `/dev/null`.
///
/// Only handles the headers stoat itself emits in
/// `stoat::review_apply::patch`, which is the sole
/// source of the patches reaching the index.
fn patch_target_path(patch: &str) -> Option<&Path> {
    header_path(patch, "+++ ").or_else(|| header_path(patch, "--- "))
}

/// The path on the first `marker`-prefixed header line, with its `a/` or `b/`
/// prefix removed. [`None`] when no such header exists or when that side is
/// `/dev/null`, which marks the file as absent on that side rather than named.
///
/// Body lines can also start with `-` or `+`, so the first match wins. The
/// headers always precede the hunks.
fn header_path<'a>(patch: &'a str, marker: &str) -> Option<&'a Path> {
    let rest = patch.lines().find_map(|line| line.strip_prefix(marker))?;
    if rest == "/dev/null" {
        return None;
    }
    let rel = rest
        .strip_prefix("a/")
        .or_else(|| rest.strip_prefix("b/"))
        .unwrap_or(rest);
    Some(Path::new(rel))
}

/// Describes where `patch`'s preimage stops matching `index_text`, as the
/// parenthetical of an apply-failure reason.
///
/// Walks every `@@ -start,count` hunk and compares the context and `-` lines
/// against the index at the line numbers the hunk claims, reporting the first
/// divergence.
///
/// When nothing diverges the wording names no line at all. A patch whose text
/// matches can still be rejected over line endings, trailing whitespace, or a
/// mode change, and pointing at an innocent line would send the reader the
/// wrong way.
fn apply_mismatch_detail(patch: &str, index_text: Option<&str>) -> String {
    let Some(index_text) = index_text else {
        return "file not in index".to_string();
    };
    let index_lines: Vec<&str> = index_text.lines().collect();

    let mut idx = 0usize;
    let mut in_hunk = false;
    for line in patch.lines() {
        if let Some(start) = hunk_preimage_start(line) {
            idx = start.saturating_sub(1);
            in_hunk = true;
            continue;
        }
        if line.starts_with("diff --git") {
            in_hunk = false;
            continue;
        }
        if !in_hunk {
            continue;
        }

        let expected = match line.as_bytes().first() {
            Some(b' ' | b'-') => &line[1..],
            _ => continue,
        };
        let Some(actual) = index_lines.get(idx) else {
            return format!(
                "index ends at line {} but patch expects line {} to be {}",
                index_lines.len(),
                idx + 1,
                quoted_line(expected)
            );
        };
        if *actual != expected {
            return format!(
                "index line {} is {} but patch expects {}",
                idx + 1,
                quoted_line(actual),
                quoted_line(expected)
            );
        }
        idx += 1;
    }

    "patch preimage matches the index".to_string()
}

/// The 1-based preimage line a `@@ -start,count +start,count @@` header opens
/// at, or [`None`] for any other line.
fn hunk_preimage_start(line: &str) -> Option<usize> {
    let rest = line.strip_prefix("@@ -")?;
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// Quotes `text` for an error reason, truncating past [`QUOTED_LINE_MAX`]
/// characters so one long source line cannot crowd out the rest.
fn quoted_line(text: &str) -> String {
    match text.char_indices().nth(QUOTED_LINE_MAX) {
        Some((cut, _)) => format!("\"{}...\"", &text[..cut]),
        None => format!("\"{text}\""),
    }
}

/// The staged (stage 0) blob for `rel` as text, or [`None`] when the path is
/// absent from the index or its content is not valid UTF-8.
///
/// Takes the [`Repository`] directly rather than going through
/// [`GitRepo::index_content`], because the apply path already holds the repo
/// mutex and it is not reentrant.
///
/// Line terminators stay as the blob carries them, unlike
/// [`GitRepo::index_content`], which normalizes what it gets from here. The
/// apply path quotes this text back in a rejected-patch reason, so it must
/// describe the blob git applies against rather than the buffer's view of it.
fn index_blob_text(repo: &Repository, rel: &Path) -> Option<String> {
    let entry = staged_entry(&repo.index().ok()?, rel)?;
    let blob = repo.find_blob(entry.id).ok()?;
    std::str::from_utf8(blob.content()).ok().map(String::from)
}

/// Returns `path` unchanged when it is already absolute, otherwise joins
/// it onto the repo workdir so it lines up with the absolute paths that
/// [`conflicted_entries`] produces.
fn abs_in_workdir(repo: &Repository, path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    repo.workdir()
        .map(|wd| wd.join(path))
        .unwrap_or_else(|| path.to_path_buf())
}

/// One unmerged index entry, naming its three stage blobs without holding
/// their content.
///
/// A caller that only wants to know which files conflict stops here. Reading
/// the blobs is a separate step, [`read_stages`], because the conflict view
/// lists every file but opens one at a time.
struct ConflictEntry {
    /// Absolute, so it lines up with the paths the rest of this module hands
    /// out.
    path: PathBuf,
    /// `None` where that side has no entry, which is a file one side added.
    ancestor: Option<git2::Oid>,
    ours: Option<git2::Oid>,
    theirs: Option<git2::Oid>,
}

/// Every unmerged entry in the repository's on-disk index.
fn conflicted_entries(repo: &Repository) -> Result<Vec<ConflictEntry>, GitApplyError> {
    let workdir = repo.workdir().map(Path::to_path_buf);
    let index = repo.index().map_err(err_msg)?;
    let mut out = Vec::new();
    for conflict in index.conflicts().map_err(err_msg)? {
        let conflict = conflict.map_err(err_msg)?;
        let rel_bytes = conflict
            .ancestor
            .as_ref()
            .map(|e| e.path.clone())
            .or_else(|| conflict.our.as_ref().map(|e| e.path.clone()))
            .or_else(|| conflict.their.as_ref().map(|e| e.path.clone()))
            .unwrap_or_default();
        let rel = PathBuf::from(std::str::from_utf8(&rel_bytes).unwrap_or(""));
        let path = match &workdir {
            Some(wd) => wd.join(&rel),
            None => rel,
        };
        out.push(ConflictEntry {
            path,
            ancestor: conflict.ancestor.as_ref().map(|e| e.id),
            ours: conflict.our.as_ref().map(|e| e.id),
            theirs: conflict.their.as_ref().map(|e| e.id),
        });
    }
    Ok(out)
}

/// Read `entry`'s three stage blobs into a [`ConflictedFile`].
///
/// A stage is `None` where that side is absent or its blob is not valid
/// UTF-8, mirroring the cherry-pick path.
fn read_stages(repo: &Repository, entry: ConflictEntry) -> ConflictedFile {
    let blob = |oid: Option<git2::Oid>| oid.and_then(|oid| tree::read_blob(repo, oid));
    ConflictedFile {
        path: entry.path,
        ancestor: blob(entry.ancestor),
        ours: blob(entry.ours),
        theirs: blob(entry.theirs),
    }
}

/// Status options that report a moved file as one renamed entry on either side
/// of the index, rather than as a deletion paired with an addition.
fn rename_aware_status() -> StatusOptions {
    let mut opts = StatusOptions::new();
    opts.include_untracked(true)
        .recurse_untracked_dirs(true)
        .renames_head_to_index(true)
        .renames_index_to_workdir(true);
    opts
}

/// The summary row for the delta `index` names in `diff`.
///
/// The line counts come from that delta's own patch, which is the read that
/// makes a wide commit's summary cost what it does.
fn delta_summary(
    diff: &Diff<'_>,
    index: usize,
    rel_path: PathBuf,
    status: Delta,
) -> CommitFileChange {
    let kind = match status {
        Delta::Added => CommitFileChangeKind::Added,
        Delta::Deleted => CommitFileChangeKind::Deleted,
        Delta::Modified => CommitFileChangeKind::Modified,
        Delta::Renamed => CommitFileChangeKind::Renamed,
        Delta::Typechange => CommitFileChangeKind::TypeChange,
        _ => CommitFileChangeKind::Modified,
    };
    let (additions, deletions) = delta_line_stats(diff, index);

    CommitFileChange {
        rel_path,
        kind,
        additions,
        deletions,
    }
}

/// The lines the delta `index` names in `diff` adds and deletes, read off that
/// delta's own patch. A binary delta counts none.
fn delta_line_stats(diff: &Diff<'_>, index: usize) -> (u32, u32) {
    git2::Patch::from_diff(diff, index)
        .ok()
        .flatten()
        .and_then(|patch| patch.line_stats().ok())
        .map(|(_context, additions, deletions)| (additions as u32, deletions as u32))
        .unwrap_or((0, 0))
}

/// Each path `diff` touches with its added and deleted lines, sorted by path,
/// for [`GitRepo::change_line_stats`].
///
/// A delta names its new path, except a deletion, which has only an old one.
fn per_file_lines(diff: &Diff<'_>) -> Vec<(PathBuf, u32, u32)> {
    // Without typechange records, a file that turns into a symlink arrives as
    // a deletion and an addition of one path, so the two fold together here.
    let mut lines: BTreeMap<PathBuf, (u32, u32)> = BTreeMap::new();
    for (index, delta) in diff.deltas().enumerate() {
        let Some(path) = delta.new_file().path().or_else(|| delta.old_file().path()) else {
            continue;
        };
        let (added, deleted) = delta_line_stats(diff, index);
        let entry = lines.entry(path.to_path_buf()).or_default();
        entry.0 += added;
        entry.1 += deleted;
    }

    lines
        .into_iter()
        .map(|(path, (added, deleted))| (path, added, deleted))
        .collect()
}

/// Find options that pair a diff's deletions and additions back into renames.
///
/// `untracked` extends the pairing to files git has never seen, which a diff
/// only carries when it was built with untracked content shown.
fn rename_detection(untracked: bool) -> DiffFindOptions {
    let mut opts = DiffFindOptions::new();
    opts.renames(true).for_untracked(untracked);
    opts
}

/// The absolute path `entry` names, and the absolute path it moved from when
/// the entry is a rename.
///
/// [`StatusEntry::path`] reads the *old* side of a staged rename, so the
/// current path has to come off the entry's delta instead. Returns `None` for
/// an entry naming no path at all, such as one whose bytes are not UTF-8.
fn entry_paths(entry: &StatusEntry<'_>, workdir: &Path) -> Option<(PathBuf, Option<PathBuf>)> {
    let status = entry.status();
    let renamed = if status.intersects(Status::INDEX_RENAMED) {
        entry.head_to_index()
    } else if status.intersects(Status::WT_RENAMED) {
        entry.index_to_workdir()
    } else {
        None
    };

    match renamed {
        Some(delta) => Some((
            workdir.join(delta.new_file().path()?),
            delta.old_file().path().map(|old| workdir.join(old)),
        )),
        None => Some((workdir.join(entry.path().ok()?), None)),
    }
}

/// The index change that `status` records against HEAD, for an entry that
/// [`STAGED`] matches.
fn staged_kind(status: Status) -> StagedKind {
    if status.intersects(Status::INDEX_RENAMED) {
        StagedKind::Renamed
    } else if status.intersects(Status::INDEX_NEW) {
        StagedKind::Added
    } else if status.intersects(Status::INDEX_DELETED) {
        StagedKind::Deleted
    } else {
        StagedKind::Modified
    }
}

/// Hunks in `diff`, reporting each delta's path and its own count to `per_file`
/// along the way.
///
/// A hunk here is a run of changed lines, and two runs that only
/// whitespace-only context lines separate are one hunk. That is the grouping
/// the editor's gutter and change walk use. The diff options in `hunk_tallies`
/// merge every change in a file into one libgit2 hunk, so the lines between
/// two runs arrive as context lines, and the line callback reads them to tell
/// a blank separator from one that holds text.
///
/// A delta names its new path, except a deletion, which has only an old one.
/// A delta with no changed line reports nothing.
fn count_hunks(diff: &Diff<'_>, per_file: &mut dyn FnMut(PathBuf, usize)) -> usize {
    // Three callbacks share the walk's state, so it sits in cells.
    let held: RefCell<Option<(PathBuf, usize)>> = RefCell::new(None);
    let in_change = Cell::new(false);
    let counted = Cell::new(0);
    let _ = diff.foreach(
        &mut |delta, _| {
            if let Some((done, count)) = held.take()
                && count > 0
            {
                per_file(done, count);
            }
            let path = delta.new_file().path().or_else(|| delta.old_file().path());
            *held.borrow_mut() = path.map(|path| (path.to_path_buf(), 0));
            in_change.set(false);
            true
        },
        None,
        Some(&mut |_, _| {
            in_change.set(false);
            true
        }),
        Some(&mut |_, _, line| {
            match line.origin_value() {
                DiffLineType::Addition
                | DiffLineType::Deletion
                | DiffLineType::AddEOFNL
                | DiffLineType::DeleteEOFNL => {
                    if !in_change.replace(true) {
                        counted.set(counted.get() + 1);
                        if let Some((_, count)) = held.borrow_mut().as_mut() {
                            *count += 1;
                        }
                    }
                },
                DiffLineType::Context => {
                    if line
                        .content()
                        .iter()
                        .any(|byte| !byte.is_ascii_whitespace())
                    {
                        in_change.set(false);
                    }
                },
                DiffLineType::ContextEOFNL
                | DiffLineType::FileHeader
                | DiffLineType::HunkHeader
                | DiffLineType::Binary => {},
            }
            true
        }),
    );
    if let Some((done, count)) = held.take()
        && count > 0
    {
        per_file(done, count);
    }
    let mut total = counted.get();

    // An untracked file carries no hunk through the walk above, because the
    // diff was built without `show_untracked_content` and libgit2 reads no
    // content it was not asked for. Its whole content is the work, so it owes
    // one hunk when it holds bytes and none when it is empty. The sizes come
    // off the deltas, which is metadata the diff already holds.
    for delta in diff.deltas() {
        if delta.status() != Delta::Untracked || delta.new_file().size() == 0 {
            continue;
        }
        let Some(path) = delta.new_file().path().map(Path::to_path_buf) else {
            continue;
        };
        total += 1;
        per_file(path, 1);
    }
    total
}

/// How each delta of `diff`, a diff of HEAD against the working tree, stands
/// against HEAD, sorted by path with one entry per path.
///
/// `per_file` holds the hunks [`count_hunks`] read off the same diff, and
/// `unstaged` the paths the working tree changes over the index. A delta with
/// no hunk keeps an entry only as a move, an untracked file, or a new file,
/// since those kinds stand for a change with no line. A mode change or a
/// changed binary file keeps none.
fn file_changes(
    diff: &Diff<'_>,
    per_file: &BTreeMap<PathBuf, usize>,
    unstaged: &BTreeSet<PathBuf>,
) -> Vec<FileChange> {
    let similarities = rename_similarities(diff);
    let mut changes: Vec<FileChange> = diff
        .deltas()
        .filter_map(|delta| {
            let path = delta_path(&delta)?;
            let kind = match delta.status() {
                Delta::Added => FileKind::New,
                Delta::Untracked => FileKind::Untracked,
                Delta::Deleted => FileKind::Deleted,
                Delta::Renamed => FileKind::Moved {
                    from: delta.old_file().path()?.to_path_buf(),
                    similarity: similarities.get(&path).copied().unwrap_or(100),
                },
                Delta::Modified | Delta::Typechange | Delta::Conflicted | Delta::Copied => {
                    FileKind::Modified
                },
                Delta::Unmodified | Delta::Ignored | Delta::Unreadable => return None,
            };
            let holds_no_line = matches!(
                kind,
                FileKind::Moved { .. } | FileKind::Untracked | FileKind::New
            );
            (holds_no_line || per_file.contains_key(&path)).then(|| FileChange {
                unstaged: unstaged.contains(&path),
                path,
                kind,
            })
        })
        .collect();
    // libgit2 splits a change of a path's type into a deletion and an addition
    // of the one path, and a lookup by path needs one entry.
    changes.sort_by(|a, b| a.path.cmp(&b.path));
    changes.dedup_by(|a, b| a.path == b.path);
    changes
}

/// How alike each renamed delta of `diff` is to the file it left, in percent,
/// under the delta's new path.
///
/// git2 has no accessor for a delta's similarity, so the number comes from the
/// `similarity index N%` line that libgit2 writes into a rename's patch header.
/// A header-only print reads no blob, and a diff with no rename skips it.
fn rename_similarities(diff: &Diff<'_>) -> BTreeMap<PathBuf, u8> {
    let mut similarities = BTreeMap::new();
    if !diff.deltas().any(|delta| delta.status() == Delta::Renamed) {
        return similarities;
    }
    let _ = diff.print(DiffFormat::PatchHeader, |delta, _, line| {
        if delta.status() == Delta::Renamed
            && line.origin_value() == DiffLineType::FileHeader
            && let Some(path) = delta.new_file().path()
            && let Some(percent) = similarity_percent(line.content())
        {
            similarities.insert(path.to_path_buf(), percent);
        }
        true
    });
    similarities
}

/// The percent in the `similarity index N%` line of the patch header `header`.
fn similarity_percent(header: &[u8]) -> Option<u8> {
    let header = std::str::from_utf8(header).ok()?;
    let (_, rest) = header.split_once("similarity index ")?;
    let (percent, _) = rest.split_once('%')?;
    percent.parse().ok()
}

/// The repo-relative path that `delta` names.
///
/// A delta names its new path. A deletion has no new path, so it names its old
/// one.
fn delta_path(delta: &DiffDelta<'_>) -> Option<PathBuf> {
    delta
        .new_file()
        .path()
        .or_else(|| delta.old_file().path())
        .map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::{LocalGit, QUOTED_LINE_MAX, apply_mismatch_detail, patch_target_path};
    use crate::{
        CherryPickOutcome, CommitFileChangeKind, FileBlame, GitApplyError, GitHost, GitRepo,
        MergeOutcome, MergeState, RebaseTodo, RebaseTodoOp, StagedKind,
    };
    use git2::{
        BranchType, Commit, Oid, Repository, RepositoryInitOptions, RepositoryState, Signature,
        Time, build::CheckoutBuilder,
    };
    use std::{
        collections::BTreeMap,
        fs::Permissions,
        os::unix::fs::{PermissionsExt, symlink},
        path::{Path, PathBuf},
        sync::Arc,
    };
    use tempfile::TempDir;

    const NAMED_SIDES: &str = "--- a/a.rs\n+++ b/a.rs\n";

    fn patch(header: &str, body: &str) -> String {
        format!("diff --git a/a.rs b/a.rs\n{header}@@ -1,2 +1,2 @@\n{body}")
    }

    #[test]
    fn target_path_reads_the_new_side() {
        assert_eq!(
            patch_target_path(&patch(NAMED_SIDES, "")),
            Some(Path::new("a.rs"))
        );
    }

    #[test]
    fn target_path_falls_back_to_old_side_for_deletion() {
        assert_eq!(
            patch_target_path(&patch("--- a/gone.rs\n+++ /dev/null\n", "")),
            Some(Path::new("gone.rs"))
        );
    }

    #[test]
    fn target_path_reads_new_side_for_addition() {
        assert_eq!(
            patch_target_path(&patch("--- /dev/null\n+++ b/new.rs\n", "")),
            Some(Path::new("new.rs"))
        );
    }

    #[test]
    fn target_path_none_without_headers() {
        assert_eq!(patch_target_path("not a patch"), None);
    }

    #[test]
    fn mismatch_detail_names_first_diverging_line() {
        let patch = patch(NAMED_SIDES, " one\n-two\n+TWO\n");
        assert_eq!(
            apply_mismatch_detail(&patch, Some("one\nother\n")),
            "index line 2 is \"other\" but patch expects \"two\""
        );
    }

    #[test]
    fn mismatch_detail_counts_from_the_hunk_header() {
        let patch =
            format!("diff --git a/a.rs b/a.rs\n{NAMED_SIDES}@@ -4,1 +4,1 @@\n-four\n+FOUR\n");
        assert_eq!(
            apply_mismatch_detail(&patch, Some("a\nb\nc\nd\n")),
            "index line 4 is \"d\" but patch expects \"four\""
        );
    }

    #[test]
    fn mismatch_detail_reports_short_index() {
        let patch = patch(NAMED_SIDES, " one\n-two\n+TWO\n");
        assert_eq!(
            apply_mismatch_detail(&patch, Some("one\n")),
            "index ends at line 1 but patch expects line 2 to be \"two\""
        );
    }

    #[test]
    fn mismatch_detail_reports_missing_file() {
        assert_eq!(
            apply_mismatch_detail(&patch(NAMED_SIDES, "-x\n"), None),
            "file not in index"
        );
    }

    #[test]
    fn mismatch_detail_claims_no_line_when_preimage_matches() {
        let patch = patch(NAMED_SIDES, " one\n-two\n+TWO\n");
        assert_eq!(
            apply_mismatch_detail(&patch, Some("one\ntwo\n")),
            "patch preimage matches the index"
        );
    }

    #[test]
    fn mismatch_detail_ignores_added_lines() {
        let patch = patch(NAMED_SIDES, "+added\n one\n");
        assert_eq!(
            apply_mismatch_detail(&patch, Some("one\n")),
            "patch preimage matches the index"
        );
    }

    #[test]
    fn mismatch_detail_truncates_long_lines() {
        let long = "x".repeat(QUOTED_LINE_MAX + 10);
        let patch = patch(NAMED_SIDES, &format!("-{long}\n"));
        assert_eq!(
            apply_mismatch_detail(&patch, Some("short\n")),
            format!(
                "index line 1 is \"short\" but patch expects \"{}...\"",
                "x".repeat(QUOTED_LINE_MAX)
            )
        );
    }

    /// A repo with three commits on `main`, returned oldest-sha first.
    ///
    /// The initial branch is pinned rather than left to libgit2, whose default
    /// comes from the ambient git config and would otherwise make the branch
    /// assertions depend on whoever runs the tests.
    fn seeded_repo() -> (TempDir, Repository, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let repo = {
            let mut opts = RepositoryInitOptions::new();
            opts.initial_head("main");
            Repository::init_opts(dir.path(), &opts).unwrap()
        };

        let sig = Signature::now("test", "t@t").unwrap();
        let mut shas: Vec<String> = Vec::new();
        for content in ["one", "two", "three"] {
            std::fs::write(dir.path().join("a.txt"), content).unwrap();
            let tree = {
                let mut index = repo.index().unwrap();
                index.add_path(Path::new("a.txt")).unwrap();
                index.write().unwrap();
                repo.find_tree(index.write_tree().unwrap()).unwrap()
            };

            let parent = shas
                .last()
                .map(|sha| repo.find_commit(Oid::from_str(sha).unwrap()).unwrap());
            let parents: Vec<_> = parent.iter().collect();
            let oid = repo
                .commit(Some("HEAD"), &sig, &sig, content, &tree, &parents)
                .unwrap();
            shas.push(oid.to_string());
        }

        (dir, repo, shas)
    }

    fn discover(dir: &TempDir) -> Arc<dyn GitRepo> {
        LocalGit::new().discover(dir.path()).unwrap()
    }

    /// Commit `contents` on top of HEAD, adding every named path to the index.
    /// On an unborn branch the commit is the root commit.
    fn commit_files(repo: &Repository, dir: &TempDir, files: &[(&str, &[u8])]) -> String {
        let sig = Signature::now("test", "t@t").unwrap();
        for (name, bytes) in files {
            std::fs::write(dir.path().join(name), bytes).unwrap();
        }
        let tree = {
            let mut index = repo.index().unwrap();
            for (name, _) in files {
                index.add_path(Path::new(name)).unwrap();
            }
            index.write().unwrap();
            repo.find_tree(index.write_tree().unwrap()).unwrap()
        };
        let parent = repo.head().ok().map(|head| head.peel_to_commit().unwrap());
        let parents: Vec<_> = parent.iter().collect();
        repo.commit(Some("HEAD"), &sig, &sig, "add", &tree, &parents)
            .unwrap()
            .to_string()
    }

    /// Every entry of the tree `oid` names, as `(path, blob oid)`.
    fn entries(repo: &Repository, oid: &str) -> BTreeMap<PathBuf, String> {
        let tree = repo.find_tree(Oid::from_str(oid).unwrap()).unwrap();
        let mut out = BTreeMap::new();
        tree.walk(git2::TreeWalkMode::PreOrder, |dir, entry| {
            if entry.kind() == Some(git2::ObjectType::Blob) {
                let name = entry.name().expect("the fixture writes utf-8 names");
                let rel = if dir.is_empty() {
                    PathBuf::from(name)
                } else {
                    PathBuf::from(dir).join(name)
                };
                out.insert(rel, entry.id().to_string());
            }
            git2::TreeWalkResult::Ok
        })
        .unwrap();
        out
    }

    /// `commit_tree` refuses a tree holding anything that is not UTF-8, which is
    /// why amend and reword cannot run in a repository carrying a font. Updating
    /// a tree by oid never reads the blob it does not name, so the binary rides
    /// through untouched.
    #[test]
    fn tree_with_updates_keeps_a_binary_blob_it_does_not_name() {
        let (dir, repo, _) = seeded_repo();
        let binary = [0u8, 159, 146, 150];
        let base = commit_files(&repo, &dir, &[("font.ttf", &binary), ("b.txt", b"keep")]);
        let git = discover(&dir);

        assert_eq!(
            git.commit_tree(&base),
            None,
            "reading the tree as text refuses it, which is the fault this avoids",
        );

        let oid = git
            .tree_with_updates(
                &base,
                &[(PathBuf::from("b.txt"), Some("edited".to_string()))],
            )
            .expect("the update writes a tree");

        let blob = {
            let tree = repo.find_tree(Oid::from_str(&oid).unwrap()).unwrap();
            let entry = tree.get_path(Path::new("font.ttf")).unwrap();
            repo.find_blob(entry.id()).unwrap().content().to_vec()
        };
        assert_eq!(
            blob, binary,
            "the blob nothing named came through as it was"
        );
    }

    /// The cost of the old shape was re-hashing every blob in the tree. What
    /// makes the new one cheap is that an entry the updates do not name keeps
    /// the oid it already had, so this pins the oids rather than the contents.
    #[test]
    fn tree_with_updates_leaves_every_unnamed_entry_at_its_own_oid() {
        let (dir, repo, _) = seeded_repo();
        let base = commit_files(&repo, &dir, &[("b.txt", b"keep"), ("c.txt", b"also keep")]);
        let git = discover(&dir);
        let before = entries(&repo, &git.tree_oid(&base).expect("the commit has a tree"));

        let after = entries(
            &repo,
            &git.tree_with_updates(
                &base,
                &[(PathBuf::from("b.txt"), Some("edited".to_string()))],
            )
            .expect("the update writes a tree"),
        );

        assert_eq!(
            after
                .iter()
                .filter(|(path, oid)| before.get(*path) != Some(*oid))
                .map(|(path, _)| path.clone())
                .collect::<Vec<_>>(),
            vec![PathBuf::from("b.txt")],
            "only the named path got a new blob",
        );
        assert_eq!(
            after.keys().collect::<Vec<_>>(),
            before.keys().collect::<Vec<_>>(),
            "and the tree still holds the same paths",
        );
    }

    /// An update replaces a file's contents only, so the mode the base tree
    /// gives each path carries through an amend.
    #[test]
    fn tree_with_updates_keeps_an_executable_mode() {
        let (dir, repo, _) = seeded_repo();
        let script = dir.path().join("run.sh");
        std::fs::write(&script, b"echo old\n").unwrap();
        std::fs::set_permissions(&script, Permissions::from_mode(0o755)).unwrap();
        let base = commit_files(&repo, &dir, &[("run.sh", b"echo old\n")]);
        let git = discover(&dir);

        let oid = git
            .tree_with_updates(
                &base,
                &[
                    (PathBuf::from("run.sh"), Some("echo new\n".to_string())),
                    (PathBuf::from("a.txt"), Some("edited".to_string())),
                ],
            )
            .expect("the update writes a tree");

        let tree = repo.find_tree(Oid::from_str(&oid).unwrap()).unwrap();
        let mode = |path: &str| tree.get_path(Path::new(path)).unwrap().filemode();
        assert_eq!(
            (mode("run.sh"), mode("a.txt")),
            (0o100755, 0o100644),
            "the script stays executable and the plain file stays plain",
        );
    }

    /// An amend hands over normalized text, so a blob committed with CRLF gets
    /// its endings back rather than turning every line to LF.
    #[test]
    fn tree_with_updates_keeps_a_crlf_blob_crlf() {
        let (dir, repo, _) = seeded_repo();
        let base = commit_files(&repo, &dir, &[("a.rs", b"one\r\ntwo\r\n")]);
        let git = discover(&dir);

        let oid = git
            .tree_with_updates(
                &base,
                &[(PathBuf::from("a.rs"), Some("one\nTWO\n".to_string()))],
            )
            .expect("the update writes a tree");

        let blob = {
            let tree = repo.find_tree(Oid::from_str(&oid).unwrap()).unwrap();
            let entry = tree.get_path(Path::new("a.rs")).unwrap();
            repo.find_blob(entry.id()).unwrap().content().to_vec()
        };
        assert_eq!(blob, b"one\r\nTWO\r\n");
    }

    /// A path that the base tree lacks joins as `git add` stores the file on
    /// disk. A file that the base commit deletes comes back as the commit before
    /// holds it.
    #[test]
    fn tree_with_updates_gives_a_joining_path_its_mode_and_endings() {
        let (dir, repo, _) = seeded_repo();
        let [gone, added] = ["gone.sh", "added.sh"].map(|name| dir.path().join(name));
        std::fs::write(&gone, b"one\r\n").unwrap();
        std::fs::set_permissions(&gone, Permissions::from_mode(0o755)).unwrap();
        let held = commit_files(&repo, &dir, &[("gone.sh", b"one\r\n")]);

        let git = discover(&dir);
        let base = {
            let updates = [(PathBuf::from("gone.sh"), None)];
            let tree = git.tree_with_updates(&held, &updates).unwrap();
            git.create_commit(Some(&held), &tree, "drop", "test", "t@t")
                .unwrap()
        };
        std::fs::rename(&gone, &added).unwrap();

        let updates =
            ["gone.sh", "added.sh"].map(|path| (PathBuf::from(path), Some("two\n".to_string())));
        let oid = git
            .tree_with_updates(&base, &updates)
            .expect("the update writes a tree");

        let tree = repo.find_tree(Oid::from_str(&oid).unwrap()).unwrap();
        let stored = ["gone.sh", "added.sh"].map(|path| {
            let entry = tree.get_path(Path::new(path)).unwrap();
            let blob = repo.find_blob(entry.id()).unwrap();
            (entry.filemode(), blob.content().to_vec())
        });
        assert_eq!(stored, [(); 2].map(|()| (0o100755, b"two\r\n".to_vec())));
        assert_eq!(
            git.index_content(&added),
            None,
            "the index should not take the file"
        );
    }

    /// A conflict resolved by deleting a file, and a rebased pick over a commit
    /// that removed one, both need a path taken out rather than blanked.
    #[test]
    fn tree_with_updates_removes_the_path_a_none_names() {
        let (dir, repo, _) = seeded_repo();
        let base = commit_files(&repo, &dir, &[("b.txt", b"keep"), ("gone.txt", b"bye")]);
        let git = discover(&dir);

        let oid = git
            .tree_with_updates(&base, &[(PathBuf::from("gone.txt"), None)])
            .expect("the update writes a tree");

        assert_eq!(
            entries(&repo, &oid).keys().cloned().collect::<Vec<_>>(),
            vec![PathBuf::from("a.txt"), PathBuf::from("b.txt")],
            "the removed path is gone and the rest is untouched",
        );
    }

    /// The oid is what a caller carries in place of the whole tree, so it has to
    /// name the tree the commit actually has.
    #[test]
    fn tree_oid_names_the_commits_own_tree() {
        let (dir, repo, shas) = seeded_repo();
        let git = discover(&dir);

        let commit = repo.find_commit(Oid::from_str(&shas[2]).unwrap()).unwrap();
        assert_eq!(
            git.tree_oid(&shas[2]),
            Some(commit.tree_id().to_string()),
            "the oid is the commit's tree",
        );
        assert_eq!(git.tree_oid("nope"), None, "an unknown sha names no tree");
    }

    /// A pick used to read its merged tree out as text, which skipped every
    /// blob that was not UTF-8 and so took the file out of the commit the
    /// rebase then wrote. Carrying the tree by oid never reads the blob at all.
    #[test]
    fn a_pick_keeps_a_binary_blob_in_its_tree() {
        let (dir, repo, shas) = seeded_repo();
        let binary = [0u8, 159, 146, 150];
        let with_font = commit_files(&repo, &dir, &[("font.ttf", &binary)]);
        let git = discover(&dir);

        let outcome = git
            .cherry_pick_tree(&with_font, &shas[1])
            .expect("adding a file applies cleanly onto an older commit");
        let CherryPickOutcome::Clean { tree, .. } = outcome else {
            panic!("the pick adds a path neither side touched, so it is clean");
        };

        let picked = {
            let tree = repo.find_tree(Oid::from_str(&tree).unwrap()).unwrap();
            let entry = tree
                .get_path(Path::new("font.ttf"))
                .expect("the picked tree still holds the file the commit added");
            repo.find_blob(entry.id()).unwrap().content().to_vec()
        };
        assert_eq!(picked, binary, "and holds it byte for byte");
    }

    /// Commit a tree holding exactly `files` over `parents`, whatever the
    /// parents hold.
    fn commit_shape(repo: &Repository, parents: &[&Commit<'_>], files: &[(&str, &str)]) -> Oid {
        let map: BTreeMap<PathBuf, String> = files
            .iter()
            .map(|(path, text)| (PathBuf::from(path), text.to_string()))
            .collect();
        let tree = repo
            .find_tree(super::tree::build_tree_from_map(repo, &map).unwrap())
            .unwrap();
        let sig = Signature::now("test", "t@t").unwrap();
        repo.commit(None, &sig, &sig, "shape", &tree, parents)
            .unwrap()
    }

    /// The tree libgit2's three-way merge writes for a pick of `source` onto
    /// `onto`.
    fn merged_tree(repo: &Repository, source: Oid, onto: Oid) -> Oid {
        let source = repo.find_commit(source).unwrap();
        let onto = repo.find_commit(onto).unwrap();
        repo.cherrypick_commit(&source, &onto, 0, None)
            .unwrap()
            .write_tree_to(repo)
            .unwrap()
    }

    /// A pick whose changed paths `onto` still holds as the parent had them
    /// skips the merge, and so does a modification `onto` already carries. The
    /// tree it builds is the tree the merge writes, from both pick entry
    /// points.
    #[test]
    fn a_pick_onto_paths_it_can_settle_builds_the_merges_tree() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let parent = {
            let files = [
                ("src/a.rs", "a\n"),
                ("src/deep/b.rs", "b\n"),
                ("c.txt", "c\n"),
                ("d.txt", "d\n"),
            ];
            repo.find_commit(commit_shape(&repo, &[], &files)).unwrap()
        };
        let source = commit_shape(
            &repo,
            &[&parent],
            &[
                ("src/a.rs", "a\n"),
                ("src/deep/b.rs", "B\n"),
                ("src/new.rs", "new\n"),
                ("d.txt", "d\n"),
            ],
        );
        let onto = commit_shape(
            &repo,
            &[&parent],
            &[
                ("src/a.rs", "A\n"),
                ("src/deep/b.rs", "B\n"),
                ("c.txt", "c\n"),
                ("d.txt", "D\n"),
            ],
        );
        let merged = merged_tree(&repo, source, onto);
        let git = discover(&dir);

        let built = super::rebase::changed_path_tree(
            &repo,
            &repo.find_commit(source).unwrap(),
            &repo.find_commit(onto).unwrap(),
        );
        let picked = match git.cherry_pick_tree(&source.to_string(), &onto.to_string()) {
            Ok(CherryPickOutcome::Clean { tree, .. }) => Some(tree),
            _ => None,
        };
        let todo = [RebaseTodo {
            op: RebaseTodoOp::Pick,
            sha: source.to_string(),
            message: String::new(),
        }];
        let rebased = git
            .run_rebase(&onto.to_string(), &todo)
            .ok()
            .and_then(|head| git.tree_oid(&head));

        assert_eq!(
            (built, picked, rebased),
            (
                Some(merged),
                Some(merged.to_string()),
                Some(merged.to_string())
            ),
        );
    }

    /// Every change `onto` does not hold as the parent had it takes the merge:
    /// a third text for a modified file, a file turned into a directory, a
    /// rename whose source `onto` deleted, and an addition under a name `onto`
    /// holds as a file. A root commit has no parent to diff against.
    #[test]
    fn a_pick_its_changed_paths_cannot_settle_takes_the_merge() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        let shapes: [[&[(&str, &str)]; 3]; 4] = [
            [&[("a.rs", "a\n")], &[("a.rs", "b\n")], &[("a.rs", "c\n")]],
            [
                &[("x", "x\n")],
                &[("x/y", "y\n")],
                &[("x", "x\n"), ("z", "z\n")],
            ],
            [&[("a.rs", "a\n")], &[("b.rs", "a\n")], &[("c.rs", "c\n")]],
            [
                &[("d/x.rs", "x\n")],
                &[("d/x.rs", "x\n"), ("d/y.rs", "y\n")],
                &[("d", "d\n")],
            ],
        ];

        let mut answers: Vec<Option<Oid>> = shapes
            .iter()
            .map(|[parent, source, onto]| {
                let parent = repo.find_commit(commit_shape(&repo, &[], parent)).unwrap();
                let source = repo.find_commit(commit_shape(&repo, &[&parent], source));
                let onto = repo.find_commit(commit_shape(&repo, &[&parent], onto));
                super::rebase::changed_path_tree(&repo, &source.unwrap(), &onto.unwrap())
            })
            .collect();
        let root = repo
            .find_commit(commit_shape(&repo, &[], &[("a.rs", "a\n")]))
            .unwrap();
        answers.push(super::rebase::changed_path_tree(&repo, &root, &root));

        assert_eq!(answers, vec![None; 5]);
    }

    /// The amend walk used to read the whole HEAD tree as text before it could
    /// rewrite one path, so a repository holding a font refused every amend
    /// with nothing rewritten. Building the tree from the one path it changes
    /// never reads the rest.
    #[test]
    fn an_amend_over_a_tree_holding_a_binary_blob_keeps_the_blob() {
        let (dir, repo, _) = seeded_repo();
        let binary = [0u8, 159, 146, 150];
        let head = commit_files(&repo, &dir, &[("font.ttf", &binary), ("b.txt", b"before")]);
        let git = discover(&dir);

        assert_eq!(
            git.commit_tree(&head),
            None,
            "reading the tree as text refuses it, which is what blocked the amend",
        );

        let tree = git
            .tree_with_updates(
                &head,
                &[(PathBuf::from("b.txt"), Some("after".to_string()))],
            )
            .expect("the amended tree builds from the one path it changes");
        let amended = git.amend_head(&tree, None).expect("the amend commits");

        let entries = {
            let tree = repo.find_commit(Oid::from_str(&amended).unwrap()).unwrap();
            let tree = tree.tree().unwrap();
            let blob = |name: &str| {
                let entry = tree.get_path(Path::new(name)).expect("the path survived");
                repo.find_blob(entry.id()).unwrap().content().to_vec()
            };
            (blob("font.ttf"), blob("b.txt"))
        };
        assert_eq!(
            entries,
            (binary.to_vec(), b"after".to_vec()),
            "the binary rode through untouched and the named path was rewritten",
        );
    }

    #[test]
    fn resolve_rev_reads_branches_shas_and_expressions() {
        let (dir, _repo, shas) = seeded_repo();
        let git = discover(&dir);

        assert_eq!(git.resolve_rev("main").as_deref(), Some(shas[2].as_str()));
        assert_eq!(
            git.resolve_rev(&shas[0][..7]).as_deref(),
            Some(shas[0].as_str())
        );
        assert_eq!(git.resolve_rev("HEAD~1").as_deref(), Some(shas[1].as_str()));
        assert_eq!(git.resolve_rev("nope"), None);
    }

    #[test]
    fn log_from_includes_the_start_and_stops_at_the_root() {
        let (dir, _repo, shas) = seeded_repo();
        let git = discover(&dir);

        let walked: Vec<String> = git
            .log_from(&shas[1], 10)
            .into_iter()
            .map(|c| c.sha)
            .collect();
        assert_eq!(walked, [shas[1].clone(), shas[0].clone()]);
        assert!(git.log_from(&"0".repeat(40), 10).is_empty());
    }

    #[test]
    fn parent_shas_reports_both_sides_of_a_merge() {
        let (dir, repo, shas) = seeded_repo();
        let sig = Signature::now("test", "t@t").unwrap();
        let commit_at = |sha: &str| repo.find_commit(Oid::from_str(sha).unwrap()).unwrap();

        // Committed with no ref to update, so `main` stays at shas[2] and the
        // merge is reachable only by the sha the test holds.
        let side = {
            let root = commit_at(&shas[0]);
            let tree = root.tree().unwrap();
            repo.commit(None, &sig, &sig, "side", &tree, &[&root])
                .unwrap()
                .to_string()
        };
        let merge = {
            let (mainline, branch) = (commit_at(&shas[2]), commit_at(&side));
            let tree = mainline.tree().unwrap();
            repo.commit(None, &sig, &sig, "merge", &tree, &[&mainline, &branch])
                .unwrap()
                .to_string()
        };

        let git = discover(&dir);
        assert_eq!(
            git.parent_shas(&merge),
            [shas[2].clone(), side],
            "mainline first"
        );
        assert_eq!(git.parent_shas(&shas[1]), [shas[0].clone()]);
        assert!(
            git.parent_shas(&shas[0]).is_empty(),
            "a root has no parents"
        );
        assert!(git.parent_shas(&"0".repeat(40)).is_empty());
    }

    #[test]
    fn log_range_lists_only_what_a_merge_brought_in() {
        let (dir, repo, shas) = seeded_repo();
        let sig = Signature::now("test", "t@t").unwrap();
        let commit_at = |sha: &str| repo.find_commit(Oid::from_str(sha).unwrap()).unwrap();

        // A two-commit branch forked from the root, so the walk from its tip
        // would run into mainline history if the exclude did not bound it.
        let mut branch: Vec<String> = Vec::new();
        for message in ["f1", "f2"] {
            let parent = match branch.last() {
                Some(sha) => commit_at(sha),
                None => commit_at(&shas[0]),
            };
            let tree = parent.tree().unwrap();
            let sha = repo
                .commit(None, &sig, &sig, message, &tree, &[&parent])
                .unwrap()
                .to_string();
            branch.push(sha);
        }
        let merge = {
            let (mainline, tip) = (commit_at(&shas[2]), commit_at(&branch[1]));
            let tree = mainline.tree().unwrap();
            repo.commit(None, &sig, &sig, "merge", &tree, &[&mainline, &tip])
                .unwrap()
                .to_string()
        };

        let git = discover(&dir);
        let parents = git.parent_shas(&merge);
        let walked: Vec<String> = git
            .log_range(&parents[1], &parents[0], 10)
            .into_iter()
            .map(|c| c.sha)
            .collect();
        assert_eq!(
            walked,
            [branch[1].clone(), branch[0].clone()],
            "the fork point bounds the walk"
        );

        let unknown = "0".repeat(40);
        assert!(git.log_range(&unknown, &shas[2], 10).is_empty());
        assert!(git.log_range(&branch[1], &unknown, 10).is_empty());
        assert!(git.log_range(&branch[1], &shas[2], 0).is_empty());
    }

    #[test]
    fn merge_base_is_the_nearest_shared_commit() {
        let (dir, repo, shas) = seeded_repo();
        let sig = Signature::now("test", "t@t").unwrap();
        let commit_at = |sha: &str| repo.find_commit(Oid::from_str(sha).unwrap()).unwrap();

        // Committed with no ref to update, so `side` forks from shas[1] while
        // `main` stays at shas[2], and `orphan` shares no history with either.
        let side = {
            let fork = commit_at(&shas[1]);
            let tree = fork.tree().unwrap();
            repo.commit(None, &sig, &sig, "side", &tree, &[&fork])
                .unwrap()
                .to_string()
        };
        let orphan = {
            let tree = commit_at(&shas[0]).tree().unwrap();
            repo.commit(None, &sig, &sig, "orphan", &tree, &[])
                .unwrap()
                .to_string()
        };

        let git = discover(&dir);
        assert_eq!(
            [
                git.merge_base(&shas[2], &side),
                git.merge_base(&shas[1], &shas[2]),
                git.merge_base(&shas[2], &orphan),
                git.merge_base(&shas[2], &"0".repeat(40)),
            ],
            [Some(shas[1].clone()), Some(shas[1].clone()), None, None],
            "a fork, an ancestor, a separate root, an unknown sha",
        );
    }

    #[test]
    fn log_graph_reaches_the_commits_a_first_parent_walk_hides() {
        let (dir, repo, shas) = seeded_repo();
        let sig = Signature::now("test", "t@t").unwrap();
        let commit_at = |sha: &str| repo.find_commit(Oid::from_str(sha).unwrap()).unwrap();

        let side = {
            let root = commit_at(&shas[0]);
            let tree = root.tree().unwrap();
            repo.commit(None, &sig, &sig, "side", &tree, &[&root])
                .unwrap()
                .to_string()
        };
        let merge = {
            let (mainline, branch) = (commit_at(&shas[2]), commit_at(&side));
            let tree = mainline.tree().unwrap();
            repo.commit(None, &sig, &sig, "merge", &tree, &[&mainline, &branch])
                .unwrap()
                .to_string()
        };

        let git = discover(&dir);
        let first_parent: Vec<String> = git
            .log_from(&merge, 10)
            .into_iter()
            .map(|c| c.sha)
            .collect();
        assert!(
            !first_parent.contains(&side),
            "the side branch stays hidden from a first-parent walk"
        );

        let mut graph: Vec<String> = git
            .log_graph(&merge, 10)
            .into_iter()
            .map(|c| c.sha)
            .collect();
        graph.sort();
        let mut expected = vec![
            merge,
            side,
            shas[2].clone(),
            shas[1].clone(),
            shas[0].clone(),
        ];
        expected.sort();
        assert_eq!(graph, expected, "every commit reachable, each exactly once");

        assert!(git.log_graph(&"0".repeat(40), 10).is_empty());
    }

    #[test]
    fn head_branch_follows_attachment() {
        let (dir, repo, shas) = seeded_repo();
        let git = discover(&dir);
        assert_eq!(git.head_branch().as_deref(), Some("main"));

        repo.set_head_detached(Oid::from_str(&shas[0]).unwrap())
            .unwrap();
        assert_eq!(git.head_branch(), None, "a detached HEAD names no branch");
    }

    #[test]
    fn local_branches_pairs_every_branch_with_its_tip() {
        let (dir, repo, shas) = seeded_repo();
        let root = repo.find_commit(Oid::from_str(&shas[0]).unwrap()).unwrap();
        repo.branch("feature", &root, false).unwrap();

        let mut branches = discover(&dir).local_branches();
        branches.sort();
        assert_eq!(
            branches,
            [
                ("feature".to_string(), shas[0].clone()),
                ("main".to_string(), shas[2].clone()),
            ]
        );
    }

    /// HEAD's branch counts the commits it holds past its upstream and the
    /// upstream's commits it lacks, and a branch that tracks no upstream
    /// reports none.
    #[test]
    fn upstream_divergence_counts_both_sides_of_a_fork() {
        let (dir, repo, shas) = seeded_repo();
        let no_upstream = discover(&dir).upstream_divergence();
        track_forked_upstream(&repo, &shas);

        assert_eq!(
            (no_upstream, discover(&dir).upstream_divergence()),
            (None, Some((1, 2))),
        );
    }

    /// HEAD's branch names the upstream it tracks by its short name, and a
    /// branch that tracks none or a detached HEAD names none.
    #[test]
    fn upstream_name_reads_the_tracked_branch_short_name() {
        let (dir, repo, shas) = seeded_repo();
        let untracked = discover(&dir).upstream_name();
        track_forked_upstream(&repo, &shas);
        let tracked = discover(&dir).upstream_name();
        repo.set_head_detached(Oid::from_str(&shas[2]).unwrap())
            .unwrap();

        assert_eq!(
            (untracked, tracked, discover(&dir).upstream_name()),
            (None, Some("origin/main".to_string()), None),
        );
    }

    /// The last push is the newest push entry of the upstream's reflog. A
    /// later fetch entry is no push, and a branch with no upstream, an
    /// upstream never pushed to, and a detached HEAD have no last push.
    #[test]
    fn last_push_time_reads_the_newest_push_entry_of_the_upstream_reflog() {
        let (dir, repo, shas) = seeded_repo();
        let no_upstream = discover(&dir).last_push_time();
        track_forked_upstream(&repo, &shas);
        let never_pushed = discover(&dir).last_push_time();

        let tip = repo.refname_to_id("refs/remotes/origin/main").unwrap();
        let at = |seconds| Signature::new("test", "t@t", &Time::new(seconds, 0)).unwrap();
        let mut reflog = repo.reflog("refs/remotes/origin/main").unwrap();
        reflog
            .append(tip, &at(1_700_000_000), Some("update by push"))
            .unwrap();
        reflog
            .append(tip, &at(1_700_000_500), Some("update by push"))
            .unwrap();
        reflog
            .append(tip, &at(1_700_000_900), Some("fetch origin: fast-forward"))
            .unwrap();
        reflog.write().unwrap();
        let pushed = discover(&dir).last_push_time();

        repo.set_head_detached(Oid::from_str(&shas[2]).unwrap())
            .unwrap();

        assert_eq!(
            (
                no_upstream,
                never_pushed,
                pushed,
                discover(&dir).last_push_time()
            ),
            (None, None, Some(1_700_000_500), None),
        );
    }

    /// Each side counts the commits it holds that the other lacks, whatever
    /// names the two revisions, and a name that resolves to no commit has no
    /// answer.
    #[test]
    fn divergence_counts_each_side_of_two_revisions() {
        let (dir, repo, shas) = seeded_repo();
        track_forked_upstream(&repo, &shas);
        let git = discover(&dir);

        assert_eq!(
            (
                git.divergence("HEAD", "origin/main"),
                git.divergence("origin/main", "main"),
                git.divergence(&shas[0], "main"),
                git.divergence("main", "nope"),
            ),
            (Some((1, 2)), Some((2, 1)), Some((0, 2)), None),
        );
    }

    /// A key reads the repository's setting with its section and variable in
    /// any case, and a key no config file sets has no answer.
    #[test]
    fn config_string_reads_the_repository_config() {
        let (dir, repo, _) = seeded_repo();
        repo.config()
            .unwrap()
            .set_str("checkout.defaultRemote", "fork")
            .unwrap();
        let git = discover(&dir);

        assert_eq!(
            [
                git.config_string("checkout.defaultRemote"),
                git.config_string("CHECKOUT.defaultremote"),
                git.config_string("remote.fork.url"),
            ],
            [Some("fork".to_string()), Some("fork".to_string()), None],
        );
    }

    /// Make `main` track `origin/main`, which sits two commits past the fork
    /// at `shas[1]`, so `main` is one commit ahead and two behind.
    fn track_forked_upstream(repo: &Repository, shas: &[String]) {
        let fork = repo.find_commit(Oid::from_str(&shas[1]).unwrap()).unwrap();
        let sig = Signature::now("test", "t@t").unwrap();
        let tree = fork.tree().unwrap();
        let theirs = [1, 2].iter().fold(fork, |parent, n| {
            let message = format!("theirs {n}");
            let oid = repo
                .commit(None, &sig, &sig, &message, &tree, &[&parent])
                .unwrap();
            repo.find_commit(oid).unwrap()
        });
        repo.reference("refs/remotes/origin/main", theirs.id(), false, "seed")
            .unwrap();
        repo.remote("origin", "https://example.invalid/repo.git")
            .unwrap();
        let mut config = repo.config().unwrap();
        config.set_str("branch.main.remote", "origin").unwrap();
        config
            .set_str("branch.main.merge", "refs/heads/main")
            .unwrap();
    }

    /// A remote branch and a tag each pair with the commit they name, an
    /// annotated tag through its tag object. The remote's symbolic HEAD names
    /// a branch the list already holds, and a tag of a tree names no commit,
    /// so both are left out.
    #[test]
    fn remote_branches_and_tags_pair_each_ref_with_its_commit() {
        let (dir, repo, shas) = seeded_repo();
        let commit = |at: usize| repo.find_commit(Oid::from_str(&shas[at]).unwrap()).unwrap();
        let sig = Signature::now("test", "t@t").unwrap();
        repo.reference("refs/remotes/origin/main", commit(1).id(), false, "seed")
            .unwrap();
        repo.reference_symbolic(
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
            false,
            "seed",
        )
        .unwrap();
        repo.tag_lightweight("v0", commit(0).as_object(), false)
            .unwrap();
        repo.tag("v1", commit(2).as_object(), &sig, "release", false)
            .unwrap();
        repo.tag_lightweight("tree", commit(2).tree().unwrap().as_object(), false)
            .unwrap();

        let git = discover(&dir);
        let sorted = |mut refs: Vec<(String, String)>| {
            refs.sort();
            refs
        };
        assert_eq!(
            (sorted(git.remote_branches()), sorted(git.tags())),
            (
                vec![("origin/main".to_string(), shas[1].clone())],
                vec![
                    ("v0".to_string(), shas[0].clone()),
                    ("v1".to_string(), shas[2].clone()),
                ],
            ),
        );
    }

    #[test]
    fn checkout_detached_rewrites_the_working_tree() {
        let (dir, _repo, shas) = seeded_repo();
        let git = discover(&dir);
        let tracked = dir.path().join("a.txt");

        git.checkout_detached(&shas[0]).unwrap();
        assert_eq!(std::fs::read_to_string(&tracked).unwrap(), "one");
        assert_eq!(git.resolve_rev("HEAD").as_deref(), Some(shas[0].as_str()));
        assert_eq!(git.head_branch(), None);
    }

    #[test]
    fn checkout_ref_returns_to_the_branch_tip() {
        let (dir, _repo, shas) = seeded_repo();
        let git = discover(&dir);
        let tracked = dir.path().join("a.txt");

        git.checkout_detached(&shas[0]).unwrap();
        git.checkout_ref("main").unwrap();
        assert_eq!(std::fs::read_to_string(&tracked).unwrap(), "three");
        assert_eq!(git.head_branch().as_deref(), Some("main"));
    }

    /// The new branch starts at the remote branch's tip and tracks it, and
    /// HEAD and the working tree follow it.
    #[test]
    fn checkout_tracking_branch_creates_a_branch_tracking_the_remote_one() {
        let (dir, repo, shas) = seeded_repo();
        seed_remote_topic(&repo, &shas[0], true);
        let git = discover(&dir);

        git.checkout_tracking_branch("topic", "origin/topic")
            .unwrap();
        assert_eq!(
            (
                git.local_branches(),
                git.head_branch(),
                git.upstream_name(),
                std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            ),
            (
                vec![
                    ("main".to_string(), shas[2].clone()),
                    ("topic".to_string(), shas[0].clone()),
                ],
                Some("topic".to_string()),
                Some("origin/topic".to_string()),
                "one".to_string(),
            ),
        );
    }

    /// A taken name, a missing upstream, a ref no configured remote fetches,
    /// and a local edit the checkout would overwrite each refuse the tracking
    /// checkout, and leave the branches, HEAD, and the working tree alone.
    #[test]
    fn a_refused_tracking_checkout_changes_nothing() {
        let attempt = |name: &str, upstream: &str, configured: bool, text: &str| {
            let (dir, repo, shas) = seeded_repo();
            seed_remote_topic(&repo, &shas[0], configured);
            let tracked = dir.path().join("a.txt");
            std::fs::write(&tracked, text).unwrap();
            let git = discover(&dir);

            let refused = git.checkout_tracking_branch(name, upstream).is_err();
            let branches: Vec<String> = git
                .local_branches()
                .into_iter()
                .map(|(name, _)| name)
                .collect();
            let text = std::fs::read_to_string(&tracked).unwrap();
            (refused, branches, git.head_branch(), text)
        };
        let unchanged = |text: &str| {
            (
                true,
                vec!["main".to_string()],
                Some("main".to_string()),
                text.to_string(),
            )
        };

        assert_eq!(
            [
                attempt("main", "origin/topic", true, "three"),
                attempt("topic", "origin/nope", true, "three"),
                attempt("topic", "origin/topic", false, "three"),
                attempt("topic", "origin/topic", true, "local edit"),
            ],
            [
                unchanged("three"),
                unchanged("three"),
                unchanged("three"),
                unchanged("local edit"),
            ],
        );
    }

    /// Point `refs/remotes/origin/topic` at `sha`, and configure `origin` to
    /// fetch it when `configured`.
    fn seed_remote_topic(repo: &Repository, sha: &str, configured: bool) {
        repo.reference(
            "refs/remotes/origin/topic",
            Oid::from_str(sha).unwrap(),
            false,
            "seed",
        )
        .unwrap();
        if configured {
            repo.remote("origin", "https://example.invalid/repo.git")
                .unwrap();
        }
    }

    #[test]
    fn checkout_refuses_over_a_dirty_tracked_file() {
        let (dir, _repo, shas) = seeded_repo();
        let git = discover(&dir);
        let tracked = dir.path().join("a.txt");
        std::fs::write(&tracked, "local edit").unwrap();

        assert!(git.checkout_detached(&shas[0]).is_err());
        assert_eq!(
            std::fs::read_to_string(&tracked).unwrap(),
            "local edit",
            "a refused checkout must not overwrite the edit"
        );
        assert_eq!(
            git.resolve_rev("HEAD").as_deref(),
            Some(shas[2].as_str()),
            "a refused checkout must not move HEAD"
        );
    }

    #[test]
    fn checkout_ref_rejects_an_unknown_branch() {
        let (dir, _repo, shas) = seeded_repo();
        let git = discover(&dir);

        assert!(git.checkout_ref("nope").is_err());
        assert_eq!(git.head_branch().as_deref(), Some("main"));
        assert_eq!(git.resolve_rev("HEAD").as_deref(), Some(shas[2].as_str()));
    }

    /// A staged edit commits on the branch HEAD is attached to, under the
    /// repository's identity, and the branch moves to the new commit.
    #[test]
    fn commit_index_commits_the_staged_edit_on_the_branch() {
        let (dir, repo, shas) = seeded_repo();
        let git = discover(&dir);
        let sha = commit_staged_edit(&git, &repo, &dir, "feat: four").unwrap();

        let commit = repo.find_commit(Oid::from_str(&sha).unwrap()).unwrap();
        let author = commit.author();
        assert_eq!(
            (
                commit.message().ok(),
                author.name().ok(),
                commit
                    .parent_ids()
                    .map(|id| id.to_string())
                    .collect::<Vec<_>>(),
                git.content_at(&sha, &dir.path().join("a.txt")),
                git.head_branch(),
                git.resolve_rev("main"),
            ),
            (
                Some("feat: four"),
                Some("tester"),
                vec![shas[2].clone()],
                Some("four".to_string()),
                Some("main".to_string()),
                Some(sha.clone()),
            ),
        );
    }

    /// On a detached HEAD the commit moves HEAD itself and leaves every branch
    /// where it was.
    #[test]
    fn commit_index_on_a_detached_head_moves_head_alone() {
        let (dir, repo, shas) = seeded_repo();
        let git = discover(&dir);
        git.checkout_detached(&shas[0]).unwrap();
        let sha = commit_staged_edit(&git, &repo, &dir, "fix: one").unwrap();

        let commit = repo.find_commit(Oid::from_str(&sha).unwrap()).unwrap();
        assert_eq!(
            (
                commit
                    .parent_ids()
                    .map(|id| id.to_string())
                    .collect::<Vec<_>>(),
                git.resolve_rev("HEAD"),
                git.head_branch(),
                git.resolve_rev("main"),
            ),
            (
                vec![shas[0].clone()],
                Some(sha.clone()),
                None,
                Some(shas[2].clone()),
            ),
        );
    }

    /// A clean index has nothing to commit, so the call fails and HEAD stays.
    #[test]
    fn commit_index_with_nothing_staged_fails() {
        let (dir, repo, shas) = seeded_repo();
        set_identity(&repo);
        let git = discover(&dir);
        assert_eq!(
            (
                git.commit_index("empty").map_err(|err| err.to_string()),
                git.resolve_rev("HEAD"),
            ),
            (
                Err("git backend failure: nothing staged".to_string()),
                Some(shas[2].clone()),
            ),
        );
    }

    /// On an unborn branch an empty index has nothing to commit, and a staged
    /// file makes the root commit that creates the branch.
    #[test]
    fn commit_index_on_an_unborn_branch_makes_the_root_commit() {
        let dir = tempfile::tempdir().unwrap();
        let repo = {
            let mut opts = RepositoryInitOptions::new();
            opts.initial_head("main");
            Repository::init_opts(dir.path(), &opts).unwrap()
        };
        set_identity(&repo);
        let git = discover(&dir);

        let empty = git.commit_index("empty").map_err(|err| err.to_string());
        let sha = commit_staged_edit(&git, &repo, &dir, "root").unwrap();
        let commit = repo.find_commit(Oid::from_str(&sha).unwrap()).unwrap();
        assert_eq!(
            (
                empty,
                commit.parent_count(),
                git.head_branch(),
                git.resolve_rev("main"),
            ),
            (
                Err("git backend failure: nothing staged".to_string()),
                0,
                Some("main".to_string()),
                Some(sha.clone()),
            ),
        );
    }

    /// A repo whose `main` and `feature` grow from one base commit, which holds
    /// `a.txt` and `b.txt`. Each branch commits its files on top, and a branch
    /// with no files stays at the base. HEAD is on `main` with a clean tree,
    /// under a configured identity.
    fn diverged_repo(ours: &[(&str, &[u8])], theirs: &[(&str, &[u8])]) -> (TempDir, Repository) {
        let (dir, repo, _) = seeded_repo();
        set_identity(&repo);
        commit_files(&repo, &dir, &[("b.txt", b"b\n")]);
        {
            let base = repo.head().unwrap().peel_to_commit().unwrap();
            repo.branch("feature", &base, false).unwrap();
        }
        let switch = |branch: &str| {
            repo.set_head(&format!("refs/heads/{branch}")).unwrap();
            repo.checkout_head(Some(CheckoutBuilder::new().force()))
                .unwrap();
        };

        if !ours.is_empty() {
            commit_files(&repo, &dir, ours);
        }
        switch("feature");
        if !theirs.is_empty() {
            commit_files(&repo, &dir, theirs);
        }
        switch("main");
        (dir, repo)
    }

    fn tip(repo: &Repository, rev: &str) -> String {
        repo.revparse_single(rev).unwrap().id().to_string()
    }

    /// A branch ahead of HEAD moves HEAD's branch to its tip with no merge
    /// commit, and a second merge of it finds HEAD up to date.
    #[test]
    fn merge_branch_fast_forwards_then_reads_up_to_date() {
        let (dir, repo) = diverged_repo(&[], &[("c.txt", b"c\n")]);
        let git = discover(&dir);
        let feature = tip(&repo, "feature");

        assert_eq!(
            (
                git.merge_branch("feature"),
                git.merge_branch("feature"),
                git.resolve_rev("main"),
                git.head_branch(),
                std::fs::read_to_string(dir.path().join("c.txt")).ok(),
            ),
            (
                Ok(MergeOutcome::FastForward {
                    sha: feature.clone()
                }),
                Ok(MergeOutcome::UpToDate),
                Some(feature),
                Some("main".to_string()),
                Some("c\n".to_string()),
            ),
        );
    }

    /// A [`diverged_repo`] with the remote-tracking branch `origin/topic` at
    /// `feature`'s tip, which it returns too.
    fn diverged_remote(
        ours: &[(&str, &[u8])],
        theirs: &[(&str, &[u8])],
    ) -> (TempDir, Repository, Oid) {
        let (dir, repo) = diverged_repo(ours, theirs);
        let topic = repo.revparse_single("feature").unwrap().id();
        repo.reference("refs/remotes/origin/topic", topic, false, "seed")
            .unwrap();
        (dir, repo, topic)
    }

    /// A remote-tracking branch merges into a commit over HEAD and the
    /// remote's tip, under the message git writes for a remote-tracking
    /// branch.
    #[test]
    fn merge_branch_merges_a_remote_tracking_branch() {
        let (dir, repo, topic) = diverged_remote(&[("a.txt", b"a\n")], &[("c.txt", b"c\n")]);
        let git = discover(&dir);
        let parents = vec![tip(&repo, "main"), topic.to_string()];

        let Ok(MergeOutcome::Merged { sha }) = git.merge_branch("origin/topic") else {
            panic!("a remote-tracking branch merges");
        };
        assert_eq!(
            (
                git.parent_shas(&sha),
                git.commit_message(&sha),
                git.resolve_rev("main"),
            ),
            (
                parents,
                Some("Merge remote-tracking branch 'origin/topic'\n".to_string()),
                Some(sha.clone()),
            ),
        );
    }

    /// A local branch holds its name over a remote-tracking branch of the
    /// same name, as git resolves the name, so a local `origin/topic` at HEAD
    /// leaves the merge up to date.
    #[test]
    fn merge_branch_takes_a_local_branch_over_a_remote_one_of_its_name() {
        let (dir, repo, _) = diverged_remote(&[("a.txt", b"a\n")], &[("c.txt", b"c\n")]);
        let main = repo.head().unwrap().peel_to_commit().unwrap();
        repo.branch("origin/topic", &main, false).unwrap();

        assert_eq!(
            discover(&dir).merge_branch("origin/topic"),
            Ok(MergeOutcome::UpToDate),
        );
    }

    /// A remote-tracking branch that conflicts stops with git's message for
    /// it in the merge state, which the commit that ends the merge takes, and
    /// the local branch at the remote's tip as the merge head's name.
    #[test]
    fn a_conflicting_remote_tracking_merge_keeps_git_s_message() {
        let (dir, _repo, topic) =
            diverged_remote(&[("a.txt", b"ours\n")], &[("a.txt", b"theirs\n")]);
        let git = discover(&dir);

        assert_eq!(
            (git.merge_branch("origin/topic"), git.merge_state()),
            (
                Ok(MergeOutcome::Conflicts { files: 1 }),
                Some(MergeState {
                    head_sha: topic.to_string(),
                    head_name: Some("feature".to_string()),
                    message:
                        "Merge remote-tracking branch 'origin/topic'\n\n#Conflicts:\n#\ta.txt\n"
                            .to_string(),
                    conflicted: 1,
                }),
            ),
        );
    }

    /// A conflicting merge of a remote-tracking branch that no local branch
    /// shares reads that branch as the merge head's name. A loose `zeta/topic`
    /// at the same commit, which libgit2 lists ahead of the packed
    /// `origin/topic`, does not answer first, and neither does the symbolic
    /// `origin/HEAD` that aliases it.
    #[test]
    fn a_stopped_merge_reads_the_remote_branch_at_its_head() {
        let (dir, repo) = diverged_repo(&[("a.txt", b"ours\n")], &[("a.txt", b"theirs\n")]);
        let topic = repo.revparse_single("feature").unwrap().id();
        repo.find_branch("feature", BranchType::Local)
            .unwrap()
            .delete()
            .unwrap();
        repo.reference("refs/remotes/origin/topic", topic, false, "seed")
            .unwrap();
        repo.refdb_compress().unwrap();
        repo.reference("refs/remotes/zeta/topic", topic, false, "seed")
            .unwrap();
        repo.reference_symbolic(
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/topic",
            false,
            "seed",
        )
        .unwrap();
        let git = discover(&dir);

        assert_eq!(
            (
                git.merge_branch("origin/topic"),
                git.merge_state().and_then(|merge| merge.head_name),
            ),
            (
                Ok(MergeOutcome::Conflicts { files: 1 }),
                Some("origin/topic".to_string()),
            ),
        );
    }

    /// Branches that changed different files merge into a commit over both
    /// tips under the merge's message, and no merge state stays behind.
    #[test]
    fn merge_branch_commits_a_clean_merge_over_both_tips() {
        let (dir, repo) = diverged_repo(&[("c.txt", b"ours\n")], &[("d.txt", b"theirs\n")]);
        let git = discover(&dir);
        let parents = vec![tip(&repo, "main"), tip(&repo, "feature")];

        let Ok(MergeOutcome::Merged { sha }) = git.merge_branch("feature") else {
            panic!("a clean merge commits");
        };
        assert_eq!(
            (
                git.parent_shas(&sha),
                git.commit_message(&sha),
                git.content_at(&sha, &dir.path().join("c.txt")),
                git.content_at(&sha, &dir.path().join("d.txt")),
                git.resolve_rev("main"),
                git.merge_state(),
                repo.state(),
            ),
            (
                parents,
                Some("Merge branch 'feature'\n".to_string()),
                Some("ours\n".to_string()),
                Some("theirs\n".to_string()),
                Some(sha.clone()),
                None,
                RepositoryState::Clean,
            ),
        );
    }

    /// Branches that changed one file two ways stop mid-merge with the file
    /// unmerged, and the merge state names the branch.
    #[test]
    fn merge_branch_stops_on_a_conflict_and_names_the_branch() {
        let (dir, repo) = diverged_repo(&[("a.txt", b"ours\n")], &[("a.txt", b"theirs\n")]);
        let git = discover(&dir);
        let feature = tip(&repo, "feature");
        let workdir = git.workdir().unwrap();

        assert_eq!(
            (
                git.merge_branch("feature"),
                git.merge_state(),
                git.hunk_tallies().conflicted,
                git.conflicted_paths(),
            ),
            (
                Ok(MergeOutcome::Conflicts { files: 1 }),
                Some(MergeState {
                    head_sha: feature,
                    head_name: Some("feature".to_string()),
                    message: "Merge branch 'feature'\n\n#Conflicts:\n#\ta.txt\n".to_string(),
                    conflicted: 1,
                }),
                vec![PathBuf::from("a.txt")],
                vec![workdir.join("a.txt")],
            ),
        );
    }

    /// An abort puts HEAD's content back on the paths the merge changed,
    /// removes a file the merge added, and drops the merge state, which
    /// leaves the edit made to another file during the merge as the only
    /// change. The added file `[b].txt` read as a pattern also matches the
    /// edited `b.txt`, so only a literal path keeps that edit.
    #[test]
    fn abort_merge_restores_the_merged_paths_and_keeps_other_edits() {
        let (dir, repo) = diverged_repo(
            &[("a.txt", b"ours\n")],
            &[("a.txt", b"theirs\n"), ("[b].txt", b"new\n")],
        );
        let git = discover(&dir);
        git.merge_branch("feature").unwrap();
        std::fs::write(dir.path().join("b.txt"), "edited\n").unwrap();

        let aborted = git.abort_merge().map_err(|err| err.to_string());
        let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).ok();
        let changed: Vec<(PathBuf, bool)> = git
            .changed_files()
            .into_iter()
            .map(|file| (file.path, file.staged))
            .collect();
        assert_eq!(
            (
                aborted,
                read("a.txt"),
                read("b.txt"),
                read("[b].txt"),
                changed,
                git.merge_state(),
                repo.state(),
                git.abort_merge().map_err(|err| err.to_string()),
            ),
            (
                Ok(()),
                Some("ours\n".to_string()),
                Some("edited\n".to_string()),
                None,
                vec![(git.workdir().unwrap().join("b.txt"), false)],
                None,
                RepositoryState::Clean,
                Err("git backend failure: no merge in progress".to_string()),
            ),
        );
    }

    /// A commit during a merge takes the merge head as its second parent and
    /// ends the merge, though the conflict took HEAD's side and the tree
    /// equals HEAD's. With the conflict still unmerged, the commit fails.
    #[test]
    fn commit_index_during_a_merge_lands_two_parents_and_ends_it() {
        let (dir, repo) = diverged_repo(&[("a.txt", b"ours\n")], &[("a.txt", b"theirs\n")]);
        let git = discover(&dir);
        let (main, feature) = (tip(&repo, "main"), tip(&repo, "feature"));
        let main_tree = tip(&repo, "main^{tree}");
        git.merge_branch("feature").unwrap();
        let unmerged = git.commit_index("merge").map_err(|err| err.to_string());

        std::fs::write(dir.path().join("a.txt"), "ours\n").unwrap();
        git.mark_resolved(Path::new("a.txt")).unwrap();
        let sha = git.commit_index("merge feature").unwrap();
        assert_eq!(
            (
                unmerged,
                git.parent_shas(&sha),
                tip(&repo, &format!("{sha}^{{tree}}")),
                git.merge_state(),
                repo.state(),
            ),
            (
                Err(
                    "git backend failure: cannot create a tree from a not fully merged index."
                        .to_string()
                ),
                vec![main, feature],
                main_tree,
                None,
                RepositoryState::Clean,
            ),
        );
    }

    /// A merge refuses over a tracked edit, for a branch that does not exist,
    /// and while another merge is in progress.
    #[test]
    fn merge_branch_refuses_a_dirty_tree_an_unknown_branch_and_a_second_merge() {
        let (dir, _repo) = diverged_repo(&[("a.txt", b"ours\n")], &[("a.txt", b"theirs\n")]);
        let git = discover(&dir);
        let reason =
            |result: Result<MergeOutcome, GitApplyError>| result.map_err(|err| err.to_string());

        std::fs::write(dir.path().join("b.txt"), "edited\n").unwrap();
        let dirty = reason(git.merge_branch("feature"));
        std::fs::write(dir.path().join("b.txt"), "b\n").unwrap();
        let unknown = reason(git.merge_branch("nope"));
        git.merge_branch("feature").unwrap();
        let second = reason(git.merge_branch("feature"));

        assert_eq!(
            [dirty, unknown, second],
            [
                Err("git backend failure: working tree has changes".to_string()),
                Err("git backend failure: no branch named nope".to_string()),
                Err("git backend failure: a merge is in progress".to_string()),
            ],
        );
    }

    /// An amend replaces HEAD with a commit over the staged edit, on HEAD's
    /// parent. The author carries over, the committer is the configured
    /// identity, and the branch moves to the new commit.
    #[test]
    fn amend_index_replaces_head_with_the_staged_edit() {
        let (dir, repo, shas) = seeded_repo();
        let git = discover(&dir);
        stage_edit(&git, &repo, &dir);
        let sha = git.amend_index("feat: four").unwrap();

        let commit = repo.find_commit(Oid::from_str(&sha).unwrap()).unwrap();
        let (author, committer) = (commit.author(), commit.committer());
        assert_eq!(
            (
                commit
                    .parent_ids()
                    .map(|id| id.to_string())
                    .collect::<Vec<_>>(),
                author.name().ok(),
                committer.name().ok(),
                git.content_at(&sha, &dir.path().join("a.txt")),
                git.commit_message(&sha),
                git.resolve_rev("main"),
            ),
            (
                vec![shas[1].clone()],
                Some("test"),
                Some("tester"),
                Some("four".to_string()),
                Some("feat: four".to_string()),
                Some(sha.clone()),
            ),
        );
    }

    #[test]
    fn amend_index_on_an_unborn_branch_fails() {
        let dir = tempfile::tempdir().unwrap();
        Repository::init(dir.path()).unwrap();
        assert_eq!(
            discover(&dir)
                .amend_index("x")
                .map_err(|err| err.to_string()),
            Err("git backend failure: no commit to amend".to_string()),
        );
    }

    #[test]
    fn git_dir_is_the_dot_git_under_the_workdir() {
        let (dir, _repo, _shas) = seeded_repo();
        let git = discover(&dir);
        assert_eq!(
            Some(git.git_dir()),
            git.workdir().map(|workdir| workdir.join(".git"))
        );
    }

    /// Git keeps HEAD and the index of a linked worktree below the main
    /// repository's git directory, and its branches beside the main ones.
    #[test]
    fn a_linked_worktree_shares_the_common_dir() {
        let (main, repo, _shas) = seeded_repo();
        let holder = tempfile::tempdir().unwrap();
        let side = holder.path().join("side");
        repo.worktree("side", &side, None).unwrap();

        let dirs = |path: &Path| {
            let git = LocalGit::new().discover(path).unwrap();
            (git.git_dir(), git.common_dir())
        };
        let dot_git = discover(&main).workdir().unwrap().join(".git");
        assert_eq!(
            [dirs(main.path()), dirs(&side)],
            [
                (dot_git.clone(), dot_git.clone()),
                (dot_git.join("worktrees/side"), dot_git),
            ],
        );
    }

    /// Git records a linked worktree by the path it was made at. A folder on
    /// that path can move and leave a link behind.
    #[test]
    fn a_moved_worktree_holds_its_files_by_their_own_path() {
        let (_main, repo, _shas) = seeded_repo();
        let holder = tempfile::tempdir().unwrap();
        let root = holder.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("home")).unwrap();
        repo.worktree("side", &root.join("home/side"), None)
            .unwrap();
        std::fs::rename(root.join("home"), root.join("disk")).unwrap();
        symlink("disk", root.join("home")).unwrap();

        let side = root.join("disk/side");
        let git = LocalGit::new().discover(&side).unwrap();
        assert_eq!(
            (git.workdir(), git.head_content(&side.join("a.txt"))),
            (Some(side), Some("three".to_string())),
        );
    }

    /// A staged entry names its index change against HEAD, and an untracked one
    /// names none.
    #[test]
    fn changed_files_name_each_staged_change_kind() {
        let (dir, repo, _shas) = seeded_repo();
        commit_files(
            &repo,
            &dir,
            &[("b.txt", b"b"), ("e.txt", b"a file that moves")],
        );
        let path = |name: &str| dir.path().join(name);
        std::fs::write(path("a.txt"), "four").unwrap();
        std::fs::write(path("c.txt"), "new").unwrap();
        std::fs::remove_file(path("b.txt")).unwrap();
        std::fs::rename(path("e.txt"), path("f.txt")).unwrap();
        {
            let mut index = repo.index().unwrap();
            for name in ["a.txt", "c.txt", "f.txt"] {
                index.add_path(Path::new(name)).unwrap();
            }
            for name in ["b.txt", "e.txt"] {
                index.remove_path(Path::new(name)).unwrap();
            }
            index.write().unwrap();
        }
        std::fs::write(path("d.txt"), "untracked").unwrap();

        let kinds: Vec<(PathBuf, Option<StagedKind>)> = discover(&dir)
            .changed_files()
            .into_iter()
            .map(|file| (file.path, file.staged_kind))
            .collect();
        assert_eq!(
            kinds,
            [
                (path("a.txt"), Some(StagedKind::Modified)),
                (path("b.txt"), Some(StagedKind::Deleted)),
                (path("c.txt"), Some(StagedKind::Added)),
                (path("f.txt"), Some(StagedKind::Renamed)),
                (path("d.txt"), None),
            ],
        );
    }

    /// A stash takes the tracked edit out of the working tree and lists one row
    /// under its message, and a pop puts the edit back and empties the list. A
    /// clean tree has nothing to stash, and a popped stash is gone.
    #[test]
    fn stash_save_lists_and_pop_restores_the_edit() {
        let (dir, repo, _shas) = seeded_repo();
        set_identity(&repo);
        let git = discover(&dir);
        let clean = git.stash_save(None, false).map_err(|err| err.to_string());

        let a = dir.path().join("a.txt");
        std::fs::write(&a, "four").unwrap();
        let sha = git.stash_save(Some("wip"), false).unwrap();
        let saved = (
            git.changed_files(),
            std::fs::read_to_string(&a).unwrap(),
            git.stash_list()
                .into_iter()
                .map(|row| (row.sha, row.summary))
                .collect::<Vec<_>>(),
        );

        git.stash_pop(&sha, false).unwrap();
        let popped = (
            git.changed_files()
                .into_iter()
                .map(|file| file.path)
                .collect::<Vec<_>>(),
            std::fs::read_to_string(&a).unwrap(),
            git.stash_list().len(),
        );
        assert_eq!(
            (
                clean,
                saved,
                popped,
                git.stash_pop(&sha, false).map_err(|err| err.to_string())
            ),
            (
                Err("git backend failure: nothing to stash".to_string()),
                (
                    Vec::new(),
                    "three".to_string(),
                    vec![(sha.clone(), "On main: wip".to_string())]
                ),
                (vec![a.clone()], "four".to_string(), 0),
                Err("git backend failure: no such stash".to_string()),
            ),
        );
    }

    /// A stash that takes untracked files moves them out of the working tree
    /// with the edits. A pop with the index puts a staged edit back staged,
    /// and a pop without it puts the edit back unstaged.
    #[test]
    fn stash_takes_untracked_files_and_pop_reinstates_the_index() {
        let (dir, repo, _shas) = seeded_repo();
        set_identity(&repo);
        let a = dir.path().join("a.txt");
        let notes = dir.path().join("notes.txt");
        std::fs::write(&a, "four").unwrap();
        std::fs::write(&notes, "notes").unwrap();
        {
            let mut index = repo.index().unwrap();
            index.add_path(Path::new("a.txt")).unwrap();
            index.write().unwrap();
        }
        let git = discover(&dir);
        let staged = || {
            git.changed_files()
                .into_iter()
                .map(|file| (file.path, file.staged))
                .collect::<Vec<_>>()
        };

        let sha = git.stash_save(None, true).unwrap();
        let saved = (notes.exists(), staged());
        git.stash_pop(&sha, true).unwrap();
        let with_index = (std::fs::read_to_string(&notes).ok(), staged());

        let sha = git.stash_save(None, true).unwrap();
        git.stash_pop(&sha, false).unwrap();
        assert_eq!(
            (saved, with_index, staged()),
            (
                (false, Vec::new()),
                (
                    Some("notes".to_string()),
                    vec![(a.clone(), true), (notes.clone(), false)],
                ),
                vec![(a, false), (notes, false)],
            ),
        );
    }

    /// Give `repo` an identity in its own config, which libgit2 reads ahead of
    /// the machine's global config, so a commit under it does not depend on
    /// that config.
    fn set_identity(repo: &Repository) {
        let mut config = repo.config().unwrap();
        config.set_str("user.name", "tester").unwrap();
        config
            .set_str("user.email", "tester@example.invalid")
            .unwrap();
    }

    /// Stage `four` as `a.txt` through `repo`, then commit the index through
    /// `git` with `message`.
    fn commit_staged_edit(
        git: &Arc<dyn GitRepo>,
        repo: &Repository,
        dir: &TempDir,
        message: &str,
    ) -> Result<String, String> {
        stage_edit(git, repo, dir);
        git.commit_index(message).map_err(|err| err.to_string())
    }

    /// Stage `four` as `a.txt` through `repo`, under a configured identity.
    ///
    /// `git` reads the status first, which loads its index before the edit is
    /// staged, so a write through `git` sees the edit only when it reads the
    /// index again.
    fn stage_edit(git: &Arc<dyn GitRepo>, repo: &Repository, dir: &TempDir) {
        set_identity(repo);
        let _ = git.changed_files();
        std::fs::write(dir.path().join("a.txt"), "four").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("a.txt")).unwrap();
        index.write().unwrap();
    }

    /// A held handle caches the index it loaded first. A resolve through it
    /// keeps the entry another handle wrote after that load.
    #[test]
    fn mark_resolved_keeps_an_entry_another_handle_wrote() {
        let (dir, repo, _shas) = seeded_repo();
        let git = discover(&dir);
        std::fs::write(dir.path().join("b.txt"), "b").unwrap();
        std::fs::write(dir.path().join("c.txt"), "c").unwrap();

        git.mark_resolved(Path::new("a.txt")).unwrap();
        {
            let mut index = repo.index().unwrap();
            index.add_path(Path::new("b.txt")).unwrap();
            index.write().unwrap();
        }
        git.mark_resolved(Path::new("c.txt")).unwrap();

        let paths: Vec<String> = Repository::open(dir.path())
            .unwrap()
            .index()
            .unwrap()
            .iter()
            .map(|entry| String::from_utf8(entry.path).unwrap())
            .collect();
        assert_eq!(paths, ["a.txt", "b.txt", "c.txt"]);
    }

    /// git2 panics when it is asked for such a path.
    #[test]
    fn a_path_that_leaves_the_repository_has_no_index_content() {
        let (dir, _repo, _shas) = seeded_repo();

        assert_eq!(
            discover(&dir).index_content(&dir.path().join("../x.txt")),
            None
        );
    }

    #[test]
    fn a_patch_of_a_path_that_leaves_the_repository_is_refused() {
        let (dir, _repo, _shas) = seeded_repo();
        let patch = "diff --git a/../x.txt b/../x.txt\n\
                     --- a/../x.txt\n+++ b/../x.txt\n@@ -1 +1 @@\n-x\n+y\n";

        assert_eq!(
            discover(&dir)
                .apply_to_index(patch)
                .map_err(|err| err.to_string()),
            Err("git backend failure: index does not contain '../x.txt' \
                 (../x.txt: file not in index)"
                .to_string()),
        );
    }

    /// A tracked edit and then a tracked deletion each reach the index, an
    /// untracked file stays out of it, and a stage with nothing left counts
    /// zero.
    #[test]
    fn stage_tracked_stages_tracked_edits_and_deletions_only() {
        let (dir, _repo, _shas) = seeded_repo();
        let git = discover(&dir);
        let (tracked, untracked) = (dir.path().join("a.txt"), dir.path().join("new.txt"));
        std::fs::write(&tracked, "four").unwrap();
        std::fs::write(&untracked, "new").unwrap();
        let edit = (git.stage_tracked(), git.index_content(&tracked));

        std::fs::remove_file(&tracked).unwrap();
        let deletion = (git.stage_tracked(), git.index_content(&tracked));

        assert_eq!(
            (
                edit,
                deletion,
                git.stage_tracked(),
                git.index_content(&untracked)
            ),
            (
                (Ok(1), Some("four".to_string())),
                (Ok(1), None),
                Ok(0),
                None
            ),
        );
    }

    /// Commit a move of `from` to `to`, with `content` on the destination.
    fn commit_move(
        repo: &Repository,
        dir: &TempDir,
        from: &str,
        to: &str,
        content: &str,
    ) -> String {
        let sig = Signature::now("test", "t@t").unwrap();
        std::fs::remove_file(dir.path().join(from)).unwrap();
        std::fs::write(dir.path().join(to), content).unwrap();
        let tree = {
            let mut index = repo.index().unwrap();
            index.remove_path(Path::new(from)).unwrap();
            index.add_path(Path::new(to)).unwrap();
            index.write().unwrap();
            repo.find_tree(index.write_tree().unwrap()).unwrap()
        };
        let parent = repo.head().unwrap().peel_to_commit().unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "move", &tree, &[&parent])
            .unwrap()
            .to_string()
    }

    /// A commit preview reads a summary and the changed contents, which two
    /// calls read from two walks of the same pair of trees.
    ///
    /// A rename is the one place the combined walk answers differently. The
    /// summary needs the pairing, and one delta list cannot be both paired and
    /// unpaired, so the contents name the move once at its destination.
    #[test]
    fn one_walk_answers_a_summary_and_the_changed_contents() {
        let (dir, repo, _shas) = seeded_repo();
        let lines: String = (0..10).map(|n| format!("line {n}\n")).collect();
        let added = commit_files(&repo, &dir, &[("b.rs", lines.as_bytes())]);
        let git = discover(&dir);

        let parent = git.parent_sha(&added);
        assert_eq!(
            git.commit_changes(&added),
            Some((
                git.commit_file_changes(&added),
                git.changed_contents(parent.as_deref(), &added)
                    .expect("both commits are readable"),
            )),
            "both answers match the two reads they replace",
        );

        let moved_lines = lines.replace("line 9\n", "line nine\n");
        let moved = commit_move(&repo, &dir, "b.rs", "c.rs", &moved_lines);
        let (summary, contents) = git.commit_changes(&moved).expect("the commit is readable");
        assert_eq!(
            summary
                .iter()
                .map(|change| (change.rel_path.clone(), change.kind))
                .collect::<Vec<_>>(),
            vec![(PathBuf::from("c.rs"), CommitFileChangeKind::Renamed)],
            "the move is one renamed row",
        );
        assert_eq!(
            contents,
            vec![(PathBuf::from("c.rs"), lines, moved_lines)],
            "and the contents name it once, against what it moved from",
        );
        assert_eq!(
            git.changed_contents(git.parent_sha(&moved).as_deref(), &moved)
                .expect("the commit is readable")
                .len(),
            2,
            "where the unpaired read splits it into a deletion and an addition",
        );
    }

    /// A line keeps the commit that wrote it until a later commit changes it,
    /// and a blame at an older commit reads the file as it stood there.
    #[test]
    fn blame_names_the_commit_that_last_changed_each_line() {
        let dir = tempfile::tempdir().unwrap();
        let repo = {
            let mut opts = RepositoryInitOptions::new();
            opts.initial_head("main");
            Repository::init_opts(dir.path(), &opts).unwrap()
        };
        let c1 = commit_files(&repo, &dir, &[("a.txt", b"one\ntwo\nthree\n")]);
        let c2 = commit_files(&repo, &dir, &[("a.txt", b"one\nTWO\nthree\n")]);
        let c3 = commit_files(&repo, &dir, &[("a.txt", b"zero\none\nTWO\nthree\n")]);
        let git = discover(&dir);

        let head = git
            .blame(Path::new("a.txt"), None)
            .expect("HEAD holds a.txt");
        assert_eq!(
            runs(&head),
            [
                (0, 1, c3.as_str(), 0),
                (1, 1, c1.as_str(), 0),
                (2, 1, c2.as_str(), 1),
                (3, 1, c1.as_str(), 2),
            ],
            "each line at the line it had in its commit",
        );

        let root = git
            .blame(Path::new("a.txt"), Some(&c1))
            .expect("c1 holds a.txt");
        assert_eq!(
            runs(&root),
            [(0, 3, c1.as_str(), 0)],
            "the root wrote every line"
        );
        assert_eq!(git.blame(Path::new("missing.txt"), None), None);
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
