//! The language-server host, the interface that every language feature
//! speaks to a server through.
//!
//! [`LspHost`] carries the requests and the notifications of one server.
//! [`LocalLsp`] speaks JSON-RPC to a spawned server process. The `fake`
//! module answers from memory for tests, under the `test-support` feature.

use async_trait::async_trait;
#[cfg(any(test, feature = "test-support"))]
pub use fake::{
    FakeLsp, change_params, completion_params, definition_params, document_highlight_params,
    hover_params, inlay_hint_params, open_params, reference_params, workspace_symbol_params,
};
pub use local::{LocalLsp, LspTranscript};
use lsp_types::{
    ApplyWorkspaceEditParams, CallHierarchyIncomingCall, CallHierarchyIncomingCallsParams,
    CallHierarchyItem, CallHierarchyOutgoingCall, CallHierarchyOutgoingCallsParams,
    CallHierarchyPrepareParams, CodeAction, CodeActionOrCommand, CodeActionParams,
    CodeActionProviderCapability, ColorInformation, ColorPresentation, ColorPresentationParams,
    ColorProviderCapability, CompletionItem, CompletionParams, CompletionResponse,
    ConfigurationParams, DeclarationCapability, Diagnostic, DidChangeConfigurationParams,
    DidChangeTextDocumentParams, DidChangeWatchedFilesParams, DidChangeWorkspaceFoldersParams,
    DidCloseTextDocumentParams, DidOpenTextDocumentParams, DidSaveTextDocumentParams,
    DocumentColorParams, DocumentDiagnosticParams, DocumentDiagnosticReportResult,
    DocumentFormattingParams, DocumentHighlight, DocumentHighlightParams, DocumentLink,
    DocumentLinkParams, DocumentRangeFormattingParams, DocumentSymbolParams,
    DocumentSymbolResponse, ExecuteCommandParams, FoldingRange, FoldingRangeParams,
    FoldingRangeProviderCapability, GotoDefinitionParams, GotoDefinitionResponse, Hover,
    HoverParams, HoverProviderCapability, ImplementationProviderCapability, InitializeResult,
    InlayHint, InlayHintParams, InlayHintServerCapabilities, Location, MessageType, NumberOrString,
    OneOf, PrepareRenameResponse, ProgressToken, ReferenceParams, RegistrationParams,
    RenameFilesParams, RenameParams, SelectionRange, SelectionRangeParams,
    SemanticTokensDeltaParams, SemanticTokensFullDeltaResult, SemanticTokensFullOptions,
    SemanticTokensParams, SemanticTokensRangeParams, SemanticTokensRangeResult,
    SemanticTokensResult, SemanticTokensServerCapabilities, ServerCapabilities,
    ShowMessageRequestParams, SignatureHelp, SignatureHelpParams, TextDocumentPositionParams,
    TextEdit, TypeDefinitionProviderCapability, TypeHierarchyItem, TypeHierarchyPrepareParams,
    TypeHierarchySubtypesParams, TypeHierarchySupertypesParams, UnregistrationParams, Uri,
    WorkDoneProgress, WorkDoneProgressCreateParams, WorkspaceEdit, WorkspaceSymbolParams,
    WorkspaceSymbolResponse,
};
use serde_json::Value;
use std::{
    error::Error,
    fmt::{self, Display, Formatter},
    io,
    sync::{Arc, LazyLock},
};

#[cfg(any(test, feature = "test-support"))]
pub mod fake;
// The local host layer is the syscall boundary itself, so its direct std::env /
// std::fs calls are the intended implementation, not a bypass.
#[allow(clippy::disallowed_methods)]
pub mod local;

#[derive(Debug, Clone)]
pub enum LspNotification {
    Diagnostics {
        uri: Uri,
        diagnostics: Vec<Diagnostic>,
        version: Option<i32>,
    },
    Progress {
        token: ProgressToken,
        value: WorkDoneProgress,
    },
    /// `window/logMessage` -- server-emitted log entry. Severity
    /// carried by `typ` (`MessageType::ERROR` / `WARNING` / `INFO`
    /// / `LOG`). Editor typically routes these into a tracing-style
    /// log rather than user-visible UI.
    LogMessage { typ: MessageType, message: String },
    /// `window/showMessage` -- server-initiated message intended
    /// for user display (toast / status entry).
    ShowMessage { typ: MessageType, message: String },
    /// `$/logTrace` -- protocol-level trace; emitted only when the
    /// client requested `trace=verbose` during initialization.
    /// `verbose` carries an optional secondary string (extra
    /// detail; spec calls it `verbose`).
    LogTrace {
        message: String,
        verbose: Option<String>,
    },
}

