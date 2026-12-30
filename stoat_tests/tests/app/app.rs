use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use futures::FutureExt;
use ratatui::{
    buffer::{Buffer, Cell},
    layout::Rect,
    style::{Color, Modifier},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    io,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};
use stoat::{
    EventLoop, action_handlers,
    agent_ipc::{AgentControl, AgentEvent, BridgeOutcome},
    agent_status::{AgentHookEvent, AgentStatus},
    alloc_trim,
    apc_emit::{
        display_map_stamp, editor_page_content_version, emit_apc_scene, osc_default_colors,
    },
    app,
    app::{
        DEFAULT_KEYMAP, INDEX_DRAIN_CAP, MODAL_ZOOM_MAX, MODAL_ZOOM_MIN, MessageKind, ModalKind,
        PTY_TURN_BUDGET_BYTES, REPO_RETRY, SCROLL_FRAME, STATUS_MESSAGE_TTL, Stoat, UpdateEffect,
        WindowIpc, modal_split_share, modal_zoom_steps,
    },
    auto_reload::ReloadFlash,
    badge::{Anchor as BadgeAnchor, Badge, BadgeSource, BadgeState},
    buffer::BufferId,
    buffer_registry::OpenOrigin,
    button_repeat,
    code_index::build::IndexUpdate,
    code_search,
    commit_list::CommitListState,
    cursor_motion, debounce,
    debounce::{FS_WATCH_DEBOUNCE, INDEX_EDIT_DEBOUNCE},
    diff_changes::{DiffChangesState, Excerpt, RevealFlash},
    display_map::DisplayPoint,
    double_click,
    editor_state::{EditorId, EditorState, ScrollGlide},
    editor_view,
    host::{FsEventKind, FsHost, FsWatchHost},
    input_parse,
    input_parse::InputStep,
    input_view::{InputView, SubmitTarget},
    key_hints::HintRow,
    keymap::{Keymap, KeymapState, StateValue},
    keymap_state::{ActiveModal, StoatKeymapState, active_modal},
    line_marks::{LineMarks, LineNote, NoteKind},
    lsp::requests::RenameInputState,
    minimap::{
        MinimapDrag, SYNC_SLICE,
        density::{Density, Tier},
        emit::emit_minimap,
    },
    mouse,
    pane::{DockPanel, DockSide, DockVisibility, FocusTarget, PaneId, PaneTree, View},
    pane_cache::Hold,
    picker::RowMetrics,
    quit_all_confirm::QuitAllConfirm,
    render::{
        BlankedBuffer, STATUS_LANE, TypeScale, content_lane, modal_surfaces,
        picker::test_support::{RowBox, rounded_row_boxes, row_boxes},
        review::{DiffColumns, DiffDials, DiffLayout},
    },
    review_walk::{ReturnRef, ReviewWalk, WalkOrigin},
    run::{CmdId, GridSelection, PtyNotification, RunId},
    ssh, ssh_session,
    symbol_finder::SymbolFinder,
    term_session::TermId,
    test_fixture::{
        fake_term_session, finder_layout, focused_editor_pane_area, mouse_event,
        open_indent_buffer, open_scratch_file, open_with_minimap_strip, palette_arg_layout,
        palette_sizing, picker_layout, seed, store_two_tours, target_picker_rows,
        with_extended_windows,
    },
    test_harness::{
        draw_type_at_full_cell,
        editor::{focused_cursor_point, place_cursor},
        keys::{ctrl, key},
        stoat_rooted,
    },
    ui::{ApcBatch, RenderFrame, StoattyPeer},
    undercurl::UnderlineKind,
    view_lifecycle,
    window::{MAIN_WINDOW, MAIN_WINDOW_NAME, WindowId},
    workspace::{LayoutSlot, Workspace, WorkspaceId, WorkspaceUid, diff::DiffBase},
};
use stoat_action::{CloseWindow, NewWindow, OpenFile, RenameWindow, SetWindowOrder};
use stoat_config::{LineNumbers, MinimapMode, RepeatButton, Settings};
use stoat_text::{Bias, Point, SelectionGoal};
use stoatty_protocol::{
    BACKDROP_PANEL_PROTOCOL, NUDGE_PROTOCOL, PAGE_NUDGE_PROTOCOL, POOL_INSET_PROTOCOL,
    command::{
        self, PoolKind, PoolRegionCommand, ScrimCommand, WindowCloseCommand, WindowOpenCommand,
    },
    window_ipc::{MouseButton as IpcMouseButton, MouseKind, WindowIpcEvent},
};
use tokio::sync::{
    mpsc::{UnboundedReceiver, error::TryRecvError},
    oneshot, watch,
};

/// A resize lays the panes out above the window's status row before any
/// paint, so whatever reads the layout ahead of the next frame leaves the row
/// out.
#[test]
fn a_resize_lays_the_panes_out_above_the_status_row() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.update(Event::Resize(60, 20));
    let ws = h.stoat.active_workspace();
    assert_eq!(
        ws.panes.pane(ws.panes.focus()).area,
        Rect::new(0, 0, 60, 19),
        "the one pane takes every row above the status row",
    );
}

/// Travel worth a fraction of a line reaches the editor whole, which is
/// what lets the view rest between two rows.
#[test]
fn window_ipc_wheel_moves_the_editor_target_by_its_fraction() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 12);
    let body: String = (0..200).map(|i| format!("line {i}\n")).collect();
    let path = h.write_file("long.rs", &body);
    h.open_file(&path);

    let target = |h: &mut stoat::test_harness::TestHarness| {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("editor");
        editor.scroll_row as f32 + editor.scroll_frac
    };

    // Three rows to a line, so a fifth of a line is 0.6 of a row.
    h.stoat.handle_window_ipc(wheel_ipc(0.2));
    assert!(
        (target(&mut h) - 0.6).abs() < 1e-5,
        "one fraction of travel moves a fraction of a row",
    );

    h.stoat.handle_window_ipc(wheel_ipc(0.2));
    assert!(
        (target(&mut h) - 1.2).abs() < 1e-5,
        "and the next accrues on it rather than restarting",
    );
}

/// A list steps by whole notches, so sub-notch travel over one accrues
/// until it makes a step rather than being thrown away or falling through
/// to the pane underneath.
/// The root `Ctrl-:` fires over an open finder, which closes so the palette
/// owns the keys alone.
#[test]
fn ctrl_colon_over_a_finder_swaps_it_for_the_palette() {
    let mut h = stoat::test_harness::TestHarness::default();
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenFileFinder);

    h.stoat.handle_key(ctrl(':'));

    assert_eq!(
        (
            h.stoat.file_finder.is_none(),
            h.stoat.command_palette.is_some()
        ),
        (true, true),
        "the finder closes and the palette opens",
    );
}

/// A second `Ctrl-:` over the open palette leaves it as it stands, so the
/// query typed into it stays.
#[test]
fn ctrl_colon_over_the_palette_keeps_its_query() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.handle_key(ctrl(':'));
    for c in ['q', 'u'] {
        h.stoat.handle_key(key(KeyCode::Char(c)));
    }

    h.stoat.handle_key(ctrl(':'));

    let palette = h
        .stoat
        .command_palette
        .as_ref()
        .expect("the palette stays open");
    assert_eq!(palette.input.text(h.stoat.active_workspace()), "qu");
}

#[test]
fn window_ipc_wheel_steps_a_picker_once_per_notch() {
    use stoat_action::OpenFileFinder;

    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let root = PathBuf::from("/wheel-ipc-finder");
    for name in ["a.rs", "b.rs", "c.rs"] {
        h.fake_fs().insert_file(root.join(name), b"x\n");
    }
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
    h.settle();

    let selected = |h: &stoat::test_harness::TestHarness| {
        h.stoat
            .file_finder
            .as_ref()
            .expect("finder open")
            .active_core_ref()
            .picklist
            .selected
    };

    for _ in 0..4 {
        h.stoat.handle_window_ipc(wheel_ipc(0.2));
    }
    assert_eq!(
        selected(&h),
        0,
        "four fifths of a line is short of a notch, so the list holds",
    );

    h.stoat.handle_window_ipc(wheel_ipc(0.2));
    assert_eq!(
        selected(&h),
        1,
        "and the fifth completes it, stepping exactly once",
    );
}

/// A notch is one line of travel, so the precision path and the notch path
/// land the same target for the same distance.
#[test]
fn window_ipc_wheel_lands_where_the_same_notches_land() {
    let landed = |precision: bool| {
        let mut h = stoat::test_harness::TestHarness::with_size(40, 12);
        let body: String = (0..200).map(|i| format!("line {i}\n")).collect();
        let path = h.write_file("long.rs", &body);
        h.open_file(&path);
        for _ in 0..3 {
            match precision {
                true => {
                    h.stoat.handle_window_ipc(wheel_ipc(1.0));
                },
                false => {
                    h.stoat.update(Event::Mouse(MouseEvent {
                        kind: MouseEventKind::ScrollDown,
                        column: 1,
                        row: 1,
                        modifiers: KeyModifiers::NONE,
                    }));
                },
            }
        }
        let editor = app::focused_editor_mut(&mut h.stoat).expect("editor");
        (editor.scroll_row, editor.scroll_frac)
    };

    assert_eq!(
        landed(true),
        landed(false),
        "three lines of travel and three notches reach one place",
    );
}

/// The window a detach opens and a window opened by name take their ids from
/// one sequence.
#[test]
fn a_detached_pane_and_a_registry_window_share_one_id_sequence() {
    let (mut stoat, _) = stoat_rooted("/repo");
    with_extended_windows(&mut stoat);
    stoat
        .active_workspace_mut()
        .panes
        .split(stoat::pane::Axis::Vertical);
    action_handlers::dispatch(&mut stoat, &stoat_action::DetachPane);
    let opened = stoat.windows.open("w3".to_owned());

    assert_eq!((stoat.windows.focused, opened), (WindowId(1), WindowId(2)));
}

/// A harness that a stoatty at the current protocol hosts over a connected
/// window socket, with the receivers of the main window's and the Extended
/// Windows' APC channels.
fn harness_with_window_streams() -> (
    stoat::test_harness::TestHarness,
    UnboundedReceiver<Vec<u8>>,
    UnboundedReceiver<ApcBatch>,
) {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.stoatty = true;
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;
    h.stoat.window_ipc_connected = true;
    let (main_tx, main_rx) = tokio::sync::mpsc::unbounded_channel();
    let (window_tx, window_rx) = tokio::sync::mpsc::unbounded_channel();
    h.stoat.set_apc_tx(main_tx);
    h.stoat.set_window_apc_tx(window_tx);
    (h, main_rx, window_rx)
}

/// Dispatch one `:window-new` and return the number of windows and the status
/// message it leaves behind.
fn window_new_outcome(
    h: &mut stoat::test_harness::TestHarness,
    name: Option<&str>,
) -> (usize, Option<String>) {
    action_handlers::dispatch(
        &mut h.stoat,
        &NewWindow {
            name: name.map(str::to_owned),
        },
    );
    (h.stoat.windows.len(), h.stoat.pending_message.clone())
}

#[test]
fn window_new_without_stoatty_reports_and_opens_nothing() {
    let mut h = stoat::test_harness::TestHarness::default();

    assert_eq!(
        window_new_outcome(&mut h, None),
        (1, Some("needs stoatty".to_owned()))
    );
}

/// Stoatty, the protocol that gives a window a screen of its own, and the
/// window socket each hold a window back with the other two in place.
#[test]
fn window_new_needs_stoatty_its_window_protocol_and_the_window_socket() {
    let refused = |off: fn(&mut Stoat)| {
        let (mut h, _main_rx, _window_rx) = harness_with_window_streams();
        off(&mut h.stoat);
        window_new_outcome(&mut h, None)
    };

    assert_eq!(
        vec![
            refused(|stoat| stoat.stoatty = false),
            refused(|stoat| {
                stoat.stoatty_protocol = stoatty_protocol::WINDOW_STREAM_PROTOCOL - 1;
            }),
            refused(|stoat| stoat.window_ipc_connected = false),
        ],
        vec![(1, Some("needs stoatty".to_owned())); 3]
    );
}

/// A new window takes the main window's size, cell pixels and display scale,
/// and stoatty hears of it on the main window's stream, also when the command
/// comes from an Extended Window that holds the focus.
#[test]
fn window_new_opens_at_the_main_window_size_cell_and_scale() {
    let (mut h, mut main_rx, _window_rx) = harness_with_window_streams();
    h.stoat.surface.cell_pixels = Some((9, 18));
    h.stoat.surface.display_scale = Some(2.0);
    let parked = |h: &stoat::test_harness::TestHarness, name: &str| {
        h.stoat
            .windows
            .by_name(name)
            .and_then(|id| h.stoat.windows.get(id))
            .map(|window| {
                let surface = &window.surface;
                (surface.size, surface.cell_pixels, surface.display_scale)
            })
    };

    window_new_outcome(&mut h, None);
    let w2 = parked(&h, "w2");
    h.stoat
        .focus_window(h.stoat.windows.by_name("w2").expect("w2 is open"));
    h.stoat.surface.size = Rect::new(0, 0, 40, 10);
    h.stoat.surface.cell_pixels = Some((7, 14));
    h.stoat.surface.display_scale = Some(1.0);
    window_new_outcome(&mut h, None);

    let opens: Vec<(u32, u16, u16)> = stoat::test_fixture::drain_apc(&mut main_rx)
        .into_iter()
        .filter_map(|sent| match sent {
            command::Command::WindowOpen(open) => Some((open.window, open.cols, open.rows)),
            _ => None,
        })
        .collect();
    let main = Some((Rect::new(0, 0, 80, 24), Some((9, 18)), Some(2.0)));
    assert_eq!(
        (w2, parked(&h, "w3"), opens),
        (main, main, vec![(1, 80, 24), (2, 80, 24)])
    );
}

/// The new window's terminal takes the theme's default colors.
#[test]
fn window_new_sends_the_new_window_the_theme_colors() {
    let (mut h, _main_rx, mut window_rx) = harness_with_window_streams();

    window_new_outcome(&mut h, None);

    assert_eq!(
        std::iter::from_fn(|| window_rx.try_recv().ok()).collect::<Vec<_>>(),
        vec![ApcBatch {
            window: WindowId(1),
            bytes: osc_default_colors(&h.stoat.theme),
        }],
    );
}

/// The window a detach opens takes the theme's default colors, as a new
/// window does.
#[test]
fn detach_sends_its_window_the_theme_colors() {
    let (mut h, _main_rx, mut window_rx) = harness_with_window_streams();
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);

    action_handlers::dispatch(&mut h.stoat, &stoat_action::DetachPane);

    assert_eq!(
        std::iter::from_fn(|| window_rx.try_recv().ok()).collect::<Vec<_>>(),
        vec![ApcBatch {
            window: WindowId(1),
            bytes: osc_default_colors(&h.stoat.theme),
        }],
    );
}

/// A window opened without a name takes the next free `w<n>`, and stoatty
/// hears of each window at the main window's size, titled by its name.
#[test]
fn window_new_opens_a_named_window_and_tells_stoatty() {
    let (mut h, mut rx, _window_rx) = harness_with_window_streams();

    window_new_outcome(&mut h, None);
    window_new_outcome(&mut h, Some("left"));

    let names: Vec<&str> = h
        .stoat
        .windows
        .iter()
        .map(|window| window.name.as_str())
        .collect();
    let opens: Vec<WindowOpenCommand> = stoat::test_fixture::drain_apc(&mut rx)
        .into_iter()
        .filter_map(|sent| match sent {
            command::Command::WindowOpen(open) => Some(open),
            _ => None,
        })
        .collect();
    assert_eq!(
        (names, opens),
        (
            vec!["main", "w2", "left"],
            vec![
                WindowOpenCommand {
                    window: 1,
                    cols: 80,
                    rows: 24,
                    title: "stoat w2".into(),
                },
                WindowOpenCommand {
                    window: 2,
                    cols: 80,
                    rows: 24,
                    title: "stoat left".into(),
                },
            ]
        )
    );
}

#[test]
fn window_new_refuses_a_name_in_use() {
    let (mut h, _main_rx, _window_rx) = harness_with_window_streams();
    window_new_outcome(&mut h, Some("left"));

    assert_eq!(
        window_new_outcome(&mut h, Some("left")),
        (2, Some("window left exists".to_owned()))
    );
}

/// A harness that stoatty's window streams reach, with `w2` opened by
/// `:window-new` and its window-open drained from the main window's channel.
fn harness_with_opened_w2() -> (
    stoat::test_harness::TestHarness,
    UnboundedReceiver<Vec<u8>>,
    WindowId,
) {
    let (mut h, mut main_rx, _window_rx) = harness_with_window_streams();
    window_new_outcome(&mut h, None);
    stoat::test_fixture::drain_apc(&mut main_rx);
    let w2 = h.stoat.windows.by_name("w2").expect("w2 is open");
    (h, main_rx, w2)
}

/// The window-close commands queued on the main window's channel.
fn window_closes(rx: &mut UnboundedReceiver<Vec<u8>>) -> Vec<WindowCloseCommand> {
    stoat::test_fixture::drain_apc(rx)
        .into_iter()
        .filter_map(|sent| match sent {
            command::Command::WindowClose(close) => Some(close),
            _ => None,
        })
        .collect()
}

#[test]
fn window_close_on_the_main_window_is_refused() {
    let (mut h, _main_rx, _w2) = harness_with_opened_w2();

    action_handlers::dispatch(&mut h.stoat, &CloseWindow);

    assert_eq!(
        (h.stoat.windows.len(), h.stoat.pending_message.clone()),
        (2, Some("the main window cannot close".to_owned()))
    );
}

#[test]
fn window_close_forgets_the_focused_window_and_returns_the_focus_to_main() {
    let (mut h, mut main_rx, w2) = harness_with_opened_w2();
    h.stoat.focus_window(w2);

    action_handlers::dispatch(&mut h.stoat, &CloseWindow);

    assert_eq!(
        (
            h.stoat.windows.len(),
            h.stoat.windows.focused,
            h.stoat.windows.seated,
            h.stoat.active_workspace().seat.clone(),
            window_closes(&mut main_rx),
        ),
        (
            1,
            MAIN_WINDOW,
            MAIN_WINDOW,
            LayoutSlot::Main,
            vec![WindowCloseCommand { window: 1 }]
        )
    );
}

/// An 80x24 harness with the main window's channel installed and `w2` opened
/// at 60x20 by `:window-new`.
fn harness_with_w2_and_main_channel() -> (
    stoat::test_harness::TestHarness,
    UnboundedReceiver<Vec<u8>>,
    WindowId,
) {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    h.stoat.set_apc_tx(tx);
    let w = h.open_window("w2", 60, 20);
    (h, rx, w)
}

/// Closing the focused window moves its pane into the main layout, and the
/// focus follows the pane there.
#[test]
fn window_close_moves_the_window_s_pane_to_main_and_keeps_the_focus_on_it() {
    let (mut h, _rx, w) = harness_with_w2_and_main_channel();
    let path = h.write_file("a.txt", "a\n");
    h.stoat.focus_window(w);
    h.open_file(&path);

    action_handlers::dispatch(&mut h.stoat, &CloseWindow);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            h.stoat.windows.len(),
            h.stoat.windows.focused,
            ws.seat.clone(),
            ws.window_layouts.len(),
            ws.panes.split_pane_ids().len(),
            h.stoat
                .focused_editor_ids()
                .and_then(|(_, buffer)| ws.buffers.path_for(buffer)),
        ),
        (1, MAIN_WINDOW, LayoutSlot::Main, 0, 2, Some(path.as_path()))
    );
}

/// An OS close of a window that does not hold the focus merges its pane into
/// the main layout and moves no focus. The close goes out on the main
/// window's stream as `:window-close` sends it.
#[test]
fn an_os_close_merges_the_window_and_leaves_the_focus_where_it_is() {
    let (mut h, mut rx, w) = harness_with_w2_and_main_channel();
    let path = h.write_file("a.txt", "a\n");
    h.stoat.focus_window(w);
    h.open_file(&path);
    h.stoat.focus_window(MAIN_WINDOW);
    let focus = h.stoat.active_workspace().panes.focus();
    stoat::test_fixture::drain_apc(&mut rx);

    let effect = stoat::event_loop::deliver_window_event(
        &mut h.stoat,
        WindowIpcEvent::Closed { window: w.0 },
    );

    let panes = &h.stoat.active_workspace().panes;
    assert_eq!(
        (
            effect,
            h.stoat.windows.len(),
            h.stoat.windows.focused,
            panes.split_pane_ids().len(),
            panes.focus() == focus,
            window_closes(&mut rx),
        ),
        (
            UpdateEffect::Redraw,
            1,
            MAIN_WINDOW,
            2,
            true,
            vec![WindowCloseCommand { window: w.0 }],
        )
    );
}

/// A window that only ever showed its scratch pane leaves no pane in the main
/// layout, and its scratch editor and buffer go with it.
#[test]
fn closing_a_window_drops_its_untouched_scratch_pane() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let counts = |stoat: &Stoat| {
        let ws = stoat.active_workspace();
        (ws.editors.len(), ws.buffers.len())
    };
    let before = counts(&h.stoat);
    let w = h.open_window("w2", 60, 20);
    paint_window(&mut h.stoat, w);

    stoat::event_loop::deliver_window_event(&mut h.stoat, WindowIpcEvent::Closed { window: w.0 });

    assert_eq!(
        (
            h.stoat.active_workspace().panes.split_pane_ids().len(),
            counts(&h.stoat),
        ),
        (1, before)
    );
}

/// A workspace that is not active merges its own layout for the closed
/// window.
#[test]
fn closing_a_window_merges_its_layout_in_every_loaded_workspace() {
    let (mut h, _rx, w) = harness_with_w2_and_main_channel();
    let other = h.create_workspace();
    let executor = h.stoat.executor.clone();
    let ws = &mut h.stoat.workspaces[other];
    ws.seat_layout(LayoutSlot::Window("w2".into()), &executor);
    let focus = ws.panes.focus();
    ws.panes.pane_mut(focus).view = View::Label("kept".into());

    stoat::event_loop::deliver_window_event(&mut h.stoat, WindowIpcEvent::Closed { window: w.0 });

    let ws = &h.stoat.workspaces[other];
    assert_eq!(
        (
            ws.seat.clone(),
            ws.window_layouts.len(),
            ws.panes
                .split_panes()
                .map(|(_, pane)| pane.view.clone())
                .nth(1),
        ),
        (LayoutSlot::Main, 0, Some(View::Label("kept".into())))
    );
}

#[test]
fn a_closed_report_for_an_unknown_window_changes_nothing() {
    let (mut h, _rx, _) = harness_with_w2_and_main_channel();

    stoat::event_loop::deliver_window_event(&mut h.stoat, WindowIpcEvent::Closed { window: 99 });

    assert_eq!(
        (
            h.stoat.windows.len(),
            h.stoat.active_workspace().panes.split_pane_ids().len(),
        ),
        (2, 1)
    );
}

/// A report for a window the registry does not hold moves no focus, changes
/// or scrolls no pane, arms no pool settle, and owes no frame, so one that
/// races its window's close is absorbed.
#[test]
fn a_report_for_an_unknown_window_changes_nothing() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let body: String = (0..200).map(|i| format!("line {i}\n")).collect();
    open_scratch_file(&mut h, &body);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    h.stoat.pool_settle = None;
    let state = |h: &stoat::test_harness::TestHarness| {
        let ws = h.stoat.active_workspace();
        let ids = ws.panes.split_pane_ids();
        let panes = ids
            .iter()
            .map(|&id| {
                let pane = ws.panes.pane(id);
                let View::Editor(editor) = pane.view else {
                    panic!("each split pane shows the file");
                };
                let editor = &ws.editors[editor];
                (pane.area, editor.scroll_row as f32 + editor.scroll_frac)
            })
            .collect::<Vec<_>>();
        (ws.panes.focus(), ids, panes, h.stoat.pool_settle.is_some())
    };
    let recorded = state(&h);

    let effects = [
        WindowIpcEvent::Focused { window: 9 },
        WindowIpcEvent::Resized {
            window: 9,
            cols: 50,
            rows: 20,
            cell: (9, 18),
            scale: 1000,
        },
        WindowIpcEvent::Closed { window: 9 },
        WindowIpcEvent::Mouse {
            window: 9,
            kind: MouseKind::Press(IpcMouseButton::Left),
            col: 3,
            row: 2,
            mods: 0,
        },
        WindowIpcEvent::Wheel {
            window: 9,
            col: 3,
            row: 2,
            mods: 0,
            lines: 1.0,
        },
    ]
    .map(|event| h.stoat.handle_window_ipc(WindowIpc::Event(event)));

    assert_eq!((effects, state(&h)), ([UpdateEffect::None; 5], recorded));
}

/// A focus report moves the process's focus to the window it names, which
/// seats that window's layout, and a report for the main window brings it
/// back.
#[test]
fn a_focus_report_moves_the_focus_to_its_window_and_back() {
    let (mut h, _rx, w) = harness_with_w2_and_main_channel();
    let mut report = |window: u32| {
        stoat::event_loop::deliver_window_event(&mut h.stoat, WindowIpcEvent::Focused { window });
        (
            h.stoat.windows.focused,
            h.stoat.windows.seated,
            h.stoat.active_workspace().seat.clone(),
        )
    };

    assert_eq!(
        [report(w.0), report(0)],
        [
            (w, w, LayoutSlot::Window("w2".into())),
            (MAIN_WINDOW, MAIN_WINDOW, LayoutSlot::Main),
        ]
    );
}

/// A focus move to another window ends every pointer gesture and closes the
/// hover of the window it left.
#[test]
fn a_focus_move_between_windows_ends_the_gestures_and_closes_the_hover() {
    use ratatui::style::Style;
    use stoat::{
        app::{ButtonRepeat, Click, PressSource},
        conflict_session::ConflictHover,
        lsp::hover::{HoverOutcome, HoverPopup},
        merge_view::Side,
        pane::NodeId,
    };

    let (mut h, _rx, w) = harness_with_w2_and_main_channel();
    let (editor, buffer) = h.stoat.focused_editor_ids().expect("a focused editor");
    let s = &mut h.stoat;
    let now = s.executor.now();
    let press = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 1,
        row: 1,
        modifiers: KeyModifiers::NONE,
    };
    s.button_repeat = Some(ButtonRepeat {
        source: PressSource::Terminal(press),
        due: now,
        _timer: s.executor.spawn(async {}),
    });
    s.click = Some(Click {
        cell: (None, 1, 1),
        at: now,
        placed: None,
    });
    s.editor_drag = Some((editor, buffer, true));
    s.terminal_drag = Some((TermId::default(), true));
    s.divider_drag = Some((NodeId::default(), 0));
    s.modal_separator_drag = Some(ModalKind::Palette);
    s.commits_separator_drag = true;
    s.minimap_drag = Some(MinimapDrag::Editor(editor));

    s.hover_cell = Some((1, 1));
    s.hover_diag = Some(0);
    s.conflict_hover = Some(ConflictHover {
        chunk: 0,
        side: Side::Ours,
        merge_row: None,
    });
    s.pending_hover = Some(HoverPopup::new(
        vec![vec![("hi".to_owned(), Style::default())]],
        0,
        editor,
    ));
    s.pending_hover_request
        .arm(s.executor.spawn_blocking(|| HoverOutcome::Empty));

    stoat::event_loop::deliver_window_event(&mut h.stoat, WindowIpcEvent::Focused { window: w.0 });

    let s = &h.stoat;
    assert_eq!(
        (
            (
                s.commits_separator_drag,
                s.hover_cell,
                s.editor_drag,
                s.terminal_drag,
                s.divider_drag,
                s.modal_separator_drag,
                s.hover_diag,
                s.conflict_hover,
            ),
            [
                s.minimap_drag.is_none(),
                s.pending_hover.is_none(),
                !s.pending_hover_request.is_pending(),
                s.click.is_none(),
                s.button_repeat.is_none(),
            ],
        ),
        ((false, None, None, None, None, None, None, None), [true; 5])
    );
}

/// A focus report for the window that holds the focus moves nothing, so a
/// gesture in progress goes on. Focusing that window directly moves nothing
/// either.
#[test]
fn a_focus_report_for_the_focused_window_keeps_a_gesture() {
    let (mut h, _rx, _) = harness_with_w2_and_main_channel();
    h.stoat.commits_separator_drag = true;

    stoat::event_loop::deliver_window_event(&mut h.stoat, WindowIpcEvent::Focused { window: 0 });
    h.stoat.focus_window(MAIN_WINDOW);

    assert!(h.stoat.commits_separator_drag, "the drag goes on");
}

/// An open modal follows the focus to the other window.
///
/// Each window is compared with its own paint under the same focus with no
/// modal open, since a window without the focus paints its panes faded.
#[test]
fn an_open_modal_follows_the_focus_to_the_other_window() {
    use stoat_action::OpenCommandPalette;

    let (mut h, _rx, w) = harness_with_w2_and_main_channel();
    stoat::event_loop::deliver_window_event(&mut h.stoat, WindowIpcEvent::Focused { window: w.0 });
    let main_unfocused = paint_window(&mut h.stoat, MAIN_WINDOW);
    let w_focused = paint_window(&mut h.stoat, w);
    stoat::event_loop::deliver_window_event(&mut h.stoat, WindowIpcEvent::Focused { window: 0 });

    action_handlers::dispatch(&mut h.stoat, &OpenCommandPalette);
    stoat::event_loop::deliver_window_event(&mut h.stoat, WindowIpcEvent::Focused { window: w.0 });

    assert_eq!(
        (
            h.stoat.command_palette.is_some(),
            paint_window(&mut h.stoat, MAIN_WINDOW) == main_unfocused,
            paint_window(&mut h.stoat, w) != w_focused,
        ),
        (true, true, true)
    );
}

/// A dock focus returns to the split layout when the focus moves to a window
/// the dock does not stand in, and stays when the dock stands in the window
/// the focus moves to. A focus on a dock that is gone returns too.
#[test]
fn a_dock_focus_returns_to_the_split_layout_when_the_focus_changes_window() {
    let (mut h, _rx, w) = harness_with_w2_and_main_channel();
    let [dock, gone] = [(); 2].map(|()| {
        h.stoat.active_workspace_mut().docks.insert(DockPanel {
            view: View::Label("dock".into()),
            side: DockSide::Left,
            visibility: DockVisibility::Open { width: 20 },
            default_width: 20,
            window: MAIN_WINDOW_NAME.into(),
            area: Default::default(),
        })
    });
    h.stoat.active_workspace_mut().docks.remove(gone);
    let mut focus_after_report = |target, window: u32| {
        h.stoat.active_workspace_mut().focus = FocusTarget::Dock(target);
        stoat::event_loop::deliver_window_event(&mut h.stoat, WindowIpcEvent::Focused { window });
        h.stoat.active_workspace().focus
    };

    assert_eq!(
        [
            focus_after_report(dock, w.0),
            focus_after_report(dock, 0),
            focus_after_report(gone, w.0),
        ],
        [
            FocusTarget::SplitPane,
            FocusTarget::Dock(dock),
            FocusTarget::SplitPane,
        ]
    );
}

/// A dock the focus leaves for another window ends its chord mode, as a view
/// the focus leaves within one window does.
#[test]
fn a_dock_the_focus_leaves_for_another_window_ends_its_chord_mode() {
    use stoat::view_lifecycle::scratch_editor_view;

    let (mut h, _rx, w) = harness_with_w2_and_main_channel();
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let view = scratch_editor_view(ws, executor);
    let View::Editor(editor) = view else {
        panic!("a scratch editor view");
    };
    ws.editors[editor].mode = "space_pane_display".into();
    let dock = ws.docks.insert(DockPanel {
        view,
        side: DockSide::Left,
        visibility: DockVisibility::Open { width: 20 },
        default_width: 20,
        window: MAIN_WINDOW_NAME.into(),
        area: Default::default(),
    });
    ws.focus = FocusTarget::Dock(dock);

    stoat::event_loop::deliver_window_event(&mut h.stoat, WindowIpcEvent::Focused { window: w.0 });

    assert_eq!(h.stoat.active_workspace().editors[editor].mode, "normal");
}

/// A split pane the focus leaves for another window ends its chord mode, in
/// the main window and in an Extended Window alike, though the first pane of
/// each window's layout carries the same id.
#[test]
fn a_split_pane_the_focus_leaves_for_another_window_ends_its_chord_mode() {
    let (mut h, _rx, w) = harness_with_w2_and_main_channel();
    let mut leave_in_a_chord_for = |to: WindowId| {
        let editor = h
            .stoat
            .active_workspace()
            .focused_editor()
            .map(|(id, _)| id)
            .expect("the focused window shows an editor");

        h.stoat.set_focused_mode("space_pane_display".into());
        stoat::event_loop::deliver_window_event(
            &mut h.stoat,
            WindowIpcEvent::Focused { window: to.0 },
        );
        h.stoat.active_workspace().editors[editor].mode.clone()
    };

    assert_eq!(
        [leave_in_a_chord_for(w), leave_in_a_chord_for(MAIN_WINDOW)],
        ["normal", "normal"]
    );
}

/// A pointer event of `kind` from socket window `window` at cell `col`, `row`.
fn pointer_from(window: u32, kind: MouseKind, col: u16, row: u16) -> WindowIpc {
    WindowIpc::Event(WindowIpcEvent::Mouse {
        window,
        kind,
        col,
        row,
        mods: 0,
    })
}

/// One line of precise wheel travel from `window` at cell 5, 3.
fn line_of_wheel_from(window: WindowId) -> WindowIpc {
    WindowIpc::Event(WindowIpcEvent::Wheel {
        window: window.0,
        col: 5,
        row: 3,
        mods: 0,
        lines: 1.0,
    })
}

/// An 80x24 harness with `w2` opened at 60x20 over a 200-line file, painted
/// once, with the focus on the main window.
fn long_file_in_w2() -> (stoat::test_harness::TestHarness, WindowId) {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let w = h.open_window("w2", 60, 20);
    h.stoat.focus_window(w);
    let body: String = (0..200).map(|i| format!("line {i}\n")).collect();
    open_scratch_file(&mut h, &body);
    h.stoat.focus_window(MAIN_WINDOW);
    h.snapshot_window(w);
    (h, w)
}

/// The scroll target of the focused editor of `window`, in rows.
fn scroll_target_in(h: &mut stoat::test_harness::TestHarness, window: WindowId) -> f32 {
    h.stoat.in_window(window, |stoat| {
        let editor = app::focused_editor_mut(stoat).expect("editor");
        editor.scroll_row as f32 + editor.scroll_frac
    })
}

/// An 80x24 harness with `w2` opened at 60x20 and holding the focus.
fn w2_focused() -> (stoat::test_harness::TestHarness, WindowId) {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let w = h.open_window("w2", 60, 20);
    h.stoat.focus_window(w);
    (h, w)
}

/// A press in a window without the focus moves the focus there, then lands
/// on the pane that window's own hit-test finds under the pointer.
#[test]
fn a_press_in_another_window_focuses_it_and_the_pane_under_the_pointer() {
    let (mut h, w) = w2_focused();
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    let left = h.stoat.active_workspace().panes.split_pane_ids()[0];
    h.stoat.focus_window(MAIN_WINDOW);

    h.stoat.handle_window_ipc(pointer_from(
        w.0,
        MouseKind::Press(IpcMouseButton::Left),
        2,
        3,
    ));

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            h.stoat.windows.focused,
            h.stoat.windows.seated,
            ws.seat.clone(),
            ws.panes.focus()
        ),
        (w, w, LayoutSlot::Window("w2".into()), left)
    );
}

/// The focus moves before the press is noted, so the move leaves the press's
/// double-click pair in place, keyed to the window it arrived in.
#[test]
fn a_press_in_another_window_starts_its_own_double_click_pair() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let w = h.open_window("w2", 60, 20);

    h.stoat.handle_window_ipc(pointer_from(
        w.0,
        MouseKind::Press(IpcMouseButton::Left),
        2,
        3,
    ));

    assert_eq!(
        h.stoat.click.as_ref().map(|click| click.cell),
        Some((Some(w.0), 2, 3))
    );
}

#[test]
fn a_wheel_over_a_window_without_the_focus_scrolls_its_pane_and_keeps_the_focus() {
    let (mut h, w) = long_file_in_w2();

    h.stoat.handle_window_ipc(line_of_wheel_from(w));

    assert_eq!(
        (
            h.stoat.windows.focused,
            h.stoat.windows.seated,
            scroll_target_in(&mut h, w)
        ),
        (MAIN_WINDOW, MAIN_WINDOW, 3.0)
    );
}

#[test]
fn a_notch_over_a_window_without_the_focus_scrolls_its_pane() {
    let (mut h, w) = long_file_in_w2();

    h.stoat
        .handle_window_ipc(pointer_from(w.0, MouseKind::WheelDown, 5, 3));

    assert_eq!(
        (h.stoat.windows.focused, scroll_target_in(&mut h, w)),
        (MAIN_WINDOW, 3.0)
    );
}

/// A modal shows in the focused window alone, so a wheel over another window
/// passes it and scrolls the pane under the pointer there.
#[test]
fn a_wheel_over_a_window_without_the_focus_passes_the_open_modal() {
    let (mut h, w) = long_file_in_w2();
    let root = PathBuf::from("/wheel-ipc-finder");
    for name in ["a.rs", "b.rs", "c.rs"] {
        h.fake_fs().insert_file(root.join(name), b"x\n");
    }
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenFileFinder);
    h.settle();

    h.stoat.handle_window_ipc(line_of_wheel_from(w));

    let selected = h
        .stoat
        .file_finder
        .as_ref()
        .expect("finder open")
        .active_core_ref()
        .picklist
        .selected;
    assert_eq!((selected, scroll_target_in(&mut h, w)), (0, 3.0));
}

/// A drag or a release needs a press in its own window to have started it,
/// and a window without the focus holds no such press, so both leave the
/// drag armed in the focused window alone.
#[test]
fn a_drag_and_a_release_from_a_window_without_the_focus_are_dropped() {
    let (mut h, w) = long_file_in_w2();
    let body: String = (0..20).map(|i| format!("main line {i}\n")).collect();
    let path = h.write_file("main.rs", &body);
    h.open_file(&path);
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 8, 4));
    let (armed, head) = (h.stoat.editor_drag, h.primary_head_offset());
    assert!(armed.is_some(), "the main window's press arms a drag");

    let effects = [
        MouseKind::Drag(IpcMouseButton::Left),
        MouseKind::Release(IpcMouseButton::Left),
    ]
    .map(|kind| h.stoat.handle_window_ipc(pointer_from(w.0, kind, 5, 3)));

    assert_eq!(
        (
            effects,
            h.stoat.windows.focused,
            h.stoat.editor_drag,
            h.primary_head_offset()
        ),
        ([UpdateEffect::None; 2], MAIN_WINDOW, armed, head)
    );
}

/// The terminal the process runs in is the main window, so a press in its
/// own stream takes the focus back there.
#[test]
fn a_terminal_press_returns_the_focus_to_the_main_window() {
    let (mut h, _) = w2_focused();

    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 5, 3));

    assert_eq!(
        (
            h.stoat.windows.focused,
            h.stoat.windows.seated,
            h.stoat.active_workspace().seat.clone()
        ),
        (MAIN_WINDOW, MAIN_WINDOW, LayoutSlot::Main)
    );
}

/// The focus moves before a terminal press is noted, so the move leaves the
/// press's double-click pair in place.
#[test]
fn a_terminal_press_under_another_window_s_focus_starts_its_double_click_pair() {
    let (mut h, _) = w2_focused();

    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 5, 3));

    assert_eq!(
        h.stoat.click.as_ref().map(|click| click.cell),
        Some((None, 5, 3))
    );
}

#[test]
fn terminal_motion_under_another_window_s_focus_sets_no_hover() {
    let (mut h, w) = w2_focused();

    h.stoat.update(mouse_event(MouseEventKind::Moved, 5, 3));

    assert_eq!((h.stoat.hover_cell, h.stoat.windows.focused), (None, w));
}

/// A left press on pool 0 of socket window `window` at cell 2, 3.
fn pool_press(window: u32) -> WindowIpc {
    WindowIpc::Event(WindowIpcEvent::PoolMouse {
        window,
        pool: 0,
        kind: MouseKind::Press(IpcMouseButton::Left),
        col: 2,
        row: 3,
        cell_col: 1,
        cell_row: 1,
        mods: 0,
    })
}

/// A 30 by 100 grid reported for pool 0 of socket window `window`.
fn pool_sized_in(window: u32) -> WindowIpc {
    WindowIpc::Event(WindowIpcEvent::PoolSized {
        window,
        pool: 0,
        cols: 100,
        rows: 30,
    })
}

/// An 80x24 harness with `w2` opened at 60x20, where the main window's one
/// pane shows one terminal session and `w2`'s one pane shows another. Both
/// panes are of index 0, so both draw pool 0. Returns the main window's
/// session first.
fn a_terminal_in_each_window() -> (stoat::test_harness::TestHarness, WindowId, TermId, TermId) {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let w = h.open_window("w2", 60, 20);
    let show_a_session = |stoat: &mut Stoat| {
        let ws = stoat.active_workspace_mut();
        let id = ws.terms.insert(fake_term_session(4, 10).0);
        let focus = ws.panes.focus();
        ws.panes.pane_mut(focus).view = View::Terminal(id);
        id
    };
    let first = show_a_session(&mut h.stoat);
    let second = h.stoat.in_window(w, show_a_session);
    (h, w, first, second)
}

/// The pool grids the workspace holds for `first` and `second`.
fn pool_grids(
    h: &stoat::test_harness::TestHarness,
    first: TermId,
    second: TermId,
) -> [Option<(u16, u16)>; 2] {
    let grids = &h.stoat.active_workspace().term_pool_grids;
    [first, second].map(|id| grids.get(&id).copied())
}

/// The main window's pool stands in its grid, so a press on it takes the
/// focus back to the main window.
#[test]
fn a_pool_press_returns_the_focus_to_the_main_window() {
    let (mut h, _) = w2_focused();

    h.stoat.handle_window_ipc(pool_press(MAIN_WINDOW.0));

    assert_eq!(
        (h.stoat.windows.focused, h.stoat.windows.seated),
        (MAIN_WINDOW, MAIN_WINDOW)
    );
}

/// Pool 0 exists in every window, so a size report sizes the terminal of the
/// window it names.
#[test]
fn a_pool_size_report_sizes_the_terminal_of_its_window() {
    let (mut h, w, first, second) = a_terminal_in_each_window();

    h.stoat.handle_window_ipc(pool_sized_in(w.0));

    assert_eq!(pool_grids(&h, first, second), [None, Some((30, 100))]);
}

#[test]
fn a_pool_size_report_for_the_main_window_lands_there_under_another_window_s_focus() {
    let (mut h, w, first, second) = a_terminal_in_each_window();
    h.stoat.focus_window(w);

    h.stoat.handle_window_ipc(pool_sized_in(MAIN_WINDOW.0));

    assert_eq!(
        (pool_grids(&h, first, second), h.stoat.windows.seated),
        ([Some((30, 100)), None], w)
    );
}

/// A pool press focuses its window first, then lands on the pane that
/// window's own hit-test finds under the pointer, and the pool's cell is
/// held only while the press is routed.
#[test]
fn a_pool_press_focuses_its_window_and_the_pane_under_it() {
    let (mut h, w) = w2_focused();
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    let left = h.stoat.active_workspace().panes.split_pane_ids()[0];
    h.stoat.focus_window(MAIN_WINDOW);

    h.stoat.handle_window_ipc(pool_press(w.0));

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            h.stoat.windows.focused,
            ws.seat.clone(),
            ws.panes.focus(),
            h.stoat.pool_pointer
        ),
        (w, LayoutSlot::Window("w2".into()), left, None)
    );
}

/// A pool report from a window the registry does not hold is dropped rather
/// than read in another window.
#[test]
fn a_pool_report_for_an_unknown_window_is_dropped() {
    let (mut h, w, _, _) = a_terminal_in_each_window();
    h.stoat.focus_window(w);

    let effects =
        [pool_sized_in(99), pool_press(99)].map(|message| h.stoat.handle_window_ipc(message));

    assert_eq!(
        (
            effects,
            h.stoat.active_workspace().term_pool_grids.len(),
            h.stoat.windows.focused
        ),
        ([UpdateEffect::None; 2], 0, w)
    );
}

/// The main window's left press arrives in the terminal's own stream, so
/// the same press over the socket is not read a second time.
#[test]
fn a_left_press_from_the_main_window_over_the_socket_is_not_read() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    h.open_window("w2", 60, 20);

    let effect = h.stoat.handle_window_ipc(pointer_from(
        MAIN_WINDOW.0,
        MouseKind::Press(IpcMouseButton::Left),
        2,
        3,
    ));

    assert_eq!((effect, h.stoat.editor_drag), (UpdateEffect::None, None));
}

/// A harness at 80 by 24 with a file open in the main window and the Extended
/// Window `w2` open, the focus in main.
fn file_and_w2() -> (stoat::test_harness::TestHarness, WindowId) {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let file = h.write_file("a.rs", "fn main() {}\n");
    h.open_file(&file);
    let w = h.open_window("w2", 60, 20);
    (h, w)
}

/// The terminal cursor stands only in the window that holds the focus, though
/// each window's layout keeps a focused editor of its own.
///
/// The window the focus left answers no cell before its next paint too, while
/// its editor still holds the cell of its last paint.
#[test]
fn the_terminal_cursor_stands_only_in_the_focused_window() {
    let (mut h, w) = file_and_w2();
    let read = |h: &mut stoat::test_harness::TestHarness| {
        [MAIN_WINDOW, w].map(|window| {
            h.stoat
                .in_window(window, |stoat| stoat.primary_cursor_screen_pos())
                .is_some()
        })
    };
    let paint_and_read = |h: &mut stoat::test_harness::TestHarness| {
        h.snapshot_window(MAIN_WINDOW);
        h.snapshot_window(w);
        read(h)
    };

    let before = paint_and_read(&mut h);
    h.stoat.focus_window(w);
    let unpainted = read(&mut h);

    assert_eq!(
        [before, unpainted, paint_and_read(&mut h)],
        [[true, false], [false, false], [false, true]]
    );
}

/// An Extended Window's frame carries the terminal cursor only while that
/// window holds the focus.
#[test]
fn an_extended_window_frame_carries_the_cursor_only_while_it_holds_the_focus() {
    let (mut h, w) = file_and_w2();
    let cursor = |h: &mut stoat::test_harness::TestHarness| {
        stoat::event_loop::paint_extended_windows(&mut h.stoat)[0]
            .cursor
            .is_some()
    };
    let before = cursor(&mut h);
    h.stoat.focus_window(w);

    assert_eq!([before, cursor(&mut h)], [false, true]);
}

/// A harness at 80 by 24 with the Extended Window `w2` open at 40 by 10.
fn w2_at_40_by_10() -> (stoat::test_harness::TestHarness, WindowId) {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let w = h.open_window("w2", 40, 10);
    (h, w)
}

/// Deliver the report that sizes `window` to 50 by 20 with `cell` and `scale`.
fn report_50_by_20(
    h: &mut stoat::test_harness::TestHarness,
    window: WindowId,
    cell: (u16, u16),
    scale: u32,
) -> UpdateEffect {
    stoat::event_loop::deliver_window_event(
        &mut h.stoat,
        WindowIpcEvent::Resized {
            window: window.0,
            cols: 50,
            rows: 20,
            cell,
            scale,
        },
    )
}

/// A resize report for an Extended Window writes that window's size, cell and
/// scale and lays its layout out, and leaves the main window as it was.
#[test]
fn a_resize_report_sizes_its_window_and_lays_its_layout_out() {
    let (mut h, w) = w2_at_40_by_10();
    h.stoat.pool_settle = None;

    let effect = report_50_by_20(&mut h, w, (9, 18), 2000);

    let window = h.stoat.in_window(w, |stoat| {
        let ws = stoat.active_workspace();
        (
            stoat.size(),
            stoat.surface.cell_pixels,
            stoat.surface.display_scale,
            ws.panes.pane(ws.panes.focus()).area == stoat.layout_size(),
        )
    });
    assert_eq!(
        (
            window,
            (h.stoat.size(), h.stoat.pool_settle.is_some(), effect)
        ),
        (
            (Rect::new(0, 0, 50, 20), Some((9, 18)), Some(2.0), true),
            (Rect::new(0, 0, 80, 24), true, UpdateEffect::Redraw)
        )
    );
}

/// A resize report with a zero cell and a zero scale clears the cell and the
/// scale its window held.
#[test]
fn a_resize_report_with_no_cell_or_scale_clears_them() {
    let (mut h, w) = w2_at_40_by_10();
    report_50_by_20(&mut h, w, (9, 18), 2000);

    report_50_by_20(&mut h, w, (0, 0), 0);

    assert_eq!(
        h.stoat.in_window(w, |stoat| {
            (stoat.surface.cell_pixels, stoat.surface.display_scale)
        }),
        (None, None)
    );
}

/// A resize report fits the terminal its window shows to the terminal's pane
/// before the next frame.
#[test]
fn a_resize_report_fits_the_terminal_of_its_window() {
    let (mut h, w) = w2_at_40_by_10();
    let id = h.stoat.in_window(w, |stoat| {
        let ws = stoat.active_workspace_mut();
        let id = ws.terms.insert(fake_term_session(4, 10).0);
        let focus = ws.panes.focus();
        ws.panes.pane_mut(focus).view = View::Terminal(id);
        id
    });

    report_50_by_20(&mut h, w, (9, 18), 2000);

    let (term, area) = h.stoat.in_window(w, |stoat| {
        let ws = stoat.active_workspace();
        let term = &ws.terms[id].term;
        (
            (term.rows(), term.cols()),
            ws.panes.pane(ws.panes.focus()).area,
        )
    });
    assert_eq!(term, (usize::from(area.height), usize::from(area.width)));
}

/// A resize report that names the main window is not read, because the main
/// window's size, cell and scale arrive in the terminal's own stream.
#[test]
fn a_resize_report_for_the_main_window_is_not_read() {
    let (mut h, _w) = w2_at_40_by_10();

    report_50_by_20(&mut h, MAIN_WINDOW, (9, 18), 2000);

    assert_eq!(
        (
            h.stoat.size(),
            h.stoat.surface.cell_pixels,
            h.stoat.surface.display_scale
        ),
        (Rect::new(0, 0, 80, 24), None, None)
    );
}

/// The terminal's own resize sizes and lays out the main window while an
/// Extended Window holds the focus, and leaves that window seated.
#[test]
fn a_terminal_resize_sizes_the_main_window_under_another_window_s_focus() {
    let (mut h, w) = w2_at_40_by_10();
    h.stoat.focus_window(w);

    h.stoat.update(Event::Resize(100, 30));

    let main = h.stoat.in_window(MAIN_WINDOW, |stoat| {
        let ws = stoat.active_workspace();
        (
            stoat.size(),
            ws.panes.pane(ws.panes.focus()).area == stoat.layout_size(),
        )
    });
    assert_eq!(
        (h.stoat.size(), main, h.stoat.windows.seated),
        (Rect::new(0, 0, 40, 10), (Rect::new(0, 0, 100, 30), true), w)
    );
}

/// The tty's cell size and the ident reply's display scale land on the main
/// window while an Extended Window holds the focus, and the focused window
/// keeps its own.
#[test]
fn the_terminal_s_cell_size_and_scale_reach_the_main_window_alone() {
    let (mut h, w) = w2_at_40_by_10();
    h.stoat.focus_window(w);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    h.stoat.set_cell_pixels_rx(rx);
    let (_events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();

    tx.send(Some((9, 18))).expect("the app holds the receiver");
    h.stoat.drain_pending(&mut events);
    h.stoat.handle_stoatty_present(Some(StoattyPeer {
        protocol: stoatty_protocol::PROTOCOL_VERSION,
        scale: 2000,
    }));

    assert_eq!(
        (
            h.stoat.surface.cell_pixels,
            h.stoat.surface.display_scale,
            h.stoat.in_window(MAIN_WINDOW, |stoat| {
                (stoat.surface.cell_pixels, stoat.surface.display_scale)
            }),
        ),
        (None, None, (Some((9, 18)), Some(2.0)))
    );
}

#[test]
fn window_close_without_stoatty_reports() {
    let mut h = stoat::test_harness::TestHarness::default();

    action_handlers::dispatch(&mut h.stoat, &CloseWindow);

    assert_eq!(h.stoat.pending_message, Some("needs stoatty".to_owned()));
}

/// Closing the main window, or a window the registry does not hold, answers
/// `false` and sends stoatty nothing.
#[test]
fn closing_the_main_or_an_unknown_window_changes_nothing() {
    let (mut h, mut main_rx, _w2) = harness_with_opened_w2();

    let answers = [
        h.stoat.close_window(MAIN_WINDOW),
        h.stoat.close_window(WindowId(9)),
    ];

    assert_eq!(
        (answers, h.stoat.windows.len(), window_closes(&mut main_rx)),
        ([false, false], 2, vec![])
    );
}

/// A window closed while `in_window` seats it without the focus leaves the
/// main window and its layout seated.
#[test]
fn closing_a_seated_window_without_the_focus_seats_main() {
    let (mut h, _main_rx, w2) = harness_with_opened_w2();

    let inside = h.stoat.in_window(w2, |stoat| {
        (
            stoat.close_window(w2),
            stoat.windows.seated,
            stoat.active_workspace().seat.clone(),
        )
    });

    assert_eq!(
        (inside, h.stoat.windows.len(), h.stoat.windows.seated),
        ((true, MAIN_WINDOW, LayoutSlot::Main), 1, MAIN_WINDOW)
    );
}

/// A window closed while another Extended Window holds the focus leaves that
/// window focused and seated, and stoatty hears of the close on the main
/// window's stream.
#[test]
fn closing_a_window_from_another_window_tells_stoatty_on_the_main_stream() {
    let (mut h, mut main_rx, w2) = harness_with_opened_w2();
    window_new_outcome(&mut h, None);
    let w3 = h.stoat.windows.by_name("w3").expect("w3 is open");
    h.stoat.focus_window(w3);
    stoat::test_fixture::drain_apc(&mut main_rx);

    let closed = h.stoat.close_window(w2);

    assert_eq!(
        (
            closed,
            h.stoat.windows.len(),
            h.stoat.windows.focused,
            h.stoat.windows.seated,
            window_closes(&mut main_rx),
        ),
        (true, 2, w3, w3, vec![WindowCloseCommand { window: 1 }])
    );
}

/// Dispatch one `:window-name` and return the status message it leaves behind.
fn window_name_outcome(h: &mut stoat::test_harness::TestHarness, name: &str) -> Option<String> {
    action_handlers::dispatch(
        &mut h.stoat,
        &RenameWindow {
            name: name.to_owned(),
        },
    );
    h.stoat.pending_message.clone()
}

/// The names of the open windows, in Window order.
fn window_names(stoat: &Stoat) -> Vec<&str> {
    stoat
        .windows
        .iter()
        .map(|window| window.name.as_str())
        .collect()
}

/// Park a layout under the window name `name` in workspace `ws`, as a window
/// of that name leaves one once the main window's layout is seated again.
fn park_window_layout(h: &mut stoat::test_harness::TestHarness, ws: WorkspaceId, name: &str) {
    let executor = h.stoat.executor.clone();
    let workspace = &mut h.stoat.workspaces[ws];
    workspace.seat_layout(LayoutSlot::Window(name.to_owned()), &executor);
    workspace.seat_layout(LayoutSlot::Main, &executor);
}

/// The focused window takes the trimmed name, and each loaded workspace keeps
/// the window's layout under it, seated or parked.
#[test]
fn window_name_renames_the_focused_window_in_every_loaded_workspace() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let w = h.open_window("w2", 40, 10);
    let other = h.create_workspace();
    park_window_layout(&mut h, other, "w2");
    h.stoat.focus_window(w);

    let message = window_name_outcome(&mut h, " left ");

    assert_eq!(
        (
            window_names(&h.stoat),
            h.stoat.active_workspace().seat.clone(),
            h.stoat.workspaces[other]
                .window_layouts
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            message,
        ),
        (
            vec!["main", "left"],
            LayoutSlot::Window("left".into()),
            vec!["left".to_owned()],
            None,
        )
    );
}

/// Each refusal reports why and leaves every window's name as it was. A name
/// is in use while a window has it or a workspace parks a layout under it.
#[test]
fn window_name_refusals_change_no_name() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let w = h.open_window("w2", 40, 10);
    h.open_window("dash", 40, 10);
    let other = h.create_workspace();
    park_window_layout(&mut h, other, "old");

    let mut messages = vec![window_name_outcome(&mut h, "x")];
    h.stoat.focus_window(w);
    for name in ["  ", "main", "dash", "old"] {
        messages.push(window_name_outcome(&mut h, name));
    }

    assert_eq!(
        (messages, window_names(&h.stoat)),
        (
            [
                "the main window keeps its name",
                "window name is empty",
                "window main exists",
                "window dash exists",
                "window old exists",
            ]
            .map(|message| Some(message.to_owned()))
            .to_vec(),
            vec!["main", "w2", "dash"],
        )
    );
}

#[test]
fn window_name_to_the_window_s_own_name_reports_nothing() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let w = h.open_window("w2", 40, 10);
    h.stoat.focus_window(w);

    let message = window_name_outcome(&mut h, "w2");

    assert_eq!(
        (window_names(&h.stoat), message),
        (vec!["main", "w2"], None)
    );
}

#[test]
fn window_name_without_stoatty_reports() {
    let mut h = stoat::test_harness::TestHarness::default();

    assert_eq!(
        window_name_outcome(&mut h, "left"),
        Some("needs stoatty".to_owned())
    );
}

/// A harness that stoatty's window streams reach, with `left` opened by
/// `:window-new` and focused, and both channels drained of what the open sent.
fn harness_with_focused_left() -> (
    stoat::test_harness::TestHarness,
    UnboundedReceiver<Vec<u8>>,
    UnboundedReceiver<ApcBatch>,
    WindowId,
) {
    let (mut h, mut main_rx, mut window_rx) = harness_with_window_streams();
    window_new_outcome(&mut h, Some("left"));
    let w = h.stoat.windows.by_name("left").expect("left is open");
    h.stoat.focus_window(w);
    while main_rx.try_recv().is_ok() {}
    while window_rx.try_recv().is_ok() {}
    (h, main_rx, window_rx, w)
}

/// The new title goes out on the renamed window's own stream, which stoatty
/// writes inside that window's span, and the main window's stream carries
/// nothing.
#[test]
fn renaming_a_window_retitles_it_through_its_own_stream() {
    let (mut h, mut main_rx, mut window_rx, w) = harness_with_focused_left();

    let message = window_name_outcome(&mut h, "dash");

    assert_eq!(
        (
            message,
            main_rx.try_recv().ok(),
            std::iter::from_fn(|| window_rx.try_recv().ok()).collect::<Vec<_>>(),
        ),
        (
            None,
            None,
            vec![ApcBatch {
                window: w,
                bytes: b"\x1b]0;stoat dash\x07".to_vec(),
            }],
        )
    );
}

/// A control character would end the title sequence early, so the title
/// leaves it out.
#[test]
fn a_control_character_in_a_window_name_stays_out_of_its_title() {
    let (mut h, _main_rx, mut window_rx, w) = harness_with_focused_left();

    let renamed = h.stoat.rename_window(w, "da\x07sh".into());

    assert_eq!(
        (
            renamed,
            std::iter::from_fn(|| window_rx.try_recv().ok()).collect::<Vec<_>>(),
        ),
        (
            true,
            vec![ApcBatch {
                window: w,
                bytes: b"\x1b]0;stoat dash\x07".to_vec(),
            }],
        )
    );
}

/// An 80 by 24 harness whose workspace is `kit`, with the Extended Windows
/// `left` and `dash` open at 40 by 10, in that Window order.
fn kit_with_left_and_dash() -> (stoat::test_harness::TestHarness, WindowId, WindowId) {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    h.stoat.active_workspace_mut().name = "kit".to_owned();
    let left = h.open_window("left", 40, 10);
    let dash = h.open_window("dash", 40, 10);
    (h, left, dash)
}

/// Dispatch one `:window-order` and return the status message it leaves
/// behind.
fn window_order_outcome(h: &mut stoat::test_harness::TestHarness, order: usize) -> Option<String> {
    action_handlers::dispatch(&mut h.stoat, &SetWindowOrder { order });
    h.stoat.pending_message.clone()
}

/// The focused window takes the order, the windows it passes shift by one,
/// and the chip in every window's bar reads its new `W<n>`.
///
/// The bars paint in cells, so each window's first row reads its bar. The
/// main window's row is cut after its chip, since its tab follows.
#[test]
fn window_order_places_the_focused_window_and_every_chip_follows() {
    let (mut h, left, dash) = kit_with_left_and_dash();
    h.stoat.focus_window(dash);

    let message = window_order_outcome(&mut h, 1);
    h.stoat.stoatty = false;
    let [dash_bar, main_bar, left_bar] = [dash, MAIN_WINDOW, left]
        .map(|window| h.window_text(window).lines().next().map(str::to_owned));
    let main_chip: Option<String> = main_bar.map(|row| row.chars().take(14).collect());

    assert_eq!(
        (
            window_names(&h.stoat),
            message,
            dash_bar.as_deref(),
            main_chip.as_deref(),
            left_bar.as_deref(),
        ),
        (
            vec!["dash", "main", "left"],
            None,
            Some(" kit   W1 dash"),
            Some(" kit   W2 main"),
            Some(" kit   W3 left"),
        )
    );
}

#[test]
fn window_order_of_zero_or_past_the_last_window_is_refused() {
    let (mut h, _left, _dash) = kit_with_left_and_dash();

    let messages = [0, 4].map(|order| window_order_outcome(&mut h, order));

    assert_eq!(
        (window_names(&h.stoat), messages),
        (
            vec!["main", "left", "dash"],
            [
                Some("no window order 0".to_owned()),
                Some("no window order 4".to_owned())
            ]
        )
    );
}

#[test]
fn window_order_at_the_window_s_own_position_changes_nothing() {
    let (mut h, _left, dash) = kit_with_left_and_dash();
    h.stoat.focus_window(dash);

    let message = window_order_outcome(&mut h, 3);

    assert_eq!(
        (window_names(&h.stoat), message),
        (vec!["main", "left", "dash"], None)
    );
}

#[test]
fn window_order_without_stoatty_reports() {
    let mut h = stoat::test_harness::TestHarness::default();

    assert_eq!(
        window_order_outcome(&mut h, 1),
        Some("needs stoatty".to_owned())
    );
}

/// An 80x24 harness with an Extended Window `w2` whose parked surface covers
/// `parked`.
fn harness_with_w2(parked: Rect) -> (stoat::test_harness::TestHarness, WindowId) {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let w = h.stoat.windows.open("w2".to_owned());
    h.stoat.windows.get_mut(w).expect("w2 is open").surface.size = parked;
    (h, w)
}

/// The cells one frame of `window` paints, with that window seated for it.
fn paint_window(stoat: &mut Stoat, window: WindowId) -> Buffer {
    stoat.in_window(window, |stoat| {
        let mut buf = Buffer::empty(stoat.size());
        stoat::event_loop::paint_frame(stoat, &mut buf);
        buf
    })
}

/// Inside `in_window` the size, the layout and the focus answers are the
/// seated window's, and afterwards they are the main window's again.
#[test]
fn in_window_swaps_the_surface_and_the_layout_and_puts_both_back() {
    let (mut h, w) = harness_with_w2(Rect::new(0, 0, 40, 10));
    let focused_editor =
        |stoat: &Stoat| stoat.active_workspace().focused_editor().map(|(id, _)| id);
    let main_editor = focused_editor(&h.stoat);
    let seen = |stoat: &Stoat| {
        (
            stoat.size(),
            stoat.windows.seated,
            stoat.active_workspace().seat.clone(),
            focused_editor(stoat) == main_editor,
            stoat.seat_has_focus(),
        )
    };

    let inside = h.stoat.in_window(w, |stoat| seen(stoat));

    assert_eq!(
        (inside, seen(&h.stoat)),
        (
            (
                Rect::new(0, 0, 40, 10),
                w,
                LayoutSlot::Window("w2".into()),
                false,
                false
            ),
            (
                Rect::new(0, 0, 80, 24),
                MAIN_WINDOW,
                LayoutSlot::Main,
                true,
                true
            ),
        )
    );
}

/// A paint that writes the surface while a window is seated writes that
/// window's surface, which stays with the window once main is seated again.
#[test]
fn a_stamp_written_in_a_window_stays_in_that_window() {
    let (mut h, w) = harness_with_w2(Rect::new(0, 0, 40, 10));
    let span = 0..4;

    h.stoat
        .in_window(w, |stoat| stoat.surface.tab_bar_spans.push(span.clone()));

    assert_eq!(
        (
            h.stoat.surface.tab_bar_spans.clone(),
            h.stoat
                .windows
                .get(w)
                .map(|window| window.surface.tab_bar_spans.clone()),
        ),
        (Vec::new(), Some(vec![span]))
    );
}

/// The APC sender carries the seated window, so a batch sent inside
/// `in_window` goes to that window's terminal.
#[test]
fn the_seated_window_stamps_the_apc_sender() {
    let (mut h, w) = harness_with_w2(Rect::new(0, 0, 40, 10));
    let (main_tx, _main_rx) = tokio::sync::mpsc::unbounded_channel();
    let (window_tx, _window_rx) = tokio::sync::mpsc::unbounded_channel();
    h.stoat.set_apc_tx(main_tx);
    h.stoat.set_window_apc_tx(window_tx);
    let stamp = |stoat: &Stoat| stoat.apc_tx.as_ref().map(|tx| tx.window);

    let inside = h.stoat.in_window(w, |stoat| stamp(stoat));

    assert_eq!([inside, stamp(&h.stoat)], [Some(w), Some(MAIN_WINDOW)]);
}

/// Focusing a window seats it, so outside `in_window` the seated window is
/// the focused one.
#[test]
fn focus_window_seats_the_window_it_focuses() {
    let (mut h, w) = harness_with_w2(Rect::new(0, 0, 40, 10));

    h.stoat.focus_window(w);

    assert_eq!(
        (
            h.stoat.windows.focused,
            h.stoat.windows.seated,
            h.stoat.seat_has_focus()
        ),
        (w, w, true)
    );
}

/// A window the registry does not hold is neither seated nor focused, so the
/// main window keeps its surface.
#[test]
fn an_unknown_window_is_neither_seated_nor_focused() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);

    h.stoat.seat_window(WindowId(99));
    h.stoat.focus_window(WindowId(99));

    assert_eq!(
        (
            h.stoat.windows.seated,
            h.stoat.windows.focused,
            h.stoat.size()
        ),
        (MAIN_WINDOW, MAIN_WINDOW, Rect::new(0, 0, 80, 24))
    );
}

/// A modal opened while the main window holds the focus paints and dims
/// there and leaves every cell of another window as it was.
#[test]
fn a_modal_paints_only_in_the_focused_window() {
    use stoat_action::OpenCommandPalette;

    let (mut h, w) = harness_with_w2(Rect::new(0, 0, 80, 24));
    h.stoat.settings.ui_modal_dim = Some(0.65);
    let main_before = paint_window(&mut h.stoat, MAIN_WINDOW);
    let w_before = paint_window(&mut h.stoat, w);

    action_handlers::dispatch(&mut h.stoat, &OpenCommandPalette);

    assert_eq!(
        (
            paint_window(&mut h.stoat, w) == w_before,
            paint_window(&mut h.stoat, MAIN_WINDOW) != main_before,
        ),
        (true, true)
    );
}

/// A window paints its focused pane's mode chip only while it holds the
/// focus, so the focus coming and going changes its cells and puts them back.
#[test]
fn a_window_without_the_focus_marks_no_pane_focused() {
    let (mut h, w) = harness_with_w2(Rect::new(0, 0, 80, 24));
    h.stoat.stoatty = false;
    let chips = |buf: &Buffer| {
        let text: String = buf.content.iter().map(|cell| cell.symbol()).collect();
        text.matches(" NOR ").count()
    };
    let unfocused = paint_window(&mut h.stoat, w);

    h.stoat.focus_window(w);
    let focused = paint_window(&mut h.stoat, w);
    h.stoat.focus_window(MAIN_WINDOW);

    assert_eq!(
        (
            chips(&unfocused),
            chips(&focused),
            paint_window(&mut h.stoat, w) == unfocused
        ),
        (0, 1, true)
    );
}

/// A hover, the key hints and a badge shown while the main window holds the
/// focus leave every cell of another window as it was.
#[test]
fn a_popup_the_hints_and_a_badge_paint_only_in_the_focused_window() {
    use ratatui::style::Style;
    use stoat::{lsp::hover::HoverPopup, test_fixture::corner_badge};

    let (mut h, w) = harness_with_w2(Rect::new(0, 0, 80, 24));
    let editor = h.stoat.focused_editor_ids().expect("a focused editor").0;
    let w_before = paint_window(&mut h.stoat, w);

    h.stoat.pending_hover = Some(HoverPopup::new(
        vec![vec![("hover".to_owned(), Style::default())]],
        0,
        editor,
    ));
    h.stoat.key_hints_visible = true;
    h.stoat.badges.insert(corner_badge("badge"));

    assert_eq!(paint_window(&mut h.stoat, w), w_before);
}

/// A dimming modal opened while the main window holds the focus lays its
/// scrim over that window and none over another.
#[test]
fn a_modal_scrim_lays_only_in_the_focused_window() {
    let mut h = dimming_harness(stoatty_protocol::PROTOCOL_VERSION);
    let size = h.stoat.size();
    let w = h.stoat.windows.open("w2".to_owned());
    h.stoat.windows.get_mut(w).expect("w2 is open").surface.size = size;
    open_finder(&mut h);

    let main = frame_scrims(&mut h).map(|scrims| scrims.len());
    h.stoat.seat_window(w);

    assert_eq!(
        (main, frame_scrims(&mut h)),
        ([1, 1], [Vec::new(), Vec::new()])
    );
}

/// A window's dock paints its border marked only while the window holds the
/// focus, even with the workspace focus on that dock.
#[test]
fn a_window_without_the_focus_marks_no_dock_focused() {
    let (mut h, w) = harness_with_w2(Rect::new(0, 0, 80, 24));
    h.stoat.stoatty = false;
    h.stoat.theme = two_border_theme();
    let ws = h.stoat.active_workspace_mut();
    let dock = ws.docks.insert(DockPanel {
        view: View::Label("dock".into()),
        side: DockSide::Right,
        visibility: DockVisibility::Open { width: 30 },
        default_width: 30,
        window: "w2".to_owned(),
        area: Rect::default(),
    });
    ws.focus = FocusTarget::Dock(dock);
    let corner_fg = |h: &mut stoat::test_harness::TestHarness| {
        let buf = paint_window(&mut h.stoat, w);
        let area = h.stoat.active_workspace().docks[dock].area;
        buf[(area.x, area.y)].fg
    };
    let unfocused = corner_fg(&mut h);

    h.stoat.focus_window(w);

    assert_eq!(
        (unfocused, corner_fg(&mut h)),
        (Color::Rgb(0x55, 0x66, 0x77), Color::Rgb(0xaa, 0xbb, 0xcc))
    );
}

/// A theme whose focused border inks `#aabbcc` and whose inactive border inks
/// `#556677`, so a test reads a focus mark off one border cell.
fn two_border_theme() -> Arc<stoat::theme::Theme> {
    let (config, _) = stoat_config::parse(
        r##"theme t { ui.border.focused.fg = "#aabbcc"; ui.border.inactive.fg = "#556677"; }"##,
    );
    let theme = stoat::theme::Theme::from_config(&config.expect("the theme parses"), "t")
        .expect("the theme builds");
    Arc::new(theme)
}

/// Each Extended Window paints at its own terminal's size from its own seat,
/// and the main window is seated again once every window has painted.
#[test]
fn a_frame_paints_each_extended_window_at_its_own_size() {
    let (mut h, a) = harness_with_w2(Rect::new(0, 0, 40, 10));
    let b = h.stoat.windows.open("w3".to_owned());
    h.stoat.windows.get_mut(b).expect("w3 is open").surface.size = Rect::new(0, 0, 30, 8);

    let frames = stoat::event_loop::paint_extended_windows(&mut h.stoat);

    let painted: Vec<_> = frames
        .iter()
        .map(|frame| {
            (
                frame.window,
                frame.buffer.area,
                frame.cursor,
                frame.captures.len(),
            )
        })
        .collect();
    assert_eq!(
        (painted, h.stoat.windows.seated, h.stoat.size()),
        (
            vec![
                (a, Rect::new(0, 0, 40, 10), None, 0),
                (b, Rect::new(0, 0, 30, 8), None, 0)
            ],
            MAIN_WINDOW,
            Rect::new(0, 0, 80, 24)
        )
    );
}

/// A window whose terminal has not reported a size paints no frame.
#[test]
fn a_window_with_no_size_paints_no_frame() {
    let (mut h, _) = harness_with_w2(Rect::default());

    let frames = stoat::event_loop::paint_extended_windows(&mut h.stoat);

    assert_eq!(frames.len(), 0);
}

/// An Extended Window's frame carries the undercurls of the diagnostics its
/// own grid shows.
#[test]
fn an_extended_window_frame_carries_its_own_undercurls() {
    let (mut h, w) = harness_with_w2(Rect::new(0, 0, 40, 10));
    let path = h.write_file("a.txt", "alpha\n");
    h.stoat.focus_window(w);
    h.open_file(&path);
    let undercurls = |h: &mut stoat::test_harness::TestHarness| {
        stoat::event_loop::paint_extended_windows(&mut h.stoat)
            .iter()
            .map(|frame| (frame.window, frame.undercurl.is_empty()))
            .collect::<Vec<_>>()
    };
    let clean = undercurls(&mut h);

    publish_one_diagnostic(&mut h, &path, lsp_types::DiagnosticSeverity::ERROR);

    assert_eq!(
        (clean, undercurls(&mut h)),
        (vec![(w, true)], vec![(w, false)])
    );
}

/// Run the loop to its first published frame and hand that frame to `read`.
///
/// `read` runs while the loop is alive and after the frame's last emit, since
/// the frame awaits nothing between its publish and that emit.
fn first_published_frame<T>(
    h: &mut stoat::test_harness::TestHarness,
    read: impl FnOnce(&RenderFrame) -> T,
) -> T {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        h.stoat.persistence_disabled = true;
        h.stoat.redraw_notify.notify_one();
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
        let (render_tx, mut render_rx) = watch::channel(None);
        let _keep = event_tx;

        let read = tokio::select! {
            _ = h.stoat.run(event_rx, render_tx) => None,
            read = async {
                render_rx.changed().await.ok()?;
                render_rx.borrow().as_ref().map(read)
            } => read,
        };
        read.expect("the loop publishes a frame")
    })
}

/// A frame of the run loop paints the main window from its own seat, with no
/// terminal cursor while another window holds the focus. The frame carries
/// that window's grid with the cursor, and the focused window is seated again.
///
/// The tab bar takes every window's top row while two windows are open, so
/// the window's cursor sits on the row below the bar.
#[test]
fn a_run_loop_frame_paints_every_window_and_seats_the_focused_one_again() {
    let (mut h, w) = harness_with_w2(Rect::new(0, 0, 40, 10));
    h.stoat.focus_window(w);

    let painted = first_published_frame(&mut h, |frame| {
        let extended: Vec<_> = frame
            .extended
            .iter()
            .map(|window| (window.window, window.buffer.area, window.cursor))
            .collect();
        (frame.buffer.area, frame.cursor, extended)
    });

    assert_eq!(
        (painted, h.stoat.windows.seated),
        (
            (
                Rect::new(0, 0, 80, 24),
                None,
                vec![(w, Rect::new(0, 0, 40, 10), Some((6, 1)))]
            ),
            w
        )
    );
}

/// A frame of the run loop runs each Extended Window's emits from that
/// window's seat, so the window's scene, its pane's pool and its one-line
/// minimap leave through its own stream.
#[test]
fn a_run_loop_frame_emits_each_window_through_its_own_stream() {
    let (mut h, w) = harness_with_w2(Rect::new(0, 0, 40, 10));
    let (main_tx, _main_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let (window_tx, mut window_rx) = tokio::sync::mpsc::unbounded_channel::<ApcBatch>();
    h.stoat.set_apc_tx(main_tx);
    h.stoat.set_window_apc_tx(window_tx);

    first_published_frame(&mut h, |_| ());

    let pane_index = h.stoat.in_window(w, |stoat| {
        let ws = stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).index
    });
    let commands = stoat::test_fixture::drain_apc_window(&mut window_rx, w);
    let resets = commands
        .iter()
        .filter(|command| matches!(command, command::Command::Reset))
        .count();
    let pools: Vec<u32> = commands
        .iter()
        .filter_map(|command| match command {
            command::Command::PoolRegion(region) => Some(region.pool),
            _ => None,
        })
        .collect();
    let minimap_lines: Vec<u32> = commands
        .iter()
        .filter_map(|command| match command {
            command::Command::MinimapLen(len) => Some(len.lines),
            _ => None,
        })
        .collect();
    assert_eq!(
        (resets, pools, minimap_lines),
        (1, vec![pane_index], vec![1])
    );
}

/// An 80x24 harness with an Extended Window `w2` of 40x10, whose main window
/// builds the minimap of an eight-slice file one slice per sync.
///
/// The build is pending. The receiver comes back to keep the main window's
/// stream open, and no test reads it.
fn pending_build_beside_w2() -> (
    stoat::test_harness::TestHarness,
    UnboundedReceiver<Vec<u8>>,
    WindowId,
) {
    let (mut h, w) = harness_with_w2(Rect::new(0, 0, 40, 10));
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    open_scratch_file(
        &mut h,
        &vec!["fn a() {}"; 8 * SYNC_SLICE as usize].join("\n"),
    );
    let _ = h.stoat.render();
    emit_apc_scene(&mut h.stoat);
    for content in h.stoat.surface.ledger.minimap_content.values_mut() {
        content.budget = std::time::Duration::ZERO;
    }
    emit_minimap(&mut h.stoat);
    assert!(
        h.stoat.minimap_build_pending,
        "an eight-slice build outruns one sync"
    );
    (h, rx, w)
}

/// A frame's emits keep the main window's minimap build pending after an
/// Extended Window's emit finds none, so the frame timer keeps advancing it.
#[test]
fn a_run_loop_frame_keeps_a_build_pending_past_another_windows_emit() {
    let (mut h, _rx, _) = pending_build_beside_w2();

    first_published_frame(&mut h, |_| ());

    assert!(h.stoat.minimap_build_pending, "the main build is pending");
}

/// Build-only frame ticks finish the main window's minimap build while
/// another window holds the focus, since each tick keeps the build pending
/// until it ends.
#[test]
fn build_only_ticks_finish_the_main_build_from_another_window() {
    let (mut h, _rx, w) = pending_build_beside_w2();
    h.stoat.focus_window(w);

    for _ in 0..64 {
        if !h.stoat.minimap_build_pending {
            break;
        }
        h.stoat.frame_tick(SCROLL_FRAME.as_secs_f32());
    }

    let main_pending = h.stoat.in_window(MAIN_WINDOW, |stoat| {
        stoat
            .surface
            .ledger
            .minimap_content
            .values()
            .any(|content| content.build_pending())
    });
    assert_eq!(
        (
            main_pending,
            h.stoat.minimap_build_pending,
            h.stoat.windows.seated
        ),
        (false, false, w)
    );
}

/// Nothing may assume a stoatty is listening before the handshake says so,
/// since the rich protocol splatters raw payload over a foreign terminal.
#[test]
fn a_fresh_stoat_assumes_no_stoatty_is_listening() {
    draw_type_at_full_cell();
    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let stoat = Stoat::new(
        scheduler.executor(),
        Settings::default(),
        PathBuf::from("/repo"),
    );

    assert!(!stoat.stoatty, "the default is the safe one");
}

/// The first frames go out before the handshake can answer, so confirming a
/// listener has to repaint them rather than only affect later frames.
#[test]
fn a_confirmed_stoatty_sets_the_flag_and_repaints() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    h.stoat.stoatty = false;

    assert_eq!(
        h.stoat
            .handle_stoatty_present(Some(peer(stoatty_protocol::PROTOCOL_VERSION))),
        UpdateEffect::Redraw
    );
    assert!(h.stoat.stoatty, "and the flag stays set");
    assert_eq!(
        h.stoat.stoatty_protocol,
        stoatty_protocol::PROTOCOL_VERSION,
        "the peer's version is kept for gating what may be emitted"
    );
}

/// A stoatty from before the version field answers the handshake without
/// one, and is still a stoatty. Reading the report as a bare presence flag
/// would lose the distinction the version exists to carry.
#[test]
fn a_stoatty_predating_the_version_field_still_confirms_at_version_zero() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    h.stoat.stoatty = false;

    assert_eq!(
        h.stoat.handle_stoatty_present(Some(peer(0))),
        UpdateEffect::Redraw
    );
    assert!(h.stoat.stoatty, "a version-less reply is still a stoatty");
    assert_eq!(h.stoat.stoatty_protocol, 0);
}

/// The bin layer wires the app up before the run loop drains the handshake,
/// so the theme defaults cannot go out there and ride confirmation instead.
///
/// The zoom claim rides with them, asking for the press in band. That is
/// what makes the combo work over a link: the handshake and the presses
/// both cross it, where the window socket the claim used to wait for names
/// a path on the wrong machine.
#[test]
fn confirming_a_stoatty_sends_the_theme_defaults_and_claims_the_zoom() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    h.stoat.stoatty = false;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    h.stoat
        .handle_stoatty_present(Some(peer(stoatty_protocol::PROTOCOL_VERSION)));

    let sent: Vec<u8> = std::iter::from_fn(|| rx.try_recv().ok())
        .flatten()
        .collect();
    let mut expected = osc_default_colors(&h.stoat.theme);
    assert!(
        expected.starts_with(b"\x1b]10;"),
        "the harness theme defines the default colors this covers"
    );
    command::encode_zoom_capture_into(&mut expected, true, true);
    assert_eq!(
        sent, expected,
        "confirmation pushes the theme defaults and an inband zoom claim, \
             and nothing else"
    );
}

/// The zoom claim goes out on the handshake and stays out.
///
/// The presses come back down the pty, so the handshake is the whole round
/// trip and the window socket is no part of it. That is what makes the claim
/// hold over a link, where the socket names a path on the wrong machine and
/// never connects at all.
///
/// Nothing here releases it either. A terminal drops the claim when this
/// process leaves the alternate screen, which it can see for itself.
#[test]
fn the_zoom_claim_rides_the_handshake_alone() {
    let claim = |on: bool| {
        let mut out = Vec::new();
        command::encode_zoom_capture_into(&mut out, on, on);
        out
    };

    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    h.stoat.stoatty = false;
    h.stoat.window_ipc_connected = false;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    // Every zoom frame, not a count of the claims, so a release sent before
    // anything was claimed shows up here too.
    let zoom_frames = |rx: &mut UnboundedReceiver<Vec<u8>>| {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|frame| *frame == claim(true) || *frame == claim(false))
            .collect::<Vec<_>>()
    };

    h.stoat
        .handle_stoatty_present(Some(peer(stoatty_protocol::PROTOCOL_VERSION)));
    assert_eq!(
        zoom_frames(&mut rx),
        vec![claim(true)],
        "the handshake alone claims the combo, with no socket in sight",
    );

    h.stoat.handle_window_ipc(WindowIpc::Connected);
    h.stoat.handle_window_ipc(WindowIpc::Disconnected);
    assert_eq!(
        zoom_frames(&mut rx),
        Vec::<Vec<u8>>::new(),
        "and the socket coming and going says nothing about it",
    );
}

#[test]
fn an_unanswered_handshake_leaves_the_session_foreign() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    h.stoat.stoatty = false;

    assert_eq!(h.stoat.handle_stoatty_present(None), UpdateEffect::None);
    assert!(!h.stoat.stoatty, "a silent terminal is a foreign one");
}

/// A stoatty at `protocol` and a display scale of 1, as its ident reply
/// states them.
fn peer(protocol: u32) -> StoattyPeer {
    StoattyPeer {
        protocol,
        scale: 1000,
    }
}

/// A repeat report follows a change of the cell size and repaints against the
/// new size, while the protocol of the first report stays.
#[test]
fn a_repeat_ident_report_repaints() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    h.stoat.stoatty = false;
    h.stoat
        .handle_stoatty_present(Some(peer(stoatty_protocol::PROTOCOL_VERSION)));

    assert_eq!(
        (
            h.stoat.handle_stoatty_present(Some(peer(1))),
            h.stoat.stoatty_protocol
        ),
        (UpdateEffect::Redraw, stoatty_protocol::PROTOCOL_VERSION),
    );
}

/// Each ident report states the display scale in thousandths, and the app
/// keeps the latest. A repeat after the first report moves it, a scale of
/// zero states none, and so does a report of no stoatty.
#[test]
fn an_ident_report_keeps_its_display_scale() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    h.stoat.stoatty = false;
    let mut report = |scale, protocol: Option<u32>| {
        let peer = protocol.map(|protocol| StoattyPeer { protocol, scale });
        h.stoat.handle_stoatty_present(peer);
        h.stoat.surface.display_scale
    };
    let current = Some(stoatty_protocol::PROTOCOL_VERSION);

    assert_eq!(
        [
            report(1500, current),
            report(2000, current),
            report(0, current),
            report(1000, None),
        ],
        [Some(1.5), Some(2.0), None, None]
    );
}

/// A result list lays its rows out by pixels under a stoatty at
/// `PAGE_NUDGE_PROTOCOL` that has stated its cell size and display scale, and
/// under none short of any of the three.
#[test]
fn a_list_lays_out_by_pixels_from_the_page_nudge_protocol() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    h.stoat.surface.cell_pixels = Some((9, 18));
    let mut rows = |protocol, scale| {
        h.stoat.stoatty_protocol = protocol;
        h.stoat.surface.display_scale = scale;
        h.stoat.pixel_rows()
    };
    let page = PAGE_NUDGE_PROTOCOL;
    let pixels = RowMetrics {
        cell: [9, 18],
        scale: 1.0,
    };

    assert_eq!(
        [
            rows(page - 1, Some(1.0)),
            rows(page, Some(1.0)),
            rows(page, None),
        ],
        [None, Some(pixels), None]
    );
}

/// Report each of `sizes` as the tty's cell size and drain it, and name the
/// state of `slot` after each. A repeat ident goes back to idle after each, as
/// the input thread returns it once the answer is out.
fn slot_after_cell_sizes(
    h: &mut stoat::test_harness::TestHarness,
    slot: &ssh::PassthroughSlot,
    sizes: &[(u16, u16)],
) -> Vec<&'static str> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    h.stoat.set_cell_pixels_rx(rx);
    let (_events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    sizes
        .iter()
        .map(|&size| {
            tx.send(Some(size)).expect("the app holds the receiver");
            h.stoat.drain_pending(&mut events);
            let state = match slot.state() {
                ssh::SlotState::Idle => "idle",
                ssh::SlotState::Reidentify => "reidentify",
                _ => "other",
            };
            slot.finish_reidentify();
            state
        })
        .collect()
}

/// A window that moves to a display of another scale changes the cell size,
/// so the app asks the input thread for the ident again. The first size and a
/// size that did not change ask nothing.
#[test]
fn a_change_of_the_cell_pixel_size_asks_for_the_ident_again() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (slot, _ui_rx) = install_passthrough(&mut h.stoat);
    h.stoat.stoatty = true;

    assert_eq!(
        slot_after_cell_sizes(&mut h, &slot, &[(9, 18), (18, 36), (18, 36)]),
        ["idle", "reidentify", "idle"],
    );
}

/// The tty's cell size is the main window's, so its change asks for the ident
/// again while an Extended Window holds the focus.
#[test]
fn a_change_of_the_cell_pixel_size_asks_for_the_ident_under_another_window_s_focus() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (slot, _ui_rx) = install_passthrough(&mut h.stoat);
    let w = h.open_window("w2", 40, 10);
    h.stoat.focus_window(w);

    assert_eq!(
        slot_after_cell_sizes(&mut h, &slot, &[(9, 18), (18, 36), (18, 36)]),
        ["idle", "reidentify", "idle"],
    );
}

/// A plain terminal answers no ident, so a change of its cell size asks for
/// none.
#[test]
fn a_plain_terminal_is_not_asked_again() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (slot, _ui_rx) = install_passthrough(&mut h.stoat);
    h.stoat.stoatty = false;

    assert_eq!(
        slot_after_cell_sizes(&mut h, &slot, &[(9, 18), (18, 36)]),
        ["idle", "idle"],
    );
}

fn zoom(delta: i32) -> WindowIpc {
    WindowIpc::Event(WindowIpcEvent::Zoom { window: 0, delta })
}

fn chord(ch: char) -> WindowIpc {
    WindowIpc::Event(WindowIpcEvent::Chord { window: 0, ch })
}

/// Precision wheel travel at the primary window's first cell.
fn wheel_ipc(lines: f32) -> WindowIpc {
    WindowIpc::Event(WindowIpcEvent::Wheel {
        window: 0,
        col: 1,
        row: 1,
        mods: 0,
        lines,
    })
}

/// A width-120 harness over one `.rs` file whose second line changed,
/// rendered in the diff view. The first line is unchanged, so it paints as
/// a context row on both sides, and the removed line paints as a block row
/// on the left.
fn diff_syntax_harness() -> stoat::test_harness::TestHarness {
    let mut h = stoat::test_harness::TestHarness::with_size(120, 20);
    // The column scans below address fixed side-by-side columns, so the
    // pane must span the full width rather than share it with a minimap.
    h.stoat.minimap_override = Some(false);
    h.stage_review_scenario(
        "/repo",
        &[(
            "a.rs",
            "fn keep() {}\nfn old() {}\n",
            "fn keep() {}\nfn new() {}\n",
        )],
    );
    h.stoat.set_diff_warm_auto(true);
    h.open_file(Path::new("/repo/a.rs"));
    h.settle_diff_jobs();
    app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .set_diff_view(true);
    h.snapshot();
    h
}

/// The foreground of the first `glyph` cell on the row holding `text`.
fn glyph_fg(h: &stoat::test_harness::TestHarness, text: &str, glyph: &str) -> String {
    let buf = h.rendered_buffer();
    let line = |y: u16| -> String {
        (0..buf.area.width)
            .map(|x| buf[(x, y)].symbol().chars().next().unwrap_or(' '))
            .collect()
    };
    let row = (0..buf.area.height)
        .find(|&y| line(y).contains(text))
        .unwrap_or_else(|| panic!("{text:?} rendered"));
    let x = (0..buf.area.width)
        .find(|&x| buf[(x, row)].symbol() == glyph)
        .unwrap_or_else(|| panic!("{glyph:?} on the {text:?} row"));
    format!("{:?}", buf[(x, row)].style().fg)
}

/// The distinct foregrounds of the non-blank cells in `cols` on the row
/// holding `text`, which is one color exactly where nothing colors tokens.
fn row_colors(h: &stoat::test_harness::TestHarness, cols: Range<u16>, text: &str) -> usize {
    let buf = h.rendered_buffer();
    let row = row_holding(buf, cols.clone(), text);
    cols.filter(|&x| !buf[(x, row)].symbol().trim().is_empty())
        .map(|x| format!("{:?}", buf[(x, row)].style().fg))
        .collect::<BTreeSet<_>>()
        .len()
}

/// The glyphs of the cells in `cols` that carry `modifier`, on the row holding
/// `text`.
fn glyphs_with(
    h: &stoat::test_harness::TestHarness,
    cols: Range<u16>,
    text: &str,
    modifier: Modifier,
) -> String {
    let buf = h.rendered_buffer();
    let row = row_holding(buf, cols.clone(), text);
    cols.filter(|&x| buf[(x, row)].modifier.contains(modifier))
        .map(|x| buf[(x, row)].symbol().to_string())
        .collect()
}

/// The first row whose glyphs in `cols` contain `text`.
fn row_holding(buf: &Buffer, cols: Range<u16>, text: &str) -> u16 {
    let line = |y: u16| -> String {
        cols.clone()
            .map(|x| buf[(x, y)].symbol().chars().next().unwrap_or(' '))
            .collect()
    };
    (0..buf.area.height)
        .find(|&y| line(y).contains(text))
        .unwrap_or_else(|| panic!("{text:?} rendered in cols {cols:?}"))
}

/// The left text cells of the diff view `h` paints, before the mid-divider.
fn diff_left_text(h: &stoat::test_harness::TestHarness) -> Range<u16> {
    let cols = diff_columns(h);
    cols.left_text_x..cols.left_text_x + cols.left_content_w as u16
}

/// The right text cells of the diff view `h` paints.
fn diff_right_text(h: &stoat::test_harness::TestHarness) -> Range<u16> {
    let cols = diff_columns(h);
    cols.right_text_x..cols.right_text_x + cols.right_content_w as u16
}

/// The columns `h`'s frame lays a diff view of files under a hundred lines
/// out in, rich as its theme resolves under stoatty.
fn diff_columns(h: &stoat::test_harness::TestHarness) -> DiffColumns {
    let theme = &h.stoat.theme;
    let rich = stoat::render::review::diff_rich_gutter_scale(
        h.stoat.stoatty,
        theme,
        theme.get(stoat::theme::scope::UI_TEXT),
    );
    DiffColumns::compute(h.rendered_buffer().area, DiffLayout::diff_view(2, rich))
}

/// With nothing over the panes the combo is a pane resize, so the focused
/// pane takes room from its neighbor.
#[test]
fn a_zoom_step_with_no_modal_open_resizes_the_focused_pane() {
    let mut h = stoat::test_harness::TestHarness::with_size(101, 40);
    let left = h.stoat.active_workspace().panes.focus();
    let right = h
        .stoat
        .active_workspace_mut()
        .panes
        .split(stoat::pane::Axis::Vertical);
    h.stoat.active_workspace_mut().panes.set_focus(left);
    let width = |h: &stoat::test_harness::TestHarness, id| {
        h.stoat.active_workspace().panes.pane(id).area.width
    };
    assert_eq!((width(&h, left), width(&h, right)), (50, 50));

    h.stoat.handle_window_ipc(zoom(1));

    assert_eq!(
        (width(&h, left), width(&h, right)),
        (60, 40),
        "the focused pane grew a step against its neighbor"
    );
}

/// Inside the diff view there is no pane the reader is looking at to
/// resize, so the combo turns the one dial that screen has instead. What it
/// zooms there is the changed code, so the shrink key recedes the unchanged
/// context further and the grow key brings it back.
#[test]
fn a_zoom_step_in_the_diff_view_tunes_the_soften_and_leaves_the_panes_alone() {
    let mut h = stoat::test_harness::TestHarness::with_size(101, 40);
    let left = h.stoat.active_workspace().panes.focus();
    let right = h
        .stoat
        .active_workspace_mut()
        .panes
        .split(stoat::pane::Axis::Vertical);
    h.stoat.active_workspace_mut().panes.set_focus(left);
    let widths = |h: &stoat::test_harness::TestHarness| {
        (
            h.stoat.active_workspace().panes.pane(left).area.width,
            h.stoat.active_workspace().panes.pane(right).area.width,
        )
    };
    let before = widths(&h);

    app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .set_diff_view(true);
    h.stoat.handle_window_ipc(zoom(1));

    assert_eq!(
        (h.stoat.diff_soften, widths(&h)),
        (-1, before),
        "the grow key brings the unchanged context back and moves no pane"
    );

    h.stoat.handle_window_ipc(zoom(-1));
    h.stoat.handle_window_ipc(zoom(-1));
    assert_eq!(
        h.stoat.diff_soften, 1,
        "the shrink key recedes it further, walking back past zero"
    );

    for _ in 0..8 {
        h.stoat.handle_window_ipc(zoom(-1));
    }
    assert_eq!(
        h.stoat.diff_soften,
        app::DIFF_SOFTEN_MAX,
        "and stops where the receding stops"
    );

    app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .set_diff_view(false);
    let level = h.stoat.diff_soften;
    h.stoat.handle_window_ipc(zoom(1));

    assert_eq!(
        (h.stoat.diff_soften, widths(&h) == before),
        (level, false),
        "a plain pane takes the step as a resize again"
    );
}

/// The commits overlay paints over the pane grid, so a resize there moves
/// a pane nobody sees. The combo tunes the soften instead, which is the
/// contrast the reader is actually looking at.
#[test]
fn a_zoom_step_on_the_commits_screen_tunes_the_soften() {
    let mut h = stoat::test_harness::TestHarness::with_size(101, 40);
    let left = h.stoat.active_workspace().panes.focus();
    let right = h
        .stoat
        .active_workspace_mut()
        .panes
        .split(stoat::pane::Axis::Vertical);
    h.stoat.active_workspace_mut().panes.set_focus(left);
    let widths = |h: &stoat::test_harness::TestHarness| {
        (
            h.stoat.active_workspace().panes.pane(left).area.width,
            h.stoat.active_workspace().panes.pane(right).area.width,
        )
    };
    let before = widths(&h);

    h.seed_linear_history("/repo", &[("c1", "first", &[("a.rs", "fn a() {}\n")])]);
    h.open_commits("/repo");
    h.stoat.handle_window_ipc(zoom(-1));
    // The list widens its pane, which hides the split's widths until the list
    // closes and the natural layout returns.
    action_handlers::dispatch(&mut h.stoat, &stoat_action::CloseCommits);

    assert_eq!(
        (h.stoat.diff_soften, widths(&h)),
        (1, before),
        "the shrink key recedes the preview's context and moves no pane"
    );
}

/// Syntax color competes with the diff's own marking, so the chord drops it
/// from both columns and leaves the soften and the bold to speak alone.
#[test]
fn the_syntax_chord_drops_both_diff_columns_to_one_color() {
    let mut h = diff_syntax_harness();
    assert!(
        h.stoat.diff_syntax,
        "the diff view opens with its syntax color on"
    );
    assert!(
        row_colors(&h, diff_right_text(&h), "fn keep") > 1
            && row_colors(&h, diff_left_text(&h), "fn keep") > 1
            && row_colors(&h, diff_left_text(&h), "fn old") > 1,
        "every row starts out carrying token colors"
    );

    assert_eq!(h.stoat.handle_window_ipc(chord('0')), UpdateEffect::Redraw);
    h.snapshot();
    assert_eq!(
        (
            h.stoat.diff_syntax,
            row_colors(&h, diff_right_text(&h), "fn keep"),
            row_colors(&h, diff_left_text(&h), "fn keep"),
            row_colors(&h, diff_left_text(&h), "fn old"),
        ),
        (false, 1, 1, 2),
        "every row loses its tokens, and the two left on the removed row are \
             the receded gaps against the changed word, which is the diff's own \
             marking rather than syntax"
    );

    h.stoat.handle_window_ipc(chord('0'));
    h.snapshot();
    assert!(
        h.stoat.diff_syntax && row_colors(&h, diff_right_text(&h), "fn keep") > 1,
        "a second chord brings the color back"
    );
}

/// A commit preview paints its rows through the diff view's own painter,
/// so the dial that colors them answers on that screen too. One key, one
/// meaning, wherever a diff is in front of the reader.
#[test]
fn the_syntax_chord_answers_on_the_commits_screen() {
    let mut h = stoat::test_harness::TestHarness::with_size(101, 40);
    h.seed_linear_history("/repo", &[("c1", "first", &[("a.rs", "fn a() {}\n")])]);
    h.open_commits("/repo");

    assert!(h.stoat.diff_syntax, "a session opens with syntax on");
    assert_eq!(h.stoat.handle_window_ipc(chord('0')), UpdateEffect::Redraw);
    assert!(!h.stoat.diff_syntax, "ctrl-0 flips the syntax coloring");
}

/// An in-band claim spells a chord as super plus the digit down the pty
/// rather than as a socket event, so the two deliveries have to land the
/// same handlers.
#[test]
fn the_in_band_super_digits_turn_the_diff_dials() {
    let mut h = diff_syntax_harness();
    assert!(h.stoat.diff_syntax, "a session opens with syntax on");

    h.stoat.update(inband_chord('0'));
    assert!(!h.stoat.diff_syntax, "super-0 flips the syntax coloring");
    h.stoat.update(inband_chord('9'));
    assert!(h.stoat.diff_bold, "super-9 flips the bold");
    h.stoat.update(inband_chord('6'));
    assert!(h.stoat.diff_underline, "super-6 flips the underline");

    app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .set_diff_view(false);
    h.stoat.update(inband_chord('0'));
    h.stoat.update(inband_chord('9'));
    h.stoat.update(inband_chord('6'));

    assert_eq!(
        (
            h.stoat.diff_syntax,
            h.stoat.diff_bold,
            h.stoat.diff_underline,
        ),
        (false, true, true),
        "off the diff view the in-band digits leave every dial alone",
    );
}

/// A digit chord as it arrives over the pty, which is exactly super on the
/// digit. The same press over the window socket is [`chord`].
fn inband_chord(ch: char) -> Event {
    Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::SUPER))
}

/// The terminal forwards the chord on the zoom claim rather than on what is
/// on screen, so the flag has to defend its own scope.
#[test]
fn the_syntax_chord_outside_the_diff_view_changes_nothing() {
    let mut h = diff_syntax_harness();
    app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .set_diff_view(false);

    assert_eq!(
        (h.stoat.handle_window_ipc(chord('0')), h.stoat.diff_syntax),
        (UpdateEffect::None, true),
        "a chord over a plain pane leaves the flag and the frame alone"
    );
}

/// Weight marks a change span without spending the color the syntax uses, so
/// the chord bolds every span of any kind in both columns and nothing around
/// them.
#[test]
fn the_nine_chord_bolds_every_change_span() {
    let mut h = diff_syntax_harness();
    assert_eq!(
        (
            h.stoat.diff_bold,
            glyphs_with(&h, diff_right_text(&h), "fn new", Modifier::BOLD)
        ),
        (false, String::new()),
        "a session opens with the bold off, and a code change carries none"
    );

    assert_eq!(h.stoat.handle_window_ipc(chord('9')), UpdateEffect::Redraw);
    h.snapshot();
    assert_eq!(
        (
            glyphs_with(&h, diff_right_text(&h), "fn new", Modifier::BOLD),
            glyphs_with(&h, diff_left_text(&h), "fn old", Modifier::BOLD),
            glyphs_with(&h, diff_right_text(&h), "fn keep", Modifier::BOLD),
        ),
        ("new".to_string(), "old".to_string(), String::new()),
        "each column bolds its changed word, and the context row stays plain"
    );

    h.stoat.handle_window_ipc(chord('9'));
    h.snapshot();
    assert_eq!(
        (
            h.stoat.diff_bold,
            glyphs_with(&h, diff_right_text(&h), "fn new", Modifier::BOLD)
        ),
        (false, String::new()),
        "a second chord clears it"
    );
}

/// The terminal forwards the chord on the zoom claim rather than on what is
/// on screen, so the bold flag defends its own scope as the syntax flag does.
#[test]
fn the_bold_chord_outside_the_diff_view_changes_nothing() {
    let mut h = diff_syntax_harness();
    app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .set_diff_view(false);

    assert_eq!(
        (h.stoat.handle_window_ipc(chord('9')), h.stoat.diff_bold),
        (UpdateEffect::None, false),
        "a chord over a plain pane leaves the flag and the frame alone"
    );
}

/// An underline marks a change span on every theme, whether it blends or not,
/// so the chord underlines every span in both columns and nothing around them.
#[test]
fn the_six_chord_underlines_every_change_span() {
    let mut h = diff_syntax_harness();
    assert_eq!(
        (
            h.stoat.diff_underline,
            glyphs_with(&h, diff_right_text(&h), "fn new", Modifier::UNDERLINED),
        ),
        (false, String::new()),
        "a session opens with the underline off, and a blending theme draws none"
    );

    assert_eq!(h.stoat.handle_window_ipc(chord('6')), UpdateEffect::Redraw);
    h.snapshot();
    assert_eq!(
        (
            glyphs_with(&h, diff_right_text(&h), "fn new", Modifier::UNDERLINED),
            glyphs_with(&h, diff_left_text(&h), "fn old", Modifier::UNDERLINED),
            glyphs_with(&h, diff_right_text(&h), "fn keep", Modifier::UNDERLINED),
        ),
        ("new".to_string(), "old".to_string(), String::new()),
        "each column underlines its changed word, and the context row stays plain"
    );

    h.stoat.handle_window_ipc(chord('6'));
    h.snapshot();
    assert_eq!(
        (
            h.stoat.diff_underline,
            glyphs_with(&h, diff_right_text(&h), "fn new", Modifier::UNDERLINED),
        ),
        (false, String::new()),
        "a second chord clears it"
    );
}

/// The terminal forwards the chord on the zoom claim rather than on what is
/// on screen, so the underline flag defends its own scope as the syntax flag
/// does.
#[test]
fn the_underline_chord_outside_the_diff_view_changes_nothing() {
    let mut h = diff_syntax_harness();
    app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .set_diff_view(false);

    assert_eq!(
        (
            h.stoat.handle_window_ipc(chord('6')),
            h.stoat.diff_underline
        ),
        (UpdateEffect::None, false),
        "a chord over a plain pane leaves the flag and the frame alone"
    );
}

/// The flag subtracts from the diff view alone, so a plain pane keeps the
/// color the session toggle gave it.
#[test]
fn a_plain_pane_keeps_its_color_while_the_diff_toggle_is_off() {
    let mut h = diff_syntax_harness();
    h.stoat.handle_window_ipc(chord('0'));
    h.snapshot();
    assert!(!h.stoat.diff_syntax, "the toggle is off");

    app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .set_diff_view(false);
    h.snapshot();

    // The keyword and the name it declares carry different scopes, so their
    // colors part exactly where something is coloring tokens. Reading two
    // glyphs rather than a column range keeps the gutter out of the answer.
    let keyword = glyph_fg(&h, "fn keep", "f");
    let name = glyph_fg(&h, "fn keep", "k");
    assert_ne!(
        keyword, name,
        "the same file outside the diff view still paints its tokens"
    );
}

/// A digit the diff view does not claim is a chord the terminal forwarded
/// on the claim that nothing here answers, so it must not redraw or move
/// any state.
#[test]
fn an_unclaimed_digit_chord_is_a_no_op() {
    let mut h = diff_syntax_harness();

    assert_eq!(
        (h.stoat.handle_window_ipc(chord('5')), h.stoat.diff_syntax),
        (UpdateEffect::None, true),
        "an unspoken-for digit changes nothing"
    );
}

/// An open modal owns the combo, so the panes behind it must not move.
#[test]
fn a_zoom_step_with_a_modal_open_zooms_it_and_leaves_the_panes_alone() {
    use stoat_action::OpenFileFinder;

    let mut h = stoat::test_harness::TestHarness::with_size(101, 40);
    let left = h.stoat.active_workspace().panes.focus();
    h.stoat
        .active_workspace_mut()
        .panes
        .split(stoat::pane::Axis::Vertical);
    h.stoat.active_workspace_mut().panes.set_focus(left);
    action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
    h.settle();

    h.stoat.handle_window_ipc(zoom(1));

    assert_eq!(
        modal_zoom_steps(&h.stoat.modal_zoom, ModalKind::FileFinder),
        1,
        "the open finder took the step"
    );
    assert_eq!(
        h.stoat.active_workspace().panes.pane(left).area.width,
        50,
        "and the pane behind it kept its share"
    );
}

/// The zoom press as it arrives over the pty, which is exactly super on `=`
/// or `-`. The same press over the window socket is [`zoom`].
fn inband_zoom(delta: i32) -> Event {
    let ch = if delta > 0 { '=' } else { '-' };
    Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::SUPER))
}

/// The press has to mean the same thing whichever transport carried it, so
/// the two are run against separate harnesses and compared rather than
/// checked against a number written here.
#[test]
fn an_inband_zoom_press_steps_a_modal_like_the_socket_event_does() {
    let mut over_pty = zoomable_finder();
    let mut over_socket = zoomable_finder();

    over_pty.stoat.update(inband_zoom(1));
    over_socket.stoat.handle_window_ipc(zoom(1));

    assert_eq!(
        (
            over_pty.stoat.modal_zoom.clone(),
            finder_box(&over_pty),
            over_pty.stoat.modal_zoom.is_empty(),
        ),
        (
            over_socket.stoat.modal_zoom.clone(),
            finder_box(&over_socket),
            false,
        ),
        "the press moved the modal, and moved it the same way over both",
    );
}

/// With nothing over the panes the press is a pane resize, the same as the
/// socket event is. Reaching that means passing every reader below it: the
/// keymap alone would type the character instead.
#[test]
fn an_inband_zoom_press_with_no_modal_open_resizes_the_focused_pane() {
    let mut h = stoat::test_harness::TestHarness::with_size(101, 40);
    let left = h.stoat.active_workspace().panes.focus();
    let right = h
        .stoat
        .active_workspace_mut()
        .panes
        .split(stoat::pane::Axis::Vertical);
    h.stoat.active_workspace_mut().panes.set_focus(left);
    let width = |h: &stoat::test_harness::TestHarness, id| {
        h.stoat.active_workspace().panes.pane(id).area.width
    };
    assert_eq!((width(&h, left), width(&h, right)), (50, 50));

    h.stoat.update(inband_zoom(-1));

    assert_eq!(
        (width(&h, left), width(&h, right)),
        (40, 60),
        "the focused pane gave a step to its neighbor"
    );

    // Exactly super is what the host writes. A press carrying more is some
    // other chord, and taking it here would shadow whatever the keymap has
    // for it.
    h.stoat.update(Event::Key(KeyEvent::new(
        KeyCode::Char('-'),
        KeyModifiers::SUPER | KeyModifiers::CONTROL,
    )));

    assert_eq!(
        (width(&h, left), width(&h, right)),
        (40, 60),
        "a press with more than super held is not the zoom combo"
    );
}

/// A macro replays what the user typed, and over the socket the press is
/// never typing at all. Capturing it here would make a replay zoom where the
/// recording did not.
#[test]
fn a_macro_recorded_around_an_inband_zoom_press_does_not_carry_it() {
    use stoat_action as action;

    let mut h = stoat::test_harness::TestHarness::with_size(101, 40);
    action_handlers::dispatch(&mut h.stoat, &action::RecordMacro);

    h.stoat.update(inband_zoom(1));
    h.stoat.update(Event::Key(KeyEvent::new(
        KeyCode::Char('j'),
        KeyModifiers::NONE,
    )));

    assert_eq!(
        h.stoat
            .macro_recording
            .as_ref()
            .expect("recording")
            .keys
            .iter()
            .map(|key| key.code)
            .collect::<Vec<_>>(),
        [KeyCode::Char('j')],
        "the ordinary key was recorded and the zoom press was not",
    );
}

/// A finder over a terminal and a content height that pin its box arithmetic.
/// Its fitted plate stops at the 58-column ceiling, so the width is
/// `(58 + 6z).clamp(40, 58)`, and `modal_box` gives it height
/// `(32 + 7z).clamp(12, 68)`. The box stops growing at level 6 and stops
/// shrinking at level -3, both well inside the ledger's own range.
fn zoomable_finder() -> stoat::test_harness::TestHarness {
    use stoat_action::OpenFileFinder;

    let mut h = stoat::test_harness::TestHarness::with_size(60, 70);
    action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
    h.settle();
    h.stoat
        .file_finder
        .as_mut()
        .expect("finder open")
        .content_rows = 8;
    h
}

/// The box the finder draws at the level the ledger currently holds for it.
fn finder_box(h: &stoat::test_harness::TestHarness) -> Option<Rect> {
    modal_surfaces::open_modal_box(
        &h.stoat,
        ModalKind::FileFinder,
        modal_zoom_steps(&h.stoat.modal_zoom, ModalKind::FileFinder),
    )
}

/// A modal saturates against the screen long before the ledger runs out, and
/// steps the box cannot take must not be counted -- otherwise the user has
/// to unwind invisible levels before the modal moves again.
#[test]
fn zoom_steps_stop_where_the_modal_box_stops_growing() {
    let mut h = zoomable_finder();

    for _ in 0..20 {
        h.stoat.handle_window_ipc(zoom(1));
    }
    assert_eq!(
        modal_zoom_steps(&h.stoat.modal_zoom, ModalKind::FileFinder),
        6,
        "growing stops at the last level that moves the box, not at MODAL_ZOOM_MAX"
    );
    assert_eq!(
        finder_box(&h),
        Some(Rect::new(1, 1, 58, 68)),
        "which is the largest box the area allows"
    );

    h.stoat.handle_window_ipc(zoom(-1));

    assert_eq!(
        modal_zoom_steps(&h.stoat.modal_zoom, ModalKind::FileFinder),
        5,
        "so the next step back lands one level down"
    );
    assert_eq!(
        finder_box(&h),
        Some(Rect::new(1, 1, 58, 67)),
        "and shrinks the modal on that first press"
    );
}

#[test]
fn zoom_steps_stop_where_the_modal_box_stops_shrinking() {
    let mut h = zoomable_finder();

    for _ in 0..20 {
        h.stoat.handle_window_ipc(zoom(-1));
    }
    assert_eq!(
        modal_zoom_steps(&h.stoat.modal_zoom, ModalKind::FileFinder),
        -3,
        "shrinking stops at the last level that moves the box, not at MODAL_ZOOM_MIN"
    );
    assert_eq!(
        finder_box(&h),
        Some(Rect::new(10, 29, 40, 12)),
        "which is the smallest box the modal allows"
    );

    h.stoat.handle_window_ipc(zoom(1));

    assert_eq!(
        modal_zoom_steps(&h.stoat.modal_zoom, ModalKind::FileFinder),
        -2,
        "so the next step forward lands one level up"
    );
    assert_eq!(
        finder_box(&h),
        Some(Rect::new(7, 26, 46, 18)),
        "and grows the modal on that first press"
    );
}

/// Nothing rewrites the ledger when the terminal shrinks, so a level left
/// over from a larger one sits past what the box can take. The first press
/// has to re-enter the range rather than spend itself on a counter.
#[test]
fn a_stale_zoom_level_moves_the_modal_on_its_first_step() {
    let mut h = zoomable_finder();
    h.stoat
        .modal_zoom
        .insert(ModalKind::FileFinder, MODAL_ZOOM_MAX);

    h.stoat.handle_window_ipc(zoom(-1));

    assert_eq!(
        modal_zoom_steps(&h.stoat.modal_zoom, ModalKind::FileFinder),
        5,
        "the stale level clamps into range before the step applies"
    );
    assert_eq!(
        finder_box(&h),
        Some(Rect::new(1, 1, 58, 67)),
        "so the box is a row shorter than the one the stale level drew"
    );
}

/// An area too small to host the modal has no box to measure, leaving the
/// ledger range as the only bound on a step.
#[test]
fn modal_zoom_steps_clamp_at_both_ends() {
    use stoat_action::OpenFileFinder;

    let mut h = stoat::test_harness::TestHarness::with_size(30, 20);
    action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
    h.settle();
    assert_eq!(
        modal_surfaces::open_modal_box(&h.stoat, ModalKind::FileFinder, 0),
        None,
        "the finder does not fit a terminal this small"
    );

    for _ in 0..20 {
        h.stoat.handle_window_ipc(zoom(1));
    }
    assert_eq!(
        modal_zoom_steps(&h.stoat.modal_zoom, ModalKind::FileFinder),
        MODAL_ZOOM_MAX,
        "growing stops at the ceiling"
    );

    for _ in 0..40 {
        h.stoat.handle_window_ipc(zoom(-1));
    }
    assert_eq!(
        modal_zoom_steps(&h.stoat.modal_zoom, ModalKind::FileFinder),
        MODAL_ZOOM_MIN,
        "and shrinking stops at the floor"
    );
}

#[test]
fn a_dragged_share_is_read_back_per_kind() {
    let mut h = stoat::test_harness::TestHarness::with_size(101, 40);

    assert_eq!(
        modal_split_share(&h.stoat.modal_split, ModalKind::FileFinder),
        stoat::picker::DEFAULT_LIST_SHARE,
        "an untouched kind sits at the default"
    );

    h.stoat.modal_split.insert(ModalKind::FileFinder, 6_500);

    assert_eq!(
        modal_split_share(&h.stoat.modal_split, ModalKind::FileFinder),
        6_500,
        "the stored share reads back"
    );
    assert_eq!(
        modal_split_share(&h.stoat.modal_split, ModalKind::CommitPicker),
        stoat::picker::DEFAULT_LIST_SHARE,
        "and its sibling kinds are untouched"
    );
}

/// A modal already sized to its content has nothing to zoom, but it still
/// owns the combo, so the step must not fall through to the panes it hides.
#[test]
fn a_zoomless_modal_swallows_the_step() {
    let mut h = stoat::test_harness::TestHarness::with_size(101, 40);
    let left = h.stoat.active_workspace().panes.focus();
    h.stoat
        .active_workspace_mut()
        .panes
        .split(stoat::pane::Axis::Vertical);
    h.stoat.active_workspace_mut().panes.set_focus(left);
    h.stoat.quit_all_confirm = Some(QuitAllConfirm::new(&[], Path::new("/")));

    assert_eq!(
        h.stoat.handle_window_ipc(zoom(1)),
        UpdateEffect::None,
        "nothing changed, so no redraw is owed"
    );
    assert_eq!(
        h.stoat.active_workspace().panes.pane(left).area.width,
        50,
        "the panes behind the picker kept their shares"
    );
}

/// The buffer shown in the focused editor.
fn focused_buffer(h: &stoat::test_harness::TestHarness) -> BufferId {
    let (editor_id, _) = h.stoat.focused_editor_ids().expect("focused editor");
    h.stoat
        .active_workspace()
        .editors
        .get(editor_id)
        .expect("editor exists")
        .buffer_id
}

#[test]
fn window_ipc_side_buttons_walk_the_jumplist() {
    use stoat::test_harness::TestHarness;
    use stoatty_protocol::window_ipc::MouseButton as IpcMouseButton;

    let mut h = TestHarness::with_size(40, 6);
    let a = h.write_file("a.rs", "aaaa\nbbbb\n");
    let b = h.write_file("b.rs", "xxxx\nyyyy\n");

    h.open_file(&a);
    h.type_keys("l");
    let a_buffer = focused_buffer(&h);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SaveSelection);
    h.open_file(&b);
    let b_buffer = focused_buffer(&h);
    h.type_keys("l");

    let side_event = |kind| {
        WindowIpc::Event(WindowIpcEvent::Mouse {
            window: 0,
            kind,
            col: 0,
            row: 0,
            mods: 0,
        })
    };

    h.stoat
        .handle_window_ipc(side_event(MouseKind::Press(IpcMouseButton::Back)));
    assert_eq!(
        (focused_buffer(&h), h.primary_head_offset()),
        (a_buffer, 1),
        "back re-shows a.rs at the saved offset"
    );

    h.stoat
        .handle_window_ipc(side_event(MouseKind::Press(IpcMouseButton::Forward)));
    assert_eq!(
        (focused_buffer(&h), h.primary_head_offset()),
        (b_buffer, 1),
        "forward returns to where the jump left b.rs"
    );

    h.stoat
        .handle_window_ipc(side_event(MouseKind::Release(IpcMouseButton::Back)));
    assert_eq!(
        (focused_buffer(&h), h.primary_head_offset()),
        (b_buffer, 1),
        "a release moves nothing, so one click walks one entry"
    );
}

/// An open popup keeps an unbound button off the jumplist of the pane behind
/// it.
#[test]
fn a_side_button_rests_under_an_open_popup() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 6);
    let a = h.write_file("a.rs", "a\n");
    let b = h.write_file("b.rs", "b\n");
    h.open_file(&a);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SaveSelection);
    h.open_file(&b);
    let shown = focused_buffer(&h);
    h.stoat.quit_all_confirm = Some(QuitAllConfirm::new(&[], Path::new("/")));

    let effect = h
        .stoat
        .handle_window_ipc(WindowIpc::Event(WindowIpcEvent::Mouse {
            window: 0,
            kind: MouseKind::Press(stoatty_protocol::window_ipc::MouseButton::Back),
            col: 0,
            row: 0,
            mods: 0,
        }));
    assert_eq!((effect, focused_buffer(&h)), (UpdateEffect::None, shown));
}

/// The buttons resolve the keymap before the jumplist, so a mode that
/// binds them speaks for the press. The pinned goto chord is the shipped
/// case, where they walk hunks back as its n arm and forward as its p arm.
#[test]
fn window_ipc_side_buttons_walk_changes_in_a_pinned_goto_chord() {
    use stoat::test_harness::TestHarness;
    use stoatty_protocol::window_ipc::MouseButton as IpcMouseButton;

    let mut h = TestHarness::with_size(40, 20);
    let workdir = PathBuf::from("/repo");
    h.stage_review_scenario(&workdir, &[("a.rs", "a\nb\nc\nd\ne\n", "a\nX\nc\nd\nY\n")]);
    h.stoat.set_diff_warm_auto(true);
    h.open_file(&workdir.join("a.rs"));
    h.settle_diff_jobs();

    h.type_keys("space g g");

    let press = |h: &mut TestHarness, button| {
        h.stoat
            .handle_window_ipc(WindowIpc::Event(WindowIpcEvent::Mouse {
                window: 0,
                kind: MouseKind::Press(button),
                col: 0,
                row: 0,
                mods: 0,
            }));
        h.settle();
        (h.primary_head_offset(), h.stoat.focused_mode().to_string())
    };

    assert_eq!(
        (
            press(&mut h, IpcMouseButton::Back),
            press(&mut h, IpcMouseButton::Back),
            press(&mut h, IpcMouseButton::Forward),
        ),
        (
            (2, "space_goto".to_string()),
            (8, "space_goto".to_string()),
            (2, "space_goto".to_string()),
        ),
        "back walks down to each hunk and forward returns up, with the pin holding throughout"
    );
}

#[test]
fn a_side_button_jump_glides_the_view_back_to_the_entry() {
    use stoat::{editor_state::ScrollGlide, test_harness::TestHarness};
    use stoatty_protocol::window_ipc::MouseButton as IpcMouseButton;

    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..200).map(|i| format!("line {i:03}\n")).collect();
    let path = h.write_file("long.rs", &body);
    h.open_file(&path);

    action_handlers::dispatch(&mut h.stoat, &stoat_action::SaveSelection);

    // Strand the view far down the file, then clear the glide that put it
    // there so the assertions can only see what the jump itself arms.
    cursor_motion::jump_to_offset(&mut h.stoat, body.len());
    let away = {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.viewport_rows = Some(10);
        editor_view::ensure_cursor_in_view(editor, 3);
        editor.scroll_glide = ScrollGlide::None;
        editor.scroll_row
    };
    assert!(away > 20, "precondition: the view left the origin");

    h.stoat
        .handle_window_ipc(WindowIpc::Event(WindowIpcEvent::Mouse {
            window: 0,
            kind: MouseKind::Press(IpcMouseButton::Back),
            col: 0,
            row: 0,
            mods: 0,
        }));

    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    assert_eq!(
        editor.scroll_row, 0,
        "back pulls the view to the recorded entry"
    );
    assert_eq!(
        editor.scroll_glide,
        ScrollGlide::Page,
        "the jump arms the glide that ships the cursor anchor"
    );
    assert_eq!(
        editor.scroll_offset, away as f32,
        "the glide starts where the view was, so the cursor arrives from below"
    );
}

#[test]
fn scroll_anim_tick_eases_offset_then_settles() {
    use stoat::test_harness::TestHarness;

    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..200).map(|i| format!("line {i}\n")).collect();
    let path = h.write_file("glide.rs", &body);
    h.open_file(&path);

    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.viewport_rows = Some(10);
        editor_view::wheel_scroll(editor, true);
    }
    assert!(
        h.stoat.is_animating(),
        "an armed wheel glide makes the editor animate"
    );

    h.stoat.tick_scroll_anim(0.016);
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        assert!(
            editor.scroll_offset > 0.0 && editor.scroll_offset < editor.scroll_row as f32,
            "the tick eases the offset up toward the fixed target"
        );
    }

    for _ in 0..1000 {
        if !h.stoat.is_animating() {
            break;
        }
        h.stoat.tick_scroll_anim(0.016);
    }
    assert!(!h.stoat.is_animating(), "repeated ticks settle to rest");
    assert_eq!(
        app::focused_editor_mut(&mut h.stoat)
            .expect("focused editor")
            .scroll_offset,
        3.0,
        "the offset settles on the wheel target"
    );
}

#[test]
fn wheel_coast_drags_cursor_into_view_no_key_snapback() {
    use stoat::test_harness::TestHarness;

    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..200).map(|i| format!("line {i:03}\n")).collect();
    let path = h.write_file("long.rs", &body);
    h.open_file(&path);

    // The cursor starts at the top. Wheel-flick the view downward and let
    // it settle.
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.viewport_rows = Some(10);
        for _ in 0..4 {
            editor_view::wheel_scroll(editor, true);
        }
    }
    for _ in 0..1000 {
        if !h.stoat.is_animating() {
            break;
        }
        h.stoat.tick_scroll_anim(0.016);
    }

    let (coasted, row) = {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        let snapshot = editor.display_map.snapshot();
        let buffer_snapshot = snapshot.buffer_snapshot();
        let head = editor.selections.newest_anchor().head();
        let offset = buffer_snapshot.resolve_anchor(&head);
        let row = buffer_snapshot.rope().offset_to_point(offset).row;
        (editor.scroll_row, row)
    };
    assert!(coasted > 3, "the wheel coast advanced the view");
    assert!(
        row >= coasted + 3 && row < coasted + 10,
        "the coast dragged the cursor into the scrolloff band \
             (scroll_row {coasted}, cursor_row {row})",
    );

    // A later cursor motion follows normally. The view does not snap back to
    // where the cursor used to be.
    h.type_keys("k");
    let after = app::focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .scroll_row;
    assert!(
        after + 2 >= coasted,
        "the view stays at the coasted position rather than snapping back \
             (coasted {coasted}, after {after})",
    );
}

#[test]
fn wheel_glide_keeps_cursor_planted_then_a_mid_glide_key_clamps_it() {
    use stoat::test_harness::TestHarness;

    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..200).map(|i| format!("line {i:03}\n")).collect();
    let path = h.write_file("long.rs", &body);
    h.open_file(&path);

    let head_row = |h: &mut TestHarness| -> u32 {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        let snapshot = editor.display_map.snapshot();
        let buffer_snapshot = snapshot.buffer_snapshot();
        let head = editor.selections.newest_anchor().head();
        let offset = buffer_snapshot.resolve_anchor(&head);
        buffer_snapshot.rope().offset_to_point(offset).row
    };

    let cursor_before = head_row(&mut h);
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.viewport_rows = Some(10);
        for _ in 0..4 {
            editor_view::wheel_scroll(editor, true);
        }
    }
    // One tick keeps the glide in flight. The selection has not moved.
    h.stoat.tick_scroll_anim(0.016);
    assert!(h.stoat.is_animating(), "the wheel glide is still in flight");
    assert_eq!(
        head_row(&mut h),
        cursor_before,
        "mid-glide the selection stays anchored to its original line"
    );

    // A key pressed mid-glide clamps the cursor into the landing band without
    // snapping the view back up to the stranded cursor.
    let scroll_before = app::focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .scroll_row;
    h.type_keys("k");
    let scroll_after = app::focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .scroll_row;
    assert!(
        scroll_after + 2 >= scroll_before,
        "the mid-glide key does not snap the view backward \
             (before {scroll_before}, after {scroll_after})",
    );
    assert!(
        head_row(&mut h) > cursor_before,
        "the mid-glide key clamped the cursor down into the landing viewport"
    );
}

/// A painted pane of eleven rows over a hundred lines with the cursor on `row`,
/// and the rect of its text.
fn over_a_hundred_lines(row: u32) -> (stoat::test_harness::TestHarness, Rect) {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 12);
    let body: String = (1..=100).map(|i| format!("line {i}\n")).collect();
    let path = h.write_file("long.rs", &body);
    h.open_file(&path);
    h.snapshot();

    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    place_cursor(editor, row, 0);
    editor_view::ensure_cursor_in_view(editor, 3);
    let text = editor.text_rect.expect("a painted text rect");
    (h, text)
}

fn turn_wheel(stoat: &mut Stoat, travel: &[f32]) {
    let editor = app::focused_editor_mut(stoat).expect("focused editor");
    for &lines in travel {
        editor_view::wheel_scroll_by(editor, lines);
    }
}

/// Which of a hundred lines `keys` delete and where they leave the cursor, once
/// the glide has ended. They come right behind the wheel's `travel`, over a
/// cursor on `row`.
fn glided(row: u32, travel: &[f32], keys: &str) -> (Vec<usize>, Point) {
    let (mut h, _) = over_a_hundred_lines(row);
    turn_wheel(&mut h.stoat, travel);
    h.type_keys(keys);
    while h.stoat.tick_scroll_anim(0.016) {}

    let text = h.focused_buffer_text();
    let deleted = (1..=100).filter(|i| !text.lines().any(|line| line == format!("line {i}")));
    (deleted.collect(), focused_cursor_point(&mut h.stoat))
}

/// A wheel glide that ends at the top of the file leaves the cursor on the
/// first lines, where a key typed during the glide put it or where it was. The
/// next keys of the glide find it there too.
#[test]
fn a_wheel_glide_to_the_top_leaves_the_cursor_on_the_first_lines() {
    let up = [-1.0; 10];
    assert_eq!(
        [
            glided(25, &up, "g g"),
            glided(25, &up, "2 g g 4 x d"),
            glided(0, &[1.0, -1.0], ""),
        ],
        [(vec![], 0), (vec![2, 3, 4, 5], 1), (vec![], 0)]
            .map(|(deleted, row)| (deleted, Point::new(row, 0))),
    );
}

#[test]
fn a_wheel_glide_to_the_end_leaves_the_cursor_on_the_last_lines() {
    let down = [1.0; 40];
    assert_eq!(
        [
            glided(60, &down, "g e"),
            glided(60, &down, "g e x d"),
            glided(99, &[-1.0, 1.0], ""),
        ],
        [(vec![], 99), (vec![100], 99), (vec![], 99)]
            .map(|(deleted, row)| (deleted, Point::new(row, 0))),
    );
}

/// The view ends a part of a row below the top and keeps its scroll margin. The
/// wheel owes the cursor one follow into it, which the first key takes, so the
/// next key finds the cursor where that one put it.
#[test]
fn the_keys_of_a_wheel_glide_act_where_the_last_one_put_the_cursor() {
    let near_the_top = [-10.0, 0.2];
    assert_eq!(
        [
            glided(25, &near_the_top, "g g x d"),
            glided(25, &near_the_top, "2 g g 4 x d"),
        ],
        [(vec![1], 0), (vec![2, 3, 4, 5], 1)].map(|(deleted, row)| (deleted, Point::new(row, 0))),
    );
}

/// A press puts the cursor on its line in the scroll margin too. The wheel
/// owes a new follow once it turns again.
#[test]
fn a_press_during_a_wheel_glide_keeps_the_cursor_on_its_line() {
    let pressed = |travel: f32, rows: [u16; 3], after: &[f32]| {
        rows.map(|row| {
            let (mut h, text) = over_a_hundred_lines(50);
            turn_wheel(&mut h.stoat, &[travel]);
            let press = MouseEventKind::Down(MouseButton::Left);
            h.stoat.update(mouse_event(press, text.x, text.y + row));
            turn_wheel(&mut h.stoat, after);
            while h.stoat.tick_scroll_anim(0.016) {}
            focused_cursor_point(&mut h.stoat).row
        })
    };

    assert_eq!(
        [
            pressed(4.0, [0, 1, 2], &[]),
            pressed(-4.0, [8, 9, 10], &[]),
            pressed(4.0, [0, 1, 2], &[1.0]),
        ],
        [[55, 56, 57], [39, 40, 41], [61; 3]],
    );
}

/// A held drag goes on over the lines that the wheel brings in. The pointer's
/// next move puts the end of the selection under it, and the release copies
/// everything from the press on.
#[test]
fn a_drag_during_a_wheel_glide_keeps_its_selection() {
    let (mut h, text) = over_a_hundred_lines(50);
    let left = |kind: fn(MouseButton) -> MouseEventKind, col: u16, row: u16| {
        mouse_event(kind(MouseButton::Left), text.x + col, text.y + row)
    };

    h.stoat.update(left(MouseEventKind::Down, 0, 4));
    h.stoat.update(left(MouseEventKind::Drag, 4, 10));
    turn_wheel(&mut h.stoat, &[1.0]);
    h.stoat.update(left(MouseEventKind::Drag, 4, 10));
    while h.stoat.tick_scroll_anim(0.016) {}
    h.stoat.update(left(MouseEventKind::Up, 4, 10));

    let whole: String = (48..57).map(|i| format!("line {i}\n")).collect();
    assert_eq!(h.fake_clipboard().writes(), [whole + "line"]);
}

/// A press on the minimap takes the view over from the wheel and leaves the
/// cursor, so the next key acts from the cursor's own line.
#[test]
fn a_minimap_press_during_a_wheel_glide_leaves_the_cursor() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_with_minimap_strip(&mut h);

    turn_wheel(&mut h.stoat, &[1.0]);
    let press = MouseEventKind::Down(MouseButton::Left);
    h.stoat.update(mouse_event(press, 74, 5));
    h.type_keys("j");
    assert_eq!(focused_cursor_point(&mut h.stoat), Point::new(1, 0));
}

#[test]
fn wheel_glide_rehomes_the_cursor_when_velocity_drops() {
    use stoat::test_harness::TestHarness;

    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..200).map(|i| format!("line {i:03}\n")).collect();
    let path = h.write_file("long.rs", &body);
    h.open_file(&path);

    let head_row = |h: &mut TestHarness| -> u32 {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        let snapshot = editor.display_map.snapshot();
        let buffer_snapshot = snapshot.buffer_snapshot();
        let head = editor.selections.newest_anchor().head();
        let offset = buffer_snapshot.resolve_anchor(&head);
        buffer_snapshot.rope().offset_to_point(offset).row
    };

    let origin = head_row(&mut h);
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.viewport_rows = Some(10);
        for _ in 0..4 {
            editor_view::wheel_scroll(editor, true);
        }
    }

    // The first tick is fast, so the cursor stays anchored to its origin line.
    h.stoat.tick_scroll_anim(0.016);
    assert!(h.stoat.is_animating(), "the wheel glide is still in flight");
    assert_eq!(
        head_row(&mut h),
        origin,
        "at high velocity the cursor stays anchored to its origin line"
    );

    // As the glide slows below the re-home velocity the cursor lands in the
    // scrolloff band while the glide is still in flight.
    let mut ticks = 0;
    while head_row(&mut h) == origin {
        assert!(ticks < 100, "the cursor re-homes before the glide ends");
        h.stoat.tick_scroll_anim(0.016);
        ticks += 1;
    }
    assert!(
        h.stoat.is_animating(),
        "the re-home beat the settle, so the glide is still gliding"
    );
    let landed = head_row(&mut h);
    let band_top = app::focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .scroll_row;
    assert!(
        landed >= band_top + 3 && landed < band_top + 10,
        "the re-home lands the cursor in the scrolloff band \
             (scroll_row {band_top}, cursor_row {landed})"
    );

    // A further notch drifts the viewport on, so the cursor re-homes a second
    // time mid-glide rather than freezing until the settle.
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor_view::wheel_scroll(editor, true);
    }
    let mut ticks = 0;
    while head_row(&mut h) == landed {
        assert!(
            ticks < 100,
            "the cursor re-homes a second time on the slow crawl"
        );
        h.stoat.tick_scroll_anim(0.016);
        ticks += 1;
    }
    assert!(
        h.stoat.is_animating(),
        "the second re-home also lands mid-glide"
    );
    assert!(
        head_row(&mut h) > landed,
        "the second re-home advanced the cursor further down the band"
    );
}

fn pane_scroll_state(h: &mut stoat::test_harness::TestHarness) -> (u32, f32) {
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    (editor.scroll_row, editor.scroll_offset)
}

#[test]
fn wheel_moves_file_finder_selection_not_the_pane() {
    use stoat::test_harness::TestHarness;
    use stoat_action::OpenFileFinder;

    let mut h = TestHarness::with_size(80, 24);
    let root = PathBuf::from("/finder-wheel");
    for name in ["a.rs", "b.rs", "c.rs"] {
        h.fake_fs().insert_file(root.join(name), b"x\n");
    }
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
    h.settle();
    let before = pane_scroll_state(&mut h);

    h.stoat
        .update(mouse_event(MouseEventKind::ScrollDown, 10, 10));

    assert_eq!(
        h.stoat
            .file_finder
            .as_ref()
            .expect("finder open")
            .active_core_ref()
            .picklist
            .selected,
        1,
        "a wheel notch moves the finder selection down",
    );
    assert_eq!(
        pane_scroll_state(&mut h),
        before,
        "the pane beneath does not scroll",
    );
}

#[test]
fn wheel_moves_palette_command_selection_not_the_pane() {
    use stoat::test_harness::TestHarness;
    use stoat_action::OpenCommandPalette;

    let mut h = TestHarness::with_size(80, 24);
    let path = h.write_file("f.rs", "x\n");
    h.open_file(&path);
    action_handlers::dispatch(&mut h.stoat, &OpenCommandPalette);
    h.settle();
    let before = pane_scroll_state(&mut h);

    h.stoat
        .update(mouse_event(MouseEventKind::ScrollDown, 10, 10));

    assert_eq!(
        h.stoat
            .command_palette
            .as_ref()
            .expect("palette open")
            .selected,
        1,
        "a wheel notch moves the palette command selection down",
    );
    assert_eq!(
        pane_scroll_state(&mut h),
        before,
        "the pane beneath does not scroll"
    );
}

#[test]
fn wheel_moves_palette_arg_picker_selection() {
    use stoat::test_harness::TestHarness;

    let mut h = TestHarness::with_size(80, 24);
    let root = PathBuf::from("/arg-wheel");
    for name in ["a.rs", "b.rs", "c.rs"] {
        h.fake_fs().insert_file(root.join(name), b"x\n");
    }
    h.stoat.active_workspace_mut().git_root = root;
    h.type_text(":o ");
    h.settle();

    h.stoat
        .update(mouse_event(MouseEventKind::ScrollDown, 10, 10));

    let selected = h
        .stoat
        .command_palette
        .as_ref()
        .expect("palette open")
        .arg_picker
        .as_ref()
        .expect("arg picker active")
        .core
        .picklist
        .selected;
    assert_eq!(
        selected, 1,
        "a wheel notch moves the arg picker selection down"
    );
}

/// A Cmd Line that wraps onto a second row lowers the argument list, and a
/// press on the list's second row, four rows under the box's top, selects
/// that row.
#[test]
fn a_press_under_a_wrapped_header_selects_the_row_under_the_pointer() {
    let mut h = stoat::test_harness::TestHarness::default();
    let root = PathBuf::from("/wrap-press");
    for name in ["a.rs", "ab.rs", "abc.rs"] {
        h.fake_fs().insert_file(root.join(name), b"x\n");
    }
    h.stoat.active_workspace_mut().git_root = root;
    h.type_text(&format!(":o a{}", " ".repeat(80)));
    h.settle();
    h.snapshot();

    let layout = palette_arg_layout(&h);
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        layout.list.x + 2,
        layout.inner.y + 4,
    ));

    let palette = h.stoat.command_palette.as_ref().expect("palette open");
    let selected = palette
        .arg_picker
        .as_ref()
        .expect("arg picker active")
        .active_core_ref()
        .picklist
        .selected;
    assert_eq!((palette.header_rows, selected), (2, 1));
}

/// A Cmd Line that wraps onto a second row lowers the command list, and a
/// press on the list's second row, four rows under the box's top, selects
/// that command.
#[test]
fn a_press_under_a_wrapped_query_selects_the_command_under_the_pointer() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.type_text(&format!(":{}q", " ".repeat(50)));
    h.settle();
    h.snapshot();

    let (rows, zoom, header_rows, doc_rows) = palette_sizing(&h);
    let inner = stoat::render::command_palette::palette_filter_layout(
        h.stoat.size(),
        rows,
        zoom,
        header_rows,
        doc_rows,
    )
    .expect("the palette fits the test terminal")
    .inner;
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        inner.x + 2,
        inner.y + 4,
    ));

    let palette = h.stoat.command_palette.as_ref().expect("palette open");
    assert_eq!(
        (palette.command.is_none(), header_rows, palette.selected),
        (true, 2, 1)
    );
}

/// Open a 40-line document, then a file finder over a four-entry workspace,
/// and return the finder's list rect. The document beneath stays focused so
/// callers can assert a swallowed click never disturbs its cursor.
fn open_finder_with_four(h: &mut stoat::test_harness::TestHarness) -> Rect {
    use stoat_action::OpenFileFinder;

    let doc = h.seed_long_file("under.rs", 40);
    h.open_file(&doc);

    let root = PathBuf::from("/click-finder");
    // Each file previews long enough to scroll, so a wheel over the preview
    // has an observable effect whichever entry is selected.
    let long: String = (0..80).map(|i| format!("line {i}\n")).collect();
    for name in ["a.rs", "b.rs", "c.rs", "d.rs"] {
        h.fake_fs().insert_file(root.join(name), long.as_bytes());
    }
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
    h.settle();

    finder_layout(h).list
}

fn finder_selected(h: &stoat::test_harness::TestHarness) -> usize {
    h.stoat
        .file_finder
        .as_ref()
        .expect("finder open")
        .active_core_ref()
        .picklist
        .selected
}

/// The box sizes to the whole candidate list, so narrowing the query must
/// not resize it out from under the user still typing that query.
#[test]
fn the_finder_box_sizes_to_its_base_list_and_holds_while_filtering() {
    use stoat_action::OpenFileFinder;

    let mut h = stoat::test_harness::TestHarness::with_size(140, 60);
    let root = PathBuf::from("/sized-finder");
    for i in 0..50 {
        h.fake_fs()
            .insert_file(root.join(format!("f{i}.rs")), b"fn main() {}");
    }
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
    h.settle();
    h.snapshot();

    let opened = finder_layout(&h).modal;
    assert_eq!(
        opened.height, 54,
        "fifty rows plus four chrome rows outgrow the recommended 32"
    );

    h.type_text("f1");
    h.settle();
    h.snapshot();

    assert!(
        finder_filtered_len(&h) < 50,
        "the filter has to actually narrow the list for the box to be held over anything"
    );
    assert_eq!(
        finder_layout(&h).modal,
        opened,
        "but the box stays exactly where it opened"
    );
}

fn finder_filtered_len(h: &stoat::test_harness::TestHarness) -> usize {
    h.stoat
        .file_finder
        .as_ref()
        .expect("finder open")
        .active_core_ref()
        .picklist
        .filtered
        .len()
}

#[test]
fn click_finder_row_moves_selection_not_the_pane() {
    use crossterm::event::MouseButton;

    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let list = open_finder_with_four(&mut h);
    let before = h.stoat.focused_cursor_pos();

    // The third visible row is two below the list top.
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        list.x + 1,
        list.y + 2,
    ));

    assert_eq!(finder_selected(&h), 2, "clicking the third row selects it");
    assert_eq!(
        h.stoat.focused_cursor_pos(),
        before,
        "the click never reaches the buffer beneath",
    );
}

#[test]
fn click_outside_modal_is_swallowed() {
    use crossterm::event::MouseButton;

    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    open_finder_with_four(&mut h);
    let before = h.stoat.focused_cursor_pos();

    // Row 0 sits above the centered modal.
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 0));

    assert!(
        h.stoat.file_finder.is_some(),
        "an outside click does not dismiss the finder"
    );
    assert_eq!(finder_selected(&h), 0, "the selection is unchanged");
    assert_eq!(
        h.stoat.focused_cursor_pos(),
        before,
        "the buffer is untouched"
    );
}

#[test]
fn click_empty_row_below_last_item_is_swallowed() {
    use crossterm::event::MouseButton;

    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let list = open_finder_with_four(&mut h);

    // Only four items are listed, so the sixth row is empty.
    assert!(list.height > 5, "the list is tall enough for an empty row");
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        list.x + 1,
        list.y + 5,
    ));

    assert_eq!(
        finder_selected(&h),
        0,
        "a click on an empty row moves nothing"
    );
    assert!(
        h.stoat.file_finder.is_some(),
        "and does not dismiss the finder"
    );
}

fn finder_preview_id(h: &stoat::test_harness::TestHarness) -> EditorId {
    h.stoat
        .file_finder
        .as_ref()
        .expect("finder open")
        .active_core_ref()
        .preview
        .editor
}

#[test]
fn wheel_over_finder_preview_scrolls_it_not_the_list() {
    let mut h = stoat::test_harness::TestHarness::with_size(100, 30);
    open_finder_with_four(&mut h);
    action_handlers::sync_file_finder_preview(&mut h.stoat);
    h.settle();

    let preview = finder_layout(&h)
        .preview
        .expect("the preview pane is present at this width");
    let preview_id = finder_preview_id(&h);

    h.stoat.update(mouse_event(
        MouseEventKind::ScrollDown,
        preview.x + preview.width / 2,
        preview.y + preview.height / 2,
    ));

    assert_eq!(
        finder_selected(&h),
        0,
        "a wheel over the preview leaves the list selection put"
    );
    let scroll_row = h
        .stoat
        .active_workspace()
        .editors
        .get(preview_id)
        .expect("preview editor")
        .scroll_row;
    assert!(scroll_row > 0, "the wheel scrolls the preview down");
}

/// A precision wheel over the finder's preview scrolls the preview where the
/// preview covers a global column, since an open modal owns the wheel over the
/// whole window.
#[test]
fn a_precision_wheel_over_a_preview_on_the_global_column_scrolls_it() {
    let mut h = stoat::test_harness::TestHarness::with_size(100, 30);
    pin_a_global_pane(&mut h);
    open_finder_with_four(&mut h);
    action_handlers::sync_file_finder_preview(&mut h.stoat);
    h.settle();
    let preview = finder_layout(&h)
        .preview
        .expect("the preview pane is present at this width");
    let column = h
        .stoat
        .global_column_rect()
        .expect("the main window shows its column");
    let (col, row) = (preview.right() - 2, preview.y + preview.height / 2);

    stoat::event_loop::deliver_window_event(
        &mut h.stoat,
        WindowIpcEvent::Wheel {
            window: MAIN_WINDOW.0,
            col,
            row,
            mods: 0,
            lines: 1.0,
        },
    );

    let scroll_row = h
        .stoat
        .active_workspace()
        .editors
        .get(finder_preview_id(&h))
        .expect("preview editor")
        .scroll_row;
    assert_eq!(
        (col >= column.x, scroll_row),
        (true, 3),
        "a precision wheel over a preview on the column should scroll the preview",
    );
}

#[test]
fn wheel_over_palette_arg_preview_scrolls_it_not_the_list() {
    let mut h = stoat::test_harness::TestHarness::with_size(100, 30);
    let root = PathBuf::from("/arg-preview");
    let long: String = (0..80).map(|i| format!("line {i}\n")).collect();
    h.fake_fs().insert_file(root.join("a.rs"), long.as_bytes());
    for name in ["b.rs", "c.rs"] {
        h.fake_fs().insert_file(root.join(name), b"x\n");
    }
    h.stoat.active_workspace_mut().git_root = root;
    h.type_text(":o ");
    h.settle();

    let preview = palette_arg_layout(&h)
        .preview
        .expect("the arg preview pane is present at this width");
    let preview_id = h
        .stoat
        .command_palette
        .as_ref()
        .expect("palette open")
        .arg_picker
        .as_ref()
        .expect("arg picker active")
        .active_core_ref()
        .preview
        .editor;

    h.stoat.update(mouse_event(
        MouseEventKind::ScrollDown,
        preview.x + preview.width / 2,
        preview.y + preview.height / 2,
    ));

    let selected = h
        .stoat
        .command_palette
        .as_ref()
        .expect("palette open")
        .arg_picker
        .as_ref()
        .expect("arg picker active")
        .active_core_ref()
        .picklist
        .selected;
    assert_eq!(
        selected, 0,
        "a wheel over the preview leaves the arg selection put"
    );
    let scroll_row = h
        .stoat
        .active_workspace()
        .editors
        .get(preview_id)
        .expect("preview editor")
        .scroll_row;
    assert!(scroll_row > 0, "the wheel scrolls the preview down");
}

/// Over an argument list, `C-d` scrolls the preview pane by half its rows.
/// The argument stage shows no doc island, so the doc scroll stays at 0.
#[test]
fn ctrl_d_still_scrolls_the_preview_of_an_argument_list() {
    let mut h = stoat::test_harness::TestHarness::with_size(100, 30);
    let root = PathBuf::from("/arg-preview");
    let long: String = (0..80).map(|i| format!("line {i}\n")).collect();
    h.fake_fs().insert_file(root.join("a.rs"), long.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    h.type_text(":o ");
    h.settle();
    let rows =
        modal_surfaces::modal_preview_rows(&h.stoat).expect("the arg preview pane is present");

    h.type_keys("ctrl-d");

    let palette = h.stoat.command_palette.as_ref().expect("palette open");
    let preview_id = palette
        .arg_picker
        .as_ref()
        .expect("arg picker active")
        .active_core_ref()
        .preview
        .editor;
    let scroll_row = h
        .stoat
        .active_workspace()
        .editors
        .get(preview_id)
        .expect("preview editor")
        .scroll_row;
    assert_eq!(
        (scroll_row, palette.doc_scroll),
        ((rows / 2).max(1) as u32, 0),
    );
}

/// A press on a History row recalls its line, and a press on the recalled row
/// runs it as Enter does.
#[test]
fn a_press_on_a_history_row_recalls_it_and_a_press_on_the_recalled_row_runs_it() {
    let mut h = history_rows_harness();
    let press = |h: &mut stoat::test_harness::TestHarness| {
        h.stoat
            .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 10, 8));
    };
    press(&mut h);
    let _ = h.snapshot();
    let recalled = (
        palette_input(&h),
        h.rendered_text().contains("history 3 / 3"),
    );
    press(&mut h);

    let history = h.stoat.active_workspace().palette_history.entries();
    assert_eq!(
        (
            recalled,
            h.stoat.command_palette.is_none(),
            history.len(),
            history.last().map(String::as_str),
        ),
        (("pwd".to_owned(), true), true, 4, Some("pwd")),
    );
}

/// A press on a later cell row of a wrapped History line recalls that line.
#[test]
fn a_press_on_a_later_cell_row_of_a_wrapped_history_line_recalls_that_line() {
    let mut h = history_rows_harness();
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 10, 7));
    assert_eq!(palette_input(&h), long_history_line());
}

/// A press on pixel History recalls the entry under the pixel row that the
/// palette's pool reports. In cell row 3 of the list, pixel row 62 is in the
/// span of `pwd`, and pixel row 58 in the span of the long line.
#[test]
fn a_history_press_lands_on_the_entry_under_the_pointer_s_pixel() {
    let pressed = |pixel_row: u16| {
        let (mut h, body) = pixel_history_harness();
        let pool = stoat::pool_state::non_pane_pool::PALETTE;
        let kind = MouseKind::Press(IpcMouseButton::Left);
        let grid = (body.x + 10, body.y + 3);
        h.stoat
            .handle_window_ipc(pool_gesture(pool, kind, grid, (90, pixel_row)));
        palette_input(&h)
    };
    assert_eq!(
        [pressed(62), pressed(58)],
        ["pwd".to_owned(), long_history_line()]
    );
}

/// A press on the row above pixel History's list recalls nothing and leaves
/// History open.
#[test]
fn a_press_above_pixel_history_recalls_nothing() {
    let (mut h, body) = pixel_history_harness();
    let press = MouseEventKind::Down(MouseButton::Left);
    h.stoat.update(mouse_event(press, body.x + 10, body.y - 1));
    assert_eq!(
        (
            palette_input(&h),
            h.stoat.active_workspace().palette_history.is_walking()
        ),
        ("cd /beta".to_owned(), true)
    );
}

/// A press on pixel History with no pixel report takes the middle pixel row
/// of its cell. In cell row 3 of the list that is pixel row 63, in the span
/// of `pwd`, where the cell's top pixel row 54 is in the long line's.
#[test]
fn a_history_press_with_no_pixel_report_takes_the_middle_of_its_cell() {
    let (mut h, body) = pixel_history_harness();
    let press = MouseEventKind::Down(MouseButton::Left);
    h.stoat.update(mouse_event(press, body.x + 10, body.y + 3));
    assert_eq!(palette_input(&h), "pwd");
}

/// A wheel notch over History steps it in list order. A notch down goes to the
/// next older line, a notch up goes to the next newer, and no notch leaves
/// History.
#[test]
fn a_wheel_notch_over_history_steps_it_in_list_order() {
    let mut h = history_rows_harness();
    let notch = |h: &mut stoat::test_harness::TestHarness, kind| {
        h.stoat.update(mouse_event(kind, 10, 6));
        palette_input(h)
    };
    let down = notch(&mut h, MouseEventKind::ScrollDown);
    let up = notch(&mut h, MouseEventKind::ScrollUp);
    let held = notch(&mut h, MouseEventKind::ScrollUp);

    assert_eq!(
        (
            down,
            up,
            held,
            h.stoat.active_workspace().palette_history.is_walking()
        ),
        (
            long_history_line(),
            "cd /beta".to_owned(),
            "cd /beta".to_owned(),
            true
        ),
    );
}

/// A harness whose palette shows History after `:` and Up, over the history
/// `pwd`, then [`long_history_line`], then `cd /beta`.
///
/// The header takes one row, so History starts on row 5. `cd /beta` stands on
/// row 5, the long line on rows 6 and 7, and `pwd` on row 8.
fn history_rows_harness() -> stoat::test_harness::TestHarness {
    walked_history(stoat::test_harness::TestHarness::default())
}

/// The harness of [`history_rows_harness`] with History laid out by pixels,
/// on a 9 by 18 px cell at a display scale of 1, and the rect of its list.
///
/// `cd /beta` takes the pixel rows 0 to 21 of the list, the long line 21 to
/// 60 on two lines, and `pwd` 60 to 81.
fn pixel_history_harness() -> (stoat::test_harness::TestHarness, Rect) {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;
    h.stoat.surface.cell_pixels = Some((9, 18));
    h.stoat.surface.display_scale = Some(1.0);
    let h = walked_history(h);
    let palette = h.stoat.command_palette.as_ref().expect("palette open");
    let body = palette
        .history_body
        .expect("History lays its rows out by pixels");
    (h, body)
}

/// `h` with its palette showing History after `:` and Up, over the history
/// `pwd`, then [`long_history_line`], then `cd /beta`.
fn walked_history(mut h: stoat::test_harness::TestHarness) -> stoat::test_harness::TestHarness {
    h.stoat.active_workspace_mut().palette_history =
        stoat::input_history::InputHistory::from_entries(vec![
            "pwd".to_string(),
            long_history_line(),
            "cd /beta".to_string(),
        ]);
    h.type_text(":");
    h.type_keys("up");
    let _ = h.snapshot();
    h
}

/// A History line that wraps onto two rows of the 80-column harness.
fn long_history_line() -> String {
    format!("run {} {}", "x".repeat(30), "y".repeat(50))
}

/// The text of the open palette's input.
fn palette_input(h: &stoat::test_harness::TestHarness) -> String {
    h.stoat
        .command_palette
        .as_ref()
        .expect("palette open")
        .input
        .text(h.stoat.active_workspace())
}

#[test]
fn preview_scroll_resets_on_selection_change() {
    let mut h = stoat::test_harness::TestHarness::with_size(100, 30);
    open_finder_with_four(&mut h);
    action_handlers::sync_file_finder_preview(&mut h.stoat);
    let preview_id = finder_preview_id(&h);

    {
        let editor = h
            .stoat
            .active_workspace_mut()
            .editors
            .get_mut(preview_id)
            .expect("preview editor");
        editor.scroll_offset = 5.0;
        editor.scroll_row = 5;
        editor.scroll_glide = ScrollGlide::Wheel;
    }

    action_handlers::file_finder_move_selection(&mut h.stoat, 1);
    action_handlers::sync_file_finder_preview(&mut h.stoat);

    let editor = h
        .stoat
        .active_workspace()
        .editors
        .get(preview_id)
        .expect("preview editor");
    assert_eq!(
        (editor.scroll_row, editor.scroll_offset, editor.scroll_glide,),
        (0, 0.0, ScrollGlide::None),
        "a new selection resets the preview scroll to the top",
    );
}

#[test]
fn glide_tick_eases_offset_to_target_and_clears_glide() {
    use stoat::test_harness::TestHarness;

    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..200).map(|i| format!("line {i}\n")).collect();
    let path = h.write_file("glide.rs", &body);
    h.open_file(&path);
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.viewport_rows = Some(10);
        editor.scroll_row = 10;
        editor.scroll_offset = 0.0;
        editor.scroll_glide = ScrollGlide::Page;
    }
    assert!(h.stoat.is_animating(), "a page glide animates");

    h.stoat.tick_scroll_anim(0.016);
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        assert!(
            editor.scroll_offset > 0.0 && editor.scroll_offset < 10.0,
            "tick eases the offset toward the target"
        );
        assert_eq!(editor.scroll_row, 10, "scroll_row stays the fixed target");
    }

    for _ in 0..1000 {
        if !h.stoat.is_animating() {
            break;
        }
        h.stoat.tick_scroll_anim(0.016);
    }
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    assert_eq!(
        editor.scroll_glide,
        ScrollGlide::None,
        "the glide clears on settle"
    );
    assert_eq!(
        editor.scroll_offset, 10.0,
        "the offset settles on the target"
    );
}

/// A wheel rest between two rows is a target like any other, so the glide
/// eases onto it and stops rather than rounding to the row grid.
#[test]
fn glide_tick_settles_on_a_fractional_target() {
    use stoat::test_harness::TestHarness;

    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..200).map(|i| format!("line {i}\n")).collect();
    let path = h.write_file("glide.rs", &body);
    h.open_file(&path);
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.viewport_rows = Some(10);
        editor.scroll_row = 10;
        editor.scroll_frac = 0.5;
        editor.scroll_offset = 0.0;
        editor.scroll_glide = ScrollGlide::Wheel;
    }

    for _ in 0..1000 {
        if !h.stoat.is_animating() {
            break;
        }
        h.stoat.tick_scroll_anim(0.016);
    }

    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    assert_eq!(
        (editor.scroll_offset, editor.scroll_glide),
        (10.5, ScrollGlide::None),
        "the offset rests half a row down and the glide is over",
    );
    assert!(!h.stoat.is_animating(), "so nothing asks for another tick");
}

#[test]
fn glide_tick_snaps_a_gap_wider_than_three_viewports() {
    use stoat::test_harness::TestHarness;

    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..500).map(|i| format!("line {i}\n")).collect();
    let path = h.write_file("glide.rs", &body);
    h.open_file(&path);
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.viewport_rows = Some(10);
        editor.scroll_row = 100;
        editor.scroll_offset = 0.0;
        editor.scroll_glide = ScrollGlide::Page;
    }

    h.stoat.tick_scroll_anim(0.016);

    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    assert_eq!(
        editor.scroll_offset, 100.0,
        "a gap wider than three viewports snaps straight to the target"
    );
    assert_eq!(
        editor.scroll_glide,
        ScrollGlide::None,
        "and clears the glide"
    );
}

#[test]
fn cold_build_shard_merges_into_the_workspace_graph() {
    let (mut stoat, _) = stoat_rooted("/repo");

    let workspace = stoat.active_workspace;
    let shard = codegraph::FileShard {
        content_hash: [0u8; 32],
        symbols: vec![codegraph::Symbol {
            key: codegraph::SymbolKey([1u8; 16]),
            file: codegraph::FileId(0),
            name: "foo".to_string(),
            kind: stoat_language::SymbolKind::Function,
            container: vec![],
            def_range: 0..11,
            name_range: 3..6,
            body_hash: [0u8; 32],
        }],
        edges: vec![],
    };
    stoat
        .index_update_tx
        .send(IndexUpdate::Shard {
            workspace,
            rel_path: "a.rs".to_string(),
            shard,
        })
        .unwrap();

    stoat.drain_index_updates();

    let ws = stoat.active_workspace();
    assert_eq!(ws.index_generation, 1);
    assert_eq!(
        ws.code_graph.symbol_at(codegraph::FileId(0), 5),
        Some(codegraph::SymbolKey([1u8; 16]))
    );
}

#[test]
fn non_repo_root_skips_the_index_build() {
    use stoat::host::{FakeFs, FakeGit};

    let (mut stoat, scheduler) = stoat_rooted("/scratch");

    let fs = Arc::new(FakeFs::new());
    fs.insert_file("/scratch/a.rs", "fn foo() {}\n");
    stoat.set_fs_host(fs);
    stoat.set_git_host(Arc::new(FakeGit::new()));

    stoat.start_index_build();
    scheduler.run_until_parked();
    stoat.drain_index_updates();

    let ws = stoat.active_workspace();
    assert_eq!(
        ws.index_generation, 0,
        "a non-repo root builds no index shards",
    );
    assert_eq!(
        ws.code_graph
            .symbol_at(stoat::code_index::build::file_id("a.rs"), 5),
        None,
        "no symbol is indexed when the workspace root is not a repo",
    );
}

#[test]
fn index_build_watches_the_repo_root_off_the_render_thread() {
    draw_type_at_full_cell();
    use stoat::host::{FakeFs, FakeFsWatcher, FakeGit};

    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let mut stoat = Stoat::new(
        scheduler.executor(),
        Settings::default(),
        PathBuf::from("/repo"),
    );

    let fs = Arc::new(FakeFs::new());
    fs.insert_file("/repo/src/a.rs", "fn foo() {}\n");
    stoat.set_fs_host(fs);
    let git = FakeGit::new();
    git.add_repo("/repo");
    stoat.set_git_host(Arc::new(git));
    let watcher = Arc::new(FakeFsWatcher::new());
    stoat.set_fs_watch_host(watcher.clone());

    let git_root = stoat.active_workspace().git_root.clone();
    stoat.start_index_build();
    scheduler.run_until_parked();

    assert!(
        watcher.is_watching(&git_root),
        "the repo root is watched once the blocking registration runs"
    );
}

#[test]
fn a_persistence_disabled_index_build_still_watches_the_repo_root() {
    use stoat::host::{FakeFs, FakeFsWatcher, FakeGit};

    let (mut stoat, scheduler) = stoat_rooted("/repo");

    let fs = Arc::new(FakeFs::new());
    fs.insert_file("/repo/src/a.rs", "fn foo() {}\n");
    stoat.set_fs_host(fs);
    let git = FakeGit::new();
    git.add_repo("/repo");
    stoat.set_git_host(Arc::new(git));
    let watcher = Arc::new(FakeFsWatcher::new());
    stoat.set_fs_watch_host(watcher.clone());

    let git_root = stoat.active_workspace().git_root.clone();
    stoat.start_index_build();
    scheduler.run_until_parked();

    assert!(
        watcher.is_watching(&git_root),
        "the watch reads no state, so disabled persistence keeps it"
    );
}

#[test]
fn a_root_below_the_repository_watches_the_whole_working_tree() {
    use stoat::host::{FakeFs, FakeFsWatcher, FakeGit};

    let (mut stoat, scheduler) = stoat_rooted("/repo/sub");

    let fs = Arc::new(FakeFs::new());
    fs.insert_file("/repo/sub/a.rs", "");
    fs.insert_file("/repo/other/b.rs", "");
    stoat.set_fs_host(fs);
    let git = FakeGit::new();
    git.add_repo("/repo");
    stoat.set_git_host(Arc::new(git));
    let watcher = Arc::new(FakeFsWatcher::new());
    stoat.set_fs_watch_host(watcher.clone());

    stoat.start_index_build();
    scheduler.run_until_parked();

    assert_eq!(
        (
            ["/repo", "/repo/other", "/repo/sub"].map(|dir| watcher.is_watching(Path::new(dir))),
            stoat.active_workspace().repo_root.clone(),
        ),
        ([true; 3], Some(PathBuf::from("/repo"))),
    );
}

/// A linked worktree has a file for its `.git`, and a root below a symlinked
/// repository has none beside it, so git answers where its files lie. A
/// directory keeps the root's own spelling, which its events carry.
#[test]
fn the_watch_follows_git_out_of_the_working_tree() {
    use stoat::host::{FakeFs, FakeFsWatcher, FakeGit};

    let watched = |file: &str| {
        let (mut stoat, scheduler) = stoat_rooted("/side");
        let fs = Arc::new(FakeFs::new());
        fs.insert_file(file, "");
        stoat.set_fs_host(fs);
        let git = FakeGit::new();
        git.add_repo("/side")
            .git_dirs("/main/.git/worktrees/side", "/main/.git");
        stoat.set_git_host(Arc::new(git));
        let watcher = Arc::new(FakeFsWatcher::new());
        stoat.set_fs_watch_host(watcher.clone());

        stoat.watch_active_root();
        scheduler.run_until_parked();
        watcher.watched_paths()
    };

    let linked = [
        "/main/.git",
        "/main/.git/refs",
        "/main/.git/worktrees/side",
        "/side",
    ]
    .map(PathBuf::from)
    .to_vec();
    let plain = ["/side", "/side/.git", "/side/.git/refs"]
        .map(PathBuf::from)
        .to_vec();
    assert_eq!(
        ["/side/.git", "/side/a.rs", "/side/.git/HEAD"].map(watched),
        [linked.clone(), linked, plain],
    );
}

#[test]
fn a_repository_made_under_the_root_binds_git_after_the_retry() {
    let mut h = stoat::test_harness::TestHarness::default();
    let git = |h: &stoat::test_harness::TestHarness| {
        StoatKeymapState::from_stoat(&h.stoat).get("git").cloned()
    };
    let root = h.stoat.active_workspace().git_root.clone();
    h.fake_git().add_repo(root);

    h.type_keys("escape");
    let at_once = git(&h);

    h.advance_clock(REPO_RETRY);
    h.type_keys("escape");
    assert_eq!(
        [at_once, git(&h)],
        [false, true].map(|on| Some(StateValue::Bool(on))),
        "the harness looked before the repository existed, and a key after the retry finds it",
    );
}

#[test]
fn batched_reindex_drain_cross_links_like_sequential() {
    let file_a = codegraph::FileId(1);
    let file_b = codegraph::FileId(2);
    let caller = codegraph::SymbolKey([1u8; 16]);
    let callee = codegraph::SymbolKey([2u8; 16]);

    let callees_after = |drain_between: bool| -> Vec<codegraph::SymbolKey> {
        let (mut stoat, _) = stoat_rooted("/repo");
        let workspace = stoat.active_workspace;

        let symbol = |key, file, name: &str| codegraph::Symbol {
            key,
            file,
            name: name.to_string(),
            kind: stoat_language::SymbolKind::Function,
            container: vec![],
            def_range: 0..10,
            name_range: 3..6,
            body_hash: [0u8; 32],
        };
        let reindex = |file, rel_path: &str, symbols, edges| IndexUpdate::Reindex {
            workspace,
            file,
            rel_path: rel_path.to_string(),
            shard: codegraph::FileShard {
                content_hash: [0u8; 32],
                symbols,
                edges,
            },
            persist: false,
            extraction: None,
        };

        stoat
            .index_update_tx
            .send(reindex(
                file_a,
                "a.rs",
                vec![symbol(caller, file_a, "caller")],
                vec![codegraph::Edge {
                    from: caller,
                    to: codegraph::Target::Unresolved {
                        name: "callee".to_string(),
                        kind: stoat_language::RefKind::Call,
                    },
                    kind: codegraph::EdgeKind::Calls,
                    site_range: 0..6,
                    confidence: codegraph::Confidence::NameMatch,
                }],
            ))
            .unwrap();
        if drain_between {
            stoat.drain_index_updates();
        }
        stoat
            .index_update_tx
            .send(reindex(
                file_b,
                "b.rs",
                vec![symbol(callee, file_b, "callee")],
                vec![],
            ))
            .unwrap();
        stoat.drain_index_updates();

        stoat.active_workspace().code_graph.step(
            caller,
            codegraph::EdgeKind::Calls,
            codegraph::Dir::Down,
        )
    };

    assert_eq!(
        callees_after(false),
        vec![callee],
        "one batched drain resolves file A's call to file B's definition",
    );
    assert_eq!(
        callees_after(true),
        callees_after(false),
        "batching two reindexes into one drain matches draining them one at a time",
    );
}

#[test]
fn a_capped_drain_leaves_the_remainder_for_the_next_tick() {
    let (mut stoat, _) = stoat_rooted("/repo");
    let workspace = stoat.active_workspace;

    let total = INDEX_DRAIN_CAP + 1;
    for i in 0..total {
        stoat
            .index_update_tx
            .send(IndexUpdate::Shard {
                workspace,
                rel_path: format!("f{i}.rs"),
                shard: codegraph::FileShard {
                    content_hash: [0u8; 32],
                    symbols: vec![],
                    edges: vec![],
                },
            })
            .unwrap();
    }

    stoat.drain_index_updates();
    assert_eq!(
        stoat.active_workspace().index_generation,
        INDEX_DRAIN_CAP as u64,
        "the drain caps its work and leaves the remainder queued",
    );

    stoat.drain_index_updates();
    assert_eq!(
        stoat.active_workspace().index_generation,
        total as u64,
        "the next drain completes the queued remainder",
    );
}

#[test]
fn reindex_replaces_a_files_symbols_in_the_graph() {
    let (mut stoat, _) = stoat_rooted("/repo");
    let workspace = stoat.active_workspace;
    let file = codegraph::FileId(7);

    let symbol = |key: u8, name: &str| codegraph::Symbol {
        key: codegraph::SymbolKey([key; 16]),
        file,
        name: name.to_string(),
        kind: stoat_language::SymbolKind::Function,
        container: vec![],
        def_range: 0..11,
        name_range: 3..6,
        body_hash: [0u8; 32],
    };

    stoat
        .index_update_tx
        .send(IndexUpdate::Shard {
            workspace,
            rel_path: "a.rs".to_string(),
            shard: codegraph::FileShard {
                content_hash: [0u8; 32],
                symbols: vec![symbol(1, "foo")],
                edges: vec![],
            },
        })
        .unwrap();
    stoat.drain_index_updates();
    assert_eq!(
        stoat.active_workspace().code_graph.symbol_at(file, 5),
        Some(codegraph::SymbolKey([1u8; 16]))
    );

    stoat
        .index_update_tx
        .send(IndexUpdate::Reindex {
            workspace,
            file,
            rel_path: "a.rs".to_string(),
            shard: codegraph::FileShard {
                content_hash: [9u8; 32],
                symbols: vec![symbol(2, "bar")],
                edges: vec![],
            },
            persist: false,
            extraction: None,
        })
        .unwrap();
    stoat.drain_index_updates();

    let ws = stoat.active_workspace();
    assert_eq!(
        ws.code_graph.symbol_at(file, 5),
        Some(codegraph::SymbolKey([2u8; 16])),
        "reindex evicts the old symbol and inserts the new one"
    );
    assert_eq!(ws.index_generation, 2);
}

#[test]
fn external_change_reindexes_and_remove_evicts() {
    use stoat::host::{FakeFs, FakeFsWatcher, FsEventKind};

    let (mut stoat, scheduler) = stoat_rooted("/repo");

    let fs = Arc::new(FakeFs::new());
    fs.insert_file("/repo/src/a.rs", "fn foo() {}\n");
    stoat.set_fs_host(fs.clone());
    let watcher = Arc::new(FakeFsWatcher::new());
    stoat.set_fs_watch_host(watcher.clone());

    let path = PathBuf::from("/repo/src/a.rs");
    let file = stoat::code_index::build::file_id("src/a.rs");

    let drive = |stoat: &mut Stoat, kind: FsEventKind| {
        watcher.inject(&path, kind);
        debounce::drain_fs_watch_events(stoat);
        scheduler.advance_clock(FS_WATCH_DEBOUNCE);
        debounce::drain_pending_index_edits(stoat);
        scheduler.run_until_parked();
        stoat.drain_index_updates();
    };

    drive(&mut stoat, FsEventKind::Modified);
    assert!(
        stoat
            .active_workspace()
            .code_graph
            .symbol_at(file, 4)
            .is_some(),
        "an external modify indexes the file",
    );

    fs.remove_file(&path).unwrap();
    drive(&mut stoat, FsEventKind::Removed);
    assert_eq!(
        stoat.active_workspace().code_graph.symbol_at(file, 4),
        None,
        "an external remove evicts the file",
    );
}

/// A directory created after startup has no watch of its own, which leaves
/// files written into it untracked for the rest of the session. Its create
/// event is the only notice the editor gets.
#[test]
fn a_directory_created_after_startup_gets_its_own_watch() {
    use stoat::host::{FakeFs, FakeFsWatcher, FsEventKind};

    let (mut stoat, _) = stoat_rooted("/repo");

    let fs = Arc::new(FakeFs::new());
    fs.insert_file("/repo/src/a.rs", "fn a() {}\n");
    stoat.set_fs_host(fs.clone());
    let watcher = Arc::new(FakeFsWatcher::new());
    stoat.set_fs_watch_host(watcher.clone());

    let fresh = PathBuf::from("/repo/src/fresh");
    fs.insert_dir(&fresh);
    watcher.inject(&fresh, FsEventKind::Created);
    debounce::drain_fs_watch_events(&mut stoat);
    assert!(
        watcher.is_watching(&fresh),
        "the new directory is watched from its create event",
    );

    let file = PathBuf::from("/repo/src/a.rs");
    watcher.inject(&file, FsEventKind::Created);
    debounce::drain_fs_watch_events(&mut stoat);
    assert!(
        !watcher.is_watching(&file),
        "a created file needs no watch of its own, its directory has one",
    );
}

/// One external change reads the file once. Deciding whether the change is
/// stale means reading it, and extracting means reading it, so a gate
/// standing outside the job read every changed file twice. A checkout or a
/// formatter run pays that per file.
///
/// The gate moving into the job is also what takes the read off the run
/// loop, but the test scheduler runs blocking work inline, so the count is
/// what is observable here rather than which thread it happened on.
#[test]
fn an_external_change_reads_the_file_once() {
    use stoat::host::{FakeFs, FakeFsWatcher, FsEventKind};

    let (mut stoat, scheduler) = stoat_rooted("/repo");

    let fs = Arc::new(FakeFs::new());
    fs.insert_file("/repo/src/a.rs", "fn foo() {}\n");
    stoat.set_fs_host(fs.clone());
    let watcher = Arc::new(FakeFsWatcher::new());
    stoat.set_fs_watch_host(watcher.clone());

    let path = PathBuf::from("/repo/src/a.rs");
    let reads = || {
        fs.ops()
            .iter()
            .filter(|op| matches!(op, stoat::host::FakeFsOp::Read { path: p } if *p == path))
            .count()
    };
    let drive = |stoat: &mut Stoat| {
        watcher.inject(&path, FsEventKind::Modified);
        debounce::drain_fs_watch_events(stoat);
        scheduler.advance_clock(FS_WATCH_DEBOUNCE);
        debounce::drain_pending_index_edits(stoat);
        scheduler.run_until_parked();
        stoat.drain_index_updates();
    };

    // Index it once, so the rounds below have a recorded hash to differ
    // from and to match.
    drive(&mut stoat);
    let file = stoat::code_index::build::file_id("src/a.rs");
    assert!(
        stoat
            .active_workspace()
            .code_graph
            .content_hash(file)
            .is_some(),
        "the first round indexed the file",
    );

    let before = reads();
    fs.insert_file("/repo/src/a.rs", "fn foo() {}\nfn bar() {}\n");
    drive(&mut stoat);
    assert_eq!(
        reads(),
        before + 1,
        "a changed file is fingerprinted and extracted from one read",
    );
    assert!(
        stoat
            .active_workspace()
            .code_graph
            .symbol_at(file, 17)
            .is_some(),
        "and the change reached the graph, so the single read did both jobs",
    );

    // An event for a file nothing touched, which is what the watch echo of
    // the editor's own save looks like.
    let before = reads();
    let generation = stoat.active_workspace().index_generation;
    drive(&mut stoat);
    assert_eq!(
        reads(),
        before + 1,
        "an unchanged file is read once to find that out",
    );
    assert_eq!(
        stoat.active_workspace().index_generation,
        generation,
        "and the matching fingerprint stops it before it reindexes",
    );
}

/// One window covers a burst. A checkout naming thousands of files must not
/// allocate a timer for each, so the second path here joins the window the
/// first opened rather than starting its own.
///
/// The clock is what shows it. Both paths drain one window after the burst
/// started, a point at which a timer per path leaves the later path's own
/// window still open.
#[test]
fn a_burst_of_external_changes_shares_one_debounce_window() {
    use stoat::host::{FakeFs, FakeFsWatcher, FsEventKind};

    let (mut stoat, scheduler) = stoat_rooted("/repo");

    let fs = Arc::new(FakeFs::new());
    fs.insert_file("/repo/src/a.rs", "fn foo() {}\n");
    fs.insert_file("/repo/src/b.rs", "fn bar() {}\n");
    stoat.set_fs_host(fs);
    let watcher = Arc::new(FakeFsWatcher::new());
    stoat.set_fs_watch_host(watcher.clone());

    let (a, b) = (
        PathBuf::from("/repo/src/a.rs"),
        PathBuf::from("/repo/src/b.rs"),
    );

    watcher.inject(&a, FsEventKind::Modified);
    debounce::drain_fs_watch_events(&mut stoat);

    // Most of the window elapses, then the second path arrives inside it.
    scheduler.advance_clock(FS_WATCH_DEBOUNCE / 2);
    watcher.inject(&b, FsEventKind::Modified);
    debounce::drain_fs_watch_events(&mut stoat);
    assert_eq!(
        stoat.index_pending_external_edits.len(),
        2,
        "both paths wait on the same window",
    );

    scheduler.advance_clock(FS_WATCH_DEBOUNCE);
    assert!(
        debounce::drain_pending_index_edits(&mut stoat),
        "the window the first path opened closed and carried both",
    );
    assert!(
        stoat.index_pending_external_edits.is_empty(),
        "one drain took the whole burst",
    );

    scheduler.run_until_parked();
    stoat.drain_index_updates();
    let graph = &stoat.active_workspace().code_graph;
    assert!(
        graph
            .content_hash(stoat::code_index::build::file_id("src/a.rs"))
            .is_some()
            && graph
                .content_hash(stoat::code_index::build::file_id("src/b.rs"))
                .is_some(),
        "both files of the burst reached the graph",
    );
}

#[test]
fn editing_a_buffer_live_reindexes_a_new_calls_edge() {
    use stoat::host::FakeFs;

    let (mut stoat, scheduler) = stoat_rooted("/repo");
    let fs = Arc::new(FakeFs::new());
    fs.insert_file("/repo/src/a.rs", "fn caller() {}\nfn callee() {}\n");
    stoat.set_fs_host(fs);

    let pane = stoat.active_workspace().panes.focus();
    let buffer_id = stoat::buffer_lifecycle::open_file_in_pane(
        &mut stoat,
        pane,
        Path::new("/repo/src/a.rs"),
        OpenOrigin::Named,
    )
    .expect("open the buffer");

    // A parse arms the index debounce rather than extracting, so the
    // extract lands on a later pass once the buffer has gone quiet. The
    // first two drives spawn the parse and poll its output in, since it is
    // the poll that arms the debounce and the clock has to advance after
    // the window opens rather than before.
    let drive = |stoat: &mut Stoat| {
        stoat.drive_parse_jobs();
        scheduler.run_until_parked();
        stoat.drive_parse_jobs();
        scheduler.run_until_parked();
        scheduler.advance_clock(INDEX_EDIT_DEBOUNCE);
        scheduler.run_until_parked();
        stoat.drive_parse_jobs();
        scheduler.run_until_parked();
        stoat.drain_index_updates();
    };

    drive(&mut stoat);
    let file = stoat::code_index::build::file_id("src/a.rs");
    let caller = stoat
        .active_workspace()
        .code_graph
        .symbol_at(file, 5)
        .expect("caller indexed");
    assert!(
        stoat
            .active_workspace()
            .code_graph
            .step(caller, codegraph::EdgeKind::Calls, codegraph::Dir::Down)
            .is_empty(),
        "caller has no callee edge before the edit",
    );

    {
        let ws = stoat.active_workspace();
        let buffer = ws.buffers.get(buffer_id).expect("buffer");
        buffer.write().expect("poisoned").edit(13..13, "callee();");
    }

    drive(&mut stoat);
    let ws = stoat.active_workspace();
    let caller = ws.code_graph.symbol_at(file, 5).expect("caller reindexed");
    let callee = ws.code_graph.symbol_at(file, 27).expect("callee reindexed");
    assert_eq!(
        ws.code_graph
            .step(caller, codegraph::EdgeKind::Calls, codegraph::Dir::Down),
        vec![callee],
        "the edit's new call appears as a Calls edge in the graph",
    );
    let version = ws
        .buffers
        .get(buffer_id)
        .expect("buffer")
        .read()
        .expect("poisoned")
        .version();
    assert_eq!(
        ws.index_extraction_version(buffer_id),
        Some(version),
        "the drain keeps the extraction that the next settle starts from",
    );
}

/// A save is the moment the file on disk matches the buffer, so it is the
/// save's reindex that writes the shard a later open warm-loads. An edit's
/// reindex must not write one, since the disk still disagrees with the
/// buffer it extracted from.
///
/// Read off the update channel rather than off the index directory. The
/// drain resolves that directory through the XDG state dir, and a test
/// whose result turns on the environment resolving one is not repeatable.
#[test]
fn a_save_reindexes_with_persist_where_an_edit_does_not() {
    draw_type_at_full_cell();
    use stoat::host::FakeFs;
    use stoat_action::SaveBuffer;

    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let mut stoat = Stoat::new(
        scheduler.executor(),
        Settings::default(),
        PathBuf::from("/repo"),
    );
    let fs = Arc::new(FakeFs::new());
    fs.insert_file("/repo/src/a.rs", "fn caller() {}\n");
    stoat.set_fs_host(fs);

    let pane = stoat.active_workspace().panes.focus();
    let buffer_id = stoat::buffer_lifecycle::open_file_in_pane(
        &mut stoat,
        pane,
        Path::new("/repo/src/a.rs"),
        OpenOrigin::Named,
    )
    .expect("open the buffer");

    // Nothing drains here, so the updates queue up and each phase reads the
    // ones it produced. A drain resolves the index directory, which is the
    // environment dependency this test exists without.
    let persists = |stoat: &mut Stoat| {
        let mut seen = Vec::new();
        while let Ok(update) = stoat.index_update_rx.try_recv() {
            if let IndexUpdate::Reindex { persist, .. } = update {
                seen.push(persist);
            }
        }
        seen
    };
    let settle = |stoat: &mut Stoat| {
        stoat.drive_parse_jobs();
        scheduler.run_until_parked();
        stoat.drive_parse_jobs();
        scheduler.run_until_parked();
        scheduler.advance_clock(INDEX_EDIT_DEBOUNCE);
        scheduler.run_until_parked();
        stoat.drive_parse_jobs();
        scheduler.run_until_parked();
    };

    {
        let ws = stoat.active_workspace();
        let buffer = ws.buffers.get(buffer_id).expect("buffer");
        buffer
            .write()
            .expect("poisoned")
            .edit(14..14, "\nfn one() {}");
    }
    settle(&mut stoat);
    assert_eq!(
        persists(&mut stoat),
        [false],
        "the edit's reindex updates the graph and writes nothing"
    );

    assert_eq!(
        action_handlers::dispatch(&mut stoat, &SaveBuffer),
        UpdateEffect::Redraw,
        "the save reached a handler rather than falling through"
    );
    scheduler.run_until_parked();
    // The write streams off the run loop, so the reindex it drives waits on
    // the pump that lands it.
    stoat.drive_pumps();
    // A refused or failed write returns before the enqueue, so a reindex
    // arriving at all is what says the bytes reached disk first.
    assert_eq!(
        persists(&mut stoat),
        [true],
        "the save's reindex carries the shard and manifest entry to disk"
    );
}

#[test]
fn two_parses_inside_the_debounce_window_extract_once() {
    use stoat::host::FakeFs;

    let (mut stoat, scheduler) = stoat_rooted("/repo");
    let fs = Arc::new(FakeFs::new());
    fs.insert_file("/repo/src/a.rs", "fn caller() {}\n");
    stoat.set_fs_host(fs);

    let pane = stoat.active_workspace().panes.focus();
    let buffer_id = stoat::buffer_lifecycle::open_file_in_pane(
        &mut stoat,
        pane,
        Path::new("/repo/src/a.rs"),
        OpenOrigin::Named,
    )
    .expect("open the buffer");

    let parse = |stoat: &mut Stoat| {
        stoat.drive_parse_jobs();
        scheduler.run_until_parked();
    };
    let settle = |stoat: &mut Stoat| {
        scheduler.advance_clock(INDEX_EDIT_DEBOUNCE);
        scheduler.run_until_parked();
        stoat.drive_parse_jobs();
        scheduler.run_until_parked();
        stoat.drain_index_updates();
    };
    let edit = |stoat: &mut Stoat, text: &str| {
        let ws = stoat.active_workspace();
        let buffer = ws.buffers.get(buffer_id).expect("buffer");
        buffer.write().expect("poisoned").edit(14..14, text);
    };

    parse(&mut stoat);
    settle(&mut stoat);
    let before = stoat.active_workspace().index_generation;

    edit(&mut stoat, "\nfn one() {}");
    parse(&mut stoat);
    edit(&mut stoat, "\nfn two() {}");
    parse(&mut stoat);

    assert_eq!(
        stoat.active_workspace().index_generation,
        before,
        "neither parse extracts while the buffer is still being typed in",
    );

    settle(&mut stoat);
    assert_eq!(
        stoat.active_workspace().index_generation,
        before + 1,
        "the two parses collapse into a single extract",
    );

    let file = stoat::code_index::build::file_id("src/a.rs");
    let ws = stoat.active_workspace();
    assert!(
        ws.code_graph.symbol_at(file, 19).is_some() && ws.code_graph.symbol_at(file, 31).is_some(),
        "the one extract sees both edits, having read the rope when it fired",
    );
}

#[test]
fn agent_output_feeds_emulator() {
    draw_type_at_full_cell();
    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let mut stoat = Stoat::new(scheduler.executor(), Settings::default(), PathBuf::new());

    let (term, _) = fake_term_session(24, 80);
    let agent_id = stoat.active_workspace_mut().terms.insert(term);
    // Show the agent in the focused pane so its output marks the frame dirty.
    let pane = stoat.active_workspace().panes.focus();
    stoat.active_workspace_mut().panes.pane_mut(pane).view = View::Agent(agent_id);

    let effect = stoat.handle_pty_notification(PtyNotification::TermOutput {
        workspace: stoat.active_workspace,
        agent_id,
        data: b"hello".to_vec(),
    });

    assert_eq!(
        effect,
        UpdateEffect::None,
        "a visible agent paces its repaint to the frame tick",
    );
    assert!(stoat.pty_dirty, "the output marked the frame dirty");
    let term = &stoat.active_workspace().terms[agent_id].term;
    let row: String = term.row(0).iter().map(|cell| cell.ch).collect();
    assert!(row.starts_with("hello"), "row: {row:?}");
}

/// The tab bar names a terminal in a parked tab by its title, so a retitle
/// repaints with no surface showing the terminal's cells.
#[test]
fn a_retitle_on_a_hidden_terminal_marks_the_frame_dirty() {
    draw_type_at_full_cell();
    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let mut stoat = Stoat::new(scheduler.executor(), Settings::default(), PathBuf::new());
    let (term, _) = fake_term_session(24, 80);
    let agent_id = stoat.active_workspace_mut().terms.insert(term);
    let output = |stoat: &mut Stoat, data: &[u8]| {
        stoat.handle_pty_notification(PtyNotification::TermOutput {
            workspace: stoat.active_workspace,
            agent_id,
            data: data.to_vec(),
        });
        std::mem::take(&mut stoat.pty_dirty)
    };

    assert_eq!(
        [
            output(&mut stoat, b"plain"),
            output(&mut stoat, b"\x1b]0;build\x07"),
        ],
        [false, true],
        "plain output on a hidden terminal waits, and a retitle repaints",
    );
}

/// Every open window paints each frame, so output of a terminal that another
/// window's layout shows marks the frame dirty.
#[test]
fn output_of_a_terminal_in_another_windows_layout_marks_the_frame_dirty() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (agent_id, _) = park_a_terminal_in_the_w2_layout(&mut h, false);

    let effect = h
        .stoat
        .handle_pty_notification(PtyNotification::TermOutput {
            workspace: h.stoat.active_workspace,
            agent_id,
            data: b"hello".to_vec(),
        });

    assert_eq!(
        (effect, h.stoat.pty_dirty),
        (UpdateEffect::None, true),
        "output that another window shows should mark the frame dirty",
    );
}

/// The main window paints only the active tab's tree, so a run in a parked
/// tab stays hidden while one in a window layout is on screen.
#[test]
fn a_run_in_a_window_layout_counts_as_visible_and_one_in_a_parked_tab_does_not() {
    let mut h = stoat::test_harness::TestHarness::default();
    let executor = h.stoat.executor.clone();
    let parked_run = h.open_run();
    h.stoat.active_workspace_mut().new_tab(&executor);
    h.stoat
        .active_workspace_mut()
        .seat_layout(LayoutSlot::Window("w2".into()), &executor);
    let window_run = h.open_run();
    h.stoat
        .active_workspace_mut()
        .seat_layout(LayoutSlot::Main, &executor);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        [
            Stoat::run_visible(ws, window_run),
            Stoat::run_visible(ws, parked_run),
        ],
        [true, false],
        "a window layout's run should be visible and a parked tab's should not",
    );
}

/// Fills the pty channel the way the reader thread does, from a thread and
/// against a visible pane.
///
/// The answer resolves at the end of the flood, which bounds a test's wait in
/// turns of the run loop. A machine that runs the loop slowly takes the flood
/// slowly too, where a wall-clock deadline would fail a loop that is only late.
/// An arm that the flood starves runs only after the end.
///
/// A test races its outcome against the end in a biased select that polls the
/// loop last. A loop with no yield of its own can spend the budget of ready
/// polls that tokio gives the task, and no branch polled after that resolves.
///
/// A task on this runtime only runs where the loop awaits, and a select arm
/// that is ready never awaits, so a task could not keep the channel full.
/// Only output the screen shows marks the frame dirty, and only a dirty
/// frame arms the timer arm at all.
///
/// The thread also ends when the caller drops `stoat`, which is why nothing
/// joins it: a send parked on a full channel has no other way out.
fn flood_pty(stoat: &mut Stoat) -> oneshot::Receiver<()> {
    const CHUNK: usize = 64 * 1024;
    // Tokio makes a task yield once its budget of ready polls is spent, and the
    // timers run there. A flood that outlasts the budget would let off a loop
    // that has no yield of its own.
    const TURNS: usize = 30;

    let (term, _) = fake_term_session(24, 80);
    let agent_id = stoat.active_workspace_mut().terms.insert(term);

    let pane = stoat.active_workspace().panes.focus();
    stoat.active_workspace_mut().panes.pane_mut(pane).view = View::Agent(agent_id);

    let workspace = stoat.active_workspace;
    let pty_tx = stoat.pty_tx.clone();
    let chunk = move || PtyNotification::TermOutput {
        workspace,
        agent_id,
        data: vec![b'x'; CHUNK],
    };

    // Filled before the loop starts. A thread that allocates every chunk
    // cannot outrun the parse from a standing start, so the channel would
    // be empty at the first poll and no arm below the pty one would wait.
    while pty_tx.try_send(chunk()).is_ok() {}

    // A turn takes one chunk in its select and a budget of them in its drain.
    let chunks = TURNS * (1 + PTY_TURN_BUDGET_BYTES / CHUNK);
    let (ended, end) = oneshot::channel();
    std::thread::spawn(move || {
        if (0..chunks).all(|_| pty_tx.blocking_send(chunk()).is_ok()) {
            let _ = ended.send(());
        }
    });
    end
}

/// The fs-watch drain runs from one select arm and from nowhere else, so a
/// flood holding an arm above it stops the editor seeing the files the
/// flooding command writes. A build inside a terminal pane is both at once.
#[tokio::test]
async fn a_pty_flood_starves_no_other_arm() {
    let mut h = stoat::test_harness::TestHarness::default();
    let watcher = h.fake_fs_watcher().clone();
    let flood_end = flood_pty(&mut h.stoat);

    let (events_tx, events) = tokio::sync::mpsc::unbounded_channel::<Event>();
    let (render, _frames) = watch::channel(None);

    let drained = tokio::select! {
        biased;
        _ = async {
            // Injected once the loop is running, so the wake it fires has
            // to reach an arm the flood sits above.
            tokio::task::yield_now().await;
            watcher.inject("/repo/src/a.rs", FsEventKind::Modified);
            while watcher.pending() > 0 {
                tokio::task::yield_now().await;
            }
        } => true,
        _ = flood_end => false,
        _ = h.stoat.run(events, render) => false,
    };

    drop(events_tx);
    assert!(drained, "the flood starved the fs-watch drain");
}

/// A biased select returns at its first ready arm, so an arm ahead of the
/// frame timer that is never empty starves it. Terminal output sets a dirty
/// flag and paints nothing itself, so the timer is the only arm that turns a
/// flood into a frame.
#[tokio::test]
async fn a_pty_flood_still_paints() {
    let mut h = stoat::test_harness::TestHarness::default();
    let flood_end = flood_pty(&mut h.stoat);

    let (events_tx, events) = tokio::sync::mpsc::unbounded_channel::<Event>();
    let (render, mut frames) = watch::channel(None);

    let painted = tokio::select! {
        biased;
        changed = frames.changed() => changed.is_ok(),
        _ = flood_end => false,
        _ = h.stoat.run(events, render) => false,
    };

    drop(events_tx);
    assert!(painted, "the flood starved the frame timer");
}

/// A command flooding its pty must not hold the run loop for as long as it
/// floods. The parse runs on the app thread, so bytes drained in one turn
/// are milliseconds the frame timer and the key reader do not get.
///
/// The notifications name no Cmd, so the handler returns at once and what
/// is measured is the budget rather than the parse behind it.
#[test]
fn drain_pending_leaves_pty_output_past_its_turn_budget_queued() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (_tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();

    let chunks = 32;
    let chunk = 64 * 1024;
    for _ in 0..chunks {
        h.stoat
            .pty_tx
            .try_send(PtyNotification::CmdOutput {
                workspace: h.stoat.active_workspace,
                cmd: CmdId::default(),
                run: 0,
                data: vec![b'x'; chunk],
            })
            .expect("the channel holds 256 chunks");
    }

    let (_, first) = h.stoat.drain_pending(&mut rx);
    assert_eq!(
        first,
        PTY_TURN_BUDGET_BYTES / chunk,
        "one turn drains its budget and no more",
    );

    let (_, second) = h.stoat.drain_pending(&mut rx);
    assert_eq!(
        second,
        chunks - first,
        "the rest waits for the next turn rather than being dropped",
    );
}

#[test]
fn term_pane_osc52_forwards_to_clipboard() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (term, _) = fake_term_session(24, 80);
    let agent_id = h.stoat.active_workspace_mut().terms.insert(term);

    // OSC 52 set-clipboard with the base64 of "hi", BEL-terminated.
    h.stoat
        .handle_pty_notification(PtyNotification::TermOutput {
            workspace: h.stoat.active_workspace,
            agent_id,
            data: b"\x1b]52;c;aGk=\x07".to_vec(),
        });

    assert_eq!(
        h.fake_clipboard().writes(),
        vec!["hi".to_string()],
        "an OSC 52 write from a term pane reaches the system clipboard"
    );
}

#[test]
fn async_session_restore_installs_into_a_fresh_workspace() {
    let mut h = stoat::test_harness::TestHarness::default();
    let file = h.write_file("restored.txt", "alpha\nbeta\n");
    h.open_file(&file);
    h.settle();

    let state_path = PathBuf::from("/state/session.ron");
    h.stoat.workspaces[h.stoat.active_workspace]
        .save_state(&state_path, &*h.stoat.fs_host)
        .expect("save state");

    let target = h.create_workspace();
    h.set_active_workspace(target);
    assert!(h.stoat.active_workspace().is_fresh());

    h.stoat.spawn_workspace_restore(target, state_path);
    h.settle();
    h.stoat.drive_background();

    let restored: Vec<PathBuf> = {
        let ws = h.stoat.active_workspace();
        ws.editors
            .values()
            .filter_map(|e| ws.buffers.path_for(e.buffer_id).map(|p| p.to_path_buf()))
            .collect()
    };
    assert!(
        restored.contains(&file),
        "the restore installs the saved file buffer: {restored:?}"
    );
    assert!(
        h.stoat
            .active_workspace()
            .badges
            .find_by_source(BadgeSource::SessionRestore)
            .is_none(),
        "the restoring-session badge clears after the restore installs"
    );
}

#[test]
fn a_zero_day_retention_sweeps_nothing() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.settings.session_retention_days = Some(0);
    let before = h.fake_fs().ops();

    h.stoat
        .sweep_stale_state(None, &|_| panic!("a zero-day retention probes no socket"));
    assert_eq!(
        h.fake_fs().ops(),
        before,
        "a zero-day retention touches no file"
    );
}

/// Saves the active workspace, with `restored.txt` open in it, as a session
/// file, and returns the file's path and the session's.
fn save_a_session(h: &mut stoat::test_harness::TestHarness) -> (PathBuf, PathBuf) {
    let file = h.write_file("restored.txt", "alpha\nbeta\n");
    h.open_file(&file);
    h.settle();

    let state_path = PathBuf::from("/state/session.ron");
    h.stoat.workspaces[h.stoat.active_workspace]
        .save_state(&state_path, &*h.stoat.fs_host)
        .expect("save state");
    (file, state_path)
}

/// Restores `state_path` into a fresh workspace made active first, then lets
/// the restore and the work it starts finish.
fn restore_into_a_fresh_workspace(h: &mut stoat::test_harness::TestHarness, state_path: PathBuf) {
    let target = h.create_workspace();
    h.set_active_workspace(target);
    h.stoat.spawn_workspace_restore(target, state_path);
    h.settle();
    h.stoat.drive_background();
    h.settle();
}

/// A restored buffer never passed through the file-open path, so the restore
/// itself must send it to the server, or no LSP action answers in it.
#[test]
fn a_restored_session_opens_its_files_with_the_language_server() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (file, state_path) = save_a_session(&mut h);
    restore_into_a_fresh_workspace(&mut h, state_path);

    let opens = restored_opens(&h);
    let restored = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(&file)
        .expect("the restored buffer");
    assert_eq!(
        (opens, h.stoat.lsp_opened.contains(&restored)),
        (2, true),
        "the launch open and the restore each send the file, and the restored \
         buffer counts as open",
    );
}

/// A session restored at launch is the first thing to call for a server, so
/// the restore must start the servers its buffers call for.
#[test]
fn a_restored_session_starts_the_servers_its_buffers_call_for() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.allow_host_swap();
    h.stoat.set_lsp_host(Arc::new(stoat::host::NoopLsp));
    let (_, state_path) = save_a_session(&mut h);

    // In-process, so the spawn this drives opens no process.
    h.stoat.settings.lsp_globals = Some(vec!["stcfg-ls".to_string()]);
    h.stoat.set_lsp_auto_spawn(true);
    let before = h.stoat.lsp_registry.spawn_attempted("stcfg-ls");
    restore_into_a_fresh_workspace(&mut h, state_path);

    assert_eq!(
        (before, h.stoat.lsp_registry.spawn_attempted("stcfg-ls")),
        (false, true),
        "the restore starts the global server its restored file calls for",
    );
}

/// The session saves the fact that a pane held a terminal, in every tab, so
/// a tab parked at the save shows a live shell when the reader returns to it.
#[test]
fn a_restored_session_reopens_the_terminal_of_a_parked_tab() {
    let mut h = stoat::test_harness::TestHarness::default();
    let executor = h.stoat.executor.clone();
    {
        let ws = h.stoat.active_workspace_mut();
        let pane = ws.panes.focus();
        ws.panes.pane_mut(pane).view = View::Terminal(TermId::default());
        ws.new_tab(&executor);
    }
    let state_path = PathBuf::from("/state/session.ron");
    h.stoat.workspaces[h.stoat.active_workspace]
        .save_state(&state_path, &*h.stoat.fs_host)
        .expect("save state");

    restore_into_a_fresh_workspace(&mut h, state_path);
    let ws = h.stoat.active_workspace_mut();
    assert!(ws.switch_tab(0), "the restored session parks tab 0");

    let View::Terminal(id) = ws.panes.pane(ws.panes.focus()).view else {
        panic!("tab 0 shows its terminal pane");
    };
    assert!(
        ws.terms.contains_key(id),
        "the terminal names a live session"
    );
}

/// A restored commits pane names a list that died with the last run, so the
/// restore gives a pane in a parked tab a live list of its own, as it gives a
/// terminal pane a shell.
#[test]
fn a_restored_session_reopens_the_commits_list_of_a_parked_tab() {
    let mut h = stoat::test_harness::TestHarness::default();
    let state_path = save_a_session_with_a_parked_list(&mut h);

    restore_into_a_fresh_workspace(&mut h, state_path);

    let ws = h.stoat.active_workspace_mut();
    let switched = ws.switch_tab(1);
    let live = match ws.panes.pane(ws.panes.focus()).view {
        View::Commits(id) => ws.commit_lists.contains_key(id),
        _ => false,
    };
    assert_eq!(
        (switched, live, ws.commit_lists.len()),
        (true, true, 1),
        "the parked tab's pane names a live list, the only one"
    );
}

/// A list reads the root of the active workspace, so a restore in the
/// background starts none, and the switch to that workspace gives its commits
/// pane a live list.
#[test]
fn a_session_restored_in_the_background_respawns_its_commits_list_on_the_switch() {
    let mut h = stoat::test_harness::TestHarness::default();
    let state_path = save_a_session_with_a_parked_list(&mut h);
    let target = restore_into_a_background_workspace(&mut h, state_path);
    let lists =
        |h: &stoat::test_harness::TestHarness| h.stoat.workspaces[target].commit_lists.len();
    let before = lists(&h);

    h.set_active_workspace(target);
    h.stoat.drive_background();

    assert_eq!(
        (before, lists(&h)),
        (0, 1),
        "the restore waits for the switch to start the list"
    );
}

/// A restored changes view pane names a state that died with the last run. A
/// restore of the active workspace gives it a live state at once, and a
/// restore in the background gives it one on the switch.
#[test]
fn a_restored_changes_view_pane_gets_a_live_state_on_either_restore_path() {
    let restored = |background: bool| {
        let mut h = stoat::test_harness::TestHarness::default();
        let state_path = save_a_session_with_a_parked_tab(&mut h, |h| {
            h.cover_with_diff_changes(false);
        });
        if background {
            let target = restore_into_a_background_workspace(&mut h, state_path);
            h.set_active_workspace(target);
            h.stoat.drive_background();
        } else {
            restore_into_a_fresh_workspace(&mut h, state_path);
        }

        let ws = h.stoat.active_workspace_mut();
        ws.switch_tab(1);
        let live = match ws.panes.pane(ws.panes.focus()).view {
            View::DiffChanges(id) => ws.diff_changes_views.contains_key(id),
            _ => false,
        };
        (live, ws.diff_changes_views.len())
    };
    assert_eq!([restored(false), restored(true)], [(true, 1); 2]);
}

/// The selection sits past the first page and above the viewport's last row,
/// so the restore's search has to read a second page to find it, and the list
/// has to keep its row rather than scroll it into view from the bottom.
///
/// A file opened before the covered one leaves the covered editor in a reused
/// slot, so its saved id differs from the id the restore gives it.
#[test]
fn a_restored_list_keeps_the_readers_place() {
    let mut h = stoat::test_harness::TestHarness::default();
    let shas: Vec<String> = (0..70).map(|i| format!("c{i:07}")).collect();
    let specs: Vec<_> = shas
        .iter()
        .map(|sha| (sha.as_str(), "commit", &[("a.rs", "1\n")][..]))
        .collect();
    h.seed_linear_history("/repo", &specs);
    let earlier = h.write_file("earlier.md", "first\n");
    h.open_file(&earlier);
    let file = h.write_file("notes.md", "hello\n");
    h.open_file(&file);
    h.open_commits("/repo");
    h.type_keys("G");
    h.settle();
    h.type_keys("G k k k");
    let place = |h: &stoat::test_harness::TestHarness| {
        let list = h.stoat.active_workspace().focused_commits()?;
        Some((list.selected_sha()?.to_string(), list.scroll_top))
    };
    let saved = place(&h);
    let state_path = PathBuf::from("/state/session.ron");
    h.stoat.workspaces[h.stoat.active_workspace]
        .save_state(&state_path, &*h.stoat.fs_host)
        .expect("save state");

    restore_into_a_fresh_workspace(&mut h, state_path);
    let restored = place(&h);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::CloseCommits);
    let shown = h.stoat.focused_editor_ids().and_then(|(_, buffer)| {
        let path = h.stoat.active_workspace().buffers.path_for(buffer)?;
        Some(path.to_path_buf())
    });

    assert_eq!(
        (saved.as_ref().map(|(sha, _)| sha.as_str()), restored, shown),
        (Some("c0000003"), saved.clone(), Some(file)),
        "the list returns to the commit and the row it stood on, and closing it \
         returns to the file it covered"
    );
}

/// A restore that lands with no Extended Window open merges each saved window
/// layout into the main layout on either restore path, so no restored pane is
/// out of reach.
#[test]
fn a_restored_layout_of_a_window_that_is_not_open_merges_into_main() {
    let merged = (2, window_session_files(), 0);
    assert_eq!(
        [
            restored_main_layout("left", false),
            restored_main_layout("left", true),
        ],
        [merged.clone(), merged],
        "the main layout should take the window's pane on either restore path",
    );
}

/// The main window shows only the main layout, so a layout that a hand-edited
/// session file keeps under the main window's name merges into it.
#[test]
fn a_restored_layout_under_the_main_windows_name_merges_into_main() {
    assert_eq!(
        restored_main_layout(MAIN_WINDOW_NAME, false),
        (2, window_session_files(), 0),
        "a layout under the main window's name should merge into the main layout",
    );
}

#[test]
fn a_restored_layout_of_an_open_window_stays_that_windows() {
    let mut h = stoat::test_harness::TestHarness::default();
    let state_path = save_a_session_with_a_window_layout(&mut h, "left");
    h.open_window("left", 40, 10);
    restore_into_a_fresh_workspace(&mut h, state_path);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            ws.panes.pane_count(),
            ws.window_layouts.keys().cloned().collect::<Vec<_>>(),
            ws.window_layouts["left"].pane_count(),
        ),
        (1, vec!["left".to_owned()], 1),
        "an open window's restored layout should stay parked under its name",
    );
}

/// Restores the session [`save_a_session_with_a_window_layout`] saves for
/// `window` into a fresh workspace, made active first or left in the
/// background.
///
/// Returns that workspace's main layout pane count, the files its editors
/// show, and how many window layouts it parks.
fn restored_main_layout(window: &str, background: bool) -> (usize, BTreeSet<PathBuf>, usize) {
    let mut h = stoat::test_harness::TestHarness::default();
    let state_path = save_a_session_with_a_window_layout(&mut h, window);
    let target = match background {
        true => restore_into_a_background_workspace(&mut h, state_path),
        false => {
            restore_into_a_fresh_workspace(&mut h, state_path);
            h.stoat.active_workspace
        },
    };

    let ws = &h.stoat.workspaces[target];
    let files = ws
        .panes
        .split_panes()
        .filter_map(|(_, pane)| match pane.view {
            View::Editor(id) => ws.buffers.path_for(ws.editors.get(id)?.buffer_id),
            _ => None,
        })
        .map(Path::to_path_buf)
        .collect();
    (ws.panes.pane_count(), files, ws.window_layouts.len())
}

/// Saves a session whose main pane shows `/test/a.txt` and whose layout for
/// `window` shows `/test/b.txt`, with no Extended Window open, and returns the
/// session file.
fn save_a_session_with_a_window_layout(
    h: &mut stoat::test_harness::TestHarness,
    window: &str,
) -> PathBuf {
    let [a, b] = ["a.txt", "b.txt"].map(|name| h.write_file(name, "text\n"));
    h.open_file(&a);

    let executor = h.stoat.executor.clone();
    h.stoat
        .active_workspace_mut()
        .seat_layout(LayoutSlot::Window(window.into()), &executor);
    h.stoat.open_file(&b);
    h.stoat
        .active_workspace_mut()
        .seat_layout(LayoutSlot::Main, &executor);

    let state_path = PathBuf::from("/state/session.ron");
    h.stoat.workspaces[h.stoat.active_workspace]
        .save_state(&state_path, &*h.stoat.fs_host)
        .expect("save state");
    state_path
}

/// The files of [`save_a_session_with_a_window_layout`].
fn window_session_files() -> BTreeSet<PathBuf> {
    BTreeSet::from(["/test/a.txt", "/test/b.txt"].map(PathBuf::from))
}

/// A session saved with the focus on a main-window dock and reopened as the
/// workspace picker reopens one keeps that focus when the main window holds
/// the focus, and returns it to the split layout when an Extended Window does.
#[test]
fn a_restore_under_a_window_keeps_a_dock_focus_only_in_the_dock_s_window() {
    let restored_focus = |from_w2: bool| {
        let mut h = stoat::test_harness::TestHarness::default();
        let w2 = h.open_window("w2", 40, 10);
        let (docked, state_path) = save_a_session_focused_on_a_dock(&mut h, MAIN_WINDOW_NAME);
        if from_w2 {
            h.stoat.focus_window(w2);
        }

        let target = h.create_workspace();
        action_handlers::workspace::switch_active_workspace(&mut h.stoat, target);
        h.stoat.spawn_workspace_restore(target, state_path);
        h.settle();
        h.stoat.drive_background();
        (h.stoat.active_workspace().focus, docked)
    };

    let [(from_w2, _), (from_main, docked)] = [true, false].map(restored_focus);
    assert_eq!(
        [from_w2, from_main],
        [FocusTarget::SplitPane, docked],
        "a restored dock focus should stay only in the dock's window",
    );
}

/// A restore that lands in the background finds its workspace seated on the
/// main layout, so the switch that shows the session is what judges its dock
/// focus, against the window that holds the focus then.
#[test]
fn a_session_restored_in_the_background_keeps_its_dock_focus_for_the_switch() {
    let mut h = stoat::test_harness::TestHarness::default();
    let w2 = h.open_window("w2", 40, 10);
    h.stoat.focus_window(w2);
    let (docked, state_path) = save_a_session_focused_on_a_dock(&mut h, "w2");
    let target = restore_into_a_background_workspace(&mut h, state_path);
    action_handlers::workspace::switch_active_workspace(&mut h.stoat, target);

    assert_eq!(
        h.stoat.active_workspace().focus,
        docked,
        "a focus on a dock in the focused window should survive the switch",
    );
}

/// Saves the active workspace with the focus on a dock that stands in
/// `window`, and returns that focus and the session file.
fn save_a_session_focused_on_a_dock(
    h: &mut stoat::test_harness::TestHarness,
    window: &str,
) -> (FocusTarget, PathBuf) {
    let ws = h.stoat.active_workspace_mut();
    let dock = ws.docks.insert(DockPanel {
        view: View::Label("dock".into()),
        side: DockSide::Left,
        visibility: DockVisibility::Open { width: 20 },
        default_width: 20,
        window: window.into(),
        area: Rect::default(),
    });
    ws.focus = FocusTarget::Dock(dock);

    let state_path = PathBuf::from("/state/session.ron");
    h.stoat.workspaces[h.stoat.active_workspace]
        .save_state(&state_path, &*h.stoat.fs_host)
        .expect("save state");
    (FocusTarget::Dock(dock), state_path)
}

/// Saves a session whose parked tab 1 shows a commits list over `/repo`, and
/// returns the session file.
fn save_a_session_with_a_parked_list(h: &mut stoat::test_harness::TestHarness) -> PathBuf {
    h.seed_linear_history("/repo", &[("a1b2c3d4", "one", &[("a.rs", "1\n")])]);
    save_a_session_with_a_parked_tab(h, |h| h.open_commits("/repo"))
}

/// Saves a session whose parked tab 1 shows what `open` puts in its pane, and
/// returns the session file.
fn save_a_session_with_a_parked_tab(
    h: &mut stoat::test_harness::TestHarness,
    open: impl FnOnce(&mut stoat::test_harness::TestHarness),
) -> PathBuf {
    action_handlers::dispatch(&mut h.stoat, &stoat_action::NewTab);
    open(h);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::PrevTab);

    let state_path = PathBuf::from("/state/session.ron");
    h.stoat.workspaces[h.stoat.active_workspace]
        .save_state(&state_path, &*h.stoat.fs_host)
        .expect("save state");
    state_path
}

/// How many `did_open`s for `restored.txt` reached the server.
fn restored_opens(h: &stoat::test_harness::TestHarness) -> usize {
    h.fake_lsp()
        .observed_opens()
        .iter()
        .filter(|open| open.text_document.uri.as_str().ends_with("/restored.txt"))
        .count()
}

/// Restores `state_path` into a fresh workspace that stays in the background,
/// lets the restore land, and returns that workspace.
fn restore_into_a_background_workspace(
    h: &mut stoat::test_harness::TestHarness,
    state_path: PathBuf,
) -> WorkspaceId {
    let target = h.create_workspace();
    h.stoat.spawn_workspace_restore(target, state_path);
    h.settle();
    h.stoat.drive_background();
    h.settle();
    target
}

/// A server spawn reads the active workspace's root, so a restore that lands
/// in the background sends nothing, and the switch to that workspace sends its
/// files to the server.
#[test]
fn a_session_restored_in_the_background_opens_its_files_on_the_switch() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (file, state_path) = save_a_session(&mut h);
    let target = restore_into_a_background_workspace(&mut h, state_path);
    let before = (
        h.stoat.workspaces[target]
            .buffers
            .id_for_path(&file)
            .is_some(),
        restored_opens(&h),
    );

    action_handlers::workspace::switch_active_workspace(&mut h.stoat, target);
    h.stoat.drive_background();
    h.settle();

    assert_eq!(
        (before, restored_opens(&h)),
        ((true, 1), 2),
        "the restore lands with only the launch open sent, and the switch \
         sends the restored file",
    );
}

/// A restored terminal pane names a session that died with the last run. A
/// restore in the background spawns no shell, so the switch to that workspace
/// gives the pane a live one.
#[test]
fn a_session_restored_in_the_background_respawns_its_terminal_on_the_switch() {
    let mut h = stoat::test_harness::TestHarness::default();
    {
        let ws = h.stoat.active_workspace_mut();
        let pane = ws.panes.focus();
        ws.panes.pane_mut(pane).view = View::Terminal(TermId::default());
    }
    let state_path = PathBuf::from("/state/session.ron");
    h.stoat.workspaces[h.stoat.active_workspace]
        .save_state(&state_path, &*h.stoat.fs_host)
        .expect("save state");
    let target = restore_into_a_background_workspace(&mut h, state_path);
    let terminal_live = |h: &stoat::test_harness::TestHarness| {
        let ws = &h.stoat.workspaces[target];
        match ws.panes.pane(ws.panes.focus()).view {
            View::Terminal(id) => Some(ws.terms.contains_key(id)),
            _ => None,
        }
    };
    let before = terminal_live(&h);

    h.set_active_workspace(target);
    h.stoat.drive_background();

    assert_eq!(
        (before, terminal_live(&h)),
        (Some(false), Some(true)),
        "the restored pane waits on a dead session, and the switch spawns its shell",
    );
}

#[test]
fn async_session_restore_drops_when_the_target_was_edited() {
    let mut h = stoat::test_harness::TestHarness::default();
    let file = h.write_file("restored.txt", "alpha\n");
    h.open_file(&file);
    h.settle();

    let state_path = PathBuf::from("/state/session.ron");
    h.stoat.workspaces[h.stoat.active_workspace]
        .save_state(&state_path, &*h.stoat.fs_host)
        .expect("save state");

    let target = h.create_workspace();
    h.set_active_workspace(target);
    let other = h.write_file("other.txt", "live\n");
    h.open_file(&other);
    assert!(!h.stoat.active_workspace().is_fresh());

    h.stoat.spawn_workspace_restore(target, state_path);
    h.settle();
    h.stoat.drive_background();

    let paths: Vec<PathBuf> = {
        let ws = h.stoat.active_workspace();
        ws.editors
            .values()
            .filter_map(|e| ws.buffers.path_for(e.buffer_id).map(|p| p.to_path_buf()))
            .collect()
    };
    assert!(paths.contains(&other), "keeps the live buffer: {paths:?}");
    assert!(
        !paths.contains(&file),
        "does not clobber the live workspace with the saved restore"
    );
    assert!(
        h.stoat
            .active_workspace()
            .badges
            .find_by_source(BadgeSource::SessionRestore)
            .is_none(),
        "the badge clears even when the restore is dropped"
    );
}

/// Saves the launch workspace's session as `{uid}.ron` and returns a fresh
/// active workspace that carries that uid, as a picker activation leaves it,
/// with the uid and the session path.
///
/// The test clock stands still, so every new uid reads the same instant. The
/// clock moves on here so that a fork names a uid of its own.
fn a_target_under_the_saved_uid(
    h: &mut stoat::test_harness::TestHarness,
) -> (WorkspaceId, WorkspaceUid, PathBuf) {
    let uid = h.stoat.active_workspace().uid;
    let state_path = PathBuf::from(format!("/state/hash/{uid}.ron"));
    h.stoat.workspaces[h.stoat.active_workspace]
        .save_state(&state_path, &*h.stoat.fs_host)
        .expect("save state");

    let target = h.create_workspace();
    h.stoat.workspaces[target].uid = uid;
    h.set_active_workspace(target);
    h.advance_clock(std::time::Duration::from_secs(1));
    (target, uid, state_path)
}

/// A restore dropped over an edited target gives the target a new uid, so its
/// next save writes a file of its own and the saved session survives.
#[test]
fn a_dropped_session_restore_forks_the_target_identity() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (target, uid, state_path) = a_target_under_the_saved_uid(&mut h);
    let other = h.write_file("other.txt", "live\n");
    h.open_file(&other);

    h.stoat.spawn_workspace_restore(target, state_path);
    h.settle();
    h.stoat.drive_background();

    assert_eq!(
        (
            h.stoat.workspaces[target].uid == uid,
            stoat::test_harness::editor::focused_buffer_path(&h.stoat)
        ),
        (false, other),
        "the live workspace keeps its file under a uid of its own",
    );
}

/// A session file that fails to read leaves a target under the file's uid with
/// a new uid, so a save of what the target holds next leaves the file alone. A
/// file under another uid, as a `--continue` launch restores, leaves the
/// target's uid in place.
#[test]
fn an_unreadable_session_forks_only_a_target_under_its_uid() {
    let keeps_uid = |under_target_uid: bool| {
        let mut h = stoat::test_harness::TestHarness::default();
        let (target, uid, state_path) = a_target_under_the_saved_uid(&mut h);
        let path = match under_target_uid {
            true => state_path,
            false => PathBuf::from("/state/hash/0000000000000001.ron"),
        };
        h.fake_fs().insert_file(&path, b"not ron");

        h.stoat.spawn_workspace_restore(target, path);
        h.settle();
        h.stoat.drive_background();
        h.stoat.workspaces[target].uid == uid
    };

    assert_eq!([keeps_uid(true), keeps_uid(false)], [false, true]);
}

#[test]
fn term_query_reply_writes_back_to_pty() {
    draw_type_at_full_cell();
    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let mut stoat = Stoat::new(scheduler.executor(), Settings::default(), PathBuf::new());

    let (term, fake) = fake_term_session(24, 80);
    let agent_id = stoat.active_workspace_mut().terms.insert(term);

    // A DSR cursor-position query in the PTY output must be answered back
    // to the PTY. A fresh screen reports the cursor at row 1, column 1.
    stoat.handle_pty_notification(PtyNotification::TermOutput {
        workspace: stoat.active_workspace,
        agent_id,
        data: b"\x1b[6n".to_vec(),
    });

    assert_eq!(fake.sent_bytes(), vec![b"\x1b[1;1R".to_vec()]);
}

#[test]
fn layout_fits_agent_emulator_and_pty_to_pane() {
    let mut h = stoat::test_harness::TestHarness::default();
    let ws = h.stoat.active_workspace_mut();
    ws.panes.split(stoat::pane::Axis::Vertical);
    let focused = ws.panes.focus();

    let (term, fake) = fake_term_session(24, 80);
    let agent_id = ws.terms.insert(term);
    ws.panes.pane_mut(focused).view = View::Agent(agent_id);

    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    let ws = h.stoat.active_workspace();
    let content = ws.panes.pane(focused).area;
    let term = &ws.terms[agent_id].term;
    assert_eq!(
        (term.rows(), term.cols()),
        (content.height as usize, content.width as usize),
        "emulator fits the pane content area",
    );
    assert_eq!(
        fake.last_size(),
        Some((content.height, content.width)),
        "pty resized to the pane content area",
    );
}

#[test]
fn closing_term_pane_kills_pty_child() {
    let mut h = stoat::test_harness::TestHarness::default();
    let ws = h.stoat.active_workspace_mut();
    ws.panes.split(stoat::pane::Axis::Vertical);
    let focused = ws.panes.focus();

    let (term, fake) = fake_term_session(24, 80);
    let agent_id = ws.terms.insert(term);
    ws.panes.pane_mut(focused).view = View::Agent(agent_id);

    action_handlers::dispatch(&mut h.stoat, &stoat_action::ClosePane);
    h.settle();

    assert!(
        fake.was_killed(),
        "closing the agent pane kills its PTY child"
    );
    assert!(
        !h.stoat.active_workspace().terms.contains_key(agent_id),
        "closing the agent pane drops its session",
    );
}

#[test]
fn closing_terminal_pane_kills_pty_child() {
    let mut h = stoat::test_harness::TestHarness::default();
    let ws = h.stoat.active_workspace_mut();
    ws.panes.split(stoat::pane::Axis::Vertical);
    let focused = ws.panes.focus();

    let (term, fake) = fake_term_session(24, 80);
    let term_id = ws.terms.insert(term);
    ws.panes.pane_mut(focused).view = View::Terminal(term_id);

    action_handlers::dispatch(&mut h.stoat, &stoat_action::ClosePane);
    h.settle();

    assert!(
        fake.was_killed(),
        "closing the terminal pane kills its PTY child"
    );
    assert!(
        !h.stoat.active_workspace().terms.contains_key(term_id),
        "closing the terminal pane drops its session",
    );
}

fn insert_term_session(ws: &mut Workspace) -> TermId {
    let (term, _) = fake_term_session(24, 80);
    ws.terms.insert(term)
}

#[test]
fn terminal_pane_closes_when_shell_exits() {
    let mut h = stoat::test_harness::TestHarness::default();
    let ws = h.stoat.active_workspace_mut();
    let editor_pane = ws.panes.focus();
    let term_pane = ws.panes.split(stoat::pane::Axis::Vertical);
    let term_id = insert_term_session(ws);
    ws.panes.pane_mut(term_pane).view = View::Terminal(term_id);
    h.stoat.transition_mode("insert".to_string());

    let effect = h
        .stoat
        .handle_pty_notification(PtyNotification::TermExited {
            workspace: h.stoat.active_workspace,
            term_id,
        });

    assert_eq!(effect, UpdateEffect::Redraw);
    let ws = h.stoat.active_workspace();
    assert!(!ws.terms.contains_key(term_id), "session dropped on exit");
    assert_eq!(
        ws.panes.split_pane_ids(),
        vec![editor_pane],
        "terminal pane closed, editor remains",
    );
    assert_eq!(ws.panes.focus(), editor_pane, "focus moved to the sibling");
    assert_eq!(
        h.stoat.focused_mode(),
        "normal",
        "focused terminal exit leaves insert mode",
    );
}

#[test]
fn last_terminal_pane_restores_scratch_when_no_prev_view() {
    let mut h = stoat::test_harness::TestHarness::default();
    let ws = h.stoat.active_workspace_mut();
    let only_pane = ws.panes.focus();
    let term_id = insert_term_session(ws);
    ws.panes.pane_mut(only_pane).view = View::Terminal(term_id);
    h.stoat.transition_mode("insert".to_string());

    h.stoat
        .handle_pty_notification(PtyNotification::TermExited {
            workspace: h.stoat.active_workspace,
            term_id,
        });

    let ws = h.stoat.active_workspace();
    assert!(!ws.terms.contains_key(term_id), "session dropped on exit");
    assert_eq!(
        ws.panes.split_pane_ids(),
        vec![only_pane],
        "the last split pane is not closed",
    );
    let View::Editor(editor_id) = ws.panes.pane(only_pane).view else {
        panic!("last pane restores a scratch editor with no prev view");
    };
    let buffer_id = ws.editors.get(editor_id).expect("editor is live").buffer_id;
    let buffer = ws.buffers.get(buffer_id).expect("scratch buffer is live");
    assert_eq!(
        buffer.read().expect("buffer lock").rope().to_string(),
        "",
        "a restored scratch holds an empty rope",
    );
    assert_eq!(
        h.stoat.focused_mode(),
        "normal",
        "focused terminal exit leaves insert mode",
    );
}

#[test]
fn last_terminal_pane_restores_previous_view_on_exit() {
    let mut h = stoat::test_harness::TestHarness::default();
    let fake = Arc::new(stoat::host::FakeTerminalSession::new());
    h.stoat.terminal_host = Arc::new(stoat::host::FakeTerminalHost::new(fake));
    h.allow_host_swap();

    let pane = h.stoat.active_workspace().panes.focus();
    let View::Editor(original) = h.stoat.active_workspace().panes.pane(pane).view else {
        panic!("initial pane holds an editor");
    };

    action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);

    let View::Terminal(term_id) = h.stoat.active_workspace().panes.pane(pane).view else {
        panic!("terminal action points the pane at a terminal");
    };
    h.stoat.transition_mode("insert".to_string());

    h.stoat
        .handle_pty_notification(PtyNotification::TermExited {
            workspace: h.stoat.active_workspace,
            term_id,
        });

    let ws = h.stoat.active_workspace();
    let View::Editor(restored) = ws.panes.pane(pane).view else {
        panic!("exited terminal restores the previous editor view");
    };
    assert_eq!(
        restored, original,
        "pane restored to its pre-terminal editor"
    );
    assert_eq!(
        h.stoat.focused_mode(),
        "normal",
        "focused terminal exit leaves insert mode",
    );
}

#[test]
fn last_terminal_pane_falls_back_to_scratch_when_prev_view_dangles() {
    let mut h = stoat::test_harness::TestHarness::default();
    let ws = h.stoat.active_workspace_mut();
    let only_pane = ws.panes.focus();
    let View::Editor(stale) = ws.panes.pane(only_pane).view else {
        panic!("initial pane holds an editor");
    };
    let term_id = insert_term_session(ws);
    let pane = ws.panes.pane_mut(only_pane);
    pane.prev_view = Some(View::Editor(stale));
    pane.view = View::Terminal(term_id);
    ws.editors.remove(stale);
    h.stoat.transition_mode("insert".to_string());

    h.stoat
        .handle_pty_notification(PtyNotification::TermExited {
            workspace: h.stoat.active_workspace,
            term_id,
        });

    let ws = h.stoat.active_workspace();
    let View::Editor(restored) = ws.panes.pane(only_pane).view else {
        panic!("dangling prev view falls back to a scratch editor");
    };
    assert_ne!(
        restored, stale,
        "fell back to a fresh editor, not the dead one"
    );
    assert!(ws.editors.contains_key(restored), "scratch editor is live");
    assert_eq!(
        h.stoat.focused_mode(),
        "normal",
        "focused terminal exit leaves insert mode",
    );
}

#[test]
fn terminal_exit_keeps_insert_mode_when_pane_not_focused() {
    let mut h = stoat::test_harness::TestHarness::default();
    let ws = h.stoat.active_workspace_mut();
    let editor_pane = ws.panes.focus();
    let term_pane = ws.panes.split(stoat::pane::Axis::Vertical);
    let term_id = insert_term_session(ws);
    ws.panes.pane_mut(term_pane).view = View::Terminal(term_id);
    ws.panes.set_focus(editor_pane);
    h.stoat.transition_mode("insert".to_string());

    h.stoat
        .handle_pty_notification(PtyNotification::TermExited {
            workspace: h.stoat.active_workspace,
            term_id,
        });

    assert_eq!(
        h.stoat.focused_mode(),
        "insert",
        "an unfocused terminal exit leaves the mode untouched",
    );
}

#[test]
fn agent_pane_survives_shell_exit() {
    let mut h = stoat::test_harness::TestHarness::default();
    let ws = h.stoat.active_workspace_mut();
    let only_pane = ws.panes.focus();
    let term_id = insert_term_session(ws);
    ws.panes.pane_mut(only_pane).view = View::Agent(term_id);

    h.stoat
        .handle_pty_notification(PtyNotification::TermExited {
            workspace: h.stoat.active_workspace,
            term_id,
        });

    let ws = h.stoat.active_workspace();
    assert!(
        ws.terms.contains_key(term_id),
        "agent session retained on exit",
    );
    assert!(
        matches!(ws.panes.pane(only_pane).view, View::Agent(id) if id == term_id),
        "agent pane view unchanged",
    );
}

/// Park the tab whose focused pane shows `view` of a fresh session, then
/// report that session's shell gone. Answers the session and the pane.
fn exit_behind_a_new_tab(
    h: &mut stoat::test_harness::TestHarness,
    view: fn(TermId) -> View,
) -> (TermId, PaneId) {
    let ws = h.stoat.active_workspace_mut();
    let pane = ws.panes.focus();
    let term_id = insert_term_session(ws);
    ws.panes.pane_mut(pane).view = view(term_id);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::NewTab);

    h.stoat
        .handle_pty_notification(PtyNotification::TermExited {
            workspace: h.stoat.active_workspace,
            term_id,
        });
    (term_id, pane)
}

/// The parked tab keeps its tree, so a shell that exits there retires its pane
/// there, and a last pane shows an editor rather than the dead session.
#[test]
fn a_parked_terminal_pane_retires_when_its_shell_exits() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (term_id, pane) = exit_behind_a_new_tab(&mut h, View::Terminal);

    let ws = h.stoat.active_workspace();
    let parked = ws.tabs[0].parked.as_ref().expect("the first tab is parked");
    assert!(!ws.terms.contains_key(term_id), "session dropped on exit");
    assert!(
        matches!(parked.pane(pane).view, View::Editor(id) if ws.editors.contains_key(id)),
        "the parked pane shows a live editor",
    );
}

/// A pane that closes takes with it the file it covered, as a close in the
/// active tab does.
#[test]
fn a_parked_terminal_pane_beside_another_closes_when_its_shell_exits() {
    let mut h = stoat::test_harness::TestHarness::default();
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let editor_pane = ws.panes.focus();
    let term_pane = ws.panes.split(stoat::pane::Axis::Vertical);
    let View::Editor(covered) = view_lifecycle::scratch_editor_view(ws, executor) else {
        panic!("a scratch view should be an editor");
    };
    ws.panes.pane_mut(term_pane).prev_view = Some(View::Editor(covered));
    exit_behind_a_new_tab(&mut h, View::Terminal);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            ws.tabs[0].parked.as_ref().map(PaneTree::split_pane_ids),
            ws.editors.contains_key(covered),
        ),
        (Some(vec![editor_pane]), false),
        "the terminal pane closed in the parked tab, and the file it covered went too",
    );
}

/// An agent keeps its session and its last frame after the shell dies, in a
/// parked tab as in the active one, and its badge shows that it exited.
#[test]
fn a_parked_agent_keeps_its_session_and_shows_the_exit() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.active_workspace_mut().agent = Some(AgentStatus::new());
    let (term_id, _) = exit_behind_a_new_tab(&mut h, View::Agent);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            ws.terms.contains_key(term_id),
            ws.agent
                .as_ref()
                .and_then(AgentStatus::badge)
                .map(|badge| badge.label),
        ),
        (true, Some("claude \u{b7} exited".to_string())),
        "the session stays for its last frame, and the badge shows the exit",
    );
}

/// Only the focused window's layout is seated, so a shell that exits in
/// another window ends in a parked layout, where its pane retires as one in
/// a parked tab does.
#[test]
fn a_terminal_that_exits_in_a_parked_window_layout_closes_its_pane() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (term_id, kept) = park_a_terminal_in_the_w2_layout(&mut h, true);
    let workspace = h.stoat.active_workspace;

    let effect = h
        .stoat
        .handle_pty_notification(PtyNotification::TermExited { workspace, term_id });

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            effect,
            ws.terms.contains_key(term_id),
            ws.window_layouts["w2"].split_pane_ids(),
        ),
        (UpdateEffect::Redraw, false, vec![kept]),
        "the terminal pane should close in the parked window layout",
    );
}

/// A pane that closes takes the shell it covered only when no view shows it,
/// and another pane of its own parked layout counts.
#[test]
fn a_closed_window_layout_pane_keeps_a_covered_shell_its_layout_shows() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (term_id, kept) = park_a_terminal_in_the_w2_layout(&mut h, true);
    let workspace = h.stoat.active_workspace;
    let ws = h.stoat.active_workspace_mut();
    let shared = insert_term_session(ws);
    let layout = ws
        .window_layouts
        .get_mut("w2")
        .expect("the w2 layout is parked");
    let term_pane = layout.split_pane_ids()[1];
    layout.pane_mut(kept).view = View::Terminal(shared);
    layout.pane_mut(term_pane).prev_view = Some(View::Terminal(shared));

    h.stoat
        .handle_pty_notification(PtyNotification::TermExited { workspace, term_id });

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            ws.terms.contains_key(term_id),
            ws.terms.contains_key(shared),
            ws.window_layouts["w2"].split_pane_ids(),
        ),
        (false, true, vec![kept]),
        "the covered shell should stay while its layout's other pane shows it",
    );
}

/// A pane of a parked window layout takes along the file that its shell
/// covered, as a pane on the screen does.
#[test]
fn a_closed_window_layout_pane_takes_the_file_it_covered() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (term_id, kept) = park_a_terminal_in_the_w2_layout(&mut h, true);
    let executor = h.stoat.executor.clone();
    let workspace = h.stoat.active_workspace;
    let ws = h.stoat.active_workspace_mut();
    let View::Editor(covered) = view_lifecycle::scratch_editor_view(ws, executor) else {
        panic!("a scratch view should be an editor");
    };
    let layout = ws
        .window_layouts
        .get_mut("w2")
        .expect("the w2 layout is parked");
    let term_pane = layout.split_pane_ids()[1];
    layout.pane_mut(term_pane).prev_view = Some(View::Editor(covered));

    h.stoat
        .handle_pty_notification(PtyNotification::TermExited { workspace, term_id });

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            ws.editors.contains_key(covered),
            ws.window_layouts["w2"].split_pane_ids(),
        ),
        (false, vec![kept]),
        "the covered file should lose its editor with the pane",
    );
}

/// A last pane falls back to a scratch editor, which leaves a layout that a
/// save leaves out.
#[test]
fn the_last_pane_of_a_parked_window_layout_shows_a_scratch_editor_after_its_terminal_exits() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (term_id, _) = park_a_terminal_in_the_w2_layout(&mut h, false);
    let workspace = h.stoat.active_workspace;

    h.stoat
        .handle_pty_notification(PtyNotification::TermExited { workspace, term_id });

    let ws = h.stoat.active_workspace();
    let layout = &ws.window_layouts["w2"];
    assert_eq!(
        (
            ws.terms.contains_key(term_id),
            layout.pane_count(),
            ws.untouched_scratch_view(layout).is_some(),
        ),
        (false, 1, true),
        "the last pane should show an untouched scratch editor",
    );
}

/// A background session holds every window layout parked, so a shell that
/// exits in one retires its pane there.
#[test]
fn a_terminal_that_exits_in_a_background_sessions_window_layout_closes_its_pane() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (term_id, kept) = park_a_terminal_in_the_w2_layout(&mut h, true);
    let first = h.stoat.active_workspace;
    let other = h.create_workspace();
    action_handlers::workspace::switch_active_workspace(&mut h.stoat, other);

    let effect = h
        .stoat
        .handle_pty_notification(PtyNotification::TermExited {
            workspace: first,
            term_id,
        });

    assert_eq!(
        (
            effect,
            h.stoat.workspaces[first].window_layouts["w2"].split_pane_ids(),
        ),
        (UpdateEffect::None, vec![kept]),
        "the terminal pane should close in the background session's window layout",
    );
}

/// Seats the active workspace's layout for window `w2`, shows a fresh session
/// in its pane or, when `split`, in a split beside it, and parks the layout
/// again. Answers the session and the layout's first pane.
fn park_a_terminal_in_the_w2_layout(
    h: &mut stoat::test_harness::TestHarness,
    split: bool,
) -> (TermId, PaneId) {
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    ws.seat_layout(LayoutSlot::Window("w2".into()), &executor);
    let kept = ws.panes.focus();
    let term_pane = match split {
        true => ws.panes.split(stoat::pane::Axis::Vertical),
        false => kept,
    };

    let term_id = insert_term_session(ws);
    ws.panes.pane_mut(term_pane).view = View::Terminal(term_id);
    ws.seat_layout(LayoutSlot::Main, &executor);
    (term_id, kept)
}

// The server task needs a live reactor, so these never settle the
// scheduler. They count what was enqueued rather than run any of it, and
// the directory is a path nothing binds either way.
#[test]
fn agent_sockets_stay_unserved_without_the_production_flag() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat
        .set_agent_socket_dir("/stoat-test-never-served".into());
    let uid = h.stoat.active_workspace().uid();
    let idle = h.pending_runnables();

    assert!(h.stoat.serve_term_session(uid).is_ok());
    assert!(h.stoat.serve_term_session(uid).is_ok());

    assert_eq!(
        h.pending_runnables(),
        idle,
        "a socket directory alone names a socket, it does not bind one",
    );
    assert!(h.stoat.agent_servers.is_empty());
}

#[test]
fn a_workspaces_agent_socket_is_served_once() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat
        .set_agent_socket_dir("/stoat-test-never-served".into());
    h.stoat.set_serve_agent_sockets(true);
    let uid = h.stoat.active_workspace().uid();
    let idle = h.pending_runnables();

    assert!(h.stoat.serve_term_session(uid).is_ok());
    assert_eq!(h.pending_runnables(), idle + 1, "the socket is served");
    assert!(h.stoat.serve_term_session(uid).is_ok());

    assert_eq!(
        h.pending_runnables(),
        idle + 1,
        "every spawn calls this, so a repeat must not stack a second listener",
    );
    assert_eq!(h.stoat.agent_servers.keys().collect::<Vec<_>>(), vec![&uid],);
}

#[test]
fn a_dock_held_agent_survives_shell_exit() {
    use stoat::pane::{DockPanel, DockSide, DockVisibility};

    let mut h = stoat::test_harness::TestHarness::default();
    let ws = h.stoat.active_workspace_mut();
    let term_id = insert_term_session(ws);
    ws.docks.insert(DockPanel {
        view: View::Agent(term_id),
        side: DockSide::Right,
        visibility: DockVisibility::Hidden,
        default_width: 30,
        window: MAIN_WINDOW_NAME.to_owned(),
        area: Default::default(),
    });

    h.stoat
        .handle_pty_notification(PtyNotification::TermExited {
            workspace: h.stoat.active_workspace,
            term_id,
        });

    assert!(
        h.stoat.active_workspace().terms.contains_key(term_id),
        "an agent keeps its last frame wherever it is shown",
    );
}

#[test]
fn a_terminal_hidden_behind_a_buffer_retires_on_exit() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (pane, term_id) = {
        let ws = h.stoat.active_workspace_mut();
        let pane = ws.panes.focus();
        let term_id = insert_term_session(ws);
        // An `open` request that names the terminal leaves this state. The
        // buffer sits in front, and nothing shows the shell recorded behind it.
        ws.panes.pane_mut(pane).prev_view = Some(View::Terminal(term_id));
        (pane, term_id)
    };

    let effect = h
        .stoat
        .handle_pty_notification(PtyNotification::TermExited {
            workspace: h.stoat.active_workspace,
            term_id,
        });

    assert_eq!(
        effect,
        UpdateEffect::None,
        "nothing showed the shell, so nothing repaints",
    );
    let ws = h.stoat.active_workspace();
    assert!(
        !ws.terms.contains_key(term_id),
        "a hidden shell's session is not left behind",
    );
    assert!(
        ws.panes.pane(pane).prev_view.is_none(),
        "a dead shell is nothing to return to",
    );
}

/// Terminal ids repeat across workspaces, so a shell in a background workspace
/// feeds and retires its own session and repaints nothing.
#[test]
fn a_background_shell_lands_in_its_own_workspace() {
    let mut h = stoat::test_harness::TestHarness::default();
    let launch = h.stoat.active_workspace;
    let second = h.create_workspace();
    let ids = [launch, second].map(|id| {
        let ws = &mut h.stoat.workspaces[id];
        let term_id = insert_term_session(ws);
        let pane = ws.panes.focus();
        ws.panes.pane_mut(pane).view = View::Terminal(term_id);
        term_id
    });
    assert_eq!(ids[0], ids[1], "each workspace keys its first shell alike");
    let term_id = ids[0];
    h.set_active_workspace(second);

    let effect = h
        .stoat
        .handle_pty_notification(PtyNotification::TermOutput {
            workspace: launch,
            agent_id: term_id,
            data: b"from-a".to_vec(),
        });
    let texts = [launch, second].map(|id| h.stoat.workspaces[id].terms[term_id].term.text());
    assert_eq!(
        (effect, h.stoat.pty_dirty, texts),
        (
            UpdateEffect::None,
            false,
            ["from-a".to_owned(), String::new()]
        ),
        "the output feeds the launch shell and repaints nothing",
    );

    let effect = h
        .stoat
        .handle_pty_notification(PtyNotification::TermExited {
            workspace: launch,
            term_id,
        });
    let second_ws = &h.stoat.workspaces[second];
    let second_view = &second_ws.panes.pane(second_ws.panes.focus()).view;
    assert_eq!(
        (
            effect,
            h.stoat.workspaces[launch].terms.contains_key(term_id),
            second_ws.terms.contains_key(term_id),
            matches!(second_view, View::Terminal(id) if *id == term_id),
            h.stoat.active_workspace,
        ),
        (UpdateEffect::None, false, true, true, second),
        "the exit retires the launch shell and leaves the second workspace as it was",
    );
}

/// Run and Cmd ids repeat across workspaces too, so the exit of a Cmd in a
/// background workspace finishes its own block and repaints nothing.
#[test]
fn a_background_run_lands_in_its_own_workspace() {
    let mut h = stoat::test_harness::TestHarness::default();
    let launch = h.stoat.active_workspace;
    let second = h.create_workspace();
    let ids = [launch, second].map(|id| {
        h.set_active_workspace(id);
        let run_id = h.open_run();
        (run_id, h.submit_run("true").cmd)
    });
    assert_eq!(
        ids[0], ids[1],
        "each workspace keys its first run and its first Cmd alike"
    );
    let (run_id, cmd) = ids[0];

    let exited = |exit_status| PtyNotification::CmdExited {
        workspace: launch,
        cmd,
        run: 1,
        exit_status,
    };
    let effects = [
        h.stoat.handle_pty_notification(exited(Some(3))),
        h.stoat.handle_pty_notification(exited(Some(0))),
    ];
    let blocks = [launch, second].map(|id| {
        let ws = &h.stoat.workspaces[id];
        let block = ws.runs[run_id]
            .active_block(&ws.cmds)
            .expect("the submit opened a block");
        (block.finished, block.exit_status)
    });
    assert_eq!(
        (effects, h.stoat.pty_dirty, blocks),
        (
            [UpdateEffect::None; 2],
            false,
            [(true, Some(3)), (false, None)]
        ),
        "the launch run finishes with its own exit code, and nothing repaints",
    );
}

#[test]
fn hidden_term_output_advances_state_without_a_repaint() {
    use stoat::pane::{DockPanel, DockSide, DockVisibility};

    let mut h = stoat::test_harness::TestHarness::default();
    let ws = h.stoat.active_workspace_mut();
    let term_id = insert_term_session(ws);
    // Only a hidden dock shows the term, so no visible surface has it.
    ws.docks.insert(DockPanel {
        view: View::Terminal(term_id),
        side: DockSide::Right,
        visibility: DockVisibility::Hidden,
        default_width: 30,
        window: MAIN_WINDOW_NAME.to_owned(),
        area: Rect::new(0, 0, 0, 0),
    });

    let effect = h
        .stoat
        .handle_pty_notification(PtyNotification::TermOutput {
            workspace: h.stoat.active_workspace,
            agent_id: term_id,
            data: b"abc".to_vec(),
        });
    assert_eq!(
        effect,
        UpdateEffect::None,
        "a hidden term drives no repaint"
    );

    let cursor = h
        .stoat
        .active_workspace()
        .terms
        .get(term_id)
        .expect("term session")
        .term
        .cursor();
    assert_eq!(
        cursor.map(|c| c.col),
        Some(3),
        "the term still fed its bytes while hidden",
    );
}

#[test]
fn visible_term_output_paces_a_repaint_to_the_tick() {
    let mut h = stoat::test_harness::TestHarness::default();
    let ws = h.stoat.active_workspace_mut();
    let pane = ws.panes.focus();
    let term_id = insert_term_session(ws);
    ws.panes.pane_mut(pane).view = View::Terminal(term_id);

    // Rapid bursts each mark the frame dirty and repaint nothing on their own.
    for _ in 0..2 {
        let effect = h
            .stoat
            .handle_pty_notification(PtyNotification::TermOutput {
                workspace: h.stoat.active_workspace,
                agent_id: term_id,
                data: b"x".to_vec(),
            });
        assert_eq!(
            effect,
            UpdateEffect::None,
            "a visible term does not repaint per PTY chunk",
        );
    }
    assert!(h.stoat.pty_dirty, "the bursts marked the frame dirty");

    // The next tick coalesces them into one repaint and clears the flag.
    assert_eq!(
        h.stoat.frame_tick(0.016),
        UpdateEffect::Redraw,
        "the frame tick paints the accumulated output once",
    );
    assert!(!h.stoat.pty_dirty, "the tick cleared the dirty flag");
}

#[test]
fn an_idle_frame_tick_repaints_nothing() {
    let mut h = stoat::test_harness::TestHarness::default();
    assert_eq!(
        h.stoat.frame_tick(0.016),
        UpdateEffect::None,
        "a tick with no glide, build, or pty output repaints nothing",
    );
}

/// A fading reload flash repaints on every frame tick, the tick that drops it
/// included, so the wash clears. The tick after it repaints nothing.
#[test]
fn a_reload_flash_repaints_each_tick_until_it_clears() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat
        .active_workspace_mut()
        .reload_flashes
        .push(ReloadFlash {
            buffer: BufferId::new(0),
            spans: Vec::new(),
            age: 0.0,
        });

    assert_eq!(
        [0.3, 0.4, 0.1].map(|dt| h.stoat.frame_tick(dt)),
        [
            UpdateEffect::Redraw,
            UpdateEffect::Redraw,
            UpdateEffect::None
        ],
    );
}

/// A reveal flash keeps the frame timer running and repaints on every tick,
/// the tick that drops it included, so its mark clears. The tick after it
/// repaints nothing, and the timer stops.
#[test]
fn a_reveal_flash_repaints_each_tick_until_its_mark_clears() {
    let mut h = stoat::test_harness::TestHarness::default();
    app::focused_editor_mut(&mut h.stoat)
        .expect("a focused editor")
        .reveal_flashes
        .push(RevealFlash {
            rows: 0..1,
            age: 0.0,
        });

    let before = h.stoat.is_animating();
    let ticks = [0.5, 0.25, 0.25, 0.1].map(|dt| h.stoat.frame_tick(dt));
    assert_eq!(
        (before, ticks, h.stoat.is_animating()),
        (
            true,
            [
                UpdateEffect::Redraw,
                UpdateEffect::Redraw,
                UpdateEffect::Redraw,
                UpdateEffect::None
            ],
            false,
        ),
    );
}

#[test]
fn a_glide_tick_repaints_only_outside_stoatty() {
    assert_eq!(
        (wheel_glide_tick(false), wheel_glide_tick(true)),
        ((UpdateEffect::Redraw, true), (UpdateEffect::None, true)),
        "a plain terminal repaints mid-glide, and stoatty takes the glide on its pool"
    );
}

/// Arm a wheel glide in a 200-line file with the given `stoatty` flag and run
/// one frame tick. Returns the tick's effect and whether the glide still eases.
fn wheel_glide_tick(stoatty: bool) -> (UpdateEffect, bool) {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 12);
    let body: String = (0..200).map(|i| format!("line {i:03}\n")).collect();
    let path = h.write_file("long.rs", &body);
    h.open_file(&path);
    h.stoat.stoatty = stoatty;

    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = Some(10);
    for _ in 0..4 {
        editor_view::wheel_scroll(editor, true);
    }
    assert!(h.stoat.is_animating(), "the wheel armed a glide");

    (h.stoat.frame_tick(0.016), h.stoat.is_animating())
}

fn stoat_with_focused_term(
    make_view: fn(TermId) -> View,
) -> (Stoat, TermId, Arc<stoat::host::FakeTerminalSession>) {
    draw_type_at_full_cell();
    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let mut stoat = Stoat::new(scheduler.executor(), Settings::default(), PathBuf::new());

    let (term, fake) = fake_term_session(24, 80);
    let ws = stoat.active_workspace_mut();
    let focused = ws.panes.focus();
    let term_id = ws.terms.insert(term);
    ws.panes.pane_mut(focused).view = make_view(term_id);
    (stoat, term_id, fake)
}

fn stoat_with_focused_agent() -> (Stoat, TermId, Arc<stoat::host::FakeTerminalSession>) {
    stoat_with_focused_term(View::Agent)
}

fn compile_keymap(src: &str) -> Keymap {
    let (config, errors) = stoat_config::parse(src);
    assert!(errors.is_empty(), "parse errors: {errors:?}");
    Keymap::compile(&config.expect("config"))
}

#[test]
fn set_var_gates_a_binding() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.keymap = compile_keymap(
        r#"on key {
                x -> SetVar(sidebar, on);
                sidebar == "on" { j -> SetVar(pressed, yes); }
            }"#,
    );
    // The hints cache is keyed on state under a fixed keymap, so a new
    // keymap invalidates it.
    h.stoat.hints_cache = None;

    // `j` is inert until `x` sets the variable.
    h.stoat.handle_key(key(KeyCode::Char('j')));
    assert!(!h.stoat.user_vars.contains_key("pressed"));

    h.stoat.handle_key(key(KeyCode::Char('x')));
    h.stoat.handle_key(key(KeyCode::Char('j')));
    assert_eq!(
        h.stoat.user_vars.get("pressed"),
        Some(&StateValue::String("yes".into()))
    );
}

#[test]
fn set_var_collision_with_builtin_is_ignored() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.keymap = compile_keymap("on key { x -> SetVar(mode, hacked); }");
    h.stoat.hints_cache = None;

    h.stoat.handle_key(key(KeyCode::Char('x')));
    assert!(!h.stoat.user_vars.contains_key("mode"));
    assert_eq!(h.stoat.focused_mode(), "normal");
}

#[test]
fn hints_cache_reuses_rows_across_unchanged_frames() {
    let mut h = stoat::test_harness::TestHarness::default();
    // The `?` toggle forces the hints box in normal mode, so the main arm
    // populates the cache.
    h.stoat.key_hints_visible = true;
    let mut buf = Buffer::empty(h.stoat.size());

    h.stoat.paint_into(&mut buf, None);
    let key = h.stoat.hints_cache.as_ref().expect("cache populated").key;

    // A rebuild would drop this sentinel row. Reuse keeps it.
    h.stoat.hints_cache.as_mut().unwrap().rows.push(HintRow {
        keys: "SENTINEL".into(),
        action: "SENTINEL".into(),
        toggle: None,
        submenu: false,
    });

    h.stoat.paint_into(&mut buf, None);
    let cache = h.stoat.hints_cache.as_ref().expect("cache retained");
    assert_eq!(cache.key, key, "unchanged state keeps the same cache key");
    assert!(
        cache.rows.iter().any(|row| row.keys == "SENTINEL"),
        "an unchanged frame reuses the cached rows instead of rewalking",
    );
}

#[test]
fn the_git_chord_marks_its_toggles() {
    use stoat::{theme::scope, theme_colors::style_rgb};
    use stoatty_protocol::command::{Command, decode_stream};

    // The harness paints a stoatty frame, where the mark is a text run the
    // text snapshot does not show, so the glyph checks run on the fallback
    // frame.
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.stoatty = false;
    // Wide enough that the box's columns of eight keep every label whole.
    h.resize(200, 24);
    // The follow toggle binds only inside a repository.
    h.stage_review_scenario("/repo", &[("a.rs", "a\n", "b\n")]);
    h.type_keys("space h");
    assert!(
        h.rendered_text().contains("f\u{25cb}  follow every change"),
        "follow starts off: {}",
        h.rendered_text(),
    );

    h.stoat.follow_changes = true;
    h.snapshot();
    assert!(
        h.rendered_text().contains("f\u{25cf}  follow every change"),
        "a flip repaints the cached rows: {}",
        h.rendered_text(),
    );

    h.stoat.stoatty = true;
    let mut buf = Buffer::empty(h.stoat.size());
    h.stoat.paint_into(&mut buf, None);
    let rgb = |name| style_rgb(h.stoat.theme.get(name).fg).expect("the theme colors the mark");
    let (active, inactive) = (rgb(scope::UI_TOGGLE_ACTIVE), rgb(scope::UI_TOGGLE_INACTIVE));
    let (on, off) = ("\u{25cf}", "\u{25cb}");
    let marks: Vec<(String, [u8; 3])> = decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|command| match command {
            Command::TextRun(run) if run.text == on || run.text == off => {
                Some((run.text, run.color))
            },
            _ => None,
        })
        .collect();
    assert_eq!(
        marks,
        [
            (on.to_string(), active),
            (off.to_string(), inactive),
            (on.to_string(), active),
            (off.to_string(), inactive),
        ],
        "f and c are on, and a and R are off",
    );
}

#[test]
fn the_hints_box_of_a_terminal_lists_only_the_keys_it_takes_from_the_child() {
    let mut h = stoat::test_harness::TestHarness::default();
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);
    h.stoat.key_hints_visible = true;
    let mut buf = Buffer::empty(h.stoat.size());

    h.stoat.paint_into(&mut buf, None);

    let keys: Vec<&str> = h
        .stoat
        .hints_cache
        .as_ref()
        .expect("the toggle shows the box over a terminal")
        .rows
        .iter()
        .map(|row| row.keys.as_str())
        .collect();
    assert_eq!(
        keys,
        ["C-a", "C-?", "C-:, C-;", "C-+", "C-_", "S-PgUp", "S-PgDn"],
        "a terminal at rest lists only the keys it takes from its child"
    );
}

#[test]
fn shift_page_up_in_a_terminal_pane_walks_a_viewport_of_history() {
    let (mut stoat, term_id, fake) = stoat_with_focused_term(View::Terminal);
    let lines: Vec<String> = (0..200).map(|i| format!("l{i}")).collect();
    stoat.active_workspace_mut().terms[term_id]
        .term
        .feed(lines.join("\r\n").as_bytes());
    let rows = stoat.active_workspace().terms[term_id].term.rows();
    let offset = |stoat: &Stoat| {
        stoat.active_workspace().terms[term_id]
            .term
            .display_offset()
    };
    let shift = |code| KeyEvent::new(code, KeyModifiers::SHIFT);

    stoat.handle_key(shift(KeyCode::PageUp));
    assert_eq!(
        (offset(&stoat), fake.sent_bytes()),
        (rows, Vec::<Vec<u8>>::new()),
        "a page up walks one viewport back and sends the child nothing",
    );

    stoat.handle_key(shift(KeyCode::PageDown));
    assert_eq!(offset(&stoat), 0, "a page down returns to the live screen");

    stoat.handle_key(shift(KeyCode::PageUp));
    stoat.handle_key(key(KeyCode::Char('x')));
    assert_eq!(
        (offset(&stoat), fake.sent_bytes()),
        (0, vec![b"x".to_vec()]),
        "a key to the child returns the view to the live screen",
    );
}

#[test]
fn select_mode_auto_shows_no_hints_box() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.keymap = compile_keymap(
        r#"on key {
                Ctrl-? -> ToggleKeyHints();
                mode == normal { v -> SetMode(select); }
                mode == select {
                    h -> ExtendLeft();
                    z -> SetMode(select_z);
                    Escape -> SetMode(normal);
                }
                mode == select_z { z -> [AlignViewCenter(), SetMode(select)]; }
            }"#,
    );
    h.stoat.hints_cache = None;
    let mut buf = Buffer::empty(h.stoat.size());
    let hint_keys = |stoat: &Stoat| -> Vec<String> {
        let rows = &stoat.hints_cache.as_ref().expect("the box paints").rows;
        rows.iter().map(|row| row.keys.clone()).collect()
    };

    h.stoat.handle_key(key(KeyCode::Char('v')));
    assert_eq!(h.stoat.focused_mode(), "select");
    h.stoat.paint_into(&mut buf, None);
    assert!(
        h.stoat.hints_cache.is_none(),
        "select mode auto-shows no box"
    );

    // `Escape` enters a primary mode, `h` is a plain editor key, and the root
    // toggle is unguarded, so the chord entry is all that stays.
    h.stoat.key_hints_visible = true;
    h.stoat.paint_into(&mut buf, None);
    assert_eq!(
        hint_keys(&h.stoat),
        ["z"],
        "the forced box lists only the chord entry"
    );

    h.stoat.key_hints_visible = false;
    h.stoat.handle_key(key(KeyCode::Char('z')));
    assert_eq!(h.stoat.focused_mode(), "select_z");
    h.stoat.paint_into(&mut buf, None);
    let mut keys = hint_keys(&h.stoat);
    keys.sort();
    assert_eq!(
        keys,
        ["z"],
        "a select chord sub-mode still auto-shows its box, of its own keys alone"
    );
}

/// Paint a whole frame and return the APC scene it built.
///
/// Read before any flush, so the decoration lane still holds this frame
/// rather than the one before it. Handed back as text because the scene is
/// ASCII throughout, and a mismatch between two of them reads as commands
/// rather than as a pair of byte arrays.
fn frame_scene(stoat: &mut Stoat) -> String {
    let mut buf = Buffer::empty(stoat.size());
    stoat.paint_into(&mut buf, None);
    String::from_utf8_lossy(&stoat.surface.apc_scene.all_bytes()).into_owned()
}

/// The same paint with every spliceable frame dropped, which is the scene a
/// full encode writes with nothing to splice.
fn cold_frame_scene(stoat: &mut Stoat) -> String {
    for editor in stoat.active_workspace_mut().editors.values_mut() {
        editor.gutter_geometry_cache = None;
        editor.status_scene_cache = Default::default();
    }
    frame_scene(stoat)
}

/// The gutter and the status bar each splice the APC frame they last
/// emitted, so a repaint is only correct while the spliced bytes are the
/// bytes a full encode writes. Checked at rest, where every frame splices,
/// and after a cursor move, which re-encodes both.
#[test]
fn a_repaint_splices_the_scene_a_full_encode_writes() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.stoatty = true;

    let root = PathBuf::from("/scene-memo");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"alpha\nbravo\ncharlie\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    frame_scene(&mut h.stoat);
    let spliced = frame_scene(&mut h.stoat);

    assert!(!spliced.is_empty(), "a live scene carries the frame");
    assert_eq!(
        spliced,
        cold_frame_scene(&mut h.stoat),
        "an unchanged repaint splices the scene a full encode writes",
    );

    action_handlers::dispatch(&mut h.stoat, &stoat_action::MoveDown);
    let moved = frame_scene(&mut h.stoat);

    assert_ne!(moved, spliced, "the moved cursor changes the frame");
    assert_eq!(
        moved,
        cold_frame_scene(&mut h.stoat),
        "a cursor move re-encodes instead of splicing the frame it cached",
    );
}

#[test]
fn workspace_picker_binding_is_rebindable() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.keymap =
        compile_keymap("on key { modal == workspace_picker { Ctrl-x -> CancelPromptInput(); } }");
    h.stoat.hints_cache = None;

    action_handlers::dispatch(&mut h.stoat, &stoat_action::SwitchWorkspace);
    assert!(h.stoat.workspace_picker.is_some());

    // The picker's filter input is in insert mode, so a printable key would
    // type rather than route. `Ctrl-x` is non-printable and not a default
    // picker binding, so closing on it proves the `modal == workspace_picker`
    // block drives the picker, not hardcoded dispatch.
    h.stoat.handle_key(ctrl('x'));
    assert!(h.stoat.workspace_picker.is_none());
}

/// The picker-level completion logic is unit-tested in `workspace_picker`.
/// This covers the wiring that unit test cannot see. Tab has to route
/// through the default keymap to the handler at all, rather than falling
/// through to the insert-mode `SmartTab` and indenting the filter input.
#[test]
fn tab_completes_the_highlighted_workspace_into_the_filter() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.active_workspace_mut().name = "alpha".into();

    action_handlers::dispatch(&mut h.stoat, &stoat_action::SwitchWorkspace);
    let _ = h.snapshot();

    h.type_keys("tab");
    let _ = h.snapshot();

    let picker = h.stoat.workspace_picker.as_ref().expect("picker open");
    assert_eq!(
        picker.input.text(h.stoat.active_workspace()),
        "alpha",
        "Tab completes the highlighted workspace name into the filter input"
    );
}

#[test]
fn modal_over_a_target_keeps_the_target_mode() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.set_focused_mode("select".into());
    assert_eq!(h.stoat.focused_mode(), "select");

    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCommandPalette);
    assert_eq!(
        h.stoat.focused_mode(),
        "insert",
        "the palette input carries its own mode, not the target's"
    );

    h.stoat.handle_key(ctrl('c'));
    assert_eq!(
        h.stoat.focused_mode(),
        "select",
        "closing the modal leaves the underlying target's mode untouched"
    );
}

#[test]
fn editor_pane_modes_are_independent_across_focus() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.type_action("SplitRight()");
    h.stoat.set_focused_mode("insert".into());
    assert_eq!(h.stoat.focused_mode(), "insert");

    action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusLeft);
    assert_eq!(
        h.stoat.focused_mode(),
        "normal",
        "the other pane keeps its own mode across the focus switch"
    );

    action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusRight);
    assert_eq!(
        h.stoat.focused_mode(),
        "insert",
        "returning focus restores the pane's own mode"
    );
}

#[test]
fn focused_term_pane_routes_keys_to_pty() {
    let (mut stoat, _id, fake) = stoat_with_focused_agent();

    assert_eq!(
        stoat.handle_key(key(KeyCode::Char('h'))),
        UpdateEffect::None
    );
    stoat.handle_key(key(KeyCode::Char('i')));
    stoat.handle_key(key(KeyCode::Enter));
    stoat.handle_key(ctrl('d'));
    stoat.handle_key(ctrl('w'));

    assert_eq!(
        fake.sent_bytes(),
        vec![
            b"h".to_vec(),
            b"i".to_vec(),
            vec![b'\r'],
            vec![0x04],
            vec![0x17]
        ],
    );
    assert_eq!(
        stoat.focused_mode(),
        "normal",
        "Ctrl-W passes through and switches no mode"
    );
}

#[test]
fn focused_terminal_pane_routes_keys_to_pty() {
    let (mut stoat, _id, fake) = stoat_with_focused_term(View::Terminal);

    stoat.handle_key(key(KeyCode::Char('l')));
    stoat.handle_key(key(KeyCode::Char('s')));
    stoat.handle_key(key(KeyCode::Enter));

    assert_eq!(
        fake.sent_bytes(),
        vec![b"l".to_vec(), b"s".to_vec(), vec![b'\r']],
    );
    assert_eq!(stoat.focused_mode(), "normal");
}

/// Plain PageDown belongs to the child, and the cursor keys follow the
/// child's own application cursor mode.
#[test]
fn a_terminal_pane_sends_keys_as_its_child_asked() {
    let (mut stoat, term_id, fake) = stoat_with_focused_term(View::Terminal);

    stoat.handle_key(key(KeyCode::PageDown));
    stoat
        .active_workspace_mut()
        .terms
        .get_mut(term_id)
        .expect("the pane's session")
        .term
        .feed(b"\x1b[?1h");
    stoat.handle_key(key(KeyCode::Up));

    assert_eq!(
        fake.sent_bytes(),
        vec![b"\x1b[6~".to_vec(), b"\x1bOA".to_vec()],
        "PageDown, then Up in its application-mode form",
    );
}

#[test]
fn focused_term_pane_sends_interrupt_on_ctrl_c() {
    let (mut stoat, _id, fake) = stoat_with_focused_agent();

    let effect = stoat.handle_key(ctrl('c'));

    assert_eq!(effect, UpdateEffect::None);
    assert_eq!(stoat.focused_mode(), "normal");
    assert_eq!(fake.sent_bytes(), vec![vec![0x03]]);
}

#[test]
fn ctrl_a_in_a_terminal_enters_the_prefix_and_sends_nothing() {
    for make_view in [View::Terminal, View::Agent] {
        let (mut stoat, _id, fake) = stoat_with_focused_term(make_view);

        stoat.handle_key(ctrl('a'));

        assert_eq!(
            (stoat.focused_mode().to_string(), fake.sent_bytes()),
            ("prefix".to_string(), Vec::<Vec<u8>>::new()),
            "Ctrl-a opens the tab prefix and never reaches the child",
        );
    }
}

#[test]
fn a_terminal_sends_the_keys_that_normal_mode_binds_to_its_child() {
    let (mut stoat, _id, fake) = stoat_with_focused_term(View::Terminal);

    stoat.handle_key(key(KeyCode::Tab));
    stoat.handle_key(ctrl('u'));
    stoat.handle_key(ctrl('s'));

    assert_eq!(
        (stoat.focused_mode(), fake.sent_bytes()),
        ("normal", vec![vec![b'\t'], vec![0x15], vec![0x13]]),
        "an editor binding of the same key does not take it from the child",
    );
}

#[test]
fn ctrl_a_escape_returns_a_terminal_to_rest() {
    for make_view in [View::Terminal, View::Agent] {
        let (mut stoat, _id, fake) = stoat_with_focused_term(make_view);

        stoat.handle_key(ctrl('a'));
        stoat.handle_key(key(KeyCode::Esc));
        stoat.handle_key(key(KeyCode::Char('x')));

        assert_eq!(
            (stoat.focused_mode(), fake.sent_bytes()),
            ("normal", vec![b"x".to_vec()]),
            "Escape leaves the prefix, and the next key reaches the child",
        );
    }
}

#[test]
fn ctrl_a_ctrl_a_from_a_terminal_toggles_the_tab_and_back() {
    let mut h = stoat::test_harness::TestHarness::default();
    action_handlers::dispatch(&mut h.stoat, &stoat_action::NewTab);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);

    h.stoat.update(Event::Key(ctrl('a')));
    h.stoat.update(Event::Key(ctrl('a')));
    assert_eq!(
        (
            h.stoat.active_workspace().active_tab,
            h.fake_terminal().sent_bytes()
        ),
        (0, Vec::<Vec<u8>>::new()),
        "Ctrl-a Ctrl-a leaves the terminal's tab and sends it nothing",
    );

    h.stoat.update(Event::Key(ctrl('a')));
    h.stoat.update(Event::Key(ctrl('a')));
    h.stoat.update(Event::Key(key(KeyCode::Char('x'))));
    assert_eq!(
        (
            h.stoat.active_workspace().active_tab,
            h.fake_terminal().sent_bytes()
        ),
        (1, vec![b"x".to_vec()]),
        "the toggle back lands on the terminal, which takes the next key",
    );
}

#[test]
fn the_quit_prompt_keeps_the_keys_from_the_terminal_behind_it() {
    let (mut stoat, _id, fake) = stoat_with_focused_term(View::Terminal);
    stoat.quit_all_confirm = Some(QuitAllConfirm::new(&[], Path::new("/")));

    stoat.handle_key(key(KeyCode::Char('x')));

    assert!(
        fake.sent_bytes().is_empty(),
        "the open prompt takes the key, not the terminal behind it",
    );
}

#[test]
fn escape_in_a_terminal_or_agent_pane_reaches_the_child() {
    for make_view in [View::Terminal, View::Agent] {
        let (mut stoat, _id, fake) = stoat_with_focused_term(make_view);

        let effect = stoat.handle_key(key(KeyCode::Esc));

        assert_eq!(
            (effect, stoat.focused_mode().to_string(), fake.sent_bytes()),
            (UpdateEffect::None, "normal".to_string(), vec![vec![0x1b]]),
            "Escape is a key like any other for the child",
        );
    }
}

#[test]
fn ctrl_question_in_a_terminal_toggles_the_hints_and_sends_nothing() {
    for make_view in [View::Terminal, View::Agent] {
        let (mut stoat, _id, fake) = stoat_with_focused_term(make_view);

        stoat.handle_key(ctrl('?'));

        assert_eq!(
            (
                stoat.key_hints_visible,
                stoat.focused_mode().to_string(),
                fake.sent_bytes()
            ),
            (true, "normal".to_string(), Vec::<Vec<u8>>::new()),
            "Ctrl-? shows the hints and never reaches the child",
        );
    }
}

#[test]
fn ctrl_colon_and_ctrl_semicolon_in_a_terminal_open_the_palette_and_send_nothing() {
    for make_view in [View::Terminal, View::Agent] {
        for c in [':', ';'] {
            let (mut stoat, _id, fake) = stoat_with_focused_term(make_view);

            stoat.handle_key(ctrl(c));

            assert_eq!(
                (stoat.command_palette.is_some(), fake.sent_bytes()),
                (true, Vec::<Vec<u8>>::new()),
                "Ctrl-{c} opens the palette and never reaches the child",
            );
        }
    }
}

#[test]
fn a_terminal_opens_with_its_keys_on_the_child() {
    let mut h = stoat::test_harness::TestHarness::default();

    action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);
    assert_eq!(
        h.stoat.focused_mode(),
        "normal",
        "an opened terminal rests in normal mode",
    );

    h.stoat.update(Event::Key(key(KeyCode::Char('x'))));
    assert_eq!(
        h.fake_terminal().sent_bytes(),
        vec![b"x".to_vec()],
        "the first keystroke reaches the shell without pressing i",
    );
}

#[test]
fn a_terminal_takes_keys_again_when_focus_returns() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (_, term_pane) = split_editor_and_terminal(&mut h);
    assert_eq!(term_mode(&h.stoat, term_pane), "normal");

    h.type_action("FocusRight()");
    h.stoat.update(Event::Key(key(KeyCode::Char('x'))));

    assert_eq!(
        (
            h.stoat.active_workspace().panes.focus(),
            h.fake_terminal().sent_bytes()
        ),
        (term_pane, vec![b"x".to_vec()]),
        "the terminal takes the first key after focus comes back",
    );
}

/// The input mode of the terminal shown in `pane`.
fn term_mode(stoat: &Stoat, pane: PaneId) -> String {
    let ws = stoat.active_workspace();
    match ws.panes.pane(pane).view {
        View::Terminal(id) => ws.terms[id].mode.clone(),
        ref other => panic!("pane shows {other:?}, not a terminal"),
    }
}

/// The input mode of the editor shown in `pane`.
fn editor_mode(stoat: &Stoat, pane: PaneId) -> String {
    let ws = stoat.active_workspace();
    match ws.panes.pane(pane).view {
        View::Editor(id) => ws.editors[id].mode.clone(),
        ref other => panic!("pane shows {other:?}, not an editor"),
    }
}

/// A two-pane split with an editor on the left and a terminal on the right,
/// focus left on the editor. Returns the two pane ids.
fn split_editor_and_terminal(h: &mut stoat::test_harness::TestHarness) -> (PaneId, PaneId) {
    h.type_action("SplitRight()");
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);
    let term_pane = h.stoat.active_workspace().panes.focus();
    action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusLeft);
    (h.stoat.active_workspace().panes.focus(), term_pane)
}

#[test]
fn a_click_into_a_terminal_or_agent_pane_gives_it_the_keys() {
    for make_view in [View::Terminal, View::Agent] {
        let mut h = stoat::test_harness::TestHarness::default();
        let (term_pane, term_id) = {
            let ws = h.stoat.active_workspace_mut();
            let editor_pane = ws.panes.focus();
            let term_pane = ws.panes.split(stoat::pane::Axis::Vertical);
            let term_id = insert_term_session(ws);
            ws.panes.pane_mut(term_pane).view = make_view(term_id);
            ws.panes.set_focus(editor_pane);
            ws.panes.pane_mut(editor_pane).area = Rect::new(0, 0, 40, 24);
            ws.panes.pane_mut(term_pane).area = Rect::new(40, 0, 40, 24);
            (term_pane, term_id)
        };

        h.stoat
            .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 50, 5));

        assert_eq!(
            (
                h.stoat.active_workspace().panes.focus(),
                h.stoat.term_input_target()
            ),
            (term_pane, Some(term_id)),
            "the click focuses the pane, and its keys go to the child",
        );
    }
}

#[test]
fn ctrl_a_ctrl_e_and_a_digit_pick_a_pane_from_a_terminal() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (editor_pane, term_pane) = split_editor_and_terminal(&mut h);
    h.type_action("FocusRight()");

    h.stoat.update(Event::Key(ctrl('a')));
    h.stoat.update(Event::Key(ctrl('e')));
    assert_eq!(
        term_mode(&h.stoat, term_pane),
        "space_pane_display",
        "Ctrl-a Ctrl-e shows the pane numbers from a terminal",
    );

    h.stoat.update(Event::Key(key(KeyCode::Char('1'))));
    assert_eq!(
        (
            h.stoat.active_workspace().panes.focus(),
            term_mode(&h.stoat, term_pane),
            h.fake_terminal().sent_bytes()
        ),
        (editor_pane, "normal".to_string(), Vec::<Vec<u8>>::new()),
        "the digit focuses the editor, and the terminal it left rests",
    );

    h.type_action("FocusRight()");
    h.stoat.update(Event::Key(key(KeyCode::Char('x'))));
    assert_eq!(
        h.fake_terminal().sent_bytes(),
        vec![b"x".to_vec()],
        "the terminal takes its keys again when focus returns",
    );
}

/// The scratch editor split in two, with click areas set and focus on the
/// left. Returns the left and right pane ids.
fn split_editor_pair(h: &mut stoat::test_harness::TestHarness) -> (PaneId, PaneId) {
    h.type_action("SplitRight()");
    let right = h.stoat.active_workspace().panes.focus();
    h.type_action("FocusLeft()");
    let ws = h.stoat.active_workspace_mut();
    let left = ws.panes.focus();
    ws.panes.pane_mut(left).area = Rect::new(0, 0, 40, 24);
    ws.panes.pane_mut(right).area = Rect::new(40, 0, 40, 24);
    (left, right)
}

fn click(h: &mut stoat::test_harness::TestHarness, column: u16, row: u16) {
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        column,
        row,
    ));
}

/// Put the mode `mode_of` reaches into a chord, click into the right pane of
/// a [`split_editor_pair`], and read the mode again.
fn mode_after_click_away(
    h: &mut stoat::test_harness::TestHarness,
    mode_of: impl Fn(&mut Workspace) -> &mut String,
) -> String {
    *mode_of(h.stoat.active_workspace_mut()) = "space_pane_display".into();
    click(h, 45, 5);
    mode_of(h.stoat.active_workspace_mut()).clone()
}

#[test]
fn a_digit_pick_rests_the_editor_pane_it_left() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (left, right) = split_editor_pair(&mut h);
    h.stoat.update(Event::Key(ctrl('a')));
    h.stoat.update(Event::Key(ctrl('e')));
    assert_eq!(editor_mode(&h.stoat, left), "space_pane_display");

    h.stoat.update(Event::Key(key(KeyCode::Char('2'))));
    assert_eq!(
        (
            h.stoat.active_workspace().panes.focus(),
            editor_mode(&h.stoat, left)
        ),
        (right, "normal".to_string()),
        "the digit focuses the right pane, and the editor it left rests",
    );

    h.type_action("FocusLeft()");
    assert_eq!(
        h.stoat.focused_mode(),
        "normal",
        "the badges stay gone when focus returns",
    );
}

/// A focus move to another window rests the pane it left, though the first
/// pane of each window's layout carries the same id.
#[test]
fn a_focus_move_to_another_window_rests_the_pane_it_left() {
    let mut h = stoat::test_harness::TestHarness::default();
    let w = h.open_window("left", 40, 10);
    h.stoat.focus_window(MAIN_WINDOW);
    let workspace = h.stoat.active_workspace;
    let pane = h.stoat.active_workspace().panes.focus();
    let rest = |stoat: &mut Stoat| {
        stoat.rest_left_pane(workspace, MAIN_WINDOW, FocusTarget::SplitPane, pane);
    };

    h.stoat.set_focused_mode("space_pane_display".into());
    rest(&mut h.stoat);
    let stayed = h.stoat.focused_mode().to_string();

    h.stoat.focus_window(w);
    rest(&mut h.stoat);
    h.stoat.focus_window(MAIN_WINDOW);
    let left = h.stoat.focused_mode().to_string();

    assert_eq!(
        (stayed, left),
        ("space_pane_display".to_string(), "normal".to_string()),
        "the pane should rest once the focus leaves its window",
    );
}

#[test]
fn a_click_into_another_pane_rests_the_editor_picker() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (left, _) = split_editor_pair(&mut h);
    h.stoat.update(Event::Key(ctrl('a')));
    h.stoat.update(Event::Key(ctrl('e')));
    click(&mut h, 45, 5);
    let rested = editor_mode(&h.stoat, left);
    click(&mut h, 5, 5);
    assert_eq!(
        (rested.as_str(), h.stoat.focused_mode()),
        ("normal", "normal"),
    );
}

/// Insert and select are modes the reader works in, not chords, so they wait
/// for focus to come back.
#[test]
fn insert_mode_survives_a_click_into_another_pane() {
    let mut h = stoat::test_harness::TestHarness::default();
    split_editor_pair(&mut h);
    h.stoat.update(Event::Key(key(KeyCode::Char('i'))));
    click(&mut h, 45, 5);
    click(&mut h, 5, 5);
    assert_eq!(h.stoat.focused_mode(), "insert");
}

/// A pinned chord is a hold the reader asked for, so it waits for focus to
/// come back.
#[test]
fn a_pinned_chord_survives_a_click_into_another_pane() {
    let mut h = stoat::test_harness::TestHarness::default();
    split_editor_pair(&mut h);
    for c in [' ', 'g', 'g'] {
        h.stoat.update(Event::Key(key(KeyCode::Char(c))));
    }
    click(&mut h, 45, 5);
    click(&mut h, 5, 5);
    assert_eq!(h.stoat.focused_mode(), "space_goto");
}

/// A run pane, a commits pane, a changes view pane, and a docked terminal end
/// their chords on a focus move the way an editor pane does.
#[test]
fn a_click_away_rests_a_run_commits_diff_changes_or_docked_view() {
    let mut run = stoat::test_harness::TestHarness::default();
    let (left, _) = split_editor_pair(&mut run);
    let run_editor = {
        let exec = run.stoat.executor.clone();
        let ws = run.stoat.active_workspace_mut();
        let state = stoat::run::RunState::new(ws, exec);
        let editor = state.input.editor_id;
        let id = ws.runs.insert(state);
        ws.panes.pane_mut(left).view = View::Run(id);
        editor
    };

    let mut commits = stoat::test_harness::TestHarness::default();
    let (left, _) = split_editor_pair(&mut commits);
    let list = {
        commits.fake_git().add_repo("/work");
        let repo = commits
            .stoat
            .git_host
            .discover(Path::new("/work"))
            .expect("the repo was just added");
        let ws = commits.stoat.active_workspace_mut();
        let id = ws
            .commit_lists
            .insert(CommitListState::new(PathBuf::from("/work"), repo, 0));
        ws.panes.pane_mut(left).view = View::Commits(id);
        id
    };

    // A changes view's mode is its focused excerpt's, so the left editor turns
    // into the one excerpt of a changes view over the pane.
    let mut diff_changes = stoat::test_harness::TestHarness::default();
    let (left, _) = split_editor_pair(&mut diff_changes);
    let excerpt_editor = {
        let ws = diff_changes.stoat.active_workspace_mut();
        let View::Editor(editor_id) = ws.panes.pane(left).view else {
            panic!("the left pane shows an editor");
        };
        let excerpt = Excerpt {
            buffer_id: ws.editors[editor_id].buffer_id,
            editor_id,
            rel_path: "a.txt".into(),
            folded_version: Some(1),
            folded_syntax: None,
            scope_row: None,
            top: 0,
            owns_buffer: false,
            cut_text: 0,
            cursor_held: false,
            reloaded: false,
            revealed: Vec::new(),
            empty: false,
            conflicts: 0,
            collapsed: false,
        };
        let id = ws.diff_changes_views.insert(DiffChangesState {
            excerpts: vec![excerpt],
            ..DiffChangesState::default()
        });
        ws.panes.pane_mut(left).view = View::DiffChanges(id);
        editor_id
    };

    let mut dock = stoat::test_harness::TestHarness::default();
    split_editor_pair(&mut dock);
    let term = {
        let ws = dock.stoat.active_workspace_mut();
        let term = insert_term_session(ws);
        let id = ws.docks.insert(DockPanel {
            view: View::Terminal(term),
            side: DockSide::Right,
            visibility: DockVisibility::Hidden,
            default_width: 30,
            window: MAIN_WINDOW_NAME.to_owned(),
            area: Default::default(),
        });
        ws.focus = FocusTarget::Dock(id);
        term
    };

    assert_eq!(
        [
            mode_after_click_away(&mut run, |ws| &mut ws.editors[run_editor].mode),
            mode_after_click_away(&mut commits, |ws| &mut ws.commit_lists[list].mode),
            mode_after_click_away(&mut diff_changes, |ws| &mut ws.editors[excerpt_editor].mode),
            mode_after_click_away(&mut dock, |ws| &mut ws.terms[term].mode),
        ],
        ["normal"; 4],
    );
}

#[test]
fn a_split_from_a_terminal_opens_a_fresh_shell() {
    let mut h = stoat::test_harness::TestHarness::default();
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);
    let source = h.stoat.active_workspace().panes.focus();
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitDown);

    let ws = h.stoat.active_workspace();
    let split = ws.panes.focus();
    let (View::Terminal(source_term), View::Terminal(split_term)) =
        (&ws.panes.pane(source).view, &ws.panes.pane(split).view)
    else {
        panic!("both panes show a terminal");
    };
    assert_eq!(
        (
            h.fake_terminal_host().spawns().len(),
            split != source,
            source_term != split_term
        ),
        (2, true, true),
        "the split pane takes focus and a shell of its own",
    );
}

#[test]
fn a_split_from_an_agent_opens_a_plain_shell() {
    let mut h = stoat::test_harness::TestHarness::default();
    {
        let ws = h.stoat.active_workspace_mut();
        let focused = ws.panes.focus();
        let agent = insert_term_session(ws);
        ws.panes.pane_mut(focused).view = View::Agent(agent);
    }
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitDown);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            matches!(ws.panes.pane(ws.panes.focus()).view, View::Terminal(_)),
            h.fake_terminal_host().spawns().len()
        ),
        (true, 1),
        "the split from an agent pane runs a plain shell",
    );
}

#[test]
fn ctrl_a_ctrl_v_from_a_terminal_splits_into_a_fresh_shell() {
    let mut h = stoat::test_harness::TestHarness::default();
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);
    let source = h.stoat.active_workspace().panes.focus();

    h.stoat.update(Event::Key(ctrl('a')));
    h.stoat.update(Event::Key(ctrl('v')));

    let split = h.stoat.active_workspace().panes.focus();
    assert_eq!(
        (
            h.fake_terminal_host().spawns().len(),
            h.stoat.active_workspace().panes.split_panes().count(),
            split != source,
            term_mode(&h.stoat, source),
            term_mode(&h.stoat, split),
            h.fake_terminal().sent_bytes()
        ),
        (
            2,
            2,
            true,
            "normal".to_string(),
            "normal".to_string(),
            Vec::<Vec<u8>>::new()
        ),
        "the chord splits into a fresh shell, and neither pane keeps the chord or sends a key",
    );
}

#[test]
fn ctrl_a_h_from_a_terminal_focuses_the_editor_and_rests_the_terminal() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (editor_pane, term_pane) = split_editor_and_terminal(&mut h);
    h.type_action("FocusRight()");

    h.stoat.update(Event::Key(ctrl('a')));
    h.stoat.update(Event::Key(key(KeyCode::Char('h'))));
    assert_eq!(
        (
            h.stoat.active_workspace().panes.focus(),
            term_mode(&h.stoat, term_pane),
            h.fake_terminal().sent_bytes()
        ),
        (editor_pane, "normal".to_string(), Vec::<Vec<u8>>::new()),
        "Ctrl-a h focuses the editor, and the terminal it left rests",
    );

    h.stoat.update(Event::Key(ctrl('a')));
    h.stoat.update(Event::Key(ctrl('w')));
    h.stoat.update(Event::Key(key(KeyCode::Char('x'))));
    assert_eq!(
        (
            h.stoat.active_workspace().panes.focus(),
            h.fake_terminal().sent_bytes()
        ),
        (term_pane, vec![b"x".to_vec()]),
        "Ctrl-a Ctrl-w from the editor focuses the terminal, and its keys reach the child",
    );
}

#[test]
fn ctrl_a_e_x_from_a_terminal_closes_its_pane() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (editor_pane, _) = split_editor_and_terminal(&mut h);
    h.type_action("FocusRight()");

    h.stoat.update(Event::Key(ctrl('a')));
    h.stoat.update(Event::Key(key(KeyCode::Char('e'))));
    h.stoat.update(Event::Key(key(KeyCode::Char('x'))));

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            ws.panes.split_panes().count(),
            ws.panes.focus(),
            h.fake_terminal().sent_bytes()
        ),
        (1, editor_pane, Vec::<Vec<u8>>::new()),
        "Ctrl-a e x closes the terminal's pane, and no key reaches the child",
    );
}

#[test]
fn a_click_away_in_the_middle_of_a_chord_leaves_the_terminal_at_rest() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (editor_pane, term_pane) = {
        let ws = h.stoat.active_workspace_mut();
        let editor_pane = ws.panes.focus();
        let term_pane = ws.panes.split(stoat::pane::Axis::Vertical);
        let term_id = insert_term_session(ws);
        ws.panes.pane_mut(term_pane).view = View::Terminal(term_id);
        ws.panes.set_focus(term_pane);
        ws.panes.pane_mut(editor_pane).area = Rect::new(0, 0, 40, 24);
        ws.panes.pane_mut(term_pane).area = Rect::new(40, 0, 40, 24);
        (editor_pane, term_pane)
    };

    h.stoat.update(Event::Key(ctrl('a')));
    assert_eq!(
        term_mode(&h.stoat, term_pane),
        "prefix",
        "Ctrl-a opens the chord on the terminal",
    );
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 5, 5));

    assert_eq!(
        (
            h.stoat.active_workspace().panes.focus(),
            term_mode(&h.stoat, term_pane)
        ),
        (editor_pane, "normal".to_string()),
        "a click that moves focus off the terminal ends its chord",
    );
}

/// A click that moves focus ends an editor's chord by resetting its mode in
/// place, which leaves the chord's select origin behind. A paste back in that
/// editor runs from normal mode, so it selects the pasted text.
#[test]
fn a_paste_after_a_click_ended_the_chord_selects_the_pasted_text() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("abcdef\n");
    {
        let ws = h.stoat.active_workspace_mut();
        let editor_pane = ws.panes.focus();
        let term_pane = ws.panes.split(stoat::pane::Axis::Vertical);
        let term_id = insert_term_session(ws);
        ws.panes.pane_mut(term_pane).view = View::Terminal(term_id);
        ws.panes.set_focus(editor_pane);
        ws.panes.pane_mut(editor_pane).area = Rect::new(0, 0, 40, 24);
        ws.panes.pane_mut(term_pane).area = Rect::new(40, 0, 40, 24);
    }
    h.type_keys("v l l y v space");
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 50, 5));
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 5, 5));
    assert_eq!(
        h.stoat.focused_mode(),
        "normal",
        "the click away ended the chord"
    );

    cursor_motion::jump_to_offset(&mut h.stoat, 0);
    h.type_keys("p");
    assert_eq!(h.selection_spans(), vec![(1, 4, false)]);
}

fn focused_terminal_pane(h: &mut stoat::test_harness::TestHarness, content: &[u8]) -> TermId {
    let term_id = {
        let ws = h.stoat.active_workspace_mut();
        let pane = ws.panes.focus();
        let term_id = insert_term_session(ws);
        ws.panes.pane_mut(pane).view = View::Terminal(term_id);
        term_id
    };
    // A render fits the emulator to the focused pane, so feed the content
    // afterward to land it in the final grid.
    let _ = h.stoat.render();
    h.stoat.active_workspace_mut().terms[term_id]
        .term
        .feed(content);
    term_id
}

#[test]
fn dragging_over_a_terminal_pane_selects_and_copies() {
    use crossterm::event::MouseButton;

    let mut h = stoat::test_harness::TestHarness::default();
    let term_id = focused_terminal_pane(&mut h, b"hello world");

    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 0));
    h.stoat
        .update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 4, 0));
    h.stoat
        .update(mouse_event(MouseEventKind::Up(MouseButton::Left), 4, 0));

    assert_eq!(h.fake_clipboard().writes(), vec!["hello"]);
    assert_eq!(
        (
            h.stoat.active_workspace().terms[term_id]
                .painted_selection()
                .is_none(),
            h.stoat.pending_message.as_deref()
        ),
        (true, Some("copied 1 line to clipboard")),
        "the release that copies drops the selection and reports the copy",
    );
    assert!(
        h.stoat.terminal_drag.is_none(),
        "the drag clears on release"
    );
}

#[test]
fn a_multi_line_terminal_copy_reports_its_line_count() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = focused_terminal_pane(&mut h, b"ab\r\ncd\r\nef");

    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 0));
    h.stoat
        .update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 1, 2));
    h.stoat
        .update(mouse_event(MouseEventKind::Up(MouseButton::Left), 1, 2));

    assert_eq!(
        (
            h.fake_clipboard().writes(),
            h.stoat.pending_message.as_deref()
        ),
        (
            vec!["ab\ncd\nef".to_string()],
            Some("copied 3 lines to clipboard")
        ),
    );
}

#[test]
fn a_single_click_on_a_terminal_pane_paints_no_cell() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = focused_terminal_pane(&mut h, b"hello world");
    let before = h.stoat.render();

    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 2, 0));

    assert_eq!(
        h.stoat.render(),
        before,
        "the click leaves the frame as it was"
    );
}

/// The child's cursor sits after `hello`, at column 5, outside the dragged
/// run, so the cell shows whether the painter drew the cursor.
#[test]
fn a_terminal_drag_hides_the_child_cursor() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = focused_terminal_pane(&mut h, b"hello");

    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 0));
    h.stoat
        .update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 2, 0));
    let during = h.stoat.render()[(5, 0)]
        .modifier
        .contains(Modifier::REVERSED);
    h.stoat.update(Event::Key(key(KeyCode::Char('x'))));
    let after = h.stoat.render()[(5, 0)]
        .modifier
        .contains(Modifier::REVERSED);

    assert_eq!(
        (during, after),
        (false, true),
        "the cursor hides for the drag and returns with the next key"
    );
}

#[test]
fn a_zero_width_terminal_selection_reads_no_text() {
    let mut h = stoat::test_harness::TestHarness::default();
    let term_id = focused_terminal_pane(&mut h, b"hello");
    let session = &mut h.stoat.active_workspace_mut().terms[term_id];
    session.term.start_selection(0, 0);

    assert_eq!(session.selection_text(), None);
}

/// The terminal arm drops the same repeats the editor arm does, and for the
/// same reason. A release after them still copies, so the dedupe costs the
/// selection nothing.
#[test]
fn a_repeated_terminal_drag_on_the_settled_cell_costs_no_frame() {
    use crossterm::event::MouseButton;

    let mut h = stoat::test_harness::TestHarness::default();
    let _ = focused_terminal_pane(&mut h, b"hello world");

    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 0));
    let moved = h
        .stoat
        .update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 4, 0));
    let repeat = h
        .stoat
        .update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 4, 0));
    h.stoat
        .update(mouse_event(MouseEventKind::Up(MouseButton::Left), 4, 0));

    assert_eq!(moved, UpdateEffect::Redraw, "the head moved, so repaint");
    assert_eq!(repeat, UpdateEffect::None, "nothing moved, so no repaint");
    assert_eq!(h.fake_clipboard().writes(), vec!["hello"]);
}

/// stoatty names the pool's own cell under the pointer. One grid cell spans
/// more than one terminal cell, so the grid cell alone does not name it.
#[test]
fn a_pool_mouse_gesture_selects_the_terminal_cell_it_names() {
    let (mut h, _, pool) = pooled_terminal_pane(b"hello\r\nsecond");

    for (kind, cell_col) in [
        (MouseKind::Press(IpcMouseButton::Left), 0),
        (MouseKind::Drag(IpcMouseButton::Left), 5),
        (MouseKind::Release(IpcMouseButton::Left), 5),
    ] {
        h.stoat
            .handle_window_ipc(pool_gesture(pool, kind, (0, 0), (cell_col, 1)));
    }

    assert_eq!(
        (
            h.fake_clipboard().writes(),
            h.stoat.pending_message.as_deref()
        ),
        (
            vec!["second".to_string()],
            Some("copied 1 line to clipboard")
        ),
    );
}

/// A report that names the left pool with the pointer over the right pane
/// raced a layout change, so the right pane takes no cell from it.
#[test]
fn a_pool_mouse_gesture_naming_another_pool_selects_nothing() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (left_pool, right_term) = {
        let ws = h.stoat.active_workspace_mut();
        let left = ws.panes.focus();
        let right = ws.panes.split(stoat::pane::Axis::Vertical);
        let terms = [left, right].map(|pane| {
            let term_id = insert_term_session(ws);
            ws.panes.pane_mut(pane).view = View::Terminal(term_id);
            ws.term_pool_grids.insert(term_id, (24, 80));
            term_id
        });
        ws.panes.pane_mut(left).area = Rect::new(0, 0, 40, 24);
        ws.panes.pane_mut(right).area = Rect::new(40, 0, 40, 24);
        (ws.panes.pane(left).index, terms[1])
    };
    h.stoat.active_workspace_mut().terms[right_term]
        .term
        .feed(b"first\r\nsecond");

    let effects = [
        (MouseKind::Press(IpcMouseButton::Left), 40, 0),
        (MouseKind::Drag(IpcMouseButton::Left), 42, 5),
        (MouseKind::Release(IpcMouseButton::Left), 42, 5),
    ]
    .map(|(kind, grid_col, cell_col)| {
        h.stoat
            .handle_window_ipc(pool_gesture(left_pool, kind, (grid_col, 0), (cell_col, 1)))
    });

    assert_eq!(
        (effects, h.fake_clipboard().writes()),
        ([UpdateEffect::None; 3], Vec::<String>::new()),
    );
}

/// A pooled terminal's gestures arrive by `pool_mouse`, so a grid report in it
/// selects nothing, also after a pool gesture whose cell is routed no more.
#[test]
fn a_grid_report_in_a_pooled_terminal_selects_nothing() {
    let (mut h, term_id, pool) = pooled_terminal_pane(b"hello\r\nsecond");
    for kind in [
        MouseKind::Press(IpcMouseButton::Left),
        MouseKind::Release(IpcMouseButton::Left),
    ] {
        h.stoat
            .handle_window_ipc(pool_gesture(pool, kind, (0, 0), (5, 1)));
    }

    for (kind, col) in [
        (MouseEventKind::Down(MouseButton::Left), 0),
        (MouseEventKind::Drag(MouseButton::Left), 2),
    ] {
        h.stoat.update(mouse_event(kind, col, 0));
    }

    assert_eq!(
        (
            h.stoat.active_workspace().terms[term_id]
                .painted_selection()
                .is_none(),
            h.stoat.terminal_drag,
        ),
        (true, None),
    );
}

/// A harness whose focused split pane is a terminal holding `content`, drawn
/// as a pool of 40 rows by 120 columns, with that terminal's id and its pool's
/// id.
fn pooled_terminal_pane(content: &[u8]) -> (stoat::test_harness::TestHarness, TermId, u32) {
    let mut h = stoat::test_harness::TestHarness::default();
    let term_id = focused_terminal_pane(&mut h, content);
    h.stoat
        .active_workspace_mut()
        .term_pool_grids
        .insert(term_id, (40, 120));
    let _ = h.stoat.render();
    let pool = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).index
    };
    (h, term_id, pool)
}

/// A `pool_mouse` report of `kind` in `pool`, at grid cell `grid` and pool cell
/// `cell`, with no modifiers.
fn pool_gesture(pool: u32, kind: MouseKind, grid: (u16, u16), cell: (u16, u16)) -> WindowIpc {
    WindowIpc::Event(WindowIpcEvent::PoolMouse {
        window: 0,
        pool,
        kind,
        col: grid.0,
        row: grid.1,
        cell_col: cell.0,
        cell_row: cell.1,
        mods: 0,
    })
}

/// A harness whose lone pane is a Run pane at the board's pixels, on a 9 by 18
/// px cell at a display scale of 1, over a block that printed `hello`, painted
/// once so the pane holds its box.
fn pixel_run_pane() -> stoat::test_harness::TestHarness {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;
    h.stoat.surface.cell_pixels = Some((9, 18));
    h.stoat.surface.display_scale = Some(1.0);
    h.open_run();
    let handle = h.submit_run("echo hello");
    h.inject_cmd_output(handle.cmd, b"hello\r\n");
    h.inject_cmd_done(handle.cmd, 0);
    let _ = h.stoat.render();
    h
}

/// The pool and the area of the focused Run pane of `h`, and the pixel from
/// the area's corner where the text of its output row starts, as the box
/// that its paint stored places it.
fn run_output_origin(h: &stoat::test_harness::TestHarness) -> (u32, Rect, (u32, u32)) {
    let ws = h.stoat.active_workspace();
    let pane = ws.panes.pane(ws.panes.focus());
    let View::Run(id) = pane.view else {
        panic!("the focused pane shows a Run");
    };
    let run = &ws.runs[id];
    let b = run.pixel_box.expect("the pane draws at the board's pixels");
    let output = run
        .window_px(&ws.cmds, &b)
        .into_iter()
        .find(|line| line.line == 1)
        .expect("the output row is on show");
    (
        pane.index,
        pane.area,
        (b.left + b.metrics.px(10), output.top),
    )
}

/// The selection of the newest block of the focused Run pane of `h`.
fn run_selection(h: &stoat::test_harness::TestHarness) -> Option<GridSelection> {
    let ws = h.stoat.active_workspace();
    let View::Run(id) = ws.panes.pane(ws.panes.focus()).view else {
        return None;
    };
    ws.runs[id].active_block(&ws.cmds)?.selection
}

/// A press on the first pixel of the second char of `hello`, a drag, and a
/// release on the last pixel of its fourth char, each at the pixel that the
/// pane's pool reports, copy `ell`. A char advances one 9 px cell at the test
/// build's full-cell Ui scale.
#[test]
fn a_pixel_drag_selects_the_chars_under_the_pointer() {
    let mut h = pixel_run_pane();
    let (pool, area, (start, top)) = run_output_origin(&h);
    let y = top + 8;
    for (kind, x) in [
        (MouseKind::Press(IpcMouseButton::Left), start + 9),
        (MouseKind::Drag(IpcMouseButton::Left), start + 22),
        (MouseKind::Release(IpcMouseButton::Left), start + 35),
    ] {
        let grid = (area.x + (x / 9) as u16, area.y + (y / 18) as u16);
        h.stoat
            .handle_window_ipc(pool_gesture(pool, kind, grid, (x as u16, y as u16)));
    }
    assert_eq!(h.fake_clipboard().writes(), vec!["ell".to_owned()]);
}

/// A press that no pool reports on, as a terminal's own mouse report gives
/// it, maps the middle pixel of its cell through the pane's box.
#[test]
fn a_run_pane_press_with_no_pixel_report_takes_the_middle_of_its_cell() {
    let mut h = pixel_run_pane();
    let (_, area, (start, top)) = run_output_origin(&h);
    let row = (0..u32::from(area.height))
        .find(|row| (top..top + 17).contains(&(row * 18 + 9)))
        .expect("a cell row whose middle lies on the output row");
    let col = 4;
    let char = (col * 9 + 4 - start) / 9;

    let press = MouseEventKind::Down(MouseButton::Left);
    h.stoat
        .update(mouse_event(press, area.x + col as u16, area.y + row as u16));
    let anchor = run_selection(&h).map(|selection| selection.anchor);
    assert_eq!(anchor, Some((char as u16, 0)));
}

/// The drag stays live, since the release that copies clears the selection on
/// its own.
#[test]
fn a_keystroke_clears_the_terminal_selection() {
    use crossterm::event::MouseButton;

    let mut h = stoat::test_harness::TestHarness::default();
    let term_id = focused_terminal_pane(&mut h, b"hello world");

    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 0));
    h.stoat
        .update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 4, 0));
    assert!(
        h.stoat.active_workspace().terms[term_id]
            .painted_selection()
            .is_some()
    );

    h.stoat.update(Event::Key(key(KeyCode::Char('x'))));
    assert!(
        h.stoat.active_workspace().terms[term_id]
            .painted_selection()
            .is_none(),
        "typing into the terminal clears the selection",
    );
}

/// Output that scrolls the screen mid-drag carries the selection with its
/// text, so the release copies the row the drag marked rather than the row
/// that scrolled under it.
#[test]
fn a_terminal_drag_keeps_its_text_when_output_scrolls() {
    let mut h = stoat::test_harness::TestHarness::default();
    let lines: Vec<String> = (0..40).map(|i| format!("l{i}")).collect();
    let term_id = focused_terminal_pane(&mut h, lines.join("\r\n").as_bytes());
    let marked = {
        let term = &h.stoat.active_workspace().terms[term_id].term;
        format!("l{}", 40 - term.rows() + 1)
    };

    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 1));
    h.stoat
        .update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 2, 1));
    h.stoat.active_workspace_mut().terms[term_id]
        .term
        .feed(b"\r\nl40");
    h.stoat
        .update(mouse_event(MouseEventKind::Up(MouseButton::Left), 2, 1));

    assert_eq!(h.fake_clipboard().writes(), vec![marked]);
}

#[test]
fn a_click_without_drag_leaves_no_terminal_selection() {
    use crossterm::event::MouseButton;

    let mut h = stoat::test_harness::TestHarness::default();
    let term_id = focused_terminal_pane(&mut h, b"hello world");

    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 2, 0));
    h.stoat
        .update(mouse_event(MouseEventKind::Up(MouseButton::Left), 2, 0));

    assert!(
        h.stoat.active_workspace().terms[term_id]
            .painted_selection()
            .is_none(),
        "a plain click leaves no selection",
    );
    assert!(
        h.fake_clipboard().writes().is_empty(),
        "a plain click copies nothing",
    );
}

/// A fresh terminal and the fake shell behind it in the focused split pane,
/// fit to that pane by a render, and the pane's index, which is its pool id.
fn pooled_terminal(
    h: &mut stoat::test_harness::TestHarness,
) -> (TermId, u32, Arc<stoat::host::FakeTerminalSession>) {
    let (term, shell) = fake_term_session(24, 80);
    let (term_id, index) = {
        let ws = h.stoat.active_workspace_mut();
        let pane = ws.panes.focus();
        let term_id = ws.terms.insert(term);
        ws.panes.pane_mut(pane).view = View::Terminal(term_id);
        (term_id, ws.panes.pane(pane).index)
    };
    let _ = h.stoat.render();
    (term_id, index, shell)
}

fn pool_sized(pool: u32, cols: u16, rows: u16) -> WindowIpc {
    WindowIpc::Event(WindowIpcEvent::PoolSized {
        window: 0,
        pool,
        cols,
        rows,
    })
}

/// A `pool_sized` report fits the pane's terminal and its shell to the reported
/// grid, and the frames after it keep that size. A report for a pool that no
/// terminal pane draws changes nothing, and neither does a grid with no cells.
#[test]
fn a_pool_sized_report_fits_the_terminal_to_the_reported_grid() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (term_id, index, shell) = pooled_terminal(&mut h);

    let stray = h.stoat.handle_window_ipc(pool_sized(index + 100, 30, 6));
    let reported = h.stoat.handle_window_ipc(pool_sized(index, 30, 6));
    let repeated = h.stoat.handle_window_ipc(pool_sized(index, 30, 6));
    let empty = h.stoat.handle_window_ipc(pool_sized(index, 0, 0));
    let _ = h.stoat.render();
    let _ = h.stoat.render();

    let term = &h.stoat.active_workspace().terms[term_id].term;
    assert_eq!(
        (
            stray,
            reported,
            repeated,
            empty,
            (term.rows(), term.cols()),
            shell.last_size()
        ),
        (
            UpdateEffect::None,
            UpdateEffect::Redraw,
            UpdateEffect::None,
            UpdateEffect::None,
            (6, 30),
            Some((6, 30))
        ),
        "the report sizes the emulator and the shell, once",
    );
}

/// A pool report from a window the registry does not hold changes nothing.
#[test]
fn a_pool_report_from_a_window_outside_the_registry_changes_nothing() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (term_id, index, _) = pooled_terminal(&mut h);
    let size = |h: &stoat::test_harness::TestHarness| {
        let term = &h.stoat.active_workspace().terms[term_id].term;
        (term.rows(), term.cols())
    };
    let before = size(&h);

    let sized = h
        .stoat
        .handle_window_ipc(WindowIpc::Event(WindowIpcEvent::PoolSized {
            window: 3,
            pool: index,
            cols: 30,
            rows: 6,
        }));
    let pressed = h
        .stoat
        .handle_window_ipc(WindowIpc::Event(WindowIpcEvent::PoolMouse {
            window: 3,
            pool: index,
            kind: MouseKind::Press(IpcMouseButton::Left),
            col: 0,
            row: 0,
            cell_col: 0,
            cell_row: 0,
            mods: 0,
        }));
    let _ = h.stoat.render();

    assert_eq!(
        (sized, pressed, size(&h)),
        (UpdateEffect::None, UpdateEffect::None, before),
    );
}

/// A terminal that stoatty draws as a pool leaves its live content area blank,
/// since the pool covers it. Until its grid is reported it draws on the live
/// grid.
#[test]
fn a_pooled_terminal_pane_leaves_its_live_area_blank() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (term_id, index, _) = pooled_terminal(&mut h);
    h.stoat.active_workspace_mut().terms[term_id]
        .term
        .feed(b"hello");
    let first_cells = |buf: &Buffer| {
        (0..5)
            .map(|x| buf[(x, 0)].symbol().to_owned())
            .collect::<String>()
    };

    let live = first_cells(&h.stoat.render());
    h.stoat.handle_window_ipc(pool_sized(index, 30, 6));
    let pooled = first_cells(&h.stoat.render());

    assert_eq!(
        (live, pooled),
        ("hello".to_owned(), "     ".to_owned()),
        "the live grid shows the terminal until the pool takes the pane",
    );
}

/// A drag over a terminal that stoatty draws at its own font size selects the
/// terminal cells under the pointer, which its `pool_mouse` reports name.
#[test]
fn a_drag_over_a_pooled_terminal_selects_the_reported_pool_cells() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (term_id, index, _) = pooled_terminal(&mut h);
    let content = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).area
    };
    h.stoat
        .handle_window_ipc(pool_sized(index, content.width * 2, content.height * 2));
    let _ = h.stoat.render();
    h.stoat.active_workspace_mut().terms[term_id]
        .term
        .feed(b"hello world");

    for (kind, grid_col, cell_col) in [
        (MouseKind::Press(IpcMouseButton::Left), 2, 4),
        (MouseKind::Drag(IpcMouseButton::Left), 4, 8),
        (MouseKind::Release(IpcMouseButton::Left), 4, 8),
    ] {
        h.stoat
            .handle_window_ipc(pool_gesture(index, kind, (grid_col, 0), (cell_col, 0)));
    }

    assert_eq!(
        h.fake_clipboard().writes(),
        vec!["o wor"],
        "the reported terminal cells 4 to 8",
    );
}

/// A closed terminal's reported grid goes with it.
#[test]
fn a_closed_terminal_drops_its_reported_grid() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (term_id, index, _) = pooled_terminal(&mut h);
    h.stoat.handle_window_ipc(pool_sized(index, 30, 6));

    h.stoat.active_workspace_mut().terms.remove(term_id);
    let _ = h.stoat.render();

    assert_eq!(
        h.stoat.active_workspace().term_pool_grids,
        std::collections::HashMap::new(),
        "no grid outlives its terminal",
    );
}

/// A terminal that replaces the one that reported the pool grids has reported
/// none of its own, so every terminal goes back to its pane's cells.
#[test]
fn a_replaced_terminal_drops_the_reported_pool_grids() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (_, index, _) = pooled_terminal(&mut h);
    h.stoat.handle_window_ipc(pool_sized(index, 30, 6));

    ssh_session::retire_terminal_state(&mut h.stoat);

    assert_eq!(
        h.stoat.active_workspace().term_pool_grids,
        std::collections::HashMap::new(),
        "the next terminal starts from the panes' own cells",
    );
}

/// The drag stays live, since the release that copies clears the selection on
/// its own.
#[test]
fn a_wheel_over_a_terminal_pane_walks_its_history() {
    use crossterm::event::MouseButton;

    let mut h = stoat::test_harness::TestHarness::default();
    let lines: Vec<String> = (0..200).map(|i| format!("l{i}")).collect();
    let term_id = focused_terminal_pane(&mut h, lines.join("\r\n").as_bytes());
    let rows = h.stoat.active_workspace().terms[term_id].term.rows();

    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 0));
    h.stoat
        .update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 1, 0));

    let mut wheel = |kind: MouseEventKind, notches: usize| {
        for _ in 0..notches {
            h.stoat.update(mouse_event(kind, 1, 1));
        }
        let session = &h.stoat.active_workspace().terms[term_id];
        let top: String = session.term.row(0).iter().map(|cell| cell.ch).collect();
        (
            session.term.display_offset(),
            session.painted_selection().is_some(),
            top.trim_end().to_string(),
        )
    };

    assert_eq!(
        wheel(MouseEventKind::ScrollUp, 1),
        (3, false, format!("l{}", 200 - rows - 3)),
        "a notch up walks three rows back and clears the selection",
    );
    assert_eq!(wheel(MouseEventKind::ScrollUp, 2).0, 9, "two more notches");
    assert_eq!(
        wheel(MouseEventKind::ScrollDown, 3),
        (0, false, format!("l{}", 200 - rows)),
        "three notches down return to the live screen",
    );
    assert_eq!(
        wheel(MouseEventKind::ScrollDown, 1).0,
        0,
        "the live screen is the floor"
    );
}

#[test]
fn a_wheel_on_the_alternate_screen_sends_arrow_keys() {
    let (mut stoat, term_id, fake) = stoat_with_focused_term(View::Terminal);
    // A fresh window has no size, so the resize lays out the pane that the
    // wheel's hit test reads.
    stoat.update(Event::Resize(80, 24));
    stoat.active_workspace_mut().terms[term_id]
        .term
        .feed(b"\x1b[?1049h");

    stoat.update(mouse_event(MouseEventKind::ScrollUp, 1, 1));
    stoat.update(mouse_event(MouseEventKind::ScrollDown, 1, 1));

    assert_eq!(
        (
            fake.sent_bytes(),
            stoat.active_workspace().terms[term_id]
                .term
                .display_offset(),
        ),
        (
            vec![
                b"\x1b[A\x1b[A\x1b[A".to_vec(),
                b"\x1b[B\x1b[B\x1b[B".to_vec()
            ],
            0,
        ),
    );
}

#[test]
fn palette_over_a_terminal_routes_typing_to_the_palette() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (term, fake) = fake_term_session(24, 80);
    {
        let ws = h.stoat.active_workspace_mut();
        let pane = ws.panes.focus();
        let term_id = ws.terms.insert(term);
        ws.panes.pane_mut(pane).view = View::Terminal(term_id);
    }

    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCommandPalette);
    assert!(
        h.stoat.command_palette.is_some(),
        "the command palette opens over a terminal pane",
    );

    for ch in "qui".chars() {
        h.stoat.update(Event::Key(key(KeyCode::Char(ch))));
    }

    let text = {
        let ws = h.stoat.active_workspace();
        let palette = h.stoat.command_palette.as_ref().expect("palette open");
        palette.focused_input().expect("palette input").text(ws)
    };
    assert_eq!(
        text, "qui",
        "typing filters the palette rather than the terminal behind it",
    );
    assert!(
        fake.sent_bytes().is_empty(),
        "the terminal PTY receives nothing while the palette owns typing",
    );

    h.stoat.update(Event::Key(key(KeyCode::Esc)));
    assert!(h.stoat.command_palette.is_none(), "Esc closes the palette");
    h.stoat.update(Event::Key(key(KeyCode::Char('x'))));
    assert_eq!(
        fake.sent_bytes(),
        vec![b"x".to_vec()],
        "the terminal takes its keys again after the palette closes",
    );
}

#[test]
fn a_respawned_focused_terminal_takes_keys() {
    let mut h = stoat::test_harness::TestHarness::default();
    let pane = {
        let ws = h.stoat.active_workspace_mut();
        let pane = ws.panes.focus();
        ws.panes.pane_mut(pane).view = View::Terminal(TermId::default());
        pane
    };
    assert_eq!(
        h.stoat.focused_mode(),
        "normal",
        "a dead terminal reads the fallback mode",
    );

    action_handlers::respawn_terminal_panes(&mut h.stoat);

    let View::Terminal(new_id) = h.stoat.active_workspace().panes.pane(pane).view else {
        panic!("the dead terminal pane is respawned as a terminal");
    };
    assert!(
        h.stoat.active_workspace().terms.contains_key(new_id),
        "respawned session is live",
    );
    h.stoat.update(Event::Key(key(KeyCode::Char('x'))));
    assert_eq!(
        h.fake_terminal().sent_bytes(),
        vec![b"x".to_vec()],
        "a respawned focused terminal takes the next key",
    );
}

#[test]
fn a_pane_in_a_chord_mode_sends_no_key_to_its_child() {
    let (mut stoat, _id, fake) = stoat_with_focused_agent();
    stoat.set_focused_mode("space_pane_display".to_string());

    stoat.handle_key(key(KeyCode::Char('x')));

    assert!(
        fake.sent_bytes().is_empty(),
        "a chord in progress holds the keys back from the child"
    );
}

#[test]
fn agent_input_requires_agent_focus() {
    let (mut stoat, _id, fake) = stoat_with_focused_agent();
    let ws = stoat.active_workspace_mut();
    let focused = ws.panes.focus();
    ws.panes.pane_mut(focused).view = View::Label("scratch".to_string());

    stoat.handle_key(key(KeyCode::Char('x')));

    assert!(
        fake.sent_bytes().is_empty(),
        "non-agent focus must not route"
    );
}

/// Every cursor a multi-cursor delete moves is carried through the same
/// merged range list, so the answer is a binary search over a prefix sum
/// rather than a walk per cursor. The four positions a target can occupy
/// relative to the ranges are what that search has to get right.
#[test]
fn an_offset_moves_back_by_the_deletions_before_it() {
    // Deleting 2..5 and 10..14 removes three bytes then four.
    let ranges = [(2usize, 5usize), (10, 14)];
    let deleted_before = [0usize, 3, 7];
    let moved = |target| Stoat::offset_after_deletions(target, &ranges, &deleted_before);

    assert_eq!(moved(1), 1, "ahead of every range, nothing shifts it");
    assert_eq!(moved(3), 2, "inside a range, it collapses to that start");
    assert_eq!(moved(7), 4, "between ranges, only the first has passed");
    assert_eq!(moved(20), 13, "past both, both have passed");

    assert_eq!(moved(2), 2, "a target on a range's start is not inside it");
    assert_eq!(moved(5), 2, "a target on a range's end sits after it");
}

/// A two-pane split with the second file focused, painted once so both
/// panes' caches are warm.
///
/// The unfocused pane's buffer carries a diagnostic, so its paint reaches
/// all three channels. Without one it produces no undercurl span at all,
/// and a replay that dropped them would pass unnoticed.
fn split_pair(h: &mut stoat::test_harness::TestHarness) {
    h.stoat.stoatty = true;
    h.resize(120, 16);
    let a = h.write_file("a.txt", "alpha\nbravo\ncharlie\n");
    let b = h.write_file("b.txt", "delta\necho\nfoxtrot\n");
    h.open_file(&a);
    publish_one_diagnostic(h, &a, lsp_types::DiagnosticSeverity::ERROR);
    h.type_action("SplitRight()");
    h.open_file(&b);
    h.settle();
    let _ = h.stoat.render();
}

/// A diagnostic of `severity` over the first word of `path`'s first line,
/// anchored against the buffer as it stands.
fn publish_one_diagnostic(
    h: &mut stoat::test_harness::TestHarness,
    path: &Path,
    severity: lsp_types::DiagnosticSeverity,
) {
    use lsp_types::{Diagnostic, Position, Range as LspRange};

    h.seed_diagnostics(
        path,
        vec![Diagnostic {
            range: LspRange {
                start: Position {
                    line: 0,
                    character: 0,
                },
                end: Position {
                    line: 0,
                    character: 5,
                },
            },
            severity: Some(severity),
            message: String::new(),
            ..Default::default()
        }],
    );
}

/// Paint one frame into `buf` as the run loop does with a buffer a blank job
/// reported blanked to `blanked`, and return it.
fn paint_blanked(
    h: &mut stoat::test_harness::TestHarness,
    mut buf: Buffer,
    blanked: &Cell,
) -> Buffer {
    h.stoat.paint_into(&mut buf, Some((blanked, Vec::new())));
    buf
}

/// A buffer of `#` cells on red, unlike any themed blank.
///
/// A cell that the fill skipped and no painter wrote keeps the poison, so the
/// frame differs from a fresh paint.
fn poisoned(area: Rect) -> Buffer {
    let mut poison = Cell::new("#");
    poison.bg = Color::Red;
    Buffer::filled(area, poison)
}

#[test]
fn a_buffer_blanked_off_the_loop_paints_a_fresh_frame() {
    let mut h = stoat::test_harness::TestHarness::default();
    let blank = stoat::render::themed_blank(&h.stoat.theme);
    let blanked = Buffer::filled(h.stoat.size(), blank.clone());

    assert_eq!(paint_blanked(&mut h, blanked, &blank), h.stoat.render());
}

/// A theme change between the blank job and the paint leaves the buffer
/// blanked to colors the frame no longer uses, so the paint fills it again.
#[test]
fn a_buffer_blanked_to_another_theme_is_filled_again() {
    let mut h = stoat::test_harness::TestHarness::default();
    let mut stale = stoat::render::themed_blank(&h.stoat.theme);
    stale.bg = Color::Blue;
    let area = h.stoat.size();

    assert_eq!(
        paint_blanked(&mut h, poisoned(area), &stale),
        h.stoat.render()
    );
}

/// A resize between the blank job and the paint leaves the buffer at the old
/// size, so the paint fills it again although its blank still matches.
#[test]
fn a_buffer_blanked_at_another_size_is_filled_again() {
    let mut h = stoat::test_harness::TestHarness::default();
    let blank = stoat::render::themed_blank(&h.stoat.theme);
    let wider = Rect {
        width: h.stoat.size().width + 1,
        ..h.stoat.size()
    };

    assert_eq!(
        paint_blanked(&mut h, poisoned(wider), &blank),
        h.stoat.render()
    );
}

/// One frame's three output channels, for comparing a replayed frame
/// against a repainted one.
type FrameOutput = (
    Buffer,
    Vec<u8>,
    Vec<(u16, u16, u16, [u8; 3], UnderlineKind)>,
);

/// Move the hover cell, which only the focused pane reads, so the next frame
/// paints that pane while an unfocused one replays.
///
/// The harness paints the frame each key leaves, and a focused pane replays
/// when nothing it reads moved. A test of a frame that mixes a painted pane
/// with a replayed one moves the hover to get the painted one.
fn repaint_focused_pane(h: &mut stoat::test_harness::TestHarness) {
    let next = h.stoat.hover_cell.map_or((1, 1), |(x, y)| (x + 1, y));
    h.stoat.hover_cell = Some(next);
}

fn frame_output(h: &mut stoat::test_harness::TestHarness) -> FrameOutput {
    let buf = h.stoat.render();
    let scene = h.stoat.surface.apc_scene.all_bytes();
    let spans = h
        .stoat
        .surface
        .pending_undercurls
        .spans()
        .iter()
        .map(|span| (span.x, span.y, span.len, span.color, span.style))
        .collect();
    (buf, scene, spans)
}

/// Replaying an unfocused pane produces the frame repainting it would have,
/// while the focused pane alone is painted.
///
/// A cache that skipped work but changed the output would be worse than no
/// cache, so the comparison is against the same frame with the cache
/// emptied rather than against a recorded expectation. All three channels
/// are compared, since cells alone would pass while the rich gutter, the
/// minimap strip, and the undercurls were dropped.
#[test]
fn a_replayed_pane_paints_what_repainting_it_would() {
    let mut h = stoat::test_harness::TestHarness::default();
    split_pair(&mut h);

    h.type_keys("i");
    h.type_text("X");
    h.settle();

    repaint_focused_pane(&mut h);
    let painted_before = h.stoat.pane_paints;
    let replayed = frame_output(&mut h);
    assert_eq!(
        h.stoat.pane_paints - painted_before,
        1,
        "the edited pane painted and the other replayed",
    );

    h.stoat.surface.pane_cache.clear();
    let painted_before = h.stoat.pane_paints;
    let repainted = frame_output(&mut h);
    assert_eq!(
        h.stoat.pane_paints - painted_before,
        2,
        "and with the cache emptied both panes paint",
    );

    assert_eq!(replayed.0, repainted.0, "the cells match");
    assert_eq!(replayed.1, repainted.1, "the scene bytes match");
    assert_eq!(replayed.2, repainted.2, "the undercurl spans match");
}

/// A replayed pane keeps the line each span draws, so the hint over the
/// unfocused pane comes back dotted.
#[test]
fn a_replayed_pane_keeps_a_dotted_undercurl() {
    let mut h = stoat::test_harness::TestHarness::default();
    split_pair(&mut h);
    publish_one_diagnostic(
        &mut h,
        Path::new("/test/a.txt"),
        lsp_types::DiagnosticSeverity::HINT,
    );
    let _ = h.stoat.render();

    repaint_focused_pane(&mut h);
    let painted_before = h.stoat.pane_paints;
    let replayed = frame_output(&mut h).2;
    let painted = h.stoat.pane_paints - painted_before;

    h.stoat.surface.pane_cache.clear();
    let repainted = frame_output(&mut h).2;
    let styles: Vec<_> = repainted.iter().map(|span| span.4).collect();

    assert_eq!(
        (painted, styles, replayed),
        (1, vec![UnderlineKind::Dotted], repainted),
        "the hint pane replayed its dotted span",
    );
}

/// Paint one frame into a fresh buffer, and answer it with the holds the
/// frame ends with.
fn paint_held(h: &mut stoat::test_harness::TestHarness) -> (Buffer, Vec<Hold>) {
    let mut buf = Buffer::empty(h.stoat.size());
    let (holds, _) = h.stoat.paint_into(&mut buf, None);
    (buf, holds)
}

/// Hand `buf` and its `holds` to a blank job as the run loop does, and paint
/// one frame into the buffer the job hands back.
fn paint_restored(
    h: &mut stoat::test_harness::TestHarness,
    buf: Buffer,
    holds: Vec<Hold>,
) -> Buffer {
    let blank = stoat::render::themed_blank(&h.stoat.theme);
    let BlankedBuffer {
        mut buffer,
        blank,
        holds,
    } = stoat::render::blank_buffer(buf, blank, holds);
    h.stoat.paint_into(&mut buffer, Some((&blank, holds)));
    buffer
}

/// Overwrite `hold`'s cells with `#` on red, so a held rect that the frame
/// neither blanks nor paints over shows the poison.
fn poison_hold(hold: &mut Hold) {
    let poison = poisoned(Rect::new(0, 0, 1, 1)).content[0].clone();
    hold.cells = Arc::new(vec![poison; hold.cells.len()]);
}

/// A buffer whose blank job put each pane's capture back replays those panes
/// with no copy, and paints what a fresh buffer paints.
#[test]
fn a_held_capture_replays_with_no_copy() {
    let mut h = stoat::test_harness::TestHarness::default();
    split_pair(&mut h);
    let (buf, holds) = paint_held(&mut h);
    let held_before = h.stoat.pane_replays_held;

    let restored = paint_restored(&mut h, poisoned(buf.area), holds);
    assert_eq!(
        (h.stoat.pane_replays_held - held_before, restored),
        (2, h.stoat.render())
    );
}

/// A hold of a capture that the pane has replaced since copies the cells
/// again, so the cells the hold put back never reach the frame.
#[test]
fn a_hold_of_an_older_capture_copies_the_cells() {
    let mut h = stoat::test_harness::TestHarness::default();
    split_pair(&mut h);
    let (buf, mut holds) = paint_held(&mut h);
    for hold in &mut holds {
        poison_hold(hold);
        hold.capture -= 1;
    }
    let held_before = h.stoat.pane_replays_held;

    let restored = paint_restored(&mut h, buf, holds);
    assert_eq!(
        (h.stoat.pane_replays_held - held_before, restored),
        (0, h.stoat.render())
    );
}

/// [`split_pair`] with its unfocused left pane turned into a terminal, fitted
/// to the pane, fed `content`, and painted once.
fn unfocused_terminal(h: &mut stoat::test_harness::TestHarness, content: &[u8]) -> TermId {
    split_pair(h);
    let term_id = {
        let ws = h.stoat.active_workspace_mut();
        let left = ws.panes.split_pane_ids()[0];
        let term_id = insert_term_session(ws);
        ws.panes.pane_mut(left).view = View::Terminal(term_id);
        term_id
    };
    let _ = h.stoat.render();
    h.stoat.active_workspace_mut().terms[term_id]
        .term
        .feed(content);
    let _ = h.stoat.render();
    term_id
}

/// A terminal pane whose screen took a character since its capture replays,
/// paints the damaged rows again, and matches a frame that paints it whole.
/// The pane is unfocused, so the faded rows compare too.
#[test]
fn a_replayed_terminal_pane_paints_what_repainting_it_would() {
    let mut h = stoat::test_harness::TestHarness::default();
    let term_id = unfocused_terminal(&mut h, b"$ ls\r\na  b\r\n$ ");
    h.stoat.active_workspace_mut().terms[term_id]
        .term
        .feed(b"x");

    repaint_focused_pane(&mut h);
    let painted_before = h.stoat.pane_paints;
    let replayed = h.stoat.render();
    let paints = h.stoat.pane_paints - painted_before;

    h.stoat.surface.pane_cache.clear();
    assert_eq!(
        (paints, replayed),
        (1, h.stoat.render()),
        "the editor alone painted, and the frame matches a whole paint",
    );
}

/// A held terminal capture comes back with its buffer, and the replay paints
/// again only the rows the screen damaged since the capture. Those are the
/// row the cursor left and the row it wrote. The hold is poisoned, so each
/// row the replay left shows the poison.
///
/// The emptied cache makes the first frame capture the fed screen, since a
/// replay keeps its capture and paints the rows damaged since it again.
#[test]
fn a_terminal_replay_paints_only_the_damaged_rows() {
    let mut h = stoat::test_harness::TestHarness::default();
    let term_id = focused_terminal_pane(&mut h, b"one\r\ntwo\r\nthree");
    h.stoat.surface.pane_cache.clear();
    let _ = h.stoat.render();
    let (buf, mut holds) = paint_held(&mut h);
    for hold in &mut holds {
        poison_hold(hold);
    }
    h.stoat.active_workspace_mut().terms[term_id]
        .term
        .feed(b"\r\nfour");

    let restored = paint_restored(&mut h, buf, holds);
    let content = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).area
    };
    let painted: Vec<u16> = (0..content.height)
        .filter(|&row| restored[(content.x, content.y + row)].symbol() != "#")
        .collect();
    assert_eq!(painted, [2, 3], "the rows the replay painted again");
}

/// Output leaves a terminal pane's hold current, so the buffer that carries it
/// replays the capture with no copy, and the output paints over it again.
#[test]
fn a_terminals_output_leaves_its_hold_current() {
    let mut h = stoat::test_harness::TestHarness::default();
    let term_id = unfocused_terminal(&mut h, b"$ ");
    h.stoat.active_workspace_mut().terms[term_id]
        .term
        .feed(b"x");
    let (buf, holds) = paint_held(&mut h);
    let held_before = h.stoat.pane_replays_held;

    let restored = paint_restored(&mut h, buf, holds);
    assert_eq!(
        (h.stoat.pane_replays_held - held_before, restored),
        (2, h.stoat.render())
    );
}

/// A scroll of a terminal pane's view, a selection over it, and a move of the
/// focus onto it each paint the pane whole. A frame that moves none of them
/// replays it, so the focused editor alone paints.
#[test]
fn a_terminal_pane_paints_whole_after_a_scroll_a_selection_or_a_focus_move() {
    let mut h = stoat::test_harness::TestHarness::default();
    let term_id = unfocused_terminal(&mut h, &b"line\r\n".repeat(30));
    let paints = |h: &mut stoat::test_harness::TestHarness| {
        repaint_focused_pane(h);
        let before = h.stoat.pane_paints;
        let _ = h.stoat.render();
        h.stoat.pane_paints - before
    };

    let still = paints(&mut h);
    h.stoat.active_workspace_mut().terms[term_id]
        .term
        .scroll_lines(1);
    let scrolled = paints(&mut h);
    {
        let term = &mut h.stoat.active_workspace_mut().terms[term_id].term;
        term.start_selection(0, 0);
        term.extend_selection(0, 2);
    }
    let selected = paints(&mut h);
    h.stoat.active_workspace_mut().panes.focus_prev();
    let focused = paints(&mut h);

    assert_eq!(
        [still, scrolled, selected, focused],
        [1, 2, 2, 2],
        "pane paints for no move, a scroll, a selection, and a focus move",
    );
}

/// A Global terminal pane keeps its cache entry while it lives, so a steady
/// frame replays it as it replays a session terminal pane. The entry goes with
/// the pane, as a closed session pane's does, while the column stays.
#[test]
fn a_global_terminal_pane_keeps_its_cache_entry_while_it_lives() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let holder = h.stoat.ensure_global_holder();
    let mut fakes = Vec::new();
    let mut global_terminal = |h: &mut stoat::test_harness::TestHarness| {
        let (session, fake) = fake_term_session(24, 80);
        fakes.push(fake);
        let term = h.stoat.workspaces[holder].terms.insert(session);
        h.stoat
            .add_global_pane(MAIN_WINDOW, View::Terminal(term))
            .expect("the main window is open")
    };
    let (kept, closed) = (global_terminal(&mut h), global_terminal(&mut h));
    let focused = (
        h.stoat.active_workspace,
        h.stoat.active_workspace().panes.focus(),
    );
    let cached = |h: &stoat::test_harness::TestHarness| -> BTreeSet<(WorkspaceId, PaneId)> {
        h.stoat.surface.pane_cache.keys().copied().collect()
    };
    // The column's first frame narrows the session's pane, and the editor's
    // wrap follows on that frame, so the second frame paints the editor again.
    let _ = h.stoat.render();
    let _ = h.stoat.render();

    let painted_before = h.stoat.pane_paints;
    let _ = h.stoat.render();
    let steady = (h.stoat.pane_paints - painted_before, cached(&h));
    h.stoat
        .remove_global_pane(MAIN_WINDOW, closed)
        .expect("the column holds the pane");
    let _ = h.stoat.render();

    assert_eq!(
        (steady, cached(&h)),
        (
            (
                0,
                BTreeSet::from([focused, (holder, kept), (holder, closed)])
            ),
            BTreeSet::from([focused, (holder, kept)]),
        ),
        "a global pane's entry should last as long as the pane",
    );
}

/// A pane that moved since its buffer's frame paints over a blank rect, so
/// the cells held under its old rect never reach the frame. The split runs
/// with no frame between, so the pane's entry still holds that capture.
#[test]
fn a_moved_pane_leaves_no_held_cells() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (buf, mut holds) = paint_held(&mut h);
    holds.iter_mut().for_each(poison_hold);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);

    let restored = paint_restored(&mut h, buf, holds);
    assert_eq!(restored, h.stoat.render());
}

/// A closed pane's hold goes, and the pane that takes its rect paints over a
/// blank one. The close runs with no frame between, so the closed pane's
/// entry is still in the cache.
#[test]
fn a_closed_pane_leaves_no_held_cells() {
    let mut h = stoat::test_harness::TestHarness::default();
    split_pair(&mut h);
    let (buf, mut holds) = paint_held(&mut h);
    holds.iter_mut().for_each(poison_hold);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::ClosePane);

    let restored = paint_restored(&mut h, buf, holds);
    assert_eq!(restored, h.stoat.render());
}

/// A held pane that paints fresh does so over a blank rect, since a paint
/// leaves the cells it skips. A changes view that lost its excerpts writes one
/// line of text and leaves the rest of its rect, where the held stack rows stay
/// unless the frame blanks them first.
#[test]
fn a_held_pane_that_paints_fresh_leaves_no_held_cells() {
    let mut h = changes_view(1, false);
    let (buf, holds) = paint_held(&mut h);
    let held = holds.len();
    changes_state(&mut h).excerpts.clear();

    let restored = paint_restored(&mut h, buf, holds);
    assert_eq!((held, restored), (1, h.stoat.render()));
}

/// A modal over a held pane leaves no trace once it closes, since the blank
/// job puts the capture back over what the modal painted. Under a modal that
/// dims no pane, the unfocused pane replays its held capture with no copy. The
/// focused pane paints fresh, since the terminal cursor it gave the finder's
/// input comes back to it.
#[test]
fn a_closed_modal_leaves_no_trace_on_a_held_pane() {
    let (held_replays, restored, fresh) = close_finder_over_split(0.0);
    assert_eq!((held_replays, restored), (1, fresh));
}

/// A modal that dims the panes under it leaves no trace either. The captures
/// it leaves hold the dimmed paint, so the panes paint fresh as it closes.
#[test]
fn a_closed_dimming_modal_leaves_no_trace_on_a_held_pane() {
    let (_, restored, fresh) = close_finder_over_split(0.65);
    assert_eq!(restored, fresh);
}

/// Open the finder over a split pair under `modal_dim`, paint a held frame,
/// then close the finder and paint through the blank job. Returns the held
/// replays that paint made, the frame it painted, and a fresh frame.
fn close_finder_over_split(modal_dim: f64) -> (u64, Buffer, Buffer) {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.settings.ui_modal_dim = Some(modal_dim);
    split_pair(&mut h);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenFileFinder);
    h.settle();
    let (buf, holds) = paint_held(&mut h);
    h.type_keys("escape");
    let held_before = h.stoat.pane_replays_held;

    let restored = paint_restored(&mut h, buf, holds);
    let held_replays = h.stoat.pane_replays_held - held_before;
    (held_replays, restored, h.stoat.render())
}

/// A harness on a stoatty at `protocol`, with the shipped modal fade and
/// overlay alpha.
fn dimming_harness(protocol: u32) -> stoat::test_harness::TestHarness {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.stoatty_protocol = protocol;
    h.stoat.settings.ui_modal_dim = Some(0.65);
    h.stoat.settings.ui_modal_scrim = Some(0.45);
    h
}

/// The scrim frames of a fresh frame's scene, in lane 0 and then in every
/// lane.
fn frame_scrims(h: &mut stoat::test_harness::TestHarness) -> [Vec<ScrimCommand>; 2] {
    let _ = h.stoat.render();
    let scrims = |bytes: &[u8]| -> Vec<ScrimCommand> {
        command::decode_stream(bytes)
            .into_iter()
            .filter_map(|cmd| match cmd {
                command::Command::Scrim(scrim) => Some(scrim),
                _ => None,
            })
            .collect()
    };
    [
        scrims(h.stoat.surface.apc_scene.lane_bytes(0)),
        scrims(&h.stoat.surface.apc_scene.all_bytes()),
    ]
}

/// The finder open over the window of `h`, settled.
fn open_finder(h: &mut stoat::test_harness::TestHarness) {
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenFileFinder);
    h.settle();
}

/// A boxed modal under the ermine theme, on a stoatty that draws a scrim, lays
/// the theme's overlay over the window in lane 0 and fades no pane. The
/// overlay starts at the window's top with no tab bar. Under a tab bar band
/// it starts 32 px down, 14 px into the band's second row.
#[test]
fn a_boxed_modal_under_the_ermine_theme_sends_the_scrim_and_fades_no_pane() {
    let mut h = dimming_harness(stoatty_protocol::PROTOCOL_VERSION);
    let scrim = |top_row, top_px| ScrimCommand {
        color: [8, 9, 11],
        alpha: 115,
        top_row,
        top_px,
    };

    open_finder(&mut h);
    let one_tab = (
        h.stoat.modal_scrim(),
        h.stoat.modal_dim(),
        frame_scrims(&mut h),
    );
    h.type_keys("escape");
    action_handlers::dispatch(&mut h.stoat, &stoat_action::NewTab);
    open_finder(&mut h);
    let two_tabs = frame_scrims(&mut h);

    assert_eq!(
        (one_tab, two_tabs),
        (
            (
                Some(([8, 9, 11], 115)),
                0.0,
                [vec![scrim(0, 0)], vec![scrim(0, 0)]]
            ),
            [vec![scrim(1, 14)], vec![scrim(1, 14)]],
        ),
    );
}

/// A stoatty before the scrim, and a terminal that is no stoatty at all, fade
/// every pane by `ui.modal_dim` under a boxed modal, and the scene holds no
/// scrim.
#[test]
fn a_terminal_before_the_scrim_keeps_the_fade() {
    let terminals = [
        (true, POOL_INSET_PROTOCOL),
        (false, stoatty_protocol::PROTOCOL_VERSION),
    ];
    let looks = terminals.map(|(stoatty, protocol)| {
        let mut h = dimming_harness(protocol);
        h.stoat.stoatty = stoatty;
        open_finder(&mut h);
        (
            h.stoat.modal_scrim(),
            h.stoat.modal_dim(),
            frame_scrims(&mut h),
        )
    });
    let kept = (None, 0.65, [Vec::new(), Vec::new()]);
    assert_eq!(looks, [kept.clone(), kept]);
}

/// A `ui.modal_scrim` of 0 lays no overlay, so every pane fades by
/// `ui.modal_dim` under a boxed modal.
#[test]
fn a_scrim_alpha_of_zero_keeps_the_fade() {
    let mut h = dimming_harness(stoatty_protocol::PROTOCOL_VERSION);
    h.stoat.settings.ui_modal_scrim = Some(0.0);
    open_finder(&mut h);
    assert_eq!(
        (
            h.stoat.modal_scrim(),
            h.stoat.modal_dim(),
            frame_scrims(&mut h)
        ),
        (None, 0.65, [Vec::new(), Vec::new()]),
    );
}

/// A theme with a scrim and no window ground draws the tab bar as one plain
/// row with no band, and the overlay starts under that row.
#[test]
fn a_tab_bar_with_no_band_starts_the_scrim_under_its_row() {
    let mut h = dimming_harness(stoatty_protocol::PROTOCOL_VERSION);
    let (config, _) = stoat_config::parse(r##"theme t { ui.modal.scrim.bg = "#08090b"; }"##);
    let theme = stoat::theme::Theme::from_config(&config.expect("the theme parses"), "t")
        .expect("the theme builds");
    h.stoat.theme = Arc::new(theme);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::NewTab);
    open_finder(&mut h);

    let scrim = ScrimCommand {
        color: [8, 9, 11],
        alpha: 115,
        top_row: 1,
        top_px: 0,
    };
    assert_eq!(
        (
            h.stoat.tab_bar_rows(),
            h.stoat.chrome_bands_on(),
            frame_scrims(&mut h)
        ),
        (1, false, [vec![scrim], vec![scrim]]),
    );
}

/// A theme that names no `ui.modal.scrim` fades every pane by `ui.modal_dim`
/// under a boxed modal, on a stoatty that draws a scrim.
#[test]
fn a_theme_with_no_scrim_scope_keeps_the_fade() {
    let mut h = dimming_harness(stoatty_protocol::PROTOCOL_VERSION);
    let (config, _) = stoat_config::parse(DEFAULT_KEYMAP);
    let dark = stoat::theme::Theme::from_config(
        &config.expect("the shipped config parses"),
        "default_dark",
    )
    .expect("the shipped theme builds");
    h.stoat.theme = Arc::new(dark);

    open_finder(&mut h);
    assert_eq!(
        (
            h.stoat.modal_scrim(),
            h.stoat.modal_dim(),
            frame_scrims(&mut h)
        ),
        (None, 0.65, [Vec::new(), Vec::new()]),
    );
}

/// The search prompt paints no box, so it neither lays the overlay nor fades
/// a pane.
#[test]
fn a_prompt_with_no_box_sends_no_scrim() {
    let mut h = dimming_harness(stoatty_protocol::PROTOCOL_VERSION);
    h.type_keys("/");
    assert_eq!(
        (
            h.stoat.modal_scrim(),
            h.stoat.modal_dim(),
            frame_scrims(&mut h)
        ),
        (None, 0.0, [Vec::new(), Vec::new()]),
    );
}

/// A Glance lays no overlay and fades no pane, on a stoatty that draws a scrim
/// and on one before it.
#[test]
fn a_glance_dims_nothing() {
    let dims = [stoatty_protocol::PROTOCOL_VERSION, POOL_INSET_PROTOCOL].map(|protocol| {
        let mut h = dimming_harness(protocol);
        h.push_job("sleep 30");
        h.type_keys("escape space J k");
        (
            active_modal(&h.stoat),
            h.stoat.modal_scrim(),
            h.stoat.modal_dim(),
        )
    });
    assert_eq!(dims, [(Some(ActiveModal::JobGlance), None, 0.0); 2]);
}

/// The Query Finder dims as little as a Glance, since the file it writes a query over
/// stays in view around it.
#[test]
fn the_query_finder_dims_nothing() {
    let dims = [stoatty_protocol::PROTOCOL_VERSION, POOL_INSET_PROTOCOL].map(|protocol| {
        let mut h = dimming_harness(protocol);
        h.stoat.active_workspace_mut().git_root = "/test".into();
        h.write_file(".stoat/queries/first.kit", "take 1\n");
        action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenQueryFinder);
        (
            active_modal(&h.stoat),
            h.stoat.modal_scrim(),
            h.stoat.modal_dim(),
        )
    });
    assert_eq!(dims, [(Some(ActiveModal::QueryFinder), None, 0.0); 2]);
}

/// A frame lists each pane capture it shows whole for the UI thread, by its
/// hold's rect and capture tick. A frame under a modal lists none, since the
/// modal's box covers the pane rects.
#[test]
fn a_frame_lists_the_captures_it_shows_whole() {
    let mut h = stoat::test_harness::TestHarness::default();
    split_pair(&mut h);
    let mut buf = Buffer::empty(h.stoat.size());
    let (holds, bare) = h.stoat.paint_into(&mut buf, None);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenFileFinder);
    h.settle();
    let (_, under_modal) = h.stoat.paint_into(&mut buf, None);

    let held: Vec<(Rect, u64)> = holds.iter().map(|hold| (hold.rect, hold.capture)).collect();
    assert_eq!((held.len(), bare, under_modal), (2, held, Vec::new()));
}

/// A frame lists a terminal pane by the tick that last changed its cells. The
/// UI thread then compares the rows that a shell's output replaced, and it
/// compares none of an idle shell's rows beside a busy editor.
///
/// Two shells take the same steps in one pane, so the output of the second
/// brings its screen to the generation that the pane showed of the first.
#[test]
fn a_terminal_pane_lists_the_tick_of_its_last_output() {
    let mut h = stoat::test_harness::TestHarness::default();
    split_pair(&mut h);
    let left = h.stoat.active_workspace().panes.split_pane_ids()[0];

    let frames_since_change = [(); 2].map(|()| {
        let term_id = {
            let ws = h.stoat.active_workspace_mut();
            let term_id = insert_term_session(ws);
            ws.panes.pane_mut(left).view = View::Terminal(term_id);
            term_id
        };

        ["", "x", ""].map(|output| {
            if !output.is_empty() {
                let ws = h.stoat.active_workspace_mut();
                ws.terms[term_id].term.feed(output.as_bytes());
            }
            repaint_focused_pane(&mut h);
            let mut buf = Buffer::empty(h.stoat.size());
            let (_, captures) = h.stoat.paint_into(&mut buf, None);

            let area = h.stoat.active_workspace().panes.pane(left).area;
            let listed = captures.iter().find(|(rect, _)| *rect == area);
            listed.map(|(_, tick)| h.stoat.render_tick - tick)
        })
    });

    assert_eq!(
        frames_since_change,
        [[Some(0), Some(0), Some(1)]; 2],
        "a shell's first frame and its output should each list their own tick, \
         and the idle frame after them the tick of the output",
    );
}

/// A pane that a workspace switch puts at the rect of the last workspace's
/// pane lists its own capture tick there. The UI thread then compares the
/// rect, rather than keep the last workspace's cells on screen.
#[test]
fn a_workspace_switch_lists_another_tick_at_the_same_rect() {
    let mut h = stoat::test_harness::TestHarness::default();
    let a = h.write_file("a.txt", "alpha\n");
    h.open_file(&a);
    let mut buf = Buffer::empty(h.stoat.size());
    let (_, before) = h.stoat.paint_into(&mut buf, None);
    h.type_action("NewWorkspace()");
    let b = h.write_file("b.txt", "bravo\n");
    h.open_file(&b);
    let (_, after) = h.stoat.paint_into(&mut buf, None);

    let rects = |captures: &[(Rect, u64)]| -> Vec<Rect> {
        captures.iter().map(|&(rect, _)| rect).collect()
    };
    assert_eq!(
        (rects(&before), after.len(), before == after),
        (rects(&after), 1, false),
    );
}

/// A held screen row moves the scroll inside the paint, so the frame that
/// applies it captures nothing. A later frame back at the scroll the hold left
/// shows the same rows that a repaint of that scroll paints.
#[test]
fn a_held_screen_row_leaves_no_capture_under_the_scroll_it_moved() {
    let mut h = stoat::test_harness::TestHarness::default();
    let text: String = (1..=60).map(|n| format!("{n}\n")).collect();
    let path = h.write_file("long.txt", &text);
    h.open_file(&path);
    h.type_keys("3 0 G");
    let _ = h.stoat.render();
    let _ = h.stoat.render();
    let scroll = |h: &mut stoat::test_harness::TestHarness| {
        app::focused_editor_mut(&mut h.stoat).map_or(0, |editor| editor.scroll_row)
    };
    let before = scroll(&mut h);

    if let Some(editor) = app::focused_editor_mut(&mut h.stoat) {
        editor.held_screen_row = Some(0);
    }
    let _ = h.stoat.render();
    let held = scroll(&mut h);
    if let Some(editor) = app::focused_editor_mut(&mut h.stoat) {
        editor.scroll_row = before;
    }
    let replayed = frame_output(&mut h);

    h.stoat.surface.pane_cache.clear();
    let repainted = frame_output(&mut h);
    assert_eq!(
        (held != before, &replayed.0),
        (true, &repainted.0),
        "the hold moved the scroll, and the frame back at the old scroll matches a repaint",
    );
}

/// Render one frame and return each split pane's content lane, in pane order,
/// and then the status lane.
fn pane_lanes(h: &mut stoat::test_harness::TestHarness) -> Vec<Vec<u8>> {
    let _ = h.stoat.render();
    split_lanes(h)
}

/// Each split pane's content lane, in pane order, and then the status lane, as
/// the last frame left them.
fn split_lanes(h: &stoat::test_harness::TestHarness) -> Vec<Vec<u8>> {
    let indices: Vec<u32> = h
        .stoat
        .active_workspace()
        .panes
        .split_panes()
        .map(|(_, pane)| pane.index)
        .collect();
    indices
        .into_iter()
        .map(content_lane)
        .chain([STATUS_LANE])
        .map(|lane| h.stoat.surface.apc_scene.lane_bytes(lane).to_vec())
        .collect()
}

/// A replayed pane puts its content back into its content lane, and the status
/// rows paint into a lane of their own, so stoatty still receives only the lane
/// that changed.
///
/// The test above reads the lanes end to end. A status row written into a
/// content lane reads the same there, so this compares each lane by id.
#[test]
fn a_replayed_pane_keeps_its_content_lane_beside_the_status_lane() {
    let mut h = stoat::test_harness::TestHarness::default();
    split_pair(&mut h);

    h.type_keys("i");
    h.type_text("X");
    h.settle();

    repaint_focused_pane(&mut h);
    let painted_before = h.stoat.pane_paints;
    let replayed = pane_lanes(&mut h);
    assert_eq!(
        h.stoat.pane_paints - painted_before,
        1,
        "the other pane replayed"
    );

    h.stoat.surface.pane_cache.clear();
    let repainted = pane_lanes(&mut h);

    assert!(
        replayed.iter().all(|lane| !lane.is_empty()),
        "every content lane and the status lane hold components"
    );
    assert_eq!(
        replayed, repainted,
        "each lane holds what a repaint puts there"
    );
}

/// Every split pane's status row rides one lane apart from the panes' content,
/// so a cursor move resends the rows alone. The lane holds one row per pane,
/// over that pane's columns, and nothing else.
#[test]
fn the_status_lane_holds_the_status_rows_alone() {
    let mut h = stoat::test_harness::TestHarness::default();
    diff_pair(&mut h);
    let _ = h.stoat.render();

    // A run rides in sixteenths of a cell, so this reads its cell.
    let text_cells = |lane: u32| -> Vec<(i16, i16)> {
        command::decode_stream(h.stoat.surface.apc_scene.lane_bytes(lane))
            .into_iter()
            .filter_map(|cmd| match cmd {
                command::Command::TextRun(run) => {
                    Some((run.col.div_euclid(16), run.row.div_euclid(16)))
                },
                _ => None,
            })
            .collect()
    };
    let (band, size, status_rows) = (
        h.stoat.surface.single_minimap_rect,
        h.stoat.size(),
        h.stoat.status_rows(),
    );
    let rows: Vec<Rect> = h
        .stoat
        .active_workspace()
        .panes
        .split_panes()
        .filter_map(|(_, pane)| stoat::render::pane_status_row(pane.area, band, size, status_rows))
        .collect();
    let on = |row: &Rect, (col, y): (i16, i16)| {
        y == row.y as i16 && (row.x as i16..row.right() as i16).contains(&col)
    };

    let status = text_cells(STATUS_LANE);
    assert_eq!(
        (
            rows.len(),
            rows.iter()
                .all(|row| status.iter().any(|&cell| on(row, cell))),
            status
                .iter()
                .all(|&cell| rows.iter().any(|row| on(row, cell))),
        ),
        (2, true, true),
        "each pane's row holds runs, and every run lies on a pane's row: {status:?}"
    );
    for (_, pane) in h.stoat.active_workspace().panes.split_panes() {
        let content = text_cells(content_lane(pane.index));
        assert!(
            !content.is_empty()
                && content
                    .iter()
                    .all(|&cell| rows.iter().all(|row| !on(row, cell))),
            "a content lane holds none of the rows, got {content:?}"
        );
    }
}

/// A focused pane whose inputs stand still replays as an unfocused one does,
/// so a frame drawn for anything else, such as a modal keystroke, skips its
/// paint.
#[test]
fn a_focused_pane_replays_an_unchanged_frame() {
    let mut h = stoat::test_harness::TestHarness::default();
    split_pair(&mut h);
    let _ = h.stoat.render();

    let painted_before = h.stoat.pane_paints;
    let _ = h.stoat.render();
    assert_eq!(
        h.stoat.pane_paints - painted_before,
        0,
        "both panes replay, the focused one included"
    );
}

/// Each input only a focused pane reads repaints that pane, and the
/// unfocused pane beside it still replays.
#[test]
fn a_focused_pane_repaints_when_an_input_it_reads_moves() {
    type Change = fn(&mut stoat::test_harness::TestHarness);
    let changes: [(&str, Change); 5] = [
        ("a cursor move", |h| h.type_keys("l")),
        ("an insert flip", |h| h.type_keys("i")),
        ("a hover move", |h| h.stoat.hover_cell = Some((3, 1))),
        ("a token channel change", |h| {
            let ws = h.stoat.active_workspace_mut();
            let View::Editor(id) = ws.panes.pane(ws.panes.focus()).view else {
                panic!("the focused pane shows an editor");
            };
            let editor = &mut ws.editors[id];
            let buffer = editor.buffer_id;
            editor.display_map.invalidate_semantic_highlights(buffer);
        }),
        ("an open LSP status card", |h| {
            h.stoat.lsp_status_pinned = true
        }),
    ];

    // Counted across the change too, since a typed key's capture paints the
    // frame the key leaves.
    for (change, apply) in changes {
        let mut h = stoat::test_harness::TestHarness::default();
        split_pair(&mut h);
        let _ = h.stoat.render();

        let painted_before = h.stoat.pane_paints;
        apply(&mut h);
        let _ = h.stoat.render();
        assert_eq!(
            h.stoat.pane_paints - painted_before,
            1,
            "{change} repaints the focused pane alone"
        );
    }
}

/// A set of line notes that lands on a steady pane repaints that pane alone.
/// A file's first set has the revision 0 of its unedited text, and the pane
/// tells it from no set all the same.
#[test]
fn a_set_of_notes_that_lands_repaints_its_pane() {
    let mut h = stoat::test_harness::TestHarness::default();
    split_pair(&mut h);
    let _ = h.stoat.render();

    let painted_before = h.stoat.pane_paints;
    let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
    let at = editor
        .display_map
        .buffer_snapshot()
        .anchor_at(0, Bias::Right);
    editor.marks = Some(Arc::new(LineMarks {
        revision: 0,
        notes: vec![LineNote {
            at,
            kind: NoteKind::Quiet,
            text: "a note".to_string(),
            chip: None,
        }],
        ..LineMarks::default()
    }));
    let _ = h.stoat.render();

    assert_eq!(
        h.stoat.pane_paints - painted_before,
        1,
        "the noted pane repaints alone"
    );
}

/// A path the focused editor comes to hold for a value deep in its cursor's
/// line repaints that pane alone, though no edit, move, or set of notes
/// comes with it.
#[test]
fn a_cursor_path_note_that_lands_repaints_its_pane() {
    let mut h = stoat::test_harness::TestHarness::default();
    split_pair(&mut h);
    let _ = h.stoat.render();

    let painted_before = h.stoat.pane_paints;
    let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
    editor.data_path = Some((0, 0, "$.a.b.c".to_string(), true));
    let _ = h.stoat.render();

    assert_eq!(
        h.stoat.pane_paints - painted_before,
        1,
        "the noted pane repaints alone"
    );
}

/// The bytes the status lane held in the last frame.
fn status_lane_bytes(h: &stoat::test_harness::TestHarness) -> Vec<u8> {
    h.stoat.surface.apc_scene.lane_bytes(STATUS_LANE).to_vec()
}

/// Each input only the status row reads moves that row alone. The focused
/// pane's content replays under the row, and the frame matches a repaint.
#[test]
fn a_status_row_change_replays_the_focused_pane_content() {
    type Change = fn(&mut stoat::test_harness::TestHarness);
    let changes: [(&str, Change); 2] = [
        ("a pending count", |h| h.type_keys("3")),
        ("a status message", |h| {
            h.stoat.pending_message = Some("saved".to_owned())
        }),
    ];

    // Counted across the change too, since a typed key's capture paints the
    // frame the key leaves.
    for (change, apply) in changes {
        let mut h = stoat::test_harness::TestHarness::default();
        split_pair(&mut h);
        let _ = h.stoat.render();
        let row_before = status_lane_bytes(&h);

        let painted_before = h.stoat.pane_paints;
        apply(&mut h);
        let replayed = frame_output(&mut h);
        assert_eq!(
            (
                h.stoat.pane_paints - painted_before,
                status_lane_bytes(&h) != row_before
            ),
            (0, true),
            "{change} moves the status row and replays both panes' content"
        );

        h.stoat.surface.pane_cache.clear();
        let repainted = frame_output(&mut h);
        assert_eq!(replayed.0, repainted.0, "{change}: the cells match");
        assert_eq!(replayed.1, repainted.1, "{change}: the scene bytes match");
        assert_eq!(replayed.2, repainted.2, "{change}: the spans match");
    }
}

/// A running diff warm's spinner sits on the focused status row, so each tick
/// moves that row alone. The tick's frame replays the pane's content under the
/// next glyph and matches a repaint.
#[test]
fn a_spinner_tick_replays_the_focused_pane_content() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.stoatty = true;
    let path = h.write_file("a.rs", "fn main() {}\n");
    h.open_file(&path);
    h.stoat.set_diff_warm_auto(true);
    h.stoat.settings.review_precompute = Some(true);
    stoat::diff_warm::ensure_diff_warm(&mut h.stoat);
    // The first paint installs the wrap width, which moves the paint version
    // past the key it captured. The second captures the settled key.
    let _ = h.stoat.render();
    let _ = h.stoat.render();
    let row_before = status_lane_bytes(&h);

    let painted_before = h.stoat.pane_paints;
    let tick = h.stoat.frame_tick(0.1);
    let ticked = frame_output(&mut h);
    assert_eq!(
        (
            tick,
            h.stoat.pane_paints - painted_before,
            status_lane_bytes(&h) != row_before
        ),
        (UpdateEffect::Redraw, 0, true),
        "the tick draws a frame that moves the status row and replays the content"
    );

    h.stoat.surface.pane_cache.clear();
    let repainted = frame_output(&mut h);
    assert_eq!(ticked.0, repainted.0, "the cells match");
    assert_eq!(ticked.1, repainted.1, "the scene bytes match");
    assert_eq!(ticked.2, repainted.2, "the undercurl spans match");
}

/// Collapsing a selection leaves the cursor where it was, so the status row
/// reads the same while the selection's highlight goes. Only the selection set
/// tells the two frames apart.
#[test]
fn a_collapsed_selection_repaints_the_focused_pane() {
    let mut h = stoat::test_harness::TestHarness::default();
    split_pair(&mut h);
    h.type_keys("w");
    let _ = h.stoat.render();

    let painted_before = h.stoat.pane_paints;
    h.type_keys(";");
    let _ = h.stoat.render();
    assert_eq!(
        h.stoat.pane_paints - painted_before,
        1,
        "the collapse repaints the focused pane"
    );
}

/// A focused changes view over `count` changed Rust files, in a window that
/// shows the first few, with every excerpt parsed and painted until the
/// pane's key holds.
///
/// Each file opens with a comment, so a character typed at the comment's end
/// restyles that row once the file's parse lands. `minimap` decides whether
/// the changes strip shows the stack.
///
/// The view numbers its lines absolutely, so a bare cursor's step paints no
/// cell. Relative numbers count from the cursor's line, and a step to another
/// line moves every one of them.
fn changes_view(count: usize, minimap: bool) -> stoat::test_harness::TestHarness {
    let mut h = stoat::test_harness::TestHarness::with_size(100, 12);
    h.stoat.stoatty = true;
    h.stoat.minimap_override = Some(minimap);
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    h.stoat.set_diff_warm_auto(true);
    let files: Vec<(String, String, String)> = (0..count)
        .map(|i| {
            (
                format!("f{i}.rs"),
                format!("// file {i}\nfn f() {{}}\n"),
                format!("// file {i}\nfn g() {{}}\n"),
            )
        })
        .collect();
    let files: Vec<(&str, &str, &str)> = files
        .iter()
        .map(|(path, base, work)| (path.as_str(), base.as_str(), work.as_str()))
        .collect();
    h.stage_review_scenario("/repo", &files);
    h.open_file(Path::new("/repo/f0.rs"));
    h.cover_with_diff_changes(false);
    h.settle_diff_jobs();
    finish_parse(&mut h);
    h.stoat.drive_parse_jobs();
    for _ in 0..4 {
        let _ = h.stoat.render();
    }
    h
}

/// The focused changes view's state.
fn changes_state(h: &mut stoat::test_harness::TestHarness) -> &mut DiffChangesState {
    let ws = h.stoat.active_workspace_mut();
    let id = ws
        .focused_diff_changes_id()
        .expect("a focused changes view");
    &mut ws.diff_changes_views[id]
}

/// Move the tokens of excerpt `index`'s editor, as a landed parse does.
fn restyle_excerpt(h: &mut stoat::test_harness::TestHarness, index: usize) {
    let (editor_id, buffer) = {
        let excerpt = &changes_state(h).excerpts[index];
        (excerpt.editor_id, excerpt.buffer_id)
    };
    h.stoat.active_workspace_mut().editors[editor_id]
        .display_map
        .invalidate_semantic_highlights(buffer);
}

/// A changes view whose content stands still replays it under a fresh status
/// row, and the frame matches a repaint lane by lane. The row rides the
/// pane's status lane, so the replayed content holds none of it.
#[test]
fn a_replayed_changes_view_paints_what_repainting_it_would() {
    let mut h = changes_view(8, true);
    h.stoat.pending_message = Some("saved".to_owned());

    let painted_before = h.stoat.pane_paints;
    let replayed = frame_output(&mut h);
    let replayed_lanes = split_lanes(&h);
    let replay_paints = h.stoat.pane_paints - painted_before;

    h.stoat.surface.pane_cache.clear();
    let repainted = frame_output(&mut h);
    assert_eq!(replay_paints, 0, "the status message replays the content");
    assert_eq!(replayed.0, repainted.0, "the cells match");
    assert_eq!(replayed.1, repainted.1, "the scene bytes match");
    assert_eq!(replayed_lanes, split_lanes(&h), "each lane matches");
    assert_eq!(replayed.2, repainted.2, "the undercurl spans match");
}

/// Each input the changes view paints from repaints the pane. A landing in an
/// excerpt below the window paints nothing there, so the pane replays.
#[test]
fn a_changes_view_repaints_only_when_what_it_shows_moves() {
    type Change = fn(&mut stoat::test_harness::TestHarness);
    let changes: [(&str, Change, u64); 5] = [
        (
            "a move to the next file",
            |h| {
                // f0.rs shows three rows, so the third step crosses into f1.rs.
                for _ in 0..3 {
                    action_handlers::dispatch(&mut h.stoat, &stoat_action::DiffChangesNext);
                }
            },
            1,
        ),
        ("a landing in a shown excerpt", |h| restyle_excerpt(h, 1), 1),
        ("a scroll", |h| changes_state(h).scroll += 1, 1),
        ("a dial step", |h| h.stoat.diff_soften = 1, 1),
        ("a landing below the window", |h| restyle_excerpt(h, 7), 0),
    ];

    for (change, apply, paints) in changes {
        let mut h = changes_view(8, false);
        let painted_before = h.stoat.pane_paints;
        apply(&mut h);
        let _ = h.stoat.render();
        assert_eq!(h.stoat.pane_paints - painted_before, paints, "{change}");
    }
}

/// The focused excerpt's editor.
fn stack_editor(h: &mut stoat::test_harness::TestHarness) -> &mut EditorState {
    let editor_id = {
        let state = changes_state(h);
        state.excerpts[state.focused].editor_id
    };
    &mut h.stoat.active_workspace_mut().editors[editor_id]
}

/// The focused excerpt's cursor cell, the cursor the stack last followed, and
/// the screen rect of the excerpt's text, which cursor popups place against.
type StackCursor = (Option<(u16, u16)>, Option<(EditorId, Point)>, Option<Rect>);

fn stack_cursor(h: &mut stoat::test_harness::TestHarness) -> StackCursor {
    let followed = changes_state(h).followed_cursor;
    let editor = stack_editor(h);
    (editor.cursor_screen_cell, followed, editor.text_rect)
}

/// A step inside the window moves a bare cursor that the terminal draws, which
/// paints no cell, so the changes view replays its paint. The replay records
/// the cursor's cell and the cursor the stack followed as a repaint does.
#[test]
fn a_step_inside_the_window_replays_and_records_the_cursor() {
    let mut h = changes_view(8, false);
    let painted = h.stoat.pane_paints;

    action_handlers::dispatch(&mut h.stoat, &stoat_action::DiffChangesNext);
    let _ = h.stoat.render();
    let replayed = (h.stoat.pane_paints - painted, stack_cursor(&mut h));
    h.stoat.surface.pane_cache.clear();
    let _ = h.stoat.render();
    let repainted = stack_cursor(&mut h);
    assert_eq!(
        (replayed, repainted.0.is_some()),
        ((0, repainted), true),
        "the step replays, with the cell and the followed cursor a repaint records",
    );
}

/// Select the first four characters of the focused excerpt's file, with the
/// cursor at the start of the selection when `reversed` is set and at its end
/// otherwise.
fn widen_stack_selection(h: &mut stoat::test_harness::TestHarness, reversed: bool) {
    let editor = stack_editor(h);
    let buffer = editor.display_map.buffer_snapshot();
    let (start, end) = (
        buffer.anchor_at(0, Bias::Left),
        buffer.anchor_at(4, Bias::Right),
    );
    editor
        .selections
        .set_single_range(start, end, reversed, SelectionGoal::None);
}

/// A cursor move repaints the changes view where it paints a cell. A selection
/// wider than its cursor washes the cells past the cursor on either side, and
/// a second cursor paints a block. So does the one cursor without a live
/// scene, and under a modal that takes the terminal cursor.
#[test]
fn a_cursor_move_that_paints_a_cell_repaints_the_changes_view() {
    type Change = fn(&mut stoat::test_harness::TestHarness);
    let changes: [(&str, Change, Change); 5] = [
        (
            "a selection past its cursor",
            |_| {},
            |h| widen_stack_selection(h, true),
        ),
        (
            "a selection before its cursor",
            |_| {},
            |h| widen_stack_selection(h, false),
        ),
        (
            "a second cursor",
            |_| {},
            |h| {
                let editor = stack_editor(h);
                let buffer = editor.display_map.buffer_snapshot();
                editor.selections.add_range(10..11, false, &buffer);
            },
        ),
        (
            "a step with the cursor in the cells",
            |h| h.stoat.stoatty = false,
            |h| {
                action_handlers::dispatch(&mut h.stoat, &stoat_action::DiffChangesNext);
            },
        ),
        (
            "a cursor under a modal that takes the terminal cursor",
            |h| {
                action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCommandPalette);
            },
            |h| stoat::diff_changes::place_cursor(stack_editor(h), Point::new(1, 0)),
        ),
    ];

    for (change, setup, apply) in changes {
        let mut h = changes_view(8, false);
        setup(&mut h);
        for _ in 0..3 {
            let _ = h.stoat.render();
        }
        let painted = h.stoat.pane_paints;
        apply(&mut h);
        let _ = h.stoat.render();
        assert_eq!(h.stoat.pane_paints - painted, 1, "{change}");
    }
}

/// A replay with the focused excerpt scrolled out of the window leaves the
/// excerpt's cursor as a repaint leaves it, since neither lays that excerpt
/// out.
#[test]
fn a_replay_with_the_focused_excerpt_scrolled_off_leaves_its_cursor() {
    let mut h = changes_view(8, false);
    changes_state(&mut h).scroll = 8;
    for _ in 0..3 {
        let _ = h.stoat.render();
    }
    let painted = h.stoat.pane_paints;

    h.stoat.pending_message = Some("saved".to_owned());
    let _ = h.stoat.render();
    let replayed = (h.stoat.pane_paints - painted, stack_cursor(&mut h));
    h.stoat.surface.pane_cache.clear();
    let _ = h.stoat.render();
    assert_eq!(
        replayed,
        (0, stack_cursor(&mut h)),
        "the frame replays and leaves the cursor as a repaint does",
    );
}

/// A bare cursor placed below the window paints no cell, but the paint
/// scrolls the stack to show it, so that frame paints rather than replays.
#[test]
fn a_bare_cursor_placed_past_the_window_scrolls_the_stack_in_a_paint() {
    let mut h = stoat::test_harness::TestHarness::with_size(100, 12);
    h.stoat.stoatty = true;
    h.stoat.minimap_override = Some(false);
    h.stoat.set_diff_warm_auto(true);
    let base: String = (0..40).map(|n| format!("line {n}\n")).collect();
    h.stage_review_scenario("/repo", &[("a.rs", &base, &base.replace("line", "LINE"))]);
    h.open_file(Path::new("/repo/a.rs"));
    h.cover_with_diff_changes(false);
    h.settle_diff_jobs();
    for _ in 0..4 {
        let _ = h.stoat.render();
    }
    let (painted, before) = (h.stoat.pane_paints, changes_state(&mut h).scroll);

    stoat::diff_changes::place_cursor(stack_editor(&mut h), Point::new(30, 0));
    let _ = h.stoat.render();
    assert_eq!(
        (
            h.stoat.pane_paints - painted,
            changes_state(&mut h).scroll > before
        ),
        (1, true),
        "the frame paints and scrolls to the cursor",
    );
}

/// A cursor move past the window scrolls the stack inside the paint, so that
/// frame captures nothing. A later frame back at the scroll the move left
/// shows what a repaint of that scroll shows.
#[test]
fn a_cursor_follow_leaves_no_capture_under_the_scroll_it_moved() {
    let mut h = changes_view(8, false);
    let before = changes_state(&mut h).scroll;
    action_handlers::dispatch(&mut h.stoat, &stoat_action::DiffChangesLast);
    let _ = h.stoat.render();
    let followed = changes_state(&mut h).scroll;

    changes_state(&mut h).scroll = before;
    let replayed = frame_output(&mut h);
    h.stoat.surface.pane_cache.clear();
    let repainted = frame_output(&mut h);
    assert_eq!(
        (followed != before, &replayed.0),
        (true, &repainted.0),
        "the move scrolled, and the frame back at the old scroll matches a repaint",
    );
}

/// A cursor placed under the pinned rows scrolls the stack up inside the
/// paint, so that frame paints and captures nothing. The cursor's row is its
/// file's first row, so the stack scrolls back until the file's header and
/// Scope row show in place. A later frame back at the scroll the move left
/// shows what a repaint of that scroll shows.
#[test]
fn a_cursor_under_the_pinned_header_leaves_no_capture_under_the_scroll() {
    let mut h = changes_view(8, false);
    let first = {
        let state = changes_state(&mut h);
        state.excerpts[0].top + stoat::diff_changes::header_rows(&state.excerpts[0])
    };
    stoat::diff_changes::place_cursor(stack_editor(&mut h), Point::new(1, 0));
    let _ = h.stoat.render();
    changes_state(&mut h).scroll = first;
    let _ = h.stoat.render();
    let painted = h.stoat.pane_paints;

    stoat::diff_changes::place_cursor(stack_editor(&mut h), Point::new(0, 0));
    let _ = h.stoat.render();
    let (paints, uncovered) = (h.stoat.pane_paints - painted, changes_state(&mut h).scroll);
    changes_state(&mut h).scroll = first;
    let replayed = (frame_output(&mut h), stack_cursor(&mut h));
    h.stoat.surface.pane_cache.clear();
    let repainted = frame_output(&mut h);
    assert_eq!(
        (paints, uncovered, &replayed.0.0, replayed.1),
        (1, 0, &repainted.0, stack_cursor(&mut h)),
        "the move painted and scrolled to the file's header, and the frame back at the old \
         scroll matches a repaint, cursor included",
    );
}

/// A held screen row scrolls the stack inside the paint, so the frame that
/// applies it captures nothing. A later frame back at the scroll the hold
/// left shows what a repaint of that scroll shows.
#[test]
fn a_held_stack_row_leaves_no_capture_under_the_scroll_it_moved() {
    let mut h = changes_view(8, false);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::DiffChangesNext);
    for _ in 0..3 {
        let _ = h.stoat.render();
    }
    let before = changes_state(&mut h).scroll;

    changes_state(&mut h).held_screen_row = Some(0);
    let _ = h.stoat.render();
    let held = changes_state(&mut h).scroll;
    changes_state(&mut h).scroll = before;
    let replayed = (frame_output(&mut h), stack_cursor(&mut h));
    h.stoat.surface.pane_cache.clear();
    let repainted = frame_output(&mut h);
    assert_eq!(
        (held != before, &replayed.0.0, replayed.1),
        (true, &repainted.0, stack_cursor(&mut h)),
        "the hold scrolled, and the frame back at the old scroll matches a repaint, cursor \
         included",
    );
}

/// Under stoatty a changes view parks the terminal cursor on the cell of the
/// focused excerpt's cursor, in the second file as in the first. A step inside
/// the window replays the paint, and the terminal cursor moves to the next row.
#[test]
fn the_terminal_cursor_sits_on_the_focused_excerpts_cursor() {
    let mut h = changes_view(8, false);
    // f0.rs shows three rows, so the third step crosses into f1.rs.
    for _ in 0..3 {
        action_handlers::dispatch(&mut h.stoat, &stoat_action::DiffChangesNext);
    }
    for _ in 0..3 {
        let _ = h.stoat.render();
    }
    let text = stack_editor(&mut h)
        .text_rect
        .expect("the paint laid the focused excerpt out");
    let painted = h.stoat.primary_cursor_screen_pos();

    let paints = h.stoat.pane_paints;
    action_handlers::dispatch(&mut h.stoat, &stoat_action::DiffChangesNext);
    let _ = h.stoat.render();
    assert_eq!(
        (
            changes_state(&mut h).focused,
            painted,
            h.stoat.pane_paints - paints,
            h.stoat.primary_cursor_screen_pos()
        ),
        (1, Some((text.x, text.y)), 0, Some((text.x, text.y + 1))),
        "the painted frame and the replayed step each park the cursor on its cell",
    );
}

/// A changes view parks no terminal cursor while its focused excerpt is outside
/// the window. That holds on the paint that scrolls the excerpt off. It also
/// holds on a replay of that paint after a held row laid the excerpt out at
/// another scroll.
#[test]
fn a_focused_excerpt_outside_the_window_parks_no_terminal_cursor() {
    let mut h = changes_view(8, false);
    let paints = h.stoat.pane_paints;
    changes_state(&mut h).scroll = 8;
    let _ = h.stoat.render();
    let scrolled_off = (
        h.stoat.pane_paints - paints,
        h.stoat.primary_cursor_screen_pos(),
    );

    changes_state(&mut h).held_screen_row = Some(0);
    let _ = h.stoat.render();
    let text = stack_editor(&mut h)
        .text_rect
        .expect("the held row laid the focused excerpt out");
    let held = h.stoat.primary_cursor_screen_pos();
    changes_state(&mut h).scroll = 8;
    let paints = h.stoat.pane_paints;
    let _ = h.stoat.render();
    assert_eq!(
        (
            scrolled_off,
            held,
            h.stoat.pane_paints - paints,
            h.stoat.primary_cursor_screen_pos()
        ),
        ((1, None), Some((text.x, text.y)), 0, None),
        "no cursor off the window, one at the held row, and none on the replay",
    );
}

/// A scroll past the stack's last page is clamped by the paint, so no frame
/// replays over it and leaves the scroll unclamped.
#[test]
fn a_scroll_past_the_last_page_is_clamped_on_every_frame() {
    let mut h = changes_view(8, false);
    let clamped: Vec<usize> = (0..2)
        .map(|_| {
            changes_state(&mut h).scroll = 10_000;
            let _ = h.stoat.render();
            changes_state(&mut h).scroll
        })
        .collect();
    assert_eq!(
        (clamped[0] < 10_000, clamped[1]),
        (true, clamped[0]),
        "each frame clamps the scroll to the last page",
    );
}

/// A parse that restyles an excerpt scrolled out of the changes view's window
/// earns no frame, with or without the changes strip, since the strip draws
/// every row in one gray. A render after it replays the pane.
#[test]
fn a_landing_in_a_scrolled_off_excerpt_earns_no_frame() {
    let outcomes: Vec<(bool, u64)> = [false, true]
        .into_iter()
        .map(|minimap| {
            let mut h = changes_view(8, minimap);
            // The last excerpt paints once and then scrolls off, so its
            // editor keeps the viewport that paint left.
            action_handlers::dispatch(&mut h.stoat, &stoat_action::DiffChangesLast);
            let _ = h.stoat.render();
            action_handlers::dispatch(&mut h.stoat, &stoat_action::DiffChangesFirst);
            for _ in 0..3 {
                let _ = h.stoat.render();
            }

            let ws = h.stoat.active_workspace();
            let last = ws
                .buffers
                .id_for_path(Path::new("/repo/f7.rs"))
                .expect("the stack opens the last file");
            ws.buffers
                .get(last)
                .expect("buffer")
                .write()
                .expect("buffer poisoned")
                .edit(9..9, "x");
            finish_parse(&mut h);
            let earned = h.stoat.drive_parse_jobs();
            let painted_before = h.stoat.pane_paints;
            let _ = h.stoat.render();
            (earned, h.stoat.pane_paints - painted_before)
        })
        .collect();
    assert_eq!(
        outcomes,
        [(false, 0), (false, 0)],
        "(earned, panes painted) without and with the changes strip",
    );
}

/// A held motion key moves the focused pane's key on every frame, so a
/// capture there never replays. The pane captures the run's first frame
/// alone. Once its key holds, it captures again and goes back to replaying.
///
/// Each key goes straight to the session with one frame after it, as a held
/// key arrives. The harness paints a second frame per key, which holds the
/// key still and ends the run.
#[test]
fn a_run_of_motion_frames_captures_the_focused_pane_once() {
    let mut h = stoat::test_harness::TestHarness::default();
    split_pair(&mut h);
    let _ = h.stoat.render();

    let captured_before = h.stoat.pane_captures;
    for _ in 0..3 {
        let _ = h.stoat.update(Event::Key(KeyEvent::new(
            KeyCode::Char('l'),
            KeyModifiers::NONE,
        )));
        let _ = h.stoat.render();
    }
    assert_eq!(
        h.stoat.pane_captures - captured_before,
        1,
        "three moving frames capture once"
    );

    let held: Vec<(u64, u64)> = (0..2)
        .map(|_| {
            let (paints, captures) = (h.stoat.pane_paints, h.stoat.pane_captures);
            let _ = h.stoat.render();
            (
                h.stoat.pane_paints - paints,
                h.stoat.pane_captures - captures,
            )
        })
        .collect();
    assert_eq!(
        held,
        [(1, 1), (0, 0)],
        "the first held frame paints and captures, and the next replays"
    );
}

/// A skipped capture drops the paint the entry held, so a replay only ever
/// puts back the pane's last paint. A key that comes back to the value an
/// earlier frame captured repaints.
#[test]
fn a_key_that_comes_back_after_a_skipped_capture_repaints() {
    let mut h = stoat::test_harness::TestHarness::default();
    split_pair(&mut h);
    let _ = h.stoat.render();

    let paints: Vec<u64> = [(3, 1), (4, 1), (3, 1)]
        .into_iter()
        .map(|cell| {
            h.stoat.hover_cell = Some(cell);
            frame_paints(&mut h)
        })
        .collect();
    assert_eq!(
        paints,
        [1, 1, 1],
        "the third frame repaints the key the first frame captured"
    );
}

/// The handshake answers after the first frames, so a scene goes live under
/// panes that painted their gutters into the cells. Both repaint to take the
/// rich gutter.
#[test]
fn a_scene_going_live_repaints_every_pane() {
    let mut h = stoat::test_harness::TestHarness::default();
    split_pair(&mut h);
    h.stoat.stoatty = false;
    let _ = h.stoat.render();
    let _ = h.stoat.render();

    h.stoat.stoatty = true;
    let painted_before = h.stoat.pane_paints;
    let _ = h.stoat.render();
    assert_eq!(
        h.stoat.pane_paints - painted_before,
        2,
        "both panes trade the cell gutter for the rich one"
    );
}

/// A parse installs its token channel into every editor on the buffer, so
/// the unfocused pane repaints with the new colors rather than replaying the
/// old ones.
#[test]
fn panes_on_one_buffer_both_repaint_when_a_parse_lands() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.stoatty = true;
    h.resize(120, 16);
    let path = h.write_file("a.rs", "fn main() {}\n");
    h.open_file(&path);
    h.type_action("SplitRight()");
    h.settle();
    let _ = h.stoat.render();

    h.type_keys("i");
    // Sent straight to the session. The harness's per-key capture drives the
    // pumps, which lands the parse in the same step as the edit.
    let _ = h.stoat.update(Event::Key(KeyEvent::new(
        KeyCode::Char('x'),
        KeyModifiers::NONE,
    )));
    let _ = h.stoat.render();

    // The background drive spawns the parse and installs it once the settle
    // between the two passes has run it.
    h.stoat.drive_background();
    h.settle();
    h.stoat.drive_background();
    let painted_before = h.stoat.pane_paints;
    let _ = h.stoat.render();
    assert_eq!(
        h.stoat.pane_paints - painted_before,
        2,
        "the landed parse restyles both panes on the buffer"
    );
}

/// A Rust file taller than the screen whose first line is a comment, with
/// `keys` typed and then an `x` sent straight to the session, so its parse is
/// still to run. The frame the `x` leaves is painted.
///
/// `minimap` false turns the minimap off before the first frame, so no strip
/// shows the buffer.
fn typed_into_comment(keys: &str, minimap: bool) -> stoat::test_harness::TestHarness {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.minimap_override = Some(minimap);
    let text = format!("// alpha beta\n{}", "fn a() {}\n".repeat(60));
    let path = h.write_file("a.rs", &text);
    h.open_file(&path);
    h.settle();
    h.type_keys(keys);
    let _ = h.stoat.update(Event::Key(KeyEvent::new(
        KeyCode::Char('x'),
        KeyModifiers::NONE,
    )));
    let _ = h.stoat.render();
    h
}

/// Spawn the parse the `x` left behind and run it, so its landing waits to be
/// installed.
fn finish_parse(h: &mut stoat::test_harness::TestHarness) {
    h.stoat.drive_parse_jobs();
    h.settle();
}

/// The address of the endpoint list the focused editor's highlight cache
/// holds.
fn cached_endpoints(h: &mut stoat::test_harness::TestHarness) -> Option<usize> {
    app::focused_editor_mut(&mut h.stoat)
        .and_then(|editor| editor.highlight_endpoint_cache.as_ref())
        .map(|cache| cache.endpoints().as_ptr() as usize)
}

/// A landing earns a frame only when it restyles what shows. A character
/// typed inside a comment grows the comment's token across it, and the screen
/// already shows it styled. One typed at the comment's end sits past the
/// token until the parse lands, so its row restyles. Scrolled out of view,
/// that row earns a frame only through a minimap strip, which shows the
/// whole file.
#[test]
fn a_parse_landing_earns_a_frame_only_when_it_restyles_what_shows() {
    let earned: Vec<bool> = [
        ("l l l i", false, false),
        ("A", false, false),
        ("A", false, true),
        ("A", true, true),
    ]
    .into_iter()
    .map(|(keys, minimap, scrolled)| {
        let mut h = typed_into_comment(keys, minimap);
        if scrolled {
            app::focused_editor_mut(&mut h.stoat)
                .expect("an editor")
                .scroll_row = 30;
            let _ = h.stoat.render();
        }
        finish_parse(&mut h);
        h.stoat.drive_parse_jobs()
    })
    .collect();
    assert_eq!(
        earned,
        [false, true, false, true],
        "inside the comment, at its end, then its end scrolled away without and with a strip",
    );
}

/// A landing that restyles nothing moves no generation, so the paint after it
/// reuses the endpoints the keystroke's frame carried instead of building them
/// again.
#[test]
fn a_parse_that_restyles_nothing_keeps_the_endpoint_cache() {
    let mut h = typed_into_comment("l l l i", true);
    let carried = cached_endpoints(&mut h);
    finish_parse(&mut h);
    h.stoat.drive_parse_jobs();
    let _ = h.stoat.render();
    assert_eq!(
        (carried.is_some(), cached_endpoints(&mut h)),
        (true, carried),
        "the frame after the landing serves the carried endpoints",
    );
}

/// The parse wake installs a landing and paints only a landing that earned a
/// frame.
#[test]
fn a_parse_wake_paints_only_an_earned_landing() {
    let published: Vec<bool> = ["l l l i", "A"]
        .into_iter()
        .map(|keys| {
            let mut h = typed_into_comment(keys, true);
            finish_parse(&mut h);
            published_on_parse_wake(&mut h)
        })
        .collect();
    assert_eq!(
        published,
        [false, true],
        "inside the comment, then at its end"
    );
}

/// Run the loop on the wake a finished parse left, then quit, and report
/// whether it published a frame.
///
/// Wakes other work left are taken first, so the parse wake is the only one
/// the loop sees before the quit.
fn published_on_parse_wake(h: &mut stoat::test_harness::TestHarness) -> bool {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        for notify in [&h.stoat.redraw_notify, &h.stoat.drain_notify] {
            let _ = tokio::time::timeout(std::time::Duration::ZERO, notify.notified()).await;
        }
        h.stoat.shutdown_handle().notify_one();

        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
        let (render_tx, render_rx) = watch::channel(None);
        let _keep = event_tx;
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            h.stoat.run(event_rx, render_tx),
        )
        .await
        .expect("run should quit")
        .expect("run ok");

        render_rx.borrow().is_some()
    })
}

/// A badge raised over the window's last row moves the segments of the status
/// row there out from under the box. The row paints on every frame, so the
/// content of the panes above it replays, and the frame matches a repaint.
#[test]
fn a_badge_over_the_status_row_replays_the_content_above_it() {
    let mut h = stoat::test_harness::TestHarness::default();
    split_pair(&mut h);
    h.type_action("FocusLeft()");
    let _ = h.stoat.render();

    repaint_focused_pane(&mut h);
    let painted_before = h.stoat.pane_paints;
    let _ = h.stoat.render();
    assert_eq!(
        h.stoat.pane_paints - painted_before,
        1,
        "with nothing moved, the unfocused right pane replays",
    );
    let row_before = status_lane_bytes(&h);

    h.stoat.active_workspace_mut().badges.insert(Badge {
        source: BadgeSource::Review,
        anchor: BadgeAnchor::BottomRight,
        state: BadgeState::Complete,
        label: "reviewing 1/3".to_owned(),
        detail: None,
    });
    repaint_focused_pane(&mut h);
    let painted_before = h.stoat.pane_paints;
    let raised = frame_output(&mut h);
    assert_eq!(
        (
            h.stoat.pane_paints - painted_before,
            status_lane_bytes(&h) != row_before
        ),
        (1, true),
        "the badge moves the status row, and the right pane's content replays",
    );

    h.stoat.surface.pane_cache.clear();
    let repainted = frame_output(&mut h);
    assert_eq!(raised.0, repainted.0, "the cells match");
    assert_eq!(raised.1, repainted.1, "the scene bytes match");
}

/// A diff view of a changed file in the left pane, unfocused beside a plain
/// file in the right pane. At width 240 each pane takes the two-column diff
/// layout.
fn diff_pair(h: &mut stoat::test_harness::TestHarness) {
    h.stoat.stoatty = true;
    h.resize(240, 16);
    h.stage_review_scenario(
        "/repo",
        &[(
            "a.rs",
            "fn keep() {}\nfn old() {}\n",
            "fn keep() {}\nfn new() {}\n",
        )],
    );
    h.stoat.set_diff_warm_auto(true);
    h.open_file(Path::new("/repo/a.rs"));
    let b = h.write_file("b.txt", "delta\necho\nfoxtrot\n");
    h.type_action("SplitRight()");
    h.open_file(&b);
    h.settle_diff_jobs();

    // A layout action closes a diff view, so no focus key leaves one beside
    // the focus. The left pane enters the view in place, as a click into a
    // layout that refused the widen leaves it.
    let ws = h.stoat.active_workspace_mut();
    let focused = ws.panes.focus();
    let left = ws
        .panes
        .split_panes()
        .find_map(|(id, pane)| match &pane.view {
            View::Editor(editor) if id != focused => Some(*editor),
            _ => None,
        })
        .expect("an unfocused editor pane");
    ws.editors[left].set_diff_view(true);
    h.settle();
    // The diff view's first paint installs its own wrap width and pairing,
    // which moves the paint version past the key that paint captured. The
    // second frame captures the settled key.
    let _ = h.stoat.render();
    let _ = h.stoat.render();
}

/// An unfocused diff pane replays as a plain pane does, and the replay paints
/// the same frame as a repaint.
#[test]
fn a_replayed_diff_pane_paints_what_repainting_it_would() {
    let mut h = stoat::test_harness::TestHarness::default();
    diff_pair(&mut h);

    h.type_keys("i");
    h.type_text("X");
    h.settle();

    repaint_focused_pane(&mut h);
    let painted_before = h.stoat.pane_paints;
    let replayed = frame_output(&mut h);
    assert_eq!(
        h.stoat.pane_paints - painted_before,
        1,
        "the edited pane painted and the diff pane replayed",
    );

    h.stoat.surface.pane_cache.clear();
    let painted_before = h.stoat.pane_paints;
    let repainted = frame_output(&mut h);
    assert_eq!(
        h.stoat.pane_paints - painted_before,
        2,
        "and with the cache emptied both panes paint",
    );

    assert_eq!(replayed.0, repainted.0, "the cells match");
    assert_eq!(replayed.1, repainted.1, "the scene bytes match");
    assert_eq!(replayed.2, repainted.2, "the undercurl spans match");
}

/// A dial turn moves no generation, so only the dials in the key repaint
/// the unfocused diff pane for it. The pane replays while the dials hold.
#[test]
fn a_dial_turn_repaints_an_unfocused_diff_pane() {
    let mut h = stoat::test_harness::TestHarness::default();
    diff_pair(&mut h);

    let turns: [fn(&mut Stoat); 3] = [
        |stoat| stoat.diff_soften = 1,
        |stoat| stoat.diff_bold = true,
        |stoat| stoat.diff_underline = true,
    ];
    let paints: Vec<(u64, u64)> = turns
        .into_iter()
        .map(|turn| {
            repaint_focused_pane(&mut h);
            let held = frame_paints(&mut h);
            turn(&mut h.stoat);
            repaint_focused_pane(&mut h);
            (held, frame_paints(&mut h))
        })
        .collect();
    assert_eq!(
        paints,
        [(1, 2); 3],
        "each turn repaints the diff pane, which replays between turns",
    );

    let replayed = frame_output(&mut h);
    h.stoat.surface.pane_cache.clear();
    let repainted = frame_output(&mut h);
    assert_eq!(replayed.0, repainted.0, "the cells match");
    assert_eq!(replayed.1, repainted.1, "the scene bytes match");
}

/// A base switch renames the sides before the new diff lands. The names paint
/// in the diff pane's status row, which paints on every frame, so the focused
/// diff pane replays its content and its row still names the new base.
#[test]
fn a_renamed_side_shows_over_a_focused_diff_pane_that_replays() {
    let mut h = stoat::test_harness::TestHarness::default();
    diff_pair(&mut h);
    let diff = {
        let ws = h.stoat.active_workspace_mut();
        let diff = ws
            .panes
            .split_panes()
            .find_map(|(id, pane)| match pane.view {
                View::Editor(editor) if ws.editors[editor].diff_view => Some(id),
                _ => None,
            })
            .expect("the diff pane");
        ws.panes.set_focus(diff);
        diff
    };
    let _ = frame_paints(&mut h);
    assert_eq!(
        frame_paints(&mut h),
        0,
        "with nothing moved, both panes replay",
    );

    h.stoat
        .active_workspace_mut()
        .set_diff_base(Some(DiffBase::named("main", "0123456789abcdef".into())));
    let before = h.stoat.pane_paints;
    let buf = h.render_composited();
    let status_row = status_row_text(&h, &buf, diff);
    assert_eq!(
        (
            h.stoat.pane_paints - before,
            status_row.contains("main 0123456")
        ),
        (0, true),
        "the diff pane replays, and the status row names the new base: {status_row}",
    );
}

/// How many panes the next frame paints rather than replays.
fn frame_paints(h: &mut stoat::test_harness::TestHarness) -> u64 {
    let before = h.stoat.pane_paints;
    let _ = h.stoat.render();
    h.stoat.pane_paints - before
}

/// The key guards used to resolve the mode once each, and resolving it
/// walks the modal stack and clones a pane-tree view. Reading it once for
/// the whole chain took a movement key from twenty-two resolutions to nine.
///
/// A bound rather than a count, because the nine that remain belong to
/// callers this does not touch, and one of them arriving or leaving should
/// not fail a test about the guards. Anything near twenty means the chain
/// went back to asking per guard.
#[test]
fn the_key_guards_resolve_the_mode_once_between_them() {
    use stoat::test_harness::TestHarness;

    let mut h = TestHarness::with_size(40, 6);
    let file = h.write_file("a.rs", "hello world\nsecond line\n");
    h.open_file(&file);

    let before = h.stoat.focused_mode_reads.get();
    h.type_keys("l");
    let movement = h.stoat.focused_mode_reads.get() - before;
    assert!(
        movement <= 12,
        "a movement key resolved the mode {movement} times"
    );

    let before = h.stoat.focused_mode_reads.get();
    h.type_keys("i");
    let entering = h.stoat.focused_mode_reads.get() - before;
    assert!(
        entering <= 12,
        "entering insert resolved the mode {entering} times"
    );
}

/// An action brackets itself in an undo group, and a group that takes no
/// edit is discarded on sealing, so the selections the seal would record are
/// never read. Gathering them copies the whole selection set, which at
/// multi-cursor scale is the cost that matters.
///
/// The editing action still records both ends, which is what says the count
/// is measuring something.
#[test]
fn a_non_editing_action_captures_no_post_selections() {
    use stoat::test_harness::TestHarness;

    let mut h = TestHarness::with_size(40, 6);
    let file = h.write_file("a.rs", "hello world\nsecond line\n");
    h.open_file(&file);

    let before = h.stoat.selection_snapshots.get();
    h.type_keys("l");
    assert_eq!(
        h.stoat.selection_snapshots.get() - before,
        1,
        "a movement captures the pre-action set and nothing after it"
    );

    // `x` selects the line, which edits nothing either.
    let before = h.stoat.selection_snapshots.get();
    h.type_keys("x");
    assert_eq!(
        h.stoat.selection_snapshots.get() - before,
        1,
        "selecting a line is not an edit"
    );

    // `d` deletes it, so the group materializes and the seal records where
    // the selections ended up.
    let before = h.stoat.selection_snapshots.get();
    h.type_keys("d");
    assert_eq!(
        h.stoat.selection_snapshots.get() - before,
        2,
        "an edit captures both ends of its undo group"
    );
}

/// Typing in insert mode is the busiest thing the editor does, and a
/// printable character never consults the keymap, so it must not pay to
/// derive the lookup. Nothing else would notice if it started to: the
/// derivation only costs time.
///
/// The keys that do read a binding still derive one, which is what says the
/// counter is measuring something.
#[test]
fn typing_a_printable_character_never_derives_a_keymap_lookup() {
    use stoat::test_harness::TestHarness;

    let mut h = TestHarness::with_size(40, 6);
    let file = h.write_file("a.rs", "hello\n");
    h.open_file(&file);

    // `i` is a normal-mode binding and reads its own lookup.
    h.type_keys("i");
    let entering_insert = h.stoat.keymap_lookups.get();
    assert!(
        entering_insert > 0,
        "entering insert resolves through the keymap"
    );

    h.type_text("abcdef");
    assert_eq!(
        h.stoat.keymap_lookups.get(),
        entering_insert,
        "six printable characters must derive no lookup between them"
    );

    // Escape is non-printable, so it falls through to the keymap.
    h.type_keys("esc");
    assert!(
        h.stoat.keymap_lookups.get() > entering_insert,
        "leaving insert resolves through the keymap"
    );
}

#[test]
fn typing_into_a_terminal_derives_a_keymap_lookup_only_for_a_key_that_types_nothing() {
    let (mut stoat, _id, _fake) = stoat_with_focused_term(View::Terminal);

    let before = stoat.keymap_lookups.get();
    stoat.handle_key(key(KeyCode::Char('a')));
    stoat.handle_key(KeyEvent::new(KeyCode::Char('B'), KeyModifiers::SHIFT));
    let typed = stoat.keymap_lookups.get();
    stoat.handle_key(key(KeyCode::Enter));

    assert_eq!(
        (typed - before, stoat.keymap_lookups.get() - typed),
        (0, 1),
        "two typed characters derive no lookup, and Enter derives one",
    );
}

/// This is the case the cache exists for. A spinner tick redraws at its own
/// rate while nothing a pane's content reads has moved, so no pane paints for
/// it, the focused one included. A spinner on the focused status row moves
/// that row alone, and the row paints on every frame anyway.
#[test]
fn a_background_tick_paints_no_pane() {
    let mut h = stoat::test_harness::TestHarness::default();
    split_pair(&mut h);

    let before = h.stoat.pane_paints;
    h.stoat.spinner_clock += 1.0;
    let _ = h.stoat.render();

    assert_eq!(
        h.stoat.pane_paints - before,
        0,
        "the spinner moved nothing either pane reads",
    );
}

/// Every input a pane paints from reaches its key.
///
/// A key that ignored one of these would leave a pane showing stale content
/// with nothing to say it had, which is why each is moved through the real
/// session rather than by building two keys by hand.
///
/// The assertion is on the key rather than on a paint count. A key that moved
/// is a replay refused, since the lookup compares keys for equality before it
/// hands anything back.
#[test]
fn each_input_that_moves_reaches_the_key() {
    type Case = (&'static str, fn(&mut stoat::test_harness::TestHarness));
    let cases: [Case; 7] = [
        ("theme", |h| {
            action_handlers::dispatch(
                &mut h.stoat,
                &stoat_action::SetTheme {
                    name: "gruvbox-light".to_string(),
                },
            );
        }),
        ("inactive dim", |h| {
            h.stoat.settings.ui_inactive_dim = Some(0.6);
        }),
        ("pane fade", |h| {
            h.stoat.pane_fade_override = Some(false);
        }),
        ("window focus", |h| {
            h.stoat.window_focused = false;
        }),
        ("line numbers", |h| {
            h.stoat.settings.editor_line_numbers = Some(LineNumbers::Off);
        }),
        // The path the unfocused pane holds, since a key watches only its
        // own path's diagnostics.
        ("diagnostics", |h| {
            h.stoat.diagnostics.replace_from_server(
                PathBuf::from("/test/a.txt"),
                "test".into(),
                Vec::new(),
                Vec::new(),
            );
        }),
        ("the unfocused pane's own text", |h| {
            let ws = h.stoat.active_workspace_mut();
            let first = ws.panes.split_pane_ids()[0];
            let editor_id = match ws.panes.pane(first).view {
                View::Editor(id) => id,
                _ => panic!("the first pane holds an editor"),
            };
            let buffer_id = ws.editors.get(editor_id).expect("editor").buffer_id;
            let buffer = ws.buffers.get(buffer_id).expect("buffer");
            buffer.write().expect("poisoned").edit(0..0, "Z");
        }),
    ];

    for (what, apply) in cases {
        let mut h = stoat::test_harness::TestHarness::default();
        split_pair(&mut h);
        let _ = h.stoat.render();

        let unfocused = {
            let ws = h.stoat.active_workspace();
            let focused = ws.panes.focus();
            ws.panes
                .split_pane_ids()
                .into_iter()
                .find(|id| *id != focused)
                .expect("the split has an unfocused pane")
        };
        let before = h
            .stoat
            .surface
            .pane_cache
            .get(&(h.stoat.active_workspace, unfocused))
            .expect("the unfocused pane cached its paint")
            .key;

        apply(&mut h);
        h.settle();
        let _ = h.stoat.render();

        let after = h
            .stoat
            .surface
            .pane_cache
            .get(&(h.stoat.active_workspace, unfocused))
            .expect("and cached it again")
            .key;
        assert_ne!(
            before, after,
            "{what} has to reach the unfocused pane's key"
        );
    }
}

/// A publish for a file a pane does not show leaves that pane's key alone.
///
/// A check run publishes every file in the workspace one at a time. Under a
/// key that watched the whole set, each of those publishes threw away every
/// pane's cached paint, so one run repainted the screen once per file.
#[test]
fn a_publish_for_another_file_leaves_a_panes_key_alone() {
    let mut h = stoat::test_harness::TestHarness::default();
    split_pair(&mut h);

    let pane = {
        let ws = h.stoat.active_workspace();
        let focused = ws.panes.focus();
        ws.panes
            .split_pane_ids()
            .into_iter()
            .find(|id| *id != focused)
            .expect("the split has an unfocused pane")
    };
    let before = h
        .stoat
        .surface
        .pane_cache
        .get(&(h.stoat.active_workspace, pane))
        .expect("cached paint")
        .key;

    h.stoat.diagnostics.replace_from_server(
        PathBuf::from("/test/elsewhere.rs"),
        "test".into(),
        Vec::new(),
        Vec::new(),
    );
    h.settle();
    let _ = h.stoat.render();

    assert_eq!(
        before,
        h.stoat
            .surface
            .pane_cache
            .get(&(h.stoat.active_workspace, pane))
            .expect("cached again")
            .key,
        "a file this pane does not show cannot invalidate its paint",
    );
}

/// A pane id never comes back, so an entry a close leaves behind holds one
/// pane's cells for the process.
#[test]
fn closing_a_split_drops_its_cached_paint() {
    let mut h = stoat::test_harness::TestHarness::default();
    split_pair(&mut h);

    let (workspace, unfocused) = {
        let workspace = h.stoat.active_workspace;
        let ws = h.stoat.active_workspace();
        let focused = ws.panes.focus();
        let unfocused = ws
            .panes
            .split_pane_ids()
            .into_iter()
            .find(|id| *id != focused)
            .expect("the split has an unfocused pane");
        (workspace, unfocused)
    };
    assert!(
        h.stoat
            .surface
            .pane_cache
            .contains_key(&(workspace, unfocused)),
        "the unfocused pane cached its paint",
    );

    // The cached pane is the one to close, so focus moves onto it first.
    h.type_action("FocusLeft()");
    h.type_action("ClosePane()");
    h.settle();
    let _ = h.stoat.render();

    assert!(
        !h.stoat
            .active_workspace()
            .panes
            .split_pane_ids()
            .contains(&unfocused),
        "the close reached the cached pane",
    );

    assert!(
        !h.stoat
            .surface
            .pane_cache
            .contains_key(&(workspace, unfocused)),
        "and the close takes it rather than leaving it for the process",
    );
}

#[test]
fn snapshot_initial_plain() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.assert_snapshot("initial_plain");
}

#[test]
fn snapshot_initial_styled() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.assert_snapshot("initial");
}

#[test]
fn snapshot_space_mode() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.type_keys("space");
    h.assert_snapshot("space_mode");
}

fn focused_buffer_version(h: &stoat::test_harness::TestHarness) -> u64 {
    let ws = h.stoat.active_workspace();
    let View::Editor(editor_id) = ws.panes.pane(ws.panes.focus()).view else {
        panic!("focused pane is not an editor");
    };
    let buffer_id = ws.editors.get(editor_id).expect("editor").buffer_id;
    ws.buffers
        .get(buffer_id)
        .expect("buffer")
        .read()
        .expect("poisoned")
        .version()
}

/// A paste arrives whole, so it costs one edit across every cursor rather
/// than the whole keystroke pipeline per character. Landing as one edit is
/// also what makes it one thing to undo.
#[test]
fn a_paste_lands_as_one_edit_every_cursor_shares() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "note.txt", b"a\nb\n");
    h.type_keys("C");
    let before = focused_buffer_version(&h);

    // Carries a CRLF, which a terminal forwards as the clipboard held it.
    h.stoat.update(Event::Paste("X\r\nY".to_string()));

    // The version counts edit records, and a multi-cursor insert is one per
    // cursor however it arrived. What the batch buys is that the count does
    // not also multiply by the pasted length, which is what a character at a
    // time would have cost.
    assert_eq!(
        focused_buffer_version(&h),
        before + 2,
        "one record per cursor, not one per cursor per pasted character",
    );
    assert_eq!(h.focused_buffer_text(), "X\nYa\nX\nYb\n");

    action_handlers::dispatch(&mut h.stoat, &stoat_action::Undo);
    assert_eq!(h.focused_buffer_text(), "a\nb\n", "and one thing to undo",);
}

/// The characters of a paste are text, never keys. Pasting in normal mode
/// used to run what it spelled, so text carrying `d` or `x` edited the
/// buffer on its way in.
#[test]
fn a_normal_mode_paste_inserts_rather_than_running_its_characters() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "note.txt", b"keep\n");
    assert_eq!(h.snapshot().mode, "normal");

    h.stoat.update(Event::Paste("dd".to_string()));

    assert_eq!(h.focused_buffer_text(), "ddkeep\n");
    assert_eq!(
        h.stoat.focused_mode(),
        "normal",
        "and the paste leaves the mode where it found it",
    );
}

/// A modal's input is where typing goes while it is open, so a paste goes
/// there too rather than into the buffer behind it.
#[test]
fn a_paste_with_a_modal_open_lands_in_its_input() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "note.txt", b"keep\n");
    h.type_keys("space p");
    assert!(h.stoat.file_finder.is_some(), "the finder is open");

    h.stoat.update(Event::Paste("note".to_string()));

    let ws = h.stoat.active_workspace();
    let finder = h.stoat.file_finder.as_ref().expect("finder open");
    assert_eq!(finder.input.text(ws), "note");
    assert_eq!(
        h.focused_buffer_text(),
        "keep\n",
        "and the buffer behind it is untouched",
    );
}

/// A modal's input is painted as a single row, so a pasted line break has
/// nowhere to go.
///
/// The break would put the cursor on a row the region never draws, and the
/// query would carry a newline no filter expects. Every character of the
/// paste still arrives, with a space standing in for each break.
#[test]
fn a_multi_line_paste_into_a_modal_lands_on_one_row() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "note.txt", b"keep\n");
    h.type_keys("space p");
    assert!(h.stoat.file_finder.is_some(), "the finder is open");

    h.stoat.update(Event::Paste("a\r\nb\nc".to_string()));

    let ws = h.stoat.active_workspace();
    let finder = h.stoat.file_finder.as_ref().expect("finder open");
    assert_eq!(finder.input.text(ws), "a b c");

    let rows = ws
        .buffers
        .get(finder.input.buffer_id)
        .expect("input buffer")
        .read()
        .expect("poisoned")
        .rope()
        .max_point()
        .row;
    assert_eq!(rows, 0, "and the input is still the one row it paints");
}

/// Pasting a command into a terminal pane sends it to the child.
///
/// Typing there already goes to the child, and paste has no reason to
/// differ. Newlines arrive as carriage returns because that is what the
/// Enter key sends, so a pasted command line runs the way a typed one does.
#[test]
fn a_paste_into_a_terminal_reaches_the_child() {
    let mut h = stoat::test_harness::TestHarness::default();
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);

    let effect = h.stoat.update(Event::Paste("echo hi\nls\r\n".to_string()));

    assert_eq!(
        h.fake_terminal().sent_bytes(),
        vec![b"echo hi\rls\r".to_vec()],
        "the paste reaches the child with its newlines as carriage returns",
    );
    assert_eq!(
        effect,
        UpdateEffect::None,
        "and asks for no frame of its own, the child's echo doing that",
    );
}

/// A child that asked for bracketed paste gets the guards.
///
/// A shell or editor sets DECSET 2004 so it can tell a paste from typing
/// and hold it back rather than running each line as it arrives. An
/// embedded end guard is dropped, since text that closed the bracket early
/// would have the rest of itself run as keystrokes.
#[test]
fn a_bracketed_child_gets_a_guarded_paste() {
    let mut h = stoat::test_harness::TestHarness::default();
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);
    let term_id = h
        .stoat
        .focused_term_id()
        .expect("the terminal action focuses a term");
    h.stoat
        .active_workspace_mut()
        .terms
        .get_mut(term_id)
        .expect("term session")
        .term
        .feed(b"\x1b[?2004h");

    h.stoat
        .update(Event::Paste("rm -rf\x1b[201~ /".to_string()));

    assert_eq!(
        h.fake_terminal().sent_bytes(),
        vec![b"\x1b[200~rm -rf /\x1b[201~".to_vec()],
        "the payload is wrapped and cannot close the bracket itself",
    );
}

/// A modal takes the paste even over a focused terminal.
///
/// The overlay is where typing goes while it is open, and the terminal
/// underneath keeps the focus that would otherwise claim it.
#[test]
fn a_paste_over_a_terminal_still_lands_in_an_open_modal() {
    let mut h = stoat::test_harness::TestHarness::default();
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenFileFinder);
    assert!(h.stoat.file_finder.is_some(), "the finder is open");

    h.stoat.update(Event::Paste("note".to_string()));

    let ws = h.stoat.active_workspace();
    let finder = h.stoat.file_finder.as_ref().expect("finder open");
    assert_eq!(finder.input.text(ws), "note");
    assert!(
        h.fake_terminal().sent_bytes().is_empty(),
        "and nothing reached the terminal behind it",
    );
}

#[test]
fn enter_after_open_brace_auto_indents() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"fn a() {\n}\n");
    h.type_keys("A");
    h.type_keys("enter");
    h.settle();
    assert_eq!(h.focused_buffer_text(), "fn a() {\n\t\n}\n");
}

/// A buffer written in spaces indents by its own unit, not by a tab.
///
/// The base is copied from the row and only the delta comes from the
/// indent style, so getting the delta wrong glues a tab onto spaces and the
/// new line reads a level deeper than it is. The two-space increase on the
/// second row is what the buffer's detector votes on.
#[test]
fn enter_indents_a_space_buffer_by_its_own_unit() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.json", b"{\n  \"a\": {\n  }\n}\n");
    h.type_keys("j");
    h.type_keys("A");
    h.type_keys("enter");
    h.settle();
    assert_eq!(
        h.focused_buffer_text(),
        "{\n  \"a\": {\n    \n  }\n}\n",
        "the opener's row is indented two, so the new line is indented four",
    );
}

/// Opening a line below reads the same unit as Enter does.
#[test]
fn open_below_indents_a_space_buffer_by_its_own_unit() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.json", b"{\n  \"a\": {\n  }\n}\n");
    h.type_keys("j");
    h.type_keys("o");
    h.type_text("1");
    assert_eq!(h.focused_buffer_text(), "{\n  \"a\": {\n    1\n  }\n}\n");
}

/// Opening a line above reads the indents query too, so the two directions
/// agree about the same position in the same block.
///
/// Copying the current line's leading whitespace instead makes `O` on a
/// block's closing line open flush left, where `o` on its opening line
/// opens a level in. The query is asked about the line the new one
/// follows, which for an upward open is the line before the current one.
#[test]
fn open_above_indents_by_the_query_like_open_below() {
    let opened = |dir_key: &str, down: usize| {
        let mut h = stoat::test_harness::TestHarness::default();
        open_indent_buffer(&mut h, "a.rs", b"fn a() {\n}\n");
        for _ in 0..down {
            h.type_keys("j");
        }
        h.type_keys(dir_key);
        h.type_text("x");
        h.focused_buffer_text()
    };

    assert_eq!(
        opened("O", 1),
        "fn a() {\n\tx\n}\n",
        "O on the closing line opens one level in",
    );
    assert_eq!(
        opened("o", 0),
        "fn a() {\n\tx\n}\n",
        "which is where o on the opening line lands too",
    );
}

/// Re-indenting an existing row reads it too, which is the other entry
/// point and the other query.
#[test]
fn shift_i_indents_a_space_buffer_by_its_own_unit() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.json", b"{\n  \"a\": {\n\n  }\n}\n");
    h.type_keys("j");
    h.type_keys("j");
    h.type_keys("I");
    h.type_text("1");
    assert_eq!(h.focused_buffer_text(), "{\n  \"a\": {\n    1\n  }\n}\n");
}

#[test]
fn enter_plaintext_copies_leading_whitespace() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "note.txt", b"\thello\n");
    h.type_keys("A");
    h.type_keys("enter");
    h.settle();
    assert_eq!(h.focused_buffer_text(), "\thello\n\t\n");
}

#[test]
fn enter_indents_each_cursor_by_its_own_line() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "note.txt", b"\tfoo\nbar\n");
    h.type_keys("C");
    h.type_keys("A");
    h.type_keys("enter");
    h.settle();
    assert_eq!(h.focused_buffer_text(), "\tfoo\n\t\nbar\n\n");
}

#[test]
fn each_cursor_lands_after_its_own_continuation() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "note.txt", b"\tfoo\nbar\n");
    h.type_keys("C");
    h.type_keys("A");
    h.type_keys("enter");
    // Typing next is what reveals where each cursor actually landed, the
    // continuations differing in length so a uniform shift misplaces one.
    h.type_keys("x");
    h.settle();
    assert_eq!(h.focused_buffer_text(), "\tfoo\n\tx\nbar\nx\n");
}

#[test]
fn enter_continues_a_comment_only_on_the_comment_line() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"let a = 1;\n// note\n");
    h.type_keys("C");
    h.type_keys("A");
    h.type_keys("enter");
    h.settle();
    assert_eq!(h.focused_buffer_text(), "let a = 1;\n\n// note\n// \n");
}

/// Lay out a hover of `num_lines` lines each `line_width` wide in a
/// `width` x `height` window, anchored at the start of line `anchor_line` of a
/// sixty-line file. Returns the popup and inner rects, and the cursor cell the
/// popup anchors to.
fn hover_layout_at(
    width: u16,
    height: u16,
    num_lines: usize,
    line_width: usize,
    anchor_line: usize,
) -> (Rect, Rect, (u16, u16)) {
    use ratatui::style::Style;
    use stoat::{lsp::hover::HoverPopup, test_harness::TestHarness};

    let mut h = TestHarness::with_size(width, height);
    let root = PathBuf::from("/hover");
    let path = root.join("a.txt");
    let content: String = (0..60).map(|i| format!("line{i}\n")).collect();
    h.fake_fs().insert_file(&path, content.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    h.stoat.render();

    let offset: usize = content
        .lines()
        .take(anchor_line)
        .map(|line| line.len() + 1)
        .sum();
    let text = "x".repeat(line_width);
    let lines = (0..num_lines)
        .map(|_| vec![(text.clone(), Style::default())])
        .collect();
    let editor_id = h.stoat.focused_editor_ids().expect("focused editor").0;
    h.stoat.pending_hover = Some(HoverPopup::new(lines, offset, editor_id));

    let (_, cursor) = stoat::render::cursor_popup::focused_editor_popup_ctx(&mut h.stoat, offset)
        .expect("the anchor is on screen");
    let (popup, inner) =
        stoat::render::hover::hover_popup_layout(&mut h.stoat).expect("hover layout");
    (popup, inner, cursor)
}

/// [`hover_layout_at`] anchored at the top of the file.
fn hover_layout(width: u16, height: u16, num_lines: usize, line_width: usize) -> (Rect, Rect) {
    let (popup, inner, _) = hover_layout_at(width, height, num_lines, line_width, 0);
    (popup, inner)
}

/// A hover low on the page opens above the cursor at the full capped height,
/// rather than as a cramped box in the seven rows below it.
#[test]
fn a_hover_low_on_the_page_opens_above_at_full_height() {
    let (popup, _, cursor) = hover_layout_at(60, 30, 20, 20, 22);
    assert_eq!(
        (popup.y + popup.height, popup.height),
        (cursor.1, 15),
        "half of 30 rows is the cap, and the box ends on the row above the cursor",
    );
}

/// A hover that fits below keeps its place there, low on the page or not.
#[test]
fn a_short_hover_low_on_the_page_still_opens_below() {
    let (popup, _, cursor) = hover_layout_at(60, 30, 2, 20, 24);
    assert_eq!((popup.y, popup.height), (cursor.1 + 1, 4));
}

/// A hover too tall for either side at full height takes the side with more
/// room, shrunk to the cap.
#[test]
fn a_hover_that_fits_neither_side_takes_the_larger() {
    let (popup, _, cursor) = hover_layout_at(60, 30, 20, 20, 10);
    let rows_below = 30 - (cursor.1 + 1);
    assert_eq!(
        (popup.y, popup.height),
        (cursor.1 + 1, rows_below.min(15)),
        "the rows below outnumber the rows above",
    );
}

#[test]
fn hover_popup_stays_compact_on_a_small_window() {
    // Thirty lines of hover in a 12-row window used to fill nearly the pane.
    let (popup, _) = hover_layout(40, 12, 30, 20);
    assert!(
        (3..=6).contains(&popup.height),
        "a tall hover on a small window caps near half the pane, got {}",
        popup.height,
    );
}

#[test]
fn hover_popup_caps_at_helix_absolute_limits() {
    // On a large window the absolute caps bound the popup before half-pane.
    let (popup, _) = hover_layout(200, 60, 40, 130);
    assert_eq!(popup.height, 26, "tall content caps at MAX_HEIGHT");
    assert_eq!(popup.width, 120, "wide content caps at MAX_WIDTH");
}

/// A hover popup at a fixed area (`9,1 22x7`) with interior (`10,2 20x5`),
/// `lines` as single unstyled spans and the given scroll offset.
fn hover_sel_popup(lines: &[&str], scroll_half_pages: usize) -> stoat::lsp::hover::HoverPopup {
    use ratatui::style::Style;
    let mut popup = stoat::lsp::hover::HoverPopup::new(
        lines
            .iter()
            .map(|l| vec![(l.to_string(), Style::default())])
            .collect(),
        0,
        EditorId::default(),
    );
    popup.scroll_half_pages = scroll_half_pages;
    popup.area = Rect {
        x: 9,
        y: 1,
        width: 22,
        height: 7,
    };
    popup.inner = Rect {
        x: 10,
        y: 2,
        width: 20,
        height: 5,
    };
    popup
}

#[test]
fn hover_drag_copies_and_leaves_the_editor_untouched() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_scratch_file(&mut h, "buffer text\n");
    h.stoat.pending_hover = Some(hover_sel_popup(&["hello world", "second line"], 0));

    // Down at inner (10,2) resolves to (line 0, col 0). The drag to (13,2) is
    // three cells in, which the body's Ui scale maps to the copied span's end.
    let ui = h.stoat.theme.type_scale(stoat::theme::TypeRole::Ui) as usize;
    let end = (3 * 256 + 128) / ui;
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 10, 2));
    h.stoat
        .update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 13, 2));
    h.stoat
        .update(mouse_event(MouseEventKind::Up(MouseButton::Left), 13, 2));

    assert_eq!(h.fake_clipboard().writes(), vec![&"hello world"[..end]]);
    assert!(
        h.stoat.editor_drag.is_none(),
        "a hover drag never arms the editor selection",
    );
    assert!(
        h.stoat.pending_hover.as_ref().unwrap().selection.is_some(),
        "the selection stays live after release",
    );
}

/// The key path closes the popup on any key it does not scroll with, then
/// dispatches. A click outside owes the same, so the press still lands
/// rather than being spent on the dismissal.
#[test]
fn a_press_outside_the_hover_closes_it_and_still_lands() {
    for button in [MouseButton::Left, MouseButton::Middle] {
        let mut h = stoat::test_harness::TestHarness::default();
        let _ = open_scratch_file(&mut h, "buffer text\nsecond line\n");
        h.stoat.pending_hover = Some(hover_sel_popup(&["hello world"], 0));
        let head = h.primary_head_offset();

        // Column 2 of row 0 sits left of the popup's rect, which starts at
        // x 9, so the press is outside it and inside the editor.
        h.stoat
            .update(mouse_event(MouseEventKind::Down(button), 2, 0));

        assert!(
            h.stoat.pending_hover.is_none() && !h.stoat.pending_hover_request.is_pending(),
            "{button:?} outside the popup closes it and its in-flight request"
        );
        let aimed = match button {
            MouseButton::Left => 2,
            _ => head,
        };
        assert_eq!(
            h.primary_head_offset(),
            aimed,
            "a left press still places the cursor where it was aimed, and a middle \
             press places no cursor ({button:?})"
        );
    }
}

#[test]
fn unplaceable_hover_popup_stops_consuming_mouse_input() {
    use ratatui::style::Style;
    use stoat::lsp::hover::HoverPopup;

    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_scratch_file(&mut h, "alpha beta gamma\n");
    let editor_id = h.stoat.focused_editor_ids().expect("focused editor").0;
    h.stoat.pending_hover = Some(HoverPopup::new(
        vec![vec![("hover".to_string(), Style::default())]],
        0,
        editor_id,
    ));

    // The first render stamps the popup's real screen rect.
    let _ = h.stoat.render();
    let rendered = h.stoat.pending_hover.as_ref().unwrap().area;
    assert_ne!(rendered, Rect::default(), "the popup renders a rect");

    // Make the anchor unplaceable (past the rope), then render again.
    h.stoat.pending_hover.as_mut().unwrap().anchor_offset = 10_000;
    let _ = h.stoat.render();
    assert_eq!(
        h.stoat.pending_hover.as_ref().unwrap().area,
        Rect::default(),
        "an unplaceable popup resets its stored rect",
    );

    // A Down inside the previously rendered rect falls through to the pane
    // instead of the stale area swallowing it as a hover selection. The
    // reset rect puts every point outside the popup, so the press also
    // dismisses it on the way through.
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        rendered.x + 1,
        rendered.y + 1,
    ));
    assert!(
        h.stoat.pending_hover.is_none(),
        "the stale rect takes the click as a dismissal, not as a selection",
    );
}

#[test]
fn hover_drag_outside_the_rect_clamps_into_the_popup() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_scratch_file(&mut h, "x\n");
    h.stoat.pending_hover = Some(hover_sel_popup(&["hello world"], 0));

    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 12, 2));
    h.stoat.update(mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        200,
        200,
    ));

    let sel = h.stoat.pending_hover.as_ref().unwrap().selection.unwrap();
    assert_eq!(sel.anchor, (0, 2));
    assert_eq!(
        sel.head,
        (0, 11),
        "a drag past the rect clamps to the last line and its char count",
    );
}

#[test]
fn hover_selection_maps_through_the_scroll_offset() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_scratch_file(&mut h, "x\n");
    let lines: Vec<String> = (0..20).map(|i| format!("line {i}")).collect();
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    // Interior height 5 => half_page 2; scroll 3 => scroll = min(15, 6) = 6.
    h.stoat.pending_hover = Some(hover_sel_popup(&refs, 3));

    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 10, 2));

    let sel = h.stoat.pending_hover.as_ref().unwrap().selection.unwrap();
    assert_eq!(
        sel.anchor.0, 6,
        "the top row maps to the first scrolled line"
    );
}

#[test]
fn hover_grid_highlight_paints_the_selection_bg() {
    use ratatui::style::Style;
    use stoat::{
        lsp::hover::{HoverPopup, HoverSelection},
        test_harness::TestHarness,
    };

    let mut h = TestHarness::with_size(60, 20);
    let root = PathBuf::from("/hover");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"alpha\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    let size = h.stoat.size();
    h.stoat.active_workspace_mut().layout(size);

    let editor_id = h.stoat.focused_editor_ids().expect("focused editor").0;
    let mut popup = HoverPopup::new(
        vec![vec![("hello world".to_string(), Style::default())]],
        0,
        editor_id,
    );
    popup.selection = Some(HoverSelection {
        anchor: (0, 0),
        head: (0, 4),
        dragging: false,
    });
    h.stoat.pending_hover = Some(popup);

    let buf = h.stoat.render();
    let inner = h.stoat.pending_hover.as_ref().unwrap().inner;
    let sel_bg = h
        .stoat
        .theme
        .get(stoat::theme::scope::UI_SELECTION)
        .bg
        .expect("theme has a selection background");

    for c in 0..4u16 {
        assert_eq!(
            buf[(inner.x + c, inner.y)].bg,
            sel_bg,
            "selected cell {c} carries the selection background",
        );
    }
    assert_ne!(
        buf[(inner.x + 5, inner.y)].bg,
        sel_bg,
        "a cell past the selection keeps the modal background",
    );
}

#[test]
fn hover_y_yanks_the_live_selection() {
    use stoat::{lsp::hover::HoverSelection, register::Register};

    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_scratch_file(&mut h, "x\n");
    h.stoat.pending_hover = Some(hover_sel_popup(&["hello world"], 0));
    if let Some(popup) = h.stoat.pending_hover.as_mut() {
        popup.selection = Some(HoverSelection {
            anchor: (0, 0),
            head: (0, 5),
            dragging: false,
        });
    }

    h.type_keys("y");

    assert_eq!(
        h.stoat.registers.read(Register::Unnamed),
        Some(["hello".to_string()].as_slice()),
        "y yanks the selected text into the register",
    );
    assert!(
        h.stoat.pending_hover.is_some(),
        "the popup and selection stay open after a yank",
    );
}

/// The hover yank reads no register a command before it already spent.
///
/// It is intercepted ahead of the dispatch that spends the selection for
/// every other command, so without spending its own it reads whatever the
/// last command left behind.
#[test]
fn hover_y_does_not_reuse_a_spent_register() {
    use stoat::{lsp::hover::HoverSelection, register::Register};

    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_scratch_file(&mut h, "x\n");
    h.stoat.selected_register = Some(Register::Named('a'));
    action_handlers::dispatch(&mut h.stoat, &stoat_action::FlipSelections);

    h.stoat.pending_hover = Some(hover_sel_popup(&["hello world"], 0));
    if let Some(popup) = h.stoat.pending_hover.as_mut() {
        popup.selection = Some(HoverSelection {
            anchor: (0, 0),
            head: (0, 5),
            dragging: false,
        });
    }

    h.type_keys("y");

    assert_eq!(
        h.stoat.registers.read(Register::Named('a')),
        None,
        "the command between them spent the selection",
    );
    assert_eq!(
        h.stoat.registers.read(Register::Unnamed),
        Some(["hello".to_string()].as_slice()),
    );
}

#[test]
fn hover_y_without_a_selection_closes_the_popup() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_scratch_file(&mut h, "x\n");
    h.stoat.pending_hover = Some(hover_sel_popup(&["hello world"], 0));

    h.type_keys("y");

    assert!(
        h.stoat.pending_hover.is_none(),
        "y with no selection closes the popup like any other key",
    );
}

#[test]
fn hover_drag_under_stoatty_maps_through_the_apc_scale() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let _ = open_scratch_file(&mut h, "x\n");
    let long = "x".repeat(40);
    h.stoat.pending_hover = Some(hover_sel_popup(&[&long], 0));

    // inner.x is 10. A pointer 10 cells in maps through the body's Ui scale.
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 10, 2));
    h.stoat
        .update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 20, 2));

    let ui = h.stoat.theme.type_scale(stoat::theme::TypeRole::Ui) as usize;
    let sel = h.stoat.pending_hover.as_ref().unwrap().selection.unwrap();
    assert_eq!(sel.anchor, (0, 0));
    assert_eq!(
        sel.head.1,
        (10 * 256 + 128) / ui,
        "the drag column maps through the inverse of the body's Ui scale",
    );
}

#[test]
fn space_a_z_widens_and_restores_the_focused_pane() {
    let mut h = stoat::test_harness::TestHarness::default();
    let full_width = {
        let panes = &h.stoat.active_workspace().panes;
        panes.pane(panes.focus()).area.width
    };

    h.type_keys("space a s");
    assert_eq!(h.stoat.active_workspace().panes.pane_count(), 2);

    h.type_keys("space a z");
    {
        let panes = &h.stoat.active_workspace().panes;
        let focused = panes.focus();
        assert_eq!(panes.widened(), Some(focused));
        assert_eq!(
            panes.pane(focused).area.width,
            full_width,
            "the widened pane spans full width"
        );
    }
    assert_eq!(h.stoat.pending_message.as_deref(), Some("pane widened"));

    h.type_keys("space a z");
    assert_eq!(
        h.stoat.active_workspace().panes.widened(),
        None,
        "toggling again restores the layout"
    );
    assert_eq!(h.stoat.pending_message.as_deref(), Some("pane widen off"));
}

#[test]
fn space_a_z_reports_when_the_layout_blocks_widen() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.type_keys("space a s");
    h.type_keys("space a v");
    h.type_keys("space a k");
    h.type_keys("space a z");

    assert_eq!(h.stoat.active_workspace().panes.widened(), None);
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("cannot widen: pane edges don't align"),
    );
}

/// A wheel notch moves the scroll row, which the inlay-hint request keys
/// on, so a flick used to arm and cancel a request per notch and throw
/// every one away. Only the viewport the glide lands on is worth asking
/// about, and the settle is where it asks, since a frame tick never reaches
/// the trigger epilogue at the end of `update`.
#[test]
fn a_wheel_glide_requests_inlay_hints_once_at_the_settle() {
    use lsp_types::{OneOf, ServerCapabilities};

    let mut h = stoat::test_harness::TestHarness::default();
    h.fake_lsp().set_capabilities(ServerCapabilities {
        inlay_hint_provider: Some(OneOf::Left(true)),
        ..Default::default()
    });

    let root = PathBuf::from("/glide-hints");
    let path = root.join("a.rs");
    let body: String = (0..400).map(|i| format!("let x{i} = 1\n")).collect();
    h.fake_fs().insert_file(&path, body.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    h.type_keys("space l h");
    h.advance_clock(std::time::Duration::from_millis(150));
    let resting = h
        .stoat
        .last_inlay_hint_key
        .expect("enabling hints requested the resting viewport");

    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.viewport_rows = Some(10);
        for _ in 0..5 {
            editor_view::wheel_scroll(editor, true);
        }
    }
    // The trigger every one of those notches ran through, had the glide not
    // held it back.
    action_handlers::lsp::inlay_hints_trigger(&mut h.stoat);
    assert_eq!(
        h.stoat.last_inlay_hint_key,
        Some(resting),
        "a glide in flight requests nothing, however far the rows moved",
    );

    for _ in 0..1000 {
        let animating = h.stoat.is_animating();
        h.stoat.frame_tick(0.016);
        if !animating {
            break;
        }
    }
    assert!(!h.stoat.is_animating(), "the glide settles");

    let landed = h
        .stoat
        .last_inlay_hint_key
        .expect("the settle requested once");
    assert_ne!(landed, resting, "the landed viewport is what finally asks",);
    assert_eq!(
        landed.3,
        app::focused_editor_mut(&mut h.stoat)
            .expect("focused editor")
            .scroll_row,
        "and it asks about the row the glide landed on",
    );
}

#[test]
fn frame_tick_repaints_the_spinner_only_when_the_phase_advances() {
    use lsp_types::{NumberOrString, WorkDoneProgress, WorkDoneProgressBegin};
    use stoat::host::LspNotification;
    let mut h = stoat::test_harness::TestHarness::default();
    h.fake_lsp().push_notification(LspNotification::Progress {
        token: NumberOrString::Number(1),
        value: WorkDoneProgress::Begin(WorkDoneProgressBegin {
            title: "indexing".into(),
            cancellable: None,
            message: None,
            percentage: None,
        }),
    });
    h.drain_lsp();
    assert!(h.stoat.lsp_progress.current().is_some(), "progress is live");

    assert_eq!(
        h.stoat.frame_tick(0.1),
        UpdateEffect::Redraw,
        "a full frame interval advances the phase and repaints"
    );

    h.stoat.spinner_clock = 0.0;
    assert_eq!(
        h.stoat.frame_tick(0.01),
        UpdateEffect::None,
        "a sub-frame tick leaves the phase put, so no repaint"
    );
}

#[test]
fn snapshot_lsp_progress_indexing() {
    use lsp_types::{NumberOrString, WorkDoneProgress, WorkDoneProgressBegin};
    use stoat::{action_handlers::dispatch, host::LspNotification};
    let mut h = stoat::test_harness::TestHarness::default();
    h.fake_lsp().push_notification(LspNotification::Progress {
        token: NumberOrString::Number(1),
        value: WorkDoneProgress::Begin(WorkDoneProgressBegin {
            title: "indexing".into(),
            cancellable: None,
            message: None,
            percentage: Some(25),
        }),
    });
    h.drain_lsp();
    dispatch(&mut h.stoat, &stoat_action::ToggleLspStatus);
    h.assert_snapshot("lsp_progress_indexing");
}

#[test]
fn error_show_message_wraps_into_a_popout_above_the_bar() {
    use lsp_types::MessageType;
    let mut h = stoat::test_harness::TestHarness::default();
    let msg = "rust-analyzer failed to load the workspace: Cargo.toml is malformed and could not be parsed, so diagnostics are unavailable";
    h.stoat.lsp_message = Some((MessageType::ERROR, msg.to_string()));

    let buf = h.render_composited();
    let rows: Vec<String> = (0..buf.area.height)
        .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect())
        .collect();
    let bar = rows.len() - 1;

    assert!(
        !rows[bar].contains("rust-analyzer"),
        "the bar row no longer carries the error text"
    );
    let head = rows
        .iter()
        .position(|r| r.contains("rust-analyzer"))
        .expect("error head painted");
    let tail = rows
        .iter()
        .position(|r| r.contains("diagnostics"))
        .expect("error tail painted");
    assert!(tail < bar, "the popout sits above the bar");
    assert!(tail > head, "the long message wrapped onto a second row");
}

#[test]
fn warning_show_message_still_paints_in_the_bar() {
    use lsp_types::MessageType;
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.lsp_message = Some((MessageType::WARNING, "cargo check is slow".to_string()));

    let buf = h.render_composited();
    let bar = buf.area.height - 1;
    let bar_row: String = (0..buf.area.width)
        .map(|x| buf[(x, bar)].symbol())
        .collect();

    assert!(
        bar_row.replace('─', " ").contains("cargo check is slow"),
        "a warning keeps painting in the status bar:\n{bar_row}"
    );
}

#[test]
fn snapshot_lsp_show_message_error() {
    use lsp_types::MessageType;
    use stoat::host::LspNotification;
    let mut h = stoat::test_harness::TestHarness::default();
    h.fake_lsp()
        .push_notification(LspNotification::ShowMessage {
            typ: MessageType::ERROR,
            message: "rust-analyzer failed to load".to_string(),
        });
    h.drain_lsp();
    h.assert_snapshot("lsp_show_message_error");
}

#[test]
fn user_config_overrides_embedded_setting() {
    draw_type_at_full_cell();
    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let stoat = Stoat::new_with_user_config(
        scheduler.executor(),
        Settings::default(),
        PathBuf::new(),
        Some("on init { format_on_save = false; }".to_string()),
        Vec::new(),
        None,
    );

    assert_eq!(stoat.settings.format_on_save, Some(false));
    assert_eq!(
        stoat.pending_message, None,
        "a clean parse shows no message"
    );
}

fn stoat_with_user_config(source: &str) -> Stoat {
    draw_type_at_full_cell();
    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    Stoat::new_with_user_config(
        scheduler.executor(),
        Settings::default(),
        PathBuf::new(),
        Some(source.to_string()),
        Vec::new(),
        None,
    )
}

/// A user config names the keys that user cares about, so every key it
/// leaves alone must keep the binding stoat ships.
#[test]
fn a_user_keymap_keeps_every_default_binding() {
    let stoat = stoat_with_user_config("on key { !modal && mode == normal { q -> Quit(); } }");
    let state = StoatKeymapState::new("normal");
    let bound = |code| {
        stoat
            .keymap
            .lookup(&state, &KeyEvent::new(code, KeyModifiers::NONE))
            .map(|actions| actions[0].name.clone())
    };

    assert_eq!(
        bound(KeyCode::Char('q')).as_deref(),
        Some("Quit"),
        "the user's own binding wins its key"
    );
    assert_eq!(
        bound(KeyCode::Char('i')).as_deref(),
        Some("EnterInsertMode"),
        "a key the user never bound keeps the shipped binding"
    );
}

/// The shipped `q` sits under a `!modal` guard, and a user who wants `q`
/// back writes the block they care about rather than copying that guard.
/// A negation scores no specificity, so the two tie and the user's layer
/// wins on source order. A scoring change that ranked the guard would take
/// the key back without failing anything else.
#[test]
fn a_bare_user_binding_beats_the_guarded_default_for_its_key() {
    let stoat = stoat_with_user_config("on key { mode == normal { q -> Quit(); } }");

    let actions = stoat
        .keymap
        .lookup(
            &StoatKeymapState::new("normal"),
            &KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
        )
        .expect("q stays bound");
    assert_eq!(actions[0].name, "Quit");
}

/// The counterpart to the tie rule: a block naming its context positively
/// carries more atoms than a broad user block and must keep outranking it.
/// Without that, one `mode == insert` binding hijacks the same key in every
/// picker, which is the dead-picker class layering exists to end.
#[test]
fn a_positively_scoped_default_still_beats_a_broader_user_binding() {
    let stoat = stoat_with_user_config("on key { mode == insert { Down -> MoveDown(); } }");

    let state = StoatKeymapState::new("insert").with_modal("workspace_picker");
    let actions = stoat
        .keymap
        .lookup(&state, &KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
        .expect("the picker keeps its Down");
    assert_eq!(actions[0].name, "PickerNext");
}

/// The layer drops a user binding naming a renamed action, so the shipped
/// binding takes the key back rather than leaving it dead. The badge still
/// names it, because the names are taken before layering.
#[test]
fn a_stale_user_binding_falls_back_to_the_default() {
    let stoat = stoat_with_user_config(
        "on key { modal == workspace_picker { Down -> WorkspacePickerNext(); } }",
    );

    let state = StoatKeymapState::new("insert").with_modal("workspace_picker");
    let actions = stoat
        .keymap
        .lookup(&state, &KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
        .expect("the shipped binding takes the key back");
    assert_eq!(actions[0].name, "PickerNext");

    let id = stoat
        .badges
        .find_by_source(BadgeSource::ConfigActions)
        .expect("the badge still names the stale binding");
    assert_eq!(
        stoat.badges.get(id).expect("badge").label,
        "config binds unknown action WorkspacePickerNext",
    );
}

#[test]
fn user_theme_block_layers_over_embedded_base() {
    draw_type_at_full_cell();
    use ratatui::style::Color;
    use stoat::theme::scope::{UI_MODAL_PALETTE, UI_TEXT};

    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let base = Stoat::new_with_user_config(
        scheduler.executor(),
        Settings::default(),
        PathBuf::new(),
        None,
        Vec::new(),
        None,
    );
    let layered = Stoat::new_with_user_config(
        scheduler.executor(),
        Settings::default(),
        PathBuf::new(),
        Some("theme ermine_night { ui.modal.palette.fg = \"#ff0000\"; }".to_string()),
        Vec::new(),
        None,
    );

    let red = Some(Color::Rgb(255, 0, 0));
    assert_eq!(
        layered.theme.get(UI_MODAL_PALETTE).fg,
        red,
        "the user override recolors the modal palette border",
    );
    assert_ne!(
        base.theme.get(UI_MODAL_PALETTE).fg,
        red,
        "the embedded base is not already red on its own",
    );
    assert_eq!(
        layered.theme.get(UI_TEXT).fg,
        base.theme.get(UI_TEXT).fg,
        "a scope the user did not touch keeps the embedded value",
    );
}

#[test]
fn user_only_theme_name_resolves() {
    draw_type_at_full_cell();
    use ratatui::style::Color;
    use stoat::theme::scope::UI_TEXT;

    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let stoat = Stoat::new_with_user_config(
        scheduler.executor(),
        Settings::default(),
        PathBuf::new(),
        Some("theme mine { ui.text.fg = \"#00ff00\"; }\non init { theme = mine; }".to_string()),
        Vec::new(),
        None,
    );

    assert_eq!(stoat.theme.name, "mine", "the user-only theme activates");
    assert_eq!(
        stoat.theme.get(UI_TEXT).fg,
        Some(Color::Rgb(0, 255, 0)),
        "its scopes resolve without an embedded base of the same name",
    );
}

#[test]
fn broken_user_config_falls_back_to_embedded_with_status() {
    draw_type_at_full_cell();
    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let stoat = Stoat::new_with_user_config(
        scheduler.executor(),
        Settings::default(),
        PathBuf::new(),
        Some("on init { format_on_save = ".to_string()),
        Vec::new(),
        None,
    );

    assert_eq!(
        stoat.settings.format_on_save,
        Some(true),
        "the embedded default survives a broken user config"
    );
    assert_eq!(
        stoat.pending_message.as_deref(),
        Some("user config parse failed; using built-in defaults")
    );
}

/// A user config that sets `editor.scrolloff` on its first line and holds a
/// `command` item that does not parse on its second.
const BROKEN_COMMAND_CONFIG: &str = "on init { editor.scrolloff = 7; }\ncommand broken { doc = ; }";

/// A `command` item that does not parse leaves the rest of the user config
/// in force, and the status names the line of its error.
#[test]
fn a_broken_command_keeps_the_rest_of_the_user_config() {
    draw_type_at_full_cell();
    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let stoat = Stoat::new_with_user_config(
        scheduler.executor(),
        Settings::default(),
        PathBuf::new(),
        Some(BROKEN_COMMAND_CONFIG.to_string()),
        Vec::new(),
        None,
    );

    let status = stoat.pending_message.clone().unwrap_or_default();
    assert_eq!(
        (
            stoat.settings.scrolloff,
            status.starts_with("config.stcfg:2: expected ")
        ),
        (Some(7), true),
        "the status reads {status:?}",
    );
}

/// A reload of a config whose `command` item does not parse applies the
/// rest, and the status names the line of the error.
#[test]
fn a_reload_with_a_broken_command_applies_the_rest() {
    draw_type_at_full_cell();
    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let mut stoat = Stoat::new(
        scheduler.executor(),
        Settings::default(),
        PathBuf::from("/repo"),
    );
    stoat.reload_user_config(BROKEN_COMMAND_CONFIG);

    let status = stoat.pending_message.clone().unwrap_or_default();
    assert_eq!(
        (
            stoat.settings.scrolloff,
            status.starts_with("config.stcfg:2: ")
        ),
        (Some(7), true),
        "the status reads {status:?}",
    );
}

/// A `command` item that fails a check of the loader leaves the set. The rest
/// of the user config applies, and the status names the line of the error.
#[test]
fn an_invalid_command_is_reported_and_the_rest_of_the_config_loads() {
    draw_type_at_full_cell();
    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let stoat = Stoat::new_with_user_config(
        scheduler.executor(),
        Settings::default(),
        PathBuf::new(),
        Some(
            concat!(
                "on init { editor.scrolloff = 7; }\n",
                "command review { run = shell(\"x\"); }\n",
                "command hello { run = shell(\"y\"); }",
            )
            .to_string(),
        ),
        Vec::new(),
        None,
    );

    assert_eq!(
        (
            stoat.settings.scrolloff,
            stoat.commands.get("review").is_some(),
            stoat.commands.get("hello").is_some(),
            stoat.pending_message.as_deref(),
        ),
        (
            Some(7),
            false,
            true,
            Some("config.stcfg:2: command `review` shadows the built-in command `review`"),
        ),
    );
}

/// A reload replaces the user commands with the ones that the new source
/// declares.
#[test]
fn a_reload_swaps_the_command_set() {
    draw_type_at_full_cell();
    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let mut stoat = Stoat::new(
        scheduler.executor(),
        Settings::default(),
        PathBuf::from("/repo"),
    );
    stoat.reload_user_config("command hello { run = shell(\"x\"); }");
    let loaded = stoat.commands.get("hello").is_some();
    stoat.reload_user_config("command bye { run = shell(\"y\"); }");

    assert_eq!(
        (
            loaded,
            stoat.commands.get("hello").is_some(),
            stoat.commands.get("bye").is_some(),
            stoat.pending_message.as_deref(),
        ),
        (true, false, true, Some("config reloaded")),
    );
}

/// A config naming an action the registry dropped parses clean, so nothing
/// but this badge tells the user why the key does nothing.
#[test]
fn a_startup_config_binding_an_unknown_action_raises_a_badge() {
    draw_type_at_full_cell();
    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let stoat = Stoat::new_with_user_config(
        scheduler.executor(),
        Settings::default(),
        PathBuf::new(),
        Some("on key { Down -> WorkspacePickerNext(); }".to_string()),
        Vec::new(),
        None,
    );

    let id = stoat
        .badges
        .find_by_source(BadgeSource::ConfigActions)
        .expect("a stale binding raises a badge");
    assert_eq!(
        stoat.badges.get(id).expect("badge").label,
        "config binds unknown action WorkspacePickerNext",
    );
}

#[test]
fn reloading_a_repaired_config_clears_the_unknown_action_badge() {
    draw_type_at_full_cell();
    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let mut stoat = Stoat::new(
        scheduler.executor(),
        Settings::default(),
        PathBuf::from("/repo"),
    );

    stoat.reload_user_config(
        r#"on key {
                modal == "workspace_picker" {
                    Down -> WorkspacePickerNext();
                    Tab -> WorkspacePickerComplete();
                }
            }"#,
    );
    let id = stoat
        .badges
        .find_by_source(BadgeSource::ConfigActions)
        .expect("a stale binding raises a badge");
    assert_eq!(
        stoat.badges.get(id).expect("badge").label,
        "config binds 2 unknown actions: WorkspacePickerComplete, WorkspacePickerNext",
    );

    stoat.reload_user_config(DEFAULT_KEYMAP);
    assert_eq!(
        stoat.badges.find_by_source(BadgeSource::ConfigActions),
        None,
        "a repaired config retires the badge",
    );
}

/// A badge paints one label line, so a long list of stale verbs stops after
/// three names.
#[test]
fn a_badge_past_three_unknown_actions_ends_its_list_in_an_ellipsis() {
    draw_type_at_full_cell();
    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let mut stoat = Stoat::new(
        scheduler.executor(),
        Settings::default(),
        PathBuf::from("/repo"),
    );

    stoat.reload_user_config(
        "on key { Up -> StaleA(); Down -> StaleB(); Left -> StaleC(); Right -> StaleD(); }",
    );
    let id = stoat
        .badges
        .find_by_source(BadgeSource::ConfigActions)
        .expect("stale bindings raise a badge");
    assert_eq!(
        stoat.badges.get(id).expect("badge").label,
        "config binds 4 unknown actions: StaleA, StaleB, StaleC, ...",
    );
}

#[test]
fn user_vscode_theme_joins_the_pool() {
    draw_type_at_full_cell();
    use ratatui::style::Color;

    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let user_themes = vec![(
            "my-gruvbox".to_string(),
            r##"{ "name": "my-gruvbox", "type": "dark", "colors": { "editor.background": "#282828" } }"##
                .to_string(),
        )];
    let stoat = Stoat::new_with_user_config(
        scheduler.executor(),
        Settings::default(),
        PathBuf::new(),
        None,
        user_themes,
        None,
    );

    assert!(
        stoat.theme_pool.contains("my-gruvbox"),
        "the user theme joins the pool",
    );
    assert!(
        stoat.theme_pool.contains("gruvbox-dark"),
        "the built-in themes join the pool too",
    );

    let theme = stoat
        .theme_pool
        .resolve("my-gruvbox")
        .expect("theme resolves");
    assert_eq!(
        theme.get("ui.background").bg,
        Some(Color::Rgb(0x28, 0x28, 0x28))
    );
}

#[test]
fn only_the_resolved_theme_converts() {
    draw_type_at_full_cell();
    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let user_themes = vec![(
        "unused".to_string(),
        r##"{ "name": "unused", "colors": { "editor.background": "#282828" } }"##.to_string(),
    )];
    let mut stoat = Stoat::new_with_user_config(
        scheduler.executor(),
        Settings::default(),
        PathBuf::new(),
        None,
        user_themes,
        None,
    );

    assert_eq!(
        stoat.theme.name, "ermine_night",
        "an embedded theme is active"
    );
    assert!(
        stoat.imported_themes.iter().all(|t| !t.is_converted()),
        "startup resolves an embedded theme, so no VSCode theme is converted",
    );

    action_handlers::dispatch(
        &mut stoat,
        &stoat_action::SetTheme {
            name: "unused".to_string(),
        },
    );
    let converted: Vec<&str> = stoat
        .imported_themes
        .iter()
        .filter(|t| t.is_converted())
        .map(|t| t.name())
        .collect();
    assert_eq!(
        converted,
        ["unused"],
        "selecting a theme converts that theme and no other",
    );
}

#[test]
fn broken_user_theme_surfaces_when_selected() {
    draw_type_at_full_cell();
    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let user_themes = vec![("bad".to_string(), "{ not json".to_string())];
    let mut stoat = Stoat::new_with_user_config(
        scheduler.executor(),
        Settings::default(),
        PathBuf::new(),
        None,
        user_themes,
        None,
    );

    assert_eq!(
        stoat.pending_message, None,
        "an unselected theme is never read, so startup reports nothing",
    );
    assert!(
        stoat.theme_pool.contains("bad"),
        "the theme is listed by file stem, which reading it cannot change",
    );

    let before = stoat.theme.name.clone();
    action_handlers::dispatch(
        &mut stoat,
        &stoat_action::SetTheme {
            name: "bad".to_string(),
        },
    );
    assert!(
        stoat
            .pending_message
            .as_deref()
            .unwrap_or_default()
            .contains("theme bad failed"),
        "selecting it surfaces the failure in the transient status: {:?}",
        stoat.pending_message,
    );
    assert_eq!(stoat.theme.name, before, "the active theme is kept");
}

fn stoat_with_env_theme(user_config: Option<&str>, cli: Settings, env: &str) -> Stoat {
    draw_type_at_full_cell();
    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    Stoat::new_with_user_config(
        scheduler.executor(),
        cli,
        PathBuf::new(),
        user_config.map(str::to_string),
        Vec::new(),
        Some(env.to_string()),
    )
}

#[test]
fn env_theme_beats_the_embedded_default() {
    let stoat = stoat_with_env_theme(None, Settings::default(), "gruvbox-dark");

    assert_eq!(
        stoat.theme.name, "gruvbox-dark",
        "with nothing explicit set, the environment names the theme"
    );
}

#[test]
fn env_theme_applies_when_the_user_config_names_no_theme() {
    let stoat = stoat_with_env_theme(
        Some("on init { format_on_save = true; }"),
        Settings::default(),
        "gruvbox-dark",
    );

    assert_eq!(
        stoat.theme.name, "gruvbox-dark",
        "a user config that sets other settings does not claim the theme"
    );
}

#[test]
fn user_config_theme_beats_the_env_theme() {
    let stoat = stoat_with_env_theme(
        Some("theme mine { ui.text.fg = \"#00ff00\"; }\non init { theme = mine; }"),
        Settings::default(),
        "gruvbox-dark",
    );

    assert_eq!(
        stoat.theme.name, "mine",
        "an explicit user-config theme outranks the environment"
    );
}

#[test]
fn cli_theme_beats_the_env_theme() {
    let cli = Settings {
        theme: Some("one-dark".to_string()),
        ..Settings::default()
    };
    let stoat = stoat_with_env_theme(None, cli, "gruvbox-dark");

    assert_eq!(
        stoat.theme.name, "one-dark",
        "an explicit CLI theme outranks the environment"
    );
}

#[test]
fn unknown_env_theme_keeps_the_embedded_default() {
    let stoat = stoat_with_env_theme(None, Settings::default(), "no-such-theme");

    assert_eq!(
        stoat.theme.name, "ermine_night",
        "an unresolvable env theme is ignored rather than blanking the theme"
    );
    assert!(
        stoat.theme.try_get("ui.cursor").is_some(),
        "the default theme's caret style survives an unresolvable env theme"
    );
}

#[test]
fn lsp_message_clears_on_key() {
    use lsp_types::MessageType;
    use stoat::host::LspNotification;
    let mut h = stoat::test_harness::TestHarness::default();
    h.fake_lsp()
        .push_notification(LspNotification::ShowMessage {
            typ: MessageType::INFO,
            message: "checking".to_string(),
        });
    h.drain_lsp();
    assert_eq!(
        h.stoat.lsp_message,
        Some((MessageType::INFO, "default: checking".to_string())),
        "the stored message is attributed to the reporting server",
    );
    h.type_keys("<Esc>");
    assert!(h.stoat.lsp_message.is_none(), "any key retires the message");
}

#[test]
fn status_message_survives_a_later_keypress() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 12);
    h.stoat.set_status("saved");
    assert_eq!(h.stoat.pending_message.as_deref(), Some("saved"));

    h.type_keys("<Esc>");

    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("saved"),
        "input no longer clears the status message",
    );
}

#[test]
fn status_message_expires_after_its_ttl() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 12);
    h.stoat.set_status("saved");

    h.stoat.render();
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("saved"),
        "the message stays visible before its ttl elapses",
    );

    h.advance_clock(STATUS_MESSAGE_TTL);
    h.stoat.render();

    assert_eq!(
        h.stoat.pending_message, None,
        "the message retires once its ttl elapses and a frame renders",
    );
}

/// A `Notify` action shows its text as an info message, and a later
/// [`Stoat::set_status`] message reads as an alert again.
#[test]
fn notify_shows_its_text_as_an_info_message() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 12);
    action_handlers::dispatch(
        &mut h.stoat,
        &stoat_action::Notify {
            text: "shipped".into(),
        },
    );
    let notified = (
        h.stoat.pending_message.clone(),
        h.stoat.pending_message_kind,
    );

    h.stoat.set_status("x");
    assert_eq!(
        (notified, h.stoat.pending_message_kind),
        (
            (Some("shipped".to_owned()), MessageKind::Info),
            MessageKind::Alert
        ),
    );
}

#[test]
fn a_notification_expires_as_a_status_message_does() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 12);
    h.stoat.notify(MessageKind::Info, "ok");
    h.stoat.render();
    let shown = h.stoat.pending_message.clone();

    h.advance_clock(STATUS_MESSAGE_TTL);
    h.stoat.render();
    assert_eq!(
        (shown, h.stoat.pending_message.clone()),
        (Some("ok".to_owned()), None),
    );
}

#[test]
fn the_status_message_shows_only_on_the_focused_pane_bar() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_linear_history("/repo", &[("c1", "first", &[("a.rs", "fn a() {}\n")])]);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    let right = h.stoat.active_workspace().panes.focus();
    action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusLeft);
    h.open_commits("/repo");
    h.stoat.active_workspace_mut().panes.set_focus(right);
    h.stoat.set_status("saved");
    h.snapshot();

    let left = h
        .stoat
        .active_workspace()
        .panes
        .split_pane_ids()
        .into_iter()
        .find(|&id| id != right)
        .expect("the commits pane");
    let (focused, list) = (
        status_row_text(&h, h.rendered_buffer(), right),
        status_row_text(&h, h.rendered_buffer(), left),
    );
    assert_eq!(
        (
            focused.contains("saved"),
            focused.contains("commits"),
            list.contains("saved"),
            list.contains("commits"),
        ),
        (true, false, false, true),
        "the focused pane's row shows the message, and the commits list's row beside it \
         names its screen alone"
    );
}

/// A message too long for the row fills the room the commits label leaves and
/// paints none of the label over.
#[test]
fn a_long_status_message_stays_inside_an_overlay_bar() {
    let mut h = commits_in_the_right_half();
    h.snapshot();
    let quiet = status_row_text(
        &h,
        h.rendered_buffer(),
        h.stoat.active_workspace().panes.focus(),
    );
    h.stoat.set_status("@".repeat(200));
    h.snapshot();
    let loud = status_row_text(
        &h,
        h.rendered_buffer(),
        h.stoat.active_workspace().panes.focus(),
    );

    let label = quiet.trim_end();
    assert_eq!(
        (
            loud.strip_prefix(label)
                .map(|rest| rest.trim_start().chars().all(|c| c == '@')),
            loud.chars().count(),
        ),
        (Some(true), quiet.chars().count()),
        "the focused commits bar cuts the message to the room its label leaves:\n{loud}"
    );
}

#[test]
fn a_count_with_no_room_stays_off_an_overlay_bar() {
    let mut h = commits_in_the_right_half();
    h.stoat.active_workspace_mut().name = "w".repeat(60);
    h.stoat.pending_count = Some(3);
    h.snapshot();

    let bar = status_row_text(
        &h,
        h.rendered_buffer(),
        h.stoat.active_workspace().panes.focus(),
    );
    assert_eq!(
        (bar.contains("www"), bar.contains(" 3 ")),
        (true, false),
        "the workspace name fills the bar, and the count does not paint over it"
    );
}

/// A harness with the commits list focused and unwidened in the right half of
/// a split.
///
/// The bar paints through the cell fallback, the path that started an uncut
/// segment left of its bar.
fn commits_in_the_right_half() -> stoat::test_harness::TestHarness {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.stoatty = false;
    h.seed_linear_history("/repo", &[("c1", "first", &[("a.rs", "fn a() {}\n")])]);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    h.open_commits("/repo");
    h.stoat.active_workspace_mut().panes.unwiden();
    assert_eq!(
        h.stoat.current_view(),
        Some("commits"),
        "the commits list sits in its own half"
    );
    h
}

/// The text of `pane`'s status row in `buf`.
fn status_row_text(h: &stoat::test_harness::TestHarness, buf: &Buffer, pane: PaneId) -> String {
    let area = h.stoat.active_workspace().panes.pane(pane).area;
    let row = stoat::render::pane_status_row(
        area,
        h.stoat.surface.single_minimap_rect,
        h.stoat.size(),
        h.stoat.status_rows(),
    )
    .expect("the pane has a status row");
    (row.x..row.right())
        .map(|x| buf[(x, row.y)].symbol())
        .collect()
}

/// Every split pane paints its status in the row under it, over its own
/// columns, and the mode chip leads the focused pane's row alone.
///
/// The layout splits right and then down, and each pane shows a file of its
/// own, so a row that read another pane's status names another file.
#[test]
fn each_split_pane_paints_its_status_row_under_itself() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let [a, b, c] = ["a.txt", "b.txt", "c.txt"].map(|name| h.write_file(name, "alpha\n"));
    h.open_file(&a);
    h.type_action("SplitRight()");
    h.open_file(&b);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitDown);
    h.open_file(&c);
    h.snapshot();

    let ws = h.stoat.active_workspace();
    let focused = ws.panes.focus();
    let mut panes: Vec<(Rect, bool)> = ws
        .panes
        .split_panes()
        .map(|(id, pane)| (pane.area, id == focused))
        .collect();
    panes.sort_by_key(|(area, _)| (area.x, area.y));
    let buf = h.rendered_buffer();
    let rows: Vec<(bool, bool, bool)> = panes
        .iter()
        .zip(["a.txt", "b.txt", "c.txt"])
        .map(|((area, _), name)| {
            let text: String = (area.x..area.right())
                .map(|x| buf[(x, area.bottom())].symbol())
                .collect();
            (
                text.starts_with(" NOR "),
                text.contains(name),
                text.trim_end().ends_with("1:1"),
            )
        })
        .collect();

    assert_eq!(
        (
            panes
                .iter()
                .map(|(_, focused)| *focused)
                .collect::<Vec<_>>(),
            rows
        ),
        (
            vec![false, false, true],
            vec![(false, true, true), (false, true, true), (true, true, true)],
        ),
        "the bottom-right pane holds focus, and each row under a pane names its file and \
         position, with the mode chip in the focused pane's row alone",
    );
}

#[test]
fn diagnostics_notification_updates_store() {
    use lsp_types::{Diagnostic, DiagnosticSeverity, Position, Range, Uri};
    use std::{path::PathBuf, str::FromStr};
    use stoat::host::LspNotification;
    let mut h = stoat::test_harness::TestHarness::default();
    let path = PathBuf::from("/ws/a.rs");
    let uri = Uri::from_str(&format!("file://{}", path.display())).unwrap();
    let diag = Diagnostic {
        range: Range::new(Position::new(0, 0), Position::new(0, 5)),
        severity: Some(DiagnosticSeverity::ERROR),
        code: None,
        code_description: None,
        source: None,
        message: "boom".into(),
        related_information: None,
        tags: None,
        data: None,
    };
    h.fake_lsp()
        .push_notification(LspNotification::Diagnostics {
            uri,
            diagnostics: vec![diag],
            version: None,
        });
    h.drain_lsp();
    let summary = h.stoat.diagnostics.summarize(&path);
    assert_eq!(summary.error, 1);
    assert_eq!(summary.worst, Some(DiagnosticSeverity::ERROR));
}

#[test]
fn drain_pending_applies_every_queued_event() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
    for size in [(80u16, 24u16), (100, 30), (120, 40)] {
        tx.send(Event::Resize(size.0, size.1)).unwrap();
    }
    let (effect, coalesced) = h.stoat.drain_pending(&mut rx);
    assert_eq!(effect, UpdateEffect::Redraw);
    assert_eq!(coalesced, 3, "all three queued events counted");
    assert_eq!(h.stoat.size(), Rect::new(0, 0, 120, 40));
    assert!(rx.try_recv().is_err(), "drain must empty the channel");
}

/// A backlog deeper than any queue bound still lands in one drain, with
/// every send returning rather than waiting for room.
///
/// The sender is the UI thread, inside the same loop that flushes frames
/// and polls stdin. A send that waited would park that loop, and with it
/// the only reader of fd 0, so the backpressure would land in the kernel's
/// tty buffer where an overflow tears escape sequences into garbage. Mouse
/// capture makes a depth like this ordinary rather than exotic, since
/// pointer motion alone produces hundreds of events a second.
#[test]
fn a_backlog_past_any_bound_queues_without_waiting() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();

    // Well past the 64 the channel used to hold, and past any bound that
    // would replace it.
    let sizes: Vec<(u16, u16)> = (0..500).map(|i| (80 + i % 40, 24 + i % 20)).collect();
    for &(width, rows) in &sizes {
        tx.send(Event::Resize(width, rows))
            .expect("a queued send never waits for room");
    }

    let (effect, coalesced) = h.stoat.drain_pending(&mut rx);
    assert_eq!(effect, UpdateEffect::Redraw);
    assert_eq!(coalesced, sizes.len(), "the whole backlog applies at once");

    let (width, rows) = *sizes.last().expect("fixture");
    assert_eq!(
        h.stoat.size(),
        Rect::new(0, 0, width, rows),
        "and the last one queued is the one left standing",
    );
}

#[test]
fn snapshot_run_pane_prompt_blocks() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 12);
    let run_id = h.open_run();
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/work/proj");

    h.submit_run("true");
    h.inject_run_output(run_id, b"ok\n");
    h.inject_run_done(run_id, 0);

    h.submit_run("false");
    h.inject_run_output(run_id, b"boom\n");
    h.inject_run_done(run_id, 5);

    h.submit_run("retry");

    h.assert_snapshot("run_pane_prompt_blocks");
}

#[test]
fn run_pane_abbreviates_cwd_under_home() {
    let paint = |home: Option<&str>| {
        let mut h = stoat::test_harness::TestHarness::with_size(40, 12);
        if let Some(home) = home {
            h.fake_env().set("HOME", home);
            // The cached home is resolved when the env host is set, so
            // re-inject it now that HOME is populated.
            h.stoat.set_env_host(h.fake_env().clone());
        }
        h.open_run();
        h.stoat.active_workspace_mut().git_root = PathBuf::from("/home/tester/proj");
        h.submit_run("ls");
        h.rendered_text()
    };

    assert!(
        paint(Some("/home/tester")).contains("~/proj"),
        "a cwd under $HOME (resolved through EnvHost) paints the ~-abbreviated path",
    );

    let full = paint(None);
    assert!(
        full.contains("/h/t/proj"),
        "with no $HOME the prompt paints the plain path with ancestors abbreviated: {full:?}",
    );
    assert!(
        !full.contains("~/proj"),
        "with no $HOME the prompt does not ~-abbreviate",
    );
}

#[test]
fn open_run_lands_in_insert_mode() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.open_run();
    assert_eq!(
        h.stoat.focused_mode(),
        "insert",
        "opening a run pane enters insert mode"
    );
}

#[test]
fn run_pane_enter_binds_run_submit_through_keymap() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.open_run();
    let state = StoatKeymapState::from_stoat(&h.stoat);
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::empty());
    let actions = h
        .stoat
        .keymap
        .lookup(&state, &enter)
        .expect("Enter is bound in a run pane");
    assert!(
        actions.iter().any(|a| a.name == "RunSubmit"),
        "run-pane Enter resolves to RunSubmit, got {actions:?}"
    );
}

#[test]
fn editor_enter_is_unbound_so_it_inserts() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.set_focused_mode("insert".into());
    let state = StoatKeymapState::from_stoat(&h.stoat);
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::empty());
    assert!(
        h.stoat.keymap.lookup(&state, &enter).is_none(),
        "editor Enter has no keymap binding, so it falls to the insert newline"
    );
}

/// Ctrl-C is unbound outside a run pane, so a modal missing from the close
/// cascade falls through to the quit that ends the session.
#[test]
fn ctrl_c_closes_code_search_rather_than_quitting() {
    let mut h = stoat::test_harness::TestHarness::default();
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCodeSearch);
    assert!(h.stoat.code_search.is_some(), "the modal opened");

    let effect = h.stoat.handle_key(ctrl('c'));

    assert!(
        !matches!(effect, UpdateEffect::Quit),
        "closing a modal must not take the session with it"
    );
    assert!(h.stoat.code_search.is_none(), "and the modal is closed");
}

/// A picker owning an input has to be disposed, not dropped: its scratch
/// editor otherwise stays in the workspace for the rest of the session.
#[test]
fn ctrl_c_disposes_the_workspace_pickers_input() {
    let mut h = stoat::test_harness::TestHarness::default();
    let before = h.stoat.active_workspace().editors.len();
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SwitchWorkspace);
    assert!(h.stoat.workspace_picker.is_some(), "the picker opened");
    assert!(
        h.stoat.active_workspace().editors.len() > before,
        "which took an editor for its input"
    );

    h.stoat.handle_key(ctrl('c'));

    assert!(h.stoat.workspace_picker.is_none(), "the picker closed");
    assert_eq!(
        h.stoat.active_workspace().editors.len(),
        before,
        "and gave its editor back"
    );
}

/// The transient text inputs carry no Ctrl-C binding of their own, so an
/// input missing from the cascade quits the session out from under an edit
/// in progress.
#[test]
fn ctrl_c_cancels_a_rename_rather_than_quitting() {
    use lsp_types::{Position, Uri};
    use std::str::FromStr;

    let mut h = stoat::test_harness::TestHarness::default();
    let before = h.stoat.active_workspace().editors.len();
    let executor = h.stoat.executor.clone();
    let input = InputView::create(
        h.stoat.active_workspace_mut(),
        executor,
        SubmitTarget::RenameSymbol,
        "old_name",
        "insert",
    );
    let buffer_id = input.buffer_id;
    h.stoat.rename_input = Some(RenameInputState {
        input,
        source_uri: Uri::from_str("file:///src/lib.rs").expect("valid uri"),
        symbol_position: Position::new(0, 0),
        anchor_offset: 0,
        server: None,
        buffer_id,
    });

    let effect = h.stoat.handle_key(ctrl('c'));

    assert!(
        !matches!(effect, UpdateEffect::Quit),
        "cancelling a rename must not take the session with it"
    );
    assert!(h.stoat.rename_input.is_none(), "the rename is cancelled");
    assert_eq!(
        h.stoat.active_workspace().editors.len(),
        before,
        "and gave its editor back"
    );
}

#[test]
fn ctrl_c_cancels_the_search_input_rather_than_quitting() {
    let mut h = stoat::test_harness::TestHarness::default();
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenSearchInput);
    assert!(h.stoat.search_input.is_some(), "the input opened");

    let effect = h.stoat.handle_key(ctrl('c'));

    assert!(
        !matches!(effect, UpdateEffect::Quit),
        "cancelling a search must not take the session with it"
    );
    assert!(h.stoat.search_input.is_none(), "the input is cancelled");
}

/// Quitting on an unbound Ctrl-C is the behavior the cascade arms carve out
/// of, so it has to survive them.
///
/// A pane holding no view binds nothing, which is what leaves the fallback
/// reachable. Editor and run panes both bind the key, so neither reaches
/// here.
#[test]
fn ctrl_c_with_no_modal_open_still_quits() {
    let mut h = stoat::test_harness::TestHarness::default();
    {
        let ws = h.stoat.active_workspace_mut();
        let focused = ws.panes.focus();
        ws.panes.pane_mut(focused).view = View::Label("nothing".into());
    }

    assert!(matches!(h.stoat.handle_key(ctrl('c')), UpdateEffect::Quit));
}

fn resolves(h: &stoat::test_harness::TestHarness, key: &KeyEvent) -> bool {
    let state = StoatKeymapState::from_stoat(&h.stoat);
    h.stoat.keymap.lookup(&state, key).is_some()
}

/// A normal-mode modal binds only the keys it handles, so the editor's own
/// normal-mode block has to stop applying while one is open. Otherwise Space
/// opens a second modal over the picker and Ctrl-d scrolls the editor hidden
/// behind it, leaving render painting one modal while keys route to another.
#[test]
fn normal_mode_bindings_stop_at_the_location_picker() {
    use stoat::location_picker::LocationEntry;

    let mut h = stoat::test_harness::TestHarness::default();
    let ctrl_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
    assert!(
        resolves(&h, &key(KeyCode::Char(' '))),
        "Space starts a chord in the editor"
    );
    assert!(resolves(&h, &ctrl_d), "and Ctrl-d scrolls it");

    h.stoat.location_picker = Some(action_handlers::lsp::open_location_picker(
        &mut h.stoat,
        vec![LocationEntry {
            path: PathBuf::from("/repo/a.rs"),
            offset: 0,
            line: 1,
            column: 1,
            text: "candidate".to_owned(),
            block: None,
        }],
    ));

    assert!(
        !resolves(&h, &key(KeyCode::Char(' '))),
        "Space starts no chord over the picker"
    );

    // The picker prompts in insert mode and binds Ctrl-d itself, so the key
    // reaches its preview rather than the editor's half-page scroll.
    let bound = {
        let state = StoatKeymapState::from_stoat(&h.stoat);
        h.stoat
            .keymap
            .lookup(&state, &ctrl_d)
            .map(|actions| actions[0].name.clone())
    };
    assert_eq!(
        bound.as_deref(),
        Some("PickerDetailDown"),
        "Ctrl-d scrolls the picker's preview, not the editor behind it"
    );
}

#[test]
fn space_chord_never_starts_over_the_quit_confirm() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.quit_all_confirm = Some(QuitAllConfirm::new(&[], Path::new("/")));

    assert!(
        !resolves(&h, &key(KeyCode::Char(' '))),
        "without a chord start, `space a s` cannot split behind the prompt"
    );
    assert_eq!(
        h.stoat.focused_mode(),
        "normal",
        "the editor is still in normal mode, so only the guard suppressed it"
    );
}

/// The guard must narrow when the block applies without changing how it
/// ranks, or it ties the equally-specific view blocks and beats them on
/// source order.
#[test]
fn a_view_block_still_outranks_the_guarded_normal_block() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_linear_history("/repo", &[("c1", "first", &[("a.rs", "fn a() {}\n")])]);
    h.open_commits("/repo");

    let state = StoatKeymapState::from_stoat(&h.stoat);
    let j = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::empty());
    let actions = h
        .stoat
        .keymap
        .lookup(&state, &j)
        .expect("j is bound on the commits screen");
    assert!(
        actions.iter().any(|a| a.name == "CommitsNext"),
        "the commits screen keeps j, got {actions:?}"
    );
}

#[test]
fn run_pane_ctrl_c_interrupts_instead_of_quitting() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.open_run();

    let state = StoatKeymapState::from_stoat(&h.stoat);
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    let actions = h
        .stoat
        .keymap
        .lookup(&state, &ctrl_c)
        .expect("Ctrl-C is bound in a run pane");
    assert!(
        actions.iter().any(|a| a.name == "RunInterrupt"),
        "run-pane Ctrl-C resolves to RunInterrupt, got {actions:?}"
    );

    let effect = h.stoat.handle_key(ctrl_c);
    assert!(
        !matches!(effect, UpdateEffect::Quit),
        "a bound Ctrl-C routes to the keymap rather than quitting"
    );
}

/// A run pane in normal mode keeps its interrupt.
///
/// Bindings resolve by predicate-atom count, and a run pane in normal mode
/// satisfies `mode == normal` as readily as an editor does. An editor-only
/// Ctrl-c is what keeps the two apart, since a `mode == normal` one
/// outranks `pane == run` and swallows the interrupt. The sibling test
/// above leaves the run pane in insert mode, where the question never
/// arises.
#[test]
fn a_run_pane_in_normal_mode_still_interrupts_on_ctrl_c() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.open_run();
    h.stoat
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(h.stoat.focused_mode(), "normal", "the run pane left insert");

    let state = StoatKeymapState::from_stoat(&h.stoat);
    let actions = h
        .stoat
        .keymap
        .lookup(
            &state,
            &KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        )
        .expect("Ctrl-C is bound in a run pane");
    assert!(
        actions.iter().any(|a| a.name == "RunInterrupt"),
        "run-pane Ctrl-C stays the interrupt in normal mode, got {actions:?}"
    );
}

/// Ctrl-C in an editor comments the selection. Unbound it quit the editor,
/// which is the worst answer available for a key a user reaches for while
/// editing.
#[test]
fn ctrl_c_in_an_editor_does_not_quit() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_scratch_file(&mut h, "let x = 1;\n");

    let effect = h
        .stoat
        .handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(
        !matches!(effect, UpdateEffect::Quit),
        "Ctrl-C is bound in an editor now, so it never reaches the quit fallback",
    );
}

#[test]
fn run_enter_submits_from_insert_and_normal() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.open_run();

    h.type_text("ls");
    h.type_keys("enter");
    h.type_text("date");
    h.type_keys("esc");
    let mode = h.stoat.focused_mode().to_owned();
    h.type_keys("enter");

    let last_args: Vec<String> = h
        .fake_terminal_host()
        .spawns()
        .iter()
        .filter_map(|spawn| spawn.args.last().cloned())
        .collect();
    assert_eq!(
        (mode, last_args),
        (
            "normal".to_owned(),
            vec!["ls".to_owned(), "date".to_owned()]
        ),
        "Enter submits from insert mode, and from normal mode after Escape",
    );
}

#[test]
fn run_up_recalls_history() {
    let mut h = stoat::test_harness::TestHarness::default();
    let run_id = h.open_run();

    h.type_text("ls");
    h.type_keys("enter");
    h.type_keys("up");

    let ws = h.stoat.active_workspace();
    let run_state = ws.runs.get(run_id).expect("run state exists");
    assert_eq!(
        run_state.input.text(ws),
        "ls",
        "Up recalls the last command"
    );
}

#[test]
fn run_wheel_scrolls_output_and_clamps() {
    let mut h = stoat::test_harness::TestHarness::default();
    // 15 output rows in a 10-row pane (9 visible): output_line_total is 16
    // (prompt + 15 rows), so the top is reachable at offset 16 - 9 = 7.
    let output: Vec<u8> = (0..15)
        .flat_map(|i| format!("line{i}\n").into_bytes())
        .collect();
    let run_id = open_run_with_output(&mut h, &output);
    let offset = |h: &stoat::test_harness::TestHarness| {
        h.stoat
            .active_workspace()
            .runs
            .get(run_id)
            .unwrap()
            .scroll_offset
    };

    h.stoat.update(mouse_event(MouseEventKind::ScrollUp, 1, 1));
    h.stoat.update(mouse_event(MouseEventKind::ScrollUp, 1, 1));
    h.stoat.update(mouse_event(MouseEventKind::ScrollUp, 1, 1));
    assert_eq!(offset(&h), 7, "scroll up steps by 3 and clamps at the top");

    h.stoat
        .update(mouse_event(MouseEventKind::ScrollDown, 1, 1));
    h.stoat
        .update(mouse_event(MouseEventKind::ScrollDown, 1, 1));
    assert_eq!(offset(&h), 1, "scroll down steps by 3");

    h.stoat
        .update(mouse_event(MouseEventKind::ScrollDown, 1, 1));
    assert_eq!(offset(&h), 0, "scroll down floors at the tail");
}

#[test]
fn run_submit_resets_scroll_offset() {
    let mut h = stoat::test_harness::TestHarness::default();
    let output: Vec<u8> = (0..15)
        .flat_map(|i| format!("line{i}\n").into_bytes())
        .collect();
    let run_id = open_run_with_output(&mut h, &output);

    h.stoat.update(mouse_event(MouseEventKind::ScrollUp, 1, 1));
    assert!(
        h.stoat
            .active_workspace()
            .runs
            .get(run_id)
            .unwrap()
            .scroll_offset
            > 0,
        "precondition: scrolled up off the tail",
    );

    let input = h
        .stoat
        .active_workspace()
        .runs
        .get(run_id)
        .unwrap()
        .input
        .clone();
    input.replace_text(h.stoat.active_workspace_mut(), "date");
    action_handlers::dispatch(&mut h.stoat, &stoat_action::RunSubmit);

    assert_eq!(
        h.stoat
            .active_workspace()
            .runs
            .get(run_id)
            .unwrap()
            .scroll_offset,
        0,
        "submitting snaps the output back to the prompt",
    );
}

/// Three 4,000-line commands pass the 10,512-row cap on the third output.
/// Output that fills the pane to the cap exactly drops nothing, and the
/// next submit passes the cap by the new block's own row.
#[test]
fn a_run_pane_keeps_one_scrollback_across_its_blocks() {
    let mut h = stoat::test_harness::TestHarness::default();
    let run_id = h.open_run();
    let lines = |count: usize| "x\r\n".repeat(count).into_bytes();
    let commands = |stoat: &Stoat| -> Vec<String> {
        let ws = stoat.active_workspace();
        ws.runs[run_id]
            .blocks
            .iter()
            .map(|id| ws.cmds[*id].command.clone())
            .collect()
    };

    for command in ["l1", "l2", "l3"] {
        h.type_text(command);
        h.type_keys("enter");
        h.inject_run_output(run_id, &lines(4_000));
        h.inject_run_done(run_id, 0);
    }
    assert_eq!(
        commands(&h.stoat),
        ["l2", "l3"],
        "the third output passes the cap"
    );

    h.inject_run_output(run_id, &lines(2_510));
    assert_eq!(
        commands(&h.stoat),
        ["l2", "l3"],
        "output up to the cap exactly drops nothing"
    );

    h.type_text("l4");
    h.type_keys("enter");
    assert_eq!(
        commands(&h.stoat),
        ["l3", "l4"],
        "the new block's row passes the cap"
    );
}

/// Open a Run pane, run `ls`, and give its block `output`, in a pane pinned to
/// 40 by 10 cells.
///
/// Each capture lays the panes out again over the whole terminal, so the pin
/// comes after the last one, and a press or a wheel notch reads the pinned
/// pane.
fn open_run_with_output(h: &mut stoat::test_harness::TestHarness, output: &[u8]) -> RunId {
    let run_id = h.open_run();
    h.submit_run("ls");
    h.inject_run_output(run_id, output);
    let pane_id = h.stoat.active_workspace().panes.focus();
    h.stoat.active_workspace_mut().panes.pane_mut(pane_id).area = Rect::new(0, 0, 40, 10);
    run_id
}

/// A scratch file whose diff map marks two changes, on rows 1 and 5.
fn open_two_change_diff(h: &mut stoat::test_harness::TestHarness) {
    open_scratch_file(h, "keep\nnew\nmid\nmid\nmid\nnew2\ntail\n");
    install_two_change_map(h);
}

/// Install the two-change map on the focused buffer.
///
/// Closing the diff view drops its base, which stales the map, and a scratch
/// file has no repository to diff again, so a test that reopens the view puts
/// the map back first.
fn install_two_change_map(h: &mut stoat::test_harness::TestHarness) {
    h.seed_current_diff_map("keep\nold\nmid\nmid\nmid\nold2\ntail\n");
}

fn focused_cursor_row(stoat: &mut Stoat) -> u32 {
    let (buffer_id, offset) = stoat.focused_cursor_pos().expect("focused cursor");
    let ws = stoat.active_workspace();
    let buffer = ws.buffers.get(buffer_id).expect("buffer");
    let guard = buffer.read().expect("poisoned");
    guard.rope().offset_to_point(offset).row
}

fn set_focused_cursor_row(stoat: &mut Stoat, row: u32) {
    let editor = app::focused_editor_mut(stoat).expect("focused editor");
    action_handlers::movement::set_cursor_row(editor, row);
}

#[test]
fn opening_diff_view_lands_on_the_nearest_change() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_two_change_diff(&mut h);

    h.stoat.toggle_diff_view();
    let from_the_top = focused_cursor_row(&mut h.stoat);
    h.stoat.toggle_diff_view();
    let after_closing = focused_cursor_row(&mut h.stoat);
    set_focused_cursor_row(&mut h.stoat, 4);
    install_two_change_map(&mut h);
    h.stoat.toggle_diff_view();

    assert_eq!(
        (
            from_the_top,
            after_closing,
            focused_cursor_row(&mut h.stoat)
        ),
        (1, 1, 5),
        "the view opens on the change nearest the cursor, and closing it leaves the cursor",
    );
}

#[test]
fn opening_diff_view_keeps_a_cursor_that_sits_on_a_change() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_two_change_diff(&mut h);
    set_focused_cursor_row(&mut h.stoat, 5);
    let jumps = |stoat: &Stoat| {
        let ws = stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).jumplist.entries().len()
    };
    let jumps_before = jumps(&h.stoat);

    h.stoat.toggle_diff_view();

    assert_eq!(
        (focused_cursor_row(&mut h.stoat), jumps(&h.stoat)),
        (5, jumps_before),
        "the cursor stays on its change, and no jump is recorded",
    );
}

/// Opens a scratch buffer with a small HEAD-vs-buffer diff installed, so
/// `toggle_diff_view` finds a ready map and skips the on-demand compute.
fn open_scratch_with_diff(h: &mut stoat::test_harness::TestHarness) {
    open_scratch_file(h, "keep\nnew\ntail\n");
    h.seed_current_diff_map("keep\nold\ntail\n");
}

#[test]
fn opening_diff_view_widens_the_focused_pane() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_scratch_with_diff(&mut h);
    h.type_keys("space a s");

    let (focused, other, focused_area, other_area) = {
        let panes = &h.stoat.active_workspace().panes;
        let focused = panes.focus();
        let other = panes
            .split_pane_ids()
            .into_iter()
            .find(|&id| id != focused)
            .expect("a second pane");
        (
            focused,
            other,
            panes.pane(focused).area,
            panes.pane(other).area,
        )
    };

    h.stoat.toggle_diff_view();
    {
        let panes = &h.stoat.active_workspace().panes;
        assert_eq!(
            panes.widened(),
            Some(focused),
            "opening the diff widens the focused pane"
        );
        assert!(
            panes.pane(focused).area.width > focused_area.width,
            "the widened pane grows past its split width"
        );
    }

    h.stoat.toggle_diff_view();
    {
        let panes = &h.stoat.active_workspace().panes;
        assert_eq!(panes.widened(), None, "closing the diff unwidens");
        assert_eq!(
            panes.pane(focused).area,
            focused_area,
            "the focused pane is restored"
        );
        assert_eq!(
            panes.pane(other).area,
            other_area,
            "the other pane is restored"
        );
    }
}

#[test]
fn opening_diff_view_leaves_an_unwidenable_layout_put() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_scratch_with_diff(&mut h);
    h.type_keys("space a s");
    h.type_keys("space a v");
    h.type_keys("space a k");

    let focused = h.stoat.active_workspace().panes.focus();
    h.stoat.toggle_diff_view();

    let ws = h.stoat.active_workspace();
    assert_eq!(
        ws.panes.widened(),
        None,
        "a layout with no clean cover is left unwidened"
    );
    let editor_id = match ws.panes.pane(focused).view {
        View::Editor(id) => id,
        _ => panic!("focused pane is not an editor"),
    };
    assert!(
        ws.editors[editor_id].diff_view,
        "the diff still opens even when the pane cannot widen"
    );
}

#[test]
fn focusing_away_from_an_open_diff_unwidens_and_keeps_the_diff() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_scratch_with_diff(&mut h);
    h.type_keys("space a s");

    let (focused, other, editor_id) = {
        let ws = h.stoat.active_workspace();
        let focused = ws.panes.focus();
        let other = ws
            .panes
            .split_pane_ids()
            .into_iter()
            .find(|&id| id != focused)
            .expect("a second pane");
        let editor_id = match ws.panes.pane(focused).view {
            View::Editor(id) => id,
            _ => panic!("focused pane is not an editor"),
        };
        (focused, other, editor_id)
    };

    h.stoat.toggle_diff_view();
    assert_eq!(h.stoat.active_workspace().panes.widened(), Some(focused));

    h.stoat.active_workspace_mut().panes.set_focus(other);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        ws.panes.widened(),
        None,
        "focusing another pane restores the layout"
    );
    assert!(
        ws.editors[editor_id].diff_view,
        "the diff view stays open on the original editor"
    );
}

#[test]
fn opening_diff_view_scrolls_a_far_first_hunk_into_the_viewport() {
    let mut h = stoat::test_harness::TestHarness::default();
    let base: String = (0..30).map(|i| format!("line {i:02}\n")).collect();
    let text: String = (0..30)
        .map(|i| {
            if i == 20 {
                "changed\n".to_string()
            } else {
                format!("line {i:02}\n")
            }
        })
        .collect();
    open_scratch_file(&mut h, &text);

    let buffer_id = {
        let ws = h.stoat.active_workspace();
        match ws.panes.pane(ws.panes.focus()).view {
            View::Editor(id) => ws.editors[id].buffer_id,
            _ => panic!("focused pane is not an editor"),
        }
    };
    {
        let dm = stoat::diff_map::DiffMap::from_structural_changes(
            stoat_language::structural_diff::diff(&base, &text),
            Arc::new(base.to_string()),
            &text,
        );
        h.stoat
            .active_workspace_mut()
            .install_test_diff_map(buffer_id, dm);
    }

    // A ten-row viewport with the first hunk (buffer row 20) far below it.
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("editor");
        editor.viewport_rows = Some(10);
        editor.scroll_row = 0;
    }

    h.stoat.toggle_diff_view();

    let editor = app::focused_editor_mut(&mut h.stoat).expect("editor");
    let scroll_row = editor.scroll_row;
    let cursor_row = editor_view::cursor_display_row(editor);
    assert!(
        scroll_row > 0,
        "opening the diff view scrolled away from the top"
    );
    assert!(
        (scroll_row..scroll_row + 10).contains(&cursor_row),
        "the first hunk's display row {cursor_row} sits inside the viewport [{scroll_row}, {})",
        scroll_row + 10,
    );
}

#[test]
fn stoat_review_opens_the_first_changed_file_on_its_first_hunk() {
    let mut h = stoat::test_harness::TestHarness::default();
    let workdir = PathBuf::from("/repo");
    h.stage_review_scenario(&workdir, &[("changed.rs", "a\nb\nc\n", "a\nX\nc\n")]);
    h.stoat.set_diff_warm_auto(true);

    // Mirrors the `stoat review` startup on the pathless scratch.
    h.stoat.open_working_tree_diff();
    h.settle();

    let (_, buffer_id) = h.stoat.focused_editor_ids().expect("focused editor");
    let path = {
        let ws = h.stoat.active_workspace();
        ws.buffers.path_for(buffer_id).map(|p| p.to_path_buf())
    };
    assert_eq!(
        path,
        Some(workdir.join("changed.rs")),
        "opened the first changed file",
    );
    assert!(
        app::focused_editor_mut(&mut h.stoat)
            .expect("editor")
            .diff_view,
        "the diff view is on for the opened file",
    );

    let (cursor_buffer, offset) = h.stoat.focused_cursor_pos().expect("focused cursor");
    let cursor_row = {
        let ws = h.stoat.active_workspace();
        let buffer = ws.buffers.get(cursor_buffer).expect("buffer");
        let guard = buffer.read().expect("poisoned");
        guard.rope().offset_to_point(offset).row
    };
    assert_eq!(cursor_row, 1, "the cursor sits on the file's first hunk");
}

#[test]
fn diff_from_an_unchanged_file_crosses_into_the_first_changed_file() {
    let mut h = stoat::test_harness::TestHarness::default();
    let workdir = PathBuf::from("/repo");
    h.stage_review_scenario(&workdir, &[("changed.rs", "a\nb\nc\n", "a\nX\nc\n")]);
    // plain.rs is tracked but unchanged. Its HEAD content and working-tree
    // copy are identical, so it never appears in the changed list.
    h.fake_git()
        .add_repo(workdir.clone())
        .with_fs(h.fake_fs())
        .head_file("plain.rs", "one\ntwo\nthree\n");
    h.fake_fs()
        .insert_file(workdir.join("plain.rs"), b"one\ntwo\nthree\n");
    h.stoat.set_diff_warm_auto(true);

    action_handlers::dispatch(
        &mut h.stoat,
        &OpenFile {
            path: workdir.join("plain.rs"),
        },
    );
    h.settle();

    h.stoat.toggle_diff_view();
    h.settle();

    let (_, buffer_id) = h.stoat.focused_editor_ids().expect("focused editor");
    let path = {
        let ws = h.stoat.active_workspace();
        ws.buffers.path_for(buffer_id).map(|p| p.to_path_buf())
    };
    assert_eq!(
        path,
        Some(workdir.join("changed.rs")),
        "diff from an unchanged file crosses into the first changed file",
    );
    assert!(
        app::focused_editor_mut(&mut h.stoat)
            .expect("editor")
            .diff_view,
        "the diff view is on for the crossed-into file",
    );

    let (cursor_buffer, offset) = h.stoat.focused_cursor_pos().expect("focused cursor");
    let cursor_row = {
        let ws = h.stoat.active_workspace();
        let buffer = ws.buffers.get(cursor_buffer).expect("buffer");
        let guard = buffer.read().expect("poisoned");
        guard.rope().offset_to_point(offset).row
    };
    assert_eq!(
        cursor_row, 1,
        "the cursor lands on the changed file's first hunk"
    );
}

#[test]
fn a_change_walk_press_before_the_hunks_land_replays_on_them() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stage_review_scenario(
        "/repo",
        &[
            ("a.rs", "a\nb\n", "a\nX\n"),
            ("b.rs", "a\nb\nc\nd\ne\n", "a\nX\nc\nd\nY\n"),
        ],
    );
    h.open_file(Path::new("/repo/a.rs"));
    h.stoat.toggle_diff_view();
    h.settle();

    h.stoat.open_file(Path::new("/repo/b.rs"));
    for _ in 0..2 {
        action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoNextChange);
    }
    assert_eq!(
        (
            focused_cursor_row(&mut h.stoat),
            h.stoat.pending_changed_file_jump.is_none(),
        ),
        (0, true),
        "the presses wait for the hunks rather than cross out of the file",
    );

    h.settle();
    assert_eq!(
        focused_cursor_row(&mut h.stoat),
        4,
        "the presses replay on the hunks and land on the second change",
    );
}

#[test]
fn stoat_review_with_no_changes_stays_on_the_scratch() {
    let mut h = stoat::test_harness::TestHarness::default();
    let workdir = PathBuf::from("/repo");
    h.stage_review_scenario(&workdir, &[]);
    h.stoat.set_diff_warm_auto(true);

    let scratch = h.stoat.focused_editor_ids().expect("editor").1;

    h.stoat.open_working_tree_diff();
    h.settle();

    assert_eq!(
        h.stoat.focused_editor_ids().expect("editor").1,
        scratch,
        "focus stays on the startup scratch when nothing changed",
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("no more changes"),
        "the status reports that there are no changes",
    );
}

/// The session that a start restores can have the focus on a shell, or on a file
/// that has changes of its own and is not the first.
#[test]
fn stoat_review_opens_the_first_changed_file_whatever_has_the_focus() {
    let shown_over = |focus: fn(&mut stoat::test_harness::TestHarness)| {
        let mut h = stoat::test_harness::TestHarness::default();
        h.stage_review_scenario(
            "/repo",
            &["a.rs", "b.rs", "c.rs"].map(|name| (name, "head\n", "working\n")),
        );
        focus(&mut h);
        h.stoat.open_working_tree_diff();
        h.settle();

        let diff_view = app::focused_editor_mut(&mut h.stoat).map(|editor| editor.diff_view);
        (
            stoat::test_harness::editor::focused_buffer_path(&h.stoat),
            diff_view,
        )
    };

    let first = (PathBuf::from("/repo/a.rs"), Some(true));
    assert_eq!(
        [
            shown_over(|h| {
                h.open_shell();
            }),
            shown_over(|h| h.open_file(Path::new("/repo/b.rs"))),
        ],
        [first.clone(), first],
    );
}

#[test]
fn stoat_review_with_no_changes_leaves_the_restored_panes() {
    let panes = |h: &stoat::test_harness::TestHarness| {
        let panes = &h.stoat.active_workspace().panes;
        let views: Vec<View> = panes
            .split_panes()
            .map(|(_, pane)| pane.view.clone())
            .collect();
        (views, panes.widened(), panes.focus())
    };

    for shell_in_focus in [false, true] {
        let mut h = stoat::test_harness::TestHarness::default();
        h.stage_review_scenario("/repo", &[]);
        h.open_side_by_side(("/repo/a.rs", "a\n"), ("/repo/b.rs", "b\n"));
        if shell_in_focus {
            h.open_shell();
        }
        let restored = panes(&h);

        h.stoat.open_working_tree_diff();
        h.settle();

        assert_eq!(
            (panes(&h), h.stoat.pending_message.as_deref()),
            (restored, Some("no more changes")),
            "shell in focus: {shell_in_focus}",
        );
    }
}

#[test]
fn a_git_write_stales_open_diffs_with_no_precompute() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stage_review_scenario("/repo", &[("a.txt", "a\nb\n", "a\nc\n")]);
    h.stoat.set_diff_warm_auto(true);
    h.open_file(Path::new("/repo/a.txt"));
    h.settle_diff_jobs();

    let buffer_id = h.stoat.focused_editor_ids().expect("focused editor").1;
    assert!(
        h.stoat.active_workspace().diff_map_current(buffer_id),
        "the settled job leaves the buffer's diff current",
    );

    // The gate that used to arm the diff-refresh debounce does not apply
    // here, because precompute is off.
    h.stoat.set_diff_warm_auto(false);

    h.fake_fs_watcher()
        .inject(Path::new("/repo/.git/HEAD"), FsEventKind::Modified);
    debounce::drain_fs_watch_events(&mut h.stoat);
    h.advance_clock(FS_WATCH_DEBOUNCE);

    assert!(
        !h.stoat.active_workspace().diff_map_current(buffer_id),
        "a .git write stales the open buffer's diff map even with no precompute",
    );
}

#[test]
fn minimap_click_scrolls_to_the_proportional_line() {
    let mut h = stoat::test_harness::TestHarness::default();
    let editor_id = open_with_minimap_strip(&mut h);

    // Strip cell row 5 of a fits-file (60 <= 10*6) points at line 5*6+3 = 33,
    // centered in the 20-row viewport -> scroll 23.
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 74, 5));

    let editor = &h.stoat.active_workspace().editors[editor_id];
    assert_eq!(
        editor.scroll_row, 23,
        "the click eases to the centered proportional row"
    );
    assert_eq!(
        editor.scroll_glide,
        ScrollGlide::Page,
        "the scrub glides like a page motion"
    );
    assert_eq!(
        h.stoat.minimap_drag,
        Some(MinimapDrag::Editor(editor_id)),
        "the press arms the scrub"
    );
}

/// A follow or a jump leaves the eased offset on its old sub-row, and a strip
/// press reads the declared rest instead, as the emit does. Strip cell row 5
/// points at line 40 under the window of row 10 and at line 41 under 10.75, so
/// the press centers row 30 or row 31.
#[test]
fn minimap_click_reads_the_declared_rest() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    let body: String = (0..200)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    open_scratch_file(&mut h, &body);
    let editor_id = h.stoat.focused_editor_ids().expect("editor").0;

    let mut press_at_rest = |frac: f32| {
        {
            let editor = &mut h.stoat.active_workspace_mut().editors[editor_id];
            editor.minimap_rect = Some(Rect::new(72, 0, 8, 10));
            editor.viewport_rows = Some(20);
            editor.scroll_row = 10;
            editor.scroll_frac = frac;
            editor.scroll_offset = 10.75;
            editor.scroll_glide = ScrollGlide::None;
        }
        h.stoat
            .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 74, 5));
        h.stoat
            .update(mouse_event(MouseEventKind::Up(MouseButton::Left), 74, 5));
        let editor = &h.stoat.active_workspace().editors[editor_id];
        (editor.scroll_row, editor.scroll_offset, editor.scroll_glide)
    };
    assert_eq!(
        (press_at_rest(0.0), press_at_rest(0.75)),
        (
            (30, 10.0, ScrollGlide::Page),
            (31, 10.75, ScrollGlide::Page)
        ),
        "a stale sub-row resolves and glides from the row, a wheel rest from its fraction"
    );
}

/// A strip that folds a band of lines into each row resolves a press to a row
/// against the view in rows, as the thumb ships it, and centers the middle line
/// of that row's band. A 400-line file at 4 lines a row takes 100 rows, and
/// cell row 5 of a 10-cell strip over the view at line 100 is row 43, whose
/// band 172..176 centers on line 174, scrolled to 164 in a 20-row viewport.
#[test]
fn a_click_on_a_band_row_centers_its_middle_line() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    let body: String = (0..400)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    open_scratch_file(&mut h, &body);
    let editor_id = h.stoat.focused_editor_ids().expect("editor").0;
    {
        let editor = &mut h.stoat.active_workspace_mut().editors[editor_id];
        editor.minimap_rect = Some(Rect::new(72, 0, 8, 10));
        editor.minimap_density = Some(Density {
            lines_per_row: 4,
            tier: Tier::Fit,
            fits: true,
            whole_lines_per_row: 4,
        });
        editor.viewport_rows = Some(20);
        editor.scroll_row = 100;
        editor.scroll_frac = 0.0;
        editor.scroll_offset = 100.0;
        editor.scroll_glide = ScrollGlide::None;
    }

    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 74, 5));

    assert_eq!(
        h.stoat.active_workspace().editors[editor_id].scroll_row,
        164
    );
}

/// A press on the Coverage Rail, the strip's last column while the file does
/// not fit, scrubs by the rail's fold and arms a rail drag. Cell row 5 of a
/// 10-cell strip is rail row 33, whose band of 44 lines centers on line 1,474,
/// scrolled to 1,464 in a 20-row viewport.
#[test]
fn a_rail_press_scrubs_to_its_line() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    let body: String = (0..6_000)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    open_scratch_file(&mut h, &body);
    let editor_id = h.stoat.focused_editor_ids().expect("editor").0;
    {
        let editor = &mut h.stoat.active_workspace_mut().editors[editor_id];
        editor.minimap_rect = Some(Rect::new(72, 0, 8, 10));
        editor.minimap_density = Some(Density {
            lines_per_row: 11,
            tier: Tier::Fit,
            fits: false,
            whole_lines_per_row: 44,
        });
        editor.viewport_rows = Some(20);
        editor.scroll_row = 0;
        editor.scroll_frac = 0.0;
        editor.scroll_offset = 0.0;
        editor.scroll_glide = ScrollGlide::None;
    }

    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 79, 5));

    assert_eq!(
        (
            h.stoat.active_workspace().editors[editor_id].scroll_row,
            h.stoat.minimap_drag
        ),
        (1_464, Some(MinimapDrag::Rail(editor_id))),
    );
}

/// The strip draws one row per buffer line, so a click resolves to a buffer
/// line and must be converted before it drives the display-row scroll. With
/// every line wrapped in two, an unconverted target lands halfway up the
/// file from the block the pointer was over.
#[test]
fn minimap_click_targets_the_clicked_buffer_line_when_wrapped() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    let body: String = (0..60)
        .map(|_| "w".repeat(100))
        .collect::<Vec<_>>()
        .join("\n");
    open_scratch_file(&mut h, &body);
    let editor_id = h.stoat.focused_editor_ids().expect("editor").0;
    let display_rows = {
        let editor = &mut h.stoat.active_workspace_mut().editors[editor_id];
        editor.minimap_rect = Some(Rect::new(72, 0, 8, 10));
        editor.viewport_rows = Some(20);
        editor.display_map.set_wrap_width(Some(60));
        editor.display_map.snapshot().line_count()
    };
    assert_eq!(display_rows, 120, "every line must wrap into two rows");

    // The 60-line file fits the strip's 10 * LINES_PER_CELL rows, so cell
    // row 5 points at buffer line 5*6+3.
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 74, 5));

    let editor = &mut h.stoat.active_workspace_mut().editors[editor_id];
    let scroll_row = editor.scroll_row;
    let centered = editor
        .display_map
        .snapshot()
        .display_to_buffer(DisplayPoint::new(scroll_row + 10, 0))
        .expect("a text row")
        .row;
    assert_eq!(
        (scroll_row, centered),
        (56, 33),
        "the click centers the buffer line under the pointer, not the display row"
    );
}

#[test]
fn minimap_leaves_text_clicks_to_the_cursor() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat
        .active_workspace_mut()
        .panes
        .resize(Rect::new(0, 0, 80, 24));
    let editor_id = open_with_minimap_strip(&mut h);

    // A press in the text area, left of the strip, never arms the scrub.
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 4));

    assert_eq!(
        h.stoat.minimap_drag, None,
        "a text press does not arm the scrub"
    );
    assert_eq!(
        h.stoat.active_workspace().editors[editor_id].scroll_row,
        0,
        "a text press does not scroll the pane"
    );
    assert!(
        h.stoat
            .newest_cursor_offset(editor_id)
            .is_some_and(|o| o > 0),
        "the text press still moves the cursor off the buffer start"
    );
}

#[test]
fn minimap_drag_scrolls_monotonically() {
    let mut h = stoat::test_harness::TestHarness::default();
    let editor_id = open_with_minimap_strip(&mut h);

    let mut rows = Vec::new();
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 74, 1));
    rows.push(h.stoat.active_workspace().editors[editor_id].scroll_row);
    for row in [3u16, 5, 7, 9] {
        h.stoat.update(mouse_event(
            MouseEventKind::Drag(MouseButton::Left),
            74,
            row,
        ));
        rows.push(h.stoat.active_workspace().editors[editor_id].scroll_row);
    }
    h.stoat
        .update(mouse_event(MouseEventKind::Up(MouseButton::Left), 74, 9));

    assert!(
        rows.windows(2).all(|w| w[1] >= w[0]),
        "dragging down the strip scrolls monotonically down: {rows:?}"
    );
    assert!(rows[4] > rows[0], "the drag moved the viewport: {rows:?}");
    assert_eq!(h.stoat.minimap_drag, None, "releasing clears the scrub");
}

#[test]
fn single_band_click_scrubs_the_focused_editor_not_the_pane_under_it() {
    use stoat_config::MinimapMode;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.settings.editor_minimap = Some(MinimapMode::Single);
    h.resize(200, 24);

    let long: String = (0..200).map(|i| format!("line {i}\n")).collect();
    let a = h.write_file("a.txt", &long);
    let b = h.write_file("b.txt", "short\n");
    h.open_file(&a);
    h.type_action("SplitRight()");
    h.open_file(&b);
    // Focus the left pane (the long buffer) while the band overlays the right.
    h.type_action("FocusLeft()");
    h.settle();
    let _ = h.stoat.render();

    let focused = h.stoat.focused_editor_ids().expect("focused editor").0;
    let band = h
        .stoat
        .surface
        .single_minimap_rect
        .expect("single mode reserves a band");
    let col = band.x + band.width / 2;
    let row = band.y + band.height / 2;

    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        col,
        row,
    ));
    assert_eq!(
        h.stoat.minimap_drag,
        Some(MinimapDrag::Editor(focused)),
        "the band press arms a scrub of the focused editor"
    );
    let after_click = h.stoat.active_workspace().editors[focused].scroll_row;
    assert!(
        after_click > 0,
        "the band click scrolls the focused editor toward the clicked line"
    );

    h.stoat.update(mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        col,
        row + 2,
    ));
    let after_drag = h.stoat.active_workspace().editors[focused].scroll_row;
    assert!(
        after_drag >= after_click,
        "dragging down the band re-scrubs monotonically: {after_click} -> {after_drag}"
    );
    h.stoat.update(mouse_event(
        MouseEventKind::Up(MouseButton::Left),
        col,
        row + 2,
    ));
    assert_eq!(h.stoat.minimap_drag, None, "releasing clears the scrub");

    // In per-pane mode the same right-edge coordinates belong to the right
    // pane, so they never scrub the focused-left editor.
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    {
        let editor = h
            .stoat
            .active_workspace_mut()
            .editors
            .get_mut(focused)
            .expect("focused editor");
        editor.scroll_row = 0;
        editor.scroll_offset = 0.0;
    }
    let _ = h.stoat.render();
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        col,
        row,
    ));
    assert_eq!(
        h.stoat.active_workspace().editors[focused].scroll_row,
        0,
        "in per-pane mode the right-edge click leaves the focused-left editor"
    );
}

/// A stoatty that reads a borderless panel, under a theme with a chrome
/// surface, lays the panes out one column in from each window edge. An older
/// stoatty, a plain terminal, and a theme with no chrome surface keep the
/// flush layout.
#[test]
fn islands_inset_the_pane_layout_one_column_from_each_edge() {
    let default_dark = {
        let (config, _) = stoat_config::parse(DEFAULT_KEYMAP);
        let config = config.expect("the shipped config parses");
        Arc::new(stoat::theme::Theme::from_config(&config, "default_dark").expect("theme loads"))
    };
    let layout = |stoatty: bool, protocol: u32, theme: Option<&Arc<stoat::theme::Theme>>| {
        let mut h = stoat::test_harness::TestHarness::default();
        h.stoat.stoatty = stoatty;
        h.stoat.stoatty_protocol = protocol;
        if let Some(theme) = theme {
            h.stoat.theme = theme.clone();
        }
        h.stoat.layout_size()
    };

    // The window's last row is its status row, so the panes stop above it.
    let full = Rect::new(0, 0, 80, 23);
    assert_eq!(
        [
            layout(true, BACKDROP_PANEL_PROTOCOL, None),
            layout(true, BACKDROP_PANEL_PROTOCOL - 1, None),
            layout(false, BACKDROP_PANEL_PROTOCOL, None),
            layout(true, BACKDROP_PANEL_PROTOCOL, Some(&default_dark)),
        ],
        [Rect::new(1, 0, 78, 23), full, full, full],
        "ermine_night under islands, then an older stoatty, a plain terminal, and default_dark",
    );
}

/// A walk that a blame checkout opened takes the checkout banner's rows above
/// the pane tree, one row in cells and two as a band. A walk of the commit list
/// takes none, and the rows go back to the panes when the walk ends.
#[test]
fn a_blame_walk_takes_the_banner_rows_above_the_panes() {
    let tops = |protocol: u32| {
        let mut h = stoat::test_harness::TestHarness::default();
        h.stoat.stoatty_protocol = protocol;
        let blame = || ReviewWalk::blame_checkout("c1", ReturnRef::Branch("main".into()), None);
        let commits = ReviewWalk {
            origin: WalkOrigin::Commits,
            ..blame()
        };
        [None, Some(blame()), Some(commits), None].map(|walk| {
            h.stoat.active_workspace_mut().review_walk = walk;
            (h.stoat.banner_rows(), h.stoat.layout_size().y)
        })
    };

    assert_eq!(
        [tops(0), tops(NUDGE_PROTOCOL)],
        [
            [(0, 0), (1, 1), (0, 0), (0, 0)],
            [(0, 0), (2, 2), (0, 0), (0, 0)],
        ],
        "the banner rows and the pane tree's top with no walk, a blame walk, a commits walk, \
         and no walk again, in cells and then under bands",
    );
}

/// The checkout banner takes its rows in the main window alone.
///
/// The main window's panes start under the bar's band and the banner's, and
/// an Extended Window's start under the bar's band.
#[test]
fn the_checkout_banner_takes_rows_in_the_main_window_alone() {
    let mut h = stoat::test_harness::TestHarness::default();
    let w = h.open_window("left", 40, 10);
    h.stoat.active_workspace_mut().review_walk = Some(ReviewWalk::blame_checkout(
        "c1",
        ReturnRef::Branch("main".into()),
        None,
    ));

    assert_eq!(
        [
            (h.stoat.banner_rows(), h.stoat.layout_size().y),
            h.stoat
                .in_window(w, |stoat| (stoat.banner_rows(), stoat.layout_size().y)),
        ],
        [(2, 4), (0, 2)]
    );
}

/// The single minimap band starts under the checkout banner's row, as the pane
/// tree does, and still stops above the status row.
#[test]
fn the_single_band_starts_under_the_checkout_banner() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.settings.editor_minimap = Some(MinimapMode::Single);
    h.resize(200, 24);
    let file = h.write_file("a.txt", "a\n");
    h.open_file(&file);
    h.stoat.active_workspace_mut().review_walk = Some(ReviewWalk::blame_checkout(
        "c1",
        ReturnRef::Branch("main".into()),
        None,
    ));
    let _ = h.stoat.render();

    let band = h
        .stoat
        .surface
        .single_minimap_rect
        .map(|band| (band.y, band.height));
    assert_eq!((band, h.stoat.layout_size().y), (Some((1, 22)), 1));
}

#[test]
fn divider_drag_resizes_the_split() {
    let mut h = stoat::test_harness::TestHarness::default();
    let ws = h.stoat.active_workspace_mut();
    let left = ws.panes.focus();
    let right = ws.panes.split(stoat::pane::Axis::Vertical);
    ws.panes.resize(Rect::new(0, 0, 101, 24));

    let la = h.stoat.active_workspace().panes.pane(left).area;
    let divider_col = la.x + la.width;
    let left_w0 = la.width;
    let focus0 = h.stoat.active_workspace().panes.focus();

    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        divider_col,
        5,
    ));
    assert!(
        h.stoat.divider_drag.is_some(),
        "clicking a divider arms a drag"
    );
    assert_eq!(
        h.stoat.active_workspace().panes.focus(),
        focus0,
        "a divider click does not move focus"
    );

    h.stoat.update(mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        divider_col + 2,
        5,
    ));
    assert_eq!(
        h.stoat.active_workspace().panes.pane(left).area.width,
        left_w0 + 2,
        "dragging the divider right widens the left pane"
    );
    assert_eq!(
        h.stoat.active_workspace().panes.pane(right).area.width,
        98 - left_w0,
        "the right pane shrinks by the same delta"
    );

    h.stoat.update(mouse_event(
        MouseEventKind::Up(MouseButton::Left),
        divider_col + 2,
        5,
    ));
    assert!(h.stoat.divider_drag.is_none(), "releasing clears the drag");
}

/// A finder-family modal wide enough for two panes, with the list and preview
/// rects the renderer would paint.
fn side_by_side_layout(h: &stoat::test_harness::TestHarness, kind: ModalKind) -> (Rect, Rect) {
    let (open_kind, _) =
        mouse::open_modal_separator(&h.stoat).expect("the modal shows a preview beside its list");
    assert_eq!(open_kind, kind, "the expected modal is the open one");
    let content = match kind {
        ModalKind::SymbolFinder => {
            let finder = h.stoat.symbol_finder.as_ref().expect("open");
            let (_, _, list, preview) = stoat::render::symbol_finder::symbol_finder_layout(
                h.stoat.size(),
                finder.content_rows,
                modal_zoom_steps(&h.stoat.modal_zoom, kind),
                modal_split_share(&h.stoat.modal_split, kind),
            )
            .expect("fits");
            (list, preview)
        },
        ModalKind::FileFinder => {
            let layout = finder_layout(h);
            (layout.list, layout.preview)
        },
        _ => {
            let layout = stoat::render::file_finder::file_finder_layout(
                h.stoat.size(),
                (u16::MAX, u16::MAX),
                modal_zoom_steps(&h.stoat.modal_zoom, kind),
                modal_split_share(&h.stoat.modal_split, kind),
            )
            .expect("fits");
            (layout.list, layout.preview)
        },
    };
    (content.0, content.1.expect("the preview pane is present"))
}

/// A harness with the file finder open over a terminal wide enough that the
/// modal splits into a list and a preview.
///
/// The workspace holds one file, because a finder that lists no row collapses
/// to its header and shows neither pane.
fn wide_finder_harness() -> stoat::test_harness::TestHarness {
    let mut h = stoat::test_harness::TestHarness::with_size(140, 40);
    seed(&mut h, &[("a.rs", "fn a() {}\n")]);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenFileFinder);
    h.settle();
    h
}

/// Dragging the column between a finder's list and its preview is how the
/// user gives one of them more room, so the drag has to land the line where
/// the pointer is.
#[test]
fn dragging_the_finder_vline_widens_the_list() {
    let mut h = wide_finder_harness();
    let (list, preview) = side_by_side_layout(&h, ModalKind::FileFinder);
    let vline = list.x + list.width;

    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        vline,
        list.y + 1,
    ));
    assert_eq!(
        h.stoat.modal_separator_drag,
        Some(ModalKind::FileFinder),
        "a press on the vline arms the drag"
    );

    h.stoat.update(mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        vline + 6,
        list.y + 1,
    ));
    let (widened, narrowed) = side_by_side_layout(&h, ModalKind::FileFinder);
    assert_eq!(
        widened.width,
        list.width + 6,
        "the list grows to exactly where the pointer left the line"
    );
    assert_eq!(
        narrowed.width,
        preview.width - 6,
        "and the preview gives up the same columns"
    );

    h.stoat.update(mouse_event(
        MouseEventKind::Up(MouseButton::Left),
        vline + 6,
        list.y + 1,
    ));
    assert_eq!(
        h.stoat.modal_separator_drag, None,
        "releasing clears the arm"
    );
}

/// The finder's vline stops above its footer, so a press on the footer row arms
/// no drag, while a press on the list's last row does.
#[test]
fn the_finder_vline_ends_above_the_footer() {
    let (list, _) = side_by_side_layout(&wide_finder_harness(), ModalKind::FileFinder);
    let armed = |row: u16| {
        let mut h = wide_finder_harness();
        h.stoat.update(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            list.x + list.width,
            row,
        ));
        h.stoat.modal_separator_drag
    };
    let last = list.y + list.height - 1;
    assert_eq!(
        [armed(last), armed(last + 1)],
        [Some(ModalKind::FileFinder), None],
        "the list's last row arms the drag, and the footer row under it does not",
    );
}

/// The commits screen paints into a pane rather than a boxed modal, so its
/// separator is armed after the divider arm instead of inside the modal
/// pointer path. The share it writes holds for the session.
#[test]
fn dragging_the_commits_vline_widens_the_list() {
    use stoat::render::commits::{MIN_LIST_COLUMNS, commits_list_rect};

    let mut h = stoat::test_harness::TestHarness::with_size(140, 40);
    h.seed_linear_history("/repo", &[("c1", "first", &[("a.rs", "fn a() {}\n")])]);
    h.open_commits("/repo");

    let pane_area = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).area
    };
    let list = commits_list_rect(pane_area, None).expect("the list fits this terminal");
    let vline = list.x + list.width;
    let row = list.y + 1;

    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        vline,
        row,
    ));
    assert!(
        h.stoat.commits_separator_drag,
        "a press on the vline arms the drag"
    );

    h.stoat.update(mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        vline + 6,
        row,
    ));
    assert_eq!(
        commits_list_rect(pane_area, h.stoat.commits_split)
            .expect("the list still fits")
            .width,
        list.width + 6,
        "the list grows to exactly where the pointer left the line"
    );

    h.stoat
        .update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 0, row));
    assert_eq!(
        commits_list_rect(pane_area, h.stoat.commits_split)
            .expect("the list still fits")
            .width,
        MIN_LIST_COLUMNS,
        "a drag past the left edge floors at the list minimum"
    );

    h.stoat
        .update(mouse_event(MouseEventKind::Up(MouseButton::Left), 0, row));
    assert!(!h.stoat.commits_separator_drag, "releasing clears the arm");
}

#[test]
fn a_vline_drag_clamps_at_both_edges() {
    use stoat::render::picker::MIN_PANE_COLUMNS;

    let mut h = wide_finder_harness();
    let (list, preview) = side_by_side_layout(&h, ModalKind::FileFinder);
    let row = list.y + 1;
    let vline = list.x + list.width;
    // The two panes plus the one-column line are the whole body whatever the
    // share, so this is what a clamped split still has to add up to.
    let body = list.width + preview.width + 1;

    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        vline,
        row,
    ));

    h.stoat.update(mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        139,
        row,
    ));
    let (widest, thinnest) = side_by_side_layout(&h, ModalKind::FileFinder);
    assert_eq!(
        thinnest.width, MIN_PANE_COLUMNS,
        "dragged to the screen edge the preview keeps its floor"
    );
    assert_eq!(
        widest.width + thinnest.width + 1,
        body,
        "and the list takes the rest rather than overflowing the body"
    );

    h.stoat
        .update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 0, row));
    let (narrowest, _) = side_by_side_layout(&h, ModalKind::FileFinder);
    assert_eq!(
        narrowest.width, MIN_PANE_COLUMNS,
        "and dragged the other way the list keeps its own floor"
    );
}

/// Each kind stores its own share, so dragging one finder's line must not
/// move another's.
#[test]
fn each_finder_kind_drags_its_own_separator() {
    let mut h = stoat::test_harness::TestHarness::with_size(140, 40);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCodeSearch);
    h.settle();

    let (list, _) = side_by_side_layout(&h, ModalKind::CodeSearch);
    let row = list.y + 1;
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        list.x + list.width,
        row,
    ));
    h.stoat.update(mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        list.x + list.width + 5,
        row,
    ));

    assert_eq!(
        side_by_side_layout(&h, ModalKind::CodeSearch).0.width,
        list.width + 5,
        "code search's own line moves"
    );
    assert_eq!(
        h.stoat.modal_split.get(&ModalKind::FileFinder),
        None,
        "and the file finder's share is untouched"
    );
}

#[test]
fn the_symbol_finder_vline_drags_too() {
    let mut h = stoat::test_harness::TestHarness::with_size(140, 40);
    h.stoat.symbol_finder = {
        let executor = h.stoat.executor.clone();
        let mut finder = SymbolFinder::new(
            h.stoat.active_workspace_mut(),
            executor,
            BufferId::new(0),
            stoat::symbol_finder::SymbolFinderScope::Document,
            Vec::new(),
        );
        finder.content_rows = 12;
        Some(finder)
    };

    let (list, _) = side_by_side_layout(&h, ModalKind::SymbolFinder);
    let row = list.y + 1;
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        list.x + list.width,
        row,
    ));
    h.stoat.update(mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        list.x + list.width + 4,
        row,
    ));

    assert_eq!(
        side_by_side_layout(&h, ModalKind::SymbolFinder).0.width,
        list.width + 4,
        "the symbol list widens with its line"
    );
}

/// Code search covers a pane like every other modal, so a press over it must
/// not reach the editor beneath.
#[test]
fn a_press_over_code_search_never_reaches_the_buffer() {
    let mut h = stoat::test_harness::TestHarness::with_size(140, 40);
    h.seed_focused_buffer(&"line\n".repeat(200));
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCodeSearch);
    h.settle();
    let head = h.primary_head_offset();
    let (list, _) = side_by_side_layout(&h, ModalKind::CodeSearch);

    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        list.x + 4,
        list.y + 2,
    ));

    assert_eq!(
        h.primary_head_offset(),
        head,
        "the cursor in the covered editor stays where it was"
    );
}

#[test]
fn mouse_down_anchors_run_pane_selection() {
    let mut h = stoat::test_harness::TestHarness::default();
    let run_id = open_run_with_output(&mut h, b"hello\n");
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 4, 8));
    let ws = h.stoat.active_workspace();
    let block = ws
        .runs
        .get(run_id)
        .expect("run state exists")
        .active_block(&ws.cmds)
        .expect("active block exists");
    assert_eq!(
        block.selection,
        Some(GridSelection {
            anchor: (2, 0),
            head: (2, 0),
        }),
    );
}

#[test]
fn mouse_drag_updates_run_pane_selection_head() {
    let mut h = stoat::test_harness::TestHarness::default();
    // Two real output rows so the row-1 drag target lands inside the grid
    // (the trailing blank row after the final newline is not rendered).
    let run_id = open_run_with_output(&mut h, b"hello\nworld\n");
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 7));
    h.stoat
        .update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 6, 8));
    let ws = h.stoat.active_workspace();
    let block = ws
        .runs
        .get(run_id)
        .expect("run state exists")
        .active_block(&ws.cmds)
        .expect("active block exists");
    assert_eq!(
        block.selection,
        Some(GridSelection {
            anchor: (1, 0),
            head: (4, 1),
        }),
    );
}

#[test]
fn a_plain_click_release_clears_the_run_pane_selection() {
    let mut h = stoat::test_harness::TestHarness::default();
    let run_id = open_run_with_output(&mut h, b"hello\n");
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 5, 8));
    let release = h
        .stoat
        .update(mouse_event(MouseEventKind::Up(MouseButton::Left), 5, 8));
    let ws = h.stoat.active_workspace();
    let block = ws
        .runs
        .get(run_id)
        .expect("run state exists")
        .active_block(&ws.cmds)
        .expect("active block exists");
    assert_eq!(
        (block.selection, release),
        (None, UpdateEffect::Redraw),
        "the release drops the one-cell selection and repaints without it"
    );
}

#[test]
fn a_run_pane_drag_copies_and_drops_its_selection() {
    let mut h = stoat::test_harness::TestHarness::default();
    let run_id = open_run_with_output(&mut h, b"hello\n");
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 2, 8));
    h.stoat
        .update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 6, 8));
    let release = h
        .stoat
        .update(mouse_event(MouseEventKind::Up(MouseButton::Left), 6, 8));
    let ws = h.stoat.active_workspace();
    let selection = ws
        .runs
        .get(run_id)
        .expect("run state exists")
        .active_block(&ws.cmds)
        .expect("active block exists")
        .selection;

    assert_eq!(
        (
            h.fake_clipboard().writes(),
            selection,
            h.stoat.pending_message.as_deref(),
            release
        ),
        (
            vec!["hello".to_string()],
            None,
            Some("copied 1 line to clipboard"),
            UpdateEffect::Redraw
        ),
        "the release copies, drops the highlight, reports the copy, and repaints"
    );
}

#[test]
fn mouse_down_outside_active_block_does_not_select() {
    let mut h = stoat::test_harness::TestHarness::default();
    let run_id = open_run_with_output(&mut h, b"hello\n");
    for (col, row) in [(4u16, 0u16), (4, 7), (4, 9), (1, 8), (52, 8)] {
        h.stoat.update(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            col,
            row,
        ));
        let ws = h.stoat.active_workspace();
        let block = ws
            .runs
            .get(run_id)
            .expect("run state exists")
            .active_block(&ws.cmds)
            .expect("active block exists");
        assert_eq!(
            block.selection, None,
            "click at ({col},{row}) should not anchor",
        );
    }
}

#[test]
fn mouse_drag_without_prior_down_is_noop() {
    let mut h = stoat::test_harness::TestHarness::default();
    let run_id = open_run_with_output(&mut h, b"hello\n");
    h.stoat
        .update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 4, 8));
    let ws = h.stoat.active_workspace();
    let block = ws
        .runs
        .get(run_id)
        .expect("run state exists")
        .active_block(&ws.cmds)
        .expect("active block exists");
    assert_eq!(block.selection, None);
}

#[test]
fn mouse_on_view_without_handler_is_noop() {
    let mut h = stoat::test_harness::TestHarness::default();
    let pane_id = h.stoat.active_workspace().panes.focus();
    let pane = h.stoat.active_workspace_mut().panes.pane_mut(pane_id);
    pane.view = View::Label("dummy".into());
    pane.area = Rect::new(0, 0, 40, 10);
    let effect = h
        .stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 5, 5));
    assert_eq!(effect, UpdateEffect::None);
}

#[test]
fn mouse_up_after_drag_writes_selection_to_clipboard() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_run_with_output(&mut h, b"hello\n");
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 8));
    h.stoat
        .update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 5, 8));
    h.stoat
        .update(mouse_event(MouseEventKind::Up(MouseButton::Left), 5, 8));
    assert_eq!(h.fake_clipboard().writes(), vec!["ell"]);
}

#[test]
fn mouse_up_without_drag_skips_clipboard() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_run_with_output(&mut h, b"hello\n");
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 4, 8));
    h.stoat
        .update(mouse_event(MouseEventKind::Up(MouseButton::Left), 4, 8));
    assert!(h.fake_clipboard().writes().is_empty());
}

#[test]
fn mouse_up_with_no_selection_skips_clipboard() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_run_with_output(&mut h, b"hello\n");
    h.stoat
        .update(mouse_event(MouseEventKind::Up(MouseButton::Left), 4, 8));
    assert!(h.fake_clipboard().writes().is_empty());
}

#[test]
fn mouse_up_multi_row_drag_writes_joined_lines() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_run_with_output(&mut h, b"foo\nbar\n");
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 7));
    h.stoat
        .update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 3, 8));
    h.stoat
        .update(mouse_event(MouseEventKind::Up(MouseButton::Left), 3, 8));
    assert_eq!(h.fake_clipboard().writes(), vec!["oo\nba"]);
}

fn drag_select_ell_in_hello(h: &mut stoat::test_harness::TestHarness) {
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 3, 8));
    h.stoat
        .update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 5, 8));
    h.stoat
        .update(mouse_event(MouseEventKind::Up(MouseButton::Left), 5, 8));
}

#[test]
fn osc52_emit_fires_in_ssh_without_mux() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.fake_env().set("SSH_CONNECTION", "1.2.3.4 22 5.6.7.8 22");
    let _ = open_run_with_output(&mut h, b"hello\n");
    drag_select_ell_in_hello(&mut h);
    assert_eq!(h.fake_clipboard().writes(), vec!["ell"]);
    assert_eq!(h.fake_clipboard().osc52_emits(), vec!["ell"]);
}

#[test]
fn osc52_emit_skipped_inside_tmux() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.fake_env().set("SSH_CONNECTION", "1.2.3.4 22 5.6.7.8 22");
    h.fake_env().set("TMUX", "/tmp/tmux-1000/default,1234,0");
    let _ = open_run_with_output(&mut h, b"hello\n");
    drag_select_ell_in_hello(&mut h);
    assert_eq!(h.fake_clipboard().writes(), vec!["ell"]);
    assert!(h.fake_clipboard().osc52_emits().is_empty());
}

#[test]
fn osc52_emit_skipped_inside_zellij() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.fake_env().set("SSH_TTY", "/dev/pts/0");
    h.fake_env().set("ZELLIJ", "0");
    let _ = open_run_with_output(&mut h, b"hello\n");
    drag_select_ell_in_hello(&mut h);
    assert_eq!(h.fake_clipboard().writes(), vec!["ell"]);
    assert!(h.fake_clipboard().osc52_emits().is_empty());
}

#[test]
fn osc52_emit_skipped_locally() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_run_with_output(&mut h, b"hello\n");
    drag_select_ell_in_hello(&mut h);
    assert_eq!(h.fake_clipboard().writes(), vec!["ell"]);
    assert!(h.fake_clipboard().osc52_emits().is_empty());
}

fn select_forward(h: &mut stoat::test_harness::TestHarness, start: usize, end: usize) {
    let editor = app::focused_editor_mut(&mut h.stoat).expect("editor");
    let (start, end) = {
        let snapshot = editor.display_map.snapshot();
        let buf = snapshot.buffer_snapshot();
        (
            buf.anchor_at(start, Bias::Right),
            buf.anchor_at(end, Bias::Right),
        )
    };
    editor
        .selections
        .set_single_range(start, end, false, SelectionGoal::None);
}

/// Add a second 1-wide block cursor at `offset` in the focused editor,
/// for building same-line multi-cursor states no keybinding produces.
fn insert_cursor_at(h: &mut stoat::test_harness::TestHarness, offset: usize) {
    let editor = app::focused_editor_mut(&mut h.stoat).expect("editor");
    let snapshot = editor.display_map.snapshot();
    let buf = snapshot.buffer_snapshot();
    let head = buf.anchor_at(offset, Bias::Right);
    editor
        .selections
        .insert_cursor(head, SelectionGoal::None, buf);
}

#[test]
fn driven_input_sequence_types_text_into_the_buffer() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "");

    // The `--inputs` driver injects plain `Event::Key`s into the same
    // channel real keystrokes use, so feed the parsed sequence through
    // `update` directly rather than the double-firing keystroke helper.
    for step in input_parse::parse_input_sequence("ifoo<Esc>").expect("parse") {
        if let InputStep::Key(key) = step {
            h.stoat.update(Event::Key(key));
        }
    }

    assert_eq!(h.buffer_text_at(&path), "foo");
    assert_eq!(h.stoat.focused_mode(), "normal");
}

#[test]
fn shutdown_notify_quits_the_run_loop() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let mut h = stoat::test_harness::TestHarness::default();
        h.stoat.persistence_disabled = true;

        // Pre-firing the notify stores a permit, so the shutdown arm
        // fires on the loop's first poll. This mirrors a `--timeout`
        // timer that elapses before the loop starts.
        let shutdown = h.stoat.shutdown_handle();
        shutdown.notify_one();

        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
        let (render_tx, render_rx) = watch::channel(None);
        // Hold the event sender and render receiver so a closed channel
        // cannot end the loop. Only the shutdown notify can.
        let _keep = (event_tx, render_rx);

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            h.stoat.run(event_rx, render_tx),
        )
        .await;

        assert!(
            matches!(result, Ok(Ok(()))),
            "run must quit after shutdown notify, got {result:?}"
        );
    });
}

/// The binary exits without dropping the editor, and the runtime's shutdown
/// waits for each walk that still runs. So the run loop itself closes every
/// receiver that a background walk stops on.
#[test]
fn a_quit_closes_the_receivers_that_background_walks_stop_on() {
    fn open_finder(stoat: &mut Stoat) {
        action_handlers::dispatch(stoat, &stoat_action::OpenFileFinder);
    }
    fn open_palette(stoat: &mut Stoat) {
        action_handlers::dispatch(stoat, &stoat_action::OpenCommandPalette);
    }
    fn start_code_search(stoat: &mut Stoat) {
        action_handlers::dispatch(stoat, &stoat_action::OpenCodeSearch);
        let root = stoat.active_workspace().git_root.clone();
        stoat.pending_code_search = code_search::spawn_code_search(stoat, root, "fn");
    }
    /// Whether the index channel is closed and whether the finder, the
    /// palette, and a code search scan are held.
    fn held(stoat: &Stoat) -> [bool; 4] {
        [
            stoat.index_update_tx.is_closed(),
            stoat.file_finder.is_some(),
            stoat.command_palette.is_some(),
            stoat.pending_code_search.is_some(),
        ]
    }
    const CLOSED: [bool; 4] = [true, false, false, false];

    assert_eq!(
        [
            around_a_quit(open_finder, held),
            around_a_quit(open_palette, held),
            around_a_quit(start_code_search, held),
        ],
        [
            ([false, true, false, false], CLOSED),
            ([false, false, true, false], CLOSED),
            ([false, false, false, true], CLOSED),
        ],
    );
}

/// Each run-loop turn starts with the trim that the turn before it asked for.
#[test]
fn a_run_loop_turn_takes_a_pending_trim() {
    assert_eq!(
        around_a_quit(|_| alloc_trim::request(), |_| alloc_trim::pending()),
        (true, false),
    );
}

/// What `read` sees after `open` and again after the run loop quits.
fn around_a_quit<T>(open: fn(&mut Stoat), read: fn(&Stoat) -> T) -> (T, T) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let mut h = stoat::test_harness::TestHarness::default();
        h.stoat.persistence_disabled = true;
        open(&mut h.stoat);
        let opened = read(&h.stoat);

        h.stoat.shutdown_handle().notify_one();
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
        let (render_tx, render_rx) = watch::channel(None);
        let _keep = (event_tx, render_rx);
        h.stoat
            .run(event_rx, render_tx)
            .await
            .expect("the run loop quits cleanly");

        (opened, read(&h.stoat))
    })
}

/// A published frame's APC batches are on the channel and released by the
/// time the run loop waits again. The UI thread holds the frame's synchronized
/// update open until the run loop's hold on them is gone.
#[test]
fn a_published_frame_releases_its_batches_within_its_turn() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let mut h = stoat::test_harness::TestHarness::default();
        h.stoat.persistence_disabled = true;
        let (apc_tx, mut apc_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        h.stoat.set_apc_tx(apc_tx);
        h.stoat.stoatty = true;
        let path = h.write_file("a.txt", "alpha\nbravo\n");
        h.open_file(&path);
        h.settle();
        stoat::test_fixture::drain_apc(&mut apc_rx);

        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
        let (render_tx, mut render_rx) = watch::channel(None);
        event_tx.send(Event::Resize(100, 30)).expect("send");

        // Checked inside the branch, while the run loop is alive. A dropped run
        // loop drops its hold, and the frame's batches then count as sent.
        let released = tokio::select! {
            _ = h.stoat.run(event_rx, render_tx) => None,
            released = async {
                render_rx.changed().await.ok()?;
                let batches = render_rx.borrow().as_ref()?.batches.clone();
                Some(batches.sent().now_or_never().is_some())
            } => released,
        };
        let regions: Vec<PoolKind> = stoat::test_fixture::drain_apc(&mut apc_rx)
            .into_iter()
            .filter_map(|cmd| match cmd {
                command::Command::PoolRegion(region) => Some(region.kind),
                _ => None,
            })
            .collect();

        assert_eq!(
            (released, regions),
            (Some(true), vec![PoolKind::Grid]),
            "the frame's batches are released with its pool region on the channel",
        );
    });
}

#[test]
fn ctrl_w_in_insert_mode_deletes_previous_word() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    assert_eq!(h.stoat.focused_mode(), "insert");
    h.type_text("foo bar baz");
    h.type_keys("ctrl-w");
    assert_eq!(h.buffer_text_at(&path), "foo bar ");
    h.type_keys("ctrl-w");
    assert_eq!(h.buffer_text_at(&path), "foo ");
}

#[test]
fn ctrl_w_at_buffer_start_is_noop() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.type_keys("ctrl-w");
    assert_eq!(h.buffer_text_at(&path), "");
}

#[test]
fn alt_backspace_in_insert_mode_deletes_previous_word() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.type_text("alpha beta gamma");
    h.type_keys("alt-backspace");
    assert_eq!(h.buffer_text_at(&path), "alpha beta ");
}

#[test]
fn backspace_in_insert_mode_deletes_previous_char() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.type_text("abc");
    h.type_keys("backspace");
    assert_eq!(h.buffer_text_at(&path), "ab");
    h.type_keys("backspace");
    assert_eq!(h.buffer_text_at(&path), "a");
}

#[test]
fn end_in_insert_mode_lands_past_the_last_character() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc\ndef\n");
    h.type_keys("i");
    h.type_keys("end");
    h.type_text("X");
    assert_eq!(
        h.buffer_text_at(&path),
        "abcX\ndef\n",
        "the caret appends after the last character, not before it",
    );
}

#[test]
fn home_in_insert_mode_lands_at_column_zero() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc\ndef\n");
    h.type_keys("l l i");
    h.type_keys("home");
    h.type_text("X");
    assert_eq!(h.buffer_text_at(&path), "Xabc\ndef\n");
}

#[test]
fn cursor_keys_move_inside_the_palette_input() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_scratch_file(&mut h, "abc\n");
    h.type_keys(":");
    h.type_text("abc");
    h.type_keys("left");
    h.type_text("X");

    assert_eq!(
        h.stoat
            .command_palette
            .as_ref()
            .expect("palette")
            .focused_input()
            .expect("input")
            .text(h.stoat.active_workspace()),
        "abXc"
    );
}

/// Keys typed in one burst reach Enter with no frame between them, so the
/// submit refilters the command list itself.
#[test]
fn enter_in_a_burst_runs_the_command_the_query_selects() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_scratch_file(&mut h, "abc\n");
    let shown = h.stoat.minimap_enabled();
    h.type_keys(":");

    burst(&mut h, "minima", KeyCode::Enter);

    assert_eq!(h.stoat.minimap_override, Some(!shown));
}

/// Tab in a burst completes the command the query selects, not the top row of
/// the list before the query.
#[test]
fn tab_in_a_burst_completes_the_command_the_query_selects() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_scratch_file(&mut h, "abc\n");
    h.type_keys(":");

    burst(&mut h, "minima", KeyCode::Tab);

    assert_eq!(
        h.stoat
            .command_palette
            .as_ref()
            .expect("palette")
            .focused_input()
            .expect("input")
            .text(h.stoat.active_workspace()),
        "minimap"
    );
}

/// Send `text` and then `last` with no frame between the keys, the way a macro
/// replay or a burst of input delivers them.
fn burst(h: &mut stoat::test_harness::TestHarness, text: &str, last: KeyCode) {
    for ch in text.chars() {
        h.stoat.update(Event::Key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::NONE,
        )));
    }
    h.stoat
        .update(Event::Key(KeyEvent::new(last, KeyModifiers::NONE)));
}

/// Measured against the actions themselves rather than against a row this
/// pin works out for itself, since the scroll arithmetic and the scrolloff
/// band are the motion's business and not this binding's. Both legs page
/// from insert mode, because the viewport a page spans is only known once a
/// frame has been drawn and entering insert mode draws one.
#[test]
fn page_keys_in_insert_mode_run_the_page_motions() {
    let rows: String = (0..80).map(|n| format!("line {n}\n")).collect();

    let expected = {
        let mut h = stoat::test_harness::TestHarness::default();
        open_scratch_file(&mut h, &rows);
        h.type_keys("i");
        action_handlers::dispatch(&mut h.stoat, &stoat_action::PageDown);
        let down = h.primary_head_offset();
        action_handlers::dispatch(&mut h.stoat, &stoat_action::PageUp);
        (down, h.primary_head_offset())
    };
    assert_ne!(
        expected.0, 0,
        "a page motion that moves nothing pins nothing"
    );

    let mut h = stoat::test_harness::TestHarness::default();
    open_scratch_file(&mut h, &rows);
    h.type_keys("i");
    h.type_keys("pagedown");
    let down = h.primary_head_offset();
    h.type_keys("pageup");
    assert_eq!((down, h.primary_head_offset()), expected);
}

#[test]
fn typing_open_paren_inserts_the_pair() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.type_text("(");
    assert_eq!(h.buffer_text_at(&path), "()");

    h.type_text("x");
    assert_eq!(
        h.buffer_text_at(&path),
        "(x)",
        "the cursor is left between the halves",
    );
}

#[test]
fn pair_not_inserted_before_a_word_char() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "word");
    h.type_keys("i");
    h.type_text("(");
    assert_eq!(
        h.buffer_text_at(&path),
        "(word",
        "a closer here would trap the word inside the pair",
    );
}

#[test]
fn typing_the_closer_skips_over_it() {
    // The closer is seeded rather than typed, so the pin fails against a
    // plain insert instead of reading the same either way.
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "()");
    h.type_keys("l i");
    h.type_text(")");
    assert_eq!(
        h.buffer_text_at(&path),
        "()",
        "the typed closer is the one already there"
    );

    h.type_text("x");
    assert_eq!(h.buffer_text_at(&path), "()x", "and the cursor is past it");
}

/// A closing quote typed against the one its opening quote paired steps past
/// it, so what follows lands after the string. `a` leaves a forward cursor,
/// whose insertion point at the end of the text is its cell's start.
#[test]
fn a_typed_closing_quote_steps_past_the_paired_one() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "");
    h.type_keys("a");
    h.type_text("\"w\" x");

    assert_eq!(h.buffer_text_at(&path), "\"w\" x");
}

/// A string typed in a `.kit` file reads as typed. The quote after the `f` of an
/// f-string is given a closer that the last quote steps past, and what stands in
/// a string is given none.
#[test]
fn a_string_typed_in_a_kit_file_reads_as_typed() {
    let derive = concat!(
        r#"derive {label = f"{id}: {name}, qty {qty ?? "none"}", "#,
        r#"owner = f" {name}'s \"{id}\" ({{{qty}}} \"", open = "(", raw = `a\`}"#,
    );
    let mut h = stoat::test_harness::TestHarness::default();
    let path = h.write_file("q.kit", "");
    h.open_file(&path);
    h.type_keys("i");
    h.type_text(derive);

    assert_eq!(h.buffer_text_at(&path), derive);
}

/// Stepping over a closer moves a one-cell cursor rather than growing its
/// selection over the closer, whether `a` left the cursor forward or `i` left
/// it reversed.
#[test]
fn stepping_over_a_closer_moves_the_cursor_cell() {
    let typed = |keys: &str| {
        let mut h = stoat::test_harness::TestHarness::default();
        let path = open_scratch_file(&mut h, "");
        h.type_keys(keys);
        h.type_text("\"()");
        (h.buffer_text_at(&path), h.selection_spans())
    };

    assert_eq!(
        [typed("a"), typed("i")],
        [
            ("\"()\"".to_string(), vec![(3, 4, false)]),
            ("\"()\"".to_string(), vec![(3, 4, true)]),
        ],
    );
}

/// A selection wider than one cell keeps its tail when a closer is stepped
/// over, as it does while typing extends it.
#[test]
fn stepping_over_a_closer_keeps_a_wider_selection_s_tail() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "()\n");
    h.type_keys("a");
    h.type_text(")");

    assert_eq!(
        (h.buffer_text_at(&path), h.selection_spans()),
        ("()\n".to_string(), vec![(0, 3, false)]),
    );
}

#[test]
fn quote_pair_requires_non_word_on_both_sides() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.type_text("don't");
    assert_eq!(
        h.buffer_text_at(&path),
        "don't",
        "an apostrophe after a letter closes nothing",
    );

    h.type_text(" 'a");
    assert_eq!(
        h.buffer_text_at(&path),
        "don't 'a'",
        "after a space it pairs, and the letter lands inside",
    );
}

#[test]
fn backspace_between_a_pair_deletes_both() {
    // Seeded rather than typed, since typing one bracket and removing it
    // reads the same whether or not the closer was ever written.
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "a()b");
    h.type_keys("l l i");
    h.type_keys("backspace");
    assert_eq!(
        h.buffer_text_at(&path),
        "ab",
        "the closer leaves with the opener"
    );
}

#[test]
fn multi_cursor_pairs_land_per_cursor() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "\n\n");
    h.type_keys("C");
    h.type_keys("i");
    h.type_text("(");
    assert_eq!(h.buffer_text_at(&path), "()\n()\n");
    assert_eq!(
        h.head_offsets(),
        vec![1, 4],
        "each cursor sits inside the pair it wrote",
    );
}

#[test]
fn a_closing_colon_swaps_its_shortcode_for_the_emoji() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.type_text("hi :smile:");

    assert_eq!(h.buffer_text_at(&path), "hi \u{1f604}");
    assert_eq!(
        h.head_offsets(),
        vec!["hi \u{1f604}".len()],
        "the cursor sits after the glyph it typed",
    );
}

#[test]
fn a_colon_with_no_shortcode_to_close_is_typed_as_written() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.type_text("use std::mem");
    assert_eq!(
        h.buffer_text_at(&path),
        "use std::mem",
        "a path is untouched"
    );

    h.type_text(" x:y: :notaname:");
    assert_eq!(
        h.buffer_text_at(&path),
        "use std::mem x:y: :notaname:",
        "a colon after a letter and an unknown name both type as written",
    );
}

#[test]
fn a_multi_codepoint_emoji_lands_whole_with_the_cursor_past_it() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.type_text(":+1:");

    let text = h.buffer_text_at(&path);
    assert_eq!(text, "\u{1f44d}");
    assert_eq!(h.head_offsets(), vec![text.len()]);
}

#[test]
fn a_swap_and_a_plain_colon_land_together_across_cursors() {
    // The first cursor closes a shortcode and the second does not, so one
    // batch has to carry both an emoji and a literal colon.
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, ":smile\nstd\n");
    h.type_keys("i");
    select_forward(&mut h, 6, 6);
    insert_cursor_at(&mut h, 10);
    h.type_text(":");

    assert_eq!(h.buffer_text_at(&path), "\u{1f604}\nstd:\n");
}

#[test]
fn emoji_expansion_off_types_every_colon_as_written() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.settings.editor_emoji_expansion = Some(false);
    let path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.type_text(":smile:");

    assert_eq!(h.buffer_text_at(&path), ":smile:");
}

#[test]
fn auto_pairs_off_types_every_character_as_written() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.settings.editor_auto_pairs = Some(false);
    let path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.type_text("(");
    assert_eq!(h.buffer_text_at(&path), "(");

    h.type_keys("backspace");
    h.type_text("'");
    assert_eq!(h.buffer_text_at(&path), "'", "quotes are left alone too");
}

#[test]
fn backspace_at_buffer_start_in_insert_mode_is_noop() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.type_keys("backspace");
    assert_eq!(h.buffer_text_at(&path), "");
}

#[test]
fn delete_in_insert_mode_deletes_next_char() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abcdef");
    h.type_keys("l l i");
    h.type_keys("delete");
    assert_eq!(h.buffer_text_at(&path), "abdef");
    h.type_keys("delete");
    assert_eq!(h.buffer_text_at(&path), "abef");
}

/// A father-mother-daughter ZWJ sequence. Three 4-byte emoji joined by two
/// 3-byte zero-width joiners, so 18 bytes rendering as one cell.
const FAMILY: &str = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";

#[test]
fn backspace_in_insert_mode_removes_a_whole_cluster() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.type_text("xe\u{301}");
    h.type_keys("backspace");
    assert_eq!(
        h.buffer_text_at(&path),
        "x",
        "the combining acute leaves with the e it sits on",
    );
}

#[test]
fn delete_in_insert_mode_removes_a_whole_cluster() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, &format!("a{FAMILY}b"));
    h.type_keys("l i");
    h.type_keys("delete");
    assert_eq!(
        h.buffer_text_at(&path),
        "ab",
        "the whole joined sequence goes, not its first emoji",
    );
}

#[test]
fn a_word_motion_selects_whole_clusters() {
    // A combining mark is its own codepoint and categorizes apart from the
    // letter it sits on, so the motion stops between them. What the
    // selection covers has to be whole characters even when the motion that
    // proposed it did not think so, or deleting the word leaves the mark
    // behind on whatever follows it.
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "cafe\u{301} bar");
    h.type_keys("w d");
    assert_eq!(
        h.buffer_text_at(&path),
        " bar",
        "the accent leaves with the e it sits on",
    );
}

#[test]
fn goto_line_end_lands_on_a_whole_final_character() {
    // The step back off the line end has to be by character, and the
    // selection it lands has to cover a whole one. Both mechanisms are
    // needed for this gesture, and it fails if either regresses.
    for (source, remaining) in [
        ("ab cafe\u{301}", "ab caf"),
        (&format!("ab x{FAMILY}"), "ab x"),
    ] {
        let mut h = stoat::test_harness::TestHarness::default();
        let path = open_scratch_file(&mut h, source);
        h.type_keys("g l d");
        assert_eq!(
            h.buffer_text_at(&path),
            remaining,
            "the whole last character goes, from {source:?}",
        );
    }
}

#[test]
fn replace_gives_one_character_per_character() {
    // The count is per character, not per codepoint it is written with. A
    // decomposed letter is two codepoints and a joined emoji is five, and
    // each is one character on the screen and under the cursor.
    for source in ["e\u{301}b", &format!("{FAMILY}b")] {
        let mut h = stoat::test_harness::TestHarness::default();
        let path = open_scratch_file(&mut h, source);
        h.type_keys("r x");
        assert_eq!(
            h.buffer_text_at(&path),
            "xb",
            "one x for the character replaced, from {source:?}",
        );
    }
}

#[test]
fn replace_gives_one_character_for_each_one_selected() {
    // Three accented letters written with six codepoints, so what is being
    // asserted is the count rather than the single-character case. The
    // line selection takes the newline too, and that is a character like
    // any other here, so it is replaced rather than kept.
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "e\u{301}a\u{302}i\u{303}\n");
    h.type_keys("x r z");
    assert_eq!(h.buffer_text_at(&path), "zzzz", "one z per character");
}

/// The block cursor sits on a cluster start at every step of an `l`/`h`
/// walk, never on a byte inside the joined sequence.
#[test]
fn horizontal_motion_never_lands_inside_a_cluster() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_scratch_file(&mut h, &format!("a{FAMILY}b"));

    assert_eq!(h.head_offsets(), vec![0], "starts on the a");
    h.type_keys("l");
    assert_eq!(
        h.head_offsets(),
        vec![1],
        "l lands on the family's first byte"
    );
    h.type_keys("l");
    assert_eq!(h.head_offsets(), vec![19], "l clears all 18 bytes of it");
    h.type_keys("h");
    assert_eq!(h.head_offsets(), vec![1], "h returns over it whole");
    h.type_keys("h");
    assert_eq!(h.head_offsets(), vec![0]);
}

/// The step back off `a` measures a grapheme, not a byte.
///
/// The delete builds the fixture. It clears the line's tail and leaves a
/// zero-width cursor at the rope end, which is the one place `a` has nothing
/// to reach over. Its selection stays empty through the insert, so leaving
/// insert steps the whole cell back rather than shrinking a range. A step
/// measured in bytes lands inside the typed sequence.
#[test]
fn esc_from_append_steps_back_onto_a_cluster_start() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_scratch_file(&mut h, "abc");
    h.type_keys("l v l d");
    h.type_keys("a");
    h.type_text(FAMILY);
    h.type_keys("escape");
    assert_eq!(
        h.selection_spans(),
        vec![(1, 19, false)],
        "the cursor lands on the sequence's first byte, not inside it",
    );
}

#[test]
fn delete_at_buffer_end_in_insert_mode_is_noop() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc");
    h.type_keys("A");
    assert_eq!(h.stoat.focused_mode(), "insert");
    h.type_keys("delete");
    assert_eq!(h.buffer_text_at(&path), "abc");
}

#[test]
fn backspace_applies_at_every_cursor() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "xa\nxb\n");
    h.type_keys("l");
    h.type_keys("C");
    h.type_keys("i");
    h.type_keys("backspace");
    assert_eq!(h.buffer_text_at(&path), "a\nb\n");
    assert_eq!(h.head_offsets(), vec![0, 2]);
    // The sorted heads above are the same set however the cursors are
    // permuted, so only a named cursor shows each landed at its own delete.
    assert_eq!(h.primary_head_offset(), 2, "cursor added below");
}

#[test]
fn delete_applies_at_every_cursor() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "ax\nbx\n");
    h.type_keys("C");
    h.type_keys("i");
    h.type_keys("delete");
    assert_eq!(h.buffer_text_at(&path), "x\nx\n");
    assert_eq!(h.head_offsets(), vec![0, 2]);
}

#[test]
fn alt_backspace_applies_at_every_cursor() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "foo\nbar\n");
    h.type_keys("l l");
    h.type_keys("C");
    h.type_keys("a");
    h.type_keys("alt-backspace");
    assert_eq!(h.buffer_text_at(&path), "\n\n");
    assert_eq!(h.head_offsets(), vec![0, 1]);
}

#[test]
fn alt_backspace_merges_overlapping_word_deletes() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "hello\n");
    h.type_keys("l l");
    insert_cursor_at(&mut h, 4);
    h.type_keys("i");
    h.type_keys("alt-backspace");
    assert_eq!(h.buffer_text_at(&path), "o\n");
    assert_eq!(h.head_offsets(), vec![0]);
}

/// A word deletion never cuts a grapheme cluster in half.
///
/// Word motions stop mid-cluster on purpose, deferring the snap to wherever
/// their answer is written. Writing a selection snaps, and splicing the rope
/// does not, so a deletion driven straight off a motion has to snap for
/// itself or it orphans a combining mark onto whatever text survives.
#[test]
fn a_word_delete_forward_keeps_a_combining_mark_with_its_base() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "cafe\u{301} bar");
    h.type_keys("i");
    h.type_keys("alt-d");
    assert_eq!(
        h.buffer_text_at(&path),
        " bar",
        "the acute goes with the e it sits on, not onto the space",
    );
}

/// The backward sibling, where the motion's endpoint lands inside a cluster
/// rather than after one.
///
/// `prev_word_start` stops between the `e` and its acute, so the snap grows
/// the deletion out to the cluster's start and takes both. Leaving the base
/// behind without its mark, which is what an unsnapped splice does, would
/// silently rewrite the surviving character.
#[test]
fn a_word_delete_backward_keeps_a_combining_mark_with_its_base() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "cafe\u{301}");
    h.type_keys("A");
    h.type_keys("alt-backspace");
    assert_eq!(
        h.buffer_text_at(&path),
        "caf",
        "the accented e goes whole rather than leaving a bare e behind",
    );
}

#[test]
fn ctrl_u_kills_to_first_non_whitespace_then_line_start() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "  foo bar");
    h.type_keys("A");
    h.type_keys("ctrl-u");
    assert_eq!(
        h.buffer_text_at(&path),
        "  ",
        "first kill preserves the indent"
    );
    h.type_keys("ctrl-u");
    assert_eq!(
        h.buffer_text_at(&path),
        "",
        "second kill removes the indent"
    );
}

#[test]
fn ctrl_u_inside_indent_kills_to_line_start() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "  foo");
    h.type_keys("l i");
    h.type_keys("ctrl-u");
    assert_eq!(h.buffer_text_at(&path), " foo");
}

#[test]
fn ctrl_u_at_line_start_joins_previous_line() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "ab\ncd");
    h.type_keys("j i");
    h.type_keys("ctrl-u");
    assert_eq!(h.buffer_text_at(&path), "abcd");
}

#[test]
fn ctrl_u_at_buffer_start_is_noop() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc");
    h.type_keys("i");
    h.type_keys("ctrl-u");
    assert_eq!(h.buffer_text_at(&path), "abc");
}

#[test]
fn ctrl_k_kills_to_line_end() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "ab cd\nxy");
    h.type_keys("l l i");
    h.type_keys("ctrl-k");
    assert_eq!(h.buffer_text_at(&path), "ab\nxy");
}

#[test]
fn ctrl_k_at_line_end_deletes_line_separator() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "ab\ncd");
    h.type_keys("A");
    h.type_keys("ctrl-k");
    assert_eq!(h.buffer_text_at(&path), "abcd");
}

#[test]
fn ctrl_k_at_buffer_end_is_noop() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc");
    h.type_keys("A");
    h.type_keys("ctrl-k");
    assert_eq!(h.buffer_text_at(&path), "abc");
}

#[test]
fn ctrl_k_applies_at_every_cursor() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "ax\nbx\n");
    h.type_keys("C");
    h.type_keys("i");
    h.type_keys("ctrl-k");
    assert_eq!(h.buffer_text_at(&path), "\n\n");
    assert_eq!(h.head_offsets(), vec![0, 1]);
}

#[test]
fn alt_d_deletes_next_word() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "foo bar");
    h.type_keys("i");
    h.type_keys("alt-d");
    assert_eq!(h.buffer_text_at(&path), " bar");
    h.type_keys("alt-d");
    assert_eq!(h.buffer_text_at(&path), "");
}

#[test]
fn alt_d_at_buffer_end_is_noop() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc");
    h.type_keys("A");
    h.type_keys("alt-d");
    assert_eq!(h.buffer_text_at(&path), "abc");
}

/// Alt-Delete is the forward alias of Alt-Backspace, so it takes the whole
/// word rather than the one character a bare Delete takes.
#[test]
fn alt_delete_deletes_word_forward() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "foo bar");
    h.type_keys("i");
    h.type_keys("alt-delete");
    assert_eq!(h.buffer_text_at(&path), " bar");
}

#[test]
fn bare_delete_still_deletes_one_char() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "foo bar");
    h.type_keys("i");
    h.type_keys("delete");
    assert_eq!(h.buffer_text_at(&path), "oo bar");
}

#[test]
fn ctrl_h_deletes_previous_char() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc");
    h.type_keys("A");
    h.type_keys("ctrl-h");
    assert_eq!(h.buffer_text_at(&path), "ab");
}

#[test]
fn ctrl_d_deletes_next_char() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abcdef");
    h.type_keys("l l i");
    h.type_keys("ctrl-d");
    assert_eq!(h.buffer_text_at(&path), "abdef");
}

#[test]
fn ctrl_j_inserts_newline_with_continued_indent() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "  ab");
    h.type_keys("A");
    h.type_keys("ctrl-j");
    assert_eq!(h.buffer_text_at(&path), "  ab\n  ");
}

#[test]
fn insert_session_undoes_and_redoes_as_one_step() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.type_text("hello");
    h.type_keys("esc");
    assert_eq!(h.buffer_text_at(&path), "hello");
    h.type_keys("u");
    assert_eq!(
        h.buffer_text_at(&path),
        "",
        "one undo clears the whole insert session"
    );
    h.type_keys("U");
    assert_eq!(
        h.buffer_text_at(&path),
        "hello",
        "one redo restores the whole session"
    );
}

/// A change and the text typed into it are one revision, so one undo takes
/// back both.
///
/// The two arrive as one chord, `[ChangeSelection(), SetMode(insert)]`, and
/// the user made one change. Sealing between the halves leaves the delete
/// standing after an undo, which is a state they never asked for.
#[test]
fn change_selection_and_typing_undo_as_one_step() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "foo bar\n");
    h.type_keys("w");
    let before = h.selection_spans();

    h.type_keys("c");
    h.type_text("X");
    h.type_keys("esc");
    assert_eq!(h.buffer_text_at(&path), "Xbar\n");

    h.type_keys("u");
    assert_eq!(
        h.buffer_text_at(&path),
        "foo bar\n",
        "one undo takes back the change and the typing together",
    );
    assert_eq!(
        h.selection_spans(),
        before,
        "and restores the selection the change was made from",
    );

    h.type_keys("U");
    assert_eq!(h.buffer_text_at(&path), "Xbar\n", "one redo puts both back");
}

/// A server edit inside an insert session is its own step, and the typing
/// after it stays one.
///
/// A format-on-save or a completion's extra edits land mid-session. Sealing
/// the session for them and leaving it sealed drops the session on the
/// floor, so every later keystroke becomes a revision of its own and undo
/// deletes one character at a time for the rest of the session.
#[test]
fn a_server_edit_mid_session_leaves_the_typing_after_it_one_step() {
    use lsp_types::{Position, Range as LspRange, TextEdit};
    use stoat::host::OffsetEncoding;

    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "foo\n");

    h.type_keys("i");
    h.type_text("A");

    stoat::lsp::edit_apply::apply_text_edits_to_buffer(
        &mut h.stoat,
        &path,
        vec![TextEdit {
            range: LspRange::new(Position::new(0, 0), Position::new(0, 0)),
            new_text: "S".to_string(),
        }],
        OffsetEncoding::Utf16,
    )
    .expect("the server edit applies");

    h.type_text("BC");
    h.type_keys("esc");
    assert_eq!(h.buffer_text_at(&path), "SABCfoo\n");

    h.type_keys("u");
    assert_eq!(
        h.buffer_text_at(&path),
        "SAfoo\n",
        "one undo takes back every key typed after the server edit",
    );

    h.type_keys("u");
    assert_eq!(
        h.buffer_text_at(&path),
        "Afoo\n",
        "and the next takes back the server's edit on its own",
    );
}

/// Opening a line and typing into it are likewise one revision.
#[test]
fn open_below_and_typing_undo_as_one_step() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "foo\n");
    h.type_keys("o");
    h.type_text("bar");
    h.type_keys("esc");
    assert_eq!(h.buffer_text_at(&path), "foo\nbar\n");

    h.type_keys("u");
    assert_eq!(
        h.buffer_text_at(&path),
        "foo\n",
        "the opened line goes with the text typed into it",
    );

    h.type_keys("U");
    assert_eq!(h.buffer_text_at(&path), "foo\nbar\n");
}

#[test]
fn a_mid_session_motion_keeps_the_insert_session_one_undo_step() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.type_text("abc");
    h.type_keys("left");
    h.type_text("x");
    h.type_keys("esc");
    assert_eq!(h.buffer_text_at(&path), "abxc");
    h.type_keys("u");
    assert_eq!(
        h.buffer_text_at(&path),
        "",
        "one undo reverts the whole session despite the mid-session motion"
    );
    h.type_keys("U");
    assert_eq!(
        h.buffer_text_at(&path),
        "abxc",
        "one redo restores the whole session"
    );
}

#[test]
fn a_mid_session_dispatched_action_joins_the_insert_session() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.type_text("a");
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SmartTab);
    h.type_text("b");
    h.type_keys("esc");
    h.type_keys("u");
    assert_eq!(
        h.buffer_text_at(&path),
        "",
        "a mid-session dispatched action leaves the session's single undo step intact"
    );
}

#[test]
fn delete_undoes_both_cursors_and_restores_selections() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "ab\nab\n");
    h.type_keys("l");
    h.type_keys("C");
    let before = h.head_offsets();
    h.type_keys("d");
    assert_eq!(h.buffer_text_at(&path), "a\na\n");
    h.type_keys("u");
    assert_eq!(
        h.buffer_text_at(&path),
        "ab\nab\n",
        "one undo restores both cursors' deletions"
    );
    assert_eq!(h.head_offsets(), before, "undo restores both selections");
}

/// One undo reverts a whole multi-cursor insert session, and redo restores it.
///
/// The delete sibling above pins that side. An insert session is grouped
/// differently. Its group opens on entering insert mode and seals on leaving
/// it, rather than being wrapped around one action, so the two paths can fail
/// independently.
#[test]
fn an_insert_session_undoes_and_redoes_at_every_cursor() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "ab\nab\n");
    h.type_keys("l");
    h.type_keys("C");
    let before = h.head_offsets();

    h.type_keys("i");
    h.type_text("XY");
    h.type_keys("esc");
    assert_eq!(h.buffer_text_at(&path), "aXYb\naXYb\n");

    h.type_keys("u");
    assert_eq!(
        h.buffer_text_at(&path),
        "ab\nab\n",
        "one undo reverts the session at both cursors",
    );
    assert_eq!(h.head_offsets(), before, "and restores both selections");

    h.type_keys("shift-U");
    assert_eq!(
        h.buffer_text_at(&path),
        "aXYb\naXYb\n",
        "one redo reapplies the session at both cursors",
    );
}

#[test]
fn ctrl_s_splits_the_insert_session_into_two_undo_steps() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.type_text("hello");
    h.type_keys("ctrl-s");
    h.type_text("world");
    h.type_keys("esc");
    assert_eq!(h.buffer_text_at(&path), "helloworld");
    h.type_keys("u");
    assert_eq!(
        h.buffer_text_at(&path),
        "hello",
        "the first undo reverts only the post-checkpoint edits"
    );
    h.type_keys("u");
    assert_eq!(
        h.buffer_text_at(&path),
        "",
        "the second undo reverts the pre-checkpoint edits"
    );
}

/// A checkpoint taken in normal mode does not swallow later edits.
///
/// The checkpoint exists to split an insert session in two. The palette reaches
/// it outside one too, where there is nothing to split and it is a plain
/// checkpoint. It runs without the action-group wrapper. If it opened a group
/// in normal mode, nothing closes that group, and every later edit joins it,
/// across an undo too. Those edits are then reachable only as part of a step
/// they do not belong to.
#[test]
fn a_normal_mode_checkpoint_leaves_later_edits_undoable() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abcdef\n");

    action_handlers::dispatch(&mut h.stoat, &stoat_action::CommitUndoCheckpoint);
    h.type_keys("d");
    assert_eq!(
        h.buffer_text_at(&path),
        "bcdef\n",
        "d deletes one character"
    );
    h.type_keys("u");
    assert_eq!(h.buffer_text_at(&path), "abcdef\n", "and undoes");

    // A second edit, since x is ExtendLineBelow here and would not make one.
    h.type_keys("d");
    assert_eq!(
        h.buffer_text_at(&path),
        "bcdef\n",
        "the post-undo edit lands"
    );

    h.type_keys("u");
    assert_eq!(
        h.buffer_text_at(&path),
        "abcdef\n",
        "the edit made after the undo undoes on its own",
    );
}

/// Edits after a normal-mode checkpoint stay separate undo steps.
///
/// The action-group wrapper leaves an already-open group alone so a
/// mid-session action joins the insert step it sits in. A group the checkpoint
/// opened in normal mode has no session to belong to and nothing to seal it,
/// so every later action would keep joining it and the whole run would
/// collapse into one step.
#[test]
fn edits_after_a_normal_mode_checkpoint_undo_separately() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abcdef\n");

    action_handlers::dispatch(&mut h.stoat, &stoat_action::CommitUndoCheckpoint);
    h.type_keys("d");
    h.type_keys("d");
    assert_eq!(h.buffer_text_at(&path), "cdef\n", "two characters deleted");

    h.type_keys("u");
    assert_eq!(
        h.buffer_text_at(&path),
        "bcdef\n",
        "one undo reverts only the second delete",
    );
}

#[test]
fn insert_types_at_every_cursor() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "aa\nbb\n");
    h.type_keys("C");
    h.type_keys("i");
    h.type_text("XY");
    assert_eq!(h.buffer_text_at(&path), "XYaa\nXYbb\n");
    assert_eq!(h.head_offsets(), vec![2, 7]);
}

/// Two cursors on one line each land after their own inserted text.
///
/// The landing arithmetic and the batch's descending order are exercised by
/// the one-cursor-per-line tests too, since both work in offsets and a later
/// cursor carries the earlier insertions wherever it sits. What is untested
/// is the shape itself. Nothing else drives two cursors into a single line, so
/// a change that started treating rows separately would go unnoticed.
#[test]
fn same_line_cursors_each_land_after_their_own_insert() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc");
    h.type_keys("l");
    insert_cursor_at(&mut h, 2);
    h.type_keys("i");
    h.type_text("X");
    assert_eq!(h.buffer_text_at(&path), "aXbXc");
    assert_eq!(
        h.head_offsets(),
        vec![2, 4],
        "the later cursor carries the earlier insertion as well as its own",
    );
}

/// The insert paths reverse this list into `edit_batch`, which takes its
/// ranges sorted descending by start. Reversing gives descending only
/// because this answers ascending, and cursors are added in whatever order
/// the reader made them, so the sort is doing real work.
///
/// `edit_batch` checks the order with a `debug_assert`, so a release build
/// has nothing but this holding it.
#[test]
fn cursor_offsets_come_back_in_ascending_order() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_scratch_file(&mut h, "abcdefgh");

    for offset in [6, 2, 4] {
        insert_cursor_at(&mut h, offset);
    }

    let (editor_id, _) = h.stoat.focused_editor_ids().expect("editor");
    let cursors = h.stoat.editor_cursor_offsets(editor_id);
    let offsets: Vec<usize> = cursors.iter().map(|(_, offset)| *offset).collect();

    assert_eq!(
        offsets,
        vec![0, 2, 4, 6],
        "the cursors come back in offset order, not the order they were made",
    );
}

/// Adjacent cursors backspacing collapse onto one deletion.
///
/// Their delete ranges touch end to start, which no other end-to-end test
/// produces. `merge_overlapping_spans` leaves them alone, since touching is not
/// overlapping, and `edit_batch` takes them as two ranges. Both cursors then
/// land on the same offset and reduce to one.
#[test]
fn adjacent_cursors_backspacing_merge_into_one() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abcd");
    h.type_keys("l");
    insert_cursor_at(&mut h, 2);
    h.type_keys("i");
    h.type_keys("backspace");
    assert_eq!(h.buffer_text_at(&path), "cd", "both leading characters go");
    assert_eq!(
        h.head_offsets(),
        vec![0],
        "the two cursors land on the same offset and dedupe",
    );
}

#[test]
fn insert_single_cursor_advances_past_text() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc");
    h.type_keys("i");
    h.type_text("X");
    assert_eq!(h.buffer_text_at(&path), "Xabc");
    assert_eq!(h.head_offsets(), vec![1]);
}

#[test]
fn insert_with_forward_selection_types_at_block_cursor() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abcdef");
    select_forward(&mut h, 0, 3);
    h.stoat.transition_mode("insert".to_string());
    h.type_text("X");
    assert_eq!(h.buffer_text_at(&path), "abXcdef");
    assert_eq!(h.selection_spans(), vec![(0, 4, false)]);
}

#[test]
fn backspace_with_forward_selection_acts_at_block_cursor() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abcdef");
    select_forward(&mut h, 0, 3);
    h.stoat.transition_mode("insert".to_string());
    h.type_keys("backspace");
    assert_eq!(h.buffer_text_at(&path), "acdef");
    assert_eq!(h.selection_spans(), vec![(0, 2, false)]);
}

#[test]
fn backspace_after_i_keeps_the_selection_past_the_cursor() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "foo bar\n");
    h.type_keys("w w i backspace");
    assert_eq!(
        (h.buffer_text_at(&path), h.selection_spans()),
        ("foobar\n".to_string(), vec![(3, 6, true)]),
        "the whole selection shifts back over the deleted space",
    );
}

#[test]
fn delete_after_i_shrinks_the_selection_from_its_start() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "foo bar\n");
    h.type_keys("w w i ctrl-d");
    assert_eq!(
        (h.buffer_text_at(&path), h.selection_spans()),
        ("foo ar\n".to_string(), vec![(4, 6, true)]),
        "the deleted char leaves the selection one char shorter",
    );
}

#[test]
fn kill_to_line_end_after_i_leaves_a_block_cursor() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "foo bar\n");
    h.type_keys("w w i ctrl-k");
    assert_eq!(
        (h.buffer_text_at(&path), h.selection_spans()),
        ("foo \n".to_string(), vec![(4, 5, false)]),
        "a selection the kill took whole lands as a cursor on the next cell",
    );
}

/// The text and the selections that `keys` leave in a scratch file of `text`.
fn typed_over(text: &str, keys: &str) -> (String, Vec<(usize, usize, bool)>) {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, text);
    h.type_keys(keys);
    (h.buffer_text_at(&path), h.selection_spans())
}

/// A delete that takes the cursor's own cell leaves the cursor behind the text ahead of it in
/// its selection, so the next character lands there. Where the delete takes all the text after
/// the cursor, a line end is left for the cursor to stand on.
#[test]
fn a_delete_after_a_keeps_the_cursor_behind_the_text_ahead_of_it() {
    let typed = [
        ("abc def\n", "a x delete y"),
        ("abc def\n", "a x ctrl-d y"),
        ("abc def\n", "a x alt-d y"),
        ("abc def\n", "a x ctrl-k y"),
        ("abc def\n", "e a ( backspace y"),
        ("ab\n", "l a x delete y"),
        ("ab", "a ctrl-k y"),
        ("ab\n", "a delete delete delete y"),
    ]
    .map(|(text, keys)| typed_over(text, keys));

    let landed =
        |text: &str, start: usize, end: usize| (text.to_string(), vec![(start, end, false)]);
    assert_eq!(
        typed,
        [
            landed("axyc def\n", 0, 4),
            landed("axyc def\n", 0, 4),
            landed("axy def\n", 0, 4),
            landed("axy\n", 0, 4),
            landed("abcy def\n", 0, 5),
            landed("abxy\n", 1, 5),
            landed("ay\n", 0, 3),
            landed("ay\n", 0, 3),
        ]
    );
}

/// A cursor with no text left ahead of it in its selection stands past the last character once
/// a delete has taken everything after it. The selection after `A` is the cursor's cell alone,
/// and Backspace inside a pair takes the opening half along.
#[test]
fn a_delete_with_no_text_ahead_leaves_no_line_end() {
    let typed = [("ab\n", "A delete y"), ("()", "a backspace y")]
        .map(|(text, keys)| typed_over(text, keys));

    assert_eq!(
        typed,
        [
            ("aby".to_string(), vec![(3, 3, false)]),
            ("y".to_string(), vec![(1, 1, false)]),
        ]
    );
}

/// Deletes at several cursors leave each selection the text ahead of its cursor, so Escape gives
/// back the words that `a` reached out of. Selections that only the deleted text kept apart
/// merge into one.
///
/// The last case takes the final line ends with two deletes that touch, one at each cursor.
/// Only the cursor of the first has text ahead of it.
#[test]
fn deletes_after_a_at_several_cursors_keep_the_text_ahead_of_each() {
    let typed = [
        (
            "abcdef\nabcef\nabcf\nabc\n",
            "% s a b c enter a delete escape",
        ),
        ("abc\ndef", "C a ctrl-k y"),
        ("abc abc\n", "x s a b c enter a delete y"),
        ("ab\n\n", "C v A delete y"),
    ]
    .map(|(text, keys)| typed_over(text, keys));

    let landed = |text: &str, spans: &[(usize, usize)]| {
        let spans = spans.iter().map(|&(start, end)| (start, end, false));
        (text.to_string(), spans.collect::<Vec<_>>())
    };
    assert_eq!(
        typed,
        [
            landed(
                "abcef\nabcf\nabc\nabc\n",
                &[(0, 3), (6, 9), (11, 14), (15, 18)]
            ),
            landed("ay\ndy\n", &[(0, 3), (3, 6)]),
            landed("abcabcy\n", &[(0, 8)]),
            landed("aby\n", &[(0, 4)]),
        ]
    );
}

#[test]
fn enter_in_insert_mode_inserts_newline_in_file_buffer() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.type_text("abc");
    h.type_keys("enter");
    h.type_text("xyz");
    assert_eq!(h.buffer_text_at(&path), "abc\nxyz");
}

#[test]
fn enter_after_trailing_spaces_trims_them() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.type_text("foo   ");
    h.type_keys("enter");
    assert_eq!(
        h.buffer_text_at(&path),
        "foo\n",
        "the line the break leaves behind keeps no trailing whitespace",
    );
}

#[test]
fn enter_inside_leading_indent_pushes_the_line_down() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "    foo\n");
    h.type_keys("l l i");
    h.type_keys("enter");
    assert_eq!(
        h.buffer_text_at(&path),
        "\n    foo\n",
        "the whole line moves down with its indent rather than splitting",
    );

    h.type_text("X");
    assert_eq!(
        h.buffer_text_at(&path),
        "\n  X  foo\n",
        "the cursor keeps its column on the line it followed down",
    );
}

#[test]
fn append_advances_one_char_then_inserts() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc\n");
    h.type_keys("a");
    assert_eq!(h.stoat.focused_mode(), "insert");
    h.type_text("X");
    assert_eq!(h.buffer_text_at(&path), "aXbc\n");
}

#[test]
fn shift_i_jumps_to_first_nonwhitespace_then_inserts() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "    code\n");
    h.type_keys("l");
    h.type_keys("I");
    assert_eq!(h.stoat.focused_mode(), "insert");
    h.type_text("X");
    assert_eq!(h.buffer_text_at(&path), "    Xcode\n");
}

#[test]
fn shift_a_jumps_to_line_end_then_inserts() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc\nxyz\n");
    h.type_keys("A");
    assert_eq!(h.stoat.focused_mode(), "insert");
    h.type_text("Z");
    assert_eq!(h.buffer_text_at(&path), "abcZ\nxyz\n");
}

/// `A` from select mode keeps the anchor and grows the selection to the line
/// end, as Helix's `insert_with_indent` does when select mode ran it.
#[test]
fn shift_a_from_select_mode_keeps_the_anchor() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abcdef\n");
    h.type_keys("v l A");
    let mode = h.stoat.focused_mode().to_string();
    assert_eq!(
        (
            mode.as_str(),
            h.cursor_display_positions(),
            h.selection_spans()
        ),
        ("insert", vec![(0, 6)], vec![(0, 7, false)]),
    );

    h.type_text("Z");
    assert_eq!(h.buffer_text_at(&path), "abcdefZ\n");
}

/// `I` from select mode keeps the anchor too. A head that crosses it flips the
/// anchor one cell, so the cell the anchor held stays covered.
#[test]
fn shift_i_from_select_mode_keeps_the_anchor() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "    code\n");
    h.type_keys("l l l l l l v l");
    assert_eq!(h.selection_spans(), vec![(6, 8, false)], "test setup: de");

    h.type_keys("I");
    let mode = h.stoat.focused_mode().to_string();
    assert_eq!(
        (
            mode.as_str(),
            h.cursor_display_positions(),
            h.selection_spans()
        ),
        ("insert", vec![(0, 4)], vec![(4, 7, true)]),
    );

    h.type_text("X");
    assert_eq!(h.buffer_text_at(&path), "    Xcode\n");
}

/// An empty line lands a cursor past its indent from select mode as well, as
/// Helix's point does, rather than growing the selection from its anchor.
#[test]
fn shift_i_from_select_mode_on_an_empty_line_lands_a_cursor() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"fn a() {\n\n}\n");
    h.type_keys("v j");
    assert_eq!(
        h.selection_spans(),
        vec![(0, 10, false)],
        "test setup: the empty line"
    );

    h.type_keys("I");
    assert_eq!(h.selection_spans(), vec![(10, 11, false)]);
    h.type_text("x");
    assert_eq!(h.focused_buffer_text(), "fn a() {\n\tx\n}\n");
}

#[test]
fn shift_i_on_empty_line_auto_indents() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"fn a() {\n\n}\n");
    h.type_keys("j");
    h.type_keys("I");
    assert_eq!(h.stoat.focused_mode(), "insert");
    h.type_text("x");
    assert_eq!(h.focused_buffer_text(), "fn a() {\n\tx\n}\n");
}

/// Each cursor lands past every indent inserted ahead of it, not only its
/// own. The two blank lines sit at different depths so their indents differ
/// in length, and the line between them takes the non-blank path, whose
/// landing shifts by the insert above it.
#[test]
fn shift_i_at_nested_blank_lines_lands_each_past_the_indents_ahead() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"fn a() {\n\n\tif b {\n\n\t}\n}\n");
    h.type_keys("j");
    h.type_keys("2 C");
    assert_eq!(
        h.selection_spans().len(),
        3,
        "a cursor on each of three rows"
    );

    h.type_keys("I");
    h.type_text("x");
    assert_eq!(
        h.focused_buffer_text(),
        "fn a() {\n\tx\n\txif b {\n\t\tx\n\t}\n}\n",
        "every cursor types where it landed, none inside another's indent",
    );
}

#[test]
fn shift_i_on_whitespace_line_falls_back_to_line_start() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc\n    \ndef\n");
    h.type_keys("j");
    h.type_keys("l");
    h.type_keys("I");
    assert_eq!(h.stoat.focused_mode(), "insert");
    h.type_text("X");
    assert_eq!(h.buffer_text_at(&path), "abc\nX    \ndef\n");
}

#[test]
fn shift_a_on_empty_line_auto_indents() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"fn a() {\n\n}\n");
    h.type_keys("j");
    h.type_keys("A");
    assert_eq!(h.stoat.focused_mode(), "insert");
    h.type_text("x");
    assert_eq!(h.focused_buffer_text(), "fn a() {\n\tx\n}\n");
}

#[test]
fn open_below_then_escape_strips_untouched_auto_indent() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"fn a() {\n}\n");
    h.type_keys("o");
    assert_eq!(h.stoat.focused_mode(), "insert");
    h.type_keys("escape");
    assert_eq!(h.focused_buffer_text(), "fn a() {\n\n}\n");
}

/// One edit covers every stripped line, so a second cursor's line has to
/// come out as clean as the first, and at the coordinates it had before any
/// of them ran.
///
/// Three of them, so the batch carries more than the pair that a single
/// off-by-one in its ordering still happens to get right.
#[test]
fn open_below_at_three_cursors_then_escape_strips_every_indent() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"fn a() {\n\tx\n\ty\n\tz\n}\n");
    h.type_keys("j");
    h.type_keys("2 C");
    assert_eq!(h.selection_spans().len(), 3, "a cursor on each inner line");

    h.type_keys("o");
    assert_eq!(
        h.focused_buffer_text(),
        "fn a() {\n\tx\n\t\n\ty\n\t\n\tz\n\t\n}\n",
        "every opened line carries the indent while insert mode is open",
    );

    h.type_keys("escape");
    assert_eq!(
        h.focused_buffer_text(),
        "fn a() {\n\tx\n\n\ty\n\n\tz\n\n}\n",
        "and every one loses it again untouched",
    );
}

#[test]
fn open_below_then_type_then_escape_keeps_indent() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"fn a() {\n}\n");
    h.type_keys("o");
    h.type_text("x");
    h.type_keys("escape");
    assert_eq!(h.focused_buffer_text(), "fn a() {\n\tx\n}\n");
}

#[test]
fn shift_i_on_empty_line_then_escape_strips_indent() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"fn a() {\n\n}\n");
    h.type_keys("j");
    h.type_keys("I");
    h.type_keys("escape");
    assert_eq!(h.focused_buffer_text(), "fn a() {\n\n}\n");
}

#[test]
fn shift_a_on_empty_line_then_escape_strips_indent() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"fn a() {\n\n}\n");
    h.type_keys("j");
    h.type_keys("A");
    h.type_keys("escape");
    assert_eq!(h.focused_buffer_text(), "fn a() {\n\n}\n");
    assert_eq!(h.selection_spans(), vec![(9, 10, false)]);
}

#[test]
fn insert_on_whitespace_line_then_escape_keeps_whitespace() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc\n    \ndef\n");
    h.type_keys("j");
    h.type_keys("i");
    h.type_keys("escape");
    assert_eq!(h.buffer_text_at(&path), "abc\n    \ndef\n");
}

#[test]
fn count_open_below_opens_that_many_lines() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"fn a() {\n}\n");
    h.type_keys("3 o");
    h.type_text("x");
    assert_eq!(h.focused_buffer_text(), "fn a() {\n\tx\n\tx\n\tx\n}\n");
}

#[test]
fn open_below_opens_per_selection_without_row_dedup() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abcdef\n");
    insert_cursor_at(&mut h, 3);
    h.type_keys("o");
    assert_eq!(h.selection_spans().len(), 2);
    h.type_text("X");
    assert_eq!(h.buffer_text_at(&path), "abcdef\nX\nX\n");
}

#[test]
fn open_below_continues_line_comment() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"// foo\n");
    h.type_keys("o");
    h.type_text("bar");
    assert_eq!(h.focused_buffer_text(), "// foo\n// bar\n");
}

#[test]
fn open_above_continues_line_comment() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"// foo\n");
    h.type_keys("O");
    h.type_text("bar");
    assert_eq!(h.focused_buffer_text(), "// bar\n// foo\n");
}

/// Changing a commented line opens a bare one, where o and O continue the
/// comment.
///
/// The two share the open, but they mean different things. `o` writes a
/// second line of a comment, while `c` deleted the commented line already
/// and opens its replacement, so a token there prefixes text the user
/// never asked to comment.
#[test]
fn change_opens_a_line_without_continuing_the_comment() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"// foo\n// bar\n");
    h.type_keys("x");
    h.type_keys("c");
    h.type_text("baz");
    assert_eq!(h.focused_buffer_text(), "baz\n// bar\n");
}

#[test]
fn insert_enter_continues_line_comment() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"// foo\n");
    h.type_keys("A");
    h.type_keys("enter");
    h.type_text("bar");
    assert_eq!(h.focused_buffer_text(), "// foo\n// bar\n");
}

#[test]
fn insert_enter_continues_doc_comment_token() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"/// foo\n");
    h.type_keys("A");
    h.type_keys("enter");
    h.type_text("bar");
    assert_eq!(h.focused_buffer_text(), "/// foo\n/// bar\n");
}

#[test]
fn insert_enter_continues_inner_doc_comment_token() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"//! foo\n");
    h.type_keys("A");
    h.type_keys("enter");
    h.type_text("bar");
    assert_eq!(h.focused_buffer_text(), "//! foo\n//! bar\n");
}

#[test]
fn insert_enter_before_the_comment_token_carries_no_token() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"// foo\n");
    h.type_keys("i");
    h.type_keys("enter");
    assert_eq!(h.focused_buffer_text(), "\n// foo\n");
}

#[test]
fn enter_between_braces_opens_an_indented_line() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"fn f() {}\n");
    h.type_keys("l l l l l l l l i");
    h.type_keys("enter");
    assert_eq!(
        h.focused_buffer_text(),
        "fn f() {\n\t\n}\n",
        "the braces part onto their own lines with a line between them",
    );

    h.type_text("x");
    assert_eq!(
        h.focused_buffer_text(),
        "fn f() {\n\tx\n}\n",
        "and the cursor is on that line, one level in",
    );
}

#[test]
fn insert_enter_inside_a_comment_indent_carries_no_token() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"    // foo\n");
    h.type_keys("l l i");
    h.type_keys("enter");
    assert_eq!(
        h.focused_buffer_text(),
        "\n    // foo\n",
        "the indent moves down whole, carrying neither a token nor a re-indent",
    );
}

#[test]
fn open_below_continues_doc_comment_token() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"/// foo\n");
    h.type_keys("o");
    h.type_text("bar");
    assert_eq!(h.focused_buffer_text(), "/// foo\n/// bar\n");
}

#[test]
fn open_below_inserts_blank_line_after_current_row() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc\ndef\n");
    h.type_keys("o");
    assert_eq!(h.stoat.focused_mode(), "insert");
    h.type_text("X");
    assert_eq!(h.buffer_text_at(&path), "abc\nX\ndef\n");
}

#[test]
fn open_below_after_open_brace_auto_indents() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_indent_buffer(&mut h, "a.rs", b"fn a() {\n}\n");
    h.type_keys("o");
    assert_eq!(h.stoat.focused_mode(), "insert");
    h.type_text("x");
    assert_eq!(h.focused_buffer_text(), "fn a() {\n\tx\n}\n");
}

#[test]
fn open_above_inserts_blank_line_before_current_row() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc\ndef\n");
    h.type_keys("o");
    h.type_keys("escape");
    h.type_keys("O");
    assert_eq!(h.stoat.focused_mode(), "insert");
    h.type_text("Y");
    assert_eq!(h.buffer_text_at(&path), "abc\nY\n\ndef\n");
}

#[test]
fn open_below_at_last_line_appends_at_eof() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc");
    h.type_keys("o");
    h.type_text("X");
    assert_eq!(h.buffer_text_at(&path), "abc\nX");
}

#[test]
fn open_above_at_first_line_inserts_at_offset_zero() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc\n");
    h.type_keys("O");
    h.type_text("Z");
    assert_eq!(h.buffer_text_at(&path), "Z\nabc\n");
}

#[test]
fn change_selection_deletes_then_enters_insert() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abcdef");
    h.type_keys("v l l l");
    h.type_keys("c");
    assert_eq!(h.stoat.focused_mode(), "insert");
    h.type_text("XYZ");
    assert_eq!(h.buffer_text_at(&path), "XYZef");
}

/// Alt-c is change, not delete, so it opens the replacement line.
///
/// Both keys delete the selection and enter insert. Only change opens a
/// line above a whole-line deletion, so a binding built out of a delete
/// types the replacement onto the line that followed instead.
#[test]
fn a_no_yank_change_of_whole_lines_opens_a_line_to_type_on() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "aaa\nbbb\n");
    h.type_keys("x");
    h.type_keys("alt-c");
    h.type_text("Z");
    assert_eq!(h.buffer_text_at(&path), "Z\nbbb\n");
}

/// Alt-c keeps the deleted text out of every register, the way Alt-d does.
#[test]
fn a_no_yank_change_leaves_the_register_alone() {
    use stoat::register::Register;

    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_scratch_file(&mut h, "aaa\nbbb\n");
    h.type_keys("y");
    h.type_keys("x");
    h.type_keys("alt-c");
    assert_eq!(
        h.stoat.registers.read(Register::Unnamed),
        Some(["a".to_string()].as_slice()),
        "the earlier yank survives, since the change writes no register",
    );
}

#[test]
fn replace_char_replaces_each_char_in_selection() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abcdef");
    h.type_keys("v l l l");
    h.type_keys("r");
    h.type_keys("X");
    assert_eq!(h.buffer_text_at(&path), "XXXXef");
    assert_eq!(
        h.stoat.focused_mode(),
        "normal",
        "a replacement that lands hands back normal mode"
    );
}

/// The chord arms while select mode is on and the mode ends with the edit,
/// so a chord that never applies leaves the mode where it found it.
#[test]
fn a_cancelled_replace_char_keeps_select_mode() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abcdef");
    h.type_keys("v l l l");

    h.type_keys("r");
    assert!(h.stoat.pending_replace, "chord armed");

    h.type_keys("escape");
    assert!(!h.stoat.pending_replace, "chord dropped");
    assert_eq!(h.stoat.focused_mode(), "select");
    assert_eq!(h.buffer_text_at(&path), "abcdef");
}

#[test]
fn replace_char_on_bare_cursor_replaces_char() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc");
    h.type_keys("r");
    h.type_keys("X");
    assert_eq!(h.buffer_text_at(&path), "Xbc");
    assert_eq!(h.stoat.focused_mode(), "normal");
    assert!(!h.stoat.pending_replace);
}

/// Enter is the only way to replace a run with a line break, so it names
/// one rather than cancelling the chord.
#[test]
fn replace_char_with_enter_inserts_line_ending() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc");
    h.type_keys("r");
    h.type_keys("enter");
    assert_eq!(h.buffer_text_at(&path), "\nbc");
    assert_eq!(h.stoat.focused_mode(), "normal");
}

#[test]
fn replace_char_with_tab_inserts_tab() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc");
    h.type_keys("r");
    h.type_keys("tab");
    assert_eq!(h.buffer_text_at(&path), "\tbc");
}

/// The replacement repeats once per character covered, so a run becomes a
/// run of line breaks rather than a single one.
#[test]
fn replace_char_with_enter_repeats_over_the_selection() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abcdef");
    h.type_keys("v l l");
    h.type_keys("r");
    h.type_keys("enter");
    assert_eq!(h.buffer_text_at(&path), "\n\n\ndef");
}

#[test]
fn replace_char_with_multibyte_input_grows_buffer() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc");
    h.type_keys("v l l");
    h.type_keys("r");
    h.type_text("é");
    assert_eq!(h.buffer_text_at(&path), "ééé");
}

#[test]
fn tab_at_line_start_inserts_tab() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc\n");
    h.type_keys("i");
    h.type_keys("tab");
    assert_eq!(h.buffer_text_at(&path), "\tabc\n");
}

#[test]
fn i_on_selection_inserts_before_it() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "foo\n");
    h.type_keys("%");
    h.type_keys("i");
    h.type_keys("X");
    assert_eq!(h.buffer_text_at(&path), "Xfoo\n");
    assert_eq!(h.selection_spans(), vec![(1, 5, true)]);
}

#[test]
fn i_then_typing_then_escape_keeps_the_selection_after_the_typed_text() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "foo bar\n");
    h.type_keys("w i X escape");
    assert_eq!(
        (h.buffer_text_at(&path), h.selection_spans()),
        ("Xfoo bar\n".to_string(), vec![(1, 5, true)]),
        "the selection moves past the typed text and keeps its direction",
    );
}

#[test]
fn a_then_typing_grows_the_selection_over_the_typed_text() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "foo bar\n");
    h.type_keys("w a X escape");
    assert_eq!(
        (h.buffer_text_at(&path), h.selection_spans()),
        ("foo Xbar\n".to_string(), vec![(0, 5, false)]),
        "the selection reaches over the appended text",
    );
}

/// The selection starts on a space, since a bracket typed before a word char
/// writes no closer.
#[test]
fn typing_a_bracket_after_i_keeps_the_selection() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "foo bar\n");
    select_forward(&mut h, 3, 7);
    h.type_keys("i (");
    assert_eq!(
        (h.buffer_text_at(&path), h.selection_spans()),
        ("foo() bar\n".to_string(), vec![(4, 9, true)]),
        "the caret sits between the pair halves and the tail past the pair",
    );
}

/// A leaves the cursor where the insert ended, past the last typed
/// character.
///
/// Only `a` steps a cursor back on the way out, since only `a` reached one
/// out in the first place. `A` moves a cursor to the line end without
/// extending it, so nothing is owed back and it stays where it was left.
#[test]
fn shift_a_then_escape_rests_past_the_last_typed_char() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc\n");
    h.type_keys("A");
    h.type_keys("X");
    h.type_keys("escape");
    assert_eq!(h.buffer_text_at(&path), "abcX\n");
    assert_eq!(h.selection_spans(), vec![(4, 5, false)]);
}

#[test]
fn tab_after_whitespace_inserts_indent_unit() {
    let mut h = stoat::test_harness::TestHarness::default();
    // The 2-space indent makes the buffer space-styled, so Tab inserts it.
    let path = open_scratch_file(&mut h, "  abc\n");
    h.type_keys("l l i");
    h.type_keys("tab");
    assert_eq!(h.buffer_text_at(&path), "    abc\n");
}

#[test]
fn tab_after_nonwhitespace_is_noop() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc\n");
    h.type_keys("l l l i");
    h.type_keys("tab");
    assert_eq!(h.buffer_text_at(&path), "abc\n");
}

#[test]
fn backtab_inserts_indent_unit_unconditionally() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "abc\n");
    h.type_keys("l l i");
    h.type_keys("backtab");
    assert_eq!(h.buffer_text_at(&path), "ab\tc\n");
}

#[test]
fn backspace_on_leading_indent_removes_one_width() {
    let mut h = stoat::test_harness::TestHarness::default();
    // The 4-space indent makes the buffer a 4-space style.
    let path = open_scratch_file(&mut h, "    abc\n");
    h.type_keys("l l l l i");
    h.type_keys("backspace");
    assert_eq!(h.buffer_text_at(&path), "abc\n");
}

#[test]
fn pending_completion_defaults_to_none() {
    let h = stoat::test_harness::TestHarness::default();
    assert_eq!(h.stoat.pending_completion, None);
}

#[test]
fn esc_in_insert_with_open_popup_clears_popup_and_exits_to_normal() {
    use stoat::completion::{CompletionItem, CompletionPopup, CompletionSource};
    let mut h = stoat::test_harness::TestHarness::default();
    let _path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    assert_eq!(h.stoat.focused_mode(), "insert");
    h.stoat.pending_completion = Some(CompletionPopup::showing(vec![CompletionItem {
        label: "foo".into(),
        source: CompletionSource::Lsp,
        kind: None,
        detail: None,
        replace_range: stoat::completion::unused_replace_range(),
        lead: None,
        insert_text: "foo".into(),
        is_snippet: false,
        documentation: None,
        lsp_item: None,
        server: None,
    }]));
    h.type_keys("escape");
    assert_eq!(h.stoat.pending_completion, None);
    assert_eq!(
        h.stoat.focused_mode(),
        "normal",
        "one escape closes the popup and leaves insert mode",
    );
}

#[test]
fn esc_in_insert_with_no_popup_exits_to_normal() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    assert_eq!(h.stoat.focused_mode(), "insert");
    assert_eq!(h.stoat.pending_completion, None);
    h.type_keys("escape");
    assert_eq!(h.stoat.focused_mode(), "normal");
}

#[test]
fn tab_with_no_popup_smart_indents_after_whitespace() {
    let mut h = stoat::test_harness::TestHarness::default();
    // The 2-space indent makes the buffer space-styled.
    let path = open_scratch_file(&mut h, "  abc\n");
    h.type_keys("l l i");
    assert!(h.stoat.pending_completion.is_none());
    h.type_keys("tab");
    assert_eq!(h.buffer_text_at(&path), "    abc\n");
}

#[test]
fn enter_accepts_only_a_selected_row() {
    use stoat::completion::{CompletionItem, CompletionPopup, CompletionSource};
    let after_keys = |keys: &str| {
        let mut h = stoat::test_harness::TestHarness::default();
        let path = open_scratch_file(&mut h, "");
        h.type_keys("i");
        h.type_keys("f o o");
        let replace_range = stoat::completion::anchor_range_in_focused(&h.stoat, 0..3);
        h.stoat.pending_completion = Some(CompletionPopup {
            prefix_range: 0..3,
            ..CompletionPopup::showing(vec![CompletionItem {
                label: "foobar".into(),
                source: CompletionSource::Word,
                kind: None,
                detail: None,
                replace_range,
                lead: None,
                insert_text: "foobar".into(),
                is_snippet: false,
                documentation: None,
                lsp_item: None,
                server: None,
            }])
        });
        h.type_keys(keys);
        (
            h.buffer_text_at(&path),
            h.stoat.pending_completion.is_some(),
        )
    };

    assert_eq!(
        [after_keys("enter"), after_keys("tab enter")],
        [("foo\n".to_string(), false), ("foobar".to_string(), false)],
        "with no row selected Enter types its newline, and after Tab it accepts the row",
    );
}

#[test]
fn selection_keys_step_the_popup_with_wrap() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.type_keys("f");
    let cursor_before = focused_primary_offsets(&mut h);
    assert_eq!(cursor_before.0, 1);

    let mut observed = Vec::new();
    for (forward, backward) in [("down", "up"), ("tab", "backtab"), ("ctrl-n", "ctrl-p")] {
        observed.push((
            forward,
            popup_selections(&mut h, 3, &[forward, forward, forward, forward, backward]),
            popup_selections(&mut h, 3, &[backward]),
        ));
    }
    let expected = |forward| {
        (
            forward,
            vec![None, Some(0), Some(1), Some(2), Some(0), Some(2)],
            vec![None, Some(2)],
        )
    };

    assert_eq!(
        (observed, focused_primary_offsets(&mut h)),
        (
            vec![expected("down"), expected("tab"), expected("ctrl-n")],
            cursor_before,
        ),
        "each pair opens unselected and wraps both ways, and Ctrl-c puts the cursor back",
    );
}

/// A half-page key moves the selection by half of the rows the popup shows,
/// with wrap. Ten of the twelve rows show, so a half page is five rows.
#[test]
fn half_page_keys_step_the_popup_by_half_its_height() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "");
    h.type_keys("i f");

    let mut observed = Vec::new();
    for (forward, backward) in [("pagedown", "pageup"), ("ctrl-d", "ctrl-u")] {
        observed.push((
            forward,
            popup_selections(&mut h, 12, &[forward, forward, forward, forward]),
            popup_selections(&mut h, 12, &[backward]),
        ));
    }
    let expected = |forward| {
        (
            forward,
            vec![None, Some(0), Some(5), Some(10), Some(3)],
            vec![None, Some(7)],
        )
    };

    assert_eq!(
        (observed, h.buffer_text_at(&path)),
        (
            vec![expected("pagedown"), expected("ctrl-d")],
            "f".to_string()
        ),
        "each pair opens unselected and steps five rows both ways with wrap, and Ctrl-c \
         leaves only the typed text",
    );
}

/// The selection of a fresh popup of `rows` rows over the typed `f`, then the
/// selection after each of `keys`.
///
/// Each selection previews its row over the `f`, so the popup closes with
/// Ctrl-c at the end, which puts the `f` back.
fn popup_selections(
    h: &mut stoat::test_harness::TestHarness,
    rows: usize,
    keys: &[&str],
) -> Vec<Option<usize>> {
    use stoat::completion::{CompletionItem, CompletionPopup, CompletionSource};
    let replace_range = stoat::completion::anchor_range_in_focused(&h.stoat, 0..1);
    let items = (0..rows)
        .map(|row| CompletionItem {
            label: format!("foo{row}"),
            source: CompletionSource::Word,
            kind: None,
            detail: None,
            replace_range: replace_range.clone(),
            lead: None,
            insert_text: format!("foo{row}"),
            is_snippet: false,
            documentation: None,
            lsp_item: None,
            server: None,
        })
        .collect();
    h.stoat.pending_completion = Some(CompletionPopup {
        prefix_range: 0..1,
        ..CompletionPopup::showing(items)
    });

    let selected = |h: &stoat::test_harness::TestHarness| {
        h.stoat
            .pending_completion
            .as_ref()
            .expect("the popup stays open")
            .selected_idx
    };
    let mut seen = vec![selected(h)];
    for key in keys {
        h.type_keys(key);
        seen.push(selected(h));
    }
    h.type_keys("ctrl-c");
    seen
}

/// No binding takes Ctrl-c in insert mode, so the press quits unless something
/// takes it first. An open completion popup takes it and closes. The request
/// the typing armed goes with it, so its answer does not reopen the popup.
#[test]
fn ctrl_c_closes_the_completion_popup_rather_than_quitting() {
    use stoat::completion::{
        CompletionItem, CompletionPopup, CompletionSource, request::COMPLETION_DEBOUNCE,
    };
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "foobar\n");
    cursor_motion::jump_to_offset(&mut h.stoat, "foobar\n".len());
    h.type_keys("i f o");
    assert!(
        h.stoat.pending_completion_request.is_pending(),
        "the typed prefix armed a request that answers with foobar",
    );
    let row = |label: &str| CompletionItem {
        label: label.into(),
        source: CompletionSource::Word,
        kind: None,
        detail: None,
        replace_range: stoat::completion::unused_replace_range(),
        lead: None,
        insert_text: label.into(),
        is_snippet: false,
        documentation: None,
        lsp_item: None,
        server: None,
    };
    h.stoat.pending_completion = Some(CompletionPopup {
        prefix_range: 7..9,
        ..CompletionPopup::showing(vec![row("foobar"), row("foobaz")])
    });

    let effect = h.stoat.update(Event::Key(ctrl('c')));
    let closed = (
        matches!(effect, UpdateEffect::Quit),
        h.stoat.pending_completion.is_some(),
        h.stoat.pending_completion_request.is_pending(),
        h.stoat.focused_mode().to_string(),
        h.buffer_text_at(&path),
    );
    h.advance_clock(COMPLETION_DEBOUNCE);

    assert_eq!(
        (closed, h.stoat.pending_completion.is_some()),
        (
            (
                false,
                false,
                false,
                "insert".to_string(),
                "foobar\nfo".to_string()
            ),
            false,
        ),
        "the popup and its request close, the session stays in insert mode, \
         and no answer reopens the popup",
    );
}

/// Typing on after a Tab keeps the chosen row. The typed key accepts it first
/// and then does its own work over the accepted text, and Escape accepts it
/// before it leaves insert mode. With no row selected the key only does its
/// own work, which narrows the popup.
#[test]
fn a_key_the_popup_does_not_own_accepts_the_selected_row_first() {
    let after = |keys: &str| {
        let mut h = stoat::test_harness::TestHarness::default();
        let path = open_popup_over_fo(&mut h);
        h.type_keys(keys);
        (
            h.buffer_text_at(&path),
            h.stoat
                .pending_completion
                .as_ref()
                .map(|popup| popup.selected_idx),
            h.stoat.focused_mode().to_string(),
        )
    };

    assert_eq!(
        [
            after("tab ("),
            after("tab tab backspace"),
            after("tab escape"),
            after("o"),
        ],
        [
            ("foobar()".to_string(), None, "insert".to_string()),
            ("fooba".to_string(), None, "insert".to_string()),
            ("foobar".to_string(), None, "normal".to_string()),
            ("foo".to_string(), Some(None), "insert".to_string()),
        ],
        "the text, the popup's selection when it stays open, and the mode",
    );
}

/// An unbound key has no work of its own and reports no change. The accept
/// before it still wrote the row and closed the popup, so the frame repaints.
#[test]
fn an_unbound_key_that_accepts_a_row_repaints() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_popup_over_fo(&mut h);
    h.type_keys("tab");

    let effect = h.stoat.update(Event::Key(KeyEvent::new(
        KeyCode::F(12),
        KeyModifiers::NONE,
    )));

    assert_eq!(
        (
            effect,
            h.buffer_text_at(&path),
            h.stoat.pending_completion.is_some()
        ),
        (UpdateEffect::Redraw, "foobar".to_string(), false),
    );
}

/// Opens `fo` in insert mode under a popup of the rows `foobar` and `foobaz`,
/// which both replace the typed `fo`.
fn open_popup_over_fo(h: &mut stoat::test_harness::TestHarness) -> PathBuf {
    use stoat::completion::{CompletionItem, CompletionPopup, CompletionSource};
    let path = open_scratch_file(h, "");
    h.type_keys("i f o");
    let replace_range = stoat::completion::anchor_range_in_focused(&h.stoat, 0..2);
    let row = |label: &str| CompletionItem {
        label: label.into(),
        source: CompletionSource::Word,
        kind: None,
        detail: None,
        replace_range: replace_range.clone(),
        lead: None,
        insert_text: label.into(),
        is_snippet: false,
        documentation: None,
        lsp_item: None,
        server: None,
    };
    h.stoat.pending_completion = Some(CompletionPopup {
        prefix_range: 0..2,
        prefix: "fo".into(),
        ..CompletionPopup::showing(vec![row("foobar"), row("foobaz")])
    });
    path
}

#[test]
fn up_and_down_with_no_popup_move_cursor() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _path = open_scratch_file(&mut h, "first\nsecond\n");
    h.type_keys("i");
    let (start, _) = focused_primary_offsets(&mut h);
    assert_eq!(start, 0);
    h.type_keys("down");
    let (after_down, _) = focused_primary_offsets(&mut h);
    assert!(after_down > 0, "down arrow should advance cursor");
}

#[test]
fn snippet_tabstop_wins_mid_line_only() {
    use stoat::completion::{CompletionItem, CompletionPopup, CompletionSource};
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.type_keys("p r i");
    let replace_range = stoat::completion::anchor_range_in_focused(&h.stoat, 0..3);
    h.stoat.pending_completion = Some(CompletionPopup {
        prefix_range: 0..3,
        ..CompletionPopup::showing(vec![CompletionItem {
            label: "fn".into(),
            source: CompletionSource::Lsp,
            kind: None,
            detail: None,
            replace_range,
            lead: None,
            insert_text: "${1:name}(${2:arg})$0".into(),
            is_snippet: true,
            documentation: None,
            lsp_item: None,
            server: None,
        }])
    });
    h.type_keys("tab enter");
    assert_eq!(h.buffer_text_at(&path), "name(arg)");
    assert!(h.stoat.active_snippet.is_some(), "a snippet is in flight");

    h.type_keys("home");
    h.type_keys("tab");
    assert_eq!(
        h.buffer_text_at(&path),
        "\tname(arg)",
        "in an indent the key indents, snippet or no snippet",
    );
    assert!(
        h.stoat.active_snippet.is_some(),
        "and the snippet is still there to advance",
    );

    h.type_keys("end");
    h.type_keys("tab");
    assert_eq!(
        focused_primary_offsets(&mut h),
        (6, 9),
        "away from the indent the key advances the snippet, arg shifted by the tab",
    );
}

#[test]
fn tab_advances_active_snippet_to_next_tabstop() {
    use stoat::completion::{CompletionItem, CompletionPopup, CompletionSource};
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.type_keys("p r i");
    let replace_range = stoat::completion::anchor_range_in_focused(&h.stoat, 0..3);
    h.stoat.pending_completion = Some(CompletionPopup {
        prefix_range: 0..3,
        ..CompletionPopup::showing(vec![CompletionItem {
            label: "fn".into(),
            source: CompletionSource::Lsp,
            kind: None,
            detail: None,
            replace_range,
            lead: None,
            insert_text: "${1:name}(${2:arg})$0".into(),
            is_snippet: true,
            documentation: None,
            lsp_item: None,
            server: None,
        }])
    });
    h.type_keys("tab enter");
    assert_eq!(h.buffer_text_at(&path), "name(arg)");
    let (start, end) = focused_primary_offsets(&mut h);
    assert_eq!((start, end), (0, 4), "first tabstop");
    assert!(h.stoat.active_snippet.is_some());

    h.type_keys("tab");
    let (start, end) = focused_primary_offsets(&mut h);
    assert_eq!((start, end), (5, 8), "second tabstop");
    assert!(h.stoat.active_snippet.is_some());

    h.type_keys("tab");
    let (start, end) = focused_primary_offsets(&mut h);
    assert_eq!((start, end), (9, 9), "exit landed at $0");
    assert!(
        h.stoat.active_snippet.is_none(),
        "snippet exits after final tab",
    );
}

#[test]
fn leaving_insert_mode_clears_active_snippet() {
    use stoat::completion::{CompletionItem, CompletionPopup, CompletionSource};
    let mut h = stoat::test_harness::TestHarness::default();
    let _path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.type_keys("f");
    let replace_range = stoat::completion::anchor_range_in_focused(&h.stoat, 0..1);
    h.stoat.pending_completion = Some(CompletionPopup {
        prefix_range: 0..1,
        ..CompletionPopup::showing(vec![CompletionItem {
            label: "snippet".into(),
            source: CompletionSource::Lsp,
            kind: None,
            detail: None,
            replace_range,
            lead: None,
            insert_text: "${1:a} ${2:b}".into(),
            is_snippet: true,
            documentation: None,
            lsp_item: None,
            server: None,
        }])
    });
    h.type_keys("tab enter");
    assert!(h.stoat.active_snippet.is_some());

    h.type_keys("escape");
    h.type_keys("escape");
    assert_eq!(h.stoat.focused_mode(), "normal");
    assert!(h.stoat.active_snippet.is_none());
}

fn focused_primary_offsets(h: &mut stoat::test_harness::TestHarness) -> (usize, usize) {
    let editor_id = h.stoat.focused_editor_ids().expect("focused editor").0;
    let ws = h.stoat.active_workspace_mut();
    let editor = ws.editors.get_mut(editor_id).expect("editor exists");
    let snap = editor.display_map.snapshot();
    let buf_snap = snap.buffer_snapshot();
    let sel = editor.selections.newest_anchor();
    (
        buf_snap.resolve_anchor(&sel.start),
        buf_snap.resolve_anchor(&sel.end),
    )
}

fn focused_gutter_width(h: &stoat::test_harness::TestHarness) -> u16 {
    let editor_id = h.stoat.focused_editor_ids().expect("focused editor").0;
    h.stoat
        .active_workspace()
        .editors
        .get(editor_id)
        .expect("editor exists")
        .gutter_width
}

#[test]
fn line_numbers_setting_toggles_the_gutter() {
    let mut h = stoat::test_harness::TestHarness::default();
    let root = PathBuf::from("/ln-toggle");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"alpha\nbravo\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Relative);
    h.stoat.render();
    let with_numbers = focused_gutter_width(&h);

    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Off);
    h.stoat.render();
    let without = focused_gutter_width(&h);

    assert!(
        with_numbers > without,
        "line numbers widen the gutter ({with_numbers}) past the \
             diagnostic-only column ({without})"
    );
    assert_eq!(
        without, 0,
        "with no diagnostics and no line numbers there is no gutter"
    );
}

/// A pooled page and the minimap thumb both hold cached work against the
/// display map, so anything that relaid the rows has to move what they key
/// on.
///
/// The file is deliberately plain, outside git and with no diagnostics, so
/// the diff and severity versions the page hash also carries stay at rest.
/// That leaves the mapping as the only input left to catch the change,
/// which is the case a glide over an edited file composited stale text in.
#[test]
fn an_edit_or_a_fold_refills_pooled_pages_and_the_minimap_window() {
    use stoat::{display_map::DisplayMap, test_harness::TestHarness};
    use stoat_text::Point;

    fn focused_display_map(h: &mut TestHarness) -> &mut DisplayMap {
        let (editor_id, _) = h.stoat.focused_editor_ids().expect("focused editor");
        &mut h
            .stoat
            .active_workspace_mut()
            .editors
            .get_mut(editor_id)
            .expect("editor exists")
            .display_map
    }

    /// The page content version and the minimap window stamp, read the way
    /// `emit_smooth_scroll` reads them. Every other page input is held
    /// still, so only the mapping is under test.
    fn keys(h: &mut TestHarness) -> (u64, u64) {
        let map = focused_display_map(h);
        let buffer_version = map.buffer_snapshot().version();
        let paint_version = map.snapshot().paint_version();
        (
            editor_page_content_version(
                true,
                3,
                None,
                None,
                0,
                false,
                0,
                0.0,
                DiffDials::shipped(),
                buffer_version,
                paint_version,
                0,
                None,
                0,
                None,
                None,
                0,
            ),
            display_map_stamp(buffer_version, paint_version),
        )
    }

    let mut h = TestHarness::with_size(40, 10);
    let path = h.write_file("plain.txt", "one\ntwo\nthree\nfour\n");
    h.open_file(&path);

    let (page_at_open, window_at_open) = keys(&mut h);
    h.seed_focused_buffer("x");
    let (page_after_edit, window_after_edit) = keys(&mut h);
    assert_ne!(
        page_at_open, page_after_edit,
        "a typed character refills the buffered pages"
    );
    assert_ne!(
        window_at_open, window_after_edit,
        "and re-derives the minimap window"
    );

    focused_display_map(&mut h).fold(vec![Point::new(0, 0)..Point::new(2, 0)]);
    let (page_after_fold, window_after_fold) = keys(&mut h);
    assert_ne!(
        page_after_edit, page_after_fold,
        "and a fold still refills them"
    );
    assert_ne!(
        window_after_edit, window_after_fold,
        "and re-derives the window too"
    );
}

#[test]
fn editor_mouse_down_lands_block_cursor_at_clicked_offset() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_scratch_file(&mut h, "abcdef\nghi");
    let area = focused_editor_pane_area(&h);
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        area.x + 3,
        area.y,
    ));
    assert_eq!(focused_primary_offsets(&mut h), (3, 4));
    assert!(h.stoat.editor_drag.is_some(), "drag state armed");
}

/// Clicking any cell a joined sequence is drawn over lands on the whole
/// sequence.
///
/// The display clip walks codepoints, so an interior cell resolves to a
/// byte offset inside the sequence. Landing there would leave the cursor
/// covering only its tail, and a delete would strand the codepoints before
/// it.
#[test]
fn editor_mouse_down_inside_a_cluster_lands_on_the_whole_cluster() {
    // Five codepoints over eighteen bytes, rendered across six cells.
    for cell in 1..6 {
        let mut h = stoat::test_harness::TestHarness::default();
        let _ = open_scratch_file(&mut h, &format!("{FAMILY}b\n"));
        let area = focused_editor_pane_area(&h);
        h.stoat.update(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            area.x + cell,
            area.y,
        ));
        assert_eq!(
            focused_primary_offsets(&mut h),
            (0, 18),
            "a click on cell {cell} covers the whole sequence",
        );
    }
}

/// Open a location picker over `count` candidates in a seeded file, each
/// row's text naming its 1-based position, and return the file's path.
fn open_location_picker(h: &mut stoat::test_harness::TestHarness, count: usize) -> PathBuf {
    use stoat::location_picker::LocationEntry;

    let root = PathBuf::from("/loc-picker");
    let path = root.join("target.rs");
    let text = "line\n".repeat(count.max(1));
    h.fake_fs()
        .insert_files(std::iter::once((path.clone(), text.as_bytes())));
    h.stoat.active_workspace_mut().git_root = root;

    let entries = (0..count)
        .map(|i| LocationEntry {
            path: path.clone(),
            offset: i * 5,
            line: i as u32 + 1,
            column: 1,
            text: format!("candidate-{}", i + 1),
            block: None,
        })
        .collect();
    h.stoat.location_picker = Some(action_handlers::lsp::open_location_picker(
        &mut h.stoat,
        entries,
    ));
    h.snapshot();
    path
}

/// The picker prompts like every other target list, so typing narrows the
/// candidates rather than reaching the buffer behind it.
#[test]
fn typing_narrows_the_location_candidates() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    open_location_picker(&mut h, 12);
    let all = h
        .stoat
        .location_picker
        .as_ref()
        .expect("open")
        .filtered()
        .len();

    h.type_text("candidate-7");
    h.stoat.drive_background();

    let narrowed = h
        .stoat
        .location_picker
        .as_ref()
        .expect("the picker stays open while typing")
        .filtered()
        .len();
    assert_eq!(
        (all, narrowed),
        (12, 1),
        "the query keeps only the candidate it names"
    );
}

/// The preview shows the selected candidate's file, scrolled to the line it
/// points at, so a reader sees the target before committing to the jump.
#[test]
fn the_location_preview_follows_the_selection() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    open_location_picker(&mut h, 40);
    h.stoat.drive_background();
    h.snapshot();

    let preview_editor = h
        .stoat
        .location_picker
        .as_ref()
        .expect("open")
        .preview
        .editor;
    let scroll = |h: &stoat::test_harness::TestHarness| {
        h.stoat
            .active_workspace()
            .editors
            .get(preview_editor)
            .expect("preview editor")
            .scroll_row
    };
    let before = scroll(&h);

    h.stoat
        .location_picker
        .as_mut()
        .expect("open")
        .move_selection(39);
    h.stoat.drive_background();
    h.snapshot();

    assert!(
        scroll(&h) > before,
        "the preview scrolled toward the last candidate's line"
    );
}

/// Escape closes the picker and releases the editors it owns, so a closed
/// picker leaves no scratch buffers behind.
#[test]
fn escape_closes_the_location_picker_and_disposes_it() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    let before = h.stoat.active_workspace().editors.len();
    open_location_picker(&mut h, 4);
    assert!(
        h.stoat.active_workspace().editors.len() > before,
        "the picker took editors for its prompt and preview"
    );

    h.type_keys("escape");

    assert_eq!(
        (
            h.stoat.location_picker.is_some(),
            h.stoat.active_workspace().editors.len(),
            h.stoat.focused_mode().to_string()
        ),
        (false, before, "normal".to_string()),
        "closing gives back every editor the picker took and returns to normal mode"
    );
}

#[test]
fn location_picker_click_selects_the_clicked_row() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_location_picker(&mut h, 4);
    let rows = target_picker_rows(&h, ModalKind::LocationPicker);

    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        rows.x + 2,
        rows.y + 1,
    ));

    let picker = h.stoat.location_picker.as_ref().expect("picker still open");
    assert_eq!(
        picker.selected(),
        1,
        "the second row is selected, not jumped"
    );
}

#[test]
fn location_picker_click_on_the_selected_row_jumps() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_location_picker(&mut h, 4);
    let rows = target_picker_rows(&h, ModalKind::LocationPicker);

    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        rows.x + 2,
        rows.y + 1,
    ));
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        rows.x + 2,
        rows.y + 1,
    ));
    h.settle();

    assert!(h.stoat.location_picker.is_none(), "the picker closed");
    let ws = h.stoat.active_workspace();
    let buffer = ws.buffers.id_for_path(&path).expect("target opened");
    assert_eq!(
        h.stoat.focused_editor_ids().map(|(editor_id, _)| {
            h.stoat
                .active_workspace()
                .editors
                .get(editor_id)
                .expect("editor")
                .buffer_id
        }),
        Some(buffer),
        "the jump landed in the candidate's file"
    );
}

#[test]
fn location_picker_wheel_moves_the_selection() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_location_picker(&mut h, 4);

    h.stoat
        .update(mouse_event(MouseEventKind::ScrollDown, 1, 1));
    assert_eq!(
        h.stoat.location_picker.as_ref().expect("open").selected(),
        1
    );

    h.stoat.update(mouse_event(MouseEventKind::ScrollUp, 1, 1));
    assert_eq!(
        h.stoat.location_picker.as_ref().expect("open").selected(),
        0
    );
}

#[test]
fn location_picker_click_outside_is_swallowed() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_location_picker(&mut h, 4);
    let rows = target_picker_rows(&h, ModalKind::LocationPicker);
    let before = focused_primary_offsets(&mut h);

    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        rows.x,
        rows.y.saturating_sub(2),
    ));

    assert_eq!(
        h.stoat.location_picker.as_ref().expect("open").selected(),
        0,
        "a click outside the rows changes nothing"
    );
    assert_eq!(
        focused_primary_offsets(&mut h),
        before,
        "the buffer beneath keeps its cursor"
    );
}

#[test]
fn location_picker_renders_a_selection_past_the_visible_rows() {
    // Wider than the default terminal so the hints overlay, which is
    // right-aligned and sized by the bindings it lists, sits clear of the
    // centered modal. At 80 columns it covers the rows this reads.
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    // More candidates than the box shows, so the window has to scroll to
    // reach the last one.
    open_location_picker(&mut h, 60);
    h.stoat
        .location_picker
        .as_mut()
        .expect("open")
        .move_selection(59);
    h.snapshot();

    // Rows are read individually rather than by scanning the whole frame.
    // The key hints overlay paints across the right end of the bottom rows.
    let rows = target_picker_rows(&h, ModalKind::LocationPicker);
    let row_text = |row: u16| -> String {
        let buf = h.rendered_buffer();
        (rows.x..rows.x + rows.width)
            .map(|col| buf[(col, row)].symbol())
            .collect()
    };
    let last_row = rows.y + rows.height - 1;

    assert!(
        !row_text(rows.y).contains("candidate-1 "),
        "the window scrolled the first candidates off: {}",
        row_text(rows.y)
    );
    assert!(
        row_text(last_row).contains("60:1"),
        "the selected 60th candidate paints on the last row: {}",
        row_text(last_row)
    );

    let selection = h
        .stoat
        .theme
        .list_selected(stoat::theme::scope::UI_SELECTION);
    assert_eq!(
        h.rendered_buffer()[(rows.x + 1, last_row)].style().bg,
        selection.bg,
        "the selected candidate is painted as selected"
    );
}

/// Open a workspace-scope diagnostics picker over `count` diagnostics, one
/// per line of a seeded file, each message naming its 1-based line so a
/// painted row is identifiable. Returns the file's path.
fn open_diagnostics_picker(h: &mut stoat::test_harness::TestHarness, count: u32) -> PathBuf {
    use lsp_types::{Diagnostic, DiagnosticSeverity, Position, Range};

    let root = PathBuf::from("/diag-picker");
    let path = root.join("target.rs");
    let text: String = (0..count.max(1)).map(|i| format!("line {i}\n")).collect();
    h.fake_fs()
        .insert_files(std::iter::once((path.clone(), text.as_bytes())));
    h.stoat.active_workspace_mut().git_root = root;

    let diagnostics = (0..count)
        .map(|line| {
            let position = Position { line, character: 0 };
            Diagnostic {
                range: Range {
                    start: position,
                    end: position,
                },
                severity: Some(DiagnosticSeverity::ERROR),
                message: format!("diagnostic-{}", line + 1),
                ..Diagnostic::default()
            }
        })
        .collect();
    h.stoat
        .diagnostics
        .replace_for_path(path.clone(), diagnostics);

    action_handlers::dispatch(
        &mut h.stoat,
        &stoat_action::OpenWorkspaceDiagnosticsPicker {},
    );
    h.snapshot();
    path
}

/// The picker prompts like every other target list, so typing narrows the
/// diagnostics rather than reaching the buffer behind it.
#[test]
fn typing_narrows_the_diagnostics() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    open_diagnostics_picker(&mut h, 12);
    let all = h
        .stoat
        .diagnostics_picker
        .as_ref()
        .expect("open")
        .filtered()
        .len();

    h.type_text("diagnostic-7");
    h.stoat.drive_background();

    let narrowed = h
        .stoat
        .diagnostics_picker
        .as_ref()
        .expect("the picker stays open while typing")
        .filtered()
        .len();
    assert_eq!(
        (all, narrowed),
        (12, 1),
        "the query keeps only the diagnostic it names"
    );
}

/// A list of every path's diagnostics names its scope in the header's label.
#[test]
fn the_workspace_diagnostics_header_names_its_scope() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    open_diagnostics_picker(&mut h, 2);
    let text = h.rendered_text();
    assert!(
        text.contains("Diagnostics \u{00B7} workspace \u{203A}"),
        "the label carries the workspace scope:\n{text}"
    );
}

/// The preview shows the selected diagnostic's file, scrolled to the line it
/// points at, so a reader sees the offending code before jumping to it.
#[test]
fn the_diagnostics_preview_follows_the_selection() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    open_diagnostics_picker(&mut h, 40);
    h.stoat.drive_background();
    h.snapshot();

    let preview_editor = h
        .stoat
        .diagnostics_picker
        .as_ref()
        .expect("open")
        .picker
        .preview
        .editor;
    let scroll = |h: &stoat::test_harness::TestHarness| {
        h.stoat
            .active_workspace()
            .editors
            .get(preview_editor)
            .expect("preview editor")
            .scroll_row
    };
    let before = scroll(&h);

    h.stoat
        .diagnostics_picker
        .as_mut()
        .expect("open")
        .picker
        .move_selection(39);
    h.stoat.drive_background();
    h.snapshot();

    assert!(
        scroll(&h) > before,
        "the preview scrolled toward the last diagnostic's line"
    );
}

/// Escape closes the picker and releases the editors it owns, so a closed
/// picker leaves no scratch buffers behind.
#[test]
fn escape_closes_the_diagnostics_picker_and_disposes_it() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    let before = h.stoat.active_workspace().editors.len();
    open_diagnostics_picker(&mut h, 4);
    assert!(
        h.stoat.active_workspace().editors.len() > before,
        "the picker took editors for its prompt and preview"
    );

    h.type_keys("escape");

    assert_eq!(
        (
            h.stoat.diagnostics_picker.is_some(),
            h.stoat.active_workspace().editors.len(),
            h.stoat.focused_mode().to_string()
        ),
        (false, before, "normal".to_string()),
        "closing gives back every editor the picker took and returns to normal mode"
    );
}

/// A page covers half the rows the render stamped, rounded up, and stops at
/// each end rather than wrapping.
#[test]
fn diagnostics_picker_pages_by_half_a_screen_and_stops_at_the_ends() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    open_diagnostics_picker(&mut h, 20);

    let half = h
        .stoat
        .diagnostics_picker
        .as_ref()
        .expect("open")
        .picker
        .viewport_rows
        .expect("the render stamped a viewport")
        .div_ceil(2);
    assert!(
        half > 1,
        "a meaningful page needs more than one row: {half}"
    );

    let page = |h: &mut stoat::test_harness::TestHarness, dir: i32| {
        h.stoat.diagnostics_picker.as_mut().expect("open").page(dir);
    };
    let selected = |h: &stoat::test_harness::TestHarness| {
        h.stoat
            .diagnostics_picker
            .as_ref()
            .expect("open")
            .selected()
    };

    page(&mut h, 1);
    assert_eq!(selected(&h), half, "a page down covers half a screen");
    page(&mut h, -1);
    assert_eq!(selected(&h), 0, "and a page up returns");

    for _ in 0..20 {
        page(&mut h, 1);
    }
    assert_eq!(selected(&h), 19, "paging past the end stops on it");
    for _ in 0..20 {
        page(&mut h, -1);
    }
    assert_eq!(selected(&h), 0, "and past the start stops there");
}

/// More diagnostics than the box shows means the window has to scroll to
/// reach the last one, and the row it lands on paints as selected.
#[test]
fn diagnostics_picker_renders_a_selection_past_the_visible_rows() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    open_diagnostics_picker(&mut h, 60);
    h.stoat
        .diagnostics_picker
        .as_mut()
        .expect("open")
        .picker
        .move_selection(59);
    h.snapshot();

    // Rows are read individually rather than by scanning the whole frame.
    // The key hints overlay paints across the right end of the bottom rows.
    let rows = target_picker_rows(&h, ModalKind::DiagnosticsPicker);
    let row_text = |row: u16| -> String {
        let buf = h.rendered_buffer();
        (rows.x..rows.x + rows.width)
            .map(|col| buf[(col, row)].symbol())
            .collect()
    };
    let last_row = rows.y + rows.height - 1;

    assert!(
        !row_text(rows.y).contains("diagnostic-1 "),
        "the window scrolled the first diagnostics off: {}",
        row_text(rows.y)
    );
    assert!(
        row_text(last_row).contains("diagnostic-60"),
        "the selected 60th diagnostic paints on the last row: {}",
        row_text(last_row)
    );

    let selection = h
        .stoat
        .theme
        .list_selected(stoat::theme::scope::UI_SELECTION);
    assert_eq!(
        h.rendered_buffer()[(rows.x + 1, last_row)].style().bg,
        selection.bg,
        "the selected diagnostic is painted as selected"
    );
}

/// A reader tells stored tours apart by slug, stop count, and title, so each
/// row shows all three. The selected first row draws as the rounded row.
#[test]
fn the_walkthrough_picker_rows_show_slug_count_and_title() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    store_two_tours(&mut h);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenWalkthroughPicker);
    h.snapshot();

    let rows = target_picker_rows(&h, ModalKind::WalkthroughPicker);
    let words = [row_words(&h, rows, rows.y), row_words(&h, rows, rows.y + 1)];
    let (boxes, rounded) = first_row_boxes(&mut h, rows);
    assert_eq!(
        (words, boxes),
        (
            ["alpha 1 Alpha tour", "zebra 2 Zebra tour"].map(String::from),
            rounded
        ),
        "each row shows its tour, and the selected first row draws its rounded box",
    );
}

/// A reader tells held views apart by kind, title, and place, so each row
/// shows all three. The selected first row draws as the rounded row.
#[test]
fn the_pane_finder_rows_show_kind_title_and_place() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    open_scratch_file(&mut h, "");
    action_handlers::dispatch(&mut h.stoat, &stoat_action::NewTab);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenPaneFinder);
    h.snapshot();

    let rows = target_picker_rows(&h, ModalKind::PaneFinder);
    let words = [row_words(&h, rows, rows.y), row_words(&h, rows, rows.y + 1)];
    let (boxes, rounded) = first_row_boxes(&mut h, rows);
    assert_eq!(
        (words, boxes),
        (
            ["buffer buf.txt tab 1", "term term tab 2"].map(String::from),
            rounded
        ),
        "each row shows its view, and the selected first row draws its rounded box",
    );
}

/// A view in an Extended Window reads the window's name in the place column,
/// since only the main window has tabs.
#[test]
fn the_pane_finder_place_column_reads_a_window_s_name() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    open_scratch_file(&mut h, "");
    let w = h.open_window("left", 80, 20);
    h.stoat.focus_window(w);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);
    h.stoat.focus_window(MAIN_WINDOW);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenPaneFinder);

    // An open window puts the frame on the stoatty path, where the composite
    // frame draws the list's boxes over the row text, so the rows read from
    // the raw grid.
    let grid = h.stoat.render();
    let rows = target_picker_rows(&h, ModalKind::PaneFinder);
    assert_eq!(
        [rows.y, rows.y + 1].map(|row| grid_row_words(&grid, rows, row)),
        ["buffer buf.txt tab 1", "term term left"].map(String::from),
    );
}

/// The boxes a fresh live frame draws over the first row of `rows`, and the
/// box of a rounded selected row in the theme's select fill.
fn first_row_boxes(
    h: &mut stoat::test_harness::TestHarness,
    rows: Rect,
) -> (Vec<RowBox>, Vec<RowBox>) {
    use stoat::{theme::scope, theme_colors::style_rgb};

    let select =
        style_rgb(h.stoat.theme.list_selected(scope::UI_SELECTION).bg).expect("an RGB select fill");

    let _ = h.stoat.render();
    let first = Rect::new(rows.x, rows.y, rows.width, 1);
    (
        row_boxes(&h.stoat.surface.apc_scene.all_bytes(), first),
        rounded_row_boxes(select),
    )
}

/// The words painted on `row` across the list `rows`, joined by single
/// spaces, so a row reads the same at any column width.
fn row_words(h: &stoat::test_harness::TestHarness, rows: Rect, row: u16) -> String {
    grid_row_words(h.rendered_buffer(), rows, row)
}

/// The words `grid` holds on `row` across the list `rows`, joined by single
/// spaces.
fn grid_row_words(grid: &Buffer, rows: Rect, row: u16) -> String {
    let text: String = (rows.x..rows.x + rows.width)
        .map(|col| grid[(col, row)].symbol())
        .collect();
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Open a jumplist picker over `count` jumps into a seeded file, one per
/// line, each line naming its own 1-based number so a row is identifiable.
///
/// The list holds `count + 1` rows: opening the file records a jump out of
/// the scratch buffer the harness starts on.
fn open_jumplist_picker(h: &mut stoat::test_harness::TestHarness, count: usize) -> PathBuf {
    let root = PathBuf::from("/jump-picker");
    let path = root.join("target.rs");
    let text: String = (1..=count)
        .map(|i| format!("jump-{i} lands here\n"))
        .collect();
    h.fake_fs()
        .insert_files(std::iter::once((path.clone(), text.as_bytes())));
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();

    for _ in 0..count {
        action_handlers::dispatch(&mut h.stoat, &stoat_action::SaveSelection);
        action_handlers::dispatch(&mut h.stoat, &stoat_action::MoveDown);
    }
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenJumplistPicker);
    h.snapshot();
    path
}

/// The picker prompts like every other target list, so typing narrows the
/// jumps rather than reaching the buffer behind it.
#[test]
fn typing_narrows_the_jumps() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    let jumps = 12;
    open_jumplist_picker(&mut h, jumps);
    let all = h
        .stoat
        .jumplist_picker
        .as_ref()
        .expect("open")
        .filtered()
        .len();

    h.type_text("jump-7");
    h.stoat.drive_background();

    let narrowed = h
        .stoat
        .jumplist_picker
        .as_ref()
        .expect("the picker stays open while typing")
        .filtered()
        .len();
    // The list holds the fixture's jumps and nothing else: the pane opened
    // from a scratch it left behind, which goes with the switch.
    assert_eq!(
        (all, narrowed),
        (jumps, 1),
        "the query keeps only the jump it names"
    );
}

/// The picker opens on the walk cursor's row, which is the last jump here. A
/// query that every jump matches moves the selection to the best match.
#[test]
fn a_query_selects_the_best_match() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    open_jumplist_picker(&mut h, 12);

    h.type_text("lands");
    h.stoat.drive_background();

    assert_eq!(
        h.stoat.jumplist_picker.as_ref().expect("open").selected(),
        0
    );
}

/// Keys typed in one burst reach Enter with no frame between them, so the jump
/// ranks the query itself.
#[test]
fn enter_in_a_burst_jumps_to_the_entry_the_query_selects() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    open_jumplist_picker(&mut h, 12);

    burst(&mut h, "jump-7", KeyCode::Enter);

    assert_eq!(
        (
            h.stoat.jumplist_picker.is_none(),
            focused_cursor_row(&mut h.stoat)
        ),
        (true, 6),
    );
}

/// A pick records the position it leaves, so a jump back returns to where the
/// picker opened, as a Helix pick does.
#[test]
fn picking_an_entry_records_the_position_it_leaves() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    open_jumplist_picker(&mut h, 12);
    let opened_at = focused_cursor_row(&mut h.stoat);

    burst(&mut h, "jump-7", KeyCode::Enter);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpBackward);
    assert_eq!(focused_cursor_row(&mut h.stoat), opened_at);
}

/// The preview shows the selected jump's buffer, scrolled to the line it
/// points at, so a reader sees the target before committing to the jump.
#[test]
fn the_jumplist_preview_follows_the_selection() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    open_jumplist_picker(&mut h, 40);
    h.stoat
        .jumplist_picker
        .as_mut()
        .expect("open")
        .picker
        .move_selection(-39);
    h.stoat.drive_background();
    h.snapshot();

    let preview_editor = h
        .stoat
        .jumplist_picker
        .as_ref()
        .expect("open")
        .picker
        .preview
        .editor;
    let scroll = |h: &stoat::test_harness::TestHarness| {
        h.stoat
            .active_workspace()
            .editors
            .get(preview_editor)
            .expect("preview editor")
            .scroll_row
    };
    let before = scroll(&h);

    h.stoat
        .jumplist_picker
        .as_mut()
        .expect("open")
        .picker
        .move_selection(39);
    h.stoat.drive_background();
    h.snapshot();

    assert!(
        scroll(&h) > before,
        "the preview scrolled toward the last jump's line"
    );
}

/// Escape closes the picker and releases the editors it owns, so a closed
/// picker leaves no scratch buffers behind.
#[test]
fn escape_closes_the_jumplist_picker_and_disposes_it() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    open_jumplist_picker(&mut h, 4);
    let before = h.stoat.active_workspace().editors.len();
    assert!(
        before > 1,
        "the picker took editors for its prompt and preview"
    );

    h.type_keys("escape");

    assert_eq!(
        (
            h.stoat.jumplist_picker.is_some(),
            h.stoat.active_workspace().editors.len(),
            h.stoat.focused_mode().to_string()
        ),
        (false, before - 2, "normal".to_string()),
        "closing gives back the prompt and preview editors and returns to normal mode"
    );
}

/// A page covers half the rows the render stamped, rounded up, and stops at
/// each end rather than wrapping.
#[test]
fn jumplist_picker_pages_by_half_a_screen_and_stops_at_the_ends() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    open_jumplist_picker(&mut h, 19);

    let half = h
        .stoat
        .jumplist_picker
        .as_ref()
        .expect("open")
        .picker
        .viewport_rows
        .expect("the render stamped a viewport")
        .div_ceil(2);
    assert!(
        half > 1,
        "a meaningful page needs more than one row: {half}"
    );

    let page = |h: &mut stoat::test_harness::TestHarness, dir: i32| {
        h.stoat.jumplist_picker.as_mut().expect("open").page(dir);
    };
    let selected = |h: &stoat::test_harness::TestHarness| {
        h.stoat.jumplist_picker.as_ref().expect("open").selected()
    };

    // The picker opens on the walk cursor, so paging starts from a known row.
    h.stoat
        .jumplist_picker
        .as_mut()
        .expect("open")
        .picker
        .move_selection(-20);
    assert_eq!(selected(&h), 0, "the selection starts at the first row");

    page(&mut h, 1);
    assert_eq!(selected(&h), half, "a page down covers half a screen");
    page(&mut h, -1);
    assert_eq!(selected(&h), 0, "and a page up returns");

    // Read rather than stated, since the jumps the fixture makes are what
    // the list holds and the pane it opened from leaves nothing behind.
    let last = h
        .stoat
        .jumplist_picker
        .as_ref()
        .expect("open")
        .filtered()
        .len()
        - 1;
    for _ in 0..20 {
        page(&mut h, 1);
    }
    assert_eq!(selected(&h), last, "paging past the end stops on it");
    for _ in 0..20 {
        page(&mut h, -1);
    }
    assert_eq!(selected(&h), 0, "and past the start stops there");
}

/// More jumps than the box shows means the window has to scroll to reach
/// the last one, and the row it lands on paints as selected.
///
/// The terminal is short on purpose: the jumplist caps at
/// [`JUMP_LIST_CAPACITY`](stoat::jumplist) entries, so a full-height box
/// would hold every row it can ever have and never scroll.
#[test]
fn jumplist_picker_renders_a_selection_past_the_visible_rows() {
    let mut h = stoat::test_harness::TestHarness::with_size(120, 26);
    open_jumplist_picker(&mut h, 40);

    let rows = target_picker_rows(&h, ModalKind::JumplistPicker);
    let entries = h
        .stoat
        .jumplist_picker
        .as_ref()
        .expect("open")
        .entries()
        .len();
    assert!(
        entries > rows.height as usize,
        "the list has to outgrow its box: {entries} entries in {} rows",
        rows.height
    );

    h.stoat
        .jumplist_picker
        .as_mut()
        .expect("open")
        .picker
        .move_selection(entries as i32);
    h.snapshot();

    // Rows are read individually rather than by scanning the whole frame.
    // The key hints overlay paints across the right end of the bottom rows.
    let row_text = |row: u16| -> String {
        let buf = h.rendered_buffer();
        (rows.x..rows.x + rows.width)
            .map(|col| buf[(col, row)].symbol())
            .collect()
    };
    let last_row = rows.y + rows.height - 1;

    assert!(
        !row_text(rows.y).contains("jump-11 "),
        "the window scrolled the oldest surviving jump off: {}",
        row_text(rows.y)
    );
    assert!(
        row_text(last_row).contains("jump-40"),
        "the selected newest jump paints on the last row: {}",
        row_text(last_row)
    );

    let selection = h
        .stoat
        .theme
        .list_selected(stoat::theme::scope::UI_SELECTION);
    assert_eq!(
        h.rendered_buffer()[(rows.x + 1, last_row)].style().bg,
        selection.bg,
        "the selected jump is painted as selected"
    );
}

/// The rows follow the box, so a list longer than the box paints inside it
/// rather than spilling the surplus onto the editor behind.
///
/// The terminal is short on purpose, for the same reason the scrolling test
/// above uses one: a full-height box never overflows a capped jumplist.
#[test]
fn the_jumplist_box_paints_nothing_outside_itself() {
    let mut h = stoat::test_harness::TestHarness::with_size(120, 26);
    open_jumplist_picker(&mut h, 40);

    let modal = picker_layout(&h, ModalKind::JumplistPicker).modal;

    let before = h.rendered_buffer().clone();
    h.stoat
        .jumplist_picker
        .as_mut()
        .expect("open")
        .picker
        .move_selection(40);
    h.snapshot();
    let after = h.rendered_buffer();

    let changed: Vec<(u16, u16)> = (0..26u16)
        .flat_map(|y| (0..120u16).map(move |x| (x, y)))
        .filter(|&(x, y)| !modal.contains((x, y).into()))
        .filter(|&(x, y)| after[(x, y)] != before[(x, y)])
        .collect();
    assert_eq!(
        changed,
        Vec::new(),
        "scrolling the list repaints only cells inside the box"
    );
}

/// The preview editor behind the open location picker, and its scroll row.
fn location_preview_scroll(h: &stoat::test_harness::TestHarness) -> u32 {
    let editor = h
        .stoat
        .location_picker
        .as_ref()
        .expect("open")
        .preview
        .editor;
    h.stoat
        .active_workspace()
        .editors
        .get(editor)
        .expect("preview editor")
        .scroll_row
}

/// Ctrl-d is bound over every target picker, so it has to reach the pane it
/// names. The three converted pickers were bound before the handler knew
/// which editor backs their preview.
#[test]
fn ctrl_d_scrolls_the_location_preview() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    open_location_picker(&mut h, 200);
    h.stoat.drive_background();
    h.snapshot();
    let before = location_preview_scroll(&h);

    h.type_keys("ctrl-d");
    h.snapshot();

    assert!(
        location_preview_scroll(&h) > before,
        "Ctrl-d scrolled the preview down from {before}"
    );
}

/// A wheel over the preview scrolls that pane, the same as over any editor.
#[test]
fn a_wheel_over_the_diagnostics_preview_scrolls_it() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    open_diagnostics_picker(&mut h, 200);
    h.stoat.drive_background();
    h.snapshot();

    let preview = picker_layout(&h, ModalKind::DiagnosticsPicker)
        .preview
        .expect("the terminal is wide enough for a preview");

    let scroll = |h: &stoat::test_harness::TestHarness| {
        let editor = h
            .stoat
            .diagnostics_picker
            .as_ref()
            .expect("open")
            .picker
            .preview
            .editor;
        h.stoat
            .active_workspace()
            .editors
            .get(editor)
            .expect("preview editor")
            .scroll_row
    };
    let before = scroll(&h);

    h.stoat.update(mouse_event(
        MouseEventKind::ScrollDown,
        preview.x + 2,
        preview.y + 2,
    ));
    h.snapshot();

    assert!(
        scroll(&h) > before,
        "the wheel scrolled the preview down from {before}"
    );
}
/// Seed a definition-capable fake server, open `main.rs` holding
/// `abc\ndef\nghi\n`, and return its path.
fn open_file_with_lsp(h: &mut stoat::test_harness::TestHarness) -> PathBuf {
    use lsp_types::{OneOf, ServerCapabilities};

    h.fake_lsp().set_capabilities(ServerCapabilities {
        definition_provider: Some(OneOf::Left(true)),
        hover_provider: Some(lsp_types::HoverProviderCapability::Simple(true)),
        ..Default::default()
    });

    let root = PathBuf::from("/mouse-lsp");
    let path = root.join("main.rs");
    h.fake_fs().insert_files(std::iter::once((
        path.clone(),
        b"abc\ndef\nghi\n".as_slice(),
    )));
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();
    path
}

/// A left press and its release.
fn left_click(h: &mut stoat::test_harness::TestHarness, column: u16, row: u16) {
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        h.stoat.update(mouse_event(kind, column, row));
    }
}

/// [`open_file_with_lsp`] with definitions at line 1, column 1 and at the end
/// of line 1, and the focused pane's area.
///
/// A single click on `(area.x + 1, area.y + 1)` puts the cursor on that
/// column, offsets `(5, 6)`. A jump from either place lands on line 2,
/// offsets `(8, 9)`.
fn double_click_harness() -> (stoat::test_harness::TestHarness, Rect) {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_file_with_lsp(&mut h);
    let uri = path.to_str().expect("utf8 path");
    for column in [1, 3] {
        h.fake_lsp().set_definition(uri, 1, column, uri, 2, 0);
    }
    let area = focused_editor_pane_area(&h);
    (h, area)
}

#[test]
fn a_double_click_jumps_to_the_clicked_symbols_definition() {
    let (mut h, area) = double_click_harness();
    for _ in 0..2 {
        left_click(&mut h, area.x + 1, area.y + 1);
    }
    h.settle();

    assert_eq!(
        (
            h.stoat.location_picker.is_none(),
            focused_primary_offsets(&mut h),
            h.stoat.editor_drag
        ),
        (true, (8, 9), None),
        "a single target skips the picker, the jump read the clicked cell, \
         and the second press armed no drag"
    );
}

#[test]
fn a_double_click_with_several_definitions_opens_the_picker() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_file_with_lsp(&mut h);
    let uri = path.to_str().expect("utf8 path");
    h.fake_lsp()
        .set_definitions(uri, 0, 0, &[(uri, 1, 0), (uri, 2, 0)]);

    let area = focused_editor_pane_area(&h);
    for _ in 0..2 {
        left_click(&mut h, area.x, area.y);
    }
    h.settle();

    let picker = h.stoat.location_picker.as_ref().expect("picker open");
    assert_eq!(picker.entries().len(), 2);
}

/// The interval runs from press to press, and a pair exactly the interval
/// apart counts, under the default and under the setting.
#[test]
fn the_interval_setting_bounds_a_double_click() {
    let ms = std::time::Duration::from_millis(1);
    let offsets = [
        (None, double_click::DEFAULT_INTERVAL),
        (None, double_click::DEFAULT_INTERVAL + ms),
        (Some(100), ms * 100),
        (Some(100), ms * 101),
    ]
    .map(|(setting, gap)| {
        let (mut h, area) = double_click_harness();
        h.stoat.settings.mouse_double_click_interval = setting;
        left_click(&mut h, area.x + 1, area.y + 1);
        h.advance_clock(gap);
        left_click(&mut h, area.x + 1, area.y + 1);
        h.settle();
        focused_primary_offsets(&mut h)
    });
    assert_eq!(offsets, [(8, 9), (5, 6), (8, 9), (5, 6)]);
}

/// Every cell past a line's end puts the cursor on the line's end, so only
/// the cell tells two presses there apart.
#[test]
fn a_double_click_needs_both_presses_on_one_cell() {
    let offsets = [(1, 2), (5, 6)].map(|(first, second)| {
        let (mut h, area) = double_click_harness();
        left_click(&mut h, area.x + first, area.y + 1);
        left_click(&mut h, area.x + second, area.y + 1);
        h.settle();
        focused_primary_offsets(&mut h)
    });
    assert_eq!(
        offsets,
        [(6, 7), (7, 8)],
        "two cells on line 1's text, then two cells past its end"
    );
}

#[test]
fn a_key_a_wheel_notch_or_another_button_between_two_presses_breaks_the_pair() {
    let between: [fn(u16, u16) -> Event; 4] = [
        |_, _| Event::Key(key(KeyCode::Esc)),
        |x, y| mouse_event(MouseEventKind::ScrollDown, x, y),
        |x, y| mouse_event(MouseEventKind::Down(MouseButton::Right), x, y),
        |x, y| mouse_event(MouseEventKind::Down(MouseButton::Middle), x, y),
    ];
    let offsets = between.map(|event| {
        let (mut h, area) = double_click_harness();
        let (x, y) = (area.x + 1, area.y + 1);
        left_click(&mut h, x, y);
        h.stoat.update(event(x, y));
        left_click(&mut h, x, y);
        h.settle();
        focused_primary_offsets(&mut h)
    });
    assert_eq!(
        offsets,
        [(5, 6); 4],
        "after a key, a wheel notch, a right press, and a middle press"
    );
}

#[test]
fn a_drag_between_two_presses_breaks_the_pair() {
    let (mut h, area) = double_click_harness();
    let (x, y) = (area.x + 1, area.y + 1);
    for (kind, column) in [
        (MouseEventKind::Down(MouseButton::Left), x),
        (MouseEventKind::Drag(MouseButton::Left), x + 1),
        (MouseEventKind::Up(MouseButton::Left), x + 1),
    ] {
        h.stoat.update(mouse_event(kind, column, y));
    }
    left_click(&mut h, x, y);
    h.settle();
    assert_eq!(focused_primary_offsets(&mut h), (5, 6));
}

/// A completed pair is spent, so the press after it starts a new pair.
#[test]
fn a_third_press_starts_a_new_pair() {
    let (mut h, area) = double_click_harness();
    let offsets: Vec<_> = (0..4)
        .map(|_| {
            left_click(&mut h, area.x + 1, area.y + 1);
            h.settle();
            focused_primary_offsets(&mut h)
        })
        .collect();
    assert_eq!(offsets, [(5, 6), (8, 9), (5, 6), (8, 9)]);
}

/// A held left button that `mouse.repeat_buttons` lists replays its press,
/// and no replay reads as the second press of a pair.
#[test]
fn a_held_left_button_that_repeats_is_no_double_click() {
    let (mut h, area) = double_click_harness();
    h.stoat.settings.mouse_repeat_buttons = Some(vec![RepeatButton::Left]);
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        area.x + 1,
        area.y + 1,
    ));
    for _ in 0..3 {
        h.advance_clock(button_repeat::DEFAULT_DELAY);
        h.stoat.drive_background();
    }
    h.settle();
    assert_eq!(focused_primary_offsets(&mut h), (5, 6));
}

#[test]
fn a_middle_press_places_no_cursor_and_asks_no_server() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_file_with_lsp(&mut h);
    let uri = path.to_str().expect("utf8 path");
    // A request from the pressed cell or from the cursor would jump to
    // line 2.
    h.fake_lsp().set_definition(uri, 1, 1, uri, 2, 0);
    h.fake_lsp().set_definition(uri, 0, 0, uri, 2, 0);
    let area = focused_editor_pane_area(&h);
    let before = focused_primary_offsets(&mut h);

    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Middle),
        area.x + 1,
        area.y + 1,
    ));
    h.settle();
    assert_eq!(
        (
            focused_primary_offsets(&mut h),
            h.stoat.location_picker.is_none()
        ),
        (before, true),
    );
}

#[test]
fn right_click_requests_hover_at_the_clicked_cell() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_file_with_lsp(&mut h);

    let area = focused_editor_pane_area(&h);
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Right),
        area.x + 2,
        area.y + 1,
    ));

    assert_eq!(
        focused_primary_offsets(&mut h),
        (6, 7),
        "hover reads the cursor, which the click moved to the clicked cell"
    );
    assert!(
        h.stoat.pending_hover_request.is_pending(),
        "hover requested"
    );
    assert!(
        h.stoat.editor_drag.is_none(),
        "a right click is not a selection gesture"
    );
}

#[test]
fn middle_click_focuses_the_pane_it_lands_in() {
    let mut h = stoat::test_harness::TestHarness::default();
    open_file_with_lsp(&mut h);
    let left_pane = {
        let ws = h.stoat.active_workspace_mut();
        let left_pane = ws.panes.focus();
        let right_pane = ws.panes.split(stoat::pane::Axis::Vertical);
        ws.panes.set_focus(right_pane);
        ws.panes.pane_mut(left_pane).area = Rect::new(0, 0, 40, 24);
        ws.panes.pane_mut(right_pane).area = Rect::new(40, 0, 40, 24);
        left_pane
    };

    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Middle), 5, 5));

    assert_eq!(
        h.stoat.active_workspace().panes.focus(),
        left_pane,
        "the click focuses the pane under the pointer before dispatching"
    );
}

#[test]
fn editor_mouse_down_below_last_line_lands_on_the_buffer_end() {
    let mut h = stoat::test_harness::TestHarness::default();
    let area = focused_editor_pane_area(&h);
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        area.x,
        area.y + 3,
    ));
    assert_eq!(
        focused_primary_offsets(&mut h),
        (0, 0),
        "a click past the content clamps to the end of the empty scratch"
    );
}

#[test]
fn editor_click_excludes_the_diagnostic_gutter() {
    // The no-gutter path (no render leaves gutter_width zero) is covered by
    // editor_mouse_down_lands_block_cursor_at_clicked_offset above.
    let mut h = stoat::test_harness::TestHarness::default();
    let root = PathBuf::from("/gutter-click");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"abcdef\nghi\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();
    h.seed_diagnostics(
        path,
        vec![lsp_types::Diagnostic {
            range: lsp_types::Range {
                start: lsp_types::Position {
                    line: 0,
                    character: 0,
                },
                end: lsp_types::Position {
                    line: 0,
                    character: 1,
                },
            },
            severity: Some(lsp_types::DiagnosticSeverity::ERROR),
            message: String::new(),
            ..Default::default()
        }],
    );
    h.stoat.render();

    let gutter_w = focused_gutter_width(&h);
    let area = focused_editor_pane_area(&h);
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        area.x + gutter_w + 2,
        area.y,
    ));
    assert_eq!(
        focused_primary_offsets(&mut h),
        (2, 3),
        "the line-number gutter shifts text right, so the click excludes it"
    );
}

#[test]
fn editor_mouse_drag_extends_selection_forward() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_scratch_file(&mut h, "abcdef\nghi");
    let area = focused_editor_pane_area(&h);
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        area.x + 1,
        area.y,
    ));
    h.stoat.update(mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        area.x + 5,
        area.y,
    ));
    assert_eq!(focused_primary_offsets(&mut h), (1, 5));
}

#[test]
fn editor_mouse_drag_extends_selection_backward_reverses() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_scratch_file(&mut h, "abcdef\nghi");
    let area = focused_editor_pane_area(&h);
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        area.x + 5,
        area.y,
    ));
    h.stoat.update(mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        area.x + 1,
        area.y,
    ));
    assert_eq!(focused_primary_offsets(&mut h), (1, 5));
}

#[test]
fn editor_mouse_click_outside_pane_text_is_noop() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_scratch_file(&mut h, "abc");
    let area = focused_editor_pane_area(&h);
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        area.x + area.width + 4,
        area.y,
    ));
    assert!(
        h.stoat.editor_drag.is_none(),
        "click past pane right edge does not arm drag",
    );
}

#[test]
fn editor_mouse_up_clears_drag_state() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_scratch_file(&mut h, "abcdef");
    let area = focused_editor_pane_area(&h);
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        area.x + 2,
        area.y,
    ));
    assert!(h.stoat.editor_drag.is_some());
    h.stoat.update(mouse_event(
        MouseEventKind::Up(MouseButton::Left),
        area.x + 2,
        area.y,
    ));
    assert!(h.stoat.editor_drag.is_none(), "Up clears drag state");
}

#[test]
fn editor_mouse_up_after_drag_writes_selection_to_clipboard() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_scratch_file(&mut h, "hello\nworld");
    let area = focused_editor_pane_area(&h);
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        area.x + 1,
        area.y,
    ));
    h.stoat.update(mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        area.x + 4,
        area.y,
    ));
    h.stoat.update(mouse_event(
        MouseEventKind::Up(MouseButton::Left),
        area.x + 4,
        area.y,
    ));
    assert_eq!(h.fake_clipboard().writes(), vec!["ell"]);
}

/// A terminal in any-motion tracking reports a drag per pointer motion, not
/// per cell, so most of a sweep's events land where the last one did. The
/// one that moves the head paints. The repeats behind it have nothing to
/// show and must not cost a frame. Releasing still copies, which is what
/// says the drag itself was left alone.
#[test]
fn a_repeated_editor_drag_on_the_settled_cell_costs_no_frame() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_scratch_file(&mut h, "hello\nworld");
    let area = focused_editor_pane_area(&h);
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        area.x + 1,
        area.y,
    ));

    let moved = h.stoat.update(mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        area.x + 4,
        area.y,
    ));
    let repeat = h.stoat.update(mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        area.x + 4,
        area.y,
    ));
    h.stoat.update(mouse_event(
        MouseEventKind::Up(MouseButton::Left),
        area.x + 4,
        area.y,
    ));

    assert_eq!(moved, UpdateEffect::Redraw, "the head moved, so repaint");
    assert_eq!(repeat, UpdateEffect::None, "nothing moved, so no repaint");
    assert_eq!(h.fake_clipboard().writes(), vec!["ell"]);
}

#[test]
fn editor_mouse_up_without_drag_skips_clipboard() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_scratch_file(&mut h, "hello\nworld");
    let area = focused_editor_pane_area(&h);
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        area.x + 2,
        area.y,
    ));
    h.stoat.update(mouse_event(
        MouseEventKind::Up(MouseButton::Left),
        area.x + 2,
        area.y,
    ));
    assert!(h.fake_clipboard().writes().is_empty());
}

#[test]
fn editor_mouse_up_with_no_selection_skips_clipboard() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_scratch_file(&mut h, "hello\nworld");
    let area = focused_editor_pane_area(&h);
    h.stoat.update(mouse_event(
        MouseEventKind::Up(MouseButton::Left),
        area.x + 2,
        area.y,
    ));
    assert!(h.fake_clipboard().writes().is_empty());
}

#[test]
fn editor_mouse_up_multi_line_drag_writes_joined_text() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_scratch_file(&mut h, "hello\nworld");
    let area = focused_editor_pane_area(&h);
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        area.x + 2,
        area.y,
    ));
    h.stoat.update(mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        area.x + 2,
        area.y + 1,
    ));
    h.stoat.update(mouse_event(
        MouseEventKind::Up(MouseButton::Left),
        area.x + 2,
        area.y + 1,
    ));
    assert_eq!(h.fake_clipboard().writes(), vec!["llo\nwo"]);
}

#[test]
fn editor_osc52_emit_fires_in_ssh_without_mux() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.fake_env().set("SSH_CONNECTION", "1.2.3.4 22 5.6.7.8 22");
    let _ = open_scratch_file(&mut h, "hello\nworld");
    let area = focused_editor_pane_area(&h);
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        area.x + 1,
        area.y,
    ));
    h.stoat.update(mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        area.x + 4,
        area.y,
    ));
    h.stoat.update(mouse_event(
        MouseEventKind::Up(MouseButton::Left),
        area.x + 4,
        area.y,
    ));
    assert_eq!(h.fake_clipboard().writes(), vec!["ell"]);
    assert_eq!(h.fake_clipboard().osc52_emits(), vec!["ell"]);
}

#[test]
fn editor_osc52_emit_skipped_locally() {
    let mut h = stoat::test_harness::TestHarness::default();
    let _ = open_scratch_file(&mut h, "hello\nworld");
    let area = focused_editor_pane_area(&h);
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        area.x + 1,
        area.y,
    ));
    h.stoat.update(mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        area.x + 4,
        area.y,
    ));
    h.stoat.update(mouse_event(
        MouseEventKind::Up(MouseButton::Left),
        area.x + 4,
        area.y,
    ));
    assert_eq!(h.fake_clipboard().writes(), vec!["ell"]);
    assert!(h.fake_clipboard().osc52_emits().is_empty());
}

#[test]
fn agent_event_drives_owning_workspace_status() {
    let mut h = stoat::test_harness::TestHarness::default();
    let uid = h.stoat.active_workspace().uid;

    let effect = h.stoat.handle_agent_event(AgentEvent {
        uid,
        event: AgentHookEvent::PreToolUse {
            tool: "Bash".into(),
        },
    });

    assert_eq!(effect, UpdateEffect::Redraw);
    let label = h
        .stoat
        .active_workspace()
        .agent
        .as_ref()
        .and_then(|status| status.badge())
        .map(|badge| badge.label);
    assert_eq!(label, Some("claude \u{b7} Bash".to_string()));
}

#[test]
fn agent_event_for_unknown_session_is_ignored() {
    let mut h = stoat::test_harness::TestHarness::default();

    let effect = h.stoat.handle_agent_event(AgentEvent {
        uid: WorkspaceUid(0xdead_beef),
        event: AgentHookEvent::SessionStart,
    });

    assert_eq!(effect, UpdateEffect::None);
    assert!(h.stoat.active_workspace().agent.is_none());
}

/// Send `expr` as an `act` request, and return the effect and the reply.
fn act(h: &mut stoat::test_harness::TestHarness, expr: &str) -> (UpdateEffect, Value) {
    let uid = h.stoat.active_workspace().uid;
    let (reply, mut replies) = oneshot::channel();
    let effect = h.stoat.handle_agent_control(AgentControl::Act {
        uid,
        expr: expr.to_string(),
        reply,
    });
    (effect, replies.try_recv().expect("an act reply"))
}

#[test]
fn act_runs_a_named_action() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("abc\ndef\n");

    let (effect, reply) = act(&mut h, "MoveDown");

    let uid = h.stoat.active_workspace().uid;
    let report = stoat::session_report::selection(&h.stoat, uid, false);
    assert_eq!(
        (effect, reply, &report["selections"][0]["cursor"]),
        (
            UpdateEffect::Redraw,
            json!({ "reply": "act", "action": "MoveDown" }),
            &json!({ "line": 2, "col": 1 }),
        ),
    );
}

#[test]
fn act_passes_arguments() {
    let mut h = stoat::test_harness::TestHarness::default();

    let (_, reply) = act(&mut h, "SetMode(\"insert\")");

    assert_eq!(
        (reply, h.stoat.focused_mode()),
        (json!({ "reply": "act", "action": "SetMode" }), "insert"),
    );
}

#[test]
fn act_rejects_an_unknown_action() {
    let mut h = stoat::test_harness::TestHarness::default();

    assert_eq!(
        act(&mut h, "NoSuchAction"),
        (
            UpdateEffect::None,
            json!({ "error": "unknown action `NoSuchAction`" }),
        ),
    );
}

#[test]
fn keys_type_into_the_focused_buffer() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = open_scratch_file(&mut h, "\n");
    let uid = h.stoat.active_workspace().uid;
    let (reply, mut replies) = oneshot::channel();

    let effect = h.stoat.handle_agent_control(AgentControl::Keys {
        uid,
        steps: input_parse::parse_input_sequence("ihel<Wait:50>lo<Esc>").expect("parse"),
        reply,
    });

    assert_eq!(
        (
            effect,
            replies.try_recv().expect("a keys reply"),
            h.buffer_text_at(&path),
            h.stoat.focused_mode(),
        ),
        (
            UpdateEffect::Redraw,
            json!({ "reply": "keys", "count": 7 }),
            "hello\n".to_string(),
            "normal",
        ),
    );
}

/// Register a view watcher on the active session as connection `client`, and
/// return the receiver its views arrive on.
fn view_watcher(h: &mut stoat::test_harness::TestHarness, client: u64) -> UnboundedReceiver<Value> {
    let uid = h.stoat.active_workspace().uid;
    let (tx, views) = tokio::sync::mpsc::unbounded_channel();
    h.stoat
        .handle_agent_control(AgentControl::Watch { uid, client, tx });
    views
}

#[test]
fn a_watcher_gets_the_view_once_and_then_only_on_change() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("abc\ndef\n");
    let mut views = view_watcher(&mut h, 1);
    let first = views.try_recv().expect("the view at registration");

    h.type_keys("j");
    h.settle();
    h.stoat.notify_view_watchers();
    let moved = views.try_recv().expect("the view after the move");
    h.stoat.notify_view_watchers();

    let cursor = |view: &Value| view["selection"]["selections"][0]["cursor"].clone();
    assert_eq!(
        (cursor(&first), cursor(&moved), views.try_recv()),
        (
            json!({ "line": 1, "col": 1 }),
            json!({ "line": 2, "col": 1 }),
            Err(TryRecvError::Empty),
        ),
    );
}

#[test]
fn a_gone_client_is_no_longer_a_watcher() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("abc\ndef\n");
    let _left = view_watcher(&mut h, 1);
    drop(view_watcher(&mut h, 2));
    let _kept = view_watcher(&mut h, 3);
    let uid = h.stoat.active_workspace().uid;

    h.stoat
        .handle_agent_control(AgentControl::ClientGone { uid, client: 1 });
    h.type_keys("j");
    h.stoat.notify_view_watchers();

    let clients: Vec<u64> = h.stoat.view_watchers.iter().map(|w| w.client).collect();
    assert_eq!(
        clients,
        [3],
        "the watcher that left and the one whose send failed go"
    );
}

fn open_agent_editor(
    h: &mut stoat::test_harness::TestHarness,
) -> (BufferId, UnboundedReceiver<BridgeOutcome>) {
    open_agent_editor_from(h, 0)
}

/// Open the bridge file the way connection `client` asks for it.
fn open_agent_editor_from(
    h: &mut stoat::test_harness::TestHarness,
    client: u64,
) -> (BufferId, UnboundedReceiver<BridgeOutcome>) {
    let root = PathBuf::from("/bridge");
    let path = root.join("msg.txt");
    h.fake_fs().insert_file(&path, b"draft\n");
    h.stoat.active_workspace_mut().git_root = root;
    let uid = h.stoat.active_workspace().uid;

    let (done_tx, done_rx) = tokio::sync::mpsc::unbounded_channel();
    let effect = h.stoat.handle_agent_control(AgentControl::Open {
        uid,
        client,
        term: None,
        paths: vec![path],
        split: true,
        hold: Some(done_tx),
        done: oneshot::channel().0,
    });
    h.settle();

    assert_eq!(effect, UpdateEffect::Redraw);
    let buffer_id = app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;
    (buffer_id, done_rx)
}

#[test]
fn agent_open_editor_waiter_fires_on_buffer_close() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (buffer_id, mut done_rx) = open_agent_editor(&mut h);

    assert!(
        h.stoat
            .active_workspace()
            .editor_bridge_waiters
            .contains_key(&buffer_id),
        "a waiter is registered for the opened buffer",
    );
    assert_eq!(
        done_rx.try_recv(),
        Err(TryRecvError::Empty),
        "waiter not fired before close"
    );

    assert_eq!(
        action_handlers::dispatch(&mut h.stoat, &stoat_action::CloseBuffer),
        UpdateEffect::Redraw
    );

    assert_eq!(
        done_rx.try_recv(),
        Ok(BridgeOutcome::Closed),
        "closing the buffer fires the waiter"
    );
    assert!(
        !h.stoat
            .active_workspace()
            .editor_bridge_waiters
            .contains_key(&buffer_id),
        "the fired waiter is removed",
    );
}

#[test]
fn agent_open_editor_waiter_fires_on_pane_close() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (_buffer_id, mut done_rx) = open_agent_editor(&mut h);

    action_handlers::dispatch(&mut h.stoat, &stoat_action::ClosePane);

    assert_eq!(
        done_rx.try_recv(),
        Ok(BridgeOutcome::Closed),
        "closing the pane fires the waiter"
    );
}

/// A bridge file that reads on the blocking pool holds the agent from the
/// start. The buffer the read installs as releases the agent when it closes.
#[test]
fn agent_open_editor_waits_for_a_file_read_on_the_pool() {
    let mut h = stoat::test_harness::TestHarness::default();
    let root = PathBuf::from("/bridge");
    let path = root.join("big.txt");
    h.fake_fs().insert_file(&path, vec![b'x'; (1 << 20) + 16]);
    h.stoat.active_workspace_mut().git_root = root;
    let uid = h.stoat.active_workspace().uid;

    let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel();
    let effect = h.stoat.handle_agent_control(AgentControl::Open {
        uid,
        client: 0,
        term: None,
        paths: vec![path],
        split: true,
        hold: Some(done_tx),
        done: oneshot::channel().0,
    });
    let opened = (effect, done_rx.try_recv());

    h.settle();
    stoat::buffer_lifecycle::install_pending_opens(&mut h.stoat);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::CloseBuffer);

    assert_eq!(
        (opened, done_rx.try_recv()),
        (
            (UpdateEffect::Redraw, Err(TryRecvError::Empty)),
            Ok(BridgeOutcome::Closed),
        ),
    );
}

#[test]
fn a_second_request_for_a_held_buffer_keeps_the_first_waiting() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (_, mut first) = open_agent_editor(&mut h);
    let (_, mut second) = open_agent_editor(&mut h);
    assert_eq!(
        first.try_recv(),
        Err(TryRecvError::Empty),
        "the second request leaves the first parked"
    );

    action_handlers::dispatch(&mut h.stoat, &stoat_action::CloseBuffer);

    assert_eq!(
        [first.try_recv(), second.try_recv()],
        [Ok(BridgeOutcome::Closed); 2]
    );
}

/// An agent request that enters another workspace closes the palette of the
/// workspace it leaves, drops the drags in progress, and saves that workspace.
/// Editor keys repeat across workspaces, so a palette left open disposes the
/// entered workspace's editor under its input's key on Escape.
#[test]
fn an_agent_switch_closes_the_palette_and_saves_the_workspace_left() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.persistence_disabled = false;
    h.seed_focused_buffer("edited\n");
    let launch = h.stoat.active_workspace;
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCommandPalette);
    let key = h
        .stoat
        .command_palette
        .as_ref()
        .expect("palette")
        .input
        .editor_id;

    let second = h.create_workspace();
    {
        let (executor, redraw) = (h.stoat.executor.clone(), h.stoat.redraw_notify.clone());
        let ws = &mut h.stoat.workspaces[second];
        while !ws.editors.contains_key(key) && ws.editors.len() < 8 {
            let (buffer_id, buffer) = ws.buffers.new_scratch();
            let editor = EditorState::new(buffer_id, buffer, executor.clone(), redraw.clone());
            ws.editors.insert(editor);
        }
        assert!(
            ws.editors.contains_key(key),
            "the second workspace holds the key"
        );
    }
    h.stoat.editor_drag = Some((key, BufferId::new(1), true));
    h.stoat.terminal_drag = Some((TermId::default(), true));

    open_agent_editor_in(&mut h, second);
    let drags = (h.stoat.editor_drag, h.stoat.terminal_drag);
    h.type_keys("escape");

    assert_eq!(
        (
            h.stoat.active_workspace,
            h.stoat.command_palette.is_none(),
            drags,
            h.stoat.workspaces[second].editors.contains_key(key),
            h.stoat.workspaces[launch].editors.contains_key(key),
            h.stoat.pending_workspace_saves.contains_key(&launch),
        ),
        (second, true, (None, None), true, false, true),
    );
}

/// An agent switch closes the Run Block of the workspace it leaves. The
/// block's running Cmd goes to the Job Tray there and runs on, and no Run
/// pane opens.
#[test]
fn an_agent_switch_moves_a_running_block_to_the_tray() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat
        .reload_user_config(r#"command hello { run = shell("echo hi"); }"#);
    let launch = h.stoat.active_workspace;
    let session = Arc::new(stoat::host::FakeTerminalSession::new());
    h.fake_terminal_host().push_session(session.clone());
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCommandPalette);
    h.type_text("hello");
    h.type_keys("enter");
    let cmd = h.stoat.run_block_cmd().expect("a Run Block");
    let second = h.create_workspace();

    open_agent_editor_in(&mut h, second);

    let left = &h.stoat.workspaces[launch];
    let stacked: Vec<CmdId> = left
        .runs
        .values()
        .flat_map(|run| run.blocks.clone())
        .collect();
    assert_eq!(
        (
            h.stoat.active_workspace,
            h.stoat.command_palette.is_none(),
            left.jobs.clone(),
            stacked,
            session.was_killed(),
        ),
        (second, true, vec![cmd], Vec::new(), false),
    );
}

/// A request into the active workspace leaves an open palette as it is, since
/// the palette's input belongs to that same workspace.
#[test]
fn an_agent_request_into_the_active_workspace_keeps_its_palette() {
    let mut h = stoat::test_harness::TestHarness::default();
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCommandPalette);
    let active = h.stoat.active_workspace;

    open_agent_editor_in(&mut h, active);

    assert!(h.stoat.command_palette.is_some(), "the palette stays open");
}

/// Send an agent's request to open a seeded file into workspace `ws`.
///
/// The request finds its workspace by uid, and workspaces made while the test
/// clock stands still share one, so `ws` takes a uid of its own first.
fn open_agent_editor_in(h: &mut stoat::test_harness::TestHarness, ws: WorkspaceId) {
    let root = PathBuf::from("/bridge");
    let path = root.join("msg.txt");
    h.fake_fs().insert_file(&path, b"draft\n");
    let uid = WorkspaceUid(0xbeef);
    h.stoat.workspaces[ws].git_root = root;
    h.stoat.workspaces[ws].uid = uid;

    let (hold, _) = tokio::sync::mpsc::unbounded_channel();
    let effect = h.stoat.handle_agent_control(AgentControl::Open {
        uid,
        client: 0,
        term: None,
        paths: vec![path],
        split: true,
        hold: Some(hold),
        done: oneshot::channel().0,
    });
    assert_eq!(effect, UpdateEffect::Redraw, "the request opens its file");
}

#[test]
fn a_gone_client_leaves_the_other_waiters_parked() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (_, mut first) = open_agent_editor_from(&mut h, 1);
    let (_, mut second) = open_agent_editor_from(&mut h, 2);
    let uid = h.stoat.active_workspace().uid;

    let effect = h
        .stoat
        .handle_agent_control(AgentControl::ClientGone { uid, client: 1 });

    assert_eq!(effect, UpdateEffect::Redraw);
    assert_eq!(
        [first.try_recv(), second.try_recv()],
        [Err(TryRecvError::Disconnected), Err(TryRecvError::Empty)],
        "only the gone client's waiter drops"
    );

    action_handlers::dispatch(&mut h.stoat, &stoat_action::CloseBuffer);
    assert_eq!(second.try_recv(), Ok(BridgeOutcome::Closed));
}

#[test]
fn a_quit_keeps_a_buffer_whose_client_left() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (buffer_id, _done_rx) = open_agent_editor_from(&mut h, 1);
    let (home, uid) = (h.stoat.active_workspace, h.stoat.active_workspace().uid);
    let away = h.create_workspace();
    h.set_active_workspace(away);

    h.stoat
        .handle_agent_control(AgentControl::ClientGone { uid, client: 1 });
    assert_eq!(
        h.stoat.active_workspace, away,
        "a gone client switches no workspace"
    );

    h.set_active_workspace(home);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Quit);
    assert!(
        h.stoat.active_workspace().buffers.get(buffer_id).is_some(),
        "a buffer no command waits on stays open after a quit"
    );
}

#[test]
fn a_bridged_buffer_two_panes_show_waits_for_the_last_of_them() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (buffer_id, mut done_rx) = open_agent_editor(&mut h);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    let showing: Vec<PaneId> = {
        let ws = h.stoat.active_workspace();
        ws.panes
            .split_pane_ids()
            .into_iter()
            .filter(|&pane| match ws.panes.pane(pane).view {
                View::Editor(id) => ws.editors.get(id).is_some_and(|e| e.buffer_id == buffer_id),
                _ => false,
            })
            .collect()
    };
    assert_eq!(showing.len(), 2, "the split shows the bridged buffer too");

    action_handlers::close_pane_by_id(&mut h.stoat, showing[0]);
    let after_first = done_rx.try_recv();
    action_handlers::close_pane_by_id(&mut h.stoat, showing[1]);

    assert_eq!(
        [after_first, done_rx.try_recv()],
        [Err(TryRecvError::Empty), Ok(BridgeOutcome::Closed)],
    );
}

#[test]
fn a_dirty_bridged_buffer_reports_it_abandoned() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (_, mut done_rx) = open_agent_editor(&mut h);
    h.type_keys("i x <esc>");

    action_handlers::dispatch(&mut h.stoat, &stoat_action::ClosePane);

    assert_eq!(done_rx.try_recv(), Ok(BridgeOutcome::Abandoned));
}

#[test]
fn a_quit_closes_a_clean_bridged_buffer() {
    quit_on_a_bridged_buffer("", (Ok(BridgeOutcome::Closed), false));
}

#[test]
fn a_quit_keeps_a_dirty_bridged_buffer() {
    quit_on_a_bridged_buffer("i x <esc>", (Ok(BridgeOutcome::Abandoned), true));
}

/// Type `keys` into a bridged buffer and quit its pane, then assert the outcome
/// its waiter got and whether the buffer stays open.
fn quit_on_a_bridged_buffer(keys: &str, expected: (Result<BridgeOutcome, TryRecvError>, bool)) {
    let mut h = stoat::test_harness::TestHarness::default();
    let (buffer_id, mut done_rx) = open_agent_editor(&mut h);
    h.type_keys(keys);

    action_handlers::dispatch(&mut h.stoat, &stoat_action::Quit);

    let open = h.stoat.active_workspace().buffers.get(buffer_id).is_some();
    assert_eq!((done_rx.try_recv(), open), expected);
}

/// A quit that empties an Extended Window's only pane closes the clean
/// bridged buffer it showed, as a quit that closes a pane does.
#[test]
fn a_quit_that_empties_a_window_closes_a_clean_bridged_buffer() {
    let mut h = stoat::test_harness::TestHarness::default();
    with_extended_windows(&mut h.stoat);
    let (buffer_id, mut done_rx) = open_agent_editor(&mut h);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::DetachPane);

    let effect = action_handlers::dispatch(&mut h.stoat, &stoat_action::Quit);

    let open = h.stoat.active_workspace().buffers.get(buffer_id).is_some();
    assert_eq!(
        (effect, done_rx.try_recv(), open),
        (UpdateEffect::Redraw, Ok(BridgeOutcome::Closed), false),
    );
}

/// The whole point of the emission: an image pane on a capable terminal
/// puts the file's pixels on the wire and asks for them to be drawn.
#[test]
fn an_image_pane_transmits_its_file_and_places_it() {
    use std::io::Cursor;
    use stoat_action::OpenFile;
    use stoatty_protocol::{
        command::{Command, decode_stream},
        kitty::Action,
    };

    let mut h = stoat::test_harness::TestHarness::with_size(40, 12);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty = true;
    h.stoat.stoatty_protocol = 2;
    h.stoat.surface.cell_pixels = Some((8, 16));

    let png = {
        let buffer = image::RgbaImage::from_pixel(32, 32, image::Rgba([1, 2, 3, 255]));
        let mut out = Cursor::new(Vec::new());
        buffer
            .write_to(&mut out, image::ImageFormat::Png)
            .expect("encode png");
        out.into_inner()
    };
    h.fake_fs().insert_file("/repo/pic.png", png);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");
    action_handlers::dispatch(
        &mut h.stoat,
        &OpenFile {
            path: PathBuf::from("/repo/pic.png"),
        },
    );
    h.settle();

    // The first pass starts the read; the second finds it done and sends.
    stoat::image_emit::emit_images(&mut h.stoat);
    h.settle();
    stoat::image_emit::emit_images(&mut h.stoat);

    let sent: Vec<u8> = std::iter::from_fn(|| rx.try_recv().ok())
        .flatten()
        .collect();
    let actions: Vec<Action> = decode_stream(&sent)
        .into_iter()
        .filter_map(|command| match command {
            Command::Kitty(frame) => Some(frame.control.action),
            _ => None,
        })
        .collect();

    assert_eq!(
        actions,
        [Action::Transmit, Action::Delete, Action::Put],
        "the pixels go out once, then the placement is cleared and set",
    );
}

/// The terminal scales what it holds down to the placement, so a photo
/// transmitted at its own size costs a decode, an encode, the wire, and a
/// texture for pixels nobody sees. stoatty refuses a decode past 64 MiB
/// outright, so a large enough photo would show nothing after all of it.
#[test]
fn an_image_larger_than_its_pane_transmits_at_the_pane_size() {
    use std::io::Cursor;
    use stoat_action::OpenFile;

    let mut h = stoat::test_harness::TestHarness::with_size(40, 12);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty = true;
    h.stoat.stoatty_protocol = 2;
    h.stoat.surface.cell_pixels = Some((8, 16));

    let png = {
        let buffer = image::RgbaImage::from_pixel(3200, 3200, image::Rgba([1, 2, 3, 255]));
        let mut out = Cursor::new(Vec::new());
        buffer
            .write_to(&mut out, image::ImageFormat::Png)
            .expect("encode png");
        out.into_inner()
    };
    h.fake_fs().insert_file("/repo/big.png", png);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");
    action_handlers::dispatch(
        &mut h.stoat,
        &OpenFile {
            path: PathBuf::from("/repo/big.png"),
        },
    );
    h.settle();

    stoat::image_emit::emit_images(&mut h.stoat);
    h.settle();
    stoat::image_emit::emit_images(&mut h.stoat);

    let rect = image_pane_content(&h);
    let sent: Vec<u8> = std::iter::from_fn(|| rx.try_recv().ok())
        .flatten()
        .collect();
    assert_eq!(
        transmitted_size(&sent),
        Some((u32::from(rect.height) * 16, u32::from(rect.height) * 16)),
        "a square source is scaled to the shorter side of the pane's box",
    );
}

/// A pane grown past what was sent has to read again, since the terminal
/// can only scale down the pixels it holds. The fresh transmission takes a
/// new id, and the batch that places it frees the old one, so no frame in
/// between shows nothing.
#[test]
fn a_grown_image_pane_transmits_again_and_frees_the_old_pixels() {
    use std::io::Cursor;
    use stoat_action::OpenFile;
    use stoatty_protocol::{
        command::{Command, decode_stream},
        kitty::Action,
    };

    let mut h = stoat::test_harness::TestHarness::with_size(20, 8);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty = true;
    h.stoat.stoatty_protocol = 2;
    h.stoat.surface.cell_pixels = Some((8, 16));

    let png = {
        let buffer = image::RgbaImage::from_pixel(3200, 3200, image::Rgba([1, 2, 3, 255]));
        let mut out = Cursor::new(Vec::new());
        buffer
            .write_to(&mut out, image::ImageFormat::Png)
            .expect("encode png");
        out.into_inner()
    };
    h.fake_fs().insert_file("/repo/big.png", png);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");
    action_handlers::dispatch(
        &mut h.stoat,
        &OpenFile {
            path: PathBuf::from("/repo/big.png"),
        },
    );
    h.settle();

    stoat::image_emit::emit_images(&mut h.stoat);
    h.settle();
    stoat::image_emit::emit_images(&mut h.stoat);
    let small = image_pane_content(&h);
    while rx.try_recv().is_ok() {}

    h.resize(60, 30);
    stoat::image_emit::emit_images(&mut h.stoat);
    h.settle();
    stoat::image_emit::emit_images(&mut h.stoat);

    let grown = image_pane_content(&h);
    assert!(
        grown.height > small.height,
        "the pane has to grow for this to measure anything",
    );

    let sent: Vec<u8> = std::iter::from_fn(|| rx.try_recv().ok())
        .flatten()
        .collect();
    // A chunked transmission's continuations carry the payload and no id,
    // so the frame naming an id is the one that names the action too.
    let actions: Vec<(Action, u32, bool)> = decode_stream(&sent)
        .into_iter()
        .filter_map(|command| match command {
            Command::Kitty(frame) if frame.control.id != 0 => Some((
                frame.control.action,
                frame.control.id,
                frame.control.delete.free_data,
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        actions,
        [
            (Action::Transmit, 2, false),
            (Action::Delete, 1, true),
            (Action::Delete, 2, false),
            (Action::Put, 2, false),
        ],
        "the larger pixels go out, the old ones are freed, and the new id is placed",
    );
    assert_eq!(
        transmitted_size(&sent),
        Some((u32::from(grown.height) * 16, u32::from(grown.height) * 16)),
        "at the grown pane's size",
    );
}

/// A pane that stops showing an image has its pixels freed along with the
/// placement, so reopening the file has to send them again. Placing the id
/// the terminal freed would show nothing at all.
#[test]
fn an_image_reopened_after_its_pane_moved_on_transmits_again() {
    use std::io::Cursor;
    use stoat_action::OpenFile;
    use stoatty_protocol::{
        command::{Command, decode_stream},
        kitty::Action,
    };

    let mut h = stoat::test_harness::TestHarness::with_size(40, 12);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty = true;
    h.stoat.stoatty_protocol = 2;
    h.stoat.surface.cell_pixels = Some((8, 16));

    let png = {
        let buffer = image::RgbaImage::from_pixel(32, 32, image::Rgba([1, 2, 3, 255]));
        let mut out = Cursor::new(Vec::new());
        buffer
            .write_to(&mut out, image::ImageFormat::Png)
            .expect("encode png");
        out.into_inner()
    };
    h.fake_fs().insert_file("/repo/pic.png", png);
    h.fake_fs().insert_file("/repo/a.txt", b"text");
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");

    let open = |h: &mut stoat::test_harness::TestHarness, name: &str| {
        action_handlers::dispatch(
            &mut h.stoat,
            &OpenFile {
                path: PathBuf::from(format!("/repo/{name}")),
            },
        );
        h.settle();
        stoat::image_emit::emit_images(&mut h.stoat);
        h.settle();
        stoat::image_emit::emit_images(&mut h.stoat);
    };

    open(&mut h, "pic.png");
    open(&mut h, "a.txt");
    while rx.try_recv().is_ok() {}
    open(&mut h, "pic.png");

    let sent: Vec<u8> = std::iter::from_fn(|| rx.try_recv().ok())
        .flatten()
        .collect();
    let transmits: Vec<u32> = decode_stream(&sent)
        .into_iter()
        .filter_map(|command| match command {
            Command::Kitty(frame)
                if frame.control.id != 0 && frame.control.action == Action::Transmit =>
            {
                Some(frame.control.id)
            },
            _ => None,
        })
        .collect();
    assert_eq!(
        transmits,
        vec![2],
        "the reopened file sends its pixels again, under a fresh id",
    );
}

/// The content rectangle of the one image pane on screen, which is what an
/// image is fitted into.
fn image_pane_content(h: &stoat::test_harness::TestHarness) -> Rect {
    h.stoat
        .active_workspace()
        .panes
        .split_panes()
        .find_map(|(_, pane)| matches!(pane.view, View::Image { .. }).then(|| pane.area))
        .expect("an image pane")
}

/// The pixel size of the image a batch transmitted, read from the PNG the
/// graphics frames carry.
fn transmitted_size(batch: &[u8]) -> Option<(u32, u32)> {
    use base64::Engine;
    use std::io::Cursor;
    use stoatty_protocol::command::{Command, decode_stream};

    let payload: Vec<u8> = decode_stream(batch)
        .into_iter()
        .filter_map(|command| match command {
            Command::Kitty(frame) => Some(frame.payload),
            _ => None,
        })
        .flatten()
        .collect();
    let png = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .ok()?;

    image::ImageReader::new(Cursor::new(&png))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
}

/// Install a passthrough link on `stoat` and hand back the two ends a test
/// inspects: the slot the input thread reads, and the control lane the UI
/// thread drains.
fn install_passthrough(
    stoat: &mut Stoat,
) -> (Arc<ssh::PassthroughSlot>, UnboundedReceiver<ssh::UiControl>) {
    let (slot, ack_rx) = ssh::PassthroughSlot::new();
    let (ui_tx, ui_rx) = tokio::sync::mpsc::unbounded_channel();
    stoat.set_passthrough_link(ssh::PassthroughLink {
        slot: slot.clone(),
        ui_tx,
        ack_rx,
    });
    (slot, ui_rx)
}

fn pool_region(pool: u32) -> PoolRegionCommand {
    PoolRegionCommand {
        pool,
        top: 0,
        left: 0,
        width: 40,
        height: 10,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    }
}

/// A `:ssh` hands the terminal to a remote stoat, so everything this
/// session declared has to be retired first and the claim on the zoom combo
/// dropped. The remote drives the same terminal, and nothing tells it what
/// is already there.
#[test]
fn connect_retires_the_terminal_state_and_arms_the_slot() {
    use stoatty_protocol::command::{Command, PoolDropCommand};

    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    h.stoat.stoatty = true;
    h.stoat.zoom_claimed = true;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let (slot, mut ui_rx) = install_passthrough(&mut h.stoat);

    let mut declared = Vec::new();
    stoat_widgets::pool::emit_into(
        &mut declared,
        &mut h.stoat.surface.ledger.smooth_scroll,
        pool_region(7),
        0.0,
        0,
        false,
        |_| Vec::new(),
    );
    while rx.try_recv().is_ok() {}

    assert_eq!(
        ssh_session::connect(&mut h.stoat, ssh::Transport::Ssh, Some("somewhere"), &[]),
        UpdateEffect::None,
    );

    let sent = stoat::test_fixture::drain_apc(&mut rx);
    assert!(
        sent.contains(&Command::PoolDrop(PoolDropCommand { pool: 7 })),
        "the declared pool is retired: {sent:?}",
    );
    assert!(sent.contains(&Command::Reset), "and the scene is reset");
    assert!(
        sent.iter()
            .any(|cmd| matches!(cmd, Command::ZoomCapture { on: false, .. })),
        "and the zoom claim is released",
    );
    assert!(
        matches!(h.stoat.passthrough, Some(ssh::Passthrough::Pending { .. })),
        "the session is armed and waiting for the input thread's ack",
    );
    assert!(
        matches!(slot.state(), ssh::SlotState::Pending),
        "and the input thread is told to stop parsing fd 0",
    );
    assert!(
        matches!(ui_rx.try_recv(), Ok(ssh::UiControl::HandOver)),
        "and the UI thread takes the keyboard flags off for the remote",
    );
}

/// An Extended Window lives in a window of this process that the remote
/// knows nothing about, so the handoff refuses while one is open.
#[test]
fn connect_refuses_while_an_extended_window_is_open() {
    let mut h = stoat::test_harness::TestHarness::default();
    install_passthrough(&mut h.stoat);
    h.stoat.windows.open("w2".to_owned());

    let effect = ssh_session::connect(&mut h.stoat, ssh::Transport::Ssh, Some("somewhere"), &[]);
    assert_eq!(
        (
            effect,
            h.stoat.passthrough.is_none(),
            h.stoat.pending_message.clone()
        ),
        (
            UpdateEffect::Redraw,
            true,
            Some("close extended windows before :ssh".to_owned())
        ),
    );
}

/// The whole run, from the ack the spawn waits for to the exit report.
#[test]
fn a_remote_session_spawns_pipes_its_output_and_reports_its_exit() {
    let mut h = stoat::test_harness::TestHarness::default();
    let fake = Arc::new(stoat::host::FakeTerminalSession::new());
    let host = Arc::new(stoat::host::FakeTerminalHost::new(fake));
    h.stoat.terminal_host = host.clone();
    h.allow_host_swap();
    let (slot, mut ui_rx) = install_passthrough(&mut h.stoat);
    h.stoat.settings.ssh_program = Some("/opt/stoat".to_owned());

    ssh_session::connect(
        &mut h.stoat,
        ssh::Transport::Ssh,
        Some("box"),
        &["~/proj".to_owned()],
    );
    assert_eq!(
        h.stoat.active_workspace().remote,
        Some(ssh::RemoteTarget {
            transport: ssh::Transport::Ssh,
            host: "box".to_owned(),
            args: vec!["~/proj".to_owned()],
        }),
        "the workspace records where its window went",
    );
    assert!(
        matches!(ui_rx.try_recv(), Ok(ssh::UiControl::HandOver)),
        "the keyboard flags come off before the remote starts",
    );
    assert_eq!(ssh_session::spawn_armed(&mut h.stoat), UpdateEffect::None);

    let spawns = host.spawns();
    assert_eq!(spawns.len(), 1, "one ssh process");
    assert_eq!(spawns[0].program, "ssh");
    assert_eq!(
        spawns[0].args,
        vec![
            "-e",
            "none",
            "-t",
            "box",
            &format!(
                "/opt/stoat --attachable {} ~/proj",
                h.stoat.active_workspace().uid
            ),
        ],
        "the remote runs attachable under a PTY with the escape off",
    );
    assert_eq!(
        (spawns[0].width, spawns[0].rows),
        (h.stoat.size().width, h.stoat.size().height),
        "and the remote opens at this window's size",
    );
    assert!(
        matches!(slot.state(), ssh::SlotState::Active(_)),
        "fd 0 now feeds the session",
    );

    h.stoat.handle_pty_notification(PtyNotification::SshOutput {
        data: b"ssh: connect refused\r\n".to_vec(),
    });
    assert!(
        matches!(ui_rx.try_recv(), Ok(ssh::UiControl::Raw(bytes)) if bytes == b"ssh: connect refused\r\n"),
        "remote output reaches stdout untouched",
    );

    // A key pressed while the remote owns the keyboard was parsed out of
    // the byte stream before the switch and belongs to nobody now.
    assert_eq!(
        h.stoat.update(Event::Key(KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::NONE
        ))),
        UpdateEffect::None,
    );

    assert_eq!(
        h.stoat.handle_pty_notification(PtyNotification::SshExited {
            exit_status: Some(255)
        }),
        UpdateEffect::Redraw,
    );
    assert!(h.stoat.passthrough.is_none(), "the session is over");
    assert!(
        matches!(slot.state(), ssh::SlotState::Idle),
        "and fd 0 feeds the editor again",
    );
    assert!(
        matches!(ui_rx.try_recv(), Ok(ssh::UiControl::Resume)),
        "the UI thread is told to take the screen back",
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("ssh exited (255): ssh: connect refused"),
        "and the error the remote printed inside the alternate screen survives",
    );
    assert_eq!(
        h.stoat.active_workspace().remote,
        Some(ssh::RemoteTarget {
            transport: ssh::Transport::Ssh,
            host: "box".to_owned(),
            args: vec!["~/proj".to_owned()],
        }),
        "and a dropped link keeps the target for the next reopen",
    );
}

/// A spawn that fails leaves no session, and the UI thread takes the screen
/// back, which puts the keyboard flags back on.
#[test]
fn a_failed_spawn_gives_the_screen_back() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (slot, mut ui_rx) = install_passthrough(&mut h.stoat);
    h.fake_terminal_host()
        .fail_next_spawn(io::ErrorKind::NotFound);

    ssh_session::connect(&mut h.stoat, ssh::Transport::Ssh, Some("box"), &[]);
    assert_eq!(ssh_session::spawn_armed(&mut h.stoat), UpdateEffect::Redraw);

    assert!(h.stoat.passthrough.is_none(), "no session runs");
    assert!(
        matches!(slot.state(), ssh::SlotState::Idle),
        "and fd 0 feeds the editor again",
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("ssh failed to start: entity not found"),
    );
    let controls: Vec<_> = std::iter::from_fn(|| ui_rx.try_recv().ok()).collect();
    assert!(
        matches!(
            controls.as_slice(),
            [ssh::UiControl::HandOver, ssh::UiControl::Resume]
        ),
        "the flags come off for the remote and go back on with the screen",
    );
}

/// The user closing the remote editor is the one ending that means the
/// window belongs here again, so nothing is left to reconnect to.
#[test]
fn a_clean_remote_exit_clears_the_workspace_target() {
    let mut h = stoat::test_harness::TestHarness::default();
    let fake = Arc::new(stoat::host::FakeTerminalSession::new());
    let host = Arc::new(stoat::host::FakeTerminalHost::new(fake));
    h.stoat.terminal_host = host;
    h.allow_host_swap();
    install_passthrough(&mut h.stoat);

    ssh_session::connect(&mut h.stoat, ssh::Transport::Ssh, Some("box"), &[]);
    ssh_session::spawn_armed(&mut h.stoat);
    assert!(h.stoat.active_workspace().remote.is_some());

    h.stoat.handle_pty_notification(PtyNotification::SshExited {
        exit_status: Some(0),
    });
    assert_eq!(h.stoat.active_workspace().remote, None);
}

/// mosh takes the remote command as separate argv entries and disables its
/// escape key through the environment, so the same handoff spawns a
/// differently shaped process.
#[test]
fn a_mosh_session_spawns_with_the_server_flag_and_the_escape_key_off() {
    let mut h = stoat::test_harness::TestHarness::default();
    let fake = Arc::new(stoat::host::FakeTerminalSession::new());
    let host = Arc::new(stoat::host::FakeTerminalHost::new(fake));
    h.stoat.terminal_host = host.clone();
    h.allow_host_swap();
    install_passthrough(&mut h.stoat);
    h.stoat.settings.ssh_program = Some("/opt/stoat".to_owned());
    h.stoat.settings.mosh_server = Some("/opt/mosh-server".to_owned());

    ssh_session::connect(
        &mut h.stoat,
        ssh::Transport::Mosh,
        Some("box"),
        &["~/proj".to_owned()],
    );
    assert_eq!(ssh_session::spawn_armed(&mut h.stoat), UpdateEffect::None);

    let spawns = host.spawns();
    assert_eq!(spawns.len(), 1, "one mosh process");
    assert_eq!(spawns[0].program, "mosh");
    assert_eq!(
        spawns[0].args,
        vec![
            "--server=/opt/mosh-server",
            "--",
            "box",
            "/opt/stoat",
            "--attachable",
            &h.stoat.active_workspace().uid.to_string(),
            "~/proj",
        ],
        "the remote command stays in separate unquoted entries",
    );
    assert_eq!(
        spawns[0].env,
        vec![("MOSH_ESCAPE_KEY".to_owned(), String::new())],
        "and Ctrl-^ reaches the remote instead of ending the session",
    );

    h.stoat.handle_pty_notification(PtyNotification::SshOutput {
        data: b"Did not find mosh server startup message.\r\n".to_vec(),
    });
    h.stoat.handle_pty_notification(PtyNotification::SshExited {
        exit_status: Some(1),
    });
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("mosh exited (1): Did not find mosh server startup message."),
        "and the exit report names mosh",
    );
}

/// An attached terminal holds nothing this session sent and answers for
/// itself, so everything declared is retired and the identity starts over.
#[test]
fn an_attach_retires_the_terminal_and_asks_who_it_is() {
    use stoatty_protocol::command::{Command, PoolDropCommand};

    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    h.stoat.stoatty = true;
    h.stoat.stoatty_protocol = 7;
    h.stoat.zoom_claimed = true;
    h.stoat.terminal_reported = true;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    let (slot, mut ui_rx) = install_passthrough(&mut h.stoat);

    let mut declared = Vec::new();
    stoat_widgets::pool::emit_into(
        &mut declared,
        &mut h.stoat.surface.ledger.smooth_scroll,
        pool_region(4),
        0.0,
        0,
        false,
        |_| Vec::new(),
    );
    while rx.try_recv().is_ok() {}

    assert_eq!(
        ssh_session::terminal_replaced(&mut h.stoat),
        UpdateEffect::None
    );

    let sent = stoat::test_fixture::drain_apc(&mut rx);
    assert!(
        sent.contains(&Command::PoolDrop(PoolDropCommand { pool: 4 })),
        "the declared pool is retired: {sent:?}",
    );
    assert!(sent.contains(&Command::Reset), "and the scene is reset");

    assert!(!h.stoat.stoatty, "the terminal is unidentified again");
    assert_eq!(h.stoat.stoatty_protocol, 0);
    assert!(!h.stoat.terminal_reported);
    assert!(
        matches!(slot.state(), ssh::SlotState::Handshake),
        "and the input thread is asked to identify the new terminal",
    );
    assert!(
        matches!(ui_rx.try_recv(), Ok(ssh::UiControl::Resume)),
        "the UI thread re-enters the alternate screen",
    );

    h.stoat.handle_stoatty_present(Some(peer(1)));
    assert!(h.stoat.stoatty, "and the new terminal's answer upgrades it");
    assert_eq!(h.stoat.stoatty_protocol, 1);
}

/// Every Extended Window went with the terminal that left, so an attach
/// forgets them all without telling the new terminal to close any, and the
/// main window takes the seat and the focus back.
#[test]
fn an_attach_forgets_every_extended_window() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    install_passthrough(&mut h.stoat);
    h.stoat.windows.open("w2".to_owned());
    let w3 = h.stoat.windows.open("w3".to_owned());
    h.stoat.focus_window(w3);
    while rx.try_recv().is_ok() {}

    ssh_session::terminal_replaced(&mut h.stoat);

    let windows = &h.stoat.windows;
    assert_eq!(
        (
            (windows.len(), windows.focused, windows.seated),
            window_closes(&mut rx)
        ),
        ((1, MAIN_WINDOW, MAIN_WINDOW), Vec::new()),
    );
}

/// The window socket stays with the terminal that left, so a stoatty that
/// attaches and identifies at the window protocol still opens no Extended
/// Window.
#[test]
fn an_attach_leaves_extended_windows_off_when_stoatty_identifies_again() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    install_passthrough(&mut h.stoat);
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;
    h.stoat.window_ipc_connected = true;
    let recorded = h.stoat.extended_windows_on();

    ssh_session::terminal_replaced(&mut h.stoat);
    h.stoat
        .handle_stoatty_present(Some(peer(stoatty_protocol::PROTOCOL_VERSION)));

    assert_eq!(
        (
            recorded,
            h.stoat.stoatty,
            h.stoat.extended_windows_on(),
            window_new_outcome(&mut h, None)
        ),
        (true, true, false, (1, Some("needs stoatty".to_owned()))),
    );
}

/// A remote owns the screen, so the client that got replaced is that
/// session's, not this one's. This process declared nothing to retire.
#[test]
fn an_attach_while_a_remote_runs_leaves_the_passthrough_alone() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (slot, mut ui_rx) = install_passthrough(&mut h.stoat);
    ssh_session::connect(&mut h.stoat, ssh::Transport::Ssh, Some("box"), &[]);
    assert!(matches!(ui_rx.try_recv(), Ok(ssh::UiControl::HandOver)));

    assert_eq!(
        ssh_session::terminal_replaced(&mut h.stoat),
        UpdateEffect::None
    );

    assert!(
        matches!(h.stoat.passthrough, Some(ssh::Passthrough::Pending { .. })),
        "the armed session is untouched",
    );
    assert!(matches!(slot.state(), ssh::SlotState::Pending));
    assert!(
        ui_rx.try_recv().is_err(),
        "and the screen is not taken back"
    );
}

/// A bare `:ssh` reuses the host and args the workspace last went to. The
/// typed command still picks the link, so a bare `:mosh` after an `:ssh`
/// reaches the same remote over the other one.
#[test]
fn a_bare_command_reconnects_to_the_stored_target() {
    let mut h = stoat::test_harness::TestHarness::default();
    install_passthrough(&mut h.stoat);
    h.stoat.active_workspace_mut().remote = Some(ssh::RemoteTarget {
        transport: ssh::Transport::Ssh,
        host: "box".to_owned(),
        args: vec!["~/proj".to_owned()],
    });

    ssh_session::connect(&mut h.stoat, ssh::Transport::Mosh, None, &[]);

    assert!(
        matches!(
            h.stoat.passthrough,
            Some(ssh::Passthrough::Pending {
                transport: ssh::Transport::Mosh,
                ref host,
                ref args,
                ..
            }) if host == "box" && args == &["~/proj".to_owned()]
        ),
        "the stored host and args ride the typed link",
    );
    assert_eq!(
        h.stoat.active_workspace().remote,
        Some(ssh::RemoteTarget {
            transport: ssh::Transport::Mosh,
            host: "box".to_owned(),
            args: vec!["~/proj".to_owned()],
        }),
        "and the record follows the link it went over",
    );
}

#[test]
fn a_bare_command_with_nothing_stored_says_so() {
    let mut h = stoat::test_harness::TestHarness::default();
    install_passthrough(&mut h.stoat);

    assert_eq!(
        ssh_session::connect(&mut h.stoat, ssh::Transport::Ssh, None, &[]),
        UpdateEffect::Redraw,
    );
    assert!(h.stoat.passthrough.is_none(), "nothing was handed over");
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("no remote to reconnect to"),
    );
}

/// The handoff waits on the terminal's report. An earlier run races that
/// report's own zoom claim and theme colors onto the remote's screen
/// instead of this one.
#[test]
fn a_stored_target_reconnects_only_after_the_terminal_reports() {
    let mut h = stoat::test_harness::TestHarness::default();
    install_passthrough(&mut h.stoat);
    h.stoat.active_workspace_mut().remote = Some(ssh::RemoteTarget {
        transport: ssh::Transport::Ssh,
        host: "box".to_owned(),
        args: Vec::new(),
    });
    h.stoat.remote_pending = true;

    assert_eq!(
        ssh_session::reconnect_when_ready(&mut h.stoat),
        UpdateEffect::None
    );
    assert!(
        h.stoat.passthrough.is_none(),
        "nothing is handed over before the terminal answers",
    );
    assert!(h.stoat.remote_pending, "and the workspace stays armed");

    h.stoat.terminal_reported = true;
    ssh_session::reconnect_when_ready(&mut h.stoat);
    assert!(
        matches!(
            h.stoat.passthrough,
            Some(ssh::Passthrough::Pending { ref host, .. }) if host == "box"
        ),
        "the report releases the handoff",
    );
    assert!(!h.stoat.remote_pending, "and the arming is spent");
}

/// Becoming active is the other half of the pair, so a switch onto a
/// workspace that carries a target sends the window back to that host.
#[test]
fn switching_to_a_workspace_with_a_target_reconnects_to_it() {
    let mut h = stoat::test_harness::TestHarness::default();
    install_passthrough(&mut h.stoat);
    h.stoat.terminal_reported = true;
    let target = h.create_workspace();
    h.stoat.workspaces[target].remote = Some(mosh_to_box());

    action_handlers::workspace::switch_active_workspace(&mut h.stoat, target);

    assert!(
        handed_to_box_over_mosh(&h.stoat),
        "the workspace switched to hands its window back",
    );
}

/// A copy takes its source's target with the rest of its state, which lands
/// after the switch onto the copy. The install hands the window back then.
#[test]
fn a_copy_of_a_workspace_with_a_target_reconnects_once_it_installs() {
    let mut h = stoat::test_harness::TestHarness::default();
    install_passthrough(&mut h.stoat);
    h.stoat.terminal_reported = true;
    h.stoat.active_workspace_mut().remote = Some(mosh_to_box());

    action_handlers::dispatch(&mut h.stoat, &stoat_action::CopyWorkspace);
    h.settle();
    h.stoat.drive_background();

    assert!(
        handed_to_box_over_mosh(&h.stoat),
        "the copy hands its window back to its source's host",
    );
}

fn mosh_to_box() -> ssh::RemoteTarget {
    ssh::RemoteTarget {
        transport: ssh::Transport::Mosh,
        host: "box".to_owned(),
        args: Vec::new(),
    }
}

/// Whether the window waits to hand over to `box` over mosh.
fn handed_to_box_over_mosh(stoat: &Stoat) -> bool {
    matches!(
        stoat.passthrough,
        Some(ssh::Passthrough::Pending {
            transport: ssh::Transport::Mosh,
            ref host,
            ..
        }) if host == "box"
    )
}

/// A second tab moves the pane a row down to make room for the tab bar, and
/// the frame before still holds a rect over that row. The bar's row keeps the
/// bar's own background after the frame clears the stale hold.
#[test]
fn the_tab_bar_paints_over_the_pane_hold_it_displaces() {
    let mut h = stoat::test_harness::TestHarness::default();
    let mut buf = Buffer::empty(h.stoat.size());
    let (holds, _) = h.stoat.paint_into(&mut buf, None);
    assert!(!holds.is_empty(), "the one-tab frame holds its pane");

    action_handlers::dispatch(&mut h.stoat, &stoat_action::NewTab);
    let blank = stoat::render::themed_blank(&h.stoat.theme);
    let blanked = stoat::render::blank_buffer(buf, blank, holds);
    let mut buf = blanked.buffer;
    h.stoat
        .paint_into(&mut buf, Some((&blanked.blank, blanked.holds)));

    let bar_bg = h
        .stoat
        .theme
        .get(stoat::theme::scope::UI_TABBAR_INACTIVE)
        .bg
        .expect("the bar has a background");
    let off_bar: Vec<u16> = (0..buf.area.width)
        .filter(|&x| buf[(x, 0)].bg != bar_bg)
        .collect();
    assert_eq!(
        off_bar,
        Vec::<u16>::new(),
        "row 0 cells off the bar's background"
    );
}

/// The holder of Global Panes sits in the slotmap, but no count, list or save
/// of the sessions reaches it, and a second call returns the same holder.
///
/// Persistence is on and the holder's scratch buffer is edited, so only the
/// holder's marker keeps it from a save path.
#[test]
fn the_global_holder_is_no_session() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let active = h.stoat.active_workspace;
    let holder = h.stoat.ensure_global_holder();
    let again = h.stoat.ensure_global_holder();
    h.stoat.persistence_disabled = false;
    h.stoat
        .in_workspace(holder, |stoat| {
            stoat::test_harness::editor::seed_focused_buffer(stoat, "kept\n");
        })
        .expect("the holder is open");

    let stoat = &h.stoat;
    assert_eq!(
        (
            stoat.workspaces.len(),
            stoat.session_count(),
            stoat.sessions().map(|(id, _)| id).collect::<Vec<_>>(),
            StoatKeymapState::from_stoat(stoat)
                .get("workspaces")
                .cloned(),
            [again, stoat.workspaces[holder].id],
            stoat.workspace_save_path(&stoat.workspaces[holder]),
            stoat.active_workspace,
        ),
        (
            2,
            1,
            vec![active],
            Some(StateValue::Number(1.0)),
            [holder, holder],
            None,
            active,
        ),
        "the holder should be no session",
    );
}

/// The session report counts the sessions alone and knows no session by the
/// holder's uid.
///
/// A uid comes from the clock, which stands still in a test, so the clock
/// moves first to set the holder's uid apart from the session's.
#[test]
fn the_session_report_counts_sessions_and_does_not_know_the_holder() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let active = h.stoat.active_workspace().uid;
    h.advance_clock(std::time::Duration::from_secs(1));
    let holder = h.stoat.ensure_global_holder();
    let holder = h.stoat.workspaces[holder].uid;

    let unknown = json!({ "error": "unknown session" });
    assert_eq!(
        (
            stoat::session_report::session_info(&h.stoat, active)["workspaces"].clone(),
            stoat::session_report::session_info(&h.stoat, holder),
            stoat::session_report::selection(&h.stoat, holder, false),
        ),
        (json!(1), unknown.clone(), unknown),
        "the report should know the sessions alone",
    );
}

/// Global Panes stack top to bottom in their window's column and count their
/// indices from the base, and the session's layout keeps its panes.
///
/// The third pane lands at the bottom though the column's focus sits on its top
/// pane, and no Global Pane has an opener to take the focus on a removal. Laid
/// out at 40 by 32 cells, each pane takes the full width and ten rows, with a
/// status row between two panes.
#[test]
fn global_panes_stack_in_their_window_s_column() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let session_panes = h.stoat.active_workspace().panes.split_pane_ids().len();
    let [top, _] = ["a", "b"].map(|label| {
        h.stoat
            .add_global_pane(MAIN_WINDOW, View::Label(label.into()))
            .expect("the main window is open")
    });
    parked_main_column(&mut h).set_focus(top);
    h.stoat
        .add_global_pane(MAIN_WINDOW, View::Label("c".into()))
        .expect("the main window is open");
    parked_main_column(&mut h).resize(Rect::new(0, 0, 40, 32));

    let base = stoat::pool_state::GLOBAL_PANE_INDEX_BASE;
    let column = h
        .stoat
        .global_column(MAIN_WINDOW)
        .expect("the main window has a column");
    let panes: Vec<(View, u32, Option<PaneId>, Rect)> = column
        .split_pane_ids()
        .into_iter()
        .map(|id| {
            let pane = column.pane(id);
            (pane.view.clone(), pane.index, pane.opener, pane.area)
        })
        .collect();
    assert_eq!(
        (
            panes,
            h.stoat.session_count(),
            h.stoat.active_workspace().panes.split_pane_ids().len(),
        ),
        (
            vec![
                (View::Label("a".into()), base, None, Rect::new(0, 0, 40, 10)),
                (
                    View::Label("b".into()),
                    base + 1,
                    None,
                    Rect::new(0, 11, 40, 10)
                ),
                (
                    View::Label("c".into()),
                    base + 2,
                    None,
                    Rect::new(0, 22, 40, 10)
                ),
            ],
            1,
            session_panes,
        ),
        "the Global Panes should stack in the main window's column",
    );
}

/// The main window's global column as the holder parks it.
fn parked_main_column(h: &mut stoat::test_harness::TestHarness) -> &mut PaneTree {
    let holder = h.stoat.global_holder.expect("a Global Pane has a holder");
    h.stoat.workspaces[holder]
        .window_layouts
        .get_mut(MAIN_WINDOW_NAME)
        .expect("the main window has a column")
}

/// Each removal hands the pane's view back, a stale id removes nothing, and the
/// column goes with its last pane.
#[test]
fn removing_the_last_global_pane_removes_the_column() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let [a, b] = ["a", "b"].map(|label| {
        h.stoat
            .add_global_pane(MAIN_WINDOW, View::Label(label.into()))
            .expect("the main window is open")
    });

    let views = [a, a, b].map(|pane| h.stoat.remove_global_pane(MAIN_WINDOW, pane));
    assert_eq!(
        (views, h.stoat.global_column(MAIN_WINDOW).is_none()),
        (
            [
                Some(View::Label("a".into())),
                None,
                Some(View::Label("b".into())),
            ],
            true,
        ),
        "the column should go with its last pane",
    );
}

/// The focus stays in a column that keeps a pane, and goes back to the
/// session with the column's last pane.
#[test]
fn removing_the_focused_column_s_last_pane_gives_the_focus_back() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let panes = ["a", "b"].map(|label| {
        h.stoat
            .add_global_pane(MAIN_WINDOW, View::Label(label.into()))
            .expect("the main window is open")
    });
    h.stoat.global_focus = true;

    let focus = panes.map(|pane| {
        h.stoat.remove_global_pane(MAIN_WINDOW, pane);
        h.stoat.global_focus
    });

    assert_eq!(
        focus,
        [true, false],
        "the focus should go back with the column's last pane",
    );
}

/// A Global Pane needs an open window. Neither a refused add nor a removal from
/// a window with no column creates the holder.
#[test]
fn a_global_pane_of_an_unknown_window_is_refused() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let added = h
        .stoat
        .add_global_pane(WindowId(9), View::Label("a".into()));
    let removed = h.stoat.remove_global_pane(MAIN_WINDOW, PaneId::default());

    assert_eq!(
        (added, removed, h.stoat.global_holder),
        (None, None, None),
        "an unknown window should be refused",
    );
}

/// A closing window's Global Panes move to the bottom of the main window's
/// column in their order, and no session layout takes them.
///
/// Each moved pane takes a fresh index from the main window's column, so its
/// pool id never meets one that column already paints. A window with no Global
/// Pane closes without creating the holder.
#[test]
fn closing_a_window_moves_its_global_panes_to_the_main_column() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let plain = h.open_window("plain", 40, 10);
    let w = h.open_window("dash", 80, 24);
    h.stoat.close_window(plain);
    let holder_after_plain = h.stoat.global_holder;
    for (window, label) in [(MAIN_WINDOW, "m"), (w, "a"), (w, "b")] {
        h.stoat
            .add_global_pane(window, View::Label(label.into()))
            .expect("the window is open");
    }

    let closed = h.stoat.close_window(w);

    let base = stoat::pool_state::GLOBAL_PANE_INDEX_BASE;
    assert_eq!(
        (
            holder_after_plain,
            closed,
            global_column_panes(&h.stoat, MAIN_WINDOW),
            global_column_names(&h.stoat),
        ),
        (
            None,
            true,
            vec![
                (View::Label("m".into()), base),
                (View::Label("a".into()), base + 1),
                (View::Label("b".into()), base + 2),
            ],
            vec![MAIN_WINDOW_NAME.to_owned()],
        ),
        "the closed window's Global Panes should move to the main window's column",
    );
}

/// Closing the window whose Global terminal holds the focus gives the focus to
/// the main window's session and rests the terminal in normal mode, though the
/// terminal's pane moves to the main window's column.
#[test]
fn closing_a_window_rests_the_global_pane_that_held_the_focus() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let w = h.open_window("dash", 80, 24);
    let holder = h.stoat.ensure_global_holder();
    let (session, _) = fake_term_session(24, 80);
    let term = h.stoat.workspaces[holder].terms.insert(session);
    h.stoat
        .add_global_pane(w, View::Terminal(term))
        .expect("the window is open");
    h.stoat.focus_window(w);
    h.stoat.global_focus = true;
    h.stoat.workspaces[holder].terms[term].mode = "space".into();

    h.stoat.close_window(w);

    assert_eq!(
        (
            h.stoat.windows.focused,
            h.stoat.global_focus,
            h.stoat.workspaces[holder].terms[term].mode.as_str(),
        ),
        (MAIN_WINDOW, false, "normal"),
        "closing the window should rest the Global Pane that held the focus",
    );
}

/// A rename rekeys the window's global column, so the column follows its
/// window.
#[test]
fn renaming_a_window_keeps_its_global_column() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let w = h.open_window("w2", 40, 10);
    h.stoat
        .add_global_pane(w, View::Label("a".into()))
        .expect("w2 is open");
    h.stoat.focus_window(w);

    let message = window_name_outcome(&mut h, "dash");

    assert_eq!(
        (
            message,
            global_column_names(&h.stoat),
            global_column_panes(&h.stoat, w),
        ),
        (
            None,
            vec!["dash".to_owned()],
            vec![(
                View::Label("a".into()),
                stoat::pool_state::GLOBAL_PANE_INDEX_BASE
            )],
        ),
        "the global column should follow its window's name",
    );
}

/// The view and index of each pane in `window`'s global column, top to
/// bottom, and none for a window with no column.
fn global_column_panes(stoat: &Stoat, window: WindowId) -> Vec<(View, u32)> {
    let Some(column) = stoat.global_column(window) else {
        return Vec::new();
    };
    column
        .split_pane_ids()
        .into_iter()
        .map(|id| (column.pane(id).view.clone(), column.pane(id).index))
        .collect()
}

/// The window names the holder of Global Panes keeps a column under.
fn global_column_names(stoat: &Stoat) -> Vec<String> {
    let holder = stoat.global_holder.expect("a Global Pane has a holder");
    stoat.workspaces[holder]
        .window_layouts
        .keys()
        .cloned()
        .collect()
}

/// A window that holds a Global Pane gives the right half of its layout to the
/// column, with one free column between the column and the session area.
///
/// Inside the scope the holder is the active workspace, the layout answers the
/// column, and the shown session is the one the scope set aside.
#[test]
fn a_global_column_takes_the_right_half_of_the_layout() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let session = h.stoat.active_workspace;
    pin_a_global_pane(&mut h);

    assert_eq!(
        (
            h.stoat.layout_size(),
            h.stoat.global_column_rect(),
            h.stoat.in_global(|stoat| {
                let holder = stoat.global_holder.expect("a Global Pane has a holder");
                (
                    stoat.layout_size(),
                    stoat.active_workspace == holder,
                    stoat.shown_workspace(),
                )
            }),
            h.stoat.active_workspace,
            h.stoat.global_scope,
        ),
        (
            Rect::new(0, 0, 40, 23),
            Some(Rect::new(41, 0, 39, 23)),
            Some((Rect::new(41, 0, 39, 23), true, session)),
            session,
            None,
        ),
        "the global column should take the right half of the layout",
    );
}

/// A window too narrow to give the session area and the column 20 columns each
/// shows no column and keeps its whole layout, and one column more shows it.
#[test]
fn a_narrow_window_shows_no_global_column() {
    let outcome = |width| {
        let mut h = stoat::test_harness::TestHarness::with_size(width, 24);
        pin_a_global_pane(&mut h);
        (
            h.stoat.layout_size(),
            h.stoat.global_column_rect(),
            h.stoat.in_global(|_| ()),
        )
    };

    assert_eq!(
        [outcome(40), outcome(41)],
        [
            (Rect::new(0, 0, 40, 23), None, None),
            (
                Rect::new(0, 0, 20, 23),
                Some(Rect::new(21, 0, 20, 23)),
                Some(())
            ),
        ],
        "a window under 41 columns should show no global column",
    );
}

/// The main window gives the focus back to its session on the resize that
/// leaves no room for its column, and on the next event after a narrowing that
/// no resize reports.
#[test]
fn a_main_window_too_narrow_for_its_column_gives_the_focus_back() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    pin_a_global_pane(&mut h);

    h.stoat.global_focus = true;
    h.stoat.update(Event::Resize(40, 24));
    let resized = h.stoat.global_focus;

    h.stoat.update(Event::Resize(80, 24));
    h.stoat.global_focus = true;
    h.stoat.surface.size = Rect::new(0, 0, 40, 24);
    h.stoat.update(mouse_event(MouseEventKind::Moved, 0, 0));

    assert_eq!(
        (resized, h.stoat.global_focus),
        (false, false),
        "a window too narrow for its column should give the focus back",
    );
}

/// An Extended Window gives the focus back to its session on the size report
/// that leaves no room for its column.
#[test]
fn an_extended_window_too_narrow_for_its_column_gives_the_focus_back() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let w = h.open_window("dash", 80, 24);
    h.stoat
        .add_global_pane(w, View::Label("a".into()))
        .expect("the window is open");
    h.stoat.focus_window(w);
    h.stoat.global_focus = true;

    stoat::event_loop::deliver_window_event(
        &mut h.stoat,
        WindowIpcEvent::Resized {
            window: w.0,
            cols: 40,
            rows: 24,
            cell: (9, 18),
            scale: 1000,
        },
    );

    assert_eq!(
        (h.stoat.windows.focused, h.stoat.global_focus),
        (w, false),
        "a window too narrow for its column should give the focus back",
    );
}

/// The scope seats the column in the holder for its length alone, and a call
/// inside it is refused.
#[test]
fn the_holder_seats_the_main_layout_again_after_the_scope() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let session = h.stoat.active_workspace;
    pin_a_global_pane(&mut h);

    let inside = h.stoat.in_global(|stoat| {
        let seated = {
            let ws = stoat.active_workspace();
            (
                ws.seat.clone(),
                ws.panes.pane(ws.panes.focus()).view.clone(),
            )
        };
        (seated, stoat.in_global(|_| ()))
    });

    let holder = h.stoat.global_holder.expect("a Global Pane has a holder");
    assert_eq!(
        (
            inside,
            h.stoat.workspaces[holder].seat.clone(),
            global_column_names(&h.stoat),
            global_column_panes(&h.stoat, MAIN_WINDOW),
            h.stoat.active_workspace,
        ),
        (
            Some((
                (
                    LayoutSlot::Window(MAIN_WINDOW_NAME.into()),
                    View::Label("pinned".into())
                ),
                None,
            )),
            LayoutSlot::Main,
            vec![MAIN_WINDOW_NAME.to_owned()],
            vec![(
                View::Label("pinned".into()),
                stoat::pool_state::GLOBAL_PANE_INDEX_BASE
            )],
            session,
        ),
        "the holder should seat its main layout again after the scope",
    );
}

/// A window that holds no Global Pane keeps its whole layout, and the scope
/// refuses it without seating a layout in the holder.
#[test]
fn a_window_without_global_panes_keeps_its_whole_layout() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let holder = h.stoat.ensure_global_holder();

    assert_eq!(
        (
            h.stoat.layout_size(),
            h.stoat.in_global(|_| ()),
            h.stoat.workspaces[holder].seat.clone(),
            h.stoat.workspaces[holder].window_layouts.len(),
        ),
        (Rect::new(0, 0, 80, 23), None, LayoutSlot::Main, 0),
        "a window with no Global Pane should keep its whole layout",
    );
}

/// Inside the scope the chrome rows follow the session the windows show, so the
/// global column starts under the session's tab bar and checkout banner.
#[test]
fn the_global_column_starts_under_the_shown_session_s_chrome_rows() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    pin_a_global_pane(&mut h);
    let executor = h.stoat.executor.clone();
    let session = h.stoat.active_workspace_mut();
    session.new_tab(&executor);
    session.review_walk = Some(ReviewWalk::blame_checkout(
        "c1",
        ReturnRef::Branch("main".into()),
        None,
    ));

    assert_eq!(
        (
            h.stoat.layout_size(),
            h.stoat.in_global(|stoat| stoat.layout_size()),
        ),
        (Rect::new(0, 2, 40, 21), Some(Rect::new(41, 2, 39, 21))),
        "the global column should start under the session's chrome rows",
    );
}

/// Under islands the session area and the global column each keep the island
/// margin at their outer edge.
#[test]
fn under_islands_the_global_column_keeps_the_margin() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    h.stoat.stoatty = true;
    h.stoat.stoatty_protocol = BACKDROP_PANEL_PROTOCOL;
    pin_a_global_pane(&mut h);

    assert_eq!(
        (h.stoat.layout_size(), h.stoat.global_column_rect()),
        (Rect::new(1, 0, 39, 23), Some(Rect::new(41, 0, 38, 23))),
        "the global column should keep the island margin",
    );
}

/// The single minimap band stays the session's and stands left of the global
/// column, past the free column.
#[test]
fn the_single_band_stands_left_of_the_global_column() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.settings.editor_minimap = Some(MinimapMode::Single);
    h.resize(200, 24);
    let file = h.write_file("a.txt", "a\n");
    h.open_file(&file);
    pin_a_global_pane(&mut h);
    let _ = h.stoat.render();

    let strip = stoat::render::editor::MINIMAP_STRIP_COLS;
    assert_eq!(
        (
            h.stoat.layout_size(),
            h.stoat.surface.single_minimap_rect,
            h.stoat.global_column_rect(),
        ),
        (
            Rect::new(0, 0, 100 - strip, 23),
            Some(Rect::new(100 - strip, 0, strip, 23)),
            Some(Rect::new(101, 0, 99, 23)),
        ),
        "the band should stand left of the global column",
    );
}

/// The global column paints right of the session area, past a hairline in the
/// free column between them, which a plain terminal draws as glyphs.
#[test]
fn the_global_column_paints_right_of_the_session_area() {
    let mut h = column_beside_a_file();
    h.stoat.stoatty = false;

    let buf = painted(&mut h);
    assert_eq!(
        (
            row_text(&buf, 0, 41..80).contains("pinned"),
            row_text(&buf, 0, 0..40).contains("pinned"),
            buf[(40, 0)].symbol(),
            row_text(&buf, 0, 0..40).contains("alpha"),
        ),
        (true, false, "\u{2502}", true),
        "the global column should paint right of the session area",
    );
}

/// The hairline left of the global column takes the Global Border, and a theme
/// that colors no Global Border draws it in the inactive border, whether it
/// leaves the scope unset or sets it with no foreground.
#[test]
fn the_column_rule_takes_the_global_border_or_else_the_inactive_border() {
    let unlit = {
        let (config, _) = stoat_config::parse(
            r##"theme t { ui.border.inactive.fg = "#556677"; ui.pane.global.border.bg = "#010203"; }"##,
        );
        let theme = stoat::theme::Theme::from_config(&config.expect("the theme parses"), "t")
            .expect("the theme builds");
        Arc::new(theme)
    };
    let inks = [None, Some(two_border_theme()), Some(unlit)].map(|theme| {
        let mut h = column_beside_a_file();
        h.stoat.stoatty = false;
        if let Some(theme) = theme {
            h.stoat.theme = theme;
        }
        painted(&mut h)[(40, 0)].fg
    });
    assert_eq!(
        inks,
        [
            Color::Rgb(0x6b, 0x4f, 0x8f),
            Color::Rgb(0x55, 0x66, 0x77),
            Color::Rgb(0x55, 0x66, 0x77),
        ],
        "the column rule should take the global border or else the inactive border",
    );
}

/// The session pass paints after the column, so a modal covers the column with
/// the box it paints without one, and the paint leaves no scope open.
///
/// The column's one panel is the `global` tag's chip on its status row, which
/// paints ahead of every panel of the session pass.
#[test]
fn a_modal_covers_the_global_column() {
    let mut h = column_beside_a_file();
    let pane = global_pane_of_main(&h);
    let before = painted(&mut h);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCommandPalette);
    let after = painted(&mut h);
    let panels = scene_panels(&h);

    h.stoat.remove_global_pane(MAIN_WINDOW, pane);
    painted(&mut h);
    let tag_then_session = {
        let mut panels = vec![(41, 23, 10, 1)];
        panels.extend(scene_panels(&h));
        panels
    };
    let column = |buf: &Buffer| {
        (0..24)
            .flat_map(|y| (41..80).map(move |x| (x, y)))
            .map(|at| buf[at].clone())
            .collect::<Vec<Cell>>()
    };
    assert_eq!(
        (
            column(&before) != column(&after),
            (0..24).any(|y| row_text(&after, y, 41..80).contains("commands")),
            panels == tag_then_session,
            h.stoat.global_scope,
        ),
        (true, true, true, None),
        "a modal should cover the global column",
    );
}

/// One focus mark serves both passes, the session's while a session pane holds
/// the focus and the column's while a Global Pane holds it.
#[test]
fn only_the_pass_that_owns_the_focus_marks_a_pane_focused() {
    let mut h = column_beside_a_file();
    let mut marks = Vec::new();
    for global_focus in [false, true] {
        h.stoat.global_focus = global_focus;
        marks.push((
            h.stoat.pane_focus_here(),
            h.stoat.in_global(|stoat| stoat.pane_focus_here()),
        ));
    }

    assert_eq!(
        marks,
        [(true, Some(false)), (false, Some(true))],
        "only the pass that owns the focus should mark a pane focused",
    );
}

/// The pass that owns the focus paints its pane in full and the other pass
/// paints faded, so a Global Pane that takes the focus swaps the two inks.
#[test]
fn the_focus_mark_follows_the_pass_that_owns_the_focus() {
    let mut h = column_beside_a_file();
    let mut inks = Vec::new();
    for global_focus in [false, true] {
        h.stoat.global_focus = global_focus;
        let buf = painted(&mut h);
        inks.push((buf[(0, 22)].fg, buf[(41, 22)].fg));
    }

    let (session, column) = inks[0];
    assert_eq!(
        (session != column, inks[1]),
        (true, (column, session)),
        "the focus mark should follow the pass that owns the focus",
    );
}

/// A buffer held from a frame before the column appeared still shows the
/// column, since its stale holds are never blanked over the column.
#[test]
fn a_frame_held_from_before_the_column_shows_the_column() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let file = h.write_file("a.txt", "alpha\n");
    h.open_file(&file);
    let (buf, holds) = paint_held(&mut h);
    let held = holds.len();
    pin_a_global_pane(&mut h);

    let restored = paint_restored(&mut h, buf, holds);
    assert_eq!(
        (held, row_text(&restored, 0, 41..80).contains("pinned")),
        (1, true),
        "a held frame should show the column",
    );
}

/// The tab bar shows the session's tabs, so the spans a press resolves against
/// and the runs the bar sends are the same with a Global Pane as without one.
#[test]
fn the_global_pass_leaves_the_tab_bar_spans_alone() {
    let mut h = column_beside_a_file();
    let pane = global_pane_of_main(&h);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::NewTab);
    painted(&mut h);
    let with_column = (
        h.stoat.surface.tab_bar_spans.clone(),
        scene_row_texts(&h, 0),
    );

    h.stoat.remove_global_pane(MAIN_WINDOW, pane);
    painted(&mut h);
    let without_column = (
        h.stoat.surface.tab_bar_spans.clone(),
        scene_row_texts(&h, 0),
    );
    assert_eq!(
        (with_column.0.len(), with_column == without_column),
        (2, true),
        "the global pass should leave the tab bar spans alone",
    );
}

/// A session dock that holds the workspace focus paints unfocused while a
/// Global Pane holds the process's one focus.
#[test]
fn a_global_pane_with_the_focus_leaves_the_dock_unfocused() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    h.stoat.stoatty = false;
    h.stoat.theme = two_border_theme();
    pin_a_global_pane(&mut h);
    let ws = h.stoat.active_workspace_mut();
    let dock = ws.docks.insert(DockPanel {
        view: View::Label("dock".into()),
        side: DockSide::Right,
        visibility: DockVisibility::Open { width: 20 },
        default_width: 20,
        window: MAIN_WINDOW_NAME.to_owned(),
        area: Rect::default(),
    });
    ws.focus = FocusTarget::Dock(dock);
    let corner_fg = |h: &mut stoat::test_harness::TestHarness| {
        let buf = painted(h);
        let area = h.stoat.active_workspace().docks[dock].area;
        buf[(area.x, area.y)].fg
    };
    let session_focus = corner_fg(&mut h);
    h.stoat.global_focus = true;

    assert_eq!(
        (session_focus, corner_fg(&mut h)),
        (Color::Rgb(0xaa, 0xbb, 0xcc), Color::Rgb(0x55, 0x66, 0x77)),
        "a dock should paint unfocused while a Global Pane holds the focus",
    );
}

/// Under islands the band beside a global column stands as one island, since
/// the global pass neither stamps nor paints the session's band.
///
/// Only the panels that paint a surface count, since a Global Pane's ring
/// shares its island's box.
#[test]
fn under_islands_the_band_beside_a_global_column_paints_once() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.settings.editor_minimap = Some(MinimapMode::Single);
    h.stoat.stoatty_protocol = BACKDROP_PANEL_PROTOCOL;
    h.resize(200, 24);
    let file = h.write_file("a.txt", "a\n");
    h.open_file(&file);
    pin_a_global_pane(&mut h);
    let _ = h.stoat.render();
    let _ = h.stoat.render();

    let panels: Vec<_> = command::decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|cmd| match cmd {
            command::Command::Panel(panel) if panel.fill.is_some() => {
                Some((panel.left, panel.top, panel.width, panel.height))
            },
            _ => None,
        })
        .collect();
    let distinct: BTreeSet<_> = panels.iter().collect();
    assert_eq!(
        (
            h.stoat.surface.single_minimap_rect.is_some(),
            panels.len() - distinct.len(),
        ),
        (true, 0),
        "the band should paint one island beside the column",
    );
}

/// A window that does not hold the focus paints its own column under its bar
/// row, and the paint gives the focused window no column.
#[test]
fn a_column_paints_its_panes_while_another_window_holds_the_focus() {
    let (mut h, w) = harness_with_w2(Rect::new(0, 0, 40, 10));
    pin_a_global_pane(&mut h);
    h.stoat.focus_window(w);

    let buf = paint_window(&mut h.stoat, MAIN_WINDOW);
    assert_eq!(
        (
            (0..24).find(|&y| row_text(&buf, y, 41..80).contains("pinned")),
            global_column_names(&h.stoat),
        ),
        (Some(1), vec![MAIN_WINDOW_NAME.to_owned()]),
        "an unfocused window should paint its own column",
    );
}

/// The global pass leaves the session's pane cache alone, so on a steady frame
/// the session's pane replays and only the label paints.
#[test]
fn the_global_pass_keeps_the_session_s_pane_cache() {
    let mut h = column_beside_a_file();
    painted(&mut h);
    let painted_before = h.stoat.pane_paints;

    painted(&mut h);
    assert_eq!(
        h.stoat.pane_paints - painted_before,
        1,
        "only the global pane should paint on a steady frame",
    );
}

/// A modal that fades the window behind its box fades the global column with
/// the session's panes.
#[test]
fn a_modal_fades_the_global_column_with_the_session() {
    let mut h = column_beside_a_file();
    h.stoat.settings.ui_modal_dim = Some(0.5);
    let before = painted(&mut h);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCommandPalette);
    let after = painted(&mut h);

    let faded = |at: (u16, u16)| before[at].fg != after[at].fg;
    assert_eq!(
        (faded((0, 22)), faded((41, 22))),
        (true, true),
        "a modal should fade the global column with the session",
    );
}

/// Pin a Global Pane showing the label `pinned` to the main window.
fn pin_a_global_pane(h: &mut stoat::test_harness::TestHarness) {
    h.stoat
        .add_global_pane(MAIN_WINDOW, View::Label("pinned".into()))
        .expect("the main window is open");
}

/// The one Global Pane of the main window's column.
fn global_pane_of_main(h: &stoat::test_harness::TestHarness) -> PaneId {
    h.stoat
        .global_column(MAIN_WINDOW)
        .expect("the main window holds a column")
        .split_pane_ids()[0]
}

/// An 80 by 24 harness whose main window holds the Global Pane `pinned` and
/// whose session pane shows a file beginning `alpha`.
///
/// The column comes first, so the frames the open captures settle the session
/// pane at the width the column leaves it.
fn column_beside_a_file() -> stoat::test_harness::TestHarness {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    pin_a_global_pane(&mut h);
    let file = h.write_file("a.txt", "alpha\n");
    h.open_file(&file);
    h
}

/// One main window frame painted into a fresh buffer.
fn painted(h: &mut stoat::test_harness::TestHarness) -> Buffer {
    let mut buf = Buffer::empty(h.stoat.size());
    stoat::event_loop::paint_frame(&mut h.stoat, &mut buf);
    buf
}

/// The symbols of row `y` across the columns `xs`.
fn row_text(buf: &Buffer, y: u16, xs: Range<u16>) -> String {
    xs.map(|x| buf[(x, y)].symbol()).collect()
}

/// The cell rects of the panels the last frame's scene sends, in paint order.
fn scene_panels(h: &stoat::test_harness::TestHarness) -> Vec<(u16, u16, u16, u16)> {
    command::decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|cmd| match cmd {
            command::Command::Panel(panel) => {
                Some((panel.left, panel.top, panel.width, panel.height))
            },
            _ => None,
        })
        .collect()
}

/// The texts of the runs the last frame's scene sends on row `y`.
fn scene_row_texts(h: &stoat::test_harness::TestHarness, y: i16) -> Vec<String> {
    command::decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|cmd| match cmd {
            command::Command::TextRun(run) if run.row.div_euclid(16) == y => Some(run.text),
            _ => None,
        })
        .collect()
}
