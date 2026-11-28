use lsp_types::DocumentSymbolResponse;
use stoat::{
    test_fixture::{
        enable_document_symbols, enable_document_symbols_and_hover, enable_workspace_symbols,
        flat_symbol, open_buffer, seed,
    },
    test_harness::TestHarness,
};

#[test]
fn symbol_finder_previews_document_scrolled_to_line() {
    let mut h = TestHarness::with_size(80, 24);
    enable_document_symbols(&h);
    let src = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nfn target() {}\n";
    let root = seed(&mut h, &[("main.rs", src)]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_document_symbols(
        path.to_str().unwrap(),
        DocumentSymbolResponse::Flat(vec![flat_symbol("target", path.to_str().unwrap(), 10, 3)]),
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenSymbolPicker);
    h.settle();

    let finder = h.stoat.symbol_finder.as_ref().expect("finder open");
    let preview_editor = finder.preview.editor;
    let preview_buffer = finder.preview.buffer;
    let ws = h.stoat.active_workspace();
    let content = ws
        .buffers
        .get(preview_buffer)
        .expect("preview buffer")
        .read()
        .expect("preview buffer")
        .rope()
        .to_string();
    assert_eq!(content, src, "the preview mirrors the focused buffer");
    assert_eq!(
        ws.editors
            .get(preview_editor)
            .expect("preview editor")
            .scroll_row,
        2,
        "line 10 sits a third down a 24-row pane (10 - 8)",
    );
}

#[test]
fn symbol_finder_previews_workspace_file_from_disk() {
    use lsp_types::SymbolKind;
    let mut h = TestHarness::with_size(80, 24);
    enable_workspace_symbols(&h);
    let root = seed(
        &mut h,
        &[("main.rs", "fn foo() {}\n"), ("lib.rs", "fn bar() {}\n")],
    );
    let lib = root.join("lib.rs");
    open_buffer(&mut h, root.join("main.rs"));
    h.fake_lsp().add_workspace_symbol(
        "bar",
        "bar",
        SymbolKind::FUNCTION,
        lib.to_str().unwrap(),
        0,
        3,
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenWorkspaceSymbolPicker);
    h.settle();
    h.type_keys("b a r");
    h.settle();

    let preview_buffer = h
        .stoat
        .symbol_finder
        .as_ref()
        .expect("finder")
        .preview
        .buffer;
    let content = h
        .stoat
        .active_workspace()
        .buffers
        .get(preview_buffer)
        .expect("preview buffer")
        .read()
        .expect("preview buffer")
        .rope()
        .to_string();
    assert_eq!(
        content, "fn bar() {}\n",
        "the workspace preview shows the unopened target file from disk",
    );
}

#[test]
fn symbol_finder_close_disposes_preview() {
    let mut h = TestHarness::with_size(80, 24);
    enable_document_symbols(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_document_symbols(
        path.to_str().unwrap(),
        DocumentSymbolResponse::Flat(vec![flat_symbol("foo", path.to_str().unwrap(), 0, 3)]),
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenSymbolPicker);
    h.settle();

    let (editor_id, buffer_id) = {
        let finder = h.stoat.symbol_finder.as_ref().expect("finder open");
        (finder.preview.editor, finder.preview.buffer)
    };
    assert!(h.stoat.active_workspace().editors.get(editor_id).is_some());

    h.type_keys("escape");
    assert!(h.stoat.symbol_finder.is_none());
    assert!(
        h.stoat.active_workspace().editors.get(editor_id).is_none(),
        "the preview editor is disposed on close",
    );
    assert!(
        h.stoat.active_workspace().buffers.get(buffer_id).is_none(),
        "the preview scratch buffer is disposed on close",
    );
}

/// The symbols are ordered so completing reshuffles the list rather than
/// narrowing it to one row. An empty query lists them in document order, so
/// `aaa` sits second. Completing it re-ranks the exact match to the top
/// while `aaa_longer` still matches and stays on the list. A cursor left at
/// its old index would therefore land on `aaa_longer`, and clamping cannot
/// rescue it because the index is still in range.
#[test]
fn symbol_finder_tab_completes_and_keeps_the_entry_selected() {
    let mut h = TestHarness::with_size(120, 30);
    enable_document_symbols_and_hover(&h);
    let root = seed(&mut h, &[("main.rs", "fn aaa_longer() {}\nfn aaa() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_document_symbols(
        path.to_str().unwrap(),
        DocumentSymbolResponse::Flat(vec![
            flat_symbol("aaa_longer", path.to_str().unwrap(), 0, 3),
            flat_symbol("aaa", path.to_str().unwrap(), 1, 3),
        ]),
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenSymbolPicker);
    h.settle();

    h.type_keys("down");
    h.settle();
    assert_eq!(
        h.stoat
            .symbol_finder
            .as_ref()
            .unwrap()
            .selected_entry()
            .map(|e| e.title.as_str()),
        Some("aaa"),
        "the second row is highlighted before completing"
    );

    h.type_keys("tab");
    h.settle();

    let finder = h.stoat.symbol_finder.as_ref().unwrap();
    assert_eq!(
        finder.input.text(h.stoat.active_workspace()),
        "aaa",
        "Tab completes the highlighted title into the input"
    );
    assert_eq!(
        finder.filtered.len(),
        2,
        "the completed query still matches both symbols, so the list reshuffles"
    );
    assert_eq!(
        finder.selected_entry().map(|e| e.title.as_str()),
        Some("aaa"),
        "the completed symbol stays selected after the re-rank"
    );
}

#[test]
fn symbol_finder_tab_with_an_empty_list_is_a_noop() {
    let mut h = TestHarness::with_size(120, 30);
    enable_document_symbols_and_hover(&h);
    let root = seed(&mut h, &[("main.rs", "fn aaa() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_document_symbols(
        path.to_str().unwrap(),
        DocumentSymbolResponse::Flat(vec![flat_symbol("aaa", path.to_str().unwrap(), 0, 3)]),
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenSymbolPicker);
    h.settle();

    h.type_text("zzz");
    h.settle();
    assert!(
        h.stoat.symbol_finder.as_ref().unwrap().filtered.is_empty(),
        "the query matches nothing"
    );

    h.type_keys("tab");
    h.settle();

    assert_eq!(
        h.stoat
            .symbol_finder
            .as_ref()
            .unwrap()
            .input
            .text(h.stoat.active_workspace()),
        "zzz",
        "Tab with no selectable row leaves the query unchanged"
    );
}
