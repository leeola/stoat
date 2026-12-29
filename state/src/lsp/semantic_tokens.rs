//! The colors a server puts on a buffer, layered over the tree-sitter ones.
//!
//! Tree-sitter colors from the grammar alone, so it cannot tell a local from a
//! static or a trait from a struct. A server resolves the names properly and
//! reports what each one is, and those spans recolor on top of the baseline
//! rather than replacing it. The same reply feeds the symbol-kind index the
//! cursor-aware features read.
//!
//! Replies arrive as a delta against the last one where the server supports it,
//! which is why the raw stream is retained beside the resolved spans. A delta
//! that does not fit the retained stream costs a full pull rather than a
//! silently shifted highlight.
//!
//! No key reaches this. A trigger fires after each event and in each frame, when
//! a server comes up, and when it says that its tokens are out of date. A pump
//! collects the reply. Both are background work the user never asks for.

use crate::{
    app,
    app::Stoat,
    buffer::{BufferId, TextBufferSnapshot},
    buffer_registry::{LspSymbolKindIndex, RetainedLspTokens},
    display_map::{
        HighlightStyleId, SemanticTokenHighlight, highlights::BufferSemanticTokens, syntax_theme,
    },
    host::{LanguageServerFeature, LspHost, OffsetEncoding},
    lsp::{self, LspSymbolKind, hosts, retry, util},
};
use lsp_types::{
    Position, SemanticToken, SemanticTokenType, SemanticTokensDeltaParams, SemanticTokensEdit,
    SemanticTokensFullDeltaResult, SemanticTokensFullOptions, SemanticTokensParams,
    SemanticTokensResult, SemanticTokensServerCapabilities, TextDocumentIdentifier,
};
use std::{path::Path, sync::Arc, time::Duration};
use stoat_scheduler::Executor;
use stoat_text::{Bias, Rope};

/// Debounce before requesting semantic tokens, so a burst of edits collapses into
/// a single request once typing settles.
const SEMANTIC_TOKENS_DEBOUNCE: Duration = Duration::from_millis(500);

/// A decoded LSP semantic token. It pairs an absolute buffer span with the
/// tree-sitter highlight scope stem its type maps to and, separately, the
/// coarser [`LspSymbolKind`] the type names.
///
/// The scope and kind are independent. A token may carry a scope but no kind (a
/// keyword), a kind but no scope (a namespace, which has no highlight
/// equivalent), or both. A token with neither is dropped during decode.
#[derive(Debug, PartialEq)]
struct DecodedToken {
    line: u32,
    start: u32,
    length: u32,
    scope: Option<&'static str>,
    kind: Option<LspSymbolKind>,
}

/// A completed semantic-tokens request's payload.
///
/// It carries the buffer, the buffer version the request was built against, the
/// server's own token stream with the result id naming it, the highlight
/// channel its spans built, and the symbol-kind index.
///
/// The channel holds anchored spans rather than offsets, because decoding,
/// anchoring and building it are one stretch of work that runs off the run loop
/// together. The version says which text those anchors were minted against,
/// which is what the pump checks before installing them. Every editor viewing
/// the buffer installs that one channel, where building it per editor resolves
/// every token end again.
///
/// The stream is carried alongside it because the next pull patches it rather
/// than re-asking for it, and the result id is what names it to the server.
pub struct SemanticTokensOutcome {
    pub buffer: BufferId,
    pub version: u64,
    pub result_id: Option<String>,
    pub data: Arc<[SemanticToken]>,
    pub channel: BufferSemanticTokens,
    pub kinds: LspSymbolKindIndex,
}

/// A semantic-tokens reply as the server sent it, before anything is applied.
///
/// A delta names a slice of the stream the last reply left, and applying it is
/// a copy of that stream. That belongs where the decode runs, off the run loop,
/// which is why the edits travel unapplied.
enum TokenReply {
    Full {
        result_id: Option<String>,
        data: Vec<SemanticToken>,
    },
    Delta {
        result_id: Option<String>,
        edits: Vec<SemanticTokensEdit>,
    },
}

