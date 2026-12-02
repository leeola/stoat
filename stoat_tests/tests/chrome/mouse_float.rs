use crossterm::event::{MouseButton, MouseEventKind};
use lsp_types::{Diagnostic, DiagnosticSeverity, Position, Range};
use ratatui::layout::Rect;
use std::path::{Path, PathBuf};
use stoat::{
    action_handlers::dispatch,
    buffer_lifecycle::open_file_in_pane_now,
    buffer_registry::OpenOrigin,
    diff_changes,
    pane::{float_rects, FloatRects, FloatSize, PaneId, View},
    render::commits::commits_separator,
    test_fixture::mouse_event,
    test_harness::TestHarness,
    EventLoop,
};
use stoat_action::{OpenFile, SplitRight};
use stoat_config::MinimapMode;
use stoat_text::Point;

/// A press on a float's header focuses the float and moves no cursor, since
/// the header holds no text and covers the split pane under it.
#[test]
fn a_press_on_a_floats_header_focuses_it_and_moves_no_cursor() {
    let (mut h, split, float) = with_float(split_harness(160, 50), FloatSize::Medium);
    let header = rects(&h, float).header;
    let before = [cursor(&mut h, split), cursor(&mut h, float)];
    press(&mut h, header.x + 20, header.y);

    assert_eq!(
        (focus(&h), [cursor(&mut h, split), cursor(&mut h, float)]),
        (float, before),
    );
}

/// A press in the body of a float the focus is not in focuses the float and
/// places its cursor on the cell pressed, and the pane under it keeps its
/// cursor.
#[test]
fn a_press_in_a_floats_body_focuses_it_and_places_its_cursor() {
    let (mut h, split, float) = with_float(split_harness(160, 50), FloatSize::Medium);
    let (body, gutter) = (rects(&h, float).body, gutter_width(&h, float));
    press(&mut h, body.x + gutter + 4, body.y + 3);

    assert_eq!(
        (focus(&h), cursor(&mut h, float), cursor(&mut h, split)),
        (float, Point::new(3, 4), Point::new(0, 0)),
    );
}

/// A press beside a float focuses the split pane under the pointer, and the
/// float stays open.
#[test]
fn a_press_beside_a_float_focuses_the_pane_under_the_pointer() {
    let (mut h, split, float) = with_float(split_harness(160, 50), FloatSize::Medium);
    h.stoat.active_workspace_mut().panes.set_focus(float);
    press(&mut h, 10, 10);

    assert_eq!(
        (focus(&h), h.stoat.active_workspace().panes.float_ids()),
        (split, vec![float]),
    );
}

/// A wheel notch over a float scrolls the float three rows, and the split
/// pane under it holds its place.
#[test]
fn a_wheel_over_a_float_scrolls_the_float_and_not_the_pane_behind() {
    let (mut h, split, float) = with_float(split_harness(160, 50), FloatSize::Medium);
    let body = rects(&h, float).body;
    h.stoat.update(mouse_event(
        MouseEventKind::ScrollDown,
        body.x + 10,
        body.y + 5,
    ));

    assert_eq!((scroll_row(&h, float), scroll_row(&h, split)), (3, 0));
}

/// A wheel or a press where two floats overlap lands on the upper one. A
/// press where the lower float shows beside the upper one's box focuses the
/// lower float and raises it to the top of the stack.
#[test]
fn the_pointer_lands_on_the_topmost_float_and_a_press_raises_it() {
    let (h, _, lower) = with_float(split_harness(160, 50), FloatSize::Largest);
    let (mut h, _, upper) = with_float(h, FloatSize::Medium);
    let bodies = [rects(&h, upper).body, rects(&h, lower).body];
    h.stoat.update(mouse_event(
        MouseEventKind::ScrollDown,
        bodies[0].x + 2,
        bodies[0].y + 1,
    ));
    let wheeled = (scroll_row(&h, upper), scroll_row(&h, lower));
    let pressed = bodies.map(|body| {
        press(&mut h, body.x + 2, body.y + 1);
        (focus(&h), stack(&h))
    });

    assert_eq!(
        (wheeled, pressed),
        (
            (3, 0),
            [(upper, vec![lower, upper]), (lower, vec![upper, lower])]
        ),
    );
}

