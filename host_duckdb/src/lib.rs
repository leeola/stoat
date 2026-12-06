//! The DuckDB host, the interface that every DuckDB feature opens and
//! changes a database through.
//!
//! [`DuckHost`] opens the database file at a path, and [`Database`] runs
//! statements on it. [`LocalDuck`] serves both over libduckdb. The `memory`
//! module serves them from in-memory databases for tests, under the
//! `test-support` feature.
//!
//! [`types::DuckType`] reads the type text DuckDB gives a column into a tree
//! that says which parts of it the host reads natively.

pub use local::LocalDuck;
#[cfg(any(test, feature = "test-support"))]
pub use memory::MemoryDuckHost;
use snafu::Snafu;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

// The local host layer is the syscall boundary itself, so its direct std::fs
// calls are the intended implementation, not a bypass.
#[allow(clippy::disallowed_methods)]
pub mod local;
#[cfg(any(test, feature = "test-support"))]
pub mod memory;
mod session;
pub mod types;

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
    fn execute(&self, statements: &[&str]) -> Result<(), DuckError>;

    /// List the database's tables and views.
    ///
    /// The list runs by schema name and then by creation, so a schema's
    /// relations keep the order they were made in. Temporary and internal
    /// relations are left out. The list and its row counts are read in one
    /// transaction, so they describe one state of the database.
    fn relations(&self) -> Result<Vec<RelationInfo>, DuckError>;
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

/// A column of a relation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnInfo {
    pub name: String,
    /// The column's type as DuckDB's `DESCRIBE` spells it, such as
    /// `DECIMAL(10,2)` or `STRUCT("name" VARCHAR, tier VARCHAR)`.
    pub type_text: String,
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
}

#[cfg(test)]
mod tests;
