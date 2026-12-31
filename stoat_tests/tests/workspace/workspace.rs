use crate::table;
use futures::channel::oneshot;
use ratatui::layout::Rect;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
};
use stoat::{
    EventLoop,
    action_handlers::dispatch,
    alloc_trim,
    buffer::BufferId,
    buffer_lifecycle,
    commit_list::CommitListId,
    diff_changes::DiffChangesId,
    editor_state::EditorId,
    pane::{
        Axis, DockId, DockPanel, DockSide, DockVisibility, FloatSize, FocusTarget, PaneId,
        PaneTree, View,
    },
    run::RunId,
    term_session::{TermId, ViewLocation},
    test_fixture::{
        drain_apc, fake_term_session,
        table::{ORDERS_JSON, SALES_CSV},
    },
    test_harness::{LINKED_PATHS, STRAY_LINKS, TestHarness},
    theme::scope,
    window::{MAIN_WINDOW, MAIN_WINDOW_NAME, WindowId},
    workspace::{BridgeWaiter, LayoutSlot, ParseJob, TabConflictMark, Workspace},
};
use stoat_action::{Conflict, GotoTab, NewTab, OpenRun};
use stoat_scheduler::Executor;
use stoatty_protocol::command::Command;
use tokio::sync::mpsc::{self, UnboundedReceiver};

/// Where a reveal leaves the focus.
///
/// The fields are whether the focus moved, the focused window, the active
/// tab, the seat, the seated layout's focus, and the windows raised.
type Landing = (bool, WindowId, usize, LayoutSlot, PaneId, Vec<u32>);

/// A closed buffer's parses ran on the pool, so its release asks the run
/// loop to return the pages their trees held.
#[test]
fn a_buffer_release_asks_for_a_trim() {
    let mut h = TestHarness::with_size(80, 24);
    alloc_trim::run_pending();
    let before = alloc_trim::pending();

    h.stoat
        .active_workspace_mut()
        .release_buffer(BufferId::new(0), None);

    assert_eq!((before, alloc_trim::pending()), (false, true));
}

/// A run keeps its place while a new tab parks the tab that shows it, and
/// a view no surface shows has no place.
#[test]
fn view_location_finds_a_run_in_a_parked_tab() {
    let mut h = TestHarness::with_size(80, 24);
    dispatch(&mut h.stoat, &OpenRun);
    let (view, pane) = {
        let ws = h.stoat.active_workspace();
        let pane = ws.panes.focus();
        (ws.panes.pane(pane).view.clone(), pane)
    };
    assert!(matches!(view, View::Run(_)), "OpenRun shows a run");
    dispatch(&mut h.stoat, &NewTab);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            ws.view_location(&view),
            ws.view_location(&View::Label("x".into()))
        ),
        (Some(ViewLocation::Pane { tab: 0, pane }), None),
    );
}

/// A run shown only in an Extended Window's layout has that window's place,
/// whether the window's layout is parked or seated.
#[test]
fn view_location_finds_a_run_in_a_window_layout() {
    let mut h = TestHarness::with_size(80, 24);
    let (w, view, pane) = a_run_in_w2(&mut h);

    let parked = h.stoat.active_workspace().view_location(&view);
    let seated = h
        .stoat
        .in_window(w, |stoat| stoat.active_workspace().view_location(&view));

    let place = Some(ViewLocation::Window {
        window: "w2".into(),
        pane,
    });
    assert_eq!([parked, seated], [place.clone(), place]);
}

/// Revealing a run's place in an Extended Window's layout focuses that
/// window and the pane, and asks the terminal to raise the window.
#[test]
fn revealing_a_view_in_a_window_focuses_and_raises_the_window() {
    let mut h = TestHarness::with_size(80, 24);
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let (w, view, pane) = a_run_in_w2(&mut h);
    h.stoat.in_window(w, |stoat| {
        let panes = &mut stoat.active_workspace_mut().panes;
        let other = panes.split(Axis::Vertical);
        panes.pane_mut(other).view = View::Label("other".into());
    });
    let at = h
        .stoat
        .active_workspace()
        .view_location(&view)
        .expect("the run has a place");
    drain_apc(&mut rx);

    let moved = h.stoat.reveal_location(at);

    assert_eq!(
        (
            moved,
            h.stoat.windows.focused,
            h.stoat.active_workspace().panes.focus(),
            window_raises(&mut rx),
        ),
        (true, w, pane, vec![w.0]),
    );
}

/// A window place the focus already holds, a pane the window's layout does
/// not hold, and a window that is gone are not revealed, and no raise goes
/// out for them.
#[test]
fn a_window_place_the_focus_holds_or_that_is_gone_is_not_revealed() {
    let mut h = TestHarness::with_size(80, 24);
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let (w, _, pane) = a_run_in_w2(&mut h);
    h.stoat.focus_window(w);
    drain_apc(&mut rx);
    let place = |window: &str, pane| ViewLocation::Window {
        window: window.into(),
        pane,
    };

    let refused = [
        place("w2", pane),
        place("w2", PaneId::default()),
        place("w9", pane),
    ]
    .map(|at| h.stoat.reveal_location(at));

    assert_eq!(
        (
            refused,
            h.stoat.windows.focused,
            h.stoat.active_workspace().panes.focus(),
            window_raises(&mut rx),
        ),
        ([false; 3], w, pane, vec![]),
    );
}

/// Revealing a pane of the window whose dock holds the keys hands the keys
/// to the pane.
#[test]
fn revealing_a_window_pane_from_its_dock_hands_the_pane_the_keys() {
    let mut h = TestHarness::with_size(80, 24);
    let (w, _, pane) = a_run_in_w2(&mut h);
    h.stoat.focus_window(w);
    let ws = h.stoat.active_workspace_mut();
    ws.panes.split(Axis::Vertical);
    let dock = ws.docks.insert(DockPanel {
        view: View::Label("dock".into()),
        side: DockSide::Right,
        visibility: DockVisibility::Open { width: 30 },
        default_width: 30,
        window: "w2".to_owned(),
        area: Rect::default(),
    });
    ws.focus = FocusTarget::Dock(dock);

    let moved = h.stoat.reveal_location(ViewLocation::Window {
        window: "w2".into(),
        pane,
    });

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (moved, ws.focus, ws.panes.focus()),
        (true, FocusTarget::SplitPane, pane),
    );
}

/// A place in a parked tab of the main window is reached from an Extended
/// Window. The focus moves to main, main switches to the tab, and main is
/// raised.
#[test]
fn a_place_in_a_parked_tab_is_reached_from_another_window() {
    let (mut h, left, pane) = tab_zero_and_left(true);
    h.stoat.focus_window(left);

    assert_eq!(
        reveal_in_tab_zero(&mut h, pane),
        (
            true,
            MAIN_WINDOW,
            0,
            LayoutSlot::Main,
            pane,
            vec![MAIN_WINDOW.0]
        )
    );
}

/// A place in the main window's active tab is reached from an Extended
/// Window, whose layout is the seated one while it holds the focus.
#[test]
fn a_place_in_the_active_tab_is_reached_from_another_window() {
    let (mut h, left, pane) = tab_zero_and_left(false);
    h.stoat.focus_window(left);

    assert_eq!(
        reveal_in_tab_zero(&mut h, pane),
        (
            true,
            MAIN_WINDOW,
            0,
            LayoutSlot::Main,
            pane,
            vec![MAIN_WINDOW.0]
        )
    );
}

