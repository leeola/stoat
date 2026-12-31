//! The diff of a data file in Data View, drawn as the file's own shape rather
//! than as lines of text.
//!
//! A csv or tsv file diffs as two grids, its base on the left and its working
//! text on the right, with rows paired on a key column. A JSON, RON, or YAML
//! file diffs as its own two texts, line by line, aligned on the nodes the tree
//! diff pairs. The state holds both versions as documents and the diff of the
//! two, read on the pool, so a pane that shows the diff paints from it without
//! reading the file again.

use crate::{
    app::Stoat,
    buffer::BufferId,
    cell_text, data_yaml,
    host::{FsHost, GitHost},
    lsp::pending::Pending,
    pane::{PaneId, View},
    paths,
    table::{self, SourceFormat},
    view_lifecycle,
    workspace::{
        Workspace,
        diff::{self, DiffBase},
    },
};
use ratatui::layout::Rect;
use slotmap::new_key_type;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    iter, mem,
    ops::{Range, RangeInclusive},
    path::PathBuf,
    sync::Arc,
};
use stoat_kit::{
    diff::{
        table::{self as table_diff, DiffColumn, RowPair, TableDiff},
        tree::{self as tree_diff, Change, NodePair, Side as TreeSide, TreeDiff},
    },
    doc::{Doc, Form, NodeId, NodeRef},
};
use stoat_language::Language;
use stoat_scheduler::Executor;
use stoat_text::Rope;

/// The word a Table Diff's header puts after the name of the column whose
/// cells pair the rows.
pub const KEY_TAG: &str = "key";

/// The mark a Table Diff's header puts after the name of a column with a
/// changed cell or that one version lacks.
pub const TOUCHED_MARK: &str = "\u{25cf}";

/// The fewest unchanged rows that fold, below which a fold row would hide
/// hardly more than it takes.
const FOLD_MIN_ROWS: usize = 3;

new_key_type! {
    /// Identifies a data diff's [`DataDiffState`] in
    /// [`Workspace::data_diffs`].
    pub struct DataDiffId;
}

/// The two versions of a table file a Table Diff draws, and how their rows and
/// columns pair.
pub struct TableSides {
    pub base: Arc<Doc>,
    pub working: Arc<Doc>,
    pub diff: TableDiff,
    /// The width in cells of each of the diff's columns, the same on both
    /// sides so a pair's two halves line up.
    ///
    /// Each is the wider of the column's header and its widest cell on either
    /// side among the first pairs, in the bounds the table grid keeps its own
    /// columns in. The header is the name, then a space and [`KEY_TAG`] on
    /// the key column, then a space and [`TOUCHED_MARK`] on a touched one. A
    /// wide char counts as the two cells it draws in.
    pub widths: Vec<u16>,
    /// The row pairs that change, as indexes into the diff's
    /// [`TableDiff::rows`] in row order.
    ///
    /// A pair changes where a cell differs or where one version lacks its
    /// row.
    pub changes: Vec<usize>,
}

/// The two versions of a structured file a Structured Diff draws, each as its
/// own text, and how their lines align.
pub struct TreeSides {
    pub base: Arc<Doc>,
    pub working: Arc<Doc>,
    pub diff: TreeDiff,
    /// The rows the diff draws top to bottom, as [`tree_rows`] aligns them.
    pub rows: Vec<TreeRow>,
    /// The diff's changes in row order, as [`tree_rows`] finds them.
    pub changes: Vec<TreeChange>,
    /// The runs of unchanged rows that fold, in row order.
    pub folds: Vec<Fold>,
    /// The pair each line of each side stands for, by the line's number from
    /// 1, as an index into [`TreeDiff::pairs`].
    ///
    /// It is the last pair in display order whose node on that side starts
    /// its entry on the line, or `None` where no paired node starts. The
    /// status row reads the cursor's line on every paint, so the lookup takes
    /// no scan of the pairs.
    heads: [Vec<Option<usize>>; 2],
}

/// A row of a Structured Diff, a line of the base, a line of the working
/// text, or one of each.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeRow {
    /// The base's line and the working text's line the row shows, each from
    /// 1, or `None` for a half the row leaves blank.
    pub lines: [Option<u32>; 2],
    pub kind: RowKind,
    /// The bytes of the base's text and of the working text that the row
    /// tints, each within the row's own line of that side.
    pub tints: [Vec<Range<usize>>; 2],
}

/// How the two halves of a Structured Diff's row relate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    /// Two lines with nothing tinted, or the line of a side whose text takes
    /// more lines than the other's for the same nodes.
    Same,
    /// Two lines with a changed value or a moved separator tinted on either.
    Tinted,
    /// A working line that an entry only the working text holds owns.
    Added,
    /// A base line that an entry only the base holds owns.
    Removed,
}

/// A change of a Structured Diff, which the change walk lands on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TreeChange {
    /// The row the change's entry starts on.
    pub row: usize,
    /// The changed pair, as an index into [`TreeDiff::pairs`].
    pub pair: usize,
}

/// A run of a Structured Diff's unchanged rows that shows as one row until
/// it opens.
///
/// A row folds when it shows a line of each side with nothing tinted, holds
/// no change and no line that opens or closes a container with a change
/// inside, and stands beside no row that changes. So the lines around a
/// change and the brackets of the containers that hold it stay in view. At
/// least three such rows in a row fold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fold {
    /// The rows the fold covers, as indexes into [`TreeSides::rows`].
    pub rows: Range<usize>,
    /// The count of the nodes that start on the fold's lines outside every
    /// other node that starts there, so a fold over a container's fields
    /// counts the fields and not what they hold.
    ///
    /// 0 for a fold over lines where no node starts, such as comments.
    pub count: usize,
    /// Whether the counted nodes are a record's keys rather than a list's
    /// items.
    pub keyed: bool,
}

/// An entry of a Structured Diff's body as it shows, a row or a closed fold in
/// place of its rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shown {
    /// A row, as an index into [`TreeSides::rows`].
    Row(usize),
    /// A closed fold, as an index into [`TreeSides::folds`].
    Fold(usize),
}

/// One of the two versions a data diff shows side by side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// The version the diff measures against, drawn on the left.
    Base,
    /// The buffer's text, drawn on the right.
    Working,
}

/// How a Table Diff's row pair or a Structured Diff's shown row changes, which
/// sets the color and the length of its line on the diff's minimap strip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StripMark {
    /// A pair whose two records hold the same cells, or an untinted row or a
    /// closed fold of a Structured Diff.
    Same,
    /// A pair with a cell that differs between its records, or a tinted row.
    Changed,
    /// A pair or a row that only the working text holds.
    Added,
    /// A pair or a row that only the base holds.
    Removed,
}

/// What a data diff shows in its body.
pub enum DataDiffBody {
    /// No read has landed yet.
    Pending,
    /// The read could not diff the file, for the reason the text gives, such
    /// as a base that holds no text or a version that does not read as a
    /// table.
    Failed(String),
    Table(TableSides),
    Tree(TreeSides),
}

/// A data diff a pane shows, over the view it covers.
///
/// It keeps the view it covered, a table file's grid or a structured file's
/// editor, so closing the diff shows that view again with its query and its
/// cursor. The body re-reads when the buffer's text, the workspace's diff
/// base, or the file's pair moves.
pub struct DataDiffState {
    pub buffer: BufferId,
    /// The file's name, which the diff's tab and title read.
    pub name: String,
    pub format: SourceFormat,
    pub covered: Option<View>,
    /// The keymap mode of the pane while it shows the diff.
    pub mode: String,
    pub body: DataDiffBody,
    /// The row pair and the column under the cursor, as indexes into the
    /// body's [`TableDiff::rows`] and [`TableDiff::columns`], or an entry of
    /// [`Self::shown`] and the column 0 of a Structured Diff.
    pub cursor: (usize, usize),
    /// The first row the body shows, a row pair of a Table Diff or an entry
    /// of [`Self::shown`] of a Structured Diff.
    pub scroll: usize,
    /// The first column each half of a Table Diff showed at its last paint, as
    /// [`TableSides::first_shown`] answers it. A Structured Diff has one column
    /// and stays at 0.
    pub first_column: usize,
    /// The count of rows the body showed at its last paint.
    pub viewport: u16,
    /// The minimap strip the most recent paint reserved at the pane's right
    /// edge, or `None` where no per-pane strip shows.
    pub minimap_rect: Option<Rect>,
    /// A count raised each time a read lands or a fold opens, which tells the
    /// minimap strip that the rows it shows may have moved.
    pub rows_version: u64,
    /// The buffer version, the workspace's diff epoch, and the version of the
    /// file's pair base that the last read started at.
    ran: Option<(u64, u64, Option<u64>)>,
    pending: Pending<DataDiffBody>,
    /// The first row of each fold opened since the last read landed.
    opened: BTreeSet<usize>,
    /// A Structured Diff's entries as [`Self::shown`] answers them, kept in
    /// step with the body and the opened folds so a step of the cursor reads
    /// them without building them again.
    shown: Vec<Shown>,
}

/// What one read of a data diff takes onto the pool.
struct DiffJob {
    fs: Arc<dyn FsHost>,
    git: Arc<dyn GitHost>,
    git_root: PathBuf,
    path: PathBuf,
    base: Option<DiffBase>,
    name: String,
    working: Rope,
    format: SourceFormat,
    yaml: Option<Arc<Language>>,
}

/// What [`tree_rows`] marks on each line of one side's text, by the line's
/// number from 1.
struct LineMarks {
    /// Whether an added or removed entry owns the line, so that the line
    /// stands alone in its row.
    lone: Vec<bool>,
    /// The bytes the line tints.
    tints: Vec<Vec<Range<usize>>>,
}

impl TableSides {
    /// The diff of `base` and `working`, two versions of one table file, with
    /// its columns measured and its changes found.
    pub fn new(base: Arc<Doc>, working: Arc<Doc>) -> Self {
        let diff = table_diff::diff(&base, &working);
        let changes = diff
            .rows
            .iter()
            .enumerate()
            .filter(|(_, pair)| {
                !pair.changed.is_empty() || pair.base.is_none() || pair.working.is_none()
            })
            .map(|(index, _)| index)
            .collect();
        let mut sides = Self {
            base,
            working,
            diff,
            widths: Vec::new(),
            changes,
        };
        sides.widths = sides.measure();
        sides
    }

    /// The text of `column`'s cell in the record that `pair` holds on `side`,
    /// as the file spells it.
    ///
    /// A pair that holds no record on that side, and a column that version
    /// lacks, answer an empty text.
    pub fn cell(&self, side: Side, pair: &RowPair, column: &DiffColumn) -> &str {
        let (doc, record, at) = match side {
            Side::Base => (&self.base, pair.base, column.base),
            Side::Working => (&self.working, pair.working, column.working),
        };
        match (record, at) {
            (Some(record), Some(at)) => cell_text(doc, record, at),
            _ => "",
        }
    }

    /// Whether either version reads `column` as a column of numbers, which a
    /// Table Diff draws flush right as the grid draws one.
    pub fn numeric(&self, column: &DiffColumn) -> bool {
        let numeric = |doc: &Doc, at: Option<usize>| {
            at.and_then(|at| doc.columns().get(at))
                .is_some_and(|column| column.kind.is_number())
        };
        numeric(&self.base, column.base) || numeric(&self.working, column.working)
    }

