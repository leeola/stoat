//! The signature of the call being typed, shown while the arguments go in.
//!
//! A server names the parameters and marks which one the cursor sits on, so the
//! popup follows the commas across without the typist looking the call up. It is
//! bound to insert mode and to the trigger characters a server declares, and it
//! yields to the completion popup so the two never cover each other.
//!
//! No key reaches this. A trigger fires from the post-event fan-out, and a pump
//! collects the reply, both of them background work the user never asks for.

use crate::{
    app, app::Stoat, buffer::BufferId, completion, editor_state::EditorState,
    host::LanguageServerFeature, lsp::util,
};
use lsp_types::{
    Documentation, ParameterLabel, SignatureHelp, SignatureHelpParams, SignatureInformation,
    TextDocumentIdentifier, TextDocumentPositionParams,
};
use std::{path::Path, time::Duration};
use stoat_text::Rope;

/// Quiet window from the most recent trigger character before the request goes
/// out.
///
/// Typing an argument list emits one per argument, and each one both flushes
/// the didChange window and asks the server, so `foo(a, b, c)` is four of each
/// without a window to collect them.
///
/// Short enough that the popup still appears while the reader looks for it,
/// which is what separates this from the 500 ms a folding refresh waits.
pub const SIGNATURE_HELP_DEBOUNCE: Duration = Duration::from_millis(120);

/// Signature-help popup state ready to paint.
///
/// `label` is the active signature's text. `active_param` is the char range
/// within `label` the renderer emphasizes, present when the server reports an
/// active parameter. `doc` is the signature's first documentation line, if any.
/// `anchor_offset` is the cursor byte offset when the request fired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureHelpPopup {
    pub label: String,
    pub active_param: Option<std::ops::Range<usize>>,
    pub doc: Option<String>,
    pub anchor_offset: usize,
}

/// Re-fire the signature-help request when a trigger character was just typed,
/// or a retrigger character while the popup is showing.
///
/// Outside insert mode, and under a prompt over the text, the popup closes and
/// the quiet window ends without a request.
///
/// A completion popup takes the place of this one, so the two never overlap. The
/// quiet window goes on under it, because the signature shows once the
/// completion popup is gone.
///
/// Version-gated on the focused buffer so a cursor-only tick does not re-request.
pub fn signature_help_trigger(stoat: &mut Stoat) {
    if !completion::request::insert_mode_in_editor_pane(stoat) {
        close(stoat);
        return;
    }
    if stoat.pending_completion.is_some() {
        stoat.pending_signature_help = None;
        stoat.pending_signature_help_request.clear();
        stoat.last_signature_help_key = None;
        return;
    }

    let Some((buffer_id, version, rope, cursor_offset)) =
        app::focused_editor_mut(stoat).map(edit_snapshot)
    else {
        return;
    };
    if stoat.last_signature_help_key == Some((buffer_id, version)) {
        return;
    }
    stoat.last_signature_help_key = Some((buffer_id, version));

    // The completion trigger ran on this same event and asked the same
    // question, so this reads its answer rather than walking the rope again.
    let context = completion::request::cached_context(stoat, buffer_id, version, cursor_offset)
        .unwrap_or_else(|| completion::request::compute_context(&rope, cursor_offset));
    let Some(ch) = context.text_before_cursor.chars().last() else {
        return;
    };
    let ch = ch.to_string();

    let Some((_, host)) =
        crate::lsp::hosts::feature_hosts(stoat, buffer_id, LanguageServerFeature::SignatureHelp)
            .into_iter()
            .next()
    else {
        return;
    };
    let caps = host.capabilities();
    let Some(opts) = caps.signature_help_provider.as_ref() else {
        return;
    };
    let is_trigger = opts
        .trigger_characters
        .as_ref()
        .is_some_and(|chars| chars.contains(&ch));
    let is_retrigger = stoat.pending_signature_help.is_some()
        && opts
            .retrigger_characters
            .as_ref()
            .is_some_and(|chars| chars.contains(&ch));

    if is_trigger || is_retrigger {
        arm_signature_help_debounce(stoat);
    }
}

/// Close the popup, and give up the request and the quiet window that would
/// open it again.
pub(crate) fn close(stoat: &mut Stoat) {
    stoat.pending_signature_help = None;
    stoat.pending_signature_help_request.clear();
    stoat.pending_signature_help_timer = None;
    stoat.last_signature_help_key = None;
}

/// Open the quiet window that [`request_signature_help`] runs at the end of.
///
/// Re-arming replaces the task, which cancels its future at the
/// [`stoat_scheduler::Executor::timer`] await, so a burst of trigger characters
/// asks once. The main loop drains it through
/// [`crate::debounce::drain_pending_signature_help`], since an async task has
/// no way to reach `Stoat`.
fn arm_signature_help_debounce(stoat: &mut Stoat) {
    let executor = stoat.executor.clone();
    let tx = stoat.signature_help_tx.clone();
    let redraw = stoat.redraw_notify.clone();
    let task = stoat.executor.spawn_with_redraw(redraw, async move {
        executor.timer(SIGNATURE_HELP_DEBOUNCE).await;
        let _ = tx.send(()).await;
    });
    stoat.pending_signature_help_timer = Some(task);
}

