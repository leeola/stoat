use std::{ops::Range, path::Path, sync::Arc};
use stoat::{
    action_handlers::movement,
    app::focused_editor_mut,
    diff_map::{
        ChangeKind as DmChangeKind, ChangeSpan, DiffHunk, DiffHunkStatus, DiffMap, ProseChange,
        TokenDetail,
    },
    pane::View,
    test_harness::{
        LARGE_TEXT_ROWS, TestHarness,
        editor::{focused_buffer_path, focused_head_row},
        large_text,
    },
};
use stoat_language::structural_diff::{BufferRef, MoveMetadata, MoveSource, Side};

fn install_moved_hunk_to_other_file(
    h: &mut TestHarness,
    moved_line: u32,
    target_path: &Path,
    target_line: u32,
) {
    let buffer_ref = BufferRef {
        path: target_path.to_path_buf(),
        fingerprint: [7u8; 32],
    };
    let metadata = Arc::new(MoveMetadata {
        sources: vec![MoveSource {
            buffer: Some(buffer_ref),
            side: Side::Lhs,
            byte_range: 0..0,
            line_range: target_line..(target_line + 1),
        }],
    });
    let detail = Arc::new(TokenDetail {
        buffer_spans: vec![ChangeSpan {
            byte_range: 0..0,
            kind: DmChangeKind::Moved,
            move_metadata: Some(metadata),
            prose: ProseChange::None,
        }],
        base_spans: Vec::new(),
        tree: false,
    });
    let hunk = DiffHunk {
        status: DiffHunkStatus::Moved,
        unstaged_lines: std::iter::once(moved_line..(moved_line + 1)).collect(),
        marked_rows: Vec::new(),
        relocated_rows: Vec::new(),
        buffer_start_line: moved_line,
        buffer_line_range: moved_line..(moved_line + 1),
        base_byte_range: 0..0,
        anchor_range: None,
        token_detail: Some(detail),
    };
    let dm = DiffMap::from_hunks([hunk], None);
    let ws = h.stoat.active_workspace();
    let focused = ws.panes.focus();
    let editor_id = match ws.panes.pane(focused).view {
        View::Editor(id) => id,
        _ => panic!("focused pane is not an editor"),
    };
    let buffer_id = ws.editors[editor_id].buffer_id;
    let buffer = ws.buffers.get(buffer_id).expect("buffer");
    let mut guard = buffer.write().expect("poisoned");
    guard.diff_map = Some(dm);
}

/// Install `dm` onto the focused editor's buffer.
fn attach_diff_map(h: &mut TestHarness, dm: DiffMap) {
    let ws = h.stoat.active_workspace();
    let focused = ws.panes.focus();
    let editor_id = match ws.panes.pane(focused).view {
        View::Editor(id) => id,
        _ => panic!("focused pane is not an editor"),
    };
    let buffer_id = ws.editors[editor_id].buffer_id;
    let buffer = ws.buffers.get(buffer_id).expect("buffer");
    buffer.write().expect("poisoned").diff_map = Some(dm);
}

/// A one-source Moved hunk over line `moved_line`, plus its `TokenDetail`.
/// `buffer_spans_present` selects the moved-to (RHS) side vs. the moved-away
/// (LHS) base side, and an empty `line_range` makes it a seam.
fn moved_hunk(line_range: Range<u32>, buffer_spans_present: bool, source: MoveSource) -> DiffHunk {
    let span = ChangeSpan {
        byte_range: 0..0,
        kind: DmChangeKind::Moved,
        move_metadata: Some(Arc::new(MoveMetadata {
            sources: vec![source],
        })),
        prose: ProseChange::None,
    };
    let (buffer_spans, base_spans) = if buffer_spans_present {
        (vec![span], Vec::new())
    } else {
        (Vec::new(), vec![span])
    };
    DiffHunk {
        status: DiffHunkStatus::Moved,
        unstaged_lines: vec![line_range.clone()],
        marked_rows: Vec::new(),
        relocated_rows: Vec::new(),
        buffer_start_line: line_range.start,
        buffer_line_range: line_range,
        base_byte_range: 0..0,
        anchor_range: None,
        token_detail: Some(Arc::new(TokenDetail {
            buffer_spans,
            base_spans,
            tree: false,
        })),
    }
}

