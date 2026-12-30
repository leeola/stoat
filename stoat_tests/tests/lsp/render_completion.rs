use ratatui::{buffer::Buffer, layout::Rect, style::Color};
use std::{array, ops::Range};
use stoat::{
    EventLoop, apc_emit,
    completion::{CompletionItem, CompletionItemKind, CompletionPopup, CompletionSource},
    test_fixture::{completion_request::served, open_scratch_file, render_completion::make_item},
    test_harness::TestHarness,
};
use stoatty_protocol::command::{
    BorderStyle, Command, Edge, PanelCommand, PanelShadow, decode_stream,
};

/// The paint and the pool emit both need the popup's rects, and producing
/// them locks the focused buffer to read the match prefix and measures
/// every visible label. Both run inside one Redraw, so the second reads
/// what the first left rather than repeating that work.
#[test]
fn a_frame_lays_the_popup_out_once() {
    let mut h = TestHarness::with_size(40, 24);
    let _path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.stoat.pending_completion = Some(CompletionPopup {
        selected_idx: Some(0),
        ..CompletionPopup::showing(vec![make_item("alpha"), make_item("beta")])
    });

    // The pool emit is the second consumer, and it ships nothing without a
    // stoatty listening, so without these it never asks for a layout at all.
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty = true;

    h.stoat.completion_layouts.set(0);
    h.stoat.render();
    apc_emit::emit_smooth_scroll(&mut h.stoat);

    assert_eq!(
        h.stoat.completion_layouts.get(),
        1,
        "the paint and the emit share one layout",
    );

    h.stoat.render();
    apc_emit::emit_smooth_scroll(&mut h.stoat);

    assert_eq!(
        h.stoat.completion_layouts.get(),
        2,
        "and the next frame lays out again rather than reusing a stale one",
    );
}

/// Every other cursor popup prefers the space above the cursor, and
/// completion is the one that prefers below. The snapshots all anchor at
/// offset 0, where there is no room above and both preferences agree, so
/// none of them would notice the difference.
#[test]
fn the_popup_opens_below_the_cursor_when_either_side_would_fit() {
    let mut h = TestHarness::with_size(40, 24);
    let _path = open_scratch_file(&mut h, &"line\n".repeat(20));
    h.type_keys("i");
    // Row 10 of a 20-line buffer on a 24-row terminal, so a four-row popup
    // has room on either side and only the preference decides.
    let anchor_offset = "line\n".len() * 10;
    h.stoat.pending_completion = Some(CompletionPopup {
        anchor_offset,
        prefix_range: anchor_offset..anchor_offset,
        ..CompletionPopup::showing(vec![make_item("alpha"), make_item("beta")])
    });

    let (_, cursor) =
        stoat::render::cursor_popup::focused_editor_popup_ctx(&mut h.stoat, anchor_offset)
            .expect("the anchor resolves to a cell on screen");
    let (_, layout) = stoat::render::completion::completion_popup_layout(&mut h.stoat)
        .expect("the popup lays out");

    assert!(
        layout.popup_area.y > cursor.1,
        "the popup starts under cursor row {}, not at {}",
        cursor.1,
        layout.popup_area.y
    );
}

#[test]
fn snapshot_popup_basic_three_items_selected_middle() {
    let mut h = TestHarness::with_size(40, 12);
    let _path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.stoat.pending_completion = Some(CompletionPopup {
        selected_idx: Some(1),
        anchor_offset: 0,
        prefix_range: 0..0,
        ..CompletionPopup::showing(vec![
            make_item("println"),
            make_item("print"),
            make_item("panic"),
        ])
    });
    h.assert_snapshot("snapshot_completion_popup_basic");
}

#[test]
fn snapshot_popup_shows_detail_footer_for_selected_row() {
    let mut h = TestHarness::with_size(40, 12);
    let _path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    let mut foo = make_item("foo");
    foo.detail = Some("fn foo() -> u32".into());
    foo.documentation = Some("Returns the foo.\nMore details.".into());
    h.stoat.pending_completion = Some(CompletionPopup {
        selected_idx: Some(0),
        ..CompletionPopup::showing(vec![foo, make_item("bar")])
    });
    h.assert_snapshot("snapshot_completion_popup_detail_footer");
}

#[test]
fn snapshot_popup_scrolls_when_selected_past_window() {
    let mut h = TestHarness::with_size(40, 16);
    let _path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    let items: Vec<CompletionItem> = (0..15)
        .map(|i| make_item(&format!("item_{i:02}")))
        .collect();
    h.stoat.pending_completion = Some(CompletionPopup {
        selected_idx: Some(12),
        ..CompletionPopup::showing(items)
    });
    h.assert_snapshot("snapshot_completion_popup_scrolling");
}