    /// The first column to show in a half with `room` for columns, the nearest
    /// one to `first` that leaves column `cursor` whole.
    ///
    /// `taken` answers how much of the room a column takes for its width in
    /// [`Self::widths`], a gap or pads included. A `cursor` column that takes
    /// more than the room shows first.
    ///
    /// No room stays empty after the last column while a column before the
    /// answer would fit it. So a half with room for every column shows them all,
    /// also once it grows to that room.
    pub fn first_shown(
        &self,
        first: usize,
        cursor: usize,
        room: u32,
        taken: impl Fn(u16) -> u32,
    ) -> usize {
        let first_of_page = |columns: &[u16]| {
            let mut sum = 0;
            let whole = columns
                .iter()
                .rev()
                .take_while(|&&width| {
                    sum += taken(width);
                    sum <= room
                })
                .count();
            columns.len().saturating_sub(whole.max(1))
        };

        let through_cursor = &self.widths[..self.widths.len().min(cursor + 1)];
        first
            .min(cursor)
            .min(first_of_page(&self.widths))
            .max(first_of_page(through_cursor))
    }

    /// The width of each column, as [`Self::widths`] holds them.
    fn measure(&self) -> Vec<u16> {
        let mark = |shown: bool, mark: &str| match shown {
            true => 1 + cell_text::text_width(mark),
            false => 0,
        };
        self.diff
            .columns
            .iter()
            .enumerate()
            .map(|(index, column)| {
                let header = cell_text::text_width(&column.name)
                    + mark(self.diff.key == Some(index), KEY_TAG)
                    + mark(column.touched, TOUCHED_MARK);
                let widest = self
                    .diff
                    .rows
                    .iter()
                    .take(table::WIDTH_SAMPLE)
                    .flat_map(|pair| {
                        [Side::Base, Side::Working]
                            .map(|side| cell_text::text_width(self.cell(side, pair, column)))
                    })
                    .max()
                    .unwrap_or(0);
                u16::try_from(header.max(widest))
                    .unwrap_or(u16::MAX)
                    .clamp(table::MIN_WIDTH, table::MAX_WIDTH)
            })
            .collect()
    }
}

impl TreeSides {
    /// The diff of `base` and `working`, two versions of one structured file,
    /// with its lines aligned into rows, its changes found, and its runs of
    /// unchanged rows folded.
    pub fn new(base: Arc<Doc>, working: Arc<Doc>) -> Self {
        let diff = tree_diff::diff(&base, &working);
        let (rows, changes) = tree_rows(&base, &working, &diff);
        let folds = fold_runs([&base, &working], &diff, &rows, &changes);
        let heads = line_heads([&base, &working], &diff);
        Self {
            base,
            working,
            diff,
            rows,
            changes,
            folds,
            heads,
        }
    }
}

impl Side {
    /// The side's place in a pair of halves, such as [`TreeRow::lines`], the
    /// base's first.
    pub fn index(self) -> usize {
        match self {
            Side::Base => 0,
            Side::Working => 1,
        }
    }
}

impl DataDiffState {
    /// A diff of `buffer`'s file in normal mode, over `covered`, whose body
    /// waits for its first read.
    pub fn new(
        buffer: BufferId,
        name: String,
        format: SourceFormat,
        covered: Option<View>,
    ) -> Self {
        Self {
            buffer,
            name,
            format,
            covered,
            mode: "normal".to_string(),
            body: DataDiffBody::Pending,
            cursor: (0, 0),
            scroll: 0,
            first_column: 0,
            viewport: 0,
            minimap_rect: None,
            rows_version: 0,
            ran: None,
            pending: Pending::default(),
            opened: BTreeSet::new(),
            shown: Vec::new(),
        }
    }

    /// The entries a Structured Diff's body shows top to bottom, each closed
    /// fold as one entry in place of its rows.
    ///
    /// Empty until a read lands and for a Table Diff, whose body shows each
    /// row pair.
    pub fn shown(&self) -> &[Shown] {
        &self.shown
    }

    /// The count of rows the body shows, a Table Diff's row pairs or a
    /// Structured Diff's [`Self::shown`] entries, 0 until a read lands.
    pub fn row_count(&self) -> usize {
        match &self.body {
            DataDiffBody::Table(sides) => sides.diff.rows.len(),
            DataDiffBody::Tree(_) => self.shown.len(),
            DataDiffBody::Pending | DataDiffBody::Failed(_) => 0,
        }
    }

    /// The count of columns the body holds, 0 until a read lands.
    ///
    /// A Structured Diff has one, so a step across its columns stays put.
    pub fn column_count(&self) -> usize {
        match &self.body {
            DataDiffBody::Table(sides) => sides.diff.columns.len(),
            DataDiffBody::Tree(_) => 1,
            DataDiffBody::Pending | DataDiffBody::Failed(_) => 0,
        }
    }

    /// The count of the body's changes, as [`TableSides::changes`] or
    /// [`TreeSides::changes`] holds them, and 0 until a read lands.
    pub fn change_count(&self) -> usize {
        match &self.body {
            DataDiffBody::Table(sides) => sides.changes.len(),
            DataDiffBody::Tree(sides) => sides.changes.len(),
            DataDiffBody::Pending | DataDiffBody::Failed(_) => 0,
        }
    }

    /// The place among the body's changes of the first change on the cursor's
    /// row, counted from 0, or [`None`] for a cursor on a row with no change.
    pub fn change_at(&self) -> Option<usize> {
        let at = self.cursor.0;
        match &self.body {
            DataDiffBody::Table(sides) => sides.changes.binary_search(&at).ok(),
            DataDiffBody::Tree(sides) => {
                let Some(&Shown::Row(row)) = self.shown.get(at) else {
                    return None;
                };
                let first = sides.changes.partition_point(|change| change.row < row);
                let on = sides.changes.get(first).filter(|change| change.row == row);
                on.map(|_| first)
            },
            DataDiffBody::Pending | DataDiffBody::Failed(_) => None,
        }
    }

    /// The node of a Structured Diff that the cursor's row stands for, and the
    /// side it is on.
    ///
    /// The node is on the working side where the row shows a working line,
    /// and on the base side otherwise. On a line where a node the diff pairs
    /// starts its entry, it is the last such node in the diff's display
    /// order, so a line that holds a whole record stands for its last field.
    /// On any other line it is the deepest node whose entry holds the line's
    /// first non-blank byte. So a closing bracket stands for the container it
    /// closes, and a line inside an added or removed entry for the first node
    /// that starts on it. A closed fold stands for its first row.
    ///
    /// Answers [`None`] until a read lands and for a Table Diff.
    pub fn cursor_node(&self) -> Option<(Side, NodeId)> {
        let (sides, row) = self.cursor_row()?;
        row_node(sides, row)
    }

    /// The byte of the working text where the value under a Structured Diff's
    /// cursor starts, which Enter puts the covered editor's cursor on.
    ///
    /// A node of the base gives the start of the value its pair holds in the
    /// working text. An entry the working text drops, which has no such
    /// value, gives the start of the working line the next row down shows,
    /// else the end of the working text. Answers [`None`] where
    /// [`Self::cursor_node`] does.
    pub fn working_offset(&self) -> Option<usize> {
        let (sides, row) = self.cursor_row()?;
        let (side, id) = row_node(sides, row)?;
        let working = match side {
            Side::Working => Some(id),
            Side::Base => sides
                .diff
                .pairs
                .iter()
                .find(|pair| pair.base == Some(id))
                .and_then(|pair| pair.working),
        };
        if let Some(node) = working.and_then(|id| sides.working.get(id)) {
            return Some(node.span().start);
        }

        let below = sides.rows[row + 1..]
            .iter()
            .find_map(|row| row.lines[Side::Working.index()]);
        let line = below.and_then(|line| sides.working.line_span(line));
        Some(line.map_or(sides.working.text().len(), |line| line.start))
    }

    /// The working record and field under the cursor, as indexes into the
    /// working version's records and their fields.
    ///
    /// A pair the working text drops has no record there, so it answers the
    /// record of the nearest pair below it that has one, else the working
    /// text's last record. A column the working text drops answers the first
    /// field. Answers [`None`] until a read lands, for a working text with no
    /// records, and for a Structured Diff, which has no records.
    pub fn working_cell(&self) -> Option<(usize, usize)> {
        let DataDiffBody::Table(sides) = &self.body else {
            return None;
        };
        let (pair, column) = self.cursor;

        let record = sides
            .diff
            .rows
            .get(pair..)?
            .iter()
            .find_map(|pair| pair.working)
            .or_else(|| sides.working.record_count().checked_sub(1))?;
        let field = sides
            .diff
            .columns
            .get(column)
            .and_then(|column| column.working)
            .unwrap_or(0);
        Some((record, field))
    }

    /// How each row the body shows changes, in row order, as the diff's
    /// minimap strip draws the rows.
    ///
    /// A Table Diff marks each row pair. A Structured Diff marks each entry of
    /// [`Self::shown`], so a closed fold takes one line. Empty until a read
    /// lands and for a read that could not diff the file.
    pub fn strip_marks(&self) -> Vec<StripMark> {
        match &self.body {
            DataDiffBody::Table(sides) => sides
                .diff
                .rows
                .iter()
                .map(|pair| match (pair.base, pair.working) {
                    (_, None) => StripMark::Removed,
                    (None, _) => StripMark::Added,
                    _ if !pair.changed.is_empty() => StripMark::Changed,
                    _ => StripMark::Same,
                })
                .collect(),
            DataDiffBody::Tree(sides) => self
                .shown
                .iter()
                .map(|entry| match *entry {
                    Shown::Row(row) => match sides.rows[row].kind {
                        RowKind::Same => StripMark::Same,
                        RowKind::Tinted => StripMark::Changed,
                        RowKind::Added => StripMark::Added,
                        RowKind::Removed => StripMark::Removed,
                    },
                    Shown::Fold(_) => StripMark::Same,
                })
                .collect(),
            DataDiffBody::Pending | DataDiffBody::Failed(_) => Vec::new(),
        }
    }

    /// The window of rows the minimap strip's thumb covers, the first row the
    /// body shows and the count of rows it has room for.
    pub fn strip_window(&self) -> (f32, u32) {
        (self.scroll as f32, u32::from(self.viewport))
    }

    /// Put the cursor on the nearest change past its row, or before it when
    /// `forward` is false, and scroll that row into view.
    ///
    /// On a Table Diff the cursor lands on the change's first changed column,
    /// and keeps its column on a pair one version lacks. Past the last change
    /// or before the first, the walk goes round to the change at the other end
    /// when `wrap` is set, and stays put when it is not.
    ///
    /// Answers whether the cursor landed on a change.
    pub fn walk(&mut self, forward: bool, wrap: bool) -> bool {
        let at = self.cursor.0;
        let (row, column) = match &self.body {
            DataDiffBody::Table(sides) => {
                let Some(pair) = next_change(&sides.changes, |&pair| pair, at, forward, wrap)
                else {
                    return false;
                };
                let changed = sides.diff.rows.get(pair).map(|pair| &pair.changed);
                (pair, changed.and_then(|changed| changed.first().copied()))
            },
            DataDiffBody::Tree(sides) => {
                let entry =
                    |change: &TreeChange| shown_index(&self.shown, &sides.folds, change.row);
                let Some(entry) = next_change(&sides.changes, entry, at, forward, wrap) else {
                    return false;
                };
                (entry, None)
            },
            DataDiffBody::Pending | DataDiffBody::Failed(_) => return false,
        };
        self.cursor_to(Some(row), column);
        true
    }

    /// Open the closed fold under the cursor, so its rows show in its place,
    /// answering whether the cursor stood on one.
    ///
    /// The cursor stays where it stood, on the fold's first row. The fold
    /// stays open until the next read lands.
    pub fn open_fold_at_cursor(&mut self) -> bool {
        let (DataDiffBody::Tree(sides), Some(&Shown::Fold(fold))) =
            (&self.body, self.shown.get(self.cursor.0))
        else {
            return false;
        };
        let first = sides.folds[fold].rows.start;
        self.opened.insert(first);
        self.reshow();
        self.rows_version += 1;
        true
    }

    /// Move the cursor `rows` rows and `columns` columns, a negative step up or
    /// left, and scroll its row into view.
    ///
    /// A step past the first or last row or column stops there.
    pub fn move_cursor(&mut self, rows: isize, columns: isize) {
        let (row, column) = self.cursor;
        self.cursor_to(
            Some(row.saturating_add_signed(rows)),
            Some(column.saturating_add_signed(columns)),
        );
    }

