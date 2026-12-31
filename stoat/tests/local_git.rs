// These tests exercise LocalGit against real git repositories, so they
// materialize working trees in a tempdir with std::fs directly.
#![allow(clippy::disallowed_methods)]

use git2::{FileMode, Oid, Repository, Signature};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::Permissions,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};
use stoat::{
    host::{
        CommitFileChangeKind, GitApplyError, GitHost, GitRepo, LocalGit, RebaseTodo, RebaseTodoOp,
        git::{DeletedBy, FileChange, FileKind, HunkTallies},
    },
    workspace::diff,
};

/// On-disk git repo for integration-testing [`LocalGit`].
struct TestRepo {
    repo: Repository,
    _dir: tempfile::TempDir,
}

impl TestRepo {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("create tempdir");
        let repo = Repository::init(dir.path()).expect("init repo");
        Self { repo, _dir: dir }
    }

    fn path(&self) -> &Path {
        self.repo.workdir().expect("repo has workdir")
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path().join(name)
    }

    fn write(&self, name: &str, content: &str) -> &Self {
        let path = self.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent dirs");
        }
        std::fs::write(&path, content).expect("write file");
        self
    }

    fn stage(&self, name: &str) -> &Self {
        let mut index = self.repo.index().expect("index");
        index.add_path(Path::new(name)).expect("add path");
        index.write().expect("write index");
        self
    }

    fn write_and_stage(&self, name: &str, content: &str) -> &Self {
        self.write(name, content).stage(name)
    }

    /// Mark the staged entry at `name` executable in the index.
    fn mark_executable(&self, name: &str) -> &Self {
        let mut index = self.repo.index().expect("index");
        let mut entry = index.get_path(Path::new(name), 0).expect("entry");
        entry.mode = u32::from(FileMode::BlobExecutable);
        index.add(&entry).expect("re-add executable");
        index.write().expect("write index");
        self
    }

    fn commit(&self, message: &str) -> &Self {
        let mut index = self.repo.index().expect("index");
        let tree_id = index.write_tree().expect("write tree");
        let tree = self.repo.find_tree(tree_id).expect("find tree");
        let sig = Signature::now("test", "t@t").expect("sig");
        let parents: Vec<_> = self
            .repo
            .head()
            .ok()
            .and_then(|h| h.peel_to_commit().ok())
            .into_iter()
            .collect();
        let parent_refs: Vec<_> = parents.iter().collect();
        self.repo
            .commit(Some("HEAD"), &sig, &sig, message, &tree, &parent_refs)
            .expect("commit");
        self
    }

    fn commit_file(&self, name: &str, content: &str) -> &Self {
        self.write_and_stage(name, content).commit("c")
    }

    /// Move `from` to `to` on disk and in the index, the way `git mv` does.
    fn git_mv(&self, from: &str, to: &str) -> &Self {
        std::fs::rename(self.join(from), self.join(to)).expect("rename file");
        let mut index = self.repo.index().expect("index");
        index.remove_path(Path::new(from)).expect("remove old path");
        index.add_path(Path::new(to)).expect("add new path");
        index.write().expect("write index");
        self
    }

    fn head_sha(&self) -> String {
        self.repo
            .head()
            .expect("HEAD")
            .peel_to_commit()
            .expect("commit")
            .id()
            .to_string()
    }

    /// Commit a flat tree of `files` onto `parent_sha`, pointing `refname`
    /// (e.g. `refs/heads/theirs`) at the new commit. Leaves HEAD and the
    /// working tree untouched, so a divergent branch can be built to merge.
    fn commit_flat_tree_on(
        &self,
        refname: &str,
        parent_sha: &str,
        files: &[(&str, &str)],
        message: &str,
    ) -> String {
        let mut builder = self.repo.treebuilder(None).expect("treebuilder");
        for (name, content) in files {
            let oid = self.repo.blob(content.as_bytes()).expect("blob");
            builder
                .insert(name, oid, FileMode::Blob.into())
                .expect("insert");
        }
        let tree = self
            .repo
            .find_tree(builder.write().expect("write tree"))
            .expect("find tree");
        let parent = self
            .repo
            .find_commit(Oid::from_str(parent_sha).expect("oid"))
            .expect("parent");
        let sig = Signature::now("test", "t@t").expect("sig");
        self.repo
            .commit(Some(refname), &sig, &sig, message, &tree, &[&parent])
            .expect("commit")
            .to_string()
    }

    /// Commit a merge of `other_sha` into HEAD, keeping HEAD's tree.
    ///
    /// The tree is the first parent's, so the merge adds a second parent edge
    /// without changing any file. That is all a first-parent walk reads.
    fn merge_commit(&self, other_sha: &str, message: &str) -> String {
        let head = self
            .repo
            .head()
            .expect("HEAD")
            .peel_to_commit()
            .expect("head commit");
        let other = self
            .repo
            .find_commit(Oid::from_str(other_sha).expect("oid"))
            .expect("other commit");
        let tree = head.tree().expect("head tree");
        let sig = Signature::now("test", "t@t").expect("sig");
        self.repo
            .commit(Some("HEAD"), &sig, &sig, message, &tree, &[&head, &other])
            .expect("commit")
            .to_string()
    }
}

fn staged_blob(workdir: &Path, rel: &str) -> Option<String> {
    staged_file(workdir, rel).map(|(_, text)| text)
}

/// The mode and the text that the index holds at `rel`.
fn staged_file(workdir: &Path, rel: &str) -> Option<(u32, String)> {
    let repo = Repository::open(workdir).ok()?;
    let mut index = repo.index().ok()?;
    index.read(true).ok()?;
    let entry = index.get_path(Path::new(rel), 0)?;
    let blob = repo.find_blob(entry.id).ok()?;
    let text = std::str::from_utf8(blob.content()).ok()?;
    Some((entry.mode, text.to_string()))
}

/// Each changed file as its path, whether it is staged, and whether it is
/// untracked.
fn file_states(repo: &dyn GitRepo) -> Vec<(PathBuf, bool, bool)> {
    repo.changed_files()
        .into_iter()
        .map(|file| (file.path, file.staged, file.untracked))
        .collect()
}

#[test]
fn discover_finds_repo() {
    let tr = TestRepo::new();
    let host = LocalGit::new();
    assert!(host.discover(tr.path()).is_some());
}

#[test]
fn discover_returns_none_outside_repo() {
    let dir = tempfile::tempdir().unwrap();
    let host = LocalGit::new();
    assert!(host.discover(dir.path()).is_none());
}

#[test]
fn workdir_returns_repo_workdir() {
    let tr = TestRepo::new();
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    assert_eq!(repo.workdir().as_deref(), Some(tr.path()));
}

/// Against a named commit the list is what happened since it, which includes
/// everything committed on top. The uncommitted list cannot answer that: with a
/// clean tree it is empty however far back the base points.
#[test]
fn changed_files_from_lists_work_committed_since_the_base() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1");
    let base = tr.head_sha();
    tr.commit_file("b.rs", "new file");
    tr.commit_file("a.rs", "v2");

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    assert!(
        repo.changed_files().is_empty(),
        "the tree is clean, so nothing is uncommitted",
    );
    assert_eq!(
        repo.changed_files_from(&base)
            .iter()
            .map(|f| f.path.strip_prefix(tr.path()).unwrap().to_path_buf())
            .collect::<Vec<_>>(),
        [PathBuf::from("a.rs"), PathBuf::from("b.rs")],
        "both commits since the base are in the list",
    );
}