/// Server-to-client request that the editor must answer via
/// [`LspHost::reply`]. Distinct from [`LspNotification`] (which is
/// fire-and-forget) because the JSON-RPC envelope carries an `id`
/// the server uses to correlate the eventual response. Each variant
/// pairs the `id` with the typed params struct from `lsp_types`;
/// production transports decode the wire JSON eagerly so the editor
/// can pattern-match on method instead of branching on a string.
/// [`Self::Unknown`] is the fallback for methods this host has not
/// been taught about.
#[derive(Debug, Clone)]
pub enum IncomingRequest {
    /// `window/showMessageRequest` -- server asks the user a
    /// picker question; reply selects one of
    /// `params.actions` or replies `null` for dismissal.
    ShowMessageRequest {
        id: NumberOrString,
        params: ShowMessageRequestParams,
    },
    /// `window/workDoneProgress/create` -- server reserves a
    /// progress token before emitting [`LspNotification::Progress`].
    /// Reply `null` to acknowledge or with an error to refuse.
    WorkDoneProgressCreate {
        id: NumberOrString,
        params: WorkDoneProgressCreateParams,
    },
    /// `client/registerCapability` -- server dynamically registers
    /// capabilities (file watchers, command sets, etc.). Reply
    /// `null` to acknowledge.
    RegisterCapability {
        id: NumberOrString,
        params: RegistrationParams,
    },
    /// `client/unregisterCapability` -- inverse of
    /// [`Self::RegisterCapability`]. Reply `null` to acknowledge.
    UnregisterCapability {
        id: NumberOrString,
        params: UnregistrationParams,
    },
    /// `workspace/configuration` -- server pulls editor settings.
    /// Reply with `Vec<Value>` matching `params.items` order;
    /// missing settings are sent back as `Value::Null`.
    WorkspaceConfiguration {
        id: NumberOrString,
        params: ConfigurationParams,
    },
    /// `workspace/applyEdit` -- server requests a workspace edit
    /// (rename refactor, code action). Reply with
    /// `ApplyWorkspaceEditResponse` carrying `applied` plus an
    /// optional failure reason.
    WorkspaceApplyEdit {
        id: NumberOrString,
        params: ApplyWorkspaceEditParams,
    },
    /// `workspace/semanticTokens/refresh`, by which a server says that the
    /// semantic tokens it gave are out of date. rust-analyzer sends it once
    /// it has loaded the project. Reply `null` and ask for them again.
    SemanticTokensRefresh { id: NumberOrString },
    /// `workspace/diagnostic/refresh`, by which a server says that what it
    /// answered a diagnostics pull with is out of date. rust-analyzer sends it
    /// once it has loaded the project, and after each edit and cargo check.
    /// Reply `null` and pull again.
    DiagnosticRefresh { id: NumberOrString },
    /// `workspace/inlayHint/refresh`, by which a server says that the inlay
    /// hints it gave are out of date. rust-analyzer sends it once it has loaded
    /// the project, and after each edit. Reply `null` and ask for them again.
    InlayHintRefresh { id: NumberOrString },
    /// Fallback for methods this host has not yet been taught
    /// about. `params` carries the raw wire JSON; the editor can
    /// surface the request without forcing a host update for every
    /// new LSP method.
    Unknown {
        id: NumberOrString,
        method: String,
        params: Value,
    },
}

impl IncomingRequest {
    /// JSON-RPC request id, regardless of variant. The editor
    /// echoes this back to [`LspHost::reply`] so the server can
    /// correlate the response with the originating request.
    pub fn id(&self) -> &NumberOrString {
        match self {
            Self::ShowMessageRequest { id, .. }
            | Self::WorkDoneProgressCreate { id, .. }
            | Self::RegisterCapability { id, .. }
            | Self::UnregisterCapability { id, .. }
            | Self::WorkspaceConfiguration { id, .. }
            | Self::WorkspaceApplyEdit { id, .. }
            | Self::SemanticTokensRefresh { id }
            | Self::DiagnosticRefresh { id }
            | Self::InlayHintRefresh { id }
            | Self::Unknown { id, .. } => id,
        }
    }
}

