use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Modifier};
use std::collections::HashMap;
use stoat::{
    app::UpdateEffect,
    help::{help_input_mode, Help, HelpInput, HelpScope, SnapshotState},
    keymap::{CompiledKey, ResolvedAction, ResolvedArg},
    test_harness::{keys, TestHarness},
    EventLoop,
};
use stoat_config::Value;

fn active_binding(label: &str, action_name: &str) -> (String, Vec<ResolvedAction>) {
    (
        label.to_owned(),
        vec![ResolvedAction {
            name: action_name.to_owned(),
            args: Vec::new(),
        }],
    )
}

fn active_binding_with_arg(
    label: &str,
    action_name: &str,
    arg_value: Value,
) -> (String, Vec<ResolvedAction>) {
    (
        label.to_owned(),
        vec![ResolvedAction {
            name: action_name.to_owned(),
            args: vec![ResolvedArg {
                name: None,
                value: arg_value,
            }],
        }],
    )
}

fn sample_active() -> Vec<(String, Vec<ResolvedAction>)> {
    vec![
        active_binding("q", "Quit"),
        active_binding("h", "MoveLeft"),
        active_binding("j", "MoveDown"),
        active_binding("k", "MoveUp"),
        active_binding("l", "MoveRight"),
    ]
}

/// Open a help modal in the given test harness with the supplied synthetic
/// `active` bindings. The search input is born in insert mode, so help
/// starts in its Insert sub-mode just as the real `OpenHelp` handler leaves
/// it.
fn open_help_with(h: &mut TestHarness, active: Vec<(String, Vec<ResolvedAction>)>) {
    let executor = h.stoat.executor.clone();
    let active_idx = h.stoat.active_workspace;
    let ws = &mut h.stoat.workspaces[active_idx];
    h.stoat.help = Some(Help::new(
        "normal",
        active,
        HashMap::new(),
        SnapshotState(HashMap::new()),
        ws,
        executor,
    ));
}

/// Dispatch a key through the test harness's top-level key handler so
/// typing flows through `dispatch_help_key` with workspace access.
fn send_key(h: &mut TestHarness, key: KeyEvent) {
    h.stoat.update(Event::Key(key));
}

fn type_str(h: &mut TestHarness, s: &str) {
    for ch in s.chars() {
        send_key(h, keys::key(KeyCode::Char(ch)));
    }
}

fn help_ref(h: &TestHarness) -> &Help {
    h.stoat.help.as_ref().expect("help open")
}

fn filtered_names(h: &TestHarness) -> Vec<&'static str> {
    let help = help_ref(h);
    help.filtered()
        .iter()
        .map(|&i| help.entries()[i].def.name())
        .collect()
}

fn selected_name(h: &TestHarness) -> Option<&'static str> {
    help_ref(h).selected_entry().map(|e| e.def.name())
}

fn input_text(h: &mut TestHarness) -> String {
    let active_idx = h.stoat.active_workspace;
    let ws = &h.stoat.workspaces[active_idx];
    help_ref(h).input_text(ws)
}

#[test]
fn new_active_scope_snapshots_mode_and_bindings() {
    let mut h = TestHarness::default();
    open_help_with(&mut h, sample_active());
    {
        let help = help_ref(&h);
        assert_eq!(help.snapshot_mode(), "normal");
        assert_eq!(help.scope(), HelpScope::Active);
    }
    assert_eq!(help_input_mode(h.stoat.focused_mode()), HelpInput::Insert);
    assert_eq!(
        filtered_names(&h),
        ["MoveLeft", "MoveDown", "MoveUp", "MoveRight", "Quit"],
        "every active binding, in key order",
    );
}

#[test]
fn generation_bumps_on_a_search_change() {
    let mut h = TestHarness::default();
    open_help_with(&mut h, sample_active());
    let before = help_ref(&h).generation;
    type_str(&mut h, "quit");
    assert_ne!(
        help_ref(&h).generation,
        before,
        "typing a search bumps the help generation",
    );
}

