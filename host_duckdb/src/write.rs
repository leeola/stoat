//! Writes the rows of a query that ends in `into` to a table of a database.
//!
//! kit derives the table's columns from the rows and spells the statements
//! that make and fill the table. The host runs them in one transaction, so a
//! write that fails at any row leaves the database as it was. Before the
//! transaction it refuses a write the target cannot take, with an error that
//! becomes the diagnostic the editor shows at the `into` step.
//!
//! When DuckDB ran the whole query, [`write_select`] makes the table from the
//! query's own statement instead, so no row leaves DuckDB and each column
//! keeps DuckDB's type.

use crate::{BATCH_ROWS, Database, DuckError, RelationInfo, types::DuckType};
use std::{
    borrow::{Borrow, Cow},
    sync::{Arc, atomic::AtomicBool},
};
use stoat_kit::{
    diag::{Code, Diagnostic},
    plan::{IntoMode, TableName},
    sink::{self, ColumnType, TableColumn},
    span::Span,
    value::Value,
};

/// The table [`write_rows`] writes to, and how.
#[derive(Clone, Copy, Debug)]
pub struct TableWrite<'a> {
    pub table: &'a TableName,
    pub mode: IntoMode,
    /// The note the written table carries, such as the file an import read its
    /// rows from.
    pub comment: Option<&'a str>,
    /// A flag that stops the write once set, which the write reads as
    /// [`Database::execute_unless`] does.
    ///
    /// A caller that sets it and then interrupts the database stops the write
    /// wherever the two land, unless every statement had already run. A
    /// stopped write ends as [`WriteError::Failed`] with
    /// [`DuckError::Interrupted`].
    pub cancelled: Option<&'a AtomicBool>,
}

/// Why [`write_rows`] wrote nothing.
///
/// `table` is the table's name as messages show it, such as `main.sales`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteError {
    /// A create found a table or a view of the name.
    Exists { table: String },
    /// An append found no table of the name.
    NoTable { table: String },
    /// An append writes columns, or STRUCT fields, that the table lacks, each
    /// as its path, such as `c.vip` for the field `vip` of the column `c`.
    UnknownColumns { table: String, columns: Vec<String> },
    /// DuckDB refused the write, or the read of the relations before it.
    Failed { table: String, error: DuckError },
}

impl WriteError {
    /// The diagnostic the editor shows at `step`, the query's `into` step.
    ///
    /// A value its column cannot hold is [`Code::Type`], a column or field the
    /// table lacks is [`Code::Shape`], and every other refusal is
    /// [`Code::Source`].
    pub fn diagnostic(&self, step: Span) -> Diagnostic {
        match self {
            WriteError::Exists { table } => Diagnostic::new(
                Code::Source,
                step,
                format!(
                    "`{table}` exists \u{b7} add mode:replace to overwrite it, or mode:append to \
                     add to it"
                ),
            )
            .with_fix("add mode:replace", None),
            WriteError::NoTable { table } => Diagnostic::new(
                Code::Source,
                step,
                format!("`{table}` does not exist, so `mode:append` has no table to add to"),
            ),
            WriteError::UnknownColumns { table, columns } => {
                let columns: Vec<String> =
                    columns.iter().map(|column| format!("`{column}`")).collect();
                Diagnostic::new(
                    Code::Shape,
                    step,
                    format!("`{table}` has no column {}", columns.join(", ")),
                )
            },
            WriteError::Failed { table, error } => {
                let code = match error {
                    DuckError::Sql { reason } if reason.starts_with("Conversion Error") => {
                        Code::Type
                    },
                    _ => Code::Source,
                };
                Diagnostic::new(code, step, format!("{table}: {error}"))
            },
        }
    }
}

