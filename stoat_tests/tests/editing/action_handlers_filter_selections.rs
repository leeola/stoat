use crossterm::event::{Event, KeyCode, MouseButton, MouseEventKind};
use stoat::{
    EventLoop,
    action_handlers::dispatch,
    app::UpdateEffect,
    test_fixture::mouse_event,
    test_harness::{TestHarness, editor, keys},
};
use stoat_action as action;

fn select_two_ranges(h: &mut TestHarness, a: (usize, usize), b: (usize, usize)) {
    select_ranges(h, &[a, b]);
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

#[test]
fn keep_filters_to_matching_selections() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc 123 def");
    select_two_ranges(&mut h, (0, 3), (4, 7));
    dispatch(&mut h.stoat, &action::KeepSelections);
    h.type_text("\\d+");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    let spans = editor::selection_spans(&mut h.stoat);
    assert_eq!(spans, vec![(4, 7, false)]);
}

/// Enter records the selections the prompt opened over, so a jump back
/// returns to them, as Helix's regex prompt does.
#[test]
fn keep_submit_records_the_origin_on_the_jumplist() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc 123 def");
    select_two_ranges(&mut h, (0, 3), (4, 7));
    dispatch(&mut h.stoat, &action::KeepSelections);
    h.type_text("\\d+");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));

    dispatch(&mut h.stoat, &action::JumpBackward);
    assert_eq!(
        editor::selection_spans(&mut h.stoat),
        vec![(0, 3, false), (4, 7, false)],
    );
}

/// A keep that leaves nothing still records the origin, since the push
/// rides on the pattern compiling rather than on a match.
#[test]
fn keep_with_no_match_still_records_the_origin() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc 123 def");
    select_two_ranges(&mut h, (0, 3), (4, 7));
    let before = h.jumplist_len();
    dispatch(&mut h.stoat, &action::KeepSelections);
    h.type_text("zzz");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    assert_eq!(h.jumplist_len(), before + 1);
}

/// A filter answers in document order, so the primary goes to the first
/// survivor rather than to whichever one the user made last.
///
/// The survivors keep the ids they arrived with, and the highest of those
/// is the primary, so a filter that drops nothing leaves it on the last
/// range. The front of the answer is where the user reads from next.
#[test]
fn keep_hands_the_primary_to_the_first_survivor() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("aaa bbb ccc");
    select_ranges(&mut h, &[(0, 3), (4, 7), (8, 11)]);
    dispatch(&mut h.stoat, &action::KeepSelections);
    h.type_text("\\w+");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));

    dispatch(&mut h.stoat, &action::KeepPrimarySelection);
    assert_eq!(
        editor::selection_spans(&mut h.stoat),
        vec![(0, 3, false)],
        "the first survivor is the primary",
    );
}

#[test]
fn remove_filters_to_non_matching_selections() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc 123 def");
    select_two_ranges(&mut h, (0, 3), (4, 7));
    dispatch(&mut h.stoat, &action::RemoveSelections);
    h.type_text("\\d+");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    let spans = editor::selection_spans(&mut h.stoat);
    assert_eq!(spans, vec![(0, 3, false)]);
}

/// An anchor is answered against the buffer, so where a selection sits
/// decides it, even for two selections holding the same text.
///
/// Matching each as a detached string makes every selection start count as
/// a line start, which keeps both and leaves the anchor saying nothing.
#[test]
fn an_anchor_keeps_only_the_selection_at_a_line_start() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("foo\nbar foo\n");
    select_two_ranges(&mut h, (0, 3), (8, 11));
    dispatch(&mut h.stoat, &action::KeepSelections);
    h.type_text("^foo");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    assert_eq!(editor::selection_spans(&mut h.stoat), vec![(0, 3, false)]);
}

/// A filter that keeps nothing is refused, and says so.
///
/// The set has to hold at least one selection, so the refusal is the only
/// option. Without the message it looks the same as a filter that dropped
/// nothing because every selection already matched.
#[test]
fn keep_with_no_matches_leaves_selections_unchanged() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc 123 def");
    select_two_ranges(&mut h, (0, 3), (8, 11));
    dispatch(&mut h.stoat, &action::KeepSelections);
    h.type_text("\\d+");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    let spans = editor::selection_spans(&mut h.stoat);
    assert_eq!(spans, vec![(0, 3, false), (8, 11, false)]);
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("no selections remaining"),
    );
}

#[test]
fn remove_with_all_matches_leaves_selections_unchanged() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("123 456");
    select_two_ranges(&mut h, (0, 3), (4, 7));
    dispatch(&mut h.stoat, &action::RemoveSelections);
    h.type_text("\\d+");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    let spans = editor::selection_spans(&mut h.stoat);
    assert_eq!(spans, vec![(0, 3, false), (4, 7, false)]);
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("no selections remaining"),
    );
}