/// A working-tree edit and a commit since the base are the same answer to the
/// question this list asks, so they appear alike and once each.
#[test]
fn changed_files_from_folds_the_worktree_in_with_the_commits() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1");
    tr.commit_file("b.rs", "v1");
    let base = tr.head_sha();
    tr.commit_file("a.rs", "v2");
    tr.write("a.rs", "v3");
    tr.write("b.rs", "edited but never committed");

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    assert_eq!(
        repo.changed_files_from(&base)
            .iter()
            .map(|f| f.path.strip_prefix(tr.path()).unwrap().to_path_buf())
            .collect::<Vec<_>>(),
        [PathBuf::from("a.rs"), PathBuf::from("b.rs")],
        "the file edited twice appears once, beside the one only edited",
    );
}

/// A base the repository cannot resolve yields nothing rather than quietly
/// answering against some other base, which would send a reader to a file that
/// has not changed at all.
#[test]
fn changed_files_from_an_unknown_base_is_empty() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1");
    tr.write("a.rs", "v2");

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    assert!(!repo.changed_files().is_empty(), "the tree is dirty");
    assert!(
        repo.changed_files_from("0000000000000000000000000000000000000000")
            .is_empty()
    );
}

/// A change staged and then reverted on disk has still happened since the base,
/// and the index is the only place that says so. Reading the working tree alone
/// would call the file untouched and leave a staged hunk unreachable.
#[test]
fn changed_files_from_sees_a_staged_change_the_worktree_reverted() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1");
    let base = tr.head_sha();
    tr.write_and_stage("a.rs", "v2");
    tr.write("a.rs", "v1");

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    assert_eq!(
        repo.changed_files_from(&base)
            .iter()
            .map(|f| f.path.strip_prefix(tr.path()).unwrap().to_path_buf())
            .collect::<Vec<_>>(),
        [PathBuf::from("a.rs")],
        "the staged edit counts even with the working file back at the base",
    );
}

#[test]
fn changed_files_empty_when_clean() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "fn main() {}");
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    assert!(repo.changed_files().is_empty());
}

#[test]
fn changed_files_detects_modified() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1");
    tr.write("a.rs", "v2");
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let files = repo.changed_files();
    assert_eq!(files.len(), 1);
    assert!(!files[0].staged);
    assert!(!files[0].untracked, "tracked modification is not untracked");
    assert!(files[0].path.ends_with("a.rs"));
}

#[test]
fn changed_files_staged_first() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1").commit_file("b.rs", "v1");
    tr.write_and_stage("b.rs", "v2");
    tr.write("a.rs", "v2");
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let files = repo.changed_files();
    assert_eq!(files.len(), 2);
    assert!(files[0].staged);
    assert!(files[0].path.ends_with("b.rs"));
    assert!(!files[1].staged);
    assert!(files[1].path.ends_with("a.rs"));
}

#[test]
fn changed_files_deduplicates_staged_and_unstaged() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1");
    tr.write_and_stage("a.rs", "v2");
    tr.write("a.rs", "v3");
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let files = repo.changed_files();
    assert_eq!(files.len(), 1);
    assert!(files[0].staged);
}

/// The two sides are counted apart, unlike `changed_files`, which resolves each
/// file to one side. A half-staged file is work waiting on both, so the bar's
/// tally has to see it twice.
#[test]
fn hunk_tallies_count_each_side_independently() {
    let tr = TestRepo::new();
    tr.commit_file("staged.rs", "v1")
        .commit_file("unstaged.rs", "v1")
        .commit_file("both.rs", "v1");

    tr.write_and_stage("staged.rs", "v2");
    tr.write("unstaged.rs", "v2");
    tr.write("untracked.rs", "v1");
    tr.write_and_stage("both.rs", "v2").write("both.rs", "v3");

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let tallies = repo.hunk_tallies();
    assert_eq!(
        (tallies.staged, tallies.unstaged),
        (2, 3),
        "both.rs counts on each side, and the untracked file counts as unstaged"
    );
}

#[test]
fn content_at_reads_the_named_commit_not_head() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1");
    let first = tr.head_sha();
    tr.commit_file("a.rs", "v2");

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    assert_eq!(
        repo.content_at(&first, &tr.join("a.rs")).as_deref(),
        Some("v1")
    );
    assert_eq!(repo.head_content(&tr.join("a.rs")).as_deref(), Some("v2"));
}

#[test]
fn content_at_is_none_off_the_commit() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1");
    let first = tr.head_sha();
    tr.commit_file("later.rs", "v1");

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    assert_eq!(
        repo.content_at(&first, &tr.join("later.rs")),
        None,
        "a file the commit predates is absent from its tree"
    );
    assert_eq!(
        repo.content_at("dead0000", &tr.join("a.rs")),
        None,
        "and an unknown sha resolves to nothing"
    );
}

/// Two edits with untouched lines between them are two hunks, which is the
/// whole point of counting hunks rather than files: one file can hold any
/// amount of work.
#[test]
fn hunk_tallies_count_separated_edits_apart() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "one\ntwo\nthree\nfour\nfive\n");
    tr.write("a.rs", "ONE\ntwo\nthree\nfour\nFIVE\n");

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let tallies = repo.hunk_tallies();
    assert_eq!(
        (tallies.staged, tallies.unstaged),
        (0, 2),
        "the first and last lines are two hunks, not one changed file",
    );
    assert_eq!(
        tallies.per_file,
        vec![(PathBuf::from("a.rs"), 2)],
        "and the file carries both against HEAD, named the way a diff names it",
    );
}

/// Two edits with only whitespace-only lines between them are one hunk, the
/// grouping the editor's gutter and change walk use.
#[test]
fn hunk_tallies_count_edits_a_blank_line_apart_as_one() {
    let tally = |head: &str, working: &str| {
        let tr = TestRepo::new();
        tr.commit_file("a.rs", head);
        tr.write("a.rs", working);
        let tallies = LocalGit::new().discover(tr.path()).unwrap().hunk_tallies();
        (tallies.staged, tallies.unstaged, tallies.per_file)
    };
    let one = (0, 1, vec![(PathBuf::from("a.rs"), 1)]);
    assert_eq!(
        [
            tally("one\n\nthree\nfour\nfive\n", "ONE\n\nTHREE\nfour\nfive\n"),
            tally("one\n\n\nfour\nfive\n", "ONE\n\n\nFOUR\nfive\n"),
            tally(
                "one\n  \nthree\nfour\nfive\n",
                "ONE\n  \nTHREE\nfour\nfive\n"
            ),
        ],
        [one.clone(), one.clone(), one],
        "a blank line, two blank lines, and a spaces-only line each join the edits",
    );
}

/// Staging one of two edits splits them across the index. Each side diffs
/// against its own neighbour, so each sees one hunk and the total rises.
#[test]
fn hunk_tallies_split_a_half_staged_file_across_both_sides() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "one\ntwo\nthree\nfour\nfive\n");
    tr.write_and_stage("a.rs", "ONE\ntwo\nthree\nfour\nfive\n");
    tr.write("a.rs", "ONE\ntwo\nthree\nfour\nFIVE\n");

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let tallies = repo.hunk_tallies();
    assert_eq!(
        (tallies.staged, tallies.unstaged),
        (1, 1),
        "one edit sits in the index and one in the working tree",
    );
    assert_eq!(
        tallies.per_file,
        vec![(PathBuf::from("a.rs"), 2)],
        "while against HEAD the file still carries both",
    );
    assert_eq!(
        tallies.unstaged_per_file,
        vec![(PathBuf::from("a.rs"), 1)],
        "and against the index it carries the one edit left unstaged",
    );
}

