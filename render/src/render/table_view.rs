//! Paints a table view's grid: a header of column names and Type Tags, a gutter
//! of row numbers, and each record's cells colored by what they hold.

use crate::render::{
    self, FrameCtx, TypeScale,
    chrome::{self, LabeledRing},
    cursor_popup, editor, paint,
    pane::{self, SplitIslands},
    picker,
    pixel_rows::{self, PixelBar, Placer, RowMetrics, RunsAt},
    popout, query_head, text,
    undercurl::UndercurlBatch,
};
use ratatui::{
    buffer::{Buffer, Cell},
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::StatefulWidget,
};
use slotmap::SlotMap;
use std::{array, borrow::Cow, fmt::Write, iter, ops::Range, path::Path};
use stoat_config::LineNumbers;
use stoat_state::{
    buffer_registry::{BufferRegistry, ReadOnly},
    display_map::GutterNumbering,
    editor_state::{EditorId, EditorState},
    editor_view,
    kit::{
        chip::{Chip, ChipKind},
        shape::{self, Column, Ink, PreviewRole, RowTag, TreeRoot, TreeRow},
        value::{Kind, Value},
    },
    pane::Pane,
    table::{
        self, CellEdit, DetailSpan, FrameKind, GridSpot, MenuEntry, PlacedRow, ROW_PX, StripHit,
        TableBox, TableFocus, TableLayout, TableRegions, TableResult, TableState,
        catalog::{self, Catalog, CatalogKind, PanelPlace},
        detail::DetailRow,
        relation,
    },
    theme::{FULL_CELL_SCALE, Theme, TypeRole, scope},
    theme_colors::ResolvedChrome,
};
use stoat_text::{Anchor, Point, Rope};
use stoat_widgets::{
    ApcScene,
    bar::Bar,
    gutter::GutterRow,
    panel::Panel,
    polyline::Polyline,
    text_run::{self, TextRun},
};
use stoatty_protocol::command::{
    BorderStyle, Edge, PanelShadow,
    panel::{CORNER_BOTTOM_LEFT, CORNER_BOTTOM_RIGHT, CORNER_TOP_LEFT, CORNER_TOP_RIGHT},
};
use unicode_width::UnicodeWidthStr;

/// The corner radius of a raw table's ring, in logical pixels, as the
/// TableFrames board draws it.
const FRAME_RADIUS: u8 = 6;

/// Where a raw table's ring stands inside its pane's outer cells, top, right,
/// bottom, then left, which the TableFrames board sets in from the island by
/// `margin: 8px 6px 6px`.
const FRAME_EDGES: [Edge; 4] = [
    Edge::Inset(8),
    Edge::Inset(6),
    Edge::Inset(6),
    Edge::Inset(6),
];

/// The hint the chip strip draws between its chips and its count.
const STRIP_HINT: &str =
    "chips and the column menu write into the query \u{b7} edits re-derive the chips";

/// The fewest cells left free between the chip strip's two sides that take
/// its hint.
const HINT_MIN: u16 = 4;

/// The mark after a filtered column's name in the header, a small down
/// triangle, which every face stoatty bundles draws.
const FILTER_MARK: char = '\u{25bf}';

/// The widths of a tree's `path`, `type`, and `value` columns in cells, as
/// the StructRaw board sets them. The `schema` column takes the rest.
const TREE_WIDTHS: [u16; 3] = [30, 18, 24];

/// The names a tree's header row reads over its four columns.
const TREE_HEADERS: [&str; 4] = ["path", "type", "value", "schema"];

/// The mark before an open tree row's label, a small down triangle.
const TREE_OPEN: &str = "\u{25be} ";

/// The mark before the label of a closed tree row that opens, a small right
/// triangle.
const TREE_CLOSED: &str = "\u{25b8} ";

/// The mark before a tree row's schema note, an up triangle.
const TREE_NOTE_MARK: char = '\u{25b2}';

/// The mark in the mark column of a tree row whose value the parse
/// recovered, a dot.
const TREE_RECOVERED: &str = "\u{25cf}";

/// The cells of a tree's mark column, the dot and a space.
const TREE_MARK_CELLS: u16 = 2;

/// The px of a pixel tree's `path`, `type`, and `value` columns, as the
/// StructRaw board sets them. The `schema` column takes the rest of the frame.
const TREE_PX: [u16; 3] = [260, 160, 200];

/// The px of the lead of a pixel tree with no numbered record rows, as the
/// StructFormats board sets it.
const FLAT_TREE_LEAD_PX: u16 = 8;

/// The px of the `path` and `type` columns of a pixel tree with no numbered
/// record rows, as the StructFormats board sets them. The `value` column
/// takes the rest of the frame.
const FLAT_TREE_PX: [u16; 2] = [250, 170];

/// The px between a pixel tree's lead and its first column, and between each
/// column and the next, the board's flex gap.
const TREE_GAP_PX: u16 = 8;

/// The px a pixel tree row's path steps in per level of depth.
const TREE_INDENT_PX: u16 = 16;

/// The px of a pixel tree's mark column, the board's dot or spacer, which the
/// flex gap of [`TREE_GAP_PX`] parts from the path.
const TREE_MARK_PX: u16 = 8;

/// The px of a pixel tree row's tag chip, the StructFormats board's 14 px
/// line, which stands centered in the row.
const TREE_TAG_PX: u16 = 14;

/// The px between a pixel tree row's label and its tag chip, the board's left
/// margin.
const TREE_TAG_GAP_PX: u16 = 4;

/// The px between a pixel tag chip's sides and its word, the board's padding.
const TREE_TAG_PAD_PX: u16 = 4;

/// The radius in px that a pixel tag chip's corners round at.
const TREE_TAG_RADIUS: u8 = 4;

/// The px between a pixel tree row's value and the comment that ends its
/// line, the StructFormats board's left margin.
const TREE_COMMENT_GAP_PX: u16 = 8;

/// The px between the end of a pixel tree row's value and comment and the
/// note of its format after them, the StructFormats board's row gap and the
/// note's left margin.
const TREE_NOTE_GAP_PX: u16 = 16;

/// The narrowest the Column Menu's rows run, in cells, the width of the
/// TableDuck board's 230 px popout.
const MENU_WIDTH: u16 = 26;

/// The width of the Import Notice's box in cells, the TableRaw board's 360 px
/// box at its 9 px cell.
const NOTICE_WIDTH: u16 = 40;

/// The width of a pixel Import Notice's box in board px.
const NOTICE_WIDTH_PX: u16 = 360;

/// The board px from the right edge of a pixel Import Notice's box to the
/// frame's inner right edge.
const NOTICE_RIGHT_PX: u16 = 3;

/// The board px from the bottom of a pixel Import Notice's box up to the
/// frame's inner bottom.
const NOTICE_BOTTOM_PX: u16 = 1;

/// The board px between each side of a pixel Import Notice's box and its text.
const NOTICE_PAD_X_PX: u16 = 8;

/// The board px between the top and the bottom of a pixel Import Notice's box
/// and its lines.
const NOTICE_PAD_Y_PX: u16 = 6;

/// The board px from the top of one line of a pixel Import Notice to the next,
/// the normal line of the board's 11 px font.
const NOTICE_LINE_PX: u16 = 14;

/// The board px more after a pixel Import Notice's heading and after its body,
/// the board's flex gap.
const NOTICE_GAP_PX: u16 = 4;

/// The radius of a pixel Import Notice's corners in board px.
const NOTICE_RADIUS: u8 = 6;

/// The narrowest frame in board px that draws a pixel Import Notice.
const NOTICE_MIN_FRAME_PX: u16 = 380;

/// The board px a frame needs past the height of a pixel Import Notice's box
/// to draw the notice.
const NOTICE_HEADROOM_PX: u16 = 40;

/// The px from a pixel table row's bottom up to the top of the 1 px bar that
/// underlines a cell, as the Query Editor's cells mark a diagnostic.
const UNDERLINE_RISE_PX: u16 = 2;

/// The board px from each point of a wave to the next, from the wave's center line to a
/// crest, and from the foot of its row up to the center line.
///
/// The center then stands 3 px under the baseline of 13 px text on an 18 px line, the
/// `text-underline-offset` that the JsonQueryErrors board gives a token that does not
/// parse.
const WAVE_PX: f32 = 1.5;

/// The height of a pixel table's Frame Label box in board px, the line height
/// the TableRaw board sets the label in.
const LABEL_HEIGHT_PX: u16 = 12;

/// The board px from the right end of a pixel table's Frame Label box to the
/// frame's inner right edge.
const LABEL_RIGHT_PX: u16 = 12;

/// The board px from the top of a pixel table's Frame Label box down to the
/// frame's inner top.
const LABEL_RISE_PX: u16 = 7;

/// The board px between each end of a pixel table's Frame Label box and its
/// text.
const LABEL_PAD_PX: u16 = 5;

/// The board px width of the accent at the left edge of a pixel query's row
/// that a chip's clause takes, by [`clause_rows`].
pub(crate) const CLAUSE_ACCENT_PX: u16 = 2;

/// The cells between the end of a cell gutter's line number and its line's
/// text, the git glyph's cell and the gap's, which a cell head's Ghost Line
/// keeps after its number.
const GUTTER_GAP_CELLS: u16 = 2;

/// The board px between two pieces of a pixel table view's chip strip.
///
/// See also:
/// - [`TableBox::strip_gap_px`] for a strip that may be a hosted head's chip row.
const STRIP_GAP_PX: u16 = 6;

/// The board px the `sort` word of a pixel chip strip stands further off the
/// piece before it, so the sort's pieces read apart from the filter's.
const STRIP_SORT_MARGIN_PX: u16 = 8;

/// The board px the `view` word of a pixel chip strip stands further off the
/// piece before it, so the view switch reads apart from the query's chips.
const STRIP_VIEW_MARGIN_PX: u16 = 8;

/// The height of a pixel strip chip's box in board px, the line height the
/// TableRaw and StructQueryFilter boards set a chip's text in.
///
/// The box stands centered in its strip's band, as [`chip_drop`] places it.
const STRIP_CHIP_PX: u16 = 16;

/// The board px between each end of a pixel strip chip's box and its text.
pub(crate) const STRIP_CHIP_PAD_PX: u16 = 6;

/// The board px at each side of a pixel strip chip's close mark that a press
/// still takes as the mark.
///
/// The slack stays inside the mark's margin and the chip's end pad, so a press
/// on the label never takes the mark.
const STRIP_CLOSE_SLACK_PX: u16 = 4;

/// The corner radius of a pixel strip chip's box and of a Capability Strip
/// word's, in logical px.
const STRIP_CHIP_RADIUS: u8 = 4;

/// The height in board px of a pixel chip strip's rules, which part its row
/// count from its hint and its Capability Strip.
const STRIP_RULE_PX: u16 = 12;

/// The board px from the top of a pixel chip strip to its rules, which centers
/// a rule in the 24 px strip.
const STRIP_RULE_DROP_PX: u16 = 6;

/// The height of a pixel Capability Strip word's box in board px, the line
/// height the TableRaw board sets the word's text in.
const CAPABILITY_PX: u16 = 14;

/// The board px from the top of a pixel chip strip to its Capability Strip's
/// boxes, which centers a box in the 24 px strip.
const CAPABILITY_DROP_PX: u16 = 5;

/// The board px between each end of a pixel Capability Strip word's box and
/// its text.
const CAPABILITY_PAD_PX: u16 = 4;

/// The board px between two words of a pixel Capability Strip.
const CAPABILITY_GAP_PX: u16 = 4;

/// The board px from the top of a pixel Capability Strip word's box to the bar
/// that strikes an unlit word through, the box's middle.
const CAPABILITY_STRIKE_PX: u16 = 7;

/// The board px between a pixel grid header's name and each mark after it.
const HEADER_MARK_GAP_PX: u16 = 4;

/// The board px between a pixel grid header's name and the DuckDB Type Tag
/// after it.
const HEADER_TAG_GAP_PX: u16 = 5;

/// The board px between a pixel grid row's number and the end of the lead
/// before its first column.
const ROW_NUMBER_PAD_PX: u16 = 8;

/// The board px into a pixel table's frame where a nested column's own detail
/// row starts its label, as the StructTable board pads it.
const DETAIL_OWN_PX: u16 = 44;

/// The board px into a pixel table's frame where the detail row of a part
/// starts its label, a level deeper than its column's own row.
const DETAIL_PART_PX: u16 = 60;

/// The board px into a pixel table's frame where a detail row's type starts,
/// past a column's own label of 110 px and the space after it.
const DETAIL_KIND_PX: u16 = 162;

/// The board px into a pixel table's frame where a detail row's value starts,
/// past the type's 110 px and the space after it.
const DETAIL_VALUE_PX: u16 = 280;

/// The board px a detail row's label and type each stop short of what follows.
const DETAIL_SPACE_PX: u16 = 8;

/// The board px of the accent along the left of a pixel table's detail block.
const DETAIL_ACCENT_PX: u16 = 2;

/// The board px over a pixel catalog panel's first row, which the TableDb
/// board pads by `padding: 4px 0`.
const CATALOG_PAD_PX: u16 = 4;

/// The board px of a pixel catalog row.
const CATALOG_ROW_PX: u16 = 18;

/// The board px between a pixel catalog row's name and its label.
const CATALOG_LABEL_GAP_PX: u16 = 6;

/// The board px from a pixel catalog panel's left side where its rows' text
/// stops, 8 px short of the panel's right side.
const CATALOG_TEXT_END_PX: u16 = catalog::PANEL_PX - 8;

/// The board px between a pixel catalog panel's last row and the rule over
/// its foot, the foot's top margin.
const CATALOG_FOOT_MARGIN_PX: u16 = 8;

/// The board px that a pixel catalog panel's foot stands inside each side of
/// the panel, its rule and its text alike.
const CATALOG_FOOT_INSET_PX: u16 = 8;

/// The board px between the rule over a pixel catalog panel's foot and the
/// top of the foot's first line, the foot's top pad.
const CATALOG_FOOT_PAD_PX: u16 = 6;

/// The board px of each line of a pixel catalog panel's foot, the foot's line
/// height.
const CATALOG_FOOT_LINE_PX: u16 = 15;

/// The first line of the join box under a catalog view's grid.
const JOIN_TITLE: &str = "join \u{b7} built from the grid";

/// The last line of the join box, which says how a join comes to be.
const JOIN_HINT: &str =
    "pick a column in each table, then J: the join is written into the Kit buffer, never hidden";

/// The board px between a pixel join box's 1 px ring and its lines' text.
const JOIN_PAD_X_PX: u16 = 8;

/// The corner radius of a pixel join box's ring, in logical pixels.
const JOIN_RADIUS: u8 = 6;

/// The board px between a join box's line and the count's report after it.
const JOIN_REPORT_GAP_PX: u16 = 24;

/// The cells between a cell join box's line and the count's report after it,
/// [`JOIN_REPORT_GAP_PX`] rounded up to whole 9 px cells.
const JOIN_REPORT_GAP_CELLS: u16 = 3;

/// The accent along the left of a cell grid's detail block.
const DETAIL_ACCENT: char = '\u{258e}';

/// The cells into a cell grid's body where a nested column's own detail row
/// starts its label.
const DETAIL_OWN_CELLS: u16 = 5;

/// The cells into a cell grid's body where the detail row of a part starts its
/// label.
const DETAIL_PART_CELLS: u16 = 7;

/// The cells into a cell grid's body where a detail row's type starts, which
/// each label stops a cell short of.
const DETAIL_KIND_CELLS: u16 = 18;

/// The cells a detail row's type takes at most in a cell grid.
const DETAIL_KIND_WIDTH: usize = 12;

/// The cells into a cell grid's body where a detail row's value starts.
const DETAIL_VALUE_CELLS: u16 = 31;

/// The words after the value of the cursor's detail row that offer the `+`
/// key, which adds the value as a column.
const DETAIL_ADD: &str = "+ column";

/// The cells between a detail row's value and [`DETAIL_ADD`].
const DETAIL_ADD_CELLS: u16 = 2;

/// The board px between a pixel detail row's value and [`DETAIL_ADD`], the
/// row's 8 px gap and the words' 10 px margin.
const DETAIL_ADD_PX: u16 = 18;

/// What a table view's paint reads beside its own state.
///
/// The editors hold the Query Editor's editor, the buffers hold the source and
/// the query's text, and the frame's undercurl batch takes the query editor's
/// undercurls with every other pane's.
pub(crate) struct TableCtx<'a> {
    pub(crate) editors: &'a mut SlotMap<EditorId, EditorState>,
    pub(crate) buffers: &'a BufferRegistry,
    pub(crate) undercurls: &'a mut UndercurlBatch,
}

/// A column the grid shows, its index in the result and the cells its text
/// takes, from `at` to the cell before `end`.
struct Placed {
    index: usize,
    at: u16,
    end: u16,
}

impl Placed {
    /// The cells the column takes, its text and a cell on each side.
    fn slot(&self) -> Range<u16> {
        self.at - 1..self.end + 1
    }
}

/// A column a pixel grid shows, its index in the result and the px it spans
/// across the pane from the area's left, its pads included.
struct PxColumn {
    index: usize,
    left: u32,
    width: u32,
    /// The chars of the column's values and name that its px hold, all of them
    /// but in a column that shows cut.
    ///
    /// Text fits to these chars by [`Self::fit`] rather than to the px, since
    /// rounding the chars' width to whole px and then to sixteenths can leave
    /// the span a sixteenth short of the very value or name the column was
    /// sized for.
    chars: u16,
}

impl PxColumn {
    /// The sixteenths from the pane's left that the column's text may take,
    /// from its left pad to its right pad.
    fn text_span(&self, m: &RowMetrics) -> Range<u16> {
        let pad = m.px(TableBox::CELL_PAD_PX);
        m.px_cols(self.left + pad)..m.px_cols(self.left + self.width - pad)
    }

    /// `text` as the column draws it, cut to the column's chars.
    ///
    /// A text longer than the chars shows one char fewer and U+2026, as the
    /// cell form fits a cell.
    fn fit<'a>(&self, text: &'a str) -> Cow<'a, str> {
        fitted(text, usize::from(self.chars))
    }
}

/// The styles a body cell takes by what it holds.
///
/// Each patches over `ui.text`, so a theme that leaves a scope unset draws
/// those cells in the text color. The key style patches over the int style,
/// so such a theme draws a key column as any other column of integers.
struct CellStyles {
    text: Style,
    string: Style,
    int: Style,
    key: Style,
    number: Style,
    date: Style,
    null: Style,
    mixed: Style,
    mark: Style,
    field: Style,
    quoted: Style,
}

impl CellStyles {
    fn new(theme: &Theme) -> Self {
        let text = theme.get(scope::UI_TEXT);
        let over = |name| text.patch(theme.get(name));
        let int = over(scope::UI_TABLE_CELL_INT);
        Self {
            text,
            string: over(scope::UI_TABLE_CELL_STRING),
            int,
            key: int.patch(theme.get(scope::UI_TABLE_CELL_KEY)),
            number: over(scope::UI_TABLE_CELL_NUMBER),
            date: over(scope::UI_TABLE_CELL_DATE),
            null: over(scope::UI_TABLE_CELL_NULL),
            mixed: over(scope::UI_TABLE_CELL_MIXED),
            mark: over(scope::UI_TEXT_MUTED),
            field: over(scope::UI_TABLE_TREE_KEY),
            quoted: over("syntax.string"),
        }
    }

    /// The style a run of a cell's [`shape::preview`] takes by its `role`.
    ///
    /// The marks are muted, and a field name and a string take the colors a
    /// tree row's key and string take. A number takes the int style whatever
    /// its kind, and a document's stored text the string style of a cell.
    fn preview(&self, role: PreviewRole) -> Style {
        match role {
            PreviewRole::Mark => self.mark,
            PreviewRole::Key => self.field,
            PreviewRole::Str => self.quoted,
            PreviewRole::Number => self.int,
            PreviewRole::Date => self.date,
            PreviewRole::Bool => self.text,
            PreviewRole::Null => self.null,
            PreviewRole::Stored => self.string,
        }
    }

    /// The text a cell of `column` holding `value` reads, and its style.
    ///
    /// A null reads `null` and a cell with no value a dash, both in the null
    /// style. A value of another kind than most of the column's takes the mixed
    /// style, a string among them in quotes, an integer of a `key` column the
    /// key style, and any other value the style of its kind.
    fn of(&self, value: Option<&Value>, column: &Column, key: bool) -> (Cow<'static, str>, Style) {
        let Some(value) = value else {
            return (Cow::Borrowed("\u{2014}"), self.null);
        };
        let kind = value.kind();
        let style = match kind {
            Kind::Null => return (Cow::Borrowed("null"), self.null),
            _ if column.kinds.dominant() != Some(kind) => self.mixed,
            Kind::String => self.string,
            Kind::Int if key => self.key,
            Kind::Int => self.int,
            Kind::Float | Kind::Decimal => self.number,
            Kind::Date => self.date,
            Kind::Bool | Kind::List | Kind::Record | Kind::Tagged => self.text,
        };
        let text = shape::cell_text(value, shape::stray_string(value, column));
        (Cow::Owned(text), style)
    }
}

/// The styles of a tree row's parts, each over `ui.text`, so a theme that
/// leaves a scope unset draws that part in the text color.
struct TreeStyles {
    text: Style,
    key: Style,
    kind: Style,
    string: Style,
    number: Style,
    null: Style,
    date: Style,
    note: Style,
    recovered: Style,
    variant: Style,
    comment: Style,
    format_note: Style,
}

impl TreeStyles {
    fn new(theme: &Theme) -> Self {
        let text = theme.get(scope::UI_TEXT);
        let over = |name| text.patch(theme.get(name));
        Self {
            text,
            key: over(scope::UI_TABLE_TREE_KEY),
            kind: over(scope::UI_TABLE_HEADER_TYPE),
            string: over("syntax.string"),
            number: over(scope::UI_TABLE_CELL_INT),
            null: over(scope::UI_TABLE_CELL_NULL),
            date: over(scope::UI_TABLE_CELL_DATE),
            note: over(scope::UI_TABLE_TREE_NOTE),
            recovered: over(scope::UI_DIAGNOSTIC_ERROR),
            variant: over(scope::UI_TABLE_TREE_VARIANT),
            comment: over(scope::UI_TEXT_DISABLED),
            format_note: over(scope::UI_TEXT_MUTED),
        }
    }

    /// The style of a part of a tree row's value by its `ink`.
    ///
    /// A variant's name reads in `ui.table.tree.variant`, and punctuation in
    /// the null style, as a closed record's ellipsis does.
    fn ink(&self, ink: Ink) -> Style {
        match ink {
            Ink::Name => self.variant,
            Ink::Punct => self.null,
            Ink::Number => self.number,
            Ink::String => self.string,
            Ink::Plain => self.text,
        }
    }

    /// The style a tree row's value takes by `kind`, a string in the
    /// `syntax.string` foreground and every number in `ui.table.cell.int`.
    ///
    /// A closed record or list reads only a preview of what it holds, so it
    /// takes the null style.
    fn value(&self, kind: Kind) -> Style {
        match kind {
            Kind::String => self.string,
            Kind::Int | Kind::Float | Kind::Decimal => self.number,
            Kind::Null | Kind::List | Kind::Record => self.null,
            Kind::Date => self.date,
            Kind::Bool | Kind::Tagged => self.text,
        }
    }

    /// The style of the label of `row` in a tree of the shape `root`.
    ///
    /// A key or an element's place reads in `ui.table.tree.key`. The own row
    /// of a record or a document at depth 0 reads in the text style, as the
    /// root row does. A lone record's values at depth 0 are keys.
    fn label(&self, root: TreeRoot, row: &TreeRow) -> Style {
        match root == TreeRoot::Record || row.depth > 0 {
            true => self.key,
            false => self.text,
        }
    }
}

/// The px a pixel tree's lead and columns take, by the shape of its root.
///
/// A tree of records numbers each record in its lead and reads a schema note
/// in a last column. A lone record or a YAML stream has neither, so its value
/// runs to the frame's right.
struct TreeGeometry {
    lead: u16,
    /// The px of the columns from the path's on. The column after the last
    /// of them runs to the frame's right, and no column after that one draws.
    widths: &'static [u16],
}

impl TreeGeometry {
    /// The geometry of a tree whose root holds `root`, the StructRaw board's
    /// for a [`TreeRoot::List`] and the StructFormats board's for the others.
    fn of(root: TreeRoot) -> Self {
        match root {
            TreeRoot::List => Self {
                lead: TableBox::LEAD_PX,
                widths: &TREE_PX,
            },
            TreeRoot::Record | TreeRoot::Stream => Self {
                lead: FLAT_TREE_LEAD_PX,
                widths: &FLAT_TREE_PX,
            },
        }
    }
}

/// Where a stretch of a scratch row's cells draws across the row's line.
struct Span {
    /// The grid's cells that draw, from the first.
    cells: Range<u16>,
    /// The sixteenths from the pane's left to the first cell's left edge.
    col: u16,
    /// The text scale, which sets how far each cell advances.
    scale: u16,
    /// The background of a cell that draws no bar, the ground a bar under the
    /// whole row already fills.
    bare: Option<[u8; 3]>,
}

/// A pixel table's scratch grid after its cell painters ran, which draws each
/// of its rows where its [`TableBox`] places the row.
struct Scratch<'a> {
    grid: &'a Buffer,
    look: &'a TableBox,
    /// The Island's surface, which a cell on it leaves bare.
    surface: Option<[u8; 3]>,
    /// The color a cell whose foreground has no RGB value draws in.
    fallback: [u8; 3],
    /// The fraction the pane's colors blend toward the surface, which the
    /// grid's cells took.
    fade: f32,
}

impl Scratch<'_> {
    /// Draw the cells `span.cells` of the grid's row `placed.row` in their
    /// place, as a bar under each stretch of cells off `span.bare`, a line under
    /// each underlined stretch, and their text as runs on the row's line.
    ///
    /// Each cell takes one char's advance at `span.scale`, so a bar spans the
    /// text above it at any scale.
    ///
    /// The line under a stretch is a 1 px bar in the text's color. Cells that give
    /// their underline an RGB color of its own take a [`Self::wave`] in it.
    fn emit_span(
        &self,
        placed: PlacedRow,
        span: Span,
        placer: &mut Placer,
        buf: &mut Buffer,
        scene: &mut ApcScene,
    ) {
        let (m, area) = (&self.look.metrics, self.look.area);
        let Span {
            cells,
            col,
            scale,
            bare,
        } = span;
        let first = cells.start;
        let advance = |x: u16| text_run::advance_sixteenths(usize::from(x - first), scale);
        let bar = |stretch: Range<u16>, y, height, color| PixelBar {
            x: i16::try_from(col.saturating_add(advance(stretch.start))).unwrap_or(i16::MAX),
            y,
            width: advance(stretch.end) - advance(stretch.start),
            height,
            color,
            radius: 0,
            corners: 0,
        };

        let fill = |cell: &Cell| paint::style_rgb(Some(cell.bg)).filter(|&bg| Some(bg) != bare);
        for (stretch, color) in stretches(self.grid, placed.row, cells.clone(), fill) {
            if let Some(color) = color {
                let fill = bar(stretch, placed.top, m.px_rows16(placed.height), color);
                pixel_rows::bar(placer, m, area, &fill, buf, scene);
            }
        }

        let underline = |cell: &Cell| {
            let underlined = cell.modifier.contains(Modifier::UNDERLINED);
            underlined.then(|| match paint::style_rgb(Some(cell.underline_color)) {
                Some(color) => (self.faded(color), true),
                None => (
                    paint::style_rgb(Some(cell.fg)).unwrap_or(self.fallback),
                    false,
                ),
            })
        };
        let underline_top = (placed.top + placed.height).saturating_sub(m.px(UNDERLINE_RISE_PX));
        for (stretch, line) in stretches(self.grid, placed.row, cells.clone(), underline) {
            match line {
                Some((color, true)) => {
                    let across =
                        [stretch.start, stretch.end].map(|x| col.saturating_add(advance(x)));
                    self.wave(across, placed, color, buf, scene);
                },
                Some((color, false)) => {
                    let line = bar(stretch, underline_top, m.rows16(1), color);
                    pixel_rows::bar(placer, m, area, &line, buf, scene);
                },
                None => {},
            }
        }

        let at = RunsAt {
            col,
            scale,
            anchor: placer.line(m, area, placed.line, scene),
            fallback: self.fallback,
        };
        pixel_rows::emit_cells(self.grid, placed.row, cells, &at, buf, scene);
    }

    /// Draw a wavy line in `color` along the foot of the row `placed`, from `start` to
    /// `end` in sixteenths of a cell from the area's left.
    ///
    /// The line starts on its center and has a point every [`WAVE_PX`], in turn over the
    /// center, on it, under it, and on it again. The last point stands at `end`, at the
    /// height that the wave has there.
    fn wave(
        &self,
        [start, end]: [u16; 2],
        placed: PlacedRow,
        color: [u8; 3],
        buf: &mut Buffer,
        scene: &mut ApcScene,
    ) {
        let m = &self.look.metrics;
        let [cell, line] = m.cell.map(f32::from);
        let step = WAVE_PX * m.scale;
        let center = (placed.top + placed.height) as f32 - step;
        let steps = f32::from(end - start) * cell / 16.0 / step;

        let point = |at: f32| {
            let height = ((at + 1.0) % 4.0 - 2.0).abs() - 1.0;
            let x = f32::from(start) + at * step * 16.0 / cell;
            let y = (center + height * step) * 16.0 / line;
            [x, y].map(|sixteenths| sixteenths.round() as i16)
        };

        // The terminal nudges a bar and a text run but no polyline, so the points count
        // from the area's top rather than from a line of the placer.
        Polyline {
            points: (0..steps.ceil() as u16)
                .map(f32::from)
                .chain([steps])
                .map(point)
                .collect(),
            width: m.cols(1),
            color,
        }
        .render(self.look.area, buf, scene);
    }

    /// `rgb` faded toward the surface by the pane's fade, as the grid's cells
    /// are, for a color the surface draws from the theme.
    fn faded(&self, rgb: [u8; 3]) -> [u8; 3] {
        self.surface
            .map_or(rgb, |surface| paint::dim_rgb(rgb, surface, self.fade))
    }
}

/// Where a pixel table's frame draws in its pane.
///
/// The ring stands at the board's margins inside the Island, whose sides reach
/// `reach` px past the area of `look`, and the label's box and line go out
/// through the placer of the surface's lines.
struct FramePixels<'a> {
    look: &'a TableBox,
    reach: [i32; 4],
    placer: &'a mut Placer,
}

/// Where the pieces of a chip strip landed in the grid [`paint_chips`] painted
/// them into.
#[derive(Clone, Copy)]
pub(crate) struct StripCells {
    /// The chips that fit before the strip's right part, the table's first
    /// this many. A count of the rest follows them when any are left off.
    shown: usize,
    /// The column past the chips, their count, and the gap after them, where
    /// the strip's view switch starts.
    ///
    /// A count cut short by the strip's right part ends at the column that
    /// part starts at.
    end: u16,
    /// The column past the view switch and the gap after it, where the hint
    /// starts, which is `end` on a strip with no view switch.
    view_end: u16,
    /// The column the count of the table's rows starts at, which is
    /// `capabilities` on a strip with no count.
    row_count: u16,
    /// The column the Capability Strip starts at.
    ///
    /// Its entries end before the chip row's last column, the grid's column
    /// [`TableBox::columns`], which stays blank.
    capabilities: u16,
    /// The entries of the Capability Strip that fit, the last this many of
    /// [`table::capabilities`].
    entries: usize,
    /// The notes that fit after the count, the first this many of
    /// [`table::count_text`]. A count of the rest follows them when any are left
    /// off.
    ///
    /// The notes give way before the count, and the count before the entries.
    /// `None` where not even a count of the notes fits, so the row count stands
    /// alone, and on a strip with no row count.
    notes: Option<usize>,
}

/// What closes a chip strip's row on the right, which [`paint_chips`] fits the
/// chips short of.
#[derive(Clone, Copy)]
pub(crate) enum StripEnd {
    /// A table view's row count and Capability Strip, whose `edit` is lit for
    /// an `editable` table, with the strip's hint between them and the chips.
    Table { editable: bool },
    /// The words that a query hosted over a file's text wrote at the row's
    /// right end from this column, which take no hint beside them.
    Written(u16),
}

/// Which of a chip strip's chips the pixel form draws, by [`paint_strip_px`].
#[derive(Clone, Copy)]
enum ChipFit {
    /// The chips the cell form fit, which a table view's pixel strip mirrors.
    Cells(StripCells),
    /// The chips that end a gap short of this px, where a hosted head's right
    /// side starts.
    Before(u32),
}

