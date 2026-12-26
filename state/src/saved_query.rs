//! Queries the reader saved by name, one Kit file each under the workspace root.
//!
//! A saved query belongs to a repository rather than to a machine, so it lives at
//! `.stoat/queries/<name>.kit`, beside the workspace's walkthroughs, and a clone of
//! the repository brings it along.

use crate::{
    host::FsHost,
    walkthrough::store::{self, SLUG_MAX},
};
use snafu::{Location, ResultExt, Snafu};
use std::{
    io,
    path::{Path, PathBuf},
};

/// Why a query was not saved.
#[derive(Debug, Snafu)]
pub enum SaveError {
    #[snafu(display(
        "'{name}' is not a query name: lowercase letters, digits, and dashes only, \
         starting with a letter or digit, at most {SLUG_MAX} characters"
    ))]
    Name {
        name: String,
        #[snafu(implicit)]
        location: Location,
    },

    #[snafu(display("{}: {source}", path.display()))]
    Io {
        path: PathBuf,
        source: io::Error,
        #[snafu(implicit)]
        location: Location,
    },
}

/// Where the queries saved in the workspace at `root` live, whether or not the
/// folder exists yet.
pub fn queries_dir(root: &Path) -> PathBuf {
    root.join(".stoat").join("queries")
}

/// Write `text` as the query `name` of the workspace at `root`, over the one saved
/// under that name before.
///
/// The file ends in one line break, whatever `text` ends in. The write is atomic, so
/// an interrupted save leaves the query it replaces whole. A name that could leave
/// the folder is refused before anything is written.
pub fn save(fs: &dyn FsHost, root: &Path, name: &str, text: &str) -> Result<(), SaveError> {
    if !store::is_slug(name) {
        return NameSnafu { name }.fail();
    }

    let dir = queries_dir(root);
    fs.create_dir_all(&dir).context(IoSnafu { path: &dir })?;

    let path = dir.join(format!("{name}.kit"));
    let text = format!("{}\n", text.trim_end());
    fs.write_atomic(&path, text.as_bytes())
        .context(IoSnafu { path })
}

#[cfg(test)]
mod tests {
    use super::{queries_dir, save};
    use crate::{
        file_content,
        host::{FakeFs, FsHost, LocalFs},
    };
    use std::{io::ErrorKind, path::Path};

    /// The first save creates the folder. Each save ends its file in one line break,
    /// and a second one under a name replaces the first.
    #[test]
    fn a_save_replaces_the_query_of_that_name() {
        let root = tempfile::tempdir().expect("a folder");
        let path = queries_dir(root.path()).join("paid.kit");

        let saved = ["filter a\nsort b\n\n", "take 1"].map(|text| {
            save(&LocalFs, root.path(), "paid", text).expect("the query saves");
            file_content::read_string_via_host(&LocalFs, &path).expect("the saved query")
        });

        assert_eq!(saved, ["filter a\nsort b\n", "take 1\n"]);
    }

    #[test]
    fn a_name_that_is_no_slug_saves_nothing() {
        let fs = FakeFs::new();
        let root = Path::new("/w");

        let refusal = save(&fs, root, "../x", "filter a").map_err(|error| error.to_string());

        assert_eq!(
            (refusal, fs.exists(&queries_dir(root))),
            (
                Err(
                    "'../x' is not a query name: lowercase letters, digits, and dashes only, \
                     starting with a letter or digit, at most 64 characters"
                        .to_string()
                ),
                false,
            ),
        );
    }

    #[test]
    fn a_failed_save_says_which_path_failed() {
        let root = Path::new("/w");
        let refusal = |fail: &dyn Fn(&FakeFs)| {
            let fs = FakeFs::new();
            fail(&fs);
            save(&fs, root, "paid", "filter a").map_err(|error| error.to_string())
        };
        let dir = queries_dir(root);
        let file = dir.join("paid.kit");

        assert_eq!(
            [
                refusal(&|fs| fs.fail_next_create_dir_all(&dir, ErrorKind::PermissionDenied)),
                refusal(&|fs| fs.fail_writes_to(&file, ErrorKind::PermissionDenied)),
            ],
            [
                Err(
                    "/w/.stoat/queries: /w/.stoat/queries: injected create_dir_all failure"
                        .to_string()
                ),
                Err(
                    "/w/.stoat/queries/paid.kit: /w/.stoat/queries/paid.kit: injected write failure"
                        .to_string()
                ),
            ],
        );
    }
}