    /// Put the cursor on row `row` and column `column`, keeping its own row or
    /// column where one is [`None`], and scroll its row into view.
    ///
    /// A row or column past the last stops on the last.
    pub fn cursor_to(&mut self, row: Option<usize>, column: Option<usize>) {
        self.cursor = (
            row.unwrap_or(self.cursor.0),
            column.unwrap_or(self.cursor.1),
        );
        self.clamp();
        self.follow();
    }

    /// Keep the cursor on a row and a column the body holds, and the scroll on
    /// a row.
    fn clamp(&mut self) {
        let last_row = self.row_count().saturating_sub(1);
        let last_column = self.column_count().saturating_sub(1);
        self.cursor = (self.cursor.0.min(last_row), self.cursor.1.min(last_column));
        self.scroll = self.scroll.min(last_row);
    }

    /// Scroll the body as little as keeps the cursor's row among the
    /// [`Self::viewport`] rows it shows, as the table grid scrolls.
    fn follow(&mut self) {
        self.scroll = table::fit_axis(self.cursor.0, self.scroll, self.row_count(), self.viewport);
    }

    /// Take in a read's `body` with every fold closed again, since the rows a
    /// fold covered may have moved.
    fn land(&mut self, body: DataDiffBody) {
        self.body = body;
        self.opened.clear();
        self.reshow();
        self.rows_version += 1;
        self.clamp();
    }

    /// Build [`Self::shown`] again from the body and the opened folds.
    fn reshow(&mut self) {
        self.shown = match &self.body {
            DataDiffBody::Tree(sides) => shown_entries(sides, &self.opened),
            DataDiffBody::Table(_) | DataDiffBody::Pending | DataDiffBody::Failed(_) => Vec::new(),
        };
    }

    /// A Structured Diff's sides and the row the cursor stands on, the first
    /// row of a closed fold under the cursor.
    fn cursor_row(&self) -> Option<(&TreeSides, usize)> {
        let DataDiffBody::Tree(sides) = &self.body else {
            return None;
        };
        let row = match *self.shown.get(self.cursor.0)? {
            Shown::Row(row) => row,
            Shown::Fold(fold) => sides.folds.get(fold)?.rows.start,
        };
        Some((sides, row))
    }
}

impl DiffJob {
    /// Read the base and the working text as documents of the file's format
    /// and diff them, as two trees for a JSON, RON, or YAML file and as two
    /// tables for a csv or tsv file.
    ///
    /// The base is the text the workspace's base gives the file, as the text
    /// diff reads it, so a pair or a revision base diffs the same way here.
    fn run(self) -> DataDiffBody {
        let file = paths::follow_links(&*self.fs, &self.path);
        let Some(text) = diff::resolve_base(
            &*self.git,
            &self.git_root,
            &self.path,
            file.as_deref(),
            self.base.as_ref(),
        ) else {
            return DataDiffBody::Failed("no base to diff against".into());
        };

        let yaml = self.yaml.as_deref();
        let read = |text: Arc<str>| table::read_doc(&self.name, text, self.format, yaml);
        let base = read(Arc::from(text.base.as_str()));
        let working = read(Arc::from(self.working.to_string()));
        match (base, working) {
            (Ok(base), Ok(working)) if self.format.structured() => {
                DataDiffBody::Tree(TreeSides::new(base, working))
            },
            (Ok(base), Ok(working)) => DataDiffBody::Table(TableSides::new(base, working)),
            (Err(error), _) | (_, Err(error)) => DataDiffBody::Failed(error.to_string()),
        }
    }
}

impl LineMarks {
    /// Marks for the lines of `doc`, with no line lone and none tinted.
    fn new(doc: &Arc<Doc>) -> Self {
        let lines = doc.line_count() as usize + 1;
        Self {
            lone: vec![false; lines],
            tints: vec![Vec::new(); lines],
        }
    }

    /// Mark the lines of `entry`, bytes of `doc`, lone when the entry owns
    /// them, and else tint the entry.
    ///
    /// An entry owns its lines when only blank space and the dashes of the YAML
    /// list items around it precede its first byte on its line, and only blank
    /// space follows its last.
    fn own_or_tint(&mut self, doc: &Doc, entry: Range<usize>) {
        let lines = lines_of(doc, &entry);
        let text = doc.text();
        let blank = |text: &str| text.trim().is_empty();
        let owned = match (doc.line_span(*lines.start()), doc.line_span(*lines.end())) {
            (Some(first), Some(last)) => {
                let before = text.get(first.start..entry.start);
                let after = text.get(entry.end.min(last.end)..last.end);
                before.is_some_and(|text| text.split('-').all(blank)) && after.is_some_and(blank)
            },
            _ => false,
        };

        if !owned {
            self.tint(doc, entry);
            return;
        }
        for line in lines {
            self.lone[line as usize] = true;
        }
    }

    /// Tint `bytes` of `doc`, split at each line's end so that each line holds
    /// the part on it, its line break left out.
    fn tint(&mut self, doc: &Doc, bytes: Range<usize>) {
        for line in lines_of(doc, &bytes) {
            let Some(span) = doc.line_span(line) else {
                continue;
            };
            let part = bytes.start.max(span.start)..bytes.end.min(span.end);
            if part.start < part.end {
                self.tints[line as usize].push(part);
            }
        }
    }

    /// Leave each line the tints that show, in the order of its text.
    ///
    /// Each change that a YAML alias brings in tints the alias, and can do so on a
    /// line that is lone. A tint inside another one goes.
    fn settle(&mut self) {
        for (lone, tints) in self.lone.iter().zip(&mut self.tints) {
            if *lone {
                tints.clear();
            }
            tints.sort_by_key(|tint| (tint.start, Reverse(tint.end)));
            tints.dedup_by(|tint, before| tint.end <= before.end);
        }
    }
}

/// Close the data diff that pane `pane_id` shows and put back the view it
/// covered, answering whether the pane showed one.
///
/// A covered view that is gone leaves a scratch editor in the pane. A pane
/// that the diff widened over the tab returns to its place in the layout,
/// unless a commits list waits behind it.
pub fn close_data_diff(ws: &mut Workspace, executor: &Executor, pane_id: PaneId) -> bool {
    let View::DataDiff(id) = ws.panes.pane(pane_id).view else {
        return false;
    };
    let Some(state) = ws.data_diffs.remove(id) else {
        return false;
    };

    let view = state
        .covered
        .filter(|view| view_lifecycle::view_is_live(ws, Some(view)))
        .unwrap_or_else(|| view_lifecycle::scratch_editor_view(ws, executor.clone()));
    ws.panes.pane_mut(pane_id).view = view;
    view_lifecycle::release_closed_screen_width(&mut ws.panes, pane_id);
    true
}

/// Close each data diff of the active tab whose buffer is gone, take in the
/// reads that landed, and start a read for each shown diff whose inputs moved
/// since its last one.
///
/// A read starts when the buffer's version, the workspace's diff epoch, or the
/// version of the file's pair base moves, with no debounce, since the view
/// edits nothing and a read that a later one supersedes drops unfinished.
/// Each read wakes the run loop when it lands.
///
/// Answers whether a diff closed, a read landed, or a read started, so a
/// caller that drives the pumps to rest stops once nothing moves.
pub fn pump_data_diffs(stoat: &mut Stoat) -> bool {
    let Stoat {
        workspaces,
        active_workspace,
        executor,
        redraw_notify,
        fs_host,
        git_host,
        language_registry,
        ..
    } = stoat;
    let ws = &mut workspaces[*active_workspace];

    let gone: Vec<PaneId> = ws
        .panes
        .all_panes()
        .filter_map(|(pane_id, pane)| match pane.view {
            View::DataDiff(id) => ws
                .data_diffs
                .get(id)
                .is_some_and(|state| ws.buffers.get(state.buffer).is_none())
                .then_some(pane_id),
            _ => None,
        })
        .collect();
    let mut moved = !gone.is_empty();
    for pane_id in gone {
        close_data_diff(ws, executor, pane_id);
    }

    let shown: Vec<DataDiffId> = ws
        .panes
        .all_panes()
        .filter_map(|(_, pane)| match pane.view {
            View::DataDiff(id) => Some(id),
            _ => None,
        })
        .collect();
    for id in shown {
        let Some(state) = ws.data_diffs.get_mut(id) else {
            continue;
        };
        if let Some(body) = state.pending.poll(redraw_notify) {
            state.land(body);
            moved = true;
        }

        let (buffer, ran) = (state.buffer, state.ran);
        let (Some(source), Some(path)) = (ws.buffers.get(buffer), ws.buffers.path_for(buffer))
        else {
            continue;
        };
        let stamp = (
            source.read().expect("buffer poisoned").version(),
            ws.diff_changes_epoch,
            ws.pair_for(path).map(|pair| pair.base_version),
        );
        if ran == Some(stamp) {
            continue;
        }

        let job = DiffJob {
            fs: Arc::clone(fs_host),
            git: Arc::clone(git_host),
            git_root: ws.git_root.clone(),
            path: path.to_path_buf(),
            base: ws.diff.base_for(path),
            name: ws.data_diffs[id].name.clone(),
            working: source.read().expect("buffer poisoned").rope().clone(),
            format: ws.data_diffs[id].format,
            yaml: data_yaml::grammar(language_registry),
        };
        let task = executor.spawn_with_redraw(
            Arc::clone(redraw_notify),
            executor.spawn_blocking(move || job.run()),
        );
        let state = &mut ws.data_diffs[id];
        state.pending.arm(task);
        state.ran = Some(stamp);
        moved = true;
    }
    moved
}

/// The rows of a Structured Diff of `base` and `working`, whose nodes `diff`
/// pairs, and the diff's changes in row order.
///
/// Each side prints its own lines in order. A line that an added or removed
/// entry owns, with only blank space or the dashes of YAML list items beside
/// the entry, stands alone in its row across from a blank half, a removed line
/// before an added one at one place. Every other line pairs with a line of the
/// other side.
///
/// The two sides align on the head lines of the pairs that hold a node on each,
/// a head line being the line an entry starts on. A pair whose head lines do
/// not both stand below the last aligned ones aligns nothing, so keys that
/// moved inside an object leave the later rows aligned. A container without a
/// bracket, such as a YAML block, starts on the line of its first entry, and
/// that entry aligns in its place.
///
/// A row tints a changed value on both sides, with the YAML tag in front of it
/// when that changes, a separator that only one side has after a pair's node, and
/// an added or removed entry that shares its lines. A tint over several lines
/// splits at each line's end.
///
/// A change is an added, removed, or changed pair, at the first row that holds
/// a head line of the pair. Two changes on one row keep the diff's order.
pub fn tree_rows(
    base: &Arc<Doc>,
    working: &Arc<Doc>,
    diff: &TreeDiff,
) -> (Vec<TreeRow>, Vec<TreeChange>) {
    let docs = [base, working];
    let mut marks = docs.map(LineMarks::new);
    for pair in &diff.pairs {
        mark_pair(pair, docs, &mut marks);
    }
    marks.iter_mut().for_each(LineMarks::settle);

    let rows = align(&anchors(docs, diff), marks);
    let changes = tree_changes(docs, diff, &rows);
    (rows, changes)
}

/// The text of the cell at `column` of record `record` of `doc`, empty for a
/// record too short to hold one.
///
/// A table's reader adds a record's cells in the order of the header, so a
/// cell's place in its record is its column's index in [`Doc::columns`].
fn cell_text(doc: &Arc<Doc>, record: usize, column: usize) -> &str {
    let mut cell = doc.record(record).and_then(|record| record.first_child());
    for _ in 0..column {
        cell = cell.and_then(|cell| cell.next_sibling());
    }
    cell.and_then(|cell| doc.text().get(cell.span()))
        .unwrap_or_default()
}

