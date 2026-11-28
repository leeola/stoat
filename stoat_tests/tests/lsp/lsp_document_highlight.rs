use lsp_types::DocumentHighlightKind;
use std::time::Duration;
use stoat::{
    action_handlers,
    display_map::{HighlightKey, HighlightLayer},
    test_fixture::{open_buffer, seed},
    test_harness::TestHarness,
};

fn enable_document_highlight(h: &TestHarness) {
    use lsp_types::{OneOf, ServerCapabilities};
    h.fake_lsp().set_capabilities(ServerCapabilities {
        document_highlight_provider: Some(OneOf::Left(true)),
        ..Default::default()
    });
}

fn doc_highlight_count(h: &mut TestHarness, layer: HighlightLayer) -> usize {
    let editor = action_handlers::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let snapshot = editor.display_map.snapshot();
    snapshot
        .text_highlights()
        .get(&HighlightKey::layer(layer))
        .map(|hl| hl.1.len())
        .unwrap_or(0)
}

#[test]
fn snapshot_document_highlight_read_write() {
    let mut h = TestHarness::with_size(24, 4);
    enable_document_highlight(&h);
    let root = seed(&mut h, &[("main.rs", "foo bar foo\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_highlights(
        path.to_str().unwrap(),
        0,
        0,
        &[
            (0, 0, 3, DocumentHighlightKind::WRITE),
            (0, 8, 11, DocumentHighlightKind::READ),
        ],
    );
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(250));
    h.assert_snapshot("document_highlight_read_write");
}

#[test]
fn document_highlight_re_requests_on_cursor_move() {
    let mut h = TestHarness::with_size(24, 4);
    enable_document_highlight(&h);
    let root = seed(&mut h, &[("main.rs", "foo bar foo\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    let p = path.to_str().unwrap();
    h.fake_lsp().set_highlights(
        p,
        0,
        0,
        &[
            (0, 0, 3, DocumentHighlightKind::READ),
            (0, 8, 11, DocumentHighlightKind::READ),
        ],
    );
    h.fake_lsp()
        .set_highlights(p, 0, 1, &[(0, 0, 3, DocumentHighlightKind::READ)]);

    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(250));
    assert_eq!(
        doc_highlight_count(&mut h, HighlightLayer::DocumentHighlightRead),
        2
    );

    h.type_keys("l");
    h.advance_clock(Duration::from_millis(250));
    assert_eq!(
        doc_highlight_count(&mut h, HighlightLayer::DocumentHighlightRead),
        1
    );
}

#[test]
fn document_highlight_cleared_in_insert_mode() {
    let mut h = TestHarness::with_size(24, 4);
    enable_document_highlight(&h);
    let root = seed(&mut h, &[("main.rs", "foo bar foo\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_highlights(
        path.to_str().unwrap(),
        0,
        0,
        &[
            (0, 0, 3, DocumentHighlightKind::READ),
            (0, 8, 11, DocumentHighlightKind::READ),
        ],
    );
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(250));
    assert_eq!(
        doc_highlight_count(&mut h, HighlightLayer::DocumentHighlightRead),
        2
    );

    h.type_keys("i");
    assert_eq!(
        doc_highlight_count(&mut h, HighlightLayer::DocumentHighlightRead),
        0
    );
}
