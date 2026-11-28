use std::path::PathBuf;
use stoat::{
    action_handlers::{
        focused_editor_mut,
        movement::{PairScan, PAIR_SCAN_WINDOW_BYTES},
        surround::{
            closest_surround_pair, deepest_tree_at, find_surround_pair, shared_pair_scans,
            SurroundReplaceStage, SURROUND_PAIRS,
        },
    },
    test_fixture::open_scratch_at,
    test_harness::TestHarness,
};
use stoat_action as action;
use stoat_text::Rope;

fn seed(h: &mut TestHarness, contents: &str) -> PathBuf {
    open_scratch_at(h, "/surround-test/buf.txt", contents)
}

/// The deepest of the per-type answers, which is what the closest pair used
/// to be found by. Kept as the oracle for the merged walk.
fn closest_by_type(
    rope: &Rope,
    cursor: usize,
    tree: Option<&stoat_language::Tree>,
) -> Option<(char, char, usize, usize)> {
    SURROUND_PAIRS
        .into_iter()
        .filter_map(|(open, close)| {
            find_surround_pair(
                rope,
                cursor,
                open,
                close,
                &PairScan::around(tree, cursor),
                0,
            )
            .map(|(open_off, close_off)| (open, close, open_off, close_off))
        })
        .max_by_key(|&(_, _, open_off, _)| open_off)
}

/// Text built from every delimiter set, nested and interleaved, so the
/// per-type states have to be kept apart rather than sharing a counter.
fn nested_fixture(seed: u64) -> String {
    const PIECES: [&str; 14] = [
        "(", ")", "[", "]", "{", "}", "<", ">", "\"", "'", "`", "ab ", "\n", "; ",
    ];
    let mut rng = seed;
    let mut text = String::new();
    for _ in 0..120 {
        rng = rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        text.push_str(PIECES[((rng >> 33) % PIECES.len() as u64) as usize]);
    }
    text
}

#[test]
fn one_walk_finds_what_asking_every_type_found() {
    for seed in 0..40u64 {
        let text = nested_fixture(seed);
        let rope = Rope::from(text.as_str());

        // The per-type walk refuses a cursor with nothing after it and the
        // closest walk does not, which is the split Helix has, so the two
        // only answer alike short of the last character.
        for cursor in 0..rope.len().saturating_sub(1) {
            if !text.is_char_boundary(cursor) {
                continue;
            }
            assert_eq!(
                closest_surround_pair(
                    &rope,
                    cursor,
                    &PairScan::around(None, cursor),
                    0,
                    cursor..cursor + 1
                ),
                closest_by_type(&rope, cursor, None),
                "seed {seed}, cursor {cursor}, in {text:?}"
            );
        }
    }
}

/// Two cursors at the ends of a large file reach nothing in common, so each
/// collects the zones of its own window.
///
/// One window spanning them both made either scan walk the whole tree,
/// which is the file rather than what a scan can read. A twenty-thousand
/// line file is about a hundred thousand node visits per press that way.
#[test]
fn far_apart_cursors_each_collect_their_own_window() {
    let mut h = TestHarness::with_size(60, 10);
    // Wider than two windows, so neither cursor's reach can touch the
    // other's string.
    let pad = "fn pad() {}\n";
    let filler = pad.repeat(3 * PAIR_SCAN_WINDOW_BYTES / pad.len());
    let src = format!("let a = \"(early)\";\n{filler}let b = \"(late)\";\n");
    let path = seed_rs(&mut h, &src);

    let early = src.find("(early)").expect("the fixture holds it");
    let late = src.find("(late)").expect("the fixture holds it");
    assert!(
        late - early > 2 * PAIR_SCAN_WINDOW_BYTES,
        "the two cursors have to be further apart than their reaches",
    );

    let ws = h.stoat.active_workspace();
    let buffer_id = ws.buffers.id_for_path(&path).expect("buffer is open");
    let snapshot = ws.buffers.syntax_map(buffer_id).map(|m| m.snapshot());
    let tree = deepest_tree_at(snapshot, early).expect("a covering layer");

    let mut scans = shared_pair_scans([early, late].into_iter());
    assert!(
        scans.scan_for(Some(tree), early).skips(early),
        "the early cursor sits in a string",
    );
    assert!(
        !scans.scan_for(Some(tree), early).skips(late),
        "and its window never reaches the late one",
    );
    assert!(
        scans.scan_for(Some(tree), late).skips(late),
        "the late cursor sits in a string",
    );
    assert!(
        !scans.scan_for(Some(tree), late).skips(early),
        "and its window never reaches the early one",
    );
}

