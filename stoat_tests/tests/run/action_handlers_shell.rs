use crossterm::event::{Event, KeyCode};
use std::sync::Arc;
use stoat::{
    EventLoop,
    action_handlers::dispatch,
    host::{FakeShell, ShellOutput},
    search_state::ShellAction,
    test_harness::{TestHarness, editor, keys},
};
use stoat_action as action;

fn install_fake(h: &TestHarness) -> Arc<FakeShell> {
    h.fake_shell.clone()
}

fn select_range(h: &mut TestHarness, start: usize, end: usize) {
    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("editor");
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    let start_anchor = buf_snap.anchor_at(start, stoat_text::Bias::Right);
    let end_anchor = buf_snap.anchor_at(end, stoat_text::Bias::Right);
    editor
        .selections
        .transform(buf_snap, |s| stoat_text::Selection {
            id: s.id,
            start: start_anchor,
            end: end_anchor,
            reversed: false,
            goal: stoat_text::SelectionGoal::None,
        });
}

/// [`select_range`] facing backward, so its head sits at `start`.
fn select_range_reversed(h: &mut TestHarness, start: usize, end: usize) {
    select_range(h, start, end);
    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("editor");
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    editor
        .selections
        .transform(buf_snap, |s| stoat_text::Selection {
            reversed: true,
            ..s.clone()
        });
}

/// Piping several selections leaves pieces that are distinct, so removing
/// the primary one removes one of them.
///
/// The collection deletes the primary by id, so pieces sharing an id are
/// one piece as far as that goes, and removing the primary of a set that
/// shares one empties a collection that must never be empty.
#[test]
fn piped_pieces_survive_removing_the_primary_selection() {
    let mut h = TestHarness::default();
    let fake = install_fake(&h);
    fake.set_response(
        "tr a-z A-Z",
        ShellOutput {
            stdout: b"X".to_vec(),
            stderr: Vec::new(),
            exit_code: 0,
        },
    );
    h.seed_focused_buffer("aa bb cc");
    select_range(&mut h, 0, 2);
    add_range(&mut h, 3, 5);
    add_range(&mut h, 6, 8);

    dispatch(&mut h.stoat, &action::ShellPipe);
    h.type_text("tr a-z A-Z");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    assert_eq!(
        selection_count(&mut h),
        3,
        "each piped piece is its own selection",
    );

    dispatch(&mut h.stoat, &action::RemovePrimarySelection);
    assert_eq!(
        selection_count(&mut h),
        2,
        "removing the primary removes one of them, not all of them",
    );
}

/// Add a second and further selection, which mints its own id.
fn add_range(h: &mut TestHarness, start: usize, end: usize) {
    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("editor");
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    editor.selections.extend_with_fresh_ids(
        vec![stoat_text::Selection {
            id: 0,
            start: buf_snap.anchor_at(start, stoat_text::Bias::Right),
            end: buf_snap.anchor_at(end, stoat_text::Bias::Right),
            reversed: false,
            goal: stoat_text::SelectionGoal::None,
        }],
        buf_snap,
    );
}

fn selection_count(h: &mut TestHarness) -> usize {
    stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .selections
        .all_anchors()
        .len()
}

/// The buffer holds LF, so output with CRLF endings lands a byte shorter
/// per line than the command printed it. Each selection still covers its
/// own output.
#[test]
fn crlf_output_keeps_each_selection_over_its_own_piece() {
    let mut h = TestHarness::default();
    install_fake(&h).set_response(
        "crlf",
        ShellOutput {
            stdout: b"X\r\nY".to_vec(),
            stderr: Vec::new(),
            exit_code: 0,
        },
    );
    h.seed_focused_buffer("ab cd");
    select_range(&mut h, 0, 2);
    add_range(&mut h, 3, 5);

    dispatch(&mut h.stoat, &action::ShellPipe);
    h.type_text("crlf");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    assert_eq!(
        (h.focused_buffer_text(), h.selection_spans()),
        ("X\nY X\nY".to_string(), vec![(0, 3, false), (4, 7, false)]),
        "each piece is three bytes once its CRLF is LF",
    );
}

