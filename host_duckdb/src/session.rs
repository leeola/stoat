use crate::{
    cell, types::DuckType, ColumnInfo, Database, DuckError, ReadEvent, RelationInfo, RelationKind,
    BATCH_ROWS,
};
use duckdb::{Connection, Error, InterruptHandle};
use std::{
    borrow::Cow,
    collections::HashMap,
    mem,
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, PoisonError,
    },
};

/// The columns of every relation the database itself holds, in each
/// relation's declared order.
const COLUMNS_SQL: &str = "SELECT schema_name, table_name, column_name, data_type \
    FROM duckdb_columns() \
    WHERE database_name = current_database() AND NOT internal \
    ORDER BY schema_name, table_name, column_index";

/// The tables and views the database itself holds, by schema and then by
/// creation, which their catalog oids follow.
///
/// A temporary table lives in the database `temp`, so the database filter and
/// the `temporary` flag each leave it out.
const RELATIONS_SQL: &str = "SELECT schema_name, table_name AS name, false AS is_view, \
    comment, table_oid AS oid \
    FROM duckdb_tables() \
    WHERE database_name = current_database() AND NOT internal AND NOT temporary \
    UNION ALL \
    SELECT schema_name, view_name, true, comment, view_oid \
    FROM duckdb_views() \
    WHERE database_name = current_database() AND NOT internal AND NOT temporary \
    ORDER BY schema_name, oid";

/// Each schema's relations by name, each with its columns in declared order.
type ColumnsBySchema = HashMap<String, HashMap<String, Vec<ColumnInfo>>>;

/// The open DuckDB instances behind a host, one for each database key.
///
/// DuckDB answers a second open of a file with a second instance over it, so
/// the table hands every [`Session`] of a key a connection to the one instance
/// it holds for that key. [`crate::LocalDuck`] keys databases by file, and the
/// in-memory host by the path as given.
///
/// The table counts the sessions of each instance rather than holding a `Weak`
/// to it. A `Weak` that fails to upgrade says nothing about whether the old
/// instance has finished closing, so a join beside it could open the file a
/// second time.
pub(crate) struct Pool {
    open: Mutex<HashMap<PathBuf, Shared>>,
}

/// One open instance and the number of sessions that use it.
struct Shared {
    /// The connection later sessions clone theirs from.
    root: Connection,
    users: usize,
}

/// A session's hold on its key's instance, given back to the pool when the
/// session drops.
struct Lease {
    pool: Arc<Pool>,
    key: PathBuf,
}

/// One connection to a pooled instance, the [`Database`] the hosts hand out.
///
/// `conn` is declared before `_lease`, so the session's own connection closes
/// before the lease runs. The last lease of an instance then drops its last
/// connection under the table lock, and a join of the same key that waits on
/// the lock opens the file only after the instance has closed.
pub(crate) struct Session {
    conn: Mutex<Connection>,
    /// The engine's way to stop the statement `conn` is running.
    ///
    /// It takes no lock on `conn`, so another thread, or a read's own sink,
    /// can use it while a statement holds the connection.
    interrupt: Arc<InterruptHandle>,
    /// Whether an interrupt arrived since `read` or `execute` last took the
    /// connection.
    ///
    /// DuckDB fails an interrupted statement with a plain failure whose code
    /// says nothing of the cause, so this flag is what tells an interrupt
    /// apart from a statement that failed on its own.
    interrupted: AtomicBool,
    /// Whether [`Database::interrupt`] reaches the engine, which holds only
    /// while a read or the statements of an execute run.
    ///
    /// An interrupt that landed on the rollback after a failed execute would
    /// leave the connection in an aborted transaction that fails every later
    /// statement, so the rollback runs disarmed.
    armed: Mutex<bool>,
    _lease: Lease,
}

/// A read or the statements of an execute in flight, during which
/// [`Database::interrupt`] reaches the engine.
///
/// Dropping it disarms the session, also when the statement fails or a sink
/// panics.
struct Armed<'a> {
    armed: &'a Mutex<bool>,
}

impl Pool {
    pub(crate) fn new() -> Arc<Pool> {
        Arc::new(Pool {
            open: Mutex::new(HashMap::new()),
        })
    }

