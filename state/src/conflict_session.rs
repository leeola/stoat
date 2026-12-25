use crate::{
    app::Stoat,
    buffer_registry::BufferRegistry,
    diff_changes,
    display_map::DisplaySnapshot,
    editor_state::EditorId,
    host::git::{GitRepo, MergeState},
    jumplist::JumpEntry,
    merge_view::{AlignRow, ChunkState, MergeDoc, RowPick, Side},
    multi_buffer::{MultiBuffer, MultiBufferSnapshot},
    pane::{Pane, PaneId, PaneTree, View},
    view_lifecycle::{self, EditorDisposal},
    workspace::{Workspace, WorkspaceId, diff},
};
use ratatui::layout::Rect;
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    mem,
    ops::Range,
    path::PathBuf,
    sync::{Arc, mpsc},
};
use stoat_action::ActionKind;
use stoat_scheduler::{Executor, Task};
use stoat_text::{Anchor, BufferId, LineEnding, Point};

/// A live three-way conflict resolution across a repository's conflicted files.
///
/// Owns the swapped-in center editor and the original editor displaced from the
/// pane, so closing the view restores the plain file. Held as
/// [`crate::workspace::Workspace::conflict`] while the `:conflict` view is open.
pub struct ConflictSession {
    /// The repository the open discovered, held so an apply marks a file
    /// resolved without rediscovering it per press.
    pub repo: Arc<dyn GitRepo>,
    /// Every conflicted path in the repository whose stages the open read, in
    /// discovery order.
    pub files: Vec<PathBuf>,
    /// Whether the conflicts come from a merge in progress, as the open read
    /// the repository.
    ///
    /// Read once, since a merge ends through its abort or its commit, and both
    /// close the view.
    pub merging: bool,
    /// Index into [`Self::files`] of the file currently shown.
    pub current: usize,
    /// Resolve state of the file currently shown.
    pub file: FileResolveState,
    /// The editor displaced from the focused pane when the view opened,
    /// restored there on close.
    pub saved_editor: EditorId,
    /// Arms the two-press guard that protects a hand-edited chunk from being
    /// silently overwritten by a whole-side pick.
    ///
    /// A pick over a chunk whose current text matches no pick (a
    /// [`crate::merge_view::ChunkState::Manual`] region) sets this to that
    /// chunk and the pick's action, then warns instead of editing. An
    /// immediate repeat of the identical pick clears it and overwrites. Any
    /// different pick re-arms for the new target.
    pub pending_clobber: Option<(usize, ActionKind)>,
    /// The chunk whose chip shows its three pick buttons, until a pick, a
    /// press elsewhere, or a key closes them.
    ///
    /// The shown file's [`ConflictViewState::chip_menu`] mirrors it, so the
    /// painter and a pool page draw the buttons.
    pub chip_menu: Option<usize>,
    /// In-progress resolve state of files visited and stepped away from, keyed
    /// by their index in [`Self::files`].
    ///
    /// Stepping to another file parks the outgoing [`Self::file`] here rather
    /// than rebuilding it, so returning restores its picks and scratch buffer.
    /// Each parked entry keeps its center editor and buffer alive until the view
    /// closes.
    pub parked: HashMap<usize, FileResolveState>,
    /// Indices in [`Self::files`] whose resolution has been written and marked
    /// resolved in the index.
    ///
    /// Apply records the current file here, then advances to the next index not
    /// in this set, closing the view once every file is applied.
    pub applied: HashSet<usize>,
}

impl ConflictSession {
    /// The index in [`Self::files`] of the file whose merged text is in
    /// `buffer`.
    pub fn file_of(&self, buffer: BufferId) -> Option<usize> {
        if self.file.buffer_id == buffer {
            return Some(self.current);
        }
        self.parked
            .iter()
            .find_map(|(&index, file)| (file.buffer_id == buffer).then_some(index))
    }
}

/// The in-progress resolution of one conflicted file.
pub struct FileResolveState {
    /// Absolute path of the conflicted file.
    pub path: PathBuf,
    /// The three-way merge of the file's index stages.
    pub doc: MergeDoc,
    /// Per-chunk row picks, one entry per chunk sized to its row count.
    pub picks: Vec<Vec<RowPick>>,
    /// Start and end anchors of each chunk's region in the center buffer.
    pub chunk_anchors: Vec<(Anchor, Anchor)>,
    /// The center (result) buffer holding the editable merged text.
    pub buffer_id: BufferId,
    /// The center editor swapped into the pane.
    pub editor_id: EditorId,
    /// The chunks still on their markers, with the buffer version they were
    /// counted at, so a frame counts a file again only after its text moved.
    pub open_chunks: Cell<Option<(u64, usize)>>,
}