/// A place in a parked tab reached from the main window switches the tab
/// and raises no window, since the focus stays in main.
#[test]
fn a_place_in_a_parked_tab_reached_from_main_raises_nothing() {
    let (mut h, _, pane) = tab_zero_and_left(true);

    assert_eq!(
        reveal_in_tab_zero(&mut h, pane),
        (true, MAIN_WINDOW, 0, LayoutSlot::Main, pane, vec![])
    );
}

/// A pane of a tab that is gone, a pane no tab holds, and the pane the focus
/// already sits on are not revealed, and the focus stays where it is.
#[test]
fn a_tab_place_that_is_gone_or_holds_the_focus_is_not_revealed() {
    let (mut h, _, pane) = tab_zero_and_left(false);
    let focused = h.stoat.active_workspace().panes.focus();

    let refused = [
        ViewLocation::Pane { tab: 5, pane },
        ViewLocation::Pane {
            tab: 0,
            pane: PaneId::default(),
        },
        ViewLocation::Pane {
            tab: 0,
            pane: focused,
        },
    ]
    .map(|at| h.stoat.reveal_location(at));

    assert_eq!(
        (
            refused,
            h.stoat.windows.focused,
            h.stoat.active_workspace().panes.focus()
        ),
        ([false; 3], MAIN_WINDOW, focused)
    );
}

/// Open window `w2` at 80 by 24, show a run in its one pane, and give the
/// focus back to the main window. Returns `w2`, the run's view and its pane.
fn a_run_in_w2(h: &mut TestHarness) -> (WindowId, View, PaneId) {
    let w = h.open_window("w2", 80, 24);
    h.stoat.focus_window(w);
    dispatch(&mut h.stoat, &OpenRun);
    let ws = h.stoat.active_workspace();
    let pane = ws.panes.focus();
    let view = ws.panes.pane(pane).view.clone();
    assert!(matches!(view, View::Run(_)), "OpenRun shows a run in w2");
    h.stoat.focus_window(MAIN_WINDOW);
    (w, view, pane)
}

/// The windows the raises queued on the main APC channel bring to the front.
fn window_raises(rx: &mut UnboundedReceiver<Vec<u8>>) -> Vec<u32> {
    drain_apc(rx)
        .into_iter()
        .filter_map(|command| match command {
            Command::WindowFocus(focus) => Some(focus.window),
            _ => None,
        })
        .collect()
}

/// An 80 by 24 harness whose main tab 0 holds two split panes, with window
/// `left` open and the focus in main.
///
/// When `parked`, a second tab opens first, so tab 0 is parked. Answers the
/// harness, `left`, and the tab 0 pane without the focus, so a reveal of it
/// moves the tab's focus.
fn tab_zero_and_left(parked: bool) -> (TestHarness, WindowId, PaneId) {
    let mut h = TestHarness::with_size(80, 24);
    h.type_action("SplitRight()");
    let pane = {
        let panes = &h.stoat.active_workspace().panes;
        panes
            .split_pane_ids()
            .into_iter()
            .find(|&id| id != panes.focus())
            .expect("a pane without the focus")
    };
    if parked {
        dispatch(&mut h.stoat, &NewTab);
    }
    let left = h.open_window("left", 40, 10);
    (h, left, pane)
}

/// Reveal tab 0's `pane` and read where the focus lands.
fn reveal_in_tab_zero(h: &mut TestHarness, pane: PaneId) -> Landing {
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let moved = h.stoat.reveal_location(ViewLocation::Pane { tab: 0, pane });

    let ws = h.stoat.active_workspace();
    (
        moved,
        h.stoat.windows.focused,
        ws.active_tab,
        ws.seat.clone(),
        ws.panes.focus(),
        window_raises(&mut rx),
    )
}

/// Insert a session with a fake PTY into `ws`, newer than every session
/// inserted before it.
fn insert_session(ws: &mut Workspace) -> TermId {
    ws.terms.insert(fake_term_session(4, 10).0)
}

/// A terminal that both halves of a split show keeps the size the first
/// layout gave it, rather than a resize for each half on every layout.
#[test]
fn a_terminal_two_panes_show_is_fit_once_per_layout() {
    let mut h = TestHarness::with_size(80, 24);
    let ws = h.stoat.active_workspace_mut();
    let id = insert_session(ws);
    let focus = ws.panes.focus();
    ws.panes.pane_mut(focus).view = View::Terminal(id);
    ws.panes.split(Axis::Vertical);
    let size = |ws: &Workspace| {
        let term = &ws.terms[id].term;
        (term.rows(), term.cols(), term.generation())
    };

    ws.layout(Rect::new(0, 0, 80, 24));
    let first = size(ws);
    ws.layout(Rect::new(0, 0, 80, 24));

    assert_eq!(
        size(ws),
        first,
        "(rows, cols, generation) after a second layout"
    );
}

/// The status line names the first command that waits on a buffer, and the
/// next one takes over the name when the first goes away.
#[test]
fn a_held_buffer_is_labelled_for_its_first_waiter() {
    let mut h = TestHarness::with_size(80, 24);
    let ws = h.stoat.active_workspace_mut();
    let buffer = BufferId::new(1);
    let (done, _outcomes) = mpsc::unbounded_channel();
    for (client, label) in [(1, "git"), (2, "stoat")] {
        let label = label.to_string();
        let done = done.clone();
        ws.hold_buffer(
            buffer,
            BridgeWaiter {
                client,
                label,
                done,
            },
        );
    }
    let first = ws.held_buffer_labels();

    ws.drop_client_waiters(1);

    assert_eq!(
        (first, ws.held_buffer_labels()),
        (
            vec![(buffer, "git".to_string())],
            vec![(buffer, "stoat".to_string())],
        ),
    );
}

#[test]
fn focused_editor_follows_a_dock() {
    let mut h = TestHarness::with_size(80, 24);
    let ws = h.stoat.active_workspace_mut();
    let editor = ws
        .focused_editor()
        .expect("the scratch pane shows an editor");

    let pane = ws.panes.pane_mut(ws.panes.focus());
    let view = pane.view.clone();
    pane.view = View::Label("pane".into());
    let dock = ws.docks.insert(DockPanel {
        view,
        side: DockSide::Left,
        visibility: DockVisibility::Open { width: 20 },
        default_width: 20,
        window: MAIN_WINDOW_NAME.to_owned(),
        area: Default::default(),
    });
    assert_eq!(ws.focused_editor(), None, "the focused pane shows a label");

    ws.focus = FocusTarget::Dock(dock);
    assert_eq!(ws.focused_editor(), Some(editor));
}

/// Default ids name no editor and no terminal, so each view falls back to
/// the name its kind reads as.
#[test]
fn view_title_names_each_view_kind() {
    let h = TestHarness::with_size(80, 24);
    let ws = h.stoat.active_workspace();

    let titles: Vec<String> = [
        View::Label("x".into()),
        View::Editor(EditorId::default()),
        View::Image {
            path: PathBuf::from("/art/cat.png"),
            px: (1, 1),
        },
        View::Run(RunId::default()),
        View::Agent(TermId::default()),
        View::Terminal(TermId::default()),
        View::Commits(CommitListId::default()),
        View::DiffChanges(DiffChangesId::default()),
    ]
    .iter()
    .map(|view| ws.view_title(view))
    .collect();
    assert_eq!(
        titles,
        [
            "pane",
            "scratch",
            "cat.png",
            "run",
            "agent",
            "term",
            "commits",
            "diff-changes"
        ]
    );
}

