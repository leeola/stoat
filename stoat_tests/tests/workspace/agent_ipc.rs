use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;
use std::path::{Path, PathBuf};
use stoat::{
    EventLoop,
    agent_ipc::{AgentControl, AgentQuery, BridgeOutcome, answer_agent_query},
    test_fixture::{install_two_servers, open_buffer, seed},
    test_harness::TestHarness,
};
use tokio::sync::{
    mpsc::{UnboundedReceiver, UnboundedSender, error::TryRecvError},
    oneshot,
};

#[test]
fn lsp_status_lists_each_running_server() {
    use lsp_types::{HoverProviderCapability, ServerCapabilities};
    let mut h = TestHarness::with_size(80, 24);
    let _ = install_two_servers(
        &mut h,
        ServerCapabilities {
            hover_provider: Some(HoverProviderCapability::Simple(true)),
            ..ServerCapabilities::default()
        },
    );

    let uid = h.stoat.active_workspace().uid();
    let (tx, mut rx) = oneshot::channel();
    answer_agent_query(&mut h.stoat, uid, AgentQuery::LspStatus, tx);
    let value = rx.try_recv().expect("lsp-status reply");

    assert_eq!(value["active"], serde_json::json!(true));
    let mut servers: Vec<(&str, &Value)> = value["servers"]
        .as_array()
        .expect("servers array")
        .iter()
        .map(|s| (s["name"].as_str().expect("server name"), &s["pid"]))
        .collect();
    servers.sort_by_key(|(name, _)| *name);
    assert_eq!(
        servers,
        [
            ("default", &Value::Null),
            ("primary", &Value::Null),
            ("secondary", &Value::Null),
        ],
        "the harness's sole fake and both installed fakes, none with a pid",
    );
}

/// Open a terminal in the focused pane and report its id and token.
fn terminal_in_focused_pane(h: &mut TestHarness) -> (stoat::term_session::TermId, u64) {
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);
    let ws = h.stoat.active_workspace();
    let stoat::pane::View::Terminal(term_id) = ws.panes.pane(ws.panes.focus()).view else {
        panic!("the terminal action should leave a terminal in the focused pane");
    };
    (term_id, ws.terms[term_id].token)
}

/// The file `pane` shows, or `None` when it shows anything but an editor.
fn shown_path(h: &TestHarness, pane: stoat::pane::PaneId) -> Option<PathBuf> {
    let ws = h.stoat.active_workspace();
    let stoat::pane::View::Editor(editor_id) = ws.panes.pane(pane).view else {
        return None;
    };
    let buffer_id = ws.editors.get(editor_id)?.buffer_id;
    ws.buffers.path_for(buffer_id).map(|p| p.to_path_buf())
}

fn open_in_term(
    h: &mut TestHarness,
    term: u64,
    paths: Vec<PathBuf>,
) -> (stoat::app::UpdateEffect, oneshot::Receiver<bool>) {
    request_open_in_term(h, term, paths, None)
}

/// Open `paths` as a request that waits, and return its answer and the
/// receiver the held buffers report to.
fn open_in_term_held(
    h: &mut TestHarness,
    term: u64,
    paths: Vec<PathBuf>,
) -> (oneshot::Receiver<bool>, UnboundedReceiver<BridgeOutcome>) {
    let (hold_tx, hold_rx) = tokio::sync::mpsc::unbounded_channel();
    let (_, done_rx) = request_open_in_term(h, term, paths, Some(hold_tx));
    (done_rx, hold_rx)
}

fn request_open_in_term(
    h: &mut TestHarness,
    term: u64,
    paths: Vec<PathBuf>,
    hold: Option<UnboundedSender<BridgeOutcome>>,
) -> (stoat::app::UpdateEffect, oneshot::Receiver<bool>) {
    let uid = h.stoat.active_workspace().uid();
    let (done_tx, done_rx) = oneshot::channel();
    let effect = h.stoat.handle_agent_control(AgentControl::Open {
        uid,
        client: 0,
        term: Some(term),
        paths,
        split: false,
        hold,
        done: done_tx,
    });
    (effect, done_rx)
}

