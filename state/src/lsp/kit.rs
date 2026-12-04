//! In-process language server for `.kit` query files.
//!
//! [`KitLsp`] implements [`LspHost`] directly rather than spawning a
//! subprocess, so it rides the client pipeline a spawned server uses, with no
//! process to find. A query's text is all it sees. The sources a query reads
//! belong to the editor session that runs it, so the server reports what the
//! text decides alone, through [`check::check`].
//!
//! The server sends no semantic tokens. Kit's own lexer colors a `.kit`
//! buffer, and a token index would unbind the hover and goto keys on every
//! keyword, whose token has no symbol kind. It advertises UTF-8 position
//! encoding, so a column is a byte count.

use crate::{host::lsp::LspHost, lsp::line_index::LineIndex};
use async_trait::async_trait;
use lsp_types::{
    Diagnostic, DiagnosticOptions, DiagnosticServerCapabilities, DiagnosticSeverity,
    DidChangeTextDocumentParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
    DocumentDiagnosticParams, DocumentDiagnosticReport, DocumentDiagnosticReportResult,
    DocumentFormattingParams, FullDocumentDiagnosticReport, Hover, HoverContents, HoverParams,
    HoverProviderCapability, InitializeResult, MarkupContent, MarkupKind, NumberOrString, OneOf,
    Position, PositionEncodingKind, Range, RelatedFullDocumentDiagnosticReport, ServerCapabilities,
    TextDocumentPositionParams, TextDocumentSyncCapability, TextDocumentSyncKind, TextEdit, Uri,
};
use std::{
    collections::HashMap,
    io,
    sync::{Arc, LazyLock, Mutex},
};
use stoat_kit::{
    check,
    diag::{Diagnostic as KitDiagnostic, Severity},
    hover,
    syntax::format,
};

/// The source a Kit diagnostic carries, in a `.kit` buffer and in a table's
/// Query Editor alike, and the key a table's diagnostic set keeps them under.
pub(crate) const KIT_SOURCE: &str = "kit";

/// In-process Kit language server backing `.kit` buffers.
///
/// Holds the latest text of each open document, so a diagnostics pull is
/// answered against it without a round trip. Documents arrive via `did_open`
/// and `did_change` and are dropped on `did_close`.
pub struct KitLsp {
    docs: Mutex<HashMap<Uri, String>>,
}

impl KitLsp {
    pub fn new() -> Self {
        Self {
            docs: Mutex::new(HashMap::new()),
        }
    }
}

impl Default for KitLsp {
    fn default() -> Self {
        Self::new()
    }
}

static KIT_CAPABILITIES: LazyLock<Arc<ServerCapabilities>> = LazyLock::new(|| {
    Arc::new(ServerCapabilities {
        position_encoding: Some(PositionEncodingKind::UTF8),
        text_document_sync: Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL)),
        diagnostic_provider: Some(DiagnosticServerCapabilities::Options(
            DiagnosticOptions::default(),
        )),
        document_formatting_provider: Some(OneOf::Left(true)),
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        ..ServerCapabilities::default()
    })
});

#[async_trait]
impl LspHost for KitLsp {
    fn capabilities(&self) -> Arc<ServerCapabilities> {
        KIT_CAPABILITIES.clone()
    }

    async fn initialize(&self, _root_uri: Option<Uri>) -> io::Result<InitializeResult> {
        Ok(InitializeResult {
            capabilities: (**KIT_CAPABILITIES).clone(),
            server_info: None,
        })
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) -> io::Result<()> {
        let doc = params.text_document;
        self.docs
            .lock()
            .expect("kit docs poisoned")
            .insert(doc.uri, doc.text);
        Ok(())
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) -> io::Result<()> {
        let uri = params.text_document.uri;
        if let Some(change) = params.content_changes.into_iter().next_back() {
            self.docs
                .lock()
                .expect("kit docs poisoned")
                .insert(uri, change.text);
        }
        Ok(())
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) -> io::Result<()> {
        self.docs
            .lock()
            .expect("kit docs poisoned")
            .remove(&params.text_document.uri);
        Ok(())
    }

    async fn document_diagnostic(
        &self,
        params: DocumentDiagnosticParams,
    ) -> io::Result<Option<DocumentDiagnosticReportResult>> {
        let items = {
            let docs = self.docs.lock().expect("kit docs poisoned");
            let Some(text) = docs.get(&params.text_document.uri) else {
                return Ok(None);
            };
            diagnose(text)
        };
        Ok(Some(DocumentDiagnosticReportResult::Report(
            DocumentDiagnosticReport::Full(RelatedFullDocumentDiagnosticReport {
                related_documents: None,
                full_document_diagnostic_report: FullDocumentDiagnosticReport {
                    result_id: None,
                    items,
                },
            }),
        )))
    }

