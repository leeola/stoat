//! The git host, the interface that every git feature reads and writes a
//! repository through.
//!
//! [`GitHost`] finds the repository that holds a path, and [`GitRepo`] reads
//! and writes it. [`LocalGit`] serves both over libgit2. The `fake` module
//! serves them from memory for tests, under the `test-support` feature.

#[cfg(any(test, feature = "test-support"))]
pub use fake::{FakeGit, FakeGitRepo, FakeRepoBuilder};
pub use local::LocalGit;
use serde::{Deserialize, Serialize};
use snafu::Snafu;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

#[cfg(any(test, feature = "test-support"))]
pub mod fake;
// The local host layer is the syscall boundary itself, so its direct std::env /
// std::fs calls are the intended implementation, not a bypass.
#[allow(clippy::disallowed_methods)]
pub mod local;

/// Hunk counts across a repository, as [`GitRepo::hunk_tallies`] reports them.
///
/// The two sides are counted independently: `staged` diffs the index against
/// HEAD and `unstaged` diffs the working tree against the index. A hunk staged
/// in part therefore counts once on each side, each diff seeing its own
/// remainder, which is why staging half a hunk raises `staged + unstaged` by
/// one.
///
/// Two edits that only whitespace-only lines separate count as one hunk, the
/// grouping the editor's gutter and change walk use.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HunkTallies {
    /// Hunks the index carries over HEAD.
    pub staged: usize,
    /// Hunks the working tree carries over the index.
    pub unstaged: usize,
    /// Hunks each changed file carries between HEAD and the working tree,
    /// sorted by path. Both sides of the index are folded together here,
    /// because a file list shows one number per path.
    ///
    /// Paths are repo-relative, unlike [`ChangedFile::path`], which is
    /// absolute. These come straight off the diff deltas, and a list showing
    /// them wants the short form anyway.
    pub per_file: Vec<(PathBuf, usize)>,
    /// Hunks each file carries between the index and the working tree, sorted
    /// by path and repo-relative, as [`Self::per_file`] is.
    ///
    /// The diff view against the index walks these, where a change the index
    /// holds is not a stop.
    pub unstaged_per_file: Vec<(PathBuf, usize)>,
    /// The untracked files among [`Self::per_file`], sorted and repo-relative.
    ///
    /// The tally counts an untracked file as one unstaged hunk, and the status
    /// bar names these files apart from the unstaged hunks.
    pub untracked: Vec<PathBuf>,
    /// The files the index leaves unmerged, sorted and repo-relative. Empty
    /// unless a merge, a rebase, or a cherry-pick stopped on a conflict.
    pub conflicted: Vec<PathBuf>,
    /// The conflicted files that one side of the merge deleted, sorted and
    /// repo-relative, each with the side that deleted it.
    ///
    /// A subset of [`Self::conflicted`]. A file that both sides hold is not
    /// listed.
    pub deleted_in_conflict: Vec<(PathBuf, DeletedBy)>,
    /// How each changed file stands against HEAD, sorted by path and
    /// repo-relative, with one entry per path.
    ///
    /// Every file of [`Self::per_file`] has an entry. A file that moved with no
    /// edit, an empty untracked file, and an empty file new in the index have
    /// one too, though they hold no hunk.
    pub changes: Vec<FileChange>,
}

impl HunkTallies {
    /// How the file at the repo-relative `rel_path` stands against HEAD, or
    /// `None` when the file holds no change.
    pub fn change(&self, rel_path: &Path) -> Option<&FileChange> {
        self.changes
            .binary_search_by(|change| change.path.as_path().cmp(rel_path))
            .ok()
            .map(|index| &self.changes[index])
    }
}

/// The side of a merge that deleted a file the other side changed, as
/// [`HunkTallies::deleted_in_conflict`] names it.
///
/// The index records such a conflict with no entry for the deleting side.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DeletedBy {
    Ours,
    Theirs,
}

impl DeletedBy {
    /// The side that deleted a conflicted file whose index entry holds an ours
    /// stage when `ours` is set and a theirs stage when `theirs` is set, or
    /// `None` when both sides hold the file.
    ///
    /// An entry with neither stage answers [`DeletedBy::Ours`]. Git leaves such
    /// an entry at the old path of a file that both sides renamed.
    pub(crate) fn from_stages(ours: bool, theirs: bool) -> Option<Self> {
        match (ours, theirs) {
            (false, _) => Some(Self::Ours),
            (true, false) => Some(Self::Theirs),
            (true, true) => None,
        }
    }
}

/// One changed file of a repository and how it stands against HEAD, as
/// [`HunkTallies::changes`] lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChange {
    /// The file's repo-relative path in the working tree, or in HEAD for a
    /// deleted file.
    pub path: PathBuf,
    pub kind: FileKind,
    /// Whether the working tree changes the file over the index, so a diff
    /// against the index lists it.
    pub unstaged: bool,
}

/// How a changed file stands against HEAD, which a diff's File Kind Tag names.
///
/// The kind compares HEAD with the working tree and reads the index only to
/// tell a new file from an untracked one. So a staged file keeps its kind
/// under every base a diff reads against.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum FileKind {
    /// HEAD and the working tree both hold the path.
    Modified,
    /// The working tree holds under this path the content that HEAD holds
    /// under the repo-relative `from`. Git pairs the two as a rename when they
    /// are at least half alike, and `similarity` is how alike, in percent.
    Moved { from: PathBuf, similarity: u8 },
    /// Neither HEAD nor the index holds the path.
    Untracked,
    /// The index holds the path and HEAD does not.
    New,
    /// HEAD holds the path and the working tree does not.
    Deleted,
}

/// Added and deleted lines per changed file, as
/// [`GitRepo::change_line_stats`] reports them.
///
/// The git status panel notes each file row with these counts. An entry is a
/// repo-relative path, then its added lines, then its deleted lines, and each
/// side is sorted by path. A moved file lists under its new path and counts
/// only the lines the move edited.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChangeLineStats {
    /// Lines the index changes against HEAD.
    pub staged: Vec<(PathBuf, u32, u32)>,
    /// Lines the working tree changes against the index, untracked files
    /// included.
    pub unstaged: Vec<(PathBuf, u32, u32)>,
}

