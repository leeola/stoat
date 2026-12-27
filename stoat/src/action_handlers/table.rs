//! The action that opens a table view over a data file's editor and closes it
//! back to the text.

use crate::{
    TextBuffer,
    action_handlers::{
        data::{self, PARSING, READ_ONLY},
        data_diff, pane,
    },
    app::{Stoat, UpdateEffect},
    commit_picker,
    data_view::{self, DataFormat, DataKind, Presentation},
    data_yaml,
    editor_state::EditorId,
    input_history::InputHistory,
    input_view::{InputView, SubmitTarget},
    kit::{
        check,
        chip::{self, ChipKind, Layout},
        diag::Severity,
        doc::{Format, NodeRef, csv},
        edit::{self, TextEdit, Unpinned},
        mutate::WriteSet,
        shape, style,
        syntax::{ast::Query, format, parser},
        value::Value,
    },
    lsp::sync,
    pane::{FocusTarget, View},
    paths, saved_query, structured,
    table::{
        self, CellEdit, CellRefusal, CellTarget, GridSpot, MenuEntry, QueryFacts, SourceFormat,
        TableFocus, TableLayout, TableSource, TableState, ValueEntry, ValueMenu,
        catalog::{self, JoinSide},
        derived, export, history, relation, write,
    },
    workspace::Workspace,
};
use std::sync::Arc;
use stoat_text::BufferId;

pub(super) mod drill;

/// The status a key that works on a grid cell sets under the tree layout,
/// whose cursor stands on a tree row rather than a cell.
const TREE_HINT: &str = "switch to the table layout with t";

/// The status of a catalog import on a row that stands for no file.
const NOT_A_FILE_ROW: &str = "import reads a file row";

/// The status of a join pick on the row numbers or on a detail row, where the
/// grid's cursor stands on no column.
const NOT_ON_A_COLUMN: &str = "join picks a column of the grid";

/// The status of a Data View key on a focus that shows no data file in Data
/// View.
pub(super) const NO_DATA_VIEW: &str = "no data view for this file";

/// The status of the view cycle on a CSV or TSV file or a database's relation,
/// whose Data View is its grid alone.
const ONE_VIEW: &str = "one view for this file";

/// The status of the query key on a focus with no table and no Structured Text
/// in Data View to host a query.
const NO_QUERY: &str = "no query for this file";

/// The status of a rerun on a focus with no table view and no query hosted over
/// its text.
const NO_QUERY_HERE: &str = "no query here";

/// The status of a format or a save of a query whose text does not parse.
const UNPARSED: &str = "the query does not parse";

/// The status of the apply key on a query whose last run previews no edits of
/// its file and no file of an `into`.
const NOTHING_TO_APPLY: &str = "nothing to apply";

/// The status of the Value Menu key on a record or the root above the records,
/// which have no path from a record for a clause to read.
const NO_RECORD: &str = "no record holds this value";

/// The status of the Value Menu key while the rows of a `flatten` show in
/// place of the text, which leaves the menu no value to open under.
const NEEDS_TEXT: &str = "value menu reads the file's text";

/// Switch the focused CSV or TSV file between its table and its text, or open
/// a table view over the focused JSON, NDJSON, RON, or YAML file's editor and
/// close a focused one back to the view it covers.
///
/// A CSV or TSV switch sets the buffer's presentation, so every pane over the
/// buffer follows it, and a table that gives way to the text keeps its query
/// for its return. A JSON, NDJSON, RON, or YAML table covers the editor, which
/// keeps its cursor and undo history for the close to show again. The close
/// parks the table behind the editor, and the next open over the editor shows
/// it again with its query, its sort, and its layout. A query whose run the
/// reader stopped runs again there. A focus that is neither a table nor an
/// editor of a file a table reads sets a status that says so.
///
/// The result of a query hosted in the pane gives way to the file first, so the
/// table covers the file's editor.
pub(super) fn toggle_table(stoat: &mut Stoat) -> UpdateEffect {
    leave_result(stoat);
    if stoat
        .focused_presentation()
        .is_some_and(|(format, _)| format.kind() == DataKind::Table)
    {
        return set_presentation(stoat, None);
    }

    if close_focused_table(stoat) {
        stoat.set_focused_mode("normal".to_string());
        return UpdateEffect::Redraw;
    }

    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let focus = ws.panes.focus();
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
    let id = match table::hosted(ws, editor_id) {
        Some(id) => {
            if let Some(table) = ws.tables.get_mut(id) {
                table.parked = false;
                table.focus = TableFocus::Grid;
                // A table view does not say that a run stopped short, so the rows
                // that it found would pass for all of them.
                if table.scan().is_some_and(|scan| scan.stopped) {
                    table.run_again();
                }
            }
            id
        },
        None => {
            let covered = Some(View::Editor(editor_id));
            let source = TableSource::File { buffer, format };
            table::insert_table(ws, executor, source, name, covered)
        },
    };
    ws.panes.pane_mut(focus).view = View::Table(id);
    UpdateEffect::Redraw
}

/// Show the focused data file in the presentation `to`, or in the one it does
/// not show for `None`.
///
/// The choice is the buffer's, so every pane over the buffer follows it. A CSV
/// or TSV file swaps between its table and its text. A Structured Text file
/// records the choice, and its turn to Text parks a focused table view of it
/// behind the text.
/// A file that already shows `to` stays as it is, and a focus that shows no
/// data file sets a status that says so.
///
/// A focused data diff turns to the file's text diff for Text, and a focused
/// text diff of a data file turns to its data diff for Data View, so the diff
/// follows the file's presentation.
///
/// A query hosted behind the focused text gives the keys back to the text
/// first, so the switch reads the file rather than the query. A switch that
/// changes the presentation takes the query's result, or what its `into` would
/// write, out of the pane too, which shows again once the file is back in Data
/// View.
///
/// The text that takes the place of a table has its cursor on the value under
/// the grid's cursor, whether the table was a view of its own or the rows of a
/// hosted `flatten`.
pub(super) fn set_presentation(stoat: &mut Stoat, to: Option<Presentation>) -> UpdateEffect {
    if to != Some(Presentation::DataView) && data_diff::show_text_diff(stoat) {
        return UpdateEffect::Redraw;
    }
    if to != Some(Presentation::Text) && data_diff::show_data_diff(stoat) {
        return UpdateEffect::Redraw;
    }
    leave_query(stoat);
    let Some((format, shown)) = file_presentation(stoat) else {
        stoat.set_status(NO_DATA_VIEW);
        return UpdateEffect::Redraw;
    };
    let target = to.unwrap_or(match shown {
        Presentation::DataView => Presentation::Text,
        Presentation::Text => Presentation::DataView,
    });
    if target == shown {
        return UpdateEffect::Redraw;
    }

    leave_result(stoat);
    move_covered_cursor(stoat);
    let ws = stoat.active_workspace_mut();
    if let Some(buffer) = ws.focused_buffer() {
        ws.buffers.set_presentation(buffer, Some(target));
    }
    if format.kind() == DataKind::StructuredText && target == Presentation::Text {
        close_focused_table(stoat);
    }
    table::sync_data_views(stoat);
    stoat.set_focused_mode("normal".to_string());
    UpdateEffect::Redraw
}

/// The data format of the file that the focused pane is about and how that file
/// shows, or `None` when the pane shows no data file.
///
/// The CSV text that a query's `into` would write has no format of its own, as
/// [`BufferRegistry::data_name`] tells, so the file that the query reads answers
/// for the pane.
///
/// [`BufferRegistry::data_name`]: crate::buffer_registry::BufferRegistry::data_name
fn file_presentation(stoat: &Stoat) -> Option<(DataFormat, Presentation)> {
    stoat.focused_presentation().or_else(|| {
        let ws = stoat.active_workspace();
        let table = &ws.tables[table::query_table_id(ws)?];
        let open = &stoat.settings.data_view_open;
        data_view::presented(&ws.buffers, open, table.source.buffer()?)
    })
}