/// Per-editor render cache for the three-column conflict view.
///
/// Cloned from the session onto the swapped-in editor at open, so the renderer,
/// which receives the focused editor alone, builds its column display list
/// from `doc` each frame. Refreshed alongside the session when a pick
/// reassembles a region.
#[derive(Clone)]
pub struct ConflictViewState {
    pub doc: MergeDoc,
    /// Start/end anchors of each chunk's center region, so the renderer can
    /// resolve the current row span of a chunk (which shrinks when a pick
    /// reassembles the region) and align the side columns to it.
    pub(crate) chunk_anchors: Vec<(Anchor, Anchor)>,
    /// Per-chunk row picks mirrored from the session, so the renderer can
    /// derive each chunk's resolution state against its live region text and
    /// paint the matching gutter glyph.
    pub picks: Vec<Vec<RowPick>>,
    /// The file's path from the repository's root, which the File Header
    /// names.
    pub rel_path: String,
    /// The lines theirs adds and removes against ours, which the File Header
    /// counts.
    ///
    /// Counted once, since the merge document never changes and the painter
    /// runs every frame.
    pub line_counts: (u32, u32),
    /// The names the MergeGrid header gives the two sides.
    pub labels: ConflictLabels,
    /// The chunk whose chip shows its pick buttons, as
    /// [`ConflictSession::chip_menu`] holds it while this file is shown.
    pub chip_menu: Option<usize>,
    /// Layout and chunk classification derived from the center buffer, rebuilt
    /// only when that buffer or [`Self::picks`] changes. See [`Self::derived`].
    derived: Option<ConflictDerived>,
}

/// Everything the three-column painter needs that falls out of the center
/// buffer's current contents rather than being stored.
///
/// Deriving it costs four anchor resolutions and a whole-region `String` per
/// chunk, for every chunk in the file rather than just the visible ones, so it
/// is far too expensive to repeat per frame. `buffer_version` keys the cache to
/// the snapshot it was built from, which keeps the derived-never-stored
/// guarantee intact. A classification can never outlive the text that produced
/// it, so an edit or undo cannot leave a gutter glyph disagreeing with the
/// lines beside it.
#[derive(Clone)]
pub struct ConflictDerived {
    buffer_version: u64,
    pub states: Vec<ChunkState>,
    pub plan: Vec<AlignRow>,
}

impl ConflictViewState {
    pub fn new(
        doc: MergeDoc,
        chunk_anchors: Vec<(Anchor, Anchor)>,
        picks: Vec<Vec<RowPick>>,
        rel_path: String,
        labels: ConflictLabels,
    ) -> Self {
        Self {
            line_counts: doc.line_counts(),
            doc,
            chunk_anchors,
            picks,
            rel_path,
            labels,
            chip_menu: None,
            derived: None,
        }
    }

    /// The index of the chunk whose center region holds byte `offset` of the
    /// merged buffer `buffer`, or `None` for an offset outside every chunk.
    pub(crate) fn chunk_at(&self, buffer: &MultiBufferSnapshot, offset: usize) -> Option<usize> {
        chunk_holding(&self.chunk_anchors, buffer, offset)
    }

    /// The merge doc paired with its derived layout for `snapshot`, rebuilding
    /// the layout only when the center buffer has changed since the last call.
    ///
    /// The doc rides along because every consumer needs both and the rebuild
    /// takes `&mut self`, so handing them back together is what lets a caller
    /// hold the two at once.
    ///
    /// A pick can rewrite a region to the same text it already held, leaving the
    /// version untouched, so the pick site clears the cache outright rather than
    /// relying on the version to notice.
    pub fn derived(&mut self, snapshot: &DisplaySnapshot) -> (&MergeDoc, &ConflictDerived) {
        let version = snapshot.buffer_snapshot().version();
        if self
            .derived
            .as_ref()
            .is_none_or(|d| d.buffer_version != version)
        {
            let states = chunk_states(snapshot, &self.doc, &self.chunk_anchors, &self.picks);
            let plan = self
                .doc
                .align(&chunk_center_rows(snapshot, &self.chunk_anchors));
            self.derived = Some(ConflictDerived {
                buffer_version: version,
                states,
                plan,
            });
        }
        (&self.doc, self.derived.as_ref().expect("just populated"))
    }