/// One changed path in a repository's working tree or index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedFile {
    /// Absolute path on disk. Consumers that need a path relative to the
    /// workdir must strip it themselves; `GitHost` deliberately does not
    /// carry a distinguished workdir so the same type can describe files
    /// from different repos.
    pub path: PathBuf,
    /// True when the change is present in the index (staged), false when
    /// it only exists in the working tree.
    pub staged: bool,
    /// How the index changes the path against HEAD, which a commit message
    /// template names. `Some` exactly when [`Self::staged`] holds.
    pub staged_kind: Option<StagedKind>,
    /// True when the path is untracked, meaning it is present in the working
    /// tree but never staged and so has no HEAD blob to diff against. Tracked
    /// modifications, deletions, and staged additions are all `false`.
    ///
    /// Distinguishes an untracked file from an unstaged modification, which
    /// otherwise look identical (`staged == false` for both).
    pub untracked: bool,
    /// Absolute path this file moved from, when the entry is the new side of a
    /// rename. `None` for every other change.
    ///
    /// A moved file has no blob under [`Self::path`] in HEAD, so a consumer
    /// that diffs against the current path sees the whole file as added and the
    /// old path as deleted. Resolve the diff base through this instead, and a
    /// pure move shows no hunks at all.
    pub renamed_from: Option<PathBuf>,
}

/// How a staged change takes a path from HEAD to the index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StagedKind {
    /// HEAD has no blob at the path, so the index adds it.
    Added,
    Modified,
    /// The index drops a path that HEAD has.
    Deleted,
    /// The index moves the path from [`ChangedFile::renamed_from`].
    Renamed,
}

#[derive(Debug, Clone, PartialEq, Snafu)]
#[snafu(visibility(pub))]
pub enum GitApplyError {
    /// Backend (libgit2, ssh, fake) surfaced a failure. Message is
    /// human-readable and free of secrets.
    #[snafu(display("git backend failure: {reason}"))]
    Backend {
        reason: String,
        #[snafu(implicit)]
        location: snafu::Location,
    },
}

/// Metadata for a single commit, populated by [`GitRepo::log_commits`].
///
/// Pre-computed fields (`short_sha`) exist so the UI can paint each row
/// without reformatting on every redraw; the log view repaints at every
/// keystroke while the user scrolls.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitInfo {
    pub sha: String,
    pub short_sha: String,
    /// First line of the commit message, trimmed. May be empty for
    /// commits without a message (pathological, but observed in the wild).
    pub summary: String,
    pub author_name: String,
    pub author_email: String,
    /// Author time as unix epoch seconds. Consumers format for display.
    pub time: i64,
    /// Full shas of every parent, first parent first.
    ///
    /// Empty for a root commit, and more than one entry marks a merge. The
    /// commit graph draws its edges from these, so a walk that reports only
    /// first parents still has to fill the whole list per row.
    #[serde(default)]
    pub parents: Vec<String>,
}

/// How a single path changed between a commit and its parent, as
/// surfaced by [`GitRepo::commit_file_changes`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitFileChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
    TypeChange,
}

/// One path touched by a commit, plus its line-count summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitFileChange {
    pub rel_path: PathBuf,
    pub kind: CommitFileChangeKind,
    pub additions: u32,
    pub deletions: u32,
}

/// The two answers [`GitRepo::commit_changes`] reads from one walk.
///
/// The first is the per-file summary. The second names each changed file by
/// its repo-relative path and carries its content on either side.
pub type CommitChanges = (Vec<CommitFileChange>, Vec<(PathBuf, String, String)>);

/// The commit that last changed each line of a file, as [`GitRepo::blame`]
/// answers it.
///
/// Each run names its commit by an index into `commits`, and each commit
/// appears in that list once. A file that one commit wrote in many places
/// therefore carries the metadata of that commit once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileBlame {
    /// The runs in line order. Together they cover every line of the blamed
    /// text.
    pub runs: Vec<BlameRun>,
    pub commits: Vec<BlameCommit>,
}

/// Consecutive lines of a blamed file that one commit last changed.
///
/// A run is one hunk of the blame. Two runs that touch sometimes name the
/// same commit, so a paint that draws one block for each commit joins them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlameRun {
    /// The 0-based line of the blamed text where the run starts.
    pub start_line: u32,
    pub lines: u32,
    /// The index of the commit of the run in [`FileBlame::commits`].
    pub commit: u32,
    /// The 0-based line that the first line of the run has in the version of
    /// the file at that commit.
    ///
    /// When later commits move lines, this differs from `start_line`. The
    /// patch of the commit counts lines in that version, so a view of the
    /// patch finds the run at this line.
    pub commit_line: u32,
    /// The repo-relative path that the file had in that commit.
    ///
    /// A rename after the commit makes this differ from the blamed path.
    pub commit_path: PathBuf,
}

/// A commit that a blame names, with the zone of its time.
///
/// A clock time in the zone of the commit, not in the zone of the viewer,
/// needs this offset, because [`CommitInfo::time`] holds only the instant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlameCommit {
    pub info: CommitInfo,
    /// The offset from UTC, in minutes, of the zone of `info.time`.
    pub utc_offset_minutes: i32,
}

/// Discovers repositories. Kept separate from [`GitRepo`] so the host
/// can be a cheap cloneable value (`Arc<dyn GitHost>`) while repository
/// handles carry per-repo state.
pub trait GitHost: Send + Sync {
    /// Walk up from `path` looking for a repository root. Returns a
    /// shared handle on success.
    fn discover(&self, path: &Path) -> Option<Arc<dyn GitRepo>>;
}

