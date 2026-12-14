//! The diff of a data file in Data View, drawn as the file's own shape rather
//! than as lines of text.
//!
//! A csv or tsv file diffs as two grids, its base on the left and its working
//! text on the right, with rows paired on a key column. The state holds both
//! versions as documents and the diff of the two, read on the pool, so a pane
//! that shows the diff paints from it without reading the file again.

use crate::{
    app::Stoat,
    buffer::BufferId,
    data_yaml,
    host::GitHost,
    lsp::pending::Pending,
    pane::{PaneId, View},
    table::{self, SourceFormat},
    view_lifecycle,
    workspace::{
        Workspace,
        diff::{self, DiffBase},
    },
};
use ratatui::layout::Rect;
use slotmap::new_key_type;
use std::{path::PathBuf, sync::Arc};
use stoat_kit::{
    diff::table::{self as table_diff, DiffColumn, RowPair, TableDiff},
    doc::Doc,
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
    /// the key column, then a space and [`TOUCHED_MARK`] on a touched one.
    pub widths: Vec<u16>,
    /// The row pairs that change, as indexes into the diff's
    /// [`TableDiff::rows`] in row order.
    ///
    /// A pair changes where a cell differs or where one version lacks its
    /// row.
    pub changes: Vec<usize>,
}

/// One of the two versions a Table Diff shows side by side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// The version the diff measures against, drawn on the left.
    Base,
    /// The buffer's text, drawn on the right.
    Working,
}

/// How a Table Diff's row pair changes, which sets the color and the length of
/// the pair's line on the diff's minimap strip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StripMark {
    /// A pair whose two records hold the same cells.
    Same,
    /// A pair with a cell that differs between its records.
    Changed,
    /// A pair whose row only the working text holds.
    Added,
    /// A pair whose row only the base holds.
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
}

/// A data diff a pane shows, over the view it covers.
///
/// It keeps the view it covered, a file's table, so closing the diff shows
/// that table again with its query and its cursor. The body re-reads when the
/// buffer's text, the workspace's diff base, or the file's pair moves.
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
    /// body's [`TableDiff::rows`] and [`TableDiff::columns`].
    pub cursor: (usize, usize),
    /// The first row pair the body shows.
    pub scroll: usize,
    /// The count of row pairs the body showed at its last paint.
    pub viewport: u16,
    /// The minimap strip the most recent paint reserved at the pane's right
    /// edge, or `None` where no per-pane strip shows.
    pub minimap_rect: Option<Rect>,
    /// A count raised each time a read lands, which tells the minimap strip
    /// that the pairs it shows may have moved.
    pub rows_version: u64,
    /// The buffer version, the workspace's diff epoch, and the version of the
    /// file's pair base that the last read started at.
    ran: Option<(u64, u64, Option<u64>)>,
    pending: Pending<DataDiffBody>,
}

/// What one read of a Table Diff takes onto the pool.
struct DiffJob {
    git: Arc<dyn GitHost>,
    git_root: PathBuf,
    path: PathBuf,
    base: Option<DiffBase>,
    name: String,
    working: Rope,
    format: SourceFormat,
    yaml: Option<Arc<Language>>,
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

