//! The catalog a table view of a DuckDB database file lists beside its grid.
//!
//! A database file holds any number of tables and views across its schemas,
//! and a view of one relation shows none of the rest. The catalog lists the
//! database, each schema, and each schema's tables and views as rows of a
//! panel at the view's left, as the TableDb board draws it, so the file reads
//! as the database it is. Under them it lists the workspace's data files that
//! no relation was imported from, which the database could still take in.

use crate::{
    app::Stoat,
    cell_text,
    host::{RelationInfo, duckdb::RelationKind},
    keymap::Keymap,
    keymap_state::{Flags, StoatKeymapState},
    paths,
    table::{
        self, SourceFormat, TableId, TableSource, TableState,
        relation::{self, RelationRef},
        write,
    },
};
use futures::FutureExt;
use ratatui::layout::Rect;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
};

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
    /// A table or a view in [`Catalog::created`], whose label ends in `new`.
    Created,
    /// The heading over the rows of [`Catalog::files`].
    Files,
    /// A file of [`Catalog::files`].
    File,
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
    /// The absolute path of the file a file's row stands for.
    pub file: Option<PathBuf>,
}

/// The rows of a database file's catalog panel and the row it selects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Catalog {
    /// The database file, whose name the view's tab reads.
    pub database: PathBuf,
    /// The database's row first, then each schema's row followed by its
    /// relations' rows, in the order [`rows_of`] gives, then the `files`
    /// heading and a row for each of [`Self::files`] when it holds any.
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
    /// The relations that writes landing from the catalog's view made, whose
    /// rows' labels end in `new` until the catalog goes with its view.
    ///
    /// Only this session's writes fill it, so a relation another program made
    /// between two reads of the database reads as any other.
    pub created: BTreeSet<RelationRef>,
    /// The workspace's data files that no relation of the database was
    /// imported from, as [`raw_files`] keeps them.
    ///
    /// A walk of the workspace on the blocking pool fills it after the catalog
    /// attaches and again after each refresh, so it is empty until the first
    /// walk lands.
    pub files: Vec<PathBuf>,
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
/// `relations`, of which this session's writes made `created`.
///
/// The database's row comes first, named by its file's name. Each schema's row
/// follows with its relations' rows under it, the schema `main` first and the
/// others by name. Inside a schema the tables come by name, then the views by
/// name, so a view never stands among the tables whatever order the database
/// created them in. A table's label counts its rows, and reads `table` alone
/// when the count is unknown. The row of a relation in `created` is
/// [`CatalogKind::Created`], and its label ends in ` · new`.
pub fn rows_of(
    database: &Path,
    relations: &[RelationInfo],
    created: &BTreeSet<RelationRef>,
) -> Vec<CatalogRow> {
    let mut sorted: Vec<&RelationInfo> = relations.iter().collect();
    sorted.sort_by_key(|&info| order_key(info));

    let mut rows = vec![CatalogRow {
        kind: CatalogKind::Database,
        name: paths::display_name(database),
        label: "db".to_string(),
        relation: None,
        file: None,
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
                file: None,
            });
        }
        rows.push(relation_row(info, created));
    }
    rows
}

/// The files of `walked`, files under the workspace root `root`, that a
/// catalog lists as raw beside a database holding `relations`, sorted.
///
/// A raw file is a csv, tsv, json, or ndjson file that is not compressed,
/// and that no relation's comment says an import read, in the words
/// [`write::import_comment`] gives that file's path from `root`.
pub fn raw_files(walked: &[PathBuf], root: &Path, relations: &[RelationInfo]) -> Vec<PathBuf> {
    let imported = |path: &Path| {
        let comment = write::import_comment(&paths::display_relative_with_home(path, root, None));
        relations
            .iter()
            .any(|info| info.comment.as_deref() == Some(comment.as_str()))
    };

    let mut files: Vec<PathBuf> = walked
        .iter()
        .filter(|path| raw(path) && !imported(path))
        .cloned()
        .collect();
    files.sort();
    files
}

