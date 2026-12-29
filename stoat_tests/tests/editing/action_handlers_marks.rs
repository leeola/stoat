use std::path::PathBuf;
use stoat::{
    action_handlers::workspace,
    buffer_lifecycle,
    buffer_registry::OpenOrigin,
    pending_chord::MarkRequest,
    test_fixture::open_scratch_at,
    test_harness::{TestHarness, large_text},
};
use stoat_action as action;
use stoat_action::OpenFile;

fn seed(h: &mut TestHarness, contents: &str) -> PathBuf {
    open_scratch_at(h, "/marks-test/main.rs", contents)
}

fn focused_path(h: &TestHarness) -> PathBuf {
    let ws = h.stoat.active_workspace();
    let pane = ws.panes.pane(ws.panes.focus());
    let stoat::pane::View::Editor(eid) = pane.view else {
        panic!("not an editor");
    };
    let buffer_id = ws.editors.get(eid).expect("editor").buffer_id;
    ws.buffers
        .path_for(buffer_id)
        .expect("buffer path")
        .to_path_buf()
}

fn seed_two_files(h: &mut TestHarness) -> (PathBuf, PathBuf) {
    let root = PathBuf::from("/marks-global-test");
    let a = root.join("a.rs");
    let b = root.join("b.rs");
    h.fake_fs()
        .insert_files([(a.clone(), b"abc\ndef\n" as &[u8]), (b.clone(), b"xyz\n")]);
    h.stoat.active_workspace_mut().git_root = root;
    stoat::action_handlers::dispatch(&mut h.stoat, &OpenFile { path: a.clone() });
    h.settle();
    (a, b)
}

#[test]
fn set_mark_then_goto_mark_jumps_to_line_start() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc\ndef\n");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::MoveDown);
    stoat::action_handlers::dispatch(&mut h.stoat, &action::MoveRight);
    assert_eq!(h.primary_head_offset(), 5);

    stoat::action_handlers::dispatch(&mut h.stoat, &action::SetMark);
    h.type_keys("a");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::GotoFileStart);
    assert_eq!(h.primary_head_offset(), 0);

    stoat::action_handlers::dispatch(&mut h.stoat, &action::GotoMark);
    h.type_keys("a");
    assert_eq!(h.primary_head_offset(), 4);
    assert!(h.stoat.pending_mark.is_none());
}

/// A plain open leaves a file of this size to the pool, and the jump needs its
/// text at once.
#[test]
fn a_global_mark_lands_in_a_large_file_that_is_closed() {
    let mut h = TestHarness::with_size(40, 10);
    let big = h.write_file("big.txt", &large_text("marked"));
    let small = h.write_file("small.txt", "one\ntwo\n");
    buffer_lifecycle::open_file_now(&mut h.stoat, &big, OpenOrigin::Named);
    h.stoat.collapse_focused_cursor_to(1 << 20);
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SetMark);
    h.type_keys("A");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::ForceCloseBuffer);
    h.open_file(&small);

    stoat::action_handlers::dispatch(&mut h.stoat, &action::GotoMark);
    h.type_keys("A");
    assert_eq!((focused_path(&h), h.primary_head_offset()), (big, 1 << 20));
}

/// The file opens in an editor that no paint has measured, so its view lands in
/// the rows that the pane has, also when the lines wrap in it.
#[test]
fn a_global_mark_shows_its_line_in_a_file_that_was_closed() {
    let shown = |tail: &str| -> Vec<u32> {
        let mut h = TestHarness::with_size(40, 10);
        let rows: String = (1..=300).map(|row| format!("row {row} {tail}\n")).collect();
        let far = h.write_file("far.txt", &rows);
        let near = h.write_file("near.txt", "one\ntwo\n");
        h.open_file(&far);
        h.stoat
            .collapse_focused_cursor_to(rows.find("row 200 ").expect("a row"));
        stoat::action_handlers::dispatch(&mut h.stoat, &action::SetMark);
        h.type_keys("A");
        stoat::action_handlers::dispatch(&mut h.stoat, &action::ForceCloseBuffer);
        h.open_file(&near);

        stoat::action_handlers::dispatch(&mut h.stoat, &action::GotoMark);
        h.type_keys("A");
        h.snapshot();
        h.rendered_text()
            .lines()
            .filter_map(|line| line.split_once("\u{2502}row ")?.1.split(' ').next())
            .map(|row| row.parse().expect("a row number"))
            .collect()
    };
    assert_eq!(
        [shown(""), shown(&"word ".repeat(12))],
        [(196..=204).collect::<Vec<_>>(), vec![199, 200, 201]],
    );
}

/// Every workspace numbers its buffers from the same start, so the file of the
/// other workspace has the buffer id of the marked one.
#[test]
fn a_mark_stays_in_its_workspace() {
    let mut h = TestHarness::with_size(40, 10);
    open_scratch_at(&mut h, "/marks-test/a.rs", "abc\ndef\n");
    h.type_keys("j");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SetMark);
    h.type_keys("a");
    let marked = h.stoat.active_workspace;

    h.type_action("NewWorkspace()");
    open_scratch_at(&mut h, "/marks-test/b.rs", "uvw\nxyz\n");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::GotoMark);
    h.type_keys("a");
    let other = h.primary_head_offset();

    workspace::switch_active_workspace(&mut h.stoat, marked);
    h.type_keys("k");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::GotoMark);
    h.type_keys("a");
    assert_eq!((other, h.primary_head_offset()), (0, 4));
}