/// Move the focused grid's or data diff's cursor `rows` rows and `columns`
/// columns, each times the count typed before the key.
///
/// The grid is the one [`Workspace::focused_grid`] answers, a table view's or
/// the rows that a hosted `flatten` shows in place of its text.
pub(super) fn step(stoat: &mut Stoat, rows: isize, columns: isize) -> UpdateEffect {
    let count = isize::try_from(super::arming_count(stoat)).unwrap_or(isize::MAX);
    let (rows, columns) = (rows.saturating_mul(count), columns.saturating_mul(count));

    if let Some(diff) = stoat.active_workspace_mut().focused_data_diff_mut() {
        diff.move_cursor(rows, columns);
        return UpdateEffect::Redraw;
    }
    on_focused_grid(stoat, |table| table.move_cursor(rows, columns))
}

/// Put the cursor of the grid or data diff that [`step`] moves on `row` and
/// `column`, keeping its own row or column where one is [`None`], and stopping
/// on the last of either.
pub(super) fn jump(stoat: &mut Stoat, row: Option<usize>, column: Option<usize>) -> UpdateEffect {
    if let Some(diff) = stoat.active_workspace_mut().focused_data_diff_mut() {
        diff.cursor_to(row, column);
        return UpdateEffect::Redraw;
    }
    on_focused_grid(stoat, |table| table.cursor_to(row, column))
}

/// Move the cursor of the grid or data diff that [`step`] moves `pages` pages
/// of the rows it shows, down for a positive count and up for a negative one.
pub(super) fn page(stoat: &mut Stoat, pages: isize) -> UpdateEffect {
    if let Some(diff) = stoat.active_workspace_mut().focused_data_diff_mut() {
        let rows = isize::try_from(diff.viewport.max(1)).unwrap_or(isize::MAX);
        diff.move_cursor(pages.saturating_mul(rows), 0);
        return UpdateEffect::Redraw;
    }
    on_focused_grid(stoat, |table| {
        let rows = isize::try_from(table.viewport.0.max(1)).unwrap_or(isize::MAX);
        table.move_cursor(pages.saturating_mul(rows), 0);
    })
}

/// Give the focused table's query the keys in insert mode, with its cursor at
/// the end of its text.
pub(super) fn edit_query(stoat: &mut Stoat) -> UpdateEffect {
    type_into_query(stoat, usize::MAX)
}

/// Give the focused table's query the keys in normal mode, or the query of the
/// focused Structured Text.
///
/// A JSON, NDJSON, RON, or YAML editor in Data View hosts the query of the
/// table parked behind its text, which the first focus parks there. The text
/// keeps its own cursor and mode under the query. Any other focus sets a status
/// that says it has no query.
pub(crate) fn focus_query(stoat: &mut Stoat) -> UpdateEffect {
    if let Some(table) = stoat.active_workspace_mut().focused_table_mut() {
        // The grid waits under the query, so the chord mode that reached this
        // key would come back with it.
        table.mode = "normal".to_string();
        table.focus = TableFocus::Query;
        stoat.set_focused_mode("normal".to_string());
        return UpdateEffect::Redraw;
    }

    leave_query(stoat);
    let structured = file_presentation(stoat).is_some_and(|(format, shown)| {
        format.kind() == DataKind::StructuredText && shown == Presentation::DataView
    });
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let editor = match (ws.focus, &ws.panes.pane(ws.panes.focus()).view) {
        (FocusTarget::SplitPane, View::Editor(editor)) if structured => Some(*editor),
        _ => None,
    };

    // The text waits under the query, and so do the rows of a `flatten`, so the
    // chord mode that reached this key would come back with either.
    let hosted = editor.and_then(|editor| {
        if let Some(text) = ws.editors.get_mut(editor) {
            text.mode = "normal".to_string();
        }
        table::host_query(ws, executor, editor)
    });
    let Some(table) = hosted.and_then(|id| ws.tables.get_mut(id)) else {
        stoat.set_status(NO_QUERY);
        return UpdateEffect::Redraw;
    };
    table.mode = "normal".to_string();
    table.focus = TableFocus::Query;
    stoat.set_focused_mode("normal".to_string());
    UpdateEffect::Redraw
}

/// Leave the focused table's query in normal mode and give the grid the keys,
/// or give the keys of a Structured Text pane back to its text from the query
/// it hosts.
///
/// The mode is set while the query still holds the focus, so it lands on the
/// query's editor rather than on the grid or the text.
pub(crate) fn focus_grid(stoat: &mut Stoat) -> UpdateEffect {
    let Some(id) = table::query_table_id(stoat.active_workspace()) else {
        return UpdateEffect::None;
    };
    stoat.set_focused_mode("normal".to_string());
    if let Some(table) = stoat.active_workspace_mut().tables.get_mut(id) {
        table.focus = TableFocus::Grid;
    }
    UpdateEffect::Redraw
}

/// Leave the query of the focused split pane as [`table::leave_query`] does, and
/// answer whether the keys moved.
///
/// A view switch reads the file the pane shows, which the query's scratch
/// buffer is not, so each switch calls this first, as a press on the text
/// does.
pub(crate) fn leave_query(stoat: &mut Stoat) -> bool {
    let ws = stoat.active_workspace_mut();
    let FocusTarget::SplitPane = ws.focus else {
        return false;
    };
    let pane = ws.panes.focus();
    table::leave_query(ws, pane)
}

/// Put the file's text in the focused split pane in place of its query's result
/// or of what the query's `into` would write, as [`derived::show_source`] does.
///
/// Either has no file and goes with the query's table, so a view switch calls this
/// before it takes the pane's editor. The next [`table::pump_tables`] shows it
/// again when the pane still shows the file's Structured Text.
fn leave_result(stoat: &mut Stoat) {
    let ws = stoat.active_workspace_mut();
    if let Some(id) = table::query_table_id(ws) {
        derived::show_source(ws, id);
    }
}

/// Leave the focused table's query in normal mode and give its catalog panel
/// the keys.
///
/// A table with no catalog, or one whose pane draws no panel, keeps its focus.
pub(crate) fn focus_catalog(stoat: &mut Stoat) -> UpdateEffect {
    let shown = stoat
        .active_workspace()
        .focused_table()
        .and_then(|table| table.catalog.as_ref())
        .is_some_and(|catalog| catalog.shown);
    if !shown {
        return UpdateEffect::None;
    }

    stoat.set_focused_mode("normal".to_string());
    if let Some(table) = stoat.active_workspace_mut().focused_table_mut() {
        table.focus = TableFocus::Catalog;
    }
    UpdateEffect::Redraw
}

/// Select the focused table's next catalog row, or its previous one when
/// `down` is unset.
pub(super) fn catalog_step(stoat: &mut Stoat, down: bool) -> UpdateEffect {
    on_focused_table(stoat, |table| {
        if let Some(catalog) = &mut table.catalog {
            catalog.step(down);
        }
    })
}

/// Show the relation of the focused table's selected catalog row in its pane,
/// and keep the catalog and its keys on the table that shows it.
///
/// The row of the database, of a schema, of the files heading, or of a file
/// stands for no relation, so it shows nothing.
pub(super) fn catalog_open(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    let target = ws.panes.focus();
    let Some(table) = ws.focused_table_mut() else {
        return UpdateEffect::None;
    };
    let Some(selected) = table
        .catalog
        .as_ref()
        .and_then(|catalog| catalog.rows.get(catalog.selected))
        .and_then(|row| row.relation.clone())
    else {
        return UpdateEffect::None;
    };
    // The table goes when `show_relation` replaces it, so the catalog comes
    // off it first.
    let Some(catalog) = table.catalog.take() else {
        return UpdateEffect::None;
    };

    let id = relation::show_relation(stoat, target, &catalog.database, Some(selected));
    if let Some(table) = stoat.active_workspace_mut().tables.get_mut(id) {
        table.catalog = Some(catalog);
        table.focus = TableFocus::Catalog;
    }
    UpdateEffect::Redraw
}

/// Import the file of the focused table's selected catalog row into the
/// catalog's database, or set a status that says why none starts.
///
/// Only the row of a file imports, and only while no write of the table is
/// going. The written table then takes the pane with the catalog.
pub(super) fn catalog_import(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace();
    let Some(id) = ws.focused_table_id() else {
        return UpdateEffect::None;
    };
    let table = &ws.tables[id];
    let Some(catalog) = &table.catalog else {
        return UpdateEffect::None;
    };

    let selected = catalog.rows.get(catalog.selected);
    let Some(file) = selected.and_then(|row| row.file.clone()) else {
        stoat.set_status(NOT_A_FILE_ROW);
        return UpdateEffect::Redraw;
    };
    if table.writing() {
        stoat.set_status(write::WRITE_RUNNING);
        return UpdateEffect::Redraw;
    }

    let database = catalog.database.clone();
    write::import_file(stoat, id, &file, &database);
    UpdateEffect::Redraw
}