/// Open `paths` with no terminal named, as an agent's `$EDITOR` or a shell
/// outside any pane asks.
pub(crate) fn open_with_no_terminal(h: &mut TestHarness, paths: Vec<PathBuf>, split: bool) {
    let uid = h.stoat.active_workspace().uid();
    h.stoat.handle_agent_control(AgentControl::Open {
        uid,
        client: 0,
        term: None,
        paths,
        split,
        hold: None,
        done: oneshot::channel().0,
    });
}

#[test]
fn an_open_with_no_terminal_and_split_opens_beside_the_focused_pane() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);
    let before = h.stoat.active_workspace().panes.focus();

    open_with_no_terminal(&mut h, vec![root.join("a.rs")], true);

    let ws = h.stoat.active_workspace();
    let after = ws.panes.focus();
    assert_eq!(
        (
            ws.panes.split_pane_ids().len(),
            shown_path(&h, before),
            shown_path(&h, after),
        ),
        (2, None, Some(root.join("a.rs"))),
        "the scratch pane keeps its view and the file opens in a new split",
    );
}

#[test]
fn an_open_with_no_terminal_and_no_split_uses_the_focused_pane() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);
    let focus = h.stoat.active_workspace().panes.focus();

    open_with_no_terminal(&mut h, vec![root.join("a.rs")], false);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            ws.panes.split_pane_ids().len(),
            ws.panes.focus(),
            shown_path(&h, focus),
        ),
        (1, focus, Some(root.join("a.rs"))),
    );
}

#[test]
fn an_open_with_no_terminal_and_no_split_keeps_a_focused_process_pane() {
    let after_open = |show: fn(&mut TestHarness)| {
        let mut h = TestHarness::with_size(80, 24);
        let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);
        h.stoat.set_agent_socket_dir("/state".into());
        show(&mut h);
        let (process, view) = {
            let ws = h.stoat.active_workspace();
            let focus = ws.panes.focus();
            (focus, ws.panes.pane(focus).view.clone())
        };

        open_with_no_terminal(&mut h, vec![root.join("a.rs")], false);

        let ws = h.stoat.active_workspace();
        let beside = ws
            .panes
            .split_pane_ids()
            .into_iter()
            .find(|&pane| pane != process);
        (
            stoat::workspace::view_kind(&view),
            ws.panes.focus() == process && ws.panes.pane(process).view == view,
            beside.and_then(|pane| shown_path(&h, pane)) == Some(root.join("a.rs")),
        )
    };

    assert_eq!(
        [
            after_open(|h| {
                stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SpawnClaude);
            }),
            after_open(|h| {
                stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);
            }),
            after_open(|h| {
                h.open_run();
            }),
        ],
        [
            ("agent", true, true),
            ("terminal", true, true),
            ("run", true, true)
        ],
        "the process pane keeps its view and focus, and the file opens beside it",
    );
}

/// Split a labelled pane beside the focused one and leave focus on it, so a
/// request landing on the terminal's pane is the token's doing rather than
/// the fallback's.
fn focus_a_pane_beside(h: &mut TestHarness) -> stoat::pane::PaneId {
    let ws = h.stoat.active_workspace_mut();
    let side = ws.panes.split(stoat::pane::Axis::Vertical);
    ws.panes.pane_mut(side).view = stoat::pane::View::Label("side".into());
    side
}

#[test]
fn open_in_term_covers_the_named_terminal_and_keeps_it_reachable() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);
    let (term_id, token) = terminal_in_focused_pane(&mut h);
    let term_pane = h.stoat.active_workspace().panes.focus();
    let side = focus_a_pane_beside(&mut h);

    let (effect, mut done_rx) = open_in_term(&mut h, token, vec![root.join("a.rs")]);

    assert_eq!(effect, stoat::app::UpdateEffect::Redraw);
    assert_eq!(
        shown_path(&h, term_pane),
        Some(root.join("a.rs")),
        "the token names the pane, not the focus",
    );
    assert_eq!(shown_path(&h, side), None, "the focused pane is untouched");
    let ws = h.stoat.active_workspace();
    assert!(
        matches!(ws.panes.pane(term_pane).prev_view, Some(stoat::pane::View::Terminal(t)) if t == term_id),
        "the live shell stays reachable behind the buffer",
    );
    assert!(
        ws.terms.contains_key(term_id),
        "covering a terminal does not end its session",
    );
    assert_eq!(
        ws.panes.focus(),
        term_pane,
        "focus follows the buffer that just opened",
    );
    assert_eq!(h.stoat.focused_mode(), "normal");
    done_rx.try_recv().expect("the caller is unparked");
}

