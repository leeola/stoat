//! Where a workspace keeps its walkthroughs, and how they reach disk.
//!
//! Walkthroughs belong to a repository rather than to a machine, so they live
//! under the workspace root at `.stoat/walkthroughs/<slug>.json`, beside the
//! other workspace state stoat keeps. Cloning the repository brings the tours
//! along.
//!
//! The root is found by walking up to the enclosing git repository, which is
//! also what makes a stop's path meaningful: every [`Location`] is stored
//! relative to that root, so the same walkthrough resolves in any checkout.
//!
//! [`super`] holds the format and its pure operations. This module is the only
//! part of the feature that touches the filesystem, and it reaches it through
//! [`FsHost`] like the rest of stoat, so a caller substitutes a fake and the
//! store never opens a real file.

use crate::{host::FsHost, walkthrough::Walkthrough};
use git2::{Oid, Repository};
use snafu::{Location as ErrorLocation, OptionExt, ResultExt, Snafu};
use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};

/// Characters a slug holds after its first, which is narrower still.
///
/// A slug becomes a filename, so the rule doubles as the guard against a name
/// that escapes the walkthroughs directory. Neither `/` nor `.` passes, so
/// `..` and an absolute path are both unrepresentable.
pub(crate) const SLUG_MAX: usize = 64;

/// One walkthrough as [`list`] reports it, without loading its stops.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Summary {
    pub slug: String,
    pub title: String,
    pub stops: usize,
}

/// Failure finding a workspace or moving a walkthrough to or from disk.
#[derive(Debug, Snafu)]
#[snafu(visibility(pub(crate)))]
pub enum StoreError {
    #[snafu(display("no git workspace at or above {}", start.display()))]
    NoWorkspace {
        start: PathBuf,
        #[snafu(implicit)]
        location: ErrorLocation,
    },

    #[snafu(display(
        "'{slug}' is not a slug: lowercase letters, digits, and dashes only, \
         starting with a letter or digit, at most {SLUG_MAX} characters"
    ))]
    InvalidSlug {
        slug: String,
        #[snafu(implicit)]
        location: ErrorLocation,
    },

    #[snafu(display("no walkthrough '{slug}'"))]
    UnknownWalkthrough {
        slug: String,
        #[snafu(implicit)]
        location: ErrorLocation,
    },

    #[snafu(display("{}: {source}", path.display()))]
    Io {
        path: PathBuf,
        source: io::Error,
        #[snafu(implicit)]
        location: ErrorLocation,
    },

    #[snafu(display("{}: {source}", path.display()))]
    Json {
        path: PathBuf,
        source: serde_json::Error,
        #[snafu(implicit)]
        location: ErrorLocation,
    },
}

/// The workspace root at or above `start`, being the enclosing repository's
/// working tree.
///
/// Errors when nothing above `start` is a repository, or when the repository
/// found is bare and so has no working tree to store anything in. A caller that
/// knows its root passes it directly rather than calling this.
pub fn workspace_root(start: &Path) -> Result<PathBuf, StoreError> {
    let repo = Repository::discover(start)
        .ok()
        .context(NoWorkspaceSnafu { start })?;
    let workdir = repo.workdir().context(NoWorkspaceSnafu { start })?;
    Ok(workdir.to_path_buf())
}

/// Where `root`'s walkthroughs live, whether or not the directory exists yet.
///
/// [`save`] creates it. Every other operation treats an absent directory as a
/// workspace with no walkthroughs rather than an error.
pub fn walkthroughs_dir(root: &Path) -> PathBuf {
    root.join(".stoat").join("walkthroughs")
}

/// Read the walkthrough `slug` from `root`.
pub fn load(fs: &dyn FsHost, root: &Path, slug: &str) -> Result<Walkthrough, StoreError> {
    let path = walkthrough_path(root, slug)?;

    let json = match read_text(fs, &path) {
        Ok(json) => json,
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            return UnknownWalkthroughSnafu { slug }.fail();
        },
        Err(source) => return Err(source).context(IoSnafu { path }),
    };

    serde_json::from_str(&json).context(JsonSnafu { path })
}

