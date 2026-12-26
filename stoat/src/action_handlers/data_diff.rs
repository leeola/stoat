//! The diff toggle's way into and out of a data file's diff, the change walk
//! through it, Enter's way from it to the working file's grid or editor, and
//! the data chord's swap between it and the file's text diff.

use crate::{
    action_handlers::review,
    app::{Stoat, UpdateEffect},
    buffer::BufferId,
    cursor_motion,
    data_diff::{self, DataDiffState},
    data_view::{self, DataFormat, DataKind, Presentation},
    editor_view,
    pane::{FocusTarget, View},
    table::{self, SourceFormat, TableSource, derived},
    workspace::diff,
};

/// A view a data diff opens over, and the file the diff reads.
struct Cover {
    buffer: BufferId,
    format: SourceFormat,
    /// The file's name, which the diff's tab and title read.
    name: String,
    view: View,
}

/// Close the data diff in the focused pane and put back the view it covered,
/// in normal mode, answering whether the focused pane showed a data diff.
///
/// A revision base named over the diff goes with it, as closing the text diff
/// drops one.
pub(super) fn close_focused(stoat: &mut Stoat) -> bool {
    if !take_down_focused(stoat) {
        return false;
    }
    stoat.active_workspace_mut().drop_diff_base();
    true
}

