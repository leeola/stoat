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
    host::{
        DuckHost, RelationInfo,
        duckdb::{ReadEvent, RelationKind},
    },
    keymap::Keymap,
    keymap_state::{self, Flags, StoatKeymapState},
    pane::View,
    paths,
    table::{
        self, SourceFormat, TableFocus, TableId, TableSource, TableState,
        relation::{self, RelationRef},
        write,
    },
    workspace::Workspace,
};
use futures::FutureExt;
use ratatui::layout::{Position, Rect};
use std::{
    collections::BTreeSet,
    fmt, iter,
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::Arc,
};
use stoat_kit::{shape, sql, value::Value};
use stoat_scheduler::Task;

/// The catalog panel's width at the boards' pixels.
pub const PANEL_PX: u16 = 230;

/// The catalog panel's width in cells, [`PANEL_PX`] at the boards' 9 px cell.
pub const PANEL_CELLS: u16 = 26;

/// The narrowest pane, in cells, that shows the catalog panel.
///
/// A narrower pane draws the table view alone, so a narrow split keeps a
/// usable grid.
pub const PANE_CELLS_MIN: u16 = 80;

/// The `modal` predicate value of the drop confirm, which its key block
/// matches.
pub const DROP_MODAL: &str = "table_drop";

/// The schema DuckDB creates every database with, which the catalog lists
/// first.
const MAIN_SCHEMA: &str = "main";

/// The status of a drop from a catalog row that stands for no relation.
const NOT_A_RELATION_ROW: &str = "drop takes a table or a view";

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
    /// How many rows a table's row counts in its label.
    ///
    /// `None` for a view, whose rows only a run of its query counts, for a
    /// table whose count is unknown, and for a row that stands for no table.
    pub rows: Option<u64>,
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
    /// Where the last paint drew the panel's rows, for [`Self::row_at`] to
    /// find the row a press lands on.
    ///
    /// The paint writes it each frame, `None` while the panel does not show.
    pub panel_at: Option<PanelPlace>,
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
    /// The join sides that `J` in the view's grid holds, the first pick, then
    /// the second once a pick on another relation wrote the join.
    ///
    /// It goes with the catalog when the panel shows another relation, so a
    /// pick on one relation meets a pick on the next.
    pub join: Option<(JoinSide, Option<JoinSide>)>,
    /// The join box's report of how many rows of the join's first relation
    /// match a row of its second, or why the count failed.
    ///
    /// `None` while the catalog holds fewer than two sides, and while the
    /// count that [`count_join`] starts runs.
    pub join_report: Option<String>,
    /// The count that [`Self::join_report`] waits on.
    pub counting: JoinCount,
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

    /// Hold `join` in place of the catalog's join, and drop the report and
    /// any count of the join it replaces.
    pub fn set_join(&mut self, join: Option<(JoinSide, Option<JoinSide>)>) {
        self.join = join;
        self.join_report = None;
        self.counting = JoinCount::default();
    }

    /// The index in [`Self::rows`] of the row that a press lands on, where
    /// the last paint drew the panel.
    ///
    /// `Some(None)` for a press on the panel off every row it drew, and `None`
    /// for a press off the panel or before a paint drew it. `cell` is the
    /// press's screen cell, which a panel in cells reads. `px` is the press's
    /// physical px from the top-left corner of the pane's area, which a panel
    /// at the boards' pixels reads, and `None` where the pane has no pixels.
    pub fn row_at(&self, cell: (u16, u16), px: Option<(u32, u32)>) -> Option<Option<usize>> {
        let row = match self.panel_at? {
            PanelPlace::Px {
                right,
                bottom,
                first,
                pitch,
            } => {
                let (_, y) = px.filter(|&(x, y)| x < right && y < bottom)?;
                y.checked_sub(first)
                    .and_then(|down| down.checked_div(pitch))
                    .filter(|row| first + (row + 1) * pitch <= bottom)
                    .and_then(|row| usize::try_from(row).ok())
            },
            PanelPlace::Cells(rect) => {
                let (x, y) = cell;
                if !rect.contains(Position::new(x, y)) {
                    return None;
                }
                Some(usize::from(y - rect.y))
            },
        };
        Some(row.filter(|&row| row < self.rows.len()))
    }
}