/// Write `walkthrough` to `root` under its own slug, refreshing its recorded
/// commit.
///
/// The write is atomic, so an interrupted save leaves the previous walkthrough
/// intact rather than a truncated one.
///
/// `git_head` is taken from the workspace as it is now, not from what the
/// caller holds. A stop captured against one commit and saved after another
/// then records where the file actually was.
pub fn save(fs: &dyn FsHost, root: &Path, walkthrough: &Walkthrough) -> Result<(), StoreError> {
    let path = walkthrough_path(root, &walkthrough.slug)?;
    let dir = walkthroughs_dir(root);
    fs.create_dir_all(&dir).context(IoSnafu { path: &dir })?;

    let json = {
        let mut stored = walkthrough.clone();
        stored.git_head = head_commit(root);
        // A trailing newline, so the file reads as text to everything that
        // expects one, git diffs included.
        let mut json = serde_json::to_string_pretty(&stored).context(JsonSnafu { path: &path })?;
        json.push('\n');
        json
    };

    fs.write_atomic(&path, json.as_bytes())
        .context(IoSnafu { path })
}

/// Every walkthrough in `root`, loaded whole, in slug order.
///
/// A workspace with no walkthroughs directory has no walkthroughs, so that is
/// an empty list rather than an error.
///
/// A file that does not parse fails the whole call. The result has no room to
/// report one bad entry, and naming the broken file is more use than quietly
/// dropping a walkthrough the user knows they wrote.
pub fn load_all(fs: &dyn FsHost, root: &Path) -> Result<Vec<Walkthrough>, StoreError> {
    let dir = walkthroughs_dir(root);
    let entries = match fs.list_dir(&dir) {
        Ok(entries) => entries,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(source).context(IoSnafu { path: dir }),
    };

    let mut walkthroughs = Vec::new();
    for entry in entries {
        if entry.is_dir || !entry.name.ends_with(".json") {
            continue;
        }

        let path = dir.join(entry.name.as_str());
        let json = read_text(fs, &path).context(IoSnafu { path: &path })?;
        let walkthrough: Walkthrough =
            serde_json::from_str(&json).context(JsonSnafu { path: &path })?;
        walkthroughs.push(walkthrough);
    }

    walkthroughs.sort_by(|left, right| left.slug.cmp(&right.slug));
    Ok(walkthroughs)
}

/// Every walkthrough in `root` as a [`Summary`], in slug order.
///
/// It reads each file whole, so it comes back empty and fails exactly where
/// [`load_all`] does.
pub fn list(fs: &dyn FsHost, root: &Path) -> Result<Vec<Summary>, StoreError> {
    let summaries = load_all(fs, root)?
        .into_iter()
        .map(|walkthrough| Summary {
            slug: walkthrough.slug,
            title: walkthrough.title,
            stops: walkthrough.stops.len(),
        })
        .collect();
    Ok(summaries)
}

/// Remove the walkthrough `slug` from `root`.
pub fn delete(fs: &dyn FsHost, root: &Path, slug: &str) -> Result<(), StoreError> {
    let path = walkthrough_path(root, slug)?;
    match fs.remove_file(&path) {
        Ok(()) => Ok(()),
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            UnknownWalkthroughSnafu { slug }.fail()
        },
        Err(source) => Err(source).context(IoSnafu { path }),
    }
}

/// A reader over `root`'s files, shaped for [`super::validate`].
///
/// Resolves each workspace-relative path against `root` and returns its
/// content, or `None` when the file is gone. `None` is what turns a moved or
/// deleted file into a finding rather than an error, so an unreadable file and
/// a missing one are deliberately the same answer.
///
/// A path that leaves the workspace reads as `None` too. The check is on the
/// path's own components rather than on a canonicalized result, because
/// canonicalizing fails for a file that no longer exists, which is exactly the
/// case validation exists to report.
pub fn workspace_reader<'a>(fs: &'a dyn FsHost, root: &Path) -> impl Fn(&Path) -> Option<String> {
    let root = root.to_path_buf();
    move |relative: &Path| {
        if !stays_within(relative) {
            return None;
        }
        read_text(fs, &root.join(relative)).ok()
    }
}

