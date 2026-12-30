//! Filesystem-entry completion source. Triggered when the cursor
//! sits at the end of a path; lists the parent directory via
//! [`crate::host::FsHost`] and produces a row per entry, with a
//! trailing `/` on directories so chained completions feel natural.

use crate::{
    buffer::TextBufferSnapshot,
    completion::{
        CompletionContext, CompletionItem, CompletionItemKind, CompletionSource, anchor_range,
    },
    host::FsHost,
};
use std::path::{Path, PathBuf};

/// Fetch path completion items for the current cursor context.
///
/// `base_dir` is the directory relative paths resolve against
/// (typically the focused buffer's directory or the workspace
/// root). `home_dir` enables `~/`-prefixed lookups when `Some`;
/// `None` falls through to a relative resolution.
///
/// Returns an empty `Vec` when the cursor sits behind no path, when
/// the parent directory does not exist, or when the listing
/// fails. All IO is mediated by `fs`, so tests drive this with
/// `FakeFs`.
pub fn fetch(
    ctx: &CompletionContext<'_>,
    buffer: &TextBufferSnapshot,
    fs: &dyn FsHost,
    base_dir: &Path,
    home_dir: Option<&Path>,
) -> Vec<CompletionItem> {
    if !ctx.path.contains('/') && !ctx.path.starts_with('~') {
        return Vec::new();
    }

    let (parent_subpath, typed_name) = split_path(ctx.path);
    let parent_dir = resolve_parent(parent_subpath, base_dir, home_dir);

    let entries = match fs.list_dir(&parent_dir) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };

    let typed_lc = typed_name.to_lowercase();
    let typed_byte_len = typed_name.len();
    let cursor = ctx.cursor_offset;
    let replace_range = anchor_range(buffer, cursor.saturating_sub(typed_byte_len)..cursor);
    let lead = typed_name
        .strip_suffix(ctx.prefix)
        .filter(|lead| !lead.is_empty());

    let mut items = Vec::with_capacity(entries.len());
    for entry in entries {
        let name = entry.name.as_str();
        if !typed_lc.is_empty() && !name.to_lowercase().starts_with(&typed_lc) {
            continue;
        }
        let label = if entry.is_dir {
            format!("{name}/")
        } else {
            name.to_string()
        };
        items.push(CompletionItem {
            label: label.clone(),
            source: CompletionSource::Path,
            kind: Some(if entry.is_dir {
                CompletionItemKind::Folder
            } else {
                CompletionItemKind::File
            }),
            detail: None,
            replace_range: replace_range.clone(),
            lead: lead.map(str::to_string),
            insert_text: label,
            is_snippet: false,
            documentation: None,
            lsp_item: None,
            server: None,
        });
    }
    items
}

/// Split a path on the last `/`. When the path ends with a slash,
/// the typed name is empty and the entire path is the parent.
fn split_path(path: &str) -> (&str, &str) {
    if let Some(pos) = path.rfind('/') {
        (&path[..pos + 1], &path[pos + 1..])
    } else {
        ("", path)
    }
}

