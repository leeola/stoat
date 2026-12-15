//! The DuckDB host, the interface that every DuckDB feature opens and
//! changes a database through.
//!
//! [`DuckHost`] opens the database file at a path, and [`Database`] runs
//! statements on it and reads queries out of it as kit values. [`LocalDuck`]
//! serves both over libduckdb. The `memory` module serves them from
//! in-memory databases for tests, under the `test-support` feature.
//!
//! [`types::DuckType`] reads the type text DuckDB gives a column into a tree
//! that says which parts of it the host reads natively.
//!
//! [`DuckRelation`] is a table or view as a Kit relation, which runs the
//! statements a Kit run compiles for it, and [`Cancel`] stops the reads of one
//! run.
//!
//! [`write_rows`] writes the rows of a query that ends in `into` to a table,
//! in one transaction, and [`write_select`] makes the table from the query's
//! statement when DuckDB ran all of it.

pub use local::LocalDuck;
#[cfg(any(test, feature = "test-support"))]
pub use memory::MemoryDuckHost;
pub use relation::{Cancel, DuckRelation};
use snafu::Snafu;
use std::{
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
};
use stoat_kit::value::Value;
pub use write::{TableWrite, WriteError, write_rows, write_select};

mod cell;
// The local host layer is the syscall boundary itself, so its direct std::fs
// calls are the intended implementation, not a bypass.
#[allow(clippy::disallowed_methods)]
pub mod local;
#[cfg(any(test, feature = "test-support"))]
pub mod memory;
mod relation;
mod session;
pub mod types;
mod write;

/// The most rows one [`ReadEvent::Rows`] carries, the size of kit's own
/// batches.
pub const BATCH_ROWS: usize = 512;

/// Opens DuckDB databases by path.
///
/// Kept apart from [`Database`] so the host can be a cheap shared value
/// (`Arc<dyn DuckHost>`) while each database handle carries its own
/// connection.
pub trait DuckHost: Send + Sync {
    /// Open the database file at `path`.
    ///
    /// A missing file is [`DuckError::Missing`] unless `create`, which makes an
    /// empty database there. Every handle of one path shares one DuckDB
    /// instance, so each sees what the others commit, and the file closes when
    /// the last handle drops.
    fn open(&self, path: &Path, create: bool) -> Result<Arc<dyn Database>, DuckError>;
}

/// An open DuckDB database, reached through a connection of its own.
pub trait Database: Send + Sync {
    /// Run `statements` in order in one transaction.
    ///
    /// The first statement that fails rolls back every statement of the call
    /// and is the error. One entry may hold several statements separated by
    /// semicolons.
    fn execute(&self, statements: &[&str]) -> Result<(), DuckError> {
        self.execute_unless(statements, &AtomicBool::new(false))
    }

    /// Run `statements` as [`Database::execute`] does, unless `cancelled` is
    /// set by the time they would start.
    ///
    /// The flag is read once an interrupt of this handle would stop the
    /// statements. A caller that sets the flag and then calls
    /// [`Database::interrupt`] thus stops the run wherever the two land,
    /// though an interrupt alone does nothing to a run that has yet to begin.
    /// The call then answers [`DuckError::Interrupted`] and writes nothing,
    /// unless every statement had already run.
    fn execute_unless(&self, statements: &[&str], cancelled: &AtomicBool) -> Result<(), DuckError>;

    /// List the database's tables and views.
    ///
    /// The list runs by schema name and then by creation, so a schema's
    /// relations keep the order they were made in. Temporary and internal
    /// relations are left out. The list and its row counts are read in one
    /// transaction, so they describe one state of the database.
    fn relations(&self) -> Result<Vec<RelationInfo>, DuckError>;

    /// Run the query `sql`, one `SELECT` with no terminating `;`, and hand its
    /// columns and then its rows to `sink`.
    ///
    /// The sink gets one [`ReadEvent::Columns`] first, also for a result with
    /// no row, and then [`ReadEvent::Rows`] batches of 1 to [`BATCH_ROWS`]
    /// rows in the query's order. A sink that answers [`ControlFlow::Break`]
    /// ends the read with `Ok(())`, and a break on the columns runs no query.
    ///
    /// A value of a type the host does not read natively, such as an
    /// `INTERVAL` or a `UUID`, arrives as the text DuckDB casts it to, and a
    /// JSON value arrives as a document node.
    ///
    /// The sink runs on the calling thread while the handle is locked, so it
    /// must not call `read`, `execute`, or `relations` on the same handle.
    /// DuckDB holds the whole result before the first batch arrives.
    fn read(
        &self,
        sql: &str,
        sink: &mut dyn FnMut(ReadEvent) -> ControlFlow<()>,
    ) -> Result<(), DuckError>;

    /// Stop the read or execute this handle is running, which then answers
    /// [`DuckError::Interrupted`].
    ///
    /// The interrupt touches only this handle, so another handle of the same
    /// database keeps running. It holds until the read or execute ends, so it
    /// also stops a statement that starts after the call, such as the query a
    /// read runs once it has handed out the columns.
    ///
    /// A read notices it at its next batch at the latest, and any failure of a
    /// statement that was interrupted reads as [`DuckError::Interrupted`]. An
    /// execute whose statements have all run still commits. With nothing
    /// running it does nothing, and the handle runs its next statement as
    /// usual.
    ///
    /// It never waits for the running statement, so another thread, or a
    /// read's own sink, may call it while a statement holds the handle.
    ///
    /// See also:
    /// - [`Database::execute_unless`] to stop an execute that has yet to begin.
    fn interrupt(&self);
}

/// A table or view of a database, as [`Database::relations`] lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelationInfo {
    pub schema: String,
    pub name: String,
    pub kind: RelationKind,
    /// The table's exact count of rows. A view has none, since counting it
    /// would run its query.
    pub rows: Option<u64>,
    /// The relation's columns in their declared order.
    pub columns: Vec<ColumnInfo>,
    /// The text `COMMENT ON` gave the relation.
    pub comment: Option<String>,
}

/// Whether a relation stores its rows or computes them from a query.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RelationKind {
    Table,
    View,
}

/// A column of a relation or of a query's result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnInfo {
    pub name: String,
    /// The column's type as DuckDB's `DESCRIBE` spells it, such as
    /// `DECIMAL(10,2)` or `STRUCT("name" VARCHAR, tier VARCHAR)`.
    pub type_text: String,
}

/// One step of a [`Database::read`], which hands out the columns once and
/// then the rows in batches.
#[derive(Clone, Debug, PartialEq)]
pub enum ReadEvent {
    /// The query's columns, the first event of every read.
    Columns(Vec<ColumnInfo>),
    /// Rows in the query's order, each with one value per column.
    Rows(Vec<Vec<Value>>),
}

/// A failure to open a database or to run a statement on it.
///
/// No variant carries a location, so a test compares a whole error.
#[derive(Clone, Debug, PartialEq, Eq, Snafu)]
#[snafu(visibility(pub))]
pub enum DuckError {
    /// The path holds no database, and the open was not asked to make one.
    #[snafu(display("no database at {}", path.display()))]
    Missing { path: PathBuf },
    /// DuckDB could not open the database at `path`, for DuckDB's `reason`.
    #[snafu(display("cannot open {}: {reason}", path.display()))]
    Open { path: PathBuf, reason: String },
    /// DuckDB rejected a statement, and `reason` is its message unchanged.
    #[snafu(display("{reason}"))]
    Sql { reason: String },
    /// [`Database::interrupt`] stopped the statement.
    #[snafu(display("interrupted"))]
    Interrupted,
}

#[cfg(test)]
mod tests;