/// The row of the nearest of `changes` past row `at`, or before it when
/// `forward` is false, as `row` reads a change's row.
///
/// The changes stand in row order. Past the last change or before the first, a
/// walk that may `wrap` lands on the change at the other end.
fn next_change<T>(
    changes: &[T],
    row: impl Fn(&T) -> usize,
    at: usize,
    forward: bool,
    wrap: bool,
) -> Option<usize> {
    let next = if forward {
        let past = changes.partition_point(|change| row(change) <= at);
        changes.get(past).or(changes.first().filter(|_| wrap))
    } else {
        let before = changes.partition_point(|change| row(change) < at);
        before
            .checked_sub(1)
            .and_then(|last| changes.get(last))
            .or(changes.last().filter(|_| wrap))
    };
    next.map(row)
}

/// The entries of `sides` top to bottom, each fold whose first row `opened`
/// lacks as one entry in place of its rows.
fn shown_entries(sides: &TreeSides, opened: &BTreeSet<usize>) -> Vec<Shown> {
    let mut shown = Vec::with_capacity(sides.rows.len());
    let mut next = 0;
    for (index, fold) in sides.folds.iter().enumerate() {
        if opened.contains(&fold.rows.start) {
            continue;
        }
        shown.extend((next..fold.rows.start).map(Shown::Row));
        shown.push(Shown::Fold(index));
        next = fold.rows.end;
    }
    shown.extend((next..sides.rows.len()).map(Shown::Row));
    shown
}

/// The place in `shown` of the entry that shows row `row`, the closed fold of
/// `folds` that covers it where one does.
fn shown_index(shown: &[Shown], folds: &[Fold], row: usize) -> usize {
    let first_row = |entry: &Shown| match *entry {
        Shown::Row(row) => row,
        Shown::Fold(fold) => folds[fold].rows.start,
    };
    shown
        .partition_point(|entry| first_row(entry) <= row)
        .saturating_sub(1)
}

/// The node that row `row` of `sides` stands for, as
/// [`DataDiffState::cursor_node`] finds it, and its side.
fn row_node(sides: &TreeSides, row: usize) -> Option<(Side, NodeId)> {
    let lines = sides.rows.get(row)?.lines;
    let side = match lines[Side::Working.index()] {
        Some(_) => Side::Working,
        None => Side::Base,
    };
    let line = lines[side.index()]?;

    if let Some(&Some(pair)) = sides.heads[side.index()].get(line as usize) {
        let pair = &sides.diff.pairs[pair];
        return [pair.base, pair.working][side.index()].map(|id| (side, id));
    }
    let doc = [&sides.base, &sides.working][side.index()];
    let bytes = doc.line_span(line)?;
    let text = &doc.text()[bytes.clone()];
    let indent = text.len() - text.trim_start().len();
    Some((side, doc.node_at(bytes.start + indent).id()))
}

/// Mark on `marks` the lines that `pair`'s lone node owns and the bytes the
/// pair tints, in the text of each side's document of `docs`.
///
/// A node that a YAML alias or merge key copies in owns no line, and tints the
/// value of its [`stand_in`].
fn mark_pair(pair: &NodePair, docs: [&Arc<Doc>; 2], marks: &mut [LineMarks; 2]) {
    let node_on = |side: Side| {
        let id = [pair.base, pair.working][side.index()]?;
        docs[side.index()].get(id)
    };
    let lone = match pair.change {
        Change::Added => Some(Side::Working),
        Change::Removed => Some(Side::Base),
        Change::Same | Change::Value | Change::Inside => None,
    };
    if let Some(side) = lone
        && let Some(node) = node_on(side)
    {
        let (marks, doc) = (&mut marks[side.index()], docs[side.index()]);
        match stand_in(&node) {
            Some(shown) => marks.tint(doc, shown.span()),
            None => marks.own_or_tint(doc, node.marked_span()),
        }
    }

    if pair.change == Change::Value
        && let (Some(base), Some(working)) = (node_on(Side::Base), node_on(Side::Working))
    {
        let shown = [base, working].map(|node| stand_in(&node).unwrap_or(node));
        for (side, span) in changed_spans(&shown).into_iter().enumerate() {
            marks[side].tint(docs[side], span);
        }
    }

    let comma = pair.comma.map(|side| match side {
        TreeSide::Base => Side::Base,
        TreeSide::Working => Side::Working,
    });
    if let Some(side) = comma
        && let Some(node) = node_on(side).filter(|node| stand_in(node).is_none())
        && let Some(separator) = node.separator()
    {
        marks[side.index()].tint(docs[side.index()], separator);
    }
}

/// The bytes to tint for a changed value, whose nodes on the base and on the
/// working side are `shown`.
///
/// They start at the YAML tag in front of the value where the other side has
/// another tag or none.
fn changed_spans(shown: &[NodeRef; 2]) -> [Range<usize>; 2] {
    let tags = shown
        .each_ref()
        .map(|node| node.doc().text().get(node.tag_span()?));
    let retagged = tags[0] != tags[1];

    shown.each_ref().map(|node| {
        let value = node.span();
        let tag = node.tag_span().filter(|_| retagged);
        tag.map_or(value.start, |tag| tag.start)..value.end
    })
}

/// The line pairs, base then working, that align the two sides of `diff`,
/// each below the one before on both sides, then the line past each side's
/// last.
///
/// Each but the last is the pair of head lines of a pair that has an entry on
/// both sides. A container gives its place to an entry that opens it on either
/// side, since the line it starts on there is the entry's.
///
/// A pair with a node that a YAML alias or merge key copies in stands at its
/// [`change_line`] where the entries leave room for it, so that what an alias
/// brings in moves no two entries apart.
fn anchors(docs: [&Arc<Doc>; 2], diff: &TreeDiff) -> Vec<[u32; 2]> {
    let mut anchors: Vec<([u32; 2], &NodePair)> = Vec::new();
    let mut copied = Vec::new();
    for pair in &diff.pairs {
        let lines = |line_of: fn(&Arc<Doc>, Option<NodeId>) -> Option<u32>| {
            Some([
                line_of(docs[0], pair.base)?,
                line_of(docs[1], pair.working)?,
            ])
        };
        let Some([base, working]) = lines(head_line) else {
            copied.extend(lines(change_line));
            continue;
        };

        if anchors
            .last()
            .is_some_and(|(_, holder)| opens_with(docs, holder, pair))
        {
            anchors.pop();
        }
        if anchors
            .last()
            .is_none_or(|(last, _)| base > last[0] && working > last[1])
        {
            anchors.push(([base, working], pair));
        }
    }

    let mut lines: BTreeMap<u32, u32> =
        anchors.into_iter().map(|(lines, _)| lines.into()).collect();
    for [base, working] in copied {
        // An anchor on `base` is both of these, and so leaves no room.
        let above = lines.range(..=base).next_back();
        let below = lines.range(base..).next();
        if above.is_none_or(|(_, &beside)| beside < working)
            && below.is_none_or(|(_, &beside)| beside > working)
        {
            lines.insert(base, working);
        }
    }

    let past = docs.map(|doc| doc.line_count() + 1);
    lines
        .into_iter()
        .map(<[u32; 2]>::from)
        .chain([past])
        .collect()
}

/// Whether the entry of `pair` opens the container `holder` on either side of
/// `docs`, with nothing but spaces and the dashes of YAML list items between
/// the two starts.
///
/// A YAML list or mapping has no bracket, so it starts where its first entry
/// does, or at the dash before it.
fn opens_with(docs: [&Arc<Doc>; 2], holder: &NodePair, pair: &NodePair) -> bool {
    let sides = [
        (docs[0], holder.base, pair.base),
        (docs[1], holder.working, pair.working),
    ];
    let opened = sides.map(|(doc, holder, entry)| {
        let start = |id: Option<NodeId>| Some(doc.get(id?)?.marked_span().start);
        let between = doc.text().get(start(holder)?..start(entry)?)?;
        Some(between.trim_matches(['-', ' ']).is_empty())
    });
    matches!(opened, [Some(true), Some(_)] | [Some(_), Some(true)])
}

/// The line, from 1, that node `id` of `doc` starts its entry on, its key's
/// line where it has a key, and the line of the mark that opens it in a YAML
/// file, such as the dash of a list item.
///
/// A node that is not [`written`] has no line.
fn head_line(doc: &Arc<Doc>, id: Option<NodeId>) -> Option<u32> {
    Some(doc.position(written(doc, id)?.marked_span().start).0)
}

/// The line, from 1, that a change of node `id` of `doc` shows on, its
/// [`head_line`] or that of the value of its [`stand_in`].
fn change_line(doc: &Arc<Doc>, id: Option<NodeId>) -> Option<u32> {
    let node = doc.get(id?)?;
    let start = stand_in(&node).map_or(node.marked_span().start, |shown| shown.span().start);
    Some(doc.position(start).0)
}

/// Node `id` of `doc`, or `None` for one that a YAML alias or merge key copies in,
/// which has no entry of its own in the text.
fn written(doc: &Arc<Doc>, id: Option<NodeId>) -> Option<NodeRef> {
    doc.get(id?).filter(|node| stand_in(node).is_none())
}

/// The node whose entry shows `node` in the text, or `None` for a `node` that has
/// an entry of its own there, as one whose value is an alias does.
///
/// It is the alias that brings `node` in. A merge key that holds a record or a list
/// in its own text answers the node in there that `node` copies, or the alias that
/// brings that one in.
fn stand_in(node: &NodeRef) -> Option<NodeRef> {
    if !node.aliased() {
        return None;
    }
    let copied = iter::successors(Some(node.clone()), NodeRef::parent).take_while(NodeRef::aliased);
    let top = copied.last()?;
    if top.form() != Form::Merged {
        return (top.id() != node.id()).then_some(top);
    }

    let brought = |key: &NodeRef| key.form() == Form::Merge && key.span().end == top.span().start;
    let key = iter::successors(top.parent()?.first_child(), NodeRef::next_sibling).find(brought)?;
    if key.scalar().is_some() {
        return Some(key);
    }
    let held = node.copy_of()?;
    Some(stand_in(&held).unwrap_or(held))
}

/// The rows that print each side's lines in order, aligned on `anchors`, with
/// the lone lines and the tints of `marks`.
///
/// Up to each anchor a lone base line takes a row of its own, then a lone
/// working line, then a line of each side pairs while both sides fall short
/// of the anchor, and the side still short finishes alone.
fn align(anchors: &[[u32; 2]], mut marks: [LineMarks; 2]) -> Vec<TreeRow> {
    let mut rows = Vec::new();
    let (mut base, mut working) = (1, 1);
    for &[to_base, to_working] in anchors {
        while base < to_base || working < to_working {
            let short = [base < to_base, working < to_working];
            let (lines, kind) = if short[0] && marks[0].lone[base as usize] {
                ([Some(base), None], RowKind::Removed)
            } else if short[1] && marks[1].lone[working as usize] {
                ([None, Some(working)], RowKind::Added)
            } else {
                let lines = [short[0].then_some(base), short[1].then_some(working)];
                (lines, RowKind::Same)
            };

            let tints = [0, 1].map(|side| {
                lines[side].map_or_else(Vec::new, |line| {
                    mem::take(&mut marks[side].tints[line as usize])
                })
            });
            let paired = lines.iter().all(Option::is_some);
            let kind = match kind {
                RowKind::Same if paired && tints.iter().any(|tints| !tints.is_empty()) => {
                    RowKind::Tinted
                },
                kind => kind,
            };

            base += u32::from(lines[0].is_some());
            working += u32::from(lines[1].is_some());
            rows.push(TreeRow { lines, kind, tints });
        }
    }
    rows
}

