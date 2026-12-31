//! libgit2 tree-construction and blob-reading helpers shared across
//! [`super::LocalGitRepo`]'s mutating methods (`amend_head`,
//! `rewrite_commit`, `create_commit`) and the rebase submodule.

use git2::Repository;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// Materialize `tree` as a git tree object and return its oid. Handles
/// nested paths (`sub/b.rs`) by constructing a staging index and
/// writing it out; libgit2 builds the intermediate trees automatically.
pub(super) fn build_tree_from_map(
    repo: &Repository,
    tree: &BTreeMap<PathBuf, String>,
) -> Result<git2::Oid, git2::Error> {
    // `Index::new()` produces a bare index that `add_frombuffer`
    // refuses because it cannot create the backing blob. Write each
    // blob explicitly via the repo, then point each index entry at
    // its oid.
    let mut index = git2::Index::new()?;
    for (path, content) in tree {
        let blob_oid = repo.blob(content.as_bytes())?;
        index.add(&index_entry(path, blob_oid, 0o100644))?;
    }
    index.write_tree_to(repo)
}

/// The stage-0 index entry that holds the blob `id` at `path`.
///
/// It knows nothing of a file on disk. Its size of 0 makes a status compare the
/// text, where any other size that is not the file's reads as a change.
pub(super) fn index_entry(path: &Path, id: git2::Oid, mode: u32) -> git2::IndexEntry {
    git2::IndexEntry {
        ctime: git2::IndexTime::new(0, 0),
        mtime: git2::IndexTime::new(0, 0),
        dev: 0,
        ino: 0,
        mode,
        uid: 0,
        gid: 0,
        file_size: 0,
        id,
        flags: 0,
        flags_extended: 0,
        path: path.as_os_str().as_encoded_bytes().to_vec(),
    }
}

/// Read a blob by oid into a UTF-8 string; returns None on lookup
/// failure or non-UTF-8 content.
pub(super) fn read_blob(repo: &Repository, oid: git2::Oid) -> Option<String> {
    let blob = repo.find_blob(oid).ok()?;
    std::str::from_utf8(blob.content()).ok().map(String::from)
}
