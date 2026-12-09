//! The diff of two versions of a table file, row by row and cell by cell.

use crate::doc::Doc;
use std::{collections::HashSet, sync::Arc};

/// Two versions of a table file, the base and the working copy, as the
/// columns and rows a side-by-side view draws.
///
/// The rows pair by the cells of the [`Self::key`] column when the versions
/// share one, so a row keeps its pair wherever it moves. Without a key they
/// pair by position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableDiff {
    /// The index into [`Self::columns`] of the column whose cells pair the
    /// rows, or `None` when the rows pair by position.
    pub key: Option<usize>,
    pub columns: Vec<DiffColumn>,
    pub rows: Vec<RowPair>,
    /// The count of rows only the working copy holds.
    pub added: usize,
    /// The count of rows only the base holds.
    pub removed: usize,
    /// The count of rows both versions hold with a changed cell.
    pub changed_rows: usize,
    /// The count of changed cells over every row.
    pub changed_cells: usize,
}

/// A column of the side-by-side view, which pairs the columns of the two
/// versions by name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffColumn {
    pub name: Arc<str>,
    /// The column's index in the base's [`Doc::columns`], or `None` for a
    /// column the working copy adds.
    pub base: Option<usize>,
    /// The column's index in the working copy's [`Doc::columns`], or `None`
    /// for a column the working copy drops.
    pub working: Option<usize>,
    /// Whether a version lacks the column or a cell of it changed, which the
    /// view marks on the column's header.
    pub touched: bool,
}

/// A row of the side-by-side view, a record of the base, of the working
/// copy, or one of each.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowPair {
    /// The record's index in the base's [`Doc::records`], or `None` for a
    /// row the working copy adds.
    pub base: Option<usize>,
    /// The record's index in the working copy's [`Doc::records`], or `None`
    /// for a row the working copy removes.
    pub working: Option<usize>,
    /// The indexes into [`TableDiff::columns`] of the cells whose text
    /// differs, in column order. A row one version lacks has none.
    pub changed: Vec<usize>,
}

impl DiffColumn {
    /// The column's index in each version, or `None` for a column one version
    /// lacks.
    fn both(&self) -> Option<(usize, usize)> {
        Some((self.base?, self.working?))
    }
}

/// The diff of `base` and `working`, two versions of one table file.
///
/// The columns pair by name. The key is the first column, in the base's
/// order, that both versions hold and whose cells are filled and unique in
/// each.
///
/// A cell changes when its text differs, so a value spelled another way, as
/// `5` and `"5"`, is a change. A missing cell reads as an empty one, and a
/// column only one version holds changes no cell.
pub fn diff(base: &Arc<Doc>, working: &Arc<Doc>) -> TableDiff {
    let base_names = names(base);
    let working_names = names(working);
    let mut columns: Vec<DiffColumn> = super::merge_order(&base_names, &working_names)
        .into_iter()
        .filter_map(|(b, w)| {
            let name = b
                .map(|b| base_names[b])
                .or_else(|| w.map(|w| working_names[w]))?;
            Some(DiffColumn {
                name: Arc::clone(name),
                base: b,
                working: w,
                touched: b.is_none() || w.is_none(),
            })
        })
        .collect();

    let base_cells = cells(base);
    let working_cells = cells(working);
    let key = key_column(&columns, &base_cells, &working_cells);
    let pairs = match key.and_then(|key| columns[key].both()) {
        Some((b, w)) => super::merge_order(&column(&base_cells, b), &column(&working_cells, w)),
        None => by_position(base_cells.len(), working_cells.len()),
    };

    let rows: Vec<RowPair> = pairs
        .into_iter()
        .map(|(b, w)| RowPair {
            base: b,
            working: w,
            changed: match (b, w) {
                (Some(b), Some(w)) => changed(&columns, &base_cells[b], &working_cells[w]),
                _ => Vec::new(),
            },
        })
        .collect();
    for &at in rows.iter().flat_map(|row| &row.changed) {
        columns[at].touched = true;
    }

    TableDiff {
        key,
        added: rows.iter().filter(|row| row.base.is_none()).count(),
        removed: rows.iter().filter(|row| row.working.is_none()).count(),
        changed_rows: rows.iter().filter(|row| !row.changed.is_empty()).count(),
        changed_cells: rows.iter().map(|row| row.changed.len()).sum(),
        columns,
        rows,
    }
}