#[test]
fn invalid_regex_is_noop() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc 123 def");
    select_two_ranges(&mut h, (0, 3), (4, 7));
    dispatch(&mut h.stoat, &action::KeepSelections);
    h.type_text("[unclosed");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    let spans = editor::selection_spans(&mut h.stoat);
    assert_eq!(spans, vec![(0, 3, false), (4, 7, false)]);
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("invalid regex: [unclosed"),
        "the pattern that failed is quoted back",
    );
}

#[test]
fn empty_submit_keeps_selections() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc 123 def");
    select_two_ranges(&mut h, (0, 3), (4, 7));
    dispatch(&mut h.stoat, &action::KeepSelections);
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    let spans = editor::selection_spans(&mut h.stoat);
    assert_eq!(spans, vec![(0, 3, false), (4, 7, false)]);
    assert!(h.stoat.filter_selections_input.is_none());
}

#[test]
fn escape_cancels_input() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc 123 def");
    select_two_ranges(&mut h, (0, 3), (4, 7));
    dispatch(&mut h.stoat, &action::KeepSelections);
    h.stoat.update(Event::Key(keys::key(KeyCode::Esc)));
    let spans = editor::selection_spans(&mut h.stoat);
    assert_eq!(spans, vec![(0, 3, false), (4, 7, false)]);
    assert!(h.stoat.filter_selections_input.is_none());
    assert_eq!(h.stoat.focused_mode(), "normal");
}

/// A press under the prompt puts the cursor there. The filter still runs over the
/// selections that the prompt opened over, and Escape gives them back.
#[test]
fn a_press_under_the_prompt_leaves_the_selections_to_filter() {
    let left = ["enter", "escape"].map(|end| {
        let mut h = TestHarness::default();
        h.seed_focused_buffer("abc 123 def\nx\n");
        select_two_ranges(&mut h, (0, 3), (4, 7));
        h.type_keys("Alt-k");
        h.type_text("\\d+");
        press_line_end(&mut h, 1);
        let pressed = editor::selection_spans(&mut h.stoat);
        h.type_keys(end);
        (pressed, editor::selection_spans(&mut h.stoat))
    });
    let spans = [vec![(4, 7, false)], vec![(0, 3, false), (4, 7, false)]];
    assert_eq!(left, spans.map(|left| (vec![(13, 14, false)], left)));
}

/// A press into another pane gives the prompt the selection there to filter, and
/// a jump back returns to that one.
#[test]
fn a_filter_over_another_pane_records_the_place_there() {
    let mut h = TestHarness::with_size(120, 10);
    h.seed_focused_buffer("abc 123 def\nx\n");
    dispatch(&mut h.stoat, &action::SplitRight);
    select_two_ranges(&mut h, (0, 3), (4, 7));
    h.type_keys("Alt-k");
    h.type_text("\\s");
    press_line_end(&mut h, 1);
    h.type_keys("enter");
    let kept = editor::selection_spans(&mut h.stoat);

    h.type_keys("k ctrl-o");
    let back = editor::selection_spans(&mut h.stoat);
    assert_eq!([kept, back], [(); 2].map(|()| vec![(13, 14, false)]));
}

/// Press past the end of the line on `row`, in the pane at the left edge.
fn press_line_end(h: &mut TestHarness, row: u16) {
    h.snapshot();
    for kind in [MouseEventKind::Down, MouseEventKind::Up] {
        h.stoat
            .update(mouse_event(kind(MouseButton::Left), 30, row));
    }
}

/// Alt-k reaches the keep filter and Alt-K the remove filter.
///
/// A shifted key extends in this scheme, which took K away from the keep
/// filter and left it with no key at all. The two share one modal, so the
/// pin filters with each and checks which selection survived rather than
/// just that a modal opened.
#[test]
fn alt_k_keeps_and_alt_shift_k_removes() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc 123 def");
    select_two_ranges(&mut h, (0, 3), (4, 7));
    h.type_keys("Alt-k");
    h.type_text("\\d+");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    assert_eq!(editor::selection_spans(&mut h.stoat), vec![(4, 7, false)]);

    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc 123 def");
    select_two_ranges(&mut h, (0, 3), (4, 7));
    h.type_keys("Alt-K");
    h.type_text("\\d+");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    assert_eq!(editor::selection_spans(&mut h.stoat), vec![(0, 3, false)]);
}

#[test]
fn open_creates_input_modal_in_prompt_mode() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc");
    assert_eq!(
        dispatch(&mut h.stoat, &action::KeepSelections),
        UpdateEffect::Redraw
    );
    assert!(h.stoat.filter_selections_input.is_some());
    assert_eq!(h.stoat.focused_mode(), "insert");
}
