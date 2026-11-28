use futures::channel::oneshot;
use lsp_types::{Diagnostic, DocumentDiagnosticReport, DocumentDiagnosticReportResult};
use std::time::Duration;
use stoat::{
    action_handlers,
    lsp::pull_diagnostics::{
        apply_pull_diagnostics, pump_lsp_pull_diagnostics, PullDiagnosticsOutcome,
    },
    test_fixture::{diag, open_buffer, seed},
    test_harness::TestHarness,
};
use stoat_action::CloseBuffer;

fn enable_pull_diagnostics(h: &TestHarness) {
    use lsp_types::{DiagnosticOptions, DiagnosticServerCapabilities, ServerCapabilities};
    h.fake_lsp().set_capabilities(ServerCapabilities {
        diagnostic_provider: Some(DiagnosticServerCapabilities::Options(
            DiagnosticOptions::default(),
        )),
        ..Default::default()
    });
}

fn full_report(diagnostics: Vec<Diagnostic>, result_id: &str) -> DocumentDiagnosticReportResult {
    use lsp_types::{FullDocumentDiagnosticReport, RelatedFullDocumentDiagnosticReport};
    DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(
        RelatedFullDocumentDiagnosticReport {
            related_documents: None,
            full_document_diagnostic_report: FullDocumentDiagnosticReport {
                result_id: Some(result_id.to_string()),
                items: diagnostics,
            },
        },
    ))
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
    h.stoat.pending_pull_diagnostics.insert(id, task);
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

/// The pull outlives the buffer. `close_buffer` sends `did_close`, so no
/// server publishes an empty set for the path again, and a set applied
/// after the close would show a file nobody has open.
#[test]
fn a_pull_answer_for_a_closed_buffer_lands_nowhere() {
    let mut h = TestHarness::with_size(80, 24);
    enable_pull_diagnostics(&h);
    let root = seed(&mut h, &[("main.rs", "let x = 1\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    let id = action_handlers::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;

    let outcome = |message: &str| {
        Some(PullDiagnosticsOutcome::Full {
            path: path.clone(),
            diagnostics: vec![diag(0, 4, message)],
            result_id: Some(String::from("rev-1")),
        })
    };
    apply_pull_diagnostics(&mut h.stoat, id, outcome("unused"));
    assert_eq!(h.stoat.diagnostics.get(&path).len(), 1, "the open buffer");

    action_handlers::dispatch(&mut h.stoat, &CloseBuffer);
    apply_pull_diagnostics(&mut h.stoat, id, outcome("stale"));

    let held = h.stoat.diagnostics.get(&path);
    assert_eq!(held.len(), 1, "the closed buffer adds nothing");
    assert_eq!(held[0].message, "unused", "the answer replaced nothing");
    assert!(h.stoat.pull_diagnostic_result_ids.is_empty(), "result ids");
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
