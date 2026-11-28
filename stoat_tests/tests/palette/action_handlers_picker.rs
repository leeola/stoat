use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use std::path::Path;
use stoat::{
    action_handlers::{dispatch, picker::picker_step},
    app::UpdateEffect,
    diagnostics_picker::PickerScope,
    diff_changes::DiffChangesState,
    pane::View,
    run::Cmd,
    test_fixture::{diag, drain_apc, open_scratch_file, store_two_tours},
    test_harness::{editor, keys, stoat, TestHarness},
    EventLoop,
};
use stoat_action::{Action, MoveDown, SaveSelection};
use stoat_text::Point;
use stoatty_protocol::command::Command;
use tokio::sync::mpsc;

/// The diagnostics list opened over a settled changes view of `a.rs` and
/// `b.rs`, each with one diagnostic.
fn stack_diagnostics_list() -> TestHarness {
    let mut h = TestHarness::with_size(100, 24);
    h.stage_review_scenario(
        "/repo",
        &[("a.rs", "x\n", "a\nb\n"), ("b.rs", "y\n", "c\nd\n")],
    );
    h.cover_with_diff_changes(false);
    h.settle();
    h.seed_diagnostics("/repo/a.rs", vec![diag(0, 0, "first")]);
    h.seed_diagnostics("/repo/b.rs", vec![diag(1, 0, "second")]);
    dispatch(&mut h.stoat, &stoat_action::OpenDiagnosticsPicker);
    h
}

#[test]
fn a_diagnostics_list_over_a_changes_view_lists_every_file() {
    let h = stack_diagnostics_list();
    let picker = h
        .stoat
        .diagnostics_picker
        .as_ref()
        .expect("the list opened");
    let listed: Vec<(Option<&Path>, &str)> = picker
        .entries()
        .iter()
        .map(|entry| (entry.path.as_deref(), entry.message.as_str()))
        .collect();
    assert_eq!(
        (picker.scope(), listed),
        (
            &PickerScope::Changes,
            vec![
                (Some(Path::new("/repo/a.rs")), "first"),
                (Some(Path::new("/repo/b.rs")), "second"),
            ],
        ),
    );
}

/// The list names the changes scope, and each row names its own file beside
/// its message.
#[test]
fn a_diagnostics_list_over_a_changes_view_shows_its_scope_and_files() {
    let mut h = stack_diagnostics_list();
    h.snapshot();
    let text = h.rendered_text();
    let row_names = |file: &str, message: &str| {
        text.lines()
            .any(|line| line.contains(file) && line.contains(message))
    };
    assert_eq!(
        (
            text.contains("Diagnostics \u{00B7} changes"),
            row_names("a.rs", "first"),
            row_names("b.rs", "sec"),
        ),
        (true, true, true),
        "{text}",
    );
}

#[test]
fn a_diagnostics_pick_lands_on_the_other_excerpt() {
    let mut h = stack_diagnostics_list();
    picker_step(&mut h.stoat, 1);
    dispatch(&mut h.stoat, &stoat_action::SubmitPromptInput);

    let ws = h.stoat.active_workspace_mut();
    let (rel_path, editor_id) = {
        let excerpt = ws
            .focused_diff_changes()
            .and_then(DiffChangesState::focused_excerpt)
            .expect("a focused excerpt");
        (excerpt.rel_path.clone(), excerpt.editor_id)
    };
    let editor = ws.editors.get_mut(editor_id).expect("an excerpt editor");
    let cursor = stoat::diff_changes::cursor_point(editor);
    assert_eq!(
        (h.stoat.current_view(), rel_path.as_str(), cursor),
        (Some("diff_changes"), "b.rs", Point::new(1, 0)),
    );
}

/// One verb set serves every list modal, so the verbs reach the dispatch
/// whether or not a modal is open. With none open there is no list to
/// step, and reporting a redraw repaints the frame for nothing.
#[test]
fn a_picker_verb_with_no_modal_open_is_noop() {
    let mut stoat = stoat();
    editor::seed_focused_buffer(&mut stoat, "alpha\nbeta\n");
    assert_eq!(
        (
            dispatch(&mut stoat, &stoat_action::PickerNext),
            dispatch(&mut stoat, &stoat_action::PickerPrev),
            dispatch(&mut stoat, &stoat_action::PickerPageDown),
            dispatch(&mut stoat, &stoat_action::PickerComplete),
        ),
        (
            UpdateEffect::None,
            UpdateEffect::None,
            UpdateEffect::None,
            UpdateEffect::None
        ),
        "no open list leaves every picker verb with nothing to do"
    );
}

