//! The action that opens a table view over a data file's editor and closes it
//! back to the text.

use crate::{
    action_handlers::pane,
    app::{Stoat, UpdateEffect},
    pane::{FocusTarget, View},
    table::{self, TableFocus, TableState},
};

/// Open a table view over the focused data file's editor, or close a focused
/// table view back to the view it covers.
///
/// The table covers the editor, which keeps its cursor and undo history for
/// the close to show again. A focus that is neither a table nor an editor of a
/// file a table reads sets a status that says so.
pub(super) fn toggle_table(stoat: &mut Stoat) -> UpdateEffect {
    let executor = stoat.executor.clone();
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
    let id = table::insert_table(ws, executor, buffer, name, format, covered);
    ws.panes.pane_mut(focus).view = View::Table(id);
    UpdateEffect::Redraw
}

/// Move the focused table's cursor `rows` rows and `columns` columns, each
/// times the count typed before the key.
pub(super) fn step(stoat: &mut Stoat, rows: isize, columns: isize) -> UpdateEffect {
    let count = isize::try_from(super::arming_count(stoat)).unwrap_or(isize::MAX);
    on_focused_table(stoat, |table| {
        table.move_cursor(rows.saturating_mul(count), columns.saturating_mul(count));
    })
}

/// Put the focused table's cursor on `row` and `column`, keeping its own row
/// or column where one is [`None`], and stopping on the last of either.
pub(super) fn jump(stoat: &mut Stoat, row: Option<usize>, column: Option<usize>) -> UpdateEffect {
    on_focused_table(stoat, |table| table.cursor_to(row, column))
}

/// Move the focused table's cursor `pages` pages of the rows its grid shows,
/// down for a positive count and up for a negative one.
pub(super) fn page(stoat: &mut Stoat, pages: isize) -> UpdateEffect {
    on_focused_table(stoat, |table| {
        let rows = isize::try_from(table.viewport.0.max(1)).unwrap_or(isize::MAX);
        table.move_cursor(pages.saturating_mul(rows), 0);
    })
}

/// Give the focused table's query the keys in insert mode, with its cursor at
/// the end of its text.
pub(super) fn edit_query(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    let Some(table) = ws.focused_table_mut() else {
        return UpdateEffect::None;
    };
    table.focus = TableFocus::Query;
    let editor_id = table.query_editor;
    if let Some(editor) = ws.editors.get_mut(editor_id) {
        let snapshot = editor.display_map.snapshot();
        let buffer = snapshot.buffer_snapshot();
        editor
            .selections
            .set_block_cursor(buffer.rope().len(), buffer);
    }
    stoat.transition_mode("insert".to_string());
    UpdateEffect::Redraw
}

/// Give the focused table's query the keys in normal mode.
pub(super) fn focus_query(stoat: &mut Stoat) -> UpdateEffect {
    let Some(table) = stoat.active_workspace_mut().focused_table_mut() else {
        return UpdateEffect::None;
    };
    table.focus = TableFocus::Query;
    stoat.set_focused_mode("normal".to_string());
    UpdateEffect::Redraw
}

/// Leave the focused table's query in normal mode and give the grid the keys.
///
/// The mode is set while the query still holds the focus, so it lands on the
/// query's editor rather than on the grid.
pub(super) fn focus_grid(stoat: &mut Stoat) -> UpdateEffect {
    if stoat.active_workspace().focused_table().is_none() {
        return UpdateEffect::None;
    }
    stoat.set_focused_mode("normal".to_string());
    if let Some(table) = stoat.active_workspace_mut().focused_table_mut() {
        table.focus = TableFocus::Grid;
    }
    UpdateEffect::Redraw
}

/// Run the focused table's query again on the next pump, reading again the
/// other files and buffers its sources read.
pub(super) fn run_again(stoat: &mut Stoat) -> UpdateEffect {
    on_focused_table(stoat, TableState::run_again)
}

/// Flip the focused table between its tree and its grid, or set a status
/// that says a CSV or a TSV has no tree.
pub(super) fn toggle_layout(stoat: &mut Stoat) -> UpdateEffect {
    let Some(table) = stoat.active_workspace_mut().focused_table_mut() else {
        return UpdateEffect::None;
    };
    if !table.toggle_layout() {
        stoat.set_status("tree view needs a json source");
    }
    UpdateEffect::Redraw
}

/// Open the tree row under the focused table's cursor, or step into it when
/// it is open.
pub(super) fn expand(stoat: &mut Stoat) -> UpdateEffect {
    on_focused_table(stoat, TableState::expand)
}

/// Close the tree row under the focused table's cursor, or step out to its
/// parent when it is closed.
pub(super) fn collapse(stoat: &mut Stoat) -> UpdateEffect {
    on_focused_table(stoat, TableState::collapse)
}

/// Run `act` on the focused table and redraw, or do nothing with no table
/// focused.
fn on_focused_table(stoat: &mut Stoat, act: impl FnOnce(&mut TableState)) -> UpdateEffect {
    match stoat.active_workspace_mut().focused_table_mut() {
        Some(table) => {
            act(table);
            UpdateEffect::Redraw
        },
        None => UpdateEffect::None,
    }
}
