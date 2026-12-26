//! Writes the file that the `into` of a table's query previews, through the
//! workspace's file host, off the run loop.

use crate::{
    app::Stoat,
    auto_reload, commit_picker, file_content,
    host::FsHost,
    table::{self, TableId, catalog, history, write},
    workspace::Workspace,
};
use futures::FutureExt;
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};
use stoat_kit::{
    diag::{Code, Diagnostic},
    edit,
    export::FileOutput,
    plan::IntoMode,
    syntax::parser,
};
use stoat_scheduler::Task;

/// A write to the file of a query's `into`, on the blocking pool.
pub(super) struct PendingExport {
    /// The file's path as the query writes it.
    pub(super) shown: Arc<str>,
    /// The version of the query that the run read, which the span of a refusal
    /// points into.
    query: u64,
    /// The end of the write, the count of rows written or why it wrote none.
    task: Task<Result<u64, Diagnostic>>,
}

/// Start the write of the file that the `into` of the focused pane's query previews
/// on the blocking pool, or set a status that says why none starts.
///
/// The query is a table view's or the one hosted over the text that the pane shows,
/// as [`table::query_table_id`] answers. A query edited since its last run has no
/// write to start until its next run ends.
///
/// The end of the write lands in a later [`table::pump_tables`]. A hosted query then
/// loses its `into`, so the text it stands over shows again. A table view keeps its
/// query and its rows, so another apply writes them again.
///
/// A hosted query joins the history of its file as the write starts, while it still
/// holds the `into`.
///
/// See also:
/// - [`write::apply`] for an `into` a table.
/// - [`history::remember`] for which queries join.
pub fn apply(stoat: &mut Stoat) {
    if let Err(refusal) = start(stoat) {
        stoat.set_status(refusal);
    }
}

/// Take in the end of each file write of the active workspace's tables that has
/// ended, and answer whether one did.
///
/// The status says what a write wrote or why it was refused. A refused write
/// marks the `into` step and stays pending, so another apply tries it again. A
/// write that ends well takes the mark of an earlier refusal away.
///
/// After a write that ended well, the `into` leaves the query that asked for it as
/// [`drop_into`] describes. Each open buffer without unsaved edits takes the text of
/// its file, and each catalog lists the workspace's data files again.
pub(super) fn land(stoat: &mut Stoat) -> bool {
    let ended: Vec<_> = stoat
        .active_workspace_mut()
        .tables
        .iter_mut()
        .filter_map(|(id, table)| {
            let end = (&mut table.export.as_mut()?.task).now_or_never()?;
            Some((id, table.export.take()?, end))
        })
        .collect();
    let landed = !ended.is_empty();
    let wrote = ended.iter().any(|(.., end)| end.is_ok());

    for (id, export, end) in ended {
        let (status, refusal) = match end {
            Ok(rows) => {
                let rows = write::rows_text(rows);
                (format!("wrote {} \u{b7} {rows}", export.shown), None)
            },
            Err(refusal) => (refusal.message.clone(), Some(refusal)),
        };
        stoat.set_status(status);

        let ws = stoat.active_workspace_mut();
        let ended_well = refusal.is_none();
        write::publish_end(ws, id, Some(export.query), refusal);
        if ended_well {
            drop_into(ws, id, export.query);
        }
    }

    if wrote {
        auto_reload::read_moved_buffers(stoat);
        catalog::reread_each(stoat);
    }
    landed
}

/// Take the `into` out of the query of table `id`, whose file has been written, where
/// the query is hosted over the text of its source.
///
/// The `into` holds its preview in place of that text, so the text shows again once the
/// rest of the query has run. A table view shows its rows with the `into` or without,
/// so it keeps its query, also while it is parked behind its text.
///
/// `ran` is the version of the query that the write came from. A query edited since asks
/// for another write, so it keeps its `into`.
fn drop_into(ws: &Workspace, id: TableId, ran: u64) {
    let hosted = ws
        .tables
        .get(id)
        .filter(|table| table.parked && table.source.structured());
    let Some(query) = hosted.and_then(|table| ws.buffers.get(table.query_buffer)) else {
        return;
    };
    let mut query = query.write().expect("buffer poisoned");
    if query.version() != ran {
        return;
    }

    let text = query.rope().to_string();
    let change = edit::remove_into(&text, &parser::parse(&text).node);
    // A press on the text leaves the undo group of a query in insert mode open, and the
    // edit would join what was typed there.
    if query.group_started() {
        query.seal_group(Arc::from([]));
    }
    query.edit(change.range, &change.text);
}

/// The file that an `into` at the path `written` writes.
///
/// A relative path resolves against `root`, the workspace's root, as the path of
/// a source does.
pub(super) fn target(root: &Path, written: &str) -> PathBuf {
    root.join(written)
}

fn start(stoat: &mut Stoat) -> Result<(), &'static str> {
    let executor = stoat.executor.clone();
    let redraw = Arc::clone(&stoat.redraw_notify);
    let fs = Arc::clone(&stoat.fs_host);
    let ws = stoat.active_workspace_mut();
    let root = ws.git_root.clone();

    let id = table::query_table_id(ws).ok_or(write::NOTHING_TO_APPLY)?;
    let table = &mut ws.tables[id];
    if table.writing() {
        return Err(write::WRITE_RUNNING);
    }
    let output = table
        .previewed_output(&ws.buffers)
        .ok_or(write::NOTHING_TO_APPLY)?
        .clone();
    let (_, query) = table.ran.ok_or(write::NOTHING_TO_APPLY)?;

    let shown = Arc::clone(&output.path);
    let target = target(&root, &shown);
    let written = executor.spawn_blocking(move || write_onto(&*fs, &target, &output));
    table.export = Some(PendingExport {
        shown,
        query,
        task: executor.spawn_with_redraw(redraw, written),
    });

    history::remember(ws, id, commit_picker::now_epoch(&executor));
    Ok(())
}

/// Write `output` onto the file at `target` and answer the count of its rows, or
/// why it wrote none.
///
/// A replace reads nothing of the target, so it writes over a file that is no
/// text. Every other mode reads it first, so a create refuses a file made since
/// the preview, and an append refuses what it cannot read rather than drop it.
fn write_onto(fs: &dyn FsHost, target: &Path, output: &FileOutput) -> Result<u64, Diagnostic> {
    let refusal = |message| Diagnostic::new(Code::Source, output.step, message);
    let failed = |error: io::Error| refusal(format!("{}: {error}", output.path));

    let found = fs.metadata(target).map_err(failed)?;
    let existing = match output.mode {
        IntoMode::Replace => None,
        IntoMode::Create | IntoMode::Append => found
            .map(|_| file_content::read_string_via_host(fs, target))
            .transpose()
            .map_err(failed)?,
    };
    let text = output.onto(existing.as_deref())?;

    // An atomic write replaces a read-only file, which a save refuses to do.
    if found.is_some_and(|found| found.read_only) {
        return Err(refusal(format!("{} is read only", output.path)));
    }
    fs.write_atomic(target, text.as_bytes()).map_err(failed)?;
    Ok(output.records.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::target;
    use std::path::{Path, PathBuf};

    #[test]
    fn a_target_resolves_against_the_root() {
        let root = Path::new("/w");

        assert_eq!(
            [target(root, "out/big.csv"), target(root, "/tmp/big.csv")],
            [
                PathBuf::from("/w/out/big.csv"),
                PathBuf::from("/tmp/big.csv"),
            ],
        );
    }
}