    /// The document and its layout, when the layout is already current for
    /// `snapshot`.
    ///
    /// For a reader holding the state by shared reference. A pooled page fill
    /// shares it with the editor rather than owning a copy, and the live paint
    /// of the same frame has already built the layout it wants.
    pub fn derived_current(
        &self,
        snapshot: &DisplaySnapshot,
    ) -> Option<(&MergeDoc, &ConflictDerived)> {
        let version = snapshot.buffer_snapshot().version();
        let derived = self
            .derived
            .as_ref()
            .filter(|d| d.buffer_version == version)?;
        Some((&self.doc, derived))
    }

    /// Drop the derived layout so the next paint rebuilds it.
    pub fn invalidate_derived(&mut self) {
        self.derived = None;
    }
}

/// The names the conflict view gives the two sides of the merge.
///
/// Read once when the view opens, since a merge keeps both sides fixed until
/// it ends, and every file of the session shares them. Index conflicts with no
/// merge in progress, as a cherry-pick or a stash pop leaves them, have no
/// merge head, so theirs reads `theirs`, the side git's markers name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictLabels {
    /// The branch HEAD is on, `None` for a detached HEAD.
    ours_branch: Option<String>,
    /// The branch at the merge head, as [`MergeState::head_name`] reads it.
    /// `None` with no merge or no branch at its head.
    theirs_name: Option<String>,
    /// The merge head's short sha, `None` with no merge.
    theirs_sha: Option<String>,
}

impl ConflictLabels {
    /// The labels for a repository whose HEAD is on `head_branch`, mid-merge of
    /// `merge` when one is in progress.
    pub fn new(head_branch: Option<String>, merge: Option<&MergeState>) -> Self {
        Self {
            ours_branch: head_branch,
            theirs_name: merge.and_then(|merge| merge.head_name.clone()),
            theirs_sha: merge.map(|merge| diff::short_sha(&merge.head_sha)),
        }
    }

    /// Ours as the MergeGrid's header names it, `HEAD · {branch}`, or `HEAD`
    /// alone on a detached HEAD.
    pub fn ours_label(&self) -> String {
        match &self.ours_branch {
            Some(branch) => format!("HEAD \u{b7} {branch}"),
            None => self.ours_short().to_string(),
        }
    }

    /// Theirs as the MergeGrid's header names it, `{branch} · {sha}`, or the
    /// short form when no branch is at the merge head or no merge is in
    /// progress.
    pub fn theirs_label(&self) -> String {
        match (&self.theirs_name, &self.theirs_sha) {
            (Some(name), Some(sha)) => format!("{name} \u{b7} {sha}"),
            _ => self.theirs_short().to_string(),
        }
    }

    /// Ours in one word, HEAD's branch or `HEAD` on a detached HEAD.
    pub fn ours_short(&self) -> &str {
        self.ours_branch.as_deref().unwrap_or("HEAD")
    }

    /// Theirs in one word, the merge head's branch, else its short sha, else
    /// `theirs` with no merge.
    pub fn theirs_short(&self) -> &str {
        self.theirs_name
            .as_deref()
            .or(self.theirs_sha.as_deref())
            .unwrap_or("theirs")
    }
}

/// Where the focused conflict view's cursor stands among its file's chunks,
/// where its file stands among the session's files, and how many chunks stay
/// on their markers.
///
/// The status row and the hints footer read it, as they read a diff view's
/// [`HunkPosition`](crate::workspace::diff::HunkPosition).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConflictPosition {
    /// `merge` during a merge, `rebase` during a rebase, and `conflict` for
    /// conflicts with neither behind them.
    pub operation: &'static str,
    /// The 1-based chunk the cursor stands in, or `None` outside every chunk.
    pub chunk_at: Option<usize>,
    pub chunk_total: usize,
    /// The 1-based place of the shown file in the session's file list.
    pub file_at: usize,
    /// The conflicted files the session lists.
    pub file_total: usize,
    /// The shown file's chunks still on their markers.
    pub file_open: usize,
    /// The chunks still on their markers in every file of the session.
    pub chunks_open: usize,
    /// The files of the session that hold a chunk still on its markers.
    pub files_open: usize,
}