#[test]
fn write_quit_on_a_buffer_over_a_shell_returns_to_the_shell() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);
    let (term_id, token) = terminal_in_focused_pane(&mut h);
    open_in_term(&mut h, token, vec![root.join("a.rs")]);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::WriteQuit);
    h.settle();

    let ws = h.stoat.active_workspace();
    let shell_back = matches!(
        ws.panes.pane(ws.panes.focus()).view,
        stoat::pane::View::Terminal(t) if t == term_id
    );
    assert_eq!(
        (shell_back, h.stoat.quit_requested),
        (true, false),
        "the landed write returns the pane to its shell and keeps the app",
    );
}

#[test]
fn open_in_term_with_an_unknown_token_uses_the_focused_pane() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);
    let (term_id, token) = terminal_in_focused_pane(&mut h);
    let term_pane = h.stoat.active_workspace().panes.focus();
    let side = focus_a_pane_beside(&mut h);

    let (_, mut done_rx) = open_in_term(&mut h, token + 1, vec![root.join("a.rs")]);

    assert_eq!(shown_path(&h, side), Some(root.join("a.rs")));
    let ws = h.stoat.active_workspace();
    assert!(
        matches!(ws.panes.pane(term_pane).view, stoat::pane::View::Terminal(t) if t == term_id),
        "an unresolved token leaves the terminal showing",
    );
    assert!(
        ws.panes.pane(side).prev_view.is_none(),
        "an unresolved token records no return view",
    );
    assert!(ws.terms.contains_key(term_id));
    done_rx.try_recv().expect("the caller is unparked");
}

#[test]
fn open_in_term_splits_a_pane_per_extra_path() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n"), ("b.rs", "fn b() {}\n")]);
    let (_, token) = terminal_in_focused_pane(&mut h);
    let first = h.stoat.active_workspace().panes.focus();

    let (_, mut done_rx) = open_in_term(&mut h, token, vec![root.join("a.rs"), root.join("b.rs")]);

    let panes = h.stoat.active_workspace().panes.split_pane_ids();
    assert_eq!(panes.len(), 2, "the second path splits a pane of its own");
    let second = panes
        .into_iter()
        .find(|&id| id != first)
        .expect("split pane");
    assert_eq!(shown_path(&h, first), Some(root.join("a.rs")));
    assert_eq!(shown_path(&h, second), Some(root.join("b.rs")));
    done_rx.try_recv().expect("the caller is unparked");
}

/// How many split panes show terminal `term_id`.
fn panes_showing_terminal(h: &TestHarness, term_id: stoat::term_session::TermId) -> usize {
    let ws = h.stoat.active_workspace();
    ws.panes
        .split_pane_ids()
        .into_iter()
        .filter(|&id| {
            let view = &ws.panes.pane(id).view;
            matches!(view, stoat::pane::View::Terminal(t) if *t == term_id)
        })
        .count()
}

/// A directory reads as an error, so neither path opens, and the split for
/// the second keeps an empty editor rather than a second view of the shell.
#[test]
fn open_in_term_with_two_unopenable_paths_keeps_the_shell_in_one_pane() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("d/x.rs", ""), ("e/y.rs", "")]);
    let (term_id, token) = terminal_in_focused_pane(&mut h);

    let _ = open_in_term(&mut h, token, vec![root.join("d"), root.join("e")]);

    assert_eq!(panes_showing_terminal(&h, term_id), 1);
}

#[test]
fn an_unopenable_later_path_gets_an_editor_of_its_own() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n"), ("d/x.rs", "")]);
    let (_, token) = terminal_in_focused_pane(&mut h);

    let _ = open_in_term(&mut h, token, vec![root.join("a.rs"), root.join("d")]);

    let ws = h.stoat.active_workspace();
    let editors: Vec<_> = ws
        .panes
        .split_pane_ids()
        .into_iter()
        .filter_map(|id| match ws.panes.pane(id).view {
            stoat::pane::View::Editor(editor) => Some(editor),
            _ => None,
        })
        .collect();
    assert_eq!(editors.len(), 2, "both split panes show an editor");
    assert_ne!(editors[0], editors[1], "and not the same one");
}