/// Read/write interface against a single repository. Operations are
/// synchronous because git2 is synchronous and the handlers that call
/// this trait are driven by the keyboard event loop; no realistic async
/// git API exists that would benefit consumers here.
pub trait GitRepo: Send + Sync {
    fn workdir(&self) -> Option<PathBuf>;

    /// The repository's git directory, which holds COMMIT_EDITMSG and the
    /// other message files.
    ///
    /// A linked worktree has its git directory under the main repository's
    /// `.git`.
    fn git_dir(&self) -> PathBuf;

    /// The directory that holds the branches, `packed-refs` and `config`.
    ///
    /// A linked worktree shares the one of its main repository. Everywhere else
    /// it is [`Self::git_dir`].
    fn common_dir(&self) -> PathBuf;

    fn changed_files(&self) -> Vec<ChangedFile>;

    /// The working tree diffed against the tree of commit `base_sha`.
    ///
    /// Where [`Self::changed_files`] reports what is uncommitted, this reports
    /// what has happened since a named commit, which includes everything
    /// committed on top of it. That is the list a reader sees when the
    /// workspace points its diffs at that commit.
    ///
    /// Untracked files count as added, the same inclusion rule
    /// [`Self::changed_files`] states, so the two lists differ by their base
    /// and by nothing else. A `base_sha` the repository cannot resolve yields
    /// an empty list rather than falling back to a different base, since a
    /// wrong answer here sends the reader to the wrong file.
    fn changed_files_from(&self, base_sha: &str) -> Vec<ChangedFile>;

    /// How many hunks sit on each side of the index, and how many each changed
    /// file carries against HEAD.
    ///
    /// This is what the status bar's repo-wide tally reads, where the question
    /// is how much work is staged and how much is not. Hunks answer that where
    /// a file count cannot: one file with a dozen edits and one with a single
    /// edit read alike by file, and nothing like alike by hunk.
    ///
    /// Untracked files count as unstaged, matching [`Self::changed_files`].
    fn hunk_tallies(&self) -> HunkTallies;

    /// Whether the repository has index or working-tree changes to *tracked*
    /// files.
    ///
    /// Untracked files are excluded, because no stoat git operation puts one at
    /// risk. A checkout and a stash pop write the working tree, but an
    /// untracked file is safe from every write except a stash that takes it.
    ///
    /// Guards the in-memory commit rewrites (rebase, commit-review apply) that
    /// must refuse to run over tracked edits but tolerate untracked files.
    fn has_tracked_changes(&self) -> bool;
    /// Whether `path` (absolute or repo-relative) is ignored by the repo's
    /// gitignore rules. Lets a watcher skip build churn such as `target/` when
    /// deciding whether a change should refresh a review.
    fn is_path_ignored(&self, path: &Path) -> bool;

    /// Whether the repository is paused mid-rebase. This covers an interactive
    /// rebase stopped at an `edit`/`break` step and a rebase halted on conflicts.
    ///
    /// The working tree is typically clean at such a stop with HEAD at the
    /// just-applied commit, which the diff view uses to decide whether to show
    /// that commit's diff instead of an empty clean-tree view.
    fn rebase_in_progress(&self) -> bool;

    /// The merge in progress, or `None` when the repository is not mid-merge.
    fn merge_state(&self) -> Option<MergeState>;

    /// Merge the local or remote-tracking branch `name` into HEAD.
    ///
    /// A local branch wins over a remote-tracking branch of the same name, as
    /// git resolves the name.
    ///
    /// A branch that HEAD already holds answers [`MergeOutcome::UpToDate`],
    /// and a branch ahead of HEAD moves HEAD's branch to its tip. Any other
    /// branch merges. A clean merge commits over the parents HEAD and the
    /// branch's tip, under the message the merge writes. A merge that
    /// conflicts stops mid-merge, with the conflicts in the index and the
    /// working tree.
    ///
    /// Fails with the `Backend` reasons `a merge is in progress`, `a rebase is
    /// in progress`, `working tree has changes` when a tracked file carries a
    /// change, and `no branch named {name}`.
    fn merge_branch(&self, name: &str) -> Result<MergeOutcome, GitApplyError>;

    /// Abort the merge in progress.
    ///
    /// The paths the merge changed take back HEAD's content, the index resets
    /// to HEAD's tree, and the merge state goes. A local edit to any other
    /// file stays. Fails with the `Backend` reason `no merge in progress` when
    /// the repository is not mid-merge.
    fn abort_merge(&self) -> Result<(), GitApplyError>;
    /// Read the UTF-8 content of each `paths` entry as it appears in HEAD, in
    /// input order. An entry is `None` for an orphan branch, a path not in HEAD,
    /// or a binary blob. Resolves HEAD's tree once for the whole batch so a
    /// many-file review does not re-peel it per file.
    ///
    /// Line terminators arrive normalized to bare `\n`, as buffers hold them.
    /// Without this, a blob committed with CRLF differs from an unedited
    /// buffer on every line, and each diff over it reports the whole file
    /// changed.
    fn head_contents(&self, paths: &[&Path]) -> Vec<Option<String>>;

    /// Read the UTF-8 content of `path` as it appears in HEAD. Returns
    /// `None` for orphan branches, paths not in HEAD, or binary blobs.
    ///
    /// Line terminators arrive normalized to bare `\n`, per
    /// [`Self::head_contents`].
    fn head_content(&self, path: &Path) -> Option<String> {
        self.head_contents(&[path]).into_iter().next().flatten()
    }

    /// Read the UTF-8 content of `path` as it appears in the commit `sha`.
    ///
    /// Returns `None` when the sha is unknown, `path` is absent from that
    /// commit's tree, the blob is not valid UTF-8, or `path` lies outside the
    /// workdir.
    ///
    /// The per-file counterpart to [`Self::commit_tree`]. Diffing open buffers
    /// against a historical base asks one path at a time, and the tree walk
    /// reads every file in the commit to answer each such question.
    ///
    /// Line terminators arrive normalized to bare `\n`, per
    /// [`Self::head_contents`].
    fn content_at(&self, sha: &str, path: &Path) -> Option<String>;