#[test]
fn open_jumplist_picker_with_empty_jumplist_is_noop() {
    let mut stoat = stoat();
    editor::seed_focused_buffer(&mut stoat, "alpha\nbeta\n");
    assert_eq!(
        dispatch(&mut stoat, &stoat_action::OpenJumplistPicker),
        UpdateEffect::None
    );
    assert!(stoat.jumplist_picker.is_none());
}

#[test]
fn open_jumplist_picker_opens_modal_when_jumplist_has_entries() {
    let mut stoat = stoat();
    editor::seed_focused_buffer(&mut stoat, "alpha\nbeta\ngamma\n");
    dispatch(&mut stoat, &SaveSelection);
    dispatch(&mut stoat, &MoveDown);
    dispatch(&mut stoat, &SaveSelection);
    assert_eq!(
        dispatch(&mut stoat, &stoat_action::OpenJumplistPicker),
        UpdateEffect::Redraw
    );
    let picker = stoat.jumplist_picker.as_ref().expect("modal open");
    assert_eq!(picker.entries().len(), 2);
}

#[test]
fn jumplist_picker_enter_jumps_focused_cursor() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("alpha\nbeta\ngamma\n");
    dispatch(&mut h.stoat, &SaveSelection);
    dispatch(&mut h.stoat, &MoveDown);
    dispatch(&mut h.stoat, &MoveDown);
    dispatch(&mut h.stoat, &SaveSelection);
    dispatch(&mut h.stoat, &stoat_action::OpenJumplistPicker);
    h.stoat.update(Event::Key(keys::key(KeyCode::Up)));
    assert_eq!(
        h.stoat.update(Event::Key(keys::key(KeyCode::Enter))),
        UpdateEffect::Redraw
    );
    assert!(h.stoat.jumplist_picker.is_none());
    assert_eq!(editor::head_offsets(&mut h.stoat), vec![0]);
}

#[test]
fn jumplist_picker_esc_closes_without_jumping() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("alpha\nbeta\n");
    dispatch(&mut h.stoat, &MoveDown);
    let before = editor::head_offsets(&mut h.stoat);
    dispatch(&mut h.stoat, &SaveSelection);
    dispatch(&mut h.stoat, &stoat_action::OpenJumplistPicker);
    assert_eq!(
        h.stoat.update(Event::Key(keys::key(KeyCode::Esc))),
        UpdateEffect::Redraw
    );
    assert!(h.stoat.jumplist_picker.is_none());
    assert_eq!(editor::head_offsets(&mut h.stoat), before);
}

#[test]
fn jumplist_picker_ctrl_c_closes_without_jumping() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("alpha\nbeta\n");
    dispatch(&mut h.stoat, &SaveSelection);
    dispatch(&mut h.stoat, &stoat_action::OpenJumplistPicker);
    let event = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(h.stoat.update(Event::Key(event)), UpdateEffect::Redraw);
    assert!(h.stoat.jumplist_picker.is_none());
}

/// A harness over [`store_two_tours`] with the walkthrough picker open.
fn walkthrough_picker_over_two_tours() -> TestHarness {
    let mut h = TestHarness::default();
    store_two_tours(&mut h);
    dispatch(&mut h.stoat, &stoat_action::OpenWalkthroughPicker);
    h
}

fn playing_slug(h: &TestHarness) -> Option<&str> {
    let run = h.stoat.active_workspace().walkthrough.as_ref()?;
    Some(run.walkthrough.slug.as_str())
}