#[test]
fn new_all_scope_after_toggle_lists_palette_visible_actions() {
    let mut h = TestHarness::default();
    open_help_with(&mut h, sample_active());
    send_key(&mut h, keys::key(KeyCode::BackTab));
    assert_eq!(help_ref(&h).scope(), HelpScope::All);
    let names = filtered_names(&h);
    assert!(names.contains(&"Quit"));
    assert!(names.contains(&"OpenFile"));
    assert!(!names.contains(&"OpenCommandPalette"));
    assert!(!names.contains(&"OpenHelp"));
}

#[test]
fn typing_filters_by_name_prefix() {
    let mut h = TestHarness::default();
    open_help_with(&mut h, sample_active());
    send_key(&mut h, keys::key(KeyCode::BackTab));
    type_str(&mut h, "Foc");
    let names = filtered_names(&h);
    assert!(!names.is_empty());
    assert!(names.contains(&"FocusLeft"));
    assert!(
        names[0].starts_with("Focus"),
        "expected name-prefix hit first, got {names:?}"
    );
}

#[test]
fn typing_filters_by_short_desc_substring() {
    let mut h = TestHarness::default();
    open_help_with(&mut h, sample_active());
    send_key(&mut h, keys::key(KeyCode::BackTab));
    type_str(&mut h, "exit stoat");
    assert_eq!(filtered_names(&h), vec!["ForceQuitAll", "QuitAll"]);
}

#[test]
fn typing_filters_by_key_label() {
    let mut h = TestHarness::default();
    open_help_with(&mut h, sample_active());
    type_str(&mut h, "j");
    assert!(filtered_names(&h).contains(&"MoveDown"));
}

/// A dial chord is a binding like any other, so the label of the key the
/// user presses finds it on the diff view.
#[test]
fn a_diff_chord_is_found_by_its_key_label() {
    let mut h = TestHarness::default();
    stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .set_diff_view(true);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenHelp);

    let label = CompiledKey {
        code: KeyCode::Char('8'),
        modifiers: KeyModifiers::SUPER,
        any_digit: false,
        wheel: None,
        side_button: None,
    }
    .display_label();
    type_str(&mut h, &label);
    assert_eq!(
        filtered_names(&h),
        ["DiffSyntax"],
        "{label} names the syntax dial and nothing else"
    );
}

#[test]
fn shift_tab_toggles_scope() {
    let mut h = TestHarness::default();
    open_help_with(&mut h, sample_active());
    assert_eq!(help_ref(&h).scope(), HelpScope::Active);
    send_key(&mut h, keys::key(KeyCode::BackTab));
    assert_eq!(help_ref(&h).scope(), HelpScope::All);
    send_key(&mut h, keys::key(KeyCode::BackTab));
    assert_eq!(help_ref(&h).scope(), HelpScope::Active);
}

#[test]
fn down_up_move_selection_and_reset_scroll() {
    let mut h = TestHarness::default();
    open_help_with(&mut h, sample_active());
    h.stoat.help.as_mut().unwrap().detail_scroll = 7;
    send_key(&mut h, keys::key(KeyCode::Down));
    assert_eq!(help_ref(&h).selected(), 1);
    assert_eq!(help_ref(&h).detail_scroll(), 0);
    h.stoat.help.as_mut().unwrap().detail_scroll = 3;
    send_key(&mut h, keys::key(KeyCode::Up));
    assert_eq!(help_ref(&h).selected(), 0);
    assert_eq!(help_ref(&h).detail_scroll(), 0);
}

#[test]
fn ctrl_d_scrolls_detail_forward_ctrl_u_scrolls_back() {
    let mut h = TestHarness::default();
    open_help_with(&mut h, sample_active());
    send_key(&mut h, keys::ctrl('d'));
    assert_eq!(help_ref(&h).detail_scroll(), 5);
    send_key(&mut h, keys::ctrl('d'));
    assert_eq!(help_ref(&h).detail_scroll(), 10);
    send_key(&mut h, keys::ctrl('u'));
    assert_eq!(help_ref(&h).detail_scroll(), 5);
}

#[test]
fn esc_in_insert_switches_to_normal() {
    let mut h = TestHarness::default();
    open_help_with(&mut h, sample_active());
    assert_eq!(help_input_mode(h.stoat.focused_mode()), HelpInput::Insert);
    send_key(&mut h, keys::key(KeyCode::Esc));
    assert_eq!(help_input_mode(h.stoat.focused_mode()), HelpInput::Normal);
}

