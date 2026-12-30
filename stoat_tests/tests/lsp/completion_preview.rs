use std::{ops::Range, path::PathBuf};
use stoat::{
    action_handlers::dispatch,
    completion::{
        CompletionItem, CompletionPopup, CompletionSource, anchor_range_in_focused,
        preview::is_live, request::COMPLETION_DEBOUNCE,
    },
    test_fixture::open_scratch_file,
    test_harness::TestHarness,
};
use stoat_action::AcceptCompletion;

/// An active snippet's tabstop groups and its exits, as offsets.
type SnippetOffsets = (Vec<Vec<Range<usize>>>, Vec<usize>);

/// Each selection key writes its row over the typed text in place of the
/// row before it, and the popup stays open on the selected row.
#[test]
fn a_selection_key_previews_its_row_over_the_typed_text() {
    let mut h = TestHarness::default();
    let path = popup_over(&mut h, "fo", &["foobar", "foobaz"]);

    let mut seen = Vec::new();
    for key in ["tab", "tab", "backtab", "tab", "tab"] {
        h.type_keys(key);
        seen.push((h.buffer_text_at(&path), selected(&h), h.selection_spans()));
    }

    let step = |text: &str, row| (text.to_string(), Some(Some(row)), vec![(6, 6, false)]);
    assert_eq!(
        seen,
        [
            step("foobar", 0),
            step("foobaz", 1),
            step("foobar", 0),
            step("foobaz", 1),
            step("foobar", 0),
        ],
        "tab, tab, backtab, tab, and a tab on the last row that wraps",
    );
}

/// Ctrl-c puts back what the reader typed, and an accept by Enter or by the
/// next typed key keeps the previewed row.
#[test]
fn ctrl_c_puts_the_typed_text_back_and_an_accept_keeps_the_row() {
    let after = |keys: &str| {
        let mut h = TestHarness::default();
        let path = popup_over(&mut h, "fo", &["foobar", "foobaz"]);
        h.type_keys(keys);
        (
            h.buffer_text_at(&path),
            selected(&h),
            h.stoat.focused_mode().to_string(),
        )
    };

    assert_eq!(
        [after("tab ctrl-c"), after("tab enter"), after("tab (")],
        [
            ("fo".to_string(), None, "insert".to_string()),
            ("foobar".to_string(), None, "insert".to_string()),
            ("foobar()".to_string(), None, "insert".to_string()),
        ],
    );
}

/// The prefix range holds the previewed row, so the popup matches what the
/// reader typed from its own record, and Ctrl-c puts that text back.
#[test]
fn a_preview_matches_and_restores_what_the_reader_typed() {
    let mut h = TestHarness::default();
    let path = popup_over(&mut h, "fb", &["foo_bar"]);

    h.type_keys("tab");
    let previewed = (
        h.buffer_text_at(&path),
        stoat::render::completion::completion_popup_layout(&mut h.stoat).map(|(prefix, _)| prefix),
    );
    h.type_keys("ctrl-c");

    assert_eq!(
        (previewed, h.buffer_text_at(&path)),
        (
            ("foo_bar".to_string(), Some("fb".to_string())),
            "fb".to_string()
        ),
    );
}

/// Each cursor's copy previews the row, and Ctrl-c gives every cursor its
/// own text and its selection back, reversed as `i` left it.
#[test]
fn every_cursor_previews_the_row_and_gets_its_text_back() {
    let mut h = TestHarness::default();
    let path = open_scratch_file(&mut h, "\n\n");
    h.type_keys("C i f o");
    let items = vec![row(&h, "foobar", 3..5, false)];
    install(&mut h, items, 3..5, "fo");
    let typed = (h.buffer_text_at(&path), h.selection_spans());

    h.type_keys("tab");
    let previewed = (h.buffer_text_at(&path), h.selection_spans());
    h.type_keys("ctrl-c");

    assert_eq!(
        (previewed, (h.buffer_text_at(&path), h.selection_spans())),
        (
            (
                "foobar\nfoobar\n".to_string(),
                vec![(6, 7, true), (13, 14, true)]
            ),
            typed,
        ),
    );
}

/// The copy ahead of the newest cursor changes its length with each row.
#[test]
fn the_popup_moves_with_the_text_ahead_of_the_newest_cursor() {
    let mut h = TestHarness::default();
    open_scratch_file(&mut h, "\n\n");
    h.type_keys("C i f o");
    let items = ["foobar", "foo_quxx"].map(|text| row(&h, text, 3..5, false));
    install(&mut h, items.to_vec(), 3..5, "fo");

    let places = ["tab", "tab", "tab"].map(|key| {
        h.type_keys(key);
        let popup = h.stoat.pending_completion.as_ref();
        popup.map(|popup| (popup.anchor_offset, popup.prefix_range.clone()))
    });

    assert_eq!(places, [Some((7, 7..9)), Some((9, 9..11)), Some((7, 7..9))]);
}

