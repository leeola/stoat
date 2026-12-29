use crossterm::event::Event;
use ratatui::layout::Rect;
use std::{
    iter,
    path::{Path, PathBuf},
    time::Duration,
};
use stoat::{
    EventLoop, action_handlers, apc_emit,
    app::{UpdateEffect, WindowIpc},
    debounce::WINDOWS_SAVE_DEBOUNCE,
    event_loop,
    host::{FakeFs, FsHost},
    pane::{Axis, View},
    ssh_session, test_fixture,
    test_harness::TestHarness,
    ui::{ApcBatch, StoattyPeer},
    window::{MAIN_WINDOW, WindowId},
    window_state::{self, RememberedGlobalPane, RememberedWindow, WindowMemory, WindowsStateV1},
    workspace::{WorkspaceId, persist::WorkspaceStateV1},
};
use stoat_action::{
    Action, CloseWindow, NewWindow, RenameWindow, SetWindowOrder, TogglePaneGlobal,
};
use stoatty_protocol::{
    PROTOCOL_VERSION,
    command::{Command, WindowFocusCommand, WindowOpenCommand},
    window_ipc::WindowIpcEvent,
};
use tokio::{
    runtime::Builder,
    sync::{
        mpsc::{self, UnboundedReceiver},
        watch,
    },
    time,
};

const FILE: &str = "/state/stoat/windows.ron";

/// A start under stoatty reopens each remembered Extended Window at its size,
/// in the file's order, and the terminal raises the main window after the
/// opens, so the focus stays there.
#[test]
fn a_start_under_stoatty_reopens_the_remembered_windows_in_order() {
    let (mut h, mut rx) = harness(seed(board_windows()));
    let mut window_rx = window_streams(&mut h);
    start_under_stoatty(&mut h);

    let parked: Vec<Rect> = h
        .stoat
        .windows
        .iter()
        .filter(|window| window.id != MAIN_WINDOW)
        .map(|window| window.surface.size)
        .collect();
    let open = |window, cols, rows, name: &str| {
        Command::WindowOpen(WindowOpenCommand {
            window,
            cols,
            rows,
            title: format!("stoat {name}"),
        })
    };
    assert_eq!(
        (
            names(&h),
            window_commands(&mut rx),
            parked,
            window_batches(&mut window_rx),
            (
                h.stoat.windows.focused,
                h.stoat.windows.seated,
                h.stoat.window_memory.clone(),
            ),
        ),
        (
            vec!["main", "left", "dash"],
            vec![
                open(1, 100, 50, "left"),
                open(2, 60, 20, "dash"),
                Command::WindowFocus(WindowFocusCommand { window: 0 }),
            ],
            vec![Rect::new(0, 0, 100, 50), Rect::new(0, 0, 60, 20)],
            theme_colors(&h, &[1, 2]),
            (MAIN_WINDOW, MAIN_WINDOW, live()),
        ),
        "the remembered windows should reopen in order in the theme's colors with the focus in main",
    );
}

/// The main window's row gives its place in Window order, whatever name the
/// row holds, since the main window keeps its name.
#[test]
fn the_main_window_takes_its_remembered_place() {
    let rows = remembered(&[
        ("left", false, 100, 50),
        ("code", true, 80, 24),
        ("dash", false, 60, 20),
    ]);
    let (mut h, _rx) = harness(seed(rows));
    start_under_stoatty(&mut h);

    assert_eq!(
        (names(&h), h.stoat.windows.order_of(MAIN_WINDOW)),
        (vec!["left", "main", "dash"], Some(2)),
        "the main window should return to its remembered place",
    );
}

#[test]
fn the_reopen_runs_once() {
    let (mut h, mut rx) = harness(seed(board_windows()));
    start_under_stoatty(&mut h);
    test_fixture::drain_apc(&mut rx);
    h.stoat.handle_window_ipc(WindowIpc::Disconnected);
    h.stoat.handle_window_ipc(WindowIpc::Connected);

    assert_eq!(
        (
            names(&h),
            window_commands(&mut rx),
            h.stoat.window_memory.clone(),
        ),
        (vec!["main", "left", "dash"], vec![], live()),
        "a reconnect should reopen nothing",
    );
}