/// The hairline ring around a pixel Capability Strip word the table cannot
/// do, where [`paint_capabilities_px`] places it.
///
/// The ring is a backdrop panel, as the frame's ring is. stoatty hides a run or
/// bar inside the box of a later panel unless that panel is a backdrop, so the
/// word's text and strike, which go out first, show inside the ring. A
/// backdrop's box hides no earlier panel's stroke either, so the frame's ring
/// leaves this ring whole.
struct WordRing {
    /// The px the word's box spans across the surface.
    x: Range<u32>,
    /// The px row of the box's top.
    top: u32,
    /// The ring's color, faded as the pane's colors are.
    color: [u8; 3],
}

impl WordRing {
    /// Declare the ring with 4 px corners around its box on `look`'s pixel
    /// surface, [`CAPABILITY_PX`] tall.
    ///
    /// The ring's panel covers the cells under the box, its edges inset to the
    /// box's px, on the line that holds the box's top under the nudge that sets
    /// the line's top there, since a nudge offsets a panel as it does a run.
    fn draw(&self, look: &TableBox, placer: &mut Placer, scene: &mut ApcScene) {
        let m = &look.metrics;
        let (cell, row) = (u32::from(m.cell[0]), u32::from(m.cell[1]));
        let (first, last) = (self.x.start / cell, self.x.end.div_ceil(cell));
        let logical = |px: u32| (px as f32 / m.scale).round() as i32;
        let edges = [
            0,
            logical(last * cell - self.x.end),
            logical(row) - i32::from(CAPABILITY_PX),
            logical(self.x.start - first * cell),
        ]
        .map(edge);
        let cells = |px: u32| u16::try_from(px).unwrap_or(u16::MAX);

        let line = placer.line(m, look.area, self.top, scene);
        Panel {
            style: BorderStyle::Light,
            border: self.color,
            corner_radius: STRIP_CHIP_RADIUS,
            fill: None,
            shadow: PanelShadow::None_,
            edges,
            corners: 0,
            fillets: 0,
            fillet_radius: 2,
            hatch: None,
            above_pools: false,
            backdrop: true,
            anchor: None,
        }
        .draw_components(
            Rect::new(
                line.x.saturating_add(cells(first)),
                line.y,
                cells(last - first),
                1,
            ),
            scene,
        );
    }
}

/// Where a Query Editor's text landed in the grid [`paint_query`] painted it
/// into.
pub(crate) struct QueryText {
    /// The editor's text cells, right of its gutter.
    rect: Rect,
    /// Each row of the grid that a line's first row lands on, with the line's
    /// number from 1, as the editor's gutter numbers its rows.
    numbered: Vec<(u16, u32)>,
    /// The line of the primary cursor, from 1, while the query holds the
    /// focus.
    cursor_line: Option<u32>,
    /// Each row of the grid that a chip's clause takes by [`clause_rows`], with
    /// the chip's style. A paint in pixels leaves the rows untinted in the grid.
    clauses: Vec<(u16, Style)>,
    /// The words of the query's corner label, by [`TableState::corner_label`],
    /// or `None` for a query that lists its file's history, whose first
    /// [`GhostLine`] carries them past its own text.
    corner: Option<Cow<'static, str>>,
    /// The row of the grid that the corner label stands on, the query's last
    /// in a table view and its first in a hosted head, where the
    /// StructQueryFilter board sets the label in the box's top corner.
    corner_row: u16,
    /// The column past the last char the editor painted on `corner_row`, the
    /// char under the cursor's block among them.
    corner_end: u16,
    /// The cell of the primary cursor in the grid and the char under it, while
    /// the query holds the focus. A paint in pixels lifts the cursor's block off
    /// the grid.
    caret: Option<((u16, u16), String)>,
}

impl QueryText {
    /// Give the line of an empty query to `ghost`, which shares it.
    ///
    /// The ghost draws the line's number, and the caret's block covers the char
    /// of the ghost that it stands on.
    fn share_line(&mut self, ghost: &GhostLine) {
        self.numbered.clear();
        if let Some(((x, _), covered)) = &mut self.caret {
            let under = ghost.text.chars().nth(usize::from(*x - self.rect.x));
            *covered = under.map_or_else(String::new, String::from);
        }
    }
}

/// A line that the head of the query hosted over a file's text shows after the
/// query's own, one of [`TableState::ghosts`].
///
/// It is the clause that the selected row of an open Value Menu writes, as the
/// StructQueryMenu board draws its Ghost Line, or a query that ran over the
/// file before, as the JsonQueryInto board lists them over an empty query.
///
/// The line stands outside the query's buffer, so the head draws it apart from
/// the query's editor.
pub(crate) struct GhostLine {
    /// The line's number, counted on from the query's last line, or from 1 over
    /// a blank query.
    pub(crate) number: u32,
    pub(crate) text: String,
}

/// A pixel query's gutter, the board's line numbers right-aligned in its
/// number column and the 1 px rule after them where the box draws one, with
/// its colors resolved once for every line.
///
/// The rule and each number that would pass [`TableBox::lead_limit`] are left
/// out.
struct QueryGutter {
    /// The text scale the numbers draw at.
    scale: u16,
    /// The sixteenths from the pane's left to where each number ends.
    end: u16,
    /// The box's [`TableBox::lead_limit`].
    limit: u16,
    /// The color of the cursor's line's number while the query holds the
    /// focus.
    cursor: [u8; 3],
    /// The color of every other line's number.
    muted: [u8; 3],
    /// The rule's left edge in sixteenths from the pane's left, and its color,
    /// or `None` in a hosted head, which draws no rule, in a frame too narrow
    /// for one, and under a theme whose divider has no RGB value.
    rule: Option<(i16, [u8; 3])>,
    /// The digits of the number a line draws, kept from line to line.
    digits: String,
}

impl QueryGutter {
    /// The gutter of `scratch`'s frame under `theme`, its colors faded as the
    /// pane's are.
    ///
    /// A number whose scope has no RGB value takes the color of a cell with
    /// none.
    fn new(scratch: &Scratch<'_>, theme: &Theme) -> Self {
        let look = scratch.look;
        let m = &look.metrics;
        let left = look.inner()[0];
        let limit = look.lead_limit();
        let fg = |name: &str| paint::style_rgb(theme.get(name).fg);
        let number = |name: &str| scratch.faded(fg(name).unwrap_or(scratch.fallback));

        Self {
            scale: theme.type_scale(TypeRole::Small),
            end: m.px_cols(left + m.px(look.number_end_px())),
            limit,
            cursor: number(scope::UI_TEXT),
            muted: number(scope::UI_TEXT_MUTED),
            rule: look
                .gutter_rule_px()
                .map(|px| m.px_cols(left + m.px(px)))
                .filter(|x| x + m.cols(1) <= limit)
                .zip(fg(scope::UI_DIVIDER))
                .map(|(x, rgb)| (i16::try_from(x).unwrap_or(i16::MAX), scratch.faded(rgb))),
            digits: String::new(),
        }
    }

    /// Draw the gutter of `look`'s query line `placed`.
    ///
    /// The rule runs down the line's row. The number of the line of `query`
    /// that starts on the row, if one does, ends left of the rule.
    fn paint(
        &mut self,
        look: &TableBox,
        query: &QueryText,
        placed: PlacedRow,
        placer: &mut Placer,
        buf: &mut Buffer,
        scene: &mut ApcScene,
    ) {
        let (m, area) = (&look.metrics, look.area);
        if let Some((x, color)) = self.rule {
            let rule = PixelBar {
                x,
                y: placed.top,
                width: m.cols(1),
                height: m.px_rows16(placed.height),
                color,
                radius: 0,
                corners: 0,
            };
            pixel_rows::bar(placer, m, area, &rule, buf, scene);
        }

        let Some(&(_, number)) = query.numbered.iter().find(|&&(row, _)| row == placed.row) else {
            return;
        };
        let color = match query.cursor_line == Some(number) {
            true => self.cursor,
            false => self.muted,
        };

        let anchor = placer.line(m, area, placed.line, scene);
        self.number(number, color, anchor, buf, scene);
    }

    /// Draw `number` in `color`, ending where the number column ends, on the
    /// line whose anchor cell is `anchor`.
    fn number(
        &mut self,
        number: u32,
        color: [u8; 3],
        anchor: Rect,
        buf: &mut Buffer,
        scene: &mut ApcScene,
    ) {
        self.digits.clear();
        write!(self.digits, "{number}").expect("writing to a String is infallible");
        let advance = text_run::advance_sixteenths(self.digits.len(), self.scale);
        let Some(col) = number_col(self.end, advance, self.limit) else {
            return;
        };

        TextRun {
            col: i16::try_from(col).unwrap_or(i16::MAX),
            row: 0,
            scale: self.scale,
            color,
            bg: None,
            text: &self.digits,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
        }
        .render(anchor, buf, scene);
    }
}

/// Paint `state`'s grid over `pane`'s area.
///
/// The header row fills with `ui.table.header` and holds each column's name,
/// bold, then its Type Tag in `ui.table.header.type` when both fit the column.
/// Inside stoatty a hairline in `ui.table.strip.rule` rules it off. Each body
/// row starts with its number from 1, right-aligned in the gutter, then a
/// record's cells. A column takes its width and two cells more, with its text
/// one cell in, and a column whose values are numbers aligns its header and
/// cells right. The first column that ends past the frame is left off, with
/// every column after it, and text that does not fit its column ends in U+2026.
///
/// A result with no rows writes `no rows` on the first body row, muted, or the
/// first diagnostic's message when its run could not read or run.
///
/// The grid shows its rows and columns from `state`'s scroll and writes back
/// the rows and columns it showed, which the cursor's view follows by. Its
/// first column shows cut where it is wider than the grid, and every later one
/// whole or not at all. A pane whose size moved scrolls the rows to keep the
/// cursor's row in view. In a `focused` pane the cursor's row fills with
/// `ui.table.row.cursor`, and its column's header cell and its own cell with
/// `ui.table.column.cursor`.
///
/// Inside stoatty the grid sits in its Table Frame, a dashed ring with the
/// Frame Label cut into its top edge, which says what source in `buffers`
/// backs the grid.
///
/// A stoatty that reads pixel rows and inks draws the table as one pixel
/// surface on the pane's Island, with its frame and regions at the boards'
/// heights as [`TableBox`] stacks them and no cell under it written. Its grid
/// columns are as wide as their text at the Ui size with 6 px pads, after a
/// 34 px lead that holds each row's number at the Small size, and its header
/// leaves the Type Tags out. Every other terminal lays the regions out in
/// cells, as [`table::regions`] does.
///
/// A view that holds a database's catalog draws it as a panel at the pane's
/// left and lays the table out after it. Under a live Island the pixel surface
/// stands the panel on an island of its own, 230 px wide and 8 px from the
/// grid's, as [`pane::catalog_islands`] lays the two out, and draws its rows
/// by [`paint_catalog_px`]. Every other terminal draws the panel in the cells
/// where [`catalog::split`] places it, and lays the table out in the cells
/// after it. A catalog that holds a join pick takes height from the body for
/// the join box under it, drawn by [`paint_join_px`] or [`paint_join`].
///
/// The paint keeps the [`TableBox`] it laid the table out in, or none in
/// cells, the edges of the grid columns it showed, and the edges of the chip
/// strip's close marks and view switch on `state`, which a press maps through.
/// It marks on the catalog whether the panel shows and where its rows stand,
/// and a panel that does not show hands the keys it held to the grid.
pub(crate) fn render_table(
    pane: &Pane,
    focused: bool,
    state: &mut TableState,
    mut ctx: TableCtx<'_>,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let shown = catalog::split(pane.area, state).is_some();
    if let Some(catalog) = &mut state.catalog {
        catalog.shown = shown;
    }
    if !shown && state.focus == TableFocus::Catalog {
        state.focus = TableFocus::Grid;
    }

    let query_lines = query_lines(state, ctx.buffers);
    let joined = state.join().is_some();
    let mut place = None;
    match pixel_metrics(frame, scene) {
        Some(m) => {
            let split = pane::catalog_islands(pane.area, state, frame, m);
            let (area, reach) = match (&split, catalog::split(pane.area, state), &state.catalog) {
                (Some(split), ..) => (split.grid, split.reach[1]),
                (None, Some((panel, view)), Some(catalog)) => {
                    paint_catalog(panel, catalog, frame, buf, scene);
                    place = Some(PanelPlace::Cells(panel));
                    let [top, right, bottom, _] = pane::island_reach(pane.area, frame, m);
                    (view, [top, right, bottom, 0])
                },
                _ => (pane.area, pane::island_reach(pane.area, frame, m)),
            };
            let look = (TableBox::of(m, area, reach, query_lines, joined), reach);
            paint_surface(&look, focused, state, ctx, frame, buf, scene);
            if let (Some(split), Some(catalog)) = (&split, &state.catalog) {
                place = Some(paint_catalog_px(
                    split, m, catalog, focused, frame, buf, scene,
                ));
            }
        },
        None => {
            let area = match (catalog::split(pane.area, state), &state.catalog) {
                (Some((panel, view)), Some(catalog)) => {
                    paint_catalog(panel, catalog, frame, buf, scene);
                    place = Some(PanelPlace::Cells(panel));
                    view
                },
                _ => pane.area,
            };
            paint_frame(area, state, ctx.buffers, None, frame, buf, scene);
            let regions = table::regions(area, state.result.rows.len(), query_lines, joined);
            state.fit_rows(regions.body.height);
            paint_query(
                state,
                focused,
                regions.query,
                false,
                &mut ctx,
                frame,
                buf,
                scene,
            );
            let columns = match state.layout {
                TableLayout::Grid => fit_columns(state, regions),
                TableLayout::Tree => Vec::new(),
            };
            state.pixel_box = None;
            state.column_edges = columns
                .iter()
                .map(|placed| {
                    let slot = placed.slot();
                    (placed.index, u32::from(slot.start), u32::from(slot.end))
                })
                .collect();
            let editable = state.editable(ctx.buffers);
            let mut strip_hits = Vec::new();
            paint_regions(
                Some(area),
                regions,
                &columns,
                focused,
                editable,
                state,
                frame,
                buf,
                scene,
                &mut strip_hits,
            );
            state.strip_hits = strip_hits;
            paint_notice(
                state,
                reads_gzip(state, ctx.buffers),
                regions.header.union(regions.body),
                frame.theme,
                buf,
                scene,
            );
            paint_cell_edit(
                state,
                &columns,
                regions.body,
                focused,
                ctx.editors,
                frame,
                buf,
            );
            paint_join(state, area, frame.theme, buf);
        },
    }
    if let Some(catalog) = &mut state.catalog {
        catalog.panel_at = place;
    }
}

/// The lines of `state`'s query text, which its Query Editor shows a row each
/// up to [`table::QUERY_ROWS_MAX`].
pub(crate) fn query_lines(state: &TableState, buffers: &BufferRegistry) -> u32 {
    buffers.get(state.query_buffer).map_or(1, |query| {
        let query = query.read().expect("buffer poisoned");
        query.rope().max_point().row + 1
    })
}

/// The cell and the scale that a table draws its pixel surface by on the
/// terminal of `scene`, or `None` where the table keeps the cell form.
///
/// The surface needs the pixel rows of [`pixel_rows::row_metrics_of`], inks,
/// and backdrop panels.
pub(crate) fn pixel_metrics(frame: FrameCtx<'_>, scene: &ApcScene) -> Option<RowMetrics> {
    pixel_rows::row_metrics_of(frame.theme, scene).filter(|_| scene.inks() && frame.backdrop_panels)
}

/// The colors that a catalog panel draws its rows in.
struct CatalogColors {
    database: Option<Color>,
    schema: Option<Color>,
    table: Option<Color>,
    view: Option<Color>,
    /// The name of a relation that a write from the catalog's view made.
    created: Option<Color>,
    /// The heading over the raw files.
    files: Option<Color>,
    /// A raw file's path.
    file: Option<Color>,
    label: Option<Color>,
    /// The background of the selected row.
    selected: Option<Color>,
    /// The keys that the panel's foot lists.
    key: Option<Color>,
    /// The words after each key in the panel's foot.
    foot: Option<Color>,
    /// The rule over the panel's foot.
    rule: Option<Color>,
}

impl CatalogColors {
    /// The colors of `theme`.
    ///
    /// A database's, a view's, and a created relation's name fall back to
    /// `ui.text`, and so do the files heading and a key of the foot. A raw
    /// file's path reads `ui.text.dim`, or `ui.text` where that is unset. A
    /// label reads `ui.text.disabled` where the theme sets that scope itself,
    /// since a theme that leaves it out would hand it `ui.text`, and
    /// `ui.text.muted` elsewhere. The foot's rule reads `ui.divider`, or
    /// `ui.border.inactive` where that is unset.
    fn of(theme: &Theme) -> CatalogColors {
        let color = |style: Option<Style>| style.and_then(|style| style.fg);
        let plain = color(theme.try_get(scope::UI_TEXT));
        let or_plain = |name: &str| color(theme.try_get(name)).or(plain);
        CatalogColors {
            database: or_plain(scope::UI_TABLE_CATALOG_DATABASE),
            schema: or_plain(scope::UI_TEXT_MUTED),
            table: plain,
            view: or_plain(scope::UI_TABLE_CATALOG_VIEW),
            created: or_plain(scope::UI_TABLE_CATALOG_CREATED),
            files: or_plain(scope::UI_TABLE_CATALOG_FILES),
            file: or_plain(scope::UI_TEXT_DIM),
            label: color(theme.try_get_own(scope::UI_TEXT_DISABLED))
                .or_else(|| color(theme.try_get(scope::UI_TEXT_MUTED))),
            selected: theme.get(scope::UI_SELECTION).bg,
            key: or_plain(scope::UI_TABLE_CATALOG_KEY),
            foot: or_plain(scope::UI_TEXT_MUTED),
            rule: color(theme.try_get(scope::UI_DIVIDER))
                .or_else(|| color(theme.try_get(scope::UI_BORDER_INACTIVE))),
        }
    }

    /// The color of a text of the panel's foot, a key's or the words after
    /// it.
    fn foot_text(&self, key: bool) -> Option<Color> {
        match key {
            true => self.key,
            false => self.foot,
        }
    }

    /// The color of the name of a row of `kind`.
    fn name(&self, kind: CatalogKind) -> Option<Color> {
        match kind {
            CatalogKind::Database => self.database,
            CatalogKind::Schema => self.schema,
            CatalogKind::Table => self.table,
            CatalogKind::View => self.view,
            CatalogKind::Created => self.created,
            CatalogKind::Files => self.files,
            CatalogKind::File => self.file,
        }
    }
}

/// One run of text on a line of a join box, as [`join_lines`] gives it.
struct JoinRun {
    text: String,
    /// The scope whose foreground colors the run.
    scope: &'static str,
    bold: bool,
    /// Whether the run stands apart from the run before it, as the count's
    /// report stands after the join's line.
    apart: bool,
}

/// Paint `catalog`'s rows into the cells `area` of its panel, one a line from
/// the top, then its foot, and lay the window ground in the column after the
/// panel.
///
/// A row indents 1 cell for the database and the files heading, 2 for a schema
/// and a file, and 4 for a table or a view, then reads its name, cut to the
/// panel, and its label one cell after the name. The selected row fills with
/// the `ui.selection` background across the panel. Rows past the panel's
/// bottom do not draw.
///
/// The foot stands a blank line under the rows. A rule inset a cell from each
/// side comes first, then the hints of [`Catalog::hints`] as [`foot_lines`]
/// wraps them to the panel's width less two cells, from the second cell. A
/// foot that does not fit under the rows does not draw.
fn paint_catalog(
    area: Rect,
    catalog: &Catalog,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let theme = frame.theme;
    let ground = Rect {
        x: area.right(),
        width: 1,
        ..area
    };
    render::clear_themed(ground, buf, theme);

    let colors = CatalogColors::of(theme);
    let end = area.right();
    let lines = area.top()..area.bottom();
    for ((index, row), y) in catalog.rows.iter().enumerate().zip(lines) {
        if index == catalog.selected {
            fill(buf, area.left()..end, y, colors.selected);
        }
        let (indent, _) = catalog_indent(row.kind);
        let x = area.x.saturating_add(indent).min(end);
        let name = paint::fitted_cells(&row.name, usize::from(end - x));
        let name_style = fg_only(colors.name(row.kind));
        paint::write_cells(&name, x..end, y, name_style, buf);
        let label_x = x.saturating_add(text_cells(&name)).saturating_add(1);
        paint::write_cells(&row.label, label_x..end, y, fg_only(colors.label), buf);
    }

    let inner = area.width.saturating_sub(2);
    let lines = foot_lines(&catalog.hints, usize::from(inner), text::text_width);
    let rows = u16::try_from(catalog.rows.len()).unwrap_or(u16::MAX);
    let foot = u16::try_from(lines.len())
        .unwrap_or(u16::MAX)
        .saturating_add(2);
    if lines.is_empty() || rows.saturating_add(foot) > area.height {
        return;
    }

    let rule = area.y + rows + 1;
    chrome::hline(buf, area.x + 1, rule, inner, fg_only(colors.rule), scene);
    for (line, y) in lines.iter().zip(rule + 1..) {
        let mut x = area.x + 1;
        for (text, key) in line {
            let style = fg_only(colors.foot_text(*key));
            text::write_str_clipped(buf, x, y, text, style, end.saturating_sub(1));
            x = x.saturating_add(text_cells(text));
        }
    }
}

/// Draw `catalog`'s rows on the catalog panel's island of `split`, at the
/// TableDb board's pixels with the cell and the scale of `m`.
///
/// The first row's top stands 4 px under the island's top, or at the panel's
/// first cell row where the island reaches further above it, and each row
/// takes 18 px. A row's name starts 8 px into the island for the database and
/// the files heading, 20 px for a schema and a file, and 32 px for a table or
/// a view, at the Caption size, and its label follows 6 px after the name at
/// the Small size. Both stop 8 px short of the island's right side, cut to
/// what fits. The selected row fills one bar across the island in the
/// `ui.selection` background, with square corners. A row whose 18 px would
/// pass the island's bottom does not draw.
///
/// The foot's rule stands 8 px under the last row and 8 px inside each side of
/// the island, 1 px tall. Its hints follow at the Small size from 8 px in, as
/// [`foot_lines`] wraps them within the rows' text room, on lines 15 px apart
/// from 6 px under the rule. A foot that would pass the island's bottom does
/// not draw.
///
/// The colors fade by the pane's fade, which `focused` sets, as the pixel
/// grid's colors do. It answers where its rows stand, as a press on the
/// panel reads them.
fn paint_catalog_px(
    split: &SplitIslands,
    m: RowMetrics,
    catalog: &Catalog,
    focused: bool,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) -> PanelPlace {
    let theme = frame.theme;
    let area = split.panel;
    let colors = CatalogColors::of(theme);
    let surface = paint::style_rgb(theme.get(scope::UI_BACKGROUND).bg);
    let fallback = paint::style_rgb(Some(render::themed_fg(theme))).unwrap_or([0xff; 3]);
    let fade = frame.pane_dim(focused);
    let faded = |rgb: [u8; 3]| surface.map_or(rgb, |surface| paint::dim_rgb(rgb, surface, fade));
    let ink = |color: Option<Color>| faded(paint::style_rgb(color).unwrap_or(fallback));

    // The px below count from the panel's left cell edge. The island's left
    // side stands `reach_left` px outside that edge.
    let [reach_top, _, reach_bottom, reach_left] = split.reach[0].map(i64::from);
    let left = -reach_left;
    let end = signed_cols(&m, left + i64::from(m.px(CATALOG_TEXT_END_PX)));
    let room = |col: i16| u16::try_from(i32::from(end) - i32::from(col)).unwrap_or(0);
    let bottom = i64::from(area.height) * i64::from(m.cell[1]) + reach_bottom;
    let row_px = m.px(CATALOG_ROW_PX);
    let (caption, small) = (
        theme.type_scale(TypeRole::Caption),
        theme.type_scale(TypeRole::Small),
    );

    let mut placer = Placer::default();
    let mut y = u32::try_from(i64::from(m.px(CATALOG_PAD_PX)) - reach_top).unwrap_or(0);
    let rows_top = y;
    for (index, row) in catalog.rows.iter().enumerate() {
        if i64::from(y + row_px) > bottom {
            break;
        }
        if index == catalog.selected
            && let Some(rgb) = paint::style_rgb(colors.selected)
        {
            let selected = PixelBar {
                x: signed_cols(&m, left),
                y,
                width: m.px_cols(m.px(catalog::PANEL_PX)),
                height: m.px_rows16(row_px),
                color: faded(rgb),
                radius: 0,
                corners: 0,
            };
            pixel_rows::bar(&mut placer, &m, area, &selected, buf, scene);
        }

        let (_, indent) = catalog_indent(row.kind);
        let name_col = signed_cols(&m, left + i64::from(m.px(indent)));
        let name = fitted(&row.name, pixel_rows::chars_within(room(name_col), caption));
        let label_col = i32::from(name_col)
            + i32::from(text_run::advance_sixteenths(name.chars().count(), caption))
            + i32::from(m.cols(CATALOG_LABEL_GAP_PX));
        let label_col = i16::try_from(label_col).unwrap_or(i16::MAX);
        let label = fitted(&row.label, pixel_rows::chars_within(room(label_col), small));

        let anchor = placer.line(&m, area, y, scene);
        let runs = [
            (name_col, name, ink(colors.name(row.kind)), caption),
            (label_col, label, ink(colors.label), small),
        ];
        for (col, text, color, scale) in runs {
            if !text.is_empty() {
                TextRun {
                    col,
                    ..strip_run(0, &text, color, scale)
                }
                .render(anchor, buf, scene);
            }
        }
        y += row_px;
    }

    let foot_col = signed_cols(&m, left + i64::from(m.px(CATALOG_FOOT_INSET_PX)));
    let lines = foot_lines(
        &catalog.hints,
        pixel_rows::chars_within(room(foot_col), small),
        |text| text.chars().count(),
    );
    let rule_top = y + m.px(CATALOG_FOOT_MARGIN_PX);
    let first = rule_top + m.px(1) + m.px(CATALOG_FOOT_PAD_PX);
    let pitch = m.px(CATALOG_FOOT_LINE_PX);
    let foot_bottom = u32::try_from(lines.len()).map_or(u32::MAX, |count| {
        first.saturating_add(pitch.saturating_mul(count))
    });
    if !lines.is_empty() && i64::from(foot_bottom) <= bottom {
        let rule = PixelBar {
            x: foot_col,
            y: rule_top,
            width: m.px_cols(m.px(catalog::PANEL_PX - 2 * CATALOG_FOOT_INSET_PX)),
            height: m.rows16(1),
            color: ink(colors.rule),
            radius: 0,
            corners: 0,
        };
        pixel_rows::bar(&mut placer, &m, area, &rule, buf, scene);

        // A run centers on its cell row, so each line's run anchors where the
        // row's center meets the center of the line's pitch.
        let row = u32::from(m.cell[1]);
        for (line, top) in lines
            .iter()
            .zip(iter::successors(Some(first), |top| Some(top + pitch)))
        {
            let anchor = placer.line(&m, area, (top + pitch / 2).saturating_sub(row / 2), scene);
            let mut chars = 0;
            for (text, key) in line {
                let col =
                    i32::from(foot_col) + i32::from(text_run::advance_sixteenths(chars, small));
                TextRun {
                    col: i16::try_from(col).unwrap_or(i16::MAX),
                    ..strip_run(0, text, ink(colors.foot_text(*key)), small)
                }
                .render(anchor, buf, scene);
                chars += text.chars().count();
            }
        }
    }
    placer.end(scene);
    PanelPlace::Px {
        right: u32::try_from(left + i64::from(m.px(catalog::PANEL_PX))).unwrap_or(0),
        bottom: u32::try_from(bottom).unwrap_or(0),
        first: rows_top,
        pitch: row_px,
    }
}

/// The lines of a catalog panel's foot, each a list of texts with whether the
/// text is a key, wrapped by whole hint at `room` columns, as `columns` counts
/// a text's.
///
/// Each hint reads its key, a space, and its label, and the hints join with
/// ` · `. A line that breaks keeps the ` ·` after its last hint, and a hint
/// wider than `room` stands on a line of its own.
fn foot_lines(
    hints: &[(String, String)],
    room: usize,
    columns: fn(&str) -> usize,
) -> Vec<Vec<(String, bool)>> {
    let mut lines: Vec<Vec<(String, bool)>> = Vec::new();
    let mut width = 0;
    for (index, (key, label)) in hints.iter().enumerate() {
        let words = match index + 1 < hints.len() {
            true => format!(" {label} \u{b7}"),
            false => format!(" {label}"),
        };
        let hint = columns(key) + columns(&words);
        match lines.last_mut() {
            Some(line) if width + 1 + hint <= room => {
                if let Some((last, _)) = line.last_mut() {
                    last.push(' ');
                }
                line.extend([(key.clone(), true), (words, false)]);
                width += 1 + hint;
            },
            _ => {
                lines.push(vec![(key.clone(), true), (words, false)]);
                width = hint;
            },
        }
    }
    lines
}

/// How far a catalog row of `kind` indents its name, in cells and in the
/// TableDb board's px.
fn catalog_indent(kind: CatalogKind) -> (u16, u16) {
    match kind {
        CatalogKind::Database | CatalogKind::Files => (1, 8),
        CatalogKind::Schema | CatalogKind::File => (2, 20),
        CatalogKind::Table | CatalogKind::View | CatalogKind::Created => (4, 32),
    }
}

/// The sixteenths of a cell's width nearest `px` physical px from a cell's
/// left edge, negative for a px left of the edge.
pub(crate) fn signed_cols(m: &RowMetrics, px: i64) -> i16 {
    let width = i64::from(m.cell[0]);
    i16::try_from((px * 16 + width / 2).div_euclid(width)).unwrap_or(i16::MAX)
}

/// A style that sets the foreground `color` and leaves the background and
/// modifiers of the cells it writes as they are.
fn fg_only(color: Option<Color>) -> Style {
    Style {
        fg: color,
        ..Style::default()
    }
}

/// Paint table `state`'s chip strip, header, and body into `regions`, the
/// grid's cells in `columns`, and answer where the strip's pieces landed.
///
/// The cell form paints them into the pane's own cells, and the pixel form
/// into the scratch grid of [`paint_surface`]. Each form paints the Query
/// Editor into `regions.query` itself, by [`paint_query`]. The cell form's
/// Column Menu hangs inside `menu_area`. The pixel form passes no columns and
/// no menu area here, since [`paint_grid_px`] draws its grid's header and body
/// rows and [`paint_menu_px`] its menu. The strip's close marks and view
/// switch go into `strip_hits` by the cells they take.
///
/// The strip's Capability Strip lights `edit` when `state` is `editable`.
///
/// A body row with a nested value writes the triangle of its [`row_mark`] in
/// the gutter's first cell, which the gutter keeps blank before the widest
/// number. The body's lines run from the scroll's, so the detail rows of the
/// open row take lines of their own under it, each by [`paint_detail_row`].
///
/// The cell under an open cell editor shows no value, since [`paint_cell_edit`]
/// writes only the text that the editor holds.
#[allow(clippy::too_many_arguments)]
fn paint_regions(
    menu_area: Option<Rect>,
    regions: TableRegions,
    columns: &[Placed],
    focused: bool,
    editable: bool,
    state: &TableState,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
    strip_hits: &mut Vec<(StripHit, u32, u32)>,
) -> Option<StripCells> {
    let result = &state.result;
    let strip = paint_chips(
        state,
        StripEnd::Table { editable },
        regions.chips,
        frame.theme,
        buf,
        scene,
        strip_hits,
    );
    let grid_focused = grid_has_focus(state, focused);
    if state.layout == TableLayout::Tree {
        paint_tree(state, grid_focused, regions, frame.theme, buf, scene);
        return strip;
    }
    paint_header(
        state,
        columns,
        grid_focused,
        regions,
        frame.theme,
        buf,
        scene,
    );

    if result.rows.is_empty() {
        paint_no_rows(result, regions.body, frame.theme, buf);
        if grid_focused && let Some(area) = menu_area {
            paint_menu(state, columns, regions, area, frame.theme, buf, scene);
        }
        return strip;
    }

    let numbers = row_number_style(frame.theme);
    let cells = CellStyles::new(frame.theme);
    let previews = state.previews();
    let number_width = usize::from(regions.gutter.saturating_sub(1));
    let numbered = regions.gutter <= regions.body.width;
    let mut number = String::new();
    let editing = state.cell_edit.as_ref().map(|edit| (edit.row, edit.column));
    let offered = add_offer(state, grid_focused);
    let lines = (state.scroll.0..state.lines()).zip(regions.body.top()..regions.body.bottom());
    for (line, y) in lines {
        let (index, detail) = state.line_place(line);
        if let Some(detail) = detail {
            let cursor = grid_focused && state.detail() == Some(detail);
            let row = &state.details[detail];
            paint_detail_row(
                row,
                cursor,
                offered == Some(detail),
                y,
                regions.body,
                &cells,
                frame.theme,
                buf,
            );
            continue;
        }
        let Some(row) = result.rows.get(index) else {
            break;
        };

        let ordinal = u32::try_from(index + 1).unwrap_or(u32::MAX);
        let x = regions.body.x;
        if numbered {
            paint::render_side_num(buf, &mut number, x, y, ordinal, numbers, number_width);
        }
        if let Some(mark) = row_mark(state, index).and_then(|mark| mark.chars().next()) {
            text::write_cell(buf, x, y, mark, numbers);
        }

        for placed in columns {
            if editing == Some((index, placed.index)) {
                continue;
            }
            let column = &result.columns[placed.index];
            let value = shape::cell(row, column);
            let room = usize::from(placed.end - placed.at);
            if let Some(value) = previewed(value.as_ref(), previews) {
                let mut x = placed.at;
                for run in shape::preview(value, room, text::text_width) {
                    let style = cells.preview(run.role);
                    paint::write_cells(&run.text, x..placed.end, y, style, buf);
                    x = x.saturating_add(text_cells(&run.text));
                }
                continue;
            }

            let key = result.keys[placed.index];
            let (content, style) = cells.of(value.as_ref(), column, key);
            let content = paint::fitted_cells(&content, room);
            let at = aligned(placed, column, text::text_width(&content), previews);
            paint::write_cells(&content, at..placed.end, y, style, buf);
        }
    }

    if grid_focused {
        paint_cursor(state, columns, regions, frame.theme, buf);
        if let Some(area) = menu_area {
            paint_menu(state, columns, regions, area, frame.theme, buf, scene);
        }
    }
    strip
}

