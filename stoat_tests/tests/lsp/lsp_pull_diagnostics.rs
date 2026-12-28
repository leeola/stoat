use futures::channel::oneshot;
use lsp_types::{
    DiagnosticOptions, DiagnosticServerCapabilities, DocumentDiagnosticReport,
    DocumentDiagnosticReportResult, NumberOrString, OneOf, Position, PositionEncodingKind,
    ServerCapabilities, TextDocumentSyncKind, TextEdit,
    error_codes::{REQUEST_FAILED, SERVER_CANCELLED},
    request::DocumentDiagnosticRequest,
};
use serde_json::{Value, json};
use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use stoat::{
    EventLoop, action_handlers,
    agent_ipc::AgentControl,
    app,
    buffer_lifecycle::OPEN_SYNC_MAX_BYTES,
    host::{
        FakeLsp, LspHost, LspNotification, OffsetEncoding,
        lsp::{IncomingRequest, LspResponseError},
    },
    lsp::{
        pull_diagnostics::{
            PullDiagnosticsOutcome, apply_pull_diagnostics, pump_lsp_pull_diagnostics,
        },
        registry::ServerSelector,
        util,
    },
    test_fixture::{diag, full_report, install_two_servers, open_buffer, seed},
    test_harness::TestHarness,
};
use stoat_action::{CloseBuffer, Format};

fn enable_pull_diagnostics(h: &TestHarness) {
    h.fake_lsp().set_capabilities(pull_capabilities(false));
}

/// What a server that answers pulls advertises, and whether an edit in one file
/// can change its answer about another.
fn pull_capabilities(inter_file_dependencies: bool) -> ServerCapabilities {
    ServerCapabilities {
        diagnostic_provider: Some(DiagnosticServerCapabilities::Options(DiagnosticOptions {
            inter_file_dependencies,
            ..Default::default()
        })),
        ..Default::default()
    }
}

fn unchanged_report(result_id: &str) -> DocumentDiagnosticReportResult {
    use lsp_types::{RelatedUnchangedDocumentDiagnosticReport, UnchangedDocumentDiagnosticReport};
    DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Unchanged(
        RelatedUnchangedDocumentDiagnosticReport {
            related_documents: None,
            unchanged_document_diagnostic_report: UnchangedDocumentDiagnosticReport {
                result_id: result_id.to_string(),
            },
        },
    ))
}

/// A pull that lands after a pump polled it asks for the pass that applies
/// it.
///
/// A pull's own task asks for a pass before it stores its reply, and that
/// ask sometimes goes to the pump that finds the pull still running. The
/// pull here asks for nothing itself, so only the pump's poll asks again.
#[test]
fn a_pull_polled_before_it_lands_asks_for_the_pass_that_applies_it() {
    let mut h = TestHarness::with_size(80, 24);
    let id = h.stoat.focused_editor_ids().expect("editor").1;
    let (tx, rx) = oneshot::channel();
    let task = h
        .stoat
        .executor
        .spawn(async move { rx.await.ok().flatten() });
    h.stoat
        .pending_pull_diagnostics
        .insert((id, "default".into()), task);
    assert!(
        !pump_lsp_pull_diagnostics(&mut h.stoat),
        "the pump finds the pull still running",
    );

    assert!(tx.send(None).is_ok(), "the pull awaits its reply");
    let asked = h.wakes_when_parked(h.stoat.redraw_notify.clone());
    assert_eq!(
        (asked, pump_lsp_pull_diagnostics(&mut h.stoat)),
        (true, true),
        "the landed pull asks for a pass, and that pass's pump applies it",
    );
}