#[test]
fn shell_pipe_replaces_selection_with_stdout() {
    let mut h = TestHarness::default();
    let fake = install_fake(&h);
    fake.set_response(
        "tr a-z A-Z",
        ShellOutput {
            stdout: b"HELLO".to_vec(),
            stderr: Vec::new(),
            exit_code: 0,
        },
    );
    h.seed_focused_buffer("hello world");
    select_range(&mut h, 0, 5);
    dispatch(&mut h.stoat, &action::ShellPipe);
    h.type_text("tr a-z A-Z");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    assert_eq!(h.focused_buffer_text(), "HELLO world");
}

#[test]
fn shell_pipe_to_leaves_selection_unchanged() {
    let mut h = TestHarness::default();
    let fake = install_fake(&h);
    h.seed_focused_buffer("hello");
    select_range(&mut h, 0, 5);
    dispatch(&mut h.stoat, &action::ShellPipeTo);
    h.type_text("ignored");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    assert_eq!(h.focused_buffer_text(), "hello");
    assert_eq!(fake.invocations().len(), 1);
    assert_eq!(fake.invocations()[0].stdin, b"hello");
}

#[test]
fn shell_insert_output_inserts_at_cursor() {
    let mut h = TestHarness::default();
    let fake = install_fake(&h);
    fake.set_response(
        "date",
        ShellOutput {
            stdout: b"Mon Jan 1".to_vec(),
            stderr: Vec::new(),
            exit_code: 0,
        },
    );
    h.seed_focused_buffer("xy");
    select_range(&mut h, 1, 1);
    dispatch(&mut h.stoat, &action::ShellInsertOutput);
    h.type_text("date");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    assert_eq!(h.focused_buffer_text(), "xMon Jan 1y");
}

/// One run feeds every selection, and the first selection in the document
/// decides whether the output keeps its trailing newline.
///
/// Here the first selection ends without one and the primary ends with one,
/// so the two answer differently. Measuring against the primary keeps a
/// newline the command added of its own accord, and every insert gets it.
#[test]
fn insert_output_trims_against_the_first_selection() {
    let mut h = TestHarness::default();
    let fake = install_fake(&h);
    fake.set_response(
        "echo hi",
        ShellOutput {
            stdout: b"hi\n".to_vec(),
            stderr: Vec::new(),
            exit_code: 0,
        },
    );
    h.seed_focused_buffer("foo\nbar\n");
    select_range(&mut h, 0, 3);
    add_range(&mut h, 4, 8);

    dispatch(&mut h.stoat, &action::ShellInsertOutput);
    h.type_text("echo hi");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));

    assert_eq!(h.focused_buffer_text(), "hifoo\nhibar\n");
}

/// Insert writes at each selection's start, so a forward selection gets the
/// output before it rather than after.
#[test]
fn insert_output_lands_before_a_forward_selection() {
    let mut h = TestHarness::default();
    let fake = install_fake(&h);
    fake.set_response(
        "date",
        ShellOutput {
            stdout: b"DATE".to_vec(),
            stderr: Vec::new(),
            exit_code: 0,
        },
    );
    h.seed_focused_buffer("hello world");
    select_range(&mut h, 0, 5);
    dispatch(&mut h.stoat, &action::ShellInsertOutput);
    h.type_text("date");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));

    assert_eq!(h.focused_buffer_text(), "DATEhello world");
}

/// Each selection ends up over the output it produced, which is what leaves
/// the inserted text ready for the next command.
#[test]
fn insert_output_selects_its_output() {
    let mut h = TestHarness::default();
    let fake = install_fake(&h);
    fake.set_response(
        "date",
        ShellOutput {
            stdout: b"DATE".to_vec(),
            stderr: Vec::new(),
            exit_code: 0,
        },
    );
    h.seed_focused_buffer("hello world");
    select_range(&mut h, 0, 5);
    dispatch(&mut h.stoat, &action::ShellInsertOutput);
    h.type_text("date");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));

    assert_eq!(
        editor::selection_spans(&mut h.stoat),
        vec![(0, 4, false)],
        "the selection covers DATE rather than the text it was over",
    );
}