#[test]
fn esc_in_normal_closes_help() {
    let mut h = TestHarness::default();
    open_help_with(&mut h, sample_active());
    send_key(&mut h, keys::key(KeyCode::Esc));
    send_key(&mut h, keys::key(KeyCode::Esc));
    assert!(h.stoat.help.is_none());
}

#[test]
fn i_returns_to_insert_from_normal() {
    let mut h = TestHarness::default();
    open_help_with(&mut h, sample_active());
    send_key(&mut h, keys::key(KeyCode::Esc));
    send_key(&mut h, keys::key(KeyCode::Char('i')));
    assert_eq!(help_input_mode(h.stoat.focused_mode()), HelpInput::Insert);
}

#[test]
fn normal_mode_j_k_navigate() {
    let mut h = TestHarness::default();
    open_help_with(&mut h, sample_active());
    send_key(&mut h, keys::key(KeyCode::Esc));
    send_key(&mut h, keys::key(KeyCode::Char('j')));
    assert_eq!(help_ref(&h).selected(), 1);
    send_key(&mut h, keys::key(KeyCode::Char('k')));
    assert_eq!(help_ref(&h).selected(), 0);
}

#[test]
fn normal_mode_g_jumps_to_top() {
    let mut h = TestHarness::default();
    open_help_with(&mut h, sample_active());
    send_key(&mut h, keys::key(KeyCode::Down));
    send_key(&mut h, keys::key(KeyCode::Down));
    send_key(&mut h, keys::key(KeyCode::Esc));
    send_key(&mut h, keys::key(KeyCode::Char('g')));
    assert_eq!(help_ref(&h).selected(), 0);
}

#[test]
fn normal_mode_shift_g_jumps_to_bottom() {
    let mut h = TestHarness::default();
    open_help_with(&mut h, sample_active());
    send_key(&mut h, keys::key(KeyCode::Esc));
    send_key(
        &mut h,
        KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE),
    );
    let last = help_ref(&h).filtered().len() - 1;
    assert_eq!(help_ref(&h).selected(), last);
}

#[test]
fn enter_zero_arg_closes_help_on_dispatch() {
    let mut h = TestHarness::default();
    open_help_with(&mut h, sample_active());
    type_str(&mut h, "Quit");
    assert_eq!(selected_name(&h), Some("Quit"));
    send_key(&mut h, keys::key(KeyCode::Enter));
    assert!(h.stoat.help.is_none(), "Dispatch should close help");
}

#[test]
fn enter_bound_entry_with_args_dispatches() {
    let active = vec![active_binding_with_arg(
        "C-o",
        "OpenFile",
        Value::String("/tmp/x.rs".to_owned()),
    )];
    let mut h = TestHarness::default();
    open_help_with(&mut h, active);
    send_key(&mut h, keys::key(KeyCode::Enter));
    assert!(h.stoat.help.is_none(), "Dispatch should close help");
}

#[test]
fn enter_unbound_param_action_is_noop() {
    let mut h = TestHarness::default();
    open_help_with(&mut h, Vec::new());
    send_key(&mut h, keys::key(KeyCode::BackTab));
    type_str(&mut h, "OpenFile");
    assert_eq!(selected_name(&h), Some("OpenFile"));
    send_key(&mut h, keys::key(KeyCode::Enter));
    assert!(
        h.stoat.help.is_some(),
        "unbound param action should stay open"
    );
}

/// A paste edits the input with no key in between, so Tab brings the list
/// up to date with the pasted query before it completes.
#[test]
fn tab_after_a_paste_completes_the_pasted_match() {
    let mut h = TestHarness::default();
    open_help_with(&mut h, sample_active());
    h.stoat.update(Event::Paste("MoveUp".to_owned()));
    send_key(&mut h, keys::key(KeyCode::Tab));
    assert_eq!(input_text(&mut h), "MoveUp");
}

/// Quit is the one sample entry that asks the app to exit, so the effect
/// tells which entry Enter dispatched.
#[test]
fn enter_after_a_paste_dispatches_the_pasted_match() {
    let mut h = TestHarness::default();
    open_help_with(&mut h, sample_active());
    h.stoat.update(Event::Paste("Quit".to_owned()));
    assert_eq!(
        h.stoat.update(Event::Key(keys::key(KeyCode::Enter))),
        UpdateEffect::Quit
    );
}

