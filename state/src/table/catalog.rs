//! The catalog a table view of a DuckDB database file lists beside its grid.
//!
//! A database file holds any number of tables and views across its schemas,
//! and a view of one relation shows none of the rest. The catalog lists the
//! database, each schema, and each schema's tables and views as rows of a
//! panel at the view's left, as the TableDb board draws it, so the file reads
//! as the database it is.

use crate::{
    app::Stoat,
    cell_text,
    host::{RelationInfo, duckdb::RelationKind},
    keymap::Keymap,
    keymap_state::{Flags, StoatKeymapState},
    paths,
    table::{
        TableId, TableSource, TableState,
        relation::{self, RelationRef},
    },
};
use ratatui::layout::Rect;
use std::path::{Path, PathBuf};

/// The catalog panel's width at the boards' pixels.
pub const PANEL_PX: u16 = 230;

/// The catalog panel's width in cells, [`PANEL_PX`] at the boards' 9 px cell.
pub const PANEL_CELLS: u16 = 26;

/// The narrowest pane, in cells, that shows the catalog panel.
///
/// A narrower pane draws the table view alone, so a narrow split keeps a
/// usable grid.
pub const PANE_CELLS_MIN: u16 = 80;

/// The schema DuckDB creates every database with, which the catalog lists
/// first.
const MAIN_SCHEMA: &str = "main";

/// What a catalog row stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogKind {
    Database,
    Schema,
    Table,
    View,
}

/// One row of a catalog panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogRow {
    pub kind: CatalogKind,
    pub name: String,
    /// The words after the name, which say what the row is, and for a table
    /// how many rows it holds.
    pub label: String,
    /// The relation a table's or a view's row stands for.
    pub relation: Option<RelationRef>,
}

/// The rows of a database file's catalog panel and the row it selects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Catalog {
    /// The database file, whose name the view's tab reads.
    pub database: PathBuf,
    /// The database's row first, then each schema's row followed by its
    /// relations' rows, in the order [`rows_of`] gives.
    pub rows: Vec<CatalogRow>,
    /// The index in [`Self::rows`] of the selected row.
    pub selected: usize,
    /// Whether the view's pane draws the panel, which a pane narrower than
    /// [`PANE_CELLS_MIN`] does not.
    ///
    /// The paint writes it each frame, and the keys read it, so `Tab` reaches
    /// the panel only while it shows.
    pub shown: bool,
    /// The key and the label of each labeled binding of the panel's key
    /// block, in keymap order, which the panel's foot lists.
    ///
    /// Read once when the catalog attaches, so a keymap reloaded later shows
    /// in the foot of the next database opened.
    pub hints: Vec<(String, String)>,
}

impl Catalog {
    /// Select the row of `relation`, or the database's row when no row lists
    /// it.
    pub fn select(&mut self, relation: Option<&RelationRef>) {
        self.selected = relation
            .and_then(|relation| {
                self.rows
                    .iter()
                    .position(|row| row.relation.as_ref() == Some(relation))
            })
            .unwrap_or(0);
    }

    /// Select the row under the selected one, or the row over it when `down`
    /// is unset, stopping on the first and the last row.
    pub fn step(&mut self, down: bool) {
        self.selected = match down {
            true => (self.selected + 1).min(self.rows.len().saturating_sub(1)),
            false => self.selected.saturating_sub(1),
        };
    }
}

/// The catalog rows of the database file at `database`, which holds
/// `relations`.
///
/// The database's row comes first, named by its file's name. Each schema's row
/// follows with its relations' rows under it, the schema `main` first and the
/// others by name. Inside a schema the tables come by name, then the views by
/// name, so a view never stands among the tables whatever order the database
/// created them in. A table's label counts its rows, and reads `table` alone
/// when the count is unknown.
pub fn rows_of(database: &Path, relations: &[RelationInfo]) -> Vec<CatalogRow> {
    let mut sorted: Vec<&RelationInfo> = relations.iter().collect();
    sorted.sort_by_key(|&info| order_key(info));

    let mut rows = vec![CatalogRow {
        kind: CatalogKind::Database,
        name: paths::display_name(database),
        label: "db".to_string(),
        relation: None,
    }];
    let mut schema = None;
    for info in sorted {
        if schema != Some(info.schema.as_str()) {
            schema = Some(info.schema.as_str());
            rows.push(CatalogRow {
                kind: CatalogKind::Schema,
                name: info.schema.clone(),
                label: "schema".to_string(),
                relation: None,
            });
        }
        rows.push(relation_row(info));
    }
    rows
}

/// Give table view `id`, a view of a relation of the database file at
/// `database`, the catalog of that database, with the view's relation selected.
///
/// The catalog lists the relations on the calling thread, one catalog query,
/// as [`relation::open_database`] does. A database that does not open or does
/// not list its relations leaves the view with no catalog.
pub fn attach(stoat: &mut Stoat, id: TableId, database: &Path) {
    let Ok(relations) = relation::relations_of(stoat, database) else {
        return;
    };
    let hints = hints(&stoat.keymap);
    let Some(table) = stoat.active_workspace_mut().tables.get_mut(id) else {
        return;
    };

    let mut catalog = Catalog {
        database: database.to_path_buf(),
        rows: rows_of(database, &relations),
        selected: 0,
        shown: false,
        hints,
    };
    let viewed = match &table.source {
        TableSource::Database { relation, .. } => relation.as_ref(),
        _ => None,
    };
    catalog.select(viewed);
    table.catalog = Some(catalog);
}