/// An untracked file has no HEAD blob, so its whole content is the work. It
/// counts as unstaged, the same side `changed_files` puts it on.
#[test]
fn hunk_tallies_count_an_untracked_file_as_unstaged() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "one\n");
    tr.write("new.rs", "fresh\n");

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let tallies = repo.hunk_tallies();
    assert_eq!((tallies.staged, tallies.unstaged), (0, 1));
    assert_eq!(tallies.per_file, vec![(PathBuf::from("new.rs"), 1)]);
}

/// An untracked file's whole content is its one hunk, so a file holding no
/// content holds no hunk either. The tally still names the file among its
/// changes, so a list of the changed files shows it.
#[test]
fn hunk_tallies_count_an_empty_untracked_file_as_nothing() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "one\n");
    tr.write("empty.rs", "");

    let repo = LocalGit::new().discover(tr.path()).unwrap();

    assert_eq!(
        repo.hunk_tallies(),
        HunkTallies {
            changes: vec![FileChange {
                path: PathBuf::from("empty.rs"),
                kind: FileKind::Untracked,
                unstaged: true,
            }],
            ..Default::default()
        },
        "an empty file adds no line, so it owes no hunk",
    );
}

/// The tally names its untracked files apart from its tracked edits. A list of
/// the work in the tree uses the names to leave a scratch file out.
#[test]
fn hunk_tallies_list_only_the_untracked_files_as_untracked() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "one\n");
    tr.write("a.rs", "two\n");
    tr.write("new.rs", "fresh\n");

    let tallies = LocalGit::new().discover(tr.path()).unwrap().hunk_tallies();
    assert_eq!(
        (tallies.per_file, tallies.untracked),
        (
            vec![(PathBuf::from("a.rs"), 1), (PathBuf::from("new.rs"), 1)],
            vec![PathBuf::from("new.rs")],
        ),
    );
}

#[test]
fn hunk_tallies_are_zero_on_a_clean_repo() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1");
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    assert_eq!(repo.hunk_tallies(), Default::default());
}

/// A move is one file at a new address, not a file destroyed and another
/// invented. Without the pairing the old path lists as a whole-file deletion
/// and the new one as a whole-file addition.
#[test]
fn changed_files_reports_a_staged_move_as_one_renamed_entry() {
    let tr = TestRepo::new();
    tr.commit_file("old.rs", "fn main() {}");
    tr.git_mv("old.rs", "new.rs");

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let files = repo.changed_files();

    assert_eq!(
        files.len(),
        1,
        "a move is one entry, not a delete plus an add"
    );
    assert!(files[0].staged);
    assert_eq!(files[0].path, tr.join("new.rs"));
    assert_eq!(
        files[0].renamed_from.as_deref(),
        Some(tr.join("old.rs").as_path())
    );
}

#[test]
fn hunk_tallies_are_zero_for_a_pure_move() {
    let tr = TestRepo::new();
    tr.commit_file("old.rs", "fn main() {}");
    tr.git_mv("old.rs", "new.rs");

    let repo = LocalGit::new().discover(tr.path()).unwrap();

    assert_eq!(
        repo.hunk_tallies(),
        HunkTallies {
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
        "moving a file edits no line, so it owes no hunks on either side",
    );
}

/// Only the edit counts. The move contributes nothing, because the content it
/// carried across is diffed against the blob it came from.
#[test]
fn hunk_tallies_count_only_the_edit_in_a_move_plus_edit() {
    let tr = TestRepo::new();
    tr.commit_file("old.rs", "a\nb\nc\nd\ne\nf\ng\nh\n");
    tr.git_mv("old.rs", "new.rs");
    tr.write_and_stage("new.rs", "a\nb\nc\nD\ne\nf\ng\nh\n");

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let tallies = repo.hunk_tallies();

    assert_eq!(
        (tallies.staged, tallies.unstaged),
        (1, 0),
        "the one edited line is the only hunk the move carries",
    );
    assert_eq!(tallies.per_file, vec![(PathBuf::from("new.rs"), 1)]);
}

/// The tally names how each changed file stands against HEAD. An edit, a
/// deletion, an untracked file, a file new in the index, and a move that also
/// edits a line each take their kind, and the move names the path it left and
/// git's similarity. Only the files the working tree changes over the index
/// read as unstaged.
#[test]
fn hunk_tallies_name_each_file_s_kind() {
    let tr = TestRepo::new();
    let twenty: String = (1..=20).map(|n| format!("line {n}\n")).collect();
    tr.commit_file("a.rs", "one\n")
        .commit_file("gone.rs", "gone\n")
        .commit_file("old.rs", &twenty);
    tr.write("a.rs", "two\n")
        .write("fresh.rs", "fresh\n")
        .write_and_stage("staged.rs", "staged\n")
        .git_mv("old.rs", "moved.rs")
        .write("moved.rs", &twenty.replace("line 10\n", "LINE 10\n"));
    std::fs::remove_file(tr.join("gone.rs")).expect("remove gone.rs");

    let tallies = LocalGit::new().discover(tr.path()).unwrap().hunk_tallies();
    let similarity = match tallies
        .change(Path::new("moved.rs"))
        .map(|change| &change.kind)
    {
        Some(FileKind::Moved { similarity, .. }) => *similarity,
        _ => 0,
    };

    let change = |path: &str, kind, unstaged| FileChange {
        path: PathBuf::from(path),
        kind,
        unstaged,
    };
    let moved = FileKind::Moved {
        from: PathBuf::from("old.rs"),
        similarity,
    };
    assert_eq!(
        (
            tallies.changes.clone(),
            tallies.change(Path::new("absent.rs")),
            (50..100).contains(&similarity),
        ),
        (
            vec![
                change("a.rs", FileKind::Modified, true),
                change("fresh.rs", FileKind::Untracked, true),
                change("gone.rs", FileKind::Deleted, true),
                change("moved.rs", moved, true),
                change("staged.rs", FileKind::New, false),
            ],
            None,
            true,
        ),
    );
}

/// A file renamed on disk and never staged reads as a move too, since the
/// tally pairs the deleted path with the untracked one that matches it. The
/// move is the working tree's alone, so it reads as unstaged.
#[test]
fn an_unstaged_move_reads_as_moved() {
    let tr = TestRepo::new();
    tr.commit_file("old.rs", "fn main() {}\n");
    std::fs::rename(tr.join("old.rs"), tr.join("new.rs")).expect("rename file");

    let tallies = LocalGit::new().discover(tr.path()).unwrap().hunk_tallies();
    assert_eq!(
        tallies.changes,
        vec![FileChange {
            path: PathBuf::from("new.rs"),
            kind: FileKind::Moved {
                from: PathBuf::from("old.rs"),
                similarity: 100,
            },
            unstaged: true,
        }],
    );
}

/// Each side counts the lines it changes against its own neighbor, the index
/// against HEAD and the working tree against the index. An untracked file adds
/// every line it holds.
#[test]
fn change_line_stats_count_each_side_against_its_neighbor() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "one\ntwo\nthree\n");
    tr.write_and_stage("a.rs", "ONE\ntwo\nthree\nfour\n")
        .write("a.rs", "ONE\ntwo\n")
        .write_and_stage("b.rs", "b\n")
        .write("new.rs", "x\ny\n");

    let stats = LocalGit::new()
        .discover(tr.path())
        .unwrap()
        .change_line_stats();
    assert_eq!(
        (stats.staged, stats.unstaged),
        (
            vec![(PathBuf::from("a.rs"), 2, 1), (PathBuf::from("b.rs"), 1, 0)],
            vec![
                (PathBuf::from("a.rs"), 0, 2),
                (PathBuf::from("new.rs"), 2, 0)
            ],
        ),
    );
}

