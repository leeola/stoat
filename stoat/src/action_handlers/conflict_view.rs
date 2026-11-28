use super::focused_editor_mut;
use crate::{
    app::Stoat,
    conflict_session::{
        self, ConflictLabels, ConflictSession, ConflictViewState, FileResolveState,
    },
    display_map::{BlockPlacement, BlockProperties, BlockStyle},
    editor_state::{EditorId, EditorState},
    editor_view,
    git_jobs::{self, GitJob, GitLanding, GitWork},
    git_status::Note,
    host::{
        git::{GitHost, GitRepo},
        ConflictedFile,
    },
    jumplist,
    jumplist::JumpEntry,
    merge_view::{ChunkState, ConflictChunk, MergeDoc, MergeRow, RowPick, Side},
    pane::View,
    workspace::WorkspaceId,
};
use ratatui::text::Line;
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    ops::Range,
    path::{Path, PathBuf},
    sync::{mpsc, Arc},
};
use stoat_action::ActionKind;
use stoat_language::LanguageRegistry;
use stoat_scheduler::Task;
use stoat_text::{Anchor, Bias, LineEnding, SelectionGoal};

/// Open the three-way conflict resolve view on the repository's conflicted
/// files, swapping a scratch merged-result editor into the focused pane.
///
/// Dispatching while the view is already open closes it (toggle). A changes
/// view or a per-file diff in the focused pane closes first, so the view opens
/// over the plain file and its close lands there. A press on any other pane
/// with no editor does nothing.
///
/// A worker discovers the repository, lists its conflicts, and aligns every
/// conflicted file, so the pane still shows the plain file until
/// [`pump_conflict_file`] installs the session. With no git repository or no
/// index conflicts, the landing sets a status and leaves the file view in
/// place.
pub(super) fn open_conflict(stoat: &mut Stoat) {
    if stoat.active_workspace().conflict.is_some() {
        close_conflict(stoat);
        return;
    }
    // The session is absent until the alignment lands, so the toggle above
    // reads a second press as a fresh open. Refusing it here stops a second
    // alignment from installing over the first.
    if stoat.pending_conflict_file.is_some() {
        return;
    }

    if stoat.active_workspace().focused_diff_changes_id().is_some() {
        super::diff_changes::close_changes_view(stoat, false);
    }
    super::review::exit_diff_view(stoat);

    let saved_editor = {
        let ws = stoat.active_workspace();
        let focused = ws.panes.focus();
        let View::Editor(saved) = ws.panes.pane(focused).view else {
            return;
        };
        saved
    };

    let focused_buffer = focused_editor_mut(stoat).map(|editor| editor.buffer_id);
    let focused = focused_buffer.and_then(|buffer_id| {
        stoat
            .active_workspace()
            .buffers
            .path_for(buffer_id)
            .map(Path::to_path_buf)
    });
    let origin = focused_editor_mut(stoat).map(jumplist::live_entry);
    let git_root = stoat.active_workspace().git_root.clone();

    let source = ConflictSource {
        git_host: stoat.git_host.clone(),
        git_root: git_root.clone(),
        focused,
    };
    let intent = ConflictIntent {
        git_root,
        workspace: stoat.active_workspace,
        saved_editor,
        origin,
    };
    spawn_conflict_docs(stoat, source, intent);
}

/// Install a landed alignment as the workspace's conflict session and swap the
/// center editor of the file it opens on into the focused pane.
///
/// Every other file's resolve state goes to the session's parked files, so a
/// step between files shows its target at once.
///
/// The open is abandoned, with a status, when the focus left the pane that
/// asked for it while the alignment ran. The close restores the editor the
/// press recorded, so the swap must take that same pane.
fn open_landed(stoat: &mut Stoat, load: ConflictLoad, intent: ConflictIntent) {
    let ConflictIntent {
        git_root,
        workspace,
        saved_editor,
        origin,
    } = intent;
    let ConflictLoad {
        found:
            FoundConflicts {
                repo,
                files,
                merging,
                labels,
            },
        docs,
        current,
    } = load;
    let still_focused = stoat.active_workspace == workspace && {
        let panes = &stoat.active_workspace().panes;
        matches!(panes.pane(panes.focus()).view, View::Editor(editor) if editor == saved_editor)
    };
    if !still_focused {
        stoat.set_status("conflict view not opened: focus moved");
        return;
    }

    let mut docs: Vec<Option<ConflictDoc>> = docs.into_iter().map(Some).collect();
    let Some(shown) = docs.get_mut(current).and_then(Option::take) else {
        return;
    };
    let (file, first_chunk_offset) = install_conflict_file(stoat, shown, &git_root, &labels);
    let parked: HashMap<usize, FileResolveState> = docs
        .into_iter()
        .enumerate()
        .filter_map(|(index, doc)| {
            let (state, _) = install_conflict_file(stoat, doc?, &git_root, &labels);
            Some((index, state))
        })
        .collect();

    {
        let ws = stoat.active_workspace_mut();
        let focused = ws.panes.focus();
        ws.panes.pane_mut(focused).view = View::Editor(file.editor_id);
        ws.panes.widen(focused);

        ws.conflict = Some(ConflictSession {
            repo,
            files,
            merging,
            current,
            file,
            saved_editor,
            pending_clobber: None,
            chip_menu: None,
            parked,
            applied: HashSet::new(),
        });
    }

    land_first_chunk(stoat, first_chunk_offset, origin);
}

/// A conflicted file's three-way alignment, once the worker has produced it.
///
/// The fields beside the document ride back with the answer, so the landing
/// reads none of them a second time.
struct ConflictDoc {
    doc: MergeDoc,
    /// The terminator the conflicted file uses, read from its stages before
    /// they were normalized away.
    ending: LineEnding,
    path: PathBuf,
}

