use lsp_types::FoldingRange;
use std::time::Duration;
use stoat::{
    action_handlers,
    test_fixture::{open_buffer, seed},
    test_harness::TestHarness,
};
use stoat_text::{Anchor, Point};

fn enable_folding_range(h: &TestHarness) {
    use lsp_types::{FoldingRangeProviderCapability, ServerCapabilities};
    h.fake_lsp().set_capabilities(ServerCapabilities {
        folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
        ..Default::default()
    });
}

fn crease_point_ranges(h: &mut TestHarness) -> Vec<std::ops::Range<Point>> {
    let editor = action_handlers::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    let resolve = |a: &Anchor| buf_snap.rope().offset_to_point(buf_snap.resolve_anchor(a));
    snapshot
        .crease_snapshot()
        .crease_items_with_offsets(&resolve)
        .into_iter()
        .map(|(_, range)| range)
        .collect()
}

/// A harness with `main.rs` open and a server that answers one range over
/// the three lines of `fn a`.
fn harness_with_one_fold() -> TestHarness {
    let mut h = TestHarness::with_size(40, 10);
    enable_folding_range(&h);
    let root = seed(&mut h, &[("main.rs", "fn a() {\n    x;\n}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_folding_ranges(
        path.to_str().expect("utf8 path"),
        vec![FoldingRange {
            start_line: 0,
            start_character: None,
            end_line: 2,
            end_character: None,
            kind: None,
            collapsed_text: None,
        }],
    );
    h
}

#[test]
fn folding_ranges_land_as_creases() {
    let mut h = harness_with_one_fold();
    h.type_keys("escape");
    let before = h.blocking_calls();
    h.advance_clock(Duration::from_millis(550));
    assert_eq!(
        crease_point_ranges(&mut h),
        vec![Point::new(0, 8)..Point::new(2, 1)]
    );
    assert!(
        h.blocking_calls() > before,
        "and were anchored on the pool rather than the run loop",
    );
}

/// A reply's lines name the text the request measured. An edit that lands
/// while the request is in flight moves that text, and each crease has to
/// move with it rather than stay at the offsets the text had.
///
/// Text typed at either edge of a fold stays outside it. The header line
/// and the closing line keep what was typed on them in view.
#[test]
fn folding_ranges_stay_on_the_text_the_request_measured() {
    let mut h = harness_with_one_fold();

    // Arm the request, then edit the registry directly. That leaves the
    // in-flight task alone. An edit by key replaces it with a new request.
    h.type_keys("escape");
    let buffer_id = action_handlers::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;
    {
        let buffers = &h.stoat.active_workspace().buffers;
        let shared = buffers.get(buffer_id).expect("buffer");
        let mut buffer = shared.write().expect("poisoned");
        // At the end edge after the `}`, at the start edge after the `{`,
        // and a line above the fold.
        buffer.edit(17..17, "Y");
        buffer.edit(8..8, "X");
        buffer.edit(0..0, "// c\n");
    }
    h.advance_clock(Duration::from_millis(550));

    assert_eq!(
        crease_point_ranges(&mut h),
        vec![Point::new(1, 9)..Point::new(3, 1)],
        "the fold moved down a row with the body of fn a, edges excluded",
    );
}
