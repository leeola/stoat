//! The facts a commit message is written against.
//!
//! A reader writing a commit message wants to see what the commit takes, what
//! it leaves behind, and where the branch stands, without leaving the message.
//! [`CommitContext::read`] gathers all three from the host and touches no
//! editor state, so it runs on the blocking pool.
//!
//! An open commit draft carries its context. [`reload`] queues the read in the
//! git queue when the message opens, and [`pump`] queues it again each time
//! the repository moves.

use crate::{
    app::Stoat,
    git_jobs::{self, GitJob, GitLanding, GitWork},
    git_status::{self, RowKind},
    host::{FsHost, GitRepo, StagedKind},
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

/// The most commits a read lists for a branch past `main`, which the tray
/// scrolls.
///
/// The cap bounds the walk on a branch that never joined `main`.
pub const SINCE_MAIN_CAP: usize = 300;

/// The most commits a read lists for a branch that measures against no
/// `main`, HEAD's latest.
///
/// Those commits are not the branch's own work, so the list stays short.
pub const RECENT_CAP: usize = 24;

/// The File Kind of a context row, drawn as a three-letter tag.
///
/// A staged row takes the kind the index records against HEAD, which is what
/// the commit records. A left-out row takes the kind the working tree has
/// against the index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KindTag {
    Modified,
    /// A file HEAD lacks, which the index adds.
    New,
    Deleted,
    Moved,
    /// A file in the working tree that the index does not track.
    Untracked,
}

impl KindTag {
    /// The tag's three letters.
    ///
    /// Every tag is three letters wide, so a column of tags aligns.
    pub fn text(self) -> &'static str {
        match self {
            Self::Modified => "mod",
            Self::New => "new",
            Self::Deleted => "del",
            Self::Moved => "mov",
            Self::Untracked => "unt",
        }
    }
}

impl From<StagedKind> for KindTag {
    fn from(kind: StagedKind) -> Self {
        match kind {
            StagedKind::Added => Self::New,
            StagedKind::Modified => Self::Modified,
            StagedKind::Deleted => Self::Deleted,
            StagedKind::Renamed => Self::Moved,
        }
    }
}

/// One file row of a commit's context, with the lines its side changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextFile {
    /// The path relative to the working tree. A moved file lists under the
    /// path it moved to.
    pub path: PathBuf,
    pub tag: KindTag,
    pub added: u32,
    pub deleted: u32,
}

/// The list a tray file row sits in, which decides what a key does to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileSide {
    Staged,
    LeftOut,
}

/// Where the tray's keys and selected row stand.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TraySelection {
    /// Whether the tray takes the keys in place of the message.
    pub focused: bool,
    /// The selected file row, as an index over the staged rows followed by the
    /// left-out rows.
    pub selected: usize,
    /// The first recent commit the tray's right column draws, counted from the
    /// newest.
    pub recent_scroll: usize,
}

impl TraySelection {
    /// Move the selection `delta` rows among `rows`, stopping at the first and
    /// the last row.
    pub fn step(&mut self, delta: isize, rows: usize) {
        self.selected = self
            .selected
            .saturating_add_signed(delta)
            .min(rows.saturating_sub(1));
    }

    /// Move the first commit the tray draws `delta` rows among `commits` in a
    /// window of `window` rows.
    ///
    /// The scroll stops at the newest commit, and where the window ends on the
    /// last commit.
    pub fn scroll_recent(&mut self, delta: isize, commits: usize, window: usize) {
        let last = commits.saturating_sub(window);
        self.recent_scroll = self
            .recent_scroll
            .min(last)
            .saturating_add_signed(delta)
            .min(last);
    }
}

/// The upstream a branch tracks, and where the branch stands against it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upstream {
    /// The upstream's short name, such as `origin/ermine-diffs`.
    pub name: String,
    /// The commits the branch holds that the upstream lacks.
    pub ahead: usize,
    /// The upstream's commits the branch lacks.
    pub behind: usize,
    /// When the branch was last pushed, in unix epoch seconds, or `None` for
    /// an upstream this repository never pushed to.
    pub last_push: Option<i64>,
}

/// HEAD's branch and the upstream it tracks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchFacts {
    pub name: String,
    /// `None` for a branch that tracks no upstream.
    pub upstream: Option<Upstream>,
}

