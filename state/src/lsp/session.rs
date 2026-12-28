//! Bringing a language server up for a buffer, and telling it the buffer
//! exists.
//!
//! A buffer's language decides which server serves it, and a grammar-less file
//! such as `.stcfg` resolves one by extension instead, so an in-process server
//! can still answer for it. Opening the first buffer of a language spawns that
//! language's server if it is not already up, either as a subprocess or in
//! process, and announces the buffer to whatever is running.
//!
//! A spawn defers while the project environment is still loading, because the
//! command to run may come from it. What the server says about itself, or fails
//! to say, lands in the status bar rather than only the log.

use crate::{
    app::{PendingSpawn, SpawnScope, Stoat, UpdateEffect},
    buffer::BufferId,
    buffer_lifecycle,
    buffer_registry::BufferRegistry,
    completion,
    host::{LanguageServerFeature, LocalLsp, LspHost, LspTranscript},
    lsp::{hosts, servers::ServerSource, signature_help, util},
    workspace::WorkspaceId,
};
use lsp_types::{
    DidCloseTextDocumentParams, DidOpenTextDocumentParams, ServerInfo, TextDocumentIdentifier,
    TextDocumentItem, Uri,
};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use stoat_config::Settings;
use stoat_text::Rope;
use tokio::sync::Notify;

/// The language name used to route LSP traffic for `buffer_id`.
///
/// A grammar-backed buffer uses its tree-sitter language's name. A buffer with
/// no grammar (e.g. `.stcfg`) falls back to an extension-keyed LSP identity via
/// [`crate::lsp::servers::lsp_language_for_extension`], so an in-process server
/// can still serve it. `None` when neither resolves, leaving the buffer without
/// a language server.
pub(crate) fn lsp_language_name(buffers: &BufferRegistry, buffer_id: BufferId) -> Option<String> {
    if let Some(language) = buffers.language_for(buffer_id) {
        return Some(language.name.to_string());
    }
    let extension = buffers.path_for(buffer_id)?.extension()?.to_str()?;
    crate::lsp::servers::lsp_language_for_extension(extension).map(str::to_string)
}

/// Notify the workspace's LSP host that `buffer_id` was just opened.
/// No-op when `buffer_id` is already in [`Stoat::lsp_opened`]; that
/// dedupes the second `OpenFile` of an already-loaded buffer (which
/// is idempotent in [`crate::buffer_registry::BufferRegistry::open`]
/// but must fire `did_open` exactly once over the buffer's lifetime).
///
/// The dispatch is detached on the workspace's `Executor` because
/// `did_open` is a fire-and-forget notification; production
/// [`crate::host::LspHost`] implementations may write to a JSON-RPC
/// channel asynchronously, so blocking the open path on it would be
/// wrong. Errors are swallowed -- a notification failure is not
/// fatal to the open.
/// `text` is the buffer's own rope rather than the string it was opened from,
/// which is what the server reads and what a clone passes for a refcount bump.
/// Each host's payload string is built inside its own spawned task, so a
/// language server coming up over many open buffers does not materialize them
/// all on the run loop.
///
/// A buffer of a workspace other than [`Stoat::lsp_workspace`] reaches no
/// server and spawns none. The switch into its workspace opens it.
pub(crate) fn notify_buffer_opened(
    stoat: &mut Stoat,
    workspace: WorkspaceId,
    buffer_id: BufferId,
    path: &Path,
    text: Rope,
) {
    if workspace != stoat.lsp_workspace {
        return;
    }
    maybe_spawn_language_server(stoat, workspace, buffer_id);
    if !stoat.lsp_opened.insert(buffer_id) {
        return;
    }
    let Some(uri) = util::path_to_uri(path) else {
        return;
    };
    let language_id = lsp_language_name(&stoat.workspaces[workspace].buffers, buffer_id)
        .unwrap_or_else(|| "plaintext".to_string());
    let buffer_version = stoat.workspaces[workspace]
        .buffers
        .get(buffer_id)
        .map(|b| b.read().expect("buffer lock").version())
        .unwrap_or(0);
    stoat.lsp_buffer_versions.insert(buffer_id, buffer_version);
    stoat.lsp_doc_versions.insert(buffer_id, 0);
    stoat
        .lsp_last_delivered_text
        .lock()
        .expect("lsp text mutex")
        .insert(buffer_id, text.clone());
    stoat
        .lsp_last_delivered_buffer_version
        .lock()
        .expect("lsp version mutex")
        .insert(buffer_id, buffer_version);
    for lsp in hosts::hosts_for_buffer(stoat, buffer_id) {
        send_did_open(
            stoat,
            lsp,
            uri.clone(),
            language_id.clone(),
            0,
            text.clone(),
        );
    }
}

