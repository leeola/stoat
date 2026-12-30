//! LSP buffer-lifecycle plumbing. This module routes
//! [`crate::buffer::BufferId`] open / close / save / change events to
//! the workspace's [`crate::host::LspHost`] so a real language server
//! can keep its document mirror in sync with the editor.
//!
//! `did_open` fires synchronously per [`notify_buffer_opened`] and
//! `did_change` fires after a 50ms quiet window per
//! [`notify_buffer_changes_pending`]. `did_save` / `did_close` are
//! still pending; both wait on user-facing buffer-save / buffer-close
//! actions that do not yet exist.

use crate::{
    action_handlers::textobject,
    app::{self, Stoat, UpdateEffect},
    buffer::BufferId,
    buffer_registry::OpenOrigin,
    cursor_motion,
    display_map::InlayKind,
    editor_state::{EditorId, EditorState, PendingLanding, ScrollGlide},
    editor_view,
    host::{FsHost, LanguageServerFeature, LspHost, OffsetEncoding, lsp::LspResponseError},
    input_view::{InputView, SubmitTarget},
    location_picker::{LocationEntry, LocationPicker, line_text, location_haystack},
    lsp::{
        requests::{
            CodeActionEntry, CodeActionPicker, FormatResponse, InlayHintItem, RenameInputState,
            RenamePrep, WorkspaceSymbolEntry,
        },
        stamp::DocumentStamp,
        util::path_to_uri,
    },
    pending_chord::{DiagnosticDirection, LastMotion, TextobjectMode},
    render::editor,
    symbol_finder::{SymbolFinder, SymbolFinderEntry, SymbolFinderScope, SymbolTarget},
};
pub(crate) use lsp_types::Uri;
use lsp_types::{
    CodeActionContext, CodeActionOrCommand, CodeActionParams, DocumentFormattingParams,
    DocumentRangeFormattingParams, DocumentSymbolParams, GotoDefinitionParams,
    GotoDefinitionResponse, HoverParams, InlayHint, InlayHintLabel, InlayHintParams, OneOf,
    Position, PrepareRenameResponse, Range, ReferenceContext, ReferenceParams, RenameOptions,
    RenameParams, SymbolInformation, TextDocumentIdentifier, TextDocumentPositionParams, TextEdit,
    WorkDoneProgressParams, WorkspaceEdit, WorkspaceSymbol, WorkspaceSymbolParams,
    WorkspaceSymbolResponse,
};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io, ops,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use stoat_scheduler::Task;
use stoat_text::{Anchor, Bias, LineEnding, Rope, SelectionGoal};
use tracing::field;

/// Move the focused editor's primary cursor to the next or previous
/// LSP diagnostic for that buffer. No-op when the focused pane is
/// not an editor, the buffer has no path, or no diagnostic lies in
/// the requested direction.
pub(crate) fn goto_diagnostic(stoat: &mut Stoat, direction: DiagnosticDirection) -> UpdateEffect {
    // Repeating a search for the next one goes somewhere new, where repeating a
    // jump to the first goes nowhere, so only the two searches are repeatable.
    if matches!(
        direction,
        DiagnosticDirection::Next | DiagnosticDirection::Prev
    ) {
        stoat.last_motion = Some(LastMotion::Diagnostic { dir: direction });
    }
    let (cursor_offset, buffer_id, _rope) = {
        let Some(editor) = crate::action_handlers::focused_editor_mut(stoat) else {
            return UpdateEffect::None;
        };
        let snapshot = editor.display_map.snapshot();
        let buffer_snapshot = snapshot.buffer_snapshot();
        let sel = editor.selections.newest_anchor();
        let tail_off = buffer_snapshot.resolve_anchor(&sel.tail());
        let head_off = buffer_snapshot.resolve_anchor(&sel.head());
        let offset = stoat_text::cursor_offset(buffer_snapshot.rope(), tail_off, head_off);
        (offset, editor.buffer_id, buffer_snapshot.rope().clone())
    };

    let path = match stoat.active_workspace().buffers.path_for(buffer_id) {
        Some(p) => p.to_path_buf(),
        None => return UpdateEffect::None,
    };

    // Where each diagnostic sits now. The position the server named is in the
    // coordinates of text that has moved, so the anchor taken at publish is what
    // still points at it.
    let snapshot = {
        let editor = crate::action_handlers::focused_editor_mut(stoat).expect("editor");
        editor.display_map.snapshot()
    };
    let buffer_snapshot = snapshot.buffer_snapshot();
    let buffer_id = buffer_snapshot.buffer_id();
    // Both ends travel together through the one batch resolve, so the pair the
    // selection needs survives the trip rather than only where each span opens.
    let ends: Vec<Anchor> = stoat
        .diagnostics
        .spans(&path)
        .iter()
        .filter_map(|span| span.anchors)
        .filter(|(start, _)| start.buffer_id == Some(buffer_id))
        .flat_map(|(start, end)| [start, end])
        .collect();
    let offsets = buffer_snapshot.resolve_anchors_batch(&ends);
    let mut spans: Vec<(usize, usize)> = offsets
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| (p[0], p[1]))
        .collect();
    spans.sort_unstable();

    // Both directions compare where the diagnostic opens, so stepping back from
    // inside one leaves it rather than selecting it again.
    let target = match direction {
        DiagnosticDirection::Next => spans.into_iter().find(|&(start, _)| start > cursor_offset),
        DiagnosticDirection::Prev => spans
            .into_iter()
            .rev()
            .find(|&(start, _)| start < cursor_offset),
        // The ends of the sorted list, whatever the cursor is near.
        DiagnosticDirection::First => spans.first().copied(),
        DiagnosticDirection::Last => spans.last().copied(),
    };

    let Some((start, end)) = target else {
        return UpdateEffect::None;
    };

    // The origin goes on the jumplist before the motion lands, so the jump back
    // returns to the reading position rather than to the diagnostic.
    crate::action_handlers::jump::push_jump(stoat);

    let Some(editor) = crate::action_handlers::focused_editor_mut(stoat) else {
        return UpdateEffect::None;
    };
    let snapshot = editor.display_map.snapshot();
    let buffer_snapshot = snapshot.buffer_snapshot();
    editor.selections.set_single_range(
        buffer_snapshot.anchor_at(start, Bias::Right),
        buffer_snapshot.anchor_at(end, Bias::Left),
        matches!(direction, DiagnosticDirection::Prev),
        SelectionGoal::None,
    );
    UpdateEffect::Redraw
}

/// Discriminator for the goto-style LSP requests that all return
/// `Option<GotoDefinitionResponse>` (a single Location or list of
/// candidates) and feed the same `Stoat::pending_lsp_jump` slot.
#[derive(Debug, Clone, Copy)]
pub(crate) enum LspJumpKind {
    Definition,
    Declaration,
    TypeDefinition,
    Implementation,
}

impl LspJumpKind {
    fn feature(self) -> LanguageServerFeature {
        match self {
            Self::Definition => LanguageServerFeature::GotoDefinition,
            Self::Declaration => LanguageServerFeature::GotoDeclaration,
            Self::TypeDefinition => LanguageServerFeature::GotoTypeDefinition,
            Self::Implementation => LanguageServerFeature::GotoImplementation,
        }
    }

    fn warn_label(self) -> &'static str {
        match self {
            Self::Definition => "goto_definition",
            Self::Declaration => "goto_declaration",
            Self::TypeDefinition => "goto_type_definition",
            Self::Implementation => "goto_implementation",
        }
    }

    fn status_label(self) -> &'static str {
        match self {
            Self::Definition => "definition",
            Self::Declaration => "declaration",
            Self::TypeDefinition => "type definition",
            Self::Implementation => "implementation",
        }
    }
}

/// Issue a `textDocument/definition` request for the symbol under the
/// focused editor's primary cursor. Thin wrapper over [`lsp_jump`].
pub(crate) fn goto_definition(stoat: &mut Stoat) -> UpdateEffect {
    lsp_jump(stoat, LspJumpKind::Definition)
}

/// Issue a `textDocument/declaration` request for the symbol under the
/// focused editor's primary cursor. Thin wrapper over [`lsp_jump`].
pub(crate) fn goto_declaration(stoat: &mut Stoat) -> UpdateEffect {
    lsp_jump(stoat, LspJumpKind::Declaration)
}

/// Issue a `textDocument/typeDefinition` request for the symbol under
/// the focused editor's primary cursor. Thin wrapper over [`lsp_jump`].
pub(crate) fn goto_type_definition(stoat: &mut Stoat) -> UpdateEffect {
    lsp_jump(stoat, LspJumpKind::TypeDefinition)
}

/// Issue a `textDocument/implementation` request for the symbol under
/// the focused editor's primary cursor. Thin wrapper over [`lsp_jump`].
pub(crate) fn goto_implementation(stoat: &mut Stoat) -> UpdateEffect {
    lsp_jump(stoat, LspJumpKind::Implementation)
}

/// Issue a `textDocument/references` request for the symbol under the
/// focused editor's primary cursor and feed the results to the
/// multi-location picker via [`Stoat::pending_lsp_jump`]. A single
/// reference jumps directly. Several open the picker. The declaration is
/// included, matching the common editor default.
///
/// Falls back to code-graph reference navigation
/// ([`crate::code_index::nav::goto_references`]) when the server does not
/// advertise `references`, so references keep working with no language
/// server. No-op when the focused pane is not an editor, its buffer has
/// no path, or a review cursor does not map to a file line.
pub(crate) fn goto_references(stoat: &mut Stoat) -> UpdateEffect {
    let Some(site) = lsp_request_site(stoat) else {
        return UpdateEffect::None;
    };
    let hosts = crate::lsp::hosts::feature_hosts(
        stoat,
        site.buffer_id,
        LanguageServerFeature::GotoReference,
    );
    if hosts.is_empty() {
        return crate::code_index::nav::goto_references(stoat);
    }
    let Some(source_uri) = path_to_uri(&site.path) else {
        return UpdateEffect::None;
    };
    log_jump_request("references", &site.path, site.offset, &hosts);

    let fs = stoat.fs_host.clone();
    let open = open_ropes(stoat);
    let executor = stoat.executor.clone();
    let LspRequestSite {
        buffer_id,
        path: source_path,
        rope: source_rope,
        offset,
    } = site;
    // The position was measured after edits whose change may still be sitting in
    // its debounce, and a server cannot place a position in text it has not been
    // sent.
    let pending_change = crate::lsp::sync::flush_pending_did_change(stoat, buffer_id);
    let task = stoat.spawn_woken(async move {
        if let Some(pending_change) = pending_change {
            pending_change.await;
        }
        let requests = hosts.iter().map(|(_, host)| {
            let encoding = host.offset_encoding();
            let position = crate::lsp::util::byte_offset_to_lsp_pos(&source_rope, offset, encoding);
            let params = ReferenceParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier {
                        uri: source_uri.clone(),
                    },
                    position,
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: ReferenceContext {
                    include_declaration: true,
                },
            };
            async move { (encoding, host.references(params).await) }
        });
        let responses = futures::future::join_all(requests).await;

        let mut answers = Vec::new();
        for (encoding, result) in responses {
            match result {
                Ok(Some(locations)) => {
                    answers.push((encoding, GotoDefinitionResponse::Array(locations)))
                },
                Ok(None) => {},
                Err(err) => tracing::warn!(
                    target: "stoat::lsp",
                    ?err,
                    "references request failed",
                ),
            }
        }
        executor
            .spawn_blocking(move || {
                resolve_goto_targets(answers, &source_path, &source_rope, &open, &*fs)
            })
            .await
    });
    stoat.pending_lsp_jump.arm("references", task);
    UpdateEffect::None
}