/// Request semantic tokens for the focused editor from the first server that
/// offers them for a whole document, when the `(buffer, version)` key changed.
///
/// A newly-focused buffer and each edit re-request behind a 500ms debounce. The
/// stale anchored tokens keep painting until the fresh response replaces them,
/// so an edit never flashes the buffer plain. Tokens layer over the tree-sitter
/// baseline and never replace it, only recoloring on top.
/// [`pump_lsp_semantic_tokens`] applies the response.
pub fn semantic_tokens_trigger(stoat: &mut Stoat) {
    let Some((_, buffer_id)) = stoat.focused_editor_ids() else {
        return;
    };
    let Some(version) = app::focused_editor_mut(stoat).map(lsp::buffer_version) else {
        return;
    };
    if stoat.last_semantic_tokens_key == Some((buffer_id, version)) {
        return;
    }

    let Some((_, host)) =
        hosts::feature_hosts(stoat, buffer_id, LanguageServerFeature::SemanticTokens)
            .into_iter()
            .next()
    else {
        return;
    };
    let capabilities = host.capabilities();
    let Some(legend) = semantic_tokens_legend(&capabilities) else {
        return;
    };
    let legend = legend.to_vec();
    let encoding = host.offset_encoding();

    let Some((buffer_id, version, snapshot, params)) = build_semantic_tokens_request(stoat) else {
        return;
    };

    let key = (buffer_id, version);
    stoat.last_semantic_tokens_key = Some(key);

    // When the buffer is unchanged since tokens were last computed, reinstall
    // the retained set instead of re-requesting behind the debounce. A set that
    // is out of date paints only until the reply to the request.
    if let Some(retained) = stoat.active_workspace().buffers.lsp_tokens_for(buffer_id)
        && retained.version == version
    {
        if let Some(editor) = app::focused_editor_mut(stoat) {
            editor
                .display_map
                .set_lsp_token_channel(buffer_id, retained.channel);
        }
        if !retained.out_of_date {
            return;
        }
    }

    // A delta is only worth asking for against a result the server named, and
    // only if it advertises answering them at all. Everything else pulls the
    // whole set, which is also the recovery path when a delta cannot be applied.
    let previous = advertises_token_delta(&capabilities)
        .then(|| {
            stoat
                .active_workspace()
                .buffers
                .lsp_token_source_for(buffer_id)
        })
        .flatten()
        .and_then(|(result_id, data)| result_id.map(|result_id| (result_id, data)));

    let decode = Decode {
        legend,
        snapshot,
        styles: stoat.syntax_styles.clone(),
        encoding,
    };
    let executor = stoat.executor.clone();
    let task = stoat.spawn_woken({
        let executor = executor.clone();
        async move {
            executor.timer(SEMANTIC_TOKENS_DEBOUNCE).await;
            let (previous_result_id, previous_data) = match previous {
                Some((result_id, data)) => (Some(result_id), Some(data)),
                None => (None, None),
            };
            let reply = match previous_result_id {
                Some(result_id) => {
                    pull_token_delta(&executor, host.as_ref(), &params, result_id).await?
                },
                None => pull_tokens_full(&executor, host.as_ref(), &params).await?,
            };

            // A whole file's tokens, patched, decoded and then anchored, is one
            // non-yielding stretch of CPU, and the scheduler pumps a spawned
            // future on the run-loop thread. It goes to the blocking pool
            // instead, as the parse job next door does.
            //
            // Anchoring here rather than in the pump is safe because an anchor
            // minted against version V keeps naming its text whatever the
            // buffer reads as later. The pump still drops a reply whose version
            // has moved, which is what decides that the offsets meant anything.
            let built = executor
                .spawn_blocking({
                    let decode = decode.clone();
                    move || decode.build(reply, previous_data.as_deref())
                })
                .await;

            let built = match built {
                Some(built) => built,
                // The delta named a slice the retained stream does not have, so
                // the whole set comes back and decodes the same way. A misfit
                // patch shifts every token after it without failing, which is
                // why it is refused rather than guessed at.
                None => {
                    tracing::warn!(
                        target: "stoat::lsp",
                        "semantic tokens delta did not fit the retained stream, pulling in full",
                    );
                    let reply = pull_tokens_full(&executor, host.as_ref(), &params).await?;
                    executor
                        .spawn_blocking(move || decode.build(reply, None))
                        .await?
                },
            };

            Some(SemanticTokensOutcome {
                buffer: buffer_id,
                version,
                result_id: built.result_id,
                data: built.data,
                channel: built.channel,
                kinds: built.kinds,
            })
        }
    });
    stoat.pending_semantic_tokens.arm(task);
}

