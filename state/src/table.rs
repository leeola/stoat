//! The state of a table view, which reads a data file's buffer as a document
//! or a relation of a DuckDB database, runs a query over it, and holds the
//! rows the run sends back.
//!
//! The grid of a file reads its buffer rather than the file, so it follows
//! unsaved edits. Reading a large file and running a query over it take a while, so
//! both go to the blocking pool, and the rows come back in batches that the
//! run loop takes in, as the code search streams its matches.

use crate::{
    alloc_trim,
    app::Stoat,
    buffer::{BufferId, SharedBuffer, TextBufferSnapshot},
    buffer_registry::{BufferRegistry, ReadOnly},
    cell_text, commit_picker,
    data_view::{self, DataKind, Presentation},
    data_yaml,
    diagnostics::{DiagnosticSet, PublishedSpan},
    display_map::{PreviewText, syntax_theme::SyntaxStyles},
    editor_state::{EditorId, EditorState},
    file_content,
    host::{
        Cancel, Database, DuckError, DuckHost, DuckRelation, FsHost, RelationInfo,
        duckdb::{RelationKind, types::DuckType},
    },
    input_view::InputView,
    kit_syntax,
    line_marks::{MarkLayer, NoteKind},
    lsp::{
        kit::{self, KIT_SOURCE},
        pending::Pending,
    },
    pane::{FocusTarget, PaneId, View},
    paths,
    picker::RowMetrics,
    structured::{self, SharedDoc, StructuredDocs},
    table::{
        catalog::{Catalog, CatalogKind, JoinSide},
        derived::{Drilled, ResultPane},
        detail::DetailRow,
        relation::RelationRef,
        report::RunReport,
        scan::{Scan, ScanLimits, ScanReport},
        skips::Skip,
        values::ValueCounts,
    },
    view_lifecycle,
    workspace::Workspace,
};
use lsp_types::Range as LspRange;
use ratatui::layout::{Position, Rect};
use slotmap::{SlotMap, new_key_type};
use std::{
    borrow::Cow,
    cell::{OnceCell, RefCell},
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Display,
    hash::{DefaultHasher, Hash, Hasher},
    io, iter, mem,
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};
use stoat_config::DataOpen;
use stoat_kit::{
    chip::{self, Chip, ChipKind, Layout, TestedPath},
    diag::{Code, Diagnostic, Severity},
    doc::{
        Doc, DocError, Form, Format, NodeId, NodeRef,
        csv::{self, CsvOptions},
        json::{self, Dialect},
        ron,
    },
    edit::{self, TextEdit},
    export::FileOutput,
    mutate::{self, WriteSet},
    plan::{self, IntoMode, Op, Plan, PlanSource, Regrouped},
    run::{self, Event, NoteKind as RunNoteKind, PendingInto, RunOptions, Summary},
    shape::{self, Column, TreeRoot, TreeRow},
    source::{
        self, Catalog as SourceCatalog, DocRelation, Relation, Row, SourceError, SourceName,
        SourceOption,
        stream::{StreamFormat, StreamRelation},
    },
    span::Span,
    style,
    syntax::{ast::StepKind, parser},
    value::{Kind, Scalar, Value},
};
use stoat_language::Language;
use stoat_scheduler::{Executor, Task};
use stoat_text::{Anchor, Bias, Point, Rope};
use tokio::sync::{
    Notify,
    mpsc::{self, UnboundedReceiver, UnboundedSender, error::TryRecvError},
};

mod aliases;
pub mod catalog;
pub mod derived;
pub mod detail;
pub mod export;
pub mod history;
mod hosted;
pub mod message;
pub mod relation;
pub mod report;
pub mod scan;
mod scoped;
mod skips;
mod streaming;
mod values;
pub mod write;
mod written;

/// The label a restored pane shows where a table stood that the restore cannot
/// bring back.
pub(crate) const TABLE_CLOSED: &str = "Table (closed)";

/// How many rows, from the first, a column's width measures.
pub const WIDTH_SAMPLE: usize = 200;

/// The narrowest a column draws, in cells.
pub(crate) const MIN_WIDTH: u16 = 3;

/// The widest a column draws, in cells.
pub const MAX_WIDTH: u16 = 40;

/// The most rows the Query Editor takes above the grid, or above the text it
/// is hosted over, past which its text scrolls.
pub const QUERY_ROWS_MAX: u32 = 8;

/// The fewest body rows the Query Editor leaves the grid, below which it gives
/// up its own rows first.
const BODY_ROWS_MIN: u16 = 3;

/// The px a pixel table's frame stands inside its Island, top, right, bottom,
/// then left, which the TableRaw board sets by `margin: 8px 6px 6px`.
pub const FRAME_MARGIN_PX: [u16; 4] = [8, 6, 6, 6];

/// The px of a pixel table's Query Editor pad over its first line and under its
/// last.
const QUERY_PAD_PX: u16 = 4;

/// The px of a pixel table's query line and of its body line, a row or a
/// detail row.
pub const ROW_PX: u16 = 18;

/// The px of a pixel table's chip strip.
const STRIP_PX: u16 = 24;

/// The px of the chip row of a query hosted over a file's text, which the
/// StructQueryFilter board sets by `height: 26px`.
const HOSTED_STRIP_PX: u16 = 26;

/// The px of the chip row of a hosted query while a scan is out, which the
/// JsonQueryLarge board sets by `height: 30px`.
const HOSTED_SCAN_STRIP_PX: u16 = 30;

/// The px between a hosted query's head and the text under it, which the
/// StructQueryFilter board sets by the text's `padding-top: 4px`.
pub const HOSTED_TEXT_PAD_PX: u16 = 4;

/// The px of the row under a hosted query's lines that says why its run was
/// refused, or what a `set` through an `at` or a `flatten` writes. The
/// StructQueryMutate board sets it by an 18 px line in a `padding: 4px 10px 6px
/// 40px`.
const NOTE_PX: u16 = 28;

/// The px between the top of a hosted query's note row and its line.
const NOTE_PAD_PX: u16 = 4;

/// The px of a pixel table's header row.
const HEADER_PX: u16 = 20;

/// The px of a pixel table's frame border and of the rule under its query, its
/// strip, and its header.
const RULE_PX: u16 = 1;

/// The px of a line of the join box that a catalog view's held join pick
/// shows under its grid.
pub const JOIN_LINE_PX: u16 = 15;

/// The px between two lines of the join box.
pub const JOIN_GAP_PX: u16 = 3;

/// The px the join box pads its lines with, above the first and under the
/// last, inside its 1 px ring.
pub const JOIN_PAD_PX: u16 = 4;

/// The px between the join box's ring and the frame's inner left, right, and
/// bottom, which the TableDb board sets by `margin: 0 6px 6px`.
pub const JOIN_MARGIN_PX: u16 = 6;

/// The rows a cell table's join box takes over the frame's bottom border, one
/// for each of its lines.
pub const JOIN_ROWS: u16 = 3;

/// How long the source and the query hold still before a run starts, so a
/// filter takes hold a moment after the last key rather than once per key.
pub const TABLE_RUN_DEBOUNCE: Duration = Duration::from_millis(150);

/// The [`ScanLimits::stream_bytes`] that the program runs with.
///
/// A streamed run needs a whole read after it, so a smaller text would be read
/// twice and gain nothing that a reader sees.
pub const STREAM_BYTES: usize = 50_000_000;

/// The records a table's tree walks, past which its last row counts the rest.
///
/// A record's tree rows are many, so a tree of every record of a large result
/// would cost far more than the grid's one row per record.
pub const TREE_RECORD_LIMIT: usize = 10_000;

/// The result rows, from the first, whose values the Column Menu counts, so
/// opening it on a large result reads a bounded part of it.
const MENU_DISTINCT_ROWS: usize = 10_000;

/// The name a table's query diagnostics go under in its own
/// [`TableState::diagnostics`], a key for that set and never a file.
pub const QUERY_DIAGNOSTICS_PATH: &str = "kit-query";

/// The file name of a workspace's own DuckDB database, which a table's query
/// reads by `schema.relation` once the file stands in the workspace root.
const WORKSPACE_DATABASE: &str = "stoat.duckdb";

/// The keys the Import Notice offers under its body, each with what it does.
///
/// The notice spells its keys out rather than reading the keymap, so a change
/// to the `Space T i` binding of [`write::import`] has to change it here too.
pub const NOTICE_KEYS: [(&str, &str); 2] = [("Space T i", "import as table"), ("Esc", "stay raw")];

/// A document a query's source read, by its file's path and the CSV delimiter
/// and header flag it was read with, `None` for a JSON, NDJSON, RON, or YAML
/// file.
///
/// The delimiter is `None` where no `delimiter` option gives one, since a CSV
/// file's own delimiter is known only once its text is read. A TSV file's is
/// then always a tab.
type DocKey = (PathBuf, Option<(Option<u8>, bool)>);

/// What tells one shape of the text that a query is hosted over from the next.
///
/// It holds the versions of the source and the query that the run read, the pages that
/// show, and whether the records that the run skipped show too. The last part is the scanned
/// bytes of a run that has not ended, with whether the reader stopped it, or `None` for the
/// shape of a run that has ended.
type ShapeKey = (u64, u64, u32, bool, Option<(u64, bool)>);

new_key_type! {
    /// Identifies a table view's [`TableState`] in
    /// [`Workspace::tables`](crate::workspace::Workspace::tables).
    pub struct TableId;
}

/// The text formats a table view reads, which a file's extension names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceFormat {
    Csv,
    Tsv,
    /// JSON, or the dialect that a modeline on the text's first line picks.
    Json,
    /// JSON with comments and trailing commas.
    Jsonc,
    /// JSON5, which also takes single quotes, unquoted keys, and the numbers
    /// JavaScript spells.
    Json5,
    /// One JSON value per line.
    Ndjson,
    /// RON, which writes Rust's structs, enums, tuples, and maps.
    Ron,
    /// YAML, whose aliases read as copies of their anchors' values.
    Yaml,
}

impl SourceFormat {
    /// The formats [`Self::structured`] answers true for, in declaration
    /// order.
    ///
    /// The status for a table with no tree words these, so a format joins it
    /// once it opens as a tree.
    const STRUCTURED: [SourceFormat; 6] = [
        SourceFormat::Json,
        SourceFormat::Jsonc,
        SourceFormat::Json5,
        SourceFormat::Ndjson,
        SourceFormat::Ron,
        SourceFormat::Yaml,
    ];

    /// The format's short name, such as `csv`.
    pub fn label(self) -> &'static str {
        match self {
            SourceFormat::Csv => "csv",
            SourceFormat::Tsv => "tsv",
            SourceFormat::Json => "json",
            SourceFormat::Jsonc => "jsonc",
            SourceFormat::Json5 => "json5",
            SourceFormat::Ndjson => "ndjson",
            SourceFormat::Ron => "ron",
            SourceFormat::Yaml => "yaml",
        }
    }

    /// Whether the format holds JSON, RON, or YAML records, which nest and
    /// need not share their keys, so a table of it opens as a tree.
    pub fn structured(self) -> bool {
        Self::STRUCTURED.contains(&self)
    }

    /// The formats whose tables open as a tree, in the words a status uses,
    /// such as `json, ron, or yaml`.
    ///
    /// Each JSON dialect and NDJSON reads as `json`, since the status tells
    /// which sources show a tree and not how each spells its records.
    pub fn structured_words() -> String {
        let mut words: Vec<&str> = Vec::new();
        for format in Self::STRUCTURED {
            let word = match format {
                SourceFormat::Jsonc | SourceFormat::Json5 | SourceFormat::Ndjson => "json",
                _ => format.label(),
            };
            if !words.contains(&word) {
                words.push(word);
            }
        }

        let Some((last, rest)) = words.split_last() else {
            return String::new();
        };
        match rest {
            [] => last.to_string(),
            [first] => format!("{first} or {last}"),
            _ => format!("{}, or {last}", rest.join(", ")),
        }
    }
}

/// Where a table view's rows come from, a data file's buffer or a relation of
/// a DuckDB database.
///
/// A file's table reads its buffer's text, so it follows unsaved edits and
/// runs again when the text changes. A database's table reads the database
/// as each run starts, and no buffer backs it, so it runs again for a query
/// edit or a run asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableSource {
    File {
        buffer: BufferId,
        format: SourceFormat,
    },
    /// The database at `path` and the relation the view reads, `None` for a
    /// database that held no table or view when it opened.
    Database {
        path: PathBuf,
        relation: Option<RelationRef>,
    },
}

impl TableSource {
    /// The buffer of a file's table, or `None` for a database's.
    pub fn buffer(&self) -> Option<BufferId> {
        match self {
            TableSource::File { buffer, .. } => Some(*buffer),
            TableSource::Database { .. } => None,
        }
    }

    /// The format of a file's table, or `None` for a database's.
    pub fn format(&self) -> Option<SourceFormat> {
        match self {
            TableSource::File { format, .. } => Some(*format),
            TableSource::Database { .. } => None,
        }
    }

    /// Whether the source holds JSON, RON, or YAML records, which nest, so a
    /// table of it opens as a tree. A database's relation is flat, so it never
    /// does.
    pub fn structured(&self) -> bool {
        self.format().is_some_and(SourceFormat::structured)
    }

    /// The frame of rows that each map to one record of the source, a file's
    /// raw frame or a relation's own.
    fn own_frame(&self) -> FrameKind {
        match self {
            TableSource::File { .. } => FrameKind::Raw,
            TableSource::Database { .. } => FrameKind::Duck,
        }
    }
}

/// Where a table view's grid draws in its pane, inside a frame one cell wide.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableRegions {
    /// The rows of the Query Editor, under the frame's top row.
    pub query: Rect,
    /// The row of the chip strip, between the query and the header, which a
    /// pane too short for both leaves to the query.
    pub chips: Rect,
    /// The row of the column names.
    pub header: Rect,
    /// The rows of records under the header.
    pub body: Rect,
    /// The cells of the row numbers at the left of the header and the body,
    /// where the columns start after.
    pub gutter: u16,
}

impl TableRegions {
    /// The band of the grid that screen cell `x`, `y` stands on.
    fn band(&self, x: u16, y: u16) -> Option<Band> {
        let at = Position::new(x, y);
        if self.chips.contains(at) {
            return Some(Band::Strip);
        }
        if self.header.contains(at) {
            return Some(Band::Header);
        }
        self.body
            .contains(at)
            .then(|| Band::Body(usize::from(y - self.body.y)))
    }
}

/// Where a table view stands in its pane at the boards' pixel sizes, on a
/// stoatty that draws it as one pixel surface.
///
/// The TableRaw board stacks the Query Editor, the chip strip, the header, and
/// the body rows at heights that are not whole cells, so none of them stands on
/// the cell grid. The box holds each region's top in physical px from the
/// top-left corner of [`Self::area`], with each board px scaled by
/// [`RowMetrics::px`].
///
/// See also:
/// - [`regions`] for the cell layout every other terminal keeps.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TableBox {
    pub metrics: RowMetrics,
    /// The cells the box lays out in, the pane's area, or the part of it after
    /// a catalog panel.
    pub area: Rect,
    /// The frame's left, top, width, and height in physical px from the area's
    /// top-left cell corner, its 1 px border included.
    ///
    /// A hosted head's frame is the whole head, which has no border.
    pub frame: [u32; 4],
    /// The query lines the Query Editor shows, which a pane too short for three
    /// body rows lowers first.
    pub query_lines: u16,
    /// The body rows whose whole height fits under the header.
    pub body_rows: u16,
    /// The px over the frame's inner bottom that the join box and its margin
    /// take from the body, 0 while the view holds no join pick.
    pub join_height: u32,
    /// The px of the row under a hosted query's lines that says why its last
    /// run was refused, or what a `set` through an `at` or a `flatten` writes,
    /// 0 while the head shows none and in a table view.
    ///
    /// The row stands inside the query box, so it pushes the box's lower pad,
    /// its rule, and the chip row down.
    pub note: u32,
    /// Whether the box is the head of a query hosted over a file's text, as
    /// [`Self::hosted`] lays it out.
    ///
    /// The StructQueryFilter board draws that head with no frame, no grid, and
    /// a gutter, a corner label, and a chip row of its own sizes, so each
    /// measure that differs from the TableRaw board's answers by this.
    pub hosted: bool,
    /// Whether the chip row of a hosted head closes with the
    /// [`TableState::scan`] of the run that is out.
    ///
    /// The JsonQueryLarge board draws that row taller, and its pieces further
    /// apart, than the StructQueryFilter board draws the row that closes with
    /// counts.
    pub scans: bool,
}

/// A row of a pixel table's scratch grid and where it draws in its
/// [`TableBox`], in physical px from the area's top.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlacedRow {
    /// The row in the grid of [`TableBox::scratch`].
    pub row: u16,
    /// The top of the row's box.
    pub top: u32,
    pub height: u32,
    /// The top of the row's text line, which a box taller than a line centers.
    pub line: u32,
}

/// The lines of a pixel body that show detail rows of the open row, counted
/// from the body's first line, `first` up to the line before `end`.
///
/// The block draws a pad above its first row and one under its last, then a
/// gap before the next row, and a pad draws only while its row shows, so a
/// block scrolled half out of view loses the pad on the side that left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DetailSpan {
    pub first: u16,
    pub end: u16,
    /// Whether the block's first detail row shows, at `first`.
    pub starts: bool,
    /// Whether the block's last detail row shows, on the line before `end`.
    pub ends: bool,
}

impl TableBox {
    /// The px a pixel grid's header and body rows lead with before their first
    /// column, where the rows' numbers stand.
    pub const LEAD_PX: u16 = 34;

    /// The px a pixel grid's column pads its text with at each side.
    pub const CELL_PAD_PX: u16 = 6;

    /// The px a detail block pads its rows with, above its first and under its
    /// last.
    pub const DETAIL_PAD_PX: u16 = 2;

    /// The px between a detail block's bottom and the row after it.
    pub const DETAIL_GAP_PX: u16 = 2;

    /// The box of a table drawn into `area` for a query of `query_lines` lines,
    /// under an Island whose sides stand `reach` physical px outside `area`,
    /// top, right, bottom, then left.
    ///
    /// The frame stands at the board's margins inside the Island. The Query
    /// Editor shows the query's lines, at least one and at most eight, and gives
    /// up lines while fewer than three body rows fit, down to one line.
    ///
    /// A `join` box stands over the frame's inner bottom, three lines in a ring
    /// with the margin under it, and the body gives up that height.
    pub fn of(
        metrics: RowMetrics,
        area: Rect,
        reach: [i32; 4],
        query_lines: u32,
        join: bool,
    ) -> TableBox {
        let margin = FRAME_MARGIN_PX.map(|px| i64::from(metrics.px(px)));
        let reach = reach.map(i64::from);
        let [cell_width, cell_height] = metrics.cell.map(i64::from);
        let px = |value: i64| u32::try_from(value.max(0)).unwrap_or(u32::MAX);

        let (left, top) = (px(margin[3] - reach[3]), px(margin[0] - reach[0]));
        let right = i64::from(area.width) * cell_width + reach[1] - margin[1];
        let bottom = i64::from(area.height) * cell_height + reach[2] - margin[2];
        let mut look = TableBox {
            metrics,
            area,
            frame: [
                left,
                top,
                px(right - i64::from(left)),
                px(bottom - i64::from(top)),
            ],
            query_lines: u16::try_from(query_lines.clamp(1, QUERY_ROWS_MAX)).unwrap_or(1),
            body_rows: 0,
            join_height: match join {
                true => {
                    let px = |board: u16| metrics.px(board);
                    3 * px(JOIN_LINE_PX)
                        + 2 * px(JOIN_GAP_PX)
                        + 2 * px(JOIN_PAD_PX)
                        + 2 * px(RULE_PX)
                        + px(JOIN_MARGIN_PX)
                },
                false => 0,
            },
            note: 0,
            hosted: false,
            scans: false,
        };

        look.body_rows = look.fitted_rows();
        while look.body_rows < BODY_ROWS_MIN && look.query_lines > 1 {
            look.query_lines -= 1;
            look.body_rows = look.fitted_rows();
        }
        look
    }

    /// The box of the head that a query of `query_lines` lines draws over a
    /// file's text in `area`, under an Island whose sides stand `reach`
    /// physical px outside `area`, top, right, bottom, then left.
    ///
    /// The head stands at the area's top with no frame and shows every line of
    /// the query, at least one and at most eight, [`head_height`] tall in all.
    /// It runs to the Island's right side, and from its left side or from the
    /// area's left where the Island stands outside it, so the query's numbers
    /// and chips line up with the head of a file that hosts no query. A head
    /// that is `noted` keeps a row under the lines, which says why the query was
    /// refused, or what a `set` through an `at` or a `flatten` writes. It keeps
    /// `message` board px between its chip row and the text for the block of
    /// [`TableState::head_message`], 0 without one. The chip row of a head that
    /// `scans` is taller, by [`Self::strip_px`].
    pub fn hosted(
        metrics: RowMetrics,
        area: Rect,
        reach: [i32; 4],
        query_lines: u32,
        noted: bool,
        message: u16,
        scans: bool,
    ) -> TableBox {
        let lines = query_lines.clamp(1, QUERY_ROWS_MAX);
        let left = u32::try_from(-i64::from(reach[3])).unwrap_or(0);
        let right = i64::from(area.width) * i64::from(metrics.cell[0]) + i64::from(reach[1]);
        let width = u32::try_from(right - i64::from(left)).unwrap_or(0);

        TableBox {
            metrics,
            area,
            frame: [
                left,
                0,
                width,
                metrics.px(head_height(lines, noted, message, scans)),
            ],
            query_lines: u16::try_from(lines).unwrap_or(1),
            body_rows: 0,
            join_height: 0,
            note: match noted {
                true => metrics.px(NOTE_PX),
                false => 0,
            },
            hosted: true,
            scans,
        }
    }

    /// The frame inside its 1 px border, left, top, width, and height in
    /// physical px from the area's top-left cell corner.
    ///
    /// A hosted head has no border, so its inner frame is its frame.
    pub fn inner(&self) -> [u32; 4] {
        let border = match self.hosted {
            true => 0,
            false => self.metrics.px(RULE_PX),
        };
        let [left, top, width, height] = self.frame;
        [
            left + border,
            top + border,
            width.saturating_sub(2 * border),
            height.saturating_sub(2 * border),
        ]
    }

    /// The sixteenths from the area's left that a number or a rule of a row's
    /// lead may reach, the frame's inner right.
    ///
    /// The box can stand a few px past the area, where a lead still ends at the
    /// area's right.
    pub fn lead_limit(&self) -> u16 {
        let [left, _, width, _] = self.inner();
        let right = self.metrics.px_cols(left + width);
        right.min(self.area.width.saturating_mul(16))
    }

    /// The top of the Query Editor's box, the frame's inner top.
    pub fn query_top(&self) -> u32 {
        self.inner()[1]
    }

    /// The top of the chip strip, under the Query Editor's padded lines, a
    /// hosted head's note row, and the box's rule.
    pub fn strip_top(&self) -> u32 {
        let m = &self.metrics;
        self.lines_end() + m.px(QUERY_PAD_PX) + self.note + m.px(RULE_PX)
    }

    /// The top of the line that a hosted head's note reads on, 4 px into the
    /// row under the query's last line, or `None` while the head keeps no such
    /// row.
    pub fn note_line(&self) -> Option<u32> {
        (self.note > 0).then(|| self.lines_end() + self.metrics.px(NOTE_PAD_PX))
    }

    /// The top of the block of [`TableState::head_message`] in a hosted head, right
    /// under the chip row's rule.
    ///
    /// The block stands where a table view keeps its header, which the head has none
    /// of.
    pub fn message_top(&self) -> u32 {
        self.header_top()
    }

    /// The screen rows of a hosted head that a press reads as the query's
    /// lines and as the chip row.
    ///
    /// The head stands off the cell grid, so a row belongs to the part of the
    /// head that its middle stands on. A row whose middle stands on a pad, a
    /// rule, the note's row, or the block under the chip row belongs to neither.
    pub fn head_rows(&self) -> HeadRows {
        let height = u32::from(self.metrics.cell[1]);
        // The rows whose middles stand above `px`, counted from the area's top.
        let row = |px: u32| {
            let rows = (px.saturating_sub(height / 2) + height.saturating_sub(1)) / height.max(1);
            self.area
                .y
                .saturating_add(u16::try_from(rows).unwrap_or(u16::MAX))
        };
        let strip = self.strip_top();
        let strip_end = strip + self.metrics.px(self.strip_px());

        HeadRows {
            query: self.area.y..row(self.lines_end()),
            chips: row(strip)..row(strip_end),
        }
    }

    /// The top of the header row, under the chip strip and its rule.
    pub fn header_top(&self) -> u32 {
        self.strip_top() + self.metrics.px(self.strip_px()) + self.metrics.px(RULE_PX)
    }

    /// The board px of the chip strip's band, 24 in a table view, 26 in a hosted
    /// head, and 30 in one that scans.
    pub fn strip_px(&self) -> u16 {
        match self.hosted {
            true => hosted_strip_px(self.scans),
            false => STRIP_PX,
        }
    }

    /// The board px between two pieces of the chip strip, 10 in a hosted head
    /// that scans and 6 in every other box.
    pub fn strip_gap_px(&self) -> u16 {
        match self.scans {
            true => 10,
            false => 6,
        }
    }

    /// The board px from the frame's inner left to the right edge of a query
    /// line's number, 26 in a table view and 20 in a hosted head.
    pub fn number_end_px(&self) -> u16 {
        match self.hosted {
            true => 20,
            false => 26,
        }
    }

    /// The board px from the frame's inner left to the 1 px rule after the
    /// query's numbers, or `None` in a hosted head, whose board draws no rule.
    pub fn gutter_rule_px(&self) -> Option<u16> {
        (!self.hosted).then_some(34)
    }

    /// The board px from the frame's inner left to the query's text, 43 in a
    /// table view and 30 in a hosted head.
    pub fn text_left_px(&self) -> u16 {
        match self.hosted {
            true => 30,
            false => 43,
        }
    }

    /// The board px between the end of the query's corner label and the
    /// frame's inner right, 8 in a table view and 10 in a hosted head.
    pub fn corner_right_px(&self) -> u16 {
        match self.hosted {
            true => 10,
            false => 8,
        }
    }

    /// The board px between each of the frame's inner sides and the chip
    /// strip's outermost piece on that side, 8 in a table view and 10 in a
    /// hosted head.
    pub fn strip_pad_px(&self) -> u16 {
        match self.hosted {
            true => 10,
            false => 8,
        }
    }

    /// The board px between a chip's label and its close mark, 8 in a table
    /// view and 6 in a hosted head.
    pub fn close_gap_px(&self) -> u16 {
        match self.hosted {
            true => 6,
            false => 8,
        }
    }

    /// The top of the first body row, under the header and its rule.
    pub fn body_top(&self) -> u32 {
        self.header_top() + self.metrics.px(HEADER_PX) + self.metrics.px(RULE_PX)
    }

    /// The top of body row `shown`, counted from the first row the body shows.
    pub fn row_top(&self, shown: u16) -> u32 {
        self.body_top() + u32::from(shown) * self.metrics.px(ROW_PX)
    }

    /// The top of body line `shown`, counted from the first line the body
    /// shows, under an open row's detail block of `span`.
    ///
    /// A line from the block's first on sits under the block's top pad, and a
    /// line past its last under its bottom pad and the gap after it, where
    /// each pad draws.
    pub fn line_top(&self, shown: u16, span: Option<DetailSpan>) -> u32 {
        let m = &self.metrics;
        let mut top = self.row_top(shown);
        if let Some(span) = span {
            if span.starts && shown >= span.first {
                top += m.px(Self::DETAIL_PAD_PX);
            }
            if span.ends && shown >= span.end {
                top += m.px(Self::DETAIL_PAD_PX) + m.px(Self::DETAIL_GAP_PX);
            }
        }
        top
    }

    /// The body line of the first `lines` whose 18 px hold px `y` from the
    /// area's top, under an open row's detail block of `span`.
    ///
    /// `None` above the first line, past the last, and in a pad or the gap of
    /// the block.
    pub fn line_at(&self, y: u32, lines: u16, span: Option<DetailSpan>) -> Option<u16> {
        let height = self.metrics.px(ROW_PX);
        (0..lines).find(|&shown| {
            let top = self.line_top(shown, span);
            (top..top + height).contains(&y)
        })
    }

    /// The px a pixel grid's column takes for text `cells` cells wide at
    /// `scale`, the glyph size in 256ths of a cell, with its pad at each side.
    pub fn column_px(&self, cells: u16, scale: u16) -> u32 {
        let m = &self.metrics;
        let text = u32::from(cells) * u32::from(scale) * u32::from(m.cell[0]);
        (text + 128) / 256 + 2 * m.px(Self::CELL_PAD_PX)
    }

    /// The whole cells across the frame's inner width, which a row's cell
    /// layout takes.
    pub fn columns(&self) -> u16 {
        let cells = self.inner()[2] / u32::from(self.metrics.cell[0].max(1));
        u16::try_from(cells).unwrap_or(u16::MAX)
    }

    /// The rect of the grid that [`Self::scratch`] lays out.
    pub fn scratch_area(&self) -> Rect {
        let body = self.body_rows.max(BODY_ROWS_MIN);
        let height = self.query_lines.saturating_add(body).saturating_add(4);
        Rect::new(0, 0, self.columns().saturating_add(2), height)
    }

    /// The cell layout of a grid that holds this box's rows, for a result of
    /// `rows` rows.
    ///
    /// The cell painters draw into a grid of this layout, and the pixel form
    /// draws each of its rows where [`Self::placed_rows`] places it. The grid
    /// holds `query_lines` query rows, one chip row, one header row, and at
    /// least three body rows, since [`regions`] keeps the asked query rows and
    /// a chip row whenever three body rows remain. Body rows past `body_rows`
    /// draw nowhere.
    pub fn scratch(&self, rows: usize) -> TableRegions {
        regions(
            self.scratch_area(),
            rows,
            u32::from(self.query_lines),
            false,
        )
    }

    /// Where each row of `regions`, the layout of [`Self::scratch`], draws in
    /// the box.
    ///
    /// The query's lines come first, then the chip strip, the header, and the
    /// body rows the box shows.
    pub fn placed_rows(&self, regions: TableRegions) -> impl Iterator<Item = PlacedRow> {
        let m = self.metrics;
        let line = m.px(ROW_PX);
        let place = move |row: u16, top: u32, height: u32| PlacedRow {
            row,
            top,
            height,
            line: top + height.saturating_sub(line) / 2,
        };
        let (strip_top, header_top) = (self.strip_top(), self.header_top());
        let (query_top, body_top) = (self.query_top() + m.px(QUERY_PAD_PX), self.body_top());

        let query = (0..regions.query.height).map(move |shown| {
            place(
                regions.query.y + shown,
                query_top + u32::from(shown) * line,
                line,
            )
        });
        let strip = m.px(self.strip_px());
        let chips =
            (regions.chips.y..regions.chips.bottom()).map(move |row| place(row, strip_top, strip));
        let header = (regions.header.y..regions.header.bottom())
            .map(move |row| place(row, header_top, m.px(HEADER_PX)));
        let body = (0..regions.body.height.min(self.body_rows)).map(move |shown| {
            place(
                regions.body.y + shown,
                body_top + u32::from(shown) * line,
                line,
            )
        });
        query.chain(chips).chain(header).chain(body)
    }

    /// The tops of the rules under the Query Editor, the chip strip, and the
    /// header, each one board px tall.
    pub fn rule_tops(&self) -> [u32; 3] {
        let rule = self.metrics.px(RULE_PX);
        [self.strip_top(), self.header_top(), self.body_top()].map(|top| top.saturating_sub(rule))
    }

    /// The body rows whose whole height fits between the first row's top and
    /// the join box, or the frame's inner bottom with none.
    fn fitted_rows(&self) -> u16 {
        let [_, top, _, height] = self.inner();
        let bottom = (top + height).saturating_sub(self.join_height);
        let room = bottom.saturating_sub(self.body_top());
        u16::try_from(room / self.metrics.px(ROW_PX).max(1)).unwrap_or(u16::MAX)
    }

    /// The px past the last of the Query Editor's lines, where a hosted head's
    /// note row or the box's lower pad starts.
    fn lines_end(&self) -> u32 {
        let m = &self.metrics;
        self.query_top() + m.px(QUERY_PAD_PX) + u32::from(self.query_lines) * m.px(ROW_PX)
    }

    /// The band of the grid that px `x`, `y` from the area's top-left stands
    /// on, inside the frame's border, where the body shows `lines` lines under
    /// an open row's detail block of `span`.
    ///
    /// A body line counts by [`Self::line_at`], so a pad or the gap of the
    /// block is no line.
    fn band(&self, x: u32, y: u32, lines: u16, span: Option<DetailSpan>) -> Option<Band> {
        let [left, _, width, _] = self.inner();
        if !(left..left + width).contains(&x) {
            return None;
        }
        let strip = self.strip_top();
        if (strip..strip + self.metrics.px(self.strip_px())).contains(&y) {
            return Some(Band::Strip);
        }
        let header = self.header_top();
        if (header..header + self.metrics.px(HEADER_PX)).contains(&y) {
            return Some(Band::Header);
        }
        self.line_at(y, lines, span)
            .map(|shown| Band::Body(usize::from(shown)))
    }
}

/// The marks after a column's name in a table's header, which say that the
/// query's chips filter or sort by the column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeaderMarks {
    /// Whether a Filter Chip tests the column.
    pub filtered: bool,
    /// The triangle of the first Sort Chip that orders by the column, pointing
    /// down for a descending key and up for an ascending one.
    pub sorted: Option<char>,
}

impl HeaderMarks {
    /// The cells the marks take, a space and a glyph for each.
    pub fn cells(self) -> usize {
        2 * (usize::from(self.filtered) + usize::from(self.sorted.is_some()))
    }
}

/// One value of a result row as DuckDB's statement returned it, at its field
/// path.
///
/// The grid keeps the value at each such path as one column, so a STRUCT or a
/// JSON object of a relation stays one column, while the sides of a join,
/// records that hold such values, still spread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineType {
    pub path: Vec<Arc<str>>,
    /// The value's DuckDB type as a table's header writes it, from
    /// [`DuckType::tag`].
    pub tag: String,
    /// The value's DuckDB type, which says whether a row opens into the
    /// values it holds.
    pub ty: DuckType,
}

/// What a table's runs have sent, which the grid draws.
///
/// The rows of a good run stay while the next run reads, and stay when it
/// fails, so the grid keeps its rows while a file is mid-edit.
#[derive(Debug, Default)]
pub struct TableResult {
    pub rows: Vec<Row>,
    /// The columns of [`Self::rows`], from [`shape::columns_under`] with the
    /// paths of [`Self::engine`] kept one column each.
    pub columns: Vec<Column>,
    /// The columns of [`Self::rows`] with the hidden ones among them, which the
    /// next rows of the run extend.
    ///
    /// A run that keeps no row has the columns of its header here.
    counted: Vec<Column>,
    /// The width of each of [`Self::columns`] in cells, from
    /// [`column_widths`].
    pub widths: Vec<u16>,
    /// The width of each of [`Self::columns`] in cells for the pixel grid,
    /// sized as [`column_widths`] sizes a column.
    ///
    /// The pixel header draws a column's [`engine_type`] but never a kind, so
    /// the engine type is the only Type Tag these widths hold room for.
    pub pixel_widths: Vec<u16>,
    /// The DuckDB type text of each value of a result row, by the field path
    /// the value stands at.
    ///
    /// Empty unless the run handed DuckDB every step of its query. While it is
    /// empty [`engine_type`] answers [`None`], so a result the native engine
    /// finished carries no engine type.
    pub types: Vec<(Vec<Arc<str>>, String)>,
    /// The values of a result row that DuckDB's statement returned, each one
    /// column of [`Self::columns`] whatever it holds.
    ///
    /// Empty for a file's table and for a run that handed DuckDB nothing. A run
    /// that handed DuckDB only its leading steps fills it too, so a STRUCT
    /// stays one column after a native step.
    pub engine: Vec<EngineType>,
    /// Whether each of [`Self::columns`] is a key column, whose whole numbers
    /// never repeat among the first 200 rows, such as a row identifier.
    ///
    /// A result of fewer than two rows has none, since a lone value repeats
    /// nothing whatever the column holds.
    pub keys: Vec<bool>,
    /// Whether each of [`Self::columns`] holds a value of a type
    /// [`DuckType::nested`] reads as nested, such as a STRUCT or a JSON value,
    /// which its row opens into.
    ///
    /// A file's table has none, since no engine typed its values.
    pub nested: Vec<bool>,
    /// What the last run that finished counted.
    pub summary: Option<Summary>,
    /// The unwritten records between the writes of the last run's `set` that
    /// its preview notes, each with the condition of the query it fails.
    ///
    /// Empty for a run that wrote nothing or read no document of its own.
    pub(crate) gaps: Vec<(NodeId, String)>,
    /// The aliases and the merge keys of a YAML file that the last run's `set`
    /// moves, each as the byte it starts at and the note its preview gives it.
    pub(crate) moves: Vec<(usize, String)>,
    /// The parts that each text of the last run's `set` draws as in its
    /// preview, by the text. It lacks a text whose parts the reader of the file's
    /// format cannot tell.
    pub(crate) parts: HashMap<Arc<str>, PreviewText>,
    /// The records that the last run's filters could not judge, in the order of the
    /// text, which can show them among the ones that the run kept.
    ///
    /// Empty for a run whose rows are no whole records of a JSON, NDJSON, RON, or YAML
    /// file, and for one that skipped a record which shares a line with another.
    pub(crate) skips: Vec<Skip>,
    /// The words of the source and of each step of a query over a file that kept no
    /// record, which [`RunReport::steps`] sets beside their counts.
    ///
    /// Empty for a run that kept a record, for a query with no step, for one that ends
    /// in a `set`, and for one with a `take 0`.
    pub(crate) steps: Vec<String>,
    /// Why the last run could not read its document or run its query, or why its `into`
    /// cannot write the target it previews.
    pub diagnostics: Vec<Diagnostic>,
    /// The problems the last run found that leave its rows standing, such as a
    /// `W-descent-scan`, which mark the query beside its result.
    ///
    /// A run can warn before it has rows, and until they come its warnings stand
    /// beside the rows of the run before.
    ///
    /// The head of a hosted query says the first of them, so a clear of that query
    /// drops them ahead of the next run.
    ///
    /// See also:
    /// - [`TableState::head_message()`] for how the head words it.
    pub warnings: Vec<Diagnostic>,
    /// Whether a run is reading or running.
    pub running: bool,
}

/// What a table pane's status row says of the table's source and of the
/// cursor's place.
///
/// See also:
/// - [`status`] to build one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableStatus {
    /// The name the view goes by, the source's file name or the relation's
    /// qualified name.
    pub name: String,
    /// How the view reads the source, `raw` and the format, with `gzip` for a
    /// compressed source, `duckdb` and the relation's kind for a relation, or
    /// `query` for rows a query derived.
    pub kind: String,
    /// The shape of the source, its columns for a CSV or a TSV, its records
    /// for JSON or NDJSON, its root for RON, its documents for YAML, and its
    /// columns, rows, and comment for a relation.
    /// Empty before the source's first read.
    ///
    /// When the source does not read and the rows of an earlier run stay, this says
    /// why it does not read.
    pub facts: String,
    /// The cursor's row out of the rows and its column's name for a file, or
    /// its column's name and its row for a relation. [`None`] with no rows.
    pub place: Option<String>,
    /// The frame the grid draws in, whose label's color the kind takes.
    pub frame: FrameKind,
}

/// The step that takes a query's rows from inside the file's records.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Scope {
    /// An `at`, whose rows are the values its path reaches.
    At,
    /// A `flatten`, whose rows repeat a record for each value its path reaches.
    Flatten,
}

/// What the last run that ended kept of its file's records, which the head of
/// a query hosted over a JSON, NDJSON, RON, or YAML file's text counts.
///
/// See also:
/// - [`TableState::query_facts()`] for the facts of a table's last run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct QueryFacts {
    /// Whether the query holds a filter, which can leave records out.
    pub filtered: bool,
    /// Whether the query holds a sort, which can reorder the records.
    pub sorted: bool,
    /// The records the run kept, or the values inside them that an `at` took,
    /// each counted once however many of its rows hold it. Rows that are not
    /// [`Self::sourced`] count as rows.
    ///
    /// A query that ends in `set` counts the records or the values its writes
    /// change.
    pub shown: usize,
    /// The records of the document the run read, before any step.
    pub total: usize,
    /// The list items inside the kept records that hold a value which made a
    /// filter true, each counted once, or 0 for a run whose filters read plain
    /// keys alone.
    ///
    /// The innermost item counts where lists nest. A query that ends in `set`
    /// counts none, and neither does one whose rows are not [`Self::sourced`].
    pub matched: usize,
    /// The least and the greatest level at which a `**` reached a value that
    /// made a filter true, or `None` for a run whose filters descended to none.
    ///
    /// Like [`Self::matched`], it is absent for a query that ends in `set` and
    /// for one whose rows are not [`Self::sourced`].
    pub depths: Option<(u32, u32)>,
    /// Whether the document's one record holds its whole value, as the record of
    /// a RON file does, or of a JSON file whose root is an object.
    ///
    /// The file's name tells what such a record holds and not what it is, so it
    /// gives no word to count the record by.
    pub lone: bool,
    /// Whether each row the run kept is one value of the table's own document,
    /// a record or a value that an `at` took from inside one, so the text can
    /// show the lines of each.
    ///
    /// A `distinct`, a `group`, an `aggregate`, or a `join` makes rows that
    /// stand for many records or for none, and a `flatten` repeats a record for
    /// each value inside it. A query that reads another file keeps none of this
    /// one's records.
    pub sourced: bool,
    /// The last `at` or `flatten` of the query, or `None` for one that has
    /// neither and for a result whose rows are no values of the file, as a
    /// group's are. The steps of a nested query do not count.
    pub scope: Option<Scope>,
    /// What the query's own steps made of the records, or `None` for a query
    /// with no step that makes its rows out of many of them.
    ///
    /// A run can have none and still not be [`Self::sourced`], since the steps
    /// of a nested query do not count, and neither does a `join` with
    /// `one:true`.
    pub derived: Option<DerivedFacts>,
    /// How many records hold the rows, after an `at` or a `flatten`, also one
    /// of a nested query.
    pub parents: Option<u64>,
    /// The writes of a query that ends in `set`, each one value it changes or
    /// one record it adds keys to, or `None` for a query with no `set`.
    ///
    /// The run writes none of them. The text previews them until they apply.
    pub edits: Option<usize>,
    /// How many values the query's `set` changes or adds, or `None` for a query with
    /// no `set`.
    ///
    /// A record that gains several keys takes one write for them all, so this can be
    /// more than [`Self::edits`].
    pub values: Option<usize>,
    /// How many of the file's records hold what [`Self::edits`] change, or
    /// `None` for a query with no `set`.
    ///
    /// After an `at` or a `flatten` this can be less than [`Self::parents`]. A
    /// record whose values all read as the `set` gives them counts there, though
    /// no write changes it.
    pub written: Option<u64>,
    /// Whether an apply of the query's `set` writes any of [`Self::edits`].
    ///
    /// It is false for a `set` that changes no value, and for one over the records of
    /// another file, since an apply writes the table's own file alone.
    pub applies: bool,
    /// The records an `into` a file would write, or `None` for a run with no
    /// such step.
    pub into: Option<usize>,
}

/// The last `distinct`, `group`, `aggregate`, or `join` among a query's own
/// steps, and what it made its rows of.
///
/// See also:
/// - [`QueryFacts::derived`] for the runs that have one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DerivedFacts {
    /// The keyword the query writes the step with.
    pub keyword: &'static str,
    /// How many records reached the step, or `None` where the run has no count
    /// of them.
    ///
    /// A first step over a nested query has none, since that query's own steps
    /// can drop records after the run counts them. A step over a table that a
    /// SQL engine holds can have none too, since the engine can run the steps
    /// ahead of it.
    pub from: Option<u64>,
    /// Whether no group, and no distinct record, gave more than one row, so that
    /// the count of the rows is the count of those.
    ///
    /// A `group` whose steps keep several records gives a row for each, and a
    /// `flatten` after the step makes many rows of one. For a `join`, which
    /// makes no groups, it says nothing.
    pub one_each: bool,
}

/// Which part of a table view takes the keys, its grid, its query, its Column
/// Menu, the editor over one of its cells, or its catalog panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TableFocus {
    Grid,
    /// The Query Editor above the grid, a real editor whose keys and mode are
    /// its own.
    Query,
    /// The Column Menu open under a column's header, while the grid keeps its
    /// mode.
    Menu,
    /// The one-line editor of [`TableState::cell_edit`], whose keys and mode
    /// are its own as the query's are.
    Cell,
    /// The catalog panel's rows take the keys.
    Catalog,
}

/// What a cell editor over a grid cell opens on, as
/// [`TableState::editable_cell`] answers it.
#[derive(Clone, Debug)]
pub struct CellTarget {
    /// The cell's value in the source's document.
    pub node: NodeRef,
    /// The text the editor starts from.
    pub seed: String,
}

/// A one-line editor open over a grid cell of an editable table, which holds
/// the cell's value while the reader types a new one.
#[derive(Clone, Debug)]
pub struct CellEdit {
    /// The editor and the scratch buffer the value is typed into, which the
    /// table owns until the edit closes.
    pub input: InputView,
    /// The cell's row in [`TableState::result`].
    pub row: usize,
    /// The cell's column in [`TableState::result`].
    pub column: usize,
    /// The cell's value in the source's document, whose bytes a write replaces,
    /// its quotes included.
    pub node: NodeRef,
    /// The text the editor opened on, which a commit of the same text leaves in
    /// the file as it is spelled.
    pub seed: String,
    /// The source buffer's version the editor opened on.
    ///
    /// A write needs the text the node was read from, so a buffer that moved
    /// past this version refuses it.
    pub version: u64,
}

/// Why a grid cell takes no edit, which the status line says when Enter
/// finds it so.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellRefusal {
    /// The source's buffer must not write back to its file.
    ReadOnly(ReadOnly),
    /// The source is JSON, NDJSON, RON, or YAML, in this format, and shows in a
    /// table view, which takes no edit of such a file.
    ///
    /// The rows that a hosted `flatten` shows in place of the file's text do
    /// take one.
    Structured(SourceFormat),
    /// The rows came from a `distinct`, a `group`, an `aggregate`, or a `join`,
    /// so a cell maps to no one field of the source.
    QueryResult,
    /// The rows were read from an older version of the source than its buffer
    /// holds, so a cell's bytes may have moved.
    Stale,
    /// The cursor stands on no cell that a line of text can write, as a value a
    /// query computed, a list of a JSON file, or a grid with no rows.
    NoCell,
    /// The source is a relation of a DuckDB database, which a cell edit does
    /// not write.
    Database,
}

impl CellRefusal {
    /// The status line's words for the refusal.
    ///
    /// A structured source reads as a `ron file` for RON, a `yaml file` for
    /// YAML, and a `json file` for any JSON dialect or NDJSON.
    pub fn message(self) -> &'static str {
        match self {
            CellRefusal::ReadOnly(ReadOnly::Compressed) => "read only: compressed file",
            CellRefusal::ReadOnly(ReadOnly::Permission) => "read only: no write access",
            CellRefusal::ReadOnly(ReadOnly::Revision) => "read only: revision",
            CellRefusal::ReadOnly(ReadOnly::Derived) => "read only: query result",
            CellRefusal::ReadOnly(ReadOnly::Output(_)) => "read only: into preview",
            CellRefusal::Structured(SourceFormat::Ron) => "read only: ron file",
            CellRefusal::Structured(SourceFormat::Yaml) => "read only: yaml file",
            CellRefusal::Structured(_) => "read only: json file",
            CellRefusal::QueryResult => "read only: query result",
            CellRefusal::Stale => "the file changed; run again",
            CellRefusal::NoCell => "no cell here",
            CellRefusal::Database => "read only: duckdb table",
        }
    }
}

/// One entry of the Column Menu, a clause it writes into the query for its
/// column or a change to which columns the grid shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuEntry {
    /// Keep the rows whose column holds the value under the cursor.
    Equal,
    /// Drop the rows whose column holds the value under the cursor.
    NotEqual,
    /// Keep the rows whose column contains a text, which the query then takes
    /// typed.
    Contains,
    /// Keep the rows whose column holds one of a list of values, which the
    /// query then takes typed.
    In,
    /// Sort the rows by the column, least first.
    SortUp,
    /// Sort the rows by the column, greatest first.
    SortDown,
    /// Group the rows by the column's values, with a count of each group.
    GroupBy,
    /// Leave the column out of the grid. The query never sees a hidden
    /// column, so its runs and its chips stay the same.
    Hide,
    /// Bring back every column [`Self::Hide`] left out.
    ShowHidden,
}

/// The Column Menu, open under a column's header while it takes the keys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnMenu {
    /// The menu's column, an index into the result's columns.
    pub column: usize,
    /// The index into [`Self::entries`] of the entry Enter carries out.
    pub selected: usize,
    pub entries: Vec<MenuEntry>,
    /// How many distinct values the column holds over the first
    /// `MENU_DISTINCT_ROWS` result rows. A cell the row lacks holds no value.
    pub distinct: usize,
}

/// One row of the Value Menu, a clause it writes into the hosted query by the
/// value's path, or the copy of the path itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueEntry {
    /// Keep the records whose path holds the value.
    Filter,
    /// Drop the records whose path holds the value.
    FilterNot,
    /// Sort the records by the path, least first.
    Sort,
    /// Keep each record's value at the path and nothing else.
    Select,
    /// Copy the value's path from the document's root to the system
    /// clipboard.
    CopyPath,
}

impl ValueEntry {
    /// The key that carries the row out while the menu is open.
    pub fn key(self) -> char {
        match self {
            ValueEntry::Filter => 'f',
            ValueEntry::FilterNot => 'F',
            ValueEntry::Sort => 's',
            ValueEntry::Select => 'k',
            ValueEntry::CopyPath => 'y',
        }
    }

    /// The words of the row, which stand before the Kit it adds.
    pub fn label(self) -> &'static str {
        match self {
            ValueEntry::Filter => "filter ==",
            ValueEntry::FilterNot => "filter !=",
            ValueEntry::Sort => "sort by",
            ValueEntry::Select => "select key",
            ValueEntry::CopyPath => "copy path",
        }
    }
}

/// The Value Menu, open on a value of Structured Text while it takes the
/// keys, which writes a clause by the value's path into the query hosted
/// behind the text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValueMenu {
    /// The value the menu opened on, in the document of the text it read.
    pub node: NodeId,
    /// The bytes of the text the value takes.
    pub span: Range<usize>,
    /// The value's path from its record, each list index widened to `[*]`.
    ///
    /// Every clause reads it, so one pick works over every record of the file.
    pub path: String,
    /// The text by which the clauses read [`Self::path`], which
    /// [`edit::column_text`] gives.
    column_text: String,
    /// The value's path from the document's root, such as
    /// `$[0].customer.tier`, which [`ValueEntry::CopyPath`] copies.
    pub full_path: String,
    /// The Kit source of a scalar value, which the two filters compare with,
    /// or `None` for a list, a record, or a tagged value.
    pub literal: Option<String>,
    pub entries: Vec<ValueEntry>,
    /// The index into [`Self::entries`] of the row Enter carries out.
    pub selected: usize,
}

impl ValueMenu {
    /// The menu of `node`, or `None` for a node no record holds, such as a
    /// record itself or the root above the records.
    ///
    /// A scalar lists every row. The filters and the sort take scalars alone,
    /// so any other value lists only [`ValueEntry::Select`] and
    /// [`ValueEntry::CopyPath`].
    ///
    /// `alias` is that of the source of the query that takes the clauses.
    pub fn of(node: &NodeRef, alias: Option<&str>) -> Option<Self> {
        let path = node.record_path()?;
        let literal = node
            .scalar()
            .map(|_| edit::literal(&Value::Node(node.clone())));
        let entries = match literal {
            Some(_) => vec![
                ValueEntry::Filter,
                ValueEntry::FilterNot,
                ValueEntry::Sort,
                ValueEntry::Select,
                ValueEntry::CopyPath,
            ],
            None => vec![ValueEntry::Select, ValueEntry::CopyPath],
        };

        Some(Self {
            node: node.id(),
            span: node.span(),
            column_text: edit::column_text(&path, alias),
            path,
            full_path: node.path(),
            literal,
            entries,
            selected: 0,
        })
    }

    /// The Kit step `entry` adds to the query, or `None` for
    /// [`ValueEntry::CopyPath`] and for a filter of a value with no literal.
    ///
    /// A value inside a list filters by `has` over its widened path, since
    /// `==` with a list never matches one value.
    pub fn clause(&self, entry: ValueEntry) -> Option<String> {
        let path = &self.column_text;
        // A `[*]` between backticks is part of a key's name.
        let spread = path.split('`').step_by(2).any(|part| part.contains("[*]"));

        match entry {
            ValueEntry::Filter if spread => Some(format!("filter has {path} {}", self.argument()?)),
            ValueEntry::Filter => Some(format!("filter {path} == {}", self.literal.as_ref()?)),
            ValueEntry::FilterNot if spread => {
                Some(format!("filter !(has {path} {})", self.argument()?))
            },
            ValueEntry::FilterNot => Some(format!("filter {path} != {}", self.literal.as_ref()?)),
            ValueEntry::Sort => Some(format!("sort {{{path}}}")),
            ValueEntry::Select => Some(format!("select {{{path}}}")),
            ValueEntry::CopyPath => None,
        }
    }

    /// The value's literal as an argument of a call, or `None` for a value with
    /// no literal.
    ///
    /// A call takes no argument that starts with a `-`, and it reads each word
    /// of a cast as an argument of its own, so either stands in parentheses.
    fn argument(&self) -> Option<Cow<'_, str>> {
        let literal = self.literal.as_deref()?;
        Some(
            match literal.starts_with('-') || literal.starts_with("as ") {
                true => Cow::Owned(format!("({literal})")),
                false => Cow::Borrowed(literal),
            },
        )
    }

    /// The mark layer that stands the menu's value on the picked ground in
    /// `snapshot`, the text the menu was read from.
    ///
    /// A value over several lines takes a ground on each. The layer's stamp
    /// moves with the node and the bytes it spans, so a pane that shows the
    /// layer repaints when the menu opens on another value.
    pub fn marks(&self, snapshot: &TextBufferSnapshot) -> MarkLayer {
        let grounds = structured::line_parts(&snapshot.visible_text, self.span.clone())
            .map(|part| (part, NoteKind::Picked))
            .collect();
        let stamp = {
            let mut hasher = DefaultHasher::new();
            (self.node, &self.span).hash(&mut hasher);
            hasher.finish()
        };
        MarkLayer {
            stamp,
            grounds: structured::anchored_grounds(grounds, snapshot),
            ..MarkLayer::default()
        }
    }
}

/// Where the grid's cursor stands in its row, on a cell, on the row's number,
/// where a row with a nested value opens, or on a detail row of the open row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GridSpot {
    #[default]
    Cell,
    /// The row numbers, which a step left from the first column of a result
    /// with a nested column reaches.
    Lead,
    /// The detail row at this index of [`TableState::details`], under the open
    /// row, which a step of rows reaches.
    Detail(usize),
}

/// How a table view lays its rows out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableLayout {
    /// The rows as a grid of their Path Columns.
    Grid,
    /// Each record and the values inside it as rows of a path, a type, and a
    /// value, which a JSON, NDJSON, RON, or YAML source opens in.
    Tree,
}

/// Which frame a table view draws around its grid, by what its rows are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FrameKind {
    /// Rows that each map to one record of a file, as read.
    #[default]
    Raw,
    /// Rows a `distinct`, a `group`, an `aggregate`, or a `join` derived, which
    /// stand for many records of the source or for none, so the grid only shows
    /// them.
    Query,
    /// Rows that each map to one row of a DuckDB relation, as the database
    /// holds them, which sit inside a solid ring.
    Duck,
}

/// What a press on a table view lands on, in the layout its last paint left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableHit {
    /// A grid cell, by its row and its column in the result.
    Cell(usize, usize),
    /// A column's header, by the column's index in the result.
    Header(usize),
    /// A body row outside every column, a row of the result under the grid
    /// and a row of the tree under the tree.
    Row(usize),
    /// A detail row of the open row, by its index in [`TableState::details`].
    Detail(usize),
    /// A piece of the chip strip that a press acts on.
    Strip(StripHit),
}

/// A piece of a table's chip strip that a press acts on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StripHit {
    /// The close mark of the chip at this index of [`TableState::chips`],
    /// which removes the chip's clause from the query.
    CloseChip(usize),
    /// The half of the view switch that shows the table in this layout.
    Layout(TableLayout),
}

/// What a press on the head of a query hosted over a file's text lands on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeadHit {
    /// A line of the query, which takes the keys.
    Query,
    /// The close mark of the chip at this index of [`TableState::chips`],
    /// which removes the chip's clause from the query.
    Close(usize),
}

/// The screen rows of the head of a query hosted over a file's text that a
/// press on the head reads, as the head's last paint laid them out.
///
/// The editor of the text keeps them, since its pane's paint decides every
/// time whether the head draws there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadRows {
    /// The rows that the query's lines take, from the head's first row.
    pub query: Range<u16>,
    /// The rows that the chip row takes, under the lines and any note.
    pub chips: Range<u16>,
}

/// Where a press on a table view stands, in the units its last paint laid the
/// table out in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TablePoint {
    /// Physical px from the top-left corner of the cells that the last paint
    /// laid the table out in, [`TableBox::area`], on a table painted at the
    /// boards' pixel sizes.
    Px(u32, u32),
    /// A screen cell, on a table painted in the cells of the regions.
    Cell(u16, u16, TableRegions),
}

/// The part of a table's grid that a point stands on.
enum Band {
    Strip,
    Header,
    /// A body line, counted from the first line the body shows.
    Body(usize),
}

/// A table view over a data file's buffer or a relation of a DuckDB database,
/// which shows a query's rows over it.
pub struct TableState {
    pub source: TableSource,
    /// The name the view goes by, the file's name or the relation's qualified
    /// name, which its tab and a diagnostic about the source read.
    pub name: String,
    /// The view the table covers in its pane, which closing the table shows
    /// again.
    pub covered: Option<View>,
    /// Whether the table left its pane for the editor it covers.
    ///
    /// A parked table keeps its query, its sort, and its layout until it
    /// takes the pane back. A csv or tsv file's table returns once its buffer
    /// presents as Data View again, and a JSON, NDJSON, RON, or YAML file's
    /// once a view of the file opens over the editor.
    ///
    /// A parked table runs nothing, except a JSON, NDJSON, RON, or YAML
    /// file's while the query it hosts over the text holds the keys or any
    /// text, and one that is [`Self::drilled`]. See [`hosted`].
    pub parked: bool,
    /// The keymap mode of the grid's keys, `normal` when the table opens. The
    /// query's editor keeps a mode of its own.
    pub mode: String,
    /// Which part takes the keys, the grid when the table opens.
    pub focus: TableFocus,
    /// The Query Editor's editor, which the table owns with its buffer.
    pub query_editor: EditorId,
    /// The scratch buffer the Query Editor shows, which holds the query's
    /// text.
    pub query_buffer: BufferId,
    /// The chips of the query's text, which the chip strip draws. The pump
    /// lists them again after each edit of the query.
    pub chips: Vec<Chip>,
    /// The alias of the query's source, read with [`Self::chips`], by which
    /// [`edit::column_text`] spells a column for a step of the query.
    pub alias: Option<String>,
    /// The paths the query's filters read, listed with [`Self::chips`], which
    /// word the notes of a hosted run's hits.
    pub(crate) tested_paths: Vec<TestedPath>,
    pub result: TableResult,
    /// The cell the cursor stands on, its row and its column in
    /// [`Self::result`].
    pub cursor: (usize, usize),
    /// Whether the cursor stands on its cell or on its row's number.
    ///
    /// A move to a column takes it back to the cell, and a step of rows keeps
    /// it where it is.
    pub spot: GridSpot,
    /// The result row whose nested values show as detail rows under it.
    ///
    /// One row is open at a time. The index outlives a run, as the tree's open
    /// paths do, and closes when a finished run holds no nested value at it.
    ///
    /// See also:
    /// - [`Self::open`] for the row while the result holds it.
    pub open_row: Option<usize>,
    /// The detail rows of the open row, which the body shows under it as lines
    /// of their own.
    ///
    /// The rows stay as they are while the result does not hold the open row,
    /// as while a run has yet to send it, and only count while [`Self::open`]
    /// answers the row.
    pub details: Vec<DetailRow>,
    /// The byte of the source's text whose value the cursor moves to once the
    /// run over the source's current text ends.
    ///
    /// A table set over its editor takes the editor cursor's byte here, so the
    /// grid opens on the cell the text cursor stood in, and the tree on the
    /// row of the value it stood in.
    pub seek: Option<usize>,
    /// The byte that the text's cursor stood on as a jump into the text under
    /// this table began, until the table's cursor follows that jump.
    ///
    /// [`enter_text`] sets it and [`follow_jumps`] takes it. The text has the
    /// keys in between.
    follow: Option<usize>,
    /// The version of the query's text at the last jump into the file, whose
    /// text shows in place of what [`Self::derived`] holds while the query stays as
    /// it is.
    ///
    /// [`enter_text`] sets it, and [`derived::sync`] takes it once the query has
    /// the keys.
    landed: Option<u64>,
    /// The first line and the first column the grid shows.
    ///
    /// A line is a result row, or a detail row of the open row, so with no
    /// open row the lines are the rows.
    pub scroll: (usize, usize),
    /// The body lines and the whole columns the last paint showed, which the
    /// view follows the cursor by and a page key steps.
    ///
    /// A grid's first column counts where it shows cut, too.
    ///
    /// Under the tree layout the rows count only the tree's rows that scroll,
    /// and leave out its root row, when it has one.
    pub viewport: (u16, u16),
    /// The box the last paint laid the table out in at the boards' pixel
    /// sizes, or `None` while it lays out in cells.
    ///
    /// A press reads the layout after the paint, so the paint keeps the box
    /// here, as a Run pane keeps its measure. A parked table's query hosted
    /// over the file's text keeps the box of its head here, since no table
    /// view shows the table while it hosts.
    pub pixel_box: Option<TableBox>,
    /// The grid columns the last paint showed, each as its index in the
    /// result's columns and the left and right edges it spans, the right one
    /// past its last.
    ///
    /// The edges are physical px from the left of the pane's area under
    /// [`Self::pixel_box`], and screen cells without it. The tree shows none.
    pub column_edges: Vec<(usize, u32, u32)>,
    /// The close marks and the view switch's halves the last paint drew on
    /// the chip strip, each with the left and right edges a press takes it
    /// between, the right one past its last.
    ///
    /// The edges are in the units of [`Self::column_edges`], px under
    /// [`Self::pixel_box`] and screen cells without it.
    pub strip_hits: Vec<(StripHit, u32, u32)>,
    /// The document of the buffer's text, with the buffer version it was
    /// read at, so a run over that version reads no text.
    doc: Option<(u64, Arc<Doc>)>,
    /// What the last run read of the database's relation, its kind, its
    /// columns, its rows, and its comment, `None` for a file and before the
    /// first run.
    pub relation: Option<RelationInfo>,
    /// When an apply or an import made the relation the view shows, which the
    /// Frame Label ends in, or `None` for a relation the view opened otherwise.
    ///
    /// The session never saves it, so a restored view of the same relation
    /// reads no time.
    pub created: Option<SystemTime>,
    /// How long the last run that ended took, from the pump that started it
    /// to the pump that took in its end, which a relation's chip strip shows
    /// after its count.
    ///
    /// A run that is reading keeps the time of the run before. So does a run
    /// that is refused before its end, since the count beside the time stays the
    /// earlier run's.
    pub took: Option<Duration>,
    /// The query buffer version of the last run that ended and what it kept
    /// of the file's records, which [`Self::query_facts()`] answers unless a
    /// clear of the query came after that run.
    ///
    /// A run that ends after [`Self::run_again`] forgot the versions it ran
    /// leaves `None`. Without the run's version, nothing tells whether a clear
    /// came after it.
    query_facts: Option<(u64, QueryFacts)>,
    /// The query buffer version of the last run that ended and what it says beside its
    /// rows, which [`Self::run_report()`] answers.
    ///
    /// It comes from the run that [`Self::query_facts`] counts, so the two are set
    /// together. A stop by [`Self::cancel_run`] drops the report alone, since the text
    /// keeps the shape that the facts count.
    report: Option<(u64, RunReport)>,
    /// Whether [`Self::report`] is of a run before the one that sent what
    /// [`TableResult::warnings`] holds.
    ///
    /// A run drops the warnings of the run before as it first sends something, but it
    /// replaces the report only as it ends, so the two are of different runs until then.
    report_outrun: bool,
    /// The path of the target that the last run's `into` previews and cannot write, as
    /// the query writes it, or `None` for a run with no such target.
    ///
    /// It stands as long as [`Self::query_facts`] does, so what a pane says of the target
    /// holds still while a run is out that has shown nothing.
    unwritable: Option<Arc<str>>,
    /// Whether the records the last run kept, or the values an `at` took from
    /// them, share a line of the file, so the text the query is hosted over
    /// shows whole, as the head's chip row says.
    pub flat: bool,
    /// Whether the pane that hosts the query shows the last run's rows as a table
    /// in place of the text, as it does for a `flatten` that neither a `set` nor
    /// an `into` a file follows.
    pub flattened: bool,
    /// The result or the output of the query that the pane which hosts it shows in
    /// place of the text, or `None` while it shows the text.
    ///
    /// A query has a result to show when its own steps regroup the records, which
    /// [`QueryFacts::derived`] tells, and an output when it ends in an `into` a
    /// file, which [`QueryFacts::into`] tells. The table owns the editor and the
    /// buffer that show it, so a close of the table disposes them.
    pub derived: Option<ResultPane>,
    /// The record of another query's result whose source records this table's
    /// query keeps, or `None` for a table that no drill opened.
    pub drilled: Option<Drilled>,
    /// How many pages of 200 records the pane that hosts the query shows of the
    /// query's result or its output, one until the reader asks for more.
    ///
    /// A run of an edited query shows one page again.
    pub pages: u32,
    /// How many records of the query's result or its output follow the ones the
    /// pane shows, 0 once it shows them all and while the file's text shows whole.
    pub more: usize,
    /// Whether the text that the query is hosted over shows the records that a run
    /// skipped, among the ones that it kept.
    ///
    /// It is a choice of the reader's that outlives each run, so it can hold over a run
    /// that skipped nothing.
    ///
    /// See also:
    /// - [`Self::skips_shown()`] for whether the last run has any to show.
    pub show_skipped: bool,
    /// What the last run said is wrong with the query, under
    /// [`QUERY_DIAGNOSTICS_PATH`], each pinned to its place in the query's text.
    pub diagnostics: DiagnosticSet,
    /// The tokens of the query that do not parse, in the order the last run found
    /// them.
    ///
    /// Each is the place of one `E-syntax` diagnostic of [`Self::diagnostics`], and it
    /// follows edits of the query's text as the diagnostic does.
    pub query_problems: Vec<Range<Anchor>>,
    /// What each name or path the last planned run's sources wrote became, the
    /// file it read relative to the workspace root, which the status row shows.
    pub resolved: Vec<(String, String)>,
    /// The frame the grid draws in, by whether the last planned run's rows
    /// each map to one record of the source.
    pub frame: FrameKind,
    /// The text of the last planned run's query, with the last of its own steps
    /// that makes rows out of many records, or `None` before the first plan.
    ///
    /// A query with no such step has `None` in the place of the step. The query's
    /// buffer can hold another text, since the reader can type on while the run
    /// is out.
    planned: Option<(Arc<str>, Option<Regrouped>)>,
    /// Whether the steps of the last planned run's query read a relation's scan,
    /// so that [`Summary::scanned`] counts the records which reach the first and
    /// [`Summary::total`] those that the query's source holds.
    ///
    /// A nested query's scan counts them before that query's steps, and a SQL
    /// engine's statement after the steps that it ran.
    reads_scan: bool,
    /// How the table lays its rows out, a tree for a JSON, NDJSON, RON, or
    /// YAML source when it opens and a grid for any other.
    pub layout: TableLayout,
    /// The rows of the tree of [`Self::result`], which the tree layout draws.
    pub tree: Vec<TreeRow>,
    /// The shape of what the tree's root holds, which decides its root row
    /// and its rows at depth 0.
    pub tree_root: TreeRoot,
    /// The row the tree draws above its rows, which stays as they scroll, or
    /// `None` for a tree with no root row, as a YAML stream's.
    pub tree_head: Option<TreeRow>,
    /// The paths of the rows at depth 0 that the tree shows closed, such as a
    /// result row's `[n]` or a lone record's `.a`, which open by default.
    pub tree_collapsed: HashSet<String>,
    /// The paths of the rows under depth 0 that the tree shows open, which
    /// stay closed by default.
    ///
    /// Both sets outlive a run, so a node keeps its state while a query
    /// leaves its record at its place.
    pub tree_expanded: HashSet<String>,
    /// The tree row the cursor stands on.
    pub tree_cursor: usize,
    /// The first tree row the tree layout shows.
    pub tree_scroll: usize,
    /// Whether each tree row leads with a mark column, which marks the rows
    /// of [`TreeRow::recovered`] values.
    ///
    /// Only a table whose document has problems draws the column, so the
    /// tree of a clean file keeps its labels where they stand.
    pub tree_marks: bool,
    /// The Column Menu while it is open.
    pub menu: Option<ColumnMenu>,
    /// The Value Menu while it is open over the Structured Text the table is
    /// [`hosted`] behind.
    pub value_menu: Option<ValueMenu>,
    /// Whether the view shows the Import Notice, which offers to import its
    /// raw csv or tsv into the workspace's DuckDB database.
    ///
    /// [`sync_data_views`] sets it the first time the workspace shows the file
    /// as a table. It goes once an import of the file starts or Escape in the
    /// grid dismisses it, and with the view.
    pub notice: bool,
    /// The editor over a grid cell while it is open, which
    /// [`TableFocus::Cell`] gives the keys.
    ///
    /// The table owns the editor's slot and buffer, so an edit that closes
    /// disposes them, and so does a close of the table.
    pub cell_edit: Option<CellEdit>,
    /// The preview an apply holds while the run over the file's edited text
    /// reads, with the version of the query's buffer at the apply.
    ///
    /// The apply rechecks the preview once that run lands, and an edit of the
    /// query drops it.
    ///
    /// See also:
    /// - [`Self::land_held_apply`] for how the wait ends.
    pub held_apply: Option<(u64, WriteSet)>,
    /// The names of the columns the grid leaves out, which outlive a run.
    ///
    /// A name goes at the end of a run whose rows have no such column, so a query
    /// that drops the column also forgets that it was hidden. A run that keeps no
    /// row drops none, since a file without a header has its columns from its
    /// rows alone.
    pub hidden: Vec<String>,
    /// The catalog panel this view shows at its left, held by a view a
    /// `.duckdb` file opened and by each view that a row of the panel shows.
    pub catalog: Option<Catalog>,
    /// The source's and the query's buffer versions of the last run started.
    ran: Option<(u64, u64)>,
    /// The query text of the last run started, which its refusal's place is counted
    /// in.
    ran_query: String,
    /// The line and the column in the query's text, each counted from one, of what
    /// [`Self::refusal`] concerns, or `None` after a refusal of the source and
    /// before the first of the query.
    ///
    /// It is counted as the refusal lands. The refusal outlasts the start of the next
    /// run, and [`Self::ran_query`] holds the text of that run by then.
    refused_at: Option<(usize, usize)>,
    /// The shape that the last run gave the text the query is hosted over, or `None` while
    /// the text shows whole.
    shaped: Option<ShapeKey>,
    /// The text the last run streamed, until the table adopts a whole document
    /// of it or refuses it.
    ///
    /// The run's rows hold nodes of chunks of the text for as long. The table has
    /// no document that holds those nodes, so no row maps to a place in the file.
    streamed: Option<Arc<str>>,
    /// The query buffer version at which the query last read blank over the
    /// text it is hosted over, or `None` before it ever did.
    ///
    /// A run of that version or an earlier one read a query the reader cleared,
    /// so it shapes none of the text, which shows whole until a run of a query
    /// typed since ends. A run of an earlier version counted a query the clear
    /// removed, so [`Self::query_facts()`] holds its facts back.
    blanked: Option<u64>,
    /// The version of the query that [`history::remember`] put into the history
    /// of its file last, or `None` before the first.
    ///
    /// It keeps a later pump from putting the same text in again, which would
    /// give it a later time.
    remembered: Option<u64>,
    /// The newest queries that ran over the file, newest first, each on one line
    /// with its age, while the query is empty and has the keys.
    ///
    /// [`history::sync`] sets them on each pump. They are empty for every other
    /// table.
    recent: Vec<String>,
    /// When the pump started the run that has not yet ended, which
    /// [`Self::took`] counts from.
    started: Option<Instant>,
    /// The source and query versions that [`Self::debounce`] waits to run.
    wanted: Option<(u64, u64)>,
    /// The timer a change waits out before its run starts.
    debounce: Pending<()>,
    /// The query buffer version and the chip layout that the query's colors,
    /// [`Self::chips`], [`Self::alias`], and [`Self::tested_paths`] were read at.
    query_read: Option<(u64, Layout)>,
    /// The last run that started, until its job has sent all of it.
    ///
    /// A run that [`ScanLimits::held`] stops sends no end, so it stays here.
    pending: Option<PendingRun>,
    /// How far the run that is out has read, or `None` for one that has reported no
    /// scan and once the run has ended.
    ///
    /// The scan of a run that the reader stopped stays until the next run starts.
    scan: Option<Scan>,
    /// The write of the query's `into` that [`write::apply`] started, until
    /// its end lands.
    ///
    /// Dropping it stops the write as [`write::PendingWrite`] describes, so
    /// closing or parking the table, or quitting, cancels it.
    write: Option<write::PendingWrite>,
    /// The write of the query's `into` a file that [`export::apply`] started,
    /// until its end lands.
    ///
    /// Dropping it does not stop the write. Parking the table keeps it, and
    /// closing the table loses only the status that says how it ended.
    export: Option<export::PendingExport>,
}

impl TableState {
    /// A table over `source` that has run nothing yet, which the next pump
    /// reads, with its query in `query_editor` over `query_buffer`.
    ///
    /// The frame starts as the source's own, a relation's ring for a
    /// database, so a paint before the first run ends draws the ring a blank
    /// query keeps.
    ///
    /// See also:
    /// - [`insert_table`] to make the query's editor and buffer and put the table into a workspace.
    pub fn new(
        source: TableSource,
        name: String,
        covered: Option<View>,
        query_editor: EditorId,
        query_buffer: BufferId,
    ) -> Self {
        let layout = match source.structured() {
            true => TableLayout::Tree,
            false => TableLayout::Grid,
        };
        let frame = source.own_frame();
        Self {
            source,
            name,
            covered,
            parked: false,
            mode: "normal".to_string(),
            focus: TableFocus::Grid,
            query_editor,
            query_buffer,
            chips: Vec::new(),
            alias: None,
            tested_paths: Vec::new(),
            result: TableResult::default(),
            cursor: (0, 0),
            spot: GridSpot::Cell,
            open_row: None,
            details: Vec::new(),
            seek: None,
            follow: None,
            landed: None,
            scroll: (0, 0),
            viewport: (0, 0),
            pixel_box: None,
            column_edges: Vec::new(),
            strip_hits: Vec::new(),
            doc: None,
            relation: None,
            created: None,
            took: None,
            query_facts: None,
            report: None,
            report_outrun: false,
            unwritable: None,
            flat: false,
            flattened: false,
            derived: None,
            drilled: None,
            pages: 1,
            more: 0,
            show_skipped: false,
            diagnostics: DiagnosticSet::default(),
            query_problems: Vec::new(),
            resolved: Vec::new(),
            frame,
            planned: None,
            reads_scan: false,
            layout,
            tree: Vec::new(),
            tree_root: TreeRoot::List,
            tree_head: None,
            tree_collapsed: HashSet::new(),
            tree_expanded: HashSet::new(),
            tree_cursor: 0,
            tree_scroll: 0,
            tree_marks: false,
            menu: None,
            value_menu: None,
            notice: false,
            cell_edit: None,
            held_apply: None,
            hidden: Vec::new(),
            catalog: None,
            ran: None,
            ran_query: String::new(),
            refused_at: None,
            shaped: None,
            streamed: None,
            blanked: None,
            remembered: None,
            recent: Vec::new(),
            started: None,
            wanted: None,
            debounce: Pending::default(),
            query_read: None,
            pending: None,
            scan: None,
            write: None,
            export: None,
        }
    }

    /// Move the cursor `rows` rows down and `columns` columns right, a
    /// negative step up or left, and scroll it into view.
    ///
    /// A step past the result's first or last row or column stops there. Under
    /// the tree layout the cursor steps through the tree's rows, and a step of
    /// columns does nothing.
    ///
    /// A step left from the first column of a result with a nested column
    /// puts the cursor on its row's number, where a step of rows keeps it and
    /// a step of columns does nothing. A table that is [`Self::flattened`] draws
    /// no row numbers, so there the step stops at the column.
    ///
    /// The rows step by lines, so the detail rows of the open row are steps of
    /// their own. On a detail row the cursor's column is the nested column the
    /// row belongs to, and a step of columns does nothing.
    pub fn move_cursor(&mut self, rows: isize, columns: isize) {
        if self.shown_layout() == TableLayout::Tree {
            self.tree_cursor = self.tree_cursor.saturating_add_signed(rows);
            self.clamp_tree();
            return;
        }
        if self.spot != GridSpot::Cell && columns != 0 {
            return;
        }

        let numbered = !self.flattened && self.result.nested.contains(&true);
        if columns < 0 && self.cursor.1 == 0 && numbered {
            self.spot = GridSpot::Lead;
        }
        if self.spot == GridSpot::Cell {
            self.cursor.1 = self.cursor.1.saturating_add_signed(columns);
        }
        let line = self.cursor_line().saturating_add_signed(rows);
        self.set_line(line.min(self.lines().saturating_sub(1)));
        self.clamp_cursor();
    }

    /// Put the cursor on `row` and `column`, keeping the cursor's own row or
    /// column where one is [`None`], and scroll it into view.
    ///
    /// A row or column past the result's last stops on the last. Under the tree
    /// layout `row` is a row of the tree, and `column` does nothing.
    ///
    /// A `column` puts a cursor on the row numbers back on a cell, and with
    /// none it stays on the row numbers. A cursor on a detail row moves to a
    /// cell either way.
    pub fn cursor_to(&mut self, row: Option<usize>, column: Option<usize>) {
        if self.shown_layout() == TableLayout::Tree {
            self.tree_cursor = row.unwrap_or(self.tree_cursor);
            self.clamp_tree();
            return;
        }
        if column.is_some() || matches!(self.spot, GridSpot::Detail(_)) {
            self.spot = GridSpot::Cell;
        }
        self.cursor = (
            row.unwrap_or(self.cursor.0),
            column.unwrap_or(self.cursor.1),
        );
        self.clamp_cursor();
    }

    /// Put the grid's cursor on the cell of field `field` of record `record`
    /// of the source's document, answering whether the result shows both.
    ///
    /// The row and the column are found in the result, so under a query that
    /// sorts, filters, or picks the columns the cursor still lands on the
    /// record's cell. A record or a field the result leaves out keeps the
    /// cursor where it is, as does a table that has read no document.
    pub fn land_record(&mut self, record: usize, field: usize) -> bool {
        let Some(doc) = self.doc.as_ref().map(|(_, doc)| Arc::clone(doc)) else {
            return false;
        };
        self.land_field(&doc, record, field)
    }

    /// Scroll the rows `lines` lines down, a negative count up, and keep the
    /// cursor among the lines shown.
    ///
    /// The view stops at the first line, and where the last line ends the
    /// lines shown. A cursor the view leaves behind moves to the first or the
    /// last line shown, and one still shown stays. The detail rows of the open
    /// row are lines of their own. Under the tree layout the tree's rows scroll
    /// under its root row, when it has one.
    pub fn scroll_rows(&mut self, lines: isize) {
        let shown = usize::from(self.viewport.0);
        let last = |first: usize| first + shown.saturating_sub(1);
        match self.shown_layout() {
            TableLayout::Grid => {
                let count = self.lines();
                self.scroll.0 = self
                    .scroll
                    .0
                    .saturating_add_signed(lines)
                    .min(count.saturating_sub(shown));
                let line = self.cursor_line().clamp(self.scroll.0, last(self.scroll.0));
                self.set_line(line);
                self.clamp_cursor();
            },
            TableLayout::Tree => {
                self.tree_scroll = self
                    .tree_scroll
                    .saturating_add_signed(lines)
                    .min(self.tree.len().saturating_sub(shown));
                self.tree_cursor = self
                    .tree_cursor
                    .clamp(self.tree_scroll, last(self.tree_scroll));
                self.clamp_tree();
            },
        }
    }

    /// What a press at `at` lands on, in the layout the last paint left.
    ///
    /// A point on a body row lands on the cell of the grid column it stands
    /// in, or on the row outside every column, as on the row's number. A point
    /// on a detail row of the open row lands on that detail row anywhere across
    /// it, and one in the pads of a pixel grid's detail block lands on nothing.
    /// A point on the header lands on the header of the column it stands in.
    /// Under the tree every row is a [`TableHit::Row`] of the tree, and the
    /// body's first row of a tree with a root row is that row, which takes no
    /// press. A point on the chip strip lands on the close mark or the view
    /// switch's half it stands in. A point past the last row, on the frame, or
    /// off every piece lands on nothing.
    pub fn hit(&self, at: TablePoint) -> Option<TableHit> {
        let (x, band) = match at {
            TablePoint::Px(x, y) => {
                let look = self.pixel_box?;
                let lines = self.px_lines(look.body_rows);
                (x, look.band(x, y, lines, self.detail_span())?)
            },
            TablePoint::Cell(x, y, regions) => (u32::from(x), regions.band(x, y)?),
        };
        let column = match self.layout {
            TableLayout::Grid => spanning(&self.column_edges, x),
            TableLayout::Tree => None,
        };

        match band {
            Band::Strip => spanning(&self.strip_hits, x).map(TableHit::Strip),
            Band::Header => column.map(TableHit::Header),
            Band::Body(shown) => match self.layout {
                TableLayout::Grid => {
                    let line = Some(self.scroll.0 + shown).filter(|&line| line < self.lines())?;
                    Some(match (self.line_place(line), column) {
                        ((_, Some(detail)), _) => TableHit::Detail(detail),
                        ((row, None), Some(column)) => TableHit::Cell(row, column),
                        ((row, None), None) => TableHit::Row(row),
                    })
                },
                TableLayout::Tree => {
                    let head = usize::from(self.tree_head.is_some());
                    let row = self.tree_scroll + shown.checked_sub(head)?;
                    (row < self.tree.len()).then_some(TableHit::Row(row))
                },
            },
        }
    }

    /// What a press on screen cell `x`, `y` lands on in the head of the query
    /// hosted over the file's text, which the head's last paint laid out in
    /// `rows`, or `None` off the query's lines and the chip row's close marks.
    ///
    /// A head at the boards' pixel sizes reads the press at the middle of its
    /// cell.
    pub fn head_hit(&self, rows: &HeadRows, x: u16, y: u16) -> Option<HeadHit> {
        if rows.query.contains(&y) {
            return Some(HeadHit::Query);
        }
        if !rows.chips.contains(&y) {
            return None;
        }

        // The head draws outside every pool, so a press on it carries no
        // pixel report and the middle of its cell stands for the pointer.
        let x = match self.pixel_box {
            Some(look) => {
                let width = u32::from(look.metrics.cell[0]);
                u32::from(x.checked_sub(look.area.x)?) * width + width / 2
            },
            None => u32::from(x),
        };
        match spanning(&self.strip_hits, x)? {
            StripHit::CloseChip(index) => Some(HeadHit::Close(index)),
            StripHit::Layout(_) => None,
        }
    }

    /// Take a paint's body height of `rows` lines, and scroll the lines to keep
    /// the cursor's line in view in it.
    ///
    /// A pane whose size moved scrolls here, where no key moved the cursor. A
    /// pane that shrank scrolls down to the cursor's line, and one that grew
    /// scrolls up as far as the lines fill it. While a run sends its rows the
    /// scroll stays, since the rows so far are not the result's.
    ///
    /// Under the tree layout the tree's rows scroll under its root row, which
    /// takes the body's first row and stays, so they fit one row fewer. A
    /// tree with no root row fits as many as the body has.
    pub fn fit_rows(&mut self, rows: u16) {
        let layout = self.shown_layout();
        let rows = match layout {
            TableLayout::Grid => rows,
            TableLayout::Tree => rows.saturating_sub(u16::from(self.tree_head.is_some())),
        };
        self.viewport.0 = rows;
        let (cursor, count) = match layout {
            TableLayout::Grid => (self.cursor_line(), self.lines()),
            TableLayout::Tree => (self.tree_cursor, self.tree.len()),
        };
        if self.result.running || cursor >= count {
            return;
        }
        let scroll = match layout {
            TableLayout::Grid => &mut self.scroll.0,
            TableLayout::Tree => &mut self.tree_scroll,
        };
        *scroll = fit_axis(cursor, *scroll, count, rows);
    }

    /// The lines a pixel body with room for `rows` rows shows.
    ///
    /// An open row's detail block takes 6 px of pads around its rows, which
    /// the 18 px pitch has no room for, so while a row is open the body shows
    /// one line fewer, down to one.
    pub fn px_lines(&self, rows: u16) -> u16 {
        match self.open() {
            Some(_) if rows > 1 => rows - 1,
            _ => rows,
        }
    }

    /// Flip the table between its grid and its tree, and answer whether it
    /// flipped.
    ///
    /// Only a JSON, NDJSON, RON, or YAML source has a tree, so a CSV, a TSV,
    /// and a database's relation keep their grid. A flip puts the grid's
    /// cursor on its cell, since the tree has no row numbers to stand on.
    pub fn toggle_layout(&mut self) -> bool {
        if !self.source.structured() {
            return false;
        }
        self.spot = GridSpot::Cell;
        self.layout = match self.layout {
            TableLayout::Grid => TableLayout::Tree,
            TableLayout::Tree => TableLayout::Grid,
        };
        if self.layout == TableLayout::Tree {
            self.refresh_tree();
        }
        true
    }

    /// Flip the tree to the grid with the grid's cursor on the cell of the
    /// value under the tree's cursor.
    ///
    /// The cell is in the value's record, under the column that shows the
    /// value. A list's element takes its list's column, a nested record the
    /// column of its first field, and a record keeps the grid cursor's column.
    /// Under the grid layout nothing changes.
    pub fn tree_to_grid(&mut self) {
        if self.layout != TableLayout::Tree {
            return;
        }
        let cell = self.tree_row().map(|row| (row.record, self.tree_column()));
        self.toggle_layout();
        if let Some((record, column)) = cell {
            self.cursor_to(Some(record), column);
        }
    }

    /// Move `editor`'s cursor to the first byte of the cell under the grid's
    /// cursor, or to the start of its row's record for a cell a query
    /// computed.
    ///
    /// The byte is one of the source's text, so `editor` must show the table's
    /// source. A row no record of the source's document holds leaves the
    /// cursor where it was.
    pub fn move_text_cursor(&self, editor: &mut EditorState) {
        let Some(offset) = self.cursor_offset() else {
            return;
        };
        let snapshot = editor.display_map.snapshot();
        let buffer = snapshot.buffer_snapshot();
        editor
            .selections
            .set_block_cursor(offset.min(buffer.rope().len()), buffer);
    }

    /// The node of the source's document under the cursor, which a sort of
    /// the file climbs from to the object or array it sorts.
    ///
    /// The grid's is the node of the cell under the cursor, or of its row's
    /// record for a cell a step computed, as the step to text lands on it.
    /// The tree's is the node of the row under the cursor, or of the nearest
    /// row above it that a document read. `None` for a row that no record of
    /// the source's document holds, as a grouped row or a row of another file.
    pub fn cursor_node(&self) -> Option<NodeRef> {
        match self.shown_layout() {
            TableLayout::Grid => self.grid_node(),
            TableLayout::Tree => self.tree_node(),
        }
    }

    /// The path of the value under the tree's cursor behind a `$`, such as
    /// `$[1].status`, or `None` under the grid layout and on a row that shows
    /// no value.
    ///
    /// A row that a document read goes by its path in the document, since `$` in
    /// a query reads that document and a filter or a sort shows its records at
    /// other places. A value that a step computed goes by its key in the record.
    /// A row that no document read, as a group, goes by its place in the result.
    pub fn tree_path(&self) -> Option<String> {
        let path = self
            .tree_row()
            .map(|row| row.path.as_str())
            .filter(|path| !path.is_empty())?;
        Some(match self.tree_place() {
            Some((node, len)) => format!("{}{}", node.path(), &path[len..]),
            None => format!("${path}"),
        })
    }

    /// Open the tree row under the cursor, or move to its first child when it
    /// is open already.
    ///
    /// A row at depth 0 opens by leaving [`Self::tree_collapsed`], and a row
    /// under one by joining [`Self::tree_expanded`]. A row that does not open
    /// stays, and the grid layout does nothing.
    pub fn expand(&mut self) {
        let Some(row) = self.tree_row() else {
            return;
        };
        if row.expanded {
            self.move_cursor(1, 0);
            return;
        }
        if !row.expandable {
            return;
        }
        let (path, depth) = (row.path.clone(), row.depth);
        match depth {
            0 => self.tree_collapsed.remove(&path),
            _ => self.tree_expanded.insert(path),
        };
        self.refresh_tree();
    }

    /// Close the tree row under the cursor, or move to its parent when it is
    /// closed already.
    ///
    /// A row at depth 0 closes by joining [`Self::tree_collapsed`], and a row
    /// under one by leaving [`Self::tree_expanded`]. A closed row at depth 0
    /// has no parent to move to, and the grid layout does nothing.
    pub fn collapse(&mut self) {
        let Some(row) = self.tree_row() else {
            return;
        };
        let (path, depth) = (row.path.clone(), row.depth);
        if row.expanded {
            match depth {
                0 => self.tree_collapsed.insert(path),
                _ => self.tree_expanded.remove(&path),
            };
            self.refresh_tree();
            return;
        }
        if let Some(parent) = self.tree_parent(self.tree_cursor) {
            self.tree_cursor = parent;
            self.clamp_tree();
        }
    }

    /// Whether result row `row` opens into detail rows, as a row does that
    /// holds a value other than null in one of the result's nested columns.
    ///
    /// A row past the result's last opens into none.
    pub fn expands(&self, row: usize) -> bool {
        let Some(row) = self.result.rows.get(row) else {
            return false;
        };
        self.result
            .columns
            .iter()
            .zip(&self.result.nested)
            .filter(|&(_, &nested)| nested)
            .any(|(column, _)| {
                shape::cell(row, column).is_some_and(|value| value.kind() != Kind::Null)
            })
    }

    /// Whether the values of result column `column` stand inside a list of their
    /// records, as the fields of the items that a `flatten` took do.
    ///
    /// The first value that a node of the file holds decides it, among the
    /// column's first [`WIDTH_SAMPLE`] values. A column with no such value, such
    /// as one that a step computed, answers false.
    pub fn reads_items(&self, column: usize) -> bool {
        let Some(column) = self.result.columns.get(column) else {
            return false;
        };
        let mut values = self
            .result
            .rows
            .iter()
            .filter_map(|row| Some((row.origin.as_ref(), shape::cell(row, column)?)))
            .take(WIDTH_SAMPLE);

        let first = values.find_map(|(record, value)| Some((record?, value.origin()?.clone())));
        first.is_some_and(|(record, node)| {
            hosted::item_around(record, &node).is_some_and(|item| item != *record)
        })
    }

    /// The open row while the result holds it.
    ///
    /// [`Self::open_row`] outlives a run, so a result too short to hold the row
    /// answers `None`.
    pub fn open(&self) -> Option<usize> {
        self.open_row.filter(|&row| row < self.result.rows.len())
    }

    /// Open the detail rows of the cursor's row from the row numbers, or put
    /// the cursor on the first column.
    ///
    /// The row opens when the cursor stands on its number, it is not open
    /// already, and it [`Self::expands`], which closes any other open row.
    /// Otherwise the cursor moves to the row's first cell.
    ///
    /// The cursor's row keeps the body line it showed on, and the view then
    /// scrolls down as far as the detail rows need to show, short of taking
    /// the cursor's row off its top.
    pub fn open_detail(&mut self) {
        let row = self.cursor.0;
        if self.spot != GridSpot::Lead || self.open() == Some(row) || !self.expands(row) {
            self.cursor_to(None, Some(0));
            return;
        }

        let shown = self.cursor_line().saturating_sub(self.scroll.0);
        self.open_row = Some(row);
        self.refresh_details();
        self.scroll.0 = self.cursor_line().saturating_sub(shown);

        let end = self.line_of(row) + self.details.len() + 1;
        let fit = end
            .saturating_sub(usize::from(self.viewport.0))
            .min(self.cursor_line());
        self.scroll.0 = self.scroll.0.max(fit);
        self.clamp_cursor();
    }

    /// Close the open row when the cursor stands on it or on one of its
    /// detail rows, and leave the cursor on its number.
    ///
    /// The row keeps the body line it showed on.
    pub fn close_detail(&mut self) {
        if self.open_row != Some(self.cursor.0) {
            return;
        }
        let shown = self.line_of(self.cursor.0).saturating_sub(self.scroll.0);
        self.open_row = None;
        self.details.clear();
        self.spot = GridSpot::Lead;
        self.scroll.0 = self.line_of(self.cursor.0).saturating_sub(shown);
        self.clamp_cursor();
    }

    /// The detail row the cursor stands on, as an index into
    /// [`Self::details`].
    ///
    /// `None` unless the open row is the cursor's own and its detail rows hold
    /// the index, so a cursor left on a detail row a run took away stands on
    /// none.
    pub fn detail(&self) -> Option<usize> {
        match self.spot {
            GridSpot::Detail(detail)
                if self.open() == Some(self.cursor.0) && detail < self.details.len() =>
            {
                Some(detail)
            },
            _ => None,
        }
    }

    /// The count of the body's lines, the result's rows and the detail rows of
    /// the open row.
    pub fn lines(&self) -> usize {
        self.result.rows.len() + self.open().map_or(0, |_| self.details.len())
    }

    /// The line result row `row` shows on, which the detail rows of an open
    /// row above it push down.
    pub fn line_of(&self, row: usize) -> usize {
        match self.open() {
            Some(open) if row > open => row + self.details.len(),
            _ => row,
        }
    }

    /// The line the cursor stands on, its detail row's while it stands on
    /// one and its row's otherwise.
    pub fn cursor_line(&self) -> usize {
        let line = self.line_of(self.cursor.0);
        self.detail().map_or(line, |detail| line + 1 + detail)
    }

    /// What `line` shows, as the result row it belongs to and, for a detail
    /// row of the open row, the detail row's index in [`Self::details`].
    ///
    /// A line past the last counts on from the last row, one row a line.
    pub fn line_place(&self, line: usize) -> (usize, Option<usize>) {
        let Some(open) = self.open() else {
            return (line, None);
        };
        match line.checked_sub(open + 1) {
            None => (line, None),
            Some(detail) if detail < self.details.len() => (open, Some(detail)),
            Some(_) => (line - self.details.len(), None),
        }
    }

    /// Put the cursor on detail row `detail` of the open row, and scroll it
    /// into view.
    ///
    /// The cursor's column becomes the nested column the detail row belongs
    /// to. With no open row, or no detail row at `detail`, the cursor stays.
    pub fn detail_to(&mut self, detail: usize) {
        let Some(open) = self.open().filter(|_| detail < self.details.len()) else {
            return;
        };
        self.set_line(self.line_of(open) + 1 + detail);
        self.clamp_cursor();
    }

    /// The shown lines of a pixel body that are detail rows, or `None` while
    /// no detail row of the open row shows.
    ///
    /// The span lies in the lines the last paint fit, from [`Self::scroll`]
    /// on, and says whether the block's first and last rows are among them,
    /// since the block's pads draw only beside a row of it that shows.
    pub fn detail_span(&self) -> Option<DetailSpan> {
        let open = self.open()?;
        let (top, shown) = (self.scroll.0, usize::from(self.viewport.0));
        let (first, end) = (open + 1, open + 1 + self.details.len());
        let (shown_first, shown_end) = (first.max(top), end.min(top + shown));
        if shown_first >= shown_end {
            return None;
        }
        Some(DetailSpan {
            first: u16::try_from(shown_first - top).ok()?,
            end: u16::try_from(shown_end - top).ok()?,
            starts: first >= top,
            ends: end <= top + shown,
        })
    }

    /// Forgets the last run, so the next pump runs the query again at once.
    ///
    /// A run starts on its own only when the table's own file or the query
    /// changes, so this is how a query sees the other files its sources read
    /// change, and how a database's table reads what the database holds now.
    pub fn run_again(&mut self) {
        self.ran = None;
    }

    /// Stops the run whose scan shows and keeps the rows it has found, answering whether
    /// one was out.
    ///
    /// Nothing starts the query again by itself. It runs after its next edit, after one
    /// of its file, and after [`Self::run_again`]. Until then [`Self::scan`] says where the
    /// run stopped.
    ///
    /// A stopped run has no write to apply. The write of the run before goes with its rows,
    /// since the query can hold another text than that run read.
    pub fn cancel_run(&mut self) -> bool {
        let Some(scan) = self.scan.as_mut().filter(|scan| !scan.stopped) else {
            return false;
        };
        scan.stopped = true;

        // The rows and the summary of the run before stand until a run finds a row.
        self.clear_once();
        self.report = None;
        self.unwritable = None;
        self.pending = None;
        self.result.running = false;

        self.clamp_cursor();
        if self.layout == TableLayout::Tree {
            self.refresh_tree();
        }
        true
    }

    /// The write the query's `into` asks for, while the rows the grid shows
    /// are the rows that write would put in its table.
    ///
    /// It is `None` while a run reads, after a run that failed, while a change
    /// of the source or the query waits to run, and for a query that writes
    /// into no table.
    pub fn pending_into(&self) -> Option<&PendingInto> {
        self.settled_summary()?.into.as_ref()
    }

    /// The file the query's `into` writes, held while the last run of the
    /// query as it stands ended clean.
    pub fn pending_output(&self) -> Option<&FileOutput> {
        self.settled_summary()?.output.as_deref()
    }

    /// The path of the file that the query's `into` previews and cannot write, as the
    /// query writes it, or `None` for a query with no such target.
    ///
    /// The preview shows what a mode would put there. A run that is reading keeps the
    /// answer of the run before, as [`Self::query_facts()`] keeps its facts.
    ///
    /// See also:
    /// - [`Self::output_refusal()`] for why the file cannot be written.
    /// - [`Self::pending_output()`] for a file that the `into` can write.
    pub fn unwritable_output(&self) -> Option<&str> {
        self.unwritable.as_deref()
    }

    /// Whether the last run left an `into` write to apply, of a table or a file.
    pub fn sink_pending(&self) -> bool {
        self.pending_into().is_some() || self.pending_output().is_some()
    }

    /// The summary of the last run, while that run read the source and the
    /// query as they stand and ended with no error.
    fn settled_summary(&self) -> Option<&Summary> {
        if self.result.running || !self.result.diagnostics.is_empty() {
            return None;
        }
        if self.wanted.is_some_and(|wanted| self.ran != Some(wanted)) {
            return None;
        }
        self.result.summary.as_ref()
    }

    /// The writes that the `set` ending the query previews in the text of the
    /// table's own file, while the last run read the query's text as it
    /// stands.
    ///
    /// It is `None` while a run reads and after a refused run, which both keep
    /// the summary of the run before, and after a stopped run, which has none. It
    /// is `None` too once the query's text changes, for a query with no `set`, and
    /// for a `set` that writes another file. A change of the file keeps the
    /// writes, so an apply rechecks them with [`WriteSet::recheck`] against a run
    /// over the file's text.
    pub fn previewed_write(&self, buffers: &BufferRegistry) -> Option<&WriteSet> {
        if self.result.running || !self.result.diagnostics.is_empty() {
            return None;
        }
        let query = buffers
            .get(self.query_buffer)?
            .read()
            .expect("buffer poisoned")
            .version();
        if self.ran.map(|(_, read)| read) != Some(query) {
            return None;
        }

        let write = self.result.summary.as_ref()?.write.as_ref()?;
        let (_, doc) = self.doc.as_ref()?;
        (*write.source == *doc.name()).then_some(write)
    }

    /// The file that the `into` ending the query previews, while the last run read
    /// the query and the table's source as they stand.
    ///
    /// [`Self::pending_output`] holds until a pump reads an edit of either, and a key
    /// can follow the edit before one does. An apply takes this one, so it never
    /// writes the file of an earlier text.
    ///
    /// See also:
    /// - [`Self::previewed_write`] for the writes that a `set` previews.
    pub fn previewed_output(&self, buffers: &BufferRegistry) -> Option<&FileOutput> {
        self.pending_output().filter(|_| self.read_last(buffers))
    }

    /// Why the `into` that ends the query cannot write the file it previews, while the
    /// last run read the query and the table's source as they stand.
    ///
    /// See also:
    /// - [`Self::previewed_output`] for a file that the `into` can write.
    pub fn output_refusal(&self, buffers: &BufferRegistry) -> Option<&Diagnostic> {
        self.unwritable.as_ref()?;
        self.refusal()
            .filter(|_| !self.result.running && self.read_last(buffers))
    }

    /// Whether the last run that started read the table's source and the query as they
    /// stand.
    fn read_last(&self, buffers: &BufferRegistry) -> bool {
        let source = self.source.buffer().and_then(|id| buffers.get(id));
        let query = buffers.get(self.query_buffer);
        self.ran == Some(versions_of(source.as_ref(), query.as_ref()))
    }

    /// The writes that a waiting apply puts into the file's text, once the run
    /// over the text as it stands has ended.
    ///
    /// They are the writes of that run, where [`WriteSet::recheck`] finds that
    /// it selects what the held preview does. Any other selection refuses the
    /// run with `E-stale`, which [`Self::refusal`] then answers.
    ///
    /// The wait also ends with no writes after a refused or a stopped run, once
    /// the keys leave the query or its text changes, and once the buffer of the
    /// file or of the query is gone. Until it ends, [`Self::held_apply`] keeps the
    /// preview and the answer is `None`.
    pub fn land_held_apply(&mut self, buffers: &BufferRegistry) -> Option<WriteSet> {
        let (asked, _) = self.held_apply.as_ref()?;
        let source = self.source.buffer().and_then(|id| buffers.get(id));
        let query = buffers.get(self.query_buffer);
        let versions = versions_of(source.as_ref(), query.as_ref());

        let stands = self.focus == TableFocus::Query
            && source.is_some()
            && query.is_some()
            && *asked == versions.1;
        if stands && (self.result.running || self.ran != Some(versions)) {
            return None;
        }

        let (_, held) = self.held_apply.take().filter(|_| stands)?;
        let fresh = self.previewed_write(buffers)?;
        let step = self
            .chips
            .iter()
            .find(|chip| chip.kind == ChipKind::Mutation)
            .map_or(Span::new(0, 0), |chip| chip.span);
        let Some(stale) = held.recheck(fresh, step) else {
            return Some(fresh.clone());
        };
        self.refuse(query.as_ref(), stale);
        None
    }

    /// Why the table's last run was refused, or `None` for a run that was not.
    ///
    /// A query hosted over a file's text shows it in its head, or in a box under
    /// the text.
    ///
    /// An `E-source` diagnostic with a place in the query concerns a source that
    /// the query reads. One with none concerns the table's own document or a read
    /// that failed, so the answer is the first of the others.
    ///
    /// It stands until the next run warns, reports its scan, sends rows, or ends.
    pub fn refusal(&self) -> Option<&Diagnostic> {
        run_marks(&self.result.diagnostics).next()
    }

    /// Why the table's source did not read in its last run, or `None` for a run that
    /// read it and for one whose [`Self::refusal`] marks the query.
    ///
    /// The grid shows the reason only in place of rows. Beside kept rows [`status`]
    /// reads it, since nothing else tells that the rows are not those of the source as
    /// it stands. A query hosted over a file's text reads it in its head for the same
    /// reason.
    ///
    /// The reason that an engine gives can take several lines. The answer is the first,
    /// which says what is wrong, since each of those places is one row tall.
    ///
    /// It stands until the next run warns, reports its scan, sends rows, or ends, as a
    /// [`Self::refusal`] does.
    pub fn unread_source(&self) -> Option<&str> {
        if self.refusal().is_some() {
            return None;
        }
        self.result.diagnostics.first()?.message.lines().next()
    }

    /// The edit of the query's text that repairs the table's last run, for a query
    /// buffer at `query_version`.
    ///
    /// A refused run offers the edit of its [`Self::refusal`]. One that ended offers
    /// to add the records that a null test left out, or else the fix of what it warned
    /// of, or else the comparison that reads the records its filters skipped.
    ///
    /// An edit holds the offsets of the text its run read, so it is `None` for
    /// a query typed since. A run that reads, or that waits for the whole document of
    /// a text that it streamed, offers the fix of its own warning alone, since any
    /// other is that of the run before.
    pub fn query_fix(&self, query_version: u64) -> Option<TextEdit> {
        let read = |version: Option<u64>| version == Some(query_version);
        if !read(self.ran.map(|(_, query)| query)) {
            return None;
        }

        let refused = !self.result.diagnostics.is_empty();
        let reported = read(self.report.as_ref().map(|&(query, _)| query));
        let fix = match !self.result.running && (refused || reported) {
            true => self.head_fix(),
            false => self.warned_fix(),
        };
        fix?.edit.clone()
    }

    /// Refuse the table's last run with `diagnostic`, as a run that sends it
    /// is refused, so [`Self::refusal`] answers it.
    ///
    /// The diagnostic marks the query in `query`, the query's buffer, while
    /// that buffer holds the text the run read. The run's rows and facts stay,
    /// but for the rows of a stream whose source `diagnostic` refuses.
    pub fn refuse(&mut self, query: Option<&SharedBuffer>, diagnostic: Diagnostic) {
        self.refuse_all(query, vec![diagnostic]);
    }

    /// Refuse the table's last run with `diagnostics`, as [`Self::refuse`] does
    /// with one.
    ///
    /// A refusal that has none of the [`run_marks`] concerns the source, and the
    /// grid shows it only in place of rows. A stream can send rows ahead of the
    /// fault in its source, so they go, and the next run-loop turn returns the
    /// pages they held to the kernel.
    fn refuse_all(&mut self, query: Option<&SharedBuffer>, diagnostics: Vec<Diagnostic>) {
        self.publish_current(query, &diagnostics);

        self.refused_at = run_marks(&diagnostics)
            .next()
            .map(|refusal| message::place(&self.ran_query, refusal.span.start));
        let marks_query = self.refused_at.is_some();
        if !marks_query && self.streamed.take().is_some() {
            self.result = TableResult::default();
            self.clamp_cursor();
            self.refresh_tree();
            alloc_trim::request();
        }

        self.result.diagnostics = diagnostics;
        self.result.running = false;
        self.scan = None;
        self.unwritable = None;
    }

    /// What the last run that ended kept of the file's records, which the head
    /// of a query hosted over the file's text counts, or `None` before a run
    /// over a file's document ends.
    ///
    /// A run that is reading keeps the facts of the run before, though it
    /// empties [`Self::result`] as its first rows arrive, so a count drawn from
    /// them holds still while a run is out. So does a run that is refused before its
    /// end, and one that [`Self::cancel_run`] stops.
    ///
    /// A clear of a hosted query leaves the text whole, so this answers `None`
    /// while the last run that ended read the query before the clear. The
    /// blank query's own run kept every record, and its facts stand while a
    /// run of a query typed since is out.
    ///
    /// A run over a large file can show its first matches in the text while it is out. The
    /// facts of the run before then count nothing on the screen, so this answers `None` until
    /// the next run ends.
    pub fn query_facts(&self) -> Option<QueryFacts> {
        let (query, facts) = self.query_facts?;
        self.outlasts_clears(query).then_some(facts)
    }

    /// What the last run that ended says beside its rows, or `None` before a run
    /// over a file's document ends.
    ///
    /// It stands while a run is out and after a run that is refused before its
    /// end. A clear takes it back, as it does [`Self::query_facts`], and so do the first
    /// matches that a later run shows in the text. So does a stop by
    /// [`Self::cancel_run`], since the report says nothing of the stopped run.
    pub fn run_report(&self) -> Option<&RunReport> {
        let (query, report) = self.report.as_ref()?;
        self.outlasts_clears(*query).then_some(report)
    }

    /// How far the table's run has read, or `None` for a run over a small source, one
    /// that has not been out for long, and once the run has ended.
    ///
    /// The rows that [`Self::result`] holds are those that the run kept up to there.
    /// Until the run has kept one they are the rows of the run before.
    ///
    /// A run that [`Self::cancel_run`] stopped keeps its scan until the next run starts. The
    /// rows are its own then, also where it has kept none.
    ///
    /// See also:
    /// - [`Self::scans`] for a run that is out.
    /// - [`Stoat::scan_limits`] for the size of a source whose run reports.
    pub fn scan(&self) -> Option<&Scan> {
        self.scan.as_ref()
    }

    /// Whether a run is out that says how far it has read, which [`Self::cancel_run`] can
    /// stop.
    pub fn scans(&self) -> bool {
        self.scan.is_some_and(|scan| !scan.stopped)
    }

    /// The word for one of the records that [`Self::scan`] counts, for
    /// [`Scan::words`].
    ///
    /// The records of an NDJSON file stand one to a line, so they count as lines.
    pub fn scan_noun(&self) -> &'static str {
        match self.source.format() {
            Some(SourceFormat::Ndjson) => "line",
            _ => "record",
        }
    }

    /// Whether the text that the query is hosted over shows the records that the last
    /// run skipped, or `None` where it has none that it could show.
    ///
    /// Only a text that the query shapes can. A table view has no text, and neither the
    /// result of a query that regroups the records nor the preview of its writes is the
    /// file's text. A text whose kept records share a line shows whole.
    ///
    /// It holds still while the next run is out, as [`Self::run_report`] does.
    pub fn skips_shown(&self) -> Option<bool> {
        let shapes = self.shaped.is_some() && !self.flat;
        let places = shapes && self.run_report().is_some_and(|report| report.in_place);
        places.then_some(self.show_skipped)
    }

    /// Whether the text that the query is hosted over shows what a run had found before its
    /// end.
    ///
    /// It does so while the run is out, once the reader has stopped it, and after a refusal.
    fn shows_partial(&self) -> bool {
        matches!(self.shaped, Some((.., Some(_))))
    }

    /// Whether no clear of the query came after `version` of it.
    fn outlasts_clears(&self, version: u64) -> bool {
        self.blanked.is_none_or(|blank| version >= blank)
    }

    /// Whether the last run that started has ended with rows, so that
    /// [`Self::result`] holds all of them.
    ///
    /// One that streamed its rows does once the table adopts the whole document of the
    /// text.
    fn run_ended(&self) -> bool {
        self.rows_ended() && self.streamed.is_none()
    }

    /// Whether the last run that started has sent all its rows, which can still be
    /// nodes of the stream that [`Self::streamed`] holds the text of.
    ///
    /// A run that is refused never does, but for one whose `into` cannot write the
    /// target it previews.
    fn rows_ended(&self) -> bool {
        let result = &self.result;
        !result.running
            && result.summary.is_some()
            && (result.diagnostics.is_empty() || self.unwritable.is_some())
    }

    /// The Ghost Lines of the query hosted over the file's text, which its head
    /// shows after the query's own lines, and which are no part of its text.
    ///
    /// They are the queries that ran over the file before while
    /// [`Self::shows_history`] holds. Else they are the clause that the selected
    /// row of the open Value Menu writes into the query, or none.
    pub fn ghosts(&self) -> Vec<String> {
        match self.shows_history() {
            true => self.recent.clone(),
            false => self.ghost().into_iter().collect(),
        }
    }

    /// Whether the query is empty, has the keys, and lists the newest queries
    /// that ran over the file.
    ///
    /// The query keeps its own line and the caret on it, which the first of the
    /// [`Self::ghosts`] then shares.
    pub fn shows_history(&self) -> bool {
        !self.recent.is_empty() && self.value_menu.is_none()
    }

    /// The clause that the selected row of the open Value Menu writes into the
    /// query, or `None` while no Value Menu is open and on a row that writes no
    /// clause, such as [`ValueEntry::CopyPath`].
    ///
    /// The clause stays out of the query's text until Enter carries the row out.
    fn ghost(&self) -> Option<String> {
        let menu = self.value_menu.as_ref()?;
        menu.clause(*menu.entries.get(menu.selected)?)
    }

    /// The words in a corner of the table's Query Editor.
    ///
    /// They give the query's language and the kind of the table's frame. The
    /// query of a [`Self::drilled`] table says there which record of a result it
    /// reads the source records of, such as `drilled from group 1`. A query that
    /// lists the file's history, by [`Self::shows_history`], says that first.
    ///
    /// A table view sets them in its query's bottom right corner, and a query
    /// hosted over a file's text in its top right corner.
    pub fn corner_label(&self) -> Cow<'static, str> {
        if self.shows_history() {
            return Cow::Borrowed("query history \u{b7} this file");
        }
        let Some(drilled) = &self.drilled else {
            return Cow::Borrowed(query_label(self.frame));
        };
        let made = match drilled.keyword {
            "aggregate" => "row",
            "distinct" => "record",
            _ => "group",
        };
        Cow::Owned(format!("drilled from {made} {}", drilled.record))
    }

    /// Whether a write of the table, an apply or an import, has yet to land.
    ///
    /// [`Self::pending_into`] and [`Self::pending_output`] still answer while
    /// the write runs, so a caller that offers to start a write checks this
    /// too.
    pub fn writing(&self) -> bool {
        self.write.is_some() || self.export.is_some()
    }

    /// The join sides that the view's catalog holds, which the box under its
    /// grid reads, or `None` with no pick or no catalog.
    pub fn join(&self) -> Option<&(JoinSide, Option<JoinSide>)> {
        self.catalog.as_ref()?.join.as_ref()
    }

    /// The editor that takes the pane's editor keys and holds its mode, the
    /// query's while the query holds the focus and the cell editor's while it
    /// does.
    ///
    /// The grid, the Column Menu, and the catalog panel take no editor keys,
    /// so they answer `None`.
    pub fn focused_editor(&self) -> Option<EditorId> {
        match self.focus {
            TableFocus::Query => Some(self.query_editor),
            TableFocus::Cell => self.cell_edit.as_ref().map(|edit| edit.input.editor_id),
            TableFocus::Grid | TableFocus::Menu | TableFocus::Catalog => None,
        }
    }

    /// Whether a grid cell that holds a record or a list shows its
    /// [`shape::preview`] rather than its count or an ellipsis in braces.
    ///
    /// A database's relation previews them whether or not DuckDB ran its
    /// query, as the StructTable board draws a STRUCT and a list. A file's
    /// table keeps the count and the ellipsis, as the StructRaw board draws a
    /// JSON file's list.
    pub fn previews(&self) -> bool {
        matches!(self.source, TableSource::Database { .. })
    }

    /// Whether the table's cells can take an edit, as far as the table as a
    /// whole decides it.
    ///
    /// It holds for a file whose buffer writes back to it and whose rows each
    /// stand for a record of it. A CSV or TSV file takes edits in its table
    /// view, and a JSON, NDJSON, RON, or YAML file in the rows that a hosted
    /// `flatten` shows in place of its text. A database's relation takes none.
    ///
    /// Whether the rows are current and the cursor stands on a field is left
    /// to [`Self::editable_cell`], which a paint that reads this would
    /// otherwise see flip on every run.
    pub fn editable(&self, buffers: &BufferRegistry) -> bool {
        self.standing_refusal(buffers).is_none()
    }

    /// The value of the source under the cursor and the text a cell editor over
    /// it starts from, or why the cell takes no edit.
    ///
    /// The cell takes one only when [`Self::editable`] holds, the rows were
    /// read from the text the buffer holds now, and the cursor's row and its
    /// cell each come from a record and a field of that text.
    ///
    /// The text reads a quoted field or string as its content, with no quotes.
    /// Any other value of a JSON, NDJSON, RON, or YAML file reads as the file
    /// spells it, and a YAML null with no text of its own as nothing.
    ///
    /// Of the values of such a file, a list, a record, and a tagged value take no
    /// edit. Neither does a value that a YAML alias or merge key brought in, whose
    /// text stands at its anchor, nor one that [`style::replace_value`] finds no
    /// place for.
    pub fn editable_cell(&self, buffers: &BufferRegistry) -> Result<CellTarget, CellRefusal> {
        if let Some(refusal) = self.standing_refusal(buffers) {
            return Err(refusal);
        }
        let version = self
            .source
            .buffer()
            .and_then(|buffer| buffers.get(buffer))
            .map(|buffer| buffer.read().expect("buffer poisoned").version());
        let doc = self
            .doc
            .as_ref()
            .filter(|(read, _)| Some(*read) == version)
            .filter(|_| self.ran.map(|(source, _)| source) == version)
            .map(|(_, doc)| doc)
            .ok_or(CellRefusal::Stale)?;

        let read_here = |node: &NodeRef| Arc::ptr_eq(node.doc(), doc);
        let row = self
            .result
            .rows
            .get(self.cursor.0)
            .filter(|row| row.origin.as_ref().is_some_and(read_here))
            .ok_or(CellRefusal::NoCell)?;
        let cell = self
            .result
            .columns
            .get(self.cursor.1)
            .and_then(|column| shape::cell(row, column))
            .ok_or(CellRefusal::NoCell)?;
        let node = cell
            .origin()
            .filter(|&node| read_here(node))
            .ok_or(CellRefusal::NoCell)?;
        let seed = match doc.format() {
            Format::Delimited(_) => csv::content(node.text()).into_owned(),
            Format::Json(_) | Format::Ron | Format::Yaml => {
                value_seed(node).ok_or(CellRefusal::NoCell)?
            },
        };
        Ok(CellTarget {
            node: node.clone(),
            seed,
        })
    }

    /// Why the table as a whole takes no cell edit, or `None` when it takes
    /// one, as [`Self::editable`] reads it.
    fn standing_refusal(&self, buffers: &BufferRegistry) -> Option<CellRefusal> {
        let TableSource::File { buffer, format } = self.source else {
            return Some(CellRefusal::Database);
        };
        if self.frame != FrameKind::Raw {
            return Some(CellRefusal::QueryResult);
        }
        if format.structured() && !self.covers_text() {
            return Some(CellRefusal::Structured(format));
        }
        buffers.read_only(buffer).map(CellRefusal::ReadOnly)
    }

    /// Opens the Column Menu on the cursor's column and gives it the keys, or
    /// opens nothing with no column under the cursor.
    ///
    /// [`MenuEntry::ShowHidden`] is listed only while a column is hidden.
    pub fn open_menu(&mut self) {
        let column = self.cursor.1;
        let Some(cells) = self.result.columns.get(column) else {
            return;
        };
        let distinct: HashSet<Value> = self
            .result
            .rows
            .iter()
            .take(MENU_DISTINCT_ROWS)
            .filter_map(|row| shape::cell(row, cells))
            .collect();

        let mut entries = vec![
            MenuEntry::Equal,
            MenuEntry::NotEqual,
            MenuEntry::Contains,
            MenuEntry::In,
            MenuEntry::SortUp,
            MenuEntry::SortDown,
            MenuEntry::GroupBy,
            MenuEntry::Hide,
        ];
        if !self.hidden.is_empty() {
            entries.push(MenuEntry::ShowHidden);
        }
        self.menu = Some(ColumnMenu {
            column,
            selected: 0,
            entries,
            distinct: distinct.len(),
        });
        self.focus = TableFocus::Menu;
    }

    /// Closes the Column Menu or the Value Menu and gives the keys back to the
    /// grid, or to the text a Value Menu opened over.
    pub fn close_menu(&mut self) {
        self.menu = None;
        self.value_menu = None;
        self.focus = TableFocus::Grid;
    }

    /// Selects the open menu's next entry, or its previous one when `forward`
    /// is unset, wrapping past either end.
    ///
    /// The Value Menu takes the step while it is open, and the Column Menu
    /// otherwise.
    pub fn step_menu(&mut self, forward: bool) {
        let (selected, count) = match (self.value_menu.as_mut(), self.menu.as_mut()) {
            (Some(menu), _) => (&mut menu.selected, menu.entries.len()),
            (None, Some(menu)) => (&mut menu.selected, menu.entries.len()),
            (None, None) => return,
        };
        *selected = match forward {
            true => (*selected + 1) % count,
            false => (*selected + count - 1) % count,
        };
    }

    /// The text of `entry`'s row in the Column Menu.
    ///
    /// The two filters show the literal of the value under the cursor, or
    /// `missing` for a cell the row lacks.
    pub fn menu_label(&self, entry: MenuEntry) -> String {
        let subject = self.menu_subject();
        let value = || match subject.as_ref().and_then(|(_, value)| value.as_ref()) {
            Some(value) => edit::literal(value),
            None => "missing".to_string(),
        };
        match entry {
            MenuEntry::Equal => format!("=  {}", value()),
            MenuEntry::NotEqual => format!("\u{2260}  {}", value()),
            MenuEntry::Contains => "contains \u{2026}".to_string(),
            MenuEntry::In => "in ( pick values \u{2026} )".to_string(),
            MenuEntry::SortUp => "sort \u{25b2}".to_string(),
            MenuEntry::SortDown => "sort \u{25bc}".to_string(),
            MenuEntry::GroupBy => {
                let name = subject.as_ref().map_or("", |(column, _)| &column.name);
                format!("group by {name}")
            },
            MenuEntry::Hide => "hide column".to_string(),
            MenuEntry::ShowHidden => match self.hidden.len() {
                1 => "show 1 hidden column".to_string(),
                count => format!("show {count} hidden columns"),
            },
        }
    }

    /// The step `entry` adds to the query, or [`None`] for an entry that
    /// writes no step, or with no menu open.
    ///
    /// A `contains` and an `in` step leave their text and their list empty for
    /// the user to type.
    ///
    /// The tally of a group step is called `count`, or `count2` on a column
    /// whose last key is `count`, so the key and the tally never share a name.
    pub fn menu_step(&self, entry: MenuEntry) -> Option<String> {
        let (column, value) = self.menu_subject()?;
        let name = &edit::column_text(&column.name, self.alias.as_deref());
        let step = match entry {
            MenuEntry::Equal => edit::filter_step(name, false, value.as_ref()),
            MenuEntry::NotEqual => edit::filter_step(name, true, value.as_ref()),
            MenuEntry::Contains => format!("filter text.contains \"\" {name}"),
            MenuEntry::In => format!("filter {name} in []"),
            MenuEntry::SortUp => format!("sort {{{name}}}"),
            MenuEntry::SortDown => format!("sort {{-{name}}}"),
            MenuEntry::GroupBy => {
                let taken = column.path.last().is_some_and(|key| &**key == "count");
                let tally = if taken { "count2" } else { "count" };
                format!("group {{{name}}} (aggregate {{{tally} = count this}})")
            },
            MenuEntry::Hide | MenuEntry::ShowHidden => return None,
        };
        Some(step)
    }

    /// Leaves the column `name` out of the grid at once, keeping the cursor on
    /// a column.
    pub fn hide_column(&mut self, name: String) {
        self.result.columns.retain(|column| column.name != name);
        self.hidden.push(name);
        self.result.keys = key_columns(&self.result.columns, &self.result.rows);
        self.fit_widths();
        self.refresh_details();
        self.clamp_cursor();
    }

    /// Brings back every hidden column, which the next pump's run lists again.
    ///
    /// The run lists them because a result with no rows has its columns only
    /// from its run's header.
    pub fn show_hidden(&mut self) {
        self.hidden.clear();
        self.run_again();
    }

    /// The Column Menu's column and the value of its cell on the cursor's row,
    /// [`None`] for a cell the row lacks.
    fn menu_subject(&self) -> Option<(&Column, Option<Value>)> {
        let column = self.result.columns.get(self.menu.as_ref()?.column)?;
        let value = self
            .result
            .rows
            .get(self.cursor.0)
            .and_then(|row| shape::cell(row, column));
        Some((column, value))
    }

    /// Keep the cursor inside the result, and the view on the cursor's line
    /// with no space past the last line.
    fn clamp_cursor(&mut self) {
        let rows = self.result.rows.len();
        let columns = self.result.columns.len();
        self.cursor = (
            self.cursor.0.min(rows.saturating_sub(1)),
            self.cursor.1.min(columns.saturating_sub(1)),
        );
        self.scroll = (
            fit_axis(
                self.cursor_line(),
                self.scroll.0,
                self.lines(),
                self.viewport.0,
            ),
            fit_axis(self.cursor.1, self.scroll.1, columns, self.viewport.1),
        );
    }

    /// Put the cursor on `line`, by [`Self::line_place`].
    ///
    /// A detail row takes the cursor to its nested column. A row's line keeps
    /// a cursor on the row numbers there and puts any other on the row's cell.
    fn set_line(&mut self, line: usize) {
        match self.line_place(line) {
            (row, Some(detail)) => {
                self.cursor = (row, self.details[detail].column);
                self.spot = GridSpot::Detail(detail);
            },
            (row, None) => {
                self.cursor.0 = row;
                if self.spot != GridSpot::Lead {
                    self.spot = GridSpot::Cell;
                }
            },
        }
    }

    /// Fill [`Self::details`] with the detail rows of the open row, and keep a
    /// cursor on a detail row on one of them.
    ///
    /// The rows stay as they are while the result does not hold the open row.
    /// A cursor past the last detail row moves to the last, and one whose row
    /// has no detail row left moves to the row's cell.
    fn refresh_details(&mut self) {
        let Some(row) = self.open() else {
            return;
        };
        let result = &self.result;
        self.details = detail::rows(&result.columns, &result.engine, &result.rows[row]);

        let GridSpot::Detail(detail) = self.spot else {
            return;
        };
        match self.details.len().checked_sub(1) {
            Some(last) => self.set_line(self.line_of(row) + 1 + detail.min(last)),
            None => self.spot = GridSpot::Cell,
        }
    }

    /// The tree row under the cursor, or `None` under the grid layout or with
    /// no tree rows.
    fn tree_row(&self) -> Option<&TreeRow> {
        match self.layout {
            TableLayout::Tree => self.tree.get(self.tree_cursor),
            TableLayout::Grid => None,
        }
    }

    /// The tree row of the record or list that holds tree row `at`, or `None`
    /// for a record's own row.
    fn tree_parent(&self, at: usize) -> Option<usize> {
        let parent = self.tree.get(at)?.depth.checked_sub(1)?;
        self.tree[..at].iter().rposition(|row| row.depth == parent)
    }

    /// The column of the grid cell that shows the value of the tree row under
    /// the cursor, as [`Self::steps_column`] gives it, or `None` for a record's
    /// own row.
    fn tree_column(&self) -> Option<usize> {
        // A lone record's root row is the record, the parent of the rows at
        // depth 0, so their labels are steps too.
        let record = self
            .tree_head
            .as_ref()
            .filter(|_| self.tree_root == TreeRoot::Record);
        let chain: Vec<&TreeRow> =
            iter::successors(Some(self.tree_cursor), |&at| self.tree_parent(at))
                .filter_map(|at| self.tree.get(at))
                .chain(record)
                .collect();
        // A row's label is its key, unless its parent is a list.
        let steps: Vec<Option<&str>> = chain
            .windows(2)
            .rev()
            .map(|pair| (pair[1].value_kind != Kind::List).then_some(pair[0].label.as_str()))
            .collect();
        self.steps_column(&steps)
    }

    /// The column of the grid cell that shows the value at `steps` below its
    /// record, each step a field's key or `None` for a list's element.
    ///
    /// A value takes the column of the deepest field along its steps that has
    /// one. A list is one column, and so is a record too deep to spread, so
    /// the values inside either take its column. A nested record spreads into
    /// a column for each of its fields, so one with no column along its steps
    /// takes the first of its fields' columns. The record itself, with no
    /// steps, takes none.
    fn steps_column(&self, steps: &[Option<&str>]) -> Option<usize> {
        let keys: Vec<&str> = steps.iter().map_while(|step| *step).collect();
        let starts = |column: &Column, keys: &[&str]| {
            column
                .path
                .iter()
                .map(|key| &**key)
                .take(keys.len())
                .eq(keys.iter().copied())
        };
        let columns = &self.result.columns;

        let field = (1..=keys.len()).rev().find_map(|len| {
            columns
                .iter()
                .position(|column| column.path.len() == len && starts(column, &keys[..len]))
        });
        if field.is_some() || keys.is_empty() {
            return field;
        }
        columns.iter().position(|column| starts(column, &keys))
    }

    /// Keep the tree's cursor on one of its rows, and the tree's view on the
    /// cursor with no space past its last row.
    fn clamp_tree(&mut self) {
        let rows = self.tree.len();
        self.tree_cursor = self.tree_cursor.min(rows.saturating_sub(1));
        self.tree_scroll = fit_axis(self.tree_cursor, self.tree_scroll, rows, self.viewport.0);
    }

    /// Walk [`Self::result`] into [`Self::tree`] and its [`Self::tree_head`]
    /// again, with the paths the tree shows closed and open, and keep the
    /// cursor on a row once no run is sending rows.
    ///
    /// A result of more than [`TREE_RECORD_LIMIT`] rows walks that many, and a
    /// last row counts the rest. The cursor waits for a run's end, as the
    /// grid's does, so a run's first batch does not pull it in.
    ///
    /// [`Self::tree_marks`] is set here rather than where the document
    /// arrives, so the mark column shows or hides with the rows it marks.
    fn refresh_tree(&mut self) {
        let result = &self.result;
        self.tree_root = shape::tree_root(&result.rows);
        self.tree_head = shape::root_row(&result.rows);
        let mut tree = shape::tree_rows(
            &result.rows,
            &result.columns,
            &self.tree_collapsed,
            &self.tree_expanded,
            TREE_RECORD_LIMIT,
        );
        let more = result.rows.len().saturating_sub(TREE_RECORD_LIMIT);
        if more > 0 {
            tree.push(TreeRow {
                depth: 0,
                label: String::new(),
                tag: None,
                kind: String::new(),
                value: format!(
                    "\u{2026} {} \u{b7} filter to narrow",
                    counted(more, "more record")
                ),
                spans: Vec::new(),
                comment: None,
                note: None,
                path: String::new(),
                expandable: false,
                expanded: false,
                record: TREE_RECORD_LIMIT,
                column: None,
                value_kind: Kind::Null,
                recovered: false,
            });
        }
        self.tree = tree;
        self.tree_marks = self
            .doc
            .as_ref()
            .is_some_and(|(_, doc)| !doc.problems().is_empty());
        if !self.result.running {
            self.clamp_tree();
        }
    }

    /// Whether the table runs nothing on this pump.
    ///
    /// A parked table rests until it takes its pane back. A JSON, NDJSON, RON,
    /// or YAML file's parked table also runs while its query holds the keys or
    /// any text, since that query works over the text it is [`hosted`] behind.
    ///
    /// A [`Self::drilled`] table never rests. A query that opens on an
    /// `aggregate` has no step before it, so a drill out of its result has no
    /// text, and its pane still counts the records and says where they come from.
    fn rests(&self, buffers: &BufferRegistry) -> bool {
        if !self.parked || self.drilled.is_some() {
            return false;
        }
        if !self.source.structured() {
            return true;
        }
        self.focus == TableFocus::Grid && self.query_blank(buffers)
    }

    /// Whether the query's text is blank, as a query with no buffer is.
    pub fn query_blank(&self, buffers: &BufferRegistry) -> bool {
        buffers.get(self.query_buffer).is_none_or(|query| {
            let query = query.read().expect("buffer poisoned");
            query.rope().chars().all(char::is_whitespace)
        })
    }

    /// The version of the query's text, 0 for a query with no buffer.
    fn query_version(&self, buffers: &BufferRegistry) -> u64 {
        let query = buffers.get(self.query_buffer);
        query.map_or(0, |query| query.read().expect("buffer poisoned").version())
    }

    /// The layout that the table's rows show in, which the cursor, the scroll,
    /// and the seek move by.
    ///
    /// A hosted table opens on the tree, which the file's text stands for, so the
    /// rows that show in place of that text are a grid whatever [`Self::layout`]
    /// holds.
    fn shown_layout(&self) -> TableLayout {
        match self.covers_text() {
            true => TableLayout::Grid,
            false => self.layout,
        }
    }

    /// Whether the rows show in place of the text that the table's query is
    /// hosted over.
    ///
    /// A table that takes its pane back stays [`Self::flattened`] until the next
    /// [`hosted::sync`]. Its seek lands before that, in the layout the pane
    /// shows, so only a parked table reads the flag.
    fn covers_text(&self) -> bool {
        self.parked && self.flattened
    }

    /// How the table shows its result, which its select chips count by.
    ///
    /// A parked table hosts its query over the file's text, which shows a
    /// record's fields as the tree does. The rows of one that is
    /// [`Self::flattened`] show as a table there.
    fn chip_layout(&self) -> Layout {
        match self.flattened || (!self.parked && self.layout == TableLayout::Grid) {
            true => Layout::Table,
            false => Layout::Text,
        }
    }

    /// Reads the `query` buffer's text once its version or the layout that its
    /// chips count by moved since the last read, coloring it by Kit's classes
    /// and listing its chips, the alias of its source, and the paths its filters
    /// read, and answers whether it read.
    ///
    /// The query buffer has no language, so the parse pipeline leaves its token
    /// channel to the table. The read runs ahead of the debounce, so the colors
    /// and the chips keep up with typing while a run waits.
    fn read_query(
        &mut self,
        query: Option<&SharedBuffer>,
        editors: &mut SlotMap<EditorId, EditorState>,
        styles: &SyntaxStyles,
    ) -> bool {
        let layout = self.chip_layout();
        let Some(query) = query else {
            return false;
        };
        let (version, text, colors) = {
            let query = query.read().expect("buffer poisoned");
            if self.query_read == Some((query.version(), layout)) {
                return false;
            }
            let colors = kit_syntax::channel(&query.snapshot, styles);
            (query.version(), query.rope().to_string(), colors)
        };
        let Some(editor) = editors.get_mut(self.query_editor) else {
            return false;
        };

        editor
            .display_map
            .set_semantic_token_channel(self.query_buffer, colors, true);
        let parsed = parser::parse(&text).node;
        let chips = chip::chips(&text, &parsed, layout);
        let remarked = self.result.columns.iter().any(|column| {
            header_marks(&self.chips, &column.name) != header_marks(&chips, &column.name)
        });
        self.chips = chips;
        self.alias = chip::row_alias(&parsed).map(str::to_string);
        self.tested_paths = chip::tested_paths(&text, &parsed);
        if remarked {
            self.fit_widths();
        }
        self.query_read = Some((version, layout));
        true
    }

    /// Starts a run of the `query` buffer's text over the table's source once
    /// the source's or the query's version moved since the last run,
    /// answering whether it started one.
    ///
    /// A file's text and version come from its buffer `source`, and a file
    /// with no buffer runs nothing. A database has no version, so its table
    /// runs for a query edit or after [`Self::run_again`].
    ///
    /// The first run starts at once. A later change waits until both versions
    /// hold still for [`TABLE_RUN_DEBOUNCE`], each change arming the wait
    /// again, so typing a query runs it once rather than once per key.
    ///
    /// A file that the workspace's [`StructuredDocs`] parses runs over the
    /// store's document of its version and reads no text, unless the store's
    /// reader had to guess what the text means. The run waits while that
    /// parse is out or waits for the text to hold still.
    ///
    /// A text over [`ScanLimits::stream_bytes`] that the table holds no document
    /// of runs as a stream, and its document follows the run. Where such a text
    /// [`splits`], the run does not wait for the store's parse, and
    /// [`Self::adopt_stored`] takes the store's document once both have ended. A
    /// query that [`may_need_whole`] waits all the same, since its job would read
    /// the text whole beside the store.
    fn refresh(
        &mut self,
        source: Option<&SharedBuffer>,
        query: Option<&SharedBuffer>,
        context: &RunContext<'_>,
    ) -> bool {
        let RunContext {
            executor,
            redraw,
            structured,
            clock,
            limits,
            ..
        } = context;
        let versions = versions_of(source, query);
        let (source_version, _) = versions;
        if self.ran == Some(versions) {
            return false;
        }
        if self.ran.is_some() && self.wanted != Some(versions) {
            self.wanted = Some(versions);
            let timer = executor.timer(TABLE_RUN_DEBOUNCE);
            self.debounce
                .arm(executor.spawn_with_redraw(Arc::clone(redraw), timer));
            return false;
        }
        // The wait for the store's parse sits after the debounce arms and
        // before it is taken. The two debounces then run side by side, and one
        // that fired during the parse still starts the run.
        let shared = match &self.source {
            TableSource::File { buffer, .. } => structured.shared(*buffer, source_version),
            TableSource::Database { .. } => SharedDoc::Absent,
        };
        let stored = matches!(shared, SharedDoc::Parsing);
        let large = match (&self.source, source) {
            (TableSource::File { format, .. }, Some(source)) => {
                let source = source.read().expect("buffer poisoned");
                source.rope().len() > limits.stream_bytes && splits(*format, source.rope())
            },
            _ => false,
        };
        let query = query.map_or_else(String::new, |query| {
            query.read().expect("buffer poisoned").rope().to_string()
        });
        if stored && (!large || may_need_whole(&query)) {
            return false;
        }
        if self.ran.is_some() && self.debounce.poll(redraw).is_none() {
            return false;
        }

        // A document whose reader had to guess is left for the job to read
        // again, so the run refuses it as it refuses any text it reads.
        if let SharedDoc::Parsed(doc) = shared
            && doc.guessed().is_none()
        {
            self.doc = Some((source_version, doc));
        }

        let input = match (&self.source, source) {
            (TableSource::File { format, .. }, Some(source)) => {
                let rope = source.read().expect("buffer poisoned").rope().clone();
                let doc = self
                    .doc
                    .as_ref()
                    .filter(|(read, _)| *read == source_version)
                    .map(|(_, doc)| Arc::clone(doc));
                JobInput::File {
                    streams: doc.is_none() && rope.len() > limits.stream_bytes,
                    stored,
                    rope,
                    name: self.name.clone(),
                    format: *format,
                    doc,
                }
            },
            (TableSource::File { .. }, None) => return false,
            (TableSource::Database { path, relation }, _) => JobInput::Database {
                path: path.clone(),
                relation: relation.clone(),
            },
        };

        self.ran_query.clone_from(&query);
        let job = Job {
            input,
            query,
            sources: context.sources(&self.source),
            version: source_version,
            matches: self.source.structured(),
            clock: *clock,
            limits: *limits,
        };
        self.started = Some(executor.now());
        self.pending = Some(PendingRun::start(executor, job, redraw));
        self.ran = Some(versions);
        self.streamed = None;
        self.result.running = true;
        self.scan = None;
        true
    }

    /// Takes in every message the pending run has sent, answering whether
    /// there was one.
    ///
    /// Batches of rows with no other message between them go in as one, since
    /// taking rows in measures the columns again.
    ///
    /// A diagnostic about the query pins to `query`, the query's buffer.
    fn drain(&mut self, query: Option<&SharedBuffer>) -> bool {
        let mut took = false;
        let mut waiting = Vec::new();
        loop {
            let Some(pending) = self.pending.as_mut() else {
                return took;
            };
            let received = pending.rx.try_recv();
            took |= received.is_ok();
            if let Ok(TableMsg::Event(Event::Rows(rows))) = received {
                waiting.extend(rows);
                continue;
            }

            if !waiting.is_empty() {
                let rows = mem::take(&mut waiting);
                self.take_in(TableMsg::Event(Event::Rows(rows)), query);
            }
            match received {
                Ok(message) => self.take_in(message, query),
                Err(TryRecvError::Empty) => return took,
                Err(TryRecvError::Disconnected) => {
                    // A held run stays out after its job, and a stop has to know then
                    // whether the run has sent rows.
                    if !self.result.running {
                        self.pending = None;
                    }
                    return took;
                },
            }
        }
    }

    /// Set [`Self::took`] from the run's start to `now` once the run has sent all
    /// its rows.
    ///
    /// A refused run leaves the summary of the run before and its
    /// diagnostics, so its time is not taken.
    fn settle_time(&mut self, now: Instant) {
        if !self.rows_ended() {
            return;
        }
        if let Some(started) = self.started.take() {
            self.took = Some(now.saturating_duration_since(started));
        }
    }

    fn take_in(&mut self, message: TableMsg, query: Option<&SharedBuffer>) {
        match message {
            TableMsg::Loaded(doc) if self.streamed.is_some() => self.adopt(doc),
            TableMsg::Loaded(doc) => self.doc = self.ran.map(|(source, _)| (source, doc)),
            TableMsg::Streamed(text) => {
                self.streamed = Some(text);
                self.doc = None;
            },
            TableMsg::Relation(info) => self.relation = Some(info),
            TableMsg::Planned {
                resolved,
                keeps_provenance,
                query,
                regrouped,
                scans,
            } => {
                self.resolved = resolved;
                self.frame = match keeps_provenance {
                    true => self.source.own_frame(),
                    false => FrameKind::Query,
                };
                self.planned = Some((query, regrouped));
                self.reads_scan = scans;
            },
            TableMsg::Refused(diagnostics) => self.refuse_all(query, diagnostics),
            TableMsg::Header(columns) => {
                self.clear_once();
                self.result.counted = columns.clone();
                self.set_columns(columns);
            },
            TableMsg::Gaps(gaps) => {
                self.clear_once();
                self.result.gaps = gaps;
            },
            TableMsg::Moves(moves) => {
                self.clear_once();
                self.result.moves = moves;
            },
            TableMsg::Parts(parts) => {
                self.clear_once();
                self.result.parts = parts;
            },
            TableMsg::Skips(skips) => {
                self.clear_once();
                self.result.skips = skips;
            },
            TableMsg::Steps(steps) => {
                self.clear_once();
                self.result.steps = steps;
            },
            TableMsg::Values(values) => {
                if let Some((_, report)) = &mut self.report {
                    report.values = Some(values);
                }
            },
            TableMsg::Event(Event::Pushed(pushed)) => {
                self.clear_once();
                self.result.engine = pushed
                    .types
                    .iter()
                    .map(|(path, text)| {
                        let ty = DuckType::parse(text);
                        EngineType {
                            path: path.clone(),
                            tag: ty.tag(),
                            ty,
                        }
                    })
                    .collect();
                if pushed.whole {
                    self.result.types = pushed.types;
                }
                self.fit_widths();
            },
            TableMsg::Event(Event::Rows(rows)) => {
                self.clear_once();
                let result = &mut self.result;
                let counted = result.rows.len();
                result.rows.extend(rows);

                let whole: Vec<Vec<Arc<str>>> = result
                    .engine
                    .iter()
                    .map(|engine| engine.path.clone())
                    .collect();
                shape::extend_columns(&mut result.counted, &result.rows, counted, &whole);
                let columns = result.counted.clone();
                self.set_columns(columns);
            },
            TableMsg::Unwritable(summary, refusal) => {
                let target = summary
                    .output
                    .as_ref()
                    .map(|output| Arc::clone(&output.path));
                self.finish(summary);
                self.refuse(query, refusal);
                self.unwritable = target;
            },
            TableMsg::Event(Event::Done(summary)) => self.finish(summary),
            TableMsg::Event(Event::Progress(_)) => {},
            TableMsg::Scanning(scan) => {
                self.clear_marks();
                self.scan = Some(scan);
            },
            TableMsg::Event(Event::Warning(warning)) => {
                self.clear_marks();
                self.result.warnings.push(warning);
                let warnings = self.result.warnings.clone();
                self.publish_current(query, &warnings);
            },
            TableMsg::Event(Event::Error(error)) => self.refuse(query, error),
        }
    }

    /// Take in `summary`, the end of a run that has sent all its rows.
    ///
    /// Each name of [`Self::hidden`] that the rows have no column for goes here,
    /// where all the columns are known.
    fn finish(&mut self, summary: Summary) {
        self.clear_once();
        self.result.summary = Some(summary);
        self.result.running = false;
        self.scan = None;
        self.unwritable = None;

        if !self.result.rows.is_empty() {
            let counted = &self.result.counted;
            self.hidden
                .retain(|name| counted.iter().any(|column| column.name == *name));
        }

        if self.streamed.is_none() {
            self.count_facts();
            self.make_report();
        }

        if self.open_row.is_some_and(|row| !self.expands(row)) {
            self.open_row = None;
            self.details.clear();
            if matches!(self.spot, GridSpot::Detail(_)) {
                self.spot = GridSpot::Cell;
            }
        }
    }

    /// Settle a streamed run on the document that the structured store read from
    /// the same text, once both the run and the store's parse have ended,
    /// answering whether it did.
    ///
    /// The rows move onto the document as [`Self::adopt`] moves them. A document
    /// whose reader had to guess refuses the run instead, as a job's own whole
    /// read does, since a `take` can end the stream ahead of the guess.
    ///
    /// The run loop makes one pass for each wake, and either end can come last.
    /// The pump calls this after [`Self::drain`], so the pass that takes in the
    /// end of a run finds a document that landed while the run was out.
    fn adopt_stored(
        &mut self,
        source: Option<&SharedBuffer>,
        query: Option<&SharedBuffer>,
        structured: &StructuredDocs,
    ) -> bool {
        let TableSource::File { buffer, .. } = self.source else {
            return false;
        };
        let versions = versions_of(source, query);
        match self.stored_doc(structured.shared(buffer, versions.0), versions) {
            Some(Ok(doc)) => self.adopt(doc),
            Some(Err(guess)) => {
                let message = format!("{}: {guess}", self.name);
                self.refuse(
                    query,
                    Diagnostic::new(Code::Source, Span::new(0, 0), message),
                );
            },
            None => return false,
        }
        true
    }

    /// The whole document of the text that the last run streamed, or the place
    /// where its reader had to guess, as [`guess`] words it.
    ///
    /// `shared` is what the store holds of the source at the first of `versions`,
    /// the versions of the source and the query that the table stands over.
    ///
    /// It is `None` until the run has sent all its rows and the store's parse has
    /// landed. It is `None` too for a run of other versions, whose rows the next
    /// run replaces, and after a refused run, which keeps the summary of the run
    /// before.
    fn stored_doc(
        &self,
        shared: SharedDoc,
        versions: (u64, u64),
    ) -> Option<Result<Arc<Doc>, String>> {
        if self.streamed.is_none() || !self.rows_ended() || self.ran != Some(versions) {
            return None;
        }

        let SharedDoc::Parsed(doc) = shared else {
            return None;
        };
        Some(match guess(&doc) {
            Some(guess) => Err(guess),
            None => Ok(doc),
        })
    }

    /// Move the rows of a streamed run onto `doc`, the whole document of the
    /// text it streamed, so the cursor, cell edits, the counts and the text a
    /// query is hosted over read the file's nodes.
    ///
    /// The run read the chunks of its rows on the pool, so the next run-loop
    /// turn returns the pages they held to the kernel.
    ///
    /// It does nothing while no streamed run waits for its document.
    fn adopt(&mut self, doc: Arc<Doc>) {
        let Some(text) = self.streamed.take() else {
            return;
        };
        let rows = mem::take(&mut self.result.rows);
        self.result.rows = source::moved_to(rows, &text, &doc);
        let summary = self.result.summary.take();
        self.result.summary = summary.map(|summary| summary.moved_to(&text, &doc));
        let skips = mem::take(&mut self.result.skips);
        self.result.skips = skips::moved_to(skips, &text, &doc);
        alloc_trim::request();

        self.doc = self.ran.map(|(source, _)| (source, doc));
        self.count_facts();
        // A `take` that ends the scan of a stream leaves its total unknown.
        if let (Some(summary), Some((_, facts))) = (&mut self.result.summary, self.query_facts)
            && facts.sourced
            && facts.parents.is_none()
        {
            summary.total.get_or_insert(facts.total as u64);
        }
        self.make_report();

        // A header holds the kind that the document's reader inferred for its
        // column, which can be a longer word than the kind of the kept cells.
        self.fit_widths();
        if self.layout == TableLayout::Tree {
            self.refresh_tree();
        }
    }

    /// Set [`Self::query_facts`] from the run that has just ended.
    fn count_facts(&mut self) {
        self.query_facts = self
            .ran
            .zip(self.counted_facts())
            .map(|((_, query), facts)| (query, facts));
    }

    /// Set [`Self::report`] from the run that [`Self::query_facts`] counts.
    fn make_report(&mut self) {
        self.report = self.query_facts.as_ref().and_then(|(version, facts)| {
            let (_, doc) = self.doc.as_ref()?;
            let (query, _) = self.planned.as_ref()?;
            let report = RunReport::of(&self.result, facts, self.reads_scan, doc, query)?;
            Some((*version, report))
        });
        self.report_outrun = false;
    }

    /// The facts of [`Self::result`] once its run has ended, or `None` for a
    /// table that holds no document, as a database's does.
    fn counted_facts(&self) -> Option<QueryFacts> {
        let summary = self.result.summary.as_ref()?;
        let (_, doc) = self.doc.as_ref()?;
        let holds = |kind| self.chips.iter().any(|chip| chip.kind == kind);

        let kept = (self.frame == FrameKind::Raw)
            .then(|| hosted::kept(&self.result.rows, doc))
            .flatten();
        // The chips follow each key typed into the query, so they can hold an
        // `at` that the run which just ended had none of. The run counts parents
        // only where it had one.
        let scope = kept
            .as_ref()
            .and(summary.parents)
            .and_then(|_| self.chips.iter().rfind(|chip| chip.kind == ChipKind::Scope))
            .map(|chip| match chip.keyword {
                "flatten" => Scope::Flatten,
                _ => Scope::At,
            });
        // The rows of a `flatten` keep the origin of the record they repeat, so
        // they stand for no value of their own. The steps of a nested query
        // have no chip, so an `at` there reads as no scope.
        let records = kept.filter(|_| summary.parents.is_none() || scope == Some(Scope::At));
        let shown = match &summary.write {
            Some(write) => {
                let written: HashSet<NodeId> =
                    write.writes.iter().map(|write| write.record).collect();
                written.len()
            },
            None => records.as_ref().map_or(self.result.rows.len(), Vec::len),
        };
        let (matched, depths) = match (&records, &summary.write) {
            (Some(_), None) => hosted::matched(&self.result.rows),
            _ => (0, None),
        };
        Some(QueryFacts {
            filtered: holds(ChipKind::Filter),
            sorted: holds(ChipKind::Sort),
            shown,
            total: doc.record_count(),
            matched,
            depths,
            lone: doc.record(0) == Some(doc.root()),
            sourced: records.is_some(),
            scope,
            derived: self.derived_facts(summary),
            parents: summary.parents,
            edits: summary.write.as_ref().map(|write| write.writes.len()),
            values: summary
                .write
                .as_ref()
                .map(|write| write.writes.iter().map(|write| write.values).sum()),
            written: summary
                .write
                .as_ref()
                .map(|write| hosted::holders(write, doc)),
            applies: summary
                .write
                .as_ref()
                .is_some_and(|write| !write.writes.is_empty() && *write.source == *doc.name()),
            into: summary.output.as_ref().map(|output| output.records.len()),
        })
    }

    /// The [`QueryFacts::derived`] of the run that ended in `summary`.
    fn derived_facts(&self, summary: &Summary) -> Option<DerivedFacts> {
        let Regrouped { step, keyword } = self.planned.as_ref()?.1?;
        let from = reached(summary, step, self.reads_scan);

        // The rows that one group gave share what is behind them. A step that a
        // SQL engine ran has no count. It gives one row a group, with nothing
        // behind it, which only an `at` or a `flatten` can make several of.
        let by_engine = summary.parents.is_none() && summary.step_counts.get(step) == Some(&None);
        let mut groups = HashSet::new();
        let one_each = by_engine
            || self.result.rows.iter().all(|row| {
                row.behind
                    .as_ref()
                    .is_some_and(|behind| groups.insert(Arc::as_ptr(behind)))
            });

        Some(DerivedFacts {
            keyword,
            from,
            one_each,
        })
    }

    /// Publish `diagnostics` against `query`'s text when it is still the text
    /// the run read, so each one lands where the run found it.
    ///
    /// A query typed past the run waits for the run of its own text instead.
    fn publish_current(&mut self, query: Option<&SharedBuffer>, diagnostics: &[Diagnostic]) {
        let Some(query) = query else {
            return;
        };
        let query = query.read().expect("buffer poisoned");
        if self.ran.map(|(_, version)| version) == Some(query.version()) {
            publish(self, &query.snapshot, diagnostics);
        }
    }

    /// Make `columns` the result's columns less the hidden ones, measured by
    /// [`Self::fit_widths`] and with their [`TableResult::keys`] found, and
    /// list the open row's detail rows over them.
    ///
    /// A hidden name that none of `columns` has stays in [`Self::hidden`] until
    /// the run ends, since a later row can be the first to hold its column.
    fn set_columns(&mut self, mut columns: Vec<Column>) {
        columns.retain(|column| !self.hidden.contains(&column.name));
        self.result.keys = key_columns(&columns, &self.result.rows);
        self.result.columns = columns;
        self.fit_widths();
        self.refresh_details();
    }

    /// Measure each of the result's columns as wide as its name with the marks
    /// the chips put after it and its Type Tag, or its widest cell, and again
    /// with its engine type as its only tag, for the pixel grid.
    ///
    /// Each column's [`TableResult::nested`] is read here too, from the engine
    /// type at its path, since every change of the columns measures them again.
    fn fit_widths(&mut self) {
        self.result.nested = self
            .result
            .columns
            .iter()
            .map(|column| {
                self.result
                    .engine
                    .iter()
                    .find(|engine| engine.path == column.path)
                    .is_some_and(|engine| engine.ty.nested())
            })
            .collect();
        let (widths, pixel_widths) = {
            let (columns, rows) = (&self.result.columns, &self.result.rows);
            let tags: Vec<_> = columns
                .iter()
                .map(|column| type_tag(self, column))
                .collect();
            let engine_types: Vec<_> = columns
                .iter()
                .map(|column| engine_type(self, column))
                .collect();
            let previews = self.previews();
            (
                column_widths(columns, rows, &self.chips, &tags, previews),
                column_widths(columns, rows, &self.chips, &engine_types, previews),
            )
        };
        self.result.widths = widths;
        self.result.pixel_widths = pixel_widths;
    }

    /// Empties what the run before sent, its query's diagnostics too, the first
    /// time the pending run sends rows, ends, or is stopped.
    ///
    /// The warnings that the pending run sent ahead of its rows stay.
    fn clear_once(&mut self) {
        self.clear_marks();
        if let Some(pending) = self.pending.as_mut()
            && !pending.emptied
        {
            pending.emptied = true;
            self.result = TableResult {
                warnings: mem::take(&mut self.result.warnings),
                running: self.result.running,
                ..TableResult::default()
            };
        }
    }

    /// Drops the diagnostics and the warnings of the run before, and their marks
    /// on the query, the first time the pending run warns, reports its scan, sends
    /// rows, or ends.
    ///
    /// They can be about an earlier text of the query. A scan can go on for minutes
    /// before it has a row, so its report drops them too.
    ///
    /// The rows of the run before stay, since a run can warn or report long before
    /// it has rows. A grid emptied at that would read as a result of no rows, and
    /// would lose the column it is scrolled to.
    fn clear_marks(&mut self) {
        if let Some(pending) = self.pending.as_mut()
            && !pending.cleared
        {
            pending.cleared = true;
            self.report_outrun = true;
            self.result.diagnostics.clear();
            self.result.warnings.clear();
            self.query_problems.clear();
            let path = PathBuf::from(QUERY_DIAGNOSTICS_PATH);
            self.diagnostics
                .replace_from_server(path, KIT_SOURCE.into(), Vec::new(), Vec::new());
        }
    }

    /// Move the cursor to the value that holds byte [`Self::seek`] of the
    /// source once the run over the source's `version` has ended, answering
    /// whether it found the value.
    ///
    /// The grid's cursor goes to the cell of the byte's record and field, and
    /// over a structured source to the cell of the deepest value at the byte,
    /// as [`Self::land_cell`] finds it. The rows of a `flatten` in place of the
    /// file's text can share a record, so there [`Self::land_origin`] finds the
    /// cell. The tree's cursor goes to the row of that value, which
    /// [`Self::reveal`] opens the way to.
    ///
    /// The rows that show in place of the file's text follow a jump into it. A step
    /// to a change stops at the start of a line there, so the byte counts to the
    /// value that [`value_ahead`] finds.
    ///
    /// The seek clears when that run ends, also when the run could not read the
    /// source or no row holds the byte's record, as when a query filters the
    /// record out. A byte meant for one text then never lands in a later one.
    ///
    /// The seek of a streamed run waits for the whole document that the table
    /// adopts, since the rows of the stream stand in no document it can search.
    fn land_seek(&mut self, version: u64) -> bool {
        let Some(offset) = self.seek else {
            return false;
        };
        if self.result.running || self.ran.map(|(source, _)| source) != Some(version) {
            return false;
        }
        if self.streamed.is_some() && self.rows_ended() {
            return false;
        }
        self.seek = None;

        let Some(doc) = self
            .doc
            .as_ref()
            .filter(|(read, _)| *read == version)
            .map(|(_, doc)| Arc::clone(doc))
        else {
            return false;
        };
        if self.covers_text() {
            return self.land_origin(&doc, value_ahead(&doc, offset));
        }
        if self.layout == TableLayout::Tree {
            return self.reveal_byte(&doc, offset);
        }
        if !matches!(doc.format(), Format::Delimited(_)) {
            return self.land_cell(&doc, offset);
        }
        let Some((record, field)) = doc.cell_at(offset) else {
            return false;
        };
        self.land_field(&doc, record, field)
    }

    /// Put the grid's cursor on the cell of field `field` of record `record`
    /// of `doc`, the source's document, answering whether the result shows
    /// both.
    fn land_field(&mut self, doc: &Arc<Doc>, record: usize, field: usize) -> bool {
        let row = self.record_row(doc, record);
        // A field past the record's entries takes its name from the
        // document's column, as for a header byte over a column the first
        // record lacks.
        let key = doc
            .record(record)
            .and_then(|node| node.entries().into_iter().nth(field))
            .map(|(key, _)| key)
            .or_else(|| {
                doc.columns()
                    .get(field)
                    .map(|column| Arc::clone(&column.name))
            });
        let column = key.and_then(|key| {
            self.result
                .columns
                .iter()
                .position(|column| matches!(column.path.as_slice(), [name] if *name == key))
        });

        let (Some(row), Some(column)) = (row, column) else {
            return false;
        };
        self.cursor_to(Some(row), Some(column));
        true
    }

    /// Reveal the tree row of the deepest value at byte `offset` of `doc`, the
    /// source's document, answering whether a row of the byte's record took
    /// the cursor.
    ///
    /// A byte between two values reveals the record or list that holds them.
    /// A byte between two records reveals the record before it, and one before
    /// every record reveals the first. A lone record's own row is the tree's
    /// root row, which takes no cursor, so a byte between two of its values
    /// reveals nothing.
    fn reveal_byte(&mut self, doc: &Arc<Doc>, offset: usize) -> bool {
        let Some((record, _)) = doc.cell_at(offset) else {
            return false;
        };
        let (Some(row), Some(node)) = (self.record_row(doc, record), doc.record(record)) else {
            return false;
        };

        // A document path writes its steps as a tree path does, so what the
        // value's path has past its record's is its tree path under the
        // record's row, or its whole tree path in a lone record. A byte
        // outside the record reads a container above it, whose path does not
        // start with the record's, and then the record's own row takes the
        // cursor.
        let record_path = node.path();
        let value_path = doc.node_at(offset).path();
        let inner = value_path
            .strip_prefix(record_path.as_str())
            .unwrap_or_default();
        match self.tree_root {
            TreeRoot::Record => self.reveal(inner),
            TreeRoot::List | TreeRoot::Stream => self.reveal(&format!("[{row}]{inner}")),
        }
    }

    /// Open the tree's rows down to the value at tree path `path`, such as
    /// `[1].customer.tier`, or `.customer.tier` in a lone record, and put the
    /// cursor on its row, answering whether a row along the path took the
    /// cursor.
    ///
    /// The path's row at depth 0 opens, a record's row or a value of a lone
    /// record, and so does every value between that row and the value. A path
    /// the tree has no row for puts the cursor on the row of the deepest value
    /// along it that the tree has, as for a key a query left out of its
    /// record. A path whose row at depth 0 the tree does not show, as a record
    /// past [`TREE_RECORD_LIMIT`], changes nothing.
    fn reveal(&mut self, path: &str) -> bool {
        let ends: Vec<usize> = step_ends(path).collect();
        let top = &path[..ends[0]];
        if !self.tree.iter().any(|row| row.path == top) {
            return false;
        }

        self.tree_collapsed.remove(top);
        if let [_, between @ .., _] = ends.as_slice() {
            self.tree_expanded
                .extend(between.iter().map(|&end| path[..end].to_string()));
        }
        self.refresh_tree();

        self.tree_cursor = ends
            .iter()
            .rev()
            .find_map(|&end| self.tree.iter().position(|row| row.path == path[..end]))
            .unwrap_or(self.tree_cursor);
        self.clamp_tree();
        true
    }

    /// Put the grid's cursor on the cell of the deepest value at byte `offset`
    /// of `doc`, a structured source's document, answering whether a row of
    /// the byte's record took the cursor.
    ///
    /// The cell is in the value's record, under the column of
    /// [`Self::steps_column`], so it is the one [`Self::tree_to_grid`] takes
    /// from the value's tree row. A byte outside every value of its record
    /// keeps the cursor's column.
    fn land_cell(&mut self, doc: &Arc<Doc>, offset: usize) -> bool {
        let Some((record, _)) = doc.cell_at(offset) else {
            return false;
        };
        let (Some(row), Some(node)) = (self.record_row(doc, record), doc.record(record)) else {
            return false;
        };

        let chain: Vec<NodeRef> =
            iter::successors(Some(doc.node_at(offset)), NodeRef::parent).collect();
        let steps: Vec<Option<&str>> = match chain.iter().position(|step| step.id() == node.id()) {
            Some(below) => chain[..below].iter().rev().map(NodeRef::key).collect(),
            None => Vec::new(),
        };
        self.cursor_to(Some(row), self.steps_column(&steps));
        true
    }

    /// Put the grid's cursor on the cell that holds the deepest value at byte
    /// `offset` of `doc`, a structured source's document, answering whether a row
    /// took it.
    ///
    /// A `flatten` repeats a record for each of its items, so a value of the record
    /// stands in a cell of several rows. The cursor stays where it is when its own
    /// cell holds the value as closely as any other, and else goes to the first such
    /// cell, row by row.
    ///
    /// No cell holds a value that the query leaves out, nor the line that only opens
    /// or closes a record. The cursor then keeps its column and goes to the first row
    /// of the item that the byte stands in, or of the record outside the items. An
    /// item that the query drops has no row, so the cursor stays where it is, as after
    /// a write over a value that the query filters by.
    fn land_origin(&mut self, doc: &Arc<Doc>, offset: usize) -> bool {
        let Some((record, _)) = doc.cell_at(offset) else {
            return false;
        };
        let chain: Vec<NodeId> = iter::successors(Some(doc.node_at(offset)), NodeRef::parent)
            .map(|node| node.id())
            .collect();
        let depth = |node: &NodeRef| {
            let here = Arc::ptr_eq(node.doc(), doc);
            chain.iter().position(|&id| here && id == node.id())
        };
        let of_another_item = |row: &Row| {
            row.elements.iter().any(|item| {
                let list = item.node.parent().and_then(|list| depth(&list));
                list.is_some_and(|at| at > 0) && depth(&item.node).is_none()
            })
        };

        let (rows, columns) = (&self.result.rows, &self.result.columns);
        let shows = |&row: &usize| {
            rows.get(row)
                .is_some_and(|row| came_from(row, doc, record) && !of_another_item(row))
        };
        let held = |(row, column): (usize, usize)| {
            let value = shape::cell(rows.get(row)?, columns.get(column)?)?;
            Some((depth(value.origin()?)?, (row, column)))
        };

        let cells = (0..rows.len())
            .filter(shows)
            .flat_map(|row| (0..columns.len()).map(move |column| (row, column)));
        let nearest = iter::once(self.cursor)
            .filter(|(row, _)| shows(row))
            .chain(cells)
            .filter_map(held)
            .min_by_key(|&(depth, _)| depth);

        let landed = match nearest {
            Some((_, (row, column))) => Some((row, Some(column))),
            None => (0..rows.len()).find(shows).map(|row| (row, None)),
        };
        let Some((row, column)) = landed else {
            return false;
        };
        self.cursor_to(Some(row), column);
        true
    }

    /// The result row read from record `record` of `doc`, the source's
    /// document, or `None` when no row holds it, as when a query filters it
    /// out.
    fn record_row(&self, doc: &Arc<Doc>, record: usize) -> Option<usize> {
        let rows = &self.result.rows;
        rows.iter().position(|row| came_from(row, doc, record))
    }

    /// The offset in the source's text of the cell under the grid's cursor, or
    /// of the start of its row's record for a cell a step computed.
    ///
    /// `None` for a row that no record of the source's document holds, as a
    /// grouped row or a row of another file.
    fn cursor_offset(&self) -> Option<usize> {
        self.grid_node().map(|node| node.span().start)
    }

    /// The node of the source's document in the cell under the grid's cursor,
    /// or its row's record for a cell a step computed.
    fn grid_node(&self) -> Option<NodeRef> {
        let (_, doc) = self.doc.as_ref()?;
        let row = self.result.rows.get(self.cursor.0)?;
        let cell = self
            .result
            .columns
            .get(self.cursor.1)
            .and_then(|column| shape::cell(row, column));
        let read_here = |node: &&NodeRef| Arc::ptr_eq(node.doc(), doc);
        cell.as_ref()
            .and_then(Value::origin)
            .filter(read_here)
            .or(row.origin.as_ref().filter(read_here))
            .cloned()
    }

    /// The node of the source's document that the tree row under the cursor
    /// shows, or that the nearest row above it shows, since a value a step
    /// computed has no node.
    fn tree_node(&self) -> Option<NodeRef> {
        let (_, doc) = self.doc.as_ref()?;
        let (row, len) = self.tree_record()?;
        self.tree_values(row, len)
            .filter_map(|(value, _)| value.origin().cloned())
            .last()
            .or_else(|| row.origin.clone())
            .filter(|node| Arc::ptr_eq(node.doc(), doc))
    }

    /// The node that gives the tree row under the cursor its place in the
    /// document `$` reads, with the length of the start of the row's path that
    /// the node's own path stands for.
    ///
    /// `$` reads the document of the result row's origin. A value of another
    /// document therefore takes its place from the record, as one that a step
    /// computed does. `None` for a row that no document read, as a group.
    fn tree_place(&self) -> Option<(NodeRef, usize)> {
        let (row, len) = self.tree_record()?;
        let origin = row.origin.as_ref()?;

        // A document writes the paths inside a node as the tree does, so the
        // first node on the way gives every row under it its place. The status
        // row asks on each paint, and a step into a long list copies the list.
        let held = self
            .tree_values(row, len)
            .find_map(|(value, len)| Some((value.origin()?.clone(), len)))
            .filter(|(node, _)| Arc::ptr_eq(node.doc(), origin.doc()));
        Some(held.unwrap_or_else(|| (origin.clone(), len)))
    }

    /// The result row that the tree row under the cursor stands in, with the
    /// length of the path of the tree row that shows the whole record.
    ///
    /// The length is 0 for a lone record, which the root row shows. The last row
    /// of a long tree counts the records past the limit and shows no value, so
    /// it answers `None`.
    fn tree_record(&self) -> Option<(&Row, usize)> {
        let shown = self.tree_row().filter(|row| !row.path.is_empty())?;
        let len = match self.tree_root {
            TreeRoot::Record => 0,
            TreeRoot::List | TreeRoot::Stream => step_ends(&shown.path).next()?,
        };
        Some((self.result.rows.get(shown.record)?, len))
    }

    /// The values from that of `row`, the result row of the tree row under the
    /// cursor, down to the one that the tree row shows, each with the length of
    /// its tree path. The first has the length `len`.
    ///
    /// The tree keeps no value of its rows, so each step takes the next value
    /// out of the one before, once the caller asks for it. The grid's cell is no
    /// stand-in, since a row with no column of its own lands on the first column
    /// under it, and for a record inside a list that column is the list's.
    fn tree_values(&self, row: &Row, len: usize) -> impl Iterator<Item = (Value, usize)> {
        // Under a lone record the rows at depth 0 are the values of the record,
        // so the walk steps into it from the record. Under the other roots the
        // row at depth 0 is the record.
        let mut depth = match self.tree_root {
            TreeRoot::Record => 0,
            TreeRoot::List | TreeRoot::Stream => 1,
        };
        iter::successors(Some((row.value.clone(), len)), move |(value, _)| {
            let at = self.tree_ancestor(depth)?;
            let first = match depth.checked_sub(1) {
                Some(container) => self.tree_ancestor(container)? + 1,
                None => 0,
            };

            // A container's rows follow it in the order of its values, each
            // value's own rows after it, so the rows of the value's depth
            // since its container, or since the first row for a value of the
            // record, count the values before it.
            let place = self.tree[first..at]
                .iter()
                .filter(|row| row.depth == depth)
                .count();
            depth += 1;
            Some((shape::tree_child(value, place)?, self.tree[at].path.len()))
        })
    }

    /// The tree row at `depth` that is the one under the cursor or holds it, or
    /// `None` for a depth past that row's own.
    fn tree_ancestor(&self, depth: u16) -> Option<usize> {
        let rows = self.tree.get(..=self.tree_cursor)?;
        if rows.last()?.depth < depth {
            return None;
        }
        rows.iter().rposition(|row| row.depth == depth)
    }
}

/// A table's read and run on the blocking pool, and the channel its messages
/// come back on.
struct PendingRun {
    rx: UnboundedReceiver<TableMsg>,
    cancel: Arc<AtomicBool>,
    /// The token of the job's DuckDB reads, which stops a statement the job
    /// waits on between two of its checks of [`Self::cancel`].
    reads: Cancel,
    /// Whether the run's first warning, the first report of its scan, its first rows
    /// or its end has dropped the diagnostics and the warnings of the run before.
    cleared: bool,
    /// Whether the run's first rows or its end has emptied the rest of what the
    /// run before sent.
    emptied: bool,
    _task: Task<()>,
}

impl PendingRun {
    fn start(executor: &Executor, job: Job, redraw: &Arc<Notify>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let sink = Sink {
            tx,
            cancel: Arc::clone(&cancel),
            redraw: Arc::clone(redraw),
        };
        let reads = job.sources.cancel.clone();
        let task = executor.spawn_blocking(move || job.run(&sink));
        Self {
            rx,
            cancel,
            reads,
            cleared: false,
            emptied: false,
            _task: task,
        }
    }
}

impl Drop for PendingRun {
    fn drop(&mut self) {
        // The job is already with the blocking pool, so dropping the task
        // takes only the channel its end would come back on. The flag is what
        // stops the job, and the token interrupts a DuckDB read it waits on.
        self.cancel.store(true, Ordering::Relaxed);
        self.reads.cancel();
    }
}

/// A message from a table's job on the blocking pool.
#[derive(Debug)]
enum TableMsg {
    /// The buffer's text read as a document, which a later run over the same
    /// version reuses.
    ///
    /// A run that reads the text whole sends it ahead of the plan, and one that
    /// streams the text sends it after its end. A stream over a text that the
    /// structured store is parsing sends none.
    Loaded(Arc<Doc>),
    /// The run reads its file as a stream over this text, sent ahead of the
    /// plan's message.
    ///
    /// The nodes of its rows belong to chunks of the text until the table adopts
    /// a whole document.
    Streamed(Arc<str>),
    /// What the database lists of the table's relation as the run reads it,
    /// sent ahead of the plan.
    Relation(RelationInfo),
    /// What the query's plan says of its rows, sent once the query plans and
    /// ahead of them.
    ///
    /// It holds what each name or path the sources wrote became, and whether
    /// each row maps to one record of the source.
    ///
    /// The query's text and the step that regroups are the
    /// [`TableState::planned`] of the run, and the last is its
    /// [`TableState::reads_scan`].
    Planned {
        resolved: Vec<(String, String)>,
        keeps_provenance: bool,
        query: Arc<str>,
        regrouped: Option<Regrouped>,
        scans: bool,
    },
    /// Why the text or the query cannot run.
    Refused(Vec<Diagnostic>),
    /// The columns of a run that keeps no rows, the document's header through
    /// the query's steps, sent before the run's end.
    Header(Vec<Column>),
    /// The unwritten records between the writes of a `set` that its preview
    /// notes, each with the condition it fails, sent before the run's end.
    Gaps(Vec<(NodeId, String)>),
    /// The aliases and the merge keys that a `set` over a YAML file moves, each
    /// with the note its preview gives it, sent before the run's end. A `set`
    /// that moves none sends no such message.
    Moves(Vec<(usize, String)>),
    /// The parts that the texts of a `set` draw as in its preview, by the text,
    /// sent before the run's end. A `set` with no such text sends no such
    /// message.
    Parts(HashMap<Arc<str>, PreviewText>),
    /// The [`TableResult::skips`] of the run, sent before its end. A run that has none
    /// sends no such message.
    Skips(Vec<Skip>),
    /// The [`TableResult::steps`] of the run, sent before its end. A run that has none
    /// sends no such message.
    Steps(Vec<String>),
    /// The [`RunReport::values`] of the run, sent after its end. A run that has none sends
    /// no such message.
    Values(ValueCounts),
    /// The run ended, and its `into` cannot write the target it previews, for the
    /// reason the diagnostic gives.
    Unwritable(Summary, Diagnostic),
    /// How far the run has read, sent after the rows it has kept so far. A run over a
    /// small source sends none.
    Scanning(Scan),
    Event(Event),
}

/// What a job reads as its table's source, and the query the job runs over
/// it.
struct Job {
    input: JobInput,
    query: String,
    sources: Sources,
    /// The version of the source's buffer the job reads, which the document
    /// it reads carries as its revision.
    version: u64,
    /// Whether the rows carry the values that made the filters true, which the
    /// text of a structured file grounds.
    matches: bool,
    /// The clock its run times its steps and the reports of its scan with, which a
    /// test leaves `None` so its messages never depend on the time.
    clock: Option<fn() -> Duration>,
    limits: ScanLimits,
}

/// The source a job reads, taken from its table as the run starts.
enum JobInput {
    /// A file's text, or the document already read from it.
    File {
        rope: Rope,
        name: String,
        format: SourceFormat,
        doc: Option<Arc<Doc>>,
        /// Whether the job reads the text as a stream, set for a text over
        /// [`ScanLimits::stream_bytes`] that the job holds no document of.
        streams: bool,
        /// Whether the structured store is parsing the same text. Its parse
        /// brings the whole document after a streamed run, so the job reads none.
        stored: bool,
    },
    /// A relation of the database at `path`, read through the database once
    /// the run attaches it, or `None` for a database that held none.
    Database {
        path: PathBuf,
        relation: Option<RelationRef>,
    },
}

impl Job {
    /// Reads the source and runs the query over it, sending each message to
    /// `sink` until the table stops wanting them.
    ///
    /// A source that cannot be read refuses the run. A database with no
    /// relation runs only a query that names its own source.
    ///
    /// A run whose `into` creates a file that exists ends in a [`TableMsg::Unwritable`]
    /// in place of its [`Event::Done`], with the refusal that asks for a mode, so it
    /// leaves nothing to write.
    ///
    /// A run that streams its file reads the document of the file once it has
    /// ended, unless the structured store brings it. A query that needs the
    /// document, as [`needs_whole`] decides, reads it first and streams nothing.
    ///
    /// A run that a filter left without a record goes on after its end, to count the values at
    /// the path that the filter compared. One that streams its file counts none, since it would
    /// read the file a second time.
    ///
    /// A run over a source that is [`ScanLimits::sizable`] gathers the rows it keeps until the
    /// next report of its scan, and sends them ahead of the report. With [`ScanLimits::held`]
    /// it reads no further than its first report and sends no end.
    fn run(self, sink: &Sink) {
        if sink.cancelled() {
            return;
        }
        let Job {
            input,
            query,
            sources,
            version,
            matches,
            clock,
            limits,
        } = self;
        let yaml = sources.yaml.clone();
        let stored = matches!(input, JobInput::File { stored: true, .. });
        let structured = matches!(&input, JobInput::File { format, .. } if format.structured());
        let file = match &input {
            JobInput::File { name, .. } => Some(name.clone()),
            JobInput::Database { .. } => None,
        };
        let mut catalog = TableCatalog {
            implied: None,
            own: None,
            sources,
            docs: RefCell::default(),
            attached: RefCell::default(),
        };
        let mut streamed = None;
        match input {
            JobInput::File { doc: Some(doc), .. } => catalog.hold(doc.at_revision(version)),
            JobInput::File {
                rope,
                name,
                format,
                doc: None,
                streams,
                ..
            } => {
                let text: Arc<str> = Arc::from(rope.to_string());
                match streams.then(|| stream_format(format, &text)).flatten() {
                    Some(stream) => {
                        let relation = StreamRelation::new(&name, Arc::clone(&text), stream);
                        catalog.implied = Some(Arc::new(relation));
                        streamed = Some((name, text, format));
                    },
                    None => {
                        let yaml = yaml.as_deref();
                        match read_whole(&name, text, format, yaml, version, sink) {
                            Some(doc) => catalog.hold(doc),
                            None => return,
                        }
                    },
                }
            },
            JobInput::Database {
                path,
                relation: Some(relation),
            } => match catalog.own_relation(&path, &relation) {
                Ok((own, info)) => {
                    if !sink.send(TableMsg::Relation(info)) {
                        return;
                    }
                    catalog.implied = Some(own);
                },
                Err(message) => {
                    sink.refuse(message);
                    return;
                },
            },
            JobInput::Database {
                path,
                relation: None,
            } => {
                if query.trim().is_empty() {
                    let shown = catalog.sources.shown(&path);
                    sink.refuse(format!("{shown} holds no table or view"));
                    return;
                }
            },
        }

        let parse = parser::parse(&query);
        if parse
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code.severity() == Severity::Error)
        {
            sink.send(TableMsg::Refused(parse.diagnostics));
            return;
        }
        let plan_over = |catalog: &TableCatalog| match plan::plan(&parse.node, catalog) {
            Ok(plan) => Some(plan),
            Err(diagnostics) => {
                sink.send(TableMsg::Refused(diagnostics));
                None
            },
        };
        let Some(mut plan) = plan_over(&catalog) else {
            return;
        };
        if let Some((name, text, format)) = streamed.take_if(|_| needs_whole(&plan)) {
            let Some(doc) = read_whole(&name, text, format, yaml.as_deref(), version, sink) else {
                return;
            };
            catalog.hold(doc);
            let Some(over_doc) = plan_over(&catalog) else {
                return;
            };
            plan = over_doc;
        }

        if let Some((_, text, _)) = &streamed
            && !sink.send(TableMsg::Streamed(Arc::clone(text)))
        {
            return;
        }
        let planned = TableMsg::Planned {
            resolved: plan.resolved.clone(),
            keeps_provenance: plan.keeps_provenance(),
            query: Arc::from(query.as_str()),
            regrouped: plan.regrouped(),
            scans: matches!(
                &plan.source,
                PlanSource::Relation(relation) if relation.sql().is_none()
            ),
        };
        if !sink.send(planned) {
            return;
        }

        // A grid draws its columns from its rows, so a run that keeps none
        // sends the columns its rows would have had.
        let mut kept = false;
        let mut done = false;
        let mut compared = None;

        let now = || clock.map_or(Duration::ZERO, |clock| clock());
        let mut report = limits
            .sizable(plan.relation().as_ref())
            .map(|total| ScanReport::new(total, limits.held, now()));
        let mut waiting = Vec::new();

        let mut run = run::run(&plan, RunOptions { matches, clock });
        while let Some(event) = run.next() {
            // A run that keeps no row for long has nothing to send, so it asks here
            // whether the table still wants it.
            if sink.cancelled() {
                return;
            }
            if let Event::Rows(rows) = &event {
                kept |= !rows.is_empty();
            }

            let event = match (event, &mut report) {
                (event @ (Event::Rows(_) | Event::Progress(_)), Some(report)) => {
                    if let Event::Rows(rows) = event {
                        waiting.extend(rows);
                    }
                    if let Some(scan) = report.at(now(), run.progress()) {
                        let wanted =
                            sink.send_rows(&mut waiting) && sink.send(TableMsg::Scanning(scan));
                        if !wanted || limits.held.is_some() {
                            return;
                        }
                    }
                    continue;
                },
                (Event::Progress(_), None) => continue,
                (event, _) => event,
            };
            if !sink.send_rows(&mut waiting) {
                return;
            }

            let mut refusal = None;
            if let Event::Done(summary) = &event {
                done = true;
                if !kept {
                    let header = plan.relation().columns();
                    let columns = shape::header_columns(&plan.fields(&header));
                    if !sink.send(TableMsg::Header(columns)) {
                        return;
                    }
                }

                let whole_records = plan.regrouped().is_none()
                    && summary.parents.is_none()
                    && summary.write.is_none()
                    && summary.output.is_none();
                if structured && whole_records {
                    let skips = skips::skips(&plan, &summary.notes, || sink.cancelled());
                    if !skips.is_empty() && !sink.send(TableMsg::Skips(skips)) {
                        return;
                    }
                }

                refusal = summary.output.as_ref().and_then(|output| {
                    let target = export::target(&catalog.sources.root, &output.path);
                    output.needs_mode(catalog.sources.fs.exists(&target))
                });

                if let Some(name) = &file
                    && !kept
                    && summary.write.is_none()
                    && !plan.steps.is_empty()
                    && !takes_none(&plan)
                {
                    if !sink.send(TableMsg::Steps(report::step_texts(&parse.node, name))) {
                        return;
                    }
                    if refusal.is_none() {
                        compared = values::query(&query, &plan, &summary.step_counts);
                    }
                }

                if let Some(write) = &summary.write
                    && let Some(own) = &catalog.own
                    && *write.source == *own.name()
                {
                    if !sink.send(TableMsg::Gaps(hosted::gaps(own, write, &plan))) {
                        return;
                    }

                    let yaml = catalog.sources.yaml.as_deref();
                    let moves = match yaml {
                        Some(yaml) => aliases::moves(own, &write.text_edits(), yaml),
                        None => Vec::new(),
                    };
                    if !moves.is_empty() && !sink.send(TableMsg::Moves(moves)) {
                        return;
                    }

                    let parts = written::parts(own, write, yaml);
                    if !parts.is_empty() && !sink.send(TableMsg::Parts(parts)) {
                        return;
                    }
                }
            }

            let message = match (event, refusal) {
                (Event::Done(summary), Some(refusal)) => TableMsg::Unwritable(summary, refusal),
                (event, _) => TableMsg::Event(event),
            };
            if !sink.send(message) {
                return;
            }
        }

        if let Some((path, counting)) = compared
            && catalog.own.is_some()
            && let Some(values) = values::count(path, &counting, &catalog, || sink.cancelled())
        {
            sink.send(TableMsg::Values(values));
        }

        if let Some((name, text, format)) = streamed
            && done
            && !stored
            && !sink.cancelled()
        {
            read_whole(&name, text, format, yaml.as_deref(), version, sink);
        }
    }
}

/// The time since the first call, which never goes back.
pub(crate) fn monotonic() -> Duration {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed()
}

/// What a run reads beyond its own table, taken on the run loop as the run
/// starts, so the query's sources can read other files and open buffers.
struct Sources {
    /// The workspace's root, against which a relative file path reads and a
    /// file's name is shown, and under which a bare name finds its file.
    root: PathBuf,
    /// The path of the table's own file, `None` for a database's table.
    own: Option<PathBuf>,
    /// The path and the text of each open buffer of a data file.
    buffers: Vec<(PathBuf, Rope)>,
    /// The workspace's files as the file finder last listed them, which spares
    /// a bare name the walk.
    files: Option<Arc<Vec<PathBuf>>>,
    /// The workspace's files as the run walked them, empty until a bare name
    /// needs them and [`Self::files`] holds none.
    walked: OnceCell<Vec<PathBuf>>,
    fs: Arc<dyn FsHost>,
    duck: Arc<dyn DuckHost>,
    /// The DuckDB database files a name reads from, each attached when
    /// [`Self::fs`] finds it.
    databases: Vec<PathBuf>,
    /// The token every DuckDB relation of the run reads under, which the
    /// table cancels once it stops wanting the run.
    cancel: Cancel,
    /// The editor's YAML grammar, which a YAML source reads with, or `None`
    /// when none is loaded.
    yaml: Option<Arc<Language>>,
}

impl Sources {
    /// The open buffers of data files whose stem is `name`.
    fn open_named(&self, name: &str) -> Vec<PathBuf> {
        self.buffers
            .iter()
            .map(|(path, _)| path)
            .filter(|path| has_stem(path, name))
            .cloned()
            .collect()
    }

    /// The workspace's data files whose stem is `name`.
    ///
    /// The finder's listed files spare the walk of the workspace. Without them
    /// the first name of a run walks, and the names after it read what that walk
    /// found. A list can be older than the disk, so a listed file that is gone
    /// is passed over.
    fn file_named(&self, name: &str) -> Vec<PathBuf> {
        let files: &[PathBuf] = match &self.files {
            Some(files) => files,
            None => self
                .walked
                .get_or_init(|| self.fs.walk_workspace_files(&self.root)),
        };
        files
            .iter()
            .filter(|path| source_format(path).is_some() && has_stem(path, name))
            .filter(|path| self.fs.exists(path))
            .cloned()
            .collect()
    }

    /// `path` with its links resolved, which is the same for each path that
    /// reaches one file.
    ///
    /// A path that does not resolve, such as that of a buffer not yet saved,
    /// stands for itself.
    fn identity(&self, path: &Path) -> PathBuf {
        self.fs
            .canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf())
    }

    /// The text of the data file at `path`, an open buffer's when one holds
    /// it, else the file's on disk, decompressed when it is gzip.
    fn text(&self, path: &Path) -> io::Result<Arc<str>> {
        if let Some((_, rope)) = self.buffers.iter().find(|(open, _)| open == path) {
            return Ok(Arc::from(rope.to_string()));
        }
        file_content::read_text_via_host(&*self.fs, path).map(Arc::from)
    }

    /// `path` as a source shows it, relative to the workspace root.
    fn shown(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .display()
            .to_string()
    }
}

/// What a table needs from the rest of its workspace to start a run.
pub(crate) struct RunContext<'a> {
    executor: &'a Executor,
    redraw: &'a Arc<Notify>,
    buffers: &'a BufferRegistry,
    root: &'a Path,
    /// [`Stoat::finder_list`].
    files: Option<&'a Arc<Vec<PathBuf>>>,
    fs: &'a Arc<dyn FsHost>,
    duck: &'a Arc<dyn DuckHost>,
    /// The editor's YAML grammar, which a YAML source reads with.
    yaml: Option<Arc<Language>>,
    /// The workspace's structured documents, whose document of a file's
    /// version a run reads in place of the file's text.
    structured: &'a StructuredDocs,
    /// [`Stoat::table_clock`].
    clock: Option<fn() -> Duration>,
    /// [`Stoat::scan_limits`].
    limits: ScanLimits,
}

impl RunContext<'_> {
    /// What a run of the table over `source` reads beyond its own source.
    ///
    /// A relative path reads from the workspace root. A database's table
    /// attaches its own database beside the workspace's, so a name reaches its
    /// other relations.
    fn sources(&self, source: &TableSource) -> Sources {
        let file = source
            .buffer()
            .and_then(|buffer| self.buffers.path_for(buffer));
        let buffers = self
            .buffers
            .open_paths()
            .into_iter()
            .filter(|path| source_format(path).is_some())
            .filter_map(|path| {
                let shared = self.buffers.get(self.buffers.id_for_path(&path)?)?;
                let rope = shared.read().expect("buffer poisoned").rope().clone();
                Some((path, rope))
            })
            .collect();
        let mut databases = vec![self.root.join(WORKSPACE_DATABASE)];
        if let TableSource::Database { path, .. } = source
            && !databases.contains(path)
        {
            databases.push(path.clone());
        }

        Sources {
            root: self.root.to_path_buf(),
            own: file.map(Path::to_path_buf),
            buffers,
            files: self.files.cloned(),
            walked: OnceCell::new(),
            fs: Arc::clone(self.fs),
            duck: Arc::clone(self.duck),
            databases,
            cancel: Cancel::new(),
            yaml: self.yaml.clone(),
        }
    }
}

/// Where a job sends its messages, and how it learns the table stopped
/// wanting them.
struct Sink {
    tx: UnboundedSender<TableMsg>,
    cancel: Arc<AtomicBool>,
    redraw: Arc<Notify>,
}

impl Sink {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Sends `message` and wakes the run loop to take it in, answering
    /// whether the table still wants more.
    fn send(&self, message: TableMsg) -> bool {
        if self.cancelled() || self.tx.send(message).is_err() {
            return false;
        }
        self.redraw.notify_one();
        true
    }

    /// Sends the rows of `waiting` as one message and leaves it empty, answering as
    /// [`Self::send`] does. With no row to send it answers true.
    fn send_rows(&self, waiting: &mut Vec<Row>) -> bool {
        waiting.is_empty() || self.send(TableMsg::Event(Event::Rows(mem::take(waiting))))
    }

    /// Sends the refusal of a source that cannot be read, which the grid
    /// shows in place of rows.
    fn refuse(&self, message: String) {
        let refusal = Diagnostic::new(Code::Source, Span::new(0, 0), message);
        self.send(TableMsg::Refused(vec![refusal]));
    }
}

/// The catalog of a table's query, whose implied source is the table's own
/// document or relation and whose names and paths read other data files and
/// the tables and views of DuckDB databases.
///
/// A bare name reads the one source that has it among the open buffers and
/// the workspace files, each by its stem, and the relations of the attached
/// databases. A name that several have is ambiguous, so opening a file or
/// making a table never silently changes what a query reads. The query's own
/// `let` bindings answer a name before the catalog sees it.
///
/// A file an open buffer holds reads from the buffer's text, so a query
/// follows unsaved edits as the table's own document does. The table's own
/// file, read with no option, is the table's own document, so the rows a
/// query reads from it are nodes of the document the table and its text
/// hold, and a write computed over them can apply. While the run streams that
/// file it is the stream, whose rows the table moves onto the document.
///
/// A database opens at the first name that reaches it and stays open until
/// the run's plan drops, so no table holds a database between runs. One that
/// fails to attach leaves a bare name to the other sources, and its error
/// answers a name that none of them has.
struct TableCatalog {
    /// The table's own source, which a query with no `from` reads, `None` for
    /// a database that holds no relation.
    implied: Option<Arc<dyn Relation>>,
    /// The document of the table's own file, `None` for a database's table and
    /// while the run streams the file.
    own: Option<Arc<Doc>>,
    sources: Sources,
    /// Each document a source read, by its path and its CSV options, kept for
    /// the rest of the run so a file two sources read parses once.
    docs: RefCell<HashMap<DocKey, Arc<Doc>>>,
    /// Each database the run attached, by its path, and `None` for a path with
    /// no database. One that failed to attach is not here, so the next name
    /// tries it again.
    attached: RefCell<HashMap<PathBuf, Option<Rc<Attached>>>>,
}

impl TableCatalog {
    /// Makes `doc`, the document of the table's own file, the source that a
    /// query with no `from` reads.
    fn hold(&mut self, doc: Arc<Doc>) {
        self.implied = Some(Arc::new(DocRelation(Arc::clone(&doc))));
        self.own = Some(doc);
    }

    /// Whether `path` read with `options` is the table's own file, read as the
    /// table reads it.
    fn is_own(&self, path: &Path, options: &[SourceOption]) -> bool {
        options.is_empty() && self.sources.own.as_deref() == Some(path)
    }

    /// The records of the data file at `path`, read with `options`.
    ///
    /// The table's own file is the stream that the run reads while there is one.
    /// A document read here from the same file would be one the table never
    /// takes, so none of its rows would map to a place in the file.
    fn file(
        &self,
        path: &Path,
        options: &[SourceOption],
    ) -> Result<Arc<dyn Relation>, SourceError> {
        if self.own.is_none()
            && self.is_own(path, options)
            && let Some(implied) = &self.implied
        {
            return Ok(Arc::clone(implied));
        }
        Ok(Arc::new(DocRelation(self.doc(path, options)?)))
    }

    /// The document of the data file at `path`, read with `options`.
    fn doc(&self, path: &Path, options: &[SourceOption]) -> Result<Arc<Doc>, SourceError> {
        if self.is_own(path, options)
            && let Some(own) = &self.own
        {
            return Ok(Arc::clone(own));
        }

        let name = self.sources.shown(path);
        let format = source_format(path)
            .ok_or_else(|| SourceError::Failed(format!("no table format for {name}")))?;
        let csv = csv_options(format, options)?;
        let key = (
            path.to_path_buf(),
            csv.map(|(options, given)| (given.then_some(options.delimiter), options.header)),
        );
        if let Some(doc) = self.docs.borrow().get(&key) {
            return Ok(Arc::clone(doc));
        }

        let failed = |error: &dyn Display| SourceError::Failed(format!("{name}: {error}"));
        let text = self.sources.text(path).map_err(|error| failed(&error))?;
        let doc = match csv {
            Some((mut options, given)) => {
                if format == SourceFormat::Csv && !given {
                    options.delimiter = csv::detect_delimiter(&text);
                }
                csv::parse(&name, text, options)
            },
            None => read_doc(&name, text, format, self.sources.yaml.as_deref()),
        }
        .map_err(|error| failed(&error))?;
        if let Some(guess) = guess(&doc) {
            return Err(failed(&guess));
        }
        self.docs.borrow_mut().insert(key, Arc::clone(&doc));
        Ok(doc)
    }

    /// The one source named `name`, read with `options`.
    ///
    /// Several are ambiguous, listed with the open buffers first, then the
    /// relations, then the other workspace files. A file that several paths
    /// reach is one candidate, read from its open buffer when it has one.
    ///
    /// A database that failed to attach may hold a name that nothing else
    /// has, so that name fails with the database's error.
    fn bare(&self, name: &str, options: &[SourceOption]) -> Result<Arc<dyn Relation>, SourceError> {
        let mut seen = HashSet::new();
        let mut distinct = |mut paths: Vec<PathBuf>| {
            paths.retain(|path| seen.insert(self.sources.identity(path)));
            paths
        };
        let mut open = distinct(self.sources.open_named(name));
        let mut listed = distinct(self.sources.file_named(name));
        let (attached, failure) = self.attach();
        let mut relations = self.matching(&attached, None, name);

        let shown = |path: &PathBuf| self.sources.shown(path);
        let candidates: Vec<String> = open
            .iter()
            .map(shown)
            .chain(relations.iter().map(|relation| relation.name().to_string()))
            .chain(listed.iter().map(shown))
            .collect();
        if candidates.len() > 1 {
            return Err(SourceError::Ambiguous(candidates));
        }

        if let Some(relation) = relations.pop() {
            return without_options(relation, options);
        }
        match open.pop().or_else(|| listed.pop()) {
            Some(path) => self.file(&path, options),
            None => Err(failure.map_or(SourceError::Unknown, SourceError::Failed)),
        }
    }

    /// The relation `name` of an attached database in the schema `schema`,
    /// read with `options`.
    ///
    /// A name no attached database holds is `Ok(None)`, and a name several
    /// hold is ambiguous. A DuckDB relation takes no option.
    fn relation(
        &self,
        schema: &str,
        name: &str,
        options: &[SourceOption],
    ) -> Result<Option<Arc<dyn Relation>>, SourceError> {
        let attached = self.attached().map_err(SourceError::Failed)?;
        let mut found = self.matching(&attached, Some(schema), name);
        if found.len() > 1 {
            let names = found
                .iter()
                .map(|relation| relation.name().to_string())
                .collect();
            return Err(SourceError::Ambiguous(names));
        }

        found
            .pop()
            .map(|relation| without_options(relation, options))
            .transpose()
    }

    /// The relations named `name` in the databases of `attached`, those of the
    /// schema `schema` when one is given.
    ///
    /// A database that two paths reach gives its relations once.
    fn matching(
        &self,
        attached: &[Rc<Attached>],
        schema: Option<&str>,
        name: &str,
    ) -> Vec<DuckRelation> {
        let mut seen = HashSet::new();
        let mut found = Vec::new();
        for database in attached {
            if !seen.insert(self.sources.identity(&database.path)) {
                continue;
            }
            for info in &database.relations {
                if info.name == name && schema.is_none_or(|schema| info.schema == schema) {
                    found.push(DuckRelation::new(
                        Arc::clone(&database.database),
                        &database.path,
                        info,
                        self.sources.cancel.clone(),
                    ));
                }
            }
        }
        found
    }

    /// The relation `relation` of the database at `path`, the table's own,
    /// with what the database lists of it, or why the run cannot read it.
    ///
    /// The database is attached as any other the run reads, so a dotted name
    /// in the query reaches the same open database.
    fn own_relation(
        &self,
        path: &Path,
        relation: &RelationRef,
    ) -> Result<(Arc<dyn Relation>, RelationInfo), String> {
        let shown = self.sources.shown(path);
        let attached = self.attached()?;
        let database = attached
            .iter()
            .find(|database| database.path == path)
            .ok_or_else(|| format!("{shown}: no database file"))?;
        let info = database
            .relations
            .iter()
            .find(|info| info.schema == relation.schema && info.name == relation.name)
            .ok_or_else(|| format!("{shown}: no relation {}", relation.qualified()))?;

        let own = DuckRelation::new(
            Arc::clone(&database.database),
            path,
            info,
            self.sources.cancel.clone(),
        );
        Ok((Arc::new(own), info.clone()))
    }

    /// The databases that [`Self::attach`] attaches, or why the first that
    /// failed did.
    fn attached(&self) -> Result<Vec<Rc<Attached>>, String> {
        let (attached, failure) = self.attach();
        failure.map_or(Ok(attached), Err)
    }

    /// The databases of [`Sources::databases`] that attach, in that order, and
    /// why the first that failed did.
    fn attach(&self) -> (Vec<Rc<Attached>>, Option<String>) {
        let mut attached = Vec::new();
        let mut failure = None;
        for path in &self.sources.databases {
            match self.database(path) {
                Ok(database) => attached.extend(database),
                Err(error) => {
                    failure.get_or_insert_with(|| format!("{}: {error}", self.sources.shown(path)));
                },
            }
        }
        (attached, failure)
    }

    /// The database at `path`, open with its relations listed, or `None` where
    /// no file stands or the host finds no database in it.
    ///
    /// The run opens it once. A failure to open it or to list its relations is
    /// tried again by the next call.
    fn database(&self, path: &Path) -> Result<Option<Rc<Attached>>, DuckError> {
        if let Some(held) = self.attached.borrow().get(path) {
            return Ok(held.clone());
        }

        let mut attached = None;
        if self.sources.fs.exists(path) {
            match self.sources.duck.open(path, false) {
                Ok(database) => {
                    attached = Some(Rc::new(Attached {
                        path: path.to_path_buf(),
                        relations: database.relations()?,
                        database,
                    }));
                },
                Err(DuckError::Missing { .. }) => {},
                Err(error) => return Err(error),
            }
        }

        self.attached
            .borrow_mut()
            .insert(path.to_path_buf(), attached.clone());
        Ok(attached)
    }
}

impl SourceCatalog for TableCatalog {
    fn implied(&self) -> Option<Arc<dyn Relation>> {
        self.implied.clone()
    }

    /// Reads a file by its path, relative to the workspace root, or a source by
    /// its name.
    ///
    /// A bare name reads a table or view of an attached database, or a data
    /// file by its stem, one that is open or one of the workspace's. A name
    /// with several matches is ambiguous.
    ///
    /// A dotted name of two parts, `schema.relation`, reads a table or view
    /// of an attached database. A name of three or more parts is unknown.
    fn resolve(
        &self,
        source: SourceName<'_>,
        options: &[SourceOption],
    ) -> Result<Arc<dyn Relation>, SourceError> {
        let path = match source {
            SourceName::File(path) => {
                paths::resolve(&*self.sources.fs, &self.sources.root, Path::new(path))
            },
            SourceName::Name([name]) => return self.bare(name, options),
            SourceName::Name([schema, name]) => {
                return self
                    .relation(schema, name, options)?
                    .ok_or(SourceError::Unknown);
            },
            SourceName::Name(_) => return Err(SourceError::Unknown),
        };
        self.file(&path, options)
    }
}

/// A DuckDB database a run attached, with the tables and views it held when
/// it opened.
struct Attached {
    path: PathBuf,
    database: Arc<dyn Database>,
    relations: Vec<RelationInfo>,
}

/// `relation` as a source, which refuses the first of `options`, since a
/// DuckDB relation takes none.
fn without_options(
    relation: DuckRelation,
    options: &[SourceOption],
) -> Result<Arc<dyn Relation>, SourceError> {
    match options.first() {
        Some(option) => Err(SourceError::Option(format!(
            "a DuckDB relation takes no option `{}`",
            option.name
        ))),
        None => Ok(Arc::new(relation)),
    }
}

/// Show each data file in the active workspace's panes as its buffer
/// presents, answering whether a pane or a table changed.
///
/// A pane that holds a saved session's [`View::Database`] first shows its
/// relation as a table again, with the database's catalog when the saved table
/// held it, or the label `Table (closed)` when the database is missing, does
/// not open, or lacks the relation. A parked tab's pane holds its view until
/// the tab shows.
///
/// A pane whose plain editor holds a CSV or TSV buffer presenting as Data View
/// shows a table over that editor, the one parked there when one waits, or a
/// fresh one. A fresh table over a file the workspace has not yet offered to
/// import shows the Import Notice, unless the session saves nothing, since
/// such a session could not remember the offer. A pane whose table reads a
/// CSV or TSV buffer presenting as Text parks the table. A diff view and a
/// conflict view keep their editor, and a Structured Text format shows its
/// editor whatever it presents as.
///
/// The cursors follow each other across the swap. A table set over its editor
/// takes the editor cursor's byte as its [`TableState::seek`], and
/// [`pump_tables`] moves the grid cursor to that byte's cell once the run over
/// the current text ends. A table that parks puts the editor cursor on its
/// grid cell's first byte, as [`park_table`] says.
///
/// A parked table leaves the workspace once its buffer is closed or the editor
/// it covers is gone, since nothing can bring it back then.
pub fn sync_data_views(stoat: &mut Stoat) -> bool {
    let restored = restore_relations(stoat);
    let Stoat {
        workspaces,
        active_workspace,
        settings,
        executor,
        persistence_disabled,
        ..
    } = stoat;
    let ws = &mut workspaces[*active_workspace];
    let open = &settings.data_view_open;
    let remember = !*persistence_disabled;

    let pane_ids: Vec<PaneId> = ws.panes.all_panes().map(|(id, _)| id).collect();
    let mut changed = false;
    for pane_id in pane_ids {
        changed |= match ws.panes.pane(pane_id).view {
            View::Editor(editor_id) => {
                show_table_over(ws, open, executor, pane_id, editor_id, remember)
            },
            View::Table(id) => {
                let text = ws
                    .tables
                    .get(id)
                    .and_then(|table| table.source.buffer())
                    .is_some_and(|buffer| {
                        table_presentation(&ws.buffers, open, buffer) == Some(Presentation::Text)
                    });
                text && park_table(ws, pane_id)
            },
            _ => false,
        };
    }

    let dropped = drop_stranded_tables(ws);
    restored || changed || dropped
}

/// Show each saved relation's [`View::Database`] in the active workspace's
/// panes as a table again, answering whether there was one.
///
/// A view saved from a table that held its database's catalog shows with the
/// catalog again, as opening the database file shows it.
fn restore_relations(stoat: &mut Stoat) -> bool {
    let saved: Vec<(PaneId, PathBuf, Option<RelationRef>, bool)> = stoat
        .active_workspace()
        .panes
        .all_panes()
        .filter_map(|(id, pane)| match &pane.view {
            View::Database {
                path,
                relation,
                catalog,
            } => Some((id, path.clone(), relation.clone(), *catalog)),
            _ => None,
        })
        .collect();

    let restored = !saved.is_empty();
    for (pane, path, relation, with_catalog) in saved {
        if let Some(id) = relation::restore(stoat, pane, &path, relation)
            && with_catalog
        {
            catalog::attach(stoat, id, &path);
        }
    }
    restored
}

/// Show a table in pane `pane_id` over its editor `editor_id` when the editor
/// is a plain one over a buffer presenting as a Data View table, answering
/// whether it did.
///
/// A table made here for a csv or tsv the workspace has not offered to import
/// shows the Import Notice when the session will `remember` the offer, and the
/// workspace records the file then. A parked table comes back as it was.
fn show_table_over(
    ws: &mut Workspace,
    open: &BTreeMap<String, DataOpen>,
    executor: &Executor,
    pane_id: PaneId,
    editor_id: EditorId,
    remember: bool,
) -> bool {
    let Some(editor) = ws.editors.get(editor_id) else {
        return false;
    };
    let buffer = editor.buffer_id;
    if editor.diff_view
        || editor.conflict_view.is_some()
        || table_presentation(&ws.buffers, open, buffer) != Some(Presentation::DataView)
    {
        return false;
    }

    let covered = Some(View::Editor(editor_id));
    let parked = ws
        .tables
        .iter()
        .find(|(_, table)| table.parked && table.covered == covered)
        .map(|(id, _)| id);
    let id = match parked {
        Some(id) => id,
        None => {
            let source = ws.buffers.path_for(buffer).and_then(|path| {
                let name = path.file_name()?.to_string_lossy().into_owned();
                Some((path.to_path_buf(), name, source_format(path)?))
            });
            let Some((path, name, format)) = source else {
                return false;
            };
            let source = TableSource::File { buffer, format };
            let id = insert_table(ws, executor.clone(), source, name, covered);

            let raw = matches!(format, SourceFormat::Csv | SourceFormat::Tsv);
            if remember && raw && ws.import_noticed.insert(path) {
                ws.tables[id].notice = true;
            }
            id
        },
    };

    let seek = ws.editors.get_mut(editor_id).map(|editor| {
        // The editor waits under the table, so a chord mode left on it would
        // come back with it when the buffer turns to Text.
        editor.mode = "normal".to_string();
        newest_offset(editor)
    });
    if let Some(table) = ws.tables.get_mut(id) {
        table.parked = false;
        table.seek = seek;
    }
    ws.panes.pane_mut(pane_id).view = View::Table(id);
    true
}

/// The byte of its buffer's text that `editor`'s newest cursor stands on.
fn newest_offset(editor: &mut EditorState) -> usize {
    let snapshot = editor.display_map.snapshot();
    let buffer = snapshot.buffer_snapshot();
    let newest = editor.selections.newest_anchor();
    let tail = buffer.resolve_anchor(&newest.tail());
    let head = buffer.resolve_anchor(&newest.head());
    stoat_text::cursor_offset(buffer.rope(), tail, head)
}

/// How buffer `id` presents when it holds a CSV or TSV file, the formats Data
/// View shows as a table, or `None` for any other buffer.
fn table_presentation(
    buffers: &BufferRegistry,
    open: &BTreeMap<String, DataOpen>,
    id: BufferId,
) -> Option<Presentation> {
    let (format, shown) = data_view::presented(buffers, open, id)?;
    (format.kind() == DataKind::Table).then_some(shown)
}

/// Take each parked table that nothing can bring back out of `ws`, answering
/// whether one left.
///
/// A parked table returns only to the editor it covers. It goes once that
/// editor is gone, as after the pane opens another file, since a later open of
/// the file seeds an editor of its own. It goes with a closed buffer too.
///
/// An editor that waits beneath another view, such as a commits list or a
/// shell, keeps its table. The pane shows the editor again once that view
/// closes, and the table returns to it from there.
fn drop_stranded_tables(ws: &mut Workspace) -> bool {
    let stranded: Vec<TableId> = ws
        .tables
        .iter()
        .filter_map(|(id, table)| match table.covered {
            Some(View::Editor(editor_id)) if table.parked => {
                Some((id, editor_id, table.source.buffer()?))
            },
            _ => None,
        })
        .filter(|&(_, editor_id, buffer)| {
            !ws.editors.contains_key(editor_id) || ws.buffers.get(buffer).is_none()
        })
        .map(|(id, ..)| id)
        .collect();

    for &id in &stranded {
        take_table(ws, id);
    }
    !stranded.is_empty()
}

/// Lands the active workspace's finished writes and its catalogs' finished
/// walks of the data files, shows each pane's data file as its buffer
/// presents, reads each query of the active workspace's tables that changed,
/// starts a run for each table whose buffer or query changed since its last
/// run, and takes in what the runs have sent.
///
/// A parked table runs nothing until it returns to its pane, except a JSON,
/// NDJSON, RON, or YAML file's while its query holds the keys or any text, and
/// one that a drill opened. A file's table of the active tab whose buffer has
/// left the registry closes back to the view it covered, and one elsewhere stays
/// as it is. A table whose run over the current text has ended moves its cursor
/// to its [`TableState::seek`].
///
/// The text a query is hosted over then shows only the lines of the records
/// that the query's last run over that text kept, in the run's order, with a
/// row that counts each run of lines it hides. A run that regrouped the records
/// has no such lines, so its rows show in the text's place, as [`derived`]
/// describes, and so does the text that an `into` a file would write.
///
/// A cell editor lives only while its table gives it the keys. A press on the
/// table or a palette action can give them to another part, and the editor of
/// such a table closes here without a write.
///
/// A query hosted over a file's text joins the history of the file once it has
/// given the keys back and its run has ended, and an empty one that has the keys
/// lists the newest of that history, as [`history`] describes.
///
/// Answers whether a write or a walk landed, a pane changed its view, a table
/// closed, a cell editor closed, a query was read, a run started, a message
/// came in, a seek moved a cursor, a hosted query's text changed shape or
/// gave its place to a result or an output, or the list of an empty query
/// changed, so a caller that drives the pumps to rest stops once nothing moves.
///
/// See also:
/// - [`write::apply`] and [`export::apply`], whose writes land here before any run starts.
/// - [`sync_data_views`] for how a pane follows its buffer's presentation.
pub fn pump_tables(stoat: &mut Stoat) -> bool {
    let landed = write::land(stoat);
    let exported = export::land(stoat);
    let listed = catalog::land_tasks(stoat);
    let synced = sync_data_views(stoat);
    let files = stoat.finder_list();
    let Stoat {
        workspaces,
        active_workspace,
        settings,
        executor,
        redraw_notify,
        syntax_styles,
        fs_host,
        duck_host,
        table_clock,
        scan_limits,
        language_registry,
        ..
    } = stoat;
    let ws = &mut workspaces[*active_workspace];

    let orphaned: Vec<PaneId> = ws
        .panes
        .all_panes()
        .filter_map(|(pane_id, pane)| match pane.view {
            View::Table(id) => ws
                .tables
                .get(id)
                .and_then(|table| table.source.buffer())
                .is_some_and(|buffer| ws.buffers.get(buffer).is_none())
                .then_some(pane_id),
            _ => None,
        })
        .collect();
    let mut moved = landed || exported || listed || synced || !orphaned.is_empty();
    for pane_id in orphaned {
        close_table_for_open(ws, executor, pane_id);
    }

    let left: Vec<InputView> = ws
        .tables
        .values_mut()
        .filter(|table| table.focus != TableFocus::Cell)
        .filter_map(|table| table.cell_edit.take())
        .map(|edit| edit.input)
        .collect();
    moved |= !left.is_empty();
    for input in &left {
        input.dispose(ws);
    }

    let context = RunContext {
        executor,
        redraw: redraw_notify,
        buffers: &ws.buffers,
        root: &ws.git_root,
        files: files.as_ref(),
        fs: fs_host,
        duck: duck_host,
        yaml: data_yaml::grammar(language_registry),
        structured: &ws.structured,
        clock: *table_clock,
        limits: *scan_limits,
    };
    for table in ws
        .tables
        .values_mut()
        .filter(|table| !table.rests(&ws.buffers))
    {
        let source = match table.source.buffer().map(|id| ws.buffers.get(id)) {
            Some(None) => continue,
            source => source.flatten(),
        };
        let query = ws.buffers.get(table.query_buffer);
        moved |= table.read_query(query.as_ref(), &mut ws.editors, syntax_styles);
        moved |= table.refresh(source.as_ref(), query.as_ref(), &context);
        mark_query_clean(query.as_ref());
        if table.drain(query.as_ref()) {
            moved = true;
            table.settle_time(executor.now());
            // A run sends its rows in batches, so the cursor waits for the run
            // to end before a shorter result pulls it in.
            if !table.result.running {
                table.clamp_cursor();
            }
            if table.layout == TableLayout::Tree {
                table.refresh_tree();
            }
        }
        moved |= table.adopt_stored(source.as_ref(), query.as_ref(), context.structured);
        if let Some(source) = &source {
            let version = source.read().expect("buffer poisoned").version();
            moved |= table.land_seek(version);
        }
    }
    moved |= hosted::sync(ws, &settings.data_view_open);
    if derived::sync(ws, executor, &settings.data_view_open) {
        // The structured store reads a result's text on the next turn, which
        // nothing else asks for once the run has ended.
        redraw_notify.notify_one();
        moved = true;
    }

    // The sync decides which tables show in place of their text, and the chips
    // of those count as a grid's do.
    for table in ws
        .tables
        .values_mut()
        .filter(|table| !table.rests(&ws.buffers))
    {
        let query = ws.buffers.get(table.query_buffer);
        moved |= table.read_query(query.as_ref(), &mut ws.editors, syntax_styles);
    }

    moved |= history::sync(ws, commit_picker::now_epoch(executor));
    moved
}

/// The versions of a table's `source` and `query` buffers, 0 for one it lacks.
fn versions_of(source: Option<&SharedBuffer>, query: Option<&SharedBuffer>) -> (u64, u64) {
    let version = |buffer: Option<&SharedBuffer>| {
        buffer.map_or(0, |buffer| {
            buffer.read().expect("buffer poisoned").version()
        })
    };
    (version(source), version(query))
}

/// Mark a table's query buffer clean once its edit closes.
///
/// A query is never unsaved work, and the quit confirmation lists every dirty
/// buffer. Marking clean seals an open undo group, so a query mid-insert waits
/// for its session to close, which keeps a typed query one undo step.
fn mark_query_clean(query: Option<&SharedBuffer>) {
    let Some(query) = query else {
        return;
    };
    let closed_edit = {
        let query = query.read().expect("buffer poisoned");
        query.dirty && !query.group_open()
    };
    if closed_edit {
        query.write().expect("buffer poisoned").mark_clean();
    }
}

/// Publish the [`run_marks`] of a run's `diagnostics` into `table`'s query
/// set as [`publish_marks`] does.
fn publish(table: &mut TableState, query: &TextBufferSnapshot, diagnostics: &[Diagnostic]) {
    let marks: Vec<Diagnostic> = run_marks(diagnostics).cloned().collect();
    publish_marks(table, query, &marks);
}

/// The diagnostics of a run that mark its query.
///
/// An `E-source` diagnostic with a place in the query concerns a source that the
/// query reads, so it marks that source. One with an empty span concerns the
/// table's own document or a read that failed, so it stays out of the marks. The
/// grid shows it in place of rows, [`status`] reads it beside kept ones, and a query
/// hosted over a file's text reads it in its head.
fn run_marks(diagnostics: &[Diagnostic]) -> impl Iterator<Item = &Diagnostic> {
    diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code != Code::Source || !diagnostic.span.is_empty())
}

/// Make `diagnostics` the whole of `table`'s query set, each pinned to its
/// span in `query`, the query's text the diagnostics were found in.
///
/// A span is clamped into the text. An empty one widens to the end of its
/// line's text, so a mark where parsing stopped underlines the rest of the
/// line. A fix follows its message.
///
/// The spans of the `E-syntax` ones become [`TableState::query_problems`].
fn publish_marks(table: &mut TableState, query: &TextBufferSnapshot, diagnostics: &[Diagnostic]) {
    let (published, spans): (Vec<_>, Vec<PublishedSpan>) = diagnostics
        .iter()
        .map(|diagnostic| {
            let (start, end) = span_in(&query.visible_text, diagnostic.span);
            let published = kit::lsp_diagnostic(diagnostic, LspRange::default());
            let anchors = (
                query.anchor_at(start, Bias::Right),
                query.anchor_at(end, Bias::Left),
            );
            (
                published,
                PublishedSpan {
                    anchors: Some(anchors),
                },
            )
        })
        .unzip();

    table.query_problems = diagnostics
        .iter()
        .zip(&spans)
        .filter(|(diagnostic, _)| diagnostic.code == Code::Syntax)
        .filter_map(|(_, span)| span.anchors)
        .map(|(start, end)| start..end)
        .collect();

    let path = PathBuf::from(QUERY_DIAGNOSTICS_PATH);
    table
        .diagnostics
        .replace_from_server(path, KIT_SOURCE.into(), published, spans);
}

/// The start and end of `span` in `text`, clamped into it, with an empty span
/// widened to the end of its line's text.
fn span_in(text: &Rope, span: Span) -> (usize, usize) {
    let len = text.len();
    let start = usize::try_from(span.start).map_or(len, |start| start.min(len));
    let end = usize::try_from(span.end).map_or(len, |end| end.clamp(start, len));
    if end > start {
        return (start, end);
    }
    let row = text.offset_to_point(start).row;
    let line_end = text.point_to_offset(Point::new(row, text.line_len(row)));
    (start, line_end.max(start))
}

/// The first of a span of `shown` rows or columns, out of `count`, that holds
/// `cursor`, the one nearest `first` that does.
///
/// The span stops short of space past the last of `count`, so a result that
/// shrank or a view that grew shows as much of the result as it holds. A view
/// that shows none puts the cursor's row or column first.
pub(crate) fn fit_axis(cursor: usize, first: usize, count: usize, shown: u16) -> usize {
    let first = first.min(count.saturating_sub(usize::from(shown)));
    if cursor < first {
        return cursor;
    }
    first.max((cursor + 1).saturating_sub(usize::from(shown).max(1)))
}

/// How many rows reached the step at place `step` of a run that ended in
/// `summary`, or `None` where the run has no count of them.
///
/// `scans` is the run's [`TableState::reads_scan`]. Without it the run counted what
/// is behind the query's source and not what the source gave to its first step.
fn reached(summary: &Summary, step: usize, scans: bool) -> Option<u64> {
    match step.checked_sub(1) {
        Some(before) => summary.step_counts.get(before).copied().flatten(),
        None => scans.then_some(summary.scanned),
    }
}

/// Whether `row` came from record `record` of `doc`.
fn came_from(row: &Row, doc: &Arc<Doc>, record: usize) -> bool {
    row.origin.as_ref().is_some_and(|origin| {
        Arc::ptr_eq(origin.doc(), doc) && origin.position() as usize == record
    })
}

/// The ends of the steps of tree path `path`, in order, the last at the end
/// of the path.
///
/// A step starts at a `.` or a `[` outside backticks, so a key in backticks
/// that holds either is one step.
fn step_ends(path: &str) -> impl Iterator<Item = usize> {
    let mut quoted = false;
    path.char_indices()
        .filter(move |&(at, c)| {
            quoted ^= c == '`';
            at > 0 && !quoted && matches!(c, '.' | '[')
        })
        .map(|(at, _)| at)
        .chain([path.len()])
}

/// Split a table view's pane `area` into its query, chip strip, header, and
/// body, for a result of `rows` rows and a query of `query_lines` lines.
///
/// A row at the top and the bottom and a column at each side stay clear for
/// the frame. The query takes the first rows inside them, one per line of its
/// text, at least one and at most eight, and the chip strip the row after it.
/// Neither takes a row the body needs to keep three, and the strip takes its
/// row after the query's first line and ahead of its second. The header is
/// the next row, and the rest is the body. The gutter holds the widest row
/// number, at least two digits, with a cell on each side of it.
///
/// A `join` box takes the three rows over the frame's bottom border, and the
/// regions lay out in the rows above it, so the body gives up three rows.
pub fn regions(area: Rect, rows: usize, query_lines: u32, join: bool) -> TableRegions {
    let inner = Rect {
        x: area.x.saturating_add(1),
        y: area.y.saturating_add(1),
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    };
    let height = match join {
        true => inner.height.saturating_sub(JOIN_ROWS),
        false => inner.height,
    };
    let room = height.saturating_sub(1).saturating_sub(BODY_ROWS_MIN);
    let chip_rows = u16::from(room >= 2);
    let query_rows = u16::try_from(query_lines.clamp(1, QUERY_ROWS_MAX))
        .unwrap_or(u16::MAX)
        .min(room - chip_rows);
    let top = query_rows + chip_rows;
    let below = height.saturating_sub(top);
    let digits = rows.checked_ilog10().map_or(1, |log| log + 1).max(2);
    TableRegions {
        query: Rect {
            height: query_rows,
            ..inner
        },
        chips: Rect {
            y: inner.y.saturating_add(query_rows),
            height: chip_rows,
            ..inner
        },
        header: Rect {
            y: inner.y.saturating_add(top),
            height: below.min(1),
            ..inner
        },
        body: Rect {
            y: inner.y.saturating_add(top).saturating_add(1),
            height: below.saturating_sub(1),
            ..inner
        },
        gutter: u16::try_from(digits).unwrap_or(u16::MAX).saturating_add(2),
    }
}

/// The first of `spans` whose left and right edges hold `x`, the right one
/// past its last, as [`TableState::hit`] reads a paint's edges.
fn spanning<T: Copy>(spans: &[(T, u32, u32)], x: u32) -> Option<T> {
    spans
        .iter()
        .find(|&&(_, left, right)| (left..right).contains(&x))
        .map(|&(item, ..)| item)
}

/// The Type Tag of `column` in `table`'s header, the type of the values it
/// holds.
///
/// A column of a result whose rows came straight from DuckDB takes its
/// [`engine_type`]. A database's other columns take none, as a result the
/// native engine finished shows no tag. A column the document's reader
/// inferred a kind for, such as a CSV column, takes that kind, which a stray
/// cell does not move. Any other column takes the kind most of its cells
/// hold, or [`None`] when no row holds a value at it.
pub fn type_tag<'a>(table: &'a TableState, column: &Column) -> Option<&'a str> {
    if let Some(tag) = engine_type(table, column) {
        return Some(tag);
    }
    if matches!(table.source, TableSource::Database { .. }) {
        return None;
    }
    let inferred = table.doc.as_ref().and_then(|(_, doc)| {
        doc.columns()
            .iter()
            .find(|read| matches!(column.path.as_slice(), [key] if *key == read.name))
            .map(|read| read.kind)
    });
    inferred.or_else(|| column.kinds.dominant()).map(Kind::name)
}

/// The DuckDB type of `column` in `table`'s result, as [`DuckType::tag`]
/// writes it for a table's header, such as `DECIMAL(10,2)` or
/// `STRUCT(name, tier)`.
///
/// [`None`] for every column of a result the native engine finished, as every
/// result of a file's table is.
pub fn engine_type<'a>(table: &'a TableState, column: &Column) -> Option<&'a str> {
    if table.result.types.is_empty() {
        return None;
    }
    table
        .result
        .engine
        .iter()
        .find(|engine| engine.path == column.path)
        .map(|engine| engine.tag.as_str())
}

/// The marks `chips` put after the name of the column `name` in a table's
/// header.
///
/// A chip marks the column it reads, the one a filter condition tests against
/// a literal or a sort key orders by as a bare path. A sort's mark is a
/// triangle that points the way its chip's arrow does.
///
/// A chip on a path inside a column marks every column its path runs through,
/// so `customer.tier == "gold"` marks a STRUCT column `customer`. A column
/// whose name only starts the path's first name, such as `cust`, takes no
/// mark.
pub fn header_marks(chips: &[Chip], name: &str) -> HeaderMarks {
    // A column of one key, such as text, takes backticks in a path whose next key
    // would make the two spell a function, as in `text`.lower.
    let quoted = (!name.contains('.')).then(|| format!("`{name}`"));
    let runs_through = |column: &str| {
        iter::once(name)
            .chain(quoted.as_deref())
            .filter_map(|name| column.strip_prefix(name))
            .any(|rest| rest.is_empty() || rest.starts_with(['.', '[']))
    };
    let marks =
        |chip: &&Chip, kind| chip.kind == kind && chip.column.as_deref().is_some_and(runs_through);
    HeaderMarks {
        filtered: chips.iter().any(|chip| marks(&chip, ChipKind::Filter)),
        sorted: chips
            .iter()
            .find(|chip| marks(chip, ChipKind::Sort))
            .and_then(|chip| match chip.label.chars().next() {
                Some('\u{2193}') => Some('\u{25bc}'),
                Some('\u{2191}') => Some('\u{25b2}'),
                _ => None,
            }),
    }
}

/// The Frame Label of `table`, which says what backs the grid and how the
/// view holds it.
///
/// A file's raw frame reads the source's name and its records read into
/// memory. A `compressed` source adds `gzip`, the format its text was
/// decompressed from. A relation's own frame reads `duckdb`, the database
/// file's name, and the relation's qualified name, and ends in the time of
/// the write that made the relation, as [`write::created_text`] words it, when
/// [`TableState::created`] holds one. A query frame reads `query`
/// and the rows the query derived, counted once its run ends.
///
/// A file's label ends `read only` unless `table` is `editable`, its cells
/// writing back to its file as [`TableState::editable`] decides. A query
/// frame's table never is, so its label always ends `read only`.
pub fn frame_label(table: &TableState, compressed: bool, editable: bool) -> String {
    let access = if editable { "" } else { " \u{b7} read only" };
    match (table.frame, &table.source) {
        (FrameKind::Raw | FrameKind::Duck, TableSource::File { .. }) => {
            let gzip = if compressed { " \u{b7} gzip" } else { "" };
            format!("{} \u{b7} raw{gzip} \u{b7} in memory{access}", table.name)
        },
        (FrameKind::Raw | FrameKind::Duck, TableSource::Database { path, relation }) => {
            let file = paths::display_name(path);
            let created = table.created.map_or_else(String::new, |at| {
                format!(" \u{b7} {}", write::created_text(at))
            });
            match relation {
                Some(relation) => {
                    format!(
                        "duckdb \u{b7} {file} \u{203a} {}{created}",
                        relation.qualified()
                    )
                },
                None => format!("duckdb \u{b7} {file}{created}"),
            }
        },
        (FrameKind::Query, _) => {
            let count = table
                .result
                .summary
                .as_ref()
                .map_or_else(String::new, |summary| {
                    let rows = usize::try_from(summary.rows).unwrap_or(usize::MAX);
                    let noun = if rows == 1 { "row" } else { "rows" };
                    format!(" \u{b7} {} {noun}", cell_text::grouped(rows))
                });
            format!("query{count}{access}")
        },
    }
}

/// The heading and the body of `table`'s Import Notice while the view shows
/// one, or `None`.
///
/// The body names the file's format, and for a `compressed` file it says the
/// import reads through the gzip and leaves the file as it is.
///
/// See also:
/// - [`NOTICE_KEYS`] for the keys the notice offers under its body.
pub fn notice_text(table: &TableState, compressed: bool) -> Option<[String; 2]> {
    let TableSource::File { format, .. } = table.source else {
        return None;
    };
    if !table.notice {
        return None;
    }

    let gzip = if compressed {
        " \u{b7} the .gz is read through, never rewritten"
    } else {
        ""
    };
    Some([
        "Import to DuckDB for joins, group and edits".to_string(),
        format!(
            "raw {} gives sort and filter only, on the parsed text{gzip}",
            format.label()
        ),
    ])
}

/// The key and the words the chip strip reads in place of its hint while
/// `table` has a write pending or running, or `None` with neither.
///
/// For a write [`TableState::pending_into`] holds, the words say what the
/// write does to its table, such as ` apply · creates main.rev_by_rep`, and
/// start with a space so they read on from the key. A pending file reads its
/// path as the query writes it, such as ` apply · creates big.csv`.
///
/// While a write runs, the key is empty and the words read `writing` and its
/// table or its file, such as `writing main.rev_by_rep`.
pub fn sink_hint(table: &TableState) -> Option<(&'static str, String)> {
    if let Some(write) = &table.write {
        return Some(("", format!("writing {}", write.table)));
    }
    if let Some(export) = &table.export {
        return Some(("", format!("writing {}", export.shown)));
    }

    let (mode, target): (IntoMode, &dyn Display) = match table.pending_into() {
        Some(into) => (into.mode, &into.table),
        None => {
            let output = table.pending_output()?;
            (output.mode, &output.path)
        },
    };
    let does = match mode {
        IntoMode::Create => "creates",
        IntoMode::Replace => "replaces",
        IntoMode::Append => "appends to",
    };
    Some(("Enter", format!(" apply \u{b7} {does} {target}")))
}

/// The [`TableState::corner_label`] of a table that no drill opened, which gives
/// the query's language and the kind of `frame`, the table's frame.
fn query_label(frame: FrameKind) -> &'static str {
    match frame {
        FrameKind::Raw => "query \u{b7} Kit \u{b7} raw",
        FrameKind::Query => "query \u{b7} Kit \u{b7} query",
        FrameKind::Duck => "query \u{b7} Kit \u{b7} duckdb",
    }
}

/// What `table`'s pane status row says of its source and of the cursor's
/// place.
///
/// A `compressed` source adds `gzip` to the kind. A relation's kind reads
/// `duckdb table` or `duckdb view` by the relation its last run read, and
/// `duckdb` before a run reads one. Counts group their thousands with commas,
/// and the place counts rows from 1. Under the tree layout the place is the
/// [`TableState::tree_path`] of the cursor's row, such as `$[1].status`. A row
/// that a document read goes by its path in the document there, and any other
/// row by its place in the result.
///
/// A structured source's facts go on to count the keys its result's records
/// hold and the uneven ones, from [`shape::profile`], while the result is a
/// [`TreeRoot::List`]. A lone record and a YAML stream count none, since the
/// keys of one record, or of documents that need not share them, warn of no
/// schema.
///
/// A relation's facts read its columns, its nested columns, a table's rows,
/// and its comment, and `no tables` once a run ends without one. They are
/// empty until a run reads the relation or ends. While a row is open they end
/// by naming it, such as `row 2 expanded`. A relation's place reads the
/// cursor's column before its row, such as `product · row 4`, in a query frame
/// too. On the row numbers it reads the row alone, and on a detail row the row
/// and the detail row's path, such as `row 2 · customer.tier`.
///
/// An edit can leave a file that does not read, and a relation's read can fail,
/// while the rows of an earlier run stay. The facts are then the reason, such as
/// `orders.json: line 1, column 3: missing } for the object on line 1`, until a run
/// reads the source again.
///
/// A view that holds a catalog speaks of its database in place of its
/// relation. Its kind reads the database's file name outside a query frame,
/// and its facts count the database's tables and views and the catalog's raw
/// files, such as `3 tables · 1 view · 1 raw file`, dropping a count of zero
/// and reading `empty` with nothing to count. Its place reads as a relation's.
pub fn status(table: &TableState, compressed: bool) -> TableStatus {
    let gzip = if compressed { " \u{b7} gzip" } else { "" };
    let result = &table.result;
    let place = match table.layout {
        TableLayout::Grid => result
            .columns
            .get(table.cursor.1)
            .filter(|_| !result.rows.is_empty())
            .map(|column| {
                let row = cell_text::grouped(table.cursor.0 + 1);
                match (&table.source, table.spot, table.detail()) {
                    (TableSource::File { .. }, ..) => format!(
                        "{row} / {} \u{b7} {}",
                        cell_text::grouped(result.rows.len()),
                        column.name
                    ),
                    (TableSource::Database { .. }, GridSpot::Detail(_), Some(detail)) => {
                        format!("row {row} \u{b7} {}", table.details[detail].path)
                    },
                    (TableSource::Database { .. }, GridSpot::Lead, _) => format!("row {row}"),
                    (TableSource::Database { .. }, ..) => {
                        format!("{} \u{b7} row {row}", column.name)
                    },
                }
            }),
        TableLayout::Tree => table.tree_path(),
    };

    if let Some(catalog) = &table.catalog {
        let kind = match table.frame {
            FrameKind::Raw | FrameKind::Duck => paths::display_name(&catalog.database),
            FrameKind::Query => "query".to_string(),
        };
        return TableStatus {
            name: table.name.clone(),
            kind,
            facts: catalog_facts(catalog),
            place,
            frame: table.frame,
        };
    }

    let relation_known =
        table.relation.is_some() || result.summary.is_some() || !result.diagnostics.is_empty();
    let mut facts = match (&table.source, &table.doc) {
        (TableSource::File { format, .. }, Some((_, doc))) => facts(*format, doc),
        (TableSource::Database { .. }, _) if relation_known => {
            let mut facts = relation::facts(table.relation.as_ref());
            if let Some(open) = table.open() {
                let row = cell_text::grouped(open + 1);
                facts.push_str(&format!(" \u{b7} row {row} expanded"));
            }
            facts
        },
        _ => String::new(),
    };
    if !facts.is_empty()
        && table.source.structured()
        && !result.columns.is_empty()
        && shape::tree_root(&result.rows) == TreeRoot::List
    {
        let profile = shape::profile(&result.columns, result.rows.len());
        facts.push_str(&format!(
            " \u{b7} {} seen \u{b7} {}",
            counted(profile.keys, "key"),
            counted(profile.warnings, "schema warning")
        ));
    }
    for (name, target) in &table.resolved {
        facts.push_str(&format!(" \u{b7} {name} \u{2192} {target}"));
    }
    if !table.result.rows.is_empty()
        && let Some(unread) = table.unread_source()
    {
        facts = unread.to_string();
    }

    TableStatus {
        name: table.name.clone(),
        kind: match (table.frame, &table.source) {
            (FrameKind::Raw | FrameKind::Duck, TableSource::File { format, .. }) => {
                format!("raw {}{gzip}", format.label())
            },
            (FrameKind::Raw | FrameKind::Duck, TableSource::Database { .. }) => {
                let kind = match table.relation.as_ref().map(|info| info.kind) {
                    Some(RelationKind::Table) => "duckdb table",
                    Some(RelationKind::View) => "duckdb view",
                    None => "duckdb",
                };
                kind.to_string()
            },
            (FrameKind::Query, _) => "query".to_string(),
        },
        facts,
        place,
        frame: table.frame,
    }
}

/// The shape of `doc`, read as `format`, as a table's status row says it.
///
/// A CSV or a TSV reads its columns, the delimiter its document was read by,
/// and its header row. A root array of JSON, JSONC, or JSON5 reads its
/// elements, and any other root reads as one object. NDJSON reads its lines.
/// A RON root that is a struct with a name reads the name and its fields,
/// such as `struct Theme · 6 fields`, and any other RON root reads as one
/// object. A YAML file reads its documents, such as `2 documents`.
///
/// A document with errors adds their count, so its shape is not taken for a
/// clean file's.
pub(crate) fn facts(format: SourceFormat, doc: &Arc<Doc>) -> String {
    let shape = match format {
        SourceFormat::Csv | SourceFormat::Tsv => {
            let cols = counted(doc.columns().len(), "col");
            match doc.format() {
                Format::Delimited(delimiter) => {
                    let name = delimiter_name(delimiter);
                    format!("{cols} \u{b7} {name} \u{b7} header row")
                },
                Format::Json(_) | Format::Ron | Format::Yaml => cols,
            }
        },
        SourceFormat::Json | SourceFormat::Jsonc | SourceFormat::Json5 => match doc.root().kind() {
            Kind::List => format!("array of {}", counted(doc.record_count(), "object")),
            _ => "1 object".to_string(),
        },
        SourceFormat::Ndjson => counted(doc.record_count(), "line"),
        SourceFormat::Ron => {
            let root = doc.root();
            match named_struct(&root) {
                Some((tag, fields)) => format!(
                    "struct {tag} \u{b7} {}",
                    counted(fields.len().unwrap_or_default(), "field")
                ),
                None => "1 object".to_string(),
            }
        },
        SourceFormat::Yaml => counted(doc.record_count(), "document"),
    };
    match doc.error_count() {
        0 => shape,
        errors => format!("{shape} \u{b7} {}", counted(errors, "error")),
    }
}

/// The name and the fields of `root`, a RON document's root, when it is a
/// struct with a name, such as `Theme(a: 1)`.
///
/// The status row's [`facts`] read the struct by its name and fields, and the
/// chip strip's [`count_text`] counts structs where the root is one.
fn named_struct(root: &NodeRef) -> Option<(&str, NodeRef)> {
    let fields = root
        .payload()
        .filter(|payload| payload.kind() == Kind::Record)?;
    Some((root.tag()?, fields))
}

/// The word a table's status row says for `delimiter`, the byte between the
/// cells of a CSV or a TSV, such as `semicolon`, or the byte in single quotes
/// where it has no word.
fn delimiter_name(delimiter: u8) -> Cow<'static, str> {
    match delimiter {
        b',' => Cow::Borrowed("comma"),
        b'\t' => Cow::Borrowed("tab"),
        b';' => Cow::Borrowed("semicolon"),
        b'|' => Cow::Borrowed("pipe"),
        other => Cow::Owned(format!("'{}'", char::from(other))),
    }
}

/// The facts of the status row of a view that holds `catalog`, the counts of
/// its database's tables and views and of its raw files.
///
/// A relation that a write from the view made counts as a table, since a
/// write makes only tables.
fn catalog_facts(catalog: &Catalog) -> String {
    let rows = |kinds: &[CatalogKind]| {
        catalog
            .rows
            .iter()
            .filter(|row| kinds.contains(&row.kind))
            .count()
    };
    let counts = [
        (rows(&[CatalogKind::Table, CatalogKind::Created]), "table"),
        (rows(&[CatalogKind::View]), "view"),
        (catalog.files.len(), "raw file"),
    ];

    let parts: Vec<String> = counts
        .into_iter()
        .filter(|&(n, _)| n > 0)
        .map(|(n, noun)| counted(n, noun))
        .collect();
    match parts.is_empty() {
        true => "empty".to_string(),
        false => parts.join(" \u{b7} "),
    }
}

/// `n` and `noun`, the noun plural unless `n` is one, with the count's
/// thousands grouped by commas, such as `1,200 lines`.
pub fn counted(n: usize, noun: &str) -> String {
    match n {
        1 => format!("1 {noun}"),
        n => format!("{} {noun}s", cell_text::grouped(n)),
    }
}

/// The chip strip's count of the rows `table`'s last run kept, such as `3 of
/// 10 rows`, and the notes after it, each a step's count of the rows it
/// skipped and why, such as ` · 1 skipped: qty is a string`.
///
/// A note of the rows that a null test dropped for a missing path is left out,
/// since the test did judge them and skipped none.
///
/// The count reads `documents` for a YAML file, `structs` for a RON file
/// whose root is a struct with a name, `records` for any other RON root and
/// every JSON dialect, and `rows` for a delimited file or a database's
/// relation. It gives the source's total when the source knows it and the
/// run kept another number. Both are empty until a run ends.
///
/// Each note opens with the dot that parts it from the words before it, so the
/// strip can leave off the notes that do not fit. It colors them apart from the
/// count.
pub fn count_text(table: &TableState) -> (String, Vec<String>) {
    let Some(summary) = &table.result.summary else {
        return (String::new(), Vec::new());
    };
    let grouped = |n: u64| cell_text::grouped(usize::try_from(n).unwrap_or(usize::MAX));
    let (count, last) = match summary.total.filter(|&total| total != summary.rows) {
        Some(total) => (
            format!("{} of {}", grouped(summary.rows), grouped(total)),
            total,
        ),
        None => (grouped(summary.rows), summary.rows),
    };
    let plural = match last {
        1 => "",
        _ => "s",
    };
    let notes = summary
        .notes
        .iter()
        .filter(|note| note.kind != RunNoteKind::MissingNull)
        .map(|note| format!(" \u{b7} {} {}", grouped(note.count), note.text))
        .collect();
    (format!("{count} {}{plural}", count_noun(table)), notes)
}

/// The noun the chip strip's count reads for one of the rows `table` holds,
/// by what its source holds.
///
/// A YAML file holds documents, and a RON file whose root is a struct with a
/// name, as [`named_struct`] tells, holds one struct. Any other RON root and
/// every JSON dialect hold records. A delimited file and a database's
/// relation hold rows.
fn count_noun(table: &TableState) -> &'static str {
    match table.source.format() {
        Some(SourceFormat::Yaml) => "document",
        Some(SourceFormat::Ron) => {
            let named = table
                .doc
                .as_ref()
                .is_some_and(|(_, doc)| named_struct(&doc.root()).is_some());
            match named {
                true => "struct",
                false => "record",
            }
        },
        Some(
            SourceFormat::Json | SourceFormat::Jsonc | SourceFormat::Json5 | SourceFormat::Ndjson,
        ) => "record",
        Some(SourceFormat::Csv | SourceFormat::Tsv) | None => "row",
    }
}

/// The Capability Strip of a raw file's table, each entry with whether the
/// table can do it.
///
/// The engine sorts, filters, groups, and joins a raw file's records, so
/// those entries are lit. `edit` is lit for an `editable` table, one whose
/// cells write back to its file as [`TableState::editable`] decides.
pub fn capabilities(editable: bool) -> [(&'static str, bool); 5] {
    [
        ("sort", true),
        ("filter", true),
        ("group", true),
        ("join", true),
        ("edit", editable),
    ]
}

/// The text that a commit of `typed` in a cell editor over `node`, a value of a
/// JSON, NDJSON, RON, or YAML file, writes in the value's place.
///
/// Over a string the text spells a string whatever `typed` reads as, so `9` in
/// place of `lamp` is `"9"`. Over any other value `typed` goes in as it stands,
/// blanks at its ends aside, where the file's format reads all of it as one value
/// that is no list, no record, and no tagged value. So a changed digit leaves
/// `0x1F` in its base and a RON `2u8` with its type.
///
/// Text that the format reads as no such value goes in as a string, such as a
/// word over a number or a number with a comment behind it. A YAML date is such a
/// word, since the core schema reads it as a string. A null and a quoted string can
/// be typed as JSON spells them in each format, so `null` over a number of a RON
/// file is `None`.
///
/// `yaml` is the editor's YAML grammar. Without it a YAML file takes only what
/// JSON reads as a value, and any other text as a string.
pub fn spelled(typed: &str, node: &NodeRef, yaml: Option<&Language>) -> String {
    let string = || mutate::spell_over(&Value::Str(typed.into()), node);
    let text: Arc<str> = typed.trim().into();
    if node.kind() == Kind::String || text.is_empty() {
        return string();
    }

    let whole = |doc: &Arc<Doc>| {
        let root = doc.root();
        doc.problems().is_empty() && root.scalar().is_some() && root.span() == (0..text.len())
    };
    // YAML reads a plain word as a string, which `set` writes in quotes, and an alias,
    // an anchor, or a tag with no value behind it as a null.
    let word = |doc: &Arc<Doc>| {
        let plain = doc.root().kind() == Kind::String && !text.starts_with(['"', '\'']);
        doc.format() == Format::Yaml && (plain || text.starts_with(['*', '&', '!']))
    };
    let format = node.doc().format();
    let read = read_values("cell", Arc::clone(&text), format, yaml);
    if read.is_some_and(|doc| whole(&doc) && !word(&doc)) {
        return text.to_string();
    }

    let read = json::read("cell", Arc::clone(&text), Dialect::Json);
    match whole(&read) {
        true => mutate::spell_over(&Value::Node(read.root()), node),
        false => string(),
    }
}

/// The text that a cell editor over `node`, a value of a JSON, NDJSON, RON, or
/// YAML file, starts from, or `None` for a value that takes no edit, as
/// [`TableState::editable_cell`] tells them.
fn value_seed(node: &NodeRef) -> Option<String> {
    let scalar = node.scalar()?;
    // The `<<` of a merge key reads as a null whose text is its alias.
    if node.aliased() || node.form() == Form::Merge {
        return None;
    }
    style::replace_value(node, "")?;

    Some(match scalar {
        Scalar::Str(content) => content.to_string(),
        // The text of a YAML null can be an anchor or a tag alone.
        Scalar::Null if node.text().starts_with(['&', '!']) => String::new(),
        _ => node.text().to_string(),
    })
}

/// Put a table over `source` into `ws`, with its query in an editor over a
/// scratch buffer of its own, and answer its id.
///
/// See also:
/// - [`take_table`], where the table leaves with its query's editor and buffer.
pub fn insert_table(
    ws: &mut Workspace,
    executor: Executor,
    source: TableSource,
    name: String,
    covered: Option<View>,
) -> TableId {
    let (query_buffer, shared) = ws.buffers.new_scratch();
    let editor = EditorState::new(query_buffer, shared, executor, ws.redraw_notify.clone());
    let query_editor = ws.editors.insert(editor);
    let table = TableState::new(source, name, covered, query_editor, query_buffer);
    ws.tables.insert(table)
}

/// Take table `id` out of `ws`, the one place a table leaves the workspace.
///
/// Its pending run drops with it, which stops the run. Its query's editor
/// and scratch buffer leave with it, and so do an open cell editor's, so no
/// close leaves the query's text or a typed value behind as a buffer of its
/// own. A pane that shows the query's result shows the file's text again.
pub fn take_table(ws: &mut Workspace, id: TableId) -> Option<TableState> {
    derived::show_source(ws, id);
    let mut table = ws.tables.remove(id)?;
    ws.editors.remove(table.query_editor);
    ws.buffers.remove(table.query_buffer);
    if let Some(edit) = table.cell_edit.take() {
        edit.input.dispose(ws);
    }
    Some(table)
}

/// The table parked behind `editor`, the editor of a JSON, NDJSON, RON, or
/// YAML file, which a view of the file shows again with its query.
///
/// A csv or tsv file's parked table returns as its buffer presents, as
/// [`sync_data_views`] shows it, so no editor hosts one.
pub fn hosted(ws: &Workspace, editor: EditorId) -> Option<TableId> {
    hosted_among(&ws.tables, editor)
}

/// The table [`hosted`] behind `editor` whose query draws as a head over the
/// editor's text, while the query holds the keys or any text.
///
/// A blank query whose table has the keys on the text draws no head, so the
/// file keeps the strip a Data View draws over it. The query of a
/// [`TableState::drilled`] table draws one all the same.
///
/// See also:
/// - [`head_height`] for the px the head takes.
pub fn hosted_head(
    tables: &SlotMap<TableId, TableState>,
    buffers: &BufferRegistry,
    editor: EditorId,
) -> Option<TableId> {
    hosted_among(tables, editor).filter(|&id| !tables[id].rests(buffers))
}

/// The table whose rows the last paint of `editor`'s pane showed in place of its
/// text, or `None` for a pane that shows the text.
///
/// A pane with no room for the head of the query draws the text under a hosted
/// `flatten` too, so the keys and the wheel there stay with the text.
///
/// While a jump into the file lands, the table gives its keys to the text and
/// this answers `None`, from [`enter_text`] until [`follow_jumps`].
///
/// See also:
/// - [`TableState::flattened`] for the runs whose rows show so.
pub fn flattened_over(ws: &Workspace, editor: EditorId) -> Option<TableId> {
    ws.editors.get(editor)?.query_head.as_ref()?;
    hosted(ws, editor).filter(|&id| {
        let table = &ws.tables[id];
        table.flattened && table.follow.is_none()
    })
}

/// The board px of a hosted query's head over a file's text, for a query of
/// `lines` lines with a `noted` row under them or not, and a block of `message`
/// board px under its chip row, 0 without one. The chip row of a head that
/// `scans` closes with the scan of the run that is out.
///
/// The head stacks the query's lines between a 4 px pad over and under them,
/// a 1 px rule, the 26 px chip row, a 1 px rule, and the 4 px pad over the
/// text, as the StructQueryFilter board sets them. That is 18N + 40 px for N
/// lines, where N counts from one to eight as the head shows them. A chip row
/// that scans takes 30 px, as the JsonQueryLarge board sets it. The 28 px note
/// row stands inside the pads under the lines, as the StructQueryMutate board
/// sets it. It says why the query was refused, or what a `set` through an `at`
/// or a `flatten` writes. The block of [`TableState::head_message`] stands
/// between the chip row's rule and the pad over the text, as the JsonQueryErrors
/// board sets it.
pub fn head_height(lines: u32, noted: bool, message: u16, scans: bool) -> u16 {
    let lines = u16::try_from(lines.clamp(1, QUERY_ROWS_MAX)).unwrap_or(1);
    let note = match noted {
        true => NOTE_PX,
        false => 0,
    };
    let query = 2 * QUERY_PAD_PX + lines * ROW_PX + note;
    let chips = RULE_PX + hosted_strip_px(scans) + RULE_PX;
    query + chips + message + HOSTED_TEXT_PAD_PX
}

/// The board px of the chip row of a hosted query, whether it `scans` or not.
fn hosted_strip_px(scans: bool) -> u16 {
    match scans {
        true => HOSTED_SCAN_STRIP_PX,
        false => HOSTED_STRIP_PX,
    }
}

/// The parked table of a JSON, NDJSON, RON, or YAML file that waits behind
/// `editor`, among `tables`, which [`hosted`] and [`hosted_head`] answer from.
///
/// It waits behind the file's editor, and behind the editor that shows what its
/// query gives in place of the file's text.
fn hosted_among(tables: &SlotMap<TableId, TableState>, editor: EditorId) -> Option<TableId> {
    let covered = Some(View::Editor(editor));
    let shows_result = |table: &TableState| {
        table
            .derived
            .as_ref()
            .is_some_and(|result| result.editor == editor)
    };
    tables
        .iter()
        .find(|(_, table)| {
            table.parked
                && table.source.structured()
                && (table.covered == covered || shows_result(table))
        })
        .map(|(id, _)| id)
}

/// The table that holds the query of `editor`, the editor of a JSON, NDJSON,
/// RON, or YAML file, parking a new table of the file behind it when none is
/// [`hosted`] there.
///
/// Answers `None` for the editor of any other file.
pub fn host_query(ws: &mut Workspace, executor: Executor, editor: EditorId) -> Option<TableId> {
    if let Some(id) = hosted(ws, editor) {
        return Some(id);
    }

    let buffer = ws.editors.get(editor)?.buffer_id;
    let path = ws.buffers.path_for(buffer)?;
    let format = source_format(path).filter(|format| format.structured())?;
    let name = path.file_name()?.to_string_lossy().into_owned();
    let source = TableSource::File { buffer, format };
    let id = insert_table(ws, executor, source, name, Some(View::Editor(editor)));
    ws.tables[id].parked = true;
    Some(id)
}

/// The table whose query the focused split pane edits, the table view the
/// pane shows or the table [`hosted`] behind the Structured Text it shows.
///
/// A dock, or a pane that shows anything else, answers `None`.
pub fn query_table_id(ws: &Workspace) -> Option<TableId> {
    if let Some(id) = ws.focused_table_id() {
        return Some(id);
    }
    let FocusTarget::SplitPane = ws.focus else {
        return None;
    };
    match ws.panes.pane(ws.panes.focus()).view {
        View::Editor(editor) => hosted(ws, editor),
        _ => None,
    }
}

/// The table of the query hosted in the focused split pane, while the query's head
/// shows the scan bar of a run that is out.
///
/// A blank query that has given the keys back draws no head, though its run can be out.
/// A table view of the file draws no scan bar. Both answer `None`.
///
/// See also:
/// - [`TableState::cancel_run`] to stop that run.
pub fn scanning_query(ws: &Workspace) -> Option<TableId> {
    query_table_id(ws).filter(|&id| {
        let table = ws.tables.get(id).filter(|table| table.parked);
        table.is_some_and(|table| table.scans() && !table.rests(&ws.buffers))
    })
}

/// Give the keys of pane `pane` back to its file's text from the query hosted
/// behind it, leaving the query in normal mode, and answer whether the keys
/// moved.
///
/// An open Value Menu closes as its keys go back to the text. A table view keeps
/// its focus, and so does a pane whose query does not have the keys.
///
/// See also:
/// - [`enter_text`] for a jump into the file.
pub fn leave_query(ws: &mut Workspace, pane: PaneId) -> bool {
    let View::Editor(editor) = ws.panes.pane(pane).view else {
        return false;
    };
    let Some(id) = hosted(ws, editor) else {
        return false;
    };
    let table = &mut ws.tables[id];
    if !matches!(table.focus, TableFocus::Query | TableFocus::Menu) {
        return false;
    }

    table.focus = TableFocus::Grid;
    table.value_menu = None;
    let query = table.query_editor;
    if let Some(query) = ws.editors.get_mut(query) {
        query.mode = "normal".to_string();
        query.pinned = false;
    }
    unpick(ws, id);
    true
}

/// Take the ground of the value a Value Menu acts on off the text that table
/// `id` is hosted behind, and off its query's result, as the menu closes.
pub fn unpick(ws: &mut Workspace, id: TableId) {
    let Some(table) = ws.tables.get(id) else {
        return;
    };
    let host = match table.covered {
        Some(View::Editor(editor)) => Some(editor),
        _ => None,
    };
    let result = table.derived.as_ref().map(|result| result.editor);
    for editor in host.into_iter().chain(result) {
        if let Some(text) = ws.editors.get_mut(editor) {
            text.pick_marks = None;
        }
    }
}

/// Run `open`, an open of a file in pane `pane` that another program asked for,
/// and leave the keys with the query hosted there, or with the editor over a cell
/// of its rows, while one of them has them.
///
/// The reader can be typing there. An open gives the keys to the text of the file,
/// where the letters typed next would run as commands.
pub fn keep_query<T>(stoat: &mut Stoat, pane: PaneId, open: impl FnOnce(&mut Stoat) -> T) -> T {
    let ws = stoat.active_workspace_mut();
    let table = match ws.panes.pane(pane).view {
        View::Editor(editor) => hosted(ws, editor),
        _ => None,
    };
    let held = table
        .map(|id| (id, ws.tables[id].focus))
        .filter(|(_, focus)| {
            matches!(
                focus,
                TableFocus::Query | TableFocus::Menu | TableFocus::Cell
            )
        });
    if let Some((id, _)) = held {
        ws.tables[id].focus = TableFocus::Grid;
    }

    let opened = open(stoat);

    if let Some((id, focus)) = held
        && let Some(table) = stoat.active_workspace_mut().tables.get_mut(id)
    {
        table.focus = focus;
    }
    opened
}

/// Give the keys of pane `pane` to the text of the file it shows, so a jump into
/// the file places the text's cursor.
///
/// The query hosted behind the text leaves them as [`leave_query`] has it, and a
/// chord pinned there goes along to the text. The text shows in place of a result
/// of that query, until the query takes the keys again or changes.
///
/// A table that a `flatten` shows in place of the text lends them with its mode,
/// until [`follow_jumps`] takes both back. The text's cursor starts on the cell
/// of that table's cursor. An editor open over a cell of the table closes with
/// nothing written.
pub fn enter_text(ws: &mut Workspace, pane: PaneId) {
    let View::Editor(editor) = ws.panes.pane(pane).view else {
        return;
    };
    let typed = ws.pane_editor(editor);
    let lent = flattened_over(ws, editor);

    if let Some(id) = lent
        && let Some(text) = ws.editors.get_mut(editor)
    {
        let table = &mut ws.tables[id];
        table.move_text_cursor(text);
        table.follow = Some(newest_offset(text));
        text.mode = mem::replace(&mut table.mode, "normal".to_string());
    }
    if let Some([typed, text]) =
        typed.and_then(|typed| ws.editors.get_disjoint_mut([typed, editor]))
    {
        text.carry_pinned_chord(typed);
    }

    if let Some(table) = lent.map(|id| &mut ws.tables[id])
        && table.focus == TableFocus::Cell
    {
        table.focus = TableFocus::Grid;
        if let Some(edit) = table.cell_edit.take() {
            edit.input.dispose(ws);
        }
    }

    let covering = hosted(ws, editor).map(|id| &mut ws.tables[id]);
    if let Some(table) = covering
        && table.covered == Some(View::Editor(editor))
    {
        table.landed = Some(table.query_version(&ws.buffers));
    }
    leave_query(ws, pane);
}

/// Move the cursor of each table that lent its keys to its text in [`enter_text`]
/// to the cell of the value under the text's cursor, and give the table back the
/// keys and the mode.
///
/// The table's cursor stays where it is when no row holds that value, and when
/// the open that lent the keys moved no cursor. It stays under a cell editor that
/// [`keep_query`] leaves open too. The rows scroll with the cursor, and could take
/// the cell that the reader types into out of view.
///
/// The event loop runs this before each event and after the pumps. Keys that
/// arrive together are handled before any paint, so the key after a jump would
/// otherwise edit the text that the table hides.
///
/// A jump can open the diff view over its text, where the table does not show.
/// The text keeps the keys there, and the table follows once it shows again.
pub fn follow_jumps(ws: &mut Workspace) {
    let Workspace {
        tables, editors, ..
    } = ws;
    for table in tables.values_mut() {
        let (Some(began), Some(View::Editor(text))) = (table.follow, table.covered.as_ref()) else {
            continue;
        };
        let Some(text) = editors
            .get_mut(*text)
            .filter(|text| table.flattened && !text.diff_view)
        else {
            continue;
        };

        table.follow = None;
        table.mode = mem::replace(&mut text.mode, "normal".to_string());
        text.pinned = false;

        let landed = newest_offset(text);
        if landed == began || table.focus == TableFocus::Cell {
            continue;
        }
        table.seek = Some(landed);
        table.land_seek(text.display_map.buffer_snapshot().version());
    }
}

/// The byte of `doc` that a jump to byte `offset` is about, where the jump can
/// have stopped ahead of the values of its line.
///
/// It is the first value on the rest of the line. On a line that only opens or
/// closes a container it is the first byte that is no blank, since
/// [`Doc::cell_at`] counts an indent to the value before it.
fn value_ahead(doc: &Arc<Doc>, offset: usize) -> usize {
    let rest = doc.text().get(offset..).unwrap_or_default();
    let line = rest.lines().next().unwrap_or_default();
    let solid = offset + line.len() - line.trim_start().len();

    (offset..offset + line.len())
        .find(|&at| doc.node_at(at).first_child().is_none())
        .unwrap_or(solid)
}

/// Close the table that pane `pane_id` shows and put back the view it
/// covered.
///
/// A buffer opening in the pane calls this first, so the open replaces the
/// covered view and records it as it records any other. A covered view that
/// is gone leaves a scratch editor in the pane instead.
pub fn close_table_for_open(ws: &mut Workspace, executor: &Executor, pane_id: PaneId) {
    let View::Table(id) = ws.panes.pane(pane_id).view else {
        return;
    };
    let Some(table) = take_table(ws, id) else {
        return;
    };
    let view = table
        .covered
        .filter(|view| view_lifecycle::view_is_live(ws, Some(view)))
        .unwrap_or_else(|| view_lifecycle::scratch_editor_view(ws, executor.clone()));
    ws.panes.pane_mut(pane_id).view = view;
}

/// Park the table that pane `pane_id` shows and put the editor it covers back
/// in the pane, answering whether it did.
///
/// The table keeps its query, its sort, and its layout for its return. It
/// comes back with the grid taking the keys in normal mode and its Column Menu
/// closed, and an open cell editor closes without a write. A write of its
/// query's `into` a table stops, and one into a file goes on. A pane that shows
/// no table, or a table that covers no live editor, stays as it was.
///
/// The editor's cursor moves to the first byte of the cell under the grid
/// cursor, or to the start of its row's record for a cell a query computed.
/// A row no record of the file holds leaves the editor's cursor where it was.
///
/// See also:
/// - [`sync_data_views`], which parks a table whose buffer turns to Text and brings it back when
///   the buffer turns to Data View.
pub fn park_table(ws: &mut Workspace, pane_id: PaneId) -> bool {
    let View::Table(id) = ws.panes.pane(pane_id).view else {
        return false;
    };
    let Some(table) = ws.tables.get_mut(id) else {
        return false;
    };
    let Some(View::Editor(editor_id)) = table.covered else {
        return false;
    };
    let Some(editor) = ws.editors.get_mut(editor_id) else {
        return false;
    };

    table.move_text_cursor(editor);

    table.parked = true;
    table.write = None;
    table.focus = TableFocus::Grid;
    table.menu = None;
    table.mode = "normal".to_string();
    let cell_edit = table.cell_edit.take();
    editor.mode = "normal".to_string();
    ws.panes.pane_mut(pane_id).view = View::Editor(editor_id);

    if let Some(edit) = cell_edit {
        edit.input.dispose(ws);
    }
    true
}

/// The format of the file at `path`, by its extension, or `None` for a file
/// a table does not read.
///
/// The extension compares without case, after one `.gz` is stripped, so
/// `sales.csv.gz` reads as CSV. `jsonl` reads as NDJSON.
pub fn source_format(path: &Path) -> Option<SourceFormat> {
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    let unzipped = Path::new(name.strip_suffix(".gz").unwrap_or(&name));
    match unzipped.extension()?.to_str()? {
        "csv" => Some(SourceFormat::Csv),
        "tsv" => Some(SourceFormat::Tsv),
        "json" => Some(SourceFormat::Json),
        "jsonc" => Some(SourceFormat::Jsonc),
        "json5" => Some(SourceFormat::Json5),
        "ndjson" | "jsonl" => Some(SourceFormat::Ndjson),
        "ron" => Some(SourceFormat::Ron),
        "yaml" | "yml" => Some(SourceFormat::Yaml),
        _ => None,
    }
}

/// Whether the name of the file at `path` up to its first `.` is `name`, the
/// stem by which a bare name reads a file.
fn has_stem(path: &Path, name: &str) -> bool {
    path.file_name()
        .and_then(|file| file.to_str())
        .and_then(|file| file.split('.').next())
        == Some(name)
}

/// The reader options `options` give a source of `format`, with whether a
/// `delimiter` option gave the delimiter, or `None` for a JSON, JSONC, JSON5,
/// NDJSON, RON, or YAML source, which takes none.
///
/// A CSV or a TSV takes `delimiter`, one character, and `header`, a bool. A
/// CSV given no `delimiter` reads by the one its text's lines agree on, which
/// only the text can tell.
fn csv_options(
    format: SourceFormat,
    options: &[SourceOption],
) -> Result<Option<(CsvOptions, bool)>, SourceError> {
    let refused = |name: &str| {
        SourceError::Option(format!(
            "a {} source takes no option `{name}`",
            format.label()
        ))
    };
    let mut csv = match format {
        SourceFormat::Csv => CsvOptions::default(),
        SourceFormat::Tsv => CsvOptions {
            delimiter: b'\t',
            ..CsvOptions::default()
        },
        SourceFormat::Json
        | SourceFormat::Jsonc
        | SourceFormat::Json5
        | SourceFormat::Ndjson
        | SourceFormat::Ron
        | SourceFormat::Yaml => {
            return match options.first() {
                Some(option) => Err(refused(&option.name)),
                None => Ok(None),
            };
        },
    };

    let mut given = false;
    for option in options {
        match (option.name.as_str(), &option.value) {
            ("delimiter", Value::Str(text)) if text.len() == 1 => {
                csv.delimiter = text.as_bytes()[0];
                given = true;
            },
            ("delimiter", _) => {
                return Err(SourceError::Option(
                    "`delimiter` takes one character, such as `delimiter:\";\"`".to_string(),
                ));
            },
            ("header", Value::Bool(header)) => csv.header = *header,
            ("header", _) => {
                return Err(SourceError::Option(
                    "`header` takes `true` or `false`".to_string(),
                ));
            },
            (name, _) => return Err(refused(name)),
        }
    }
    Ok(Some((csv, given)))
}

/// Reads `text` as a document of `format`, named `name`.
///
/// A CSV text reads by the delimiter its lines agree on, as
/// [`csv::detect_delimiter`] finds it. A JSON text reads in the dialect that a
/// modeline on its first line picks, as [`json::modeline`] finds one, or else
/// as plain JSON. A YAML text reads from the tree that `yaml`, the editor's
/// YAML grammar, parses.
///
/// A text of any JSON dialect, of NDJSON, or of RON always reads, as does a
/// YAML text when `yaml` is given, and the document carries its errors as
/// problems. A CSV or a TSV text can fail to read, and so can a YAML text
/// when `yaml` is `None`.
pub fn read_doc(
    name: &str,
    text: Arc<str>,
    format: SourceFormat,
    yaml: Option<&Language>,
) -> Result<Arc<Doc>, DocError> {
    let Some(grammar) = stream_format(format, &text) else {
        return match (format, yaml) {
            (SourceFormat::Ron, _) => Ok(ron::read(name, text)),
            (_, Some(language)) => Ok(data_yaml::read(name, text, language)),
            (_, None) => Err(DocError {
                line: 1,
                column: 1,
                message: "no YAML grammar is loaded".to_string(),
            }),
        };
    };
    match grammar {
        StreamFormat::Csv(options) => csv::parse(name, text, options),
        StreamFormat::Json(dialect) => Ok(json::read(name, text, dialect)),
    }
}

/// Reads `text`, a value or a list of values that a file of `format` can hold, as a
/// document named `name`.
///
/// A line of an NDJSON file is JSON, so its values read as that. A cell of a
/// delimited file reads as no document, and neither does a YAML text while `yaml`,
/// the editor's YAML grammar, is `None`.
fn read_values(
    name: &str,
    text: Arc<str>,
    format: Format,
    yaml: Option<&Language>,
) -> Option<Arc<Doc>> {
    Some(match format {
        Format::Json(Dialect::Ndjson) => json::read(name, text, Dialect::Json),
        Format::Json(dialect) => json::read(name, text, dialect),
        Format::Ron => ron::read(name, text),
        Format::Yaml => data_yaml::read(name, text, yaml?),
        Format::Delimited(_) => return None,
    })
}

/// The grammar that a stream over `text`, a file of `format`, reads by, or
/// `None` for RON and YAML, which read only whole.
///
/// [`read_doc`] reads the text by the same grammar. A streamed node then has the
/// id of the document's node that stands at its place, by which the rows of a
/// streamed run find their nodes in the document.
fn stream_format(format: SourceFormat, text: &str) -> Option<StreamFormat> {
    let csv = |delimiter| {
        StreamFormat::Csv(CsvOptions {
            delimiter,
            ..CsvOptions::default()
        })
    };
    Some(match format {
        SourceFormat::Csv => csv(csv::detect_delimiter(text)),
        SourceFormat::Tsv => csv(b'\t'),
        SourceFormat::Json => StreamFormat::Json(json::modeline(text).unwrap_or(Dialect::Json)),
        SourceFormat::Jsonc => StreamFormat::Json(Dialect::Jsonc),
        SourceFormat::Json5 => StreamFormat::Json(Dialect::Json5),
        SourceFormat::Ndjson => StreamFormat::Json(Dialect::Ndjson),
        SourceFormat::Ron | SourceFormat::Yaml => return None,
    })
}

/// Whether a stream over `rope`, a file of `format` that the structured store
/// parses, gives rows ahead of the text's end, as one over an NDJSON text does
/// line by line and one over a JSON text whose root is an array does element by
/// element.
///
/// A RON or a YAML text has no stream. A JSON text with any other root is one
/// chunk, so a stream over it would read the whole text beside the store. One
/// that opens with a comment or a byte order mark answers `false` too, though
/// its root may be an array.
fn splits(format: SourceFormat, rope: &Rope) -> bool {
    let blank = |c: &char| matches!(c, ' ' | '\t' | '\n' | '\r');
    match format {
        SourceFormat::Ndjson => true,
        SourceFormat::Json | SourceFormat::Jsonc | SourceFormat::Json5 => {
            rope.chars().find(|c| !blank(c)) == Some('[')
        },
        SourceFormat::Csv | SourceFormat::Tsv | SourceFormat::Ron | SourceFormat::Yaml => false,
    }
}

/// Reads `text`, the table's own file `name`, as the document of the buffer's
/// `version` and sends it to `sink`, or answers `None` when the job must stop.
///
/// A text that does not read, or whose reader had to guess, refuses the run. The
/// job stops too once the table wants nothing more of it.
fn read_whole(
    name: &str,
    text: Arc<str>,
    format: SourceFormat,
    yaml: Option<&Language>,
    version: u64,
    sink: &Sink,
) -> Option<Arc<Doc>> {
    let doc = match read_doc(name, text, format, yaml) {
        // Marked before `Loaded` shares it, so the mark copies nothing.
        Ok(doc) => doc.at_revision(version),
        Err(error) => {
            sink.refuse(format!("{name}: {error}"));
            return None;
        },
    };
    if let Some(guess) = guess(&doc) {
        sink.refuse(format!("{name}: {guess}"));
        return None;
    }
    sink.send(TableMsg::Loaded(Arc::clone(&doc))).then_some(doc)
}

/// Whether `plan` reads the whole document of the table's own file while it
/// runs, so the job cannot stream the file.
///
/// The writes of a `set` and their preview stand on the document's nodes. A path
/// from `$` reads the root, and the root of a stream's row holds only the records
/// read with it.
fn needs_whole(plan: &Plan) -> bool {
    let last = plan.steps.last().map(|step| &step.op);
    plan.reads_root || matches!(last, Some(Op::Set { .. }))
}

/// Whether [`needs_whole`] can hold for a plan of the text `query`, judged
/// without planning it.
///
/// It answers `true` for some texts whose plan needs no document, such as one
/// with a `$` inside a string.
fn may_need_whole(query: &str) -> bool {
    let parse = parser::parse(query);
    let last = parse.node.steps.last().map(|step| &step.kind);
    query.contains('$') || matches!(last, Some(StepKind::Set(_)))
}

/// Whether one of the steps of `plan` is a `take 0`.
///
/// The run reads nothing from the steps ahead of such a step, so each of them counts 0
/// whatever it would have left.
fn takes_none(plan: &Plan) -> bool {
    plan.steps
        .iter()
        .any(|step| matches!(step.op, Op::Take { count: 0, .. }))
}

/// The first place where the reader of `doc` had to guess what its text
/// means, as `line L, column C: message`.
///
/// A view refuses a document with such a place, since its values would show
/// the guess as the file's. A document whose errors all carry a safe fix
/// answers `None`, and its values read as the fixes would repair them.
fn guess(doc: &Doc) -> Option<String> {
    let problem = doc.guessed()?;
    let (line, column) = doc.position(problem.span.start);
    Some(format!("line {line}, column {column}: {}", problem.message))
}

/// The width of each column in cells, the wider of its header and its widest
/// cell text among the first 200 rows, kept from 3 to 40. A stray string's
/// text counts its quotes, as its grid cell shows them.
///
/// A column's header is its name, then the marks `chips` put after it, then a
/// space and its tag in `tags` when it has one, so a header that fits its
/// column shows its marks and its Type Tag.
///
/// Where `previews` holds, a record or a list measures its [`shape::preview`],
/// as a grid that [`TableState::previews`] shows it.
///
/// A name, a tag, and a cell text count a wide char as two cells.
pub fn column_widths(
    columns: &[Column],
    rows: &[Row],
    chips: &[Chip],
    tags: &[Option<&str>],
    previews: bool,
) -> Vec<u16> {
    columns
        .iter()
        .zip(tags)
        .map(|(column, tag)| {
            let widest = rows
                .iter()
                .take(WIDTH_SAMPLE)
                .filter_map(|row| shape::cell(row, column))
                .map(|value| cell_width(&value, column, previews))
                .max()
                .unwrap_or(0);
            let header = cell_text::text_width(&column.name)
                + header_marks(chips, &column.name).cells()
                + tag.map_or(0, |tag| 1 + cell_text::text_width(tag));
            u16::try_from(header.max(widest))
                .unwrap_or(u16::MAX)
                .clamp(MIN_WIDTH, MAX_WIDTH)
        })
        .collect()
}

/// The cells that the grid cell of `value` in `column` takes, for
/// [`column_widths`].
///
/// A record or a list shows its preview where `previews` holds. A preview
/// wider than the widest column is cut to it, so measuring one costs no more
/// than a column can show.
fn cell_width(value: &Value, column: &Column, previews: bool) -> usize {
    if previews && matches!(value.kind(), Kind::List | Kind::Record) {
        return shape::preview(value, usize::from(MAX_WIDTH), cell_text::text_width)
            .iter()
            .map(|run| cell_text::text_width(&run.text))
            .sum();
    }
    let quote = shape::stray_string(value, column);
    cell_text::text_width(&shape::cell_text(value, quote))
}

/// Whether each column is a key column, one whose dominant kind is
/// [`Kind::Int`] and whose cells hold no value twice among the first
/// [`WIDTH_SAMPLE`] rows, for [`TableResult::keys`].
///
/// A missing cell holds no value, so it repeats nothing, while two nulls
/// repeat.
fn key_columns(columns: &[Column], rows: &[Row]) -> Vec<bool> {
    columns
        .iter()
        .map(|column| {
            let mut seen = HashSet::new();
            rows.len() >= 2
                && column.kinds.dominant() == Some(Kind::Int)
                && rows
                    .iter()
                    .take(WIDTH_SAMPLE)
                    .filter_map(|row| shape::cell(row, column))
                    .all(|value| seen.insert(value))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        DetailSpan, EngineType, FrameKind, HEADER_PX, HeadHit, HeadRows, HeaderMarks, Job,
        JobInput, PendingRun, QUERY_DIAGNOSTICS_PATH, QueryFacts, STRIP_PX, Sink, SourceFormat,
        Sources, StripHit, TREE_RECORD_LIMIT, TableBox, TableCatalog, TableFocus, TableHit,
        TableLayout, TableMsg, TablePoint, TableSource, TableState, TableStatus, capabilities,
        catalog::{self, Catalog, JoinCount},
        column_widths, count_text, frame_label, head_height, header_marks, may_need_whole,
        message::{HeadMessage, MessageLine},
        publish, query_label, read_doc, read_values, regions,
        relation::RelationRef,
        report::{Missing, RunReport},
        scan::{HeldScan, Scan, ScanLimits},
        sink_hint, span_in, spelled, splits, status, type_tag, value_seed,
        values::ValueCounts,
    };
    use crate::{
        alloc_trim,
        buffer::{BufferId, TextBuffer},
        buffer_registry::BufferRegistry,
        data_yaml,
        editor_state::EditorId,
        host::{
            Cancel, Database, DuckError, DuckHost, FakeFs, FakeFsOp, MemoryDuckHost, RelationInfo,
            duckdb::{ColumnInfo, RelationKind, types::DuckType},
        },
        kit_syntax,
        structured::SharedDoc,
        test_fixture::{
            render_job_list::{M1, M2},
            table::{ORDERS_JSON, events_ndjson},
        },
        theme::scope,
    };
    use futures::FutureExt;
    use lsp_types::DiagnosticSeverity;
    use ratatui::layout::Rect;
    use std::{
        cell::{Cell, OnceCell, RefCell},
        collections::BTreeSet,
        iter,
        path::{Path, PathBuf},
        sync::{
            Arc, RwLock,
            atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        },
        time::{Duration, Instant, UNIX_EPOCH},
    };
    use stoat_kit::{
        chip::{self, Layout},
        diag::{Code, Diagnostic, Fix},
        doc::{
            Doc, Format, NodeRef,
            json::{self, Dialect},
        },
        edit::TextEdit,
        export::{FileFormat, FileOutput},
        mutate::WriteSet,
        plan::{IntoMode, TableName},
        run::{Event, Note, NoteKind as RunNoteKind, PendingInto, Progress, Pushed, Summary},
        shape::{self, TreeRoot},
        source::{Catalog as _, DocRelation, Relation, Row, SourceError, SourceName, SourceOption},
        span::Span,
        syntax::parser,
        value::{Record, Value},
    };
    use stoat_language::{Language, LanguageRegistry};
    use stoat_scheduler::{Task, TestScheduler};
    use stoat_text::Rope;
    use tokio::sync::{
        Notify,
        mpsc::{self, UnboundedSender},
    };

    mod examples;

    const SALES: &str = "order_id,qty\n10241,6\n10242,9\n";

    /// A filter that keeps two of each 1,024 records of [`events_ndjson`].
    const ERRORS: &str = "filter level == \"error\"";

    /// Why a name that reaches the database a locked [`counting`] host holds
    /// cannot read.
    const LOCKED: &str = "a.duckdb: cannot open /w/a.duckdb: locked";

    /// The settings file of the StructTextErrors board, which breaks JSON
    /// nine times and holds one comment.
    const BOARD_JSON: &str = r#"{
  "name": "stoat",
  "version": "0.4.0",
  "features": ["diff", "tables", "ron",],
  "editor": {
    "tab_width": 4
    "line_numbers": "relative",
    'theme': "ermine_night",
    wrap: true,
  },
  // local overrides
  "limits": { "max_files": 2_000, "timeout": .5 },
  "motd": "welcome to
  "owner": "lee"
"#;

    fn csv(text: &str) -> Arc<Doc> {
        read_doc("sales.csv", Arc::from(text), SourceFormat::Csv, None).expect("the CSV reads")
    }

    fn job(text: &str, format: SourceFormat, query: &str) -> Job {
        Job {
            input: JobInput::File {
                rope: Rope::from(text),
                name: "sales.csv".to_string(),
                format,
                doc: None,
                streams: false,
                stored: false,
            },
            query: query.to_string(),
            sources: sources(),
            version: 0,
            matches: false,
            clock: None,
            limits: ScanLimits::default(),
        }
    }

    /// [`job`] that reads its text as a stream.
    fn streamed_job(text: &str, format: SourceFormat, query: &str) -> Job {
        let mut job = job(text, format, query);
        if let JobInput::File { streams, .. } = &mut job.input {
            *streams = true;
        }
        job
    }

    /// [`streamed_job`] over a text that the structured store is parsing.
    fn stored_job(text: &str, format: SourceFormat, query: &str) -> Job {
        let mut job = streamed_job(text, format, query);
        if let JobInput::File { stored, .. } = &mut job.input {
            *stored = true;
        }
        job
    }

    /// `job` that takes a text of more than 1,000 bytes for a large one, and that stops to
    /// read it as `held` says.
    fn sizable(job: Job, held: Option<HeldScan>) -> Job {
        let limits = ScanLimits {
            stream_bytes: 1_000,
            held,
            ..ScanLimits::default()
        };
        Job { limits, ..job }
    }

    /// `job` in a workspace whose root holds the file `big.csv`.
    fn beside_big_csv(job: Job) -> Job {
        let fs = FakeFs::new();
        fs.insert_file("/w/big.csv", "");
        let sources = Sources {
            root: PathBuf::from("/w"),
            fs: Arc::new(fs),
            ..sources()
        };
        Job { sources, ..job }
    }

    /// Sources at no root, with no open buffer and no database, over an empty
    /// file system.
    fn sources() -> Sources {
        Sources {
            root: PathBuf::new(),
            own: None,
            buffers: Vec::new(),
            files: None,
            walked: OnceCell::new(),
            fs: Arc::new(FakeFs::new()),
            duck: Arc::new(MemoryDuckHost::new()),
            databases: Vec::new(),
            cancel: Cancel::new(),
            yaml: None,
        }
    }

    /// Each message `job` sends to a sink whose table wants them unless
    /// `cancelled`, in brief.
    fn sent(job: Job, cancelled: bool) -> Vec<String> {
        received(job, cancelled)
            .into_iter()
            .map(|message| match message {
                TableMsg::Loaded(doc) => format!("loaded {}", doc.record_count()),
                TableMsg::Streamed(_) => "streamed".to_string(),
                TableMsg::Relation(info) => format!("relation {}.{}", info.schema, info.name),
                TableMsg::Planned {
                    resolved,
                    keeps_provenance,
                    ..
                } => iter::once(match keeps_provenance {
                    true => "planned raw".to_string(),
                    false => "planned query".to_string(),
                })
                .chain(
                    resolved
                        .iter()
                        .map(|(name, target)| format!(" {name} -> {target}")),
                )
                .collect(),
                TableMsg::Refused(diagnostics) => {
                    let codes: Vec<&str> = diagnostics.iter().map(|d| d.code.as_str()).collect();
                    format!("refused {}", codes.join(" "))
                },
                TableMsg::Header(columns) => {
                    let names: Vec<&str> =
                        columns.iter().map(|column| column.name.as_str()).collect();
                    format!("header {}", names.join(" "))
                },
                TableMsg::Gaps(gaps) => {
                    let reasons: Vec<&str> =
                        gaps.iter().map(|(_, reason)| reason.as_str()).collect();
                    format!("gaps {}", reasons.join("; "))
                },
                TableMsg::Moves(moves) => {
                    let notes: Vec<&str> = moves.iter().map(|(_, note)| note.as_str()).collect();
                    format!("moves {}", notes.join("; "))
                },
                TableMsg::Parts(parts) => {
                    let mut texts: Vec<&str> = parts.keys().map(|text| &**text).collect();
                    texts.sort_unstable();
                    format!("parts {}", texts.join("; "))
                },
                TableMsg::Skips(skips) => format!("skips {}", skips.len()),
                TableMsg::Steps(steps) => format!("steps {}", steps.len()),
                TableMsg::Values(values) => format!("values {} {}", values.path, values.distinct),
                TableMsg::Unwritable(summary, refusal) => {
                    format!("unwritable {} {}", summary.rows, refusal.code.as_str())
                },
                TableMsg::Scanning(scan) => {
                    let Progress {
                        records, matched, ..
                    } = scan.progress;
                    format!("scan {records} of {}% with {matched}", scan.percent())
                },
                TableMsg::Event(Event::Pushed(pushed)) => format!("pushed {}", pushed.steps),
                TableMsg::Event(Event::Rows(rows)) => format!("rows {}", rows.len()),
                TableMsg::Event(Event::Progress(progress)) => {
                    format!("progress {}", progress.records)
                },
                TableMsg::Event(Event::Warning(warning)) => {
                    format!("warning {}", warning.code.as_str())
                },
                TableMsg::Event(Event::Done(summary)) => format!("done {}", summary.rows),
                TableMsg::Event(Event::Error(error)) => format!("error {}", error.code.as_str()),
            })
            .collect()
    }

    /// Each message `job` sends to a sink whose table wants them unless
    /// `cancelled`.
    fn received(job: Job, cancelled: bool) -> Vec<TableMsg> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        job.run(&Sink {
            tx,
            cancel: Arc::new(AtomicBool::new(cancelled)),
            redraw: Arc::new(Notify::new()),
        });

        let mut messages = Vec::new();
        while let Ok(message) = rx.try_recv() {
            messages.push(message);
        }
        messages
    }

    /// The report of `query` once it ran over [`ORDERS_JSON`], beside a file
    /// `more.json` of the same text.
    fn reported(query: &str) -> RunReport {
        let [path, more] = ["/w/orders.json", "/w/more.json"].map(PathBuf::from);
        let job = Job {
            sources: Sources {
                root: PathBuf::from("/w"),
                own: Some(path.clone()),
                buffers: [path, more]
                    .map(|path| (path, Rope::from(ORDERS_JSON)))
                    .to_vec(),
                ..sources()
            },
            ..job(ORDERS_JSON, SourceFormat::Json, query)
        };
        let (mut table, tx) = fed_over(unloaded("orders.json", SourceFormat::Json));
        feed(&mut table, &tx, received(job, false));
        table.run_report().expect("a run that ended").clone()
    }

    /// The counts of [`RunReport::steps`] in the report of `query`, as [`reported`] runs it.
    fn step_counts(query: &str) -> Vec<Option<u64>> {
        let steps = reported(query).steps.into_iter();
        steps.map(|(_, count)| count).collect()
    }

    fn csv_rows(text: &str) -> Vec<Row> {
        Arc::new(DocRelation(csv(text))).scan().collect()
    }

    /// The records of the JSON array `text`, a row each.
    fn json_rows(text: &str) -> Vec<Row> {
        let doc = read_doc("orders.json", Arc::from(text), SourceFormat::Json, None)
            .expect("the JSON reads");
        Arc::new(DocRelation(doc)).scan().collect()
    }

    /// A table over buffer 1 named `name`, in no pane, with no run and no query
    /// text.
    fn unloaded(name: &str, format: SourceFormat) -> TableState {
        let query_editor = EditorId::default();
        TableState::new(
            TableSource::File {
                buffer: BufferId::new(1),
                format,
            },
            name.to_string(),
            None,
            query_editor,
            BufferId::new(2),
        )
    }

    /// A table named `main.sales` over `relation` of `/w/stoat.duckdb`, in no
    /// pane, with no run and no query text.
    fn unloaded_relation(relation: Option<RelationRef>) -> TableState {
        let source = TableSource::Database {
            path: PathBuf::from("/w/stoat.duckdb"),
            relation,
        };
        TableState::new(
            source,
            "main.sales".to_string(),
            None,
            EditorId::default(),
            BufferId::new(2),
        )
    }

    /// A table over the rows of a run before, whose pending run takes in what
    /// the returned sender sends.
    fn fed() -> (TableState, UnboundedSender<TableMsg>) {
        fed_over(unloaded("sales.csv", SourceFormat::Csv))
    }

    /// [`fed`] over `table` in place of a CSV's.
    fn fed_over(mut table: TableState) -> (TableState, UnboundedSender<TableMsg>) {
        let (tx, rx) = mpsc::unbounded_channel();
        table.result.rows = csv_rows(SALES);
        table.result.running = true;
        table.ran = Some((7, 0));
        table.pending = Some(PendingRun {
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            reads: Cancel::new(),
            cleared: false,
            emptied: false,
            _task: Task::ready(()),
        });
        (table, tx)
    }

    /// An apply waits on the run over its file and its query, and stops
    /// waiting once the buffer of either is gone.
    #[test]
    fn a_held_apply_ends_once_a_buffer_is_gone() {
        let waits = |gone: Option<usize>| {
            let mut buffers = BufferRegistry::new();
            let ids = [(); 2].map(|()| buffers.new_scratch().0);
            let source = TableSource::File {
                buffer: ids[0],
                format: SourceFormat::Json,
            };
            let name = "orders.json".to_string();
            let mut table = TableState::new(source, name, None, EditorId::default(), ids[1]);
            table.focus = TableFocus::Query;
            table.held_apply = Some((
                0,
                WriteSet {
                    source: Arc::from("orders.json"),
                    revision: 0,
                    records: Vec::new(),
                    writes: Vec::new(),
                },
            ));

            if let Some(gone) = gone {
                buffers.remove(ids[gone]);
            }
            table.land_held_apply(&buffers);
            table.held_apply.is_some()
        };

        assert_eq!([None, Some(0), Some(1)].map(waits), [true, false, false]);
    }

    /// Sends `messages` through `tx` to `table`, which takes them in.
    fn feed(
        table: &mut TableState,
        tx: &UnboundedSender<TableMsg>,
        messages: impl IntoIterator<Item = TableMsg>,
    ) {
        for message in messages {
            tx.send(message).expect("the table listens");
        }
        table.drain(None);
    }

    /// Whether the origin of each row of `table`, then each record that a note of
    /// its run holds, and then the record and the value of each [`Skip`], is a node
    /// of the table's document.
    fn mapped(table: &TableState) -> Vec<bool> {
        let result = &table.result;
        let rows = result.rows.iter().map(|row| row.origin.as_ref());
        let notes = result.summary.iter().flat_map(|summary| &summary.notes);
        let skips = result.skips.iter();
        let doc = table.doc.as_ref().map(|(_, doc)| doc);

        rows.chain(notes.flat_map(|note| note.origins.iter().map(Some)))
            .chain(skips.flat_map(|skip| [Some(&skip.record), skip.at.as_ref()]))
            .map(|node| {
                node.zip(doc)
                    .is_some_and(|(node, doc)| Arc::ptr_eq(node.doc(), doc))
            })
            .collect()
    }

    fn done() -> TableMsg {
        done_with(None)
    }

    /// The end of a run whose query's `into` asks for the write `into`.
    fn done_with(into: Option<PendingInto>) -> TableMsg {
        ended(into, None)
    }

    /// The end of a run whose query's `into` writes the file `output`.
    fn done_writing(output: FileOutput) -> TableMsg {
        ended(None, Some(Box::new(output)))
    }

    fn ended(into: Option<PendingInto>, output: Option<Box<FileOutput>>) -> TableMsg {
        TableMsg::Event(Event::Done(Summary {
            rows: 0,
            scanned: 0,
            total: None,
            step_counts: Vec::new(),
            parents: None,
            notes: Vec::new(),
            into,
            output,
            write: None,
        }))
    }

    /// The write of an `into` the table `name` in `mode`, under `schema` or as
    /// a bare name.
    fn pending(schema: Option<&str>, name: &str, mode: IntoMode) -> PendingInto {
        PendingInto {
            table: TableName {
                schema: schema.map(Arc::from),
                name: Arc::from(name),
            },
            mode,
            step: Span::new(0, 0),
            select: None,
        }
    }

    /// The output of an `into` the file `out.csv` in `mode`, with no record.
    fn file_output(mode: IntoMode) -> FileOutput {
        FileOutput {
            path: Arc::from("out.csv"),
            format: FileFormat::Csv,
            mode,
            mode_at: None,
            step: Span::new(0, 0),
            columns: Vec::new(),
            records: Vec::new(),
        }
    }

    #[test]
    fn a_run_replaces_the_rows_before_it_batch_by_batch() {
        let (mut table, tx) = fed();
        let rows = csv_rows(SALES);
        for batch in [&rows[..1], &rows[1..]] {
            tx.send(TableMsg::Event(Event::Rows(batch.to_vec())))
                .expect("the table listens");
        }
        let took = table.drain(None);
        let mid = (table.result.rows.len(), table.result.running);
        tx.send(done()).expect("the table listens");
        drop(tx);
        table.drain(None);

        assert_eq!(
            (
                took,
                mid,
                table.result.rows.len(),
                table.result.running,
                table.pending.is_some()
            ),
            (true, (2, true), 2, false, false),
        );
    }

    /// The rows of a later drain extend the columns of the rows before them, and
    /// a hidden column that only the earlier rows hold stays hidden.
    #[test]
    fn rows_of_two_drains_have_the_columns_of_them_all() {
        let (mut table, tx) = fed();
        table.hidden = vec!["a".to_string()];
        let rows = json_rows(r#"[{"a": 1, "b": 2}, {"b": 3}]"#);
        for batch in [&rows[..1], &rows[1..]] {
            tx.send(TableMsg::Event(Event::Rows(batch.to_vec())))
                .expect("the table listens");
            table.drain(None);
        }

        assert_eq!(
            (table.result.columns, table.hidden),
            (shape::columns(&rows)[1..].to_vec(), vec!["a".to_string()]),
        );
    }

    /// A hidden name leaves the table only at the end of a run that kept rows,
    /// none of which holds the column.
    #[test]
    fn a_hidden_column_that_a_later_row_holds_stays_hidden() {
        let ran = |messages: Vec<TableMsg>| {
            let (mut table, tx) = fed();
            table.hidden = vec!["a".to_string()];
            for message in messages.into_iter().chain([done()]) {
                feed(&mut table, &tx, [message]);
            }

            let shown: Vec<String> = table
                .result
                .columns
                .into_iter()
                .map(|column| column.name)
                .collect();
            (shown.join(" "), table.hidden.join(" "))
        };
        let row_by_row = |text| {
            json_rows(text)
                .into_iter()
                .map(|row| TableMsg::Event(Event::Rows(vec![row])))
                .collect()
        };
        let header = shape::columns(&json_rows(r#"[{"a": 1, "b": 2}]"#));

        assert_eq!(
            [
                ran(row_by_row(r#"[{"b": 2}, {"a": 1, "b": 3}]"#)),
                ran(row_by_row(r#"[{"b": 2}, {"b": 3}]"#)),
                ran(vec![TableMsg::Header(header)]),
                ran(vec![]),
            ],
            [("b", "a"), ("b", ""), ("b", "a"), ("", "a")]
                .map(|(shown, hidden)| (shown.to_string(), hidden.to_string())),
        );
    }

    /// A warning that says `message` of the first step of a query.
    fn warning(message: &str) -> Diagnostic {
        Diagnostic::new(Code::DescentScan, Span::new(0, 9), message)
    }

    #[test]
    fn a_run_warning_stands_beside_its_result() {
        let (mut table, tx) = fed();
        for message in [
            TableMsg::Event(Event::Warning(warning("every level is read"))),
            TableMsg::Event(Event::Rows(csv_rows(SALES))),
            done(),
        ] {
            tx.send(message).expect("the table listens");
        }
        table.drain(None);
        let result = table.result;

        assert_eq!(
            (
                result
                    .warnings
                    .iter()
                    .map(|warning| warning.code)
                    .collect::<Vec<_>>(),
                result.rows.len(),
                result.summary.is_some(),
                result.diagnostics,
            ),
            (vec![Code::DescentScan], 2, true, vec![]),
        );
    }

    /// A warning drops what the run before found wrong with its query and
    /// nothing else, so the grid keeps its rows until the run has rows of its own
    /// or ends, and keeps them when the run fails.
    #[test]
    fn a_warning_leaves_the_rows_of_the_run_before() {
        let failure = Diagnostic::new(Code::NumberMix, Span::new(0, 9), "a decimal met a float");
        let after = |rest: Vec<TableMsg>| {
            let (mut table, tx) = fed();
            table.result.columns = shape::columns(&table.result.rows);
            table.result.diagnostics = vec![failure.clone()];
            table.result.warnings = vec![warning("of the run before")];
            let warned = TableMsg::Event(Event::Warning(warning("of this run")));
            for message in iter::once(warned).chain(rest) {
                tx.send(message).expect("the table listens");
            }
            table.drain(None);
            let result = table.result;
            (
                result.rows.len(),
                result.columns.len(),
                result.warnings,
                result.diagnostics,
            )
        };
        let warnings = vec![warning("of this run")];

        assert_eq!(
            [
                after(vec![]),
                after(vec![TableMsg::Event(Event::Error(failure.clone()))]),
                after(vec![done()]),
            ],
            [
                (2, 2, warnings.clone(), vec![]),
                (2, 2, warnings.clone(), vec![failure.clone()]),
                (0, 0, warnings, vec![]),
            ],
        );
    }

    /// A warning marks the text its run read, which a query typed since is not.
    #[test]
    fn a_warning_marks_the_query_of_its_run() {
        let marked = |typed: &str| {
            let (mut table, tx) = fed();
            let query = TextBuffer::with_text(BufferId::new(2), "at **.qty");
            table.ran = Some((7, query.version()));
            publish(&mut table, &query.snapshot, &[warning("of the run before")]);
            let query = Arc::new(RwLock::new(query));
            if !typed.is_empty() {
                query.write().expect("poisoned").edit(9..9, typed);
            }
            for message in ["first", "second"] {
                tx.send(TableMsg::Event(Event::Warning(warning(message))))
                    .expect("the table listens");
            }
            table.drain(Some(&query));
            table
                .diagnostics
                .get(Path::new(QUERY_DIAGNOSTICS_PATH))
                .iter()
                .map(|diagnostic| diagnostic.message.clone())
                .collect::<Vec<_>>()
        };

        assert_eq!(
            [marked(""), marked(" | take 1")],
            [vec!["first".to_string(), "second".to_string()], vec![]],
        );
    }

    /// The end of a run counts the rows the table holds, so the rows that wait
    /// ahead of it go in before it.
    #[test]
    fn an_end_counts_the_rows_that_wait_ahead_of_it() {
        let (mut table, tx) = fed();
        for message in received(job(SALES, SourceFormat::Csv, ""), false) {
            tx.send(message).expect("the table listens");
        }
        table.drain(None);

        assert_eq!(table.query_facts().map(|facts| facts.shown), Some(2));
    }

    #[test]
    fn an_end_with_no_rows_empties_the_table() {
        let (mut table, tx) = fed();
        tx.send(done()).expect("the table listens");
        table.drain(None);

        assert_eq!(
            (
                table.result.rows.len(),
                table.result.summary.map(|summary| summary.rows)
            ),
            (0, Some(0)),
        );
    }

    /// A run that ends whole holds the write its query's `into` asks for. A
    /// run that reads, a run that failed, and a change that waits to run each
    /// hide it, and a change that ran does not.
    #[test]
    fn a_finished_run_that_ends_in_into_has_a_pending_write() {
        let into = pending(None, "rev", IntoMode::Create);
        let (mut table, tx) = fed();
        tx.send(done_with(Some(into.clone())))
            .expect("the table listens");
        table.drain(None);
        let finished = table.pending_into().cloned();

        table.result.running = true;
        let reading = table.pending_into().cloned();
        table.result.running = false;

        let refusal = Diagnostic::new(Code::Source, Span::new(0, 0), "no source");
        table.result.diagnostics.push(refusal);
        let failed = table.pending_into().cloned();
        table.result.diagnostics.clear();

        table.wanted = Some((8, 0));
        let waiting = table.pending_into().cloned();
        table.wanted = table.ran;
        let ran = table.pending_into().cloned();

        assert_eq!(
            [finished, reading, failed, waiting, ran],
            [Some(into.clone()), None, None, None, Some(into)],
        );
    }

    /// A refusal's edit is offered for the query text its run read. Text typed
    /// since takes none, and neither does the run of that text while it reads,
    /// though the table keeps the refusal of the run before.
    #[test]
    fn a_fix_is_offered_for_the_text_its_run_read() {
        let edit = TextEdit {
            range: 14..15,
            text: "==".to_string(),
        };
        let refusal = Diagnostic::new(Code::Syntax, Span::new(14, 15), "compare with ==")
            .with_fix("use ==", Some(edit.clone()));
        let (mut table, tx) = fed();
        tx.send(TableMsg::Refused(vec![refusal]))
            .expect("the table listens");
        table.drain(None);
        let refused = table.query_fix(0);
        let typed_since = table.query_fix(1);

        table.ran = Some((7, 1));
        table.result.running = true;
        let reading = table.query_fix(1);

        assert_eq!([refused, typed_since, reading], [Some(edit), None, None]);
    }

    /// The comparison that reads the records a run skipped is an edit of the text it
    /// read. A streamed run counts those records once it adopts its whole document, so
    /// until then it offers none, though the run before offers one of its own text. An
    /// error of the file ends the offer.
    #[test]
    fn a_cast_is_offered_for_the_text_its_run_counted() {
        let text = "{\"n\": \"2\"}\n{\"n\": 3}\n";
        let cast = |range| {
            Some(TextEdit {
                range,
                text: "(as float n)".to_string(),
            })
        };
        let (mut table, tx) = fed_over(unloaded("t.ndjson", SourceFormat::Ndjson));
        let whole = job(text, SourceFormat::Ndjson, "filter n > 1");
        feed(&mut table, &tx, received(whole, false));
        let mut offered = vec![table.query_fix(0)];

        let (mut table, tx) = fed_over(table);
        table.ran = Some((7, 1));
        let streamed = streamed_job(text, SourceFormat::Ndjson, "take 9\nfilter n > 1");
        let mut ended = received(streamed, false);
        let adopted = ended.split_off(ended.len() - 1);
        for messages in [ended, adopted] {
            feed(&mut table, &tx, messages);
            offered.push(table.query_fix(1));
        }

        let broken = Diagnostic::new(Code::Source, Span::new(0, 0), "cut short");
        table.refuse(None, broken);
        offered.push(table.query_fix(1));
        assert_eq!(offered, [cast(7..8), None, cast(14..15), None]);
    }

    /// The matched count is one of records, whatever the rows of the result are, also
    /// where a nested source makes items of them. The groups of a nested source count as
    /// records, unless it makes them of items, which leaves no count. A `group` over a
    /// nested source has none either.
    ///
    /// Where several steps make rows of their own, the count is that of the records which
    /// reached the first. A `join` with `one:true` is no such step. Where the first makes
    /// items of the records and a later one reads them, there is no count.
    #[test]
    fn a_report_counts_the_records_behind_its_rows() {
        let cases = [
            ("filter total > 50", Some(2)),
            ("filter total > 50 | at items", Some(2)),
            ("filter total > 50 | group {status} (take 1)", Some(2)),
            (
                "filter total > 50 | group {status} (take 1) | distinct {total}",
                Some(2),
            ),
            (
                "filter total > 50 | group {status} (take 1) | at items",
                Some(2),
            ),
            (
                "filter total > 50 | distinct {status} | aggregate {n = count this}",
                Some(2),
            ),
            ("aggregate {n = count this} | distinct {n}", Some(3)),
            (
                "join m = \"more.json\" (status == m.status) | aggregate {n = count this}",
                Some(3),
            ),
            (
                "join one:true m = \"more.json\" (total == m.order_id) | distinct",
                Some(0),
            ),
            ("filter total > 50 | at items | group {sku} (take 1)", None),
            (
                "filter total > 50 | flatten items | aggregate {n = count this}",
                None,
            ),
            (r#"from (from "orders.json" | at items)"#, Some(3)),
            (
                r#"from (from "orders.json" | group {status} (take 1))"#,
                Some(2),
            ),
            (
                r#"from (from "orders.json" | at items | group {sku} (take 1))"#,
                None,
            ),
            (
                r#"from (from "orders.json") | group {status} (take 1)"#,
                None,
            ),
        ];

        let counted = cases.map(|(query, _)| (query, reported(query).matched));
        assert_eq!(counted, cases);
    }

    /// The comparison is that of the first reason that an edit repairs, which a null has
    /// none of. A null test that finds a record without the path skips none.
    #[test]
    fn a_report_offers_the_first_comparison_of_its_skips() {
        let read = |query| {
            let RunReport { skipped, cast, .. } = reported(query);
            (skipped, cast.and_then(|fix| fix.edit).map(|edit| edit.text))
        };
        let skips = |reasons: [&str; 3]| -> Vec<(u64, String)> {
            reasons
                .map(|reason| (1, format!("skipped: {reason}")))
                .to_vec()
        };

        assert_eq!(
            [
                "filter total > 50 | filter coupon > 1",
                "sort {-order_id} | filter coupon > 1",
                "filter coupon == null",
            ]
            .map(read),
            [
                (
                    skips(["total is a string", "coupon is a string", "coupon is null"]),
                    Some("(as float total)".to_string()),
                ),
                (
                    skips(["coupon is null", "coupon is missing", "coupon is a string"]),
                    Some("(as float coupon)".to_string()),
                ),
                (Vec::new(), None),
            ],
        );
    }

    /// A null test counts the records that hold nothing at its path beside the null ones of
    /// the result. The first of two such tests answers, with a repair in parentheses beside
    /// another clause. A record that holds a value there is none of them, and neither is one
    /// that another clause left out first.
    #[test]
    fn a_report_counts_the_records_that_a_null_test_left_out() {
        let read = |query| {
            let missing = reported(query).missing?;
            let edit = missing.fix.edit?;
            let counts = [missing.nulls, Some(missing.count)];
            Some((counts, missing.path, edit.range, edit.text))
        };
        let left_out = |counts: [u64; 2], path: &str, range, text: &str| {
            Some((counts.map(Some), path.to_string(), range, text.to_string()))
        };

        assert_eq!(
            [
                "filter coupon == null",
                "take 9 | filter null == customer.phone && total > 0 | filter coupon == null",
                "filter status == null | filter coupon == null",
                "filter status == \"paid\" && coupon == null",
                "filter coupon != null",
                "filter coupon == null || missing coupon",
            ]
            .map(read),
            [
                left_out([1, 1], "coupon", 7..21, "coupon == null || missing coupon"),
                left_out(
                    [0, 3],
                    "customer.phone",
                    16..38,
                    "(customer.phone == null || missing customer.phone)",
                ),
                None,
                None,
                None,
                None,
            ],
        );
    }

    /// The records behind a result are null ones where the test read the records, those of a
    /// nested source too, whatever later steps make of them. A test inside or after a step
    /// that makes other rows of them leaves no count, and neither does a later step that
    /// reads their items.
    #[test]
    fn only_a_test_of_the_records_counts_the_null_ones() {
        let cases = [
            ("filter coupon == null | at items", Some(1)),
            (
                "filter coupon == null | at items | group {sku} (take 1)",
                None,
            ),
            ("filter coupon == null | group {status} (take 1)", Some(1)),
            (
                r#"from (from "orders.json" | filter coupon == null) | take 9"#,
                Some(1),
            ),
            ("at items | filter note == null", None),
            ("flatten items | filter note == null", None),
            ("distinct {status} | filter coupon == null", None),
            ("group {status} (filter coupon == null | take 1)", None),
            ("group {status} (take 1) | filter coupon == null", None),
            ("aggregate {n = count this} | filter note == null", None),
            (
                "join m = \"more.json\" (order_id == m.order_id) | filter note == null",
                None,
            ),
            (
                "join one:true m = \"more.json\" (order_id == m.order_id) | filter note == null",
                Some(0),
            ),
        ];

        let counted = cases.map(|(query, _)| {
            let missing = reported(query).missing.expect("records without the path");
            (query, missing.nulls)
        });
        assert_eq!(counted, cases);
    }

    /// A text can show the skipped records of a run over the file itself whose rows are
    /// whole records of it. A `join` makes records of its own, and a run that keeps no
    /// record of another file skipped those of that file.
    #[test]
    fn a_report_places_the_skips_among_whole_records_of_the_file() {
        let cases = [
            ("filter total > 50", true),
            ("from \"orders.json\" | filter total > 50", true),
            ("sort {-total} | filter total > 1000", true),
            ("filter status == \"paid\"", false),
            (
                "filter total > 50 | join one:true m = \"more.json\" (order_id == m.order_id)",
                false,
            ),
            ("from \"more.json\" | filter total > 1000", false),
        ];

        let places = cases.map(|(query, _)| (query, reported(query).in_place));
        assert_eq!(places, cases);
    }

    /// The report of a run that counts `matched` and `skipped`, and whose repair
    /// writes `cast`.
    fn report_of(matched: Option<u64>, skipped: &[(u64, &str)], cast: Option<&str>) -> RunReport {
        RunReport {
            matched,
            skipped: skipped
                .iter()
                .map(|&(count, text)| (count, text.to_string()))
                .collect(),
            in_place: false,
            cast: cast.map(|text| fix_of("compare as number", text)),
            missing: None,
            steps: Vec::new(),
            values: None,
        }
    }

    /// The repair called `label` that writes `text`.
    fn fix_of(label: &str, text: &str) -> Fix {
        Fix {
            label: label.to_string(),
            edit: Some(TextEdit {
                range: 0..0,
                text: text.to_string(),
            }),
        }
    }

    /// A table with no refusal whose last run, of the query's version 0, says `report`.
    fn reporting(report: RunReport) -> TableState {
        let mut table = unloaded("t.json", SourceFormat::Json);
        table.ran = Some((7, 0));
        table.report = Some((0, report));
        table
    }

    /// The words of `line`, without its count and its chip.
    fn words_of(line: MessageLine) -> String {
        line.runs.into_iter().map(|(text, _)| text).collect()
    }

    /// The words of each line at the foot of `table`.
    fn foot_of(table: &TableState) -> Vec<String> {
        table.foot_lines().into_iter().map(words_of).collect()
    }

    /// The records that a null test of `path` left out, `count` of them beside `nulls` null
    /// ones, and the repair that writes `text` to keep them.
    fn missing_of(nulls: Option<u64>, count: u64, path: &str, text: &str) -> Option<Missing> {
        Some(Missing {
            nulls,
            count,
            path: path.to_string(),
            fix: fix_of("add it", text),
        })
    }

    /// A null test that left records out reads their count in the head's block, after that of
    /// the null ones, and under it the filter that keeps both, with the key that writes it.
    #[test]
    fn a_null_test_counts_the_records_it_left_out_in_the_block() {
        let table = reporting(RunReport {
            missing: missing_of(Some(1034), 2200, "a.b", "(a.b == null || missing a.b)"),
            ..report_of(None, &[], None)
        });
        let advice = iter::once((
            "missing equals nothing; to include them: ".into(),
            scope::UI_TEXT_MUTED.into(),
        ))
        .chain(kit_syntax::runs("filter a.b == null || missing a.b"));

        assert_eq!(
            table.head_message(),
            Some(HeadMessage {
                pad: [6, 8],
                pitch: 18,
                lines: vec![
                    MessageLine::of(vec![
                        ("1,034".into(), scope::UI_TEXT.into()),
                        (" matched (null) \u{b7} ".into(), scope::UI_TEXT_DIM.into()),
                        (
                            "2,200 records have no a.b at all".into(),
                            scope::UI_TABLE_CELL_MIXED.into(),
                        ),
                        (" and are not null".into(), scope::UI_TEXT_DIM.into()),
                    ]),
                    MessageLine {
                        chip: Some("Space T a add it".to_string()),
                        ..MessageLine::of(advice.collect())
                    },
                ],
            }),
        );
    }

    /// The block of a null test starts at the records it left out where the run has no count
    /// of the ones it kept. It stands in place of the steps of a query that kept none. After
    /// an error of the file it stands without its chip, since the key has nothing to write
    /// then.
    #[test]
    fn the_block_of_a_null_test_fits_its_run() {
        let read = |nulls, change: fn(&mut TableState)| {
            let mut table = reporting(RunReport {
                missing: missing_of(nulls, 1, "a", "a == null || missing a"),
                steps: vec![("take 0".to_string(), Some(0))],
                ..report_of(Some(5), &[], None)
            });
            change(&mut table);
            let lines = table.head_message().expect("a block").lines;
            let chips: Vec<_> = lines.iter().map(|line| line.chip.clone()).collect();
            let words: Vec<_> = lines.into_iter().map(words_of).collect();
            (words, chips, table.query_fix(0).is_some())
        };
        let block = |counted: &str, chip: Option<&str>| {
            let advice = "missing equals nothing; to include them: filter a == null || missing a";
            (
                vec![counted.to_string(), advice.to_string()],
                vec![None, chip.map(str::to_string)],
                chip.is_some(),
            )
        };
        let one = "1 record has no a at all and is not null";
        let offers = Some("Space T a add it");

        assert_eq!(
            [
                read(None, |_| {}),
                read(Some(0), |_| {}),
                read(None, |table| {
                    let broken = Diagnostic::new(Code::Source, Span::new(0, 0), "cut short");
                    table.result.diagnostics.push(broken);
                }),
            ],
            [
                block(one, offers),
                block(&format!("0 matched (null) \u{b7} {one}"), offers),
                block(one, None),
            ],
        );
    }

    /// One key reads one repair on screen. While the head's block offers the records that a
    /// null test left out, the foot offers no comparison by the same key, though it still
    /// counts the skipped records and gives the key that shows them.
    #[test]
    fn the_fix_key_adds_the_missing_records_first() {
        let offered = |missing| {
            let mut table = reporting(RunReport {
                in_place: true,
                missing,
                ..report_of(None, &[(1, "skipped: b is a string")], Some("(as float b)"))
            });
            table.shaped = Some((1, 0, 1, false, None));
            let written = table.query_fix(0).map(|edit| edit.text);
            (written, foot_of(&table))
        };
        let foot = |keys: &str| vec!["1 skipped: b is a string".to_string(), keys.to_string()];
        let adds = "a == null || missing a";

        assert_eq!(
            [offered(missing_of(None, 3, "a", adds)), offered(None)],
            [
                (Some(adds.to_string()), foot("Space T k show skipped")),
                (
                    Some("(as float b)".to_string()),
                    foot("Space T k show skipped \u{b7} Space T a compare as number: as float b"),
                ),
            ],
        );
    }

    /// The warning of a descent through every level, whose fix has an edit where `writes`.
    fn descent(writes: bool) -> Diagnostic {
        let Fix { label, edit } = fix_of("add depth:1..3", " depth:1..3");
        warning("every level is read").with_fix(label, edit.filter(|_| writes))
    }

    /// What a run warns of stands in the block from then on, and gives way to the records that
    /// the run's null test left out once the run has counted them. A streamed run counts them
    /// as it adopts its whole document. The block holds still from the start of a run until
    /// the run sends something, also where the run before was cut short.
    #[test]
    fn a_warning_yields_to_the_missing_block_of_its_own_run() {
        let (text, query) = ("{\"n\": null}\n{\"m\": 3}\n", "filter n == null");
        let height = |table: &TableState| table.head_message().map(|block| block.px());
        let whole = received(job(text, SourceFormat::Ndjson, query), false);
        let mut streamed = received(streamed_job(text, SourceFormat::Ndjson, query), false);
        let adopted = streamed.split_off(streamed.len() - 1);
        let mut table = unloaded("t.ndjson", SourceFormat::Ndjson);
        let mut heights = Vec::new();

        for parts in [vec![whole], vec![], vec![streamed, adopted]] {
            let (mut run, tx) = fed_over(table);
            let warns = vec![TableMsg::Event(Event::Warning(descent(true)))];
            let mut seen = vec![height(&run)];
            for messages in iter::once(warns).chain(parts) {
                feed(&mut run, &tx, messages);
                seen.push(height(&run));
            }

            heights.push(seen);
            table = run;
        }

        let [warned, counted] = [Some(28), Some(50)];
        assert_eq!(
            heights,
            [
                vec![None, warned, counted],
                vec![counted, warned],
                vec![warned, warned, warned, counted],
            ],
        );
    }

    /// The first warning of a run stands in the block, also once the run warns of a second. Its
    /// chip stands for as long as the key writes its fix, from the warning on and past the end
    /// of the run. The words of the fix end the message in place of the chip until the next run
    /// has sent something, and after an error of the file.
    #[test]
    fn a_warning_offers_its_fix_as_the_warning_of_the_last_run() {
        let warns = || TableMsg::Event(Event::Warning(descent(true)));
        let read = |table: &TableState| {
            let lines = table.head_message().expect("a block").lines;
            let chips: Vec<_> = lines.iter().map(|line| line.chip.clone()).collect();
            let words: Vec<_> = lines.into_iter().map(words_of).collect();
            (words, chips, table.query_fix(0))
        };

        let (mut table, tx) = fed();
        feed(&mut table, &tx, [warns()]);
        let mut shown = vec![read(&table)];
        let slow = Diagnostic::new(Code::SlowStep, Span::new(0, 9), "at took 90% of 3.0 s");
        feed(
            &mut table,
            &tx,
            [TableMsg::Event(Event::Warning(slow)), done()],
        );
        shown.push(read(&table));

        let (mut table, tx) = fed_over(table);
        shown.push(read(&table));
        feed(&mut table, &tx, [warns()]);
        shown.push(read(&table));
        let broken = Diagnostic::new(Code::Source, Span::new(0, 0), "cut short");
        feed(&mut table, &tx, [TableMsg::Refused(vec![broken])]);
        shown.push(read(&table));

        let message = "\u{25cf} W-descent-scan \u{b7} every level is read";
        let offered = || {
            let chip = Some("Space T a add depth:1..3".to_string());
            let edit = fix_of("", " depth:1..3").edit;
            (vec![message.to_string()], vec![chip], edit)
        };
        let named = || {
            let words = format!("{message} \u{b7} add depth:1..3");
            (vec![words], vec![None], None)
        };
        assert_eq!(shown, [offered(), offered(), named(), offered(), named()]);
    }

    /// The fix of a warning takes the key from the comparison at the foot, which then leaves
    /// off there. The comparison keeps the key where no edit makes the fix, and where the steps
    /// of a query that kept no record stand in place of the warning. While a run is out the key
    /// writes the fix of a warning alone.
    #[test]
    fn the_fix_key_writes_what_the_block_warns_of_first() {
        let offered = |writes, steps: &[&str], running| {
            let mut table = reporting(RunReport {
                steps: steps
                    .iter()
                    .map(|step| (step.to_string(), Some(0)))
                    .collect(),
                ..report_of(None, &[(1, "skipped: b is a string")], Some("(as float b)"))
            });
            table.result.warnings = vec![descent(writes)];
            table.result.running = running;

            let written = table.query_fix(0).map(|edit| edit.text);
            (written, foot_of(&table).split_off(1))
        };
        let writes = |text: &str| Some(text.to_string());
        let foot = || vec!["Space T a compare as number: as float b".to_string()];

        assert_eq!(
            [
                offered(true, &[], false),
                offered(false, &[], false),
                offered(true, &["at **.b"], false),
                offered(true, &[], true),
                offered(false, &[], true),
            ],
            [
                (writes(" depth:1..3"), vec![]),
                (writes("(as float b)"), foot()),
                (writes("(as float b)"), foot()),
                (writes(" depth:1..3"), vec![]),
                (None, foot()),
            ],
        );
    }

    /// The foot of a pane counts each reason in turn after the records that matched,
    /// where the run has a count of those, and then offers the comparison. A run that
    /// skipped nothing has no foot.
    #[test]
    fn the_foot_lists_what_the_last_run_skipped() {
        let foot = |matched, skipped: &[(u64, &str)], cast| {
            let mut table = unloaded("t.json", SourceFormat::Json);
            table.report = Some((0, report_of(matched, skipped, cast)));
            foot_of(&table)
        };

        assert_eq!(
            [
                foot(
                    Some(1204),
                    &[(3, "skipped: a is a string"), (1, "skipped: b is null")],
                    Some("(as float (as text a))"),
                ),
                foot(None, &[(1000, "skipped: b is null")], None),
                foot(Some(3), &[], None),
            ],
            [
                vec![
                    "1,204 matched \u{b7} 3 skipped: a is a string \u{b7} 1 skipped: b is null"
                        .to_string(),
                    "Space T a compare as number: as float (as text a)".to_string(),
                ],
                vec!["1,000 skipped: b is null".to_string()],
                Vec::new(),
            ],
        );
    }

    /// A query that kept no record reads its steps in the head's block, each with its count
    /// where the run has one, and the one that left none in the color of an error.
    #[test]
    fn the_steps_of_an_empty_result_read_in_the_block() {
        let mut table = unloaded("t.json", SourceFormat::Json);
        let steps = [
            ("from t", None),
            ("take 1034", Some(1034)),
            ("at a", Some(0)),
        ];
        table.report = Some((
            0,
            RunReport {
                steps: steps
                    .map(|(text, count)| (text.to_string(), count))
                    .to_vec(),
                ..report_of(Some(0), &[], None)
            },
        ));
        let line = |text: &'static str, count: Option<(&'static str, &'static str)>| MessageLine {
            count: count.map(|(count, scope)| (count.into(), scope.into())),
            ..MessageLine::of(vec![(text.into(), scope::UI_TEXT_DIM.into())])
        };

        assert_eq!(
            table.head_message(),
            Some(HeadMessage {
                pad: [6, 8],
                pitch: 20,
                lines: vec![
                    line("from t", None),
                    line("take 1034", Some(("1,034", scope::UI_TEXT))),
                    line("at a", Some(("0", scope::UI_DIAGNOSTIC_ERROR))),
                    MessageLine::of(vec![("no matches".into(), scope::UI_TEXT_MUTED.into())]),
                ],
            }),
        );
    }

    /// The last line of the block goes on with the values that the empty filter looked among.
    #[test]
    fn the_values_of_an_empty_filter_close_the_block() {
        let closing = |path: &str, distinct, top: &[(&str, u64)]| -> String {
            let mut table = unloaded("t.json", SourceFormat::Json);
            let values = ValueCounts {
                path: path.to_string(),
                distinct,
                top: top
                    .iter()
                    .map(|&(text, count)| (text.to_string(), count))
                    .collect(),
            };
            table.report = Some((
                0,
                RunReport {
                    steps: vec![("take 0".to_string(), Some(0))],
                    values: Some(values),
                    ..report_of(Some(0), &[], None)
                },
            ));

            let block = table.head_message().expect("a block");
            words_of(block.lines.into_iter().last().expect("a line"))
        };

        assert_eq!(
            [
                closing("tier", 1, &[("\"gold\"", 2)]),
                closing(
                    "total",
                    1034,
                    &[("null", 4120), ("-3", 7), ("[1, \"a\u{2026}", 1)]
                ),
            ],
            [
                "no matches \u{b7} tier has 1 value here: \"gold\" 2",
                "no matches \u{b7} total has 1,034 values here: null 4,120 \u{b7} -3 7 \u{b7} \
                 [1, \"a\u{2026} 1",
            ],
        );
    }

    /// The values land on a line that stands in the block from its first frame, so the text
    /// under the head stays where it is.
    #[test]
    fn the_values_land_on_a_line_that_stands() {
        let (mut table, tx) = fed_over(unloaded("orders.json", SourceFormat::Json));
        let query = "filter status == \"void\"";
        let mut ended = received(job(ORDERS_JSON, SourceFormat::Json, query), false);
        let values = ended.split_off(ended.len() - 1);

        let shown = [ended, values].map(|messages| {
            feed(&mut table, &tx, messages);
            let block = table.head_message().expect("a block");
            let runs = block.lines.iter().map(|line| line.runs.len()).collect();
            (block.px(), runs)
        });
        assert_eq!(shown, [(74, vec![1, 1, 1]), (74, vec![1, 1, 7])]);
    }

    /// The foot offers the key of the skipped records where the shaped text can show
    /// them, ahead of the comparison or without one. A text whose kept records share a
    /// line shows whole, and a refusal leaves the shape as it is.
    #[test]
    fn the_foot_offers_the_key_of_the_skipped_records() {
        let offered = |cast, change: fn(&mut TableState)| {
            let mut table = unloaded("t.json", SourceFormat::Json);
            let report = report_of(None, &[(1, "skipped: a is null")], cast);
            table.report = Some((
                0,
                RunReport {
                    in_place: true,
                    ..report
                },
            ));
            table.shaped = Some((1, 0, 1, false, None));
            change(&mut table);
            (table.skips_shown(), foot_of(&table).split_off(1))
        };
        let cast = Some("(as float a)");
        let show = "Space T k show skipped".to_string();
        let with = |cast: &str| format!("{cast}Space T a compare as number: as float a");

        assert_eq!(
            [
                offered(None, |_| {}),
                offered(cast, |_| {}),
                offered(cast, |table| table.show_skipped = true),
                offered(cast, |table| table.shaped = None),
                offered(cast, |table| table.flat = true),
                offered(cast, |table| {
                    let broken = Diagnostic::new(Code::Source, Span::new(0, 0), "cut short");
                    table.result.diagnostics.push(broken);
                }),
            ],
            [
                (Some(false), vec![show.clone()]),
                (Some(false), vec![with(&format!("{show} \u{b7} "))]),
                (Some(true), vec![with("Space T k hide skipped \u{b7} ")]),
                (None, vec![with("")]),
                (None, vec![with("")]),
                (Some(false), Vec::new()),
            ],
        );
    }

    /// The block of a head whose query, `filter a = 1` after a line of its own, was
    /// refused with `refusal`.
    fn block_of(refusal: Diagnostic) -> Option<HeadMessage> {
        let (mut table, tx) = fed();
        table.ran_query = "take 3\nfilter a = 1".to_string();
        tx.send(TableMsg::Refused(vec![refusal]))
            .expect("the table listens");
        table.drain(None);
        table.head_message()
    }

    /// A query that does not parse reads why in the head's block, by the place in the
    /// text its run read. A fix adds its chord only where an edit makes it, and any
    /// other refusal has no block.
    #[test]
    fn a_parse_refusal_reads_its_place_and_its_fix() {
        let refusal = |code| Diagnostic::new(code, Span::new(16, 17), "compare with ==");
        let edit = TextEdit {
            range: 16..17,
            text: "==".to_string(),
        };
        let block = |chip: Option<&str>| HeadMessage {
            pad: [6, 8],
            pitch: 18,
            lines: vec![MessageLine {
                runs: vec![
                    ("\u{25cf} parse".into(), scope::UI_DIAGNOSTIC_ERROR.into()),
                    (
                        " 2:10 \u{b7} compare with ==".into(),
                        scope::UI_TEXT_DIM.into(),
                    ),
                ],
                count: None,
                chip: chip.map(str::to_string),
            }],
        };

        assert_eq!(
            [
                block_of(refusal(Code::Syntax)),
                block_of(refusal(Code::Syntax).with_fix("use ==", Some(edit.clone()))),
                block_of(refusal(Code::Syntax).with_fix("quote the name", None)),
                block_of(refusal(Code::Name).with_fix("use ==", Some(edit))),
            ],
            [
                Some(block(None)),
                Some(block(Some("Space T a use =="))),
                Some(block(None)),
                None,
            ],
        );
    }

    /// A preview that its file outran reads what changed on one line of the head's
    /// block, and on the next the keys that run it again and that drop it.
    #[test]
    fn a_stale_refusal_has_two_lines() {
        let stale = Diagnostic::new(Code::Stale, Span::new(0, 4), "a.json changed");
        let line = |runs: &[(&'static str, &'static str)]| MessageLine {
            runs: runs
                .iter()
                .map(|&(text, scope)| (text.into(), scope.into()))
                .collect(),
            count: None,
            chip: None,
        };
        let block = HeadMessage {
            pad: [8, 8],
            pitch: 18,
            lines: vec![
                line(&[
                    ("\u{25cf} E-stale", scope::UI_DIAGNOSTIC_ERROR),
                    (" a.json changed", scope::UI_TEXT_DIM),
                ]),
                line(&[
                    ("Space T r", scope::UI_DATA_STRIP_KEY),
                    (" re-run the preview \u{b7} ", scope::UI_TEXT_DIM),
                    ("Esc", scope::UI_DATA_STRIP_KEY),
                    (" drop it", scope::UI_TEXT_DIM),
                ]),
            ],
        };

        assert_eq!((block.px(), block_of(stale)), (52, Some(block)));
    }

    /// The sink hint reads the apply key, what the write does, and its target,
    /// a table with its schema or a file by its path. A table with no pending
    /// write has none.
    #[test]
    fn the_sink_hint_reads_the_mode_and_the_target() {
        let hint_after = |end: TableMsg| {
            let (mut table, tx) = fed();
            tx.send(end).expect("the table listens");
            table.drain(None);
            sink_hint(&table)
        };
        let hint = |into| hint_after(done_with(into));
        let hint_file = |mode| hint_after(done_writing(file_output(mode)));
        let words = |text: &str| Some(("Enter", text.to_string()));

        assert_eq!(
            [
                hint(Some(pending(None, "rev_by_rep", IntoMode::Create))),
                hint(Some(pending(None, "rev_by_rep", IntoMode::Replace))),
                hint(Some(pending(Some("stage"), "rev", IntoMode::Append))),
                hint_file(IntoMode::Create),
                hint_file(IntoMode::Append),
                hint(None),
            ],
            [
                words(" apply \u{b7} creates main.rev_by_rep"),
                words(" apply \u{b7} replaces main.rev_by_rep"),
                words(" apply \u{b7} appends to stage.rev"),
                words(" apply \u{b7} creates out.csv"),
                words(" apply \u{b7} appends to out.csv"),
                None,
            ],
        );
    }

    #[test]
    fn an_error_keeps_the_rows_and_a_load_keeps_its_version() {
        let (mut table, tx) = fed();
        let error = Diagnostic::new(
            Code::Unsupported,
            Span::new(0, 6),
            "the engine does not run `delete` steps",
        );
        for message in [
            TableMsg::Loaded(csv(SALES)),
            TableMsg::Event(Event::Error(error.clone())),
        ] {
            tx.send(message).expect("the table listens");
        }
        table.drain(None);

        assert_eq!(
            (
                table
                    .doc
                    .map(|(version, doc)| (version, doc.record_count())),
                table.result.diagnostics,
                table.result.rows.len(),
                table.result.running
            ),
            (Some((7, 2)), vec![error], 2, false),
        );
    }

    /// The Type Tag of each column of a database table and the columns' widths,
    /// after a run that handed DuckDB a statement typing `qty` as `INTEGER`,
    /// running every step of the query as `whole` says, then sent the rows of
    /// [`SALES`] and ended.
    fn pushed_tags(whole: bool) -> (Vec<Option<String>>, Vec<u16>) {
        let (mut table, tx) = fed_over(unloaded_relation(None));
        let pushed = Pushed {
            sql: "SELECT order_id, qty FROM sales".to_string(),
            steps: 0,
            whole,
            types: vec![(vec![Arc::from("qty")], "INTEGER".to_string())],
        };
        for message in [
            TableMsg::Event(Event::Pushed(pushed)),
            TableMsg::Event(Event::Rows(csv_rows(SALES))),
            done(),
        ] {
            tx.send(message).expect("the table listens");
        }
        table.drain(None);

        let tags = table
            .result
            .columns
            .iter()
            .map(|column| type_tag(&table, column).map(str::to_string))
            .collect();
        (tags, table.result.widths)
    }

    #[test]
    fn a_whole_push_tags_each_column_with_its_engine_type() {
        assert_eq!(
            pushed_tags(true),
            (vec![None, Some("INTEGER".to_string())], vec![8, 11]),
        );
    }

    #[test]
    fn a_partial_push_tags_nothing() {
        assert_eq!(pushed_tags(false), (vec![None, None], vec![8, 3]));
    }

    /// A record at a path that DuckDB's statement returned is one column, after
    /// a push of only the query's leading steps too.
    #[test]
    fn a_pushed_path_stays_one_column() {
        let (mut table, tx) = fed();
        let customer = vec![Arc::from("customer")];
        let pushed = Pushed {
            sql: "SELECT customer FROM orders".to_string(),
            steps: 0,
            whole: false,
            types: vec![(customer.clone(), "STRUCT(tier VARCHAR)".to_string())],
        };
        for message in [
            TableMsg::Event(Event::Pushed(pushed)),
            TableMsg::Event(Event::Rows(json_rows(
                r#"[{"customer": {"tier": "gold"}}]"#,
            ))),
            done(),
        ] {
            tx.send(message).expect("the table listens");
        }
        table.drain(None);
        let names: Vec<&str> = table
            .result
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .collect();

        assert_eq!(
            (names, table.result.engine.as_slice()),
            (
                vec!["customer"],
                [EngineType {
                    path: customer,
                    tag: "STRUCT(tier)".to_string(),
                    ty: DuckType::Struct(vec![("tier".to_string(), DuckType::Varchar)]),
                }]
                .as_slice(),
            ),
        );
    }

    #[test]
    fn a_sink_wakes_the_loop_and_stops_once_cancelled_or_unheard() {
        let redraw = Arc::new(Notify::new());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = Sink {
            tx,
            cancel: Arc::new(AtomicBool::new(false)),
            redraw: Arc::clone(&redraw),
        };
        let sent = sink.send(TableMsg::Refused(Vec::new()));
        let woke = redraw.notified().now_or_never().is_some();
        sink.cancel.store(true, Ordering::Relaxed);
        let cancelled = sink.send(TableMsg::Refused(Vec::new()));
        let received = iter::from_fn(|| rx.try_recv().ok()).count();
        sink.cancel.store(false, Ordering::Relaxed);
        drop(rx);
        let unheard = sink.send(TableMsg::Refused(Vec::new()));

        assert_eq!(
            (sent, woke, cancelled, received, unheard),
            (true, true, false, 1, false),
        );
    }

    #[test]
    fn a_job_reads_then_runs_or_says_why_not() {
        let held = Job {
            input: JobInput::File {
                rope: Rope::from(""),
                name: "sales.csv".to_string(),
                format: SourceFormat::Csv,
                doc: Some(csv(SALES)),
                streams: false,
                stored: false,
            },
            ..job("", SourceFormat::Csv, "")
        };
        let found = [
            sent(job(SALES, SourceFormat::Csv, ""), false),
            sent(
                job(SALES, SourceFormat::Csv, "aggregate {n = count this}"),
                false,
            ),
            sent(job("[{]", SourceFormat::Json, ""), false),
            sent(job("[1,]", SourceFormat::Json, ""), false),
            sent(job(SALES, SourceFormat::Csv, "filter ("), false),
            sent(job(SALES, SourceFormat::Csv, "from nope"), false),
            sent(job(SALES, SourceFormat::Csv, "delete"), false),
            sent(held, false),
            sent(job(SALES, SourceFormat::Csv, ""), true),
        ];

        assert_eq!(
            found,
            [
                vec!["loaded 2", "planned raw", "rows 2", "done 2"],
                vec!["loaded 2", "planned query", "rows 1", "done 1"],
                vec!["refused E-source"],
                vec!["loaded 1", "planned raw", "rows 1", "done 1"],
                vec!["loaded 2", "refused E-syntax E-syntax"],
                vec!["loaded 2", "refused E-unknown-source"],
                vec!["loaded 2", "planned raw", "error E-unsupported"],
                vec!["planned raw", "rows 2", "done 2"],
                vec![],
            ],
        );
    }

    /// A run lists the records that its filter skipped right before it ends. Rows that
    /// are no whole records have no place among those of the text, and neither does the
    /// text of a CSV file show any, so such a run counts its skips alone.
    #[test]
    fn a_run_lists_what_it_skipped() {
        assert_eq!(
            sent(
                job(ORDERS_JSON, SourceFormat::Json, "filter total > 50"),
                false
            ),
            ["loaded 3", "planned raw", "rows 2", "skips 1", "done 2"],
        );

        let listed = |text, format, query: &str| {
            let (mut counted, mut listed) = (0, 0);
            for message in received(job(text, format, query), false) {
                match message {
                    TableMsg::Skips(skips) => listed = skips.len(),
                    TableMsg::Event(Event::Done(summary)) => {
                        counted = summary.notes.iter().map(|note| note.count).sum();
                    },
                    _ => {},
                }
            }
            (counted, listed)
        };
        let over = |steps: &str| {
            let query = format!("filter total > 50 | {steps}");
            listed(ORDERS_JSON, SourceFormat::Json, &query)
        };
        assert_eq!(
            [
                over("sort {-total}"),
                over("aggregate {orders = count this}"),
                over("at items"),
                over("set many:true {status = \"open\"}"),
                over("into \"big.json\""),
                listed("n\na\nb\n", SourceFormat::Csv, "filter n > 1"),
            ],
            [(1, 1), (1, 0), (1, 0), (1, 0), (1, 0), (2, 0)],
        );
    }

    /// A query that ends in a `set` and one with a path from `$` need the
    /// document while they run, so their jobs read it first and stream nothing.
    #[test]
    fn a_large_file_streams_then_sends_its_whole_document() {
        let streamed = |text, format, query| sent(streamed_job(text, format, query), false);
        let whole = |query| sent(job(SALES, SourceFormat::Csv, query), false);

        assert_eq!(
            [
                streamed(SALES, SourceFormat::Csv, ""),
                streamed("[{]", SourceFormat::Json, ""),
            ],
            [
                vec!["streamed", "planned raw", "rows 2", "done 2", "loaded 2"],
                vec!["streamed", "planned raw", "error E-source"],
            ],
        );

        let reads_nodes = ["set many:true {qty = 1}", "select {first = $[0].qty, qty}"];
        assert_eq!(
            reads_nodes.map(|query| streamed(SALES, SourceFormat::Csv, query)),
            reads_nodes.map(whole),
        );
    }

    /// A run that keeps every record sends a batch of them ahead of the count of their
    /// bytes, and it goes on until that count has come to its last record.
    #[test]
    fn a_sizable_run_sends_its_rows_then_its_scan() {
        let text = events_ndjson(2048);
        let held = HeldScan {
            records: 1024,
            elapsed: Duration::from_secs(8),
        };
        let stopped = |job| sent(sizable(job, Some(held)), false);

        assert_eq!(
            [
                stopped(job(&text, SourceFormat::Ndjson, ERRORS)),
                stopped(job(&text, SourceFormat::Ndjson, "")),
                stopped(streamed_job(&text, SourceFormat::Ndjson, ERRORS)),
            ],
            [
                [
                    "loaded 2048",
                    "planned raw",
                    "rows 2",
                    "scan 1024 of 50% with 2"
                ],
                [
                    "loaded 2048",
                    "planned raw",
                    "rows 1024",
                    "scan 1024 of 50% with 1024",
                ],
                [
                    "streamed",
                    "planned raw",
                    "rows 2",
                    "scan 1024 of 50% with 2"
                ],
            ],
        );
    }

    #[test]
    fn a_small_run_sends_no_scan() {
        let job = job(&events_ndjson(2048), SourceFormat::Ndjson, ERRORS);
        assert_eq!(
            sent(job, false),
            ["loaded 2048", "planned raw", "rows 2", "rows 2", "done 4"],
        );
    }

    /// The clock moves on by 0.1 ms at each read, so 1,024 records take longer than the
    /// time to the next report.
    #[test]
    fn a_sizable_run_reports_by_its_clock_up_to_its_end() {
        fn ticking() -> Duration {
            static READS: AtomicU64 = AtomicU64::new(0);
            Duration::from_micros(100 * READS.fetch_add(1, Ordering::Relaxed))
        }

        let timed = |clock| {
            let job = job(&events_ndjson(2048), SourceFormat::Ndjson, ERRORS);
            sent(sizable(Job { clock, ..job }, None), false)
        };
        assert_eq!(
            [timed(Some(ticking)), timed(None)],
            [
                vec![
                    "loaded 2048",
                    "planned raw",
                    "rows 2",
                    "scan 1024 of 50% with 2",
                    "rows 2",
                    "scan 2048 of 99% with 4",
                    "done 4",
                ],
                vec!["loaded 2048", "planned raw", "rows 4", "done 4"],
            ],
        );
    }

    /// The first read of the clock cancels the job, which has sent its plan by then. The
    /// first run keeps no row, and the second gathers those it keeps.
    #[test]
    fn a_cancelled_run_ends_at_its_next_event() {
        thread_local! {
            static CANCEL: Arc<AtomicBool> = Arc::default();
            static READS: Cell<usize> = const { Cell::new(0) };
        }
        fn cancelling() -> Duration {
            CANCEL.with(|cancel| cancel.store(true, Ordering::Relaxed));
            READS.set(READS.get() + 1);
            Duration::ZERO
        }

        let reads = |job: Job| {
            CANCEL.with(|cancel| cancel.store(false, Ordering::Relaxed));
            READS.set(0);
            let clock = Some(cancelling as fn() -> Duration);
            let (tx, _rx) = mpsc::unbounded_channel();
            Job { clock, ..job }.run(&Sink {
                tx,
                cancel: CANCEL.with(Arc::clone),
                redraw: Arc::default(),
            });
            READS.get()
        };
        let over = |count| {
            let job = |query| job(&events_ndjson(count), SourceFormat::Ndjson, query);
            [
                reads(job("filter n < 0")),
                reads(sizable(job(ERRORS), None)),
            ]
        };

        let short = over(2048);
        assert!(!short.contains(&0), "each run should read its clock");
        assert_eq!(over(8192), short, "a longer text should cost no more reads");
    }

    /// The first row of [`SALES`], as a run sends it.
    fn first_sale() -> TableMsg {
        TableMsg::Event(Event::Rows(csv_rows(SALES)[..1].to_vec()))
    }

    /// The scan of a run that has read half of its text and kept two rows by then.
    fn halfway() -> Scan {
        Scan {
            progress: Progress {
                records: 1024,
                bytes: 31_744,
                matched: 2,
            },
            total: 63_488,
            elapsed: Duration::from_secs(8),
            stopped: false,
        }
    }

    /// A scan stands from its first report until the run ends, is refused, or fails.
    #[test]
    fn a_scan_ends_with_its_run() {
        let scan = halfway();
        let failure = || Diagnostic::new(Code::NumberMix, Span::new(0, 0), "a reason");
        let after = |rest: Option<TableMsg>| {
            let (mut table, tx) = fed();
            feed(
                &mut table,
                &tx,
                iter::once(TableMsg::Scanning(scan)).chain(rest),
            );
            table.scan().copied()
        };

        assert_eq!(
            [
                after(None),
                after(Some(done())),
                after(Some(TableMsg::Refused(vec![failure()]))),
                after(Some(TableMsg::Event(Event::Error(failure())))),
            ],
            [Some(scan), None, None, None],
        );
    }

    /// The rows and the summary of the run before go with a stop, also where the stopped
    /// run has kept no row, so they never stand for its query. The counts of that run stay
    /// beside the text, whose shape it made.
    #[test]
    fn a_stop_keeps_the_rows_of_its_own_run_alone() {
        let stopped = |kept: Option<TableMsg>| {
            let (mut table, tx) = fed();
            let before = job(SALES, SourceFormat::Csv, "set many:true {qty = 1}");
            feed(&mut table, &tx, received(before, false));
            table.unwritable = Some("out.csv".into());
            let (mut table, tx) = fed_over(table);
            let cancel = Arc::clone(&table.pending.as_ref().expect("a run").cancel);
            let sent = kept.into_iter().chain([TableMsg::Scanning(halfway())]);
            feed(&mut table, &tx, sent);

            let stops = [(); 2].map(|()| table.cancel_run());
            assert_eq!(
                (stops, table.scan().copied(), cancel.load(Ordering::Relaxed)),
                (
                    [true, false],
                    Some(Scan {
                        stopped: true,
                        ..halfway()
                    }),
                    true
                ),
                "a run should stop once",
            );
            (
                table.result.rows.len(),
                table.result.summary.is_some(),
                table.result.running,
                table.run_report().is_some(),
                table.unwritable_output().is_some(),
                table.query_facts().map(|facts| facts.shown),
            )
        };

        let left = |rows| (rows, false, false, false, false, Some(2));
        assert_eq!(
            [stopped(None), stopped(Some(first_sale()))],
            [left(0), left(1)],
        );
    }

    /// A warning can be the reason for a stop, so the one that the stopped run sent keeps its
    /// fix on offer. One of the run before is gone by then, since the first report of a scan
    /// drops it.
    #[test]
    fn a_stop_keeps_the_fix_that_its_own_run_warned_with() {
        let warns = || Some(TableMsg::Event(Event::Warning(descent(true))));
        let shown = |table: &TableState| {
            let written = table.query_fix(0).map(|edit| edit.text);
            (table.head_message().is_some(), written)
        };
        let around_a_stop = |before: Option<TableMsg>, own: Option<TableMsg>| {
            let (mut table, tx) = fed();
            feed(&mut table, &tx, before.into_iter().chain([done()]));
            let (mut table, tx) = fed_over(table);
            let sent = own.into_iter().chain([TableMsg::Scanning(halfway())]);
            feed(&mut table, &tx, sent);

            let out = shown(&table);
            table.cancel_run();
            [out, shown(&table)]
        };

        let bound = || Some(" depth:1..3".to_string());
        assert_eq!(
            [around_a_stop(warns(), None), around_a_stop(None, warns())],
            [
                [(false, None), (false, None)],
                [(true, bound()), (true, bound())],
            ],
        );
    }

    /// The cursor and the tree go by the rows that a stop leaves, as they do once a run has
    /// ended.
    #[test]
    fn a_stop_pulls_the_cursor_and_the_tree_to_its_rows() {
        let (mut table, tx) = fed_over(unloaded("t.ndjson", SourceFormat::Ndjson));
        table.cursor = (1, 0);
        table.refresh_tree();
        feed(
            &mut table,
            &tx,
            [first_sale(), TableMsg::Scanning(halfway())],
        );

        let shown = |table: &TableState| {
            let records = table.tree.iter().map(|row| row.record);
            (table.cursor, records.max())
        };
        let out = shown(&table);
        table.cancel_run();
        assert_eq!([out, shown(&table)], [((1, 0), Some(1)), ((0, 0), Some(0))],);
    }

    #[test]
    fn a_run_without_a_scan_goes_on() {
        let (mut table, _tx) = fed();
        assert_eq!(
            (table.cancel_run(), table.result.running),
            (false, true),
            "only a run that says how far it has read should stop",
        );
    }

    #[test]
    fn a_text_splits_by_its_lines_or_by_a_root_arrays_elements() {
        let found = [
            (SourceFormat::Ndjson, "{}\n"),
            (SourceFormat::Json, " \n[1]"),
            (SourceFormat::Json, "{\"a\": [1]}"),
            (SourceFormat::Jsonc, "// c\n[1]"),
            (SourceFormat::Yaml, "- 1\n"),
        ]
        .map(|(format, text)| splits(format, &Rope::from(text)));

        assert_eq!(found, [true, true, false, false, false]);
    }

    #[test]
    fn a_stored_stream_leaves_the_whole_read_to_the_store() {
        assert_eq!(
            sent(stored_job(SALES, SourceFormat::Csv, ""), false),
            ["streamed", "planned raw", "rows 2", "done 2"],
        );
    }

    /// A job beside the store's parse would hold a second document of the text
    /// where it reads the text whole. A `$` inside a string waits for nothing.
    #[test]
    fn a_query_waits_for_the_store_where_its_job_reads_the_text_whole() {
        let found = [
            "",
            "filter qty > 6",
            "select {first = $[0].qty, qty}",
            "derive {unit = \"$\"}",
            "set many:true {qty = 1}",
            "take 1 | set {qty = 1}",
        ]
        .map(|query| {
            let messages = sent(stored_job(SALES, SourceFormat::Csv, query), false);
            (
                may_need_whole(query),
                messages.contains(&"loaded 2".to_string()),
            )
        });

        assert_eq!(
            found,
            [
                (false, false),
                (false, false),
                (true, true),
                (true, false),
                (true, true),
                (true, true),
            ],
        );
    }

    /// The table that still runs holds the summary of the run before, as a run
    /// that has sent no row leaves it. The last table streamed nothing.
    #[test]
    fn a_streamed_table_adopts_the_stores_document_once_its_run_ends() {
        let parsed = || SharedDoc::Parsed(csv(SALES));
        let guessed = json::read("t.json", Arc::from("[1, 2"), Dialect::Json);
        let (mut table, tx) = fed();
        table.streamed = Some(Arc::from(SALES));
        feed(&mut table, &tx, [done()]);
        let (mut running, _running_tx) = fed();
        running.streamed = Some(Arc::from(SALES));
        running.result.summary = table.result.summary.clone();

        let answer = |table: &TableState, shared, versions| {
            table
                .stored_doc(shared, versions)
                .map(|found| found.is_ok())
        };
        let mut found = vec![
            answer(&table, parsed(), (7, 0)),
            answer(&table, parsed(), (8, 0)),
            answer(&table, SharedDoc::Parsing, (7, 0)),
            answer(&table, SharedDoc::Parsed(guessed), (7, 0)),
        ];
        table.refuse(
            None,
            Diagnostic::new(Code::Type, Span::new(0, 0), "a text and a number"),
        );
        found.push(answer(&table, parsed(), (7, 0)));
        found.push(answer(&running, parsed(), (7, 0)));
        table.result.diagnostics.clear();
        table.streamed = None;
        found.push(answer(&table, parsed(), (7, 0)));

        assert_eq!(
            found,
            [Some(true), None, None, Some(false), None, None, None]
        );
    }

    /// The grid shows why its source is refused only in place of rows. Any
    /// other error marks the query, and a run that streamed nothing leaves the
    /// rows of the run before, so both keep the rows.
    #[test]
    fn a_refused_source_takes_the_rows_of_its_stream() {
        let found = |code| Diagnostic::new(code, Span::new(0, 0), "a reason");
        let refused = |code| TableMsg::Refused(vec![found(code)]);
        let failed = |code| TableMsg::Event(Event::Error(found(code)));
        let left = |streamed: bool, message| {
            let mut table = doc_table("sales.csv", SourceFormat::Csv, SALES);
            table.cursor = (1, 1);
            table.tree_cursor = 1;
            table.streamed = streamed.then(|| Arc::from(SALES));
            table.take_in(message, None);

            let result = &table.result;
            let counts = [
                result.rows.len(),
                table.tree.len(),
                result.diagnostics.len(),
            ];
            let trims = alloc_trim::run_pending();
            (counts, table.cursor, table.tree_cursor, trims)
        };

        assert_eq!(
            [
                left(true, refused(Code::Source)),
                left(true, failed(Code::Source)),
                left(true, failed(Code::Type)),
                left(false, refused(Code::Source)),
            ],
            [
                ([0, 0, 1], (0, 0), 0, true),
                ([0, 0, 1], (0, 0), 0, true),
                ([2, 6, 1], (1, 1), 1, false),
                ([2, 6, 1], (1, 1), 1, false),
            ],
        );
    }

    /// A query with no `from` and one that names the table's own file read one
    /// stream, so the rows of each map to the file. A read with an option is
    /// another document of the file.
    ///
    /// The shape of the text before an edit stands until the rows give another,
    /// so the pages that a reader opened hold.
    #[test]
    fn a_streamed_runs_rows_move_onto_the_whole_document() {
        let text = "{\"n\": \"a\"}\n{\"n\": 2}\n{\"n\": 3}\n";
        let (mut table, tx) = fed_over(unloaded("t.ndjson", SourceFormat::Ndjson));
        table.shaped = Some((6, 0, 2, false, None));
        let job = streamed_job(text, SourceFormat::Ndjson, "filter n > 1");
        feed(&mut table, &tx, received(job, false));
        assert_eq!(
            (
                mapped(&table),
                table.streamed.is_none(),
                table.query_facts().map(|facts| facts.shown),
                table.tree.len(),
                table.shaped,
                alloc_trim::pending(),
            ),
            (
                vec![true; 5],
                true,
                Some(2),
                4,
                Some((6, 0, 2, false, None)),
                true
            ),
        );

        let named = |query| {
            let path = PathBuf::from("/w/sales.csv");
            let job = Job {
                sources: Sources {
                    root: PathBuf::from("/w"),
                    own: Some(path.clone()),
                    buffers: vec![(path, Rope::from(SALES))],
                    ..sources()
                },
                ..streamed_job(SALES, SourceFormat::Csv, query)
            };
            let (mut table, tx) = fed();
            feed(&mut table, &tx, received(job, false));
            mapped(&table)
        };
        assert_eq!(
            [
                named("from sales"),
                named("from \"sales.csv\""),
                named("set many:true {qty = 1}"),
                named("from sales delimiter:\",\""),
            ],
            [[true; 2], [true; 2], [true; 2], [false; 2]],
        );
    }

    /// A chunk of a stream holds 128 records and no comment, so a run lists a record that
    /// shares its line with the first of the next chunk, and one that a comment takes to the
    /// line of another. The list is empty once the document of the whole text says so.
    #[test]
    fn an_adopted_run_lists_no_skip_that_shares_a_line() {
        let listed = |lead: usize, pair: &str| {
            let text = format!("[\n{}{pair}\n]", "{\"n\": 1},\n".repeat(lead));
            let messages = received(
                streamed_job(&text, SourceFormat::Jsonc, "filter n > 0"),
                false,
            );
            let sent = messages.iter().find_map(|message| match message {
                TableMsg::Skips(skips) => Some(skips.len()),
                _ => None,
            });

            let (mut table, tx) = fed_over(unloaded("t.jsonc", SourceFormat::Jsonc));
            feed(&mut table, &tx, messages);
            let places = table.run_report().map(|report| report.in_place);
            (sent, table.result.skips.len(), places)
        };

        assert_eq!(
            [
                listed(127, "{\"n\": \"a\"},\n{\"n\": \"b\"}"),
                listed(127, "{\"n\": \"a\"}, {\"n\": \"b\"}"),
                listed(0, "{\"n\": \"a\"}, /* c\n*/ {\"n\": 1}"),
            ],
            [
                (Some(2), 2, Some(true)),
                (Some(2), 0, Some(false)),
                (Some(1), 0, Some(false)),
            ],
        );
    }

    /// The header of a CSV column holds the kind that its document inferred,
    /// which is `float` here over the one text that the filter keeps. The count
    /// after a `take` reads the total, which the stream never came to.
    #[test]
    fn an_adopted_run_shows_what_a_whole_run_shows() {
        let text = format!("n\nlamp\n{}", "1.5\n".repeat(9));
        let shown = |query: &str, job: fn(&str, SourceFormat, &str) -> Job| {
            let (mut table, tx) = fed();
            table.chips = chip::chips(query, &parser::parse(query).node, Layout::Text);
            let job = job(&text, SourceFormat::Csv, query);
            feed(&mut table, &tx, received(job, false));
            (
                status(&table, false),
                count_text(&table),
                table.query_facts(),
                table.run_report().cloned(),
                table.result.columns,
                table.result.widths,
                table.result.pixel_widths,
            )
        };

        let queries = [
            "filter n == \"lamp\"",
            "take 2",
            "at n",
            "aggregate {n = count this}",
            "take 2 | filter n == \"none\"",
        ];
        assert_eq!(
            queries.map(|query| shown(query, streamed_job)),
            queries.map(|query| shown(query, job)),
        );
    }

    /// The messages of a streamed run over [`SALES`] up to its end, and then its
    /// whole document.
    fn streamed_sales() -> [Vec<TableMsg>; 2] {
        let mut messages = received(streamed_job(SALES, SourceFormat::Csv, ""), false);
        let loaded = messages.split_off(messages.len() - 1);
        [messages, loaded]
    }

    /// The document of the run before goes at once, since the rows of a streamed
    /// run are no nodes of it.
    #[test]
    fn the_facts_of_the_run_before_stand_until_a_streamed_run_is_adopted() {
        let (mut table, tx) = fed();
        table.doc = Some((6, csv(SALES)));
        let facts = QueryFacts {
            filtered: false,
            sorted: false,
            shown: 9,
            total: 9,
            matched: 0,
            depths: None,
            lone: false,
            sourced: true,
            scope: None,
            derived: None,
            parents: None,
            edits: None,
            values: None,
            written: None,
            applies: false,
            into: None,
        };
        table.query_facts = Some((0, facts));

        let shown = streamed_sales().map(|messages| {
            feed(&mut table, &tx, messages);
            let version = table.doc.as_ref().map(|(version, _)| *version);
            (version, table.query_facts().map(|facts| facts.shown))
        });
        assert_eq!(shown, [(None, Some(9)), (Some(7), Some(2))]);
    }

    /// The seek clears once the whole read is refused, as after any refused run.
    #[test]
    fn a_seek_waits_for_the_document_a_streamed_run_adopts() {
        let landed = |second: fn(TableMsg) -> TableMsg| {
            let (mut table, tx) = fed();
            table.seek = SALES.find("10242");
            let [ended, loaded] = streamed_sales();
            [ended, loaded.into_iter().map(second).collect()].map(|messages| {
                feed(&mut table, &tx, messages);
                (table.land_seek(7), table.seek, table.cursor)
            })
        };
        let refused = |_| {
            let guess = Diagnostic::new(Code::Source, Span::new(0, 0), "a guess");
            TableMsg::Refused(vec![guess])
        };

        assert_eq!(
            [landed(|loaded| loaded), landed(refused)],
            [
                [(false, Some(21), (0, 0)), (true, None, (1, 0))],
                [(false, Some(21), (0, 0)), (false, None, (0, 0))],
            ],
        );
    }

    #[test]
    fn a_job_sends_the_warning_of_its_run_before_its_rows() {
        let text = format!("n\n{}2\n", "1\n".repeat(100_000));
        let ran = |query| sent(job(&text, SourceFormat::Csv, query), false);

        assert_eq!(
            [
                ran("filter any ** (v -> v == 2)"),
                ran("at depth:1..3 **.n | take 1")
            ],
            [
                vec![
                    "loaded 100001",
                    "planned raw",
                    "warning W-descent-scan",
                    "rows 1",
                    "done 1",
                ],
                vec!["loaded 100001", "planned raw", "rows 1", "done 1"],
            ],
        );
    }

    /// A job marks the document it reads, and one its table held, with the
    /// buffer version it ran at, which a `set`'s write set then carries.
    #[test]
    fn a_job_marks_its_document_with_the_buffer_version() {
        let text = "[{\"a\": 1}]";
        let set = |doc: Option<Arc<Doc>>| Job {
            input: JobInput::File {
                rope: Rope::from(text),
                name: "t.json".to_string(),
                format: SourceFormat::Json,
                doc,
                streams: false,
                stored: false,
            },
            version: 4,
            ..job("", SourceFormat::Json, "set {a = 2}")
        };
        let revisions = |job: Job| {
            received(job, false)
                .into_iter()
                .filter_map(|message| match message {
                    TableMsg::Loaded(doc) => Some(("loaded", doc.revision())),
                    TableMsg::Event(Event::Done(summary)) => {
                        Some(("written", summary.write?.revision))
                    },
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let held =
            read_doc("t.json", Arc::from(text), SourceFormat::Json, None).expect("the JSON reads");

        assert_eq!(
            [revisions(set(None)), revisions(set(Some(held)))],
            [vec![("loaded", 4), ("written", 4)], vec![("written", 4)]],
        );
    }

    /// A run that ends in `set` over its own file sends, before its end, each
    /// record between two it writes with the condition the record fails.
    #[test]
    fn a_set_run_sends_the_records_between_its_writes_before_done() {
        let text = r#"[{"s": "a"}, {"s": "b"}, {"s": "a"}, {"s": "b"}]"#;
        let set = "filter s == \"a\" | set many:true {s = \"c\"}";

        assert_eq!(
            sent(job(text, SourceFormat::Json, set), false),
            [
                "loaded 4",
                "planned raw",
                "rows 2",
                "gaps s is \"b\"",
                "parts \"c\"",
                "done 2"
            ],
        );
    }

    /// A `set` sends, before its end, the parts of the texts it puts in place of
    /// values, and a `set` that only adds a key has none to send.
    #[test]
    fn a_set_run_sends_the_parts_of_its_texts_before_done() {
        let set = |query| {
            let job = job(r#"{"a": 1}"#, SourceFormat::Json, query);
            sent(job, false).split_off(2)
        };

        assert_eq!(
            [set("set {a = \"x\"}"), set("set {b = 2}")],
            [
                vec!["rows 1", "gaps ", "parts \"x\"", "done 1"],
                vec!["rows 1", "gaps ", "done 1"],
            ],
        );
    }

    /// A `set` over a YAML file sends, before its end, the aliases it moves.
    #[test]
    fn a_set_run_sends_the_aliases_it_moves_before_done() {
        let text = "a: &a {t: 1, u: 2}\nb: {<<: *a, u: 3}\nc: *a\n";
        let yaml = data_yaml::grammar(&LanguageRegistry::deferred());
        let set = |query| {
            let job = job(text, SourceFormat::Yaml, query);
            sent(
                Job {
                    sources: Sources {
                        yaml: yaml.clone(),
                        ..job.sources
                    },
                    ..job
                },
                false,
            )
            .split_off(2)
        };

        assert_eq!(
            [set("set {a.t = 5}"), set("set {b.u = 5}")],
            [
                vec![
                    "rows 1",
                    "gaps ",
                    "moves t moves to 5; t moves to 5",
                    "parts 5",
                    "done 1"
                ],
                vec!["rows 1", "gaps ", "parts 5", "done 1"],
            ],
        );
    }

    /// A query's file source is refused with the place where the reader had
    /// to guess what its JSON means, and one whose errors each have a safe fix
    /// reads.
    #[test]
    fn a_file_source_refuses_a_guessed_json_text() {
        let catalog = TableCatalog {
            implied: None,
            own: None,
            sources: Sources {
                root: PathBuf::from("/w"),
                buffers: vec![
                    (PathBuf::from("/w/bad.json"), Rope::from("[{]")),
                    (PathBuf::from("/w/word.json"), Rope::from("[tru]")),
                    (PathBuf::from("/w/fixed.json"), Rope::from("[1,]")),
                ],
                ..sources()
            },
            docs: RefCell::default(),
            attached: RefCell::default(),
        };
        let rows = |path| {
            catalog
                .resolve(SourceName::File(path), &[])
                .map(|relation| relation.scan().count())
        };

        assert_eq!(
            [rows("bad.json"), rows("word.json"), rows("fixed.json")],
            [
                Err(SourceError::Failed(
                    "bad.json: line 1, column 3: missing } for the object on line 1".to_string()
                )),
                Err(SourceError::Failed(
                    "word.json: line 1, column 2: unquoted text".to_string()
                )),
                Ok(1),
            ],
        );
    }

    /// An absolute path reads as it is written, and any other from the
    /// workspace root, also where a file of that path stands beside the table's
    /// own file.
    #[test]
    fn a_relative_path_reads_from_the_workspace_root() {
        let catalog = TableCatalog {
            implied: None,
            own: None,
            sources: Sources {
                root: PathBuf::from("/w"),
                own: Some(PathBuf::from("/w/sub/sales.csv")),
                buffers: vec![
                    (PathBuf::from("/w/reps.csv"), Rope::from("id\n1\n")),
                    (PathBuf::from("/w/sub/reps.csv"), Rope::from("id\n1\n2\n")),
                ],
                ..sources()
            },
            docs: RefCell::default(),
            attached: RefCell::default(),
        };
        let rows = |path| {
            catalog
                .resolve(SourceName::File(path), &[])
                .map(|relation| relation.scan().count())
        };

        assert_eq!(
            [
                rows("reps.csv"),
                rows("sub/reps.csv"),
                rows("/w/sub/reps.csv")
            ],
            [Ok(1), Ok(2), Ok(2)],
        );
    }

    /// A CSV source with no `delimiter` reads by the one its lines agree on,
    /// and one given `delimiter:","` reads by the comma. One run reads the
    /// file both ways, and neither read stands in for the other.
    #[test]
    fn a_csv_source_reads_by_its_own_delimiter_unless_given_one() {
        let catalog = TableCatalog {
            implied: None,
            own: None,
            sources: Sources {
                root: PathBuf::from("/w"),
                buffers: vec![(PathBuf::from("/w/semi.csv"), Rope::from("id;name\n1;a\n"))],
                ..sources()
            },
            docs: RefCell::default(),
            attached: RefCell::default(),
        };
        let columns = |options: &[SourceOption]| {
            let relation = catalog
                .resolve(SourceName::File("semi.csv"), options)
                .expect("semi.csv reads");
            relation.columns().join(" ")
        };
        let comma = SourceOption {
            name: "delimiter".to_string(),
            value: Value::Str(Arc::from(",")),
            span: Span::new(0, 0),
        };

        assert_eq!(
            [columns(&[]), columns(&[comma]), columns(&[])],
            ["id name", "id;name", "id name"],
        );
    }

    /// The table's own file with no option reads as the table's own document,
    /// and given an option it reads from its text again.
    #[test]
    fn the_tables_own_file_is_its_document_unless_given_an_option() {
        let own = csv(SALES);
        let catalog = TableCatalog {
            implied: None,
            own: Some(Arc::clone(&own)),
            sources: Sources {
                root: PathBuf::from("/w"),
                own: Some(PathBuf::from("/w/sales.csv")),
                buffers: vec![(PathBuf::from("/w/sales.csv"), Rope::from(SALES))],
                ..sources()
            },
            docs: RefCell::default(),
            attached: RefCell::default(),
        };
        let comma = SourceOption {
            name: "delimiter".to_string(),
            value: Value::Str(Arc::from(",")),
            span: Span::new(0, 0),
        };
        let reads_own = |options: &[SourceOption]| {
            catalog
                .doc(Path::new("/w/sales.csv"), options)
                .map(|doc| Arc::ptr_eq(&doc, &own))
        };

        assert_eq!([reads_own(&[]), reads_own(&[comma])], [Ok(true), Ok(false)]);
    }

    /// Each format reads its text, a CSV text whose cells stand apart by tabs
    /// reads by them, and a YAML text with no grammar to read it does not.
    #[test]
    fn each_format_reads_its_text() {
        let grammar = data_yaml::grammar(&LanguageRegistry::deferred());
        let with = |yaml: bool, text: &str, format| {
            read_doc(
                "t",
                Arc::from(text),
                format,
                grammar.as_deref().filter(|_| yaml),
            )
            .map(|doc| (doc.record_count(), doc.columns().len()))
            .map_err(|error| error.to_string())
        };
        let read = |text: &str, format| with(true, text, format);

        assert_eq!(
            [
                read("a,b\n1,2\n", SourceFormat::Csv),
                read("a\tb\n1\t2\n", SourceFormat::Tsv),
                read("a\tb\n1\t2\n", SourceFormat::Csv),
                read("[1, 2]", SourceFormat::Json),
                read("[1,]", SourceFormat::Jsonc),
                read("1\n2\n3\n", SourceFormat::Ndjson),
                read("Theme(a: 1,)", SourceFormat::Ron),
                read("a: 1\n---\nb: 2\n", SourceFormat::Yaml),
                with(false, "a: 1\n", SourceFormat::Yaml),
            ],
            [
                Ok((1, 2)),
                Ok((1, 2)),
                Ok((1, 2)),
                Ok((2, 0)),
                Ok((1, 0)),
                Ok((3, 0)),
                Ok((1, 0)),
                Ok((2, 0)),
                Err("line 1, column 1: no YAML grammar is loaded".to_string()),
            ],
        );
        assert_eq!(
            [
                SourceFormat::Csv,
                SourceFormat::Tsv,
                SourceFormat::Json,
                SourceFormat::Jsonc,
                SourceFormat::Json5,
                SourceFormat::Ndjson,
                SourceFormat::Ron,
                SourceFormat::Yaml
            ]
            .map(|format| (format.label(), format.structured())),
            [
                ("csv", false),
                ("tsv", false),
                ("json", true),
                ("jsonc", true),
                ("json5", true),
                ("ndjson", true),
                ("ron", true),
                ("yaml", true)
            ],
        );
    }

    /// A column is as wide as its header, its name with its tag after a space,
    /// or its widest cell among the first 200 rows, kept from 3 to 40.
    #[test]
    fn widths_fit_headers_and_cells_from_3_to_40() {
        let long = "x".repeat(50);
        let late = format!("id,n,wide\n{}1,1,{long}\n", "1,1,a\n".repeat(200));
        let rows = csv_rows(&late);
        let columns = shape::columns(&rows);
        let untagged = [None; 3];

        assert_eq!(
            [
                column_widths(&columns, &rows, &[], &untagged, false),
                column_widths(&columns, &rows[200..], &[], &untagged, false),
                column_widths(&columns, &rows, &[], &[Some("int"), None, None], false),
            ],
            [[3, 3, 4], [3, 3, 40], [6, 3, 4]],
        );
    }

    /// A wide glyph of a tag takes two cells of its column's header.
    #[test]
    fn a_wide_tag_counts_its_cells() {
        let rows = csv_rows("id\n1\n");
        let columns = shape::columns(&rows);
        let tag = Some("STRUCT(\u{65e5})");

        assert_eq!(column_widths(&columns, &rows, &[], &[tag], false), [13]);
    }

    /// A string in a column of numbers counts its quotes in the column's width,
    /// since its grid cell shows them, so `"12345"` makes the column 7 wide.
    #[test]
    fn a_stray_string_counts_its_quotes_in_the_width() {
        let doc = read_doc(
            "rows.json",
            Arc::from(r#"[{"n": 1}, {"n": "12345"}, {"n": 2}]"#),
            SourceFormat::Json,
            None,
        )
        .expect("the JSON reads");
        let rows: Vec<Row> = Arc::new(DocRelation(doc)).scan().collect();
        let columns = shape::columns(&rows);

        assert_eq!(column_widths(&columns, &rows, &[], &[None], false), [7]);
    }

    /// A column of records is as wide as a record's preview in a grid that
    /// previews them, and as wide as an ellipsis in braces in one that does
    /// not.
    #[test]
    fn a_previewed_column_is_as_wide_as_its_preview() {
        let record = |fields: Vec<(&str, Value)>| {
            let fields = fields
                .into_iter()
                .map(|(name, value)| (Arc::from(name), value))
                .collect();
            Value::Record(Arc::new(Record::new(fields)))
        };
        let text = |text: &str| Value::Str(Arc::from(text));
        let rue = record(vec![
            ("name", text("Rue")),
            ("tier", text("gold")),
            ("since", text("2021")),
        ]);
        let rows = [Row {
            value: record(vec![("c", rue)]),
            origin: None,
            depth: None,
            parent: None,
            elements: Vec::new(),
            matches: Vec::new(),
            behind: None,
        }];
        let columns = shape::header_columns(&[vec![Arc::from("c")]]);

        assert_eq!(
            [true, false].map(|previews| column_widths(&columns, &rows, &[], &[None], previews)),
            [vec![30], vec![3]],
        );
    }

    /// The drop sets the job's flag and cancels the token its DuckDB reads run
    /// under.
    #[test]
    fn dropping_a_pending_run_cancels_its_job() {
        let scheduler = Arc::new(TestScheduler::new());
        scheduler.hold_blocking();
        let job = job(SALES, SourceFormat::Csv, "");
        let reads = job.sources.cancel.clone();
        let pending = PendingRun::start(&scheduler.executor(), job, &Arc::new(Notify::new()));
        let cancel = Arc::clone(&pending.cancel);
        let flags = || (cancel.load(Ordering::Relaxed), reads.is_cancelled());
        let before = flags();

        drop(pending);

        assert_eq!((before, flags()), ((false, false), (true, true)));
    }

    /// A catalog of sources rooted at `/w` that attach `databases` through
    /// `duck`, each database's file standing in the file system.
    fn attaching(duck: Arc<dyn DuckHost>, databases: &[&str]) -> TableCatalog {
        let fs = FakeFs::new();
        for path in databases {
            fs.insert_file(path, "");
        }
        TableCatalog {
            implied: Some(Arc::new(DocRelation(csv(SALES)))),
            own: None,
            sources: Sources {
                root: PathBuf::from("/w"),
                fs: Arc::new(fs),
                duck,
                databases: databases.iter().map(PathBuf::from).collect(),
                ..sources()
            },
            docs: RefCell::default(),
            attached: RefCell::default(),
        }
    }

    /// A memory host whose database at each of `paths` holds the table
    /// `main.reps` of one row.
    fn seeded(paths: &[&str]) -> MemoryDuckHost {
        let duck = MemoryDuckHost::new();
        for path in paths {
            duck.seed(
                path,
                "CREATE TABLE reps (id VARCHAR); INSERT INTO reps VALUES ('ada')",
            )
            .expect("the database seeds");
        }
        duck
    }

    /// The name of the relation `catalog` resolves the name of `parts` to.
    fn resolved(catalog: &TableCatalog, parts: &[&str]) -> Result<String, SourceError> {
        let name: Vec<String> = parts.iter().map(|part| part.to_string()).collect();
        catalog
            .resolve(SourceName::Name(&name), &[])
            .map(|relation| relation.name().to_string())
    }

    /// A [`Counting`] host over the [`seeded`] databases `/w/a.duckdb` and
    /// `/w/b.duckdb`, which fails each open of the first when `locked`.
    fn counting(locked: bool) -> Arc<Counting> {
        Arc::new(Counting {
            memory: seeded(&["/w/a.duckdb", "/w/b.duckdb"]),
            fail: locked.then(|| DuckError::Open {
                path: PathBuf::from("/w/a.duckdb"),
                reason: "locked".to_string(),
            }),
            opens: AtomicUsize::new(0),
        })
    }

    /// A DuckDB host that counts its opens, failing each of the path that
    /// `fail` holds and opening the memory host's database otherwise.
    struct Counting {
        memory: MemoryDuckHost,
        fail: Option<DuckError>,
        opens: AtomicUsize,
    }

    impl DuckHost for Counting {
        fn open(&self, path: &Path, create: bool) -> Result<Arc<dyn Database>, DuckError> {
            self.opens.fetch_add(1, Ordering::Relaxed);
            match &self.fail {
                Some(error @ DuckError::Open { path: locked, .. }) if locked == path => {
                    Err(error.clone())
                },
                _ => self.memory.open(path, create),
            }
        }
    }

    /// Two attached databases that each hold the relation leave the name to
    /// neither, and the refusal lists each by the name a resolved one shows.
    /// A file in which the host finds no database is passed over.
    #[test]
    fn a_name_two_attached_databases_hold_is_ambiguous() {
        let duck = seeded(&["/w/a.duckdb", "/w/b.duckdb"]);
        let catalog = attaching(
            Arc::new(duck),
            &["/w/a.duckdb", "/w/b.duckdb", "/w/c.duckdb"],
        );

        assert_eq!(
            resolved(&catalog, &["main", "reps"]),
            Err(SourceError::Ambiguous(vec![
                "a.duckdb \u{203a} main.reps".to_string(),
                "b.duckdb \u{203a} main.reps".to_string(),
            ])),
        );
    }

    /// A run opens a database at its first dotted name and keeps it for the
    /// rest, and a database that fails to open fails each name that needs it.
    #[test]
    fn a_run_opens_each_database_once() {
        let found = [false, true].map(|locked| {
            let host = counting(locked);
            let catalog = attaching(host.clone(), &["/w/a.duckdb"]);
            let names = [["main", "reps"], ["main", "nope"]].map(|name| resolved(&catalog, &name));
            (names, host.opens.load(Ordering::Relaxed))
        });
        let failed = SourceError::Failed(LOCKED.to_string());

        assert_eq!(
            found,
            [
                (
                    [
                        Ok("a.duckdb \u{203a} main.reps".to_string()),
                        Err(SourceError::Unknown),
                    ],
                    1,
                ),
                ([Err(failed.clone()), Err(failed)], 2),
            ],
        );
    }

    /// An open buffer answers its name beside a locked database. The
    /// database's error answers a name nothing else holds, since whether the
    /// database holds it is unknown.
    #[test]
    fn a_failed_database_answers_only_names_nothing_else_holds() {
        let host = counting(true);
        let mut catalog = attaching(host.clone(), &["/w/a.duckdb"]);
        catalog.sources.buffers = vec![(PathBuf::from("/w/reps.csv"), Rope::from(SALES))];
        let reps = resolved(&catalog, &["reps"]);
        let opens = host.opens.load(Ordering::Relaxed);

        assert_eq!(
            (reps, opens, resolved(&catalog, &["sales"])),
            (
                Ok("reps.csv".to_string()),
                1,
                Err(SourceError::Failed(LOCKED.to_string())),
            ),
        );
    }

    /// A database that fails to attach hides no relation of the next one, nor
    /// that a buffer has the relation's name too.
    #[test]
    fn a_failed_database_leaves_the_others_reachable() {
        let mut catalog = attaching(counting(true), &["/w/a.duckdb", "/w/b.duckdb"]);
        let alone = resolved(&catalog, &["reps"]);
        catalog.sources.buffers = vec![(PathBuf::from("/w/reps.csv"), Rope::from(SALES))];

        assert_eq!(
            [alone, resolved(&catalog, &["reps"])],
            [
                Ok("b.duckdb \u{203a} main.reps".to_string()),
                Err(SourceError::Ambiguous(vec![
                    "reps.csv".to_string(),
                    "b.duckdb \u{203a} main.reps".to_string(),
                ])),
            ],
        );
    }

    /// An open buffer and its own file on disk are one candidate, also where
    /// the buffer was opened through a link to the file.
    #[test]
    fn a_buffer_and_its_listed_file_are_one_candidate() {
        let fs = FakeFs::new();
        fs.insert_file("/w/reps.csv", "id\n1\n");
        fs.insert_symlink("/links/reps.csv", "/w/reps.csv");
        let mut catalog = attaching(Arc::new(MemoryDuckHost::new()), &[]);
        catalog.sources.fs = Arc::new(fs);
        catalog.sources.files = Some(Arc::new(vec![PathBuf::from("/w/reps.csv")]));

        let found = ["/w/reps.csv", "/links/reps.csv"].map(|open| {
            catalog.sources.buffers = vec![(PathBuf::from(open), Rope::from("id\n1\n"))];
            resolved(&catalog, &["reps"])
        });

        assert_eq!(
            found,
            ["reps.csv", "/links/reps.csv"].map(|name| Ok(name.to_string())),
        );
    }

    /// With no list of the workspace's files at hand, one walk answers every
    /// bare name of a run.
    #[test]
    fn a_run_walks_the_workspace_once() {
        let fs = Arc::new(FakeFs::new());
        fs.insert_file("/w/reps.csv", "id\n1\n");
        fs.insert_file("/w/teams.csv", "id\n1\n");
        let mut catalog = attaching(Arc::new(MemoryDuckHost::new()), &[]);
        catalog.sources.fs = fs.clone();

        let found = ["reps", "teams"].map(|name| resolved(&catalog, &[name]));
        let root = Path::new("/w");
        let walks = fs
            .ops()
            .iter()
            .filter(|op| matches!(op, FakeFsOp::ListDir { path } if path == root))
            .count();

        assert_eq!(
            (found, walks),
            (
                ["reps.csv", "teams.csv"].map(|name| Ok(name.to_string())),
                1
            ),
        );
    }

    /// A listed file that has left the disk makes no name ambiguous and
    /// answers none.
    #[test]
    fn a_listed_file_that_is_gone_is_no_candidate() {
        let mut catalog = attaching(Arc::new(seeded(&["/w/a.duckdb"])), &["/w/a.duckdb"]);
        let listed = ["/w/reps.csv", "/w/sales.csv"].map(PathBuf::from);
        catalog.sources.files = Some(Arc::new(listed.to_vec()));

        assert_eq!(
            ["reps", "sales"].map(|name| resolved(&catalog, &[name])),
            [
                Ok("a.duckdb \u{203a} main.reps".to_string()),
                Err(SourceError::Unknown),
            ],
        );
    }

    /// A database attached under two paths, one of them a link to the other,
    /// holds each of its relations once.
    #[test]
    fn a_database_under_two_paths_is_one_candidate() {
        let paths = ["/w/stoat.duckdb", "/links/stoat.duckdb"];
        let fs = FakeFs::new();
        fs.insert_file(paths[0], "");
        fs.insert_symlink(paths[1], paths[0]);
        let mut catalog = attaching(Arc::new(seeded(&paths)), &paths);
        catalog.sources.fs = Arc::new(fs);
        let reps = Ok("stoat.duckdb \u{203a} main.reps".to_string());

        assert_eq!(
            [
                resolved(&catalog, &["reps"]),
                resolved(&catalog, &["main", "reps"]),
            ],
            [reps.clone(), reps],
        );
    }

    /// A relation of an attached database reads under the run's token, so it
    /// reads no row once the run is cancelled.
    #[test]
    fn a_relation_reads_under_the_runs_token() {
        let catalog = attaching(Arc::new(seeded(&["/w/a.duckdb"])), &["/w/a.duckdb"]);
        let name = ["main", "reps"].map(String::from);
        let relation = catalog
            .resolve(SourceName::Name(&name), &[])
            .expect("the relation resolves");
        let rows = || Arc::clone(&relation).scan().count();
        let before = rows();

        catalog.sources.cancel.cancel();

        assert_eq!((before, rows()), (1, 0));
    }

    /// The facts read a TSV's columns and its tab, a CSV's semicolon where its
    /// lines agree on one, a JSON object root as one object and a root array
    /// by its elements, one of them singular, a JSON file's errors by their
    /// count, NDJSON by its lines with their thousands grouped, a RON root
    /// struct with a name by the name and its fields, any other RON root as
    /// one object, a YAML file by its documents, and nothing before the first
    /// read.
    ///
    /// The format's dialect decides the errors. JSONC takes a trailing comma,
    /// JSON5 a leading dot too, and a JSON file with a modeline for JSON5
    /// reads as JSON5.
    #[test]
    fn status_facts_follow_the_format() {
        let grammar = data_yaml::grammar(&LanguageRegistry::deferred());
        let facts = |format, text: Option<&str>| {
            let mut table = unloaded("t", format);
            table.doc = text.map(|text| {
                let doc = read_doc("t", Arc::from(text), format, grammar.as_deref())
                    .expect("the text reads");
                (0, doc)
            });
            status(&table, false).facts
        };
        let lines = "{}\n".repeat(1200);

        assert_eq!(
            [
                facts(SourceFormat::Tsv, Some("a\tb\n1\t2\n")),
                facts(SourceFormat::Csv, Some("a;b\n1;2\n")),
                facts(SourceFormat::Json, Some("{\"a\": 1}")),
                facts(SourceFormat::Json, Some("[{}, {}]")),
                facts(SourceFormat::Json, Some("[{}]")),
                facts(SourceFormat::Json, Some("[1,]")),
                facts(SourceFormat::Jsonc, Some("[.5,]")),
                facts(SourceFormat::Json5, Some("[.5,]")),
                facts(SourceFormat::Json, Some("// mode: json5\n[.5,]")),
                facts(SourceFormat::Ndjson, Some(&lines)),
                facts(SourceFormat::Ron, Some("Theme(a: 1, b: 2)")),
                facts(SourceFormat::Ron, Some("Theme(a: 1")),
                facts(SourceFormat::Ron, Some("(a: 1)")),
                facts(SourceFormat::Yaml, Some("a: 1\n")),
                facts(SourceFormat::Yaml, Some("a: 1\n---\nb: 2\n")),
                facts(SourceFormat::Yaml, Some("[1, 2")),
                facts(SourceFormat::Csv, None),
            ],
            [
                "2 cols \u{b7} tab \u{b7} header row",
                "2 cols \u{b7} semicolon \u{b7} header row",
                "1 object",
                "array of 2 objects",
                "array of 1 object",
                "array of 1 object \u{b7} 1 error",
                "array of 1 object \u{b7} 1 error",
                "array of 1 object",
                "array of 1 object",
                "1,200 lines",
                "struct Theme \u{b7} 2 fields",
                "struct Theme \u{b7} 1 field \u{b7} 1 error",
                "1 object",
                "1 document",
                "2 documents",
                "1 document \u{b7} 1 error",
                "",
            ],
        );
    }

    /// A compressed source's kind adds gzip, a query frame's kind reads
    /// `query`, and the place counts the cursor's row from 1 and reads its
    /// column's name, or reads nothing with no rows, even beside columns.
    #[test]
    fn status_reads_the_kind_and_the_place() {
        let name = "sales.csv.gz".to_string();
        let mut table = unloaded(&name, SourceFormat::Csv);
        table.result.columns = shape::columns(&csv_rows(SALES));
        let empty = status(&table, true);
        table.result.rows = csv_rows(SALES);
        table.cursor = (1, 1);
        let raw = status(&table, false);
        table.frame = FrameKind::Query;
        let place = Some("2 / 2 \u{b7} qty".to_string());

        assert_eq!(
            [empty, raw, status(&table, true)],
            [
                TableStatus {
                    name: name.clone(),
                    kind: "raw csv \u{b7} gzip".to_string(),
                    facts: String::new(),
                    place: None,
                    frame: FrameKind::Raw,
                },
                TableStatus {
                    name: name.clone(),
                    kind: "raw csv".to_string(),
                    facts: String::new(),
                    place: place.clone(),
                    frame: FrameKind::Raw,
                },
                TableStatus {
                    name,
                    kind: "query".to_string(),
                    facts: String::new(),
                    place,
                    frame: FrameKind::Query,
                },
            ],
        );
    }

    /// Beside the rows of an earlier run the facts are the first line of why the
    /// source does not read. With no rows the grid shows that line, and an error of
    /// the query is no word on the source, so both leave the facts.
    #[test]
    fn status_reads_why_its_source_does_not_read_beside_kept_rows() {
        let reason = "main.v: Invalid Input Error: CSV Error on Line: 3\nOriginal Line: 1,\"";
        let facts = |code, span, rows: &str| {
            let mut table = doc_table("sales.csv", SourceFormat::Csv, SALES);
            table.result.rows = csv_rows(rows);
            table.result.diagnostics = vec![Diagnostic::new(code, span, reason)];
            status(&table, false).facts
        };
        let (nowhere, shape) = (Span::new(0, 0), "2 cols \u{b7} comma \u{b7} header row");

        assert_eq!(
            [
                facts(Code::Source, nowhere, SALES),
                facts(Code::Source, nowhere, "order_id,qty\n"),
                facts(Code::Source, Span::new(5, 9), SALES),
                facts(Code::Type, nowhere, SALES),
            ],
            [
                "main.v: Invalid Input Error: CSV Error on Line: 3",
                shape,
                shape,
                shape,
            ],
        );
    }

    /// A relation's facts read its columns, a table's rows, and its comment
    /// once a run reads it, and `no tables` once a run ends without one. Its
    /// place reads the cursor's column before its row, in a query frame too.
    #[test]
    fn status_of_a_relation_reads_its_facts_and_its_place() {
        let header = "order_id,date,region,product,qty,revenue,rep";
        let info = |kind, rows, columns: &str, comment: Option<&str>| RelationInfo {
            schema: "main".to_string(),
            name: "sales".to_string(),
            kind,
            rows,
            columns: columns
                .split(',')
                .map(|name| ColumnInfo {
                    name: name.to_string(),
                    type_text: "VARCHAR".to_string(),
                })
                .collect(),
            comment: comment.map(str::to_string),
        };
        let mut table = unloaded_relation(Some(RelationRef {
            schema: "main".to_string(),
            name: "sales".to_string(),
        }));
        let fresh = status(&table, false);

        let rows = csv_rows(&format!("{header}\n{}", "1,2,3,4,5,6,7\n".repeat(4)));
        table.result.columns = shape::columns(&rows);
        table.result.rows = rows;
        table.cursor = (3, 3);
        let comment = Some("imported from sales.csv");
        table.relation = Some(info(RelationKind::Table, Some(60), header, comment));
        let sales = status(&table, false);
        table.frame = FrameKind::Query;
        let derived = status(&table, false);

        table.frame = FrameKind::Duck;
        table.relation = Some(info(RelationKind::View, None, "order_id,qty", None));
        let view = status(&table, false);
        table.relation = None;
        table.result.rows.clear();
        let refusal = "stoat.duckdb holds no table or view";
        table.result.diagnostics = vec![Diagnostic::new(Code::Source, Span::new(0, 0), refusal)];

        let expected = |kind: &str, facts: &str, place: Option<&str>, frame| TableStatus {
            name: "main.sales".to_string(),
            kind: kind.to_string(),
            facts: facts.to_string(),
            place: place.map(str::to_string),
            frame,
        };
        let facts = "7 cols \u{b7} 60 rows \u{b7} imported from sales.csv";
        let place = Some("product \u{b7} row 4");
        assert_eq!(
            [fresh, sales, derived, view, status(&table, false)],
            [
                expected("duckdb", "", None, FrameKind::Duck),
                expected("duckdb table", facts, place, FrameKind::Duck),
                expected("query", facts, place, FrameKind::Query),
                expected("duckdb view", "2 cols", place, FrameKind::Duck),
                expected("duckdb", "no tables", None, FrameKind::Duck),
            ],
        );
    }

    /// A view that holds a catalog reads its database's file name as its kind
    /// outside a query frame. Its facts count the tables, a table its write
    /// made among them, the views, and the raw files, drop a count of zero, and
    /// read `empty` with nothing to count.
    #[test]
    fn status_of_a_catalog_view_reads_the_database_and_its_counts() {
        let info = |schema: &str, name: &str, kind| RelationInfo {
            schema: schema.to_string(),
            name: name.to_string(),
            kind,
            rows: None,
            columns: Vec::new(),
            comment: None,
        };
        let tables = [
            info("main", "reps", RelationKind::Table),
            info("main", "sales", RelationKind::Table),
        ];
        let mut all = tables.to_vec();
        all.push(info("main", "rev_by_rep", RelationKind::View));
        all.push(info("staging", "returns_raw", RelationKind::Table));

        let database = Path::new("/w/stoat.duckdb");
        let created = BTreeSet::from([RelationRef {
            schema: "main".to_string(),
            name: "reps".to_string(),
        }]);
        let mut table = unloaded_relation(None);
        let mut status_over = |relations: &[RelationInfo], files: &[&str], frame| {
            table.frame = frame;
            table.catalog = Some(Catalog {
                database: database.to_path_buf(),
                rows: catalog::rows_of(database, relations, &created),
                selected: 0,
                shown: true,
                panel_at: None,
                hints: Vec::new(),
                created: created.clone(),
                files: files.iter().map(PathBuf::from).collect(),
                join: None,
                join_report: None,
                counting: JoinCount::default(),
            });
            status(&table, false)
        };
        let expected = |kind: &str, facts: &str, frame| TableStatus {
            name: "main.sales".to_string(),
            kind: kind.to_string(),
            facts: facts.to_string(),
            place: None,
            frame,
        };
        let counts = "3 tables \u{b7} 1 view \u{b7} 1 raw file";

        assert_eq!(
            [
                status_over(&all, &["/w/returns.csv"], FrameKind::Duck),
                status_over(&all, &["/w/returns.csv"], FrameKind::Query),
                status_over(&tables, &[], FrameKind::Duck),
                status_over(&[], &[], FrameKind::Duck),
            ],
            [
                expected("stoat.duckdb", counts, FrameKind::Duck),
                expected("query", counts, FrameKind::Query),
                expected("stoat.duckdb", "2 tables", FrameKind::Duck),
                expected("stoat.duckdb", "empty", FrameKind::Duck),
            ],
        );
    }

    /// A run's time runs from its start to the pump that takes in its `Done`,
    /// and a run refused after it keeps that time beside the count it kept.
    #[test]
    fn a_refused_run_keeps_the_time_of_the_run_before() {
        let mut table = unloaded_relation(None);
        let (start, ms) = (Instant::now(), Duration::from_millis);
        table.result.summary = Some(Summary {
            rows: 10,
            scanned: 10,
            total: None,
            step_counts: Vec::new(),
            parents: None,
            notes: Vec::new(),
            into: None,
            output: None,
            write: None,
        });
        table.started = Some(start);
        table.settle_time(start + ms(3));
        let done = table.took;

        table.started = Some(start + ms(5));
        let refusal = Diagnostic::new(Code::Source, Span::new(0, 0), "no relation main.sales");
        table.result.diagnostics = vec![refusal];
        table.settle_time(start + ms(9));

        assert_eq!((done, table.took), (Some(ms(3)), Some(ms(3))));
    }

    /// A run that keeps no rows sends the columns its rows would have had
    /// before its end, the header through the query's steps, and a source with
    /// no header sends none. A nested path heads its Path Column.
    #[test]
    fn a_run_that_keeps_no_rows_sends_its_header() {
        let kept = "filter qty > 100\nselect {qty, n = qty}";
        let nested = "select {id, customer.tier, items, customer.name}";

        assert_eq!(
            [
                sent(job("order_id,qty\n", SourceFormat::Csv, ""), false),
                sent(job(SALES, SourceFormat::Csv, "filter qty > 100"), false),
                sent(job(SALES, SourceFormat::Csv, kept), false),
                sent(job("[]", SourceFormat::Json, ""), false),
                sent(job("[]", SourceFormat::Json, nested), false),
            ],
            [
                vec!["loaded 0", "planned raw", "header order_id qty", "done 0"],
                vec![
                    "loaded 2",
                    "planned raw",
                    "header order_id qty",
                    "steps 2",
                    "done 0",
                    "values qty 2",
                ],
                vec![
                    "loaded 2",
                    "planned raw",
                    "header qty n",
                    "steps 3",
                    "done 0",
                    "values qty 2",
                ],
                vec!["loaded 0", "planned raw", "header ", "done 0"],
                vec![
                    "loaded 0",
                    "planned raw",
                    "header id customer.tier customer.name items",
                    "steps 2",
                    "done 0",
                ],
            ],
        );
    }

    /// A run over a file that keeps no record sends its source and its steps ahead of its end,
    /// also one that streams the file. The `set` of another says itself that it writes nothing,
    /// and the records of a database's table are no records of a file.
    #[test]
    fn a_run_that_keeps_nothing_sends_its_steps() {
        let none = "filter region == \"none\"";
        let crm = "/w/crm.duckdb";
        let database = Job {
            input: JobInput::Database {
                path: PathBuf::from(crm),
                relation: Some(RelationRef {
                    schema: "main".to_string(),
                    name: "reps".to_string(),
                }),
            },
            sources: attaching(Arc::new(seeded(&[crm])), &[crm]).sources,
            ..job("", SourceFormat::Csv, "filter id == \"none\"")
        };
        let ends = |job: Job| {
            let mut sent = sent(job, false);
            sent.retain(|message| {
                ["steps", "done", "loaded"]
                    .iter()
                    .any(|kind| message.starts_with(kind))
            });
            sent
        };

        assert_eq!(
            [
                ends(job(SALES, SourceFormat::Csv, none)),
                ends(streamed_job(SALES, SourceFormat::Csv, none)),
                ends(job(
                    SALES,
                    SourceFormat::Csv,
                    &format!("{none} | set {{qty = 1}}")
                )),
                ends(database),
            ],
            [
                vec!["loaded 2", "steps 2", "done 0"],
                vec!["steps 2", "done 0", "loaded 2"],
                vec!["loaded 2", "done 0"],
                vec!["done 0"],
            ],
        );
    }

    /// The source counts the records it holds, and none where a step took values from inside
    /// them. Neither a query that keeps a record nor the blank one lists anything.
    #[test]
    fn a_report_counts_what_each_step_left() {
        assert_eq!(
            [
                "filter status == \"paid\" | filter customer.tier == \"none\" | take 5",
                "at items | filter qty > 100",
                "filter status == \"paid\"",
                "",
            ]
            .map(step_counts),
            [
                vec![Some(3), Some(2), Some(0)],
                vec![None, Some(6), Some(0)],
                Vec::new(),
                Vec::new(),
            ],
        );
    }

    /// The file behind a nested query holds three records, also where that query gave the steps
    /// two of them. Nothing counts those.
    #[test]
    fn a_nested_source_has_no_count() {
        assert_eq!(
            [
                "from \"orders.json\" | filter total > 100",
                "from (from \"orders.json\" | filter status == \"paid\") | filter total > 100",
                "let paid = (from \"orders.json\" | filter status == \"paid\")\n\
                 from paid | filter total > 100",
            ]
            .map(step_counts),
            [
                vec![Some(3), Some(0)],
                vec![None, Some(0)],
                vec![None, Some(0)],
            ],
        );
    }

    /// A run reads nothing through a `take 0`, so the steps ahead of it all count 0 and the
    /// counts say nothing of them. One inside a `group` has the steps ahead of that read whole.
    #[test]
    fn a_take_of_no_rows_sends_no_steps() {
        let sent = |query| sent(job(SALES, SourceFormat::Csv, query), false);

        assert_eq!(
            [
                sent("filter qty > 1\ntake 0"),
                sent("filter qty > 1\ntake 0\nsort {qty}"),
                sent("filter qty > 1\ngroup {qty} (take 0)"),
            ],
            [
                vec!["loaded 2", "planned raw", "header order_id qty", "done 0"],
                vec!["loaded 2", "planned raw", "header order_id qty", "done 0"],
                vec![
                    "loaded 2",
                    "planned query",
                    "header qty order_id",
                    "steps 3",
                    "done 0",
                ],
            ],
        );
    }

    /// A run ends before it counts the values that its empty filter looked among, so the table
    /// has its result by then. A path that no record holds has no values, and a run that streams
    /// its file counts none. Neither does a filter in front of an `aggregate`, whose one row says
    /// that nothing matched.
    #[test]
    fn an_empty_run_ends_before_its_values_land() {
        let over = |text, format, query| {
            let mut sent = sent(job(text, format, query), false);
            sent.split_off(sent.len() - 3)
        };
        let json = |query| over(ORDERS_JSON, SourceFormat::Json, query);
        let platinum = "filter status == \"paid\" | filter customer.tier == \"platinum\"";
        let mut streamed = sent(
            streamed_job(SALES, SourceFormat::Csv, "filter qty > 100"),
            false,
        );

        assert_eq!(
            [
                json(platinum),
                over(SALES, SourceFormat::Csv, "filter region == \"none\""),
                streamed.split_off(streamed.len() - 3),
                json(&format!("{platinum} | aggregate {{orders = count this}}")),
            ],
            [
                ["steps 3", "done 0", "values customer.tier 1"],
                ["header order_id qty", "steps 2", "done 0"],
                ["steps 2", "done 0", "loaded 2"],
                ["planned query", "rows 1", "done 1"],
            ],
        );
    }

    /// The values land on the report of the run that counted them, which the table has made by
    /// then.
    #[test]
    fn a_report_takes_in_the_values_of_its_run() {
        let values = |query| reported(query).values;

        assert_eq!(
            [
                "filter coupon == \"x\"",
                "from \"more.json\" | filter total > 1000 | take 3",
                "filter missing order_id",
                "filter status == \"paid\"",
            ]
            .map(values),
            [
                Some(ValueCounts {
                    path: "coupon".to_string(),
                    distinct: 2,
                    top: vec![("\"ERM10\"".to_string(), 1), ("null".to_string(), 1)],
                }),
                Some(ValueCounts {
                    path: "total".to_string(),
                    distinct: 3,
                    top: ["52.00", "\"59.00\"", "77.50"]
                        .map(|total| (total.to_string(), 1))
                        .to_vec(),
                }),
                None,
                None,
            ],
        );
    }

    /// A run whose `into` creates a file that exists ends in its summary with the
    /// refusal of that create and in no `Done`, behind the rows or the header it
    /// sends. One that streams its text reads the whole document after its end.
    #[test]
    fn a_create_over_an_existing_file_ends_its_run_refused() {
        let ends = |job: Job| sent(beside_big_csv(job), false).split_off(2);
        let over = |query| ends(job(SALES, SourceFormat::Csv, query));

        assert_eq!(
            [
                over("into \"big.csv\""),
                over("filter qty > 9 | into \"big.csv\""),
                ends(streamed_job(SALES, SourceFormat::Csv, "into \"big.csv\"")),
                over("into mode:replace \"big.csv\""),
                over("into \"new.csv\""),
            ],
            [
                vec!["rows 2", "unwritable 2 E-arg"],
                vec!["header order_id qty", "steps 3", "unwritable 0 E-arg"],
                vec!["rows 2", "unwritable 2 E-arg", "loaded 2"],
                vec!["rows 2", "done 2"],
                vec!["rows 2", "done 2"],
            ],
        );
    }

    /// A target that an `into` cannot write stands until another run ends, also while
    /// that run is out. The run that finds it has all its rows and no write to apply.
    #[test]
    fn an_unwritable_target_stands_until_another_run_ends() {
        let unwritable = || {
            let refusal = Diagnostic::new(Code::Arg, Span::new(0, 0), "out.csv exists");
            match done_writing(file_output(IntoMode::Create)) {
                TableMsg::Event(Event::Done(summary)) => TableMsg::Unwritable(summary, refusal),
                other => other,
            }
        };
        let rows = || TableMsg::Event(Event::Rows(csv_rows(SALES)));
        let after = |messages: Vec<TableMsg>| {
            let (mut table, tx) = fed();
            feed(&mut table, &tx, [unwritable()]);
            let (mut table, tx) = fed_over(table);
            feed(&mut table, &tx, messages);
            (
                table.unwritable_output().map(str::to_string),
                table.pending_output().is_some(),
                table.run_ended(),
            )
        };
        let refusal = Diagnostic::new(Code::Name, Span::new(0, 0), "no such field");

        let target = || Some("out.csv".to_string());
        assert_eq!(
            [
                after(Vec::new()),
                after(vec![rows()]),
                after(vec![rows(), unwritable()]),
                after(vec![rows(), done_writing(file_output(IntoMode::Create))]),
                after(vec![rows(), TableMsg::Event(Event::Error(refusal))]),
            ],
            [
                (target(), false, false),
                (target(), false, false),
                (target(), false, true),
                (None, true, true),
                (None, false, false),
            ],
        );
    }

    /// A streamed run whose `into` cannot write its target settles as any other does.
    /// Its time stands from its end. A seek and the facts wait for the whole document,
    /// which the job reads where the store does not.
    #[test]
    fn a_streamed_run_over_an_existing_target_adopts_its_document() {
        let job = streamed_job(SALES, SourceFormat::Csv, "into \"big.csv\"");
        let mut messages = received(beside_big_csv(job), false);
        let loaded = messages.pop().expect("the document");
        let (mut table, tx) = fed();
        let (start, ms) = (Instant::now(), Duration::from_millis);
        table.started = Some(start);
        table.seek = SALES.find("10242");
        let written = |table: &TableState| table.query_facts().and_then(|facts| facts.into);

        feed(&mut table, &tx, messages);
        table.settle_time(start + ms(3));
        let stored = table.stored_doc(SharedDoc::Parsed(csv(SALES)), (7, 0));
        let streamed = (table.land_seek(7), written(&table), stored.is_some());
        feed(&mut table, &tx, [loaded]);

        assert_eq!(
            (
                table.took,
                streamed,
                table.land_seek(7),
                table.cursor,
                written(&table),
            ),
            (Some(ms(3)), (false, None, true), true, (1, 0), Some(2)),
        );
    }

    /// A span past the text clamps to its end, and an empty span inside a line
    /// runs to the end of that line's text.
    #[test]
    fn query_spans_clamp_and_widen_to_the_line_end() {
        let text = Rope::from("take 2\nfilter qty\n");
        let spans = [(7, 13), (9, 9), (17, 17), (30, 40)]
            .map(|(start, end)| span_in(&text, Span::new(start, end)));

        assert_eq!(spans, [(7, 13), (9, 17), (17, 17), (18, 18)]);
    }

    #[test]
    fn a_query_warning_keeps_its_severity() {
        let mut table = unloaded("sales.csv", SourceFormat::Csv);
        let query = TextBuffer::with_text(BufferId::new(2), "at **.qty");
        let warning = Diagnostic::new(Code::DescentScan, Span::new(0, 6), "every level is read");
        publish(&mut table, &query.snapshot, &[warning]);
        let severities: Vec<_> = table
            .diagnostics
            .get(Path::new(QUERY_DIAGNOSTICS_PATH))
            .iter()
            .map(|diagnostic| diagnostic.severity)
            .collect();

        assert_eq!(severities, [Some(DiagnosticSeverity::WARNING)]);
    }

    /// A count gives the source's total beside it when the two differ, groups
    /// its thousands, counts one in the singular, reads records for JSON, and
    /// lists each note but that of a missing path.
    #[test]
    fn counts_read_their_rows_and_notes() {
        let counted = |format, rows, total, notes: Vec<Note>| {
            let mut table = unloaded("t", format);
            table.result.summary = Some(Summary {
                rows,
                scanned: rows,
                total,
                step_counts: Vec::new(),
                parents: None,
                notes,
                into: None,
                output: None,
                write: None,
            });
            count_text(&table)
        };
        let skip = Note {
            step: Span::new(0, 6),
            kind: RunNoteKind::Skipped,
            text: "skipped: qty is a string".into(),
            count: 1,
            origins: Vec::new(),
            fix: None,
        };
        let missing = Note {
            kind: RunNoteKind::MissingNull,
            text: "coupon is missing".into(),
            ..skip.clone()
        };

        assert_eq!(
            [
                count_text(&unloaded("t", SourceFormat::Csv)),
                counted(SourceFormat::Csv, 3, Some(10), Vec::new()),
                counted(SourceFormat::Csv, 10, Some(10), Vec::new()),
                counted(SourceFormat::Ndjson, 1, None, Vec::new()),
                counted(
                    SourceFormat::Json,
                    12_000,
                    Some(60_000),
                    vec![missing, skip]
                ),
            ],
            [
                (String::new(), Vec::new()),
                ("3 of 10 rows".to_string(), Vec::new()),
                ("10 rows".to_string(), Vec::new()),
                ("1 record".to_string(), Vec::new()),
                (
                    "12,000 of 60,000 records".to_string(),
                    vec![" \u{b7} 1 skipped: qty is a string".to_string()]
                ),
            ],
        );
    }

    /// A count reads documents for a YAML file, a struct for a RON struct with
    /// a name, records for any other RON root, a tuple variant's among them,
    /// and for a JSON dialect, and rows for a csv.
    #[test]
    fn the_count_names_documents_structs_and_records() {
        let count = |name, format, text, rows, total| {
            let mut table = doc_table(name, format, text);
            table.result.summary = Some(Summary {
                rows,
                scanned: rows,
                total,
                step_counts: Vec::new(),
                parents: None,
                notes: Vec::new(),
                into: None,
                output: None,
                write: None,
            });
            count_text(&table).0
        };
        let stream = "a: 1\n---\nb: 2\n";

        assert_eq!(
            [
                count("ci.yaml", SourceFormat::Yaml, stream, 2, None),
                count("ci.yaml", SourceFormat::Yaml, stream, 1, Some(2)),
                count("theme.ron", SourceFormat::Ron, "Theme(a: 1)", 1, None),
                count("list.ron", SourceFormat::Ron, "[1, 2]", 1, None),
                count("shadow.ron", SourceFormat::Ron, "Drop(14, 32)", 1, None),
                count("settings.jsonc", SourceFormat::Jsonc, "{\"a\": 1}", 1, None),
                count("sales.csv", SourceFormat::Csv, "a\n1\n", 3, Some(10)),
            ],
            [
                "2 documents",
                "1 of 2 documents",
                "1 struct",
                "1 record",
                "1 record",
                "1 record",
                "3 of 10 rows",
            ],
        );
    }

    /// The Capability Strip reads the boards' five words, `group` third, and
    /// lights every one but `edit`, which it lights for an editable table.
    #[test]
    fn the_capability_strip_reads_group() {
        let strip = |edit| {
            [
                ("sort", true),
                ("filter", true),
                ("group", true),
                ("join", true),
                ("edit", edit),
            ]
        };

        assert_eq!(
            [capabilities(false), capabilities(true)],
            [strip(false), strip(true)],
        );
    }

    /// The YAML grammar and the values of `list`, a list in `format`.
    fn listed(format: Format, list: &str) -> (Option<Arc<Language>>, Vec<NodeRef>) {
        let yaml = data_yaml::grammar(&LanguageRegistry::deferred());
        let doc = read_values("cell", list.into(), format, yaml.as_deref()).expect("a list");
        (yaml, doc.root().children())
    }

    /// Checks what [`spelled`] gives over the values of `list`, a list in `format`. Each
    /// of `cases` holds the place of a value there, a typed text, and what goes into the
    /// file for it.
    fn assert_spelled<const N: usize>(format: Format, list: &str, cases: [(usize, &str, &str); N]) {
        let (yaml, values) = listed(format, list);
        let spell = |at: usize, typed: &str| spelled(typed, &values[at], yaml.as_deref());
        assert_eq!(
            cases.map(|(at, typed, _)| (typed, spell(at, typed))),
            cases.map(|(_, typed, text)| (typed, text.to_string())),
        );
    }

    /// Over a string a text is one whatever it reads as. Over a number a scalar of
    /// JSON goes in as typed, and any other text as a string.
    #[test]
    fn a_typed_cell_is_spelled_by_its_kind() {
        let (string, number) = (0, 1);
        assert_spelled(
            Format::Json(Dialect::Json),
            "[\"mug\", 2]",
            [
                (string, "lamp", "\"lamp\""),
                (string, "9", "\"9\""),
                (string, " 9 ", "\" 9 \""),
                (number, "9", "9"),
                (number, "null", "null"),
                (number, "lamp", "\"lamp\""),
                (string, "say \"hi\"", "\"say \\\"hi\\\"\""),
                (number, "+5", "\"+5\""),
                (number, "9 // x", "\"9 // x\""),
                (number, "'lamp'", "\"'lamp'\""),
                (number, " \"lamp\" ", "\"lamp\""),
                (number, "[9]", "\"[9]\""),
                (number, "", "\"\""),
            ],
        );
    }

    /// A text that the file's format reads as a value goes in as typed, and one that
    /// JSON alone does as the format spells it. A plain word is a string in YAML too,
    /// so it goes in quotes there as in the other formats.
    #[test]
    fn a_typed_value_is_read_in_the_format_of_its_file() {
        assert_spelled(
            Format::Json(Dialect::Json5),
            "['mug', 2]",
            [
                (1, "+6", "+6"),
                (1, "0x1F", "0x1F"),
                (1, "'lamp'", "'lamp'"),
                (1, "lamp", "\"lamp\""),
            ],
        );
        assert_spelled(
            Format::Ron,
            "['b', 2u8]",
            [
                (0, "c", "'c'"),
                (0, "cc", "\"cc\""),
                (1, "3u8", "3u8"),
                (1, "null", "None"),
                (1, "Up", "\"Up\""),
                (1, "Some(3)", "\"Some(3)\""),
            ],
        );
        assert_spelled(
            Format::Yaml,
            "[mug, 7]",
            [
                (0, "yes", "\"yes\""),
                (1, "0x2F", "0x2F"),
                (1, "~", "~"),
                (1, "'lamp'", "'lamp'"),
                (1, "lamp, mug", "\"lamp, mug\""),
                (1, "2026-11-01", "\"2026-11-01\""),
                (1, "9 # x", "\"9 # x\""),
                (1, "*a", "\"*a\""),
                (1, "&a", "\"&a\""),
                (1, "!t", "\"!t\""),
                (1, "", "\"\""),
            ],
        );
    }

    /// Checks the text that a cell editor starts from over each value of a list in
    /// `format`, which `cases` holds beside the value's text.
    fn assert_seeds<const N: usize>(format: Format, cases: [(&str, Option<&str>); N]) {
        let list = format!("[{}]", cases.map(|(text, _)| text).join(", "));
        let (_, values) = listed(format, &list);
        let seeds: Vec<Option<String>> = values.iter().map(value_seed).collect();
        assert_eq!(seeds, cases.map(|(_, seed)| seed.map(str::to_string)));
    }

    /// The editor over a string starts from its content, and over any other scalar from
    /// its text, which leaves out a YAML anchor or tag. A list, a record, a tagged value
    /// of a RON file, and what a YAML alias stands for take no edit.
    #[test]
    fn a_cell_editor_starts_from_the_values_text() {
        assert_seeds(
            Format::Json(Dialect::Json5),
            [
                ("'it\\'s'", Some("it's")),
                ("0x1F", Some("0x1F")),
                ("[1]", None),
                ("{a: 1}", None),
            ],
        );
        assert_seeds(
            Format::Ron,
            [
                ("'b'", Some("b")),
                ("2u8", Some("2u8")),
                ("None", Some("None")),
                ("Some(3)", None),
                ("Up", None),
                ("(1, 2)", None),
            ],
        );
        assert_seeds(
            Format::Yaml,
            [
                ("&a 'x y'", Some("x y")),
                ("&b 0x1F", Some("0x1F")),
                ("!t 3", Some("3")),
                ("~", Some("~")),
                ("&c", Some("")),
                ("*a", None),
                ("{a: 1}", None),
            ],
        );
    }

    /// A query frame's label counts the rows once the run ends, in the singular
    /// for one and with its thousands grouped, and a raw frame's label reads
    /// the source, ending `read only` unless the table is editable.
    #[test]
    fn a_query_frame_label_counts_its_rows_once_the_run_ends() {
        let labelled = |frame, rows: Option<u64>, editable| {
            let mut table = unloaded("sales.csv", SourceFormat::Csv);
            table.frame = frame;
            table.result.summary = rows.map(|rows| Summary {
                rows,
                scanned: rows,
                total: None,
                step_counts: Vec::new(),
                parents: None,
                notes: Vec::new(),
                into: None,
                output: None,
                write: None,
            });
            frame_label(&table, false, editable)
        };

        assert_eq!(
            [
                labelled(FrameKind::Query, None, false),
                labelled(FrameKind::Query, Some(1), false),
                labelled(FrameKind::Query, Some(12_000), false),
                labelled(FrameKind::Raw, Some(2), false),
                labelled(FrameKind::Raw, Some(2), true),
            ],
            [
                "query \u{b7} read only",
                "query \u{b7} 1 row \u{b7} read only",
                "query \u{b7} 12,000 rows \u{b7} read only",
                "sales.csv \u{b7} raw \u{b7} in memory \u{b7} read only",
                "sales.csv \u{b7} raw \u{b7} in memory",
            ],
        );
    }

    /// A relation's table starts in its own frame, whose label names the
    /// database file and the relation, or the file alone with no relation,
    /// and whose query corner names duckdb.
    #[test]
    fn a_relation_frame_labels_the_database_and_the_relation() {
        let sales = RelationRef {
            schema: "main".to_string(),
            name: "sales".to_string(),
        };
        let labels = [Some(sales), None].map(|relation| {
            let table = unloaded_relation(relation);
            [
                frame_label(&table, false, false),
                query_label(table.frame).to_string(),
            ]
        });

        assert_eq!(
            labels,
            [
                [
                    "duckdb \u{b7} stoat.duckdb \u{203a} main.sales",
                    "query \u{b7} Kit \u{b7} duckdb",
                ],
                [
                    "duckdb \u{b7} stoat.duckdb",
                    "query \u{b7} Kit \u{b7} duckdb"
                ],
            ],
        );
    }

    /// A relation an apply made ends its label in the time of the apply, and
    /// one the view opened otherwise reads the relation alone.
    #[test]
    fn a_created_relation_labels_its_time() {
        let label = |created| {
            let mut table = unloaded_relation(Some(RelationRef {
                schema: "main".to_string(),
                name: "rev".to_string(),
            }));
            table.created = created;
            frame_label(&table, false, false)
        };

        assert_eq!(
            [
                label(Some(UNIX_EPOCH + Duration::from_secs(45_660))),
                label(None),
            ],
            [
                "duckdb \u{b7} stoat.duckdb \u{203a} main.rev \u{b7} created 12:41 UTC",
                "duckdb \u{b7} stoat.duckdb \u{203a} main.rev",
            ],
        );
    }

    /// The chip strip takes the row under the query once a pane has room for both
    /// over the body's three rows, and ahead of the query's second line.
    #[test]
    fn the_strip_takes_a_row_after_the_querys_first() {
        let rows = |height, lines| {
            let regions = regions(Rect::new(0, 0, 40, height), 10, lines, false);
            let (query, chips) = (regions.query.height, regions.chips.height);
            (query, chips, regions.chips.y, regions.header.y)
        };

        assert_eq!(
            [rows(7, 1), rows(8, 1), rows(8, 2), rows(9, 2)],
            [(1, 0, 2, 2), (1, 1, 2, 3), (1, 1, 2, 3), (2, 1, 3, 4)],
        );
    }

    /// A pixel table's frame stands at the board's margins inside its Island, and
    /// each region starts where the one above it and its rule end.
    #[test]
    fn a_box_stacks_the_board_heights() {
        let look = TableBox::of(M1, Rect::new(1, 2, 158, 46), [4, 1, 12, 1], 1, false);

        assert_eq!(
            (
                look.frame,
                [
                    look.query_top(),
                    look.strip_top(),
                    look.header_top(),
                    look.body_top(),
                    look.row_top(1),
                ],
                (look.query_lines, look.body_rows, look.columns()),
            ),
            ([5, 4, 1412, 830], [5, 32, 57, 78, 96], (1, 41, 156)),
        );
    }

    /// A row's lead ends at the frame's inner right, and at the area's right in
    /// a box that stands past the area.
    #[test]
    fn a_lead_ends_inside_the_frame_and_the_area() {
        let area = Rect::new(1, 2, 80, 20);
        let head = |right| {
            let look = TableBox::hosted(M1, area, [1, right, 1, 1], 1, false, 0, false);
            (look.inner()[2], look.lead_limit())
        };
        let view = TableBox::of(M1, area, [4, 1, 12, 1], 1, false);

        assert_eq!(
            [(view.inner()[2], view.lead_limit()), head(-9), head(1)],
            [(708, 1269), (711, 1264), (721, 1280)],
        );
    }

    /// A hosted query's head stands at the area's top with no border, from the
    /// Island's left side or the area's left to the Island's right side, and
    /// stacks its padded lines, a rule, and a 26 px chip row, 18N + 40 px in
    /// all for one to eight lines.
    #[test]
    fn a_hosted_head_stacks_its_lines_over_a_taller_chip_row() {
        let head = |reach, lines| {
            let area = Rect::new(1, 2, 80, 20);
            let look = TableBox::hosted(M1, area, reach, lines, false, 0, false);
            let strip = (look.strip_top(), look.strip_px());
            (
                look.frame,
                look.inner() == look.frame,
                strip,
                look.query_lines,
            )
        };

        assert_eq!(
            [
                head([1, 1, 1, 1], 1),
                head([0, 1, 0, -4], 3),
                head([1; 4], 0),
                head([1; 4], 12),
            ],
            [
                ([0, 0, 721, 58], true, (27, 26), 1),
                ([4, 0, 717, 94], true, (63, 26), 3),
                ([0, 0, 721, 58], true, (27, 26), 1),
                ([0, 0, 721, 184], true, (153, 26), 8),
            ],
        );
        assert_eq!(
            [0, 1, 3, 8, 9].map(|lines| head_height(lines, false, 0, false)),
            [58, 58, 94, 184, 184],
        );
    }

    /// A head with a note keeps a 28 px row inside the query box under its lines,
    /// with its line 4 px into the row, so the box's rule and the chip row stand
    /// 28 px lower.
    #[test]
    fn a_noted_head_keeps_a_row_under_its_lines() {
        let head = |lines, noted| {
            let area = Rect::new(1, 2, 80, 20);
            let look = TableBox::hosted(M1, area, [1; 4], lines, noted, 0, false);
            let height = head_height(lines, noted, 0, false);
            (look.frame[3], height, look.strip_top(), look.note_line())
        };

        assert_eq!(
            [head(1, false), head(1, true), head(3, true)],
            [
                (58, 58, 27, None),
                (86, 86, 55, Some(26)),
                (122, 122, 91, Some(62))
            ],
        );
    }

    /// The block of a head's message stands between the chip row's rule and the pad
    /// over the text, so the head is as much taller and nothing above the block
    /// moves.
    #[test]
    fn a_head_keeps_its_message_under_the_chip_row() {
        let head = |metrics, noted, message| {
            let area = Rect::new(1, 2, 80, 20);
            let look = TableBox::hosted(metrics, area, [1; 4], 1, noted, message, false);
            (look.frame[3], look.strip_top(), look.message_top())
        };

        assert_eq!(
            [
                head(M1, false, 0),
                head(M1, false, 32),
                head(M1, true, 32),
                head(M2, false, 32),
            ],
            [(58, 27, 54), (90, 27, 54), (118, 55, 82), (180, 54, 108)],
        );
    }

    /// The chip row of a head that scans is 4 px taller, with its pieces 10 px
    /// apart, and all under the row stands as much lower. A table view's strip
    /// keeps its own height and gap.
    #[test]
    fn a_head_that_scans_has_a_30_px_chip_row() {
        let area = Rect::new(1, 2, 80, 20);
        let head = |message, scans| {
            let look = TableBox::hosted(M1, area, [1; 4], 1, false, message, scans);
            (
                (look.frame[3], head_height(1, false, message, scans)),
                (look.strip_px(), look.strip_gap_px()),
                look.header_top(),
            )
        };
        let view = TableBox::of(M1, area, [1; 4], 1, false);

        assert_eq!(
            [head(0, true), head(0, false), head(32, true)],
            [
                ((62, 62), (30, 10), 58),
                ((58, 58), (26, 6), 54),
                ((94, 94), (30, 10), 58),
            ],
        );
        assert_eq!((view.strip_px(), view.strip_gap_px()), (24, 6));
    }

    /// A row of a hosted head belongs to the query's lines or to the chip row
    /// where its middle stands on them, so the note's row, the rules, the block of a
    /// message, and the pad over the text belong to neither.
    #[test]
    fn a_hosted_head_reads_its_rows_by_their_middles() {
        let rows = |lines, noted, message| {
            let area = Rect::new(1, 2, 80, 20);
            TableBox::hosted(M1, area, [1; 4], lines, noted, message, false).head_rows()
        };
        let place = |query, chips| HeadRows { query, chips };

        assert_eq!(
            [
                rows(1, false, 0),
                rows(1, true, 0),
                rows(3, false, 0),
                rows(1, false, 32),
            ],
            [
                place(2..3, 3..5),
                place(2..3, 5..6),
                place(2..5, 5..7),
                place(2..3, 3..5),
            ],
        );
    }

    /// A press on a hosted head lands on the query's lines anywhere across
    /// them, and on the chip row only on a close mark, in cells and in pixels
    /// alike. In pixels the middle of the pressed cell stands for the pointer.
    #[test]
    fn a_press_on_a_hosted_head_lands_on_a_line_or_a_close_mark() {
        let mut cells = unloaded("sales.csv", SourceFormat::Csv);
        cells.strip_hits = vec![
            (StripHit::CloseChip(1), 20, 21),
            (StripHit::Layout(TableLayout::Grid), 30, 40),
        ];
        let cell_rows = HeadRows {
            query: 0..2,
            chips: 2..3,
        };
        let cell = |x, y| cells.head_hit(&cell_rows, x, y);
        let mut px = unloaded("sales.csv", SourceFormat::Csv);
        let area = Rect::new(1, 2, 80, 20);
        let look = TableBox::hosted(M1, area, [1; 4], 1, false, 0, false);
        px.pixel_box = Some(look);
        px.strip_hits = vec![(StripHit::CloseChip(0), 100, 117)];
        let px_rows = look.head_rows();
        let px = |x, y| px.head_hit(&px_rows, x, y);
        let close = |index| Some(HeadHit::Close(index));

        assert_eq!(
            [
                cell(5, 1),
                cell(20, 2),
                cell(21, 2),
                cell(35, 2),
                cell(20, 3),
                px(40, 2),
                px(12, 3),
                px(13, 4),
                px(14, 3),
                px(12, 5),
            ],
            [
                Some(HeadHit::Query),
                close(1),
                None,
                None,
                None,
                Some(HeadHit::Query),
                close(0),
                close(0),
                None,
                None,
            ],
        );
    }

    /// A pane too short for three body rows under the query's lines takes lines
    /// from the Query Editor first, down to one, and the body keeps what is left.
    #[test]
    fn a_short_pane_gives_up_query_lines_before_body_rows() {
        let fit = |height, lines| {
            let look = TableBox::of(M1, Rect::new(0, 0, 40, height), [0; 4], lines, false);
            (look.query_lines, look.body_rows)
        };

        assert_eq!(
            [fit(12, 8), fit(12, 4), fit(12, 0), fit(40, 20), fit(4, 3)],
            [(5, 3), (4, 4), (1, 7), (8, 28), (1, 0)],
        );
    }

    /// A join box takes the three rows over the frame's bottom border from the
    /// body, and a pane too short for the box and three body rows lowers the
    /// query's rows and drops the chip strip first.
    #[test]
    fn a_join_box_takes_three_rows_from_the_body() {
        let rows = |height, lines, join| {
            let regions = regions(Rect::new(0, 0, 40, height), 10, lines, join);
            let (query, chips, body) = (regions.query, regions.chips, regions.body);
            (query.height, chips.height, body.y, body.height)
        };

        assert_eq!(
            [
                rows(12, 1, false),
                rows(12, 1, true),
                rows(10, 3, false),
                rows(10, 3, true),
            ],
            [(1, 1, 4, 7), (1, 1, 4, 4), (3, 1, 6, 3), (1, 0, 3, 3)],
        );
    }

    /// A pixel join box takes its three 15 px lines, the 3 px between them,
    /// its 4 px pads, its 1 px ring, and its 6 px margin from the body, 67 px
    /// at the scale 1.
    #[test]
    fn a_pixel_join_box_takes_its_height_from_the_body() {
        let fit = |join| {
            let look = TableBox::of(M1, Rect::new(0, 0, 40, 24), [0; 4], 1, join);
            (look.join_height, look.body_rows)
        };

        assert_eq!([fit(false), fit(true)], [(0, 19), (67, 15)]);
    }

    /// Each row of a pixel table's scratch grid draws at its region's top, its
    /// text centered in a box taller than a line. A pane with room for one body
    /// row still places its query line and its chip strip.
    #[test]
    fn scratch_rows_draw_at_their_regions_tops() {
        let placed = |height, lines| {
            let look = TableBox::of(M1, Rect::new(0, 0, 40, height), [0; 4], lines, false);
            look.placed_rows(look.scratch(10))
                .map(|placed| {
                    [
                        u32::from(placed.row),
                        placed.top,
                        placed.height,
                        placed.line,
                    ]
                })
                .collect::<Vec<_>>()
        };
        let body =
            |rows: u32| (0..rows).map(|shown| [5 + shown, 100 + 18 * shown, 18, 100 + 18 * shown]);

        assert_eq!(
            (placed(12, 2), placed(6, 1)),
            (
                [
                    [1, 13, 18, 13],
                    [2, 31, 18, 31],
                    [3, 54, 24, 57],
                    [4, 79, 20, 80]
                ]
                .into_iter()
                .chain(body(6))
                .collect(),
                vec![
                    [1, 13, 18, 13],
                    [2, 36, 24, 39],
                    [3, 61, 20, 62],
                    [4, 82, 18, 82]
                ],
            ),
        );
    }

    /// A column's header reserves two cells for each mark the chips put after its
    /// name, one for its filters however many there are and one for its sort.
    #[test]
    fn marks_widen_their_columns() {
        let rows = csv_rows(SALES);
        let columns = shape::columns(&rows);
        let text = "filter qty > 1 && qty < 9\nsort {-qty, order_id}";
        let chips = chip::chips(text, &parser::parse(text).node, Layout::Text);
        let marks: Vec<_> = columns
            .iter()
            .map(|column| header_marks(&chips, &column.name))
            .collect();

        assert_eq!(
            (
                marks,
                column_widths(&columns, &rows, &chips, &[None, None], false)
            ),
            (
                vec![
                    HeaderMarks {
                        filtered: false,
                        sorted: Some('\u{25b2}'),
                    },
                    HeaderMarks {
                        filtered: true,
                        sorted: Some('\u{25bc}'),
                    },
                ],
                vec![10, 7],
            ),
        );
    }

    /// A chip on a path inside a column marks the column the path runs
    /// through, and a column whose name only starts the path's first name
    /// takes no mark. The key after a column's can put it in backticks, as
    /// `lower` does `text`, and a flat key that holds a `.` is another column.
    #[test]
    fn a_chip_on_a_path_marks_the_column_it_runs_through() {
        let text = "filter customer.tier == \"gold\" | sort {-meta.total} \
                    | filter customer_id == 1 && `text`.lower == \"a\" && `a.b` == 1";
        let chips = chip::chips(text, &parser::parse(text).node, Layout::Text);
        let marks = |filtered, sorted| HeaderMarks { filtered, sorted };

        assert_eq!(
            [
                "customer",
                "meta",
                "customer_id",
                "cust",
                "text",
                "`a.b`",
                "a.b"
            ]
            .map(|name| header_marks(&chips, name)),
            [
                marks(true, None),
                marks(false, Some('\u{25bc}')),
                marks(true, None),
                marks(false, None),
                marks(true, None),
                marks(true, None),
                marks(false, None),
            ],
        );
    }

    /// A JSON table over `text` that read it and ran no query, its rows and
    /// columns the records', with its tree walked.
    fn json_table(text: &str) -> TableState {
        doc_table("orders.json", SourceFormat::Json, text)
    }

    /// A table over `text`, the file `name` in `format`, that read it and ran
    /// no query, its rows and columns the records', with its tree walked.
    fn doc_table(name: &str, format: SourceFormat, text: &str) -> TableState {
        let grammar = match format {
            SourceFormat::Yaml => data_yaml::grammar(&LanguageRegistry::deferred()),
            _ => None,
        };
        let mut table = unloaded(name, format);
        let doc =
            read_doc(name, Arc::from(text), format, grammar.as_deref()).expect("the text reads");
        table.result.rows = Arc::new(DocRelation(Arc::clone(&doc))).scan().collect();
        table.result.columns = shape::columns(&table.result.rows);
        table.doc = Some((0, doc));
        table.refresh_tree();
        table
    }

    /// Under the tree layout the cursor steps through the tree's rows, a step
    /// of columns does nothing, it stops at either end, and the view keeps it
    /// shown. The place reads the cursor row's path.
    ///
    /// A body of four rows shows three of the tree's rows under its root row,
    /// so the last of the 20 rows scrolls the view to row 17.
    #[test]
    fn the_tree_cursor_steps_its_rows_and_the_place_reads_its_path() {
        let mut table = json_table(ORDERS_JSON);
        table.fit_rows(4);
        let mut seen = Vec::new();
        let mut note = |table: &TableState| {
            let place = status(table, false).place;
            seen.push((table.tree_cursor, table.tree_scroll, place));
        };
        table.move_cursor(2, 5);
        note(&table);
        table.cursor_to(None, Some(3));
        note(&table);
        table.cursor_to(Some(usize::MAX), None);
        note(&table);
        table.move_cursor(-100, 0);
        note(&table);
        table.fit_rows(30);
        table.cursor_to(Some(usize::MAX), None);
        table.fit_rows(4);
        note(&table);

        let place = |path: &str| Some(path.to_string());
        assert_eq!(
            seen,
            [
                (2, 0, place("$[0].status")),
                (2, 0, place("$[0].status")),
                (19, 17, place("$[2].total")),
                (0, 0, place("$[0]")),
                (19, 17, place("$[2].total")),
            ],
        );
    }

    /// Each tree row's cursor node is the node its row shows, a closed
    /// sibling before an open one included, down to the fields of a record
    /// inside a list.
    #[test]
    fn the_tree_s_cursor_node_is_the_node_of_its_row() {
        let mut table =
            json_table(r#"[{"id": 1, "items": [{"sku": "mug"}, {"sku": "tee", "qty": 1}]}]"#);
        table.tree_expanded = ["[0].items", "[0].items[1]"].map(String::from).into();
        table.refresh_tree();

        let nodes: Vec<Option<String>> = (0..table.tree.len())
            .map(|row| {
                table.tree_cursor = row;
                table.cursor_node().map(|node| node.path())
            })
            .collect();
        assert_eq!(
            nodes,
            [
                "$[0]",
                "$[0].id",
                "$[0].items",
                "$[0].items[0]",
                "$[0].items[1]",
                "$[0].items[1].sku",
                "$[0].items[1].qty",
            ]
            .map(|path| Some(path.to_string())),
        );
    }

    /// A tree row of a value a step computed takes the node of the nearest
    /// row above it that a document read, and a computed record's own row
    /// takes its result row's record.
    #[test]
    fn a_computed_tree_row_takes_the_node_above_it() {
        let mut table = json_table(r#"[{"id": 1}]"#);
        let record = table.result.rows[0].origin.clone().expect("a read record");
        let id = record.child("id").expect("an id");
        table.result.rows[0].value = Value::Record(Arc::new(Record::new(vec![
            (Arc::from("id"), Value::Node(id)),
            (Arc::from("total"), Value::Int(3)),
        ])));
        table.refresh_tree();

        let nodes: Vec<Option<String>> = (0..table.tree.len())
            .map(|row| {
                table.tree_cursor = row;
                table.cursor_node().map(|node| node.path())
            })
            .collect();
        assert_eq!(
            nodes,
            ["$[0]", "$[0].id", "$[0]"].map(|path| Some(path.to_string())),
        );
    }

    /// The path of each row of `table`'s tree, walked again over its rows.
    fn tree_places(mut table: TableState) -> Vec<Option<String>> {
        table.refresh_tree();
        (0..table.tree.len())
            .map(|row| {
                table.tree_cursor = row;
                table.tree_path()
            })
            .collect()
    }

    /// A value that a lone record holds from its own document goes by its place
    /// there. A value that a step computed and one of another document go by the
    /// key they have in the record, since `$` reads neither.
    #[test]
    fn a_lone_record_s_computed_rows_go_by_their_keys_in_it() {
        let [mut table, other] = [r#"{"a": {"b": 1}}"#, r#"{"a": {"c": 2}}"#].map(json_table);
        let held = |table: &TableState| table.result.rows[0].value.field("a").expect("a field");
        table.result.rows[0].value = Value::Record(Arc::new(Record::new(vec![
            (Arc::from("renamed"), held(&table)),
            (Arc::from("total"), Value::Int(3)),
            (Arc::from("joined"), held(&other)),
        ])));
        table.tree_expanded = [".renamed", ".joined"].map(String::from).into();

        assert_eq!(
            tree_places(table),
            ["$.a", "$.a.b", "$.total", "$.joined", "$.joined.c"]
                .map(|path| Some(path.to_string())),
        );
    }

    /// The documents of a YAML stream go by their places in the file, whatever
    /// order a query gives them.
    #[test]
    fn a_reordered_yaml_stream_s_rows_go_by_their_documents() {
        let mut table = doc_table("ci.yaml", SourceFormat::Yaml, "a: 1\n---\na: 2\n");
        table.result.rows.reverse();

        assert_eq!(
            tree_places(table),
            ["$[1]", "$[1].a", "$[0]", "$[0].a"].map(|path| Some(path.to_string())),
        );
    }

    /// The row that counts the records past the tree's limit shows none of
    /// them, so it has no cursor node.
    #[test]
    fn the_row_past_the_tree_s_limit_has_no_cursor_node() {
        let mut table = json_table(&format!("[{}]", vec!["1"; TREE_RECORD_LIMIT + 1].join(",")));
        table.tree_cursor = table.tree.len() - 1;

        assert_eq!(
            (
                table.tree.len(),
                table.cursor_node().map(|node| node.path())
            ),
            (TREE_RECORD_LIMIT + 1, None),
        );
    }

    /// The tree's cursor waits out a run's batches, as the grid's does, and a
    /// shorter tree pulls it in once the run ends.
    #[test]
    fn a_shorter_tree_pulls_the_cursor_in_once_the_run_ends() {
        let mut table = json_table(ORDERS_JSON);
        table.cursor_to(Some(15), None);
        table.result.rows.truncate(1);
        table.result.running = true;
        table.refresh_tree();
        let mid = (table.tree.len(), table.tree_cursor);
        table.result.running = false;
        table.refresh_tree();

        assert_eq!(
            (mid, (table.tree.len(), table.tree_cursor)),
            ((7, 15), (7, 6))
        );
    }

    /// `expand` opens a closed row and steps into an open one, `collapse`
    /// closes an open row and steps out of a closed one to its nearest parent,
    /// a leaf opens nothing, and a closed record has no parent. Under the grid
    /// layout neither acts.
    #[test]
    fn expand_and_collapse_walk_the_tree() {
        let mut table = json_table(ORDERS_JSON);
        let mut seen = Vec::new();
        let acts: [fn(&mut TableState); 6] = [
            TableState::expand,
            TableState::expand,
            TableState::collapse,
            TableState::collapse,
            TableState::collapse,
            TableState::expand,
        ];
        for act in acts {
            act(&mut table);
            seen.push((table.tree_cursor, table.tree.len()));
        }
        table.cursor_to(Some(8), None);
        table.collapse();
        seen.push((table.tree_cursor, table.tree.len()));
        table.toggle_layout();
        table.collapse();

        assert_eq!(
            (seen, table.tree_collapsed.len(), table.tree_expanded.len()),
            (
                vec![
                    (1, 20),
                    (1, 20),
                    (0, 20),
                    (0, 14),
                    (0, 14),
                    (0, 20),
                    (7, 20)
                ],
                0,
                0,
            ),
        );
    }

    /// A reveal opens the closed record and each value on the way down to the
    /// value, one of them a key in backticks that holds a dot, and puts the
    /// cursor on the value's row.
    #[test]
    fn reveal_opens_the_ancestors_and_lands_on_the_row() {
        let mut table = json_table(r#"[{"a": {"b.c": [1, {"d": 2}]}}, {"a": 3}]"#);
        table.tree_collapsed.insert("[0]".to_string());
        table.refresh_tree();
        let revealed = table.reveal("[0].a.`b.c`[1].d");
        let paths: Vec<&str> = table.tree.iter().map(|row| row.path.as_str()).collect();
        let expanded: BTreeSet<&str> = table.tree_expanded.iter().map(String::as_str).collect();

        assert_eq!(
            (
                revealed,
                table.tree_cursor,
                paths,
                expanded,
                table.tree_collapsed.len()
            ),
            (
                true,
                5,
                vec![
                    "[0]",
                    "[0].a",
                    "[0].a.`b.c`",
                    "[0].a.`b.c`[0]",
                    "[0].a.`b.c`[1]",
                    "[0].a.`b.c`[1].d",
                    "[1]",
                    "[1].a",
                ],
                BTreeSet::from(["[0].a", "[0].a.`b.c`", "[0].a.`b.c`[1]"]),
                0,
            ),
        );
    }

    /// A path past what its record holds lands on the deepest row along it,
    /// and a record the tree has no row for leaves the cursor.
    #[test]
    fn reveal_lands_on_the_deepest_row_along_the_path() {
        let mut table = json_table(r#"[{"a": {"b": 1}}, {"a": 3}]"#);
        let missing = (table.reveal("[1].a.z"), table.tree_cursor);
        table.cursor_to(Some(1), None);
        let absent = (table.reveal("[2].a"), table.tree_cursor);

        assert_eq!((missing, absent), ((true, 3), (false, 1)));
    }

    /// With record 1 filtered out, a byte of record 2's customer name reveals
    /// the name in result row 1, and the line break past record 2 reveals the
    /// record. A byte of record 1 leaves the cursor. Each seek clears once it
    /// lands or does not.
    #[test]
    fn reveal_of_a_filtered_out_record_keeps_the_cursor() {
        let mut table = json_table(ORDERS_JSON);
        table.result.rows.remove(1);
        table.ran = Some((0, 0));
        table.refresh_tree();
        let mut seek = |offset: usize| {
            table.seek = Some(offset);
            let landed = table.land_seek(0);
            (landed, table.tree_cursor, table.seek)
        };
        let past = ORDERS_JSON.find("77.50}").expect("the last record's end") + 6;
        let seen = [
            seek(ORDERS_JSON.find("Kai").expect("a name")),
            seek(past),
            seek(ORDERS_JSON.find("refunded").expect("a status")),
        ];

        assert_eq!(seen, [(true, 11, None), (true, 7, None), (false, 7, None)]);
    }

    /// A lone record's tree draws the record as its root row, and the place of
    /// a value of the record reads its path from the root, as the document's
    /// own path does.
    #[test]
    fn the_place_of_a_lone_record_reads_from_the_root() {
        let table = json_table(r#"{"a": {"b": 1}}"#);
        let head = table
            .tree_head
            .as_ref()
            .map(|row| (row.label.as_str(), row.kind.as_str()));

        assert_eq!(
            (table.tree_root, head, status(&table, false).place),
            (
                TreeRoot::Record,
                Some(("$", "object \u{b7} 1 key")),
                Some("$.a".to_string()),
            ),
        );
    }

    /// A reveal in a lone record starts at the record's value at depth 0, so
    /// a closed field opens on the way down to the value.
    #[test]
    fn reveal_lands_on_a_field_of_a_lone_record() {
        let mut table = json_table(r#"{"a": {"b": 1}}"#);
        table.tree_collapsed.insert(".a".to_string());
        table.refresh_tree();
        let revealed = table.reveal(".a.b");

        assert_eq!(
            (revealed, table.tree[table.tree_cursor].path.as_str()),
            (true, ".a.b"),
        );
    }

    /// A byte of a lone record's value reveals the value's row. A byte of the
    /// record's own braces has no row to reveal, so it leaves the cursor.
    #[test]
    fn a_byte_of_a_lone_record_reveals_its_value() {
        let text = r#"{"a": {"b": 1}, "c": 2}"#;
        let mut table = json_table(text);
        table.ran = Some((0, 0));
        table.tree_collapsed.insert(".a".to_string());
        table.refresh_tree();
        let mut seek = |offset: usize| {
            table.seek = Some(offset);
            let landed = table.land_seek(0);
            (landed, table.tree[table.tree_cursor].path.clone())
        };
        let seen = [seek(text.find('1').expect("the value of b")), seek(0)];

        assert_eq!(
            seen,
            [(true, ".a.b"), (false, ".a.b")].map(|(landed, path)| (landed, path.to_string())),
        );
    }

    /// Under a lone record the grid takes the column of the value under the
    /// tree's cursor, a value of the record or a field inside one.
    #[test]
    fn tree_to_grid_in_a_lone_record_takes_the_value_s_column() {
        let cells = [".b", ".a.c"].map(|path| {
            let mut table = json_table(r#"{"x": 0, "b": 2, "a": {"c": 1}}"#);
            table.reveal(path);
            table.tree_to_grid();
            table.cursor
        });

        assert_eq!(cells, [(0, 1), (0, 2)]);
    }

    /// Each tree row of a lone record has the node of the value it shows, from
    /// a value of the record down through a tuple variant's elements.
    #[test]
    fn a_lone_record_s_rows_have_the_nodes_they_show() {
        let mut table = doc_table("theme.ron", SourceFormat::Ron, "(a: 1, d: Drop(4, (c: 5)))");
        table.tree_expanded.insert(".d[1]".to_string());
        table.refresh_tree();

        let nodes: Vec<Option<String>> = (0..table.tree.len())
            .map(|row| {
                table.tree_cursor = row;
                table.cursor_node().map(|node| node.path())
            })
            .collect();
        assert_eq!(
            nodes,
            ["$.a", "$.d", "$.d[0]", "$.d[1]", "$.d[1].c"].map(|path| Some(path.to_string())),
        );
    }

    /// The grid takes the cell of the value under the tree's cursor: a field's
    /// own column, a list element's list column, and the column of a nested
    /// record's first field. A record keeps the column, and under the grid
    /// layout nothing changes.
    #[test]
    fn tree_to_grid_takes_the_cell_of_the_value() {
        let mut table = json_table(ORDERS_JSON);
        let mut seen = Vec::new();
        for path in ["[2].status", "[0].items[1].sku", "[1].customer", "[1]"] {
            table.reveal(path);
            table.tree_to_grid();
            seen.push((table.layout, table.cursor));
            table.toggle_layout();
        }
        table.toggle_layout();
        table.cursor_to(Some(0), Some(0));
        table.tree_to_grid();
        seen.push((table.layout, table.cursor));

        let grid = |row, column| (TableLayout::Grid, (row, column));
        assert_eq!(
            seen,
            [grid(2, 1), grid(0, 4), grid(1, 2), grid(1, 2), grid(0, 0)]
        );
    }

    /// A seek under the grid of a structured source lands on the cell the
    /// tree's row of the value would take: a field's own column, a list
    /// element's list column, and a nested record's first field's column. A
    /// byte outside every value keeps the column, and a byte of a record the
    /// query left out keeps the cursor.
    #[test]
    fn a_grid_seek_lands_on_the_cell_of_the_value() {
        let mut table = json_table(ORDERS_JSON);
        table.toggle_layout();
        table.ran = Some((0, 0));
        let at = |text: &str| ORDERS_JSON.find(text).expect("the text is in the orders");
        let seek = |table: &mut TableState, offset: usize| {
            table.seek = Some(offset);
            (table.land_seek(0), table.cursor)
        };
        let past = at("77.50}") + "77.50}".len();
        let mut seen = [
            at("refunded"),
            at("lamp"),
            past,
            at("\"customer\""),
            at("gold"),
        ]
        .map(|offset| seek(&mut table, offset))
        .to_vec();
        table.result.rows.remove(1);
        seen.extend([at("refunded"), at("Kai")].map(|offset| seek(&mut table, offset)));

        assert_eq!(
            seen,
            [
                (true, (1, 1)),
                (true, (1, 4)),
                (true, (2, 4)),
                (true, (0, 2)),
                (true, (0, 3)),
                (false, (0, 3)),
                (true, (1, 2)),
            ]
        );
    }

    /// A value takes the column of the deepest field along its path that has
    /// one, under the grid's seek and the tree's step to the grid alike, where
    /// the rows' shapes add columns along one path. In row 0 the value `c`
    /// takes its own column `a.b.c` over the column `a` that row 1 adds, and
    /// the record `b` above it takes `a` and not `a.b.c`. A value inside row
    /// 0's list `l` takes the list's column, and not the column `l.m` of row
    /// 1's record.
    #[test]
    fn a_value_takes_the_deepest_column_along_its_path() {
        let text = r#"[{"a": {"b": {"c": 1}}, "l": [{"m": 1}]}, {"a": "s", "l": {"m": 2}}]"#;
        let mut table = json_table(text);
        let names: Vec<String> = table
            .result
            .columns
            .iter()
            .map(|column| column.name.to_string())
            .collect();
        table.toggle_layout();
        table.ran = Some((0, 0));
        let grid = ["\"b\"", "1}}", "1}]"].map(|value| {
            table.seek = text.find(value);
            table.land_seek(0);
            table.cursor
        });
        let tree = ["[0].a.b", "[0].a.b.c", "[0].l[0].m"].map(|path| {
            table.toggle_layout();
            table.reveal(path);
            table.tree_to_grid();
            table.cursor
        });

        assert_eq!(
            (names, grid, tree),
            (
                vec![
                    "a.b.c".to_string(),
                    "l".to_string(),
                    "a".to_string(),
                    "l.m".to_string()
                ],
                [(0, 2), (0, 0), (0, 1)],
                [(0, 2), (0, 0), (0, 1)],
            )
        );
    }

    /// A JSON, NDJSON, RON, or YAML table opens as a tree and flips between
    /// its tree and its grid, and a CSV keeps its grid.
    #[test]
    fn only_a_structured_table_flips_its_layout() {
        let mut csv = unloaded("sales.csv", SourceFormat::Csv);
        let mut ndjson = unloaded("orders.ndjson", SourceFormat::Ndjson);
        let mut ron = unloaded("theme.ron", SourceFormat::Ron);
        let mut yaml = unloaded("ci.yaml", SourceFormat::Yaml);
        let opened = (csv.layout, ndjson.layout, ron.layout, yaml.layout);
        let csv_flips = csv.toggle_layout();
        let flips = [
            ndjson.toggle_layout(),
            ndjson.toggle_layout(),
            ron.toggle_layout(),
            yaml.toggle_layout(),
        ];

        assert_eq!(
            (
                opened,
                csv_flips,
                csv.layout,
                flips,
                ndjson.layout,
                ron.layout,
                yaml.layout
            ),
            (
                (
                    TableLayout::Grid,
                    TableLayout::Tree,
                    TableLayout::Tree,
                    TableLayout::Tree
                ),
                false,
                TableLayout::Grid,
                [true, true, true, true],
                TableLayout::Tree,
                TableLayout::Grid,
                TableLayout::Grid,
            ),
        );
    }

    /// A tree of more records than [`TREE_RECORD_LIMIT`] walks that many and
    /// ends in a row that counts the rest, a row with no place.
    #[test]
    fn a_tree_past_the_record_limit_counts_the_rest() {
        let mut table = unloaded("numbers.ndjson", SourceFormat::Ndjson);
        let row = Row {
            value: Value::Int(1),
            origin: None,
            depth: None,
            parent: None,
            elements: Vec::new(),
            matches: Vec::new(),
            behind: None,
        };
        table.result.rows = vec![row; TREE_RECORD_LIMIT + 2];
        table.result.columns = shape::columns(&table.result.rows);
        table.refresh_tree();
        table.cursor_to(Some(usize::MAX), None);
        let last = table.tree.last().map(|row| row.value.as_str());

        assert_eq!(
            (
                table.tree.len(),
                last,
                table.tree_cursor,
                status(&table, false).place
            ),
            (
                TREE_RECORD_LIMIT + 1,
                Some("\u{2026} 2 more records \u{b7} filter to narrow"),
                TREE_RECORD_LIMIT,
                None
            ),
        );
    }

    /// A tree over a document with problems draws its mark column and flags
    /// the row of each value the reader recovered. That takes in a container
    /// that holds a broken separator or a recovered value, a value under a
    /// quoted or bare key, a respelled number, and a string with no closing
    /// quote. The record is the document's root, which never reads recovered,
    /// so the tree's root row, the record's own, reads none.
    #[test]
    fn rows_of_recovered_values_are_flagged() {
        let table = json_table(BOARD_JSON);
        let flags: Vec<(&str, bool)> = table
            .tree
            .iter()
            .map(|row| (row.path.as_str(), row.recovered))
            .collect();

        assert_eq!(
            (
                table.tree_marks,
                table.tree_head.as_ref().map(|row| row.recovered),
                flags
            ),
            (
                true,
                Some(false),
                vec![
                    (".name", false),
                    (".version", false),
                    (".features", true),
                    (".features[0]", false),
                    (".features[1]", false),
                    (".features[2]", false),
                    (".editor", true),
                    (".editor.tab_width", false),
                    (".editor.line_numbers", false),
                    (".editor.theme", true),
                    (".editor.wrap", true),
                    (".limits", true),
                    (".limits.max_files", true),
                    (".limits.timeout", true),
                    (".motd", true),
                    (".owner", false),
                ],
            ),
        );
    }

    /// A JSON table's facts go on to count the keys its result's records hold
    /// and the uneven ones once a run has given it columns.
    #[test]
    fn json_facts_count_the_keys_seen() {
        let text = "[{\"a\": 1}, {}]";
        let mut unrun = unloaded("orders.json", SourceFormat::Json);
        unrun.doc = json_table(text).doc;

        assert_eq!(
            [
                status(&unrun, false).facts,
                status(&json_table(text), false).facts,
            ],
            [
                "array of 2 objects",
                "array of 2 objects \u{b7} 1 key seen \u{b7} 1 schema warning",
            ],
        );
    }

    /// The facts of a lone record, a RON struct or a JSON object, and of a
    /// YAML stream of unlike documents read their document's shape and count
    /// no keys.
    #[test]
    fn a_lone_record_and_a_stream_count_no_keys() {
        let facts = |name, format, text| status(&doc_table(name, format, text), false).facts;

        assert_eq!(
            [
                facts("theme.ron", SourceFormat::Ron, "Theme(a: 1, b: 2)"),
                facts("orders.json", SourceFormat::Json, "{\"a\": 1}"),
                facts("ci.yaml", SourceFormat::Yaml, "a: 1\n---\nb: 2\n"),
            ],
            ["struct Theme \u{b7} 2 fields", "1 object", "2 documents"],
        );
    }

    /// A point on a grid's body row lands on the cell of the column it stands
    /// in, or on the row outside every column, from the grid's scroll. A point
    /// on the header lands on its column's header, and one on the header
    /// outside every column or past the last row lands on nothing.
    #[test]
    fn a_hit_maps_a_point_to_a_cell_a_header_or_a_row() {
        let mut table = unloaded("sales.csv", SourceFormat::Csv);
        table.result.rows = csv_rows(SALES);
        table.scroll.0 = 1;
        table.column_edges = vec![(0, 5, 12), (1, 12, 20)];
        let cells = regions(Rect::new(0, 0, 80, 12), 2, 1, false);
        let (header, body) = (cells.header.y, cells.body.y);
        let hit = |x, y| table.hit(TablePoint::Cell(x, y, cells));

        assert_eq!(
            [
                hit(12, header),
                hit(2, header),
                hit(5, body),
                hit(19, body),
                hit(2, body),
                hit(20, body),
                hit(5, body + 1),
            ],
            [
                Some(TableHit::Header(1)),
                None,
                Some(TableHit::Cell(1, 0)),
                Some(TableHit::Cell(1, 1)),
                Some(TableHit::Row(1)),
                Some(TableHit::Row(1)),
                None,
            ],
        );
    }

    /// A line from an open row's detail block on sits under the block's top
    /// pad, and a line past the block under its bottom pad and the gap after
    /// it, so a point in a pad or the gap lands on no line.
    #[test]
    fn line_tops_step_over_the_blocks_pads() {
        let look = TableBox::of(M1, Rect::new(0, 0, 80, 24), [0; 4], 1, false);
        let span = Some(DetailSpan {
            first: 2,
            end: 4,
            starts: true,
            ends: true,
        });
        let top = look.body_top();
        let tops: Vec<u32> = (0..6)
            .map(|shown| look.line_top(shown, span) - top)
            .collect();

        assert_eq!(
            (tops, [36, 76, 78].map(|y| look.line_at(top + y, 6, span))),
            (vec![0, 18, 38, 56, 78, 96], [None, None, Some(4)]),
        );
    }

    /// A point at the boards' pixels lands through the box. The header takes
    /// its band from its first px to its last, a body row lands only while its
    /// whole height fits, and the frame's left lands on nothing.
    #[test]
    fn a_pixel_hit_maps_through_the_box() {
        let mut table = unloaded("n.csv", SourceFormat::Csv);
        let text: String = iter::once("n\n".to_string())
            .chain((0..40).map(|n| format!("{n}\n")))
            .collect();
        table.result.rows = csv_rows(&text);
        let look = TableBox::of(M1, Rect::new(0, 0, 80, 12), [0; 4], 1, false);
        let ([left, ..], fits, header) = (look.inner(), look.body_rows, look.header_top());
        table.pixel_box = Some(look);
        table.column_edges = vec![(0, left + 34, left + 60)];
        let hit = |x, y| table.hit(TablePoint::Px(x, y));

        assert_eq!(
            [
                hit(left + 40, header),
                hit(left + 40, header + M1.px(HEADER_PX) - 1),
                hit(left + 40, look.row_top(fits) - 1),
                hit(left + 40, look.row_top(fits)),
                hit(left - 1, look.row_top(0)),
                hit(left, look.row_top(0)),
            ],
            [
                Some(TableHit::Header(0)),
                Some(TableHit::Header(0)),
                Some(TableHit::Cell(usize::from(fits) - 1, 0)),
                None,
                None,
                Some(TableHit::Row(0)),
            ],
        );
    }

    /// The first body row of a tree is its root row, which no point lands on,
    /// and the rows under it land on the tree's rows from its scroll, in cells
    /// and in pixels alike, whatever columns a grid paint left. The tree's
    /// header lands on nothing.
    #[test]
    fn a_hit_under_the_tree_root_skips_it() {
        let mut table = json_table(ORDERS_JSON);
        let area = Rect::new(0, 0, 80, 12);
        let cells = regions(area, table.result.rows.len(), 1, false);
        let look = TableBox::of(M1, area, [0; 4], 1, false);
        table.fit_rows(cells.body.height);
        table.scroll_rows(3);
        table.pixel_box = Some(look);
        table.column_edges = vec![(0, 0, 900)];
        let cell = |y| table.hit(TablePoint::Cell(10, y, cells));
        let px = |shown| table.hit(TablePoint::Px(100, look.row_top(shown) + 1));

        assert_eq!(
            [
                cell(cells.header.y),
                cell(cells.body.y),
                cell(cells.body.y + 1),
                px(0),
                px(2),
            ],
            [
                None,
                None,
                Some(TableHit::Row(3)),
                None,
                Some(TableHit::Row(4)),
            ],
        );
    }

    /// A YAML stream's tree has no root row, so its rows fit the whole body
    /// and the body's first row lands on the tree's first row.
    #[test]
    fn a_stream_tree_fits_and_hits_from_the_body_s_first_row() {
        let mut table = doc_table("ci.yaml", SourceFormat::Yaml, "a: 1\n---\nb: 2\n");
        let cells = regions(Rect::new(0, 0, 80, 12), 2, 1, false);
        table.fit_rows(4);
        let rows = table.viewport.0;

        assert_eq!(
            (
                table.tree_head.clone(),
                rows,
                [0, 1].map(|y| table.hit(TablePoint::Cell(10, cells.body.y + y, cells))),
            ),
            (None, 4, [Some(TableHit::Row(0)), Some(TableHit::Row(1))]),
        );
    }

    /// A point on the chip strip lands on the close mark or the view switch's
    /// half it stands in, in cells and in pixels alike. A point between the
    /// pieces, or on a rule over or under the pixel strip, lands on nothing.
    #[test]
    fn a_hit_on_the_strip_lands_on_its_pieces() {
        let mut table = unloaded("sales.csv", SourceFormat::Csv);
        let area = Rect::new(0, 0, 80, 12);
        let (cells, look) = (
            regions(area, 2, 1, false),
            TableBox::of(M1, area, [0; 4], 1, false),
        );
        table.pixel_box = Some(look);
        table.strip_hits = vec![
            (StripHit::CloseChip(1), 20, 30),
            (StripHit::Layout(TableLayout::Grid), 30, 40),
        ];

        let cell = |x| table.hit(TablePoint::Cell(x, cells.chips.y, cells));
        let top = look.strip_top();
        let px = |x, y| table.hit(TablePoint::Px(x, y));
        let (close, grid) = (
            Some(TableHit::Strip(StripHit::CloseChip(1))),
            Some(TableHit::Strip(StripHit::Layout(TableLayout::Grid))),
        );

        assert_eq!(
            [
                cell(19),
                cell(20),
                cell(39),
                cell(40),
                px(25, top),
                px(35, top + M1.px(STRIP_PX) - 1),
                px(25, top - 1),
                px(25, top + M1.px(STRIP_PX)),
            ],
            [None, close, grid, None, close, grid, None, None],
        );
    }
}