/// A drag that leaves the split pane for a float extends no selection under
/// the float. A drag in the body of the focused float extends the float's own
/// selection, whose cursor sits on the last cell it takes, one left of the
/// drag's end.
#[test]
fn a_drag_over_a_float_reaches_the_float_alone() {
    let (mut h, split, float) = with_float(split_harness(160, 50), FloatSize::Medium);
    let (area, gutter) = (pane_area(&h, split), gutter_width(&h, split));
    let (body, float_gutter) = (rects(&h, float).body, gutter_width(&h, float));
    press(&mut h, area.x + gutter + 4, area.y + 20);
    drag(&mut h, body.x + 20, area.y + 20);
    let held = cursor(&mut h, split);
    press(&mut h, body.x + float_gutter + 2, body.y + 1);
    drag(&mut h, body.x + float_gutter + 6, body.y + 3);

    assert_eq!(
        (held, cursor(&mut h, float)),
        (Point::new(20, 4), Point::new(3, 5)),
    );
}

/// The divider between two split panes takes no press where a float's body
/// covers it, so the press arms no drag and focuses the float.
#[test]
fn a_press_on_a_float_over_a_divider_arms_no_drag() {
    let mut h = split_harness(160, 50);
    dispatch(&mut h.stoat, &SplitRight);
    h.settle();
    let (mut h, _, float) = with_float(h, FloatSize::Medium);
    let row = rects(&h, float).body.y + 10;
    let column = (0..160)
        .find(|&x| {
            h.stoat
                .active_workspace()
                .panes
                .divider_at(x, row)
                .is_some()
        })
        .expect("a divider crosses the row");
    press(&mut h, column, row);

    assert_eq!((h.stoat.divider_drag, focus(&h)), (None, float));
}

/// A split pane's minimap strip takes no press where a float covers it, so
/// the press scrubs nothing and focuses the float. A 240 column window gives
/// each of two split panes the width a strip needs.
#[test]
fn a_press_on_a_float_over_a_minimap_strip_scrubs_nothing() {
    let mut h = split_harness(240, 50);
    h.stoat.minimap_override = None;
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    dispatch(&mut h.stoat, &SplitRight);
    h.settle();
    let left = h.stoat.active_workspace().panes.split_pane_ids()[0];
    h.stoat.active_workspace_mut().panes.set_focus(left);
    let (mut h, _, float) = with_float(h, FloatSize::Medium);
    let View::Editor(editor) = h.stoat.active_workspace().panes.pane(left).view else {
        panic!("the left pane shows an editor");
    };
    let strip = h.stoat.active_workspace().editors[editor]
        .minimap_rect
        .expect("the left pane paints a strip");
    let row = rects(&h, float).body.y + 10;
    press(&mut h, strip.x, row);

    assert_eq!((h.stoat.minimap_drag, focus(&h)), (None, float));
}

/// The pointer over a float raises no hover in the focused pane under it,
/// where the same line's diagnostic beside the float raises its hover. Once
/// the float holds the focus, a diagnostic in its own body raises the hover.
#[test]
fn a_pointer_over_a_float_raises_no_hover_in_the_pane_under_it() {
    let (mut h, split, float) = with_float(split_harness(160, 50), FloatSize::Medium);
    h.seed_diagnostics(
        "/float/pane.txt",
        vec![diagnostic(20, 0, 5), diagnostic(20, 50, 60)],
    );
    h.seed_diagnostics("/float/float.txt", vec![diagnostic(2, 0, 5)]);
    let (area, gutter) = (pane_area(&h, split), gutter_width(&h, split));
    let (body, float_gutter) = (rects(&h, float).body, gutter_width(&h, float));
    let hover = |h: &mut TestHarness, column: u16, row: u16| {
        h.stoat
            .update(mouse_event(MouseEventKind::Moved, column, row));
        (h.stoat.hover_cell.is_some(), h.stoat.hover_diag)
    };
    let beside = hover(&mut h, area.x + gutter + 2, area.y + 20);
    let under = hover(&mut h, area.x + gutter + 55, area.y + 20);
    h.stoat.active_workspace_mut().panes.set_focus(float);
    let inside = hover(&mut h, body.x + float_gutter + 2, body.y + 2);

    assert_eq!(
        [beside, under, inside],
        [(true, Some(0)), (false, None), (true, Some(0))],
    );
}

