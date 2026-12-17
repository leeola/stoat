use stoat::{
    action_handlers::dispatch,
    pane::{DockPanel, DockSide, DockVisibility, FocusTarget, PaneId, View},
    test_fixture::drain_apc,
    test_harness::TestHarness,
    window::{MAIN_WINDOW, MAIN_WINDOW_NAME, PaneRef, WindowId},
};
use stoat_action::{FocusPane, NewTab};
use stoatty_protocol::command::{Command, WindowFocusCommand};
use tokio::sync::mpsc::{self, UnboundedReceiver};

/// The Pane Numbers read the same under either window's seat, main's three
/// split panes first and then the one pane of each Extended Window.
#[test]
fn pane_numbers_run_through_the_windows_in_window_order() {
    let (mut h, main, [left, dash]) = three_windows();
    let expected: Vec<PaneRef> = main
        .map(|pane| PaneRef {
            window: MAIN_WINDOW,
            pane,
        })
        .into_iter()
        .chain([left, dash])
        .collect();

    let under_main = h.stoat.pane_numbers();
    h.stoat.focus_window(left.window);
    let under_left = h.stoat.pane_numbers();

    assert_eq!([under_main, under_left], [expected.clone(), expected]);
}

/// A new tab parks main's three panes, so the tab's own pane is the only one
/// of main's that counts.
#[test]
fn the_main_window_numbers_only_its_active_tab() {
    let (mut h, _, [left, dash]) = three_windows();
    dispatch(&mut h.stoat, &NewTab);
    let tab = h.stoat.active_workspace().panes.focus();

    assert_eq!(
        h.stoat.pane_numbers(),
        [
            PaneRef {
                window: MAIN_WINDOW,
                pane: tab,
            },
            left,
            dash,
        ]
    );
}

/// A digit for a pane in another window moves the focus there and raises that
/// window, the main window included.
#[test]
fn a_digit_focuses_a_pane_in_another_window_and_raises_it() {
    let (mut h, main, [left, _]) = three_windows();
    let mut rx = main_stream(&mut h);
    let mut pick = |index| {
        dispatch(&mut h.stoat, &FocusPane { index });
        let ws = h.stoat.active_workspace();
        (
            h.stoat.windows.focused,
            ws.panes.focus(),
            ws.focus,
            raises(&mut rx),
        )
    };

    assert_eq!(
        [pick(4), pick(2)],
        [
            (
                left.window,
                left.pane,
                FocusTarget::SplitPane,
                vec![WindowFocusCommand {
                    window: left.window.0,
                }],
            ),
            (
                MAIN_WINDOW,
                main[1],
                FocusTarget::SplitPane,
                vec![WindowFocusCommand { window: 0 }],
            ),
        ]
    );
}

#[test]
fn a_digit_inside_the_focused_window_sends_no_raise() {
    let (mut h, main, _) = three_windows();
    let mut rx = main_stream(&mut h);

    dispatch(&mut h.stoat, &FocusPane { index: 3 });

    assert_eq!(
        (
            h.stoat.windows.focused,
            h.stoat.active_workspace().panes.focus(),
            raises(&mut rx),
        ),
        (MAIN_WINDOW, main[2], vec![])
    );
}

#[test]
fn a_number_no_pane_has_reports_it_and_keeps_the_focus() {
    let (mut h, main, _) = three_windows();

    dispatch(&mut h.stoat, &FocusPane { index: 6 });

    assert_eq!(
        (
            h.stoat.windows.focused,
            h.stoat.active_workspace().panes.focus(),
            h.stoat.pending_message.as_deref(),
        ),
        (MAIN_WINDOW, main[0], Some("no pane 6"))
    );
}

