//! The writes a table view makes to a DuckDB table.
//!
//! `:apply` writes the rows the view's last run previewed for its query's
//! `into`. An import writes every record of a data file, the view's own or
//! one its catalog lists.
//!
//! A write holds its database until DuckDB ends the transaction, so it runs
//! on the blocking pool and its end comes back to the run loop. The written
//! table then takes the view's pane, since a second write of the same table
//! would find it made.

use crate::{
    app::Stoat,
    cell_text, data_yaml, file_content,
    host::{
        Database, DuckHost, FsHost,
        duckdb::{self, TableWrite, WriteError},
    },
    pane::{PaneId, View},
    paths,
    table::{
        self, SourceFormat, TableId, TableSource, TableState, WORKSPACE_DATABASE, catalog,
        relation::{self, RelationRef},
    },
    workspace::Workspace,
};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};
use stoat_kit::{
    diag::{Code, Diagnostic},
    doc::Doc,
    plan::{IntoMode, TableName},
    run::PendingInto,
    sink::Schema,
    source::{DocRelation, Relation, Row},
    span::Span,
};
use stoat_language::Language;
use stoat_scheduler::{Executor, Task};
use stoat_text::Rope;
use tokio::sync::{
    Notify,
    mpsc::{self, UnboundedReceiver, error::TryRecvError},
};

/// The status of an apply that finds no write to start.
pub(super) const NOTHING_TO_APPLY: &str = "nothing to apply";

/// The status of an import with no data file's view focused.
const NOT_A_DATA_FILE: &str = "import reads a data file";

/// The status of an import of a buffer that no file holds, which leaves the
/// table no name.
const NO_FILE_PATH: &str = "import needs a file path";

/// The status of a write that finds one of its table's writes going.
pub const WRITE_RUNNING: &str = "a write is running";

/// The end of a write's job.
///
/// It holds the count of rows written, or `None` for a table that one
/// statement made, or else why the database wrote nothing.
type WriteEnd = Result<Option<u64>, Diagnostic>;

/// A write of a table view on the blocking pool, and the channel its end
/// comes back on.
///
/// Dropping it stops the write. A job that has not begun its statements
/// writes nothing, and a statement already running is interrupted, so DuckDB
/// rolls it back. A write whose statements have all run still commits.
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
    kind: WriteKind,
    _task: Task<()>,
}