/// The pane state an open's press saw, which its landing needs to install the
/// session and swap the center editor into the pane.
///
/// It travels with the worker's answer, because there is no session to hold it
/// yet.
struct ConflictIntent {
    git_root: PathBuf,
    workspace: WorkspaceId,
    saved_editor: EditorId,
    origin: Option<JumpEntry>,
}

/// Where an open's worker reads the conflicted files it aligns.
///
/// The worker discovers the repository and opens on the conflicted file the
/// focused buffer shows, or on the first one.
struct ConflictSource {
    git_host: Arc<dyn GitHost>,
    git_root: PathBuf,
    focused: Option<PathBuf>,
}

/// The repository an open discovered, with every conflicted path whose stages
/// it read, the names of the sides it merges, and whether a merge is in
/// progress.
struct FoundConflicts {
    repo: Arc<dyn GitRepo>,
    files: Vec<PathBuf>,
    merging: bool,
    labels: ConflictLabels,
}

/// What an open's worker read and aligned.
struct ConflictLoad {
    /// The discovery the landing makes the session.
    found: FoundConflicts,
    /// The alignment of each path of [`FoundConflicts::files`], in its order.
    docs: Vec<ConflictDoc>,
    /// The place in `docs` of the file the focused buffer shows, or 0.
    current: usize,
}

/// An open whose conflicted files have not landed their alignment yet.
///
/// Held on [`Stoat`] between the press that armed it and the
/// [`pump_conflict_file`] that applies it.
pub struct PendingConflictFile {
    rx: mpsc::Receiver<Result<ConflictLoad, &'static str>>,
    _task: Task<()>,
    intent: ConflictIntent,
}

/// Read and align every conflicted file on a worker, to be finished by
/// [`pump_conflict_file`] with `intent`.
///
/// The reads go to the worker along with the alignments. A fresh discovery and
/// its conflict listing load the whole index, which is tens of milliseconds
/// on a large repository.
fn spawn_conflict_docs(stoat: &mut Stoat, source: ConflictSource, intent: ConflictIntent) {
    let language_registry = stoat.language_registry.clone();
    let redraw = stoat.redraw_notify.clone();
    let (tx, rx) = mpsc::channel();

    let task = stoat.executor.spawn_blocking(move || {
        let _ = tx.send(read_conflict(source, &language_registry));
        redraw.notify_one();
    });

    stoat.pending_conflict_file = Some(PendingConflictFile {
        rx,
        _task: task,
        intent,
    });
}

/// Discover the repository `source` names, list its conflicts, and align the
/// three stages of each conflicted file, on whatever thread calls.
///
/// A file whose stages do not read is left out. A missing repository at the
/// git root, or no conflicted file to open, answers `Err` with the status an
/// open shows.
fn read_conflict(
    source: ConflictSource,
    language_registry: &LanguageRegistry,
) -> Result<ConflictLoad, &'static str> {
    let ConflictSource {
        git_host,
        git_root,
        focused,
    } = source;
    let repo = git_host.discover(&git_root).ok_or("no git repository")?;

    let mut files = Vec::new();
    let mut docs = Vec::new();
    for path in repo.conflicted_paths() {
        let Some(stages) = repo.conflict_stages(&path) else {
            continue;
        };
        let language = language_registry.for_path(&path);
        // The center buffer is built out of the normalized stages. Their own
        // ending is kept, so resolving the file writes it back rather than
        // carriage returns doubled or mixed depending on which rows the user
        // touched.
        let ending = stage_line_ending(&stages);
        let doc = MergeDoc::from_stages(&stages, language.as_ref());
        docs.push(ConflictDoc {
            doc,
            ending,
            path: path.clone(),
        });
        files.push(path);
    }
    if docs.is_empty() {
        return Err("no merge conflicts");
    }

    let current = focused
        .as_deref()
        .and_then(|focused| files.iter().position(|file| file == focused))
        .unwrap_or(0);
    let merge = repo.merge_state();
    let labels = ConflictLabels::new(repo.head_branch(), merge.as_ref());
    Ok(ConflictLoad {
        found: FoundConflicts {
            repo,
            files,
            merging: merge.is_some(),
            labels,
        },
        docs,
        current,
    })
}

/// Build the scratch center editor and resolve state for a landed alignment.
///
/// Seeds a scratch buffer with the initial marker text and inserts a center
/// editor carrying the render cache. Returns the resolve state and the byte
/// offset of its first chunk. Leaves the pane and session untouched, so the
/// caller decides how the editor is displayed.
fn install_conflict_file(
    stoat: &mut Stoat,
    landed: ConflictDoc,
    git_root: &Path,
    labels: &ConflictLabels,
) -> (FileResolveState, Option<usize>) {
    let ConflictDoc { doc, ending, path } = landed;
    let language = stoat.language_registry.for_path(&path);
    let (center_text, chunk_ranges) = doc.initial_center_text();
    let first_chunk_offset = chunk_ranges.first().map(|r| r.start);
    let executor = stoat.executor.clone();
    let rel_path = crate::paths::display_relative(&path, git_root);

    let ws = stoat.active_workspace_mut();
    let (buffer_id, buffer) = ws.buffers.new_scratch_preview();
    {
        let mut guard = buffer.write().expect("buffer poisoned");
        guard.edit(0..0, &center_text);
        guard.mark_clean();
    }
    if let Some(lang) = language {
        ws.buffers.set_language(buffer_id, lang);
    }
    ws.buffers.set_line_ending(buffer_id, ending);

    let chunk_anchors: Vec<(Anchor, Anchor)> = {
        let guard = buffer.read().expect("buffer poisoned");
        chunk_ranges
            .iter()
            .map(|r| {
                (
                    guard.anchor_at(r.start, Bias::Left),
                    guard.anchor_at(r.end, Bias::Right),
                )
            })
            .collect()
    };

    let picks: Vec<Vec<RowPick>> = doc
        .chunks
        .iter()
        .map(|chunk| {
            vec![
                RowPick {
                    ours: false,
                    theirs: false
                };
                chunk.row_range.len()
            ]
        })
        .collect();

    let mut editor = EditorState::new(buffer_id, buffer, executor, ws.redraw_notify.clone());
    editor.conflict_view = Some(Arc::new(ConflictViewState::new(
        doc.clone(),
        chunk_anchors.clone(),
        picks.clone(),
        rel_path,
        labels.clone(),
    )));
    let editor_id = ws.editors.insert(editor);

    (
        FileResolveState {
            path,
            doc,
            picks,
            chunk_anchors,
            buffer_id,
            editor_id,
            open_chunks: Cell::new(None),
        },
        first_chunk_offset,
    )
}