fn resolve_parent(parent_subpath: &str, base_dir: &Path, home_dir: Option<&Path>) -> PathBuf {
    if parent_subpath.is_empty() {
        return base_dir.to_path_buf();
    }
    if parent_subpath.starts_with('/') {
        return PathBuf::from(parent_subpath);
    }
    if let (Some(home), Some(rest)) = (home_dir, parent_subpath.strip_prefix("~/")) {
        return home.join(rest);
    }
    base_dir.join(parent_subpath)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        buffer::{BufferId, TextBuffer},
        completion::{replace_offsets, request},
        host::FakeFs,
    };

    /// A buffer holding just the path being typed.
    fn snapshot(text: &str) -> TextBufferSnapshot {
        TextBuffer::with_text(BufferId::new(1), text).snapshot
    }

    /// Fetch for a cursor at the end of `buffer`.
    fn fetch_in(
        buffer: &TextBufferSnapshot,
        fs: &dyn FsHost,
        base_dir: &Path,
        home_dir: Option<&Path>,
    ) -> Vec<CompletionItem> {
        let rope = &buffer.visible_text;
        let ctx = request::compute_context(rope, rope.len());
        fetch(&ctx.as_borrowed(), buffer, fs, base_dir, home_dir)
    }

    /// Fetch for a cursor at the end of `text` in a buffer holding only it.
    fn fetch_at(
        text: &str,
        fs: &dyn FsHost,
        base_dir: &Path,
        home_dir: Option<&Path>,
    ) -> Vec<CompletionItem> {
        fetch_in(&snapshot(text), fs, base_dir, home_dir)
    }

    fn labels(items: &[CompletionItem]) -> Vec<String> {
        items.iter().map(|i| i.label.clone()).collect()
    }

    #[test]
    fn empty_text_returns_no_items() {
        let fs = FakeFs::new();
        let items = fetch_at("", &fs, Path::new("/ws"), None);
        assert_eq!(items, Vec::new());
    }

    #[test]
    fn bare_identifier_returns_no_items() {
        let fs = FakeFs::new();
        fs.insert_file("/ws/foo.txt", b"");
        let items = fetch_at("foo", &fs, Path::new("/ws"), None);
        assert_eq!(items, Vec::new());
    }

    #[test]
    fn dot_slash_lists_base_dir_with_directory_suffix() {
        let fs = FakeFs::new();
        fs.insert_file("/ws/main.rs", b"");
        fs.insert_file("/ws/lib.rs", b"");
        fs.insert_dir("/ws/src");
        let items = fetch_at("./", &fs, Path::new("/ws"), None);
        let mut got = labels(&items);
        got.sort();
        assert_eq!(got, vec!["lib.rs", "main.rs", "src/"]);
    }

    #[test]
    fn dot_slash_replace_range_is_zero_width_at_cursor() {
        let fs = FakeFs::new();
        fs.insert_file("/ws/lib.rs", b"");
        let buffer = snapshot("./");
        let items = fetch_in(&buffer, &fs, Path::new("/ws"), None);
        for item in &items {
            assert_eq!(
                replace_offsets(&buffer, item),
                2..2,
                "replace range follows cursor"
            );
        }
    }

    #[test]
    fn nested_path_lists_subdirectory() {
        let fs = FakeFs::new();
        fs.insert_file("/ws/sub/a.txt", b"");
        fs.insert_file("/ws/sub/b.txt", b"");
        let items = fetch_at("./sub/", &fs, Path::new("/ws"), None);
        let mut got = labels(&items);
        got.sort();
        assert_eq!(got, vec!["a.txt", "b.txt"]);
    }

    #[test]
    fn nested_path_with_typed_name_filters_by_prefix() {
        let fs = FakeFs::new();
        fs.insert_file("/ws/sub/foo.txt", b"");
        fs.insert_file("/ws/sub/bar.txt", b"");
        fs.insert_file("/ws/sub/foobar.txt", b"");
        let items = fetch_at("./sub/fo", &fs, Path::new("/ws"), None);
        let mut got = labels(&items);
        got.sort();
        assert_eq!(got, vec!["foo.txt", "foobar.txt"]);
    }

    #[test]
    fn typed_name_replace_range_covers_only_typed_segment() {
        let fs = FakeFs::new();
        fs.insert_file("/ws/sub/foo.txt", b"");
        let buffer = snapshot("./sub/fo");
        let items = fetch_in(&buffer, &fs, Path::new("/ws"), None);
        assert_eq!(items.len(), 1);
        assert_eq!(
            replace_offsets(&buffer, &items[0]),
            6..8,
            "replace covers only `fo`"
        );
    }

    #[test]
    fn absolute_path_lists_root_directory() {
        let fs = FakeFs::new();
        fs.insert_file("/etc/hosts", b"");
        fs.insert_file("/etc/passwd", b"");
        let items = fetch_at("/etc/hos", &fs, Path::new("/ws"), None);
        let got = labels(&items);
        assert_eq!(got, vec!["hosts"]);
    }

    #[test]
    fn home_relative_path_uses_home_dir_when_provided() {
        let fs = FakeFs::new();
        fs.insert_dir("/home/u/Documents");
        fs.insert_file("/home/u/Downloads/x", b"");
        let items = fetch_at("~/Doc", &fs, Path::new("/ws"), Some(Path::new("/home/u")));
        let got = labels(&items);
        assert_eq!(got, vec!["Documents/"]);
    }

    #[test]
    fn home_path_without_home_dir_falls_through_to_base() {
        let fs = FakeFs::new();
        fs.insert_dir("/ws/~/foo");
        let items = fetch_at("~/fo", &fs, Path::new("/ws"), None);
        let got = labels(&items);
        assert_eq!(got, vec!["foo/"]);
    }

    #[test]
    fn missing_directory_returns_empty() {
        let fs = FakeFs::new();
        let items = fetch_at("./missing/", &fs, Path::new("/ws"), None);
        assert_eq!(items, Vec::new());
    }

    #[test]
    fn case_insensitive_filter() {
        let fs = FakeFs::new();
        fs.insert_file("/ws/Main.rs", b"");
        fs.insert_file("/ws/main.toml", b"");
        let items = fetch_at("./MAIN", &fs, Path::new("/ws"), None);
        let mut got = labels(&items);
        got.sort();
        assert_eq!(got, vec!["Main.rs", "main.toml"]);
    }

    #[test]
    fn a_folder_with_a_name_past_ascii_lists_its_own_entries() {
        for folder in ["ビデオ", "caf\u{e9}", "cafe\u{301}"] {
            let fs = FakeFs::new();
            fs.insert_file(format!("/ws/docs/{folder}/etwas.txt"), b"");

            let items = fetch_at(&format!("docs/{folder}/et"), &fs, Path::new("/ws"), None);
            assert_eq!(
                labels(&items),
                ["etwas.txt"],
                "{folder} should list its own entries"
            );
        }
    }

    #[test]
    fn a_name_past_ascii_is_offered_from_its_first_letters() {
        for (typed, name) in [
            ("ビデ", "ビデオ.txt"),
            ("caf\u{e9}", "caf\u{e9}.txt"),
            ("cafe\u{301}", "cafe\u{301}.txt"),
        ] {
            let fs = FakeFs::new();
            fs.insert_file("/ws/docs/cat.txt", b"");
            fs.insert_file(format!("/ws/docs/{name}"), b"");
            let text = format!("docs/{typed}");
            let buffer = snapshot(&text);

            let items = fetch_in(&buffer, &fs, Path::new("/ws"), None);
            let offered: Vec<_> = items
                .iter()
                .map(|item| (item.label.as_str(), replace_offsets(&buffer, item)))
                .collect();
            assert_eq!(
                offered,
                [(name, 5..text.len())],
                "{name} should replace what is typed of it"
            );
        }
    }
}
