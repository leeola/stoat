use futures::channel::oneshot;
use lsp_types::{
    DocumentHighlight, DocumentSymbol, DocumentSymbolResponse, FoldingRange,
    FoldingRangeProviderCapability, NumberOrString,
    request::{DocumentHighlightRequest, FoldingRangeRequest, InlayHintRequest, Request},
};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use stoat::{
    EventLoop, buffer_lifecycle,
    diff_changes::DiffChangesState,
    display_map::{HighlightKey, HighlightLayer},
    host::{OffsetEncoding, lsp::IncomingRequest},
    location_picker::LocationEntry,
    multi_buffer::ShownRange,
    symbol_finder::{SymbolFinderScope, SymbolTarget},
    test_fixture::{
        diag, enable_document_symbols, enable_document_symbols_and_hover, enable_workspace_symbols,
        flat_symbol, install_two_servers, open_buffer, popups, raise_popups, seed,
    },
    test_harness::TestHarness,
};
use stoat_action::OpenFile;
use stoat_text::Point;

#[test]
fn lsp_for_feature_routes_to_the_capable_server() {
    use lsp_types::{CompletionOptions, HoverProviderCapability, ServerCapabilities};
    use stoat::{
        host::{LanguageServerFeature, LspHost},
        lsp::registry::ServerSelector,
    };

    let mut h = TestHarness::with_size(80, 24);
    let hover_server = std::sync::Arc::new(stoat::host::FakeLsp::new());
    hover_server.set_capabilities(ServerCapabilities {
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        ..ServerCapabilities::default()
    });
    let completion_server = std::sync::Arc::new(stoat::host::FakeLsp::new());
    completion_server.set_capabilities(ServerCapabilities {
        completion_provider: Some(CompletionOptions::default()),
        ..ServerCapabilities::default()
    });
    h.stoat
        .lsp_registry
        .insert("primary".into(), hover_server.clone());
    h.stoat
        .lsp_registry
        .insert("tailwind".into(), completion_server.clone());
    h.stoat.lsp_registry.set_selectors(
        "rust".into(),
        vec![
            ServerSelector::all("primary".into()),
            ServerSelector::all("tailwind".into()),
        ],
    );

    let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);
    open_buffer(&mut h, root.join("a.rs"));
    let id = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(&root.join("a.rs"))
        .expect("buffer open");

    let hover: std::sync::Arc<dyn LspHost> = hover_server.clone();
    let completion: std::sync::Arc<dyn LspHost> = completion_server.clone();
    assert!(
        std::sync::Arc::ptr_eq(
            &stoat::lsp::hosts::lsp_for_feature(&h.stoat, id, LanguageServerFeature::Hover),
            &hover,
        ),
        "hover routes to the hover-capable server"
    );
    assert!(
        std::sync::Arc::ptr_eq(
            &stoat::lsp::hosts::lsp_for_feature(&h.stoat, id, LanguageServerFeature::Completion),
            &completion,
        ),
        "completion routes to the completion-capable server"
    );
}

#[test]
fn goto_definition_routes_to_a_secondary_when_the_primary_lacks_it() {
    use lsp_types::{OneOf, ServerCapabilities};
    use stoat::lsp::registry::ServerSelector;

    let mut h = TestHarness::with_size(80, 24);
    let primary = std::sync::Arc::new(stoat::host::FakeLsp::new());
    primary.set_capabilities(ServerCapabilities::default());
    let secondary = std::sync::Arc::new(stoat::host::FakeLsp::new());
    secondary.set_capabilities(ServerCapabilities {
        definition_provider: Some(OneOf::Left(true)),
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

    let root = seed(&mut h, &[("main.rs", "abc\ndef\nghi\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    secondary.set_definition(path.to_str().unwrap(), 0, 0, path.to_str().unwrap(), 2, 0);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoDefinition);
    h.settle();

    assert_eq!(
        h.primary_head_offset(),
        8,
        "the capable secondary served goto-definition"
    );
}

/// Install two definition-capable fakes routed primary-then-secondary for
/// `rust`, open a three-line buffer, and return the fakes and its path.
fn two_definition_servers(
    h: &mut TestHarness,
) -> (
    std::sync::Arc<stoat::host::FakeLsp>,
    std::sync::Arc<stoat::host::FakeLsp>,
    PathBuf,
) {
    use lsp_types::{OneOf, ServerCapabilities};
    use stoat::lsp::registry::ServerSelector;

    let caps = ServerCapabilities {
        definition_provider: Some(OneOf::Left(true)),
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

    let root = seed(h, &[("main.rs", "abc\ndef\nghi\n")]);
    let path = root.join("main.rs");
    open_buffer(h, path.clone());
    (primary, secondary, path)
}

#[test]
fn goto_definition_merges_distinct_locations_from_two_servers() {
    let mut h = TestHarness::with_size(80, 24);
    let (primary, secondary, path) = two_definition_servers(&mut h);
    let p = path.to_str().unwrap();
    primary.set_definition(p, 0, 0, p, 1, 0);
    secondary.set_definition(p, 0, 0, p, 2, 0);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoDefinition);
    h.settle();

    let picker = h.stoat.location_picker.as_ref().expect("picker open");
    let offsets: Vec<usize> = picker.entries().iter().map(|e| e.offset).collect();
    assert_eq!(offsets, vec![4, 8], "both servers' targets, primary first");
}

#[test]
fn goto_definition_dedups_a_shared_location() {
    let mut h = TestHarness::with_size(80, 24);
    let (primary, secondary, path) = two_definition_servers(&mut h);
    let p = path.to_str().unwrap();
    primary.set_definition(p, 0, 0, p, 2, 0);
    secondary.set_definition(p, 0, 0, p, 2, 0);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoDefinition);
    h.settle();

    assert!(
        h.stoat.location_picker.is_none(),
        "identical answers dedup to a single direct jump"
    );
    assert_eq!(h.primary_head_offset(), 8);
}

#[test]
fn goto_definition_survives_a_failing_server() {
    let mut h = TestHarness::with_size(80, 24);
    let (primary, secondary, path) = two_definition_servers(&mut h);
    let p = path.to_str().unwrap();
    primary.set_method_error("textDocument/definition", std::io::ErrorKind::Other);
    secondary.set_definition(p, 0, 0, p, 2, 0);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoDefinition);
    h.settle();

    assert!(h.stoat.location_picker.is_none());
    assert_eq!(
        h.primary_head_offset(),
        8,
        "the healthy server's answer lands despite the peer erroring"
    );
}

#[test]
fn workspace_symbol_submit_uses_the_host_stashed_at_open() {
    use lsp_types::{OneOf, ServerCapabilities, SymbolKind};
    use stoat::lsp::registry::ServerSelector;

    let mut h = TestHarness::with_size(80, 24);
    let capable = std::sync::Arc::new(stoat::host::FakeLsp::new());
    capable.set_capabilities(ServerCapabilities {
        workspace_symbol_provider: Some(OneOf::Left(true)),
        ..ServerCapabilities::default()
    });
    let other = std::sync::Arc::new(stoat::host::FakeLsp::new());
    other.set_capabilities(ServerCapabilities::default());
    h.stoat
        .lsp_registry
        .insert("capable".into(), capable.clone());
    h.stoat.lsp_registry.insert("other".into(), other.clone());
    h.stoat.lsp_registry.set_selectors(
        "rust".into(),
        vec![
            ServerSelector::all("capable".into()),
            ServerSelector::all("other".into()),
        ],
    );

    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    let main = root.join("main.rs");
    open_buffer(&mut h, main.clone());
    capable.add_workspace_symbol(
        "f",
        "foo",
        SymbolKind::FUNCTION,
        main.to_str().unwrap(),
        0,
        3,
    );

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenWorkspaceSymbolPicker);
    h.settle();

    // The capable server drops workspace symbols mid-query, so re-resolving
    // by capability would find no capable server. The query-change re-issue
    // must still target the server stashed at open, resolved by name.
    capable.set_capabilities(ServerCapabilities::default());
    h.type_keys("f");
    h.settle();

    let finder = h
        .stoat
        .symbol_finder
        .as_ref()
        .expect("finder filled from the stashed server");
    let titles: Vec<&str> = finder.entries.iter().map(|e| e.title.as_str()).collect();
    assert_eq!(titles, vec!["foo"]);
}

#[test]
fn drive_background_applies_pushed_diagnostics() {
    use stoat::host::lsp::LspNotification;
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("main.rs", "abc\ndef\n")]);
    let path = root.join("main.rs");
    let uri = stoat::lsp::util::path_to_uri(&path).expect("file uri");
    h.fake_lsp()
        .push_notification(LspNotification::Diagnostics {
            uri,
            diagnostics: vec![diag(0, 0, "boom")],
            version: None,
        });

    // No input event and no settle(): the background pass alone (the
    // redraw-wake path) must drain the pushed notification and apply it.
    h.stoat.drive_background();

    assert_eq!(h.stoat.diagnostics.get(&path), &[diag(0, 0, "boom")]);
}

#[test]
fn goto_next_diagnostic_jumps_forward() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "abc\ndef\nghi\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path.clone());
    h.seed_diagnostics(path, vec![diag(1, 0, "first"), diag(2, 0, "second")]);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoNextDiagnostic);
    assert_eq!(h.primary_head_offset(), 4);
}

/// The ends of the list are taken whatever the cursor is near, so a cursor
/// already past the first still reaches back to it.
#[test]
fn goto_first_diagnostic_reaches_back_past_the_cursor() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "abc\ndef\nghi\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path.clone());
    h.seed_diagnostics(path, vec![diag(1, 0, "first"), diag(2, 0, "second")]);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoLastDiagnostic);
    assert_eq!(h.primary_head_offset(), 8, "test setup: on the last");

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoFirstDiagnostic);
    assert_eq!(h.primary_head_offset(), 4);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpBackward);
    assert_eq!(
        h.primary_head_offset(),
        8,
        "the origin went on the jumplist before the landing",
    );
}

/// A buffer with nothing to go to moves nothing, and leaves the jumplist
/// alone rather than recording a jump that went nowhere.
#[test]
fn goto_first_diagnostic_with_none_pushes_no_jump() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "abc\ndef\nghi\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path.clone());
    // A known entry to land on. A push by the no-op takes its place as what
    // the jump back reaches.
    h.type_keys("l");
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SaveSelection);
    h.type_keys("l l");
    assert_eq!(
        h.primary_head_offset(),
        3,
        "test setup: away from the entry"
    );

    assert_eq!(
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoFirstDiagnostic),
        stoat::app::UpdateEffect::None,
    );
    assert_eq!(h.primary_head_offset(), 3, "the cursor stayed put");

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpBackward);
    assert_eq!(
        h.primary_head_offset(),
        1,
        "the jump back reaches the earlier entry, so the no-op pushed none",
    );
}

#[test]
fn goto_next_diagnostic_steps_through_each() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "abc\ndef\nghi\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path.clone());
    h.seed_diagnostics(path, vec![diag(1, 0, "first"), diag(2, 0, "second")]);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoNextDiagnostic);
    assert_eq!(h.primary_head_offset(), 4);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoNextDiagnostic);
    assert_eq!(h.primary_head_offset(), 8);
}

#[test]
fn goto_diagnostic_converts_each_servers_position_with_its_encoding() {
    use stoat::host::OffsetEncoding;
    let mut h = TestHarness::with_size(80, 24);
    let ra = std::sync::Arc::new(stoat::host::FakeLsp::new());
    ra.set_offset_encoding(OffsetEncoding::Utf8);
    let clippy = std::sync::Arc::new(stoat::host::FakeLsp::new());
    clippy.set_offset_encoding(OffsetEncoding::Utf16);
    h.stoat.lsp_registry.insert("ra".into(), ra);
    h.stoat.lsp_registry.insert("clippy".into(), clippy);

    // Line 0 "éx" and line 1 "éy": é is two UTF-8 bytes but one UTF-16 unit,
    // so x sits at byte 2 and y at byte 6.
    let root = seed(&mut h, &[("a.rs", "\u{e9}x\n\u{e9}y\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path.clone());

    // ra (utf-8) names x at char 2; clippy (utf-16) names y at char 1.
    h.stoat.diagnostics.replace_from_server(
        path.clone(),
        "ra".into(),
        vec![diag(0, 2, "ra")],
        stoat::lsp::util::publish_spans(
            &path,
            &[diag(0, 2, "ra")],
            OffsetEncoding::Utf8,
            &h.stoat.active_workspace().buffers,
        ),
    );
    let path2 = path.clone();
    h.stoat.diagnostics.replace_from_server(
        path,
        "clippy".into(),
        vec![diag(1, 1, "clippy")],
        stoat::lsp::util::publish_spans(
            &path2,
            &[diag(1, 1, "clippy")],
            OffsetEncoding::Utf16,
            &h.stoat.active_workspace().buffers,
        ),
    );

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoNextDiagnostic);
    assert_eq!(h.primary_head_offset(), 2, "ra's utf-8 column lands on x");
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoNextDiagnostic);
    assert_eq!(
        h.primary_head_offset(),
        6,
        "clippy's utf-16 column lands on y"
    );
}

#[test]
fn goto_next_diagnostic_no_op_after_last() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "abc\ndef\nghi\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path.clone());
    h.seed_diagnostics(path, vec![diag(0, 0, "only")]);
    stoat::cursor_motion::jump_to_offset(&mut h.stoat, 11);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoNextDiagnostic);
    assert_eq!(h.primary_head_offset(), 11);
}

#[test]
fn goto_prev_diagnostic_jumps_backward() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "abc\ndef\nghi\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path.clone());
    h.seed_diagnostics(path, vec![diag(0, 0, "first"), diag(2, 0, "third")]);
    stoat::cursor_motion::jump_to_offset(&mut h.stoat, 11);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoPrevDiagnostic);
    assert_eq!(h.primary_head_offset(), 8);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoPrevDiagnostic);
    assert_eq!(h.primary_head_offset(), 0);
}

#[test]
fn goto_prev_diagnostic_no_op_before_first() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "abc\ndef\nghi\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path.clone());
    h.seed_diagnostics(path, vec![diag(2, 0, "only")]);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoPrevDiagnostic);
    assert_eq!(h.primary_head_offset(), 0);
}

#[test]
fn diagnostics_picker_enter_jumps_focused_cursor() {
    use crossterm::event::{Event, KeyCode};
    use stoat::test_harness::keys;
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "abc\ndef\nghi\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path.clone());
    h.seed_diagnostics(path, vec![diag(1, 0, "first"), diag(2, 0, "second")]);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenDiagnosticsPicker);
    assert!(h.stoat.diagnostics_picker.is_some());

    h.stoat.update(Event::Key(keys::key(KeyCode::Down)));
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    assert!(h.stoat.diagnostics_picker.is_none());
    assert_eq!(h.primary_head_offset(), 8);
}

#[test]
fn diagnostics_picker_esc_closes_without_jumping() {
    use crossterm::event::{Event, KeyCode};
    use stoat::test_harness::keys;
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "abc\ndef\nghi\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path.clone());
    h.seed_diagnostics(path, vec![diag(1, 0, "first")]);
    let before = h.primary_head_offset();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenDiagnosticsPicker);
    h.stoat.update(Event::Key(keys::key(KeyCode::Esc)));
    assert!(h.stoat.diagnostics_picker.is_none());
    assert_eq!(h.primary_head_offset(), before);
}

#[test]
fn a_diagnostics_select_takes_the_row_its_query_names() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "abc\ndef\nghi\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path.clone());
    h.seed_diagnostics(path, vec![diag(1, 0, "first"), diag(2, 0, "second")]);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenDiagnosticsPicker);

    type_and_enter_in_one_burst(&mut h, "second");
    assert_eq!(
        h.primary_head_offset(),
        8,
        "the jump lands on the one diagnostic the query matches"
    );
}

#[test]
fn goto_diagnostic_no_op_with_empty_diagnostics() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "abc\n")]);
    open_buffer(&mut h, root.join("a.rs"));
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoNextDiagnostic);
    assert_eq!(h.primary_head_offset(), 0);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoPrevDiagnostic);
    assert_eq!(h.primary_head_offset(), 0);
}

#[test]
fn space_l_w_jumps_to_next_diagnostic() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "abc\ndef\nghi\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path.clone());
    h.seed_diagnostics(path, vec![diag(1, 0, "first"), diag(2, 0, "second")]);
    h.type_keys("space l w");
    assert_eq!(h.primary_head_offset(), 4);
    assert_eq!(h.stoat.focused_mode(), "normal");
}

/// The diagnostic hops `mode` binds in the live state, by action name.
fn diagnostic_hops(h: &TestHarness, mode: &str) -> Vec<String> {
    h.stoat
        .active_keys_for_mode(mode)
        .into_iter()
        .flat_map(|(_, actions)| actions)
        .filter(|action| {
            matches!(
                action.name.as_str(),
                "GotoNextDiagnostic"
                    | "GotoPrevDiagnostic"
                    | "GotoFirstDiagnostic"
                    | "GotoLastDiagnostic"
            )
        })
        .map(|action| action.name.clone())
        .collect()
}

/// The steps walk the focused buffer's own diagnostics, so without one they
/// stay unbound and a press leaves the chord open.
#[test]
fn space_l_w_is_unbound_without_a_diagnostic() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "abc\n")]);
    open_buffer(&mut h, root.join("a.rs"));
    h.type_keys("space l w");
    assert_eq!(
        (
            diagnostic_hops(&h, "space_lsp"),
            h.primary_head_offset(),
            h.stoat.focused_mode()
        ),
        (Vec::new(), 0, "space_lsp"),
        "no step binds, so w moves nothing and leaves the chord open"
    );
}

/// Each bracket mode binds its two hops only once the focused buffer holds a
/// diagnostic for them to reach.
#[test]
fn bracket_modes_bind_the_diagnostic_hops_only_with_a_diagnostic() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "abc\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path.clone());
    let hops = |h: &TestHarness| {
        [
            "bracket_next",
            "bracket_prev",
            "select_bracket_next",
            "select_bracket_prev",
        ]
        .map(|mode| diagnostic_hops(h, mode))
    };
    let clean = hops(&h);

    h.seed_diagnostics(path, vec![diag(0, 0, "first")]);
    assert_eq!(
        [clean, hops(&h)],
        [
            [vec![], vec![], vec![], vec![]],
            [
                vec!["GotoLastDiagnostic", "GotoNextDiagnostic"],
                vec!["GotoFirstDiagnostic", "GotoPrevDiagnostic"],
                vec!["GotoLastDiagnostic", "GotoNextDiagnostic"],
                vec!["GotoFirstDiagnostic", "GotoPrevDiagnostic"],
            ],
        ],
    );
}

/// A diagnostic several columns wide, since the shared one-column helper
/// leaves a span a bare block cursor reads the same as.
fn wide_diag(line: u32, col: u32, width: u32) -> lsp_types::Diagnostic {
    lsp_types::Diagnostic {
        range: lsp_types::Range::new(
            lsp_types::Position::new(line, col),
            lsp_types::Position::new(line, col + width),
        ),
        severity: Some(lsp_types::DiagnosticSeverity::ERROR),
        ..Default::default()
    }
}

/// Stepping to a diagnostic selects its whole span rather than landing a
/// bare cursor where it opens.
#[test]
fn goto_next_diagnostic_selects_the_span() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "abcdef\nghijkl\nmnopqr\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path.clone());
    h.seed_diagnostics(path, vec![wide_diag(1, 1, 3), wide_diag(2, 2, 3)]);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoNextDiagnostic);
    assert_eq!(
        h.selection_spans(),
        vec![(8, 11, false)],
        "the first diagnostic's span, forward",
    );
}

/// Stepping back leaves the span reversed, which puts the cursor on its
/// start so a repeat carries on the way it went.
#[test]
fn goto_prev_diagnostic_selects_reversed() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "abcdef\nghijkl\nmnopqr\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path.clone());
    h.seed_diagnostics(path, vec![wide_diag(1, 1, 3), wide_diag(2, 2, 3)]);
    stoat::cursor_motion::jump_to_offset(&mut h.stoat, 20);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoPrevDiagnostic);
    assert_eq!(h.selection_spans(), vec![(16, 19, true)]);
}

