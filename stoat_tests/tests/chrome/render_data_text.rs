use crate::render_table;
use crossterm::event::{MouseButton, MouseEventKind};
use lsp_types::{Diagnostic, DiagnosticSeverity, Position, Range as LspRange};
use ratatui::{
    buffer::Cell,
    layout::Rect,
    style::{Color, Modifier, Style},
};
use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use stoat::{
    EventLoop, action_handlers, apc_emit, app, buffer_lifecycle, commit_picker,
    display_map::{GutterNumbering, InlayKind, PreviewPart, PreviewText},
    editor_state::EditorState,
    line_marks::MarkLayer,
    pane::View,
    render::{TypeScale, editor},
    table::{self, TABLE_RUN_DEBOUNCE},
    test_fixture::{
        drain_apc, mouse_event,
        render_job_list::M1,
        table::{ITEMS_JSON, ORDERS_JSON},
    },
    test_harness::{self, TestHarness},
    theme::{FULL_CELL_SCALE, PanelRole, TypeRole},
    theme_colors::dim_rgb,
};
use stoat_action::{
    DeleteSelection, DrillIntoRecords, MoveDown, OpenFileFinder, SaveBuffer, SetTheme,
};
use stoat_config::{LineNumbers, MinimapMode, TabBarMode};
use stoat_text::Bias;
use stoat_widgets::text_run;
use stoatty_protocol::{
    PROTOCOL_VERSION,
    command::{
        BarCommand, Command, Edge, IconKind, TextRunCommand, decode_stream,
        panel::{self, CORNER_BOTTOM_LEFT, CORNER_BOTTOM_RIGHT, CORNER_TOP_LEFT, CORNER_TOP_RIGHT},
    },
};
use tokio::sync::mpsc;

/// ermine_night's box of the Structured strip's lit view word, the board's
/// `#3e434e`, and the strip's rule, its divider color.
const LIT_BOX: [u8; 3] = [0x3e, 0x43, 0x4e];
pub(crate) const STRIP_RULE: [u8; 3] = [0x22, 0x25, 0x2b];

/// ermine_night's editor surface, which an unfocused pane's colors fade
/// toward.
pub(crate) const SURFACE: [u8; 3] = [0x17, 0x19, 0x1e];

/// ermine_night's fold chip, the StructText board's `#22252b` box under its
/// `#838a98` label.
const CHIP_BOX: [u8; 3] = [0x22, 0x25, 0x2b];
const CHIP_LABEL: [u8; 3] = [0x83, 0x8a, 0x98];

/// ermine_night's gutter colors for a data file, the StructText board's
/// `#5b616d` fold arrow, `#dfe2e8` number of the cursor's line, and `#22252b`
/// rule.
const ARROW: [u8; 3] = [0x5b, 0x61, 0x6d];
const CURSOR_NUMBER: [u8; 3] = [0xdf, 0xe2, 0xe8];
const GUTTER_RULE: [u8; 3] = [0x22, 0x25, 0x2b];

/// ermine_night's fill of a plain file's cursor line, and of a data file's,
/// the boards' `#1c2230`.
const CURSOR_FILL: [u8; 3] = [0x1b, 0x1e, 0x24];
const DATA_CURSOR_FILL: [u8; 3] = [0x1c, 0x22, 0x30];

/// ermine_night's `ui.text.disabled`, the StructText board's `#5b616d`, which
/// a quiet line-end note draws in.
const NOTE: [u8; 3] = [0x5b, 0x61, 0x6d];

/// ermine_night's `ui.diagnostic.warning`, the StructText board's `#e8bd6a`,
/// which a schema note draws in.
pub(crate) const WARNING: [u8; 3] = [0xe8, 0xbd, 0x6a];

/// ermine_night's `ui.gutter.moved`, the StructStyleEdits board's `#7fb0ff`,
/// the key blue, which the mark of a line that a sort wrote draws in.
const MOVED: [u8; 3] = [0x7f, 0xb0, 0xff];

/// ermine_night's `ui.data.note.edit`, the StructViewFormat board's `#8fd18a`,
/// which the note of an unsaved edit draws in.
const EDIT_NOTE: [u8; 3] = [0x8f, 0xd1, 0x8a];

/// The sixteenths of a 9 px cell that the board's 24 px gap before a
/// line-end note takes.
const NOTE_GAP: i16 = 43;

/// ermine_night's indent guide, the StructText board's `#272b33`.
const GUIDE: [u8; 3] = [0x27, 0x2b, 0x33];

/// Sixteenths from a data file's gutter's left edge to its text, 63 px of a
/// 9 px cell, which is the seventh cell.
const LANE_TEXT: i16 = 112;

/// Sixteenths from a data file's label gutter's left edge to its text, nine
/// cells, the first cell edge past the View Format board's 73 px.
const LABEL_TEXT: i16 = 144;

/// ermine_night's `ui.gutter.column`, the View Format board's `#5b616d` colon
/// and column of a `line:column` label.
const COLUMN: [u8; 3] = [0x5b, 0x61, 0x6d];

/// ermine_night's colors for the Structured strip's words, as the StructText
/// board draws them. In order they color the format word, the lit view word,
/// the strip's muted words, the hints' chords, and the rules between the
/// tail's parts.
const FORMAT_WORD: [u8; 3] = [0x8f, 0xd1, 0x8a];
const LIT_WORD: [u8; 3] = [0xdf, 0xe2, 0xe8];
pub(crate) const MUTED: [u8; 3] = [0x83, 0x8a, 0x98];
pub(crate) const CHORD: [u8; 3] = [0x6c, 0xc7, 0xd6];
const GAP_RULE: [u8; 3] = [0x3e, 0x43, 0x4e];

/// ermine_night's `ui.data.strip.state`, the StructViewFormat board's
/// `#6cc7d6` over `#1b2a2d`, which the View Format chip's words and box take.
/// The status row reads `view formatted` in the same `#6cc7d6`.
const STATE: [u8; 3] = [0x6c, 0xc7, 0xd6];
const STATE_BOX: [u8; 3] = [0x1b, 0x2a, 0x2d];

/// ermine_night's colors for a parse's error and warning counts, as the
/// StructTextErrors board draws them.
const ERROR_COUNT: [u8; 3] = [0xf2, 0x77, 0x7f];
const WARNING_COUNT: [u8; 3] = [0xe8, 0xbd, 0x6a];

/// ermine_night's `ui.tag.data` and `ui.tag.data.config`, the colors the
/// StructText and StructTextRon boards' status rows draw `json` and `ron` in.
const JSON_WORD: [u8; 3] = [0x8f, 0xd1, 0x8a];
const RON_WORD: [u8; 3] = [0xe8, 0xbd, 0x6a];

/// ermine_night's `ui.table.chip.filter` foreground, the StructQueryFilter
/// board's `#e8bd6a`, which a reshaped file's status row draws its query's
/// words in.
const QUERY_WORDS: [u8; 3] = [0xe8, 0xbd, 0x6a];

/// ermine_night's `ui.diagnostic.error`, the StructTextErrors board's
/// `#f2777f`, which an error line's mark draws in.
pub(crate) const DIAGNOSTIC_ERROR: [u8; 3] = [0xf2, 0x77, 0x7f];

/// ermine_night's `syntax.property.kit`, `syntax.operator.kit`, and
/// `syntax.keyword.kit` foregrounds, the StructQueryMutate board's `#7fb0ff`,
/// `#7c8390`, and `#c59af0`, which an `E-multi` row draws `many`, `:`, and
/// `true` in.
pub(crate) const MANY_INKS: [[u8; 3]; 3] =
    [[0x7f, 0xb0, 0xff], [0x7c, 0x83, 0x90], [0xc5, 0x9a, 0xf0]];

/// ermine_night's `ui.diagnostic.error.ground`, the StructTextErrors board's
/// `#3a1e22`, which an error's text stands on.
pub(crate) const ERROR_GROUND: [u8; 3] = [0x3a, 0x1e, 0x22];

/// ermine_night's `ui.data.ground.tested`, the StructQueryFilter board's
/// `#3a3220`, which a value a hosted filter tests stands on.
pub(crate) const TESTED_GROUND: [u8; 3] = [0x3a, 0x32, 0x20];

/// ermine_night's `ui.data.ground.written`, the StructQueryMutate board's
/// `#25402a`, which a value a hosted `set` previews stands on.
const WRITTEN_GROUND: [u8; 3] = [0x25, 0x40, 0x2a];

/// ermine_night's `ui.data.ground.picked`, the StructQueryMenu board's
/// `#2a3a52`, which the value the Value Menu acts on stands on.
const PICKED_GROUND: [u8; 3] = [0x2a, 0x3a, 0x52];

/// ermine_night's `ui.surface.raised`, the StructQueryMenu board's `#1e2127`,
/// which the Value Menu's popout fills.
const RAISED: [u8; 3] = [0x1e, 0x21, 0x27];

/// ermine_night's `ui.selection`, the StructQueryMenu board's `#23324a`,
/// which the Value Menu's selected row fills.
const SELECTION: [u8; 3] = [0x23, 0x32, 0x4a];

/// ermine_night's `syntax.keyword.kit`, the StructQueryMenu board's
/// `#c59af0`, which the Value Menu's select row labels in.
const KIT_KEYWORD: [u8; 3] = [0xc5, 0x9a, 0xf0];

/// ermine_night's `ui.text.disabled`, the StructQueryMenu board's `#5b616d`,
/// which the Ghost Line's clause and its accent draw in.
const GHOST: [u8; 3] = [0x5b, 0x61, 0x6d];

/// The clause that the Value Menu's first row writes for the first order's
/// tier, which the Ghost Line shows while the row is selected.
const GOLD_FILTER: &str = "filter customer.tier == \"gold\"";

/// A query of two lines that keeps the first order, whose tier the Ghost Line
/// tests open the Value Menu on.
const TWO_LINES: &str = "filter status == \"paid\"\nsort {-total}";

/// Every corner of a panel, which a box that meets no value rounds.
const EVERY_CORNER: u8 =
    CORNER_TOP_LEFT | CORNER_TOP_RIGHT | CORNER_BOTTOM_RIGHT | CORNER_BOTTOM_LEFT;

/// ermine_night's `ui.data.fix`, the StructTextErrors board's `#6cc7d6` over
/// `#1b2a2d`, which a fix chip's label and box take.
pub(crate) const FIX_LABEL: [u8; 3] = [0x6c, 0xc7, 0xd6];
pub(crate) const FIX_BOX: [u8; 3] = [0x1b, 0x2a, 0x2d];

/// ermine_night's colors for a data file's tokens, as the StructText and
/// StructTextRon boards draw them.
const KEY: Color = Color::Rgb(0x7f, 0xb0, 0xff);
const KEY_QUOTE: Color = Color::Rgb(0x4d, 0x6a, 0x94);
const STRING: Color = Color::Rgb(0x8f, 0xd1, 0x8a);
const STRING_QUOTE: Color = Color::Rgb(0x5f, 0x8a, 0x5c);
const ESCAPE: Color = Color::Rgb(0x6c, 0xc7, 0xd6);
const NUMBER: Color = Color::Rgb(0xf2, 0xa8, 0x69);
const LITERAL: Color = Color::Rgb(0xc5, 0x9a, 0xf0);
pub(crate) const PUNCT: Color = Color::Rgb(0x7c, 0x83, 0x90);
const COMMENT: Color = Color::Rgb(0x5b, 0x61, 0x6d);
const TYPE_NAME: Color = Color::Rgb(0xe8, 0xbd, 0x6a);
const ERROR: Color = Color::Rgb(0xf2, 0x77, 0x7f);

const ORDER: &str = "{\n  \"id\": 10245,\n  \"status\": \"shipped\"\n}\n";

/// An order whose id, status, and coupon a `set` could write, a number, a
/// string, and a literal, each with the rest of its line after it.
const WRITABLE: &str = "{\n  \"id\": 10245,\n  \"status\": \"shipped\",\n  \"coupon\": null\n}\n";

/// An object in an object, whose innermost line stands two levels deep.
const NESTED: &str = "{\n  \"a\": {\n    \"b\": 1\n  }\n}\n";

/// [`ORDER`] with a comment, which JSON does not define, and a trailing comma,
/// which breaks its grammar.
const BROKEN_ORDER: &str = "// shipped\n{\n  \"id\": 10245,\n  \"status\": \"shipped\",\n}\n";

/// [`ORDER`] with no comma after its first entry and one after its last, two
/// breaks of its grammar.
const TWO_ERRORS: &str = "{\n  \"id\": 10245\n  \"status\": \"shipped\",\n}\n";

/// An object whose keys stand out of order, with a comment, which JSON does
/// not define, after its first entry. `:sort keys` writes its first two lines
/// and moves the comment, with its warning, to the second.
const COMMENTED_PAIR: &str = "{\"b\": 1, // b\n \"a\": 2}\n";

/// The response of the StructViewFormat board, minified on one line, which
/// View Format lays out over 13 rows.
const RESPONSE: &str = r#"{"order_id":10245,"status":"pending","total":37.0,"items":[{"sku":"ERM-01","qty":2,"price":18.5},{"sku":"ERM-07","qty":1,"price":15.0}],"links":{"self":"/v1/orders/10245","pay":"/v1/orders/10245/pay"}}"#;

/// An object on one line whose second key holds a list, with a comma after
/// its last entry, which [`lay_out`] breaks over four rows at [`ONE_LINE_ROWS`].
const ONE_LINE: &str = "{\"id\":10245,\"tags\":[1,2],}\n";

/// Where a layout breaks [`ONE_LINE`], each break's offset with the blanks
/// that open its row. The rows read `{`, `  "id":10245,`, `  "tags":[1,2],`
/// and `}`.
const ONE_LINE_ROWS: [(usize, usize); 3] = [(1, 2), (12, 2), (25, 0)];

/// A RON struct named `Theme`, whose shape is its name.
const NAMED_THEME: &str = "Theme(\n    name: \"ermine\",\n    dark: true,\n)\n";

/// A RON struct with a comment, an escape, a literal, a named payload, and a
/// stray byte where an entry should start.
const THEME: &str =
    "(\n    // shades\n    name: \"a\\tb\",\n    dark: true,\n    base: Shade(1),\n    @\n)\n";

/// A query of one filter line, which the data chord hosts over a file's text.
pub(crate) const PAID: &str = "filter status == \"paid\"";

/// A query of three lines, a filter, a sort, and a take.
const THREE_LINES: &str = "filter status == \"paid\"\nsort {-total}\ntake 2";

/// [`PAID`] with each paid order's status set to shipped, which previews the
/// writes in the text.
pub(crate) const SHIPPED: &str = "filter status == \"paid\" | set many:true {status = \"shipped\"}";

/// [`SHIPPED`] without its `many:true`, which a run refuses with `E-multi`,
/// since two orders are paid.
pub(crate) const MULTI: &str = "filter status == \"paid\" | set {status = \"shipped\"}";

/// A query that counts the orders of each tier, and the same with a `set` over
/// the counts, which a run refuses with `E-provenance`.
const GROUPED: &str = "group {customer.tier} (aggregate {orders = count this})";
const GROUPED_SET: &str =
    "group {customer.tier} (aggregate {orders = count this})\nset {orders = 0}";

/// The runs of the box that says why [`GROUPED_SET`] cannot write, in the
/// JsonQueryGroup board's words and its colors under ermine_night.
const GROUPED_NOTE: [(&str, [u8; 3]); 6] = [
    ("\u{25cf} E-provenance ", DIAGNOSTIC_ERROR),
    ("on ", BOX_INK),
    ("set ", STEP_CHIP[1]),
    ("after ", BOX_INK),
    ("group", STEP_CHIP[1]),
    (
        ": groups have no single origin. Drill in first (\u{21b5}), then edit the records.",
        BOX_INK,
    ),
];

/// ermine_night's `ui.data.box` foreground, the JsonQueryGroup board's
/// `#a3a9b5`. The box fills in [`QUERY_SURFACE`].
pub(crate) const BOX_INK: [u8; 3] = [0xa3, 0xa9, 0xb5];

/// The runs of the box that says what [`PAID_OUT`] needs over a target that exists,
/// in the JsonQueryInto board's words and its colors under ermine_night.
const MODE_NOTE: [(&str, [u8; 3]); 9] = [
    ("paid.json exists \u{2192} ", BOX_INK),
    ("needs a mode", DIAGNOSTIC_ERROR),
    (": ", BOX_INK),
    ("into mode", MANY_INKS[0]),
    (":", BOX_INK),
    ("replace ", KIT_KEYWORD),
    ("or ", BOX_INK),
    ("append", KIT_KEYWORD),
    (
        ". Format follows the extension (.json, .ndjson, .csv).",
        BOX_INK,
    ),
];

/// The corner label of a query over a file.
pub(crate) const RAW_CORNER: &str = "query \u{b7} Kit \u{b7} raw";

/// The corner label of an empty query that lists its file's history.
const HISTORY_CORNER: &str = "query history \u{b7} this file";

/// The queries that [`list_history`] keeps of a file, oldest first, each with
/// how many seconds ago it ran.
const RAN: [(&str, i64); 3] = [
    ("take 2", 90_000),
    ("at items\nfilter sku == \"lamp\"", 3_600),
    (PAID, 120),
];

/// The Ghost Lines that list [`RAN`].
const LISTED: [&str; 3] = [
    "\u{2191} filter status == \"paid\"  \u{b7} 2 min ago",
    "\u{2191} at items | filter sku == \"lamp\"  \u{b7} 1 h ago",
    "\u{2191} take 2  \u{b7} yesterday",
];

/// A query that calls a function Kit has none of, which a run refuses with a message
/// that quotes the name.
pub(crate) const UNNAMED: &str = "filter frob x";

/// The words a hosted head reads under [`UNNAMED`].
const REFUSAL: &str = "\u{25cf} E-name \u{b7} `frob` is no function";

/// The chips a cell terminal draws under a hosted query of a filter line and a
/// sort line.
const CELL_CHIPS: &str = " filter  status == \"paid\" \u{d7}  sort  \u{2193} total \u{d7}";

/// The words that end the chip row a cell terminal draws under a hosted query
/// that keeps two of [`ORDERS_JSON`]'s three records.
const CELL_END: &str = "2 of 3 records \u{2502} view only";

/// The words that end the chip row a cell terminal draws under an empty query
/// hosted over [`ORDERS_JSON`].
pub(crate) const WHOLE_END: &str = "3 of 3 records \u{2502} view only";

/// The words that end a hosted chip row over a run that kept records of the
/// file.
const VIEW_ONLY: &str = "view only";

/// ermine_night's `ui.text`, the StructQueryFilter board's `#dfe2e8`, which a
/// hosted chip row's count of kept records draws in.
pub(crate) const COUNT_INK: [u8; 3] = [0xdf, 0xe2, 0xe8];

/// ermine_night's `ui.table.query` background, the StructQueryFilter board's
/// `#141619`, which fills a hosted query's box.
pub(crate) const QUERY_SURFACE: [u8; 3] = [0x14, 0x16, 0x19];

/// ermine_night's `ui.table.chip.close`, the StructQueryFilter board's
/// `#5b616d`, which a query's corner label draws in.
const CORNER_INK: [u8; 3] = [0x5b, 0x61, 0x6d];

/// ermine_night's Filter, Sort, and Set Chip backgrounds then foregrounds,
/// which tint a hosted query's clause lines and mark their left edges.
const FILTER_CHIP: [[u8; 3]; 2] = [[0x29, 0x25, 0x1b], [0xe8, 0xbd, 0x6a]];
const SORT_CHIP: [[u8; 3]; 2] = [[0x1d, 0x24, 0x33], [0x7f, 0xb0, 0xff]];
const SET_CHIP: [[u8; 3]; 2] = [[0x18, 0x24, 0x1b], [0x8f, 0xd1, 0x8a]];

/// ermine_night's Scope Chip background then foreground, the boards' `#1b2a2d`
/// and `#6cc7d6`.
const SCOPE_CHIP: [[u8; 3]; 2] = [[0x1b, 0x2a, 0x2d], [0x6c, 0xc7, 0xd6]];

/// ermine_night's Step Chip background then foreground, the boards' `#22202b`
/// and `#c59af0`.
const STEP_CHIP: [[u8; 3]; 2] = [[0x22, 0x20, 0x2b], [0xc5, 0x9a, 0xf0]];

/// ermine_night's Sink Chip background then foreground, which tint an `into`
/// line.
const SINK_CHIP: [[u8; 3]; 2] = [[0x18, 0x24, 0x1b], [0x8f, 0xd1, 0x8a]];

/// A row's gutter runs, each as the sixteenths it spans at the harness's
/// full-cell type, its text, and its color, then its bars, each as its x,
/// width, and color.
type GutterMarks = (Vec<(Range<i16>, String, [u8; 3])>, Vec<(i16, u16, [u8; 3])>);

/// A bar as [`bars_in`] reads it: its top and its height in px from the
/// focused pane's top at an 18 px row, its x and its width in sixteenths from
/// the pane's left, its color, its corner radius, and the corners it rounds.
pub(crate) type HeadBar = (i32, i32, i16, u16, [u8; 3], u8, u8);

/// Opens `text` as the file `name`, which shows in Data View, and renders a
/// frame with no stoatty scene, so its text lands in cells with its colors.
fn shown(name: &str, text: &str) -> TestHarness {
    shown_in("ermine_night", name, text)
}

/// [`shown`] under the theme `theme`.
fn shown_in(theme: &str, name: &str, text: &str) -> TestHarness {
    let mut h = TestHarness::with_size(80, 12);
    h.stoat.stoatty = false;
    action_handlers::dispatch(&mut h.stoat, &SetTheme { name: theme.into() });
    let path = h.write_file(name, text);
    h.open_file(&path);
    h.settle();
    h.snapshot();
    h
}

/// The cells of `line` where it first shows in `h`'s frame, blanks left out.
fn cells(h: &TestHarness, line: &str) -> Vec<Cell> {
    let buf = h.rendered_buffer();
    let area = buf.area;
    (area.top()..area.bottom())
        .find_map(|y| {
            let row: Vec<_> = (area.left()..area.right()).map(|x| &buf[(x, y)]).collect();
            let start = (0..row.len()).find(|&at| {
                row[at..]
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>()
                    .starts_with(line)
            })?;
            Some(row[start..start + line.chars().count()].to_vec())
        })
        .expect("the frame shows the line")
        .into_iter()
        .filter(|cell| cell.symbol() != " ")
        .cloned()
        .collect()
}

/// Each glyph of `line` where it first shows in `h`'s frame, with its
/// foreground, blanks left out.
pub(crate) fn inks(h: &TestHarness, line: &str) -> Vec<(char, Color)> {
    cells(h, line)
        .iter()
        .map(|cell| (cell.symbol().chars().next().expect("a glyph"), cell.fg))
        .collect()
}

/// The background of each cell of the row that holds the focused editor's
/// cursor in `h`'s frame, across the focused pane.
///
/// A cell reads `d` on the data fill, `f` on the plain fill, `b` on the editor
/// surface, `p` on the picked ground, `c` on the cursor, and `?` on any other
/// color. The lines above the cursor's must take a row each.
fn cursor_row(h: &TestHarness) -> String {
    let focused = focused_editor(h);
    let (line, _) = editor::editor_cursor_position(focused).expect("the editor has a cursor");
    let text = focused.text_rect.expect("the editor painted its text");
    let y = text.y + (line - 1 - focused.scroll_row) as u16;
    let rgb = |[r, g, b]: [u8; 3]| Color::Rgb(r, g, b);
    let cursor = h.stoat.theme.cursor_style().bg;
    let kind = |color: Color| match color {
        color if color == rgb(DATA_CURSOR_FILL) => 'd',
        color if color == rgb(CURSOR_FILL) => 'f',
        color if color == rgb(SURFACE) => 'b',
        color if color == rgb(PICKED_GROUND) => 'p',
        color if Some(color) == cursor => 'c',
        _ => '?',
    };
    let buf = h.rendered_buffer();
    let area = focused_area(h);
    (area.left()..area.right())
        .map(|x| kind(buf[(x, y)].bg))
        .collect()
}

/// The row [`cursor_row`] reads when the fill `fill` covers the row across
/// `h`'s focused pane, all but the cursor's cell.
fn filled(h: &TestHarness, fill: char) -> String {
    let focused = focused_editor(h);
    let (_, col) = editor::editor_cursor_position(focused).expect("the editor has a cursor");
    let text = focused.text_rect.expect("the editor painted its text");
    let area = focused_area(h);
    let cursor = (text.x - area.x) as usize + col as usize - 1;
    let fill = fill.to_string();
    format!(
        "{}c{}",
        fill.repeat(cursor),
        fill.repeat(area.width as usize - cursor - 1)
    )
}

/// The row [`cursor_row`] reads when the data fill covers the row but for the
/// cursor's cell and the `cells` cells behind it, which stand on the picked
/// ground.
fn picked(h: &TestHarness, cells: usize) -> String {
    let row = filled(h, 'd');
    let cursor = row.find('c').expect("the cursor's cell");
    let behind = cursor + 1..=cursor + cells;
    row.chars()
        .enumerate()
        .map(|(at, fill)| if behind.contains(&at) { 'p' } else { fill })
        .collect()
}

/// The background of each cell of row `y` of `h`'s frame from the focused
/// editor's text to its pane's right edge, `g` on the error ground, `t` on the
/// tested ground, `c` on a fix chip's box, `b` on the editor surface, and `?`
/// on any other color.
fn grounds(h: &TestHarness, y: u16) -> String {
    let text = focused_editor(h)
        .text_rect
        .expect("the editor painted its text");
    let rgb = |[r, g, b]: [u8; 3]| Color::Rgb(r, g, b);
    let buf = h.rendered_buffer();
    (text.x..focused_area(h).right())
        .map(|x| match buf[(x, y)].bg {
            bg if bg == rgb(ERROR_GROUND) => 'g',
            bg if bg == rgb(TESTED_GROUND) => 't',
            bg if bg == rgb(FIX_BOX) => 'c',
            bg if bg == rgb(SURFACE) => 'b',
            _ => '?',
        })
        .collect()
}

/// The editor of `h`'s focused pane.
pub(crate) fn focused_editor(h: &TestHarness) -> &EditorState {
    let ws = h.stoat.active_workspace();
    let View::Editor(id) = ws.panes.pane(ws.panes.focus()).view else {
        panic!("the focused pane shows no editor");
    };
    &ws.editors[id]
}

/// `runs` a glyph at a time, each glyph in its run's color, blanks left out.
fn glyphs(runs: &[(&str, Color)]) -> Vec<(char, Color)> {
    runs.iter()
        .flat_map(|&(text, color)| text.chars().map(move |glyph| (glyph, color)))
        .filter(|&(glyph, _)| glyph != ' ')
        .collect()
}

#[test]
fn a_json_line_colors_key_quotes_string_number_and_punctuation() {
    let h = shown("orders.json", ORDER);

    assert_eq!(
        [
            inks(&h, "\"id\": 10245,"),
            inks(&h, "\"status\": \"shipped\"")
        ],
        [
            glyphs(&[
                ("\"", KEY_QUOTE),
                ("id", KEY),
                ("\"", KEY_QUOTE),
                (":", PUNCT),
                ("10245", NUMBER),
                (",", PUNCT),
            ]),
            glyphs(&[
                ("\"", KEY_QUOTE),
                ("status", KEY),
                ("\"", KEY_QUOTE),
                (":", PUNCT),
                ("\"", STRING_QUOTE),
                ("shipped", STRING),
                ("\"", STRING_QUOTE),
            ]),
        ],
    );
}

/// Text draws a string's quotes in the string's color, as tree-sitter colors
/// them, where Data View shades them apart.
#[test]
fn text_presentation_keeps_tree_sitter_colors() {
    let mut h = shown("orders.json", ORDER);
    let data_view = inks(&h, "\"shipped\"")[0];
    h.type_keys("space T t");
    h.settle();
    h.snapshot();

    assert_eq!(
        (data_view, inks(&h, "\"shipped\"")[0]),
        (('"', STRING_QUOTE), ('"', STRING)),
    );
}

/// The StructTextRon board draws a type name in yellow, and the same file's
/// comment, escape, literal, and a stray byte each take their own color.
#[test]
fn a_ron_file_colors_type_names_escapes_literals_comments_and_errors() {
    let h = shown("theme.ron", THEME);
    let italic = cells(&h, "// shades")
        .iter()
        .map(|cell| cell.modifier.contains(Modifier::ITALIC))
        .collect::<Vec<_>>();

    assert_eq!(
        (
            [
                inks(&h, "// shades"),
                inks(&h, "name: \"a\\tb\","),
                inks(&h, "dark: true,"),
                inks(&h, "base: Shade(1),"),
                inks(&h, "@"),
            ],
            italic,
        ),
        (
            [
                glyphs(&[("// shades", COMMENT)]),
                glyphs(&[
                    ("name", KEY),
                    (":", PUNCT),
                    ("\"", STRING_QUOTE),
                    ("a", STRING),
                    ("\\t", ESCAPE),
                    ("b", STRING),
                    ("\"", STRING_QUOTE),
                    (",", PUNCT),
                ]),
                glyphs(&[("dark", KEY), (":", PUNCT), ("true", LITERAL), (",", PUNCT)]),
                glyphs(&[
                    ("base", KEY),
                    (":", PUNCT),
                    ("Shade", TYPE_NAME),
                    ("(", PUNCT),
                    ("1", NUMBER),
                    (")", PUNCT),
                    (",", PUNCT),
                ]),
                glyphs(&[("@", ERROR)]),
            ],
            vec![true; 8],
        ),
    );
}

/// default_dark mutes a data file's quotes and draws a stray byte in its red,
/// and leaves the other kinds to their families' colors.
#[test]
fn default_dark_mutes_quotes_and_reds_stray_bytes() {
    let muted = Color::Rgb(0x63, 0x6d, 0x83);
    let red = Color::Rgb(0xe0, 0x6c, 0x75);
    let json = shown_in("default_dark", "orders.json", ORDER);
    let ron = shown_in("default_dark", "theme.ron", THEME);

    assert_eq!(
        [
            inks(&json, "\"id\"")[0],
            inks(&json, "\"shipped\"")[0],
            inks(&ron, "@")[0],
        ],
        [('"', muted), ('"', muted), ('@', red)],
    );
}

/// A json file fills its cursor line in the boards' blue-black, across the
/// gutter and the text, in Data View and in Text alike.
#[test]
fn the_cursor_line_of_a_json_file_fills_in_the_data_color() {
    let mut h = shown("orders.json", ORDER);
    assert_eq!(cursor_row(&h), filled(&h, 'd'), "Data View");
    h.type_keys("space T t");
    h.settle();
    h.snapshot();

    assert_eq!(cursor_row(&h), filled(&h, 'd'), "Text");
}

