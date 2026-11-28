use std::time::Duration;
use stoat::{
    action_handlers,
    job_list::JobPlace,
    keymap_state,
    render::job_list::{job_list_layout, job_list_rows},
    run::RunId,
    test_harness::{CmdHandle, TestHarness},
    theme::scope,
};
use stoat_action::{Jobs, NewTab, SplitRight};

/// The ended Cmd `echo a` and, a second newer, the Job `sleep 30`, on the
/// stack of one Run pane, with the run of that pane.
fn two_cmds(h: &mut TestHarness) -> (CmdHandle, CmdHandle, RunId) {
    let run = h.open_run();
    let echo = h.submit_run("echo a");
    h.inject_cmd_done(echo.cmd, 0);
    h.advance_clock(Duration::from_secs(1));
    let job = h.push_job("sleep 30");
    (echo, job, run)
}

/// The line of each row of the open list, in display order.
fn lines(h: &TestHarness) -> Vec<String> {
    let list = h.stoat.job_list.as_ref().expect("the Job List is open");
    list.filtered()
        .iter()
        .map(|&idx| list.entries()[idx].line.clone())
        .collect()
}

#[test]
fn space_j_j_lists_each_job_and_each_run_pane_cmd_newest_first() {
    let mut h = TestHarness::default();
    let (_, _, run) = two_cmds(&mut h);
    h.type_keys("escape space J j");

    let list = h.stoat.job_list.as_ref().expect("the Job List is open");
    let entries: Vec<(&str, JobPlace)> = list
        .entries()
        .iter()
        .map(|entry| (entry.line.as_str(), entry.place))
        .collect();
    assert_eq!(
        entries,
        [
            ("sleep 30", JobPlace::Tray),
            ("echo a", JobPlace::RunPane(run))
        ]
    );
}

#[test]
fn the_filter_narrows_the_list_by_the_line() {
    let mut h = TestHarness::default();
    two_cmds(&mut h);
    h.type_keys("escape space J j");
    h.type_text("ech");
    h.settle();

    assert_eq!(lines(&h), ["echo a"]);
}

#[test]
fn shift_tab_cycles_all_and_running() {
    let mut h = TestHarness::default();
    two_cmds(&mut h);
    h.type_keys("escape space J j backtab");
    let running = lines(&h);
    h.type_keys("backtab");

    assert_eq!(
        [running, lines(&h)],
        [vec!["sleep 30"], vec!["sleep 30", "echo a"]]
    );
}

#[test]
fn enter_on_a_tray_row_opens_the_job() {
    let mut h = TestHarness::default();
    let (echo, job, run) = two_cmds(&mut h);
    h.type_keys("escape space J j enter");

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            h.stoat.job_list.is_none(),
            ws.jobs.clone(),
            ws.runs[run].blocks.clone(),
            ws.cmds[job.cmd].in_jobs,
        ),
        (true, Vec::new(), vec![echo.cmd, job.cmd], false),
    );
}

/// `Enter` on a row of a Run pane gives that pane the focus from the file
/// beside it, and the Job stays in the tray.
#[test]
fn enter_on_a_run_pane_row_focuses_its_pane() {
    let mut h = TestHarness::default();
    let editor = h.stoat.active_workspace().panes.focus();
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    let (_, job, _) = two_cmds(&mut h);
    let run_pane = h.stoat.active_workspace().panes.focus();
    h.stoat.active_workspace_mut().panes.set_focus(editor);
    h.type_keys("space J j down enter");

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (ws.panes.focus() == run_pane, ws.jobs.clone()),
        (true, vec![job.cmd]),
    );
}

/// Over a Run pane, the arrows, `Ctrl-n` and `Ctrl-p`, and the page keys
/// step the list's selection, and the prompt under it walks no history.
#[test]
fn up_and_down_move_the_selection_over_a_run_pane() {
    let mut h = TestHarness::default();
    let (_, _, run) = two_cmds(&mut h);
    action_handlers::dispatch(&mut h.stoat, &Jobs);
    let steps: Vec<Option<usize>> = ["down", "up", "ctrl-n", "ctrl-p", "pagedown", "pageup"]
        .into_iter()
        .map(|key| {
            h.type_keys(key);
            h.stoat.job_list.as_ref().map(|list| list.selected())
        })
        .collect();

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (steps, ws.runs[run].input.text(ws)),
        ([1, 0, 1, 0, 1, 0].map(Some).to_vec(), String::new()),
    );
}