/// The name of each column of `doc`, in its order.
fn names(doc: &Doc) -> Vec<&Arc<str>> {
    doc.columns().iter().map(|column| &column.name).collect()
}

/// The text of each cell of each record of `doc`, as the text spells it.
///
/// A table's reader adds a record's cells in the order of the header, so a
/// cell's place in its record is its column's index in [`Doc::columns`].
fn cells(doc: &Arc<Doc>) -> Vec<Vec<&str>> {
    doc.records()
        .map(|record| {
            record
                .children()
                .iter()
                .map(|cell| doc.text().get(cell.span()).unwrap_or_default())
                .collect()
        })
        .collect()
}

/// The index into `columns` of the first column, in the base's order, that
/// both versions hold and whose cells are filled and unique in each of
/// `base` and `working`, the two versions' cells.
fn key_column(columns: &[DiffColumn], base: &[Vec<&str>], working: &[Vec<&str>]) -> Option<usize> {
    let mut held: Vec<(usize, (usize, usize))> = columns
        .iter()
        .enumerate()
        .filter_map(|(at, column)| Some((at, column.both()?)))
        .collect();
    held.sort_by_key(|&(_, (b, _))| b);

    held.into_iter()
        .find(|&(_, (b, w))| is_key(&column(base, b)) && is_key(&column(working, w)))
        .map(|(at, _)| at)
}

/// Whether each of `cells` is filled and no two of them are alike.
fn is_key(cells: &[&str]) -> bool {
    let mut seen = HashSet::new();
    cells
        .iter()
        .all(|cell| !cell.is_empty() && seen.insert(cell))
}

/// The cell at `index` of each of `rows`.
fn column<'a>(rows: &[Vec<&'a str>], index: usize) -> Vec<&'a str> {
    rows.iter().map(|row| cell(row, index)).collect()
}

/// The text of the cell at `index` of `row`, empty for a row too short to
/// hold one.
fn cell<'a>(row: &[&'a str], index: usize) -> &'a str {
    row.get(index).copied().unwrap_or_default()
}

/// The indexes into `columns` of the columns both versions hold whose cells
/// differ between `base` and `working`, the cells of one record of each.
fn changed(columns: &[DiffColumn], base: &[&str], working: &[&str]) -> Vec<usize> {
    columns
        .iter()
        .enumerate()
        .filter(|(_, column)| {
            column
                .both()
                .is_some_and(|(b, w)| cell(base, b) != cell(working, w))
        })
        .map(|(at, _)| at)
        .collect()
}