/// Write `rows` to the table of `write` under `columns`, and answer the count
/// of rows written.
///
/// The statements run in one transaction, so a write that fails at any row
/// leaves the database as it was. Names compare without ASCII case, as DuckDB
/// compares them, and a bare name stands in `main`.
///
/// [`IntoMode::Create`] refuses a name that a table or a view holds, and
/// [`IntoMode::Replace`] replaces the table. [`IntoMode::Append`] needs the
/// table, and refuses a written column or STRUCT field the table lacks, at any
/// depth through lists, since DuckDB drops such a field with no error.
/// Whether each value fits its column is DuckDB's insert cast, which refuses
/// the whole write. An append writes a number to a `DECIMAL` column by its
/// digits, since DuckDB's cast of a double to a `DECIMAL` can change them.
///
/// The call blocks until the transaction ends. `rows` is pulled once, so a
/// caller passes the rows it holds by reference or the owned rows of a run.
/// The call runs statements on `database`, so it must not come from the sink
/// of a [`Database::read`] on the same handle.
pub fn write_rows<V: Borrow<Value>>(
    database: &dyn Database,
    write: &TableWrite<'_>,
    columns: &[TableColumn],
    mut rows: impl Iterator<Item = V>,
) -> Result<u64, WriteError> {
    let table = write.table;
    let found = admit(database, write)?;
    let mut columns = Cow::Borrowed(columns);
    if let (IntoMode::Append, Some(held)) = (write.mode, &found) {
        let unknown = unknown_columns(&columns, held);
        if !unknown.is_empty() {
            return Err(WriteError::UnknownColumns {
                table: table.to_string(),
                columns: unknown,
            });
        }
        columns = Cow::Owned(appended(&columns, held));
    }

    // FIXME: A write holds every statement's text until the transaction
    // starts, where a transaction that pulls its statements would hold one
    // batch.
    let mut statements: Vec<String> = Vec::new();
    if write.mode != IntoMode::Append {
        let replace = write.mode == IntoMode::Replace;
        statements.push(sink::create_table(table, replace, &columns));
    }

    let mut written = 0;
    loop {
        let batch: Vec<V> = rows.by_ref().take(BATCH_ROWS).collect();
        if batch.is_empty() {
            break;
        }
        written += batch.len() as u64;
        statements.push(sink::insert(table, &columns, &batch));
    }

    commit(database, write, statements)?;
    Ok(written)
}

/// Write the rows of the query `select` to the table of `write`, as one
/// statement that DuckDB runs whole.
///
/// The table takes DuckDB's own types for the query's columns, and the
/// statement and the comment run in one transaction. [`IntoMode::Create`]
/// refuses a name that a table or a view holds, as [`write_rows`] does.
/// [`IntoMode::Replace`] replaces the table, which the query may read.
/// [`IntoMode::Append`] needs the table and adds each column of the query to
/// the table's column of its name. A name the table lacks fails in DuckDB, as
/// [`WriteError::Failed`].
///
/// Pass a statement only when its
/// [`IntoSelect::database`](stoat_kit::run::IntoSelect::database) is the text
/// of the path `database` was opened at, since the statement names tables of
/// that database alone. The call blocks until the transaction ends, and must
/// not come from the sink of a [`Database::read`] on the same handle.
pub fn write_select(
    database: &dyn Database,
    write: &TableWrite<'_>,
    select: &str,
) -> Result<(), WriteError> {
    admit(database, write)?;

    let table = write.table;
    let statement = match write.mode {
        IntoMode::Create => sink::create_as(table, false, select),
        IntoMode::Replace => sink::create_as(table, true, select),
        IntoMode::Append => sink::insert_select(table, select),
    };
    commit(database, write, vec![statement])
}

/// The table or view of the name that `write` writes to, once its mode
/// admits the write.
///
/// A create refuses a name that a table or a view holds, and an append
/// refuses a missing table.
fn admit(
    database: &dyn Database,
    write: &TableWrite<'_>,
) -> Result<Option<RelationInfo>, WriteError> {
    let table = write.table;
    let found = existing(database, table)?;
    match (write.mode, &found) {
        (IntoMode::Create, Some(_)) => Err(WriteError::Exists {
            table: table.to_string(),
        }),
        (IntoMode::Append, None) => Err(WriteError::NoTable {
            table: table.to_string(),
        }),
        _ => Ok(found),
    }
}

/// Run `statements`, then the comment of `write` when it has one, in one
/// transaction.
fn commit(
    database: &dyn Database,
    write: &TableWrite<'_>,
    mut statements: Vec<String>,
) -> Result<(), WriteError> {
    if let Some(comment) = write.comment {
        statements.push(sink::comment(write.table, comment));
    }

    let statements: Vec<&str> = statements.iter().map(String::as_str).collect();
    let run = match write.cancelled {
        Some(cancelled) => database.execute_unless(&statements, cancelled),
        None => database.execute(&statements),
    };
    run.map_err(|error| WriteError::Failed {
        table: write.table.to_string(),
        error,
    })
}