#[test]
fn new_tab_parks_the_old_tree_and_opens_a_scratch_pane() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let first_editor = ws
        .focused_editor()
        .map(|(id, _)| id)
        .expect("first tab shows an editor");

    ws.new_tab(&executor);

    assert_eq!(ws.tabs.len(), 2);
    assert_eq!(ws.active_tab, 1);
    assert!(
        ws.tabs[0].parked.is_some(),
        "the outgoing tree parks in its own slot"
    );
    assert!(
        ws.tabs[1].parked.is_none(),
        "the active tab parks nothing, its tree is in ws.panes"
    );
    assert_ne!(
        ws.focused_editor().map(|(id, _)| id),
        Some(first_editor),
        "the new tab shows its own scratch editor"
    );
}

/// The scratch layout a window gets the first time it shows a session
/// leaves the session fresh, seated or parked.
#[test]
fn a_scratch_window_layout_leaves_the_session_fresh() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    ws.seat_layout(LayoutSlot::Window("w2".into()), &executor);
    let seated = ws.is_fresh();
    ws.seat_layout(LayoutSlot::Main, &executor);

    assert_eq!(
        (
            seated,
            ws.is_fresh(),
            ws.window_trees().keys().copied().collect::<Vec<_>>()
        ),
        (true, true, vec!["w2"])
    );
}

/// A window layout that is more than one scratch pane makes the session not
/// fresh, seated or parked.
#[test]
fn a_split_window_layout_makes_the_session_not_fresh() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    ws.seat_layout(LayoutSlot::Window("w2".into()), &executor);
    ws.panes.split(Axis::Vertical);
    let seated = ws.is_fresh();
    ws.seat_layout(LayoutSlot::Main, &executor);

    assert_eq!(
        (
            seated,
            ws.is_fresh(),
            ws.untouched_scratch_view(&ws.window_layouts["w2"])
        ),
        (false, false, None)
    );
}

/// Freshness reads the main layout while a window's layout is seated, so a
/// split in main or text in main's scratch buffer keeps the session not
/// fresh.
#[test]
fn freshness_reads_the_main_layout_under_a_window_seat() {
    let fresh_under_w2 = |touch_main: fn(&mut TestHarness)| {
        let mut h = TestHarness::with_size(80, 24);
        touch_main(&mut h);
        let executor = h.stoat.executor.clone();
        let ws = h.stoat.active_workspace_mut();
        ws.seat_layout(LayoutSlot::Window("w2".into()), &executor);
        (ws.seat.clone(), ws.is_fresh())
    };

    let w2 = LayoutSlot::Window("w2".into());
    assert_eq!(
        [
            fresh_under_w2(|h| {
                h.stoat.active_workspace_mut().panes.split(Axis::Vertical);
            }),
            fresh_under_w2(|h| h.edit_focused(0..0, "x")),
        ],
        [(w2.clone(), false), (w2, false)]
    );
}

#[test]
fn switch_tab_round_trips_the_editor_and_its_cursor() {
    let mut h = TestHarness::with_size(80, 24);
    stoat::test_harness::editor::seed_focused_buffer(&mut h.stoat, "alpha\nbeta\ngamma\n");
    h.type_keys("j l l");
    let cursor = stoat::test_harness::editor::primary_head_offset(&mut h.stoat);

    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let first_editor = ws
        .focused_editor()
        .map(|(id, _)| id)
        .expect("editor in the first tab");
    let first_buffer = ws.editors[first_editor].buffer_id;

    ws.new_tab(&executor);
    assert!(ws.switch_tab(0), "switching back to the first tab");

    assert_eq!(ws.active_tab, 0);
    assert_eq!(
        ws.focused_editor().map(|(id, _)| id),
        Some(first_editor),
        "same editor id"
    );
    assert_eq!(
        ws.editors[first_editor].buffer_id, first_buffer,
        "same buffer"
    );
    assert_eq!(
        stoat::test_harness::editor::primary_head_offset(&mut h.stoat),
        cursor,
        "the cursor is where it was left"
    );
}

#[test]
fn toggle_tab_alternates_between_the_last_two() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();

    assert!(!ws.toggle_tab(), "nothing to toggle back to yet");

    ws.new_tab(&executor);
    ws.new_tab(&executor);
    assert_eq!(ws.active_tab, 2);

    assert!(ws.toggle_tab());
    assert_eq!(ws.active_tab, 1, "back to the previously active tab");
    assert!(ws.toggle_tab());
    assert_eq!(ws.active_tab, 2, "and forward again");
}

#[test]
fn close_tab_lands_on_the_most_recent_and_fixes_indices() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    ws.new_tab(&executor);
    ws.new_tab(&executor);

    // Tab 0 was visited most recently before landing on 2.
    assert!(ws.switch_tab(0));
    assert!(ws.switch_tab(2));
    assert_eq!(ws.last_tab, Some(0));

    assert!(ws.close_tab(2).is_some(), "the closed tree is handed back");
    assert_eq!(ws.tabs.len(), 2);
    assert_eq!(ws.active_tab, 0, "closing the active tab lands on the MRU");
    assert_eq!(
        ws.last_tab, None,
        "the toggle target named the tab we just left, which no longer exists"
    );
    assert!(
        ws.tabs[0].parked.is_none(),
        "the surviving active tab parks nothing"
    );
}

/// The active tab trades places with the tab at the target and stays
/// active. The parked tree and the name move with their tab, and the
/// toggle target follows the tab it names.
#[test]
fn move_tab_swaps_the_slots_and_follows_the_active_and_toggle_indices() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    ws.new_tab(&executor);
    ws.new_tab(&executor);
    ws.tabs[0].name = Some("first".into());
    assert!(ws.switch_tab(0));
    assert!(ws.switch_tab(2));
    assert_eq!(ws.last_tab, Some(0));

    assert!(ws.move_tab(0));
    assert_eq!(
        (
            ws.active_tab,
            ws.last_tab,
            ws.tabs[0].parked.is_none(),
            ws.tabs[2].parked.is_some(),
            ws.tabs[2].name.as_deref(),
        ),
        (0, Some(2), true, true, Some("first")),
    );
    assert_eq!(
        (ws.move_tab(0), ws.move_tab(9)),
        (false, false),
        "the active tab's own place and a place past the end move nothing"
    );
}

#[test]
fn close_tab_refuses_to_remove_the_last_one() {
    let mut h = TestHarness::with_size(80, 24);
    let ws = h.stoat.active_workspace_mut();
    assert!(ws.close_tab(0).is_none(), "a workspace keeps one tab");
    assert_eq!(ws.tabs.len(), 1);
}

/// An editor visible only in a parked tab is still in use. Collecting it
/// would leave that tab pointing at a dangling id the moment it is shown
/// again.
#[test]
fn an_editor_shown_only_in_a_parked_tab_survives_gc() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let parked_editor = ws
        .focused_editor()
        .map(|(id, _)| id)
        .expect("editor in the first tab");

    ws.new_tab(&executor);
    assert_ne!(ws.focused_editor().map(|(id, _)| id), Some(parked_editor));

    stoat::view_lifecycle::gc_editor_if_unreferenced(h.stoat.active_workspace_mut(), parked_editor);

    assert!(
        h.stoat
            .active_workspace()
            .editors
            .contains_key(parked_editor),
        "the parked tab still references it"
    );
}

/// The layout slot of an Extended Window named `w2`.
fn w2() -> LayoutSlot {
    LayoutSlot::Window("w2".to_owned())
}

/// The editor the focused pane of the seated layout shows.
fn focused_editor(ws: &Workspace) -> Option<EditorId> {
    ws.focused_editor().map(|(id, _)| id)
}