    /// Read the UTF-8 content of `path` as it appears in the index, i.e. the
    /// staged blob at stage 0.
    ///
    /// Returns `None` when `path` is not in the index, is a binary blob, or
    /// lies outside the workdir. A caller wanting HEAD when a path is
    /// unstaged falls back to [`Self::head_content`] itself.
    ///
    /// Line terminators arrive normalized to bare `\n`, per
    /// [`Self::head_contents`].
    fn index_content(&self, path: &Path) -> Option<String>;

    /// The absolute path `path` moved from, when it is the new side of a staged
    /// or unstaged rename. `None` for every other path.
    ///
    /// A moved file has no HEAD or index blob under its current path, so a
    /// caller building its diff base asks here first and falls back to `path`
    /// itself. Answers for one path at a time, because a buffer resolves its
    /// own base rather than walking the whole change list.
    fn rename_source(&self, path: &Path) -> Option<PathBuf>;

    /// Absolute paths of every file left unmerged in the on-disk index, i.e.
    /// those carrying a stage 1/2/3 (base/ours/theirs) entry.
    ///
    /// Empty unless a merge, rebase, or cherry-pick is paused on real index
    /// conflicts. Paths are absolute (workdir-joined) to line up with
    /// [`Self::changed_files`] and the buffer paths callers already hold.
    fn conflicted_paths(&self) -> Vec<PathBuf>;

    /// The base, ours, and theirs blobs recorded for `path` in the on-disk
    /// index, as a [`ConflictedFile`].
    ///
    /// A stage is `None` when that side has no entry. An add/add conflict
    /// carries no base, and a modify/delete conflict is missing one side.
    /// `path` may be absolute or repo-relative. Returns `None` when `path`
    /// has no unmerged entry.
    fn conflict_stages(&self, path: &Path) -> Option<ConflictedFile>;

    /// Stage `path` as the working tree holds it, as `git add <path>` does.
    ///
    /// The index takes the file's content at stage 0 and drops any stage
    /// 1/2/3 entries, which is how a resolved conflict is marked. A file gone
    /// from the working tree leaves the index, which stages its deletion.
    ///
    /// Both an absolute and a repo-relative `path` work. Fails when the file
    /// is on disk but the index does not take it.
    fn mark_resolved(&self, path: &Path) -> Result<(), GitApplyError>;

    /// Apply a unified-diff patch to the index. Most callers will want
    /// to drive this through the review-apply flow rather than directly.
    ///
    /// The entry that the patch changes keeps its mode, and a patch with LF line
    /// ends takes the entry's own. A file with no entry gets the mode and the
    /// line ends that `git add` stores for the file on disk.
    fn apply_to_index(&self, patch: &str) -> Result<(), GitApplyError>;

    /// Read the full tree at `sha` as a map of repo-relative path to
    /// UTF-8 content. Returns `None` when the sha is unknown or any
    /// entry is not valid UTF-8. Used by commit and commit-range review.
    ///
    /// This is the whole-tree read, for a caller that needs every blob as
    /// text. No commit-writing path uses it: refusing a tree over one binary
    /// file made an amend impossible in a repository holding a font.
    /// [`Self::tree_oid`] names a tree without reading it, and
    /// [`Self::tree_with_updates`] rewrites one in place.
    fn commit_tree(&self, sha: &str) -> Option<BTreeMap<PathBuf, String>>;

    /// The files differing between `base` and `new`, each as its
    /// repo-relative path with its content on either side.
    ///
    /// A file absent from one side is empty there, so an addition and a
    /// deletion both come back as one entry rather than needing a separate
    /// shape. `base` is `None` for a root commit, which has no side to compare
    /// against. Returns `None` when a sha is unknown.
    ///
    /// A review of a commit wants exactly this, and it is typically a handful
    /// of files where [`Self::commit_tree`] would read every blob in the
    /// repository to find them.
    ///
    /// An implementation may skip a changed file whose content is not UTF-8,
    /// since a review has no way to show it. The default cannot, because it is
    /// built on [`Self::commit_tree`], which refuses a whole tree holding any
    /// such blob anywhere. An implementation reading only what changed is
    /// expected to do better than that.
    fn changed_contents(
        &self,
        base: Option<&str>,
        new: &str,
    ) -> Option<Vec<(PathBuf, String, String)>> {
        let new_tree = self.commit_tree(new)?;
        let base_tree = match base {
            Some(base) => self.commit_tree(base)?,
            None => BTreeMap::new(),
        };

        let mut out = Vec::new();
        for rel in base_tree
            .keys()
            .chain(new_tree.keys())
            .collect::<BTreeSet<_>>()
        {
            let before = base_tree.get(rel).cloned().unwrap_or_default();
            let after = new_tree.get(rel).cloned().unwrap_or_default();
            if before != after {
                out.push((rel.clone(), before, after));
            }
        }
        Some(out)
    }

    /// Sha of the first parent of `sha`, or `None` for a root commit or
    /// an unknown sha. Merge commits surface only the first parent;
    /// `CommitRange` review should be used for multi-parent walks.
    fn parent_sha(&self, sha: &str) -> Option<String>;

    /// Oid of the tree `sha` commits, or `None` for an unknown sha.
    ///
    /// A tree named by its oid is a tree nothing had to read. Where
    /// [`Self::commit_tree`] decompresses every blob to build a map, and so
    /// refuses a tree holding anything that is not UTF-8, this reaches past
    /// the contents entirely.
    fn tree_oid(&self, sha: &str) -> Option<String>;

    /// Every parent of `sha`, first parent first.
    ///
    /// Empty for a root commit or an unknown sha. This is the case
    /// [`Self::parent_sha`] deliberately cannot express: callers that need to
    /// recognize a merge, or to reach the branch a merge brought in, have to
    /// see past the first parent.
    fn parent_shas(&self, sha: &str) -> Vec<String>;