/// The added, removed, and changed pairs of `diff`, each at the first of
/// `rows` that holds a [`change_line`] of the pair, in row order.
fn tree_changes(docs: [&Arc<Doc>; 2], diff: &TreeDiff, rows: &[TreeRow]) -> Vec<TreeChange> {
    let row_of =
        [Side::Base, Side::Working].map(|side| rows_by_line(docs[side.index()], rows, side));
    let mut changes: Vec<TreeChange> = diff
        .pairs
        .iter()
        .enumerate()
        .filter(|(_, pair)| matches!(pair.change, Change::Added | Change::Removed | Change::Value))
        .filter_map(|(index, pair)| {
            let heads = [pair.base, pair.working]
                .into_iter()
                .zip(docs)
                .map(|(id, doc)| change_line(doc, id));
            let row = heads
                .zip(&row_of)
                .filter_map(|(line, rows)| *rows.get(line? as usize)?)
                .min()?;
            Some(TreeChange { row, pair: index })
        })
        .collect();
    changes.sort_by_key(|change| change.row);
    changes
}

/// The runs of `rows` that fold, in row order, as [`Fold`] sets the rule out,
/// with the count of the nodes of `diff` that start in each.
///
/// A row that holds one of `changes` counts as a changed row, so a change
/// whose head line stands apart from its tint, as a value below its key
/// behind comments, stays out of a fold.
fn fold_runs(
    docs: [&Arc<Doc>; 2],
    diff: &TreeDiff,
    rows: &[TreeRow],
    changes: &[TreeChange],
) -> Vec<Fold> {
    let edges = inside_edges(docs, diff);
    let mut changed: Vec<bool> = rows.iter().map(|row| row.kind != RowKind::Same).collect();
    for change in changes {
        changed[change.row] = true;
    }
    let foldable = |index: usize| {
        let [Some(base), Some(working)] = rows[index].lines else {
            return false;
        };
        let beside = index.saturating_sub(1)..(index + 2).min(rows.len());
        !edges[0][base as usize] && !edges[1][working as usize] && !changed[beside].contains(&true)
    };

    let mut runs: Vec<Range<usize>> = Vec::new();
    for index in (0..rows.len()).filter(|&index| foldable(index)) {
        match runs.last_mut() {
            Some(run) if run.end == index => run.end += 1,
            _ => runs.push(index..index + 1),
        }
    }
    runs.retain(|run| run.len() >= FOLD_MIN_ROWS);

    let heads = fold_heads(docs[0], diff, rows, &runs);
    runs.into_iter()
        .zip(heads)
        .map(|(rows, (count, keyed))| Fold { rows, count, keyed })
        .collect()
}

/// Whether each line of each side of `docs`, by its number from 1, opens or
/// closes a node of a [`Change::Inside`] pair of `diff`, as the line its
/// entry starts on or the line its value ends on.
fn inside_edges(docs: [&Arc<Doc>; 2], diff: &TreeDiff) -> [Vec<bool>; 2] {
    let mut edges = docs.map(|doc| vec![false; doc.line_count() as usize + 1]);
    let inside = diff
        .pairs
        .iter()
        .filter(|pair| pair.change == Change::Inside);
    for pair in inside {
        for (side, id) in [pair.base, pair.working].into_iter().enumerate() {
            let doc = docs[side];
            let Some(node) = written(doc, id) else {
                continue;
            };
            let opens = doc.position(node.marked_span().start).0;
            let closes = *lines_of(doc, &node.span()).end();
            for line in [opens, closes] {
                if let Some(edge) = edges[side].get_mut(line as usize) {
                    *edge = true;
                }
            }
        }
    }
    edges
}

/// For each of `runs` of `rows`, the count of the nodes of `diff` that start
/// on its lines of `base` outside every other node counted there, and whether
/// each counted node has a key.
///
/// A fold's rows each show a line of both sides, so the base's head lines
/// place every node that starts in one.
fn fold_heads(
    base: &Arc<Doc>,
    diff: &TreeDiff,
    rows: &[TreeRow],
    runs: &[Range<usize>],
) -> Vec<(usize, bool)> {
    let row_of = rows_by_line(base, rows, Side::Base);
    let mut heads = vec![(0, true); runs.len()];
    // The pairs stand in display order, each container before what it holds,
    // so a node inside a counted one comes before any node past its end.
    let mut outer: Option<(usize, Range<usize>)> = None;
    let nodes = diff
        .pairs
        .iter()
        .filter_map(|pair| written(base, pair.base));
    for node in nodes {
        let start = node.marked_span().start;
        let Some(row) = row_of
            .get(base.position(start).0 as usize)
            .copied()
            .flatten()
        else {
            continue;
        };
        let at = runs.partition_point(|run| run.end <= row);
        let held = outer
            .as_ref()
            .is_some_and(|(fold, span)| *fold == at && span.contains(&start));
        if held || !runs.get(at).is_some_and(|run| run.contains(&row)) {
            continue;
        }

        let (count, keyed) = &mut heads[at];
        *count += 1;
        *keyed &= node.key_span().is_some();
        outer = Some((at, node.span()));
    }
    heads
        .into_iter()
        .map(|(count, keyed)| (count, count > 0 && keyed))
        .collect()
}

/// For each side of `docs`, the last pair of `diff` whose node on that side
/// starts its entry on each line, by the line's number from 1, as
/// [`TreeSides`] keeps them.
fn line_heads(docs: [&Arc<Doc>; 2], diff: &TreeDiff) -> [Vec<Option<usize>>; 2] {
    let mut heads = docs.map(|doc| vec![None; doc.line_count() as usize + 1]);
    for (index, pair) in diff.pairs.iter().enumerate() {
        for (side, id) in [pair.base, pair.working].into_iter().enumerate() {
            let line = head_line(docs[side], id);
            if let Some(head) = line.and_then(|line| heads[side].get_mut(line as usize)) {
                *head = Some(index);
            }
        }
    }
    heads
}

/// The row that shows each line of `doc`, the text of `side`, by the line's
/// number from 1.
fn rows_by_line(doc: &Doc, rows: &[TreeRow], side: Side) -> Vec<Option<usize>> {
    let mut row_of = vec![None; doc.line_count() as usize + 1];
    for (index, row) in rows.iter().enumerate() {
        if let Some(line) = row.lines[side.index()] {
            row_of[line as usize] = Some(index);
        }
    }
    row_of
}

/// The lines of `doc` that `bytes` stand on, from its first byte's to its
/// last's.
fn lines_of(doc: &Doc, bytes: &Range<usize>) -> RangeInclusive<u32> {
    let last = bytes.end.saturating_sub(1).max(bytes.start);
    doc.position(bytes.start).0..=doc.position(last).0
}

#[cfg(test)]
mod tests {
    use super::{
        DataDiffBody, DataDiffState, DiffJob, Fold, RowKind, Shown, Side, StripMark, TreeChange,
        TreeRow, TreeSides,
    };
    use crate::{
        buffer::BufferId,
        data_yaml,
        host::{FakeFs, FakeGit},
        table::{self, SourceFormat},
        test_fixture::table::{SALES_HEAD, SALES_WORK, SETTINGS_HEAD, SETTINGS_WORK},
    };
    use std::{ops::Range, path::PathBuf, sync::Arc};
    use stoat_language::LanguageRegistry;
    use stoat_text::Rope;

    /// The Structured Diff of `head` and `work`, two JSON texts of one file.
    fn json_sides(head: &str, work: &str) -> TreeSides {
        sides_in(SourceFormat::Json, head, work)
    }

    /// The Structured Diff of `head` and `work`, two texts of one file in
    /// `format`.
    fn sides_in(format: SourceFormat, head: &str, work: &str) -> TreeSides {
        let yaml = data_yaml::grammar(&LanguageRegistry::deferred());
        let read = |text: &str| {
            table::read_doc("settings", Arc::from(text), format, yaml.as_deref())
                .expect("the text reads")
        };
        TreeSides::new(read(head), read(work))
    }

    /// A JSON record with a key per value, from `a`, on a line each.
    fn record(values: &[u32]) -> String {
        let fields: Vec<String> = values
            .iter()
            .zip('a'..)
            .map(|(value, key)| format!("  \"{key}\": {value}"))
            .collect();
        format!("{{\n{}\n}}\n", fields.join(",\n"))
    }

    /// The indexes of the rows of `sides` of `kind`.
    fn rows_of(sides: &TreeSides, kind: RowKind) -> Vec<usize> {
        let rows = sides.rows.iter().enumerate();
        rows.filter(|(_, row)| row.kind == kind)
            .map(|(index, _)| index)
            .collect()
    }

    /// The bytes of the last comma on line `line`, from 1, of `text`.
    fn last_comma(text: &str, line: usize) -> Range<usize> {
        let start: usize = text
            .split_inclusive('\n')
            .take(line - 1)
            .map(str::len)
            .sum();
        let shown = text[start..].lines().next().expect("the line");
        let at = start + shown.rfind(',').expect("a comma on the line");
        at..at + 1
    }

    /// A row of `kind` that shows `lines` and tints the bytes of each side's
    /// `(start, end)` spans in `tints`.
    fn row(lines: [Option<u32>; 2], kind: RowKind, tints: [&[(usize, usize)]; 2]) -> TreeRow {
        let tints = tints.map(|spans| spans.iter().map(|&(start, end)| start..end).collect());
        TreeRow { lines, kind, tints }
    }

    /// A row of [`RowKind::Same`] that shows `lines` and tints nothing.
    fn same(lines: [Option<u32>; 2]) -> TreeRow {
        row(lines, RowKind::Same, [&[], &[]])
    }

    /// A read of the file at `path` in the repository at `/repo`, as `format`,
    /// whose HEAD holds `head` and whose buffer holds `work`.
    fn job(path: &str, head: &str, work: &str, format: SourceFormat) -> DiffJob {
        let git = FakeGit::new();
        git.add_repo("/repo").modified(path, head, work);
        let path = PathBuf::from("/repo").join(path);
        DiffJob {
            fs: Arc::new(FakeFs::new()),
            git: Arc::new(git),
            git_root: PathBuf::from("/repo"),
            name: path
                .file_name()
                .expect("a file name")
                .to_string_lossy()
                .into_owned(),
            path,
            base: None,
            working: Rope::from(work),
            format,
            yaml: None,
        }
    }

    /// A data diff whose first read landed `sides` as its body.
    fn landed(sides: TreeSides) -> DataDiffState {
        let mut state =
            DataDiffState::new(BufferId::new(0), String::new(), SourceFormat::Json, None);
        state.land(DataDiffBody::Tree(sides));
        state
    }

    /// The side and the path of the node the cursor stands for on each of the
    /// shown entries `at` of `state`.
    fn paths<const N: usize>(
        state: &mut DataDiffState,
        at: [usize; N],
    ) -> [Option<(Side, String)>; N] {
        at.map(|at| {
            state.cursor_to(Some(at), None);
            let DataDiffBody::Tree(sides) = &state.body else {
                return None;
            };
            let (side, id) = state.cursor_node()?;
            let doc = [&sides.base, &sides.working][side.index()];
            Some((side, doc.get(id)?.path()))
        })
    }

    /// The working byte Enter lands on from each of the shown entries `at` of
    /// `state`.
    fn offsets<const N: usize>(state: &mut DataDiffState, at: [usize; N]) -> [Option<usize>; N] {
        at.map(|at| {
            state.cursor_to(Some(at), None);
            state.working_offset()
        })
    }

    #[test]
    fn rows_align_the_board_s_settings() {
        let sides = json_sides(SETTINGS_HEAD, SETTINGS_WORK);
        let lines: Vec<[Option<u32>; 2]> = sides.rows.iter().map(|row| row.lines).collect();
        let kinds = [RowKind::Tinted, RowKind::Added, RowKind::Removed];

        let mut aligned: Vec<[Option<u32>; 2]> =
            (1..=14).map(|line| [Some(line), Some(line)]).collect();
        aligned.extend([
            [Some(15), None],
            [None, Some(15)],
            [Some(16), Some(16)],
            [Some(17), Some(17)],
            [Some(18), Some(18)],
            [None, Some(19)],
            [Some(19), Some(20)],
            [Some(20), None],
            [Some(21), Some(21)],
        ]);
        assert_eq!(
            (lines, kinds.map(|kind| rows_of(&sides, kind))),
            (aligned, [vec![3, 13, 18, 20], vec![15, 19], vec![14, 21]]),
        );
    }

