use std::{ops::Range, path::PathBuf, time::Duration};
use stoat::{
    action_handlers::dispatch,
    app::UpdateEffect,
    completion::{CompletionItem, CompletionPopup, CompletionSource, anchor_range_in_focused},
    pane::{FocusTarget, View},
    test_fixture::open_scratch_at,
    test_harness::TestHarness,
};
use stoat_action::AcceptCompletion;
use stoat_text::{Anchor, Bias, Selection, SelectionGoal};

fn open_scratch(h: &mut TestHarness, contents: &str) -> PathBuf {
    open_scratch_at(h, "/ws/buf.rs", contents)
}

fn cursor_offset(h: &mut TestHarness) -> usize {
    let ws = h.stoat.active_workspace_mut();
    let FocusTarget::SplitPane = ws.focus else {
        panic!("not a split pane");
    };
    let pane_id = ws.panes.focus();
    let View::Editor(editor_id) = ws.panes.pane(pane_id).view else {
        panic!("not an editor pane");
    };
    let editor = ws.editors.get_mut(editor_id).expect("editor");
    let snapshot = editor.display_map.snapshot();
    let buf_snapshot = snapshot.buffer_snapshot();
    let head = editor.selections.newest_anchor().head();
    buf_snapshot.resolve_anchor(&head)
}

/// The range a source mints for `range`, for tests that install a popup
/// rather than driving the request pipeline for one.
fn anchors(h: &TestHarness, range: Range<usize>) -> Range<Anchor> {
    anchor_range_in_focused(&h.stoat, range)
}

fn install_popup(h: &mut TestHarness, items: Vec<CompletionItem>, prefix_range: Range<usize>) {
    h.stoat.pending_completion = Some(CompletionPopup {
        selected_idx: Some(0),
        anchor_offset: prefix_range.start,
        prefix_range,
        ..CompletionPopup::showing(items)
    });
}

#[test]
fn accept_replaces_prefix_with_insert_text() {
    let mut h = TestHarness::default();
    let path = open_scratch(&mut h, "");
    h.type_keys("i");
    h.type_text("foo");
    let items = vec![CompletionItem {
        label: "foobar".into(),
        source: CompletionSource::Word,
        kind: None,
        detail: None,
        replace_range: anchors(&h, 0..3),
        lead: None,
        insert_text: "foobar".into(),
        is_snippet: false,
        documentation: None,
        lsp_item: None,
        server: None,
    }];
    install_popup(&mut h, items, 0..3);

    dispatch(&mut h.stoat, &AcceptCompletion);

    assert_eq!(h.buffer_text_at(&path), "foobar");
    assert_eq!(cursor_offset(&mut h), 6);
    assert!(h.stoat.pending_completion.is_none());
    assert!(!h.stoat.pending_completion_request.is_pending());
}

#[test]
fn accept_keeps_a_selection_the_reader_typed_into() {
    let mut h = TestHarness::default();
    let path = open_scratch(&mut h, "bar baz\n");
    h.type_keys("w i");
    h.type_text("fo");
    let items = vec![CompletionItem {
        label: "foo".into(),
        source: CompletionSource::Word,
        kind: None,
        detail: None,
        replace_range: anchors(&h, 0..2),
        lead: None,
        insert_text: "foo".into(),
        is_snippet: false,
        documentation: None,
        lsp_item: None,
        server: None,
    }];
    install_popup(&mut h, items, 0..2);

    dispatch(&mut h.stoat, &AcceptCompletion);

    assert_eq!(
        (h.buffer_text_at(&path), h.selection_spans()),
        ("foobar baz\n".to_string(), vec![(3, 7, true)]),
        "the caret lands past the completion and the tail past the text it moved",
    );
}

#[test]
fn accept_honors_widened_replace_range_from_lsp_text_edit() {
    let mut h = TestHarness::default();
    let path = open_scratch(&mut h, "");
    h.type_keys("i");
    h.type_text("print");
    let items = vec![CompletionItem {
        label: "println!".into(),
        source: CompletionSource::Lsp,
        kind: None,
        detail: None,
        replace_range: anchors(&h, 0..5),
        lead: None,
        insert_text: "println!(\"\")".into(),
        is_snippet: false,
        documentation: None,
        lsp_item: None,
        server: None,
    }];
    install_popup(&mut h, items, 0..5);

    dispatch(&mut h.stoat, &AcceptCompletion);

    assert_eq!(h.buffer_text_at(&path), "println!(\"\")");
    assert_eq!(cursor_offset(&mut h), "println!(\"\")".len());
}

