//! The write of a table view's `into` to a DuckDB table, which `:apply`
//! starts once the view's last run previewed the rows.
//!
//! A write holds its database until DuckDB ends the transaction, so it runs
//! on the blocking pool and its end comes back to the run loop. The written
//! table then takes the view's pane, since the view's query would preview the
//! same write again and find the table made.

use crate::{
    app::Stoat,
    cell_text,
    host::{
        duckdb::{self, TableWrite, WriteError},
        Database, DuckHost,
    },
    pane::View,
    table::{
        self,
        relation::{self, RelationRef},
        TableId, TableSource, TableState, WORKSPACE_DATABASE,
    },
    workspace::Workspace,
};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};
use stoat_kit::{
    diag::Diagnostic,
    plan::{IntoMode, TableName},
    run::PendingInto,
    sink::Schema,
    source::Row,
};
use stoat_scheduler::{Executor, Task};
use tokio::sync::{
    mpsc::{self, error::TryRecvError, UnboundedReceiver},
    Notify,
};

/// The status of an apply that finds no write to start.
const NOTHING_TO_APPLY: &str = "nothing to apply";

/// The end of a write's job.
///
/// It holds the count of rows written, or `None` for a table that one
/// statement made, or else why the database wrote nothing.
type WriteEnd = Result<Option<u64>, Diagnostic>;

/// A write of a table view's `into` on the blocking pool, and the channel its
/// end comes back on.
///
/// Dropping it stops the write. A job that has not begun its statements
/// writes nothing, and a statement already running is interrupted, so DuckDB
/// rolls it back. A drop between the job's last check and its statement's
/// start misses both, so that write still reaches the database.
pub(super) struct PendingWrite {
    rx: UnboundedReceiver<WriteEnd>,
    cancel: Arc<AtomicBool>,
    /// The database the job opened, once it has, which a drop interrupts.
    handle: Arc<Mutex<Option<Arc<dyn Database>>>>,
    pub(super) table: TableName,
    database: PathBuf,
    /// Whether the write makes its table, as a create or a replace does,
    /// where an append adds to a table that stood before.
    makes_table: bool,
    /// The version of the query's text that the previewing run read, which
    /// the span of the `into` step points into.
    query_version: Option<u64>,
    _task: Task<()>,
}

impl PendingWrite {
    fn start(
        executor: &Executor,
        job: WriteJob,
        redraw: &Arc<Notify>,
        query_version: Option<u64>,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let handle = Arc::new(Mutex::new(None));
        let table = job.into.table.clone();
        let database = job.database.clone();
        let makes_table = job.into.mode != IntoMode::Append;

        let task = executor.spawn_blocking({
            let cancel = Arc::clone(&cancel);
            let handle = Arc::clone(&handle);
            let redraw = Arc::clone(redraw);
            move || {
                let Some(end) = job.run(&handle, &cancel) else {
                    return;
                };
                if tx.send(end).is_ok() {
                    redraw.notify_one();
                }
            }
        });

        Self {
            rx,
            cancel,
            handle,
            table,
            database,
            makes_table,
            query_version,
            _task: task,
        }
    }
}

impl Drop for PendingWrite {
    fn drop(&mut self) {
        // The job is already with the blocking pool, so dropping the task
        // takes only the channel its end would come back on. The flag stops a
        // job that has not begun its statements, and the interrupt stops one
        // that has. The slot's lock orders the two, so the job sees the flag
        // or the drop sees the handle.
        self.cancel.store(true, Ordering::Relaxed);
        let handle = self.handle.lock().expect("write handle poisoned");
        if let Some(database) = &*handle {
            database.interrupt();
        }
    }
}

/// What a write's job takes off the run loop, from the table as the write
/// starts, so a later edit of the query neither stops nor changes it.
struct WriteJob {
    duck: Arc<dyn DuckHost>,
    database: PathBuf,
    into: PendingInto,
    /// The fields the written columns start from, from [`seed_fields`].
    fields: Vec<Arc<str>>,
    rows: Vec<Row>,
}

impl WriteJob {
    /// Open the database and write, answering how the write ended, or `None`
    /// when the table stopped wanting the write before it began.
    fn run(
        self,
        handle: &Mutex<Option<Arc<dyn Database>>>,
        cancel: &AtomicBool,
    ) -> Option<WriteEnd> {
        let database = match self.duck.open(&self.database, true) {
            Ok(database) => database,
            Err(error) => {
                let failed = WriteError::Failed {
                    table: self.into.table.to_string(),
                    error,
                };
                return Some(Err(failed.diagnostic(self.into.step)));
            },
        };
        *handle.lock().expect("write handle poisoned") = Some(Arc::clone(&database));

        // FIXME: A cancel between the flag check and the statement's start does not stop the write.
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        Some(self.write(&*database))
    }