/// Open the prompt for the name of a new table that the focused table view's
/// query writes its rows into.
///
/// The prompt opens empty in insert mode, and its Enter and Escape are the
/// keys every one-line prompt shares.
///
/// See also:
/// - [`table_name_submit`] for what Enter does with the name.
pub(super) fn catalog_new(stoat: &mut Stoat) -> UpdateEffect {
    if stoat.table_name_input.is_some() || stoat.active_workspace().focused_table().is_none() {
        return UpdateEffect::None;
    }

    let executor = stoat.executor.clone();
    let input = InputView::create(
        stoat.active_workspace_mut(),
        executor,
        SubmitTarget::TableName,
        "",
        "insert",
    );
    stoat.table_name_input = Some(input);
    UpdateEffect::Redraw
}

/// Submit the table name prompt, reporting whether it was open.
///
/// A blank name closes the prompt with the query unchanged. A name that the
/// query checker refuses in the step `into <name>` sets the status to the
/// first error's message and keeps the prompt for another try. Any other name
/// closes the prompt, adds the step to the focused table's query as one undo
/// step, and gives the grid the keys, where Enter applies the write.
pub(super) fn table_name_submit(stoat: &mut Stoat) -> bool {
    let Some(input) = stoat.table_name_input.take() else {
        return false;
    };
    let name = input.text(stoat.active_workspace()).trim().to_string();
    let step = (!name.is_empty()).then(|| format!("into {name}"));
    if let Some(message) = step.as_deref().and_then(step_error) {
        stoat.set_status(message);
        stoat.table_name_input = Some(input);
        return true;
    }

    // The prompt's editor holds the focused mode while the prompt is open, so
    // it goes before the grid takes the keys in normal mode.
    input.dispose(stoat.active_workspace_mut());
    if let Some(step) = step {
        write_query(stoat, |text, query| Ok(edit::add_step(text, query, &step)));
        focus_grid(stoat);
    }
    true
}

/// The message of the first error the query checker gives `step` as a query
/// of its own, or `None` when it reads clean.
fn step_error(step: &str) -> Option<String> {
    check::check(step)
        .into_iter()
        .find(|diagnostic| diagnostic.code.severity() == Severity::Error)
        .map(|diagnostic| diagnostic.message)
}

/// Close the table name prompt with the query unchanged, reporting whether it
/// was open.
pub(super) fn table_name_cancel(stoat: &mut Stoat) -> bool {
    let Some(input) = stoat.table_name_input.take() else {
        return false;
    };
    input.dispose(stoat.active_workspace_mut());
    true
}

/// Run the focused table's query again on the next pump, reading again the
/// other files and buffers its sources read.
pub(super) fn run_again(stoat: &mut Stoat) -> UpdateEffect {
    on_focused_table(stoat, TableState::run_again)
}

/// Run the query of the focused table view, or the one hosted over the focused
/// text, again on the next pump, or set a status that says there is none.
///
/// The run reads the file as it stands, so its preview takes the place of one
/// that was refused because the file had changed under it.
///
/// See also:
/// - [`run_again`] for the key of a table view's grid.
pub(super) fn run_query_again(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    let id = table::query_table_id(ws);
    match id.and_then(|id| ws.tables.get_mut(id)) {
        Some(table) => table.run_again(),
        None => stoat.set_status(NO_QUERY_HERE),
    }
    UpdateEffect::Redraw
}

/// Show the records that the filters of the focused query could not judge among its
/// matches in the file's text, or hide them again.
///
/// The choice stands for the runs that follow too. A status says so where the last run
/// skipped none, and where its result is no text that could show them, such as the groups
/// of a `group` or the items of an `at`.
pub(super) fn toggle_skipped(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    let id = table::query_table_id(ws);
    let Some(table) = id.and_then(|id| ws.tables.get_mut(id)) else {
        stoat.set_status(NO_QUERY_HERE);
        return UpdateEffect::Redraw;
    };

    if let Some(shown) = table.skips_shown() {
        table.show_skipped = !shown;
        return UpdateEffect::Redraw;
    }

    let skipped = table
        .run_report()
        .is_some_and(|report| !report.skipped.is_empty());
    stoat.set_status(match skipped {
        true => "skipped records show only among whole records",
        false => "no skipped records",
    });
    UpdateEffect::Redraw
}

/// Flip the focused table between its tree and its grid, or set a status
/// that lists the formats with a tree when its source has none.
pub(super) fn toggle_layout(stoat: &mut Stoat) -> UpdateEffect {
    let Some(table) = stoat.active_workspace_mut().focused_table_mut() else {
        return UpdateEffect::None;
    };
    if !table.toggle_layout() {
        let formats = SourceFormat::structured_words();
        stoat.set_status(format!("tree view needs a {formats} source"));
    }
    UpdateEffect::Redraw
}

/// Show the focused table in `layout`, by [`toggle_layout`] when it shows the
/// other one.
pub(crate) fn set_layout(stoat: &mut Stoat, layout: TableLayout) -> UpdateEffect {
    match stoat.active_workspace().focused_table() {
        Some(table) if table.layout != layout => toggle_layout(stoat),
        _ => UpdateEffect::None,
    }
}

/// Step the focused structured file's Data View one view on, from its text to
/// its tree, from the tree to the grid, and from the grid back to the text.
///
/// The text gives way to a table of its buffer, which opens as the tree and
/// covers the editor, so the step from the grid shows the same editor with its
/// undo history. A table whose grid is its only view keeps it, as a CSV's, a
/// TSV's, or a database's does, and so does a CSV or TSV file's text, each
/// with a status that says so. Any other focus sets a status that it shows no
/// Data View.
///
/// The value under the cursor stays under it. The tree opens on the row of
/// the value the text cursor stood in, with the rows above it open, the grid
/// takes the cell of the tree row's value, and the text cursor goes to the
/// first byte of the value under the grid's cursor. A value the table's
/// query left out leaves the cursor of the next view where it was.
///
/// A query hosted behind the focused text gives the keys back to the text
/// first, and the tree that opens shows that query. The rows of its `flatten`
/// that show in place of the text count as the text here, and their cell cursor
/// as the text cursor. A result of the query gives way to the file's text, and
/// shows again after the step back to it.
pub(super) fn cycle_view(stoat: &mut Stoat) -> UpdateEffect {
    leave_query(stoat);
    leave_result(stoat);
    let table = stoat
        .active_workspace()
        .focused_table()
        .map(|table| (table.source.structured(), table.layout));
    let shown = stoat
        .focused_presentation()
        .map(|(format, shown)| (format.kind(), shown));

    let status = match (table, shown) {
        (Some((true, TableLayout::Tree)), _) => {
            return on_focused_table(stoat, TableState::tree_to_grid);
        },
        (Some((true, TableLayout::Grid)), _) => {
            move_covered_cursor(stoat);
            return toggle_table(stoat);
        },
        (None, Some((DataKind::StructuredText, Presentation::DataView))) => {
            move_covered_cursor(stoat);
            return show_structured(stoat, TableLayout::Tree);
        },
        (Some(_), _) | (None, Some((DataKind::Table, _))) => ONE_VIEW,
        (None, Some((DataKind::StructuredText, Presentation::Text)) | None) => NO_DATA_VIEW,
    };
    stoat.set_status(status);
    UpdateEffect::Redraw
}

/// Move the cursor of the editor that the focused grid covers to the value
/// under the grid's cursor, where the view that shows the editor again finds
/// it.
///
/// The grid is the one [`Workspace::focused_grid`] answers, so the text under
/// the rows of a hosted `flatten` takes the place of their cursor too.
fn move_covered_cursor(stoat: &mut Stoat) {
    let ws = stoat.active_workspace_mut();
    let Some(table) = ws.focused_grid_id().and_then(|id| ws.tables.get(id)) else {
        return;
    };
    let Some(View::Editor(editor_id)) = table.covered else {
        return;
    };
    if let Some(editor) = ws.editors.get_mut(editor_id) {
        table.move_text_cursor(editor);
    }
}