/// A piped selection keeps the direction it had, since the direction says
/// which end the cursor sits on and the command did not move it.
#[test]
fn pipe_keeps_a_reversed_selection_reversed() {
    let mut h = TestHarness::default();
    let fake = install_fake(&h);
    fake.set_response(
        "tr a-z A-Z",
        ShellOutput {
            stdout: b"HELLO".to_vec(),
            stderr: Vec::new(),
            exit_code: 0,
        },
    );
    h.seed_focused_buffer("hello world");
    select_range_reversed(&mut h, 0, 5);
    dispatch(&mut h.stoat, &action::ShellPipe);
    h.type_text("tr a-z A-Z");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));

    assert_eq!(editor::selection_spans(&mut h.stoat), vec![(0, 5, true)]);
}

/// A command that produced nothing still applies, leaving a collapsed
/// cursor at the point its output goes.
///
/// Insert rather than pipe, since pipe always applied and only the two
/// output ops returned early on an empty result.
#[test]
fn empty_output_collapses_the_selection() {
    let mut h = TestHarness::default();
    let fake = install_fake(&h);
    fake.set_response(
        "true",
        ShellOutput {
            stdout: Vec::new(),
            stderr: Vec::new(),
            exit_code: 0,
        },
    );
    h.seed_focused_buffer("hello world");
    select_range(&mut h, 0, 5);
    dispatch(&mut h.stoat, &action::ShellInsertOutput);
    h.type_text("true");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));

    assert_eq!(
        h.focused_buffer_text(),
        "hello world",
        "nothing was written"
    );
    assert_eq!(
        editor::selection_spans(&mut h.stoat),
        vec![(0, 0, false)],
        "and the selection collapses where the output goes",
    );
}

/// The primary stays on the piece its own selection produced, rather than
/// moving to an end of the set.
#[test]
fn pipe_keeps_the_primary_on_its_own_piece() {
    let mut h = TestHarness::default();
    let fake = install_fake(&h);
    fake.set_response(
        "tag",
        ShellOutput {
            stdout: b"T".to_vec(),
            stderr: Vec::new(),
            exit_code: 0,
        },
    );
    h.seed_focused_buffer("aa bb");
    select_range(&mut h, 0, 2);
    add_range(&mut h, 3, 5);
    assert_eq!(selection_count(&mut h), 2, "test setup: two selections");

    dispatch(&mut h.stoat, &action::ShellPipe);
    h.type_text("tag");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));

    assert_eq!(h.focused_buffer_text(), "T T");
    let primary_start = {
        let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("editor");
        let snapshot = editor.display_map.snapshot();
        let buf = snapshot.buffer_snapshot();
        buf.resolve_anchor(&editor.selections.newest_anchor().start)
    };
    assert_eq!(
        primary_start, 2,
        "the primary was the second selection and stays on its piece",
    );
}

#[test]
fn shell_append_output_appends_after_selection() {
    let mut h = TestHarness::default();
    let fake = install_fake(&h);
    fake.set_response(
        "date",
        ShellOutput {
            stdout: b"Mon Jan 1".to_vec(),
            stderr: Vec::new(),
            exit_code: 0,
        },
    );
    h.seed_focused_buffer("hello world");
    select_range(&mut h, 0, 5);
    dispatch(&mut h.stoat, &action::ShellAppendOutput);
    h.type_text("date");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    assert_eq!(h.focused_buffer_text(), "helloMon Jan 1 world");
}