/// Paint detail row `row` of the open row on line `y` of `body`, the cursor's
/// own when `cursor` holds and the row [`add_offer`] picks when `offer` does.
///
/// The row fills across the body in `ui.table.detail`'s background, or in
/// `ui.table.row.cursor`'s for the cursor's, and leads with [`DETAIL_ACCENT`]
/// in the scope's foreground. A theme that leaves the scope unset draws no
/// fill and no accent. The label stands [`DETAIL_OWN_CELLS`] cells in on a
/// column's own row and [`DETAIL_PART_CELLS`] on a part's, in the tree's key
/// style, and the type [`DETAIL_KIND_CELLS`] in, in the header's type style,
/// each fitted to the cells before what follows. The value's
/// [`shape::preview`] stands [`DETAIL_VALUE_CELLS`] in, a run per part in the
/// style of its role, a cell short of the body's right.
///
/// An offered row writes [`DETAIL_ADD`] [`DETAIL_ADD_CELLS`] after the value
/// in the scope's foreground, or the text's where the theme leaves it unset,
/// when the words end inside the value's bound.
#[allow(clippy::too_many_arguments)]
fn paint_detail_row(
    row: &DetailRow,
    cursor: bool,
    offer: bool,
    y: u16,
    body: Rect,
    styles: &CellStyles,
    theme: &Theme,
    buf: &mut Buffer,
) {
    let block = theme.get(scope::UI_TABLE_DETAIL);
    let bg = match cursor {
        true => theme.get(scope::UI_TABLE_ROW_CURSOR).bg,
        false => block.bg,
    };
    fill(buf, body.left()..body.right(), y, bg);
    if let Some(fg) = block.fg {
        text::write_cell(buf, body.x, y, DETAIL_ACCENT, Style::default().fg(fg));
    }

    let at = |cells: u16| body.x.saturating_add(cells).min(body.right());
    let label_at = match row.depth {
        0 => DETAIL_OWN_CELLS,
        _ => DETAIL_PART_CELLS,
    };
    let label_end = at(DETAIL_KIND_CELLS - 1);
    let label = paint::fitted_cells(
        &row.label,
        usize::from(label_end.saturating_sub(at(label_at))),
    );
    paint::write_cells(&label, at(label_at)..label_end, y, styles.field, buf);
    let kind = paint::fitted_cells(&row.kind, DETAIL_KIND_WIDTH);
    let kind_style = header_type_style(theme);
    paint::write_cells(
        &kind,
        at(DETAIL_KIND_CELLS)..body.right(),
        y,
        kind_style,
        buf,
    );

    let Some(value) = &row.value else {
        return;
    };
    let end = body.right().saturating_sub(1);
    let mut x = at(DETAIL_VALUE_CELLS);
    let room = usize::from(end.saturating_sub(x));
    for run in shape::preview(value, room, text::text_width) {
        paint::write_cells(&run.text, x..end, y, styles.preview(run.role), buf);
        x = x.saturating_add(text_cells(&run.text));
    }

    let add_at = x.saturating_add(DETAIL_ADD_CELLS);
    if offer && add_at.saturating_add(cell_count(DETAIL_ADD)) <= end {
        let style = block.fg.map_or(styles.text, |fg| styles.text.fg(fg));
        text::write_str_clipped(buf, add_at, y, DETAIL_ADD, style, end);
    }
}

/// The detail row of `state` that offers [`DETAIL_ADD`], as an index into
/// [`TableState::details`].
///
/// The cursor's detail row offers the words while a `grid_focused` grid has
/// the keys and a query reads the row's value by name, the case its `+` key
/// adds the value as a column. An open Column Menu holds the keys, so it
/// leaves the words off.
fn add_offer(state: &TableState, grid_focused: bool) -> Option<usize> {
    state.detail().filter(|&detail| {
        grid_focused && state.focus == TableFocus::Grid && state.details[detail].add.is_some()
    })
}

/// Paint table `state`'s cell editor in cells over its cell, across the slot of
/// the cell's column of `columns` on the cell's row of `body`, where the grid
/// shows both.
fn paint_cell_edit(
    state: &TableState,
    columns: &[Placed],
    body: Rect,
    focused: bool,
    editors: &mut SlotMap<EditorId, EditorState>,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
) {
    let Some(edit) = state.cell_edit.as_ref() else {
        return;
    };
    let placed = columns.iter().find(|placed| placed.index == edit.column);
    let shown = shown_row(state, edit.row, body.height);
    let (Some(placed), Some(shown)) = (placed, shown) else {
        return;
    };

    let slot = placed.slot();
    let area = Rect::new(slot.start, body.y + shown, slot.end - slot.start, 1);
    draw_cell_edit(edit, area, focused, editors, frame, buf);
}

/// Paint the cell editor `edit` across the cells of `area`, the slot of its column
/// on its row.
///
/// The editor paints as a hosted input does, in [`query_style`], with its own
/// block cursor while the pane has the focus. A text longer than the slot shows
/// the part around its cursor, by [`editor::render_editor_row`].
pub(crate) fn draw_cell_edit(
    edit: &CellEdit,
    area: Rect,
    focused: bool,
    editors: &mut SlotMap<EditorId, EditorState>,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
) {
    let Some(editor) = editors.get_mut(edit.input.editor_id) else {
        return;
    };
    let theme = frame.theme;
    editor::render_editor_row(
        editor,
        area,
        query_style(theme),
        theme,
        Some(frame.chrome),
        buf,
        focused,
    );
}

/// Paint table `state`'s Import Notice in cells at the lower right of `grid`,
/// the rows of its header and body, while the view shows one.
///
/// The box takes the raised surface and the popout frame of the Column Menu.
/// It is [`NOTICE_WIDTH`] cells wide, its right edge one cell inside the
/// grid's and its bottom one row above the grid's, and two rows taller than
/// its lines. The heading and the body wrap at the 36 cells two inside its
/// sides. Each of [`table::NOTICE_KEYS`] takes a line of its own, since the
/// two keys and their words run past those 36 cells.
///
/// A grid narrower than the box and four cells, or shorter than the box and
/// three rows, draws no notice.
fn paint_notice(
    state: &TableState,
    compressed: bool,
    grid: Rect,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let Some([heading, body]) = table::notice_text(state, compressed) else {
        return;
    };
    let room = usize::from(NOTICE_WIDTH - 4);
    let heading = text::wrap_text(&heading, room);
    let body = text::wrap_text(&body, room);
    let lines = heading.len() + body.len() + table::NOTICE_KEYS.len();
    let height = u16::try_from(lines + 2).unwrap_or(u16::MAX);
    if grid.width < NOTICE_WIDTH + 4 || grid.height < height.saturating_add(3) {
        return;
    }

    let rect = Rect::new(
        grid.right() - NOTICE_WIDTH - 1,
        grid.bottom() - height - 1,
        NOTICE_WIDTH,
        height,
    );
    let bg = menu_surface(theme);
    let surface = theme.get(scope::UI_TEXT).bg(bg);
    render::clear_modal(rect, buf, theme, surface);
    chrome::popout_frame(buf, rect, bg, bg, theme, scene);

    let bold = surface.add_modifier(Modifier::BOLD);
    let dim = surface.patch(theme.get(scope::UI_TEXT_DIM));
    let key = Style {
        fg: theme.get(scope::UI_DATA_STRIP_KEY).fg,
        ..surface
    };

    let (x, end) = (rect.x + 2, rect.right() - 2);
    let mut y = rect.y + 1;
    for (line, style) in heading
        .iter()
        .map(|line| (line, bold))
        .chain(body.iter().map(|line| (line, dim)))
    {
        paint::write_cells(line, x..end, y, style, buf);
        y += 1;
    }
    for (keys, words) in table::NOTICE_KEYS {
        paint::write_cells(keys, x..end, y, key, buf);
        paint::write_cells(words, x + text_cells(keys) + 1..end, y, dim, buf);
        y += 1;
    }
}

/// Whether table `state` reads a file that `buffers` holds decompressed from
/// gzip, which its Frame Label and its Import Notice say.
fn reads_gzip(state: &TableState, buffers: &BufferRegistry) -> bool {
    state
        .source
        .buffer()
        .and_then(|buffer| buffers.read_only(buffer))
        == Some(ReadOnly::Compressed)
}

/// Paint table `state` as one pixel surface in `look`, its regions at the
/// boards' heights, with no cell under it written.
///
/// The regions' cell painters draw into a scratch grid, which fades as the
/// pane's cells do, and each of its rows draws as bars and text runs where
/// `look` places it, the Query Editor's at the board's sizes by
/// [`paint_query_px`], the chip strip's words, chips, and view switch by
/// [`paint_strip_px`], and its hint, count, and Capability Strip against the
/// frame's right by [`paint_strip_end_px`]. The Grid layout's header and body
/// rows draw by [`paint_grid_px`] in the columns of [`fit_columns_px`], and the
/// Tree layout's by [`paint_tree_px`], none of their cells from the grid. An
/// open cell editor draws over its cell by [`paint_cell_edit_px`]. A
/// rule in `ui.divider` closes off the Query Editor and the chip strip, and one
/// in `ui.table.strip.rule` the header.
///
/// The frame goes out after the regions, its ring at the board's margins
/// inside the Island, whose sides reach `reach` px past `look`'s area. Its label
/// then stays over the regions, as the boards stack it. The rings of the
/// Capability Strip's unlit words follow the frame, and so does the join box's
/// ring, by [`paint_join_px`]. The Import Notice goes out last, over the rest,
/// by [`paint_notice_px`].
fn paint_surface(
    (look, reach): &(TableBox, [i32; 4]),
    focused: bool,
    state: &mut TableState,
    ctx: TableCtx<'_>,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let theme = frame.theme;
    let buffers = ctx.buffers;
    let editable = state.editable(buffers);
    let regions = look.scratch(state.result.rows.len());
    let mut grid = Buffer::filled(look.scratch_area(), render::surface_blank(theme));
    // The grid stands nowhere on screen. The terminal's own cursor stays off
    // it, so the query's cursor paints as a block that `paint_query` lifts
    // for the surface's caret, and its undercurls stay off the frame's batch,
    // so the editor underlines a diagnostic's cells instead.
    let mut undercurls = UndercurlBatch::default();
    let mut ctx = TableCtx {
        undercurls: &mut undercurls,
        ..ctx
    };
    // A numbered gutter is five or more cells, wider than the board's number
    // column, so the text the query lays out after it fits the frame at the
    // Ui advance whatever `editor.line_numbers` says.
    let frame = FrameCtx {
        terminal_cursor_editor: None,
        line_numbers: LineNumbers::Absolute,
        ..frame
    };
    // A scene that is not live takes every chip, hairline, and popout in cells.
    let mut cells_only = ApcScene::new();
    cells_only.set_live(false);

    state.fit_rows(state.px_lines(look.body_rows));
    let columns = match state.layout {
        TableLayout::Grid => fit_columns_px(state, look, theme.type_scale(TypeRole::Ui)),
        TableLayout::Tree => Vec::new(),
    };
    state.pixel_box = Some(*look);
    state.column_edges = columns
        .iter()
        .map(|column| (column.index, column.left, column.left + column.width))
        .collect();
    let query = paint_query(
        state,
        focused,
        regions.query,
        true,
        &mut ctx,
        frame,
        &mut grid,
        &mut cells_only,
    );
    // The scratch grid's cells stand nowhere on screen, so the strip's pieces
    // a press takes come from the pixel strip below instead.
    let strip = paint_regions(
        None,
        regions,
        &[],
        focused,
        editable,
        state,
        frame,
        &mut grid,
        &mut cells_only,
        &mut Vec::new(),
    );
    resolve_reversed(&mut grid);
    pane::dim_pane(grid.area, focused, frame, &mut grid);

    let scratch = Scratch {
        grid: &grid,
        look,
        surface: paint::style_rgb(theme.get(scope::UI_BACKGROUND).bg),
        fallback: paint::style_rgb(Some(render::themed_fg(theme))).unwrap_or([0xff; 3]),
        fade: frame.pane_dim(focused),
    };
    let mut placer = Placer::default();
    let mut rows = look.placed_rows(regions);
    let query_rows = rows.by_ref().take(usize::from(regions.query.height));
    paint_query_px(
        &scratch,
        query.as_ref(),
        query_rows,
        theme,
        &mut placer,
        buf,
        scene,
    );
    let chips = rows.find(|placed| placed.row == regions.chips.y);
    let mut strip_hits = Vec::new();
    let rings = match (strip, chips) {
        (Some(strip), Some(placed)) => {
            let left_end = paint_strip_px(
                &scratch,
                state,
                ChipFit::Cells(strip),
                placed,
                theme,
                &mut placer,
                buf,
                scene,
                &mut strip_hits,
            );
            paint_strip_end_px(
                &scratch,
                state,
                editable,
                strip,
                placed,
                left_end,
                theme,
                &mut placer,
                buf,
                scene,
            )
        },
        _ => Vec::new(),
    };
    state.strip_hits = strip_hits;

    let grid_focused = grid_has_focus(state, focused);
    match state.layout {
        TableLayout::Grid => paint_grid_px(
            &scratch,
            state,
            regions,
            &columns,
            grid_focused,
            theme,
            &mut placer,
            buf,
            scene,
        ),
        TableLayout::Tree => paint_tree_px(
            &scratch,
            state,
            regions,
            grid_focused,
            theme,
            &mut placer,
            buf,
            scene,
        ),
    }
    if state.layout == TableLayout::Grid {
        paint_cell_edit_px(
            &scratch,
            state,
            ctx.editors,
            &columns,
            focused,
            theme,
            &mut placer,
            buf,
            scene,
        );
    }

    let m = &look.metrics;
    let [left, _, width, _] = look.inner();
    let [under_query, under_strip, under_header] = look.rule_tops();
    let divider = theme.get(scope::UI_DIVIDER);
    let rules = [
        (under_query, divider),
        (under_strip, divider),
        (under_header, strip_rule_style(theme)),
    ];
    for (y, style) in rules {
        let Some(rgb) = paint::style_rgb(style.fg) else {
            continue;
        };
        let rule = PixelBar {
            x: i16::try_from(m.px_cols(left)).unwrap_or(i16::MAX),
            y,
            width: m.px_cols(width),
            height: m.rows16(1),
            color: scratch.faded(rgb),
            radius: 0,
            corners: 0,
        };
        pixel_rows::bar(&mut placer, m, look.area, &rule, buf, scene);
    }

    let pixels = FramePixels {
        look,
        reach: *reach,
        placer: &mut placer,
    };
    paint_frame(look.area, state, buffers, Some(pixels), frame, buf, scene);
    for ring in &rings {
        ring.draw(look, &mut placer, scene);
    }
    paint_join_px(&scratch, state, theme, &mut placer, buf, scene);
    paint_notice_px(
        &scratch,
        state,
        reads_gzip(state, buffers),
        theme,
        &mut placer,
        buf,
        scene,
    );
    placer.end(scene);
}

/// Paint the query of `state`, a table parked behind a file's text, and its
/// chips in pixels, in the head that `look` lays out over the text.
///
/// The cell painter draws the query into a scratch grid, which fades as the
/// pane's cells do. The query's rows draw where `look` places them by
/// [`paint_query_px`], and the chips by [`paint_strip_px`] short of px `edge`,
/// where the chip row's right side starts, with no cell under them written.
/// The caller fills the head, draws its rules across the Island, and draws the
/// chip row's right side.
///
/// The `ghosts` take the last of the query lines that `look` lays out, by
/// [`paint_ghost_px`], and the query's editor shows the lines before them. A
/// query that [`TableState::shows_history`] has none before them and shares the
/// first, where its caret stands over the ghost.
///
/// Answers the close marks the chip row drew, in the units of
/// [`TableState::strip_hits`] under the box.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_hosted_px(
    look: &TableBox,
    focused: bool,
    state: &TableState,
    edge: u32,
    ghosts: &[GhostLine],
    ctx: TableCtx<'_>,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) -> Vec<(StripHit, u32, u32)> {
    let theme = frame.theme;
    let regions = look.scratch(0);
    let mut grid = Buffer::filled(look.scratch_area(), render::surface_blank(theme));
    // The grid stands nowhere on screen, as a table view's does in
    // `paint_surface`, so the query's cursor paints as a block that
    // `paint_query` lifts for the caret and its undercurls stay off the
    // frame's batch.
    let mut undercurls = UndercurlBatch::default();
    let mut ctx = TableCtx {
        undercurls: &mut undercurls,
        ..ctx
    };
    let frame = FrameCtx {
        terminal_cursor_editor: None,
        line_numbers: LineNumbers::Absolute,
        ..frame
    };
    let mut cells_only = ApcScene::new();
    cells_only.set_live(false);

    let before = regions.query.height.saturating_sub(ghosts.len() as u16);
    let lines = Rect {
        height: before.max(u16::from(state.shows_history())),
        ..regions.query
    };
    let mut query = paint_query(
        state,
        focused,
        lines,
        true,
        &mut ctx,
        frame,
        &mut grid,
        &mut cells_only,
    );
    resolve_reversed(&mut grid);
    pane::dim_pane(grid.area, focused, frame, &mut grid);
    if state.shows_history()
        && let Some((query, ghost)) = query.as_mut().zip(ghosts.first())
    {
        query.share_line(ghost);
    }

    let scratch = Scratch {
        grid: &grid,
        look,
        surface: paint::style_rgb(theme.get(scope::UI_BACKGROUND).bg),
        fallback: paint::style_rgb(Some(render::themed_fg(theme))).unwrap_or([0xff; 3]),
        fade: frame.pane_dim(focused),
    };
    let mut placer = Placer::default();
    let rows: Vec<PlacedRow> = look.placed_rows(regions).collect();
    let label = state.corner_label();
    for (ghost, &placed) in ghosts.iter().zip(rows.iter().skip(usize::from(before))) {
        let corner = (placed.row == regions.query.y).then_some(&*label);
        paint_ghost_px(
            &scratch,
            ghost,
            placed,
            corner,
            theme,
            &mut placer,
            buf,
            scene,
        );
    }
    let query_rows = rows.iter().copied().take(usize::from(lines.height));
    paint_query_px(
        &scratch,
        query.as_ref(),
        query_rows,
        theme,
        &mut placer,
        buf,
        scene,
    );
    let mut hits = Vec::new();
    if let Some(&placed) = rows.iter().find(|placed| placed.row == regions.chips.y) {
        paint_strip_px(
            &scratch,
            state,
            ChipFit::Before(edge),
            placed,
            theme,
            &mut placer,
            buf,
            scene,
            &mut hits,
        );
    }
    placer.end(scene);
    hits
}

/// Draw a pixel table's Query Editor on its lines `rows` from `scratch`'s
/// grid, where [`paint_query`] painted it as `query`.
///
/// One bar in `ui.table.query`'s background fills the box from the frame's
/// inner top to the rule under it, its pads with its lines. A hosted head
/// draws no bar of its own, since its caller fills the head across the Island.
/// A line's text cells draw past the board's number column, at the Ui size
/// from 43 px into the frame, or at the cell's size from 30 px into a hosted
/// head, and stop at the frame's inner right. A bar spans each stretch of them
/// off the box's color, such as a selection's wash.
///
/// Each line's row starts with the board's gutter, by [`QueryGutter`]. The
/// number of a line that starts on the row draws at the Small size and ends
/// 26 px into the frame, or 20 px into a hosted head, in `ui.text.muted`, or
/// in `ui.text` on the cursor's line while the query holds the focus. In a
/// table view a 1 px rule in `ui.divider` runs down the row 34 px into the
/// frame. A wrapped line numbers only its first row.
///
/// A row that a chip's clause takes by [`clause_rows`] tints under its gutter
/// and text, by [`tint_clause_px`]. The query's corner label ends the row
/// that [`QueryText::corner_row`] gives, by [`paint_query_corner`].
///
/// A focused query's caret is the board's block in `ui.table.query.cursor`'s
/// background, one char wide and 15 px tall under 1 px of its line, with the
/// char it covers over it in the scope's foreground.
fn paint_query_px(
    scratch: &Scratch<'_>,
    query: Option<&QueryText>,
    rows: impl Iterator<Item = PlacedRow>,
    theme: &Theme,
    placer: &mut Placer,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let look = scratch.look;
    let (m, area) = (&look.metrics, look.area);
    let [left, top, width, _] = look.inner();
    let ground =
        paint::style_rgb(theme.get(scope::UI_TABLE_QUERY).bg).map(|rgb| scratch.faded(rgb));
    if let Some(color) = ground.filter(|_| !look.hosted) {
        let fill = PixelBar {
            x: i16::try_from(m.px_cols(left)).unwrap_or(i16::MAX),
            y: top,
            width: m.px_cols(width),
            height: m.px_rows16(look.rule_tops()[0].saturating_sub(top)),
            color,
            radius: 0,
            corners: 0,
        };
        pixel_rows::bar(placer, m, area, &fill, buf, scene);
    }

    let Some(query) = query else {
        return;
    };
    let (col, fit, scale) = query_text_at(look, theme);
    let fit = u16::try_from(fit).unwrap_or(u16::MAX);

    let text = query.rect;
    let cells = text.x..text.x.saturating_add(text.width.min(fit));
    let bare = ground.or(scratch.surface);

    let caret_row = query.caret.as_ref().map(|&((_, y), _)| y);
    let mut caret_line = None;
    let mut corner_line = None;
    let mut gutter = QueryGutter::new(scratch, theme);
    for placed in rows {
        if Some(placed.row) == caret_row {
            caret_line = Some(placed.line);
        }
        if let Some(&(_, style)) = query.clauses.iter().find(|&&(row, _)| row == placed.row) {
            tint_clause_px(scratch, style, placed, placer, buf, scene);
        }
        gutter.paint(look, query, placed, placer, buf, scene);
        let span = Span {
            cells: cells.clone(),
            col,
            scale,
            bare,
        };
        scratch.emit_span(placed, span, placer, buf, scene);
        if placed.row == query.corner_row {
            corner_line = Some(placed);
        }
    }

    if let Some((placed, words)) = corner_line.zip(query.corner.as_deref()) {
        let chars = usize::from(query.corner_end.saturating_sub(text.x));
        let after = col.saturating_add(text_run::advance_sixteenths(chars + 1, scale));
        paint_query_corner(scratch, words, placed, after, theme, placer, buf, scene);
    }

    let Some((((x, _), covered), line)) = query.caret.as_ref().zip(caret_line) else {
        return;
    };
    if !cells.contains(x) {
        return;
    }

    let style = theme.get(scope::UI_TABLE_QUERY_CURSOR);
    let over = paint::style_rgb(style.fg).or(bare);
    let (Some(block), Some(over)) = (paint::style_rgb(style.bg), over) else {
        return;
    };

    let advance = text_run::advance_sixteenths(usize::from(*x - cells.start), scale);
    let anchor = placer.line(m, area, line, scene);
    let colors = (scratch.faded(block), scratch.faded(over));
    picker::plate_caret(
        col.saturating_add(advance),
        covered,
        scale,
        colors,
        anchor,
        buf,
        scene,
    );
}

/// Draw `ghost` on `scratch`'s query line `placed`, a line after the query's
/// own or the one that an empty query shares, as the StructQueryMenu and
/// JsonQueryInto boards draw their Ghost Lines.
///
/// A 2 px bar in `ui.text.disabled`'s foreground marks the line's left edge,
/// where a clause's tint draws its accent, and the line's number draws in the
/// gutter's muted color. The text draws where the query's text does, italic
/// in `ui.text.disabled`'s foreground, cut at the chars of the query's lines
/// that fit the frame. Each color fades as the pane's colors do.
///
/// A `corner`, the query's corner label, ends the line past its text, which
/// the first ghost of a blank query carries as the head's first line.
#[allow(clippy::too_many_arguments)]
fn paint_ghost_px(
    scratch: &Scratch<'_>,
    ghost: &GhostLine,
    placed: PlacedRow,
    corner: Option<&str>,
    theme: &Theme,
    placer: &mut Placer,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let look = scratch.look;
    let (m, area) = (&look.metrics, look.area);
    let ink = {
        let disabled = paint::style_rgb(theme.get(scope::UI_TEXT_DISABLED).fg);
        scratch.faded(disabled.unwrap_or(scratch.fallback))
    };

    let accent = PixelBar {
        x: i16::try_from(m.px_cols(look.inner()[0])).unwrap_or(i16::MAX),
        y: placed.top,
        width: m.cols(CLAUSE_ACCENT_PX),
        height: m.px_rows16(placed.height),
        color: ink,
        radius: 0,
        corners: 0,
    };
    pixel_rows::bar(placer, m, area, &accent, buf, scene);

    let anchor = placer.line(m, area, placed.line, scene);
    let mut gutter = QueryGutter::new(scratch, theme);
    let muted = gutter.muted;
    gutter.number(ghost.number, muted, anchor, buf, scene);

    let (col, fit, scale) = query_text_at(look, theme);
    let text = text::clip_to_width(&ghost.text, fit);
    TextRun {
        col: i16::try_from(col).unwrap_or(i16::MAX),
        row: 0,
        scale,
        color: ink,
        bg: None,
        text,
        bold: false,
        italic: true,
        follow: 0,
        anchor: None,
    }
    .render(anchor, buf, scene);

    if let Some(words) = corner {
        let chars = text.chars().count();
        let after = col.saturating_add(text_run::advance_sixteenths(chars + 1, scale));
        paint_query_corner(scratch, words, placed, after, theme, placer, buf, scene);
    }
}

/// Where the text of `look`'s query lines starts, in sixteenths from the
/// pane's left, the chars of it that fit the frame from there, and the scale
/// it draws at.
///
/// The text draws at the Ui size from 43 px into a table view's frame, and at
/// the cell's size from 30 px into a hosted head.
fn query_text_at(look: &TableBox, theme: &Theme) -> (u16, usize, u16) {
    let m = &look.metrics;
    let [left, _, width, _] = look.inner();
    let scale = match look.hosted {
        true => FULL_CELL_SCALE,
        false => theme.type_scale(TypeRole::Ui),
    };
    let text_left = m.px(look.text_left_px());
    let room = m.px_cols(width.saturating_sub(text_left));

    (
        m.px_cols(left + text_left),
        pixel_rows::chars_within(room, scale),
        scale,
    )
}

/// Tint `scratch`'s query line `placed`, whose row the clause of a chip in
/// `style` takes, as the TableRaw board tints a clause's row.
///
/// A bar in the chip's background spans the frame's inner width down the row,
/// and a 2 px bar in its foreground marks the row's left edge, each faded as
/// the pane's colors are. A color with no RGB value draws no bar.
fn tint_clause_px(
    scratch: &Scratch<'_>,
    style: Style,
    placed: PlacedRow,
    placer: &mut Placer,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let look = scratch.look;
    let (m, area) = (&look.metrics, look.area);
    let [left, _, width, _] = look.inner();
    let x = i16::try_from(m.px_cols(left)).unwrap_or(i16::MAX);

    let marks = [
        (style.bg, m.px_cols(width)),
        (style.fg, m.cols(CLAUSE_ACCENT_PX)),
    ];
    for (color, width) in marks {
        let Some(rgb) = paint::style_rgb(color) else {
            continue;
        };
        let mark = PixelBar {
            x,
            y: placed.top,
            width,
            height: m.px_rows16(placed.height),
            color: scratch.faded(rgb),
            radius: 0,
            corners: 0,
        };
        pixel_rows::bar(placer, m, area, &mark, buf, scene);
    }
}

/// Draw `words`, the Query Editor's corner label, at the right end of
/// `scratch`'s query line `placed`, where the TableRaw and StructQueryFilter
/// boards label the query's language.
///
/// The words draw at the Small size in `ui.table.chip.close`'s foreground,
/// faded as the pane's colors are, and end 8 px inside the frame's inner
/// right, or 10 px inside a hosted head's. They draw only where they start at
/// or past `after`, which stands one char of the query's text past the line's
/// text, so a frame too narrow to hold them draws none.
#[allow(clippy::too_many_arguments)]
fn paint_query_corner(
    scratch: &Scratch<'_>,
    words: &str,
    placed: PlacedRow,
    after: u16,
    theme: &Theme,
    placer: &mut Placer,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let look = scratch.look;
    let (m, area) = (&look.metrics, look.area);
    let [left, _, width, _] = look.inner();
    let scale = theme.type_scale(TypeRole::Small);
    let end = m.px_cols((left + width).saturating_sub(m.px(look.corner_right_px())));
    let Some(start) = end
        .checked_sub(text_run::advance_sixteenths(words.chars().count(), scale))
        .filter(|&start| start >= after)
    else {
        return;
    };

    let fg = paint::style_rgb(theme.get(scope::UI_TABLE_CHIP_CLOSE).fg);
    let anchor = placer.line(m, area, placed.line, scene);
    TextRun {
        col: i16::try_from(start).unwrap_or(i16::MAX),
        row: 0,
        scale,
        color: scratch.faded(fg.unwrap_or(scratch.fallback)),
        bg: None,
        text: words,
        bold: false,
        italic: false,
        follow: 0,
        anchor: None,
    }
    .render(anchor, buf, scene);
}