/// What a frame hands the conflict view's painter beside the editor's own
/// state.
///
/// The painter receives the editor alone, so the frame writes the session's
/// position on the shown file's center editor before the panes paint.
#[derive(Clone, Copy, Debug, Default)]
pub struct ConflictFrame {
    /// The position the frame read, `None` when the focused pane shows no
    /// conflict view.
    pub position: Option<ConflictPosition>,
    /// The open chunk's side the pointer rests over, as the last motion event
    /// found it.
    pub hover: Option<ConflictHover>,
}

/// A conflicted file's three-way alignment, once the worker has produced it.
///
/// The fields beside the document ride back with the answer, so the landing
/// reads none of them a second time.
pub struct ConflictDoc {
    pub doc: MergeDoc,
    /// The terminator the conflicted file uses, read from its stages before
    /// they were normalized away.
    pub ending: LineEnding,
    pub path: PathBuf,
}

/// The pane state an open's press saw, which its landing needs to install the
/// session and swap the center editor into the pane.
///
/// It travels with the worker's answer, because there is no session to hold it
/// yet.
pub struct ConflictIntent {
    pub git_root: PathBuf,
    pub workspace: WorkspaceId,
    pub saved_editor: EditorId,
    pub origin: Option<JumpEntry>,
}

/// The repository an open discovered, with every conflicted path whose stages
/// it read, the names of the sides it merges, and whether a merge is in
/// progress.
pub struct FoundConflicts {
    pub repo: Arc<dyn GitRepo>,
    pub files: Vec<PathBuf>,
    pub merging: bool,
    pub labels: ConflictLabels,
}

/// What an open's worker read and aligned.
pub struct ConflictLoad {
    /// The discovery the landing makes the session.
    pub found: FoundConflicts,
    /// The alignment of each path of [`FoundConflicts::files`], in its order.
    pub docs: Vec<ConflictDoc>,
    /// The place in `docs` of the file the focused buffer shows, or 0.
    pub current: usize,
}

/// An open whose conflicted files have not landed their alignment yet.
///
/// Held on [`Stoat`] between the press that armed it and the
/// `pump_conflict_file` that applies it.
///
/// [`Stoat`]: crate::app::Stoat
pub struct PendingConflictFile {
    pub rx: mpsc::Receiver<Result<ConflictLoad, &'static str>>,
    pub _task: Task<()>,
    pub intent: ConflictIntent,
}

/// Where the MergeGrid's columns, rows, and chips fell in the frame that
/// painted it, in the frame's absolute cells.
///
/// The paint records it on the editor, so a reader outside the painter places
/// itself against the columns the frame drew rather than laying out columns
/// of its own. The status row splits its runs at the merged column's edges,
/// and a press finds the chip or the pick button under it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictLayout {
    pub ours: Range<u16>,
    pub merged: Range<u16>,
    pub theirs: Range<u16>,
    /// The rows under the header, across all three columns.
    pub body: Rect,
    /// The cells of each chunk's chip on screen, with the chunk it names.
    pub chips: Vec<(Rect, usize)>,
    /// The cells of each pick button of the open chip menu, with the pick it
    /// takes.
    pub buttons: Vec<(Rect, ActionKind)>,
}

/// The open chunk's side the pointer rests over, which the MergeGrid rings and
/// names the pick of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConflictHover {
    pub chunk: usize,
    pub side: Side,
    /// The merge row of the one line an Alt press takes, set while Alt is
    /// held. `None` rings the whole side, which a plain press takes.
    pub merge_row: Option<usize>,
}