    /// A session of the instance of `key`, which `open` makes when the pool
    /// holds none.
    ///
    /// A fresh instance runs in UTC, and every later session of it inherits
    /// that, so zoned values read and print the same on every machine. Any
    /// failure is [`DuckError::Open`] for `key`.
    pub(crate) fn join(
        self: &Arc<Self>,
        key: &Path,
        open: impl FnOnce() -> Result<Connection, Error>,
    ) -> Result<Session, DuckError> {
        let failed = |error: Error| DuckError::Open {
            path: key.to_path_buf(),
            reason: error.to_string(),
        };
        let conn = {
            let mut table = self.open.lock().unwrap_or_else(PoisonError::into_inner);
            match table.get_mut(key) {
                Some(shared) => {
                    let conn = shared.root.try_clone().map_err(failed)?;
                    shared.users += 1;
                    conn
                },
                None => {
                    let root = open().map_err(failed)?;
                    root.execute_batch("SET GLOBAL TimeZone = 'UTC'")
                        .map_err(failed)?;
                    let conn = root.try_clone().map_err(failed)?;
                    table.insert(key.to_path_buf(), Shared { root, users: 1 });
                    conn
                },
            }
        };
        let interrupt = conn.interrupt_handle();

        // A lease drops by taking the table lock, so it is built only once the
        // guard above is released.
        Ok(Session {
            conn: Mutex::new(conn),
            interrupt,
            interrupted: AtomicBool::new(false),
            armed: Mutex::new(false),
            _lease: Lease {
                pool: Arc::clone(self),
                key: key.to_path_buf(),
            },
        })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // A drop that panics while its thread unwinds aborts the process, so
        // a poisoned table is taken as it stands.
        let mut table = self
            .pool
            .open
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(shared) = table.get_mut(&self.key) else {
            return;
        };
        shared.users -= 1;
        if shared.users == 0 {
            table.remove(&self.key);
        }
    }
}

impl Session {
    /// Let [`Database::interrupt`] reach the engine until the guard drops.
    fn arm(&self) -> Armed<'_> {
        *self.armed.lock().unwrap_or_else(PoisonError::into_inner) = true;
        Armed { armed: &self.armed }
    }

    /// The error a failed statement of `read` or `execute` answers.
    fn failure(&self, error: Error) -> DuckError {
        if self.interrupted.load(Ordering::SeqCst) {
            DuckError::Interrupted
        } else {
            sql_error(error)
        }
    }

    /// Hand a batch of rows to `sink`, or answer [`DuckError::Interrupted`]
    /// when an interrupt arrived since the read began.
    ///
    /// DuckDB holds the whole result once the statement has run, and it may
    /// hand out more of it after an interrupt, so the read checks the flag
    /// itself before every batch.
    fn send(
        &self,
        sink: &mut dyn FnMut(ReadEvent) -> ControlFlow<()>,
        rows: ReadEvent,
    ) -> Result<ControlFlow<()>, DuckError> {
        if self.interrupted.load(Ordering::SeqCst) {
            return Err(DuckError::Interrupted);
        }
        Ok(sink(rows))
    }
}

impl Database for Session {
    fn execute(&self, statements: &[&str]) -> Result<(), DuckError> {
        let conn = self.conn.lock().expect("duckdb session lock");
        self.interrupted.store(false, Ordering::SeqCst);
        let failed = |error: Error| self.failure(error);

        // Only the caller's statements run armed. The guard drops before the
        // transaction, so the rollback that dropping it runs after a failure
        // cannot be interrupted, and neither can the commit.
        let tx = conn.unchecked_transaction().map_err(failed)?;
        {
            let _armed = self.arm();
            for statement in statements {
                tx.execute_batch(statement).map_err(failed)?;
            }
        }
        tx.commit().map_err(failed)
    }

    fn relations(&self) -> Result<Vec<RelationInfo>, DuckError> {
        let conn = self.conn.lock().expect("duckdb session lock");
        let tx = conn.unchecked_transaction().map_err(sql_error)?;
        let mut columns = relation_columns(&tx).map_err(sql_error)?;
        let mut relations = listed_relations(&tx).map_err(sql_error)?;

        for relation in &mut relations {
            if relation.kind == RelationKind::Table {
                relation.rows =
                    row_count(&tx, &relation.schema, &relation.name).map_err(sql_error)?;
            }
            if let Some(found) = columns
                .get_mut(relation.schema.as_str())
                .and_then(|named| named.remove(relation.name.as_str()))
            {
                relation.columns = found;
            }
        }

        tx.commit().map_err(sql_error)?;
        Ok(relations)
    }