/// Draw the words, chips, and view switch that open `scratch`'s chip strip row
/// `placed`, as the TableRaw board sets them, and answer the px past them and
/// the gap after them, where the strip's hint may start.
///
/// The chips are the first of `state`'s chips that `fit` takes, and a count of
/// the rest follows them. The pieces draw at the Caption size from 8 px into
/// the frame, 6 px apart, and the word `sort` stands a further 8 px off the
/// piece before it. A word and the count draw in `ui.text.muted`. A table
/// view's strip draws the chips that its cell form fit, and the count keeps the
/// chars that end 6 px short of the grid's cell where the cell form's view
/// switch starts. A structured table's view switch follows them by
/// [`paint_view_px`] when the cell form fit it.
///
/// A chip is a box 16 px tall with 4 px corners, centered in the strip by
/// [`chip_drop`], in its scope's background. Its label starts 6 px into the
/// box in the scope's foreground, its close mark 8 px past the label in
/// `ui.table.chip.close`'s, and the box ends 6 px past the mark. A chip that is
/// not [`Chip::closable`] ends 6 px past its label, with no mark and no hit.
/// Each color fades as the pane's colors do, and a background with no RGB value
/// draws no box.
///
/// A hosted head's row sets its pieces as the StructQueryFilter board does.
/// They start 10 px in, with no word before them, and each close mark stands
/// 6 px past its label in `ui.text.muted`'s foreground. Its chips and their
/// count end 6 px short of the px that `fit` gives, where the row's right side
/// starts. The pieces of a head that scans stand 10 px apart and end 10 px short
/// of it, as the JsonQueryLarge board sets them.
///
/// Each close mark goes into `hits` with [`STRIP_CLOSE_SLACK_PX`] at each
/// side, and the view switch's halves by their boxes.
#[allow(clippy::too_many_arguments)]
fn paint_strip_px(
    scratch: &Scratch<'_>,
    state: &TableState,
    fit: ChipFit,
    placed: PlacedRow,
    theme: &Theme,
    placer: &mut Placer,
    buf: &mut Buffer,
    scene: &mut ApcScene,
    hits: &mut Vec<(StripHit, u32, u32)>,
) -> u32 {
    let chips = &state.chips;
    let look = scratch.look;
    let (m, area) = (&look.metrics, look.area);
    let scale = theme.type_scale(TypeRole::Caption);
    let text_px = |text: &str| {
        let advance = text_run::advance_sixteenths(text.chars().count(), scale);
        (u32::from(advance) * u32::from(m.cell[0])).div_ceil(16)
    };
    let fg = |style: Style| scratch.faded(paint::style_rgb(style.fg).unwrap_or(scratch.fallback));
    let (pad, gap) = (m.px(STRIP_CHIP_PAD_PX), m.px(look.strip_gap_px()));

    let text_style = theme.get(scope::UI_TEXT);
    let muted = fg(theme.get(scope::UI_TEXT_MUTED));
    let close = theme.get(match look.hosted {
        true => scope::UI_TEXT_MUTED,
        false => scope::UI_TABLE_CHIP_CLOSE,
    });
    let left = look.inner()[0];
    let (shown, limit) = match fit {
        ChipFit::Cells(strip) => (strip.shown, None),
        ChipFit::Before(edge) => (chips.len(), Some(edge.saturating_sub(gap))),
    };
    let mut pen = left + m.px(look.strip_pad_px());
    let mut drawn = 0;
    for (index, (word, chip)) in worded(chips).take(shown).enumerate() {
        let word = word.filter(|_| !look.hosted);
        let margin = match (word, chip.kind) {
            (Some(_), ChipKind::Sort) => m.px(STRIP_SORT_MARGIN_PX),
            _ => 0,
        };
        let start = pen + margin + word.map_or(0, |word| text_px(word) + gap);
        let label_end = start + pad + text_px(&chip.label);
        let close_at = chip.closable.then(|| label_end + m.px(look.close_gap_px()));
        let end = close_at.map_or(label_end, |at| at + text_px("\u{d7}")) + pad;
        if limit.is_some_and(|limit| end > limit) {
            break;
        }

        if let Some(word) = word {
            let anchor = placer.line(m, area, placed.line, scene);
            strip_run(m.px_cols(pen + margin), word, muted, scale).render(anchor, buf, scene);
        }
        let style = text_style.patch(theme.get(chip_scope(chip.kind)));
        if let Some(rgb) = paint::style_rgb(style.bg) {
            let cols = m.px_cols(start)..m.px_cols(end);
            let chip_box = chip_box(look, &placed, cols, scratch.faded(rgb));
            pixel_rows::bar(placer, m, area, &chip_box, buf, scene);
        }

        let anchor = placer.line(m, area, placed.line, scene);
        let label = strip_run(m.px_cols(start + pad), &chip.label, fg(style), scale);
        label.render(anchor, buf, scene);
        if let Some(close_at) = close_at {
            let mark = strip_run(m.px_cols(close_at), "\u{d7}", fg(style.patch(close)), scale);
            mark.render(anchor, buf, scene);
            let slack = m.px(STRIP_CLOSE_SLACK_PX);
            let mark_end = close_at + text_px("\u{d7}") + slack;
            hits.push((StripHit::CloseChip(index), close_at - slack, mark_end));
        }

        pen = end + gap;
        drawn = index + 1;
    }

    let more = chips.len().saturating_sub(drawn);
    if more > 0 {
        let room_end = match fit {
            ChipFit::Cells(strip) => {
                let skipped = usize::from(strip.end.saturating_sub(1));
                m.px_cols(left)
                    .saturating_add(text_run::advance_sixteenths(skipped, FULL_CELL_SCALE))
            },
            ChipFit::Before(edge) => m.px_cols(edge),
        };
        let room = room_end.saturating_sub(m.px_cols(pen + gap));
        let fits = pixel_rows::chars_within(room, scale);
        let count: String = format!("+{more}").chars().take(fits).collect();
        if !count.is_empty() {
            let anchor = placer.line(m, area, placed.line, scene);
            strip_run(m.px_cols(pen), &count, muted, scale).render(anchor, buf, scene);
            pen += text_px(&count) + gap;
        }
    }

    let ChipFit::Cells(strip) = fit else {
        return pen;
    };
    if strip.view_end == strip.end {
        return pen;
    }
    paint_view_px(
        scratch,
        state.layout,
        placed,
        pen,
        theme,
        placer,
        buf,
        scene,
        hits,
    )
}

/// Draw the view switch of `scratch`'s chip strip row `placed` from px `pen`,
/// as the StructRaw board sets it, and answer the px past it and the gap after
/// it.
///
/// The muted word `view` stands 8 px off `pen` at the Caption size. 6 px past
/// it the switch is one box 16 px tall, centered in the strip by [`chip_drop`],
/// with its outer corners rounded at 4 px. Its halves read `tree` and `table` 6 px in
/// from each end, the half of `layout` in `ui.table.view.on` and the other in
/// `ui.table.view.off`. Each color fades as the pane's colors do, and a
/// background with no RGB value draws no fill. Each half goes into `hits` by
/// its box.
#[allow(clippy::too_many_arguments)]
fn paint_view_px(
    scratch: &Scratch<'_>,
    layout: TableLayout,
    placed: PlacedRow,
    pen: u32,
    theme: &Theme,
    placer: &mut Placer,
    buf: &mut Buffer,
    scene: &mut ApcScene,
    hits: &mut Vec<(StripHit, u32, u32)>,
) -> u32 {
    let look = scratch.look;
    let (m, area) = (&look.metrics, look.area);
    let scale = theme.type_scale(TypeRole::Caption);
    let text_px = |text: &str| {
        let advance = text_run::advance_sixteenths(text.chars().count(), scale);
        (u32::from(advance) * u32::from(m.cell[0])).div_ceil(16)
    };
    let fg = |style: Style| scratch.faded(paint::style_rgb(style.fg).unwrap_or(scratch.fallback));
    let (pad, gap) = (m.px(STRIP_CHIP_PAD_PX), m.px(STRIP_GAP_PX));

    let mut pen = pen + m.px(STRIP_VIEW_MARGIN_PX);
    let muted = fg(theme.get(scope::UI_TEXT_MUTED));
    let anchor = placer.line(m, area, placed.line, scene);
    strip_run(m.px_cols(pen), "view", muted, scale).render(anchor, buf, scene);
    pen += text_px("view") + gap;

    let text_style = theme.get(scope::UI_TEXT);
    let halves = [
        (
            "tree",
            TableLayout::Tree,
            CORNER_TOP_LEFT | CORNER_BOTTOM_LEFT,
        ),
        (
            "table",
            TableLayout::Grid,
            CORNER_TOP_RIGHT | CORNER_BOTTOM_RIGHT,
        ),
    ];
    for (word, shown, corners) in halves {
        let style = text_style.patch(theme.get(view_scope(shown == layout)));
        let end = pen + pad + text_px(word) + pad;
        if let Some(rgb) = paint::style_rgb(style.bg) {
            let x = m.px_cols(pen);
            let half = PixelBar {
                x: i16::try_from(x).unwrap_or(i16::MAX),
                y: placed.top + chip_drop(look),
                width: m.px_cols(end) - x,
                height: m.rows16(STRIP_CHIP_PX),
                color: scratch.faded(rgb),
                radius: STRIP_CHIP_RADIUS,
                corners,
            };
            pixel_rows::bar(placer, m, area, &half, buf, scene);
        }

        let anchor = placer.line(m, area, placed.line, scene);
        strip_run(m.px_cols(pen + pad), word, fg(style), scale).render(anchor, buf, scene);
        hits.push((StripHit::Layout(shown), pen, end));
        pen = end;
    }
    pen + gap
}

/// The physical px from the top of `look`'s chip strip to its chips' boxes,
/// which centers a box in the strip's band, 4 px down in a table view's 24 px,
/// 5 px down in a hosted head's 26 px, and 7 px down in the 30 px of one that
/// scans.
fn chip_drop(look: &TableBox) -> u32 {
    let band = look.strip_px().saturating_sub(STRIP_CHIP_PX);
    look.metrics.px(band / 2)
}

/// The box of a pixel strip chip in `rgb` on `placed`, a chip strip row of
/// `look`, over `cols`, the sixteenths from the area's left it spans.
///
/// The box stands [`STRIP_CHIP_PX`] tall in the middle of the strip's band, as
/// [`chip_drop`] places it, with the strip chip's corner radius. A hosted
/// head's chip row draws the chip of a `set`'s preview in one too.
pub(crate) fn chip_box(
    look: &TableBox,
    placed: &PlacedRow,
    cols: Range<u16>,
    rgb: [u8; 3],
) -> PixelBar {
    PixelBar {
        x: i16::try_from(cols.start).unwrap_or(i16::MAX),
        y: placed.top + chip_drop(look),
        width: cols.end.saturating_sub(cols.start),
        height: look.metrics.rows16(STRIP_CHIP_PX),
        color: rgb,
        radius: STRIP_CHIP_RADIUS,
        corners: 0,
    }
}

/// Draw the hint, row count, and Capability Strip that close `scratch`'s chip
/// strip row `placed` against the frame's right, as the TableRaw board sets
/// them, and answer the rings of the Capability Strip's unlit words, which go
/// out after the frame.
///
/// The pieces stand 6 px apart, and the last ends 8 px inside the frame. The
/// Capability Strip comes first from the right, as many of its words as the
/// cell form fit, by [`paint_capabilities_px`]. Its `edit` is lit when `state`
/// is `editable`. Left of it the count of `state`'s rows draws at the Caption
/// size in `ui.table.count`, with its notes in the `ui.table.cell.mixed`
/// foreground and a relation's run time 6 px after them at the Small size in
/// `ui.text.muted`, between two rules in `ui.table.strip.rule`. A rule is 1 px
/// wide and 12 px tall, 6 px under the strip's top. The count and its rules
/// draw only when the cell form fit the count, as `strip` says, and the notes
/// read as the cell form words them.
///
/// The hint ends 6 px left of the pieces, at the Small size in
/// `ui.table.chip.close`'s foreground, with a key in `ui.data.strip.key`'s
/// foreground, as [`strip_hint`] gives it. It keeps as many chars as fit from
/// px `left_end`, where the strip's opening pieces leave off, and draws only
/// when [`HINT_MIN`] or more of them fit. Each color fades as the pane's colors
/// do, and a rule with no RGB value draws no bar.
#[allow(clippy::too_many_arguments)]
fn paint_strip_end_px(
    scratch: &Scratch<'_>,
    state: &TableState,
    editable: bool,
    strip: StripCells,
    placed: PlacedRow,
    left_end: u32,
    theme: &Theme,
    placer: &mut Placer,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) -> Vec<WordRing> {
    let look = scratch.look;
    let (m, area) = (&look.metrics, look.area);
    let cell = u32::from(m.cell[0]);
    let advance_px = |chars: usize, scale: u16| {
        (u32::from(text_run::advance_sixteenths(chars, scale)) * cell).div_ceil(16)
    };
    let fg = |style: Style| scratch.faded(paint::style_rgb(style.fg).unwrap_or(scratch.fallback));
    let rule = paint::style_rgb(strip_rule_style(theme).fg).map(|rgb| scratch.faded(rgb));
    let rule_at = |x: u32, color| PixelBar {
        x: i16::try_from(m.px_cols(x)).unwrap_or(i16::MAX),
        y: placed.top + m.px(STRIP_RULE_DROP_PX),
        width: m.cols(1),
        height: m.rows16(STRIP_RULE_PX),
        color,
        radius: 0,
        corners: 0,
    };
    let gap = m.px(STRIP_GAP_PX);
    let [left, _, width, _] = look.inner();
    // The pen stands where the next piece to the left ends.
    let mut pen = (left + width).saturating_sub(m.px(look.strip_pad_px()));

    let mut rings = Vec::new();
    if strip.entries > 0 {
        let (start, unlit) = paint_capabilities_px(
            scratch,
            editable,
            strip.entries,
            placed,
            pen,
            theme,
            placer,
            buf,
            scene,
        );
        pen = start.saturating_sub(gap);
        rings = unlit;
    }

    if strip.row_count < strip.capabilities {
        let (count, notes) = table::count_text(state);
        let notes = notes_text(&notes, strip.notes);
        let time = relation::run_time_text(state);
        let (count_style, notes_style) = count_styles(theme);
        let (scale, small) = (
            theme.type_scale(TypeRole::Caption),
            theme.type_scale(TypeRole::Small),
        );
        let counted = count.chars().count();
        let count_px = advance_px(counted + notes.chars().count(), scale);
        let time_px = time
            .as_ref()
            .map_or(0, |time| gap + advance_px(time.chars().count(), small));

        let right_rule = pen.saturating_sub(m.px(1));
        let start = right_rule
            .saturating_sub(gap)
            .saturating_sub(count_px + time_px);
        let left_rule = start.saturating_sub(gap).saturating_sub(m.px(1));
        if let Some(color) = rule {
            for x in [left_rule, right_rule] {
                pixel_rows::bar(placer, m, area, &rule_at(x, color), buf, scene);
            }
        }

        let col = m.px_cols(start);
        let anchor = placer.line(m, area, placed.line, scene);
        strip_run(col, &count, fg(count_style), scale).render(anchor, buf, scene);
        if !notes.is_empty() {
            let col = col.saturating_add(text_run::advance_sixteenths(counted, scale));
            strip_run(col, &notes, fg(notes_style), scale).render(anchor, buf, scene);
        }
        if let Some(time) = &time {
            let col = m.px_cols(start + count_px + gap);
            let muted = fg(theme.get(scope::UI_TEXT_MUTED));
            strip_run(col, time, muted, small).render(anchor, buf, scene);
        }
        pen = left_rule.saturating_sub(gap);
    }

    let scale = theme.type_scale(TypeRole::Small);
    let room = m.px_cols(pen).saturating_sub(m.px_cols(left_end));
    let fit = pixel_rows::chars_within(room, scale);
    if fit < usize::from(HINT_MIN) {
        return rings;
    }
    let (key_chars, hint) = strip_hint(state);
    let hint = fitted(&hint, fit);
    let start = pen.saturating_sub(advance_px(hint.chars().count(), scale));
    let style = theme
        .get(scope::UI_TEXT_DISABLED)
        .patch(theme.get(scope::UI_TABLE_CHIP_CLOSE));
    let key_style = Style {
        fg: theme.get(scope::UI_DATA_STRIP_KEY).fg,
        ..style
    };

    let (key, words) = split_at_char(&hint, key_chars);
    let col = m.px_cols(start);
    let words_col = col.saturating_add(text_run::advance_sixteenths(key.chars().count(), scale));
    let anchor = placer.line(m, area, placed.line, scene);
    for (col, text, style) in [(col, key, key_style), (words_col, words, style)] {
        if !text.is_empty() {
            strip_run(col, text, fg(style), scale).render(anchor, buf, scene);
        }
    }
    rings
}

/// Draw the last `entries` words of the Capability Strip on `scratch`'s chip
/// strip row `placed`, right to left from px `right`, as the TableRaw board
/// sets them, and answer the px the first of them starts at, with the rings of
/// the words the table cannot do.
///
/// Each word stands in a box 14 px tall with 4 px corners, 5 px under the
/// strip's top, its text 4 px into the box at the Small size, and the boxes
/// stand 4 px apart. The table can do every word but `edit`, and `edit` too
/// when it is `editable`. A word the table can do fills its box with
/// `ui.table.capability.on`'s background and reads in its foreground. One it
/// cannot do reads in `ui.table.capability.off`'s foreground, struck through by
/// a 1 px bar 7 px under the box's top in the word's color, and its box takes
/// a ring in `ui.table.strip.rule`, which the caller draws after the frame.
/// Each color fades as the pane's colors do, and a fill or ring with no RGB
/// value draws nothing.
#[allow(clippy::too_many_arguments)]
fn paint_capabilities_px(
    scratch: &Scratch<'_>,
    editable: bool,
    entries: usize,
    placed: PlacedRow,
    right: u32,
    theme: &Theme,
    placer: &mut Placer,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) -> (u32, Vec<WordRing>) {
    let look = scratch.look;
    let (m, area) = (&look.metrics, look.area);
    let scale = theme.type_scale(TypeRole::Small);
    let text_style = theme.get(scope::UI_TEXT);
    let ring = paint::style_rgb(strip_rule_style(theme).fg).map(|rgb| scratch.faded(rgb));
    let (pad, top) = (
        m.px(CAPABILITY_PAD_PX),
        placed.top + m.px(CAPABILITY_DROP_PX),
    );

    let (mut start, mut end) = (right, right);
    let mut rings = Vec::new();
    for (name, lit) in table::capabilities(editable)
        .into_iter()
        .rev()
        .take(entries)
    {
        let style = text_style.patch(theme.get(capability_scope(lit)));
        let color = scratch.faded(paint::style_rgb(style.fg).unwrap_or(scratch.fallback));
        let advance = text_run::advance_sixteenths(name.chars().count(), scale);
        let text = (u32::from(advance) * u32::from(m.cell[0])).div_ceil(16);
        start = end.saturating_sub(text + 2 * pad);
        let col = m.px_cols(start + pad);

        if lit {
            if let Some(fill) = paint::style_rgb(style.bg) {
                let x = m.px_cols(start);
                let word_box = PixelBar {
                    x: i16::try_from(x).unwrap_or(i16::MAX),
                    y: top,
                    width: m.px_cols(end) - x,
                    height: m.rows16(CAPABILITY_PX),
                    color: scratch.faded(fill),
                    radius: STRIP_CHIP_RADIUS,
                    corners: 0,
                };
                pixel_rows::bar(placer, m, area, &word_box, buf, scene);
            }
        } else {
            if let Some(color) = ring {
                rings.push(WordRing {
                    x: start..end,
                    top,
                    color,
                });
            }
            let strike = PixelBar {
                x: i16::try_from(col).unwrap_or(i16::MAX),
                y: top + m.px(CAPABILITY_STRIKE_PX),
                width: advance,
                height: m.rows16(1),
                color,
                radius: 0,
                corners: 0,
            };
            pixel_rows::bar(placer, m, area, &strike, buf, scene);
        }

        let anchor = placer.line(m, area, placed.line, scene);
        strip_run(col, name, color, scale).render(anchor, buf, scene);
        end = start.saturating_sub(m.px(CAPABILITY_GAP_PX));
    }
    (start, rings)
}

/// A run of `text` at `col` sixteenths in on a chip strip's line or an Import
/// Notice's, at `scale` in `color`.
fn strip_run(col: u16, text: &str, color: [u8; 3], scale: u16) -> TextRun<'_> {
    TextRun {
        col: i16::try_from(col).unwrap_or(i16::MAX),
        row: 0,
        scale,
        color,
        bg: None,
        text,
        bold: false,
        italic: false,
        follow: 0,
        anchor: None,
    }
}

/// Draw the header and body rows of `state`'s grid in `columns`, where
/// `scratch`'s [`TableBox`] places the rows of `regions`, as the TableRaw
/// board sets them.
///
/// The header draws by [`paint_header_px`]. A `grid_focused` grid then fills
/// its cursor's row and cell by [`paint_cursor_px`]. Each body row draws its
/// number from 1 at the Small size in the [`row_number_style`], ending 8 px
/// short of the 34 px lead's end, then a run per column of its cell's text at
/// the Ui size, in the style of what the cell holds, 6 px inside the column and
/// flush right in a column of numbers. Each color fades as the pane's colors
/// do.
///
/// A cell's text fits its column by [`PxColumn::fit`], so a text longer than
/// the column's chars ends in U+2026 at the column's right pad. The cell under
/// an open cell editor draws no text, since stoatty draws every run after every
/// bar and [`paint_cell_edit_px`] draws the typed value there.
///
/// A record or a list in a grid that [`TableState::previews`] them draws its
/// [`shape::preview`] in the column's chars instead, a run per part in the
/// style of its role, the first 6 px inside the column and each next where the
/// one before it ends.
///
/// A row with a nested value leads its number with the mark [`row_mark`] gives
/// it in the same run. Where that run would start left of the frame's inner
/// left, the mark's space is left out. A run that would pass
/// [`TableBox::lead_limit`] is left out whole.
///
/// The body's lines run from the scroll's, each at its [`TableBox::line_top`],
/// so the detail rows of the open row take lines of their own under it, each
/// drawn by [`draw_detail_px`] over the block [`paint_detail_block_px`] draws
/// before the cursor.
///
/// A `grid_focused` grid's Column Menu draws over the rows last, by
/// [`paint_menu_px`].
///
/// A result with no rows draws the [`no_rows_message`] on the first body row
/// instead, muted, from 34 px into the frame and cut at its inner right. A
/// `grid_focused` grid's Column Menu draws over the message as over rows,
/// since an empty result keeps its columns and an open menu holds the keys.
#[allow(clippy::too_many_arguments)]
fn paint_grid_px(
    scratch: &Scratch<'_>,
    state: &TableState,
    regions: TableRegions,
    columns: &[PxColumn],
    grid_focused: bool,
    theme: &Theme,
    placer: &mut Placer,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let look = scratch.look;
    let header = look
        .placed_rows(regions)
        .find(|placed| placed.row == regions.header.y);
    if let Some(header) = header {
        paint_header_px(scratch, state, header, columns, theme, placer, buf, scene);
    }

    let result = &state.result;
    if result.rows.is_empty() {
        let mut body = look
            .placed_rows(regions)
            .skip_while(|placed| placed.row < regions.body.y);
        if let Some(first) = body.next() {
            paint_no_rows_px(scratch, result, first, theme, placer, buf, scene);
        }
        if grid_focused {
            paint_menu_px(scratch, state, regions, columns, theme, placer, buf, scene);
        }
        return;
    }
    let span = state.detail_span();
    if let Some(span) = span {
        paint_detail_block_px(scratch, span, theme, placer, buf, scene);
    }
    if grid_focused {
        paint_cursor_px(scratch, state, columns, theme, placer, buf, scene);
    }

    let (m, area) = (&look.metrics, look.area);
    let scale = theme.type_scale(TypeRole::Ui);
    let fg = |style: Style| scratch.faded(paint::style_rgb(style.fg).unwrap_or(scratch.fallback));
    let cells = CellStyles::new(theme);
    let previews = state.previews();

    let number_style = row_number_style(theme);
    let number_color = fg(number_style);
    let number_scale = theme.type_scale(TypeRole::Small);
    let lead_end = look.inner()[0] + m.px(TableBox::LEAD_PX);
    let number_end = m.px_cols(lead_end - m.px(ROW_NUMBER_PAD_PX));
    let number_room = number_end.saturating_sub(m.px_cols(look.inner()[0]));
    let number_limit = look.lead_limit();
    let mut number = String::new();

    let editing = state.cell_edit.as_ref().map(|edit| (edit.row, edit.column));
    let offered = add_offer(state, grid_focused);
    for shown in 0..state.px_lines(look.body_rows) {
        let line = state.scroll.0 + usize::from(shown);
        if line >= state.lines() {
            break;
        }
        let anchor = placer.line(m, area, look.line_top(shown, span), scene);
        let (index, detail) = state.line_place(line);
        if let Some(detail) = detail {
            draw_detail_px(
                scratch,
                &state.details[detail],
                offered == Some(detail),
                anchor,
                &cells,
                theme,
                buf,
                scene,
            );
            continue;
        }
        let Some(row) = result.rows.get(index) else {
            break;
        };

        let mark = row_mark(state, index);
        let advance = write_lead_number(&mut number, mark, index + 1, number_room, number_scale);
        if let Some(col) = number_col(number_end, advance, number_limit) {
            grid_run(col, &number, number_color, number_style, number_scale)
                .render(anchor, buf, scene);
        }

        for px in columns {
            if editing == Some((index, px.index)) {
                continue;
            }
            let column = &result.columns[px.index];
            let value = shape::cell(row, column);
            if let Some(value) = previewed(value.as_ref(), previews) {
                let mut col = px.text_span(m).start;
                let room = usize::from(px.chars);
                for run in shape::preview(value, room, |text| text.chars().count()) {
                    let style = cells.preview(run.role);
                    grid_run(col, &run.text, fg(style), style, scale).render(anchor, buf, scene);
                    let advance = text_run::advance_sixteenths(run.text.chars().count(), scale);
                    col = col.saturating_add(advance);
                }
                continue;
            }

            let key = result.keys[px.index];
            let (content, style) = cells.of(value.as_ref(), column, key);
            let content = px.fit(&content);
            let advance = text_run::advance_sixteenths(content.chars().count(), scale);
            let col = aligned_px(px.text_span(m), column, advance, previews);
            grid_run(col, &content, fg(style), style, scale).render(anchor, buf, scene);
        }
    }

    if grid_focused {
        paint_menu_px(scratch, state, regions, columns, theme, placer, buf, scene);
    }
}

/// Write row number `ordinal` after its `mark` into `text`, and answer the
/// run's advance at `scale`.
///
/// The mark's space is left out when the run would be wider than `room`, the
/// sixteenths from the frame's inner left to the number's end, so a long
/// number keeps its mark inside the frame.
fn write_lead_number(
    text: &mut String,
    mark: Option<&str>,
    ordinal: usize,
    room: u16,
    scale: u16,
) -> u16 {
    text.clear();
    text.push_str(mark.unwrap_or_default());
    write!(text, "{ordinal}").expect("writing to a String is infallible");
    let advance = text_run::advance_sixteenths(text.chars().count(), scale);

    match mark {
        Some(mark) if advance > room => {
            text.replace_range(..mark.len(), mark.trim_end());
            text_run::advance_sixteenths(text.chars().count(), scale)
        },
        _ => advance,
    }
}

/// Where a number `advance` sixteenths long starts to end at `end`, or `None`
/// where it would pass `limit`.
///
/// A number longer than the room before `end` starts at the pane's left and
/// passes `end`.
fn number_col(end: u16, advance: u16, limit: u16) -> Option<u16> {
    let col = end.saturating_sub(advance);
    (col + advance <= limit).then_some(col)
}

/// Draw the detail block of `span` under the open row of `scratch`'s pixel
/// grid, in `ui.table.detail`'s colors.
///
/// One bar of the frame's inner width fills the block in the scope's
/// background, from the pad over its first shown row to the pad under its
/// last, each pad drawing only where [`DetailSpan`] says its row shows. One bar
/// [`DETAIL_ACCENT_PX`] wide draws the accent at the frame's inner left over
/// the same height, in the scope's foreground. Each color fades as the pane's
/// colors do, and a color with no RGB value draws no bar.
fn paint_detail_block_px(
    scratch: &Scratch<'_>,
    span: DetailSpan,
    theme: &Theme,
    placer: &mut Placer,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let look = scratch.look;
    let m = &look.metrics;
    let pad = m.px(TableBox::DETAIL_PAD_PX);
    let top = look.line_top(span.first, Some(span)) - if span.starts { pad } else { 0 };
    let bottom =
        look.line_top(span.end - 1, Some(span)) + m.px(ROW_PX) + if span.ends { pad } else { 0 };
    let [left, _, width, _] = look.inner();

    let block = theme.get(scope::UI_TABLE_DETAIL);
    for (color, px) in [(block.bg, width), (block.fg, m.px(DETAIL_ACCENT_PX))] {
        let Some(rgb) = paint::style_rgb(color) else {
            continue;
        };
        let bar = PixelBar {
            x: i16::try_from(m.px_cols(left)).unwrap_or(i16::MAX),
            y: top,
            width: m.px_cols(px),
            height: m.px_rows16(bottom - top),
            color: scratch.faded(rgb),
            radius: 0,
            corners: 0,
        };
        pixel_rows::bar(placer, m, look.area, &bar, buf, scene);
    }
}

/// Draw detail row `row` of the open row on the line of `anchor`, at the
/// StructTable board's offsets into `scratch`'s frame.
///
/// The label reads at the Ui size in the tree's key color, [`DETAIL_OWN_PX`]
/// in on a column's own row and [`DETAIL_PART_PX`] on a part's, and the type
/// at the Small size in the header's type color, [`DETAIL_KIND_PX`] in, each
/// fitted to the px before what follows it. The value's [`shape::preview`]
/// reads at the Ui size from [`DETAIL_VALUE_PX`] in, a run per part in the
/// style of its role. All three end at the latest a column's pad inside the
/// frame's inner right, and one that starts past it draws nothing. Each color
/// fades as the pane's colors do.
///
/// The row [`add_offer`] picks, when `offer` holds, draws [`DETAIL_ADD`] at
/// the Small size [`DETAIL_ADD_PX`] after the value, in `ui.table.detail`'s
/// foreground or the pane's text color where the theme leaves it unset, and
/// leaves the words off where they would pass the value's bound.
#[allow(clippy::too_many_arguments)]
fn draw_detail_px(
    scratch: &Scratch<'_>,
    row: &DetailRow,
    offer: bool,
    anchor: Rect,
    styles: &CellStyles,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let m = &scratch.look.metrics;
    let [left, _, width, _] = scratch.look.inner();
    let (ui, small) = (
        theme.type_scale(TypeRole::Ui),
        theme.type_scale(TypeRole::Small),
    );
    let at = |board_px: u16| left + m.px(board_px);
    let label_at = match row.depth {
        0 => DETAIL_OWN_PX,
        _ => DETAIL_PART_PX,
    };
    let bound = (left + width).saturating_sub(m.px(TableBox::CELL_PAD_PX));
    let label_span = at(label_at)..at(DETAIL_KIND_PX - DETAIL_SPACE_PX).min(bound);
    let kind_span = at(DETAIL_KIND_PX)..at(DETAIL_VALUE_PX - DETAIL_SPACE_PX).min(bound);
    let texts = [
        (label_span, row.label.as_str(), styles.field, ui),
        (
            kind_span,
            row.kind.as_str(),
            header_type_style(theme),
            small,
        ),
    ];
    draw_tree_texts(scratch, anchor, &texts, buf, scene);

    let Some(value) = &row.value else {
        return;
    };
    let mut col = m.px_cols(at(DETAIL_VALUE_PX));
    let end = m.px_cols(bound);
    let room = pixel_rows::chars_within(end.saturating_sub(col), ui);
    for run in shape::preview(value, room, |text| text.chars().count()) {
        let style = styles.preview(run.role);
        let color = scratch.faded(paint::style_rgb(style.fg).unwrap_or(scratch.fallback));
        grid_run(col, &run.text, color, style, ui).render(anchor, buf, scene);
        col = col.saturating_add(text_run::advance_sixteenths(run.text.chars().count(), ui));
    }

    let add_col = col.saturating_add(m.cols(DETAIL_ADD_PX));
    let add_end = add_col.saturating_add(text_run::advance_sixteenths(
        DETAIL_ADD.chars().count(),
        small,
    ));
    if offer && add_end <= end {
        let fg = theme.get(scope::UI_TABLE_DETAIL).fg;
        let color = scratch.faded(paint::style_rgb(fg).unwrap_or(scratch.fallback));
        grid_run(add_col, DETAIL_ADD, color, Style::default(), small).render(anchor, buf, scene);
    }
}