#[test]
fn accept_uses_selected_idx_not_first_item() {
    let mut h = TestHarness::default();
    let path = open_scratch(&mut h, "");
    h.type_keys("i");
    h.type_text("fo");
    let replace_range = anchors(&h, 0..2);
    h.stoat.pending_completion = Some(CompletionPopup {
        selected_idx: Some(1),
        prefix_range: 0..2,
        ..CompletionPopup::showing(vec![
            CompletionItem {
                label: "foo".into(),
                source: CompletionSource::Word,
                kind: None,
                detail: None,
                replace_range: replace_range.clone(),
                lead: None,
                insert_text: "foo".into(),
                is_snippet: false,
                documentation: None,
                lsp_item: None,
                server: None,
            },
            CompletionItem {
                label: "foobar".into(),
                source: CompletionSource::Word,
                kind: None,
                detail: None,
                replace_range,
                lead: None,
                insert_text: "foobar".into(),
                is_snippet: false,
                documentation: None,
                lsp_item: None,
                server: None,
            },
        ])
    });

    dispatch(&mut h.stoat, &AcceptCompletion);

    assert_eq!(h.buffer_text_at(&path), "foobar");
}

#[test]
fn accept_with_no_popup_is_noop() {
    let mut h = TestHarness::default();
    let path = open_scratch(&mut h, "abc");
    h.type_keys("a");
    assert!(h.stoat.pending_completion.is_none());

    let effect = dispatch(&mut h.stoat, &AcceptCompletion);

    assert_eq!(effect, UpdateEffect::None);
    assert_eq!(h.buffer_text_at(&path), "abc");
}

#[test]
fn accept_snippet_expands_placeholder_and_arms_cursor() {
    let mut h = TestHarness::default();
    let path = open_scratch(&mut h, "");
    h.type_keys("i");
    h.type_text("pri");
    let items = vec![CompletionItem {
        label: "println!".into(),
        source: CompletionSource::Lsp,
        kind: None,
        detail: None,
        replace_range: anchors(&h, 0..3),
        lead: None,
        insert_text: "println!(${1:msg})$0".into(),
        is_snippet: true,
        documentation: None,
        lsp_item: None,
        server: None,
    }];
    install_popup(&mut h, items, 0..3);

    dispatch(&mut h.stoat, &AcceptCompletion);

    assert_eq!(h.buffer_text_at(&path), "println!(msg)");
    let ws = h.stoat.active_workspace_mut();
    let FocusTarget::SplitPane = ws.focus else {
        panic!("not split");
    };
    let pane_id = ws.panes.focus();
    let View::Editor(eid) = ws.panes.pane(pane_id).view else {
        panic!("not editor");
    };
    let editor = ws.editors.get_mut(eid).expect("editor");
    let snap = editor.display_map.snapshot();
    let buf_snap = snap.buffer_snapshot();
    let sel = editor.selections.newest_anchor();
    let start = buf_snap.resolve_anchor(&sel.start);
    let end = buf_snap.resolve_anchor(&sel.end);
    assert_eq!((start, end), (9, 12), "selection on `msg` placeholder");
    assert!(
        h.stoat.active_snippet.is_some(),
        "active snippet should remain so Tab can advance to $0",
    );
}

#[test]
fn accept_snippet_with_only_exit_does_not_arm_active() {
    let mut h = TestHarness::default();
    let path = open_scratch(&mut h, "");
    h.type_keys("i");
    h.type_text("pri");
    let items = vec![CompletionItem {
        label: "println!".into(),
        source: CompletionSource::Lsp,
        kind: None,
        detail: None,
        replace_range: anchors(&h, 0..3),
        lead: None,
        insert_text: "println!()$0".into(),
        is_snippet: true,
        documentation: None,
        lsp_item: None,
        server: None,
    }];
    install_popup(&mut h, items, 0..3);

    dispatch(&mut h.stoat, &AcceptCompletion);

    assert_eq!(h.buffer_text_at(&path), "println!()");
    assert!(h.stoat.active_snippet.is_none());
}

