use stoat::{
    app,
    display_map::{Crease, FoldPlaceholder},
    test_harness::{TestHarness, editor},
};
use stoat_text::{Bias, Point};

/// Five lines whose two blocks nest, the inner one from `  b {` to its `  }`.
const NESTED: &str = "a {\n  b {\n    c\n  }\n}";

#[test]
fn the_fold_key_hides_the_rows_of_the_innermost_crease_and_shows_them_again() {
    let mut h = open_with_creases(NESTED, &[(0, 4), (1, 3)]);
    h.type_keys("j j z a");
    let folded = (shown(&mut h), editor::focused_cursor_point(&mut h.stoat));
    h.type_keys("z a");
    let unfolded = (shown(&mut h), editor::focused_cursor_point(&mut h.stoat));

    assert_eq!(
        [folded, unfolded],
        [
            (lines("a {\n  b {<1-3>\n}"), Point::new(1, 5)),
            (lines(NESTED), Point::new(1, 5)),
        ]
    );
}

#[test]
fn the_fold_key_with_no_crease_sets_a_status() {
    let mut h = open_with_creases(NESTED, &[(0, 1), (3, 4)]);
    h.type_keys("j j z a");
    let status = h.stoat.pending_message.clone();

    assert_eq!(
        (status.as_deref(), shown(&mut h)),
        (Some("no fold here"), lines(NESTED))
    );
}

#[test]
fn unfolding_a_fold_keeps_the_folds_inside_it() {
    let mut h = open_with_creases(NESTED, &[(0, 4), (1, 3)]);
    h.type_keys("j j z a k z a");
    let outer_folded = shown(&mut h);
    h.type_keys("z a");

    assert_eq!(
        [outer_folded, shown(&mut h)],
        [lines("a {<0-4>"), lines("a {\n  b {<1-3>\n}")]
    );
}

#[test]
fn of_two_creases_with_one_start_the_fold_key_folds_the_shorter() {
    let mut h = open_with_creases(NESTED, &[(1, 2), (1, 3)]);
    h.type_keys("j j z a");

    assert_eq!(shown(&mut h), lines("a {\n  b {<1-2>\n  }\n}"));
}

/// The cursor on the empty row a fold ends on stays there, drawn after the
/// placeholder, and the key unfolds from it.
#[test]
fn the_fold_key_unfolds_from_the_empty_row_a_fold_ends_on() {
    let text = "a {\n  b\n\n}";
    let mut h = open_with_creases(text, &[(0, 2)]);
    h.type_keys("j j z a");
    let folded = (shown(&mut h), editor::focused_cursor_point(&mut h.stoat));
    h.type_keys("z a");

    assert_eq!(
        (folded, shown(&mut h)),
        ((lines("a {<0-2>\n}"), Point::new(2, 0)), lines(text))
    );
}

/// A harness showing `text` with a crease over each `(first, last)` pair of
/// rows.
///
/// Each crease runs from the end of its first row to the end of its last, the
/// span a language server's folding range covers. Its placeholder reads its
/// rows, as `<1-3>`, so a frame shows which crease folded.
fn open_with_creases(text: &str, rows: &[(u32, u32)]) -> TestHarness {
    let mut h = TestHarness::with_size(40, 10);
    let path = h.write_file("nested.txt", text);
    h.open_file(&path);

    let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
    let buffer = editor.display_map.buffer_snapshot();
    let line_end = |row, bias| {
        let rope = buffer.rope();
        buffer.anchor_at(
            rope.point_to_offset(Point::new(row, rope.line_len(row))),
            bias,
        )
    };
    let creases: Vec<_> = rows
        .iter()
        .map(|&(first, last)| {
            Crease::inline(
                line_end(first, Bias::Right)..line_end(last, Bias::Left),
                FoldPlaceholder {
                    text: format!("<{first}-{last}>").into(),
                    ..FoldPlaceholder::default()
                },
            )
        })
        .collect();
    editor.display_map.insert_creases(creases);
    h
}

/// The text of each row the focused editor draws, right of its gutter's rule.
fn shown(h: &mut TestHarness) -> Vec<String> {
    h.snapshot();
    h.rendered_text()
        .lines()
        .filter_map(|row| row.split_once('│'))
        .map(|(_, text)| text.trim_end().to_owned())
        .collect()
}

fn lines(text: &str) -> Vec<String> {
    text.lines().map(str::to_owned).collect()
}