/// The focused editor's cursor resolved to an LSP request site: the
/// source file, its rope, and the cursor's byte offset into it.
pub struct LspRequestSite {
    buffer_id: BufferId,
    pub path: PathBuf,
    pub rope: Rope,
    pub offset: usize,
}

/// Resolve the focused editor's cursor to an [`LspRequestSite`] for a
/// position-based request.
///
/// Returns `None` when the focused pane is not an editor or its buffer has
/// no path.
pub fn lsp_request_site(stoat: &mut Stoat) -> Option<LspRequestSite> {
    let (focused_offset, buffer_id, focused_rope) = {
        let editor = crate::action_handlers::focused_editor_mut(stoat)?;
        let snapshot = editor.display_map.snapshot();
        let buf_snap = snapshot.buffer_snapshot();
        let sel = editor.selections.newest_anchor();
        let tail_off = buf_snap.resolve_anchor(&sel.tail());
        let head_off = buf_snap.resolve_anchor(&sel.head());
        let offset = stoat_text::cursor_offset(buf_snap.rope(), tail_off, head_off);
        (offset, editor.buffer_id, buf_snap.rope().clone())
    };

    let path = stoat
        .active_workspace()
        .buffers
        .path_for(buffer_id)
        .map(Path::to_path_buf)?;

    Some(LspRequestSite {
        buffer_id,
        path,
        rope: focused_rope,
        offset: focused_offset,
    })
}

/// The rope of every open path-bound buffer, keyed by its path.
///
/// A goto target in an open file resolves against this text, because it is
/// what the server was sent. The file on disk does not hold the unsaved edits,
/// and it keeps its own line endings.
pub(crate) fn open_ropes(stoat: &Stoat) -> HashMap<PathBuf, Rope> {
    let buffers = &stoat.active_workspace().buffers;
    buffers
        .open_paths()
        .into_iter()
        .filter_map(|path| {
            let rope = buffers
                .get(buffers.id_for_path(&path)?)?
                .read()
                .ok()?
                .rope()
                .clone();
            Some((path, rope))
        })
        .collect()
}

/// Issue an LSP jump-style request (definition / type definition /
/// implementation / declaration) for the symbol under the focused
/// editor's primary cursor. The async response is stored on
/// [`Stoat::pending_lsp_jump`] and applied by [`pump_lsp_jumps`] on
/// the next render tick.
///
/// No-op when the focused pane is not an editor or the buffer has no
/// path. When the server does not advertise the matching
/// [`LanguageServerFeature`], reports the language-server state to the
/// status bar via [`report_lsp_unavailable`] instead of doing nothing.
///
/// Replacing the prior pending task drops it and cancels its spawned
/// future, so only one in-flight jump is tracked at a time.
fn lsp_jump(stoat: &mut Stoat, kind: LspJumpKind) -> UpdateEffect {
    let Some(site) = lsp_request_site(stoat) else {
        return UpdateEffect::None;
    };
    let hosts = crate::lsp::hosts::feature_hosts(stoat, site.buffer_id, kind.feature());
    if hosts.is_empty() {
        return crate::lsp::session::report_lsp_unavailable(
            stoat,
            kind.feature(),
            &format!("goto {}", kind.status_label()),
        );
    }
    let Some(source_uri) = path_to_uri(&site.path) else {
        return UpdateEffect::None;
    };
    log_jump_request(kind.status_label(), &site.path, site.offset, &hosts);

    let fs = stoat.fs_host.clone();
    let open = open_ropes(stoat);
    let executor = stoat.executor.clone();
    let LspRequestSite {
        buffer_id,
        path: source_path,
        rope: source_rope,
        offset,
    } = site;
    // The position was measured after edits whose change may still be sitting in
    // its debounce, and a server cannot place a position in text it has not been
    // sent.
    let pending_change = crate::lsp::sync::flush_pending_did_change(stoat, buffer_id);
    let task = stoat.spawn_woken(async move {
        if let Some(pending_change) = pending_change {
            pending_change.await;
        }
        let requests = hosts.iter().map(|(_, host)| {
            let encoding = host.offset_encoding();
            let position = crate::lsp::util::byte_offset_to_lsp_pos(&source_rope, offset, encoding);
            let params = GotoDefinitionParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier {
                        uri: source_uri.clone(),
                    },
                    position,
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            };
            async move {
                let result = match kind {
                    LspJumpKind::Definition => host.goto_definition(params).await,
                    LspJumpKind::Declaration => host.goto_declaration(params).await,
                    LspJumpKind::TypeDefinition => host.goto_type_definition(params).await,
                    LspJumpKind::Implementation => host.goto_implementation(params).await,
                };
                (encoding, result)
            }
        });
        let responses = futures::future::join_all(requests).await;

        let mut answers = Vec::new();
        for (encoding, result) in responses {
            match result {
                Ok(Some(response)) => answers.push((encoding, response)),
                Ok(None) => {},
                Err(err) => tracing::warn!(
                    target: "stoat::lsp",
                    request = kind.warn_label(),
                    ?err,
                    "lsp jump request failed",
                ),
            }
        }
        executor
            .spawn_blocking(move || {
                resolve_goto_targets(answers, &source_path, &source_rope, &open, &*fs)
            })
            .await
    });
    stoat.pending_lsp_jump.arm(kind.status_label(), task);
    UpdateEffect::None
}

/// Log a jump request of `kind` from `offset` in `path`, naming the servers
/// asked, so the session log pairs it with the `lsp jump result` line that
/// [`pump_lsp_jumps`] logs under the same kind.
fn log_jump_request(kind: &str, path: &Path, offset: usize, hosts: &[(String, Arc<dyn LspHost>)]) {
    tracing::info!(
        target: "stoat::lsp",
        kind,
        path = %path.display(),
        offset,
        servers = ?hosts.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(),
        "lsp jump requested"
    );
}

/// Resolve every server's goto answer into [`LocationEntry`] values.
///
/// The entries keep the order of `answers` and of the candidates inside each
/// one. One entry lets the caller jump directly, and several open a picker.
/// The resolve drops a candidate whose URI is not a `file:` path, or whose
/// file fails to read. The other candidates still resolve.
///
/// A goto request goes to every capable server, and two servers that index
/// one crate often answer with the same target. Only the first candidate for
/// each `(path, offset)` stays. The callers pass the answers in server
/// priority order, so the higher-priority server's copy is the one kept. A
/// redundant answer then does not open a picker over one target.
///
/// Each entry carries the byte offset under its server's [`OffsetEncoding`],
/// the 1-based line and column, the trimmed text of the target line, and the
/// bytes of the block a link names.
///
/// A server measures a position in an open file against the text it was
/// sent. Targets in the source file reuse `source_rope`, and targets in
/// another open file use its rope from `open`. The resolve reads each other
/// file through `fs` and builds its rope once for all the candidates in it, so
/// a file with no open buffer resolves too. That rope takes LF line endings, as
/// a buffer does, so the offset is the one the opened buffer holds. The reads
/// and the rope builds block, so both callers run this on the pool.
fn resolve_goto_targets(
    answers: Vec<(OffsetEncoding, GotoDefinitionResponse)>,
    source_path: &Path,
    source_rope: &Rope,
    open: &HashMap<PathBuf, Rope>,
    fs: &dyn FsHost,
) -> Vec<LocationEntry> {
    let candidates = answers.into_iter().flat_map(|(encoding, response)| {
        goto_candidates(response)
            .into_iter()
            .map(move |(uri, position, block)| (uri, position, block, encoding))
    });
    type Target = (usize, Position, Option<Range>, OffsetEncoding);
    let mut by_path: HashMap<PathBuf, Vec<Target>> = HashMap::new();
    for (index, (uri, position, block, encoding)) in candidates.enumerate() {
        if let Some(path) = crate::lsp::util::lsp_uri_to_path(&uri) {
            by_path
                .entry(path)
                .or_default()
                .push((index, position, block, encoding));
        }
    }

    let mut entries = Vec::new();
    for (path, targets) in by_path {
        let file_rope;
        let rope = if path == source_path {
            source_rope
        } else if let Some(rope) = open.get(&path) {
            rope
        } else {
            match crate::file_content::read_string_via_host(fs, &path) {
                Ok(text) => file_rope = Rope::from(LineEnding::normalize(&text).as_ref()),
                Err(err) => {
                    tracing::warn!(
                        target: "stoat::lsp",
                        path = %path.display(),
                        ?err,
                        "goto target file unreadable",
                    );
                    continue;
                },
            }
            &file_rope
        };

        let mut seen = HashSet::new();
        for (index, position, block, encoding) in targets {
            let offset = crate::lsp::util::lsp_pos_to_byte_offset(rope, position, encoding);
            if !seen.insert(offset) {
                continue;
            }
            let entry = LocationEntry {
                path: path.clone(),
                offset,
                line: position.line + 1,
                column: position.character + 1,
                text: line_text(rope, position.line),
                block: block.map(|range| {
                    crate::lsp::util::lsp_pos_to_byte_offset(rope, range.start, encoding)
                        ..crate::lsp::util::lsp_pos_to_byte_offset(rope, range.end, encoding)
                }),
            };
            entries.push((index, entry));
        }
    }

    entries.sort_unstable_by_key(|(index, _)| *index);
    entries.into_iter().map(|(_, entry)| entry).collect()
}

/// The target URI, the landing position, and the named block of each
/// candidate in `response`.
///
/// A link lands on its selection range, the symbol's name, because its target
/// range starts at the docs and attributes above the name. That target range
/// is the block, the whole declaration. A bare location names no block.
fn goto_candidates(response: GotoDefinitionResponse) -> Vec<(Uri, Position, Option<Range>)> {
    match response {
        GotoDefinitionResponse::Scalar(loc) => vec![(loc.uri, loc.range.start, None)],
        GotoDefinitionResponse::Array(locs) => locs
            .into_iter()
            .map(|loc| (loc.uri, loc.range.start, None))
            .collect(),
        GotoDefinitionResponse::Link(links) => links
            .into_iter()
            .map(|link| {
                (
                    link.target_uri,
                    link.target_selection_range.start,
                    Some(link.target_range),
                )
            })
            .collect(),
    }
}

/// Debounce before requesting inlay hints, so a burst of edits or scrolls
/// collapses into a single viewport request.
const INLAY_HINT_DEBOUNCE: Duration = Duration::from_millis(100);

/// Everything a viewport inlay-hint request carries. It holds the editor that
/// asks, the target buffer and version, the visible display-row window, the rope
/// for offset conversion, and the built request params.
pub struct InlayHintRequest {
    editor_id: EditorId,
    buffer_id: BufferId,
    version: u64,
    scroll_row: u32,
    end_row: u32,
    rope: Rope,
    pub params: InlayHintParams,
}

/// Tell the language servers of every changed text, and ask them about the
/// files that are open.
///
/// The end of an event calls this, and so does the background pass of a frame.
/// The answer to a format or to a code action changes a text between two
/// events, and a background read opens one there. A call that finds nothing new
/// since the last one sends nothing.
///
/// The highlights of the symbol under the cursor are no part of this. They
/// follow the cursor through
/// [`crate::lsp::document_highlight::follow_moved_cursor`].
pub(crate) fn follow_texts(stoat: &mut Stoat) {
    crate::lsp::sync::notify_buffer_changes_pending(stoat);
    inlay_hints_trigger(stoat);
    crate::lsp::pull_diagnostics::pull_diagnostics_trigger(stoat);
    crate::lsp::semantic_tokens::semantic_tokens_trigger(stoat);
    crate::lsp::folding::folding_ranges_trigger(stoat);
}

