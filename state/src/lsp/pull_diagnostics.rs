//! Diagnostics the editor asks a server for, rather than waiting to be told.
//!
//! A server that supports it answers `textDocument/diagnostic` on demand, which
//! reports a file the moment it is opened instead of after the server gets round
//! to publishing. Such a server still publishes what it finds apart from a pull,
//! as rust-analyzer does with the errors of a cargo check. So the two channels
//! share one store, and each replaces only its own set in it.
//!
//! This one fans out per buffer rather than per focused editor, and asks each of
//! the buffer's servers that answers pulls. So the in-flight requests live in a
//! map keyed by buffer and server, and the pump polls the whole map. That is why
//! it holds its own waker instead of a [`crate::lsp::pending::Pending`] slot.
//!
//! No key reaches this. A trigger fires after each event and in each frame, when
//! a server comes up, and when it says that its answers are out of date. A pump
//! collects the replies. Both are background work the user never asks for.

use crate::{
    app::Stoat,
    buffer::BufferId,
    host::{LanguageServerFeature, LspHost, OffsetEncoding, lsp::LspResponseError},
    lsp::{hosts, util},
};
use lsp_types::{
    Diagnostic, DiagnosticServerCancellationData, DiagnosticServerCapabilities,
    DocumentDiagnosticParams, DocumentDiagnosticReport, DocumentDiagnosticReportResult,
    TextDocumentIdentifier, error_codes::SERVER_CANCELLED,
};
use std::{
    future::Future,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

/// Debounce before pulling diagnostics, so a burst of edits collapses into a
/// single request once typing settles.
const PULL_DIAGNOSTICS_DEBOUNCE: Duration = Duration::from_millis(300);

/// How long a server that cancelled a pull gets before it is asked again.
const PULL_DIAGNOSTICS_RETRY: Duration = Duration::from_millis(500);

/// The outcome of a `textDocument/diagnostic` pull, ready to apply.
///
/// `Full` replaces the buffer's diagnostics with a fresh set. `Unchanged` is the
/// server's bandwidth optimisation, meaning the previous set still holds, so only
/// the result id is refreshed.
pub enum PullDiagnosticsOutcome {
    Full {
        path: PathBuf,
        diagnostics: Vec<Diagnostic>,
        /// How the server that answered counts the columns of `diagnostics`.
        encoding: OffsetEncoding,
        result_id: Option<String>,
    },
    Unchanged {
        result_id: String,
    },
}

/// Pull diagnostics for every open buffer whose version changed since its last
/// pull, from each of its servers that advertises the capability.
///
/// A newly-opened buffer has no key yet, so its first tick pulls. A later edit
/// bumps the version and re-pulls, and so does a change of the server set, which
/// can bring the buffer a server that nothing has asked.
/// [`pump_lsp_pull_diagnostics`] applies the responses.
///
/// An edit also re-pulls every other open buffer of a server whose diagnostics
/// follow from more than one file.
pub fn pull_diagnostics_trigger(stoat: &mut Stoat) {
    let generation = stoat.lsp_registry.generation();
    let outdated: Vec<(BufferId, (u64, u64))> = stoat
        .lsp_opened
        .iter()
        .filter_map(|&id| {
            let buffer = stoat.active_workspace().buffers.get(id)?;
            let key = (buffer.read().expect("buffer lock").version(), generation);
            (stoat.last_pull_diagnostic_key.get(&id) != Some(&key)).then_some((id, key))
        })
        .collect();

    let mut across_files: Vec<Arc<dyn LspHost>> = Vec::new();
    for (id, key) in outdated {
        let servers = hosts::feature_hosts(stoat, id, LanguageServerFeature::PullDiagnostics);
        if servers.is_empty() {
            continue;
        }

        let held = stoat.last_pull_diagnostic_key.insert(id, key);
        let edited = held.is_some_and(|(version, _)| version != key.0);
        for (server, host) in servers {
            if !edited || !has_inter_file_dependencies(&host) {
                request_pull(stoat, id, server, host);
            } else if !across_files.iter().any(|other| Arc::ptr_eq(other, &host)) {
                across_files.push(host);
            }
        }
    }

    for host in across_files {
        pull_every_file(stoat, &host);
    }
}

/// Whether an edit in one file can change what `host` finds in another.
fn has_inter_file_dependencies(host: &Arc<dyn LspHost>) -> bool {
    match &host.capabilities().diagnostic_provider {
        Some(DiagnosticServerCapabilities::Options(options)) => options.inter_file_dependencies,
        Some(DiagnosticServerCapabilities::RegistrationOptions(options)) => {
            options.diagnostic_options.inter_file_dependencies
        },
        None => false,
    }
}

/// Pull from `host` for every open buffer it answers for, whether or not the
/// text has changed since the last pull.
///
/// The diagnostics of a file follow from the whole project, so a server has
/// others for the same text once it has loaded more of it.
pub(crate) fn pull_every_file(stoat: &mut Stoat, host: &Arc<dyn LspHost>) {
    let answered: Vec<(BufferId, String)> = stoat
        .lsp_opened
        .iter()
        .filter_map(|&id| {
            hosts::feature_hosts(stoat, id, LanguageServerFeature::PullDiagnostics)
                .into_iter()
                .find(|(_, other)| Arc::ptr_eq(other, host))
                .map(|(server, _)| (id, server))
        })
        .collect();
    for (id, server) in answered {
        request_pull(stoat, id, server, Arc::clone(host));
    }
}

/// Pull the diagnostics of `id` from `host`, the server named `server`, behind
/// the debounce.
///
/// A request to that server that still waits is dropped. This one carries the
/// result id of its last answer, so the server may answer Unchanged.
///
/// A server that cancels the pull and wants it again is asked until it answers,
/// or until a later pull takes the place of this one.
fn request_pull(stoat: &mut Stoat, id: BufferId, server: String, host: Arc<dyn LspHost>) {
    let buffers = &stoat.active_workspace().buffers;
    let Some(path) = buffers.path_for(id).map(Path::to_path_buf) else {
        return;
    };
    let Some(uri) = util::path_to_uri(&path) else {
        return;
    };

    let source = (id, server);
    let params = DocumentDiagnosticParams {
        text_document: TextDocumentIdentifier { uri },
        identifier: None,
        previous_result_id: stoat.pull_diagnostic_result_ids.get(&source).cloned(),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };

    let executor = stoat.executor.clone();
    let task = stoat.spawn_woken(async move {
        executor.timer(PULL_DIAGNOSTICS_DEBOUNCE).await;
        loop {
            match host.document_diagnostic(params.clone()).await {
                Ok(Some(report)) => {
                    return parse_pull_report(report, path, host.offset_encoding());
                },
                Ok(None) => return None,
                Err(err) if wants_another_pull(&err) => {
                    executor.timer(PULL_DIAGNOSTICS_RETRY).await;
                },
                Err(err) => {
                    tracing::warn!(target: "stoat::lsp", ?err, "document_diagnostic request failed");
                    return None;
                },
            }
        }
    });
    stoat.pending_pull_diagnostics.insert(source, task);
}

/// Whether the server cancelled the pull that failed with `err` and wants it
/// again.
///
/// rust-analyzer does so when more of the project loads under a pull. The data
/// of the answer says whether to ask again, and the protocol takes an answer
/// without any for a yes.
fn wants_another_pull(err: &io::Error) -> bool {
    let refusal = err
        .get_ref()
        .and_then(|err| err.downcast_ref::<LspResponseError>());
    let Some(refusal) = refusal.filter(|refusal| refusal.code == SERVER_CANCELLED) else {
        return false;
    };

    let data = refusal.data.clone().unwrap_or_default();
    serde_json::from_value::<DiagnosticServerCancellationData>(data)
        .unwrap_or_default()
        .retrigger_request
}

/// Convert a pull report into an applicable outcome, capturing the request-time
/// `path` and the server's `encoding` for the Full case. Streaming `Partial`
/// results carry no primary set and are ignored.
fn parse_pull_report(
    report: DocumentDiagnosticReportResult,
    path: PathBuf,
    encoding: OffsetEncoding,
) -> Option<PullDiagnosticsOutcome> {
    match report {
        DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(full)) => {
            let report = full.full_document_diagnostic_report;
            Some(PullDiagnosticsOutcome::Full {
                path,
                diagnostics: report.items,
                encoding,
                result_id: report.result_id,
            })
        },
        DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Unchanged(unchanged)) => {
            Some(PullDiagnosticsOutcome::Unchanged {
                result_id: unchanged.unchanged_document_diagnostic_report.result_id,
            })
        },
        DocumentDiagnosticReportResult::Partial(_) => None,
    }
}

