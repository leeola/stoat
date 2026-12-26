//! Queries the reader saved by name, one Kit file each under the workspace root.
//!
//! A saved query belongs to a repository rather than to a machine, so it lives at
//! `.stoat/queries/<name>.kit`, beside the workspace's walkthroughs, and a clone of
//! the repository brings it along.

use crate::{
    file_content,
    host::FsHost,
    walkthrough::store::{self, SLUG_MAX},
};
use snafu::{Location, ResultExt, Snafu};
use std::{
    io,
    path::{Path, PathBuf},
};
use stoat_kit::syntax::{
    ast::{Query, SourceKind, Step, StepKind},
    parser,
};

/// A query saved in the workspace, with what a list of them shows.
#[derive(Debug, PartialEq, Eq)]
pub struct SavedQuery {
    pub name: String,
    /// What the query reads, which is the path of a file or a dotted name.
    ///
    /// A query with no `from` has none, and neither has one that reads another query. A
    /// `from` alone in parentheses reads as the file in it.
    pub source: Option<String>,
    /// The word that starts each of its steps, joined by middle dots. An `at` and a
    /// `flatten` bring the path they go to.
    pub steps: String,
    pub text: String,
}

/// Why a query was not saved, or why the saved ones do not load.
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

/// Every query saved in the workspace at `root`, in name order.
///
/// A workspace with no folder of queries has none. A file that does not read fails the
/// whole call, so no query goes missing from a list in silence. One that does not parse
/// loads with the steps that do.
pub fn load_all(fs: &dyn FsHost, root: &Path) -> Result<Vec<SavedQuery>, SaveError> {
    let dir = queries_dir(root);
    let entries = match fs.list_dir(&dir) {
        Ok(entries) => entries,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(source).context(IoSnafu { path: dir }),
    };

    let mut queries = Vec::new();
    for entry in entries {
        let Some(name) = entry.name.strip_suffix(".kit").filter(|_| !entry.is_dir) else {
            continue;
        };
        let path = dir.join(entry.name.as_str());
        let text =
            file_content::read_string_via_host(fs, &path).context(IoSnafu { path: &path })?;

        let query = parser::parse(&text).node;
        queries.push(SavedQuery {
            name: name.to_string(),
            source: source_label(&query),
            steps: steps_label(&query.steps),
            text,
        });
    }

    queries.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(queries)
}

fn source_label(query: &Query) -> Option<String> {
    let source = query.from.as_ref()?;
    match &source.kind {
        SourceKind::Name(parts) => {
            let parts: Vec<&str> = parts.iter().map(|part| part.name.as_str()).collect();
            Some(parts.join("."))
        },
        SourceKind::File(_) | SourceKind::Query(_) => source.file().map(str::to_string),
    }
}

fn steps_label(steps: &[Step]) -> String {
    let words: Vec<String> = steps
        .iter()
        .filter_map(|step| {
            let keyword = step.kind.keyword()?;
            Some(match &step.kind {
                StepKind::At(path) | StepKind::Flatten(path) => format!("{keyword} {path}"),
                _ => keyword.to_string(),
            })
        })
        .collect();
    words.join(" \u{b7} ")
}

#[cfg(test)]
mod tests {
    use super::{SavedQuery, load_all, queries_dir, save};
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

    /// A step that does not parse is left out of a query's steps, and a file that is no
    /// query is left out of the list.
    #[test]
    fn load_all_reads_each_query_in_name_order() {
        let fs = FakeFs::new();
        let root = Path::new("/w");
        let lamps = "from \"orders.json\"\nat items\nfilter sku == \"lamp\"";
        let errors = "from events\nfilter level == \"error\"\nsort {-at}\ntake 20";
        let half = "frob x\nflatten a.b";
        let nameless = "from (from \"orders.json\")\nfilter left > 1";

        assert_eq!(load_all(&fs, root).ok(), Some(Vec::new()));
        for (name, text) in [
            ("lamp-items", lamps),
            ("error-events", errors),
            ("lamp", half),
            ("some-left", nameless),
        ] {
            save(&fs, root, name, text).expect("the query saves");
        }
        fs.insert_file(queries_dir(root).join("notes.md"), "take 1");
        fs.insert_dir(queries_dir(root).join("old.kit"));

        let row = |name: &str, source: Option<&str>, steps: &str, text: &str| SavedQuery {
            name: name.to_string(),
            source: source.map(str::to_string),
            steps: steps.to_string(),
            text: format!("{text}\n"),
        };
        assert_eq!(
            load_all(&fs, root).ok(),
            Some(vec![
                row(
                    "error-events",
                    Some("events"),
                    "filter \u{b7} sort \u{b7} take",
                    errors,
                ),
                row("lamp", None, "flatten a.b", half),
                row(
                    "lamp-items",
                    Some("orders.json"),
                    "at items \u{b7} filter",
                    lamps,
                ),
                row("some-left", Some("orders.json"), "filter", nameless),
            ]),
        );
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