/// The collected zones answer exactly what asking the tree per character
/// answered.
///
/// This is the whole of what the change to a collected list rests on. A
/// node's range contains an offset only when that node is an ancestor of the
/// smallest node there, so the two should agree everywhere, but a boundary
/// offset is one node's end and the next one's start and the two ways of
/// asking could split on it. Every offset of a fixture holding strings,
/// comments, and brackets inside both is what settles that.
#[test]
fn collected_zones_answer_what_asking_the_tree_per_character_did() {
    let mut h = TestHarness::with_size(60, 10);
    let src = "let a = (\"str (with) [brackets]\"); // {comment} 'x'\n\
               let b = [c(d), e{f}, \"g'h\"];\n\
               let c = `raw (x)` + 'y';\n";
    let path = seed_rs(&mut h, src);

    let ws = h.stoat.active_workspace();
    let buffer_id = ws.buffers.id_for_path(&path).expect("buffer is open");
    let rope = ws
        .buffers
        .get(buffer_id)
        .expect("buffer")
        .read()
        .expect("poisoned")
        .rope()
        .clone();
    let snapshot = ws.buffers.syntax_map(buffer_id).map(|m| m.snapshot());
    assert!(snapshot.is_some(), "the fixture has to have parsed");

    let mut zoned = 0usize;
    for cursor in 0..=rope.len() {
        let tree = deepest_tree_at(snapshot, cursor).expect("a covering layer");
        let scan = PairScan::around(Some(tree), cursor);
        let expected = stoat::action_handlers::movement::is_in_string_or_comment(tree, cursor);
        zoned += usize::from(expected);
        assert_eq!(scan.skips(cursor), expected, "offset {cursor}");
    }

    assert!(
        zoned > 0,
        "the fixture has to put some offsets inside a zone for this to say anything",
    );
}

/// The zones cover as far as the scan reaches, not just around the cursor.
///
/// A scan walks thousands of characters, so a window sized to the cursor's
/// neighbourhood would leave a distant string unclassified and its brackets
/// counted as code. The decoy here sits thousands of bytes from the cursor,
/// which is where a too-small window stops covering and starts answering
/// with the wrong pair.
#[test]
fn a_decoy_bracket_far_from_the_cursor_is_still_inside_its_string() {
    let mut h = TestHarness::with_size(60, 10);
    let padding = "        1,\n".repeat(500);
    let src = format!(
        "fn f() {{\n    let a = (\n        \"decoy ( unclosed\",\n{padding}        x\n    );\n}}\n"
    );
    let path = seed_rs(&mut h, &src);

    let ws = h.stoat.active_workspace();
    let buffer_id = ws.buffers.id_for_path(&path).expect("buffer is open");
    let rope = ws
        .buffers
        .get(buffer_id)
        .expect("buffer")
        .read()
        .expect("poisoned")
        .rope()
        .clone();
    let snapshot = ws.buffers.syntax_map(buffer_id).map(|m| m.snapshot());

    let real_open = src.find("let a = (").expect("the tuple opens") + "let a = ".len();
    let decoy = src[real_open + 1..]
        .find('(')
        .map(|i| real_open + 1 + i)
        .expect("the string holds a decoy");
    let cursor = src.rfind('x').expect("the fixture ends with x");
    assert!(
        cursor - decoy > 4_000,
        "the decoy has to be far enough that a small window would miss it",
    );

    let tree = deepest_tree_at(snapshot, cursor);
    let found = closest_surround_pair(
        &rope,
        cursor,
        &PairScan::around(tree, cursor),
        0,
        cursor..cursor + 1,
    );
    assert_eq!(
        found.map(|(open, _, open_off, _)| (open, open_off)),
        Some(('(', real_open)),
        "the pair is the real one, not the bracket inside the string",
    );
}