/// The line terminator the conflicted file uses, read from its index stages.
///
/// Ours is the working-tree side and answers first. A file added on only one
/// side has no ours stage, so the others stand in rather than defaulting the
/// answer away.
fn stage_line_ending(stages: &ConflictedFile) -> LineEnding {
    [&stages.ours, &stages.theirs, &stages.ancestor]
        .into_iter()
        .flatten()
        .find(|text| text.contains('\n'))
        .map_or(LineEnding::default(), |text| LineEnding::detect(text))
}

/// Close the conflict view, restoring the original editor into the focused pane
/// and disposing the scratch center editor and buffer when unreferenced.
pub(super) fn close_conflict(stoat: &mut Stoat) {
    let ws = stoat.active_workspace_mut();
    let Some(session) = ws.conflict.take() else {
        return;
    };
    let saved = session.saved_editor;
    let scratch_editor = session.file.editor_id;
    let scratch_buffer = session.file.buffer_id;

    let focused = ws.panes.focus();
    let showing_conflict = matches!(
        ws.panes.pane(focused).view,
        View::Editor(eid) if eid == scratch_editor
    );
    if showing_conflict {
        ws.panes.pane_mut(focused).view = View::Editor(saved);
        if ws.panes.widened() == Some(focused) {
            ws.panes.unwiden();
        }
    }

    if !ws.editor_referenced(scratch_editor) {
        ws.editors.remove(scratch_editor);
        ws.buffers.remove(scratch_buffer);
    }

    for parked in session.parked.into_values() {
        ws.editors.remove(parked.editor_id);
        ws.buffers.remove(parked.buffer_id);
    }
}

/// Resolve the conflict chunk under the cursor by taking its whole ours side.
pub(super) fn conflict_pick_ours(stoat: &mut Stoat) {
    pick_side(stoat, ActionKind::ConflictPickOurs);
}

/// Resolve the conflict chunk under the cursor by taking its whole theirs side.
pub(super) fn conflict_pick_theirs(stoat: &mut Stoat) {
    pick_side(stoat, ActionKind::ConflictPickTheirs);
}

/// Resolve the conflict chunk under the cursor by taking both sides.
pub(super) fn conflict_pick_both(stoat: &mut Stoat) {
    pick_side(stoat, ActionKind::ConflictPickBoth);
}

/// Toggle the ours line aligned with the cursor into or out of the current
/// chunk's resolution.
pub(super) fn conflict_pick_ours_line(stoat: &mut Stoat) {
    pick_line(stoat, Side::Ours);
}

/// Toggle the theirs line aligned with the cursor into or out of the current
/// chunk's resolution.
pub(super) fn conflict_pick_theirs_line(stoat: &mut Stoat) {
    pick_line(stoat, Side::Theirs);
}

/// Reset the conflict chunk under the cursor back to its raw marker block,
/// discarding any pick or hand edit in that region.
pub(super) fn conflict_reset_chunk(stoat: &mut Stoat) {
    let Some((chunk_idx, _, _)) = current_chunk(stoat) else {
        return;
    };
    reset_chunk(stoat, chunk_idx);
}

/// Reset chunk `chunk_idx` back to its raw marker block, discarding any pick or
/// hand edit in its region.
pub(crate) fn reset_chunk(stoat: &mut Stoat, chunk_idx: usize) {
    let Some((region, _)) = chunk_region(stoat, chunk_idx) else {
        return;
    };
    let (marker, picks) = {
        let Some(session) = stoat.active_workspace().conflict.as_ref() else {
            return;
        };
        let chunk = &session.file.doc.chunks[chunk_idx];
        let picks = vec![
            RowPick {
                ours: false,
                theirs: false
            };
            chunk.row_range.len()
        ];
        (chunk.marker_text(&session.file.doc.rows), picks)
    };
    apply_resolution(stoat, chunk_idx, region, &marker, picks);
}

/// Clear the clobber guard unless `kind` is a whole-side pick, the only actions
/// that arm and confirm it.
///
/// Dispatch calls this for every action, so any action or cursor motion between
/// the warning press and the confirming press disarms the guard, and re-picking
/// over the still-manual region warns afresh rather than silently overwriting.
pub(super) fn disarm_clobber_unless_pick(stoat: &mut Stoat, kind: ActionKind) {
    if matches!(
        kind,
        ActionKind::ConflictPickOurs
            | ActionKind::ConflictPickTheirs
            | ActionKind::ConflictPickBoth
    ) {
        return;
    }
    if let Some(session) = stoat.active_workspace_mut().conflict.as_mut() {
        session.pending_clobber = None;
    }
}

