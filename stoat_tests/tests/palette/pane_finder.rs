use stoat::{
    action_handlers::dispatch,
    pane::{Axis, View},
    pane_finder::rows,
    test_fixture::{fake_term_session, open_scratch_at},
    test_harness::TestHarness,
    window::{MAIN_WINDOW, Windows},
    workspace::Workspace,
};
use stoat_action::{NewTab, OpenRun, SplitNewRight, Terminal};

/// Each row of `ws` as its kind, title, and place, joined by spaces.
fn listed(ws: &Workspace, windows: &Windows) -> Vec<String> {
    rows(ws, windows)
        .iter()
        .map(|row| format!("{} {} {}", row.kind, row.title, row.place.label()))
        .collect()
}

#[test]
fn rows_list_buffers_then_views_in_tab_order() {
    let mut h = TestHarness::with_size(80, 24);
    open_scratch_at(&mut h, "/ws/a.rs", "fn a() {}");
    dispatch(&mut h.stoat, &SplitNewRight);
    dispatch(&mut h.stoat, &OpenRun);
    dispatch(&mut h.stoat, &NewTab);
    dispatch(&mut h.stoat, &Terminal);

    assert_eq!(
        listed(h.stoat.active_workspace(), &h.stoat.windows),
        ["buffer a.rs tab 1", "run run tab 1", "term term tab 2"],
    );
}

/// A Run pane lists by the line of its newest Cmd.
#[test]
fn a_run_pane_lists_by_its_newest_cmd() {
    let mut h = TestHarness::with_size(80, 24);
    open_scratch_at(&mut h, "/ws/a.rs", "fn a() {}");
    dispatch(&mut h.stoat, &SplitNewRight);
    h.open_run();
    h.submit_run("make");
    h.submit_run("ls -la");

    assert_eq!(
        listed(h.stoat.active_workspace(), &h.stoat.windows),
        ["buffer a.rs tab 1", "run ls -la tab 1"],
    );
}

/// A shell that a pane covers lists as hidden, after every view. A shell
/// that one pane shows and another covers lists once, at the pane that
/// shows it.
#[test]
fn a_hidden_terminal_lists_once_behind_its_shown_copy() {
    let mut h = TestHarness::with_size(80, 24);
    let ws = h.stoat.active_workspace_mut();
    let [shown, covered] = ["shown", "covered"].map(|title| {
        let (mut session, _) = fake_term_session(4, 10);
        session.term.feed(format!("\x1b]0;{title}\x07").as_bytes());
        ws.terms.insert(session)
    });

    let focus = ws.panes.focus();
    let pane = ws.panes.pane_mut(focus);
    pane.view = View::Terminal(shown);
    pane.prev_view = Some(View::Terminal(covered));
    let side = ws.panes.split(Axis::Vertical);
    let pane = ws.panes.pane_mut(side);
    pane.view = View::Label("side".into());
    pane.prev_view = Some(View::Terminal(shown));

    assert_eq!(
        listed(ws, &Windows::new()),
        ["term shown tab 1", "term covered hidden"]
    );
}

/// The views of each Extended Window's layout list after the main window's
/// tabs, in Window order rather than name order, whichever window is seated.
#[test]
fn rows_list_each_window_s_views_after_the_tabs_in_window_order() {
    let mut h = TestHarness::with_size(80, 24);
    open_scratch_at(&mut h, "/ws/a.rs", "fn a() {}");
    let left = h.open_window("left", 40, 10);
    let dash = h.open_window("dash", 40, 10);
    h.stoat.focus_window(left);
    dispatch(&mut h.stoat, &OpenRun);
    h.stoat.focus_window(dash);
    dispatch(&mut h.stoat, &Terminal);

    h.stoat.focus_window(MAIN_WINDOW);
    let from_main = listed(h.stoat.active_workspace(), &h.stoat.windows);
    h.stoat.focus_window(left);
    let from_left = listed(h.stoat.active_workspace(), &h.stoat.windows);

    assert_eq!(
        [from_main, from_left],
        [["buffer a.rs tab 1", "run run left", "term term dash"]; 2],
    );
}

/// A buffer that only an Extended Window shows lists at that window.
#[test]
fn a_buffer_shown_only_in_a_window_lists_at_that_window() {
    let mut h = TestHarness::with_size(80, 24);
    let left = h.open_window("left", 40, 10);
    h.stoat.focus_window(left);
    open_scratch_at(&mut h, "/ws/b.rs", "fn b() {}");
    h.stoat.focus_window(MAIN_WINDOW);

    assert_eq!(
        listed(h.stoat.active_workspace(), &h.stoat.windows),
        ["buffer b.rs left"],
    );
}

/// A shell that a pane of an Extended Window covers lists as hidden, as one
/// that a pane of a tab covers does.
#[test]
fn a_terminal_a_window_pane_covers_lists_as_hidden() {
    let mut h = TestHarness::with_size(80, 24);
    let left = h.open_window("left", 40, 10);
    h.stoat.focus_window(left);
    let ws = h.stoat.active_workspace_mut();
    let (mut session, _) = fake_term_session(4, 10);
    session.term.feed(b"\x1b]0;covered\x07");
    let covered = ws.terms.insert(session);
    let focus = ws.panes.focus();
    ws.panes.pane_mut(focus).prev_view = Some(View::Terminal(covered));
    h.stoat.focus_window(MAIN_WINDOW);

    assert_eq!(
        listed(h.stoat.active_workspace(), &h.stoat.windows),
        ["term covered hidden"],
    );
}