/// A move lists under its new path and counts only the lines it edits, both
/// when the index holds it and when only the working tree does.
#[test]
fn change_line_stats_count_only_the_edit_in_a_move() {
    let tr = TestRepo::new();
    tr.commit_file("old.rs", "a\nb\nc\nd\ne\nf\ng\nh\n")
        .commit_file("left.rs", "fn main() {}\n");
    tr.git_mv("old.rs", "new.rs");
    tr.write_and_stage("new.rs", "a\nb\nc\nD\ne\nf\ng\nh\n");
    std::fs::rename(tr.join("left.rs"), tr.join("right.rs")).expect("rename file");

    let stats = LocalGit::new()
        .discover(tr.path())
        .unwrap()
        .change_line_stats();
    assert_eq!(
        (stats.staged, stats.unstaged),
        (
            vec![(PathBuf::from("new.rs"), 1, 1)],
            vec![(PathBuf::from("right.rs"), 0, 0)],
        ),
    );
}

/// A file that turns into a symlink arrives as a deletion and an addition of
/// one path, and the two count together as that path's lines.
#[cfg(unix)]
#[test]
fn change_line_stats_fold_a_type_change_into_one_entry() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "x\ny\n");
    std::fs::remove_file(tr.join("a.rs")).expect("remove file");
    std::os::unix::fs::symlink("target", tr.join("a.rs")).expect("create symlink");

    let stats = LocalGit::new()
        .discover(tr.path())
        .unwrap()
        .change_line_stats();
    assert_eq!(
        (stats.staged, stats.unstaged),
        (vec![], vec![(PathBuf::from("a.rs"), 1, 2)]),
    );
}

/// Unstaging returns an index entry to HEAD's, or takes it out of the index
/// for a path HEAD lacks, and the working tree keeps both edits.
#[test]
fn unstage_path_resets_each_index_entry_to_head() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1");
    tr.write_and_stage("a.rs", "v2")
        .write_and_stage("b.rs", "new");

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    repo.unstage_path(&tr.join("a.rs")).unwrap();
    repo.unstage_path(Path::new("b.rs")).unwrap();

    assert_eq!(
        (staged_blob(tr.path(), "a.rs"), file_states(&*repo)),
        (
            Some("v1".to_string()),
            vec![
                (tr.join("a.rs"), false, false),
                (tr.join("b.rs"), false, true)
            ],
        ),
    );
}

/// Marking a file that the working tree no longer holds stages its deletion,
/// as `git add` does on a removed path.
#[test]
fn mark_resolved_stages_a_deleted_file() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1");
    std::fs::remove_file(tr.join("a.rs")).expect("remove file");

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    repo.mark_resolved(Path::new("a.rs")).unwrap();

    assert_eq!(
        (staged_blob(tr.path(), "a.rs"), file_states(&*repo)),
        (None, vec![(tr.join("a.rs"), true, false)]),
    );
}

/// Before the first commit there is no HEAD entry to return to, so unstaging
/// takes the path out of the index.
#[test]
fn unstage_path_on_an_unborn_branch_leaves_the_file_untracked() {
    let tr = TestRepo::new();
    tr.write_and_stage("a.rs", "new");

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    repo.unstage_path(Path::new("a.rs")).unwrap();

    assert_eq!(file_states(&*repo), [(tr.join("a.rs"), false, true)]);
}

/// The reset writes the whole index, so an entry that another handle staged
/// after this handle first read the index survives the write.
#[test]
fn unstage_path_keeps_an_entry_another_handle_wrote() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1");
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    repo.unstage_path(Path::new("a.rs")).unwrap();

    tr.write_and_stage("b.rs", "new");
    repo.unstage_path(Path::new("a.rs")).unwrap();

    assert_eq!(staged_blob(tr.path(), "b.rs").as_deref(), Some("new"));
}

#[test]
fn changed_files_reports_an_unstaged_move_as_one_entry() {
    let tr = TestRepo::new();
    tr.commit_file("old.rs", "fn main() {}");
    std::fs::rename(tr.join("old.rs"), tr.join("new.rs")).expect("rename file");

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let files = repo.changed_files();

    assert_eq!(
        files.len(),
        1,
        "an unstaged move is still one file at a new address"
    );
    assert!(!files[0].staged);
    assert_eq!(files[0].path, tr.join("new.rs"));
    assert_eq!(
        files[0].renamed_from.as_deref(),
        Some(tr.join("old.rs").as_path())
    );
}

#[test]
fn rename_source_answers_only_for_the_new_side_of_a_move() {
    let tr = TestRepo::new();
    tr.commit_file("old.rs", "fn main() {}")
        .commit_file("kept.rs", "v1");
    tr.git_mv("old.rs", "new.rs");
    tr.write("kept.rs", "v2");

    let repo = LocalGit::new().discover(tr.path()).unwrap();

    assert_eq!(
        repo.rename_source(&tr.join("new.rs")),
        Some(tr.join("old.rs"))
    );
    assert_eq!(
        repo.rename_source(&tr.join("kept.rs")),
        None,
        "an edit is not a move"
    );
    assert_eq!(
        repo.rename_source(&tr.join("old.rs")),
        None,
        "the old path is gone, not moved"
    );
}

#[test]
fn changed_files_reports_untracked_on_no_commits() {
    let tr = TestRepo::new();
    tr.write("new.rs", "x");
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let files = repo.changed_files();
    assert_eq!(files.len(), 1);
    assert!(!files[0].staged);
    assert!(files[0].untracked, "untracked file carries the flag");
    assert!(files[0].path.ends_with("new.rs"));
}

#[test]
fn head_content_reads_blob() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "fn main() {}");
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    assert_eq!(
        repo.head_content(&tr.join("a.rs")).as_deref(),
        Some("fn main() {}")
    );
}

#[test]
fn blob_text_arrives_with_normalized_line_endings() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "one\r\ntwo\r\n");
    tr.write_and_stage("a.rs", "one\r\nTWO\r\n");
    let repo = LocalGit::new().discover(tr.path()).unwrap();

    assert_eq!(
        repo.head_content(&tr.join("a.rs")).as_deref(),
        Some("one\ntwo\n"),
        "a CRLF HEAD blob reads back as the buffer holds it"
    );
    assert_eq!(
        repo.index_content(&tr.join("a.rs")).as_deref(),
        Some("one\nTWO\n"),
        "a CRLF index blob reads back as the buffer holds it"
    );
}

#[test]
fn head_content_none_for_new_file() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1");
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    assert!(repo.head_content(&tr.join("b.rs")).is_none());
}

#[test]
fn head_content_none_on_orphan_branch() {
    let tr = TestRepo::new();
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    assert!(repo.head_content(&tr.join("a.rs")).is_none());
}

#[test]
fn apply_to_index_stages_modification() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "old\n");
    tr.write("a.rs", "new\n");
    let patch = "diff --git a/a.rs b/a.rs\n\
                 --- a/a.rs\n\
                 +++ b/a.rs\n\
                 @@ -1,1 +1,1 @@\n\
                 -old\n\
                 +new\n";
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    repo.apply_to_index(patch).expect("apply ok");
    assert_eq!(staged_blob(tr.path(), "a.rs").as_deref(), Some("new\n"));
}

/// libgit2 writes the post-image entry at 100644 when the patch states no
/// mode, so staging a hunk of a script gives its mode back.
#[test]
fn apply_to_index_keeps_an_executable_mode() {
    let tr = TestRepo::new();
    tr.write_and_stage("run.sh", "echo old\n")
        .mark_executable("run.sh")
        .commit("c1");
    tr.write("run.sh", "echo new\n");
    let patch = "diff --git a/run.sh b/run.sh\n\
                 --- a/run.sh\n\
                 +++ b/run.sh\n\
                 @@ -1,1 +1,1 @@\n\
                 -echo old\n\
                 +echo new\n";
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    repo.apply_to_index(patch).expect("apply ok");

    assert_eq!(
        staged_file(tr.path(), "run.sh"),
        Some((0o100755, "echo new\n".to_string())),
    );
}

