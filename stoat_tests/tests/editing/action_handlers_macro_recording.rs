use crossterm::event::{Event, KeyCode};
use stoat::{
    action_handlers::dispatch,
    app::focused_editor_mut,
    test_harness::{editor, keys},
    EventLoop,
};
use stoat_action as action;

fn primary_offset(h: &mut stoat::test_harness::TestHarness) -> usize {
    let editor = focused_editor_mut(&mut h.stoat).expect("editor");
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    let sel = editor.selections.newest_anchor();
    stoat_text::cursor_offset(
        buf_snap.rope(),
        buf_snap.resolve_anchor(&sel.tail()),
        buf_snap.resolve_anchor(&sel.head()),
    )
}

#[test]
fn record_then_replay_repeats_keys() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("hello world");
    dispatch(&mut h.stoat, &action::RecordMacro);
    h.type_keys("l l l");
    dispatch(&mut h.stoat, &action::RecordMacro);
    assert_eq!(primary_offset(&mut h), 3);

    dispatch(&mut h.stoat, &action::ReplayMacro);
    assert_eq!(h.stoat.pending_macro_replay, Some(1));
    h.stoat.update(Event::Key(keys::key(KeyCode::Char('@'))));
    assert_eq!(h.stoat.pending_macro_replay, None);
    assert_eq!(primary_offset(&mut h), 6);
}

/// A count in front of the replay repeats the whole macro, the way a count
/// in front of any other motion repeats it.
#[test]
fn replay_honors_a_count_prefix() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("hello world again");
    dispatch(&mut h.stoat, &action::RecordMacro);
    h.type_keys("l l");
    dispatch(&mut h.stoat, &action::RecordMacro);
    assert_eq!(primary_offset(&mut h), 2);

    h.type_keys("3");
    dispatch(&mut h.stoat, &action::ReplayMacro);
    h.stoat.update(Event::Key(keys::key(KeyCode::Char('@'))));
    assert_eq!(
        primary_offset(&mut h),
        8,
        "three replays of a two-column macro advance six columns",
    );
}

/// The count has to be captured when the chord arms, since the dispatch
/// that armed it clears the pending count before the register char lands.
#[test]
fn replay_count_survives_the_register_chord() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("hello world again");
    dispatch(&mut h.stoat, &action::RecordMacro);
    h.type_keys("l");
    dispatch(&mut h.stoat, &action::RecordMacro);

    h.type_keys("4");
    dispatch(&mut h.stoat, &action::ReplayMacro);
    assert_eq!(
        h.stoat.pending_count, None,
        "the arming dispatch consumed the count, so only the chord still holds it",
    );

    h.stoat.update(Event::Key(keys::key(KeyCode::Char('@'))));
    assert_eq!(primary_offset(&mut h), 5, "one from the record, four more");
}

#[test]
fn replay_with_unset_register_is_noop() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("hello");
    let before = primary_offset(&mut h);
    dispatch(&mut h.stoat, &action::ReplayMacro);
    h.stoat.update(Event::Key(keys::key(KeyCode::Char('a'))));
    assert_eq!(h.stoat.pending_macro_replay, None);
    assert_eq!(primary_offset(&mut h), before);
}

#[test]
fn recording_into_named_register_via_select_register() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("hello");
    dispatch(&mut h.stoat, &action::SelectRegister);
    h.stoat.update(Event::Key(keys::key(KeyCode::Char('a'))));
    dispatch(&mut h.stoat, &action::RecordMacro);
    h.type_keys("l l");
    dispatch(&mut h.stoat, &action::RecordMacro);
    assert_eq!(primary_offset(&mut h), 2);
    // Replay from a should advance again by 2.
    dispatch(&mut h.stoat, &action::ReplayMacro);
    h.stoat.update(Event::Key(keys::key(KeyCode::Char('a'))));
    assert_eq!(primary_offset(&mut h), 4);
}

#[test]
fn non_char_key_during_replay_chord_clears_arm() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("hello");
    dispatch(&mut h.stoat, &action::ReplayMacro);
    assert_eq!(h.stoat.pending_macro_replay, Some(1));
    h.stoat.update(Event::Key(keys::key(KeyCode::Esc)));
    assert_eq!(h.stoat.pending_macro_replay, None);
}

/// A macro in register `a` that moves two columns, left stored and not
/// replayed. The register selection is consumed by the recording, so a
/// later recording goes to the default macro register.
fn record_two_column_macro_in_a(h: &mut stoat::test_harness::TestHarness) {
    h.type_keys("\" a");
    h.type_keys("Q");
    h.type_keys("l l");
    h.type_keys("Q");
}

#[test]
fn recording_a_replay_stores_the_register_not_its_body() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("hello world");
    record_two_column_macro_in_a(&mut h);

    h.type_keys("Q");
    h.type_keys("q a");
    h.type_keys("Q");

    assert_eq!(
        stored_macro(&mut h, '@'),
        Some("q a".to_string()),
        "the replay was recorded as the inner macro's body"
    );
}