/// Fill the cursor's line of `state`'s pixel grid across `scratch`'s frame in
/// `ui.table.row.cursor`'s background, then the cursor's cell across its
/// column of `columns`, pads included, in `ui.table.column.cursor`'s, where
/// the grid shows them.
///
/// The cell's bar goes out after the row's, so the cell's color draws over the
/// row's. Each color fades as the pane's colors do, and a background with no
/// RGB value draws no bar. A cursor on its row's number fills the row alone. A
/// cursor on a detail row fills the open row's line, and its own line from the
/// block's accent to the frame's inner right.
fn paint_cursor_px(
    scratch: &Scratch<'_>,
    state: &TableState,
    columns: &[PxColumn],
    theme: &Theme,
    placer: &mut Placer,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let look = scratch.look;
    let (m, area) = (&look.metrics, look.area);
    let (span, lines) = (state.detail_span(), state.px_lines(look.body_rows));
    let [left, _, width, _] = look.inner();

    let top = shown_row(state, state.cursor.0, lines).map(|shown| look.line_top(shown, span));
    let row = top.map(|top| {
        let row = (m.px_cols(left), m.px_cols(width));
        (row, top, scope::UI_TABLE_ROW_CURSOR)
    });
    let cell = top
        .filter(|_| state.spot == GridSpot::Cell)
        .and_then(|top| {
            let px = columns.iter().find(|px| px.index == state.cursor.1)?;
            let (x, end) = (m.px_cols(px.left), m.px_cols(px.left + px.width));
            Some((
                (x, end.saturating_sub(x)),
                top,
                scope::UI_TABLE_COLUMN_CURSOR,
            ))
        });
    let detail = state
        .detail()
        .and_then(|_| state.cursor_line().checked_sub(state.scroll.0))
        .and_then(|shown| u16::try_from(shown).ok())
        .filter(|&shown| shown < lines)
        .map(|shown| {
            let x = m.px_cols(left + m.px(DETAIL_ACCENT_PX));
            let end = m.px_cols(left + width);
            let top = look.line_top(shown, span);
            ((x, end.saturating_sub(x)), top, scope::UI_TABLE_ROW_CURSOR)
        });

    for ((x, width), top, scope) in [row, cell, detail].into_iter().flatten() {
        let Some(rgb) = paint::style_rgb(theme.get(scope).bg) else {
            continue;
        };
        let fill = PixelBar {
            x: i16::try_from(x).unwrap_or(i16::MAX),
            y: top,
            width,
            height: m.px_rows16(m.px(ROW_PX)),
            color: scratch.faded(rgb),
            radius: 0,
            corners: 0,
        };
        pixel_rows::bar(placer, m, area, &fill, buf, scene);
    }
}

/// Draw table `state`'s cell editor over its cell of `scratch`'s pixel grid,
/// where the grid's body lines show the cell's row and `columns` its column.
///
/// [`EditBox::draw`] draws it over the cell's box, with its text 6 px in as a
/// cell's text stands.
#[allow(clippy::too_many_arguments)]
fn paint_cell_edit_px(
    scratch: &Scratch<'_>,
    state: &TableState,
    editors: &SlotMap<EditorId, EditorState>,
    columns: &[PxColumn],
    focused: bool,
    theme: &Theme,
    placer: &mut Placer,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let look = scratch.look;
    let Some(edit) = state.cell_edit.as_ref() else {
        return;
    };
    let px = columns.iter().find(|px| px.index == edit.column);
    let top = shown_row(state, edit.row, state.px_lines(look.body_rows))
        .map(|shown| look.line_top(shown, state.detail_span()));
    let (Some(px), Some(top)) = (px, top) else {
        return;
    };

    let slot = EditBox {
        span: px.left..px.left + px.width,
        top,
        height: ROW_PX,
        line: top,
        text: px.text_span(&look.metrics).start,
        chars: px.chars,
    };
    let faded = |rgb| scratch.faded(rgb);
    slot.draw(
        edit, editors, look, focused, faded, theme, placer, buf, scene,
    );
}

/// Where a pixel table draws its cell editor.
pub(crate) struct EditBox {
    /// The px from the pane's left that the cell takes, its pads included.
    pub(crate) span: Range<u32>,
    /// The px down to the cell's top.
    pub(crate) top: u32,
    /// The board px that the cell is tall.
    pub(crate) height: u16,
    /// The px down to the line that the cell's text stands on.
    pub(crate) line: u32,
    /// The sixteenths from the pane's left to the text.
    pub(crate) text: u16,
    /// The chars that the column shows, which the text is cut to.
    pub(crate) chars: u16,
}

impl EditBox {
    /// Draw `edit` over its cell, in the pane that `look` laid out.
    ///
    /// A bar in `ui.table.query`'s background fills the box, as the Query Editor's
    /// box fills. The text typed into the editor of `editors` draws over it as one
    /// Ui run in `ui.text`, the part that [`caret_window`] keeps around the caret.
    /// While the pane has the focus, the caret draws as the Query Editor's does, in
    /// `ui.table.query.cursor`'s colors over the char it stands on. `faded` fades
    /// each color as the pane's colors do.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw(
        &self,
        edit: &CellEdit,
        editors: &SlotMap<EditorId, EditorState>,
        look: &TableBox,
        focused: bool,
        faded: impl Fn([u8; 3]) -> [u8; 3],
        theme: &Theme,
        placer: &mut Placer,
        buf: &mut Buffer,
        scene: &mut ApcScene,
    ) {
        let (m, area) = (&look.metrics, look.area);
        let ground = paint::style_rgb(theme.get(scope::UI_TABLE_QUERY).bg);
        if let Some(rgb) = ground {
            let x = m.px_cols(self.span.start);
            let fill = PixelBar {
                x: i16::try_from(x).unwrap_or(i16::MAX),
                y: self.top,
                width: m.px_cols(self.span.end).saturating_sub(x),
                height: m.rows16(self.height),
                color: faded(rgb),
                radius: 0,
                corners: 0,
            };
            pixel_rows::bar(placer, m, area, &fill, buf, scene);
        }

        let (text, caret) = edit.input.caret_in(editors);
        let (shown, caret) = caret_window(&text, caret, usize::from(self.chars));

        let scale = theme.type_scale(TypeRole::Ui);
        let style = theme.get(scope::UI_TEXT);
        let fallback = paint::style_rgb(Some(render::themed_fg(theme))).unwrap_or([0xff; 3]);
        let color = faded(paint::style_rgb(style.fg).unwrap_or(fallback));
        let anchor = placer.line(m, area, self.line, scene);
        grid_run(self.text, shown, color, style, scale).render(anchor, buf, scene);

        if !focused {
            return;
        }
        let cursor = theme.get(scope::UI_TABLE_QUERY_CURSOR);
        let surface = paint::style_rgb(theme.get(scope::UI_BACKGROUND).bg);
        let over = paint::style_rgb(cursor.fg).or(ground).or(surface);
        let (Some(block), Some(over)) = (paint::style_rgb(cursor.bg), over) else {
            return;
        };

        let covered = shown
            .char_indices()
            .nth(caret)
            .map_or("", |(at, ch)| &shown[at..at + ch.len_utf8()]);
        let advance = text_run::advance_sixteenths(caret, scale);
        picker::plate_caret(
            self.text.saturating_add(advance),
            covered,
            scale,
            (faded(block), faded(over)),
            anchor,
            buf,
            scene,
        );
    }
}

/// The chars of `text` that a column of `room` chars shows for a caret on char
/// `caret`, and the caret's place in them.
///
/// They are chars of the line that the caret stands on. A line that fits the
/// column shows whole. A caret behind one that fills it stands in the cell's right
/// pad, so the widest value of a column opens whole. A longer line shows from its
/// start while the caret's cell fits the column, and past that from the first char
/// that leaves the cell inside.
fn caret_window(text: &str, caret: usize, room: usize) -> (&str, usize) {
    let room = room.max(1);
    let (before, _) = split_at_char(text, caret);
    let start = before.rfind('\n').map_or(0, |at| at + 1);
    let line = text[start..].split('\n').next().unwrap_or_default();
    let caret = before[start..].chars().count();

    let first = match line.chars().count() <= room {
        true => 0,
        false => (caret + 1).saturating_sub(room),
    };
    let (_, rest) = split_at_char(line, first);
    (split_at_char(rest, room).0, caret - first)
}

/// Draw why `result` holds no rows on the pixel grid's first body row `first`,
/// the [`no_rows_message`] at the Ui size in `ui.text.muted` faded as the
/// pane's colors are, from 34 px into `scratch`'s frame and cut at its inner
/// right.
fn paint_no_rows_px(
    scratch: &Scratch<'_>,
    result: &TableResult,
    first: PlacedRow,
    theme: &Theme,
    placer: &mut Placer,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let look = scratch.look;
    let (m, area) = (&look.metrics, look.area);
    let scale = theme.type_scale(TypeRole::Ui);
    let [left, _, width, _] = look.inner();
    let at = m.px_cols(left + m.px(TableBox::LEAD_PX));
    let room = m.px_cols(left + width).saturating_sub(at);
    let message = text::clip_to_width(
        no_rows_message(result),
        pixel_rows::chars_within(room, scale),
    );

    let muted = theme.get(scope::UI_TEXT_MUTED);
    let color = scratch.faded(paint::style_rgb(muted.fg).unwrap_or(scratch.fallback));
    let anchor = placer.line(m, area, first.line, scene);
    grid_run(at, message, color, muted, scale).render(anchor, buf, scene);
}

/// Draw the header row `header` of `state`'s grid over `columns`, as the
/// TableRaw and TableDuck boards set it.
///
/// A band fills the row across the frame by [`paint_header_band_px`].
/// Each column's name draws on it at the Ui size, bold in the header's
/// foreground, 6 px inside the column and flush right in a column of numbers,
/// and ends in U+2026 past the column's chars by [`PxColumn::fit`], as a cell
/// does.
///
/// A column with a [`table::engine_type`] follows its name with the type 5 px
/// after it, at the Small size in the [`header_type_style`], when the two fit
/// the column. The marks of [`table::header_marks`] follow the name, or the
/// type after it, 4 px apart when the whole label fits, [`FILTER_MARK`] in
/// `ui.table.chip.filter`'s foreground and the sort's triangle in
/// `ui.table.chip.sort`'s. Each color fades as the pane's colors do, and a
/// background with no RGB value draws no band.
#[allow(clippy::too_many_arguments)]
fn paint_header_px(
    scratch: &Scratch<'_>,
    state: &TableState,
    header: PlacedRow,
    columns: &[PxColumn],
    theme: &Theme,
    placer: &mut Placer,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let look = scratch.look;
    let (m, area) = (&look.metrics, look.area);
    let scale = theme.type_scale(TypeRole::Ui);
    let fg = |style: Style| scratch.faded(paint::style_rgb(style.fg).unwrap_or(scratch.fallback));
    let style = paint_header_band_px(scratch, header, theme, placer, buf, scene);

    let mark_style = |scope| Style {
        fg: theme.get(scope).fg.or(style.fg),
        ..style
    };
    let (tag_style, small) = (header_type_style(theme), theme.type_scale(TypeRole::Small));
    let (gap, mark, tag_gap) = (
        m.cols(HEADER_MARK_GAP_PX),
        text_run::advance_sixteenths(1, scale),
        m.cols(HEADER_TAG_GAP_PX),
    );
    let anchor = placer.line(m, area, header.line, scene);
    let previews = state.previews();
    for px in columns {
        let column = &state.result.columns[px.index];
        let span = px.text_span(m);
        let room = span.end.saturating_sub(span.start);
        let name = px.fit(&column.name);
        let name_advance = text_run::advance_sixteenths(name.chars().count(), scale);

        let tag = table::engine_type(state, column)
            .map(|tag| {
                let advance = text_run::advance_sixteenths(tag.chars().count(), small);
                (tag, tag_gap.saturating_add(advance))
            })
            .filter(|&(_, advance)| name_advance.saturating_add(advance) <= room);
        let named = name_advance + tag.map_or(0, |(_, advance)| advance);

        let marks = table::header_marks(&state.chips, &column.name);
        let filter = marks
            .filtered
            .then_some((FILTER_MARK, scope::UI_TABLE_CHIP_FILTER));
        let sort = marks.sorted.map(|arrow| (arrow, scope::UI_TABLE_CHIP_SORT));
        let marks_advance =
            (gap + mark) * (u16::from(filter.is_some()) + u16::from(sort.is_some()));
        let marked = named + marks_advance <= room;
        let label = named + if marked { marks_advance } else { 0 };

        let col = aligned_px(span, column, label, previews);
        grid_run(col, &name, fg(style), style, scale).render(anchor, buf, scene);

        let mut pen = col + name_advance;
        if let Some((tag, advance)) = tag {
            grid_run(pen + tag_gap, tag, fg(tag_style), tag_style, small)
                .render(anchor, buf, scene);
            pen += advance;
        }
        if !marked {
            continue;
        }

        for (glyph, scope) in filter.into_iter().chain(sort) {
            let style = mark_style(scope);
            let mut utf8 = [0; 4];
            let glyph = glyph.encode_utf8(&mut utf8);
            grid_run(pen + gap, glyph, fg(style), style, scale).render(anchor, buf, scene);
            pen += gap + mark;
        }
    }
}

/// Fill a pixel table's header row `header` across `scratch`'s frame in the
/// [`header_style`]'s background, and answer the style the header's names
/// take.
///
/// The band fades as the pane's colors do, and a background with no RGB value
/// draws no band.
fn paint_header_band_px(
    scratch: &Scratch<'_>,
    header: PlacedRow,
    theme: &Theme,
    placer: &mut Placer,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) -> Style {
    let look = scratch.look;
    let m = &look.metrics;
    let style = header_style(theme);
    let Some(rgb) = paint::style_rgb(style.bg) else {
        return style;
    };

    let [left, _, width, _] = look.inner();
    let band = PixelBar {
        x: i16::try_from(m.px_cols(left)).unwrap_or(i16::MAX),
        y: header.top,
        width: m.px_cols(width),
        height: m.px_rows16(header.height),
        color: scratch.faded(rgb),
        radius: 0,
        corners: 0,
    };
    pixel_rows::bar(placer, m, look.area, &band, buf, scene);
    style
}

/// Where text `advance` sixteenths wide starts in a pixel grid column's text
/// span `span`, flush right for a column [`flush_right`] picks and flush left
/// otherwise, as [`aligned`] places a cell's text.
fn aligned_px(span: Range<u16>, column: &Column, advance: u16, previews: bool) -> u16 {
    if !flush_right(column, previews) {
        return span.start;
    }
    span.end.saturating_sub(advance).max(span.start)
}

/// A run of a pixel grid's `text` at `col` sixteenths in on its row's line, at
/// `scale` in `color`, bold and italic where `style` sets them.
fn grid_run(col: u16, text: &str, color: [u8; 3], style: Style, scale: u16) -> TextRun<'_> {
    TextRun {
        col: i16::try_from(col).unwrap_or(i16::MAX),
        row: 0,
        scale,
        color,
        bg: None,
        text,
        bold: style.add_modifier.contains(Modifier::BOLD),
        italic: style.add_modifier.contains(Modifier::ITALIC),
        follow: 0,
        anchor: None,
    }
}

/// Draw `state`'s Column Menu over its pixel grid, the cell form's box hung
/// from the left edge of its column of `columns` at the top of the body rows
/// of `regions`.
///
/// The box paints by [`paint_menu_box`] into a grid of its own, which fades as
/// the pane's cells do. Each of its rows draws on a body row, and each of its
/// cells takes a char's advance at the full cell's size. The box is at most
/// the frame's inner width wide and the body's rows tall, and moves left as
/// far as it must to end inside the frame. A column the grid does not show
/// hangs the box from the frame's inner left.
///
/// One bar in the box's surface spans the box under its rows. The bar
/// occludes, so stoatty draws none of the grid's runs and bars beneath it,
/// though it draws every run after every bar. The rows draw only the cells
/// inside the box's border. The border's cells hold the cell form's frame in
/// the surface's own color, which the bar already shows.
#[allow(clippy::too_many_arguments)]
fn paint_menu_px(
    scratch: &Scratch<'_>,
    state: &TableState,
    regions: TableRegions,
    columns: &[PxColumn],
    theme: &Theme,
    placer: &mut Placer,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let Some(menu) = state.menu.as_ref() else {
        return;
    };

    let look = scratch.look;
    let body = Rect::new(0, 1, look.columns(), look.body_rows);
    // `popup_rect` makes a box at least three cells each way, so the grid
    // holds a box that size under row 0 however small the body.
    let mut grid = Buffer::empty(Rect::new(0, 0, body.width.max(3), body.height.max(3) + 1));
    let mut cells_only = ApcScene::new();
    cells_only.set_live(false);
    let Some(rect) = paint_menu_box(state, (0, 0), body, theme, &mut grid, &mut cells_only) else {
        return;
    };

    resolve_reversed(&mut grid);
    if let Some(surface) = scratch.surface.filter(|_| scratch.fade > 0.0) {
        pane::dim_pane_content(&mut grid, rect, surface, scratch.fade);
    }

    let rows: Vec<PlacedRow> = look
        .placed_rows(regions)
        .skip_while(|placed| placed.row < regions.body.y)
        .zip(rect.top()..rect.bottom())
        .map(|(placed, row)| PlacedRow { row, ..placed })
        .collect();
    let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
        return;
    };

    let (m, area) = (&look.metrics, look.area);
    let [inner_left, _, inner_width, _] = look.inner();
    let width = u32::from(rect.width) * u32::from(m.cell[0]);
    let hung = columns
        .iter()
        .find(|px| px.index == menu.column)
        .map_or(inner_left, |px| px.left);
    let col = m.px_cols(hung.min((inner_left + inner_width).saturating_sub(width)));

    let surface = paint::style_rgb(Some(menu_surface(theme)))
        .or(scratch.surface)
        .map(|rgb| scratch.faded(rgb));
    if let Some(color) = surface {
        // stoatty hides what an occluding bar covers where the bar would stand
        // under no nudge, so the bar goes out under none, placed in sixteenths.
        placer.end(scene);
        let (top, bottom) = (m.px_rows16(first.top), m.px_rows16(last.top + last.height));
        Bar {
            x: i16::try_from(col).unwrap_or(i16::MAX),
            y: i16::try_from(top).unwrap_or(i16::MAX),
            width: text_run::advance_sixteenths(usize::from(rect.width), FULL_CELL_SCALE),
            height: bottom - top,
            color,
            radius: 0,
            corners: 0,
        }
        .render_occluding(area, scene);
    }

    let menu_rows = Scratch {
        grid: &grid,
        ..*scratch
    };
    let inside = rect.top() + 1..rect.bottom().saturating_sub(1);
    for &placed in rows.iter().filter(|placed| inside.contains(&placed.row)) {
        let span = Span {
            cells: rect.left() + 1..rect.right().saturating_sub(1),
            col: col + text_run::advance_sixteenths(1, FULL_CELL_SCALE),
            scale: FULL_CELL_SCALE,
            bare: surface,
        };
        menu_rows.emit_span(placed, span, placer, buf, scene);
    }
}

/// Draw the header and body rows of `state`'s tree in the boards' px columns,
/// where `scratch`'s [`TableBox`] places the rows of `regions`.
///
/// The columns stand [`TREE_GAP_PX`] past the lead and past each other, as
/// [`TreeGeometry`] sizes them for the tree's root. A tree of records leads
/// 34 px with [`TREE_PX`] columns, and its `schema` column runs to the frame's
/// inner right. A lone record's or a YAML stream's tree leads 8 px with
/// [`FLAT_TREE_PX`] columns, and its value column runs to that right, so it
/// draws no `schema` column. No column runs past that right, so a narrow
/// frame cuts the column that reaches it and draws none of the columns after
/// it. The header's band draws by [`paint_header_band_px`], under the names
/// of [`TREE_HEADERS`] at the Ui size, bold in the header's foreground.
///
/// The body's first row holds the tree's root row while it has one, as
/// [`paint_tree`] draws it. Its open mark and label stand at the path column's
/// left at the Ui size, and its type reads at the Small size, with no number
/// in the lead. A tree with no root row draws its rows from the body's first.
///
/// Each body row after the root's, from the tree's scroll, draws the parts
/// [`paint_tree`] writes in cells. Its mark and label read at the Ui size,
/// [`TREE_INDENT_PX`] further in per level of depth and past the root's, its
/// type and schema note at the Small size, and its value at the Ui size, each
/// in its [`TreeStyles`] color. A value draws a run per piece [`value_pieces`]
/// cuts it into, each at the advance of the chars before it, and a row's
/// [`TreeRow::comment`] follows it [`TREE_COMMENT_GAP_PX`] after its end, as
/// [`draw_tree_value_px`] draws them. The row of a record in a tree of
/// records leads with its number from 1, as a grid row does, and no other row
/// has one. A text longer than its column ends in U+2026 at the column's
/// right, and each color fades as the pane's colors do.
///
/// A row's [`TreeRow::note`] draws one run at the Small size in
/// `ui.text.muted`, [`TREE_NOTE_GAP_PX`] after the end of its value and
/// comment, or that far into the value column for a row with neither. A tree
/// of a [`TreeRoot::List`] draws it in the schema column instead, when the
/// row has no schema note there.
///
/// A row that carries a [`TreeRow::tag`], the root's too, draws the tag's
/// chip after its label by [`paint_tag_px`], when the chip ends inside the
/// path column.
///
/// Under [`TableState::tree_marks`] each row's path, the root's too, stands
/// [`TREE_MARK_PX`] and a [`TREE_GAP_PX`] gap further in, past a mark column
/// at the path column's left. The row of a recovered value draws
/// [`TREE_RECOVERED`] there at the Small size in `ui.diagnostic.error`.
///
/// A `grid_focused` tree fills each row [`tree_fill`] picks across the frame,
/// in `ui.table.row.cursor`'s background for the cursor's own row or
/// `ui.table.column.cursor`'s for each row of the cursor's column. A tree with
/// no rows draws the [`no_rows_message`] on its first body row instead, by
/// [`paint_no_rows_px`].
#[allow(clippy::too_many_arguments)]
fn paint_tree_px(
    scratch: &Scratch<'_>,
    state: &TableState,
    regions: TableRegions,
    grid_focused: bool,
    theme: &Theme,
    placer: &mut Placer,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let look = scratch.look;
    let (m, area) = (&look.metrics, look.area);
    let [left, _, width, _] = look.inner();
    let (ui, small) = (
        theme.type_scale(TypeRole::Ui),
        theme.type_scale(TypeRole::Small),
    );
    let fg = |style: Style| scratch.faded(paint::style_rgb(style.fg).unwrap_or(scratch.fallback));

    let geometry = TreeGeometry::of(state.tree_root);
    let lead_end = left + m.px(geometry.lead);
    let (gap, right) = (m.px(TREE_GAP_PX), left + width);
    let mut end = lead_end;
    let spans: [Range<u32>; 4] = array::from_fn(|column| {
        let start = end + gap;
        end = geometry
            .widths
            .get(column)
            .map_or(right, |&px| (start + m.px(px)).min(right));
        start..end
    });

    let header = look
        .placed_rows(regions)
        .find(|placed| placed.row == regions.header.y);
    if let Some(header) = header {
        let style = paint_header_band_px(scratch, header, theme, placer, buf, scene);
        let anchor = placer.line(m, area, header.line, scene);
        let names: [_; 4] =
            array::from_fn(|column| (spans[column].clone(), TREE_HEADERS[column], style, ui));
        draw_tree_texts(scratch, anchor, &names, buf, scene);
    }

    let mut body = look
        .placed_rows(regions)
        .skip_while(|placed| placed.row < regions.body.y);
    let Some(first) = body.next() else {
        return;
    };
    if state.tree.is_empty() {
        paint_no_rows_px(scratch, &state.result, first, theme, placer, buf, scene);
        return;
    }

    let styles = TreeStyles::new(theme);
    let path_left = match state.tree_marks {
        true => spans[0].start + m.px(TREE_MARK_PX) + gap,
        false => spans[0].start,
    };
    if let Some(root) = &state.tree_head {
        let anchor = placer.line(m, area, first.line, scene);
        let label = format!("{TREE_OPEN}{}", root.label);
        let path_span = path_left..spans[0].end;
        let texts = [
            (path_span.clone(), label.as_str(), styles.text, ui),
            (spans[1].clone(), root.kind.as_str(), styles.kind, small),
        ];
        draw_tree_texts(scratch, anchor, &texts, buf, scene);
        if let Some(tag) = root.tag {
            let chip = (path_span, label.as_str(), tag);
            paint_tag_px(scratch, first, chip, theme, placer, buf, scene);
        }
    }

    let focused_rgb = |name| {
        paint::style_rgb(theme.get(name).bg)
            .filter(|_| grid_focused)
            .map(|rgb| scratch.faded(rgb))
    };
    let (cursor_rgb, column_rgb) = (
        focused_rgb(scope::UI_TABLE_ROW_CURSOR),
        focused_rgb(scope::UI_TABLE_COLUMN_CURSOR),
    );
    let number_style = row_number_style(theme);
    let number_end = m.px_cols(lead_end - m.px(ROW_NUMBER_PAD_PX));
    let number_limit = look.lead_limit();
    let mut digits = String::new();

    // The body's first row holds the root row, or the tree's first row when
    // the tree has no root row.
    let head = u16::from(state.tree_head.is_some());
    let placed_rows = state
        .tree_head
        .is_none()
        .then_some(first)
        .into_iter()
        .chain(body);
    let shown = state.tree.iter().enumerate().skip(state.tree_scroll);
    for (placed, (index, row)) in placed_rows.zip(shown) {
        if let Some(color) = tree_fill(state, index, row, cursor_rgb, column_rgb) {
            let fill = PixelBar {
                x: i16::try_from(m.px_cols(left)).unwrap_or(i16::MAX),
                y: placed.top,
                width: m.px_cols(width),
                height: m.px_rows16(placed.height),
                color,
                radius: 0,
                corners: 0,
            };
            pixel_rows::bar(placer, m, area, &fill, buf, scene);
        }

        let anchor = placer.line(m, area, placed.line, scene);
        if row.depth == 0 && state.tree_root == TreeRoot::List {
            digits.clear();
            write!(digits, "{}", row.record + 1).expect("writing to a String is infallible");
            let advance = text_run::advance_sixteenths(digits.len(), small);
            if let Some(col) = number_col(number_end, advance, number_limit) {
                grid_run(col, &digits, fg(number_style), number_style, small)
                    .render(anchor, buf, scene);
            }
        }

        let mark = match state.tree_marks && row.recovered {
            true => TREE_RECOVERED,
            false => "",
        };
        let path = format!("{}{}", tree_mark(row), row.label);
        let indent = u32::from(row.depth.saturating_add(head)) * m.px(TREE_INDENT_PX);
        let path_span = path_left + indent..spans[0].end;
        let key = styles.label(state.tree_root, row);

        let texts = [
            (spans[0].clone(), mark, styles.recovered, small),
            (path_span.clone(), path.as_str(), key, ui),
            (spans[1].clone(), row.kind.as_str(), styles.kind, small),
        ];
        draw_tree_texts(scratch, anchor, &texts, buf, scene);

        let cols = m.px_cols(spans[2].start)..m.px_cols(spans[2].end);
        let end = draw_tree_value_px(scratch, row, &styles, cols.clone(), ui, anchor, buf, scene);

        let schema_note = tree_note(&state.result, row);
        let in_schema = match (&schema_note, &row.note, state.tree_root) {
            (Some(note), _, _) => Some((note.as_str(), styles.note)),
            (None, Some(note), TreeRoot::List) => Some((note.as_str(), styles.format_note)),
            _ => None,
        };
        if let Some((note, style)) = in_schema {
            let notes = [(spans[3].clone(), note, style, small)];
            draw_tree_texts(scratch, anchor, &notes, buf, scene);
        }
        if let (Some(note), TreeRoot::Record | TreeRoot::Stream) = (&row.note, state.tree_root) {
            let start = end.saturating_add(m.px_cols(m.px(TREE_NOTE_GAP_PX)));
            let room = pixel_rows::chars_within(cols.end.saturating_sub(start), small);
            let note = fitted(note, room);
            if !note.is_empty() {
                let style = styles.format_note;
                grid_run(start, &note, fg(style), style, small).render(anchor, buf, scene);
            }
        }
        if let Some(tag) = row.tag {
            let chip = (path_span, path.as_str(), tag);
            paint_tag_px(scratch, placed, chip, theme, placer, buf, scene);
        }
    }
}

/// Draw `row`'s value and its comment in `cols` on the line `anchor`, and
/// answer the sixteenth that what was drawn ends at.
///
/// The value starts at the start of `cols` and draws at `scale` a run per
/// piece [`value_pieces`] cuts it into. The comment draws one run
/// [`TREE_COMMENT_GAP_PX`] after the value's end in `ui.text.disabled`, cut
/// to the rest of `cols` as [`fitted_comment`] cuts it. Each color fades as
/// the pane's colors do.
#[allow(clippy::too_many_arguments)]
fn draw_tree_value_px(
    scratch: &Scratch<'_>,
    row: &TreeRow,
    styles: &TreeStyles,
    cols: Range<u16>,
    scale: u16,
    anchor: Rect,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) -> u16 {
    let m = &scratch.look.metrics;
    let faded = |style: Style| {
        let rgb = paint::style_rgb(style.fg).unwrap_or(scratch.fallback);
        let [r, g, b] = scratch.faded(rgb);
        style.fg(Color::Rgb(r, g, b))
    };

    let room = pixel_rows::chars_within(cols.end.saturating_sub(cols.start), scale);
    let pieces: Vec<_> = value_pieces(row, room, styles, fitted)
        .into_iter()
        .map(|(piece, style)| (piece, faded(style)))
        .collect();
    let end = pixel_rows::emit_spans(
        &pieces,
        cols.start,
        scale,
        anchor,
        scratch.fallback,
        buf,
        scene,
    );

    let Some(comment) = &row.comment else {
        return end;
    };
    let start = end.saturating_add(m.px_cols(m.px(TREE_COMMENT_GAP_PX)));
    let room = pixel_rows::chars_within(cols.end.saturating_sub(start), scale);
    let Some(comment) = fitted_comment(comment, room, fitted) else {
        return end;
    };
    let run = [(comment, faded(styles.comment))];
    pixel_rows::emit_spans(&run, start, scale, anchor, scratch.fallback, buf, scene)
}

/// Draw the chip of `tag` after the `label` of the pixel tree row `placed`.
///
/// `span` runs from the px the label starts at to the path column's end, both
/// from the area's left, and a chip that would end past it is left out.
///
/// The chip is a box [`TREE_TAG_PX`] tall, centered in the row's box, with
/// [`TREE_TAG_RADIUS`] corners, in [`tag_style`]'s background. It starts
/// [`TREE_TAG_GAP_PX`] after the label's advance at the Ui size and holds the
/// tag's word at the Small size [`TREE_TAG_PAD_PX`] inside each side, in the
/// style's foreground. Both colors fade as the pane's colors do, and a
/// background with no RGB value draws no box.
fn paint_tag_px(
    scratch: &Scratch<'_>,
    placed: PlacedRow,
    (span, label, tag): (Range<u32>, &str, RowTag),
    theme: &Theme,
    placer: &mut Placer,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let look = scratch.look;
    let (m, area) = (&look.metrics, look.area);
    let text_px = |text: &str, role: TypeRole| {
        let advance = text_run::advance_sixteenths(text.chars().count(), theme.type_scale(role));
        (u32::from(advance) * u32::from(m.cell[0])).div_ceil(16)
    };
    let word = tag.label();
    let pad = m.px(TREE_TAG_PAD_PX);
    let left = span.start + text_px(label, TypeRole::Ui) + m.px(TREE_TAG_GAP_PX);
    let right = left + pad + text_px(word, TypeRole::Small) + pad;
    if right > span.end {
        return;
    }

    let style = tag_style(theme, tag);
    if let Some(rgb) = paint::style_rgb(style.bg) {
        let x = m.px_cols(left);
        let chip = PixelBar {
            x: i16::try_from(x).unwrap_or(i16::MAX),
            y: placed.top + placed.height.saturating_sub(m.px(TREE_TAG_PX)) / 2,
            width: m.px_cols(right) - x,
            height: m.rows16(TREE_TAG_PX),
            color: scratch.faded(rgb),
            radius: TREE_TAG_RADIUS,
            corners: 0,
        };
        pixel_rows::bar(placer, m, area, &chip, buf, scene);
    }

    let color = scratch.faded(paint::style_rgb(style.fg).unwrap_or(scratch.fallback));
    let anchor = placer.line(m, area, placed.line, scene);
    let small = theme.type_scale(TypeRole::Small);
    grid_run(m.px_cols(left + pad), word, color, style, small).render(anchor, buf, scene);
}

/// The style of a tree row's chip of `tag` over `ui.text`, with the foreground
/// for its word and the background for its box.
///
/// An anchor and an alias share `ui.table.tree.tag.alias`, and a document
/// reads `ui.table.tree.tag` itself, which the narrower scopes fall back to.
fn tag_style(theme: &Theme, tag: RowTag) -> Style {
    let name = match tag {
        RowTag::Struct => scope::UI_TABLE_TREE_TAG_STRUCT,
        RowTag::Enum => scope::UI_TABLE_TREE_TAG_ENUM,
        RowTag::Tuple => scope::UI_TABLE_TREE_TAG_TUPLE,
        RowTag::Anchor | RowTag::Alias => scope::UI_TABLE_TREE_TAG_ALIAS,
        RowTag::Doc => scope::UI_TABLE_TREE_TAG,
    };
    theme.get(scope::UI_TEXT).patch(theme.get(name))
}