#[test]
fn a_failed_agent_open_leaves_no_second_view_of_the_focused_terminal() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("d/x.rs", "")]);
    let (term_id, _) = terminal_in_focused_pane(&mut h);
    let uid = h.stoat.active_workspace().uid();
    let (hold, _hold_rx) = tokio::sync::mpsc::unbounded_channel();

    let _ = h.stoat.handle_agent_control(AgentControl::Open {
        uid,
        client: 0,
        term: None,
        paths: vec![root.join("d")],
        split: true,
        hold: Some(hold),
        done: oneshot::channel().0,
    });

    assert_eq!(panes_showing_terminal(&h, term_id), 1);
}

/// A directory opens nothing, so the shell still covers the file, and its exit
/// in the last pane shows the file again.
#[test]
fn an_open_in_term_that_shows_nothing_keeps_the_view_behind_the_shell() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n"), ("d/x.rs", "")]);
    h.open_file(&root.join("a.rs"));
    let pane = h.stoat.active_workspace().panes.focus();
    let shell = h.open_shell();

    h.open_from_shell(shell, &root.join("d"));
    h.exit_shell(shell);

    assert_eq!(shown_path(&h, pane), Some(root.join("a.rs")));
}

/// A file that reads on the pool lands in front of the shell that asked for
/// it, and the view that the shell covered goes.
#[test]
fn a_file_read_on_the_pool_lands_in_front_of_its_shell() {
    let mut h = TestHarness::with_size(80, 24);
    let path = seed_huge_file(&mut h);
    let shell = h.open_shell();

    h.open_from_shell(shell, &path);
    stoat::buffer_lifecycle::install_pending_opens(&mut h.stoat);

    let ws = h.stoat.active_workspace();
    let pane = ws.panes.focus();
    assert_eq!(
        (
            shown_path(&h, pane),
            ws.panes.pane(pane).prev_view.clone(),
            ws.editors.len(),
        ),
        (Some(path), Some(stoat::pane::View::Terminal(shell)), 1),
    );
}

#[test]
fn a_deferred_open_in_term_keeps_the_next_keys_from_the_shell() {
    let mut h = TestHarness::with_size(80, 24);
    let path = seed_huge_file(&mut h);
    let (term_id, token) = terminal_in_focused_pane(&mut h);

    let (_, mut done_rx) = open_in_term(&mut h, token, vec![path]);

    let ws = h.stoat.active_workspace();
    assert!(
        matches!(ws.panes.pane(ws.panes.focus()).view, stoat::pane::View::Terminal(t) if t == term_id),
        "a deferred open leaves the shell on screen",
    );
    h.stoat.update(Event::Key(KeyEvent::new(
        KeyCode::Char('x'),
        KeyModifiers::NONE,
    )));
    assert!(
        h.fake_terminal().sent_bytes().is_empty(),
        "the next keys are the user's, not the shell's",
    );
    done_rx.try_recv().expect("the caller is unparked");
}

#[test]
fn open_in_term_with_no_paths_still_unparks_the_caller() {
    let mut h = TestHarness::with_size(80, 24);
    let (_, token) = terminal_in_focused_pane(&mut h);

    let (effect, mut done_rx) = open_in_term(&mut h, token, Vec::new());

    assert_eq!(effect, stoat::app::UpdateEffect::None);
    done_rx.try_recv().expect("the caller is unparked");
}