/// The `(buffer_id, version, rope, cursor_offset)` of `editor`.
fn edit_snapshot(editor: &mut EditorState) -> (BufferId, u64, Rope, usize) {
    let buf_snap = editor.display_map.buffer_snapshot();
    let sel = editor.selections.newest_anchor();
    let tail_off = buf_snap.resolve_anchor(&sel.tail());
    let head_off = buf_snap.resolve_anchor(&sel.head());
    let offset = stoat_text::cursor_offset(buf_snap.rope(), tail_off, head_off);
    (
        editor.buffer_id,
        buf_snap.version(),
        buf_snap.rope().clone(),
        offset,
    )
}

/// Issue a `textDocument/signatureHelp` request for the focused editor's primary
/// cursor. The async response is stored on
/// [`Stoat::pending_signature_help_request`] and applied by
/// [`pump_lsp_signature_help`]. No-op when the pane is not an editor, the buffer
/// has no path, or the server does not advertise the capability.
pub(crate) fn request_signature_help(stoat: &mut Stoat) {
    let (anchor_offset, buffer_id, focused_rope) = {
        let Some(editor) = app::focused_editor_mut(stoat) else {
            return;
        };
        let buf_snap = editor.display_map.buffer_snapshot();
        let sel = editor.selections.newest_anchor();
        let tail_off = buf_snap.resolve_anchor(&sel.tail());
        let head_off = buf_snap.resolve_anchor(&sel.head());
        let offset = stoat_text::cursor_offset(buf_snap.rope(), tail_off, head_off);
        (offset, editor.buffer_id, buf_snap.rope().clone())
    };

    let Some((_, host)) =
        crate::lsp::hosts::feature_hosts(stoat, buffer_id, LanguageServerFeature::SignatureHelp)
            .into_iter()
            .next()
    else {
        return;
    };
    let encoding = host.offset_encoding();

    let (source_path, source_rope, cursor_offset) = {
        let Some(path) = stoat
            .active_workspace()
            .buffers
            .path_for(buffer_id)
            .map(Path::to_path_buf)
        else {
            return;
        };
        (path, focused_rope, anchor_offset)
    };
    let Some(source_uri) = util::path_to_uri(&source_path) else {
        return;
    };

    let position = util::byte_offset_to_lsp_pos(&source_rope, cursor_offset, encoding);
    let params = SignatureHelpParams {
        context: None,
        text_document_position_params: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: source_uri },
            position,
        },
        work_done_progress_params: Default::default(),
    };

    // The position was measured after edits whose change may still be sitting in
    // its debounce, and a server cannot place a position in text it has not been
    // sent.
    let pending_change = crate::lsp::sync::flush_pending_did_change(stoat, buffer_id);
    let task = stoat.spawn_woken(async move {
        if let Some(pending_change) = pending_change {
            pending_change.await;
        }
        match host.signature_help(params).await {
            Ok(Some(help)) => signature_help_to_popup(help, anchor_offset),
            Ok(None) => None,
            Err(err) => {
                tracing::warn!(target: "stoat::lsp", ?err, "signature_help request failed");
                None
            },
        }
    });
    stoat.pending_signature_help_request.arm(task);
}

/// Reduce an LSP [`SignatureHelp`] to the active signature's paintable state:
/// its label, the char range of the active parameter within that label, and the
/// first documentation line. Returns `None` when there is no active signature.
fn signature_help_to_popup(
    help: SignatureHelp,
    anchor_offset: usize,
) -> Option<SignatureHelpPopup> {
    let active_sig = help.active_signature.unwrap_or(0) as usize;
    let SignatureInformation {
        label,
        documentation,
        parameters,
        active_parameter,
    } = help.signatures.into_iter().nth(active_sig)?;

    let active_param = active_parameter
        .or(help.active_parameter)
        .and_then(|idx| parameters.as_ref()?.get(idx as usize).cloned())
        .and_then(|param| param_label_range(&param.label, &label));

    let doc = documentation.and_then(documentation_first_line);

    Some(SignatureHelpPopup {
        label,
        active_param,
        doc,
        anchor_offset,
    })
}

/// Resolve a parameter's label into a char range within the signature label.
/// Offset labels are taken as-is. A substring label is located in `sig_label`
/// and its byte position converted to a char range for the renderer.
fn param_label_range(label: &ParameterLabel, sig_label: &str) -> Option<std::ops::Range<usize>> {
    match label {
        ParameterLabel::LabelOffsets([start, end]) => Some(*start as usize..*end as usize),
        ParameterLabel::Simple(text) => {
            let byte_start = sig_label.find(text.as_str())?;
            let char_start = sig_label[..byte_start].chars().count();
            Some(char_start..char_start + text.chars().count())
        },
    }
}

/// First non-empty documentation line, plain text (markdown passes through).
fn documentation_first_line(doc: Documentation) -> Option<String> {
    let text = match doc {
        Documentation::String(s) => s,
        Documentation::MarkupContent(markup) => markup.value,
    };
    text.lines()
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

/// Poll any in-flight signature-help request
/// ([`Stoat::pending_signature_help_request`]) and apply the result to
/// [`Stoat::pending_signature_help`]. Returns true when state changed.
pub fn pump_lsp_signature_help(stoat: &mut Stoat) -> bool {
    let Some(popup) = stoat
        .pending_signature_help_request
        .poll(&stoat.redraw_notify)
    else {
        return false;
    };
    stoat.pending_signature_help = popup;
    true
}