#[test]
fn selection_clamps_after_narrowing_filter() {
    let mut h = TestHarness::default();
    open_help_with(&mut h, sample_active());
    send_key(&mut h, keys::key(KeyCode::Down));
    send_key(&mut h, keys::key(KeyCode::Down));
    type_str(&mut h, "Quit");
    assert_eq!(help_ref(&h).selected(), 0);
}

#[test]
fn utf8_query_safe() {
    let mut h = TestHarness::default();
    open_help_with(&mut h, sample_active());
    send_key(&mut h, keys::key(KeyCode::Char('é')));
    assert_eq!(input_text(&mut h), "é");
    send_key(&mut h, keys::key(KeyCode::Backspace));
    assert_eq!(input_text(&mut h), "");
}

#[test]
fn backspace_refilters() {
    let mut h = TestHarness::default();
    open_help_with(&mut h, sample_active());
    send_key(&mut h, keys::key(KeyCode::BackTab));
    type_str(&mut h, "Focus");
    let narrow = help_ref(&h).filtered().len();
    for _ in 0..5 {
        send_key(&mut h, keys::key(KeyCode::Backspace));
    }
    assert_eq!(input_text(&mut h), "");
    assert!(help_ref(&h).filtered().len() > narrow);
}

#[test]
fn help_opens_searches_closes_end_to_end() {
    let mut h = TestHarness::default();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenHelp);
    h.type_text("quit");
    h.type_keys("escape escape");
    let frame = h.snapshot();
    assert_eq!(frame.mode, "normal");
}

#[test]
fn a_count_steps_the_help_list_and_g_selects_the_nth() {
    let mut h = TestHarness::default();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenHelp);
    h.type_keys("escape");
    let last = help_ref(&h).filtered().len() - 1;

    let walked: Vec<usize> = ["2 j", "G", "3 G", "9 k", "9 9 9 9 9 9 9 9 9 9 j"]
        .into_iter()
        .map(|keys| {
            h.type_keys(keys);
            help_ref(&h).selected()
        })
        .collect();

    assert_eq!(
        walked,
        [2, last, 2, 0, last],
        "a count steps and clamps, a bare G selects the last row, and a count before G \
         selects that row"
    );
}

#[test]
fn help_detail_lists_the_follow_changes_binding_and_condition() {
    // The bindings table follows the long description, so the pane needs
    // the rows of a taller terminal to show it.
    let mut h = TestHarness::with_size(120, 50);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenHelp);
    send_key(&mut h, keys::key(KeyCode::BackTab));
    type_str(&mut h, "FollowChanges");

    let content = h.snapshot().content.clone();
    assert!(
        content.contains("FollowChanges, SetMode(normal)"),
        "detail names the whole action sequence:\n{content}"
    );
    assert!(
        content.contains("mode == space_git"),
        "detail shows the binding's condition:\n{content}"
    );
}

#[test]
fn active_scope_surfaces_set_mode_bindings() {
    let active = vec![active_binding_with_arg(
        "i",
        "SetMode",
        Value::Ident("insert".to_owned()),
    )];
    let mut h = TestHarness::default();
    open_help_with(&mut h, active);
    assert_eq!(filtered_names(&h), vec!["SetMode"]);
    let help = help_ref(&h);
    let entry = help.selected_entry().unwrap();
    assert_eq!(entry.def.name(), "SetMode");
    assert_eq!(entry.key_label.as_deref(), Some("i"));
    assert!(!entry.bound_args.is_empty());
}