#[test]
fn accept_snippet_with_linked_tabstops_places_multi_cursor() {
    let mut h = TestHarness::default();
    let path = open_scratch(&mut h, "");
    h.type_keys("i");
    h.type_text("foo");
    let items = vec![CompletionItem {
        label: "linked".into(),
        source: CompletionSource::Lsp,
        kind: None,
        detail: None,
        replace_range: anchors(&h, 0..3),
        lead: None,
        insert_text: "${1:x} = ${1}".into(),
        is_snippet: true,
        documentation: None,
        lsp_item: None,
        server: None,
    }];
    install_popup(&mut h, items, 0..3);

    dispatch(&mut h.stoat, &AcceptCompletion);

    assert_eq!(h.buffer_text_at(&path), "x = ");
    let ws = h.stoat.active_workspace_mut();
    let FocusTarget::SplitPane = ws.focus else {
        panic!("not split");
    };
    let pane_id = ws.panes.focus();
    let View::Editor(eid) = ws.panes.pane(pane_id).view else {
        panic!("not editor");
    };
    let editor = ws.editors.get(eid).expect("editor");
    assert_eq!(
        editor.selections.all_anchors().len(),
        2,
        "two cursors at the linked tabstop sites",
    );
}

#[test]
fn non_snippet_item_keeps_existing_behavior() {
    let mut h = TestHarness::default();
    let path = open_scratch(&mut h, "");
    h.type_keys("i");
    h.type_text("foo");
    let items = vec![CompletionItem {
        label: "foobar".into(),
        source: CompletionSource::Word,
        kind: None,
        detail: None,
        replace_range: anchors(&h, 0..3),
        lead: None,
        insert_text: "foobar".into(),
        is_snippet: false,
        documentation: None,
        lsp_item: None,
        server: None,
    }];
    install_popup(&mut h, items, 0..3);

    dispatch(&mut h.stoat, &AcceptCompletion);

    assert_eq!(h.buffer_text_at(&path), "foobar");
    assert!(h.stoat.active_snippet.is_none());
}

fn enable_resolve(h: &TestHarness) {
    use lsp_types::{CompletionOptions, ServerCapabilities};
    h.fake_lsp().set_capabilities(ServerCapabilities {
        completion_provider: Some(CompletionOptions {
            resolve_provider: Some(true),
            ..CompletionOptions::default()
        }),
        ..ServerCapabilities::default()
    });
}

fn lsp_row(h: &TestHarness, label: &str, range: Range<usize>) -> CompletionItem {
    CompletionItem {
        label: label.into(),
        source: CompletionSource::Lsp,
        kind: None,
        detail: None,
        replace_range: anchors(h, range),
        lead: None,
        insert_text: label.into(),
        is_snippet: false,
        documentation: None,
        lsp_item: Some(Box::new(lsp_types::CompletionItem {
            label: label.into(),
            ..Default::default()
        })),
        server: None,
    }
}

fn resolved_with_import(label: &str, text: &str) -> lsp_types::CompletionItem {
    lsp_types::CompletionItem {
        label: label.into(),
        additional_text_edits: Some(vec![lsp_types::TextEdit {
            range: lsp_types::Range::new(
                lsp_types::Position::new(0, 0),
                lsp_types::Position::new(0, 0),
            ),
            new_text: text.into(),
        }]),
        ..Default::default()
    }
}

#[test]
fn accept_resolves_and_applies_additional_text_edits() {
    let mut h = TestHarness::default();
    let path = open_scratch(&mut h, "");
    enable_resolve(&h);
    h.fake_lsp()
        .set_completion_resolve("barbaz", resolved_with_import("barbaz", "use foo;\n"));
    h.type_keys("i");
    h.type_text("bar");
    let items = vec![lsp_row(&h, "barbaz", 0..3)];
    install_popup(&mut h, items, 0..3);

    dispatch(&mut h.stoat, &AcceptCompletion);
    assert_eq!(
        h.buffer_text_at(&path),
        "barbaz",
        "the main edit lands at once"
    );
    h.settle();

    assert_eq!(
        h.buffer_text_at(&path),
        "use foo;\nbarbaz",
        "the resolved import is applied above the completion",
    );
}