    #[test]
    fn a_moved_comma_is_a_tint_and_no_change() {
        let sides = json_sides(SETTINGS_HEAD, SETTINGS_WORK);
        let change = |row, pair| TreeChange { row, pair };
        assert_eq!(
            (
                sides.rows[18].tints.clone(),
                sides.rows[20].tints.clone(),
                sides.changes
            ),
            (
                [Vec::new(), vec![last_comma(SETTINGS_WORK, 18)]],
                [vec![last_comma(SETTINGS_HEAD, 19)], Vec::new()],
                vec![
                    change(3, 3),
                    change(13, 14),
                    change(14, 16),
                    change(15, 17),
                    change(19, 20),
                    change(21, 21),
                ],
            ),
        );
    }

    #[test]
    fn an_inline_added_entry_tints_its_span() {
        let diffed = |work: &str| {
            let sides = json_sides("{\n  \"a\": 1\n}\n", work);
            (sides.rows, sides.changes)
        };
        let shared = |tints: &[(usize, usize)], pair| {
            let rows = vec![
                same([Some(1), Some(1)]),
                row([Some(2), Some(2)], RowKind::Tinted, [&[], tints]),
                same([Some(3), Some(3)]),
            ];
            (rows, vec![TreeChange { row: 1, pair }])
        };
        assert_eq!(
            [
                diffed("{\n  \"a\": 1, \"b\": 2\n}\n"),
                diffed("{\n  \"b\": 2, \"a\": 1\n}\n"),
            ],
            [shared(&[(10, 11), (12, 18)], 2), shared(&[(4, 11)], 1)],
        );
    }

    /// An item that goes and one that comes, the first key of an item, and an
    /// item of a list in a list.
    #[test]
    fn a_yaml_entry_behind_a_dash_owns_its_line() {
        let rows = |head, work| sides_in(SourceFormat::Yaml, head, work).rows;
        let removed = |line| row([Some(line), None], RowKind::Removed, [&[], &[]]);
        let added = |line| row([None, Some(line)], RowKind::Added, [&[], &[]]);
        assert_eq!(
            [
                rows("- id: 1\n  v: 1\n- id: 2\n", "- id: 2\n- id: 3\n"),
                rows("- 0\n- a: 1\n  b: 2\n", "- 0\n- c: 1\n  b: 2\n"),
                rows("- - id: 1\n  - id: 2\n", "- - id: 2\n"),
            ],
            [
                vec![removed(1), removed(2), same([Some(3), Some(1)]), added(2)],
                vec![
                    same([Some(1), Some(1)]),
                    removed(2),
                    added(2),
                    same([Some(3), Some(3)]),
                ],
                vec![removed(1), same([Some(2), Some(1)])],
            ],
        );
    }

    /// A tagged value, a block below its anchor, an explicit key, and a
    /// document.
    #[test]
    fn a_yaml_entry_owns_the_lines_of_its_marks() {
        for (head, entry) in [
            ("- !t 1\n", "- !t 2\n"),
            ("- id: 1\n", "- &x\n  id: 2\n"),
            ("a: 1\n", "? b\n: 2\n"),
            ("a: 1\n---\na: 2\n", "---\na: 3\n"),
        ] {
            let work = format!("{head}{entry}");
            let sides = sides_in(SourceFormat::Yaml, head, &work);
            let changes: Vec<usize> = sides.changes.iter().map(|change| change.row).collect();

            let kept = head.lines().count();
            let rows: Vec<TreeRow> = (1..=work.lines().count() as u32)
                .map(|line| match line as usize <= kept {
                    true => same([Some(line), Some(line)]),
                    false => row([None, Some(line)], RowKind::Added, [&[], &[]]),
                })
                .collect();
            assert_eq!((sides.rows, changes), (rows, vec![kept]), "{entry}");
        }
    }

    #[test]
    fn a_reflowed_value_keeps_later_rows_aligned() {
        let head = "{\n  \"a\": [1, 2, 3],\n  \"b\": true\n}\n";
        let work = "{\n  \"a\": [1,\n    2,\n    3],\n  \"b\": true\n}\n";
        let sides = json_sides(head, work);
        assert_eq!(
            (sides.rows, sides.changes),
            (
                vec![
                    same([Some(1), Some(1)]),
                    same([Some(2), Some(2)]),
                    same([None, Some(3)]),
                    same([None, Some(4)]),
                    same([Some(3), Some(5)]),
                    same([Some(4), Some(6)]),
                ],
                Vec::new(),
            ),
        );
    }

    #[test]
    fn reordered_keys_tint_on_their_own_lines() {
        let head = "{\n  \"a\": 1,\n  \"b\": 2,\n  \"c\": 3\n}\n";
        let work = "{\n  \"b\": 20,\n  \"a\": 10,\n  \"c\": 3\n}\n";
        let sides = json_sides(head, work);
        assert_eq!(
            (sides.rows, sides.changes),
            (
                vec![
                    same([Some(1), Some(1)]),
                    row([Some(2), None], RowKind::Same, [&[(9, 10)], &[]]),
                    row(
                        [Some(3), Some(2)],
                        RowKind::Tinted,
                        [&[(19, 20)], &[(9, 11)]]
                    ),
                    row([None, Some(3)], RowKind::Same, [&[], &[(20, 22)]]),
                    same([Some(4), Some(4)]),
                    same([Some(5), Some(5)]),
                ],
                vec![
                    TreeChange { row: 1, pair: 2 },
                    TreeChange { row: 2, pair: 1 }
                ],
            ),
        );
    }

    #[test]
    fn a_value_over_several_lines_tints_each_line() {
        let sides = json_sides("{\n  \"x\": 1\n}\n", "{\n  \"x\": [\n\n    1\n  ]\n}\n");
        assert_eq!(
            (sides.rows, sides.changes),
            (
                vec![
                    same([Some(1), Some(1)]),
                    row(
                        [Some(2), Some(2)],
                        RowKind::Tinted,
                        [&[(9, 10)], &[(9, 10)]]
                    ),
                    same([Some(3), Some(3)]),
                    row([None, Some(4)], RowKind::Same, [&[], &[(12, 17)]]),
                    row([None, Some(5)], RowKind::Same, [&[], &[(18, 21)]]),
                    same([None, Some(6)]),
                ],
                vec![TreeChange { row: 1, pair: 1 }],
            ),
        );
    }

    /// The top entry of a mapping, of a list, of a list's first item, of a list
    /// in a list, and of an NDJSON file, each with a line below it that no
    /// entry owns.
    #[test]
    fn an_entry_keeps_its_row_when_the_one_above_it_goes_or_comes() {
        let (yaml, ndjson) = (SourceFormat::Yaml, SourceFormat::Ndjson);
        let lone = |lines, kind| row(lines, kind, [&[], &[]]);
        for (format, both, kept) in [
            (yaml, "a: 1\n# about c\nc: 1\n", "c: 1\n"),
            (yaml, "- id: 1\n#\n- id: 2\n", "- id: 2\n"),
            (yaml, "-\t{id: 1}\n#\n-\t{id: 2}\n", "-\t{id: 2}\n"),
            (yaml, "- !t {id: 1}\n#\n- !t {id: 2}\n", "- !t {id: 2}\n"),
            (yaml, "- a: 1\n  #\n  c: 1\n", "- c: 1\n"),
            (yaml, "- - id: 1\n  #\n  - id: 2\n", "- - id: 2\n"),
            (ndjson, "{\"id\": 1}\n\n{\"id\": 2}\n", "{\"id\": 2}\n"),
        ] {
            let rows = |head, work| sides_in(format, head, work).rows;
            assert_eq!(
                [rows(both, kept), rows(kept, both)],
                [
                    [
                        lone([Some(1), None], RowKind::Removed),
                        same([Some(2), None]),
                        same([Some(3), Some(1)]),
                    ],
                    [
                        lone([None, Some(1)], RowKind::Added),
                        same([None, Some(2)]),
                        same([Some(1), Some(3)]),
                    ],
                ],
                "{both}"
            );
        }
    }

    /// A key and a dash with a comment above them on one side, and a key with
    /// its entry behind it on one side.
    #[test]
    fn a_yaml_container_keeps_its_row_above_its_first_entry() {
        let rows = |head, work| sides_in(SourceFormat::Yaml, head, work).rows;
        let below = vec![
            same([Some(1), None]),
            same([Some(2), Some(1)]),
            same([Some(3), Some(2)]),
        ];
        assert_eq!(
            [
                rows("# about c\nc:\n  - 1\n", "c:\n  - 1\n"),
                rows("# about c\n-\n  c: 1\n", "-\n  c: 1\n"),
                rows("c: [1]\n", "c:\n  - 1\n"),
            ],
            [
                below.clone(),
                below,
                vec![same([Some(1), Some(1)]), same([None, Some(2)])],
            ],
        );
    }

    /// Each entry that a merge key copies in stands at its alias, and so does each
    /// entry of the value that an alias copies in. The originals keep their lines.
    #[test]
    fn a_yaml_alias_stays_beside_the_entry_it_stands_for() {
        let rows = |head, work| sides_in(SourceFormat::Yaml, head, work).rows;
        assert_eq!(
            [
                rows(
                    "x: &x {a: 1, b: 2}\ny:\n  # both\n  <<: *x\n",
                    "x: &x {a: 1, b: 2}\ny:\n  a: 3\n  b: 4\n",
                ),
                rows("- &x\n  a: 1\n# about 2\n- a: 1\n", "- &x\n  a: 1\n- *x\n"),
                rows("x: &x\n  - 1\ny: *x\n", "x: &x\n  - 1\ny:\n  - 1\n"),
            ],
            [
                vec![
                    same([Some(1), Some(1)]),
                    same([Some(2), Some(2)]),
                    same([Some(3), None]),
                    row([Some(4), None], RowKind::Removed, [&[], &[]]),
                    row([None, Some(3)], RowKind::Same, [&[], &[(27, 28)]]),
                    row([None, Some(4)], RowKind::Same, [&[], &[(34, 35)]]),
                ],
                vec![
                    same([Some(1), Some(1)]),
                    same([Some(2), Some(2)]),
                    same([Some(3), None]),
                    same([Some(4), Some(3)]),
                ],
                vec![
                    same([Some(1), Some(1)]),
                    same([Some(2), Some(2)]),
                    same([Some(3), Some(3)]),
                    same([None, Some(4)]),
                ],
            ],
        );
    }

    /// A merge key takes over the entry above `b`, or the one below it, or stays below
    /// an entry of its own that comes in.
    #[test]
    fn a_yaml_merge_key_moves_no_entry_off_its_counterpart() {
        let rows = |head: &str, work: &str| {
            let text = |entries: &str| format!("x: &x {{a: 1}}\ny:\n{entries}");
            let (head, work) = (text(head), text(work));
            sides_in(SourceFormat::Yaml, &head, &work).rows.split_off(2)
        };
        let merge = row([None, Some(3)], RowKind::Added, [&[], &[]]);
        assert_eq!(
            [
                rows("  a: 1\n  b: 1\n", "  <<: *x\n  b: 1\n"),
                rows("  b: 1\n  a: 1\n", "  <<: *x\n  b: 1\n"),
                rows("  <<: *x\n", "  a: 1\n  <<: *x\n"),
            ],
            [
                vec![
                    merge.clone(),
                    same([Some(3), None]),
                    same([Some(4), Some(4)]),
                ],
                vec![merge, same([Some(3), Some(4)]), same([Some(4), None])],
                vec![same([None, Some(3)]), same([Some(3), Some(4)])],
            ],
        );
    }