/// Where a paint drew a catalog panel's rows, in the units a press on the
/// panel reports, so the press finds the row it lands on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelPlace {
    /// A panel on an island of its own at the boards' pixels, in physical px
    /// from the top-left corner of the pane's area, which is the panel's
    /// first cell.
    ///
    /// The island takes the px left of `right` and above `bottom`. Its rows
    /// stand from `first` down, each `pitch` tall, and a row that would pass
    /// `bottom` does not draw.
    Px {
        right: u32,
        bottom: u32,
        first: u32,
        pitch: u32,
    },
    /// A panel in these screen cells, its rows one a line from the top.
    Cells(Rect),
}

/// One side of a join that `J` in a catalog view's grid picks, a relation of
/// the catalog's database and one of its columns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinSide {
    pub relation: RelationRef,
    /// The fields the column reads, outermost first, one for a column of the
    /// relation itself.
    ///
    /// The names stay raw, since the join's Kit text and its count's SQL each
    /// quote them their own way.
    pub column: Vec<Arc<str>>,
}

/// The count of a join's matching rows that a catalog's join box waits on,
/// from [`count_join`] until [`land_tasks`] takes in its numbers.
///
/// A catalog is a plain value that clones and compares, and a task does
/// neither. So a clone of a count waits on nothing, and any two counts compare
/// equal, which leaves a catalog's equality to the report a count lands in.
/// Dropping a count drops its task, so it lands on no catalog that let it go.
#[derive(Default)]
pub struct JoinCount(Option<Task<Result<(usize, usize), String>>>);

impl Clone for JoinCount {
    fn clone(&self) -> Self {
        Self(None)
    }
}

impl PartialEq for JoinCount {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for JoinCount {}

impl fmt::Debug for JoinCount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("JoinCount").field(&self.0.is_some()).finish()
    }
}

/// A drop of a table or a view that waits on the reader's word, open over the
/// panes as a modal.
///
/// A drop takes the relation's rows with it and no undo brings them back, so
/// the catalog's `d` first shows the relation's name, how many rows it holds,
/// and the database it leaves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableDrop {
    /// The table view whose catalog panel opened the confirm.
    pub table: TableId,
    /// The database file that holds the relation.
    pub database: PathBuf,
    pub relation: RelationRef,
    /// Whether the relation is a view, which drops by `DROP VIEW`.
    pub view: bool,
    /// The table's count of rows from its catalog row, `None` for a view and
    /// for a table whose count is unknown.
    pub rows: Option<u64>,
    /// The labeled keys of the confirm's key block, as its last row lists them.
    pub hints: Vec<(String, String)>,
}

impl TableDrop {
    /// The confirm's first row, such as `drop table main.sales?`.
    pub fn heading(&self) -> String {
        let kind = match self.view {
            true => "view",
            false => "table",
        };
        format!("drop {kind} {}?", self.relation.qualified())
    }