/// Land the cursor `count` conflict chunks forward or back, stopping at the last
/// or first chunk rather than wrapping.
///
/// A count past the end lands on the farthest chunk in that direction. With no
/// chunk in that direction, the cursor stays and the status bar says so.
pub(super) fn conflict_step_chunk(stoat: &mut Stoat, forward: bool, count: usize) {
    let (editor_id, anchors) = {
        let Some(session) = stoat.active_workspace().conflict.as_ref() else {
            return;
        };
        (session.file.editor_id, session.file.chunk_anchors.clone())
    };

    let (cursor, starts) = {
        let Some(editor) = stoat.active_workspace_mut().editors.get_mut(editor_id) else {
            return;
        };
        let snapshot = editor.display_map.snapshot();
        let buffer_snapshot = snapshot.buffer_snapshot();
        let cursor = buffer_snapshot.resolve_anchor(&editor.selections.newest_anchor().start);
        let starts: Vec<usize> = anchors
            .iter()
            .map(|(start, _)| buffer_snapshot.resolve_anchor(start))
            .collect();
        (cursor, starts)
    };

    let count = count.max(1);
    let target = if forward {
        starts
            .into_iter()
            .filter(|&start| start > cursor)
            .take(count)
            .last()
    } else {
        starts
            .into_iter()
            .rev()
            .filter(|&start| start < cursor)
            .take(count)
            .last()
    };
    let Some(offset) = target else {
        stoat.set_status("no more conflicts");
        return;
    };

    land_cursor(stoat, editor_id, offset);
    scroll_cursor_into_view(stoat, editor_id);
}

/// Step `count` conflicted files forward or back. Stops at the last or first
/// file rather than wrapping.
pub(super) fn conflict_step_file(stoat: &mut Stoat, forward: bool, count: usize) {
    let target = {
        let Some(session) = stoat.active_workspace().conflict.as_ref() else {
            return;
        };
        let current = session.current;
        let target = match forward {
            true => current
                .saturating_add(count)
                .min(session.files.len().saturating_sub(1)),
            false => current.saturating_sub(count),
        };
        if target == current {
            return;
        }
        target
    };
    switch_to_file(stoat, target);
}

/// Show the file at `target`, parking the outgoing file's resolve state and
/// restoring the target's, then landing the cursor on its first chunk.
///
/// The open aligns every file of the session and parks each one it does not
/// show, so the target shows at once. Only the files other than the shown one
/// are parked, which makes a `target` already current or out of range a
/// no-op. Parking keeps the outgoing file's picks and scratch buffer alive for
/// a later return.
pub(super) fn switch_to_file(stoat: &mut Stoat, target: usize) {
    let parked = stoat
        .active_workspace_mut()
        .conflict
        .as_mut()
        .and_then(|session| session.parked.remove(&target));
    if let Some(state) = parked {
        show_file(stoat, target, state);
    }
}

/// Show `target_state` as the session's current file, parking the outgoing
/// one under its own index and landing the cursor on the first chunk.
fn show_file(stoat: &mut Stoat, target: usize, target_state: FileResolveState) {
    let current = match stoat.active_workspace().conflict.as_ref() {
        Some(session) => session.current,
        None => return,
    };

    let (outgoing_editor, target_editor) = {
        let Some(session) = stoat.active_workspace_mut().conflict.as_mut() else {
            return;
        };
        let target_editor = target_state.editor_id;
        let outgoing = std::mem::replace(&mut session.file, target_state);
        let outgoing_editor = outgoing.editor_id;
        session.parked.insert(current, outgoing);
        session.current = target;
        session.pending_clobber = None;
        (outgoing_editor, target_editor)
    };
    set_chip_menu(stoat, None);
    // Chunk numbers belong to one file, so a hover over the outgoing file's
    // chunk names nothing in the shown one.
    stoat.conflict_hover = None;

    {
        let ws = stoat.active_workspace_mut();
        let focused = ws.panes.focus();
        if matches!(ws.panes.pane(focused).view, View::Editor(e) if e == outgoing_editor) {
            ws.panes.pane_mut(focused).view = View::Editor(target_editor);
        }
    }

    land_first_chunk_current(stoat);
}