/// A commits screen in the focused pane reads neither a wheel nor a press on
/// a float over it, so the wheel scrolls the float and a press over the
/// screen's separator focuses the float and arms no drag.
#[test]
fn a_screen_under_a_float_reads_no_wheel_or_press_on_it() {
    let (mut h, split, float) = with_float(split_harness(120, 40), FloatSize::Medium);
    let files: &[(&str, &str)] = &[("a.rs", "fn a() {}\n")];
    h.seed_linear_history(
        "/repo",
        &[
            ("c0", "commit 0", files),
            ("c1", "commit 1", files),
            ("c2", "commit 2", files),
        ],
    );
    h.open_commits("/repo");
    let separator = commits_separator(pane_area(&h, split), h.stoat.commits_split)
        .expect("the commits screen has two sides")
        .line;
    let row = rects(&h, float).body.y + 4;
    h.stoat
        .update(mouse_event(MouseEventKind::ScrollDown, separator - 3, row));
    let selected = h
        .stoat
        .active_workspace()
        .focused_commits()
        .expect("the commits screen holds the focus")
        .selected;
    let wheeled = (selected, scroll_row(&h, float));
    press(&mut h, separator, row);

    assert_eq!(
        (wheeled, h.stoat.commits_separator_drag, focus(&h)),
        ((0, 3), false, float),
    );
}

/// A plain-terminal `width` by `height` harness whose split pane shows
/// `/float/pane.txt`, with `/float/float.txt` on disk and no minimap strip.
fn split_harness(width: u16, height: u16) -> TestHarness {
    let mut h = TestHarness::with_size(width, height);
    h.stoat.stoatty = false;
    h.stoat.minimap_override = Some(false);
    let root = PathBuf::from("/float");
    for name in ["pane", "float"] {
        h.fake_fs()
            .insert_file(root.join(format!("{name}.txt")), lines_of(name));
    }
    h.stoat.active_workspace_mut().git_root = root.clone();
    dispatch(
        &mut h.stoat,
        &OpenFile {
            path: root.join("pane.txt"),
        },
    );
    h.settle();
    h
}

/// Sixty lines of 63 columns, each reading `name` and its number, short
/// enough that no line wraps in a Medium float.
fn lines_of(name: &str) -> String {
    (0..60)
        .map(|line| format!("{:<63}\n", format!("{name} {line:02}")))
        .collect()
}

/// `h` with a float of `size` over its split layout showing
/// `/float/float.txt`, the focus back on the split pane that held it, and a
/// frame painted. Answers that split pane and the float.
fn with_float(mut h: TestHarness, size: FloatSize) -> (TestHarness, PaneId, PaneId) {
    let split = h.stoat.active_workspace().panes.focus();
    let float = h.stoat.active_workspace_mut().panes.open_float(size);
    open_file_in_pane_now(
        &mut h.stoat,
        float,
        Path::new("/float/float.txt"),
        OpenOrigin::Visited,
    )
    .expect("the float opens its file");
    h.settle();
    h.stoat.active_workspace_mut().panes.set_focus(split);
    h.stoat.render();
    (h, split, float)
}

fn rects(h: &TestHarness, float: PaneId) -> FloatRects {
    float_rects(
        h.stoat
            .active_workspace()
            .panes
            .float_outer(float)
            .expect("the float's box"),
    )
}

fn press(h: &mut TestHarness, column: u16, row: u16) {
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        column,
        row,
    ));
}

fn drag(h: &mut TestHarness, column: u16, row: u16) {
    h.stoat.update(mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        column,
        row,
    ));
}

fn focus(h: &TestHarness) -> PaneId {
    h.stoat.active_workspace().panes.focus()
}

/// The floats from the bottom of the stack to the top.
fn stack(h: &TestHarness) -> Vec<PaneId> {
    h.stoat
        .active_workspace()
        .panes
        .float_stack()
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

fn pane_area(h: &TestHarness, pane: PaneId) -> Rect {
    h.stoat.active_workspace().panes.pane(pane).area
}

fn cursor(h: &mut TestHarness, pane: PaneId) -> Point {
    let ws = h.stoat.active_workspace_mut();
    let View::Editor(id) = ws.panes.pane(pane).view else {
        panic!("the pane shows an editor");
    };
    diff_changes::cursor_point(&mut ws.editors[id])
}

fn scroll_row(h: &TestHarness, pane: PaneId) -> u32 {
    let ws = h.stoat.active_workspace();
    let View::Editor(id) = ws.panes.pane(pane).view else {
        panic!("the pane shows an editor");
    };
    ws.editors[id].scroll_row
}

fn gutter_width(h: &TestHarness, pane: PaneId) -> u16 {
    let ws = h.stoat.active_workspace();
    let View::Editor(id) = ws.panes.pane(pane).view else {
        panic!("the pane shows an editor");
    };
    ws.editors[id].gutter_width
}

/// An error on `line` from character `start` up to `end`.
fn diagnostic(line: u32, start: u32, end: u32) -> Diagnostic {
    Diagnostic {
        range: Range {
            start: Position {
                line,
                character: start,
            },
            end: Position {
                line,
                character: end,
            },
        },
        severity: Some(DiagnosticSeverity::ERROR),
        ..Default::default()
    }
}