#[test]
fn a_resolved_import_is_dropped_when_the_buffer_moved_under_it() {
    let mut h = TestHarness::default();
    let path = open_scratch(&mut h, "");
    enable_resolve(&h);
    h.fake_lsp()
        .set_completion_resolve("barbaz", resolved_with_import("barbaz", "use foo;\n"));
    h.type_keys("i");
    h.type_text("bar");
    let items = vec![lsp_row(&h, "barbaz", 0..3)];
    install_popup(&mut h, items, 0..3);

    dispatch(&mut h.stoat, &AcceptCompletion);

    // The import names a line in the text the accept left behind. Edited
    // directly because a keypress would also pump the reply, closing the
    // window before the edit lands.
    let buffer_id = h.stoat.focused_editor_ids().expect("editor").1;
    h.stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer")
        .write()
        .expect("poisoned")
        .edit(0..0, "x");
    h.settle();

    assert_eq!(
        h.buffer_text_at(&path),
        "xbarbaz",
        "an import landed against text it was not resolved for"
    );
}

#[test]
fn accept_resolve_timeout_leaves_the_main_edit_alone() {
    let mut h = TestHarness::default();
    let path = open_scratch(&mut h, "");
    enable_resolve(&h);
    h.fake_lsp()
        .set_request_delay("completionItem/resolve", Duration::from_millis(400));
    h.fake_lsp()
        .set_completion_resolve("barbaz", resolved_with_import("barbaz", "use foo;\n"));
    h.type_keys("i");
    h.type_text("bar");
    let items = vec![lsp_row(&h, "barbaz", 0..3)];
    install_popup(&mut h, items, 0..3);

    dispatch(&mut h.stoat, &AcceptCompletion);
    // The resolve is delayed past the 300ms timeout, which fires first.
    h.advance_clock(Duration::from_millis(300));

    assert_eq!(h.buffer_text_at(&path), "barbaz");
}

#[test]
fn word_accept_arms_no_resolve() {
    let mut h = TestHarness::default();
    let path = open_scratch(&mut h, "");
    enable_resolve(&h);
    h.type_keys("i");
    h.type_text("foo");
    let items = vec![CompletionItem {
        label: "foobar".into(),
        source: CompletionSource::Word,
        kind: None,
        detail: None,
        replace_range: anchors(&h, 0..3),
        lead: None,
        insert_text: "foobar".into(),
        is_snippet: false,
        documentation: None,
        lsp_item: None,
        server: None,
    }];
    install_popup(&mut h, items, 0..3);

    dispatch(&mut h.stoat, &AcceptCompletion);

    assert_eq!(h.buffer_text_at(&path), "foobar");
    assert!(
        !h.stoat.pending_completion_accept.is_pending(),
        "a word accept issues no resolve",
    );
}

/// The popup outlives the keystroke that shifted every offset past the
/// cursor, and the debounce leaves it reachable while a fresh request is
/// still in flight. A range frozen at fetch time then names the middle of
/// the multibyte character the deletion pulled under it.
#[test]
fn accept_after_backspacing_beside_a_multibyte_character_replaces_live_text() {
    let mut h = TestHarness::default();
    let path = open_scratch(&mut h, "éxx");
    h.type_keys("i");
    h.type_text("foo");
    let items = vec![CompletionItem {
        label: "foobar".into(),
        source: CompletionSource::Word,
        kind: None,
        detail: None,
        replace_range: anchors(&h, 0..3),
        lead: None,
        insert_text: "foobar".into(),
        is_snippet: false,
        documentation: None,
        lsp_item: None,
        server: None,
    }];
    // Not `install_popup`, which selects the first row. A popup opens with
    // no row selected, so the backspace deletes rather than accepts.
    h.stoat.pending_completion = Some(CompletionPopup {
        prefix_range: 0..3,
        ..CompletionPopup::showing(items)
    });

    h.type_keys("backspace");
    h.type_keys("tab");
    dispatch(&mut h.stoat, &AcceptCompletion);

    assert_eq!(h.buffer_text_at(&path), "foobaréxx");
}

