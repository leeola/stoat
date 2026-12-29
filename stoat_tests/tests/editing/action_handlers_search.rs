use crossterm::event::{MouseButton, MouseEventKind};
use std::{path::PathBuf, sync::Arc};
use stoat::{
    EventLoop,
    buffer::BufferId,
    diff_changes,
    diff_changes::DiffChangesState,
    display_map::DisplayPoint,
    editor_state::ScrollGlide,
    editor_view,
    search_state::{LastSearch, SearchDirection},
    test_fixture::{mouse_event, open_scratch_at},
    test_harness::TestHarness,
};
use stoat_action as action;

fn seed(h: &mut TestHarness, contents: &str) -> PathBuf {
    open_scratch_at(h, "/search-test/buf.txt", contents)
}

/// The match becomes the selection, not a cursor parked at its start, so
/// the operation after a search acts on the matched text.
#[test]
fn forward_search_selects_the_first_match_after_the_cursor() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc\n");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::OpenSearchInput);
    assert_eq!(h.stoat.focused_mode(), "insert");
    h.type_text("abc");
    h.type_keys("enter");
    assert_eq!(h.selection_spans(), vec![(8, 11, false)]);
    assert_eq!(h.stoat.focused_mode(), "normal");
}

/// The selection is the one mark a search leaves on screen. The other
/// matches paint as plain text, as in Helix.
#[test]
fn a_search_washes_no_match_outside_the_selection() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc xyz abc\n");
    h.type_keys("/");
    h.type_text("abc");
    h.type_keys("enter");

    let match_bg = h
        .stoat
        .theme
        .get(stoat::theme::scope::UI_SEARCH_MATCH)
        .bg
        .expect("a search match background");
    let buf = h.render_composited();
    let washed: Vec<(u16, u16)> = (0..buf.area.height)
        .flat_map(|y| (0..buf.area.width).map(move |x| (x, y)))
        .filter(|&cell| buf[cell].bg == match_bg)
        .collect();
    assert_eq!(
        (h.selection_spans(), washed),
        (vec![(8, 11, false)], Vec::new()),
        "the search selects one match and washes no cell",
    );
}

/// Every workspace numbers its buffers from the same start, so this file has
/// the buffer id and the version of the file that the search before it read.
#[test]
fn a_search_reads_the_file_of_its_own_workspace() {
    let mut h = TestHarness::with_size(40, 10);
    open_scratch_at(&mut h, "/search-test/a.txt", "one abc\n");
    h.type_keys("/ a b c enter");

    h.type_action("NewWorkspace()");
    open_scratch_at(&mut h, "/search-test/b.txt", "wxyz two abc\n");
    h.type_keys("/ a b c enter");

    assert_eq!(h.selection_spans(), vec![(9, 12, false)]);
}

/// A held text costs as much as its file, so a search holds no other file's.
#[test]
fn a_search_holds_the_text_of_its_own_file_alone() {
    let mut h = TestHarness::with_size(40, 10);
    for name in ["a.txt", "b.txt"] {
        open_scratch_at(&mut h, &format!("/search-test/{name}"), "one abc\n");
        h.type_keys("/ a b c enter");

        let (_, shown) = h.stoat.focused_editor_ids().expect("a focused editor");
        let texts = &h.stoat.active_workspace().search_text;
        let held: Vec<BufferId> = texts.iter().map(|text| text.buffer).collect();
        assert_eq!(held, [shown], "{name}");
    }
}

#[test]
fn forward_search_wraps_when_no_match_after_cursor() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def\n");
    h.type_keys("l l l l l");
    h.type_keys("/");
    h.type_text("abc");
    h.type_keys("enter");
    assert_eq!(h.selection_spans(), vec![(0, 3, false)]);
}

/// The goto menu's select flavor reaches reverse search, and the prompt
/// reads its origin through `in_select_mode`, which answers yes for the
/// `select` the chord hands back before it opens the prompt.
#[test]
fn select_goto_question_opens_a_reverse_search_that_extends() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc\n");
    h.type_keys("v l l");

    h.type_keys("g");
    assert_eq!(h.stoat.focused_mode(), "select_goto", "menu entered");

    h.type_keys("?");
    let state = h.stoat.search_input.as_ref().expect("prompt opened");
    assert_eq!(state.direction, SearchDirection::Reverse);
    assert_eq!(
        state.origin.as_ref().map(|origin| origin.extend),
        Some(true),
        "opened from select mode, so the match joins"
    );
}

/// A `?` chord opens a prompt and hands the menu's mode back, and the order
/// decides which editor the hand-back lands on. After the open, focus is the
/// prompt's own editor, so a switch there drops the prompt out of insert.
///
/// The wrong order has two symptoms, and both are pinned here. A prompt
/// that takes no keys is indistinguishable from one that never opened. A
/// pane left in the menu mode surfaces the moment the prompt closes.
#[test]
fn a_reverse_search_chord_takes_keys_and_hands_the_mode_back() {
    for (chord, back) in [("g ?", "normal"), ("v g ?", "select")] {
        let mut h = TestHarness::with_size(40, 10);
        seed(&mut h, "abc def abc\n");

        h.type_keys(chord);
        h.type_text("de");

        let state = h.stoat.search_input.as_ref().expect("prompt opened");
        assert_eq!(
            state.input.text(h.stoat.active_workspace()),
            "de",
            "`{chord}` opens a prompt that takes the keys typed into it",
        );
        assert_eq!(h.stoat.focused_mode(), "insert", "`{chord}` prompt is live");

        h.type_keys("escape");
        assert_eq!(
            h.stoat.focused_mode(),
            back,
            "`{chord}` leaves the menu behind once the prompt closes",
        );
    }
}

/// A mid-text insert cursor is a one-wide range, and its head is a cluster
/// past the point where the next key lands. The caret marks that point.
#[test]
fn prompt_caret_marks_the_insertion_point() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc\n");
    h.type_keys("/");
    h.type_text("abc");
    h.type_keys("left");

    let prompt = stoat::search_state::prompt_display(&mut h.stoat).expect("prompt opened");
    assert_eq!((prompt.text.as_str(), prompt.cursor), ("abc", 2));

    h.type_text("X");
    let prompt = stoat::search_state::prompt_display(&mut h.stoat).expect("prompt opened");
    assert_eq!(
        (prompt.text.as_str(), prompt.cursor),
        ("abXc", 3),
        "the key lands at the caret, and the caret stays on c",
    );
}