/// Open `buffer_id` on `host` alone, at the text and version the buffer's other
/// servers already hold.
///
/// For a server that comes up beside one that already holds the buffer. Answers
/// `false` when nothing was delivered for the buffer, so there is no text and
/// version to match. The caller then opens the buffer on every host instead.
pub(crate) fn open_on_host(
    stoat: &Stoat,
    host: Arc<dyn LspHost>,
    buffer_id: BufferId,
    path: &Path,
) -> bool {
    let Some(uri) = util::path_to_uri(path) else {
        return false;
    };
    let Some(&version) = stoat.lsp_doc_versions.get(&buffer_id) else {
        return false;
    };
    let Some(text) = stoat
        .lsp_last_delivered_text
        .lock()
        .expect("lsp text mutex")
        .get(&buffer_id)
        .cloned()
    else {
        return false;
    };
    let language_id = lsp_language_name(&stoat.workspaces[stoat.lsp_workspace].buffers, buffer_id)
        .unwrap_or_else(|| "plaintext".to_string());
    send_did_open(stoat, host, uri, language_id, version, text);
    true
}

/// Send `host` a didOpen of `text` at `version`, detached on the executor.
///
/// The payload string is built inside the task, so a server coming up over many
/// open buffers does not materialize them all on the run loop.
fn send_did_open(
    stoat: &Stoat,
    host: Arc<dyn LspHost>,
    uri: Uri,
    language_id: String,
    version: i32,
    text: Rope,
) {
    stoat
        .executor
        .spawn(async move {
            let params = DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri,
                    language_id,
                    version,
                    text: text.to_string(),
                },
            };
            if let Err(err) = host.did_open(params).await {
                tracing::warn!(target: "stoat::lsp", ?err, "did_open notification failed");
            }
        })
        .detach();
}