/// The refine path carries an item across a keystroke rather than fetching
/// again, so the item has to answer for the prefix as it stands now.
#[test]
fn a_character_typed_after_the_popup_opened_joins_what_accept_replaces() {
    let mut h = TestHarness::default();
    let path = open_scratch(&mut h, "");
    h.type_keys("i");
    h.type_text("pri");
    h.stoat.pending_completion = Some(CompletionPopup {
        prefix_range: 0..3,
        prefix: "pri".into(),
        ..CompletionPopup::showing(vec![CompletionItem {
            label: "println!".into(),
            source: CompletionSource::Lsp,
            kind: None,
            detail: None,
            replace_range: anchors(&h, 0..3),
            lead: None,
            insert_text: "println!()".into(),
            is_snippet: false,
            documentation: None,
            lsp_item: None,
            server: None,
        }])
    });

    h.type_text("n");
    h.type_keys("tab");
    dispatch(&mut h.stoat, &AcceptCompletion);

    assert_eq!(h.buffer_text_at(&path), "println!()");
}

/// The same rule through the real pipeline, where the word source mints the
/// range off the snapshot its scan read.
#[test]
fn a_word_item_replaces_the_prefix_typed_after_it_was_fetched() {
    let mut h = TestHarness::default();
    let contents = "foobar\n";
    let path = open_scratch(&mut h, contents);
    // Typed past the word, so the scan finds it as a token of its own
    // rather than as part of the prefix.
    stoat::cursor_motion::jump_to_offset(&mut h.stoat, contents.len());
    h.type_keys("i");
    h.type_text("fo");
    h.advance_clock(stoat::completion::request::COMPLETION_DEBOUNCE);
    let popup = h.stoat.pending_completion.as_ref().expect("popup armed");
    assert_eq!(
        popup
            .items
            .iter()
            .map(|item| (item.label.as_str(), item.source))
            .collect::<Vec<_>>(),
        [("foobar", CompletionSource::Word)],
    );

    h.type_text("o");
    h.type_keys("tab");
    dispatch(&mut h.stoat, &AcceptCompletion);

    assert_eq!(h.buffer_text_at(&path), "foobar\nfoobar");
}

/// The other cursor typed the same prefix, so it takes the newest cursor's
/// range moved to itself, and each cursor ends after its own insertion.
#[test]
fn accept_completes_the_prefix_at_every_cursor() {
    let mut h = TestHarness::default();
    let path = open_scratch(&mut h, "foobar\n\n\n");
    stoat::cursor_motion::jump_to_offset(&mut h.stoat, 7);
    h.type_keys("C");
    h.type_keys("i");
    h.type_text("foo");
    h.advance_clock(stoat::completion::request::COMPLETION_DEBOUNCE);
    h.type_keys("tab");

    dispatch(&mut h.stoat, &AcceptCompletion);

    assert_eq!(
        (h.buffer_text_at(&path), cursor_offsets(&mut h)),
        ("foobar\nfoobar\nfoobar\n".to_string(), vec![13, 20]),
    );
}

/// A cursor whose text differs from the newest cursor's replaces its own
/// word prefix, not the newest cursor's range moved to it.
#[test]
fn accept_completes_a_cursor_with_other_text_at_its_own_prefix() {
    let mut h = TestHarness::default();
    let path = open_scratch(&mut h, "ab fo\nfoo\n");
    set_cursors(&mut h, &[5, 9]);
    let items = vec![lsp_row(&h, "foobar", 6..9)];
    install_popup(&mut h, items, 6..9);

    dispatch(&mut h.stoat, &AcceptCompletion);

    assert_eq!(
        (h.buffer_text_at(&path), cursor_offsets(&mut h)),
        ("ab foobar\nfoobar\n".to_string(), vec![9, 16]),
    );
}

/// A cursor with other text replaces its word, and the names in front of it only
/// where the accepted text or the newest cursor's text begins with them.
#[test]
fn accept_replaces_the_name_that_stands_at_each_cursor() {
    for (newest, other, label, completed) in [
        ("foo.b", "one.bo", "bar", ["foo.bar", "one.bar"]),
        (
            "fo",
            "x.data.fr",
            "data.frame",
            ["data.frame", "x.data.frame"],
        ),
        ("bg-c", "bg-co", "background-clip", ["background-clip"; 2]),
    ] {
        let mut h = TestHarness::default();
        let path = open_scratch(&mut h, &format!("{other}\n{newest}\n"));
        let end = other.len() + 1 + newest.len();
        set_cursors(&mut h, &[other.len(), end]);
        let word = newest.rfind('.').map_or(0, |dot| dot + 1);
        let replaced = other.len() + 1 + word..end;
        let items = vec![lsp_row(&h, label, replaced.clone())];
        install_popup(&mut h, items, replaced);

        dispatch(&mut h.stoat, &AcceptCompletion);

        let [at_newest, at_other] = completed;
        assert_eq!(
            h.buffer_text_at(&path),
            format!("{at_other}\n{at_newest}\n")
        );
    }
}