/// Close the data diff in the focused pane as [`close_focused`] does, but keep
/// a revision base named over it.
fn take_down_focused(stoat: &mut Stoat) -> bool {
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

/// Show the focused data diff's file as its text diff, answering whether the
/// focused pane showed a data diff.
///
/// The file turns to Text. A table file's grid under the diff parks and gives
/// its pane back the editor it covered, and a structured file's editor comes
/// back from under the diff itself. That editor then shows the diff view. A
/// revision base named over the data diff stays, so the text diff shows the
/// same change.
pub(super) fn show_text_diff(stoat: &mut Stoat) -> bool {
    let Some((buffer, structured)) = stoat
        .active_workspace()
        .focused_data_diff()
        .map(|diff| (diff.buffer, diff.format.structured()))
    else {
        return false;
    };
    take_down_focused(stoat);

    stoat
        .active_workspace_mut()
        .buffers
        .set_presentation(buffer, Some(Presentation::Text));
    if !structured {
        table::sync_data_views(stoat);
    }
    diff::enter_diff_view(stoat);
    true
}

/// Show the focused text diff of a data file as its data diff, answering
/// whether the focused pane showed one.
///
/// The diff view turns off and the file turns to Data View. A csv or tsv
/// file's pane shows the file's grid again, with its query kept, and the data
/// diff opens over that grid. A JSON, RON, or YAML file's diff opens over its
/// editor. A revision base and a pair stay, so the data diff shows the same
/// change.
pub(super) fn show_data_diff(stoat: &mut Stoat) -> bool {
    let ws = stoat.active_workspace();
    let FocusTarget::SplitPane = ws.focus else {
        return false;
    };
    let View::Editor(editor) = ws.panes.pane(ws.panes.focus()).view else {
        return false;
    };
    let Some(buffer) = ws
        .editors
        .get(editor)
        .filter(|editor| editor.diff_view)
        .map(|editor| editor.buffer_id)
    else {
        return false;
    };
    let Some(kind) = ws
        .buffers
        .path_for(buffer)
        .and_then(DataFormat::of)
        .map(DataFormat::kind)
    else {
        return false;
    };

    review::exit_diff_view(stoat);
    stoat
        .active_workspace_mut()
        .buffers
        .set_presentation(buffer, Some(Presentation::DataView));
    if kind == DataKind::Table {
        table::sync_data_views(stoat);
    }
    open_over_focused(stoat);
    true
}

/// Open what the focused data diff's cursor stands on, a closed fold's rows or
/// the working text's place in the view the diff covered.
///
/// On a Structured Diff's closed fold the fold opens and the diff stays.
/// Elsewhere the diff closes onto the view it covered. A grid's cursor lands
/// on the working cell under the diff's cursor, as
/// [`DataDiffState::working_cell`] finds it, and an editor's cursor on the
/// byte [`DataDiffState::working_offset`] finds.
///
/// The grid lands as
/// [`TableState::land_record`](crate::table::TableState::land_record) lands
/// it, so under the grid's query the cursor still stands on the working
/// record's cell. The editor lands as a jump does, centered when it lands
/// outside the rows the editor showed, and takes the keys from a query hosted
/// behind it. A focus that is no data diff does nothing.
pub(super) fn open(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    if ws
        .focused_data_diff_mut()
        .is_some_and(DataDiffState::open_fold_at_cursor)
    {
        return UpdateEffect::Redraw;
    }

    let Some((cell, offset)) = stoat
        .active_workspace()
        .focused_data_diff()
        .map(|diff| (diff.working_cell(), diff.working_offset()))
    else {
        return UpdateEffect::None;
    };
    close_focused(stoat);

    let table = stoat.active_workspace_mut().focused_table_mut();
    if let (Some((record, field)), Some(table)) = (cell, table) {
        table.land_record(record, field);
    }
    if let Some(offset) = offset {
        let ws = stoat.active_workspace_mut();
        let pane = ws.panes.focus();
        table::enter_text(ws, pane);
        cursor_motion::jump_to_offset(stoat, offset);
        // The editor kept the rows its last paint measured under the diff, so
        // it centers now.
        let scrolloff = stoat.settings.scrolloff.unwrap_or(3);
        if let Some(editor) = super::focused_editor_mut(stoat) {
            editor_view::land_jump(editor, scrolloff);
        }
    }
    UpdateEffect::Redraw
}

/// Show the diff of the focused data file over the view that shows it,
/// answering whether the focused pane showed a view to cover.
///
/// The view must be the grid of a csv or tsv file or the editor of a JSON,
/// RON, or YAML file, either over a buffer that presents as Data View. A
/// parked table, a database's table, an editor in a diff view or a conflict
/// view, and a file shown as Text open nothing. The diff widens its pane over
/// the tab as the text diff does, and its first read starts at once.
///
/// The covered view waits under the diff in normal mode, so a chord mode that
/// opened the diff does not come back with the view. The rows of a hosted
/// `flatten` hold that mode for an editor they show in, so they wait so too.
pub(super) fn open_over_focused(stoat: &mut Stoat) -> bool {
    let Some(cover) = table_cover(stoat).or_else(|| editor_cover(stoat)) else {
        return false;
    };

    let ws = stoat.active_workspace_mut();
    if let Some(table) = ws.focused_grid_mut() {
        table.mode = "normal".into();
    }
    let focus = ws.panes.focus();
    if let View::Editor(id) = ws.panes.pane(focus).view
        && let Some(editor) = ws.editors.get_mut(id)
    {
        editor.mode = "normal".into();
    }
    let state = DataDiffState::new(cover.buffer, cover.name, cover.format, Some(cover.view));
    let diff = ws.data_diffs.insert(state);
    ws.panes.pane_mut(focus).view = View::DataDiff(diff);
    ws.panes.widen(focus);
    data_diff::pump_data_diffs(stoat);
    true
}

/// The focused grid of a csv or tsv file whose buffer presents as Data View,
/// as a view a data diff opens over.
fn table_cover(stoat: &Stoat) -> Option<Cover> {
    let ws = stoat.active_workspace();
    let id = ws.focused_table_id()?;
    let table = ws.tables.get(id).filter(|table| !table.parked)?;
    let TableSource::File { buffer, format } = table.source else {
        return None;
    };
    let (data, shown) = data_view::presented(&ws.buffers, &stoat.settings.data_view_open, buffer)?;
    if data.kind() != DataKind::Table || shown != Presentation::DataView {
        return None;
    }

    Some(Cover {
        buffer,
        format,
        name: table.name.clone(),
        view: View::Table(id),
    })
}

/// The focused split pane's editor of a JSON, RON, or YAML file whose buffer
/// presents as Data View, as a view a data diff opens over.
///
/// An editor that shows a diff view or a conflict view already shows a change
/// of its own, so it opens nothing.
fn editor_cover(stoat: &Stoat) -> Option<Cover> {
    let ws = stoat.active_workspace();
    let FocusTarget::SplitPane = ws.focus else {
        return None;
    };
    let View::Editor(shown) = ws.panes.pane(ws.panes.focus()).view else {
        return None;
    };
    let id = derived::file_editor(ws, shown);
    let editor = ws
        .editors
        .get(id)
        .filter(|editor| !editor.diff_view && editor.conflict_view.is_none())?;
    let buffer = editor.buffer_id;
    let (_, shown) = data_view::presented(&ws.buffers, &stoat.settings.data_view_open, buffer)?;
    if shown != Presentation::DataView {
        return None;
    }

    let path = ws.buffers.path_for(buffer)?;
    let format = table::source_format(path).filter(|format| format.structured())?;
    Some(Cover {
        buffer,
        format,
        name: path.file_name()?.to_string_lossy().into_owned(),
        view: View::Editor(id),
    })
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