    /// Kit has one layout, so the request's options go unread.
    async fn formatting(
        &self,
        params: DocumentFormattingParams,
    ) -> io::Result<Option<Vec<TextEdit>>> {
        let docs = self.docs.lock().expect("kit docs poisoned");
        let edit = docs
            .get(&params.text_document.uri)
            .and_then(|text| format_edit(text));
        Ok(edit.map(|edit| vec![edit]))
    }

    async fn hover(&self, params: HoverParams) -> io::Result<Option<Hover>> {
        let TextDocumentPositionParams {
            text_document,
            position,
        } = params.text_document_position_params;
        let result = {
            let docs = self.docs.lock().expect("kit docs poisoned");
            let Some(text) = docs.get(&text_document.uri) else {
                return Ok(None);
            };
            let lines = LineIndex::new(text);
            hover::hover(text, lines.offset(position)).map(|(span, value)| Hover {
                contents: HoverContents::Markup(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value,
                }),
                range: Some(lines.range(span.range())),
            })
        };
        Ok(result)
    }
}

/// The diagnostics of the query `text`, each at its range of lines and byte
/// columns.
fn diagnose(text: &str) -> Vec<Diagnostic> {
    let lines = LineIndex::new(text);
    check::check(text)
        .iter()
        .map(|diagnostic| lsp_diagnostic(diagnostic, lines.range(diagnostic.span.range())))
        .collect()
}

/// The edit that rewrites the query `text` in Kit's layout, one edit over the
/// whole text.
///
/// A text already in the layout needs none, and neither does a text that does
/// not parse, since its diagnostics already say why.
fn format_edit(text: &str) -> Option<TextEdit> {
    let formatted = format::format(text)
        .ok()
        .filter(|formatted| formatted != text)?;
    let end = LineIndex::new(text).position(text.len());
    Some(TextEdit::new(
        Range::new(Position::new(0, 0), end),
        formatted,
    ))
}

/// The LSP diagnostic of the Kit `diagnostic`, at `range`.
///
/// A `.kit` buffer and a table's Query Editor both show their diagnostics
/// through it, so the two word a problem one way. The severity follows the
/// code, the code goes as its string, the source is [`KIT_SOURCE`], and a fix
/// follows the message.
pub(crate) fn lsp_diagnostic(diagnostic: &KitDiagnostic, range: Range) -> Diagnostic {
    let message = match &diagnostic.fix {
        Some(fix) => format!("{} \u{2014} {fix}", diagnostic.message),
        None => diagnostic.message.clone(),
    };
    let severity = match diagnostic.code.severity() {
        Severity::Error => DiagnosticSeverity::ERROR,
        Severity::Warning => DiagnosticSeverity::WARNING,
    };
    Diagnostic {
        range,
        severity: Some(severity),
        code: Some(NumberOrString::String(diagnostic.code.as_str().into())),
        source: Some(KIT_SOURCE.into()),
        message,
        ..Diagnostic::default()
    }
}

#[cfg(test)]
mod tests {
    use super::KitLsp;
    use crate::host::lsp::LspHost;
    use lsp_types::{
        Diagnostic, DiagnosticSeverity, DidChangeTextDocumentParams, DidCloseTextDocumentParams,
        DidOpenTextDocumentParams, DocumentDiagnosticParams, DocumentDiagnosticReport,
        DocumentDiagnosticReportResult, DocumentFormattingParams, FullDocumentDiagnosticReport,
        Hover, HoverContents, HoverParams, MarkupContent, MarkupKind, NumberOrString, Position,
        Range, RelatedFullDocumentDiagnosticReport, TextDocumentContentChangeEvent,
        TextDocumentIdentifier, TextDocumentItem, TextDocumentPositionParams, TextEdit, Uri,
        VersionedTextDocumentIdentifier,
    };
    use std::str::FromStr;
    use stoat_kit::hover;
    use stoat_scheduler::TestScheduler;

    fn uri() -> Uri {
        Uri::from_str("file:///kit/query.kit").expect("valid uri")
    }

    async fn open(server: &KitLsp, text: &str) {
        let text_document = TextDocumentItem {
            uri: uri(),
            language_id: "kit".to_string(),
            version: 1,
            text: text.to_string(),
        };
        server
            .did_open(DidOpenTextDocumentParams { text_document })
            .await
            .expect("did_open");
    }