#[test]
fn a_held_open_in_term_waits_for_every_buffer_it_opened() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n"), ("b.rs", "fn b() {}\n")]);
    let (term_id, token) = terminal_in_focused_pane(&mut h);
    let term_pane = h.stoat.active_workspace().panes.focus();

    let (mut done_rx, mut hold_rx) =
        open_in_term_held(&mut h, token, vec![root.join("a.rs"), root.join("b.rs")]);
    let opened = (done_rx.try_recv(), hold_rx.try_recv());

    let split = h.stoat.active_workspace().panes.focus();
    stoat::action_handlers::close_pane_by_id(&mut h.stoat, split);
    let after_split = [hold_rx.try_recv(), hold_rx.try_recv()];

    h.stoat.active_workspace_mut().panes.set_focus(term_pane);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Quit);
    let after_quit = [hold_rx.try_recv(), hold_rx.try_recv()];

    let ws = h.stoat.active_workspace();
    let shell_back = matches!(
        ws.panes.pane(term_pane).view,
        stoat::pane::View::Terminal(t) if t == term_id
    );
    assert_eq!(
        (opened, after_split, after_quit, shell_back),
        (
            (Ok(true), Err(TryRecvError::Empty)),
            [Ok(BridgeOutcome::Closed), Err(TryRecvError::Empty)],
            [Ok(BridgeOutcome::Closed), Err(TryRecvError::Disconnected)],
            true,
        ),
    );
}

/// A table and a data diff show their file, so a quit on either one closes the
/// file, both for the command that waits on it and in the buffer list. A Run
/// view that takes the place of either one closes nothing, and the command goes
/// on waiting. No way leaves an editor, a table or a data diff behind, except
/// the editor of the Run view.
#[test]
fn a_held_file_closes_with_its_table_and_its_data_diff() {
    let [table, diff, run, quit]: [&dyn stoat_action::Action; 4] = [
        &stoat_action::TableView,
        &stoat_action::DiffFiles { rev: None },
        &stoat_action::OpenRun,
        &stoat_action::Quit,
    ];
    let after = |last: &dyn stoat_action::Action| {
        [
            ("t.csv", None),
            ("t.csv", Some(diff)),
            ("o.json", Some(table)),
            ("o.json", Some(diff)),
        ]
        .map(|(file, step)| {
            let mut h = TestHarness::with_size(80, 24);
            let mut hold_rx = open_held_data_file(&mut h, file);
            if let Some(step) = step {
                stoat::action_handlers::dispatch(&mut h.stoat, step);
            }
            let shown = h.stoat.current_view();

            stoat::action_handlers::dispatch(&mut h.stoat, last);
            let ws = h.stoat.active_workspace();
            let open = ws.buffers.open_paths().len();
            let left = [ws.editors.len(), ws.tables.len(), ws.data_diffs.len(), open];
            (shown, hold_rx.try_recv(), left)
        })
    };

    let views = ["table", "data_diff", "table", "data_diff"].map(Some);
    assert_eq!(
        [after(quit), after(run)],
        [
            views.map(|view| (view, Ok(BridgeOutcome::Closed), [0, 0, 0, 0])),
            views.map(|view| (view, Err(TryRecvError::Empty), [1, 0, 0, 1])),
        ],
    );
}

/// A table parked behind its file's text shows nothing, so the command that
/// waits on the file hears once the text closes. A quit on the data diff over
/// the text closes it, and so does the end of its tab, which leaves the file in
/// the buffer list.
#[test]
fn a_held_file_closes_for_its_command_with_a_table_parked_behind_it() {
    let [text, table, diff, quit]: [&dyn stoat_action::Action; 4] = [
        &stoat_action::ShowText,
        &stoat_action::TableView,
        &stoat_action::DiffFiles { rev: None },
        &stoat_action::Quit,
    ];
    let [new_tab, toggle_tab, close_tab]: [&dyn stoat_action::Action; 3] = [
        &stoat_action::NewTab,
        &stoat_action::ToggleTab,
        &stoat_action::CloseTab,
    ];

    let heard = [
        ("o.json", vec![table, table, diff], quit),
        ("o.json", vec![table, table, new_tab, toggle_tab], close_tab),
        ("t.csv", vec![text, new_tab, toggle_tab], close_tab),
    ]
    .map(|(file, steps, last)| {
        let mut h = TestHarness::with_size(80, 24);
        let mut hold_rx = open_held_data_file(&mut h, file);
        for step in steps {
            stoat::action_handlers::dispatch(&mut h.stoat, step);
            h.settle();
        }
        let tables = &h.stoat.active_workspace().tables;
        let parked: Vec<bool> = tables.values().map(|table| table.parked).collect();

        stoat::action_handlers::dispatch(&mut h.stoat, last);
        h.settle();
        let ws = h.stoat.active_workspace();
        let left = [ws.tables.len(), ws.buffers.open_paths().len()];
        (parked, hold_rx.try_recv(), left)
    });

    assert_eq!(
        heard,
        [[0, 0], [0, 1], [0, 1]].map(|left| (vec![true], Ok(BridgeOutcome::Closed), left)),
    );
}