/// JSON-RPC error envelope that stands in place of a successful result.
///
/// [`LspHost::reply`] sends one to the server. A request that the server
/// refuses fails with an [`io::Error`] that holds the server's one, so a caller
/// can go by its code and its data.
///
/// Mirrors the spec shape (`code`, `message`, optional `data`), which
/// `lsp_types` deliberately omits. Code values follow the JSON-RPC 2.0 + LSP
/// error-code conventions (e.g. `-32601` for `MethodNotFound`, `-32603` for
/// `InternalError`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspResponseError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl Display for LspResponseError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "lsp error {}: {}", self.code, self.message)
    }
}

impl Error for LspResponseError {}

/// Width of the `Position.character` offset negotiated with the
/// server during initialization. LSP defaults to UTF-16 code units,
/// but stoat's rope works in UTF-8 byte offsets, so every
/// position-conversion helper has to know which encoding the server
/// is using to translate without off-by-one errors on multi-byte
/// chars.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum OffsetEncoding {
    /// Offsets count UTF-8 code units (bytes).
    Utf8,
    /// Offsets count UTF-16 code units. The LSP default; every
    /// server is required to support it.
    #[default]
    Utf16,
    /// Offsets count UTF-32 code units (Unicode code points).
    Utf32,
}

/// Coarse capability category used to ask "does this server support
/// feature X" without re-walking the raw [`ServerCapabilities`] at
/// every callsite. The variant set mirrors the user-facing actions
/// stoat dispatches; `LspHost::supports_feature` decodes each
/// against the relevant `ServerCapabilities` field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LanguageServerFeature {
    Format,
    GotoDeclaration,
    GotoDefinition,
    GotoTypeDefinition,
    GotoReference,
    GotoImplementation,
    SignatureHelp,
    Hover,
    DocumentHighlight,
    Completion,
    CodeAction,
    WorkspaceCommand,
    DocumentSymbols,
    WorkspaceSymbols,
    /// Push-style diagnostics arrive unsolicited; every server is
    /// considered to support this since opting out is signalled by
    /// the absence of `publishDiagnostics` traffic, not a capability.
    Diagnostics,
    PullDiagnostics,
    RenameSymbol,
    InlayHints,
    DocumentColors,
    /// The tokens of a whole document. A server that offers them for a range
    /// alone does not count.
    SemanticTokens,
    FoldingRanges,
}

impl LanguageServerFeature {
    /// Resolve a feature from its Helix-style kebab-case config name, as used in
    /// `lsp.only.<name>` / `lsp.except.<name>`. Returns `None` for an
    /// unrecognized name so the caller can warn and drop it.
    pub fn from_config_name(name: &str) -> Option<Self> {
        Some(match name {
            "format" => Self::Format,
            "goto-declaration" => Self::GotoDeclaration,
            "goto-definition" => Self::GotoDefinition,
            "goto-type-definition" => Self::GotoTypeDefinition,
            "goto-reference" => Self::GotoReference,
            "goto-implementation" => Self::GotoImplementation,
            "signature-help" => Self::SignatureHelp,
            "hover" => Self::Hover,
            "document-highlight" => Self::DocumentHighlight,
            "completion" => Self::Completion,
            "code-action" => Self::CodeAction,
            "workspace-command" => Self::WorkspaceCommand,
            "document-symbols" => Self::DocumentSymbols,
            "workspace-symbols" => Self::WorkspaceSymbols,
            "diagnostics" => Self::Diagnostics,
            "pull-diagnostics" => Self::PullDiagnostics,
            "rename-symbol" => Self::RenameSymbol,
            "inlay-hints" => Self::InlayHints,
            "document-colors" => Self::DocumentColors,
            "semantic-tokens" => Self::SemanticTokens,
            "folding-ranges" => Self::FoldingRanges,
            _ => return None,
        })
    }
}

/// The editor's connection to one language server.
///
/// Every method but [`Self::capabilities`] has a default that answers the way a
/// server with no features does, so an in-process server implements only the
/// methods it serves.
#[async_trait]
pub trait LspHost: Send + Sync {
    /// Capabilities the server reported in its `InitializeResult`.
    /// Returned by [`Arc`] clone so impls with interior-mutable
    /// storage (e.g. test fakes that swap capabilities mid-test)
    /// stay lock-free for readers. Hosts that have not yet
    /// completed initialization return the empty defaults.
    fn capabilities(&self) -> Arc<ServerCapabilities>;