/// Show the session's file at `target`, with its cursor where the reader left
/// it.
///
/// The open aligns every file of the session and parks each one it does not
/// show, so the file shows at once. The outgoing file parks in its turn, which
/// keeps its picks and its buffer for a later return. The file takes the
/// outgoing one's place in whichever tab or window the view is, and the focus
/// stays.
///
/// The open chip menu, an armed overwrite, and the hover go, since each belongs
/// to a chunk of the outgoing file.
///
/// Returns `false` and changes nothing unless a file is parked at `target`, so
/// for the file the view shows and for an index out of range.
pub fn show_file(stoat: &mut Stoat, workspace: WorkspaceId, target: usize) -> bool {
    let ws = &mut stoat.workspaces[workspace];
    let Some(session) = ws.conflict.as_mut() else {
        return false;
    };
    let Some(file) = session.parked.remove(&target) else {
        return false;
    };

    let next = file.editor_id;
    let outgoing = mem::replace(&mut session.file, file);
    let column = outgoing.editor_id;
    session.parked.insert(session.current, outgoing);
    session.current = target;
    session.pending_clobber = None;

    replace_column(ws, column, next);
    set_chip_menu(ws, None);
    stoat.conflict_hover = None;
    true
}

/// Turn the conflict view to the file whose merged text is in `buffer`, as
/// [`show_file`] does, and bring the view forward, as [`reveal_conflict_view`]
/// does.
///
/// The view of a workspace that is not the active one turns where it is and
/// takes no focus.
///
/// Returns `false` and changes nothing when `buffer` belongs to no file of the
/// session.
pub(crate) fn show_file_of(stoat: &mut Stoat, workspace: WorkspaceId, buffer: BufferId) -> bool {
    let session = stoat.workspaces[workspace].conflict.as_ref();
    let Some(target) = session.and_then(|session| session.file_of(buffer)) else {
        return false;
    };
    if workspace == stoat.active_workspace {
        reveal_conflict_view(stoat);
    }
    show_file(stoat, workspace, target);
    true
}

/// Focus the conflict view of the active workspace, in whichever tab or window
/// it is, and bring it to the front of its pane.
///
/// A shell in front steps behind the view, as it does behind a file that opens
/// from it, so the terminal command returns to the shell. A commits list closes.
/// Any other view gives way as it does to a file that opens over it, so a
/// changes view parks its stack.
///
/// A view that was covered comes back in normal mode, since the chord that
/// opened its cover can leave a mode on it.
pub fn reveal_conflict_view(stoat: &mut Stoat) {
    let ws = stoat.active_workspace();
    let Some(column) = ws.conflict.as_ref().map(|session| session.file.editor_id) else {
        return;
    };
    let view = View::Editor(column);
    let Some(at) = ws.pane_location(|pane| holds(ws, pane, &view)) else {
        return;
    };
    stoat.reveal_location(at);

    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let pane = ws.panes.focus();
    if ws.panes.pane(pane).view == view {
        return;
    }

    while ws.panes.pane(pane).view != view && holds(ws, ws.panes.pane(pane), &view) {
        uncover(ws, &executor, pane);
    }
    if let Some(editor) = ws.editors.get_mut(column) {
        editor.mode = "normal".to_string();
        editor.pinned = false;
    }
}

/// Whether `pane` holds `column`, in front or behind what covers it.
fn holds(ws: &Workspace, pane: &Pane, column: &View) -> bool {
    leads_to(ws, &pane.view, column)
        || pane
            .prev_view
            .as_ref()
            .is_some_and(|view| leads_to(ws, view, column))
}

/// Whether `view` is `column`, or a commits list or a changes view with
/// `column` somewhere beneath it.
fn leads_to(ws: &Workspace, view: &View, column: &View) -> bool {
    let covered = match view {
        View::Commits(id) => ws
            .commit_lists
            .get(*id)
            .and_then(|list| list.covered.as_ref()),
        View::DiffChanges(id) => ws
            .diff_changes_views
            .get(*id)
            .and_then(|state| state.covered.as_ref()),
        _ => None,
    };
    view == column || covered.is_some_and(|view| leads_to(ws, view, column))
}

/// Take the front view of pane `id` off and show the view beneath it.
///
/// That is the view a commits list or a changes view covers, or else the one
/// the pane keeps behind its front. A shell takes the place of the kept one. A
/// front view whose state is gone comes off too, so repeated calls get to the
/// bottom.
fn uncover(ws: &mut Workspace, executor: &Executor, id: PaneId) {
    let front = ws.panes.pane(id).view.clone();
    let covered = match front {
        View::DiffChanges(changes) if ws.diff_changes_views.contains_key(changes) => {
            diff_changes::close_diff_changes_for_open(ws, executor, id);
            return;
        },
        View::Commits(list) => ws.commit_lists.remove(list).and_then(|list| list.covered),
        _ => None,
    };

    // A covered shell that has exited leaves nothing to show there.
    let covered = covered.filter(|view| view_lifecycle::view_is_live(ws, Some(view)));
    let pane = ws.panes.pane_mut(id);
    let Some(beneath) = covered.or_else(|| pane.prev_view.take()) else {
        return;
    };
    pane.view = beneath;
    pane.diff_mode = false;

    match front {
        View::Agent(_) | View::Terminal(_) => pane.prev_view = Some(front),
        front if ws.view_location(&front).is_none() => {
            view_lifecycle::dispose_view(ws, executor, front, EditorDisposal::GcIfUnreferenced)
        },
        _ => {},
    }
}

