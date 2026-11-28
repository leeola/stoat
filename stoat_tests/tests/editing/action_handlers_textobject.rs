use std::path::PathBuf;
use stoat::{
    action_handlers::focused_editor_mut, test_fixture::open_scratch_at, test_harness::TestHarness,
};
use stoat_action as action;

fn seed(h: &mut TestHarness, name: &str, contents: &str) -> PathBuf {
    open_scratch_at(h, &format!("/textobject-test/{name}"), contents)
}

fn primary_range(h: &mut TestHarness) -> (usize, usize) {
    let editor = focused_editor_mut(&mut h.stoat).expect("editor");
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    let sel = editor.selections.newest_anchor();
    let start = buf_snap.resolve_anchor(&sel.start);
    let end = buf_snap.resolve_anchor(&sel.end);
    (start, end)
}

fn jump(h: &mut TestHarness, offset: usize) {
    stoat::action_handlers::movement::jump_to_offset(&mut h.stoat, offset);
}

#[test]
fn paragraph_count_via_chord() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "alpha\n\nbeta\n\ngamma\n");
    jump(&mut h, 0);

    h.type_keys("2 m i p");
    assert_eq!(primary_range(&mut h), (0, 12));
}

#[test]
fn paragraph_via_chord_in_match_mode() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "buf.txt", "alpha\nbeta\n\ngamma\n");
    jump(&mut h, 2);
    h.type_keys("m i p");
    assert_eq!(primary_range(&mut h), (0, 11));
    assert_eq!(h.stoat.focused_mode(), "normal");
    let _ = path;
}

#[test]
fn paragraph_around_via_chord() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "alpha\nbeta\n\ngamma\n");
    jump(&mut h, 2);
    h.type_keys("m a p");
    assert_eq!(primary_range(&mut h), (0, 12));
}

/// Alt-. after the chord runs the chord again, without reading its type
/// char a second time.
///
/// The mode and the char both come from keypresses the replay never sees.
/// A recording that dropped them leaves the chord unrepeatable.
#[test]
fn repeat_last_motion_replays_the_textobject_chord() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "alpha\nbeta\n\ngamma\n");
    jump(&mut h, 2);

    h.type_keys("m i p");
    assert_eq!(primary_range(&mut h), (0, 11));

    jump(&mut h, 14);
    stoat::action_handlers::dispatch(&mut h.stoat, &action::RepeatLastMotion);
    assert_eq!(
        primary_range(&mut h),
        (12, 18),
        "the chord runs again on the paragraph the cursor moved to",
    );
}

#[test]
fn pending_clears_on_non_char_keypress() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "alpha\n");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SelectTextobjectInner);
    assert!(h.stoat.pending_textobject_select.is_some());
    h.type_keys("escape");
    assert!(h.stoat.pending_textobject_select.is_none());
}

/// The key that cancels the chord reaches nothing else, so the Escape that
/// drops it does not also leave select mode.
#[test]
fn cancelling_the_chord_keeps_select_mode() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "alpha beta\n");
    h.type_keys("v l l");
    let before = h.selection_spans();

    h.type_keys("m i");
    assert!(h.stoat.pending_textobject_select.is_some(), "chord armed");

    h.type_keys("escape");
    assert!(h.stoat.pending_textobject_select.is_none(), "chord dropped");
    assert_eq!(h.stoat.focused_mode(), "select");
    assert_eq!(
        h.selection_spans(),
        before,
        "and the selection is untouched"
    );
}

/// Open `name` in a repo where its HEAD text differs from the buffer's, and
/// install the diff map on this turn so the hunks are there to select.
fn seed_with_diff(h: &mut TestHarness, name: &str, head: &str, working: &str) -> PathBuf {
    let root = PathBuf::from("/textobject-diff");
    h.stage_review_scenario(root.clone(), &[(name, head, working)]);
    let path = root.join(name);
    h.open_file(&path);
    h.settle();

    let buffer_id = h.stoat.focused_editor_ids().expect("focused editor").1;
    h.settle_diff_map(buffer_id);
    path
}