/// Show chunk `menu`'s pick buttons in place of its chip, or close them with
/// `None`.
///
/// The session holds the menu, and the shown file's view state mirrors it, so
/// the painter and a pool page draw what the session holds. A value the view
/// state already holds leaves it as it is, so a shared state takes no copy.
pub fn set_chip_menu(stoat: &mut Stoat, menu: Option<usize>) {
    let ws = stoat.active_workspace_mut();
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

/// Apply a landed conflict alignment, opening the view.
///
/// Returns whether the frame changed, on the contract every pump in
/// [`crate::app::Stoat::drive_pumps`] answers.
pub(crate) fn pump_conflict_file(stoat: &mut Stoat) -> bool {
    let Some(pending) = stoat.pending_conflict_file.take() else {
        return false;
    };
    let landed = match pending.rx.try_recv() {
        Ok(landed) => landed,
        Err(mpsc::TryRecvError::Empty) => {
            stoat.pending_conflict_file = Some(pending);
            return false;
        },
        Err(mpsc::TryRecvError::Disconnected) => return false,
    };

    match landed {
        Ok(load) => open_landed(stoat, load, pending.intent),
        Err(status) => stoat.set_status(status),
    }
    true
}

/// Write the center text to the working file, and when every chunk is resolved
/// mark it resolved in the index and advance to the next unapplied file or close
/// once all are applied.
///
/// The center is always written, so a half-resolved file lands its honest
/// marker blocks and quitting mid-resolve loses nothing. A file with any chunk
/// still on its markers is written but not marked resolved, and stays open.
///
/// The index write waits its turn in the git queue, and the view advances when
/// it lands. It goes through the repository the session holds, so no press
/// discovers a fresh repository and parses the whole index again.
pub(super) fn conflict_apply(stoat: &mut Stoat) {
    let (current, path, buffer_id) = {
        let Some(session) = stoat.active_workspace().conflict.as_ref() else {
            return;
        };
        (
            session.current,
            session.file.path.clone(),
            session.file.buffer_id,
        )
    };

    let text = {
        let Some(buffer) = stoat.active_workspace().buffers.get(buffer_id) else {
            return;
        };
        let guard = buffer.read().expect("buffer poisoned");
        guard.rope().to_string()
    };

    let ending = stoat.active_workspace().buffers.line_ending(buffer_id);
    if let Err(err) = stoat
        .fs_host
        .write_atomic(&path, ending.restore(&text).as_bytes())
    {
        stoat.set_status(format!("write failed: {err}"));
        return;
    }

    let unresolved = {
        let ws = stoat.active_workspace();
        ws.conflict.as_ref().map_or(0, |session| {
            conflict_session::open_chunks(&session.file, &ws.buffers)
        })
    };
    if unresolved > 0 {
        stoat.set_status(format!("written with {unresolved} unresolved chunk(s)"));
        return;
    }

    let Some(repo) = stoat
        .active_workspace()
        .conflict
        .as_ref()
        .map(|session| session.repo.clone())
    else {
        return;
    };
    let job = GitJob::new("conflict view apply", None, move |_: &mut Stoat| {
        Some(Box::new(move || {
            let marked = repo.mark_resolved(&path).map_err(|err| err.to_string());
            Box::new(move |stoat: &mut Stoat| land_resolved(stoat, current, &path, marked))
                as GitLanding
        }) as GitWork)
    });
    git_jobs::enqueue(stoat, job);
}

/// Advance past file `current` once its resolution lands in the index, or
/// close the view when every file is applied.
///
/// A landing after the view closed, or after it reopened on another list,
/// reports the resolution and moves nothing.
fn land_resolved(stoat: &mut Stoat, current: usize, path: &Path, marked: Result<(), String>) {
    if let Err(err) = marked {
        stoat.set_status(format!("mark resolved failed: {err}"));
        return;
    }
    stoat
        .active_workspace_mut()
        .resolved_conflicts
        .insert(path.to_path_buf(), Note::Resolved);
    let still_open = stoat
        .active_workspace()
        .conflict
        .as_ref()
        .is_some_and(|session| session.files.get(current).is_some_and(|file| file == path));
    if !still_open {
        stoat.set_status("conflict resolved");
        return;
    }

    let next = {
        let Some(session) = stoat.active_workspace_mut().conflict.as_mut() else {
            return;
        };
        session.applied.insert(current);
        let count = session.files.len();
        (1..count)
            .map(|step| (current + step) % count)
            .find(|index| !session.applied.contains(index))
    };

    match next {
        Some(target) => {
            stoat.set_status("conflict resolved");
            switch_to_file(stoat, target);
        },
        None => {
            stoat.set_status("all conflicts resolved");
            close_conflict(stoat);
        },
    }
}

/// Apply a whole-side pick of the given kind to the chunk under the cursor.
///
/// A pick over a region hand-edited to text no pick produces first arms the
/// clobber guard and warns. An immediate repeat of the identical pick confirms
/// and overwrites.
fn pick_side(stoat: &mut Stoat, kind: ActionKind) {
    let Some((chunk_idx, _, region_text)) = current_chunk(stoat) else {
        return;
    };

    let manual = {
        let Some(session) = stoat.active_workspace().conflict.as_ref() else {
            return;
        };
        let doc = &session.file.doc;
        doc.chunks[chunk_idx].classify(&doc.rows, &session.file.picks[chunk_idx], &region_text)
            == ChunkState::Manual
    };

    let armed = stoat
        .active_workspace()
        .conflict
        .as_ref()
        .is_some_and(|s| s.pending_clobber == Some((chunk_idx, kind)));
    if manual && !armed {
        if let Some(session) = stoat.active_workspace_mut().conflict.as_mut() {
            session.pending_clobber = Some((chunk_idx, kind));
        }
        stoat.set_status("chunk was hand-edited, repeat the pick to overwrite");
        return;
    }

    pick_chunk_side(stoat, chunk_idx, kind);
}

/// Apply a whole-side pick of `kind` to chunk `chunk_idx`, over whatever its
/// center holds.
///
/// A press on a side takes it through here. The pointer targets only a chunk
/// that still shows its markers or a per-row mix, so it needs no guard for a
/// hand-edited center, which the keys arm through [`pick_side`].
pub(crate) fn pick_chunk_side(stoat: &mut Stoat, chunk_idx: usize, kind: ActionKind) {
    let Some((region, _)) = chunk_region(stoat, chunk_idx) else {
        return;
    };

    let (assembly, picks) = {
        let Some(session) = stoat.active_workspace().conflict.as_ref() else {
            return;
        };
        let doc = &session.file.doc;
        let chunk = &doc.chunks[chunk_idx];
        let picks = match kind {
            ActionKind::ConflictPickTheirs => chunk.all_theirs(),
            ActionKind::ConflictPickBoth => chunk.all_both(),
            _ => chunk.all_ours(),
        };
        (chunk.assembly_text(&doc.rows, &picks), picks)
    };

    apply_resolution(stoat, chunk_idx, region, &assembly, picks);
}

/// Toggle the `side` line of merge row `merge_row` into or out of chunk
/// `chunk_idx`'s resolution, as `O` and `T` toggle the line at the cursor.
///
/// Only a chunk that still shows its markers or a per-row mix takes the
/// toggle, since only its center maps back to rows. Any other chunk keeps its
/// text, and the status says to reset it first. A row outside the chunk
/// changes nothing.
pub fn pick_chunk_row(stoat: &mut Stoat, chunk_idx: usize, merge_row: usize, side: Side) {
    let Some((region, region_text)) = chunk_region(stoat, chunk_idx) else {
        return;
    };

    let picked = {
        let Some(session) = stoat.active_workspace().conflict.as_ref() else {
            return;
        };
        let doc = &session.file.doc;
        let chunk = &doc.chunks[chunk_idx];
        let Some(local) = merge_row
            .checked_sub(chunk.row_range.start)
            .filter(|&local| local < chunk.row_range.len())
        else {
            return;
        };

        let stored = &session.file.picks[chunk_idx];
        let state = chunk.classify(&doc.rows, stored, &region_text);
        matches!(state, ChunkState::Unresolved | ChunkState::Picked).then(|| {
            let mut picks = effective_picks(chunk, stored, state);
            toggle_side(&mut picks[local], side);
            (chunk.partial_text(&doc.rows, &picks), picks)
        })
    };

    match picked {
        Some((text, picks)) => apply_resolution(stoat, chunk_idx, region, &text, picks),
        None => stoat.set_status("chunk is settled, reset it to pick lines"),
    }
}

/// Toggle the `key_side` line aligned with the cursor into or out of the current
/// chunk's resolution.
///
/// In a pick-derived region the cursor's line maps to a merge row and side.
/// Pressing the same side toggles that row's line in or out. Pressing the other
/// side over an already-decided row adds it, and over a still-undecided marker
/// line only hints. In a hand-edited (Manual or AutoIndent) region the mapping
/// is gone, so the aligned side line is inserted above the cursor and the region
/// stays hand-edited.
fn pick_line(stoat: &mut Stoat, key_side: Side) {
    let Some((chunk_idx, region, region_text, row_in_region)) = current_chunk_and_row(stoat) else {
        return;
    };

    enum Outcome {
        Apply(String, Vec<RowPick>),
        Insert(usize, String),
        Hint(&'static str),
    }

    let outcome = {
        let Some(session) = stoat.active_workspace().conflict.as_ref() else {
            return;
        };
        let doc = &session.file.doc;
        let chunk = &doc.chunks[chunk_idx];
        let rows = &doc.rows;
        let stored = &session.file.picks[chunk_idx];
        let state = chunk.classify(rows, stored, &region_text);

        if matches!(state, ChunkState::Manual | ChunkState::AutoIndent) {
            match insert_target(chunk, rows, &region_text, row_in_region, key_side) {
                Some(line) => Outcome::Insert(
                    region.start + line_start_offset(&region_text, row_in_region),
                    line,
                ),
                None => Outcome::Hint(no_line_hint(key_side)),
            }
        } else {
            let effective = effective_picks(chunk, stored, state);
            match chunk.center_row_to_merge_row(rows, &effective, row_in_region) {
                None => Outcome::Hint("not a pickable line"),
                Some((row, mapped_side)) => {
                    let local = row - chunk.row_range.start;
                    let mut picks = effective.clone();
                    let decided = picks[local].ours || picks[local].theirs;
                    if key_side == mapped_side {
                        toggle_side(&mut picks[local], key_side);
                        Outcome::Apply(chunk.partial_text(rows, &picks), picks)
                    } else if decided {
                        set_side(&mut picks[local], key_side);
                        Outcome::Apply(chunk.partial_text(rows, &picks), picks)
                    } else {
                        Outcome::Hint(no_line_hint(key_side))
                    }
                },
            }
        }
    };

    match outcome {
        Outcome::Apply(text, picks) => apply_resolution(stoat, chunk_idx, region, &text, picks),
        Outcome::Insert(at, line) => insert_line_above(stoat, chunk_idx, at, &line),
        Outcome::Hint(msg) => stoat.set_status(msg),
    }
}

/// The picks a chunk's region currently renders, derived from its classified
/// state rather than the stored vector so a stale store cannot mismap the
/// cursor. A whole-side or unresolved region has canonical picks. Only a
/// [`ChunkState::Picked`] region depends on the stored mix, which by definition
/// matches the region text.
fn effective_picks(chunk: &ConflictChunk, stored: &[RowPick], state: ChunkState) -> Vec<RowPick> {
    match state {
        ChunkState::Ours => chunk.all_ours(),
        ChunkState::Theirs => chunk.all_theirs(),
        ChunkState::Both => chunk.all_both(),
        ChunkState::Picked => stored.to_vec(),
        _ => vec![
            RowPick {
                ours: false,
                theirs: false
            };
            chunk.row_range.len()
        ],
    }
}

/// The aligned `side` line to insert into a hand-edited chunk.
///
/// The target merge row is the nearest region line at or above the cursor that
/// still matches one of the chunk's merge-row side texts, falling back to the
/// row at the cursor's own index. `None` when that row deleted the wanted side.
fn insert_target(
    chunk: &ConflictChunk,
    rows: &[MergeRow],
    region_text: &str,
    row_in_region: usize,
    side: Side,
) -> Option<String> {
    let range = chunk.row_range.clone();
    let region_lines: Vec<&str> = region_text.lines().collect();
    let last_line = region_lines.len().saturating_sub(1);

    let target = (0..=row_in_region.min(last_line))
        .rev()
        .find_map(|i| {
            let line = region_lines[i];
            rows[range.clone()]
                .iter()
                .position(|row| row_has_line(row, line))
                .map(|offset| range.start + offset)
        })
        .unwrap_or_else(|| range.start + row_in_region.min(range.len().saturating_sub(1)));

    side_text(&rows[target], side)
}

/// Insert `line` as a new row above the cursor's line in a hand-edited chunk,
/// leaving the region hand-edited and only its padding refreshed.
fn insert_line_above(stoat: &mut Stoat, _chunk_idx: usize, at: usize, line: &str) {
    let (buffer_id, editor_id) = {
        let Some(session) = stoat.active_workspace().conflict.as_ref() else {
            return;
        };
        (session.file.buffer_id, session.file.editor_id)
    };

    if let Some(buffer) = stoat.active_workspace().buffers.get(buffer_id) {
        buffer
            .write()
            .expect("buffer poisoned")
            .edit(at..at, &format!("{line}\n"));
    }

    refresh_padding(stoat, editor_id);
}

/// Whether either side of `row` still carries the exact text `line`.
fn row_has_line(row: &MergeRow, line: &str) -> bool {
    row.ours.as_ref().is_some_and(|s| s.text == line)
        || row.theirs.as_ref().is_some_and(|s| s.text == line)
}

/// The text of `row`'s `side`, or `None` when that side deleted its line.
fn side_text(row: &MergeRow, side: Side) -> Option<String> {
    match side {
        Side::Ours => row.ours.as_ref(),
        Side::Theirs => row.theirs.as_ref(),
    }
    .map(|s| s.text.clone())
}

/// Flip `side`'s flag on `pick`.
fn toggle_side(pick: &mut RowPick, side: Side) {
    match side {
        Side::Ours => pick.ours = !pick.ours,
        Side::Theirs => pick.theirs = !pick.theirs,
    }
}

/// Set `side`'s flag on `pick`.
fn set_side(pick: &mut RowPick, side: Side) {
    match side {
        Side::Ours => pick.ours = true,
        Side::Theirs => pick.theirs = true,
    }
}

/// The status hint shown when the cursor is not on a line the key can pick.
fn no_line_hint(side: Side) -> &'static str {
    match side {
        Side::Ours => "O picks an ours line",
        Side::Theirs => "T picks a theirs line",
    }
}

/// The byte offset of the start of line `row` within `text`, or the text length
/// when `row` is past the last line.
fn line_start_offset(text: &str, row: usize) -> usize {
    text.split_inclusive('\n').take(row).map(str::len).sum()
}

/// The chunk whose center region contains the cursor, with its current byte
/// range and region text. `None` when no session is open or the cursor sits
/// outside every chunk.
fn current_chunk(stoat: &mut Stoat) -> Option<(usize, Range<usize>, String)> {
    let (idx, region, text, _row) = current_chunk_and_row(stoat)?;
    Some((idx, region, text))
}

/// [`current_chunk`] plus the cursor's zero-based line offset within the region,
/// which line-level picks map to a merge row through the chunk's rendering.
fn current_chunk_and_row(stoat: &mut Stoat) -> Option<(usize, Range<usize>, String, usize)> {
    let editor_id = stoat.active_workspace().conflict.as_ref()?.file.editor_id;

    let (snapshot, cursor_anchor) = {
        let editor = stoat.active_workspace_mut().editors.get_mut(editor_id)?;
        (
            editor.display_map.snapshot(),
            editor.selections.newest_anchor().start,
        )
    };
    let buffer_snapshot = snapshot.buffer_snapshot();
    let cursor = buffer_snapshot.resolve_anchor(&cursor_anchor);

    let chunk_idx = {
        let session = stoat.active_workspace().conflict.as_ref()?;
        conflict_session::chunk_holding(&session.file.chunk_anchors, buffer_snapshot, cursor)?
    };
    let (region, region_text) = chunk_region(stoat, chunk_idx)?;

    let rope = buffer_snapshot.rope();
    let row_in_region =
        (rope.offset_to_point(cursor).row - rope.offset_to_point(region.start).row) as usize;

    Some((chunk_idx, region, region_text, row_in_region))
}

/// Chunk `chunk_idx`'s center region, as its current byte range in the merged
/// buffer and the text it holds, or `None` with no session open or no such
/// chunk.
fn chunk_region(stoat: &mut Stoat, chunk_idx: usize) -> Option<(Range<usize>, String)> {
    let editor_id = stoat.active_workspace().conflict.as_ref()?.file.editor_id;
    let snapshot = stoat
        .active_workspace_mut()
        .editors
        .get_mut(editor_id)?
        .display_map
        .snapshot();
    let buffer_snapshot = snapshot.buffer_snapshot();

    let session = stoat.active_workspace().conflict.as_ref()?;
    let (start, end) = session.file.chunk_anchors.get(chunk_idx)?;
    let region = buffer_snapshot.resolve_anchor(start)..buffer_snapshot.resolve_anchor(end);
    let text = buffer_snapshot
        .rope()
        .chunks_in_range(region.clone())
        .collect();
    Some((region, text))
}

/// Write `text` over the chunk's center region, then mirror `picks` onto the
/// session and the render cache and disarm the clobber guard.
///
/// The buffer edit rides the undo group that the caller's dispatch or
/// [`super::with_action_group`] opens, so a pick and its revert are single
/// undo steps. Chunk anchors auto-shift so later chunks stay aligned when this
/// region grows or shrinks.
fn apply_resolution(
    stoat: &mut Stoat,
    chunk_idx: usize,
    region: Range<usize>,
    text: &str,
    picks: Vec<RowPick>,
) {
    let (buffer_id, editor_id) = {
        let Some(session) = stoat.active_workspace_mut().conflict.as_mut() else {
            return;
        };
        session.file.picks[chunk_idx] = picks.clone();
        session.pending_clobber = None;
        (session.file.buffer_id, session.file.editor_id)
    };

    let region_start = region.start;
    if let Some(buffer) = stoat.active_workspace().buffers.get(buffer_id) {
        buffer.write().expect("buffer poisoned").edit(region, text);
    }

    land_cursor(stoat, editor_id, region_start);

    if let Some(view) = stoat
        .active_workspace_mut()
        .editors
        .get_mut(editor_id)
        .and_then(|editor| editor.conflict_view.as_mut())
    {
        let view = Arc::make_mut(view);
        view.picks[chunk_idx] = picks;
        // A pick can reassemble a region to text it already held, leaving the
        // buffer version unmoved, so the version key alone would miss it.
        view.invalidate_derived();
    }

    refresh_padding(stoat, editor_id);
}

/// Reinstall the spacer blocks that pad any chunk whose center is now shorter
/// than its taller side, so every ours and theirs line has a display row.
///
/// A pick shrinks the marker block to its resolution, which can leave the
/// non-picked side with more lines than the center. Each such chunk gets a
/// spacer block below its last center row, sized to the overflow, matching the
/// extra rows [`crate::merge_view::MergeDoc::align`] emits.
fn refresh_padding(stoat: &mut Stoat, editor_id: EditorId) {
    let (anchors, side_heights) = {
        let Some(session) = stoat.active_workspace().conflict.as_ref() else {
            return;
        };
        let doc = &session.file.doc;
        let heights: Vec<(usize, usize)> = doc
            .chunks
            .iter()
            .map(|chunk| {
                (
                    chunk.ours_lines(&doc.rows).len(),
                    chunk.theirs_lines(&doc.rows).len(),
                )
            })
            .collect();
        (session.file.chunk_anchors.clone(), heights)
    };

    let blocks = {
        let Some(editor) = stoat.active_workspace_mut().editors.get_mut(editor_id) else {
            return;
        };
        let snapshot = editor.display_map.snapshot();
        let buffer_snapshot = snapshot.buffer_snapshot();
        let rope = buffer_snapshot.rope();

        let mut blocks = Vec::new();
        for ((start, end), (ours_len, theirs_len)) in anchors.iter().zip(&side_heights) {
            let start_row = rope
                .offset_to_point(buffer_snapshot.resolve_anchor(start))
                .row;
            let end_row = rope
                .offset_to_point(buffer_snapshot.resolve_anchor(end))
                .row;
            let span = end_row.saturating_sub(start_row) as usize;
            let padding = span.max(*ours_len).max(*theirs_len) - span;
            if padding == 0 {
                continue;
            }
            let placement = if span == 0 {
                BlockPlacement::Above(start_row)
            } else {
                BlockPlacement::Below(start_row + span as u32 - 1)
            };
            blocks.push(padding_block(placement, padding as u32));
        }
        blocks
    };

    if let Some(editor) = stoat.active_workspace_mut().editors.get_mut(editor_id) {
        editor.display_map.set_conflict_padding_blocks(blocks);
    }
}

/// A spacer block of `height` blank center rows at `placement`.
fn padding_block(placement: BlockPlacement, height: u32) -> BlockProperties {
    BlockProperties {
        placement,
        height: Some(height),
        style: BlockStyle::Spacer,
        render: Arc::new(move |_ctx| vec![Line::raw(String::new()); height as usize]),
        diff_status: None,
        priority: 0,
        first_segment: 0,
    }
}

/// Park a block cursor at `offset` on the center editor, keeping it on the chunk
/// just resolved so an immediate re-pick targets the same region rather than
/// falling outside it once the pick shrinks the marker block.
fn land_cursor(stoat: &mut Stoat, editor_id: EditorId, offset: usize) {
    let Some(editor) = stoat.active_workspace_mut().editors.get_mut(editor_id) else {
        return;
    };
    let snapshot = editor.display_map.snapshot();
    let buffer_snapshot = snapshot.buffer_snapshot();
    editor.selections.transform(buffer_snapshot, |sel| {
        crate::selection::land_block_cursor(
            sel.id,
            offset,
            SelectionGoal::None,
            buffer_snapshot.rope(),
            buffer_snapshot,
        )
    });
}

/// Scroll the center editor so its cursor sits within the configured scrolloff
/// margin after a navigation step lands off-screen.
fn scroll_cursor_into_view(stoat: &mut Stoat, editor_id: EditorId) {
    let scrolloff = stoat.settings.scrolloff.unwrap_or(3);
    if let Some(editor) = stoat.active_workspace_mut().editors.get_mut(editor_id) {
        editor_view::ensure_cursor_in_view(editor, scrolloff);
    }
}

/// Land the cursor on the current file's first conflict chunk after a file
/// switch, resolving its start anchor against the now-focused center editor.
fn land_first_chunk_current(stoat: &mut Stoat) {
    let (editor_id, first_anchor) = {
        let Some(session) = stoat.active_workspace().conflict.as_ref() else {
            return;
        };
        let Some((start, _)) = session.file.chunk_anchors.first() else {
            return;
        };
        (session.file.editor_id, *start)
    };

    let offset = {
        let Some(editor) = stoat.active_workspace_mut().editors.get_mut(editor_id) else {
            return;
        };
        let snapshot = editor.display_map.snapshot();
        snapshot.buffer_snapshot().resolve_anchor(&first_anchor)
    };

    land_cursor(stoat, editor_id, offset);
    scroll_cursor_into_view(stoat, editor_id);
}

/// Land the cursor on the newly-opened view's first conflict chunk and push the
/// pre-open position to the jumplist so the usual jump-back returns.
fn land_first_chunk(stoat: &mut Stoat, offset: Option<usize>, origin: Option<JumpEntry>) {
    let Some(offset) = offset else {
        return;
    };
    let jumped = focused_editor_mut(stoat).is_some_and(|editor| {
        let snapshot = editor.display_map.snapshot();
        let buffer_snapshot = snapshot.buffer_snapshot();
        editor.selections.transform(buffer_snapshot, |sel| {
            crate::selection::land_block_cursor(
                sel.id,
                offset,
                SelectionGoal::None,
                buffer_snapshot.rope(),
                buffer_snapshot,
            )
        });
        true
    });
    if jumped {
        let scrolloff = stoat.settings.scrolloff.unwrap_or(3);
        if let Some(editor) = focused_editor_mut(stoat) {
            editor_view::ensure_cursor_in_view(editor, scrolloff);
        }
        if let Some(entry) = origin {
            jumplist::push_entry(stoat, entry);
        }
    }
}