    /// The confirm's second row, the table's count of rows and the database
    /// file's name, such as `10 rows · stoat.duckdb`.
    ///
    /// A view and a table whose count is unknown read the file's name alone.
    pub fn body(&self) -> String {
        let name = paths::display_name(&self.database);
        match self.rows {
            Some(rows) => {
                let rows = table::counted(usize::try_from(rows).unwrap_or(usize::MAX), "row");
                format!("{rows} \u{b7} {name}")
            },
            None => name,
        }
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
        rows: None,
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
                rows: None,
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
/// A raw file is a csv, tsv, json, jsonc, json5, ndjson, ron, or yaml file
/// that is not compressed, and that no relation's comment says an import
/// read, in the words [`write::import_comment`] gives that file's path from
/// `root`.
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

/// Run [`reread`] over the database of every catalog among the active
/// workspace's tables, after a write that can have made a data file.
pub(super) fn reread_each(stoat: &mut Stoat) {
    let databases: BTreeSet<PathBuf> = stoat
        .active_workspace()
        .tables
        .values()
        .filter_map(|table| table.catalog.as_ref())
        .map(|catalog| catalog.database.clone())
        .collect();

    for database in &databases {
        reread(stoat, database);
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
        panel_at: None,
        hints,
        created,
        files: Vec::new(),
        join: None,
        join_report: None,
        counting: JoinCount::default(),
    };
    let viewed = match &table.source {
        TableSource::Database { relation, .. } => relation.as_ref(),
        _ => None,
    };
    catalog.select(viewed);
    table.catalog = Some(catalog);
    start_listing(stoat, database, &relations);
}

/// Take in each walk of the active workspace's data files and each count of a
/// join's rows that has ended, and answer whether one did.
pub(crate) fn land_tasks(stoat: &mut Stoat) -> bool {
    let ws = stoat.active_workspace_mut();
    let listed = land_listings(ws);
    let counted = land_counts(ws);
    listed || counted
}

/// Take in each walk of `ws`'s data files that has ended, and answer whether
/// one did.
///
/// A walk's files replace the files and the file rows of every catalog over
/// its database, each catalog keeping its selection on the relation or the
/// file it was on.
fn land_listings(ws: &mut Workspace) -> bool {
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

/// Take in each count of a join's rows in `ws`'s catalogs that has ended, as
/// its catalog's report, and answer whether one did.
///
/// A count's numbers read as [`match_report`] gives them, and a count that
/// failed reads `count failed:` and why.
fn land_counts(ws: &mut Workspace) -> bool {
    let mut counted = false;
    for (_, table) in &mut ws.tables {
        let Some(catalog) = &mut table.catalog else {
            continue;
        };
        let Some(count) = catalog
            .counting
            .0
            .as_mut()
            .and_then(FutureExt::now_or_never)
        else {
            continue;
        };

        catalog.counting = JoinCount::default();
        catalog.join_report = Some(match count {
            Ok((total, matched)) => match_report(total, matched),
            Err(error) => format!("count failed: {error}"),
        });
        counted = true;
    }
    counted
}

/// The report of a count that found `matched` of the first relation's `total`
/// rows matching a row of the second, its numbers grouped by thousands.
///
/// It opens with `inner`, the kind of join that [`join_text`] writes, which
/// keeps only the rows that match.
fn match_report(total: usize, matched: usize) -> String {
    format!(
        "inner \u{b7} {} of {} rows match \u{b7} {} unmatched",
        cell_text::grouped(matched),
        cell_text::grouped(total),
        cell_text::grouped(total.saturating_sub(matched)),
    )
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

/// Open the drop confirm over the relation of the focused table view's
/// selected catalog row, or set a status that says why none opens.
///
/// Only the row of a table or a view opens it. An open modal keeps it closed,
/// since stoat shows one modal at a time.
///
/// See also:
/// - [`accept_drop`] for what the confirm's Enter does.
pub fn open_drop(stoat: &mut Stoat) {
    if keymap_state::active_modal(stoat).is_some() {
        return;
    }
    let ws = stoat.active_workspace();
    let Some(table) = ws.focused_table_id() else {
        return;
    };
    let Some(catalog) = &ws.tables[table].catalog else {
        return;
    };
    let Some(row) = catalog.rows.get(catalog.selected) else {
        return;
    };

    let Some(relation) = row.relation.clone() else {
        stoat.set_status(NOT_A_RELATION_ROW);
        return;
    };
    let confirm = TableDrop {
        table,
        database: catalog.database.clone(),
        relation,
        view: row.kind == CatalogKind::View,
        rows: row.rows,
        hints: drop_hints(&stoat.keymap),
    };
    stoat.table_drop = Some(confirm);
}

/// Close the drop confirm with nothing dropped.
pub fn cancel_drop(stoat: &mut Stoat) {
    stoat.table_drop = None;
}

/// Drop the open drop confirm's relation from its database, and close the
/// confirm.
///
/// The drop runs on the calling thread, one statement, as the catalog's reads
/// do. A drop the database refuses sets the status to its error and changes
/// nothing else. It goes with no `CASCADE`, so the database refuses a table
/// that another table's foreign key points at.
///
/// A drop that lands reads every catalog over the database again, runs again
/// every table view that reads the database, and says what it dropped in the
/// status. When the confirm's view showed the dropped relation, the view moves
/// to the database's first remaining relation, or to the database alone when
/// none remains, keeping its catalog and the panel's hold on the keys.
pub fn accept_drop(stoat: &mut Stoat) {
    let Some(confirm) = stoat.table_drop.take() else {
        return;
    };
    let name = confirm.relation.qualified();
    let statement = drop_statement(&confirm.relation, confirm.view);
    let dropped = stoat
        .duck_host
        .open(&confirm.database, false)
        .and_then(|database| database.execute(&[statement.as_str()]));
    if let Err(error) = dropped {
        stoat.set_status(format!("cannot drop {name}: {error}"));
        return;
    }

    let showed = stoat
        .active_workspace()
        .tables
        .get(confirm.table)
        .is_some_and(|table| match &table.source {
            TableSource::Database { relation, .. } => relation.as_ref() == Some(&confirm.relation),
            _ => false,
        });
    if showed {
        show_first(stoat, confirm.table, &confirm.database);
    }
    reread(stoat, &confirm.database);
    write::rerun_over(stoat.active_workspace_mut(), &confirm.database, None);
    stoat.set_status(format!("dropped {name}"));
}

/// The aliases that [`join_text`] gives two relations, from their names `left`
/// and `right`.
///
/// Each is the first ASCII letter of its name, lowercased, so `sales` and
/// `reps` read `s` and `r`. A second alias that would match the first takes its
/// name's first two letters, `st` for `stock` after `sales`. Where the name has
/// one letter, or the two read as no plain Kit name, such as `in`, it takes its
/// letter and `2`. A name with no ASCII letter takes `t`, so the alias stays a
/// Kit name.
pub fn aliases(left: &str, right: &str) -> (String, String) {
    let letters = |name: &str| -> String {
        name.chars()
            .filter(char::is_ascii_alphabetic)
            .map(|letter| letter.to_ascii_lowercase())
            .collect()
    };
    let (left, right) = (letters(left), letters(right));
    let initial = |letters: &str| letters.get(..1).unwrap_or("t").to_string();
    let (first, second) = (initial(&left), initial(&right));
    if first != second {
        return (first, second);
    }

    let plain = |name: &&str| shape::name(&[Arc::from(*name)]) == *name;
    let second = right
        .get(..2)
        .filter(plain)
        .map_or_else(|| format!("{second}2"), str::to_string);
    (first, second)
}

/// The Kit text that reads `left` by a `from` line and joins `right` to it on
/// the two sides' columns, such as `from s = main.sales` and, on the next
/// line, `join r = main.reps (r.id == s.rep)`.
///
/// Each relation reads by its schema-qualified name under the alias that
/// [`aliases`] gives it, and each column reads through its side's alias. A
/// part or a field goes in backticks where Kit reads it only so.
pub fn join_text(left: &JoinSide, right: &JoinSide) -> String {
    let name = |relation: &RelationRef| {
        shape::name(&[
            Arc::from(relation.schema.as_str()),
            Arc::from(relation.name.as_str()),
        ])
    };
    let (left_alias, right_alias) = aliases(&left.relation.name, &right.relation.name);
    let column = |alias: &str, side: &JoinSide| {
        let path: Vec<Arc<str>> = iter::once(Arc::from(alias))
            .chain(side.column.iter().cloned())
            .collect();
        shape::name(&path)
    };
    format!(
        "from {left_alias} = {}\njoin {right_alias} = {} ({} == {})",
        name(&left.relation),
        name(&right.relation),
        column(&right_alias, right),
        column(&left_alias, left),
    )
}

/// The SQL that counts the rows of `left`'s relation, and how many of them
/// match a row of `right`'s relation on the two sides' columns.
///
/// A row matches as the join's `==` matches it, so two nulls match. Every
/// name reads in double quotes, so a name of any spelling reads back.
pub fn count_statement(left: &JoinSide, right: &JoinSide) -> String {
    let relation = |side: &JoinSide| {
        format!(
            "{}.{}",
            sql::quote_ident(&side.relation.schema),
            sql::quote_ident(&side.relation.name)
        )
    };
    let column = |alias: &str, side: &JoinSide| {
        let fields = side.column.iter().map(|field| sql::quote_ident(field));
        iter::once(alias.to_string())
            .chain(fields)
            .collect::<Vec<_>>()
            .join(".")
    };
    format!(
        "SELECT count(*), count(*) FILTER (WHERE EXISTS (SELECT 1 FROM {} r WHERE {} IS NOT \
         DISTINCT FROM {})) FROM {} l",
        relation(right),
        column("r", right),
        column("l", left),
        relation(left),
    )
}

/// The texts of the join box's line for `join`, each side's relation and
/// column, such as `sales · rep`, the second `...` until a pick on another
/// relation fills it.
pub fn join_line(join: &(JoinSide, Option<JoinSide>)) -> [String; 2] {
    let text = |side: &JoinSide| {
        format!(
            "{} \u{b7} {}",
            side.relation.name,
            shape::name(&side.column)
        )
    };
    let (first, second) = join;
    [
        text(first),
        second.as_ref().map_or_else(|| "...".to_string(), text),
    ]
}

/// Start the count of how many rows of the first relation of table `id`'s
/// join match a row of the second, in place of any count its catalog waits
/// on.
///
/// The count runs on the blocking pool, and the join box shows no report
/// until it lands through [`land_tasks`]. A catalog that holds fewer than two
/// sides starts none.
pub fn count_join(stoat: &mut Stoat, id: TableId) {
    let ws = stoat.active_workspace();
    let Some(catalog) = ws.tables.get(id).and_then(|table| table.catalog.as_ref()) else {
        return;
    };
    let Some((left, Some(right))) = &catalog.join else {
        return;
    };
    let statement = count_statement(left, right);
    let database = catalog.database.clone();

    let duck = Arc::clone(&stoat.duck_host);
    let count = stoat
        .executor
        .spawn_blocking(move || read_count(&*duck, &database, &statement));
    let count = stoat
        .executor
        .spawn_with_redraw(Arc::clone(&stoat.redraw_notify), count);

    let ws = stoat.active_workspace_mut();
    if let Some(catalog) = ws
        .tables
        .get_mut(id)
        .and_then(|table| table.catalog.as_mut())
    {
        catalog.join_report = None;
        catalog.counting = JoinCount(Some(count));
    }
}

/// The rows of the counted relation and how many of them match, as
/// `statement` from [`count_statement`] reads them from the database at
/// `path`, or the text of why the count failed.
///
/// It opens the database and runs a query, so it runs on the blocking pool.
fn read_count(duck: &dyn DuckHost, path: &Path, statement: &str) -> Result<(usize, usize), String> {
    let mut counts = None;
    duck.open(path, false)
        .and_then(|database| {
            database.read(statement, &mut |event| {
                let ReadEvent::Rows(rows) = event else {
                    return ControlFlow::Continue(());
                };
                if let Some([Value::Int(total), Value::Int(matched)]) =
                    rows.first().map(Vec::as_slice)
                {
                    counts = usize::try_from(*total)
                        .ok()
                        .zip(usize::try_from(*matched).ok());
                }
                ControlFlow::Break(())
            })
        })
        .map_err(|error| error.to_string())?;
    counts.ok_or_else(|| "the count read no numbers".to_string())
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

/// The key and the label of each labeled binding of the drop confirm's key
/// block in `keymap`, in keymap order.
///
/// The block holds only over a table view, so the bindings resolve against
/// the `table` view as well as the confirm's modal.
fn drop_hints(keymap: &Keymap) -> Vec<(String, String)> {
    let state = StoatKeymapState::with_flags("normal", Flags::default())
        .with_view(Some("table"))
        .with_modal(DROP_MODAL);
    keymap
        .scoped_bindings(&state, "modal", DROP_MODAL)
        .into_iter()
        .filter_map(|(key, _, label)| Some((key, label?.to_owned())))
        .collect()
}

/// The statement that drops `relation`, a view when `view` is set and a table
/// otherwise.
///
/// The schema and the name are each quoted as an identifier, so one that
/// holds a dot, a space, or a double quote still reads as one identifier.
fn drop_statement(relation: &RelationRef, view: bool) -> String {
    let kind = match view {
        true => "VIEW",
        false => "TABLE",
    };
    format!(
        "DROP {kind} {}.{}",
        sql::quote_ident(&relation.schema),
        sql::quote_ident(&relation.name)
    )
}

/// Show the first relation of the database at `database`, or the database
/// alone when it holds none, in the pane that shows table `id`, in place of
/// `id`.
///
/// The shown table takes `id`'s catalog, and its panel keeps the keys.
fn show_first(stoat: &mut Stoat, id: TableId, database: &Path) {
    let ws = stoat.active_workspace_mut();
    let Some(pane) = ws
        .panes
        .all_panes()
        .find(|(_, pane)| matches!(pane.view, View::Table(shown) if shown == id))
        .map(|(pane, _)| pane)
    else {
        return;
    };
    // `show_relation` disposes of the table it replaces, so the catalog comes
    // off it first.
    let catalog = ws.tables.get_mut(id).and_then(|table| table.catalog.take());

    let first = relation::relations_of(stoat, database)
        .ok()
        .and_then(|relations| relations.into_iter().next())
        .map(|info| RelationRef {
            schema: info.schema,
            name: info.name,
        });
    let shown = relation::show_relation(stoat, pane, database, first);
    let table = &mut stoat.active_workspace_mut().tables[shown];
    table.catalog = catalog;
    table.focus = TableFocus::Catalog;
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
        rows: None,
        file: None,
    });
    rows.extend(files.iter().map(|file| {
        let extension = file.extension().unwrap_or_default().to_string_lossy();
        CatalogRow {
            kind: CatalogKind::File,
            name: paths::display_relative_with_home(file, root, None),
            label: format!("{extension} \u{b7} not imported"),
            relation: None,
            rows: None,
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

/// Whether the file at `path` is a csv, tsv, json, jsonc, json5, ndjson,
/// ron, or yaml file that is not compressed, the files a catalog lists as
/// raw.
fn raw(path: &Path) -> bool {
    let compressed = path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("gz"));
    // Every format stands in the match, so a format added later decides here
    // whether a catalog lists its files.
    match table::source_format(path) {
        Some(
            SourceFormat::Csv
            | SourceFormat::Tsv
            | SourceFormat::Json
            | SourceFormat::Jsonc
            | SourceFormat::Json5
            | SourceFormat::Ndjson
            | SourceFormat::Ron
            | SourceFormat::Yaml,
        ) => !compressed,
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
        rows: info.rows,
        file: None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Catalog, CatalogKind, CatalogRow, JoinCount, JoinSide, PanelPlace, TableDrop, aliases,
        count_statement, drop_statement, join_line, join_text, list, raw_files, refresh, rows_of,
    };
    use crate::{
        host::{RelationInfo, duckdb::RelationKind},
        table::{TableId, relation::RelationRef},
    };
    use std::{
        collections::BTreeSet,
        path::{Path, PathBuf},
        sync::Arc,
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
            rows: None,
            file: None,
        }
    }

    /// The catalog row of the table `schema.name` holding `rows` rows.
    fn table_row(name: &str, rows: u64, schema: &str) -> CatalogRow {
        let label = format!("table \u{b7} {rows}");
        CatalogRow {
            rows: Some(rows),
            ..row(CatalogKind::Table, name, &label, Some(schema))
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
                table_row("reps", 6, "main"),
                table_row("sales", 10, "main"),
                row(CatalogKind::View, "rev_by_rep", "view", Some("main")),
                row(CatalogKind::Schema, "crm", "schema", None),
                row(CatalogKind::Table, "leads", "table", Some("crm")),
                row(CatalogKind::Schema, "staging", "schema", None),
                table_row("returns_raw", 2, "staging"),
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
            panel_at: None,
            hints: Vec::new(),
            created: BTreeSet::new(),
            files: Vec::new(),
            join: None,
            join_report: None,
            counting: JoinCount::default(),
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

    /// A panel at the boards' pixels reads a press by its rows' 18 px pitch
    /// from the first row's top, 4 px down. A press above the first row, or
    /// on the fourth row, which would pass the island's bottom and so did not
    /// draw, lands on the panel off every row. A press right of the island
    /// lands off the panel.
    #[test]
    fn row_at_reads_rows_by_their_18_px_pitch() {
        let database = Path::new("/w/stoat.duckdb");
        let relations = [
            info("main", "reps", RelationKind::Table, Some(6)),
            info("main", "sales", RelationKind::Table, Some(10)),
        ];
        let catalog = Catalog {
            database: database.to_path_buf(),
            rows: rows_of(database, &relations, &BTreeSet::new()),
            selected: 0,
            shown: true,
            panel_at: Some(PanelPlace::Px {
                right: 230,
                bottom: 60,
                first: 4,
                pitch: 18,
            }),
            hints: Vec::new(),
            created: BTreeSet::new(),
            files: Vec::new(),
            join: None,
            join_report: None,
            counting: JoinCount::default(),
        };

        assert_eq!(
            [
                [10, 3],
                [10, 4],
                [10, 21],
                [10, 22],
                [10, 58],
                [229, 40],
                [230, 40]
            ]
            .map(|[x, y]| catalog.row_at((0, 0), Some((x, y)))),
            [
                Some(None),
                Some(Some(0)),
                Some(Some(0)),
                Some(Some(1)),
                Some(None),
                Some(Some(2)),
                None,
            ],
        );
    }

    /// The raw files are the csv, tsv, json, jsonc, json5, ndjson, ron, and
    /// yaml files by path, less a compressed file and a file that a
    /// relation's comment says an import read.
    #[test]
    fn raw_files_keep_the_data_formats_and_drop_imported_ones() {
        let root = Path::new("/w");
        let walked = [
            "logs/a.ndjson",
            "data/sales.csv",
            "notes.md",
            "data/returns.csv",
            "x.csv.gz",
            "stats.tsv",
            "orders.json",
            "seed.json5",
            "conf/editor.jsonc",
            "conf/theme.ron",
            "ci.yaml",
            "conf/app.yml",
        ]
        .map(|path| root.join(path));
        let sales = RelationInfo {
            comment: Some("imported from data/sales.csv".to_string()),
            ..info("main", "sales", RelationKind::Table, Some(10))
        };

        assert_eq!(
            raw_files(&walked, root, &[sales]),
            [
                "ci.yaml",
                "conf/app.yml",
                "conf/editor.jsonc",
                "conf/theme.ron",
                "data/returns.csv",
                "logs/a.ndjson",
                "orders.json",
                "seed.json5",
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
            panel_at: None,
            hints: Vec::new(),
            created: BTreeSet::new(),
            files: Vec::new(),
            join: None,
            join_report: None,
            counting: JoinCount::default(),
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
                    table_row("reps", 6, "main"),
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
            panel_at: None,
            hints: Vec::new(),
            created: BTreeSet::new(),
            files: Vec::new(),
            join: None,
            join_report: None,
            counting: JoinCount::default(),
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
                    table_row("reps", 6, "main"),
                    table_row("sales", 10, "main"),
                    row(CatalogKind::Files, "files", "raw", None),
                    CatalogRow {
                        file: Some(root.join("a.csv")),
                        ..row(CatalogKind::File, "a.csv", "csv \u{b7} not imported", None)
                    },
                ],
            ),
        );
    }

    /// A drop quotes the schema and the name each as an identifier, doubling
    /// a double quote inside one, and drops a view by `DROP VIEW`.
    #[test]
    fn drop_statement_quotes_each_part() {
        let relation = |schema: &str, name: &str| RelationRef {
            schema: schema.to_string(),
            name: name.to_string(),
        };

        assert_eq!(
            [
                drop_statement(&relation("main", "sales"), false),
                drop_statement(&relation("my \"s\"", "a.b"), true),
            ],
            [
                "DROP TABLE \"main\".\"sales\"",
                "DROP VIEW \"my \"\"s\"\"\".\"a.b\"",
            ],
        );
    }

    /// The side of a join on `column` of `schema.name`.
    fn side(schema: &str, name: &str, column: &str) -> JoinSide {
        JoinSide {
            relation: RelationRef {
                schema: schema.to_string(),
                name: name.to_string(),
            },
            column: vec![Arc::from(column)],
        }
    }

    /// Each alias is its name's first letter. A second that would match the
    /// first takes two letters, or its letter and `2` where two letters are
    /// missing or read as the word `in` or the function `as`. A name with no
    /// letter reads as `t`.
    #[test]
    fn aliases_take_first_letters_and_part_a_collision() {
        let pairs = [
            ("sales", "reps"),
            ("sales", "stock"),
            ("a", "a"),
            ("items", "inbox"),
            ("agents", "assets"),
            ("Sales", "_2024"),
            ("2023", "2024"),
        ];

        assert_eq!(
            pairs.map(|(left, right)| aliases(left, right)),
            [
                ("s", "r"),
                ("s", "st"),
                ("a", "a2"),
                ("i", "i2"),
                ("a", "a2"),
                ("s", "t"),
                ("t", "t2"),
            ]
            .map(|(left, right)| (left.to_string(), right.to_string())),
        );
    }

    /// The join reads the first side by `from` and joins the second on the
    /// two columns. Each relation reads by its qualified name, and each column
    /// through its side's alias, with a part in backticks where Kit reads it
    /// only so. A column named `in` after an alias needs none.
    #[test]
    fn join_text_writes_from_and_join_lines() {
        assert_eq!(
            [
                join_text(&side("main", "sales", "rep"), &side("main", "reps", "id")),
                join_text(&side("main", "my sales", "rep"), &side("in", "reps", "id")),
                join_text(
                    &side("main", "sales", "rep id"),
                    &side("main", "reps", "in")
                ),
            ],
            [
                "from s = main.sales\njoin r = main.reps (r.id == s.rep)",
                "from m = main.`my sales`\njoin r = `in`.reps (r.id == m.rep)",
                "from s = main.sales\njoin r = main.reps (r.in == s.`rep id`)",
            ],
        );
    }

    /// The count reads the first relation as `l` and matches its column with
    /// the second's as `r` by `IS NOT DISTINCT FROM`, every name in double
    /// quotes, a double quote inside one doubled.
    #[test]
    fn count_statement_quotes_names_and_counts_matches() {
        assert_eq!(
            [
                count_statement(&side("main", "sales", "rep"), &side("main", "reps", "id")),
                count_statement(
                    &side("main", "my sales", "rep id"),
                    &side("in", "re\"ps", "id")
                ),
            ],
            [
                "SELECT count(*), count(*) FILTER (WHERE EXISTS (SELECT 1 FROM \"main\".\"reps\" \
                 r WHERE r.\"id\" IS NOT DISTINCT FROM l.\"rep\")) FROM \"main\".\"sales\" l",
                "SELECT count(*), count(*) FILTER (WHERE EXISTS (SELECT 1 FROM \"in\".\"re\"\"ps\" \
                 r WHERE r.\"id\" IS NOT DISTINCT FROM l.\"rep id\")) FROM \"main\".\"my sales\" l",
            ],
        );
    }

    /// The join box's line reads `...` for its second side until a pick on
    /// another relation fills it.
    #[test]
    fn the_join_line_reads_dots_until_a_second_pick() {
        let (sales, reps) = (side("main", "sales", "rep"), side("main", "reps", "id"));

        assert_eq!(
            [
                join_line(&(sales.clone(), None)),
                join_line(&(sales, Some(reps))),
            ],
            [
                ["sales \u{b7} rep", "..."],
                ["sales \u{b7} rep", "reps \u{b7} id"],
            ]
            .map(|line| line.map(String::from)),
        );
    }

    /// The confirm reads the relation's kind and its qualified name, then
    /// counts a table's rows, in the singular for one, ahead of the database
    /// file's name. A view and a table whose count is unknown read the name
    /// alone.
    #[test]
    fn the_drop_confirm_reads_the_relation_and_its_count() {
        let confirm = |view: bool, rows: Option<u64>| TableDrop {
            table: TableId::default(),
            database: PathBuf::from("/w/stoat.duckdb"),
            relation: RelationRef {
                schema: "main".to_string(),
                name: "sales".to_string(),
            },
            view,
            rows,
            hints: Vec::new(),
        };
        let read = |confirm: TableDrop| (confirm.heading(), confirm.body());

        assert_eq!(
            [
                read(confirm(false, Some(1_024))),
                read(confirm(false, Some(1))),
                read(confirm(false, None)),
                read(confirm(true, None)),
            ],
            [
                ("drop table main.sales?", "1,024 rows \u{b7} stoat.duckdb"),
                ("drop table main.sales?", "1 row \u{b7} stoat.duckdb"),
                ("drop table main.sales?", "stoat.duckdb"),
                ("drop view main.sales?", "stoat.duckdb"),
            ]
            .map(|(heading, body)| (heading.to_string(), body.to_string())),
        );
    }
}
