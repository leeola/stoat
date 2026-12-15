use ratatui::style::Color;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use stoat::{
    EventLoop, action_handlers,
    action_handlers::user_command::pump,
    app::{MessageKind, UpdateEffect},
    cli_spec,
    cli_spec::JJ_FISH,
    host::FakeTerminalSession,
    location_picker::LocationEntry,
    pane::{DockPanel, DockSide, DockVisibility, FocusTarget, PaneId, View},
    run::{
        CmdId, PtyNotification, RunId,
        kind::{CargoKind, RunKind},
    },
    test_fixture::user_command_run::{output, ran},
    test_harness::TestHarness,
    theme::scope,
    user_command::run::{CommandEvent, LoadedCli, load_cli},
    window::MAIN_WINDOW_NAME,
};
use stoat_host::{FakeShell, FakeShellInvocation};

/// The user command `greet`, which takes one argument and reports its
/// output in a status message.
const GREET: &str = r#"command greet { doc = "say hello"; arg who = text; run = shell("echo hello {who}"); output = notify; }"#;

/// A harness rooted at `/repo` with the user config `source` loaded.
fn loaded(source: &str) -> TestHarness {
    let mut h = TestHarness::default();
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");
    h.stoat.reload_user_config(source);
    h
}

/// Open the palette, type `line`, press Enter, and settle the run.
///
/// The palette opens through its action, so a mode with no `:` binding
/// opens it too.
fn submit(h: &mut TestHarness, line: &str) {
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCommandPalette);
    h.type_text(line);
    h.type_keys("enter");
    h.settle();
}

/// The status message and its kind.
fn message(h: &TestHarness) -> (Option<&str>, MessageKind) {
    (
        h.stoat.pending_message.as_deref(),
        h.stoat.pending_message_kind,
    )
}

/// The lines that the fake shell ran, in order.
fn shell_lines(h: &TestHarness) -> Vec<String> {
    h.fake_shell
        .invocations()
        .into_iter()
        .map(|run| run.cmd)
        .collect()
}

/// The program and the arguments of the last spawn of the fake terminal
/// host.
fn last_spawn(h: &TestHarness) -> Option<(String, Vec<String>)> {
    h.fake_terminal_host()
        .spawns()
        .last()
        .map(|spawn| (spawn.program.clone(), spawn.args.clone()))
}

/// The program and the arguments of a `bash -c` of `line`.
fn bash(line: &str) -> (String, Vec<String>) {
    ("bash".to_owned(), vec!["-c".to_owned(), line.to_owned()])
}

#[test]
fn a_notify_command_runs_its_line_and_shows_the_first_output_line() {
    let mut h = loaded(GREET);
    h.fake_shell.set_response(
        "echo hello 'big world'",
        output(b"hello big world\nsecond line\n", b"", 0),
    );
    submit(&mut h, "greet big world");

    assert_eq!(
        (
            h.fake_shell.invocations(),
            message(&h),
            h.stoat.command_palette.is_none(),
            h.stoat.active_workspace().palette_history.entries(),
        ),
        (
            vec![FakeShellInvocation {
                cmd: "echo hello 'big world'".to_owned(),
                stdin: Vec::new(),
                cwd: Some(PathBuf::from("/repo")),
                env: vec![("TERM".to_owned(), Some("dumb".to_owned()))],
            }],
            (Some("hello big world"), MessageKind::Success),
            true,
            &["greet big world".to_owned()][..],
        ),
    );
}

/// A failure names the first line of stderr that holds text and the exit
/// code. A step with no such line names the exit code alone.
#[test]
fn a_failed_notify_command_shows_its_first_stderr_line_and_exit_code() {
    let mut h = loaded(GREET);
    h.fake_shell
        .set_response("echo hello x", output(b"", b"\nboom\nmore\n", 2));
    h.fake_shell
        .set_response("echo hello y", output(b"out\n", b"", 3));
    submit(&mut h, "greet x");
    let boom = {
        let (text, kind) = message(&h);
        (text.map(str::to_owned), kind)
    };
    submit(&mut h, "greet y");

    assert_eq!(
        (boom, message(&h)),
        (
            (Some("greet: boom (exit 2)".to_owned()), MessageKind::Alert),
            (Some("greet: exit 3"), MessageKind::Alert),
        ),
    );
}

#[test]
fn a_notify_command_with_no_output_reports_its_name_and_done() {
    let mut h = loaded(GREET);
    h.fake_shell
        .set_response("echo hello x", output(b"\n  \n", b"", 0));
    submit(&mut h, "greet x");
    assert_eq!(message(&h), (Some("greet done"), MessageKind::Success));
}