/// The CSV text that a query's `into` would write fills its cursor line in the
/// data color, as the pane of the file it stands in does.
#[test]
fn the_cursor_line_of_a_csv_preview_fills_in_the_data_color() {
    let h = hosted_in_cells(80, "select {order_id}\ninto \"ids.csv\"");

    assert_eq!(cursor_row(&h), filled(&h, 'd'));
}

/// A file that is not data fills its cursor line in the plain fill.
#[test]
fn a_rust_file_keeps_the_plain_cursor_line() {
    let h = shown("main.rs", "fn main() {}\n");

    assert_eq!(cursor_row(&h), filled(&h, 'f'));
}

/// Under pixel rows a json file's Structured strip boxes its lit word 3 px down
/// and 16 px tall, after the format word and `view`, and draws its rule 22 px
/// down, each on the cell row that holds its top. The text keeps the 27 px of
/// the Text strip's head and starts on the pane's third row.
///
/// The harness draws type at a full cell, so each word advances a cell a char.
/// The box starts 10 px, `json`, 8 px, `view`, and 8 px in, 18, 64, 14, 64, and
/// 14 sixteenths of a 9 px cell, and it holds `text` inside two 6 px pads, 86
/// sixteenths in all. Only its left corners round, since it opens the switch.
#[test]
fn the_structured_strip_places_its_box_and_rule_in_px() {
    let h = structured_in_pixels();
    let ws = h.stoat.active_workspace();
    let pane = ws.panes.pane(ws.panes.focus());
    let View::Editor(id) = pane.view else {
        panic!("the focused pane shows {:?}", pane.view);
    };
    let editor = &ws.editors[id];
    let area = pane.area;
    let (left, top) = (area.x as i16 * 16, area.y as i16 * 16);
    let bar = |nudge, x, y, width, height, color, radius, corners| {
        (
            nudge,
            BarCommand {
                x,
                y,
                width,
                height,
                color,
                occludes: false,
                hatch: None,
                radius,
                corners,
            },
        )
    };

    assert_eq!(
        (
            strip_bars(&h, area),
            (editor.head_px, editor.head_rows),
            editor.text_rect.map(|text| text.y),
        ),
        (
            vec![
                bar(
                    [0, 3],
                    left + 174,
                    top,
                    86,
                    14,
                    LIT_BOX,
                    4,
                    CORNER_TOP_LEFT | CORNER_BOTTOM_LEFT,
                ),
                bar([0, 4], left, top + 16, area.width * 16, 1, STRIP_RULE, 0, 0),
            ],
            (27, 2),
            Some(area.y + 2),
        ),
    );
}

/// Under pixel rows a json file's Structured strip sets its words on its first
/// row. The bold format word starts 10 px in, and `view` and the switch each
/// stand 8 px past the part before, with the switch's words 6 px inside their
/// boxes. The tail ends 10 px inside the pane's right end with its status,
/// shape, and hints 8 px from the rules between them, and its chords in the
/// key color.
///
/// The harness draws type at a full cell, 16 sixteenths a char, and 10, 8, and
/// 6 px of a 9 px cell are 18, 14, and 11 sixteenths. The tail's 1112
/// sixteenths hold 41 chars of hints, 17 of status, 6 of shape, two rules, and
/// four gaps.
#[test]
fn the_structured_strip_sets_its_words_at_the_board_gaps() {
    let h = structured_in_pixels();
    let area = focused_area(&h);
    let tail = area.width as i16 * 16 - 18 - 1112;

    assert_eq!(
        strip_runs(&h, area),
        [
            left_runs(),
            plain_runs(&[
                (tail, "parsed \u{b7} 0 errors", MUTED),
                (tail + 286, "\u{2502}", GAP_RULE),
                (tail + 316, "2 keys", MUTED),
                (tail + 426, "\u{2502}", GAP_RULE),
                (tail + 456, "z a", CHORD),
                (tail + 504, " fold \u{b7} ", MUTED),
                (tail + 632, "]d", CHORD),
                (tail + 664, " next error \u{b7} ", MUTED),
                (tail + 888, "Space T c", CHORD),
                (tail + 1032, " view", MUTED),
            ]),
        ]
        .concat(),
    );
}

/// Under pixel rows a parse with problems sets the count of its errors and of
/// its warnings in their colors 8 px apart, then a rule, what the parse
/// recovered, another rule, and the hints that walk and fix the problems.
///
/// The tail's 1606 sixteenths hold 7 chars of errors, 9 of warnings, 25 of
/// recovered words, 53 of hints, two rules, and five gaps.
#[test]
fn a_problem_strip_sets_its_counts_in_their_colors() {
    let h = in_pixels(140, "order.json", BROKEN_ORDER.as_bytes());
    let area = focused_area(&h);
    let tail = area.width as i16 * 16 - 18 - 1606;

    assert_eq!(
        strip_runs(&h, area),
        [
            left_runs(),
            plain_runs(&[
                (tail, "1 error", ERROR_COUNT),
                (tail + 126, "1 warning", WARNING_COUNT),
                (tail + 284, "\u{2502}", GAP_RULE),
                (tail + 314, "recovered \u{b7} 2 keys parsed", MUTED),
                (tail + 728, "\u{2502}", GAP_RULE),
                (tail + 758, "]d [d", CHORD),
                (tail + 838, " next / prev \u{b7} ", MUTED),
                (tail + 1078, "Space T a", CHORD),
                (tail + 1222, " fix \u{b7} ", MUTED),
                (tail + 1334, "Space T A", CHORD),
                (tail + 1478, " fix all", MUTED),
            ]),
        ]
        .concat(),
    );
}

/// Under pixel rows a gzip file's strip sets `read only` 8 px past the
/// switch's box, and the hints of the views that leave its text alone.
///
/// The switch ends at 448 sixteenths, and the tail's 1032 sixteenths hold 17
/// chars of status, 6 of shape, 36 of hints, two rules, and four gaps.
#[test]
fn a_read_only_strip_sets_read_only_past_the_switch() {
    let h = in_pixels(120, "order.json.gz", &test_harness::gzip(ORDER.as_bytes()));
    let area = focused_area(&h);
    let tail = area.width as i16 * 16 - 18 - 1032;

    assert_eq!(
        strip_runs(&h, area),
        [
            left_runs(),
            plain_runs(&[
                (462, "read only", MUTED),
                (tail, "parsed \u{b7} 0 errors", MUTED),
                (tail + 286, "\u{2502}", GAP_RULE),
                (tail + 316, "2 keys", MUTED),
                (tail + 426, "\u{2502}", GAP_RULE),
                (tail + 456, "Space T c", CHORD),
                (tail + 600, " tree \u{b7} ", MUTED),
                (tail + 728, "Space T y", CHORD),
                (tail + 872, " copy path", MUTED),
            ]),
        ]
        .concat(),
    );
}

/// An unfocused pane's Structured strip fades its words, its counts, its box,
/// and its rule toward the surface as the pane's colors do.
#[test]
fn an_unfocused_structured_strip_fades_with_its_pane() {
    let mut h = in_pixels(140, "order.json", BROKEN_ORDER.as_bytes());
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    let area = focused_area(&h);
    h.type_action("SplitDown()");
    h.snapshot();
    let faded = |colors: &[[u8; 3]]| -> Vec<[u8; 3]> {
        colors
            .iter()
            .map(|&rgb| dim_rgb(rgb, SURFACE, 0.5))
            .collect()
    };
    let words = [
        FORMAT_WORD,
        MUTED,
        LIT_WORD,
        MUTED,
        MUTED,
        ERROR_COUNT,
        WARNING_COUNT,
        GAP_RULE,
        MUTED,
        GAP_RULE,
        CHORD,
        MUTED,
        CHORD,
        MUTED,
        CHORD,
        MUTED,
    ];

    assert_eq!(
        (
            strip_runs(&h, area)
                .into_iter()
                .map(|(.., color, _)| color)
                .collect::<Vec<_>>(),
            strip_bars(&h, area)
                .into_iter()
                .map(|(_, bar)| bar.color)
                .collect::<Vec<_>>(),
        ),
        (faded(&words), faded(&[LIT_BOX, STRIP_RULE])),
    );
}

/// Under pixel rows a pane too narrow for the whole tail drops the status with
/// its rule, and one too narrow for the switch and its pads sets no word.
///
/// The words left of the tail take 466 sixteenths with their pads, and the
/// whole tail and its gap take 1126 more. So a pane 100 cells wide keeps every
/// word, one 99 wide drops the status, one 30 wide keeps only the words left
/// of the tail, and one 29 wide keeps none. Each island keeps a cell of the
/// window at either side of its pane.
#[test]
fn a_narrowing_pixel_strip_drops_its_status_then_every_word() {
    let texts = |pane_width: u16| pane_texts(&structured_in_pixels_at(pane_width + 2));
    let left = ["json", "view", "text", "tree", "table"];
    let shape = [
        "2 keys",
        "\u{2502}",
        "z a",
        " fold \u{b7} ",
        "]d",
        " next error \u{b7} ",
        "Space T c",
        " view",
    ];

    assert_eq!(
        [100, 99, 30, 29].map(texts),
        [
            (
                100,
                owned(&[&left, &["parsed \u{b7} 0 errors", "\u{2502}"], &shape]),
            ),
            (99, owned(&[&left, &shape])),
            (30, owned(&[&left])),
            (29, vec![]),
        ],
    );
}

/// Under pixel rows a read-only buffer's strip keeps `read only` with the
/// words left of its tail, so the tail's room starts past it and a pane too
/// narrow for it sets no word.
///
/// The words left of the tail take 624 sixteenths with their pads, and the
/// whole tail and its gap take 1046 more. So a pane 105 cells wide keeps every
/// word, one 104 wide drops the status, one 39 wide keeps only the words left
/// of the tail, and one 38 wide keeps none.
#[test]
fn a_narrowing_read_only_strip_keeps_read_only_with_its_left_words() {
    let gzip = test_harness::gzip(ORDER.as_bytes());
    let texts = |pane_width: u16| pane_texts(&in_pixels(pane_width + 2, "order.json.gz", &gzip));
    let left = ["json", "view", "text", "tree", "table", "read only"];
    let shape = [
        "2 keys",
        "\u{2502}",
        "Space T c",
        " tree \u{b7} ",
        "Space T y",
        " copy path",
    ];

    assert_eq!(
        [105, 104, 39, 38].map(texts),
        [
            (
                105,
                owned(&[&left, &["parsed \u{b7} 0 errors", "\u{2502}"], &shape]),
            ),
            (104, owned(&[&left, &shape])),
            (39, owned(&[&left])),
            (38, vec![]),
        ],
    );
}

/// A landed parse repaints the strip with its document's facts, though the
/// landing moves no buffer version. A comma that breaks the text turns the
/// status into the count of its error and the shape into what the parse
/// recovered.
///
/// The minimap stays off, so the strip spans the window's first row.
#[test]
fn a_landed_parse_repaints_the_strip_with_its_facts() {
    let mut h = TestHarness::with_size(130, 12);
    h.stoat.minimap_override = Some(false);
    h.stoat.stoatty = false;
    let path = h.write_file("order.json", ORDER);
    h.open_file(&path);
    h.settle();
    h.type_keys("j j A ,");
    h.snapshot();
    let waiting = first_row(&h);
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.snapshot();
    let strip = |tail: &str| {
        let left = " json view  text  tree table";
        let room = 130 - left.chars().count() - tail.chars().count() - 1;
        format!("{left}{}{tail} ", " ".repeat(room))
    };

    assert_eq!(
        (waiting, first_row(&h)),
        (
            strip(
                "parsed \u{b7} 0 errors \u{2502} 2 keys \u{2502} z a fold \u{b7} ]d next error \u{b7} Space T c view"
            ),
            strip(
                "1 error \u{2502} recovered \u{b7} 2 keys parsed \u{2502} ]d [d next / prev \u{b7} Space T a fix \u{b7} Space T A fix all"
            ),
        ),
    );
}

/// A View Format strip's chip is a box 3 px down and 16 px tall with every
/// corner round, as the StructViewFormat board draws it, where the group
/// against the pane's right end starts.
///
/// The harness draws type at a full cell, so the chip's 14 chars and two 6 px
/// pads take 246 sixteenths of a 9 px cell. The group ends 10 px, 18
/// sixteenths, inside the pane, and its 1584 sixteenths hold the chip, 31
/// chars of size words, a rule, 49 chars of hints, and three 8 px gaps.
#[test]
fn the_view_format_chip_is_a_16_px_bar_3_px_under_the_strip_top() {
    let h = in_pixels(160, "response.json", RESPONSE.as_bytes());
    let area = focused_area(&h);
    let chip = |(_, bar): &([i16; 2], BarCommand)| bar.color == STATE_BOX;

    assert_eq!(
        strip_bars(&h, area)
            .into_iter()
            .filter(chip)
            .collect::<Vec<_>>(),
        [(
            [0, 3],
            BarCommand {
                x: area.right() as i16 * 16 - 18 - 1584,
                y: area.y as i16 * 16,
                width: 246,
                height: 14,
                color: STATE_BOX,
                occludes: false,
                hatch: None,
                radius: 4,
                corners: 0,
            },
        )],
    );
}

/// A View Format strip sets, in place of the parse's facts, its chip's words
/// 6 px inside the chip, the lines and bytes of its buffer, a rule, and the
/// chords that show the text as written and format the file, 8 px apart. The
/// board's file is 201 bytes on one line.
///
/// Every run draws under the nudge of the strip's words, though the chip's box
/// before them draws under its own.
#[test]
fn a_view_format_strip_sets_its_counts_and_chords_at_the_board_gaps() {
    let h = in_pixels(160, "response.json", RESPONSE.as_bytes());
    let area = focused_area(&h);
    let chip = area.width as i16 * 16 - 18 - 1584;

    assert_eq!(
        (strip_runs(&h, area), strip_run_nudges(&h, area)),
        (
            [
                left_runs(),
                plain_runs(&[
                    (chip + 11, "view formatted", STATE),
                    (
                        chip + 260,
                        "file unchanged \u{b7} 1 line \u{b7} 201 B",
                        MUTED,
                    ),
                    (chip + 770, "\u{2502}", GAP_RULE),
                    (chip + 800, "Space T v", CHORD),
                    (chip + 944, " view as written \u{b7} ", MUTED),
                    (chip + 1248, "Space T f", CHORD),
                    (chip + 1392, " format file", MUTED),
                ]),
            ]
            .concat(),
            vec![[0, 2]; 12],
        ),
    );
}

/// Under pixel rows a fold's placeholder draws as the StructText board's chip,
/// a bar 14 px tall of radius 4 under the label's Small run. Both rise with the
/// text under the strip. The cells under the chip stay blank on the background
/// of the brace after them.
///
/// The fold of the order's object reads ` object · 2 keys ` after its brace,
/// so its chip stands a cell into the text. The harness draws type at a full
/// cell, so the 15 chars of the label advance 240 sixteenths. Of a 9 by 18 px
/// cell, the 4 px into the cell are 7 sixteenths, the 10 px of pads 18, the
/// label's 9 px in 16, and the 2 px down and 14 px tall 2 and 12.
///
/// The object's line also notes its size after the folded line's 19 cells.
#[test]
fn a_fold_chip_is_a_14_px_bar_with_a_small_run_in_px() {
    let mut h = structured_in_pixels();
    h.type_keys("z a");
    h.snapshot();
    let text = text_origin(&h);
    // The grid before the harness composites the scene into it, which would
    // set the chip's run in the cells under it.
    let under = {
        let [x, y] = text.map(|at| (at / 16) as u16);
        let grid = h.stoat.render();
        (x + 1..x + 19)
            .map(|x| (grid[(x, y)].symbol().to_string(), grid[(x, y)].bg))
            .collect::<Vec<_>>()
    };
    let brace = under[17].1;

    assert_eq!(
        (
            marks_at(decode_stream(&h.stoat.surface.apc_scene.all_bytes()), text),
            under,
        ),
        (
            folded_order()
                .into_iter()
                .map(|command| ([0, -9], command))
                .collect::<Vec<_>>(),
            [
                vec![(" ".to_string(), brace); 17],
                vec![("}".to_string(), brace)]
            ]
            .concat(),
        ),
    );
}

/// Without pixel rows a fold's placeholder takes the chip's colors in the
/// cells of its label, up to the object's closing brace.
///
/// The cursor stands on the opening brace, so the label starts the cells read.
#[test]
fn a_fold_placeholder_takes_the_chip_colors_in_cells() {
    let mut h = shown("orders.json", ORDER);
    h.type_keys("z a");
    h.snapshot();
    let folded = "object \u{b7} 2 keys }";
    let [label, chip] = [CHIP_LABEL, CHIP_BOX].map(|[r, g, b]| Color::Rgb(r, g, b));

    assert_eq!(
        (
            inks(&h, folded),
            cells(&h, folded)[..12]
                .iter()
                .map(|cell| cell.bg)
                .collect::<Vec<_>>(),
        ),
        (
            glyphs(&[("object \u{b7} 2 keys ", label), ("}", PUNCT)]),
            vec![chip; 12],
        ),
    );
}

/// A pooled page draws a fold's chip and the line's note as the live grid
/// draws them, at the same place past the page's gutter. The page stands where
/// the text rises to, so it draws both under no nudge.
#[test]
fn a_pooled_page_draws_the_same_chip() {
    let mut h = structured_in_pixels();
    let (tx, mut rx) = mpsc::unbounded_channel();
    h.stoat.set_apc_tx(tx);
    h.type_keys("z a");
    h.snapshot();
    let area = focused_area(&h);
    let gutter = text_origin(&h)[0] - area.x as i16 * 16;

    apc_emit::emit_smooth_scroll(&mut h.stoat);
    h.settle();
    let page = first_page(drain_apc(&mut rx), focused_pool(&h));

    assert_eq!(
        marks_at(page, [gutter, 0]),
        folded_order()
            .into_iter()
            .map(|command| ([0, 0], command))
            .collect::<Vec<_>>(),
    );
}

/// The root array's opening line notes the array's size as the StructText
/// board draws it. The note is one italic caption run in `#5b616d`, 24 px past
/// the line's one cell, and it rises with the text under the strip. The cells
/// under it stay blank.
#[test]
fn the_root_array_line_notes_its_size_in_px() {
    let mut h = in_pixels(120, "orders.json", objects(60).as_bytes());
    h.snapshot();
    let text = text_origin(&h);
    let row = {
        let [x, y] = text.map(|at| (at / 16) as u16);
        let grid = h.stoat.render();
        (x..x + 40)
            .map(|x| grid[(x, y)].symbol())
            .collect::<String>()
    };

    assert_eq!(
        (
            marks_at(decode_stream(&h.stoat.surface.apc_scene.all_bytes()), text),
            row
        ),
        (
            vec![(
                [0, -9],
                note_run(16 + NOTE_GAP, "array \u{b7} 60 objects", NOTE)
            )],
            format!("[{}", " ".repeat(39)),
        ),
    );
}

/// A pooled page draws the root array's note as the live grid draws it, at
/// the same place past the page's gutter and under no nudge.
#[test]
fn a_pooled_page_draws_the_same_notes() {
    let mut h = in_pixels(120, "orders.json", objects(60).as_bytes());
    let (tx, mut rx) = mpsc::unbounded_channel();
    h.stoat.set_apc_tx(tx);
    h.snapshot();
    let area = focused_area(&h);
    let gutter = text_origin(&h)[0] - area.x as i16 * 16;

    apc_emit::emit_smooth_scroll(&mut h.stoat);
    h.settle();
    let page = first_page(drain_apc(&mut rx), focused_pool(&h));

    assert_eq!(
        marks_at(page, [gutter, 0]),
        [(
            [0, 0],
            note_run(16 + NOTE_GAP, "array \u{b7} 60 objects", NOTE)
        )],
    );
}

/// A pooled page draws the counts of a folded tail as the live grid draws
/// them, on the list's opening line and on its closing line.
#[test]
fn a_pooled_page_draws_the_tail_counts() {
    let items: Vec<String> = (1..=500).map(|n| format!("  {n}")).collect();
    let text = format!("[\n{}\n]\n", items.join(",\n"));
    let mut h = in_pixels(120, "records.json", text.as_bytes());
    let (tx, mut rx) = mpsc::unbounded_channel();
    h.stoat.set_apc_tx(tx);
    h.snapshot();
    let area = focused_area(&h);
    let gutter = text_origin(&h)[0] - area.x as i16 * 16;

    apc_emit::emit_smooth_scroll(&mut h.stoat);
    h.settle();
    let page = first_page(drain_apc(&mut rx), focused_pool(&h));
    let counts = [
        "500 items \u{b7} showing 3",
        "\u{2026} 497 folded \u{b7} z a opens \u{b7} a page at a time",
    ];

    assert_eq!(
        [0, 4].map(|row| marks_at(page.clone(), [gutter, row * 16])),
        counts.map(|text| vec![([0, 0], note_run(16 + NOTE_GAP, text, NOTE))]),
    );
}

/// A line of Structured Text draws a guide at each two-cell step of its
/// indent, as deep as the document nests there, each a bar 1 px wide and a
/// row tall in ermine_night's guide color.
#[test]
fn guides_are_one_px_bars_at_each_two_cell_step() {
    let h = in_pixels(120, "nested.json", NESTED.as_bytes());
    let [x, y] = text_origin(&h);
    let drawn = unbatched(decode_stream(&h.stoat.surface.apc_scene.all_bytes()));

    assert_eq!(
        [1, 2, 3, 4].map(|row| bars_at(drawn.clone(), [x, y + row * 16])),
        [&[0][..], &[0, 32], &[0], &[]].map(|cols| guides([0, -9], cols)),
    );
}

/// A pooled page draws the guides as the live grid draws them, at the same
/// places past the page's gutter and under no nudge.
#[test]
fn a_pooled_page_draws_the_same_guides() {
    let mut h = in_pixels(120, "nested.json", NESTED.as_bytes());
    let (tx, mut rx) = mpsc::unbounded_channel();
    h.stoat.set_apc_tx(tx);
    h.snapshot();
    let area = focused_area(&h);
    let gutter = text_origin(&h)[0] - area.x as i16 * 16;

    apc_emit::emit_smooth_scroll(&mut h.stoat);
    h.settle();
    let page = unbatched(first_page(drain_apc(&mut rx), focused_pool(&h)));

    assert_eq!(
        [1, 2, 3, 4].map(|row| bars_at(page.clone(), [gutter, row * 16])),
        [&[0][..], &[0, 32], &[0], &[]].map(|cols| guides([0, 0], cols)),
    );
}

/// A key that one record of three holds notes that record's line as the
/// StructText board draws a schema note, one italic caption run in the
/// warning color behind the tree view's up triangle, 24 px past the line.
#[test]
fn a_schema_note_draws_in_the_warning_color() {
    let line = "  {\"id\": 2, \"coupon\": \"x\"},";
    let text = format!("[\n  {{\"id\": 1}},\n{line}\n  {{\"id\": 3}}\n]\n");
    let mut h = in_pixels(120, "orders.json", text.as_bytes());
    h.snapshot();
    let [x, y] = text_origin(&h);
    let col = line.len() as i16 * 16 + NOTE_GAP;

    assert_eq!(
        marks_at(
            decode_stream(&h.stoat.surface.apc_scene.all_bytes()),
            [x, y + 2 * 16]
        ),
        [([0, -9], note_run(col, "\u{25b2} only in 1 of 3", WARNING))],
    );
}

/// The open data menu notes the object its `s` would sort as the
/// StructStyleEdits board's before frame draws it, one italic caption run in
/// the chord color where the object's size note stood.
#[test]
fn the_open_data_menu_notes_its_target_in_the_chord_color() {
    let line = "{\"b\": 1,";
    let mut h = in_pixels(
        120,
        "pair.json",
        format!("{line}\n \"a\": 2}}\n").as_bytes(),
    );
    h.type_keys("j space T");
    h.snapshot();
    let [x, y] = text_origin(&h);
    let col = line.len() as i16 * 16 + NOTE_GAP;

    assert_eq!(
        marks_at(
            decode_stream(&h.stoat.surface.apc_scene.all_bytes()),
            [x, y]
        ),
        [([0, -9], note_run(col, "sort keys \u{2193}", CHORD))],
    );
}

/// A format notes the file's line counts before and after as the
/// StructStyleEdits board draws it, one italic caption run in the warning
/// color after the brace on the file's first line.
#[test]
fn a_format_notes_its_line_counts_in_the_warning_color() {
    let mut h = in_pixels(120, "pair.json", b"{\"b\":1}");
    h.type_keys("space T f");
    h.snapshot();
    let [x, y] = text_origin(&h);
    let col = "{".len() as i16 * 16 + NOTE_GAP;
    let note = "1 \u{2192} 3 lines \u{b7} whole file rewritten";

    assert_eq!(
        marks_at(
            decode_stream(&h.stoat.surface.apc_scene.all_bytes()),
            [x, y]
        ),
        [([0, -9], note_run(col, note, WARNING))],
    );
}

/// A trailing comma's note ends in a fix chip as the StructTextErrors board
/// draws one, a box 14 px tall with a 4 px radius in `#1b2a2d` 10 px after the
/// note, and the fix's chord and label in `#6cc7d6` 5 px inside it.
///
/// The harness draws type at a full cell, so the note's 14 chars advance 224
/// sixteenths and the label's 16 chars 256. Of a 9 by 18 px cell, the 10 px
/// gap and the box's two 5 px pads are 18 sixteenths each, one pad 9, and the
/// 2 px down and 14 px tall 2 and 12.
#[test]
fn the_fix_chip_is_a_14_px_bar_10_px_after_the_note() {
    let line = "  \"id\": 10245,";
    let mut h = in_pixels(120, "order.json", format!("{{\n{line}\n}}\n").as_bytes());
    h.snapshot();
    let [x, y] = text_origin(&h);

    assert_eq!(
        marks_at(
            decode_stream(&h.stoat.surface.apc_scene.all_bytes()),
            [x, y + 16]
        ),
        trailing_comma_note(line.len() as i16 * 16).map(|command| ([0, -9], command)),
    );
}

/// A data file's gutter sets the StructText board's number box and arrow lane
/// before its rule. Of a 9 px cell, the number ends at 38 px (68 sixteenths
/// from the pane's left), the arrow centres on 48 px (85), the rule stands at
/// 54 px (96), and the text starts at 63 px, the seventh cell. The harness
/// draws type at a full cell, so the digit and the arrow each advance 16.
///
/// The object opens on the cursor's line, so the line's number draws in the
/// cursor line's color and its arrow points down.
#[test]
fn the_structured_gutter_places_number_arrow_and_rule_in_px() {
    let h = structured_in_pixels();
    let left = focused_area(&h).x as i16 * 16;
    let [text_x, text_y] = text_origin(&h);
    let commands = unbatched(decode_stream(&h.stoat.surface.apc_scene.all_bytes()));

    assert_eq!(
        (gutter_marks(commands, [left, text_y]), text_x - left),
        (order_gutter(), LANE_TEXT),
    );
}

/// Folding the object turns its arrow right, and its line's number keeps the
/// cursor line's color.
#[test]
fn a_folded_object_turns_its_arrow_right() {
    let mut h = structured_in_pixels();
    h.type_keys("z a");
    h.snapshot();
    let left = focused_area(&h).x as i16 * 16;
    let [_, text_y] = text_origin(&h);
    let commands = unbatched(decode_stream(&h.stoat.surface.apc_scene.all_bytes()));
    let (mut runs, rule) = order_gutter();
    runs[1].1 = "\u{25b8}".to_string();

    assert_eq!(gutter_marks(commands, [left, text_y]), (runs, rule));
}

/// Without pixel rows a data file's gutter writes the object's arrow in a
/// cell of its own after the number, in the arrow's color, and reserves that
/// cell before the text.
#[test]
fn a_cell_gutter_writes_the_arrow_after_the_number() {
    let h = shown("orders.json", ORDER);
    let buf = h.rendered_buffer();
    let [r, g, b] = ARROW;

    assert_eq!(
        (
            (0..7u16).map(|x| buf[(x, 1)].symbol()).collect::<String>(),
            buf[(3, 1)].fg,
        ),
        ("  1\u{25be}  {".to_string(), Color::Rgb(r, g, b)),
    );
}

/// A data file's gutter sets a warning's line an up triangle and an error's
/// line a dot in its mark lane, each a run at the numbers' scale in its
/// diagnostic's color, where the StructTextErrors board centres it in an 8 px
/// lane 4 px in. The harness draws type at a full cell, wider than the lane,
/// so each run starts at the gutter's left edge.
///
/// The comment, which JSON does not define, warns on the first line, and the
/// trailing comma breaks the fourth. The cursor stands on the first line, so
/// the fourth numbers 3 from it, and the rule is one bar down from the first
/// line.
#[test]
fn the_mark_lane_sets_a_triangle_on_a_warning_line_and_a_dot_on_an_error_line() {
    let h = in_pixels(120, "order.json", BROKEN_ORDER.as_bytes());
    let left = focused_area(&h).x as i16 * 16;
    let [_, text_y] = text_origin(&h);
    let row = |line: i16| {
        let commands = unbatched(decode_stream(&h.stoat.surface.apc_scene.all_bytes()));
        gutter_marks(commands, [left, text_y + line * 16])
    };

    assert_eq!(
        [row(0), row(3)],
        [
            (
                vec![
                    (52..68, "1".to_string(), CURSOR_NUMBER),
                    (0..16, "\u{25b2}".to_string(), WARNING),
                ],
                vec![(96, 1, GUTTER_RULE)],
            ),
            (
                vec![
                    (52..68, "3".to_string(), MUTED),
                    (0..16, "\u{25cf}".to_string(), DIAGNOSTIC_ERROR),
                ],
                Vec::new(),
            ),
        ],
    );
}

/// Without pixel rows a data file's gutter writes a warning's line an up
/// triangle and an error's line a dot in its mark cell, each in its
/// diagnostic's color. The cursor stands on the first line, so the fourth
/// numbers 3 from it.
#[test]
fn a_cell_gutter_writes_the_lane_marks_in_its_mark_cell() {
    let h = shown("orders.json", BROKEN_ORDER);
    let buf = h.rendered_buffer();
    let mark = |y: u16| {
        let cells: String = (0..4u16).map(|x| buf[(x, y)].symbol()).collect();
        (cells, buf[(0, y)].fg)
    };
    let rgb = |[r, g, b]: [u8; 3]| Color::Rgb(r, g, b);

    assert_eq!(
        [mark(1), mark(4)],
        [
            ("\u{25b2} 1 ".to_string(), rgb(WARNING)),
            ("\u{25cf} 3 ".to_string(), rgb(DIAGNOSTIC_ERROR)),
        ],
    );
}

