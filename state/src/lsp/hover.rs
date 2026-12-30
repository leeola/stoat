//! What a server says about the symbol under the cursor.
//!
//! Hover is the one LSP feature here that a key reaches directly, but what it
//! does with the answer is the same as its keyless siblings. The request goes
//! out on a task, a pump collects it, and the result becomes a popup the
//! renderer owns.
//!
//! Every server that routes hover for the buffer is asked, and their answers
//! are merged under per-server headers. A lone responder renders with no header
//! at all, so the common case reads as one server's answer.

use crate::{
    app,
    app::{Stoat, UpdateEffect},
    cell_text,
    editor_state::EditorId,
    host::LanguageServerFeature,
    keymap_state::StoatKeymapState,
    lsp::{hosts, session, sync, util},
    markdown,
};
use lsp_types::{
    HoverContents, HoverParams, MarkedString, MarkupKind, TextDocumentIdentifier,
    TextDocumentPositionParams,
};
use ratatui::{layout::Rect, style::Style};
use std::path::Path;

/// Hover response carried from the spawned task to [`pump_lsp_hover`].
///
/// `text` is the flattened markdown, awaiting parsing on the main-loop side
/// where the theme lives. `plain` marks PlainText content that must render
/// verbatim rather than as markdown. `anchor_offset` is the cursor byte offset
/// captured when the request fired so the popup anchors at the symbol even if
/// the cursor moves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoverResponse {
    pub text: String,
    pub plain: bool,
    pub anchor_offset: usize,
    /// The editor focused when the request fired. A response is dropped if
    /// focus has since moved, so a popup never anchors against a pane that did
    /// not request it.
    pub editor_id: EditorId,
}

/// The outcome of a spawned hover request, carried to [`pump_lsp_hover`].
///
/// Distinguishing an empty answer from a failed request lets the status bar
/// report honest state. A server still indexing says so and a broken request
/// says it failed, rather than collapsing both to a flat "no hover info".
pub enum HoverOutcome {
    /// The server returned hover content to render.
    Content(HoverResponse),
    /// The server answered with no hover for the cursor position.
    Empty,
    /// The request errored.
    Failed,
}

/// A live text selection over the hover popup body.
///
/// Endpoints are `(content line, char column)` into [`HoverPopup::lines`], so
/// tuple ordering sorts them into a range. `dragging` is true between the mouse
/// down and its release, so a drag past the popup rect keeps extending the head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoverSelection {
    pub anchor: (usize, usize),
    pub head: (usize, usize),
    pub dragging: bool,
}

/// The border a hover popup draws.
///
/// A hover is transient chrome and wants the modal border every other floating
/// box has. A walkthrough's narration card is the subject of the screen while
/// it is up, so it draws itself on with the same pen as the marks around it.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum HoverFrame {
    Modal,
    /// A hand-drawn box, which needs a terminal that draws one.
    Sketch {
        /// The mark's identity across frames, so a re-declared card does not
        /// restart its own stroke.
        id: u32,
        stroke: [u8; 3],
        fill: [u8; 3],
    },
}

