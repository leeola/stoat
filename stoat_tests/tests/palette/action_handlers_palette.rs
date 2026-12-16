use ratatui::{buffer::Buffer, layout::Rect, style::Modifier};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use stoat::{
    EventLoop, action_handlers,
    action_handlers::palette::revision_candidates,
    host::FakeTerminalSession,
    keymap_state,
    keymap_state::{ActiveModal, active_modal},
    pane::{PaneId, View},
    run::{CmdId, PtyNotification, cargo::ONE_FAILURE},
    test_harness::{TestHarness, editor},
    theme::scope,
};

/// The user command `hello`, which runs under the default `block` output.
const HELLO: &str = r#"command hello { run = shell("echo hi"); }"#;

/// The file that the failure of [`ONE_FAILURE`] names, under the root
/// `/work`.
const CHROME: &str = "/work/stoat/src/render/chrome.rs";

/// A harness with the user config `source` loaded.
fn loaded(source: &str) -> TestHarness {
    let mut h = TestHarness::default();
    h.stoat.reload_user_config(source);
    h
}

/// Open the palette and type `line`, with a fresh fake session queued for
/// the process that a run of it starts, and answer the session.
fn typed(h: &mut TestHarness, line: &str) -> Arc<FakeTerminalSession> {
    let session = Arc::new(FakeTerminalSession::new());
    h.fake_terminal_host().push_session(session.clone());
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCommandPalette);
    h.type_text(line);
    session
}

/// Run `line` from the palette with Enter, as [`typed`] types it, and
/// answer the session of its process.
fn entered(h: &mut TestHarness, line: &str) -> Arc<FakeTerminalSession> {
    let session = typed(h, line);
    h.type_keys("enter");
    session
}

/// The Cmd that the palette's Run Block shows.
fn block_cmd(h: &TestHarness) -> CmdId {
    h.stoat.run_block_cmd().expect("a Run Block")
}

/// The plate that the palette's typing stage drew last.
fn plate(h: &TestHarness) -> Rect {
    h.stoat
        .command_palette
        .as_ref()
        .and_then(|palette| palette.plate)
        .expect("a plate")
}

/// Row `y` of `buf` across `plate`, each U+2500 and U+2502 read as a
/// space, trimmed.
fn plate_row(buf: &Buffer, plate: Rect, y: u16) -> String {
    let text: String = (plate.x..plate.right())
        .map(|x| buf[(x, y)].symbol())
        .collect();
    text.replace(['\u{2500}', '\u{2502}'], " ")
        .trim()
        .to_owned()
}

/// The split panes that show a Run pane, each with its stack.
fn run_stacks(h: &TestHarness) -> Vec<(PaneId, Vec<CmdId>)> {
    let ws = h.stoat.active_workspace();
    ws.panes
        .split_panes()
        .filter_map(|(pane, shown)| match shown.view {
            View::Run(run) => Some((pane, ws.runs[run].blocks.clone())),
            _ => None,
        })
        .collect()
}

#[test]
fn enter_on_a_block_command_turns_the_palette_into_its_run_block() {
    let mut h = loaded(HELLO);
    entered(&mut h, "hello");

    let cmd = &h.stoat.active_workspace().cmds[block_cmd(&h)];
    let spawn = h
        .fake_terminal_host()
        .spawns()
        .last()
        .map(|spawn| (spawn.program.clone(), spawn.args.clone()));
    assert_eq!(
        (
            (
                cmd.command.as_str(),
                cmd.shell.as_deref(),
                cmd.source.map(|(label, _)| label)
            ),
            active_modal(&h.stoat),
            keymap_state::modal_predicate(&h.stoat),
            h.stoat.focused_mode(),
            spawn,
            h.fake_shell.invocations().len(),
            h.stoat
                .active_workspace()
                .palette_history
                .entries()
                .last()
                .map(String::as_str),
        ),
        (
            ("hello", Some("echo hi"), Some("config")),
            Some(ActiveModal::RunBlock),
            Some("run_block"),
            "normal",
            Some((
                "bash".to_owned(),
                vec!["-c".to_owned(), "echo hi".to_owned()]
            )),
            0,
            Some("hello"),
        ),
    );
}

