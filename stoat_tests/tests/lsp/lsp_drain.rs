use lsp_types::{
    DiagnosticOptions, DiagnosticServerCapabilities, FoldingRangeProviderCapability, GlobPattern,
    MessageType, NumberOrString, SemanticTokensFullOptions, SemanticTokensOptions,
    ServerCapabilities, Unregistration, UnregistrationParams,
    notification::{DidChangeWatchedFiles, Notification},
    request::{FoldingRangeRequest, SemanticTokensFullRequest},
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use stoat::{
    app::{PendingSpawn, SpawnScope, Stoat},
    buffer_registry::ReadOnly,
    host::{FakeLsp, LspHost, LspNotification, lsp::IncomingRequest},
    lsp::drain::{
        drain_host_notifications, drain_lsp_incoming_requests, install_pending_lsp_host,
        reopen_buffers,
    },
    test_fixture::{self, diag, full_report, open_buffer, seed},
    test_harness::{TestHarness, draw_type_at_full_cell},
};
use stoat_config::Settings;

/// The text of `a.rs` as [`edited_with_only_a_up`] opens it.
const OPENED: &str = "fn a() {}\n";
/// The text of `a.rs` after the edit [`edited_with_only_a_up`] makes.
const EDITED: &str = "// x\nfn a() {}\n";

/// A server start or a restore reopens every covered buffer, and a
/// compressed one stays out, as its open left it out.
#[test]
fn reopening_leaves_a_compressed_buffer_closed() {
    let mut h = TestHarness::default();
    let buffers = &mut h.stoat.active_workspace_mut().buffers;
    let (plain, _) = buffers.open(Path::new("/w/a.rs"), "fn a() {}\n");
    let (packed, _) = buffers.open(Path::new("/w/b.rs.gz"), "fn b() {}\n");
    buffers.set_read_only(packed, Some(ReadOnly::Compressed));

    reopen_buffers(&mut h.stoat, None);

    assert_eq!(
        (
            h.stoat.lsp_opened.contains(&plain),
            h.stoat.lsp_opened.contains(&packed)
        ),
        (true, false)
    );
}

#[test]
fn show_message_is_attributed_to_its_server() {
    use lsp_types::MessageType;
    use stoat::host::{FakeLsp, LspHost, LspNotification};
    let mut h = TestHarness::default();
    let fake = Arc::new(FakeLsp::new());
    fake.push_notification(LspNotification::ShowMessage {
        typ: MessageType::ERROR,
        message: "workspace load failed".to_string(),
    });
    let host: Arc<dyn LspHost> = fake;

    drain_host_notifications(&mut h.stoat, "rust-analyzer", &host);

    assert_eq!(
        h.stoat.lsp_message.as_ref().map(|(_, m)| m.as_str()),
        Some("rust-analyzer: workspace load failed"),
    );
}

/// A server message of several paragraphs is stored as one line, since
/// every surface that shows it paints a single row of cells.
#[test]
fn a_multi_line_show_message_is_stored_as_one_line() {
    let mut h = TestHarness::default();
    let fake = Arc::new(FakeLsp::new());
    fake.push_notification(LspNotification::ShowMessage {
        typ: MessageType::ERROR,
        message: "failed to fetch workspace\n\nno Cargo.toml above the file".to_string(),
    });
    let host: Arc<dyn LspHost> = fake;

    drain_host_notifications(&mut h.stoat, "rust-analyzer", &host);

    assert_eq!(
        h.stoat.lsp_message.as_ref().map(|(_, m)| m.as_str()),
        Some("rust-analyzer: failed to fetch workspace no Cargo.toml above the file"),
    );
}

#[test]
fn lsp_spawn_failure_surfaces_in_message_row() {
    draw_type_at_full_cell();
    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let mut stoat = Stoat::new(scheduler.executor(), Settings::default(), PathBuf::new());
    stoat
        .pending_lsp_host
        .lock()
        .expect("pending lsp host mutex")
        .push(PendingSpawn {
            server: "rust-analyzer".to_string(),
            scope: SpawnScope::Language("rust".to_string()),
            result: Err("rust-analyzer: NotFound".to_string()),
        });

    install_pending_lsp_host(&mut stoat);

    assert_eq!(
        stoat.pending_message.as_deref(),
        Some("lsp: rust-analyzer: NotFound")
    );
    assert!(
        stoat::lsp::hosts::lsp_host(&stoat).is_noop(),
        "the placeholder stays after a spawn failure"
    );
}

/// The other requests about an open file go out at the end of a key press or
/// another event, and a reader who waits for the server makes none.
#[test]
fn a_server_that_comes_up_is_asked_about_the_open_file() {
    let mut h = TestHarness::with_size(40, 6);
    let root = seed(&mut h, &[("main.rs", "fn main() {\n}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());

    let server = Arc::new(FakeLsp::new());
    server.set_capabilities(ServerCapabilities {
        diagnostic_provider: Some(DiagnosticServerCapabilities::Options(
            DiagnosticOptions::default(),
        )),
        semantic_tokens_provider: Some(
            SemanticTokensOptions {
                full: Some(SemanticTokensFullOptions::Bool(true)),
                ..Default::default()
            }
            .into(),
        ),
        folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
        ..Default::default()
    });
    server.set_document_diagnostic(
        path.to_str().expect("utf-8 path"),
        full_report(vec![diag(0, 3, "unused")], "rev-1"),
    );
    server.set_pending_mode::<SemanticTokensFullRequest>(true);
    server.set_pending_mode::<FoldingRangeRequest>(true);

    let ready = PendingSpawn {
        server: "rust-analyzer".to_string(),
        scope: SpawnScope::Language("rust".to_string()),
        result: Ok(server.clone()),
    };
    let parked = h.stoat.pending_lsp_host.clone();
    parked.lock().expect("pending lsp host mutex").push(ready);
    h.settle();
    h.advance_clock(Duration::from_millis(550));

    let found = h.stoat.diagnostics.get(&path).iter();
    assert_eq!(
        found.map(|diag| &diag.message).collect::<Vec<_>>(),
        ["unused"]
    );
    assert_eq!(
        [
            "textDocument/semanticTokens/full",
            "textDocument/foldingRange"
        ]
        .map(|method| server.pending_count(method)),
        [1, 1]
    );
}

#[test]
fn lsp_ready_host_installs_without_a_message() {
    draw_type_at_full_cell();
    let scheduler = Arc::new(stoat_scheduler::TestScheduler::new());
    let mut stoat = Stoat::new(scheduler.executor(), Settings::default(), PathBuf::new());
    let host: Arc<dyn LspHost> = Arc::new(FakeLsp::new());
    stoat
        .pending_lsp_host
        .lock()
        .expect("pending lsp host mutex")
        .push(PendingSpawn {
            server: "rust-analyzer".to_string(),
            scope: SpawnScope::Language("rust".to_string()),
            result: Ok(host),
        });

    install_pending_lsp_host(&mut stoat);

    assert!(
        !stoat::lsp::hosts::lsp_host(&stoat).is_noop(),
        "a ready host replaces the placeholder"
    );
    assert_eq!(
        stoat.pending_message, None,
        "a successful install shows no message"
    );
}

/// A server that comes up beside one already holding a buffer opens that
/// buffer on itself alone, at the text and version the first one holds. A
/// second didOpen to the first server, with no didClose between, restarts
/// its document version.
#[test]
fn a_second_server_opens_a_held_buffer_on_itself_alone() {
    use std::time::Duration;
    let mut h = TestHarness::default();
    let (a, b) = edited_with_only_a_up(&mut h);
    h.advance_clock(Duration::from_millis(60));

    install_b(&mut h, &b);

    assert_eq!(
        (opens(&a), opens(&b)),
        (vec![(OPENED.to_string(), 0)], vec![(EDITED.to_string(), 1)]),
    );
}

/// An edit still in its debounce at the install was armed for `a` alone.
/// The install replaces it with one change for both servers, measured from
/// the text `b` opened with.
#[test]
fn a_second_server_gets_the_change_pending_at_its_install() {
    use std::time::Duration;
    let mut h = TestHarness::default();
    let (a, b) = edited_with_only_a_up(&mut h);

    install_b(&mut h, &b);
    h.advance_clock(Duration::from_millis(60));

    assert_eq!(
        (opens(&b), changes(&a), changes(&b)),
        (
            vec![(OPENED.to_string(), 1)],
            vec![(2, EDITED.to_string())],
            vec![(2, EDITED.to_string())],
        ),
    );
}

/// Two full-sync rust servers `a` and `b`, with only `a` up and `a.rs` open
/// and edited. The edit's change waits in its debounce.
fn edited_with_only_a_up(h: &mut TestHarness) -> (Arc<FakeLsp>, Arc<FakeLsp>) {
    use lsp_types::{ServerCapabilities, TextDocumentSyncCapability, TextDocumentSyncKind};
    use stoat::lsp::registry::ServerSelector;
    use stoat_action::OpenFile;

    let full_sync = || {
        let fake = Arc::new(FakeLsp::new());
        fake.set_capabilities(ServerCapabilities {
            text_document_sync: Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL)),
            ..Default::default()
        });
        fake
    };
    let (a, b) = (full_sync(), full_sync());
    h.stoat
        .settings
        .lsp_server_lists
        .insert("rust".into(), vec!["a".into(), "b".into()]);
    h.stoat.lsp_registry.insert("a".into(), a.clone());
    h.stoat
        .lsp_registry
        .set_selectors("rust".into(), vec![ServerSelector::all("a".into())]);

    let path = PathBuf::from("/ws/a.rs");
    h.fake_fs().insert_file(&path, OPENED.as_bytes());
    stoat::action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    h.edit_focused(0..0, "// x\n");
    stoat::lsp::sync::notify_buffer_changes_pending(&mut h.stoat);
    (a, b)
}

/// Install `b` as a ready rust server, and let what it sends go out.
fn install_b(h: &mut TestHarness, b: &Arc<FakeLsp>) {
    h.stoat
        .pending_lsp_host
        .lock()
        .expect("pending lsp host mutex")
        .push(PendingSpawn {
            server: "b".to_string(),
            scope: SpawnScope::Language("rust".to_string()),
            result: Ok(b.clone()),
        });
    install_pending_lsp_host(&mut h.stoat);
    h.settle();
}

/// The text and version of every didOpen `fake` saw.
fn opens(fake: &FakeLsp) -> Vec<(String, i32)> {
    fake.observed_opens()
        .into_iter()
        .map(|open| (open.text_document.text, open.text_document.version))
        .collect()
}

/// The version and full text of every didChange `fake` saw.
fn changes(fake: &FakeLsp) -> Vec<(i32, String)> {
    fake.observed_changes()
        .into_iter()
        .flat_map(|change| {
            let version = change.text_document.version;
            change
                .content_changes
                .into_iter()
                .map(move |event| (version, event.text))
        })
        .collect()
}

#[test]
fn diagnostics_notification_with_non_file_uri_dropped() {
    use lsp_types::{Diagnostic, DiagnosticSeverity, Position, Range, Uri};
    use std::str::FromStr;
    use stoat::host::LspNotification;
    let mut h = TestHarness::default();
    let uri = Uri::from_str("https://example.com/a.rs").unwrap();
    let diag = Diagnostic {
        range: Range::new(Position::new(0, 0), Position::new(0, 5)),
        severity: Some(DiagnosticSeverity::ERROR),
        code: None,
        code_description: None,
        source: None,
        message: "ignored".into(),
        related_information: None,
        tags: None,
        data: None,
    };
    h.fake_lsp()
        .push_notification(LspNotification::Diagnostics {
            uri,
            diagnostics: vec![diag],
            version: None,
        });
    h.drain_lsp();
    let summary = h.stoat.diagnostics.summarize(Path::new("/ws/a.rs"));
    assert!(summary.is_empty());
}

#[test]
fn incoming_apply_edit_mutates_buffer_and_replies_applied() {
    use lsp_types::{
        ApplyWorkspaceEditParams, ApplyWorkspaceEditResponse, DocumentChanges, NumberOrString,
        OneOf, OptionalVersionedTextDocumentIdentifier, Position, Range, TextDocumentEdit,
        TextEdit, WorkspaceEdit,
    };
    use std::path::PathBuf;
    use stoat::host::lsp::IncomingRequest;

    let mut h = TestHarness::default();
    let path = PathBuf::from("/ws/a.rs");
    h.fake_fs().insert_file(&path, b"abcde\n");
    h.stoat
        .active_workspace_mut()
        .buffers
        .open(&path, "abcde\n");

    let uri = stoat::lsp::util::path_to_uri(&path).expect("uri");
    let edit = WorkspaceEdit {
        changes: None,
        document_changes: Some(DocumentChanges::Edits(vec![TextDocumentEdit {
            text_document: OptionalVersionedTextDocumentIdentifier { uri, version: None },
            edits: vec![OneOf::Left(TextEdit {
                range: Range::new(Position::new(0, 1), Position::new(0, 4)),
                new_text: "X".to_string(),
            })],
        }])),
        change_annotations: None,
    };
    let id = NumberOrString::Number(7);
    h.fake_lsp()
        .push_incoming_request(IncomingRequest::WorkspaceApplyEdit {
            id: id.clone(),
            params: ApplyWorkspaceEditParams { label: None, edit },
        });
    drain_lsp_incoming_requests(&mut h.stoat);
    h.settle();

    let buffer_id = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(&path)
        .expect("buffer");
    let text = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .unwrap()
        .read()
        .unwrap()
        .rope()
        .to_string();
    assert_eq!(text, "aXe\n");

    let applied = serde_json::to_value(ApplyWorkspaceEditResponse {
        applied: true,
        failure_reason: None,
        failed_change: None,
    })
    .unwrap();
    assert_eq!(h.fake_lsp().observed_replies(), vec![(id, Ok(applied))]);
}

/// A server's file watchers are held from its registration until its
/// unregistration. A second registration under one id replaces the first.
#[test]
fn file_watchers_are_held_until_unregistered() {
    let mut h = TestHarness::default();
    let rust_files = || {
        test_fixture::watched_files_registration("w1", GlobPattern::String("**/*.rs".into()), None)
    };
    test_fixture::register_capability(&mut h, rust_files());
    test_fixture::register_capability(&mut h, rust_files());

    let held: Vec<(&str, Vec<&str>)> = h
        .stoat
        .lsp_file_watchers
        .iter()
        .map(|(server, watchers)| {
            let ids = watchers
                .registrations
                .iter()
                .map(|registration| registration.id.as_str())
                .collect();
            (server.as_str(), ids)
        })
        .collect();
    assert_eq!(held, [("default", vec!["w1"])]);

    h.fake_lsp()
        .push_incoming_request(IncomingRequest::UnregisterCapability {
            id: NumberOrString::Number(2),
            params: UnregistrationParams {
                unregisterations: vec![Unregistration {
                    id: "w1".into(),
                    method: DidChangeWatchedFiles::METHOD.into(),
                }],
            },
        });
    drain_lsp_incoming_requests(&mut h.stoat);

    assert!(
        h.stoat.lsp_file_watchers.is_empty(),
        "the last unregistration drops the server's entry"
    );
}

#[test]
fn incoming_configuration_replies_null_per_item() {
    use lsp_types::{ConfigurationItem, ConfigurationParams, NumberOrString};
    use stoat::host::lsp::IncomingRequest;

    let mut h = TestHarness::default();
    let id = NumberOrString::Number(8);
    let item = |section: &str| ConfigurationItem {
        scope_uri: None,
        section: Some(section.to_string()),
    };
    h.fake_lsp()
        .push_incoming_request(IncomingRequest::WorkspaceConfiguration {
            id: id.clone(),
            params: ConfigurationParams {
                items: vec![item("a"), item("b")],
            },
        });
    drain_lsp_incoming_requests(&mut h.stoat);
    h.settle();

    let nulls = serde_json::Value::Array(vec![serde_json::Value::Null; 2]);
    assert_eq!(h.fake_lsp().observed_replies(), vec![(id, Ok(nulls))]);
}

#[test]
fn incoming_unknown_request_replies_method_not_found() {
    use lsp_types::NumberOrString;
    use stoat::host::lsp::{IncomingRequest, LspResponseError};

    let mut h = TestHarness::default();
    let id = NumberOrString::Number(9);
    h.fake_lsp()
        .push_incoming_request(IncomingRequest::Unknown {
            id: id.clone(),
            method: "experimental/foo".to_string(),
            params: serde_json::Value::Null,
        });
    drain_lsp_incoming_requests(&mut h.stoat);
    h.settle();

    assert_eq!(
        h.fake_lsp().observed_replies(),
        vec![(
            id,
            Err(LspResponseError {
                code: -32601,
                message: "method not found".to_string(),
                data: None,
            }),
        )],
    );
}
