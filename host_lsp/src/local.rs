//! Production stdio [`LspHost`]: spawns a language server as a child process
//! and speaks JSON-RPC over its stdin/stdout.
//!
//! The transport mirrors the terminal host's `PtyTerminalSession`: a
//! dedicated OS thread does blocking reads off the child's stdout, frames the
//! JSON-RPC stream, and pushes decoded messages onto tokio channels the async
//! trait methods drain. Responses to our own requests are matched back to the
//! awaiting caller through a `pending` id-to-oneshot map. Server-pushed
//! notifications and server-to-client requests fan out to their own channels.

use crate::{IncomingRequest, LspHost, LspNotification, LspResponseError};
use async_trait::async_trait;
use lsp_types::{
    CallHierarchyIncomingCall, CallHierarchyIncomingCallsParams, CallHierarchyItem,
    CallHierarchyOutgoingCall, CallHierarchyOutgoingCallsParams, CallHierarchyPrepareParams,
    CancelParams, ClientCapabilities, CodeAction, CodeActionCapabilityResolveSupport,
    CodeActionClientCapabilities, CodeActionKindLiteralSupport, CodeActionLiteralSupport,
    CodeActionOrCommand, CodeActionParams, ColorInformation, ColorPresentation,
    ColorPresentationParams, CompletionClientCapabilities, CompletionItem,
    CompletionItemCapability, CompletionItemCapabilityResolveSupport, CompletionParams,
    CompletionResponse, DiagnosticTag, DidChangeConfigurationParams, DidChangeTextDocumentParams,
    DidChangeWatchedFilesClientCapabilities, DidChangeWatchedFilesParams,
    DidChangeWorkspaceFoldersParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
    DidSaveTextDocumentParams, DocumentColorParams, DocumentDiagnosticParams,
    DocumentDiagnosticReportResult, DocumentFormattingParams, DocumentHighlight,
    DocumentHighlightParams, DocumentLink, DocumentLinkParams, DocumentRangeFormattingParams,
    DocumentSymbolClientCapabilities, DocumentSymbolParams, DocumentSymbolResponse,
    DynamicRegistrationClientCapabilities, ExecuteCommandParams, FailureHandlingKind, FoldingRange,
    FoldingRangeParams, GeneralClientCapabilities, GotoCapability, GotoDefinitionParams,
    GotoDefinitionResponse, Hover, HoverClientCapabilities, HoverParams, InitializeParams,
    InitializeResult, InitializedParams, InlayHint, InlayHintClientCapabilities, InlayHintParams,
    InlayHintWorkspaceClientCapabilities, Location, LogMessageParams, MarkupKind, NumberOrString,
    PositionEncodingKind, PrepareRenameResponse, ProgressParams, ProgressParamsValue,
    ProgressToken, PublishDiagnosticsClientCapabilities, PublishDiagnosticsParams,
    ReferenceClientCapabilities, ReferenceParams, RenameClientCapabilities, RenameFilesParams,
    RenameParams, ResourceOperationKind, SelectionRange, SelectionRangeParams, SemanticToken,
    SemanticTokens, SemanticTokensDelta, SemanticTokensDeltaParams, SemanticTokensEdit,
    SemanticTokensFullDeltaResult, SemanticTokensParams, SemanticTokensRangeParams,
    SemanticTokensRangeResult, SemanticTokensResult, SemanticTokensWorkspaceClientCapabilities,
    ServerCapabilities, ShowMessageParams, ShowMessageRequestClientCapabilities, SignatureHelp,
    SignatureHelpParams, TagSupport, TextDocumentClientCapabilities, TextDocumentPositionParams,
    TextEdit, TypeHierarchyItem, TypeHierarchyPrepareParams, TypeHierarchySubtypesParams,
    TypeHierarchySupertypesParams, Uri, WindowClientCapabilities, WorkDoneProgress,
    WorkspaceClientCapabilities, WorkspaceEdit, WorkspaceEditClientCapabilities,
    WorkspaceSymbolClientCapabilities, WorkspaceSymbolParams, WorkspaceSymbolResponse,
};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, DeserializeOwned},
};
use serde_json::{Value, json, value::RawValue};
use std::{
    collections::{HashMap, HashSet},
    io::{self, BufRead, BufReader, Read, Write},
    mem,
    path::Path,
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, AtomicUsize, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};
use stoat_log::TextProtoLog;
use tokio::sync::{
    Mutex as TokioMutex, Notify,
    mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    oneshot,
};

/// How long a server has to answer `shutdown` on quit before the editor sends
/// `exit` regardless.
const SHUTDOWN_REQUEST_TIMEOUT: Duration = Duration::from_millis(250);

/// How long a server has to exit on its own after `exit` before it is killed.
const REAP_TIMEOUT: Duration = Duration::from_millis(250);

/// How often the reap looks, so a server that goes promptly is noticed rather
/// than waited out.
const REAP_POLL: Duration = Duration::from_millis(10);

/// Queued-body count that trips the writer-stall warning.
///
/// The queue itself is unbounded. A bound would make the senders block, and
/// they run on the run loop's thread, so a server that stops reading its stdin
/// would stop the editor with it. Crossing this instead warns once and leaves
/// the queue growing, which costs memory proportional to what the user typed.
///
/// Deep enough that a burst of syncs and requests against a server that is
/// keeping up never reaches it.
const WRITE_STALL_THRESHOLD: usize = 256;

/// Waiting requests by id, each holding the raw `result` text its response
/// carried so the awaiting caller runs the one typed parse itself.
///
/// The reader and writer threads take each sender out of the map and release
/// the lock before they send on it or drop it. Either one runs the waiting
/// request's waker. When the request's executor is gone, that waker drops the
/// request on the calling thread, and the request's [`CancelOnDrop`] then
/// locks this map. A thread that still holds the lock deadlocks there, and
/// every later lock of the map waits forever.
type PendingMap =
    Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Box<RawValue>, LspResponseError>>>>>;

/// Byte-faithful JSONL transcripts of the two protocol directions, enabled
/// by the `text_proto_log` setting.
///
/// `tx` records every frame stoat writes to the server's stdin. `rx` records
/// every frame read from the server's stdout, including frames that fail to
/// parse, so the transcript is a faithful record of the raw stream rather
/// than only the messages that decoded.
pub struct LspTranscript {
    pub tx: TextProtoLog,
    pub rx: TextProtoLog,
}

impl LspTranscript {
    /// Create the paired protocol transcripts for `text_proto_log`, named to
    /// sort beside the editor's own log.
    ///
    /// Writes `<stem>.tx.jsonl` (frames sent to the server) and `<stem>.rx.jsonl`
    /// (frames received) under the shared log directory, creating it if it does
    /// not exist. The stem is `<process log stem>-lsp-<server slug>` when a log
    /// identity is installed, so it shares the editor log's filename prefix, and
    /// `lsp-<pid>-<server slug>` otherwise.
    pub fn create(server: &str) -> io::Result<Self> {
        let dir = stoat_log::log_dir()?;
        std::fs::create_dir_all(&dir)?;
        let slug = transcript_slug(server);
        let process_stem = stoat_log::ident::get().map(|i| i.file_stem.as_str());
        let stem = transcript_stem(process_stem, std::process::id(), &slug);
        let tx = TextProtoLog::create_at(&dir.join(format!("{stem}.tx.jsonl")))?;
        let rx = TextProtoLog::create_at(&dir.join(format!("{stem}.rx.jsonl")))?;
        Ok(LspTranscript { tx, rx })
    }
}