/// The same comparison over a buffer with a real syntax tree, so the skip
/// zones are live. Both walks consult them, and the property test above
/// passes no tree, which would leave that half unchecked.
#[test]
fn one_walk_agrees_where_skip_zones_are_live() {
    let mut h = TestHarness::with_size(60, 10);
    let src = "let a = (\"str (with) [brackets]\"); // {comment} 'x'\n\
               let b = [c(d), e{f}, \"g'h\"];\n\
               let c = `raw (x)` + 'y';\n";
    let path = seed_rs(&mut h, src);

    let ws = h.stoat.active_workspace();
    let buffer_id = ws.buffers.id_for_path(&path).expect("buffer is open");
    let rope = ws
        .buffers
        .get(buffer_id)
        .expect("buffer")
        .read()
        .expect("poisoned")
        .rope()
        .clone();
    let snapshot = ws.buffers.syntax_map(buffer_id).map(|m| m.snapshot());
    assert!(snapshot.is_some(), "the fixture has to have parsed");

    // Short of the last character, for the reason the property test above
    // gives.
    for cursor in 0..rope.len().saturating_sub(1) {
        let tree = deepest_tree_at(snapshot, cursor);
        assert!(tree.is_some(), "a covering layer at {cursor}");
        assert_eq!(
            closest_surround_pair(
                &rope,
                cursor,
                &PairScan::around(tree, cursor),
                0,
                cursor..cursor + 1
            ),
            closest_by_type(&rope, cursor, tree),
            "cursor {cursor}"
        );
    }
}

#[test]
fn surround_add_wraps_selection_with_paren() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "abc\n");
    h.type_keys("v l l");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SurroundAdd);
    h.type_keys("(");
    assert_eq!(h.buffer_text_at(&path), "(abc)\n");
    assert!(!h.stoat.pending_surround_add);
}

#[test]
fn surround_add_close_char_wraps_with_canonical_pair() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "abc\n");
    h.type_keys("v l l");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SurroundAdd);
    h.type_keys(">");
    assert_eq!(h.buffer_text_at(&path), "<abc>\n");
}

#[test]
fn surround_add_quote_wraps_with_same_char() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "abc\n");
    h.type_keys("v l l");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SurroundAdd);
    h.type_keys("\"");
    assert_eq!(h.buffer_text_at(&path), "\"abc\"\n");
}

#[test]
fn surround_add_arbitrary_char_doubles() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "abc\n");
    h.type_keys("v l l");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SurroundAdd);
    h.type_keys("*");
    assert_eq!(h.buffer_text_at(&path), "*abc*\n");
}

#[test]
fn surround_add_bare_cursor_wraps_char() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "abc\n");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SurroundAdd);
    h.type_keys("(");
    assert_eq!(h.buffer_text_at(&path), "(a)bc\n");
    assert_eq!(
        h.primary_head_offset(),
        2,
        "the selection covers the pair, so the cursor rests on the closer",
    );
    assert!(!h.stoat.pending_surround_add);
}

#[test]
fn surround_add_pending_clears_on_non_char() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "abc\n");
    h.type_keys("v l l");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SurroundAdd);
    assert!(h.stoat.pending_surround_add);
    h.type_keys("escape");
    assert!(!h.stoat.pending_surround_add);
    assert_eq!(h.buffer_text_at(&path), "abc\n");
}

#[test]
fn surround_add_via_match_mode_binding() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "abc\n");
    h.type_keys("v l l");
    h.type_keys("escape");
    h.type_keys("m s [");
    assert_eq!(h.buffer_text_at(&path), "[abc]\n");
    assert_eq!(h.stoat.focused_mode(), "normal");
}

/// The surround chord inserts both delimiters as one step, so one undo
/// takes both back and restores the selection the chord surrounded.
#[test]
fn a_surround_add_undoes_in_one_step() {
    fn text(h: &mut TestHarness) -> String {
        let editor = focused_editor_mut(&mut h.stoat).expect("editor");
        editor
            .display_map
            .snapshot()
            .buffer_snapshot()
            .rope()
            .to_string()
    }

    let mut h = TestHarness::with_size(40, 10);
    h.seed_focused_buffer("hello");
    h.type_keys("%");
    h.type_keys("m s (");
    assert_eq!(text(&mut h), "(hello)");

    h.type_keys("u");
    assert_eq!(
        (text(&mut h), h.selection_spans()),
        ("hello".to_string(), vec![(0, 5, false)]),
        "one undo takes both delimiters back and restores the selection"
    );
}