    /// Walk first-parent history starting immediately after `after`
    /// (exclusive; `None` starts at HEAD) and return up to `limit`
    /// commits, newest first. Used to paginate the commit-list view:
    /// the caller requests just enough rows to fill the viewport plus
    /// a small prefetch window, then walks on demand as the user
    /// scrolls. Empty on orphan branches or when `after` is unknown.
    fn log_commits(&self, after: Option<&str>, limit: usize) -> Vec<CommitInfo>;

    /// Walk first-parent history from `start_sha` and return up to `limit`
    /// commits, newest first.
    ///
    /// Differs from [`Self::log_commits`] on both ends of the walk: the start
    /// is an explicit commit rather than HEAD, and `start_sha` is itself the
    /// first row rather than being stepped past. Review mode walks the history
    /// of a ref the user named, and the named commit is part of what they
    /// asked to see. Empty when `start_sha` is unknown.
    fn log_from(&self, start_sha: &str, limit: usize) -> Vec<CommitInfo>;

    /// Walk first-parent history from `tip_sha`, skipping everything
    /// reachable from `exclude_sha`, and return up to `limit` commits, newest
    /// first.
    ///
    /// Called with a merge's second and first parents, this yields exactly the
    /// commits that merge brought in. The walk covers the merged branch's own
    /// work and stops where it forked from the mainline. Empty when either sha
    /// is unknown.
    fn log_range(&self, tip_sha: &str, exclude_sha: &str, limit: usize) -> Vec<CommitInfo>;

    /// Walk every parent from `start_sha` and return up to `limit` commits,
    /// newest first.
    ///
    /// [`Self::log_from`] follows first parents and so hides whatever a merge
    /// brought in. This reports the real DAG instead, so a merged branch's own
    /// commits appear as rows of their own. Empty when `start_sha` is unknown.
    ///
    /// Every commit comes before its parents, whatever the commit times say,
    /// so a lane layout over the result never meets a parent above its child.
    /// The walk from one commit lists the same order on every call, so a
    /// longer walk extends a shorter one.
    fn log_graph(&self, start_sha: &str, limit: usize) -> Vec<CommitInfo>;

    /// Resolve a revision the user typed to a full commit sha.
    ///
    /// Accepts whatever the backend's revision syntax accepts: a branch or tag
    /// name, a full or abbreviated sha, or an expression like `HEAD~2`. The
    /// result is peeled to a commit, so a tag resolves to the commit it points
    /// at rather than the tag object. `None` when the revision names nothing.
    fn resolve_rev(&self, rev: &str) -> Option<String>;

    /// The nearest commit that both `a` and `b` descend from, as a full sha.
    ///
    /// A diff of a branch against this commit shows the branch's own work and
    /// none of what landed on the other side after the fork. Each sha counts
    /// as its own descendant, so a commit and one of its ancestors answer the
    /// ancestor. After criss-cross merges, more than one commit qualifies, and
    /// the answer is one of them.
    ///
    /// Both arguments are full shas. `None` when either is unknown or the two
    /// histories share no commit.
    fn merge_base(&self, a: &str, b: &str) -> Option<String>;

    /// Every local branch as `(short name, tip sha)`, e.g. `("main", sha)`.
    ///
    /// Local branches only. Remote-tracking branches are excluded because the
    /// commit picker decorates rows with names the user can check out.
    fn local_branches(&self) -> Vec<(String, String)>;

    /// Every remote-tracking branch as `(short name, tip sha)`, e.g.
    /// `("origin/main", sha)`.
    ///
    /// A symbolic ref such as `origin/HEAD` is left out. It names the remote's
    /// default branch, which the list already holds, so a badge for it repeats
    /// that branch's badge on the same commit.
    fn remote_branches(&self) -> Vec<(String, String)>;

    /// Every tag as `(name, commit sha)`, e.g. `("v1.0", sha)`.
    ///
    /// An annotated tag reports the commit it names, not the tag object. A
    /// tag of a tree or a blob is left out, because only a commit takes a
    /// badge in the commits list.
    fn tags(&self) -> Vec<(String, String)>;

    /// Short name of the branch HEAD is attached to, e.g. `"main"`.
    ///
    /// `None` when HEAD is detached or points at an unborn branch. A review
    /// walk captures this before detaching so it can reattach afterwards, and
    /// the `None` case is what makes it record a bare sha to return to instead.
    fn head_branch(&self) -> Option<String>;

    /// How far HEAD's branch has moved apart from its upstream, as the commits
    /// it holds that the upstream lacks and the upstream's commits it lacks,
    /// `(ahead, behind)`.
    ///
    /// `None` when HEAD is detached, its branch tracks no upstream, or the
    /// upstream ref does not exist, such as before a first fetch.
    fn upstream_divergence(&self) -> Option<(usize, usize)>;

    /// Short name of the upstream that HEAD's branch tracks, e.g.
    /// `"origin/main"`.
    ///
    /// `None` in each case where [`Self::upstream_divergence`] is `None`.
    fn upstream_name(&self) -> Option<String>;

    /// When HEAD's branch was last pushed to its upstream, in unix epoch
    /// seconds.
    ///
    /// The answer is the time of the newest entry of the upstream ref's reflog
    /// whose message starts with `update by push`. A fetch or a pull moves the
    /// upstream and writes no such entry, so neither counts as a push.
    ///
    /// `None` in each case where [`Self::upstream_name`] is `None`, and for an
    /// upstream this repository never pushed to.
    fn last_push_time(&self) -> Option<i64>;

    /// How far `from` and `to` have moved apart, as the commits `from` holds
    /// that `to` lacks and the commits `to` holds that `from` lacks.
    ///
    /// Each side is a revision as `git rev-parse` reads it, such as a branch,
    /// `HEAD`, or a remote-tracking name. A local branch therefore shadows a
    /// remote-tracking branch of the same short name. `None` when either side
    /// names no commit.
    fn divergence(&self, from: &str, to: &str) -> Option<(usize, usize)>;