/// A filesystem-safe slug for `server`, so several servers' transcripts under
/// one pid do not collide. Non-alphanumeric characters become `-`.
fn transcript_slug(server: &str) -> String {
    server
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// The transcript filename stem for a server, minus the direction and `.jsonl`
/// extension.
///
/// When the process installed a log identity, `process_stem` is its log file
/// stem (e.g. `stoatty-<sid>-stoat-<id>`), so the transcript sorts beside the
/// editor's own log as `<process_stem>-lsp-<slug>`. Without one (library
/// callers, tests), it falls back to `lsp-<pid>-<slug>`.
fn transcript_stem(process_stem: Option<&str>, pid: u32, slug: &str) -> String {
    match process_stem {
        Some(stem) => format!("{stem}-lsp-{slug}"),
        None => format!("lsp-{pid}-{slug}"),
    }
}

/// A language server running as a child process, addressed over stdio JSON-RPC.
///
/// Construct with [`Self::spawn`] to start the process and its reader threads,
/// then drive the handshake with [`LspHost::initialize`] before sending any
/// other traffic. The struct owns the child, so dropping it leaves the process
/// running until [`LspHost::shutdown`] reaps it. Production keeps the host in an
/// `Arc` for the app's lifetime.
pub struct LocalLsp {
    /// Bodies queued for the writer thread, which frames and writes each one.
    ///
    /// Writing to the child's stdin blocks once it stops draining its pipe, and
    /// a server busy indexing does exactly that, so the write happens on a
    /// thread of its own rather than wherever the sending task happened to be
    /// scheduled. The queue is unbounded, so queueing never blocks the sender,
    /// which is the run loop's own thread.
    writer_tx: Sender<Vec<u8>>,
    /// Bodies sent but not yet written, shared with the writer thread.
    ///
    /// Read only to warn at [`WRITE_STALL_THRESHOLD`], since nothing here acts
    /// on a backlog. A parked writer is the server's to clear.
    write_queue_depth: Arc<AtomicUsize>,
    child: Mutex<Child>,
    next_id: AtomicI64,
    pending: PendingMap,
    notif_rx: TokioMutex<UnboundedReceiver<LspNotification>>,
    incoming_rx: TokioMutex<UnboundedReceiver<IncomingRequest>>,
    capabilities: Mutex<Arc<ServerCapabilities>>,
    /// Whether the editor asks this server for its diagnostics, which the
    /// handshake tells it.
    pulls_diagnostics: bool,
    /// Outgoing-frame transcript, `Some` when `text_proto_log` is on.
    tx_transcript: Option<TextProtoLog>,
    /// Incoming-frame transcript, `Some` when `text_proto_log` is on.
    ///
    /// The reader thread records into it. The host keeps a handle too, so
    /// [`Self::flush_transcripts`] reaches it while that thread still runs.
    rx_transcript: Option<Arc<TextProtoLog>>,
}

impl LocalLsp {
    /// Spawn `command` with `args` as a child process wired for stdio JSON-RPC.
    ///
    /// The child runs in `cwd` with `env` applied over the inherited
    /// environment. Each `Some` sets the variable, each `None` unsets it, which
    /// is how the workspace's project environment reaches the server.
    ///
    /// `pulls_diagnostics` says whether the caller will ask the server for its
    /// diagnostics, and the handshake passes it on. A server publishes none of
    /// what it expects to be asked for.
    ///
    /// Starts the reader thread (stdout to the channels) and a stderr thread
    /// (server logs to the `stoat::lsp` tracing target). The reader signals
    /// `wake` on server-pushed traffic so the run loop drains it promptly. The
    /// returned host has not handshaked yet. Call [`LspHost::initialize`] next.
    /// Fails only if the process cannot be spawned.
    pub fn spawn(
        command: &str,
        args: &[String],
        env: &[(String, Option<String>)],
        cwd: &Path,
        transcript: Option<LspTranscript>,
        wake: Arc<Notify>,
        pulls_diagnostics: bool,
    ) -> io::Result<Self> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .current_dir(cwd);
        for (key, value) in env {
            match value {
                Some(value) => cmd.env(key, value),
                None => cmd.env_remove(key),
            };
        }
        let mut child = cmd.spawn()?;

        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");

        let (notif_tx, notif_rx) = unbounded_channel();
        let (incoming_tx, incoming_rx) = unbounded_channel();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));

        let (tx_transcript, rx_transcript) = match transcript {
            Some(transcript) => (Some(transcript.tx), Some(Arc::new(transcript.rx))),
            None => (None, None),
        };

        std::thread::spawn({
            let pending = pending.clone();
            let rx_transcript = rx_transcript.clone();
            move || reader_loop(stdout, pending, notif_tx, incoming_tx, rx_transcript, wake)
        });
        std::thread::spawn(move || stderr_loop(stderr));

        let (writer_tx, writer_rx) = mpsc::channel();
        let write_queue_depth = Arc::new(AtomicUsize::new(0));
        std::thread::spawn({
            let pending = pending.clone();
            let depth = write_queue_depth.clone();
            move || writer_loop(stdin, writer_rx, pending, depth)
        });

        Ok(Self {
            writer_tx,
            write_queue_depth,
            child: Mutex::new(child),
            next_id: AtomicI64::new(1),
            pending,
            notif_rx: TokioMutex::new(notif_rx),
            incoming_rx: TokioMutex::new(incoming_rx),
            capabilities: Mutex::new(Arc::new(ServerCapabilities::default())),
            pulls_diagnostics,
            tx_transcript,
            rx_transcript,
        })
    }

    /// Send a JSON-RPC request and await the correlated response, deserializing
    /// its `result` into `R`. A server error envelope becomes an `io::Error` that
    /// holds the [`LspResponseError`]. A closed transport (server gone) becomes
    /// [`io::ErrorKind::BrokenPipe`].
    async fn request<P, R>(&self, method: &str, params: P) -> io::Result<R>
    where
        P: Serialize,
        R: DeserializeOwned + Send + 'static,
    {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .expect("lsp pending map poisoned")
            .insert(id, tx);

        let started = Instant::now();
        let body = serde_json::to_vec(&Envelope {
            jsonrpc: "2.0",
            id: Some(id),
            method,
            params,
        });
        let sent = body
            .map_err(io::Error::from)
            .and_then(|body| self.write_message(body));
        if let Err(err) = sent {
            self.pending
                .lock()
                .expect("lsp pending map poisoned")
                .remove(&id);
            return Err(err);
        }

        // Armed only once the request is on the queue, so a send that failed
        // never cancels a request the server never saw.
        let mut guard = CancelOnDrop {
            lsp: self,
            id,
            armed: true,
        };
        let received = rx.await;
        guard.armed = false;
        tracing::trace!(
            target: "stoat::lsp",
            method,
            id,
            ms = started.elapsed().as_millis() as u64,
            ok = matches!(received, Ok(Ok(_))),
            "lsp request"
        );

        match received {
            Ok(Ok(raw)) => parse_result(raw).await,
            Ok(Err(err)) => Err(io::Error::other(err)),
            Err(_) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "language server closed",
            )),
        }
    }

    /// Send a fire-and-forget JSON-RPC notification (no id, no response).
    fn notify<P: Serialize>(&self, method: &str, params: P) -> io::Result<()> {
        let body = serde_json::to_vec(&Envelope {
            jsonrpc: "2.0",
            id: None,
            method,
            params,
        })?;
        self.write_message(body)
    }

    /// Hand `body` to the writer thread, which frames and writes it.
    ///
    /// Returns once the body is queued, never blocking on the write itself, so
    /// a server that has stopped draining its stdin parks the writer thread
    /// rather than the caller. A write that then fails takes the whole
    /// transport down, and every request waiting on one fails with the same
    /// closed-transport error a dead server gives.
    fn write_message(&self, body: Vec<u8>) -> io::Result<()> {
        if let Some(transcript) = &self.tx_transcript {
            transcript.record(&String::from_utf8_lossy(&body));
        }

        let queued = self.write_queue_depth.fetch_add(1, Ordering::Relaxed);
        if queued == WRITE_STALL_THRESHOLD {
            tracing::warn!(
                target: "stoat::lsp",
                queued = queued + 1,
                "lsp writer backlog crossed {WRITE_STALL_THRESHOLD}; the server is not reading its stdin"
            );
        }

        self.writer_tx
            .send(body)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "language server closed"))
    }

    /// Write both protocol transcripts out to disk.
    ///
    /// The binary exits without dropping the host, and the drop is the only
    /// other flush. Without this call, each transcript loses the frames its
    /// buffer still holds, which include the shutdown and the exit.
    ///
    /// A frame that the reader thread records after this call stays in the
    /// buffer. Only a server that writes after its shutdown response sends one.
    fn flush_transcripts(&self) {
        let transcripts = [self.tx_transcript.as_ref(), self.rx_transcript.as_deref()];
        for transcript in transcripts.into_iter().flatten() {
            transcript.flush();
        }
    }
}

/// Tells the server to stop work on a request nobody awaits any more.
///
/// Every cancellation in the editor is a dropped future. A keystroke supersedes
/// the completion, the semantic tokens, or the highlight it asked for a moment
/// ago. The drop stops the editor waiting, but a server hears nothing and
/// computes the superseded answer through to completion, which is the work a
/// server slower than the debounce spends all its time on.
///
/// The notification goes to the writer thread and does not block. A transport
/// already gone takes the write with it, which is the same nothing that dropping
/// alone did.
struct CancelOnDrop<'a> {
    lsp: &'a LocalLsp,
    id: i64,
    /// Cleared once the response lands, so a request that finished cancels
    /// nothing on its way out of scope.
    armed: bool,
}

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.lsp
            .pending
            .lock()
            .expect("lsp pending map poisoned")
            .remove(&self.id);

        // Ids come from a counter this session started at one, so the narrowing
        // is exact for any id a session reaches.
        let _ = self.lsp.notify(
            "$/cancelRequest",
            CancelParams {
                id: NumberOrString::Number(self.id as i32),
            },
        );
    }
}

/// Kills the server and waits on it when a shutdown is dropped before its reap.
///
/// The quit bounds every server's shutdown together and drops whatever is
/// still running when that bound passes. A stall of the run loop's thread
/// spends that bound in one step, and the drop then comes before the
/// shutdown's own kill. Without the kill here, the server outlives the quit,
/// and once it exits nothing waits on it.
struct ReapOnDrop<'a> {
    child: &'a Mutex<Child>,
    /// Cleared once the reap returns, since the child is then waited on.
    armed: bool,
}

impl Drop for ReapOnDrop<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut child = self.child.lock().expect("lsp child poisoned");
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// A JSON-RPC message on its way out, serialized straight from the typed params.
///
/// Building a [`Value`] tree first materializes the whole payload as a map of
/// boxed nodes and then serializes that, so params large enough to matter --
/// a full document sync, a semantic-token request -- are built twice over
/// before a byte reaches the pipe.
///
/// Declaration order is wire order, and this order is the one the map these
/// replaced serialized its keys in, so the bytes a server reads are unchanged.
#[derive(Serialize)]
struct Envelope<'a, P> {
    /// Absent on a notification, which is what distinguishes one from a request.
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<i64>,
    jsonrpc: &'static str,
    method: &'a str,
    params: P,
}

#[async_trait]
impl LspHost for LocalLsp {
    fn capabilities(&self) -> Arc<ServerCapabilities> {
        self.capabilities
            .lock()
            .expect("lsp capabilities poisoned")
            .clone()
    }

    fn pid(&self) -> Option<u32> {
        self.child.lock().ok().map(|child| child.id())
    }

    async fn initialize(&self, root_uri: Option<Uri>) -> io::Result<InitializeResult> {
        let params = initialize_params(root_uri, self.pulls_diagnostics)?;
        let result: InitializeResult = self.request("initialize", params).await?;
        *self.capabilities.lock().expect("lsp capabilities poisoned") =
            Arc::new(result.capabilities.clone());
        self.notify("initialized", InitializedParams {})?;
        Ok(result)
    }

    async fn shutdown(&self) -> io::Result<()> {
        let mut guard = ReapOnDrop {
            child: &self.child,
            armed: true,
        };
        let _ = tokio::time::timeout(
            SHUTDOWN_REQUEST_TIMEOUT,
            self.request::<_, Value>("shutdown", Value::Null),
        )
        .await;
        let _ = self.notify("exit", Value::Null);
        reap_child(&self.child, REAP_TIMEOUT, REAP_POLL).await;
        guard.armed = false;
        self.flush_transcripts();
        tracing::info!(target: "stoat::lsp", "language server shut down");
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) -> io::Result<()> {
        self.notify("textDocument/didOpen", params)
    }
    async fn did_change(&self, params: DidChangeTextDocumentParams) -> io::Result<()> {
        self.notify("textDocument/didChange", params)
    }
    async fn did_save(&self, params: DidSaveTextDocumentParams) -> io::Result<()> {
        self.notify("textDocument/didSave", params)
    }
    async fn did_close(&self, params: DidCloseTextDocumentParams) -> io::Result<()> {
        self.notify("textDocument/didClose", params)
    }
    async fn did_rename(&self, params: RenameFilesParams) -> io::Result<()> {
        self.notify("workspace/didRenameFiles", params)
    }
    async fn did_change_watched_files(
        &self,
        params: DidChangeWatchedFilesParams,
    ) -> io::Result<()> {
        self.notify("workspace/didChangeWatchedFiles", params)
    }
    async fn did_change_configuration(
        &self,
        params: DidChangeConfigurationParams,
    ) -> io::Result<()> {
        self.notify("workspace/didChangeConfiguration", params)
    }
    async fn did_change_workspace_folders(
        &self,
        params: DidChangeWorkspaceFoldersParams,
    ) -> io::Result<()> {
        self.notify("workspace/didChangeWorkspaceFolders", params)
    }

    async fn hover(&self, params: HoverParams) -> io::Result<Option<Hover>> {
        self.request("textDocument/hover", params).await
    }
    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> io::Result<Option<GotoDefinitionResponse>> {
        self.request("textDocument/definition", params).await
    }
    async fn goto_declaration(
        &self,
        params: GotoDefinitionParams,
    ) -> io::Result<Option<GotoDefinitionResponse>> {
        self.request("textDocument/declaration", params).await
    }
    async fn goto_type_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> io::Result<Option<GotoDefinitionResponse>> {
        self.request("textDocument/typeDefinition", params).await
    }
    async fn goto_implementation(
        &self,
        params: GotoDefinitionParams,
    ) -> io::Result<Option<GotoDefinitionResponse>> {
        self.request("textDocument/implementation", params).await
    }
    async fn references(&self, params: ReferenceParams) -> io::Result<Option<Vec<Location>>> {
        self.request("textDocument/references", params).await
    }
    async fn document_highlight(
        &self,
        params: DocumentHighlightParams,
    ) -> io::Result<Option<Vec<DocumentHighlight>>> {
        self.request("textDocument/documentHighlight", params).await
    }