    /// Run the run's statement when it reads this database, which keeps each
    /// column's DuckDB type, or else write the rows the run previewed.
    fn write(&self, database: &dyn Database) -> WriteEnd {
        let step = self.into.step;
        let write = TableWrite {
            table: &self.into.table,
            mode: self.into.mode,
            comment: None,
        };
        if let Some(select) = &self.into.select
            && Path::new(&*select.database) == self.database
        {
            return duckdb::write_select(database, &write, &select.sql)
                .map(|()| None)
                .map_err(|error| error.diagnostic(step));
        }

        let mut schema = Schema::new(&self.fields);
        for row in &self.rows {
            schema.add(&row.value);
        }
        let columns = schema.finish(step)?;
        duckdb::write_rows(
            database,
            &write,
            &columns,
            self.rows.iter().map(|row| &row.value),
        )
        .map(Some)
        .map_err(|error| error.diagnostic(step))
    }
}

/// Start the write of the focused table view's pending `into` on the blocking
/// pool, or set a status that says why none starts.
///
/// The write goes to the view's own database, or to the workspace's for a
/// file's view, which the first write makes. It writes the rows the view's
/// last run previewed, or runs that run's one statement when it reads the same
/// database. Its end lands in a later [`table::pump_tables`].
///
/// A view whose run is going, was refused, or ran a query since edited has no
/// write to start, and neither has one whose write is still going.
pub fn apply(stoat: &mut Stoat) {
    if let Err(refusal) = start(stoat) {
        stoat.set_status(refusal);
    }
}

/// The words a Frame Label ends in for a table an apply made at `at`, such as
/// `created 12:41 UTC`.
///
/// The time reads in UTC and says so, since the process has no local offset
/// to read. A time before the epoch reads `created 00:00 UTC`.
pub fn created_text(at: SystemTime) -> String {
    let seconds = at
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let minutes = seconds % 86_400 / 60;
    format!("created {:02}:{:02} UTC", minutes / 60, minutes % 60)
}

/// Take in the end of each write of the active workspace's tables that has
/// ended, and answer whether one did.
///
/// The written table replaces the writing view in the pane that shows it,
/// and every other table view that is not parked and whose run reads the
/// database runs again. A refused write marks the `into` step and stays
/// pending, so another apply tries it again.
pub(super) fn land(stoat: &mut Stoat) -> bool {
    let ended = take_ended(stoat.active_workspace_mut());
    let landed = !ended.is_empty();
    for (id, write, end) in ended {
        match end {
            Some(Ok(rows)) => wrote(stoat, id, &write, rows),
            Some(Err(diagnostic)) => refused(stoat, id, &write, diagnostic),
            None => {},
        }
    }
    landed
}

fn start(stoat: &mut Stoat) -> Result<(), &'static str> {
    let executor = stoat.executor.clone();
    let redraw = Arc::clone(&stoat.redraw_notify);
    let duck = Arc::clone(&stoat.duck_host);
    let ws = stoat.active_workspace_mut();
    let workspace_database = ws.git_root.join(WORKSPACE_DATABASE);

    let table = ws.focused_table_mut().ok_or(NOTHING_TO_APPLY)?;
    if table.write.is_some() {
        return Err("a write is running");
    }
    let into = table.pending_into().ok_or(NOTHING_TO_APPLY)?.clone();
    let database = match &table.source {
        TableSource::Database { path, .. } => path.clone(),
        TableSource::File { .. } => workspace_database,
    };

    let job = WriteJob {
        duck,
        database,
        into,
        fields: seed_fields(table),
        rows: table.result.rows.clone(),
    };
    let query_version = table.ran.map(|(_, query)| query);
    table.write = Some(PendingWrite::start(&executor, job, &redraw, query_version));
    Ok(())
}

/// The fields the written columns start from before the rows add theirs, so
/// a result of no row still writes its columns.
///
/// A column's name is Kit text, such as `customer.tier` or `` `unit price` ``,
/// so a shown column gives the outermost field of its path. A hidden column
/// keeps only its name. Rows carry their hidden fields, so the names count
/// only when no row came, and then each is a lone field of the run's header,
/// whose name loses its backticks here.
fn seed_fields(table: &TableState) -> Vec<Arc<str>> {
    let hidden: &[String] = match table.result.rows.is_empty() {
        true => &table.hidden,
        false => &[],
    };
    let shown = table
        .result
        .columns
        .iter()
        .filter_map(|column| column.path.first().cloned());
    let hidden = hidden.iter().map(|name| {
        let field = name
            .strip_prefix('`')
            .and_then(|name| name.strip_suffix('`'))
            .unwrap_or(name);
        Arc::from(field)
    });
    shown.chain(hidden).collect()
}

/// Take out of `ws`'s tables each write whose job has ended, with how it
/// ended, or `None` for a job that died before it said.
fn take_ended(ws: &mut Workspace) -> Vec<(TableId, PendingWrite, Option<WriteEnd>)> {
    ws.tables
        .iter_mut()
        .filter_map(|(id, table)| {
            let end = match table.write.as_mut()?.rx.try_recv() {
                Ok(end) => Some(end),
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => None,
            };
            Some((id, table.write.take()?, end))
        })
        .collect()
}