/// A snippet row previews its rendered text, and an accept from the preview
/// expands it as an accept with no preview does.
#[test]
fn a_snippet_row_previews_its_text_and_accepts_as_a_direct_accept() {
    let accepted = |preview: bool| {
        let mut h = TestHarness::default();
        let path = open_scratch_file(&mut h, "");
        h.type_keys("i f o");
        let items = vec![row(&h, "foo(${1:x})$0", 0..2, true)];
        install(&mut h, items, 0..2, "fo");

        let previewed = match preview {
            true => {
                h.type_keys("tab");
                let text = h.buffer_text_at(&path);
                h.type_keys("enter");
                Some(text)
            },
            false => {
                h.stoat
                    .pending_completion
                    .as_mut()
                    .expect("popup")
                    .selected_idx = Some(0);
                dispatch(&mut h.stoat, &AcceptCompletion);
                None
            },
        };
        (
            previewed,
            h.buffer_text_at(&path),
            h.selection_spans(),
            snippet_offsets(&h),
        )
    };

    let (previewed, text, spans, snippet) = accepted(true);
    assert_eq!(
        (previewed, (text, spans, snippet)),
        (Some("foo(x)".to_string()), {
            let (_, text, spans, snippet) = accepted(false);
            (text, spans, snippet)
        }),
    );
}

#[test]
fn one_undo_takes_back_the_insert_session_around_a_preview() {
    let mut h = TestHarness::default();
    let path = popup_over(&mut h, "fo", &["foobar", "foobaz"]);

    h.type_keys("tab enter escape u");

    assert_eq!(h.buffer_text_at(&path), "");
}

/// The typing armed a request, and its answer replaces the rows the reader
/// chooses from. A selection key drops it, so the preview stays live.
#[test]
fn a_live_preview_outlasts_the_request_the_typing_armed() {
    let mut h = TestHarness::default();
    let path = popup_over(&mut h, "fo", &["foobar", "foobaz"]);
    assert!(
        h.stoat.pending_completion_request.is_pending(),
        "the typing armed a request",
    );

    h.type_keys("tab");
    h.advance_clock(COMPLETION_DEBOUNCE);

    assert_eq!(
        (h.buffer_text_at(&path), selected(&h), is_live(&h.stoat)),
        ("foobar".to_string(), Some(Some(0)), true),
    );
}

/// Types `typed` into an empty buffer in insert mode under a popup of
/// `labels`, each replacing the typed text.
fn popup_over(h: &mut TestHarness, typed: &str, labels: &[&str]) -> PathBuf {
    let path = open_scratch_file(h, "");
    h.type_keys("i");
    h.type_text(typed);
    let items = labels
        .iter()
        .map(|label| row(h, label, 0..typed.len(), false))
        .collect();
    install(h, items, 0..typed.len(), typed);
    path
}

/// The row that writes `insert_text`, a snippet when `snippet` is set, over
/// `range` of the focused buffer.
fn row(h: &TestHarness, insert_text: &str, range: Range<usize>, snippet: bool) -> CompletionItem {
    CompletionItem {
        label: insert_text.into(),
        source: CompletionSource::Word,
        kind: None,
        detail: None,
        replace_range: anchor_range_in_focused(&h.stoat, range),
        lead: None,
        insert_text: insert_text.into(),
        is_snippet: snippet,
        documentation: None,
        lsp_item: None,
        server: None,
    }
}

/// Opens `items` as the popup over `prefix_range`, where the reader typed
/// `prefix`.
fn install(
    h: &mut TestHarness,
    items: Vec<CompletionItem>,
    prefix_range: Range<usize>,
    prefix: &str,
) {
    h.stoat.pending_completion = Some(CompletionPopup {
        anchor_offset: prefix_range.start,
        prefix_range,
        prefix: prefix.into(),
        ..CompletionPopup::showing(items)
    });
}

/// The popup's selection, or `None` when no popup is open.
fn selected(h: &TestHarness) -> Option<Option<usize>> {
    h.stoat
        .pending_completion
        .as_ref()
        .map(|popup| popup.selected_idx)
}

/// The active snippet's tabstop groups and exits, resolved to offsets.
fn snippet_offsets(h: &TestHarness) -> Option<SnippetOffsets> {
    let snippet = h.stoat.active_snippet.as_ref()?;
    let (_, buffer_id) = h.stoat.focused_editor_ids()?;
    let handle = h.stoat.active_workspace().buffers.get(buffer_id)?;
    let buffer = handle.read().expect("poisoned");
    let groups = snippet
        .groups
        .iter()
        .map(|group| {
            group
                .iter()
                .map(|range| buffer.resolve_anchor(&range.start)..buffer.resolve_anchor(&range.end))
                .collect()
        })
        .collect();
    let exits = snippet
        .exit
        .iter()
        .map(|anchor| buffer.resolve_anchor(anchor))
        .collect();
    Some((groups, exits))
}