    async fn completion(&self, params: CompletionParams) -> io::Result<Option<CompletionResponse>> {
        self.request("textDocument/completion", params).await
    }
    async fn completion_resolve(&self, item: CompletionItem) -> io::Result<CompletionItem> {
        self.request("completionItem/resolve", item).await
    }

    async fn code_action(
        &self,
        params: CodeActionParams,
    ) -> io::Result<Option<Vec<CodeActionOrCommand>>> {
        self.request("textDocument/codeAction", params).await
    }
    async fn code_action_resolve(&self, action: CodeAction) -> io::Result<CodeAction> {
        self.request("codeAction/resolve", action).await
    }
    async fn document_link(
        &self,
        params: DocumentLinkParams,
    ) -> io::Result<Option<Vec<DocumentLink>>> {
        self.request("textDocument/documentLink", params).await
    }
    async fn document_link_resolve(&self, link: DocumentLink) -> io::Result<DocumentLink> {
        self.request("documentLink/resolve", link).await
    }
    async fn document_color(
        &self,
        params: DocumentColorParams,
    ) -> io::Result<Option<Vec<ColorInformation>>> {
        self.request("textDocument/documentColor", params).await
    }
    async fn color_presentation(
        &self,
        params: ColorPresentationParams,
    ) -> io::Result<Option<Vec<ColorPresentation>>> {
        self.request("textDocument/colorPresentation", params).await
    }
    async fn semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> io::Result<Option<SemanticTokensResult>> {
        self.request("textDocument/semanticTokens/full", params)
            .await
            .map(|FullTokensReply(reply)| reply)
    }
    async fn semantic_tokens_full_delta(
        &self,
        params: SemanticTokensDeltaParams,
    ) -> io::Result<Option<SemanticTokensFullDeltaResult>> {
        self.request("textDocument/semanticTokens/full/delta", params)
            .await
            .map(|DeltaTokensReply(reply)| reply)
    }
    async fn semantic_tokens_range(
        &self,
        params: SemanticTokensRangeParams,
    ) -> io::Result<Option<SemanticTokensRangeResult>> {
        self.request("textDocument/semanticTokens/range", params)
            .await
    }
    async fn prepare_call_hierarchy(
        &self,
        params: CallHierarchyPrepareParams,
    ) -> io::Result<Option<Vec<CallHierarchyItem>>> {
        self.request("textDocument/prepareCallHierarchy", params)
            .await
    }
    async fn call_hierarchy_incoming_calls(
        &self,
        params: CallHierarchyIncomingCallsParams,
    ) -> io::Result<Option<Vec<CallHierarchyIncomingCall>>> {
        self.request("callHierarchy/incomingCalls", params).await
    }
    async fn call_hierarchy_outgoing_calls(
        &self,
        params: CallHierarchyOutgoingCallsParams,
    ) -> io::Result<Option<Vec<CallHierarchyOutgoingCall>>> {
        self.request("callHierarchy/outgoingCalls", params).await
    }
    async fn prepare_type_hierarchy(
        &self,
        params: TypeHierarchyPrepareParams,
    ) -> io::Result<Option<Vec<TypeHierarchyItem>>> {
        self.request("textDocument/prepareTypeHierarchy", params)
            .await
    }
    async fn type_hierarchy_supertypes(
        &self,
        params: TypeHierarchySupertypesParams,
    ) -> io::Result<Option<Vec<TypeHierarchyItem>>> {
        self.request("typeHierarchy/supertypes", params).await
    }
    async fn type_hierarchy_subtypes(
        &self,
        params: TypeHierarchySubtypesParams,
    ) -> io::Result<Option<Vec<TypeHierarchyItem>>> {
        self.request("typeHierarchy/subtypes", params).await
    }
    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> io::Result<Option<DocumentSymbolResponse>> {
        self.request("textDocument/documentSymbol", params).await
    }
    async fn document_diagnostic(
        &self,
        params: DocumentDiagnosticParams,
    ) -> io::Result<Option<DocumentDiagnosticReportResult>> {
        self.request("textDocument/diagnostic", params).await
    }
    async fn folding_range(
        &self,
        params: FoldingRangeParams,
    ) -> io::Result<Option<Vec<FoldingRange>>> {
        self.request("textDocument/foldingRange", params).await
    }
    async fn selection_range(
        &self,
        params: SelectionRangeParams,
    ) -> io::Result<Option<Vec<SelectionRange>>> {
        self.request("textDocument/selectionRange", params).await
    }
    async fn workspace_symbol(
        &self,
        params: WorkspaceSymbolParams,
    ) -> io::Result<Option<WorkspaceSymbolResponse>> {
        self.request("workspace/symbol", params).await
    }
    async fn signature_help(
        &self,
        params: SignatureHelpParams,
    ) -> io::Result<Option<SignatureHelp>> {
        self.request("textDocument/signatureHelp", params).await
    }
    async fn inlay_hint(&self, params: InlayHintParams) -> io::Result<Option<Vec<InlayHint>>> {
        self.request("textDocument/inlayHint", params).await
    }
    async fn inlay_hint_resolve(&self, hint: InlayHint) -> io::Result<InlayHint> {
        self.request("inlayHint/resolve", hint).await
    }
    async fn range_inlay_hint(
        &self,
        params: InlayHintParams,
    ) -> io::Result<Option<Vec<InlayHint>>> {
        self.request("textDocument/inlayHint", params).await
    }

    async fn prepare_rename(
        &self,
        params: TextDocumentPositionParams,
    ) -> io::Result<Option<PrepareRenameResponse>> {
        self.request("textDocument/prepareRename", params).await
    }
    async fn rename(&self, params: RenameParams) -> io::Result<Option<WorkspaceEdit>> {
        self.request("textDocument/rename", params).await
    }
    async fn formatting(
        &self,
        params: DocumentFormattingParams,
    ) -> io::Result<Option<Vec<TextEdit>>> {
        self.request("textDocument/formatting", params).await
    }
    async fn range_formatting(
        &self,
        params: DocumentRangeFormattingParams,
    ) -> io::Result<Option<Vec<TextEdit>>> {
        self.request("textDocument/rangeFormatting", params).await
    }
    async fn will_rename(&self, params: RenameFilesParams) -> io::Result<Option<WorkspaceEdit>> {
        self.request("workspace/willRenameFiles", params).await
    }
    async fn execute_command(&self, params: ExecuteCommandParams) -> io::Result<Option<Value>> {
        self.request("workspace/executeCommand", params).await
    }

    async fn recv_notification(&self) -> Option<LspNotification> {
        self.notif_rx.lock().await.recv().await
    }
    async fn try_recv_notification(&self) -> Option<LspNotification> {
        self.notif_rx.try_lock().ok()?.try_recv().ok()
    }
    async fn recv_incoming_request(&self) -> Option<IncomingRequest> {
        self.incoming_rx.lock().await.recv().await
    }
    async fn try_recv_incoming_request(&self) -> Option<IncomingRequest> {
        self.incoming_rx.try_lock().ok()?.try_recv().ok()
    }
    async fn reply(
        &self,
        id: NumberOrString,
        result: Result<Value, LspResponseError>,
    ) -> io::Result<()> {
        // A reply carries no method and so does not fit the request envelope,
        // and the payloads a client answers with are small enough that going
        // through a `Value` costs nothing measurable.
        let message = match result {
            Ok(value) => json!({ "jsonrpc": "2.0", "id": id, "result": value }),
            Err(err) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": err.code, "message": err.message, "data": err.data },
            }),
        };
        self.write_message(serde_json::to_vec(&message)?)
    }
}

/// Read framed JSON-RPC off the child's stdout until EOF, routing each message
/// to the pending map (responses) or the notification / incoming-request
/// channels. Runs on a dedicated OS thread because the read is blocking.
///
/// Server-pushed notifications and incoming requests signal `wake` so the run
/// loop, which drains those channels only when it wakes, applies them without
/// waiting for the next keystroke. `notify_one` collapses a burst into a single
/// permit, so heavy push traffic wakes the loop at most once per drained batch.
///
/// Every waiting request is failed on the way out. A server that has exited
/// answers nothing more, and a start that waits for its answer would otherwise
/// never say why the server is missing.
fn reader_loop(
    stdout: ChildStdout,
    pending: PendingMap,
    notif_tx: UnboundedSender<LspNotification>,
    incoming_tx: UnboundedSender<IncomingRequest>,
    rx_transcript: Option<Arc<TextProtoLog>>,
    wake: Arc<Notify>,
) {
    let mut reader = BufReader::new(stdout);
    let mut decoder = FrameDecoder::new();
    let mut buf = [0u8; 4096];
    let mut active_progress = HashSet::new();
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) | Err(_) => {
                tracing::info!(target: "stoat::lsp", "language server closed its stdout");
                break;
            },
            Ok(n) => n,
        };
        decoder.push(&buf[..n]);
        while let Some(body) = decoder.next_body() {
            if let Some(transcript) = &rx_transcript {
                transcript.record(&String::from_utf8_lossy(&body));
            }
            let routed = classify(&body);
            let wakes = wakes_for(&routed, &mut active_progress);
            match routed {
                Routed::Response { id, result } => {
                    // The guard drops before the send, as `PendingMap` requires.
                    let waiting = pending
                        .lock()
                        .expect("lsp pending map poisoned")
                        .remove(&id);
                    if let Some(tx) = waiting {
                        let _ = tx.send(result);
                    }
                },
                Routed::Notification(notification) => {
                    if notif_tx.send(notification).is_err() {
                        return;
                    }
                },
                Routed::Incoming(request) => {
                    if incoming_tx.send(request).is_err() {
                        return;
                    }
                },
                Routed::Ignore => {},
            }
            if wakes {
                wake.notify_one();
            }
        }
    }

    // The host holds a handle to the transcript as well, so the end of this
    // thread does not drop the last one. Flush here, so the last frames of a
    // server that exits mid-session reach the disk before the editor quits.
    if let Some(transcript) = &rx_transcript {
        transcript.flush();
    }
    fail_waiting(&pending);
}

/// Frame and write each queued body to the child's stdin until the queue closes
/// or the pipe breaks. Runs on a dedicated OS thread because the write blocks.
///
/// A server stops draining its 64KB stdin pipe while it is busy, and the write
/// that fills it blocks until it resumes. On an executor thread that stalls
/// whatever else was scheduled there, so the block is confined to this thread.
///
/// Every waiting request is failed on the way out. A body that never reached the
/// server has no response coming, and the caller would otherwise wait on a
/// oneshot nothing will ever send.
fn writer_loop(
    mut stdin: ChildStdin,
    bodies: Receiver<Vec<u8>>,
    pending: PendingMap,
    depth: Arc<AtomicUsize>,
) {
    while let Ok(body) = bodies.recv() {
        let wrote = write_framed(&mut stdin, &body).and_then(|()| stdin.flush());
        depth.fetch_sub(1, Ordering::Relaxed);
        if wrote.is_err() {
            break;
        }
    }

    fail_waiting(&pending);
}