/// A patch carries neither the mode nor the line ends of the file it adds, so
/// both are what `git add` stores for the file on disk, which goes by the
/// attributes of the repository. The patch for a link holds the text behind it,
/// so the link goes in as a plain file.
#[test]
fn apply_to_index_adds_a_file_with_its_mode_and_endings() {
    let tr = TestRepo::new();
    tr.commit_file(".gitattributes", "*.txt text\n")
        .write("run.sh", "one\r\ntwo\r\n")
        .write("note.txt", "one\r\ntwo\r\n");
    std::fs::set_permissions(tr.join("run.sh"), Permissions::from_mode(0o755)).expect("set mode");
    std::os::unix::fs::symlink("run.sh", tr.join("link.sh")).expect("make link");
    let repo = LocalGit::new().discover(tr.path()).unwrap();

    let stored = ["run.sh", "note.txt", "link.sh"].map(|rel| {
        let patch = format!(
            "diff --git a/{rel} b/{rel}\n\
             new file mode 100644\n\
             --- /dev/null\n\
             +++ b/{rel}\n\
             @@ -0,0 +1,1 @@\n\
             +one\n"
        );
        repo.apply_to_index(&patch).expect("apply ok");
        staged_file(tr.path(), rel)
    });
    assert_eq!(
        stored,
        [
            (0o100755, "one\r\n"),
            (0o100644, "one\n"),
            (0o100644, "one\n"),
        ]
        .map(|(mode, text)| Some((mode, text.to_string()))),
    );
}

/// A blob with no line end does not tell which endings the file has, so they
/// come from the file on disk. The mode is still the entry's, also when another
/// handle changed it after this one first read the index.
#[test]
fn apply_to_index_fills_an_empty_blob_with_the_endings_on_disk() {
    let tr = TestRepo::new();
    tr.commit_file("run.sh", "");
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    assert_eq!(repo.index_content(&tr.join("run.sh")).as_deref(), Some(""));
    tr.mark_executable("run.sh").write("run.sh", "one\r\n");

    let patch = "diff --git a/run.sh b/run.sh\n\
                 --- a/run.sh\n\
                 +++ b/run.sh\n\
                 @@ -0,0 +1,1 @@\n\
                 +one\n";
    repo.apply_to_index(patch).expect("apply ok");

    assert_eq!(
        staged_file(tr.path(), "run.sh"),
        Some((0o100755, "one\r\n".to_string())),
    );
}

/// The patch builder writes normalized lines, and the apply compares them byte
/// for byte against a blob committed with CRLF.
#[test]
fn apply_to_index_stages_into_a_crlf_blob() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "one\r\ntwo\r\n");
    let patch = "diff --git a/a.rs b/a.rs\n\
                 --- a/a.rs\n\
                 +++ b/a.rs\n\
                 @@ -1,2 +1,2 @@\n \
                 one\n\
                 -two\n\
                 +TWO\n";
    let repo = LocalGit::new().discover(tr.path()).unwrap();

    assert_eq!(
        (
            repo.apply_to_index(patch).is_ok(),
            staged_blob(tr.path(), "a.rs")
        ),
        (true, Some("one\r\nTWO\r\n".to_string())),
    );
}

/// The parser strips one byte from a line the no-newline marker follows, so
/// that line keeps its bare `\n` while the rest of the hunk takes `\r\n`.
#[test]
fn apply_to_index_keeps_an_unterminated_crlf_last_line() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "one\r\ntwo");
    let patch = "diff --git a/a.rs b/a.rs\n\
                 --- a/a.rs\n\
                 +++ b/a.rs\n\
                 @@ -1,2 +1,2 @@\n \
                 one\n\
                 -two\n\
                 \\ No newline at end of file\n\
                 +TWO\n\
                 \\ No newline at end of file\n";
    let repo = LocalGit::new().discover(tr.path()).unwrap();

    assert_eq!(
        (
            repo.apply_to_index(patch).is_ok(),
            staged_blob(tr.path(), "a.rs")
        ),
        (true, Some("one\r\nTWO".to_string())),
    );
}

#[test]
fn apply_to_index_stages_pure_addition() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "seed\n");
    tr.write("b.rs", "hello\n");
    let patch = "diff --git a/b.rs b/b.rs\n\
                 new file mode 100644\n\
                 --- /dev/null\n\
                 +++ b/b.rs\n\
                 @@ -0,0 +1,1 @@\n\
                 +hello\n";
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    repo.apply_to_index(patch).expect("apply ok");
    assert_eq!(staged_blob(tr.path(), "b.rs").as_deref(), Some("hello\n"));
}

#[test]
fn apply_to_index_stages_pure_deletion() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "gone\n");
    std::fs::remove_file(tr.join("a.rs")).unwrap();
    let patch = "diff --git a/a.rs b/a.rs\n\
                 deleted file mode 100644\n\
                 --- a/a.rs\n\
                 +++ /dev/null\n\
                 @@ -1,1 +0,0 @@\n\
                 -gone\n";
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    repo.apply_to_index(patch).expect("apply ok");
    assert!(
        staged_blob(tr.path(), "a.rs").is_none(),
        "index should no longer have a.rs"
    );
}

#[test]
fn apply_to_index_rejects_malformed_patch() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "x\n");
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let err = repo
        .apply_to_index("not a patch")
        .expect_err("garbage must fail");
    let GitApplyError::Backend { reason, .. } = err;
    assert!(!reason.is_empty(), "error message must be non-empty");
}

#[test]
fn apply_to_index_rejects_conflicting_patch() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "actual\n");
    let patch = "diff --git a/a.rs b/a.rs\n\
                 --- a/a.rs\n\
                 +++ b/a.rs\n\
                 @@ -1,1 +1,1 @@\n\
                 -unexpected\n\
                 +new\n";
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let err = repo
        .apply_to_index(patch)
        .expect_err("conflicting context must fail");
    let GitApplyError::Backend { reason, .. } = err;
    assert!(
        reason.ends_with(r#"(a.rs: index line 1 is "actual" but patch expects "unexpected")"#),
        "reason must name the file and the diverging line, got: {reason}"
    );
}

#[test]
fn commit_tree_reads_all_blobs() {
    let tr = TestRepo::new();
    tr.write_and_stage("a.rs", "hello a")
        .write_and_stage("sub/b.rs", "hello b")
        .commit("c1");
    let sha = tr.head_sha();
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let tree = repo.commit_tree(&sha).expect("tree");
    assert_eq!(
        tree.get(Path::new("a.rs")).map(String::as_str),
        Some("hello a")
    );
    assert_eq!(
        tree.get(Path::new("sub/b.rs")).map(String::as_str),
        Some("hello b")
    );
    assert_eq!(tree.len(), 2);
}