    /// Whether this is the [`NoopLsp`] placeholder installed when no
    /// real server is wired in. The lazy-spawn path checks this so a
    /// buffer already served by a real or fake host never triggers a
    /// second spawn. Default `false`. Only [`NoopLsp`] overrides it.
    fn is_noop(&self) -> bool {
        false
    }

    /// The operating-system process id of a server that runs as a
    /// child process.
    ///
    /// `None` for a server that runs in process, and for the test
    /// fakes. The `lsp-status` query reports it, so that a caller finds
    /// the process and confirms that a shutdown reaped it.
    fn pid(&self) -> Option<u32> {
        None
    }

    /// Negotiated [`OffsetEncoding`] for `Position.character` width.
    /// Default impl reads from
    /// `capabilities().position_encoding`; absent or unrecognized
    /// values fall back to UTF-16 per the LSP spec.
    fn offset_encoding(&self) -> OffsetEncoding {
        match self
            .capabilities()
            .position_encoding
            .as_ref()
            .map(|e| e.as_str())
        {
            Some("utf-8") => OffsetEncoding::Utf8,
            Some("utf-32") => OffsetEncoding::Utf32,
            _ => OffsetEncoding::Utf16,
        }
    }

    /// Whether the connected server advertises support for
    /// `feature`. Default impl decodes against the cached
    /// [`Self::capabilities`]; impls override only when they
    /// have a cheaper path.
    fn supports_feature(&self, feature: LanguageServerFeature) -> bool {
        let caps = self.capabilities();
        match feature {
            LanguageServerFeature::Format => matches!(
                caps.document_formatting_provider,
                Some(OneOf::Left(true) | OneOf::Right(_))
            ),
            LanguageServerFeature::GotoDeclaration => matches!(
                caps.declaration_provider,
                Some(
                    DeclarationCapability::Simple(true)
                        | DeclarationCapability::RegistrationOptions(_)
                        | DeclarationCapability::Options(_),
                )
            ),
            LanguageServerFeature::GotoDefinition => matches!(
                caps.definition_provider,
                Some(OneOf::Left(true) | OneOf::Right(_))
            ),
            LanguageServerFeature::GotoTypeDefinition => matches!(
                caps.type_definition_provider,
                Some(
                    TypeDefinitionProviderCapability::Simple(true)
                        | TypeDefinitionProviderCapability::Options(_),
                )
            ),
            LanguageServerFeature::GotoReference => matches!(
                caps.references_provider,
                Some(OneOf::Left(true) | OneOf::Right(_))
            ),
            LanguageServerFeature::GotoImplementation => matches!(
                caps.implementation_provider,
                Some(
                    ImplementationProviderCapability::Simple(true)
                        | ImplementationProviderCapability::Options(_),
                )
            ),
            LanguageServerFeature::SignatureHelp => caps.signature_help_provider.is_some(),
            LanguageServerFeature::Hover => matches!(
                caps.hover_provider,
                Some(HoverProviderCapability::Simple(true) | HoverProviderCapability::Options(_))
            ),
            LanguageServerFeature::DocumentHighlight => matches!(
                caps.document_highlight_provider,
                Some(OneOf::Left(true) | OneOf::Right(_))
            ),
            LanguageServerFeature::Completion => caps.completion_provider.is_some(),
            LanguageServerFeature::CodeAction => matches!(
                caps.code_action_provider,
                Some(
                    CodeActionProviderCapability::Simple(true)
                        | CodeActionProviderCapability::Options(_),
                )
            ),
            LanguageServerFeature::WorkspaceCommand => caps.execute_command_provider.is_some(),
            LanguageServerFeature::DocumentSymbols => matches!(
                caps.document_symbol_provider,
                Some(OneOf::Left(true) | OneOf::Right(_))
            ),
            LanguageServerFeature::WorkspaceSymbols => matches!(
                caps.workspace_symbol_provider,
                Some(OneOf::Left(true) | OneOf::Right(_))
            ),
            LanguageServerFeature::Diagnostics => true,
            LanguageServerFeature::PullDiagnostics => caps.diagnostic_provider.is_some(),
            LanguageServerFeature::RenameSymbol => matches!(
                caps.rename_provider,
                Some(OneOf::Left(true) | OneOf::Right(_))
            ),
            LanguageServerFeature::InlayHints => matches!(
                caps.inlay_hint_provider,
                Some(OneOf::Left(true) | OneOf::Right(InlayHintServerCapabilities::Options(_)))
            ),
            LanguageServerFeature::DocumentColors => matches!(
                caps.color_provider,
                Some(
                    ColorProviderCapability::Simple(true)
                        | ColorProviderCapability::ColorProvider(_)
                        | ColorProviderCapability::Options(_),
                )
            ),
            LanguageServerFeature::SemanticTokens => {
                let full = match &caps.semantic_tokens_provider {
                    Some(SemanticTokensServerCapabilities::SemanticTokensOptions(options)) => {
                        &options.full
                    },
                    Some(SemanticTokensServerCapabilities::SemanticTokensRegistrationOptions(
                        options,
                    )) => &options.semantic_tokens_options.full,
                    None => return false,
                };
                matches!(
                    full,
                    Some(
                        SemanticTokensFullOptions::Bool(true)
                            | SemanticTokensFullOptions::Delta { .. },
                    )
                )
            },
            LanguageServerFeature::FoldingRanges => matches!(
                caps.folding_range_provider,
                Some(
                    FoldingRangeProviderCapability::Simple(true)
                        | FoldingRangeProviderCapability::FoldingProvider(_)
                        | FoldingRangeProviderCapability::Options(_),
                )
            ),
        }
    }