/// The motion records where it left, so a jump back returns to the reading
/// position rather than to the diagnostic.
#[test]
fn goto_next_diagnostic_pushes_a_jump() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "abcdef\nghijkl\nmnopqr\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path.clone());
    h.seed_diagnostics(path, vec![wide_diag(1, 1, 3)]);
    stoat::cursor_motion::jump_to_offset(&mut h.stoat, 2);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoNextDiagnostic);
    assert_eq!(h.primary_head_offset(), 10, "the span's last cell");

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpBackward);
    assert_eq!(h.primary_head_offset(), 2);
}

/// Alt-. after a diagnostic jump repeats the jump, not the find before it.
#[test]
fn repeat_last_motion_replays_a_diagnostic_jump() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "abc\ndef\nghi\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path.clone());
    h.seed_diagnostics(path, vec![diag(1, 0, "first"), diag(2, 0, "second")]);

    h.type_keys("f b");
    assert_eq!(h.primary_head_offset(), 1, "the find lands first");
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoNextDiagnostic);
    assert_eq!(h.primary_head_offset(), 4);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::RepeatLastMotion);
    assert_eq!(
        h.primary_head_offset(),
        8,
        "the second diagnostic, where replaying the find would hold",
    );
}

#[test]
fn space_l_shift_w_jumps_to_prev_diagnostic() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "abc\ndef\nghi\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path.clone());
    h.seed_diagnostics(path, vec![diag(0, 0, "first"), diag(2, 0, "third")]);
    stoat::cursor_motion::jump_to_offset(&mut h.stoat, 11);
    h.type_keys("space l shift-w");
    assert_eq!(h.primary_head_offset(), 8);
    assert_eq!(h.stoat.focused_mode(), "normal");
}

fn enable_goto_definition(h: &TestHarness) {
    use lsp_types::{OneOf, ServerCapabilities};
    h.fake_lsp().set_capabilities(ServerCapabilities {
        definition_provider: Some(OneOf::Left(true)),
        ..Default::default()
    });
}

fn enable_goto_references(h: &TestHarness) {
    use lsp_types::{OneOf, ServerCapabilities};
    h.fake_lsp().set_capabilities(ServerCapabilities {
        references_provider: Some(OneOf::Left(true)),
        ..Default::default()
    });
}

fn focused_buffer_path(h: &TestHarness) -> PathBuf {
    let ws = h.stoat.active_workspace();
    let pane = ws.panes.pane(ws.panes.focus());
    let stoat::pane::View::Editor(eid) = pane.view else {
        panic!("focused pane is not an editor");
    };
    let buffer_id = ws.editors.get(eid).expect("editor").buffer_id;
    ws.buffers
        .path_for(buffer_id)
        .expect("focused buffer has path")
        .to_path_buf()
}

/// Type `text` and press Enter as one burst of input, which the run loop
/// handles before the frame that refilters an open picker.
fn type_and_enter_in_one_burst(h: &mut TestHarness, text: &str) {
    use crossterm::event::{Event, KeyCode};
    use stoat::test_harness::keys;
    for code in text.chars().map(KeyCode::Char).chain([KeyCode::Enter]) {
        h.stoat.update(Event::Key(keys::key(code)));
    }
}

/// A request from the changes view names the focused excerpt's file and its
/// cursor, so hover, goto, and the rest ask about the real file.
#[test]
fn a_request_from_a_changes_view_names_the_excerpts_file_and_cursor() {
    let mut h = TestHarness::with_size(100, 24);
    h.stage_review_scenario("/repo", &[("main.rs", "abc\ndef\n", "abc\nDEF\n")]);
    h.cover_with_diff_changes(false);
    h.settle();
    if let Some(editor) = stoat::app::focused_editor_mut(&mut h.stoat) {
        stoat::diff_changes::place_cursor(editor, Point::new(1, 2));
    }

    let site = stoat::action_handlers::lsp::lsp_request_site(&mut h.stoat).expect("a request site");
    assert_eq!(
        (site.path, site.rope.offset_to_point(site.offset)),
        (PathBuf::from("/repo/main.rs"), Point::new(1, 2)),
    );
}

/// The file the changes view covers in [`goto_from_a_changes_view`], outside
/// the repository, so the stack lists no excerpt for it.
const COVERED: &str = "/notes.txt";

/// A nine-line file and the same file changed on its first line, so its
/// excerpt shows row 0 and a fold row hides the rows below the change's
/// context.
const FOLDED: (&str, &str) = (
    "1\n2\n3\n4\n5\n6\n7\n8\n9\n",
    "ONE\n2\n3\n4\n5\n6\n7\n8\n9\n",
);

/// Ask for a definition from a changes view over [`COVERED`]'s editor and
/// `files`, answered by `target`'s path and row from the focused excerpt's
/// first row, and settle the answer.
fn goto_from_a_changes_view(
    files: &[(&str, &str, &str)],
    source: &str,
    target: (&str, u32),
) -> TestHarness {
    let mut h = TestHarness::with_size(100, 24);
    enable_goto_definition(&h);
    h.stage_review_scenario("/repo", files);
    h.fake_fs().insert_file(Path::new(COVERED), b"notes\n");
    h.open_file(Path::new(COVERED));
    h.cover_with_diff_changes(false);
    h.settle();
    h.fake_lsp()
        .set_definition(source, 0, 0, target.0, target.1, 0);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoDefinition);
    h.settle();
    h
}

/// The view, the file and cursor of the focused editor, an excerpt's own in a
/// changes view, and the changes views left, after a jump.
fn landed(h: &mut TestHarness) -> (Option<&'static str>, PathBuf, Point, usize) {
    let (_, buffer_id) = h.stoat.focused_editor_ids().expect("a focused editor");
    let path = h.stoat.active_workspace().buffers.path_for(buffer_id);
    let path = path.expect("a file").to_path_buf();
    (
        h.stoat.current_view(),
        path,
        stoat::test_harness::editor::focused_cursor_point(&mut h.stoat),
        h.stoat.active_workspace().diff_changes_views.len(),
    )
}

/// A definition in another file, on a row the stack shows, lands on that row
/// of the stack, and the changes view stays.
#[test]
fn a_definition_on_a_row_the_stack_shows_keeps_the_changes_view() {
    let mut h = goto_from_a_changes_view(
        &[
            ("lib.rs", "x\ny\n", "x\nY\n"),
            ("main.rs", "abc\ndef\n", "abc\nDEF\n"),
        ],
        "/repo/lib.rs",
        ("/repo/main.rs", 1),
    );
    assert_eq!(
        landed(&mut h),
        (
            Some("diff_changes"),
            PathBuf::from("/repo/main.rs"),
            Point::new(1, 0),
            1
        ),
    );
}

/// A definition in another file, on a row the stack does not show, takes the
/// changes view down and opens the file in its pane at the definition, over
/// the editor the changes view covered, which a switch back shows again.
#[test]
fn a_definition_from_a_changes_view_opens_its_file_over_the_view() {
    let mut h = goto_from_a_changes_view(
        &[
            ("lib.rs", "x\ny\n", "x\nY\n"),
            ("main.rs", FOLDED.0, FOLDED.1),
        ],
        "/repo/lib.rs",
        ("/repo/main.rs", 7),
    );
    let jumped = landed(&mut h);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoLastAccessed);
    assert_eq!(
        (jumped, focused_buffer_path(&h)),
        (
            (
                Some("file"),
                PathBuf::from("/repo/main.rs"),
                Point::new(7, 0),
                0
            ),
            PathBuf::from(COVERED),
        ),
    );
}

/// A definition in the excerpt's own file, on a row a fold hides, lands in a
/// file editor at the definition, and the file's buffer stays open though the
/// changes view opened it.
#[test]
fn a_definition_in_the_excerpts_own_file_lands_in_a_file_editor() {
    let mut h = goto_from_a_changes_view(
        &[("main.rs", FOLDED.0, FOLDED.1)],
        "/repo/main.rs",
        ("/repo/main.rs", 7),
    );
    let open = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(Path::new("/repo/main.rs"))
        .is_some();
    assert_eq!(
        (landed(&mut h), open),
        (
            (
                Some("file"),
                PathBuf::from("/repo/main.rs"),
                Point::new(7, 0),
                0
            ),
            true
        ),
    );
}