/// Cover the focused Structured Text with a table of its buffer in `layout`,
/// with the cursor on the value under the text cursor.
///
/// The table opens as the step of [`cycle_view`] from the text opens it, and
/// a grid shows from the first paint. The focus must be the editor of a
/// structured file in Data View, which is where the header strip draws its
/// view switch.
pub(crate) fn show_structured(stoat: &mut Stoat, layout: TableLayout) -> UpdateEffect {
    let effect = toggle_table(stoat);
    seek_covered_cursor(stoat);
    set_layout(stoat, layout);
    effect
}

/// Have the focused table open on the value under the cursor of the editor
/// it covers, once its run over the editor's text ends.
fn seek_covered_cursor(stoat: &mut Stoat) {
    let Some(table) = stoat.active_workspace().focused_table() else {
        return;
    };
    let Some(View::Editor(editor_id)) = table.covered else {
        return;
    };
    let offset = stoat.newest_cursor_offset(editor_id);
    if let Some(table) = stoat.active_workspace_mut().focused_table_mut() {
        table.seek = offset;
    }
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

/// Open the detail rows of the row whose number the focused table's cursor
/// stands on, or put the cursor on the row's first cell.
pub(super) fn open_row(stoat: &mut Stoat) -> UpdateEffect {
    on_focused_table(stoat, TableState::open_detail)
}

/// Close the focused table's open row when its cursor stands on that row, and
/// leave the cursor on the row's number.
pub(super) fn close_row(stoat: &mut Stoat) -> UpdateEffect {
    on_focused_table(stoat, TableState::close_detail)
}

/// Add the value of the detail row under the focused table's cursor as a
/// column, by a `derive` step in the table's query named by the value's field.
///
/// A detail row no query reads by name, a nested column's own row or an
/// element, sets a status that says there is no path to add, and a path whose
/// names are each taken by a column or no plain name sets one that says no
/// name is free. Either writes nothing.
pub(super) fn add_column(stoat: &mut Stoat) -> UpdateEffect {
    let Some(table) = stoat.active_workspace().focused_table() else {
        return UpdateEffect::None;
    };
    let Some(path) = table
        .detail()
        .and_then(|detail| table.details[detail].add.clone())
    else {
        stoat.set_status("no path to add here");
        return UpdateEffect::Redraw;
    };

    let taken: Vec<String> = table
        .result
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    write_query(stoat, |text, query| {
        let taken: Vec<&str> = taken.iter().map(String::as_str).collect();
        let step = edit::derive_step(&path, &taken, chip::row_alias(query))
            .ok_or("no free name for this path")?;
        Ok(edit::add_step(text, query, &step))
    })
}

/// Turn the sort on the focused table's cursor column one step, from none to
/// ascending, to descending, and to none again, in the table's query.
pub(super) fn sort(stoat: &mut Stoat) -> UpdateEffect {
    write_at_cursor(stoat, |text, query, column, _| {
        Ok(edit::toggle_sort(text, query, column))
    })
}

/// Add a filter step to the focused table's query that keeps the rows whose
/// cursor column holds the value under the cursor, or drops them when
/// `negate` is set.
pub(super) fn filter(stoat: &mut Stoat, negate: bool) -> UpdateEffect {
    write_at_cursor(stoat, |text, query, column, value| {
        let column = edit::column_text(column, chip::row_alias(query));
        let step = edit::filter_step(&column, negate, value);
        Ok(edit::add_step(text, query, &step))
    })
}

/// Remove the clause of the last chip on the focused table's cursor column
/// from its query, or set a status that says the column has none.
pub(super) fn remove_chip(stoat: &mut Stoat) -> UpdateEffect {
    write_at_cursor(stoat, |text, query, column, _| {
        let chips = chip::chips(text, query, Layout::Text);
        let last = chips
            .iter()
            .rev()
            .find(|chip| chip.column.as_deref() == Some(column))
            .ok_or("no chip on this column")?;
        Ok(edit::remove_chip(text, query, last))
    })
}

/// Remove the clause of the chip at `index` of the focused table's query, in
/// the order its chip strip lists them.
///
/// The chips are listed from the query's text as it stands, so an index past
/// them sets a status and writes nothing.
pub(crate) fn remove_chip_at(stoat: &mut Stoat, index: usize) -> UpdateEffect {
    write_query(stoat, |text, query| {
        let chips = chip::chips(text, query, Layout::Text);
        let chip = chips.get(index).ok_or("no chip there")?;
        Ok(edit::remove_chip(text, query, chip))
    })
}

/// Hold the focused table's cursor column of its relation as a join side, or
/// write the join of the held side with it into the table's query.
///
/// The first pick holds its side on the view's catalog, which goes with the
/// catalog to the next relation the panel shows. A pick on a relation other
/// than the held side's replaces the query's whole text with the join of the
/// two, as one undo step, holds both sides, and starts the count of the join's
/// matching rows that the box reports. A pick on the held side's own relation
/// takes the held side's place, and drops any report.
///
/// A cursor on the row numbers or on a detail row stands on no column, so it
/// sets a status that says why and holds nothing.
pub(super) fn join_pick(stoat: &mut Stoat) -> UpdateEffect {
    let Some(table) = stoat.active_workspace().focused_table() else {
        return UpdateEffect::None;
    };
    if table.spot != GridSpot::Cell {
        stoat.set_status(NOT_ON_A_COLUMN);
        return UpdateEffect::Redraw;
    }
    let (
        TableSource::Database {
            relation: Some(relation),
            ..
        },
        Some(_),
        Some(column),
    ) = (
        &table.source,
        &table.catalog,
        table.result.columns.get(table.cursor.1),
    )
    else {
        return UpdateEffect::None;
    };

    let picked = JoinSide {
        relation: relation.clone(),
        column: column.path.clone(),
    };
    let held = table
        .join()
        .map(|(first, _)| first.clone())
        .filter(|first| first.relation != picked.relation);
    let join = match held {
        Some(first) => {
            let text = catalog::join_text(&first, &picked);
            write_query(stoat, |query, _| {
                Ok(TextEdit {
                    range: 0..query.len(),
                    text,
                })
            });
            (first, Some(picked))
        },
        None => (picked, None),
    };
    let effect = on_focused_table(stoat, |table| {
        if let Some(catalog) = &mut table.catalog {
            catalog.set_join(Some(join));
        }
    });
    if let Some(id) = stoat.active_workspace().focused_table_id() {
        catalog::count_join(stoat, id);
    }
    effect
}

/// Drop the join sides that the focused table's catalog holds, the box that
/// shows them, and the count its report waits on.
pub(super) fn join_drop(stoat: &mut Stoat) -> UpdateEffect {
    on_focused_table(stoat, |table| {
        if let Some(catalog) = &mut table.catalog {
            catalog.set_join(None);
        }
    })
}

/// Undo the focused table's last query edit, whether typed into the query or
/// written by a grid key.
pub(super) fn undo_query(stoat: &mut Stoat) -> UpdateEffect {
    step_query_history(stoat, |query| query.undo().is_some())
}

/// Redo the focused table's query edit that the last undo took back.
pub(super) fn redo_query(stoat: &mut Stoat) -> UpdateEffect {
    step_query_history(stoat, |query| query.redo().is_some())
}

/// Rewrite the focused table's query in Kit's layout as one edit, or set a
/// status that says it does not parse.
///
/// A query already in the layout takes no edit.
pub(super) fn format_query(stoat: &mut Stoat) -> UpdateEffect {
    write_query(stoat, |text, _| match format::format(text) {
        Ok(formatted) if formatted != text => Ok(TextEdit {
            range: 0..text.len(),
            text: formatted,
        }),
        Ok(_) => Ok(TextEdit::default()),
        Err(_) => Err(UNPARSED),
    })
}

/// Save the focused table's query in the workspace as the query `name`, and set a
/// status that says so, or why nothing was saved.
///
/// The table is the one [`table::query_table_id`] answers. Its Query Editor keeps its
/// text as it stands.
pub(super) fn save_query(stoat: &mut Stoat, name: &str) -> UpdateEffect {
    let ws = stoat.active_workspace();
    let saved = text_to_save(ws).and_then(|text| {
        saved_query::save(&*stoat.fs_host, &ws.git_root, name, &text)
            .map_err(|error| error.to_string())
    });
    stoat.set_status(match saved {
        Ok(()) => format!("saved {name} in .stoat/queries"),
        Err(refusal) => refusal,
    });
    UpdateEffect::Redraw
}

/// The text the focused table's query saves as, or the status that says why it does
/// not save.
///
/// A query with no `from` reads the file it stands over, so its text takes one with
/// the file's path from the workspace root. Over a database it takes none, since two
/// attached databases can hold a relation of one name.
///
/// A query whose text leaves a source open does not save, since it could read another
/// source once it runs again. What a bare name reads depends on the buffers that are
/// open and the files the workspace holds. A query inside it that has no `from` reads
/// the file it stands over, and a `from` of another source says nothing of that file.
fn text_to_save(ws: &Workspace) -> Result<String, String> {
    let table = table::query_table_id(ws)
        .and_then(|id| ws.tables.get(id))
        .ok_or(NO_QUERY)?;
    let query = ws
        .buffers
        .get(table.query_buffer)
        .filter(|_| !table.query_blank(&ws.buffers))
        .ok_or("the query is blank")?;
    let mut text = query.read().expect("buffer poisoned").rope().to_string();

    let parse = parser::parse(&text);
    if !parse.diagnostics.is_empty() {
        return Err(UNPARSED.to_string());
    }

    let file = table
        .source
        .buffer()
        .and_then(|buffer| ws.buffers.path_for(buffer))
        .map(|file| paths::display_relative_with_home(file, &ws.git_root, None));
    if let Some(source) = edit::unpinned(&parse.node, file.as_deref()) {
        let open = match source {
            Unpinned::Bare(name) => format!("{} is a bare name", name.name),
            Unpinned::Implied => "a query in it has no from".to_string(),
        };
        return Err(format!(
            "{open}: a saved query reads a file path or a schema.table"
        ));
    }

    if let Some(file) = file {
        let source = edit::add_source(&text, &parse.node, &file);
        text.replace_range(source.range, &source.text);
    }
    Ok(text)
}

/// Start the write of the `into` that ends the focused query, into a table or a
/// file, or set a status that says why there is none to start.
///
/// The query of a table view writes either. One hosted over a file's text writes
/// a file alone, as [`export::apply`] describes.
pub(super) fn apply(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace();
    let output = table::query_table_id(ws)
        .and_then(|id| ws.tables.get(id))
        .and_then(|table| table.previewed_output(&ws.buffers));
    match output {
        Some(_) => export::apply(stoat),
        None => write::apply(stoat),
    }
    UpdateEffect::Redraw
}

/// Start the import of the focused table's data file into the workspace's
/// database, or set a status that says why none starts.
///
/// A query hosted behind the focused text gives the keys back to the text
/// first, and the import reads the file through the table that hosts the
/// query.
pub(super) fn import(stoat: &mut Stoat) -> UpdateEffect {
    leave_query(stoat);
    write::import(stoat);
    UpdateEffect::Redraw
}

/// Take the focused table's Import Notice down, leaving its file raw.
pub(super) fn close_notice(stoat: &mut Stoat) -> UpdateEffect {
    on_focused_table(stoat, |table| table.notice = false)
}

/// Open the Column Menu on the focused table's cursor column, under the table
/// layout only.
pub(super) fn open_menu(stoat: &mut Stoat) -> UpdateEffect {
    let Some(table) = stoat.active_workspace_mut().focused_table_mut() else {
        return UpdateEffect::None;
    };
    if table.layout == TableLayout::Tree {
        stoat.set_status(TREE_HINT);
        return UpdateEffect::Redraw;
    }
    table.open_menu();
    UpdateEffect::Redraw
}

/// Select the next entry of the focused table's Column Menu, or of the Value
/// Menu open over the focused Structured Text, or the previous entry when
/// `forward` is unset.
pub(super) fn step_menu(stoat: &mut Stoat, forward: bool) -> UpdateEffect {
    on_query_table(stoat, |table| table.step_menu(forward))
}

/// Close the focused table's Column Menu and give the grid the keys, or close
/// the Value Menu open over the focused Structured Text and give the text the
/// keys.
pub(super) fn close_menu(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    if let Some(id) = table::query_table_id(ws) {
        table::unpick(ws, id);
    }
    on_query_table(stoat, TableState::close_menu)
}

/// Carry out the focused table's selected Column Menu entry and close the
/// menu.
///
/// A clause entry writes its step as one edit of the query. The two sorts turn
/// the column's key to their direction where it stands, or add it. A
/// `contains` and an `in` then give the query the keys in insert mode inside
/// the text or the list they leave empty.
///
/// A Value Menu open over the focused Structured Text carries out its selected
/// row instead and gives the keys back to the text.
pub(super) fn accept_menu(stoat: &mut Stoat) -> UpdateEffect {
    if let Some(menu) = take_value_menu(stoat) {
        return accept_value_menu(stoat, &menu);
    }

    let Some(table) = stoat.active_workspace_mut().focused_table_mut() else {
        return UpdateEffect::None;
    };
    let Some(menu) = table.menu.as_ref() else {
        return UpdateEffect::None;
    };
    let entry = menu.entries[menu.selected];
    let column = table
        .result
        .columns
        .get(menu.column)
        .map(|column| column.name.clone());
    let step = table.menu_step(entry);
    table.close_menu();
    let Some(column) = column else {
        return UpdateEffect::Redraw;
    };

    match (entry, step) {
        (MenuEntry::Hide, _) => {
            table.hide_column(column);
            UpdateEffect::Redraw
        },
        (MenuEntry::ShowHidden, _) => {
            table.show_hidden();
            UpdateEffect::Redraw
        },
        (MenuEntry::SortUp | MenuEntry::SortDown, _) => {
            let descending = entry == MenuEntry::SortDown;
            write_query(stoat, |text, query| {
                Ok(edit::sort_by(text, query, &column, descending))
            })
        },
        (MenuEntry::Contains, Some(step)) => {
            let hole = step.find("\"\"").map_or(step.len(), |quotes| quotes + 1);
            add_step_and_type(stoat, &step, hole)
        },
        (MenuEntry::In, Some(step)) => {
            let hole = step.rfind("[]").map_or(step.len(), |brackets| brackets + 1);
            add_step_and_type(stoat, &step, hole)
        },
        (_, Some(step)) => write_query(stoat, |text, query| Ok(edit::add_step(text, query, &step))),
        (_, None) => UpdateEffect::Redraw,
    }
}

/// Close the Value Menu open over the focused Structured Text and give the
/// keys back to the text, and answer whether a menu was open.
///
/// A press anywhere closes the menu before it goes where it lands, since the
/// menu reads only its own keys. A press on another pane or window would
/// otherwise leave the menu holding the keys of a pane the press moved off.
pub(crate) fn dismiss_value_menu(stoat: &mut Stoat) -> bool {
    take_value_menu(stoat).is_some()
}

/// Take the Value Menu open over the focused Structured Text off its table
/// and give the keys back to the text.
fn take_value_menu(stoat: &mut Stoat) -> Option<ValueMenu> {
    let ws = stoat.active_workspace_mut();
    let id = table::query_table_id(ws)?;
    let table = ws.tables.get_mut(id)?;
    let menu = table.value_menu.take()?;
    table.focus = TableFocus::Grid;
    table::unpick(ws, id);
    Some(menu)
}

/// Carry out `menu`'s selected row, a clause written into the hosted query as
/// one edit, or the copy of the value's path.
///
/// The sort turns the path's key ascending where it stands, or adds it, as the
/// Column Menu's sort does.
fn accept_value_menu(stoat: &mut Stoat, menu: &ValueMenu) -> UpdateEffect {
    let entry = menu.entries[menu.selected];
    match (entry, menu.clause(entry)) {
        (ValueEntry::CopyPath, _) => {
            data::copy_to_clipboard(stoat, &menu.full_path);
            UpdateEffect::Redraw
        },
        (ValueEntry::Sort, _) => write_query(stoat, |text, query| {
            Ok(edit::sort_by(text, query, &menu.path, false))
        }),
        (_, Some(clause)) => write_query(stoat, |text, query| {
            Ok(edit::add_step(text, query, &clause))
        }),
        (_, None) => UpdateEffect::Redraw,
    }
}

/// Open the Value Menu on the value under the cursor of the focused
/// Structured Text and give the menu the keys.
///
/// The menu opens on the table whose query is [`table::hosted`] behind the
/// text, which parks there first when the file has none. A query that holds
/// the keys gives them back to the text first, so the menu reads the value
/// under the text's cursor.
///
/// Any other focus, a file whose last edit is still parsing, a value no record
/// holds, and the rows of a hosted `flatten` in place of the text open no menu
/// and set a status that says so.
///
/// The value stands on the picked ground until the menu closes.
pub(crate) fn open_value_menu(stoat: &mut Stoat) -> UpdateEffect {
    leave_query(stoat);
    let (editor, menu) = match value_menu(stoat) {
        Ok(opened) => opened,
        Err(status) => {
            stoat.set_status(status);
            return UpdateEffect::Redraw;
        },
    };

    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let Some(id) = table::host_query(ws, executor, editor) else {
        return UpdateEffect::Redraw;
    };
    let marks = ws
        .editors
        .get(editor)
        .and_then(|text| ws.buffers.get(text.buffer_id))
        .map(|buffer| menu.marks(&buffer.read().expect("buffer poisoned").snapshot));
    if let Some(text) = ws.editors.get_mut(editor) {
        text.pick_marks = marks.map(Arc::new);
    }
    let table = &mut ws.tables[id];
    table.value_menu = Some(menu);
    table.focus = TableFocus::Menu;
    UpdateEffect::Redraw
}

/// The editor of the focused Structured Text and the Value Menu of the value
/// under its cursor, or the status that says why [`open_value_menu`] opens
/// none.
fn value_menu(stoat: &mut Stoat) -> Result<(EditorId, ValueMenu), &'static str> {
    let text_shown = stoat.focused_presentation().is_some_and(|(format, shown)| {
        format.kind() == DataKind::StructuredText && shown == Presentation::DataView
    });
    let ws = stoat.active_workspace();
    let editor = match (ws.focus, &ws.panes.pane(ws.panes.focus()).view) {
        (FocusTarget::SplitPane, View::Editor(editor)) if text_shown => *editor,
        _ => return Err(NO_DATA_VIEW),
    };
    if ws.focused_flatten().is_some() {
        return Err(NEEDS_TEXT);
    }
    let buffer = ws.editors.get(editor).ok_or(NO_DATA_VIEW)?.buffer_id;
    let doc = structured::standing_doc(ws, buffer).ok_or(PARSING)?;

    let offset = stoat.newest_cursor_offset(editor).ok_or(NO_DATA_VIEW)?;
    let ws = stoat.active_workspace();
    let alias = table::hosted(ws, editor).and_then(|id| ws.tables[id].alias.as_deref());
    let menu = ValueMenu::of(&doc.node_at(offset), alias).ok_or(NO_RECORD)?;
    Ok((editor, menu))
}