/// Reading only the changed blobs has to land on the same answer as comparing
/// the two whole trees, which is what the trait's own default does.
///
/// The saving is invisible in the result, so the differential against the
/// trees is the only thing that says the faster path is also the right one.
#[test]
fn changed_contents_agrees_with_diffing_the_whole_trees() {
    let tr = TestRepo::new();
    tr.write_and_stage("keep.rs", "unchanged")
        .write_and_stage("edit.rs", "before")
        .write_and_stage("gone.rs", "removed later")
        .commit("c1");
    let first = tr.head_sha();

    tr.write_and_stage("edit.rs", "after")
        .write_and_stage("added.rs", "new file")
        .commit("c2");
    {
        let mut index = tr.repo.index().expect("index");
        index.remove_path(Path::new("gone.rs")).expect("remove");
        index.write().expect("write index");
    }
    tr.commit("c3");
    let last = tr.head_sha();

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let base: BTreeMap<PathBuf, String> = repo.commit_tree(&first).expect("base tree");
    let new: BTreeMap<PathBuf, String> = repo.commit_tree(&last).expect("new tree");

    let mut expected: Vec<(PathBuf, String, String)> = Vec::new();
    for rel in base.keys().chain(new.keys()).collect::<BTreeSet<_>>() {
        let before = base.get(rel).cloned().unwrap_or_default();
        let after = new.get(rel).cloned().unwrap_or_default();
        if before != after {
            expected.push((rel.clone(), before, after));
        }
    }

    let mut got = repo
        .changed_contents(Some(&first), &last)
        .expect("changed contents");
    got.sort_by(|a, b| a.0.cmp(&b.0));

    assert_eq!(got, expected);
    assert!(
        !got.iter().any(|(rel, _, _)| rel == Path::new("keep.rs")),
        "an unchanged file is never read, let alone reported",
    );
}

/// A commit that touches a binary still yields its text changes.
///
/// `commit_tree` refuses a whole tree holding any non-UTF-8 blob, so a
/// repository with one image in it could not be reviewed at all. Reading only
/// what changed drops the file a review could not show and keeps the rest.
#[test]
fn changed_contents_skips_a_changed_binary_and_keeps_the_text() {
    let tr = TestRepo::new();
    std::fs::write(tr.join("logo.png"), [0xff, 0xd8, 0x00, 0x01]).expect("write binary");
    tr.stage("logo.png")
        .write_and_stage("a.rs", "v1")
        .commit("c1");
    let first = tr.head_sha();

    // The binary changes too, so it reaches the diff rather than being absent
    // from it, which is what makes this exercise the skip.
    std::fs::write(tr.join("logo.png"), [0xff, 0xd8, 0x00, 0x02]).expect("rewrite binary");
    tr.stage("logo.png")
        .write_and_stage("a.rs", "v2")
        .commit("c2");
    let second = tr.head_sha();

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    assert!(
        repo.commit_tree(&second).is_none(),
        "the whole-tree read gives up over the binary",
    );
    assert_eq!(
        repo.changed_contents(Some(&first), &second),
        Some(vec![(
            PathBuf::from("a.rs"),
            "v1".to_string(),
            "v2".to_string()
        )]),
    );
}

/// A file whose mode changed but whose bytes did not is not a changed file.
///
/// The tree diff reports it as a delta all the same, so it is the one case
/// where the equal-contents check earns its keep. Reporting it would put a file
/// with nothing to show into a review.
#[test]
fn changed_contents_ignores_a_mode_only_change() {
    let tr = TestRepo::new();
    tr.write_and_stage("run.sh", "echo hi").commit("c1");
    let first = tr.head_sha();

    tr.mark_executable("run.sh").commit("c2");
    let second = tr.head_sha();

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    assert_ne!(first, second, "the mode change made a commit of its own");
    assert_eq!(
        repo.changed_contents(Some(&first), &second),
        Some(Vec::new())
    );
}

#[test]
fn commit_tree_unknown_sha_returns_none() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "x");
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    assert!(repo.commit_tree("bad-sha").is_none());
    assert!(repo.commit_tree(&"0".repeat(40)).is_none());
}

#[test]
fn parent_sha_follows_first_parent() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1");
    let c1 = tr.head_sha();
    tr.commit_file("a.rs", "v2");
    let c2 = tr.head_sha();

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    assert_eq!(repo.parent_sha(&c2), Some(c1));
}

#[test]
fn parent_sha_root_commit_returns_none() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "root");
    let root = tr.head_sha();
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    assert!(repo.parent_sha(&root).is_none());
}

#[test]
fn log_commits_walks_first_parent_from_head() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1");
    tr.commit_file("a.rs", "v2");
    tr.commit_file("a.rs", "v3");

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let log = repo.log_commits(None, 10);
    assert_eq!(log.len(), 3, "three commits on this branch");
    assert_eq!(log[0].summary, "c");
    let shas: Vec<_> = log.iter().map(|c| c.sha.clone()).collect();
    let unique: BTreeSet<_> = shas.iter().collect();
    assert_eq!(unique.len(), 3, "shas must be distinct");
}

#[test]
fn log_commits_skips_a_merged_branch_and_keeps_both_parents() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "m1");
    let m1 = tr.head_sha();
    tr.commit_file("a.rs", "m2");
    let m2 = tr.head_sha();
    let side = tr.commit_flat_tree_on("refs/heads/theirs", &m1, &[("b.rs", "s1")], "s1");
    let merge = tr.merge_commit(&side, "merge");

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let log = repo.log_commits(None, 10);

    let shas: Vec<_> = log.iter().map(|c| c.sha.as_str()).collect();
    assert_eq!(shas, [merge.as_str(), m2.as_str(), m1.as_str()]);
    assert_eq!(log[0].parents, [m2.clone(), side.clone()]);
}

#[test]
fn log_commits_respects_limit_and_after() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1");
    tr.commit_file("a.rs", "v2");
    tr.commit_file("a.rs", "v3");

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let first = repo.log_commits(None, 2);
    assert_eq!(first.len(), 2);

    let second = repo.log_commits(Some(&first[1].sha), 10);
    assert_eq!(
        second.len(),
        1,
        "one commit remains after skipping the first two"
    );
    assert_ne!(second[0].sha, first[0].sha);
    assert_ne!(second[0].sha, first[1].sha);
}

#[test]
fn log_commits_empty_on_orphan_branch() {
    let tr = TestRepo::new();
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    assert!(repo.log_commits(None, 10).is_empty());
}

#[test]
fn commit_file_changes_reports_added_modified_deleted() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "alpha\n");
    tr.commit_file("b.rs", "beta\n");
    let add_sha = tr.head_sha();

    tr.write_and_stage("a.rs", "alpha-v2\n");
    tr.stage("b.rs");
    std::fs::remove_file(tr.join("b.rs")).unwrap();
    let mut index = tr.repo.index().unwrap();
    index.remove_path(Path::new("b.rs")).unwrap();
    index.write().unwrap();
    tr.commit("rewrite");
    let rewrite_sha = tr.head_sha();

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let changes_add = repo.commit_file_changes(&add_sha);
    assert!(
        changes_add
            .iter()
            .any(|c| c.rel_path == Path::new("b.rs") && c.kind == CommitFileChangeKind::Added)
    );

    let changes_rewrite = repo.commit_file_changes(&rewrite_sha);
    assert!(
        changes_rewrite
            .iter()
            .any(|c| c.rel_path == Path::new("a.rs") && c.kind == CommitFileChangeKind::Modified)
    );
    assert!(
        changes_rewrite
            .iter()
            .any(|c| c.rel_path == Path::new("b.rs") && c.kind == CommitFileChangeKind::Deleted)
    );
}

/// A move is one file at a new address. Listing it as a deletion beside an
/// addition doubles the entry count and hides that the content survived.
#[test]
fn commit_file_changes_reports_a_move_as_one_renamed_entry() {
    let tr = TestRepo::new();
    tr.commit_file("old.rs", "alpha\n");
    tr.git_mv("old.rs", "new.rs");
    tr.commit("move");

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let changes = repo.commit_file_changes(&tr.head_sha());

    assert_eq!(
        changes
            .iter()
            .map(|c| (c.rel_path.as_path(), c.kind, c.additions, c.deletions))
            .collect::<Vec<_>>(),
        vec![(Path::new("new.rs"), CommitFileChangeKind::Renamed, 0, 0)],
        "a move lists once at the destination and edits no line",
    );
}