/// Draw each of a pixel tree's `texts` on the line of `anchor`, at its scale
/// from the left of its px span by [`tree_fit`], in its style's foreground
/// faded as the pane's colors are.
fn draw_tree_texts(
    scratch: &Scratch<'_>,
    anchor: Rect,
    texts: &[(Range<u32>, &str, Style, u16)],
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let m = &scratch.look.metrics;
    for (span, text, style, scale) in texts {
        let Some((col, text)) = tree_fit(m, span.clone(), text, *scale) else {
            continue;
        };
        let color = scratch.faded(paint::style_rgb(style.fg).unwrap_or(scratch.fallback));
        grid_run(col, &text, color, *style, *scale).render(anchor, buf, scene);
    }
}

/// Where a pixel tree's text starts in `span`, px from the area's left, and
/// `text` cut to the chars at `scale` that fit the span, ending in U+2026 when
/// it is longer.
///
/// Answers [`None`] for an empty text, or a span with room for no char.
fn tree_fit<'a>(
    m: &RowMetrics,
    span: Range<u32>,
    text: &'a str,
    scale: u16,
) -> Option<(u16, Cow<'a, str>)> {
    let col = m.px_cols(span.start);
    let room = m.px_cols(span.end).saturating_sub(col);
    let text = fitted(text, pixel_rows::chars_within(room, scale));
    (!text.is_empty()).then_some((col, text))
}

/// Swap the colors of each reversed cell of `grid` and clear its reversal.
///
/// A row of a pixel table draws its cells as bars and runs, which read each
/// cell's colors as set, so a block cursor drawn reversed would vanish.
fn resolve_reversed(grid: &mut Buffer) {
    for cell in &mut grid.content {
        if cell.modifier.contains(Modifier::REVERSED) {
            (cell.fg, cell.bg) = (cell.bg, cell.fg);
            cell.modifier.remove(Modifier::REVERSED);
        }
    }
}

/// The longest stretches of the cells `cells` of row `row` of `grid` that
/// answer one `key`, each with that key.
fn stretches<K: PartialEq>(
    grid: &Buffer,
    row: u16,
    cells: Range<u16>,
    key: impl Fn(&Cell) -> K,
) -> impl Iterator<Item = (Range<u16>, K)> {
    let mut x = cells.start;
    iter::from_fn(move || {
        if x >= cells.end {
            return None;
        }
        let start = x;
        let first = key(&grid[(start, row)]);
        x += 1;
        while x < cells.end && key(&grid[(x, row)]) == first {
            x += 1;
        }
        Some((start..x, first))
    })
}

/// Paint `state`'s Column Menu under its column's header cell, over the grid
/// in `area`, by [`paint_menu_box`].
fn paint_menu(
    state: &TableState,
    columns: &[Placed],
    regions: TableRegions,
    area: Rect,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let Some(menu) = state.menu.as_ref() else {
        return;
    };
    let anchor = columns
        .iter()
        .find(|placed| placed.index == menu.column)
        .map_or(regions.header.x, |placed| placed.at);
    paint_menu_box(state, (anchor, regions.header.y), area, theme, buf, scene);
}

/// Paint `state`'s Column Menu as a box hung from the cell `anchor`, under it
/// where the box fits in `area`, and answer the box, or `None` with no menu
/// open.
///
/// The box takes the raised surface of [`menu_surface`], as the TableDuck
/// board's popout does. It is as wide as the widest of its lines over every
/// entry, so it holds still as the selection moves. Its last row says what the
/// selected entry adds to the query, and stays blank for an entry that adds no
/// step.
fn paint_menu_box(
    state: &TableState,
    anchor: (u16, u16),
    area: Rect,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) -> Option<Rect> {
    let menu = state.menu.as_ref()?;
    let column = state.result.columns.get(menu.column)?;
    let heading = match table::type_tag(state, column) {
        Some(tag) => format!(
            "{} \u{b7} {tag} \u{b7} {} distinct",
            column.name, menu.distinct
        ),
        None => format!("{} \u{b7} {} distinct", column.name, menu.distinct),
    };
    let labels: Vec<String> = menu
        .entries
        .iter()
        .map(|&entry| state.menu_label(entry))
        .collect();
    let adds: Vec<Option<String>> = menu
        .entries
        .iter()
        .map(|&entry| state.menu_step(entry).map(|step| format!("adds {step}")))
        .collect();

    let widest = labels
        .iter()
        .chain(adds.iter().flatten())
        .chain([&heading])
        .map(|line| text_cells(line))
        .max()
        .unwrap_or(0);
    let size = (
        widest.saturating_add(2).max(MENU_WIDTH),
        u16::try_from(menu.entries.len() + 4).unwrap_or(u16::MAX),
    );
    let rect = cursor_popup::popup_rect(area, anchor, size, false);

    let bg = menu_surface(theme);
    let surface = theme.get(scope::UI_TEXT).bg(bg);
    render::clear_modal(rect, buf, theme, surface);
    chrome::popout_frame(buf, rect, bg, bg, theme, scene);

    let inner = Rect::new(
        rect.x + 1,
        rect.y + 1,
        rect.width.saturating_sub(2),
        rect.height.saturating_sub(2),
    );
    let (x, end) = (inner.x + 1, inner.right().saturating_sub(1));
    let room = usize::from(end.saturating_sub(x));
    let muted = surface.patch(theme.get(scope::UI_TEXT_MUTED));
    let disabled = surface.patch(theme.get(scope::UI_TEXT_DISABLED));
    let divider = theme.get(scope::UI_DIVIDER);

    let mut rows = inner.top()..inner.bottom();
    if let Some(y) = rows.next() {
        paint::write_cells(&paint::fitted_cells(&heading, room), x..end, y, muted, buf);
    }
    for (index, (&entry, label)) in menu.entries.iter().zip(&labels).enumerate() {
        let Some(y) = rows.next() else {
            break;
        };
        let style = match index == menu.selected {
            true => {
                let row = Rect::new(inner.x, y, inner.width, 1);
                chrome::selected_row(row, surface, true, theme, buf, scene)
            },
            false => surface,
        };
        paint::write_cells(&paint::fitted_cells(label, room), x..end, y, style, buf);

        if entry == MenuEntry::In || index + 1 == menu.entries.len() {
            let Some(y) = rows.next() else {
                break;
            };
            chrome::hline(buf, inner.x, y, inner.width, divider, scene);
        }
    }
    if let (Some(y), Some(adds)) = (rows.next(), &adds[menu.selected]) {
        paint::write_cells(&paint::fitted_cells(adds, room), x..end, y, disabled, buf);
    }
    Some(rect)
}

/// The surface of the Column Menu and the Value Menu, `ui.surface.raised`'s
/// background or the popout card's where the theme sets none.
pub(crate) fn menu_surface(theme: &Theme) -> Color {
    theme
        .try_get(scope::UI_SURFACE_RAISED)
        .and_then(|style| style.bg)
        .unwrap_or_else(|| popout::popout_card_bg(theme))
}

/// The columns `state`'s grid shows over `regions` from its scroll, and how
/// many it shows, which it writes back.
///
/// A count of columns from the last paint stops short where the columns past
/// it are wider, so the scroll moves on until the grid shows the cursor's
/// column, whole or as the first one.
fn fit_columns(state: &mut TableState, regions: TableRegions) -> Vec<Placed> {
    let mut columns = placed_columns(&state.result.widths, state.scroll.1, regions);
    while state.scroll.1 < state.cursor.1
        && columns
            .last()
            .is_none_or(|last| last.index < state.cursor.1)
    {
        state.scroll.1 += 1;
        columns = placed_columns(&state.result.widths, state.scroll.1, regions);
    }
    state.viewport.1 = u16::try_from(columns.len()).unwrap_or(u16::MAX);
    columns
}

/// The columns `state`'s pixel grid shows across `look` from its scroll, their
/// text at `scale`, and how many it shows, which it writes back, as
/// [`fit_columns`] fits the cell grid's.
fn fit_columns_px(state: &mut TableState, look: &TableBox, scale: u16) -> Vec<PxColumn> {
    let mut columns = placed_px(&state.result.pixel_widths, state.scroll.1, look, scale);
    while state.scroll.1 < state.cursor.1
        && columns
            .last()
            .is_none_or(|last| last.index < state.cursor.1)
    {
        state.scroll.1 += 1;
        columns = placed_px(&state.result.pixel_widths, state.scroll.1, look, scale);
    }
    state.viewport.1 = u16::try_from(columns.len()).unwrap_or(u16::MAX);
    columns
}

/// Write why `result` holds no rows on the first row of `body`, muted, the
/// message of [`no_rows_message`].
///
/// A wide char takes its two cells, and the message stops at the body's right
/// end.
fn paint_no_rows(result: &TableResult, body: Rect, theme: &Theme, buf: &mut Buffer) {
    if body.height == 0 {
        return;
    }
    let muted = theme.get(scope::UI_TEXT_MUTED);
    let message = no_rows_message(result);
    paint::write_cells(message, body.x + 1..body.right(), body.y, muted, buf);
}

/// Why `result` holds no rows, the first diagnostic's message when its run
/// could not read or run and `no rows` otherwise.
fn no_rows_message(result: &TableResult) -> &str {
    result
        .diagnostics
        .first()
        .map_or("no rows", |diagnostic| diagnostic.message.as_str())
}

/// Paint `state`'s tree over its header and body, a header of [`TREE_HEADERS`],
/// the tree's root row when it has one, and then a row per tree row from the
/// tree's scroll.
///
/// The root row, [`TableState::tree_head`], takes the body's first row and
/// stays there as the rows under it scroll. It reads its label behind the
/// open mark in `ui.text`, typed in small type in `ui.table.header.type`. A
/// tree with no root row, as a YAML stream's, draws its rows from the body's
/// first row. A tree with no rows draws the [`no_rows_message`] there instead.
///
/// The columns start after the gutter's width, which stays blank, and take
/// [`TREE_WIDTHS`], each text one cell in. A row's label is indented two
/// cells per depth and past the root's, behind a mark of whether it opens,
/// in the style [`TreeStyles::label`] gives it. Its type reads in small type
/// in `ui.table.header.type`, and its value in the style of its kind, or each
/// of its [`TreeRow::spans`] in the style of the span's ink, as
/// [`value_pieces`] cuts it. A row's [`TreeRow::comment`] follows its value
/// one blank cell after it in `ui.text.disabled`, cut to the room left in the
/// value column as [`fitted_comment`] cuts it. A row that a Path Column reads
/// ends in its schema note, in `ui.table.tree.note` behind a small up
/// triangle.
///
/// A row's [`TreeRow::note`] follows its value and comment two blank cells
/// after them, in small type in `ui.text.muted` and cut at the body's right.
/// Under a [`TreeRoot::List`] it stands in the `schema` column instead, when
/// the row has no schema note.
///
/// A row that carries a [`TreeRow::tag`], the root's too, reads the tag's
/// word one cell after its label in [`tag_style`], when the label, the blank
/// cell, and the word fit the path column.
///
/// A lone record's or a YAML stream's tree has no `schema` column, as its
/// pixel twin [`paint_tree_px`] has none. Its value runs to the body's right,
/// and its header reads the first three of [`TREE_HEADERS`].
///
/// Under [`TableState::tree_marks`] the path column of each row, the root's
/// too, opens with a mark column of [`TREE_MARK_CELLS`] cells, and the label
/// stands after it with as much less room. The row of a recovered value
/// holds [`TREE_RECOVERED`] there in `ui.diagnostic.error`.
///
/// In a `focused` pane each row [`tree_fill`] picks fills across the body, in
/// `ui.table.row.cursor` for the cursor's own row or `ui.table.column.cursor`
/// for each row of the cursor's column.
fn paint_tree(
    state: &TableState,
    focused: bool,
    regions: TableRegions,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let body = regions.body;
    let starts = tree_starts(regions, state.tree_root);
    let ends = [starts[1], starts[2], starts[3], body.right()].map(|end| end.saturating_sub(1));
    let at = |column: usize| starts[column] + 1;
    let room = |column: usize| usize::from(ends[column].saturating_sub(at(column)));
    let header = regions.header;
    if header.height > 0 {
        let style = header_row(header, theme, buf, scene);
        for (column, name) in TREE_HEADERS.into_iter().enumerate() {
            let name = paint::fitted_cells(name, room(column));
            paint::write_cells(&name, at(column)..ends[column], header.y, style, buf);
        }
    }

    if state.tree.is_empty() {
        paint_no_rows(&state.result, body, theme, buf);
        return;
    }
    if body.height == 0 {
        return;
    }

    let styles = TreeStyles::new(theme);
    let cursor_bg = theme.get(scope::UI_TABLE_ROW_CURSOR).bg.filter(|_| focused);
    let column_bg = theme
        .get(scope::UI_TABLE_COLUMN_CURSOR)
        .bg
        .filter(|_| focused);
    let surface = theme
        .try_get(scope::UI_BACKGROUND)
        .and_then(|style| style.bg);
    let scale = theme.type_scale(TypeRole::Small);
    let result = &state.result;
    let marks = match state.tree_marks {
        true => TREE_MARK_CELLS,
        false => 0,
    };
    let path_at = at(0).saturating_add(marks);
    let path_room = room(0).saturating_sub(usize::from(marks));

    if let Some(root) = &state.tree_head {
        let label = format!("{TREE_OPEN}{}", root.label);
        let label = paint::fitted_cells(&label, path_room);
        paint::write_cells(&label, path_at..ends[0], body.y, styles.text, buf);
        if let Some(tag) = root.tag {
            write_tag(buf, (path_at, body.y), &label, path_room, tag, theme);
        }
        let bg = paint::style_rgb(surface);
        chrome::text(
            buf,
            at(1),
            body.y,
            ends[1],
            &fitter(styles.kind, bg, scene)(&root.kind, room(1)),
            styles.kind,
            bg,
            scale,
            scene,
        );
    }

    let head = u16::from(state.tree_head.is_some());
    for ((index, row), y) in state
        .tree
        .iter()
        .enumerate()
        .skip(state.tree_scroll)
        .zip(body.top() + head..body.bottom())
    {
        // The type's small run draws on a box of the bg it is given, so the
        // row's fill lands first and the run takes it.
        let bg = match tree_fill(state, index, row, cursor_bg, column_bg) {
            Some(bg) => {
                fill(buf, body.left()..body.right(), y, Some(bg));
                Some(bg)
            },
            None => surface,
        };

        if state.tree_marks && row.recovered {
            text::write_str_clipped(buf, at(0), y, TREE_RECOVERED, styles.recovered, ends[0]);
        }
        let indent = "  ".repeat(usize::from(row.depth.saturating_add(head)));
        let label = format!("{indent}{}{}", tree_mark(row), row.label);
        let key = styles.label(state.tree_root, row);
        let label = paint::fitted_cells(&label, path_room);
        paint::write_cells(&label, path_at..ends[0], y, key, buf);
        if let Some(tag) = row.tag {
            write_tag(buf, (path_at, y), &label, path_room, tag, theme);
        }
        let bg = paint::style_rgb(bg);
        chrome::text(
            buf,
            at(1),
            y,
            ends[1],
            &fitter(styles.kind, bg, scene)(&row.kind, room(1)),
            styles.kind,
            bg,
            scale,
            scene,
        );
        let mut x = at(2);
        for (piece, style) in value_pieces(row, room(2), &styles, paint::fitted_cells) {
            paint::write_cells(&piece, x..ends[2], y, style, buf);
            x = x.saturating_add(text_cells(&piece));
        }
        if let Some(comment) = &row.comment {
            let start = x.saturating_add(1);
            let room = usize::from(ends[2].saturating_sub(start));
            if let Some(comment) = fitted_comment(comment, room, paint::fitted_cells) {
                paint::write_cells(&comment, start..ends[2], y, styles.comment, buf);
                x = start.saturating_add(text_cells(&comment));
            }
        }

        let schema_note = tree_note(result, row);
        if let Some(note) = &schema_note {
            let note = paint::fitted_cells(note, room(3));
            paint::write_cells(&note, at(3)..ends[3], y, styles.note, buf);
        }
        let place = match state.tree_root {
            TreeRoot::List => schema_note.is_none().then_some((at(3), ends[3])),
            TreeRoot::Record | TreeRoot::Stream => Some((x.saturating_add(2), body.right())),
        };
        if let (Some(note), Some((start, end))) = (&row.note, place) {
            let fit = fitter(styles.format_note, bg, scene);
            let note = fit(note, usize::from(end.saturating_sub(start)));
            if !note.is_empty() {
                chrome::text(
                    buf,
                    start,
                    y,
                    end,
                    &note,
                    styles.format_note,
                    bg,
                    scale,
                    scene,
                );
            }
        }
    }
}

/// How a text that [`chrome::text`] draws in `style` over `bg` is cut to its
/// room, by the chars that a run steps by or by the cells of its glyphs.
fn fitter(style: Style, bg: Option<[u8; 3]>, scene: &ApcScene) -> fn(&str, usize) -> Cow<'_, str> {
    match chrome::run_colors(style, bg, scene) {
        Some(_) => fitted,
        None => paint::fitted_cells,
    }
}

/// Write the word of `tag` one cell after a tree row's `label`, which starts at
/// the cell `at`, in [`tag_style`]'s foreground and background, when the
/// label, a blank cell, and the word fit `room` cells.
fn write_tag(
    buf: &mut Buffer,
    at: (u16, u16),
    label: &str,
    room: usize,
    tag: RowTag,
    theme: &Theme,
) {
    let word = tag.label();
    let start = text::text_width(label) + 1;
    let end = start + word.chars().count();
    if end > room {
        return;
    }

    let (x, y) = at;
    let column = |cells: usize| x.saturating_add(u16::try_from(cells).unwrap_or(u16::MAX));
    let style = tag_style(theme, tag);
    text::write_str_clipped(buf, column(start), y, word, style, column(end));
}

/// The pieces of `row`'s value that fit `room` as `fit` cuts a text, each in
/// the style it reads in.
///
/// The cell tree passes [`paint::fitted_cells`], which counts the cells a char
/// takes, and the pixel tree passes [`fitted`], since it places one char an
/// advance.
///
/// A value with no [`TreeRow::spans`] is one piece in the style of its kind,
/// and any other a piece per span in the style of the span's ink. A value
/// wider than `room` keeps what `fit` keeps of it, so the U+2026 that ends it
/// takes the style of the piece it lands in, and the pieces past that one
/// drop.
fn value_pieces<'a>(
    row: &'a TreeRow,
    room: usize,
    styles: &TreeStyles,
    fit: fn(&str, usize) -> Cow<'_, str>,
) -> Vec<(Cow<'a, str>, Style)> {
    if row.spans.is_empty() {
        return vec![(fit(&row.value, room), styles.value(row.value_kind))];
    }

    let mut start = 0;
    let pieces = row.spans.iter().filter_map(|span| {
        let piece = row.value.get(start..span.end)?;
        start = span.end;
        Some((piece, styles.ink(span.ink)))
    });
    let fitted = fit(&row.value, room);
    if fitted == row.value.as_str() {
        return pieces
            .map(|(piece, style)| (Cow::Borrowed(piece), style))
            .collect();
    }

    let mut cut = fitted.chars();
    pieces
        .filter_map(|(piece, style)| {
            let kept: String = cut.by_ref().take(piece.chars().count()).collect();
            (!kept.is_empty()).then_some((Cow::Owned(kept), style))
        })
        .collect()
}

/// `comment` cut to `room` as `fit` cuts a text, or `None` when `room` is
/// under two, since a lone U+2026 would tell nothing of the comment.
///
/// `fit` is the cell or pixel tree's fitter, as [`value_pieces`] takes it.
fn fitted_comment(
    comment: &str,
    room: usize,
    fit: fn(&str, usize) -> Cow<'_, str>,
) -> Option<Cow<'_, str>> {
    (room >= 2).then(|| fit(comment, room))
}

/// Where each of the four columns of a tree whose root holds `root` starts,
/// after the gutter's width and then each of [`TREE_WIDTHS`].
///
/// A column that the body has no room for starts at the body's right, where it
/// shows nothing, so the one before it ends inside the body. A tree of anything
/// but a [`TreeRoot::List`] has no `schema` column, so that column starts there
/// as well, and the value takes the rest of the row.
fn tree_starts(regions: TableRegions, root: TreeRoot) -> [u16; 4] {
    let mut x = regions.body.x.saturating_add(regions.gutter);
    let mut starts = [x; 4];
    for (start, width) in starts[1..].iter_mut().zip(TREE_WIDTHS) {
        x = x.saturating_add(width).min(regions.body.right());
        *start = x;
    }
    if root != TreeRoot::List {
        starts[3] = regions.body.right();
    }
    starts
}

/// The mark before a tree row's label, which says whether the row is open or
/// opens, and two spaces for a row with nothing in it.
fn tree_mark(row: &TreeRow) -> &'static str {
    match (row.expanded, row.expandable) {
        (true, _) => TREE_OPEN,
        (false, true) => TREE_CLOSED,
        (false, false) => "  ",
    }
}

/// The schema note a tree row ends in behind [`TREE_NOTE_MARK`], for a row
/// that a Path Column of `result` reads and whose value stands out from the
/// column's others, as [`shape::schema_note`] words it.
fn tree_note(result: &TableResult, row: &TreeRow) -> Option<String> {
    let column = result.columns.get(row.column?)?;
    let value = shape::cell(result.rows.get(row.record)?, column)?;
    let note = shape::schema_note(column, &value, result.rows.len())?;
    Some(format!("{TREE_NOTE_MARK} {note}"))
}

/// The fill of `row`, the tree row at `index` of `state`'s tree, out of a
/// form's `cursor` fill and `column` fill, or [`None`] for a row with neither.
///
/// A cursor on a row a Path Column reads marks every row of that column with
/// `column`, its own row among them, so a key reads across the records that
/// hold it. A cursor on a row no Path Column reads fills that row alone with
/// `cursor`.
fn tree_fill<T>(
    state: &TableState,
    index: usize,
    row: &TreeRow,
    cursor: Option<T>,
    column: Option<T>,
) -> Option<T> {
    match state.tree.get(state.tree_cursor).and_then(|at| at.column) {
        Some(marked) if row.column == Some(marked) => column,
        None if index == state.tree_cursor => cursor,
        _ => None,
    }
}

/// Paint the Query Editor over `area`, the query rows of `state`'s pane: their
/// surface, the hairline under them, and the query's editor.
///
/// The rows fill with `ui.table.query`'s background, or stay on the editor
/// surface under a theme that leaves it unset. Inside stoatty a hairline in
/// `ui.divider` rules the query off from the grid. The editor draws as a
/// focused one while the pane is `focused` and the query holds its focus.
///
/// The query's diagnostics draw on its text as a file's do. In a parked table's
/// query, the one hosted over a file's text, the tokens that do not parse take the
/// marks of [`mark_problems`] as well. With `pixels` those marks stand in for the
/// diagnostics of such a query, whose text keeps its color.
///
/// With `pixels` the caller draws the query in pixels from `buf`, with a caret,
/// clause tints, and a corner label of its own. The focused editor's primary
/// cursor then leaves no block, and the rows a chip's clause takes keep the
/// query's surface. Without it those rows are tinted after the editor paints,
/// by [`tint_clauses`], and the corner label goes down by
/// [`write_query_corner`]. The line numbers and the bars that stoatty draws over
/// those cells then fade as the pane's cells do.
///
/// The corner label stands on the last row of a table view's query, and on the
/// first row of a parked table's, as the StructQueryFilter board sets it in the
/// box's top corner. A query that [`TableState::shows_history`] has a Ghost Line on
/// that row, which carries the label in its place.
///
/// The answer says where the editor's text landed, which of its rows start a
/// line, where the lifted block stood, which rows the clauses take, and the
/// corner label with its row and how far that row's text runs. It is `None`
/// where the editor drew no text.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_query(
    state: &TableState,
    focused: bool,
    area: Rect,
    pixels: bool,
    ctx: &mut TableCtx<'_>,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) -> Option<QueryText> {
    if area.is_empty() {
        return None;
    }
    let theme = frame.theme;
    let surface = theme.get(scope::UI_TABLE_QUERY).bg;
    for y in area.top()..area.bottom() {
        fill(buf, area.left()..area.right(), y, surface);
    }
    let body = buf[(area.x, area.y)].bg;
    let divider = theme.get(scope::UI_DIVIDER);
    if scene.live() && paint::style_rgb(divider.fg).is_some() {
        let y = area.bottom() - 1;
        chrome::hline_edge(buf, area.x, y, area.width, divider, scene);
    }

    let editor = ctx.editors.get_mut(state.query_editor)?;
    // The query's rows grow with its lines, so a scroll the editor took to follow
    // its cursor while the query had fewer rows outlasts the growth, holding
    // the first lines above the view over blank rows. The rows are sized to the
    // lines, so the pull leaves no padding under the last one.
    editor.viewport_rows = Some(u32::from(area.height));
    editor_view::clamp_scroll_to_display(editor, 0);
    let fallback = query_style(theme);
    // The frame resolves the gutter's colors once, against the editor surface,
    // so a query on a surface of its own resolves its own, or its line numbers
    // would sit on a strip of the editor surface.
    let query_chrome = surface.map(|_| ResolvedChrome {
        rich_gutter: editor::resolve_rich_gutter(theme, fallback),
        gutter_bg: editor::gutter_background(theme, fallback),
        severity: frame.chrome.severity.clone(),
        diff_marks: frame.chrome.diff_marks,
        blame: frame.chrome.blame.clone(),
        cursor_line: frame.chrome.cursor_line,
        data_cursor_line: frame.chrome.data_cursor_line,
    });
    let editor_focused = focused && state.focus == TableFocus::Query;
    let problems = match state.parked {
        true => state.query_problems.as_slice(),
        false => &[],
    };
    // The editor inks the text of a diagnostic in red, and the board keeps the ink of a
    // token that does not parse.
    let keeps_ink = pixels && !problems.is_empty();
    let diagnostics = (Path::new(table::QUERY_DIAGNOSTICS_PATH), &state.diagnostics);
    // The pixel form fades the grid it paints into and the pieces it places
    // from it, so the editor fades only what the cell form hands the terminal.
    let fade = if pixels { 0.0 } else { frame.pane_dim(focused) };
    // The clauses tint after the editor paints, so the gutter's runs take their
    // grounds from here.
    let clause_lines = clause_lines(state, editor.display_map.buffer_snapshot().rope(), theme);
    editor.line_fills = clause_lines
        .iter()
        .filter_map(|(lines, style)| Some((lines.clone(), style.bg?)))
        .collect();
    editor::render_editor_with_overlay(
        editor,
        area,
        fallback,
        theme,
        query_chrome.as_ref().unwrap_or(frame.chrome),
        buf,
        editor_focused,
        false,
        frame.line_numbers,
        frame.mode == "insert",
        None,
        None,
        (!keeps_ink).then_some(diagnostics),
        match scene.live() {
            true => Some(&mut *scene),
            false => None,
        },
        frame.terminal_cursor_editor == Some(state.query_editor),
        Some(&mut *ctx.undercurls),
        fade,
        frame.diff_dials,
        frame.wrap_mode,
        frame.wrap_column,
        frame.scrolloff,
        &[],
        false,
        None,
        None,
        false,
    );
    mark_problems(problems, editor, pixels, body, theme, buf);

    let rect = editor.text_rect;
    let corner_row = match state.parked {
        true => area.top(),
        false => area.bottom() - 1,
    };
    let corner_end = painted_end(buf, corner_row, area.left()..area.right());
    let caret = rect.filter(|_| editor_focused).and_then(|rect| {
        let at = caret_cell(editor, rect)?;
        let covered = buf[at].symbol().to_owned();
        if pixels {
            lift_caret_block(at, &covered, rect.right(), body, buf);
        }
        Some((at, covered))
    });
    let clauses = clause_rows(&clause_lines, editor, area);
    let corner = (!state.shows_history()).then(|| state.corner_label());
    if !pixels {
        let faded = query_head::fader_by(theme, fade);
        tint_clauses(&clauses, area, body, faded, buf, scene);
        let row = Rect {
            y: corner_row,
            height: 1,
            ..area
        };
        if let Some(words) = &corner {
            write_query_corner(words, corner_end, row, theme, buf);
        }
    }

    let rect = rect?;
    let cursor_line = editor::editor_cursor_position(editor)
        .filter(|_| editor_focused)
        .map(|(line, _)| line);
    Some(QueryText {
        rect,
        numbered: numbered_rows(editor, rect),
        cursor_line,
        clauses,
        corner,
        corner_row,
        corner_end,
        caret,
    })
}

/// Mark `problems`, the tokens that do not parse in the query whose text `editor`
/// painted into `buf`.
///
/// The first one stands on `ui.diagnostic.error.ground`, as the JsonQueryErrors board
/// sets the token its message is about. A cell that the paint took off `body`, the
/// query's plain ground, keeps its own, so a selection, a search match, and a cursor
/// stay in view over the token.
///
/// With `pixels` each one takes an underline in `ui.diagnostic.error`'s foreground too,
/// which [`Scratch::emit_span`] draws as a wave.
fn mark_problems(
    problems: &[Range<Anchor>],
    editor: &mut EditorState,
    pixels: bool,
    body: Color,
    theme: &Theme,
    buf: &mut Buffer,
) {
    let Some(text) = editor.text_rect.filter(|_| !problems.is_empty()) else {
        return;
    };
    let ground = theme.get(scope::UI_DIAGNOSTIC_ERROR_GROUND).bg;
    let wave = theme.get(scope::UI_DIAGNOSTIC_ERROR).fg.filter(|_| pixels);

    let snapshot = editor.display_map.snapshot();
    let query = snapshot.buffer_snapshot();
    let end_row = (editor.scroll_row + u32::from(text.height)).min(snapshot.line_count());

    for (index, problem) in problems.iter().enumerate() {
        let ground = ground.filter(|_| index == 0);
        let mut mark = |_, _, cell: &mut Cell| {
            if let Some(ground) = ground.filter(|_| cell.bg == body) {
                cell.set_bg(ground);
            }
            if let Some(color) = wave {
                cell.modifier.insert(Modifier::UNDERLINED);
                cell.underline_color = color;
            }
        };
        editor::paint_offset_range(
            query.rope(),
            &snapshot,
            query.resolve_anchor(&problem.start)..query.resolve_anchor(&problem.end),
            None,
            &mut mark,
            editor.scroll_row,
            end_row,
            text,
            text.right(),
            text.bottom(),
            buf,
            None,
        );
    }
}

/// The column past the last char painted on row `y` of `buf` across `xs`, or
/// `xs.start` where none of those cells holds one.
fn painted_end(buf: &Buffer, y: u16, xs: Range<u16>) -> u16 {
    let start = xs.start;
    xs.rev()
        .find(|&x| buf[(x, y)].symbol() != " ")
        .map_or(start, |x| x + 1)
}

/// The cell of `editor`'s primary cursor, where the editor painted its text
/// into `text`, or `None` for a cursor off the text's rows.
fn caret_cell(editor: &mut EditorState, text: Rect) -> Option<(u16, u16)> {
    let (line, column) = editor::editor_cursor_position(editor)?;
    let snapshot = editor.display_map.snapshot();
    let display = snapshot.buffer_to_display(Point::new(line - 1, column - 1));
    let end_row = (editor.scroll_row + u32::from(text.height)).min(snapshot.line_count());
    editor::screen_cell(display, editor.scroll_row, end_row, text)
}

/// Take a cursor's block off `buf`, which stands at `x`, `y` over the char
/// `covered` of a text that ends before the column `right`.
///
/// Each cell of the block takes a blank on `body`, the query's plain ground.
/// The selection wash never covers the cursor's own char, so the blank is what
/// the paint drew there under the block, a search mark aside.
fn lift_caret_block((x, y): (u16, u16), covered: &str, right: u16, body: Color, buf: &mut Buffer) {
    let mut blank = Cell::EMPTY;
    blank.set_bg(body);
    let width = u16::try_from(covered.width().max(1)).unwrap_or(1);
    for x in x..x.saturating_add(width).min(right) {
        buf[(x, y)] = blank.clone();
    }
}

