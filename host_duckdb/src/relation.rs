//! DuckDB tables and views as Kit relations, and the token that stops their
//! reads.
//!
//! A Kit query over a DuckDB table hands DuckDB the leading steps it runs with
//! Kit's meaning, as one statement. [`DuckRelation`] runs that statement
//! through the host and answers its rows whole. [`Cancel`] stops the
//! statements of one run, those in flight and every later one.

use crate::{types::DuckType, Database, DuckError, ReadEvent, RelationInfo, RelationKind};
use std::{
    ops::ControlFlow,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, PoisonError,
    },
};
use stoat_kit::{
    source::{Relation, Row, SqlColumn, SqlError, SqlRelation, SqlResult, SqlTable},
    sql::{self, Compiled},
    value::Value,
};

/// A table or view of a DuckDB database as a Kit relation.
///
/// A run reads it through the statement it compiles for the relation's table,
/// which runs on the database and collects every row before the run sees the
/// first. Its name joins the database file's name and the relation's
/// schema-qualified name with `U+203A`, the text a status row shows for a
/// resolved name.
pub struct DuckRelation {
    database: Arc<dyn Database>,
    name: String,
    /// The table's count of rows when it was listed, which a view has none of.
    rows: Option<u64>,
    table: SqlTable,
    cancel: Cancel,
}

/// A token that stops the DuckDB reads of one Kit run.
///
/// The editor makes one for a run and hands a clone of it to every relation
/// the run reads. A token stays cancelled, so the next run takes a new one.
#[derive(Clone, Default)]
pub struct Cancel {
    state: Arc<CancelState>,
}

/// What the clones of one [`Cancel`] share.
#[derive(Default)]
struct CancelState {
    cancelled: AtomicBool,
    /// The database of each read in flight, once for each read.
    reading: Mutex<Vec<Arc<dyn Database>>>,
}

/// A read listed in its [`Cancel`], which a cancel interrupts until the guard
/// drops.
struct Reading<'a> {
    cancel: &'a Cancel,
    database: Arc<dyn Database>,
}

impl DuckRelation {
    /// The relation `info` describes in the database at `path`, which reads
    /// through `database` and stops on `cancel`.
    ///
    /// Nothing is read until a run reads the relation, so a relation dropped
    /// since it was listed fails that run's statement.
    pub fn new(
        database: Arc<dyn Database>,
        path: &Path,
        info: &RelationInfo,
        cancel: Cancel,
    ) -> DuckRelation {
        let file = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();
        let name = format!("{file} \u{203a} {}.{}", info.schema, info.name);

        // A column of the table's own named rowid hides DuckDB's row numbers,
        // and DuckDB matches names regardless of ASCII case.
        let row_ids = info.kind == RelationKind::Table
            && !info
                .columns
                .iter()
                .any(|column| column.name.eq_ignore_ascii_case("rowid"));
        let columns = info
            .columns
            .iter()
            .map(|column| SqlColumn {
                name: Arc::from(column.name.as_str()),
                ty: DuckType::parse(&column.type_text).sql_type(),
            })
            .collect();
        let table = SqlTable {
            database: Arc::from(&*path.to_string_lossy()),
            schema: Arc::from(info.schema.as_str()),
            name: Arc::from(info.name.as_str()),
            columns,
            row_ids,
        };

        DuckRelation {
            database,
            name,
            rows: info.rows,
            table,
            cancel,
        }
    }
}

impl Relation for DuckRelation {
    fn name(&self) -> &str {
        &self.name
    }

    fn count(&self) -> Option<u64> {
        self.rows
    }

    fn columns(&self) -> Vec<Arc<str>> {
        self.table
            .columns
            .iter()
            .map(|column| Arc::clone(&column.name))
            .collect()
    }

    /// The rows of the statement that reads the whole relation.
    ///
    /// A scan has no way to report a failure, so a statement that fails yields
    /// no row.
    fn scan(self: Arc<Self>) -> Box<dyn Iterator<Item = Row> + Send> {
        let Compiled {
            sql: statement,
            shape,
            ..
        } = sql::compile(&self.table, &[]);
        let rows = self
            .select(&statement)
            .map_or_else(|_| Vec::new(), |result| result.rows);

        // The shape of a whole row is a record, which reads every row, so the
        // null never stands in for one.
        Box::new(rows.into_iter().map(move |cells| Row {
            value: shape.read(&cells).unwrap_or(Value::Null),
            origin: None,
            depth: None,
        }))
    }

    fn sql(&self) -> Option<&dyn SqlRelation> {
        Some(self)
    }
}

impl SqlRelation for DuckRelation {
    fn table(&self) -> &SqlTable {
        &self.table
    }

    fn select(&self, statement: &str) -> Result<SqlResult, SqlError> {
        let Some(_reading) = self.cancel.enter(&self.database) else {
            return Err(SqlError::Interrupted);
        };

        let mut types = Vec::new();
        let mut rows = Vec::new();
        // FIXME: A cancel that lands after the flag check and before DuckDB
        // starts the statement interrupts nothing, so that statement runs to its
        // first batch.
        let read = self.database.read(statement, &mut |event| {
            if self.cancel.is_cancelled() {
                return ControlFlow::Break(());
            }
            match event {
                ReadEvent::Columns(columns) => {
                    types = columns.into_iter().map(|column| column.type_text).collect();
                },
                ReadEvent::Rows(batch) => rows.extend(batch),
            }
            ControlFlow::Continue(())
        });

        // A read the sink broke off ends with `Ok` and only part of the rows.
        if self.cancel.is_cancelled() {
            return Err(SqlError::Interrupted);
        }
        match read {
            Ok(()) => Ok(SqlResult { types, rows }),
            Err(DuckError::Interrupted) => Err(SqlError::Interrupted),
            Err(error) => Err(SqlError::Failed(error.to_string())),
        }
    }
}

impl Cancel {
    pub fn new() -> Cancel {
        Cancel::default()
    }

    /// Stop every read of a relation made with this token or a clone of it.
    ///
    /// A read in flight is interrupted, and every later read refuses at once,
    /// each ending with [`SqlError::Interrupted`]. It never waits for a read
    /// to end, so any thread may call it.
    pub fn cancel(&self) {
        self.state.cancelled.store(true, Ordering::SeqCst);
        let reading = self
            .state
            .reading
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for database in reading.iter() {
            database.interrupt();
        }
    }

    /// Whether [`Cancel::cancel`] has run on this token or a clone of it.
    pub fn is_cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::SeqCst)
    }

    /// List a read of `database`, or answer `None` when the token is
    /// cancelled.
    ///
    /// The flag is read under the lock that [`Cancel::cancel`] takes after it
    /// sets the flag, so a cancel either finds the read listed or the read
    /// finds the flag set.
    fn enter(&self, database: &Arc<dyn Database>) -> Option<Reading<'_>> {
        let mut reading = self
            .state
            .reading
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.is_cancelled() {
            return None;
        }

        reading.push(Arc::clone(database));
        Some(Reading {
            cancel: self,
            database: Arc::clone(database),
        })
    }
}

impl Drop for Reading<'_> {
    fn drop(&mut self) {
        // A drop that panics while its thread unwinds aborts the process, so
        // a poisoned list is taken as it stands.
        let mut reading = self
            .cancel
            .state
            .reading
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(at) = reading
            .iter()
            .position(|database| Arc::ptr_eq(database, &self.database))
        {
            reading.swap_remove(at);
        }
    }
}
