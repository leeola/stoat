//! A pane-owned, cross-buffer history of the positions the user marked or
//! jumped away from, walked with Helix's semantics.
//!
//! Each [`JumpEntry`] pairs a buffer with the selection set that was live
//! there, held as anchors so the positions ride the fragment tree through
//! edits and resolve lazily at jump time. The list lives on the pane rather
//! than an editor so it survives the `EditorState` swap every cross-file open
//! performs.
//!
//! The walk is ported from Helix's `JumpList`
//! (`references/helix/helix-view/src/view.rs`) over the shared [`NavList`]
//! cursor primitive. Recording truncates forward history and dedups against
//! the back entry, a 30-entry cap drops from the front, a backward step at the
//! tip records the live position first, and a self-skip avoids re-selecting
//! the current spot.

use crate::{
    app::{Stoat, focused_editor_mut},
    buffer_registry::BufferRegistry,
    diff_changes,
    editor_state::EditorState,
    editor_view,
    nav_list::NavList,
    pane::{FocusTarget, PaneId, View},
    table::derived,
    workspace::WorkspaceId,
};
use serde::{Deserialize, Serialize};
use std::mem;
use stoat_text::{Anchor, BufferId, Selection};

/// Retained-entry cap. Once exceeded, the oldest entries drop from the front,
/// matching Helix's jumplist.
const JUMP_LIST_CAPACITY: usize = 30;

/// One recorded position, a buffer plus the selection set that was live there,
/// held as anchors so it tracks edits until resolved at jump time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JumpEntry {
    pub buffer_id: BufferId,
    pub selections: Vec<Selection<Anchor>>,
    /// The view the position was taken in.
    ///
    /// A session saved before entries recorded it loads each entry as
    /// [`JumpView::File`].
    #[serde(default)]
    pub view: JumpView,
    /// The row of the text area the cursor sat on, for an entry taken in a
    /// plain file view.
    ///
    /// `None` when the cursor sat off the rows the view last painted, when the
    /// view had not painted, and for an entry taken in a dock. A diff or
    /// changes entry carries its row in [`Self::view`] instead, and a session
    /// saved before entries recorded the row loads each entry with none.
    ///
    /// The row lives on the entry rather than in [`JumpView::File`] because a
    /// struct variant there would refuse every session that wrote `File` bare,
    /// and one entry that fails to parse fails the whole restore.
    #[serde(default)]
    pub file_screen_row: Option<u32>,
}

/// The view a [`JumpEntry`] was taken in, so a walk back to the entry can tell
/// a position read in a diff from one read in a plain file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum JumpView {
    /// A plain file editor.
    #[default]
    File,
    /// The per-file diff of the entry's buffer.
    ///
    /// `screen_row` is the row of the view the cursor sat on, `None` when it
    /// sat off the rows the view last painted.
    Diff { screen_row: Option<u32> },
    /// The changes view, the stack of every changed file's excerpt.
    ///
    /// `screen_row` is the row of the stack's view the cursor sat on, `None`
    /// when it sat off the rows the stack last painted.
    Changes { screen_row: Option<u32> },
}

/// The selection set a change walk landed on, and the jumplist's push count at
/// that moment.
///
/// The diff view's back and forward hops read it to tell a reader still on the
/// change from one that a jump carried away.
#[derive(Debug, Clone)]
pub struct ChangeLanding {
    pub entry: JumpEntry,
    pub generation: u64,
}

/// Cross-buffer jump history over the shared [`NavList`] cursor primitive.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JumpList {
    list: NavList<JumpEntry>,
    /// The number of positions recorded since the list was made.
    ///
    /// A reader notes it and compares it later, to tell whether any jump
    /// recorded a position after that moment. A push that the dedup skips does
    /// not count.
    generation: u64,
}

impl JumpList {
    pub fn entries(&self) -> &[JumpEntry] {
        self.list.entries()
    }