#[test]
/// The help binding covers every mode that does not claim `?`, and it
/// outranks a mode block on atom count, so this says the normal goto menu
/// still reaches reverse search now that `select_goto` has joined its
/// exclusion list.
fn goto_question_opens_a_reverse_search() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc\n");

    h.type_keys("g ?");
    let state = h.stoat.search_input.as_ref().expect("prompt opened");
    assert_eq!(state.direction, SearchDirection::Reverse);
    assert_eq!(
        state.origin.as_ref().map(|origin| origin.extend),
        Some(false),
        "opened from normal mode, so the match replaces"
    );
}

/// Ten steps right put the cursor on the last cell of the second `abc`, so
/// that match reaches past the cursor and the first one answers.
///
/// The match the cursor stands inside is the text the search started from,
/// so taking it leaves a repeat with nowhere to move.
#[test]
fn reverse_search_selects_the_first_match_before_the_cursor() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc\n");
    h.type_keys("l l l l l l l l l l");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::OpenReverseSearchInput);
    h.type_text("abc");
    h.type_keys("enter");
    assert_eq!(h.selection_spans(), vec![(0, 3, false)]);
}

#[test]
fn reverse_search_wraps_when_no_match_before_cursor() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def\n");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::OpenReverseSearchInput);
    h.type_text("abc");
    h.type_keys("enter");
    assert_eq!(h.selection_spans(), vec![(0, 3, false)]);
}

/// A variable-length pattern selects what it actually matched, which is
/// what a fixed-width landing at the match start hides.
#[test]
fn a_variable_length_match_selects_its_whole_span() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "ab 1 22 333\n");
    h.type_keys("/");
    h.type_text("\\d+");
    h.type_keys("enter");
    assert_eq!(h.selection_spans(), vec![(3, 4, false)]);

    stoat::action_handlers::dispatch(&mut h.stoat, &action::SearchNext);
    assert_eq!(h.selection_spans(), vec![(5, 7, false)]);

    stoat::action_handlers::dispatch(&mut h.stoat, &action::SearchNext);
    assert_eq!(h.selection_spans(), vec![(8, 11, false)]);
}

/// A reversed primary keeps facing backward through a search, so the set
/// does not silently flip under the user.
#[test]
fn a_search_keeps_the_primary_facing_the_way_it_did() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc\n");
    h.type_keys("v l l");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::FlipSelections);
    assert!(h.selection_spans()[0].2, "the fixture starts reversed");

    h.type_keys("escape");
    h.type_keys("/");
    h.type_text("abc");
    h.type_keys("enter");
    assert_eq!(h.selection_spans(), vec![(8, 11, true)]);
}

/// Only the primary takes the match. Landing it on every selection makes
/// the spans identical, and identical spans merge, which collapses the set
/// to one on the first press.
#[test]
fn a_search_leaves_the_other_selections_alone() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc\n");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::AddSelectionBelow);
    h.type_keys("/");
    h.type_text("def");
    h.type_keys("enter");
    assert_eq!(
        h.selection_spans(),
        vec![(0, 1, false), (4, 7, false)],
        "the non-primary keeps its own span while the primary takes the match",
    );
}

/// A repeat that ran off the end of the buffer says so, and one that found
/// a match ahead of the cursor says nothing.
///
/// Without the report the jump back to the top is indistinguishable from
/// an ordinary step, so a walk through a file silently starts over.
#[test]
fn a_repeat_that_wraps_reports_it() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc\n");
    h.type_keys("/");
    h.type_text("abc");
    h.type_keys("enter");
    assert_eq!(h.selection_spans(), vec![(8, 11, false)]);
    assert_eq!(
        h.stoat.pending_message, None,
        "the submitted search reports nothing",
    );

    stoat::action_handlers::dispatch(&mut h.stoat, &action::SearchNext);
    assert_eq!(h.selection_spans(), vec![(0, 3, false)]);
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("Wrapped around document"),
    );

    h.stoat.pending_message = None;
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SearchNext);
    assert_eq!(h.selection_spans(), vec![(8, 11, false)]);
    assert_eq!(
        h.stoat.pending_message, None,
        "a match ahead of the cursor is not worth reporting",
    );
}

/// A repeat for a pattern the buffer does not hold says so rather than
/// looking like a dead key.
#[test]
fn a_repeat_with_no_match_anywhere_reports_it() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def\n");
    h.type_keys("/");
    h.type_text("zzz");
    h.type_keys("enter");
    assert_eq!(
        h.stoat.pending_message, None,
        "the submitted search reports nothing",
    );

    stoat::action_handlers::dispatch(&mut h.stoat, &action::SearchNext);
    assert_eq!(h.stoat.pending_message.as_deref(), Some("No more matches"),);
}

/// In select mode a repeat collects, so the set grows by one per press and
/// every earlier range stays.
///
/// Moving one selection over the matches instead loses everything walked
/// past, which is the point of searching from select mode at all.
#[test]
fn a_select_mode_repeat_adds_the_match_to_the_set() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc xyz abc\n");
    h.type_keys("/");
    h.type_text("abc");
    h.type_keys("enter");
    assert_eq!(h.selection_spans(), vec![(8, 11, false)]);

    h.type_keys("v");
    h.type_keys("n");
    assert_eq!(
        h.selection_spans(),
        vec![(8, 11, false), (16, 19, false)],
        "the match joined the set rather than replacing it",
    );

    h.type_keys("n");
    assert_eq!(
        h.selection_spans(),
        vec![(0, 3, false), (8, 11, false), (16, 19, false)],
        "and the walk carried on from the one just added, wrapping",
    );
}

/// A normal-mode repeat still moves one selection rather than collecting.
#[test]
fn a_normal_mode_repeat_still_replaces_the_primary() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc xyz abc\n");
    h.type_keys("/");
    h.type_text("abc");
    h.type_keys("enter");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SearchNext);
    assert_eq!(h.selection_spans(), vec![(16, 19, false)]);
}

/// A prompt opened in select mode appends at submit, whatever mode the
/// user is in by the time they press enter.
///
/// Reading the mode at submit instead makes the same keystrokes behave
/// differently depending on when the pattern was finished.
#[test]
fn a_select_mode_prompt_appends_at_submit() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc\n");
    h.type_keys("v l l");
    assert_eq!(h.selection_spans(), vec![(0, 3, false)]);

    h.type_keys("/");
    h.type_text("abc");
    h.type_keys("enter");
    assert_eq!(
        h.selection_spans(),
        vec![(0, 3, false), (8, 11, false)],
        "the original selection survives beside the match",
    );
}