/// Without pixel rows, under `line:column` numbering, a line that layout
/// breaks over rows writes the trailing comma's mark in the mark cell of the
/// row that shows the comma, and in no other row's.
#[test]
fn a_cell_gutter_marks_the_laid_out_row_that_shows_a_diagnostic() {
    let mut h = shown("order.json", ONE_LINE);
    lay_out(&mut h, &ONE_LINE_ROWS);
    let buf = h.rendered_buffer();

    assert_eq!(
        (1..5).map(|y| buf[(0, y)].symbol()).collect::<String>(),
        "  E ",
    );
}

/// A line that a sort wrote sets U+2195 in its mark lane, a run at the
/// numbers' scale in the key blue, where the StructStyleEdits board centres
/// it in the 8 px lane 4 px in. The harness draws type at a full cell, wider
/// than the lane, so the run starts at the gutter's left edge.
///
/// The comment's warning keeps the lane of the second line, which the sort
/// also wrote, and the closing brace's line carries no mark.
#[test]
fn a_moved_line_sets_its_mark_in_the_lane_in_the_key_blue() {
    let h = sorted_pair();
    let left = focused_area(&h).x as i16 * 16;
    let [_, text_y] = text_origin(&h);
    let row = |line: i16| {
        let commands = unbatched(decode_stream(&h.stoat.surface.apc_scene.all_bytes()));
        gutter_marks(commands, [left, text_y + line * 16])
    };

    assert_eq!([row(0), row(1), row(2)], sorted_pair_marks());
}

/// A line that a `set` would write sets `+` in its mark lane, a run at the
/// numbers' scale in the set chip's green, where the StructQueryMutate board
/// centres it in the 8 px lane 4 px in. The lines between the writes carry no
/// mark.
#[test]
fn a_written_line_marks_plus_in_the_mark_lane() {
    let h = hosted_in_pixels(SHIPPED);
    let plus = vec![(0..16, "+".to_string(), SET_CHIP[1])];

    assert_eq!(
        (0..9).map(|row| mark_lane(&h, row)).collect::<Vec<_>>(),
        [
            vec![],
            plus.clone(),
            vec![],
            vec![],
            vec![],
            plus,
            vec![],
            vec![],
            vec![],
        ],
    );
}

/// The ids and the statuses of the paid orders, written into a file.
const PAID_OUT: &str = "filter status == \"paid\"\nselect {order_id, status}\ninto \"paid.json\"";

/// Every line of the text that an `into` would write sets the `+` of a line that a
/// `set` would write, as the JsonQueryInto board draws it, since none of them
/// stands in a file yet. The blank rows after the text carry no mark.
#[test]
fn every_line_of_an_into_preview_marks_plus() {
    let h = hosted_in_pixels(PAID_OUT);
    let plus = vec![(0..16, "+".to_string(), SET_CHIP[1])];

    assert_eq!(
        [0, 1, 2, 3, 4].map(|row| mark_lane(&h, row)),
        [plus.clone(), plus.clone(), plus.clone(), plus, vec![]],
    );
}

/// The marks of a preview stand on each line of the text of the next run, and on
/// each line of a text that an edit was taken back from.
#[test]
fn the_marks_of_a_preview_follow_its_text() {
    let mut h = hosted_in_pixels(PAID_OUT);
    let marked = |h: &TestHarness| -> Vec<bool> {
        (0..5).map(|row| !mark_lane(h, row).is_empty()).collect()
    };
    h.type_keys("% d");
    h.settle();
    h.snapshot();
    let edited = marked(&h);
    host_query(&mut h, &PAID_OUT.replace("into", "take 1\ninto"));

    assert_eq!(
        [edited, marked(&h)],
        [
            [true, true, true, true, false],
            [true, true, true, false, false]
        ],
    );
}

/// A line that a sort wrote and that a `set` would write sets the `+` of the
/// write, since the query's marks join its row after the sort's. The sort's
/// other line keeps its arrow.
///
/// The sort of the first order's keys writes both its lines, and its status
/// lands on the second.
#[test]
fn a_moved_line_inside_a_preview_keeps_the_plus() {
    let mut h = in_pixels(160, "orders.json", ORDERS_JSON.as_bytes());
    h.type_keys("j l l l : s o r t space k e y s enter");
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    host_query(&mut h, SHIPPED);
    h.type_keys("Tab");
    h.snapshot();
    let lane = |glyph: &str, color| vec![(0..16, glyph.to_string(), color)];

    assert_eq!(
        [1, 2, 5].map(|row| mark_lane(&h, row)),
        [
            lane("\u{2195}", MOVED),
            lane("+", SET_CHIP[1]),
            lane("+", SET_CHIP[1])
        ],
    );
}

/// A pooled page sets the marks of a sort as the live grid sets them. The
/// page boxes its cursor line with a bar of its own, so only the runs
/// compare.
#[test]
fn a_pooled_page_sets_the_marks_of_a_sort() {
    let mut h = sorted_pair();
    let (tx, mut rx) = mpsc::unbounded_channel();
    h.stoat.set_apc_tx(tx);
    h.snapshot();

    apc_emit::emit_smooth_scroll(&mut h.stoat);
    h.settle();
    let page = unbatched(first_page(drain_apc(&mut rx), focused_pool(&h)));

    assert_eq!(
        [0, 1, 2].map(|line| gutter_marks(page.clone(), [0, line * 16]).0),
        sorted_pair_marks().map(|(runs, _)| runs),
    );
}

/// Under `line:column` numbering a sort signs the display rows that show the
/// entries it wrote. View Format lays the minified object out over five
/// rows, and the rows of `a`, `b`, and `c` carry the sign, while neither
/// brace's row does.
#[test]
fn a_laid_out_line_signs_the_rows_of_the_entries_a_sort_wrote() {
    let mut h = in_pixels(120, "min.json", br#"{"b":2,"a":1,"c":{"z":0,"y":9}}"#);
    h.type_keys("space T s");
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.snapshot();
    let left = focused_area(&h).x as i16 * 16;
    let [text_x, text_y] = text_origin(&h);
    let commands = unbatched(decode_stream(&h.stoat.surface.apc_scene.all_bytes()));
    let signed = |row: &i16| {
        marks_before(commands.clone(), [left, text_y + row * 16], text_x - left)
            .0
            .contains(&(0..16, "\u{2195}".to_string(), MOVED))
    };

    assert_eq!((0..5).filter(signed).collect::<Vec<i16>>(), [1, 2, 3]);
}

/// Without pixel rows a line that a sort wrote writes U+2195 in its mark
/// cell in the key blue, and a line with a diagnostic as well writes the
/// diagnostic's mark.
#[test]
fn a_cell_gutter_writes_the_mark_of_a_sort_and_a_diagnostic_wins() {
    let mut h = shown("pair.json", COMMENTED_PAIR);
    h.type_keys(": s o r t space k e y s enter");
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.snapshot();
    let buf = h.rendered_buffer();
    let rgb = |[r, g, b]: [u8; 3]| Color::Rgb(r, g, b);

    assert_eq!(
        (
            (1..4u16).map(|y| buf[(0, y)].symbol()).collect::<String>(),
            [buf[(0, 1)].fg, buf[(0, 2)].fg],
        ),
        ("\u{2195}\u{25b2} ".to_string(), [rgb(MOVED), rgb(WARNING)]),
    );
}

/// Without pixel rows a line that a `set` would write writes `+` in its mark
/// cell in the set chip's green, and the lines between the writes write none.
#[test]
fn a_cell_gutter_writes_the_plus_of_a_written_line() {
    let h = hosted_in_cells(120, SHIPPED);
    let text = focused_editor(&h)
        .text_rect
        .expect("the editor painted its text");
    let x = focused_area(&h).x;
    let buf = h.rendered_buffer();
    let rgb = |[r, g, b]: [u8; 3]| Color::Rgb(r, g, b);
    let mark = |line: u16| &buf[(x, text.y + line - 1)];

    assert_eq!(
        (
            (1..=6).map(|line| mark(line).symbol()).collect::<String>(),
            [mark(2).fg, mark(6).fg],
        ),
        (" +   +".to_string(), [rgb(SET_CHIP[1]); 2]),
    );
}

/// Under `line:column` numbering a laid-out line's notes hold back only that
/// line's own message. The object's notes stand on its first and third rows,
/// and the warning on the third line still prints after that line's text.
#[test]
fn a_laid_out_line_s_notes_hold_back_only_its_own_message() {
    let mut h = shown("order.json", &format!("{ONE_LINE}\n  \n"));
    let warning = Diagnostic {
        range: LspRange::new(Position::new(2, 0), Position::new(2, 2)),
        severity: Some(DiagnosticSeverity::WARNING),
        message: "blank line".to_string(),
        ..Diagnostic::default()
    };
    h.seed_diagnostics("/test/order.json", vec![warning]);
    lay_out(&mut h, &ONE_LINE_ROWS);
    let buf = h.rendered_buffer();
    let row = |y: u16| {
        (0..buf.area.width)
            .map(|x| buf[(x, y)].symbol())
            .collect::<String>()
    };

    assert_eq!(row(6).trim_end(), "W   3:1  \u{258f}    blank line");
}

/// An error's text stands on the error ground in its cells, and a comma
/// missing at a line's end grounds the cell after the line. The rest of each
/// row keeps the editor surface, but for the box of the fix chip that ends
/// the line's note, a blank cell after the note.
#[test]
fn an_error_grounds_its_cells_and_a_missing_comma_the_cell_after_its_line() {
    let h = shown(
        "orders.json",
        "{\n  \"id\": 10245\n  \"status\": \"shipped\",\n}\n",
    );
    let text = focused_editor(&h)
        .text_rect
        .expect("the editor painted its text");
    let width = usize::from(focused_area(&h).right() - text.x);
    let row = |ground: usize, chip: Range<usize>| -> String {
        (0..width)
            .map(|col| match col {
                col if col == ground => 'g',
                col if chip.contains(&col) => 'c',
                _ => 'b',
            })
            .collect()
    };

    assert_eq!(
        [grounds(&h, 2), grounds(&h, 3)],
        [row(13, 46..66), row(21, 40..58)],
    );
}

/// An editor with no data folds keeps the gutter without the arrow lane, six
/// cells at two digits, so its text starts where it does for any code file.
/// Its cursor line's number keeps the numbers' color.
#[test]
fn a_plain_rust_editor_keeps_its_gutter_width() {
    let h = in_pixels(120, "main.rs", b"fn main() {\n    run();\n}\n");
    let left = focused_area(&h).x as i16 * 16;
    let [text_x, text_y] = text_origin(&h);
    let commands = unbatched(decode_stream(&h.stoat.surface.apc_scene.all_bytes()));

    assert_eq!(
        (gutter_marks(commands, [left, text_y]), text_x - left),
        (
            (
                vec![(44..60, "1".to_string(), MUTED)],
                vec![(91, 1, GUTTER_RULE)]
            ),
            6 * 16
        ),
    );
}

/// An unfocused data pane's gutter fades its number, its arrow, and its rule
/// toward the gutter's background.
#[test]
fn an_unfocused_data_gutter_fades_its_arrow() {
    let mut h = structured_in_pixels();
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    let left = focused_area(&h).x as i16 * 16;
    let [_, text_y] = text_origin(&h);
    h.type_action("SplitDown()");
    h.snapshot();
    let commands = unbatched(decode_stream(&h.stoat.surface.apc_scene.all_bytes()));
    let faded = |rgb| dim_rgb(rgb, SURFACE, 0.5);

    assert_eq!(
        gutter_marks(commands, [left, text_y]),
        (
            vec![
                (52..68, "1".to_string(), faded(MUTED)),
                (77..93, "\u{25be}".to_string(), faded(ARROW)),
            ],
            vec![(96, 1, faded(GUTTER_RULE))],
        ),
    );
}

/// A pooled page sets the gutter of a data file as the live grid sets it,
/// over the bar that fills the cursor's line across the page.
#[test]
fn a_pooled_page_sets_the_same_arrow_lane() {
    let mut h = structured_in_pixels();
    let (tx, mut rx) = mpsc::unbounded_channel();
    h.stoat.set_apc_tx(tx);

    apc_emit::emit_smooth_scroll(&mut h.stoat);
    h.settle();
    let page = first_page(drain_apc(&mut rx), focused_pool(&h));
    let fill = (0, focused_area(&h).width * 16, DATA_CURSOR_FILL);
    let (runs, rule) = order_gutter();

    assert_eq!(
        gutter_marks(unbatched(page), [0, 0]),
        (runs, [vec![fill], rule].concat()),
    );
}

/// Under `line:column` numbering a data file's gutter sets each label in the
/// View Format board's 44 px box. The label ends at 48 px, the arrow centres
/// at 58 px, the rule stands at 64 px, and the text starts nine cells in, past
/// the board's 73 px. A press takes the arrow between the label's end and the
/// rule.
///
/// The cursor's row draws its whole label in the cursor line's color, and the
/// next row draws its line in the number color and its colon and column in
/// the quieter column color.
#[test]
fn a_label_gutter_places_label_arrow_and_rule_in_px() {
    let mut h = structured_in_pixels();
    h.set_gutter_numbering(GutterNumbering::LineColumn);
    h.snapshot();
    let left = focused_area(&h).x as i16 * 16;
    let [text_x, text_y] = text_origin(&h);
    let commands = unbatched(decode_stream(&h.stoat.surface.apc_scene.all_bytes()));
    let row = |top| marks_before(commands.clone(), [left, top], LABEL_TEXT);
    let next_row = vec![
        (37..53, "2".to_string(), MUTED),
        (53..85, ":1".to_string(), COLUMN),
    ];

    assert_eq!(
        (
            [row(text_y), row(text_y + 16)],
            text_x - left,
            focused_editor(&h).fold_arrow_lane.clone(),
        ),
        (
            [order_label_gutter(), (next_row, Vec::new())],
            LABEL_TEXT,
            Some(85..114),
        ),
    );
}

/// View Format draws an arrow beside each row that opens a container its
/// layout breaks, the first, fifth, and ninth rows of [`RESPONSE`], and
/// beside no other row of the one line.
#[test]
fn a_laid_out_line_draws_an_arrow_beside_each_row_that_opens_a_broken_container() {
    let h = in_pixels(120, "response.json", RESPONSE.as_bytes());
    let left = focused_area(&h).x as i16 * 16;
    let [text_x, text_y] = text_origin(&h);
    let commands = unbatched(decode_stream(&h.stoat.surface.apc_scene.all_bytes()));
    let arrowed = |row: &i16| {
        marks_before(commands.clone(), [left, text_y + row * 16], text_x - left)
            .0
            .iter()
            .any(|(_, text, _)| text == "\u{25be}")
    };

    assert_eq!((0..13).filter(arrowed).collect::<Vec<i16>>(), [0, 4, 8]);
}

/// A pooled page sets a label gutter as the live grid sets it, over the bar
/// that fills the cursor's line across the page.
#[test]
fn a_pooled_page_sets_the_same_label_lane() {
    let mut h = structured_in_pixels();
    h.set_gutter_numbering(GutterNumbering::LineColumn);
    h.snapshot();
    let (tx, mut rx) = mpsc::unbounded_channel();
    h.stoat.set_apc_tx(tx);

    apc_emit::emit_smooth_scroll(&mut h.stoat);
    h.settle();
    let page = first_page(drain_apc(&mut rx), focused_pool(&h));
    let fill = (0, focused_area(&h).width * 16, DATA_CURSOR_FILL);
    let (runs, rule) = order_label_gutter();

    assert_eq!(
        marks_before(unbatched(page), [0, 0], LABEL_TEXT),
        (runs, [vec![fill], rule].concat()),
    );
}

/// Under `line:column` numbering a line that layout breaks over rows takes
/// each mark, note, and guide on the row of its own bytes. The trailing
/// comma's error icon stands on the row that shows the comma alone, the
/// root's note after its brace, and each row the layout indents draws its own
/// guide.
#[test]
fn a_laid_out_line_marks_notes_and_guides_each_row_by_its_bytes() {
    let mut h = in_pixels(120, "order.json", ONE_LINE.as_bytes());
    lay_out(&mut h, &ONE_LINE_ROWS);
    let [text_x, text_y] = text_origin(&h);
    let commands = unbatched(decode_stream(&h.stoat.surface.apc_scene.all_bytes()));
    let row = |index: i16| marks_at(commands.clone(), [text_x, text_y + index * 16]);

    assert_eq!(
        (
            icon_rows(&commands, text_y as u16 / 16),
            [0, 1, 2, 3].map(row)
        ),
        ([(2, IconKind::Error)].to_vec(), one_line_marks([0, -9])),
    );
}

/// A pooled page of a laid-out line takes its icon, notes, and guides on the
/// rows the live grid takes them on.
#[test]
fn a_pooled_page_marks_notes_and_guides_a_laid_out_line_alike() {
    let mut h = in_pixels(120, "order.json", ONE_LINE.as_bytes());
    lay_out(&mut h, &ONE_LINE_ROWS);
    let (tx, mut rx) = mpsc::unbounded_channel();
    h.stoat.set_apc_tx(tx);
    let gutter = text_origin(&h)[0] - focused_area(&h).x as i16 * 16;

    apc_emit::emit_smooth_scroll(&mut h.stoat);
    h.settle();
    let page = unbatched(first_page(drain_apc(&mut rx), focused_pool(&h)));
    let row = |index: i16| marks_at(page.clone(), [gutter, index * 16]);

    assert_eq!(
        (icon_rows(&page, 0), [0, 1, 2, 3].map(row)),
        ([(2, IconKind::Error)].to_vec(), one_line_marks([0, 0])),
    );
}

/// A pooled page notes an unsaved edit at the end of its row as the live grid
/// does, and fills again without the note once a save writes the edit.
///
/// `r 3` changes the first item's quantity in [`RESPONSE`], whose row is the
/// sixth, 49 cells long, with a guide in each of its two indents. The pages
/// go out with the view resting between two rows, where the composite reads
/// them, so a change of their version refills them without a move.
#[test]
fn a_pooled_page_notes_an_unsaved_edit_until_a_save() {
    let mut h = in_pixels(120, "response.json", RESPONSE.as_bytes());
    let place = |h: &mut TestHarness, offset: usize| {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("a focused editor");
        let column = u32::try_from(offset).expect("a short line");
        test_harness::editor::place_cursor(editor, 0, column);
    };
    place(
        &mut h,
        RESPONSE.find("\"qty\":2").expect("in the text") + "\"qty\":".len(),
    );
    h.type_keys("r 3");
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    place(&mut h, 0);
    h.snapshot();
    let [text_x, text_y] = text_origin(&h);
    let live = marks_at(
        unbatched(decode_stream(&h.stoat.surface.apc_scene.all_bytes())),
        [text_x, text_y + 5 * 16],
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    h.stoat.set_apc_tx(tx);
    app::focused_editor_mut(&mut h.stoat)
        .expect("a focused editor")
        .scroll_frac = 0.5;
    let gutter = text_x - focused_area(&h).x as i16 * 16;
    let mut paged = |h: &mut TestHarness| {
        apc_emit::emit_smooth_scroll(&mut h.stoat);
        h.settle();
        let page = first_page(drain_apc(&mut rx), focused_pool(h));
        marks_at(unbatched(page), [gutter, 5 * 16])
    };
    let edited = paged(&mut h);
    action_handlers::dispatch(&mut h.stoat, &SaveBuffer);
    h.settle();

    let noted = |nudge| {
        let note = note_run(49 * 16 + NOTE_GAP, "edited: was 2", EDIT_NOTE);
        [vec![(nudge, note)], guides(nudge, &[0, 32])].concat()
    };
    assert_eq!(
        [live, edited, paged(&mut h)],
        [noted([0, -9]), noted([0, 0]), guides([0, 0], &[0, 32])],
    );
}

/// A pooled page of a file that is not data fills its cursor line in the plain
/// fill.
#[test]
fn a_plain_file_s_pooled_page_keeps_the_plain_fill() {
    let mut h = in_pixels(120, "main.rs", b"fn main() {}\n");
    let (tx, mut rx) = mpsc::unbounded_channel();
    h.stoat.set_apc_tx(tx);

    apc_emit::emit_smooth_scroll(&mut h.stoat);
    h.settle();
    let page = first_page(drain_apc(&mut rx), focused_pool(&h));
    let fill = (0, focused_area(&h).width * 16, CURSOR_FILL);

    assert_eq!(
        gutter_marks(unbatched(page), [0, 0]),
        (
            vec![(44..60, "1".to_string(), MUTED)],
            vec![fill, (91, 1, GUTTER_RULE)],
        ),
    );
}

/// The live gutter boxes the number of a data file's cursor line in the data
/// fill, as the line's cells take it.
#[test]
fn the_cursor_number_of_a_data_file_stands_on_the_data_fill() {
    let h = structured_in_pixels();
    let left = focused_area(&h).x as i16 * 16;
    let [_, text_y] = text_origin(&h);
    let commands = unbatched(decode_stream(&h.stoat.surface.apc_scene.all_bytes()));
    let boxes: Vec<_> = marks_at(commands, [left, text_y])
        .into_iter()
        .filter_map(|(_, command)| match command {
            Command::TextRun(run) if run.col < LANE_TEXT => Some((run.text, run.bg)),
            _ => None,
        })
        .collect();

    assert_eq!(
        boxes,
        [
            ("1".to_string(), Some(DATA_CURSOR_FILL)),
            ("\u{25be}".to_string(), Some(DATA_CURSOR_FILL)),
        ],
    );
}

/// A Structured Text file's status row reads its format in the color of its
/// extension, then the facts of its parse, and at its right end the path of
/// the value under the cursor before the position, as the StructText board
/// draws them.
///
/// Line 20 holds the second order's `status`, and column 15 is the opening
/// quote of its value.
#[test]
fn the_status_row_reads_format_facts_path_and_position() {
    let mut h = in_pixels(120, "orders.json", orders(60).as_bytes());
    h.type_keys("2 0 G 1 4 l");
    h.snapshot();

    assert_eq!(
        status_tail(&h),
        inked(&[
            ("json", JSON_WORD),
            ("parsed \u{b7} 60 records", MUTED),
            ("$[1].status", MUTED),
            ("20:15", MUTED),
        ]),
    );
}

/// A parse with errors counts them in the error color, then says that it
/// recovered and that a save writes the text as typed, as the
/// StructTextErrors board draws them. One error reads in the singular, as
/// the StructTextPair board draws it, and a warning beside it goes uncounted.
///
/// The parse's problems stand in the diagnostics too, whose counts read left
/// of the path. The row is 160 wide, so it holds every part.
#[test]
fn the_status_row_counts_errors_and_says_saving_writes_as_typed() {
    let tail = |text: &str| status_tail(&in_pixels(160, "order.json", text.as_bytes()));
    let row = |count: &'static str, marks: &[(&'static str, [u8; 3])]| {
        let words = [
            ("json", JSON_WORD),
            (count, ERROR_COUNT),
            ("recovered \u{b7} saving writes the text as typed", MUTED),
        ];
        inked(&[&words[..], marks, &[("$", MUTED), ("1:1", MUTED)]].concat())
    };

    assert_eq!(
        [tail(TWO_ERRORS), tail(BROKEN_ORDER)],
        [
            row("2 errors", &[("\u{25cf} 2", ERROR_COUNT)]),
            row(
                "1 error",
                &[("\u{25cf} 1", ERROR_COUNT), ("\u{25b2} 1", WARNING_COUNT)],
            ),
        ],
    );
}

/// A RON file whose root is a named struct reads the struct's name alone,
/// after `ron` in the color of its extension, as the StructTextRon board
/// draws them.
#[test]
fn a_ron_file_reads_its_struct_name() {
    let mut h = in_pixels(120, "theme.ron", NAMED_THEME.as_bytes());
    h.type_keys("j 4 l");
    h.snapshot();

    assert_eq!(
        status_tail(&h),
        inked(&[
            ("ron", RON_WORD),
            ("struct Theme", MUTED),
            ("$.name", MUTED),
            ("2:5", MUTED),
        ]),
    );
}

/// A file shown in View Format reads `view formatted` after its format word,
/// in the strip chip's color, as the StructViewFormat board's status row draws
/// it. The facts of its parse follow.
#[test]
fn the_status_row_reads_view_formatted_after_the_format_word() {
    let h = in_pixels(160, "response.json", RESPONSE.as_bytes());

    assert_eq!(
        status_tail(&h),
        inked(&[
            ("json", JSON_WORD),
            ("view formatted", STATE),
            ("parsed \u{b7} 5 keys", MUTED),
            ("$", MUTED),
            ("1:1", MUTED),
        ]),
    );
}

/// The path reads the value that holds the cursor's byte wherever the cursor
/// moves.
///
/// It reads the root on the object's brace, an entry on its key and on the
/// comma after its value, and the next entry inside its value.
///
/// The cursor's byte is the cell it draws on, so on the comma the path reads
/// the comma's entry rather than the blank space the selection's head stands
/// on.
#[test]
fn the_path_follows_the_cursor() {
    let mut h = structured_in_pixels();
    let mut tails = vec![status_tail(&h)];
    for keys in ["j 2 l", "1 1 l", "j"] {
        h.type_keys(keys);
        h.snapshot();
        tails.push(status_tail(&h));
    }
    let tail = |path, position| {
        inked(&[
            ("json", JSON_WORD),
            ("parsed \u{b7} 2 keys", MUTED),
            (path, MUTED),
            (position, MUTED),
        ])
    };

    assert_eq!(
        tails,
        [
            tail("$", "1:1"),
            tail("$.id", "2:3"),
            tail("$.id", "2:14"),
            tail("$.status", "3:14"),
        ],
    );
}

/// An edit keeps the path the row reads until the edit's parse lands, since
/// the last document reads the text from before the edit.
///
/// The edit types a letter into the `status` key before the cursor, so the
/// key's path changes once the parse lands. The modified mark leaves the name
/// to lead the facts after the format word, which count the edit in place of
/// the document's shape.
#[test]
fn an_edit_keeps_the_path_until_its_parse_lands() {
    let mut h = structured_in_pixels();
    h.type_keys("j j 3 l i x");
    h.snapshot();
    let parsing = status_tail(&h);
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.snapshot();
    let tail = |path| {
        inked(&[
            ("json", JSON_WORD),
            ("[+]", MUTED),
            ("1 edit \u{b7} saves 1 byte", MUTED),
            (path, MUTED),
            ("3:5", MUTED),
        ])
    };

    assert_eq!(
        (parsing, status_tail(&h)),
        (tail("$.status"), tail("$.xstatus")),
    );
}

/// A file that a hosted query filters and sorts reads `filtered · sorted` in
/// the filter chip's color, then the records the query kept of the file's,
/// in place of its parse's facts, as the StructQueryFilter board's status row
/// draws them.
///
/// The path and the position read the cursor's real place. The sort shows the
/// third order first, so a move down from the opening bracket lands on its
/// line 6.
#[test]
fn a_reshaped_file_reads_filtered_sorted_and_its_count() {
    let mut h = hosted_in_pixels(THREE_LINES);
    h.type_keys("j 2 l");
    h.snapshot();

    assert_eq!(
        status_tail(&h),
        reshaped_tail("filtered \u{b7} sorted", "2 of 3", &[], ["$[2]", "6:3"]),
    );
}

/// A file whose hosted query ends in `set` reads `preview` and the count of
/// the writes in the set chip's color, in place of the query's words and
/// count, as the StructQueryMutate board's status row draws it. The preview
/// leaves the buffer clean, so no `[+]` follows.
#[test]
fn the_status_row_reads_preview_and_its_edit_count() {
    assert_eq!(
        status_tail(&hosted_in_pixels(SHIPPED)),
        inked(&[
            ("json", JSON_WORD),
            ("preview \u{b7} 2 edits", SET_CHIP[1]),
            ("$", MUTED),
            ("1:1", MUTED),
        ]),
    );
}

/// A query with a filter and no sort reads `filtered` alone, as the
/// StructQueryMenu board draws it, and one with a sort and no filter reads
/// `sorted` alone.
#[test]
fn a_filter_alone_reads_filtered() {
    let tail = |query| status_tail(&hosted_in_pixels(query));

    assert_eq!(
        [tail(PAID), tail("sort {-total}")],
        [
            reshaped_tail("filtered", "2 of 3", &[], ["$", "1:1"]),
            reshaped_tail("sorted", "3 of 3", &[], ["$", "1:1"]),
        ],
    );
}

/// The Value Menu open on the first order's tier over a filtered file leaves
/// the status row reading the query's words and count, then the picked
/// value's path and the text cursor's place, as the StructQueryMenu board
/// draws it. The mode chip reads normal, the mode the menu's keys are bound
/// in. The row is 160 wide, so it holds every part.
#[test]
fn the_status_row_keeps_the_text_path_under_a_value_menu() {
    let mut h = hosted_in_pixels_of(160, PAID);
    open_value_menu(&mut h, orders_offset("\"gold\""));

    assert_eq!(
        (mode_word(&h), status_tail(&h)),
        (
            "NOR".to_string(),
            reshaped_tail("filtered", "2 of 3", &[], ["$[0].customer.tier", "2:77"]),
        ),
    );
}

/// The query holding the keys leaves the status row reading the text's path
/// and its cursor's place, while the mode chip reads the query editor's insert
/// mode. The text's cursor moves onto the first order's tier under the query,
/// so the row reads the path the pumps find for the text there.
#[test]
fn the_status_row_keeps_the_text_position_while_the_query_has_the_keys() {
    let mut h = in_pixels(160, "orders.json", ORDERS_JSON.as_bytes());
    host_query(&mut h, PAID);
    put_cursor(&mut h, orders_offset("\"gold\""));
    h.type_keys("i");
    h.snapshot();

    assert_eq!(
        (mode_word(&h), status_tail(&h)),
        (
            "INS".to_string(),
            reshaped_tail("filtered", "2 of 3", &[], ["$[0].customer.tier", "2:77"]),
        ),
    );
}

/// A modified reshaped file reads the modified mark and what a save would
/// write after its query's words and count. The row is 160 wide, so it holds
/// every part.
#[test]
fn a_dirty_reshaped_file_reads_its_query_words_then_the_edit_count() {
    let mut h = hosted_in_pixels_of(160, PAID);
    h.type_keys("j 4 l i x Escape");
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.settle();
    h.snapshot();
    let saves = [("[+]", MUTED), ("1 edit \u{b7} saves 1 byte", MUTED)];

    assert_eq!(
        status_tail(&h),
        reshaped_tail("filtered", "2 of 3", &saves, ["$[0].xorder_id", "2:6"]),
    );
}