/// Show the table `write` made in the pane that shows table `id`, run again
/// every other table view that is not parked and reads the database, and say
/// what was written.
///
/// The shown table takes the time of the apply when the write made it, which
/// its Frame Label ends in.
fn wrote(stoat: &mut Stoat, id: TableId, write: &PendingWrite, rows: Option<u64>) {
    let ws = stoat.active_workspace_mut();
    let workspace_database = ws.git_root.join(WORKSPACE_DATABASE);
    for (other, table) in &mut ws.tables {
        if other != id
            && !table.parked
            && reads(&table.source, &write.database, &workspace_database)
        {
            table.run_again();
        }
    }

    let pane = ws
        .panes
        .all_panes()
        .find(|(_, pane)| matches!(pane.view, View::Table(shown) if shown == id))
        .map(|(pane, _)| pane);
    if let Some(pane) = pane {
        let relation = RelationRef {
            schema: write.table.schema_name().to_string(),
            name: write.table.name.to_string(),
        };
        let shown = relation::show_relation(stoat, pane, &write.database, Some(relation));
        if write.makes_table {
            let now = stoat.executor.system_now();
            stoat.active_workspace_mut().tables[shown].created = Some(now);
        }
    }

    stoat.set_status(match rows {
        Some(rows) => format!("wrote {} \u{b7} {}", write.table, rows_text(rows)),
        None => format!("wrote {}", write.table),
    });
}

/// Whether a run of a table over `source` reads the database at `database`.
///
/// Every run attaches the workspace's database at `workspace`, and a
/// database's table also attaches its own.
fn reads(source: &TableSource, database: &Path, workspace: &Path) -> bool {
    database == workspace
        || matches!(source, TableSource::Database { path, .. } if path == database)
}

/// A count of written rows as the status reads it, such as `1,024 rows`.
fn rows_text(rows: u64) -> String {
    let noun = match rows {
        1 => "row",
        _ => "rows",
    };
    let count = cell_text::grouped(usize::try_from(rows).unwrap_or(usize::MAX));
    format!("{count} {noun}")
}

/// Mark `diagnostic`, why `write` wrote nothing, at the `into` step of table
/// `id`'s query, and say why in the status.
///
/// The mark joins the marks the run left. It lands only while the query is
/// still the text the run read, which the step's span points into. The result
/// stays as it was, so the write stays pending.
fn refused(stoat: &mut Stoat, id: TableId, write: &PendingWrite, diagnostic: Diagnostic) {
    stoat.set_status(diagnostic.message.clone());

    let ws = stoat.active_workspace_mut();
    let Some(table) = ws.tables.get_mut(id) else {
        return;
    };
    let Some(query) = ws.buffers.get(table.query_buffer) else {
        return;
    };
    let query = query.read().expect("buffer poisoned");
    if write.query_version != Some(query.version()) {
        return;
    }
    let marks: Vec<Diagnostic> = table::run_marks(&table.result.diagnostics)
        .cloned()
        .chain([diagnostic])
        .collect();
    table::publish_marks(table, &query.snapshot, &marks);
}

#[cfg(test)]
mod tests {
    use super::{created_text, reads};
    use crate::{
        buffer::BufferId,
        table::{SourceFormat, TableSource},
    };
    use std::{
        path::{Path, PathBuf},
        time::{Duration, UNIX_EPOCH},
    };

    /// The time reads the hour and the minute of its UTC day, the same on any
    /// day, and a time before the epoch reads midnight.
    #[test]
    fn created_text_reads_the_utc_hour_and_minute() {
        let at = |seconds| UNIX_EPOCH + Duration::from_secs(seconds);

        assert_eq!(
            [
                created_text(at(45_660)),
                created_text(at(86_399)),
                created_text(at(45_660 + 86_400)),
                created_text(UNIX_EPOCH - Duration::from_secs(1)),
            ],
            [
                "created 12:41 UTC",
                "created 23:59 UTC",
                "created 12:41 UTC",
                "created 00:00 UTC",
            ],
        );
    }

    /// Every run reads the workspace's database, and a database's table also
    /// reads its own, so those are the tables a write there runs again.
    #[test]
    fn a_run_reads_the_workspace_database_and_its_own() {
        let workspace = Path::new("/w/stoat.duckdb");
        let file = TableSource::File {
            buffer: BufferId::new(0),
            format: SourceFormat::Csv,
        };
        let shop = TableSource::Database {
            path: PathBuf::from("/w/shop.duckdb"),
            relation: None,
        };
        let reads_from = |source, database| reads(source, Path::new(database), workspace);

        assert_eq!(
            [
                reads_from(&file, "/w/stoat.duckdb"),
                reads_from(&shop, "/w/stoat.duckdb"),
                reads_from(&shop, "/w/shop.duckdb"),
                reads_from(&file, "/w/shop.duckdb"),
                reads_from(&shop, "/w/far.duckdb"),
            ],
            [true, true, true, false, false],
        );
    }
}
