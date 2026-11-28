use lsp_types::{FileChangeType, GlobPattern, OneOf, RelativePattern, Uri, WatchKind};
use std::{path::Path, str::FromStr};
use stoat::{
    lsp::watched_files::{compile, WatchedFilesRegistration},
    test_fixture,
};

/// A string pattern matches the whole absolute path, at any depth.
#[test]
fn a_string_glob_matches_absolute_paths() {
    let rust = compiled(GlobPattern::String("**/*.rs".into()), None);

    assert_eq!(
        hits(
            &rust,
            FileChangeType::CREATED,
            &["/repo/src/a.rs", "/repo/Cargo.toml"]
        ),
        [true, false],
    );
}

/// A relative pattern matches only the paths below its base.
#[test]
fn a_relative_glob_matches_below_its_base() {
    let base_uri = OneOf::Right(Uri::from_str("file:///repo/sub").expect("base uri"));
    let manifests = compiled(
        GlobPattern::Relative(RelativePattern {
            base_uri,
            pattern: "*.toml".into(),
        }),
        None,
    );

    assert_eq!(
        hits(
            &manifests,
            FileChangeType::CHANGED,
            &["/repo/sub/Cargo.toml", "/repo/Cargo.toml"]
        ),
        [true, false],
    );
}

/// A watcher hears only the change kinds it asked for.
#[test]
fn a_create_only_watcher_ignores_changes() {
    let created = compiled(
        GlobPattern::String("**/*.rs".into()),
        Some(WatchKind::Create),
    );
    let path = Path::new("/repo/src/a.rs");

    assert_eq!(
        (
            created.matches(path, FileChangeType::CREATED),
            created.matches(path, FileChangeType::CHANGED),
        ),
        (true, false),
    );
}

/// The options of every other capability mean something else, so only a
/// watched-files registration compiles.
#[test]
fn another_method_compiles_to_none() {
    let mut formatting =
        test_fixture::watched_files_registration("w", GlobPattern::String("**/*.rs".into()), None);
    formatting.method = "textDocument/formatting".into();

    assert!(compile(&formatting).is_none());
}

fn compiled(glob_pattern: GlobPattern, kind: Option<WatchKind>) -> WatchedFilesRegistration {
    let registration = test_fixture::watched_files_registration("w", glob_pattern, kind);
    compile(&registration).expect("a watched-files registration compiles")
}

/// Whether `registration` asks for `change` on each of `paths`.
fn hits(
    registration: &WatchedFilesRegistration,
    change: FileChangeType,
    paths: &[&str],
) -> Vec<bool> {
    paths
        .iter()
        .map(|path| registration.matches(Path::new(path), change))
        .collect()
}