/// Read the relations of the database file at `database` again, and rebuild
/// from them the rows of every catalog over that file among the active
/// workspace's tables, each keeping its selection, then walk the workspace's
/// data files again for those catalogs.
///
/// The read is one catalog query on the calling thread, as [`attach`]'s is. A
/// database that does not open or does not list its relations leaves every
/// catalog as it was.
pub(super) fn reread(stoat: &mut Stoat, database: &Path) {
    let Ok(relations) = relation::relations_of(stoat, database) else {
        return;
    };

    let ws = stoat.active_workspace_mut();
    let mut refreshed = false;
    for (_, table) in &mut ws.tables {
        if let Some(catalog) = &mut table.catalog
            && catalog.database == database
        {
            refresh(catalog, &relations, &ws.git_root);
            refreshed = true;
        }
    }
    if refreshed {
        start_listing(stoat, database, &relations);
    }
}

/// Give table view `id`, a view of a relation of the database file at
/// `database`, the catalog of that database, with the view's relation selected.
///
/// The catalog lists the relations on the calling thread, one catalog query,
/// as [`relation::open_database`] does. A database that does not open or does
/// not list its relations leaves the view with no catalog. The catalog's files
/// come from a walk of the workspace on the blocking pool, so they show once
/// the walk lands through [`land_listings`].
pub fn attach(stoat: &mut Stoat, id: TableId, database: &Path) {
    let Ok(relations) = relation::relations_of(stoat, database) else {
        return;
    };
    let hints = hints(&stoat.keymap);
    let Some(table) = stoat.active_workspace_mut().tables.get_mut(id) else {
        return;
    };

    let created = BTreeSet::new();
    let mut catalog = Catalog {
        database: database.to_path_buf(),
        rows: rows_of(database, &relations, &created),
        selected: 0,
        shown: false,
        hints,
        created,
        files: Vec::new(),
    };
    let viewed = match &table.source {
        TableSource::Database { relation, .. } => relation.as_ref(),
        _ => None,
    };
    catalog.select(viewed);
    table.catalog = Some(catalog);
    start_listing(stoat, database, &relations);
}

/// Take in each walk of the active workspace's data files that has ended,
/// and answer whether one did.
///
/// A walk's files replace the files and the file rows of every catalog over
/// its database, each catalog keeping its selection on the relation or the
/// file it was on.
pub(crate) fn land_listings(stoat: &mut Stoat) -> bool {
    let ws = stoat.active_workspace_mut();
    let mut landed = Vec::new();
    ws.catalog_listings
        .retain(|database, listing| match listing.now_or_never() {
            Some(files) => {
                landed.push((database.clone(), files));
                false
            },
            None => true,
        });

    for (database, files) in &landed {
        for (_, table) in &mut ws.tables {
            if let Some(catalog) = &mut table.catalog
                && catalog.database == *database
            {
                list(catalog, files.clone(), &ws.git_root);
            }
        }
    }
    !landed.is_empty()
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

/// Rebuild `catalog`'s rows from `relations` and its files, which read their
/// paths from the workspace root `root`, keeping the selection as
/// [`replace_rows`] does.
fn refresh(catalog: &mut Catalog, relations: &[RelationInfo], root: &Path) {
    let mut rows = rows_of(&catalog.database, relations, &catalog.created);
    push_files(&mut rows, &catalog.files, root);
    replace_rows(catalog, rows);
}

/// Put `files`, the raw files a walk kept, in place of `catalog`'s files and
/// their rows, which read their paths from the workspace root `root`, keeping
/// the selection as [`replace_rows`] does.
///
/// The rows ahead of the `files` heading stand, since a walk reads no
/// relation.
fn list(catalog: &mut Catalog, files: Vec<PathBuf>, root: &Path) {
    let heading = catalog
        .rows
        .iter()
        .position(|row| row.kind == CatalogKind::Files)
        .unwrap_or(catalog.rows.len());
    let mut rows = catalog.rows[..heading].to_vec();
    push_files(&mut rows, &files, root);
    catalog.files = files;
    replace_rows(catalog, rows);
}

/// Put `rows` in place of `catalog`'s rows, keeping the selection on the row
/// of the relation or the file it was on, or on the same index, cut to the
/// last row, when no row lists that relation or file.
fn replace_rows(catalog: &mut Catalog, rows: Vec<CatalogRow>) {
    let selected = catalog
        .rows
        .get(catalog.selected)
        .filter(|row| row.relation.is_some() || row.file.is_some())
        .map(|row| (row.relation.clone(), row.file.clone()));
    catalog.rows = rows;

    let cut = catalog.selected.min(catalog.rows.len().saturating_sub(1));
    catalog.selected = selected
        .and_then(|(relation, file)| {
            catalog
                .rows
                .iter()
                .position(|row| row.relation == relation && row.file == file)
        })
        .unwrap_or(cut);
}

/// Append to `rows` the `files` heading and a row for each of `files`, which
/// reads the file's path from the workspace root `root`, or nothing when
/// `files` is empty.
fn push_files(rows: &mut Vec<CatalogRow>, files: &[PathBuf], root: &Path) {
    if files.is_empty() {
        return;
    }
    rows.push(CatalogRow {
        kind: CatalogKind::Files,
        name: "files".to_string(),
        label: "raw".to_string(),
        relation: None,
        file: None,
    });
    rows.extend(files.iter().map(|file| {
        let extension = file.extension().unwrap_or_default().to_string_lossy();
        CatalogRow {
            kind: CatalogKind::File,
            name: paths::display_relative_with_home(file, root, None),
            label: format!("{extension} \u{b7} not imported"),
            relation: None,
            file: Some(file.clone()),
        }
    }));
}

/// Start the walk of the workspace's data files for the catalogs over
/// `database`, which holds `relations`, in place of any walk they wait on.
///
/// The walk runs on the blocking pool and keeps the files [`raw_files`]
/// keeps. Its end wakes the run loop, whose pump takes it in through
/// [`land_listings`].
fn start_listing(stoat: &mut Stoat, database: &Path, relations: &[RelationInfo]) {
    let fs = Arc::clone(&stoat.fs_host);
    let relations = relations.to_vec();
    let root = stoat.active_workspace().git_root.clone();
    let walk = stoat
        .executor
        .spawn_blocking(move || raw_files(&fs.walk_workspace_files(&root), &root, &relations));

    let listing = stoat
        .executor
        .spawn_with_redraw(Arc::clone(&stoat.redraw_notify), walk);
    stoat
        .active_workspace_mut()
        .catalog_listings
        .insert(database.to_path_buf(), listing);
}

/// Whether the file at `path` is a csv, tsv, json, or ndjson file that is not
/// compressed, the files a catalog lists as raw.
fn raw(path: &Path) -> bool {
    let compressed = path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("gz"));
    // Every format stands in the match, so a format added later decides here
    // whether a catalog lists its files.
    match table::source_format(path) {
        Some(SourceFormat::Csv | SourceFormat::Tsv | SourceFormat::Json | SourceFormat::Ndjson) => {
            !compressed
        },
        None => false,
    }
}

