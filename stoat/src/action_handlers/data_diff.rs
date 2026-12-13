//! The diff toggle's way into and out of a data file's diff.

use crate::{
    app::Stoat,
    data_diff::{self, DataDiffState},
    data_view::{self, DataKind, Presentation},
    pane::View,
    table::TableSource,
};

/// Close the data diff in the focused pane and put back the table it covered,
/// in normal mode, answering whether the focused pane showed a data diff.
pub(super) fn close_focused(stoat: &mut Stoat) -> bool {
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    if ws.focused_data_diff_id().is_none() {
        return false;
    }
    let focus = ws.panes.focus();
    data_diff::close_data_diff(ws, &executor, focus);
    stoat.set_focused_mode("normal".into());
    true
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