/// A report that arrives before the socket connects waits for it, and the
/// windows the connect reopens take the theme's colors.
#[test]
fn a_socket_that_connects_after_the_report_reopens_and_colors_the_windows() {
    let (mut h, _rx) = harness(seed(board_windows()));
    let mut window_rx = window_streams(&mut h);
    h.stoat.stoatty = false;
    h.stoat.handle_stoatty_present(Some(StoattyPeer {
        protocol: PROTOCOL_VERSION,
        scale: 0,
    }));
    let waiting = (h.stoat.windows.len(), h.stoat.window_memory.clone());
    let effect = h.stoat.handle_window_ipc(WindowIpc::Connected);

    assert_eq!(
        (waiting, effect, names(&h), window_batches(&mut window_rx)),
        (
            (
                1,
                WindowMemory::Pending {
                    path: FILE.into(),
                    remembered: board_windows(),
                },
            ),
            UpdateEffect::Redraw,
            vec!["main", "left", "dash"],
            theme_colors(&h, &[1, 2]),
        ),
        "a connect after the report should reopen the windows in the theme's colors",
    );
}

/// A terminal that cannot show Extended Windows turns the memory off, so
/// the file keeps its windows for the next start under stoatty.
#[test]
fn a_plain_terminal_reopens_nothing_and_leaves_the_file() {
    let (mut h, mut rx) = harness(seed(board_windows()));
    h.stoat.stoatty = false;
    h.stoat.handle_window_ipc(WindowIpc::Connected);
    let effect = h.stoat.handle_stoatty_present(None);

    assert_eq!(
        (
            effect,
            h.stoat.windows.len(),
            h.stoat.window_memory.clone(),
            window_commands(&mut rx),
            file(&h),
        ),
        (
            UpdateEffect::Redraw,
            1,
            WindowMemory::Off,
            vec![],
            Some(board_windows()),
        ),
        "a plain terminal should reopen nothing and leave the file",
    );
}

#[test]
fn a_socket_that_fails_reopens_nothing() {
    let (mut h, _rx) = harness(seed(board_windows()));
    let effect = h.stoat.handle_window_ipc(WindowIpc::Disconnected);

    assert_eq!(
        (effect, h.stoat.windows.len(), h.stoat.window_memory.clone()),
        (UpdateEffect::Redraw, 1, WindowMemory::Off),
        "a failed socket should turn the memory off",
    );
}

#[test]
fn a_malformed_file_starts_with_the_main_window_and_is_left_alone() {
    let (mut h, _rx) = harness(|fs| fs.insert_file(FILE, "not ron ("));
    start_under_stoatty(&mut h);

    assert_eq!(
        (names(&h), h.stoat.window_memory.clone(), raw(&h)),
        (vec!["main"], live(), b"not ron (".to_vec()),
        "a malformed file should open the main window alone and stay as it was",
    );
}

#[test]
fn a_missing_file_starts_with_the_main_window() {
    let (mut h, mut rx) = harness(|_| {});
    start_under_stoatty(&mut h);

    assert_eq!(
        (
            names(&h),
            h.stoat.window_memory.clone(),
            file(&h),
            window_commands(&mut rx),
        ),
        (vec!["main"], live(), None, vec![]),
        "a missing file should open the main window alone",
    );
}

/// A duplicate name, a blank name, and the main window's name open nothing,
/// and a skipped row takes no place in Window order. A row missing either
/// dimension opens at the main window's size.
#[test]
fn rows_that_cannot_open_are_skipped() {
    let rows = remembered(&[
        ("left", false, 100, 50),
        ("left", false, 10, 10),
        (" ", false, 30, 30),
        ("code", true, 80, 24),
        ("main", false, 40, 12),
        ("w3", false, 0, 12),
        ("w4", false, 40, 0),
    ]);
    let (mut h, mut rx) = harness(seed(rows));
    start_under_stoatty(&mut h);

    let opens: Vec<(u16, u16)> = window_commands(&mut rx)
        .into_iter()
        .filter_map(|command| match command {
            Command::WindowOpen(open) => Some((open.cols, open.rows)),
            _ => None,
        })
        .collect();
    assert_eq!(
        (names(&h), opens),
        (
            vec!["left", "main", "w3", "w4"],
            vec![(100, 50), (80, 24), (80, 24)],
        ),
        "rows that cannot open should be skipped",
    );
}