/// A reader over `root`'s files at any commit, shaped for [`super::validate`].
///
/// A `None` commit reads the working tree the way [`workspace_reader`] does. A
/// full sha reads the path out of that commit's tree, whether or not the
/// working tree still holds the file, so a stop written over history reads the
/// code it was captured from. A short sha or a branch name finds no commit,
/// since [`resolve_commit`] turns those into the full sha a stop stores.
///
/// An unknown commit, a path the commit's tree lacks, content that is not
/// UTF-8, and a path that leaves the workspace all read as `None`, the answer a
/// missing file gives.
pub fn reader(fs: &dyn FsHost, root: &Path) -> impl Fn(Option<&str>, &Path) -> Option<String> {
    let workspace = workspace_reader(fs, root);
    let root = root.to_path_buf();
    move |commit: Option<&str>, relative: &Path| match commit {
        None => workspace(relative),
        Some(sha) => blob_at(&root, relative, sha),
    }
}

/// The full sha of the commit `rev` names in `root`'s repository.
///
/// `rev` is any revision `git rev-parse` accepts, such as a short sha, a
/// branch, or `HEAD~1`. A stop stores the sha rather than `rev`, so a branch
/// that moves later leaves the stop on the commit it was written over.
///
/// `None` when no commit answers to `rev`, or when `root` is outside a
/// repository.
pub fn resolve_commit(root: &Path, rev: &str) -> Option<String> {
    let repo = Repository::discover(root).ok()?;
    let commit = repo.revparse_single(rev).ok()?.peel_to_commit().ok()?;
    Some(commit.id().to_string())
}

/// The file at `path` as text.
///
/// Content that is not UTF-8 comes back as an `InvalidData` io error rather
/// than lossily, since a walkthrough file that decodes with replacement
/// characters is not the file that was written.
fn read_text(fs: &dyn FsHost, path: &Path) -> io::Result<String> {
    let mut bytes = Vec::new();
    fs.read(path, &mut bytes)?;
    String::from_utf8(bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.utf8_error()))
}

/// The text of `relative` in the tree of the commit `sha`, or `None` when any
/// step of the lookup fails.
///
/// `sha` names the commit exactly. `Oid::from_str` pads a short sha with zeros
/// rather than resolving it, so only the full form that [`resolve_commit`]
/// returns finds its commit.
///
/// `relative` is relative to the workspace `root`, and a commit's tree is
/// rooted at the repository, so a workspace below the working directory reads
/// under its own path there.
fn blob_at(root: &Path, relative: &Path, sha: &str) -> Option<String> {
    if !stays_within(relative) {
        return None;
    }

    let repo = Repository::discover(root).ok()?;
    let in_tree = below_workdir(&repo, root)?.join(relative);
    let commit = repo.find_commit(Oid::from_str(sha).ok()?).ok()?;
    let entry = commit.tree().ok()?.get_path(&in_tree).ok()?;
    let blob = entry.to_object(&repo).ok()?.peel_to_blob().ok()?;

    str::from_utf8(blob.content()).ok().map(str::to_owned)
}

/// Where `root` sits below `repo`'s working directory, empty when it is the
/// working directory itself.
///
/// The repository reports its working directory with every symlink resolved,
/// so `root` is canonicalized before the comparison. A root reached through a
/// symlink names the same directory under another spelling. `None` for a bare
/// repository, which has no working directory, and for a root outside it.
///
/// The canonicalization goes to the local filesystem rather than through
/// [`FsHost`], because git2 opens the repository there. A path that another
/// host resolves is not one the repository knows.
fn below_workdir(repo: &Repository, root: &Path) -> Option<PathBuf> {
    let root = fs::canonicalize(root).ok()?;
    root.strip_prefix(repo.workdir()?)
        .ok()
        .map(Path::to_path_buf)
}