    pub fn cursor(&self) -> usize {
        self.list.cursor()
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Rewrite the endpoints of the entry at `index` through `remap`, start
    /// then end of each selection in selection order.
    ///
    /// Moves an entry onto a buffer state whose fragment tree was rebuilt
    /// rather than edited. Its anchors name insertions the rebuilt tree does
    /// not hold, and there they resolve to unrelated positions. Ordinary edits
    /// need nothing of the sort, since anchors are built to ride those. An
    /// absent `index` does nothing.
    pub(crate) fn reanchor_entry(
        &mut self,
        index: usize,
        mut remap: impl FnMut(&Anchor) -> Anchor,
    ) {
        let Some(entry) = self.list.entry_mut(index) else {
            return;
        };
        for selection in &mut entry.selections {
            selection.start = remap(&selection.start);
            selection.end = remap(&selection.end);
        }
    }

    /// Record `entry` as the newest position, dropping forward history.
    ///
    /// A push that duplicates the back entry by resolved shape records no
    /// second entry and counts as no push. The back entry takes the pushed
    /// entry's screen rows instead, since those are where the reader last saw
    /// the position.
    ///
    /// Returns how many oldest entries were dropped to stay within capacity, so
    /// a caller walking backward can adjust its target index.
    pub(crate) fn push(&mut self, entry: JumpEntry, buffers: &BufferRegistry) -> usize {
        self.list.truncate_forward();
        if self
            .list
            .back()
            .is_some_and(|back| same_shape(back, &entry, buffers))
        {
            self.refresh_rows(self.list.len() - 1, &entry, buffers);
            return 0;
        }
        let mut removed = 0;
        while self.list.len() >= JUMP_LIST_CAPACITY {
            self.list.pop_front();
            removed += 1;
        }
        self.list.push_tip(entry);
        self.generation += 1;
        removed
    }

    /// Walk `count` entries toward newer positions and return the entry to jump
    /// to. All-or-nothing: `None` without moving when `count` would step past
    /// the newest entry.
    ///
    /// The entry under the cursor first takes the screen rows of `live` when
    /// the two resolve to one shape, so a later walk back to it lands where
    /// the reader left it.
    pub fn forward(
        &mut self,
        live: &JumpEntry,
        buffers: &BufferRegistry,
        count: usize,
    ) -> Option<&JumpEntry> {
        self.refresh_rows(self.list.cursor(), live, buffers);
        self.list.step_stop(count as isize)
    }

    /// Walk `count` entries toward older positions and return the entry to jump
    /// to.
    ///
    /// At the tip the `live` position is recorded first, so a later
    /// [`Self::forward`] can return to it. The landing entry is skipped when it
    /// resolves to `live`'s shape, so a backward step from a just-recorded spot
    /// lands on the previous entry rather than re-selecting the current one.
    /// `None` without moving when `count` would step past the oldest entry.
    ///
    /// Away from the tip the entry under the cursor takes the screen rows of
    /// `live` when the two resolve to one shape, as in [`Self::forward`].
    pub fn backward(
        &mut self,
        live: JumpEntry,
        buffers: &BufferRegistry,
        count: usize,
    ) -> Option<&JumpEntry> {
        let cursor = self.list.cursor();
        if cursor < count {
            return None;
        }
        let mut target = cursor - count;
        if cursor == self.list.len() {
            let removed = self.push(live.clone(), buffers);
            target = target.saturating_sub(removed);
        } else {
            self.refresh_rows(cursor, &live, buffers);
        }
        self.list.set_cursor(target);
        if self
            .list
            .entries()
            .get(target)
            .is_some_and(|entry| same_shape(entry, &live, buffers))
        {
            target = target.checked_sub(1)?;
            self.list.set_cursor(target);
        }
        self.list.entries().get(target)
    }

    /// Drop every entry pointing into `buffer_id`, e.g. when its buffer closes.
    pub(crate) fn remove_buffer(&mut self, buffer_id: BufferId) {
        self.list.retain(|entry| entry.buffer_id != buffer_id);
    }

    /// Keep only the entries into a buffer `live` accepts, with the cursor over
    /// the same surviving position.
    ///
    /// A restore brings back only the buffers its session kept, so a jump into
    /// any other names a buffer that no longer exists, and a walk onto it does
    /// nothing.
    pub(crate) fn retain_buffers(&mut self, live: impl Fn(BufferId) -> bool) {
        self.list.retain(|entry| live(entry.buffer_id));
    }

    /// Give the entry at `index` the screen rows of `live` when the two
    /// resolve to one shape.
    ///
    /// A reader who leaves a position, or records it again, last saw it on
    /// those rows, so they replace the rows of an earlier visit. A `live` with
    /// no row clears a stored one for the same reason.
    fn refresh_rows(&mut self, index: usize, live: &JumpEntry, buffers: &BufferRegistry) {
        let Some(entry) = self.list.entry_mut(index) else {
            return;
        };
        if same_shape(entry, live, buffers) {
            entry.view = live.view;
            entry.file_screen_row = live.file_screen_row;
        }
    }
}

/// Whether two entries select the same buffer positions in the same kind of
/// view, comparing resolved offsets rather than anchors. Anchor identity
/// carries a creation timestamp that defeats value equality, so two anchors at
/// the same offset are unequal as values. A buffer that cannot be resolved
/// compares unequal, so an unresolvable entry is never deduped away or skipped
/// over.
///
/// Screen rows do not count, neither the view's nor the plain file row, so a
/// position read again from another scroll of the same view still matches.
/// The match carries the newer rows onto the stored entry.
fn same_shape(a: &JumpEntry, b: &JumpEntry, buffers: &BufferRegistry) -> bool {
    if a.buffer_id != b.buffer_id || mem::discriminant(&a.view) != mem::discriminant(&b.view) {
        return false;
    }
    match (resolved_shape(a, buffers), resolved_shape(b, buffers)) {
        (Some(sa), Some(sb)) => sa == sb,
        _ => false,
    }
}

/// Resolve an entry's selections to `(start, end, reversed)` offset tuples
/// against its buffer, or `None` when the buffer is gone.
fn resolved_shape(
    entry: &JumpEntry,
    buffers: &BufferRegistry,
) -> Option<Vec<(usize, usize, bool)>> {
    let buffer = buffers.get(entry.buffer_id)?;
    let guard = buffer.read().ok()?;
    Some(
        entry
            .selections
            .iter()
            .map(|s| {
                (
                    guard.resolve_anchor(&s.start),
                    guard.resolve_anchor(&s.end),
                    s.reversed,
                )
            })
            .collect(),
    )
}

/// The current position of `editor` as a [`JumpEntry`] taken in a plain file.
///
/// See also:
/// - [`live_jump`] for the focused editor's position with the view it sits in.
pub fn live_entry(editor: &mut EditorState) -> JumpEntry {
    JumpEntry {
        buffer_id: editor.buffer_id,
        selections: editor.selections.all_anchors().to_vec(),
        view: JumpView::File,
        file_screen_row: None,
    }
}

/// The focused editor's position as a [`JumpEntry`], with the view it sits in.
///
/// The focused excerpt of a changes view records [`JumpView::Changes`], and
/// an editor in a split pane that shows the per-file diff records
/// [`JumpView::Diff`], each with the row of the view its cursor sits on. Any
/// other editor records [`JumpView::File`]. `None` with no focused editor.
///
/// A query is typed in a scratch buffer that no pane shows on its own, so its
/// cursor is no place to jump back to. While the query hosted behind a
/// Structured Text has the keys, the entry is the text's own position, also
/// where the query's result shows in place of that text. A pane that shows a
/// table answers `None`, whichever part of the table has the keys.
///
/// A plain file editor in a split pane also records the row of its text area
/// that its cursor sits on, as [`JumpEntry::file_screen_row`]. A dock's editor
/// records no row.
pub fn live_jump(stoat: &mut Stoat) -> Option<JumpEntry> {
    if stoat.active_workspace().focused_diff_changes_id().is_some() {
        let screen_row = diff_changes::stack_screen_row(stoat);
        let mut entry = focused_editor_mut(stoat).map(live_entry)?;
        entry.view = JumpView::Changes { screen_row };
        return Some(entry);
    }

    let ws = stoat.active_workspace();
    if ws.focused_grid_id().is_some() {
        return None;
    }
    let (text, pane_diff) = match ws.focus {
        FocusTarget::SplitPane => {
            let pane = ws.panes.pane(ws.panes.focus());
            match pane.view {
                View::Editor(text) => (text, pane.diff_mode),
                _ => return focused_editor_mut(stoat).map(live_entry),
            }
        },
        FocusTarget::Dock(_) => return focused_editor_mut(stoat).map(live_entry),
    };

    let ws = stoat.active_workspace_mut();
    let editor = match ws.pane_editor(text) == Some(text) {
        true => focused_editor_mut(stoat)?,
        false => {
            let file = derived::file_editor(ws, text);
            ws.editors.get_mut(file)?
        },
    };
    Some(pane_entry(editor, pane_diff))
}

/// The position of `editor`, shown in a split pane, as a [`JumpEntry`] with the
/// view it sits in and the row of that view its cursor sits on.
///
/// `pane_diff` is the [`Pane::diff_mode`](crate::pane::Pane::diff_mode) of the
/// pane that shows `editor`. With it set, or with `editor` showing the per-file
/// diff, the entry records [`JumpView::Diff`] with the row. Otherwise it records
/// [`JumpView::File`] with the row as [`JumpEntry::file_screen_row`].
pub(crate) fn pane_entry(editor: &mut EditorState, pane_diff: bool) -> JumpEntry {
    let mut entry = live_entry(editor);
    let screen_row = editor_screen_row(editor);
    if pane_diff || editor.diff_view {
        entry.view = JumpView::Diff { screen_row };
    } else {
        entry.file_screen_row = screen_row;
    }
    entry
}

/// The row of its view that `editor`'s cursor sits on, or `None` when the
/// cursor sits off the rows the editor last painted, or the editor has not
/// painted.
fn editor_screen_row(editor: &mut EditorState) -> Option<u32> {
    let rows = editor.viewport_rows?;
    let top = editor.scroll_row;
    editor_view::cursor_display_row(editor)
        .checked_sub(top)
        .filter(|&row| row < rows)
}

/// Record the focused editor's position on the focused pane's jumplist.
///
/// A no-op when focus is on a dock. Every jump-shaped motion routes its origin
/// through here, and the jumplist's resolved-shape dedup absorbs doubled pushes.
pub fn push_jump(stoat: &mut Stoat) {
    if let Some(entry) = live_jump(stoat) {
        push_entry(stoat, entry);
    }
}

/// Record a pre-captured `entry` on the focused pane's jumplist. A no-op when
/// focus is on a dock.
///
/// For sites that must capture the origin before a motion moves the cursor
/// (a search submit, a conditional goto) and record it only once the motion
/// lands.
pub fn push_entry(stoat: &mut Stoat, entry: JumpEntry) {
    let ws = stoat.active_workspace_mut();
    let pane_id = match ws.focus {
        FocusTarget::SplitPane => ws.panes.focus(),
        FocusTarget::Dock(_) => return,
    };
    let buffers = &ws.buffers;
    let buffer_id = entry.buffer_id;
    let jumplist = &mut ws.panes.pane_mut(pane_id).jumplist;
    let before = jumplist.generation();
    jumplist.push(entry, buffers);
    tracing::debug!(
        target: "stoat::jumplist",
        ?pane_id,
        path = ?buffers.path_for(buffer_id),
        before,
        after = jumplist.generation(),
        "jumplist push"
    );
}

/// Record what a change walk landed on, with the jumplist's push count at that
/// moment, on the focused pane.
///
/// Runs once the walk's origin is on the jumplist, so the count covers that
/// push and only a later jump moves past it. A no-op when focus is on a dock.
pub fn record_change_landing(stoat: &mut Stoat) {
    let Some(entry) = live_jump(stoat) else {
        return;
    };
    let ws = stoat.active_workspace_mut();
    let pane_id = match ws.focus {
        FocusTarget::SplitPane => ws.panes.focus(),
        FocusTarget::Dock(_) => return,
    };
    let pane = ws.panes.pane_mut(pane_id);
    let generation = pane.jumplist.generation();
    pane.change_landing = Some(ChangeLanding { entry, generation });
    tracing::debug!(
        target: "stoat::jumplist",
        ?pane_id,
        generation,
        "change landing recorded"
    );
}

/// Record `target` pane's outgoing editor position on its own jumplist before
/// a file open swaps its editor, so the open reverses with a backward jump.
///
/// A pane that shows a query's result records the position in the file that the
/// query reads, since the open drops the result with its text.
///
/// A no-op when the pane already shows `incoming` (a same-buffer reopen) or
/// shows no editor. Kept out of
/// [`show_buffer_in_pane`](crate::buffer_lifecycle::show_buffer_in_pane) so a jumplist walk
/// re-showing a buffer records nothing.
pub fn record_pane_switch(
    stoat: &mut Stoat,
    workspace: WorkspaceId,
    target: PaneId,
    incoming: BufferId,
) {
    let ws = &mut stoat.workspaces[workspace];
    let entry = {
        let pane = ws.panes.pane(target);
        let (eid, pane_diff) = match pane.view {
            View::Editor(eid) => (eid, pane.diff_mode),
            _ => return,
        };
        let file = derived::file_editor(ws, eid);
        let Some(editor) = ws.editors.get_mut(file) else {
            return;
        };
        if editor.buffer_id == incoming {
            return;
        }
        pane_entry(editor, pane_diff)
    };
    let buffers = &ws.buffers;
    ws.panes.pane_mut(target).jumplist.push(entry, buffers);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer_registry::BufferRegistry;
    use std::path::Path;
    use stoat_text::{Bias, SelectionGoal};

    /// A single-cursor entry at `offset` in `buffer_id`, resolved against
    /// `buffers` so the anchor tracks that buffer.
    fn entry(buffers: &BufferRegistry, buffer_id: BufferId, offset: usize) -> JumpEntry {
        let buffer = buffers.get(buffer_id).expect("buffer open");
        let guard = buffer.read().expect("buffer readable");
        let anchor = guard.anchor_at(offset, Bias::Right);
        JumpEntry {
            buffer_id,
            selections: vec![Selection {
                id: 0,
                start: anchor,
                end: anchor,
                reversed: false,
                goal: SelectionGoal::None,
            }],
            view: JumpView::File,
            file_screen_row: None,
        }
    }

    fn one_buffer() -> (BufferRegistry, BufferId) {
        let mut buffers = BufferRegistry::new();
        let (id, _) = buffers.open(Path::new("/a.rs"), "0123456789abcdefghij");
        (buffers, id)
    }

    fn offsets(list: &JumpList, buffers: &BufferRegistry) -> Vec<usize> {
        list.entries()
            .iter()
            .map(|e| resolved_shape(e, buffers).unwrap()[0].0)
            .collect()
    }

    /// Each entry's view and plain file row, in list order.
    fn rows(list: &JumpList) -> Vec<(JumpView, Option<u32>)> {
        list.entries()
            .iter()
            .map(|e| (e.view, e.file_screen_row))
            .collect()
    }

    #[test]
    fn push_records_and_truncates_forward_history() {
        let (buffers, id) = one_buffer();
        let mut jl = JumpList::default();
        jl.push(entry(&buffers, id, 1), &buffers);
        jl.push(entry(&buffers, id, 2), &buffers);
        jl.push(entry(&buffers, id, 3), &buffers);
        // Walk back two, then a fresh push drops the forward tail.
        jl.backward(entry(&buffers, id, 9), &buffers, 2);
        jl.push(entry(&buffers, id, 7), &buffers);
        assert_eq!(offsets(&jl, &buffers), vec![1, 7]);
    }

    #[test]
    fn push_dedups_adjacent_same_shape() {
        let (buffers, id) = one_buffer();
        let mut jl = JumpList::default();
        jl.push(entry(&buffers, id, 4), &buffers);
        jl.push(entry(&buffers, id, 4), &buffers);
        assert_eq!(offsets(&jl, &buffers), vec![4]);
    }

    #[test]
    fn generation_counts_pushes_and_skips_dedup() {
        let (buffers, id) = one_buffer();
        let mut jl = JumpList::default();
        jl.push(entry(&buffers, id, 1), &buffers);
        jl.push(entry(&buffers, id, 2), &buffers);
        jl.push(entry(&buffers, id, 2), &buffers);
        let after_pushes = jl.generation();

        // A step back from the tip records the live position first.
        jl.backward(entry(&buffers, id, 7), &buffers, 1);
        assert_eq!(
            (after_pushes, jl.generation()),
            (2, 3),
            "the duplicate does not count, the live record at the tip does",
        );
    }

    #[test]
    fn push_caps_at_capacity_dropping_from_front() {
        let (buffers, id) = one_buffer();
        let mut jl = JumpList::default();
        for i in 0..JUMP_LIST_CAPACITY + 5 {
            jl.push(entry(&buffers, id, i % 20), &buffers);
        }
        assert_eq!(jl.entries().len(), JUMP_LIST_CAPACITY);
    }

    #[test]
    fn backward_at_tip_records_live_so_forward_returns() {
        let (buffers, id) = one_buffer();
        let mut jl = JumpList::default();
        jl.push(entry(&buffers, id, 2), &buffers);
        jl.push(entry(&buffers, id, 5), &buffers);
        // From live=8 (the tip), backward lands on 5 and records 8.
        let back = jl.backward(entry(&buffers, id, 8), &buffers, 1).unwrap();
        assert_eq!(resolved_shape(back, &buffers).unwrap()[0].0, 5);
        // Forward returns to the recorded live position.
        let fwd = jl.forward(&entry(&buffers, id, 5), &buffers, 1).unwrap();
        assert_eq!(resolved_shape(fwd, &buffers).unwrap()[0].0, 8);
    }

    #[test]
    fn backward_self_skips_the_just_recorded_position() {
        let (buffers, id) = one_buffer();
        let mut jl = JumpList::default();
        jl.push(entry(&buffers, id, 2), &buffers);
        jl.push(entry(&buffers, id, 6), &buffers);
        // live == back (6): backward skips the duplicate and lands on 2.
        let back = jl.backward(entry(&buffers, id, 6), &buffers, 1).unwrap();
        assert_eq!(resolved_shape(back, &buffers).unwrap()[0].0, 2);
    }

    #[test]
    fn forward_is_all_or_nothing() {
        let (buffers, id) = one_buffer();
        let mut jl = JumpList::default();
        jl.push(entry(&buffers, id, 1), &buffers);
        jl.push(entry(&buffers, id, 2), &buffers);
        // Backward at the tip records live=9 and lands on the oldest entry, so
        // the list is [1, 2, 9] with the cursor at 0.
        jl.backward(entry(&buffers, id, 9), &buffers, 2);
        // A forward past the newest entry moves nothing.
        let live = entry(&buffers, id, 1);
        assert!(jl.forward(&live, &buffers, 3).is_none());
        assert_eq!(
            jl.forward(&live, &buffers, 1)
                .map(|e| resolved_shape(e, &buffers).unwrap()[0].0),
            Some(2)
        );
    }

    #[test]
    fn remove_buffer_drops_matching_entries() {
        let mut buffers = BufferRegistry::new();
        let (a, _) = buffers.open(Path::new("/a.rs"), "aaaaaaaa");
        let (b, _) = buffers.open(Path::new("/b.rs"), "bbbbbbbb");
        let mut jl = JumpList::default();
        jl.push(entry(&buffers, a, 1), &buffers);
        jl.push(entry(&buffers, b, 2), &buffers);
        jl.push(entry(&buffers, a, 3), &buffers);
        jl.remove_buffer(a);
        assert_eq!(jl.entries().len(), 1);
        assert_eq!(jl.entries()[0].buffer_id, b);
    }

    /// A push at the back entry's offsets from another view records a second
    /// entry, and one that differs from the back entry in its screen row alone
    /// dedups, the back entry taking the newer row.
    #[test]
    fn a_push_dedups_by_view_kind_and_not_by_screen_row() {
        let (buffers, id) = one_buffer();
        let taken_in = |view| JumpEntry {
            view,
            ..entry(&buffers, id, 4)
        };
        let mut jl = JumpList::default();
        jl.push(taken_in(JumpView::File), &buffers);
        jl.push(
            taken_in(JumpView::Changes {
                screen_row: Some(2),
            }),
            &buffers,
        );
        jl.push(
            taken_in(JumpView::Changes {
                screen_row: Some(5),
            }),
            &buffers,
        );
        let views: Vec<JumpView> = jl.entries().iter().map(|entry| entry.view).collect();

        assert_eq!(
            views,
            [
                JumpView::File,
                JumpView::Changes {
                    screen_row: Some(5)
                }
            ],
        );
    }

    /// The self-skip passes only an entry of the live view, so a walk back from
    /// another view at the back entry's offsets lands on that entry.
    #[test]
    fn backward_lands_on_an_entry_of_another_view_at_the_live_offsets() {
        let (buffers, id) = one_buffer();
        let mut jl = JumpList::default();
        jl.push(entry(&buffers, id, 2), &buffers);
        jl.push(entry(&buffers, id, 6), &buffers);
        let live = JumpEntry {
            view: JumpView::Diff {
                screen_row: Some(1),
            },
            ..entry(&buffers, id, 6)
        };
        let back = jl.backward(live, &buffers, 1).expect("an entry to land on");

        assert_eq!(
            (resolved_shape(back, &buffers), back.view),
            (Some(vec![(6, 6, false)]), JumpView::File),
        );
    }

    /// A push of the back entry's shape gives the back entry its plain file
    /// row in place of a second entry, and counts as no push.
    #[test]
    fn a_push_of_the_back_entrys_shape_takes_its_row() {
        let (buffers, id) = one_buffer();
        let at_row = |row| JumpEntry {
            file_screen_row: Some(row),
            ..entry(&buffers, id, 4)
        };
        let mut jl = JumpList::default();
        jl.push(at_row(6), &buffers);
        let generation = jl.generation();
        jl.push(at_row(3), &buffers);

        assert_eq!(
            (rows(&jl), jl.generation()),
            (vec![(JumpView::File, Some(3))], generation),
        );
    }

    /// A walk from the middle of the list gives the entry it leaves the rows
    /// of a live position at that entry, backward and forward, and leaves the
    /// entry alone when the live position is elsewhere.
    #[test]
    fn a_walk_gives_the_entry_it_leaves_the_live_rows() {
        let (buffers, id) = one_buffer();
        let at_row = |offset, row| JumpEntry {
            file_screen_row: Some(row),
            ..entry(&buffers, id, offset)
        };
        let mut jl = JumpList::default();
        jl.push(at_row(2, 1), &buffers);
        jl.push(at_row(6, 2), &buffers);
        jl.backward(at_row(9, 3), &buffers, 1);
        jl.backward(at_row(6, 4), &buffers, 1);
        jl.forward(&at_row(2, 5), &buffers, 1);
        jl.forward(&at_row(7, 6), &buffers, 1);

        let file = |row| (JumpView::File, Some(row));
        assert_eq!(
            (rows(&jl), jl.cursor()),
            (vec![file(5), file(4), file(3)], 2),
        );
    }

    /// A walk back from a diff entry gives it the diff view's live row.
    #[test]
    fn a_walk_from_a_diff_entry_gives_it_the_live_diff_row() {
        let (buffers, id) = one_buffer();
        let diff_at = |offset, row| JumpEntry {
            view: JumpView::Diff {
                screen_row: Some(row),
            },
            ..entry(&buffers, id, offset)
        };
        let mut jl = JumpList::default();
        jl.push(entry(&buffers, id, 2), &buffers);
        jl.push(diff_at(6, 7), &buffers);
        jl.backward(entry(&buffers, id, 9), &buffers, 1);
        jl.backward(diff_at(6, 2), &buffers, 1);

        assert_eq!(
            rows(&jl),
            [
                (JumpView::File, None),
                (
                    JumpView::Diff {
                        screen_row: Some(2)
                    },
                    None
                ),
                (JumpView::File, None),
            ],
        );
    }

    /// A session saved before entries recorded their view loads each entry as
    /// one taken in a plain file.
    #[test]
    fn an_entry_saved_without_its_view_loads_as_a_file_jump() {
        let (buffers, id) = one_buffer();
        let saved = ron::to_string(&entry(&buffers, id, 3)).expect("the entry serializes");
        let older = saved.replace(",view:File", "");
        let loaded: JumpEntry = ron::from_str(&older).expect("the entry deserializes");

        assert_eq!(
            (
                older == saved,
                loaded.view,
                resolved_shape(&loaded, &buffers)
            ),
            (false, JumpView::File, Some(vec![(3, 3, false)])),
        );
    }
}