#[test]
fn a_disabled_persistence_loads_nothing() {
    let mut h = TestHarness::with_size(80, 24);
    seed(board_windows())(h.fake_fs());
    h.stoat.load_windows_state(PathBuf::from(FILE));
    start_under_stoatty(&mut h);

    assert_eq!(
        (h.stoat.windows.len(), h.stoat.window_memory.clone()),
        (1, WindowMemory::Off),
        "a disabled persistence should load nothing",
    );
}

#[test]
fn window_layouts_restored_before_the_reopen_keep_their_windows() {
    let (mut h, active) = restored(main_and_left());
    let waiting = layouts(&h, active);
    start_under_stoatty(&mut h);

    assert_eq!(
        (waiting, names(&h), layouts(&h, active)),
        (
            (vec!["left".into()], 1),
            vec!["main", "left"],
            (vec!["left".into()], 1),
        ),
        "a layout restored before the reopen should stay its window's",
    );
}

#[test]
fn a_plain_terminal_merges_restored_window_layouts_into_main() {
    let (mut h, active) = restored(main_and_left());
    h.stoat.stoatty = false;
    h.stoat.handle_window_ipc(WindowIpc::Connected);
    h.stoat.handle_stoatty_present(None);

    assert_eq!(
        layouts(&h, active),
        (vec![], 3),
        "a plain terminal should merge the restored window layouts into main",
    );
}

#[test]
fn a_socket_that_fails_merges_restored_window_layouts_into_main() {
    let (mut h, active) = restored(main_and_left());
    h.stoat.handle_window_ipc(WindowIpc::Disconnected);

    assert_eq!(
        layouts(&h, active),
        (vec![], 3),
        "a failed socket should merge the restored window layouts into main",
    );
}

#[test]
fn a_layout_whose_window_was_not_remembered_merges_after_the_reopen() {
    let (mut h, active) = restored(main_alone());
    start_under_stoatty(&mut h);

    assert_eq!(
        (names(&h), layouts(&h, active)),
        (vec!["main"], (vec![], 3)),
        "a layout whose window did not reopen should merge into main",
    );
}

/// The reopen's settle merges a session's layouts for unopened windows and
/// leaves the holder's global columns where they are, though the main
/// window's column is kept under the main window's name.
#[test]
fn the_reopen_s_settle_leaves_the_global_columns() {
    let (mut h, active) = restored(main_alone());
    h.stoat
        .add_global_pane(MAIN_WINDOW, View::Label("m".into()))
        .expect("the main window is open");
    let holder = h.stoat.global_holder.expect("a Global Pane has a holder");
    start_under_stoatty(&mut h);

    assert_eq!(
        (layouts(&h, active), layouts(&h, holder)),
        ((vec![], 3), (vec!["main".into()], 1)),
        "the settle should merge the session's layouts and leave the global column",
    );
}

#[test]
fn a_restore_after_the_reopen_merges_at_once() {
    let (mut h, _rx) = harness(seed(main_alone()));
    start_under_stoatty(&mut h);
    let active = h.stoat.active_workspace;
    install(&mut h, active, session_with_a_left_layout());

    assert_eq!(
        layouts(&h, active),
        (vec![], 3),
        "a restore after the reopen should merge at once",
    );
}

/// A session restored into a background workspace waits for the reopen as
/// one in the active workspace does, and merges when the reopen settles.
#[test]
fn a_background_restore_merges_when_the_reopen_settles() {
    let (mut h, _rx) = harness(seed(main_alone()));
    let background = h.create_workspace();
    install(&mut h, background, session_with_a_left_layout());
    let waiting = layouts(&h, background);
    start_under_stoatty(&mut h);

    assert_eq!(
        (waiting, layouts(&h, background)),
        ((vec!["left".into()], 1), (vec![], 3)),
        "a background session's window layouts should merge when the reopen settles",
    );
}

#[test]
fn window_new_writes_the_registry() {
    let mut h = started(|_| {});
    act(
        &mut h,
        &NewWindow {
            name: Some("left".into()),
        },
    );

    assert_eq!(
        file(&h),
        Some(remembered(&[
            ("main", true, 80, 24),
            ("left", false, 80, 24)
        ])),
        "a new window should write the registry",
    );
}

#[test]
fn window_close_writes_the_registry_without_the_window() {
    let mut h = started(seed(board_windows()));
    focus(&mut h, "dash");
    act(&mut h, &CloseWindow);

    assert_eq!(
        file(&h),
        Some(remembered(&[
            ("main", true, 80, 24),
            ("left", false, 100, 50)
        ])),
        "a close should write the registry without the window",
    );
}