/// Whether `path` names something inside the workspace it is resolved against.
///
/// A relative path made only of normal components has no way out, so those are
/// the only ones accepted. Everything else, including a bare `..` and any
/// absolute or root-prefixed form, is refused.
fn stays_within(path: &Path) -> bool {
    path.components()
        .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

/// The path the walkthrough `slug` occupies under `root`.
///
/// Validates the slug first, so a name that escapes the directory never reaches
/// the filesystem.
fn walkthrough_path(root: &Path, slug: &str) -> Result<PathBuf, StoreError> {
    if !is_slug(slug) {
        return InvalidSlugSnafu { slug }.fail();
    }
    Ok(walkthroughs_dir(root).join(format!("{slug}.json")))
}

/// Whether `slug` is a legal name for a walkthrough or a saved query.
///
/// Lowercase letters, digits, and dashes, starting with a letter or digit, and
/// at most [`SLUG_MAX`] characters. The leading-character rule keeps a name
/// from reading as a flag when it reaches a command line, and excluding `.` and
/// `/` is what makes the slug safe to join onto a directory.
pub(crate) fn is_slug(slug: &str) -> bool {
    let leads = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();

    !slug.is_empty()
        && slug.len() <= SLUG_MAX
        && slug.bytes().next().is_some_and(leads)
        && slug.bytes().all(|byte| leads(byte) || byte == b'-')
}

/// The commit `root`'s repository is on, as hex.
///
/// `None` outside a repository and before the first commit, since neither has a
/// commit to name. Both are ordinary states for a workspace someone is only
/// starting, so neither is an error.
fn head_commit(root: &Path) -> Option<String> {
    let repo = Repository::discover(root).ok()?;
    let head = repo.head().ok()?;
    Some(head.peel_to_commit().ok()?.id().to_string())
}

#[cfg(test)]
mod tests {
    use super::{
        Summary, delete, head_commit, list, load, load_all, read_text, reader, resolve_commit,
        save, walkthroughs_dir, workspace_reader, workspace_root,
    };
    use crate::{
        host::{FsHost, LocalFs},
        walkthrough::{Location, Point, Range, Walkthrough},
    };
    use git2::{Repository, Signature};
    use std::{
        os::unix,
        path::{Path, PathBuf},
    };
    use tempfile::TempDir;

    fn tour(slug: &str, title: &str) -> Walkthrough {
        let mut walkthrough = Walkthrough::new(slug.to_owned(), title.to_owned(), None);
        walkthrough
            .add_stop(
                None,
                "narration".to_owned(),
                Location {
                    path: PathBuf::from("a.rs"),
                    range: Range {
                        start: Point { line: 1, col: 1 },
                        end: Point { line: 1, col: 1 },
                    },
                    snippet: "x".to_owned(),
                },
                None,
                None,
            )
            .expect("append needs no anchor");
        walkthrough
    }

    /// A repository with one commit, so `head_commit` has something to find.
    fn repo_with_commit() -> TempDir {
        repo_with_files(&[("a.rs", "x\n")])
    }

    /// A repository with one commit holding `files`, each a path and its text.
    fn repo_with_files(files: &[(&str, &str)]) -> TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = Repository::init(dir.path()).expect("init");

        let mut index = repo.index().expect("index");
        for (path, text) in files {
            let absolute = dir.path().join(path);
            LocalFs
                .create_dir_all(absolute.parent().expect("a file has a parent"))
                .expect("mkdir");
            LocalFs.write(&absolute, text.as_bytes()).expect("write");
            index.add_path(Path::new(path)).expect("add");
        }
        index.write().expect("write index");
        let tree = repo
            .find_tree(index.write_tree().expect("write tree"))
            .expect("find tree");

        let sig = Signature::now("test", "t@t").expect("signature");
        repo.commit(Some("HEAD"), &sig, &sig, "c", &tree, &[])
            .expect("commit");

        dir
    }

    #[test]
    fn a_saved_walkthrough_loads_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let saved = tour("intro", "Intro");

        save(&LocalFs, dir.path(), &saved).expect("save");
        assert_eq!(load(&LocalFs, dir.path(), "intro").expect("load"), saved);
    }

    #[test]
    fn a_save_creates_the_walkthroughs_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(!walkthroughs_dir(dir.path()).exists(), "nothing there yet");

        save(&LocalFs, dir.path(), &tour("intro", "Intro")).expect("save");
        assert!(walkthroughs_dir(dir.path()).join("intro.json").exists());
    }

    /// The file is read by people and by git, both of which expect text.
    #[test]
    fn a_saved_file_is_pretty_json_ending_in_a_newline() {
        let dir = tempfile::tempdir().expect("tempdir");
        save(&LocalFs, dir.path(), &tour("intro", "Intro")).expect("save");

        let json =
            read_text(&LocalFs, &walkthroughs_dir(dir.path()).join("intro.json")).expect("read");
        assert!(json.ends_with("}\n"), "got {:?}", &json[json.len() - 8..]);
        assert!(json.contains("\n  \"slug\""), "indented, got {json}");
    }

    #[test]
    fn a_second_save_replaces_the_first() {
        let dir = tempfile::tempdir().expect("tempdir");
        save(&LocalFs, dir.path(), &tour("intro", "Intro")).expect("save");
        save(&LocalFs, dir.path(), &tour("intro", "Renamed")).expect("save");

        assert_eq!(
            load(&LocalFs, dir.path(), "intro").expect("load").title,
            "Renamed"
        );
        assert_eq!(
            list(&LocalFs, dir.path()).expect("list").len(),
            1,
            "the temp file the atomic write used is gone",
        );
    }

    #[test]
    fn list_reports_every_walkthrough_in_slug_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        save(&LocalFs, dir.path(), &tour("zebra", "Z")).expect("save");
        save(&LocalFs, dir.path(), &tour("alpha", "A")).expect("save");

        assert_eq!(
            list(&LocalFs, dir.path()).expect("list"),
            vec![
                Summary {
                    slug: "alpha".to_owned(),
                    title: "A".to_owned(),
                    stops: 1,
                },
                Summary {
                    slug: "zebra".to_owned(),
                    title: "Z".to_owned(),
                    stops: 1,
                },
            ]
        );
    }

    /// A workspace nobody has written a walkthrough in is empty, not broken.
    #[test]
    fn list_finds_nothing_before_the_first_save() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(list(&LocalFs, dir.path()).expect("list"), Vec::new());
    }

    #[test]
    fn load_all_returns_every_tour_in_slug_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (zebra, alpha) = (tour("zebra", "Z"), tour("alpha", "A"));
        save(&LocalFs, dir.path(), &zebra).expect("save");
        save(&LocalFs, dir.path(), &alpha).expect("save");

        assert_eq!(
            load_all(&LocalFs, dir.path()).expect("load all"),
            [alpha, zebra]
        );
    }

    #[test]
    fn delete_removes_the_walkthrough() {
        let dir = tempfile::tempdir().expect("tempdir");
        save(&LocalFs, dir.path(), &tour("intro", "Intro")).expect("save");

        delete(&LocalFs, dir.path(), "intro").expect("delete");
        assert_eq!(list(&LocalFs, dir.path()).expect("list"), Vec::new());
        assert!(
            delete(&LocalFs, dir.path(), "intro").is_err(),
            "already gone"
        );
    }

    #[test]
    fn loading_a_slug_nobody_saved_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(load(&LocalFs, dir.path(), "missing").is_err());
    }

    /// The slug becomes a filename, so the rule is also what keeps a name from
    /// reaching outside the walkthroughs directory.
    #[test]
    fn a_slug_that_is_not_a_slug_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        for slug in [
            "",
            "-lead",
            "Upper",
            "has space",
            "dot.ted",
            "a/b",
            "..",
            &"x".repeat(65),
        ] {
            assert!(load(&LocalFs, dir.path(), slug).is_err(), "loaded {slug:?}");
            assert!(
                delete(&LocalFs, dir.path(), slug).is_err(),
                "deleted {slug:?}"
            );
            assert!(
                save(&LocalFs, dir.path(), &tour(slug, "T")).is_err(),
                "saved {slug:?}",
            );
        }

        for slug in ["a", "0", "intro", "two-part-name", &"x".repeat(64)] {
            assert!(
                save(&LocalFs, dir.path(), &tour(slug, "T")).is_ok(),
                "refused {slug:?}"
            );
        }
    }

    #[test]
    fn save_records_the_commit_the_workspace_is_on() {
        let dir = repo_with_commit();
        let head = head_commit(dir.path()).expect("the repo has a commit");

        save(&LocalFs, dir.path(), &tour("intro", "Intro")).expect("save");
        assert_eq!(
            load(&LocalFs, dir.path(), "intro").expect("load").git_head,
            Some(head),
            "the saved head is the workspace's, not the caller's",
        );
    }

    #[test]
    fn a_workspace_with_no_commit_records_none() {
        let outside = tempfile::tempdir().expect("tempdir");
        save(&LocalFs, outside.path(), &tour("intro", "Intro")).expect("save");
        assert_eq!(
            load(&LocalFs, outside.path(), "intro")
                .expect("load")
                .git_head,
            None
        );

        let fresh = tempfile::tempdir().expect("tempdir");
        Repository::init(fresh.path()).expect("init");
        save(&LocalFs, fresh.path(), &tour("intro", "Intro")).expect("save");
        assert_eq!(
            load(&LocalFs, fresh.path(), "intro")
                .expect("load")
                .git_head,
            None,
            "a repository before its first commit names no commit",
        );
    }

    #[test]
    fn workspace_root_finds_the_enclosing_repository() {
        let dir = repo_with_commit();
        let nested = dir.path().join("src").join("deep");
        LocalFs.create_dir_all(&nested).expect("mkdir");

        let found = workspace_root(&nested).expect("inside a repository");
        assert_eq!(
            found.canonicalize().expect("canonicalize"),
            dir.path().canonicalize().expect("canonicalize"),
        );
    }

    #[test]
    fn workspace_root_needs_a_repository() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(
            workspace_root(dir.path()).is_err(),
            "a bare directory is not a workspace"
        );
    }

    #[test]
    fn the_reader_reads_inside_the_workspace_and_nothing_else() {
        let dir = tempfile::tempdir().expect("tempdir");
        LocalFs
            .write(&dir.path().join("a.rs"), b"content\n")
            .expect("write");
        let read = workspace_reader(&LocalFs, dir.path());

        assert_eq!(read(Path::new("a.rs")).as_deref(), Some("content\n"));
        assert_eq!(
            read(Path::new("gone.rs")),
            None,
            "a missing file reads None"
        );
        assert_eq!(
            read(Path::new("../a.rs")),
            None,
            "and so does one that climbs out",
        );
        assert_eq!(
            read(Path::new("/etc/hostname")),
            None,
            "and an absolute path, whatever it points at",
        );
    }

    #[test]
    fn reader_reads_a_path_at_a_commit_and_the_working_tree_otherwise() {
        let dir = repo_with_commit();
        let head = head_commit(dir.path()).expect("the repo has a commit");
        LocalFs
            .write(&dir.path().join("a.rs"), b"moved on\n")
            .expect("write");
        let read = reader(&LocalFs, dir.path());
        let a = Path::new("a.rs");

        assert_eq!(read(Some(&head), a).as_deref(), Some("x\n"), "the commit's");
        assert_eq!(read(None, a).as_deref(), Some("moved on\n"), "the tree's");
        assert_eq!(
            read(Some("1234567890abcdef1234567890abcdef12345678"), a),
            None,
            "an unknown commit reads None",
        );
        assert_eq!(read(Some(&head[..7]), a), None, "and so does a short sha");
        assert_eq!(
            read(Some(&head), Path::new("gone.rs")),
            None,
            "and so does a path the commit lacks",
        );
        assert_eq!(
            read(Some(&head), Path::new("../a.rs")),
            None,
            "and one that climbs out",
        );
    }

    /// A workspace rooted below its repository's working directory stores its
    /// paths relative to itself, while a commit's tree is rooted at the
    /// repository. The same file name at both levels tells the two apart, and
    /// a symlinked root names the working directory under another spelling.
    #[test]
    fn a_subdirectory_workspace_reads_its_own_file_at_a_commit() {
        let dir = repo_with_files(&[("a.rs", "top\n"), ("sub/a.rs", "sub\n")]);
        let head = head_commit(dir.path()).expect("the repo has a commit");
        let sub = dir.path().join("sub");
        let links = tempfile::tempdir().expect("tempdir");
        let link = links.path().join("sub");
        unix::fs::symlink(&sub, &link).expect("symlink");

        for root in [&sub, &link] {
            let read = reader(&LocalFs, root);
            let a = Path::new("a.rs");
            assert_eq!(
                (read(Some(&head), a).as_deref(), read(None, a).as_deref()),
                (Some("sub\n"), Some("sub\n")),
                "the commit and the working tree agree through {}",
                root.display(),
            );
        }
    }

    #[test]
    fn resolve_commit_accepts_head_and_refuses_an_unknown_revision() {
        let dir = repo_with_commit();
        let head = head_commit(dir.path()).expect("the repo has a commit");

        assert_eq!(resolve_commit(dir.path(), "HEAD").as_ref(), Some(&head));
        assert_eq!(
            resolve_commit(dir.path(), &head[..7]).as_ref(),
            Some(&head),
            "a short sha resolves to the full one",
        );
        assert_eq!(resolve_commit(dir.path(), "no-such-branch"), None);
    }
}