#[test]
fn surround_replace_paren_with_bracket() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "(abc)\n");
    h.type_keys("l l");
    h.type_keys("m r ( [");
    assert_eq!(h.buffer_text_at(&path), "[abc]\n");
    assert_eq!(h.stoat.focused_mode(), "normal");
    assert_eq!(h.stoat.pending_surround_replace, SurroundReplaceStage::Idle,);
}

#[test]
fn surround_replace_quote_with_quote() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "\"abc\"\n");
    h.type_keys("l l");
    h.type_keys("m r \" '");
    assert_eq!(h.buffer_text_at(&path), "'abc'\n");
}

#[test]
fn surround_replace_no_enclosing_pair_is_noop() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "abc\n");
    h.type_keys("l");
    h.type_keys("m r ( [");
    assert_eq!(h.buffer_text_at(&path), "abc\n");
}

#[test]
fn surround_delete_paren() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "(abc)\n");
    h.type_keys("l l");
    h.type_keys("m d (");
    assert_eq!(h.buffer_text_at(&path), "abc\n");
    assert!(!h.stoat.pending_surround_delete);
}

/// Cursors on the `a` and the `b`, so the two enclosing pairs nest.
fn nested_pairs_with_a_cursor_in_each(h: &mut TestHarness) {
    h.type_keys("%");
    h.type_keys("s");
    h.type_text("[ab]");
    h.type_keys("Enter");
    assert_eq!(
        h.selection_spans(),
        vec![(1, 2, false), (3, 4, false)],
        "fixture needs one cursor inside each pair"
    );
}

#[test]
fn surround_delete_nested_pairs_removes_both() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "(a(b)c)\n");
    nested_pairs_with_a_cursor_in_each(&mut h);

    h.type_keys("m d (");
    assert_eq!(
        h.buffer_text_at(&path),
        "abc\n",
        "the outer close was edited at an offset the inner delete had moved"
    );
}

#[test]
fn count_prefix_surround_delete_takes_outer_pair() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "((abc))\n");
    h.type_keys("l l l");

    h.type_keys("2 m d (");
    assert_eq!(
        h.buffer_text_at(&path),
        "(abc)\n",
        "the count reached past the nearest pair"
    );
}

#[test]
fn count_prefix_surround_replace_takes_outer_pair() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "((abc))\n");
    h.type_keys("l l l");

    h.type_keys("2 m r ( [");
    assert_eq!(h.buffer_text_at(&path), "[(abc)]\n");
}

/// The nearest pair and the one around it are different types, so the count
/// has to order candidates across types rather than per type.
#[test]
fn count_prefix_closest_pair_crosses_types() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "([abc])\n");
    h.type_keys("l l l");

    h.type_keys("2 m d m");
    assert_eq!(
        h.buffer_text_at(&path),
        "[abc]\n",
        "the parens went, the brackets stayed"
    );
}

#[test]
fn count_past_the_outermost_pair_edits_nothing() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "(abc)\n");
    h.type_keys("l l");

    h.type_keys("3 m d (");
    assert_eq!(h.buffer_text_at(&path), "(abc)\n");
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("no surround pair around one of the cursors"),
    );
}

/// A chord armed without a count reaches the nearest pair, whatever the
/// count the last chord captured.
#[test]
fn count_does_not_carry_to_the_next_chord() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "((abc))\n");
    h.type_keys("l l l");

    h.type_keys("2 m d (");
    h.type_keys("m d (");
    assert_eq!(h.buffer_text_at(&path), "abc\n");
}

#[test]
fn surround_replace_nested_pairs_replaces_both() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "(a(b)c)\n");
    nested_pairs_with_a_cursor_in_each(&mut h);

    h.type_keys("m r ( [");
    assert_eq!(h.buffer_text_at(&path), "[a[b]c]\n");
}

/// Either end of a bracket names the whole bracket, so the closing quote
/// answers to the opening one the user typed.
#[test]
fn surround_delete_a_curly_quote_pair() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "\u{2018}abc\u{2019}\n");
    h.type_keys("l l");

    h.type_keys("m d \u{2018}");
    assert_eq!(h.buffer_text_at(&path), "abc\n");
}

