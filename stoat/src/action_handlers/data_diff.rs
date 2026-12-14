//! The diff toggle's way into and out of a data file's diff, the change walk
//! through it, and Enter's way from it to the working file's grid.

use crate::{
    app::{Stoat, UpdateEffect},
    data_diff::{self, DataDiffState},
    data_view::{self, DataKind, Presentation},
    pane::View,
    table::TableSource,
};

/// Close the data diff in the focused pane and put back the table it covered,
/// in normal mode, answering whether the focused pane showed a data diff.
///
/// A revision base named over the diff goes with it, as closing the text diff
/// drops one.
pub(super) fn close_focused(stoat: &mut Stoat) -> bool {
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    if ws.focused_data_diff_id().is_none() {
        return false;
    }
    let focus = ws.panes.focus();
    data_diff::close_data_diff(ws, &executor, focus);
    ws.drop_diff_base();
    stoat.set_focused_mode("normal".into());
    true
}

/// Close the focused data diff and put the cursor of the grid it covered on
/// the working cell under the diff's cursor, as
/// [`DataDiffState::working_cell`] finds it.
///
/// The grid lands as
/// [`TableState::land_record`](crate::table::TableState::land_record) lands
/// it, so under the grid's query the cursor still stands on the working
/// record's cell. A focus that is no data diff does nothing.
pub(super) fn open(stoat: &mut Stoat) -> UpdateEffect {
    let Some(cell) = stoat
        .active_workspace()
        .focused_data_diff()
        .map(DataDiffState::working_cell)
    else {
        return UpdateEffect::None;
    };
    close_focused(stoat);

    let table = stoat.active_workspace_mut().focused_table_mut();
    if let (Some((record, field)), Some(table)) = (cell, table) {
        table.land_record(record, field);
    }
    UpdateEffect::Redraw
}

/// Show the diff of the focused table's file over the table, answering
/// whether the focused pane showed a table to cover.
///
/// The table must be the grid of a csv or tsv file whose buffer presents as
/// Data View. A parked table, a database's table, and a file shown as Text
/// open nothing. The diff widens its pane over the tab as the text diff does,
/// and its first read starts at once.
///
/// The table waits under the diff in normal mode, so a chord mode that opened
/// the diff does not come back with the table.
pub(super) fn open_over_focused(stoat: &mut Stoat) -> bool {
    let ws = stoat.active_workspace();
    let Some(id) = ws.focused_table_id() else {
        return false;
    };
    let Some(table) = ws.tables.get(id).filter(|table| !table.parked) else {
        return false;
    };
    let TableSource::File { buffer, format } = &table.source else {
        return false;
    };
    let (buffer, format) = (*buffer, *format);
    let shown = data_view::presented(&ws.buffers, &stoat.settings.data_view_open, buffer);
    if !shown.is_some_and(|(data, shown)| {
        data.kind() == DataKind::Table && shown == Presentation::DataView
    }) {
        return false;
    }
    let name = table.name.clone();

    let ws = stoat.active_workspace_mut();
    if let Some(table) = ws.tables.get_mut(id) {
        table.mode = "normal".into();
    }
    let state = DataDiffState::new(buffer, name, format, Some(View::Table(id)));
    let diff = ws.data_diffs.insert(state);
    let focus = ws.panes.focus();
    ws.panes.pane_mut(focus).view = View::DataDiff(diff);
    ws.panes.widen(focus);
    data_diff::pump_data_diffs(stoat);
    true
}

/// Walk the focused data diff's cursor to the next change, or to the previous
/// one when `forward` is false, as many changes as the pending count asks for.
///
/// Answers [`None`] when the focused pane shows no data diff, leaving the
/// pending count for the text walk. The walk goes round past the last change
/// or the first while the change walk's wrap is on, and says that it wrapped.
/// With the wrap off it stops at the end, and a walk that moves nowhere says
/// that no more changes lie that way.
pub(super) fn walk(stoat: &mut Stoat, forward: bool) -> Option<UpdateEffect> {
    stoat.active_workspace().focused_data_diff_id()?;
    let count = stoat.take_pending_count().unwrap_or(1).max(1);
    let wrap = stoat.change_walk_wrap;

    let diff = stoat.active_workspace_mut().focused_data_diff_mut()?;
    let (mut moved, mut wrapped) = (false, false);
    for _ in 0..count {
        let from = diff.cursor.0;
        if !diff.walk(forward, wrap) {
            break;
        }
        moved = true;
        wrapped |= if forward {
            diff.cursor.0 <= from
        } else {
            diff.cursor.0 >= from
        };
    }

    if !moved {
        stoat.set_status("no more changes");
    } else if wrapped {
        stoat.set_status("wrapped");
    }
    Some(UpdateEffect::Redraw)
}