/// A lowercase pattern carries no evidence the case matters, so it finds
/// text in any case.
#[test]
fn a_lowercase_pattern_matches_any_case() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "xx ABC\n");
    h.type_keys("/");
    h.type_text("abc");
    h.type_keys("enter");
    assert_eq!(h.selection_spans(), vec![(3, 6, false)]);
}

/// One uppercase character is a deliberate reach for shift, so the whole
/// pattern turns case-sensitive.
#[test]
fn an_uppercase_character_makes_the_pattern_case_sensitive() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "xx abc\n");
    h.type_keys("/");
    h.type_text("Abc");
    h.type_keys("enter");
    assert_eq!(
        h.selection_spans(),
        vec![(0, 1, false)],
        "nothing matched, so the cursor stayed where it was",
    );
}

/// Turning the setting off searches case-sensitively whatever the pattern
/// looks like.
#[test]
fn smart_case_off_keeps_a_lowercase_pattern_case_sensitive() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "xx ABC\n");
    h.stoat.settings.search_smart_case = Some(false);
    h.type_keys("/");
    h.type_text("abc");
    h.type_keys("enter");
    assert_eq!(h.selection_spans(), vec![(0, 1, false)]);
}

/// The stored pattern, or `None` when nothing has been searched for.
fn stored_pattern(h: &TestHarness) -> Option<&str> {
    h.stoat
        .active_workspace()
        .last_search
        .as_ref()
        .map(|s| s.query.as_str())
}

fn select_ranges(h: &mut TestHarness, ranges: &[(usize, usize)]) {
    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("editor");
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    let pieces = ranges.to_vec();
    editor
        .selections
        .split_each(buf_snap, stoat_text::Bias::Right, |_| pieces.clone());
}

/// A selection covering a whole word is anchored at both edges, so the
/// pattern finds that word rather than every occurrence inside a longer
/// one.
#[test]
fn a_word_selection_gets_boundary_anchors() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "foo foobar\n");
    h.type_keys("v l l");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SearchSelectionDetectWordBoundaries);
    assert_eq!(stored_pattern(&h), Some("\\bfoo\\b"));
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("search pattern set to '\\bfoo\\b'"),
    );
}

/// A selection cut mid-word is anchored at neither edge, since no word
/// boundary sits there to anchor to.
#[test]
fn a_mid_word_selection_gets_no_anchors() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "foobar\n");
    h.type_keys("l");
    h.type_keys("v l");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SearchSelectionDetectWordBoundaries);
    assert_eq!(stored_pattern(&h), Some("oo"));
}

/// The plain form never anchors, whatever the selection's edges sit on.
#[test]
fn the_plain_form_never_anchors() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "foo foobar\n");
    h.type_keys("v l l");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SearchSelection);
    assert_eq!(stored_pattern(&h), Some("foo"));
}

/// Distinct selections join as alternatives, and identical ones collapse,
/// so selecting the same word twice searches for it once.
#[test]
fn selections_join_as_alternatives_and_duplicates_collapse() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "ab cd ab\n");
    select_ranges(&mut h, &[(0, 2), (3, 5), (6, 8)]);
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SearchSelection);
    assert_eq!(stored_pattern(&h), Some("ab|cd"));
}

/// A selection holding regex syntax is escaped, so it searches for the
/// text rather than compiling as a pattern of its own.
#[test]
fn a_selection_holding_regex_syntax_is_escaped() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "a.c\n");
    h.type_keys("v l l");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SearchSelection);
    assert_eq!(stored_pattern(&h), Some("a\\.c"));

    // The stored pattern drives n, so it has to find the literal text.
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SearchNext);
    assert_eq!(h.selection_spans(), vec![(0, 3, false)]);
}

/// A count walks that many matches in one press, rather than one.
#[test]
fn a_count_repeats_the_search_that_many_times() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc x abc y abc z abc w abc\n");
    h.type_keys("/");
    h.type_text("abc");
    h.type_keys("enter");
    assert_eq!(h.selection_spans(), vec![(6, 9, false)]);

    h.stoat.pending_count = Some(3);
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SearchNext);
    assert_eq!(
        h.selection_spans(),
        vec![(24, 27, false)],
        "three matches on, not one",
    );

    h.stoat.pending_count = Some(3);
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SearchPrev);
    assert_eq!(
        h.selection_spans(),
        vec![(6, 9, false)],
        "and the same three back",
    );
}

#[test]
fn search_next_repeats_forward_search() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc xyz\n");
    h.type_keys("/");
    h.type_text("abc");
    h.type_keys("enter");
    assert_eq!(h.selection_spans(), vec![(8, 11, false)]);
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SearchNext);
    assert_eq!(h.selection_spans(), vec![(0, 3, false)]);
}

/// The text the primary selection covers, which says whether a jump landed
/// on a match rather than where a match used to be.
fn selected_text(h: &mut TestHarness) -> String {
    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("editor");
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    let sel = editor.selections.newest_anchor();
    let start = buf_snap.resolve_anchor(&sel.start);
    let end = buf_snap.resolve_anchor(&sel.end);
    buf_snap.rope().slice(start..end).to_string()
}

#[test]
fn a_repeat_after_an_edit_searches_the_edited_buffer() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc xyz\n");
    h.type_keys("/");
    h.type_text("abc");
    h.type_keys("enter");

    // Shifts every following match along, so a repeat reading anything but
    // the buffer as it stands now lands short of one.
    h.type_keys("i");
    h.type_text("zz");
    h.type_keys("escape");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SearchNext);

    assert_eq!(
        selected_text(&mut h),
        "abc",
        "the repeat landed on a match in the edited buffer, not where one used to be"
    );
}

/// The text a prompt's keystroke scanned, as the held copy holds it.
fn held_text(h: &TestHarness) -> Arc<String> {
    Arc::clone(
        &h.stoat
            .active_workspace()
            .search_text
            .first()
            .expect("a held text")
            .text,
    )
}