/// Hover popup state ready to paint. Mirrors [`HoverResponse`] but
/// lives on [`Stoat::pending_hover`] (separate from the in-flight
/// task slot) so the renderer can borrow it without polling.
// `Eq` is absent because [`Self::anchor`] carries a fractional row offset and
// `f32` is only `PartialEq`.
#[derive(Debug, Clone, PartialEq)]
pub struct HoverPopup {
    /// Rendered content, one line per entry, each a list of styled spans.
    pub lines: Vec<Vec<(String, Style)>>,
    /// The goto keys the popup's last row names, as `(key, word)` pairs such
    /// as `("gd", "definition")`.
    ///
    /// Only an LSP hover fills it. A walkthrough card leaves it empty and
    /// takes no footer row.
    pub footer: Vec<(String, &'static str)>,
    pub anchor_offset: usize,
    /// The editor that requested this hover. Set from the response's
    /// [`HoverResponse::editor_id`] once focus is confirmed unchanged.
    pub editor_id: EditorId,
    /// Half-page scroll offset applied by render's `render_hover`,
    /// advanced by Ctrl-d/Ctrl-u while the popup is open. Clamped to the content
    /// height at render, so an over-scroll past the bottom does not accumulate.
    pub scroll_half_pages: usize,
    /// Screen rect the popup last painted over, stamped by
    /// render's `render_hover`. The mouse handler hit-tests it so
    /// a wheel over the popup scrolls it rather than the pane beneath. Empty
    /// ([`Rect::default`]) until the first render.
    pub area: Rect,
    /// Rect the body last painted over, inside the border and above any footer
    /// row, stamped by render's `render_hover`. The
    /// selection hit-test maps a pointer through this. Empty until the first
    /// render.
    pub inner: Rect,
    /// The pane pool this popup rides and the document top row its layout was
    /// laid against, stamped by render's `render_hover`
    /// alongside the rects.
    ///
    /// `None` while the popup overflows the pane's pool region. A shifted draw
    /// of an overflowing popup leaves a stale copy over the neighbour or the
    /// status bar, which no composite repaints mid-glide, so that case keeps the
    /// unanchored behavior of holding still until the scroll settles.
    pub anchor: Option<(u32, f32)>,
    /// The live mouse selection over the body, if any.
    pub selection: Option<HoverSelection>,
    /// Content-version stamp for the hover pool, from the shared generation
    /// counter, set once at construction. A popup's body is immutable once
    /// built, so a new hover gets a new stamp and the per-frame version is O(1)
    /// instead of a walk of every line's text.
    pub generation: u64,
    /// Characters in the widest of [`Self::lines`], measured at construction on
    /// the same immutability the generation stamp relies on.
    ///
    /// The popup's box is sized from this every frame, twice, and measuring it
    /// there would walk every span of every line for a body that cannot have
    /// changed since the last frame asked.
    pub max_line_width: usize,
    /// Cells of the widest of [`Self::lines`], where a wide glyph takes two,
    /// measured with [`Self::max_line_width`].
    ///
    /// A body that draws as text runs steps by characters, and one that draws
    /// in cells takes these.
    pub max_line_cells: usize,
    /// Whether an incidental key press leaves this popup up.
    ///
    /// A hover is dismissed by the next thing the reader does, which is what
    /// makes it a hover. A narration card is the point of the screen while a
    /// tour plays, so it stays until the reader takes it down or the tour ends.
    ///
    /// The deliberate dismissals -- Esc, Ctrl-c, a click outside, a focus
    /// change -- go on working. A card that cannot be dismissed is worse than
    /// one that vanishes.
    pub pinned: bool,
    /// Where the popup goes, overriding the cursor-anchored placement.
    ///
    /// A hover belongs beside the cursor. A card belongs where the slide layout
    /// put it, which is a different question, so the layout takes this when set
    /// and clamps it the same way.
    pub placement: Option<Rect>,
    pub frame: HoverFrame,
}

impl HoverPopup {
    /// Build a popup around `lines`, measuring them and claiming a generation
    /// stamp before anything paints.
    ///
    /// The measurement is why this exists rather than a struct literal.
    /// [`Self::max_line_width`] and [`Self::max_line_cells`] have to agree with
    /// [`Self::lines`], and a caller free to set them all can silently disagree,
    /// which mis-sizes the box without failing anything. The fields a render
    /// stamps later start empty.
    pub fn new(
        lines: Vec<Vec<(String, Style)>>,
        anchor_offset: usize,
        editor_id: EditorId,
    ) -> Self {
        Self {
            max_line_width: lines.iter().map(|line| line_width(line)).max().unwrap_or(0),
            max_line_cells: lines.iter().map(|line| line_cells(line)).max().unwrap_or(0),
            lines,
            footer: Vec::new(),
            anchor_offset,
            editor_id,
            anchor: None,
            scroll_half_pages: 0,
            area: Rect::default(),
            inner: Rect::default(),
            selection: None,
            generation: crate::picker::next_generation(),
            pinned: false,
            placement: None,
            frame: HoverFrame::Modal,
        }
    }
}

/// Issue a `textDocument/hover` request for the symbol under the
/// focused editor's primary cursor. The async response is stored on
/// [`Stoat::pending_hover_request`] and applied by [`pump_lsp_hover`]
/// on the next render tick.
///
/// No-op when the focused pane is not an editor or the buffer has no
/// path. When the server does not advertise
/// [`LanguageServerFeature::Hover`], reports the language-server state
/// to the status bar instead. Replacing the prior pending task
/// drops it, cancelling its spawned future -- only one in-flight hover
/// is tracked at a time.
pub fn hover(stoat: &mut Stoat) -> UpdateEffect {
    let Some((editor_id, _)) = stoat.focused_editor_ids() else {
        return UpdateEffect::None;
    };

    let (anchor_offset, buffer_id, focused_rope) = {
        let Some(editor) = app::focused_editor_mut(stoat) else {
            return UpdateEffect::None;
        };
        let snapshot = editor.display_map.snapshot();
        let buf_snap = snapshot.buffer_snapshot();
        let sel = editor.selections.newest_anchor();
        let tail_off = buf_snap.resolve_anchor(&sel.tail());
        let head_off = buf_snap.resolve_anchor(&sel.head());
        let offset = stoat_text::cursor_offset(buf_snap.rope(), tail_off, head_off);
        (offset, editor.buffer_id, buf_snap.rope().clone())
    };

    let hosts = hosts::feature_hosts(stoat, buffer_id, LanguageServerFeature::Hover);
    if hosts.is_empty() {
        return session::report_lsp_unavailable(stoat, LanguageServerFeature::Hover, "hover");
    }

    let (source_path, source_rope, cursor_offset) = {
        let Some(path) = stoat
            .active_workspace()
            .buffers
            .path_for(buffer_id)
            .map(Path::to_path_buf)
        else {
            return UpdateEffect::None;
        };
        (path, focused_rope, anchor_offset)
    };
    let Some(source_uri) = util::path_to_uri(&source_path) else {
        return UpdateEffect::None;
    };
    tracing::info!(
        target: "stoat::lsp",
        path = %source_path.display(),
        offset = cursor_offset,
        "hover requested"
    );

    // The position was measured after edits whose change may still be sitting in
    // its debounce, and a server cannot place a position in text it has not been
    // sent.
    let pending_change = sync::flush_pending_did_change(stoat, buffer_id);
    let task = stoat.spawn_woken(async move {
        if let Some(pending_change) = pending_change {
            pending_change.await;
        }
        let requests = hosts.iter().map(|(name, host)| {
            let name = name.clone();
            let encoding = host.offset_encoding();
            let position = util::byte_offset_to_lsp_pos(&source_rope, cursor_offset, encoding);
            let params = HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier {
                        uri: source_uri.clone(),
                    },
                    position,
                },
                work_done_progress_params: Default::default(),
            };
            async move { (name, host.hover(params).await) }
        });
        let responses = futures::future::join_all(requests).await;

        let mut sections = Vec::new();
        let mut any_empty = false;
        for (name, result) in responses {
            match result {
                Ok(Some(hover)) => {
                    let (text, plain) = flatten_hover_contents(hover.contents);
                    sections.push((name, text, plain));
                },
                Ok(None) => any_empty = true,
                Err(err) => tracing::warn!(target: "stoat::lsp", ?err, "hover request failed"),
            }
        }

        if sections.is_empty() {
            if any_empty {
                HoverOutcome::Empty
            } else {
                HoverOutcome::Failed
            }
        } else {
            let (text, plain) = merge_hovers(sections);
            HoverOutcome::Content(HoverResponse {
                text,
                plain,
                anchor_offset,
                editor_id,
            })
        }
    });
    stoat.pending_hover_request.arm(task);
    UpdateEffect::None
}

