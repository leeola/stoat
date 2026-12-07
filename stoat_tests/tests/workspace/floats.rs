use ratatui::layout::Rect;
use std::path::PathBuf;
use stoat::{
    EventLoop,
    action_handlers::dispatch,
    buffer::BufferId,
    buffer_lifecycle::{close_buffer_by_id, open_file_in_pane_now},
    buffer_registry::OpenOrigin,
    editor_state::EditorId,
    pane::{FloatSize, PaneId, View},
    term_session::ViewLocation,
    test_fixture::fake_term_session,
    test_harness::TestHarness,
};
use stoat_action::OpenFile;

/// A file shown in a float keeps its editor referenced and its buffer among
/// the ones the parse jobs keep current, and a lookup of the editor's view
/// finds the float's pane in the active tab.
#[test]
fn a_floats_editor_stays_referenced_and_its_buffer_stays_visible() {
    let (mut h, float) = float_over_a_file();
    for _ in 0..8 {
        h.stoat.drive_background();
        h.tick();
    }
    let editor = editor_of(&h, float);
    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            ws.editor_referenced(editor),
            ws.view_location(&View::Editor(editor)),
            ws.buffers.syntax_version(buffer_of(&h, float)).is_some(),
        ),
        (
            true,
            Some(ViewLocation::Pane {
                tab: 0,
                pane: float
            }),
            true
        ),
    );
}

/// Closing the buffer a float shows returns the float to the buffer it
/// showed before, as it returns a split pane.
#[test]
fn closing_a_buffer_a_float_shows_returns_the_float_to_its_prior_buffer() {
    let (mut h, float) = float_over_a_file();
    let split = h.stoat.active_workspace().panes.split_pane_ids()[0];
    let (first, shown) = (buffer_of(&h, split), buffer_of(&h, float));
    close_buffer_by_id(&mut h.stoat, shown);

    assert_eq!(buffer_of(&h, float), first);
}

/// A workspace with a float is not untouched, so a quit saves it.
#[test]
fn a_float_ends_a_workspaces_fresh_state() {
    let mut h = TestHarness::with_size(120, 40);
    let ws = h.stoat.active_workspace_mut();
    let before = ws.is_fresh();
    ws.panes.open_float(FloatSize::Medium);

    assert_eq!([before, ws.is_fresh()], [true, false]);
}

/// A floated terminal draws on the live grid at the cell size, so it fits
/// its pane's own rows and columns rather than the grid stoatty reports for
/// a pooled one.
#[test]
fn a_floated_terminal_fits_its_own_body() {
    let mut h = TestHarness::with_size(120, 40);
    let ws = h.stoat.active_workspace_mut();
    let term = ws.terms.insert(fake_term_session(4, 10).0);
    ws.term_pool_grids.insert(term, (10, 40));
    let float = ws.panes.open_float(FloatSize::Medium);
    ws.panes.pane_mut(float).view = View::Terminal(term);
    ws.layout(Rect::new(0, 0, 120, 40));

    let area = ws.panes.pane(float).area;
    let fitted = &ws.terms[term].term;
    assert_eq!(
        (fitted.rows(), fitted.cols()),
        (usize::from(area.height), usize::from(area.width)),
    );
}

/// A harness whose split pane shows `/float/a.rs` and whose float, opened
/// over it, shows `/float/b.rs`, with the float's id.
fn float_over_a_file() -> (TestHarness, PaneId) {
    let mut h = TestHarness::with_size(120, 40);
    let root = PathBuf::from("/float");
    for name in ["a.rs", "b.rs"] {
        h.fake_fs().insert_file(root.join(name), b"fn f() {}\n");
    }
    dispatch(
        &mut h.stoat,
        &OpenFile {
            path: root.join("a.rs"),
        },
    );
    h.settle();

    let float = h
        .stoat
        .active_workspace_mut()
        .panes
        .open_float(FloatSize::Medium);
    open_file_in_pane_now(&mut h.stoat, float, &root.join("b.rs"), OpenOrigin::Visited)
        .expect("the float opens b.rs");
    h.settle();
    (h, float)
}

/// The editor that `pane` shows.
fn editor_of(h: &TestHarness, pane: PaneId) -> EditorId {
    match h.stoat.active_workspace().panes.pane(pane).view {
        View::Editor(editor) => editor,
        ref other => panic!("the pane shows {other:?}, not an editor"),
    }
}

/// The buffer of the editor that `pane` shows.
fn buffer_of(h: &TestHarness, pane: PaneId) -> BufferId {
    h.stoat.active_workspace().editors[editor_of(h, pane)].buffer_id
}