/// The table or view of `database` that `table` names.
fn existing(
    database: &dyn Database,
    table: &TableName,
) -> Result<Option<RelationInfo>, WriteError> {
    let relations = database.relations().map_err(|error| WriteError::Failed {
        table: table.to_string(),
        error,
    })?;
    Ok(relations.into_iter().find(|info| {
        info.schema.eq_ignore_ascii_case(table.schema_name())
            && info.name.eq_ignore_ascii_case(&table.name)
    }))
}

/// The paths of the written columns and STRUCT fields that the table `held`
/// lacks, in the order of `columns`.
fn unknown_columns(columns: &[TableColumn], held: &RelationInfo) -> Vec<String> {
    let mut unknown = Vec::new();
    for column in columns {
        let own = held
            .columns
            .iter()
            .find(|own| own.name.eq_ignore_ascii_case(&column.name));
        match own {
            Some(own) => strangers(
                &column.ty,
                &DuckType::parse(&own.type_text),
                &column.name,
                &mut unknown,
            ),
            None => unknown.push(column.name.to_string()),
        }
    }
    unknown
}

/// Push to `out` the path of each STRUCT field of `ty` that the table's type
/// `held` lacks, at any depth through lists, where `path` is the path of `ty`
/// itself.
fn strangers(ty: &ColumnType, held: &DuckType, path: &str, out: &mut Vec<String>) {
    match (ty, held) {
        (ColumnType::Struct(fields), DuckType::Struct(held_fields)) => {
            for (name, field) in fields {
                let path = format!("{path}.{name}");
                let held_field = held_fields
                    .iter()
                    .find(|(held_name, _)| held_name.eq_ignore_ascii_case(name));
                match held_field {
                    Some((_, held_field)) => strangers(field, held_field, &path, out),
                    None => out.push(path),
                }
            }
        },
        (ColumnType::List(element), DuckType::List(held) | DuckType::Array(held, _)) => {
            strangers(element, held, path, out);
        },
        _ => {},
    }
}

/// `columns`, each a column of the table `held`, with the types an append
/// writes their cells under.
fn appended(columns: &[TableColumn], held: &RelationInfo) -> Vec<TableColumn> {
    columns
        .iter()
        .map(|column| {
            let own = held
                .columns
                .iter()
                .find(|own| own.name.eq_ignore_ascii_case(&column.name));
            let ty = own.map_or_else(
                || column.ty.clone(),
                |own| appended_type(&column.ty, &DuckType::parse(&own.type_text)),
            );
            TableColumn {
                name: Arc::clone(&column.name),
                ty,
            }
        })
        .collect()
}

/// The type an append writes a cell of `ty` under, for a column of type `held`.
///
/// DuckDB can change the digits of a double, and of text with an exponent, as
/// it casts either to a `DECIMAL`. A cell that would go as one of the two is
/// written under the `DECIMAL` itself, so its numbers go by their digits. A
/// list and a record take the types of the parts they go into.
fn appended_type(ty: &ColumnType, held: &DuckType) -> ColumnType {
    match (ty, held) {
        (ColumnType::Double | ColumnType::Varchar, DuckType::Decimal { width, scale }) => {
            ColumnType::Decimal {
                width: *width,
                scale: *scale,
            }
        },
        (ColumnType::List(element), DuckType::List(held) | DuckType::Array(held, _)) => {
            ColumnType::List(Box::new(appended_type(element, held)))
        },
        (ColumnType::Struct(fields), DuckType::Struct(held_fields)) => {
            let fields = fields.iter().map(|(name, field)| {
                let held_field = held_fields
                    .iter()
                    .find(|(held_name, _)| held_name.eq_ignore_ascii_case(name));
                let field = held_field.map_or_else(
                    || field.clone(),
                    |(_, held_field)| appended_type(field, held_field),
                );
                (Arc::clone(name), field)
            });
            ColumnType::Struct(fields.collect())
        },
        _ => ty.clone(),
    }
}