/// Flatten an LSP [`HoverContents`] payload into a markdown string and a flag
/// marking whether it is PlainText.
///
/// A [`MarkedString::LanguageString`] becomes a fenced code block so the
/// language is highlighted, except a `markdown` language passes through as-is.
/// PlainText markup is returned verbatim with the flag set, so the caller
/// renders it without interpreting markdown syntax.
pub fn flatten_hover_contents(contents: HoverContents) -> (String, bool) {
    fn marked_to_markdown(m: MarkedString) -> String {
        match m {
            MarkedString::String(s) => s,
            MarkedString::LanguageString(ls) if ls.language == "markdown" => ls.value,
            MarkedString::LanguageString(ls) => {
                format!("```{}\n{}\n```", ls.language, ls.value)
            },
        }
    }

    match contents {
        HoverContents::Scalar(m) => (marked_to_markdown(m), false),
        HoverContents::Array(items) => (
            items
                .into_iter()
                .map(marked_to_markdown)
                .collect::<Vec<_>>()
                .join("\n"),
            false,
        ),
        HoverContents::Markup(markup) => (markup.value, markup.kind == MarkupKind::PlainText),
    }
}

/// Combine every responding server's hover markdown into one popup body.
///
/// A lone responder renders exactly as a single-server hover always has, its
/// own text with no header. Two or more responders each get a `**{server}**`
/// section header and are joined by a `---` rule so a reader can tell which
/// server said what.
///
/// The merged body is plain only when every section is plain text. One markdown
/// section makes the whole popup markdown.
///
/// `sections` is `(server_name, text, plain)` in server routing order, which the
/// output preserves.
pub(crate) fn merge_hovers(sections: Vec<(String, String, bool)>) -> (String, bool) {
    if sections.len() == 1 {
        let (_, text, plain) = sections.into_iter().next().expect("one section");
        return (text, plain);
    }

    let plain = sections.iter().all(|(_, _, plain)| *plain);
    let body = sections
        .iter()
        .map(|(server, text, _)| format!("**{server}**\n\n{text}"))
        .collect::<Vec<_>>()
        .join("\n\n---\n\n");
    (body, plain)
}