/// The catalog row of the table or view `info`, marked new when `created`
/// holds it.
fn relation_row(info: &RelationInfo, created: &BTreeSet<RelationRef>) -> CatalogRow {
    let (kind, mut label) = match info.kind {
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
    let relation = RelationRef {
        schema: info.schema.clone(),
        name: info.name.clone(),
    };

    let kind = match created.contains(&relation) {
        true => {
            label.push_str(" \u{b7} new");
            CatalogKind::Created
        },
        false => kind,
    };
    CatalogRow {
        kind,
        name: info.name.clone(),
        label,
        relation: Some(relation),
        file: None,
    }
}

#[cfg(test)]
mod tests {
    use super::{Catalog, CatalogKind, CatalogRow, list, raw_files, refresh, rows_of};
    use crate::{
        host::{RelationInfo, duckdb::RelationKind},
        table::relation::RelationRef,
    };
    use std::{
        collections::BTreeSet,
        path::{Path, PathBuf},
    };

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
            file: None,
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
            rows_of(Path::new("/w/stoat.duckdb"), &relations, &BTreeSet::new()),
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

    /// A refresh keeps the selection on its relation's row wherever the new
    /// rows put it. With the relation gone, the selection keeps its index, cut
    /// to the last row.
    #[test]
    fn refresh_keeps_the_selection_on_its_relation() {
        let (reps, sales, orders) = (
            info("main", "reps", RelationKind::Table, Some(6)),
            info("main", "sales", RelationKind::Table, Some(10)),
            info("main", "orders", RelationKind::Table, Some(4)),
        );
        let database = Path::new("/w/stoat.duckdb");
        let mut catalog = Catalog {
            database: database.to_path_buf(),
            rows: rows_of(database, &[reps.clone(), sales.clone()], &BTreeSet::new()),
            selected: 3,
            shown: false,
            hints: Vec::new(),
            created: BTreeSet::new(),
            files: Vec::new(),
        };
        refresh(
            &mut catalog,
            &[orders, reps.clone(), sales],
            Path::new("/w"),
        );
        let moved = catalog.selected;
        refresh(&mut catalog, &[reps], Path::new("/w"));

        assert_eq!([moved, catalog.selected], [4, 2]);
    }

    /// The raw files are the csv, tsv, json, and ndjson files by path, less a
    /// compressed file and a file whose import a relation's comment names.
    #[test]
    fn raw_files_keep_the_four_formats_and_drop_imported_ones() {
        let root = Path::new("/w");
        let walked = [
            "logs/a.ndjson",
            "data/sales.csv",
            "notes.md",
            "data/returns.csv",
            "x.csv.gz",
            "stats.tsv",
            "orders.json",
        ]
        .map(|path| root.join(path));
        let sales = RelationInfo {
            comment: Some("imported from data/sales.csv".to_string()),
            ..info("main", "sales", RelationKind::Table, Some(10))
        };

        assert_eq!(
            raw_files(&walked, root, &[sales]),
            [
                "data/returns.csv",
                "logs/a.ndjson",
                "orders.json",
                "stats.tsv"
            ]
            .map(|path| root.join(path)),
        );
    }

    /// A walk's files replace the rows under the `files` heading, each reading
    /// its path from the root. A selection on a file follows that file to its
    /// row, and a selection on the heading keeps its index.
    #[test]
    fn a_landed_listing_keeps_the_selection_on_its_file() {
        let root = Path::new("/w");
        let reps = info("main", "reps", RelationKind::Table, Some(6));
        let database = root.join("stoat.duckdb");
        let mut catalog = Catalog {
            rows: rows_of(&database, &[reps], &BTreeSet::new()),
            database,
            selected: 0,
            shown: false,
            hints: Vec::new(),
            created: BTreeSet::new(),
            files: Vec::new(),
        };
        let files =
            |names: &[&str]| -> Vec<PathBuf> { names.iter().map(|name| root.join(name)).collect() };
        list(&mut catalog, files(&["data/c.csv"]), root);
        catalog.selected = 4;
        list(&mut catalog, files(&["a.csv", "data/c.csv"]), root);
        let followed = catalog.selected;
        catalog.selected = 3;
        list(&mut catalog, files(&["a.csv", "b.csv", "data/c.csv"]), root);
        let file_row = |name: &str| CatalogRow {
            file: Some(root.join(name)),
            ..row(CatalogKind::File, name, "csv \u{b7} not imported", None)
        };

        assert_eq!(
            ([followed, catalog.selected], catalog.rows, catalog.files),
            (
                [5, 3],
                vec![
                    row(CatalogKind::Database, "stoat.duckdb", "db", None),
                    row(CatalogKind::Schema, "main", "schema", None),
                    row(CatalogKind::Table, "reps", "table \u{b7} 6", Some("main")),
                    row(CatalogKind::Files, "files", "raw", None),
                    file_row("a.csv"),
                    file_row("b.csv"),
                    file_row("data/c.csv"),
                ],
                files(&["a.csv", "b.csv", "data/c.csv"]),
            ),
        );
    }

    /// A refresh rebuilds the relations' rows under the files it already
    /// holds, so a selection on a file stays on that file while the walk
    /// after the refresh runs.
    #[test]
    fn refresh_keeps_the_files_and_a_selection_on_one() {
        let root = Path::new("/w");
        let relations = [
            info("main", "reps", RelationKind::Table, Some(6)),
            info("main", "sales", RelationKind::Table, Some(10)),
        ];
        let database = root.join("stoat.duckdb");
        let mut catalog = Catalog {
            rows: rows_of(&database, &relations[..1], &BTreeSet::new()),
            database,
            selected: 0,
            shown: false,
            hints: Vec::new(),
            created: BTreeSet::new(),
            files: Vec::new(),
        };
        list(&mut catalog, vec![root.join("a.csv")], root);
        catalog.selected = 4;
        refresh(&mut catalog, &relations, root);

        assert_eq!(
            (catalog.selected, catalog.rows),
            (
                5,
                vec![
                    row(CatalogKind::Database, "stoat.duckdb", "db", None),
                    row(CatalogKind::Schema, "main", "schema", None),
                    row(CatalogKind::Table, "reps", "table \u{b7} 6", Some("main")),
                    row(CatalogKind::Table, "sales", "table \u{b7} 10", Some("main")),
                    row(CatalogKind::Files, "files", "raw", None),
                    CatalogRow {
                        file: Some(root.join("a.csv")),
                        ..row(CatalogKind::File, "a.csv", "csv \u{b7} not imported", None)
                    },
                ],
            ),
        );
    }
}
