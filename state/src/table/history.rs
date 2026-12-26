//! The queries that ran over a workspace's structured files.
//!
//! The query typed next over a file takes the place of the last one, so an earlier query is gone
//! unless something keeps it. [`Workspace::query_history`] keeps them for each file, and the
//! session file carries them across a restart.
//!
//! A query runs while it is typed, each time the typing rests. So a run does not tell that the
//! reader is done with the query. A query joins the history once a run of it has ended without a
//! refusal and it has given the keys back. A write that takes a step out of the query puts it in
//! first, since no later run reads the query whole.

use crate::{
    table::{TableFocus, TableId},
    workspace::Workspace,
};
use std::{
    mem,
    path::{Path, PathBuf},
};

/// Make the query of table `id` the newest in the history of its file, as one that ran at `now`
/// in unix seconds.
///
/// It does nothing for a blank query, for one whose present text has no run that ended without a
/// refusal, and for one that is not hosted over the text of a structured file.
///
/// A text joins once. Later runs of it leave its time as it is, until an edit of the query.
///
/// See also:
/// - [`table::pump_tables`](crate::table::pump_tables), which does this for each query that has
///   given the keys back.
pub fn remember(ws: &mut Workspace, id: TableId, now: i64) {
    let Some((file, text, version)) = unremembered(ws, id) else {
        return;
    };
    let queries = ws.query_history.entry(file).or_default();
    queries.push_at(text, Some(now));
    ws.tables[id].remembered = Some(version);
}

/// Key each history by its file's path under `root`, the root that `ws` takes next.
///
/// It reads the keys under the root that `ws` still has, so it runs before the root changes.
pub fn rekey(ws: &mut Workspace, root: &Path) {
    let histories = mem::take(&mut ws.query_history);
    ws.query_history = histories
        .into_iter()
        .map(|(file, queries)| (key_under(root, &ws.git_root.join(file)), queries))
        .collect();
}

/// Put each query that has given the keys back into the history of its file, as [`remember`]
/// does.
///
/// The rows of a run over a stream arrive before the document of the file is whole, and that
/// document can still refuse the run. The query waits for it.
pub(super) fn sync(ws: &mut Workspace, now: i64) {
    let left: Vec<TableId> = ws
        .tables
        .iter()
        .filter(|(_, table)| table.focus == TableFocus::Grid && table.run_ended())
        .map(|(id, _)| id)
        .collect();
    for id in left {
        remember(ws, id, now);
    }
}

/// The key of its file, the trimmed text and the version of the query of table `id`, or `None`
/// where [`remember`] puts nothing in.
fn unremembered(ws: &Workspace, id: TableId) -> Option<(PathBuf, String, u64)> {
    let table = ws.tables.get(id)?;
    let query = ws.buffers.get(table.query_buffer)?;
    let query = query.read().expect("buffer poisoned");

    let version = query.version();
    let ran = table.ran.is_some_and(|(_, read)| read == version);
    if !ran || table.remembered == Some(version) {
        return None;
    }
    table.settled_summary()?;

    let file = file_of(ws, id)?;
    let text = query.rope().to_string();
    let text = text.trim();
    (!text.is_empty()).then(|| (file, text.to_owned(), version))
}

/// The key of the file whose text table `id` is hosted over, or `None` for a table that is hosted
/// over no text.
fn file_of(ws: &Workspace, id: TableId) -> Option<PathBuf> {
    let table = ws.tables.get(id)?;
    if !table.parked || !table.source.structured() {
        return None;
    }
    let path = ws.buffers.path_for(table.source.buffer()?)?;
    Some(key_under(&ws.git_root, path))
}

/// The key of the file at `path` in a workspace with the root `root`.
fn key_under(root: &Path, path: &Path) -> PathBuf {
    path.strip_prefix(root).unwrap_or(path).to_path_buf()
}