#[test]
fn change_object_selects_the_hunk_rows() {
    let mut h = TestHarness::with_size(40, 10);
    seed_with_diff(&mut h, "a.txt", "a\nb\nc\n", "a\nX\nc\n");
    jump(&mut h, 2);

    h.type_keys("m i g");
    assert_eq!(
        primary_range(&mut h),
        (2, 4),
        "the modified row, through its line ending"
    );
}

/// A hunk has no delimiters to sit outside of, so both modes take the rows.
#[test]
fn change_object_around_matches_inside() {
    let mut h = TestHarness::with_size(40, 10);
    seed_with_diff(&mut h, "a.txt", "a\nb\nc\n", "a\nX\nc\n");
    jump(&mut h, 2);

    h.type_keys("m a g");
    assert_eq!(primary_range(&mut h), (2, 4));
}

#[test]
fn change_object_off_a_hunk_keeps_the_selection() {
    let mut h = TestHarness::with_size(40, 10);
    seed_with_diff(&mut h, "a.txt", "a\nb\nc\n", "a\nX\nc\n");
    jump(&mut h, 0);
    let before = primary_range(&mut h);

    h.type_keys("m i g");
    assert_eq!(primary_range(&mut h), before);
    assert_eq!(
        h.stoat.pending_message, None,
        "an unchanged row is no error"
    );
}

#[test]
fn change_object_without_a_diff_map_reports_it() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "alpha\nbeta\n");
    jump(&mut h, 2);
    let before = primary_range(&mut h);

    h.type_keys("m i g");
    assert_eq!(primary_range(&mut h), before);
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("no diff for this buffer"),
    );
}

/// No grammar in this tree captures xml elements. The arm only puts `x` on
/// the tree-sitter path, where rust answers with nothing. This pin catches
/// the arm without its capture name, which panics the kind match.
#[test]
fn xml_element_object_no_ops_without_the_capture() {
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", "fn alpha() {\n    let x = 1;\n}\n");
    h.settle();
    jump(&mut h, 17);
    let before = primary_range(&mut h);

    h.type_keys("m i x");
    assert_eq!(primary_range(&mut h), before);
}

#[test]
fn count_prefix_pair_object_takes_the_outer_pair() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "((abc))\n");
    jump(&mut h, 3);

    h.type_keys("2 m i (");
    assert_eq!(primary_range(&mut h), (1, 6));
}

#[test]
fn count_prefix_closest_pair_object_takes_the_outer_pair() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "([abc])\n");
    jump(&mut h, 3);

    h.type_keys("2 m a m");
    assert_eq!(
        primary_range(&mut h),
        (0, 7),
        "the parens, brackets and all"
    );
}

#[test]
fn unknown_type_char_is_noop() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "alpha beta\n");
    jump(&mut h, 3);
    let before = primary_range(&mut h);
    h.type_keys("m i z");
    assert_eq!(primary_range(&mut h), before);
}

#[test]
fn function_inner_selects_body_of_rust_fn() {
    let mut h = TestHarness::with_size(60, 20);
    let src = "fn alpha() {\n    let x = 1;\n}\n";
    seed(&mut h, "main.rs", src);
    h.settle();
    let body_off = src.find("let").expect("body present");
    jump(&mut h, body_off);
    h.type_keys("m i f");
    let (start, end) = primary_range(&mut h);
    let span = &src[start..end];
    assert!(span.starts_with("{"), "got span {span:?}");
    assert!(span.contains("let x = 1;"));
    assert!(span.ends_with("}"));
}

/// A capture reaching the buffer's last byte is refused, so a file saved
/// without a trailing newline gives no object for the item that closes it.
#[test]
fn function_around_an_unterminated_last_byte_is_a_noop() {
    let mut h = TestHarness::with_size(60, 20);
    let src = "fn alpha() {\n    let x = 1;\n}";
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, src.find("let").expect("body present"));
    let before = primary_range(&mut h);

    h.type_keys("m a f");
    assert_eq!(primary_range(&mut h), before);
}