impl PendingWrite {
    fn start(executor: &Executor, job: WriteJob, redraw: &Arc<Notify>, kind: WriteKind) -> Self {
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
            kind,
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

/// What started a write, which decides the words of its status and whether
/// its refusal marks the view's query.
enum WriteKind {
    /// An apply of the query's `into`, with the version of the query's text
    /// that the previewing run read, which the span of the `into` step points
    /// into.
    Apply { query_version: Option<u64> },
    /// An import of a data file, its path as the status shows it.
    Import { file: String },
}

/// What a write's job takes off the run loop, from the table as the write
/// starts, so a later edit of the view neither stops nor changes it.
struct WriteJob {
    duck: Arc<dyn DuckHost>,
    database: PathBuf,
    into: PendingInto,
    /// The note the written table carries, which an import sets to the file it
    /// read.
    comment: Option<String>,
    rows: JobRows,
}

impl WriteJob {
    /// Read the rows, open the database, and write, answering how the write
    /// ended, or `None` when the table stopped wanting the write by the time
    /// the database opened.
    ///
    /// A file's text is read before the database opens, so a file that does
    /// not parse leaves the database as it was.
    fn run(
        self,
        handle: &Mutex<Option<Arc<dyn Database>>>,
        cancel: &AtomicBool,
    ) -> Option<WriteEnd> {
        let (fields, rows) = match self.rows.read(self.into.step) {
            Ok(read) => read,
            Err(diagnostic) => return Some(Err(diagnostic)),
        };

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

        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let target = WriteTarget {
            path: &self.database,
            into: &self.into,
            comment: self.comment.as_deref(),
            cancelled: cancel,
        };
        Some(target.write(&*database, &fields, &rows))
    }
}

/// Where a write's job takes the rows it writes.
enum JobRows {
    /// The rows the view's last run previewed, with the fields from
    /// [`seed_fields`] that the written columns start from.
    Previewed {
        fields: Vec<Arc<str>>,
        rows: Vec<Row>,
    },
    /// The records of a data file, read from its text, or the document
    /// already read from that text.
    File {
        text: FileText,
        name: String,
        format: SourceFormat,
        doc: Option<Arc<Doc>>,
        /// The editor's YAML grammar, which a YAML file reads with.
        yaml: Option<Arc<Language>>,
    },
}

impl JobRows {
    /// The fields the written columns start from, then the rows.
    ///
    /// A file's fields are its header's names, so a file of no record still
    /// writes its columns. A file that does not read or parse, or whose JSON
    /// the reader had to guess at, is refused at `step` with its name and the
    /// error, as a run words it.
    fn read(self, step: Span) -> Result<(Vec<Arc<str>>, Vec<Row>), Diagnostic> {
        match self {
            JobRows::Previewed { fields, rows } => Ok((fields, rows)),
            JobRows::File {
                text,
                name,
                format,
                doc,
                yaml,
            } => {
                let refusal =
                    |error: String| Diagnostic::new(Code::Source, step, format!("{name}: {error}"));
                let doc = match doc {
                    Some(doc) => doc,
                    None => {
                        let text = text.read().map_err(|error| refusal(error.to_string()))?;
                        let doc = table::read_doc(&name, text, format, yaml.as_deref())
                            .map_err(|error| refusal(error.to_string()))?;
                        if let Some(guess) = table::guess(&doc) {
                            return Err(refusal(guess));
                        }
                        doc
                    },
                };
                let relation = Arc::new(DocRelation(doc));
                Ok((relation.columns(), relation.scan().collect()))
            },
        }
    }
}

/// Where an import's job reads the text of its file.
enum FileText {
    /// The text of the file's open buffer as the import starts, unsaved edits
    /// too.
    Buffer(Rope),
    /// The file on disk, read when the job runs.
    Disk { fs: Arc<dyn FsHost>, path: PathBuf },
}

impl FileText {
    /// The file's text, decompressed when the file on disk is a gzip stream.
    fn read(self) -> io::Result<Arc<str>> {
        match self {
            FileText::Buffer(text) => Ok(Arc::from(text.to_string())),
            FileText::Disk { fs, path } => {
                file_content::read_text_via_host(&*fs, &path).map(Arc::from)
            },
        }
    }
}

/// Where a job that read its rows writes them.
struct WriteTarget<'a> {
    /// The database's file. A run's statement makes the table only when it
    /// reads this file.
    path: &'a Path,
    into: &'a PendingInto,
    comment: Option<&'a str>,
    /// The job's flag, which the write's statements read once an interrupt
    /// would stop them.
    cancelled: &'a AtomicBool,
}

impl WriteTarget<'_> {
    /// Run the run's statement when it reads this database, which keeps each
    /// column's DuckDB type, or else write `rows` in columns that start from
    /// `fields`.
    fn write(&self, database: &dyn Database, fields: &[Arc<str>], rows: &[Row]) -> WriteEnd {
        let step = self.into.step;
        let write = TableWrite {
            table: &self.into.table,
            mode: self.into.mode,
            comment: self.comment,
            cancelled: Some(self.cancelled),
        };
        if let Some(select) = &self.into.select
            && Path::new(&*select.database) == self.path
        {
            return duckdb::write_select(database, &write, &select.sql)
                .map(|()| None)
                .map_err(|error| error.diagnostic(step));
        }

        let mut schema = Schema::new(fields);
        for row in rows {
            schema.add(&row.value);
        }
        let columns = schema.finish(step)?;
        duckdb::write_rows(
            database,
            &write,
            &columns,
            rows.iter().map(|row| &row.value),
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
///
/// See also:
/// - [`table::export::apply`] for an `into` a file.
pub fn apply(stoat: &mut Stoat) {
    if let Err(refusal) = start(stoat) {
        stoat.set_status(refusal);
    }
}

/// Start the import of the data file of the focused pane's table into the
/// workspace's database on the blocking pool, or set a status that says why
/// none starts.
///
/// The table is the one the pane shows, or the one [`table::hosted`] behind
/// the Structured Text it shows. No pane shows a hosted table, so the text
/// keeps its pane when the write lands and the status reads what it wrote.
///
/// The import writes every record of the file's buffer, unsaved edits too,
/// whatever the table's query keeps, as [`import_file`] does. The view's
/// Import Notice goes once the import starts.
///
/// Only a data file's table imports, and only when its buffer has a path and
/// no write of the table is going.
pub fn import(stoat: &mut Stoat) {
    let (id, file) = match focused_file(stoat.active_workspace()) {
        Ok(found) => found,
        Err(refusal) => {
            stoat.set_status(refusal);
            return;
        },
    };

    let ws = stoat.active_workspace_mut();
    ws.tables[id].notice = false;
    let database = ws.git_root.join(WORKSPACE_DATABASE);
    import_file(stoat, id, &file, &database);
}

/// Start the import of the data file at `file` into a new table of the
/// database at `database` on the blocking pool, as a write of table view
/// `table`, and set the status that says what it writes.
///
/// The table is `main.<name>` for the name [`table_name`] makes of the file's,
/// and its comment says which file it came from by its path from the
/// workspace root. The rows are every record of the file's open buffer,
/// unsaved edits too, or of the file on disk when no buffer holds it. Its end
/// lands in a later [`table::pump_tables`] as an apply's does, so the written
/// table takes `table`'s pane. A name the database already holds refuses it,
/// and so does a file that does not read or parse.
///
/// A file whose name says no data format starts nothing and sets a status
/// that says so. A write already going on `table` stops for this one, so a
/// caller checks [`TableState::writing`] first.
pub fn import_file(stoat: &mut Stoat, table: TableId, file: &Path, database: &Path) {
    let Some(format) = table::source_format(file) else {
        stoat.set_status(NOT_A_DATA_FILE);
        return;
    };
    if !stoat.active_workspace().tables.contains_key(table) {
        return;
    }
    let executor = stoat.executor.clone();
    let redraw = Arc::clone(&stoat.redraw_notify);
    let duck = Arc::clone(&stoat.duck_host);
    let fs = Arc::clone(&stoat.fs_host);
    let yaml = data_yaml::grammar(&stoat.language_registry);
    let ws = stoat.active_workspace_mut();

    let shown = paths::display_relative_with_home(file, &ws.git_root, None);
    let name = paths::display_name(file);
    let into = PendingInto {
        table: TableName {
            schema: None,
            name: Arc::from(table_name(&name)),
        },
        mode: IntoMode::Create,
        step: Span::new(0, 0),
        select: None,
    };
    let (text, doc) = file_text(ws, table, file, fs);
    let rows = JobRows::File {
        text,
        name,
        format,
        doc,
        yaml,
    };

    let importing = format!("importing {shown} into {}", into.table);
    let job = WriteJob {
        duck,
        database: database.to_path_buf(),
        into,
        comment: Some(import_comment(&shown)),
        rows,
    };
    let write = PendingWrite::start(&executor, job, &redraw, WriteKind::Import { file: shown });
    ws.tables[table].write = Some(write);
    stoat.set_status(importing);
}

/// The words a Frame Label ends in for a table a write made at `at`, such as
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

/// The name of the table an import writes a file named `file_name` into.
///
/// It is the name up to its first `.`, lowercased, with each char that is not
/// an ASCII letter, digit, or `_` made `_`. A name that would be empty or
/// start with a digit gains a leading `_`, so `2024-q1 sales.csv` makes
/// `_2024_q1_sales`.
pub fn table_name(file_name: &str) -> String {
    let stem = file_name
        .split_once('.')
        .map_or(file_name, |(stem, _)| stem);
    let mut name: String = stem
        .chars()
        .map(|ch| match ch.to_ascii_lowercase() {
            plain @ ('a'..='z' | '0'..='9' | '_') => plain,
            _ => '_',
        })
        .collect();

    if name.is_empty() || name.starts_with(|ch: char| ch.is_ascii_digit()) {
        name.insert(0, '_');
    }
    name
}

/// The comment an import writes on the table it makes from the file at
/// `file`, the file's path from the workspace root.
///
/// A catalog reads it back to leave the file out of its raw files.
pub(super) fn import_comment(file: &str) -> String {
    format!("imported from {file}")
}

/// Take in the end of each write of the active workspace's tables that has
/// ended, and answer whether one did.
///
/// The written table replaces the writing view in the pane that shows it,
/// and every other table view that is not parked and whose run reads the
/// database runs again. The written table takes the writing view's catalog
/// with the written relation selected, marked new when the write made it,
/// and every catalog over the database reads its rows again. A refused apply
/// marks the `into` step and stays
/// pending, so another apply tries it again. A refused import leaves the view
/// as it was.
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
    if table.writing() {
        return Err(WRITE_RUNNING);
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
        comment: None,
        rows: JobRows::Previewed {
            fields: seed_fields(table),
            rows: table.result.rows.clone(),
        },
    };
    let kind = WriteKind::Apply {
        query_version: table.ran.map(|(_, query)| query),
    };
    table.write = Some(PendingWrite::start(&executor, job, &redraw, kind));
    Ok(())
}

/// The table of a data file that the focused pane shows, or hosts behind its
/// text as [`table::query_table_id`] answers, and the file's path, or why it
/// has none to import.
fn focused_file(ws: &Workspace) -> Result<(TableId, PathBuf), &'static str> {
    let id = table::query_table_id(ws).ok_or(NOT_A_DATA_FILE)?;
    let table = &ws.tables[id];
    let TableSource::File { buffer, .. } = table.source else {
        return Err(NOT_A_DATA_FILE);
    };
    if table.writing() {
        return Err(WRITE_RUNNING);
    }

    let path = ws.buffers.path_for(buffer).ok_or(NO_FILE_PATH)?;
    Ok((id, path.to_path_buf()))
}

/// Where an import of the file at `file` by table view `table` reads the
/// file's text, with the document that view already read from that text.
///
/// The text is the file's open buffer when `ws` holds one, else the file
/// on disk through `fs`.
fn file_text(
    ws: &Workspace,
    table: TableId,
    file: &Path,
    fs: Arc<dyn FsHost>,
) -> (FileText, Option<Arc<Doc>>) {
    let open = ws
        .buffers
        .id_for_path(file)
        .and_then(|buffer| Some((buffer, ws.buffers.get(buffer)?)));
    let Some((buffer, source)) = open else {
        let path = file.to_path_buf();
        return (FileText::Disk { fs, path }, None);
    };

    let source = source.read().expect("buffer poisoned");
    // The file's own view runs over the same text, so a document it read at
    // the buffer's version spares the job a second parse.
    let doc = ws
        .tables
        .get(table)
        .filter(
            |view| matches!(view.source, TableSource::File { buffer: own, .. } if own == buffer),
        )
        .and_then(|view| view.doc.as_ref())
        .filter(|(read, _)| *read == source.version())
        .map(|(_, doc)| Arc::clone(doc));
    (FileText::Buffer(source.rope().clone()), doc)
}

/// The fields the written columns start from before the rows add theirs, so
/// a result of no row still writes its columns.
///
/// A Path Column such as `customer.tier` gives its outermost field, since a
/// written row holds each field whole. A hidden column keeps only its name.
/// Rows carry their hidden fields, so the names count only when no row came.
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
    let hidden = hidden.iter().map(|name| Arc::from(outermost(name)));
    shown.chain(hidden).collect()
}

