//! Navigation between the two ends of a moved block of code.
//!
//! A structural diff can tell that lines did not appear or vanish but travelled
//! -- out of one file into another, or from one place in a file to another.
//! That relation has two ends: the source the lines came from and the target
//! they went to. These handlers resolve whichever end the cursor is not on and
//! jump there, so a reviewer reading a moved hunk can see where it came from
//! without searching for it.
//!
//! The cursor can sit at either end, or on neither. A moved-away seam leaves an
//! empty hunk at the old site, and an intra-file move is consumed into its
//! moved-to hunk so no hunk marks the source at all, which is why
//! [`current_move_summary`] hunts three ways before giving up.
//!
//! A move may have several candidate sources, since identical lines can come
//! from more than one place. The editor holds a cursor into that list, keyed by
//! the hunk line so it resets when the reader moves to another hunk.

use super::{focused_editor_mut, movement};
use crate::{
    app::{Stoat, UpdateEffect},
    buffer_registry::OpenOrigin,
    diff_map::{DiffHunkStatus, DiffStatus, TokenDetail},
    editor_state::EditorState,
};
use stoat_language::structural_diff::BufferRef;

#[derive(Copy, Clone, Debug)]
pub(super) enum MoveNavigation {
    FirstSource,
    NextSource,
    PrevSource,
    Target,
}

/// Per-source navigation target carried by [`MoveSummary`]: the line
/// to land on plus the optional foreign-buffer pointer. `buffer ==
/// None` means the source lives in the same file (and same focused
/// editor) as the hunk under the cursor; `buffer == Some(_)` means
/// the source lives in a different file and [`navigate`] must open or
/// focus that buffer before positioning the cursor.
#[derive(Clone, Debug)]
pub(super) struct MoveSourceRef {
    pub(super) line: u32,
    pub(super) buffer: Option<BufferRef>,
}

/// Resolved move-provenance summary for the hunk under the editor's
/// cursor. Used by the move-navigation action handlers.
pub(super) struct MoveSummary {
    /// Line the hunk starts on in the buffer.
    pub(super) hunk_line: u32,
    /// Candidate source locations, zero or more.
    pub(super) source_refs: Vec<MoveSourceRef>,
    /// If the hunk is the LHS side of a move, the paired RHS target.
    pub(super) target_ref: Option<MoveSourceRef>,
    /// Number of candidate sources (>1 = ambiguous move).
    pub(super) source_count: usize,
}

pub(super) fn current_move_summary(editor: &mut EditorState) -> Option<MoveSummary> {
    let snapshot = editor.display_map.snapshot();
    let anchor = editor.selections.newest_anchor().start;
    let buffer_snapshot = snapshot.buffer_snapshot();
    let offset = buffer_snapshot.resolve_anchor(&anchor);
    let cursor_line = buffer_snapshot.rope().offset_to_point(offset).row;

    // A cursor on a moved line (the moved-to side) summarizes its own detail.
    if snapshot.line_diff_status(cursor_line) == DiffStatus::Moved {
        return move_summary_from_detail(snapshot.token_detail_for_line(cursor_line)?, cursor_line);
    }

    let diff_map = snapshot.diff_map()?;

    // The cursor may sit on a moved-away seam, an LHS-only Moved hunk with an
    // empty line range anchored here. Its base-side metadata records the moved-to
    // counterpart, so its detail yields the forward target.
    if let Some(hunk) = diff_map.hunks().find(|h| {
        h.status == DiffHunkStatus::Moved
            && h.buffer_line_range.is_empty()
            && h.buffer_start_line == cursor_line
    }) && let Some(detail) = &hunk.token_detail
    {
        return move_summary_from_detail(detail, cursor_line);
    }

    // Cursor on an intra-file move's source, consumed into the moved-to hunk so
    // no hunk sits at the old site. Find the Moved hunk whose intra-file metadata
    // source lands here and jump forward to its moved-to line.
    for hunk in diff_map.hunks() {
        if hunk.status != DiffHunkStatus::Moved {
            continue;
        }
        let Some(detail) = &hunk.token_detail else {
            continue;
        };
        let lands_here = detail
            .buffer_spans
            .iter()
            .chain(detail.base_spans.iter())
            .filter_map(|s| s.move_metadata.as_ref())
            .flat_map(|m| m.sources.iter())
            .any(|s| s.buffer.is_none() && s.line_range.contains(&cursor_line));
        if lands_here {
            return Some(MoveSummary {
                hunk_line: cursor_line,
                source_count: 0,
                source_refs: Vec::new(),
                target_ref: Some(MoveSourceRef {
                    line: hunk.buffer_start_line,
                    buffer: None,
                }),
            });
        }
    }

    None
}