/// The cells of table `table`'s catalog panel and of the table view beside it,
/// in its pane's `area`.
///
/// The panel takes the pane's first [`PANEL_CELLS`] columns, one column of the
/// window ground parts it from the table view, and the table view takes the
/// rest. `None` for a view with no catalog, and for a pane narrower than
/// [`PANE_CELLS_MIN`], where the table view takes the whole pane.
pub fn split(area: Rect, table: &TableState) -> Option<(Rect, Rect)> {
    if table.catalog.is_none() || area.width < PANE_CELLS_MIN {
        return None;
    }
    let panel = Rect {
        width: PANEL_CELLS,
        ..area
    };
    let skip = PANEL_CELLS + 1;
    let view = Rect {
        x: area.x + skip,
        width: area.width - skip,
        ..area
    };
    Some((panel, view))
}

/// The key and the label of each labeled binding of the catalog panel's key
/// block in `keymap`, in keymap order.
fn hints(keymap: &Keymap) -> Vec<(String, String)> {
    let flags = Flags {
        table_focus: Some("catalog"),
        ..Flags::default()
    };
    let state = StoatKeymapState::with_flags("normal", flags).with_view(Some("table"));
    keymap
        .scoped_bindings(&state, "table_focus", "catalog")
        .into_iter()
        .filter_map(|(key, _, label)| Some((key, label?.to_owned())))
        .collect()
}

/// The key [`rows_of`] sorts relations by, which puts the schema `main` first
/// and the rest by name, then a schema's tables before its views, each by name.
fn order_key(info: &RelationInfo) -> (bool, &str, bool, &str) {
    (
        info.schema != MAIN_SCHEMA,
        &info.schema,
        info.kind == RelationKind::View,
        &info.name,
    )
}

/// The catalog row of the table or view `info`.
fn relation_row(info: &RelationInfo) -> CatalogRow {
    let (kind, label) = match info.kind {
        RelationKind::Table => {
            let count = info.rows.and_then(|rows| usize::try_from(rows).ok());
            let label = count.map_or_else(
                || "table".to_string(),
                |count| format!("table \u{b7} {}", cell_text::grouped(count)),
            );
            (CatalogKind::Table, label)
        },
        RelationKind::View => (CatalogKind::View, "view".to_string()),
    };
    CatalogRow {
        kind,
        name: info.name.clone(),
        label,
        relation: Some(RelationRef {
            schema: info.schema.clone(),
            name: info.name.clone(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::{CatalogKind, CatalogRow, rows_of};
    use crate::{
        host::{RelationInfo, duckdb::RelationKind},
        table::relation::RelationRef,
    };
    use std::path::Path;

    /// A relation `schema.name` of `kind` holding `rows` rows, with no columns
    /// and no comment.
    fn info(schema: &str, name: &str, kind: RelationKind, rows: Option<u64>) -> RelationInfo {
        RelationInfo {
            schema: schema.to_string(),
            name: name.to_string(),
            kind,
            rows,
            columns: Vec::new(),
            comment: None,
        }
    }

    /// A catalog row of `kind` reading `name` then `label`, standing for the
    /// relation `schema.name` when `schema` is given.
    fn row(kind: CatalogKind, name: &str, label: &str, schema: Option<&str>) -> CatalogRow {
        CatalogRow {
            kind,
            name: name.to_string(),
            label: label.to_string(),
            relation: schema.map(|schema| RelationRef {
                schema: schema.to_string(),
                name: name.to_string(),
            }),
        }
    }

    /// The rows list `main` first, ahead of a schema named before it, and the
    /// other schemas by name. Inside `main` its tables come by name before its
    /// view, whatever order the database lists them in, and a table whose
    /// count is unknown reads `table` alone.
    #[test]
    fn rows_list_main_first_then_tables_before_views() {
        let relations = [
            info("staging", "returns_raw", RelationKind::Table, Some(2)),
            info("main", "rev_by_rep", RelationKind::View, None),
            info("crm", "leads", RelationKind::Table, None),
            info("main", "sales", RelationKind::Table, Some(10)),
            info("main", "reps", RelationKind::Table, Some(6)),
        ];

        assert_eq!(
            rows_of(Path::new("/w/stoat.duckdb"), &relations),
            [
                row(CatalogKind::Database, "stoat.duckdb", "db", None),
                row(CatalogKind::Schema, "main", "schema", None),
                row(CatalogKind::Table, "reps", "table \u{b7} 6", Some("main")),
                row(CatalogKind::Table, "sales", "table \u{b7} 10", Some("main")),
                row(CatalogKind::View, "rev_by_rep", "view", Some("main")),
                row(CatalogKind::Schema, "crm", "schema", None),
                row(CatalogKind::Table, "leads", "table", Some("crm")),
                row(CatalogKind::Schema, "staging", "schema", None),
                row(
                    CatalogKind::Table,
                    "returns_raw",
                    "table \u{b7} 2",
                    Some("staging")
                ),
            ],
        );
    }
}