/// A frame painted before the count of the edits catches up with the text
/// reads the modified mark alone after a reshaped file's count. The parse's
/// facts that an unqueried file reads there give way to the query's words,
/// and the count of the edits follows the mark once the pumps run. The row is
/// 160 wide, so it holds every part.
#[test]
fn a_reshaped_file_reads_the_mark_alone_while_the_count_trails() {
    let mut h = hosted_in_pixels_of(160, PAID);
    h.type_keys("j 4 l");
    action_handlers::dispatch(&mut h.stoat, &DeleteSelection);
    let _ = h.stoat.render();
    let trailing = status_tail(&h);
    h.snapshot();
    let saves = [("[+]", MUTED), ("1 edit \u{b7} saves 1 byte", MUTED)];

    assert_eq!(
        [trailing, status_tail(&h)],
        [
            reshaped_tail("filtered", "2 of 3", &saves[..1], ["$[0].order_id", "2:5"]),
            reshaped_tail("filtered", "2 of 3", &saves, ["$[0].order_id", "2:5"]),
        ],
    );
}

/// A reshaped file reads its parse's errors only after its modified mark,
/// with what a save of the text would write. A clean file's query words take
/// the place of all of its parse's facts, errors too, and its diagnostics
/// still count them left of the path. The rows are 200 wide, so they hold
/// every part.
#[test]
fn a_reshaped_file_reads_its_parse_errors_after_its_mark() {
    let broken = ORDERS_JSON.replace("\"total\": 77.50}", "\"total\": 77.50,}");
    let mut clean = in_pixels(200, "orders.json", broken.as_bytes());
    host_query(&mut clean, PAID);
    clean.type_keys("Escape");
    clean.snapshot();

    let mut dirty = hosted_in_pixels_of(200, PAID);
    dirty.type_keys("j 2 l a");
    dirty.type_text(",");
    dirty.type_keys("Escape");
    dirty.advance_clock(TABLE_RUN_DEBOUNCE);
    dirty.settle();
    dirty.snapshot();
    let errors = [
        ("[+]", MUTED),
        ("1 error", ERROR_COUNT),
        ("recovered \u{b7} saving writes the text as typed", MUTED),
        ("\u{25cf} 1", ERROR_COUNT),
    ];

    assert_eq!(
        [status_tail(&clean), status_tail(&dirty)],
        [
            reshaped_tail("filtered", "2 of 3", &errors[3..], ["$", "1:1"]),
            reshaped_tail("filtered", "2 of 3", &errors, ["$[0]", "2:4"]),
        ],
    );
}

/// A query that neither filters nor sorts, such as a lone `take`, reads the
/// parse's facts, and so does one over the groups of a nested query, since they
/// stand for no record of the file.
///
/// Each case reads how many rows its run kept with the row's words. A run that
/// found no file leaves the three rows of the blank query.
#[test]
fn a_query_with_no_filter_sort_or_records_reads_the_parse_facts() {
    let read = |query| {
        let h = hosted_in_pixels(query);
        let ws = h.stoat.active_workspace();
        let table = &ws.tables[table::query_table_id(ws).expect("a hosted query")];
        (table.result.rows.len(), status_tail(&h))
    };
    let facts = inked(&[
        ("json", JSON_WORD),
        ("parsed \u{b7} 3 records", MUTED),
        ("$", MUTED),
        ("1:1", MUTED),
    ]);

    assert_eq!(
        [
            read("take 2"),
            read("from (from \"/test/orders.json\" | group {status} (take 1))"),
        ],
        [(2, facts.clone()), (2, facts)],
    );
}

/// A query whose own step regroups the records reads what the step did and the
/// count of its rows in the step chip's color, in place of the parse's facts.
/// The count groups its thousands. The position alone follows, the first
/// record's in the result, since that record stands at no path of the file.
#[test]
fn a_regrouped_query_counts_its_result_in_the_status_row() {
    let counted = |words| inked(&[("json", JSON_WORD), (words, STEP_CHIP[1]), ("2:3", MUTED)]);

    assert_eq!(
        [
            "filter status == \"paid\"\ngroup {status} (take 1)",
            "group {status} (take 1)",
            "distinct {status}",
            "aggregate {n = count this}",
            "from a = \"/test/orders.json\" | join b = \"/test/orders.json\" (==status)",
        ]
        .map(|query| status_tail(&hosted_in_pixels(query))),
        [
            "grouped \u{b7} 1",
            "grouped \u{b7} 2",
            "distinct \u{b7} 2",
            "aggregated \u{b7} 1",
            "joined \u{b7} 5",
        ]
        .map(counted),
    );

    let mut ids = in_pixels(120, "ids.json", objects(1200).as_bytes());
    host_query(&mut ids, "distinct {id}");
    assert_eq!(status_tail(&ids), counted("distinct \u{b7} 1,200"));
}

/// The status row over a query's result names the file the query reads, in the
/// colors the file's own row gives the name.
#[test]
fn the_result_status_row_names_the_source_file() {
    let file = in_pixels(120, "orders.json", ORDERS_JSON.as_bytes());
    let result = hosted_in_pixels("group {status} (take 1)");
    let name = &status_row_runs(&file)[3..6];
    let tail = inked(&[
        ("json", JSON_WORD),
        ("grouped \u{b7} 2", STEP_CHIP[1]),
        ("2:3", MUTED),
    ]);

    let words: Vec<&str> = name[1..].iter().map(|(word, _)| word.as_str()).collect();
    assert_eq!(words, ["orders", ".json"]);
    assert_eq!(status_row_runs(&result)[3..], [name, &tail[..]].concat());
}

/// The status row over the text that a query's `into` would write names the file
/// the query reads. It shows no path beside the position, since the values of that
/// text stand at no path of the file.
#[test]
fn the_preview_status_row_names_the_source_file() {
    let file = status_row_runs(&in_pixels(120, "orders.json", ORDERS_JSON.as_bytes()));
    let name = &file[3..6];
    let path = |runs: &[(String, [u8; 3])]| runs.iter().any(|(text, _)| text.starts_with('$'));

    let read = ["paid.json", "paid.csv"].map(|target| {
        let h = hosted_in_pixels(&PAID_OUT.replace("paid.json", target));
        let runs = status_row_runs(&h);
        let named = runs.windows(name.len()).any(|runs| runs == name);
        (
            named,
            path(&runs),
            runs.last().map(|(text, _)| text.clone()),
        )
    });

    assert_eq!(
        (path(&file), read),
        (
            true,
            [(); 2].map(|()| (true, false, Some("1:1".to_string()))),
        ),
    );
}

/// The words of the status row over the text of an `into` take the sink chip's
/// color. The theme colors it apart from the set chip's, which is the same in
/// ermine_night.
#[test]
fn the_preview_words_take_the_sink_chips_color() {
    let src = "theme apart { \
               ui.table.chip.set.fg = \"#000006\"; \
               ui.table.chip.sink.fg = \"#000007\"; }";
    let mut h = render_table::themed(shown("orders.json", ORDERS_JSON), src, "apart");
    h.resize(120, 12);
    host_query(&mut h, PAID_OUT);

    let sunk: Vec<_> = "into\u{b7}preview"
        .chars()
        .map(|glyph| (glyph, Color::Rgb(0, 0, 7)))
        .collect();
    assert_eq!(inks(&h, "into \u{b7} preview"), sunk);
}

/// The status row over a query's result marks the unsaved edits of the file that
/// it names, though the result's own text has none.
#[test]
fn the_result_status_row_marks_unsaved_edits_of_its_file() {
    let mut h = in_pixels(120, "orders.json", ORDERS_JSON.as_bytes());
    h.type_keys("o Escape");
    host_query(&mut h, "group {status} (take 1)");
    h.type_keys("Tab");
    h.snapshot();

    assert_eq!(
        status_tail(&h),
        inked(&[
            ("json", JSON_WORD),
            ("grouped \u{b7} 2", STEP_CHIP[1]),
            ("[+]", MUTED),
            ("2:3", MUTED),
        ]),
    );
}

/// A query typed after `% d` clears the last one reads no count of the run
/// before the clear while the text shows whole. The head's chip row ends with
/// its chips, and the status row reads the parse's facts.
///
/// The blank query's own run, which lands once the clear waits out the
/// debounce, kept every record, so its count stands until the typed query's
/// run lands and counts what that run kept.
///
/// Each case reads the chip row and the status row once the query is typed
/// and once its run lands.
#[test]
fn a_query_typed_after_a_clear_reads_no_count_from_before_it() {
    let [(h, plain), (_, blank_ran)] = [false, true].map(|blank_runs| {
        let mut h = in_pixels(120, "ids.json", objects(450).as_bytes());
        host_query(&mut h, "filter id >= 400");
        h.type_keys("% d");
        if blank_runs {
            h.advance_clock(TABLE_RUN_DEBOUNCE);
            h.settle();
        }
        h.type_keys("i");
        h.type_text("filter id < 3");
        h.snapshot();
        let typed = (row_words(&h, 31), status_tail(&h));
        h.advance_clock(TABLE_RUN_DEBOUNCE);
        h.settle();
        h.snapshot();
        let landed = (row_words(&h, 31), status_tail(&h));
        (h, [typed, landed])
    });
    let col = |px| M1.px_cols(px) as i16;
    let chip = vec![
        (col(16), "id < 3".to_string(), FILTER_CHIP[1]),
        (col(76), "\u{d7}".to_string(), MUTED),
    ];
    let counted = |shown| [&chip[..], &counted_runs(&h, shown, 450)[..]].concat();
    let parsed = inked(&[
        ("json", JSON_WORD),
        ("parsed \u{b7} 450 records", MUTED),
        ("$", MUTED),
        ("1:1", MUTED),
    ]);
    let landed = (
        counted("3"),
        reshaped_tail("filtered", "3 of 450", &[], ["$", "1:1"]),
    );

    assert_eq!(
        [plain, blank_ran],
        [
            [(chip.clone(), parsed.clone()), landed.clone()],
            [(counted("450"), parsed), landed],
        ],
    );
}

/// The count groups its thousands, as the StructQueryFilter board's `388 of
/// 1,200` does.
#[test]
fn a_reshaped_file_groups_the_thousands_of_its_count() {
    let mut h = in_pixels(120, "ids.json", objects(1200).as_bytes());
    host_query(&mut h, "filter id < 388");
    h.type_keys("Escape");
    h.snapshot();

    assert_eq!(
        status_tail(&h),
        reshaped_tail("filtered", "388 of 1,200", &[], ["$", "1:1"]),
    );
}

/// A file shown in View Format reads `view formatted` between its format
/// word and its query's words.
///
/// Its records share the file's one line, so the text shows whole, and the
/// words say what the query's head counts.
#[test]
fn the_query_words_follow_view_formatted() {
    let text =
        r#"[{"id":1,"status":"paid"},{"id":2,"status":"refunded"},{"id":3,"status":"paid"}]"#;
    let mut h = in_pixels(200, "orders.json", text.as_bytes());
    host_query(&mut h, PAID);
    h.type_keys("Escape");
    h.snapshot();

    assert_eq!(
        status_tail(&h),
        inked(&[
            ("json", JSON_WORD),
            ("view formatted", STATE),
            ("filtered", QUERY_WORDS),
            ("2 of 3", MUTED),
            ("$", MUTED),
            ("1:1", MUTED),
        ]),
    );
}

/// A hosted query's head is 18 px a line and 40 px more, as the
/// StructQueryFilter board stacks it. The query box fills from the pane's top
/// through its lines and their 4 px pads, a 1 px rule closes it off, the 26 px
/// chip row follows with a rule of its own, and a 4 px pad parts the head from
/// the text, which keeps the cells under the head's rows.
///
/// The box and its rules run across the Island, which stands 1 px outside the
/// pane at either side, what its 8 px margin leaves of the window's 9 px cell.
/// So they start 2 sixteenths left of the pane and end 1890 right of its left,
/// and the box rounds its top corners as the Island does.
#[test]
fn a_hosted_query_head_is_18n_plus_40_px() {
    let heads = [PAID, THREE_LINES].map(|query| {
        let h = hosted_in_pixels(query);
        let editor = focused_editor(&h);
        let radius = h.stoat.theme.panel(PanelRole::Island).corner_radius;
        (head_bars(&h), radius, (editor.head_px, editor.head_rows))
    });
    let radius = heads[0].1;

    assert_eq!(
        heads.map(|(head, _, reserve)| (head, reserve)),
        [
            (box_bars(26, radius), (58, 4)),
            (box_bars(62, radius), (94, 6)),
        ],
    );
}

/// A refused query reads why on a 28 px row under its lines, inside the query
/// box, as the StructQueryMutate board draws it. The text opens with U+25CF
/// and the refusal's code, from 40 px in `ui.diagnostic.error` on the line
/// 4 px into the row. The box closes 28 px lower, and the chip row follows
/// it, so a query of one line takes an 86 px head.
#[test]
fn a_refused_query_reads_in_a_28_px_row_under_its_lines() {
    let h = hosted_in_pixels(UNNAMED);
    let editor = focused_editor(&h);
    let radius = h.stoat.theme.panel(PanelRole::Island).corner_radius;

    assert_eq!(
        (
            row_words(&h, 26),
            head_bars(&h),
            (editor.head_px, editor.head_rows),
        ),
        (
            vec![(M1.px_cols(40) as i16, REFUSAL.to_string(), DIAGNOSTIC_ERROR)],
            box_bars(54, radius),
            (86, 5),
        ),
    );
}

/// A run refused because the file's text does not parse draws no refusal
/// row, since the reason concerns the file and not the query.
#[test]
fn a_refusal_of_the_file_draws_no_row() {
    let mut h = in_pixels(120, "orders.json", b"[{]");
    host_query(&mut h, PAID);
    h.type_keys("Escape");
    h.snapshot();
    let editor = focused_editor(&h);
    let refused = {
        let ws = h.stoat.active_workspace();
        let View::Editor(id) = ws.panes.pane(ws.panes.focus()).view else {
            panic!("the focused pane shows no editor");
        };
        let table = &ws.tables[table::hosted(ws, id).expect("a hosted table")];
        (table.result.diagnostics.len(), table.refusal().is_some())
    };

    assert_eq!(
        (
            (editor.head_px, editor.head_rows),
            row_words(&h, 26),
            refused
        ),
        ((58, 4), Vec::new(), (1, false)),
    );
}

/// Under a shown tab bar the Island's top stands 4 px over the pane, what the
/// bar's 32 px band leaves of its second row. The query box reaches up over
/// that pad, 4 sixteenths of a row, so it closes the Island's top with the
/// Island's rounded corners.
#[test]
fn the_query_box_fills_the_island_top_pad() {
    let mut h = in_pixels(120, "orders.json", ORDERS_JSON.as_bytes());
    h.stoat.settings.ui_tab_bar = Some(TabBarMode::Always);
    host_query(&mut h, PAID);
    h.type_keys("Escape");
    h.snapshot();
    let radius = h.stoat.theme.panel(PanelRole::Island).corner_radius;
    let grounds: Vec<HeadBar> = bars_in(&h, -18..58)
        .into_iter()
        .filter(|bar| bar.4 == QUERY_SURFACE)
        .collect();

    assert_eq!(
        grounds,
        [(
            -4,
            30,
            -2,
            1892,
            QUERY_SURFACE,
            radius,
            CORNER_TOP_LEFT | CORNER_TOP_RIGHT
        )],
    );
}

/// A file shown as Text draws its strip and no head, though the query its data
/// chord hosts still holds text, since the head stands over Structured Text
/// alone.
#[test]
fn a_file_shown_as_text_draws_no_query_head() {
    let mut h = hosted_in_pixels(PAID);
    h.type_keys("space T t");
    h.settle();
    h.snapshot();
    let editor = focused_editor(&h);
    let grounds = bars_in(&h, 0..58)
        .into_iter()
        .filter(|bar| bar.4 == QUERY_SURFACE)
        .count();

    assert_eq!(((editor.head_px, editor.head_rows), grounds), ((27, 2), 0));
}

/// A hosted query's line sets its number at the Small size ending 20 px into
/// the head, 36 sixteenths of a 9 px cell, with no rule after the numbers, and
/// its text at the cell's size from 30 px, 53 sixteenths, all 4 px under the
/// head's top. The corner label ends the line.
#[test]
fn the_hosted_query_numbers_end_at_20_px_and_text_starts_at_30_px() {
    let h = hosted_in_pixels("take 2");
    let small = h.stoat.theme.type_scale(TypeRole::Small);
    let col = |chars| 53 + advance(chars, FULL_CELL_SCALE);
    let line: Vec<_> = runs_at(&h, 4)
        .into_iter()
        .map(|(col, scale, text, _)| (col, scale, text))
        .collect();

    assert_eq!(
        (line, bars_in(&h, 4..22).iter().any(|bar| bar.3 == 1)),
        (
            vec![
                (36 - advance(1, small), small, "1".to_string()),
                (col(0), FULL_CELL_SCALE, "take".to_string()),
                (col(5), FULL_CELL_SCALE, "2".to_string()),
                (1872 - advance(17, small), small, RAW_CORNER.to_string()),
            ],
            false,
        ),
    );
}

/// A hosted query's filter line takes the Filter Chip's ground with a 2 px
/// accent in its ink at the line's left, as the StructQueryFilter board tints
/// it, and a set line the Set Chip's, as the StructQueryMutate board does.
/// Each tint runs from the pane's left to the Island's right side.
#[test]
fn a_filter_line_and_a_set_line_tint_with_their_accents() {
    assert_eq!(
        line_bars("filter status == \"paid\"\nset {total = 0}", 0..44),
        [tints(4, FILTER_CHIP), tints(22, SET_CHIP)].concat(),
    );
}

/// A hosted query's `select` line takes the Step Chip's ground and accent, and
/// an `into` line the Sink Chip's, as the JsonQueryInto board tints them, for a
/// file of a known format and for one that the query is refused for. A `take`
/// line draws neither, as the JsonQueryLarge board leaves it.
#[test]
fn a_step_line_and_an_into_line_tint_with_their_accents() {
    let bars = ["out.json", "out.txt"]
        .map(|file| line_bars(&format!("select {{total}}\ntake 1\ninto \"{file}\""), 0..62));
    let tinted = [tints(4, STEP_CHIP), tints(40, SINK_CHIP)].concat();

    assert_eq!(bars, [tinted.clone(), tinted]);
}

/// A hosted query's corner label draws on its first line at the Small size in
/// `ui.table.chip.close`, as the StructQueryFilter board sets it 4 px down,
/// its advance ending 10 px inside the Island's right side, 1872 sixteenths
/// from the pane's left.
#[test]
fn the_corner_label_sits_10_px_in_and_4_px_down() {
    let h = hosted_in_pixels(THREE_LINES);
    let small = h.stoat.theme.type_scale(TypeRole::Small);
    let corners: Vec<_> = (0..94)
        .flat_map(|top| runs_at(&h, top).into_iter().map(move |run| (top, run)))
        .filter(|(_, (_, _, text, _))| text == RAW_CORNER)
        .collect();

    assert_eq!(
        corners,
        [(
            4,
            (
                1872 - advance(17, small),
                small,
                RAW_CORNER.to_string(),
                CORNER_INK
            )
        )],
    );
}

/// A hosted query's chip row sets its chips with no `filter` or `sort` word,
/// from 10 px in and 6 px apart. Each label stands 6 px inside its box, and its
/// close mark 6 px past the label in `ui.text.muted`. Each box is 16 px tall,
/// 5 px under the top of the 26 px row the query box's rule opens at 45 px,
/// and its words center on the row.
///
/// The harness draws type at a full cell, 9 px a char. The filter chip's box
/// runs from 10 px to 181 px, with its 16 chars from 16 px and its mark from
/// 166 px, and the sort chip's from 187 px to 277 px, with its 7 chars from
/// 193 px and its mark from 262 px. The count of kept records ends the row.
#[test]
fn the_hosted_chips_draw_no_lead_word_on_a_26_px_band() {
    let h = hosted_in_pixels("filter status == \"paid\"\nsort {-total}");
    let col = |px| M1.px_cols(px) as i16;
    let chip = |from, to, [ground, _]: [[u8; 3]; 2]| {
        (
            50,
            16,
            col(from),
            M1.px_cols(to) - M1.px_cols(from),
            ground,
            4,
            0,
        )
    };
    let chips = vec![
        (col(16), "status == \"paid\"".to_string(), FILTER_CHIP[1]),
        (col(166), "\u{d7}".to_string(), MUTED),
        (col(193), "\u{2193} total".to_string(), SORT_CHIP[1]),
        (col(262), "\u{d7}".to_string(), MUTED),
    ];

    assert_eq!(
        (row_words(&h, 49), bars_in(&h, 45..71)),
        (
            [chips, counted_runs(&h, "2", 3)].concat(),
            vec![chip(10, 181, FILTER_CHIP), chip(187, 277, SORT_CHIP)],
        ),
    );
}

/// A hosted Scope Chip reads its keyword and its path and ends 6 px past them,
/// where the JsonQueryAt board draws no close mark, so the next chip's box
/// starts 6 px after that.
#[test]
fn a_hosted_scope_chip_has_no_close_mark() {
    let h = hosted_in_pixels("at items\nfilter sku == \"pen\"");
    let col = |px| M1.px_cols(px) as i16;
    let chips = [
        (col(16), "at items".to_string(), SCOPE_CHIP[1]),
        (col(106), "sku == \"pen\"".to_string(), FILTER_CHIP[1]),
        (col(220), "\u{d7}".to_string(), MUTED),
    ];

    assert_eq!(row_words(&h, 49)[..3], chips);
}

/// A press past a hosted Scope Chip's label, on the cell where a close mark
/// would stand, removes nothing, and a press on the next chip's mark removes
/// that chip's clause.
///
/// The label ends at 88 px, so a mark 6 px past it would hold cell 10's middle
/// at 94 px. The filter's mark draws from 220 px, and cell 24's middle at 220
/// px lies on it.
#[test]
fn a_press_beside_a_hosted_scope_chip_removes_nothing() {
    let query = "at items\nfilter sku == \"pen\"";
    let mut h = hosted_in_pixels(query);
    let area = focused_area(&h);
    let texts = [10, 24].map(|x| {
        click(&mut h, area.x + x, area.y + 3);
        hosted_text(&h)
    });

    assert_eq!(texts, [query, "at items"]);
}

/// A press on a cell whose middle lies within 4 px of a hosted chip's close
/// mark removes the chip's clause, and a press beside the mark or on a head
/// row under the chip row's band removes nothing.
///
/// The filter's mark draws from 166 px, 9 px wide, so a press takes it from
/// 162 px to 179 px. Cell 18's middle at 166 px and cell 19's at 175 px lie on
/// it, and cell 17's at 157 px does not. The band from 45 px to 71 px holds
/// the middles of rows 2 and 3, and row 4's at 81 px lies under it.
#[test]
fn a_pixel_press_on_a_hosted_close_mark_removes_its_clause() {
    let query = "filter status == \"paid\"\nsort {-total}";
    let mut h = hosted_in_pixels(query);
    let area = focused_area(&h);
    let mut texts = vec![];
    for (x, y) in [(17, 3), (18, 4), (19, 2)] {
        click(&mut h, area.x + x, area.y + y);
        texts.push(hosted_text(&h));
    }

    assert_eq!(texts, [query, query, "sort {-total}"]);
}

/// A head that paints in cells after a paint in pixels reads a press by the
/// cells it drew, as on a terminal that stops drawing panels, so a press on
/// the filter's cell close mark removes the filter.
#[test]
fn a_cell_paint_after_a_pixel_paint_reads_presses_in_cells() {
    let mut h = hosted_in_pixels("filter status == \"paid\"\nsort {-total}");
    h.stoat.stoatty_protocol = 0;
    h.snapshot();
    let area = focused_area(&h);
    let buf = h.rendered_buffer();
    let (x, y) = (area.y..area.bottom())
        .flat_map(|y| (area.x..area.right()).map(move |x| (x, y)))
        .find(|&cell| buf[cell].symbol() == "\u{d7}")
        .expect("a close mark");
    click(&mut h, x, y);

    assert_eq!(hosted_text(&h), "sort {-total}");
}

/// The right side of a hosted chip row counts the records the query kept in
/// `ui.text`, out of the file's in `ui.text.muted`, then a rule and the words
/// that say the head only shows them, as the StructQueryFilter board sets them
/// 6 px apart and 10 px inside the row's right end.
#[test]
fn the_hosted_chip_row_counts_kept_records() {
    let h = hosted_in_pixels(PAID);
    let col = |px| M1.px_cols(px) as i16;
    let chip = vec![
        (col(16), "status == \"paid\"".to_string(), FILTER_CHIP[1]),
        (col(166), "\u{d7}".to_string(), MUTED),
    ];

    assert_eq!(row_words(&h, 31), [chip, counted_runs(&h, "2", 3)].concat());
}

/// The right side of a chip row over a `set`'s preview reads the `preview`
/// chip in the set chip's colors, the records the writes change in `ui.text`
/// with the count of the writes muted, a rule, and the keys that apply and
/// discard the preview, as the StructQueryMutate board sets them.
///
/// The chip's box is 16 px tall with a 4 px radius, and it reaches 6 px past
/// its word at each end. The last piece ends 10 px inside the Island's right
/// side, and each stands 6 px from the next. At the harness's full-cell type
/// the set chip does not fit before them, so `+1` stands for it.
#[test]
fn the_preview_chip_row_names_enter_and_esc() {
    let h = hosted_in_pixels(SHIPPED);
    let caption = h.stoat.theme.type_scale(TypeRole::Caption);
    let width = |text: &str| advance(text.chars().count(), caption);
    let left = [
        ("status == \"paid\"", FILTER_CHIP[1]),
        ("\u{d7}", MUTED),
        ("+1", MUTED),
    ];
    let right = [
        ("preview", SET_CHIP[1]),
        ("2", COUNT_INK),
        (" records \u{b7} 2 edits", MUTED),
        ("\u{2502}", GAP_RULE),
        ("Enter", CHORD),
        (" apply as one undo \u{b7} ", MUTED),
        ("Esc", CHORD),
        (" discard", MUTED),
    ];
    let gap = M1.cols(6) as i16;
    let end = M1.px_cols(u32::from(focused_area(&h).width) * 9 + 1 - 10) as i16;
    let after: i16 = right[1..].iter().map(|(text, _)| width(text)).sum();
    let chip_width = width("preview") + 2 * gap;
    let chip = end - after - 3 * gap - chip_width;
    let filter = M1.px_cols(10)..M1.px_cols(181);
    let words: Vec<(String, [u8; 3])> = row_words(&h, 31)
        .into_iter()
        .map(|(_, text, color)| (text, color))
        .collect();

    assert_eq!(
        (words, bars_in(&h, 27..53)),
        (
            inked(&[&left[..], &right[..]].concat()),
            vec![
                (32, 16, chip, chip_width as u16, SET_CHIP[0], 4, 0),
                (
                    32,
                    16,
                    filter.start as i16,
                    filter.end - filter.start,
                    FILTER_CHIP[0],
                    4,
                    0
                ),
            ],
        ),
    );
}

/// The right side of a chip row over the preview of an `into` counts the records
/// of the file to come in `ui.text` with their noun muted, then a rule and the keys
/// that write the file and that drop the `into`, as the JsonQueryInto board sets
/// them. The status row reads `into · preview` in the sink chip's color.
///
/// A target in another format changes none of it. The word before `into · preview`
/// is the format of the file that the query reads.
#[test]
fn an_into_preview_counts_its_records_and_names_its_keys() {
    let read = ["paid.json", "paid.ndjson", "paid.csv"].map(|target| {
        let h = hosted_in_pixels_of(200, &PAID_OUT.replace("paid.json", target));
        (end_words(&h, 3, 7), status_tail(&h))
    });

    let end = inked(&[
        ("2", COUNT_INK),
        (" records", MUTED),
        ("\u{2502}", GAP_RULE),
        ("Enter", CHORD),
        (" write \u{b7} ", MUTED),
        ("Esc", CHORD),
        (" discard", MUTED),
    ]);
    let status = inked(&[
        ("json", JSON_WORD),
        ("into \u{b7} preview", SINK_CHIP[1]),
        ("1:1", MUTED),
    ]);
    assert_eq!(read, [(); 3].map(|()| (end.clone(), status.clone())));
}

/// The preview of a file with one record counts it in the singular.
#[test]
fn one_previewed_record_reads_in_the_singular() {
    let h = hosted_in_pixels_of(200, "filter order_id == 10242\ninto \"one.json\"");

    assert_eq!(
        end_words(&h, 2, 7)[..2],
        inked(&[("1", COUNT_INK), (" record", MUTED)]),
    );
}

/// The words over a preview are the same after any step, and they count what the
/// file would hold. The customer of an order stands in it once for each item that a
/// `flatten` repeats the order for.
#[test]
fn a_preview_counts_the_records_written_after_any_step() {
    let read = [
        "",
        "group {status} (take 1)\n",
        "at items\n",
        "flatten items\n",
        "filter order_id == 10241\nflatten items\nat **.customer\n",
    ]
    .map(|steps| {
        let h = hosted_in_pixels_of(200, &format!("{steps}into \"out.json\""));
        let end = end_words(&h, steps.lines().count() + 1, 7);
        let count: String = end[..2].iter().map(|(word, _)| word.as_str()).collect();
        (count, status_tail(&h).swap_remove(1).0)
    });

    assert_eq!(
        read,
        [
            "3 records",
            "2 records",
            "6 records",
            "6 records",
            "2 records"
        ]
        .map(|count| (count.to_string(), "into \u{b7} preview".to_string())),
    );
}

/// A hosted chip that would cross into the chip row's right side gives way,
/// with every chip after it, to a count of how many are left off.
///
/// The pane is 55 cells, so the count of kept records starts at 258 px. The
/// filter chip ends at 181 px, more than 6 px short of it, and the sort chip
/// would end at 277 px, so `+1` stands 6 px past the filter chip.
#[test]
fn a_hosted_chip_gives_way_to_the_count_of_kept_records() {
    let h = hosted_in_pixels_of(57, "filter status == \"paid\"\nsort {-total}");
    let col = |px| M1.px_cols(px) as i16;
    let chips = [
        (col(16), "status == \"paid\"".to_string(), FILTER_CHIP[1]),
        (col(166), "\u{d7}".to_string(), MUTED),
        (col(187), "+1".to_string(), MUTED),
    ];

    assert_eq!(
        (focused_area(&h).width, row_words(&h, 49)),
        (55, [&chips[..], &counted_runs(&h, "2", 3)[..]].concat()),
    );
}

