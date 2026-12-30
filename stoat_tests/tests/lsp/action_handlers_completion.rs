use stoat::{
    action_handlers::dispatch,
    completion::{CompletionItem, CompletionPopup, CompletionSource},
};
use stoat_action::{SmartTab, TriggerCompletion};

#[test]
fn smart_tab_inserts_indent_unit_at_indent_position() {
    let mut h = stoat::test_harness::TestHarness::default();
    // The 2-space indent makes the buffer space-styled.
    let path = h.write_file("a.rs", "  abc\n");
    h.open_file(&path);
    h.type_keys("l l i");
    dispatch(&mut h.stoat, &SmartTab);
    assert_eq!(h.buffer_text_at(&path), "    abc\n");
}

#[test]
fn tab_at_column_6_under_width_4_inserts_2_spaces() {
    let mut h = stoat::test_harness::TestHarness::default();
    // Four-space steps between consecutive lines, which is what the style
    // detector votes on. A pair of two-space steps reaching the same depth
    // detects as a width of 2 instead, where the pin proves nothing.
    let path = h.write_file("a.rs", "a\n    b\n        c\n");
    h.open_file(&path);
    h.type_keys("j j l l l l l l i");
    dispatch(&mut h.stoat, &SmartTab);
    assert_eq!(
        h.buffer_text_at(&path),
        "a\n    b\n          c\n",
        "column 6 reaches the stop at 8, so two spaces and not four",
    );
}

#[test]
fn tab_style_inserts_a_whole_tab() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = h.write_file("a.rs", "\ta\n\t\tb\n");
    h.open_file(&path);
    h.type_keys("l i");
    dispatch(&mut h.stoat, &SmartTab);
    assert_eq!(
        h.buffer_text_at(&path),
        "\t\ta\n\t\tb\n",
        "a tab is a tab stop wherever it lands, so it is never trimmed",
    );
}

#[test]
fn smart_tab_after_nonwhitespace_writes_nothing() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = h.write_file("a.rs", "abc\n");
    h.open_file(&path);
    h.type_keys("l l l i");
    dispatch(&mut h.stoat, &SmartTab);
    assert_eq!(
        h.buffer_text_at(&path),
        "abc\n",
        "mid-line the key is a motion, so it leaves the text alone",
    );
}

#[test]
fn two_cursors_one_mid_word_tab_moves_to_parent_end() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = h.write_file("a.rs", "fn f() {\n  ab\n xcd\n}\n");
    h.open_file(&path);
    // Both cursors land on column 2, where one line has whitespace behind
    // it and the other has an `x`. The mid-word one decides for both.
    h.type_keys("j l l");
    h.type_keys("C");
    h.type_keys("i");
    let before = h.primary_head_offset();

    dispatch(&mut h.stoat, &SmartTab);
    assert_eq!(
        h.buffer_text_at(&path),
        "fn f() {\n  ab\n xcd\n}\n",
        "no cursor indents, not even the one sitting in an indent",
    );
    assert_ne!(h.primary_head_offset(), before, "the cursor moved instead");
}

#[test]
fn tab_in_indent_still_indents() {
    let mut h = stoat::test_harness::TestHarness::default();
    // The 2-space indent makes the buffer space-styled.
    let path = h.write_file("a.rs", "  ab\n  cd\n");
    h.open_file(&path);
    h.type_keys("l l");
    h.type_keys("C");
    h.type_keys("i");

    dispatch(&mut h.stoat, &SmartTab);
    assert_eq!(
        h.buffer_text_at(&path),
        "    ab\n    cd\n",
        "every cursor sits after whitespace, so every one indents",
    );
}

#[test]
fn smart_tab_leaves_an_open_popup_alone() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = h.write_file("a.rs", "fo\n");
    h.open_file(&path);
    h.type_keys("l l i");
    let replace_range = stoat::completion::anchor_range_in_focused(&h.stoat, 0..2);
    let popup = CompletionPopup {
        prefix_range: 0..2,
        ..CompletionPopup::showing(vec![CompletionItem {
            label: "foo".into(),
            source: CompletionSource::Word,
            kind: None,
            detail: None,
            replace_range,
            lead: None,
            insert_text: "foo".into(),
            is_snippet: false,
            documentation: None,
            lsp_item: None,
            server: None,
        }])
    };
    h.stoat.pending_completion = Some(popup.clone());

    dispatch(&mut h.stoat, &SmartTab);
    assert_eq!(
        (h.buffer_text_at(&path), h.stoat.pending_completion.take()),
        ("fo\n".to_string(), Some(popup)),
        "the action neither accepts a row nor moves the selection",
    );
}