/// A `notify` run that ends on an action shows the action's message and no
/// message of its own.
#[test]
fn a_notify_run_that_ends_on_an_action_shows_no_message_of_its_own() {
    let mut h =
        loaded(r#"command say { arg what = text; run = Notify("{what}"); output = notify; }"#);
    submit(&mut h, "say hi");
    assert_eq!(message(&h), (Some("hi"), MessageKind::Info));
}

#[test]
fn an_action_step_dispatches_with_its_placeholders_filled() {
    let mut h = loaded(r#"command say { arg what = text; run = Notify("{what} done"); }"#);
    submit(&mut h, "say hi there");
    assert_eq!(
        (message(&h), h.fake_shell.invocations()),
        ((Some("hi there done"), MessageKind::Info), Vec::new()),
    );
}

/// A `file` or `dir` value that starts with `~/` runs with the home
/// directory in place of the `~`. A `text` value stays as typed.
#[test]
fn a_home_relative_file_value_takes_the_home_directory() {
    let mut h = loaded(concat!(
        "command catnote { arg path = file; arg place = dir; arg note = text; ",
        "run = shell(\"cat {path} {place} {note}\"); output = notify; }",
    ));
    h.fake_env().set("HOME", "/home/tester");
    submit(&mut h, "catnote ~/a.txt ~/docs ~/x");
    assert_eq!(
        shell_lines(&h),
        ["cat /home/tester/a.txt /home/tester/docs '~/x'"]
    );
}

/// The user command `title`, whose message defaults to the summary of the
/// newest commit.
const TITLE: &str = r#"command title { arg message = text(default: git.last_subject); run = shell("echo {message}"); output = notify; }"#;

/// The default fills an argument left empty, from the bare name and from
/// a name with an empty tail. The history records no empty value.
#[test]
fn a_literal_default_fills_an_empty_argument() {
    let mut h = loaded(
        r#"command say { arg what = text(default: "hi"); run = shell("echo {what}"); output = notify; }"#,
    );
    submit(&mut h, "say");
    submit(&mut h, "say ");
    submit(&mut h, "say yo");
    assert_eq!(
        (
            shell_lines(&h),
            h.stoat.active_workspace().palette_history.entries(),
        ),
        (
            vec![
                "echo hi".to_owned(),
                "echo hi".to_owned(),
                "echo yo".to_owned()
            ],
            &["say".to_owned(), "say yo".to_owned()][..],
        ),
    );
}

#[test]
fn git_last_subject_reads_the_newest_commit_summary() {
    let mut h = loaded(TITLE);
    h.seed_linear_history(
        "/repo",
        &[
            ("a1b2c3d4", "add the lexer", &[("a.rs", "1\n")]),
            ("b2c3d4e5", "fix the parser", &[("a.rs", "2\n")]),
        ],
    );
    submit(&mut h, "title");
    assert_eq!(shell_lines(&h), ["echo 'fix the parser'"]);
}

/// The selection, the file, and the line come from the editor of the
/// focused pane. The line is the cursor's, which a forward selection draws
/// on its last char. So the whole second line selected reads line 2,
/// although its head stands at the start of line 3.
#[test]
fn selection_file_and_line_read_the_pane_under_the_palette() {
    let mut h = loaded(concat!(
        "command ctx { arg s = text(default: selection); arg f = text(default: file); ",
        "arg l = text(default: line); run = shell(\"echo {s} {f} {l}\"); output = notify; }\n",
        "command atline { arg l = text(default: line); run = shell(\"echo {l}\"); output = notify; }",
    ));
    h.fake_fs()
        .insert_file("/repo/src/a.rs", "one\ntwo\nthree\n");
    h.open_file(Path::new("/repo/src/a.rs"));
    h.type_keys("j m i w");
    submit(&mut h, "ctx");
    h.type_keys("x");
    submit(&mut h, "atline");
    assert_eq!(shell_lines(&h), ["echo two src/a.rs 2", "echo 2"]);
}

/// With no repository, `git.last_subject` reads as the empty string.
#[test]
fn a_context_value_with_nothing_to_read_is_empty() {
    let mut h = loaded(TITLE);
    submit(&mut h, "title");
    assert_eq!(shell_lines(&h), ["echo ''"]);
}

#[test]
fn a_command_with_no_argument_runs_from_its_bare_name() {
    let mut h = loaded(r#"command hi { run = Notify("hello"); }"#);
    submit(&mut h, "hi");
    assert_eq!(message(&h), (Some("hello"), MessageKind::Info));
}

/// The user command `catlog`, which opens its output in a scratch buffer.
const DUMP: &str = r#"command catlog { run = shell("cat log"); output = buffer; }"#;

/// The user command `check`, which runs its line in a Run pane.
const CHECK: &str = r#"command check { run = shell("make test"); output = run_pane; }"#;

#[test]
fn a_buffer_command_opens_its_output_in_a_clean_scratch_buffer() {
    let mut h = loaded(DUMP);
    h.fake_shell
        .set_response("cat log", output(b"a\nb\n", b"", 0));
    submit(&mut h, "catlog");

    let (buffer, cursor) = h.stoat.focused_cursor_pos().expect("an editor has focus");
    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            h.buffer_text(buffer),
            ws.buffers.path_for(buffer).map(Path::to_path_buf),
            ws.buffers
                .dirty_buffers()
                .iter()
                .map(|dirty| dirty.id)
                .collect::<Vec<_>>(),
            cursor,
        ),
        ("a\nb\n".to_owned(), None, Vec::new(), 0),
    );
}

#[test]
fn a_failed_buffer_command_opens_no_buffer() {
    let mut h = loaded(DUMP);
    h.fake_shell
        .set_response("cat log", output(b"", b"no log\n", 1));
    let before = h.stoat.focused_cursor_pos().map(|(buffer, _)| buffer);
    submit(&mut h, "catlog");

    let after = h.stoat.focused_cursor_pos().map(|(buffer, _)| buffer);
    assert_eq!(
        (after, message(&h)),
        (
            before,
            (Some("catlog: no log (exit 1)"), MessageKind::Alert)
        ),
    );
}

/// The command's Cmd joins the stack of a Run pane that splits the editor
/// pane downward, with its line, its shell text, and its Source Tag, and
/// the editor pane keeps the focus.
#[test]
fn a_run_pane_command_opens_a_run_pane_and_keeps_the_focus() {
    let mut h = loaded(CHECK);
    let editor_pane = h.stoat.active_workspace().panes.focus();
    submit(&mut h, "check");

    let ws = h.stoat.active_workspace();
    let shown: Vec<(PaneId, RunId)> = ws
        .panes
        .split_panes()
        .filter_map(|(pane, shown)| match shown.view {
            View::Run(run) => Some((pane, run)),
            _ => None,
        })
        .collect();
    let [(run_pane, run)] = shown[..] else {
        panic!("one Run pane, not {}", shown.len());
    };
    let (above, below) = (
        ws.panes.pane(editor_pane).area,
        ws.panes.pane(run_pane).area,
    );
    let stack: Vec<_> = ws.runs[run]
        .blocks
        .iter()
        .map(|id| {
            let cmd = &ws.cmds[*id];
            (
                cmd.command.as_str(),
                cmd.shell.as_deref(),
                cmd.source.map(|(label, _)| label),
            )
        })
        .collect();
    assert_eq!(
        (
            ws.panes.focus() == editor_pane,
            (below.x, below.y > above.y),
            stack,
            last_spawn(&h),
            h.fake_shell.invocations(),
        ),
        (
            true,
            (above.x, true),
            vec![("check", Some("make test"), Some("config"))],
            Some(bash("make test")),
            Vec::new()
        ),
    );
}

/// A Run pane on show takes the Cmd onto its stack, no second run opens,
/// and the focus stays on the editor pane.
#[test]
fn a_run_pane_command_uses_the_run_pane_on_show() {
    let mut h = loaded(CHECK);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenRun);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusLeft);
    let editor_pane = h.stoat.active_workspace().panes.focus();
    submit(&mut h, "check");

    let ws = h.stoat.active_workspace();
    let stacks: Vec<Vec<&str>> = ws
        .runs
        .values()
        .map(|run| {
            run.blocks
                .iter()
                .map(|id| ws.cmds[*id].command.as_str())
                .collect()
        })
        .collect();
    assert_eq!(
        (stacks, ws.panes.focus() == editor_pane, last_spawn(&h)),
        (vec![vec!["check"]], true, Some(bash("make test"))),
    );
}