/// The rows of two versions that hold `base` and `working` records, paired by
/// position, the longer version's extra rows standing alone.
fn by_position(base: usize, working: usize) -> Vec<(Option<usize>, Option<usize>)> {
    (0..base.max(working))
        .map(|at| ((at < base).then_some(at), (at < working).then_some(at)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{TableDiff, diff};
    use crate::{
        doc::csv::{self, CsvOptions},
        fixtures::SALES,
    };
    use std::sync::Arc;

    fn diffed(base: &str, working: &str) -> TableDiff {
        let read = |text: &str| {
            csv::parse("sales.csv", Arc::from(text), CsvOptions::default()).expect("the CSV parses")
        };
        diff(&read(base), &read(working))
    }

    /// The name of the key column, or `-` with none.
    fn key(diff: &TableDiff) -> &str {
        diff.key.map_or("-", |key| &*diff.columns[key].name)
    }

    /// Each row as `base:working`, `-` for a side that lacks it, then the
    /// changed columns.
    fn rows(diff: &TableDiff) -> Vec<String> {
        diff.rows
            .iter()
            .map(|row| {
                let pair = format!("{}:{}", side(row.base), side(row.working));
                if row.changed.is_empty() {
                    pair
                } else {
                    format!("{pair} ~{:?}", row.changed)
                }
            })
            .collect()
    }

    /// Each column as its name and `base:working`, then `*` when touched.
    fn columns(diff: &TableDiff) -> Vec<String> {
        diff.columns
            .iter()
            .map(|column| {
                let mark = if column.touched { " *" } else { "" };
                let (base, working) = (side(column.base), side(column.working));
                format!("{} {base}:{working}{mark}", column.name)
            })
            .collect()
    }

    fn side(index: Option<usize>) -> String {
        index.map_or_else(|| "-".to_string(), |index| index.to_string())
    }

    fn counts(diff: &TableDiff) -> (usize, usize, usize, usize) {
        (
            diff.added,
            diff.removed,
            diff.changed_rows,
            diff.changed_cells,
        )
    }

    /// Two cells of one row and one of another change, a row goes, and a row
    /// comes last, while the removed row keeps its place.
    #[test]
    fn the_board_edit_diffs_by_order_id() {
        let working = SALES
            .replace("stoat tee,2,48.00,ada", "stoat tee,4,96.00,ada")
            .replace("10246,2026-10-31,west,den lamp,11,649.00,rue\n", "")
            .replace("10248,2026-10-10,south", "10248,2026-10-10,east")
            + "10301,2026-11-01,west,den lamp,2,118.00,sol\n";
        let diff = diffed(SALES, &working);

        assert_eq!(key(&diff), "order_id");
        assert_eq!(
            rows(&diff),
            [
                "0:0",
                "1:1",
                "2:2",
                "3:3 ~[4, 5]",
                "4:4",
                "5:-",
                "6:5",
                "7:6 ~[2]",
                "8:7",
                "9:8",
                "-:9"
            ]
        );
        assert_eq!(counts(&diff), (1, 1, 2, 3));
        assert_eq!(
            columns(&diff),
            [
                "order_id 0:0",
                "date 1:1",
                "region 2:2 *",
                "product 3:3",
                "qty 4:4 *",
                "revenue 5:5 *",
                "rep 6:6"
            ]
        );
    }

    #[test]
    fn a_file_with_no_unique_column_pairs_by_position() {
        let (short, long) = ("a,b\n1,x\n1,x\n", "a,b\n1,x\n1,y\n2,z\n");
        let grown = diffed(short, long);
        let shrunk = diffed(long, short);

        assert_eq!((key(&grown), key(&shrunk)), ("-", "-"));
        assert_eq!(rows(&grown), ["0:0", "1:1 ~[1]", "-:2"]);
        assert_eq!(rows(&shrunk), ["0:0", "1:1 ~[1]", "2:-"]);
        assert_eq!(
            (counts(&grown), counts(&shrunk)),
            ((1, 0, 1, 1), (0, 1, 1, 1))
        );
    }

    /// Rows that swap places pair by their keys and change nothing, and a
    /// row removed between them stands where it was.
    #[test]
    fn a_moved_row_pairs_with_its_key() {
        let diff = diffed(
            "id,v\n1,a\n2,b\n9,z\n3,c\n4,d\n",
            "id,v\n2,b\n1,a\n4,d\n3,c\n",
        );

        assert_eq!(key(&diff), "id");
        assert_eq!(rows(&diff), ["1:0", "0:1", "2:-", "4:2", "3:3"]);
        assert_eq!(counts(&diff), (0, 1, 0, 0));
    }

    /// A column only one version holds is touched, whichever version holds
    /// it, and its cells change no row.
    #[test]
    fn a_column_one_version_lacks_is_touched() {
        let diff = diffed("id,v,u\n1,a,b\n", "id,w,v\n1,x,a\n");

        assert_eq!(columns(&diff), ["id 0:0", "w -:1 *", "v 1:2", "u 2:- *"]);
        assert_eq!(rows(&diff), ["0:0"]);
    }

    /// The key passes over a column with an empty cell, a column that repeats
    /// a cell in either version, and a column one version lacks, and it takes
    /// the base's order over the working copy's.
    #[test]
    fn the_key_is_the_first_filled_unique_column() {
        let keys: Vec<String> = [
            ("a,b\n,x\n2,y\n", "a,b\n1,x\n2,y\n"),
            ("a,b\n1,x\n2,y\n", "a,b\n1,x\n1,y\n"),
            ("a,b\n1,x\n2,y\n", "b\nx\ny\n"),
            ("a,b\n1,x\n2,y\n", "b,a\nx,1\ny,2\n"),
        ]
        .iter()
        .map(|(base, working)| key(&diffed(base, working)).to_string())
        .collect();

        assert_eq!(keys, ["b", "b", "b", "a"]);
    }
}