/// Seating a window's layout for the first time parks the main window's tree
/// in the active tab and shows one scratch pane of the window's own.
#[test]
fn seating_a_window_parks_the_main_layout_and_opens_one_scratch_pane() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let main_editor = focused_editor(ws);

    ws.seat_layout(w2(), &executor);

    assert_eq!(
        (
            ws.seat.clone(),
            ws.tabs[0].parked.is_some(),
            ws.panes.shown_pane_ids().len(),
            focused_editor(ws) != main_editor,
        ),
        (w2(), true, 1, true)
    );
}

/// Seating the main window's layout again restores the tree it parked and
/// keeps the window's layout under the window's name.
#[test]
fn seating_main_again_restores_its_tree_and_keeps_the_window_layout() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let main_editor = focused_editor(ws);

    ws.seat_layout(w2(), &executor);
    ws.seat_layout(LayoutSlot::Main, &executor);

    assert_eq!(
        (
            ws.seat.clone(),
            ws.tabs[0].parked.is_none(),
            focused_editor(ws) == main_editor,
            ws.window_layouts.keys().cloned().collect::<Vec<_>>(),
        ),
        (LayoutSlot::Main, true, true, vec!["w2".to_owned()])
    );
}

/// A tab switch while a window's layout is seated moves the active index
/// alone, and seating the main layout again shows the tab switched to.
#[test]
fn a_tab_switch_under_a_window_seat_moves_the_index_alone() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let first_editor = focused_editor(ws);
    ws.new_tab(&executor);

    ws.seat_layout(w2(), &executor);
    let switched = ws.switch_tab(0);
    ws.seat_layout(LayoutSlot::Main, &executor);

    assert_eq!(
        (
            switched,
            ws.active_tab,
            ws.last_tab,
            ws.tabs
                .iter()
                .map(|tab| tab.parked.is_none())
                .collect::<Vec<_>>(),
            focused_editor(ws) == first_editor,
        ),
        (true, 0, Some(1), vec![true, false], true)
    );
}

/// A tab's title and label read the main window's parked tree while a
/// window's layout is seated.
#[test]
fn a_tab_title_reads_the_parked_main_tree_under_a_window_seat() {
    let mut h = TestHarness::with_size(80, 24);
    let path = h.write_file("lib.rs", "fn main() {}\n");
    h.open_file(&path);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let tab = |ws: &Workspace| (ws.tab_title(0), ws.tab_label(0));
    let main_seated = tab(ws);

    ws.seat_layout(w2(), &executor);

    assert_eq!(
        (main_seated.0.clone(), tab(ws)),
        ("lib.rs".to_owned(), main_seated)
    );
}

/// A layout reads the same through its slot whether it is seated or parked,
/// and a window never seated has no layout.
#[test]
fn layout_tree_reaches_a_layout_seated_or_parked() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    ws.panes.split(Axis::Vertical);
    let main_focus = ws.panes.focus();
    let shape = |tree: &PaneTree| (tree.focus(), tree.shown_pane_ids().len());

    ws.seat_layout(w2(), &executor);

    assert_eq!(
        [
            ws.layout_tree(&LayoutSlot::Main).map(shape),
            ws.layout_tree(&w2()).map(shape),
            ws.layout_tree(&LayoutSlot::Window("w9".into())).map(shape),
        ],
        [Some((main_focus, 2)), Some((ws.panes.focus(), 1)), None]
    );
}

/// A window's parked layout is one of the workspace's trees, so what its
/// panes show stays referenced.
#[test]
fn pane_trees_walk_every_window_layout() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();

    ws.seat_layout(w2(), &executor);
    ws.seat_layout(LayoutSlot::Main, &executor);
    ws.new_tab(&executor);

    assert_eq!(
        (ws.pane_trees().count(), ws.pane_trees_mut().count()),
        (3, 3)
    );
}

/// Seating the layout already seated changes nothing.
#[test]
fn seating_the_seated_layout_changes_nothing() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let main_editor = focused_editor(ws);
    ws.seat_layout(LayoutSlot::Main, &executor);
    let main_kept = focused_editor(ws) == main_editor;

    ws.seat_layout(w2(), &executor);
    let window_editor = focused_editor(ws);
    ws.seat_layout(w2(), &executor);

    assert_eq!(
        (
            main_kept,
            focused_editor(ws) == window_editor,
            ws.window_layouts.len()
        ),
        (true, true, 0)
    );
}

/// Seating a window's layout again brings back the tree it left, and the
/// window's name has no entry while its layout is seated.
#[test]
fn seating_a_window_again_restores_its_layout() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    ws.seat_layout(w2(), &executor);
    let window_editor = focused_editor(ws);

    ws.seat_layout(LayoutSlot::Main, &executor);
    ws.seat_layout(w2(), &executor);

    assert_eq!(
        (focused_editor(ws) == window_editor, ws.window_layouts.len()),
        (true, 0)
    );
}

/// A renamed window's parked layout, its seat and the docks that stand in it
/// follow the window to its new name, and another window's seat and docks
/// keep theirs.
#[test]
fn renaming_a_window_rekeys_its_layout_its_seat_and_its_docks() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    for window in ["w2", MAIN_WINDOW_NAME] {
        ws.docks.insert(DockPanel {
            view: View::Label("dock".into()),
            side: DockSide::Left,
            visibility: DockVisibility::Open { width: 20 },
            default_width: 20,
            window: window.to_owned(),
            area: Default::default(),
        });
    }
    let keys = |ws: &Workspace| ws.window_layouts.keys().cloned().collect::<Vec<String>>();

    ws.seat_layout(w2(), &executor);
    ws.seat_layout(LayoutSlot::Window("x".into()), &executor);
    ws.rename_window("w2", "left");
    let parked = (
        ws.seat.clone(),
        keys(ws),
        ws.docks
            .values()
            .map(|dock| dock.window.clone())
            .collect::<Vec<_>>(),
    );
    ws.seat_layout(LayoutSlot::Window("left".into()), &executor);
    ws.rename_window("left", "dash");

    assert_eq!(
        (parked, (ws.seat.clone(), keys(ws))),
        (
            (
                LayoutSlot::Window("x".into()),
                vec!["left".to_owned()],
                vec!["left".to_owned(), "main".to_owned()],
            ),
            (LayoutSlot::Window("dash".into()), vec!["x".to_owned()]),
        )
    );
}

/// Seat window `name`'s layout with panes `a` and `b` side by side and a
/// float `f`, each labelled with its letter, and the focus on `a`.
fn labelled_window(ws: &mut Workspace, name: &str, executor: &Executor) -> [PaneId; 3] {
    ws.seat_layout(LayoutSlot::Window(name.into()), executor);
    let a = ws.panes.focus();
    ws.panes.pane_mut(a).view = View::Label("a".into());
    let b = ws.panes.split(Axis::Vertical);
    ws.panes.pane_mut(b).view = View::Label("b".into());
    let f = ws.panes.open_float(FloatSize::Medium);
    ws.panes.pane_mut(f).view = View::Label("f".into());
    ws.panes.set_focus(a);
    [a, b, f]
}

/// A merged window's panes dock right of the main focus in the order they
/// had, its float as a split pane, and the main layout keeps its focus.
#[test]
fn merging_a_parked_window_layout_docks_its_panes_right_of_the_main_focus() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    labelled_window(ws, "w2", &executor);
    ws.seat_layout(LayoutSlot::Main, &executor);
    let main = ws.panes.focus();
    let main_view = ws.panes.pane(main).view.clone();

    ws.merge_window_layout("w2", &executor);

    assert_eq!(
        (
            ws.panes
                .split_panes()
                .map(|(_, pane)| pane.view.clone())
                .collect::<Vec<_>>(),
            ws.panes
                .split_panes()
                .map(|(_, pane)| pane.index)
                .collect::<Vec<_>>(),
            ws.panes.float_ids().len(),
            ws.panes.focus() == main,
            ws.window_layouts.len(),
        ),
        (
            vec![
                main_view,
                View::Label("a".into()),
                View::Label("b".into()),
                View::Label("f".into()),
            ],
            vec![0, 1, 2, 3],
            0,
            true,
            0,
        )
    );
}

