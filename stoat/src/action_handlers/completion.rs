use crate::{
    action_handlers::movement::{self, NodeBound},
    app::{Stoat, UpdateEffect},
};
use std::time::Duration;

/// Quiet window before a resolve request fires, so rapid Up/Down
/// navigation coalesces to one request for the row it settles on.
const RESOLVE_DEBOUNCE: Duration = Duration::from_millis(150);

/// The detail and documentation `completionItem/resolve` returned for a
/// popup row, tagged with the row's label so a resolve landing after the
/// selection moved can be dropped.
pub(crate) struct ResolvedCompletion {
    label: String,
    detail: Option<String>,
    documentation: Option<String>,
}

/// Arbitrate the Tab key in insert mode.
///
/// The line behind the cursors decides. With nothing but whitespace behind
/// every one of them the key indents. Anywhere else it advances an in-flight
/// snippet, or moves to the end of the enclosing syntax node when there is none.
///
/// Indentation is what Tab means in an indent whatever else is in flight, which
/// is why a running snippet does not take the key there. It only takes the key
/// where the alternative is a motion.
pub(super) fn smart_tab(stoat: &mut Stoat) -> UpdateEffect {
    let Some((editor_id, buffer_id)) = stoat.focused_editor_ids() else {
        return UpdateEffect::None;
    };
    if stoat.cursors_after_only_whitespace(editor_id, buffer_id) {
        stoat.editor_insert_indent(editor_id, buffer_id);
        return UpdateEffect::Redraw;
    }
    if stoat.active_snippet.is_some() {
        crate::completion::snippet::advance(stoat);
        return UpdateEffect::Redraw;
    }

    // The movement function rather than the action, since dispatching from
    // inside a dispatch arm opens a second undo group around this one.
    movement::move_to_parent_bound(stoat, NodeBound::End, false)
}

/// Insert one indent step at every cursor, unconditionally.
///
/// The plain counterpart to [`smart_tab`], skipping the snippet and
/// leading-whitespace arbitration, so a keystroke bound to it always indents.
/// Typically bound to Shift-Tab.
pub(super) fn insert_tab(stoat: &mut Stoat) -> UpdateEffect {
    let Some((editor_id, buffer_id)) = stoat.focused_editor_ids() else {
        return UpdateEffect::None;
    };
    stoat.editor_insert_indent(editor_id, buffer_id);
    UpdateEffect::Redraw
}

/// Force a completion request even when the buffer signature is
/// unchanged. Clears the dedup signature consulted by
/// [`crate::completion::request::trigger`] so the trigger does not
/// short-circuit, then arms a fresh request.
pub(super) fn trigger_completion(stoat: &mut Stoat) -> UpdateEffect {
    stoat.last_completion_signature = None;
    crate::completion::request::trigger(stoat);
    UpdateEffect::Redraw
}

/// Arm a debounced `completionItem/resolve` for the popup's selected
/// row. Clears any prior task unless the selected item is an LSP item
/// still missing detail or documentation and the server advertises
/// `resolveProvider`. Storing the task replaces (cancels) any prior one,
/// so navigating past a row drops its pending resolve.
pub fn arm_completion_resolve(stoat: &mut Stoat) {
    let Some((label, raw, lsp)) = resolve_plan(stoat) else {
        stoat.pending_completion_resolve.clear();
        return;
    };
    let executor = stoat.executor.clone();
    let task = stoat.spawn_woken(async move {
        executor.timer(RESOLVE_DEBOUNCE).await;
        let resolved = lsp.completion_resolve(raw).await.ok()?;
        Some(ResolvedCompletion {
            label,
            detail: resolved.detail,
            documentation: crate::completion::lsp::documentation_string(
                resolved.documentation.as_ref(),
            ),
        })
    });
    stoat.pending_completion_resolve.arm(task);
}

/// The `(label, raw LSP item)` to resolve for the selected row, or `None`
/// when no resolve fires. No resolve fires when no row is selected,
/// the server does not advertise `resolveProvider`, the selected row is not
/// an LSP item, or it already carries both detail and documentation.
fn resolve_plan(
    stoat: &Stoat,
) -> Option<(
    String,
    lsp_types::CompletionItem,
    std::sync::Arc<dyn crate::host::LspHost>,
)> {
    let popup = stoat.pending_completion.as_ref()?;
    let item = popup.selected()?;
    let lsp_item = item.lsp_item.as_ref()?;
    if item.detail.is_some() && item.documentation.is_some() {
        return None;
    }
    let host = item
        .server
        .as_deref()
        .and_then(|name| stoat.lsp_registry.client(name))
        .unwrap_or_else(|| crate::lsp::hosts::lsp_host(stoat));
    if !resolve_advertised(&host) {
        return None;
    }
    Some((item.label.clone(), (**lsp_item).clone(), host))
}

fn resolve_advertised(host: &std::sync::Arc<dyn crate::host::LspHost>) -> bool {
    host.capabilities()
        .completion_provider
        .as_ref()
        .and_then(|opts| opts.resolve_provider)
        .unwrap_or(false)
}

/// Poll the in-flight resolve task. On completion, patch the resolved
/// detail and documentation into the popup's currently-selected row when
/// its label still matches. A resolve that lands after the selection
/// moved is discarded. Returns `true` when the popup changed.
pub(crate) fn pump_completion_resolve(stoat: &mut Stoat) -> bool {
    let Some(outcome) = stoat.pending_completion_resolve.poll(&stoat.redraw_notify) else {
        return false;
    };
    match outcome {
        Some(resolved) => apply_resolved(stoat, resolved),
        None => false,
    }
}

fn apply_resolved(stoat: &mut Stoat, resolved: ResolvedCompletion) -> bool {
    let Some(popup) = stoat.pending_completion.as_mut() else {
        return false;
    };
    let Some(&(index, _)) = popup.selected_idx.and_then(|row| popup.matches.get(row)) else {
        return false;
    };

    // A resolve fills in what the server withheld from its first answer, so the
    // item is edited where it sits. The list is cloned only when something else
    // still holds it, which is a request that has not landed yet.
    let Some(item) = std::sync::Arc::make_mut(&mut popup.items).get_mut(index as usize) else {
        return false;
    };
    if item.label != resolved.label {
        return false;
    }
    let mut changed = false;
    if let Some(detail) = resolved.detail
        && item.detail.as_deref() != Some(detail.as_str())
    {
        item.detail = Some(detail);
        changed = true;
    }
    if let Some(doc) = resolved.documentation
        && item.documentation.as_deref() != Some(doc.as_str())
    {
        item.documentation = Some(doc);
        changed = true;
    }
    changed
}