#[test]
fn snapshot_popup_highlights_matched_chars() {
    let mut h = TestHarness::with_size(40, 12);
    let _path = open_scratch_file(&mut h, "pri");
    h.type_keys("A");
    h.stoat.pending_completion = Some(CompletionPopup {
        selected_idx: Some(0),
        anchor_offset: 3,
        prefix_range: 0..3,
        ..CompletionPopup::showing(vec![
            make_item("println"),
            make_item("print"),
            make_item("panic"),
        ])
    });
    h.assert_snapshot("snapshot_completion_popup_with_match");
}

/// A row highlights all that the reader typed for its item, and a label that a
/// server matches by another text highlights the word alone.
#[test]
fn a_label_highlights_what_the_reader_typed_for_its_item() {
    let highlights = |typed: &str, word: Range<usize>| -> [String; 5] {
        let mut h = TestHarness::with_size(40, 12);
        let _path = open_scratch_file(&mut h, typed);
        h.type_keys("A");
        let item = |label: &str, filter: Option<&str>, lead: Option<&str>| CompletionItem {
            lead: lead.map(str::to_owned),
            ..served(label, filter, None)
        };
        h.stoat.pending_completion = Some(CompletionPopup {
            anchor_offset: 0,
            prefix_range: word,
            ..CompletionPopup::showing(vec![
                item("my-color", None, Some("my-")),
                item("arc", None, None),
                item("arc", None, Some("my-")),
                item("cyan", Some("my-cyan"), Some("my-")),
                CompletionItem {
                    source: CompletionSource::Path,
                    ..item("my-Cat", None, Some("My-"))
                },
            ])
        });

        let buf = h.stoat.render();
        let (_, layout) = stoat::render::completion::completion_popup_layout(&mut h.stoat)
            .expect("the popup lays out");
        let marked = h.stoat.theme.list_match().fg.expect("a match has a color");
        array::from_fn(|row| {
            let y = layout.inner.y + row as u16;
            (layout.inner.left()..layout.inner.right())
                .map(|x| &buf[(x, y)])
                .filter(|cell| cell.fg == marked)
                .map(|cell| cell.symbol())
                .collect()
        })
    };

    assert_eq!(highlights("my-c", 3..4), ["my-c", "c", "", "c", "my-C"]);
    assert_eq!(highlights("my-", 3..3), ["my-", "", "", "", "my-"]);
}

#[test]
fn no_popup_state_renders_no_paint_block() {
    let mut h = TestHarness::with_size(40, 6);
    let _path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    assert!(h.stoat.pending_completion.is_none());
    h.assert_snapshot("snapshot_completion_popup_absent");
}

/// The badge cell of each kind class as (glyph, foreground, background),
/// with an item of a kind that has no badge last, and the panels the rows
/// draw.
///
/// A badge cell keeps the box's background, and its box is a panel in the
/// kind's tint. The selected first row is a box across the row in the
/// selection fill with 4 px corners and no accent bar. It goes out ahead of
/// the first badge's box, which shows over it.
#[test]
fn each_kind_class_leads_its_row_with_its_badge() {
    let kinds = [
        CompletionItemKind::Function,
        CompletionItemKind::Struct,
        CompletionItemKind::Module,
        CompletionItemKind::Field,
        CompletionItemKind::Keyword,
        CompletionItemKind::Snippet,
    ];
    let items = kinds.map(|kind| CompletionItem {
        kind: Some(kind),
        ..make_item("x")
    });
    let (buf, inner, h) = painted(items.to_vec());

    let badges: Vec<(&str, Color, Color)> = (inner.y..inner.y + kinds.len() as u16)
        .map(|y| {
            let cell = &buf[(inner.x, y)];
            (cell.symbol(), cell.fg, cell.bg)
        })
        .collect();
    let scene = decode_stream(&h.stoat.surface.apc_scene.all_bytes());
    let panels: Vec<PanelCommand> = scene
        .iter()
        .filter_map(|command| match command {
            Command::Panel(panel) if (panel.left, panel.height) == (inner.x, 1) => Some(*panel),
            _ => None,
        })
        .collect();
    let (x, y) = ((inner.x * 16) as i16, (inner.y * 16) as i16);
    let selection_bar = scene.iter().any(
        |command| matches!(command, Command::Bar(bar) if (bar.x, bar.y, bar.height) == (x, y, 16)),
    );
    let bytes = |hex: u32| [(hex >> 16) as u8, (hex >> 8) as u8, hex as u8];
    let rgb = |hex: u32| {
        let [r, g, b] = bytes(hex);
        Color::Rgb(r, g, b)
    };
    let panel = |row: u16, width: u16, hex: u32, edges: [Edge; 4]| PanelCommand {
        top: inner.y + row,
        left: inner.x,
        width,
        height: 1,
        style: BorderStyle::None_,
        border: bytes(hex),
        corner_radius: 4,
        fill: Some(bytes(hex)),
        shadow: PanelShadow::None_,
        edges,
        corners: 0,
        fillets: 0,
        fillet_radius: 2,
        hatch: None,
        above_pools: false,
        backdrop: false,
        anchor: None,
    };
    let chip = |row: u16, hex: u32| panel(row, 1, hex, Edge::symmetric(0, 1));
    assert_eq!(
        (badges, panels, selection_bar),
        (
            vec![
                ("f", rgb(0x7fb0ff), rgb(0x252830)),
                ("c", rgb(0x6cc7d6), rgb(0x252830)),
                ("m", rgb(0xc59af0), rgb(0x252830)),
                ("v", rgb(0xa3a9b5), rgb(0x252830)),
                ("k", rgb(0xe8bd6a), rgb(0x252830)),
                (" ", rgb(0xdfe2e8), rgb(0x252830)),
            ],
            vec![
                panel(0, inner.width, 0x243552, Edge::symmetric(0, 0)),
                chip(0, 0x223049),
                chip(1, 0x1e3237),
                chip(2, 0x2a2236),
                chip(3, 0x2c3039),
                chip(4, 0x2c3039),
            ],
            false,
        ),
    );
}