/// Fail every request that waits in `pending`, for a transport that has ended.
fn fail_waiting(pending: &PendingMap) {
    // The guard drops before the senders do, as `PendingMap` requires.
    let waiting = mem::take(&mut *pending.lock().expect("lsp pending map poisoned"));
    drop(waiting);
}

/// Forward the child's stderr lines to the `stoat::lsp::stderr` tracing target.
/// Language servers log to stderr, so this keeps that stream visible without
/// mixing it into the protocol channel.
///
/// The target is its own so that a filter such as `stoat::lsp::stderr=warn`
/// quiets a chatty server and keeps the editor's own `stoat::lsp` lines.
fn stderr_loop(stderr: ChildStderr) {
    for line in BufReader::new(stderr).lines() {
        match line {
            Ok(line) => tracing::debug!(target: "stoat::lsp::stderr", "{line}"),
            Err(_) => break,
        }
    }
}

/// Give `child` up to `timeout` to exit on its own, then kill it. Reports
/// whether it went by itself.
///
/// Polled every `poll` rather than waited out, so a server that honors `exit`
/// costs the editor's quit only as long as it actually takes. The kill runs on
/// this side of the bound, which a sleep ahead of it cannot promise: whatever
/// bounds the caller cuts the sleep short and takes the kill with it.
///
/// The kill is followed by a wait, since a signal alone leaves the process a
/// zombie for as long as the editor outlives it. That wait returns at once,
/// the child having just been killed.
async fn reap_child(child: &Mutex<Child>, timeout: Duration, poll: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let exited = {
            let mut child = child.lock().expect("lsp child poisoned");
            matches!(child.try_wait(), Ok(Some(_)))
        };
        if exited {
            return true;
        }
        if Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(poll).await;
    }

    let mut child = child.lock().expect("lsp child poisoned");
    let _ = child.kill();
    let _ = child.wait();
    false
}

/// Write `body` framed with the `Content-Length` header the LSP base protocol
/// requires.
///
/// The header and body go as separate writes rather than through one joined
/// buffer, so a payload of any size is not copied again just to carry a
/// twenty-odd byte prefix.
fn write_framed(out: &mut impl Write, body: &[u8]) -> io::Result<()> {
    write!(out, "Content-Length: {}\r\n\r\n", body.len())?;
    out.write_all(body)
}

/// Reassembles JSON-RPC message bodies from a byte stream that may split a
/// header across reads or pack several messages into one read.
struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }

    fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// Pull the next complete body out of the buffer, or `None` when more bytes
    /// are needed. A header with no parseable `Content-Length` is skipped past
    /// so a single bad frame cannot wedge the stream.
    fn next_body(&mut self) -> Option<Vec<u8>> {
        let sep = find_subslice(&self.buf, b"\r\n\r\n")?;
        let Some(len) = parse_content_length(&self.buf[..sep]) else {
            tracing::warn!(target: "stoat::lsp", "lsp header without Content-Length");
            self.buf.drain(..sep + 4);
            return self.next_body();
        };
        let start = sep + 4;
        if self.buf.len() < start + len {
            return None;
        }
        let body = self.buf[start..start + len].to_vec();
        self.buf.drain(..start + len);
        Some(body)
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_content_length(header: &[u8]) -> Option<usize> {
    let header = std::str::from_utf8(header).ok()?;
    for line in header.split("\r\n") {
        let (name, value) = line.split_once(':')?;
        if name.trim().eq_ignore_ascii_case("content-length") {
            return value.trim().parse().ok();
        }
    }
    None
}

/// The destination a decoded JSON-RPC message routes to. A response returns to
/// its awaiting caller, a notification or incoming request goes out its own
/// channel, and an unroutable message is dropped.
enum Routed {
    Response {
        id: i64,
        result: Result<Box<RawValue>, LspResponseError>,
    },
    Notification(LspNotification),
    Incoming(IncomingRequest),
    Ignore,
}

impl Routed {
    /// Whether delivering this message has to wake the run loop.
    ///
    /// Any wake costs a whole-screen repaint, so a message nothing paints from
    /// is one the reader delivers quietly. A server logging its way through an
    /// index pass emits those without pause.
    ///
    /// The message is still sent either way. It waits in its channel and is
    /// drained on the next pass some other event drives, so a skipped wake
    /// delays the trace line rather than losing it.
    fn warrants_wake(&self) -> bool {
        match self {
            // The oneshot the response goes out on wakes its awaiting task
            // directly, and that task was spawned against the redraw notify.
            Routed::Response { .. } | Routed::Ignore => false,
            Routed::Notification(notification) => !matches!(
                notification,
                LspNotification::LogMessage { .. } | LspNotification::LogTrace { .. }
            ),
            Routed::Incoming(_) => true,
        }
    }
}

/// [`Routed::warrants_wake`], with the progress tokens already on screen taken
/// into account.
///
/// A report on a token that is showing is the one message a wake buys nothing
/// for. Showing any progress arms the frame timer, and each spinner phase flip
/// merges a redraw, so the report's own text reaches the screen on a frame that
/// was already coming. A cold index sends several per phase, and each one was
/// costing a whole-screen paint.
///
/// Begin and end change whether anything is shown at all, so they wake. So does
/// a report on a token no begin arrived for, because the progress handling
/// synthesizes an entry from it and that entry is what starts the spinner. Left
/// quiet, nothing would arm the timer for it to be drawn on.
///
/// `active` records the tokens showing on this connection, which is the right
/// scope. Progress entries are keyed by server as well as token.
fn wakes_for(routed: &Routed, active: &mut HashSet<ProgressToken>) -> bool {
    let Routed::Notification(LspNotification::Progress { token, value }) = routed else {
        return routed.warrants_wake();
    };

    match value {
        WorkDoneProgress::Begin(_) => {
            active.insert(token.clone());
            true
        },
        WorkDoneProgress::End(_) => {
            active.remove(token);
            true
        },
        // Inserting answers the question it asks. It reports whether the token
        // was new, which is exactly when the report has to wake, and records it
        // either way so the ones after it stay quiet.
        WorkDoneProgress::Report(_) => active.insert(token.clone()),
    }
}

/// An inbound JSON-RPC message, parsed only as far as routing it needs.
///
/// The payload fields stay as raw JSON text rather than a [`Value`] tree. A
/// `semanticTokens/full` result is hundreds of thousands of numbers, and
/// building that as boxed nodes only to walk it again into the typed struct
/// costs more than the parse itself. Holding the text defers the one parse that
/// has to happen to whoever knows the type it should be.
#[derive(Deserialize)]
struct Incoming {
    #[serde(default)]
    id: Option<Box<RawValue>>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Option<Box<RawValue>>,
    #[serde(default)]
    result: Option<Box<RawValue>>,
    #[serde(default)]
    error: Option<Box<RawValue>>,
}

/// The error payload of a failed response, taken without materializing its
/// `data`, which nothing reads structurally.
#[derive(Deserialize)]
struct IncomingError {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    message: String,
    #[serde(default)]
    data: Option<Value>,
}

/// Response bodies at or below this size are parsed where they are awaited.
///
/// A thread hop costs more than a small parse, and most responses are small. It
/// is the outliers that matter here, and they are far larger than this.
const PARSE_OFF_THREAD_BYTES: usize = 64 * 1024;

/// Deserialize a response body into `R`, off the awaiting thread when it is
/// large.
///
/// A `semanticTokens/full` result runs to hundreds of thousands of numbers, and
/// a completion list to thousands of items. Parsing either where the request is
/// awaited puts it on the run loop, between two frames, since that is where the
/// scheduler pumps a spawned future. Past [`PARSE_OFF_THREAD_BYTES`] the parse
/// goes to the blocking pool instead.
///
/// Requires a Tokio runtime for a body over that size, which is what the app
/// runs under.
async fn parse_result<R>(raw: Box<RawValue>) -> io::Result<R>
where
    R: DeserializeOwned + Send + 'static,
{
    let invalid = |err| io::Error::new(io::ErrorKind::InvalidData, err);

    if raw.get().len() <= PARSE_OFF_THREAD_BYTES {
        return serde_json::from_str(raw.get()).map_err(invalid);
    }

    tokio::task::spawn_blocking(move || serde_json::from_str::<R>(raw.get()))
        .await
        .map_err(io::Error::other)?
        .map_err(invalid)
}

/// A `semanticTokens/full` or `semanticTokens/full/delta` reply, read by its
/// field names.
///
/// lsp-types reads these replies through `#[serde(untagged)]` enums. Such an
/// enum buffers the whole value and reads it again once per variant. A token
/// array runs to hundreds of thousands of numbers, and one struct with the
/// fields of every shape reads it once, straight off the stream.
///
/// [`FullTokensReply`] and [`DeltaTokensReply`] pick the shape inside the
/// parse, so a large reply is converted on the blocking pool with the rest of
/// [`parse_result`]'s work.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TokenReplyWire {
    result_id: Option<String>,
    #[serde(default, deserialize_with = "tokens_from_u32s")]
    data: Option<Vec<SemanticToken>>,
    edits: Option<Vec<SemanticTokensEdit>>,
}

/// A `semanticTokens/full` reply as lsp-types has it.
#[derive(Deserialize)]
#[serde(try_from = "Option<TokenReplyWire>")]
struct FullTokensReply(Option<SemanticTokensResult>);

impl TryFrom<Option<TokenReplyWire>> for FullTokensReply {
    type Error = &'static str;

    fn try_from(wire: Option<TokenReplyWire>) -> Result<Self, Self::Error> {
        let Some(wire) = wire else {
            return Ok(Self(None));
        };
        let data = wire.data.ok_or("a semantic token reply without data")?;
        Ok(Self(Some(SemanticTokensResult::Tokens(SemanticTokens {
            result_id: wire.result_id,
            data,
        }))))
    }
}

/// A `semanticTokens/full/delta` reply as lsp-types has it.
///
/// The shapes are tried in lsp-types' variant order, so `data` makes the whole
/// set and `edits` makes a delta. A delta with no result id stays a delta,
/// because lsp-types fills in the missing field rather than fall through to
/// its partial delta. A delta is patched into the retained tokens, and a
/// partial delta costs a full pull.
#[derive(Deserialize)]
#[serde(try_from = "Option<TokenReplyWire>")]
struct DeltaTokensReply(Option<SemanticTokensFullDeltaResult>);

impl TryFrom<Option<TokenReplyWire>> for DeltaTokensReply {
    type Error = &'static str;

    fn try_from(wire: Option<TokenReplyWire>) -> Result<Self, Self::Error> {
        let Some(wire) = wire else {
            return Ok(Self(None));
        };
        let result_id = wire.result_id;
        let reply = match (wire.data, wire.edits) {
            (Some(data), _) => {
                SemanticTokensFullDeltaResult::Tokens(SemanticTokens { result_id, data })
            },
            (None, Some(edits)) => {
                SemanticTokensFullDeltaResult::TokensDelta(SemanticTokensDelta { result_id, edits })
            },
            (None, None) => return Err("a semantic token reply with neither data nor edits"),
        };
        Ok(Self(Some(reply)))
    }
}

