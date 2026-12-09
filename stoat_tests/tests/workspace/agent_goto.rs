use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use stoat::{
    EventLoop,
    action_handlers::{self, movement},
    agent_ipc::AgentControl,
    app::focused_editor_mut,
    jumplist::JumpView,
    pane::{PaneId, View},
    session_report,
    test_fixture::{open_buffer, seed},
    test_harness::{TestHarness, editor},
    walkthrough,
};
use tokio::sync::oneshot;

/// A harness whose root holds `a.rs`, three lines long, and `b.rs`, with
/// `b.rs` open in the focused pane.
fn two_files() -> (TestHarness, PathBuf) {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(
        &mut h,
        &[("a.rs", "abc\ndef\nghi\n"), ("b.rs", "fn b() {}\n")],
    );
    open_buffer(&mut h, root.join("b.rs"));
    (h, root)
}

/// Send a goto for `path` and `range`, and return its reply.
fn goto(h: &mut TestHarness, path: &Path, range: &str) -> Value {
    let uid = h.stoat.active_workspace().uid;
    let (reply, mut replies) = oneshot::channel();
    h.stoat.handle_agent_control(AgentControl::Goto {
        uid,
        path: path.to_path_buf(),
        spec: walkthrough::parse_range(range).expect("a range"),
        reply,
    });
    replies.try_recv().expect("a goto reply")
}

/// The file `pane` shows, or `None` when it shows anything but an editor.
fn shown_path(h: &TestHarness, pane: PaneId) -> Option<PathBuf> {
    let ws = h.stoat.active_workspace();
    let View::Editor(editor_id) = ws.panes.pane(pane).view else {
        return None;
    };
    let buffer_id = ws.editors.get(editor_id)?.buffer_id;
    ws.buffers.path_for(buffer_id).map(Path::to_path_buf)
}

#[test]
fn goto_selects_the_range_and_puts_its_cursor_on_the_last_byte() {
    let (mut h, root) = two_files();

    let reply = goto(&mut h, &root.join("a.rs"), "2:1-3:2");

    let uid = h.stoat.active_workspace().uid;
    let report = session_report::selection(&h.stoat, uid, false);
    assert_eq!(
        (reply, &report["path"], &report["selections"]),
        (
            json!({ "reply": "goto", "path": root.join("a.rs"), "range": "2:1-3:2" }),
            &json!(root.join("a.rs")),
            &json!([{
                "primary": true,
                "reversed": false,
                "empty": false,
                "start": { "line": 2, "col": 1 },
                "end": { "line": 3, "col": 2 },
                "cursor": { "line": 3, "col": 2 },
                "range": "2:1-3:2",
            }]),
        ),
    );
}

#[test]
fn goto_with_whole_lines_covers_them() {
    let (mut h, root) = two_files();

    assert_eq!(goto(&mut h, &root.join("a.rs"), "1-2")["range"], "1:1-2:3");
}

#[test]
fn goto_replies_the_range_widened_to_whole_characters() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("e.rs", "ab\u{e9}\n")]);

    assert_eq!(
        goto(&mut h, &root.join("e.rs"), "1:4-1:4")["range"],
        "1:3-1:3"
    );
}

#[test]
fn goto_past_the_last_line_replies_an_error() {
    let (mut h, root) = two_files();

    assert_eq!(
        goto(&mut h, &root.join("a.rs"), "4"),
        json!({ "error": "line 4 is past the 3 lines of content" }),
    );
}

#[test]
fn a_goto_to_a_missing_file_replies_an_error_and_leaves_the_pane() {
    let (mut h, root) = two_files();
    let missing = root.join("nope.rs");

    let reply = goto(&mut h, &missing, "1");

    let focus = h.stoat.active_workspace().panes.focus();
    assert_eq!(
        (reply, shown_path(&h, focus)),
        (
            json!({ "error": format!("no file {}", missing.display()) }),
            Some(root.join("b.rs")),
        ),
    );
}

#[test]
fn a_backward_jump_returns_from_a_goto_within_the_file() {
    let (mut h, root) = two_files();
    let a = root.join("a.rs");
    goto(&mut h, &a, "1");
    goto(&mut h, &a, "3");

    action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpBackward);

    let uid = h.stoat.active_workspace().uid;
    let report = session_report::selection(&h.stoat, uid, false);
    assert_eq!(
        (&report["path"], &report["selections"][0]["range"]),
        (&json!(a), &json!("1:1-1:3")),
    );
}

