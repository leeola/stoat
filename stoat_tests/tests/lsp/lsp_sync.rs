use lsp_types::{Range, TextDocumentSyncKind};
use std::{sync::Arc, time::Duration};
use stoat::{
    lsp::sync::notify_buffer_changes_pending,
    test_fixture::{open_buffer, seed},
    test_harness::TestHarness,
};

fn edit_buffer(h: &mut TestHarness, range: std::ops::Range<usize>, text: &str) {
    h.edit_focused(range, text);
}

fn arm_change(h: &mut TestHarness) {
    notify_buffer_changes_pending(&mut h.stoat);
}

#[test]
fn did_change_fires_after_debounce_window() {
    let mut h = TestHarness::with_size(80, 24);
    h.fake_lsp()
        .set_text_document_sync(TextDocumentSyncKind::FULL);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);
    open_buffer(&mut h, root.join("a.rs"));
    edit_buffer(&mut h, 0..0, "// hi\n");
    arm_change(&mut h);
    h.advance_clock(Duration::from_millis(60));
    let changes = h.fake_lsp().observed_changes();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].text_document.version, 1);
    assert_eq!(changes[0].content_changes.len(), 1);
    assert_eq!(changes[0].content_changes[0].range, None);
    assert_eq!(changes[0].content_changes[0].text, "// hi\nfn a() {}\n");
}

#[test]
fn did_change_coalesces_rapid_edits() {
    let mut h = TestHarness::with_size(80, 24);
    h.fake_lsp()
        .set_text_document_sync(TextDocumentSyncKind::FULL);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);
    open_buffer(&mut h, root.join("a.rs"));
    edit_buffer(&mut h, 0..0, "//1\n");
    arm_change(&mut h);
    h.advance_clock(Duration::from_millis(20));
    edit_buffer(&mut h, 0..0, "//2\n");
    arm_change(&mut h);
    h.advance_clock(Duration::from_millis(60));
    let changes = h.fake_lsp().observed_changes();
    assert_eq!(changes.len(), 1, "second edit must cancel the first timer");
    assert_eq!(changes[0].content_changes[0].text, "//2\n//1\nfn a() {}\n");
}

#[test]
fn did_change_skipped_when_sync_kind_is_none() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);
    open_buffer(&mut h, root.join("a.rs"));
    edit_buffer(&mut h, 0..0, "// hi\n");
    arm_change(&mut h);
    h.advance_clock(Duration::from_millis(60));
    assert!(h.fake_lsp().observed_changes().is_empty());
}

#[test]
fn did_change_shapes_params_per_host_sync_kind() {
    use stoat::lsp::registry::ServerSelector;

    let mut h = TestHarness::with_size(80, 24);
    let full = Arc::new(stoat::host::FakeLsp::new());
    full.set_text_document_sync(TextDocumentSyncKind::FULL);
    let incremental = Arc::new(stoat::host::FakeLsp::new());
    incremental.set_text_document_sync(TextDocumentSyncKind::INCREMENTAL);
    h.stoat.lsp_registry.insert("full".into(), full.clone());
    h.stoat
        .lsp_registry
        .insert("incremental".into(), incremental.clone());
    h.stoat.lsp_registry.set_selectors(
        "rust".into(),
        vec![
            ServerSelector::all("full".into()),
            ServerSelector::all("incremental".into()),
        ],
    );

    let root = seed(&mut h, &[("a.rs", "abc\n")]);
    open_buffer(&mut h, root.join("a.rs"));
    edit_buffer(&mut h, 0..0, "X");
    arm_change(&mut h);
    h.advance_clock(Duration::from_millis(60));

    let full_changes = full.observed_changes();
    assert_eq!(full_changes.len(), 1);
    assert_eq!(
        full_changes[0].content_changes[0].range, None,
        "the FULL host receives whole-document text"
    );
    assert_eq!(full_changes[0].content_changes[0].text, "Xabc\n");

    let inc_changes = incremental.observed_changes();
    assert_eq!(inc_changes.len(), 1);
    assert_eq!(
        inc_changes[0].content_changes[0].range,
        Some(Range::new(
            lsp_types::Position::new(0, 0),
            lsp_types::Position::new(0, 0),
        )),
        "the INCREMENTAL host receives a ranged change for the same edit"
    );
    assert_eq!(inc_changes[0].content_changes[0].text, "X");
}