    /// What `server` answers a diagnostics pull on [`uri`] with.
    async fn pull(server: &KitLsp) -> Option<DocumentDiagnosticReportResult> {
        let params = DocumentDiagnosticParams {
            text_document: TextDocumentIdentifier { uri: uri() },
            identifier: None,
            previous_result_id: None,
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        server.document_diagnostic(params).await.expect("a pull")
    }

    /// The edits `server` answers a formatting request on [`uri`] with.
    async fn format_request(server: &KitLsp) -> Option<Vec<TextEdit>> {
        let params = DocumentFormattingParams {
            text_document: TextDocumentIdentifier { uri: uri() },
            options: Default::default(),
            work_done_progress_params: Default::default(),
        };
        server
            .formatting(params)
            .await
            .expect("a formatting request")
    }

    /// What formatting the open query `text` answers.
    fn formatted(text: &str) -> Option<Vec<TextEdit>> {
        TestScheduler::new().block_on(async {
            let server = KitLsp::new();
            open(&server, text).await;
            format_request(&server).await
        })
    }

    /// The full report of `items`, as the server answers a pull.
    fn full(items: Vec<Diagnostic>) -> DocumentDiagnosticReportResult {
        DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(
            RelatedFullDocumentDiagnosticReport {
                related_documents: None,
                full_document_diagnostic_report: FullDocumentDiagnosticReport {
                    result_id: None,
                    items,
                },
            },
        ))
    }

    /// The diagnostic of a call to the unknown function `frob` at `range`.
    fn unknown_frob(range: Range) -> Diagnostic {
        Diagnostic {
            range,
            severity: Some(DiagnosticSeverity::ERROR),
            code: Some(NumberOrString::String("E-name".to_string())),
            source: Some("kit".to_string()),
            message: "`frob` is no function \u{2014} write a comparison such as `a == b`"
                .to_string(),
            ..Diagnostic::default()
        }
    }

    /// A pull reads the document's latest text, and a closed document has
    /// none to read.
    #[test]
    fn a_document_is_diagnosed_from_its_latest_text() {
        TestScheduler::new().block_on(async {
            let server = KitLsp::new();
            open(&server, "filter frob x").await;
            let opened = pull(&server).await;

            let content_changes = vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "filter a == 1".to_string(),
            }];
            server
                .did_change(DidChangeTextDocumentParams {
                    text_document: VersionedTextDocumentIdentifier {
                        uri: uri(),
                        version: 2,
                    },
                    content_changes,
                })
                .await
                .expect("did_change");
            let changed = pull(&server).await;

            server
                .did_close(DidCloseTextDocumentParams {
                    text_document: TextDocumentIdentifier { uri: uri() },
                })
                .await
                .expect("did_close");
            let closed = pull(&server).await;

            let call = Range::new(Position::new(0, 7), Position::new(0, 13));
            assert_eq!(
                (opened, changed, closed),
                (
                    Some(full(vec![unknown_frob(call)])),
                    Some(full(Vec::new())),
                    None
                ),
            );
        });
    }

    /// A range counts lines from 0 and columns in bytes, so the two-byte
    /// character before the call moves its columns by two.
    #[test]
    fn a_range_is_in_lines_and_byte_columns() {
        TestScheduler::new().block_on(async {
            let server = KitLsp::new();
            open(&server, "filter a\nfilter \"\u{e9}\" == frob x").await;

            let call = Range::new(Position::new(1, 15), Position::new(1, 21));
            assert_eq!(pull(&server).await, Some(full(vec![unknown_frob(call)])));
        });
    }

    #[test]
    fn formatting_replaces_the_whole_text_with_one_edit() {
        let whole = Range::new(Position::new(0, 0), Position::new(0, 12));

        assert_eq!(
            formatted("filter  a==1"),
            Some(vec![TextEdit::new(whole, "filter a == 1".to_string())]),
        );
    }

    #[test]
    fn a_formatted_text_needs_no_edit() {
        assert_eq!(formatted("filter a == 1"), None);
    }

    /// A text that does not parse keeps its shape, since its diagnostics already
    /// say what is wrong with it.
    #[test]
    fn text_that_does_not_parse_is_left_alone() {
        assert_eq!(formatted("filter a =="), None);
    }

    #[test]
    fn a_document_not_open_is_not_formatted() {
        let edits = TestScheduler::new().block_on(async { format_request(&KitLsp::new()).await });

        assert_eq!(edits, None);
    }

    /// A hover answers the Markdown Kit gives the word under the position, over
    /// the word's range, here on the second line.
    #[test]
    fn hover_answers_markdown_over_the_word() {
        TestScheduler::new().block_on(async {
            let server = KitLsp::new();
            let text = "filter a\ntake 5";
            open(&server, text).await;
            let params = HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri() },
                    position: Position::new(1, 1),
                },
                work_done_progress_params: Default::default(),
            };
            let (_, value) = hover::hover(text, 10).expect("a hover over `take`");

            assert_eq!(
                server.hover(params).await.expect("a hover"),
                Some(Hover {
                    contents: HoverContents::Markup(MarkupContent {
                        kind: MarkupKind::Markdown,
                        value,
                    }),
                    range: Some(Range::new(Position::new(1, 0), Position::new(1, 4))),
                }),
            );
        });
    }
}