/// Request the tokens of `documents` again, whose server has better ones for
/// the same text.
///
/// The focused editor asks behind the debounce of [`semantic_tokens_trigger`],
/// and every other buffer once it takes the focus. The tokens they hold keep
/// painting until then.
pub(crate) fn refresh_semantic_tokens(stoat: &mut Stoat, documents: &[BufferId]) {
    let buffers = &mut stoat.workspaces[stoat.lsp_workspace].buffers;
    for &id in documents {
        buffers.expire_lsp_tokens(id);
    }

    if stoat
        .last_semantic_tokens_key
        .is_some_and(|(id, _)| documents.contains(&id))
    {
        stoat.last_semantic_tokens_key = None;
    }
    semantic_tokens_trigger(stoat);
}

/// What one reply needs to become anchored spans, a highlight channel, and a
/// symbol-kind index.
///
/// Held together because the delta recovery runs the same work twice. The
/// first attempt patches the retained stream, and the second decodes the whole
/// set the server sends in its place. Cloning this for the second attempt costs
/// a refcount each for the snapshot and the theme, and a copy of the legend,
/// which is one short list per language.
#[derive(Clone)]
struct Decode {
    legend: Vec<SemanticTokenType>,
    snapshot: TextBufferSnapshot,
    styles: syntax_theme::SyntaxStyles,
    encoding: OffsetEncoding,
}

/// One reply, decoded and anchored, as everything the pump installs.
struct BuiltTokens {
    result_id: Option<String>,
    data: Arc<[SemanticToken]>,
    channel: BufferSemanticTokens,
    kinds: LspSymbolKindIndex,
}

impl Decode {
    /// Patch, decode and anchor `reply`, building the highlight channel over
    /// the token ends the anchoring pass reads.
    ///
    /// `previous` is the retained stream a delta patches. [`None`] where the
    /// reply carries the whole set. Answers [`None`] where a delta names a
    /// slice `previous` does not have, which leaves the caller to pull the
    /// whole set instead.
    fn build(&self, reply: TokenReply, previous: Option<&[SemanticToken]>) -> Option<BuiltTokens> {
        let (result_id, data) = match reply {
            TokenReply::Full { result_id, data } => (result_id, data),
            TokenReply::Delta { result_id, edits } => {
                (result_id, apply_token_delta(previous?, &edits)?)
            },
        };

        let items = convert_semantic_tokens(
            &data,
            &self.legend,
            &self.snapshot.visible_text,
            self.encoding,
        );
        let (tokens, ends, kinds) = anchor_tokens(&items, &self.snapshot, &self.styles);
        let channel = BufferSemanticTokens::with_resolved_ends(
            tokens.clone(),
            self.styles.interner.clone(),
            &ends,
        );

        Some(BuiltTokens {
            result_id,
            data: data.into(),
            channel,
            kinds,
        })
    }
}

/// The whole token stream and the result id the server named it by.
async fn pull_tokens_full(
    executor: &Executor,
    host: &dyn LspHost,
    params: &SemanticTokensParams,
) -> Option<TokenReply> {
    let ask = || host.semantic_tokens_full(params.clone());
    match retry::until_settled(executor, ask).await {
        Ok(Some(SemanticTokensResult::Tokens(tokens))) => Some(TokenReply::Full {
            result_id: tokens.result_id,
            data: tokens.data,
        }),
        // A partial result streams its tokens over separate progress
        // notifications, which this path does not collect.
        Ok(Some(SemanticTokensResult::Partial(_))) | Ok(None) => None,
        Err(err) => {
            tracing::warn!(target: "stoat::lsp", ?err, "semantic_tokens_full request failed");
            None
        },
    }
}