#[test]
fn did_change_reaches_the_full_host_past_a_sync_none_peer() {
    use stoat::lsp::registry::ServerSelector;

    let mut h = TestHarness::with_size(80, 24);
    // No sync set defaults to NONE.
    let none = Arc::new(stoat::host::FakeLsp::new());
    let full = Arc::new(stoat::host::FakeLsp::new());
    full.set_text_document_sync(TextDocumentSyncKind::FULL);
    h.stoat.lsp_registry.insert("none".into(), none.clone());
    h.stoat.lsp_registry.insert("full".into(), full.clone());
    h.stoat.lsp_registry.set_selectors(
        "rust".into(),
        vec![
            ServerSelector::all("none".into()),
            ServerSelector::all("full".into()),
        ],
    );

    let root = seed(&mut h, &[("a.rs", "abc\n")]);
    open_buffer(&mut h, root.join("a.rs"));
    edit_buffer(&mut h, 0..0, "X");
    arm_change(&mut h);
    h.advance_clock(Duration::from_millis(60));

    let full_changes = full.observed_changes();
    assert_eq!(
        full_changes.len(),
        1,
        "the FULL host gets the change even though a sync-NONE peer sorts first"
    );
    assert_eq!(full_changes[0].content_changes[0].text, "Xabc\n");
    assert!(
        none.observed_changes().is_empty(),
        "the sync-NONE host takes no change"
    );
}

#[test]
fn did_change_independent_per_buffer() {
    let mut h = TestHarness::with_size(80, 24);
    h.fake_lsp()
        .set_text_document_sync(TextDocumentSyncKind::FULL);
    let root = seed(&mut h, &[("a.rs", "x\n"), ("b.rs", "y\n")]);
    open_buffer(&mut h, root.join("a.rs"));
    edit_buffer(&mut h, 0..0, "A");
    open_buffer(&mut h, root.join("b.rs"));
    edit_buffer(&mut h, 0..0, "B");
    arm_change(&mut h);
    h.advance_clock(Duration::from_millis(60));
    let mut changes = h.fake_lsp().observed_changes();
    changes.sort_by(|a, b| {
        a.text_document
            .uri
            .as_str()
            .cmp(b.text_document.uri.as_str())
    });
    assert_eq!(changes.len(), 2);
    assert!(changes[0].text_document.uri.as_str().ends_with("/a.rs"));
    assert_eq!(changes[0].content_changes[0].text, "Ax\n");
    assert!(changes[1].text_document.uri.as_str().ends_with("/b.rs"));
    assert_eq!(changes[1].content_changes[0].text, "By\n");
}

#[test]
fn did_change_incremental_single_insertion() {
    let mut h = TestHarness::with_size(80, 24);
    h.fake_lsp()
        .set_text_document_sync(TextDocumentSyncKind::INCREMENTAL);
    let root = seed(&mut h, &[("a.rs", "abc\n")]);
    open_buffer(&mut h, root.join("a.rs"));
    edit_buffer(&mut h, 0..0, "X");
    arm_change(&mut h);
    h.advance_clock(Duration::from_millis(60));
    let changes = h.fake_lsp().observed_changes();
    assert_eq!(changes.len(), 1);
    let cc = &changes[0].content_changes;
    assert_eq!(cc.len(), 1, "single insertion -> single content_change");
    assert_eq!(cc[0].text, "X");
    assert_eq!(
        cc[0].range,
        Some(Range::new(
            lsp_types::Position::new(0, 0),
            lsp_types::Position::new(0, 0),
        )),
    );
}