/// The rows of a query over a nested group are no records of the file, and no
/// step of its own regrouped them. So the right side of its hosted chip row
/// says it holds none of the file's records and names the chord that shows the
/// result as a table, in the hint color.
///
/// A `from` gives no chip, so nothing else stands on the row.
#[test]
fn a_result_over_a_nested_group_says_it_has_no_source_records() {
    let mut h = in_pixels(120, "orders.json", ORDERS_JSON.as_bytes());
    h.stoat.active_workspace_mut().git_root = "/test".into();
    host_query(
        &mut h,
        "from (from \"orders.json\" | group {status} (take 1))",
    );
    let caption = h.stoat.theme.type_scale(TypeRole::Caption);
    let col = |px| M1.px_cols(px) as i16;
    let runs = [
        ("result has no source records \u{b7} ", MUTED),
        ("Space T c", CHORD),
        (" table", MUTED),
    ];
    let chars: usize = runs.iter().map(|(text, _)| text.chars().count()).sum();
    let mut pen = col(1053) - advance(chars, caption);
    let unsourced = runs.map(|(text, color)| {
        let at = pen;
        pen += advance(text.chars().count(), caption);
        (at, text.to_string(), color)
    });

    assert_eq!(row_words(&h, 31), unsourced);
}

/// The right side of a grouped query's chip row counts its groups in `ui.text`,
/// with the records that reached the `group` muted, then a rule and the tag
/// `derived · read only` in the step chip's colors, as the JsonQueryGroup board
/// sets them.
///
/// The first filter keeps all three orders, and the second the two paid ones,
/// which make one group. The tag's box is 16 px tall with a 4 px radius,
/// reaches 6 px past its words at each end, and ends 10 px inside the Island's
/// right side. It draws ahead of the strip's own chips.
#[test]
fn a_grouped_result_counts_its_groups_and_says_derived() {
    let [two, one] = ["order_id > 0", "status == \"paid\""]
        .map(|kept| hosted_in_pixels(&format!("filter {kept}\ngroup {{status}} (take 1)")));
    let tag = "derived \u{b7} read only";
    let caption = two.stoat.theme.type_scale(TypeRole::Caption);
    let right = M1.px_cols(u32::from(focused_area(&two).width) * 9 + 1 - 10) as i16;
    let width = advance(tag.chars().count(), caption) + 2 * M1.cols(6) as i16;

    let end = |h: &TestHarness| {
        let words: Vec<(String, [u8; 3])> = row_words(h, 49)
            .into_iter()
            .map(|(_, text, color)| (text, color))
            .collect();
        (words[words.len() - 4..].to_vec(), bars_in(h, 45..71)[0])
    };
    let expected = |count, words| {
        (
            inked(&[
                (count, COUNT_INK),
                (words, MUTED),
                ("\u{2502}", GAP_RULE),
                (tag, STEP_CHIP[1]),
            ]),
            (50, 16, right - width, width as u16, STEP_CHIP[0], 4, 0),
        )
    };

    assert_eq!(
        [&two, &one].map(end),
        [
            expected("2", " groups from 3 records"),
            expected("1", " group from 2 records"),
        ],
    );
}

/// A terminal that draws no pixel rows draws a hosted query's lines a row
/// each, its corner label ending a cell inside the first, and its chip strip
/// on the row under them, its words ending a cell inside it with no hint
/// before them. The text follows with no pad row between.
#[test]
fn a_cell_terminal_draws_the_query_rows_and_one_chip_row() {
    let h = hosted_in_cells(120, "filter status == \"paid\"\nsort {-total}");
    let editor = focused_editor(&h);
    let width = focused_area(&h).width;

    assert_eq!(
        (
            pane_rows(&h, 4),
            (editor.head_px, editor.head_rows),
            editor.text_rect.map(|text| text.y),
        ),
        (
            vec![
                ends_row(width, "  1  filter status == \"paid\"", RAW_CORNER),
                "  2  sort {-total}".to_string(),
                ends_row(width, CELL_CHIPS, CELL_END),
                "  1   [   array \u{b7} 2 shown of 3 \u{b7} sorted by total \u{2193}".to_string(),
            ],
            (0, 3),
            Some(focused_area(&h).y + 3),
        ),
    );
}

/// The head over a drill says in its corner which record of the result it opened.
/// Two records of one group drill into the same query, so the label alone tells
/// the second head from the first. No frame shows the pane without the focus in
/// between, since the loop paints once for all the keys that wait.
#[test]
fn a_drilled_head_reads_the_record_it_opened() {
    let mut h = hosted_in_cells(160, "group {customer.tier} (select {order_id})");
    let result = h.stoat.active_workspace().panes.focus();
    let heads = [0, 1].map(|down| {
        h.stoat.active_workspace_mut().panes.set_focus(result);
        for _ in 0..down {
            action_handlers::dispatch(&mut h.stoat, &MoveDown);
        }
        action_handlers::dispatch(&mut h.stoat, &DrillIntoRecords);
        h.settle();
        h.advance_clock(TABLE_RUN_DEBOUNCE);
        h.snapshot();
        pane_rows(&h, 1).swap_remove(0)
    });

    let width = focused_area(&h).width;
    assert_eq!(
        heads,
        ["drilled from group 1", "drilled from group 2"].map(|label| ends_row(
            width,
            &format!("  1  {GOLD_FILTER}"),
            label
        )),
    );
}

/// Without pixel rows the `preview` chip of a chip row over a `set`'s preview
/// stands on the set chip's ground a cell past its word at each end, before
/// the count of the writes and the keys that apply and discard them.
/// The set chip does not fit before them, so `+1` stands for it.
#[test]
fn a_cell_chip_row_grounds_the_preview_chip() {
    let h = hosted_in_cells(120, SHIPPED);
    let width = focused_area(&h).width;
    let row = focused_area(&h).y + 1;
    let words =
        " preview  2 records \u{b7} 2 edits \u{2502} Enter apply as one undo \u{b7} Esc discard";
    let chip = focused_area(&h).right() - 1 - words.chars().count() as u16;
    let buf = h.rendered_buffer();
    let set = Color::Rgb(SET_CHIP[0][0], SET_CHIP[0][1], SET_CHIP[0][2]);

    assert_eq!(
        (
            pane_rows(&h, 2)[1].clone(),
            (chip - 1..chip + 10)
                .map(|x| buf[(x, row)].bg == set)
                .collect::<Vec<_>>(),
        ),
        (
            ends_row(width, " filter  status == \"paid\" \u{d7}  +1", words),
            [vec![false], vec![true; 9], vec![false]].concat(),
        ),
    );
}

/// The right side of a drilled pane's chip row counts the source records in
/// `ui.text` and says muted that they take edits. After a rule stands the key that
/// goes back to the result, in the hint color, as the JsonQueryGroup board sets it.
#[test]
fn a_drilled_pane_counts_its_records_and_names_the_way_back() {
    let mut h = hosted_in_pixels_of(240, GROUPED);
    drill(&mut h);

    // The result's chip row stands as far down, left of the drilled pane.
    let drilled = row_words(&h, 31).into_iter().filter(|&(col, ..)| col >= 0);
    let past_the_chip = drilled.skip(2).map(|(_, text, color)| (text, color));
    assert_eq!(
        past_the_chip.collect::<Vec<_>>(),
        inked(&[
            ("2", COUNT_INK),
            (" records \u{b7} editable", MUTED),
            ("\u{2502}", GAP_RULE),
            ("Backspace", CHORD),
            (" back to groups", MUTED),
        ]),
    );
}

