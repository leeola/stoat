use crate::{
    buffer::BufferId,
    editor_state::{EditorId, EditorState},
    workspace::Workspace,
};
use slotmap::SlotMap;
use stoat_scheduler::Executor;
use stoat_text::{Bias, SelectionGoal};

/// Embeddable multi-line text editor backed by the standard [`EditorState`].
/// Used for every compact text-input surface in the TUI: command palette,
/// help search, run pane, reword. A one-row field is still a real editor.
/// When the global mode is `"prompt"`, the view hides its modeline and
/// `Enter` is routed to submission; in other modes the modeline is shown and
/// submission requires an explicit action.
#[derive(Debug, Clone)]
pub struct InputView {
    pub editor_id: EditorId,
    pub buffer_id: BufferId,
    pub target: SubmitTarget,
}

impl InputView {
    /// An input holding no real workspace slots, for a unit test that builds a
    /// picker but never renders or types into it.
    #[cfg(test)]
    pub(crate) fn test_dummy() -> Self {
        Self {
            editor_id: EditorId::default(),
            buffer_id: BufferId::new(0),
            target: SubmitTarget::PaletteFilter,
        }
    }
}

/// Identifies which consumer owns an [`InputView`], used by
/// `SubmitPromptInput` to route submission to the correct handler. The
/// concrete [`crate::run::RunId`] for targets that need it is resolved from
/// pane focus at dispatch time, not stored here, so the [`InputView`] stays
/// constructible before the owning consumer has its slotmap key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitTarget {
    PaletteFilter,
    HelpSearch,
    Run,
    Reword,
    FileFinder,
    SymbolFinder,
    CommitPicker,
    WorkspacePicker,
    JobList,
    LocationPicker,
    JumplistPicker,
    WalkthroughPicker,
    QueryFinder,
    PaneFinder,
    DiagnosticsPicker,
    RenameSymbol,
    TableName,
    Search,
    CodeSearch,
    SplitSelection,
    KeepRemoveSelections,
    Shell,
    TableCell,
}

impl InputView {
    pub fn create(
        ws: &mut Workspace,
        executor: Executor,
        target: SubmitTarget,
        seed: &str,
        start_mode: &'static str,
    ) -> Self {
        let (buffer_id, shared_buffer) = ws.buffers.new_transient();
        if !seed.is_empty() {
            let mut guard = shared_buffer.write().expect("buffer poisoned");
            guard.edit(0..0, seed);
        }
        let mut editor_state =
            EditorState::new(buffer_id, shared_buffer, executor, ws.redraw_notify.clone());
        editor_state.mode = start_mode.to_string();
        let editor_id = ws.editors.insert(editor_state);

        if !seed.is_empty()
            && let Some(editor) = ws.editors.get_mut(editor_id)
        {
            let snapshot = editor.display_map.snapshot();
            let buf_snap = snapshot.buffer_snapshot();
            let anchor = buf_snap.anchor_at(seed.len(), Bias::Right);
            editor.selections.transform(buf_snap, |s| {
                let mut new = s.clone();
                new.collapse_to(anchor, SelectionGoal::None);
                new
            });
        }

        Self {
            editor_id,
            buffer_id,
            target,
        }
    }

    /// Remove the editor slot and the owned scratch buffer.
    ///
    /// The scratch buffer is path-less and gets dirtied by a non-empty seed or
    /// by typing, so leaving it in the registry would make it count as an
    /// unsaved buffer and surface in the quit-all confirmation. Both slots are
    /// dropped so a closed transient input leaves no trace.
    pub fn dispose(&self, ws: &mut Workspace) {
        ws.editors.remove(self.editor_id);
        ws.buffers.remove(self.buffer_id);
    }

    pub fn text(&self, ws: &Workspace) -> String {
        let Some(buffer) = ws.buffers.get(self.buffer_id) else {
            return String::new();
        };
        let guard = buffer.read().expect("buffer poisoned");
        guard.snapshot.visible_text.to_string()
    }

    /// The input's text, and the char index of the cell its cursor covers, as
    /// [`Self::caret_in`] reads them from the workspace's editors.
    pub fn caret(&self, ws: &Workspace) -> (String, usize) {
        self.caret_in(&ws.editors)
    }

    /// The input's text, and the char index of the cell its cursor covers,
    /// read from `editors`, which hold the input's editor.
    ///
    /// The cell is the one the input's editor draws its block cursor on. A
    /// cursor past the text's end covers the cell after its last char, so the
    /// index is then the text's char count. A painter that holds the editors
    /// apart from their workspace reads the caret through this.
    pub fn caret_in(&self, editors: &SlotMap<EditorId, EditorState>) -> (String, usize) {
        let Some(editor) = editors.get(self.editor_id) else {
            return (String::new(), 0);
        };
        let buffer = editor.display_map.buffer_snapshot();
        let selection = editor.selections.newest_anchor();
        let cursor = stoat_text::cursor_offset(
            buffer.rope(),
            buffer.resolve_anchor(&selection.tail()),
            buffer.resolve_anchor(&selection.head()),
        );

        let text = buffer.rope().to_string();
        let index = text[..cursor.min(text.len())].chars().count();
        (text, index)
    }

    /// Replace the entire buffer text and move the cursor to the end. Used by
    /// consumers like the run pane where history navigation swaps the whole
    /// line, or when the consumer needs to clear the input after submission.
    pub fn replace_text(&self, ws: &mut Workspace, text: &str) {
        let Some(buffer) = ws.buffers.get(self.buffer_id) else {
            return;
        };
        let old_len = {
            let guard = buffer.read().expect("buffer poisoned");
            guard.snapshot.visible_text.len()
        };
        {
            let mut guard = buffer.write().expect("buffer poisoned");
            guard.edit(0..old_len, text);
        }
        if let Some(editor) = ws.editors.get_mut(self.editor_id) {
            let snapshot = editor.display_map.snapshot();
            let buf_snap = snapshot.buffer_snapshot();
            let anchor = buf_snap.anchor_at(text.len(), Bias::Right);
            editor.selections.transform(buf_snap, |s| {
                let mut new = s.clone();
                new.collapse_to(anchor, SelectionGoal::None);
                new
            });
        }
    }
}