#[test]
fn surround_replace_nested_pairs_with_a_wider_delimiter() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "(a(b)c)\n");
    nested_pairs_with_a_cursor_in_each(&mut h);

    // Two bytes replacing one, so every offset after the first edit moves.
    h.type_keys("m r ( \u{ab}");
    assert_eq!(h.buffer_text_at(&path), "\u{ab}a\u{ab}b\u{bb}c\u{bb}\n");
}

#[test]
fn surround_delete_pairs_sharing_a_quote_aborts() {
    let mut h = TestHarness::with_size(40, 10);
    // The middle quote closes the first pair and opens the second, so the
    // two cursors name overlapping pairs.
    let path = seed(&mut h, "\"a\"b\"\n");
    nested_pairs_with_a_cursor_in_each(&mut h);

    h.type_keys("m d \"");
    assert_eq!(
        h.buffer_text_at(&path),
        "\"a\"b\"\n",
        "neither cursor edits, since the pairs overlap",
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("two cursors share a surround pair"),
    );
}

/// One cursor without a pair stops the whole operation. Editing the
/// cursors that matched leaves the user unable to tell which those were.
#[test]
fn surround_delete_aborts_when_one_cursor_has_no_pair() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "(a)\nbcd\n");
    h.type_keys("l");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::AddSelectionBelow);

    h.type_keys("m d (");
    assert_eq!(
        h.buffer_text_at(&path),
        "(a)\nbcd\n",
        "the first cursor's pair survives because the second has none",
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("no surround pair around one of the cursors"),
    );
}

#[test]
fn surround_delete_quote() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "\"abc\"\n");
    h.type_keys("l l");
    h.type_keys("m d \"");
    assert_eq!(h.buffer_text_at(&path), "abc\n");
}

#[test]
fn surround_delete_no_enclosing_pair_is_noop() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "abc\n");
    h.type_keys("m d (");
    assert_eq!(h.buffer_text_at(&path), "abc\n");
}

#[test]
fn surround_replace_pending_clears_on_non_char_in_await_from() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "(abc)\n");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SurroundReplace);
    assert_eq!(
        h.stoat.pending_surround_replace,
        SurroundReplaceStage::AwaitFrom,
    );
    h.type_keys("escape");
    assert_eq!(h.stoat.pending_surround_replace, SurroundReplaceStage::Idle,);
    assert_eq!(h.buffer_text_at(&path), "(abc)\n");
}

#[test]
fn surround_delete_pending_clears_on_non_char() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "(abc)\n");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SurroundDelete);
    assert!(h.stoat.pending_surround_delete);
    h.type_keys("escape");
    assert!(!h.stoat.pending_surround_delete);
    assert_eq!(h.buffer_text_at(&path), "(abc)\n");
}

/// The key that cancels the chord reaches nothing else.
///
/// The mode shows it for the object chords, but not for this one. The
/// match menu's surround arms hand back normal mode as they arm, so a
/// chord armed from select mode has no select mode left to lose. What
/// normal mode binds Escape to shows it instead.
#[test]
fn cancelling_surround_delete_leaves_the_key_hints_alone() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "(abc)\n");
    h.stoat.key_hints_visible = true;

    h.type_keys("m d");
    assert!(h.stoat.pending_surround_delete, "chord armed");

    h.type_keys("escape");
    assert!(!h.stoat.pending_surround_delete, "chord dropped");
    assert!(
        h.stoat.key_hints_visible,
        "normal mode binds Escape to dismissing the hints, which this press never reached"
    );
    assert_eq!(h.buffer_text_at(&path), "(abc)\n");
}

fn seed_rs(h: &mut TestHarness, contents: &str) -> PathBuf {
    let path = open_scratch_at(h, "/surround-test/main.rs", contents);
    h.stoat.drive_background();
    let _ = h.stoat.render();
    h.settle();
    h.stoat.drive_background();
    let _ = h.stoat.render();
    h.settle();
    path
}