/// The second keystroke of a search scans the copy the first one held,
/// since the buffer's text did not move between them.
#[test]
fn a_second_keystroke_reuses_the_held_text() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc\n");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::OpenSearchInput);
    h.type_text("a");
    let first = held_text(&h);
    h.type_text("b");
    assert!(
        Arc::ptr_eq(&first, &held_text(&h)),
        "the second keystroke scanned the same copy"
    );
}

/// A search after an edit scans the edited text, so the held copy follows
/// the buffer's version.
#[test]
fn a_search_after_an_edit_finds_the_edited_text() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def\n");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::OpenSearchInput);
    h.type_text("def");
    h.type_keys("enter");
    h.type_keys("A");
    h.type_text(" ghi");
    h.type_keys("escape");

    stoat::action_handlers::dispatch(&mut h.stoat, &action::OpenSearchInput);
    h.type_text("ghi");
    h.type_keys("enter");
    assert_eq!(h.selection_spans(), vec![(8, 11, false)]);
}

#[test]
fn search_prev_flips_direction() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc xyz\n");
    h.type_keys("/");
    h.type_text("abc");
    h.type_keys("enter");
    assert_eq!(h.selection_spans(), vec![(8, 11, false)]);
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SearchPrev);
    assert_eq!(
        h.selection_spans(),
        vec![(0, 3, false)],
        "the reverse walk starts at the selection's start, so it leaves the match it is on",
    );
}

/// A reverse repeat with nothing behind the cursor wraps to the file's last
/// match. That is the one case reading past the cursor, so it is the one the
/// early stop could get wrong.
#[test]
fn search_prev_from_the_top_wraps_to_the_last_match() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc xyz abc\n");
    h.type_keys("/");
    h.type_text("abc");
    h.type_keys("enter");
    assert_eq!(h.selection_spans(), vec![(8, 11, false)]);

    stoat::action_handlers::dispatch(&mut h.stoat, &action::SearchPrev);
    assert_eq!(
        h.selection_spans(),
        vec![(0, 3, false)],
        "back to the first match",
    );

    stoat::action_handlers::dispatch(&mut h.stoat, &action::SearchPrev);
    assert_eq!(
        h.selection_spans(),
        vec![(16, 19, false)],
        "nothing lies before the top, so it wraps to the last match",
    );
}

/// A pattern that does not compile finds nothing, but it is still what the
/// user typed, and the search register pastes it back.
#[test]
fn an_uncompilable_pattern_still_stores_its_query() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def\n");
    let before = h.primary_head_offset();

    h.type_keys("/");
    h.type_text("[");
    h.type_keys("enter");

    assert_eq!(h.primary_head_offset(), before, "no match, so no jump");
    assert_eq!(
        h.stoat
            .active_workspace()
            .last_search
            .as_ref()
            .map(|s| s.query.as_str()),
        Some("["),
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("invalid regex: ["),
        "the submit says why nothing happened",
    );

    h.stoat.pending_message = None;
    assert_eq!(
        stoat::action_handlers::dispatch(&mut h.stoat, &action::SearchNext),
        stoat::app::UpdateEffect::Redraw,
        "and the repeat repaints to say it again",
    );
    assert_eq!(h.stoat.pending_message.as_deref(), Some("invalid regex: ["),);
}

/// A search reaches the panes through the selection and the view it moves,
/// which the display map and the pane key answer for, so no step of it
/// repaints every pane. The prompt shows in the status row, which paints on
/// every frame.
#[test]
fn a_search_leaves_the_paint_generation_alone() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def\nabc\n");
    let before = h.stoat.paint_generation;

    h.type_keys("j");
    let moved = h.stoat.paint_generation;
    h.type_keys("/");
    h.type_text("abc");
    let previewed = h.stoat.paint_generation;
    h.type_keys("enter");
    assert_eq!(
        [moved, previewed, h.stoat.paint_generation],
        [before; 3],
        "a motion, a previewed query, and the submit paint from the display map",
    );
}

#[test]
fn no_match_leaves_cursor_unchanged() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def\n");
    let before = h.primary_head_offset();
    h.type_keys("/");
    h.type_text("zzz");
    h.type_keys("enter");
    assert_eq!(h.primary_head_offset(), before);
    assert_eq!(
        h.stoat
            .active_workspace()
            .last_search
            .as_ref()
            .map(|s| s.query.as_str()),
        Some("zzz"),
    );
}

#[test]
fn empty_submit_does_not_store_last_search() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc\n");
    let before = h.primary_head_offset();
    h.type_keys("/");
    h.type_keys("enter");
    assert_eq!(h.primary_head_offset(), before);
    assert!(h.stoat.active_workspace().last_search.is_none());
    assert_eq!(h.stoat.focused_mode(), "normal");
}

/// A pattern a state file restored carries no compiled regex, so the first
/// repeat compiles it and keeps the result.
#[test]
fn a_restored_pattern_compiles_on_its_first_repeat() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "foo bar foo\n");
    h.stoat.active_workspace_mut().last_search = Some(LastSearch::uncompiled(
        "foo".into(),
        SearchDirection::Forward,
    ));

    stoat::action_handlers::dispatch(&mut h.stoat, &action::SearchNext);

    let compiled = h
        .stoat
        .active_workspace()
        .last_search
        .as_ref()
        .is_some_and(|last| last.regex.is_some());
    assert_eq!(
        (h.selection_spans(), compiled),
        (vec![(8, 11, false)], true),
        "the first repeat lands on the next foo and keeps the compiled pattern",
    );
}

#[test]
fn escape_cancels_without_jump() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc\n");
    let before = h.primary_head_offset();
    h.type_keys("/");
    h.type_text("abc");
    h.type_keys("escape");
    assert_eq!(h.primary_head_offset(), before);
    assert!(h.stoat.active_workspace().last_search.is_none());
    assert_eq!(h.stoat.focused_mode(), "normal");
}

/// The pane editor's selection ranges, as `(start, end)` byte offsets.
///
/// [`cursor_offset`] and `TestHarness::selection_spans` both read the
/// *focused* editor, which is no use here. While the prompt is open that is
/// the prompt's own input view, not the pane the preview moves.
fn pane_spans(h: &mut TestHarness) -> Vec<(usize, usize)> {
    let editor =
        stoat::action_handlers::search::pane_editor(&mut h.stoat).expect("pane holds an editor");
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    editor
        .selections
        .all_anchors()
        .iter()
        .map(|sel| {
            (
                buf_snap.resolve_anchor(&sel.start),
                buf_snap.resolve_anchor(&sel.end),
            )
        })
        .collect()
}