    // Lifecycle
    async fn initialize(&self, _root_uri: Option<Uri>) -> io::Result<InitializeResult> {
        Ok(InitializeResult {
            capabilities: ServerCapabilities::default(),
            server_info: None,
        })
    }

    async fn shutdown(&self) -> io::Result<()> {
        Ok(())
    }

    // Document sync
    async fn did_open(&self, _params: DidOpenTextDocumentParams) -> io::Result<()> {
        Ok(())
    }

    async fn did_change(&self, _params: DidChangeTextDocumentParams) -> io::Result<()> {
        Ok(())
    }

    async fn did_save(&self, _params: DidSaveTextDocumentParams) -> io::Result<()> {
        Ok(())
    }

    async fn did_close(&self, _params: DidCloseTextDocumentParams) -> io::Result<()> {
        Ok(())
    }

    async fn did_rename(&self, _params: RenameFilesParams) -> io::Result<()> {
        Ok(())
    }

    async fn did_change_watched_files(
        &self,
        _params: DidChangeWatchedFilesParams,
    ) -> io::Result<()> {
        Ok(())
    }

    async fn did_change_configuration(
        &self,
        _params: DidChangeConfigurationParams,
    ) -> io::Result<()> {
        Ok(())
    }

    async fn did_change_workspace_folders(
        &self,
        _params: DidChangeWorkspaceFoldersParams,
    ) -> io::Result<()> {
        Ok(())
    }

    // Navigation
    async fn hover(&self, _params: HoverParams) -> io::Result<Option<Hover>> {
        Ok(None)
    }

    async fn goto_definition(
        &self,
        _params: GotoDefinitionParams,
    ) -> io::Result<Option<GotoDefinitionResponse>> {
        Ok(None)
    }

    async fn goto_declaration(
        &self,
        _params: GotoDefinitionParams,
    ) -> io::Result<Option<GotoDefinitionResponse>> {
        Ok(None)
    }

    async fn goto_type_definition(
        &self,
        _params: GotoDefinitionParams,
    ) -> io::Result<Option<GotoDefinitionResponse>> {
        Ok(None)
    }

    async fn goto_implementation(
        &self,
        _params: GotoDefinitionParams,
    ) -> io::Result<Option<GotoDefinitionResponse>> {
        Ok(None)
    }

    async fn references(&self, _params: ReferenceParams) -> io::Result<Option<Vec<Location>>> {
        Ok(None)
    }

    async fn document_highlight(
        &self,
        _params: DocumentHighlightParams,
    ) -> io::Result<Option<Vec<DocumentHighlight>>> {
        Ok(None)
    }

    // Completion
    async fn completion(
        &self,
        _params: CompletionParams,
    ) -> io::Result<Option<CompletionResponse>> {
        Ok(None)
    }

    async fn completion_resolve(&self, item: CompletionItem) -> io::Result<CompletionItem> {
        Ok(item)
    }

    // Code intelligence
    async fn code_action(
        &self,
        _params: CodeActionParams,
    ) -> io::Result<Option<Vec<CodeActionOrCommand>>> {
        Ok(None)
    }

