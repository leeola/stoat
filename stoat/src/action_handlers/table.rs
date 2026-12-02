//! The action that opens a table view over a data file's editor and closes it
//! back to the text.

use crate::{
    action_handlers::pane,
    app::{Stoat, UpdateEffect},
    pane::{FocusTarget, View},
    table::{self, TableState},
};

/// Open a table view over the focused data file's editor, or close a focused
/// table view back to the view it covers.
///
/// The table covers the editor, which keeps its cursor and undo history for
/// the close to show again. A focus that is neither a table nor an editor of a
/// file a table reads sets a status that says so.
pub(super) fn toggle_table(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    let focus = ws.panes.focus();
    if let Some(id) = ws.focused_table_id() {
        let covered = table::take_table(ws, id).and_then(|table| table.covered);
        pane::show_view_or_scratch(stoat, focus, covered);
        stoat.set_focused_mode("normal".to_string());
        return UpdateEffect::Redraw;
    }

    let editor_id = match (ws.focus, &ws.panes.pane(focus).view) {
        (FocusTarget::SplitPane, View::Editor(editor_id)) => Some(*editor_id),
        _ => None,
    };
    let source = editor_id.and_then(|editor_id| {
        let buffer = ws.editors.get(editor_id)?.buffer_id;
        let path = ws.buffers.path_for(buffer)?;
        let format = table::source_format(path)?;
        let name = path.file_name()?.to_string_lossy().into_owned();
        Some((editor_id, buffer, name, format))
    });
    let Some((editor_id, buffer, name, format)) = source else {
        stoat.set_status("no table view for this file");
        return UpdateEffect::Redraw;
    };

    // The editor waits under the table, so a chord mode left on it would come
    // back with it on the close.
    if let Some(editor) = ws.editors.get_mut(editor_id) {
        editor.mode = "normal".to_string();
    }
    let covered = Some(View::Editor(editor_id));
    let id = ws
        .tables
        .insert(TableState::new(buffer, name, format, covered));
    ws.panes.pane_mut(focus).view = View::Table(id);
    UpdateEffect::Redraw
}