    /// The value behind an alias and the one behind a merge key change with the
    /// anchored one.
    #[test]
    fn a_change_that_a_yaml_alias_brings_in_shows_at_the_alias() {
        let text = |v: u32| format!("x: &x\n  a: {v}\ny: *x\nz:\n  <<:\n    *x\n");
        let sides = sides_in(SourceFormat::Yaml, &text(1), &text(2));
        let tinted = |line, at| {
            let spans: &[(usize, usize)] = &[at];
            row([Some(line), Some(line)], RowKind::Tinted, [spans, spans])
        };
        assert_eq!(
            (
                sides.rows,
                sides
                    .changes
                    .iter()
                    .map(|change| change.row)
                    .collect::<Vec<_>>(),
            ),
            (
                vec![
                    same([Some(1), Some(1)]),
                    tinted(2, (11, 12)),
                    tinted(3, (16, 18)),
                    same([Some(4), Some(4)]),
                    same([Some(5), Some(5)]),
                    tinted(6, (32, 34)),
                ],
                vec![1, 2, 5],
            ),
        );
    }

    /// The counts of the added, removed, and changed entries between two YAML texts,
    /// and what each row tints on its base and on its working line.
    ///
    /// The line of an added or removed entry has no tint and is left out.
    fn yaml_marks(head: &str, work: &str) -> String {
        let sides = sides_in(SourceFormat::Yaml, head, work);
        let marks = sides.rows.iter().map(|row| {
            let tints = [(head, &row.tints[0]), (work, &row.tints[1])].map(|(text, spans)| {
                let parts: Vec<&str> = spans.iter().map(|span| &text[span.clone()]).collect();
                parts.join(" ")
            });
            tints.join(" | ")
        });
        let marks: Vec<String> = marks.filter(|mark| mark != " | ").collect();

        let diff = &sides.diff;
        let [added, removed, changed] = [diff.added, diff.removed, diff.changed];
        format!("+{added} -{removed} ~{changed}: {}", marks.join("; "))
    }

    /// `V` is 1 in the base and 2 in the working text. It counts where it is written
    /// and at each alias over it, and a line tints an alias once for all it brings in.
    #[test]
    fn a_yaml_merge_key_shows_each_change_where_it_comes_in() {
        for (text, marks) in [
            (
                "x: &x {a: V, b: V}\nm:\n  <<: *x\n",
                "+0 -0 ~4: 1 1 | 2 2; *x | *x",
            ),
            (
                "x: &x {a: V}\nz: &z {b: 1}\nm:\n  <<: *z\n  <<: *x\n",
                "+0 -0 ~2: 1 | 2; *x | *x",
            ),
            (
                "x: &x {a: V}\nz: &z {b: 1}\nm:\n  <<: [*z, *x]\n",
                "+0 -0 ~2: 1 | 2; *x | *x",
            ),
            (
                "v: &v V\nx: &x {a: *v}\nm:\n  <<: *x\n",
                "+0 -0 ~3: 1 | 2; *v | *v; *x | *x",
            ),
            ("z: &z {b: 1}\nm:\n  <<: [*z, {a: V}]\n", "+0 -0 ~1: 1 | 2"),
            (
                "m: &m\n  <<: {a: V}\nn: *m\no:\n  <<: *m\n",
                "+0 -0 ~3: 1 | 2; *m | *m; *m | *m",
            ),
        ] {
            let [head, work] = ["1", "2"].map(|value| text.replace('V', value));
            assert_eq!(yaml_marks(&head, &work), marks, "{text}");
        }
    }

    /// Of two records with one key the first one of the list counts, so a change of
    /// the order changes the value, and one of the value behind it does not.
    #[test]
    fn the_records_of_a_yaml_merge_key_pair_by_their_aliases() {
        let text = |v: u32, merge: &str| {
            format!("x: &x {{a: 1}}\nz: &z {{a: {v}, b: 1}}\nm:\n  <<: {merge}\n  c: 1\n")
        };
        let marks = |v, merge| yaml_marks(&text(2, "[*x, *z]"), &text(v, merge));
        assert_eq!(
            [
                marks(2, "[*z, *x]"),
                marks(3, "[*x, *z]"),
                marks(2, "[*z]"),
                marks(2, "[*x, {b: 1}, *z]"),
                marks(2, "*x"),
            ],
            [
                "+0 -0 ~1: *x , | *z ,",
                "+0 -0 ~1: 2 | 3",
                "+0 -1 ~1: *x, | *z",
                "+1 -0 ~0:  | {b: 1},",
                "+0 -1 ~1: [*x, *z] | *x",
            ],
        );
    }

    /// The entry of the mapping itself goes, and the one in the merge key's record
    /// takes its place.
    #[test]
    fn an_entry_of_a_yaml_merge_key_s_record_compares_with_one_beside_it() {
        assert_eq!(
            yaml_marks("m:\n  <<: {a: 2}\n  a: 1\n", "m:\n  <<: {a: 2}\n"),
            "+0 -0 ~1:  | 2; 1 | ",
        );
    }

    /// The last entry goes from the anchored record, or from the record that stands
    /// in place of the alias.
    #[test]
    fn a_separator_tints_at_a_yaml_anchor_when_it_goes_from_there() {
        let marks = |work| yaml_marks("x: &x {a: 1, b: 2}\ny: *x\n", work);
        assert_eq!(
            [
                marks("x: &x {a: 1}\ny: *x\n"),
                marks("x: &x {a: 1, b: 2}\ny: {a: 1}\n"),
            ],
            ["+0 -2 ~0: , b: 2 | ; *x | ", "+0 -1 ~0: *x | "],
        );
    }

    /// The copy that an alias reads as goes, and the anchored value keeps its
    /// lines unmarked and beside each other.
    #[test]
    fn a_yaml_alias_that_goes_leaves_its_anchor_alone() {
        let anchored = "- &x\n  id: 1\n  v: 1\n";
        let sides = sides_in(
            SourceFormat::Yaml,
            &format!("{anchored}- *x\n"),
            &format!("{anchored}- id: 3\n"),
        );
        assert_eq!(
            sides.rows,
            [
                same([Some(1), Some(1)]),
                same([Some(2), Some(2)]),
                same([Some(3), Some(3)]),
                row(
                    [Some(4), Some(4)],
                    RowKind::Tinted,
                    [&[(22, 24)], &[(26, 27)]]
                ),
            ],
        );
    }

    /// The second item merges another record and keeps its own `name`, also where the
    /// first one goes. A `<<` in quotes is a field like any other.
    #[test]
    fn yaml_items_pair_by_no_merge_key() {
        let text = |items: &str| {
            let anchors = "x: &x {name: d}\ny: &y {name: d, b: 1}\nz: &z {name: d, b: 2}\n";
            format!("{anchors}l:\n{items}")
        };
        let marks = |base, working| yaml_marks(&text(base), &text(working));
        let merging = "- {<<: *x, name: p}\n- {<<: *y, name: q}\n";
        assert_eq!(
            [
                marks(merging, "- {<<: *x, name: p}\n- {<<: *z, name: q}\n"),
                marks(merging, "- {<<: *z, name: q}\n"),
                marks(
                    "- {'<<': p, v: 1}\n- {'<<': q, v: 1}\n",
                    "- {'<<': q, v: 2}\n"
                ),
            ],
            ["+0 -0 ~2: *y | *z", "+0 -1 ~2: *y | *z", "+0 -1 ~1: 1 | 2"],
        );
    }

    /// A tag also comes, stays, and stands on no value.
    #[test]
    fn a_changed_yaml_tag_changes_its_value() {
        for (head, work, marks) in [
            ("a: !Ref A\n", "a: !Sub A\n", "+0 -0 ~1: !Ref A | !Sub A"),
            ("- !Ref A\n", "- !Sub A\n", "+0 -0 ~1: !Ref A | !Sub A"),
            (
                "a: !One\n  b: 1\n",
                "a: !Two\n  b: 1\n",
                "+0 -0 ~1: !One | !Two;   b: 1 |   b: 1",
            ),
            (
                "--- !One\na: 1\n",
                "--- !Two\na: 1\n",
                "+0 -0 ~1: !One | !Two; a: 1 | a: 1",
            ),
            ("a: 1\n", "a: !!str 1\n", "+0 -0 ~1: 1 | !!str 1"),
            ("a: !Ref A\n", "a: !Ref B\n", "+0 -0 ~1: A | B"),
            ("a: !One\n", "a: !Two\n", "+0 -0 ~1: !One | !Two"),
        ] {
            assert_eq!(yaml_marks(head, work), marks, "{work}");
        }
    }

    /// An alias reads the tag at its anchor, and a merge key brings in the entries of
    /// the anchored record without its tag. In the last two pairs of texts a value
    /// takes the place of the alias.
    #[test]
    fn a_yaml_alias_compares_by_the_tag_at_its_anchor() {
        for (head, work, marks) in [
            (
                "x: &x !One {a: 1}\ny: *x\nz:\n  <<: [*x]\n",
                "x: &x !Two {a: 1}\ny: *x\nz:\n  <<: [*x]\n",
                "+0 -0 ~2: !One {a: 1} | !Two {a: 1}; *x | *x",
            ),
            (
                "x: &x !One {a: 1}\ny: *x\n",
                "x: &x !One {a: 1}\ny: !One {a: 2}\n",
                "+0 -0 ~1: *x | 2",
            ),
            (
                "x: &x !One 1\ny: *x\n",
                "x: &x !One 1\ny: !One 2\n",
                "+0 -0 ~1: *x | !One 2",
            ),
        ] {
            assert_eq!(yaml_marks(head, work), marks, "{work}");
        }
    }

    /// Two items take their `id` from the record they merge, and one has its own.
    #[test]
    fn yaml_items_pair_by_a_key_that_a_merge_key_brings_in() {
        let text = |items: &str| format!("x: &x {{id: 1}}\ny: &y {{id: 2}}\nl:\n{items}");
        let sides = sides_in(
            SourceFormat::Yaml,
            &text("- <<: *x\n- <<: *y\n- id: 3\n"),
            &text("- <<: *y\n- id: 3\n"),
        );
        assert_eq!(
            sides.rows,
            [
                same([Some(1), Some(1)]),
                same([Some(2), Some(2)]),
                same([Some(3), Some(3)]),
                row([Some(4), None], RowKind::Removed, [&[], &[]]),
                same([Some(5), Some(4)]),
                same([Some(6), Some(5)]),
            ],
        );
    }

    #[test]
    fn a_value_below_its_key_aligns_on_the_key() {
        let head = "{\n  \"a\": 1,\n  \"b\": 2\n}\n";
        let work = "{\n  \"a\":\n    1,\n  \"b\": 2\n}\n";
        let sides = json_sides(head, work);
        assert_eq!(
            sides.rows,
            [
                same([Some(1), Some(1)]),
                same([Some(2), Some(2)]),
                same([None, Some(3)]),
                same([Some(3), Some(4)]),
                same([Some(4), Some(5)]),
            ],
        );
    }

    #[test]
    fn compute_matches_rows_on_the_key() {
        let job = job("data/sales.csv", SALES_HEAD, SALES_WORK, SourceFormat::Csv);
        let DataDiffBody::Table(sides) = job.run() else {
            panic!("the two versions read as tables");
        };
        let diff = &sides.diff;
        assert_eq!(
            (
                diff.key,
                diff.added,
                diff.removed,
                diff.changed_rows,
                diff.changed_cells
            ),
            (Some(0), 2, 2, 3, 4)
        );
    }