/// Carry out the row of `entry` in the Value Menu open over the focused
/// Structured Text, or nothing while the menu lists no such row, as a
/// container's menu lists no filter.
pub(super) fn pick_value_entry(stoat: &mut Stoat, entry: ValueEntry) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    let Some(menu) = table::query_table_id(ws)
        .and_then(|id| ws.tables.get_mut(id))
        .and_then(|table| table.value_menu.as_mut())
    else {
        return UpdateEffect::None;
    };
    let Some(at) = menu.entries.iter().position(|&listed| listed == entry) else {
        return UpdateEffect::None;
    };

    menu.selected = at;
    accept_menu(stoat)
}

/// Write what the last step of the focused query previews, take that step out of
/// the query, and give the keys back to the text.
///
/// The step is an `into` a file, whose write [`export::apply`] starts, or a `set`.
/// The `into` leaves the query once its file is written.
///
/// The edits of a `set` go into the file's text as one undo step. The status then
/// reads `wrote` and the count of the writes, as the query's head counts them. One
/// `u` in the text takes every write back, and the rest of the query runs again
/// over the written text.
///
/// A query whose last run previews neither, and a `set` over a read-only file,
/// each set a status that says so, and keep the keys in the query. So does an `into`
/// whose target needs a mode, in the words of its refusal.
///
/// Over a file edited since the preview of a `set`, the apply waits for the run
/// the edit started and writes that run's writes when they select the same records
/// with the same old values. Any other selection refuses the run with `E-stale` and
/// writes nothing. A run that is refused or stopped, an edit of the query, and the
/// keys leaving the query each end the wait with nothing written.
///
/// An apply while that run is reading has no preview to hold and answers as
/// one with nothing to write. So does an apply with the keys outside the query,
/// as from the palette, since the wait lasts only while the query has them. An
/// `into` waits for no run.
///
/// See also:
/// - [`TableState::previewed_write`] and [`TableState::previewed_output`] for the previews an apply
///   takes.
/// - [`TableState::output_refusal`] for the target of an `into` that needs a mode.
/// - [`land_held_apply`] for where the wait ends.
pub(super) fn apply_writes(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace();
    let Some(id) = table::query_table_id(ws) else {
        return UpdateEffect::None;
    };
    let table = &ws.tables[id];
    if table.previewed_output(&ws.buffers).is_some() {
        leave_query(stoat);
        export::apply(stoat);
        return UpdateEffect::Redraw;
    }
    if let Some(refusal) = table.output_refusal(&ws.buffers) {
        stoat.set_status(refusal.message.clone());
        return UpdateEffect::Redraw;
    }

    let write = table
        .previewed_write(&ws.buffers)
        .filter(|write| !write.writes.is_empty());
    let file = table
        .source
        .buffer()
        .and_then(|buffer| ws.buffers.get(buffer).map(|source| (buffer, source)));
    let (Some(write), Some((buffer, source))) = (write, file) else {
        stoat.set_status(NOTHING_TO_APPLY);
        return UpdateEffect::Redraw;
    };
    if ws.buffers.read_only(buffer).is_some() {
        stoat.set_status(READ_ONLY);
        return UpdateEffect::Redraw;
    }

    let write = write.clone();
    let present = source.read().expect("buffer poisoned").version();
    if write.revision == present {
        return write_preview(stoat, buffer, &write);
    }

    let query = ws
        .buffers
        .get(table.query_buffer)
        .filter(|_| table.focus == TableFocus::Query)
        .map(|query| query.read().expect("buffer poisoned").version());
    let Some(query) = query else {
        stoat.set_status(NOTHING_TO_APPLY);
        return UpdateEffect::Redraw;
    };
    if let Some(table) = stoat.active_workspace_mut().tables.get_mut(id) {
        table.held_apply = Some((query, write));
    }
    UpdateEffect::Redraw
}