#[test]
fn shell_keep_pipe_filters_by_exit_code() {
    let mut h = TestHarness::default();
    let fake = install_fake(&h);
    fake.set_response(
        "grep -q '[0-9]'",
        ShellOutput {
            stdout: Vec::new(),
            stderr: Vec::new(),
            exit_code: 0,
        },
    );
    // Default fallback for non-programmed commands is exit 0; we
    // need a non-zero response for "abc" so the test programs a
    // tagged variant. To distinguish by stdin would require a
    // different FakeShell shape; for this test, programme exit 0
    // for the digit selection by using two separate registered
    // commands. Simpler: programme a non-default exit for the
    // command and rely on a sentinel: test passes when ALL
    // selections survive. Below we instead seed two selections
    // where the FAKE will return exit 1 for the command on
    // second-position selections by only programming the literal
    // command once. The default behaviour returns exit 0, so
    // both selections are kept; this verifies the keep path
    // doesn't drop selections when exit is 0. The actual filter
    // semantics are exercised by `keep_pipe_drops_when_exit_nonzero`.
    h.seed_focused_buffer("123 abc");
    select_range(&mut h, 0, 3);
    dispatch(&mut h.stoat, &action::ShellKeepPipe);
    h.type_text("grep -q '[0-9]'");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    let spans = editor::selection_spans(&mut h.stoat);
    assert_eq!(spans, vec![(0, 3, false)]);
}

#[test]
fn keep_pipe_drops_when_exit_nonzero() {
    let mut h = TestHarness::default();
    let fake = install_fake(&h);
    // Default fake response is exit 0 (keep). Programme a
    // non-zero exit so the filter drops the selection.
    fake.set_response(
        "false",
        ShellOutput {
            stdout: Vec::new(),
            stderr: Vec::new(),
            exit_code: 1,
        },
    );
    h.seed_focused_buffer("abc");
    select_range(&mut h, 0, 3);
    dispatch(&mut h.stoat, &action::ShellKeepPipe);
    h.type_text("false");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    // Keeping nothing is refused, so the selection stays as it was.
    let spans = editor::selection_spans(&mut h.stoat);
    assert_eq!(spans, vec![(0, 3, false)]);
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("no selections remaining"),
    );
}

/// A command that fails with nothing to say aborts before any edit, so a
/// broken command leaves the buffer as it was and says so.
#[test]
fn a_failing_pipe_leaves_the_buffer_untouched() {
    let mut h = TestHarness::default();
    let fake = install_fake(&h);
    fake.set_response(
        "false",
        ShellOutput {
            stdout: b"ignored".to_vec(),
            stderr: Vec::new(),
            exit_code: 3,
        },
    );
    h.seed_focused_buffer("hello");
    select_range(&mut h, 0, 5);
    dispatch(&mut h.stoat, &action::ShellPipe);
    h.type_text("false");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));

    assert_eq!(h.focused_buffer_text(), "hello", "no edit landed");
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("Shell command failed: status 3"),
    );
}

/// A command with something to say says it on stderr, so stderr is the
/// output whatever the command exited with.
#[test]
fn stderr_replaces_the_selection() {
    let mut h = TestHarness::default();
    let fake = install_fake(&h);
    fake.set_response(
        "noisy",
        ShellOutput {
            stdout: b"out".to_vec(),
            stderr: b"err".to_vec(),
            exit_code: 1,
        },
    );
    h.seed_focused_buffer("hello");
    select_range(&mut h, 0, 5);
    dispatch(&mut h.stoat, &action::ShellPipe);
    h.type_text("noisy");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));

    assert_eq!(
        h.focused_buffer_text(),
        "err",
        "stderr wins over stdout, and a non-zero exit carrying it is no failure",
    );
}

/// A newline the selection did not have is the command's own padding, so it
/// comes off rather than growing the buffer a line.
#[test]
fn a_trailing_newline_the_selection_lacked_comes_off() {
    let mut h = TestHarness::default();
    let fake = install_fake(&h);
    fake.set_response(
        "wc -c",
        ShellOutput {
            stdout: b"5\r\n".to_vec(),
            stderr: Vec::new(),
            exit_code: 0,
        },
    );
    h.seed_focused_buffer("hello");
    select_range(&mut h, 0, 5);
    dispatch(&mut h.stoat, &action::ShellPipe);
    h.type_text("wc -c");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));

    assert_eq!(
        h.focused_buffer_text(),
        "5",
        "the carriage return goes with the newline it preceded",
    );
}