#[test]
fn pull_diagnostics_on_open_renders() {
    let mut h = TestHarness::with_size(80, 24);
    enable_pull_diagnostics(&h);
    let root = seed(&mut h, &[("main.rs", "let x = 1\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_document_diagnostic(
        path.to_str().unwrap(),
        full_report(vec![diag(0, 4, "unused")], "rev-1"),
    );
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(350));
    assert_eq!(h.stoat.diagnostics.get(&path).len(), 1);
    assert_eq!(h.stoat.diagnostics.get(&path)[0].message, "unused");
}

#[test]
fn pull_diagnostics_unchanged_keeps_set() {
    let mut h = TestHarness::with_size(80, 24);
    enable_pull_diagnostics(&h);
    let root = seed(&mut h, &[("main.rs", "let x = 1\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    let p = path.to_str().unwrap();
    h.fake_lsp()
        .set_document_diagnostic(p, full_report(vec![diag(0, 4, "unused")], "rev-1"));
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(350));
    assert_eq!(h.stoat.diagnostics.get(&path).len(), 1);

    h.fake_lsp()
        .set_document_diagnostic(p, unchanged_report("rev-1"));
    h.edit_focused(0..0, "// c\n");
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(350));
    assert_eq!(h.stoat.diagnostics.get(&path).len(), 1);
    assert_eq!(h.stoat.diagnostics.get(&path)[0].message, "unused");
}

/// Open `main.rs` with one error that its server published, as rust-analyzer
/// does after a cargo check, and one that it answered a pull with.
fn open_over_a_check(h: &mut TestHarness) -> PathBuf {
    enable_pull_diagnostics(h);
    let root = seed(h, &[("main.rs", "let x = 1\n")]);
    let path = root.join("main.rs");
    open_buffer(h, path.clone());
    h.fake_lsp()
        .push_notification(LspNotification::Diagnostics {
            uri: util::path_to_uri(&path).expect("file uri"),
            diagnostics: vec![diag(0, 0, "check")],
            version: None,
        });
    h.fake_lsp().set_document_diagnostic(
        path.to_str().expect("utf-8 path"),
        full_report(vec![diag(0, 4, "native")], "rev-1"),
    );
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(350));
    path
}

fn messages(h: &TestHarness, path: &Path) -> Vec<String> {
    let shown = h.stoat.diagnostics.get(path);
    shown.iter().map(|diag| diag.message.clone()).collect()
}

#[test]
fn a_pull_leaves_what_the_server_published() {
    let mut h = TestHarness::with_size(80, 24);
    let path = open_over_a_check(&mut h);
    assert_eq!(messages(&h, &path), ["check", "native"]);
}

/// Closing the file and leaving its workspace both close the document, and a
/// server answers no pull for a closed one.
#[test]
fn a_closed_document_loses_its_pulled_diagnostics() {
    let after = |action: &str| {
        let mut h = TestHarness::with_size(80, 24);
        let path = open_over_a_check(&mut h);
        h.type_action(action);
        messages(&h, &path)
    };
    assert_eq!(
        [after("CloseBuffer()"), after("NewWorkspace()")],
        [["check"], ["check"]]
    );
}

/// Have `server` say that its answers to a pull are out of date, with no key
/// pressed.
fn ask_for_refresh(h: &mut TestHarness, server: &FakeLsp) {
    server.push_incoming_request(IncomingRequest::DiagnosticRefresh {
        id: NumberOrString::Number(9),
    });
    h.stoat.drive_background();
}

/// A server that has loaded its project, or has checked it, finds other faults
/// in the same text.
#[test]
fn a_refresh_pulls_again_without_a_key() {
    let mut h = TestHarness::with_size(80, 24);
    let path = open_over_a_check(&mut h);
    let server = h.fake_lsp().clone();
    server.set_document_diagnostic(
        path.to_str().expect("utf-8 path"),
        full_report(vec![diag(0, 4, "loaded")], "rev-2"),
    );

    ask_for_refresh(&mut h, &server);
    let asked = messages(&h, &path);
    h.advance_clock(Duration::from_millis(350));

    assert_eq!(
        [asked, messages(&h, &path)],
        [["check", "native"], ["check", "loaded"]]
    );
    assert_eq!(
        server.observed_replies(),
        [(NumberOrString::Number(9), Ok(Value::Null))]
    );
}

/// rust-analyzer cancels a pull when more of the project loads under it, and the
/// answer after that is the first with a fault in it.
#[test]
fn a_server_that_cancels_a_pull_is_asked_again() {
    let shown_after = |code, data: Option<Value>| {
        let mut h = TestHarness::with_size(80, 24);
        enable_pull_diagnostics(&h);
        let path = seed(&mut h, &[("main.rs", "let x = 1\n")]).join("main.rs");
        let server = h.fake_lsp().clone();
        server.set_document_diagnostic(
            path.to_str().expect("utf-8 path"),
            full_report(vec![diag(0, 4, "native")], "rev-1"),
        );
        let refusal = LspResponseError {
            code,
            message: "refused".to_string(),
            data,
        };
        server.refuse_next_request("textDocument/diagnostic", refusal);

        open_buffer(&mut h, path.clone());
        h.type_keys("escape");
        [350, 550].map(|wait| {
            h.advance_clock(Duration::from_millis(wait));
            messages(&h, &path).len()
        })
    };

    let retrigger = |wanted: bool| Some(json!({"retriggerRequest": wanted}));
    assert_eq!(
        [
            shown_after(SERVER_CANCELLED, retrigger(true)),
            shown_after(SERVER_CANCELLED, None),
            shown_after(SERVER_CANCELLED, retrigger(false)),
            shown_after(REQUEST_FAILED, None),
        ],
        [[0, 1], [0, 1], [0, 0], [0, 0]]
    );
}

/// Run the background pass of a frame with no event before it, and wait out the
/// pulls it asks for.
fn run_a_frame(h: &mut TestHarness) {
    h.stoat.drive_background();
    h.advance_clock(Duration::from_millis(350));
}

/// The answer to a format changes the text after the key that asked for it.
#[test]
fn an_edit_that_lands_after_its_key_reaches_the_server() {
    let mut h = TestHarness::with_size(80, 24);
    let path = open_over_a_check(&mut h);
    let file = path.to_str().expect("utf-8 path");
    let server = h.fake_lsp().clone();
    server.set_capabilities(ServerCapabilities {
        document_formatting_provider: Some(OneOf::Left(true)),
        ..pull_capabilities(false)
    });
    server.set_text_document_sync(TextDocumentSyncKind::FULL);
    let end = Position::new(0, 9);
    let edit = TextEdit::new(lsp_types::Range::new(end, end), ";".to_string());
    server.set_formatting(file, vec![edit]);
    server.set_document_diagnostic(file, full_report(vec![], "rev-2"));

    action_handlers::dispatch(&mut h.stoat, &Format);
    h.settle();
    run_a_frame(&mut h);

    let told = server.observed_changes();
    let texts: Vec<&str> = told
        .iter()
        .map(|change| change.content_changes[0].text.as_str())
        .collect();
    assert_eq!(texts, ["let x = 1;\n"]);
    assert_eq!(messages(&h, &path), ["check"]);
}

/// A request of `stoat api` and a background read each open a file with no key
/// pressed after it.
#[test]
fn a_file_that_opens_between_two_events_is_asked_about() {
    let long = "x\n".repeat(OPEN_SYNC_MAX_BYTES as usize / 2 + 1);
    let open = |by_request: bool| {
        let mut h = TestHarness::with_size(80, 24);
        enable_pull_diagnostics(&h);
        let text = if by_request { "let x = 1\n" } else { &long };
        let path = seed(&mut h, &[("main.rs", text)]).join("main.rs");
        h.fake_lsp().set_document_diagnostic(
            path.to_str().expect("utf-8 path"),
            full_report(vec![diag(0, 0, "native")], "rev-1"),
        );

        if by_request {
            let request = AgentControl::Open {
                uid: h.stoat.active_workspace().uid(),
                client: 0,
                term: None,
                paths: vec![path.clone()],
                split: false,
                hold: None,
                done: tokio::sync::oneshot::channel().0,
            };
            h.stoat.handle_agent_control(request);
        } else {
            open_buffer(&mut h, path.clone());
        }
        run_a_frame(&mut h);
        messages(&h, &path)
    };
    assert_eq!([open(true), open(false)], [["native"], ["native"]]);
}

/// The pull outlives the buffer. A close drops the path's pulled diagnostics,
/// and a set applied after it would show a file nobody has open.
#[test]
fn a_pull_answer_for_a_closed_buffer_lands_nowhere() {
    let mut h = TestHarness::with_size(80, 24);
    enable_pull_diagnostics(&h);
    let root = seed(&mut h, &[("main.rs", "let x = 1\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    let id = app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;

    let outcome = |message: &str| {
        Some(PullDiagnosticsOutcome::Full {
            path: path.clone(),
            diagnostics: vec![diag(0, 4, message)],
            encoding: OffsetEncoding::Utf16,
            result_id: Some(String::from("rev-1")),
        })
    };
    let source = (id, String::from("default"));
    apply_pull_diagnostics(&mut h.stoat, source.clone(), outcome("unused"));
    assert_eq!(h.stoat.diagnostics.get(&path).len(), 1, "the open buffer");

    action_handlers::dispatch(&mut h.stoat, &CloseBuffer);
    apply_pull_diagnostics(&mut h.stoat, source, outcome("stale"));

    let held = messages(&h, &path);
    assert!(held.is_empty(), "a closed file should show none: {held:?}");
    assert!(h.stoat.pull_diagnostic_result_ids.is_empty(), "result ids");
}

/// `main.rs` open beside two servers that each found a fault in its `x`. The
/// second one counts columns in bytes.
fn open_beside_two_servers(h: &mut TestHarness) -> (PathBuf, [Arc<FakeLsp>; 2]) {
    enable_pull_diagnostics(h);
    let mut capabilities = (*h.fake_lsp().capabilities()).clone();
    let (primary, secondary) = install_two_servers(h, capabilities.clone());
    capabilities.position_encoding = Some(PositionEncodingKind::UTF8);
    secondary.set_capabilities(capabilities);

    let root = seed(h, &[("main.rs", "let \u{e9} = x;\n")]);
    let path = root.join("main.rs");
    let name = path.to_str().expect("utf-8 path");
    primary.set_document_diagnostic(name, full_report(vec![diag(0, 8, "missing")], "primary-1"));
    secondary.set_document_diagnostic(name, full_report(vec![diag(0, 9, "typo")], "secondary-1"));

    open_buffer(h, path.clone());
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(350));
    (path, [primary, secondary])
}

/// A linter beside the server of a language has faults of its own to report,
/// at columns it counts its own way.
#[test]
fn every_server_that_answers_pulls_is_asked() {
    let mut h = TestHarness::with_size(80, 24);
    let (path, _) = open_beside_two_servers(&mut h);

    let buffers = &h.stoat.active_workspace().buffers;
    let buffer = buffers.id_for_path(&path).and_then(|id| buffers.get(id));
    let buffer = buffer.expect("open buffer");
    let snapshot = &buffer.read().expect("buffer lock").snapshot;
    let shown: Vec<(&str, &str, Range<usize>)> = h
        .stoat
        .diagnostics
        .attributed(&path)
        .zip(h.stoat.diagnostics.spans(&path))
        .map(|((server, diag), span)| {
            let (start, end) = span.anchors.as_ref().expect("an anchored span");
            let range = snapshot.resolve_anchor(start)..snapshot.resolve_anchor(end);
            (server, diag.message.as_str(), range)
        })
        .collect();

    assert_eq!(
        shown,
        [("primary", "missing", 9..10), ("secondary", "typo", 9..10)]
    );
}

/// The trigger runs after every event, and most events leave the text alone.
#[test]
fn an_event_that_edits_nothing_pulls_nothing() {
    let mut h = TestHarness::with_size(80, 24);
    open_beside_two_servers(&mut h);
    h.type_keys("l");
    assert_eq!(h.stoat.pending_pull_diagnostics.len(), 0);
}

/// Two servers come up at different times, and a key in between has the first
/// one asked about the same text.
#[test]
fn a_server_that_comes_up_later_is_asked_too() {
    let mut h = TestHarness::with_size(80, 24);
    let (path, [_, secondary]) = open_beside_two_servers(&mut h);
    let later = Arc::new(FakeLsp::new());
    later.set_capabilities((*secondary.capabilities()).clone());
    later.set_document_diagnostic(
        path.to_str().expect("utf-8 path"),
        full_report(vec![diag(0, 0, "late")], "later-1"),
    );
    h.stoat.lsp_registry.insert("later".into(), later);
    h.stoat
        .lsp_registry
        .push_selector("rust", ServerSelector::all("later".into()));

    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(350));
    let shown = h.stoat.diagnostics.get(&path).iter();
    assert_eq!(
        shown.map(|diag| &diag.message).collect::<Vec<_>>(),
        ["late", "missing", "typo"]
    );
}

/// A result id means something to the server that gave it and to no other.
#[test]
fn each_server_gets_its_own_result_id_back() {
    let mut h = TestHarness::with_size(80, 24);
    let (_, servers) = open_beside_two_servers(&mut h);
    for server in &servers {
        server.set_pending_mode::<DocumentDiagnosticRequest>(true);
    }
    h.edit_focused(0..0, "// c\n");
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(350));

    let sent = servers.map(|server| {
        let (params, _) = server
            .take_pending::<DocumentDiagnosticRequest>()
            .expect("a pull after the edit");
        params.previous_result_id
    });
    assert_eq!(
        sent,
        ["primary-1", "secondary-1"].map(|id| Some(id.to_string()))
    );
}

/// `caller.rs` and then `main.rs`, opened and pulled beside a server that looks
/// at one file at a time and a second one whose faults follow from several.
fn open_a_caller_and_its_function(h: &mut TestHarness) -> (PathBuf, [Arc<FakeLsp>; 2]) {
    let (primary, secondary) = install_two_servers(h, pull_capabilities(false));
    secondary.set_capabilities(pull_capabilities(true));
    let files = [
        ("caller.rs", "fn b() { a(); }\n"),
        ("main.rs", "fn a() {}\n"),
        ("other.rs", "fn c() {}\n"),
    ];
    let root = seed(h, &files);
    for name in ["caller.rs", "main.rs"] {
        open_buffer(h, root.join(name));
    }
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(350));
    (root, [primary, secondary])
}

