use stoat::{action_handlers, app, test_harness::TestHarness};
use stoat_text::BufferId;

fn focused_buffer(h: &mut TestHarness) -> BufferId {
    app::focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .buffer_id
}

fn selection_count(h: &mut TestHarness) -> usize {
    app::focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .selections
        .all_anchors()
        .len()
}

/// A 200-line `a.rs` in a 12-row window with the cursor on row 150 and the
/// view still at the top.
///
/// The cursor sits off the painted rows, so a jump taken there records no
/// screen row and a walk back to it centers.
fn far_cursor_in_a(h: &mut TestHarness) {
    let body: String = (0..200).map(|i| format!("line {i:03}\n")).collect();
    let a = h.write_file("a.rs", &body);
    h.open_file(&a);
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    action_handlers::movement::set_cursor_row(editor, 150);
    // set_cursor_row scrolls to the cursor, which would give the jump a row.
    editor.scroll_row = 0;
}

/// The focused view's top row, and the top row that centers row 150 in it.
fn top_and_center(h: &mut TestHarness) -> (u32, u32) {
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let viewport = editor.viewport_rows.expect("a painted view");
    (editor.scroll_row, 150 - (viewport - 1) / 2)
}

#[test]
fn a_walk_back_in_one_buffer_lands_the_entry_centered() {
    let mut h = TestHarness::with_size(40, 12);
    far_cursor_in_a(&mut h);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SaveSelection);
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    action_handlers::movement::set_cursor_row(editor, 0);

    action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpBackward);
    let (top, center) = top_and_center(&mut h);
    assert_eq!(top, center);
}

/// The entry's buffer comes back in an editor the pane shows again, so the
/// center lands at the paint that measures its rows.
#[test]
fn a_walk_back_into_another_buffer_lands_the_entry_centered_at_the_paint() {
    let mut h = TestHarness::with_size(40, 12);
    far_cursor_in_a(&mut h);
    let b = h.write_file("b.rs", "b\n");
    h.open_file(&b);

    action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpBackward);
    h.snapshot();
    let (top, center) = top_and_center(&mut h);
    assert_eq!(top, center);
}

#[test]
fn jump_backward_and_forward_cross_buffers() {
    let mut h = TestHarness::with_size(40, 6);
    let a = h.write_file("a.rs", "aaaa\nbbbb\n");
    let b = h.write_file("b.rs", "xxxx\nyyyy\n");

    h.open_file(&a);
    h.type_keys("l");
    let a_buffer = focused_buffer(&mut h);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SaveSelection);

    h.open_file(&b);
    let b_buffer = focused_buffer(&mut h);
    h.type_keys("l");

    action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpBackward);
    assert_eq!(focused_buffer(&mut h), a_buffer, "backward re-shows a.rs");
    assert_eq!(
        h.primary_head_offset(),
        1,
        "restores the saved offset in a.rs"
    );

    action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpForward);
    assert_eq!(focused_buffer(&mut h), b_buffer, "forward returns to b.rs");
    assert_eq!(
        h.primary_head_offset(),
        1,
        "returns to the recorded b.rs tip"
    );
}

#[test]
fn a_split_inherits_the_jumplist_of_its_origin() {
    let mut h = TestHarness::with_size(40, 6);
    let a = h.write_file("a.rs", "aaaa\n");
    let b = h.write_file("b.rs", "xxxx\n");
    h.open_file(&a);
    let a_buffer = focused_buffer(&mut h);
    h.open_file(&b);

    action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpBackward);
    assert_eq!(
        focused_buffer(&mut h),
        a_buffer,
        "the new pane jumps back to a.rs, as its origin does",
    );
}

#[test]
fn jump_restores_the_full_selection_set() {
    let mut h = TestHarness::with_size(40, 6);
    let path = h.write_file("s.rs", "aaaa\nbbbb\ncccc\n");
    h.open_file(&path);

    action_handlers::dispatch(&mut h.stoat, &stoat_action::SaveSelection);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::AddSelectionBelow);
    assert_eq!(selection_count(&mut h), 2, "precondition: two selections");

    action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpBackward);
    assert_eq!(
        selection_count(&mut h),
        1,
        "backward restored the one-selection entry"
    );

    action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpForward);
    assert_eq!(
        selection_count(&mut h),
        2,
        "forward restored the two-selection set"
    );
}

fn jumplist_len(h: &mut TestHarness) -> usize {
    action_handlers::focused_pane_jumplist(&mut h.stoat)
        .map(|jumplist| jumplist.entries().len())
        .unwrap_or(0)
}

#[test]
fn opening_a_file_records_the_origin() {
    let mut h = TestHarness::with_size(40, 6);
    let a = h.write_file("a.rs", "aaaa\nbbbb\n");
    let b = h.write_file("b.rs", "xxxx\nyyyy\n");
    h.open_file(&a);
    h.type_keys("l");
    let a_buffer = focused_buffer(&mut h);

    // Opening b.rs records the a.rs origin with no explicit save.
    h.open_file(&b);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpBackward);
    assert_eq!(focused_buffer(&mut h), a_buffer, "backward returns to a.rs");
    assert_eq!(h.primary_head_offset(), 1, "at the recorded a.rs offset");
}

#[test]
fn goto_last_line_records_the_origin() {
    let mut h = TestHarness::with_size(40, 8);
    let path = h.write_file("s.rs", "line0\nline1\nline2\nline3\n");
    h.open_file(&path);
    assert_eq!(h.primary_head_offset(), 0);

    action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoLastLine);
    assert_ne!(h.primary_head_offset(), 0, "moved off the origin line");

    action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpBackward);
    assert_eq!(h.primary_head_offset(), 0, "backward restores the origin");
}

#[test]
fn search_submit_records_once_and_repeats_stay_quiet() {
    let mut h = TestHarness::with_size(40, 10);
    let path = h.write_file("s.rs", "abc def abc xyz abc\n");
    h.open_file(&path);
    let before = jumplist_len(&mut h);

    h.type_keys("/");
    h.type_text("abc");
    h.type_keys("enter");
    assert_eq!(
        jumplist_len(&mut h),
        before + 1,
        "search submit records the origin once"
    );

    action_handlers::dispatch(&mut h.stoat, &stoat_action::SearchNext);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SearchNext);
    assert_eq!(
        jumplist_len(&mut h),
        before + 1,
        "n and N repeats record nothing"
    );
}