/// The way back is worded by the step that made the result, and it stands over the
/// rows of whatever came before that step. A file that takes no save reads as read
/// only, and records that share a line get no word on it.
#[test]
fn a_drill_words_its_way_back_by_the_step_that_made_the_result() {
    let one_line = r#"[{"status": "paid"}, {"status": "void"}, {"status": "paid"}]"#;
    let [orders, items, one_line] =
        [ORDERS_JSON, ITEMS_JSON, one_line].map(|text| ("orders.json", text.as_bytes()));
    let packed = test_harness::gzip(ORDERS_JSON.as_bytes());
    let packed = ("orders.json.gz", &packed[..]);
    let joined =
        "join one:true t = \"tiers.json\" (customer.tier == t.tier)\ngroup {status} (take 1)";

    let ends = [
        (orders, "group {order_id} (take 1)"),
        (orders, "distinct {customer.tier}"),
        (orders, "aggregate {orders = count this}"),
        (items, "at items\ngroup {sku} (take 1)"),
        (items, "flatten items\ngroup {customer.tier} (take 1)"),
        (orders, joined),
        (one_line, "group {status} (take 1)"),
        (packed, GROUPED),
    ]
    .map(|((name, bytes), query)| {
        let mut h = in_pixels(240, name, bytes);
        h.stoat.stoatty = false;
        h.stoat.active_workspace_mut().git_root = "/test".into();
        h.write_file("tiers.json", r#"[{"tier": "gold"}]"#);
        host_query(&mut h, query);
        h.type_keys("Tab");
        drill(&mut h);
        chip_row_end(&h)
    });

    assert_eq!(
        ends,
        [
            "1 record \u{b7} editable \u{2502} Backspace back to groups",
            "2 records \u{b7} editable \u{2502} Backspace back to records",
            "3 records \u{b7} editable \u{2502} Backspace back to the result",
            "1 record \u{b7} editable \u{2502} Backspace back to groups",
            "3 records \u{b7} editable \u{2502} Backspace back to groups",
            "2 records \u{b7} editable \u{2502} Backspace back to groups",
            "2 records \u{b7} editable \u{2502} Backspace back to groups",
            "2 records \u{b7} read only \u{2502} Backspace back to groups",
        ],
    );
}

/// A query typed over the source records reads as it does over any file. A `set`
/// and an `into` end in the keys of their previews, and a step that regroups the
/// records in the tag of a result.
#[test]
fn a_drilled_query_that_writes_or_regroups_gives_no_way_back() {
    let mut h = hosted_in_cells(240, GROUPED);
    drill(&mut h);
    let ends = [
        "set many:true {status = \"shipped\"}",
        "into \"gold.json\"",
        "distinct {status}",
    ]
    .map(|step| {
        host_query(&mut h, &format!("{GOLD_FILTER}\n{step}"));
        h.type_keys("Tab");
        chip_row_end(&h)
    });

    assert_eq!(
        ends,
        [
            "2 records \u{b7} 2 edits \u{2502} Enter apply as one undo \u{b7} Esc discard",
            "2 records \u{2502} Enter write \u{b7} Esc discard",
            "derived \u{b7} read only",
        ],
    );
}

/// The right side of a hosted chip row counts the list items that a filter found
/// inside the records after the records it kept, an item once however many of
/// its values the filter tested. For a filter that found values with a `**` it
/// gives the levels they stand at instead, and closes with no words but those
/// over records that share a line.
#[test]
fn a_chip_row_counts_the_items_and_the_depth_a_filter_found() {
    let nested = "[\n  {\"k\": \"a\", \"b\": {\"k\": \"a\"}}\n]";
    let one_line = "[{\"k\": \"a\"}, {\"k\": \"b\"}]";
    for (text, query, chip, words) in [
        (
            ORDERS_JSON,
            "filter any items (i -> i.qty >= 2)",
            "any items (qty \u{2265} 2)",
            "3 of 3 records \u{b7} 3 items matched \u{2502} view only",
        ),
        (
            ORDERS_JSON,
            "filter any items (i -> i.qty >= 3)",
            "any items (qty \u{2265} 3)",
            "1 of 3 records \u{b7} 1 item matched \u{2502} view only",
        ),
        (
            ORDERS_JSON,
            "filter any items (i -> i.qty > 1 && i.sku == \"mug\")",
            "any items (qty > 1 && sku == \"mug\")",
            "1 of 3 records \u{b7} 1 item matched \u{2502} view only",
        ),
        (
            ORDERS_JSON,
            "filter has **.sku \"lamp\"",
            "has **.sku \"lamp\"",
            "1 of 3 \u{b7} matches at @depth 3",
        ),
        (
            nested,
            "filter has **.k \"a\"",
            "has **.k \"a\"",
            "1 of 1 \u{b7} matches at @depth 1..2",
        ),
        (
            one_line,
            "filter has **.k \"a\"",
            "has **.k \"a\"",
            "1 of 2 \u{b7} matches at @depth 1 \u{2502} records share a line \u{b7} Space T f formats \
             the file",
        ),
    ] {
        let h = hosted_text_in_cells(120, text, query);
        let opening = format!(" filter  {chip} \u{d7}");

        assert_eq!(
            pane_rows(&h, 2).swap_remove(1),
            ends_row(focused_area(&h).width, &opening, words),
            "{query}"
        );
    }
}

/// A run whose records share a line of the file leaves the text whole, so the
/// right side of its chip row shows the chord that formats the file in place
/// of `view only`.
#[test]
fn a_chip_row_over_shared_lines_shows_the_format_chord() {
    let one_line = r#"[{"status": "paid"}, {"status": "void"}, {"status": "paid"}]"#;
    let h = hosted_text_in_cells(120, one_line, PAID);
    let shared = "2 of 3 records \u{2502} records share a line \u{b7} Space T f formats the file";

    assert_eq!(
        pane_rows(&h, 2).swap_remove(1),
        ends_row(
            focused_area(&h).width,
            " filter  status == \"paid\" \u{d7}",
            shared
        ),
    );
}

/// A cell terminal's hosted chip that would reach the words ending its chip
/// row gives way, with every chip after it, to a count of how many are left
/// off.
///
/// The pane is 63 cells, so the words start at column 36. The sort chip would
/// end at column 45, so `+1` stands where its word would start.
#[test]
fn a_cell_chip_gives_way_to_the_count_of_kept_records() {
    let h = hosted_in_cells(63, "filter status == \"paid\"\nsort {-total}");
    let chips = format!("{:<36}{CELL_END}", " filter  status == \"paid\" \u{d7}  +1");

    assert_eq!(
        (focused_area(&h).width, pane_rows(&h, 4).swap_remove(2)),
        (63, chips),
    );
}

/// A terminal that draws no pixel rows draws a refused query's refusal on a
/// row of its own under the query's lines, four cells in, in
/// `ui.diagnostic.error` over the query's surface. The query's line keeps its
/// error sign. The chip row follows the refusal, still counting the records
/// of the run before it.
///
/// That run read the blank query of the fresh head, which shapes none of the
/// text, so the text follows the chip row whole, its opening line counting
/// the array's objects.
#[test]
fn a_cell_terminal_draws_the_refusal_on_its_own_row() {
    let h = hosted_in_cells(80, UNNAMED);
    let editor = focused_editor(&h);
    let area = focused_area(&h);
    let kept = "3 of 3 records \u{2502} view only";
    let grounds: Vec<_> = {
        let buf = h.rendered_buffer();
        (area.left()..area.right())
            .map(|x| buf[(x, area.y + 1)].bg)
            .collect()
    };
    let [r, g, b] = QUERY_SURFACE;
    let inked: Vec<_> = REFUSAL
        .chars()
        .filter(|&glyph| glyph != ' ')
        .map(|glyph| (glyph, ERROR))
        .collect();

    assert_eq!(
        (
            pane_rows(&h, 4),
            (editor.head_px, editor.head_rows),
            inks(&h, REFUSAL),
            grounds,
        ),
        (
            vec![
                ends_row(area.width, "E 1  filter frob x", RAW_CORNER),
                format!("    {REFUSAL}"),
                ends_row(area.width, " filter  frob x \u{d7}", kept),
                "  1\u{25be}  [   array \u{b7} 3 objects".to_string(),
            ],
            (0, 3),
            inked,
            vec![Color::Rgb(r, g, b); usize::from(area.width)],
        ),
    );
}

/// An unfocused pane's refusal fades toward the surface as the pane's colors
/// do.
#[test]
fn an_unfocused_refusal_fades_with_its_pane() {
    let mut h = hosted_in_pixels(UNNAMED);
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    let area = focused_area(&h);
    h.type_action("SplitDown()");
    h.snapshot();
    let refusal: Vec<_> = runs_in(&h, area, 26)
        .into_iter()
        .map(|(col, _, text, color)| (col, text, color))
        .collect();
    let faded = dim_rgb(DIAGNOSTIC_ERROR, SURFACE, 0.5);

    assert_eq!(
        refusal,
        vec![(M1.px_cols(40) as i16, REFUSAL.to_string(), faded)],
    );
}

/// A cell pane keeps a row for its text under a hosted head, so a refused
/// query, whose head takes a row more than an accepted one's, draws no head in
/// a pane of three rows, and the Structured strip stands there in its place. That holds
/// for a refusal that reads under the chip row too.
#[test]
fn a_refused_cell_head_needs_a_row_more_than_an_accepted_one() {
    let heads = [PAID, UNNAMED, "filter ("].map(|query| {
        let mut h = hosted_in_cells(80, query);
        h.resize(80, 4);
        h.snapshot();
        (focused_area(&h).height, focused_editor(&h).head_rows)
    });

    assert_eq!(heads, [(3, 2), (3, 1), (3, 1)]);
}

/// A refusal longer than its row ends in U+2026, 10 px short of the head's
/// right side in pixels and a cell inside the row's right end in cells.
///
/// The pixel pane is 34 cells, 306 px, so the refusal has the 256 px from
/// 40 px to 296 px, room for 28 of the harness's 9 px chars. The cell pane is
/// 31 cells, so the refusal has the 26 cells from its fifth to its 30th.
#[test]
fn a_long_refusal_ends_short_of_its_row() {
    let px = {
        let h = hosted_in_pixels_of(36, UNNAMED);
        (focused_area(&h).width, row_words(&h, 26))
    };
    let cells = {
        let h = hosted_in_cells(31, UNNAMED);
        (focused_area(&h).width, pane_rows(&h, 2).swap_remove(1))
    };
    let cut = "\u{25cf} E-name \u{b7} `frob` is no fun\u{2026}";

    assert_eq!(
        (px, cells),
        (
            (
                34,
                vec![(M1.px_cols(40) as i16, cut.to_string(), DIAGNOSTIC_ERROR)]
            ),
            (
                31,
                "    \u{25cf} E-name \u{b7} `frob` is no f\u{2026}".to_string()
            ),
        ),
    );
}

/// A cell terminal's refusal gives a wide char it quotes two cells, and one
/// longer than its row is cut by the cells its chars take.
///
/// The 30-cell pane leaves the refusal 25 cells, which hold the quoted char's
/// two and end in U+2026 a cell inside the row's right end.
#[test]
fn a_cell_refusal_gives_a_wide_char_two_cells() {
    let row = |width| pane_rows(&hosted_in_cells(width, "filter \u{6771}"), 3).swap_remove(2);

    assert_eq!(
        [80, 30].map(row),
        [
            "    \u{25cf} parse 1:8 \u{b7} `\u{6771} ` cannot be read",
            "    \u{25cf} parse 1:8 \u{b7} `\u{6771} ` canno\u{2026}",
        ],
    );
}

/// An `E-multi` refusal draws the `many:true` that ends its message in the
/// query's colors of a field, an operator, and a keyword, then the chord that
/// adds it, as the StructQueryMutate board does. The rest of the row keeps
/// `ui.diagnostic.error`.
///
/// In pixels the runs stand edge to edge from 40 px in, and a cell terminal
/// writes each glyph in its run's color.
#[test]
fn an_e_multi_row_colors_many_true_and_names_the_chord() {
    let [field, operator, keyword] = MANY_INKS;
    let runs = [
        (
            "\u{25cf} E-multi \u{b7} 2 records match \u{b7} narrow the filter or add ",
            DIAGNOSTIC_ERROR,
        ),
        ("many", field),
        (":", operator),
        ("true", keyword),
        (" \u{b7} ", DIAGNOSTIC_ERROR),
        ("Space T a", CHORD),
        (" add it", DIAGNOSTIC_ERROR),
    ];
    let h = hosted_in_pixels(MULTI);
    let placed = edge_to_edge(&h, 40, &runs);
    let inked: Vec<_> = runs
        .iter()
        .flat_map(|&(text, [r, g, b])| {
            text.chars()
                .filter(|&glyph| glyph != ' ')
                .map(move |glyph| (glyph, Color::Rgb(r, g, b)))
        })
        .collect();
    let row: String = runs.iter().map(|(text, _)| *text).collect();

    assert_eq!(
        (row_words(&h, 26), inks(&hosted_in_cells(120, MULTI), &row)),
        (placed, inked),
    );
}

/// A `set` after a `group` reads why it cannot write in a box under the text, a
/// blank row below the text's last line. The box fills its row but for a cell
/// at each side of the pane, and its words start a cell inside it.
///
/// The head keeps no row for the refusal, so its chip row is its third.
#[test]
fn a_set_after_a_group_reads_its_refusal_in_a_box() {
    let h = refused_set_in_cells(24);
    let editor = focused_editor(&h);
    let width = focused_area(&h).width;
    let words: String = GROUPED_NOTE.iter().map(|(text, _)| *text).collect();
    let chips = ends_row(
        width - 1,
        "  group tier \u{b7} count \u{d7}   set {orders = 0} \u{d7}",
        "2 groups from 3 records \u{2502}  derived \u{b7} read only",
    );

    assert_eq!(
        (
            (editor.head_rows, editor.foot_rows),
            pane_rows(&h, 3).split_off(2),
            under_text(&h),
            inks(&h, &words),
            note_grounds(&h, text_rows_end(&h) + 1),
        ),
        (
            (3, 2),
            vec![chips],
            vec![String::new(), format!("  {words}")],
            glyphs(&GROUPED_NOTE.map(|(text, [r, g, b])| (text, Color::Rgb(r, g, b)))),
            format!("b{}b", "n".repeat(usize::from(width) - 2)),
        ),
    );
}

/// A pane keeps three rows of text over the box, so a pane too low for both
/// reads the refusal on a row under the query's lines, with its chip row
/// after it.
///
/// The head takes three rows without the refusal's and the box takes two, so
/// a pane of eight rows is the lowest with room for the box.
#[test]
fn a_pane_too_short_for_the_box_keeps_the_refusal_row() {
    let [low, high] = [8, 9].map(refused_set_in_cells);
    let kept = |h: &TestHarness| {
        let editor = focused_editor(h);
        (
            focused_area(h).height,
            editor.head_rows,
            editor.foot_rows,
            pane_rows(h, editor.head_rows).split_off(2),
        )
    };
    let chips = pane_rows(&high, 3).swap_remove(2);
    let row = "    \u{25cf} E-provenance \u{b7} `set` follows `group`, which leaves rows with no \
               single origin to write to";

    assert_eq!(
        [&low, &high].map(kept),
        [
            (7, 4, 0, vec![row.to_string(), chips.clone()]),
            (8, 3, 2, vec![chips]),
        ],
    );
}

/// The box stands at the foot of a pane that its text is too long for. It
/// follows the text's last line in a view that starts further down than one
/// the text fills, as a jump near the text's end leaves it.
///
/// No run of the query gave a result to show, so the text is the file's.
#[test]
fn a_refusal_box_follows_the_end_of_a_long_text() {
    let mut h = hosted_in_cells(120, GROUPED_SET);
    let foot = pane_rows(&h, 11).split_off(9);
    app::focused_editor_mut(&mut h.stoat)
        .expect("a focused editor")
        .scroll_row = 5;
    h.snapshot();
    let words: String = GROUPED_NOTE.iter().map(|(text, _)| *text).collect();
    let boxed = vec![String::new(), format!("  {words}")];

    assert_eq!([foot, under_text(&h)], [boxed.clone(), boxed]);
}

/// The box ends a cell before the minimap strip of its pane, since the strip
/// maps the lines that a fold hides too and so runs on past the text's last
/// row. Its words wrap there.
///
/// A pane too low for the wrapped box reads the refusal on a row, though the
/// box on one line would leave it three rows of text.
#[test]
fn a_refusal_box_ends_before_the_minimap_strip() {
    let mut h = refused_set_in_cells(24);
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    h.resize(114, 24);
    h.snapshot();
    let boxed = (under_text(&h), note_grounds(&h, text_rows_end(&h) + 2));
    h.resize(114, 9);
    h.snapshot();
    let editor = focused_editor(&h);

    let lines = [
        "",
        "  \u{25cf} E-provenance on set after group: groups have no single origin. Drill in first \
         (\u{21b5}), then edit the",
        "  records.",
    ];
    assert_eq!(
        (boxed, (editor.head_rows, editor.foot_rows)),
        (
            (
                lines.map(str::to_string).to_vec(),
                format!("b{}{}", "n".repeat(105), "b".repeat(8)),
            ),
            (4, 0),
        ),
    );
}

/// The box stands while the reader types past the run that it reads.
#[test]
fn a_refusal_box_stands_while_its_step_is_typed() {
    let mut h = refused_set_in_cells(24);
    let refused = (under_text(&h), focused_editor(&h).foot_rows);
    {
        let ws = h.stoat.active_workspace();
        let table = &ws.tables[table::query_table_id(ws).expect("a hosted query")];
        let query = ws.buffers.get(table.query_buffer).expect("the query");
        let mut query = query.write().expect("poisoned");
        let brace = query.rope().len() - 1;
        query.edit(brace..brace, "0");
    }
    h.settle();
    h.snapshot();

    assert_eq!(
        (
            hosted_text(&h),
            (under_text(&h), focused_editor(&h).foot_rows)
        ),
        (GROUPED_SET.replace("= 0", "= 00"), refused),
    );
}

/// The pixel box hangs 12 px under the text's last line, 8 px inside both sides
/// of the pane. Its words start 10 px in and 8 px down from its corner, and it
/// ends 8 px under their one line.
///
/// The box hides the text that scrolls under it, so it is an occluding bar.
#[test]
fn a_refusal_box_stands_under_the_last_record() {
    let h = hosted_in_pixels(GROUPED_SET);
    let area = focused_area(&h);
    let editor = focused_editor(&h);
    let text = i32::from(editor.head_px) + ORDERS_JSON.lines().count() as i32 * 18;
    let right = i32::from(area.width) * 9 - 8;

    assert_eq!(
        (
            (editor.head_px, editor.foot_rows),
            covers_in(&h, area, QUERY_SURFACE),
            row_words(&h, text + 20),
        ),
        (
            (76, 3),
            vec![([0, 0], 6, [8, text + 12, right, text + 46])],
            edge_to_edge(&h, 18, &GROUPED_NOTE),
        ),
    );
}

/// The words of a pixel box wrap at its width, over lines 18 px apart. In an
/// unfocused pane the box and its words fade toward the surface as the pane's
/// colors do.
///
/// The harness draws a char 9 px wide, so the 64 chars of the first line and
/// the 18 px at each side of them fill a pane of 68 cells.
#[test]
fn an_unfocused_refusal_box_wraps_and_fades_with_its_pane() {
    let mut h = hosted_in_pixels_of(70, GROUPED_SET);
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    h.resize(70, 48);
    let area = focused_area(&h);
    h.type_action("SplitDown()");
    h.snapshot();
    let faded = |color| dim_rgb(color, SURFACE, 0.5);
    let boxes = covers_in(&h, area, faded(QUERY_SURFACE));
    let [(_, _, [_, top, _, bottom])] = boxes[..] else {
        panic!("one box, not {boxes:?}");
    };
    let lines = [top + 8, top + 26].map(|top| {
        let runs = runs_in(&h, area, top).into_iter();
        runs.map(|(_, _, text, color)| (text, color))
            .unzip::<_, _, String, Vec<_>>()
    });

    let first = "\u{25cf} E-provenance on set after group: groups have no single origin.";
    let second = "Drill in first (\u{21b5}), then edit the records.";
    let colors = GROUPED_NOTE.map(|(_, color)| faded(color)).to_vec();
    assert_eq!(
        (area.width, bottom - top, lines),
        (
            68,
            52,
            [
                (first.to_string(), colors),
                (second.to_string(), vec![faded(BOX_INK)]),
            ],
        ),
    );
}

/// Hosts `query` over `h`'s focused file, in a workspace rooted at the file's folder,
/// where a `paid.json` exists.
fn host_over_a_target(h: &mut TestHarness, query: &str) {
    h.stoat.active_workspace_mut().git_root = "/test".into();
    h.write_file("paid.json", "[]\n");
    host_query(h, query);
}

/// [`host_over_a_target`] over [`ORDERS_JSON`] in a window 170 by `rows` cells, shown as
/// [`shown`] shows a file.
fn over_a_target_in_cells(rows: u16, query: &str) -> TestHarness {
    let mut h = shown("orders.json", ORDERS_JSON);
    h.resize(170, rows);
    host_over_a_target(&mut h, query);
    h
}

/// The rows under the text of a cell terminal's pane over the words of [`MODE_NOTE`], as
/// [`under_text`] reads them.
fn mode_box() -> Vec<String> {
    let words: String = MODE_NOTE.iter().map(|(text, _)| *text).collect();
    vec![String::new(), format!("  {words}")]
}

/// An `into` a file that exists keeps its preview, whose four lines stand under the head.
/// The box that says what the target needs stands under them as the box of a refused edit
/// does, and the head keeps no row for the refusal.
#[test]
fn an_existing_target_reads_its_need_of_a_mode_in_a_box() {
    let mut h = in_pixels(200, "orders.json", ORDERS_JSON.as_bytes());
    host_over_a_target(&mut h, PAID_OUT);
    let area = focused_area(&h);
    let right = i32::from(area.width) * 9 - 8;
    let text = 94 + 4 * 18;

    assert_eq!(
        (
            focused_editor(&h).head_px,
            covers_in(&h, area, QUERY_SURFACE),
            row_words(&h, text + 20),
        ),
        (
            94,
            vec![([0, 0], 6, [8, text + 12, right, text + 46])],
            edge_to_edge(&h, 18, &MODE_NOTE),
        ),
    );
}

/// The box stands under the preview of an `into` after any step, also after one that
/// shows its result or a table in place of the text on its own.
#[test]
fn the_box_of_a_needed_mode_follows_any_step() {
    let boxed = ["group {status} (take 1)", "flatten items", "at items"].map(|step| {
        let h = over_a_target_in_cells(24, &format!("{step}\ninto \"paid.json\""));
        under_text(&h)
    });

    assert_eq!(boxed, [(); 3].map(|()| mode_box()));
}

/// The box holds still while the next run of the query is out, and so do the preview over
/// it and the head. The first rows of that run take the refusal away, and the box stands
/// until the run ends.
#[test]
fn the_box_of_a_needed_mode_stands_while_a_run_is_out() {
    let mut h = over_a_target_in_cells(24, PAID_OUT);
    let id = table::query_table_id(h.stoat.active_workspace()).expect("a hosted query");
    let read = |h: &TestHarness| {
        let table = &h.stoat.active_workspace().tables[id];
        let rows = pane_rows(h, focused_area(h).height);
        (table.result.running, table.refusal().is_some(), rows)
    };
    let (_, _, rows) = read(&h);
    let boxed = under_text(&h);

    h.hold_blocking();
    host_query(&mut h, PAID_OUT);
    let out = read(&h);
    let table = &mut h.stoat.active_workspace_mut().tables[id];
    table.result.diagnostics.clear();
    h.snapshot();
    let sending = read(&h);
    h.run_held_blocking();
    h.settle();
    h.snapshot();

    assert_eq!(boxed, mode_box());
    assert_eq!(
        [out, sending, read(&h)],
        [
            (true, true, rows.clone()),
            (true, false, rows.clone()),
            (false, true, rows),
        ],
    );
}

/// A pane with no room for the box under three rows of the preview reads the refusal on a
/// row under the query's lines, which ends in the chip that adds the mode. The head takes four
/// rows without that row, and the box two.
#[test]
fn a_pane_too_short_for_the_box_of_a_mode_keeps_the_refusal_row() {
    let words: String = MODE_NOTE.iter().map(|(text, _)| *text).collect();
    let read = [9, 10].map(|rows| {
        let h = over_a_target_in_cells(rows, PAID_OUT);
        let editor = focused_editor(&h);
        let note = pane_rows(&h, 4).swap_remove(3);
        (
            focused_area(&h).height,
            [editor.head_rows, editor.foot_rows],
            note.strip_prefix("    \u{25cf} E-arg \u{b7} ")
                .map(str::to_string),
        )
    });

    let row = format!("{words}   Space T a add mode:replace");
    assert_eq!(read, [(8, [5, 0], Some(row)), (9, [4, 2], None)]);
}

/// A blank query that gives the keys back to the text draws no head, and the
/// Structured strip stands over the text in its place, as it does over a file
/// that never hosted a query.
#[test]
fn a_blank_unfocused_query_shows_the_strip() {
    let fresh = in_pixels(120, "orders.json", ORDERS_JSON.as_bytes());
    let mut h = in_pixels(120, "orders.json", ORDERS_JSON.as_bytes());
    h.type_keys("space T q Escape");
    h.snapshot();
    let area = focused_area(&h);
    let editor = focused_editor(&h);

    assert_eq!(
        (
            (editor.head_px, editor.head_rows),
            strip_runs(&h, area)[..5].to_vec(),
            strip_runs(&h, area),
        ),
        ((27, 2), left_runs(), strip_runs(&fresh, area)),
    );
}

/// A caret move in a hosted query repaints its pane, though the text's editor
/// holds still, so the frame shows what a fresh paint of the pane would.
#[test]
fn a_caret_move_in_a_hosted_query_repaints_its_head() {
    let mut h = in_pixels(120, "orders.json", ORDERS_JSON.as_bytes());
    h.type_keys("space T q i");
    h.type_text(PAID);
    h.type_keys("Escape");
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.settle();
    let frame = |h: &mut TestHarness| (h.stoat.render(), h.stoat.surface.apc_scene.all_bytes());
    frame(&mut h);
    let steady = frame(&mut h);
    h.type_keys("h");
    let moved = frame(&mut h);
    h.stoat.surface.pane_cache.clear();
    let repainted = frame(&mut h);

    assert_ne!(steady.1, repainted.1, "the move draws the caret elsewhere");
    assert_eq!(moved, repainted, "the moved frame matches a fresh paint");
}

/// A refusal that lands after the query's text moved past its run marks no
/// text, yet it repaints the head, so the frame shows what a fresh paint of
/// the pane would, the refusal's block included.
#[test]
fn a_refusal_landing_under_newer_text_repaints_the_head() {
    let mut h = in_pixels(120, "orders.json", ORDERS_JSON.as_bytes());
    h.type_keys("space T q i");
    h.type_text("filter (");
    h.hold_blocking();
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.type_text(" x");
    let frame = |h: &mut TestHarness| (h.stoat.render(), h.stoat.surface.apc_scene.all_bytes());
    frame(&mut h);
    frame(&mut h);
    h.run_held_blocking();
    h.settle();
    let landed = frame(&mut h);
    let head = focused_editor(&h).head_px;
    h.stoat.surface.pane_cache.clear();
    let repainted = frame(&mut h);

    assert_eq!(head, 90, "the landed head keeps the refusal's block");
    assert_eq!(landed, repainted, "the landed frame matches a fresh paint");
}

/// A head whose run's records come to share a line repaints with the words
/// that say so, though the run's counts hold still, so the frame shows what a
/// fresh paint of the pane would.
#[test]
fn records_coming_to_share_a_line_repaint_the_head() {
    let mut h = in_pixels(120, "orders.json", ORDERS_JSON.as_bytes());
    host_query(&mut h, PAID);
    let frame = |h: &mut TestHarness| (h.stoat.render(), h.stoat.surface.apc_scene.all_bytes());
    frame(&mut h);
    let steady = frame(&mut h);
    {
        let ws = h.stoat.active_workspace_mut();
        let id = table::query_table_id(ws).expect("a hosted query");
        ws.tables[id].flat = true;
    }
    let flat = frame(&mut h);
    h.stoat.surface.pane_cache.clear();
    let repainted = frame(&mut h);

    assert_ne!(steady.1, repainted.1, "the flat head draws other words");
    assert_eq!(flat, repainted, "the flat frame matches a fresh paint");
}

/// A value that a hosted filter tests stands on the tested ground in its
/// cells, as the first paid order's status does. The rest of its row keeps
/// the editor surface.
#[test]
fn a_tested_value_stands_on_the_amber_ground() {
    let h = hosted_in_cells(120, PAID);
    let text = focused_editor(&h)
        .text_rect
        .expect("the editor painted its text");
    let width = usize::from(focused_area(&h).right() - text.x);
    let paid = 32..38;
    let row: String = (0..width)
        .map(|col| if paid.contains(&col) { 't' } else { 'b' })
        .collect();

    assert_eq!(grounds(&h, text.y + 1), row);
}

/// A found value that a fold hides takes no cell of the tested ground, whether
/// the reader folded its record or its list opened with the tail folded. A
/// found value in view keeps its cells, as the last paid order's status does.
#[test]
fn a_found_value_under_a_fold_grounds_no_cell() {
    let tested = |h: &TestHarness| -> usize {
        let text = focused_editor(h)
            .text_rect
            .expect("the editor painted its text");
        (text.y..text.bottom())
            .map(|y| grounds(h, y).matches('t').count())
            .sum()
    };
    let mut orders = hosted_in_cells(120, PAID);
    let open = tested(&orders);
    put_cursor(&mut orders, orders_offset("10241"));
    orders.type_keys("z a");
    orders.snapshot();

    let items: Vec<String> = (1..=250).map(|n| format!("  {n}")).collect();
    let text = format!("[\n{{\"items\": [\n{}\n]}}\n]\n", items.join(",\n"));
    let [shown, under_tail] = [2, 230].map(|item| {
        let query = format!("filter any items (i -> i == {item})");
        tested(&hosted_text_in_cells(120, &text, &query))
    });

    assert_eq!([open, tested(&orders), shown, under_tail], [12, 6, 1, 0]);
}

/// Under a terminal that draws pixels the ground of a tested value rounds at
/// the board's 2 px, one px off each corner, whether the query or its text has
/// the keys. The corners show the color around the value, which on the
/// cursor's line is the data fill, in a scrolled view too, and fade with the
/// pane under a modal.
#[test]
fn a_tested_ground_rounds_its_corners() {
    let mut h = in_pixels(120, "orders.json", ORDERS_JSON.as_bytes());
    host_query(&mut h, PAID);
    let under_query = corner_bars(&h, 76);
    h.type_keys("Tab");
    h.snapshot();
    let resting = corner_bars(&h, 76);

    put_cursor(&mut h, orders_offset("10241"));
    h.snapshot();
    let on_line = corner_bars(&h, 76);
    app::focused_editor_mut(&mut h.stoat)
        .expect("a focused editor")
        .scroll_row = 1;
    h.snapshot();
    let scrolled = corner_bars(&h, 58);

    h.stoat.settings.ui_modal_dim = Some(0.5);
    h.stoat.settings.ui_modal_scrim = Some(0.0);
    action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
    h.snapshot();
    let faded = corner_bars(&h, 58);

    let paid = |color| [(0, 624), (17, 624), (0, 718), (17, 718)].map(|(y, x)| (y, x, 2, color));
    let faded_fill = dim_rgb(DATA_CURSOR_FILL, SURFACE, 0.5);
    assert_eq!(
        [under_query, resting, on_line, scrolled, faded],
        [
            paid(SURFACE),
            paid(SURFACE),
            paid(DATA_CURSOR_FILL),
            paid(DATA_CURSOR_FILL),
            paid(faded_fill),
        ],
    );
}

/// A selection over a tested value washes its ground whole, and the Value Menu
/// open on it lays the picked ground over it, so neither shows a corner.
#[test]
fn a_covered_tested_ground_draws_no_corner() {
    let mut selected = hosted_in_pixels(PAID);
    put_cursor(&mut selected, orders_offset("\"paid\""));
    selected.type_keys("x");
    selected.snapshot();
    let mut picked = hosted_in_pixels(PAID);
    open_value_menu(&mut picked, orders_offset("\"paid\""));

    assert_eq!(
        [&selected, &picked].map(|h| corner_bars(h, 76)),
        [vec![], vec![]]
    );
}

/// A pooled page rounds a tested value's ground as the live grid does, over
/// the indent guide of its row.
#[test]
fn a_pooled_page_rounds_a_tested_ground() {
    let mut h = hosted_in_pixels(PAID);
    let (tx, mut rx) = mpsc::unbounded_channel();
    h.stoat.set_apc_tx(tx);
    let gutter = text_origin(&h)[0] - focused_area(&h).x as i16 * 16;
    apc_emit::emit_smooth_scroll(&mut h.stoat);
    h.settle();
    let page = unbatched(first_page(drain_apc(&mut rx), focused_pool(&h)));

    let corners = [(512, 0), (512, 15), (606, 0), (606, 15)].map(|(x, y)| {
        let bar = BarCommand {
            x,
            y,
            width: 2,
            height: 1,
            color: SURFACE,
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        };
        ([0, 0], Command::Bar(bar))
    });
    assert_eq!(
        bars_at(page, [gutter, 16]),
        [guides([0, 0], &[0]), corners.to_vec()].concat(),
    );
}

/// A pooled page fills the cursor's line on each side of a tested value, whose
/// ground a bar would hide, in its whole fill and in the decorations-only
/// batch that a step to the next kept record sends.
///
/// The view rests between two rows, where the composite reads the pages, so
/// the step sends its batch without a move.
#[test]
fn a_pooled_page_fills_the_cursor_line_around_a_tested_ground() {
    let mut h = hosted_in_pixels(PAID);
    let (tx, mut rx) = mpsc::unbounded_channel();
    h.stoat.set_apc_tx(tx);
    let right = focused_area(&h).width * 16;
    let fills = |needle: &str| {
        put_cursor(&mut h, orders_offset(needle));
        app::focused_editor_mut(&mut h.stoat)
            .expect("a focused editor")
            .scroll_frac = 0.5;
        apc_emit::emit_smooth_scroll(&mut h.stoat);
        h.settle();

        let commands = drain_apc(&mut rx);
        let whole = commands
            .iter()
            .any(|command| matches!(command, Command::Fill(_)));
        let bars: Vec<_> = unbatched(commands)
            .into_iter()
            .filter_map(|command| match command {
                Command::Bar(bar) if (bar.color, bar.height) == (DATA_CURSOR_FILL, 16) => {
                    Some((bar.x, bar.y, bar.width))
                },
                _ => None,
            })
            .collect();
        (whole, bars)
    };

    let around = |y| vec![(0, y, 624), (720, y, right - 720)];
    assert_eq!(
        ["10241", "10242"].map(fills),
        [(true, around(16)), (false, around(64))],
    );
}

/// The note of a value that a hosted filter found inside a list draws as the
/// JsonQueryNested board draws it, one italic caption run in the filter chip's
/// ink, 24 px past the line.
#[test]
fn a_hit_note_draws_in_the_filter_ink() {
    let h = hosted_in_pixels_of(160, "filter any items (i -> i.qty >= 3)");
    let [x, y] = text_origin(&h);
    let note = "items[1] \u{b7} qty 4 \u{2265} 3";

    assert_eq!(
        marks_at(
            decode_stream(&h.stoat.surface.apc_scene.all_bytes()),
            [x, y + 3 * 16]
        ),
        [([0, -14], note_run(91 * 16 + NOTE_GAP, note, FILTER_CHIP[1]))],
    );
}

/// Each record of a result ends in its count of source records as the
/// JsonQueryGroup board draws it, one italic caption run 24 px past the line.
/// The cursor's row draws the words in the chord color, and any other row draws
/// the bare count in the note color.
#[test]
fn a_result_counts_its_source_records_in_two_colors() {
    let h = hosted_in_pixels(GROUPED);
    let [x, y] = text_origin(&h);
    let scene = decode_stream(&h.stoat.surface.apc_scene.all_bytes());
    let runs = [1, 2].map(|row| {
        let mut marks = marks_at(scene.clone(), [x, y + row * 16]);
        marks.retain(|(_, command)| matches!(command, Command::TextRun(_)));
        marks
    });

    let note = |line: &str, text, color| {
        let col = line.len() as i16 * 16 + NOTE_GAP;
        vec![([0, -14], note_run(col, text, color))]
    };
    assert_eq!(
        runs,
        [
            note(
                r#"  { "tier": "gold", "orders": 2 },"#,
                "\u{21b5} 2 source records",
                CHORD
            ),
            note(r#"  { "tier": "silver", "orders": 1 }"#, "\u{21b5} 1", NOTE),
        ],
    );
}

/// A pooled page of a result fills again when a run counts other source records
/// behind the same text.
///
/// The pages go out with the view resting between two rows, where the composite
/// reads them.
#[test]
fn a_pooled_page_counts_the_source_records_of_the_last_run() {
    let mut h = hosted_in_pixels("distinct {status}");
    let (tx, mut rx) = mpsc::unbounded_channel();
    h.stoat.set_apc_tx(tx);
    app::focused_editor_mut(&mut h.stoat)
        .expect("a focused editor")
        .scroll_frac = 0.5;
    let mut paged = |h: &mut TestHarness| {
        apc_emit::emit_smooth_scroll(&mut h.stoat);
        h.settle();
        let page = first_page(drain_apc(&mut rx), focused_pool(h));
        let notes = unbatched(page)
            .into_iter()
            .filter_map(|command| match command {
                Command::TextRun(run) if run.text.starts_with('\u{21b5}') => Some(run.text),
                _ => None,
            });
        notes.collect::<Vec<_>>()
    };

    let counted = paged(&mut h);
    {
        let ws = h.stoat.active_workspace();
        let table = &ws.tables[table::query_table_id(ws).expect("a hosted query")];
        let file = table.source.buffer().expect("the file's buffer");
        let file = ws.buffers.get(file).expect("the file");
        let last = ORDERS_JSON.rfind("paid").expect("the last status");
        file.write()
            .expect("poisoned")
            .edit(last..last + 4, "refunded");
    }
    h.settle();
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.settle();

    assert_eq!(
        [counted, paged(&mut h)],
        [["\u{21b5} 2", "\u{21b5} 1"], ["\u{21b5} 1", "\u{21b5} 2"]]
            .map(|notes| notes.map(String::from).to_vec()),
    );
}

/// In cells the note of a found value stands three cells past its line on the
/// editor surface, with none of the filter chip's box. The value alone takes
/// the tested ground.
#[test]
fn a_hit_note_keeps_the_editor_surface_in_cells() {
    let h = hosted_in_cells(160, "filter any items (i -> i.qty >= 3)");
    let text = focused_editor(&h)
        .text_rect
        .expect("the editor painted its text");
    let (y, note) = (text.y + 3, text.x + 91 + 3);
    let width = usize::from(focused_area(&h).right() - text.x);
    let ground: String = (0..width)
        .map(|col| if col == 61 { 't' } else { 'b' })
        .collect();
    let buf = h.rendered_buffer();
    let noted: String = (note..focused_area(&h).right())
        .map(|x| buf[(x, y)].symbol())
        .collect();

    assert_eq!(
        (grounds(&h, y), noted.trim_end()),
        (ground, "items[1] \u{b7} qty 4 \u{2265} 3"),
    );
}

/// The value the Value Menu acts on stands on the picked ground in its cells,
/// past the cursor's own cell, and the rest of the cursor's row keeps the data
/// fill. The ground goes as the menu closes.
#[test]
fn the_picked_value_stands_on_the_blue_ground() {
    let mut h = menu_in_cells(120, 24, "\"gold\"");
    let open = cursor_row(&h);
    h.type_keys("Escape");
    h.snapshot();

    assert_eq!([open, cursor_row(&h)], [picked(&h, 5), filled(&h, 'd')]);
}

/// The menu on a value that a `set` previews stands the whole text the value
/// will become on the picked ground, over the written ground.
#[test]
fn a_previewed_value_stands_on_the_picked_ground_whole() {
    let query = "filter order_id == 10241 | set {status = \"on its way\"}";
    let mut h = hosted_in_cells(120, query);
    h.resize(120, 24);
    open_value_menu(&mut h, orders_offset("\"paid\""));

    assert_eq!(cursor_row(&h), picked(&h, 11));
}

/// Each way out of the Value Menu takes the picked ground off its value:
/// Escape, a row's letter, and the query key.
#[test]
fn each_way_out_of_the_menu_takes_the_ground_off_its_value() {
    let picked_cells = |keys: &str| {
        let mut h = menu_in_cells(120, 24, "\"gold\"");
        h.type_keys(keys);
        h.snapshot();
        cursor_row(&h).matches('p').count()
    };

    assert_eq!(
        ["", "Escape", "y", "space T q"].map(picked_cells),
        [5, 0, 0, 0]
    );
}

/// The Value Menu hangs from its value as the StructQueryMenu board draws it,
/// a popout 430 px by 118 px whose left edge meets the value's first cell.
///
/// Its top meets the bottom of the value's row at the board's 94 px, under
/// the 58 px head and the file's first two lines. The top left corner, where
/// the box meets the value, is square. The 48 by 7 cells under the box hold
/// no glyph, since the box's fill covers their backgrounds alone.
#[test]
fn the_value_menu_is_430_by_118_px_under_its_value() {
    let mut h = menu_in_pixels(160, "\"gold\"");
    let (x, y) = cursor_cell(&h);
    let under = grid_rows(&mut h, Rect::new(x, y + 1, 48, 7));

    assert_eq!(
        (menu_boxes(&h), under),
        (
            vec![(
                cursor_left(&h),
                94,
                430,
                118,
                CORNER_TOP_RIGHT | CORNER_BOTTOM_RIGHT | CORNER_BOTTOM_LEFT
            )],
            vec![" ".repeat(48); 7]
        )
    );
}

/// The selected row is a band in `ui.selection` across the popout, 4 px under
/// its top, and Down moves it a row.
///
/// The band takes the 20 sixteenths of an 18 px row nearest the board's
/// 22 px, which [`bars_in`] reads as 23 px.
#[test]
fn the_selected_row_is_22_px_in_the_selection_color() {
    let mut h = menu_in_pixels(160, "\"gold\"");
    let first = selection_bands(&h);
    h.type_keys("Down");
    h.snapshot();

    let left = (cursor_left(&h) / 9 * 16) as i16;
    let band = |top| (top, 23, left, M1.cols(430), SELECTION, 0, 0);
    assert_eq!(
        [first, selection_bands(&h)],
        [vec![band(98)], vec![band(120)]]
    );
}

/// Each row draws its key, its label, and its Kit at the Ui scale, 10 px,
/// 32 px, and 122 px right of the popout's left edge.
///
/// The labels take their clause's chip color, the select its Kit keyword's,
/// and copy path the muted text's. A row's text stands 2 px into its 22 px,
/// which centers an 18 px line there.
#[test]
fn the_rows_draw_key_label_and_kit_at_10_32_and_122_px() {
    let h = menu_in_pixels(160, "\"gold\"");
    let left = (cursor_left(&h) / 9 * 16) as i16;
    let ui = h.stoat.theme.type_scale(TypeRole::Ui);
    let rows = [
        (
            "f",
            "filter ==",
            FILTER_CHIP[1],
            "filter customer.tier == \"gold\"",
        ),
        (
            "F",
            "filter !=",
            FILTER_CHIP[1],
            "filter customer.tier != \"gold\"",
        ),
        ("s", "sort by", SORT_CHIP[1], "sort {customer.tier}"),
        ("k", "select key", KIT_KEYWORD, "select {customer.tier}"),
        ("y", "copy path", MUTED, "$[0].customer.tier"),
    ];
    let runs: Vec<_> = rows
        .into_iter()
        .zip((100..).step_by(22))
        .flat_map(|((key, label, color, kit), top)| {
            [(10, key, CHORD), (32, label, color), (122, kit, NOTE)]
                .map(|(px, text, ink)| (top, left + M1.cols(px) as i16, ui, text.to_string(), ink))
        })
        .collect();

    assert_eq!(menu_runs(&h), runs);
}

/// A terminal that lays out no pixel rows draws the menu as a box 48 columns
/// wide under the value's cell, a row for each entry with its key, its label,
/// and its Kit at cells 1, 4, and 14.
#[test]
fn a_cell_terminal_draws_the_menu_as_a_48_column_box() {
    let mut h = menu_in_cells(160, 24, "\"gold\"");
    let (x, y) = cursor_cell(&h);
    let rule = "\u{2500}".repeat(46);
    let row =
        |key: &str, label: &str, kit: &str| format!("\u{2502}{key}  {label:<10}{kit:<33}\u{2502}");

    assert_eq!(
        grid_rows(&mut h, Rect::new(x, y + 1, 48, 7)),
        [
            format!("\u{250c}{rule}\u{2510}"),
            row("f", "filter ==", "filter customer.tier == \"gold\""),
            row("F", "filter !=", "filter customer.tier != \"gold\""),
            row("s", "sort by", "sort {customer.tier}"),
            row("k", "select key", "select {customer.tier}"),
            row("y", "copy path", "$[0].customer.tier"),
            format!("\u{2514}{rule}\u{2518}"),
        ]
    );
}

/// A Kit wider than its room by the cells its wide chars take ends in U+2026
/// inside the box, each wide char on two cells.
#[test]
fn a_wide_kit_past_its_room_ends_in_an_ellipsis_inside_the_box() {
    let text = format!("[{{\"c\": \"{}\"}}]\n", "\u{6771}".repeat(10));
    let mut h = shown("cities.json", &text);
    h.resize(160, 24);
    open_value_menu(&mut h, text.find("\"\u{6771}").expect("the value"));
    let filter_row = grid_rows(&mut h, Rect::new(0, 0, 160, 24))
        .into_iter()
        .find_map(|row| {
            let at = row.find("\u{2502}f  ")?;
            Some(row[at..].chars().take(48).collect::<String>())
        });

    assert_eq!(
        filter_row,
        Some(format!(
            "\u{2502}f  filter == filter c == \"{}\u{2026} \u{2502}",
            "\u{6771} ".repeat(9)
        )),
    );
}

/// A value too near the foot of the text for the menu to fit under its row
/// hangs the menu over the row, with the bottom left corner square where the
/// box meets the value.
///
/// The second order's tier stands on line 16 of the file, the last text row
/// of a window 22 rows tall. Its risen row starts 58 + 15 * 18 = 328 px down,
/// so the box ends there and starts at 210 px.
#[test]
fn the_menu_flips_above_a_cursor_on_the_last_row() {
    let text = orders(2);
    let mut h = in_pixels(160, "orders.json", text.as_bytes());
    h.resize(160, 22);
    open_value_menu(&mut h, text.rfind("\"gold\"").expect("the second tier"));
    let last = focused_editor(&h)
        .text_rect
        .expect("the editor painted its text")
        .bottom()
        - 1;

    assert_eq!(
        (cursor_cell(&h).1, menu_boxes(&h)),
        (
            last,
            vec![(
                cursor_left(&h),
                210,
                430,
                118,
                CORNER_TOP_LEFT | CORNER_TOP_RIGHT | CORNER_BOTTOM_RIGHT
            )]
        )
    );
}

/// A value that starts above the view hangs its menu from the cursor's cell.
///
/// The second order's customer opens on line 14 of the file and closes on
/// line 17. With the view scrolled to start at line 15, the cursor on the
/// closing brace stands on the third text row, so the box starts under it at
/// 58 + 3 * 18 = 112 px. A container's menu lists two rows in 52 px.
#[test]
fn a_value_that_starts_above_the_view_hangs_the_menu_from_the_cursor() {
    let text = orders(3);
    let mut h = in_pixels(160, "orders.json", text.as_bytes());
    app::focused_editor_mut(&mut h.stoat)
        .expect("a focused editor")
        .scroll_row = 14;
    let (close, _) = text
        .match_indices("    },")
        .nth(1)
        .expect("the second customer's close");
    open_value_menu(&mut h, close + 4);

    assert_eq!(
        menu_boxes(&h),
        [(
            cursor_left(&h),
            112,
            430,
            52,
            CORNER_TOP_RIGHT | CORNER_BOTTOM_RIGHT | CORNER_BOTTOM_LEFT
        )]
    );
}

/// A value too near the pane's right edge for the menu moves the menu left to
/// end on that edge, and a box that meets the value at no corner rounds all
/// four.
#[test]
fn a_menu_past_the_right_edge_shifts_left_and_rounds_every_corner() {
    let h = menu_in_pixels(120, "\"gold\"");
    let right = i32::from(focused_area(&h).width) * 9;

    assert_eq!(menu_boxes(&h), [(right - 430, 94, 430, 118, EVERY_CORNER)]);
}

/// The Value Menu's selected row shows as one more line of the hosted query,
/// its Ghost Line, as the StructQueryMenu board draws it under a query of two
/// lines. Line 3 stands 40 px down, its number at the Small size ending 20 px
/// in, in `ui.text.muted`, and its clause italic from 30 px in
/// `ui.text.disabled`, with a 2 px accent in that color at the line's left.
/// The head grows to the 94 px of three lines.
#[test]
fn the_selected_row_shows_as_an_italic_ghost_line() {
    let h = ghost_in_pixels(TWO_LINES);
    let small = h.stoat.theme.type_scale(TypeRole::Small);
    let editor = focused_editor(&h);

    assert_eq!(
        (
            styled_runs_at(&h, 40),
            bars_in(&h, 40..41),
            (editor.head_px, editor.head_rows),
        ),
        (
            vec![
                (36 - advance(1, small), small, "3".to_string(), MUTED, false),
                (53, FULL_CELL_SCALE, GOLD_FILTER.to_string(), GHOST, true),
            ],
            vec![(40, 18, 0, M1.cols(2), GHOST, 0, 0)],
            (94, 6),
        ),
    );
}

/// Each row of the Value Menu shows its own clause as the Ghost Line while it
/// is selected. `copy path` writes no clause and shows none, so the head of a
/// query of two lines falls back to the 76 px of two lines.
#[test]
fn moving_to_copy_path_drops_the_ghost_line() {
    let mut h = ghost_in_pixels(TWO_LINES);
    let mut shown = vec![];
    for _ in 0..5 {
        let line: Vec<_> = styled_runs_at(&h, 40)
            .into_iter()
            .map(|(_, _, text, ..)| text)
            .collect();
        shown.push((focused_editor(&h).head_px, line));
        h.type_keys("Down");
        h.snapshot();
    }

    let ghost = |clause: &str| (94, vec!["3".to_string(), clause.to_string()]);
    assert_eq!(
        shown,
        [
            ghost(GOLD_FILTER),
            ghost("filter customer.tier != \"gold\""),
            ghost("sort {customer.tier}"),
            ghost("select {customer.tier}"),
            (76, vec![]),
        ],
    );
}

/// The Ghost Line stays out of the query's buffer while the menu is open, and
/// Enter writes its clause into the query as the line it previewed, so the
/// head keeps its three lines.
#[test]
fn the_ghost_line_is_absent_from_the_query_buffer() {
    let mut h = ghost_in_pixels(TWO_LINES);
    let open = (hosted_text(&h), focused_editor(&h).head_px);
    h.type_keys("enter");
    h.snapshot();

    assert_eq!(
        [open, (hosted_text(&h), focused_editor(&h).head_px)],
        [
            (TWO_LINES.to_string(), 94),
            (format!("{TWO_LINES}\n{GOLD_FILTER}"), 94),
        ],
    );
}

/// Over a blank query the Ghost Line takes the place of the query's empty
/// line as line 1, so the head keeps the 58 px of one line, and the query's
/// corner label still ends the head's first line.
#[test]
fn a_blank_query_shows_its_ghost_line_as_line_1() {
    let h = menu_in_pixels(120, "\"gold\"");
    let small = h.stoat.theme.type_scale(TypeRole::Small);
    let editor = focused_editor(&h);
    let corner = (
        1872 - advance(17, small),
        small,
        RAW_CORNER.to_string(),
        CORNER_INK,
        false,
    );

    assert_eq!(
        (styled_runs_at(&h, 4), (editor.head_px, editor.head_rows)),
        (
            vec![
                (36 - advance(1, small), small, "1".to_string(), MUTED, false),
                (53, FULL_CELL_SCALE, GOLD_FILTER.to_string(), GHOST, true),
                corner,
            ],
            (58, 4),
        ),
    );
}

/// A terminal that draws no pixel rows writes a blank query's Ghost Line as
/// line 1, where the query's editor would write its empty line, with the
/// query's corner label ending the row.
#[test]
fn a_cell_head_writes_a_blank_querys_ghost_line_as_line_1() {
    let h = menu_in_cells(120, 24, "\"gold\"");
    let width = focused_area(&h).width;

    assert_eq!(
        pane_rows(&h, 1),
        [ends_row(width, &format!("  1  {GOLD_FILTER}"), RAW_CORNER)],
    );
}

/// A terminal that draws no pixel rows writes the Ghost Line on the row under
/// the query's lines, its number muted where the gutter ends the query's
/// numbers, and its clause italic in `ui.text.disabled` where their text
/// starts. The chip row follows it.
#[test]
fn a_cell_head_writes_the_ghost_line_under_the_query() {
    let mut h = hosted_in_cells(120, TWO_LINES);
    open_value_menu(&mut h, orders_offset("\"gold\""));
    let width = focused_area(&h).width;
    let rgb = |[r, g, b]: [u8; 3]| Color::Rgb(r, g, b);
    let styles: Vec<_> = cells(&h, &format!("3  {GOLD_FILTER}"))
        .iter()
        .map(|cell| (cell.fg, cell.modifier.contains(Modifier::ITALIC)))
        .collect();
    let clause = GOLD_FILTER.chars().filter(|&glyph| glyph != ' ').count();

    assert_eq!(
        (pane_rows(&h, 4), styles),
        (
            vec![
                ends_row(width, "  1  filter status == \"paid\"", RAW_CORNER),
                "  2  sort {-total}".to_string(),
                format!("  3  {GOLD_FILTER}"),
                ends_row(width, CELL_CHIPS, CELL_END),
            ],
            [vec![(rgb(MUTED), false)], vec![(rgb(GHOST), true); clause]].concat(),
        ),
    );
}

/// With line numbers off the query's lines start at the head's left, and the
/// Ghost Line's clause starts there too, with no number, since the gutter
/// keeps no cell for one.
#[test]
fn a_cell_ghost_line_starts_where_the_query_text_does() {
    let mut h = hosted_in_cells(120, TWO_LINES);
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Off);
    open_value_menu(&mut h, orders_offset("\"gold\""));
    let width = focused_area(&h).width;

    assert_eq!(
        pane_rows(&h, 3),
        [
            ends_row(width, "filter status == \"paid\"", RAW_CORNER),
            "sort {-total}".to_string(),
            GOLD_FILTER.to_string(),
        ],
    );
}

/// A terminal that draws no pixel rows writes each wide char of the Ghost
/// Line's clause in two cells. A clause longer than its row ends short of a
/// wide char that would cross the row's right end.
#[test]
fn a_cell_ghost_line_gives_a_wide_char_two_cells() {
    let text = format!("[{{\"city\": \"{}\"}}]", "\u{6771}\u{4eac}".repeat(3));
    let ghost = |width| {
        let mut h = shown("orders.json", &text);
        h.resize(width, 12);
        open_value_menu(&mut h, text.find("\"\u{6771}").expect("the value"));
        pane_rows(&h, 1).swap_remove(0)
    };
    let row = |pairs| {
        format!(
            "  1  filter city == \"{}",
            "\u{6771} \u{4eac} ".repeat(pairs)
        )
    };

    assert_eq!(
        [80, 30].map(ghost),
        [
            ends_row(80, &format!("{}\"", row(3)), RAW_CORNER),
            row(2).trim_end().to_string(),
        ],
    );
}

/// An empty query that takes the keys lists the newest queries that ran over its
/// file, as the JsonQueryInto board draws them. Each is a Ghost Line of its own,
/// numbered from 1, and the first ends in the label that says what they are. The
/// caret's block stands on the first one's arrow, which draws over it in the
/// block's own ink. The head takes the 94 px of three lines.
#[test]
fn an_empty_query_lists_the_files_history() {
    let h = history_in_pixels();
    let small = h.stoat.theme.type_scale(TypeRole::Small);
    let editor = focused_editor(&h);
    let line = |nth: usize| {
        let number = (nth + 1).to_string();
        vec![
            (36 - advance(1, small), small, number, MUTED, false),
            (53, FULL_CELL_SCALE, LISTED[nth].to_string(), GHOST, true),
        ]
    };
    let ends = vec![
        (
            1872 - advance(25, small),
            small,
            HISTORY_CORNER.to_string(),
            CORNER_INK,
            false,
        ),
        (53, FULL_CELL_SCALE, "\u{2191}".to_string(), SURFACE, false),
    ];
    let accent = |top| (top, 18, 0, M1.cols(2), GHOST, 0, 0);
    let caret = advance(1, FULL_CELL_SCALE) as u16;

    assert_eq!(
        (
            [4, 22, 40].map(|top| styled_runs_at(&h, top)),
            bars_in(&h, 4..41),
            (editor.head_px, editor.head_rows),
        ),
        (
            [[line(0), ends].concat(), line(1), line(2)],
            vec![
                accent(4),
                accent(22),
                accent(40),
                (5, 15, 53, caret, LIT_WORD, 0, 0),
            ],
            (94, 6),
        ),
    );
}

/// The history gives way to the first char typed, so the query numbers its own
/// line and the head falls back to the 58 px of one. It is back once the query is
/// empty again.
#[test]
fn typing_takes_the_history_down() {
    let mut h = history_in_pixels();
    h.type_keys("i");
    let heads = ["f", "Backspace"].map(|key| {
        h.type_keys(key);
        h.snapshot();
        let line = runs_at(&h, 4).into_iter().map(|(_, _, text, _)| text);
        (line.collect(), focused_editor(&h).head_px)
    });

    let line = |words: &[&str]| words.iter().map(|word| word.to_string()).collect();
    let typed: Vec<String> = line(&["1", "f", RAW_CORNER]);
    assert_eq!(
        heads,
        [
            (typed, 58),
            (line(&["1", LISTED[0], HISTORY_CORNER, "\u{2191}"]), 94),
        ],
    );
}

/// The ages count on with the clock, and the pane repaints its head for them, so
/// the frame shows what a fresh paint of the pane would.
#[test]
fn an_age_that_moves_repaints_the_history() {
    let mut h = history_in_pixels();
    h.advance_clock(Duration::from_secs(60));
    let frame = |h: &mut TestHarness| (h.stoat.render(), h.stoat.surface.apc_scene.all_bytes());
    let moved = frame(&mut h);
    let ages: Vec<String> = [4, 22, 40]
        .into_iter()
        .map(|top| runs_at(&h, top).swap_remove(1).2)
        .collect();
    h.stoat.surface.pane_cache.clear();

    let later = LISTED[0].replace("2 min", "3 min");
    assert_eq!(ages, [&later, LISTED[1], LISTED[2]]);
    assert_eq!(
        moved,
        frame(&mut h),
        "the moved frame matches a fresh paint"
    );
}

/// A terminal that draws no pixel rows writes the history on a row for each
/// query, the first on the query's own row, which ends in the label.
#[test]
fn a_cell_head_lists_the_history() {
    let h = history_in_cells(12);
    let width = focused_area(&h).width;

    assert_eq!(
        pane_rows(&h, 4),
        [
            ends_row(width, &format!("  1  {}", LISTED[0]), HISTORY_CORNER),
            format!("  2  {}", LISTED[1]),
            format!("  3  {}", LISTED[2]),
            ends_row(width, "", WHOLE_END),
        ],
    );
}

/// The caret's block covers the char of the first ghost that it stands on, also
/// after blanks, which leave the list standing, and on the second line of a blank
/// query, which the shared row then shows. Every other cell draws in the ghosts'
/// ink, as all of them do in a pane that loses the focus.
#[test]
fn the_caret_keeps_its_block_over_the_history() {
    let looks = |h: &TestHarness, top: u16| {
        [(5, 0), (7, 0), (5, 1)].map(|(x, y)| {
            let cell = &h.rendered_buffer()[(x, top + y)];
            (cell.symbol().to_owned(), cell.style())
        })
    };
    let typed = |mut h: TestHarness, keys: &str| {
        h.type_keys(keys);
        h.snapshot();
        looks(&h, focused_area(&h).y)
    };
    let bare = || {
        let mut h = shown("orders.json", ORDERS_JSON);
        h.resize(120, 24);
        h.type_keys("space T q");
        h
    };
    let ghost = {
        let ink = Style::default()
            .fg(Color::from(GHOST))
            .bg(Color::from(QUERY_SURFACE))
            .add_modifier(Modifier::ITALIC);
        let mut cell = Cell::EMPTY;
        cell.set_style(ink);
        cell.style()
    };

    for (keys, bare_at, at) in [("", 0, 0), ("i space space", 1, 1), ("i Enter", 2, 0)] {
        let block = typed(bare(), keys)[bare_at].1;
        let mut expected = ["\u{2191}", "f", "\u{2191}"].map(|text| (text.to_owned(), ghost));
        expected[at].1 = block;
        assert_eq!(typed(history_in_cells(24), keys), expected, "{keys}");
    }

    let mut h = history_in_cells(24);
    let top = focused_area(&h).y;
    h.type_action("SplitDown()");
    h.snapshot();
    let [arrow, text, under] = looks(&h, top).map(|(_, style)| style);
    assert_eq!([arrow, text], [under; 2]);
}

/// Blanks leave the history standing, and the caret's block draws the char of the
/// first ghost that it stands on.
#[test]
fn a_caret_after_blanks_covers_the_ghosts_char() {
    let mut h = history_in_pixels();
    h.type_keys("i space space");
    h.snapshot();

    assert_eq!(
        runs_at(&h, 4).pop(),
        Some((
            53 + advance(2, FULL_CELL_SCALE),
            FULL_CELL_SCALE,
            "f".to_string(),
            SURFACE,
        )),
    );
}

/// A pane too short for the whole history lists fewer queries, so the head that
/// says where the keys go still shows.
#[test]
fn a_short_pane_lists_fewer_queries() {
    let listed = [7, 6, 5, 4].map(|rows| {
        let h = history_in_cells(rows);
        let rows = pane_rows(&h, focused_editor(&h).head_rows);
        rows.iter().filter(|row| row.contains('\u{2191}')).count()
    });
    let heads = [9, 8, 7].map(|rows| {
        let mut h = in_pixels(120, "orders.json", ORDERS_JSON.as_bytes());
        h.resize(120, rows);
        list_history(&mut h, "/test/orders.json");
        focused_editor(&h).head_px
    });

    assert_eq!((listed, heads), ([3, 3, 2, 1], [94, 76, 58]));
}

/// The clause of the Value Menu's selected row is the only Ghost Line while the
/// menu is open, also over an empty query whose file has a history.
#[test]
fn the_value_menu_previews_its_clause_over_a_history() {
    let mut h = history_in_cells(24);
    h.type_keys("Tab");
    open_value_menu(&mut h, orders_offset("\"gold\""));
    let width = focused_area(&h).width;

    assert_eq!(
        pane_rows(&h, focused_editor(&h).head_rows),
        [
            ends_row(width, &format!("  1  {GOLD_FILTER}"), RAW_CORNER),
            ends_row(width, "", WHOLE_END),
        ],
    );
}

/// A file lists the queries that ran over it alone.
#[test]
fn a_file_without_a_history_lists_none() {
    let mut h = shown("items.json", ITEMS_JSON);
    list_history(&mut h, "/test/orders.json");
    let width = focused_area(&h).width;

    assert_eq!(pane_rows(&h, 1), [ends_row(width, "  1", RAW_CORNER)]);
}

/// A value a `set` previews draws as the value it will become, in its token
/// colors on the written ground. A string's quotes take a color apart from its
/// text, and a number and a literal take their own. The rest of each line
/// keeps its colors on the editor surface.
#[test]
fn a_previewed_value_draws_on_the_written_ground() {
    let mut h = shown("order.json", WRITABLE);
    let span = |value: &str| {
        let at = WRITABLE.find(value).expect("the value");
        at..at + value.len()
    };
    {
        let ws = h.stoat.active_workspace_mut();
        let View::Editor(id) = ws.panes.pane(ws.panes.focus()).view else {
            panic!("the focused pane shows no editor");
        };
        let quote = ("\"", PreviewPart::Quote);
        let previews = [
            ("10245", vec![("10300", PreviewPart::Number)]),
            (
                "\"shipped\"",
                vec![quote, ("refunded", PreviewPart::String), quote],
            ),
            ("null", vec![("true", PreviewPart::Literal)]),
        ]
        .map(|(value, runs)| (span(value), PreviewText::new(runs)));
        ws.editors[id].set_value_previews(previews.into());
    }
    h.snapshot();
    let read = |line| {
        cells(&h, line)
            .iter()
            .map(|cell| {
                (
                    cell.symbol().chars().next().expect("a glyph"),
                    cell.fg,
                    cell.bg,
                )
            })
            .collect::<Vec<_>>()
    };
    let runs = |runs: &[(&str, Color, [u8; 3])]| {
        runs.iter()
            .flat_map(|&(text, fg, [r, g, b])| {
                text.chars()
                    .map(move |glyph| (glyph, fg, Color::Rgb(r, g, b)))
            })
            .collect::<Vec<_>>()
    };
    let key = |name| {
        [
            ("\"", KEY_QUOTE, SURFACE),
            (name, KEY, SURFACE),
            ("\"", KEY_QUOTE, SURFACE),
            (":", PUNCT, SURFACE),
        ]
    };

    assert_eq!(
        [
            "\"id\": 10300,",
            "\"status\": \"refunded\",",
            "\"coupon\": true"
        ]
        .map(read),
        [
            runs(
                &[
                    &key("id")[..],
                    &[("10300", NUMBER, WRITTEN_GROUND), (",", PUNCT, SURFACE)],
                ]
                .concat()
            ),
            runs(
                &[
                    &key("status")[..],
                    &[
                        ("\"", STRING_QUOTE, WRITTEN_GROUND),
                        ("refunded", STRING, WRITTEN_GROUND),
                        ("\"", STRING_QUOTE, WRITTEN_GROUND),
                        (",", PUNCT, SURFACE),
                    ],
                ]
                .concat()
            ),
            runs(&[&key("coupon")[..], &[("true", LITERAL, WRITTEN_GROUND)]].concat()),
        ],
    );
}

/// A value that a `set` copies draws in the colors of the value it copies, in
/// each format a file can have.
#[test]
fn a_previewed_copy_draws_in_the_colors_of_its_source() {
    let object = |value: &str| format!("{{\n  \"a\": 0,\n  \"b\": {value}\n}}\n");
    let files = [
        (
            "one.json",
            object(r#"[1, "q\"", {"k": null}]"#),
            r#""b": [1, "q\"", {"k": null}]"#,
        ),
        (
            "one.jsonc",
            object("[1, /* two */ true]"),
            "\"b\": [1, /* two */ true]",
        ),
        (
            "one.json5",
            object("{k: 'x', n: 0x1F}"),
            "\"b\": {k: 'x', n: 0x1F}",
        ),
        (
            "one.ndjson",
            "{\"a\": 0, \"b\": [1, \"x\"]}\n".to_string(),
            "\"b\": [1, \"x\"]",
        ),
        (
            "one.ron",
            "(\n    a: 0,\n    b: [Some('c'), b\"OK\", 1..=3, (k: true)],\n)\n".to_string(),
            "b: [Some('c'), b\"OK\", 1..=3, (k: true)]",
        ),
        (
            "one.yaml",
            "a: 0\nb: [c, 1, {k: \"q\\\"\"}, null]\n".to_string(),
            "b: [c, 1, {k: \"q\\\"\"}, null]",
        ),
    ];

    for (name, text, source) in files {
        let mut h = shown(name, &text);
        host_query(&mut h, "set {a = b}");
        let styles = |line: &str| {
            cells(&h, line)
                .iter()
                .map(|cell| (cell.symbol().to_string(), cell.fg, cell.modifier))
                .collect::<Vec<_>>()
        };

        let copy = source.replacen('b', "a", 1);
        let key = source.find(':').expect("a key");
        assert_eq!(styles(&copy)[key..], styles(source)[key..], "{name}");
    }
}

/// A text of several lines draws in no line of a `set`'s preview. The value it
/// replaces keeps its text, as the blank of an empty record does, and a note reads the
/// text to come. A value that becomes a text of one line draws as that.
#[test]
fn a_text_of_several_lines_previews_as_a_note() {
    let list = "[\n    1,\n    \"x\"\n  ]";
    let file = format!("{{\n  \"a\": 0,\n  \"b\": {list},\n  \"o\": {{ }},\n  \"c\": 1\n}}\n");
    let mut h = shown("one.json", &file);
    host_query(&mut h, "set {a = b, o.k = b, c = 5}");

    assert_eq!(
        pane_rows(&h, 11)[2..],
        [
            "+ 1\u{25be}  {   adds \"k\": [ 1, \"x\" ]",
            "+ 2   \u{258f} \"a\": 0,   becomes [ 1, \"x\" ]",
            "  3\u{25be}  \u{258f} \"b\": [   \u{25b2} mixed types",
            "  4   \u{258f} \u{258f} 1,",
            "  5   \u{258f} \u{258f} \"x\"",
            "  6   \u{258f} ],",
            "  7   \u{258f} \"o\": { },   empty object",
            "+ 8   \u{258f} \"c\": 5   was 1",
            "  9   }",
        ]
    );
}

/// A pooled page draws the reshaped array's note on its opening line. A move
/// of the query's marks repaints the pane, so its frame shows what a fresh
/// paint of the pane would.
///
/// The pool takes the move at the next glide, since a pool resting on a whole
/// row leaves the region to the live grid.
#[test]
fn a_pooled_page_carries_the_query_notes() {
    let mut h = hosted_in_pixels(PAID);
    let (tx, mut rx) = mpsc::unbounded_channel();
    h.stoat.set_apc_tx(tx);
    let gutter = text_origin(&h)[0] - focused_area(&h).x as i16 * 16;
    apc_emit::emit_smooth_scroll(&mut h.stoat);
    h.settle();
    let pooled = marks_at(
        first_page(drain_apc(&mut rx), focused_pool(&h)),
        [gutter, 0],
    );

    let frame = |h: &mut TestHarness| (h.stoat.render(), h.stoat.surface.apc_scene.all_bytes());
    frame(&mut h);
    let steady = frame(&mut h);
    {
        let ws = h.stoat.active_workspace_mut();
        let View::Editor(id) = ws.panes.pane(ws.panes.focus()).view else {
            panic!("the focused pane shows no editor");
        };
        let editor = &mut ws.editors[id];
        let mut layer = MarkLayer::clone(editor.query_marks.as_deref().expect("the marks"));
        layer.stamp += 1;
        layer.notes[0].text = "array \u{b7} 9 shown of 9".to_string();
        editor.query_marks = Some(Arc::new(layer));
    }
    let moved = frame(&mut h);
    h.stoat.surface.pane_cache.clear();
    let repainted = frame(&mut h);

    assert_eq!(
        (pooled, steady == repainted, moved == repainted),
        (
            vec![(
                [0, 0],
                note_run(16 + NOTE_GAP, "array \u{b7} 2 shown of 3", NOTE)
            )],
            false,
            true
        ),
    );
}

/// The text paints as an unfocused pane's while its hosted query holds the
/// keys, with no cursor line fill and no cursor, and takes both back with the
/// keys.
#[test]
fn the_text_paints_unfocused_while_its_query_holds_the_keys() {
    let mut h = shown("orders.json", ORDERS_JSON);
    host_query(&mut h, PAID);
    let held = cursor_row(&h);
    h.type_keys("Escape");
    h.snapshot();

    assert_eq!(
        (held, cursor_row(&h)),
        (
            "b".repeat(usize::from(focused_area(&h).width)),
            filled(&h, 'd')
        ),
    );
}

/// [`ORDER`] shown in Data View under ermine_night, on a 120 by 24 harness
/// whose stoatty reads pixel rows at a 9 by 18 px cell and the scale 1.
///
/// The minimap stays off, so the pane spans the window.
fn structured_in_pixels() -> TestHarness {
    structured_in_pixels_at(120)
}

/// [`structured_in_pixels`] on a terminal `width` cells wide.
fn structured_in_pixels_at(width: u16) -> TestHarness {
    in_pixels(width, "order.json", ORDER.as_bytes())
}

/// The file `name` that holds `bytes`, shown as [`structured_in_pixels`] shows
/// [`ORDER`] on a terminal `width` cells wide.
pub(crate) fn in_pixels(width: u16, name: &str, bytes: &[u8]) -> TestHarness {
    let mut h = TestHarness::with_size(width, 24);
    h.stoat.minimap_override = Some(false);
    h.stoat.stoatty = true;
    h.stoat.stoatty_protocol = PROTOCOL_VERSION;
    h.stoat.surface.cell_pixels = Some((9, 18));
    h.stoat.surface.display_scale = Some(1.0);
    action_handlers::dispatch(
        &mut h.stoat,
        &SetTheme {
            name: "ermine_night".into(),
        },
    );
    let path = Path::new("/test").join(name);
    h.fake_fs().insert_file(&path, bytes);
    h.open_file(&path);
    h.settle();
    // A `.gz` name reads on the blocking pool, and the run loop installs it.
    buffer_lifecycle::install_pending_opens(&mut h.stoat);
    h.settle();
    h.snapshot();
    h
}

/// [`ORDERS_JSON`] shown as [`in_pixels`] shows a file, with the query that
/// its data chord hosts over the text holding `query`, run, and the keys
/// given back to the text.
pub(crate) fn hosted_in_pixels(query: &str) -> TestHarness {
    hosted_in_pixels_of(120, query)
}

/// [`hosted_in_pixels`] in a window `width` cells wide.
pub(crate) fn hosted_in_pixels_of(width: u16, query: &str) -> TestHarness {
    let mut h = in_pixels(width, "orders.json", ORDERS_JSON.as_bytes());
    host_query(&mut h, query);
    h.type_keys("Tab");
    h.snapshot();
    h
}

/// [`ORDERS_JSON`] shown as [`shown`] shows a file in a window `width` cells
/// wide, with the query that its data chord hosts over the text holding
/// `query`, run, and the keys given back to the text.
pub(crate) fn hosted_in_cells(width: u16, query: &str) -> TestHarness {
    hosted_text_in_cells(width, ORDERS_JSON, query)
}

/// [`hosted_in_cells`] over `text` as the file `orders.json`.
fn hosted_text_in_cells(width: u16, text: &str, query: &str) -> TestHarness {
    let mut h = shown("orders.json", text);
    h.resize(width, 12);
    host_query(&mut h, query);
    h.type_keys("Tab");
    h.snapshot();
    h
}

/// [`GROUPED_SET`] hosted by [`hosted_in_cells`] over the result of
/// [`GROUPED`], in a window 120 by `rows` cells.
fn refused_set_in_cells(rows: u16) -> TestHarness {
    let mut h = hosted_in_cells(120, GROUPED);
    h.resize(120, rows);
    host_query(&mut h, GROUPED_SET);
    h.type_keys("Tab");
    h.snapshot();
    h
}

/// The rows of `h`'s focused pane from its top to the end of its text, whose
/// last line closes an array.
fn text_rows_end(h: &TestHarness) -> u16 {
    let rows = pane_rows(h, focused_area(h).height);
    let close = rows
        .iter()
        .rposition(|row| row.ends_with(']'))
        .expect("the pane shows the end of its text");
    close as u16 + 1
}

/// The rows of `h`'s focused pane under its text, but for the blank ones that
/// end the pane.
pub(crate) fn under_text(h: &TestHarness) -> Vec<String> {
    let mut rows = pane_rows(h, focused_area(h).height).split_off(text_rows_end(h).into());
    let read = rows
        .iter()
        .rposition(|row| !row.is_empty())
        .map_or(0, |last| last + 1);
    rows.truncate(read);
    rows
}

/// The background of each cell of row `row` of `h`'s focused pane, `n` on the
/// box of a note, `b` on the editor surface, and `?` on any other color.
pub(crate) fn note_grounds(h: &TestHarness, row: u16) -> String {
    let area = focused_area(h);
    let buf = h.rendered_buffer();
    let [note, surface] = [QUERY_SURFACE, SURFACE].map(|[r, g, b]| Color::Rgb(r, g, b));
    (area.left()..area.right())
        .map(|x| match buf[(x, area.y + row)].bg {
            bg if bg == note => 'n',
            bg if bg == surface => 'b',
            _ => '?',
        })
        .collect()
}

/// [`ORDERS_JSON`] shown as [`shown`] shows a file in a window `width` by
/// `rows` cells, with the Value Menu open on the value at its first `needle`.
fn menu_in_cells(width: u16, rows: u16, needle: &str) -> TestHarness {
    let mut h = shown("orders.json", ORDERS_JSON);
    h.resize(width, rows);
    open_value_menu(&mut h, orders_offset(needle));
    h
}

/// [`ORDERS_JSON`] shown as [`in_pixels`] shows a file on a terminal `width`
/// cells wide, with the Value Menu open on the value at its first `needle`.
fn menu_in_pixels(width: u16, needle: &str) -> TestHarness {
    let mut h = in_pixels(width, "orders.json", ORDERS_JSON.as_bytes());
    open_value_menu(&mut h, orders_offset(needle));
    h
}

/// [`hosted_in_pixels`] of `query`, with the Value Menu open on the first
/// order's tier.
fn ghost_in_pixels(query: &str) -> TestHarness {
    let mut h = hosted_in_pixels(query);
    open_value_menu(&mut h, orders_offset("\"gold\""));
    h
}

/// [`ORDERS_JSON`] shown as [`in_pixels`] shows a file, with the empty query
/// hosted over its text listing [`RAN`].
fn history_in_pixels() -> TestHarness {
    let mut h = in_pixels(120, "orders.json", ORDERS_JSON.as_bytes());
    list_history(&mut h, "/test/orders.json");
    h
}

/// [`ORDERS_JSON`] shown as [`shown`] shows a file in a window 120 by `rows`
/// cells, with the empty query hosted over its text listing [`RAN`].
pub(crate) fn history_in_cells(rows: u16) -> TestHarness {
    let mut h = shown("orders.json", ORDERS_JSON);
    h.resize(120, rows);
    list_history(&mut h, "/test/orders.json");
    h
}

/// Keeps [`RAN`] as the history of the file at `path`, gives the empty query
/// hosted over `h`'s focused text the keys, and paints a frame.
fn list_history(h: &mut TestHarness, path: &str) {
    let now = commit_picker::now_epoch(&h.stoat.executor);
    let histories = &mut h.stoat.active_workspace_mut().query_history;
    let history = histories.entry(PathBuf::from(path)).or_default();
    for (query, seconds) in RAN {
        history.push_at(query.to_string(), Some(now - seconds));
    }
    h.type_keys("space T q");
    h.snapshot();
}

/// The offset of the first `needle` of [`ORDERS_JSON`].
fn orders_offset(needle: &str) -> usize {
    ORDERS_JSON.find(needle).expect("a needle of ORDERS_JSON")
}

/// Puts the cursor of `h`'s focused text on byte `offset`, opens the Value
/// Menu there, and paints a frame.
pub(crate) fn open_value_menu(h: &mut TestHarness, offset: usize) {
    put_cursor(h, offset);
    h.type_keys("space v");
    h.snapshot();
}

/// Puts the cursor of the text that `h`'s focused pane shows on byte
/// `offset`, whichever editor holds the keys.
fn put_cursor(h: &mut TestHarness, offset: usize) {
    let ws = h.stoat.active_workspace_mut();
    let View::Editor(id) = ws.panes.pane(ws.panes.focus()).view else {
        panic!("the focused pane shows no text");
    };
    let editor = &mut ws.editors[id];
    let snapshot = editor.display_map.snapshot();
    editor
        .selections
        .set_block_cursor(offset, snapshot.buffer_snapshot());
}

/// The box of each panel of `h`'s scene filled in [`RAISED`], as its left and
/// top px from the focused pane's top left corner, its width and height in
/// px, and the corners it rounds.
///
/// Each box resolves its edges under the nudge it draws by, as the terminal
/// resolves them.
pub(crate) fn menu_boxes(h: &TestHarness) -> Vec<(i32, i32, i32, i32, u8)> {
    let area = focused_area(h);
    placed(h)
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::Panel(box_) if box_.fill == Some(RAISED) => {
                let [top, right, bottom, left] = panel::nudged(box_.edges, nudge).map(inset_px);
                Some((
                    (i32::from(box_.left) - i32::from(area.x)) * 9 + left,
                    (i32::from(box_.top) - i32::from(area.y)) * 18 + top,
                    i32::from(box_.width) * 9 - left - right,
                    i32::from(box_.height) * 18 - top - bottom,
                    box_.corners,
                ))
            },
            _ => None,
        })
        .collect()
}