/// One of the commits a message is written after, its summary split at its
/// conventional-commit prefix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecentCommit {
    pub short_sha: String,
    /// The summary's prefix through its colon, such as `feat(stoat_kit):`, and
    /// empty for a summary with none.
    pub prefix: String,
    /// The rest of the summary, after the prefix and the spaces that follow it.
    pub subject: String,
    /// The author time in unix epoch seconds, which
    /// [`crate::commit_picker::age_label`] turns into an age.
    pub time: i64,
}

/// What a commit takes from the index, what it leaves behind, and where its
/// branch stands.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommitContext {
    /// HEAD's branch, or `None` for a detached HEAD, which has no branch row.
    pub branch: Option<BranchFacts>,
    /// The files the index changes over HEAD, sorted by path, each with the
    /// lines the index changes.
    pub staged: Vec<ContextFile>,
    /// The files the commit leaves behind, each with the lines the working
    /// tree changes over the index.
    ///
    /// The tracked files the working tree changes come first, sorted by path,
    /// then the untracked files, sorted by path. A file changed on both sides
    /// of the index lists here and in [`Self::staged`], once with each side's
    /// lines, as `git status` lists it twice.
    pub left_out: Vec<ContextFile>,
    /// The newest commits first, at most [`SINCE_MAIN_CAP`] with
    /// [`Self::since_main`] `Some` and [`RECENT_CAP`] otherwise.
    ///
    /// With [`Self::since_main`] `Some`, these are the first-parent commits
    /// HEAD holds that the local `main` lacks. Otherwise they are HEAD's latest
    /// first-parent commits.
    pub recent: Vec<RecentCommit>,
    /// How many commits HEAD holds that the local `main` lacks, the count the
    /// branch row and the recent list's head both show.
    ///
    /// `None` on `main` itself, with no local `main`, and on a detached HEAD.
    /// `None` too for a branch with no commit past `main`, whose list since
    /// `main` would be empty, so [`Self::recent`] lists HEAD's latest commits.
    pub since_main: Option<usize>,
}

impl CommitContext {
    /// Read the context of a commit of `repo`'s index, on whatever thread
    /// calls.
    ///
    /// `fs` answers whether a left-out file still exists, which tells a
    /// deletion from an edit. A conflicted file lists on neither side.
    ///
    /// This reads the content of every changed and every untracked file, so it
    /// costs a full diff of the tree.
    pub fn read(repo: &dyn GitRepo, fs: &dyn FsHost) -> Self {
        let root = repo.workdir().unwrap_or_default();
        let stats = repo.change_line_stats();
        let lines = |side: &[(PathBuf, u32, u32)]| -> HashMap<PathBuf, (u32, u32)> {
            side.iter()
                .map(|(path, added, deleted)| (root.join(path), (*added, *deleted)))
                .collect()
        };
        let (staged_lines, unstaged_lines) = (lines(&stats.staged), lines(&stats.unstaged));

        let file = |path: &Path, tag: KindTag, lines: Option<&(u32, u32)>| {
            let &(added, deleted) = lines.unwrap_or(&(0, 0));
            ContextFile {
                path: path.strip_prefix(&root).unwrap_or(path).to_path_buf(),
                tag,
                added,
                deleted,
            }
        };
        let edit_tag = |path: &Path| match git_status::deletion_or_edit(path, fs) {
            RowKind::Deleted => KindTag::Deleted,
            _ => KindTag::Modified,
        };

        let mut staged = Vec::new();
        let mut tracked = Vec::new();
        let mut untracked = Vec::new();
        for changed in repo.changed_files() {
            let path = changed.path.as_path();
            let unstaged = unstaged_lines.get(path);
            if changed.untracked {
                untracked.push(file(path, KindTag::Untracked, unstaged));
                continue;
            }
            if !changed.staged {
                let tag = match changed.renamed_from {
                    Some(_) => KindTag::Moved,
                    None => edit_tag(path),
                };
                tracked.push(file(path, tag, unstaged));
                continue;
            }

            let tag = changed.staged_kind.map_or(KindTag::Modified, KindTag::from);
            staged.push(file(path, tag, staged_lines.get(path)));
            // The host lists a file both sides of the index change once, as
            // staged, so its working-tree lines give it the second row git
            // status shows. A file the index dropped but the disk still holds
            // is untracked there.
            if unstaged.is_some() {
                match tag {
                    KindTag::Deleted => untracked.push(file(path, KindTag::Untracked, unstaged)),
                    _ => tracked.push(file(path, edit_tag(path), unstaged)),
                }
            }
        }

        for files in [&mut staged, &mut tracked, &mut untracked] {
            files.sort_by(|a, b| a.path.cmp(&b.path));
        }
        tracked.append(&mut untracked);

        let branch = repo.head_branch();
        let (recent, since_main) = read_recent(repo, branch.as_deref());
        Self {
            branch: branch.map(|name| BranchFacts {
                name,
                upstream: read_upstream(repo),
            }),
            staged,
            left_out: tracked,
            recent,
            since_main,
        }
    }