/// A commits list, a changes view and the conflict view do not show the file
/// beneath them, so a quit on one of them leaves that file open. The command
/// that waits on the file hears once the file itself closes.
#[test]
fn a_held_file_outlives_a_quit_on_the_view_that_covers_it() {
    let covers: [&dyn stoat_action::Action; 3] = [
        &stoat_action::OpenCommits,
        &stoat_action::DiffChanges,
        &stoat_action::Conflict,
    ];
    let path = Path::new("/repo/o.json");
    let heard = covers.map(|cover| {
        let mut h = TestHarness::with_size(80, 24);
        let mut hold_rx = open_held_data_file(&mut h, "o.json");
        h.fake_git().add_repo("/repo").conflicted_file(
            "c.rs",
            Some("base\n"),
            Some("ours\n"),
            Some("theirs\n"),
        );
        stoat::action_handlers::dispatch(&mut h.stoat, cover);
        h.settle();
        let shown = h.stoat.current_view();

        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Quit);
        let open = h.stoat.active_workspace().buffers.id_for_path(path);
        let after_view = (open.is_some(), hold_rx.try_recv());

        h.open_file(path);
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Quit);
        (shown, after_view, hold_rx.try_recv())
    });

    assert_eq!(
        heard,
        ["commits", "diff_changes", "conflict"].map(|view| {
            let after_view = (true, Err(TryRecvError::Empty));
            (Some(view), after_view, Ok(BridgeOutcome::Closed))
        }),
    );
}

/// Stage a csv and a JSON file with a value changed in each, and open `file` of
/// the two in a shell's pane as a command that waits on it does.
fn open_held_data_file(h: &mut TestHarness, file: &str) -> UnboundedReceiver<BridgeOutcome> {
    h.stage_review_scenario(
        "/repo",
        &[
            ("t.csv", "n\n1\n", "n\n2\n"),
            ("o.json", "[{\"n\": 1}]\n", "[{\"n\": 2}]\n"),
        ],
    );
    let (_, token) = terminal_in_focused_pane(h);
    let (_, hold_rx) = open_in_term_held(h, token, vec![PathBuf::from("/repo").join(file)]);
    h.settle();
    hold_rx
}

#[test]
fn a_held_open_in_term_that_opens_nothing_holds_nothing() {
    let mut h = TestHarness::with_size(80, 24);
    let path = seed_unreadable_file(&mut h);
    let (_, token) = terminal_in_focused_pane(&mut h);

    let (mut done_rx, mut hold_rx) = open_in_term_held(&mut h, token, vec![path]);

    assert_eq!(
        (done_rx.try_recv(), hold_rx.try_recv()),
        (Ok(false), Err(TryRecvError::Disconnected)),
    );
}

#[test]
fn a_held_open_in_term_is_labelled_for_the_foreground_process() {
    for (foreground, label) in [(None, "shell"), (Some("git"), "git")] {
        let mut h = TestHarness::with_size(80, 24);
        let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);
        if let Some(name) = foreground {
            h.fake_terminal().set_foreground_name(name);
        }
        let (_, token) = terminal_in_focused_pane(&mut h);

        let _parked = open_in_term_held(&mut h, token, vec![root.join("a.rs")]);
        let opened = stoat::app::focused_editor_mut(&mut h.stoat)
            .expect("the open covers the terminal's pane")
            .buffer_id;

        assert_eq!(
            h.stoat.active_workspace().held_buffer_labels(),
            [(opened, label.to_string())],
            "foreground process {foreground:?}",
        );
    }
}

