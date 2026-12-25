use crossterm::event::{KeyCode, KeyModifiers};
use stoat::{
    action_handlers, app,
    keymap::CompiledKey,
    pane::{Axis, View},
    test_fixture,
    test_harness::TestHarness,
    window::MAIN_WINDOW,
    workspace::Workspace,
};
use stoat_action::OpenSearchInput;

/// A dial binding names a view, so the box lists the three chords beside
/// the other context keys of a diff surface, and none of them on a plain
/// pane, where no dial answers.
#[test]
fn the_hints_box_lists_the_diff_chords_on_a_diff_surface() {
    const DIALS: [(char, &str); 3] = [
        ('6', "underline changes"),
        ('9', "bold changes"),
        ('0', "syntax colors"),
    ];
    let mut h = TestHarness::default();
    h.stoat.key_hints_visible = true;
    let mut dial_rows = |diff_view: bool| {
        app::focused_editor_mut(&mut h.stoat)
            .expect("editor")
            .set_diff_view(diff_view);
        h.snapshot();
        h.stoat
            .hints_cache
            .as_ref()
            .expect("the hints box laid out its rows")
            .rows
            .iter()
            .filter(|row| DIALS.iter().any(|(_, action)| row.action == *action))
            .map(|row| (row.keys.clone(), row.action.clone()))
            .collect::<Vec<_>>()
    };
    let chord_label = |digit| {
        CompiledKey {
            code: KeyCode::Char(digit),
            modifiers: KeyModifiers::SUPER,
            any_digit: false,
            wheel: None,
            side_button: None,
        }
        .display_label()
    };

    assert_eq!(
        (dial_rows(true), dial_rows(false)),
        (
            DIALS
                .iter()
                .map(|&(digit, action)| (chord_label(digit), action.to_string()))
                .collect::<Vec<_>>(),
            Vec::new(),
        ),
        "the diff view lists each dial under its chord, and a plain pane lists none"
    );
}

/// A focused Global terminal's prefix chord shows the prefix block's box, as
/// the window's column binds it.
///
/// The session holds two split panes and a pinned editor. A box read from the
/// session would list the focus moves that the one-pane column binds none of,
/// or stay down for a pin that holds only the session's own chords.
#[test]
fn ctrl_a_on_a_focused_global_terminal_shows_the_prefix_hints() {
    let mut h = TestHarness::with_size(80, 24);
    h.stoat.active_workspace_mut().panes.split(Axis::Vertical);
    assert!(
        h.stoat.set_focused_pinned(true),
        "the session editor should take the pin"
    );
    focus_global(&mut h, terminal);
    h.type_keys("ctrl-a");
    h.snapshot();

    let expected = [
        ("C-e", "+pane display"),
        ("C-g", "make pane global or hand it back"),
        ("C-v", "split pane down"),
        ("C-s", "split pane right"),
        ("C-f", "switch workspaces"),
        ("c", "open a new tab"),
        ("0-9", "switch to tab by number"),
        ("t", "+prefix tab"),
        ("e", "+prefix pane"),
    ]
    .map(|(keys, action)| (keys.to_owned(), action.to_owned()));
    assert_eq!(
        rows(&h),
        expected,
        "the box should list the prefix block as the column binds it",
    );
}

/// The pane picker opened from a focused Global terminal paints its own
/// badges, so the hints box stays down over it.
#[test]
fn the_pane_picker_from_a_global_terminal_keeps_the_hints_box_down() {
    let mut h = TestHarness::with_size(80, 24);
    focus_global(&mut h, terminal);
    h.type_keys("ctrl-a ctrl-e");
    // The prefix frame drawn between the two keys laid out a box of its own.
    h.stoat.hints_cache = None;
    h.snapshot();

    assert_eq!(
        (h.stoat.pane_picker_up(), h.stoat.hints_cache.is_some()),
        (true, false),
        "the hints box should stay down over the pane picker",
    );
}

/// A session diff view keeps its own box up. A focused Global terminal is no
/// diff view, so the box stays down over the terminal at rest.
#[test]
fn a_focused_global_terminal_takes_down_the_session_diff_box() {
    let shown = [false, true].map(|global| {
        let mut h = TestHarness::with_size(80, 24);
        app::focused_editor_mut(&mut h.stoat)
            .expect("editor")
            .set_diff_view(true);
        focus_global(&mut h, terminal);
        h.stoat.global_focus = global;
        h.snapshot();
        h.stoat.hints_cache.is_some()
    });

    assert_eq!(
        shown,
        [true, false],
        "the diff view's box should give way to a focused global terminal",
    );
}