    /// The lines the staged files add and delete in all, the totals the
    /// Staged head shows beside its file count.
    pub fn staged_lines(&self) -> (u32, u32) {
        self.staged.iter().fold((0, 0), |(added, deleted), file| {
            (added + file.added, deleted + file.deleted)
        })
    }

    /// The file rows in the order the tray's selection walks them, the staged
    /// rows then the left-out rows, each with the list it sits in.
    pub fn file_rows(&self) -> impl Iterator<Item = (FileSide, &ContextFile)> {
        let staged = self.staged.iter().map(|file| (FileSide::Staged, file));
        let left_out = self.left_out.iter().map(|file| (FileSide::LeftOut, file));
        staged.chain(left_out)
    }
}

/// Queue a read of the open commit draft's context behind every git write
/// queued before it.
///
/// With no draft open this does nothing. The read waits its turn in the git
/// queue, so it sees the repository every earlier write left. A draft closed
/// before the read's turn reads nothing, and a read that lands after its draft
/// is gone is dropped.
pub fn reload(stoat: &mut Stoat) {
    let ws = stoat.active_workspace_mut();
    let epoch = ws.diff_changes_epoch;
    let Some(wait) = ws.commit_wait.as_mut() else {
        return;
    };
    wait.context_stamp = epoch;

    // No key, because a keyed job replaces a queued one in place, which would
    // move this read ahead of a write queued after the one it replaced.
    let job = GitJob::new("commit context read", None, |stoat: &mut Stoat| {
        let wait = stoat.active_workspace().commit_wait.as_ref()?;
        let repo = stoat.git_host.discover(&wait.draft.workdir)?;
        let fs = stoat.fs_host.clone();
        Some(Box::new(move || {
            let context = CommitContext::read(&*repo, &*fs);
            Box::new(move |stoat: &mut Stoat| {
                if let Some(wait) = stoat.active_workspace_mut().commit_wait.as_mut() {
                    wait.land_context(context);
                }
            }) as GitLanding
        }) as GitWork)
    });
    git_jobs::enqueue(stoat, job);
}

/// Queue a read of the open commit draft's context once the repository has
/// moved since the last one, and answer whether it queued one.
///
/// It answers true only on the pass that queues, since [`reload`] stamps the
/// draft before it queues. A read moves no epoch, so the pump cannot feed
/// itself.
pub fn pump(stoat: &mut Stoat) -> bool {
    let ws = stoat.active_workspace();
    let stale = ws
        .commit_wait
        .as_ref()
        .is_some_and(|wait| wait.context_stamp != ws.diff_changes_epoch);
    if stale {
        reload(stoat);
    }
    stale
}

/// The upstream HEAD's branch tracks, or `None` for a branch that tracks none.
fn read_upstream(repo: &dyn GitRepo) -> Option<Upstream> {
    let (name, (ahead, behind)) = repo.upstream_name().zip(repo.upstream_divergence())?;
    Some(Upstream {
        name,
        ahead,
        behind,
        last_push: repo.last_push_time(),
    })
}