/// The outermost field of the column `name`, which is Kit text that puts some
/// keys in backticks, such as `` `unit price`.low ``.
fn outermost(name: &str) -> &str {
    let Some(quoted) = name.strip_prefix('`') else {
        return name.split_once('.').map_or(name, |(field, _)| field);
    };
    match quoted.split_once("`.") {
        Some((field, _)) => field,
        None => quoted.strip_suffix('`').unwrap_or(quoted),
    }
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
/// When the write made its table, the shown table takes the time it landed,
/// which its Frame Label ends in.
fn wrote(stoat: &mut Stoat, id: TableId, write: &PendingWrite, rows: Option<u64>) {
    let ws = stoat.active_workspace_mut();
    rerun_over(ws, &write.database, Some(id));

    let pane = ws
        .panes
        .all_panes()
        .find(|(_, pane)| matches!(pane.view, View::Table(shown) if shown == id))
        .map(|(pane, _)| pane);
    let relation = RelationRef {
        schema: write.table.schema_name().to_string(),
        name: write.table.name.to_string(),
    };
    let shown = pane.map(|pane| show_written(stoat, id, pane, write, &relation));

    catalog::reread(stoat, &write.database);
    let carried = shown
        .and_then(|shown| stoat.active_workspace_mut().tables.get_mut(shown))
        .and_then(|table| table.catalog.as_mut());
    if let Some(catalog) = carried {
        catalog.select(Some(&relation));
    }

    let wrote = match &write.kind {
        WriteKind::Apply { .. } => format!("wrote {}", write.table),
        WriteKind::Import { file } => format!("imported {file} into {}", write.table),
    };
    stoat.set_status(match rows {
        Some(rows) => format!("{wrote} \u{b7} {}", rows_text(rows)),
        None => wrote,
    });
}

/// Show `relation`, which `write` wrote, in pane `pane` in place of table `id`,
/// the view the write started from, and answer the shown table's id.
///
/// The shown table takes `id`'s catalog. A write that makes its table gives
/// the shown table the time of the write and marks the relation new in that
/// catalog.
fn show_written(
    stoat: &mut Stoat,
    id: TableId,
    pane: PaneId,
    write: &PendingWrite,
    relation: &RelationRef,
) -> TableId {
    // `show_relation` disposes of the table it replaces, so the catalog comes
    // off it first.
    let catalog = stoat
        .active_workspace_mut()
        .tables
        .get_mut(id)
        .and_then(|table| table.catalog.take());
    let shown = relation::show_relation(stoat, pane, &write.database, Some(relation.clone()));

    let made = write.makes_table.then(|| stoat.executor.system_now());
    let table = &mut stoat.active_workspace_mut().tables[shown];
    table.catalog = catalog;
    if let Some(now) = made {
        table.created = Some(now);
        if let Some(catalog) = &mut table.catalog {
            catalog.created.insert(relation.clone());
        }
    }
    shown
}

/// Run again every table of `ws` but `except` that is not parked and whose
/// run reads the database at `database`, which a write there gave new data.
pub(super) fn rerun_over(ws: &mut Workspace, database: &Path, except: Option<TableId>) {
    let workspace_database = ws.git_root.join(WORKSPACE_DATABASE);
    for (other, table) in &mut ws.tables {
        if Some(other) != except
            && !table.parked
            && reads(&table.source, database, &workspace_database)
        {
            table.run_again();
        }
    }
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
pub(super) fn rows_text(rows: u64) -> String {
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
/// An import wrote no step of the query, so its refusal only says why.
fn refused(stoat: &mut Stoat, id: TableId, write: &PendingWrite, diagnostic: Diagnostic) {
    stoat.set_status(diagnostic.message.clone());
    if let WriteKind::Apply { query_version } = write.kind {
        let ws = stoat.active_workspace_mut();
        publish_end(ws, id, query_version, Some(diagnostic));
    }
}

/// Publish the marks of table `id`'s query once a write of its `into` has
/// ended, those of its run and, for a write that wrote nothing, `refusal`.
///
/// `query` is the version of the query that the run read, which the marks point
/// into, so a query changed since keeps the marks it has. The result stays as it
/// was, so a refused write stays pending.
pub(super) fn publish_end(
    ws: &mut Workspace,
    id: TableId,
    query: Option<u64>,
    refusal: Option<Diagnostic>,
) {
    let Some(table) = ws.tables.get_mut(id) else {
        return;
    };
    let Some(buffer) = ws.buffers.get(table.query_buffer) else {
        return;
    };
    let buffer = buffer.read().expect("buffer poisoned");
    if query != Some(buffer.version()) {
        return;
    }

    let marks: Vec<Diagnostic> = table::run_marks(&table.result.diagnostics)
        .chain(&table.result.warnings)
        .cloned()
        .chain(refusal)
        .collect();
    table::publish_marks(table, &buffer.snapshot, &marks);
}

#[cfg(test)]
mod tests {
    use super::{
        FileText, JobRows, PendingWrite, WriteJob, WriteKind, created_text, reads, table_name,
    };
    use crate::{
        buffer::BufferId,
        host::{Database, DuckError, DuckHost, MemoryDuckHost, RelationInfo, duckdb::ReadEvent},
        table::{SourceFormat, TableSource},
    };
    use std::{
        ops::ControlFlow,
        path::{Path, PathBuf},
        sync::{Arc, Mutex, atomic::AtomicBool},
        time::{Duration, UNIX_EPOCH},
    };
    use stoat_kit::{
        plan::{IntoMode, TableName},
        run::{IntoSelect, PendingInto},
        span::Span,
    };
    use stoat_scheduler::TestScheduler;
    use stoat_text::Rope;
    use tokio::sync::Notify;

    const DATABASE: &str = "/w/stoat.duckdb";

    /// A DuckDB host whose databases drop the write in `pending` as the
    /// write's job reads their relations, which it does after it checks its
    /// flag and before its statements start.
    struct DroppingHost {
        duck: Arc<MemoryDuckHost>,
        pending: Arc<Mutex<Option<PendingWrite>>>,
    }

    struct DroppingDatabase {
        database: Arc<dyn Database>,
        pending: Arc<Mutex<Option<PendingWrite>>>,
    }

    impl DuckHost for DroppingHost {
        fn open(&self, path: &Path, create: bool) -> Result<Arc<dyn Database>, DuckError> {
            Ok(Arc::new(DroppingDatabase {
                database: self.duck.open(path, create)?,
                pending: Arc::clone(&self.pending),
            }))
        }
    }

    impl Database for DroppingDatabase {
        fn execute_unless(
            &self,
            statements: &[&str],
            cancelled: &AtomicBool,
        ) -> Result<(), DuckError> {
            self.database.execute_unless(statements, cancelled)
        }

        fn relations(&self) -> Result<Vec<RelationInfo>, DuckError> {
            let write = self.pending.lock().expect("pending write").take();
            drop(write);
            self.database.relations()
        }

        fn read(
            &self,
            sql: &str,
            sink: &mut dyn FnMut(ReadEvent) -> ControlFlow<()>,
        ) -> Result<(), DuckError> {
            self.database.read(sql, sink)
        }

        fn interrupt(&self) {
            self.database.interrupt();
        }
    }

    /// Dropping a write as its job reads the database's relations, after the
    /// job checked its flag and before the statements start, writes nothing,
    /// though the interrupt the drop sends finds nothing running.
    #[test]
    fn a_drop_after_the_job_checks_its_flag_writes_nothing() {
        let scheduler = Arc::new(TestScheduler::new());
        scheduler.hold_blocking();
        let duck = Arc::new(MemoryDuckHost::new());
        let pending = Arc::new(Mutex::new(None));
        let job = WriteJob {
            duck: Arc::new(DroppingHost {
                duck: Arc::clone(&duck),
                pending: Arc::clone(&pending),
            }),
            database: PathBuf::from(DATABASE),
            into: PendingInto {
                table: TableName {
                    schema: None,
                    name: Arc::from("rev"),
                },
                mode: IntoMode::Create,
                step: Span::new(0, 0),
                select: Some(IntoSelect {
                    database: Arc::from(DATABASE),
                    sql: "SELECT 42 AS n".to_string(),
                }),
            },
            comment: None,
            rows: JobRows::Previewed {
                fields: Vec::new(),
                rows: Vec::new(),
            },
        };

        let kind = WriteKind::Import {
            file: String::new(),
        };
        let write = PendingWrite::start(&scheduler.executor(), job, &Arc::new(Notify::new()), kind);
        *pending.lock().expect("pending write") = Some(write);
        scheduler.run_held_blocking();

        let tables = duck
            .open(Path::new(DATABASE), false)
            .and_then(|database| database.relations())
            .map(|relations| relations.len());
        assert_eq!(
            (pending.lock().expect("pending write").is_none(), tables),
            (true, Ok(0)),
        );
    }

    /// A table takes its file's name up to the first dot, lowercased, with a
    /// char outside ASCII letters, digits, and `_` made `_`, and a leading `_`
    /// before a digit or in place of no name.
    #[test]
    fn a_table_name_comes_from_the_file_stem() {
        assert_eq!(
            ["sales.csv.gz", "2024-q1 sales.csv", "Orders.JSON", ".csv"].map(table_name),
            ["sales", "_2024_q1_sales", "orders", "_"],
        );
    }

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

    /// An import is refused, as a run of the file's view is, where the reader
    /// had to guess what the file's JSON means, and reads a file whose errors
    /// each have a safe fix.
    #[test]
    fn a_file_import_refuses_a_guessed_json_text() {
        let rows = |text: &str| {
            let file = JobRows::File {
                text: FileText::Buffer(Rope::from(text)),
                name: "orders.json".to_string(),
                format: SourceFormat::Json,
                doc: None,
                yaml: None,
            };
            file.read(Span::new(0, 0))
                .map(|(_, rows)| rows.len())
                .map_err(|diagnostic| diagnostic.message)
        };

        assert_eq!(
            [rows("[{]"), rows("[1,]")],
            [
                Err(
                    "orders.json: line 1, column 3: missing } for the object on line 1".to_string()
                ),
                Ok(1),
            ],
        );
    }
}