/// Poll any in-flight hover request ([`Stoat::pending_hover_request`])
/// and apply the [`HoverOutcome`].
///
/// `Content` writes the popup to [`Stoat::pending_hover`]. `Empty` and `Failed`
/// clear it and set an honest status message. A request still running stays in
/// its slot.
/// Returns true when state changed so the caller can request a redraw.
pub fn pump_lsp_hover(stoat: &mut Stoat) -> bool {
    let Some(outcome) = stoat.pending_hover_request.poll(&stoat.redraw_notify) else {
        return false;
    };
    match outcome {
        HoverOutcome::Content(response) => {
            tracing::debug!(target: "stoat::lsp", outcome = "content", "hover landed");
            // Drop a response whose editor lost focus while the request was in
            // flight, so the popup never anchors against a pane that did not
            // request it.
            if stoat.focused_editor_ids().map(|(id, _)| id) != Some(response.editor_id) {
                stoat.pending_hover = None;
                return true;
            }
            let lines = if response.plain {
                response
                    .text
                    .lines()
                    .map(|line| vec![(line.to_string(), Style::default())])
                    .collect()
            } else {
                markdown::render_markdown(&response.text, &stoat.theme, &stoat.language_registry)
            };
            let mut popup = HoverPopup::new(lines, response.anchor_offset, response.editor_id);
            popup.footer = goto_keys(stoat);
            stoat.blame_card = None;
            stoat.pending_hover = Some(popup);
            true
        },
        HoverOutcome::Empty => {
            tracing::debug!(target: "stoat::lsp", outcome = "empty", "hover landed");
            // A busy server is still worth naming, so an empty result during
            // work-done progress reports which operation is running. The
            // progress segment already shows the percentage, so none is added.
            let status = match stoat.lsp_progress.current() {
                Some(entry) => {
                    let body = if !entry.title.is_empty() {
                        entry.title.as_str()
                    } else {
                        entry.message.as_deref().unwrap_or("working")
                    };
                    format!("lsp: no hover info yet ({} {})", entry.server, body)
                },
                None => "lsp: no hover info".to_string(),
            };
            session::set_lsp_status(stoat, status);
            stoat.pending_hover = None;
            true
        },
        HoverOutcome::Failed => {
            tracing::debug!(target: "stoat::lsp", outcome = "failed", "hover landed");
            session::set_lsp_status(stoat, "lsp: hover request failed".to_string());
            stoat.pending_hover = None;
            true
        },
    }
}

