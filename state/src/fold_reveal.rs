//! Opening folds for the cursors and the edits that go into their text.
//!
//! A fold draws its label in place of its text. A cursor in that text draws on
//! the label, wherever in the text it stands, and an edit there shows in
//! nothing but the label's count. So a key that takes a cursor or an edit into
//! the text of a fold opens the fold, and the reader sees what the key did.
//!
//! A cursor on the first byte that a fold hides stands on the label rather than
//! in the text. What the reader types there goes in front of the fold.
//!
//! The tail of a long list folds behind no label and opens by the same rule.
//!
//! View Format draws an opened container on many rows. The functions here lay it
//! out before they return, so a caller that scrolls to the cursor next reads the
//! rows that the frame paints.
//!
//! A changes view cuts its folds from its diff and opens them through
//! [`crate::diff_changes::reveal_cursor`], so nothing here may open the folds
//! of its excerpts.

use crate::{
    app::Stoat,
    buffer::BufferId,
    display_map::{DisplaySnapshot, Fold, FoldId, FoldPlaceholder},
    editor_state::{EditorId, EditorState},
    structured::{self, ListTailFold},
    workspace::{Workspace, WorkspaceId},
};
use std::{collections::HashSet, ops::Range, sync::Arc};
use stoat_text::{Anchor, Bias, Point, Selection, cursor_offset};

/// The editor of the focused pane as a key finds it, which tells the folds whose
/// text the key changes from the rest.
pub struct FoldWatch {
    /// The workspace that was active, since the ids of `focus` repeat across
    /// workspaces.
    workspace: WorkspaceId,
    focus: (EditorId, BufferId),
    snapshot: DisplaySnapshot,
    selections: Arc<[Selection<Anchor>]>,
}

impl FoldWatch {
    /// `None` when the focused pane shows no editor or a changes view, and when
    /// its editor holds no fold.
    pub fn start(stoat: &mut Stoat) -> Option<Self> {
        let workspace = stoat.active_workspace;
        let ws = stoat.active_workspace_mut();
        let focus = plain_focus(ws)?;
        let editor = ws.editors.get_mut(focus.0)?;
        let snapshot = editor.display_map.snapshot();

        (snapshot.fold_snapshot().fold_count() > 0).then(|| Self {
            workspace,
            focus,
            snapshot,
            selections: editor.selections.shared_anchors(),
        })
    }

    /// Open each fold at a cursor whose text the key changed, and report whether
    /// there was one.
    ///
    /// A fold is at a cursor that stands in its text or at either end of it. It is
    /// also at a cursor whose line ends in its text, so a join counts from
    /// anywhere on the line whose break it takes. The cursors count as they stood
    /// before the key and as they stand after it.
    ///
    /// Text typed at either end of a fold stays outside of it. An edit that
    /// takes a fold's text whole leaves the fold, which hides nothing until an
    /// undo brings the text back. An edit from in front of a list's tail leaves
    /// the tail, whose first byte is the break of a line that shows.
    ///
    /// A prompt leaves the pane its editor, so what it changes at a cursor counts
    /// as the key's change. A query hosted behind the text is an editor of its
    /// own. So nothing opens for the edit that it applies, which can write into
    /// every record of a file.
    pub fn reveal(self, stoat: &mut Stoat) -> bool {
        let same_workspace = stoat.active_workspace == self.workspace;
        let ws = stoat.active_workspace_mut();
        if !same_workspace || plain_focus(ws) != Some(self.focus) {
            return false;
        }
        let (id, _) = self.focus;
        let Some(editor) = ws.editors.get_mut(id) else {
            return false;
        };

        let snapshot = editor.display_map.snapshot();
        let edits = snapshot
            .buffer_snapshot()
            .edits_since(self.snapshot.buffer_snapshot().version());
        let mut changed: HashSet<FoldId> = edits
            .edits()
            .iter()
            .flat_map(|edit| {
                folds_cut_by(&self.snapshot, &edit.old)
                    .into_iter()
                    .filter(|(fold, hidden)| {
                        !structured::is_list_tail(&fold.placeholder)
                            || hidden.start <= edit.old.start
                    })
            })
            .map(|(fold, _)| fold.id)
            .collect();
        if changed.is_empty() {
            return false;
        }

        let before = folds_at_cursors(&self.snapshot, &self.selections);
        let after = folds_at_cursors(&snapshot, editor.selections.all_anchors());
        changed.retain(|id| before.contains(id) || after.contains(id));
        open_laid_out(ws, id, &changed)
    }
}

/// The folds that a prompt's preview opened, which fold again once the preview
/// leaves them.
///
/// A preview lands before the reader is done typing its pattern, so the folds
/// it opens on the way are none that the reader asked to open.
#[derive(Default)]
pub struct PeekedFolds(Vec<PeekedFold>);

struct PeekedFold {
    range: Range<Anchor>,
    placeholder: FoldPlaceholder,
    /// The record of the fold when it hides a list's tail.
    tail: Option<ListTailFold>,
}