#[test]
fn goto_definition_jumps_within_same_file() {
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_definition(&h);
    let root = seed(&mut h, &[("main.rs", "abc\ndef\nghi\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_definition(path.to_str().unwrap(), 0, 0, path.to_str().unwrap(), 2, 0);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoDefinition);
    h.settle();
    assert!(
        h.stoat.location_picker.is_none(),
        "single target skips picker"
    );
    assert_eq!(h.primary_head_offset(), 8);
    assert_eq!(focused_buffer_path(&h), path);
}

#[test]
fn a_definition_on_a_hidden_line_lands_on_the_next_shown_range() {
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_definition(&h);
    let root = seed(&mut h, &[("main.rs", "abc\ndef\nghi\njkl\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.show_line_ranges(&[(0..1, None), (3..4, None)], None);

    let path = path.to_str().unwrap();
    h.fake_lsp().set_definition(path, 0, 0, path, 2, 0);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoDefinition);
    h.settle();
    assert_eq!(
        stoat::test_harness::editor::focused_cursor_point(&mut h.stoat),
        Point::new(3, 0)
    );
}

#[test]
fn goto_definition_over_a_link_lands_on_the_name() {
    use lsp_types::{Position, Range};

    let mut h = TestHarness::with_size(80, 24);
    enable_goto_definition(&h);
    let root = seed(&mut h, &[("main.rs", "foo();\n\n/// docs\nfn foo() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    let path = path.to_str().unwrap();
    h.fake_lsp().set_definition_link(
        path,
        0,
        0,
        path,
        Range::new(Position::new(2, 0), Position::new(3, 11)),
        Range::new(Position::new(3, 3), Position::new(3, 6)),
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoDefinition);
    h.settle();
    assert_eq!(
        h.primary_head_offset(),
        20,
        "the cursor lands on the name, below the docs"
    );
}

#[test]
fn goto_definition_centers_a_small_block() {
    use lsp_types::{Position, Range};

    let mut h = TestHarness::with_size(80, 21);
    enable_goto_definition(&h);
    let text: String = (0..200)
        .map(|row| match row {
            0 => "target();\n",
            100 | 101 => "/// docs\n",
            102 => "fn target() {\n",
            103 | 104 => "    body();\n",
            105 => "}\n",
            _ => "\n",
        })
        .collect();
    let root = seed(&mut h, &[("main.rs", text.as_str())]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    // The jump frames against the pane's measured viewport, which a render sets.
    h.snapshot();
    let path = path.to_str().unwrap();
    h.fake_lsp().set_definition_link(
        path,
        0,
        0,
        path,
        Range::new(Position::new(100, 0), Position::new(105, 1)),
        Range::new(Position::new(102, 3), Position::new(102, 9)),
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoDefinition);
    h.settle();

    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let viewport = editor.viewport_rows.expect("the render measured the pane");
    assert_eq!(
        (
            stoat::render::editor::editor_cursor_position(editor).map(|(line, _)| line - 1),
            103 - editor.scroll_row,
        ),
        (Some(102), viewport / 2),
        "the cursor lands on the name, and the block's middle row sits on the pane's middle row",
    );
}

/// The file opens in an editor with no measured rows, so the paint lands the
/// jump. The follow of the key that picks a target leaves the landing to it.
#[test]
fn a_jump_into_another_file_centers_in_the_rows_its_pane_paints() {
    use crossterm::event::{Event, KeyCode};
    use lsp_types::{Position, Range};
    use stoat::test_harness::keys;

    let text: String = (0..200).map(|row| format!("line {row:03}\n")).collect();
    let middle_row = |height: u16, jump: &dyn Fn(&mut TestHarness, &Path)| {
        let mut h = TestHarness::with_size(80, height);
        enable_goto_definition(&h);
        let root = seed(&mut h, &[("main.rs", "target();\n"), ("lib.rs", &text)]);
        open_buffer(&mut h, root.join("main.rs"));
        h.snapshot();

        jump(&mut h, &root);
        h.snapshot();

        let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.scroll_row + editor.viewport_rows.expect("a painted view") / 2
    };

    let answer = |h: &mut TestHarness, root: &Path| {
        h.fake_lsp().set_definition_link(
            root.join("main.rs").to_str().unwrap(),
            0,
            0,
            root.join("lib.rs").to_str().unwrap(),
            Range::new(Position::new(100, 0), Position::new(105, 8)),
            Range::new(Position::new(102, 0), Position::new(102, 4)),
        );
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoDefinition);
        h.settle();
    };
    let pick = |block: Option<std::ops::Range<usize>>| {
        move |h: &mut TestHarness, root: &Path| {
            let entry = LocationEntry {
                path: root.join("lib.rs"),
                offset: 102 * "line 000\n".len(),
                line: 103,
                column: 1,
                text: "line 102".to_owned(),
                block: block.clone(),
            };
            let picker =
                stoat::action_handlers::lsp::open_location_picker(&mut h.stoat, vec![entry]);
            h.stoat.location_picker = Some(picker);
            h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
        }
    };

    let (picked_block, picked_line) = (pick(Some(900..953)), pick(None));
    assert_eq!(
        [10, 50].map(|height| {
            [
                middle_row(height, &answer),
                middle_row(height, &picked_block),
                middle_row(height, &picked_line),
            ]
        }),
        [[103, 103, 102]; 2],
        "the middle row of the block, and the line of a target with no block",
    );
}

/// The user goes on working until a slow server answers, so a popup can come up
/// before the jump lands.
#[test]
fn a_jump_that_lands_later_closes_the_popups_it_covers() {
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_definition(&h);
    let files = [("main.rs", "target();\n"), ("lib.rs", "fn target() {}\n")];
    let root = seed(&mut h, &files);
    let (from, to) = (root.join("main.rs"), root.join("lib.rs"));
    let (from_file, to_file) = (from.to_str().unwrap(), to.to_str().unwrap());
    h.fake_lsp().set_definition(from_file, 0, 0, to_file, 0, 3);
    open_buffer(&mut h, from);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoDefinition);
    raise_popups(&mut h, false);
    h.run_until_parked();
    h.stoat.drive_background();

    assert_eq!(popups(&h), [false; 5]);
}

fn enable_goto_declaration(h: &TestHarness) {
    use lsp_types::{DeclarationCapability, ServerCapabilities};
    h.fake_lsp().set_capabilities(ServerCapabilities {
        declaration_provider: Some(DeclarationCapability::Simple(true)),
        ..Default::default()
    });
}

#[test]
fn goto_declaration_jumps_within_same_file() {
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_declaration(&h);
    let root = seed(&mut h, &[("main.rs", "abc\ndef\nghi\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_declaration(path.to_str().unwrap(), 0, 0, path.to_str().unwrap(), 2, 0);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoDeclaration);
    h.settle();
    assert_eq!(h.primary_head_offset(), 8);
    assert_eq!(focused_buffer_path(&h), path);
}

#[test]
fn goto_declaration_unsupported_capability_is_noop() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_declaration(path.to_str().unwrap(), 0, 0, path.to_str().unwrap(), 0, 2);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoDeclaration);
    h.settle();
    assert_eq!(h.primary_head_offset(), 0);
    assert!(h.stoat.pending_lsp_jump.label().is_none());
}

#[test]
fn space_l_shift_j_jumps_to_declaration() {
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_declaration(&h);
    let root = seed(&mut h, &[("main.rs", "abc\ndef\nghi\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_declaration(path.to_str().unwrap(), 0, 0, path.to_str().unwrap(), 2, 0);
    h.type_keys("space l J");
    h.settle();
    assert_eq!(h.primary_head_offset(), 8);
    assert_eq!(h.stoat.focused_mode(), "normal");
}

#[test]
fn goto_definition_multiple_targets_opens_picker() {
    use crossterm::event::{Event, KeyCode};
    use stoat::test_harness::keys;
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_definition(&h);
    let root = seed(
        &mut h,
        &[
            ("main.rs", "abc\n"),
            ("lib.rs", "fn one() {}\nfn two() {}\nfn three() {}\n"),
        ],
    );
    let main_path = root.join("main.rs");
    let lib_path = root.join("lib.rs");
    open_buffer(&mut h, main_path.clone());
    let lib = lib_path.to_str().unwrap();
    h.fake_lsp().set_definitions(
        main_path.to_str().unwrap(),
        0,
        0,
        &[(lib, 0, 3), (lib, 1, 3), (lib, 2, 3)],
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoDefinition);
    h.settle();

    let picker = h.stoat.location_picker.as_ref().expect("picker open");
    assert_eq!(picker.entries().len(), 3);
    assert_eq!(
        focused_buffer_path(&h),
        main_path,
        "picker does not jump yet"
    );

    h.stoat.update(Event::Key(keys::key(KeyCode::Down)));
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    h.settle();

    assert!(h.stoat.location_picker.is_none());
    assert_eq!(focused_buffer_path(&h), lib_path);
    assert_eq!(h.primary_head_offset(), 15);
}

/// The goto leader keys share one jump path, and the fake server seeds several
/// targets for a definition only, so `space l j` stands in for `space l k`.
#[test]
fn escaping_the_goto_picker_returns_to_normal_mode() {
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_definition(&h);
    let root = seed(
        &mut h,
        &[
            ("main.rs", "abc\n"),
            ("lib.rs", "fn one() {}\nfn two() {}\nfn three() {}\n"),
        ],
    );
    let (main_path, lib_path) = (root.join("main.rs"), root.join("lib.rs"));
    open_buffer(&mut h, main_path.clone());
    let lib = lib_path.to_str().unwrap();
    h.fake_lsp().set_definitions(
        main_path.to_str().unwrap(),
        0,
        0,
        &[(lib, 0, 3), (lib, 1, 3), (lib, 2, 3)],
    );
    h.type_keys("space l j");
    h.settle();
    assert!(
        h.stoat.location_picker.is_some(),
        "three targets open the picker"
    );

    h.type_keys("escape");

    assert_eq!(
        (h.stoat.location_picker.is_none(), h.stoat.focused_mode()),
        (true, "normal"),
        "Escape closes the picker and leaves the editor in normal mode",
    );
}

#[test]
fn a_location_select_takes_the_row_its_query_names() {
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_definition(&h);
    let root = seed(
        &mut h,
        &[
            ("main.rs", "abc\n"),
            ("lib.rs", "fn one() {}\nfn two() {}\nfn three() {}\n"),
        ],
    );
    let (main_path, lib_path) = (root.join("main.rs"), root.join("lib.rs"));
    open_buffer(&mut h, main_path.clone());
    let lib = lib_path.to_str().unwrap();
    h.fake_lsp().set_definitions(
        main_path.to_str().unwrap(),
        0,
        0,
        &[(lib, 0, 3), (lib, 1, 3), (lib, 2, 3)],
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoDefinition);
    h.settle();

    type_and_enter_in_one_burst(&mut h, "three");
    h.settle();
    assert_eq!(
        (focused_buffer_path(&h), h.primary_head_offset()),
        (lib_path, 27),
        "the jump lands on the one target the query matches"
    );
}

#[test]
fn goto_definition_opens_target_file() {
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_definition(&h);
    let root = seed(
        &mut h,
        &[
            ("main.rs", "abc\n"),
            ("lib.rs", "fn one() {}\nfn two() {}\n"),
        ],
    );
    let main_path = root.join("main.rs");
    let lib_path = root.join("lib.rs");
    open_buffer(&mut h, main_path.clone());
    h.fake_lsp().set_definition(
        main_path.to_str().unwrap(),
        0,
        0,
        lib_path.to_str().unwrap(),
        1,
        3,
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoDefinition);
    h.settle();
    assert_eq!(focused_buffer_path(&h), lib_path);
    assert_eq!(h.primary_head_offset(), 15);
}

/// The buffer holds LF text, so a target in a CRLF file lands where the
/// server's line and column point in that text, not one byte further per line.
#[test]
fn goto_definition_into_a_crlf_file_lands_on_the_target() {
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_definition(&h);
    let root = seed(
        &mut h,
        &[
            ("main.rs", "abc\n"),
            ("lib.rs", "fn one() {}\r\nfn two() {}\r\n"),
        ],
    );

    assert_eq!(
        goto_definition_in(&mut h, &root, "lib.rs", 1, 3),
        (root.join("lib.rs"), 15)
    );
}

/// The server measured against the open buffer, unsaved edits included, so
/// the target resolves against that text rather than the file on disk.
#[test]
fn goto_definition_into_an_edited_buffer_lands_on_the_target() {
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_definition(&h);
    let root = seed(
        &mut h,
        &[
            ("main.rs", "abc\n"),
            ("lib.rs", "fn one() {}\nfn two() {}\n"),
        ],
    );
    open_buffer(&mut h, root.join("lib.rs"));
    h.edit_focused(0..0, "// x\n");

    assert_eq!(
        goto_definition_in(&mut h, &root, "lib.rs", 2, 3),
        (root.join("lib.rs"), 20)
    );
}

/// An open reads a file over 1 MiB in the background. The jump reads the file
/// before it moves the cursor, so the cursor does not move in the buffer that
/// still has focus while the read runs.
#[test]
fn goto_definition_into_a_large_file_lands_on_the_target() {
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_definition(&h);
    let big = format!("fn one() {{}}\n{}", "\n".repeat(1 << 20));
    let root = seed(&mut h, &[("main.rs", "abc\n"), ("big.rs", big.as_str())]);

    assert_eq!(
        goto_definition_in(&mut h, &root, "big.rs", 0, 3),
        (root.join("big.rs"), 3)
    );
}

/// A picked workspace symbol lands in a file over 1 MiB the way a goto does.
#[test]
fn a_workspace_symbol_in_a_large_file_lands_on_the_target() {
    use lsp_types::Position;
    use stoat::host::OffsetEncoding;
    let mut h = TestHarness::with_size(80, 24);
    let big = format!("fn one() {{}}\n{}", "\n".repeat(1 << 20));
    let root = seed(&mut h, &[("main.rs", "abc\n"), ("big.rs", big.as_str())]);
    open_buffer(&mut h, root.join("main.rs"));

    stoat::symbol_finder::open_workspace_symbol_target(
        &mut h.stoat,
        &root.join("big.rs"),
        Position::new(0, 3),
        OffsetEncoding::Utf16,
    );
    h.settle();

    assert_eq!(
        (focused_buffer_path(&h), h.primary_head_offset()),
        (root.join("big.rs"), 3)
    );
}

/// Go from the start of `main.rs` to the definition the fake server places at
/// `line` and `column` of `target`, and answer the focused path and the cursor
/// offset where the jump lands.
fn goto_definition_in(
    h: &mut TestHarness,
    root: &Path,
    target: &str,
    line: u32,
    column: u32,
) -> (PathBuf, usize) {
    let main_path = root.join("main.rs");
    open_buffer(h, main_path.clone());
    h.fake_lsp().set_definition(
        main_path.to_str().expect("utf8 path"),
        0,
        0,
        root.join(target).to_str().expect("utf8 path"),
        line,
        column,
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoDefinition);
    h.settle();
    (focused_buffer_path(h), h.primary_head_offset())
}

#[test]
fn goto_definition_no_result_is_noop() {
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_definition(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoDefinition);
    h.settle();
    assert_eq!(h.primary_head_offset(), 0);
    assert_eq!(focused_buffer_path(&h), path);
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("lsp: no definition found"),
    );
}

#[test]
fn in_flight_code_action_shows_a_status_segment() {
    let mut h = TestHarness::with_size(80, 24);
    enable_code_action(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    open_buffer(&mut h, root.join("main.rs"));

    // Hold the response open so the request stays in flight through render.
    h.fake_lsp()
        .set_request_delay("textDocument/codeAction", Duration::from_secs(60));
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CodeAction);
    h.settle();
    assert!(
        h.stoat.pending_code_action_request.is_pending(),
        "the delayed code-action request stays in flight",
    );

    let buf = h.render_composited();
    let shown = (0..buf.area.height).any(|y| {
        let row: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
        row.replace('─', " ").contains("lsp: code actions...")
    });
    assert!(
        shown,
        "the status bar shows the in-flight code-action segment"
    );
}

#[test]
fn code_action_no_result_reports_none_available() {
    let mut h = TestHarness::with_size(80, 24);
    enable_code_action(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    open_buffer(&mut h, root.join("main.rs"));

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CodeAction);
    h.settle();

    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("lsp: no code actions available"),
    );
}

#[test]
fn goto_definition_unsupported_capability_is_noop() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_definition(path.to_str().unwrap(), 0, 0, path.to_str().unwrap(), 0, 2);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoDefinition);
    h.settle();
    assert_eq!(h.primary_head_offset(), 0);
    assert!(h.stoat.pending_lsp_jump.label().is_none());
}

#[test]
fn goto_references_multiple_opens_picker() {
    use crossterm::event::{Event, KeyCode};
    use stoat::test_harness::keys;
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_references(&h);
    let root = seed(&mut h, &[("main.rs", "abc\ndef\nghi\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    let p = path.to_str().unwrap();
    h.fake_lsp()
        .set_references(p, 0, 0, &[(p, 0, 0), (p, 1, 0), (p, 2, 0)]);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoReferences);
    h.settle();

    let picker = h.stoat.location_picker.as_ref().expect("picker open");
    assert_eq!(picker.entries().len(), 3);

    h.stoat.update(Event::Key(keys::key(KeyCode::Down)));
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    h.settle();

    assert!(h.stoat.location_picker.is_none());
    assert_eq!(h.primary_head_offset(), 4);
}

/// The test counts reads before the pumps run, because the picker's preview
/// reads a closed file of its own.
#[test]
fn references_from_two_servers_read_a_closed_file_once_on_the_pool() {
    use lsp_types::{OneOf, ServerCapabilities};
    use stoat::host::FakeFsOp;

    let mut h = TestHarness::with_size(80, 24);
    let (primary, secondary) = install_two_servers(
        &mut h,
        ServerCapabilities {
            references_provider: Some(OneOf::Left(true)),
            ..ServerCapabilities::default()
        },
    );
    let root = seed(
        &mut h,
        &[
            ("main.rs", "abc\ndef\nghi\n"),
            ("lib.rs", "fn one() {}\nfn two() {}\nfn three() {}\n"),
        ],
    );
    let (main_path, lib_path) = (root.join("main.rs"), root.join("lib.rs"));
    open_buffer(&mut h, main_path.clone());
    let (main, lib) = (main_path.to_str().unwrap(), lib_path.to_str().unwrap());
    primary.set_references(
        main,
        0,
        0,
        &[(lib, 1, 3), (main, 2, 0), (lib, 0, 3), (lib, 2, 3)],
    );
    secondary.set_references(
        main,
        0,
        0,
        &[(lib, 2, 3), (main, 1, 0), (lib, 0, 3), (lib, 1, 0)],
    );

    let lib_reads = |h: &TestHarness| {
        h.fake_fs()
            .ops()
            .iter()
            .filter(|op| matches!(op, FakeFsOp::Read { path } if *path == lib_path))
            .count()
    };
    let (reads, hops) = (lib_reads(&h), h.blocking_calls());
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoReferences);
    h.run_until_parked();
    assert_eq!(
        lib_reads(&h) - reads,
        1,
        "one read of lib.rs for six locations"
    );
    assert_eq!(h.blocking_calls() - hops, 1, "the resolve ran on the pool");

    h.settle();
    let picker = h.stoat.location_picker.as_ref().expect("picker open");
    let targets: Vec<(&Path, usize)> = picker
        .entries()
        .iter()
        .map(|entry| (entry.path.as_path(), entry.offset))
        .collect();
    assert_eq!(
        targets,
        [
            (lib_path.as_path(), 15),
            (main_path.as_path(), 8),
            (lib_path.as_path(), 3),
            (lib_path.as_path(), 27),
            (main_path.as_path(), 4),
            (lib_path.as_path(), 12),
        ],
        "the primary's targets in its order, then the secondary's unseen ones"
    );
}

#[test]
fn goto_references_unsupported_uses_code_graph() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("main.rs", "abc\ndef\nghi\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    let p = path.to_str().unwrap();
    h.fake_lsp()
        .set_references(p, 0, 0, &[(p, 0, 0), (p, 1, 0), (p, 2, 0)]);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoReferences);
    h.settle();

    assert!(h.stoat.location_picker.is_none(), "LSP path is gated off");
    assert!(h.stoat.pending_lsp_jump.label().is_none());
    assert_eq!(
        h.primary_head_offset(),
        0,
        "code-graph fallback no-ops on empty graph"
    );
}

#[test]
fn space_l_j_jumps_to_definition() {
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_definition(&h);
    let root = seed(&mut h, &[("main.rs", "abc\ndef\nghi\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_definition(path.to_str().unwrap(), 0, 0, path.to_str().unwrap(), 2, 0);
    h.type_keys("space l j");
    h.settle();
    assert_eq!(h.primary_head_offset(), 8);
    assert_eq!(h.stoat.focused_mode(), "normal");
}

fn enable_goto_type_definition(h: &TestHarness) {
    use lsp_types::{ServerCapabilities, TypeDefinitionProviderCapability};
    h.fake_lsp().set_capabilities(ServerCapabilities {
        type_definition_provider: Some(TypeDefinitionProviderCapability::Simple(true)),
        ..Default::default()
    });
}

#[test]
fn goto_type_definition_jumps_within_same_file() {
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_type_definition(&h);
    let root = seed(&mut h, &[("main.rs", "abc\ndef\nghi\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_type_definition(path.to_str().unwrap(), 0, 0, path.to_str().unwrap(), 2, 0);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoTypeDefinition);
    h.settle();
    assert_eq!(h.primary_head_offset(), 8);
    assert_eq!(focused_buffer_path(&h), path);
}

#[test]
fn goto_type_definition_opens_target_file() {
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_type_definition(&h);
    let root = seed(
        &mut h,
        &[
            ("main.rs", "abc\n"),
            ("types.rs", "struct One;\nstruct Two;\n"),
        ],
    );
    let main_path = root.join("main.rs");
    let types_path = root.join("types.rs");
    open_buffer(&mut h, main_path.clone());
    h.fake_lsp().set_type_definition(
        main_path.to_str().unwrap(),
        0,
        0,
        types_path.to_str().unwrap(),
        1,
        7,
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoTypeDefinition);
    h.settle();
    assert_eq!(focused_buffer_path(&h), types_path);
    assert_eq!(h.primary_head_offset(), 19);
}

#[test]
fn goto_type_definition_no_result_is_noop() {
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_type_definition(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoTypeDefinition);
    h.settle();
    assert_eq!(h.primary_head_offset(), 0);
    assert_eq!(focused_buffer_path(&h), path);
}

#[test]
fn goto_type_definition_unsupported_capability_is_noop() {
    use lsp_types::{OneOf, ServerCapabilities};
    let mut h = TestHarness::with_size(80, 24);
    h.fake_lsp().set_capabilities(ServerCapabilities {
        definition_provider: Some(OneOf::Left(true)),
        ..Default::default()
    });
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_type_definition(path.to_str().unwrap(), 0, 0, path.to_str().unwrap(), 0, 2);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoTypeDefinition);
    h.settle();
    assert_eq!(h.primary_head_offset(), 0);
    assert!(h.stoat.pending_lsp_jump.label().is_none());
}

#[test]
fn space_l_k_jumps_to_type_definition() {
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_type_definition(&h);
    let root = seed(&mut h, &[("main.rs", "abc\ndef\nghi\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_type_definition(path.to_str().unwrap(), 0, 0, path.to_str().unwrap(), 2, 0);
    h.type_keys("space l k");
    h.settle();
    assert_eq!(h.primary_head_offset(), 8);
    assert_eq!(h.stoat.focused_mode(), "normal");
}

fn enable_goto_implementation(h: &TestHarness) {
    use lsp_types::{ImplementationProviderCapability, ServerCapabilities};
    h.fake_lsp().set_capabilities(ServerCapabilities {
        implementation_provider: Some(ImplementationProviderCapability::Simple(true)),
        ..Default::default()
    });
}

#[test]
fn goto_implementation_jumps_within_same_file() {
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_implementation(&h);
    let root = seed(&mut h, &[("main.rs", "abc\ndef\nghi\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_implementation(path.to_str().unwrap(), 0, 0, path.to_str().unwrap(), 2, 0);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoImplementation);
    h.settle();
    assert_eq!(h.primary_head_offset(), 8);
    assert_eq!(focused_buffer_path(&h), path);
}

#[test]
fn goto_implementation_opens_target_file() {
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_implementation(&h);
    let root = seed(
        &mut h,
        &[
            ("trait.rs", "trait X {}\n"),
            ("impl.rs", "impl X for One {}\nimpl X for Two {}\n"),
        ],
    );
    let trait_path = root.join("trait.rs");
    let impl_path = root.join("impl.rs");
    open_buffer(&mut h, trait_path.clone());
    h.fake_lsp().set_implementation(
        trait_path.to_str().unwrap(),
        0,
        0,
        impl_path.to_str().unwrap(),
        1,
        5,
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoImplementation);
    h.settle();
    assert_eq!(focused_buffer_path(&h), impl_path);
    assert_eq!(h.primary_head_offset(), 23);
}

#[test]
fn goto_implementation_no_result_is_noop() {
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_implementation(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoImplementation);
    h.settle();
    assert_eq!(h.primary_head_offset(), 0);
    assert_eq!(focused_buffer_path(&h), path);
}

#[test]
fn goto_implementation_unsupported_capability_is_noop() {
    use lsp_types::{OneOf, ServerCapabilities};
    let mut h = TestHarness::with_size(80, 24);
    h.fake_lsp().set_capabilities(ServerCapabilities {
        definition_provider: Some(OneOf::Left(true)),
        ..Default::default()
    });
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_implementation(path.to_str().unwrap(), 0, 0, path.to_str().unwrap(), 0, 2);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoImplementation);
    h.settle();
    assert_eq!(h.primary_head_offset(), 0);
    assert!(h.stoat.pending_lsp_jump.label().is_none());
}

#[test]
fn space_l_t_jumps_to_implementation() {
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_implementation(&h);
    let root = seed(&mut h, &[("main.rs", "abc\ndef\nghi\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_implementation(path.to_str().unwrap(), 0, 0, path.to_str().unwrap(), 2, 0);
    h.type_keys("space l t");
    h.settle();
    assert_eq!(h.primary_head_offset(), 8);
    assert_eq!(h.stoat.focused_mode(), "normal");
}

#[test]
fn g_s_jumps_to_implementation() {
    let mut h = TestHarness::with_size(80, 24);
    enable_goto_implementation(&h);
    let root = seed(&mut h, &[("main.rs", "abc\ndef\nghi\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_implementation(path.to_str().unwrap(), 0, 0, path.to_str().unwrap(), 2, 0);
    h.type_keys("g s");
    h.settle();
    assert_eq!(h.primary_head_offset(), 8);
    assert_eq!(h.stoat.focused_mode(), "normal");
}

#[test]
fn goto_definition_without_a_server_reports_no_server() {
    let mut h = TestHarness::with_size(80, 24);
    h.allow_host_swap();
    h.stoat
        .set_lsp_host(std::sync::Arc::new(stoat::host::NoopLsp));
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    open_buffer(&mut h, root.join("main.rs"));

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoDefinition);

    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("lsp: no language server running"),
    );
}

#[test]
fn unsupported_feature_with_two_servers_reports_does_not_support() {
    use lsp_types::ServerCapabilities;
    let mut h = TestHarness::with_size(80, 24);
    // Two servers run but neither advertises hover, so the sole-host probe is
    // a noop. The report must still name the missing capability rather than
    // claim the server is still starting.
    let _ = install_two_servers(&mut h, ServerCapabilities::default());
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    open_buffer(&mut h, root.join("main.rs"));

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Hover);

    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("lsp: server does not support hover"),
    );
}

fn enable_code_action(h: &TestHarness) {
    use lsp_types::{CodeActionProviderCapability, ServerCapabilities};
    h.fake_lsp().set_capabilities(ServerCapabilities {
        code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
        ..Default::default()
    });
}

#[allow(clippy::mutable_key_type)]
fn direct_action(
    title: &str,
    file: &str,
    line: u32,
    col: u32,
    text: &str,
) -> lsp_types::CodeActionOrCommand {
    use lsp_types::{
        CodeAction, CodeActionOrCommand, Position, Range, TextEdit, Uri, WorkspaceEdit,
    };
    use std::{collections::HashMap, str::FromStr};
    let uri = Uri::from_str(&format!("file://{file}")).expect("uri");
    let edit = TextEdit {
        range: Range::new(Position::new(line, col), Position::new(line, col)),
        new_text: text.to_string(),
    };
    let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
    changes.insert(uri, vec![edit]);
    let workspace_edit = WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    };
    CodeActionOrCommand::CodeAction(CodeAction {
        title: title.to_string(),
        kind: None,
        diagnostics: None,
        edit: Some(workspace_edit),
        command: None,
        is_preferred: None,
        disabled: None,
        data: None,
    })
}

fn unresolved_action(title: &str) -> lsp_types::CodeActionOrCommand {
    use lsp_types::{CodeAction, CodeActionOrCommand};
    CodeActionOrCommand::CodeAction(CodeAction {
        title: title.to_string(),
        kind: None,
        diagnostics: None,
        edit: None,
        command: None,
        is_preferred: None,
        disabled: None,
        data: Some(serde_json::Value::Null),
    })
}

fn command_only_action(title: &str) -> lsp_types::CodeActionOrCommand {
    use lsp_types::{CodeActionOrCommand, Command};
    CodeActionOrCommand::Command(Command {
        title: title.to_string(),
        command: "noop".to_string(),
        arguments: None,
    })
}

#[test]
fn code_action_unsupported_capability_is_noop() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_code_actions(
        path.to_str().unwrap(),
        vec![direct_action("X", path.to_str().unwrap(), 0, 0, "X")],
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CodeAction);
    h.settle();
    assert!(h.stoat.pending_code_action_picker.is_none());
    assert!(!h.stoat.pending_code_action_request.is_pending());
}

#[test]
fn code_action_no_response_clears_picker() {
    let mut h = TestHarness::with_size(80, 24);
    enable_code_action(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    open_buffer(&mut h, root.join("main.rs"));
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CodeAction);
    h.settle();
    assert!(h.stoat.pending_code_action_picker.is_none());
    assert!(!h.stoat.pending_code_action_request.is_pending());
}

#[test]
fn code_action_populates_picker_with_titles() {
    let mut h = TestHarness::with_size(80, 24);
    enable_code_action(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_code_actions(
        path.to_str().unwrap(),
        vec![
            direct_action("Add import", path.to_str().unwrap(), 0, 0, "use a;\n"),
            direct_action("Inline variable", path.to_str().unwrap(), 0, 0, ""),
        ],
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CodeAction);
    h.settle();
    let picker = h
        .stoat
        .pending_code_action_picker
        .as_ref()
        .expect("picker open");
    let titles: Vec<&str> = picker.entries.iter().map(|e| e.title()).collect();
    assert_eq!(titles, vec!["Add import", "Inline variable"]);
}

#[test]
fn code_action_retains_command_only_entries() {
    let mut h = TestHarness::with_size(80, 24);
    enable_code_action(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_code_actions(
        path.to_str().unwrap(),
        vec![
            command_only_action("Run command"),
            direct_action("Real edit", path.to_str().unwrap(), 0, 0, "X"),
        ],
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CodeAction);
    h.settle();
    let picker = h
        .stoat
        .pending_code_action_picker
        .as_ref()
        .expect("picker open");
    let titles: Vec<&str> = picker.entries.iter().map(|e| e.title()).collect();
    assert_eq!(titles, vec!["Run command", "Real edit"]);
}

#[test]
fn code_action_pick_command_dispatches_execute_command() {
    use lsp_types::{CodeActionOrCommand, Command};
    let mut h = TestHarness::with_size(80, 24);
    enable_code_action(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_code_actions(
        path.to_str().unwrap(),
        vec![CodeActionOrCommand::Command(Command {
            title: "Apply import".to_string(),
            command: "rust-analyzer.applyImport".to_string(),
            arguments: Some(vec![serde_json::json!({"target": "std::io"})]),
        })],
    );
    h.type_keys("space l a");
    h.settle();
    h.type_keys("1");
    h.settle();
    assert!(h.stoat.pending_code_action_picker.is_none());
    let observed = h.fake_lsp().observed_executed_commands();
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].command, "rust-analyzer.applyImport");
    assert_eq!(
        observed[0].arguments,
        vec![serde_json::json!({"target": "std::io"})]
    );
}

#[test]
fn code_action_navigates_with_jk_and_picks_with_enter() {
    let mut h = TestHarness::with_size(80, 24);
    enable_code_action(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    let actions: Vec<lsp_types::CodeActionOrCommand> = (0..12)
        .map(|i| {
            direct_action(
                &format!("Action {i}"),
                path.to_str().unwrap(),
                0,
                0,
                &format!("// {i}\n"),
            )
        })
        .collect();
    h.fake_lsp()
        .set_code_actions(path.to_str().unwrap(), actions);
    h.type_keys("space l a");
    h.settle();
    for _ in 0..11 {
        h.type_keys("j");
    }
    let picker = h.stoat.pending_code_action_picker.as_ref().expect("picker");
    assert_eq!(picker.selected_idx, 11);

    h.type_keys("enter");
    assert!(h.stoat.pending_code_action_picker.is_none());
    assert_eq!(h.buffer_text_at(&path), "// 11\nabc\n");
}

/// The guard reads keys ahead of the keymap and closes on anything it does
/// not name, so an arrow it does not name dismisses the picker.
#[test]
fn code_action_navigates_with_the_arrows() {
    let mut h = TestHarness::with_size(80, 24);
    enable_code_action(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    let actions: Vec<lsp_types::CodeActionOrCommand> = (0..3)
        .map(|i| {
            direct_action(
                &format!("Action {i}"),
                path.to_str().unwrap(),
                0,
                0,
                &format!("// {i}\n"),
            )
        })
        .collect();
    h.fake_lsp()
        .set_code_actions(path.to_str().unwrap(), actions);
    h.type_keys("space l a");
    h.settle();

    let selected = |h: &TestHarness| {
        h.stoat
            .pending_code_action_picker
            .as_ref()
            .expect("the arrow steps the picker rather than closing it")
            .selected_idx
    };

    h.type_keys("down");
    h.type_keys("down");
    let after_down = selected(&h);
    h.type_keys("up");

    assert_eq!(
        (after_down, selected(&h)),
        (2, 1),
        "down walks toward the last entry and up walks back"
    );
}

#[test]
fn code_action_pick_one_applies_edit() {
    let mut h = TestHarness::with_size(80, 24);
    enable_code_action(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_code_actions(
        path.to_str().unwrap(),
        vec![direct_action(
            "Insert prefix",
            path.to_str().unwrap(),
            0,
            0,
            "// hi\n",
        )],
    );
    h.type_keys("space l a");
    h.settle();
    h.type_keys("1");
    h.settle();
    assert!(h.stoat.pending_code_action_picker.is_none());
    assert_eq!(h.buffer_text_at(&path), "// hi\nabc\n");
}

/// The server measured a direct action's edit against the text it was sent.
/// Once the buffer moves, the edit names the wrong places, so the pick drops it
/// and says why.
#[test]
fn a_direct_code_action_is_skipped_when_the_buffer_moved() {
    let mut h = TestHarness::with_size(80, 24);
    enable_code_action(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_code_actions(
        path.to_str().unwrap(),
        vec![direct_action(
            "Insert prefix",
            path.to_str().unwrap(),
            0,
            0,
            "// hi\n",
        )],
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CodeAction);
    h.settle();

    edit_focused_buffer_directly(&mut h, "x");
    stoat::action_handlers::lsp::pick_code_action(&mut h.stoat, 0);

    assert_eq!(
        (h.buffer_text_at(&path), h.stoat.pending_message.as_deref()),
        (
            "xabc\n".to_string(),
            Some("lsp: code action skipped, buffer changed")
        ),
    );
}

#[test]
fn code_action_resolve_path_applies_resolved_edit() {
    let mut h = TestHarness::with_size(80, 24);
    enable_code_action(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_code_actions(path.to_str().unwrap(), vec![unresolved_action("Refactor")]);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CodeAction);
    h.settle();
    assert!(h.stoat.pending_code_action_picker.is_some());
    stoat::action_handlers::lsp::pick_code_action(&mut h.stoat, 0);
    h.settle();
    assert!(h.stoat.pending_code_action_picker.is_none());
    assert!(!h.stoat.pending_code_action_resolve.is_pending());
}

#[test]
fn code_action_resolve_routes_back_to_the_producing_server() {
    use lsp_types::{
        CodeActionProviderCapability, ServerCapabilities, request::CodeActionResolveRequest,
    };
    use stoat::lsp::registry::ServerSelector;

    let mut h = TestHarness::with_size(80, 24);
    let primary = std::sync::Arc::new(stoat::host::FakeLsp::new());
    primary.set_capabilities(ServerCapabilities::default());
    let producer = std::sync::Arc::new(stoat::host::FakeLsp::new());
    producer.set_capabilities(ServerCapabilities {
        code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
        ..ServerCapabilities::default()
    });
    h.stoat
        .lsp_registry
        .insert("primary".into(), primary.clone());
    h.stoat
        .lsp_registry
        .insert("producer".into(), producer.clone());
    h.stoat.lsp_registry.set_selectors(
        "rust".into(),
        vec![
            ServerSelector::all("primary".into()),
            ServerSelector::all("producer".into()),
        ],
    );

    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    producer.set_code_actions(path.to_str().unwrap(), vec![unresolved_action("Refactor")]);
    producer.set_pending_mode::<CodeActionResolveRequest>(true);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CodeAction);
    h.settle();
    assert!(
        h.stoat.pending_code_action_picker.is_some(),
        "the producing server served the code action"
    );

    stoat::action_handlers::lsp::pick_code_action(&mut h.stoat, 0);
    h.settle();

    assert_eq!(
        producer.pending_count("codeAction/resolve"),
        1,
        "resolve routes back to the producing server"
    );
    assert_eq!(
        primary.pending_count("codeAction/resolve"),
        0,
        "resolve does not go to the primary that never saw the action"
    );
}

#[test]
fn code_action_escape_dismisses_picker() {
    let mut h = TestHarness::with_size(80, 24);
    enable_code_action(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_code_actions(
        path.to_str().unwrap(),
        vec![direct_action("X", path.to_str().unwrap(), 0, 0, "X")],
    );
    h.type_keys("space l a");
    h.settle();
    assert!(h.stoat.pending_code_action_picker.is_some());
    h.type_keys("escape");
    assert!(h.stoat.pending_code_action_picker.is_none());
}

#[test]
fn space_l_a_triggers_code_action() {
    let mut h = TestHarness::with_size(80, 24);
    enable_code_action(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_code_actions(
        path.to_str().unwrap(),
        vec![direct_action("X", path.to_str().unwrap(), 0, 0, "X")],
    );
    h.type_keys("space l a");
    h.settle();
    assert!(h.stoat.pending_code_action_picker.is_some());
    assert_eq!(h.stoat.focused_mode(), "normal");
}

#[test]
fn snapshot_code_action_picker() {
    let mut h = TestHarness::with_size(40, 12);
    enable_code_action(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_code_actions(
        path.to_str().unwrap(),
        vec![
            direct_action("Add import", path.to_str().unwrap(), 0, 0, "X"),
            direct_action("Inline", path.to_str().unwrap(), 0, 0, "X"),
        ],
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CodeAction);
    h.settle();
    h.assert_snapshot("snapshot_code_action_picker");
}

fn enable_rename(h: &TestHarness) {
    use lsp_types::ServerCapabilities;
    h.fake_lsp().set_capabilities(ServerCapabilities {
        rename_provider: rename_options(Some(true)),
        ..Default::default()
    });
}

/// The claim of a server that renames, with what it says of the prepare step.
fn rename_options(
    prepare_provider: Option<bool>,
) -> Option<lsp_types::OneOf<bool, lsp_types::RenameOptions>> {
    use lsp_types::{OneOf, RenameOptions};
    Some(OneOf::Right(RenameOptions {
        prepare_provider,
        work_done_progress_options: Default::default(),
    }))
}

#[allow(clippy::mutable_key_type)]
fn rename_workspace_edit(
    file: &str,
    line: u32,
    col: u32,
    len: u32,
    new: &str,
) -> lsp_types::WorkspaceEdit {
    use lsp_types::{Position as LspPosition, Range as LspRange, TextEdit, Uri, WorkspaceEdit};
    use std::{collections::HashMap, str::FromStr};
    let uri = Uri::from_str(&format!("file://{file}")).expect("uri");
    let edit = TextEdit {
        range: LspRange::new(
            LspPosition::new(line, col),
            LspPosition::new(line, col + len),
        ),
        new_text: new.to_string(),
    };
    let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
    changes.insert(uri, vec![edit]);
    WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    }
}

#[test]
fn rename_unsupported_capability_is_noop() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    open_buffer(&mut h, root.join("main.rs"));
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::RenameSymbol);
    h.settle();
    assert!(h.stoat.rename_input.is_none());
    assert!(!h.stoat.pending_prepare_rename.is_pending());
}

#[test]
fn rename_no_response_does_not_open_modal() {
    let mut h = TestHarness::with_size(80, 24);
    enable_rename(&h);
    let root = seed(&mut h, &[("main.rs", "abc\n")]);
    open_buffer(&mut h, root.join("main.rs"));
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::RenameSymbol);
    h.settle();
    assert!(h.stoat.rename_input.is_none());
}

#[test]
fn rename_range_response_seeds_placeholder_from_rope() {
    use lsp_types::{Position as LspPosition, PrepareRenameResponse, Range as LspRange};
    let mut h = TestHarness::with_size(80, 24);
    enable_rename(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_prepare_rename(
        path.to_str().unwrap(),
        0,
        0,
        PrepareRenameResponse::Range(LspRange::new(
            LspPosition::new(0, 3),
            LspPosition::new(0, 6),
        )),
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::RenameSymbol);
    h.settle();
    let modal = h.stoat.rename_input.as_ref().expect("modal open");
    assert_eq!(modal.input.text(h.stoat.active_workspace()), "foo");
    assert_eq!(h.stoat.focused_mode(), "insert");
}

/// A range whose endpoints arrive out of order seeds an empty
/// placeholder rather than taking the editor down.
///
/// A server that has not seen the latest edits answers over a document
/// state the buffer no longer holds, and a line past the buffer converts
/// to the rope's end. Either way the start offset lands above the end
/// offset, and the rope slice then subtracts the chunk start from the
/// smaller end offset and underflows.
///
/// The fixture spans several rope chunks because the arithmetic only
/// underflows once the two offsets fall in different ones.
#[test]
fn rename_range_response_with_an_inverted_range_seeds_nothing() {
    use lsp_types::{Position as LspPosition, PrepareRenameResponse, Range as LspRange};
    let mut h = TestHarness::with_size(80, 24);
    enable_rename(&h);
    let root = seed(&mut h, &[("main.rs", &"fn foo() {}\n".repeat(20))]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_prepare_rename(
        path.to_str().unwrap(),
        0,
        0,
        PrepareRenameResponse::Range(LspRange::new(
            LspPosition::new(19, 0),
            LspPosition::new(0, 6),
        )),
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::RenameSymbol);
    h.settle();
    let modal = h.stoat.rename_input.as_ref().expect("modal open");
    assert_eq!(modal.input.text(h.stoat.active_workspace()), "");
}

#[test]
fn rename_with_placeholder_form() {
    use lsp_types::{Position as LspPosition, PrepareRenameResponse, Range as LspRange};
    let mut h = TestHarness::with_size(80, 24);
    enable_rename(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_prepare_rename(
        path.to_str().unwrap(),
        0,
        0,
        PrepareRenameResponse::RangeWithPlaceholder {
            range: LspRange::new(LspPosition::new(0, 3), LspPosition::new(0, 6)),
            placeholder: "Renamed".to_string(),
        },
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::RenameSymbol);
    h.settle();
    let modal = h.stoat.rename_input.as_ref().expect("modal open");
    assert_eq!(modal.input.text(h.stoat.active_workspace()), "Renamed");
}

#[test]
fn rename_submit_applies_workspace_edit() {
    use lsp_types::{Position as LspPosition, PrepareRenameResponse, Range as LspRange};
    let mut h = TestHarness::with_size(80, 24);
    enable_rename(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_prepare_rename(
        path.to_str().unwrap(),
        0,
        0,
        PrepareRenameResponse::Range(LspRange::new(
            LspPosition::new(0, 3),
            LspPosition::new(0, 6),
        )),
    );
    h.fake_lsp().set_rename(
        path.to_str().unwrap(),
        0,
        0,
        rename_workspace_edit(path.to_str().unwrap(), 0, 3, 3, "bar"),
    );
    h.type_keys("space l r");
    h.settle();
    assert!(h.stoat.rename_input.is_some());
    stoat::action_handlers::lsp::rename_input_submit(&mut h.stoat);
    h.settle();
    assert!(h.stoat.rename_input.is_none());
    assert_eq!(h.buffer_text_at(&path), "fn bar() {}\n");
}

/// The rename lands in a background pump, outside the input loop that arms
/// the change debounce. No key follows here, so the renamed text reaches the
/// server only when the pump sends it.
#[test]
fn a_rename_sends_its_edit_with_no_key_after_it() {
    use lsp_types::{
        Position as LspPosition, PrepareRenameResponse, Range as LspRange, ServerCapabilities,
        TextDocumentSyncCapability, TextDocumentSyncKind,
    };
    let mut h = TestHarness::with_size(80, 24);
    h.fake_lsp().set_capabilities(ServerCapabilities {
        rename_provider: rename_options(Some(true)),
        text_document_sync: Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL)),
        ..Default::default()
    });
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_prepare_rename(
        path.to_str().unwrap(),
        0,
        0,
        PrepareRenameResponse::Range(LspRange::new(
            LspPosition::new(0, 3),
            LspPosition::new(0, 6),
        )),
    );
    h.fake_lsp().set_rename(
        path.to_str().unwrap(),
        0,
        0,
        rename_workspace_edit(path.to_str().unwrap(), 0, 3, 3, "bar"),
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::RenameSymbol);
    h.settle();
    stoat::action_handlers::lsp::rename_input_submit(&mut h.stoat);
    h.settle();

    h.advance_clock(Duration::from_millis(60));

    assert_eq!(sent_changes(&h), ["fn bar() {}\n"]);
}

/// Move the focused buffer on without going through a keypress, which would
/// also pump the reply and close the window the guard exists for.
fn edit_focused_buffer_directly(h: &mut TestHarness, text: &str) {
    let buffer_id = h.stoat.focused_editor_ids().expect("editor").1;
    h.stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer")
        .write()
        .expect("poisoned")
        .edit(0..0, text);
}

#[test]
fn a_rename_reply_is_dropped_when_the_buffer_moved_under_it() {
    use lsp_types::{Position as LspPosition, PrepareRenameResponse, Range as LspRange};
    let mut h = TestHarness::with_size(80, 24);
    enable_rename(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_prepare_rename(
        path.to_str().unwrap(),
        0,
        0,
        PrepareRenameResponse::Range(LspRange::new(
            LspPosition::new(0, 3),
            LspPosition::new(0, 6),
        )),
    );
    h.fake_lsp().set_rename(
        path.to_str().unwrap(),
        0,
        0,
        rename_workspace_edit(path.to_str().unwrap(), 0, 3, 3, "bar"),
    );
    h.type_keys("space l r");
    h.settle();

    stoat::action_handlers::lsp::rename_input_submit(&mut h.stoat);
    edit_focused_buffer_directly(&mut h, "x");
    h.settle();

    assert_eq!(h.buffer_text_at(&path), "xfn foo() {}\n");
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("lsp: rename skipped, buffer changed"),
    );
}

/// A server without the prepare step, and one that answers it with the default
/// behavior, leave the start of the name to the editor.
#[test]
fn a_rename_starts_from_the_word_at_the_cursor() {
    use lsp_types::{OneOf, PrepareRenameResponse, RenameOptions, ServerCapabilities};
    let starts_from = |claim: Option<OneOf<bool, RenameOptions>>, keys: &str| {
        let prepares = claim == rename_options(Some(true));
        let mut h = TestHarness::with_size(80, 24);
        h.fake_lsp().set_capabilities(ServerCapabilities {
            rename_provider: claim,
            ..Default::default()
        });
        let root = seed(&mut h, &[("main.rs", "fn foo_bar() {}\n")]);
        let path = root.join("main.rs");
        open_buffer(&mut h, path.clone());
        if prepares {
            let answer = PrepareRenameResponse::DefaultBehavior {
                default_behavior: true,
            };
            h.fake_lsp()
                .set_prepare_rename(path.to_str().expect("utf-8 path"), 0, 4, answer);
        }

        h.type_keys(keys);
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::RenameSymbol);
        h.settle();
        let state = h.stoat.rename_input.as_ref();
        state.map(|state| state.input.text(h.stoat.active_workspace()))
    };

    let renames_alone = || Some(OneOf::Left(true));
    assert_eq!(
        [
            starts_from(rename_options(Some(true)), "4 l"),
            starts_from(rename_options(None), "4 l"),
            starts_from(rename_options(Some(false)), "4 l"),
            starts_from(renames_alone(), "4 l"),
            starts_from(renames_alone(), "4 l v l l"),
            starts_from(renames_alone(), "2 l"),
        ],
        ["foo_bar", "foo_bar", "foo_bar", "foo_bar", "oo_", ""].map(|name| Some(name.to_string())),
    );
}

/// The server that has the prepare step takes the rename from one that stands
/// ahead of it and has no such step.
#[test]
fn a_rename_goes_to_the_server_with_the_prepare_step() {
    use lsp_types::{
        OneOf, Position as LspPosition, PrepareRenameResponse, Range as LspRange,
        ServerCapabilities,
    };
    let renames = |rename_provider| ServerCapabilities {
        rename_provider,
        ..Default::default()
    };
    let mut h = TestHarness::with_size(80, 24);
    let (plain, preparing) = install_two_servers(&mut h, renames(rename_options(Some(true))));
    plain.set_capabilities(renames(Some(OneOf::Left(true))));
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    let path = root.join("main.rs");
    let file = path.to_str().expect("utf-8 path");
    let symbol = LspRange::new(LspPosition::new(0, 3), LspPosition::new(0, 6));
    preparing.set_prepare_rename(file, 0, 0, PrepareRenameResponse::Range(symbol));
    for (server, name) in [(&plain, "plain"), (&preparing, "prepared")] {
        server.set_rename(file, 0, 0, rename_workspace_edit(file, 0, 3, 3, name));
    }

    open_buffer(&mut h, path.clone());
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::RenameSymbol);
    h.settle();
    stoat::action_handlers::lsp::rename_input_submit(&mut h.stoat);
    h.settle();

    assert_eq!(h.buffer_text_at(&path), "fn prepared() {}\n");
}

/// rust-analyzer refuses a place that holds no name, and a name that is no
/// identifier. Other servers answer nothing for the first.
#[test]
fn a_refused_rename_says_why() {
    use lsp_types::{Position as LspPosition, PrepareRenameResponse, Range as LspRange};
    use stoat::host::lsp::LspResponseError;
    let said = |refused: Option<(&str, &str)>| {
        let mut h = TestHarness::with_size(80, 24);
        enable_rename(&h);
        let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
        let path = root.join("main.rs");
        open_buffer(&mut h, path.clone());
        if let Some((method, message)) = refused {
            let symbol = LspRange::new(LspPosition::new(0, 3), LspPosition::new(0, 6));
            let answer = PrepareRenameResponse::Range(symbol);
            h.fake_lsp()
                .set_prepare_rename(path.to_str().expect("utf-8 path"), 0, 0, answer);
            let refusal = LspResponseError {
                code: -32602,
                message: message.to_string(),
                data: None,
            };
            h.fake_lsp().refuse_next_request(method, refusal);
        }

        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::RenameSymbol);
        h.settle();
        stoat::action_handlers::lsp::rename_input_submit(&mut h.stoat);
        h.settle();
        h.stoat.pending_message.clone().unwrap_or_default()
    };

    let place = "No references found at position";
    let name = "Invalid name `1x`: not an identifier";
    assert_eq!(
        [
            said(None),
            said(Some(("textDocument/prepareRename", place))),
            said(Some(("textDocument/rename", name))),
        ],
        ["nothing to rename here", place, name].map(|why| format!("lsp: rename refused, {why}")),
    );
}

/// rust-analyzer moves a module onto a file that exists without asking for it.
#[test]
fn an_edit_onto_an_existing_file_says_why_it_fails() {
    use lsp_types::{
        CodeAction, CodeActionOrCommand, CodeActionProviderCapability, DocumentChangeOperation,
        DocumentChanges, Position as LspPosition, PrepareRenameResponse, Range as LspRange,
        RenameFile, ResourceOp, ServerCapabilities, WorkspaceEdit,
    };
    let mut h = TestHarness::with_size(80, 24);
    let server = h.fake_lsp().clone();
    server.set_capabilities(ServerCapabilities {
        rename_provider: rename_options(Some(true)),
        code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
        ..Default::default()
    });
    let root = seed(
        &mut h,
        &[("main.rs", "mod a;\n"), ("a.rs", ""), ("b.rs", "")],
    );
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());

    let uri = |path: &Path| stoat::lsp::util::path_to_uri(path).expect("file uri");
    let op = DocumentChangeOperation::Op(ResourceOp::Rename(RenameFile {
        old_uri: uri(&root.join("a.rs")),
        new_uri: uri(&root.join("b.rs")),
        options: None,
        annotation_id: None,
    }));
    let edit = WorkspaceEdit {
        document_changes: Some(DocumentChanges::Operations(vec![op])),
        ..Default::default()
    };
    let file = path.to_str().expect("utf-8 path");
    let symbol = LspRange::new(LspPosition::new(0, 4), LspPosition::new(0, 5));
    server.set_prepare_rename(file, 0, 0, PrepareRenameResponse::Range(symbol));
    server.set_rename(file, 0, 0, edit.clone());
    let action = CodeAction {
        title: "Move".to_string(),
        edit: Some(edit),
        ..Default::default()
    };
    server.set_code_actions(file, vec![CodeActionOrCommand::CodeAction(action)]);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::RenameSymbol);
    h.settle();
    stoat::action_handlers::lsp::rename_input_submit(&mut h.stoat);
    h.settle();
    let renamed = h.stoat.pending_message.clone();
    h.type_keys("space l a");
    h.settle();
    h.type_keys("enter");
    let acted = h.stoat.pending_message.clone();

    let said = |what: &str| Some(format!("lsp: {what} failed, b.rs exists"));
    assert_eq!([renamed, acted], [said("rename"), said("code action")]);
}

#[test]
fn rename_cancel_discards_modal() {
    use lsp_types::{Position as LspPosition, PrepareRenameResponse, Range as LspRange};
    let mut h = TestHarness::with_size(80, 24);
    enable_rename(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_prepare_rename(
        path.to_str().unwrap(),
        0,
        0,
        PrepareRenameResponse::Range(LspRange::new(
            LspPosition::new(0, 3),
            LspPosition::new(0, 6),
        )),
    );
    h.type_keys("space l r");
    h.settle();
    assert!(h.stoat.rename_input.is_some());
    let cancelled = stoat::action_handlers::lsp::rename_input_cancel(&mut h.stoat);
    assert!(cancelled);
    assert!(h.stoat.rename_input.is_none());
    assert_eq!(h.buffer_text_at(&path), "fn foo() {}\n");
    assert_eq!(h.stoat.focused_mode(), "normal");
}

#[test]
fn space_l_r_triggers_rename() {
    use lsp_types::{Position as LspPosition, PrepareRenameResponse, Range as LspRange};
    let mut h = TestHarness::with_size(80, 24);
    enable_rename(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_prepare_rename(
        path.to_str().unwrap(),
        0,
        0,
        PrepareRenameResponse::Range(LspRange::new(
            LspPosition::new(0, 3),
            LspPosition::new(0, 6),
        )),
    );
    h.type_keys("space l r");
    h.settle();
    let modal = h.stoat.rename_input.as_ref().expect("modal open");
    assert_eq!(modal.input.text(h.stoat.active_workspace()), "foo");
    assert_eq!(h.stoat.focused_mode(), "insert");
}

#[test]
fn cursor_keys_move_inside_the_rename_input() {
    let mut h = open_rename_input();
    let document_cursor = h.stoat.focused_cursor_pos();

    h.type_keys("left");
    h.type_text("X");
    h.type_keys("home");
    h.type_text("Y");
    h.type_keys("end");
    h.type_text("Z");
    h.type_keys("up down");

    assert_eq!(rename_text(&h), "Yfoo_baXrZ");
    assert_eq!(
        h.stoat.focused_cursor_pos(),
        document_cursor,
        "the document cursor stays"
    );
}

/// `foo_bar` is one word because `_` is a word character, which is why a bare
/// `Ctrl-w` empties the prefill.
#[test]
fn rename_input_takes_the_readline_kill_keys() {
    for (keys, expected) in [
        ("ctrl-w", ""),
        ("alt-backspace", ""),
        ("ctrl-u", ""),
        ("left left left ctrl-w", "bar"),
        ("left left left ctrl-u", "bar"),
        ("left left left ctrl-k", "foo_"),
        ("home alt-d", ""),
        ("home alt-delete", ""),
    ] {
        let mut h = open_rename_input();
        h.type_keys(keys);
        assert_eq!(rename_text(&h), expected, "{keys}");
    }
}

/// The rename input over `foo_bar` in `fn foo_bar() {}`, prefilled with the
/// name, its cursor at the end, in insert mode.
fn open_rename_input() -> TestHarness {
    use lsp_types::{Position as LspPosition, PrepareRenameResponse, Range as LspRange};
    let mut h = TestHarness::with_size(80, 24);
    enable_rename(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo_bar() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_prepare_rename(
        path.to_str().expect("utf8 path"),
        0,
        0,
        PrepareRenameResponse::Range(LspRange::new(
            LspPosition::new(0, 3),
            LspPosition::new(0, 10),
        )),
    );
    h.type_keys("space l r");
    h.settle();
    h
}

fn rename_text(h: &TestHarness) -> String {
    h.stoat
        .rename_input
        .as_ref()
        .expect("modal open")
        .input
        .text(h.stoat.active_workspace())
}

#[test]
fn snapshot_rename_input_modal() {
    use lsp_types::{Position as LspPosition, PrepareRenameResponse, Range as LspRange};
    let mut h = TestHarness::with_size(40, 12);
    enable_rename(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_prepare_rename(
        path.to_str().unwrap(),
        0,
        0,
        PrepareRenameResponse::Range(LspRange::new(
            LspPosition::new(0, 3),
            LspPosition::new(0, 6),
        )),
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::RenameSymbol);
    h.settle();
    h.assert_snapshot("snapshot_rename_input");
}

#[test]
fn symbol_picker_unsupported_capability_is_noop() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_document_symbols(
        path.to_str().unwrap(),
        DocumentSymbolResponse::Flat(vec![flat_symbol("foo", path.to_str().unwrap(), 0, 3)]),
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenSymbolPicker);
    h.settle();
    assert!(h.stoat.symbol_finder.is_none());
    assert!(!h.stoat.pending_symbol_picker_request.is_pending());
}

#[test]
fn symbol_picker_no_response_keeps_modal_open() {
    let mut h = TestHarness::with_size(80, 24);
    enable_document_symbols(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    open_buffer(&mut h, root.join("main.rs"));
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenSymbolPicker);
    h.settle();
    let finder = h.stoat.symbol_finder.as_ref().expect("modal stays open");
    assert!(finder.entries.is_empty(), "no symbols yields an empty list");
}

#[test]
fn symbol_picker_populates_with_flat_symbols() {
    let mut h = TestHarness::with_size(80, 24);
    enable_document_symbols(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\nfn bar() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_document_symbols(
        path.to_str().unwrap(),
        DocumentSymbolResponse::Flat(vec![
            flat_symbol("foo", path.to_str().unwrap(), 0, 3),
            flat_symbol("bar", path.to_str().unwrap(), 1, 3),
        ]),
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenSymbolPicker);
    h.settle();
    let finder = h.stoat.symbol_finder.as_ref().expect("finder open");
    let titles: Vec<&str> = finder.entries.iter().map(|e| e.title.as_str()).collect();
    assert_eq!(titles, vec!["foo", "bar"]);
}

/// The symbol list opened over a settled changes view of `a.rs` and `b.rs`,
/// whose fake server has the capabilities that `enable` sets and reports one
/// function symbol for each file.
fn stack_symbol_list(enable: fn(&TestHarness)) -> TestHarness {
    let mut h = TestHarness::with_size(100, 24);
    enable(&h);
    h.stage_review_scenario(
        "/repo",
        &[
            ("a.rs", "fn a() {}\n", "fn a2() {}\n"),
            ("b.rs", "fn b() {}\n", "fn b2() {}\n"),
        ],
    );
    for (name, path) in [("a2", "/repo/a.rs"), ("b2", "/repo/b.rs")] {
        h.fake_lsp().set_document_symbols(
            path,
            DocumentSymbolResponse::Flat(vec![flat_symbol(name, path, 0, 3)]),
        );
    }
    h.cover_with_diff_changes(false);
    h.settle();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenSymbolPicker);
    h.settle();
    h
}

#[test]
fn a_symbol_list_over_a_changes_view_lists_every_file() {
    let h = stack_symbol_list(enable_document_symbols);
    let finder = h.stoat.symbol_finder.as_ref().expect("finder open");
    let listed: Vec<(&str, &Path)> = finder
        .entries
        .iter()
        .map(|entry| match &entry.target {
            SymbolTarget::Excerpt { path, .. } => (entry.title.as_str(), path.as_path()),
            other => unreachable!("a changes view's symbols carry excerpt targets, got {other:?}"),
        })
        .collect();
    assert_eq!(
        (finder.scope, listed),
        (
            SymbolFinderScope::Changes,
            vec![
                ("a2", Path::new("/repo/a.rs")),
                ("b2", Path::new("/repo/b.rs"))
            ],
        ),
    );
}

/// The modal names the changes scope, each row names its file, and the preview
/// shows the selected symbol's own file.
#[test]
fn a_symbol_list_over_a_changes_view_shows_its_scope_files_and_preview() {
    let mut h = stack_symbol_list(enable_document_symbols);
    h.type_keys("down");
    h.settle();
    h.snapshot();
    let text = h.rendered_text();
    let shown = ["Symbols \u{00B7} changes", "a.rs:1", "b.rs:1", "fn b2() {}"]
        .map(|part| text.contains(part));
    assert_eq!(shown, [true; 4], "{text}");
}

#[test]
fn a_symbol_pick_lands_on_the_other_excerpt() {
    let mut h = stack_symbol_list(enable_document_symbols);
    stoat::symbol_finder::symbol_finder_move_selection(&mut h.stoat, 1);
    stoat::symbol_finder::symbol_finder_submit(&mut h.stoat);

    let ws = h.stoat.active_workspace_mut();
    let (rel_path, editor_id) = {
        let excerpt = ws
            .focused_diff_changes()
            .and_then(DiffChangesState::focused_excerpt)
            .expect("a focused excerpt");
        (excerpt.rel_path.clone(), excerpt.editor_id)
    };
    let editor = ws.editors.get_mut(editor_id).expect("an excerpt editor");
    let cursor = stoat::diff_changes::cursor_point(editor);
    assert_eq!(
        (h.stoat.current_view(), rel_path.as_str(), cursor),
        (Some("diff_changes"), "b.rs", Point::new(0, 3)),
    );
}

#[test]
fn a_symbol_pick_after_the_view_closes_opens_the_file() {
    let mut h = stack_symbol_list(enable_document_symbols);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CloseDiffChanges);
    stoat::symbol_finder::symbol_finder_move_selection(&mut h.stoat, 1);
    stoat::symbol_finder::symbol_finder_submit(&mut h.stoat);

    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("an editor");
    let (buffer_id, cursor) = (editor.buffer_id, stoat::diff_changes::cursor_point(editor));
    let path = h
        .stoat
        .active_workspace()
        .buffers
        .path_for(buffer_id)
        .map(Path::to_path_buf);
    assert_eq!(
        (path, cursor),
        (Some(PathBuf::from("/repo/b.rs")), Point::new(0, 3)),
    );
}

/// Each file answers hover for its own symbols, so the doc of the second file's
/// symbol shows only when the request names that file.
#[test]
fn a_symbol_doc_over_a_changes_view_comes_from_the_entry_file() {
    let mut h = stack_symbol_list(enable_document_symbols_and_hover);
    for (path, doc) in [("/repo/a.rs", "A2DOC"), ("/repo/b.rs", "B2DOC")] {
        h.fake_lsp().set_hover(path, 0, 3, doc);
    }
    h.type_keys("down");
    h.settle();

    let finder = h.stoat.symbol_finder.as_ref().expect("finder open");
    assert_eq!(
        (
            finder.selected_entry().map(|entry| entry.title.as_str()),
            finder.doc_markdown.as_deref()
        ),
        (Some("b2"), Some("B2DOC")),
    );
}

#[test]
fn symbol_picker_flattens_nested_symbols() {
    use lsp_types::{Position as LspPosition, Range as LspRange, SymbolKind};
    let mut h = TestHarness::with_size(80, 24);
    enable_document_symbols(&h);
    let root = seed(&mut h, &[("main.rs", "fn outer() {\n  fn inner() {}\n}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    let range = LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 1));
    let inner = {
        #[allow(deprecated)]
        DocumentSymbol {
            name: "inner".to_string(),
            detail: None,
            kind: SymbolKind::FUNCTION,
            tags: None,
            deprecated: None,
            range,
            selection_range: range,
            children: None,
        }
    };
    let outer = {
        #[allow(deprecated)]
        DocumentSymbol {
            name: "outer".to_string(),
            detail: None,
            kind: SymbolKind::FUNCTION,
            tags: None,
            deprecated: None,
            range,
            selection_range: range,
            children: Some(vec![inner]),
        }
    };
    h.fake_lsp().set_document_symbols(
        path.to_str().unwrap(),
        DocumentSymbolResponse::Nested(vec![outer]),
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenSymbolPicker);
    h.settle();
    let finder = h.stoat.symbol_finder.as_ref().expect("finder open");
    let titles: Vec<&str> = finder.entries.iter().map(|e| e.title.as_str()).collect();
    assert_eq!(titles, vec!["outer", "outer.inner"]);
}

#[test]
fn symbol_picker_pick_jumps_to_offset() {
    let mut h = TestHarness::with_size(80, 24);
    enable_document_symbols(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\nfn bar() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_document_symbols(
        path.to_str().unwrap(),
        DocumentSymbolResponse::Flat(vec![
            flat_symbol("foo", path.to_str().unwrap(), 0, 3),
            flat_symbol("bar", path.to_str().unwrap(), 1, 3),
        ]),
    );
    h.type_keys("space l s");
    h.settle();
    h.type_keys("down");
    h.type_keys("enter");
    assert!(h.stoat.symbol_finder.is_none());
    assert_eq!(h.primary_head_offset(), 15);
}

#[test]
fn symbol_picker_keeps_all_entries() {
    let mut h = TestHarness::with_size(80, 24);
    enable_document_symbols(&h);
    let root = seed(&mut h, &[("main.rs", "x\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    let many: Vec<lsp_types::SymbolInformation> = (0..15)
        .map(|i| flat_symbol(&format!("sym{i}"), path.to_str().unwrap(), 0, 0))
        .collect();
    h.fake_lsp()
        .set_document_symbols(path.to_str().unwrap(), DocumentSymbolResponse::Flat(many));
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenSymbolPicker);
    h.settle();
    let finder = h.stoat.symbol_finder.as_ref().expect("finder open");
    assert_eq!(finder.entries.len(), 15);
    assert_eq!(finder.selected, 0);
}

#[test]
fn symbol_picker_navigates_with_arrows_and_picks_with_enter() {
    let mut h = TestHarness::with_size(80, 24);
    enable_document_symbols(&h);
    let mut text = String::new();
    for _ in 0..15 {
        text.push_str("fn x() {}\n");
    }
    let root = seed(&mut h, &[("main.rs", text.as_str())]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    let many: Vec<lsp_types::SymbolInformation> = (0..15)
        .map(|i| flat_symbol(&format!("sym{i}"), path.to_str().unwrap(), i as u32, 3))
        .collect();
    h.fake_lsp()
        .set_document_symbols(path.to_str().unwrap(), DocumentSymbolResponse::Flat(many));

    h.type_keys("space l s");
    h.settle();
    for _ in 0..11 {
        h.type_keys("down");
    }
    let finder = h.stoat.symbol_finder.as_ref().expect("finder");
    assert_eq!(finder.selected, 11);

    h.type_keys("enter");
    assert!(h.stoat.symbol_finder.is_none());
    assert_eq!(h.primary_head_offset(), 11 * 10 + 3);
}

#[test]
fn symbol_picker_escape_dismisses() {
    let mut h = TestHarness::with_size(80, 24);
    enable_document_symbols(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_document_symbols(
        path.to_str().unwrap(),
        DocumentSymbolResponse::Flat(vec![flat_symbol("foo", path.to_str().unwrap(), 0, 3)]),
    );
    h.type_keys("space l s");
    h.settle();
    assert!(h.stoat.symbol_finder.is_some());
    h.type_keys("escape");
    assert!(h.stoat.symbol_finder.is_none());
}

#[test]
fn space_l_s_triggers_symbol_picker() {
    let mut h = TestHarness::with_size(80, 24);
    enable_document_symbols(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_document_symbols(
        path.to_str().unwrap(),
        DocumentSymbolResponse::Flat(vec![flat_symbol("foo", path.to_str().unwrap(), 0, 3)]),
    );
    h.type_keys("space l s");
    h.settle();
    assert!(h.stoat.symbol_finder.is_some());
    assert_eq!(h.stoat.focused_mode(), "insert");
}

#[test]
fn snapshot_symbol_picker() {
    let mut h = TestHarness::with_size(60, 16);
    enable_document_symbols(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_document_symbols(
        path.to_str().unwrap(),
        DocumentSymbolResponse::Flat(vec![
            flat_symbol("foo", path.to_str().unwrap(), 0, 3),
            flat_symbol("bar", path.to_str().unwrap(), 1, 3),
        ]),
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenSymbolPicker);
    h.settle();
    h.assert_snapshot("snapshot_symbol_picker");
}

/// A symbol's doc that lands after a pump polled its hover asks for the pass
/// that shows it.
///
/// A hover's own task asks for a pass before it stores its reply, and that ask
/// sometimes goes to the pump that finds the hover still running. The hover
/// here asks for nothing itself, so only the pump's poll asks again.
#[test]
fn a_symbol_doc_polled_before_it_lands_asks_for_the_pass_that_shows_it() {
    let mut h = TestHarness::with_size(120, 30);
    enable_document_symbols_and_hover(&h);
    let root = seed(&mut h, &[("main.rs", "fn target() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_document_symbols(
        path.to_str().unwrap(),
        DocumentSymbolResponse::Flat(vec![flat_symbol("target", path.to_str().unwrap(), 0, 3)]),
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenSymbolPicker);
    h.settle();

    let (tx, rx) = oneshot::channel();
    let task = h
        .stoat
        .executor
        .spawn(async move { rx.await.ok().flatten() });
    h.stoat.symbol_finder.as_mut().expect("finder").pending_doc = Some(task);
    assert!(
        !stoat::action_handlers::lsp::pump_symbol_finder_doc(&mut h.stoat),
        "the pump finds the hover still running",
    );

    assert!(
        tx.send(Some("LATE DOC".to_string())).is_ok(),
        "the hover awaits its reply"
    );
    let asked = h.wakes_when_parked(h.stoat.redraw_notify.clone());
    stoat::action_handlers::lsp::pump_symbol_finder_doc(&mut h.stoat);
    let finder = h.stoat.symbol_finder.as_ref().expect("finder");
    assert_eq!(
        (asked, finder.doc_markdown.as_deref()),
        (true, Some("LATE DOC")),
        "the landed doc asks for a pass, and that pass's pump shows it",
    );
}

#[test]
fn symbol_finder_renders_hover_doc_above_source() {
    let mut h = TestHarness::with_size(120, 30);
    enable_document_symbols_and_hover(&h);
    let root = seed(&mut h, &[("main.rs", "fn target() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_document_symbols(
        path.to_str().unwrap(),
        DocumentSymbolResponse::Flat(vec![flat_symbol("target", path.to_str().unwrap(), 0, 3)]),
    );
    h.fake_lsp()
        .set_hover(path.to_str().unwrap(), 0, 3, "TARGETDOC");
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenSymbolPicker);
    h.settle();

    assert_eq!(
        h.stoat
            .symbol_finder
            .as_ref()
            .unwrap()
            .doc_markdown
            .as_deref(),
        Some("TARGETDOC"),
    );
    let buf = h.stoat.render();
    let shown = (0..buf.area.height).any(|y| {
        let row: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
        row.contains("TARGETDOC")
    });
    assert!(shown, "the hover doc renders in the preview pane");
}

#[test]
fn symbol_finder_hover_none_leaves_doc_empty() {
    let mut h = TestHarness::with_size(120, 30);
    enable_document_symbols_and_hover(&h);
    let root = seed(&mut h, &[("main.rs", "fn target() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_document_symbols(
        path.to_str().unwrap(),
        DocumentSymbolResponse::Flat(vec![flat_symbol("target", path.to_str().unwrap(), 0, 3)]),
    );
    // No set_hover, so the server answers None. The doc stays empty and no
    // error surfaces.
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenSymbolPicker);
    h.settle();

    assert!(
        h.stoat
            .symbol_finder
            .as_ref()
            .unwrap()
            .doc_markdown
            .is_none(),
        "an empty hover response leaves the doc area empty",
    );
    assert!(
        h.stoat.pending_message.is_none(),
        "a missing doc surfaces no error",
    );
}

#[test]
fn symbol_finder_hover_doc_follows_selection() {
    let mut h = TestHarness::with_size(120, 30);
    enable_document_symbols_and_hover(&h);
    let root = seed(&mut h, &[("main.rs", "fn aaa() {}\nfn bbb() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_document_symbols(
        path.to_str().unwrap(),
        DocumentSymbolResponse::Flat(vec![
            flat_symbol("aaa", path.to_str().unwrap(), 0, 3),
            flat_symbol("bbb", path.to_str().unwrap(), 1, 3),
        ]),
    );
    h.fake_lsp()
        .set_hover(path.to_str().unwrap(), 0, 3, "AAA DOC");
    h.fake_lsp()
        .set_hover(path.to_str().unwrap(), 1, 3, "BBB DOC");
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenSymbolPicker);
    h.settle();
    assert_eq!(
        h.stoat
            .symbol_finder
            .as_ref()
            .unwrap()
            .doc_markdown
            .as_deref(),
        Some("AAA DOC"),
    );

    h.type_keys("down");
    h.settle();
    assert_eq!(
        h.stoat
            .symbol_finder
            .as_ref()
            .unwrap()
            .doc_markdown
            .as_deref(),
        Some("BBB DOC"),
        "the doc follows the selection, discarding the previous entry's doc",
    );
}

/// Install two identically-capable fakes routed primary-then-secondary for
/// `rust`. The caller seeds and opens its own buffer.
fn document_symbol_caps() -> lsp_types::ServerCapabilities {
    use lsp_types::{OneOf, ServerCapabilities};
    ServerCapabilities {
        document_symbol_provider: Some(OneOf::Left(true)),
        ..ServerCapabilities::default()
    }
}

#[test]
fn document_symbols_merge_from_two_servers() {
    let mut h = TestHarness::with_size(80, 24);
    let (primary, secondary) = install_two_servers(&mut h, document_symbol_caps());
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\nfn bar() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    let p = path.to_str().unwrap();
    primary.set_document_symbols(
        p,
        DocumentSymbolResponse::Flat(vec![flat_symbol("foo", p, 0, 3)]),
    );
    secondary.set_document_symbols(
        p,
        DocumentSymbolResponse::Flat(vec![flat_symbol("bar", p, 1, 3)]),
    );

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenSymbolPicker);
    h.settle();

    let finder = h.stoat.symbol_finder.as_ref().expect("finder open");
    let titles: Vec<&str> = finder.entries.iter().map(|e| e.title.as_str()).collect();
    assert_eq!(
        titles,
        vec!["foo", "bar"],
        "both servers' symbols, primary first"
    );
}

#[test]
fn document_symbols_convert_each_with_its_servers_encoding() {
    use stoat::{host::OffsetEncoding, symbol_finder::SymbolTarget};
    let mut h = TestHarness::with_size(80, 24);
    let (primary, secondary) = install_two_servers(&mut h, document_symbol_caps());
    primary.set_offset_encoding(OffsetEncoding::Utf8);
    secondary.set_offset_encoding(OffsetEncoding::Utf16);
    let root = seed(&mut h, &[("main.rs", "\u{e9}x\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    let p = path.to_str().unwrap();

    // `x` sits at byte offset 2. `é` is two UTF-8 bytes but one UTF-16 unit,
    // so each server names `x`'s column in its own encoding.
    primary.set_document_symbols(
        p,
        DocumentSymbolResponse::Flat(vec![flat_symbol("utf8", p, 0, 2)]),
    );
    secondary.set_document_symbols(
        p,
        DocumentSymbolResponse::Flat(vec![flat_symbol("utf16", p, 0, 1)]),
    );

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenSymbolPicker);
    h.settle();

    let finder = h.stoat.symbol_finder.as_ref().expect("finder open");
    let resolved: Vec<(&str, usize)> = finder
        .entries
        .iter()
        .map(|e| match &e.target {
            SymbolTarget::Offset(offset) => (e.title.as_str(), *offset),
            other => unreachable!("document symbols carry offset targets, got {other:?}"),
        })
        .collect();
    assert_eq!(
        resolved,
        vec![("utf8", 2), ("utf16", 2)],
        "each server's column resolves with its own encoding"
    );
}

#[test]
fn workspace_symbols_merge_from_two_servers() {
    use lsp_types::{OneOf, ServerCapabilities, SymbolKind};
    let mut h = TestHarness::with_size(80, 24);
    let (primary, secondary) = install_two_servers(
        &mut h,
        ServerCapabilities {
            workspace_symbol_provider: Some(OneOf::Left(true)),
            ..ServerCapabilities::default()
        },
    );
    let root = seed(
        &mut h,
        &[("main.rs", "fn foo() {}\n"), ("lib.rs", "fn bar() {}\n")],
    );
    let main = root.join("main.rs");
    let lib = root.join("lib.rs");
    open_buffer(&mut h, main.clone());
    primary.add_workspace_symbol(
        "f",
        "foo",
        SymbolKind::FUNCTION,
        main.to_str().unwrap(),
        0,
        3,
    );
    secondary.add_workspace_symbol(
        "f",
        "bar",
        SymbolKind::FUNCTION,
        lib.to_str().unwrap(),
        0,
        3,
    );

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenWorkspaceSymbolPicker);
    h.settle();
    h.type_keys("f");
    h.settle();

    let finder = h.stoat.symbol_finder.as_ref().expect("finder open");
    let titles: Vec<&str> = finder.entries.iter().map(|e| e.title.as_str()).collect();
    assert_eq!(
        titles,
        vec!["foo", "bar"],
        "both servers' symbols, primary first"
    );
}

#[test]
fn workspace_symbol_unsupported_capability_is_noop() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    open_buffer(&mut h, root.join("main.rs"));
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenWorkspaceSymbolPicker);
    h.settle();
    assert!(h.stoat.symbol_finder.is_none());
    assert_eq!(h.stoat.focused_mode(), "normal");
}

#[test]
fn workspace_symbol_opens_finder_modal() {
    let mut h = TestHarness::with_size(80, 24);
    enable_workspace_symbols(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    open_buffer(&mut h, root.join("main.rs"));
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenWorkspaceSymbolPicker);
    h.settle();
    assert!(h.stoat.symbol_finder.is_some());
    assert_eq!(h.stoat.focused_mode(), "insert");
}

#[test]
fn workspace_symbol_query_populates_finder() {
    use lsp_types::SymbolKind;
    let mut h = TestHarness::with_size(80, 24);
    enable_workspace_symbols(&h);
    let root = seed(
        &mut h,
        &[("main.rs", "fn foo() {}\n"), ("lib.rs", "fn bar() {}\n")],
    );
    let main = root.join("main.rs");
    let lib = root.join("lib.rs");
    open_buffer(&mut h, main.clone());
    h.fake_lsp().add_workspace_symbol(
        "f",
        "foo",
        SymbolKind::FUNCTION,
        main.to_str().unwrap(),
        0,
        3,
    );
    h.fake_lsp().add_workspace_symbol(
        "f",
        "bar",
        SymbolKind::FUNCTION,
        lib.to_str().unwrap(),
        0,
        3,
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenWorkspaceSymbolPicker);
    h.settle();
    h.type_keys("f");
    h.settle();
    let finder = h.stoat.symbol_finder.as_ref().expect("finder open");
    let titles: Vec<&str> = finder.entries.iter().map(|e| e.title.as_str()).collect();
    assert_eq!(titles, vec!["foo", "bar"]);
}

#[test]
fn workspace_symbol_query_handles_nested_response() {
    use lsp_types::{
        Location, OneOf, Position as LspPosition, Range as LspRange, SymbolKind, Uri,
        WorkspaceLocation, WorkspaceSymbol, WorkspaceSymbolResponse,
    };
    use std::str::FromStr;
    use stoat::symbol_finder::SymbolTarget;
    let mut h = TestHarness::with_size(80, 24);
    enable_workspace_symbols(&h);
    let root = seed(
        &mut h,
        &[("main.rs", "fn foo() {}\n"), ("lib.rs", "fn bar() {}\n")],
    );
    let main = root.join("main.rs");
    let lib = root.join("lib.rs");
    open_buffer(&mut h, main.clone());
    let main_uri = Uri::from_str(&format!("file://{}", main.to_str().unwrap())).unwrap();
    let lib_uri = Uri::from_str(&format!("file://{}", lib.to_str().unwrap())).unwrap();
    let nested = WorkspaceSymbolResponse::Nested(vec![
        WorkspaceSymbol {
            name: "foo".to_string(),
            kind: SymbolKind::FUNCTION,
            tags: None,
            container_name: None,
            location: OneOf::Left(Location::new(
                main_uri,
                LspRange::new(LspPosition::new(0, 3), LspPosition::new(0, 6)),
            )),
            data: None,
        },
        WorkspaceSymbol {
            name: "bar".to_string(),
            kind: SymbolKind::FUNCTION,
            tags: None,
            container_name: None,
            location: OneOf::Right(WorkspaceLocation { uri: lib_uri }),
            data: None,
        },
    ]);
    h.fake_lsp().set_workspace_symbol_response("f", nested);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenWorkspaceSymbolPicker);
    h.settle();
    h.type_keys("f");
    h.settle();
    let finder = h.stoat.symbol_finder.as_ref().expect("finder open");
    let entries: Vec<(&str, &Path, LspPosition)> = finder
        .entries
        .iter()
        .map(|e| match &e.target {
            SymbolTarget::Workspace { path, position, .. } => {
                (e.title.as_str(), path.as_path(), *position)
            },
            other => unreachable!("workspace symbols carry workspace targets, got {other:?}"),
        })
        .collect();
    assert_eq!(
        entries,
        vec![
            ("foo", main.as_path(), LspPosition::new(0, 3)),
            ("bar", lib.as_path(), LspPosition::new(0, 0)),
        ]
    );
}

#[test]
fn workspace_symbol_coalesces_mid_flight_query_edits() {
    use std::time::Duration;
    let mut h = TestHarness::with_size(80, 24);
    enable_workspace_symbols(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    open_buffer(&mut h, root.join("main.rs"));

    // Hold the initial empty-query request in flight so later edits coalesce
    // onto it rather than firing their own requests.
    h.fake_lsp()
        .set_request_delay("workspace/symbol", Duration::from_secs(60));
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenWorkspaceSymbolPicker);
    h.settle();
    h.type_keys("a");
    h.settle();
    h.type_keys("b");
    h.settle();

    let finder = h.stoat.symbol_finder.as_ref().expect("finder open");
    assert!(
        finder.query_dirty,
        "edits while a request is in flight mark the query dirty",
    );
    assert_eq!(finder.last_query, "ab", "the latest text is remembered");
    assert!(
        h.stoat.pending_workspace_symbol_request.is_pending(),
        "only the one in-flight request exists; no second fired mid-flight",
    );
}

#[test]
fn workspace_symbol_pick_opens_target_file() {
    use lsp_types::SymbolKind;
    let mut h = TestHarness::with_size(80, 24);
    enable_workspace_symbols(&h);
    let root = seed(
        &mut h,
        &[("main.rs", "fn foo() {}\n"), ("lib.rs", "fn bar() {}\n")],
    );
    let main = root.join("main.rs");
    let lib = root.join("lib.rs");
    open_buffer(&mut h, main.clone());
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
    h.type_keys("enter");
    let ws = h.stoat.active_workspace();
    let pane = ws.panes.pane(ws.panes.focus());
    let stoat::pane::View::Editor(editor_id) = pane.view else {
        panic!("not an editor");
    };
    let buffer_id = ws.editors.get(editor_id).expect("editor").buffer_id;
    let path = ws
        .buffers
        .path_for(buffer_id)
        .expect("buffer path")
        .to_path_buf();
    assert_eq!(path, lib);
    assert_eq!(h.primary_head_offset(), 3);
}

#[test]
fn workspace_symbol_navigates_with_arrows_and_picks_with_enter() {
    use lsp_types::SymbolKind;
    let mut h = TestHarness::with_size(80, 24);
    enable_workspace_symbols(&h);
    let mut files: Vec<(&str, &str)> = (0..12)
        .map(|i| {
            let path = Box::leak(format!("f{i}.rs").into_boxed_str()) as &str;
            (path, "fn target() {}\n")
        })
        .collect();
    files.push(("anchor.rs", "fn anchor() {}\n"));
    let root = seed(&mut h, &files);
    let anchor_path = root.join("anchor.rs");
    open_buffer(&mut h, anchor_path);
    for i in 0..12 {
        let p = root.join(format!("f{i}.rs"));
        h.fake_lsp().add_workspace_symbol(
            "t",
            "target",
            SymbolKind::FUNCTION,
            p.to_str().unwrap(),
            0,
            3,
        );
    }
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenWorkspaceSymbolPicker);
    h.settle();
    h.type_keys("t");
    h.settle();

    for _ in 0..11 {
        h.type_keys("down");
    }
    let finder = h.stoat.symbol_finder.as_ref().expect("finder");
    assert_eq!(finder.selected, 11);

    h.type_keys("enter");
    let ws = h.stoat.active_workspace();
    let pane = ws.panes.pane(ws.panes.focus());
    let stoat::pane::View::Editor(eid) = pane.view else {
        panic!("not an editor");
    };
    let buffer_id = ws.editors.get(eid).expect("editor").buffer_id;
    let path = ws.buffers.path_for(buffer_id).expect("path").to_path_buf();
    assert_eq!(path, root.join("f11.rs"));
    assert_eq!(h.primary_head_offset(), 3);
}

#[test]
fn workspace_symbol_cancel_clears_modal() {
    let mut h = TestHarness::with_size(80, 24);
    enable_workspace_symbols(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    open_buffer(&mut h, root.join("main.rs"));
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenWorkspaceSymbolPicker);
    h.settle();
    assert!(h.stoat.symbol_finder.is_some());
    h.type_keys("escape");
    assert!(h.stoat.symbol_finder.is_none());
    assert_eq!(h.stoat.focused_mode(), "normal");
}

#[test]
fn space_l_shift_s_triggers_workspace_symbol() {
    let mut h = TestHarness::with_size(80, 24);
    enable_workspace_symbols(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    open_buffer(&mut h, root.join("main.rs"));
    h.type_keys("space l shift-s");
    h.settle();
    assert!(h.stoat.symbol_finder.is_some());
    assert_eq!(h.stoat.focused_mode(), "insert");
}

#[test]
fn snapshot_workspace_symbol_finder() {
    use lsp_types::SymbolKind;
    let mut h = TestHarness::with_size(60, 16);
    enable_workspace_symbols(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    let main = root.join("main.rs");
    open_buffer(&mut h, main.clone());
    h.fake_lsp().add_workspace_symbol(
        "f",
        "foo",
        SymbolKind::FUNCTION,
        main.to_str().unwrap(),
        0,
        3,
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenWorkspaceSymbolPicker);
    h.settle();
    h.type_keys("f");
    h.settle();
    h.assert_snapshot("snapshot_workspace_symbol_finder");
}

fn enable_format(h: &TestHarness) {
    use lsp_types::{OneOf, ServerCapabilities};
    h.fake_lsp().set_capabilities(ServerCapabilities {
        document_formatting_provider: Some(OneOf::Left(true)),
        document_range_formatting_provider: Some(OneOf::Left(true)),
        ..Default::default()
    });
}

fn format_text_edit(
    line: u32,
    col: u32,
    end_line: u32,
    end_col: u32,
    new: &str,
) -> lsp_types::TextEdit {
    use lsp_types::{Position as LspPosition, Range as LspRange, TextEdit};
    TextEdit {
        range: LspRange::new(
            LspPosition::new(line, col),
            LspPosition::new(end_line, end_col),
        ),
        new_text: new.to_string(),
    }
}

#[test]
fn format_unsupported_capability_is_noop() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("main.rs", "fn  foo (){}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_range_formatting(
        path.to_str().unwrap(),
        vec![format_text_edit(0, 0, 1, 0, "fn foo() {}\n")],
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::FormatSelections);
    h.settle();
    assert_eq!(h.buffer_text_at(&path), "fn  foo (){}\n");
}

#[test]
fn format_no_response_is_noop() {
    let mut h = TestHarness::with_size(80, 24);
    enable_format(&h);
    let root = seed(&mut h, &[("main.rs", "fn  foo (){}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::FormatSelections);
    h.settle();
    assert_eq!(h.buffer_text_at(&path), "fn  foo (){}\n");
}

/// rust-analyzer refuses a format when it finds no formatter to run.
#[test]
fn a_refused_format_says_why() {
    use stoat::host::lsp::LspResponseError;
    let said = |action: &dyn stoat_action::Action, method: &str| {
        let mut h = TestHarness::with_size(80, 24);
        enable_format(&h);
        let root = seed(&mut h, &[("main.rs", "fn  foo (){}\n")]);
        open_buffer(&mut h, root.join("main.rs"));
        let refusal = LspResponseError {
            code: -32900,
            message: "no formatter".to_string(),
            data: None,
        };
        h.fake_lsp().refuse_next_request(method, refusal);

        stoat::action_handlers::dispatch(&mut h.stoat, action);
        h.settle();
        h.stoat.pending_message.clone().unwrap_or_default()
    };

    assert_eq!(
        [
            said(&stoat_action::Format, "textDocument/formatting"),
            said(
                &stoat_action::FormatSelections,
                "textDocument/rangeFormatting"
            ),
        ],
        ["lsp: format refused, no formatter"; 2],
    );
}

/// A server can format a document and no part of one, as rust-analyzer does with
/// its default settings. It says so with a false, or by leaving ranges out.
#[test]
fn a_range_goes_to_the_first_formatter_that_takes_one() {
    use lsp_types::{
        DocumentRangeFormattingOptions, OneOf, ServerCapabilities, WorkDoneProgressOptions,
    };
    let formatter = |ranges| ServerCapabilities {
        document_formatting_provider: Some(OneOf::Left(true)),
        document_range_formatting_provider: ranges,
        ..Default::default()
    };
    let takes_ranges = OneOf::Right(DocumentRangeFormattingOptions {
        work_done_progress_options: WorkDoneProgressOptions::default(),
    });

    let mut h = TestHarness::with_size(80, 24);
    let (whole, ranged) = install_two_servers(&mut h, formatter(None));
    ranged.set_capabilities(formatter(Some(takes_ranges)));
    let root = seed(&mut h, &[("main.rs", "fn  foo (){}\n")]);
    open_buffer(&mut h, root.join("main.rs"));

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::FormatSelections);
    h.settle();
    ranged.set_capabilities(formatter(Some(OneOf::Left(false))));
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::FormatSelections);
    h.settle();

    assert_eq!(
        [&whole, &ranged].map(|server| server.observed_range_formatting().len()),
        [0, 1],
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("lsp: server does not support range formatting"),
    );
}

#[test]
fn format_applies_returned_edits() {
    let mut h = TestHarness::with_size(80, 24);
    enable_format(&h);
    let root = seed(&mut h, &[("main.rs", "fn  foo (){}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_range_formatting(
        path.to_str().unwrap(),
        vec![format_text_edit(0, 0, 1, 0, "fn foo() {}\n")],
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::FormatSelections);
    h.settle();
    assert_eq!(h.buffer_text_at(&path), "fn foo() {}\n");
}

#[test]
fn format_equals_keystroke_triggers() {
    let mut h = TestHarness::with_size(80, 24);
    enable_format(&h);
    let root = seed(&mut h, &[("main.rs", "fn  foo (){}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_range_formatting(
        path.to_str().unwrap(),
        vec![format_text_edit(0, 0, 1, 0, "fn foo() {}\n")],
    );
    h.type_keys("=");
    h.settle();
    assert_eq!(h.buffer_text_at(&path), "fn foo() {}\n");
}

#[test]
fn format_document_applies_returned_edits() {
    let mut h = TestHarness::with_size(80, 24);
    enable_format(&h);
    let root = seed(&mut h, &[("main.rs", "fn  foo (){}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_formatting(
        path.to_str().unwrap(),
        vec![format_text_edit(0, 0, 1, 0, "fn foo() {}\n")],
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Format);
    h.settle();
    assert_eq!(h.buffer_text_at(&path), "fn foo() {}\n");
}

/// The server writes a space where the cursor on `a` ends, which the cursor
/// does not take in, and a redo lands it there again.
#[test]
fn a_format_that_inserts_at_the_cursor_s_end_keeps_its_span() {
    let (mut h, path) = formatted_by(
        "a=1\n",
        0,
        vec![
            format_text_edit(0, 1, 0, 1, " "),
            format_text_edit(0, 2, 0, 2, " "),
        ],
    );
    let formatted = (h.buffer_text_at(&path), h.selection_spans());
    h.type_keys("u U");

    assert_eq!(
        (formatted, h.selection_spans()),
        (
            ("a = 1\n".to_string(), vec![(0, 1, false)]),
            vec![(0, 1, false)]
        ),
    );
}

/// A reply that rewrites the whole file starts where the cursor starts, and
/// the cursor stays on the first byte of the new text.
#[test]
fn a_format_that_rewrites_the_whole_file_keeps_the_cursor_at_its_start() {
    let (mut h, _) = formatted_by(
        "fn  foo (){}\n",
        0,
        vec![format_text_edit(0, 0, 1, 0, "fn foo() {}\n")],
    );

    assert_eq!(h.selection_spans(), vec![(0, 1, false)]);
}

/// A reply that rewrites the whole file moves each cursor with the text it
/// sat on. A cursor on a line the reply keeps stays on its char, and so does
/// one on a line the reply reindents.
#[test]
fn a_format_that_rewrites_the_whole_file_keeps_each_cursor_on_its_text() {
    let text = "fn main() {\nlet x = 1;\n    foo(x);\n}\n";
    let formatted = "fn main() {\n    let x = 1;\n    foo(x);\n}\n";
    let landed = |token: &str| {
        let at = text.find(token).expect("in the text");
        let (mut h, _) = formatted_by(text, at, vec![format_text_edit(0, 0, 4, 0, formatted)]);
        h.selection_spans()
    };
    let on = |token: &str| {
        let at = formatted.find(token).expect("in the reply");
        vec![(at, at + 1, false)]
    };

    assert_eq!([landed("x ="), landed("foo")], [on("x ="), on("foo")]);
}

/// A reply that rewrites the whole file in CRLF writes the LF text the buffer
/// holds, and a cursor on a line the reply keeps stays on its char.
#[test]
fn a_format_that_rewrites_the_whole_file_in_crlf_writes_lf() {
    let (mut h, path) = formatted_by(
        "a\nb\nc\n",
        4,
        vec![format_text_edit(0, 0, 3, 0, "a\r\nB\r\nc\r\n")],
    );

    assert_eq!(
        (h.buffer_text_at(&path), h.selection_spans()),
        ("a\nB\nc\n".to_string(), vec![(4, 5, false)]),
    );
}

/// Edits whose ranges overlap break the spec and still write, one after
/// another from the end. The cursor on `f` past them stays on its byte.
#[test]
fn a_format_whose_edits_overlap_keeps_the_cursor_past_them() {
    let (mut h, path) = formatted_by(
        "abcdef\n",
        5,
        vec![
            format_text_edit(0, 0, 0, 3, "X"),
            format_text_edit(0, 1, 0, 4, "Y"),
        ],
    );

    assert_eq!(
        (h.buffer_text_at(&path), h.selection_spans()),
        ("Xf\n".to_string(), vec![(1, 2, false)]),
    );
}

/// A harness over `main.rs` holding `text`, after a format from a cursor at
/// offset `at` whose server answers with `edits`.
fn formatted_by(text: &str, at: usize, edits: Vec<lsp_types::TextEdit>) -> (TestHarness, PathBuf) {
    let mut h = TestHarness::with_size(80, 24);
    enable_format(&h);
    let root = seed(&mut h, &[("main.rs", text)]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    stoat::cursor_motion::jump_to_offset(&mut h.stoat, at);
    h.fake_lsp()
        .set_formatting(path.to_str().expect("a utf-8 path"), edits);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Format);
    h.settle();
    (h, path)
}

#[test]
fn a_format_reply_is_dropped_when_the_buffer_moved_under_it() {
    let mut h = TestHarness::with_size(80, 24);
    enable_format(&h);
    let root = seed(&mut h, &[("main.rs", "fn  foo (){}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_formatting(
        path.to_str().unwrap(),
        vec![format_text_edit(0, 0, 1, 0, "fn foo() {}\n")],
    );

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Format);

    // The buffer moves while the request is in flight, so every position
    // the server sent back names text one character along from what it
    // measured. Edited directly because a keypress would also pump the
    // reply, closing the window before the edit lands.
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
        "xfn  foo (){}\n",
        "the reply was applied to text the server never saw"
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("lsp: format skipped, buffer changed"),
    );
}

#[test]
fn an_answer_without_edits_is_quiet_when_the_buffer_moved_under_it() {
    let mut h = TestHarness::with_size(80, 24);
    enable_format(&h);
    let root = seed(&mut h, &[("main.rs", "fn foo() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_formatting(path.to_str().expect("utf-8 path"), Vec::new());

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Format);
    edit_focused_buffer_directly(&mut h, "x");
    h.settle();

    assert_eq!(h.fake_lsp().observed_formatting().len(), 1);
    assert_eq!(h.stoat.pending_message, None);
}

/// Every workspace numbers its buffers from the same start, so the file there
/// has the buffer id and the version that the request went out for.
#[test]
fn a_format_reply_leaves_another_workspace_alone() {
    let mut h = TestHarness::with_size(80, 24);
    enable_format(&h);
    let files = [("a.rs", "fn  a (){}\n"), ("b.rs", "fn b() {}\n")];
    let root = seed(&mut h, &files);
    let (path, other) = (root.join("a.rs"), root.join("b.rs"));
    let launch = h.stoat.active_workspace;
    h.type_action("NewWorkspace()");
    open_buffer(&mut h, other);
    let next = h.stoat.active_workspace;
    stoat::action_handlers::workspace::switch_active_workspace(&mut h.stoat, launch);
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_formatting(
        path.to_str().expect("utf8 path"),
        vec![format_text_edit(0, 0, 1, 0, "fn a() {}\n")],
    );

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Format);
    stoat::action_handlers::workspace::switch_active_workspace(&mut h.stoat, next);
    h.settle();

    let opened = h.stoat.active_workspace().buffers.id_for_path(&path);
    assert_eq!(
        (opened, h.stoat.pending_message.as_deref()),
        (None, Some("lsp: format skipped, buffer changed"))
    );
}

#[test]
fn formatting_asks_for_the_indentation_the_buffer_uses() {
    // Two leading levels each, so the style detector has something to vote
    // on. One file indents with tabs and the other with two spaces.
    for (name, text, tab_size, insert_spaces) in [
        ("tabs.rs", "fn a() {\n\tlet b = 1;\n\t\tc();\n}\n", 4, false),
        (
            "spaces.rs",
            "fn a() {\n  let b = 1;\n    c();\n}\n",
            2,
            true,
        ),
    ] {
        let mut h = TestHarness::with_size(80, 24);
        enable_format(&h);
        let root = seed(&mut h, &[(name, text)]);
        let path = root.join(name);
        open_buffer(&mut h, path.clone());

        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Format);
        h.settle();

        let observed = h.fake_lsp().observed_formatting();
        assert_eq!(observed.len(), 1, "{name}");
        assert_eq!(observed[0].options.tab_size, tab_size, "{name} tab size");
        assert_eq!(
            observed[0].options.insert_spaces, insert_spaces,
            "{name} insert spaces",
        );
    }
}

#[test]
fn range_formatting_asks_for_the_indentation_too() {
    let mut h = TestHarness::with_size(80, 24);
    enable_format(&h);
    let root = seed(&mut h, &[("a.rs", "fn a() {\n  let b = 1;\n    c();\n}\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::FormatSelections);
    h.settle();

    let observed = h.fake_lsp().observed_range_formatting();
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].options.tab_size, 2);
    assert!(observed[0].options.insert_spaces);
}

/// A format reply is edits measured against the text the server holds, so the
/// change of an edit still in its debounce goes out before the request.
#[test]
fn a_format_sends_the_pending_change_first() {
    use lsp_types::{OneOf, ServerCapabilities};
    type Requests = fn(&TestHarness) -> usize;
    let formats: [(&dyn stoat_action::Action, Requests); 2] = [
        (&stoat_action::Format, |h| {
            h.fake_lsp().observed_formatting().len()
        }),
        (&stoat_action::FormatSelections, |h| {
            h.fake_lsp().observed_range_formatting().len()
        }),
    ];
    for (action, requests) in formats {
        let mut h = TestHarness::with_size(80, 24);
        edit_pending_on_a_full_sync_server(
            &mut h,
            ServerCapabilities {
                document_formatting_provider: Some(OneOf::Left(true)),
                document_range_formatting_provider: Some(OneOf::Left(true)),
                ..Default::default()
            },
        );

        stoat::action_handlers::dispatch(&mut h.stoat, action);
        h.settle();

        assert_eq!(
            (sent_changes(&h), requests(&h)),
            (vec!["// typed\nfn  main (){}\n".to_string()], 1),
            "{action:?}",
        );
    }
}

/// Code action, rename, and the symbol picker measure positions in the same
/// text, so each sends the pending change first too.
#[test]
fn a_document_request_sends_the_pending_change_first() {
    use lsp_types::{CodeActionProviderCapability, OneOf, ServerCapabilities};
    let actions: [&dyn stoat_action::Action; 3] = [
        &stoat_action::CodeAction,
        &stoat_action::RenameSymbol,
        &stoat_action::OpenSymbolPicker,
    ];
    for action in actions {
        let mut h = TestHarness::with_size(80, 24);
        edit_pending_on_a_full_sync_server(
            &mut h,
            ServerCapabilities {
                code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
                rename_provider: Some(OneOf::Left(true)),
                document_symbol_provider: Some(OneOf::Left(true)),
                ..Default::default()
            },
        );

        stoat::action_handlers::dispatch(&mut h.stoat, action);
        h.settle();

        assert_eq!(
            sent_changes(&h),
            ["// typed\nfn  main (){}\n"],
            "{action:?}"
        );
    }
}

/// Open `a.rs` on a server that takes the whole text on change, and leave the
/// change of an edit waiting in its debounce.
///
/// The clock never moves after this, so only a flush delivers the change.
fn edit_pending_on_a_full_sync_server(
    h: &mut TestHarness,
    capabilities: lsp_types::ServerCapabilities,
) {
    use lsp_types::{ServerCapabilities, TextDocumentSyncCapability, TextDocumentSyncKind};
    h.fake_lsp().set_capabilities(ServerCapabilities {
        text_document_sync: Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL)),
        ..capabilities
    });
    let root = seed(h, &[("a.rs", "fn  main (){}\n")]);
    open_buffer(h, root.join("a.rs"));
    h.edit_focused(0..0, "// typed\n");
    stoat::lsp::sync::notify_buffer_changes_pending(&mut h.stoat);
}

/// The text of every change notification the server received.
fn sent_changes(h: &TestHarness) -> Vec<String> {
    h.fake_lsp()
        .observed_changes()
        .iter()
        .flat_map(|change| {
            change
                .content_changes
                .iter()
                .map(|event| event.text.clone())
        })
        .collect()
}

#[test]
fn format_document_unsupported_capability_is_noop() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("main.rs", "fn  foo (){}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_formatting(
        path.to_str().unwrap(),
        vec![format_text_edit(0, 0, 1, 0, "fn foo() {}\n")],
    );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Format);
    h.settle();
    assert_eq!(h.buffer_text_at(&path), "fn  foo (){}\n");
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("lsp: server does not support format"),
    );
}

#[test]
fn space_l_f_formats_document() {
    let mut h = TestHarness::with_size(80, 24);
    enable_format(&h);
    let root = seed(&mut h, &[("main.rs", "fn  foo (){}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_formatting(
        path.to_str().unwrap(),
        vec![format_text_edit(0, 0, 1, 0, "fn foo() {}\n")],
    );
    h.type_keys("space l f");
    h.settle();
    assert_eq!(h.buffer_text_at(&path), "fn foo() {}\n");
}

/// `main.rs` seeded with `text` and open, on a server that formats when
/// `format` holds.
fn comment_buffer(text: &str, format: bool) -> (TestHarness, PathBuf) {
    let mut h = TestHarness::with_size(80, 24);
    if format {
        enable_format(&h);
    }
    let root = seed(&mut h, &[("main.rs", text)]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    (h, path)
}

/// Run `ReflowComment` with the cursor where `keys` walk it.
fn run_reflow(h: &mut TestHarness, keys: &str) {
    h.type_keys(keys);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ReflowComment);
    h.settle();
}

/// The text of `main.rs` after a reflow at `keys`, on a formatter that
/// answers no edits.
fn reflowed(text: &str, keys: &str) -> String {
    let (mut h, path) = comment_buffer(text, true);
    run_reflow(&mut h, keys);
    h.buffer_text_at(&path)
}

/// Each paragraph and list item of the block under the cursor joins onto one
/// line. The lines markdown keeps apart stay, and so does a block of another
/// comment token.
#[test]
fn reflow_joins_paragraphs_and_keeps_formatted_lines() {
    for (text, keys, want) in [
        ("// foo bar\n// bang boom\n", "", "// foo bar bang boom\n"),
        ("// foo bar\n// bang boom\n", "j", "// foo bar bang boom\n"),
        (
            "//   - foo bar\n//   bang boom\n",
            "",
            "//   - foo bar bang boom\n",
        ),
        ("// a\n// b\n//\n// c\n// d\n", "", "// a b\n//\n// c d\n"),
        ("// - a\n//   b\n// - c\n", "", "// - a b\n// - c\n"),
        (
            "// | a | b |\n// |---|---|\n// | 1 | 2 |\n",
            "",
            "// | a | b |\n// |---|---|\n// | 1 | 2 |\n",
        ),
        (
            "// x\n// ```\n// let a = 1;\n// let b = 2;\n// ```\n// y\n// z\n",
            "",
            "// x\n// ```\n// let a = 1;\n// let b = 2;\n// ```\n// y z\n",
        ),
        (
            "// x\n//\n//     code a\n//     code b\n",
            "",
            "// x\n//\n//     code a\n//     code b\n",
        ),
        (
            "// # Head\n// body one\n// body two\n",
            "",
            "// # Head\n// body one body two\n",
        ),
        ("/// a\n/// b\n// c\n// d\n", "", "/// a b\n// c\n// d\n"),
        (
            "/// a\n/// b\n// c\n// d\n",
            "j j",
            "/// a\n/// b\n// c d\n",
        ),
        (
            "    // a\n    // b\nfn f() {}\n",
            "",
            "    // a b\nfn f() {}\n",
        ),
        ("let x = 1; // a\n// b\n", "", "let x = 1; // a\n// b\n"),
    ] {
        assert_eq!(reflowed(text, keys), want, "{text:?} at {keys:?}");
    }
}

/// The join goes to the formatter, whose edits then wrap the comment.
#[test]
fn reflow_formats_the_joined_text() {
    let (mut h, path) = comment_buffer("// foo bar\n// bang boom\n", true);
    h.fake_lsp().set_formatting(
        path.to_str().unwrap(),
        vec![format_text_edit(0, 0, 1, 0, "// foo bar bang\n// boom\n")],
    );

    run_reflow(&mut h, "");
    assert_eq!(
        (
            h.buffer_text_at(&path),
            h.fake_lsp().observed_formatting().len()
        ),
        ("// foo bar bang\n// boom\n".to_string(), 1),
    );
}

/// With no formatter the comment stays as it is, and the status row says why.
#[test]
fn reflow_without_a_formatter_leaves_the_comment() {
    let text = "// foo bar\n// bang boom\n";
    let (mut h, path) = comment_buffer(text, false);

    run_reflow(&mut h, "");
    assert_eq!(
        (h.buffer_text_at(&path), h.stoat.pending_message.as_deref()),
        (
            text.to_string(),
            Some("lsp: server does not support format")
        ),
    );
}

/// A comment with nothing to join sends no format request.
#[test]
fn reflow_of_a_compact_comment_sends_no_format() {
    let (mut h, _) = comment_buffer("// a\n", true);

    run_reflow(&mut h, "");
    assert_eq!(h.fake_lsp().observed_formatting().len(), 0);
}

/// `space l c` on a comment row reflows the comment.
#[test]
fn space_l_c_reflows_the_comment() {
    let (mut h, path) = comment_buffer("// foo bar\n// bang boom\n", true);

    h.type_keys("space l c");
    h.settle();
    assert_eq!(h.buffer_text_at(&path), "// foo bar bang boom\n");
}

fn enable_inlay_hints(h: &TestHarness) {
    use lsp_types::{OneOf, ServerCapabilities};
    h.fake_lsp().set_capabilities(ServerCapabilities {
        inlay_hint_provider: Some(OneOf::Left(true)),
        ..Default::default()
    });
}

fn type_hint(line: u32, col: u32, label: &str) -> lsp_types::InlayHint {
    use lsp_types::{InlayHint, InlayHintKind, InlayHintLabel, Position};
    InlayHint {
        position: Position::new(line, col),
        label: InlayHintLabel::String(label.to_string()),
        kind: Some(InlayHintKind::TYPE),
        text_edits: None,
        tooltip: None,
        padding_left: None,
        padding_right: None,
        data: None,
    }
}

fn hint_ids_len(h: &mut TestHarness) -> usize {
    stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .hint_inlay_ids
        .len()
}

fn focused_editor_id(h: &TestHarness) -> stoat::editor_state::EditorId {
    let ws = h.stoat.active_workspace();
    match ws.panes.pane(ws.panes.focus()).view {
        stoat::pane::View::Editor(id) => id,
        _ => panic!("focused pane is not an editor"),
    }
}

fn editor_hint_ids_len(h: &TestHarness, id: stoat::editor_state::EditorId) -> usize {
    h.stoat
        .active_workspace()
        .editors
        .get(id)
        .expect("editor")
        .hint_inlay_ids
        .len()
}

#[test]
fn snapshot_inlay_hints_render_when_enabled() {
    let mut h = TestHarness::with_size(40, 8);
    enable_inlay_hints(&h);
    let root = seed(&mut h, &[("main.rs", "let x = 1\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_range_inlay_hints(path.to_str().unwrap(), vec![type_hint(0, 5, ": u32")]);
    h.capture("prime");
    h.type_keys("space l h");
    h.advance_clock(Duration::from_millis(150));
    h.assert_snapshot("inlay_hints_enabled");
}

#[test]
fn inlay_hints_toggle_off_clears_inlays() {
    let mut h = TestHarness::with_size(40, 8);
    enable_inlay_hints(&h);
    let root = seed(&mut h, &[("main.rs", "let x = 1\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_range_inlay_hints(path.to_str().unwrap(), vec![type_hint(0, 5, ": u32")]);
    h.capture("prime");
    h.type_keys("space l h");
    h.advance_clock(Duration::from_millis(150));
    assert_eq!(hint_ids_len(&mut h), 1);

    h.type_keys("space l h");
    assert_eq!(hint_ids_len(&mut h), 0);
}

#[test]
fn inlay_hints_toggle_off_clears_unfocused_editors() {
    let mut h = TestHarness::with_size(40, 8);
    enable_inlay_hints(&h);
    let root = seed(&mut h, &[("a.rs", "let x = 1\n"), ("b.rs", "let y = 2\n")]);
    let a = root.join("a.rs");
    open_buffer(&mut h, a.clone());
    h.fake_lsp()
        .set_range_inlay_hints(a.to_str().unwrap(), vec![type_hint(0, 5, ": u32")]);
    h.type_keys("space l h");
    h.advance_clock(Duration::from_millis(150));
    let a_editor = focused_editor_id(&h);
    assert_eq!(editor_hint_ids_len(&h, a_editor), 1);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    open_buffer(&mut h, root.join("b.rs"));
    assert_ne!(
        focused_editor_id(&h),
        a_editor,
        "opening b.rs in the split moves focus off a.rs's editor"
    );

    h.type_keys("space l h");
    assert_eq!(
        editor_hint_ids_len(&h, a_editor),
        0,
        "toggle-off clears hints from the unfocused a.rs editor"
    );
}

#[test]
fn inlay_hints_toggle_on_requests_without_the_debounce() {
    let mut h = TestHarness::with_size(40, 8);
    enable_inlay_hints(&h);
    let root = seed(&mut h, &[("main.rs", "let x = 1\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_range_inlay_hints(path.to_str().unwrap(), vec![type_hint(0, 5, ": u32")]);
    h.capture("prime");
    h.type_keys("space l h");
    h.settle();
    assert_eq!(
        hint_ids_len(&mut h),
        1,
        "toggle-on applies hints without advancing the debounce clock"
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("inlay hints on"),
        "toggle-on acknowledges in the status bar"
    );
}

#[test]
fn inlay_hints_toggle_off_acknowledges() {
    let mut h = TestHarness::with_size(40, 8);
    enable_inlay_hints(&h);
    let root = seed(&mut h, &[("main.rs", "let x = 1\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_range_inlay_hints(path.to_str().unwrap(), vec![type_hint(0, 5, ": u32")]);
    h.capture("prime");
    h.type_keys("space l h");
    h.settle();
    h.type_keys("space l h");
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("inlay hints off"),
        "toggle-off acknowledges in the status bar"
    );
}

#[test]
fn inlay_hints_toggle_on_without_a_capable_server_reports_why() {
    let mut h = TestHarness::with_size(40, 8);
    let root = seed(&mut h, &[("main.rs", "let x = 1\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.type_keys("space l h");
    h.settle();
    assert_eq!(
        hint_ids_len(&mut h),
        0,
        "no capable server means no hints are applied"
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("lsp: server does not support inlay hints"),
        "toggle-on with no inlay capability reports why"
    );
}

#[test]
fn inlay_hints_refresh_after_edit() {
    let mut h = TestHarness::with_size(40, 8);
    enable_inlay_hints(&h);
    let root = seed(&mut h, &[("main.rs", "let x = 1\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    let p = path.to_str().unwrap();
    h.fake_lsp()
        .set_range_inlay_hints(p, vec![type_hint(0, 5, ": u32")]);
    h.capture("prime");
    h.type_keys("space l h");
    h.advance_clock(Duration::from_millis(150));
    assert_eq!(hint_ids_len(&mut h), 1);

    h.fake_lsp()
        .set_range_inlay_hints(p, vec![type_hint(0, 5, ": u32"), type_hint(0, 8, ": b")]);
    h.type_keys("i");
    h.type_text("z");
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(150));
    assert_eq!(hint_ids_len(&mut h), 2);
}

/// rust-analyzer has no hints while it loads its files, and says so once it has
/// loaded them. No edit of the text announces that.
#[test]
fn a_refresh_asks_for_the_inlay_hints_again() {
    let mut h = TestHarness::with_size(40, 8);
    enable_inlay_hints(&h);
    let root = seed(&mut h, &[("main.rs", "let x = 1\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.capture("prime");
    h.type_keys("space l h");
    h.advance_clock(Duration::from_millis(150));
    let loading = hint_ids_len(&mut h);

    let server = h.fake_lsp();
    server.set_range_inlay_hints(
        path.to_str().expect("utf8 path"),
        vec![type_hint(0, 5, ": u32")],
    );
    server.push_incoming_request(IncomingRequest::InlayHintRefresh {
        id: NumberOrString::Number(9),
    });
    h.stoat.drive_background();
    h.advance_clock(Duration::from_millis(150));

    assert_eq!((loading, hint_ids_len(&mut h)), (0, 1));
}

/// A file that is shown again, or in a second pane, gets an editor of its own.
#[test]
fn a_file_shown_again_has_its_inlay_hints() {
    let hints_after = |show: fn(&mut TestHarness)| {
        let mut h = TestHarness::with_size(80, 8);
        enable_inlay_hints(&h);
        let root = seed(&mut h, &[("main.rs", "let x = 1\n")]);
        let path = root.join("main.rs");
        h.fake_lsp().set_range_inlay_hints(
            path.to_str().expect("utf8 path"),
            vec![type_hint(0, 5, ": u32")],
        );
        open_buffer(&mut h, path);
        h.capture("prime");
        h.type_keys("space l h");
        h.settle();

        show(&mut h);
        h.capture("shown");
        h.advance_clock(Duration::from_millis(150));
        h.capture("answered");
        h.rendered_text().matches("x: u32").count()
    };

    let reopened = hints_after(|h| {
        let root = seed(h, &[("README.md", "read me\n")]);
        open_buffer(h, root.join("README.md"));
        open_buffer(h, root.join("main.rs"));
    });
    let split = hints_after(|h| {
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    });

    assert_eq!([reopened, split], [1, 2]);
}

/// `main.rs` beside README.md, which no server reads. A request for the hints,
/// the folds and the highlights of `main.rs` each wait for an answer, and
/// `main.rs` has the focus.
fn asking_from_main_rs() -> (TestHarness, std::sync::Arc<stoat::host::FakeLsp>) {
    let mut h = TestHarness::with_size(80, 12);
    let server = h.install_lsp_server("rust", "ra");
    hold_answers(&server);

    h.open_side_by_side(
        ("/p/main.rs", "foo bar foo\nbaz\n"),
        ("/p/README.md", "read me\n"),
    );
    h.type_action("FocusLeft()");
    h.type_keys("space l h");
    h.advance_clock(Duration::from_millis(600));
    (h, server)
}

/// Offer hints, folds and highlights, and hold every answer back.
fn hold_answers(server: &stoat::host::FakeLsp) {
    use lsp_types::{OneOf, ServerCapabilities};
    server.set_capabilities(ServerCapabilities {
        inlay_hint_provider: Some(OneOf::Left(true)),
        folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
        document_highlight_provider: Some(OneOf::Left(true)),
        ..Default::default()
    });
    server.set_pending_mode::<InlayHintRequest>(true);
    server.set_pending_mode::<FoldingRangeRequest>(true);
    server.set_pending_mode::<DocumentHighlightRequest>(true);
}

/// How many requests for hints, folds and highlights wait for an answer.
fn unanswered(server: &stoat::host::FakeLsp) -> [usize; 3] {
    [
        InlayHintRequest::METHOD,
        FoldingRangeRequest::METHOD,
        DocumentHighlightRequest::METHOD,
    ]
    .map(|method| server.pending_count(method))
}

/// Answer the requests of [`asking_from_main_rs`] with a hint, a fold and the
/// two `foo`.
fn answer_all(h: &mut TestHarness, server: &stoat::host::FakeLsp) {
    use lsp_types::{Position, Range};
    let (_, hints) = server
        .take_pending::<InlayHintRequest>()
        .expect("a request for hints");
    let (_, folds) = server
        .take_pending::<FoldingRangeRequest>()
        .expect("a request for folds");
    let (_, highlights) = server
        .take_pending::<DocumentHighlightRequest>()
        .expect("a request for highlights");

    let fold = FoldingRange {
        end_line: 1,
        ..Default::default()
    };
    let foos = [0, 8].map(|col| DocumentHighlight {
        range: Range::new(Position::new(0, col), Position::new(0, col + 3)),
        kind: None,
    });
    hints
        .send(Some(vec![type_hint(0, 3, ": u32")]))
        .expect("an open request");
    folds.send(Some(vec![fold])).expect("an open request");
    highlights
        .send(Some(foos.to_vec()))
        .expect("an open request");
    h.settle();
}

/// How many hints, folds and highlights the editor `id` holds.
fn marks(h: &mut TestHarness, id: stoat::editor_state::EditorId) -> [usize; 3] {
    let editor = h
        .stoat
        .active_workspace_mut()
        .editors
        .get_mut(id)
        .expect("editor");
    let snapshot = editor.display_map.snapshot();
    let lit = HighlightKey::layer(HighlightLayer::DocumentHighlightRead);
    [
        editor.hint_inlay_ids.len(),
        snapshot.crease_snapshot().creases().count(),
        snapshot
            .text_highlights()
            .get(&lit)
            .map_or(0, |ranges| ranges.1.len()),
    ]
}

/// A click or a request from outside moves the focus with no chord, so the pane
/// stays in normal mode and every request in flight.
///
/// Nothing asks again once `main.rs` has the focus back, because its text and
/// its cursor are where they were.
#[test]
fn an_answer_reaches_the_pane_that_asked_for_it() {
    let (mut h, server) = asking_from_main_rs();
    let asker = focused_editor_id(&h);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusRight);
    h.stoat.drive_background();
    answer_all(&mut h, &server);

    assert_eq!(marks(&mut h, asker), [1, 1, 2]);
}

/// A reload changes the text of a pane without the focus. Hints and highlights
/// arrive as offsets of the text that was asked about, and folds are anchored in
/// it.
#[test]
fn an_answer_about_an_older_text_is_asked_for_again() {
    let (mut h, server) = asking_from_main_rs();
    let (asker, buffer) = h.stoat.focused_editor_ids().expect("an editor");

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusRight);
    let text = h.stoat.active_workspace().buffers.get(buffer);
    text.expect("a buffer")
        .write()
        .expect("poisoned")
        .edit(0..0, "// c\n");
    answer_all(&mut h, &server);
    let landed = marks(&mut h, asker);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusLeft);
    h.stoat.drive_background();
    h.advance_clock(Duration::from_millis(600));

    assert_eq!((landed, unanswered(&server)), ([0, 1, 0], [1, 1, 1]));
}

/// A closed file leaves an empty text in the editor that showed it.
#[test]
fn an_answer_about_a_closed_file_is_dropped() {
    let (mut h, server) = asking_from_main_rs();
    let (asker, buffer) = h.stoat.focused_editor_ids().expect("an editor");

    buffer_lifecycle::close_buffer_by_id(&mut h.stoat, buffer);
    answer_all(&mut h, &server);

    assert_eq!(marks(&mut h, asker), [0, 0, 0]);
}

/// A prompt takes the keys, and the file under it stays as it was. The server
/// here answers for every language, and so for the text of the prompt too.
#[test]
fn a_prompt_over_a_file_asks_for_nothing_again() {
    let mut h = TestHarness::with_size(80, 12);
    let server = h.fake_lsp().clone();
    hold_answers(&server);
    let root = seed(&mut h, &[("main.rs", "foo bar foo\n")]);
    open_buffer(&mut h, root.join("main.rs"));
    h.capture("prime");
    h.type_keys("space l h");
    h.advance_clock(Duration::from_millis(600));
    let asked = unanswered(&server);

    h.type_keys(":");
    h.advance_clock(Duration::from_millis(600));

    assert_eq!([asked, unanswered(&server)], [[1, 1, 1]; 2]);
}

#[test]
fn an_inlay_request_starts_below_a_deleted_block_on_the_top_row() {
    use std::sync::Arc;
    use stoat::{diff_map::DiffMap, host::OffsetEncoding};
    use stoat_language::structural_diff;

    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "a\nb\nc\n")]);
    open_buffer(&mut h, root.join("a.rs"));

    let buffer_id = stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .buffer_id;
    let (base, text) = ("a\nd1\nd2\nd3\nb\nc\n", "a\nb\nc\n");
    h.stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer")
        .write()
        .expect("poisoned")
        .diff_map = Some(DiffMap::from_structural_changes(
        structural_diff::diff(base, text),
        Arc::new(base.to_string()),
        text,
    ));

    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.set_diff_view(true);
    editor.scroll_row = 1;
    editor.viewport_rows = Some(5);

    let range =
        stoat::action_handlers::lsp::build_inlay_hint_request(&mut h.stoat, OffsetEncoding::Utf8)
            .expect("the focused editor builds a request")
            .params
            .range;
    assert_eq!(
        (range.start.line, range.end.line),
        (1, 3),
        "the range starts on the first buffer row below the deleted lines",
    );
}

/// A hint request takes one range, so under shown ranges it spans them all,
/// from the least start to the greatest end, whatever order they show in.
#[test]
fn an_inlay_request_under_shown_ranges_spans_all_of_them() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(
        &mut h,
        &[("a.rs", "zero\none\ntwo\nthree\nfour\nfive\nsix")],
    );
    open_buffer(&mut h, root.join("a.rs"));

    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let shown = [(19, 29), (0, 9)].map(|(start, end)| ShownRange {
        range: start..end,
        label_above: None,
    });
    editor.display_map.set_shown_ranges(shown.into(), None);
    editor.viewport_rows = Some(4);

    let range =
        stoat::action_handlers::lsp::build_inlay_hint_request(&mut h.stoat, OffsetEncoding::Utf8)
            .expect("the focused editor builds a request")
            .params
            .range;
    assert_eq!(
        (
            range.start.line,
            range.start.character,
            range.end.line,
            range.end.character
        ),
        (0, 0, 6, 0),
        "from the start of zero, shown last, to past the newline of five, shown first",
    );
}

fn tree_sitter_token_count(h: &mut TestHarness) -> usize {
    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let snapshot = editor.display_map.snapshot();
    snapshot
        .semantic_token_highlights()
        .values()
        .map(|channel| channel.len())
        .sum()
}

#[test]
fn switching_back_keeps_tree_sitter_highlights_on_first_frame() {
    let mut h = TestHarness::with_size(24, 4);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n"), ("b.rs", "fn b() {}\n")]);

    // A render cycle drives the parse so A's tokens land in the registry and
    // on its editor.
    open_buffer(&mut h, root.join("a.rs"));
    h.snapshot();
    assert!(tree_sitter_token_count(&mut h) > 0, "file A parses on open");

    open_buffer(&mut h, root.join("b.rs"));
    h.snapshot();

    // Switch back to A with no render or parse cycle in between. The parse
    // pipeline skips a version-current buffer, so the fresh editor is styled
    // only if it was seeded from the registry's retained tokens.
    stoat::action_handlers::dispatch(
        &mut h.stoat,
        &OpenFile {
            path: root.join("a.rs"),
        },
    );
    assert!(
        tree_sitter_token_count(&mut h) > 0,
        "re-shown buffer is styled on the first frame after switch-back"
    );
}

#[test]
fn a_same_file_jump_glides_while_a_cross_file_jump_snaps() {
    use stoat::editor_state::ScrollGlide;

    let mut h = TestHarness::with_size(40, 12);
    let long: String = (0..200).map(|i| format!("line {i:03}\n")).collect();
    let root = seed(&mut h, &[("a.rs", long.as_str()), ("b.rs", long.as_str())]);
    stoat::action_handlers::dispatch(
        &mut h.stoat,
        &OpenFile {
            path: root.join("a.rs"),
        },
    );
    h.settle();
    {
        let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.viewport_rows = Some(10);
        editor.scroll_glide = ScrollGlide::None;
    }

    stoat::action_handlers::lsp::apply_jump(&mut h.stoat, &root.join("a.rs"), long.len(), None);
    {
        let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        assert!(
            editor.scroll_row > 20,
            "the view followed the cursor down the file"
        );
        assert_eq!(
            editor.scroll_glide,
            ScrollGlide::Page,
            "a same-file jump glides from where the view was"
        );
        editor.scroll_glide = ScrollGlide::None;
    }

    stoat::action_handlers::lsp::apply_jump(&mut h.stoat, &root.join("b.rs"), long.len(), None);
    h.settle();
    // A cross-file jump lands at the paint, against the rows the paint measures.
    h.snapshot();
    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    assert!(
        editor.scroll_row > 20,
        "the cursor is still pulled into view across files"
    );
    assert_eq!(
        editor.scroll_glide,
        ScrollGlide::None,
        "a fresh editor has no origin to glide from, so it snaps"
    );
}

/// A jump with no block lands its cursor on the middle row, in the same file
/// at once and in another file at the paint that shows it.
#[test]
fn an_lsp_jump_lands_the_cursor_centered_in_either_file() {
    let mut h = TestHarness::with_size(40, 12);
    let long: String = (0..200).map(|i| format!("line {i:03}\n")).collect();
    let root = seed(&mut h, &[("a.rs", long.as_str()), ("b.rs", long.as_str())]);
    stoat::action_handlers::dispatch(
        &mut h.stoat,
        &OpenFile {
            path: root.join("a.rs"),
        },
    );
    h.settle();
    h.snapshot();
    let row_150 = 150 * "line 000\n".len();
    let top_and_center = |h: &mut TestHarness| {
        let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        let viewport = editor.viewport_rows.expect("a painted view");
        (editor.scroll_row, 150 - (viewport - 1) / 2)
    };

    stoat::action_handlers::lsp::apply_jump(&mut h.stoat, &root.join("a.rs"), row_150, None);
    let same = top_and_center(&mut h);
    stoat::action_handlers::lsp::apply_jump(&mut h.stoat, &root.join("b.rs"), row_150, None);
    h.settle();
    h.snapshot();
    let other = top_and_center(&mut h);
    assert_eq!([same.0, other.0], [same.1, other.1]);
}