/// The recent commits of HEAD on `branch`, and how many commits HEAD holds
/// past the local `main`, as [`CommitContext::recent`] and
/// [`CommitContext::since_main`] state them.
fn read_recent(repo: &dyn GitRepo, branch: Option<&str>) -> (Vec<RecentCommit>, Option<usize>) {
    let ahead = branch
        .and_then(|branch| git_status::main_tip(repo, branch))
        .and_then(|tip| {
            let (ahead, _) = repo.divergence("HEAD", git_status::MAIN)?;
            (ahead > 0).then_some((tip, ahead))
        });
    let (commits, since_main) = match (ahead, repo.resolve_rev("HEAD")) {
        (Some((tip, ahead)), Some(head)) => {
            (repo.log_range(&head, &tip, SINCE_MAIN_CAP), Some(ahead))
        },
        _ => (repo.log_commits(None, RECENT_CAP), None),
    };

    let recent = commits
        .into_iter()
        .map(|commit| {
            let (prefix, subject) = split_summary(&commit.summary);
            RecentCommit {
                prefix: prefix.to_string(),
                subject: subject.to_string(),
                short_sha: commit.short_sha,
                time: commit.time,
            }
        })
        .collect();
    (recent, since_main)
}

/// A commit summary split into its conventional-commit prefix, through the
/// colon, and the rest with its leading spaces trimmed.
///
/// The prefix is a run of ASCII lowercase letters, an optional scope in
/// parentheses, an optional `!`, and a colon that ends the summary or comes
/// before a space. A summary with no such prefix answers an empty prefix and
/// the whole summary.
fn split_summary(summary: &str) -> (&str, &str) {
    let Some((head, tail)) = summary.split_once(':') else {
        return ("", summary);
    };
    if !(tail.is_empty() || tail.starts_with(' ')) || !is_commit_type(head) {
        return ("", summary);
    }
    (&summary[..=head.len()], tail.trim_start_matches(' '))
}

/// Whether `head` is a conventional-commit type, with an optional scope of one
/// or more characters in parentheses and an optional `!` after it.
fn is_commit_type(head: &str) -> bool {
    let head = head.strip_suffix('!').unwrap_or(head);
    let (kind, scope) = match head.strip_suffix(')') {
        Some(open) => match open.split_once('(') {
            Some((kind, scope)) => (kind, Some(scope)),
            None => return false,
        },
        None => (head, None),
    };
    let scoped = scope.is_none_or(|scope| {
        !scope.is_empty() && !scope.contains(|c: char| c == ')' || c.is_whitespace())
    });
    !kind.is_empty() && kind.bytes().all(|byte| byte.is_ascii_lowercase()) && scoped
}

#[cfg(test)]
mod tests {
    use super::{
        BranchFacts, CommitContext, ContextFile, FileSide, KindTag, RECENT_CAP, RecentCommit,
        SINCE_MAIN_CAP, TraySelection, Upstream, split_summary,
    };
    use crate::host::{FakeFs, FakeGit, FakeRepoBuilder, FsHost, GitHost, LocalFs, LocalGit};
    use git2::{Repository, Signature};
    use std::path::{Path, PathBuf};

