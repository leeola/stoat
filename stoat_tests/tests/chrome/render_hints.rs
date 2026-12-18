use crossterm::event::{KeyCode, KeyModifiers};
use stoat::{app, keymap::CompiledKey, pane::View, test_harness::TestHarness, window::MAIN_WINDOW};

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

/// The toggled box shows over the session, and stays down while a Global
/// Pane holds the focus.
#[test]
fn the_hints_box_stays_down_while_a_global_pane_holds_the_focus() {
    let shown = [false, true].map(|global| {
        let mut h = TestHarness::with_size(80, 24);
        h.stoat.key_hints_visible = true;
        h.stoat
            .add_global_pane(MAIN_WINDOW, View::Label("x".into()))
            .expect("the main window is open");
        h.stoat.global_focus = global;
        h.snapshot();
        h.stoat.hints_cache.is_some()
    });

    assert_eq!(
        shown,
        [true, false],
        "the hints box should stay down while a global pane holds the focus",
    );
}