#[test]
fn ctrl_r_ctrl_c_and_ctrl_x_act_on_the_selected_row() {
    let mut h = TestHarness::default();
    let (echo, job, run) = two_cmds(&mut h);
    h.type_keys("escape space J j ctrl-c");
    let interrupted = (job.session.sent_bytes(), h.stoat.job_list.is_some());

    h.inject_cmd_done(job.cmd, 0);
    h.type_keys("ctrl-r");
    let rerun = h.stoat.active_workspace().cmds[job.cmd].run_count;

    h.inject_cmd_done(job.cmd, 0);
    h.type_keys("ctrl-x");
    let dismissed = h.stoat.active_workspace().jobs.clone();

    h.type_keys("down ctrl-x");
    let refused = h.stoat.pending_message.clone();
    h.type_keys("ctrl-r");

    let ws = h.stoat.active_workspace();
    let selected = h
        .stoat
        .job_list
        .as_ref()
        .and_then(|list| list.selected_entry())
        .map(|entry| entry.cmd);
    assert_eq!(
        (
            interrupted,
            rerun,
            dismissed,
            refused,
            (ws.cmds[echo.cmd].run_count, ws.runs[run].blocks.clone()),
            selected,
        ),
        (
            (vec![vec![0x03]], true),
            2,
            Vec::new(),
            Some("not in the tray".to_owned()),
            (2, vec![echo.cmd, job.cmd]),
            Some(echo.cmd),
        ),
        "the selection follows the Cmd that ran again to the top row",
    );
}

/// A Cmd of a Run pane that started after a Job lists above it, because
/// the rows go by start time, not by place.
#[test]
fn a_newer_run_pane_cmd_lists_above_an_older_job() {
    let mut h = TestHarness::default();
    h.open_run();
    h.push_job("sleep 30");
    h.advance_clock(Duration::from_secs(1));
    h.submit_run("echo a");
    action_handlers::dispatch(&mut h.stoat, &Jobs);

    assert_eq!(lines(&h), ["echo a", "sleep 30"]);
}

/// The list follows the store while it is open, so a Cmd that ends drops
/// out of the `running` scope.
#[test]
fn a_cmd_that_ends_leaves_the_running_scope() {
    let mut h = TestHarness::default();
    let (_, job, _) = two_cmds(&mut h);
    h.type_keys("escape space J j backtab");
    let running = lines(&h);
    h.inject_cmd_done(job.cmd, 0);
    h.settle();

    assert_eq!([running, lines(&h)], [vec!["sleep 30"], Vec::<&str>::new()]);
}

/// The scope switch keeps the selection on its Cmd, so a row picked among
/// the running ones stays picked among all of them.
#[test]
fn shift_tab_keeps_the_selection_on_its_cmd() {
    let mut h = TestHarness::default();
    h.open_run();
    let oldest = h.push_job("sleep 30");
    h.advance_clock(Duration::from_secs(1));
    let ended = h.submit_run("echo a");
    h.inject_cmd_done(ended.cmd, 0);
    h.advance_clock(Duration::from_secs(1));
    h.submit_run("sleep 31");
    h.type_keys("escape space J j backtab down backtab");

    let list = h.stoat.job_list.as_ref().expect("the Job List is open");
    assert_eq!(
        (lines(&h), list.selected_entry().map(|entry| entry.cmd)),
        (
            ["sleep 31", "echo a", "sleep 30"]
                .map(str::to_owned)
                .to_vec(),
            Some(oldest.cmd),
        ),
    );
}

/// `Jobs` with the list open keeps the list and the filter typed into it.
#[test]
fn jobs_with_the_list_open_keeps_it() {
    let mut h = TestHarness::default();
    action_handlers::dispatch(&mut h.stoat, &Jobs);
    h.type_text("ech");
    action_handlers::dispatch(&mut h.stoat, &Jobs);

    let ws = h.stoat.active_workspace();
    let query = h.stoat.job_list.as_ref().map(|list| list.input.text(ws));
    assert_eq!(query.as_deref(), Some("ech"));
}

