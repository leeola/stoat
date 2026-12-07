//! Writes the rows of a query that ends in `into` to a table of a database.
//!
//! kit derives the table's columns from the rows and spells the statements
//! that make and fill the table. The host runs them in one transaction, so a
//! write that fails at any row leaves the database as it was. Before the
//! transaction it refuses a write the target cannot take, with an error that
//! becomes the diagnostic the editor shows at the `into` step.

use crate::{types::DuckType, Database, DuckError, RelationInfo, BATCH_ROWS};
use std::borrow::Borrow;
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
            WriteError::Exists { table } => Diagnostic {
                code: Code::Source,
                span: step,
                message: format!(
                    "`{table}` exists \u{b7} add mode:replace to overwrite it, or mode:append to \
                     add to it"
                ),
                fix: Some("add mode:replace".to_owned()),
            },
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
/// the whole write.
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
    match (write.mode, existing(database, table)?) {
        (IntoMode::Create, Some(_)) => {
            return Err(WriteError::Exists {
                table: table.to_string(),
            });
        },
        (IntoMode::Append, None) => {
            return Err(WriteError::NoTable {
                table: table.to_string(),
            });
        },
        (IntoMode::Append, Some(held)) => {
            let unknown = unknown_columns(columns, &held);
            if !unknown.is_empty() {
                return Err(WriteError::UnknownColumns {
                    table: table.to_string(),
                    columns: unknown,
                });
            }
        },
        _ => {},
    }

    // FIXME: A write holds every statement's text until the transaction
    // starts, where a transaction that pulls its statements would hold one
    // batch.
    let mut statements: Vec<String> = Vec::new();
    if write.mode != IntoMode::Append {
        let replace = write.mode == IntoMode::Replace;
        statements.push(sink::create_table(table, replace, columns));
    }

    let mut written = 0;
    loop {
        let batch: Vec<V> = rows.by_ref().take(BATCH_ROWS).collect();
        if batch.is_empty() {
            break;
        }
        written += batch.len() as u64;
        statements.push(sink::insert(table, columns, &batch));
    }
    if let Some(comment) = write.comment {
        statements.push(sink::comment(table, comment));
    }

    let statements: Vec<&str> = statements.iter().map(String::as_str).collect();
    database
        .execute(&statements)
        .map_err(|error| WriteError::Failed {
            table: table.to_string(),
            error,
        })?;
    Ok(written)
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