    fn read(
        &self,
        sql: &str,
        sink: &mut dyn FnMut(ReadEvent) -> ControlFlow<()>,
    ) -> Result<(), DuckError> {
        let conn = self.conn.lock().expect("duckdb session lock");
        self.interrupted.store(false, Ordering::SeqCst);
        let _armed = self.arm();
        let failed = |error: Error| self.failure(error);

        let columns = describe(&conn, sql).map_err(failed)?;
        let types: Vec<DuckType> = columns
            .iter()
            .map(|column| DuckType::parse(&column.type_text))
            .collect();

        if sink(ReadEvent::Columns(columns.clone())).is_break() {
            return Ok(());
        }

        let readable: Vec<DuckType> = types.iter().map(DuckType::readable).collect();
        let mut statement = conn
            .prepare(&readable_select(sql, &columns, &types))
            .map_err(failed)?;
        let mut rows = statement.query([]).map_err(failed)?;
        let mut batch = Vec::with_capacity(BATCH_ROWS);
        while let Some(row) = rows.next().map_err(failed)? {
            let mut cells = Vec::with_capacity(columns.len());
            for (i, (column, ty)) in columns.iter().zip(&readable).enumerate() {
                let value = row.get_ref(i).map_err(failed)?;
                cells.push(cell::read(value, ty, &column.name));
            }
            batch.push(cells);

            if batch.len() == BATCH_ROWS {
                let full = mem::replace(&mut batch, Vec::with_capacity(BATCH_ROWS));
                if self.send(sink, ReadEvent::Rows(full))?.is_break() {
                    return Ok(());
                }
            }
        }

        if !batch.is_empty() {
            let _ = self.send(sink, ReadEvent::Rows(batch))?;
        }
        Ok(())
    }

    fn interrupt(&self) {
        // The flag is set first, so the failure the engine raises always
        // finds it set. The engine is reached under the `armed` lock, so a
        // disarm waits out an interrupt in flight.
        self.interrupted.store(true, Ordering::SeqCst);
        let armed = self.armed.lock().unwrap_or_else(PoisonError::into_inner);
        if *armed {
            self.interrupt.interrupt();
        }
    }
}

impl Drop for Armed<'_> {
    fn drop(&mut self) {
        *self.armed.lock().unwrap_or_else(PoisonError::into_inner) = false;
    }
}

/// The columns of the database's own relations, found by schema and then by
/// relation name.
fn relation_columns(conn: &Connection) -> Result<ColumnsBySchema, Error> {
    let mut statement = conn.prepare(COLUMNS_SQL)?;
    let mut rows = statement.query([])?;
    let mut columns = ColumnsBySchema::new();
    while let Some(row) = rows.next()? {
        columns
            .entry(row.get(0)?)
            .or_default()
            .entry(row.get(1)?)
            .or_default()
            .push(ColumnInfo {
                name: row.get(2)?,
                type_text: row.get(3)?,
            });
    }
    Ok(columns)
}

/// The database's own tables and views in the order of [`RELATIONS_SQL`],
/// with no rows counted and no columns.
fn listed_relations(conn: &Connection) -> Result<Vec<RelationInfo>, Error> {
    let mut statement = conn.prepare(RELATIONS_SQL)?;
    let relations = statement.query_map([], |row| {
        let kind = if row.get(2)? {
            RelationKind::View
        } else {
            RelationKind::Table
        };
        Ok(RelationInfo {
            schema: row.get(0)?,
            name: row.get(1)?,
            kind,
            rows: None,
            columns: Vec::new(),
            comment: row.get(3)?,
        })
    })?;
    relations.collect()
}

/// The exact number of rows of the table `schema.name`.
fn row_count(conn: &Connection, schema: &str, name: &str) -> Result<Option<u64>, Error> {
    let sql = format!(
        "SELECT count(*) FROM {}.{}",
        quote_ident(schema),
        quote_ident(name)
    );
    let count: i64 = conn.query_row(&sql, [], |row| row.get(0))?;
    Ok(u64::try_from(count).ok())
}