/// Tint `rows`, the rows of the query in `area` that the clauses of chips take
/// by [`clause_rows`], each in its chip's background.
///
/// The editor paints first, and only the cells it left on the query's `body`
/// background take the tint, so a selection, a search match, and the cursor
/// keep their own. Inside stoatty a bar in the chip's foreground marks the
/// row's left edge, `faded` as the pane's cells fade.
fn tint_clauses(
    rows: &[(u16, Style)],
    area: Rect,
    body: Color,
    faded: impl Fn([u8; 3]) -> [u8; 3],
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    for &(y, style) in rows {
        let Some(tint) = style.bg else {
            continue;
        };
        for x in area.left()..area.right() {
            let cell = &mut buf[(x, y)];
            if cell.bg == body {
                cell.set_bg(tint);
            }
        }

        if let Some(color) = paint::style_rgb(style.fg).filter(|_| scene.live()) {
            Bar {
                x: 0,
                y: 0,
                width: 4,
                height: 16,
                color: faded(color),
                radius: 0,
                corners: 0,
            }
            .render(Rect::new(area.x, y, 1, 1), buf, scene);
        }
    }
}

/// Each row of the query in `area` that the lines of `clauses` take, as
/// [`clause_lines`] finds them, with the clause's style, the first clause's
/// where two take a row.
///
/// A wrapped line gives each row it takes.
fn clause_rows(
    clauses: &[(Range<u32>, Style)],
    editor: &mut EditorState,
    area: Rect,
) -> Vec<(u16, Style)> {
    let snapshot = editor.display_map.snapshot();
    let rope = snapshot.buffer_snapshot().rope();
    let mut rows: Vec<(u16, Style)> = Vec::new();

    for (lines, style) in clauses {
        let (first, last) = (lines.start, lines.end - 1);
        let top = snapshot.buffer_to_display(Point::new(first, 0)).row;
        let end = Point::new(last, rope.line_len(last));
        let bottom = snapshot.buffer_to_display(end).row;

        for row in top..=bottom {
            let Some(y) = row
                .checked_sub(editor.scroll_row)
                .and_then(|row| u16::try_from(row).ok())
                .filter(|&row| row < area.height)
                .map(|row| area.y + row)
            else {
                continue;
            };
            if rows.iter().all(|&(taken, _)| taken != y) {
                rows.push((y, *style));
            }
        }
    }
    rows
}

/// The lines from 0 that the clause of each of `state`'s chips takes in
/// `rope`, the query's text, with the chip's style.
///
/// A filter condition, a sort key, a step that writes, an `into`, and any
/// other step but a `take` take their lines. An `at`, a `flatten`, and a
/// `take` take none, as the JSON query boards leave their lines on the query's
/// surface.
///
/// A chip whose style has no background takes no line, so a later chip's
/// clause can take it.
fn clause_lines(state: &TableState, rope: &Rope, theme: &Theme) -> Vec<(Range<u32>, Style)> {
    let line = |offset: usize| rope.offset_to_point(offset.min(rope.len())).row;
    state
        .chips
        .iter()
        .filter_map(|chip| {
            let scope = match chip.kind {
                ChipKind::Filter => scope::UI_TABLE_CHIP_FILTER,
                ChipKind::Sort => scope::UI_TABLE_CHIP_SORT,
                ChipKind::Mutation => scope::UI_TABLE_CHIP_SET,
                ChipKind::Sink => scope::UI_TABLE_CHIP_SINK,
                ChipKind::Step if chip.keyword != "take" => scope::UI_TABLE_CHIP_STEP,
                ChipKind::Step | ChipKind::Scope => return None,
            };
            let style = theme.get(scope);
            style.bg?;
            let span = chip.span.range();
            Some((line(span.start)..line(span.end) + 1, style))
        })
        .collect()
}

/// Write `ghost` into the cells of `row`, a row under the query's own rows or
/// the one that an empty query shares, in the head of a terminal that draws no
/// pixel rows.
///
/// The row fills in `ui.table.query`'s background. The text stands where the
/// query's text does, italic in `ui.text.disabled`'s foreground, each wide
/// char in its two cells, and stops at the row's right end. The number ends
/// two cells before the text in `ui.text.muted`'s foreground, where the
/// editor's gutter ends a line's number, and goes down only where the row
/// holds it.
///
/// `query` is where the query's editor painted its lines. Where it painted
/// none, the text stands past the gutter the editor keeps for a line of the
/// ghost's number. On a row that the query shares, the caret's cell takes the
/// ghost's char alone and keeps the block that the editor painted there.
///
/// A `corner`, the query's corner label, ends the row past the text, which the
/// first ghost of a blank query carries as the head's first row.
pub(crate) fn write_ghost(
    ghost: &GhostLine,
    query: Option<&QueryText>,
    row: Rect,
    corner: Option<&str>,
    theme: &Theme,
    buf: &mut Buffer,
) {
    let start = match query {
        Some(query) => query.rect.x,
        None => {
            let digits = editor::gutter_digits(ghost.number);
            let gutter = editor::measure_gutter_width(digits, None, false, GutterNumbering::Line);
            row.x.saturating_add(gutter)
        },
    };
    let caret = query
        .and_then(|query| query.caret.as_ref())
        .map(|&(at, _)| (at, buf[at].clone()));
    let surface = theme.get(scope::UI_TABLE_QUERY).bg;
    fill(buf, row.left()..row.right(), row.y, surface);

    let number = ghost.number.to_string();
    let width = u16::try_from(number.len()).unwrap_or(u16::MAX);
    if let Some(x) = start
        .checked_sub(GUTTER_GAP_CELLS.saturating_add(width))
        .filter(|&x| x >= row.x)
    {
        let muted = Style {
            fg: theme.get(scope::UI_TEXT_MUTED).fg,
            ..Style::default()
        };
        text::write_str(buf, x, row.y, &number, muted);
    }
    let ink = Style {
        fg: theme.get(scope::UI_TEXT_DISABLED).fg,
        add_modifier: Modifier::ITALIC,
        ..Style::default()
    };
    paint::write_cells(&ghost.text, start..row.right(), row.y, ink, buf);
    if let Some((at, mut cell)) = caret {
        cell.set_symbol(buf[at].symbol());
        buf[at] = cell;
    }

    if let Some(words) = corner {
        let painted = painted_end(buf, row.y, row.left()..row.right());
        write_query_corner(words, painted, row, theme, buf);
    }
}

/// Write `words`, the Query Editor's corner label, at the right end of `row`, a
/// row of the query, ending one cell inside its right edge, in
/// `ui.table.chip.close`'s foreground over the row's own background.
///
/// The words go down only where they start past `painted`, the column after
/// the last char the editor painted on the row, which leaves that column blank
/// between them.
fn write_query_corner(words: &str, painted: u16, row: Rect, theme: &Theme, buf: &mut Buffer) {
    let width = u16::try_from(words.width()).unwrap_or(u16::MAX);
    let Some(x) = row
        .right()
        .checked_sub(width.saturating_add(1))
        .filter(|&x| x > painted)
    else {
        return;
    };

    let style = Style {
        fg: theme.get(scope::UI_TABLE_CHIP_CLOSE).fg,
        ..Style::default()
    };
    text::write_str_clipped(buf, x, row.y, words, style, row.right() - 1);
}

/// Each row of `text` that a line of `editor` starts on, with the line's
/// number from 1, from the editor's first shown row.
///
/// The rows fold as the editor's gutter folds them, by
/// [`editor::gutter_geometry`]. A wrapped line's later rows, a hidden-run row,
/// and the rows past the end of the text start no line, and a first row partway
/// through a line takes that line's number.
fn numbered_rows(editor: &mut EditorState, text: Rect) -> Vec<(u16, u32)> {
    let snapshot = editor.display_map.snapshot();
    let visible = snapshot
        .line_count()
        .saturating_sub(editor.scroll_row)
        .min(u32::from(text.height));
    let (lines, _) = editor::gutter_geometry(&snapshot, editor.scroll_row, visible);

    let mut row = text.y;
    lines
        .into_iter()
        .filter_map(|GutterRow { number, height, .. }| {
            let start = row;
            row = row.saturating_add(height);
            Some((start, number?))
        })
        .collect()
}

/// Paint the chip strip over `area`, the row between `state`'s query and its
/// header, with the query's chips from the left, short of the right side that
/// `right` gives.
///
/// A table view's right side is its count and Capability Strip, which this
/// paints, lighting `edit` for an editable table. The chips stop short of the
/// right side, and the ones that do not fit give way to a `+<n>` of how many
/// are left off. A JSON, NDJSON, RON, or YAML source's layout chips follow
/// them, by [`paint_view_chips`], unless the table is parked behind the file's
/// text, which shows neither layout. In a table view the hint fills the cells
/// between the two sides when [`HINT_MIN`] or more stay free, in
/// `ui.text.disabled` with a key in `ui.data.strip.key`'s foreground, as
/// [`strip_hint`] gives it. Inside stoatty a hairline in `ui.divider` rules
/// the strip off from the header.
///
/// Answers where the strip's pieces landed, or `None` for an `area` with no
/// row, and adds the close marks and the view switch's halves to `hits` by
/// the cells they take.
pub(crate) fn paint_chips(
    state: &TableState,
    right: StripEnd,
    area: Rect,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
    hits: &mut Vec<(StripHit, u32, u32)>,
) -> Option<StripCells> {
    if area.height == 0 {
        return None;
    }
    let (row_count, capabilities, entries, notes) = match right {
        StripEnd::Table { editable } => paint_strip_end(state, editable, area, theme, buf, scene),
        StripEnd::Written(start) => (start, start, 0, None),
    };
    let limit = row_count.saturating_sub(1);
    let left = area.x.saturating_add(1);
    let (shown, end) =
        paint_strip_chips(&state.chips, left, area.y, limit, theme, buf, scene, hits);
    let view_end = match state.source.structured() && !state.parked {
        true => paint_view_chips(state.layout, end, area.y, limit, theme, buf, scene, hits),
        false => end,
    };

    let free = limit.saturating_sub(view_end);
    if free >= HINT_MIN && matches!(right, StripEnd::Table { .. }) {
        let (key_chars, hint) = strip_hint(state);
        let hint = paint::fitted_cells(&hint, usize::from(free));
        let (key, words) = split_at_char(&hint, key_chars);
        let disabled = theme.get(scope::UI_TEXT_DISABLED);
        let key_style = Style {
            fg: theme.get(scope::UI_DATA_STRIP_KEY).fg,
            ..disabled
        };
        paint::write_cells(key, view_end..limit, area.y, key_style, buf);
        let words_at = view_end.saturating_add(text_cells(key));
        paint::write_cells(words, words_at..limit, area.y, disabled, buf);
    }
    // Without a live scene the hairline falls back to a row of glyphs, which
    // would write over the strip.
    let divider = theme.get(scope::UI_DIVIDER);
    if scene.live() && paint::style_rgb(divider.fg).is_some() {
        chrome::hline_edge(buf, area.x, area.y, area.width, divider, scene);
    }
    Some(StripCells {
        shown,
        end,
        view_end,
        row_count,
        capabilities,
        entries,
        notes,
    })
}

/// Paint the chip strip's right side over row `area`, the count of `state`'s
/// rows and the Capability Strip, and answer the columns the count and the
/// Capability Strip start at, with how many of the Capability Strip's entries
/// and of the count's notes fit, as [`StripCells`] holds them.
///
/// The pieces stand one cell apart, and one cell in from the right end. Each
/// entry of the Capability Strip comes first, then a rule in
/// `ui.table.strip.rule`, then the count in `ui.table.count` with its notes in
/// the `ui.table.cell.mixed` foreground and a relation's run time after them
/// in `ui.text.muted`. A piece that does not fit leaves off itself and every
/// piece left of it, and a strip with no count answers the Capability Strip's
/// column for both.
///
/// The notes give way first. The count and the run time take their cells, and
/// the notes that fit beside them follow the count, with a ` · +<n>` of how
/// many are left off.
///
/// The Capability Strip's `edit` entry is lit when `state` is `editable`.
fn paint_strip_end(
    state: &TableState,
    editable: bool,
    area: Rect,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) -> (u16, u16, usize, Option<usize>) {
    let (left, y) = (area.x.saturating_add(1), area.y);
    let text_style = theme.get(scope::UI_TEXT);
    let rule = strip_rule_style(theme);
    let fit = |start: u16, width: u16| {
        start
            .checked_sub(width.saturating_add(1))
            .filter(|&at| at >= left)
    };

    let mut start = area.right();
    let mut entries = 0;
    for (name, lit) in table::capabilities(editable).into_iter().rev() {
        let width = cell_count(name) + 2;
        let Some(at) = fit(start, width) else {
            return (start, start, entries, None);
        };
        let cells = Rect::new(at, y, width, 1);
        let entry = text_style.patch(theme.get(capability_scope(lit)));
        let style = chrome::chip_cells(cells, entry, scene);
        if let Some(ring) = paint::style_rgb(rule.fg).filter(|_| !lit && scene.live()) {
            Panel {
                style: BorderStyle::Light,
                fill: None,
                ..Panel::chip(ring)
            }
            .draw_components(cells, scene);
        }
        text::write_str(buf, at, y, &format!(" {name} "), style);
        start = at;
        entries += 1;
    }

    let (count, notes) = table::count_text(state);
    if count.is_empty() {
        return (start, start, entries, None);
    }
    let time = relation::run_time_text(state).map_or_else(String::new, |time| format!(" {time}"));
    let Some(line) = fit(start, 1) else {
        return (start, start, entries, None);
    };
    let Some(alone) = fit(line, cell_count(&count) + cell_count(&time)) else {
        return (start, start, entries, None);
    };
    let shown = fitting_notes(&notes, alone - left);
    let notes = notes_text(&notes, shown);
    let at = alone - text_cells(&notes);

    chrome::vline(buf, line, y, 1, rule, scene);
    let (count_style, notes_style) = count_styles(theme);
    let after = at + cell_count(&count);
    text::write_str(buf, at, y, &count, count_style);
    text::write_str(buf, after, y, &notes, notes_style);
    let muted = theme.get(scope::UI_TEXT_MUTED);
    text::write_str(buf, after + text_cells(&notes), y, &time, muted);
    (at, start, entries, shown)
}

/// How many of `notes` a chip strip shows in `room` cells, from the first on.
///
/// Where some are left off, the count of them that [`notes_text`] adds fits as
/// well. `None` where not even that count fits.
fn fitting_notes(notes: &[String], room: u16) -> Option<usize> {
    (0..=notes.len())
        .rev()
        .find(|&shown| text_cells(&notes_text(notes, Some(shown))) <= room)
}

/// The words after a chip strip's row count, the first `shown` of `notes` and a
/// ` · +<n>` of how many are left off, or no words for `None`.
fn notes_text(notes: &[String], shown: Option<usize>) -> String {
    let Some(shown) = shown else {
        return String::new();
    };
    let text = notes[..shown].concat();
    match notes.len() - shown {
        0 => text,
        rest => format!("{text} \u{b7} +{rest}"),
    }
}

/// The style of the rules that part a chip strip's row count from the pieces
/// beside it, `ui.table.strip.rule` over `ui.divider`.
fn strip_rule_style(theme: &Theme) -> Style {
    theme
        .get(scope::UI_DIVIDER)
        .patch(theme.get(scope::UI_TABLE_STRIP_RULE))
}

/// The styles of a chip strip's row count and of the notes after it.
///
/// The count reads `ui.table.count` over `ui.text.muted`, and the notes take
/// the `ui.table.cell.mixed` foreground, the count's when the theme leaves it
/// unset.
fn count_styles(theme: &Theme) -> (Style, Style) {
    let count = theme
        .get(scope::UI_TEXT_MUTED)
        .patch(theme.get(scope::UI_TABLE_COUNT));
    let mixed = theme.get(scope::UI_TABLE_CELL_MIXED).fg.or(count.fg);
    (count, Style { fg: mixed, ..count })
}

/// The scope a Capability Strip entry draws in, `ui.table.capability.on` for
/// one the table can do and `ui.table.capability.off` for one it cannot.
fn capability_scope(lit: bool) -> &'static str {
    match lit {
        true => scope::UI_TABLE_CAPABILITY_ON,
        false => scope::UI_TABLE_CAPABILITY_OFF,
    }
}

/// Paint `chips` left to right from column `x` of row `y`, each piece a cell
/// past the one before it and short of column `limit`, and answer how many of
/// them fit and the column past them and the gap after them.
///
/// The word `filter` stands before the first Filter Chip and `sort` before the
/// first Sort Chip. Each chip reads its label and a close mark over a box in
/// its kind's background, as [`chip_scope`] gives the kind. A chip that is not
/// [`Chip::closable`] ends a cell past its label, with no mark and no hit.
///
/// A count of the chips that do not fit follows the ones that do. A count cut
/// short by `limit` answers the column past `limit`. Each close mark drawn adds
/// its cell to `hits`.
#[allow(clippy::too_many_arguments)]
fn paint_strip_chips(
    chips: &[Chip],
    mut x: u16,
    y: u16,
    limit: u16,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
    hits: &mut Vec<(StripHit, u32, u32)>,
) -> (usize, u16) {
    let text_style = theme.get(scope::UI_TEXT);
    let muted = theme.get(scope::UI_TEXT_MUTED);
    let close = theme.get(scope::UI_TABLE_CHIP_CLOSE);

    for (index, (word, chip)) in worded(chips).enumerate() {
        let word_width = word.map_or(0, |word| cell_count(word) + 1);
        let label_width = text_cells(&chip.label);
        let chip_width = label_width + if chip.closable { 4 } else { 2 };
        if x.saturating_add(word_width).saturating_add(chip_width) > limit {
            let more = format!("+{}", chips.len() - index);
            text::write_str_clipped(buf, x, y, &more, muted, limit);
            let end = x.saturating_add(cell_count(&more) + 1);
            return (index, end.min(limit.saturating_add(1)));
        }

        if let Some(word) = word {
            text::write_str(buf, x, y, word, muted);
            x += word_width;
        }
        let cells = Rect::new(x, y, chip_width, 1);
        let style = text_style.patch(theme.get(chip_scope(chip.kind)));
        let style = chrome::chip_cells(cells, style, scene);
        let mark = x + label_width + 2;
        paint::write_cells(&format!(" {} ", chip.label), x..mark, y, style, buf);
        if chip.closable {
            text::write_str(buf, mark, y, "\u{d7} ", style.patch(close));
            hits.push((
                StripHit::CloseChip(index),
                u32::from(mark),
                u32::from(mark) + 1,
            ));
        }

        x += chip_width + 1;
    }
    (chips.len(), x)
}

/// Each of `chips` with the word that stands before it on the strip, `filter`
/// before the first Filter Chip and `sort` before the first Sort Chip.
fn worded(chips: &[Chip]) -> impl Iterator<Item = (Option<&'static str>, &Chip)> {
    let (mut filtered, mut sorted) = (false, false);
    chips.iter().map(move |chip| {
        let word = match chip.kind {
            ChipKind::Filter if !filtered => Some("filter"),
            ChipKind::Sort if !sorted => Some("sort"),
            _ => None,
        };
        filtered |= chip.kind == ChipKind::Filter;
        sorted |= chip.kind == ChipKind::Sort;
        (word, chip)
    })
}

/// The scope a chip of `kind` draws in, a mutation's the set scope and an
/// `into`'s the sink scope.
fn chip_scope(kind: ChipKind) -> &'static str {
    match kind {
        ChipKind::Filter => scope::UI_TABLE_CHIP_FILTER,
        ChipKind::Sort => scope::UI_TABLE_CHIP_SORT,
        ChipKind::Scope => scope::UI_TABLE_CHIP_SCOPE,
        ChipKind::Mutation => scope::UI_TABLE_CHIP_SET,
        ChipKind::Sink => scope::UI_TABLE_CHIP_SINK,
        ChipKind::Step => scope::UI_TABLE_CHIP_STEP,
    }
}

/// Paint the muted word `view` and the layout chips ` tree ` and ` table `
/// from column `x` of row `y`, and answer the column the next piece would
/// take.
///
/// The chip of `layout` draws in `ui.table.view.on` and the other in
/// `ui.table.view.off`. They draw only when all of them fit before `limit`,
/// and each adds its cells to `hits` by the layout it shows.
#[allow(clippy::too_many_arguments)]
fn paint_view_chips(
    layout: TableLayout,
    x: u16,
    y: u16,
    limit: u16,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
    hits: &mut Vec<(StripHit, u32, u32)>,
) -> u16 {
    let chips = [
        (" tree ", TableLayout::Tree),
        (" table ", TableLayout::Grid),
    ];
    let width = chips
        .iter()
        .fold(cell_count("view") + 1, |width, (label, _)| {
            width + cell_count(label) + 1
        });
    if x.saturating_add(width) > limit {
        return x;
    }

    text::write_str(buf, x, y, "view", theme.get(scope::UI_TEXT_MUTED));
    let mut x = x + cell_count("view") + 1;
    let text_style = theme.get(scope::UI_TEXT);
    for (label, shown) in chips {
        let width = cell_count(label);
        let cells = Rect::new(x, y, width, 1);
        let chip = text_style.patch(theme.get(view_scope(shown == layout)));
        let style = chrome::chip_cells(cells, chip, scene);
        text::write_str(buf, x, y, label, style);
        hits.push((StripHit::Layout(shown), u32::from(x), u32::from(x + width)));
        x += width + 1;
    }
    x
}

/// The scope a view switch's half draws in, `ui.table.view.on` for the
/// table's layout and `ui.table.view.off` for the other.
fn view_scope(shown: bool) -> &'static str {
    match shown {
        true => scope::UI_TABLE_VIEW_ON,
        false => scope::UI_TABLE_VIEW_OFF,
    }
}

/// The cells `text` takes, one per character.
fn cell_count(text: &str) -> u16 {
    u16::try_from(text.chars().count()).unwrap_or(u16::MAX)
}

/// The cells `text` takes, a wide char counting two, as
/// [`paint::write_cells`] places it.
fn text_cells(text: &str) -> u16 {
    u16::try_from(text::text_width(text)).unwrap_or(u16::MAX)
}

/// Declare the Table Frame of table `state` over the pane's `area`, a ring set
/// in from the island with the Frame Label cut into its top edge.
///
/// Rows that each map to one record of a file take a dashed ring in the
/// `ui.table.frame.raw` colors, rows that each map to one row of a DuckDB
/// relation a light one in the `ui.table.frame.duck` colors, and rows a query
/// derived a light one in the `ui.table.frame.query` colors. The ring runs
/// through the outer cells that [`table::regions`] leaves clear, and the label
/// takes the top row's. Only stoatty draws a frame, at the backdrop panel
/// protocol or later, under a theme that colors the frame's ring, its label,
/// and the editor surface.
///
/// A pixel table's frame draws where its `pixels` place it, with the label in
/// px on the ring's top edge as [`paint_label`] draws it.
fn paint_frame(
    area: Rect,
    state: &TableState,
    buffers: &BufferRegistry,
    pixels: Option<FramePixels<'_>>,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    if !scene.live() || !frame.backdrop_panels {
        return;
    }
    let (style, ring_scope, label_scope) = match state.frame {
        FrameKind::Raw => (
            BorderStyle::Dashed,
            scope::UI_TABLE_FRAME_RAW,
            scope::UI_TABLE_FRAME_RAW_LABEL,
        ),
        FrameKind::Query => (
            BorderStyle::Light,
            scope::UI_TABLE_FRAME_QUERY,
            scope::UI_TABLE_FRAME_QUERY_LABEL,
        ),
        FrameKind::Duck => (
            BorderStyle::Light,
            scope::UI_TABLE_FRAME_DUCK,
            scope::UI_TABLE_FRAME_DUCK_LABEL,
        ),
    };
    let theme = frame.theme;
    let fg = |name: &str| paint::style_rgb(theme.try_get(name).and_then(|style| style.fg));
    let surface = theme
        .try_get(scope::UI_BACKGROUND)
        .and_then(|style| style.bg);
    let (Some(ring), Some(label_color), Some(base)) =
        (fg(ring_scope), fg(label_scope), paint::style_rgb(surface))
    else {
        return;
    };

    let label = table::frame_label(state, reads_gzip(state, buffers), state.editable(buffers));
    let spec = LabeledRing {
        style,
        radius: FRAME_RADIUS,
        edges: pixels
            .as_ref()
            .map_or(FRAME_EDGES, |pixels| frame_edges(pixels.look, pixels.reach)),
        ring,
        label: &label,
        label_color,
        base,
        label_inset: 1,
    };
    let scale = theme.type_scale(TypeRole::Small);
    let Some(pixels) = pixels else {
        chrome::labeled_ring(area, &spec, scale, buf, scene);
        return;
    };

    // A nudge offsets a panel as it does a run, so the ring goes out under none.
    pixels.placer.end(scene);
    chrome::ring(area, &spec, scene);
    paint_label(pixels.look, &spec, scale, pixels.placer, buf, scene);
}

/// Where a pixel table's ring stands from the outer cells of `look`'s area,
/// top, right, bottom, then left.
///
/// The ring stands at the board's margins inside the Island, whose sides stand
/// `reach` physical px outside the area, so a side whose reach passes its
/// margin stands outside the area's cells.
fn frame_edges(look: &TableBox, reach: [i32; 4]) -> [Edge; 4] {
    array::from_fn(|side| {
        let reach = (reach[side] as f32 / look.metrics.scale).round() as i32;
        edge(i32::from(table::FRAME_MARGIN_PX[side]) - reach)
    })
}

/// Draw `spec`'s label on the top edge of `look`'s frame, as the TableRaw
/// board places it.
///
/// The label is a box in the surface color 12 px tall, which hides the ring's
/// stroke behind the text. The board offsets it from the frame inside its
/// border, so the box's right end stands 12 px in from the inner right edge and
/// its top 7 px over the inner top. The text starts 5 px into the box at
/// `scale`, on a line centered on the box. A frame too narrow to hold the box
/// draws no label.
fn paint_label(
    look: &TableBox,
    spec: &LabeledRing<'_>,
    scale: u16,
    placer: &mut Placer,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let m = &look.metrics;
    let [left, top, width, _] = look.inner();
    let cell = u32::from(m.cell[0]);
    let pad = m.px(LABEL_PAD_PX);
    let chars = spec.label.chars().count();
    let text = (u32::from(text_run::advance_sixteenths(chars, scale)) * cell).div_ceil(16);
    let end = (left + width).saturating_sub(m.px(LABEL_RIGHT_PX));
    let Some(start) = end
        .checked_sub(text + 2 * pad)
        .filter(|&start| start >= left)
    else {
        return;
    };

    // The box and its line start over the frame's top, which can stand in the
    // pane's first row. They anchor on the row above, where the Island's top
    // reaches, so only the screen's top clamps them.
    let area = look.area;
    let above = u16::from(area.y > 0);
    let lifted = Rect::new(
        area.x,
        area.y - above,
        area.width,
        area.height.saturating_add(above),
    );
    let row = u32::from(m.cell[1]);
    let box_top = (top + u32::from(above) * row).saturating_sub(m.px(LABEL_RISE_PX));

    // The ring's stroke hides inside the box of a later panel that is no
    // backdrop, so the label's box is such a panel.
    let (first, last) = (start / cell, end.div_ceil(cell));
    let logical = |px: u32| (px as f32 / m.scale).round() as i32;
    let edges = [
        0,
        logical(last * cell - end),
        logical(row) - i32::from(LABEL_HEIGHT_PX),
        logical(start - first * cell),
    ]
    .map(edge);
    let cells = |px: u32| u16::try_from(px).unwrap_or(u16::MAX);

    let line = placer.line(m, lifted, box_top, scene);
    Panel {
        style: BorderStyle::None_,
        border: spec.base,
        corner_radius: 0,
        fill: Some(spec.base),
        shadow: PanelShadow::None_,
        edges,
        corners: 0,
        fillets: 0,
        fillet_radius: 2,
        hatch: None,
        above_pools: false,
        backdrop: false,
        anchor: None,
    }
    .draw_components(
        Rect::new(
            line.x.saturating_add(cells(first)),
            line.y,
            cells(last - first),
            1,
        ),
        scene,
    );

    let line_top = (box_top + m.px(LABEL_HEIGHT_PX) / 2).saturating_sub(row / 2);
    let line = placer.line(m, lifted, line_top, scene);
    TextRun {
        col: i16::try_from(m.px_cols(start + pad)).unwrap_or(i16::MAX),
        row: 0,
        scale,
        color: spec.label_color,
        bg: None,
        text: spec.label,
        bold: false,
        italic: false,
        follow: 0,
        anchor: None,
    }
    .render(line, buf, scene);
}

/// The edge of a panel's side that stands `inset` logical px inside the
/// panel's outer cells, or outside them for a negative `inset`.
fn edge(inset: i32) -> Edge {
    let px = u8::try_from(inset.unsigned_abs()).unwrap_or(u8::MAX);
    if inset >= 0 {
        Edge::Inset(px)
    } else {
        Edge::Outset(px)
    }
}

/// Draw table `state`'s Import Notice at the lower right of `scratch`'s frame,
/// as the TableRaw board sets it, while the view shows one.
///
/// The box is one occluding bar in the Column Menu's surface, 360 px wide with
/// 6 px corners. Its right edge stands 3 px inside the frame's inner right and
/// its bottom 1 px above the frame's inner bottom, so it follows the pane. It
/// goes out after the rest of the pane, which it hides. It draws none of the
/// board's shadow, since a bar has none.
///
/// Its lines stand 8 px inside its sides at the Caption size, 14 px apart from
/// 6 px under its top, with 4 px more after the heading and after the body. The
/// heading and the body wrap at the chars that fit 344 px. The heading reads
/// bold in `ui.text`, the body in `ui.text.dim`, and the last line holds both
/// of [`table::NOTICE_KEYS`], each key in `ui.data.strip.key`'s foreground and
/// its words in `ui.text.dim`. Each color fades as the pane's colors do.
///
/// A frame narrower than 380 px, or shorter than the box and 40 px, draws no
/// notice.
fn paint_notice_px(
    scratch: &Scratch<'_>,
    state: &TableState,
    compressed: bool,
    theme: &Theme,
    placer: &mut Placer,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let Some([heading, body]) = table::notice_text(state, compressed) else {
        return;
    };
    let look = scratch.look;
    let (m, area) = (&look.metrics, look.area);
    let scale = theme.type_scale(TypeRole::Caption);
    let room = m.cols(NOTICE_WIDTH_PX - 2 * NOTICE_PAD_X_PX);
    let room = pixel_rows::chars_within(room, scale);
    let (heading, body) = (
        text::wrap_text(&heading, room),
        text::wrap_text(&body, room),
    );

    let (pitch, gap, pad) = (
        m.px(NOTICE_LINE_PX),
        m.px(NOTICE_GAP_PX),
        m.px(NOTICE_PAD_Y_PX),
    );
    let count = u32::try_from(heading.len() + body.len() + 1).unwrap_or(u32::MAX);
    let height = count.saturating_mul(pitch).saturating_add(2 * (pad + gap));
    let [.., frame_width, frame_height] = look.frame;
    if frame_width < m.px(NOTICE_MIN_FRAME_PX)
        || frame_height < height.saturating_add(m.px(NOTICE_HEADROOM_PX))
    {
        return;
    }
    let Some(surface) = paint::style_rgb(Some(menu_surface(theme))).or(scratch.surface) else {
        return;
    };

    let [inner_left, inner_top, inner_width, inner_height] = look.inner();
    let right = (inner_left + inner_width).saturating_sub(m.px(NOTICE_RIGHT_PX));
    let bottom = (inner_top + inner_height).saturating_sub(m.px(NOTICE_BOTTOM_PX));
    let box_left = right.saturating_sub(m.px(NOTICE_WIDTH_PX));
    let box_top = bottom.saturating_sub(height);

    // stoatty hides what an occluding bar covers where the bar would stand
    // under no nudge, so the box goes out under none, placed in sixteenths.
    placer.end(scene);
    let (x, y) = (m.px_cols(box_left), m.px_rows16(box_top));
    Bar {
        x: i16::try_from(x).unwrap_or(i16::MAX),
        y: i16::try_from(y).unwrap_or(i16::MAX),
        width: m.px_cols(right) - x,
        height: m.px_rows16(bottom) - y,
        color: scratch.faded(surface),
        radius: NOTICE_RADIUS,
        corners: 0,
    }
    .render_occluding(area, scene);

    let ink = |style: Style| scratch.faded(paint::style_rgb(style.fg).unwrap_or(scratch.fallback));
    let text_style = theme.get(scope::UI_TEXT);
    let dim = ink(text_style.patch(theme.get(scope::UI_TEXT_DIM)));
    let col = m.px_cols(box_left + m.px(NOTICE_PAD_X_PX));
    // A run centers on its cell row, so each line's run anchors where the
    // row's center meets the center of the line's pitch.
    let row = u32::from(m.cell[1]);
    let anchor_y = |top: u32| (top + pitch / 2).saturating_sub(row / 2);

    let mut top = box_top + pad;
    for (lines, color, bold) in [(&heading, ink(text_style), true), (&body, dim, false)] {
        for line in lines {
            let anchor = placer.line(m, area, anchor_y(top), scene);
            TextRun {
                bold,
                ..strip_run(col, line, color, scale)
            }
            .render(anchor, buf, scene);
            top += pitch;
        }
        top += gap;
    }

    let key = ink(theme.get(scope::UI_DATA_STRIP_KEY));
    let [(import_key, import_words), (stay_key, stay_words)] = table::NOTICE_KEYS;
    let (import_words, stay_words) = (format!(" {import_words} \u{b7} "), format!(" {stay_words}"));
    let anchor = placer.line(m, area, anchor_y(top), scene);
    let mut chars = 0;
    for (text, color) in [
        (import_key, key),
        (import_words.as_str(), dim),
        (stay_key, key),
        (stay_words.as_str(), dim),
    ] {
        let start = col.saturating_add(text_run::advance_sixteenths(chars, scale));
        strip_run(start, text, color, scale).render(anchor, buf, scene);
        chars += text.chars().count();
    }
}