#[test]
fn did_change_incremental_single_deletion() {
    let mut h = TestHarness::with_size(80, 24);
    h.fake_lsp()
        .set_text_document_sync(TextDocumentSyncKind::INCREMENTAL);
    let root = seed(&mut h, &[("a.rs", "abc\n")]);
    open_buffer(&mut h, root.join("a.rs"));
    edit_buffer(&mut h, 1..2, "");
    arm_change(&mut h);
    h.advance_clock(Duration::from_millis(60));
    let changes = h.fake_lsp().observed_changes();
    assert_eq!(changes.len(), 1);
    let cc = &changes[0].content_changes;
    assert_eq!(cc.len(), 1);
    assert_eq!(cc[0].text, "");
    assert_eq!(
        cc[0].range,
        Some(Range::new(
            lsp_types::Position::new(0, 1),
            lsp_types::Position::new(0, 2),
        )),
    );
}

#[test]
fn did_change_incremental_reverts_typed_text_after_undo() {
    let mut h = TestHarness::with_size(80, 24);
    h.fake_lsp()
        .set_text_document_sync(TextDocumentSyncKind::INCREMENTAL);
    let root = seed(&mut h, &[("a.rs", "abc\n")]);
    open_buffer(&mut h, root.join("a.rs"));

    edit_buffer(&mut h, 0..0, "X");
    arm_change(&mut h);
    h.advance_clock(Duration::from_millis(60));

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Undo);
    arm_change(&mut h);
    h.advance_clock(Duration::from_millis(60));

    let changes = h.fake_lsp().observed_changes();
    assert_eq!(
        changes.len(),
        2,
        "the undo sends its own incremental change"
    );
    let cc = &changes[1].content_changes;
    assert_eq!(cc.len(), 1, "reverting the insertion is one deletion");
    assert_eq!(cc[0].text, "");
    assert_eq!(
        cc[0].range,
        Some(Range::new(
            lsp_types::Position::new(0, 0),
            lsp_types::Position::new(0, 1),
        )),
        "the deletion covers the typed X",
    );
}

#[test]
fn did_change_incremental_subsequent_dispatch_starts_from_last_delivered() {
    let mut h = TestHarness::with_size(80, 24);
    h.fake_lsp()
        .set_text_document_sync(TextDocumentSyncKind::INCREMENTAL);
    let root = seed(&mut h, &[("a.rs", "abc\n")]);
    open_buffer(&mut h, root.join("a.rs"));

    edit_buffer(&mut h, 0..0, "X");
    arm_change(&mut h);
    h.advance_clock(Duration::from_millis(60));
    let after_first = h.fake_lsp().observed_changes();
    assert_eq!(after_first.len(), 1);
    assert!(after_first[0].content_changes.iter().any(|c| c.text == "X"));

    edit_buffer(&mut h, 4..4, "Z");
    arm_change(&mut h);
    h.advance_clock(Duration::from_millis(60));
    let all = h.fake_lsp().observed_changes();
    assert_eq!(all.len(), 2);
    let second = &all[1];
    for change in &second.content_changes {
        assert_ne!(
            change.text, "X",
            "second dispatch must not redeliver the prior insertion",
        );
    }
    assert_eq!(second.content_changes.len(), 1);
    assert_eq!(second.content_changes[0].text, "Z");
    assert_eq!(
        second.content_changes[0].range,
        Some(Range::new(
            lsp_types::Position::new(0, 4),
            lsp_types::Position::new(0, 4),
        )),
    );
}

/// The payload is shaped when the timer fires rather than when a keystroke
/// armed it, so a window holding several edits produces one set of changes
/// covering all of them against what the server was last given.
#[test]
fn did_change_incremental_coalesces_rapid_edits() {
    let mut h = TestHarness::with_size(80, 24);
    h.fake_lsp()
        .set_text_document_sync(TextDocumentSyncKind::INCREMENTAL);
    let root = seed(&mut h, &[("a.rs", "abc\n")]);
    open_buffer(&mut h, root.join("a.rs"));

    // A delivered baseline first, so the window below measures against text
    // the server actually holds rather than against an empty document.
    edit_buffer(&mut h, 0..0, "X");
    arm_change(&mut h);
    h.advance_clock(Duration::from_millis(60));
    assert_eq!(h.fake_lsp().observed_changes().len(), 1);

    // Two edits inside one debounce window. The first arms the timer, the
    // second replaces the task holding it.
    edit_buffer(&mut h, 4..4, "Y");
    arm_change(&mut h);
    h.advance_clock(Duration::from_millis(20));
    edit_buffer(&mut h, 5..5, "Z");
    arm_change(&mut h);
    h.advance_clock(Duration::from_millis(60));

    let all = h.fake_lsp().observed_changes();
    assert_eq!(all.len(), 2, "the window delivered one payload, not two");
    assert_eq!(
        all[1]
            .content_changes
            .iter()
            .map(|c| c.text.clone())
            .collect::<Vec<_>>(),
        ["YZ"],
        "covering both edits, and neither redelivering the baseline's X",
    );
}