#[test]
fn function_around_selects_full_rust_fn() {
    let mut h = TestHarness::with_size(60, 20);
    let src = "fn alpha() {\n    let x = 1;\n}\n";
    seed(&mut h, "main.rs", src);
    h.settle();
    let body_off = src.find("let").expect("body present");
    jump(&mut h, body_off);
    h.type_keys("m a f");
    let (start, end) = primary_range(&mut h);
    let span = &src[start..end];
    assert!(
        span.contains("fn alpha"),
        "around should cover signature, got {span:?}"
    );
    assert!(span.contains("let x = 1;"));
}

#[test]
fn class_inner_selects_struct_body() {
    let mut h = TestHarness::with_size(60, 20);
    let src = "struct Foo {\n    field: u32,\n}\n";
    seed(&mut h, "main.rs", src);
    h.settle();
    let body_off = src.find("field").expect("body present");
    jump(&mut h, body_off);
    h.type_keys("m i t");
    let (start, end) = primary_range(&mut h);
    let span = &src[start..end];
    assert!(
        span.contains("field"),
        "class body should include field, got {span:?}"
    );
}

#[test]
fn parameter_inner_selects_single_argument() {
    let mut h = TestHarness::with_size(60, 20);
    let src = "fn foo(a: u32, b: u32) {}\n";
    seed(&mut h, "main.rs", src);
    h.settle();
    let body_off = src.find("a:").expect("first param");
    jump(&mut h, body_off);
    h.type_keys("m i a");
    let (start, end) = primary_range(&mut h);
    let span = &src[start..end];
    assert!(span.contains("a: u32"), "parameter span {span:?}");
    assert!(
        !span.contains("b:"),
        "inner should not include sibling, got {span:?}"
    );
}

#[test]
fn comment_around_selects_block_of_line_comments() {
    let mut h = TestHarness::with_size(60, 20);
    let src = "// first line\n// second line\nfn foo() {}\n";
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, 4);
    h.type_keys("m a c");
    let (start, end) = primary_range(&mut h);
    let span = &src[start..end];
    assert!(span.contains("first line"));
    assert!(span.contains("second line"));
    assert!(!span.contains("fn foo"));
}

#[test]
fn no_textobjects_query_for_json_is_noop() {
    let mut h = TestHarness::with_size(40, 10);
    let src = "{\"a\": 1}\n";
    seed(&mut h, "data.json", src);
    h.settle();
    jump(&mut h, 5);
    let before = primary_range(&mut h);
    h.type_keys("m i f");
    assert_eq!(
        primary_range(&mut h),
        before,
        "json has no textobjects.scm; function lookup should leave selection unchanged",
    );
}

#[test]
fn pair_char_inner_selects_content() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "(abc)\n");
    jump(&mut h, 2);
    h.type_keys("m i (");
    assert_eq!(primary_range(&mut h), (1, 4));
}

#[test]
fn pair_char_around_includes_delimiters() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "(abc)\n");
    jump(&mut h, 2);
    h.type_keys("m a (");
    assert_eq!(primary_range(&mut h), (0, 5));
}

#[test]
fn pair_char_quote_inner_selects_content() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "\"abc\"\n");
    jump(&mut h, 2);
    h.type_keys("m i \"");
    assert_eq!(primary_range(&mut h), (1, 4));
}

#[test]
fn closest_pair_inner_picks_innermost() {
    let mut h = TestHarness::with_size(60, 10);
    let src = "fn f() { let y = ([x]); }\n";
    seed(&mut h, "main.rs", src);
    h.settle();
    let x_off = src.find('x').expect("target present");
    jump(&mut h, x_off);
    h.type_keys("m i m");
    let (start, end) = primary_range(&mut h);
    assert_eq!(&src[start..end], "x", "innermost pair inner is just x");
}