#[test]
fn open_walkthrough_picker_lists_the_tours_in_slug_order() {
    let h = walkthrough_picker_over_two_tours();
    let picker = h.stoat.walkthrough_picker.as_ref().expect("modal open");
    let rows: Vec<_> = picker
        .entries()
        .iter()
        .map(|row| {
            (
                row.slug.as_str(),
                row.title.as_str(),
                row.stops,
                &*row.preview,
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            (
                "alpha",
                "Alpha tour",
                1,
                "# Alpha tour\n\nWhere it **starts**.\n\n1 stop\n\n1. entry: a.rs 1:1-1:11\n"
            ),
            (
                "zebra",
                "Zebra tour",
                2,
                "# Zebra tour\n\n2 stops\n\n1. a.rs: a.rs 1:1-1:11\n2. a.rs: a.rs 2:1-2:11\n"
            ),
        ]
    );
}

#[test]
fn open_walkthrough_picker_with_no_tours_reports_it() {
    let mut h = TestHarness::default();
    dispatch(&mut h.stoat, &stoat_action::OpenWalkthroughPicker);
    assert_eq!(
        (
            h.stoat.walkthrough_picker.is_none(),
            h.stoat.pending_message.as_deref()
        ),
        (true, Some("no walkthroughs in this workspace")),
    );
}

/// The reader picked a tour to read, so its stepping keys work at once.
#[test]
fn enter_plays_the_picked_tour_in_walkthrough_mode() {
    let mut h = walkthrough_picker_over_two_tours();
    h.type_keys("down enter");
    assert_eq!(
        (
            h.stoat.walkthrough_picker.is_none(),
            playing_slug(&h),
            h.stoat.focused_mode()
        ),
        (true, Some("zebra"), "walkthrough"),
    );
}

/// A reader walks the tours in a row, so Enter alone moves on to the next
/// one, and the last wraps to the first.
#[test]
fn the_selection_starts_after_the_playing_tour() {
    let selected_with = |slug: &str| {
        let mut h = TestHarness::default();
        store_two_tours(&mut h);
        dispatch(
            &mut h.stoat,
            &stoat_action::WalkthroughOpen {
                slug: slug.to_owned(),
            },
        );
        dispatch(&mut h.stoat, &stoat_action::OpenWalkthroughPicker);
        let picker = h.stoat.walkthrough_picker.as_ref().expect("modal open");
        (
            picker.selected_slug().map(str::to_owned),
            picker.playing_idx(),
        )
    };
    assert_eq!(
        [selected_with("alpha"), selected_with("zebra")],
        [
            (Some("zebra".to_owned()), Some(0)),
            (Some("alpha".to_owned()), Some(1))
        ],
    );
}

#[test]
fn escape_closes_without_opening() {
    let mut h = walkthrough_picker_over_two_tours();
    h.type_keys("escape");
    assert_eq!(
        (h.stoat.walkthrough_picker.is_none(), playing_slug(&h)),
        (true, None),
    );
}

/// The view the focused pane shows.
fn focused_view(h: &TestHarness) -> View {
    let ws = h.stoat.active_workspace();
    ws.panes.pane(ws.panes.focus()).view.clone()
}

#[test]
fn open_pane_finder_with_nothing_to_list_reports_it() {
    let mut h = TestHarness::default();
    dispatch(&mut h.stoat, &stoat_action::OpenPaneFinder);
    assert_eq!(
        (
            h.stoat.pane_finder.is_none(),
            h.stoat.pending_message.as_deref()
        ),
        (true, Some("no panes to list")),
    );
}

/// A run takes focus through its place, and a terminal through
/// `show_terminal`, and both lead back to the parked tab that shows them.
#[test]
fn enter_on_a_run_or_terminal_row_switches_to_the_tab_that_shows_it() {
    let lands_on_its_tab = |open: &dyn Action, query: &str| {
        let mut h = TestHarness::default();
        dispatch(&mut h.stoat, open);
        let shown = focused_view(&h);
        dispatch(&mut h.stoat, &stoat_action::NewTab);
        dispatch(&mut h.stoat, &stoat_action::OpenPaneFinder);

        h.type_text(query);
        h.type_keys("enter");
        (
            h.stoat.pane_finder.is_none(),
            h.stoat.active_workspace().active_tab,
            focused_view(&h) == shown,
        )
    };
    assert_eq!(
        [
            lands_on_its_tab(&stoat_action::OpenRun, "run"),
            lands_on_its_tab(&stoat_action::Terminal, "term"),
        ],
        [(true, 0, true); 2],
    );
}

/// A run or a terminal that only a detached pane shows takes focus there and
/// raises the pane's window. The split pane that held focus keeps its view,
/// so no second view opens over the terminal.
#[test]
fn enter_on_a_detached_row_focuses_and_raises_its_pane() {
    let lands_on_the_detached_pane = |open: &dyn Action, query: &str| {
        let mut h = TestHarness::default();
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        h.stoat.set_apc_tx(tx);
        h.stoat.window_ipc_connected = true;
        h.resize(80, 24);
        dispatch(&mut h.stoat, &stoat_action::SplitRight);
        dispatch(&mut h.stoat, open);
        dispatch(&mut h.stoat, &stoat_action::DetachPane);
        let detached = h.stoat.active_workspace().panes.windowed_panes()[0].0;
        dispatch(&mut h.stoat, &stoat_action::FocusPane { index: 1 });
        let left = focused_view(&h);
        dispatch(&mut h.stoat, &stoat_action::OpenPaneFinder);
        while rx.try_recv().is_ok() {}

        h.type_text(query);
        h.type_keys("enter");
        let raised = drain_apc(&mut rx)
            .iter()
            .any(|command| matches!(command, Command::WindowFocus(_)));
        let ws = h.stoat.active_workspace();
        (
            ws.panes.focus() == detached,
            raised,
            ws.panes.split_panes().all(|(_, pane)| pane.view == left),
        )
    };
    assert_eq!(
        [
            lands_on_the_detached_pane(&stoat_action::OpenRun, "run"),
            lands_on_the_detached_pane(&stoat_action::Terminal, "term"),
        ],
        [(true, true, true); 2],
    );
}

/// A detached pane of a parked tab takes focus once its tab is back.
#[test]
fn enter_on_a_detached_row_of_a_parked_tab_switches_to_it() {
    let mut h = TestHarness::default();
    h.stoat.window_ipc_connected = true;
    h.resize(80, 24);
    dispatch(&mut h.stoat, &stoat_action::SplitRight);
    dispatch(&mut h.stoat, &stoat_action::OpenRun);
    dispatch(&mut h.stoat, &stoat_action::DetachPane);
    let detached = h.stoat.active_workspace().panes.windowed_panes()[0].0;
    dispatch(&mut h.stoat, &stoat_action::NewTab);
    dispatch(&mut h.stoat, &stoat_action::OpenPaneFinder);

    h.type_text("run");
    h.type_keys("enter");

    let ws = h.stoat.active_workspace();
    assert_eq!((ws.active_tab, ws.panes.focus()), (0, detached));
}

/// A buffer row opens where the reader stands, as the buffer picker opens
/// one, rather than moving focus to a pane that shows it.
#[test]
fn enter_on_a_buffer_row_opens_it_in_the_focused_pane() {
    let mut h = TestHarness::default();
    let path = open_scratch_file(&mut h, "");
    dispatch(&mut h.stoat, &stoat_action::SplitNewRight);
    let split = h.stoat.active_workspace().panes.focus();
    dispatch(&mut h.stoat, &stoat_action::OpenPaneFinder);

    h.type_keys("enter");

    let (_, buffer_id) = h.stoat.focused_editor_ids().expect("focused editor");
    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            h.stoat.pane_finder.is_none(),
            ws.panes.focus(),
            ws.buffers.path_for(buffer_id)
        ),
        (true, split, Some(path.as_path())),
    );
}