/// Request inlay hints for the focused editor's viewport when enabled, the
/// server supports them, and the (editor, buffer, version, visible rows) key
/// changed since the last request. A newly-focused editor, buffer edits and
/// scrolls change the key and re-request. The response is applied by
/// [`pump_lsp_inlay_hints`].
pub fn inlay_hints_trigger(stoat: &mut Stoat) {
    if !stoat.inlay_hints_enabled {
        return;
    }
    request_inlay_hints(stoat, INLAY_HINT_DEBOUNCE);
}

/// The `(editor_id, buffer_id, version, scroll_row, end_row)` inlay-hint dedupe
/// key of `editor`, or `None` when it has no viewport.
///
/// Mirrors [`build_inlay_hint_request`]'s editor read without cloning the rope,
/// so the trigger can bail before host resolution.
fn inlay_hint_key(
    (editor_id, editor): (EditorId, &mut EditorState),
) -> Option<(EditorId, BufferId, u64, u32, u32)> {
    let viewport = editor.viewport_rows?;
    let scroll_row = editor.scroll_row;
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    let end_row = (scroll_row + viewport).min(snapshot.line_count());
    Some((
        editor_id,
        editor.buffer_id,
        buf_snap.version(),
        scroll_row,
        end_row,
    ))
}

/// Issue a viewport inlay-hint request for the focused editor, waiting
/// `debounce` before the server call (pass [`Duration::ZERO`] to skip it).
///
/// Returns whether a server capable of inlay hints was found.
///
/// A capable server still returns `true` without spawning when the request is
/// not viable yet (no viewport, a review view, a scroll glide still in flight)
/// or when the (editor, buffer, version, visible rows) key has not moved. The
/// caller treats inlay hints as available either way, and the per-frame trigger
/// requests once viable. The response is applied by [`pump_lsp_inlay_hints`].
fn request_inlay_hints(stoat: &mut Stoat, debounce: Duration) -> bool {
    let Some((_, buffer_id)) = stoat.focused_editor_ids() else {
        return false;
    };
    // A wheel notch moves the scroll row, and the key includes it, so a flick
    // would arm and cancel a request per notch and discard every one of them.
    // The viewport the glide lands on is the only one worth asking about, and
    // the settle in `Stoat::frame_tick` triggers for it.
    if crate::action_handlers::focused_editor_mut(stoat)
        .is_some_and(|editor| editor.scroll_glide != ScrollGlide::None)
    {
        return true;
    }
    let Some(key) = app::focused_editor_entry(stoat).and_then(inlay_hint_key) else {
        return true;
    };
    if stoat.last_inlay_hint_key == Some(key) {
        return true;
    }

    let Some((_, host)) =
        crate::lsp::hosts::feature_hosts(stoat, buffer_id, LanguageServerFeature::InlayHints)
            .into_iter()
            .next()
    else {
        return false;
    };
    let encoding = host.offset_encoding();
    let Some(request) = build_inlay_hint_request(stoat, encoding) else {
        return true;
    };

    stoat.last_inlay_hint_key = Some((
        request.editor_id,
        request.buffer_id,
        request.version,
        request.scroll_row,
        request.end_row,
    ));

    let InlayHintRequest {
        editor_id,
        buffer_id,
        version,
        rope,
        params,
        ..
    } = request;
    let executor = stoat.executor.clone();
    let task = stoat.spawn_woken(async move {
        if !debounce.is_zero() {
            executor.timer(debounce).await;
        }
        let ask = || host.range_inlay_hint(params.clone());
        match crate::lsp::retry::until_settled(&executor, ask).await {
            Ok(Some(hints)) => Some((
                editor_id,
                buffer_id,
                version,
                convert_inlay_hints(hints, &rope, encoding),
            )),
            Ok(None) => None,
            Err(err) => {
                tracing::warn!(target: "stoat::lsp", ?err, "inlay_hint request failed");
                None
            },
        }
    });
    stoat.pending_inlay_hint_request.arm(task);
    true
}

/// Enable inlay hints from the ToggleInlayHints action, requesting the focused
/// viewport immediately and acknowledging in the status bar.
///
/// Skips the scroll debounce so hints appear on the keystroke rather than after
/// the settle delay. Reports "inlay hints on" when a capable server was found,
/// even if the request cannot be built yet, since the per-frame trigger issues
/// it once viable. Reports the [`report_lsp_unavailable`] reason otherwise.
pub(crate) fn enable_inlay_hints_now(stoat: &mut Stoat) {
    if request_inlay_hints(stoat, Duration::ZERO) {
        crate::lsp::session::set_lsp_status(stoat, "inlay hints on".to_string());
    } else {
        crate::lsp::session::report_lsp_unavailable(
            stoat,
            LanguageServerFeature::InlayHints,
            "inlay hints",
        );
    }
}

pub fn build_inlay_hint_request(
    stoat: &mut Stoat,
    encoding: OffsetEncoding,
) -> Option<InlayHintRequest> {
    let (editor_id, buffer_id, version, scroll_row, end_row, rope, start_offset, end_offset) = {
        let (editor_id, editor) = app::focused_editor_entry(stoat)?;
        let viewport = editor.viewport_rows?;
        let scroll_row = editor.scroll_row;
        let snapshot = editor.display_map.snapshot();
        let buf_snap = snapshot.buffer_snapshot();
        let rope = buf_snap.rope().clone();
        let end_row = (scroll_row + viewport).min(snapshot.line_count());
        // A request takes one range, so under shown ranges it spans all of them
        // and the hidden rows between.
        let visible = editor::visible_byte_ranges(&snapshot, scroll_row, end_row);
        let start_offset = visible
            .iter()
            .map(|range| range.start)
            .min()
            .unwrap_or(rope.len());
        let end_offset = visible
            .iter()
            .map(|range| range.end)
            .max()
            .unwrap_or(rope.len());
        (
            editor_id,
            editor.buffer_id,
            buf_snap.version(),
            scroll_row,
            end_row,
            rope,
            start_offset,
            end_offset,
        )
    };

    let path = stoat
        .active_workspace()
        .buffers
        .path_for(buffer_id)
        .map(Path::to_path_buf)?;
    let uri = path_to_uri(&path)?;
    let range = Range::new(
        crate::lsp::util::byte_offset_to_lsp_pos(&rope, start_offset, encoding),
        crate::lsp::util::byte_offset_to_lsp_pos(&rope, end_offset, encoding),
    );
    let params = InlayHintParams {
        work_done_progress_params: Default::default(),
        text_document: TextDocumentIdentifier { uri },
        range,
    };

    Some(InlayHintRequest {
        editor_id,
        buffer_id,
        version,
        scroll_row,
        end_row,
        rope,
        params,
    })
}

/// Convert LSP inlay hints into [`InlayHintItem`]s using the request-time rope.
/// Both LSP hint kinds render as [`InlayKind::Hint`].
fn convert_inlay_hints(
    hints: Vec<InlayHint>,
    rope: &Rope,
    encoding: OffsetEncoding,
) -> Vec<InlayHintItem> {
    let positions: Vec<Position> = hints.iter().map(|hint| hint.position).collect();
    let offsets = crate::lsp::util::lsp_positions_to_byte_offsets_batch(rope, &positions, encoding);
    hints
        .into_iter()
        .zip(offsets)
        .map(|(hint, offset)| (offset, inlay_hint_text(&hint), InlayKind::Hint))
        .collect()
}

/// The rendered text of a hint. The label is joined when the server sends parts,
/// then wrapped in any requested left or right padding spaces.
fn inlay_hint_text(hint: &InlayHint) -> String {
    let core: String = match &hint.label {
        InlayHintLabel::String(s) => s.clone(),
        InlayHintLabel::LabelParts(parts) => parts.iter().map(|part| part.value.as_str()).collect(),
    };
    let mut text = String::new();
    if hint.padding_left == Some(true) {
        text.push(' ');
    }
    text.push_str(&core);
    if hint.padding_right == Some(true) {
        text.push(' ');
    }
    text
}

/// Poll any in-flight inlay-hint request and splice the results into the display
/// map of the editor that asked, replacing its previous hint inlays. Returns true
/// when state changed.
pub(crate) fn pump_lsp_inlay_hints(stoat: &mut Stoat) -> bool {
    let Some(response) = stoat.pending_inlay_hint_request.poll(&stoat.redraw_notify) else {
        return false;
    };
    if let Some((editor_id, buffer_id, version, items)) = response
        && let Some(editor) = crate::lsp::requesting_editor_at(stoat, editor_id, buffer_id, version)
    {
        apply_inlay_hints(editor, items);
    }
    true
}

fn apply_inlay_hints(editor: &mut EditorState, items: Vec<InlayHintItem>) {
    let inserts: Vec<(Anchor, String, InlayKind)> = {
        let snapshot = editor.display_map.snapshot();
        let buf_snap = snapshot.buffer_snapshot();
        items
            .into_iter()
            .map(|(offset, text, kind)| (buf_snap.anchor_at(offset, Bias::Left), text, kind))
            .collect()
    };

    let prev = std::mem::take(&mut editor.hint_inlay_ids);
    editor.hint_inlay_ids = editor.display_map.splice_inlays(prev, inserts);
}

/// Remove every inlay hint from every editor's display map, across all
/// workspaces.
///
/// A hint is spliced into the editor that asked for it, so with splits or after
/// a change of the focus, hints sit in editors that are not focused. Once the
/// toggle is off the trigger returns early and never runs again, so a
/// focused-only clear would strand those hints forever. The sweep must reach
/// every editor.
pub(crate) fn clear_inlay_hints(stoat: &mut Stoat) {
    for ws in stoat.workspaces.values_mut() {
        for editor in ws.editors.values_mut() {
            let prev = std::mem::take(&mut editor.hint_inlay_ids);
            if !prev.is_empty() {
                editor.display_map.splice_inlays(prev, Vec::new());
            }
        }
    }
}