/// Poll in-flight pull-diagnostic requests and apply any that completed. Returns
/// true when a request resolved.
pub fn pump_lsp_pull_diagnostics(stoat: &mut Stoat) -> bool {
    if stoat.pending_pull_diagnostics.is_empty() {
        return false;
    }

    let waker = stoat_scheduler::notify_waker(&stoat.redraw_notify);
    let mut cx = Context::from_waker(&waker);
    let ready: Vec<((BufferId, String), Option<PullDiagnosticsOutcome>)> = {
        let mut ready = Vec::new();
        stoat
            .pending_pull_diagnostics
            .retain(|source, task| match Pin::new(task).poll(&mut cx) {
                Poll::Ready(outcome) => {
                    ready.push((source.clone(), outcome));
                    false
                },
                Poll::Pending => true,
            });
        ready
    };

    if ready.is_empty() {
        return false;
    }
    for (source, outcome) in ready {
        apply_pull_diagnostics(stoat, source, outcome);
    }
    true
}

/// Apply one resolved pull of `source`, a buffer and the name of the server that
/// answered, or drop it when the buffer is gone.
///
/// A pull outlives the buffer it asked about. The debounce plus the request
/// round trip leave a window. In that window the buffer closes, or the
/// workspace switches away from it, before the answer lands.
///
/// Both cases leave the answer unusable. The spans resolve against the
/// active workspace's buffers, and the close already dropped the path's
/// pulled sets. No server publishes over a set applied here, so a set
/// applied for a closed path stays until the process exits.
///
/// Dropping the key lets the next trigger tick re-pull a buffer that is
/// still open in another workspace.
pub fn apply_pull_diagnostics(
    stoat: &mut Stoat,
    source: (BufferId, String),
    outcome: Option<PullDiagnosticsOutcome>,
) {
    let (id, server) = &source;
    if stoat.active_workspace().buffers.get(*id).is_none() {
        stoat.last_pull_diagnostic_key.remove(id);
        return;
    }

    match outcome {
        Some(PullDiagnosticsOutcome::Full {
            path,
            diagnostics,
            encoding,
            result_id,
        }) => {
            let spans = util::publish_spans(
                &path,
                &diagnostics,
                encoding,
                &stoat.active_workspace().buffers,
            );
            stoat
                .diagnostics
                .replace_pulled(path, server.clone(), diagnostics, spans);
            match result_id {
                Some(result_id) => {
                    stoat.pull_diagnostic_result_ids.insert(source, result_id);
                },
                None => {
                    stoat.pull_diagnostic_result_ids.remove(&source);
                },
            }
        },
        Some(PullDiagnosticsOutcome::Unchanged { result_id }) => {
            stoat.pull_diagnostic_result_ids.insert(source, result_id);
        },
        None => {},
    }
}