/// Show chunk `menu`'s pick buttons in place of its chip, or close them with
/// `None`.
///
/// The session holds the menu, and the shown file's view state mirrors it, so
/// the painter and a pool page draw what the session holds. A value the view
/// state already holds leaves it as it is, so a shared state takes no copy.
pub fn set_chip_menu(ws: &mut Workspace, menu: Option<usize>) {
    let Some(session) = ws.conflict.as_mut() else {
        return;
    };
    session.chip_menu = menu;

    if let Some(view) = ws
        .editors
        .get_mut(session.file.editor_id)
        .and_then(|editor| editor.conflict_view.as_mut())
        .filter(|view| view.chip_menu != menu)
    {
        Arc::make_mut(view).chip_menu = menu;
    }
}

/// Close the conflict view and put back the editor it displaced, in whichever
/// tab or window the view is.
///
/// The session ends, and the picks that no apply wrote go with it. The view's
/// pane gives back the width it took over its tab. A view that waits behind a
/// shell or a commits list closes there, and what covers it stays in front.
pub fn close_conflict_view(ws: &mut Workspace) {
    let Some(session) = ws.conflict.take() else {
        return;
    };

    let held = replace_column(ws, session.file.editor_id, session.saved_editor);
    if let Some((tree, pane)) = held
        && tree.widened() == Some(pane)
    {
        tree.unwiden();
    }

    release_files(ws, &session);
}

/// Close the conflict view as [`close_conflict_view`] does when `pane` shows
/// it, and return whether it closed.
///
/// A view that a shell or a commits list covers in `pane` stays.
pub fn close_conflict_view_in(ws: &mut Workspace, pane: PaneId) -> bool {
    let shown = &ws.panes.pane(pane).view;
    let in_pane = ws
        .conflict
        .as_ref()
        .is_some_and(|session| *shown == View::Editor(session.file.editor_id));

    if in_pane {
        close_conflict_view(ws);
    }
    in_pane
}

/// End the session whose merged column is the editor `column`, and return the
/// editor that the conflict view displaced.
///
/// This is for a column that leaves the screen with its pane, or that another
/// view replaces. The picks that no apply wrote go with the session. No pane
/// changes, and the displaced editor is the caller's to release.
///
/// Returns `None` and changes nothing when no session shows `column`.
pub(crate) fn end_session_of(ws: &mut Workspace, column: EditorId) -> Option<EditorId> {
    let session = ws
        .conflict
        .take_if(|session| session.file.editor_id == column)?;

    release_files(ws, &session);
    Some(session.saved_editor)
}

/// Release the editor and the buffer of every file of `session`, which has
/// left `ws`.
///
/// The places in those buffers leave the jumplist of every pane too, since a
/// walk onto a buffer that is gone goes nowhere.
fn release_files(ws: &mut Workspace, session: &ConflictSession) {
    for file in session.parked.values().chain([&session.file]) {
        ws.editors.remove(file.editor_id);
        ws.buffers.remove(file.buffer_id);

        for tree in ws.pane_trees_mut() {
            for pane in tree.shown_pane_ids() {
                tree.pane_mut(pane).forget_buffer(file.buffer_id);
            }
        }
    }
}