#[test]
fn pair_char_no_enclosing_is_noop() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "abc\n");
    jump(&mut h, 1);
    let before = primary_range(&mut h);
    h.type_keys("m i (");
    assert_eq!(primary_range(&mut h), before);
}

/// Around leaves the whole pair selected, so the next press has nowhere to
/// go but outward.
#[test]
fn mam_twice_selects_the_enclosing_pair() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "((abc))\n");
    jump(&mut h, 3);

    h.type_keys("m a m");
    assert_eq!(
        primary_range(&mut h),
        (1, 6),
        "the inner pair, delimiters in"
    );

    h.type_keys("m a m");
    assert_eq!(primary_range(&mut h), (0, 7));
}

/// Inside leaves the delimiters out, so the pair around the selection is
/// still the one it came from and the second press keeps it.
#[test]
fn mim_twice_keeps_the_inner_pair() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "((abc))\n");
    jump(&mut h, 3);

    h.type_keys("m i m");
    assert_eq!(primary_range(&mut h), (2, 5));

    h.type_keys("m i m");
    assert_eq!(primary_range(&mut h), (2, 5));
}

/// The cursor sits on the opening delimiter of a backward selection and the
/// closing one of a forward selection, so the direction is worth keeping.
#[test]
fn pair_object_keeps_a_reversed_selection_reversed() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "(abcd)\n");
    jump(&mut h, 4);
    h.type_keys("v h h");
    assert_eq!(h.selection_spans(), vec![(2, 5, true)], "reversed to start");

    h.type_keys("m i (");
    assert_eq!(h.selection_spans(), vec![(1, 5, true)]);
}

#[test]
fn word_object_comes_out_forward_from_a_reversed_selection() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "alpha beta\n");
    jump(&mut h, 3);
    h.type_keys("v h h");
    assert_eq!(h.selection_spans(), vec![(1, 4, true)], "reversed to start");

    h.type_keys("m i w");
    assert_eq!(h.selection_spans(), vec![(0, 5, false)]);
}

#[test]
fn miw_on_whitespace_collapses_to_a_cursor() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "alpha beta\n");
    jump(&mut h, 5);

    h.type_keys("m i w");
    assert_eq!(primary_range(&mut h), (5, 5));
}

#[test]
fn each_cursor_selects_its_own_word() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "foo baz\nbar quux\n");
    h.type_keys("shift-C");
    assert_eq!(h.selection_spans(), vec![(0, 1, false), (8, 9, false)]);

    h.type_keys("m i w");
    assert_eq!(
        h.selection_spans(),
        vec![(0, 3, false), (8, 11, false)],
        "one cursor's word was imposed on the other"
    );
}

#[test]
fn each_cursor_selects_its_own_pair() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "(ab) (cd)\n");
    h.type_keys("%");
    h.type_keys("s");
    h.type_text("[ac]");
    h.type_keys("Enter");
    assert_eq!(h.selection_spans(), vec![(1, 2, false), (6, 7, false)]);

    h.type_keys("m i (");
    assert_eq!(h.selection_spans(), vec![(1, 3, false), (6, 8, false)]);
}

/// Cursors can sit in different injected layers, and the skip zones they
/// read belong to the layer, not to the file. Sharing one scan between
/// them would answer the markdown cursor from the rust tree or the other
/// way about.
#[test]
fn cursors_in_two_layers_each_find_their_own_pair() {
    let mut h = TestHarness::with_size(40, 10);
    // The fenced paren sits inside a rust string, which only rust's own
    // grammar marks as a skip zone. Read through the markdown tree it is an
    // ordinary paren, so the two layers pair it differently.
    seed(&mut h, "doc.md", "(zz1)\n```rust\nfoo(\"(zz2)\");\n```\n");
    h.settle();

    // One cursor in the prose paren, one in the fenced rust paren.
    h.type_keys("%");
    h.type_keys("s");
    h.type_text("zz");
    h.type_keys("Enter");
    assert_eq!(h.selection_spans(), vec![(1, 3, false), (20, 22, false)]);

    h.type_keys("m i m");
    assert_eq!(
        h.selection_spans(),
        vec![(1, 4, false), (18, 25, false)],
        "the fenced cursor skipped the parens inside its string and took the \
         call's own, which only rust's zones say to do",
    );
}