/// The Run Block's Cmd Line keeps the typed line on the typing stage's
/// row, and the caret that the typing stage drew goes.
#[test]
fn the_run_block_keeps_its_line_and_draws_no_caret() {
    let mut h = loaded(HELLO);
    typed(&mut h, "hello");
    let typing = header(&mut h);
    h.type_keys("enter");
    assert_eq!([typing, header(&mut h)], [(true, true), (true, false)]);
}

/// Whether the palette's Cmd Line row reads `hello`, and whether a cell of
/// it draws a caret.
///
/// A caret draws in the cursor's style in cells, reversed under a theme
/// with no cursor scope, and on the text color in the plate.
fn header(h: &mut TestHarness) -> (bool, bool) {
    let buf = h.render_composited();
    let plate = plate(h);
    let y = plate.y + 1;
    let cursor = h.stoat.theme.cursor_style().bg;
    let text = h.stoat.theme.get(scope::UI_TEXT).fg;
    let caret = (plate.x..plate.right()).any(|x| {
        let cell = &buf[(x, y)];
        cell.modifier.contains(Modifier::REVERSED)
            || cursor.is_some_and(|bg| cell.bg == bg)
            || text.is_some_and(|fg| cell.bg == fg)
    });
    (plate_row(&buf, plate, y).contains("hello"), caret)
}

/// A body of 40 lines shows its newest 16, under the shell row that opens
/// the grid. The window leaves room for more rows, so the 16 are the
/// body's own bound.
#[test]
fn the_run_block_body_follows_the_tail() {
    let mut h = TestHarness::with_size(160, 50);
    h.stoat.reload_user_config(HELLO);
    entered(&mut h, "hello");
    let output: String = (1..=40).map(|n| format!("line {n}\r\n")).collect();
    h.inject_cmd_output(block_cmd(&h), output.as_bytes());

    let buf = h.render_composited();
    let plate = plate(&h);
    let rows: Vec<String> = (plate.y + 3..plate.y + 19)
        .map(|y| plate_row(&buf, plate, y))
        .collect();
    let tail: Vec<String> = (25..=40).map(|n| format!("line {n}")).collect();
    assert_eq!(rows, tail);
}

#[test]
fn the_plate_keeps_its_top_and_its_width_at_enter() {
    let mut h = loaded(HELLO);
    typed(&mut h, "hello");
    let typing = plate_sides(&mut h);
    h.type_keys("enter");
    assert_eq!(plate_sides(&mut h), typing);
}

/// The glyph of the plate's top left corner and the columns of its two
/// sides on the Cmd Line row, under the typing stage's plate.
fn plate_sides(h: &mut TestHarness) -> (String, u16, u16) {
    let buf = h.render_composited();
    let plate = plate(h);
    let y = plate.y + 1;
    let middle = plate.x + plate.width / 2;
    let side = |x: &u16| buf[(*x, y)].symbol() == "\u{2502}";
    let left = (0..middle).rev().find(side).expect("a left side");
    let right = (middle..buf.area.width).find(side).expect("a right side");
    (buf[(left, plate.y)].symbol().to_owned(), left, right)
}

/// The key line names `C-j`, `C-o`, `C-c`, and `Esc` while the Cmd runs,
/// and `Enter`, `C-r`, `C-o`, and `Esc` once it finishes.
#[test]
fn the_key_line_names_the_keys_of_a_running_block_and_of_a_finished_one() {
    let mut h = TestHarness::with_size(160, 50);
    h.stoat.reload_user_config(HELLO);
    entered(&mut h, "hello");
    let running = key_line(&mut h);
    h.inject_cmd_done(block_cmd(&h), 0);
    let finished = key_line(&mut h);

    assert_eq!(
        [
            running.contains(
                "C-j to Jobs  C-o to Run pane  C-c interrupt  Esc hide (keeps running \u{2192} \
                 Jobs)"
            ),
            finished.contains("Enter open output  C-r run again  C-o to Run pane  Esc close"),
        ],
        [true; 2],
        "{running:?} {finished:?}",
    );
}

/// The row of the plate that names `Esc`, the key line.
fn key_line(h: &mut TestHarness) -> String {
    let buf = h.render_composited();
    let plate = plate(h);
    (plate.y..buf.area.height)
        .map(|y| plate_row(&buf, plate, y))
        .find(|row| row.contains("Esc"))
        .expect("a key line")
}