/// A goto within the file records the screen row its cursor sat on, so the
/// jump back lands the cursor on that row of the 11-row view. Centering would
/// put the top at 45.
#[test]
fn a_backward_jump_from_a_goto_within_the_file_lands_on_the_row_it_left() {
    let mut h = TestHarness::with_size(40, 12);
    let text: String = (0..100).map(|i| format!("line {i:03}\n")).collect();
    let root = seed(&mut h, &[("long.rs", &text)]);
    let long = root.join("long.rs");
    open_buffer(&mut h, long.clone());
    h.snapshot();
    let editor = focused_editor_mut(&mut h.stoat).expect("an editor");
    movement::set_cursor_row(editor, 50);
    editor.scroll_row = 44;
    editor.scroll_offset = 44.0;
    h.snapshot();

    goto(&mut h, &long, "90");
    h.snapshot();
    action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpBackward);

    let row = editor::focused_cursor_point(&mut h.stoat).row;
    let editor = focused_editor_mut(&mut h.stoat).expect("an editor");
    assert_eq!(
        (editor.viewport_rows, row, editor.scroll_row),
        (Some(11), 50, 44),
    );
}

/// A goto from a pane latched to review records the diff view, with the row
/// of the view its cursor sat on and no plain file row.
#[test]
fn a_goto_from_a_pane_in_diff_mode_records_the_diff_view() {
    let (mut h, root) = two_files();
    h.snapshot();
    let pane = h.stoat.active_workspace().panes.focus();
    h.stoat
        .active_workspace_mut()
        .panes
        .pane_mut(pane)
        .diff_mode = true;

    goto(&mut h, &root.join("b.rs"), "1");

    let ws = h.stoat.active_workspace();
    let newest = ws
        .panes
        .pane(pane)
        .jumplist
        .entries()
        .last()
        .map(|jump| (jump.view, jump.file_screen_row));
    assert_eq!(
        newest,
        Some((
            JumpView::Diff {
                screen_row: Some(0)
            },
            None
        )),
    );
}

#[test]
fn goto_frames_a_range_below_the_screen() {
    let mut h = TestHarness::with_size(80, 24);
    let text: String = (1..=60).map(|n| format!("line {n}\n")).collect();
    let root = seed(&mut h, &[("long.rs", &text)]);
    open_buffer(&mut h, root.join("long.rs"));
    h.snapshot();

    goto(&mut h, &root.join("long.rs"), "50");

    let ws = h.stoat.active_workspace();
    let (editor_id, _) = ws.focused_editor().expect("an editor has focus");
    let editor = &ws.editors[editor_id];
    let rows = editor.viewport_rows.expect("a paint sized the editor");
    let shown = editor.scroll_row + 1..=editor.scroll_row + rows;
    assert!(shown.contains(&50), "line 50 is on screen in {shown:?}");
}

#[test]
fn a_goto_from_the_agent_pane_keeps_the_agent_and_its_focus() {
    let (mut h, root) = two_files();
    h.stoat.set_agent_socket_dir("/state".into());
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SpawnClaude);
    let agent_pane = h.stoat.active_workspace().panes.focus();
    let agent_view = h
        .stoat
        .active_workspace()
        .panes
        .pane(agent_pane)
        .view
        .clone();

    let first = goto(&mut h, &root.join("a.rs"), "1")["range"].clone();
    let widened = h.stoat.active_workspace_mut().panes.widen(agent_pane);
    let second = goto(&mut h, &root.join("a.rs"), "2")["range"].clone();

    let ws = h.stoat.active_workspace();
    let panes = ws.panes.split_pane_ids();
    let beside = panes.iter().copied().find(|&pane| pane != agent_pane);
    assert_eq!(
        (
            panes.len(),
            ws.panes.focus(),
            (widened, ws.panes.widened()),
            matches!(agent_view, View::Agent(_)) && ws.panes.pane(agent_pane).view == agent_view,
            beside.and_then(|pane| shown_path(&h, pane)),
            [first, second],
        ),
        (
            2,
            agent_pane,
            (true, None),
            true,
            Some(root.join("a.rs")),
            [json!("1:1-1:3"), json!("2:1-2:3")],
        ),
        "a split beside the agent, then the same pane with the widen ended",
    );
}