/// A file that reads on the blocking pool holds the caller from the start.
/// The buffer the read installs as releases the caller when it leaves the
/// editor.
#[test]
fn a_held_open_in_term_waits_for_a_file_read_on_the_pool() {
    let mut h = TestHarness::with_size(80, 24);
    let path = seed_huge_file(&mut h);
    let (_, token) = terminal_in_focused_pane(&mut h);

    let (mut done_rx, mut hold_rx) = open_in_term_held(&mut h, token, vec![path]);
    let opened = (done_rx.try_recv(), hold_rx.try_recv());

    h.settle();
    stoat::buffer_lifecycle::install_pending_opens(&mut h.stoat);
    let buffer = stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("the read lands in the terminal's pane")
        .buffer_id;
    let labels = h.stoat.active_workspace().held_buffer_labels();

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Quit);
    let after_quit = [hold_rx.try_recv(), hold_rx.try_recv()];

    assert_eq!(
        (opened, labels, after_quit),
        (
            (Ok(true), Err(TryRecvError::Empty)),
            vec![(buffer, "shell".to_string())],
            [Ok(BridgeOutcome::Closed), Err(TryRecvError::Disconnected)],
        ),
    );
}

/// A file that was opened in the pane since keeps the awaited one off the
/// screen. Its caller waits no longer, since the reader has nothing to close.
#[test]
fn a_held_open_in_term_ends_when_no_pane_shows_its_file() {
    let mut h = TestHarness::with_size(80, 24);
    let path = seed_huge_file(&mut h);
    let (_, token) = terminal_in_focused_pane(&mut h);
    let (_done_rx, mut hold_rx) = open_in_term_held(&mut h, token, vec![path]);

    let small = h.write_file("small.txt", "small\n");
    h.open_file(&small);
    h.settle();
    stoat::buffer_lifecycle::install_pending_opens(&mut h.stoat);

    assert_eq!(
        (
            h.stoat.active_workspace().held_buffer_labels(),
            hold_rx.try_recv(),
        ),
        (Vec::new(), Err(TryRecvError::Disconnected)),
    );
}

/// A caller that goes away while its file still reads leaves no waiter on
/// the buffer the read installs as.
#[test]
fn a_held_client_gone_before_its_read_lands_parks_nothing() {
    let mut h = TestHarness::with_size(80, 24);
    let path = seed_huge_file(&mut h);
    let (_, token) = terminal_in_focused_pane(&mut h);
    let term_pane = h.stoat.active_workspace().panes.focus();
    let (_done_rx, mut hold_rx) = open_in_term_held(&mut h, token, vec![path.clone()]);

    let uid = h.stoat.active_workspace().uid();
    h.stoat
        .handle_agent_control(AgentControl::ClientGone { uid, client: 0 });
    h.settle();
    stoat::buffer_lifecycle::install_pending_opens(&mut h.stoat);

    assert_eq!(
        (
            shown_path(&h, term_pane),
            h.stoat.active_workspace().held_buffer_labels(),
            hold_rx.try_recv(),
        ),
        (Some(path), Vec::new(), Err(TryRecvError::Disconnected)),
    );
}

/// Seed a file past the inline-read ceiling, so its open lands on the pool
/// and the pane still shows the shell when the handler returns.
fn seed_huge_file(h: &mut TestHarness) -> PathBuf {
    let root = PathBuf::from("/big");
    let path = root.join("huge.txt");
    h.fake_fs().insert_file(&path, vec![b'x'; (1 << 20) + 16]);
    h.stoat.active_workspace_mut().git_root = root;
    path
}

/// Seed a small file whose bytes are not UTF-8, so its read fails and its
/// open opens nothing.
fn seed_unreadable_file(h: &mut TestHarness) -> PathBuf {
    let root = PathBuf::from("/latin1");
    let path = root.join("cafe.txt");
    h.fake_fs().insert_file(&path, b"caf\xe9\n");
    h.stoat.active_workspace_mut().git_root = root;
    path
}