/// Issue a `textDocument/codeAction` request for the focused editor's
/// primary selection range. The async response is stored on
/// [`Stoat::pending_code_action_request`] and applied by
/// [`pump_lsp_code_actions`] on the next render tick.
///
/// No-op when the focused pane is not an editor or the buffer has no
/// path. When the server does not advertise
/// [`LanguageServerFeature::CodeAction`], reports the language-server
/// state to the status bar instead. Replacing the prior pending
/// task drops it, cancelling its spawned future -- only one in-flight
/// code-action request is tracked at a time.
pub(crate) fn code_action(stoat: &mut Stoat) -> UpdateEffect {
    let (range_byte, anchor_offset, buffer_id, source_rope) = {
        let Some(editor) = crate::action_handlers::focused_editor_mut(stoat) else {
            return UpdateEffect::None;
        };
        let snapshot = editor.display_map.snapshot();
        let buf_snap = snapshot.buffer_snapshot();
        let sel = editor.selections.newest_anchor();
        let start = buf_snap.resolve_anchor(&sel.start);
        let end = buf_snap.resolve_anchor(&sel.end);
        let tail_off = buf_snap.resolve_anchor(&sel.tail());
        let head_off = buf_snap.resolve_anchor(&sel.head());
        let head = stoat_text::cursor_offset(buf_snap.rope(), tail_off, head_off);
        let (lo, hi) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        ((lo, hi), head, editor.buffer_id, buf_snap.rope().clone())
    };

    let Some((server, host)) =
        crate::lsp::hosts::feature_hosts(stoat, buffer_id, LanguageServerFeature::CodeAction)
            .into_iter()
            .next()
    else {
        return crate::lsp::session::report_lsp_unavailable(
            stoat,
            LanguageServerFeature::CodeAction,
            "code actions",
        );
    };
    let encoding = host.offset_encoding();

    let Some(source_path) = stoat
        .active_workspace()
        .buffers
        .path_for(buffer_id)
        .map(Path::to_path_buf)
    else {
        return UpdateEffect::None;
    };
    let Some(source_uri) = path_to_uri(&source_path) else {
        return UpdateEffect::None;
    };

    let lsp_range = crate::lsp::util::byte_range_to_lsp_range(
        &source_rope,
        range_byte.0..range_byte.1,
        encoding,
    );

    tracing::info!(
        target: "stoat::lsp",
        path = %source_path.display(),
        server = %server,
        "code actions requested"
    );
    let params = CodeActionParams {
        text_document: TextDocumentIdentifier { uri: source_uri },
        range: lsp_range,
        context: CodeActionContext {
            diagnostics: Vec::new(),
            only: None,
            trigger_kind: None,
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };

    let pending_change = crate::lsp::sync::flush_pending_did_change(stoat, buffer_id);
    let requested_at = DocumentStamp::take(stoat, buffer_id, encoding);
    let task = stoat.spawn_woken(async move {
        if let Some(pending_change) = pending_change {
            pending_change.await;
        }
        match host.code_action(params).await {
            Ok(Some(actions)) => Some(actions),
            Ok(None) => None,
            Err(err) => {
                tracing::warn!(target: "stoat::lsp", ?err, "code_action request failed");
                None
            },
        }
    });
    stoat.pending_code_action_request.arm(task);
    stoat.pending_code_action_picker = Some(CodeActionPicker {
        entries: Vec::new(),
        anchor_offset,
        selected_idx: 0,
        server,
        requested_at,
    });
    // The picker is reset to an empty list above so a stale popup
    // from a prior request does not persist while the new one is
    // in flight; pump_lsp_code_actions overwrites it on response.
    UpdateEffect::None
}

/// Poll any in-flight code-action request
/// ([`Stoat::pending_code_action_request`]) and translate the result
/// into a [`CodeActionPicker`]. Filters out `Command`-only entries
/// and `CodeAction` items that have neither a `WorkspaceEdit` nor a
/// resolve trigger. Clears the picker when no actionable entries
/// remain.
pub(crate) fn pump_lsp_code_actions(stoat: &mut Stoat) -> bool {
    let Some(outcome) = stoat.pending_code_action_request.poll(&stoat.redraw_notify) else {
        return false;
    };
    match outcome {
        Some(actions) => {
            let server = stoat
                .pending_code_action_picker
                .as_ref()
                .map(|picker| picker.server.clone())
                .unwrap_or_default();
            let entries: Vec<CodeActionEntry> = actions
                .into_iter()
                .filter_map(|item| match item {
                    CodeActionOrCommand::CodeAction(ca) => {
                        match (ca.edit.clone(), ca.data.clone(), ca.command.clone()) {
                            (Some(edit), _, command) => Some(CodeActionEntry::Direct {
                                title: ca.title.clone(),
                                edit: Box::new(edit),
                                command,
                                server: server.clone(),
                            }),
                            (None, Some(_), _) => Some(CodeActionEntry::NeedsResolve {
                                title: ca.title.clone(),
                                action: Box::new(ca),
                                server: server.clone(),
                            }),
                            (None, None, Some(command)) => Some(CodeActionEntry::Command {
                                title: ca.title.clone(),
                                command,
                                server: server.clone(),
                            }),
                            (None, None, None) => None,
                        }
                    },
                    CodeActionOrCommand::Command(command) => Some(CodeActionEntry::Command {
                        title: command.title.clone(),
                        command,
                        server: server.clone(),
                    }),
                })
                .collect();
            tracing::debug!(
                target: "stoat::lsp",
                server = %server,
                count = entries.len(),
                "code actions landed"
            );
            if entries.is_empty() {
                crate::lsp::session::set_lsp_status(
                    stoat,
                    "lsp: no code actions available".to_string(),
                );
                stoat.pending_code_action_picker = None;
            } else if let Some(picker) = stoat.pending_code_action_picker.as_mut() {
                picker.entries = entries;
            }
            true
        },
        None => {
            tracing::debug!(target: "stoat::lsp", count = 0, "code actions landed");
            crate::lsp::session::set_lsp_status(
                stoat,
                "lsp: no code actions available".to_string(),
            );
            stoat.pending_code_action_picker = None;
            true
        },
    }
}

/// Poll any in-flight `codeAction/resolve` task
/// ([`Stoat::pending_code_action_resolve`]). On `Ready(Some(edit))`
/// applies the edit via [`crate::lsp::edit_apply::apply_workspace_edit`];
/// errors are logged and swallowed so a malformed edit does not crash
/// the app. On `Ready(None)` the resolve produced no edit, which is a
/// silent no-op.
pub(crate) fn pump_lsp_code_action_resolve(stoat: &mut Stoat) -> bool {
    let Some((requested_at, edit)) = stoat.pending_code_action_resolve.poll(&stoat.redraw_notify)
    else {
        return false;
    };
    if let Some(edit) = edit
        && !skipped_as_stale(stoat, &requested_at, "code action")
    {
        apply_code_action_edit(stoat, edit, requested_at.encoding());
    }
    true
}

/// Whether the buffer moved since `stamp` was taken, reporting a skipped `what`
/// in the status bar when it did.
///
/// A reply names offsets in the text the request measured. Applying it to a
/// buffer that has changed since puts the edit somewhere the user never asked
/// for, so the reply is dropped and the reason said out loud.
fn skipped_as_stale(stoat: &mut Stoat, stamp: &DocumentStamp, what: &str) -> bool {
    if stamp.is_current(stoat) {
        return false;
    }
    tracing::warn!(target: "stoat::lsp", what, "lsp reply skipped, buffer changed");
    crate::lsp::session::set_lsp_status(stoat, format!("lsp: {what} skipped, buffer changed"));
    true
}

/// Apply a code-action [`WorkspaceEdit`], and say in the status row why one
/// fails.
///
/// Code actions arrive from the server and may fail to apply for
/// reasons orthogonal to user action (URI scheme, missing buffer);
/// crashing the app on a server-driven failure is the wrong shape.
fn apply_code_action_edit(stoat: &mut Stoat, edit: WorkspaceEdit, encoding: OffsetEncoding) {
    if let Err(err) = crate::lsp::edit_apply::apply_workspace_edit(stoat, edit, encoding) {
        tracing::warn!(
            target: "stoat::lsp",
            ?err,
            "code_action workspace edit failed to apply",
        );
        crate::lsp::session::set_lsp_status(
            stoat,
            format!("lsp: code action failed, {}", err.status_text()),
        );
    }
}

/// User has picked entry `index` from the open code-action picker.
/// `Direct` entries apply immediately; `NeedsResolve` entries spawn
/// a `codeAction/resolve` task whose result is applied by
/// [`pump_lsp_code_action_resolve`]. Clears the picker either way.
/// No-op when no picker is open or `index` is out of range.
///
/// The pick drops a `Direct` entry when the buffer moved since the request,
/// and the status bar says so.
pub fn pick_code_action(stoat: &mut Stoat, index: usize) -> bool {
    let Some(picker) = stoat.pending_code_action_picker.take() else {
        return false;
    };
    let requested_at = picker.requested_at;
    let Some(entry) = picker.entries.into_iter().nth(index) else {
        return false;
    };
    tracing::info!(target: "stoat::lsp", index, title = entry.title(), "code action picked");
    let buffer_id = stoat.focused_editor_ids().map(|(_, id)| id);
    match entry {
        CodeActionEntry::Direct {
            edit,
            command,
            server,
            ..
        } => {
            if let Some(stamp) = requested_at
                && skipped_as_stale(stoat, &stamp, "code action")
            {
                return true;
            }
            let encoding = resolve_code_action_host(stoat, &server, buffer_id).offset_encoding();
            apply_code_action_edit(stoat, *edit, encoding);
            if let Some(command) = command {
                dispatch_execute_command(stoat, &server, buffer_id, command);
            }
        },
        CodeActionEntry::NeedsResolve { action, server, .. } => {
            let lsp = resolve_code_action_host(stoat, &server, buffer_id);
            let encoding = lsp.offset_encoding();
            let task = stoat.spawn_woken(async move {
                match lsp.code_action_resolve(*action).await {
                    Ok(resolved) => resolved.edit,
                    Err(err) => {
                        tracing::warn!(
                            target: "stoat::lsp",
                            ?err,
                            "codeAction/resolve request failed",
                        );
                        None
                    },
                }
            });
            let stamp = buffer_id.and_then(|id| DocumentStamp::take(stoat, id, encoding));
            stoat.pending_code_action_resolve.arm(stamp, task);
        },
        CodeActionEntry::Command {
            command, server, ..
        } => {
            dispatch_execute_command(stoat, &server, buffer_id, command);
        },
    }
    true
}

/// Resolve the host a code action's resolve or command should target: the named
/// producing server, falling back to the buffer's code-action host and then the
/// sole host.
fn resolve_code_action_host(
    stoat: &Stoat,
    server: &str,
    buffer_id: Option<BufferId>,
) -> Arc<dyn LspHost> {
    if let Some(host) = stoat.lsp_registry.client(server) {
        return host;
    }
    match buffer_id {
        Some(id) => {
            crate::lsp::hosts::lsp_for_feature(stoat, id, LanguageServerFeature::CodeAction)
        },
        None => crate::lsp::hosts::lsp_host(stoat),
    }
}

/// Spawn a `workspace/executeCommand` request through
/// [`Stoat::executor`] and detach the task. The result `Option<Value>`
/// is generally a server-side side-effect (servers that produce edits
/// reply via the `workspace/applyEdit` request path); errors are
/// logged and swallowed so a failing command does not crash the app.
fn dispatch_execute_command(
    stoat: &Stoat,
    server: &str,
    buffer_id: Option<BufferId>,
    command: lsp_types::Command,
) {
    let lsp = resolve_code_action_host(stoat, server, buffer_id);
    let label = command.command.clone();
    let params = lsp_types::ExecuteCommandParams {
        command: command.command,
        arguments: command.arguments.unwrap_or_default(),
        work_done_progress_params: Default::default(),
    };
    stoat
        .executor
        .spawn(async move {
            if let Err(err) = lsp.execute_command(params).await {
                tracing::warn!(
                    target: "stoat::lsp",
                    ?err,
                    command = %label,
                    "workspace/executeCommand request failed",
                );
            }
        })
        .detach();
}

/// Issue a `textDocument/prepareRename` request for the symbol under
/// the focused editor's primary cursor. The async response is stored
/// on [`Stoat::pending_prepare_rename`] and applied by
/// [`pump_lsp_prepare_rename`] on the next render tick.
///
/// Not every server that renames has that request. The first one that has it
/// takes the rename, and without any the first one that renames takes it. The
/// name starts from [`rename_seed`] then, as it does when a server answers
/// with the default behavior.
///
/// No-op when the focused pane is not an editor or the buffer has no
/// path. When the server does not advertise
/// [`LanguageServerFeature::RenameSymbol`], reports the language-server
/// state to the status bar instead.
pub(crate) fn rename_symbol(stoat: &mut Stoat) -> UpdateEffect {
    let (cursor_offset, selection, buffer_id, source_rope) = {
        let Some(editor) = crate::action_handlers::focused_editor_mut(stoat) else {
            return UpdateEffect::None;
        };
        let snapshot = editor.display_map.snapshot();
        let buf_snap = snapshot.buffer_snapshot();
        let sel = editor.selections.newest_anchor();
        let tail_off = buf_snap.resolve_anchor(&sel.tail());
        let head_off = buf_snap.resolve_anchor(&sel.head());
        let offset = stoat_text::cursor_offset(buf_snap.rope(), tail_off, head_off);
        let selection = tail_off.min(head_off)..tail_off.max(head_off);
        (offset, selection, editor.buffer_id, buf_snap.rope().clone())
    };

    let servers =
        crate::lsp::hosts::feature_hosts(stoat, buffer_id, LanguageServerFeature::RenameSymbol);
    let preparing = servers.iter().find(|(_, host)| {
        matches!(
            host.capabilities().rename_provider,
            Some(OneOf::Right(RenameOptions {
                prepare_provider: Some(true),
                ..
            }))
        )
    });
    let prepares = preparing.is_some();
    let Some((server, host)) = preparing.or(servers.first()).cloned() else {
        return crate::lsp::session::report_lsp_unavailable(
            stoat,
            LanguageServerFeature::RenameSymbol,
            "rename",
        );
    };
    let server = Some(server);
    let encoding = host.offset_encoding();

    let Some(source_path) = stoat
        .active_workspace()
        .buffers
        .path_for(buffer_id)
        .map(Path::to_path_buf)
    else {
        return UpdateEffect::None;
    };
    let Some(source_uri) = path_to_uri(&source_path) else {
        return UpdateEffect::None;
    };

    let position = crate::lsp::util::byte_offset_to_lsp_pos(&source_rope, cursor_offset, encoding);

    let params = TextDocumentPositionParams {
        text_document: TextDocumentIdentifier {
            uri: source_uri.clone(),
        },
        position,
    };

    let pending_change = crate::lsp::sync::flush_pending_did_change(stoat, buffer_id);
    let task = stoat.spawn_woken(async move {
        if let Some(pending_change) = pending_change {
            pending_change.await;
        }
        let answer = if prepares {
            host.prepare_rename(params).await
        } else {
            Ok(Some(PrepareRenameResponse::DefaultBehavior {
                default_behavior: true,
            }))
        };
        let response = match answer {
            Ok(Some(resp)) => resp,
            Ok(None) => return Err("nothing to rename here".to_string()),
            Err(err) => {
                tracing::warn!(target: "stoat::lsp", ?err, "prepare_rename request failed");
                return Err(refusal_text(&err));
            },
        };
        let placeholder = match response {
            PrepareRenameResponse::Range(range) => {
                let span = crate::lsp::util::lsp_range_to_byte_range(&source_rope, range, encoding);
                source_rope.slice(span).to_string()
            },
            PrepareRenameResponse::RangeWithPlaceholder { placeholder, .. } => placeholder,
            PrepareRenameResponse::DefaultBehavior { .. } => {
                rename_seed(&source_rope, selection, cursor_offset)
            },
        };
        Ok(RenamePrep {
            source_uri,
            symbol_position: position,
            placeholder,
            server,
            buffer_id,
        })
    });
    stoat.pending_prepare_rename.arm(task);
    UpdateEffect::None
}

/// The name that a rename starts from when the server leaves it to the editor.
///
/// That is the text of a selection of more than one character, and the word at
/// the cursor otherwise.
fn rename_seed(rope: &Rope, selection: ops::Range<usize>, cursor: usize) -> String {
    let selected = rope.slice(selection).to_string();
    if selected.chars().nth(1).is_some() {
        return selected;
    }
    textobject::find_textobject_word(rope, cursor, TextobjectMode::Inner, false)
        .map(|word| rope.slice(word).to_string())
        .unwrap_or_default()
}

/// Poll any in-flight prepare-rename task and, on `Ready(Ok)`, open
/// the input modal seeded with the placeholder text. The input is born
/// in insert mode so typing routes through `handle_insert_key` into the
/// modal's [`InputView`]. A refusal opens nothing, and the status row says
/// why.
pub(crate) fn pump_lsp_prepare_rename(stoat: &mut Stoat) -> bool {
    let Some(outcome) = stoat.pending_prepare_rename.poll(&stoat.redraw_notify) else {
        return false;
    };
    match outcome {
        Ok(prep) => {
            let anchor_offset = {
                let Some(editor) = crate::action_handlers::focused_editor_mut(stoat) else {
                    return true;
                };
                let snapshot = editor.display_map.snapshot();
                let buf_snap = snapshot.buffer_snapshot();
                let sel = editor.selections.newest_anchor();
                let tail_off = buf_snap.resolve_anchor(&sel.tail());
                let head_off = buf_snap.resolve_anchor(&sel.head());
                stoat_text::cursor_offset(buf_snap.rope(), tail_off, head_off)
            };
            let executor = stoat.executor.clone();
            let ws = stoat.active_workspace_mut();
            let input = InputView::create(
                ws,
                executor,
                SubmitTarget::RenameSymbol,
                &prep.placeholder,
                "insert",
            );
            stoat.rename_input = Some(RenameInputState {
                input,
                source_uri: prep.source_uri,
                symbol_position: prep.symbol_position,
                anchor_offset,
                server: prep.server,
                buffer_id: prep.buffer_id,
            });
            true
        },
        Err(reason) => {
            report_refused_rename(stoat, &reason);
            true
        },
    }
}

/// Submit the rename input: read the typed text, fire
/// `textDocument/rename`, and tear down the modal. Returns true when
/// the modal was open (so the caller can short-circuit other submit
/// branches).
pub fn rename_input_submit(stoat: &mut Stoat) -> bool {
    let Some(rename_state) = stoat.rename_input.take() else {
        return false;
    };
    let new_name = rename_state.input.text(stoat.active_workspace());
    let ws = stoat.active_workspace_mut();
    rename_state.input.dispose(ws);

    if new_name.is_empty() {
        return true;
    }

    tracing::info!(
        target: "stoat::lsp",
        new_name = %new_name,
        uri = rename_state.source_uri.as_str(),
        "rename requested"
    );
    let params = RenameParams {
        text_document_position: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier {
                uri: rename_state.source_uri,
            },
            position: rename_state.symbol_position,
        },
        new_name,
        work_done_progress_params: WorkDoneProgressParams::default(),
    };
    let lsp = rename_state
        .server
        .as_deref()
        .and_then(|name| stoat.lsp_registry.client(name))
        .unwrap_or_else(|| {
            crate::lsp::hosts::lsp_for_feature(
                stoat,
                rename_state.buffer_id,
                LanguageServerFeature::RenameSymbol,
            )
        });
    let encoding = lsp.offset_encoding();
    let task = stoat.spawn_woken(async move {
        lsp.rename(params).await.map_err(|err| {
            tracing::warn!(target: "stoat::lsp", ?err, "rename request failed");
            refusal_text(&err)
        })
    });
    let stamp = DocumentStamp::take(stoat, rename_state.buffer_id, encoding);
    stoat.pending_rename.arm(stamp, task);
    true
}