/// Keep-pipe asks whether the run produced output, so a command that exits
/// non-zero while writing to stderr keeps its selection.
///
/// Two selections answered differently, since a filter that keeps
/// everything and one that keeps nothing both leave the set untouched. The
/// second returns early rather than emptying it.
#[test]
fn keep_pipe_keeps_a_selection_whose_command_wrote_stderr() {
    let mut h = TestHarness::default();
    let fake = install_fake(&h);
    fake.set_response_for_stdin(
        "check",
        b"abc".to_vec(),
        ShellOutput {
            stdout: Vec::new(),
            stderr: b"unknown option".to_vec(),
            exit_code: 1,
        },
    );
    fake.set_response_for_stdin(
        "check",
        b"def".to_vec(),
        ShellOutput {
            stdout: Vec::new(),
            stderr: Vec::new(),
            exit_code: 1,
        },
    );
    h.seed_focused_buffer("abc def");
    select_range(&mut h, 0, 3);
    add_range(&mut h, 4, 7);
    assert_eq!(selection_count(&mut h), 2, "test setup: two selections");

    dispatch(&mut h.stoat, &action::ShellKeepPipe);
    h.type_text("check");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));

    assert_eq!(
        editor::selection_spans(&mut h.stoat),
        vec![(0, 3, false)],
        "the stderr run survives and the silent failure does not",
    );
}

/// Refusing an empty filter in silence reads the same as a filter that
/// dropped nothing, so the refusal says so.
#[test]
fn keep_pipe_reports_no_selections_remaining() {
    let mut h = TestHarness::default();
    let fake = install_fake(&h);
    fake.set_response(
        "reject",
        ShellOutput {
            stdout: Vec::new(),
            stderr: Vec::new(),
            exit_code: 1,
        },
    );
    h.seed_focused_buffer("aa bb");
    select_range(&mut h, 0, 2);
    add_range(&mut h, 3, 5);

    dispatch(&mut h.stoat, &action::ShellKeepPipe);
    h.type_text("reject");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));

    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("no selections remaining"),
    );
    assert_eq!(selection_count(&mut h), 2, "and both selections stay");
}

/// The primary moves forward to the nearest survivor, so the user carries
/// on from near where they left off rather than from an end of the set.
#[test]
fn keep_pipe_promotes_the_survivor_after_the_primary() {
    let mut h = TestHarness::default();
    let fake = install_fake(&h);
    // The primary is the first selection and does not survive, so the
    // promotion has two survivors ahead of it to choose between. Added
    // last, so it holds the highest id and the two rules part company.
    fake.set_response_for_stdin(
        "check",
        b"aa".to_vec(),
        ShellOutput {
            stdout: Vec::new(),
            stderr: Vec::new(),
            exit_code: 1,
        },
    );
    h.seed_focused_buffer("aa bb cc");
    select_range(&mut h, 3, 5);
    add_range(&mut h, 6, 8);
    add_range(&mut h, 0, 2);
    assert_eq!(selection_count(&mut h), 3, "test setup: three selections");

    dispatch(&mut h.stoat, &action::ShellKeepPipe);
    h.type_text("check");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));

    assert_eq!(
        editor::selection_spans(&mut h.stoat),
        vec![(3, 5, false), (6, 8, false)],
        "the primary selection went",
    );
    let primary_start = {
        let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("editor");
        let snapshot = editor.display_map.snapshot();
        let buf = snapshot.buffer_snapshot();
        buf.resolve_anchor(&editor.selections.newest_anchor().start)
    };
    assert_eq!(
        primary_start, 3,
        "the nearest survivor ahead takes it, not the last of the set",
    );
}