/// A row ends in the detail's leading word, or else in its kind's name, and
/// the box holds the longest label and the longest word two columns apart.
/// The footer under them fills its whole row, past a shorter detail.
#[test]
fn a_row_ends_in_the_word_that_names_its_kind() {
    let item = |label: &str, kind, detail: Option<&str>| CompletionItem {
        kind,
        detail: detail.map(str::to_owned),
        ..make_item(label)
    };
    let (buf, inner, _) = painted(vec![
        item(
            "modal_frame",
            Some(CompletionItemKind::Function),
            Some("fn(&self) -> Rect"),
        ),
        item(
            "MODAL_MARGIN",
            Some(CompletionItemKind::Constant),
            Some("size_t"),
        ),
        item("modals", Some(CompletionItemKind::Module), None),
        item("word", None, None),
    ]);

    let rows: Vec<String> = (inner.y..inner.y + inner.height)
        .map(|y| {
            (inner.x..inner.x + inner.width)
                .map(|x| buf[(x, y)].symbol())
                .collect()
        })
        .collect();
    assert_eq!(
        rows,
        [
            "f modal_frame       fn",
            "c MODAL_MARGIN  size_t",
            "m modals        module",
            "  word                ",
        ]
    );

    let footer_y = inner.y + inner.height + 1;
    let footer: Vec<Color> = (inner.x..inner.x + inner.width)
        .map(|x| buf[(x, footer_y)].bg)
        .collect();
    assert_eq!(
        footer,
        [Color::Rgb(0x1e, 0x21, 0x27); 22],
        "the raised footer fills the row past the shorter detail"
    );
}

/// A box clamped to the footer's height keeps its rows for the list.
#[test]
fn a_box_too_short_for_the_footer_drops_it() {
    let mut foo = make_item("foo");
    foo.detail = Some("fn foo() -> u32".into());
    let mut h = TestHarness::with_size(40, 5);
    let _path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.stoat.pending_completion = Some(CompletionPopup {
        selected_idx: Some(0),
        ..CompletionPopup::showing(vec![foo])
    });

    let (_, layout) = stoat::render::completion::completion_popup_layout(&mut h.stoat)
        .expect("the popup lays out");
    assert_eq!(
        (layout.popup_area.height, layout.inner.height, layout.detail),
        (4, 2, None)
    );
}

/// The popup over `items`, the first selected, painted into a 40 by 12
/// frame, alongside its row region and the harness that painted it.
fn painted(items: Vec<CompletionItem>) -> (Buffer, Rect, TestHarness) {
    let mut h = TestHarness::with_size(40, 12);
    let _path = open_scratch_file(&mut h, "");
    h.type_keys("i");
    h.stoat.pending_completion = Some(CompletionPopup {
        selected_idx: Some(0),
        ..CompletionPopup::showing(items)
    });

    let buf = h.stoat.render();
    let (_, layout) = stoat::render::completion::completion_popup_layout(&mut h.stoat)
        .expect("the popup lays out");
    (buf, layout.inner, h)
}