/// The pane that holds the focus, a pane its window's layout does not hold,
/// and a pane of a window that is gone each leave the focus where it is.
#[test]
fn focus_pane_refuses_the_focused_pane_a_missing_pane_and_a_gone_window() {
    let (mut h, main, _) = three_windows();
    let refusals = [
        (MAIN_WINDOW, main[0]),
        (MAIN_WINDOW, PaneId::default()),
        (WindowId(99), main[1]),
    ]
    .map(|(window, pane)| h.stoat.focus_pane(PaneRef { window, pane }));

    assert_eq!(
        (
            refusals,
            h.stoat.windows.focused,
            h.stoat.active_workspace().panes.focus(),
        ),
        ([false; 3], MAIN_WINDOW, main[0])
    );
}

/// A digit typed in the Pane Picker reaches a pane in another window, and the
/// pane the pick started from leaves the picker's mode.
#[test]
fn a_digit_typed_in_the_picker_crosses_windows_and_rests_the_pane_it_left() {
    let (mut h, _, [_, dash]) = three_windows();

    h.type_keys("space a e");
    h.type_keys("5");
    let picked = (
        h.stoat.windows.focused,
        h.stoat.active_workspace().panes.focus(),
        h.stoat.focused_mode().to_string(),
    );
    h.stoat.focus_window(MAIN_WINDOW);

    assert_eq!(
        (picked, h.stoat.focused_mode().to_string()),
        (
            (dash.window, dash.pane, "normal".to_string()),
            "normal".to_string()
        )
    );
}

/// A digit for the pane the layout focuses takes the focus off a dock.
#[test]
fn a_digit_for_the_layout_s_focused_pane_takes_the_focus_off_a_dock() {
    let (mut h, main, _) = three_windows();
    let ws = h.stoat.active_workspace_mut();
    let dock = ws.docks.insert(DockPanel {
        view: View::Label("dock".into()),
        side: DockSide::Left,
        visibility: DockVisibility::Open { width: 20 },
        default_width: 20,
        window: MAIN_WINDOW_NAME.into(),
        area: Default::default(),
    });
    ws.focus = FocusTarget::Dock(dock);

    dispatch(&mut h.stoat, &FocusPane { index: 1 });

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (ws.focus, ws.panes.focus()),
        (FocusTarget::SplitPane, main[0])
    );
}

/// The main window with three split panes, then the Extended Windows `left`
/// and `dash` with one pane each, and the focus on main's first pane.
///
/// Returns main's panes in layout order and the pane of each Extended Window.
/// The first pane of every layout shares its id, so only a [`PaneRef`] tells
/// main's first pane from the others.
fn three_windows() -> (TestHarness, [PaneId; 3], [PaneRef; 2]) {
    let mut h = TestHarness::with_size(120, 30);
    h.type_action("SplitRight()");
    h.type_action("SplitRight()");

    let windows = ["left", "dash"].map(|name| {
        let window = h.open_window(name, 60, 20);
        let pane = h
            .stoat
            .in_window(window, |stoat| stoat.active_workspace().panes.focus());
        PaneRef { window, pane }
    });

    h.stoat.focus_window(MAIN_WINDOW);
    let main: [PaneId; 3] = h
        .stoat
        .active_workspace()
        .panes
        .split_pane_ids()
        .try_into()
        .expect("main holds three split panes");
    h.stoat.active_workspace_mut().panes.set_focus(main[0]);
    (h, main, windows)
}

/// Connect `h`'s main APC stream, the stream a window raise goes out on.
fn main_stream(h: &mut TestHarness) -> UnboundedReceiver<Vec<u8>> {
    let (tx, rx) = mpsc::unbounded_channel();
    h.stoat.set_apc_tx(tx);
    rx
}

/// The window raises among the commands queued on the main stream.
fn raises(rx: &mut UnboundedReceiver<Vec<u8>>) -> Vec<WindowFocusCommand> {
    drain_apc(rx)
        .into_iter()
        .filter_map(|command| match command {
            Command::WindowFocus(focus) => Some(focus),
            _ => None,
        })
        .collect()
}