/// `Esc` closes the list, and the focused view is back in normal mode,
/// not in the `Space J` submenu that opened the list.
#[test]
fn escape_closes_the_list_into_normal_mode() {
    let mut h = TestHarness::default();
    h.type_keys("space J j escape");

    assert_eq!(
        (h.stoat.job_list.is_none(), h.stoat.focused_mode()),
        (true, "normal")
    );
}

/// A close from outside the list, as a workspace switch closes the
/// topmost modal, disposes the list's input.
#[test]
fn a_close_from_outside_disposes_the_list() {
    let mut h = TestHarness::default();
    action_handlers::dispatch(&mut h.stoat, &Jobs);
    let editor = h.stoat.job_list.as_ref().map(|list| list.input.editor_id);
    action_handlers::close_topmost_modal(&mut h.stoat);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            h.stoat.job_list.is_none(),
            editor.is_some_and(|id| ws.editors.contains_key(id))
        ),
        (true, false),
    );
}

#[test]
fn ctrl_c_on_an_ended_row_closes_the_list() {
    let mut h = TestHarness::default();
    two_cmds(&mut h);
    h.type_keys("escape space J j down ctrl-c");

    assert_eq!(
        (
            h.stoat.job_list.is_none(),
            keymap_state::active_modal(&h.stoat)
        ),
        (true, None),
    );
}

#[test]
fn a_handed_off_cmd_makes_no_row() {
    let mut h = TestHarness::default();
    h.open_run();
    h.submit_run("echo a");
    h.submit_run("htop");
    action_handlers::dispatch(&mut h.stoat, &Jobs);

    assert_eq!(lines(&h), ["echo a"]);
}

#[test]
fn an_empty_job_list_reads_no_jobs() {
    let mut h = TestHarness::default();
    h.stoat.stoatty = false;
    action_handlers::dispatch(&mut h.stoat, &Jobs);
    h.snapshot();

    let inner = job_list_layout(h.stoat.size(), 0, None)
        .expect("the list fits")
        .inner;
    let row = job_list_rows(inner);
    let buf = h.rendered_buffer();
    let cells = (row.x + 3..row.x + 10).map(|x| &buf[(x, row.y)]);
    let text: String = cells.clone().map(|cell| cell.symbol()).collect();
    let disabled = h.stoat.theme.get(scope::UI_TEXT_DISABLED).fg;
    assert_eq!(
        (text, cells.map(|cell| Some(cell.fg)).collect::<Vec<_>>()),
        ("no jobs".to_owned(), vec![disabled; 7]),
    );
}

#[test]
fn the_jobs_command_opens_the_list() {
    let mut h = TestHarness::default();
    h.type_text(":jobs");
    h.type_keys("enter");

    assert_eq!(keymap_state::modal_predicate(&h.stoat), Some("job_list"));
}

/// A running Cmd in a Run pane of a parked tab arms no tick, until the list
/// opens and its row shows the Cmd's time.
#[test]
fn the_open_list_ticks_a_running_cmd_of_a_parked_tab() {
    let mut h = TestHarness::default();
    h.open_run();
    h.submit_run("sleep 30");
    action_handlers::dispatch(&mut h.stoat, &NewTab);
    h.snapshot();
    let parked = h.stoat.cmd_tick.is_some();
    action_handlers::dispatch(&mut h.stoat, &Jobs);
    h.snapshot();
    let listed = h.stoat.cmd_tick.is_some();
    h.advance_clock(Duration::from_secs(1));
    h.snapshot();

    let text = h.rendered_text();
    let row = text.lines().find(|row| row.contains("sleep 30"));
    assert_eq!(
        (
            parked,
            listed,
            row.is_some_and(|row| row.contains("running 0:01"))
        ),
        (false, true, true),
        "{row:?}",
    );
}

#[test]
fn snapshot_job_list_listing() {
    let mut h = TestHarness::with_size(80, 24);
    two_cmds(&mut h);
    h.type_keys("escape space J j");
    h.assert_snapshot("job_list_listing");
}