/// Reads a flat token array as tokens of five numbers each.
///
/// A length that is not a multiple of five is an error, as it is in
/// lsp-types' own parse.
fn tokens_from_u32s<'de, D>(deserializer: D) -> Result<Option<Vec<SemanticToken>>, D::Error>
where
    D: Deserializer<'de>,
{
    let Some(data) = Option::<Vec<u32>>::deserialize(deserializer)? else {
        return Ok(None);
    };
    let (tokens, rest) = data.as_chunks::<5>();
    if !rest.is_empty() {
        return Err(de::Error::custom(
            "semantic token data is not a whole number of tokens",
        ));
    }

    Ok(Some(
        tokens
            .iter()
            .map(
                |&[
                    delta_line,
                    delta_start,
                    length,
                    token_type,
                    token_modifiers_bitset,
                ]| {
                    SemanticToken {
                        delta_line,
                        delta_start,
                        length,
                        token_type,
                        token_modifiers_bitset,
                    }
                },
            )
            .collect(),
    ))
}

/// Classify one JSON-RPC message by its shape. An `id` without a `method` is a
/// response to us. A `method` with an `id` is a server request. A `method`
/// without an `id` is a notification.
///
/// `body` is the frame's bytes, which JSON-RPC requires to be UTF-8. Anything
/// else, or anything that does not parse, is ignored.
fn classify(body: &[u8]) -> Routed {
    let Ok(text) = std::str::from_utf8(body) else {
        tracing::warn!(target: "stoat::lsp", "dropping non-utf8 lsp frame");
        return Routed::Ignore;
    };
    let Ok(message) = serde_json::from_str::<Incoming>(text) else {
        tracing::warn!(target: "stoat::lsp", "dropping unparseable lsp frame");
        return Routed::Ignore;
    };

    match (message.method, message.id) {
        (None, Some(id)) => {
            let Ok(id) = serde_json::from_str::<i64>(id.get()) else {
                return Routed::Ignore;
            };
            match message.error {
                Some(error) => Routed::Response {
                    id,
                    result: Err(parse_response_error(&error)),
                },
                None => Routed::Response {
                    id,
                    result: Ok(message.result.unwrap_or_else(null_raw)),
                },
            }
        },
        (Some(method), Some(id)) => {
            let Ok(id) = serde_json::from_str::<NumberOrString>(id.get()) else {
                return Routed::Ignore;
            };
            let params = message.params.unwrap_or_else(null_raw);
            Routed::Incoming(classify_incoming(id, &method, &params))
        },
        (Some(method), None) => match classify_notification(&method, message.params.as_deref()) {
            Some(notification) => Routed::Notification(notification),
            None => Routed::Ignore,
        },
        (None, None) => Routed::Ignore,
    }
}

/// The raw JSON `null`, for a message that named no payload where one is
/// expected.
fn null_raw() -> Box<RawValue> {
    RawValue::from_string("null".to_owned()).expect("null is valid json")
}

fn parse_response_error(error: &RawValue) -> LspResponseError {
    let parsed: IncomingError = serde_json::from_str(error.get()).unwrap_or(IncomingError {
        code: 0,
        message: String::new(),
        data: None,
    });
    LspResponseError {
        code: parsed.code,
        message: parsed.message,
        data: parsed.data,
    }
}

fn classify_incoming(id: NumberOrString, method: &str, params: &RawValue) -> IncomingRequest {
    match method {
        "window/showMessageRequest" => decode(id, method, params, |id, params| {
            IncomingRequest::ShowMessageRequest { id, params }
        }),
        "window/workDoneProgress/create" => decode(id, method, params, |id, params| {
            IncomingRequest::WorkDoneProgressCreate { id, params }
        }),
        "client/registerCapability" => decode(id, method, params, |id, params| {
            IncomingRequest::RegisterCapability { id, params }
        }),
        "client/unregisterCapability" => decode(id, method, params, |id, params| {
            IncomingRequest::UnregisterCapability { id, params }
        }),
        "workspace/configuration" => decode(id, method, params, |id, params| {
            IncomingRequest::WorkspaceConfiguration { id, params }
        }),
        "workspace/applyEdit" => decode(id, method, params, |id, params| {
            IncomingRequest::WorkspaceApplyEdit { id, params }
        }),
        "workspace/semanticTokens/refresh" => IncomingRequest::SemanticTokensRefresh { id },
        "workspace/diagnostic/refresh" => IncomingRequest::DiagnosticRefresh { id },
        "workspace/inlayHint/refresh" => IncomingRequest::InlayHintRefresh { id },
        _ => IncomingRequest::Unknown {
            id,
            method: method.to_owned(),
            params: serde_json::from_str(params.get()).unwrap_or(Value::Null),
        },
    }
}

/// Deserialize `params` into the typed request `build` wants, falling back to
/// [`IncomingRequest::Unknown`] when they do not fit.
///
/// The fallback carries no params. Nothing reads them: an `Unknown` is answered
/// "method not found" whatever it holds.
fn decode<T: DeserializeOwned>(
    id: NumberOrString,
    method: &str,
    params: &RawValue,
    build: impl FnOnce(NumberOrString, T) -> IncomingRequest,
) -> IncomingRequest {
    match serde_json::from_str(params.get()) {
        Ok(params) => build(id, params),
        Err(_) => IncomingRequest::Unknown {
            id,
            method: method.to_owned(),
            params: Value::Null,
        },
    }
}

fn classify_notification(method: &str, params: Option<&RawValue>) -> Option<LspNotification> {
    let params = params?;
    match method {
        "textDocument/publishDiagnostics" => {
            let params: PublishDiagnosticsParams = serde_json::from_str(params.get()).ok()?;
            Some(LspNotification::Diagnostics {
                uri: params.uri,
                diagnostics: params.diagnostics,
                version: params.version,
            })
        },
        "$/progress" => {
            let params: ProgressParams = serde_json::from_str(params.get()).ok()?;
            let ProgressParamsValue::WorkDone(value) = params.value;
            Some(LspNotification::Progress {
                token: params.token,
                value,
            })
        },
        "window/logMessage" => {
            let params: LogMessageParams = serde_json::from_str(params.get()).ok()?;
            Some(LspNotification::LogMessage {
                typ: params.typ,
                message: params.message,
            })
        },
        "window/showMessage" => {
            let params: ShowMessageParams = serde_json::from_str(params.get()).ok()?;
            Some(LspNotification::ShowMessage {
                typ: params.typ,
                message: params.message,
            })
        },
        "$/logTrace" => {
            let params: Value = serde_json::from_str(params.get()).ok()?;
            let message = params.get("message")?.as_str()?.to_owned();
            let verbose = params
                .get("verbose")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Some(LspNotification::LogTrace { message, verbose })
        },
        _ => None,
    }
}

/// The params of the handshake.
///
/// The claims about pulled diagnostics go only to a server that the editor asks
/// for them. A server that finds them waits to be asked, so without a pull its
/// diagnostics would never show.
fn initialize_params(root_uri: Option<Uri>, pulls_diagnostics: bool) -> serde_json::Result<Value> {
    // root_uri is deprecated upstream in favor of workspace_folders, but it
    // is the field this trait's contract hands us and every server still
    // accepts it.
    #[allow(deprecated)]
    let params = InitializeParams {
        process_id: Some(std::process::id()),
        root_uri,
        capabilities: client_capabilities(),
        ..Default::default()
    };

    let mut params = serde_json::to_value(params)?;
    if pulls_diagnostics {
        let claims = &mut params["capabilities"];
        claims["textDocument"]["diagnostic"] =
            json!({"dynamicRegistration": false, "relatedDocumentSupport": false});
        // The protocol's key is `diagnostics`. lsp_types spells it `diagnostic`,
        // which is where a server built on that crate looks for the claim.
        for key in ["diagnostics", "diagnostic"] {
            claims["workspace"][key] = json!({"refreshSupport": true});
        }
    }
    Ok(params)
}