/// The order a window already has moves nothing, and a move writes the order
/// it makes.
#[test]
fn window_order_writes_the_new_order() {
    let mut h = started(seed(board_windows()));
    focus(&mut h, "dash");
    act(&mut h, &SetWindowOrder { order: 3 });
    let unmoved = file(&h);
    act(&mut h, &SetWindowOrder { order: 1 });

    assert_eq!(
        (unmoved, file(&h)),
        (
            Some(board_windows()),
            Some(remembered(&[
                ("dash", false, 60, 20),
                ("main", true, 80, 24),
                ("left", false, 100, 50),
            ])),
        ),
        "a reorder should write the order it makes",
    );
}

#[test]
fn window_name_writes_the_new_name() {
    let mut h = started(seed(board_windows()));
    focus(&mut h, "left");
    act(
        &mut h,
        &RenameWindow {
            name: "side".into(),
        },
    );

    assert_eq!(
        file(&h),
        Some(remembered(&[
            ("main", true, 80, 24),
            ("side", false, 100, 50),
            ("dash", false, 60, 20),
        ])),
        "a rename should write the new name",
    );
}

#[test]
fn a_malformed_file_is_replaced_by_the_first_change() {
    let mut h = started(|fs| fs.insert_file(FILE, "not ron ("));
    act(&mut h, &NewWindow { name: None });

    assert_eq!(
        file(&h),
        Some(remembered(&[("main", true, 80, 24), ("w2", false, 80, 24)])),
        "the first change should replace a malformed file",
    );
}

/// The file holds text no write produces, so a write of the reopened registry
/// would change its bytes.
#[test]
fn a_reopen_writes_nothing() {
    let hand_written = r#"(windows:[(name:"main",main:true,cols:80,rows:24),(name:"left",main:false,cols:100,rows:50)])"#;
    let mut h = started(|fs| fs.insert_file(FILE, hand_written));
    h.run_until_parked();

    assert_eq!(
        (names(&h), raw(&h)),
        (vec!["main", "left"], hand_written.as_bytes().to_vec()),
        "a reopen should write nothing",
    );
}

/// The windows that went with a replaced terminal are still the ones the next
/// start reopens.
#[test]
fn a_replaced_terminal_keeps_the_remembered_windows_on_disk() {
    let mut h = started(seed(board_windows()));
    ssh_session::terminal_replaced(&mut h.stoat);
    h.run_until_parked();

    assert_eq!(
        (h.stoat.windows.len(), file(&h)),
        (1, Some(board_windows())),
        "a replaced terminal should keep the remembered windows on disk",
    );
}

#[test]
fn a_plain_terminal_writes_nothing_at_quit() {
    let (mut h, _rx) = harness(seed(board_windows()));
    h.stoat.stoatty = false;
    h.stoat.handle_stoatty_present(None);
    h.stoat.save_windows_state_now();

    assert_eq!(
        (file(&h), h.stoat.windows_state()),
        (Some(board_windows()), remembered(&[("main", true, 80, 24)])),
        "a plain terminal should write nothing at quit",
    );
}

/// The terminal has not reported yet, so the remembered windows have not
/// reopened, and a write would drop them.
#[test]
fn a_quit_before_the_reopen_writes_nothing() {
    let (h, _rx) = harness(seed(board_windows()));
    h.stoat.save_windows_state_now();

    assert_eq!(
        file(&h),
        Some(board_windows()),
        "a quit before the reopen should write nothing",
    );
}

#[test]
fn a_disabled_persistence_writes_nothing() {
    let mut h = started(seed(board_windows()));
    h.stoat.persistence_disabled = true;
    act(&mut h, &NewWindow { name: None });
    h.stoat.save_windows_state_now();

    assert_eq!(
        file(&h),
        Some(board_windows()),
        "a disabled persistence should write nothing",
    );
}