/// A session prompt takes the input from a Global Pane that holds the focus,
/// so the box lists the session's keys, as it does with no Global Pane.
#[test]
fn a_session_modal_takes_the_hints_box_back_from_a_global_pane() {
    let listed = [false, true].map(|global| {
        let mut h = TestHarness::with_size(80, 24);
        focus_global(&mut h, terminal);
        h.stoat.global_focus = global;
        h.stoat.key_hints_visible = true;
        action_handlers::dispatch(&mut h.stoat, &OpenSearchInput);
        h.snapshot();
        rows(&h)
    });

    assert_eq!(
        listed[1], listed[0],
        "a session prompt should list the session's keys under a global focus",
    );
}

/// The keys beneath a prompt rest until it closes, so the box lists the
/// prompt's own keys over a plain pane, and nothing over a diff view, whose box
/// lists that view's keys alone.
#[test]
fn a_prompt_takes_the_keys_beneath_it_off_the_hints_box() {
    let [plain, diff] = [false, true].map(|diff_view| {
        let mut h = TestHarness::default();
        app::focused_editor_mut(&mut h.stoat)
            .expect("editor")
            .set_diff_view(diff_view);
        h.stoat.key_hints_visible = true;
        action_handlers::dispatch(&mut h.stoat, &OpenSearchInput);
        h.snapshot();
        rows(&h)
    });

    let prompt = [
        ("A-Up", "recall older prompt history"),
        ("A-Dn", "recall newer prompt history"),
        ("Esc", "cancel prompt input"),
        ("Ret", "submit prompt input"),
        ("S-Ret, A-Ret", "insert newline in prompt"),
        ("Up", "move cursor up"),
        ("Dn", "move cursor down"),
    ]
    .map(|(keys, action)| (keys.to_owned(), action.to_owned()));
    assert_eq!((plain, diff), (prompt.to_vec(), Vec::new()));
}

/// The toggled box over a Global terminal at rest lists a terminal pane's
/// keys, as it does over a session terminal.
#[test]
fn the_toggled_box_over_a_global_terminal_lists_the_terminal_keys() {
    let listed = [false, true].map(|global| {
        let mut h = TestHarness::with_size(80, 24);
        match global {
            true => focus_global(&mut h, terminal),
            false => show_in_session(&mut h, terminal),
        }
        h.stoat.key_hints_visible = true;
        h.snapshot();
        rows(&h)
    });

    assert_eq!(
        listed[1], listed[0],
        "a global terminal should list the keys a session terminal lists",
    );
}

/// A focused Global label lists the keys a session label lists, both at rest
/// with the box toggled on and in its space chord.
///
/// Behind the Global label, the session's pane shows a blame column, whose
/// keys the label takes no part in. A picker to recall adds the app's row to
/// both space menus.
#[test]
fn a_focused_global_label_lists_the_keys_a_session_label_lists() {
    let listed = [false, true].map(|global| {
        let mut h = TestHarness::with_size(80, 24);
        h.stoat.key_hints_visible = true;
        h.stoat.last_picker_action = Some("OpenFileFinder");
        match global {
            true => {
                let ws = h.stoat.active_workspace_mut();
                let focus = ws.panes.focus();
                ws.panes.pane_mut(focus).blame = true;
                focus_global(&mut h, label);
            },
            false => show_in_session(&mut h, label),
        }
        h.snapshot();
        let at_rest = rows(&h);
        h.type_keys("space");
        h.snapshot();
        [at_rest, rows(&h)]
    });

    assert_eq!(
        listed[1], listed[0],
        "a global label should list the keys a session label lists",
    );
}

/// Lift the pane that `view` builds in the holder into the main window's
/// column, and give it the focus.
fn focus_global(h: &mut TestHarness, view: fn(&mut Workspace) -> View) {
    let holder = h.stoat.ensure_global_holder();
    let view = view(&mut h.stoat.workspaces[holder]);
    h.stoat
        .add_global_pane(MAIN_WINDOW, view)
        .expect("the main window is open");
    assert!(
        h.stoat.enter_global_focus(),
        "the column should take the focus"
    );
}

/// Show the view that `view` builds in the session on its focused pane.
fn show_in_session(h: &mut TestHarness, view: fn(&mut Workspace) -> View) {
    let ws = h.stoat.active_workspace_mut();
    let view = view(ws);
    let focus = ws.panes.focus();
    ws.panes.pane_mut(focus).view = view;
}

/// A terminal view on a fake session that `ws` holds.
fn terminal(ws: &mut Workspace) -> View {
    let (session, _) = test_fixture::fake_term_session(24, 80);
    View::Terminal(ws.terms.insert(session))
}

fn label(_: &mut Workspace) -> View {
    View::Label("x".into())
}

/// The keys and action of each row the hints box laid out last.
fn rows(h: &TestHarness) -> Vec<(String, String)> {
    h.stoat
        .hints_cache
        .as_ref()
        .expect("the hints box laid out its rows")
        .rows
        .iter()
        .map(|row| (row.keys.clone(), row.action.clone()))
        .collect()
}