#[test]
fn surround_delete_counts_a_balanced_pair_inside_a_string() {
    let mut h = TestHarness::with_size(60, 10);
    let src = "let _ = (\"outer (inner)\");\n";
    let path = seed_rs(&mut h, src);
    let cursor = src.find("outer").expect("cursor target");
    stoat::action_handlers::movement::jump_to_offset(&mut h.stoat, cursor);
    h.type_keys("m d (");
    assert_eq!(h.buffer_text_at(&path), "let _ = \"outer (inner)\";\n");
}

/// The chord that names a pair type reads the text alone, so a delimiter
/// inside a string literal is a delimiter. Helix answers the same, and its
/// `m d m` counterpart is the one that consults the tree.
#[test]
fn surround_delete_reaches_a_bracket_inside_a_string() {
    let mut h = TestHarness::with_size(60, 10);
    let src = "let s = \"a (inner) b\";\n";
    let path = seed_rs(&mut h, src);
    let cursor = src.find("inner").expect("cursor target");
    stoat::action_handlers::movement::jump_to_offset(&mut h.stoat, cursor);

    h.type_keys("m d (");
    assert_eq!(h.buffer_text_at(&path), "let s = \"a inner b\";\n");
}

#[test]
fn surround_replace_counts_a_balanced_pair_inside_a_comment() {
    let mut h = TestHarness::with_size(60, 10);
    let src = "fn f() { /* (foo) */ let x = (bar); }\n";
    let path = seed_rs(&mut h, src);
    let cursor = src.find("bar").expect("cursor target");
    stoat::action_handlers::movement::jump_to_offset(&mut h.stoat, cursor);
    h.type_keys("m r ( [");
    assert_eq!(
        h.buffer_text_at(&path),
        "fn f() { /* (foo) */ let x = [bar]; }\n",
    );
}

#[test]
fn surround_delete_quote_on_open_with_tree() {
    let mut h = TestHarness::with_size(60, 10);
    let src = "let s = \"abc\";\n";
    let path = seed_rs(&mut h, src);
    let cursor = src.find('"').expect("opening quote present");
    stoat::action_handlers::movement::jump_to_offset(&mut h.stoat, cursor);
    h.type_keys("m d \"");
    assert_eq!(h.buffer_text_at(&path), "let s = abc;\n");
}

#[test]
fn surround_delete_quote_on_close_with_tree() {
    let mut h = TestHarness::with_size(60, 10);
    let src = "let s = \"abc\";\n";
    let path = seed_rs(&mut h, src);
    let cursor = src.rfind('"').expect("closing quote present");
    stoat::action_handlers::movement::jump_to_offset(&mut h.stoat, cursor);
    h.type_keys("m d \"");
    assert_eq!(h.buffer_text_at(&path), "let s = abc;\n");
}

#[test]
fn surround_replace_quote_on_quote_with_tree() {
    let mut h = TestHarness::with_size(60, 10);
    let src = "let s = \"abc\";\n";
    let path = seed_rs(&mut h, src);
    let cursor = src.find('"').expect("opening quote present");
    stoat::action_handlers::movement::jump_to_offset(&mut h.stoat, cursor);
    h.type_keys("m r \" '");
    assert_eq!(h.buffer_text_at(&path), "let s = 'abc';\n");
}

/// A char literal is quoted the same way a string is, so a cursor on its
/// quote resolves the same way.
///
/// The grammar calls it a `char_literal`, which no test for the word
/// "string" matches. What makes it a quoted node is that the quote closes
/// it.
#[test]
fn surround_delete_quote_on_a_char_literal() {
    let mut h = TestHarness::with_size(60, 10);
    let src = "let c = 'x';\n";
    let path = seed_rs(&mut h, src);
    let cursor = src.find('\'').expect("opening quote present");
    stoat::action_handlers::movement::jump_to_offset(&mut h.stoat, cursor);
    h.type_keys("m d '");
    assert_eq!(h.buffer_text_at(&path), "let c = x;\n");
}

/// A quote with no literal around it resolves to nothing, rather than to
/// whichever node happens to contain it.
///
/// The apostrophe here sits in a comment, so no node closes on one. Without
/// that test the climb settles on the comment and pairs the apostrophe with
/// the comment's own last character.
#[test]
fn surround_delete_quote_in_a_comment_finds_no_pair() {
    let mut h = TestHarness::with_size(60, 10);
    let src = "// it's fine\nlet x = 1;\n";
    let path = seed_rs(&mut h, src);
    let cursor = src.find('\'').expect("apostrophe present");
    stoat::action_handlers::movement::jump_to_offset(&mut h.stoat, cursor);
    h.type_keys("m d '");
    assert_eq!(h.buffer_text_at(&path), src, "nothing is deleted");
}

