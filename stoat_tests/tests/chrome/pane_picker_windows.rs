use stoat::{
    EventLoop,
    action_handlers::dispatch,
    pane::{DockPanel, DockSide, DockVisibility, FocusTarget, PaneId, View},
    render::pane_badges,
    test_fixture::{drain_apc, fake_term_session, with_extended_windows},
    test_harness::TestHarness,
    window::{MAIN_WINDOW, MAIN_WINDOW_NAME, PaneRef, WindowId},
};
use stoat_action::{FocusPane, NewTab};
use stoatty_protocol::command::{self, Command, PopoverCommand, WindowFocusCommand};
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

/// The picker numbers main's panes, then `left`'s, then `dash`'s, and the
/// focused pane in main leaves its number 1 unused.
#[test]
fn the_picker_numbers_main_then_left_then_dash_and_skips_the_focused_pane() {
    let (mut h, main, [left, dash]) = three_windows();
    h.stoat.set_focused_mode("space_pane_display".into());

    assert_eq!(
        badge_sets(&mut h, [MAIN_WINDOW, left.window, dash.window]),
        [
            vec![('2', main[1]), ('3', main[2])],
            vec![('4', left.pane)],
            vec![('5', dash.pane)],
        ]
    );
}

/// With the focus in `left`, main's first pane is a pane like any other and
/// takes its number, and the focused pane leaves its number 4 unused.
#[test]
fn with_the_focus_in_another_window_main_shows_one_to_three() {
    let (mut h, main, [left, dash]) = three_windows();
    h.stoat.focus_pane(left);
    h.stoat.set_focused_mode("space_pane_display".into());

    assert_eq!(
        badge_sets(&mut h, [MAIN_WINDOW, left.window, dash.window]),
        [
            vec![('1', main[0]), ('2', main[1]), ('3', main[2])],
            vec![],
            vec![('5', dash.pane)],
        ]
    );
}

/// Each window sends its own badges while the picker is up in main, and
/// none once Escape closes it.
#[test]
fn the_picker_paints_its_badges_in_every_window_until_escape() {
    let (mut h, _, [left, dash]) = three_windows();
    let windows = [MAIN_WINDOW, left.window, dash.window];

    h.type_keys("space a e");
    let up = painted_digits(&mut h, windows);
    h.type_keys("escape");
    let closed = painted_digits(&mut h, windows);

    assert_eq!(
        [up, closed],
        [
            [vec!["2", "3"], vec!["4"], vec!["5"]],
            [vec![], vec![], vec![]]
        ]
    );
}

/// The picker opened from a Global terminal paints a badge on every session
/// pane, the one the focus left included, and none on the Global Pane.
#[test]
fn the_picker_opened_from_a_global_pane_badges_every_session_pane() {
    let mut h = TestHarness::with_size(120, 30);
    with_extended_windows(&mut h.stoat);
    h.type_action("SplitRight()");
    let holder = h.stoat.ensure_global_holder();
    let (session, _) = fake_term_session(24, 80);
    let term = h.stoat.workspaces[holder].terms.insert(session);
    h.stoat
        .add_global_pane(MAIN_WINDOW, View::Terminal(term))
        .expect("the main window is open");
    h.stoat.enter_global_focus();

    h.type_keys("ctrl-a ctrl-e");

    assert_eq!(painted_digits(&mut h, [MAIN_WINDOW]), [vec!["1", "2"]]);
}

/// A Global Pane in `dash` leaves the Pane Numbers as they were, and they read
/// the same inside the holder scope.
#[test]
fn a_global_pane_takes_no_pane_number() {
    let (mut h, _, [_, dash]) = three_windows();
    let recorded = h.stoat.pane_numbers();
    pin_a_global_label(&mut h, dash.window);

    let numbers = h.stoat.pane_numbers();
    let in_scope = h.stoat.in_window(dash.window, |stoat| {
        stoat.in_global(|stoat| stoat.pane_numbers().len())
    });
    assert_eq!(
        (
            numbers == recorded,
            numbers.len(),
            numbers.get(4).copied(),
            in_scope
        ),
        (true, 5, Some(dash), Some(5)),
    );
}