/// Write `write`, a preview of the focused query over the present text of
/// `buffer`, as [`apply_writes`] describes.
///
/// The query joins the history of its file first, while it still holds the `set`.
fn write_preview(stoat: &mut Stoat, buffer: BufferId, write: &WriteSet) -> UpdateEffect {
    let edits: Vec<TextEdit> = write.text_edits().into_iter().rev().collect();
    let written = table::counted(write.writes.len(), "edit");

    let now = commit_picker::now_epoch(&stoat.executor);
    let ws = stoat.active_workspace_mut();
    if let Some(id) = table::query_table_id(ws) {
        history::remember(ws, id, now);
    }

    // The undo step records the selections of the editor that holds the keys,
    // so the text takes the keys before the write.
    leave_query(stoat);
    data::apply(stoat, buffer, &edits);
    drop_set(stoat);
    stoat.set_status(format!("wrote {written}"));
    UpdateEffect::Redraw
}

/// Take the `set` or the `into` a file out of the focused query while its preview
/// shows, keeping the keys in the query and writing nothing, or else leave the
/// query as [`focus_grid`] does.
///
/// A preview shows from the run that made it until another run ends with rows, or shows
/// matches before its end. So it stands while any other run is out, and after one that is
/// refused or stopped. A query that has lost the step by then is left too, as one without a
/// preview is.
pub(super) fn discard_writes(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace();
    let facts = table::query_table_id(ws)
        .and_then(|id| ws.tables.get(id))
        .and_then(TableState::query_facts);
    let dropped = match facts {
        Some(QueryFacts { edits: Some(_), .. }) => drop_set(stoat),
        Some(QueryFacts { into: Some(_), .. }) => drop_into(stoat),
        _ => false,
    };
    match dropped {
        true => UpdateEffect::Redraw,
        false => focus_grid(stoat),
    }
}