/// Draw the join box of `state`'s held join pick in the height that
/// `scratch`'s body gave up for it, as the TableDb board sets it.
///
/// The box is a ring in `ui.border.inactive` with 6 px corners, its sides
/// 6 px inside the frame's inner left, right, and bottom. The ring is a
/// backdrop panel, so it goes out after the frame's ring, which would hide a
/// panel declared before it.
///
/// Its lines of [`join_lines`] draw at the Caption size 8 px inside the ring's
/// 1 px stroke, each line 15 px tall with 3 px between two, from 4 px under
/// the stroke. The count's report stands 24 px after the join's line. A line
/// stops 8 px short of the stroke at the right, cut to what fits. Each color
/// fades as the pane's colors do.
fn paint_join_px(
    scratch: &Scratch<'_>,
    state: &TableState,
    theme: &Theme,
    placer: &mut Placer,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let (Some(lines), look) = (join_lines(state), scratch.look) else {
        return;
    };
    let (m, area) = (&look.metrics, look.area);
    let [inner_left, inner_top, inner_width, inner_height] = look.inner();
    let margin = m.px(table::JOIN_MARGIN_PX);
    let inner_bottom = inner_top + inner_height;
    let (left, right) = (
        inner_left + margin,
        (inner_left + inner_width).saturating_sub(margin),
    );
    let (top, bottom) = (
        inner_bottom.saturating_sub(look.join_height),
        inner_bottom.saturating_sub(margin),
    );
    if look.join_height == 0 || right <= left || bottom <= top {
        return;
    }

    let ink = |name: &str| {
        scratch.faded(paint::style_rgb(theme.get(name).fg).unwrap_or(scratch.fallback))
    };
    // A nudge offsets a panel as it does a run, so the ring goes out under
    // none, on the cells under the box with its edges inset to the box's px.
    placer.end(scene);
    let (cell, row) = (u32::from(m.cell[0]), u32::from(m.cell[1]));
    let (first_col, end_col) = (left / cell, right.div_ceil(cell));
    let (first_row, end_row) = (top / row, bottom.div_ceil(row));
    let logical = |px: u32| (px as f32 / m.scale).round() as i32;
    let cells = |count: u32| u16::try_from(count).unwrap_or(u16::MAX);
    Panel {
        style: BorderStyle::Light,
        border: ink(scope::UI_BORDER_INACTIVE),
        corner_radius: JOIN_RADIUS,
        fill: None,
        shadow: PanelShadow::None_,
        edges: [
            logical(top - first_row * row),
            logical(end_col * cell - right),
            logical(end_row * row - bottom),
            logical(left - first_col * cell),
        ]
        .map(edge),
        corners: 0,
        fillets: 0,
        fillet_radius: 2,
        hatch: None,
        above_pools: false,
        backdrop: true,
        anchor: None,
    }
    .draw_components(
        Rect::new(
            area.x.saturating_add(cells(first_col)),
            area.y.saturating_add(cells(first_row)),
            cells(end_col - first_col),
            cells(end_row - first_row),
        ),
        scene,
    );

    let caption = theme.type_scale(TypeRole::Caption);
    let inset = m.px(1) + m.px(JOIN_PAD_X_PX);
    let col = m.px_cols(left + inset);
    let room = m.px_cols((right.saturating_sub(inset)).saturating_sub(left + inset));
    let gap = m.cols(JOIN_REPORT_GAP_PX);
    let line_px = m.px(table::JOIN_LINE_PX);
    let pitch = line_px + m.px(table::JOIN_GAP_PX);
    let first = top + m.px(1) + m.px(table::JOIN_PAD_PX);
    // A run centers on its cell row, so each line's run anchors where the
    // row's center meets the center of the line's box.
    let tops = iter::successors(Some(first), |top| Some(top + pitch));
    for (line, top) in lines.iter().zip(tops) {
        let anchor = placer.line(m, area, (top + line_px / 2).saturating_sub(row / 2), scene);
        let (mut chars, mut apart) = (0, 0);
        for run in line {
            if run.apart {
                apart = gap.saturating_add(apart);
            }
            let start = text_run::advance_sixteenths(chars, caption).saturating_add(apart);
            let fits = pixel_rows::chars_within(room.saturating_sub(start), caption);
            let text = fitted(&run.text, fits);
            if text.is_empty() {
                break;
            }
            TextRun {
                bold: run.bold,
                ..strip_run(col.saturating_add(start), &text, ink(run.scope), caption)
            }
            .render(anchor, buf, scene);
            chars += text.chars().count();
        }
    }
}

/// Paint the join box of `state`'s held join pick in cells, its lines of
/// [`join_lines`] on the three rows over the bottom border of the frame around
/// `area`.
///
/// The rows draw no ring. Their text stands a cell inside the frame's inner
/// sides, and the count's report stands three cells after the join's line. A
/// line too long for that room ends in U+2026.
fn paint_join(state: &TableState, area: Rect, theme: &Theme, buf: &mut Buffer) {
    let Some(lines) = join_lines(state) else {
        return;
    };
    let bottom = area.bottom().saturating_sub(1);
    let top = bottom
        .saturating_sub(table::JOIN_ROWS)
        .max(area.y.saturating_add(1));
    let (x, end) = (area.x.saturating_add(2), area.right().saturating_sub(2));
    for (line, y) in lines.iter().zip(top..bottom) {
        let mut at = x;
        for run in line {
            if run.apart {
                at = at.saturating_add(JOIN_REPORT_GAP_CELLS);
            }
            let text = paint::fitted_cells(&run.text, usize::from(end.saturating_sub(at)));
            if text.is_empty() {
                break;
            }
            let style = match run.bold {
                true => fg_only(theme.get(run.scope).fg).add_modifier(Modifier::BOLD),
                false => fg_only(theme.get(run.scope).fg),
            };
            paint::write_cells(&text, at..end, y, style, buf);
            at = at.saturating_add(text_cells(&text));

            // A run cut short of the room by a wide char leaves a cell over,
            // which the next run would fill with a second U+2026.
            if text != run.text.as_str() {
                break;
            }
        }
    }
}

/// The join box's three lines for `state`'s held join pick, each a list of
/// its runs, or `None` while the view holds no pick.
///
/// The title reads bold in `ui.text` and the hint in `ui.text.muted`. Between
/// them the line reads each side's relation and column in `ui.text.dim`, the
/// dot between the two in `ui.text.muted`, and the `=` between the sides in
/// `ui.table.catalog.key`. Once the count of the join's rows lands, its
/// report follows the line apart from it in `ui.text.muted`.
fn join_lines(state: &TableState) -> Option<[Vec<JoinRun>; 3]> {
    let catalog = state.catalog.as_ref()?;
    let join = catalog.join.as_ref()?;
    let run = |text: &str, scope: &'static str| JoinRun {
        text: text.to_string(),
        scope,
        bold: false,
        apart: false,
    };

    let mut line = Vec::new();
    for (index, side) in catalog::join_line(join).iter().enumerate() {
        if index > 0 {
            line.push(run(" = ", scope::UI_TABLE_CATALOG_KEY));
        }
        match side.split_once(" \u{b7} ") {
            Some((relation, column)) => line.extend([
                run(relation, scope::UI_TEXT_DIM),
                run(" \u{b7} ", scope::UI_TEXT_MUTED),
                run(column, scope::UI_TEXT_DIM),
            ]),
            None => line.push(run(side, scope::UI_TEXT_DIM)),
        }
    }
    line.extend(catalog.join_report.as_deref().map(|report| JoinRun {
        apart: true,
        ..run(report, scope::UI_TEXT_MUTED)
    }));

    Some([
        vec![JoinRun {
            bold: true,
            ..run(JOIN_TITLE, scope::UI_TEXT)
        }],
        line,
        vec![run(JOIN_HINT, scope::UI_TEXT_MUTED)],
    ])
}

/// The columns of `widths` from column `first` that fit the grid, from the
/// cell after the gutter, each as wide as [`shown_chars`] answers.
fn placed_columns(widths: &[u16], first: usize, regions: TableRegions) -> Vec<Placed> {
    let right = regions.header.right();
    let mut columns = Vec::new();
    let mut x = regions.header.x.saturating_add(regions.gutter);
    for (index, &width) in widths.iter().enumerate().skip(first) {
        let fits = |width: u16| x.saturating_add(width).saturating_add(2) <= right;
        let Some(width) = shown_chars(width, index == first, fits) else {
            break;
        };

        columns.push(Placed {
            index,
            at: x + 1,
            end: x + 1 + width,
        });
        x += width + 2;
    }
    columns
}

/// The columns of `widths`, in chars at `scale`, from column `first` that fit
/// `look`'s pixel grid, from the rows' lead to the frame's inner right, each in
/// the chars that [`shown_chars`] answers.
fn placed_px(widths: &[u16], first: usize, look: &TableBox, scale: u16) -> Vec<PxColumn> {
    let [left, _, inner_width, _] = look.inner();
    let right = left + inner_width;
    let mut x = left + look.metrics.px(TableBox::LEAD_PX);
    let mut columns = Vec::new();
    for (index, &chars) in widths.iter().enumerate().skip(first) {
        let fits = |chars: u16| x + look.column_px(chars, scale) <= right;
        let Some(chars) = shown_chars(chars, index == first, fits) else {
            break;
        };

        let width = look.column_px(chars, scale);
        columns.push(PxColumn {
            index,
            left: x,
            width,
            chars,
        });
        x += width;
    }
    columns
}

/// The chars that a grid shows of a column `chars` wide, or `None` for a column
/// it leaves off.
///
/// The `first` column a grid shows takes the most chars that `fits` allows, at
/// least one, so that a cursor on a column wider than the grid still stands on
/// a cell. Every later column shows whole or not at all.
pub(crate) fn shown_chars(chars: u16, first: bool, fits: impl Fn(u16) -> bool) -> Option<u16> {
    match first {
        true => (1..=chars).rev().find(|&chars| fits(chars)),
        false => fits(chars).then_some(chars),
    }
}

/// Fill the cursor's row with the row cursor's background, and the cursor's
/// own cell with the column cursor's, where the grid shows them.
///
/// A cursor on its row's number fills the row alone. So does a cursor on a
/// detail row, which fills the open row's line while [`paint_detail_row`]
/// fills its own.
fn paint_cursor(
    state: &TableState,
    columns: &[Placed],
    regions: TableRegions,
    theme: &Theme,
    buf: &mut Buffer,
) {
    let Some(shown) = shown_row(state, state.cursor.0, regions.body.height) else {
        return;
    };
    let y = regions.body.y.saturating_add(shown);

    let row_bg = theme.get(scope::UI_TABLE_ROW_CURSOR).bg;
    fill(buf, regions.body.left()..regions.body.right(), y, row_bg);
    if state.spot != GridSpot::Cell {
        return;
    }
    if let Some(placed) = columns.iter().find(|placed| placed.index == state.cursor.1) {
        let column_bg = theme.get(scope::UI_TABLE_COLUMN_CURSOR).bg;
        fill(buf, placed.slot(), y, column_bg);
    }
}

/// The body line that row `row` of `state`'s result shows on, counted from the
/// first line the body shows, or [`None`] when it is none of the body's
/// `body_rows` lines.
///
/// A run sends its rows in batches, and the cursor stays past the rows a
/// shorter result has sent until the run ends, so a row past the result's
/// shows on no line.
pub(crate) fn shown_row(state: &TableState, row: usize, body_rows: u16) -> Option<u16> {
    state
        .line_of(row)
        .checked_sub(state.scroll.0)
        .filter(|_| row < state.result.rows.len())
        .and_then(|shown| u16::try_from(shown).ok())
        .filter(|&shown| shown < body_rows)
}

/// Set the background of the cells `xs` of row `y` to `bg`, or leave them
/// when `bg` is [`None`].
pub(crate) fn fill(buf: &mut Buffer, xs: Range<u16>, y: u16, bg: Option<Color>) {
    let Some(bg) = bg else {
        return;
    };
    for x in xs {
        buf[(x, y)].set_bg(bg);
    }
}

/// Paint the header row of `state`'s grid with the names, marks, and tags of
/// `columns`.
///
/// A column a Filter Chip tests carries [`FILTER_MARK`] after its name in the
/// filter chip's foreground, and one a Sort Chip orders by carries the sort's
/// arrow in the sort chip's. In a `focused` pane the cursor's column fills
/// with the column cursor's background, its name, marks, and tag on it, unless
/// the cursor stands on its row's number.
fn paint_header(
    state: &TableState,
    columns: &[Placed],
    focused: bool,
    regions: TableRegions,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let header = regions.header;
    if header.height == 0 {
        return;
    }
    let style = header_row(header, theme, buf, scene);
    let tag_style = header_type_style(theme);

    let cursor_bg = theme
        .get(scope::UI_TABLE_COLUMN_CURSOR)
        .bg
        .filter(|_| focused && state.spot == GridSpot::Cell);
    let scale = theme.type_scale(TypeRole::Small);
    let previews = state.previews();
    for placed in columns {
        // A tag draws over an opaque box of the bg it is given, so the cursor
        // column's tag takes the cursor's bg along with its cells.
        let style = match cursor_bg {
            Some(bg) if placed.index == state.cursor.1 => {
                fill(buf, placed.slot(), header.y, Some(bg));
                style.bg(bg)
            },
            _ => style,
        };
        let column = &state.result.columns[placed.index];
        let room = usize::from(placed.end - placed.at);
        let name = paint::fitted_cells(&column.name, room);
        let name_cells = text::text_width(&name);
        let marks = table::header_marks(&state.chips, &column.name);
        let mark_cells = match name_cells + marks.cells() <= room {
            true => marks.cells(),
            false => 0,
        };
        let tag_bg = paint::style_rgb(style.bg);
        let tag_columns: fn(&str) -> usize = match chrome::run_colors(tag_style, tag_bg, scene) {
            Some(_) => |tag| tag.chars().count(),
            None => text::text_width,
        };
        let tag = table::type_tag(state, column)
            .filter(|tag| name_cells + mark_cells + 1 + tag_columns(tag) <= room);
        let label_cells = name_cells + mark_cells + tag.map_or(0, |tag| 1 + tag_columns(tag));

        let at = aligned(placed, column, label_cells, previews);
        paint::write_cells(&name, at..placed.end, header.y, style, buf);
        let mut x = at + u16::try_from(name_cells).unwrap_or(u16::MAX);
        if mark_cells > 0 {
            let mark_style = |scope| Style {
                fg: theme.get(scope).fg.or(style.fg),
                ..style
            };
            if marks.filtered {
                let mark = format!(" {FILTER_MARK}");
                text::write_str(
                    buf,
                    x,
                    header.y,
                    &mark,
                    mark_style(scope::UI_TABLE_CHIP_FILTER),
                );
                x += 2;
            }
            if let Some(arrow) = marks.sorted {
                let mark = format!(" {arrow}");
                text::write_str(
                    buf,
                    x,
                    header.y,
                    &mark,
                    mark_style(scope::UI_TABLE_CHIP_SORT),
                );
                x += 2;
            }
        }
        if let Some(tag) = tag {
            let tag_x = x + 1;
            chrome::text(
                buf, tag_x, header.y, placed.end, tag, tag_style, tag_bg, scale, scene,
            );
        }
    }
}

/// Fill the row `header` with the [`header_style`], ruled off by a hairline in
/// the [`strip_rule_style`] inside stoatty, and answer the style its names
/// take.
fn header_row(header: Rect, theme: &Theme, buf: &mut Buffer, scene: &mut ApcScene) -> Style {
    let style = header_style(theme);
    for x in header.left()..header.right() {
        buf[(x, header.y)].set_style(style);
    }

    let rule = strip_rule_style(theme);
    if scene.live() && paint::style_rgb(rule.fg).is_some() {
        chrome::hline_edge(buf, header.x, header.y, header.width, rule, scene);
    }
    style
}

/// The style of a table header's names, bold over `ui.table.header`, whose
/// background fills the header.
fn header_style(theme: &Theme) -> Style {
    theme
        .get(scope::UI_TEXT)
        .add_modifier(Modifier::BOLD)
        .patch(theme.get(scope::UI_TABLE_HEADER))
}

/// The style of a table header's Type Tags, `ui.table.header.type` over
/// `ui.text`, which leaves the tags out of the names' bold.
fn header_type_style(theme: &Theme) -> Style {
    theme
        .get(scope::UI_TEXT)
        .patch(theme.get(scope::UI_TABLE_HEADER_TYPE))
}

/// Whether `state`'s grid draws its cursor, in a pane that is `focused` or not.
///
/// The grid draws it while the pane holds the focus and the keys go to the
/// grid or to its Column Menu, which keeps the cursor under the menu.
fn grid_has_focus(state: &TableState, focused: bool) -> bool {
    focused && matches!(state.focus, TableFocus::Grid | TableFocus::Menu)
}

/// The style of a table's row numbers, `ui.table.row.number` over `ui.text`.
fn row_number_style(theme: &Theme) -> Style {
    theme
        .get(scope::UI_TEXT)
        .patch(theme.get(scope::UI_TABLE_ROW_NUMBER))
}

/// The mark before the number of `state`'s result row `row`, [`TREE_OPEN`]
/// while the row is open and [`TREE_CLOSED`] while it has a nested value to
/// open, as the StructTable board leads such a row.
fn row_mark(state: &TableState, row: usize) -> Option<&'static str> {
    if state.open() == Some(row) {
        return Some(TREE_OPEN);
    }
    state.expands(row).then_some(TREE_CLOSED)
}

/// The style a table's editors fall back to, `ui.text` on the background of
/// `ui.table.query`, or on none where the scope sets none.
fn query_style(theme: &Theme) -> Style {
    let text = theme.get(scope::UI_TEXT);
    theme
        .get(scope::UI_TABLE_QUERY)
        .bg
        .map_or(text, |bg| text.bg(bg))
}

/// Where text `cells` cells wide starts in `placed`, flush right for a column
/// [`flush_right`] picks and flush left otherwise.
fn aligned(placed: &Placed, column: &Column, cells: usize, previews: bool) -> u16 {
    if !flush_right(column, previews) {
        return placed.at;
    }
    let cells = u16::try_from(cells).unwrap_or(u16::MAX);
    placed.end.saturating_sub(cells).max(placed.at)
}

/// Whether `column`'s name and cells stand flush right, as they do in a column
/// whose values are numbers, or lists that read their counts.
///
/// A list cell reads its count as `[n]` unless the grid `previews` it, so a
/// column of counts lines them up as a column of numbers lines up its digits,
/// while a column of previews starts at the left as text does.
fn flush_right(column: &Column, previews: bool) -> bool {
    column.kinds.numeric() || (!previews && column.kinds.dominant() == Some(Kind::List))
}

/// `value` when its grid cell draws it as its [`shape::preview`], a record or
/// a list in a grid that `previews` them.
fn previewed(value: Option<&Value>, previews: bool) -> Option<&Value> {
    value.filter(|value| previews && matches!(value.kind(), Kind::List | Kind::Record))
}

/// `text` as it fits `room` cells, ending in U+2026 when it is longer.
pub(crate) fn fitted(text: &str, room: usize) -> Cow<'_, str> {
    if text.chars().count() <= room {
        return Cow::Borrowed(text);
    }
    match room {
        0 => Cow::Borrowed(""),
        _ => Cow::Owned(format!("{}\u{2026}", text::clip_to_width(text, room - 1))),
    }
}

/// The chip strip's hint for `state`, as the count of its first chars that
/// read as a key and the whole hint, before [`paint::fitted_cells`] cuts it to
/// the strip.
///
/// A table with a pending write reads [`table::sink_hint`], its apply key
/// first. Any other reads [`STRIP_HINT`], which has no key.
fn strip_hint(state: &TableState) -> (usize, Cow<'static, str>) {
    match table::sink_hint(state) {
        Some((key, words)) => (key.chars().count(), Cow::Owned(format!("{key}{words}"))),
        None => (0, Cow::Borrowed(STRIP_HINT)),
    }
}

/// `text` split after its first `chars` chars, all of it first when it holds
/// no more than that.
fn split_at_char(text: &str, chars: usize) -> (&str, &str) {
    let at = text
        .char_indices()
        .nth(chars)
        .map_or(text.len(), |(at, _)| at);
    text.split_at(at)
}

#[cfg(test)]
mod tests {
    use super::{
        ROW_NUMBER_PAD_PX, TREE_CLOSED, TreeStyles, caret_window, fitted, foot_lines, frame_edges,
        placed_px, shown_chars, value_pieces, write_lead_number,
    };
    use crate::render::{paint, text::text_width};
    use ratatui::{layout::Rect, style::Style};
    use std::borrow::Cow;
    use stoat_state::{
        app::DEFAULT_KEYMAP,
        kit::{
            shape::{Ink, TreeRow, ValueSpan},
            value::Kind,
        },
        picker::RowMetrics,
        table::TableBox,
        test_fixture::render_job_list::{M1, M2},
        theme::{FULL_CELL_SCALE, Theme},
    };
    use stoat_widgets::text_run;
    use stoatty_protocol::command::Edge;

    /// A catalog foot wraps by whole hint. At 30 columns the three hints fill
    /// one line, at 29 the third breaks to a line of its own, and the line
    /// before the break keeps the ` ·` after its last hint. A hint wider than
    /// the room stands on a line of its own.
    #[test]
    fn foot_lines_wrap_by_whole_hint() {
        let hints = [("Tab", "grid"), ("Ret", "open"), ("i", "import")]
            .map(|(key, label)| (key.to_string(), label.to_string()));
        let line = |texts: &[(&str, bool)]| -> Vec<(String, bool)> {
            texts
                .iter()
                .map(|&(text, key)| (text.to_string(), key))
                .collect()
        };
        let (tab, ret, import) = (("Tab", true), ("Ret", true), ("i", true));

        assert_eq!(
            [
                foot_lines(&hints, 30, text_width),
                foot_lines(&hints, 29, text_width),
                foot_lines(&hints, 4, text_width),
            ],
            [
                vec![line(&[
                    tab,
                    (" grid \u{b7} ", false),
                    ret,
                    (" open \u{b7} ", false),
                    import,
                    (" import", false),
                ])],
                vec![
                    line(&[tab, (" grid \u{b7} ", false), ret, (" open \u{b7}", false)]),
                    line(&[import, (" import", false)]),
                ],
                vec![
                    line(&[tab, (" grid \u{b7}", false)]),
                    line(&[ret, (" open \u{b7}", false)]),
                    line(&[import, (" import", false)]),
                ],
            ],
        );
    }

    /// A key of a wide glyph takes two columns of a foot in cells, and one of a
    /// foot in runs.
    #[test]
    fn a_wide_key_wraps_a_foot_by_its_measure() {
        let hints = [("\u{65e5}", "grid"), ("Ret", "open")]
            .map(|(key, label)| (key.to_string(), label.to_string()));
        let counts = [18, 17, 16].map(|room| {
            let lines = |columns: fn(&str) -> usize| foot_lines(&hints, room, columns).len();
            [lines(text_width), lines(|text| text.chars().count())]
        });

        assert_eq!(counts, [[1, 1], [2, 1], [2, 2]]);
    }

    /// A pixel table's ring stands at the board's margins inside the Island at
    /// any scale, and outside the pane's cells where the Island reaches past a
    /// margin.
    #[test]
    fn the_ring_stands_at_the_margins_inside_the_island() {
        let edges = |metrics, reach| {
            let look = TableBox::of(metrics, Rect::new(0, 0, 40, 12), reach, 1, false);
            frame_edges(&look, reach)
        };

        assert_eq!(
            [edges(M1, [4, 1, 12, 1]), edges(M2, [8, 2, 24, 2])],
            [[
                Edge::Inset(4),
                Edge::Inset(5),
                Edge::Outset(6),
                Edge::Inset(5)
            ]; 2],
        );
    }

    /// A pixel cell editor's column shows its caret's line around the caret, for
    /// each place of the caret. The caret stands past the column's chars behind a
    /// line that fills them, and inside them on every other line. A column with no
    /// room for a char takes one.
    #[test]
    fn a_caret_window_shows_the_chars_around_the_caret() {
        let windows = |text, room| [0, 1, 2, 3, 4, 5].map(|caret| caret_window(text, caret, room));

        assert_eq!(
            [
                windows("abcde", 3),
                windows("ab\ncd", 3),
                windows("\nabc\n", 3),
                windows("abcde", 0),
            ],
            [
                [
                    ("abc", 0),
                    ("abc", 1),
                    ("abc", 2),
                    ("bcd", 2),
                    ("cde", 2),
                    ("de", 2),
                ],
                [
                    ("ab", 0),
                    ("ab", 1),
                    ("ab", 2),
                    ("cd", 0),
                    ("cd", 1),
                    ("cd", 2),
                ],
                [
                    ("", 0),
                    ("abc", 0),
                    ("abc", 1),
                    ("abc", 2),
                    ("abc", 3),
                    ("", 0),
                ],
                [("a", 0), ("b", 0), ("c", 0), ("d", 0), ("e", 0), ("", 0)],
            ],
        );
    }

    /// A pixel column fits the name it was sized for whole, though its text
    /// span rounds a sixteenth short of the name.
    ///
    /// At the Ui scale 232 on an 8 by 17 px cell, a 5-char column's span is 72
    /// sixteenths for the name's advance of 73. A 6-char name still ends in
    /// U+2026 within the column's 5 chars.
    #[test]
    fn a_column_fits_the_name_it_was_sized_for() {
        let metrics = RowMetrics {
            cell: [8, 17],
            scale: 1.0,
        };
        let look = TableBox::of(metrics, Rect::new(0, 0, 80, 24), [0; 4], 1, false);
        let columns = placed_px(&[5], 0, &look, 232);
        let [column] = &columns[..] else {
            panic!("one column, not {}", columns.len());
        };
        let span = column.text_span(&metrics);

        assert_eq!(
            (
                span.end - span.start,
                text_run::advance_sixteenths(5, 232),
                [column.fit("price"), column.fit("prices")].map(Cow::into_owned),
            ),
            (72, 73, ["price", "pric\u{2026}"].map(String::from)),
        );
    }

    /// A grid's first column shows the chars that fit, at least one of them, and
    /// a later one shows whole or not at all.
    #[test]
    fn only_the_first_column_shows_cut() {
        let shown =
            |first, room| [2, 5].map(|chars| shown_chars(chars, first, |chars| chars <= room));

        assert_eq!(
            [shown(true, 3), shown(true, 0), shown(false, 3)],
            [[Some(2), Some(3)], [None, None], [Some(2), None]],
        );
    }

    /// At ermine's Small scale 208 a one-digit row number keeps the space
    /// after its mark in the 26 px before the number's end on a 9 px cell. A
    /// two-digit number there, and a one-digit number at a full cell as a
    /// harness draws it, leave the space out.
    #[test]
    fn a_long_row_number_leaves_out_its_marks_space() {
        let room = M1.cols(TableBox::LEAD_PX - ROW_NUMBER_PAD_PX);
        let lead = |mark, ordinal, scale| {
            let mut text = String::new();
            let advance = write_lead_number(&mut text, mark, ordinal, room, scale);
            (text, advance)
        };

        assert_eq!(
            [
                lead(Some(TREE_CLOSED), 1, 208),
                lead(Some(TREE_CLOSED), 10, 208),
                lead(Some(TREE_CLOSED), 1, FULL_CELL_SCALE),
                lead(None, 10, 208),
            ],
            [
                ("\u{25b8} 1", 39),
                ("\u{25b8}10", 39),
                ("\u{25b8}1", 32),
                ("10", 26),
            ]
            .map(|(text, advance)| (text.to_string(), advance)),
        );
    }

    /// A value that fits reads a piece per span in the style of its ink, and
    /// one with no span reads whole in the style of its kind. A value cut
    /// short keeps its first chars in the styles of their pieces, and the
    /// U+2026 that ends it takes the style of the piece it lands in, so the
    /// pieces past that one drop. A value whose chars fit but whose cells do
    /// not is cut by a fitter that counts cells.
    #[test]
    fn a_value_reads_a_piece_per_ink_and_a_cut_ends_in_its_piece_s_style() {
        let (config, _) = stoat_config::parse(DEFAULT_KEYMAP);
        let theme = Theme::from_config(&config.expect("the shipped config parses"), "ermine_night")
            .expect("ermine_night loads");
        let styles = TreeStyles::new(&theme);
        let pieces = |row: TreeRow, room, fit: fn(&str, usize) -> Cow<'_, str>| {
            value_pieces(&row, room, &styles, fit)
                .into_iter()
                .map(|(piece, style)| (piece.into_owned(), style))
                .collect::<Vec<(String, Style)>>()
        };
        let every = tree_row(
            "Some(\"a\", 1, true)",
            Kind::Tagged,
            &[
                (4, Ink::Name),
                (5, Ink::Punct),
                (8, Ink::String),
                (10, Ink::Punct),
                (11, Ink::Number),
                (13, Ink::Punct),
                (17, Ink::Plain),
                (18, Ink::Punct),
            ],
        );
        let drop = tree_row(
            "Drop(14, 32)",
            Kind::Tagged,
            &[
                (4, Ink::Name),
                (5, Ink::Punct),
                (7, Ink::Number),
                (9, Ink::Punct),
                (11, Ink::Number),
                (12, Ink::Punct),
            ],
        );
        let string = tree_row("\"abcdef\"", Kind::String, &[]);
        let wide = tree_row(
            "Some(\"\u{6771}\u{4eac}\")",
            Kind::Tagged,
            &[
                (4, Ink::Name),
                (5, Ink::Punct),
                (13, Ink::String),
                (14, Ink::Punct),
            ],
        );
        let piece = |text: &str, style| (text.to_string(), style);
        let (name, punct, number) = (styles.variant, styles.null, styles.number);

        assert_eq!(
            [
                pieces(every, 18, fitted),
                pieces(drop, 7, fitted),
                pieces(string, 4, fitted),
                pieces(wide, 10, paint::fitted_cells),
            ],
            [
                vec![
                    piece("Some", name),
                    piece("(", punct),
                    piece("\"a\"", styles.string),
                    piece(", ", punct),
                    piece("1", number),
                    piece(", ", punct),
                    piece("true", styles.text),
                    piece(")", punct),
                ],
                vec![
                    piece("Drop", name),
                    piece("(", punct),
                    piece("1\u{2026}", number)
                ],
                vec![piece("\"ab\u{2026}", styles.string)],
                vec![
                    piece("Some", name),
                    piece("(", punct),
                    piece("\"\u{6771}\u{2026}", styles.string),
                ],
            ],
        );
    }

    /// A tree row of a value of `kind` that reads `value` in `spans`.
    fn tree_row(value: &str, kind: Kind, spans: &[(usize, Ink)]) -> TreeRow {
        TreeRow {
            depth: 0,
            label: String::new(),
            tag: None,
            kind: String::new(),
            value: value.to_string(),
            spans: spans
                .iter()
                .map(|&(end, ink)| ValueSpan { end, ink })
                .collect(),
            comment: None,
            note: None,
            path: String::new(),
            expandable: false,
            expanded: false,
            record: 0,
            column: None,
            value_kind: kind,
            recovered: false,
        }
    }
}
