use crossterm::event::{Event, KeyModifiers, MouseEvent, MouseEventKind};
use futures::FutureExt;
use ratatui::{buffer::Buffer, style::Style};
use std::{path::PathBuf, time::Duration};
use stoat::{
    EventLoop, action_handlers, app, cursor_motion,
    test_fixture::{open_buffer, open_kit_with_server, seed},
    test_harness::TestHarness,
    theme::scope,
};

#[test]
fn hover_routes_to_a_secondary_when_the_primary_lacks_it() {
    use lsp_types::{HoverProviderCapability, ServerCapabilities};
    use stoat::lsp::registry::ServerSelector;

    let mut h = TestHarness::with_size(80, 24);
    let primary = std::sync::Arc::new(stoat::host::FakeLsp::new());
    primary.set_capabilities(ServerCapabilities::default());
    let secondary = std::sync::Arc::new(stoat::host::FakeLsp::new());
    secondary.set_capabilities(ServerCapabilities {
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        ..ServerCapabilities::default()
    });
    h.stoat
        .lsp_registry
        .insert("primary".into(), primary.clone());
    h.stoat
        .lsp_registry
        .insert("secondary".into(), secondary.clone());
    h.stoat.lsp_registry.set_selectors(
        "rust".into(),
        vec![
            ServerSelector::all("primary".into()),
            ServerSelector::all("secondary".into()),
        ],
    );

    let root = seed(&mut h, &[("a.rs", "abc\ndef\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path.clone());
    secondary.set_hover(path.to_str().unwrap(), 0, 0, "from secondary");

    action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);
    h.settle();

    let popup = h
        .stoat
        .pending_hover
        .as_ref()
        .expect("the hover-capable secondary answered");
    assert_eq!(
        popup.lines,
        vec![vec![("from secondary".to_string(), Style::default())]]
    );
    assert_ne!(
        h.stoat.pending_message.as_deref(),
        Some("lsp: server does not support hover"),
        "a capable secondary means the noop sole host never gates hover out"
    );
}

#[test]
fn hover_position_encodes_with_the_routed_host() {
    use lsp_types::{HoverProviderCapability, ServerCapabilities};
    use stoat::{host::OffsetEncoding, lsp::registry::ServerSelector};

    let mut h = TestHarness::with_size(80, 24);
    let primary = std::sync::Arc::new(stoat::host::FakeLsp::new());
    primary.set_capabilities(ServerCapabilities::default());
    let secondary = std::sync::Arc::new(stoat::host::FakeLsp::new());
    secondary.set_capabilities(ServerCapabilities {
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        ..ServerCapabilities::default()
    });
    secondary.set_offset_encoding(OffsetEncoding::Utf8);
    h.stoat
        .lsp_registry
        .insert("primary".into(), primary.clone());
    h.stoat
        .lsp_registry
        .insert("secondary".into(), secondary.clone());
    h.stoat.lsp_registry.set_selectors(
        "rust".into(),
        vec![
            ServerSelector::all("primary".into()),
            ServerSelector::all("secondary".into()),
        ],
    );

    // The cursor sits after a 2-byte char, so the LSP column is 2 under UTF-8
    // and 1 under UTF-16. Placing the hover at column 2 means the popup only
    // appears when the position encodes with the routed host's UTF-8, not the
    // noop sole host's default UTF-16.
    let root = seed(&mut h, &[("a.rs", "\u{e9}x\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path.clone());
    cursor_motion::jump_to_offset(&mut h.stoat, 2);
    secondary.set_hover(path.to_str().unwrap(), 0, 2, "utf8 routed");

    action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);
    h.settle();

    let popup = h
        .stoat
        .pending_hover
        .as_ref()
        .expect("hover position encoded with the routed host's UTF-8");
    assert_eq!(
        popup.lines,
        vec![vec![("utf8 routed".to_string(), Style::default())]]
    );
}

/// Install two hover-capable fakes routed primary-then-secondary for `rust`,
/// open a buffer, and return the fakes and its path.
fn two_hover_servers(
    h: &mut TestHarness,
) -> (
    std::sync::Arc<stoat::host::FakeLsp>,
    std::sync::Arc<stoat::host::FakeLsp>,
    PathBuf,
) {
    use lsp_types::{HoverProviderCapability, ServerCapabilities};
    use stoat::lsp::registry::ServerSelector;

    let caps = ServerCapabilities {
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        ..ServerCapabilities::default()
    };
    let primary = std::sync::Arc::new(stoat::host::FakeLsp::new());
    primary.set_capabilities(caps.clone());
    let secondary = std::sync::Arc::new(stoat::host::FakeLsp::new());
    secondary.set_capabilities(caps);
    h.stoat
        .lsp_registry
        .insert("primary".into(), primary.clone());
    h.stoat
        .lsp_registry
        .insert("secondary".into(), secondary.clone());
    h.stoat.lsp_registry.set_selectors(
        "rust".into(),
        vec![
            ServerSelector::all("primary".into()),
            ServerSelector::all("secondary".into()),
        ],
    );

    let root = seed(h, &[("a.rs", "abc\ndef\n")]);
    let path = root.join("a.rs");
    open_buffer(h, path.clone());
    (primary, secondary, path)
}

fn hover_body(h: &TestHarness) -> String {
    h.stoat
        .pending_hover
        .as_ref()
        .expect("hover popup")
        .lines
        .iter()
        .map(|line| line.iter().map(|(t, _)| t.as_str()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn hover_merges_sections_from_two_servers() {
    let mut h = TestHarness::with_size(80, 24);
    let (primary, secondary, path) = two_hover_servers(&mut h);
    let p = path.to_str().unwrap();
    primary.set_hover(p, 0, 0, "alpha docs");
    secondary.set_hover(p, 0, 0, "beta docs");

    action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);
    h.settle();

    let body = hover_body(&h);
    for needle in ["primary", "secondary", "alpha docs", "beta docs"] {
        assert!(
            body.contains(needle),
            "merged hover missing {needle:?}: {body:?}"
        );
    }
}

#[test]
fn hover_omits_the_header_when_only_one_server_answers() {
    let mut h = TestHarness::with_size(80, 24);
    let (_primary, secondary, path) = two_hover_servers(&mut h);
    secondary.set_hover(path.to_str().unwrap(), 0, 0, "from secondary");

    action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);
    h.settle();

    let popup = h
        .stoat
        .pending_hover
        .as_ref()
        .expect("the content section is shown");
    assert_eq!(
        popup.lines,
        vec![vec![("from secondary".to_string(), Style::default())]],
        "a lone responder renders unheaded"
    );
}

#[test]
fn hover_no_result_reports_no_hover_info() {
    let mut h = TestHarness::with_size(80, 24);
    enable_hover(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    open_buffer(&mut h, root.join("main.rs"));

    action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);
    h.settle();

    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("lsp: no hover info"),
    );
}

#[test]
fn hover_no_result_during_progress_names_the_operation() {
    use lsp_types::{NumberOrString, WorkDoneProgress, WorkDoneProgressBegin};
    use stoat::host::LspNotification;

    let mut h = TestHarness::with_size(80, 24);
    enable_hover(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    open_buffer(&mut h, root.join("main.rs"));

    h.stoat.lsp_progress.update(
        "primary",
        &LspNotification::Progress {
            token: NumberOrString::Number(1),
            value: WorkDoneProgress::Begin(WorkDoneProgressBegin {
                title: "indexing".into(),
                cancellable: None,
                message: None,
                percentage: None,
            }),
        },
    );

    action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);
    h.settle();

    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("lsp: no hover info yet (primary indexing)"),
    );
}

#[test]
fn hover_request_failure_reports_it() {
    let mut h = TestHarness::with_size(80, 24);
    enable_hover(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    open_buffer(&mut h, root.join("main.rs"));

    h.fake_lsp()
        .fail_next_request("textDocument/hover", std::io::ErrorKind::Other);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);
    h.settle();

    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("lsp: hover request failed"),
    );
}

#[test]
fn in_flight_hover_shows_a_status_segment() {
    let mut h = TestHarness::with_size(80, 24);
    enable_hover(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    open_buffer(&mut h, root.join("main.rs"));

    // Hold the response open so the request stays in flight through render.
    h.fake_lsp()
        .set_request_delay("textDocument/hover", Duration::from_secs(60));
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);
    h.settle();
    assert!(
        h.stoat.pending_hover_request.is_pending(),
        "the delayed hover request stays in flight",
    );

    let buf = h.render_composited();
    let shown = (0..buf.area.height).any(|y| {
        let row: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
        row.replace('─', " ").contains("lsp: hover...")
    });
    assert!(shown, "the status bar shows the in-flight hover segment");
}

fn enable_hover(h: &TestHarness) {
    use lsp_types::{HoverProviderCapability, ServerCapabilities};
    h.fake_lsp().set_capabilities(ServerCapabilities {
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        ..Default::default()
    });
}

#[test]
fn hover_popup_appears_on_response() {
    let mut h = TestHarness::with_size(80, 24);
    enable_hover(&h);
    let root = seed(&mut h, &[("main.rs", "abc\ndef\nghi\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_hover(path.to_str().unwrap(), 0, 0, "fn foo() -> u32");
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);
    h.settle();
    let popup = h.stoat.pending_hover.as_ref().expect("popup");
    assert_eq!(
        popup.lines,
        vec![vec![("fn foo() -> u32".to_string(), Style::default())]]
    );
    assert_eq!(popup.anchor_offset, 0);
}

#[test]
fn a_hover_flushes_the_edit_its_position_was_measured_after() {
    use lsp_types::{
        HoverProviderCapability, ServerCapabilities, TextDocumentSyncCapability,
        TextDocumentSyncKind,
    };
    let mut h = TestHarness::with_size(80, 24);
    h.fake_lsp().set_capabilities(ServerCapabilities {
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        text_document_sync: Some(TextDocumentSyncCapability::Kind(
            TextDocumentSyncKind::INCREMENTAL,
        )),
        ..Default::default()
    });
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());

    h.type_keys("i");
    h.type_text("x");
    // No clock advance, so the change debounce has not run out on its own.
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);
    h.settle();

    let sent: Vec<String> = h
        .fake_lsp()
        .observed_changes()
        .iter()
        .flat_map(|c| c.content_changes.iter().map(|e| e.text.clone()))
        .collect();
    assert_eq!(
        sent,
        vec!["x".to_string()],
        "hover named a position in text the server was never sent",
    );
}

#[test]
fn hover_response_dropped_when_focus_moved_to_another_editor() {
    let mut h = TestHarness::with_size(80, 24);
    enable_hover(&h);
    let root = seed(&mut h, &[("main.rs", "abc\ndef\nghi\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_hover(path.to_str().unwrap(), 0, 0, "fn foo() -> u32");

    // Hover from the focused pane, then split so focus moves to the new
    // pane's editor before the response settles.
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    h.settle();

    assert!(
        h.stoat.pending_hover.is_none(),
        "a response for an editor that lost focus is dropped"
    );
}

#[test]
fn hover_response_signals_redraw_notify() {
    let mut h = TestHarness::with_size(80, 24);
    enable_hover(&h);
    let root = seed(&mut h, &[("main.rs", "abc\ndef\nghi\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_hover(path.to_str().unwrap(), 0, 0, "fn foo() -> u32");

    // open_buffer's parse/reindex also wakes redraw_notify. Consume that
    // permit (against an Arc clone, so the observer never borrows `h`
    // across settle) before triggering hover, leaving the hover
    // response's wake as the only one to observe. Notify holds at most
    // one permit, so a single drain clears it.
    let redraw = h.stoat.redraw_notify.clone();
    let _ = redraw.notified().now_or_never();

    action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);
    h.settle();

    let notified = redraw.notified();
    tokio::pin!(notified);
    assert!(
        notified.enable(),
        "hover response should wake redraw_notify so the popup paints \
         without waiting for the next keystroke",
    );
}

#[test]
fn hover_no_response_clears_request() {
    let mut h = TestHarness::with_size(80, 24);
    enable_hover(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    open_buffer(&mut h, root.join("main.rs"));
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);
    h.settle();
    assert!(h.stoat.pending_hover.is_none());
    assert!(!h.stoat.pending_hover_request.is_pending());
}

#[test]
fn hover_unsupported_capability_is_noop() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_hover(path.to_str().unwrap(), 0, 0, "ignored");
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);
    h.settle();
    assert!(h.stoat.pending_hover.is_none());
    assert!(!h.stoat.pending_hover_request.is_pending());
}

#[test]
fn hover_without_capability_reports_it_in_the_status() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    open_buffer(&mut h, root.join("main.rs"));

    action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);

    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("lsp: server does not support hover"),
    );
}

/// Populate a hover popup over `main.rs`, leaving the editor in normal mode.
fn open_hover(h: &mut TestHarness) {
    enable_hover(h);
    let root = seed(h, &[("main.rs", "abc\ndef\nghi\n")]);
    let path = root.join("main.rs");
    open_buffer(h, path.clone());
    h.fake_lsp()
        .set_hover(path.to_str().expect("utf8 path"), 0, 0, "details");
    h.type_keys("space l i");
    h.settle();
    assert!(h.stoat.pending_hover.is_some(), "popup should be open");
}

#[test]
fn hover_dismissed_by_escape() {
    use crossterm::event::{Event, KeyCode};
    use stoat::test_harness::keys;
    let mut h = TestHarness::with_size(80, 24);
    open_hover(&mut h);

    h.stoat.update(Event::Key(keys::key(KeyCode::Esc)));
    assert!(h.stoat.pending_hover.is_none());
    assert!(!h.stoat.pending_hover_request.is_pending());
}

#[test]
fn hover_dismissed_by_ctrl_c_without_quitting() {
    use crossterm::event::Event;
    use stoat::{UpdateEffect, test_harness::keys};
    let mut h = TestHarness::with_size(80, 24);
    open_hover(&mut h);

    let effect = h.stoat.update(Event::Key(keys::ctrl('c')));
    assert!(
        matches!(effect, UpdateEffect::Redraw),
        "Ctrl-c closes the hover rather than quitting the app"
    );
    assert!(h.stoat.pending_hover.is_none());
}

#[test]
fn hover_dismissed_entering_insert_mode() {
    use crossterm::event::{Event, KeyCode};
    use stoat::test_harness::keys;
    let mut h = TestHarness::with_size(80, 24);
    open_hover(&mut h);

    // `i` is SetMode(insert)-only, so it skips the post-dispatch clear; the
    // auto-close intercept closes the popup and the key still enters insert.
    h.stoat.update(Event::Key(keys::key(KeyCode::Char('i'))));
    assert!(h.stoat.pending_hover.is_none(), "the popup closes");
    assert_eq!(
        h.stoat.focused_mode(),
        "insert",
        "and the key still dispatches"
    );
}

fn hover_scroll(h: &TestHarness) -> usize {
    h.stoat
        .pending_hover
        .as_ref()
        .expect("popup")
        .scroll_half_pages
}

fn scroll_event(kind: MouseEventKind, column: u16, row: u16) -> Event {
    Event::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
}

#[test]
fn hover_scrolls_by_half_pages() {
    use crossterm::event::Event;
    use stoat::test_harness::keys;
    let mut h = TestHarness::with_size(80, 24);
    open_hover(&mut h);

    h.stoat.update(Event::Key(keys::ctrl('d')));
    h.stoat.update(Event::Key(keys::ctrl('d')));
    assert_eq!(hover_scroll(&h), 2);
    h.stoat.update(Event::Key(keys::ctrl('u')));
    assert_eq!(hover_scroll(&h), 1);
    assert!(
        h.stoat.pending_hover.is_some(),
        "scrolling consumes the key without closing the popup"
    );
}

#[test]
fn hover_scroll_up_saturates_at_the_top() {
    use crossterm::event::Event;
    use stoat::test_harness::keys;
    let mut h = TestHarness::with_size(80, 24);
    open_hover(&mut h);

    h.stoat.update(Event::Key(keys::ctrl('u')));
    assert_eq!(hover_scroll(&h), 0);
    assert!(h.stoat.pending_hover.is_some());
}

#[test]
fn wheel_over_the_popup_scrolls_it() {
    let mut h = TestHarness::with_size(80, 24);
    open_hover(&mut h);
    // Render once so render_hover stamps the popup's screen rect.
    h.stoat.render();

    let area = h.stoat.pending_hover.as_ref().expect("popup").area;
    h.stoat.update(scroll_event(
        MouseEventKind::ScrollDown,
        area.x + area.width / 2,
        area.y + area.height / 2,
    ));

    assert_eq!(hover_scroll(&h), 1, "the wheel scrolls the popup");
    assert!(h.stoat.pending_hover.is_some(), "and leaves it open");
}

#[test]
fn wheel_outside_the_popup_leaves_it_unscrolled() {
    let mut h = TestHarness::with_size(80, 24);
    open_hover(&mut h);
    h.stoat.render();

    let area = h.stoat.pending_hover.as_ref().expect("popup").area;
    // Just past the popup's bottom edge, still over the editor pane.
    h.stoat.update(scroll_event(
        MouseEventKind::ScrollDown,
        area.x,
        area.y + area.height,
    ));

    assert_eq!(
        hover_scroll(&h),
        0,
        "a wheel off the popup does not scroll it"
    );
    assert!(h.stoat.pending_hover.is_some(), "and leaves it open");
}

#[test]
fn snapshot_hover_scrolled_down() {
    use crossterm::event::Event;
    use stoat::test_harness::keys;
    let mut h = TestHarness::with_size(40, 12);
    enable_hover(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    let body = (0..20)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    h.fake_lsp().set_hover(path.to_str().unwrap(), 0, 0, &body);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);
    h.settle();
    h.stoat.update(Event::Key(keys::ctrl('d')));
    h.stoat.update(Event::Key(keys::ctrl('d')));
    h.assert_snapshot("snapshot_hover_scrolled");
}

#[test]
fn snapshot_hover_below_when_tall() {
    let mut h = TestHarness::with_size(40, 20);
    enable_hover(&h);
    let source = (0..12)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let root = seed(&mut h, &[("main.rs", &source)]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());

    // Cursor on buffer line 5, leaving room below for the tall body.
    if let Some(editor) = app::focused_editor_mut(&mut h.stoat) {
        action_handlers::movement::set_cursor_row(editor, 5);
    }

    let body = (0..10)
        .map(|i| format!("hover {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    h.fake_lsp().set_hover(path.to_str().unwrap(), 5, 0, &body);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);
    h.settle();
    h.assert_snapshot("snapshot_hover_below_when_tall");
}

#[test]
fn hover_cleared_on_motion() {
    let mut h = TestHarness::with_size(80, 24);
    enable_hover(&h);
    let root = seed(&mut h, &[("main.rs", "abc\ndef\nghi\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_hover(path.to_str().unwrap(), 0, 0, "details");
    h.type_keys("space l i");
    h.settle();
    assert!(h.stoat.pending_hover.is_some());
    h.type_keys("j");
    assert!(h.stoat.pending_hover.is_none());
}

#[test]
fn space_l_i_triggers_hover() {
    let mut h = TestHarness::with_size(80, 24);
    enable_hover(&h);
    let root = seed(&mut h, &[("main.rs", "abc\ndef\nghi\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_hover(path.to_str().unwrap(), 0, 0, "documentation");
    h.type_keys("space l i");
    h.settle();
    let popup = h.stoat.pending_hover.as_ref().expect("popup");
    assert_eq!(
        popup.lines,
        vec![vec![("documentation".to_string(), Style::default())]]
    );
    assert_eq!(h.stoat.focused_mode(), "normal");
}

#[test]
fn hover_renders_highlighted_code_and_prose() {
    let mut h = TestHarness::with_size(80, 24);
    enable_hover(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_hover(
        path.to_str().unwrap(),
        0,
        0,
        "```rust\nfn foo()\n```\nDocs here",
    );
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);
    h.settle();
    let popup = h.stoat.pending_hover.as_ref().expect("popup");

    let texts: Vec<String> = popup
        .lines
        .iter()
        .map(|line| line.iter().map(|(text, _)| text.as_str()).collect())
        .collect();
    assert_eq!(texts, vec!["fn foo()", "", "Docs here"]);
    assert!(
        popup.lines[0].len() > 1,
        "the rust code line is syntax-highlighted into multiple spans"
    );
}

#[test]
fn snapshot_hover_popup_above_cursor() {
    let mut h = TestHarness::with_size(40, 12);
    enable_hover(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_hover(path.to_str().unwrap(), 0, 0, "fn foo() -> u32");
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);
    h.settle();
    h.assert_snapshot("snapshot_hover_popup");
}

/// A hover's box ends in a footer row that names the goto keys on the
/// raised surface, below the body. The row reads the same in a scene that
/// draws text runs and in a plain terminal's cells.
#[test]
fn a_hover_footer_names_the_goto_keys_on_the_raised_surface() {
    let mut h = TestHarness::with_size(40, 12);
    hover_over_main(&mut h, "fn foo() -> u32");
    let rows_and_fills = |h: &TestHarness, buf: &Buffer| {
        let area = h.stoat.pending_hover.as_ref().expect("popup").area;
        let mut fills: Vec<_> = (area.x + 1..area.right() - 1)
            .map(|x| buf[(x, area.bottom() - 2)].bg)
            .collect();
        fills.dedup();
        (box_rows(h, buf), fills)
    };

    let rich = {
        let buf = h.render_composited();
        rows_and_fills(&h, &buf)
    };
    h.stoat.stoatty = false;
    let plain = h.stoat.render();

    let raised = h.stoat.theme.get(scope::UI_SURFACE_RAISED).bg;
    let want = (
        vec![
            format!("{:<28}", "fn foo() -> u32"),
            "gd definition  gr references".to_string(),
        ],
        vec![raised.expect("the theme sets a raised fill")],
    );
    assert_eq!([rich, rows_and_fills(&h, &plain)], [want.clone(), want]);
}

/// A box too short for the footer and three body rows gives the body every
/// row.
#[test]
fn a_squeezed_hover_box_drops_its_footer() {
    let mut h = TestHarness::with_size(40, 8);
    let body = (0..20)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    hover_over_main(&mut h, &body);

    let buf = h.render_composited();
    assert_eq!(
        box_rows(&h, &buf),
        [format!("{:<28}", "line 0"), format!("{:<28}", "line 1")],
    );
}

/// A low window keeps the hover box inside it, over the cursor's line where the
/// lines under that one are too few. A window of fewer rows than the least box
/// shows no hover.
#[test]
fn a_hover_box_stays_inside_a_low_window() {
    let mut h = TestHarness::with_size(40, 12);
    hover_over_main(&mut h, "fn foo() -> u32");

    let boxes = [5, 4, 3, 2].map(|height| {
        h.resize(40, height);
        let area = h.stoat.pending_hover.as_ref().expect("popup").area;
        let shown = h.rendered_text().contains("fn foo() -> u32");
        (area.top()..area.bottom(), shown)
    });
    assert_eq!(
        boxes,
        [(1..4, true), (1..4, true), (0..3, true), (0..0, false)]
    );
}

/// Plain prose in the body takes the theme's text color, not the box's
/// border hue, in a scene that draws text runs and in a plain terminal.
#[test]
fn hover_prose_takes_the_text_color() {
    let mut h = TestHarness::with_size(40, 12);
    hover_over_main(&mut h, "fn foo() -> u32");
    let prose_colors = |h: &TestHarness, buf: &Buffer| {
        let area = h.stoat.pending_hover.as_ref().expect("popup").area;
        let mut colors: Vec<_> = (area.x + 1..area.x + 16)
            .map(|x| buf[(x, area.y + 1)].fg)
            .collect();
        colors.dedup();
        colors
    };

    let rich = {
        let buf = h.render_composited();
        prose_colors(&h, &buf)
    };
    h.stoat.stoatty = false;
    let plain = h.stoat.render();

    let text = h.stoat.theme.get(scope::UI_TEXT).fg;
    let want = vec![text.expect("the theme sets a text color")];
    assert_eq!([rich, prose_colors(&h, &plain)], [want.clone(), want]);
}

/// Open a hover with `body` over the first line of a one-line `main.rs`.
fn hover_over_main(h: &mut TestHarness, body: &str) {
    enable_hover(h);
    let root = seed(h, &[("main.rs", "fn foo() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(h, path.clone());
    h.fake_lsp()
        .set_hover(path.to_str().expect("utf8 path"), 0, 0, body);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);
    h.settle();
}

/// The text of each row inside the open hover box's border in `buf`.
fn box_rows(h: &TestHarness, buf: &Buffer) -> Vec<String> {
    let area = h.stoat.pending_hover.as_ref().expect("popup").area;
    (area.y + 1..area.bottom() - 1)
        .map(|y| {
            (area.x + 1..area.right() - 1)
                .map(|x| buf[(x, y)].symbol())
                .collect()
        })
        .collect()
}

/// The hover key over a step's word in a `.kit` buffer shows the step's
/// usage and its line from Kit's reference.
#[test]
fn a_kit_keyword_hovers_with_its_usage() {
    let mut h = TestHarness::with_size(80, 24);
    h.allow_host_swap();
    open_kit_with_server(&mut h);
    h.type_text("take");
    h.type_keys("escape");

    action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);
    h.settle();

    assert_eq!(
        hover_body(&h),
        "take 5..10\n\nkeeps the first n records, or a slice counted from 1",
    );
}