/// A prefixed literal opens with its prefix, not its quote, so a rule
/// reading the node's first byte refuses it.
#[test]
fn surround_delete_quote_on_a_raw_string() {
    let mut h = TestHarness::with_size(60, 10);
    let src = "let s = r\"abc\";\n";
    let path = seed_rs(&mut h, src);
    let cursor = src.find('"').expect("opening quote present");
    stoat::action_handlers::movement::jump_to_offset(&mut h.stoat, cursor);
    h.type_keys("m d \"");
    assert_eq!(h.buffer_text_at(&path), "let s = rabc;\n");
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

#[test]
fn cursor_offset_after_surround_add_collapsed_into_selection() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "abc\n");
    h.type_keys("v l l");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SurroundAdd);
    h.type_keys("(");
    assert_eq!(h.buffer_text_at(&path), "(abc)\n");
    assert_eq!(
        primary_range(&mut h),
        (0, 5),
        "the pair is what the operation made, so it is what stays selected",
    );
}

/// Enter names a line ending, which puts the selection on a line of its
/// own. LF whatever the file uses, since that is what the buffer holds.
#[test]
fn surround_add_enter_wraps_in_line_endings() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "abc\n");
    h.type_keys("v l l");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SurroundAdd);
    h.type_keys("enter");

    assert_eq!(h.buffer_text_at(&path), "\nabc\n\n");
    assert!(!h.stoat.pending_surround_add, "the chord is spent");
}

/// The wrap ends in normal mode, so the next motion moves rather than
/// extends. The chord's last key never reaches the keymap, which leaves
/// the handler as the only place to do it.
#[test]
fn surround_add_exits_select_mode() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "abc\n");
    h.type_keys("v l l");
    assert_eq!(h.stoat.focused_mode(), "select");

    stoat::action_handlers::dispatch(&mut h.stoat, &action::SurroundAdd);
    h.type_keys("(");
    assert_eq!(h.buffer_text_at(&path), "(abc)\n");
    assert_eq!(h.stoat.focused_mode(), "normal");
}

#[test]
fn cursor_offset_after_surround_replace_in_paren() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "(abc)\n");
    stoat::action_handlers::movement::jump_to_offset(&mut h.stoat, 2);
    h.type_keys("m r ( [");
    assert_eq!(h.buffer_text_at(&path), "[abc]\n");
    assert_eq!(h.primary_head_offset(), 2);
}

#[test]
fn cursor_offset_after_surround_delete_paren() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "(abc)\n");
    stoat::action_handlers::movement::jump_to_offset(&mut h.stoat, 2);
    h.type_keys("m d (");
    assert_eq!(h.buffer_text_at(&path), "abc\n");
    assert_eq!(h.primary_head_offset(), 1);
}

#[test]
fn cursor_offset_after_surround_replace_quote() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "\"abc\"\n");
    stoat::action_handlers::movement::jump_to_offset(&mut h.stoat, 2);
    h.type_keys("m r \" '");
    assert_eq!(h.buffer_text_at(&path), "'abc'\n");
    assert_eq!(h.primary_head_offset(), 2);
}

#[test]
fn surround_delete_closest_removes_pair() {
    let mut h = TestHarness::with_size(40, 10);
    let path = seed(&mut h, "(abc)\n");
    stoat::action_handlers::movement::jump_to_offset(&mut h.stoat, 2);
    h.type_keys("m d m");
    assert_eq!(h.buffer_text_at(&path), "abc\n");
}

#[test]
fn surround_replace_closest_rewrites_innermost() {
    let mut h = TestHarness::with_size(40, 10);
    let src = "[(x)]\n";
    let path = seed(&mut h, src);
    let cursor = src.find('x').expect("target present");
    stoat::action_handlers::movement::jump_to_offset(&mut h.stoat, cursor);
    h.type_keys("m r m ]");
    assert_eq!(h.buffer_text_at(&path), "[[x]]\n");
}