/// A terminal row previews the screen as plain text, since program output
/// has no language to highlight it with.
#[test]
fn a_terminal_row_previews_the_screen() {
    let mut h = TestHarness::default();
    dispatch(&mut h.stoat, &stoat_action::Terminal);
    let View::Terminal(term_id) = focused_view(&h) else {
        panic!("the terminal action shows a shell");
    };
    h.stoat.active_workspace_mut().terms[term_id]
        .term
        .feed(b"hello");
    dispatch(&mut h.stoat, &stoat_action::OpenPaneFinder);

    h.snapshot();

    assert_eq!(finder_preview(&h), ("hello".to_string(), None));
}

/// A run row previews each block as its command line and the output rows
/// the run pane shows, with a blank line between blocks and no language.
#[test]
fn a_run_row_previews_its_blocks() {
    let mut h = TestHarness::default();
    let run_id = h.open_run();
    let ws = h.stoat.active_workspace_mut();
    let run = &mut ws.runs[run_id];
    for (command, output) in [("echo hi", "hi\r\n"), ("pwd", "/ws"), ("sleep 9", "")] {
        let mut block = Cmd::new(command.into(), ws.git_root.clone(), 80);
        block.feed(output.as_bytes());
        run.blocks.push(ws.cmds.insert(block));
    }
    dispatch(&mut h.stoat, &stoat_action::OpenPaneFinder);

    h.snapshot();

    assert_eq!(
        finder_preview(&h),
        ("$ echo hi\nhi\n\n$ pwd\n/ws\n\n$ sleep 9".to_string(), None),
    );
}

/// The pane finder's preview as its text and the name of the language that
/// paints it.
fn finder_preview(h: &TestHarness) -> (String, Option<&'static str>) {
    let preview = h
        .stoat
        .pane_finder
        .as_ref()
        .expect("finder open")
        .picker
        .preview
        .buffer;
    let buffers = &h.stoat.active_workspace().buffers;
    let text = buffers
        .get(preview)
        .expect("preview buffer")
        .read()
        .expect("preview buffer poisoned")
        .rope()
        .to_string();
    (
        text,
        buffers.language_for(preview).map(|language| language.name),
    )
}