/// A Run pane command leaves the focus in the dock that held it.
#[test]
fn a_run_pane_command_leaves_the_focus_in_a_dock() {
    let mut h = loaded(CHECK);
    let ws = h.stoat.active_workspace_mut();
    let dock = ws.docks.insert(DockPanel {
        view: View::Label("dock".into()),
        side: DockSide::Right,
        visibility: DockVisibility::Open { width: 10 },
        default_width: 10,
        window: MAIN_WINDOW_NAME.to_owned(),
        area: Default::default(),
    });
    ws.focus = FocusTarget::Dock(dock);
    submit(&mut h, "check");

    let ws = h.stoat.active_workspace();
    let stacked: usize = ws.runs.values().map(|run| run.blocks.len()).sum();
    assert_eq!((ws.focus, stacked), (FocusTarget::Dock(dock), 1));
}

/// The user command `ship` under the output `output`, which tests, pushes,
/// and opens a pull request titled after the newest commit, and then says
/// so.
fn ship(output: &str) -> String {
    format!(
        "command ship {{ arg message = text(default: git.last_subject); \
         run = [shell(\"cargo test\"), shell(\"git push -u origin HEAD\"), \
         shell(\"gh pr create --fill --title {{message}}\"), Notify(\"shipped\")]; \
         output = {output}; }}"
    )
}

/// The step texts of [`ship`] for the newest commit `fix the parser`.
const SHIP_STEPS: [&str; 3] = [
    "cargo test",
    "git push -u origin HEAD",
    "gh pr create --fill --title 'fix the parser'",
];

/// A harness with [`ship`] under `output` loaded over a repository whose
/// newest commit reads `fix the parser`.
fn ship_harness(output: &str) -> TestHarness {
    let h = loaded(&ship(output));
    h.seed_linear_history(
        "/repo",
        &[("a1b2c3d4", "fix the parser", &[("a.rs", "1\n")])],
    );
    h
}

/// The user command `mid` under the output `output`, whose action step
/// stands between two shell steps.
fn mid(output: &str) -> String {
    format!(
        "command mid {{ run = [shell(\"true\"), Notify(\"half\"), shell(\"echo end\")]; \
         output = {output}; }}"
    )
}

/// Queue a session of the fake terminal host of `h` for each of the next
/// `count` spawns, in order.
fn queue_sessions(h: &TestHarness, count: usize) -> Vec<Arc<FakeTerminalSession>> {
    (0..count)
        .map(|_| {
            let session = Arc::new(FakeTerminalSession::new());
            h.fake_terminal_host().push_session(session.clone());
            session
        })
        .collect()
}

/// The program and the arguments of each spawn of the fake terminal host,
/// in order.
fn spawns(h: &TestHarness) -> Vec<(String, Vec<String>)> {
    h.fake_terminal_host()
        .spawns()
        .into_iter()
        .map(|spawn| (spawn.program, spawn.args))
        .collect()
}

/// The one Cmd of the store of the active workspace.
fn only_cmd(h: &TestHarness) -> CmdId {
    let ids: Vec<CmdId> = h.stoat.active_workspace().cmds.keys().collect();
    let [id] = ids[..] else {
        panic!("one Cmd, not {}", ids.len());
    };
    id
}