/// Close every document the language servers hold for
/// [`Stoat::lsp_workspace`], and drop the per-buffer state that tracks them.
///
/// Each buffer the servers opened gets a didClose to its language's hosts, and
/// loses its pulled diagnostics, when the workspace still holds its path. The
/// version, delivery, and pull-diagnostic state goes for every buffer either
/// way, and the request keys reset. State kept for a buffer id that the next
/// workspace reuses skips that buffer's didOpen and sends its edits against
/// another file's text.
///
/// The semantic tokens stay for the frame on which the workspace shows again,
/// marked as out of date. A server refreshes only the documents it holds.
///
/// What was asked about the documents goes with them. A request in flight is
/// given up, and a popup that shows an answer closes. Each workspace numbers its
/// buffers from the same start, so either one would act on the file that has the
/// asker's buffer id in the next workspace.
///
/// See also:
/// - [`mirror_workspace`], which calls this when the servers move to another workspace.
pub fn release_documents(stoat: &mut Stoat) {
    let opened: Vec<BufferId> = stoat.lsp_opened.drain().collect();
    if let Some(ws) = stoat.workspaces.get_mut(stoat.lsp_workspace) {
        for id in opened {
            ws.buffers.expire_lsp_tokens(id);
            let Some(path) = ws.buffers.path_for(id) else {
                continue;
            };
            stoat.diagnostics.forget_pulled(path);
            let Some(uri) = util::path_to_uri(path) else {
                continue;
            };
            let language = lsp_language_name(&ws.buffers, id).unwrap_or_default();
            let params = DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri },
            };
            for lsp in stoat.lsp_registry.hosts_for_language(&language) {
                let params = params.clone();
                stoat
                    .executor
                    .spawn(async move {
                        if let Err(err) = lsp.did_close(params).await {
                            tracing::warn!(target: "stoat::lsp", ?err, "did_close notification failed");
                        }
                    })
                    .detach();
            }
        }
    }

    stoat.lsp_buffer_versions.clear();
    stoat.lsp_pending_changes.clear();
    stoat.lsp_doc_versions.clear();
    stoat
        .lsp_last_delivered_text
        .lock()
        .expect("lsp text mutex")
        .clear();
    stoat
        .lsp_last_delivered_buffer_version
        .lock()
        .expect("lsp version mutex")
        .clear();
    stoat.pull_diagnostic_result_ids.clear();
    stoat.pending_pull_diagnostics.clear();
    stoat.last_pull_diagnostic_key.clear();
    stoat.last_semantic_tokens_key = None;
    stoat.last_folding_range_key = None;
    stoat.last_inlay_hint_key = None;
    stoat.last_document_highlight_key = None;
    stoat.seen_document_highlight_key = None;

    stoat.pending_semantic_tokens.clear();
    stoat.pending_folding_ranges.clear();
    stoat.pending_inlay_hint_request.clear();
    stoat.pending_document_highlight_request.clear();
    stoat.pending_lsp_jump.clear();
    close_cursor_answers(stoat);
    completion::request::end_session(stoat);
    signature_help::close(stoat);
}

/// Close the answers that stand at the cursor because a key asked for them, and
/// give up the requests for more, as every action does.
///
/// A pinned hover card stays, because its tour decides when it goes.
pub fn close_cursor_answers(stoat: &mut Stoat) {
    if stoat
        .pending_hover
        .as_ref()
        .is_some_and(|popup| !popup.pinned)
    {
        stoat.pending_hover = None;
    }
    stoat.pending_hover_request.clear();
    stoat.pending_prepare_rename.clear();

    stoat.pending_code_action_request.clear();
    stoat.pending_code_action_picker = None;
    stoat.pending_symbol_picker_request.clear();
    stoat.pending_symbol_picker = None;
}

/// Close the document of `buffer_id` on `servers`, and drop what the editor
/// holds about it for them.
///
/// `path` is the file the servers know it by. The caller looks up `servers`
/// while the buffer still has its language.
pub(crate) fn close_document(
    stoat: &mut Stoat,
    buffer_id: BufferId,
    path: Option<&Path>,
    servers: Vec<Arc<dyn LspHost>>,
) {
    // The servers mirror one workspace. A buffer of any other was never opened
    // on them, and its id names another workspace's document in their state.
    if stoat.active_workspace != stoat.lsp_workspace {
        return;
    }
    let was_opened = stoat.lsp_opened.remove(&buffer_id);
    stoat.lsp_buffer_versions.remove(&buffer_id);
    stoat.lsp_pending_changes.remove(&buffer_id);
    stoat.lsp_doc_versions.remove(&buffer_id);
    stoat
        .lsp_last_delivered_text
        .lock()
        .expect("lsp text mutex")
        .remove(&buffer_id);
    stoat
        .lsp_last_delivered_buffer_version
        .lock()
        .expect("lsp version mutex")
        .remove(&buffer_id);

    // Dropping the task cancels the request, so no answer arrives for a
    // document that is closed.
    stoat
        .pull_diagnostic_result_ids
        .retain(|(id, _), _| *id != buffer_id);
    stoat
        .pending_pull_diagnostics
        .retain(|(id, _), _| *id != buffer_id);
    stoat.last_pull_diagnostic_key.remove(&buffer_id);

    let Some(path) = path else {
        return;
    };
    stoat.diagnostics.forget_pulled(path);
    let Some(uri) = util::path_to_uri(path).filter(|_| was_opened) else {
        return;
    };
    let params = DidCloseTextDocumentParams {
        text_document: TextDocumentIdentifier { uri },
    };
    for lsp in servers {
        let params = params.clone();
        stoat
            .executor
            .spawn(async move {
                if let Err(err) = lsp.did_close(params).await {
                    tracing::warn!(target: "stoat::lsp", ?err, "did_close notification failed");
                }
            })
            .detach();
    }
}