impl PeekedFolds {
    /// Open the folds of editor `id` that hide a cursor, and fold again those
    /// opened before that hide none.
    ///
    /// A fold opened before that still hides a cursor stays as it is, since any
    /// change of the folds wraps the whole text again.
    pub fn follow(&mut self, ws: &mut Workspace, id: EditorId) {
        let Some(editor) = ws.editors.get_mut(id) else {
            return;
        };
        let snapshot = editor.display_map.snapshot();
        if self.0.is_empty() && snapshot.fold_snapshot().fold_count() == 0 {
            return;
        }
        let buffer = snapshot.buffer_snapshot();
        let cursors = cursors(editor, &snapshot);

        let left = self
            .0
            .extract_if(.., |fold| {
                let start = buffer.resolve_anchor(&fold.range.start);
                let end = buffer.resolve_anchor(&fold.range.end);
                let next = cursors.partition_point(|&cursor| cursor <= start);
                cursors.get(next).is_none_or(|&cursor| end <= cursor)
            })
            .collect();

        let over = folds_over_cursors(&snapshot, &cursors);
        self.0.extend(over.iter().map(|(fold, hidden)| {
            let tail = structured::is_list_tail(&fold.placeholder).then(|| {
                let mut tails = editor.list_tails.iter();
                tails.find(|tail| buffer.resolve_anchor(&tail.start) == hidden.start)
            });
            PeekedFold {
                range: buffer.anchor_at(hidden.start, Bias::Right)
                    ..buffer.anchor_at(hidden.end, Bias::Left),
                placeholder: fold.placeholder.clone(),
                tail: tail.flatten().cloned(),
            }
        }));

        let ids = over.iter().map(|(fold, _)| fold.id).collect();
        open(editor, &ids);
        fold_again(editor, left);
        structured::lay_out_shown(ws, id);
    }

    /// Fold again each fold of editor `id` that [`Self::follow`] opened.
    pub fn close(self, ws: &mut Workspace, id: EditorId) {
        let Some(editor) = ws.editors.get_mut(id).filter(|_| !self.0.is_empty()) else {
            return;
        };
        fold_again(editor, self.0);
        structured::lay_out_shown(ws, id);
    }
}

/// Open every fold that hides a cursor of the focused pane's editor, and report
/// whether there was one.
///
/// Over a changes view this changes nothing.
///
/// See also:
/// - [`reveal_cursors`] for an editor without the focus, and for which folds stay.
pub fn reveal_focused_cursors(stoat: &mut Stoat) -> bool {
    let ws = stoat.active_workspace_mut();
    match plain_focus(ws) {
        Some((id, _)) => reveal_cursors(ws, id),
        None => false,
    }
}

/// Open every fold of editor `id` that hides a cursor, and report whether there
/// was one.
///
/// Of nested folds each one over a cursor opens, and one beside the cursors
/// stays folded inside them.
///
/// A value preview stays, and so does a fold that a layout draws blanks of its
/// own over. Neither keeps text from the reader.
pub fn reveal_cursors(ws: &mut Workspace, id: EditorId) -> bool {
    let Some(editor) = ws.editors.get_mut(id) else {
        return false;
    };
    let snapshot = editor.display_map.snapshot();
    if snapshot.fold_snapshot().fold_count() == 0 {
        return false;
    }

    let over = folds_over_cursors(&snapshot, &cursors(editor, &snapshot));
    let ids = over.iter().map(|(fold, _)| fold.id).collect();
    open_laid_out(ws, id, &ids)
}

/// Open every fold with a label that a selection of the focused pane's editor
/// takes only a part of, once an action selected whole lines, and report whether
/// there was one.
///
/// The row of a fold draws all its lines as one, so a selection of the first
/// line or the last reads as one of them all. With the fold open the reader
/// sees which lines are selected. Lines that hold the fold whole leave it.
///
/// A list's tail stays, since no row draws it. Over a changes view this changes
/// nothing.
pub fn reveal_selected_lines(stoat: &mut Stoat) -> bool {
    let ws = stoat.active_workspace_mut();
    let Some((id, _)) = plain_focus(ws) else {
        return false;
    };
    let Some(editor) = ws.editors.get_mut(id) else {
        return false;
    };
    let snapshot = editor.display_map.snapshot();
    if snapshot.fold_snapshot().fold_count() == 0 {
        return false;
    }

    let cut = editor
        .selections
        .resolved_reads(snapshot.buffer_snapshot())
        .iter()
        .flat_map(|read| {
            let selected = read.head.min(read.tail)..read.head.max(read.tail);
            folds_cut_by(&snapshot, &selected)
        })
        .filter(|(fold, _)| !structured::is_list_tail(&fold.placeholder))
        .map(|(fold, _)| fold.id)
        .collect();
    open_laid_out(ws, id, &cut)
}