/// A change's save waits on the pool, and the runtime's shutdown runs a save
/// the pool still holds after the quit's own save landed.
#[test]
fn a_save_queued_at_quit_lands_nothing_after_the_quit_save() {
    let mut h = started(seed(board_windows()));
    h.hold_blocking();
    action_handlers::dispatch(&mut h.stoat, &NewWindow { name: None });
    let queued = file(&h);
    resize(&mut h, "left", 90, 30);
    h.stoat.save_windows_state_now();
    h.run_held_blocking();

    assert_eq!(
        (queued, file(&h)),
        (
            Some(board_windows()),
            Some(remembered(&[
                ("main", true, 80, 24),
                ("left", false, 90, 30),
                ("dash", false, 60, 20),
                ("w2", false, 80, 24),
            ])),
        ),
        "a change's save should wait on the pool and land nothing after the quit save",
    );
}

#[test]
fn the_quit_save_records_each_window_s_size() {
    let mut h = started(seed(board_windows()));
    resize(&mut h, "left", 90, 30);
    h.stoat.save_windows_state_now();

    assert_eq!(
        file(&h),
        Some(resized_board()),
        "the quit save should record each window's size",
    );
}

/// The run loop quits on a quit answer and on a quit deferred behind a write,
/// and both save the windows file.
#[test]
fn a_quit_from_the_run_loop_writes_the_windows_file() {
    let quit = |deferred: bool| {
        let mut h = started(seed(board_windows()));
        resize(&mut h, "left", 90, 30);
        run_to_quit(&mut h, deferred);
        file(&h)
    };

    assert_eq!(
        [quit(false), quit(true)],
        [Some(resized_board()), Some(resized_board())],
        "either quit should write each window's last size",
    );
}

/// Each report of a drag pushes the save back, so the file waits for the
/// size the drag ends on.
#[test]
fn a_window_s_size_is_written_once_its_resize_settles() {
    let mut h = started(seed(board_windows()));
    let half = WINDOWS_SAVE_DEBOUNCE / 2;
    report_resized(&mut h, "left", 90, 30);
    h.advance_clock(half);
    report_resized(&mut h, "left", 96, 32);
    h.advance_clock(half);
    let pushed_back = file(&h);
    h.advance_clock(half);

    assert_eq!(
        (pushed_back, file(&h)),
        (
            Some(board_windows()),
            Some(remembered(&[
                ("main", true, 80, 24),
                ("left", false, 96, 32),
                ("dash", false, 60, 20),
            ])),
        ),
        "a window's size should be written once its resize settles",
    );
}

/// The main window's size is the terminal's, and the file's sizes apply to
/// Extended Windows only.
#[test]
fn a_main_window_resize_arms_no_save() {
    let mut h = started(seed(board_windows()));
    h.resize(100, 30);

    assert_eq!(
        (h.stoat.pending_windows_save.is_some(), file(&h)),
        (false, Some(board_windows())),
        "a main window resize should arm no save",
    );
}

#[test]
fn a_resize_without_window_memory_arms_no_timer() {
    let mut h = TestHarness::with_size(80, 24);
    h.open_window("w2", 40, 10);
    report_resized(&mut h, "w2", 50, 20);

    assert_eq!(
        (
            h.stoat.pending_windows_save.is_none(),
            h.stoat.window_memory.clone()
        ),
        (true, WindowMemory::Off),
        "a resize without window memory should arm no timer",
    );
}

/// A lift writes the window's Global Panes, and handing the pane back writes
/// the column without it.
#[test]
fn global_panes_are_written_with_their_window() {
    let mut h = started(seed(board_windows()));
    focus(&mut h, "dash");
    let ws = h.stoat.active_workspace_mut();
    let pane = ws.panes.focus();
    ws.panes.pane_mut(pane).view = View::Label("x".into());
    act(&mut h, &TogglePaneGlobal);
    let lifted = file(&h);
    h.stoat.global_focus = true;
    act(&mut h, &TogglePaneGlobal);

    let mut written = board_windows();
    written.windows[2].global = vec![RememberedGlobalPane::Label("x".into())];
    assert_eq!(
        (lifted, file(&h)),
        (Some(written), Some(board_windows())),
        "a lift and a hand back should write the window's Global Panes",
    );
}