/// Give each open file that moved with `from` its path under `to`, in the
/// editor and on its servers.
///
/// `from` is where a file or a folder stood before the move. rust-analyzer moves
/// the folder of a module along with the module's file.
pub(crate) fn move_documents(stoat: &mut Stoat, from: &Path, to: &Path) {
    let moved: Vec<(PathBuf, PathBuf)> = stoat
        .active_workspace()
        .buffers
        .open_paths()
        .into_iter()
        .filter_map(|path| {
            let below = path.strip_prefix(from).ok()?;
            let target = match below.as_os_str().is_empty() {
                true => to.to_path_buf(),
                false => to.join(below),
            };
            Some((path, target))
        })
        .collect();
    for (from, to) in moved {
        move_document(stoat, &from, &to);
    }
}

/// Give the open file `from` the path `to`, in the editor and on its servers.
///
/// A server knows a document by its path. So the file closes under the old one
/// and opens under the new one, on the servers of the language that its new name
/// calls for. A name that calls for none keeps the language that the file has.
///
/// The file takes the place of one that is open at `to`, whose buffer closes.
fn move_document(stoat: &mut Stoat, from: &Path, to: &Path) {
    let buffers = &stoat.active_workspace().buffers;
    let Some(id) = buffers.id_for_path(from) else {
        return;
    };
    if let Some(replaced) = buffers.id_for_path(to).filter(|replaced| *replaced != id) {
        buffer_lifecycle::close_buffer_by_id(stoat, replaced);
    }

    let was_opened = stoat.lsp_opened.contains(&id);
    let servers = hosts::hosts_for_buffer(stoat, id);
    close_document(stoat, id, Some(from), servers);

    let language = stoat.language_registry.for_path(to);
    let workspace = stoat.active_workspace;
    let buffers = &mut stoat.workspaces[workspace].buffers;
    buffers.rename_path(from, to);
    if let Some(language) = language
        && buffers
            .language_for(id)
            .is_none_or(|held| held.name != language.name)
    {
        buffers.set_language(id, language);
    }

    if was_opened && let Some(buffer) = buffers.get(id) {
        let text = buffer.read().expect("buffer lock").rope().clone();
        notify_buffer_opened(stoat, workspace, id, to, text);
    }
}

/// Point the language servers at workspace `next`, closing the documents of the
/// workspace they held and opening `next`'s.
///
/// A no-op when the servers already mirror `next`.
pub fn mirror_workspace(stoat: &mut Stoat, next: WorkspaceId) {
    if stoat.lsp_workspace == next {
        return;
    }
    release_documents(stoat);
    stoat.lsp_workspace = next;
    crate::lsp::drain::reopen_buffers(stoat, None);
}