/// The editor of the focused pane and its buffer, or `None` when the pane shows
/// none and when it shows a changes view.
fn plain_focus(ws: &Workspace) -> Option<(EditorId, BufferId)> {
    match ws.focused_diff_changes_id() {
        Some(_) => None,
        None => ws.focused_editor(),
    }
}

/// The cell each cursor of `editor` covers, in the order of the text.
fn cursors(editor: &EditorState, snapshot: &DisplaySnapshot) -> Vec<usize> {
    let buffer = snapshot.buffer_snapshot();
    editor
        .selections
        .resolved_reads(buffer)
        .iter()
        .map(|read| cursor_offset(buffer.rope(), read.tail, read.head))
        .collect()
}

/// Each fold of `snapshot` that hides one of `cursors`, once, with the bytes it
/// hides.
fn folds_over_cursors<'a>(
    snapshot: &'a DisplaySnapshot,
    cursors: &[usize],
) -> Vec<(&'a Fold, Range<usize>)> {
    let mut seen = HashSet::new();
    cursors
        .iter()
        .flat_map(|&cursor| folds_cut_by(snapshot, &(cursor..cursor)))
        .filter(|(fold, _)| seen.insert(fold.id))
        .collect()
}

/// The folds of `snapshot` that keep text from the reader and that `range` cuts,
/// each with the bytes it hides.
///
/// A range cuts a fold when it takes some of the fold's text and leaves some. An
/// empty range cuts the folds it stands in, past their first byte. A fold that
/// holds both ends of `range` can come twice.
fn folds_cut_by<'a>(
    snapshot: &'a DisplaySnapshot,
    range: &Range<usize>,
) -> Vec<(&'a Fold, Range<usize>)> {
    // Of the folds a range takes a part of, each one holds its first byte or its
    // last, so the folds between the two need no look.
    let last = range.end.saturating_sub(1);
    let mut folds = snapshot.folds_holding(range.start);
    if last > range.start {
        folds.extend(snapshot.folds_holding(last));
    }

    folds
        .into_iter()
        .filter(|fold| {
            let placeholder = &fold.placeholder;
            placeholder.preview.is_none() && !structured::is_layout_fold(placeholder)
        })
        .map(|fold| (fold, snapshot.fold_bytes(fold)))
        .filter(|(_, hidden)| {
            let covers = range.start <= hidden.start && hidden.end <= range.end;
            hidden.start < range.end && !covers
        })
        .collect()
}

/// The folds of `snapshot` at the cursors of `selections`, as
/// [`FoldWatch::reveal`] places them.
fn folds_at_cursors(
    snapshot: &DisplaySnapshot,
    selections: &[Selection<Anchor>],
) -> HashSet<FoldId> {
    let buffer = snapshot.buffer_snapshot();
    let rope = buffer.rope();

    selections
        .iter()
        .flat_map(|selection| {
            let tail = buffer.resolve_anchor(&selection.tail());
            let head = buffer.resolve_anchor(&selection.head());
            let cursor = cursor_offset(rope, tail, head);
            let row = rope.offset_to_point(cursor).row;
            let line_end = rope.point_to_offset(Point::new(row, rope.line_len(row)));
            [cursor, rope.prev_grapheme_boundary(cursor), line_end]
        })
        .flat_map(|at| snapshot.folds_holding(at))
        .map(|fold| fold.id)
        .collect()
}

/// [`open`] the folds `ids` of editor `id` and lay out the text they hid.
fn open_laid_out(ws: &mut Workspace, id: EditorId, ids: &HashSet<FoldId>) -> bool {
    let editor = ws.editors.get_mut(id);
    let opened = editor.is_some_and(|editor| open(editor, ids));
    if opened {
        structured::lay_out_shown(ws, id);
    }
    opened
}

/// Drop the folds `ids` of `editor`, with the record of each list's tail among
/// them, and report whether there were any.
fn open(editor: &mut EditorState, ids: &HashSet<FoldId>) -> bool {
    if ids.is_empty() {
        return false;
    }

    let mut opens_tail = false;
    editor.display_map.retain_folds(|id, placeholder| {
        let opens = ids.contains(&id);
        opens_tail |= opens && structured::is_list_tail(placeholder);
        !opens
    });
    if opens_tail {
        structured::drop_unfolded_tails(editor);
    }
    true
}

/// Put `folds` back into `editor`, unless it shows another buffer than the one
/// they were opened in.
///
/// A list's tail stays open in a diff view, where it could hide a change.
fn fold_again(editor: &mut EditorState, folds: Vec<PeekedFold>) {
    for fold in folds {
        let elsewhere = fold.range.start.buffer_id != Some(editor.buffer_id);
        if elsewhere || (editor.diff_view && fold.tail.is_some()) {
            continue;
        }
        editor
            .display_map
            .fold_anchored(vec![fold.range], fold.placeholder);
        editor.list_tails.extend(fold.tail);
    }
}
