use lsp_types::Range;
use std::path::PathBuf;
use stoat::{
    host::OffsetEncoding,
    lsp::util::publish_spans,
    test_fixture::{lsp_util::pos, open_indent_buffer},
    test_harness::TestHarness,
};

#[test]
fn publish_spans_resolve_in_the_publishing_servers_encoding() {
    use lsp_types::{Diagnostic, Position, Range as LspRange};
    use stoat::host::OffsetEncoding;

    let mut h = TestHarness::default();
    // é is two UTF-8 bytes but one UTF-16 unit, so character 2 is byte 2
    // under UTF-8 and byte 3 under UTF-16.
    open_indent_buffer(&mut h, "a.txt", "\u{e9}xy\n".as_bytes());
    let path = PathBuf::from("/indent/a.txt");

    let diag = Diagnostic::new_simple(
        LspRange::new(Position::new(0, 2), Position::new(0, 3)),
        "boom".to_string(),
    );
    let buffers = &h.stoat.active_workspace().buffers;
    let utf8 = publish_spans(
        &path,
        std::slice::from_ref(&diag),
        OffsetEncoding::Utf8,
        buffers,
    );
    let utf16 = publish_spans(&path, &[diag], OffsetEncoding::Utf16, buffers);

    // A span is anchored rather than stored as offsets, so reading one back
    // resolves it against the buffer it was taken in.
    let buffer = buffers
        .id_for_path(&path)
        .and_then(|id| buffers.get(id))
        .expect("open buffer");
    let snapshot = buffer.read().expect("poisoned").snapshot.clone();
    let offsets = |span: &stoat::diagnostics::PublishedSpan| {
        let (start, end) = span.anchors.expect("the buffer is open, so it anchored");
        snapshot.resolve_anchor(&start)..snapshot.resolve_anchor(&end)
    };

    assert_eq!(offsets(&utf8[0]), 2..3, "utf-8 character 2 is the x");
    assert_eq!(offsets(&utf16[0]), 3..4, "utf-16 character 2 is the y");
}

/// Typing against either edge of a marked span has to leave the mark on the
/// text the server named rather than stretch it over what was just typed.
/// The biases the publish anchors with are what decide that.
#[test]
fn publish_spans_anchor_typing_at_an_edge_outside_the_mark() {
    use lsp_types::{Diagnostic, Position, Range as LspRange};
    use stoat::host::OffsetEncoding;

    let mut h = TestHarness::default();
    open_indent_buffer(&mut h, "a.txt", b"alpha bravo\n");
    let path = PathBuf::from("/indent/a.txt");

    // `bravo` is [6, 11).
    let diag = Diagnostic::new_simple(
        LspRange::new(Position::new(0, 6), Position::new(0, 11)),
        "boom".to_string(),
    );
    let buffers = &h.stoat.active_workspace().buffers;
    let spans = publish_spans(&path, &[diag], OffsetEncoding::Utf16, buffers);
    let (start, end) = spans[0]
        .anchors
        .expect("the buffer is open, so it anchored");

    let buffer = buffers
        .id_for_path(&path)
        .and_then(|id| buffers.get(id))
        .expect("open buffer");
    {
        let mut guard = buffer.write().expect("poisoned");
        guard.edit(11..11, "Z");
        guard.edit(6..6, "Y");
    }
    let after = buffer.read().expect("poisoned").snapshot.clone();

    assert_eq!(
        after.resolve_anchor(&start)..after.resolve_anchor(&end),
        7..12,
        "the mark covers `bravo` alone, the Y before it and the Z after",
    );
}

/// A range whose start follows its end publishes as the empty span at its
/// end, which is how [`lsp_range_to_byte_range`] reads such a range.
#[test]
fn publish_spans_read_an_inverted_range_as_empty_at_its_end() {
    use lsp_types::Diagnostic;

    let mut h = TestHarness::default();
    open_indent_buffer(&mut h, "a.txt", b"alpha bravo\n");
    let path = PathBuf::from("/indent/a.txt");

    let diag = Diagnostic::new_simple(Range::new(pos(0, 11), pos(0, 6)), "boom".to_string());
    let buffers = &h.stoat.active_workspace().buffers;
    let spans = publish_spans(&path, &[diag], OffsetEncoding::Utf16, buffers);
    let (start, end) = spans[0]
        .anchors
        .expect("the buffer is open, so it anchored");

    let buffer = buffers
        .id_for_path(&path)
        .and_then(|id| buffers.get(id))
        .expect("open buffer");
    let snapshot = buffer.read().expect("poisoned").snapshot.clone();
    assert_eq!(
        snapshot.resolve_anchor(&start)..snapshot.resolve_anchor(&end),
        6..6,
        "the span is empty at the range's end",
    );
}