/// A script under `run_pane` is one Cmd on a Run pane's stack. Each shell
/// step spawns once the step before it exits 0, under a row of its text in
/// the muted color, and the last action shows its message once the last
/// shell step ends.
#[test]
fn a_script_runs_its_steps_as_one_cmd() {
    let mut h = ship_harness("run_pane");
    let sessions = queue_sessions(&h, 3);
    submit(&mut h, "ship");
    let mut spawned = vec![spawns(&h).len()];
    for session in &sessions {
        session.finish(0);
        h.settle();
        spawned.push(spawns(&h).len());
    }

    let cmd = only_cmd(&h);
    let ws = h.stoat.active_workspace();
    let block = &ws.cmds[cmd];
    let stacked: Vec<CmdId> = ws
        .runs
        .values()
        .flat_map(|run| run.blocks.clone())
        .collect();
    let rows: Vec<Vec<(char, Option<Color>)>> = (0..SHIP_STEPS.len())
        .map(|row| {
            block
                .grid
                .row(row)
                .iter()
                .map(|cell| (cell.ch, cell.fg))
                .collect()
        })
        .collect();
    let muted = h.stoat.theme.get(scope::UI_TEXT_MUTED).fg;
    assert_eq!(
        (
            (
                stacked,
                block.command.as_str(),
                block.source.map(|(label, _)| label)
            ),
            (spawned, spawns(&h)),
            message(&h),
            (block.finished, block.exit_status, block.run_count),
            rows,
            h.fake_shell.invocations(),
        ),
        (
            (vec![cmd], "ship", Some("script")),
            (vec![1, 2, 3, 3], SHIP_STEPS.map(bash).to_vec()),
            (Some("shipped"), MessageKind::Info),
            (true, Some(0), 1),
            SHIP_STEPS
                .map(|text| text.chars().map(|ch| (ch, muted)).collect())
                .to_vec(),
            Vec::new(),
        ),
    );
}

/// A step that exits 1 ends the Cmd with that status, and no later step
/// runs, so the closing action shows no message.
#[test]
fn a_failed_step_ends_the_cmd_and_no_later_step_runs() {
    let mut h = ship_harness("run_pane");
    let sessions = queue_sessions(&h, 2);
    h.stoat.pending_message = None;
    submit(&mut h, "ship");
    sessions[0].finish(0);
    h.settle();
    sessions[1].finish(1);
    h.settle();

    let cmd = only_cmd(&h);
    assert_eq!(
        (
            spawns(&h).len(),
            h.cmd_status(cmd),
            h.stoat.pending_message.as_deref()
        ),
        (2, "script \u{2717} exit 1 0ms".to_owned(), None),
    );
}

/// An action step between two shell steps dispatches once the first one
/// exits 0, and the second one spawns after it. The palette's Run Block
/// holds the Cmd.
#[test]
fn an_action_step_dispatches_between_two_shell_steps() {
    let mut h = loaded(&mid("block"));
    let sessions = queue_sessions(&h, 2);
    submit(&mut h, "mid");
    let shown = h.stoat.run_block_cmd();
    sessions[0].finish(0);
    h.settle();

    assert_eq!(
        (shown, h.stoat.pending_message.as_deref(), last_spawn(&h)),
        (Some(only_cmd(&h)), Some("half"), Some(bash("echo end"))),
    );
}

/// A leading action step dispatches as the run starts, and the shell step
/// after it spawns.
#[test]
fn a_leading_action_step_runs_before_the_first_process() {
    let mut h =
        loaded(r#"command lead { run = [Notify("first"), shell("make")]; output = run_pane; }"#);
    submit(&mut h, "lead");

    let cmd = only_cmd(&h);
    assert_eq!(
        (
            h.stoat.pending_message.as_deref(),
            spawns(&h),
            h.stoat.active_workspace().cmds[cmd].step,
        ),
        (Some("first"), vec![bash("make")], 1),
    );
}

/// `Ctrl-r` on a finished script's block starts a second run from the
/// first step.
#[test]
fn ctrl_r_runs_every_step_again() {
    let mut h = ship_harness("run_pane");
    let sessions = queue_sessions(&h, 4);
    submit(&mut h, "ship");
    for session in &sessions[..3] {
        session.finish(0);
        h.settle();
    }
    action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusDown);
    h.type_keys("ctrl-r");

    let block = &h.stoat.active_workspace().cmds[only_cmd(&h)];
    assert_eq!(
        (
            spawns(&h).len(),
            last_spawn(&h),
            (block.run_count, block.step, block.finished),
        ),
        (4, Some(bash("cargo test")), (2, 0, false)),
    );
}

/// The first step exits 0 after another workspace became active, so the
/// action step after it does not run, and the Cmd ends with the line that
/// says why.
#[test]
fn an_action_step_stops_when_its_workspace_is_not_on_screen() {
    let mut h = loaded(&mid("run_pane"));
    let sessions = queue_sessions(&h, 1);
    h.stoat.pending_message = None;
    submit(&mut h, "mid");
    let (home, cmd) = (h.stoat.active_workspace, only_cmd(&h));
    let other = h.create_workspace();
    h.set_active_workspace(other);
    sessions[0].finish(0);
    h.settle();

    let block = &h.stoat.workspaces[home].cmds[cmd];
    assert_eq!(
        (
            (block.error.as_deref(), block.exit_status, block.finished),
            h.stoat.pending_message.as_deref(),
            spawns(&h).len(),
        ),
        (
            (Some("stopped, the workspace changed"), None, true),
            None,
            1
        ),
    );
}