/// The Ctrl-C that closes a prompt is part of what the recording replays.
/// Without it, a replay types the keys after it into the prompt it opened.
#[test]
fn a_macro_records_the_ctrl_c_that_closes_a_prompt() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("ab\ncd\nef\n");
    h.type_keys("Q / x ctrl-c j Q");
    assert_eq!(stored_macro(&mut h, '@'), Some("/ x ctrl-c j".to_string()));

    h.type_keys("q @");
    assert_eq!(
        (
            h.stoat.search_input.is_none(),
            editor::focused_head_row(&mut h.stoat)
        ),
        (true, 2),
        "the replay closes the prompt it opened and moves down a row"
    );
}

/// The key that cancels a replay chord is part of what the recording
/// replays. Without it, the replay names a register with the next key.
#[test]
fn a_macro_records_the_key_that_cancels_a_replay_chord() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("hello world");
    h.type_keys("Q q escape l Q");
    assert_eq!(stored_macro(&mut h, '@'), Some("q escape l".to_string()));

    h.type_keys("q @");
    assert_eq!(
        primary_offset(&mut h),
        2,
        "the replay cancels its chord and moves right"
    );
}

#[test]
fn replaying_a_recorded_replay_runs_the_inner_macro() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("hello world");
    record_two_column_macro_in_a(&mut h);

    h.type_keys("Q");
    h.type_keys("q a");
    h.type_keys("Q");
    let after_recording = primary_offset(&mut h);

    h.type_keys("q @");
    assert_eq!(
        primary_offset(&mut h) - after_recording,
        2,
        "the outer macro moved by its first recorded key, not the inner macro"
    );
}

#[test]
fn a_macro_replaying_itself_terminates() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("hello world");

    h.type_keys("\" a");
    h.type_keys("Q");
    h.type_keys("q a");
    h.type_keys("Q");

    h.type_keys("q a");
    assert_eq!(primary_offset(&mut h), 0, "the macro moves nothing");
}

#[test]
fn q_toggle_is_not_captured_in_macro() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("hello");
    dispatch(&mut h.stoat, &action::RecordMacro);
    h.type_keys("l");
    dispatch(&mut h.stoat, &action::RecordMacro);
    assert_eq!(
        stored_macro(&mut h, '@'),
        Some("l".to_string()),
        "the macro is the one MoveRight, not the RecordMacro dispatches around it",
    );
}

/// Recording is modal state with no other sign of itself, so both edges
/// name the register they use.
#[test]
fn recording_sets_a_status() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("hello");

    h.type_keys("Q");
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("recording to register @"),
    );

    h.type_keys("l");
    h.type_keys("Q");
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("recorded to register @"),
    );
}

/// Each way a replay declines names the register and the reason, so the
/// keypress that did nothing does not look like a dropped key.
#[test]
fn a_replay_that_does_nothing_says_why() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("hello");

    h.type_keys("q z");
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("register z is empty"),
        "an empty register",
    );

    h.stoat.registers.write(
        stoat::register::Register::Named('c'),
        vec!["not keys at all".to_string()],
    );
    h.type_keys("q c");
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("register c does not hold keys"),
        "a register holding something else",
    );
}

/// A macro that names itself is refused, and saying so is what separates a
/// guarded recursion from a keypress that vanished.
#[test]
fn a_re_entrant_replay_says_why() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("hello world");
    h.stoat.registers.write(
        stoat::register::Register::Named('r'),
        vec!["q r".to_string()],
    );

    h.type_keys("q r");
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("register r is already replaying"),
    );
}

/// The text register `name` holds, which for a macro register is the
/// recorded key sequence.
fn stored_macro(h: &mut stoat::test_harness::TestHarness, name: char) -> Option<String> {
    let register = stoat::action_handlers::yank::register_for_char(name);
    stoat::action_handlers::yank::read_register_fragments(&mut h.stoat, register)
        .map(|fragments| fragments.join("\n"))
}

/// A macro is a register value, so it reads back as text to see, paste,
/// and edit.
#[test]
fn a_recorded_macro_is_readable_as_register_text() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("hello world");
    h.type_keys("Q");
    h.type_keys("l l escape");
    h.type_keys("Q");

    assert_eq!(
        stored_macro(&mut h, '@'),
        Some("l l escape".to_string()),
        "the keys are spelled the way config.stcfg binds them",
    );
}

/// Nothing distinguishes a macro register from any other, so text written
/// by hand replays exactly as a recorded one does.
#[test]
fn a_hand_written_register_replays() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("hello world");
    h.stoat.registers.write(
        stoat::register::Register::Named('b'),
        vec!["l l l".to_string()],
    );

    h.type_keys("q b");
    assert_eq!(
        primary_offset(&mut h),
        3,
        "three keys nobody recorded still replay",
    );
}

/// Recording defaults to `@` rather than the unnamed register, so a yank
/// between recording and replaying leaves the macro alone.
#[test]
fn a_yank_does_not_clobber_the_default_macro_register() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("hello world");
    h.type_keys("Q");
    h.type_keys("l l");
    h.type_keys("Q");

    h.type_keys("v l l");
    h.type_keys("y");
    h.type_keys("escape");
    let before = primary_offset(&mut h);

    h.type_keys("q @");
    assert_eq!(
        primary_offset(&mut h) - before,
        2,
        "the yank landed in the unnamed register, not over the macro",
    );
}