    /// The width of each column, as [`Self::widths`] holds them.
    fn measure(&self) -> Vec<u16> {
        let mark = |shown: bool, mark: &str| match shown {
            true => 1 + mark.chars().count(),
            false => 0,
        };
        self.diff
            .columns
            .iter()
            .enumerate()
            .map(|(index, column)| {
                let header = column.name.chars().count()
                    + mark(self.diff.key == Some(index), KEY_TAG)
                    + mark(column.touched, TOUCHED_MARK);
                let widest = self
                    .diff
                    .rows
                    .iter()
                    .take(table::WIDTH_SAMPLE)
                    .flat_map(|pair| {
                        [Side::Base, Side::Working]
                            .map(|side| self.cell(side, pair, column).chars().count())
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
            viewport: 0,
            minimap_rect: None,
            rows_version: 0,
            ran: None,
            pending: Pending::default(),
        }
    }

    /// The count of row pairs the body holds, 0 until a read lands.
    pub fn row_count(&self) -> usize {
        match &self.body {
            DataDiffBody::Table(sides) => sides.diff.rows.len(),
            DataDiffBody::Pending | DataDiffBody::Failed(_) => 0,
        }
    }

    /// The count of columns the body holds, 0 until a read lands.
    pub fn column_count(&self) -> usize {
        match &self.body {
            DataDiffBody::Table(sides) => sides.diff.columns.len(),
            DataDiffBody::Pending | DataDiffBody::Failed(_) => 0,
        }
    }

    /// The row pairs that change, as [`TableSides::changes`] holds them, and
    /// none until a read lands.
    pub fn changes(&self) -> &[usize] {
        match &self.body {
            DataDiffBody::Table(sides) => &sides.changes,
            DataDiffBody::Pending | DataDiffBody::Failed(_) => &[],
        }
    }

    /// The cursor pair's place among [`Self::changes`], counted from 0, or
    /// [`None`] for a cursor on a pair that does not change.
    pub fn change_at(&self) -> Option<usize> {
        self.changes().binary_search(&self.cursor.0).ok()
    }

    /// The working record and field under the cursor, as indexes into the
    /// working version's records and their fields.
    ///
    /// A pair the working text drops has no record there, so it answers the
    /// record of the nearest pair below it that has one, else the working
    /// text's last record. A column the working text drops answers the first
    /// field. Answers [`None`] until a read lands, and for a working text with
    /// no records.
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

    /// How each row pair changes, in row order, as the diff's minimap strip
    /// draws the pairs.
    ///
    /// Empty until a read lands, and for a read that could not diff the file.
    pub fn strip_marks(&self) -> Vec<StripMark> {
        let DataDiffBody::Table(sides) = &self.body else {
            return Vec::new();
        };
        sides
            .diff
            .rows
            .iter()
            .map(|pair| match (pair.base, pair.working) {
                (_, None) => StripMark::Removed,
                (None, _) => StripMark::Added,
                _ if !pair.changed.is_empty() => StripMark::Changed,
                _ => StripMark::Same,
            })
            .collect()
    }

    /// The window of row pairs the minimap strip's thumb covers, the first
    /// pair the body shows and the count of pairs it has room for.
    pub fn strip_window(&self) -> (f32, u32) {
        (self.scroll as f32, u32::from(self.viewport))
    }

    /// Put the cursor on the nearest change past its pair, or before it when
    /// `forward` is false, and scroll that pair into view.
    ///
    /// The cursor lands on the change's first changed column, and keeps its
    /// column on a pair one version lacks. Past the last change or before the
    /// first, the walk goes round to the change at the other end when `wrap`
    /// is set, and stays put when it is not.
    ///
    /// Answers whether the cursor landed on a change.
    pub fn walk(&mut self, forward: bool, wrap: bool) -> bool {
        let DataDiffBody::Table(sides) = &self.body else {
            return false;
        };
        let (changes, at) = (&sides.changes, self.cursor.0);
        let next = if forward {
            let past = changes.partition_point(|&pair| pair <= at);
            changes.get(past).or(changes.first().filter(|_| wrap))
        } else {
            let before = changes.partition_point(|&pair| pair < at);
            before
                .checked_sub(1)
                .and_then(|last| changes.get(last))
                .or(changes.last().filter(|_| wrap))
        };
        let Some(&pair) = next else {
            return false;
        };

        let column = sides
            .diff
            .rows
            .get(pair)
            .and_then(|pair| pair.changed.first().copied());
        self.cursor_to(Some(pair), column);
        true
    }

    /// Move the cursor `rows` row pairs and `columns` columns, a negative step
    /// up or left, and scroll its pair into view.
    ///
    /// A step past the first or last pair or column stops there.
    pub fn move_cursor(&mut self, rows: isize, columns: isize) {
        let (row, column) = self.cursor;
        self.cursor_to(
            Some(row.saturating_add_signed(rows)),
            Some(column.saturating_add_signed(columns)),
        );
    }

    /// Put the cursor on row pair `row` and column `column`, keeping its own
    /// pair or column where one is [`None`], and scroll its pair into view.
    ///
    /// A pair or column past the last stops on the last.
    pub fn cursor_to(&mut self, row: Option<usize>, column: Option<usize>) {
        self.cursor = (
            row.unwrap_or(self.cursor.0),
            column.unwrap_or(self.cursor.1),
        );
        self.clamp();
        self.follow();
    }

    /// Keep the cursor on a row pair and a column the body holds, and the
    /// scroll on a row pair.
    fn clamp(&mut self) {
        let last_row = self.row_count().saturating_sub(1);
        let last_column = self.column_count().saturating_sub(1);
        self.cursor = (self.cursor.0.min(last_row), self.cursor.1.min(last_column));
        self.scroll = self.scroll.min(last_row);
    }

    /// Scroll the body as little as keeps the cursor's pair among the
    /// [`Self::viewport`] pairs it shows, as the table grid scrolls.
    fn follow(&mut self) {
        self.scroll = table::fit_axis(self.cursor.0, self.scroll, self.row_count(), self.viewport);
    }
}

impl DiffJob {
    /// Read the base and the working text as documents of the file's format
    /// and diff them.
    ///
    /// The base is the text the workspace's base gives the file, as the text
    /// diff reads it, so a pair or a revision base diffs the same way here.
    fn run(self) -> DataDiffBody {
        let Some(text) =
            diff::resolve_base(&*self.git, &self.git_root, &self.path, self.base.as_ref())
        else {
            return DataDiffBody::Failed("no base to diff against".into());
        };

        let yaml = self.yaml.as_deref();
        let read = |text: Arc<str>| table::read_doc(&self.name, text, self.format, yaml);
        let base = read(Arc::from(text.base.as_str()));
        let working = read(Arc::from(self.working.to_string()));
        match (base, working) {
            (Ok(base), Ok(working)) => DataDiffBody::Table(TableSides::new(base, working)),
            (Err(error), _) | (_, Err(error)) => DataDiffBody::Failed(error.to_string()),
        }
    }
}

/// Close the data diff that pane `pane_id` shows and put back the view it
/// covered, answering whether the pane showed one.
///
/// A covered view that is gone leaves a scratch editor in the pane. A pane
/// that the diff widened over the tab returns to its place in the layout.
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
    if ws.panes.widened() == Some(pane_id) {
        ws.panes.unwiden();
    }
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
            state.body = body;
            state.rows_version += 1;
            state.clamp();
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

#[cfg(test)]
mod tests {
    use super::{DataDiffBody, DiffJob};
    use crate::{
        host::FakeGit,
        table::SourceFormat,
        test_fixture::table::{SALES_HEAD, SALES_WORK},
    };
    use std::{path::PathBuf, sync::Arc};
    use stoat_text::Rope;

    #[test]
    fn compute_matches_rows_on_the_key() {
        let git = FakeGit::new();
        git.add_repo("/repo")
            .modified("data/sales.csv", SALES_HEAD, SALES_WORK);
        let job = DiffJob {
            git: Arc::new(git),
            git_root: PathBuf::from("/repo"),
            path: PathBuf::from("/repo/data/sales.csv"),
            base: None,
            name: "sales.csv".to_string(),
            working: Rope::from(SALES_WORK),
            format: SourceFormat::Csv,
            yaml: None,
        };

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
}