/// Launch the servers `buffer_id` calls for the first time a buffer calls for
/// them, registering each in [`Stoat::lsp_registry`] once it is ready.
///
/// Those are the buffer's own language servers
/// ([`crate::lsp::servers::resolve_servers`]) plus the global ones
/// ([`crate::lsp::servers::resolve_global_servers`]), which every buffer calls
/// for, a buffer with no language at all included.
///
/// No-op unless auto-spawn is enabled. Each server spawns at most once. A
/// server already up or already spawn-attempted is skipped, and a real injected
/// sole host (tests, legacy) suppresses spawning entirely. The binary opts into
/// auto-spawn via [`Stoat::set_lsp_auto_spawn`]. Tests leave it off, so no
/// server IO happens.
///
/// Each spawn plus `initialize` handshake runs detached on the workspace
/// [`Stoat::executor`] via [`spawn_server`]. The ready host, or the failure, is
/// parked in [`Stoat::pending_lsp_host`] for [`Stoat::update`] to install.
pub(crate) fn maybe_spawn_language_server(
    stoat: &mut Stoat,
    workspace: WorkspaceId,
    buffer_id: BufferId,
) {
    if !stoat.lsp_auto_spawn {
        return;
    }
    // A real injected sole host (tests, legacy) already serves every language.
    if stoat.lsp_registry.has_real_sole_client() {
        return;
    }

    let language_name = lsp_language_name(&stoat.workspaces[workspace].buffers, buffer_id);
    let scoped: Vec<(crate::lsp::servers::ResolvedServer, SpawnScope)> = language_name
        .iter()
        .flat_map(|name| {
            crate::lsp::servers::resolve_servers(&stoat.settings, name)
                .into_iter()
                .map(|server| (server, SpawnScope::Language(name.clone())))
        })
        .chain(
            crate::lsp::servers::resolve_global_servers(&stoat.settings)
                .into_iter()
                .map(|server| (server, SpawnScope::Global)),
        )
        .collect();

    // Only the servers not already up and not already tried this session. A
    // failed spawn is never retried.
    let to_spawn: Vec<(crate::lsp::servers::ResolvedServer, SpawnScope)> = scoped
        .into_iter()
        .filter(|(server, _)| {
            !stoat.lsp_registry.contains_client(&server.name)
                && !stoat.lsp_registry.spawn_attempted(&server.name)
        })
        .collect();
    if to_spawn.is_empty() {
        return;
    }

    // A subprocess server started before the direnv environment lands would run
    // under the wrong PATH, so defer those until install_pending re-fires them.
    // An in-process server has no process and no environment, so it starts now
    // regardless.
    //
    // A file given on the command line opens before the first frame starts the
    // load, and an unstarted load defers nothing. Starting the load here makes
    // the spawn wait for it.
    crate::project_env::ensure_loaded(stoat);
    let env_loading =
        stoat.active_workspace().env.state == crate::project_env::EnvLoadState::Loading;
    let mut deferred = false;
    for (server, scope) in to_spawn {
        if env_loading && matches!(server.source, ServerSource::Command(_)) {
            deferred = true;
            continue;
        }
        stoat.lsp_registry.mark_spawn_attempted(server.name.clone());
        spawn_server(stoat, server, scope);
    }
    if deferred {
        stoat.lsp_spawn_deferred = Some(buffer_id);
    }
}

/// Spawn one resolved `server` for `language` detached on the workspace
/// executor, parking the ready host or the failure in
/// [`Stoat::pending_lsp_host`].
fn spawn_server(stoat: &mut Stoat, server: crate::lsp::servers::ResolvedServer, scope: SpawnScope) {
    let pulls_diagnostics = server
        .to_selector()
        .has_feature(LanguageServerFeature::PullDiagnostics);
    let crate::lsp::servers::ResolvedServer { name, source, .. } = server;
    match source {
        ServerSource::Command(argv) => {
            spawn_command_server(stoat, name, argv, scope, pulls_diagnostics)
        },
        ServerSource::InProcess(construct) => {
            spawn_in_process_server(stoat, name, construct, scope)
        },
    }
}

