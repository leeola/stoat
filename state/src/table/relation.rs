//! A DuckDB database file opened as a table view of one of its relations.
//!
//! A database holds no text to edit, so its file never becomes a buffer. The
//! open lists the database's relations and shows the first as a table, whose
//! query then reads the relation through the database.

use crate::{
    app::Stoat,
    buffer_lifecycle,
    host::{DuckError, RelationInfo, duckdb::types::DuckType},
    pane::{PaneId, View},
    paths,
    table::{self, TABLE_CLOSED, TableId, TableSource, TableState},
};
use serde::{Deserialize, Serialize};
use std::{path::Path, time::Duration};

/// A table or view of a DuckDB database, by its schema and its name, which a
/// table view over the database reads.
///
/// It names the relation without holding the database open, so a view over it
/// outlives the open that listed it, and a run that finds the relation gone
/// says so by this name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct RelationRef {
    pub schema: String,
    pub name: String,
}

impl RelationRef {
    /// The relation's schema-qualified name, such as `main.sales`.
    pub fn qualified(&self) -> String {
        format!("{}.{}", self.schema, self.name)
    }
}

/// Whether the file at `path` is a DuckDB database, which opens as a table
/// view rather than a buffer.
///
/// The extension is `duckdb` in any ASCII case. A compressed database, such as
/// `x.duckdb.gz`, is not one.
pub fn is_database(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("duckdb"))
}

/// Show the first relation of the database at `path` as a table view in pane
/// `target`, and answer the table's id.
///
/// The open lists the relations on the calling thread, one catalog query,
/// because the view's name needs the relation before its first paint. A
/// database with no relation still opens, as a view whose runs say it holds
/// none. A missing or unreadable database sets the status and leaves the pane
/// as it was.
pub fn open_database(stoat: &mut Stoat, target: PaneId, path: &Path) -> Option<TableId> {
    if !stoat.active_workspace().panes.contains(target) {
        return None;
    }
    let relations = match relations_of(stoat, path) {
        Ok(relations) => relations,
        Err(error) => {
            let name = paths::display_name(path);
            stoat.set_status(format!("cannot open {name}: {}", open_failure(&error)));
            return None;
        },
    };

    let first = relations.first().map(|info| RelationRef {
        schema: info.schema.clone(),
        name: info.name.clone(),
    });
    Some(show_relation(stoat, target, path, first))
}

/// Show `relation` of the database at `database` as a table view in pane
/// `target`, or the database alone for `None`, and answer the table's id.
///
/// The view is named by the relation's qualified name, or by the file's name
/// with no relation. It releases what the pane showed as
/// [`buffer_lifecycle::replace_pane_view`] describes, and covers no view, so
/// closing it leaves a scratch editor.
///
/// Panics when `target` is not a pane of the active workspace.
pub fn show_relation(
    stoat: &mut Stoat,
    target: PaneId,
    database: &Path,
    relation: Option<RelationRef>,
) -> TableId {
    let name = relation
        .as_ref()
        .map_or_else(|| paths::display_name(database), RelationRef::qualified);
    let source = TableSource::Database {
        path: database.to_path_buf(),
        relation,
    };
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let id = table::insert_table(ws, executor.clone(), source, name, None);
    buffer_lifecycle::replace_pane_view(ws, &executor, target, View::Table(id));
    id
}

/// Show `relation` of the database at `path` in pane `target` as a restored
/// session's [`View::Database`] asks, and answer the shown table's id.
///
/// When the database cannot show the relation, the pane shows the label
/// [`TABLE_CLOSED`] and the answer is `None`. The database cannot show it when
/// its file is missing, it does not open, or it lists no relation of that
/// schema and name. A database saved with no relation shows whenever it opens.
/// It sets no status, since the label says what became of the view.
///
/// Panics when `target` is not a pane of the active workspace.
pub(super) fn restore(
    stoat: &mut Stoat,
    target: PaneId,
    path: &Path,
    relation: Option<RelationRef>,
) -> Option<TableId> {
    let holds = relations_of(stoat, path).is_ok_and(|relations| {
        relation.as_ref().is_none_or(|relation| {
            relations
                .iter()
                .any(|info| info.schema == relation.schema && info.name == relation.name)
        })
    });

    if holds {
        return Some(show_relation(stoat, target, path, relation));
    }
    stoat.active_workspace_mut().panes.pane_mut(target).view = View::Label(TABLE_CLOSED.into());
    None
}