    async fn code_action_resolve(&self, action: CodeAction) -> io::Result<CodeAction> {
        Ok(action)
    }

    async fn document_link(
        &self,
        _params: DocumentLinkParams,
    ) -> io::Result<Option<Vec<DocumentLink>>> {
        Ok(None)
    }

    async fn document_link_resolve(&self, link: DocumentLink) -> io::Result<DocumentLink> {
        Ok(link)
    }

    async fn document_color(
        &self,
        _params: DocumentColorParams,
    ) -> io::Result<Option<Vec<ColorInformation>>> {
        Ok(None)
    }

    async fn color_presentation(
        &self,
        _params: ColorPresentationParams,
    ) -> io::Result<Option<Vec<ColorPresentation>>> {
        Ok(None)
    }

    async fn semantic_tokens_full(
        &self,
        _params: SemanticTokensParams,
    ) -> io::Result<Option<SemanticTokensResult>> {
        Ok(None)
    }

    /// The tokens that changed since the result that the request's
    /// `previous_result_id` names, for a server advertising `full.delta`.
    ///
    /// A server may answer with the whole set instead, which the reply's variant
    /// says, so a caller has to handle both. Only worth asking when a previous
    /// result id is in hand, since a delta against nothing is a full pull with
    /// extra steps.
    async fn semantic_tokens_full_delta(
        &self,
        _params: SemanticTokensDeltaParams,
    ) -> io::Result<Option<SemanticTokensFullDeltaResult>> {
        Ok(None)
    }

    async fn semantic_tokens_range(
        &self,
        _params: SemanticTokensRangeParams,
    ) -> io::Result<Option<SemanticTokensRangeResult>> {
        Ok(None)
    }

    async fn prepare_call_hierarchy(
        &self,
        _params: CallHierarchyPrepareParams,
    ) -> io::Result<Option<Vec<CallHierarchyItem>>> {
        Ok(None)
    }

    async fn call_hierarchy_incoming_calls(
        &self,
        _params: CallHierarchyIncomingCallsParams,
    ) -> io::Result<Option<Vec<CallHierarchyIncomingCall>>> {
        Ok(None)
    }

    async fn call_hierarchy_outgoing_calls(
        &self,
        _params: CallHierarchyOutgoingCallsParams,
    ) -> io::Result<Option<Vec<CallHierarchyOutgoingCall>>> {
        Ok(None)
    }

    async fn prepare_type_hierarchy(
        &self,
        _params: TypeHierarchyPrepareParams,
    ) -> io::Result<Option<Vec<TypeHierarchyItem>>> {
        Ok(None)
    }

    async fn type_hierarchy_supertypes(
        &self,
        _params: TypeHierarchySupertypesParams,
    ) -> io::Result<Option<Vec<TypeHierarchyItem>>> {
        Ok(None)
    }

    async fn type_hierarchy_subtypes(
        &self,
        _params: TypeHierarchySubtypesParams,
    ) -> io::Result<Option<Vec<TypeHierarchyItem>>> {
        Ok(None)
    }

    async fn document_symbol(
        &self,
        _params: DocumentSymbolParams,
    ) -> io::Result<Option<DocumentSymbolResponse>> {
        Ok(None)
    }

    async fn document_diagnostic(
        &self,
        _params: DocumentDiagnosticParams,
    ) -> io::Result<Option<DocumentDiagnosticReportResult>> {
        Ok(None)
    }

    async fn folding_range(
        &self,
        _params: FoldingRangeParams,
    ) -> io::Result<Option<Vec<FoldingRange>>> {
        Ok(None)
    }

    async fn selection_range(
        &self,
        _params: SelectionRangeParams,
    ) -> io::Result<Option<Vec<SelectionRange>>> {
        Ok(None)
    }

    async fn workspace_symbol(
        &self,
        _params: WorkspaceSymbolParams,
    ) -> io::Result<Option<WorkspaceSymbolResponse>> {
        Ok(None)
    }

    async fn signature_help(
        &self,
        _params: SignatureHelpParams,
    ) -> io::Result<Option<SignatureHelp>> {
        Ok(None)
    }