/// Spawn the subprocess language server `name` as `argv` says, initialize it
/// under the workspace environment, and park the result.
///
/// `pulls_diagnostics` says whether the settings let a pull go to this server. It
/// publishes none of what it expects to be asked for, so one that nobody asks has
/// to know.
fn spawn_command_server(
    stoat: &mut Stoat,
    name: String,
    argv: Vec<String>,
    scope: SpawnScope,
    pulls_diagnostics: bool,
) {
    let git_root = stoat.active_workspace().git_root.clone();
    let env = stoat.active_workspace().env.diff.clone();
    let root_uri = util::path_to_uri(&git_root);
    let slot = stoat.pending_lsp_host.clone();
    let wake = stoat.redraw_notify.clone();
    let transcript = if stoat.settings.text_proto_log == Some(true) {
        match LspTranscript::create(&name) {
            Ok(transcript) => Some(transcript),
            Err(err) => {
                tracing::warn!(target: "stoat::lsp", ?err, "text_proto_log transcript disabled");
                None
            },
        }
    } else {
        None
    };

    let (command, args) = command_line(&name, argv);

    stoat
        .executor
        .spawn(async move {
            let spawned = LocalLsp::spawn(
                &command,
                &args,
                &env,
                &git_root,
                transcript,
                wake.clone(),
                pulls_diagnostics,
            );
            let host: Arc<dyn LspHost> = match spawned {
                Ok(host) => Arc::new(host),
                Err(err) => {
                    tracing::warn!(target: "stoat::lsp", ?err, %name, %command, "language server spawn failed");
                    let failed = PendingSpawn {
                        server: name,
                        scope,
                        result: Err(format!("{command}: {err}")),
                    };
                    park_spawn(&slot, &wake, failed);
                    return;
                },
            };
            match host.initialize(root_uri).await {
                Ok(result) => {
                    tracing::info!(
                        target: "stoat::lsp",
                        %name,
                        %command,
                        server = %server_label(result.server_info.as_ref()),
                        "language server initialized",
                    );
                },
                Err(err) => {
                    tracing::warn!(target: "stoat::lsp", ?err, %name, %command, "language server initialize failed");
                    let failed = PendingSpawn {
                        server: name,
                        scope,
                        result: Err(format!("{command}: {err}")),
                    };
                    park_spawn(&slot, &wake, failed);
                    return;
                },
            }

            let ready = PendingSpawn {
                server: name,
                scope,
                result: Ok(host),
            };
            park_spawn(&slot, &wake, ready);
        })
        .detach();
}

/// The program that `argv` starts for the server `name`, and its arguments.
///
/// A server without a command of its own runs the program it is called by.
fn command_line(name: &str, argv: Vec<String>) -> (String, Vec<String>) {
    let mut argv = argv.into_iter();
    let program = argv.next().unwrap_or_else(|| name.to_owned());
    (program, argv.collect())
}

/// Build an in-process language server `name` for `language` on the workspace
/// executor and park the result.
///
/// There is no subprocess and no environment overlay.
fn spawn_in_process_server(
    stoat: &mut Stoat,
    name: String,
    construct: fn() -> Arc<dyn LspHost>,
    scope: SpawnScope,
) {
    let slot = stoat.pending_lsp_host.clone();
    let wake = stoat.redraw_notify.clone();

    stoat
        .executor
        .spawn(async move {
            let host = construct();
            let result = match host.initialize(None).await {
                Ok(_) => {
                    tracing::info!(target: "stoat::lsp", %name, "in-process language server initialized");
                    Ok(host)
                },
                Err(err) => {
                    tracing::warn!(target: "stoat::lsp", ?err, %name, "in-process language server initialize failed");
                    Err(format!("{name}: {err}"))
                },
            };
            let ended = PendingSpawn {
                server: name,
                scope,
                result,
            };
            park_spawn(&slot, &wake, ended);
        })
        .detach();
}

/// Park the outcome of a server's start in `slot`, and wake the run loop, which
/// drains the slot.
///
/// Nothing else is sure to wake the loop for it. A server that has come up can
/// stay silent until it holds a document, and one that has failed says nothing.
fn park_spawn(slot: &Mutex<Vec<PendingSpawn>>, wake: &Notify, spawn: PendingSpawn) {
    slot.lock().expect("pending lsp host mutex").push(spawn);
    wake.notify_one();
}