/// The walk opens this path, so it has to name a file that exists at the
/// commit. A move reported as its old address opens nothing, and one reported
/// without pairing opens whichever of the two the delta list happens to sort
/// first.
#[test]
fn commit_first_path_names_a_renamed_file_once_at_its_destination() {
    let tr = TestRepo::new();
    // The old path sorts first, so an unpaired diff would name a file the
    // commit deleted.
    tr.commit_file("alpha.rs", "one\n");
    tr.git_mv("alpha.rs", "zeta.rs");
    tr.commit("move");

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let sha = tr.head_sha();

    assert_eq!(
        repo.commit_first_path(&sha).as_deref(),
        Some(Path::new("zeta.rs")),
        "the move names where the file went",
    );
    assert_eq!(
        repo.commit_first_path(&sha),
        repo.commit_file_changes(&sha)
            .into_iter()
            .next()
            .map(|change| change.rel_path),
        "and agrees with the listing it stands in for",
    );
    assert_eq!(
        repo.commit_first_path("nope"),
        None,
        "an unknown sha names no path",
    );
}

#[test]
fn amend_head_replaces_tree_and_updates_head() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1\n");
    let before = tr.head_sha();
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let new_tree = repo
        .tree_with_updates(
            &before,
            &[(PathBuf::from("a.rs"), Some("amended\n".to_string()))],
        )
        .expect("the amended tree builds");
    let new_sha = repo.amend_head(&new_tree, None).expect("amend ok");
    assert_ne!(new_sha, before, "amend must produce a new sha");
    let tree = repo.commit_tree(&new_sha).unwrap();
    assert_eq!(
        tree.get(Path::new("a.rs")).map(String::as_str),
        Some("amended\n")
    );
}

/// git writes a commit from its index, so an index left on the replaced commit
/// makes the next commit take the amend back.
#[test]
fn amend_head_carries_the_index_onto_the_amended_commit() {
    let tr = TestRepo::new();
    tr.write_and_stage("run.sh", "v1")
        .mark_executable("run.sh")
        .write_and_stage("gone.rs", "gone")
        .write_and_stage("other.rs", "other")
        .commit("c1");
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let tree = repo
        .tree_with_updates(
            &tr.head_sha(),
            &[
                (PathBuf::from("run.sh"), Some("v2".to_string())),
                (PathBuf::from("gone.rs"), None),
                (PathBuf::from("sub/added.rs"), Some("added".to_string())),
            ],
        )
        .expect("the amended tree builds");

    repo.unstage_path(Path::new("run.sh")).unwrap();
    tr.write_and_stage("run.sh", "staged")
        .write_and_stage("other.rs", "staged");
    repo.amend_head(&tree, None).expect("amend ok");

    let entries: Vec<_> = {
        let mut index = tr.repo.index().unwrap();
        index.read(true).unwrap();
        index
            .iter()
            .map(|entry| {
                let rel = String::from_utf8(entry.path).unwrap();
                let text = staged_blob(tr.path(), &rel).unwrap();
                format!("{:o} {rel} {text}", entry.mode)
            })
            .collect()
    };
    assert_eq!(
        entries,
        [
            "100644 other.rs staged",
            "100755 run.sh v2",
            "100644 sub/added.rs added",
        ],
        "each amended path should take the commit's entry, and no other path should change",
    );
}

/// A review walk detaches HEAD before it amends, so the branch it returns to
/// has to be carried onto the rewritten commit by ref alone.
#[test]
fn set_branch_target_moves_the_branch_and_leaves_head_detached() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1\n");
    let c1 = tr.head_sha();
    tr.commit_file("a.rs", "v1\nv2\n");
    let c2 = tr.head_sha();

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let branch = repo.head_branch().expect("the repo starts on a branch");
    repo.checkout_detached(&c1).expect("detach onto c1");
    repo.set_branch_target(&branch, &c1).expect("move branch");

    assert_eq!(
        (
            repo.local_branches(),
            repo.resolve_rev("HEAD"),
            repo.head_branch()
        ),
        (vec![(branch, c1.clone())], Some(c1), None),
        "the branch left {c2} for the detached commit and HEAD stayed detached",
    );
}

#[test]
fn set_branch_target_rejects_an_unknown_sha() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1\n");
    let head = tr.head_sha();

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let branch = repo.head_branch().expect("the repo starts on a branch");
    let moved = repo.set_branch_target(&branch, &"0".repeat(40));

    assert_eq!(
        (moved.is_ok(), repo.local_branches()),
        (false, vec![(branch, head)]),
        "a branch must not be pointed at a commit that does not exist",
    );
}

#[test]
fn rewrite_commit_cherry_picks_descendants() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1\n");
    let c1 = tr.head_sha();
    tr.commit_file("a.rs", "v1\nv2\n");
    let c2 = tr.head_sha();
    tr.commit_file("b.rs", "b1\n");
    let c3 = tr.head_sha();

    let repo = LocalGit::new().discover(tr.path()).unwrap();

    let mut tree = BTreeMap::new();
    tree.insert(PathBuf::from("a.rs"), "v1_rewritten\n".to_string());
    let result = repo
        .rewrite_commit(&c2, &tree, None, std::slice::from_ref(&c3))
        .expect("rewrite ok");
    assert_ne!(result.new_head, c3);
    assert!(result.mapping.contains_key(&c2));
    assert!(result.mapping.contains_key(&c3));

    let new_c2 = result.mapping.get(&c2).unwrap();
    let new_c2_tree = repo.commit_tree(new_c2).unwrap();
    assert_eq!(
        new_c2_tree.get(Path::new("a.rs")).map(String::as_str),
        Some("v1_rewritten\n")
    );

    let new_c3 = &result.new_head;
    let new_c3_tree = repo.commit_tree(new_c3).unwrap();
    assert_eq!(
        new_c3_tree.get(Path::new("b.rs")).map(String::as_str),
        Some("b1\n"),
        "descendant's additions carried through cherry-pick"
    );
    assert_eq!(
        repo.commit_tree(&c1)
            .unwrap()
            .get(Path::new("a.rs"))
            .map(String::as_str),
        Some("v1\n")
    );
}

#[test]
fn run_rebase_drop_skips_entry() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1\n");
    let c1 = tr.head_sha();
    tr.commit_file("b.rs", "b1\n");
    let c2 = tr.head_sha();
    tr.commit_file("c.rs", "c1\n");
    let c3 = tr.head_sha();

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let plan = vec![
        RebaseTodo {
            op: RebaseTodoOp::Drop,
            sha: c2.clone(),
            message: String::new(),
        },
        RebaseTodo {
            op: RebaseTodoOp::Pick,
            sha: c3.clone(),
            message: String::new(),
        },
    ];
    let new_head = repo.run_rebase(&c1, &plan).expect("rebase ok");
    let tree = repo.commit_tree(&new_head).unwrap();
    assert!(tree.contains_key(Path::new("a.rs")), "a.rs from c1 present");
    assert!(
        !tree.contains_key(Path::new("b.rs")),
        "b.rs from dropped c2 gone"
    );
    assert!(
        tree.contains_key(Path::new("c.rs")),
        "c.rs from picked c3 present"
    );
}

#[test]
fn commit_file_changes_unknown_sha_empty() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "x");
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    assert!(repo.commit_file_changes("nope").is_empty());
}