/// The edits since `previous_result_id`, or the whole stream when the server
/// answers with that instead.
///
/// Falls back to a full pull where the server declines the question, which is a
/// partial delta it streams elsewhere or no reply at all. A delta that does not
/// fit the retained stream is caught where it is applied.
async fn pull_token_delta(
    executor: &Executor,
    host: &dyn LspHost,
    params: &SemanticTokensParams,
    previous_result_id: String,
) -> Option<TokenReply> {
    let delta_params = SemanticTokensDeltaParams {
        work_done_progress_params: params.work_done_progress_params.clone(),
        partial_result_params: params.partial_result_params.clone(),
        text_document: params.text_document.clone(),
        previous_result_id,
    };
    let reply = match host.semantic_tokens_full_delta(delta_params).await {
        Ok(reply) => reply,
        Err(err) => {
            tracing::warn!(target: "stoat::lsp", ?err, "semantic_tokens delta request failed");
            None
        },
    };

    match reply {
        Some(SemanticTokensFullDeltaResult::Tokens(tokens)) => Some(TokenReply::Full {
            result_id: tokens.result_id,
            data: tokens.data,
        }),
        Some(SemanticTokensFullDeltaResult::TokensDelta(delta)) => Some(TokenReply::Delta {
            result_id: delta.result_id,
            edits: delta.edits,
        }),
        // A partial delta streams its edits elsewhere, and no reply at all means
        // the server declined. Neither leaves anything to patch with.
        Some(SemanticTokensFullDeltaResult::PartialTokensDelta { .. }) | None => {
            pull_tokens_full(executor, host, params).await
        },
    }
}

fn build_semantic_tokens_request(
    stoat: &mut Stoat,
) -> Option<(BufferId, u64, TextBufferSnapshot, SemanticTokensParams)> {
    let buffer_id = app::focused_editor_mut(stoat)?.buffer_id;

    // The registry's own snapshot rather than the focused editor's, because it
    // is the tree the reply is anchored against, and its rope is the text the
    // server measured. Taking both from one snapshot is what keeps the offsets
    // and the anchors describing the same buffer.
    let snapshot = stoat
        .active_workspace()
        .buffers
        .get(buffer_id)?
        .read()
        .expect("buffer poisoned")
        .snapshot
        .clone();
    let version = snapshot.version;

    let path = stoat
        .active_workspace()
        .buffers
        .path_for(buffer_id)
        .map(Path::to_path_buf)?;
    let uri = util::path_to_uri(&path)?;
    let params = SemanticTokensParams {
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
        text_document: TextDocumentIdentifier { uri },
    };
    Some((buffer_id, version, snapshot, params))
}

/// The token-type legend from the server's semantic-tokens capability.
fn semantic_tokens_legend(caps: &lsp_types::ServerCapabilities) -> Option<&[SemanticTokenType]> {
    Some(&semantic_tokens_options(caps)?.legend.token_types)
}

fn semantic_tokens_options(
    caps: &lsp_types::ServerCapabilities,
) -> Option<&lsp_types::SemanticTokensOptions> {
    match caps.semantic_tokens_provider.as_ref()? {
        SemanticTokensServerCapabilities::SemanticTokensOptions(o) => Some(o),
        SemanticTokensServerCapabilities::SemanticTokensRegistrationOptions(o) => {
            Some(&o.semantic_tokens_options)
        },
    }
}

/// Whether the server will answer `semanticTokens/full/delta`, which it says by
/// advertising full support in its delta-bearing form.
fn advertises_token_delta(caps: &lsp_types::ServerCapabilities) -> bool {
    matches!(
        semantic_tokens_options(caps).and_then(|o| o.full.as_ref()),
        Some(SemanticTokensFullOptions::Delta { delta: Some(true) })
    )
}

/// Apply a delta's edits to the token stream it was measured against.
///
/// `None` when an edit does not fit `previous`, which leaves the caller to pull
/// the whole set instead. A misapplied edit shifts every token after it without
/// failing, so a delta that does not line up is refused rather than guessed at.
///
/// The edits index the flat array of five-u32 tokens the protocol sends, not the
/// tokens themselves, so both bounds are in units of five. They are applied back
/// to front so each one still names a position the ones before it have not
/// moved.
fn apply_token_delta(
    previous: &[SemanticToken],
    edits: &[SemanticTokensEdit],
) -> Option<Vec<SemanticToken>> {
    let mut ordered: Vec<&SemanticTokensEdit> = edits.iter().collect();
    ordered.sort_by_key(|edit| std::cmp::Reverse(edit.start));

    let mut data = previous.to_vec();
    for edit in ordered {
        let start = usize::try_from(edit.start).ok()? / 5;
        let removed = usize::try_from(edit.delete_count).ok()? / 5;
        let end = start.checked_add(removed)?;
        if end > data.len() {
            return None;
        }
        let inserted = edit.data.clone().unwrap_or_default();
        data.splice(start..end, inserted);
    }
    Some(data)
}