/// Merging the seated window layout seats the main layout, with the focus on
/// the moved pane that held the window's focus.
#[test]
fn merging_the_seated_window_layout_seats_main_and_focuses_the_pane_that_held_the_focus() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let [_, _, f] = labelled_window(ws, "w2", &executor);
    ws.panes.set_focus(f);

    ws.merge_window_layout("w2", &executor);

    assert_eq!(
        (
            ws.seat.clone(),
            ws.tabs[0].parked.is_none(),
            ws.panes.pane(ws.panes.focus()).view.clone(),
            ws.panes.split_pane_ids().len(),
        ),
        (LayoutSlot::Main, true, View::Label("f".into()), 4)
    );
}

/// A window merged while another window's layout is seated moves its panes
/// into the main layout where that layout is parked.
#[test]
fn merging_under_another_window_s_seat_reaches_the_parked_main_layout() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    labelled_window(ws, "w2", &executor);
    ws.seat_layout(LayoutSlot::Window("w3".into()), &executor);

    ws.merge_window_layout("w2", &executor);

    assert_eq!(
        (
            ws.seat.clone(),
            ws.tabs[0]
                .parked
                .as_ref()
                .map(|tree| tree.split_pane_ids().len()),
            ws.window_layouts.len(),
        ),
        (LayoutSlot::Window("w3".into()), Some(4), 0)
    );
}

/// A window layout that is one untouched scratch pane is dropped rather than
/// merged, and its editor and buffer go with it.
#[test]
fn an_untouched_scratch_layout_is_dropped_with_its_editor_and_buffer() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let before = (ws.editors.len(), ws.buffers.len());
    ws.seat_layout(w2(), &executor);
    ws.seat_layout(LayoutSlot::Main, &executor);

    ws.merge_window_layout("w2", &executor);

    assert_eq!(
        (
            (ws.editors.len(), ws.buffers.len()),
            ws.panes.split_pane_ids().len(),
            ws.window_layouts.len(),
        ),
        (before, 1, 0)
    );
}

/// A window layout holding a scratch pane is merged when the layout gained a
/// second pane, the pane showed another view, or its buffer was edited.
#[test]
fn a_scratch_layout_that_was_used_is_merged() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let main_view = ws.panes.pane(ws.panes.focus()).view.clone();

    ws.seat_layout(w2(), &executor);
    let split_view = ws.panes.pane(ws.panes.focus()).view.clone();
    let b = ws.panes.split(Axis::Vertical);
    ws.panes.pane_mut(b).view = View::Label("b".into());

    ws.seat_layout(LayoutSlot::Window("w3".into()), &executor);
    let focus = ws.panes.focus();
    let navigated_view = ws.panes.pane(focus).view.clone();
    ws.panes.pane_mut(focus).prev_view = Some(View::Label("x".into()));

    ws.seat_layout(LayoutSlot::Window("w4".into()), &executor);
    let edited_view = ws.panes.pane(ws.panes.focus()).view.clone();
    let (_, buffer) = ws.focused_editor().expect("scratch editor");
    ws.buffers
        .get(buffer)
        .expect("scratch buffer")
        .write()
        .expect("buffer poisoned")
        .dirty = true;

    ws.seat_layout(LayoutSlot::Main, &executor);
    for name in ["w2", "w3", "w4"] {
        ws.merge_window_layout(name, &executor);
    }

    assert_eq!(
        ws.panes
            .split_panes()
            .map(|(_, pane)| pane.view.clone())
            .collect::<Vec<_>>(),
        vec![
            main_view,
            edited_view,
            navigated_view,
            split_view,
            View::Label("b".into()),
        ]
    );
}

/// Only the merged window's docks move to the main window.
#[test]
fn a_dock_of_the_merged_window_moves_to_main() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let [merged, other] = ["w2", "w3"].map(|window| {
        ws.docks.insert(DockPanel {
            view: View::Label("dock".into()),
            side: DockSide::Left,
            visibility: DockVisibility::Open { width: 20 },
            default_width: 20,
            window: window.into(),
            area: Default::default(),
        })
    });

    ws.merge_window_layout("w2", &executor);

    assert_eq!(
        [
            ws.docks[merged].window.as_str(),
            ws.docks[other].window.as_str(),
        ],
        [MAIN_WINDOW_NAME, "w3"]
    );
}

/// The main window's layout parks in the active tab's slot and comes back
/// from there, whichever tab is active.
#[test]
fn a_seat_round_trip_on_a_later_tab_restores_that_tab() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    ws.new_tab(&executor);
    let tab_editor = focused_editor(ws);

    ws.seat_layout(w2(), &executor);
    ws.seat_layout(LayoutSlot::Main, &executor);

    assert_eq!(
        (
            focused_editor(ws) == tab_editor,
            ws.tabs
                .iter()
                .map(|tab| tab.parked.is_none())
                .collect::<Vec<_>>(),
        ),
        (true, vec![false, true])
    );
}

/// A view in the parked main layout keeps its tab's place while a window's
/// layout is seated, and a view of the seated layout has the window's place.
#[test]
fn view_location_reads_the_tabs_under_a_window_seat() {
    let mut h = TestHarness::with_size(80, 24);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let pane = ws.panes.focus();
    ws.panes.pane_mut(pane).view = View::Label("main".into());

    ws.seat_layout(w2(), &executor);
    let focus = ws.panes.focus();
    ws.panes.pane_mut(focus).view = View::Label("window".into());

    assert_eq!(
        (
            ws.view_location(&View::Label("main".into())),
            ws.view_location(&View::Label("window".into())),
        ),
        (
            Some(ViewLocation::Pane { tab: 0, pane }),
            Some(ViewLocation::Window {
                window: "w2".into(),
                pane: focus,
            }),
        ),
    );
}

/// A buffer's place is the pane that shows it, else the dock that does. A
/// buffer that no surface shows has no place.
#[test]
fn buffer_location_reads_the_panes_and_then_the_docks() {
    let mut h = TestHarness::with_size(80, 24);
    let ws = h.stoat.active_workspace_mut();
    let (editor, buffer) = ws.focused_editor().expect("the pane shows an editor");
    let pane = ws.panes.focus();
    let dock = ws.docks.insert(DockPanel {
        view: View::Editor(editor),
        side: DockSide::Right,
        visibility: DockVisibility::Hidden,
        default_width: 30,
        window: MAIN_WINDOW_NAME.to_owned(),
        area: Rect::default(),
    });

    let in_pane = ws.buffer_location(buffer);
    ws.panes.pane_mut(pane).view = View::Label("main".into());
    let in_dock = ws.buffer_location(buffer);
    ws.docks.remove(dock);

    assert_eq!(
        [in_pane, in_dock, ws.buffer_location(buffer)],
        [
            Some(ViewLocation::Pane { tab: 0, pane }),
            Some(ViewLocation::Dock(dock)),
            None,
        ],
    );
}