/// The columns `sql` answers, each with DuckDB's type text.
///
/// When the describe fails and `sql` fails on its own as well, the error is
/// that of `sql`, so its message quotes the caller's text and not the
/// `DESCRIBE` in front of it.
fn describe(conn: &Connection, sql: &str) -> Result<Vec<ColumnInfo>, Error> {
    described_columns(conn, sql).map_err(|error| conn.prepare(sql).err().unwrap_or(error))
}

fn described_columns(conn: &Connection, sql: &str) -> Result<Vec<ColumnInfo>, Error> {
    let mut statement = conn.prepare(&format!("DESCRIBE {sql}"))?;
    let columns = statement.query_map([], |row| {
        Ok(ColumnInfo {
            name: row.get(0)?,
            type_text: row.get(1)?,
        })
    })?;
    columns.collect()
}

/// `sql` with each column the host does not read natively cast to its
/// readable type, or `sql` itself when every column reads natively.
///
/// The outer select reaches the columns by position, so it keeps columns that
/// share a name, and it keeps the order of `sql`.
fn readable_select<'a>(sql: &'a str, columns: &[ColumnInfo], types: &[DuckType]) -> Cow<'a, str> {
    if types.iter().all(DuckType::is_readable) {
        return Cow::Borrowed(sql);
    }

    let items: Vec<String> = columns
        .iter()
        .zip(types)
        .enumerate()
        .map(|(i, (column, ty))| {
            let (position, name) = (i + 1, quote_ident(&column.name));
            if ty.is_readable() {
                format!("#{position} AS {name}")
            } else {
                format!("CAST(#{position} AS {}) AS {name}", ty.readable())
            }
        })
        .collect();
    // The line breaks keep a `--` comment at the end of `sql` from swallowing
    // the closing parenthesis.
    Cow::Owned(format!("SELECT {} FROM (\n{sql}\n)", items.join(", ")))
}

/// `name` as a DuckDB identifier, in double quotes with each inner quote
/// doubled, so any table name reads as itself.
fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn sql_error(error: Error) -> DuckError {
    DuckError::Sql {
        reason: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{Pool, Session};
    use crate::{Database, DuckError};
    use duckdb::Connection;
    use std::{cell::Cell, path::Path, sync::Arc};

    const CREATE_T: &str = "CREATE TABLE t (x INTEGER)";

    fn join(pool: &Arc<Pool>, opens: &Cell<usize>) -> Session {
        pool.join(Path::new("/w/t.duckdb"), || {
            opens.set(opens.get() + 1);
            Connection::open_in_memory()
        })
        .expect("a session")
    }

    fn t_exists() -> Result<(), DuckError> {
        Err(DuckError::Sql {
            reason: "Catalog Error: Table with name \"t\" already exists!".into(),
        })
    }

    #[test]
    fn sessions_of_one_key_share_a_database() {
        let (pool, opens) = (Pool::new(), Cell::new(0));
        let a = join(&pool, &opens);
        a.execute(&[CREATE_T]).expect("t");

        let b = join(&pool, &opens);
        assert_eq!((b.execute(&[CREATE_T]), opens.get()), (t_exists(), 1));
    }

    #[test]
    fn last_session_closes_the_database() {
        let (pool, opens) = (Pool::new(), Cell::new(0));
        let a = join(&pool, &opens);
        a.execute(&[CREATE_T]).expect("t");
        let b = join(&pool, &opens);
        drop(a);

        let c = join(&pool, &opens);
        assert_eq!((c.execute(&[CREATE_T]), opens.get()), (t_exists(), 1));

        drop((b, c));
        let d = join(&pool, &opens);
        assert_eq!((d.execute(&[CREATE_T]), opens.get()), (Ok(()), 2));
    }

    #[test]
    fn failed_statement_rolls_back_the_batch() {
        let session = join(&Pool::new(), &Cell::new(0));
        let made = "CREATE TABLE made (a INTEGER)";
        assert_eq!(
            session.execute(&[made, "SELEC 1"]),
            Err(DuckError::Sql {
                reason:
                    "Parser Error: syntax error at or near \"SELEC\"\n\nLINE 1: SELEC 1\n        ^"
                        .into(),
            })
        );
        assert_eq!(session.execute(&[made]), Ok(()));
    }
}
