//! Server-declared folding ranges, as the creases the editor folds on.
//!
//! Tree-sitter already gives the buffer foldable regions from its syntax tree.
//! A language server knows regions the grammar misses, such as an import block
//! or a region marker, so a server that advertises the capability replaces the
//! buffer's creases with what it reports.
//!
//! No key reaches this. A trigger fires after each event and in each frame, when
//! a server comes up, and when it says that its semantic tokens are out of date.
//! A pump collects the reply. Both are background work the user never asks for.

use crate::{
    app,
    app::Stoat,
    buffer::BufferId,
    display_map::FoldingRanges,
    editor_state::EditorState,
    host::LanguageServerFeature,
    lsp,
    lsp::{hosts, retry, util},
    multi_buffer::MultiBufferSnapshot,
};
use lsp_types::{FoldingRange, FoldingRangeParams, TextDocumentIdentifier};
use std::{path::Path, time::Duration};
use stoat_text::{Bias, Point, Rope};

/// Debounce before requesting folding ranges, so a burst of edits collapses into
/// a single request once typing settles.
const FOLDING_RANGE_DEBOUNCE: Duration = Duration::from_millis(500);

/// A completed folding-range request's payload. It carries the buffer and each
/// foldable region, anchored against the snapshot the request measured.
pub(crate) type FoldingRangesOutcome = (BufferId, FoldingRanges);

/// Request folding ranges for the focused editor from the first server that
/// offers them, when the `(buffer, version)` key changed.
///
/// A newly-focused buffer and each edit re-request behind a 500ms debounce.
/// [`pump_lsp_folding_ranges`] feeds the response into the display map's
/// `set_lsp_folding_ranges` hook, which replaces the buffer's foldable creases.
pub fn folding_ranges_trigger(stoat: &mut Stoat) {
    let Some((_, buffer_id)) = stoat.focused_editor_ids() else {
        return;
    };
    let Some(version) = app::focused_editor_mut(stoat).map(lsp::buffer_version) else {
        return;
    };
    if stoat.last_folding_range_key == Some((buffer_id, version)) {
        return;
    }

    let Some((_, host)) =
        hosts::feature_hosts(stoat, buffer_id, LanguageServerFeature::FoldingRanges)
            .into_iter()
            .next()
    else {
        return;
    };

    let Some((buffer_id, version, snapshot, params)) = build_folding_range_request(stoat) else {
        return;
    };

    let key = (buffer_id, version);
    stoat.last_folding_range_key = Some(key);

    let executor = stoat.executor.clone();
    let task = stoat.spawn_woken(async move {
        executor.timer(FOLDING_RANGE_DEBOUNCE).await;
        let ask = || host.folding_range(params.clone());
        let ranges = match retry::until_settled(&executor, ask).await {
            Ok(Some(ranges)) => ranges,
            Ok(None) => return None,
            Err(err) => {
                tracing::warn!(target: "stoat::lsp", ?err, "folding_range request failed");
                return None;
            },
        };

        // The scheduler pumps a spawned future on the run-loop thread. A large
        // file's ranges cost rope descents per line and a walk over the
        // fragment tree, which the blocking pool takes instead.
        let anchored = executor
            .spawn_blocking(move || anchored_folding_ranges(ranges, &snapshot))
            .await;
        Some((buffer_id, anchored))
    });
    stoat.pending_folding_ranges.arm(task);
}

/// Request the folding ranges of the focused editor again when it shows one of
/// `documents`, whose server has loaded more of the project.
///
/// A server that still loads its files answers the request with none.
/// rust-analyzer says when its semantic tokens are out of date and never says so
/// of folding ranges, so whatever refreshes the tokens calls this too.
pub(crate) fn refresh_folding_ranges(stoat: &mut Stoat, documents: &[BufferId]) {
    if stoat
        .last_folding_range_key
        .is_some_and(|(id, _)| documents.contains(&id))
    {
        stoat.last_folding_range_key = None;
    }
    folding_ranges_trigger(stoat);
}

fn build_folding_range_request(
    stoat: &mut Stoat,
) -> Option<(BufferId, u64, MultiBufferSnapshot, FoldingRangeParams)> {
    let (buffer_id, snapshot) = {
        let editor = app::focused_editor_mut(stoat)?;
        let snapshot = editor.display_map.snapshot();
        (editor.buffer_id, snapshot.buffer_snapshot().clone())
    };
    let version = snapshot.version();

    let path = stoat
        .active_workspace()
        .buffers
        .path_for(buffer_id)
        .map(Path::to_path_buf)?;
    let uri = util::path_to_uri(&path)?;
    let params = FoldingRangeParams {
        text_document: TextDocumentIdentifier { uri },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    Some((buffer_id, version, snapshot, params))
}

/// Anchor a server's folding ranges, as [`convert_folding_ranges`] spans them,
/// against the snapshot the request measured.
///
/// The server counted lines in that snapshot's text. Its anchors name that
/// text, so an edit that lands before the install moves each crease with it.
fn anchored_folding_ranges(
    ranges: Vec<FoldingRange>,
    snapshot: &MultiBufferSnapshot,
) -> FoldingRanges {
    let spans = convert_folding_ranges(ranges, snapshot.rope());
    let starts: Vec<usize> = spans.iter().map(|(span, _)| span.start).collect();
    let ends: Vec<usize> = spans.iter().map(|(span, _)| span.end).collect();
    snapshot
        .anchors_at_batch(&starts, Bias::Right)
        .into_iter()
        .zip(snapshot.anchors_at_batch(&ends, Bias::Left))
        .zip(spans)
        .map(|((start, end), (_, collapsed_text))| (start..end, collapsed_text))
        .collect()
}

/// Convert LSP folding ranges into `(byte range, collapsed text)` foldable spans
/// using the request-time rope.
///
/// Each span runs from the end of the start line to the end of the end line, so a
/// fold keeps the header line visible and collapses the body. Degenerate spans
/// (start at or after end) are dropped.
fn convert_folding_ranges(
    ranges: Vec<FoldingRange>,
    rope: &Rope,
) -> Vec<(std::ops::Range<usize>, Option<String>)> {
    let line_end_offset = |line: u32| rope.point_to_offset(Point::new(line, rope.line_len(line)));
    ranges
        .into_iter()
        .filter_map(|fr| {
            let start = line_end_offset(fr.start_line);
            let end = line_end_offset(fr.end_line);
            (start < end).then_some((start..end, fr.collapsed_text))
        })
        .collect()
}

/// Poll any in-flight folding-range request and install the results as foldable
/// creases on the focused editor. Returns true when state changed.
pub fn pump_lsp_folding_ranges(stoat: &mut Stoat) -> bool {
    let Some(outcome) = stoat.pending_folding_ranges.poll(&stoat.redraw_notify) else {
        return false;
    };
    if let Some((buffer_id, ranges)) = outcome
        && let Some(editor) = app::focused_editor_mut(stoat)
    {
        apply_folding_ranges(editor, buffer_id, ranges);
    }
    true
}

fn apply_folding_ranges(editor: &mut EditorState, buffer_id: BufferId, ranges: FoldingRanges) {
    if editor.buffer_id != buffer_id {
        return;
    }
    editor.display_map.set_lsp_folding_ranges(buffer_id, ranges);
}