/// A step whose output asks for the alternate screen hands off and ends
/// the plan, so the step after it does not run when its process exits 0.
#[test]
fn a_step_that_hands_off_ends_the_plan() {
    let mut h = loaded(
        r#"command tui { run = [shell("mytui"), shell("echo after")]; output = run_pane; }"#,
    );
    submit(&mut h, "tui");
    let cmd = only_cmd(&h);
    h.inject_cmd_output(cmd, b"\x1b[?1049h");
    h.inject_cmd_done(cmd, 0);

    let block = &h.stoat.active_workspace().cmds[cmd];
    assert_eq!(
        (spawns(&h), block.finished, block.step),
        (vec![bash("mytui"), bash("mytui")], true, 0),
    );
}

/// A script keeps the kind of a plain line when it runs again, though its
/// last step reads as a test run.
#[test]
fn a_script_keeps_its_line_kind_when_it_runs_again() {
    let mut h = loaded(
        r#"command chk { run = [shell("cargo fmt"), shell("cargo test")]; output = run_pane; }"#,
    );
    submit(&mut h, "chk");
    let cmd = only_cmd(&h);
    h.inject_cmd_done(cmd, 0);
    h.inject_cmd_done(cmd, 0);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusDown);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::RunAgain);

    let block = &h.stoat.active_workspace().cmds[cmd];
    assert_eq!((block.run_count, block.kind), (2, RunKind::Line));
}

/// A plan of one `cargo test` step keeps the report kind of its text, and
/// a plan of several steps reads as a plain line.
#[test]
fn a_plan_of_one_cargo_step_keeps_its_report_kind() {
    let kind = |source: &str, line: &str| {
        let mut h = loaded(source);
        submit(&mut h, line);
        h.stoat.active_workspace().cmds[only_cmd(&h)].kind
    };
    assert_eq!(
        [
            kind(r#"command t { run = shell("cargo test"); }"#, "t"),
            kind(&ship("run_pane"), "ship"),
        ],
        [RunKind::Parsed(CargoKind::Test), RunKind::Line],
    );
}

/// A script of action steps alone dispatches them and starts no Cmd.
#[test]
fn a_run_of_action_steps_alone_starts_no_cmd() {
    let mut h = loaded(r#"command hi { run = [Notify("hi")]; output = run_pane; }"#);
    submit(&mut h, "hi");

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            h.stoat.pending_message.as_deref(),
            ws.cmds.len(),
            ws.runs.len()
        ),
        (Some("hi"), 0, 0),
    );
}

/// An action step whose effect is Quit quits wherever the run reaches it.
/// That holds as the run starts, after a shell step exits 0, and as a run
/// again starts.
#[test]
fn an_action_step_that_quits_quits() {
    let mut h = loaded(concat!(
        "command bye { run = [ForceQuitAll(), shell(\"true\"), ForceQuitAll()]; ",
        "output = run_pane; }",
    ));
    let command = h.stoat.commands.get("bye").cloned().expect("bye loads");
    let started = action_handlers::user_command::start(&mut h.stoat, &command, Vec::new(), "bye");
    let cmd = only_cmd(&h);
    let exited = h.stoat.handle_pty_notification(PtyNotification::CmdExited {
        workspace: h.stoat.active_workspace,
        cmd,
        run: 1,
        exit_status: Some(0),
    });
    action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusDown);
    let again = action_handlers::dispatch(&mut h.stoat, &stoat_action::RunAgain);

    assert_eq!([started, exited, again], [UpdateEffect::Quit; 3]);
}

/// The steps after the failed one do not run, and the run names the
/// failure.
#[test]
fn a_failed_step_stops_the_steps_after_it() {
    let mut h = ship_harness("notify");
    h.fake_shell
        .set_response("git push -u origin HEAD", output(b"", b"rejected\n", 1));
    submit(&mut h, "ship");
    assert_eq!(
        (
            shell_lines(&h),
            message(&h),
            h.stoat.active_workspace().runs.len()
        ),
        (
            vec![
                "cargo test".to_owned(),
                "git push -u origin HEAD".to_owned()
            ],
            (Some("ship: rejected (exit 1)"), MessageKind::Alert),
            0,
        ),
    );
}

#[test]
fn a_script_runs_every_step_in_order_and_its_last_action_has_the_last_word() {
    let mut h = ship_harness("notify");
    submit(&mut h, "ship");
    assert_eq!(
        (shell_lines(&h), message(&h)),
        (
            vec![
                "cargo test".to_owned(),
                "git push -u origin HEAD".to_owned(),
                "gh pr create --fill --title 'fix the parser'".to_owned(),
            ],
            (Some("shipped"), MessageKind::Info),
        ),
    );
}

/// The command `co`, which checks out a pull request, and `rv`, whose run
/// checks one out through `co` and then shows a message.
const CO_RV: &str = concat!(
    "command co { arg pr = text; run = shell(\"gh pr checkout {pr}\"); output = notify; }\n",
    "command rv { arg pr = same_as(co); run = [co, Notify(\"after\")]; output = notify; }",
);