#[test]
fn a_cursor_with_no_object_stays_where_it_is() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "(ab) cd\n");
    h.type_keys("%");
    h.type_keys("s");
    h.type_text("[ad]");
    h.type_keys("Enter");
    assert_eq!(h.selection_spans(), vec![(1, 2, false), (6, 7, false)]);

    // The second cursor is in no pair at all, so it has nothing to select.
    h.type_keys("m i (");
    assert_eq!(
        h.selection_spans(),
        vec![(1, 3, false), (6, 7, false)],
        "a cursor with no object was moved onto another cursor's"
    );
}

#[test]
fn cursors_in_one_word_become_one_selection() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "hello world\n");
    h.type_keys("%");
    h.type_keys("s");
    h.type_text("[he]");
    h.type_keys("Enter");
    assert_eq!(h.selection_spans(), vec![(0, 1, false), (1, 2, false)]);

    h.type_keys("m i w");
    assert_eq!(
        h.selection_spans(),
        vec![(0, 5, false)],
        "both resolve to the same word, so the collection merges them"
    );
}

#[test]
fn word_inner_via_chord() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "hello world\n");
    jump(&mut h, 2);
    h.type_keys("m i w");
    assert_eq!(primary_range(&mut h), (0, 5));
}

#[test]
fn long_word_via_chord() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "buf.txt", "foo.bar baz\n");
    jump(&mut h, 2);
    h.type_keys("m i W");
    assert_eq!(primary_range(&mut h), (0, 7));
}

#[test]
fn test_around_selects_attributed_function() {
    let mut h = TestHarness::with_size(60, 20);
    let src = "#[test]\nfn checks() {\n    assert!(true);\n}\n";
    seed(&mut h, "main.rs", src);
    h.settle();
    let body_off = src.find("assert").expect("body present");
    jump(&mut h, body_off);
    h.type_keys("m a T");
    let (start, end) = primary_range(&mut h);
    let span = &src[start..end];
    assert!(
        span.contains("fn checks"),
        "around should cover the fn, got {span:?}"
    );
    assert!(span.contains("assert!(true)"));
}

#[test]
fn entry_inner_selects_field_value() {
    let mut h = TestHarness::with_size(60, 20);
    let src = "struct S { x: u32 }\nfn f() -> S { S { x: 42 } }\n";
    seed(&mut h, "main.rs", src);
    h.settle();
    let val_off = src.rfind("42").expect("value present");
    jump(&mut h, val_off);
    h.type_keys("m i e");
    let (start, end) = primary_range(&mut h);
    assert_eq!(&src[start..end], "42");
}

#[test]
fn entry_around_selects_array_element() {
    let mut h = TestHarness::with_size(60, 20);
    let src = "fn f() {\n    let a = [1, 2, 3];\n}\n";
    seed(&mut h, "main.rs", src);
    h.settle();
    let elem_off = src.find('2').expect("element present");
    jump(&mut h, elem_off);
    h.type_keys("m a e");
    let (start, end) = primary_range(&mut h);
    assert_eq!(&src[start..end], "2");
}

#[test]
fn entry_inner_on_array_element_is_noop() {
    let mut h = TestHarness::with_size(60, 20);
    let src = "fn f() {\n    let a = [1, 2, 3];\n}\n";
    seed(&mut h, "main.rs", src);
    h.settle();
    let elem_off = src.find('2').expect("element present");
    jump(&mut h, elem_off);
    let before = primary_range(&mut h);
    h.type_keys("m i e");
    assert_eq!(
        primary_range(&mut h),
        before,
        "array elements have only entry.around"
    );
}