    /// `textDocument/inlayHint` request for an arbitrary range
    /// (typically the full document). Use [`Self::range_inlay_hint`]
    /// when the range is the editor's current viewport, so the server
    /// load is bounded to visible rows; the LSP wire method is the
    /// same in both cases.
    async fn inlay_hint(&self, _params: InlayHintParams) -> io::Result<Option<Vec<InlayHint>>> {
        Ok(None)
    }

    async fn inlay_hint_resolve(&self, hint: InlayHint) -> io::Result<InlayHint> {
        Ok(hint)
    }

    /// Viewport-bounded variant of [`Self::inlay_hint`]. The LSP
    /// wire method (`textDocument/inlayHint`) is identical, but the
    /// request's range is the editor's currently visible
    /// region. Splitting the trait surface lets callers signal load-
    /// bounding intent and lets test fakes program separate
    /// responses for full-document and viewport requests.
    async fn range_inlay_hint(
        &self,
        _params: InlayHintParams,
    ) -> io::Result<Option<Vec<InlayHint>>> {
        Ok(None)
    }

    // Editing
    async fn prepare_rename(
        &self,
        _params: TextDocumentPositionParams,
    ) -> io::Result<Option<PrepareRenameResponse>> {
        Ok(None)
    }

    async fn rename(&self, _params: RenameParams) -> io::Result<Option<WorkspaceEdit>> {
        Ok(None)
    }

    async fn formatting(
        &self,
        _params: DocumentFormattingParams,
    ) -> io::Result<Option<Vec<TextEdit>>> {
        Ok(None)
    }

    async fn range_formatting(
        &self,
        _params: DocumentRangeFormattingParams,
    ) -> io::Result<Option<Vec<TextEdit>>> {
        Ok(None)
    }

    async fn will_rename(&self, _params: RenameFilesParams) -> io::Result<Option<WorkspaceEdit>> {
        Ok(None)
    }

    async fn execute_command(&self, _params: ExecuteCommandParams) -> io::Result<Option<Value>> {
        Ok(None)
    }

    // Server-pushed notifications

    /// Wait for the next server-pushed notification. Returns `None`
    /// when the underlying channel is closed (server gone, no further
    /// notifications possible). Use [`Self::try_recv_notification`]
    /// for a non-blocking peek.
    async fn recv_notification(&self) -> Option<LspNotification> {
        None
    }

    /// Non-blocking variant of [`Self::recv_notification`]. Returns
    /// `None` immediately when no notification is queued or the
    /// channel is closed.
    async fn try_recv_notification(&self) -> Option<LspNotification> {
        None
    }

    // Server-initiated requests

    /// Wait for the next server-initiated [`IncomingRequest`]. Each
    /// returned request *must* be answered with [`Self::reply`]
    /// quoting the same id; the server blocks until a response
    /// arrives. Distinct channel from [`Self::recv_notification`]
    /// because notifications and requests are different LSP message
    /// types. `None` means the channel is closed (server gone, no
    /// further requests possible).
    async fn recv_incoming_request(&self) -> Option<IncomingRequest> {
        None
    }

    /// Non-blocking variant of [`Self::recv_incoming_request`].
    /// Returns `None` immediately when no request is queued or the
    /// channel is closed.
    async fn try_recv_incoming_request(&self) -> Option<IncomingRequest> {
        None
    }

    /// Send the response for an [`IncomingRequest`].
    ///
    /// The response quotes the request's id, which the server matches it
    /// by, and carries `Ok(value)` for success or `Err(error)` for an
    /// error envelope.
    /// The caller is responsible for serializing typed responses
    /// (`serde_json::to_value`); the trait stays method-agnostic so
    /// new request methods do not require a new trait method per
    /// type.
    async fn reply(
        &self,
        _id: NumberOrString,
        _result: Result<Value, LspResponseError>,
    ) -> io::Result<()> {
        Ok(())
    }
}

/// The [`LspHost`] installed when no language server is configured.
///
/// It answers every method with the trait's defaults, so an action handler
/// calls into the host whether or not a real server is there. A spawned server
/// replaces it, and the test harness installs [`crate::FakeLsp`] in its
/// place.
pub struct NoopLsp;

static NOOP_CAPABILITIES: LazyLock<Arc<ServerCapabilities>> =
    LazyLock::new(|| Arc::new(ServerCapabilities::default()));

impl LspHost for NoopLsp {
    fn capabilities(&self) -> Arc<ServerCapabilities> {
        NOOP_CAPABILITIES.clone()
    }

    fn is_noop(&self) -> bool {
        true
    }
}