fn pane_scroll_row(h: &mut TestHarness) -> u32 {
    stoat::action_handlers::search::pane_editor(&mut h.stoat)
        .expect("pane holds an editor")
        .scroll_row
}

/// The pane editor's view, as `(scroll_row, scroll_offset, scroll_glide)`.
fn pane_view(h: &mut TestHarness) -> (u32, f32, ScrollGlide) {
    let editor =
        stoat::action_handlers::search::pane_editor(&mut h.stoat).expect("pane holds an editor");
    (editor.scroll_row, editor.scroll_offset, editor.scroll_glide)
}

/// Finish the pane editor's glide the way the run loop's animation does,
/// and return the view it rests at.
fn finish_glide(h: &mut TestHarness) -> (u32, f32, ScrollGlide) {
    let editor =
        stoat::action_handlers::search::pane_editor(&mut h.stoat).expect("pane holds an editor");
    editor.scroll_offset = editor.scroll_row as f32;
    editor.scroll_glide = ScrollGlide::None;
    pane_view(h)
}

/// A hundred `line N` rows, with each of `rows` holding its own text.
fn lines_with(rows: &[(u32, &str)]) -> String {
    (0..100)
        .map(|row| match rows.iter().find(|(at, _)| *at == row) {
            Some((_, text)) => format!("{text}\n"),
            None => format!("line {row}\n"),
        })
        .collect()
}

/// Type into the open prompt and run the preview a frame runs.
///
/// The tests drive the sync directly rather than through a paint, the way
/// the file-finder preview tests do, so what a keystroke previews is
/// asserted without a render in the middle.
fn preview(h: &mut TestHarness, text: &str) {
    h.type_text(text);
    stoat::action_handlers::search::sync_search_preview(&mut h.stoat);
}

/// The prompt's text, for asserting what a recall wrote into it.
fn prompt_text(h: &TestHarness) -> String {
    let ws = h.stoat.active_workspace();
    h.stoat
        .search_input
        .as_ref()
        .expect("the prompt is open")
        .input
        .text(ws)
}

/// Submit `query` through the `/` prompt, so it lands in the history.
fn submit(h: &mut TestHarness, query: &str) {
    h.type_keys("/");
    h.type_text(query);
    h.type_keys("enter");
}

/// Alt-Up walks back through submitted patterns, newest first, and
/// Alt-Down walks toward the newest again.
#[test]
fn alt_up_and_alt_down_walk_the_submitted_patterns() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def ghi\n");
    submit(&mut h, "abc");
    submit(&mut h, "def");

    h.type_keys("/");
    h.type_keys("alt-up");
    assert_eq!(
        prompt_text(&h),
        "def",
        "the newest pattern comes back first"
    );
    h.type_keys("alt-up");
    assert_eq!(prompt_text(&h), "abc", "and the one before it next");
    h.type_keys("alt-down");
    assert_eq!(prompt_text(&h), "def", "Alt-Down walks toward the newest");
}

/// A recalled pattern reaches the preview the way a typed one does, so the
/// editor sits on its match before Enter.
#[test]
fn a_recalled_pattern_drives_the_preview() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc\n");
    submit(&mut h, "def");

    h.type_keys("/");
    h.type_keys("alt-up");
    stoat::action_handlers::search::sync_search_preview(&mut h.stoat);

    assert_eq!(prompt_text(&h), "def", "the recall filled the prompt");
    assert_eq!(
        pane_spans(&mut h),
        [(4, 7)],
        "and the preview sits on the recalled pattern's match"
    );
}

/// One list serves both directions, so a pattern typed forward comes back
/// in the reverse prompt.
#[test]
fn the_reverse_prompt_recalls_what_the_forward_one_recorded() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def ghi\n");
    submit(&mut h, "abc");

    h.type_keys("g ?");
    h.type_keys("alt-up");
    assert_eq!(prompt_text(&h), "abc", "the pattern is shared across both");
    assert_eq!(
        h.stoat.search_input.as_ref().expect("open").direction,
        SearchDirection::Reverse,
        "and the prompt still runs backward"
    );
}

/// The needle filters the walk, so typing narrows what Alt-Up reaches.
#[test]
fn the_typed_text_is_the_needle_the_walk_filters_on() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def ghi\n");
    submit(&mut h, "abc");
    submit(&mut h, "def");

    h.type_keys("/");
    h.type_text("ab");
    stoat::action_handlers::search::sync_search_preview(&mut h.stoat);
    h.type_keys("alt-up");

    assert_eq!(
        prompt_text(&h),
        "abc",
        "the needle skips the newer pattern it does not match"
    );
}

/// A cancelled prompt records nothing, so an abandoned pattern never
/// crowds out the ones the user actually ran.
#[test]
fn a_cancelled_prompt_records_no_pattern() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def\n");
    submit(&mut h, "abc");

    h.type_keys("/");
    h.type_text("def");
    h.type_keys("escape");

    assert_eq!(
        h.stoat.active_workspace().search_history.entries(),
        ["abc"],
        "only the submitted pattern is in the list"
    );
}
/// The editor sits on the match before Enter, which is the whole point of
/// the preview. The user judges the query by what they see.
#[test]
fn typing_a_query_previews_the_first_match() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc\n");
    h.type_keys("/");

    preview(&mut h, "def");
    assert_eq!(
        pane_spans(&mut h),
        [(4, 7)],
        "the preview sits on the match"
    );
    assert!(
        h.stoat.active_workspace().last_search.is_none(),
        "nothing is stored yet"
    );
}

/// Every preview recomputes from the origin, never from where the previous
/// one landed.
///
/// Chained previews walk the cursor forward one match per keystroke. A
/// query typed left to right then lands somewhere different from the same
/// query pasted whole, and backspace has nothing to walk back to.
#[test]
fn each_keystroke_previews_from_the_origin_not_the_last_preview() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "aa ab aa ab\n");
    h.type_keys("/");

    preview(&mut h, "a");
    assert_eq!(
        pane_spans(&mut h),
        [(1, 2)],
        "the first `a` after the cursor"
    );

    preview(&mut h, "b");
    assert_eq!(
        pane_spans(&mut h),
        [(3, 5)],
        "`ab` is found from the origin, not from the previous landing",
    );

    h.type_keys("backspace");
    stoat::action_handlers::search::sync_search_preview(&mut h.stoat);
    assert_eq!(
        pane_spans(&mut h),
        [(1, 2)],
        "and backspace walks the preview back to what `a` alone previews",
    );
}