fn intra_source(line: u32) -> MoveSource {
    MoveSource {
        buffer: None,
        side: Side::Lhs,
        byte_range: 0..0,
        line_range: line..(line + 1),
    }
}

#[test]
fn move_nav_jumps_to_foreign_buffer_path() {
    let mut h = TestHarness::with_size(40, 10);
    let a_path = h.write_file("a.rs", "a0\na1\na2\na3\na4\n");
    let b_path = h.write_file("b.rs", "b0\nb1\nb2\nb3\nb4\n");
    h.open_file(&a_path);
    install_moved_hunk_to_other_file(&mut h, 2, &b_path, 3);

    {
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        movement::set_cursor_row(editor, 2);
    }
    assert_eq!(
        focused_head_row(&mut h.stoat),
        2,
        "cursor on the moved hunk in a.rs"
    );

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpToMoveSource);

    assert_eq!(
        focused_buffer_path(&h.stoat),
        b_path,
        "focused pane switched to b.rs"
    );
    assert_eq!(
        focused_head_row(&mut h.stoat),
        3,
        "cursor on the source line in b.rs"
    );
}

#[test]
fn move_nav_lands_in_a_large_closed_file() {
    let mut h = TestHarness::with_size(40, 10);
    let small = h.write_file("small.txt", "moved\n");
    let big = h.write_file("big.txt", &large_text("moved"));
    h.open_file(&small);
    install_moved_hunk_to_other_file(&mut h, 0, &big, LARGE_TEXT_ROWS);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpToMoveSource);
    assert_eq!(
        (
            focused_buffer_path(&h.stoat),
            focused_head_row(&mut h.stoat)
        ),
        (big, LARGE_TEXT_ROWS),
    );
}

#[test]
fn move_nav_intra_file_stays_in_buffer() {
    let mut h = TestHarness::with_size(40, 10);
    let a_path = h.write_file("a.rs", "a0\na1\na2\na3\na4\n");
    h.open_file(&a_path);

    let metadata = Arc::new(MoveMetadata {
        sources: vec![MoveSource {
            buffer: None,
            side: Side::Lhs,
            byte_range: 0..0,
            line_range: 4..5,
        }],
    });
    let detail = Arc::new(TokenDetail {
        buffer_spans: vec![ChangeSpan {
            byte_range: 0..0,
            kind: DmChangeKind::Moved,
            move_metadata: Some(metadata),
            prose: ProseChange::None,
        }],
        base_spans: Vec::new(),
        tree: false,
    });
    let hunk = DiffHunk {
        status: DiffHunkStatus::Moved,
        unstaged_lines: std::iter::once(2..3).collect(),
        marked_rows: Vec::new(),
        relocated_rows: Vec::new(),
        buffer_start_line: 2,
        buffer_line_range: 2..3,
        base_byte_range: 0..0,
        anchor_range: None,
        token_detail: Some(detail),
    };
    {
        let dm = DiffMap::from_hunks([hunk], None);
        let ws = h.stoat.active_workspace();
        let focused = ws.panes.focus();
        let editor_id = match ws.panes.pane(focused).view {
            View::Editor(id) => id,
            _ => panic!("focused pane is not an editor"),
        };
        let buffer_id = ws.editors[editor_id].buffer_id;
        let buffer = ws.buffers.get(buffer_id).expect("buffer");
        let mut guard = buffer.write().expect("poisoned");
        guard.diff_map = Some(dm);
    }

    {
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        movement::set_cursor_row(editor, 2);
    }
    assert_eq!(focused_head_row(&mut h.stoat), 2);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpToMoveSource);

    assert_eq!(
        focused_buffer_path(&h.stoat),
        a_path,
        "stayed in a.rs (intra-file move)"
    );
    assert_eq!(
        focused_head_row(&mut h.stoat),
        4,
        "cursor on the source line in a.rs"
    );
}