/// Each pull under way, as the file it is about and the server it goes to.
fn pulls_under_way(h: &TestHarness) -> Vec<String> {
    let buffers = &h.stoat.active_workspace().buffers;
    let pulls = h.stoat.pending_pull_diagnostics.keys();
    let mut pulls: Vec<String> = pulls
        .map(|(id, server)| {
            let path = buffers.path_for(*id).expect("a file of its own");
            let name = path.file_name().expect("a file name");
            format!("{} {server}", name.display())
        })
        .collect();
    pulls.sort();
    pulls
}

/// An edit to a function can break its callers in other files, whose own text
/// stays the same.
#[test]
fn an_edit_pulls_for_the_files_that_depend_on_it() {
    let mut h = TestHarness::with_size(80, 24);
    open_a_caller_and_its_function(&mut h);
    h.edit_focused(0..0, "// c\n");
    h.type_keys("escape");
    assert_eq!(
        pulls_under_way(&h),
        [
            "caller.rs secondary",
            "main.rs primary",
            "main.rs secondary"
        ]
    );
}

/// A file opens with the text that its server has read from the disk, so
/// nothing changes for the files that depend on it.
#[test]
fn a_file_that_opens_pulls_for_itself_alone() {
    let mut h = TestHarness::with_size(80, 24);
    let (root, _) = open_a_caller_and_its_function(&mut h);
    open_buffer(&mut h, root.join("other.rs"));
    h.type_keys("escape");
    assert_eq!(
        pulls_under_way(&h),
        ["other.rs primary", "other.rs secondary"]
    );
}