/// A pattern mid-typing is routinely not yet valid, so it restores rather
/// than erroring. A report instead flashes a message on the way to every
/// bracketed pattern.
#[test]
fn a_partial_pattern_restores_the_origin_without_a_message() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc\n");
    let origin = pane_spans(&mut h);
    h.type_keys("/");

    preview(&mut h, "fo[");
    assert_eq!(pane_spans(&mut h), origin, "an uncompilable query restores");
    assert!(
        h.stoat.pending_message.is_none(),
        "and the preview stays silent",
    );
}

/// Emptying the prompt is the user backing out of the query, so the editor
/// goes back to where the search started rather than holding the last match
/// that happened to compile.
#[test]
fn deleting_the_query_restores_the_origin() {
    let mut h = TestHarness::with_size(20, 6);
    seed(&mut h, "one\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\ntarget\n");
    let origin = pane_spans(&mut h);
    h.type_keys("/");

    preview(&mut h, "target");
    assert_ne!(
        pane_spans(&mut h),
        origin,
        "the preview moved off the origin"
    );
    let previewed_row = pane_scroll_row(&mut h);

    for _ in 0.."target".len() {
        h.type_keys("backspace");
    }
    stoat::action_handlers::search::sync_search_preview(&mut h.stoat);

    assert_eq!(pane_spans(&mut h), origin, "the selection came back");
    assert_ne!(previewed_row, 0, "the preview had scrolled away");
    assert_eq!(pane_scroll_row(&mut h), 0, "and the view came back too");
}

/// A keystroke that keeps its match leaves the view still, rather than
/// gliding in again from where the prompt opened.
#[test]
fn a_keystroke_that_keeps_its_match_leaves_the_view_still() {
    let mut h = TestHarness::with_size(40, 12);
    seed(&mut h, &lines_with(&[(80, "needle")]));
    h.type_keys("/");

    preview(&mut h, "need");
    let landed = finish_glide(&mut h);
    preview(&mut h, "le");
    assert_eq!((landed.0 > 0, pane_view(&mut h)), (true, landed));
}

/// A keystroke that moves its match glides the view from the last landing,
/// not from the origin row 0.
#[test]
fn a_keystroke_that_moves_its_match_glides_from_the_last_landing() {
    let mut h = TestHarness::with_size(40, 12);
    seed(
        &mut h,
        &lines_with(&[(40, "needle-one"), (80, "needle-two")]),
    );
    h.type_keys("/");

    preview(&mut h, "needle");
    let (first, ..) = finish_glide(&mut h);
    preview(&mut h, "-t");
    let (row, offset, glide) = pane_view(&mut h);
    assert_eq!(
        (first > 0, row > first, offset, glide),
        (true, true, first as f32, ScrollGlide::Page),
    );
}

/// A match off the view lands on the middle row, rather than on the edge
/// the view moved toward.
#[test]
fn a_preview_lands_a_far_match_centered() {
    let mut h = TestHarness::with_size(40, 12);
    seed(&mut h, &lines_with(&[(80, "needle")]));
    h.type_keys("/");

    preview(&mut h, "needle");
    let editor =
        stoat::action_handlers::search::pane_editor(&mut h.stoat).expect("pane holds an editor");
    let viewport = editor.viewport_rows.expect("a painted view");
    assert_eq!(editor.scroll_row, 80 - (viewport - 1) / 2);
}

/// Enter keeps the view where the preview left it, rather than gliding in
/// once more from where the prompt opened.
#[test]
fn enter_keeps_the_view_where_the_preview_landed() {
    let mut h = TestHarness::with_size(40, 12);
    seed(&mut h, &lines_with(&[(80, "needle")]));
    h.type_keys("/");

    preview(&mut h, "needle");
    let landed = finish_glide(&mut h);
    h.type_keys("enter");
    assert_eq!((landed.0 > 0, pane_view(&mut h)), (true, landed));
}

/// Escape abandons the search, so it undoes the preview as well as closing
/// the prompt.
#[test]
fn escape_after_a_preview_restores_the_origin() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc\n");
    let origin = pane_spans(&mut h);
    h.type_keys("/");

    preview(&mut h, "def");
    assert_ne!(pane_spans(&mut h), origin, "the preview moved");

    h.type_keys("escape");
    assert_eq!(pane_spans(&mut h), origin, "escape puts it back");
    assert!(
        h.stoat.active_workspace().last_search.is_none(),
        "and stores no search"
    );
}

/// A trackpad scrolls by parts of a row, so a view can rest between two rows.
#[test]
fn escape_after_a_preview_restores_a_view_between_two_rows() {
    let mut h = TestHarness::with_size(40, 12);
    seed(&mut h, &lines_with(&[(80, "needle")]));
    let editor =
        stoat::action_handlers::search::pane_editor(&mut h.stoat).expect("pane holds an editor");
    editor_view::wheel_scroll_by(editor, 0.5);
    finish_glide(&mut h);

    let rest = |h: &mut TestHarness| {
        let editor = stoat::action_handlers::search::pane_editor(&mut h.stoat)
            .expect("pane holds an editor");
        (editor.scroll_row, editor.scroll_frac)
    };
    h.type_keys("/");
    preview(&mut h, "needle");
    let previewed = rest(&mut h);
    h.type_keys("escape");
    assert_eq!((previewed.0 > 1, rest(&mut h)), (true, (1, 0.5)));
}

/// Enter keeps the preview's landing, and `C-o` returns to where the search
/// started rather than to the preview.
#[test]
fn enter_keeps_the_preview_and_jumps_back_to_the_origin() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc\n");
    let origin = pane_spans(&mut h);
    h.type_keys("/");

    preview(&mut h, "def");
    h.type_keys("enter");
    assert_eq!(pane_spans(&mut h), [(4, 7)], "the landing survives submit");
    assert_eq!(
        h.stoat
            .active_workspace()
            .last_search
            .as_ref()
            .map(|last| last.query.as_str()),
        Some("def"),
        "and the query is stored for n / N",
    );

    stoat::action_handlers::dispatch(&mut h.stoat, &action::JumpBackward);
    assert_eq!(pane_spans(&mut h), origin, "C-o returns to the origin");
}