#[test]
fn set_mark_then_goto_mark_exact_jumps_to_offset() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc\ndef\n");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::MoveDown);
    stoat::action_handlers::dispatch(&mut h.stoat, &action::MoveRight);
    assert_eq!(h.primary_head_offset(), 5);

    stoat::action_handlers::dispatch(&mut h.stoat, &action::SetMark);
    h.type_keys("a");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::GotoFileStart);
    assert_eq!(h.primary_head_offset(), 0);

    stoat::action_handlers::dispatch(&mut h.stoat, &action::GotoMarkExact);
    h.type_keys("a");
    assert_eq!(h.primary_head_offset(), 5);
    assert!(h.stoat.pending_mark.is_none());
}

#[test]
fn goto_mark_unset_is_noop() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc\n");
    let before = h.primary_head_offset();
    stoat::action_handlers::dispatch(&mut h.stoat, &action::GotoMark);
    h.type_keys("z");
    assert_eq!(h.primary_head_offset(), before);
    assert!(h.stoat.pending_mark.is_none());
}

#[test]
fn pending_mark_clears_on_non_char() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc\n");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SetMark);
    assert_eq!(h.stoat.pending_mark, Some(MarkRequest::Set));
    h.type_keys("escape");
    assert!(h.stoat.pending_mark.is_none());
}

#[test]
fn set_uppercase_mark_then_goto_jumps_across_files() {
    let mut h = TestHarness::with_size(40, 10);
    let (a, b) = seed_two_files(&mut h);

    stoat::action_handlers::dispatch(&mut h.stoat, &action::MoveDown);
    stoat::action_handlers::dispatch(&mut h.stoat, &action::MoveRight);
    assert_eq!(h.primary_head_offset(), 5);
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SetMark);
    h.type_keys("A");

    stoat::action_handlers::dispatch(&mut h.stoat, &OpenFile { path: b.clone() });
    h.settle();
    assert_eq!(focused_path(&h), b);

    stoat::action_handlers::dispatch(&mut h.stoat, &action::GotoMarkExact);
    h.type_keys("A");
    assert_eq!(focused_path(&h), a);
    assert_eq!(h.primary_head_offset(), 5);
}

#[test]
fn lowercase_mark_remains_buffer_local() {
    let mut h = TestHarness::with_size(40, 10);
    let (_a, b) = seed_two_files(&mut h);

    stoat::action_handlers::dispatch(&mut h.stoat, &action::MoveDown);
    stoat::action_handlers::dispatch(&mut h.stoat, &action::MoveRight);
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SetMark);
    h.type_keys("a");

    stoat::action_handlers::dispatch(&mut h.stoat, &OpenFile { path: b.clone() });
    h.settle();
    assert_eq!(focused_path(&h), b);
    let before = h.primary_head_offset();

    stoat::action_handlers::dispatch(&mut h.stoat, &action::GotoMark);
    h.type_keys("a");
    assert_eq!(focused_path(&h), b);
    assert_eq!(h.primary_head_offset(), before);
}

/// An uppercase mark moves with the text like a lowercase one, for as long
/// as its buffer stays open.
///
/// The global map stores a raw offset so a mark outlives its buffer, but
/// that offset says nothing about edits made while the buffer is still
/// there. This mirrors [`mark_survives_edit_before_position`], the
/// buffer-local equivalent.
#[test]
fn uppercase_mark_survives_edit_before_position() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc\ndef\n");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::MoveDown);
    stoat::action_handlers::dispatch(&mut h.stoat, &action::MoveRight);
    assert_eq!(h.primary_head_offset(), 5);

    stoat::action_handlers::dispatch(&mut h.stoat, &action::SetMark);
    h.type_keys("A");

    h.edit_focused(0..0, "// ");

    stoat::action_handlers::dispatch(&mut h.stoat, &action::GotoMarkExact);
    h.type_keys("A");
    assert_eq!(h.primary_head_offset(), 8);
}

/// Coming back to a marked file from another one lands on the marked text,
/// not the offset it sat at before the edit.
#[test]
fn uppercase_mark_tracks_an_edit_made_before_leaving_the_file() {
    let mut h = TestHarness::with_size(40, 10);
    let (a, b) = seed_two_files(&mut h);

    stoat::action_handlers::dispatch(&mut h.stoat, &action::MoveDown);
    stoat::action_handlers::dispatch(&mut h.stoat, &action::MoveRight);
    assert_eq!(h.primary_head_offset(), 5);
    stoat::action_handlers::dispatch(&mut h.stoat, &action::SetMark);
    h.type_keys("A");

    h.edit_focused(0..0, "// ");

    stoat::action_handlers::dispatch(&mut h.stoat, &OpenFile { path: b.clone() });
    h.settle();
    assert_eq!(focused_path(&h), b);

    stoat::action_handlers::dispatch(&mut h.stoat, &action::GotoMarkExact);
    h.type_keys("A");
    assert_eq!(focused_path(&h), a);
    assert_eq!(h.primary_head_offset(), 8);
}

#[test]
fn mark_survives_edit_before_position() {
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "abc\ndef\n");
    stoat::action_handlers::dispatch(&mut h.stoat, &action::MoveDown);
    stoat::action_handlers::dispatch(&mut h.stoat, &action::MoveRight);
    assert_eq!(h.primary_head_offset(), 5);

    stoat::action_handlers::dispatch(&mut h.stoat, &action::SetMark);
    h.type_keys("a");

    h.edit_focused(0..0, "// ");

    stoat::action_handlers::dispatch(&mut h.stoat, &action::GotoMarkExact);
    h.type_keys("a");
    assert_eq!(h.primary_head_offset(), 8);
}