/// Insert a right dock of window `w2`, lay the workspace out at 120 by 40
/// with the main window's layout seated and again with `w2`'s, and return
/// the dock with the area each layout left it.
fn lay_out_a_w2_dock(h: &mut TestHarness) -> (DockId, [Rect; 2]) {
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let dock = ws.docks.insert(DockPanel {
        view: View::Label("dock".into()),
        side: DockSide::Right,
        visibility: DockVisibility::Open { width: 30 },
        default_width: 30,
        window: "w2".to_owned(),
        area: Rect::default(),
    });
    let area = Rect::new(0, 0, 120, 40);

    ws.layout(area);
    let main_seated = ws.docks[dock].area;
    ws.seat_layout(w2(), &executor);
    ws.layout(area);

    (dock, [main_seated, ws.docks[dock].area])
}

/// A dock lays out only while its own window's layout is seated.
#[test]
fn a_dock_lays_out_only_in_its_own_window() {
    let mut h = TestHarness::with_size(120, 40);

    let (_, areas) = lay_out_a_w2_dock(&mut h);

    assert_eq!(areas, [Rect::default(), Rect::new(90, 1, 30, 38)]);
}

/// A layout of another window leaves a dock the area its own window gave it.
#[test]
fn a_dock_of_another_window_keeps_its_area() {
    let mut h = TestHarness::with_size(120, 40);
    let (dock, _) = lay_out_a_w2_dock(&mut h);
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();

    ws.seat_layout(LayoutSlot::Main, &executor);
    ws.layout(Rect::new(0, 0, 60, 20));

    assert_eq!(ws.docks[dock].area, Rect::new(90, 1, 30, 38));
}

/// A dock paints its border in its own window and nothing in another, though
/// it keeps the area its own window gave it.
#[test]
fn a_dock_paints_only_in_its_own_window() {
    let mut h = TestHarness::with_size(120, 40);
    let (dock, _) = lay_out_a_w2_dock(&mut h);
    let corner = |h: &mut TestHarness| {
        h.snapshot();
        let area = h.stoat.active_workspace().docks[dock].area;
        h.rendered_buffer()[(area.x, area.y)].symbol().to_owned()
    };
    let in_w2 = corner(&mut h);
    let executor = h.stoat.executor.clone();

    h.stoat
        .active_workspace_mut()
        .seat_layout(LayoutSlot::Main, &executor);

    assert_eq!([in_w2, corner(&mut h)], ["\u{250c}", " "]);
}

#[test]
fn tab_title_prefers_a_rename_over_the_derived_name_and_clears_back() {
    let mut h = TestHarness::with_size(80, 24);
    let ws = h.stoat.active_workspace_mut();
    let derived = ws.tab_title(0);

    ws.tabs[0].name = Some("notes".to_string());
    assert_eq!(ws.tab_title(0), "notes", "the override wins");

    ws.tabs[0].name = None;
    assert_eq!(
        ws.tab_title(0),
        derived,
        "clearing falls back to the derived title"
    );
}

/// A changes view's tab counts the files its stack holds, with one file in
/// the singular and an empty stack at zero.
#[test]
fn a_changes_view_s_tab_counts_its_files() {
    let title = |files: &[(&str, &str, &str)]| {
        let mut h = TestHarness::with_size(120, 24);
        if let Some((first, _, _)) = files.first() {
            h.stage_review_scenario("/repo", files);
            h.open_file(&Path::new("/repo").join(first));
        }
        h.cover_with_diff_changes(false);
        h.settle();
        h.stoat.active_workspace().tab_title(0)
    };

    assert_eq!(
        [
            title(&[("a.txt", "a\n", "A\n"), ("b.txt", "b\n", "B\n")]),
            title(&[("a.txt", "a\n", "A\n")]),
            title(&[]),
        ],
        [
            "\u{b1} changes \u{b7} 2 files",
            "\u{b1} changes \u{b7} 1 file",
            "\u{b1} changes \u{b7} 0 files",
        ],
    );
}

/// The conflict view's tab counts the files its session resolves, while it
/// is the active tab and once a new tab parks it. It takes no extension of
/// the tagged file it shows, and it keeps the conflict mark while the view
/// is open.
#[test]
fn the_conflict_view_s_tab_counts_its_files() {
    let mut h = TestHarness::with_size(120, 24);
    let git_root = h.stoat.active_workspace().git_root.clone();
    let mut repo = h.fake_git().add_repo(git_root);
    for file in ["a.rs", "b.rs"] {
        repo.conflicted_file(file, Some("base\n"), Some("ours\n"), Some("theirs\n"));
    }
    dispatch(&mut h.stoat, &Conflict);
    h.settle();
    let tab = |h: &TestHarness| {
        let ws = h.stoat.active_workspace();
        (ws.tab_title(0), ws.tab_label(0).1, ws.tab_conflict_mark(0))
    };

    let active = tab(&h);
    dispatch(&mut h.stoat, &NewTab);
    let parked = tab(&h);

    let counted = (
        "conflicts \u{b7} 2 files".to_string(),
        None,
        Some(TabConflictMark::Conflicted),
    );
    assert_eq!(
        (active, parked, h.stoat.active_workspace().active_tab),
        (counted.clone(), counted, 1),
    );
}

/// A session that started in a folder of the repository marks the tab of an
/// unmerged file, though the tally's paths start at the repository's root.
#[test]
fn a_session_in_a_folder_marks_the_tab_of_an_unmerged_file() {
    let mut h = TestHarness::with_size(120, 24);
    h.fake_git().add_repo("/repo").conflicted_file(
        "sub/a.rs",
        Some("base\n"),
        Some("ours\n"),
        Some("theirs\n"),
    );
    h.fake_fs().insert_file("/repo/sub/a.rs", b"ours\n");
    h.stoat.active_workspace_mut().git_root = "/repo/sub".into();
    h.stoat.sync_repo_root();
    h.stoat.set_diff_warm_auto(true);
    h.open_file(Path::new("/repo/sub/a.rs"));
    h.settle_diff_jobs();

    assert_eq!(
        h.stoat.active_workspace().tab_conflict_mark(0),
        Some(TabConflictMark::Conflicted),
    );
}

/// A tab marks the unmerged file that it shows, whichever link the file was
/// opened through. The entry of a link that leads to no file of the repository
/// marks no tab.
#[test]
fn a_tab_marks_the_unmerged_file_behind_a_link() {
    let mark = |path: &str| {
        let mut h = TestHarness::with_size(120, 24);
        let mut repo = h.fake_git().add_repo("/repo");
        for name in ["sub/b.rs", "far.rs", "gone.rs"] {
            repo.conflicted_file(name, Some("base\n"), Some("ours\n"), Some("theirs\n"));
        }
        h.fake_fs().insert_file("/repo/sub/b.rs", "ours\n");
        h.stage_links();
        h.stoat.active_workspace_mut().git_root = "/repo".into();
        h.stoat.set_diff_warm_auto(true);
        h.open_file(Path::new(path));
        h.settle_diff_jobs();
        h.stoat.active_workspace().tab_conflict_mark(0)
    };
    assert_eq!(
        (LINKED_PATHS.map(mark), STRAY_LINKS.map(mark)),
        ([Some(TabConflictMark::Conflicted); 4], [None; 2]),
    );
}

/// A tagged file's tab splits its name at the extension, which follows as a
/// suffix in the tag's scope. An untagged file keeps its whole name, and so
/// does a renamed tab, whose name is the user's.
#[test]
fn tab_label_splits_a_tagged_name_at_its_extension() {
    let mut h = TestHarness::with_size(80, 24);
    let label = |h: &TestHarness| h.stoat.active_workspace().tab_label(0);

    let rust = h.write_file("lib.rs", "fn main() {}\n");
    h.open_file(&rust);
    let tagged = label(&h);

    let text = h.write_file("notes.txt", "notes\n");
    h.open_file(&text);
    let untagged = label(&h);

    h.stoat.active_workspace_mut().tabs[0].name = Some("plan.rs".to_string());
    let renamed = label(&h);

    assert_eq!(
        [tagged, untagged, renamed],
        [
            (
                "lib".to_string(),
                Some((".rs".to_string(), scope::UI_TAG_RUST)),
            ),
            ("notes.txt".to_string(), None),
            ("plan.rs".to_string(), None),
        ],
    );
}

