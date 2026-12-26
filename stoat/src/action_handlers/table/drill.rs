//! The way from a record of a query's result to the source records behind it,
//! and back.

use crate::{
    action_handlers::pane,
    app::{Stoat, UpdateEffect},
    kit::drill,
    pane::{Axis, View},
    table::{
        self, TableFocus, TableId,
        derived::{self, Drilled},
    },
    term_session::ViewLocation,
    workspace::Workspace,
};
use std::sync::Arc;
use stoat_scheduler::Executor;

/// The status of a drill on a line of a result that holds a bracket.
const NOT_A_RECORD: &str = "a result record drills into its source records";

/// The status of a drill on a record that has no source records to filter for,
/// such as one that a `join` made.
const NO_FILTER: &str = "this row has no filter to its source records";

/// The status of a way back out of a layout's last pane, where no pane shows the
/// result.
const RESULT_CLOSED: &str = "the result pane is closed";

/// Drive [`ActionKind::DrillIntoRecords`](stoat_action::ActionKind::DrillIntoRecords).
/// Opens the source records behind the record at the cursor of a query's result.
///
/// The file opens in a split beside the result, under the query that
/// [`drill::back`] gives for the record, and its text takes the keys. A later
/// drill from the same result writes its query in that pane while it is on
/// screen.
///
/// The line of a bracket, and a record that no such query leads back from, each
/// say so in the status row and open nothing. A drill on a floating pane is
/// refused as a split of one is.
pub(in crate::action_handlers) fn into_records(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    let Some(from) = table::query_table_id(ws) else {
        return UpdateEffect::None;
    };
    let Some(drill) = drill_at_cursor(ws, from) else {
        return UpdateEffect::None;
    };
    if pane::refuses_on_float(stoat, "split") {
        return UpdateEffect::Redraw;
    }

    let (query, drilled) = match drill {
        Ok(drill) => drill,
        Err(status) => {
            stoat.set_status(status);
            return UpdateEffect::Redraw;
        },
    };

    // The result waits beside its records, so the chord mode that asked for them
    // would come back with it.
    stoat.set_focused_mode("normal".to_string());
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    if let Some(id) = focus_drilled(ws, from).or_else(|| open_beside(ws, executor, from)) {
        replace_query(ws, id, &query);
        ws.tables[id].drilled = Some(drilled);
    }
    UpdateEffect::Redraw
}

/// Drive [`ActionKind::DrillBack`](stoat_action::ActionKind::DrillBack). Closes the
/// focused pane of source records that a drill opened, and focuses the pane that
/// shows the result it came from.
///
/// The result can float by then, or stand in another tab or window. The last pane
/// of a layout stays open. The status row then says that the result is closed, unless
/// a pane elsewhere shows it.
///
/// The edits made in the pane stay in the file's buffer.
pub(in crate::action_handlers) fn back(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace();
    let drilled = table::query_table_id(ws).and_then(|id| ws.tables[id].drilled.as_ref());
    let Some(from) = drilled.map(|drilled| drilled.from) else {
        return UpdateEffect::None;
    };

    let closed = pane::close_focused_pane(stoat);
    match result_location(stoat.active_workspace(), from) {
        Some(at) => {
            stoat.reveal_location(at);
        },
        None if !closed => stoat.set_status(RESULT_CLOSED),
        None => {},
    }
    UpdateEffect::Redraw
}

/// The query that keeps the source records behind the record at the cursor of
/// table `from`'s result, with what the table of that query holds of the drill.
///
/// An `Err` is the status that says why the cursor's line has no such query. A
/// table that shows no result answers `None`, and so does one that shows what an
/// `into` would write.
fn drill_at_cursor(
    ws: &mut Workspace,
    from: TableId,
) -> Option<Result<(String, Drilled), &'static str>> {
    let result = ws.tables.get(from)?.derived.as_ref()?;
    let regrouped = result.regrouped?;
    let editor = ws.editors.get_mut(result.editor)?;

    // The bracket that opens the array is on line 0, so the line of a record is
    // the record's place in the result.
    let record = derived::cursor_point(editor).row as usize;
    let Some(behind) = record.checked_sub(1).and_then(|at| result.behind.get(at)) else {
        return Some(Err(NOT_A_RECORD));
    };
    let Some(behind) = behind else {
        return Some(Err(NO_FILTER));
    };

    let query = drill::back(&result.query, regrouped.step, &behind.keys);
    let drilled = Drilled {
        record,
        keyword: regrouped.keyword,
        from,
    };
    // A query that opens on the regrouping step has no text before the first
    // filter's line break.
    Some(Ok((query.trim_start_matches('\n').to_string(), drilled)))
}

/// Focus the pane on screen that an earlier drill from table `from` opened, with
/// the keys on its text, and answer the table of its query.
fn focus_drilled(ws: &mut Workspace, from: TableId) -> Option<TableId> {
    let (pane, id) = ws.panes.shown_panes().find_map(|(pane, shown)| {
        let View::Editor(editor) = shown.view else {
            return None;
        };
        let id = table::hosted(ws, editor)?;
        let drilled = ws.tables[id].drilled.as_ref()?;
        (drilled.from == from).then_some((pane, id))
    })?;

    ws.panes.set_focus(pane);
    table::leave_query(ws, pane);
    // An editor open over a cell of the pane's rows keeps the keys above, and the
    // next pump closes one that has none.
    ws.tables[id].focus = TableFocus::Grid;
    Some(id)
}

/// Open the file of table `from` in a split beside the focused pane, and answer
/// the table that holds the query of the split.
fn open_beside(ws: &mut Workspace, executor: Executor, from: TableId) -> Option<TableId> {
    let file = ws.tables[from].source.buffer()?;
    let beside = ws.panes.split(Axis::Vertical);
    ws.panes.pane_mut(beside).view = pane::buffer_editor_view(ws, executor.clone(), file);

    let View::Editor(editor) = ws.panes.pane(beside).view else {
        return None;
    };
    table::host_query(ws, executor, editor)
}

/// Where a pane shows the result of table `from`, or `None` for a table that is
/// gone and for one whose result no pane shows.
fn result_location(ws: &Workspace, from: TableId) -> Option<ViewLocation> {
    let result = ws.tables.get(from)?.derived.as_ref()?;
    ws.view_location(&View::Editor(result.editor))
}

/// Make `text` the whole query of table `id`, as an undo step of its own.
fn replace_query(ws: &Workspace, id: TableId, text: &str) {
    let Some(query) = ws.buffers.get(ws.tables[id].query_buffer) else {
        return;
    };
    let mut query = query.write().expect("buffer poisoned");
    // A press on another pane leaves the group of a query in insert mode open,
    // and the edit would join what was typed there.
    query.seal_group(Arc::from([]));

    let written = query.rope().to_string();
    if written != text {
        query.edit(0..written.len(), text);
    }
}