/// The goto keys a hover's footer names, each with the word for where it goes.
///
/// The keys come from the keymap in the state the hover lands in, so a
/// rebound goto key shows as its own key. An action no key reaches from that
/// state is left out.
fn goto_keys(stoat: &Stoat) -> Vec<(String, &'static str)> {
    let state = StoatKeymapState::from_stoat(stoat);
    [
        ("GotoDefinition", "definition"),
        ("GotoReferences", "references"),
    ]
    .into_iter()
    .filter_map(|(action, word)| Some((stoat.keymap.key_for_action(&state, action)?, word)))
    .collect()
}

/// The text of the popup's live selection, joined across full logical lines.
///
/// Endpoints clamp to visible columns, but a render-truncated middle line copies
/// as its whole logical text, since cell-granular mouse reporting cannot address
/// the truncated tail. Empty with no selection or a collapsed one.
pub fn hover_selected_text(popup: &HoverPopup) -> String {
    let Some(HoverSelection { anchor, head, .. }) = popup.selection else {
        return String::new();
    };
    let (start, end) = if anchor <= head {
        (anchor, head)
    } else {
        (head, anchor)
    };
    let logical = |line: usize| -> String {
        popup
            .lines
            .get(line)
            .map(|spans| spans.iter().map(|(t, _)| t.as_str()).collect())
            .unwrap_or_default()
    };

    if start.0 == end.0 {
        return logical(start.0)
            .chars()
            .skip(start.1)
            .take(end.1.saturating_sub(start.1))
            .collect();
    }

    let mut out: String = logical(start.0).chars().skip(start.1).collect();
    for line in (start.0 + 1)..end.0 {
        out.push('\n');
        out.push_str(&logical(line));
    }
    out.push('\n');
    out.extend(logical(end.0).chars().take(end.1));
    out
}

/// Total character width of a styled line, summed across its spans.
pub fn line_width(line: &[(String, Style)]) -> usize {
    line.iter().map(|(text, _)| text.chars().count()).sum()
}

/// The cells of a styled line, summed across its spans.
fn line_cells(line: &[(String, Style)]) -> usize {
    line.iter()
        .map(|(text, _)| cell_text::text_width(text))
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_hovers_single_section_passes_through_unheaded() {
        assert_eq!(
            merge_hovers(vec![("ra".into(), "hello".into(), false)]),
            ("hello".to_string(), false)
        );
    }

    #[test]
    fn merge_hovers_joins_sections_in_routing_order_with_headers() {
        assert_eq!(
            merge_hovers(vec![
                ("ra".into(), "A".into(), false),
                ("ty".into(), "B".into(), false),
            ]),
            ("**ra**\n\nA\n\n---\n\n**ty**\n\nB".to_string(), false)
        );
    }

    #[test]
    fn merge_hovers_is_plain_only_when_every_section_is_plain() {
        assert!(merge_hovers(vec![("a".into(), "x".into(), true)]).1);
        assert!(
            !merge_hovers(vec![
                ("a".into(), "x".into(), true),
                ("b".into(), "y".into(), false),
            ])
            .1
        );
    }
}