/// Put editor `next` in the place of `column`, the merged column the conflict
/// view shows, in whichever tab or window it is.
///
/// A shell or a commits list in front of the column stays in front of `next`.
///
/// Returns the pane that held the column, with its layout. A column that a
/// commits list covers returns `None`, since the width of that pane is the
/// list's own, and so does a column that no pane holds.
fn replace_column(
    ws: &mut Workspace,
    column: EditorId,
    next: EditorId,
) -> Option<(&mut PaneTree, PaneId)> {
    let column = View::Editor(column);

    let covered = ws
        .commit_lists
        .values_mut()
        .find_map(|list| list.covered.as_mut().filter(|view| **view == column));
    if let Some(view) = covered {
        *view = View::Editor(next);
        return None;
    }

    ws.pane_trees_mut().find_map(|tree| {
        let (id, _) = tree
            .shown_panes()
            .find(|(_, pane)| pane.view == column || pane.prev_view.as_ref() == Some(&column))?;

        let pane = tree.pane_mut(id);
        let view = match pane.view == column {
            true => &mut pane.view,
            false => pane.prev_view.as_mut()?,
        };
        *view = View::Editor(next);
        Some((tree, id))
    })
}

/// The focused conflict view's [`ConflictPosition`], or `None` when the focused
/// pane shows no conflict view.
///
/// The cursor is the newest selection's start, the place the chunk keys read,
/// so the chunk the position names is the chunk a pick acts on. The open
/// counts read each file's held count, as [`open_chunks`] keeps it.
pub fn conflict_position(ws: &Workspace) -> Option<ConflictPosition> {
    let session = ws.conflict.as_ref()?;
    let (editor_id, buffer_id) = ws.focused_editor()?;
    let editor = ws.editors.get(editor_id)?;
    let state = editor.conflict_view.as_ref()?;

    let buffer = MultiBuffer::singleton(ws.buffers.get(buffer_id)?).snapshot();
    let cursor = buffer.resolve_anchor(&editor.selections.newest_anchor().start);
    let operation = match (session.merging, ws.rebase_active.is_some()) {
        (true, _) => "merge",
        (false, true) => "rebase",
        (false, false) => "conflict",
    };

    let file_open = open_chunks(&session.file, &ws.buffers);
    let (chunks_open, files_open) = session
        .parked
        .values()
        .map(|file| open_chunks(file, &ws.buffers))
        .chain([file_open])
        .fold((0, 0), |(chunks, files), open| {
            (chunks + open, files + usize::from(open > 0))
        });

    Some(ConflictPosition {
        operation,
        chunk_at: state.chunk_at(&buffer, cursor).map(|index| index + 1),
        chunk_total: state.doc.chunks.len(),
        file_at: session.current + 1,
        file_total: session.files.len(),
        file_open,
        chunks_open,
        files_open,
    })
}

/// The chunks of `file` whose center region still holds its conflict markers.
///
/// Picks and hand edits both take a chunk off the count. The count holds
/// against the center buffer's version, so a later call counts again only
/// after the text moved. A file whose buffer is gone counts none.
pub fn open_chunks(file: &FileResolveState, buffers: &BufferRegistry) -> usize {
    let Some(buffer) = buffers.get(file.buffer_id) else {
        return 0;
    };
    let buffer = MultiBuffer::singleton(buffer);
    let version = buffer.buffer_version();
    if let Some((held, count)) = file.open_chunks.get()
        && held == version
    {
        return count;
    }

    let snapshot = buffer.snapshot();
    let rope = snapshot.rope();
    let count = file
        .chunk_anchors
        .iter()
        .zip(&file.doc.chunks)
        .zip(&file.picks)
        .filter(|(((start, end), chunk), picks)| {
            let region: String = rope
                .chunks_in_range(snapshot.resolve_anchor(start)..snapshot.resolve_anchor(end))
                .collect();
            chunk.classify(&file.doc.rows, picks, &region) == ChunkState::Unresolved
        })
        .count();
    file.open_chunks.set(Some((version, count)));
    count
}

/// The display rows of each open chunk's center region in the merged column
/// that `snapshot` shows, in chunk order.
///
/// A chunk is open while its region still holds its conflict markers, as
/// [`open_chunks`] counts it, so a pick or a hand edit takes its rows off. The
/// conflict view's strip marks these rows.
pub(crate) fn open_rows(state: &ConflictViewState, snapshot: &DisplaySnapshot) -> Vec<Range<u32>> {
    let buffer_snapshot = snapshot.buffer_snapshot();
    let rope = buffer_snapshot.rope();
    let display_row = |anchor: &Anchor| {
        let row = rope
            .offset_to_point(buffer_snapshot.resolve_anchor(anchor))
            .row;
        snapshot.buffer_to_display(Point::new(row, 0)).row
    };
    let states = chunk_states(snapshot, &state.doc, &state.chunk_anchors, &state.picks);

    state
        .chunk_anchors
        .iter()
        .zip(states)
        .filter(|(_, chunk)| *chunk == ChunkState::Unresolved)
        .map(|((start, end), _)| display_row(start)..display_row(end))
        .collect()
}