/// Say in the status row that the server refused a rename.
fn report_refused_rename(stoat: &mut Stoat, reason: &str) {
    crate::lsp::session::set_lsp_status(stoat, format!("lsp: rename refused, {reason}"));
}

/// What a failed request tells the reader.
///
/// A server that refuses one says why in a sentence of its own, which stands
/// without the protocol's number for the error.
fn refusal_text(err: &io::Error) -> String {
    err.get_ref()
        .and_then(|err| err.downcast_ref::<LspResponseError>())
        .map_or_else(|| err.to_string(), |refusal| refusal.message.clone())
}

/// Cancel the rename input modal without firing rename. Disposes the
/// embedded input.
pub fn rename_input_cancel(stoat: &mut Stoat) -> bool {
    let Some(rename_state) = stoat.rename_input.take() else {
        return false;
    };
    let ws = stoat.active_workspace_mut();
    rename_state.input.dispose(ws);
    true
}

/// Poll any in-flight rename task and apply its [`WorkspaceEdit`].
pub(crate) fn pump_lsp_rename(stoat: &mut Stoat) -> bool {
    let Some((requested_at, answer)) = stoat.pending_rename.poll(&stoat.redraw_notify) else {
        return false;
    };
    let edit = answer.unwrap_or_else(|reason| {
        report_refused_rename(stoat, &reason);
        None
    });
    if let Some(edit) = edit
        && !skipped_as_stale(stoat, &requested_at, "rename")
    {
        let encoding = requested_at.encoding();
        match crate::lsp::edit_apply::apply_workspace_edit(stoat, edit, encoding) {
            Ok(outcome) => tracing::info!(
                target: "stoat::lsp",
                files = outcome.buffers_edited.len(),
                "rename applied"
            ),
            Err(err) => {
                tracing::warn!(
                    target: "stoat::lsp",
                    ?err,
                    "rename workspace edit failed to apply",
                );
                crate::lsp::session::set_lsp_status(
                    stoat,
                    format!("lsp: rename failed, {}", err.status_text()),
                );
            },
        }
        // The pump runs outside the input loop that arms the change debounce.
        crate::lsp::sync::notify_buffer_changes_pending(stoat);
    }
    true
}

/// Issue a `textDocument/documentSymbol` request for the focused
/// buffer. The async response is stored on
/// [`Stoat::pending_symbol_picker_request`] and applied by
/// [`pump_lsp_symbol_picker`] on the next render tick.
///
/// Over a changes view, the request goes to every file of the stack, and the
/// finder lists their symbols in stack order.
///
/// No-op when the focused pane is not an editor or the buffer has no
/// path. When the server does not advertise
/// [`LanguageServerFeature::DocumentSymbols`], reports the
/// language-server state to the status bar instead.
pub(crate) fn open_symbol_picker(stoat: &mut Stoat) -> UpdateEffect {
    if stoat.active_workspace().focused_diff_changes().is_some() {
        return open_stack_symbol_picker(stoat);
    }
    let (buffer_id, rope) = {
        let Some(editor) = crate::action_handlers::focused_editor_mut(stoat) else {
            return UpdateEffect::None;
        };
        let snapshot = editor.display_map.snapshot();
        let buf_snap = snapshot.buffer_snapshot();
        (editor.buffer_id, buf_snap.rope().clone())
    };

    let hosts =
        crate::lsp::hosts::feature_hosts(stoat, buffer_id, LanguageServerFeature::DocumentSymbols);
    if hosts.is_empty() {
        return crate::lsp::session::report_lsp_unavailable(
            stoat,
            LanguageServerFeature::DocumentSymbols,
            "document symbols",
        );
    }

    let Some(source_path) = stoat
        .active_workspace()
        .buffers
        .path_for(buffer_id)
        .map(Path::to_path_buf)
    else {
        return UpdateEffect::None;
    };
    let Some(source_uri) = path_to_uri(&source_path) else {
        return UpdateEffect::None;
    };

    let params = DocumentSymbolParams {
        text_document: TextDocumentIdentifier { uri: source_uri },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };

    let pending_change = crate::lsp::sync::flush_pending_did_change(stoat, buffer_id);
    let task = stoat.spawn_woken(document_symbol_entries(hosts, params, rope, pending_change));
    stoat.pending_symbol_picker_request.arm(task);
    stoat.set_focused_mode("normal".into());
    let executor = stoat.executor.clone();
    let finder = {
        let ws = stoat.active_workspace_mut();
        SymbolFinder::new(
            ws,
            executor,
            buffer_id,
            SymbolFinderScope::Document,
            Vec::new(),
        )
    };
    stoat.symbol_finder = Some(finder);
    UpdateEffect::None
}

