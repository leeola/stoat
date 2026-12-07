use stoat::{
    jumplist_picker::{JumplistPicker, jumplist_target},
    picker::PreviewSource,
};

/// A jump previews the buffer it points into rather than the file behind
/// it, so an edited jump target shows what the reader has on screen.
#[test]
fn a_target_reads_the_live_buffer_over_the_file() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("alpha\nbeta\ngamma\n");
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::MoveDown);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SaveSelection);

    let ws = h.stoat.active_workspace();
    let jumplist = ws.panes.pane(ws.panes.focus()).jumplist.clone();
    let entries = JumplistPicker::entries_from(&jumplist, &ws.buffers);
    let entry = &entries[0];
    assert_eq!(
        jumplist_target(ws, entry),
        Some((PreviewSource::Buffer(entry.buffer_id), entry.line - 1)),
        "the open buffer previews at the jump's 0-based line"
    );
}

/// Drives the paging bindings through the real keymap, which is what proves
/// the def, kind, registration, dispatch arm, and binding all reach each
/// other. The per-picker paging tests exercise the arithmetic. Only a
/// keypress can show the wiring.
#[test]
fn ctrl_f_and_ctrl_b_page_the_jumplist_selection() {
    let mut h = stoat::test_harness::TestHarness::default();
    let lines: String = (0..20)
        .map(|i| format!("line {i} of the buffer\n"))
        .collect();
    h.seed_focused_buffer(&lines);
    for _ in 0..20 {
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SaveSelection);
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::MoveDown);
    }
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenJumplistPicker);
    let _ = h.snapshot();

    let selected = |h: &stoat::test_harness::TestHarness| {
        h.stoat
            .jumplist_picker
            .as_ref()
            .expect("modal open")
            .selected()
    };
    let start = selected(&h);
    let half = h
        .stoat
        .jumplist_picker
        .as_ref()
        .expect("modal open")
        .picker
        .viewport_rows
        .expect("the render stamped the viewport")
        .div_ceil(2)
        .max(1);
    assert!(
        start >= half,
        "the picker opens at the walk cursor with room to page up: {start} < {half}"
    );

    h.type_keys("ctrl-b");
    assert_eq!(
        selected(&h),
        start - half,
        "Ctrl-B pages up by half the rendered list height"
    );

    h.type_keys("ctrl-f");
    assert_eq!(selected(&h), start, "Ctrl-F pages back down");
}

#[test]
fn snapshot_jumplist_picker_listing() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("alpha first line\n    indented mid\nlast line is here\n");
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SaveSelection);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::MoveDown);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SaveSelection);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::MoveDown);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SaveSelection);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenJumplistPicker);
    h.assert_snapshot("jumplist_picker_listing");
}