    /// The text value of git config `key`, such as `checkout.defaultRemote`.
    ///
    /// The repository's own setting answers ahead of the user's and the
    /// system's, and the section and variable of `key` match in any case, as
    /// in git. `None` when no config file sets `key`, or its value is not
    /// UTF-8.
    fn config_string(&self, key: &str) -> Option<String>;

    /// Added and deleted lines per changed file, on each side of the index.
    ///
    /// The sides split as [`Self::hunk_tallies`] splits them. An untracked
    /// file counts as unstaged, with each of its lines added. A binary file
    /// counts no lines.
    ///
    /// This reads the content of every changed file and every untracked
    /// file, so it costs a full diff of the tree.
    fn change_line_stats(&self) -> ChangeLineStats;

    /// Take `path`'s staged change out of the index, as `git reset -- <path>`
    /// does.
    ///
    /// The index entry returns to HEAD's, or leaves the index for a path HEAD
    /// lacks, which leaves that file untracked. The working tree keeps its
    /// content. A path with nothing staged stays as it is.
    ///
    /// Both an absolute and a repo-relative `path` work.
    fn unstage_path(&self, path: &Path) -> Result<(), GitApplyError>;

    /// Per-file summary of what changed between `sha` and its first
    /// parent (empty tree for a root commit). Lighter than building a
    /// full review: the left pane of the commit list renders these
    /// stats while the heavier hunk-level preview loads in the
    /// background. Empty when the sha is unknown.
    fn commit_file_changes(&self, sha: &str) -> Vec<CommitFileChange>;

    /// The per-file summary and the changed contents of `sha` together, from
    /// one read of its tree.
    ///
    /// A commit preview needs both, and each of the two calls this stands for
    /// walks the same pair of trees. The contents diff against the first
    /// parent, or against an empty tree for a root commit.
    ///
    /// The default runs [`Self::commit_file_changes`] and
    /// [`Self::changed_contents`] as a pair. An implementation whose summary
    /// pairs a rename pairs it in the contents too, so a moved file arrives as
    /// one entry against the content it moved from, rather than as a deletion
    /// beside an addition.
    ///
    /// `None` when the sha is unknown.
    fn commit_changes(&self, sha: &str) -> Option<CommitChanges> {
        let contents = self.changed_contents(self.parent_sha(sha).as_deref(), sha)?;
        Some((self.commit_file_changes(sha), contents))
    }

    /// The first changed path of `sha`, in the order
    /// [`Self::commit_file_changes`] lists them, or `None` for a commit that
    /// changes nothing.
    ///
    /// A move reads as its destination rather than as a deletion, so this
    /// names a file that exists at `sha`.
    ///
    /// Separate from [`Self::commit_file_changes`] because the line counts are
    /// what that call costs: it diffs each delta to count them, which on a wide
    /// commit is the difference between a fraction of a millisecond and a large
    /// part of a second. A caller that only needs somewhere to open pays
    /// neither.
    fn commit_first_path(&self, sha: &str) -> Option<PathBuf>;

    /// The commit that last changed each line of `path`, in the version of the
    /// file at `at`.
    ///
    /// `at` is a full sha, and `None` blames HEAD. The answer covers committed
    /// text only, so uncommitted edits in the working tree or in a buffer do
    /// not change it. `path` is absolute or repo-relative.
    ///
    /// The runs cover every line of the blamed text in line order.
    ///
    /// `None` for an unknown sha, a path that the commit does not hold, a path
    /// outside the workdir, and an unborn HEAD.
    ///
    /// The call walks the whole history of the file, and on a long history it
    /// takes seconds. Run it off the run loop.
    fn blame(&self, path: &Path, at: Option<&str>) -> Option<FileBlame>;

    /// Replace HEAD's tree (and optionally its message) with the given
    /// values, creating a new commit and writing the ref HEAD points
    /// at, so an attached branch moves onto the new commit with it.
    /// Parents, author, and committer carry over; signatures are
    /// stripped; hooks are not invoked. Returns the new HEAD sha.
    ///
    /// The tree is named by oid, the same way [`Self::create_commit`] takes
    /// one. An amend usually rewrites a single path, so building the oid
    /// through [`Self::tree_with_updates`] leaves every other blob alone.
    ///
    /// The index takes the tree's entry for each path the amend changes, so no
    /// staged change takes the amend back. Every other path keeps what is
    /// staged for it.
    ///
    /// Fails when HEAD is orphan, the tree is unknown, or the backend rejects
    /// the write.
    fn amend_head(&self, tree_oid: &str, message: Option<&str>) -> Result<String, GitApplyError>;

    /// The tree of `base_sha` with each update applied, written as a new tree.
    ///
    /// An update carrying `Some` content upserts that path, and one carrying
    /// `None` removes it. Every path the updates do not name keeps the entry
    /// oid it already had, so an untouched blob is never read, never re-hashed,
    /// and never required to be UTF-8. Returns the new tree's oid.
    ///
    /// A file that the tree holds keeps its mode, and content with LF line ends
    /// takes the file's own. A file that the tree lacks gets the mode and the
    /// line ends that `git add` stores for the file on disk. With no such file
    /// on disk, the first parent of `base_sha` gives them, so a deleted file
    /// comes back as it was stored.
    ///
    /// Writes objects but no commit and no ref, so a caller that builds a tree
    /// and then fails leaves the branch where it was.
    ///
    /// Fails when `base_sha` is unknown or the backend rejects the write.
    fn tree_with_updates(
        &self,
        base_sha: &str,
        updates: &[(PathBuf, Option<String>)],
    ) -> Result<String, GitApplyError>;

    /// Replace the commit at `sha` with one carrying `tree` (and
    /// optionally a new `message`), then cherry-pick each entry in
    /// `descendants` onto the rewritten commit in order (oldest first,
    /// newest last). Returns the new HEAD sha plus a mapping from each
    /// old sha (the target `sha` and every descendant) to its new sha.
    ///
    /// Descendants should be the commits strictly between `sha` and
    /// the current HEAD, oldest first. A cherry-pick conflict at any
    /// step aborts the operation with `GitApplyError::Backend`; the
    /// repo is left untouched.
    fn rewrite_commit(
        &self,
        sha: &str,
        tree: &BTreeMap<PathBuf, String>,
        message: Option<&str>,
        descendants: &[String],
    ) -> Result<RewriteResult, GitApplyError>;