/// The client capabilities stoat advertises during initialization, matching the
/// features its action layer actually consumes.
fn client_capabilities() -> ClientCapabilities {
    ClientCapabilities {
        workspace: Some(WorkspaceClientCapabilities {
            configuration: Some(true),
            apply_edit: Some(true),
            workspace_edit: Some(WorkspaceEditClientCapabilities {
                document_changes: Some(true),
                resource_operations: Some(vec![
                    ResourceOperationKind::Create,
                    ResourceOperationKind::Rename,
                    ResourceOperationKind::Delete,
                ]),
                failure_handling: Some(FailureHandlingKind::Abort),
                ..Default::default()
            }),
            workspace_folders: Some(true),
            execute_command: Some(DynamicRegistrationClientCapabilities {
                dynamic_registration: Some(false),
            }),
            symbol: Some(WorkspaceSymbolClientCapabilities {
                dynamic_registration: Some(false),
                ..Default::default()
            }),
            did_change_watched_files: Some(DidChangeWatchedFilesClientCapabilities {
                dynamic_registration: Some(true),
                relative_pattern_support: Some(true),
            }),
            semantic_tokens: Some(SemanticTokensWorkspaceClientCapabilities {
                refresh_support: Some(true),
            }),
            inlay_hint: Some(InlayHintWorkspaceClientCapabilities {
                refresh_support: Some(true),
            }),
            ..Default::default()
        }),
        text_document: Some(TextDocumentClientCapabilities {
            completion: Some(CompletionClientCapabilities {
                completion_item: Some(CompletionItemCapability {
                    snippet_support: Some(true),
                    insert_replace_support: Some(true),
                    resolve_support: Some(CompletionItemCapabilityResolveSupport {
                        properties: vec![
                            "documentation".to_owned(),
                            "detail".to_owned(),
                            "additionalTextEdits".to_owned(),
                        ],
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            hover: Some(HoverClientCapabilities {
                content_format: Some(vec![MarkupKind::Markdown, MarkupKind::PlainText]),
                ..Default::default()
            }),
            declaration: Some(GotoCapability {
                link_support: Some(true),
                ..Default::default()
            }),
            definition: Some(GotoCapability {
                link_support: Some(true),
                ..Default::default()
            }),
            type_definition: Some(GotoCapability {
                link_support: Some(true),
                ..Default::default()
            }),
            implementation: Some(GotoCapability {
                link_support: Some(true),
                ..Default::default()
            }),
            references: Some(ReferenceClientCapabilities {
                dynamic_registration: Some(false),
            }),
            document_symbol: Some(DocumentSymbolClientCapabilities {
                hierarchical_document_symbol_support: Some(true),
                ..Default::default()
            }),
            code_action: Some(CodeActionClientCapabilities {
                code_action_literal_support: Some(CodeActionLiteralSupport {
                    code_action_kind: CodeActionKindLiteralSupport {
                        value_set: vec![
                            "".to_owned(),
                            "quickfix".to_owned(),
                            "refactor".to_owned(),
                            "refactor.extract".to_owned(),
                            "refactor.inline".to_owned(),
                            "refactor.rewrite".to_owned(),
                            "source".to_owned(),
                            "source.organizeImports".to_owned(),
                        ],
                    },
                }),
                data_support: Some(true),
                resolve_support: Some(CodeActionCapabilityResolveSupport {
                    properties: vec!["edit".to_owned()],
                }),
                ..Default::default()
            }),
            rename: Some(RenameClientCapabilities {
                prepare_support: Some(true),
                ..Default::default()
            }),
            range_formatting: Some(DynamicRegistrationClientCapabilities {
                dynamic_registration: Some(false),
            }),
            publish_diagnostics: Some(PublishDiagnosticsClientCapabilities {
                version_support: Some(true),
                tag_support: Some(TagSupport {
                    value_set: vec![DiagnosticTag::UNNECESSARY],
                }),
                ..Default::default()
            }),
            inlay_hint: Some(InlayHintClientCapabilities {
                dynamic_registration: Some(false),
                resolve_support: None,
            }),
            ..Default::default()
        }),
        window: Some(WindowClientCapabilities {
            work_done_progress: Some(true),
            show_message: Some(ShowMessageRequestClientCapabilities {
                message_action_item: None,
            }),
            ..Default::default()
        }),
        general: Some(GeneralClientCapabilities {
            position_encodings: Some(vec![
                PositionEncodingKind::UTF8,
                PositionEncodingKind::UTF16,
            ]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Arc, AtomicI64, AtomicUsize, Child, Command, DeltaTokensReply, DeserializeOwned,
        DiagnosticTag, Duration, Envelope, FrameDecoder, FullTokensReply, HashSet, Instant,
        LocalLsp, Mutex, Notify, NumberOrString, Ordering, Path, PendingMap, REAP_TIMEOUT,
        Receiver, Routed, SHUTDOWN_REQUEST_TIMEOUT, SemanticTokensFullDeltaResult,
        SemanticTokensResult, ServerCapabilities, Stdio, TextProtoLog, TokioMutex,
        WRITE_STALL_THRESHOLD, client_capabilities, initialize_params, io, mpsc, oneshot,
        reader_loop, reap_child, transcript_slug, transcript_stem, unbounded_channel, wakes_for,
        write_framed, writer_loop,
    };
    use crate::{IncomingRequest, LspHost, LspNotification, LspResponseError};
    use futures::future;
    use serde_json::{Value, json};
    use std::{
        pin::Pin,
        task::{Wake, Waker},
    };

    /// `body` framed the way the transport frames it on its way to the child.
    fn encode_message(body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        write_framed(&mut out, body).expect("writing to a vec cannot fail");
        out
    }

    /// [`classify`] over a message written as a `json!` literal, which is how
    /// these fixtures read most clearly. The transport hands it frame bytes.
    fn classify(message: Value) -> Routed {
        super::classify(serde_json::to_vec(&message).expect("serializes").as_slice())
    }

    fn decode_one(bytes: &[u8]) -> Vec<u8> {
        let mut decoder = FrameDecoder::new();
        decoder.push(bytes);
        decoder.next_body().expect("one complete body")
    }

    #[tokio::test]
    async fn a_server_that_ignores_exit_is_killed_and_waited_on() {
        let child = Mutex::new(
            Command::new("sleep")
                .arg("30")
                .spawn()
                .expect("spawn a child that outlives the bound"),
        );

        let started = Instant::now();
        let exited = reap_child(&child, Duration::from_millis(50), Duration::from_millis(10)).await;

        assert!(!exited, "the child was still running when the bound passed");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the reap returns on its own bound, not the child's lifetime"
        );
        assert!(
            matches!(
                child.lock().expect("child poisoned").try_wait(),
                Ok(Some(_))
            ),
            "the killed child is waited on rather than left a zombie"
        );
    }

    #[tokio::test]
    async fn a_server_that_exits_is_not_waited_out() {
        let child = Mutex::new(
            Command::new("true")
                .spawn()
                .expect("spawn a child that exits at once"),
        );

        let exited = reap_child(&child, Duration::from_secs(5), Duration::from_millis(10)).await;

        assert!(exited, "the child went on its own inside the bound");
    }

    /// The quit bounds every shutdown together and drops one that overruns the
    /// bound wherever it stands. A stall at quit spends that bound before the
    /// shutdown reaches its own kill, and the shutdown must still end the
    /// server and reap it.
    ///
    /// The first cut lands in the unanswered `shutdown` request. The second
    /// lands in the reap's wait for an exit that the child never makes.
    #[tokio::test]
    async fn a_shutdown_cut_short_still_reaps_the_server() {
        for cut_at in [
            SHUTDOWN_REQUEST_TIMEOUT / 5,
            SHUTDOWN_REQUEST_TIMEOUT + REAP_TIMEOUT / 2,
        ] {
            let (lsp, _writer_rx) = unanswered_transport();
            let pid = libc::pid_t::try_from(lsp.child.lock().expect("child poisoned").id())
                .expect("the pid fits a pid_t");

            let cut = tokio::time::timeout(cut_at, lsp.shutdown()).await;
            assert!(cut.is_err(), "nothing answers, so {cut_at:?} cuts in");

            // SAFETY: signal 0 delivers nothing. The call only checks whether
            // the pid names a process, which a zombie still does.
            let signaled = unsafe { libc::kill(pid, 0) };
            assert_eq!(
                (signaled, io::Error::last_os_error().raw_os_error()),
                (-1, Some(libc::ESRCH)),
                "a shutdown dropped at {cut_at:?} kills the child and waits on it",
            );
        }
    }

    /// The binary exits without dropping the host, so the shutdown is the last
    /// chance to write out the frames that each transcript's buffer holds.
    #[tokio::test]
    async fn a_shutdown_writes_both_transcripts_out() {
        let dir = tempfile::tempdir().expect("a scratch dir");
        let (tx_path, rx_path) = (dir.path().join("tx.jsonl"), dir.path().join("rx.jsonl"));
        let (mut lsp, _writer_rx) = unanswered_transport();
        lsp.tx_transcript = Some(TextProtoLog::create_at(&tx_path).expect("a tx transcript"));
        let rx_transcript = Arc::new(TextProtoLog::create_at(&rx_path).expect("an rx transcript"));
        rx_transcript.record(r#"{"jsonrpc":"2.0","method":"window/logMessage"}"#);
        lsp.rx_transcript = Some(rx_transcript);

        lsp.shutdown().await.expect("a shutdown reports no error");

        assert_eq!(
            [transcript_methods(&tx_path), transcript_methods(&rx_path)],
            [
                vec!["shutdown", "$/cancelRequest", "exit"],
                vec!["window/logMessage"]
            ],
            "nothing answers the shutdown, so its timeout cancels it before the exit",
        );
    }

    /// The `method` of each frame in the transcript file at `path`, in order.
    fn transcript_methods(path: &Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .expect("a transcript file")
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|frame| frame.get("method")?.as_str().map(str::to_string))
            .collect()
    }

    /// A transport whose outgoing frames the test reads.
    ///
    /// The frame a cancel writes goes to the writer thread, so a test that
    /// wants to see it has to hold the other end of that channel. No reader
    /// thread runs, so nothing ever answers a request, which is the state these
    /// tests are about. The child is a sleep the way [`reap_child`]'s own tests
    /// spawn one, since the struct needs one and nothing here speaks to it.
    fn unanswered_transport() -> (LocalLsp, Receiver<Vec<u8>>) {
        let (writer_tx, writer_rx) = mpsc::channel();
        let (_notif_tx, notif_rx) = unbounded_channel();
        let (_incoming_tx, incoming_rx) = unbounded_channel();

        let lsp = LocalLsp {
            writer_tx,
            write_queue_depth: Arc::new(AtomicUsize::new(0)),
            child: Mutex::new(
                Command::new("sleep")
                    .arg("30")
                    .spawn()
                    .expect("a child the transport never speaks to"),
            ),
            next_id: AtomicI64::new(1),
            pending: Default::default(),
            notif_rx: TokioMutex::new(notif_rx),
            incoming_rx: TokioMutex::new(incoming_rx),
            capabilities: Mutex::new(Arc::new(ServerCapabilities::default())),
            pulls_diagnostics: true,
            tx_transcript: None,
            rx_transcript: None,
        };
        (lsp, writer_rx)
    }

    /// The senders run on the run loop's own thread. A queue that blocked when
    /// full would stop the editor for as long as a server kept its stdin
    /// unread, taking the input, the frames, and the pty drain with it.
    #[test]
    fn a_backlog_past_the_stall_threshold_never_blocks_a_sender() {
        let (lsp, writer_rx) = unanswered_transport();
        let sent = WRITE_STALL_THRESHOLD * 2;

        for _ in 0..sent {
            lsp.notify("textDocument/didChange", json!({}))
                .expect("queueing answers without a writer");
        }

        assert_eq!(
            lsp.write_queue_depth.load(Ordering::Relaxed),
            sent,
            "no writer thread runs here, so every body is still queued",
        );
        assert_eq!(written_methods(&writer_rx).len(), sent);
    }

    /// The writer lowers the count as it drains, so the backlog the warning
    /// reads is what is still waiting rather than everything ever sent.
    #[test]
    fn the_writer_lowers_the_backlog_as_it_drains() {
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("a child that reads whatever it is given");
        let stdin = child.stdin.take().expect("stdin was piped");

        let (tx, rx) = mpsc::channel();
        let depth = Arc::new(AtomicUsize::new(0));
        let writer = std::thread::spawn({
            let depth = depth.clone();
            let pending: PendingMap = Default::default();
            move || writer_loop(stdin, rx, pending, depth)
        });

        for _ in 0..8 {
            depth.fetch_add(1, Ordering::Relaxed);
            tx.send(b"{}".to_vec()).expect("the writer is running");
        }
        drop(tx);
        writer
            .join()
            .expect("the writer ends once the queue closes");

        // The writer drops the stdin it owns on its way out, so the child sees
        // the end of its input and goes without being killed.
        child.wait().expect("the child exits once its input closes");

        assert_eq!(
            depth.load(Ordering::Relaxed),
            0,
            "every body it wrote it also counted off",
        );
    }

    /// A waker that records whether the pending map was free each time it ran.
    ///
    /// A request's real waker drops the request in place once the request's
    /// executor is gone, and the request's cancel guard then locks the map.
    /// That waker deadlocks a thread that holds the lock. The probe only tries
    /// the lock, so it reports the state in which the real waker hangs.
    struct LockProbe {
        pending: PendingMap,
        runs: Mutex<Vec<bool>>,
    }

    impl Wake for LockProbe {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            let free = self.pending.try_lock().is_ok();
            self.runs.lock().expect("probe poisoned").push(free);
        }
    }

    /// Registers request `id` in `pending` with its receiver parked behind a
    /// [`LockProbe`], the way an awaiting request parks its task.
    ///
    /// The receiver goes back to the caller, because a sender wakes nothing
    /// once its receiver is gone.
    fn probed_request(pending: PendingMap, id: i64) -> (impl Sized, Arc<LockProbe>) {
        let (tx, mut rx) = oneshot::channel();
        pending.lock().expect("pending map").insert(id, tx);

        let probe = Arc::new(LockProbe {
            pending,
            runs: Mutex::new(Vec::new()),
        });
        let waker = Waker::from(probe.clone());
        let mut cx = std::task::Context::from_waker(&waker);
        assert!(
            Pin::new(&mut rx).poll(&mut cx).is_pending(),
            "nothing answers the request yet",
        );
        (rx, probe)
    }

    /// A request that still waits when the writer ends fails then, and its
    /// waker runs with the map already released.
    #[test]
    fn the_writer_fails_a_waiting_request_with_the_map_released() {
        let pending: PendingMap = Default::default();
        let (_rx, probe) = probed_request(pending.clone(), 1);
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("a child that reads whatever it is given");
        let stdin = child.stdin.take().expect("stdin was piped");

        let (bodies, queue) = mpsc::channel();
        drop(bodies);
        writer_loop(stdin, queue, pending, Arc::new(AtomicUsize::new(0)));
        child.wait().expect("the child exits once its input closes");

        assert_eq!(
            *probe.runs.lock().expect("probe poisoned"),
            [true],
            "the request woke once, with the map free",
        );
    }

    /// A response reaches its waiting request with the map already released.
    #[test]
    fn the_reader_hands_a_response_over_with_the_map_released() {
        let pending: PendingMap = Default::default();
        let (_rx, probe) = probed_request(pending.clone(), 1);
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("a child that echoes whatever it is given");
        let mut stdin = child.stdin.take().expect("stdin was piped");
        write_framed(&mut stdin, br#"{"jsonrpc":"2.0","id":1,"result":null}"#)
            .expect("the child takes the response");
        drop(stdin);

        read_to_the_end(child, pending, None);

        assert_eq!(
            *probe.runs.lock().expect("probe poisoned"),
            [true],
            "the request woke once, with the map free",
        );
    }

    /// Runs the reader over everything that `child` writes.
    fn read_to_the_end(
        mut child: Child,
        pending: PendingMap,
        transcript: Option<Arc<TextProtoLog>>,
    ) {
        let (notif_tx, _notif_rx) = unbounded_channel();
        let (incoming_tx, _incoming_rx) = unbounded_channel();
        let stdout = child.stdout.take().expect("stdout was piped");
        reader_loop(
            stdout,
            pending,
            notif_tx,
            incoming_tx,
            transcript,
            Arc::new(Notify::new()),
        );
        child.wait().expect("the child exits");
    }

    /// A server program that prints an error and exits never answers its
    /// `initialize`.
    #[test]
    fn the_reader_fails_a_waiting_request_with_the_map_released() {
        let pending: PendingMap = Default::default();
        let (_rx, probe) = probed_request(pending.clone(), 1);
        let child = Command::new("true")
            .stdout(Stdio::piped())
            .spawn()
            .expect("a child that exits with no word");

        read_to_the_end(child, pending, None);

        assert_eq!(
            *probe.runs.lock().expect("probe poisoned"),
            [true],
            "the request should wake once, with the map free",
        );
    }

    /// The host keeps a handle to the incoming transcript, so the end of the
    /// reader drops no last handle. A server that exits mid-session must still
    /// leave its last frames on disk.
    #[test]
    fn a_server_that_exits_leaves_its_last_frames_on_disk() {
        let dir = tempfile::tempdir().expect("a scratch dir");
        let path = dir.path().join("rx.jsonl");
        let transcript = Arc::new(TextProtoLog::create_at(&path).expect("an rx transcript"));
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("a child that echoes whatever it is given");
        let mut stdin = child.stdin.take().expect("stdin was piped");
        write_framed(
            &mut stdin,
            br#"{"jsonrpc":"2.0","method":"window/logMessage","params":{"type":3,"message":"bye"}}"#,
        )
        .expect("the child takes the frame");
        drop(stdin);

        read_to_the_end(child, Default::default(), Some(transcript.clone()));

        assert_eq!(transcript_methods(&path), ["window/logMessage"]);
    }

    /// The method names the transport wrote, in order.
    fn written_methods(rx: &Receiver<Vec<u8>>) -> Vec<String> {
        rx.try_iter()
            .filter_map(|body: Vec<u8>| serde_json::from_slice::<Value>(&body).ok())
            .filter_map(|msg| msg.get("method")?.as_str().map(str::to_string))
            .collect()
    }

    /// A request nobody awaits any more is one the server must stop working on.
    /// The drop alone leaves it computing an answer that is already superseded,
    /// which is where a slow server spends its time.
    #[tokio::test]
    async fn a_dropped_request_cancels_itself_with_the_server() {
        let (lsp, writer_rx) = unanswered_transport();

        {
            let pending = std::pin::pin!(lsp.request::<_, Value>("textDocument/hover", json!({})));
            // One poll to send the request and reach the await, then dropped
            // the way a superseded task is.
            let waker = futures::task::noop_waker();
            let mut cx = std::task::Context::from_waker(&waker);
            assert!(
                pending.poll(&mut cx).is_pending(),
                "nothing answers, so it waits",
            );
        }

        assert_eq!(
            written_methods(&writer_rx),
            ["textDocument/hover", "$/cancelRequest"],
            "the drop told the server to stop",
        );
        assert!(
            lsp.pending.lock().expect("pending map").is_empty(),
            "and left nothing waiting for a response",
        );
        let _ = lsp.child.lock().expect("child").kill();
    }

    /// A request that got its answer has nothing to cancel, and a cancel for an
    /// id the server already answered is a message it has to reason about.
    #[tokio::test]
    async fn an_answered_request_cancels_nothing() {
        let (lsp, writer_rx) = unanswered_transport();

        let mut pending = std::pin::pin!(lsp.request::<_, Value>("textDocument/hover", json!({})));
        let waker = futures::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        assert!(
            pending.as_mut().poll(&mut cx).is_pending(),
            "the request is waiting on a response",
        );

        // Stands in for the reader thread routing a response back.
        let (_, answered) = lsp
            .pending
            .lock()
            .expect("pending map")
            .drain()
            .next()
            .expect("the request registered itself");
        let raw = serde_json::value::to_raw_value(&json!({})).expect("serializes");
        answered.send(Ok(raw)).expect("the request still awaits");

        assert!(
            pending.as_mut().poll(&mut cx).is_ready(),
            "and finishes on it",
        );

        assert_eq!(
            written_methods(&writer_rx),
            ["textDocument/hover"],
            "the request went out and nothing cancelled it",
        );
        let _ = lsp.child.lock().expect("child").kill();
    }

    /// The code and the data of a refusal say whether to ask again.
    #[tokio::test]
    async fn a_refused_request_carries_the_servers_answer() {
        let (lsp, _writer_rx) = unanswered_transport();
        let refusal = LspResponseError {
            code: -32802,
            message: "cancelled".to_string(),
            data: Some(json!({"retriggerRequest": true})),
        };

        let request = lsp.request::<_, Value>("textDocument/diagnostic", json!({}));
        let answer = async {
            let mut pending = lsp.pending.lock().expect("pending map");
            let (_, waiting) = pending.drain().next().expect("one request waits");
            waiting
                .send(Err(refusal.clone()))
                .expect("the request still awaits");
        };
        let (answered, ()) = future::join(request, answer).await;

        let err = answered.expect_err("a refusal is an error");
        let held = err.get_ref().and_then(|err| err.downcast_ref());
        assert_eq!(
            (err.to_string().as_str(), held),
            ("lsp error -32802: cancelled", Some(&refusal))
        );
        let _ = lsp.child.lock().expect("child").kill();
    }

    /// A semantic-token response runs to hundreds of thousands of numbers, and
    /// the value it parses to has to be the same one whichever side of the
    /// size bound it lands on.
    #[tokio::test]
    async fn a_large_result_parses_to_what_a_small_one_would() {
        let numbers: Vec<u32> = (0..40_000).collect();
        let body = serde_json::value::to_raw_value(&numbers).expect("serializes");
        assert!(
            body.get().len() > super::PARSE_OFF_THREAD_BYTES,
            "the fixture has to reach the off-thread branch",
        );

        let parsed: Vec<u32> = super::parse_result(body).await.expect("parses");
        assert_eq!(parsed, numbers, "the off-thread parse returns the value");

        let small = serde_json::value::to_raw_value(&[1u32, 2, 3]).expect("serializes");
        let parsed: Vec<u32> = super::parse_result(small).await.expect("parses");
        assert_eq!(parsed, [1, 2, 3], "and so does the one parsed in place");
    }

    /// A body that does not fit `R` is a protocol error either side of the
    /// bound, and the join that carries the large one back must not turn it
    /// into something else.
    #[tokio::test]
    async fn a_result_that_does_not_fit_is_invalid_data_at_either_size() {
        let big = serde_json::value::to_raw_value(&vec!["text"; 20_000]).expect("serializes");
        assert!(big.get().len() > super::PARSE_OFF_THREAD_BYTES);

        let kinds = [
            super::parse_result::<Vec<u32>>(big)
                .await
                .expect_err("strings do not fit u32")
                .kind(),
            super::parse_result::<Vec<u32>>(
                serde_json::value::to_raw_value(&["text"]).expect("serializes"),
            )
            .await
            .expect_err("strings do not fit u32")
            .kind(),
        ];
        assert_eq!(
            kinds,
            [io::ErrorKind::InvalidData; 2],
            "both sizes report the parse failure as invalid data",
        );
    }

    /// [`super::parse_result`] over a reply written as a `json!` literal.
    async fn parse_reply<R: DeserializeOwned + Send + 'static>(reply: &Value) -> io::Result<R> {
        super::parse_result(serde_json::value::to_raw_value(reply).expect("serializes")).await
    }

    /// Each shape a server sends parses through the wire struct to what
    /// lsp-types' own parse of the same JSON gives.
    #[tokio::test]
    async fn token_replies_parse_to_what_lsp_types_parses() {
        let edits = json!([
            {"start": 5, "deleteCount": 5, "data": [1, 1, 1, 1, 0]},
            {"start": 0, "deleteCount": 0},
        ]);
        let tokens = json!({"resultId": "7", "data": [0, 4, 3, 1, 0, 2, 0, 5, 2, 1]});
        let delta = json!({"resultId": "8", "edits": edits});
        let unnamed_delta = json!({"edits": edits});
        let both = json!({"resultId": "9", "data": [1, 0, 2, 3, 0], "edits": edits});

        for reply in [&tokens, &Value::Null] {
            let FullTokensReply(wire) = parse_reply(reply).await.expect("parses");
            let typed: Option<SemanticTokensResult> =
                serde_json::from_value(reply.clone()).expect("parses");
            assert_eq!(wire, typed, "full reply {reply}");
        }
        for reply in [&tokens, &delta, &unnamed_delta, &both, &Value::Null] {
            let DeltaTokensReply(wire) = parse_reply(reply).await.expect("parses");
            let typed: Option<SemanticTokensFullDeltaResult> =
                serde_json::from_value(reply.clone()).expect("parses");
            assert_eq!(wire, typed, "delta reply {reply}");
        }
    }

    /// A token array that is not a whole number of tokens, and a reply with
    /// neither shape's field, are protocol errors for both requests.
    #[tokio::test]
    async fn malformed_token_replies_are_invalid_data() {
        let ragged = json!({"resultId": "7", "data": [0, 4, 3, 1]});
        let shapeless = json!({"resultId": "7"});
        let mut kinds = Vec::new();
        for reply in [&ragged, &shapeless] {
            kinds.push(
                parse_reply::<FullTokensReply>(reply)
                    .await
                    .err()
                    .map(|err| err.kind()),
            );
            kinds.push(
                parse_reply::<DeltaTokensReply>(reply)
                    .await
                    .err()
                    .map(|err| err.kind()),
            );
        }
        assert_eq!(kinds, [Some(io::ErrorKind::InvalidData); 4]);
    }

    #[test]
    fn transcript_slug_keeps_alphanumerics_and_dashes_the_rest() {
        assert_eq!(transcript_slug("rustanalyzer"), "rustanalyzer");
        assert_eq!(transcript_slug("rust-analyzer"), "rust-analyzer");
        assert_eq!(transcript_slug("clangd 15.0"), "clangd-15-0");
        assert_eq!(transcript_slug("a_b.c/d"), "a-b-c-d");
    }

    #[test]
    fn transcript_stem_reuses_the_process_stem_or_falls_back_to_pid() {
        assert_eq!(
            transcript_stem(Some("stoatty-a-stoat-b"), 12345, "rust-analyzer"),
            "stoatty-a-stoat-b-lsp-rust-analyzer"
        );
        assert_eq!(
            transcript_stem(None, 12345, "rust-analyzer"),
            "lsp-12345-rust-analyzer"
        );
    }

    #[test]
    fn framing_round_trips_a_body() {
        let body = br#"{"jsonrpc":"2.0","id":1}"#;
        assert_eq!(decode_one(&encode_message(body)), body);
    }

    /// Serializing the typed envelope replaces a `json!` tree, and a server
    /// reads the bytes rather than the type, so the document those bytes spell
    /// has to be the one this transport has always sent, field order included.
    /// The map it replaced serialized its keys sorted, so the envelope declares
    /// them in that order rather than the order they read naturally in.
    #[test]
    fn the_envelope_serializes_the_document_the_value_tree_did() {
        let params = json!({ "textDocument": { "uri": "file:///a.rs" }, "n": 1 });

        let request = serde_json::to_vec(&Envelope {
            jsonrpc: "2.0",
            id: Some(7),
            method: "textDocument/hover",
            params: &params,
        })
        .expect("serializes");
        assert_eq!(
            request,
            serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "textDocument/hover",
                "params": params,
            }))
            .expect("serializes"),
        );

        let notification = serde_json::to_vec(&Envelope {
            jsonrpc: "2.0",
            id: None,
            method: "textDocument/didOpen",
            params: &params,
        })
        .expect("serializes");
        assert_eq!(
            notification,
            serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": params,
            }))
            .expect("serializes"),
            "a notification carries no id at all rather than a null one",
        );
    }

    #[test]
    fn decoder_reassembles_a_header_split_across_pushes() {
        let framed = encode_message(br#"{"id":7}"#);
        let (head, tail) = framed.split_at(6);

        let mut decoder = FrameDecoder::new();
        decoder.push(head);
        assert!(decoder.next_body().is_none(), "header alone is incomplete");
        decoder.push(tail);
        assert_eq!(decoder.next_body().unwrap(), br#"{"id":7}"#);
    }

    #[test]
    fn decoder_yields_two_messages_from_one_push() {
        let mut stream = encode_message(br#"{"id":1}"#);
        stream.extend_from_slice(&encode_message(br#"{"id":2}"#));

        let mut decoder = FrameDecoder::new();
        decoder.push(&stream);
        assert_eq!(decoder.next_body().unwrap(), br#"{"id":1}"#);
        assert_eq!(decoder.next_body().unwrap(), br#"{"id":2}"#);
        assert!(decoder.next_body().is_none());
    }

    #[test]
    fn classify_routes_a_response_to_its_id() {
        let message = json!({"jsonrpc": "2.0", "id": 5, "result": {"ok": true}});
        match classify(message) {
            Routed::Response { id, result } => {
                assert_eq!(id, 5);
                assert_eq!(result.unwrap().get(), r#"{"ok":true}"#);
            },
            _ => panic!("expected a response"),
        }
    }

    #[test]
    fn classify_routes_an_error_response() {
        let message = json!({
            "jsonrpc": "2.0",
            "id": 9,
            "error": {"code": -32601, "message": "method not found"},
        });
        match classify(message) {
            Routed::Response {
                id,
                result: Err(err),
            } => {
                assert_eq!(id, 9);
                assert_eq!(err.code, -32601);
                assert_eq!(err.message, "method not found");
            },
            _ => panic!("expected an error response"),
        }
    }

    #[test]
    fn classify_routes_publish_diagnostics_as_a_notification() {
        let message = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {"uri": "file:///a.rs", "diagnostics": []},
        });
        match classify(message) {
            Routed::Notification(LspNotification::Diagnostics { diagnostics, .. }) => {
                assert!(diagnostics.is_empty());
            },
            _ => panic!("expected a diagnostics notification"),
        }
    }

    #[test]
    fn only_the_notifications_the_drain_traces_skip_the_wake() {
        let notification = |method: &str, params: Value| {
            json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": params,
            })
        };
        let frames = [
            notification(
                "window/logMessage",
                json!({"type": 3, "message": "indexing"}),
            ),
            notification("$/logTrace", json!({"message": "textDocument/hover"})),
            notification(
                "textDocument/publishDiagnostics",
                json!({"uri": "file:///a.rs", "diagnostics": []}),
            ),
            notification("window/showMessage", json!({"type": 1, "message": "boom"})),
            notification("$/progress", json!({"token": 1, "value": {"kind": "end"}})),
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "workspace/configuration",
                "params": {"items": []},
            }),
        ];

        let wakes: Vec<bool> = frames
            .into_iter()
            .map(|frame| classify(frame).warrants_wake())
            .collect();

        assert_eq!(
            wakes,
            [false, false, true, true, true, true],
            "only the log and trace notifications the drain traces skip the wake",
        );
    }

    #[test]
    fn a_progress_report_wakes_only_while_its_token_is_new() {
        let progress = |token: i32, value: Value| {
            json!({
                "jsonrpc": "2.0",
                "method": "$/progress",
                "params": {"token": token, "value": value},
            })
        };
        let report = json!({"kind": "report", "message": "crate 3/9"});
        let frames = [
            progress(1, json!({"kind": "begin", "title": "indexing"})),
            progress(1, report.clone()),
            progress(1, report.clone()),
            // No begin arrived for token 2, so the report is what synthesizes
            // its entry and starts the spinner the later ones ride on.
            progress(2, report.clone()),
            progress(2, report.clone()),
            progress(1, json!({"kind": "end"})),
            progress(1, report),
        ];

        let mut active = HashSet::new();
        let wakes: Vec<bool> = frames
            .into_iter()
            .map(|frame| wakes_for(&classify(frame), &mut active))
            .collect();

        assert_eq!(
            wakes,
            [true, false, false, true, false, true, true],
            "a report wakes only when it is the first sight of its token",
        );
    }

    #[test]
    fn client_capabilities_advertise_the_unnecessary_diagnostic_tag() {
        let tags = client_capabilities()
            .text_document
            .expect("text_document capabilities")
            .publish_diagnostics
            .expect("publish_diagnostics capability")
            .tag_support
            .expect("tag_support")
            .value_set;
        assert_eq!(tags, vec![DiagnosticTag::UNNECESSARY]);
    }

    /// rust-analyzer refuses to rename a module for a client that moves no files.
    #[test]
    fn client_capabilities_claim_file_operations() {
        let workspace = client_capabilities()
            .workspace
            .expect("workspace capabilities");
        assert_eq!(
            serde_json::to_value(workspace.workspace_edit).expect("serializes"),
            json!({
                "documentChanges": true,
                "resourceOperations": ["create", "rename", "delete"],
                "failureHandling": "abort",
            })
        );
    }

    /// A server that finds no such claim keeps its refresh to itself.
    #[test]
    fn client_capabilities_claim_the_refreshes() {
        let workspace = client_capabilities()
            .workspace
            .expect("workspace capabilities");
        assert_eq!(
            (
                workspace.semantic_tokens.and_then(|it| it.refresh_support),
                workspace.inlay_hint.and_then(|it| it.refresh_support),
            ),
            (Some(true), Some(true))
        );
    }

    #[test]
    fn only_a_server_that_is_asked_for_diagnostics_hears_of_pulls() {
        let claims = |pulls_diagnostics| {
            let params = initialize_params(None, pulls_diagnostics).expect("serializes");
            let claims = &params["capabilities"];
            [
                claims["textDocument"]["diagnostic"].clone(),
                claims["workspace"]["diagnostics"].clone(),
                claims["workspace"]["diagnostic"].clone(),
            ]
        };

        let pull = json!({"dynamicRegistration": false, "relatedDocumentSupport": false});
        let refresh = json!({"refreshSupport": true});
        assert_eq!(claims(true), [pull, refresh.clone(), refresh]);
        assert_eq!(claims(false), [Value::Null, Value::Null, Value::Null]);
    }

    #[test]
    fn classify_routes_a_refresh_request_without_params() {
        let refresh = |method: &str| classify(json!({"jsonrpc": "2.0", "id": 5, "method": method}));
        assert!(matches!(
            refresh("workspace/semanticTokens/refresh"),
            Routed::Incoming(IncomingRequest::SemanticTokensRefresh {
                id: NumberOrString::Number(5)
            })
        ));
        assert!(matches!(
            refresh("workspace/diagnostic/refresh"),
            Routed::Incoming(IncomingRequest::DiagnosticRefresh {
                id: NumberOrString::Number(5)
            })
        ));
        assert!(matches!(
            refresh("workspace/inlayHint/refresh"),
            Routed::Incoming(IncomingRequest::InlayHintRefresh {
                id: NumberOrString::Number(5)
            })
        ));
    }

    #[test]
    fn classify_routes_a_known_server_request() {
        let message = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "workspace/configuration",
            "params": {"items": []},
        });
        assert!(matches!(
            classify(message),
            Routed::Incoming(IncomingRequest::WorkspaceConfiguration { .. })
        ));
    }

    #[test]
    fn classify_falls_back_to_unknown_for_unrecognized_requests() {
        let message = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "workspace/somethingNew",
            "params": {"x": 1},
        });
        match classify(message) {
            Routed::Incoming(IncomingRequest::Unknown { method, params, .. }) => {
                assert_eq!(method, "workspace/somethingNew");
                assert_eq!(params, json!({"x": 1}), "params reach the fallback intact");
            },
            _ => panic!("expected an unknown request"),
        }
    }

    #[test]
    fn a_known_method_whose_params_do_not_fit_falls_back_without_them() {
        let message = json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "workspace/configuration",
            "params": {"items": "not a list"},
        });
        match classify(message) {
            Routed::Incoming(IncomingRequest::Unknown { method, params, .. }) => {
                assert_eq!(method, "workspace/configuration");
                assert_eq!(
                    params,
                    Value::Null,
                    "params no reply path reads are dropped rather than carried"
                );
            },
            _ => panic!("expected the unknown fallback"),
        }
    }
}