/// Decode a server's token stream into `(byte range, scope stem)` spans using
/// the request-time rope.
fn convert_semantic_tokens(
    data: &[SemanticToken],
    legend: &[SemanticTokenType],
    rope: &Rope,
    encoding: OffsetEncoding,
) -> Vec<(
    std::ops::Range<usize>,
    Option<&'static str>,
    Option<LspSymbolKind>,
)> {
    let decoded = decode_semantic_tokens(data, legend);
    let positions: Vec<Position> = decoded
        .iter()
        .flat_map(|t| {
            [
                Position::new(t.line, t.start),
                Position::new(t.line, t.start + t.length),
            ]
        })
        .collect();
    let offsets = util::lsp_positions_to_byte_offsets_batch(rope, &positions, encoding);
    decoded
        .iter()
        .enumerate()
        .map(|(i, t)| (offsets[2 * i]..offsets[2 * i + 1], t.scope, t.kind))
        .collect()
}

/// Map an LSP `SemanticTokenType` name onto a stoat tree-sitter scope stem. Types
/// with no stoat equivalent return `None` and are skipped.
///
/// A comment token maps to no scope. The grammar already colors every comment,
/// and a server's comment token spans the whole doc comment line. A scope for it
/// puts its color over the markdown that the grammar injects into doc comments.
fn lsp_token_scope(token_type: &str) -> Option<&'static str> {
    Some(match token_type {
        "function" | "method" => "function",
        "macro" | "procMacro" => "function.special",
        "type" | "class" | "enum" | "interface" | "struct" | "typeParameter" => "type",
        "const" | "static" => "constant",
        "variable" => "variable",
        "parameter" => "variable.parameter",
        "property" | "enumMember" => "property",
        "keyword" | "modifier" => "keyword",
        "string" => "string",
        "number" => "number",
        "operator" => "operator",
        _ => return None,
    })
}

/// Map an LSP `SemanticTokenType` name onto the coarse [`LspSymbolKind`] it
/// names, so the distinction highlight decoding collapses (trait vs struct vs
/// enum, all "type") survives for cursor-aware features. Types that name no
/// symbol -- keywords, punctuation, literals -- return `None`.
fn lsp_symbol_kind(token_type: &str) -> Option<LspSymbolKind> {
    Some(match token_type {
        "interface" => LspSymbolKind::Trait,
        "type" | "class" | "struct" | "enum" | "union" | "typeAlias" | "builtinType"
        | "typeParameter" | "selfTypeKeyword" => LspSymbolKind::Type,
        "function" | "method" => LspSymbolKind::Function,
        "variable" | "parameter" | "property" | "enumMember" | "constParameter" | "selfKeyword"
        | "const" | "static" => LspSymbolKind::Value,
        "namespace"
        | "macro"
        | "procMacro"
        | "decorator"
        | "event"
        | "derive"
        | "attribute"
        | "label"
        | "lifetime"
        | "unresolvedReference" => LspSymbolKind::Symbol,
        _ => return None,
    })
}

/// Decode the LSP relative token stream into absolute-positioned spans.
///
/// Each token's line and start accumulate from the previous per the LSP encoding.
/// `delta_start` is relative within a line and absolute after a line break. Tokens
/// whose type index falls outside the legend, or whose type maps to neither a
/// highlight scope nor a symbol kind, are skipped.
fn decode_semantic_tokens(
    data: &[SemanticToken],
    legend: &[SemanticTokenType],
) -> Vec<DecodedToken> {
    let mut out = Vec::new();
    let mut line = 0u32;
    let mut col = 0u32;
    for token in data {
        line += token.delta_line;
        if token.delta_line == 0 {
            col += token.delta_start;
        } else {
            col = token.delta_start;
        }
        let Some(ty) = legend.get(token.token_type as usize) else {
            continue;
        };
        let scope = lsp_token_scope(ty.as_str());
        let kind = lsp_symbol_kind(ty.as_str());
        if scope.is_none() && kind.is_none() {
            continue;
        }
        out.push(DecodedToken {
            line,
            start: col,
            length: token.length,
            scope,
            kind,
        });
    }
    out
}

