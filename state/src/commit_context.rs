//! The facts a commit message is written against.
//!
//! A reader writing a commit message wants to see what the commit takes, what
//! it leaves behind, and where the branch stands, without leaving the message.
//! [`CommitContext::read`] gathers the files from the host and touches no
//! editor state, so it runs on the blocking pool.

use crate::{
    git_status::{self, RowKind},
    host::{FsHost, GitRepo, StagedKind},
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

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

/// What a commit takes from the index and what it leaves behind.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommitContext {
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
        Self {
            staged,
            left_out: tracked,
        }
    }

    /// The lines the staged files add and delete in all, the totals the
    /// Staged head shows beside its file count.
    pub fn staged_lines(&self) -> (u32, u32) {
        self.staged.iter().fold((0, 0), |(added, deleted), file| {
            (added + file.added, deleted + file.deleted)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{CommitContext, ContextFile, KindTag};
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
}