#[test]
fn a_command_step_runs_with_the_caller_s_values() {
    let mut h = loaded(CO_RV);
    submit(&mut h, "rv 412");
    assert_eq!(
        (shell_lines(&h), message(&h)),
        (
            vec!["gh pr checkout 412".to_owned()],
            (Some("after"), MessageKind::Info)
        ),
    );
}

/// An argument of a step's command that the caller does not declare takes
/// that command's default.
#[test]
fn a_command_step_takes_its_own_default_for_an_argument_the_caller_lacks() {
    let mut h = loaded(concat!(
        "command hail { arg who = text(default: \"world\"); ",
        "run = shell(\"echo hello {who}\"); }\n",
        "command wave { run = [hail, Notify(\"waved\")]; output = notify; }",
    ));
    submit(&mut h, "wave");
    assert_eq!(
        (shell_lines(&h), message(&h)),
        (
            vec!["echo hello world".to_owned()],
            (Some("waved"), MessageKind::Info)
        ),
    );
}

#[test]
fn buffer_collects_the_stdout_of_every_shell_step() {
    let mut h = loaded(
        r#"command twologs { run = [shell("cat a.log"), shell("cat b.log")]; output = buffer; }"#,
    );
    h.fake_shell
        .set_response("cat a.log", output(b"a\n", b"", 0));
    h.fake_shell
        .set_response("cat b.log", output(b"b\n", b"", 0));
    submit(&mut h, "twologs");

    let (buffer, _) = h.stoat.focused_cursor_pos().expect("an editor has focus");
    assert_eq!(h.buffer_text(buffer), "a\nb\n");
}

/// A `buffer` command at the Run pane prompt opens its output in the
/// editor pane beside the Run pane, which takes the focus, and the Run
/// pane keeps its stack.
#[test]
fn a_buffer_command_at_the_run_prompt_opens_beside_the_run_pane() {
    let mut h = loaded(r#"command alog { run = shell("cat a.log"); output = buffer; }"#);
    h.fake_shell
        .set_response("cat a.log", output(b"a\n", b"", 0));
    let editor_pane = h.stoat.active_workspace().panes.focus();
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    let run = h.open_run();
    let cmd = h.submit_run("true").cmd;
    h.submit_run("alog");
    h.settle();

    let (buffer, _) = h.stoat.focused_cursor_pos().expect("an editor has focus");
    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            ws.panes.focus() == editor_pane,
            h.buffer_text(buffer),
            ws.runs[run].blocks.clone(),
        ),
        (true, "a\n".to_owned(), vec![cmd]),
    );
}

/// A `buffer` command opens its output in a focused pane that shows no Run
/// pane, a terminal's included, and the focus stays on that pane.
#[test]
fn a_buffer_command_over_a_terminal_opens_in_its_pane() {
    let mut h = loaded(r#"command alog { run = shell("cat a.log"); output = buffer; }"#);
    h.fake_shell
        .set_response("cat a.log", output(b"a\n", b"", 0));
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);
    let terminal_pane = h.stoat.active_workspace().panes.focus();
    submit(&mut h, "alog");

    let (buffer, _) = h.stoat.focused_cursor_pos().expect("an editor has focus");
    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            ws.panes.focus() == terminal_pane,
            ws.panes.split_panes().count(),
            h.buffer_text(buffer),
        ),
        (true, 1, "a\n".to_owned()),
    );
}