/// Poll any in-flight semantic-tokens request and paint the results onto the
/// focused editor's LSP highlight channel. Returns true when state changed.
pub fn pump_lsp_semantic_tokens(stoat: &mut Stoat) -> bool {
    let Some(outcome) = stoat.pending_semantic_tokens.poll(&stoat.redraw_notify) else {
        return false;
    };
    if let Some(outcome) = outcome {
        // Retained before the install below, which drops the reply when the
        // buffer has moved on. The stream is still what the server holds
        // whatever this buffer now reads as, so the next delta can name it.
        stoat.active_workspace_mut().buffers.store_lsp_token_source(
            outcome.buffer,
            outcome.result_id,
            outcome.data,
        );

        // The reply brings the style table of its request. A server that still
        // loads the project can answer after the theme has changed.
        let channel = outcome
            .channel
            .with_interner(stoat.syntax_styles.interner.clone());
        apply_semantic_tokens(
            stoat,
            outcome.buffer,
            outcome.version,
            channel,
            outcome.kinds,
        );
    }
    true
}

/// Split `items` into the highlight channel's spans and the symbol-kind
/// index's, both anchored against `snapshot`.
///
/// The two are independent. A token carries a scope, a kind, both, or (dropped
/// in decode) neither.
///
/// Style ids come from the shared theme table rather than a per-response
/// interner, so a stored token means the same scope after a theme switch and is
/// recolored by swapping the table instead of re-requesting it.
///
/// Built in the shapes `anchors_at_batch` and the zips want, in one walk.
/// Holding the spans first costs a cloned range per token only to copy its
/// endpoints back out, and both payloads here are `Copy`. Each vector is
/// reserved against the token count, which bounds it above and is the only
/// allocation it takes.
pub fn anchor_tokens(
    items: &[(
        std::ops::Range<usize>,
        Option<&'static str>,
        Option<LspSymbolKind>,
    )],
    snapshot: &TextBufferSnapshot,
    styles: &syntax_theme::SyntaxStyles,
) -> (
    Arc<[SemanticTokenHighlight]>,
    Vec<usize>,
    LspSymbolKindIndex,
) {
    let mut token_starts: Vec<usize> = Vec::with_capacity(items.len());
    let mut token_ends: Vec<usize> = Vec::with_capacity(items.len());
    let mut token_styles: Vec<HighlightStyleId> = Vec::with_capacity(items.len());
    let mut kind_starts: Vec<usize> = Vec::with_capacity(items.len());
    let mut kind_ends: Vec<usize> = Vec::with_capacity(items.len());
    let mut kinds_seen: Vec<LspSymbolKind> = Vec::with_capacity(items.len());

    for (range, scope, kind) in items {
        if let Some(style) = (*scope)
            .and_then(syntax_theme::highlight_id_for_key)
            .and_then(|id| styles.id_for_highlight(id))
        {
            token_starts.push(range.start);
            token_ends.push(range.end);
            token_styles.push(style);
        }

        if let Some(kind) = *kind {
            kind_starts.push(range.start);
            kind_ends.push(range.end);
            kinds_seen.push(kind);
        }
    }

    let tokens: Arc<[SemanticTokenHighlight]> = token_styles
        .into_iter()
        .zip(snapshot.anchors_at_batch(&token_starts, Bias::Right))
        .zip(snapshot.anchors_at_batch(&token_ends, Bias::Left))
        .map(|((style, start), end)| SemanticTokenHighlight {
            range: start..end,
            style,
        })
        .collect();

    let kinds: LspSymbolKindIndex = kinds_seen
        .into_iter()
        .zip(snapshot.anchors_at_batch(&kind_starts, Bias::Right))
        .zip(snapshot.anchors_at_batch(&kind_ends, Bias::Left))
        .map(|((kind, start), end)| (start..end, kind))
        .collect();

    // The ends the highlight channel indexes by, which anchoring just read off
    // this text. Resolving them again against the same version answers the
    // same offsets.
    (tokens, token_ends, kinds)
}