/// The index of the chunk in `chunk_anchors` whose center region holds byte
/// `offset` of `buffer`, or `None` for an offset outside every chunk.
///
/// A region ends before its end anchor, so the line after a chunk is outside
/// it.
pub fn chunk_holding(
    chunk_anchors: &[(Anchor, Anchor)],
    buffer: &MultiBufferSnapshot,
    offset: usize,
) -> Option<usize> {
    chunk_anchors.iter().position(|(start, end)| {
        (buffer.resolve_anchor(start)..buffer.resolve_anchor(end)).contains(&offset)
    })
}

/// Resolve each chunk's anchors to the row span it currently occupies in the
/// center buffer.
///
/// A pick reassembles a chunk's marker block into its chosen resolution, which
/// is usually fewer rows, so the span shrinks. Sizing the side band to this live
/// span rather than the original marker height keeps the ours and theirs columns
/// aligned after a pick. Feeds [`MergeDoc::align`].
fn chunk_center_rows(snapshot: &DisplaySnapshot, chunk_anchors: &[(Anchor, Anchor)]) -> Vec<usize> {
    let buffer_snapshot = snapshot.buffer_snapshot();
    let rope = buffer_snapshot.rope();
    chunk_anchors
        .iter()
        .map(|(start, end)| {
            let start_row = rope
                .offset_to_point(buffer_snapshot.resolve_anchor(start))
                .row;
            let end_row = rope
                .offset_to_point(buffer_snapshot.resolve_anchor(end))
                .row;
            end_row.saturating_sub(start_row) as usize
        })
        .collect()
}

/// Classify each chunk against its live center-region text so the gutter glyph
/// and unresolved wash follow picks and hand edits.
fn chunk_states(
    snapshot: &DisplaySnapshot,
    doc: &MergeDoc,
    chunk_anchors: &[(Anchor, Anchor)],
    picks: &[Vec<RowPick>],
) -> Vec<ChunkState> {
    let buffer_snapshot = snapshot.buffer_snapshot();
    let rope = buffer_snapshot.rope();
    chunk_anchors
        .iter()
        .enumerate()
        .map(|(i, (start, end))| {
            let start = buffer_snapshot.resolve_anchor(start);
            let end = buffer_snapshot.resolve_anchor(end);
            let region_text: String = rope.chunks_in_range(start..end).collect();
            doc.chunks[i].classify(&doc.rows, &picks[i], &region_text)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::ConflictLabels;
    use crate::host::git::MergeState;

    #[test]
    fn labels_name_the_head_branch_and_the_merge_head() {
        let merge = |head_name: Option<&str>| MergeState {
            head_sha: "f00dfeed1234".to_string(),
            head_name: head_name.map(String::from),
            message: String::new(),
            conflicted: 1,
        };
        let labels = |head: Option<&str>, merge: Option<MergeState>| {
            let labels = ConflictLabels::new(head.map(String::from), merge.as_ref());
            [
                labels.ours_label(),
                labels.theirs_label(),
                labels.ours_short().to_string(),
                labels.theirs_short().to_string(),
            ]
        };

        assert_eq!(
            [
                labels(Some("main"), Some(merge(Some("feature")))),
                labels(Some("main"), Some(merge(None))),
                labels(None, Some(merge(None))),
                labels(Some("main"), None),
            ],
            [
                [
                    "HEAD \u{b7} main",
                    "feature \u{b7} f00dfee",
                    "main",
                    "feature"
                ],
                ["HEAD \u{b7} main", "f00dfee", "main", "f00dfee"],
                ["HEAD", "f00dfee", "HEAD", "f00dfee"],
                ["HEAD \u{b7} main", "theirs", "main", "theirs"],
            ]
            .map(|labels| labels.map(String::from)),
            "a merge head's branch leads its short sha, a merge head no branch names \
             reads its sha alone, a detached HEAD reads HEAD, and conflicts with no \
             merge read theirs",
        );
    }
}