/// Every open file has diagnostics, whether or not it has the focus.
#[test]
fn a_refresh_pulls_for_each_open_file_of_the_asking_server() {
    let mut h = TestHarness::with_size(80, 24);
    let (_, [_, secondary]) = open_a_caller_and_its_function(&mut h);
    ask_for_refresh(&mut h, &secondary);
    assert_eq!(
        pulls_under_way(&h),
        ["caller.rs secondary", "main.rs secondary"]
    );
}

/// Each key of a word restarts the wait, so a server is asked once about each
/// file however long the word is.
#[test]
fn a_burst_of_edits_pulls_once_for_each_file() {
    let mut h = TestHarness::with_size(80, 24);
    let (_, [_, secondary]) = open_a_caller_and_its_function(&mut h);
    secondary.set_pending_mode::<DocumentDiagnosticRequest>(true);
    h.type_keys("i");
    for key in ["a", "b", "c"] {
        h.type_keys(key);
        h.advance_clock(Duration::from_millis(100));
    }

    let while_typing = secondary.pending_count("textDocument/diagnostic");
    h.advance_clock(Duration::from_millis(350));
    let after_the_word = secondary.pending_count("textDocument/diagnostic");
    assert_eq!([while_typing, after_the_word], [0, 2]);
}

#[test]
fn pull_diagnostics_push_only_server_never_pulls() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("main.rs", "let x = 1\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_document_diagnostic(
        path.to_str().unwrap(),
        full_report(vec![diag(0, 4, "unused")], "rev-1"),
    );
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(350));
    assert!(h.stoat.diagnostics.get(&path).is_empty());
}
