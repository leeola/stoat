//! End-to-end tests for the display map, driven through
//! [`stoat::test_harness::TestHarness`].

use stoat_config::DataOpen;

#[test]
fn typing_mid_buffer_keeps_the_last_line_rendered() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 10);
    let path = h.write_file("edit.txt", "alpha\nbravo\ncharlie\ndelta\n");
    h.open_file(&path);

    h.type_keys("j j i");
    h.type_text("XY");

    let frame = h.snapshot();
    assert!(
        frame.content.contains("delta"),
        "the last line stays rendered while typing mid-buffer:\n{}",
        frame.content,
    );
}

#[test]
fn snapshot_open_rust_file_highlights() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 6);
    let path = h.write_file("sample.rs", "fn main() {\n    let x = \"hi\";\n}\n");

    h.open_file(&path);
    h.assert_snapshot("snapshot_open_rust_file_highlights");
}

#[test]
fn snapshot_open_json_file_highlights() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 6);
    let path = h.write_file("sample.json", "{\n  \"a\": 1\n}\n");

    h.open_file(&path);
    h.assert_snapshot("snapshot_open_json_file_highlights");
}

#[test]
fn snapshot_open_yaml_file_highlights() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 6);
    let path = h.write_file("sample.yaml", "a: 1\nb: \"x\"\n");

    h.open_file(&path);
    h.assert_snapshot("snapshot_open_yaml_file_highlights");
}

#[test]
fn snapshot_open_ron_file_highlights() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 6);
    let path = h.write_file("sample.ron", "Foo(\n  a: 1,\n)\n");

    h.open_file(&path);
    h.assert_snapshot("snapshot_open_ron_file_highlights");
}

#[test]
fn snapshot_open_csv_file_highlights() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 6);
    h.stoat
        .settings
        .data_view_open
        .insert("csv".to_string(), DataOpen::Text);
    let path = h.write_file("sample.csv", "a,b\n1,2\n");

    h.open_file(&path);
    h.assert_snapshot("snapshot_open_csv_file_highlights");
}

#[test]
fn snapshot_open_bash_file_highlights() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 6);
    let path = h.write_file("sample.sh", "for f in a b; do\n  echo \"$f\" # c\ndone\n");

    h.open_file(&path);
    h.assert_snapshot("snapshot_open_bash_file_highlights");
}

#[test]
fn snapshot_open_fish_file_highlights() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 6);
    let path = h.write_file("sample.fish", "for f in a b\n  echo \"$f\" # c\nend\n");

    h.open_file(&path);
    h.assert_snapshot("snapshot_open_fish_file_highlights");
}

#[test]
fn snapshot_open_markdown_file_highlights() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 6);
    let path = h.write_file("sample.md", "# Title\n\nbody\n");

    h.open_file(&path);
    h.assert_snapshot("snapshot_open_markdown_file_highlights");
}

#[test]
fn snapshot_open_markdown_file_with_bold_inline() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 6);
    let path = h.write_file("bold.md", "# Title\n\n**bold** text\n");

    h.open_file(&path);
    h.assert_snapshot("snapshot_open_markdown_file_with_bold_inline");
}

#[test]
fn snapshot_open_unknown_extension_no_highlights() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 6);
    let path = h.write_file("sample.txt", "fn main() {}\n");

    h.open_file(&path);
    h.assert_snapshot("snapshot_open_unknown_extension_no_highlights");
}

#[test]
fn snapshot_open_rust_file_nested_captures() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 6);
    let path = h.write_file("nested.rs", "fn main() { \"a\\nb\"; }\n");

    h.open_file(&path);
    h.assert_snapshot("snapshot_open_rust_file_nested_captures");
}

#[test]
fn snapshot_open_rust_file_then_edit_highlights() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 6);
    let path = h.write_file("edit.rs", "fn a() {}\n");

    h.open_file(&path);
    h.edit_focused(8..8, " let x = 1; ");
    h.assert_snapshot("snapshot_open_rust_file_then_edit_highlights");
}

