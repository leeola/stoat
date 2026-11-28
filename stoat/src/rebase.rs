use crate::host::{CommitInfo, ConflictedFile, RebaseTodoOp};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
};

/// Editable rebase plan owned by a [`crate::workspace::Workspace`]
/// while the user is in `"rebase"` mode. Seeded from the commit list
/// when the user presses `i` to enter the mode, mutated by todo-list
/// edits (op changes, reorders), and consumed by `ExecuteRebase`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RebaseState {
    pub workdir: PathBuf,
    pub todo: Vec<RebaseEntry>,
    pub selected: usize,
    /// Sha of the commit this plan stacks onto (typically the parent
    /// of the oldest entry).
    pub onto: String,
    /// First todo entry painted, which is what keeps a selection past the
    /// pane's height on screen.
    ///
    /// Defaulted for serde so a workspace saved before the list scrolled
    /// still loads, starting at the top as it did then.
    #[serde(default)]
    pub scroll_top: usize,
    /// Todo rows the pane held on the most recent render, which bounds the
    /// window the selection is kept inside. Zero until the first paint.
    #[serde(default)]
    pub viewport_rows: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RebaseEntry {
    pub op: RebaseTodoOp,
    pub commit: CommitInfo,
}

impl RebaseState {
    pub fn new(workdir: PathBuf, onto: String, entries: Vec<RebaseEntry>) -> Self {
        Self {
            workdir,
            todo: entries,
            selected: 0,
            onto,
            scroll_top: 0,
            viewport_rows: 0,
        }
    }

    /// Keep `selected` within `[scroll_top, scroll_top + height)`.
    pub(crate) fn ensure_selected_visible(&mut self, height: usize) {
        if height == 0 {
            return;
        }
        if self.selected < self.scroll_top {
            self.scroll_top = self.selected;
        } else if self.selected >= self.scroll_top + height {
            self.scroll_top = self.selected + 1 - height;
        }
    }

    pub(crate) fn move_up(&mut self) -> bool {
        if self.selected == 0 {
            return false;
        }
        self.selected -= 1;
        true
    }

    pub(crate) fn move_down(&mut self) -> bool {
        if self.todo.is_empty() || self.selected + 1 >= self.todo.len() {
            return false;
        }
        self.selected += 1;
        true
    }

    /// Reorder: swap the selected entry with the one above.
    pub(crate) fn swap_up(&mut self) -> bool {
        if self.selected == 0 || self.todo.is_empty() {
            return false;
        }
        self.todo.swap(self.selected, self.selected - 1);
        self.selected -= 1;
        true
    }

    /// Reorder: swap the selected entry with the one below.
    pub(crate) fn swap_down(&mut self) -> bool {
        if self.todo.is_empty() || self.selected + 1 >= self.todo.len() {
            return false;
        }
        self.todo.swap(self.selected, self.selected + 1);
        self.selected += 1;
        true
    }

    pub(crate) fn set_op(&mut self, op: RebaseTodoOp) -> bool {
        let Some(entry) = self.todo.get_mut(self.selected) else {
            return false;
        };
        if entry.op == op {
            return false;
        }
        entry.op = op;
        true
    }
}

/// Actively executing rebase: owns state that survives across pauses
/// (reword input, edit-mode review, conflict resolution). Installed
/// when `ExecuteRebase` kicks off the plan and consumed when the plan
/// completes or aborts. Lives on [`crate::workspace::Workspace`] as
/// `rebase_active`.
pub struct ActiveRebase {
    pub workdir: PathBuf,
    /// Original base the plan stacks onto; retained for diagnostics
    /// and potential recovery even though the stepper reads from
    /// `current_head` after the first entry lands.
    pub onto: String,
    pub remaining: VecDeque<RebaseEntry>,
    /// How many entries the plan held when it started, which the git status
    /// panel counts the rebase's progress against.
    pub total: usize,
    /// The commit at the tip of the rebase-so-far.
    pub current_head: String,
    /// Latest Pick/Reword-produced commit. Squash/Fixup merge into it.
    pub last_pick_sha: Option<String>,
    /// Message of `last_pick_sha`, used when building squash messages.
    pub last_message: Option<String>,
    pub pause: Option<RebasePause>,
    /// The branch HEAD was attached to when the plan started.
    ///
    /// The finish points it at the rebased tip and attaches HEAD to it, as an
    /// interactive rebase in git leaves the repository. `None` for a plan
    /// started on a detached HEAD, which ends detached at the tip.
    pub branch: Option<String>,
}