/// Each remembered Global Pane returns to its window's column as it was
/// written, and a remembered terminal shows a fresh shell of the holder.
#[test]
fn remembered_global_panes_reopen_in_their_windows_and_terminals_get_a_fresh_shell() {
    let mut rows = board_windows();
    rows.windows[0].global = vec![RememberedGlobalPane::Label("m".into())];
    rows.windows[2].global = vec![
        RememberedGlobalPane::Label("pinned".into()),
        RememberedGlobalPane::Image {
            path: "/w/a.png".into(),
            px: (4, 2),
        },
        RememberedGlobalPane::Terminal,
    ];
    let mut h = started(seed(rows.clone()));
    h.stoat.drive_background();

    let dash = h
        .stoat
        .windows
        .by_name("dash")
        .expect("the window reopened");
    let holder = h.stoat.global_holder.expect("the reopen makes the holder");
    let shells: Vec<_> = h.stoat.workspaces[holder].terms.keys().collect();
    let shown: Vec<_> = column(&h, dash)
        .into_iter()
        .filter_map(|view| match view {
            View::Terminal(term) => Some(term),
            _ => None,
        })
        .collect();
    assert_eq!(
        (
            h.stoat.windows_state(),
            shown,
            shells.len(),
            h.stoat.global_respawn_pending,
            h.stoat.session_count(),
        ),
        (rows, shells, 1, false, 1),
        "the Global Panes should reopen in their windows with a fresh shell",
    );
}

/// A second row named `dash` reopens nothing, so its Global Panes go to the
/// bottom of the main window's column, below the main window's own.
#[test]
fn a_remembered_window_that_does_not_reopen_gives_its_global_panes_to_main() {
    let mut rows = remembered(&[
        ("dash", false, 60, 20),
        ("dash", false, 60, 20),
        ("main", true, 80, 24),
    ]);
    for (row, text) in rows.windows.iter_mut().zip(["a", "b", "m"]) {
        row.global = vec![RememberedGlobalPane::Label(text.into())];
    }
    let h = started(seed(rows));

    let dash = h
        .stoat
        .windows
        .by_name("dash")
        .expect("the window reopened");
    assert_eq!(
        (column(&h, MAIN_WINDOW), column(&h, dash)),
        (
            vec![View::Label("m".into()), View::Label("b".into())],
            vec![View::Label("a".into())],
        ),
        "a row that reopens nothing should give its Global Panes to main",
    );
}

/// The holder is no session, so a shell started for a restored Global Pane
/// serves no socket and learns of no session.
#[test]
fn a_global_shell_is_told_of_no_session() {
    let mut h = TestHarness::with_size(80, 24);
    h.stoat
        .set_agent_socket_dir("/stoat-test-never-served".into());
    h.stoat.set_serve_agent_sockets(true);
    h.stoat
        .restore_global(MAIN_WINDOW, vec![RememberedGlobalPane::Terminal]);
    h.stoat.drive_background();

    let envs: Vec<_> = h
        .fake_terminal_host()
        .spawns()
        .into_iter()
        .map(|spawn| spawn.env)
        .collect();
    assert_eq!(
        (h.stoat.agent_servers.len(), envs),
        (
            0,
            vec![vec![("TERM".to_owned(), "xterm-256color".to_owned())]]
        ),
        "a Global shell should serve no socket and learn of no session",
    );
}

/// A Global Pane whose shell exits, and one that closes, each leave the
/// windows file.
#[test]
fn a_global_pane_that_exits_or_closes_leaves_the_file() {
    let mut h = started(seed(board_windows()));
    let dash = h.stoat.windows.by_name("dash").expect("the window is open");
    h.stoat.restore_global(
        dash,
        vec![
            RememberedGlobalPane::Label("a".into()),
            RememberedGlobalPane::Terminal,
        ],
    );
    h.stoat.drive_background();
    let holder = h.stoat.global_holder.expect("a restore makes the holder");
    let shell = h.stoat.workspaces[holder]
        .terms
        .keys()
        .next()
        .expect("the respawn starts a shell");

    h.stoat.retire_global_terminal(shell);
    h.run_until_parked();
    let exited = file(&h);
    focus(&mut h, "dash");
    h.stoat.close_global_pane();
    h.run_until_parked();

    let mut written = board_windows();
    written.windows[2].global = vec![RememberedGlobalPane::Label("a".into())];
    assert_eq!(
        (exited, file(&h)),
        (Some(written), Some(board_windows())),
        "an exited or closed Global Pane should leave the windows file",
    );
}

