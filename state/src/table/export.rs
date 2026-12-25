//! Writes the file a table view's `into` previews, through the workspace's file
//! host, off the run loop.

use crate::{
    app::Stoat,
    auto_reload, file_content,
    host::FsHost,
    table::{catalog, write},
};
use futures::FutureExt;
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};
use stoat_kit::{
    diag::{Code, Diagnostic},
    export::FileOutput,
    plan::IntoMode,
};
use stoat_scheduler::Task;

/// A write to the file of a table view's `into`, on the blocking pool.
pub(super) struct PendingExport {
    /// The file's path as the query writes it.
    pub(super) shown: Arc<str>,
    /// The version of the query that the run read, which the span of a refusal
    /// points into.
    query: u64,
    /// The end of the write, the count of rows written or why it wrote none.
    task: Task<Result<u64, Diagnostic>>,
}

/// Start the write of the focused table view's pending `into` a file on the
/// blocking pool, or set a status that says why none starts.
///
/// Its end lands in a later [`super::pump_tables`]. The view keeps its query and
/// its rows, so another apply writes them again.
///
/// See also:
/// - [`write::apply`] for an `into` a table.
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
/// After a write that ended well, each open buffer without unsaved edits takes
/// the text of its file, and each catalog lists the workspace's data files again.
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
        write::publish_end(ws, id, Some(export.query), refusal);
    }

    if wrote {
        auto_reload::read_moved_buffers(stoat);
        catalog::reread_each(stoat);
    }
    landed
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

    let table = ws.focused_table_mut().ok_or(write::NOTHING_TO_APPLY)?;
    if table.writing() {
        return Err(write::WRITE_RUNNING);
    }
    let output = table
        .pending_output()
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