/// The px that `edge` stands inside its cell edge, negative for an outset.
fn inset_px(edge: Edge) -> i32 {
    match edge {
        Edge::Inset(px) => i32::from(px),
        Edge::Outset(px) => -i32::from(px),
        Edge::Margin(_) | Edge::Gap(_) => panic!("a box edge, not {edge:?}"),
    }
}

/// The text runs that follow the panel of `h`'s one box in [`RAISED`], the
/// Value Menu's or the Query Finder's, and stand inside its rows, as
/// [`runs_in`] reads each, after its top px down from the focused pane's top.
///
/// The runs of the text under the box come before its panel, which hides
/// them.
pub(crate) fn menu_runs(h: &TestHarness) -> Vec<(i32, i16, u16, String, [u8; 3])> {
    let [(_, top, _, height, _)] = menu_boxes(h)[..] else {
        panic!("one raised box");
    };
    let area = focused_area(h);
    placed(h)
        .into_iter()
        .skip_while(
            |(_, command)| !matches!(command, Command::Panel(box_) if box_.fill == Some(RAISED)),
        )
        .filter_map(|(nudge, command)| match command {
            Command::TextRun(run) => {
                let at = pane_px(area, run.row, nudge);
                let col = run.col - area.x as i16 * 16;
                (top..top + height)
                    .contains(&at)
                    .then_some((at, col, run.scale, run.text, run.color))
            },
            _ => None,
        })
        .collect()
}

/// The bars of `h`'s scene in [`SELECTION`], as [`bars_in`] reads them.
fn selection_bands(h: &TestHarness) -> Vec<HeadBar> {
    bars_in(h, 0..i32::MAX)
        .into_iter()
        .filter(|bar| bar.4 == SELECTION)
        .collect()
}

/// The screen cell of the cursor of `h`'s focused text, each line above the
/// cursor's on a row of its own.
fn cursor_cell(h: &TestHarness) -> (u16, u16) {
    let focused = focused_editor(h);
    let (line, col) = editor::editor_cursor_position(focused).expect("the editor has a cursor");
    let text = focused.text_rect.expect("the editor painted its text");
    (
        text.x + col as u16 - 1,
        text.y + (line - 1 - focused.scroll_row) as u16,
    )
}

/// The px from the focused pane's left edge to the cursor's cell, in a frame
/// of 9 px cells.
fn cursor_left(h: &TestHarness) -> i32 {
    (i32::from(cursor_cell(h).0) - i32::from(focused_area(h).x)) * 9
}

/// The symbols of each row of `rect` in the grid of a frame that `h` paints,
/// before the harness composites the scene's runs into the cells under them.
pub(crate) fn grid_rows(h: &mut TestHarness, rect: Rect) -> Vec<String> {
    let grid = h.stoat.render();
    (rect.top()..rect.bottom())
        .map(|y| {
            (rect.left()..rect.right())
                .map(|x| grid[(x, y)].symbol())
                .collect()
        })
        .collect()
}

/// A row of a pane `width` cells wide that reads `opening` from its left and
/// `words` ending a cell inside its right end, as [`pane_rows`] reads it.
pub(crate) fn ends_row(width: u16, opening: &str, words: &str) -> String {
    let lead = usize::from(width) - words.chars().count() - 1;
    format!("{opening:<lead$}{words}")
}