/// [`open_symbol_picker`] over a changes view, which lists the document
/// symbols of every file of the stack in stack order.
///
/// Each entry targets its own file's excerpt. A file whose language has no
/// server with document symbols adds no entry. When no file has one, the status
/// bar reports the language-server state instead.
fn open_stack_symbol_picker(stoat: &mut Stoat) -> UpdateEffect {
    let (focused_buffer, files) = {
        let ws = stoat.active_workspace();
        let Some(state) = ws.focused_diff_changes() else {
            return UpdateEffect::None;
        };
        let Some(focused) = state.focused_excerpt() else {
            return UpdateEffect::None;
        };
        let files: Vec<(BufferId, PathBuf, Rope)> = state
            .excerpts
            .iter()
            .filter(|excerpt| excerpt.shows_rows())
            .filter_map(|excerpt| {
                let path = ws.buffers.path_for(excerpt.buffer_id)?.to_path_buf();
                let rope = ws
                    .buffers
                    .get(excerpt.buffer_id)?
                    .read()
                    .ok()?
                    .rope()
                    .clone();
                Some((excerpt.buffer_id, path, rope))
            })
            .collect();
        (focused.buffer_id, files)
    };

    let mut requests = Vec::with_capacity(files.len());
    for (buffer, path, rope) in files {
        let hosts =
            crate::lsp::hosts::feature_hosts(stoat, buffer, LanguageServerFeature::DocumentSymbols);
        if hosts.is_empty() {
            continue;
        }
        let Some(uri) = path_to_uri(&path) else {
            continue;
        };
        let params = DocumentSymbolParams {
            text_document: TextDocumentIdentifier { uri },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        let pending_change = crate::lsp::sync::flush_pending_did_change(stoat, buffer);
        let entries = document_symbol_entries(hosts, params, rope, pending_change);
        requests.push((buffer, path, entries));
    }
    if requests.is_empty() {
        return crate::lsp::session::report_lsp_unavailable(
            stoat,
            LanguageServerFeature::DocumentSymbols,
            "document symbols",
        );
    }

    let task = stoat.spawn_woken(async move {
        let files = requests
            .into_iter()
            .map(|(buffer, path, entries)| async move {
                let entries = entries.await;
                entries
                    .into_iter()
                    .map(|entry| in_excerpt(entry, buffer, &path))
                    .collect::<Vec<_>>()
            });
        futures::future::join_all(files)
            .await
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
    });
    stoat.pending_symbol_picker_request.arm(task);
    stoat.set_focused_mode("normal".into());
    let executor = stoat.executor.clone();
    let finder = {
        let ws = stoat.active_workspace_mut();
        SymbolFinder::new(
            ws,
            executor,
            focused_buffer,
            SymbolFinderScope::Changes,
            Vec::new(),
        )
    };
    stoat.symbol_finder = Some(finder);
    UpdateEffect::None
}

/// `entry` with its offset target moved into the file of a changes view's
/// excerpt.
fn in_excerpt(entry: SymbolFinderEntry, buffer: BufferId, path: &Path) -> SymbolFinderEntry {
    let SymbolTarget::Offset(offset) = entry.target else {
        return entry;
    };
    SymbolFinderEntry {
        target: SymbolTarget::Excerpt {
            buffer,
            path: path.to_path_buf(),
            offset,
        },
        ..entry
    }
}

/// The document symbols that `hosts` report for one file, as finder entries
/// resolved against `rope` in each host's own offset encoding.
///
/// Awaits `pending_change` first, so each server answers for the text that
/// `rope` holds. A host that fails or answers nothing adds no entry.
async fn document_symbol_entries(
    hosts: Vec<(String, Arc<dyn LspHost>)>,
    params: DocumentSymbolParams,
    rope: Rope,
    pending_change: Option<Task<()>>,
) -> Vec<SymbolFinderEntry> {
    if let Some(pending_change) = pending_change {
        pending_change.await;
    }
    let requests = hosts.iter().map(|(_, host)| {
        let encoding = host.offset_encoding();
        let params = params.clone();
        async move { (encoding, host.document_symbol(params).await) }
    });
    let responses = futures::future::join_all(requests).await;

    let mut entries = Vec::new();
    for (encoding, result) in responses {
        match result {
            Ok(Some(response)) => entries.extend(crate::symbol_finder::symbol_picker_entries(
                &rope, encoding, response,
            )),
            Ok(None) => {},
            Err(err) => {
                tracing::warn!(target: "stoat::lsp", ?err, "document_symbol request failed")
            },
        }
    }
    entries
}

/// Poll any in-flight document-symbol request and fill the open
/// [`SymbolFinder`] with the entries every capable server merged, refiltering
/// against the current query.
///
/// The request task converts and concatenates each server's response, so this
/// only installs the result. An empty result keeps the modal open over an empty
/// list, matching finder behavior.
pub(crate) fn pump_lsp_symbol_picker(stoat: &mut Stoat) -> bool {
    let Some(entries) = stoat
        .pending_symbol_picker_request
        .poll(&stoat.redraw_notify)
    else {
        return false;
    };
    let query = symbol_finder_query(stoat);
    if let Some(finder) = stoat.symbol_finder.as_mut() {
        finder.set_entries(entries, &query);
    }
    true
}

/// The text currently typed into the symbol finder's input, or empty when no
/// finder is open.
fn symbol_finder_query(stoat: &Stoat) -> String {
    stoat
        .symbol_finder
        .as_ref()
        .map(|finder| finder.input.text(stoat.active_workspace()))
        .unwrap_or_default()
}

/// Refilter the open symbol finder against its current input on the render/idle
/// path, so typing narrows the list without a dedicated key handler.
///
/// Document scope filters the fixed list locally. Workspace scope also re-issues
/// `workspace/symbol` whenever the query changes, coalesced to one request in
/// flight. A change while a request is pending sets `query_dirty`, and the pump
/// re-fires with the latest text when the in-flight request lands.
pub(crate) fn sync_symbol_finder(stoat: &mut Stoat) {
    let query = symbol_finder_query(stoat);

    let (reissue, servers, buffer_id) = match stoat.symbol_finder.as_ref() {
        Some(finder) => (
            finder.scope == SymbolFinderScope::Workspace && finder.last_query != query,
            finder.servers.clone(),
            finder.buffer_id,
        ),
        None => return,
    };

    if reissue {
        let in_flight = stoat.pending_workspace_symbol_request.is_pending();
        if let Some(finder) = stoat.symbol_finder.as_mut() {
            finder.last_query = query.clone();
            finder.query_dirty = in_flight;
        }
        if !in_flight {
            let task = spawn_workspace_symbol_request(stoat, &servers, buffer_id, query.clone());
            stoat.pending_workspace_symbol_request.arm(task);
        }
    }

    if let Some(finder) = stoat.symbol_finder.as_mut() {
        finder.refilter(&query);
    }

    crate::symbol_finder::sync_symbol_finder_preview(stoat);
    sync_symbol_finder_doc(stoat);
}

/// Fire a hover request for the selected symbol's documentation when the
/// selection changes, coalesced to one request in flight keyed by the filtered
/// index it targets. A moved selection clears the stale doc. The next tick
/// re-fires once the in-flight request lands.
fn sync_symbol_finder_doc(stoat: &mut Stoat) {
    let Some((buffer_id, sel_key, target)) = stoat.symbol_finder.as_ref().map(|finder| {
        let target = finder.selected_entry().map(|e| e.target.clone());
        let sel_key = target.as_ref().map(|_| finder.selected);
        (finder.buffer_id, sel_key, target)
    }) else {
        return;
    };

    let (doc_for, in_flight) = match stoat.symbol_finder.as_ref() {
        Some(finder) => (finder.doc_for, finder.pending_doc.is_some()),
        None => return,
    };

    if doc_for == sel_key {
        return;
    }

    if let Some(finder) = stoat.symbol_finder.as_mut() {
        finder.doc_markdown = None;
        finder.doc_lines = None;
    }
    if in_flight {
        return;
    }

    let Some(target) = target else {
        if let Some(finder) = stoat.symbol_finder.as_mut() {
            finder.doc_for = None;
        }
        return;
    };

    let task = spawn_symbol_doc_request(stoat, buffer_id, &target);
    if let Some(finder) = stoat.symbol_finder.as_mut() {
        finder.pending_doc = task;
        finder.doc_for = sel_key;
    }
}

/// Fire one `textDocument/hover` for a symbol entry's documentation, returning
/// the flattened markdown or `None` on an empty, failed, or unroutable response.
///
/// Document entries convert their buffer offset to an LSP position. A changes
/// view's entries convert their offset in their own file and ask that file's
/// server. Workspace entries use their stored position and path. Best-effort:
/// when a server that never received the file rejects the request, the answer
/// is `None`.
fn spawn_symbol_doc_request(
    stoat: &mut Stoat,
    buffer_id: BufferId,
    target: &SymbolTarget,
) -> Option<Task<Option<String>>> {
    let host_buffer = match target {
        SymbolTarget::Excerpt { buffer, .. } => *buffer,
        SymbolTarget::Offset(_) | SymbolTarget::Workspace { .. } => buffer_id,
    };
    let (_, host) =
        crate::lsp::hosts::feature_hosts(stoat, host_buffer, LanguageServerFeature::Hover)
            .into_iter()
            .next()?;
    let encoding = host.offset_encoding();

    let (uri, position) = match target {
        SymbolTarget::Offset(offset) => {
            let ws = stoat.active_workspace();
            let path = ws.buffers.path_for(buffer_id).map(Path::to_path_buf)?;
            let uri = path_to_uri(&path)?;
            let rope = ws.buffers.get(buffer_id)?.read().ok()?.rope().clone();
            let position = crate::lsp::util::byte_offset_to_lsp_pos(&rope, *offset, encoding);
            (uri, position)
        },
        SymbolTarget::Excerpt {
            buffer,
            path,
            offset,
        } => {
            let ws = stoat.active_workspace();
            let rope = ws.buffers.get(*buffer)?.read().ok()?.rope().clone();
            let position = crate::lsp::util::byte_offset_to_lsp_pos(&rope, *offset, encoding);
            (path_to_uri(path)?, position)
        },
        SymbolTarget::Workspace { path, position, .. } => (path_to_uri(path)?, *position),
    };

    let params = HoverParams {
        text_document_position_params: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri },
            position,
        },
        work_done_progress_params: Default::default(),
    };

    Some(stoat.spawn_woken(async move {
        match host.hover(params).await {
            Ok(Some(hover)) => {
                let (text, _plain) = crate::lsp::hover::flatten_hover_contents(hover.contents);
                (!text.is_empty()).then_some(text)
            },
            _ => None,
        }
    }))
}

/// Poll the in-flight symbol-doc hover and install its markdown, discarding a
/// response whose selection has since moved so the pump's next sync re-fires.
pub fn pump_symbol_finder_doc(stoat: &mut Stoat) -> bool {
    let Some(finder) = stoat.symbol_finder.as_mut() else {
        return false;
    };
    let Some(mut task) = finder.pending_doc.take() else {
        return false;
    };
    let waker = stoat_scheduler::notify_waker(&stoat.redraw_notify);
    let mut cx = Context::from_waker(&waker);
    match Pin::new(&mut task).poll(&mut cx) {
        Poll::Ready(doc) => {
            let sel_key = finder.selected_entry().map(|_| finder.selected);
            if finder.doc_for == sel_key {
                finder.doc_markdown = doc;
                finder.doc_lines = None;
            }
            true
        },
        Poll::Pending => {
            finder.pending_doc = Some(task);
            false
        },
    }
}

