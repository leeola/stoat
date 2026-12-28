use crate::agent_ipc::open_with_no_terminal;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use stoat::{
    EventLoop,
    action_handlers::{self, movement},
    agent_ipc::AgentControl,
    app::focused_editor_mut,
    jumplist::JumpView,
    pane::{DockPanel, DockSide, DockVisibility, FocusTarget, PaneId, View},
    session_report,
    test_fixture::{open_buffer, popups, raise_popups, seed},
    test_harness::{self, TestHarness, editor},
    walkthrough,
    window::MAIN_WINDOW_NAME,
};
use stoat_action::{
    Action, CloseConflict, Conflict, ConflictPickOurs, FocusLeft, SpawnClaude, SplitDown,
    SplitRight,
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
pub(crate) fn goto(h: &mut TestHarness, path: &Path, range: &str) -> Value {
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
    action_handlers::dispatch(&mut h.stoat, &SpawnClaude);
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

/// What is on screen after `show` ran over a conflict view with one pick made.
#[derive(Debug, PartialEq)]
struct AfterShow {
    /// The merged text in the view's pane, with whether that pane has the split
    /// focus and fills the tab.
    view: (String, bool, bool),
    /// The file of every other pane, with whether the pane is in sight.
    beside: Vec<(Option<PathBuf>, bool)>,
    status: Option<String>,
}

/// Run `show` over the conflict view of a harness that holds `a.rs` and `b.rs`.
///
/// `lay_out` arranges the panes ahead of the view, which opens in the focused
/// one. `take_keys` runs with the view open, and can move the focus off it.
fn over_the_conflict_view(
    lay_out: fn(&mut TestHarness),
    take_keys: fn(&mut TestHarness),
    show: fn(&mut TestHarness, &Path),
) -> AfterShow {
    let (mut h, root) = two_files();
    h.fake_git().add_repo(&root).conflicted_file(
        "c.rs",
        Some("base\n"),
        Some("ours\n"),
        Some("theirs\n"),
    );

    lay_out(&mut h);
    for action in [&Conflict as &dyn Action, &ConflictPickOurs] {
        action_handlers::dispatch(&mut h.stoat, action);
        h.settle();
    }
    let view = h.stoat.active_workspace().panes.focus();

    take_keys(&mut h);
    show(&mut h, &root);
    h.settle();

    let ws = h.stoat.active_workspace();
    let merged = ws
        .conflict
        .as_ref()
        .expect("an open session")
        .file
        .buffer_id;
    let View::Editor(column) = ws.panes.pane(view).view else {
        panic!("the view's pane should show an editor");
    };
    assert_eq!(ws.editors[column].buffer_id, merged, "the view should stay");

    AfterShow {
        view: (
            h.buffer_text(merged),
            ws.panes.focus() == view,
            ws.panes.widened() == Some(view),
        ),
        beside: ws
            .panes
            .split_panes()
            .filter(|&(pane, _)| pane != view)
            .map(|(pane, shown)| (shown_path(&h, pane), !shown.area.is_empty()))
            .collect(),
        status: h.stoat.pending_message.clone(),
    }
}

/// A conflict view with the focus fills the tab, as every full-window screen
/// does, so the status row tells of a file that opens behind it. A file in a
/// pane that the view leaves on screen needs no word.
#[test]
fn a_goto_beside_the_conflict_view_keeps_the_view_and_its_picks() {
    let goto_a = |h: &mut TestHarness, root: &Path| {
        let reply = goto(h, &root.join("a.rs"), "2");
        assert_eq!(reply["range"], "2:1-2:3");
    };
    let open_a = |h: &mut TestHarness, root: &Path| {
        open_with_no_terminal(h, vec![root.join("a.rs")], false);
    };

    let agent_beside = |h: &mut TestHarness| {
        h.stoat.set_agent_socket_dir("/state".into());
        for action in [&SplitRight as &dyn Action, &SpawnClaude, &FocusLeft] {
            action_handlers::dispatch(&mut h.stoat, action);
        }
    };
    let focus_a_dock = |h: &mut TestHarness| {
        let ws = h.stoat.active_workspace_mut();
        let dock = ws.docks.insert(DockPanel {
            view: View::Label("dock".into()),
            side: DockSide::Right,
            visibility: DockVisibility::Open { width: 20 },
            default_width: 20,
            window: MAIN_WINDOW_NAME.to_owned(),
            area: Default::default(),
        });
        ws.focus = FocusTarget::Dock(dock);
    };

    let a_rs = |in_sight| (Some(PathBuf::from("/lsp-did-open-test/a.rs")), in_sight);
    let behind = || AfterShow {
        view: ("ours\n".to_owned(), true, true),
        beside: vec![a_rs(false)],
        status: Some("opened a.rs behind the conflict view".to_owned()),
    };
    let in_sight = |focused, widened, beside| AfterShow {
        view: ("ours\n".to_owned(), focused, widened),
        beside,
        status: None,
    };

    for show in [goto_a as fn(&mut TestHarness, &Path), open_a] {
        assert_eq!(
            [
                over_the_conflict_view(|_| {}, |_| {}, show),
                over_the_conflict_view(
                    |h| {
                        action_handlers::dispatch(&mut h.stoat, &SplitRight);
                    },
                    |_| {},
                    show,
                ),
                over_the_conflict_view(
                    |h| {
                        action_handlers::dispatch(&mut h.stoat, &SplitDown);
                    },
                    |_| {},
                    show,
                ),
                over_the_conflict_view(|_| {}, focus_a_dock, show),
                over_the_conflict_view(
                    agent_beside,
                    |h| h.stoat.active_workspace_mut().panes.focus_next(),
                    show,
                ),
            ],
            [
                behind(),
                behind(),
                in_sight(true, true, vec![a_rs(true)]),
                in_sight(true, false, vec![a_rs(true)]),
                in_sight(false, false, vec![(None, true), a_rs(true)]),
            ],
            "one pane, a pane beside, a pane above, a dock with the keys, an agent with the keys",
        );
    }
}

/// The file opens in an editor with no measured rows, so the paint lands the
/// range. Behind the conflict view that is the paint after the view closes.
#[test]
fn a_goto_into_another_file_lands_in_the_middle_of_a_low_pane() {
    let lines_painted = |behind_the_view: bool| {
        let mut h = TestHarness::with_size(80, 10);
        let text: String = (1..=200).map(|n| format!("line {n}\n")).collect();
        let root = seed(&mut h, &[("b.rs", "fn b() {}\n"), ("long.rs", &text)]);
        h.fake_git().add_repo(&root).conflicted_file(
            "c.rs",
            Some("base\n"),
            Some("ours\n"),
            Some("theirs\n"),
        );
        open_buffer(&mut h, root.join("b.rs"));
        h.snapshot();

        if behind_the_view {
            action_handlers::dispatch(&mut h.stoat, &Conflict);
            h.settle();
            h.snapshot();
        }
        goto(&mut h, &root.join("long.rs"), "100");
        if behind_the_view {
            h.snapshot();
            action_handlers::dispatch(&mut h.stoat, &CloseConflict);
        }
        h.snapshot();

        let frame = h.rendered_text();
        let lines = frame.lines().filter_map(|row| {
            let (_, number) = row.split_once("line ")?;
            number.split_whitespace().next()?.parse::<u32>().ok()
        });
        lines.collect::<Vec<_>>()
    };

    let around_the_range: Vec<u32> = (96..=104).collect();
    assert_eq!(
        [lines_painted(false), lines_painted(true)],
        [around_the_range.clone(), around_the_range],
    );
}

/// A file that does not open is told of in its own message. Of two files the
/// second takes the focus, so the view covers neither.
#[test]
fn an_open_beside_the_conflict_view_tells_of_no_file_in_sight() {
    let unreadable = over_the_conflict_view(
        |_| {},
        |_| {},
        |h, root| {
            let path = root.join("cafe.txt");
            h.fake_fs().insert_file(&path, b"caf\xe9\n");
            open_with_no_terminal(h, vec![path], false);
        },
    );
    let two = over_the_conflict_view(
        |_| {},
        |_| {},
        |h, root| open_with_no_terminal(h, vec![root.join("a.rs"), root.join("b.rs")], false),
    );

    let shown = |name: &str| (Some(Path::new("/lsp-did-open-test").join(name)), true);
    assert_eq!(
        [unreadable, two],
        [
            AfterShow {
                view: ("ours\n".to_owned(), true, true),
                beside: vec![(None, false)],
                status: Some(
                    "cannot open cafe.txt: invalid utf-8 sequence of 1 bytes from index 3"
                        .to_owned(),
                ),
            },
            AfterShow {
                view: ("ours\n".to_owned(), false, false),
                beside: vec![shown("b.rs"), shown("a.rs")],
                status: None,
            },
        ],
    );
}

/// The [`popups`] left of one of each kind after `request` for `a.rs`.
fn popups_after(pinned: bool, request: impl FnOnce(&mut TestHarness, PathBuf)) -> [bool; 5] {
    let (mut h, root) = two_files();
    h.type_keys("i");
    raise_popups(&mut h, pinned);
    request(&mut h, root.join("a.rs"));
    popups(&h)
}

/// A popup holds an offset of the text it came up over. No event follows a
/// request from outside, so the request itself closes what it covers.
#[test]
fn a_request_that_shows_a_file_closes_the_popups_it_covers() {
    let popups = [
        popups_after(false, |h, path| drop(goto(h, &path, "1"))),
        popups_after(false, |h, path| open_with_no_terminal(h, vec![path], false)),
        popups_after(false, |h, path| {
            h.stoat.handle_agent_control(AgentControl::Act {
                uid: h.stoat.active_workspace().uid,
                expr: format!("OpenFile({path:?})"),
                reply: oneshot::channel().0,
            });
        }),
    ];
    assert_eq!(popups, [[false; 5]; 3], "goto, open, act");
}

/// The user goes on working while a file is read in the background, which a
/// `.gz` name asks for whatever the size. So a popup can come up between the
/// request and the file.
#[test]
fn a_file_that_lands_later_closes_the_popups_it_covers() {
    let landed = |split: bool| {
        popups_after(false, |h, path| {
            let path = path.with_extension("rs.gz");
            h.fake_fs()
                .insert_file(&path, test_harness::gzip(b"fn a() {}\n"));
            open_with_no_terminal(h, vec![path], split);
            if split {
                h.stoat.active_workspace_mut().panes.focus_next();
            }

            raise_popups(h, false);
            h.settle();
            h.stoat.drive_background();
        })
    };
    assert_eq!(
        [landed(false), landed(true)],
        [[false; 5], [true; 5]],
        "over the text, in a pane beside it",
    );
}

/// The tour decides when its card goes.
#[test]
fn a_goto_leaves_the_card_of_a_tour() {
    let popups = popups_after(true, |h, path| drop(goto(h, &path, "1")));
    assert_eq!(popups, [false, false, false, false, true]);
}

/// No pane has an area ahead of the first layout, and nothing covers one.
#[test]
fn a_goto_ahead_of_the_first_layout_sets_no_status() {
    let (mut h, root) = two_files();
    h.stoat.active_workspace_mut().layout(Default::default());

    goto(&mut h, &root.join("a.rs"), "1");

    assert_eq!(h.stoat.pending_message, None);
}