/// Gives the query that the data chord hosts over `h`'s focused text the keys,
/// writes `text` over it, and paints a frame once its run's debounce passes,
/// with the keys still in the query in normal mode.
pub(crate) fn host_query(h: &mut TestHarness, text: &str) {
    h.type_keys("space T q");
    {
        let ws = h.stoat.active_workspace();
        let table = &ws.tables[table::query_table_id(ws).expect("a hosted query")];
        let query = ws.buffers.get(table.query_buffer).expect("the query");
        let mut query = query.write().expect("poisoned");
        let len = query.rope().len();
        query.edit(0..len, text);
    }
    h.settle();
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.settle();
    h.snapshot();
}

/// Opens the source records behind the record at the cursor of `h`'s focused
/// result, and paints a frame once the run of their query lands.
fn drill(h: &mut TestHarness) {
    h.type_keys("Enter");
    h.settle();
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.settle();
    h.snapshot();
}

/// The words that end the chip row of `h`'s focused pane in a cell terminal, the
/// last row of the head over the pane's text.
pub(crate) fn chip_row_end(h: &TestHarness) -> String {
    let row = pane_rows(h, focused_editor(h).head_rows).pop();
    let row = row.expect("a chip row");
    let (_, words) = row.rsplit_once("  ").expect("a gap before the words");
    words.to_string()
}

/// A left press and its release at screen cell `x`, `y` of `h`.
fn click(h: &mut TestHarness, x: u16, y: u16) {
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        h.stoat.update(mouse_event(kind, x, y));
    }
}

/// The text of the query hosted over `h`'s focused text.
fn hosted_text(h: &TestHarness) -> String {
    let ws = h.stoat.active_workspace();
    let table = &ws.tables[table::query_table_id(ws).expect("a hosted query")];
    let query = ws.buffers.get(table.query_buffer).expect("the query");
    query.read().expect("poisoned").rope().to_string()
}

/// Each command of `h`'s scene with the nudge it draws under, each batch
/// expanded into the single runs or bars it stands for.
pub(crate) fn placed(h: &TestHarness) -> Vec<([i16; 2], Command)> {
    let mut nudge = [0, 0];
    unbatched(decode_stream(&h.stoat.surface.apc_scene.all_bytes()))
        .into_iter()
        .filter_map(|command| match command {
            Command::Nudge(offset) => {
                nudge = offset;
                None
            },
            command => Some((nudge, command)),
        })
        .collect()
}

/// Each bar of `h`'s scene whose top stands in `tops`, px down from the
/// focused pane's top, in the order the scene draws them.
pub(crate) fn bars_in(h: &TestHarness, tops: Range<i32>) -> Vec<HeadBar> {
    let area = focused_area(h);
    placed(h)
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::Bar(bar) => {
                let top = pane_px(area, bar.y, nudge);
                let height = (i32::from(bar.height) * 18 + 8) / 16;
                let x = bar.x - area.x as i16 * 16;
                let read = (
                    top,
                    height,
                    x,
                    bar.width,
                    bar.color,
                    bar.radius,
                    bar.corners,
                );
                tops.contains(&top).then_some(read)
            },
            _ => None,
        })
        .collect()
}

/// Each occluding bar in `color` of `h`'s scene, as its nudge, its corner
/// radius, and the px from `area`'s corner to its left, its top, its right and
/// its bottom.
pub(crate) fn covers_in(
    h: &TestHarness,
    area: Rect,
    color: [u8; 3],
) -> Vec<([i16; 2], u8, [i32; 4])> {
    let px = |sixteenths: i32, cell: i32| (sixteenths * cell + 8).div_euclid(16);
    placed(h)
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::Bar(bar) if bar.occludes && bar.color == color => {
                let left = i32::from(bar.x) - i32::from(area.x) * 16;
                let top = i32::from(bar.y) - i32::from(area.y) * 16;
                let sides = [
                    px(left, 9),
                    px(top, 18),
                    px(left + i32::from(bar.width), 9),
                    px(top + i32::from(bar.height), 18),
                ];
                Some((nudge, bar.radius, sides))
            },
            _ => None,
        })
        .collect()
}

/// The bars 1 px high on the row that starts `row` px down, by [`bars_in`],
/// each as its top in the row, its left, its width, and its color.
fn corner_bars(h: &TestHarness, row: i32) -> Vec<(i32, i16, u16, [u8; 3])> {
    bars_in(h, row..row + 18)
        .into_iter()
        .filter(|bar| bar.1 == 1)
        .map(|(top, _, x, width, color, ..)| (top - row, x, width, color))
        .collect()
}

/// Each bar as tall as a query line whose top stands in `tops`, by
/// [`bars_in`], in a frame of the hosted `query`.
fn line_bars(query: &str, tops: Range<i32>) -> Vec<HeadBar> {
    let mut bars = bars_in(&hosted_in_pixels(query), tops);
    bars.retain(|bar| bar.1 == 18);
    bars
}

/// The bars that tint a hosted query's line `top` px down in a chip's colors,
/// its ground across the Island and a 2 px accent in its ink over that.
fn tints(top: i32, [ground, ink]: [[u8; 3]; 2]) -> [HeadBar; 2] {
    [
        (top, 18, 0, 1890, ground, 0, 0),
        (top, 18, 0, M1.cols(2), ink, 0, 0),
    ]
}

/// Each text run of `h`'s scene whose top stands `top` px down from the
/// focused pane's top, as its col in sixteenths from the pane's left, its
/// scale, its text, and its color, in the order the scene draws them.
fn runs_at(h: &TestHarness, top: i32) -> Vec<(i16, u16, String, [u8; 3])> {
    runs_in(h, focused_area(h), top)
}

/// The runs that [`runs_at`] reads, `top` px down from `area`'s top rather
/// than the focused pane's.
fn runs_in(h: &TestHarness, area: Rect, top: i32) -> Vec<(i16, u16, String, [u8; 3])> {
    placed(h)
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::TextRun(run) if pane_px(area, run.row, nudge) == top => {
                Some((run.col - area.x as i16 * 16, run.scale, run.text, run.color))
            },
            _ => None,
        })
        .collect()
}

/// The runs that [`runs_at`] reads `top` px down from the focused pane's top,
/// each with whether it draws italic.
fn styled_runs_at(h: &TestHarness, top: i32) -> Vec<(i16, u16, String, [u8; 3], bool)> {
    let area = focused_area(h);
    placed(h)
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::TextRun(run) if pane_px(area, run.row, nudge) == top => Some((
                run.col - area.x as i16 * 16,
                run.scale,
                run.text,
                run.color,
                run.italic,
            )),
            _ => None,
        })
        .collect()
}

/// The bars of `h`'s focused head in the colors of its query box and of the
/// rules under the box and the chip row, as [`bars_in`] reads them.
pub(crate) fn head_bars(h: &TestHarness) -> Vec<HeadBar> {
    let head = i32::from(focused_editor(h).head_px);
    bars_in(h, 0..head)
        .into_iter()
        .filter(|bar| [QUERY_SURFACE, STRIP_RULE].contains(&bar.4))
        .collect()
}

/// The bars that [`head_bars`] reads for a query box whose rule stands `rule`
/// px down, under an Island whose corners round at `radius`.
///
/// The box and its rules run across the Island, which stands 1 px outside the
/// pane at either side, so they start 2 sixteenths left of the pane and end
/// 1890 right of its left. The chip row's rule stands 27 px under the box's.
pub(crate) fn box_bars(rule: i32, radius: u8) -> Vec<HeadBar> {
    vec![
        (
            0,
            rule,
            -2,
            1892,
            QUERY_SURFACE,
            radius,
            CORNER_TOP_LEFT | CORNER_TOP_RIGHT,
        ),
        (rule, 1, -2, 1892, STRIP_RULE, 0, 0),
        (rule + 27, 1, -2, 1892, STRIP_RULE, 0, 0),
    ]
}

/// The text runs of `h`'s scene whose top stands `top` px down from the
/// focused pane's top, as [`runs_at`] reads them less their scale, left to
/// right.
pub(crate) fn row_words(h: &TestHarness, top: i32) -> Vec<(i16, String, [u8; 3])> {
    let mut words: Vec<_> = runs_at(h, top)
        .into_iter()
        .map(|(col, _, text, color)| (col, text, color))
        .collect();
    words.sort_by_key(|word| word.0);
    words
}

/// The last `n` words of the chip row under a hosted query of `lines` lines, as
/// [`row_words`] reads them less their places.
fn end_words(h: &TestHarness, lines: usize, n: usize) -> Vec<(String, [u8; 3])> {
    let mut words = row_words(h, 13 + 18 * lines as i32);
    words
        .split_off(words.len().saturating_sub(n))
        .into_iter()
        .map(|(_, text, color)| (text, color))
        .collect()
}

/// `runs` edge to edge at the Ui size from `start` px right of the focused
/// pane's left, as [`row_words`] reads them.
pub(crate) fn edge_to_edge(
    h: &TestHarness,
    start: u32,
    runs: &[(&str, [u8; 3])],
) -> Vec<(i16, String, [u8; 3])> {
    let ui = h.stoat.theme.type_scale(TypeRole::Ui);
    let mut before = 0;
    runs.iter()
        .map(|&(text, color)| {
            let col = M1.px_cols(start) as i16 + advance(before, ui);
            before += text.chars().count();
            (col, text.to_string(), color)
        })
        .collect()
}

/// The runs that end `h`'s hosted chip row over a run that kept `shown` of
/// the file's `records`, as [`row_words`] reads them.
///
/// The last ends 10 px inside the Island's right side, which stands 1 px past
/// the pane's 9 px cells, and each piece stands 6 px from the next.
fn counted_runs(h: &TestHarness, shown: &str, records: usize) -> Vec<(i16, String, [u8; 3])> {
    let caption = h.stoat.theme.type_scale(TypeRole::Caption);
    let width = |text: &str| advance(text.chars().count(), caption);
    let gap = M1.cols(6) as i16;
    let total = &format!(" of {records} records");
    let end = u32::from(focused_area(h).width) * 9 + 1 - 10;
    let view = M1.px_cols(end) as i16 - width(VIEW_ONLY);
    let rule = view - gap - width("\u{2502}");
    let count = rule - gap - width(total) - width(shown);
    vec![
        (count, shown.to_string(), COUNT_INK),
        (count + width(shown), total.to_string(), MUTED),
        (rule, "\u{2502}".to_string(), GAP_RULE),
        (view, VIEW_ONLY.to_string(), MUTED),
    ]
}

/// The px down from `area`'s top, at an 18 px row and to the nearest px, of a
/// command on `row`, in sixteenths of a row, drawn under `nudge`.
pub(crate) fn pane_px(area: Rect, row: i16, nudge: [i16; 2]) -> i32 {
    let top = (i32::from(row) * 18 + 8).div_euclid(16);
    top + i32::from(nudge[1]) - i32::from(area.y) * 18
}

/// The sixteenths that `chars` chars advance at `scale`, signed to offset a
/// run's col.
pub(crate) fn advance(chars: usize, scale: u16) -> i16 {
    text_run::advance_sixteenths(chars, scale) as i16
}

/// The first `count` rows of `h`'s focused pane as text, each trimmed at its
/// end.
pub(crate) fn pane_rows(h: &TestHarness, count: u16) -> Vec<String> {
    let area = focused_area(h);
    let buf = h.rendered_buffer();
    (area.y..area.y + count)
        .map(|y| {
            let row: String = (area.left()..area.right())
                .map(|x| buf[(x, y)].symbol())
                .collect();
            row.trim_end().to_string()
        })
        .collect()
}

/// A JSON array of `count` one-key records, one record a line.
fn objects(count: usize) -> String {
    let records: Vec<String> = (0..count).map(|id| format!("  {{\"id\": {id}}}")).collect();
    format!("[\n{}\n]\n", records.join(",\n"))
}

/// A JSON array of `count` orders, each a record over ten lines that ends with
/// its `status`, so the second order's status stands on line 20.
fn orders(count: usize) -> String {
    let order = |id| {
        format!(
            "  {{\n    \"id\": {id},\n    \"customer\": {{\n      \"name\": \"Ada\",\n      \
             \"tier\": \"gold\"\n    }},\n    \"items\": [1, 2],\n    \"total\": 52.0,\n    \
             \"status\": \"paid\"\n  }}"
        )
    };
    let orders: Vec<String> = (0..count).map(order).collect();
    format!("[\n{}\n]\n", orders.join(",\n"))
}

pub(crate) fn focused_area(h: &TestHarness) -> Rect {
    let panes = &h.stoat.active_workspace().panes;
    panes.pane(panes.focus()).area
}

/// The width of `h`'s focused pane, and the texts of its strip's runs.
fn pane_texts(h: &TestHarness) -> (u16, Vec<String>) {
    let area = focused_area(h);
    let texts = strip_runs(h, area)
        .into_iter()
        .map(|(_, text, ..)| text)
        .collect();
    (area.width, texts)
}

/// The words of `parts`, in order, as owned strings.
fn owned(parts: &[&[&str]]) -> Vec<String> {
    parts.concat().into_iter().map(str::to_string).collect()
}

/// The runs of a json file's Structured strip left of its tail, as
/// [`strip_runs`] reads them.
fn left_runs() -> Vec<(i16, String, [u8; 3], bool)> {
    [
        (18, "json", FORMAT_WORD, true),
        (96, "view", MUTED, false),
        (185, "text", LIT_WORD, false),
        (271, "tree", MUTED, false),
        (357, "table", MUTED, false),
    ]
    .map(|(col, text, color, bold)| (col, text.to_string(), color, bold))
    .to_vec()
}

/// The runs `runs` as [`strip_runs`] reads them, none of them bold.
fn plain_runs(runs: &[(i16, &str, [u8; 3])]) -> Vec<(i16, String, [u8; 3], bool)> {
    runs.iter()
        .map(|&(col, text, color)| (col, text.to_string(), color, false))
        .collect()
}

/// The bars that `h`'s scene draws on the first two rows of `area`, each with
/// the nudge it draws under.
fn strip_bars(h: &TestHarness, area: Rect) -> Vec<([i16; 2], BarCommand)> {
    let rows = area.y as i16 * 16..(area.y as i16 + 2) * 16;
    let mut nudge = [0, 0];
    decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|command| match command {
            Command::Nudge(offset) => {
                nudge = offset;
                None
            },
            Command::Bar(bar) if rows.contains(&bar.y) => Some((nudge, bar)),
            _ => None,
        })
        .collect()
}

/// The text runs that `h`'s scene sets on the first row of `area`, each as its
/// col from the area's left, its text, its color, and whether it is bold.
fn strip_runs(h: &TestHarness, area: Rect) -> Vec<(i16, String, [u8; 3], bool)> {
    let (left, row) = (area.x as i16 * 16, area.y as i16 * 16);
    decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|command| match command {
            Command::TextRun(run) if run.row == row => {
                Some((run.col - left, run.text, run.color, run.bold))
            },
            _ => None,
        })
        .collect()
}

/// The nudge that each text run on the first row of `area` draws under, in
/// the order `h`'s scene sets them.
fn strip_run_nudges(h: &TestHarness, area: Rect) -> Vec<[i16; 2]> {
    let row = area.y as i16 * 16;
    let mut nudge = [0, 0];
    decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|command| match command {
            Command::Nudge(offset) => {
                nudge = offset;
                None
            },
            Command::TextRun(run) if run.row == row => Some(nudge),
            _ => None,
        })
        .collect()
}

/// The text runs that `h`'s scene sets on its status row after the file's
/// name, as [`status_row_runs`] reads them.
///
/// The row's first runs are the mode chip's, the workspace's, the Data View
/// chip's, and the name's directory, stem, and extension.
pub(crate) fn status_tail(h: &TestHarness) -> Vec<(String, [u8; 3])> {
    status_row_runs(h).into_iter().skip(6).collect()
}

/// The word of `h`'s mode chip, the first run of its status row.
fn mode_word(h: &TestHarness) -> String {
    let (word, _) = status_row_runs(h)
        .into_iter()
        .next()
        .expect("a run on the status row");
    word
}

/// The text runs that `h`'s scene sets on its status row, left to right, each
/// as its text without its pads and its color.
///
/// A run of a pad alone, such as the one that closes the diagnostic counts, is
/// left out.
fn status_row_runs(h: &TestHarness) -> Vec<(String, [u8; 3])> {
    let row = (h.rendered_buffer().area.bottom() - 1) as i16 * 16;
    let mut runs: Vec<_> = unbatched(decode_stream(&h.stoat.surface.apc_scene.all_bytes()))
        .into_iter()
        .filter_map(|command| match command {
            Command::TextRun(run) if run.row == row && !run.text.trim().is_empty() => {
                Some((run.col, run.text.trim().to_string(), run.color))
            },
            _ => None,
        })
        .collect();
    runs.sort_by_key(|&(col, ..)| col);
    runs.into_iter()
        .map(|(_, text, color)| (text, color))
        .collect()
}

/// The runs `runs` as [`status_tail`] reads them.
pub(crate) fn inked(runs: &[(&str, [u8; 3])]) -> Vec<(String, [u8; 3])> {
    runs.iter()
        .map(|&(text, color)| (text.to_string(), color))
        .collect()
}

/// The status runs of a JSON file reshaped by a hosted query, as
/// [`status_tail`] reads them.
///
/// The query's `words` and its `count` follow the format word, then `after`,
/// and then the cursor's path and its position.
fn reshaped_tail(
    words: &str,
    count: &str,
    after: &[(&str, [u8; 3])],
    [path, position]: [&str; 2],
) -> Vec<(String, [u8; 3])> {
    let lead = [("json", JSON_WORD), (words, QUERY_WORDS), (count, MUTED)];
    inked(&[&lead[..], after, &[(path, MUTED), (position, MUTED)]].concat())
}

/// The text of the first row of `h`'s frame.
fn first_row(h: &TestHarness) -> String {
    let buf = h.rendered_buffer();
    (buf.area.left()..buf.area.right())
        .map(|x| buf[(x, buf.area.top())].symbol())
        .collect()
}

/// The top left of the focused editor's text, in sixteenths.
fn text_origin(h: &TestHarness) -> [i16; 2] {
    let ws = h.stoat.active_workspace();
    let pane = ws.panes.pane(ws.panes.focus());
    let View::Editor(id) = pane.view else {
        panic!("the focused pane shows {:?}", pane.view);
    };
    let text = ws.editors[id]
        .text_rect
        .expect("the editor painted its text");
    [text.x as i16 * 16, text.y as i16 * 16]
}

/// The smooth-scroll pool of the focused pane.
pub(crate) fn focused_pool(h: &TestHarness) -> u32 {
    let panes = &h.stoat.active_workspace().panes;
    panes.pane(panes.focus()).index
}

/// The commands of the first fill of page 0 of pool `pool` in `commands`.
pub(crate) fn first_page(commands: Vec<Command>, pool: u32) -> Vec<Command> {
    commands
        .into_iter()
        .skip_while(|command| !matches!(command, Command::Fill(fill) if fill.pool == pool && fill.index == 0))
        .skip(1)
        .take_while(|command| !matches!(command, Command::FillEnd))
        .collect()
}

/// The bars and text runs of `commands` on the row that starts `origin`, from
/// its col on, each with the nudge it draws under and placed from `origin`.
fn marks_at(commands: Vec<Command>, origin: [i16; 2]) -> Vec<([i16; 2], Command)> {
    let [left, top] = origin;
    let rows = top..top + 16;
    let mut nudge = [0, 0];
    commands
        .into_iter()
        .filter_map(|command| match command {
            Command::Nudge(offset) => {
                nudge = offset;
                None
            },
            Command::Bar(mut bar) if rows.contains(&bar.y) && bar.x >= left => {
                (bar.x, bar.y) = (bar.x - left, bar.y - top);
                Some((nudge, Command::Bar(bar)))
            },
            Command::TextRun(mut run) if rows.contains(&run.row) && run.col >= left => {
                (run.col, run.row) = (run.col - left, run.row - top);
                Some((nudge, Command::TextRun(run)))
            },
            _ => None,
        })
        .collect()
}

/// The bars of `commands` on the row that starts `origin`, as [`marks_at`]
/// places them.
fn bars_at(commands: Vec<Command>, origin: [i16; 2]) -> Vec<([i16; 2], Command)> {
    marks_at(commands, origin)
        .into_iter()
        .filter(|(_, command)| matches!(command, Command::Bar(_)))
        .collect()
}

/// The indent guides of a row at `cols` sixteenths from its text's left,
/// each 1 px of a 9 px cell wide and a row tall, under `nudge`.
fn guides(nudge: [i16; 2], cols: &[i16]) -> Vec<([i16; 2], Command)> {
    cols.iter()
        .map(|&x| {
            let bar = BarCommand {
                x,
                y: 0,
                width: 2,
                height: 16,
                color: GUIDE,
                occludes: false,
                hatch: None,
                radius: 0,
                corners: 0,
            };
            (nudge, Command::Bar(bar))
        })
        .collect()
}

/// The chip of the fold of [`ORDER`]'s object, placed from the text's top
/// left, as [`a_fold_chip_is_a_14_px_bar_with_a_small_run_in_px`] measures it.
fn order_chip() -> [Command; 2] {
    [
        Command::Bar(BarCommand {
            x: 16 + 7,
            y: 2,
            width: 240 + 18,
            height: 12,
            color: CHIP_BOX,
            occludes: false,
            hatch: None,
            radius: 4,
            corners: 0,
        }),
        Command::TextRun(TextRunCommand {
            col: 16 + 16,
            row: 0,
            scale: 256,
            color: CHIP_LABEL,
            bg: None,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: "object \u{b7} 2 keys".to_string(),
        }),
    ]
}

/// The marks on the folded line of [`ORDER`]'s object, placed from the text's
/// top left.
///
/// The fold's chip comes first, then the object's size note after the line's
/// 19 cells.
fn folded_order() -> Vec<Command> {
    [
        order_chip().to_vec(),
        vec![note_run(19 * 16 + NOTE_GAP, "object \u{b7} 2 keys", NOTE)],
    ]
    .concat()
}

/// A line-end note reading `text` in `color`, `col` sixteenths from the
/// text's left, at the caption size, which the harness draws at a full cell.
fn note_run(col: i16, text: &str, color: [u8; 3]) -> Command {
    Command::TextRun(TextRunCommand {
        col,
        row: 0,
        scale: 256,
        color,
        bg: None,
        bold: false,
        italic: true,
        follow: 0,
        anchor: None,
        text: text.to_string(),
    })
}

/// The gutter of [`ORDER`]'s first line, as
/// [`the_structured_gutter_places_number_arrow_and_rule_in_px`] measures it.
fn order_gutter() -> GutterMarks {
    (
        vec![
            (52..68, "1".to_string(), CURSOR_NUMBER),
            (77..93, "\u{25be}".to_string(), ARROW),
        ],
        vec![(96, 1, GUTTER_RULE)],
    )
}

/// The gutter of [`ORDER`]'s first line under `line:column` numbering, as
/// [`a_label_gutter_places_label_arrow_and_rule_in_px`] measures it.
fn order_label_gutter() -> GutterMarks {
    (
        vec![
            (37..53, "1".to_string(), CURSOR_NUMBER),
            (53..85, ":1".to_string(), CURSOR_NUMBER),
            (95..111, "\u{25be}".to_string(), ARROW),
        ],
        vec![(114, 1, GUTTER_RULE)],
    )
}

/// The runs and bars of `commands` that [`marks_at`] reads on the row that
/// starts `origin`, as [`GutterMarks`].
///
/// Only the marks that start left of the text, [`LANE_TEXT`] past `origin`,
/// count, so a fold's chip after the text stays out.
fn gutter_marks(commands: Vec<Command>, origin: [i16; 2]) -> GutterMarks {
    marks_before(commands, origin, LANE_TEXT)
}

/// The runs [`gutter_marks`] reads in the mark lane of display row `row` of
/// `h`'s focused text, the lane being the first cell of the gutter.
fn mark_lane(h: &TestHarness, row: i16) -> Vec<(Range<i16>, String, [u8; 3])> {
    let left = focused_area(h).x as i16 * 16;
    let [_, text_y] = text_origin(h);
    let commands = unbatched(decode_stream(&h.stoat.surface.apc_scene.all_bytes()));
    let (runs, _) = gutter_marks(commands, [left, text_y + row * 16]);
    runs.into_iter()
        .filter(|(cols, ..)| cols.start == 0)
        .collect()
}

/// The marks [`gutter_marks`] reads, for a gutter whose text starts `text`
/// sixteenths past `origin`.
fn marks_before(commands: Vec<Command>, origin: [i16; 2], text: i16) -> GutterMarks {
    let mut marks: GutterMarks = (Vec::new(), Vec::new());
    for (_, command) in marks_at(commands, origin) {
        match command {
            Command::TextRun(run) if run.col < text => {
                let end = run.col + 16 * run.text.chars().count() as i16;
                marks.0.push((run.col..end, run.text, run.color));
            },
            Command::Bar(bar) if bar.x < text => marks.1.push((bar.x, bar.width, bar.color)),
            _ => {},
        }
    }
    marks
}

/// The note of a trailing comma on a row whose text ends `end` sixteenths
/// from its left, with the chip of the fix that removes the comma.
///
/// The chip is a 14 px bar 10 px after the note, as
/// [`the_fix_chip_is_a_14_px_bar_10_px_after_the_note`] measures it.
fn trailing_comma_note(end: i16) -> [Command; 3] {
    let note = end + NOTE_GAP;
    let chip = note + 224 + 18;
    [
        note_run(note, "trailing comma", DIAGNOSTIC_ERROR),
        Command::Bar(BarCommand {
            x: chip,
            y: 2,
            width: 256 + 18,
            height: 12,
            color: FIX_BOX,
            occludes: false,
            hatch: None,
            radius: 4,
            corners: 0,
        }),
        Command::TextRun(TextRunCommand {
            col: chip + 9,
            row: 0,
            scale: 256,
            color: FIX_LABEL,
            bg: None,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: "Space T a remove".to_string(),
        }),
    ]
}

/// The marks [`lay_out`] gives each row of [`ONE_LINE`] at [`ONE_LINE_ROWS`]
/// past the text's left, under `nudge`.
///
/// The root's note stands after the brace, the trailing comma's note and fix
/// chip after the third row's text, and each row the layout indents two
/// columns draws one guide. Since [`lay_out`] shows the one-line file as
/// written by choice, the root's note goes on to say that the file opens in
/// View Format by default.
fn one_line_marks(nudge: [i16; 2]) -> [Vec<([i16; 2], Command)>; 4] {
    let comma = trailing_comma_note(15 * 16).map(|command| (nudge, command));
    let root = "object \u{b7} 2 keys \u{b7} minified opens in View Format by default";
    [
        vec![(nudge, note_run(16 + NOTE_GAP, root, NOTE))],
        guides(nudge, &[0]),
        [comma.to_vec(), guides(nudge, &[0])].concat(),
        Vec::new(),
    ]
}

/// Each status icon of `commands` as its row below the cell row `top`, with
/// its kind.
fn icon_rows(commands: &[Command], top: u16) -> Vec<(u16, IconKind)> {
    commands
        .iter()
        .filter_map(|command| match command {
            Command::Icon(icon) => Some((icon.top - top, icon.kind)),
            _ => None,
        })
        .collect()
}

/// Lay the focused editor's text out over rows by hand as View Format does,
/// under `line:column` numbering, and render a frame.
///
/// Each of `breaks` holds an offset where a layout inlay opens a row and the
/// blanks the inlay gives that row. The file shows as written first, so a
/// one-line file's own View Format draws nothing beside the hand layout.
fn lay_out(h: &mut TestHarness, breaks: &[(usize, usize)]) {
    let ws = h.stoat.active_workspace_mut();
    let buffer = ws.focused_buffer().expect("a focused buffer");
    ws.buffers.set_view_format(buffer, Some(false));
    h.settle();

    let editor = app::focused_editor_mut(&mut h.stoat).expect("a focused editor");
    let inlays = {
        let buffer = editor.display_map.buffer_snapshot();
        breaks
            .iter()
            .map(|&(offset, blanks)| {
                let anchor = buffer.anchor_at(offset, Bias::Right);
                let text = format!("\n{}", " ".repeat(blanks));
                (anchor, text, InlayKind::Layout)
            })
            .collect()
    };
    editor.display_map.splice_inlays(Vec::new(), inlays);
    editor
        .display_map
        .set_gutter_numbering(GutterNumbering::LineColumn);
    h.snapshot();
}

/// `commands` with each batch expanded into the single runs or bars it stands
/// for, so [`marks_at`] reads a gutter's batched numbers and rule.
pub(crate) fn unbatched(commands: Vec<Command>) -> Vec<Command> {
    commands
        .into_iter()
        .flat_map(|command| match command {
            Command::TextRuns(batch) => batch
                .runs
                .into_iter()
                .map(|(col, row, text)| {
                    Command::TextRun(TextRunCommand {
                        col,
                        row,
                        scale: batch.scale,
                        color: batch.color,
                        bg: batch.bg,
                        bold: batch.bold,
                        italic: batch.italic,
                        follow: batch.follow,
                        anchor: batch.anchor,
                        text,
                    })
                })
                .collect(),
            Command::Bars(batch) => batch
                .bars
                .into_iter()
                .map(|(x, y, width, height)| {
                    Command::Bar(BarCommand {
                        x,
                        y,
                        width,
                        height,
                        color: batch.color,
                        occludes: false,
                        hatch: None,
                        radius: 0,
                        corners: 0,
                    })
                })
                .collect(),
            other => vec![other],
        })
        .collect()
}

/// [`COMMENTED_PAIR`] in pixels after `:sort keys` of its object, once the
/// parse of the sorted text lands.
fn sorted_pair() -> TestHarness {
    let mut h = in_pixels(120, "pair.json", COMMENTED_PAIR.as_bytes());
    h.type_keys(": s o r t space k e y s enter");
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.snapshot();
    h
}

/// The gutter marks of the three lines of [`sorted_pair`], as
/// [`gutter_marks`] reads them. The cursor stands on the first line, so the
/// third numbers 2 from it.
fn sorted_pair_marks() -> [GutterMarks; 3] {
    let number = |text: &str, color| (52..68, text.to_string(), color);
    [
        (
            vec![
                number("1", CURSOR_NUMBER),
                (77..93, "\u{25be}".to_string(), ARROW),
                (0..16, "\u{2195}".to_string(), MOVED),
            ],
            vec![(96, 1, GUTTER_RULE)],
        ),
        (
            vec![number("1", MUTED), (0..16, "\u{25b2}".to_string(), WARNING)],
            Vec::new(),
        ),
        (vec![number("2", MUTED)], Vec::new()),
    ]
}