/// Apply the user's pick from the open graph-navigation picker, jumping to the
/// entry's symbol and opening another file if needed, and clear the picker.
///
/// No-op when no picker is open or `index` is out of range.
pub(crate) fn pick_symbol(stoat: &mut Stoat, index: usize) -> bool {
    let Some(picker) = stoat.pending_symbol_picker.take() else {
        return false;
    };
    let Some(entry) = picker.entries.into_iter().nth(index) else {
        return false;
    };
    crate::code_index::nav::jump_to_symbol(stoat, entry.symbol);
    true
}

/// Convert a workspace-symbol result into a finder entry, taking the display
/// line from the target position and a cross-file [`SymbolTarget::Workspace`].
fn workspace_finder_entry(entry: WorkspaceSymbolEntry) -> SymbolFinderEntry {
    SymbolFinderEntry {
        title: entry.title,
        kind: entry.kind,
        line: entry.position.line,
        target: SymbolTarget::Workspace {
            path: entry.path,
            position: entry.position,
            encoding: entry.encoding,
        },
    }
}

/// Open the workspace-symbol query input modal. When the server does not
/// advertise [`LanguageServerFeature::WorkspaceSymbols`], reports the
/// language-server state to the status bar instead of opening. The input is
/// born in insert mode so typing routes through `handle_insert_key` into the
/// modal's [`InputView`]. The modal seed is empty;
/// submit fires the request, cancel disposes the input.
pub(crate) fn open_workspace_symbol_picker(stoat: &mut Stoat) -> UpdateEffect {
    let Some((_, buffer_id)) = stoat.focused_editor_ids() else {
        return UpdateEffect::None;
    };
    let servers: Vec<String> =
        crate::lsp::hosts::feature_hosts(stoat, buffer_id, LanguageServerFeature::WorkspaceSymbols)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
    if servers.is_empty() {
        return crate::lsp::session::report_lsp_unavailable(
            stoat,
            LanguageServerFeature::WorkspaceSymbols,
            "workspace symbols",
        );
    }

    let task = spawn_workspace_symbol_request(stoat, &servers, buffer_id, String::new());
    stoat.pending_workspace_symbol_request.arm(task);
    stoat.set_focused_mode("normal".into());

    let executor = stoat.executor.clone();
    let finder = {
        let ws = stoat.active_workspace_mut();
        SymbolFinder::new(
            ws,
            executor,
            buffer_id,
            SymbolFinderScope::Workspace,
            servers,
        )
    };
    stoat.symbol_finder = Some(finder);
    UpdateEffect::Redraw
}

/// Fire a `workspace/symbol` request for `query` across `servers`, falling back
/// to every capable host on `buffer_id` when the named servers no longer
/// resolve. Each server's response is converted with its own offset encoding
/// and merged into the returned entries.
fn spawn_workspace_symbol_request(
    stoat: &mut Stoat,
    servers: &[String],
    buffer_id: BufferId,
    query: String,
) -> Task<Vec<WorkspaceSymbolEntry>> {
    let params = WorkspaceSymbolParams {
        query,
        work_done_progress_params: WorkDoneProgressParams::default(),
        partial_result_params: Default::default(),
    };

    let mut hosts: Vec<Arc<dyn LspHost>> = servers
        .iter()
        .filter_map(|name| stoat.lsp_registry.client(name))
        .collect();
    if hosts.is_empty() {
        hosts = crate::lsp::hosts::feature_hosts(
            stoat,
            buffer_id,
            LanguageServerFeature::WorkspaceSymbols,
        )
        .into_iter()
        .map(|(_, host)| host)
        .collect();
    }

    stoat.spawn_woken(async move {
        let requests = hosts.iter().map(|host| {
            let encoding = host.offset_encoding();
            let params = params.clone();
            async move { (encoding, host.workspace_symbol(params).await) }
        });
        let responses = futures::future::join_all(requests).await;

        let mut entries = Vec::new();
        for (encoding, result) in responses {
            match result {
                Ok(Some(response)) => entries.extend(workspace_symbol_entries(response, encoding)),
                Ok(None) => {},
                Err(err) => {
                    tracing::warn!(target: "stoat::lsp", ?err, "workspace_symbol request failed")
                },
            }
        }
        entries
    })
}

/// Poll any in-flight workspace-symbol request and fill the
/// [`WorkspaceSymbolPicker`] with the entries every capable server merged.
///
/// The request task converts and concatenates each server's response, so this
/// only installs the result. Drops the picker when no server returned an entry.
pub(crate) fn pump_lsp_workspace_symbol(stoat: &mut Stoat) -> bool {
    let Some(entries) = stoat
        .pending_workspace_symbol_request
        .poll(&stoat.redraw_notify)
    else {
        return false;
    };
    let Some(finder) = stoat.symbol_finder.as_ref() else {
        return true;
    };
    let dirty = finder.query_dirty;
    let servers = finder.servers.clone();
    let buffer_id = finder.buffer_id;
    let query = finder.input.text(stoat.active_workspace());

    let finder_entries: Vec<SymbolFinderEntry> =
        entries.into_iter().map(workspace_finder_entry).collect();
    if let Some(finder) = stoat.symbol_finder.as_mut() {
        finder.set_entries(finder_entries, &query);
        finder.query_dirty = false;
    }
    if dirty {
        let task = spawn_workspace_symbol_request(stoat, &servers, buffer_id, query);
        stoat.pending_workspace_symbol_request.arm(task);
    }
    true
}

fn workspace_symbol_entries(
    response: WorkspaceSymbolResponse,
    encoding: OffsetEncoding,
) -> Vec<WorkspaceSymbolEntry> {
    let mut entries: Vec<WorkspaceSymbolEntry> = Vec::new();
    match response {
        WorkspaceSymbolResponse::Flat(items) => {
            for SymbolInformation {
                name,
                location,
                kind,
                ..
            } in items
            {
                let Some(path) = crate::lsp::util::lsp_uri_to_path(&location.uri) else {
                    continue;
                };
                entries.push(WorkspaceSymbolEntry {
                    title: name,
                    kind: Some(kind),
                    path,
                    position: location.range.start,
                    encoding,
                });
            }
        },
        WorkspaceSymbolResponse::Nested(items) => {
            for WorkspaceSymbol {
                name,
                location,
                kind,
                ..
            } in items
            {
                let (uri, position) = match location {
                    OneOf::Left(loc) => (loc.uri, loc.range.start),
                    OneOf::Right(workspace_loc) => {
                        // `WorkspaceLocation` carries no range, so fall back to
                        // the start of file. A future `workspaceSymbol/resolve`
                        // round-trip would refine this.
                        (workspace_loc.uri, Position::new(0, 0))
                    },
                };
                let Some(path) = crate::lsp::util::lsp_uri_to_path(&uri) else {
                    continue;
                };
                entries.push(WorkspaceSymbolEntry {
                    title: name,
                    kind: Some(kind),
                    path,
                    position,
                    encoding,
                });
            }
        },
    }
    entries
}

/// Issue a `textDocument/rangeFormatting` request for the focused
/// editor's primary selection. The async response is stored on
/// [`Stoat::pending_format_request`] and applied by
/// [`pump_lsp_format`] on the next render tick.
///
/// No-op when the focused pane is not an editor or the buffer has no
/// path. A server can format a document and no part of one, so the request
/// goes to the first formatter that takes a range. Without one, reports the
/// language-server state to the status bar instead.
pub(crate) fn format_selections(stoat: &mut Stoat) -> UpdateEffect {
    let (range_byte, buffer_id, source_rope) = {
        let Some(editor) = crate::action_handlers::focused_editor_mut(stoat) else {
            return UpdateEffect::None;
        };
        let snapshot = editor.display_map.snapshot();
        let buf_snap = snapshot.buffer_snapshot();
        let sel = editor.selections.newest_anchor();
        let start = buf_snap.resolve_anchor(&sel.start);
        let end = buf_snap.resolve_anchor(&sel.end);
        let (lo, hi) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        ((lo, hi), editor.buffer_id, buf_snap.rope().clone())
    };

    let Some((_, host)) =
        crate::lsp::hosts::feature_hosts(stoat, buffer_id, LanguageServerFeature::Format)
            .into_iter()
            .find(|(_, host)| {
                matches!(
                    host.capabilities().document_range_formatting_provider,
                    Some(OneOf::Left(true) | OneOf::Right(_))
                )
            })
    else {
        return crate::lsp::session::report_lsp_unavailable(
            stoat,
            LanguageServerFeature::Format,
            "range formatting",
        );
    };
    let encoding = host.offset_encoding();

    let Some(source_path) = stoat
        .active_workspace()
        .buffers
        .path_for(buffer_id)
        .map(Path::to_path_buf)
    else {
        return UpdateEffect::None;
    };
    let Some(source_uri) = path_to_uri(&source_path) else {
        return UpdateEffect::None;
    };

    let lsp_range = crate::lsp::util::byte_range_to_lsp_range(
        &source_rope,
        range_byte.0..range_byte.1,
        encoding,
    );

    tracing::info!(target: "stoat::lsp", path = %source_path.display(), "format requested");
    let params = DocumentRangeFormattingParams {
        text_document: TextDocumentIdentifier {
            uri: source_uri.clone(),
        },
        range: lsp_range,
        options: stoat.buffer_formatting_options(buffer_id),
        work_done_progress_params: WorkDoneProgressParams::default(),
    };

    let pending_change = crate::lsp::sync::flush_pending_did_change(stoat, buffer_id);
    let task = stoat.spawn_woken(async move {
        if let Some(pending_change) = pending_change {
            pending_change.await;
        }
        format_answer(source_uri, host.range_formatting(params).await)
    });
    let stamp = DocumentStamp::take(stoat, buffer_id, encoding);
    stoat.pending_format_request.arm(stamp, task);
    UpdateEffect::None
}

/// Issue a `textDocument/formatting` request for the whole focused
/// document. The async response is stored on
/// [`Stoat::pending_format_request`] and applied by [`pump_lsp_format`]
/// on the next render tick, sharing the single-document apply path with
/// [`format_selections`].
///
/// No-op when the focused pane is not an editor or the buffer has no
/// path. When the server does not advertise
/// [`LanguageServerFeature::Format`], reports the language-server state
/// to the status bar instead.
///
/// A JSON or RON file that the focused editor shows as Structured Text in
/// Data View sends no request. It takes the canonical layout as one undo
/// step, as [`super::data::format_file`] tells. A YAML file and a data file
/// shown as text take the request like any other buffer.
///
/// A query hosted behind the focused text gives the keys back to the text
/// first, so the format rewrites the file rather than the query.
pub(crate) fn format_document(stoat: &mut Stoat) -> UpdateEffect {
    super::table::leave_query(stoat);
    if let Some(effect) = super::data::format_file(stoat) {
        return effect;
    }
    let Some(buffer_id) = crate::action_handlers::focused_editor_mut(stoat).map(|e| e.buffer_id)
    else {
        return UpdateEffect::None;
    };
    let Some((_, host)) =
        crate::lsp::hosts::feature_hosts(stoat, buffer_id, LanguageServerFeature::Format)
            .into_iter()
            .next()
    else {
        return crate::lsp::session::report_lsp_unavailable(
            stoat,
            LanguageServerFeature::Format,
            "format",
        );
    };
    let encoding = host.offset_encoding();

    let Some(source_path) = stoat
        .active_workspace()
        .buffers
        .path_for(buffer_id)
        .map(Path::to_path_buf)
    else {
        return UpdateEffect::None;
    };
    let Some(source_uri) = path_to_uri(&source_path) else {
        return UpdateEffect::None;
    };

    tracing::info!(target: "stoat::lsp", path = %source_path.display(), "format requested");
    let params = DocumentFormattingParams {
        text_document: TextDocumentIdentifier {
            uri: source_uri.clone(),
        },
        options: stoat.buffer_formatting_options(buffer_id),
        work_done_progress_params: WorkDoneProgressParams::default(),
    };

    let pending_change = crate::lsp::sync::flush_pending_did_change(stoat, buffer_id);
    let task = stoat.spawn_woken(async move {
        if let Some(pending_change) = pending_change {
            pending_change.await;
        }
        format_answer(source_uri, host.formatting(params).await)
    });
    let stamp = DocumentStamp::take(stoat, buffer_id, encoding);
    stoat.pending_format_request.arm(stamp, task);
    UpdateEffect::None
}