/// Enter on a query that matches nothing still records the origin, as the
/// Helix prompt pushes on every pattern that compiles, so a jump back after
/// moving on returns there.
#[test]
fn enter_with_no_match_still_records_the_origin() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc\n");
    h.type_keys("l l");
    let origin = pane_spans(&mut h);
    h.type_keys("/");

    preview(&mut h, "zzz");
    h.type_keys("enter");
    h.type_keys("l l");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::JumpBackward);
    assert_eq!(pane_spans(&mut h), origin, "C-o returns to the origin");
}

/// A query that fails to compile records nothing, as the Helix prompt skips
/// the push for a compile error.
#[test]
fn enter_with_an_invalid_query_records_nothing() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc\n");
    let before = h.jumplist_len();
    h.type_keys("/");

    preview(&mut h, "(");
    h.type_keys("enter");
    assert_eq!(h.jumplist_len(), before);
}

/// Each pane has a mode of its own. A match joins the selections where the pane
/// that the prompt goes on over is in select mode.
#[test]
fn a_prompt_that_goes_on_over_another_pane_searches_in_its_mode() {
    let found = [("v", "escape"), ("escape", "v")].map(|(there, opened_over)| {
        let mut h = TestHarness::with_size(120, 10);
        seed(&mut h, "one two\nthree\ntwo\n");
        stoat::action_handlers::dispatch(&mut h.stoat, &action::SplitRight);
        stoat::action_handlers::dispatch(&mut h.stoat, &action::FocusLeft);
        h.type_keys(there);
        stoat::action_handlers::dispatch(&mut h.stoat, &action::FocusRight);
        h.type_keys(opened_over);
        h.type_keys("/");
        h.type_text("two");
        h.snapshot();
        for kind in [MouseEventKind::Down, MouseEventKind::Up] {
            h.stoat.update(mouse_event(kind(MouseButton::Left), 10, 2));
        }
        h.type_keys("enter");
        h.selection_spans()
    });
    assert_eq!(
        found,
        [vec![(4, 7, false), (17, 18, false)], vec![(4, 7, false)]]
    );
}

/// An extend-mode preview holds origin-plus-one range however many
/// keystrokes it took to type the query. The recompute from the origin is
/// what bounds it. Chained previews add a range per keystroke instead.
#[test]
fn a_select_mode_preview_adds_one_range_per_query_not_per_keystroke() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc def abc\n");
    h.type_keys("v l l");
    let origin = pane_spans(&mut h);
    h.type_keys("/");

    preview(&mut h, "d");
    preview(&mut h, "e");
    preview(&mut h, "f");

    let spans = pane_spans(&mut h);
    assert_eq!(spans.len(), origin.len() + 1, "one range joined the set");
    assert_eq!(spans[0], origin[0], "the origin range is untouched");
    assert_eq!(spans[1], (4, 7), "and the match is the one that joined");
}

#[test]
fn search_next_without_prior_search_is_noop() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc\n");
    let before = h.primary_head_offset();
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SearchNext);
    assert_eq!(h.primary_head_offset(), before);
}

#[test]
fn regex_pattern_matches_first_occurrence() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc 123 def 456\n");
    h.type_keys("/");
    h.type_text("\\d+");
    h.type_keys("enter");
    assert_eq!(h.selection_spans(), vec![(4, 7, false)]);
}

#[test]
fn regex_anchors_match_only_at_line_start() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "xfoo\nfoo bar\n");
    h.type_keys("/");
    h.type_text("^foo");
    h.type_keys("enter");
    assert_eq!(h.selection_spans(), vec![(5, 8, false)]);
}

#[test]
fn invalid_regex_is_noop() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc\n");
    let before = h.primary_head_offset();
    h.type_keys("/");
    h.type_text("[unclosed");
    h.type_keys("enter");
    assert_eq!(h.primary_head_offset(), before);
}

/// A settled changes view over `a.txt` and then `b.txt`, whose one line
/// each holds `foo` and a word of its own.
fn stack() -> TestHarness {
    let mut h = TestHarness::with_size(100, 24);
    cover_with_stack(&mut h);
    h
}

fn cover_with_stack(h: &mut TestHarness) {
    h.stage_review_scenario(
        "/repo",
        &[("a.txt", "x\n", "foo one\n"), ("b.txt", "y\n", "foo two\n")],
    );
    h.cover_with_diff_changes(false);
    h.settle();
}

/// The focused excerpt's file and the byte range of its newest selection.
fn stack_place(h: &mut TestHarness) -> (String, usize, usize) {
    let rel_path = h
        .stoat
        .active_workspace()
        .focused_diff_changes()
        .and_then(DiffChangesState::focused_excerpt)
        .expect("a focused excerpt")
        .rel_path
        .clone();
    let (start, end) = excerpt_range(h, &rel_path);
    (rel_path, start, end)
}

/// The byte range of the newest selection in the excerpt of `rel_path`.
fn excerpt_range(h: &mut TestHarness, rel_path: &str) -> (usize, usize) {
    let ws = h.stoat.active_workspace_mut();
    let editor_id = ws
        .focused_diff_changes()
        .and_then(|state| {
            state
                .excerpts
                .iter()
                .find(|excerpt| excerpt.rel_path == rel_path)
        })
        .expect("an excerpt of the file")
        .editor_id;
    let editor = ws.editors.get_mut(editor_id).expect("an excerpt editor");
    let snapshot = editor.display_map.snapshot();
    let buffer = snapshot.buffer_snapshot();
    let newest = editor.selections.newest_anchor();
    (
        buffer.resolve_anchor(&newest.start),
        buffer.resolve_anchor(&newest.end),
    )
}

fn at(rel_path: &str, start: usize, end: usize) -> (String, usize, usize) {
    (rel_path.to_string(), start, end)
}

#[test]
fn a_search_goes_on_into_the_next_file() {
    let mut h = stack();
    submit(&mut h, "two");
    assert_eq!(stack_place(&mut h), at("b.txt", 4, 7));
}

