use ratatui::layout::Rect;
use std::{
    iter,
    path::{Path, PathBuf},
};
use stoat::{
    EventLoop, apc_emit,
    app::{UpdateEffect, WindowIpc},
    host::{FakeFs, FsHost},
    pane::Axis,
    test_fixture,
    test_harness::TestHarness,
    ui::{ApcBatch, StoattyPeer},
    window::{MAIN_WINDOW, WindowId},
    window_state::{self, RememberedWindow, WindowMemory, WindowsStateV1},
    workspace::{WorkspaceId, persist::WorkspaceStateV1},
};
use stoatty_protocol::{
    PROTOCOL_VERSION,
    command::{Command, WindowFocusCommand, WindowOpenCommand},
};
use tokio::sync::mpsc::{self, UnboundedReceiver};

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
    let mut raw = Vec::new();
    h.fake_fs()
        .read(Path::new(FILE), &mut raw)
        .expect("the file stays");

    assert_eq!(
        (names(&h), h.stoat.window_memory.clone(), raw),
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
    h.stoat.active_workspace().to_state()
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

fn live() -> WindowMemory {
    WindowMemory::Live { path: FILE.into() }
}