/// A server's text edit sometimes reaches past the typed prefix. That range
/// replaces the same span around every cursor whose text there matches.
#[test]
fn accept_replaces_a_widened_range_at_every_cursor() {
    let mut h = TestHarness::default();
    let path = open_scratch(&mut h, "foo_x\nfoo_x\n");
    set_cursors(&mut h, &[3, 9]);
    let items = vec![lsp_row(&h, "foobar", 6..11)];
    install_popup(&mut h, items, 6..9);

    dispatch(&mut h.stoat, &AcceptCompletion);

    assert_eq!(
        (h.buffer_text_at(&path), cursor_offsets(&mut h)),
        ("foobar\nfoobar\n".to_string(), vec![6, 13]),
    );
}

/// A snippet expands at every cursor, each copy with its own tabstops, and
/// Tab puts a cursor at the exit of every copy.
#[test]
fn accept_expands_a_snippet_at_every_cursor() {
    let mut h = TestHarness::default();
    let path = open_scratch(&mut h, "fo\nfo\n");
    h.type_keys("i");
    set_cursors(&mut h, &[2, 5]);
    let items = vec![CompletionItem {
        label: "foo".into(),
        source: CompletionSource::Lsp,
        kind: None,
        detail: None,
        replace_range: anchors(&h, 3..5),
        lead: None,
        insert_text: "foo($1)$0".into(),
        is_snippet: true,
        documentation: None,
        lsp_item: None,
        server: None,
    }];
    install_popup(&mut h, items, 3..5);

    dispatch(&mut h.stoat, &AcceptCompletion);
    let expanded = (h.buffer_text_at(&path), selection_spans(&mut h));
    h.type_keys("tab");

    assert_eq!(
        (expanded, selection_spans(&mut h)),
        (
            ("foo()\nfoo()\n".to_string(), vec![(4, 4), (10, 10)]),
            vec![(5, 5), (11, 11)],
        ),
    );
}

/// The start and end of every selection, in document order.
fn selection_spans(h: &mut TestHarness) -> Vec<(usize, usize)> {
    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("editor");
    let snapshot = editor.display_map.snapshot();
    let buf = snapshot.buffer_snapshot();
    let mut spans: Vec<(usize, usize)> = editor
        .selections
        .all_anchors()
        .iter()
        .map(|sel| (buf.resolve_anchor(&sel.start), buf.resolve_anchor(&sel.end)))
        .collect();
    spans.sort_unstable();
    spans
}

/// Put a collapsed cursor at each of `offsets`, the last one newest.
fn set_cursors(h: &mut TestHarness, offsets: &[usize]) {
    let (&first, rest) = offsets.split_first().expect("at least one cursor");
    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("editor");
    let snapshot = editor.display_map.snapshot();
    let buf = snapshot.buffer_snapshot();
    let cursor = |id, at| Selection {
        id,
        start: buf.anchor_at(at, Bias::Right),
        end: buf.anchor_at(at, Bias::Right),
        reversed: false,
        goal: SelectionGoal::None,
    };
    editor
        .selections
        .transform(buf, |sel| cursor(sel.id, first));
    let others = rest.iter().map(|&at| cursor(0, at)).collect();
    editor.selections.extend_with_fresh_ids(others, buf);
}

/// The insertion offset of every cursor, in document order.
fn cursor_offsets(h: &mut TestHarness) -> Vec<usize> {
    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("editor");
    let snapshot = editor.display_map.snapshot();
    let buf = snapshot.buffer_snapshot();
    let mut offsets: Vec<usize> = editor
        .selections
        .all_anchors()
        .iter()
        .map(|sel| {
            let tail = buf.resolve_anchor(&sel.tail());
            let head = buf.resolve_anchor(&sel.head());
            stoat_text::cursor_offset(buf.rope(), tail, head)
        })
        .collect();
    offsets.sort_unstable();
    offsets
}