/// A shell edit is one change to the user, so one undo takes all of it and
/// puts the selections back where they were.
#[test]
fn pipe_undoes_as_one_step_and_restores_the_selections() {
    let mut h = TestHarness::default();
    let fake = install_fake(&h);
    fake.set_response(
        "tag",
        ShellOutput {
            stdout: b"X".to_vec(),
            stderr: Vec::new(),
            exit_code: 0,
        },
    );
    h.seed_focused_buffer("aa bb");
    select_range(&mut h, 0, 2);
    add_range(&mut h, 3, 5);

    dispatch(&mut h.stoat, &action::ShellPipe);
    h.type_text("tag");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    assert_eq!(h.focused_buffer_text(), "X X", "both selections were piped");

    dispatch(&mut h.stoat, &action::Undo);
    assert_eq!(
        h.focused_buffer_text(),
        "aa bb",
        "one undo takes the whole edit, not one selection's worth",
    );
    assert_eq!(
        editor::selection_spans(&mut h.stoat),
        vec![(0, 2, false), (3, 5, false)],
        "and the selections the op started from come back",
    );

    dispatch(&mut h.stoat, &action::Redo);
    assert_eq!(h.focused_buffer_text(), "X X");
    assert_eq!(
        editor::selection_spans(&mut h.stoat),
        vec![(0, 1, false), (2, 3, false)],
        "redo lands on the selections the op produced",
    );
}

/// The pipe action had no key at all, so the one command of the five that
/// rewrites text through a filter was unreachable.
#[test]
fn the_bar_arms_the_pipe_in_normal_mode() {
    let mut h = TestHarness::default();
    install_fake(&h);
    h.seed_focused_buffer("hello");

    h.type_keys("|");
    assert_eq!(
        h.stoat.shell_input.as_ref().map(|state| state.action),
        Some(ShellAction::Pipe),
    );
}

/// All five reach select mode, where a selection set is what the user has
/// in hand and the ops run over exactly that.
#[test]
fn the_shell_family_arms_from_select_mode() {
    for (keys, action) in [
        ("|", ShellAction::Pipe),
        ("alt-|", ShellAction::PipeTo),
        ("!", ShellAction::InsertOutput),
        ("alt-!", ShellAction::AppendOutput),
        ("$", ShellAction::KeepPipe),
    ] {
        let mut h = TestHarness::default();
        install_fake(&h);
        h.seed_focused_buffer("hello");
        h.type_keys("v");
        assert_eq!(h.stoat.focused_mode(), "select", "test setup: in select");

        h.type_keys(keys);
        assert_eq!(
            h.stoat.shell_input.as_ref().map(|state| state.action),
            Some(action),
            "{keys} arms its op from select mode",
        );
    }
}

/// A shell op leaves the mode where it found it, so the selections it hands
/// back are there to work with.
#[test]
fn a_shell_op_stays_in_select_mode() {
    let mut h = TestHarness::default();
    let fake = install_fake(&h);
    fake.set_response(
        "tr a-z A-Z",
        ShellOutput {
            stdout: b"HELLO".to_vec(),
            stderr: Vec::new(),
            exit_code: 0,
        },
    );
    h.seed_focused_buffer("hello");
    h.type_keys("v");
    select_range(&mut h, 0, 5);

    h.type_keys("|");
    h.type_text("tr a-z A-Z");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));

    assert_eq!(h.focused_buffer_text(), "HELLO");
    assert_eq!(h.stoat.focused_mode(), "select");
}

#[test]
fn empty_command_keeps_state() {
    let mut h = TestHarness::default();
    install_fake(&h);
    h.seed_focused_buffer("hello");
    select_range(&mut h, 0, 5);
    dispatch(&mut h.stoat, &action::ShellPipe);
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    assert_eq!(h.focused_buffer_text(), "hello");
    assert!(h.stoat.shell_input.is_none());
}

#[test]
fn escape_cancels_input() {
    let mut h = TestHarness::default();
    install_fake(&h);
    h.seed_focused_buffer("hello");
    select_range(&mut h, 0, 5);
    dispatch(&mut h.stoat, &action::ShellPipe);
    h.stoat.update(Event::Key(keys::key(KeyCode::Esc)));
    assert!(h.stoat.shell_input.is_none());
    assert_eq!(h.focused_buffer_text(), "hello");
    assert_eq!(h.stoat.focused_mode(), "normal");
}