    /// Execute a rebase plan. `onto` is the base commit the plan
    /// stacks on top of; `todo` is the oldest-first list of operations
    /// to apply. Returns the new HEAD sha on success.
    ///
    /// Implementations must make the whole plan atomic: a conflict at
    /// any step aborts the rebase with `RebaseError::Conflict { at_sha }`
    /// and leaves the repo untouched.
    fn run_rebase(&self, onto: &str, todo: &[RebaseTodo]) -> Result<String, RebaseError>;

    /// Attempt to apply the changes introduced by `source_sha` on top
    /// of `onto_sha`. Returns the resulting tree plus the source's
    /// metadata on a clean 3-way merge, or a list of conflicted files
    /// with per-stage content on conflict. Does not create any commits
    /// or update any refs; the caller is responsible for driving the
    /// rebase state machine.
    fn cherry_pick_tree(
        &self,
        source_sha: &str,
        onto_sha: &str,
    ) -> Result<CherryPickOutcome, GitApplyError>;

    /// Create a commit with the given parent, tree, message, and
    /// author identity. Committer is set to the configured identity
    /// (or the same as author when not configured). Returns the new
    /// commit's sha; does not update HEAD.
    ///
    /// The tree is named by oid, from [`Self::tree_oid`],
    /// [`Self::tree_with_updates`], or a clean [`CherryPickOutcome`]. Every
    /// blob in it is already written, so nothing here re-hashes a file the
    /// commit does not change.
    fn create_commit(
        &self,
        parent_sha: Option<&str>,
        tree_oid: &str,
        message: &str,
        author_name: &str,
        author_email: &str,
    ) -> Result<String, GitApplyError>;

    /// Commit what the index holds on top of HEAD, and return the new commit's
    /// sha.
    ///
    /// The index becomes the commit's tree, and HEAD's commit becomes its
    /// parent, with none on an unborn branch. The author and committer are the
    /// repository's configured identity. HEAD's branch moves to the new commit,
    /// or a detached HEAD moves itself.
    ///
    /// While a merge is in progress, the merge head is the commit's second
    /// parent, and the commit ends the merge. A tree equal to HEAD's commits
    /// then too, because a merge whose conflicts all took HEAD's side has one.
    ///
    /// Fails with the `Backend` reason `nothing staged` when the index tree
    /// equals HEAD's tree outside a merge. On an unborn branch an empty index
    /// counts the same. Fails too when the repository has no configured
    /// identity, or when the index holds an unmerged file.
    fn commit_index(&self, message: &str) -> Result<String, GitApplyError>;

    /// The full message of commit `sha`, or `None` when no commit has that sha
    /// or its message is not UTF-8.
    fn commit_message(&self, sha: &str) -> Option<String>;

    /// Replace HEAD's commit with one over the index tree and `message`, and
    /// return the new commit's sha.
    ///
    /// The parents and the author carry over, and the committer is the
    /// repository's configured identity, as `git commit --amend` does. HEAD's
    /// branch moves to the new commit, or a detached HEAD moves itself. An index
    /// that matches HEAD's tree still amends, so a message edit needs no staged
    /// change.
    ///
    /// Fails with the `Backend` reason `no commit to amend` on an unborn branch,
    /// and fails when the repository has no configured identity.
    fn amend_index(&self, message: &str) -> Result<String, GitApplyError>;

    /// Stash the tracked changes of the working tree and the index, as `git
    /// stash` does, and return the stash commit's sha.
    ///
    /// The stasher is the repository's configured identity. The stash message
    /// is `On <branch>: <message>` for a given `message`, and git's `WIP on
    /// <branch>: <sha> <subject>` for `None`.
    ///
    /// Untracked files stay where they are unless `untracked` is set. With
    /// `untracked`, the stash takes them too, as `git stash -u` does, and they
    /// leave the working tree. Ignored files stay in both cases.
    ///
    /// Fails with the `Backend` reason `nothing to stash` when no tracked path
    /// differs from HEAD and the stash takes no untracked file.
    fn stash_save(&self, message: Option<&str>, untracked: bool) -> Result<String, GitApplyError>;

    /// The stashes, newest first, each as a row the commit picker lists.
    ///
    /// A row holds the stash commit's sha, the stash message as its summary, the
    /// stasher, and the stash time. Its `parents` stay empty, so the picker
    /// draws no lanes between stashes.
    fn stash_list(&self) -> Vec<CommitInfo>;

    /// Apply the stash whose commit is `sha` to the working tree, then drop it.
    ///
    /// With `index`, the changes that the stash held staged return staged, as
    /// `git stash pop --index` does.
    ///
    /// Fails with the `Backend` reason `no such stash` when no stash has that
    /// commit. A pop that conflicts fails with the backend's reason and keeps
    /// the stash.
    fn stash_pop(&self, sha: &str, index: bool) -> Result<(), GitApplyError>;

    /// Stage every change to a tracked file, as `git add -u` does, and return
    /// how many tracked paths it staged.
    ///
    /// A tracked path counts when its working tree differs from the index.
    /// Edits and deletions reach the index. An untracked path stays out of it,
    /// ignored or not, so a zero count means the index already held every
    /// tracked change.
    fn stage_tracked(&self) -> Result<usize, GitApplyError>;

    /// Check out `sha`, updating the working tree and index to its content and
    /// leaving HEAD detached there.
    ///
    /// The working tree matches the commit afterwards, so tools that read from
    /// disk see the same revision the editor does. Refuses with an error when a
    /// tracked file has local modifications that the checkout has to overwrite,
    /// and leaves HEAD and the working tree untouched.
    fn checkout_detached(&self, sha: &str) -> Result<(), GitApplyError>;