/// The edits that a server's `answer` asks for in the document at `uri`, or what
/// the status row says of a refusal.
///
/// A formatter that leaves the text alone asks for none.
fn format_answer(
    uri: Uri,
    answer: io::Result<Option<Vec<TextEdit>>>,
) -> Result<Option<FormatResponse>, String> {
    let edits = answer.map_err(|err| {
        tracing::warn!(target: "stoat::lsp", ?err, "formatting request failed");
        refusal_text(&err)
    })?;
    Ok(edits
        .filter(|edits| !edits.is_empty())
        .map(|edits| FormatResponse { uri, edits }))
}

/// Poll any in-flight format request and apply the returned text
/// edits as a single-document [`WorkspaceEdit`]. The status row says why a
/// server refused the request. Errors from
/// [`crate::lsp::edit_apply::apply_workspace_edit`] are logged and
/// swallowed so a malformed edit does not crash the app.
pub(crate) fn pump_lsp_format(stoat: &mut Stoat) -> bool {
    let Some((requested_at, answer)) = stoat.pending_format_request.poll(&stoat.redraw_notify)
    else {
        return false;
    };
    let response = answer.unwrap_or_else(|reason| {
        crate::lsp::session::set_lsp_status(stoat, format!("lsp: format refused, {reason}"));
        None
    });
    if let Some(FormatResponse { uri, edits }) = response
        && !skipped_as_stale(stoat, &requested_at, "format")
    {
        let (uri_text, edit_count) = (uri.as_str().to_owned(), edits.len());
        #[allow(clippy::mutable_key_type)]
        let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
        changes.insert(uri, edits);
        let edit = WorkspaceEdit {
            changes: Some(changes),
            document_changes: None,
            change_annotations: None,
        };
        match crate::lsp::edit_apply::apply_workspace_edit(stoat, edit, requested_at.encoding()) {
            Ok(_) => tracing::info!(
                target: "stoat::lsp",
                uri = uri_text.as_str(),
                edits = edit_count,
                "format applied"
            ),
            Err(err) => tracing::warn!(
                target: "stoat::lsp",
                ?err,
                "format text edit failed to apply",
            ),
        }
    }
    true
}

/// Build the multi-location picker over `entries`, with its prompt focused.
///
/// The input opens in insert mode so the reader narrows the candidates by
/// typing, the way every other target list works.
///
/// The editor under the picker resets to normal mode, as the file finder's
/// does. The picker opens from the `space l` leader, and the editor keeps the
/// mode it held when focus returns to it on close.
pub fn open_location_picker(stoat: &mut Stoat, entries: Vec<LocationEntry>) -> LocationPicker {
    let haystacks = entries.iter().map(location_haystack).collect();
    let executor = stoat.executor.clone();
    let redraw = stoat.redraw_notify.clone();
    stoat.set_focused_mode("normal".into());
    let ws = stoat.active_workspace_mut();
    let input = InputView::create(
        ws,
        executor.clone(),
        SubmitTarget::LocationPicker,
        "",
        "insert",
    );
    let preview = crate::picker::Preview::new(ws, executor.clone());
    LocationPicker::new(entries, haystacks, input, preview, executor, redraw)
}

/// Poll any in-flight LSP jump request ([`Stoat::pending_lsp_jump`])
/// and dispatch on how many locations resolved. Zero locations reports
/// "lsp: no {label} found" in the status bar, naming the jump kind. One
/// jumps to it directly via [`apply_jump`]. Two or more
/// open a [`LocationPicker`] in [`Stoat::location_picker`] so the user
/// chooses. A request still running stays in its slot. Returns true when
/// state changed so the caller can request a redraw.
pub(crate) fn pump_lsp_jumps(stoat: &mut Stoat) -> bool {
    let Some((label, mut entries)) = stoat.pending_lsp_jump.poll(&stoat.redraw_notify) else {
        return false;
    };
    tracing::info!(
        target: "stoat::lsp",
        kind = label,
        results = entries.len(),
        landing = entries.first().map(|entry| field::display(entry.path.display())),
        "lsp jump result"
    );
    match entries.len() {
        0 => crate::lsp::session::set_lsp_status(stoat, format!("lsp: no {label} found")),
        1 => {
            let entry = entries.remove(0);
            apply_jump(stoat, &entry.path, entry.offset, entry.block);
        },
        _ => {
            stoat.location_picker = Some(open_location_picker(stoat, entries));
        },
    }
    true
}

/// Open `path` in the focused pane and collapse every selection onto
/// `offset`. Opening is a no-op when the file is already the pane's
/// buffer.
///
/// Over a changes view, a destination on a row the stack shows lands on that
/// row of the stack, which follows the cursor, and the view stays. Any other
/// destination opens its file in the pane, and the view's stack parks.
///
/// A `block` of bytes, the declaration a link names, frames in the pane per
/// [`editor_view::frame_jump_on_block`]. A jump with no block lands per
/// [`editor_view::land_jump`], centered when the cursor leaves the padding
/// band.
///
/// In an editor showing chosen ranges, a destination on a hidden row lands on
/// the nearest shown point per [`EditorState::confine_selections`]. In View
/// Format, a destination on a blank the layout hides lands on the byte after
/// the blanks per [`EditorState::leave_hidden_runs`].
pub fn apply_jump(stoat: &mut Stoat, path: &Path, offset: usize, block: Option<ops::Range<usize>>) {
    super::jump::push_jump(stoat);
    if super::diff_changes::land_jump_in_stack(stoat, path, offset) {
        return;
    }

    let buffer_before =
        crate::action_handlers::focused_editor_mut(stoat).map(|editor| editor.buffer_id);

    let focused = stoat.active_workspace().panes.focus();
    if crate::buffer_lifecycle::open_file_in_pane_now(stoat, focused, path, OpenOrigin::Visited)
        .is_none()
    {
        return;
    }
    cursor_motion::jump_to_offset(stoat, offset);

    let scrolloff = stoat.settings.scrolloff.unwrap_or(3);
    let Some(editor) = crate::action_handlers::focused_editor_mut(stoat) else {
        return;
    };
    editor.confine_selections(None);
    editor.leave_hidden_runs(None, false);

    // Landing in another file shows its editor in the pane, so the center
    // waits for the rows the next paint measures.
    let same_buffer = Some(editor.buffer_id) == buffer_before;
    match (block, same_buffer) {
        (Some(block), _) => {
            editor_view::frame_jump_on_block(editor, block, scrolloff, same_buffer);
        },
        (None, true) => {
            editor_view::land_jump(editor, scrolloff);
        },
        (None, false) => {
            editor.pending_landing = Some(PendingLanding::Center { scrolloff });
        },
    }
}

/// Poll every in-flight LSP request once, and report whether any of them
/// answered.
///
/// The run loop and the test harness both drive these features. A pump
/// enumerated in only one of the two silently never runs in the other, so this
/// is the one list both call.
///
/// This binds each result first and combines them after. A short-circuited OR
/// leaves later pumps unpolled, and the harness settles by repeating the call
/// until it reports `false`.
pub(crate) fn pump_all(stoat: &mut Stoat) -> bool {
    let jumps = pump_lsp_jumps(stoat);
    let hover = crate::lsp::hover::pump_lsp_hover(stoat);
    let signature_help = crate::lsp::signature_help::pump_lsp_signature_help(stoat);

    let inlay_hints = pump_lsp_inlay_hints(stoat);
    let document_highlight = crate::lsp::document_highlight::pump_lsp_document_highlight(stoat);
    let pull_diagnostics = crate::lsp::pull_diagnostics::pump_lsp_pull_diagnostics(stoat);
    let semantic_tokens = crate::lsp::semantic_tokens::pump_lsp_semantic_tokens(stoat);
    let folding_ranges = crate::lsp::folding::pump_lsp_folding_ranges(stoat);

    let code_actions = pump_lsp_code_actions(stoat);
    let code_action_resolve = pump_lsp_code_action_resolve(stoat);
    let prepare_rename = pump_lsp_prepare_rename(stoat);
    let rename = pump_lsp_rename(stoat);

    let symbol_picker = pump_lsp_symbol_picker(stoat);
    let workspace_symbol = pump_lsp_workspace_symbol(stoat);
    let symbol_finder_doc = pump_symbol_finder_doc(stoat);
    sync_symbol_finder(stoat);

    let format = pump_lsp_format(stoat);

    jumps
        || hover
        || signature_help
        || inlay_hints
        || document_highlight
        || pull_diagnostics
        || semantic_tokens
        || folding_ranges
        || code_actions
        || code_action_resolve
        || prepare_rename
        || rename
        || symbol_picker
        || workspace_symbol
        || symbol_finder_doc
        || format
}

#[cfg(test)]
mod tests {

    use ratatui::style::Style;

    /// The layout reads the stored width instead of measuring, so it has to be
    /// what measuring would have found. The fixture puts the widest line in the
    /// middle and splits lines across spans, since taking the first, the last,
    /// or one span per line all give a plausible wrong answer.
    #[test]
    fn a_popup_stores_the_width_measuring_its_lines_would_find() {
        use crate::{
            editor_state::EditorId,
            lsp::hover::{self, HoverPopup},
        };

        let span = |text: &str| (text.to_string(), Style::default());
        let lines = vec![
            vec![span("short")],
            vec![span("four"), span("teen chars")],
            vec![span("middling")],
        ];

        let popup = HoverPopup::new(lines.clone(), 0, EditorId::default());
        assert_eq!(popup.max_line_width, 14);
        assert_eq!(
            popup.max_line_width,
            lines
                .iter()
                .map(|line| hover::line_width(line))
                .max()
                .unwrap_or(0),
        );

        assert_eq!(
            HoverPopup::new(Vec::new(), 0, EditorId::default()).max_line_width,
            0,
            "an empty body measures zero rather than panicking"
        );
    }

    /// The widest line in chars is not the widest in cells, where a wide glyph
    /// takes two and a mark none.
    #[test]
    fn a_popup_measures_its_lines_in_chars_and_in_cells() {
        use crate::{editor_state::EditorId, lsp::hover::HoverPopup};

        let span = |text: &str| (text.to_string(), Style::default());
        let lines = vec![
            vec![span("e\u{301}e\u{301}"), span("e\u{301}")],
            vec![span("\u{65e5}"), span("\u{672c}")],
        ];

        let popup = HoverPopup::new(lines, 0, EditorId::default());
        assert_eq!((popup.max_line_width, popup.max_line_cells), (6, 4));
    }
}