/// A language server's `name@version` identity from its
/// `InitializeResult`, for logging. The version is omitted when the
/// server reported a name but no version, and the whole label is
/// "unknown" when the server reported no `serverInfo` at all.
fn server_label(info: Option<&ServerInfo>) -> String {
    let Some(info) = info else {
        return "unknown".to_string();
    };
    match &info.version {
        Some(version) => format!("{}@{}", info.name, version),
        None => info.name.clone(),
    }
}

/// Deliver `msg` as the transient status message.
pub fn set_lsp_status(stoat: &mut Stoat, msg: String) {
    stoat.set_status(msg);
}

/// Report why no server answers a user-launched LSP action, then return
/// [`UpdateEffect::Redraw`] so the frame repaints with the message.
///
/// `what` is `feature` in the words of the message.
///
/// The reason is about the servers that the request goes to. A server that is
/// kept to another feature, as `emoji-ls` is to completion, can run beside them
/// and says nothing about them.
pub fn report_lsp_unavailable(
    stoat: &mut Stoat,
    feature: LanguageServerFeature,
    what: &str,
) -> UpdateEffect {
    let msg = format!("lsp: {}", unavailable_reason(stoat, feature, what));
    set_lsp_status(stoat, msg);
    UpdateEffect::Redraw
}

/// Why no server answers a request for `feature` over the focused buffer.
///
/// A server that is up lacks the capability, so one that is down is the better
/// reason. A start that can still end well comes first, whether it goes on or
/// waits for the project environment, and then a start that failed.
fn unavailable_reason(stoat: &Stoat, feature: LanguageServerFeature, what: &str) -> String {
    let registry = &stoat.lsp_registry;
    let language = stoat.focused_editor_ids().and_then(|(_, buffer_id)| {
        lsp_language_name(&stoat.workspaces[stoat.lsp_workspace].buffers, buffer_id)
    });

    let asked = servers_asked(&stoat.settings, language.as_deref(), feature);
    let (up, down): (Vec<&String>, Vec<&String>) = asked
        .iter()
        .partition(|name| registry.contains_client(name));
    let (tried, untried): (Vec<&String>, Vec<&String>) = down
        .into_iter()
        .partition(|name| registry.spawn_attempted(name));
    let failures: Vec<&String> = tried
        .iter()
        .filter_map(|name| stoat.lsp_spawn_failed.get(*name))
        .collect();

    if failures.len() < tried.len() {
        return "server still starting".to_string();
    }
    if !untried.is_empty() && stoat.lsp_spawn_deferred.is_some() {
        return "server start waiting on the project environment".to_string();
    }
    if let Some(failure) = failures.first() {
        return failure.to_string();
    }

    // The settings can keep the feature from a server of the language, which
    // is then not among those asked.
    let runs = !up.is_empty()
        || registry.has_real_sole_client()
        || language.is_some_and(|language| registry.host_for_language(&language).is_some());
    if runs {
        format!("server does not support {what}")
    } else {
        "no language server running".to_string()
    }
}

/// The names of the servers that the settings give a request for `feature` over
/// a buffer of `language`, in routing order.
///
/// The global servers count only where the language has none for the request.
/// One of them that fails is no reason over a file whose own server runs.
fn servers_asked(
    settings: &Settings,
    language: Option<&str>,
    feature: LanguageServerFeature,
) -> Vec<String> {
    let asked = |servers: Vec<crate::lsp::servers::ResolvedServer>| -> Vec<String> {
        servers
            .into_iter()
            .filter(|server| server.to_selector().has_feature(feature))
            .map(|server| server.name)
            .collect()
    };

    let own = language.map_or_else(Vec::new, |language| {
        asked(crate::lsp::servers::resolve_servers(settings, language))
    });
    if own.is_empty() {
        asked(crate::lsp::servers::resolve_global_servers(settings))
    } else {
        own
    }
}