#[test]
fn snapshot_rust_doc_comment_markdown() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 6);
    let path = h.write_file(
        "doc.rs",
        "/// A **bold** word and a [link](url).\nfn a() {}\n",
    );

    h.open_file(&path);
    h.assert_snapshot("snapshot_rust_doc_comment_markdown");
}

#[test]
fn snapshot_markdown_fence_highlight() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 8);
    let path = h.write_file("doc.md", "# Title\n\n```rust\nfn a() {}\n```\n");

    h.open_file(&path);
    h.assert_snapshot("snapshot_markdown_fence_highlight");
}

#[test]
fn snapshot_open_rust_file_with_fold() {
    use stoat_text::Point;
    let mut h = stoat::test_harness::TestHarness::with_size(40, 8);
    let path = h.write_file("folded.rs", "fn a() { 1 }\nfn b() { 2 }\nfn c() { 3 }\n");

    h.open_file(&path);
    h.fold_focused(Point::new(1, 7)..Point::new(1, 12));
    h.assert_snapshot("snapshot_open_rust_file_with_fold");
}

/// The foreground of the first cell holding `symbol` on the first row of `h`'s
/// frame whose text holds `row_text`.
fn row_fg(
    h: &stoat::test_harness::TestHarness,
    row_text: &str,
    symbol: &str,
) -> Option<ratatui::style::Color> {
    let buf = h.rendered_buffer();
    let area = buf.area;
    let row = (area.top()..area.bottom())
        .map(|y| {
            (area.left()..area.right())
                .map(|x| &buf[(x, y)])
                .collect::<Vec<_>>()
        })
        .find(|cells| {
            let text: String = cells.iter().map(|cell| cell.symbol()).collect();
            text.contains(row_text)
        })?;
    row.into_iter()
        .find(|cell| cell.symbol() == symbol)
        .map(|cell| cell.fg)
}

/// A `.kit` file has no grammar, and Kit's own lexer colors it, its step word,
/// its string, and its comment each in its theme color. The line read is the
/// second, clear of the cursor, which opens on the first.
#[test]
fn a_kit_file_draws_keywords_strings_and_comments_in_theme_colors() {
    let mut h = stoat::test_harness::TestHarness::with_size(60, 6);
    h.stoat.stoatty = false;
    let path = h.write_file("q.kit", "take 2\nfilter region == \"west\" # note\n");
    h.open_file(&path);
    h.snapshot();
    let theme = |key| h.stoat.theme.get(key).fg;

    assert_eq!(
        ["f", "\"", "#"].map(|symbol| row_fg(&h, "filter region", symbol)),
        [
            theme("syntax.keyword.kit"),
            theme("syntax.string"),
            theme("syntax.comment")
        ],
    );
}

/// Each edit lexes the file again on the next pass, so a typed line draws in
/// its colors with no wait on a parse.
#[test]
fn typing_recolors_a_kit_file_with_no_wait() {
    let mut h = stoat::test_harness::TestHarness::with_size(60, 6);
    h.stoat.stoatty = false;
    let path = h.write_file("q.kit", "filter a\n");
    h.open_file(&path);
    h.type_keys("o");
    h.type_text("take 7");
    h.snapshot();
    let theme = |key| h.stoat.theme.get(key).fg;

    assert_eq!(
        ["t", "7"].map(|symbol| row_fg(&h, "take 7", symbol)),
        [
            theme("syntax.keyword.kit"),
            theme("syntax.constant.numeric")
        ],
    );
}

/// A `.kit` file longer than the lexer takes stays plain, drawn as a file of
/// no language is. The comment read is on the second line, clear of the
/// cursor, which opens on the first.
#[test]
fn a_kit_file_over_the_limit_stays_plain() {
    let text = format!("take 1\n{}", "# x\n".repeat(512 * 1024 / 4));
    let hash_fg = |name: &str| {
        let mut h = stoat::test_harness::TestHarness::with_size(60, 6);
        h.stoat.stoatty = false;
        let path = h.write_file(name, &text);
        h.open_file(&path);
        h.snapshot();
        row_fg(&h, "# x", "#")
    };
    let plain = hash_fg("big.txt");

    assert_eq!((hash_fg("big.kit"), plain.is_some()), (plain, true));
}