    /// The context of the repo that `seed` builds at `/repo`, whose working
    /// files sit on a fake filesystem the builder writes.
    fn read(seed: impl FnOnce(&mut FakeRepoBuilder<'_>)) -> CommitContext {
        let host = FakeGit::new();
        let fs = FakeFs::new();
        seed(&mut host.add_repo("/repo").with_fs(&fs));
        let repo = host
            .discover(Path::new("/repo"))
            .expect("the repo is seeded");
        CommitContext::read(&*repo, &fs)
    }

    fn file(path: &str, tag: KindTag, added: u32, deleted: u32) -> ContextFile {
        ContextFile {
            path: PathBuf::from(path),
            tag,
            added,
            deleted,
        }
    }

    #[test]
    fn each_kind_reads_as_its_three_letter_tag() {
        assert_eq!(
            [
                KindTag::Modified,
                KindTag::New,
                KindTag::Deleted,
                KindTag::Moved,
                KindTag::Untracked,
            ]
            .map(KindTag::text),
            ["mod", "new", "del", "mov", "unt"],
        );
    }

    /// The staged files list by path with the index's kind and lines, and the
    /// left-out files list the tracked ones by path before the untracked ones.
    #[test]
    fn a_read_lists_the_staged_files_then_what_the_commit_leaves_out() {
        let context = read(|repo| {
            repo.head_file("src/theme.rs", "a")
                .staged_file("src/theme.rs", "b")
                .lines("src/theme.rs", 41, 18)
                .staged_file("src/status.rs", "x")
                .lines("src/status.rs", 19, 0)
                .head_file("c.rs", "c")
                .staged_file("c.rs", "")
                .remove_index_file("c.rs")
                .lines("c.rs", 0, 7)
                .renamed("d.rs", "e.rs", "d")
                .modified("src/mod.rs", "a", "b")
                .lines("src/mod.rs", 6, 2)
                .deleted("gone.rs", "x")
                .lines("gone.rs", 0, 1)
                .untracked("docs/status.md")
                .lines("docs/status.md", 30, 0);
        });
        let staged_lines = context.staged_lines();

        assert_eq!(
            (context.staged, context.left_out, staged_lines),
            (
                vec![
                    file("c.rs", KindTag::Deleted, 0, 7),
                    file("e.rs", KindTag::Moved, 0, 0),
                    file("src/status.rs", KindTag::New, 19, 0),
                    file("src/theme.rs", KindTag::Modified, 41, 18),
                ],
                vec![
                    file("gone.rs", KindTag::Deleted, 0, 1),
                    file("src/mod.rs", KindTag::Modified, 6, 2),
                    file("docs/status.md", KindTag::Untracked, 30, 0),
                ],
                (60, 25),
            ),
        );
    }

    /// A file both sides of the index change lists on each side with that
    /// side's lines. Its second row is a deletion when the disk lost the file,
    /// and a file the index dropped but the disk still holds lists as
    /// untracked too. A file moved on disk alone lists as moved.
    #[test]
    fn a_file_changed_on_both_sides_lists_in_both() {
        let dir = tempfile::tempdir().expect("create a tempdir");
        let root = dir.path();
        let repo = Repository::init(root).expect("init a repo");
        let write = |name: &str, text: &str| {
            LocalFs
                .write(&root.join(name), text.as_bytes())
                .expect("write");
        };
        let stage = |name: &str| {
            let mut index = repo.index().expect("index");
            index.add_path(Path::new(name)).expect("stage");
            index.write().expect("write the index");
        };
        write("a.rs", "one\n");
        write("both.rs", "one\n");
        write("gone.rs", "one\n");
        write("old.rs", "the text a move takes along\n");
        write("rm.rs", "kept in the head\n");
        for name in ["a.rs", "both.rs", "gone.rs", "old.rs", "rm.rs"] {
            stage(name);
        }
        {
            let mut index = repo.index().expect("index");
            let tree = repo
                .find_tree(index.write_tree().expect("write a tree"))
                .expect("find the tree");
            let sig = Signature::now("test", "t@t").expect("sign");
            repo.commit(Some("HEAD"), &sig, &sig, "c", &tree, &[])
                .expect("commit");
        }
        write("a.rs", "two\n");
        write("both.rs", "two\n");
        stage("both.rs");
        write("both.rs", "three\n");
        write("rm.rs", "staged before the delete\n");
        stage("rm.rs");
        LocalFs.remove_file(&root.join("rm.rs")).expect("delete");
        LocalFs
            .rename(&root.join("old.rs"), &root.join("new.rs"))
            .expect("move");
        {
            let mut index = repo.index().expect("index");
            index.remove_path(Path::new("gone.rs")).expect("unstage");
            index.write().expect("write the index");
        }

        let git = LocalGit::new().discover(root).expect("discover the repo");
        let context = CommitContext::read(&*git, &LocalFs);

        assert_eq!(
            (context.staged, context.left_out),
            (
                vec![
                    file("both.rs", KindTag::Modified, 1, 1),
                    file("gone.rs", KindTag::Deleted, 0, 1),
                    file("rm.rs", KindTag::Modified, 1, 1),
                ],
                vec![
                    file("a.rs", KindTag::Modified, 1, 1),
                    file("both.rs", KindTag::Modified, 1, 1),
                    file("new.rs", KindTag::Moved, 0, 0),
                    file("rm.rs", KindTag::Deleted, 0, 1),
                    file("gone.rs", KindTag::Untracked, 1, 0),
                ],
            ),
        );
    }

    #[test]
    fn a_clean_tree_reads_empty() {
        assert_eq!(read(|_| {}), CommitContext::default());
    }

    /// Seed `c1`, `c2` on it, and `c3` on that, where HEAD points.
    fn three_commits(repo: &mut FakeRepoBuilder<'_>) {
        repo.commit_with_message("c1", "one", &[])
            .commit_with_parent_message("c2", "c1", "feat(stoat_kit): lex Kit", &[])
            .commit_with_parent_message("c3", "c2", "settle ends early", &[]);
    }

    fn commit(sha: &str, prefix: &str, subject: &str, time: i64) -> RecentCommit {
        RecentCommit {
            short_sha: sha.to_string(),
            prefix: prefix.to_string(),
            subject: subject.to_string(),
            time,
        }
    }

    #[test]
    fn a_summary_splits_at_its_conventional_prefix() {
        assert_eq!(
            [
                "feat(stoat_kit): parse Kit",
                "fix: settle",
                "refactor(a)!: split",
                "feat!: drop",
                "chore:",
                "Merge branch 'x'",
                "see http://x.test",
                "Revert \"feat: x\"",
                "WIP: thing",
                "feat(): x",
                "note:tight",
                "fix(a b): x",
                "fix(a)b): x",
                "fix): x",
                ": x",
            ]
            .map(split_summary),
            [
                ("feat(stoat_kit):", "parse Kit"),
                ("fix:", "settle"),
                ("refactor(a)!:", "split"),
                ("feat!:", "drop"),
                ("chore:", ""),
                ("", "Merge branch 'x'"),
                ("", "see http://x.test"),
                ("", "Revert \"feat: x\""),
                ("", "WIP: thing"),
                ("", "feat(): x"),
                ("", "note:tight"),
                ("", "fix(a b): x"),
                ("", "fix(a)b): x"),
                ("", "fix): x"),
                ("", ": x"),
            ],
        );
    }

    /// A branch reads its upstream with the counts and the last push, and the
    /// commits HEAD holds past `main`, newest first.
    #[test]
    fn a_branch_reads_its_upstream_and_its_commits_since_main() {
        let context = read(|repo| {
            three_commits(repo);
            repo.branch("main", "c1")
                .branch("ermine", "c3")
                .set_head_branch("ermine")
                .upstream("origin/ermine", 2, 0)
                .last_push(1_700_000_100);
        });

        assert_eq!(
            (context.branch, context.recent, context.since_main),
            (
                Some(BranchFacts {
                    name: "ermine".to_string(),
                    upstream: Some(Upstream {
                        name: "origin/ermine".to_string(),
                        ahead: 2,
                        behind: 0,
                        last_push: Some(1_700_000_100),
                    }),
                }),
                vec![
                    commit("c3", "", "settle ends early", 1_700_000_002),
                    commit("c2", "feat(stoat_kit):", "lex Kit", 1_700_000_001),
                ],
                Some(2),
            ),
        );
    }

    /// On `main` itself, with no local `main`, and with nothing past `main`,
    /// the list is HEAD's latest commits and counts none past `main`.
    #[test]
    fn with_no_main_to_measure_the_list_is_heads_latest_commits() {
        let on_main = read(|repo| {
            three_commits(repo);
            repo.branch("main", "c3").set_head_branch("main");
        });
        let no_main = read(|repo| {
            three_commits(repo);
            repo.branch("ermine", "c3").set_head_branch("ermine");
        });
        let at_main = read(|repo| {
            three_commits(repo);
            repo.branch("main", "c3")
                .branch("ermine", "c3")
                .set_head_branch("ermine");
        });
        let latest = vec![
            commit("c3", "", "settle ends early", 1_700_000_002),
            commit("c2", "feat(stoat_kit):", "lex Kit", 1_700_000_001),
            commit("c1", "", "one", 1_700_000_000),
        ];

        assert_eq!(
            [on_main, no_main, at_main].map(|context| (context.recent, context.since_main)),
            [
                (latest.clone(), None),
                (latest.clone(), None),
                (latest, None)
            ],
        );
    }

    #[test]
    fn a_detached_head_has_no_branch_facts() {
        let context = read(|repo| {
            three_commits(repo);
            repo.branch("main", "c1");
        });
        assert_eq!(
            (context.branch, context.recent.len(), context.since_main),
            (None, 3, None),
        );
    }

    #[test]
    fn a_branch_with_no_upstream_names_none() {
        let context = read(|repo| {
            three_commits(repo);
            repo.branch("ermine", "c3")
                .set_head_branch("ermine")
                .last_push(1);
        });
        assert_eq!(
            context.branch,
            Some(BranchFacts {
                name: "ermine".to_string(),
                upstream: None,
            }),
        );
    }

    /// A base commit `c0` and `count` commits on it named from `k000`, each
    /// the parent of the next, answering the last one's sha.
    fn seed_steps(repo: &mut FakeRepoBuilder<'_>, count: usize) -> String {
        repo.commit_with_message("c0", "base", &[]);
        let mut parent = "c0".to_string();
        for n in 0..count {
            let sha = format!("k{n:03}");
            repo.commit_with_parent_message(&sha, &parent, "step", &[]);
            parent = sha;
        }
        parent
    }

    /// A branch further past `main` than the cap lists the newest commits up
    /// to the cap and counts every one.
    #[test]
    fn the_recent_list_stops_at_the_cap() {
        let context = read(|repo| {
            let tip = seed_steps(repo, SINCE_MAIN_CAP + 3);
            repo.branch("main", "c0")
                .branch("ermine", &tip)
                .set_head_branch("ermine");
        });
        let shas: Vec<&str> = context
            .recent
            .iter()
            .map(|commit| commit.short_sha.as_str())
            .collect();

        assert_eq!(
            (
                shas.len(),
                context.since_main,
                shas.first().copied(),
                shas.last().copied()
            ),
            (
                SINCE_MAIN_CAP,
                Some(SINCE_MAIN_CAP + 3),
                Some("k302"),
                Some("k003")
            ),
        );
    }

    /// A branch with no `main` to measure against lists HEAD's latest commits,
    /// up to the shorter cap.
    #[test]
    fn a_branch_with_no_main_to_measure_lists_head_s_latest_commits_to_their_cap() {
        let context = read(|repo| {
            let tip = seed_steps(repo, RECENT_CAP + 3);
            repo.branch("main", &tip).set_head_branch("main");
        });

        assert_eq!(
            (context.recent.len(), context.since_main),
            (RECENT_CAP, None)
        );
    }

    #[test]
    fn a_move_stops_at_the_first_and_the_last_row() {
        let mut tray = TraySelection::default();
        let selected = [(-1, 3), (5, 3), (-1, 3), (1, 0)].map(|(delta, rows)| {
            tray.step(delta, rows);
            tray.selected
        });
        assert_eq!(selected, [0, 2, 1, 0]);
    }

    #[test]
    fn a_scroll_stops_at_the_newest_commit_and_at_the_last_window() {
        let mut tray = TraySelection::default();
        let scrolls = [-1, 1, 5, -1].map(|delta| {
            tray.scroll_recent(delta, 8, 6);
            tray.recent_scroll
        });
        let stale = [0, -1].map(|delta| {
            let mut tray = TraySelection {
                recent_scroll: 9,
                ..TraySelection::default()
            };
            tray.scroll_recent(delta, 8, 6);
            tray.recent_scroll
        });
        let mut short = TraySelection::default();
        short.scroll_recent(3, 4, 6);

        assert_eq!(
            (scrolls, stale, short.recent_scroll),
            ([0, 1, 2, 1], [2, 1], 0),
        );
    }

    #[test]
    fn the_selection_walks_the_staged_rows_then_the_left_out_rows() {
        let context = CommitContext {
            staged: vec![file("a.rs", KindTag::Modified, 0, 0)],
            left_out: vec![
                file("b.rs", KindTag::Modified, 0, 0),
                file("c.rs", KindTag::Untracked, 0, 0),
            ],
            ..CommitContext::default()
        };

        assert_eq!(
            context
                .file_rows()
                .map(|(side, file)| (side, file.path.clone()))
                .collect::<Vec<_>>(),
            [
                (FileSide::Staged, PathBuf::from("a.rs")),
                (FileSide::LeftOut, PathBuf::from("b.rs")),
                (FileSide::LeftOut, PathBuf::from("c.rs")),
            ],
        );
    }
}
