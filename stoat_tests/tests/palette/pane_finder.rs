use stoat::{
    action_handlers::dispatch,
    pane::{Axis, View},
    pane_finder::rows,
    test_fixture::{fake_term_session, open_scratch_at},
    test_harness::TestHarness,
    workspace::Workspace,
};
use stoat_action::{NewTab, OpenRun, SplitNewRight, Terminal};

/// Each row of `ws` as its kind, title, and place, joined by spaces.
fn listed(ws: &Workspace) -> Vec<String> {
    rows(ws)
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
        listed(h.stoat.active_workspace()),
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
        listed(h.stoat.active_workspace()),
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

    assert_eq!(listed(ws), ["term shown tab 1", "term covered hidden"]);
}