    #[test]
    fn compute_aligns_a_structured_file_s_lines() {
        let job = job(
            "config/settings.json",
            SETTINGS_HEAD,
            SETTINGS_WORK,
            SourceFormat::Json,
        );
        let DataDiffBody::Tree(sides) = job.run() else {
            panic!("the two versions read as trees");
        };
        let diff = &sides.diff;
        assert_eq!(
            (
                diff.added,
                diff.removed,
                diff.changed,
                sides.rows.len(),
                sides.changes.len()
            ),
            (2, 2, 2, 23, 6)
        );
    }

    #[test]
    fn six_unchanged_keys_fold_between_their_neighbors() {
        let sides = json_sides(SETTINGS_HEAD, SETTINGS_WORK);
        let fold = Fold {
            rows: 5..11,
            count: 6,
            keyed: true,
        };
        assert_eq!(sides.folds, [fold]);
    }

    #[test]
    fn a_run_of_two_rows_stays_open() {
        let head: Vec<u32> = (1..=12).collect();
        let mut work = head.clone();
        for at in [0, 5, 11] {
            work[at] += 100;
        }
        let sides = json_sides(&record(&head), &record(&work));
        let fold = Fold {
            rows: 8..11,
            count: 3,
            keyed: true,
        };
        assert_eq!(sides.folds, [fold]);
    }

    #[test]
    fn array_items_count_as_items() {
        let list = |last: u32| {
            format!("{{\n  \"a\": [\n    1,\n    2,\n    3,\n    4,\n    5,\n    {last}\n  ]\n}}\n")
        };
        let sides = json_sides(&list(6), &list(7));
        let fold = Fold {
            rows: 2..6,
            count: 4,
            keyed: false,
        };
        assert_eq!(sides.folds, [fold]);
    }

    #[test]
    fn each_fold_counts_the_outermost_nodes_that_start_in_it() {
        let text = |value: u32, list: &str| {
            let fields = format!(
                "    \"k1\": 1,\n    \"k2\": 2,\n    \"list\": {list},\n    \"k4\": 4,\n    \"k5\": 5,\n    \"k6\": 6\n"
            );
            format!(
                "{{\n  \"a\": {value},\n  \"z\": 0,\n  \"outer\": {{\n{fields}  }},\n  \"y\": 0,\n  \"b\": {value}\n}}\n"
            )
        };
        let reflowed = "[1,\n      2,\n      3]";
        let sides = json_sides(&text(1, "[1, 2, 3]"), &text(9, reflowed));
        let fold = |rows: Range<usize>, count: usize| Fold {
            rows,
            count,
            keyed: true,
        };
        assert_eq!(sides.folds, [fold(3..7, 1), fold(9..13, 3)]);
    }

    #[test]
    fn a_change_s_key_line_splits_the_run_around_it() {
        let text = |value: u32| {
            let comments = "    // note\n".repeat(5);
            format!(
                "{{\n  \"x\": 0,\n  \"y\": 0,\n  \"z\": 0,\n  \"w\": 0,\n  \"a\":\n{comments}    {value}\n}}\n"
            )
        };
        let sides = sides_in(SourceFormat::Jsonc, &text(1), &text(2));
        let keys = Fold {
            rows: 1..4,
            count: 3,
            keyed: true,
        };
        let comments = Fold {
            rows: 7..10,
            count: 0,
            keyed: false,
        };
        assert_eq!(sides.folds, [keys, comments]);
    }

    #[test]
    fn a_closing_line_on_either_side_stays_out_of_a_fold() {
        let text = |value: u32, notes: usize| {
            let notes = "    // note\n".repeat(notes);
            let fields = format!("    \"c\": {value},\n    \"d\": 2,\n    \"e\": 3\n{notes}");
            format!(
                "{{\n  \"x\": {value},\n  \"a\": {{\n{fields}  }},\n  \"b\": 1,\n  \"f\": 2,\n  \"g\": 3,\n  \"y\": {value}\n}}\n"
            )
        };
        let folds = |base_notes: usize, working_notes: usize| {
            let (head, work) = (text(1, base_notes), text(2, working_notes));
            sides_in(SourceFormat::Jsonc, &head, &work).folds
        };
        let fold = Fold {
            rows: 5..9,
            count: 1,
            keyed: true,
        };
        assert_eq!([folds(3, 4), folds(4, 3)], [[fold.clone()], [fold]]);
    }

    /// The run opens below the dash of one item and closes above the dash of
    /// the item with a change inside.
    #[test]
    fn a_yaml_item_folds_from_the_line_of_its_dash() {
        let text = |v: u32| {
            format!("- &a\n  v: {v}\n- &b\n  v: 1\n  w: 1\n- &c\n  v: 1\n- &d\n  w: 1\n  v: {v}\n")
        };
        let sides = sides_in(SourceFormat::Yaml, &text(1), &text(2));
        let fold = Fold {
            rows: 3..7,
            count: 3,
            keyed: false,
        };
        assert_eq!(sides.folds, [fold]);
    }

    /// The copy of the anchored `p` takes a change where the working text spells
    /// it out.
    #[test]
    fn a_change_inside_a_yaml_copy_splits_no_run_at_its_anchor() {
        let anchored = "x: &x\n  p:\n    a: 1\n    b: 1\n    c: 1\n  q: 1\nz: 1\n";
        let sides = sides_in(
            SourceFormat::Yaml,
            &format!("{anchored}y: *x\n"),
            &format!("{anchored}y:\n  p:\n    a: 2\n    b: 1\n    c: 1\n  q: 1\n"),
        );
        let fold = Fold {
            rows: 1..6,
            count: 2,
            keyed: true,
        };
        assert_eq!(sides.folds, [fold]);
    }

    /// The run holds two anchored entries and the alias that copies them.
    #[test]
    fn a_fold_counts_no_entry_that_a_yaml_alias_copies() {
        let text = |v: u32| format!("a: {v}\nx: &x\n  p: 1\n  q: 1\ny: *x\nz: 1\nb: {v}\n");
        let sides = sides_in(SourceFormat::Yaml, &text(1), &text(2));
        let fold = Fold {
            rows: 2..5,
            count: 3,
            keyed: true,
        };
        assert_eq!(sides.folds, [fold]);
    }

    #[test]
    fn a_fold_opens_until_the_next_read_lands() {
        let body = || DataDiffBody::Tree(json_sides(SETTINGS_HEAD, SETTINGS_WORK));
        let mut state =
            DataDiffState::new(BufferId::new(0), String::new(), SourceFormat::Json, None);
        state.land(body());
        let closed: Vec<Shown> = (0..5)
            .map(Shown::Row)
            .chain([Shown::Fold(0)])
            .chain((11..23).map(Shown::Row))
            .collect();
        let on_a_row = state.open_fold_at_cursor();

        state.cursor_to(Some(5), None);
        let on_the_fold = state.open_fold_at_cursor();
        let open = (state.shown().to_vec(), state.cursor);
        state.land(body());
        assert_eq!(
            (on_a_row, on_the_fold, open, state.shown()),
            (
                false,
                true,
                ((0..23).map(Shown::Row).collect(), (5, 0)),
                closed.as_slice()
            ),
        );
    }

    /// The strip marks each entry the body shows, so the closed fold takes one
    /// unchanged line, and a row with a tinted value or a tinted comma marks a
    /// change.
    #[test]
    fn the_settings_strip_marks_match_the_board() {
        let state = landed(json_sides(SETTINGS_HEAD, SETTINGS_WORK));
        let marks: Vec<StripMark> = (0..18)
            .map(|entry| match entry {
                3 | 8 | 13 | 15 => StripMark::Changed,
                9 | 16 => StripMark::Removed,
                10 | 14 => StripMark::Added,
                _ => StripMark::Same,
            })
            .collect();
        assert_eq!(state.strip_marks(), marks);
    }

    /// The root's opening line, a changed key, the closed fold, the editor's
    /// closing bracket, a whole panel on a line, the removed panel, an added
    /// key, and the closing bracket of the keys, a line lower on the working
    /// side.
    #[test]
    fn the_cursor_stands_for_the_node_of_its_line() {
        let mut state = landed(json_sides(SETTINGS_HEAD, SETTINGS_WORK));
        let at = |side: Side, path: &str| Some((side, path.to_string()));
        assert_eq!(
            paths(&mut state, [0, 3, 5, 6, 8, 9, 14, 15]),
            [
                at(Side::Working, "$"),
                at(Side::Working, "$.editor.line_numbers"),
                at(Side::Working, "$.editor.scrolloff"),
                at(Side::Working, "$.editor"),
                at(Side::Working, "$.panels[0].shadow"),
                at(Side::Base, "$.panels[1]"),
                at(Side::Working, "$.keys.`space.J`"),
                at(Side::Working, "$.keys"),
            ],
        );
    }

    /// The fields of a removed record pair with nothing, so a line of one
    /// stands for the field that starts on it.
    #[test]
    fn a_line_inside_a_removed_entry_stands_for_its_field() {
        let head = "{\n  \"a\": 1,\n  \"b\": {\n    \"c\": 2,\n    \"d\": 3\n  }\n}\n";
        let mut state = landed(json_sides(head, "{\n  \"a\": 1\n}\n"));
        assert_eq!(
            paths(&mut state, [3]),
            [Some((Side::Base, "$.b.c".to_string()))]
        );
    }

    /// The last line of a text without a closing bracket stands for the last
    /// node that starts on it, as any line does.
    #[test]
    fn the_last_line_stands_for_its_last_entry() {
        let text = |b: u32| format!("{{\"a\": 1}}\n{{\"a\": 2, \"b\": {b}}}\n");
        let mut state = landed(sides_in(SourceFormat::Ndjson, &text(3), &text(4)));
        assert_eq!(
            paths(&mut state, [1]),
            [Some((Side::Working, "$[1].b".to_string()))]
        );
    }

    /// An anchored record and its entry, an alias, and a mapping with a merge
    /// key.
    #[test]
    fn a_yaml_line_stands_for_the_entry_written_on_it() {
        let text = |v: u32| format!("x: &x\n  a: {v}\ny: *x\nz:\n  <<: *x\n");
        let mut state = landed(sides_in(SourceFormat::Yaml, &text(1), &text(2)));
        let at = |path: &str| Some((Side::Working, path.to_string()));
        assert_eq!(
            paths(&mut state, [0, 1, 2, 3, 4]),
            [at("$.x"), at("$.x.a"), at("$.y"), at("$.z"), at("$.z.`<<`")],
        );
    }

    /// A changed value, the editor's closing bracket, the removed panel, and
    /// the removed key above the root's closing bracket.
    #[test]
    fn enter_lands_on_the_value_or_on_the_line_below_a_dropped_entry() {
        let mut state = landed(json_sides(SETTINGS_HEAD, SETTINGS_WORK));
        let at = |text: &str| SETTINGS_WORK.find(text);
        assert_eq!(
            offsets(&mut state, [3, 6, 9, 16]),
            [
                at("\"relative\""),
                at("{\n    \"line_numbers\""),
                at("    { \"role\": \"popout\""),
                SETTINGS_WORK.rfind('}'),
            ],
        );
    }

    /// An item and the closing bracket of a list the working text writes on
    /// one line, which take base lines of their own.
    #[test]
    fn a_base_line_lands_on_its_pair_s_working_value() {
        let head = "{\n  \"a\": [\n    1,\n    2\n  ],\n  \"b\": 0\n}\n";
        let work = "{\n  \"a\": [1, 2],\n  \"b\": 0\n}\n";
        let mut state = landed(json_sides(head, work));
        assert_eq!(
            offsets(&mut state, [3, 4]),
            [work.find("2]"), work.find('[')]
        );
    }

    #[test]
    fn a_dropped_last_entry_lands_on_the_working_text_s_end() {
        let work = "{\"a\": 1}\n";
        let head = format!("{work}{{\"a\": 2}}\n");
        let mut state = landed(sides_in(SourceFormat::Ndjson, &head, work));
        assert_eq!(offsets(&mut state, [1]), [Some(work.len())]);
    }
}
