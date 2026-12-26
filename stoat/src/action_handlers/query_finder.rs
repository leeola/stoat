//! The keys of the Query Finder, which lists the workspace's saved queries and puts one
//! in the Query Editor of the file it reads.

use crate::{
    app::{Stoat, UpdateEffect},
    buffer_lifecycle,
    buffer_registry::OpenOrigin,
    input_view::{InputView, SubmitTarget},
    kit::{
        edit::{self, TextEdit},
        syntax::{ast::SourceKind, parser},
    },
    pane::View,
    picker::Preview,
    query_finder::QueryFinder,
    saved_query,
    table::{self, TableFocus, derived},
};
use std::path::Path;

/// Drive [`ActionKind::OpenQueryFinder`](stoat_action::ActionKind::OpenQueryFinder).
/// Lists the workspace's saved queries in [`Stoat::query_finder`].
///
/// A workspace with none, and one whose queries do not load, say so in the status row
/// and open nothing.
///
/// The editor under the finder resets to normal mode, as the jumplist picker's does.
pub(super) fn open(stoat: &mut Stoat) -> UpdateEffect {
    let loaded = {
        let ws = stoat.active_workspace();
        saved_query::load_all(stoat.fs_host.as_ref(), &ws.git_root)
    };
    let queries = match loaded {
        Ok(queries) if queries.is_empty() => {
            stoat.set_status("no saved queries in this workspace");
            return UpdateEffect::Redraw;
        },
        Ok(queries) => queries,
        Err(error) => {
            stoat.set_status(format!("{error}"));
            return UpdateEffect::Redraw;
        },
    };

    let executor = stoat.executor.clone();
    let redraw = stoat.redraw_notify.clone();
    stoat.set_focused_mode("normal".into());
    let ws = stoat.active_workspace_mut();
    let input = InputView::create(
        ws,
        executor.clone(),
        SubmitTarget::QueryFinder,
        "",
        "insert",
    );
    let preview = Preview::new(ws, executor.clone());
    stoat.query_finder = Some(QueryFinder::new(queries, input, preview, executor, redraw));
    UpdateEffect::Redraw
}

/// Re-rank the finder for what is typed.
///
/// Driven once per frame beside the other picker syncs, so typing narrows the list
/// without an action of its own.
pub(crate) fn sync(stoat: &mut Stoat) {
    let Some(finder) = &stoat.query_finder else {
        return;
    };
    let typed = finder.picker.input.text(stoat.active_workspace());
    if let Some(finder) = &mut stoat.query_finder {
        finder.picker.refilter(&typed);
    }
}

/// Page the finder's selection by half its visible rows in `dir`.
pub(super) fn page(stoat: &mut Stoat, dir: i32) -> UpdateEffect {
    if let Some(finder) = &mut stoat.query_finder {
        finder.picker.page(dir);
    }
    UpdateEffect::Redraw
}

pub(super) fn close(stoat: &mut Stoat) -> UpdateEffect {
    if let Some(finder) = stoat.query_finder.take() {
        finder.dispose(stoat.active_workspace_mut());
    }
    UpdateEffect::Redraw
}

/// Write the selected query into the Query Editor over the file it reads, which takes
/// the keys, and close the finder.
///
/// The file opens in the focused pane unless that pane shows it. The query goes there
/// without its `from`, which [`edit::remove_source`] takes out where the query reads the
/// same without it. A query whose source is no file, and one with no `from`, go whole
/// into the query of the focused pane.
///
/// The text replaces what the Query Editor held as one undo step.
///
/// A file the workspace lacks, one that does not open, and a pane that hosts no query
/// each say so in the status row and leave every query as it was. An empty list just
/// closes.
pub(super) fn select(stoat: &mut Stoat) -> UpdateEffect {
    let Some(mut finder) = stoat.query_finder.take() else {
        return UpdateEffect::None;
    };
    let typed = finder.picker.input.text(stoat.active_workspace());
    finder.picker.settle_rank(&typed);
    let text = finder
        .picker
        .selected_entry()
        .map(|query| query.text.clone());
    finder.dispose(stoat.active_workspace_mut());
    let Some(text) = text else {
        return UpdateEffect::Redraw;
    };

    let mut text = text.trim_end().to_string();
    let query = parser::parse(&text).node;
    if let Some(SourceKind::File(source)) = query.from.as_ref().map(|from| &from.kind) {
        if !show_source(stoat, source) {
            return UpdateEffect::Redraw;
        }
        let change = edit::remove_source(&text, &query);
        text.replace_range(change.range, &change.text);
    }

    super::table::focus_query(stoat);
    let ws = stoat.active_workspace();
    let typing = table::query_table_id(ws)
        .and_then(|id| ws.tables.get(id))
        .is_some_and(|table| table.focus == TableFocus::Query);
    // A table can wait behind a text that hosts no query, which `write_query` would reach.
    if !typing {
        return UpdateEffect::Redraw;
    }
    super::table::write_query(stoat, |written, _| {
        Ok(TextEdit {
            range: 0..written.len(),
            text,
        })
    })
}

/// Show the file at `source`, a path as a query spells it, in the focused pane, and
/// answer whether a buffer of the file stands there.
///
/// A pane that shows the result of a query over the file has the file already.
///
/// A path that neither a buffer nor the disk holds sets a status and leaves the pane as
/// it was, since an open of it would show an empty file in its place. So does a file
/// that does not read. A database and an image open with no buffer, and no query reads
/// either by its path.
fn show_source(stoat: &mut Stoat, source: &str) -> bool {
    let path = buffer_lifecycle::absolute_path(stoat, Path::new(source));
    let ws = stoat.active_workspace();
    let pane = ws.panes.focus();
    let shown = match &ws.panes.pane(pane).view {
        View::Editor(editor) => ws
            .editors
            .get(derived::file_editor(ws, *editor))
            .map(|editor| editor.buffer_id),
        View::Table(table) => ws
            .tables
            .get(*table)
            .and_then(|table| table.source.buffer()),
        _ => None,
    };
    if shown.and_then(|buffer| ws.buffers.path_for(buffer)) == Some(path.as_path()) {
        return true;
    }

    let known = ws.buffers.id_for_path(&path).is_some()
        || matches!(stoat.fs_host.metadata(&path), Ok(Some(_)));
    if !known {
        stoat.set_status(format!("{source} is not in this workspace"));
        return false;
    }
    if buffer_lifecycle::open_file_in_pane_now(stoat, pane, &path, OpenOrigin::Named).is_none() {
        return false;
    }
    table::sync_data_views(stoat);
    true
}