/// `n` past the last match of the last file wraps to the first file, and
/// `N` from the first file wraps back to the last.
#[test]
fn a_repeat_wraps_from_the_last_file_to_the_first() {
    let mut h = stack();
    submit(&mut h, "foo");
    let submitted = stack_place(&mut h);

    h.type_keys("n");
    let forward = (stack_place(&mut h), h.stoat.pending_message.take());

    h.type_keys("N");
    let reverse = (stack_place(&mut h), h.stoat.pending_message.take());
    let wrapped = Some("Wrapped around the changes".to_string());
    assert_eq!(
        (submitted, forward, reverse),
        (
            at("b.txt", 0, 3),
            (at("a.txt", 0, 3), wrapped.clone()),
            (at("b.txt", 0, 3), wrapped),
        ),
    );
}

#[test]
fn a_preview_in_another_file_goes_back_on_escape() {
    let mut h = stack();
    let origin = (stack_place(&mut h), excerpt_range(&mut h, "b.txt"));
    h.type_keys("/");
    preview(&mut h, "two");
    let previewed = stack_place(&mut h);

    h.type_keys("escape");
    assert_eq!(
        (
            previewed,
            (stack_place(&mut h), excerpt_range(&mut h, "b.txt"))
        ),
        (at("b.txt", 4, 7), origin),
    );
}

#[test]
fn a_preview_that_moves_back_restores_the_file_it_left() {
    let mut h = stack();
    let origin = excerpt_range(&mut h, "b.txt");
    h.type_keys("/");
    preview(&mut h, "two");
    h.type_keys("backspace backspace backspace");
    preview(&mut h, "one");
    assert_eq!(
        (stack_place(&mut h), excerpt_range(&mut h, "b.txt")),
        (at("a.txt", 4, 7), origin),
    );
}

/// A select mode repeat wraps inside the focused file, because one
/// selection set holds the ranges of one buffer.
#[test]
fn a_select_mode_repeat_stays_in_its_file() {
    let mut h = stack();
    stoat::action_handlers::search::set_pattern(&mut h.stoat, "foo".into());
    h.type_keys("v n");
    assert_eq!(
        (stack_place(&mut h).0, h.stoat.pending_message.as_deref()),
        ("a.txt".to_string(), Some("Wrapped around document")),
    );
}

#[test]
fn a_jump_back_after_a_search_returns_to_the_first_file() {
    let mut h = stack();
    let origin = stack_place(&mut h);
    submit(&mut h, "two");
    let crossed = stack_place(&mut h);

    stoat::action_handlers::dispatch(&mut h.stoat, &action::JumpBackward);
    assert_eq!(
        (crossed, stack_place(&mut h), h.stoat.current_view()),
        (at("b.txt", 4, 7), origin, Some("diff_changes")),
    );
}

/// The held texts are those of the stack's files, so a stack search drops
/// the text of a file that an earlier search scanned.
#[test]
fn a_stack_search_holds_one_text_per_file() {
    let mut h = TestHarness::with_size(100, 24);
    seed(&mut h, "foo\n");
    submit(&mut h, "foo");
    cover_with_stack(&mut h);

    submit(&mut h, "two");
    let held: Vec<BufferId> = h
        .stoat
        .active_workspace()
        .search_text
        .iter()
        .map(|text| text.buffer)
        .collect();
    let files: Vec<BufferId> = h
        .stoat
        .active_workspace()
        .focused_diff_changes()
        .expect("a changes view")
        .excerpts
        .iter()
        .map(|excerpt| excerpt.buffer_id)
        .collect();
    assert_eq!(held, files);
}

/// A settled changes view, `height` rows tall, over two sixty-line files
/// changed on their forty-first line, so each excerpt folds the rows above
/// and below its hunk.
fn folded_stack(height: u16) -> TestHarness {
    let mut h = TestHarness::with_size(100, height);
    let base: String = (1..=60).map(|n| format!("{n}\n")).collect();
    let working = base.replace("\n41\n", "\nFORTY-ONE\n");
    h.stage_review_scenario(
        "/repo",
        &[("a.txt", &base, &working), ("b.txt", &base, &working)],
    );
    h.cover_with_diff_changes(false);
    h.settle();
    h
}

/// The buffer row that a paint shows at the focused excerpt's cursor, and
/// the stack's scroll.
fn shown(h: &mut TestHarness) -> (Option<u32>, usize) {
    h.render_composited();
    let ws = h.stoat.active_workspace_mut();
    let state = ws.focused_diff_changes().expect("a changes view");
    let scroll = state.scroll;
    let editor_id = state
        .focused_excerpt()
        .expect("a focused excerpt")
        .editor_id;
    let editor = ws.editors.get_mut(editor_id).expect("an excerpt editor");
    let row = editor_view::cursor_display_row(editor);
    let shown = editor
        .display_map
        .snapshot()
        .display_to_buffer(DisplayPoint::new(row, 0))
        .map(|point| point.row);
    (shown, scroll)
}

/// [`shown`] once the stack follows its cursor, as the key epilogue makes
/// it follow after a key that moves the cursor.
fn followed(h: &mut TestHarness) -> (Option<u32>, usize) {
    let scrolloff = h.stoat.settings.scrolloff.unwrap_or(3);
    diff_changes::follow_cursor(&mut h.stoat, scrolloff);
    shown(h)
}

/// A preview into a fold opens the fold, and the stack already stands
/// where a follow of the cursor puts it.
#[test]
fn a_preview_into_a_fold_shows_the_match() {
    let mut h = folded_stack(10);
    h.type_keys("/");
    preview(&mut h, "59");
    let previewed = shown(&mut h);
    assert_eq!(previewed, (Some(58), followed(&mut h).1));
}

/// A preview that lands in a file below the screen scrolls the stack to
/// where a follow of the cursor puts it, not only far enough to show the
/// cursor on the last row.
#[test]
fn a_preview_into_a_file_below_the_screen_scrolls_to_it() {
    let mut h = folded_stack(10);
    h.type_keys("/");
    preview(&mut h, "^1");
    let previewed = (stack_place(&mut h), shown(&mut h));
    assert_eq!(
        previewed,
        (at("b.txt", 0, 1), (Some(0), followed(&mut h).1))
    );
}

/// A query that stops naming a match scrolls the stack back to the
/// restored cursor in the frame of the keystroke.
#[test]
fn a_preview_that_stops_matching_shows_the_origin_again() {
    let mut h = folded_stack(10);
    let origin = shown(&mut h);
    h.type_keys("/");
    preview(&mut h, "59");
    preview(&mut h, "x");
    assert_eq!(shown(&mut h), origin);
}