    /// Check out local branch `name`, updating the working tree and index to
    /// its tip and attaching HEAD to it.
    ///
    /// The attaching counterpart to [`Self::checkout_detached`], used to
    /// restore the branch the user was on before a walk detached them. Refuses
    /// the same way on local modifications, and errors when no local branch
    /// named `name` exists rather than leaving HEAD on an unborn branch.
    fn checkout_ref(&self, name: &str) -> Result<(), GitApplyError>;

    /// Create local branch `name` at the tip of remote-tracking branch
    /// `upstream`, tracking it, and check the new branch out.
    ///
    /// This is git's checkout of a branch name that only remotes hold. Local
    /// modifications refuse it as they refuse [`Self::checkout_ref`], and the
    /// working tree moves before the branch exists, so a refusal leaves no
    /// branch behind.
    ///
    /// Fails without a change when a local branch named `name` exists, or when
    /// `upstream` is not a remote-tracking branch of a configured remote.
    fn checkout_tracking_branch(&self, name: &str, upstream: &str) -> Result<(), GitApplyError>;

    /// Point local branch `name` at `sha`, leaving HEAD and the working
    /// tree where they are.
    ///
    /// The ref-only counterpart to [`Self::checkout_ref`], for carrying a
    /// branch onto a commit that replaced its tip while HEAD is detached
    /// somewhere else. Moves the branch unconditionally, so the caller owns
    /// the question of whether the commits it leaves behind are reachable.
    ///
    /// Fails when `sha` names no commit.
    fn set_branch_target(&self, name: &str, sha: &str) -> Result<(), GitApplyError>;
}

/// Result of a [`GitRepo::rewrite_commit`] call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RewriteResult {
    /// Sha of the new HEAD after the rewrite + cherry-pick chain.
    pub new_head: String,
    /// Map from the original sha (target + each descendant) to the
    /// new sha it became. A caller that was pointing at an original sha (a
    /// commit diff, a review walk) reads this to relocate.
    pub mapping: std::collections::HashMap<String, String>,
}

/// Single entry in a rebase plan, mirroring the commands accepted by
/// `git rebase -i` (minus reword/edit in v1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RebaseTodo {
    pub op: RebaseTodoOp,
    /// Sha of the commit this entry refers to in the pre-rebase
    /// history.
    pub sha: String,
    /// Message from the pre-rebase commit, carried on the entry so
    /// implementations (and the fake) can synthesize combined messages
    /// without re-reading the original commit.
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RebaseTodoOp {
    Pick,
    Squash,
    Fixup,
    Drop,
    /// Apply the commit, then pause so the user can supply a new
    /// message. Implementations that cannot pause (fake test paths,
    /// `run_rebase`) should treat this as `Pick` and the caller is
    /// responsible for driving a stepper that handles the pause.
    Reword,
    /// Apply the commit, then pause so the user can modify the
    /// resulting commit (via review-mode hunk removal, etc.) before
    /// continuing.
    Edit,
}

/// Result of applying one commit's diff onto another via 3-way merge.
/// Surfaces either a clean tree ready to be committed, or a set of
/// conflicted files with each stage's content for the UI to resolve.
#[derive(Clone, Debug)]
pub enum CherryPickOutcome {
    Clean {
        /// Oid of the merged tree, already written to the object database.
        ///
        /// The tree rather than its contents, so a blob neither side touched
        /// is carried by reference. Reading it out as text dropped anything
        /// that was not UTF-8, which took the file out of every picked commit.
        tree: String,
        /// Commit message carried from the source commit.
        message: String,
        author_name: String,
        author_email: String,
        author_time: i64,
    },
    Conflict {
        files: Vec<ConflictedFile>,
    },
}

/// Per-file 3-way merge state when a cherry-pick produces conflicts.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConflictedFile {
    pub path: PathBuf,
    /// Content at the common ancestor. `None` when the file did not
    /// exist at that point (pure addition on one side).
    pub ancestor: Option<String>,
    /// Content on the "ours" side (the rebase-so-far HEAD).
    pub ours: Option<String>,
    /// Content on the "theirs" side (the commit being applied).
    pub theirs: Option<String>,
}

/// A merge in progress, as the repository records it between the merge and
/// its commit.
///
/// `MERGE_HEAD` names the commit the merge brings in, and `MERGE_MSG` holds the
/// message the merge commit takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeState {
    /// The full sha of the commit the merge brings in.
    pub head_sha: String,
    /// The branch whose tip is the merge head, or `None` when no branch points
    /// at it.
    ///
    /// A local branch answers ahead of a remote-tracking one, so a merge of
    /// `origin/foo` reads `origin/foo` unless a local branch shares its tip. Of
    /// several branches of one kind, the first in name order answers.
    pub head_name: Option<String>,
    /// The message the merge commit takes.
    pub message: String,
    /// How many files the index leaves unmerged.
    pub conflicted: usize,
}

/// What [`GitRepo::merge_branch`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MergeOutcome {
    /// HEAD already holds the branch, so nothing moved.
    UpToDate,
    /// HEAD's branch moved forward to the branch's tip `sha`.
    FastForward { sha: String },
    /// The merge commit `sha` joins the two histories.
    Merged { sha: String },
    /// The merge stopped on `files` unmerged files, and the repository stays
    /// mid-merge until a commit or an abort ends it.
    Conflicts { files: usize },
}

#[derive(Clone, Debug, PartialEq, Snafu)]
#[snafu(visibility(pub))]
pub enum RebaseError {
    #[snafu(display("rebase backend failure: {reason}"))]
    #[snafu(context(name(RebaseBackendSnafu)))]
    Backend {
        reason: String,
        #[snafu(implicit)]
        location: snafu::Location,
    },
    #[snafu(display("rebase conflict at {at_sha}"))]
    Conflict {
        at_sha: String,
        #[snafu(implicit)]
        location: snafu::Location,
    },
    #[snafu(display("rebase requires a clean worktree"))]
    DirtyWorktree {
        #[snafu(implicit)]
        location: snafu::Location,
    },
}