/// `Esc` on a running block closes the palette and sends the Cmd to the
/// Job Tray. The Cmd runs on, no Run pane opens, and the editor pane keeps
/// the focus.
#[test]
fn escape_on_a_running_block_moves_the_cmd_to_the_tray() {
    let mut h = loaded(HELLO);
    let editor_pane = h.stoat.active_workspace().panes.focus();
    let session = entered(&mut h, "hello");
    let cmd = block_cmd(&h);
    h.type_keys("escape");

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            h.stoat.command_palette.is_none(),
            ws.jobs.clone(),
            run_stacks(&h),
            session.was_killed(),
            ws.panes.focus() == editor_pane,
        ),
        (true, vec![cmd], Vec::new(), false, true),
    );
}

/// `ctrl-j` on a running block closes the palette and sends the Cmd to
/// the Job Tray, where it runs on, and no Run pane opens.
#[test]
fn ctrl_j_moves_a_running_palette_cmd_to_the_tray() {
    let mut h = loaded(HELLO);
    let session = entered(&mut h, "hello");
    let cmd = block_cmd(&h);
    h.type_keys("ctrl-j");

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            h.stoat.command_palette.is_none(),
            ws.jobs.clone(),
            (ws.cmds[cmd].in_jobs, ws.cmds[cmd].finished),
            run_stacks(&h),
            session.was_killed(),
        ),
        (true, vec![cmd], (true, false), Vec::new(), false),
    );
}

#[test]
fn ctrl_j_on_an_ended_palette_cmd_changes_nothing() {
    let mut h = loaded(HELLO);
    entered(&mut h, "hello");
    let cmd = block_cmd(&h);
    h.inject_cmd_done(cmd, 0);
    h.type_keys("ctrl-j");

    assert_eq!(
        (
            h.stoat.run_block_cmd(),
            h.stoat.active_workspace().jobs.clone()
        ),
        (Some(cmd), Vec::new()),
    );
}

/// A close from outside the palette, as a workspace switch closes the
/// topmost modal, sends the running Cmd to the Job Tray too.
#[test]
fn a_palette_closed_from_outside_keeps_its_running_cmd_as_a_job() {
    let mut h = loaded(HELLO);
    let session = entered(&mut h, "hello");
    let cmd = block_cmd(&h);
    action_handlers::close_topmost_modal(&mut h.stoat);

    assert_eq!(
        (
            h.stoat.command_palette.is_none(),
            h.stoat.active_workspace().jobs.clone(),
            session.was_killed(),
        ),
        (true, vec![cmd], false),
    );
}

/// Run `line` from the palette with `ctrl-enter`, as [`typed`] types it,
/// and answer the session of its process.
fn job_entered(h: &mut TestHarness, line: &str) -> Arc<FakeTerminalSession> {
    let session = typed(h, line);
    h.type_keys("ctrl-enter");
    session
}

/// The one Job of the active workspace.
fn only_job(h: &TestHarness) -> CmdId {
    let jobs = &h.stoat.active_workspace().jobs;
    let [id] = jobs[..] else {
        panic!("one Job, not {}", jobs.len());
    };
    id
}

/// The line of the Cmd `id` and whether it ended.
fn line_and_end(h: &TestHarness, id: CmdId) -> (String, bool) {
    let cmd = &h.stoat.active_workspace().cmds[id];
    (cmd.command.clone(), cmd.finished)
}

/// `ctrl-enter` on a `block` command starts its Cmd straight in the Job
/// Tray. The palette closes, no Run Block shows, no Run pane opens, and the
/// history keeps the line.
#[test]
fn ctrl_enter_starts_a_block_command_as_a_job() {
    let mut h = loaded(HELLO);
    job_entered(&mut h, "hello");

    let ws = h.stoat.active_workspace();
    let cmd = &ws.cmds[only_job(&h)];
    let spawn = h
        .fake_terminal_host()
        .spawns()
        .last()
        .map(|spawn| (spawn.program.clone(), spawn.args.clone()));
    assert_eq!(
        (
            (
                h.stoat.command_palette.is_none(),
                h.stoat.palette_held.is_none()
            ),
            (
                cmd.command.as_str(),
                cmd.shell.as_deref(),
                cmd.source.map(|(label, _)| label),
                cmd.finished
            ),
            spawn,
            run_stacks(&h),
            ws.palette_history.entries().last().map(String::as_str),
        ),
        (
            (true, true),
            ("hello", Some("echo hi"), Some("config"), false),
            Some((
                "bash".to_owned(),
                vec!["-c".to_owned(), "echo hi".to_owned()]
            )),
            Vec::new(),
            Some("hello"),
        ),
    );
}