/// A windows file of `rows`, each a name, whether it is the main window, and
/// a size in cells.
fn remembered(rows: &[(&str, bool, u16, u16)]) -> WindowsStateV1 {
    let windows = rows
        .iter()
        .map(|&(name, main, cols, rows)| RememberedWindow {
            name: name.to_owned(),
            main,
            cols,
            rows,
            global: Vec::new(),
        })
        .collect();
    WindowsStateV1 { windows }
}

/// A main window and two Extended Windows, each a different size.
fn board_windows() -> WindowsStateV1 {
    remembered(&[
        ("main", true, 80, 24),
        ("left", false, 100, 50),
        ("dash", false, 60, 20),
    ])
}

fn main_alone() -> WindowsStateV1 {
    remembered(&[("main", true, 80, 24)])
}

fn main_and_left() -> WindowsStateV1 {
    remembered(&[("main", true, 80, 24), ("left", false, 40, 10)])
}

/// [`board_windows`] with `left` at 90 by 30.
fn resized_board() -> WindowsStateV1 {
    remembered(&[
        ("main", true, 80, 24),
        ("left", false, 90, 30),
        ("dash", false, 60, 20),
    ])
}

/// A session saved with the main window seated, whose layout for the window
/// `left` holds two panes.
///
/// The second pane keeps the layout from being one untouched scratch pane,
/// which a merge drops rather than moves.
fn session_with_a_left_layout() -> WorkspaceStateV1 {
    let mut h = TestHarness::with_size(80, 24);
    let left = h.open_window("left", 40, 10);
    h.stoat.focus_window(left);
    h.stoat.active_workspace_mut().panes.split(Axis::Vertical);
    h.stoat.focus_window(MAIN_WINDOW);
    h.stoat.active_workspace_mut().to_state()
}

/// A harness that loaded a windows file of `rows`, with the session of
/// [`session_with_a_left_layout`] installed into its active workspace.
fn restored(rows: WindowsStateV1) -> (TestHarness, WorkspaceId) {
    let (mut h, _rx) = harness(seed(rows));
    let active = h.stoat.active_workspace;
    install(&mut h, active, session_with_a_left_layout());
    (h, active)
}

/// Install `state` into `workspace` as a session restore installs one.
fn install(h: &mut TestHarness, workspace: WorkspaceId, state: WorkspaceStateV1) {
    h.stoat.spawn_state_restore(workspace, state);
    h.settle();
    h.stoat.drive_background();
}

/// The window layouts `workspace` keeps, by name, with the number of split
/// panes in its main layout.
fn layouts(h: &TestHarness, workspace: WorkspaceId) -> (Vec<String>, usize) {
    let ws = &h.stoat.workspaces[workspace];
    (
        ws.window_layouts.keys().cloned().collect(),
        ws.panes.split_panes().count(),
    )
}

/// A seed that writes `state` to the windows file.
fn seed(state: WindowsStateV1) -> impl FnOnce(&FakeFs) {
    move |fs| {
        window_state::write_windows_state(Path::new(FILE), &state, fs).expect("the seed writes");
    }
}

/// An 80 by 24 harness that saves its state and loaded the windows file
/// `seed` left, with the receiver of the main window's APC channel.
fn harness(seed: impl FnOnce(&FakeFs)) -> (TestHarness, UnboundedReceiver<Vec<u8>>) {
    let mut h = TestHarness::with_size(80, 24);
    h.stoat.persistence_disabled = false;
    seed(h.fake_fs());
    let (tx, rx) = mpsc::unbounded_channel();
    h.stoat.set_apc_tx(tx);
    h.stoat.load_windows_state(PathBuf::from(FILE));
    (h, rx)
}

/// Report a stoatty at the current protocol over a connected window socket,
/// the socket first.
///
/// The harness stands in for a stoatty from the start, so the report would
/// read as a repeat without the reset.
fn start_under_stoatty(h: &mut TestHarness) {
    h.stoat.stoatty = false;
    h.stoat.handle_window_ipc(WindowIpc::Connected);
    h.stoat.handle_stoatty_present(Some(StoattyPeer {
        protocol: PROTOCOL_VERSION,
        scale: 0,
    }));
}

/// A [`harness`] started under stoatty, without the receiver of the main
/// window's APC channel.
fn started(seed: impl FnOnce(&FakeFs)) -> TestHarness {
    let (mut h, _) = harness(seed);
    start_under_stoatty(&mut h);
    h
}