pub enum RebasePause {
    /// Waiting for the user to edit a commit message. The user's
    /// in-progress message lives in a real [`crate::editor_state::EditorState`]
    /// backed by a scratch [`crate::buffer::TextBuffer`], so reword gets
    /// the full modal-editing experience (normal/insert submodes,
    /// motions, multi-line). The editor and buffer are owned by the
    /// active workspace's slotmaps and are cleaned up by
    /// `reword_confirm` / `reword_abort`.
    Reword {
        /// The sha that was just cherry-picked and committed; will be
        /// replaced with a new commit carrying the user's message when
        /// `RewordConfirm` fires.
        cherry_picked_commit: String,
        /// Original commit message, kept for the modal's reference line
        /// (the editable copy lives in the buffer below).
        original_message: String,
        input: crate::input_view::InputView,
    },
    /// Waiting for the user to modify the picked commit (typically via
    /// review-mode hunk removal). The review's current source sha at
    /// `RebaseContinue` time becomes the new `current_head`.
    Edit { cherry_picked_commit: String },
    /// Waiting for per-file conflict resolutions.
    Conflict {
        source_sha: String,
        files: Vec<ConflictedFile>,
        selected: usize,
        resolutions: HashMap<PathBuf, ConflictResolution>,
        /// Aligned three-column rows per file, `None` until that file is
        /// selected. Parallel to `files`.
        ///
        /// Aligning a file diffs its ancestor against both sides and builds a
        /// string per line per side, which the paint used to redo on every
        /// frame. The files here are captured once at the cherry-pick and never
        /// edited while the pause stands, so a file aligned once stays aligned.
        ///
        /// Lazy per file, so a pause over twenty of them aligns only the ones
        /// the reader opens.
        merge_rows: Vec<Option<Vec<crate::merge_view::MergeRow>>>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConflictResolution {
    TakeOurs,
    TakeTheirs,
    /// Skip this entry entirely (treat as Drop for rebase purposes).
    /// Reserved for a future "skip this file" variant in the resolution
    /// UI; currently the whole-entry skip path uses `RebaseConflictSkipEntry`
    /// and bypasses this enum.
    SkipEntry,
}

impl ActiveRebase {
    pub fn new(state: RebaseState, branch: Option<String>) -> Self {
        Self {
            workdir: state.workdir,
            onto: state.onto.clone(),
            total: state.todo.len(),
            remaining: state.todo.into(),
            current_head: state.onto,
            last_pick_sha: None,
            last_message: None,
            pause: None,
            branch,
        }
    }
}

/// One empty row slot per file, with `selected`'s filled.
///
/// Called where a pause is installed, so the file the screen opens on is
/// aligned before its first paint rather than during it.
pub(crate) fn aligned_slots(
    files: &[ConflictedFile],
    selected: usize,
) -> Vec<Option<Vec<crate::merge_view::MergeRow>>> {
    let mut slots = vec![None; files.len()];
    fill_slot(files, &mut slots, selected);
    slots
}

/// Align `index`'s file into its slot, unless it is aligned already.
///
/// Both halves of the paint read the slot, so this runs where the selection
/// moves rather than where it is drawn.
pub(crate) fn fill_slot(
    files: &[ConflictedFile],
    slots: &mut [Option<Vec<crate::merge_view::MergeRow>>],
    index: usize,
) {
    let (Some(file), Some(slot)) = (files.get(index), slots.get_mut(index)) else {
        return;
    };
    if slot.is_some() {
        return;
    }
    *slot = Some(crate::merge_view::build_merge_rows(
        file.ancestor.as_deref().unwrap_or(""),
        file.ours.as_deref().unwrap_or(""),
        file.theirs.as_deref().unwrap_or(""),
        None,
    ));
}