#[test]
fn ctrl_enter_starts_a_run_pane_command_as_a_job() {
    let mut h = loaded(r#"command check { run = shell("make test"); output = run_pane; }"#);
    job_entered(&mut h, "check");

    assert_eq!(
        (line_and_end(&h, only_job(&h)), run_stacks(&h)),
        (("check".to_owned(), false), Vec::new()),
    );
}

#[test]
fn ctrl_enter_starts_a_run_line_as_a_job() {
    let mut h = TestHarness::default();
    job_entered(&mut h, "run sleep 30");

    assert_eq!(
        (line_and_end(&h, only_job(&h)), run_stacks(&h)),
        (("sleep 30".to_owned(), false), Vec::new()),
    );
}

/// A script is one Cmd, so `ctrl-enter` makes it one Job, and its next
/// step starts in the tray once the step before it exits 0.
#[test]
fn ctrl_enter_starts_a_script_as_one_job() {
    let mut h = loaded(r#"command two { run = [shell("true"), shell("echo end")]; }"#);
    let first = typed(&mut h, "two");
    h.fake_terminal_host()
        .push_session(Arc::new(FakeTerminalSession::new()));
    h.type_keys("ctrl-enter");
    let id = only_job(&h);
    first.finish(0);
    h.settle();

    let spawn = h
        .fake_terminal_host()
        .spawns()
        .last()
        .map(|spawn| (spawn.program.clone(), spawn.args.clone()));
    assert_eq!(
        (spawn, h.stoat.active_workspace().jobs.clone()),
        (
            Some((
                "bash".to_owned(),
                vec!["-c".to_owned(), "echo end".to_owned()]
            )),
            vec![id],
        ),
    );
}

#[test]
fn ctrl_enter_on_an_action_command_runs_it_as_enter_does() {
    let mut h = TestHarness::default();
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/work");
    job_entered(&mut h, "pwd");

    assert_eq!(
        (
            h.stoat.pending_message.as_deref(),
            h.stoat.active_workspace().jobs.clone()
        ),
        (Some("Current working directory is /work"), Vec::new()),
    );
}

/// A `notify` command runs on a worker with no terminal, so it starts no
/// Cmd and no Job.
#[test]
fn ctrl_enter_on_a_notify_command_starts_no_job() {
    let mut h = loaded(r#"command note { run = shell("echo hi"); output = notify; }"#);
    job_entered(&mut h, "note");
    h.settle();

    let ws = h.stoat.active_workspace();
    let shell: Vec<String> = h
        .fake_shell
        .invocations()
        .into_iter()
        .map(|run| run.cmd)
        .collect();
    assert_eq!(
        (shell, ws.jobs.clone(), ws.cmds.len()),
        (vec!["echo hi".to_owned()], Vec::new(), 0),
    );
}

/// A program that needs a full terminal hands off to its terminal tab as
/// it does on `Enter`, and its Stub stays on a Run pane's stack.
#[test]
fn ctrl_enter_on_a_listed_program_hands_off_as_enter_does() {
    let mut h = TestHarness::default();
    job_entered(&mut h, "run htop");

    let ws = h.stoat.active_workspace();
    let stubs: Vec<bool> = ws
        .runs
        .values()
        .flat_map(|run| run.blocks.iter())
        .map(|id| ws.cmds[*id].handoff.is_some())
        .collect();
    let terminal = matches!(ws.panes.pane(ws.panes.focus()).view, View::Terminal(_));
    assert_eq!(
        (
            ws.jobs.clone(),
            stubs,
            (ws.tabs.len(), ws.active_tab, terminal)
        ),
        (Vec::new(), vec![true], (2, 1, true)),
    );
}

#[test]
fn the_job_submit_flag_is_clear_after_each_submit() {
    let mut h = loaded(HELLO);
    job_entered(&mut h, "hello");
    let flag = h.stoat.job_submit;
    entered(&mut h, "hello");

    assert_eq!(
        (
            flag,
            active_modal(&h.stoat),
            h.stoat.active_workspace().jobs.len()
        ),
        (false, Some(ActiveModal::RunBlock), 1),
    );
}

/// `ctrl-c` interrupts the running Cmd of the Run Block, marks the run as
/// one that the user stopped, and leaves the block open.
#[test]
fn ctrl_c_interrupts_a_running_block_and_leaves_it_open() {
    let mut h = loaded(HELLO);
    let session = entered(&mut h, "hello");
    h.type_keys("ctrl-c");
    assert_eq!(
        (
            session.sent_bytes(),
            active_modal(&h.stoat),
            h.stoat.active_workspace().cmds[block_cmd(&h)].stopped,
        ),
        (vec![vec![0x03]], Some(ActiveModal::RunBlock), true),
    );
}

#[test]
fn ctrl_c_closes_a_finished_block() {
    let mut h = loaded(HELLO);
    entered(&mut h, "hello");
    let cmd = block_cmd(&h);
    h.inject_cmd_done(cmd, 0);
    h.type_keys("ctrl-c");
    assert_eq!(
        (
            h.stoat.command_palette.is_none(),
            h.stoat.active_workspace().cmds.contains_key(cmd)
        ),
        (true, false),
    );
}

#[test]
fn escape_on_a_finished_block_drops_the_cmd() {
    let mut h = loaded(HELLO);
    entered(&mut h, "hello");
    h.inject_cmd_done(block_cmd(&h), 0);
    h.type_keys("escape");

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            h.stoat.command_palette.is_none(),
            ws.cmds.len(),
            ws.runs.len()
        ),
        (true, 0, 0),
    );
}

/// The palette's input stays in normal mode under the Run Block, so typed
/// keys change neither its text nor the buffer behind the palette.
#[test]
fn typing_changes_nothing_while_the_block_shows() {
    let mut h = loaded(HELLO);
    editor::seed_focused_buffer(&mut h.stoat, "behind\n");
    let behind = {
        let ws = h.stoat.active_workspace();
        let View::Editor(editor_id) = ws.panes.pane(ws.panes.focus()).view else {
            panic!("the focused pane shows an editor");
        };
        ws.editors[editor_id].buffer_id
    };
    entered(&mut h, "hello");
    h.type_keys("i a b x d d");

    let input = h
        .stoat
        .command_palette
        .as_ref()
        .expect("the palette is open")
        .input
        .text(h.stoat.active_workspace());
    assert_eq!(
        (input, editor::buffer_text(&h.stoat, behind)),
        ("hello".to_owned(), "behind\n".to_owned()),
    );
}

/// Enter on a finished Line Cmd closes the palette and shows its output,
/// the shell row and the program's rows, in a scratch buffer in the pane
/// behind.
#[test]
fn enter_opens_a_finished_line_cmd_s_output_in_a_buffer() {
    let mut h = loaded(HELLO);
    entered(&mut h, "hello");
    let cmd = block_cmd(&h);
    h.inject_cmd_output(cmd, b"hi\r\n");
    h.inject_cmd_done(cmd, 0);
    h.type_keys("enter");

    let shown = {
        let ws = h.stoat.active_workspace();
        let View::Editor(editor_id) = ws.panes.pane(ws.panes.focus()).view else {
            panic!("the focused pane shows an editor");
        };
        ws.editors[editor_id].buffer_id
    };
    assert_eq!(
        (
            h.stoat.command_palette.is_none(),
            editor::buffer_text(&h.stoat, shown)
        ),
        (true, "echo hi\nhi".to_owned()),
    );
}

/// Enter on a finished `cargo test` Cmd with a located failure closes the
/// palette and opens the failure's file at its line and column.
#[test]
fn enter_goes_to_the_failure_of_a_finished_cargo_test() {
    let mut h = loaded(r#"command t { run = shell("cargo test"); }"#);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/work");
    h.seed_fixture(CHROME, format!("{}\n", "x".repeat(20)).repeat(500));
    entered(&mut h, "t");
    let cmd = block_cmd(&h);
    h.inject_cmd_output(cmd, ONE_FAILURE.as_bytes());
    h.inject_cmd_done(cmd, 101);
    h.type_keys("enter");

    let point = editor::focused_cursor_point(&mut h.stoat);
    assert_eq!(
        (
            h.stoat.command_palette.is_none(),
            editor::focused_buffer_path(&h.stoat),
            (point.row, point.column),
        ),
        (true, PathBuf::from(CHROME), (411, 8)),
    );
}

/// A `block` command that runs with no palette open puts its Cmd on a Run
/// pane's stack.
#[test]
fn a_block_command_with_no_palette_joins_the_run_pane() {
    let mut h = loaded(HELLO);
    let command = h.stoat.commands.get("hello").expect("hello loads").clone();
    action_handlers::user_command::start(&mut h.stoat, &command, Vec::new(), "hello");

    let ws = h.stoat.active_workspace();
    let stacked: Vec<&str> = run_stacks(&h)
        .iter()
        .flat_map(|(_, stack)| stack.iter().map(|id| ws.cmds[*id].command.as_str()))
        .collect();
    assert_eq!(
        (h.stoat.command_palette.is_none(), stacked),
        (true, vec!["hello"])
    );
}

/// `t` flips the Run Block's finished `cargo test` Cmd between its report
/// and its raw output.
#[test]
fn t_flips_the_run_block_between_its_report_and_its_output() {
    let mut h = loaded(r#"command t { run = shell("cargo test"); }"#);
    entered(&mut h, "t");
    let cmd = block_cmd(&h);
    h.inject_cmd_output(cmd, ONE_FAILURE.as_bytes());
    h.inject_cmd_done(cmd, 101);
    let shows_report =
        |h: &TestHarness| h.stoat.active_workspace().cmds[cmd].report_rows().is_some();

    let report = shows_report(&h);
    h.type_keys("t");
    let raw = shows_report(&h);
    h.type_keys("t");
    assert_eq!([report, raw, shows_report(&h)], [true, false, true]);
}

/// Output of the Run Block's Cmd marks the frame dirty, and the running
/// Cmd keeps the tick armed, as a Cmd of a Run pane on show does.
#[test]
fn the_run_block_s_output_repaints_and_its_cmd_ticks() {
    let mut h = loaded(HELLO);
    entered(&mut h, "hello");
    h.snapshot();
    let ticking = h.stoat.cmd_tick.is_some();

    let cmd = block_cmd(&h);
    h.stoat.pty_dirty = false;
    h.stoat.handle_pty_notification(PtyNotification::CmdOutput {
        workspace: h.stoat.active_workspace,
        cmd,
        run: h.stoat.active_workspace().cmds[cmd].run_count,
        data: b"one\r\n".to_vec(),
    });
    assert_eq!((ticking, h.stoat.pty_dirty), (true, true));
}

/// A line that Up recalls and Enter runs shows its Run Block, and the
/// history walk ends.
#[test]
fn a_recalled_line_that_runs_ends_the_history_walk() {
    let mut h = loaded(HELLO);
    entered(&mut h, "hello");
    h.inject_cmd_done(block_cmd(&h), 0);
    h.type_keys("escape");

    typed(&mut h, "");
    h.type_keys("up");
    let recalled = h.stoat.active_workspace().palette_history.is_walking();
    h.type_keys("enter");
    assert_eq!(
        (
            recalled,
            h.stoat.run_block_cmd().is_some(),
            h.stoat.active_workspace().palette_history.is_walking(),
        ),
        (true, true, false),
    );
}

#[test]
fn revision_candidates_list_branches_then_head_history() {
    let h = TestHarness::default();
    h.fake_git()
        .add_repo("/repo")
        .commit("c1", &[])
        .commit_with_parent_message("c2", "c1", "chore: tweak a", &[])
        .branch("main", "c2")
        .branch("feature", "c1")
        .remote_branch("origin/topic", "c1")
        .remote_branch("origin/alpha", "c1")
        .set_head_branch("main");
    h.fake_git().add_repo("/bare").branch("main", "c9");

    assert_eq!(
        revision_candidates(&h.stoat, Path::new("/repo")),
        [
            "main",
            "feature",
            "origin/alpha",
            "origin/topic",
            "c2 chore: tweak a",
            "c1 commit c1",
        ]
        .map(PathBuf::from),
    );
    assert_eq!(
        revision_candidates(&h.stoat, Path::new("/bare")),
        [PathBuf::from("main")],
        "a HEAD that names no commit leaves the branches alone",
    );
}