/// Stop the run of the query hosted over the focused text while its head shows a scan
/// bar, and do nothing while it shows none.
///
/// See also:
/// - [`TableState::cancel_run`] for what stays of the run.
pub(super) fn cancel_run(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    let table = table::scanning_query(ws).and_then(|id| ws.tables.get_mut(id));
    match table.is_some_and(TableState::cancel_run) {
        true => UpdateEffect::Redraw,
        false => UpdateEffect::None,
    }
}

/// End each wait of an apply that has come to its end, answering whether one
/// did.
///
/// The apply of the focused query writes the writes that
/// [`TableState::land_held_apply`] answers. The keys have left any other query,
/// so its wait ends with nothing written.
///
/// See also:
/// - [`apply_writes`] for what an apply waits for.
pub(crate) fn land_held_apply(stoat: &mut Stoat) -> bool {
    let ws = stoat.active_workspace_mut();
    let focused = table::query_table_id(ws);
    let Workspace {
        tables, buffers, ..
    } = ws;

    let mut ended = false;
    let mut landed = None;
    for (id, table) in tables.iter_mut() {
        if table.held_apply.is_none() {
            continue;
        }
        if Some(id) == focused {
            let write = table.land_held_apply(buffers);
            landed = table.source.buffer().zip(write);
        } else {
            table.held_apply = None;
        }
        ended |= table.held_apply.is_none();
    }

    if let Some((buffer, write)) = landed {
        write_preview(stoat, buffer, &write);
        // The pumps run outside the input loop, which tells the language
        // servers of an edit. The query's run over the written text starts in
        // the pumps of a further frame.
        sync::notify_buffer_changes_pending(stoat);
        stoat.redraw_notify.notify_one();
    }
    ended
}

/// Take the last mutation step out of the focused query's text as one edit, the
/// `set` that a preview of its writes comes from, and answer whether the query
/// held one.
fn drop_set(stoat: &mut Stoat) -> bool {
    drop_step(stoat, |text, query| {
        let chips = chip::chips(text, query, Layout::Text);
        let set = chips
            .iter()
            .rev()
            .find(|chip| chip.kind == ChipKind::Mutation);
        set.map_or_else(TextEdit::default, |set| edit::remove_chip(text, query, set))
    })
}

/// Take the `into` that ends the focused query out of its text as one edit, which
/// takes the preview of its file away, and answer whether the query held one.
fn drop_into(stoat: &mut Stoat) -> bool {
    drop_step(stoat, edit::remove_into)
}

/// Write the edit that takes a step out of the focused query, and answer whether the
/// query held that step.
///
/// `edit` computes it from the query's text, and gives the default edit for a query
/// without the step.
fn drop_step(stoat: &mut Stoat, edit: impl FnOnce(&str, &Query) -> TextEdit) -> bool {
    let mut dropped = false;
    write_query(stoat, |text, query| {
        let change = edit(text, query);
        dropped = change != TextEdit::default();
        Ok(change)
    });
    dropped
}

/// Open a one-line editor in insert mode over the cell under the focused
/// grid's cursor, holding the cell's value, or set a status that says why the
/// cell takes no edit.
///
/// The grid is the one [`Workspace::focused_grid`] answers, a table view's or
/// the rows that a hosted `flatten` shows in place of its text.
///
/// The editor records the source buffer's version it opened on. A table whose
/// cell editor is open keeps it.
pub(super) fn edit_cell(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace();
    let Some(table) = ws.focused_grid().filter(|table| table.cell_edit.is_none()) else {
        return UpdateEffect::None;
    };
    let CellTarget { node, seed } = match table.editable_cell(&ws.buffers) {
        Ok(cell) => cell,
        Err(refusal) => {
            stoat.set_status(refusal.message());
            return UpdateEffect::Redraw;
        },
    };
    let Some(source) = table
        .source
        .buffer()
        .and_then(|buffer| ws.buffers.get(buffer))
    else {
        return UpdateEffect::None;
    };
    let (row, column) = table.cursor;
    let version = source.read().expect("buffer poisoned").version();

    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let input = InputView::create(ws, executor, SubmitTarget::TableCell, &seed, "insert");
    // The editor's buffer keeps one kind of line break, so the text it holds is
    // the one that a commit with no change gives back.
    let seed = input.text(ws);
    if let Some(table) = ws.focused_grid_mut() {
        table.cell_edit = Some(CellEdit {
            input,
            row,
            column,
            node,
            seed,
            version,
        });
        table.focus = TableFocus::Cell;
    }
    UpdateEffect::Redraw
}

/// Close the focused grid's cell editor without writing its value, and give
/// the grid the keys in normal mode.
pub(super) fn cancel_cell(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    let Some(table) = ws.focused_grid_mut() else {
        return UpdateEffect::None;
    };
    let Some(edit) = table.cell_edit.take() else {
        return UpdateEffect::None;
    };
    table.focus = TableFocus::Grid;
    table.mode = "normal".to_string();
    edit.input.dispose(ws);
    UpdateEffect::Redraw
}

/// Write the focused grid's cell editor's value over its cell's bytes of the
/// source as one undo step, and give the grid the keys in normal mode.
///
/// A CSV or TSV cell takes the value as one field, quoted only when it needs
/// quotes under the delimiter the table's document was read by. A value of a
/// JSON, NDJSON, RON, or YAML file is written as [`table::spelled`] spells it.
///
/// A value equal to the one the editor opened on writes nothing, so a field
/// quoted where it need not be keeps its quotes. A source that changed since the
/// editor opened takes no write, and the status says so.
///
/// After a write the grid cursor follows the written cell once the rows of
/// the run over the new text are in, wherever the query puts its row.
pub(super) fn commit_cell(stoat: &mut Stoat) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    let Some(table) = ws.focused_grid_mut() else {
        return UpdateEffect::None;
    };
    let Some(edit) = table.cell_edit.take() else {
        return UpdateEffect::None;
    };
    table.focus = TableFocus::Grid;
    table.mode = "normal".to_string();
    let source = table.source.buffer();

    let value = edit.input.text(ws);
    edit.input.dispose(ws);

    let written = match source {
        Some(source) => write_cell(stoat, source, &edit, &value),
        None => Ok(None),
    };
    match written {
        Ok(Some(start)) => {
            if let Some(table) = stoat.active_workspace_mut().focused_grid_mut() {
                table.seek = Some(start);
            }
        },
        Ok(None) => {},
        Err(refusal) => stoat.set_status(refusal.message()),
    }
    UpdateEffect::Redraw
}

/// Write `value` over the bytes that `edit`'s cell takes of buffer `source`,
/// answering the byte the written text starts at, or `None` when it wrote
/// nothing.
///
/// A value equal to the text the editor opened on writes nothing. The cell's
/// bytes hold only in the version the editor opened on, so a later version
/// refuses.
fn write_cell(
    stoat: &mut Stoat,
    source: BufferId,
    edit: &CellEdit,
    value: &str,
) -> Result<Option<usize>, CellRefusal> {
    let Some(buffer) = stoat.active_workspace().buffers.get(source) else {
        return Ok(None);
    };
    if buffer.read().expect("buffer poisoned").version() != edit.version {
        return Err(CellRefusal::Stale);
    }
    if value == edit.seed {
        return Ok(None);
    }

    let Format::Delimited(delimiter) = edit.node.doc().format() else {
        return Ok(write_value(stoat, source, &edit.node, value));
    };
    let span = edit.node.span();
    let field = csv::field(value, char::from(delimiter));
    let mut buffer = buffer.write().expect("buffer poisoned");
    buffer.edit(span.clone(), &field);
    Ok(Some(span.start))
}