/// Dispatch `action` and run the work it left, so its save lands.
fn act(h: &mut TestHarness, action: &dyn Action) {
    action_handlers::dispatch(&mut h.stoat, action);
    h.run_until_parked();
}

fn focus(h: &mut TestHarness, name: &str) {
    let window = h.stoat.windows.by_name(name).expect("the window is open");
    h.stoat.focus_window(window);
}

/// Give the parked window `name` a size of `cols` by `rows` cells.
fn resize(h: &mut TestHarness, name: &str, cols: u16, rows: u16) {
    let id = h.stoat.windows.by_name(name).expect("the window is open");
    let window = h.stoat.windows.get_mut(id).expect("the window is open");
    window.surface.size = Rect::new(0, 0, cols, rows);
}

/// Deliver the report stoatty sends when the window `name` is resized to
/// `cols` by `rows` cells.
fn report_resized(h: &mut TestHarness, name: &str, cols: u16, rows: u16) {
    let window = h.stoat.windows.by_name(name).expect("the window is open");
    event_loop::deliver_window_event(
        &mut h.stoat,
        WindowIpcEvent::Resized {
            window: window.0,
            cols,
            rows,
            cell: (8, 16),
            scale: 1000,
        },
    );
}

/// Run the loop until it quits.
///
/// With `deferred`, the quit is a `:wq` deferred behind a write, which the
/// loop takes on its next frame. Otherwise it is the shutdown notify's.
fn run_to_quit(h: &mut TestHarness, deferred: bool) {
    let rt = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        match deferred {
            true => {
                h.stoat.quit_requested = true;
                h.stoat.redraw_notify.notify_one();
            },
            false => h.stoat.shutdown_handle().notify_one(),
        }

        let (event_tx, events) = mpsc::unbounded_channel::<Event>();
        let (render, render_rx) = watch::channel(None);
        // A closed channel ends the loop without the quit's saves.
        let _open = (event_tx, render_rx);
        time::timeout(Duration::from_secs(5), h.stoat.run(events, render))
            .await
            .expect("run should quit")
            .expect("run ok");
    });
}

/// Give the harness an APC channel for its Extended Windows and return the
/// channel's receiver.
fn window_streams(h: &mut TestHarness) -> UnboundedReceiver<ApcBatch> {
    let (tx, rx) = mpsc::unbounded_channel();
    h.stoat.set_window_apc_tx(tx);
    rx
}

fn window_batches(rx: &mut UnboundedReceiver<ApcBatch>) -> Vec<ApcBatch> {
    iter::from_fn(|| rx.try_recv().ok()).collect()
}

/// The theme's default colors as one batch for each of `windows`, in order.
fn theme_colors(h: &TestHarness, windows: &[u32]) -> Vec<ApcBatch> {
    let bytes = apc_emit::osc_default_colors(&h.stoat.theme);
    windows
        .iter()
        .map(|&window| ApcBatch {
            window: WindowId(window),
            bytes: bytes.clone(),
        })
        .collect()
}

/// The window opens, closes and raises sent on the main window's stream.
fn window_commands(rx: &mut UnboundedReceiver<Vec<u8>>) -> Vec<Command> {
    test_fixture::drain_apc(rx)
        .into_iter()
        .filter(|command| {
            matches!(
                command,
                Command::WindowOpen(_) | Command::WindowClose(_) | Command::WindowFocus(_)
            )
        })
        .collect()
}

/// The views of `window`'s Global Panes, top to bottom.
fn column(h: &TestHarness, window: WindowId) -> Vec<View> {
    h.stoat
        .global_column(window)
        .map_or_else(Vec::new, |column| {
            column
                .split_pane_ids()
                .into_iter()
                .map(|id| column.pane(id).view.clone())
                .collect()
        })
}

fn names(h: &TestHarness) -> Vec<&str> {
    h.stoat
        .windows
        .iter()
        .map(|window| window.name.as_str())
        .collect()
}

fn file(h: &TestHarness) -> Option<WindowsStateV1> {
    window_state::read_windows_state(Path::new(FILE), &*h.stoat.fs_host).ok()
}

fn raw(h: &TestHarness) -> Vec<u8> {
    let mut raw = Vec::new();
    h.fake_fs()
        .read(Path::new(FILE), &mut raw)
        .expect("the windows file is on disk");
    raw
}

fn live() -> WindowMemory {
    WindowMemory::Live { path: FILE.into() }
}