#[test]
fn did_change_incremental_replacement_carries_its_new_text() {
    let mut h = TestHarness::with_size(80, 24);
    h.fake_lsp()
        .set_text_document_sync(TextDocumentSyncKind::INCREMENTAL);
    let root = seed(&mut h, &[("a.rs", "abcdef\n")]);
    open_buffer(&mut h, root.join("a.rs"));
    edit_buffer(&mut h, 2..4, "ZZ");
    arm_change(&mut h);
    h.advance_clock(Duration::from_millis(60));
    let changes = h.fake_lsp().observed_changes();
    assert_eq!(changes.len(), 1);
    let cc = &changes[0].content_changes;
    assert_eq!(cc.len(), 1, "a replacement is one content_change");
    assert_eq!(
        cc[0].text, "ZZ",
        "the replacing text reaches the server, not a bare deletion",
    );
    assert_eq!(
        cc[0].range,
        Some(Range::new(
            lsp_types::Position::new(0, 2),
            lsp_types::Position::new(0, 4),
        )),
        "the range covers the bytes being replaced",
    );
}

/// Two edits in one dispatch arrive back to front, each in the
/// coordinates of the document before any of them applied.
///
/// The first edit inserts a line, so a scheme numbering the second against
/// the state the first leaves behind would place it a row lower. Fixing
/// both the order and the row is what distinguishes the two.
#[test]
fn did_change_incremental_emits_edits_back_to_front() {
    let mut h = TestHarness::with_size(80, 24);
    h.fake_lsp()
        .set_text_document_sync(TextDocumentSyncKind::INCREMENTAL);
    let root = seed(&mut h, &[("a.rs", "aaa\nbbb\nccc\n")]);
    open_buffer(&mut h, root.join("a.rs"));

    edit_buffer(&mut h, 8..8, "Y");
    edit_buffer(&mut h, 0..0, "X\n");
    arm_change(&mut h);
    h.advance_clock(Duration::from_millis(60));

    let changes = h.fake_lsp().observed_changes();
    assert_eq!(changes.len(), 1, "both edits ride one dispatch");
    let cc = &changes[0].content_changes;
    assert_eq!(cc.len(), 2);

    assert_eq!(cc[0].text, "Y", "the later edit is delivered first");
    assert_eq!(
        cc[0].range,
        Some(Range::new(
            lsp_types::Position::new(2, 0),
            lsp_types::Position::new(2, 0),
        )),
        "row 2 is where it sat before the line above was inserted",
    );

    assert_eq!(cc[1].text, "X\n");
    assert_eq!(
        cc[1].range,
        Some(Range::new(
            lsp_types::Position::new(0, 0),
            lsp_types::Position::new(0, 0),
        )),
    );
}

#[test]
fn did_change_incremental_skips_when_buffer_already_at_delivered_state() {
    let mut h = TestHarness::with_size(80, 24);
    h.fake_lsp()
        .set_text_document_sync(TextDocumentSyncKind::INCREMENTAL);
    let root = seed(&mut h, &[("a.rs", "abc\n")]);
    open_buffer(&mut h, root.join("a.rs"));
    edit_buffer(&mut h, 0..0, "X");
    arm_change(&mut h);
    h.advance_clock(Duration::from_millis(60));
    let baseline = h.fake_lsp().observed_changes().len();
    arm_change(&mut h);
    h.advance_clock(Duration::from_millis(60));
    assert_eq!(
        h.fake_lsp().observed_changes().len(),
        baseline,
        "no edit since last delivery -> no new dispatch",
    );
}