/// How long `table`'s last run took, as a relation's chip strip reads it after
/// its count, such as `· 3 ms`.
///
/// Under a second the time reads whole milliseconds, and from a second up it
/// reads seconds with their tenth, cut rather than rounded. A file's table
/// shows no time, so it answers [`None`], as it does before a run ends.
pub fn run_time_text(table: &TableState) -> Option<String> {
    match table.source {
        TableSource::File { .. } => None,
        TableSource::Database { .. } => table.took.map(time_text),
    }
}

/// What a table's status row says of the relation its last run read, such as
/// `7 cols · 60 rows · imported from sales.csv`.
///
/// The facts count the relation's columns and a table's rows, then give its
/// comment when it has one. A view's rows take no part, since counting them
/// would run its query. With no relation the facts read `no tables`.
///
/// A relation with nested columns, whose values an open row lists as detail
/// rows, counts them after its columns, such as `6 cols · 3 nested`.
pub(super) fn facts(relation: Option<&RelationInfo>) -> String {
    let Some(relation) = relation else {
        return "no tables".to_string();
    };

    let mut parts = vec![table::counted(relation.columns.len(), "col")];
    let nested = relation
        .columns
        .iter()
        .filter(|column| DuckType::parse(&column.type_text).nested())
        .count();
    if nested != 0 {
        parts.push(format!("{nested} nested"));
    }
    if let Some(rows) = relation.rows {
        let rows = usize::try_from(rows).unwrap_or(usize::MAX);
        parts.push(table::counted(rows, "row"));
    }
    parts.extend(relation.comment.clone());
    parts.join(" \u{b7} ")
}

/// The text [`run_time_text`] gives a run that took `took`.
fn time_text(took: Duration) -> String {
    match took.as_millis() {
        millis @ 0..1000 => format!("\u{b7} {millis} ms"),
        _ => format!("\u{b7} {}.{} s", took.as_secs(), took.subsec_millis() / 100),
    }
}

/// The relations of the database at `path`, listed on the calling thread by
/// one catalog query, or why the database does not open.
pub(super) fn relations_of(stoat: &Stoat, path: &Path) -> Result<Vec<RelationInfo>, DuckError> {
    match stoat.fs_host.exists(path) {
        true => stoat
            .duck_host
            .open(path, false)
            .and_then(|database| database.relations()),
        false => Err(DuckError::Missing {
            path: path.to_path_buf(),
        }),
    }
}

/// The words after `cannot open` and the file's name in the status of a
/// database that does not open.
fn open_failure(error: &DuckError) -> String {
    match error {
        DuckError::Missing { .. } => "no database file".to_string(),
        DuckError::Open { reason, .. } | DuckError::Sql { reason } => reason.clone(),
        DuckError::Interrupted => "interrupted".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{facts, time_text};
    use crate::{
        host::{
            RelationInfo,
            duckdb::{ColumnInfo, RelationKind},
        },
        test_fixture::table::ORDERS_TYPES,
    };
    use std::time::Duration;

    /// The orders table counts its STRUCT, its list of STRUCTs, and its JSON
    /// column as nested, and leaves its list of strings out.
    #[test]
    fn facts_count_the_nested_columns() {
        let orders = RelationInfo {
            schema: "main".to_string(),
            name: "orders".to_string(),
            kind: RelationKind::Table,
            rows: Some(3),
            columns: ORDERS_TYPES
                .map(|(name, type_text)| ColumnInfo {
                    name: name.to_string(),
                    type_text: type_text.to_string(),
                })
                .to_vec(),
            comment: None,
        };

        assert_eq!(facts(Some(&orders)), "6 cols \u{b7} 3 nested \u{b7} 3 rows");
    }

    #[test]
    fn a_run_time_reads_milliseconds_then_tenths_of_a_second() {
        let texts = [0, 3, 999, 1000, 1250, 61_000].map(|ms| time_text(Duration::from_millis(ms)));

        assert_eq!(
            texts,
            [
                "\u{b7} 0 ms",
                "\u{b7} 3 ms",
                "\u{b7} 999 ms",
                "\u{b7} 1.0 s",
                "\u{b7} 1.2 s",
                "\u{b7} 61.0 s",
            ],
        );
    }
}