/// A table's tab reads as the file its grid shows, split at the extension as
/// that file's editor tab is, and a gzip name splits before both extensions.
#[test]
fn a_table_tab_reads_its_file_with_a_suffix() {
    let mut h = TestHarness::with_size(80, 24);
    let path = Path::new("/test/sales.csv.gz");
    h.fake_fs()
        .insert_file(path, stoat::test_harness::gzip(SALES_CSV.as_bytes()));
    h.open_file(path);
    h.settle();
    buffer_lifecycle::install_pending_opens(&mut h.stoat);
    h.settle();
    let ws = h.stoat.active_workspace();

    assert_eq!(
        (ws.focused_table().is_some(), ws.tab_label(0)),
        (
            true,
            (
                "sales".to_string(),
                Some((".csv.gz".to_string(), scope::UI_TAG_DATA)),
            ),
        ),
    );
}

/// The tab of a pane that shows a query's result reads `result.json`, split as
/// a data file's name is, and the result opens no tab of its own. The tab reads
/// the file's name again once the query clears.
#[test]
fn a_result_pane_names_its_tab_result_json() {
    let (mut h, ..) = table::reshaped_over(ORDERS_JSON, "group {status} (take 1)");
    let tabs = |h: &TestHarness| {
        let ws = h.stoat.active_workspace();
        (ws.tabs.len(), ws.tab_title(0), ws.tab_label(0))
    };
    let over_result = tabs(&h);
    h.type_keys("% d");
    h.settle();

    let reads = |stem: &str| {
        let suffix = (".json".to_string(), scope::UI_TAG_DATA);
        (1, format!("{stem}.json"), (stem.to_string(), Some(suffix)))
    };
    assert_eq!([over_result, tabs(&h)], ["result", "orders"].map(reads));
}

/// A parse that lands after a drive polled its job wakes the parse notify,
/// so the next pass installs it.
///
/// A job's own task wakes the notify before it stores its result, and that
/// wake sometimes goes to the drive that finds the job still running. The
/// job here has no wake of its own, so only the drive's poll asks again.
#[test]
fn a_parse_polled_before_it_lands_wakes_the_pass_that_installs_it() {
    let mut h = TestHarness::with_size(40, 10);
    let id = h.stoat.focused_editor_ids().expect("focused editor").1;
    let (tx, rx) = oneshot::channel();
    let task = h
        .stoat
        .executor
        .spawn(async move { rx.await.ok().flatten() });
    let cancel = Arc::new(AtomicBool::new(false));
    h.stoat
        .active_workspace_mut()
        .parse_jobs
        .insert(id, ParseJob { task, cancel });
    h.stoat.drive_background();
    assert!(
        h.stoat.active_workspace().parse_jobs.contains_key(&id),
        "the drive finds the parse still running",
    );

    assert!(tx.send(None).is_ok(), "the job awaits its result");
    let asked = h.wakes_when_parked(h.stoat.parse_notify.clone());
    h.stoat.drive_background();
    assert_eq!(
        (
            asked,
            h.stoat.active_workspace().parse_jobs.contains_key(&id)
        ),
        (true, false),
        "the landed parse wakes the parse notify, and the next drive takes it",
    );
}

/// The parse driver runs for every visible buffer on every redraw, and in
/// the steady state none of them needs parsing. A snapshot cloned before
/// the version is consulted is two rope clones per buffer per frame, thrown
/// away for an answer the version already gave.
///
/// The stale buffer still clones, which is what says the count is measuring
/// something.
#[test]
fn a_settled_buffer_clones_no_snapshot_to_decide_it_is_settled() {
    use stoat::action_handlers::dispatch;
    use stoat_action::OpenFile;

    let mut h = TestHarness::with_size(24, 4);
    let root = PathBuf::from("/settled");
    h.fake_fs()
        .insert_file(root.join("settled.rs"), b"fn f() {}\n");
    h.stoat.active_workspace_mut().git_root = root.clone();

    dispatch(
        &mut h.stoat,
        &OpenFile {
            path: root.join("settled.rs"),
        },
    );

    // The open leaves the buffer unparsed, so the first pass has to clone.
    let before = h.stoat.active_workspace().parse_snapshot_clones.get();
    h.stoat.drive_background();
    assert!(
        h.stoat.active_workspace().parse_snapshot_clones.get() > before,
        "a buffer with no syntax yet is parsed, which needs its snapshot"
    );

    // Let the job land so the recorded syntax version catches up.
    for _ in 0..8 {
        h.tick();
        h.stoat.drive_background();
    }
    let ws = h.stoat.active_workspace();
    let id = ws
        .buffers
        .id_for_path(&root.join("settled.rs"))
        .expect("the buffer opened");
    assert!(
        ws.buffers.syntax_version(id).is_some(),
        "the parse landed, so the buffer is settled"
    );

    let settled = h.stoat.active_workspace().parse_snapshot_clones.get();
    for _ in 0..4 {
        h.stoat.drive_background();
    }
    assert_eq!(
        h.stoat.active_workspace().parse_snapshot_clones.get(),
        settled,
        "four redraws over a settled buffer clone nothing"
    );
}

/// A `.kit` file lexes when its text moves, which earns a frame, and a pass
/// over it unedited lexes nothing and earns none.
#[test]
fn a_kit_file_lexes_once_per_edit() {
    let mut h = TestHarness::with_size(24, 4);
    let path = h.write_file("q.kit", "filter a\n");
    h.open_file(&path);
    h.stoat.drive_parse_jobs();
    let clones = |h: &TestHarness| h.stoat.active_workspace().parse_snapshot_clones.get();
    let settled = clones(&h);
    let idle = h.stoat.drive_parse_jobs();
    {
        let ws = h.stoat.active_workspace();
        let id = ws.buffers.id_for_path(&path).expect("the buffer opened");
        let buffer = ws.buffers.get(id).expect("the buffer");
        buffer.write().expect("poisoned").edit(0..0, "take 1\n");
    }
    let edited = h.stoat.drive_parse_jobs();
    let again = h.stoat.drive_parse_jobs();

    assert_eq!(
        (idle, edited, again, clones(&h) - settled),
        (false, true, false, 1),
    );
}

/// A `.kit` file whose tokens a hidden-buffer eviction dropped lexes again when
/// it shows again.
#[test]
fn an_evicted_kit_file_lexes_again_when_shown() {
    let mut h = TestHarness::with_size(24, 4);
    h.stoat.settings.highlight_retention = Some(0);
    let first = h.write_file("a.kit", "filter a\n");
    let second = h.write_file("b.kit", "take 1\n");
    h.open_file(&first);
    h.stoat.drive_parse_jobs();
    h.open_file(&second);
    h.stoat.drive_parse_jobs();
    let clones = |h: &TestHarness| h.stoat.active_workspace().parse_snapshot_clones.get();
    let hidden = clones(&h);
    h.open_file(&first);
    h.stoat.drive_parse_jobs();

    assert_eq!(clones(&h) - hidden, 1);
}