#[test]
fn trigger_completion_clears_dedup_signature() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = h.write_file("a.rs", "abc\n");
    h.open_file(&path);
    h.type_keys("i");
    let buf_id = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(&path)
        .expect("buf");
    h.stoat.last_completion_signature = Some((buf_id, 999));
    dispatch(&mut h.stoat, &TriggerCompletion);
    assert_ne!(h.stoat.last_completion_signature, Some((buf_id, 999)));
}

/// `Ctrl-x` is Helix's spelling of the completion key, beside `Ctrl-Space`.
///
/// Every key in insert mode runs the trigger, which asks nothing over a
/// buffer it has already answered. So with the buffer answered, a request
/// after the key comes from the forced trigger alone.
#[test]
fn ctrl_x_triggers_completion_in_insert_mode() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = h.write_file("a.rs", "abc\n");
    h.open_file(&path);
    h.type_keys("A");
    h.stoat.pending_completion_request.clear();
    stoat::completion::request::record_dismiss(&mut h.stoat);

    h.type_keys("Ctrl-x");
    assert_eq!(
        (
            h.stoat.pending_completion_request.is_pending(),
            h.buffer_text_at(&path),
        ),
        (true, "abc\n".to_string()),
        "the key asks for completions and types nothing",
    );
}

fn enable_resolve(h: &stoat::test_harness::TestHarness) {
    use lsp_types::{CompletionOptions, ServerCapabilities};
    h.fake_lsp().set_capabilities(ServerCapabilities {
        completion_provider: Some(CompletionOptions {
            resolve_provider: Some(true),
            ..CompletionOptions::default()
        }),
        ..ServerCapabilities::default()
    });
}

fn lsp_row(label: &str) -> CompletionItem {
    CompletionItem {
        label: label.to_string(),
        source: CompletionSource::Lsp,
        kind: None,
        detail: None,
        documentation: None,
        replace_range: stoat::completion::unused_replace_range(),
        lead: None,
        insert_text: label.to_string(),
        is_snippet: false,
        lsp_item: Some(Box::new(lsp_types::CompletionItem {
            label: label.to_string(),
            ..Default::default()
        })),
        server: None,
    }
}

fn resolved_with_doc(label: &str, doc: &str) -> lsp_types::CompletionItem {
    lsp_types::CompletionItem {
        label: label.to_string(),
        documentation: Some(lsp_types::Documentation::String(doc.to_string())),
        ..Default::default()
    }
}

/// The popup over `items` with its first row selected, as a selection key
/// leaves it.
fn popup(items: Vec<CompletionItem>) -> CompletionPopup {
    CompletionPopup {
        selected_idx: Some(0),
        ..CompletionPopup::showing(items)
    }
}

#[test]
fn selecting_lsp_item_resolves_documentation() {
    let mut h = stoat::test_harness::TestHarness::default();
    enable_resolve(&h);
    h.fake_lsp()
        .set_completion_resolve("foo", resolved_with_doc("foo", "foo docs"));
    h.stoat.pending_completion = Some(popup(vec![lsp_row("foo")]));

    stoat::completion::resolve::arm_completion_resolve(&mut h.stoat);
    h.advance_clock(std::time::Duration::from_millis(150));

    let popup = h.stoat.pending_completion.as_ref().expect("popup");
    assert_eq!(
        popup
            .row(0)
            .expect("the row it resolved")
            .documentation
            .as_deref(),
        Some("foo docs")
    );
}

#[test]
fn navigating_away_discards_the_pending_resolve() {
    let mut h = stoat::test_harness::TestHarness::default();
    enable_resolve(&h);
    h.fake_lsp()
        .set_completion_resolve("foo", resolved_with_doc("foo", "foo docs"));
    h.fake_lsp()
        .set_completion_resolve("bar", resolved_with_doc("bar", "bar docs"));
    h.stoat.pending_completion = Some(popup(vec![lsp_row("foo"), lsp_row("bar")]));

    stoat::completion::resolve::arm_completion_resolve(&mut h.stoat);
    // Move to "bar" before the debounce elapses. Re-arming cancels
    // foo's in-flight resolve.
    h.stoat.pending_completion.as_mut().unwrap().selected_idx = Some(1);
    stoat::completion::resolve::arm_completion_resolve(&mut h.stoat);
    h.advance_clock(std::time::Duration::from_millis(150));

    let popup = h.stoat.pending_completion.as_ref().expect("popup");
    let doc = |row: usize| {
        popup
            .row(row)
            .expect("both rows show")
            .documentation
            .clone()
    };
    assert_eq!(doc(0), None, "foo's resolve dropped");
    assert_eq!(doc(1).as_deref(), Some("bar docs"));
}