/// Write `typed` in place of `node`, a value of the JSON, NDJSON, RON, or YAML
/// text in buffer `source`, answering the byte the value starts at after the
/// write, or `None` when the text spells the value so already.
///
/// The edits that [`style::replace_value`] gives make one undo step. A YAML value
/// on a line below its key takes two, since it goes up beside the key.
fn write_value(stoat: &mut Stoat, source: BufferId, node: &NodeRef, typed: &str) -> Option<usize> {
    let yaml = data_yaml::grammar(&stoat.language_registry);
    let text = table::spelled(typed, node, yaml.as_deref());
    if text == node.text() {
        return None;
    }

    let mut edits = style::replace_value(node, &text)?;
    // The last edit ends with `text`, which can stand behind a blank, a colon, or an
    // anchor there.
    let start = {
        let end = edits.last()?.range.end;
        let added: usize = edits.iter().map(|edit| edit.text.len()).sum();
        let removed: usize = edits.iter().map(|edit| edit.range.len()).sum();
        end + added - removed - text.len()
    };

    edits.reverse();
    data::apply(stoat, source, &edits);
    Some(start)
}

/// Close the focused table back to the view it covers in its pane, answering
/// whether a table held the focus.
///
/// A JSON, NDJSON, RON, or YAML table over a live editor parks behind it, so
/// its query outlives the close and [`table::hosted`] finds it for the next
/// view of the file. Any other table leaves the workspace.
fn close_focused_table(stoat: &mut Stoat) -> bool {
    let ws = stoat.active_workspace_mut();
    let Some(id) = ws.focused_table_id() else {
        return false;
    };
    let focus = ws.panes.focus();
    let structured = ws
        .tables
        .get(id)
        .is_some_and(|table| table.source.structured());
    if structured && table::park_table(ws, focus) {
        return true;
    }

    let covered = table::take_table(ws, id).and_then(|table| table.covered);
    pane::show_view_or_scratch(stoat, focus, covered);
    true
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

/// Run `act` on the table whose grid the focused split pane shows and redraw,
/// or do nothing with no such table.
///
/// The table is the one [`Workspace::focused_grid`] answers, so the rows that a
/// hosted `flatten` shows in place of its text take the keys that move a cell
/// cursor.
fn on_focused_grid(stoat: &mut Stoat, act: impl FnOnce(&mut TableState)) -> UpdateEffect {
    match stoat.active_workspace_mut().focused_grid_mut() {
        Some(table) => {
            act(table);
            UpdateEffect::Redraw
        },
        None => UpdateEffect::None,
    }
}

/// Run `act` on the table whose query the focused split pane edits and
/// redraw, or do nothing with no such table.
///
/// The table is the one [`table::query_table_id`] answers, so the table
/// hosted behind a focused Structured Text takes the keys of its Value Menu.
fn on_query_table(stoat: &mut Stoat, act: impl FnOnce(&mut TableState)) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    match table::query_table_id(ws).and_then(|id| ws.tables.get_mut(id)) {
        Some(table) => {
            act(table);
            UpdateEffect::Redraw
        },
        None => UpdateEffect::None,
    }
}

/// Write into the focused table's query the edit `edit` computes from the
/// column name and the cell value under the grid's cursor.
///
/// The tree layout's cursor stands on a tree row rather than a cell, so there
/// the status says how to reach the grid and nothing is written. A cell the
/// row lacks hands `edit` no value.
fn write_at_cursor(
    stoat: &mut Stoat,
    edit: impl FnOnce(&str, &Query, &str, Option<&Value>) -> Result<TextEdit, &'static str>,
) -> UpdateEffect {
    let Some(table) = stoat.active_workspace().focused_table() else {
        return UpdateEffect::None;
    };
    if table.layout == TableLayout::Tree {
        stoat.set_status(TREE_HINT);
        return UpdateEffect::Redraw;
    }

    let (row, column) = table.cursor;
    let (Some(row), Some(column)) = (table.result.rows.get(row), table.result.columns.get(column))
    else {
        return UpdateEffect::None;
    };
    let value = shape::cell(row, column);
    let name = column.name.clone();
    write_query(stoat, |text, query| {
        edit(text, query, &name, value.as_ref())
    })
}

/// Apply the edit `edit` computes from the focused table's query text as one
/// edit of its query buffer, which the next pump reads and runs.
///
/// The table is the one [`table::query_table_id`] answers, so the query hosted
/// behind a focused Structured Text takes the edit too.
///
/// An `Err` from `edit` is a status that says why it wrote nothing. No undo
/// group is open on the query while the grid or the Column Menu takes the
/// keys, so the edit is one undo step of its own. An edit that changes
/// nothing writes nothing, so it leaves no undo step and starts no run.
pub(super) fn write_query(
    stoat: &mut Stoat,
    edit: impl FnOnce(&str, &Query) -> Result<TextEdit, &'static str>,
) -> UpdateEffect {
    let ws = stoat.active_workspace();
    let Some(query) = table::query_table_id(ws)
        .and_then(|id| ws.tables.get(id))
        .and_then(|table| ws.buffers.get(table.query_buffer))
    else {
        return UpdateEffect::None;
    };

    let written = {
        let mut query = query.write().expect("buffer poisoned");
        let text = query.rope().to_string();
        edit(&text, &parser::parse(&text).node).map(|change| {
            if !change.range.is_empty() || !change.text.is_empty() {
                query.edit(change.range, &change.text);
            }
        })
    };
    if let Err(status) = written {
        stoat.set_status(status);
    }
    UpdateEffect::Redraw
}

/// Add `step` to the focused table's query, then give the query the keys in
/// insert mode with its cursor at offset `hole` of the step.
fn add_step_and_type(stoat: &mut Stoat, step: &str, hole: usize) -> UpdateEffect {
    let mut at = None;
    write_query(stoat, |text, query| {
        let change = edit::add_step(text, query, step);
        at = change
            .text
            .find(step)
            .map(|start| change.range.start + start + hole);
        Ok(change)
    });
    match at {
        Some(at) => type_into_query(stoat, at),
        None => UpdateEffect::Redraw,
    }
}

/// Give the focused table's query the keys in insert mode, with its cursor at
/// offset `at` of its text, or at its end for an offset past it.
///
/// The table is the one [`table::query_table_id`] answers, as for
/// [`write_query`].
fn type_into_query(stoat: &mut Stoat, at: usize) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    let Some(table) = table::query_table_id(ws).and_then(|id| ws.tables.get_mut(id)) else {
        return UpdateEffect::None;
    };
    table.focus = TableFocus::Query;
    let editor_id = table.query_editor;
    if let Some(editor) = ws.editors.get_mut(editor_id) {
        let snapshot = editor.display_map.snapshot();
        let buffer = snapshot.buffer_snapshot();
        editor
            .selections
            .set_block_cursor(at.min(buffer.rope().len()), buffer);
    }
    stoat.transition_mode("insert".to_string());
    UpdateEffect::Redraw
}

/// Run `step` on the focused table's query buffer, and redraw when it answers
/// that it found an edit to undo or redo.
///
/// The table is the one [`table::query_table_id`] answers, as for
/// [`write_query`].
fn step_query_history(
    stoat: &mut Stoat,
    step: impl FnOnce(&mut TextBuffer) -> bool,
) -> UpdateEffect {
    let ws = stoat.active_workspace();
    let Some(query) = table::query_table_id(ws)
        .and_then(|id| ws.tables.get(id))
        .and_then(|table| ws.buffers.get(table.query_buffer))
    else {
        return UpdateEffect::None;
    };

    match step(&mut query.write().expect("buffer poisoned")) {
        true => UpdateEffect::Redraw,
        false => UpdateEffect::None,
    }
}

/// Walk the focused hosted query one `step` through the history of its file,
/// and redraw when the step wrote a query.
///
/// See also:
/// - [`history::step`], which says when a step writes nothing.
pub(super) fn walk_history(
    stoat: &mut Stoat,
    step: fn(&mut InputHistory, &str) -> Option<String>,
) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    match table::query_table_id(ws).is_some_and(|id| history::step(ws, id, step)) {
        true => UpdateEffect::Redraw,
        false => UpdateEffect::None,
    }
}