/// Install an anchored semantic-token reply on `buffer_id`, provided the buffer
/// still reads as it did when the request went out.
///
/// `version` is the buffer version the server measured the tokens against, and
/// the anchors were minted against that same text. They keep naming it however
/// the buffer moves, but the offsets they came from named the old text, so a
/// reply whose version has moved describes spans the user has since edited. It
/// is dropped rather than adjusted. The trigger is keyed on the buffer version,
/// so the edit that invalidated this reply has already asked for another.
pub fn apply_semantic_tokens(
    stoat: &mut Stoat,
    buffer_id: BufferId,
    version: u64,
    channel: BufferSemanticTokens,
    kinds: LspSymbolKindIndex,
) {
    let live = stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .map(|shared| shared.read().expect("buffer poisoned").snapshot.version);
    if live != Some(version) {
        return;
    }

    let ws = stoat.active_workspace_mut();
    ws.buffers.store_lsp_tokens(
        buffer_id,
        RetainedLspTokens {
            version,
            channel: channel.clone(),
            out_of_date: false,
        },
    );
    ws.buffers.store_lsp_symbol_kinds(buffer_id, kinds);
    for editor in ws.editors.values_mut() {
        if editor.buffer_id == buffer_id {
            editor
                .display_map
                .set_lsp_token_channel(buffer_id, channel.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixture::lsp_semantic_tokens::{edit, tok};

    #[test]
    fn decode_semantic_tokens_accumulates_deltas() {
        use lsp_types::{SemanticToken, SemanticTokenType};
        let legend = vec![
            SemanticTokenType::new("keyword"),
            SemanticTokenType::new("function"),
            SemanticTokenType::new("boolean"),
            SemanticTokenType::new("namespace"),
        ];
        let tok = |delta_line, delta_start, length, token_type| SemanticToken {
            delta_line,
            delta_start,
            length,
            token_type,
            token_modifiers_bitset: 0,
        };
        let data = vec![
            tok(0, 0, 3, 0),
            tok(0, 4, 2, 1),
            tok(1, 2, 5, 0),
            tok(0, 6, 1, 2),
            tok(0, 8, 4, 3),
        ];
        let decoded = decode_semantic_tokens(&data, &legend);
        let want = |line, start, length, scope, kind| DecodedToken {
            line,
            start,
            length,
            scope,
            kind,
        };
        // The boolean token maps to neither a scope nor a kind and is dropped.
        // The namespace token has no highlight scope but keeps its Symbol kind.
        assert_eq!(
            decoded,
            vec![
                want(0, 0, 3, Some("keyword"), None),
                want(0, 4, 2, Some("function"), Some(LspSymbolKind::Function)),
                want(1, 2, 5, Some("keyword"), None),
                want(1, 16, 4, None, Some(LspSymbolKind::Symbol)),
            ]
        );
    }

    #[test]
    fn lsp_token_scope_maps_standard_types() {
        assert_eq!(lsp_token_scope("function"), Some("function"));
        assert_eq!(lsp_token_scope("method"), Some("function"));
        assert_eq!(lsp_token_scope("parameter"), Some("variable.parameter"));
        assert_eq!(lsp_token_scope("struct"), Some("type"));
        assert_eq!(lsp_token_scope("const"), Some("constant"));
        assert_eq!(lsp_token_scope("static"), Some("constant"));
        assert_eq!(lsp_token_scope("procMacro"), Some("function.special"));
        assert_eq!(lsp_token_scope("regexp"), None);
        assert_eq!(lsp_token_scope("comment"), None);
    }

    #[test]
    fn lsp_symbol_kind_classifies_token_types() {
        use lsp_symbol_kind;
        assert_eq!(lsp_symbol_kind("interface"), Some(LspSymbolKind::Trait));
        assert_eq!(lsp_symbol_kind("struct"), Some(LspSymbolKind::Type));
        assert_eq!(lsp_symbol_kind("enum"), Some(LspSymbolKind::Type));
        assert_eq!(lsp_symbol_kind("method"), Some(LspSymbolKind::Function));
        assert_eq!(lsp_symbol_kind("parameter"), Some(LspSymbolKind::Value));
        assert_eq!(lsp_symbol_kind("const"), Some(LspSymbolKind::Value));
        assert_eq!(lsp_symbol_kind("static"), Some(LspSymbolKind::Value));
        assert_eq!(lsp_symbol_kind("namespace"), Some(LspSymbolKind::Symbol));
        assert_eq!(lsp_symbol_kind("procMacro"), Some(LspSymbolKind::Symbol));
        assert_eq!(lsp_symbol_kind("keyword"), None);
        assert_eq!(lsp_symbol_kind("string"), None);
    }

    /// The protocol numbers an edit over the flat array of five-u32 tokens it
    /// sends, not over the tokens, so every bound is five times the token index.
    /// Reading them as token indices would shift every token after the edit
    /// without failing anywhere.
    #[test]
    fn a_token_delta_replaces_the_span_its_edit_names() {
        let previous = vec![tok(1), tok(2), tok(3), tok(4)];

        assert_eq!(
            apply_token_delta(&previous, &[edit(5, 10, Some(vec![9]))]),
            Some(vec![tok(1), tok(9), tok(4)]),
            "tokens one and two go, replaced by the one the edit carries",
        );
    }

    /// A delete carries no data at all rather than an empty list, and an insert
    /// deletes nothing. Both are ordinary shapes a server sends.
    #[test]
    fn a_token_delta_handles_a_bare_delete_and_a_bare_insert() {
        let previous = vec![tok(1), tok(2), tok(3)];

        assert_eq!(
            apply_token_delta(&previous, &[edit(5, 5, None)]),
            Some(vec![tok(1), tok(3)]),
            "a delete with no data drops its span",
        );
        assert_eq!(
            apply_token_delta(&previous, &[edit(10, 0, Some(vec![8, 9]))]),
            Some(vec![tok(1), tok(2), tok(8), tok(9), tok(3)]),
            "an insert-only edit adds without removing",
        );
    }

    /// Edits name positions in the stream as it was before any of them applied,
    /// so applying them front to back would move the ones still to come.
    #[test]
    fn a_token_delta_applies_several_edits_back_to_front() {
        let previous = vec![tok(1), tok(2), tok(3), tok(4)];

        assert_eq!(
            apply_token_delta(
                &previous,
                &[edit(0, 5, Some(vec![7])), edit(15, 5, Some(vec![8]))],
            ),
            Some(vec![tok(7), tok(2), tok(3), tok(8)]),
        );
    }

    /// A delta measured against a stream this one is not costs a full pull
    /// rather than a splice past the end, which would silently drop tokens.
    #[test]
    fn a_token_delta_reaching_past_the_stream_is_refused() {
        assert_eq!(apply_token_delta(&[tok(1)], &[edit(5, 10, None)]), None,);
    }

    /// Every scope stem the LSP mapping can emit is a key the shared theme
    /// table knows.
    ///
    /// The two lists live in different files, so one drifting from the other
    /// would silently drop those tokens from highlighting rather than fail to
    /// build.
    #[test]
    fn every_lsp_token_scope_resolves_to_a_theme_key() {
        use crate::display_map::syntax_theme;

        let token_types = [
            "function",
            "method",
            "macro",
            "procMacro",
            "const",
            "static",
            "type",
            "class",
            "enum",
            "interface",
            "struct",
            "typeParameter",
            "variable",
            "parameter",
            "property",
            "enumMember",
            "keyword",
            "modifier",
            "string",
            "number",
            "operator",
        ];
        for token_type in token_types {
            let scope = lsp_token_scope(token_type)
                .unwrap_or_else(|| panic!("{token_type} must map to a scope"));
            assert!(
                syntax_theme::highlight_id_for_key(scope).is_some(),
                "{token_type} maps to {scope}, which is not a theme key"
            );
        }
        assert_eq!(lsp_token_scope("noSuchTokenType"), None);
    }
}