#[test]
fn move_nav_target_from_moved_away_seam() {
    let mut h = TestHarness::with_size(40, 10);
    let path = h.write_file("a.rs", "a0\na1\na2\na3\na4\n");
    h.open_file(&path);

    // An LHS-only seam at line 1 whose base-side metadata points at the
    // moved-to counterpart on line 4.
    let hunk = moved_hunk(
        1..1,
        false,
        MoveSource {
            buffer: None,
            side: Side::Rhs,
            byte_range: 0..0,
            line_range: 4..5,
        },
    );
    attach_diff_map(&mut h, DiffMap::from_hunks([hunk], None));

    {
        let editor = focused_editor_mut(&mut h.stoat).expect("editor");
        movement::set_cursor_row(editor, 1);
    }
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpToMoveTarget);
    assert_eq!(
        focused_head_row(&mut h.stoat),
        4,
        "M from the moved-away seam jumps to the moved-to line"
    );
}

#[test]
fn move_nav_target_from_intra_file_source() {
    let mut h = TestHarness::with_size(40, 10);
    let path = h.write_file("a.rs", "a0\na1\na2\na3\na4\n");
    h.open_file(&path);

    // The moved-to hunk sits on line 3. Its metadata records the source on
    // line 1, where no hunk sits (consumed into the moved-to hunk).
    let hunk = moved_hunk(3..4, true, intra_source(1));
    attach_diff_map(&mut h, DiffMap::from_hunks([hunk], None));

    {
        let editor = focused_editor_mut(&mut h.stoat).expect("editor");
        movement::set_cursor_row(editor, 1);
    }
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpToMoveTarget);
    assert_eq!(
        focused_head_row(&mut h.stoat),
        3,
        "M from an intra-file source jumps forward to the moved-to line"
    );
}

#[test]
fn move_nav_cycles_two_sources() {
    let mut h = TestHarness::with_size(40, 10);
    let path = h.write_file("a.rs", "a0\na1\na2\na3\na4\n");
    h.open_file(&path);

    // A moved-to hunk on line 2 with two intra-file source candidates.
    let hunk = DiffHunk {
        token_detail: Some(Arc::new(TokenDetail {
            buffer_spans: vec![ChangeSpan {
                byte_range: 0..0,
                kind: DmChangeKind::Moved,
                move_metadata: Some(Arc::new(MoveMetadata {
                    sources: vec![intra_source(0), intra_source(4)],
                })),
                prose: ProseChange::None,
            }],
            base_spans: Vec::new(),
            tree: false,
        })),
        ..moved_hunk(2..3, true, intra_source(0))
    };
    attach_diff_map(&mut h, DiffMap::from_hunks([hunk], None));

    // Each jump lands on a source and moves the cursor, so return to the
    // moved-to line before the next to keep cycling from the same hunk.
    let mut jump = |action: &dyn stoat_action::Action| -> u32 {
        {
            let editor = focused_editor_mut(&mut h.stoat).expect("editor");
            movement::set_cursor_row(editor, 2);
        }
        stoat::action_handlers::dispatch(&mut h.stoat, action);
        focused_head_row(&mut h.stoat)
    };
    assert_eq!(
        jump(&stoat_action::JumpToNextMoveSource),
        0,
        "first next -> source 0"
    );
    assert_eq!(
        jump(&stoat_action::JumpToNextMoveSource),
        4,
        "second next -> source 1"
    );
    assert_eq!(
        jump(&stoat_action::JumpToNextMoveSource),
        0,
        "third next wraps"
    );
    assert_eq!(
        jump(&stoat_action::JumpToPrevMoveSource),
        4,
        "prev steps back"
    );
}