/// Every open window paints each frame, so a file only another window shows
/// keeps the highlight state that a hidden-buffer eviction drops.
#[test]
fn a_file_shown_in_another_window_keeps_its_highlight_state() {
    let (mut h, first, second) = two_kit_files();
    let w = h.open_window("w2", 40, 10);
    h.stoat.focus_window(w);
    h.open_file(&first);
    h.stoat.focus_window(MAIN_WINDOW);
    h.open_file(&second);
    let held = parse_clones(&h);
    h.stoat.focus_window(w);
    h.stoat.drive_parse_jobs();

    assert_eq!(
        parse_clones(&h) - held,
        0,
        "a file another window shows should keep its tokens",
    );
}

/// No window paints a parked tab, so a file only a parked tab shows loses
/// its highlight state and lexes again when its tab shows again.
#[test]
fn a_file_in_a_parked_tab_loses_its_highlight_state() {
    let (mut h, first, second) = two_kit_files();
    h.open_file(&first);
    dispatch(&mut h.stoat, &NewTab);
    h.open_file(&second);
    let held = parse_clones(&h);
    dispatch(&mut h.stoat, &GotoTab { index: 1 });
    h.stoat.drive_parse_jobs();

    assert_eq!(
        parse_clones(&h) - held,
        1,
        "a parked tab's file should lex again when its tab shows",
    );
}

/// A harness that keeps no hidden highlight state, with the Kit files
/// `a.kit` and `b.kit` written.
///
/// Showing the second file lands a lex, and a pass that lands one evicts the
/// highlight state of every buffer no layout on screen shows.
fn two_kit_files() -> (TestHarness, PathBuf, PathBuf) {
    let mut h = TestHarness::with_size(80, 24);
    h.stoat.settings.highlight_retention = Some(0);
    let first = h.write_file("a.kit", "filter a\n");
    let second = h.write_file("b.kit", "take 1\n");
    (h, first, second)
}

fn parse_clones(h: &TestHarness) -> u64 {
    h.stoat.active_workspace().parse_snapshot_clones.get()
}

/// A just-opened buffer parses on the blocking pool however small it is, so
/// the run loop never waits on tree-sitter.
///
/// Driving once without ticking the scheduler is what separates the two
/// paths. A spawned job does not land before the scheduler ticks, so a
/// buffer settled at this point parsed on the run loop.
#[test]
fn a_small_buffer_parses_on_the_pool() {
    let (mut h, id) = harness_with_file("/small", "small.rs", b"fn f() {}\n");
    h.stoat.drive_background();

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            ws.parse_jobs.contains_key(&id),
            ws.buffers.syntax_version(id)
        ),
        (true, None),
        "the buffer's first parse is a job, and nothing is installed yet",
    );
}

/// An edit to a ten-line buffer parses on the pool too, and its tokens
/// install on the drive after the job lands.
///
/// Until then the registry keeps the last landed parse, which is what the
/// highlight readers answer from while the job runs.
#[test]
fn an_edit_to_a_small_buffer_parses_on_the_pool() {
    let source = "fn f() { let a = 1; }\n".repeat(10);
    let (mut h, id) = harness_with_file("/edit", "edit.rs", source.as_bytes());
    let parse_state = |h: &TestHarness| {
        let ws = h.stoat.active_workspace();
        (
            ws.parse_jobs.contains_key(&id),
            ws.buffers.syntax_version(id),
        )
    };
    h.stoat.drive_background();
    h.settle();
    h.stoat.drive_background();
    let opened = parse_state(&h);

    // Written through the registry rather than through the harness, whose
    // edit helper renders a frame and drives the parse with it.
    let (before, after) = {
        let buffer = h.stoat.active_workspace().buffers.get(id).expect("buffer");
        let mut guard = buffer.write().expect("buffer poisoned");
        let before = guard.snapshot.version;
        guard.edit(0..0, "// x\n");
        (before, guard.snapshot.version)
    };
    h.stoat.drive_background();
    let in_flight = parse_state(&h);

    h.settle();
    h.stoat.drive_background();

    assert_eq!(
        [opened, in_flight, parse_state(&h)],
        [
            (false, Some(before)),
            (true, Some(before)),
            (false, Some(after))
        ],
        "the edit's parse runs on the pool over the last landed parse, then installs",
    );
}

/// A language's first parse sends its action queries to the pool to
/// compile, and a second buffer in that language sends nothing more.
///
/// The scheduler counts work only when it reaches the pool. Each pass also
/// sends its buffer's parse there, so the warm is the one call that the
/// first pass makes beyond the second.
#[test]
fn a_language_warms_its_queries_at_its_first_parse_only() {
    use stoat::action_handlers::dispatch;
    use stoat_action::OpenFile;

    let (mut h, _) = harness_with_file("/warm", "a.rs", b"fn f() {}\n");
    let blocking_calls_of_a_pass = |h: &mut TestHarness| {
        let before = h.blocking_calls();
        h.stoat.drive_background();
        h.blocking_calls() - before
    };
    let first = blocking_calls_of_a_pass(&mut h);

    h.fake_fs().insert_file("/warm/b.rs", b"fn g() {}\n");
    dispatch(
        &mut h.stoat,
        &OpenFile {
            path: PathBuf::from("/warm/b.rs"),
        },
    );
    let second = blocking_calls_of_a_pass(&mut h);

    assert_eq!(
        (
            first,
            second,
            h.stoat.active_workspace().warmed_languages.clone()
        ),
        (2, 1, std::collections::HashSet::from(["rust"])),
        "the first rust buffer warms rust once, and the second finds it warm"
    );
}

/// Open `name` under `root` with `contents` and return the harness beside
/// the buffer id it opened.
fn harness_with_file(root: &str, name: &str, contents: &[u8]) -> (TestHarness, BufferId) {
    use stoat::action_handlers::dispatch;
    use stoat_action::OpenFile;

    let mut h = TestHarness::with_size(24, 4);
    let root = PathBuf::from(root);
    h.fake_fs().insert_file(root.join(name), contents);
    h.stoat.active_workspace_mut().git_root = root.clone();

    dispatch(
        &mut h.stoat,
        &OpenFile {
            path: root.join(name),
        },
    );

    let id = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(&root.join(name))
        .expect("the buffer opened");
    (h, id)
}

#[test]
fn highlight_retention_evicts_least_recently_shown() {
    use stoat::action_handlers::dispatch;
    use stoat_action::OpenFile;

    let mut h = TestHarness::with_size(24, 4);
    h.stoat.settings.highlight_retention = Some(1);
    let root = PathBuf::from("/retention");
    h.stoat.active_workspace_mut().git_root = root.clone();
    for name in ["a.rs", "b.rs", "c.rs"] {
        h.fake_fs().insert_file(root.join(name), b"fn f() {}\n");
    }

    // Open and render each so its syntax parses. The last render also runs
    // the eviction that caps retention once a and b are both hidden.
    for name in ["a.rs", "b.rs", "c.rs"] {
        dispatch(
            &mut h.stoat,
            &OpenFile {
                path: root.join(name),
            },
        );
        h.snapshot();
    }

    let ws = h.stoat.active_workspace();
    let syntax_of = |name: &str| {
        ws.buffers
            .id_for_path(&root.join(name))
            .and_then(|id| ws.buffers.syntax_version(id))
    };
    assert!(
        syntax_of("a.rs").is_none(),
        "the least-recently-shown hidden buffer is evicted"
    );
    assert!(
        syntax_of("b.rs").is_some(),
        "the newest hidden buffer stays within the cap"
    );
    assert!(
        syntax_of("c.rs").is_some(),
        "the visible buffer is never evicted"
    );
}