#[test]
fn apply_to_index_rejects_double_apply() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "v1\n");
    tr.write("a.rs", "v2\n");
    let patch = "diff --git a/a.rs b/a.rs\n\
                 --- a/a.rs\n\
                 +++ b/a.rs\n\
                 @@ -1,1 +1,1 @@\n\
                 -v1\n\
                 +v2\n";
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    repo.apply_to_index(patch).expect("first apply ok");
    let err = repo
        .apply_to_index(patch)
        .expect_err("context no longer matches on second apply");
    let GitApplyError::Backend { reason, .. } = err;
    assert!(
        reason.ends_with(r#"(a.rs: index line 1 is "v2" but patch expects "v1")"#),
        "reason must name the file and the already-applied line, got: {reason}"
    );
}

#[test]
fn conflicted_paths_and_stages_read_on_disk_index_conflicts() {
    let tr = merge_conflict_on_f("\n");
    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let f = tr.join("f.txt");
    assert_eq!(repo.conflicted_paths(), vec![f.clone()]);

    let stages = repo.conflict_stages(&f).expect("f.txt conflicted");
    assert_eq!(stages.ancestor.as_deref(), Some("base\n"));
    assert_eq!(stages.ours.as_deref(), Some("ours\n"));
    assert_eq!(stages.theirs.as_deref(), Some("theirs\n"));

    tr.write("f.txt", "merged\n");
    repo.mark_resolved(&f).expect("mark resolved");
    assert!(repo.conflicted_paths().is_empty());
    assert_eq!(staged_blob(tr.path(), "f.txt").as_deref(), Some("merged\n"));
}

/// An unmerged file has no stage 0 entry, so its base reads the ours stage,
/// the text HEAD brought to the merge, rather than an empty index. The read
/// holds while the working file is resolved but not staged, and a stage with
/// CRLF endings reads with the LF endings the buffer holds.
#[test]
fn an_unmerged_file_diffs_against_its_ours_stage() {
    let read = |eol: &str| {
        let tr = merge_conflict_on_f(eol);
        let repo = LocalGit::new().discover(tr.path()).unwrap();
        let f = tr.join("f.txt");
        let texts = || {
            let base =
                diff::base_texts(&*repo, &f, Some(&f), None).expect("a base for the unmerged file");
            (
                base.base.to_string(),
                base.staged_text.to_string(),
                base.staged_from.map(|from| from.to_string()),
            )
        };

        let conflicted = texts();
        tr.write("f.txt", "merged\n");
        [conflicted, texts()]
    };

    let ours = || {
        (
            "ours\n".to_string(),
            "ours\n".to_string(),
            Some("ours\n".to_string()),
        )
    };
    assert_eq!(
        [read("\n"), read("\r\n")],
        [[ours(), ours()], [ours(), ours()]]
    );
}

/// A repo whose f.txt is unmerged after a merge of a `theirs` branch into an
/// `ours` HEAD over a `base` commit, each one line ending in `eol`, with the
/// merged index on disk for a fresh discover handle.
fn merge_conflict_on_f(eol: &str) -> TestRepo {
    let tr = TestRepo::new();
    tr.commit_file("f.txt", &format!("base{eol}"));
    let base = tr.head_sha();

    let theirs = tr.commit_flat_tree_on(
        "refs/heads/theirs",
        &base,
        &[("f.txt", &format!("theirs{eol}"))],
        "theirs",
    );
    tr.commit_file("f.txt", &format!("ours{eol}"));

    {
        let oid = Oid::from_str(&theirs).expect("a commit sha");
        let annotated = tr
            .repo
            .find_annotated_commit(oid)
            .expect("the theirs commit");
        tr.repo
            .merge(&[&annotated], None, None)
            .expect("the merge runs");
    }
    tr.repo
        .index()
        .and_then(|mut index| index.write())
        .expect("the merged index writes");
    tr
}

/// The stage read is per file, so a set with more than one conflict has to
/// answer each name with its own three sides rather than whichever entry the
/// index walk reaches first.
#[test]
fn conflict_stages_answers_each_file_with_its_own_sides() {
    let tr = TestRepo::new();
    tr.commit_file("f.txt", "f base\n");
    tr.commit_file("g.txt", "g base\n");
    let base = tr.head_sha();

    let theirs = tr.commit_flat_tree_on(
        "refs/heads/theirs",
        &base,
        &[("f.txt", "f theirs\n"), ("g.txt", "g theirs\n")],
        "both on theirs",
    );
    tr.write_and_stage("f.txt", "f ours\n")
        .write_and_stage("g.txt", "g ours\n")
        .commit("both on ours");

    let annotated = tr
        .repo
        .find_annotated_commit(Oid::from_str(&theirs).unwrap())
        .unwrap();
    tr.repo.merge(&[&annotated], None, None).unwrap();
    tr.repo.index().unwrap().write().unwrap();

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let (f, g) = (tr.join("f.txt"), tr.join("g.txt"));
    assert_eq!(repo.conflicted_paths(), vec![f.clone(), g.clone()]);

    for (path, name) in [(&f, "f"), (&g, "g")] {
        let stages = repo.conflict_stages(path).expect("the file conflicted");
        assert_eq!(stages.path, *path);
        assert_eq!(stages.ancestor.as_deref(), Some(&*format!("{name} base\n")));
        assert_eq!(stages.ours.as_deref(), Some(&*format!("{name} ours\n")));
        assert_eq!(stages.theirs.as_deref(), Some(&*format!("{name} theirs\n")));
    }
}

#[test]
fn conflict_stages_add_add_conflict_has_no_ancestor() {
    let tr = TestRepo::new();
    tr.commit_file("f.txt", "base\n");
    let base = tr.head_sha();

    let theirs = tr.commit_flat_tree_on(
        "refs/heads/theirs",
        &base,
        &[("f.txt", "base\n"), ("g.txt", "theirs\n")],
        "add g on theirs",
    );
    tr.commit_file("g.txt", "ours\n");

    let annotated = tr
        .repo
        .find_annotated_commit(Oid::from_str(&theirs).unwrap())
        .unwrap();
    tr.repo.merge(&[&annotated], None, None).unwrap();
    tr.repo.index().unwrap().write().unwrap();

    let repo = LocalGit::new().discover(tr.path()).unwrap();
    let stages = repo
        .conflict_stages(&tr.join("g.txt"))
        .expect("g.txt conflicted");
    assert_eq!(stages.ancestor, None);
    assert_eq!(stages.ours.as_deref(), Some("ours\n"));
    assert_eq!(stages.theirs.as_deref(), Some("theirs\n"));
}

/// The tally names the side that deleted a conflicted file the other side
/// changed. A branch that removes `a.rs` and edits `b.rs`, merged into a head
/// that edits both, leaves both unmerged. Only `a.rs` is named, for theirs,
/// since both sides hold `b.rs`.
#[test]
fn hunk_tallies_name_the_side_that_deleted_a_conflicted_file() {
    let tr = TestRepo::new();
    tr.commit_file("a.rs", "a base\n");
    tr.commit_file("b.rs", "b base\n");
    let base = tr.head_sha();

    let theirs = tr.commit_flat_tree_on(
        "refs/heads/theirs",
        &base,
        &[("b.rs", "b theirs\n")],
        "drop a, edit b",
    );
    tr.write_and_stage("a.rs", "a ours\n")
        .write_and_stage("b.rs", "b ours\n")
        .commit("edit both");

    let annotated = tr
        .repo
        .find_annotated_commit(Oid::from_str(&theirs).unwrap())
        .unwrap();
    tr.repo.merge(&[&annotated], None, None).unwrap();
    tr.repo.index().unwrap().write().unwrap();

    let tallies = LocalGit::new().discover(tr.path()).unwrap().hunk_tallies();
    assert_eq!(
        (tallies.conflicted, tallies.deleted_in_conflict),
        (
            vec![PathBuf::from("a.rs"), PathBuf::from("b.rs")],
            vec![(PathBuf::from("a.rs"), DeletedBy::Theirs)],
        ),
    );
}