/// `OpenFileFinder` is chosen because completing it leaves its own
/// name-extensions on the list rather than narrowing to a single row. A
/// cursor left at its old index therefore stays in range and points at
/// `OpenFileFinderHSplit`, which the clamp in `refilter` would not catch.
#[test]
fn tab_completes_the_selected_entry_and_keeps_it_selected() {
    let mut h = TestHarness::default();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenHelp);
    h.type_keys("backtab");
    h.type_text("openfile");
    let _ = h.snapshot();
    assert_eq!(
        h.stoat.help.as_ref().unwrap().entry_names(),
        [
            "OpenFile",
            "OpenFileFinder",
            "OpenFileFinderHSplit",
            "OpenFileFinderVSplit"
        ],
    );

    h.type_keys("down");
    let _ = h.snapshot();
    h.type_keys("tab");
    let _ = h.snapshot();

    let help = h.stoat.help.as_ref().unwrap();
    assert_eq!(
        help.input_text(h.stoat.active_workspace()),
        "OpenFileFinder",
        "Tab completes the highlighted action name into the search input"
    );
    assert_eq!(
        help.entry_names(),
        [
            "OpenFileFinder",
            "OpenFileFinderHSplit",
            "OpenFileFinderVSplit"
        ],
        "the completed name still matches its extensions, so the list reshuffles"
    );
    assert_eq!(
        help.selected_entry().map(|e| e.def.name()),
        Some("OpenFileFinder"),
        "the completed action stays selected"
    );
}

#[test]
fn tab_with_an_empty_help_list_leaves_the_input_unchanged() {
    let mut h = TestHarness::default();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenHelp);
    h.type_text("zzzznomatch");
    let _ = h.snapshot();
    assert!(h.stoat.help.as_ref().unwrap().entry_names().is_empty());

    h.type_keys("tab");
    let _ = h.snapshot();

    assert_eq!(
        h.stoat
            .help
            .as_ref()
            .unwrap()
            .input_text(h.stoat.active_workspace()),
        "zzzznomatch",
        "Tab with no selectable row leaves the query unchanged"
    );
}

#[test]
fn snapshot_help_active_default() {
    let mut h = TestHarness::default();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenHelp);
    h.assert_snapshot("help_active_default");
}

#[test]
fn snapshot_help_filter_typing() {
    let mut h = TestHarness::default();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenHelp);
    h.type_text("move");
    h.assert_snapshot("help_filter_typing");
}

#[test]
fn snapshot_help_all_scope_after_shift_tab() {
    let mut h = TestHarness::default();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenHelp);
    h.type_keys("backtab");
    h.assert_snapshot("help_all_scope_after_shift_tab");
}

#[test]
fn snapshot_help_normal_mode() {
    let mut h = TestHarness::default();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenHelp);
    h.type_keys("escape");
    h.assert_snapshot("help_normal_mode");
}

/// A live binding's row ends in `live`, and a row whose predicates fail where
/// help opened ends in `not here`. `OpenAbove` is bound to `O` in normal
/// mode and again in select mode, and help opens from normal mode.
#[test]
fn a_binding_row_says_whether_it_is_live() {
    let mut h = TestHarness::with_size(120, 50);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenHelp);
    h.type_text("openabove");
    let _ = h.snapshot();
    let text = h.rendered_text();

    let statuses: Vec<&str> = text
        .lines()
        .filter_map(|line| {
            ["\u{25CF} live", "\u{25CB} not here"]
                .into_iter()
                .find(|status| line.contains(status))
        })
        .collect();
    assert_eq!(
        statuses,
        ["\u{25CF} live", "\u{25CB} not here"],
        "the normal-mode binding, then the select-mode one:\n{text}",
    );
}

/// A filtered row marks the needle in its name with the list's match style.
/// The needle starts the first row's name, so its first chars carry the mark
/// and the char after them does not.
#[test]
fn a_filtered_row_marks_the_needle_in_its_name() {
    let mut h = TestHarness::default();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenHelp);
    h.type_text("move");
    let _ = h.snapshot();

    let list = stoat::test_fixture::help_layout(&h).list;
    let buf = h.rendered_buffer();
    let text: String = (list.x..list.x + list.width)
        .map(|x| buf[(x, list.y)].symbol())
        .collect();
    let start = text[..text
        .find("Move")
        .expect("the first row names a Move action")]
        .chars()
        .count() as u16;
    let marks: Vec<_> = (0..5)
        .map(|i| {
            let cell = &buf[(list.x + start + i, list.y)];
            (cell.fg, cell.modifier)
        })
        .collect();

    let matched = (Color::Rgb(0xe8, 0xbd, 0x6a), Modifier::BOLD);
    assert_eq!(
        marks,
        [
            matched,
            matched,
            matched,
            matched,
            (Color::Rgb(0xdf, 0xe2, 0xe8), Modifier::empty()),
        ],
        "the M, o, v, e of the name, then the next char: {text:?}",
    );
}