/// The shell step finishes after another workspace became active, so the
/// action after it does not run, and the run says why.
#[test]
fn an_action_step_does_not_run_after_the_workspace_changed() {
    let mut h =
        loaded(r#"command nap { run = [shell("sleep 1"), Notify("after")]; output = notify; }"#);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCommandPalette);
    h.type_text("nap");
    h.hold_blocking();
    h.type_keys("enter");
    h.settle();
    let other = h.create_workspace();
    h.set_active_workspace(other);
    h.run_held_blocking();
    h.settle();
    assert_eq!(
        (shell_lines(&h), message(&h)),
        (
            vec!["sleep 1".to_owned()],
            (
                Some("nap: stopped, the workspace changed"),
                MessageKind::Alert
            ),
        ),
    );
}

/// The user command `find`, which opens the locations that `rg` prints.
const FIND: &str =
    r#"command find { arg what = text; run = shell("rg -n {what}"); output = locations; }"#;

#[test]
fn a_locations_command_opens_the_location_picker() {
    let mut h = loaded(FIND);
    h.fake_fs()
        .insert_file("/repo/src/a.rs", "one\ntwo three\n");
    h.fake_shell.set_response(
        "rg -n three",
        output(b"src/a.rs:2:5:two three\nnoise\n", b"", 0),
    );
    submit(&mut h, "find three");

    let entries = h
        .stoat
        .location_picker
        .as_ref()
        .map(|picker| picker.entries().to_vec());
    assert_eq!(
        entries,
        Some(vec![LocationEntry {
            path: PathBuf::from("/repo/src/a.rs"),
            offset: 8,
            line: 2,
            column: 5,
            text: "two three".to_owned(),
            block: None,
        }]),
    );
}

/// A run from the palette that names no location becomes a finished Cmd on
/// a new Run pane under the editor pane, with no message and no picker.
/// The editor pane keeps the focus.
#[test]
fn a_locations_command_with_no_location_goes_to_a_run_pane() {
    let mut h = loaded(FIND);
    h.fake_shell.set_response("rg -n x", output(b"", b"", 1));
    let editor_pane = h.stoat.active_workspace().panes.focus();
    h.stoat.pending_message = None;
    submit(&mut h, "find x");

    let panes = run_panes(&h);
    let [(run_pane, run)] = panes[..] else {
        panic!("one Run pane, not {}", panes.len());
    };
    let ws = h.stoat.active_workspace();
    let stack: Vec<_> = ws.runs[run]
        .blocks
        .iter()
        .map(|id| {
            let cmd = &ws.cmds[*id];
            (
                cmd.command.as_str(),
                cmd.source.map(|(label, _)| label),
                (cmd.finished, cmd.exit_status),
                cmd.grid.rendered_line_count(),
            )
        })
        .collect();
    assert_eq!(
        (
            (
                h.stoat.pending_message.as_deref(),
                h.stoat.location_picker.is_none()
            ),
            (
                ws.panes.focus() == editor_pane,
                ws.panes.pane(run_pane).area.y > ws.panes.pane(editor_pane).area.y,
            ),
            stack,
        ),
        (
            (None, true),
            (true, true),
            vec![("find x", Some("config"), (true, Some(1)), 0)]
        ),
    );
}

/// A failed run from the palette that names no location shows its stdout
/// and then its stderr in its block on a Run pane, each line from the
/// left edge, and its status names its exit code.
#[test]
fn a_failed_locations_command_shows_its_stderr_in_a_run_pane() {
    let mut h = loaded(FIND);
    h.fake_shell.set_response(
        "rg -n three",
        output(b"no match here\n", b"rg: bad regex\n", 2),
    );
    submit(&mut h, "find three");

    let cmd = only_cmd(&h);
    let grid = &h.stoat.active_workspace().cmds[cmd].grid;
    let rows: Vec<String> = (0..grid.rendered_line_count())
        .map(|row| grid.text_in(0..usize::from(grid.width()), row..row + 1))
        .collect();
    assert_eq!(
        (rows, h.cmd_status(cmd)),
        (
            vec!["no match here".to_owned(), "rg: bad regex".to_owned()],
            "config \u{2717} exit 2 0ms".to_owned()
        ),
    );
}

/// `C-r` on the block of a worker run starts the command again on its own
/// PTY, as a `bash -c` of its shell line, and the second run's block shows
/// its matches.
#[test]
fn a_cmd_from_a_worker_run_runs_again_on_its_own_pty() {
    let mut h = loaded(FIND);
    h.fake_shell.set_response("rg -n x", output(b"", b"", 1));
    submit(&mut h, "find x");
    action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusDown);
    h.type_keys("ctrl-r");
    let spawned = last_spawn(&h);
    let cmd = only_cmd(&h);
    h.inject_cmd_output(cmd, b"src/a.rs:2:5:two three\r\n");
    h.inject_cmd_done(cmd, 0);

    assert_eq!(
        (spawned, h.cmd_status(cmd)),
        (
            Some(bash("rg -n x")),
            "config \u{2713} 1 match \u{b7} 0ms \u{b7} run 2".to_owned()
        ),
    );
}

/// From the palette a `locations` run goes on a worker and opens the
/// location picker, also over a focused Run pane.
#[test]
fn a_locations_command_from_the_palette_over_a_run_pane_opens_the_picker() {
    let mut h = loaded(FIND);
    h.fake_fs()
        .insert_file("/repo/src/a.rs", "one\ntwo three\n");
    h.fake_shell
        .set_response("rg -n three", output(b"src/a.rs:2:5:two three\n", b"", 0));
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenRun);
    submit(&mut h, "find three");

    assert_eq!(
        (
            shell_lines(&h),
            h.stoat
                .location_picker
                .as_ref()
                .map(|picker| picker.entries().len()),
            h.stoat.active_workspace().cmds.len(),
        ),
        (vec!["rg -n three".to_owned()], Some(1), 0),
    );
}

/// A run that starts with a dock in focus is not at a Run pane prompt, so
/// it goes on a worker, though the split focus shows a Run pane.
#[test]
fn a_locations_run_with_a_dock_in_focus_goes_on_a_worker() {
    let mut h = loaded(FIND);
    h.fake_shell.set_response("rg -n x", output(b"", b"", 1));
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenRun);
    let ws = h.stoat.active_workspace_mut();
    let dock = ws.docks.insert(DockPanel {
        view: View::Label("dock".into()),
        side: DockSide::Right,
        visibility: DockVisibility::Open { width: 10 },
        default_width: 10,
        window: MAIN_WINDOW_NAME.to_owned(),
        area: Default::default(),
    });
    ws.focus = FocusTarget::Dock(dock);
    let command = h.stoat.commands.get("find").cloned().expect("find loads");
    action_handlers::user_command::start(&mut h.stoat, &command, vec!["x".to_owned()], "find x");
    h.settle();

    assert_eq!(shell_lines(&h), vec!["rg -n x".to_owned()]);
}

/// A run that names no location after its workspace left the screen opens
/// no Run pane, and it says that it found none.
#[test]
fn a_run_whose_workspace_left_says_it_found_no_location() {
    let mut h = loaded(FIND);
    h.fake_shell.set_response("rg -n x", output(b"", b"", 1));
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCommandPalette);
    h.type_text("find x");
    h.hold_blocking();
    h.type_keys("enter");
    h.settle();
    let home = h.stoat.active_workspace;
    let other = h.create_workspace();
    h.set_active_workspace(other);
    h.run_held_blocking();
    h.settle();

    assert_eq!(
        (
            message(&h),
            h.stoat.workspaces[home].cmds.len(),
            h.stoat.active_workspace().cmds.len(),
        ),
        ((Some("no locations"), MessageKind::Info), 0, 0),
    );
}