#[test]
fn query_diagnostics_returns_seeded_set() {
    use lsp_types::Diagnostic;

    let mut h = TestHarness::with_size(40, 10);
    let path = PathBuf::from("/proj/a.rs");
    let diagnostic = Diagnostic {
        message: "boom".into(),
        ..Default::default()
    };
    h.seed_diagnostics(path.clone(), vec![diagnostic.clone()]);

    let uid = h.stoat.active_workspace().uid();
    let (reply_tx, mut reply_rx) = oneshot::channel();
    h.stoat.handle_agent_control(AgentControl::Query {
        uid,
        request: AgentQuery::Diagnostics { path: Some(path) },
        reply: reply_tx,
    });

    let value = reply_rx.try_recv().expect("synchronous diagnostics reply");
    let got: Vec<Diagnostic> = serde_json::from_value(value).unwrap();
    assert_eq!(got, vec![diagnostic]);
}

#[test]
fn query_hover_returns_fake_hover() {
    use lsp_types::{Hover, HoverContents};

    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_hover(path.to_str().unwrap(), 0, 1, "hover text");

    let uid = h.stoat.active_workspace().uid();
    let (reply_tx, mut reply_rx) = oneshot::channel();
    h.stoat.handle_agent_control(AgentControl::Query {
        uid,
        request: AgentQuery::Hover {
            path: path.clone(),
            line: 1,
            col: 2,
        },
        reply: reply_tx,
    });
    h.settle();

    let value = reply_rx.try_recv().expect("hover reply");
    let hover: Hover = serde_json::from_value(value).unwrap();
    let HoverContents::Markup(markup) = hover.contents else {
        panic!("expected markup hover contents");
    };
    assert_eq!(markup.value, "hover text");
}

#[test]
fn query_hover_finds_an_open_file_through_a_parent_folder() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_hover(path.to_str().unwrap(), 0, 1, "hover text");

    let uid = h.stoat.active_workspace().uid();
    let (reply, mut answer) = oneshot::channel();
    let hover = AgentQuery::Hover {
        path: root.join("sub/../main.rs"),
        line: 1,
        col: 2,
    };
    answer_agent_query(&mut h.stoat, uid, hover, reply);
    h.settle();

    let hover = answer.try_recv().expect("hover reply");
    assert_eq!(hover["contents"]["value"], "hover text");
}

/// The fake speaks UTF-16, where the two-byte `\u{e9}` is one unit, so byte
/// column 4 of the first line is the server's character 2.
#[test]
fn hover_converts_a_byte_column_to_the_servers_encoding() {
    use lsp_types::{Hover, HoverContents};

    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("main.rs", "\u{e9} abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_hover(path.to_str().unwrap(), 0, 2, "on a");

    let uid = h.stoat.active_workspace().uid();
    let (reply_tx, mut reply_rx) = oneshot::channel();
    h.stoat.handle_agent_control(AgentControl::Query {
        uid,
        request: AgentQuery::Hover {
            path,
            line: 1,
            col: 4,
        },
        reply: reply_tx,
    });
    h.settle();

    let hover: Hover = serde_json::from_value(reply_rx.try_recv().expect("hover reply"))
        .expect("a hover, not an error");
    let HoverContents::Markup(markup) = hover.contents else {
        panic!("expected markup hover contents");
    };
    assert_eq!(markup.value, "on a");
}

#[test]
fn hover_past_the_last_line_replies_an_error() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());

    let uid = h.stoat.active_workspace().uid();
    let (reply_tx, mut reply_rx) = oneshot::channel();
    h.stoat.handle_agent_control(AgentControl::Query {
        uid,
        request: AgentQuery::Hover {
            path,
            line: 3,
            col: 1,
        },
        reply: reply_tx,
    });

    assert_eq!(
        reply_rx.try_recv().expect("synchronous error reply"),
        serde_json::json!({ "error": "no line 3" }),
    );
}

#[test]
fn query_hover_on_unopened_path_replies_error() {
    let mut h = TestHarness::with_size(40, 10);
    let uid = h.stoat.active_workspace().uid();
    let (reply_tx, mut reply_rx) = oneshot::channel();
    h.stoat.handle_agent_control(AgentControl::Query {
        uid,
        request: AgentQuery::Hover {
            path: PathBuf::from("/nope.rs"),
            line: 1,
            col: 1,
        },
        reply: reply_tx,
    });

    let value = reply_rx.try_recv().expect("synchronous error reply");
    assert_eq!(value, serde_json::json!({ "error": "not open" }));
}