/// The picker badges `dash`'s session pane with its number 5 and paints no
/// badge over `dash`'s global column.
#[test]
fn the_pane_picker_badges_the_third_window_s_session_pane_and_not_its_global_pane() {
    let (mut h, _, [_, dash]) = three_windows();
    pin_a_global_label(&mut h, dash.window);
    let column = h
        .stoat
        .in_window(dash.window, |stoat| stoat.global_column_rect())
        .expect("dash shows its column");

    h.type_keys("space a e");
    let badges = painted_popovers(&mut h, dash.window);

    assert_eq!(
        (
            badges
                .iter()
                .map(|badge| badge.content.as_str())
                .collect::<Vec<_>>(),
            badges
                .iter()
                .any(|badge| badge.left < column.right() && badge.left + badge.width > column.x),
        ),
        (vec!["5"], false),
    );
}

/// The number of `dash`'s session pane focuses it with a Global Pane beside
/// it, and the number after it reaches no pane.
#[test]
fn focus_pane_never_lands_on_a_global_pane() {
    let (mut h, _, [_, dash]) = three_windows();
    pin_a_global_label(&mut h, dash.window);
    let focus = |h: &TestHarness| {
        (
            h.stoat.windows.focused,
            h.stoat.active_workspace().panes.focus(),
            h.stoat.global_focus,
        )
    };

    dispatch(&mut h.stoat, &FocusPane { index: 5 });
    let fifth = focus(&h);
    dispatch(&mut h.stoat, &FocusPane { index: 6 });

    assert_eq!(
        (fifth, focus(&h), h.stoat.pending_message.as_deref()),
        (
            (dash.window, dash.pane, false),
            (dash.window, dash.pane, false),
            Some("no pane 6"),
        ),
    );
}

/// The tenth Pane Number reads 0, and the eleventh and twelfth panes get no
/// badge. `left` is 1000 columns wide, so each of its eight panes keeps room
/// for a badge however a split shares the width.
#[test]
fn the_tenth_pane_reads_zero_and_later_panes_get_no_badge() {
    let mut h = TestHarness::with_size(120, 30);
    h.type_action("SplitRight()");
    h.type_action("SplitRight()");
    let left = h.open_window("left", 1000, 20);
    let dash = h.open_window("dash", 60, 20);
    h.stoat.in_window(dash, |_| ());

    h.stoat.focus_window(left);
    for _ in 0..7 {
        h.type_action("SplitRight()");
    }
    h.stoat.focus_window(MAIN_WINDOW);
    let first = h.stoat.active_workspace().panes.split_pane_ids()[0];
    h.stoat.active_workspace_mut().panes.set_focus(first);
    h.stoat.set_focused_mode("space_pane_display".into());

    let digits = badge_sets(&mut h, [MAIN_WINDOW, left, dash]).map(|badges| {
        badges
            .into_iter()
            .map(|(digit, _)| digit)
            .collect::<Vec<_>>()
    });
    assert_eq!(
        digits,
        [
            vec!['2', '3'],
            vec!['4', '5', '6', '7', '8', '9', '0'],
            vec![]
        ]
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

/// The digit and pane of each badge [`pane_badges`] places in each of
/// `windows`, read from that window's seat.
///
/// Each window paints first, so every pane has its rect.
fn badge_sets(h: &mut TestHarness, windows: [WindowId; 3]) -> [Vec<(char, PaneId)>; 3] {
    for window in windows {
        h.snapshot_window(window);
    }
    windows.map(|window| {
        h.stoat.in_window(window, |stoat| {
            pane_badges(stoat)
                .iter()
                .map(|badge| (badge.digit, badge.pane))
                .collect()
        })
    })
}

/// The text of each popover that each of `windows` sends when it paints.
fn painted_digits<const N: usize>(h: &mut TestHarness, windows: [WindowId; N]) -> [Vec<String>; N] {
    windows.map(|window| {
        painted_popovers(h, window)
            .into_iter()
            .map(|popover| popover.content)
            .collect()
    })
}

/// The popovers `window` sends when it paints.
fn painted_popovers(h: &mut TestHarness, window: WindowId) -> Vec<PopoverCommand> {
    h.stoat.in_window(window, |stoat| {
        stoat.render();
        command::decode_stream(&stoat.surface.apc_scene.all_bytes())
            .into_iter()
            .filter_map(|sent| match sent {
                Command::Popover(popover) => Some(popover),
                _ => None,
            })
            .collect()
    })
}

/// Pin a Global Label in `window`'s column.
fn pin_a_global_label(h: &mut TestHarness, window: WindowId) {
    h.stoat
        .add_global_pane(window, View::Label("pinned".into()))
        .expect("the window is open");
}