/// The split panes of `h` that show a Run pane, each with its run.
fn run_panes(h: &TestHarness) -> Vec<(PaneId, RunId)> {
    h.stoat
        .active_workspace()
        .panes
        .split_panes()
        .filter_map(|(pane, shown)| match shown.view {
            View::Run(run) => Some((pane, run)),
            _ => None,
        })
        .collect()
}

/// A pick result of another run drops, because the palette's list belongs
/// to the run of its own generation.
#[test]
fn a_pick_result_of_another_generation_drops() {
    let mut h =
        loaded(r#"command peek { arg f = pick("ls"); run = shell("cat {f}"); output = notify; }"#);
    h.fake_shell.set_response("ls", output(b"x\n", b"", 0));
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCommandPalette);
    h.type_text("peek ");
    let _ = h.snapshot();
    h.settle();
    let labels = |h: &TestHarness| {
        let pick = h
            .stoat
            .command_palette
            .as_ref()
            .and_then(|palette| palette.pick.as_ref())
            .expect("a pick list");
        let labels: Vec<String> = pick.list.rows.iter().map(|row| row.label.clone()).collect();
        (pick.generation, labels)
    };
    let (generation, landed) = labels(&h);

    h.stoat
        .command_events
        .lock()
        .expect("command events mutex")
        .push(CommandEvent::PickList {
            generation: generation + 1,
            result: Ok(output(b"a\nb\n", b"", 0)),
        });
    pump(&mut h.stoat);
    assert_eq!(
        (landed, labels(&h).1),
        (vec!["x".to_owned()], vec!["x".to_owned()])
    );
}

/// A run whose locations name no file that reads says so, as a run with
/// no location does.
#[test]
fn a_locations_command_whose_files_do_not_read_says_so() {
    let mut h = loaded(FIND);
    h.fake_shell
        .set_response("rg -n three", output(b"src/gone.rs:1:1:three\n", b"", 0));
    submit(&mut h, "find three");
    assert_eq!(
        (message(&h), h.stoat.location_picker.is_none()),
        ((Some("no locations"), MessageKind::Info), true),
    );
}

/// The `cli` command `rg`, which opens the locations that `rg` prints.
const RG: &str = r#"command rg = cli("rg", output: locations);"#;

#[test]
fn a_wrap_command_runs_the_tool_with_the_typed_tail() {
    let mut h = loaded(RG);
    h.fake_fs()
        .insert_file("/repo/src/a.rs", "one\ntwo three\n");
    h.fake_shell.set_response(
        "rg -n three src",
        output(b"src/a.rs:2:5:two three\n", b"", 0),
    );
    submit(&mut h, "rg -n three src");

    let entries = h
        .stoat
        .location_picker
        .as_ref()
        .map(|picker| picker.entries().to_vec());
    assert_eq!(
        (shell_lines(&h), entries),
        (
            vec![
                "rg --help".to_owned(),
                "rg --version".to_owned(),
                "rg -n three src".to_owned()
            ],
            Some(vec![LocationEntry {
                path: PathBuf::from("/repo/src/a.rs"),
                offset: 8,
                line: 2,
                column: 5,
                text: "two three".to_owned(),
                block: None,
            }]),
        ),
    );
}

/// Enter on the bare name opens the entry of the tail, and Enter on an
/// empty tail runs the tool alone.
#[test]
fn a_wrap_command_with_no_tail_runs_the_tool_alone() {
    let mut h = loaded(r#"command st = cli("git status", output: notify);"#);
    submit(&mut h, "st");
    let entry = h
        .stoat
        .command_palette
        .as_ref()
        .map(|palette| palette.input.text(h.stoat.active_workspace()));
    h.type_keys("enter");
    h.settle();
    assert_eq!(
        (entry.as_deref(), shell_lines(&h)),
        (
            Some("st "),
            vec![
                "git status --help".to_owned(),
                "git status --version".to_owned(),
                "git status".to_owned()
            ]
        ),
    );
}

/// The tail goes to the shell as typed, so a quote and a glob keep their
/// shell meaning.
#[test]
fn the_tail_keeps_its_quotes_and_globs() {
    let mut h = loaded(RG);
    submit(&mut h, r#"rg "a b" *.rs"#);
    assert_eq!(
        shell_lines(&h),
        ["rg --help", "rg --version", r#"rg "a b" *.rs"#]
    );
}

/// A tool that declares `completions` runs that command and no help run,
/// and the command's fish script gives the spec.
#[test]
fn completions_take_the_place_of_the_help_run() {
    let shell = FakeShell::new();
    shell.set_response(
        "jj util completion fish",
        output(JJ_FISH.as_bytes(), b"", 0),
    );
    shell.set_response("jj --version", output(b"jj 0.30.0\n", b"", 0));
    let loaded = load_cli(
        &shell,
        "jj",
        Some("jj util completion fish"),
        Path::new("/repo"),
        &[],
    );
    assert_eq!(
        (loaded, ran(&shell)),
        (
            LoadedCli {
                spec: cli_spec::parse_fish_completions(JJ_FISH, "jj"),
                source: "jj util completion fish".to_owned(),
                version: Some("jj 0.30.0".to_owned()),
                missing: false,
            },
            vec![
                "jj util completion fish".to_owned(),
                "jj --version".to_owned()
            ],
        ),
    );
}