/// Build a [`MoveSummary`] from a moved hunk's [`TokenDetail`].
///
/// `source_refs` are the move's candidate counterpart locations. `target_ref` is
/// set only for the base (moved-away) side of a move, where `buffer_spans` is
/// empty and `base_spans` is not, and the metadata records the moved-to line.
fn move_summary_from_detail(detail: &TokenDetail, hunk_line: u32) -> Option<MoveSummary> {
    let metadata = detail
        .buffer_spans
        .iter()
        .chain(detail.base_spans.iter())
        .find_map(|s| s.move_metadata.clone())?;
    let source_refs: Vec<MoveSourceRef> = metadata
        .sources
        .iter()
        .map(|s| MoveSourceRef {
            line: s.line_range.start,
            buffer: s.buffer.clone(),
        })
        .collect();
    let target_ref = if detail.buffer_spans.is_empty() && !detail.base_spans.is_empty() {
        metadata.sources.first().map(|s| MoveSourceRef {
            line: s.line_range.start,
            buffer: s.buffer.clone(),
        })
    } else {
        None
    };
    Some(MoveSummary {
        hunk_line,
        source_count: metadata.sources.len(),
        source_refs,
        target_ref,
    })
}

pub(super) fn navigate(stoat: &mut Stoat, nav: MoveNavigation) -> UpdateEffect {
    let Some(summary) = focused_editor_mut(stoat).and_then(current_move_summary) else {
        return UpdateEffect::None;
    };
    if summary.source_refs.is_empty() && summary.target_ref.is_none() {
        return UpdateEffect::None;
    }

    let target_ref: Option<MoveSourceRef> = {
        let Some(editor) = focused_editor_mut(stoat) else {
            return UpdateEffect::None;
        };
        match nav {
            MoveNavigation::FirstSource => {
                editor.move_source_cursor = Some((summary.hunk_line, 0));
                summary.source_refs.first().cloned()
            },
            MoveNavigation::NextSource => {
                let idx = match editor.move_source_cursor {
                    Some((line, i)) if line == summary.hunk_line => {
                        (i + 1) % summary.source_refs.len().max(1)
                    },
                    _ => 0,
                };
                editor.move_source_cursor = Some((summary.hunk_line, idx));
                summary.source_refs.get(idx).cloned()
            },
            MoveNavigation::PrevSource => {
                let len = summary.source_refs.len().max(1);
                let idx = match editor.move_source_cursor {
                    Some((line, i)) if line == summary.hunk_line => (i + len - 1) % len,
                    _ => len.saturating_sub(1),
                };
                editor.move_source_cursor = Some((summary.hunk_line, idx));
                summary.source_refs.get(idx).cloned()
            },
            MoveNavigation::Target => summary.target_ref,
        }
    };

    let Some(target_ref) = target_ref else {
        return UpdateEffect::None;
    };

    if let Some(buffer_ref) = target_ref.buffer.as_ref() {
        let focused = stoat.active_workspace().panes.focus();
        if crate::buffer_lifecycle::open_file_in_pane(
            stoat,
            focused,
            &buffer_ref.path,
            OpenOrigin::Visited,
        )
        .is_none()
        {
            return UpdateEffect::None;
        }
    }

    let Some(editor) = focused_editor_mut(stoat) else {
        return UpdateEffect::None;
    };
    movement::set_cursor_row(editor, target_ref.line);
    UpdateEffect::Redraw
}
