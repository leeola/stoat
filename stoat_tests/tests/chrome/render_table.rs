use codegraph::SymbolKey;
use crossterm::event::{Event, KeyCode, MouseButton, MouseEventKind};
use lsp_types::{Position, Uri};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
};
use std::{
    ops::{Range, RangeBounds},
    path::{Path, PathBuf},
    str::FromStr,
};
use stoat::{
    EventLoop, action_handlers,
    app::{DEFAULT_KEYMAP, UpdateEffect},
    buffer_lifecycle,
    completion::{self, CompletionItem, CompletionPopup, CompletionSource},
    data_view::{DataFormat, DataKind},
    editor_state::EditorState,
    event_loop,
    input_view::{InputView, SubmitTarget},
    lsp::{
        hover::HoverPopup,
        requests::{CodeActionEntry, CodeActionPicker, RenameInputState},
        signature_help::SignatureHelpPopup,
    },
    pane::View,
    render::{OVERLAY_LANE, TypeScale, completion::completion_popup_layout, content_lane},
    symbol_finder::{SymbolEntry, SymbolPicker},
    table::{
        CellEdit, StripHit, TABLE_RUN_DEBOUNCE, TableBox, TableFocus, TableLayout,
        catalog::{Catalog, CatalogKind},
        write,
    },
    test_fixture::{
        self, mouse_event,
        render_job_list::M1,
        table::{
            FORMATS_RON, FORMATS_YAML, ORDERS_JSON, ORDERS_SQL, SALES_CSV, SALES_SQL, catalog_sql,
        },
    },
    test_harness::{self, TestHarness, keys},
    theme::{Theme, TypeRole, scope},
    theme_colors::{dim_rgb, style_rgb},
};
use stoat_action::{FloatToggle, SaveBuffer, SplitDown, SplitRight, TableView};
use stoat_config::{DataOpen, LineNumbers, TabBarMode};
use stoat_widgets::text_run;
use stoatty_protocol::{
    BACKDROP_PANEL_PROTOCOL, GRID_INSET_PROTOCOL, INK_PROTOCOL, PROTOCOL_VERSION,
    SKETCH_NUDGE_PROTOCOL,
    command::{
        BarCommand, BorderStyle, Command, Edge, GridInsetCommand, PanelCommand, PanelShadow,
        TextRunCommand, decode_stream,
        panel::{CORNER_BOTTOM_LEFT, CORNER_BOTTOM_RIGHT, CORNER_TOP_LEFT, CORNER_TOP_RIGHT},
    },
    window_ipc::{MouseButton as IpcMouseButton, MouseKind, WindowIpcEvent},
};

const ROW_CURSOR: Color = Color::Rgb(1, 2, 3);
const COLUMN_CURSOR: Color = Color::Rgb(4, 5, 6);

/// [`ROW_CURSOR`] and [`COLUMN_CURSOR`] as a stoatty bar carries them.
const ROW_CURSOR_RGB: [u8; 3] = [1, 2, 3];
const COLUMN_CURSOR_RGB: [u8; 3] = [4, 5, 6];

/// ermine_night's raw table ring and Frame Label colors.
const RAW_RING: [u8; 3] = [0x8a, 0x76, 0x50];
const RAW_LABEL: [u8; 3] = [0xc9, 0xb3, 0x83];

/// ermine_night's editor surface, which fills a pixel table's Frame Label box
/// and draws the char under its query's caret.
const SURFACE: [u8; 3] = [0x17, 0x19, 0x1e];

/// ermine_night's Query Editor surface, darker than the editor's.
const QUERY_SURFACE: [u8; 3] = [0x14, 0x16, 0x19];

/// ermine_night's text color, which fills a pixel table's query caret and
/// numbers the caret's line.
const CARET: [u8; 3] = [0xdf, 0xe2, 0xe8];

/// ermine_night's muted text color, which numbers a pixel query's lines.
const MUTED: [u8; 3] = [0x83, 0x8a, 0x98];

/// ermine_night's query result ring and Frame Label colors.
const QUERY_RING: [u8; 3] = [0x5d, 0x4f, 0x73];
const QUERY_LABEL: [u8; 3] = [0xc5, 0x9a, 0xf0];

/// ermine_night's relation ring and Frame Label colors.
const DUCK_RING: [u8; 3] = [0x2f, 0x5a, 0x61];
const DUCK_LABEL: [u8; 3] = [0x6c, 0xc7, 0xd6];

/// ermine_night's box of the Text strip's chip and its rule, the board's
/// divider color.
const STRIP_LINE: [u8; 3] = [0x22, 0x25, 0x2b];

/// ermine_night's gray, which a chip strip's row count reads in.
const GRAY: [u8; 3] = [0xa3, 0xa9, 0xb5];

/// ermine_night's hairline color, which draws the rules beside a chip strip's
/// row count and the ring of an unlit capability.
const HAIRLINE: [u8; 3] = [0x2e, 0x32, 0x3b];

/// The corner label of a query in a raw frame.
const RAW_CORNER: &str = "query \u{b7} Kit \u{b7} raw";

/// The corner label of a query in a query frame.
const QUERY_CORNER: &str = "query \u{b7} Kit \u{b7} query";

/// The corner label of a query in a relation's own frame.
const DUCK_CORNER: &str = "query \u{b7} Kit \u{b7} duckdb";

/// `ui.table.chip.close` under ermine_night, the corner label's color.
const CORNER_INK: [u8; 3] = [0x5b, 0x61, 0x6d];

/// ermine_night's Filter and Sort Chip backgrounds then foregrounds, which
/// tint a pixel query's clause rows and mark their left edges.
const FILTER_CHIP: [[u8; 3]; 2] = [[0x29, 0x25, 0x1b], [0xe8, 0xbd, 0x6a]];
pub(crate) const SORT_CHIP: [[u8; 3]; 2] = [[0x1d, 0x24, 0x33], [0x7f, 0xb0, 0xff]];

/// ermine_night's box then label of a Sink Chip, the board's green over its
/// `tint_ours`.
const SINK_CHIP: [[u8; 3]; 2] = [[0x18, 0x24, 0x1b], [0x8f, 0xd1, 0x8a]];

/// ermine_night's box then word of a Capability Strip entry the table can do,
/// and the word of one it cannot, the disabled gray.
const CAPABILITY_ON: [[u8; 3]; 2] = [[0x1b, 0x2a, 0x2d], [0x6c, 0xc7, 0xd6]];
const CAPABILITY_OFF: [u8; 3] = [0x5b, 0x61, 0x6d];

/// ermine_night's box then word of the view switch's half for the table's
/// layout, then of its other half.
const VIEW_ON: [[u8; 3]; 2] = [[0x3e, 0x43, 0x4e], [0xdf, 0xe2, 0xe8]];
const VIEW_OFF: [[u8; 3]; 2] = [[0x2c, 0x30, 0x39], [0x83, 0x8a, 0x98]];

/// ermine_night's background of a grid's header, the board's `#1b1d22` band
/// under the column names.
const HEADER_BAND: [u8; 3] = [0x1b, 0x1d, 0x22];

/// `ui.table.header.type` under ermine_night, the disabled gray of a column's
/// DuckDB Type Tag.
const HEADER_TYPE: [u8; 3] = [0x5b, 0x61, 0x6d];

/// ermine_night's colors of a grid cell that holds an integer, of one that
/// holds a date, and of an integer in a key column.
const CELL_INT: [u8; 3] = [0xf2, 0xa8, 0x69];
const CELL_DATE: [u8; 3] = [0x8f, 0xd1, 0x8a];
const CELL_KEY: [u8; 3] = [0x83, 0x8a, 0x98];

/// `ui.table.row.number` under ermine_night, the disabled gray.
const ROW_NUMBER: [u8; 3] = [0x5b, 0x61, 0x6d];

/// ermine_night's colors of a tree row's key, of its type, the disabled gray,
/// of a string value, and of its schema note.
const TREE_KEY: [u8; 3] = [0x7f, 0xb0, 0xff];
const TREE_TYPE: [u8; 3] = [0x5b, 0x61, 0x6d];
const TREE_STRING: [u8; 3] = [0x8f, 0xd1, 0x8a];
const TREE_NOTE: [u8; 3] = [0xe8, 0xbd, 0x6a];

/// ermine_night's colors of the dot of a tree row whose value the parse
/// recovered, and of a closed list's preview, the null color.
const TREE_ERROR: [u8; 3] = [0xf2, 0x77, 0x7f];
const TREE_NULL: [u8; 3] = [0x83, 0x8a, 0x98];

/// ermine_night's colors of a tree row's `struct` chip, its word and its
/// box, and of the words of an `enum` chip, a `doc` chip, and an `&anchor`
/// chip.
const TAG_STRUCT: [u8; 3] = [0xc5, 0x9a, 0xf0];
const TAG_STRUCT_BOX: [u8; 3] = [0x2a, 0x22, 0x36];
const TAG_ENUM: [u8; 3] = [0xe8, 0xbd, 0x6a];
const TAG_DOC: [u8; 3] = [0xa3, 0xa9, 0xb5];
const TAG_ALIAS: [u8; 3] = [0x6c, 0xc7, 0xd6];

/// ermine_night's color of a variant's name inside a tree row's value.
const TREE_VARIANT: [u8; 3] = [0xe8, 0xbd, 0x6a];

/// ermine_night's color of the comment that ends a tree row's line, the
/// disabled gray.
const TREE_COMMENT: [u8; 3] = [0x5b, 0x61, 0x6d];

/// ermine_night's color of the note of a tree row's format, the muted gray.
const TREE_FORMAT_NOTE: [u8; 3] = [0x83, 0x8a, 0x98];

/// A YAML stream whose first document merges `base` into `copy` by a merge
/// key whose line ends in a comment.
const COMMENTED_MERGE: &str = "base: &base\n  a: 1\ncopy:\n  <<: *base  # shared\n---\nb: 2\n";

/// A YAML file of four `t` keys, two of their own, then one that overrides
/// the `t` a merge key copies in, then one a merge key copies in. Only the
/// one that overrides holds a string.
const MERGED_TS: &str = "a: &a\n  t: 1\nb:\n  t: 2\nc:\n  <<: *a\n  t: x\nd:\n  <<: *a\n";

/// The schema note on the string among [`MERGED_TS`]'s `t` values.
const MERGED_T_NOTE: &str = "type: string here, number in 3 others";

/// Two records, each with a list of tags, the first list ending in a trailing
/// comma. The comma is the file's one problem, and the table reads the file
/// as its safe fix would repair it.
const TAGS_JSON: &str = r#"[{"id": 1, "tags": ["a",]}, {"id": 2, "tags": []}]"#;

/// A query that leaves three notes over a [`SALES_CSV`] with a word in its `qty`
/// column, one of the row that it skips and two of arithmetic over text.
const THREE_NOTES: &str = "filter qty >= 3 | derive {x = region + 1, y = product + 1}";

/// ermine_night's `ui.table.detail`, the board's fill of an open row's detail
/// block and the accent at its left.
const DETAIL_FILL: [u8; 3] = [0x1b, 0x1d, 0x22];
const DETAIL_ACCENT: [u8; 3] = [0x6c, 0xc7, 0xd6];

/// ermine_night's raised surface, which a Column Menu's box takes, and its
/// list selection's fill, which marks the menu's selected entry.
const RAISED: [u8; 3] = [0x1e, 0x21, 0x27];
const LIST_SELECTED: [u8; 3] = [0x24, 0x35, 0x52];

/// The columns of [`SALES_CSV`], each name with the chars of the longer of it
/// and its widest cell, and whether its values are numbers.
const SALES_COLUMNS: [(&str, u16, bool); 7] = [
    ("order_id", 8, true),
    ("date", 10, false),
    ("region", 6, false),
    ("product", 11, false),
    ("qty", 3, true),
    ("revenue", 7, true),
    ("rep", 3, false),
];

/// A value of 59 chars, past the 40 that a column takes at most.
const LONG_NOTE: &str = "The lamp came with a crack along its base and was sent back";

/// The note of a Structured Text file's strip.
const STRUCTURED_NOTE: &str =
    "every byte as written: no parse notes, fold chips, guides or View Format";

/// ermine_night's words and box of the status row's Data View chip, the
/// board's teal over its dark teal.
const DATA_CHIP_WORDS: [u8; 3] = [0x6c, 0xc7, 0xd6];
const DATA_CHIP_BOX: [u8; 3] = [0x1b, 0x2a, 0x2d];

/// The frames of a raw table, of a query result, and of a relation's own rows
/// under ermine_night.
const RAW: Look = (BorderStyle::Dashed, RAW_RING, RAW_LABEL);
const QUERY: Look = (BorderStyle::Light, QUERY_RING, QUERY_LABEL);
const DUCK: Look = (BorderStyle::Light, DUCK_RING, DUCK_LABEL);

/// A table frame's ring style, ring color, and Frame Label color.
type Look = (BorderStyle, [u8; 3], [u8; 3]);

/// A query caret's block in a scene, as its left, px top, width, and height.
type CaretBlock = (i16, i32, u16, u16);

/// The run of the char a query caret covers, as its left, px top, and text.
type CaretChar = (i16, i32, String);

/// A cursor popup as its name and how a test opens it on an anchor offset.
type PopupOpen = (&'static str, fn(&mut TestHarness, usize));

/// A query gutter's number in a scene, as its left, px top, scale, text, and
/// color.
type GutterNumber = (i16, i32, u16, String, [u8; 3]);

/// A query gutter's rule in a scene, as its left, px top, width, and height.
type GutterRule = (i16, i32, u16, u16);

/// A bar on a pixel query's line in a scene, as its left, px top, width,
/// height, and color.
type QueryBar = (i16, i32, u16, u16, [u8; 3]);

/// A run on a pixel chip strip's line in a scene, as its left, scale, color,
/// and text.
type StripRun = (i16, u16, [u8; 3], String);

/// A bar in a pixel chip strip's band in a scene, as its left, width, px top,
/// height, color, and corner radius.
type StripBar = (i16, u16, i32, u16, [u8; 3], u8);

/// A run on a pixel grid's row in a scene, as its left, color, whether it is
/// bold, and its text.
type GridRun = (i16, [u8; 3], bool, String);

/// A run in the lead of a pixel grid's row in a scene, as its left, color,
/// scale, whether it is bold, and its text.
type LeadRun = (i16, [u8; 3], u16, bool, String);

/// A run on a pixel tree's row in a scene, as its left, color, scale, whether
/// it is bold, and its text.
type TreeRun = (i16, [u8; 3], u16, bool, String);

/// A bar a pixel grid fills its cursor with in a scene, as its color, left, px
/// top, width, and height.
type CursorBar = ([u8; 3], i16, i32, u16, u16);

/// The runs of cells of a frame in one background, as [`runs_of`] lists them,
/// each as its row and its columns.
type CellRuns = Vec<(u16, Range<u16>)>;

/// A bar of a pixel Column Menu in a scene, as its color, whether it occludes,
/// and its left, px top, width, and height.
type MenuBar = ([u8; 3], bool, i16, i32, u16, u16);

/// A run of a pixel Column Menu in a scene, as its left, px top, and text.
type MenuRun = (i16, i32, String);

/// The box of a pixel Import Notice in a scene, as its color, its left, top,
/// width, and height in sixteenths, and its corner radius in px.
type NoticeBar = ([u8; 3], i16, i16, u16, u16, u8);

/// A run of a pixel Import Notice in a scene, as its left, px top, text,
/// color, and whether it is bold.
type NoticeRun = (i16, i32, String, [u8; 3], bool);

/// Opens `text` as the file `name` in `h`, shows it as a table, and renders a
/// frame.
fn shown_as_table(mut h: TestHarness, name: &str, text: &str) -> TestHarness {
    let path = h.write_file(name, text);
    h.open_file(&path);
    if !opens_as_table(name) {
        action_handlers::dispatch(&mut h.stoat, &TableView);
    }
    h.settle();
    h.snapshot();
    h
}

/// [`shown_as_table`] at 120 by 24 with no stoatty scene, so every part of
/// the grid lands in cells with its colors, the Type Tags too.
fn shown_in_cells(name: &str, text: &str) -> TestHarness {
    shown_in_cells_at(120, name, text)
}

/// [`shown_in_cells`] on a terminal `width` cells wide.
fn shown_in_cells_at(width: u16, name: &str, text: &str) -> TestHarness {
    let mut h = TestHarness::with_size(width, 24);
    h.stoat.stoatty = false;
    shown_as_table(h, name, text)
}

/// Opens `stoat.duckdb` under `/test` in `h` rooted there, a database holding
/// what `sql` makes, as [`shown_catalog`] does, then drops its table's catalog,
/// as a view a saved relation or an apply makes holds none, and renders a frame
/// of the table alone.
fn shown_duck(h: TestHarness, sql: &str) -> TestHarness {
    let mut h = shown_catalog(h, sql);
    if let Some(table) = h.stoat.active_workspace_mut().focused_table_mut() {
        table.catalog = None;
    }
    h.settle();
    h.snapshot();
    h
}

/// Opens `stoat.duckdb` under `/test` in `h` rooted there, a database holding
/// what `sql` makes, and renders a frame of its first relation's table beside
/// the database's catalog.
fn shown_catalog(mut h: TestHarness, sql: &str) -> TestHarness {
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
    let path = h.write_file("stoat.duckdb", "");
    h.fake_duck.seed(&path, sql).expect("the database seeds");
    h.open_file(&path);
    h.settle();
    h.snapshot();
    h
}

/// [`shown_catalog`] of [`catalog_sql`]'s database on a terminal `width` cells
/// wide and 24 high, with no stoatty scene.
fn catalog_in_cells_at(width: u16) -> TestHarness {
    let mut h = TestHarness::with_size(width, 24);
    h.stoat.stoatty = false;
    shown_catalog(h, &catalog_sql())
}

/// [`shown_catalog`] of [`catalog_sql`]'s database in `h`, with `returns.csv`
/// beside the database, a csv no table was imported from, so the catalog
/// lists it under the `files` heading.
fn catalog_with_a_file(h: TestHarness) -> TestHarness {
    h.write_file("returns.csv", "order_id,reason\n10241,size\n");
    shown_catalog(h, &catalog_sql())
}

/// [`shown_catalog`] of [`catalog_sql`]'s database on a terminal `width` cells
/// wide and 24 high under ermine_night, on a stoatty that reads pixel rows and
/// inks at a 9 by 18 px cell and the scale 1.
fn catalog_in_pixels(width: u16) -> TestHarness {
    let h = themed(
        TestHarness::with_size(width, 24),
        DEFAULT_KEYMAP,
        "ermine_night",
    );
    shown_catalog(pixel_stoatty(h), &catalog_sql())
}

/// [`shown_duck`] at 120 by 24 with no stoatty scene, as [`shown_in_cells`]
/// shows a file.
fn duck_in_cells(sql: &str) -> TestHarness {
    duck_in_cells_at(120, sql)
}

/// [`duck_in_cells`] on a terminal `width` cells wide.
fn duck_in_cells_at(width: u16, sql: &str) -> TestHarness {
    let mut h = TestHarness::with_size(width, 24);
    h.stoat.stoatty = false;
    shown_duck(h, sql)
}

/// [`shown_duck`] at 120 by 24 under ermine_night, on a stoatty that reads
/// pixel rows and inks, as [`shown_in_pixels`] shows a file.
fn duck_in_pixels(sql: &str) -> TestHarness {
    duck_in_pixels_at(120, sql)
}

/// [`duck_in_pixels`] on a terminal `width` cells wide.
fn duck_in_pixels_at(width: u16, sql: &str) -> TestHarness {
    let h = themed(
        TestHarness::with_size(width, 24),
        DEFAULT_KEYMAP,
        "ermine_night",
    );
    shown_duck(pixel_stoatty(h), sql)
}

/// [`shown_duck`] at the backdrop panel protocol, where stoatty draws a table's
/// frame, as [`shown_framed`] shows a file.
fn framed_duck(sql: &str) -> TestHarness {
    let mut h = TestHarness::default();
    h.stoat.stoatty_protocol = BACKDROP_PANEL_PROTOCOL;
    shown_duck(h, sql)
}

/// [`shown_as_table`] at 120 by 24 under ermine_night, on a stoatty that reads
/// pixel rows and inks at a 9 by 18 px cell and the scale 1, where the table
/// draws as one pixel surface.
fn shown_in_pixels(name: &str, text: &str) -> TestHarness {
    shown_in_pixels_at(120, name, text)
}

/// [`shown_in_pixels`] on a terminal `width` cells wide.
fn shown_in_pixels_at(width: u16, name: &str, text: &str) -> TestHarness {
    let h = TestHarness::with_size(width, 24);
    shown_as_pixel_table(themed(h, DEFAULT_KEYMAP, "ermine_night"), name, text)
}

/// [`shown_in_pixels`] under theme `theme` of the config `src`.
fn shown_in_pixels_under(src: &str, theme: &str, name: &str, text: &str) -> TestHarness {
    let h = themed(TestHarness::with_size(120, 24), src, theme);
    shown_as_pixel_table(h, name, text)
}

/// [`shown_as_table`] in `h` on a stoatty that reads pixel rows and inks at a 9
/// by 18 px cell and the scale 1.
fn shown_as_pixel_table(h: TestHarness, name: &str, text: &str) -> TestHarness {
    shown_as_table(pixel_stoatty(h), name, text)
}

/// [`shown_in_pixels`] over `sales.csv.gz`, [`SALES_CSV`] under gzip.
///
/// A compressed file's cells take no edit, so its Capability Strip keeps
/// `edit` unlit where a plain csv lights every word.
fn gzip_sales_in_pixels() -> TestHarness {
    let h = themed(
        TestHarness::with_size(120, 24),
        DEFAULT_KEYMAP,
        "ermine_night",
    );
    let bytes = test_harness::gzip(SALES_CSV.as_bytes());
    shown_bytes(pixel_stoatty(h), "sales.csv.gz", &bytes)
}

/// `h` on a stoatty that reads pixel rows and inks at a 9 by 18 px cell and
/// the scale 1.
pub(crate) fn pixel_stoatty(mut h: TestHarness) -> TestHarness {
    h.stoat.stoatty = true;
    h.stoat.stoatty_protocol = INK_PROTOCOL;
    h.stoat.surface.cell_pixels = Some((9, 18));
    h.stoat.surface.display_scale = Some(1.0);
    h
}

/// Each command of `h`'s scene but the nudges, with the nudge in force where it
/// stands.
fn placed(h: &TestHarness) -> Vec<([i16; 2], Command)> {
    let mut nudge = [0, 0];
    decode_stream(&h.stoat.surface.apc_scene.all_bytes())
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

/// Each rule across the frame in `h`'s focused pane, a bar one sixteenth of a
/// row tall from the frame's inner left, as its top in the frame's px at an
/// 18 px row, and its color.
fn rules(h: &TestHarness) -> Vec<(u32, [u8; 3])> {
    let area = focused_area(h);
    let rows = i32::from(area.y) * 16..i32::from(area.bottom()) * 16;
    let [.., left] = frame_inner(h);
    placed(h)
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::Bar(bar)
                if bar.height == 1 && bar.x == px_col(left) && rows.contains(&i32::from(bar.y)) =>
            {
                let top = i32::from(bar.y) * 18 / 16 + i32::from(nudge[1]);
                Some((
                    u32::try_from(top).expect("a top inside the frame"),
                    bar.color,
                ))
            },
            _ => None,
        })
        .collect()
}

/// [`shown_in_cells`] under theme `theme` of the config `src`.
fn shown_under(src: &str, theme: &str, name: &str, text: &str) -> TestHarness {
    let mut h = themed(TestHarness::with_size(120, 24), src, theme);
    h.stoat.stoatty = false;
    shown_as_table(h, name, text)
}

/// `h` under theme `theme` of the config `src`.
pub(crate) fn themed(mut h: TestHarness, src: &str, theme: &str) -> TestHarness {
    let (config, _) = stoat_config::parse(src);
    h.stoat.theme = Theme::from_config(&config.expect("the config parses"), theme)
        .expect("the theme loads")
        .into();
    h
}

/// The first `count` rows of `h`'s frame as text, with the cells a stoatty bar
/// covers, which the frame's text draws as `─`, read as blanks.
fn rows(h: &TestHarness, count: usize) -> Vec<String> {
    h.rendered_text()
        .lines()
        .take(count)
        .map(|line| line.replace('\u{2500}', " ").trim_end().to_string())
        .collect()
}

/// The texts of grid row `row` between its runs of two or more blanks, one per
/// column whose text holds no such run.
fn parts(row: &str) -> Vec<&str> {
    row.split("  ")
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect()
}

/// The first `count` rows of `buf` as text, as [`rows`] reads a captured frame,
/// for a frame read straight off one render.
fn frame_rows(buf: &Buffer, count: u16) -> Vec<String> {
    (0..count)
        .map(|y| {
            let line: String = (buf.area.left()..buf.area.right())
                .map(|x| buf[(x, y)].symbol())
                .collect();
            line.replace('\u{2500}', " ").trim_end().to_string()
        })
        .collect()
}

/// A theme over ermine_night that colors the tuple and the alias tag scopes
/// apart, which ermine_night colors alike.
fn tag_theme() -> String {
    format!(
        "{DEFAULT_KEYMAP}\ntheme tags inherits ermine_night {{ \
         ui.table.tree.tag.tuple = {{ fg: \"#010203\", bg: \"#040506\" }}; \
         ui.table.tree.tag.alias = {{ fg: \"#070809\", bg: \"#0a0b0c\" }}; }}",
    )
}

/// A theme over ermine_night that fills the cursor's row in [`ROW_CURSOR`] and
/// its column in [`COLUMN_CURSOR`], colors no other surface takes.
fn cursor_theme() -> String {
    format!(
        "{DEFAULT_KEYMAP}\ntheme marked inherits ermine_night {{ \
         ui.table.row.cursor.bg = \"#010203\"; ui.table.column.cursor.bg = \"#040506\"; }}",
    )
}

/// Each run of cells of `h`'s frame whose background is `bg`, as its row and
/// its columns.
fn runs_of(h: &TestHarness, bg: Color) -> Vec<(u16, Range<u16>)> {
    let buf = h.rendered_buffer();
    let mut runs: Vec<(u16, Range<u16>)> = Vec::new();
    for y in buf.area.top()..buf.area.bottom() {
        for x in (buf.area.left()..buf.area.right()).filter(|&x| buf[(x, y)].bg == bg) {
            match runs.last_mut() {
                Some((row, run)) if *row == y && run.end == x => run.end += 1,
                _ => runs.push((y, x..x + 1)),
            }
        }
    }
    runs
}

/// The [`runs_of`] [`ROW_CURSOR`] and then of [`COLUMN_CURSOR`] in `h`'s frame,
/// the fills a tree draws under [`cursor_theme`].
fn tree_fills(h: &TestHarness) -> (CellRuns, CellRuns) {
    (runs_of(h, ROW_CURSOR), runs_of(h, COLUMN_CURSOR))
}

/// [`shown_bytes`] at the backdrop panel protocol, where stoatty draws a raw
/// table's frame.
fn shown_framed(mut h: TestHarness, name: &str, bytes: &[u8]) -> TestHarness {
    h.stoat.stoatty_protocol = BACKDROP_PANEL_PROTOCOL;
    shown_bytes(h, name, bytes)
}

/// `h` showing the file `name` that holds `bytes` as a table.
fn shown_bytes(mut h: TestHarness, name: &str, bytes: &[u8]) -> TestHarness {
    let path = Path::new("/test").join(name);
    h.fake_fs().insert_file(&path, bytes);
    h.open_file(&path);
    h.settle();
    // A `.gz` name reads on the blocking pool, and the run loop installs it.
    buffer_lifecycle::install_pending_opens(&mut h.stoat);
    if !opens_as_table(name) {
        action_handlers::dispatch(&mut h.stoat, &TableView);
    }
    h.settle();
    h.snapshot();
    h
}

/// Whether the file `name` shows as a table once it opens, as a CSV or TSV
/// file does, where any other data file takes the table key.
fn opens_as_table(name: &str) -> bool {
    DataFormat::of(Path::new(name)).is_some_and(|format| format.kind() == DataKind::Table)
}

/// The dashed panels and the panels in [`QUERY_RING`], and the runs in either
/// frame's label color over the focused pane, that `h`'s scene declares.
///
/// The pane's status row, under its area, draws the source's kind in the label's
/// color too.
fn frame_marks(h: &TestHarness) -> Vec<Command> {
    let bottom = i16::try_from(focused_area(h).bottom()).expect("a small frame") * 16;
    decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter(|command| match command {
            Command::Panel(panel) => {
                panel.style == BorderStyle::Dashed || panel.border == QUERY_RING
            },
            Command::TextRun(run) => {
                [RAW_LABEL, QUERY_LABEL].contains(&run.color) && run.row < bottom
            },
            _ => false,
        })
        .collect()
}

/// The panels in [`DUCK_RING`] and the runs that read `label` that `h`'s scene
/// declares.
///
/// The runs match by their text, since the label's cyan also inks other runs,
/// such as the Data chip's words.
fn duck_marks(h: &TestHarness, label: &str) -> Vec<Command> {
    decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter(|command| match command {
            Command::Panel(panel) => panel.border == DUCK_RING,
            Command::TextRun(run) => run.text == label,
            _ => false,
        })
        .collect()
}

/// The ring and the label's run of a table frame of `look` in `h`'s focused
/// pane whose Frame Label reads `label`.
///
/// The ring takes the pane's area, set in 8 px at the top and 6 px on the
/// other sides. The label's chip ends one cell inside the area's right end,
/// and the run starts one cell into the chip on the area's top row.
fn ring_and_label(h: &TestHarness, look: Look, label: &str) -> [Command; 2] {
    let (style, ring, color) = look;
    let area = focused_area(h);
    let chip = label.chars().count() as u16 + 2;
    let x = area.right() - chip - 1;
    [
        Command::Panel(PanelCommand {
            top: area.y,
            left: area.x,
            width: area.width,
            height: area.height,
            style,
            border: ring,
            corner_radius: 6,
            fill: None,
            shadow: PanelShadow::None_,
            edges: [
                Edge::Inset(8),
                Edge::Inset(6),
                Edge::Inset(6),
                Edge::Inset(6),
            ],
            corners: 0,
            fillets: 0,
            fillet_radius: 2,
            hatch: None,
            above_pools: false,
            backdrop: true,
            anchor: None,
        }),
        Command::TextRun(TextRunCommand {
            col: (x as i16 + 1) * 16,
            row: area.y as i16 * 16,
            scale: h.stoat.theme.type_scale(TypeRole::Small),
            color,
            bg: None,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: label.to_string(),
        }),
    ]
}

/// The area of `h`'s focused pane.
fn focused_area(h: &TestHarness) -> Rect {
    let panes = &h.stoat.active_workspace().panes;
    panes.pane(panes.focus()).area
}

/// The text of `h`'s status row, the last row of its frame, in its runs apart
/// where the bar's fill parts them, which the frame's text draws as `─`.
fn status_runs(h: &TestHarness) -> Vec<String> {
    let text = h.rendered_text();
    let row = text.lines().last().unwrap_or_default();
    row.split('\u{2500}')
        .filter(|run| !run.is_empty())
        .map(str::to_string)
        .collect()
}

/// The text of the cells `cols` of row `y` of `h`'s frame.
fn field(h: &TestHarness, y: u16, cols: Range<u16>) -> String {
    let buf = h.rendered_buffer();
    cols.map(|x| buf[(x, y)].symbol().to_string()).collect()
}

/// The texts of row `y` of the tree in [`shown_in_cells`]'s frame under its
/// four columns, each trimmed at its end.
fn tree_cells(h: &TestHarness, y: u16) -> [String; 4] {
    [6..35, 36..53, 54..77, 78..118].map(|cols| field(h, y, cols).trim_end().to_string())
}

/// The root row and the first record's rows of the tree of [`TAGS_JSON`] in
/// [`shown_in_cells`]'s frame as [`rows`] reads them, each path behind its
/// entry of `marks`.
fn tags_tree(marks: [&str; 4]) -> Vec<String> {
    let parts = [
        ("\u{25be} $", "array \u{b7} 2", ""),
        ("  \u{25be} [0]", "object \u{b7} 2 keys", ""),
        ("      id", "number", "1"),
        ("    \u{25b8} tags", "array \u{b7} 1", "[\"a\"]"),
    ];
    marks
        .into_iter()
        .zip(parts)
        .map(|(mark, (path, kind, value))| {
            let path = format!("      {mark}{path}");
            format!("{path:<36}{kind:<18}{value}")
                .trim_end()
                .to_string()
        })
        .collect()
}

/// The foreground of the cell at `(x, y)` of `h`'s frame.
fn ink(h: &TestHarness, x: u16, y: u16) -> Color {
    h.rendered_buffer()[(x, y)].fg
}

/// The foreground the theme of `h` gives scope `name`.
fn scope_fg(h: &TestHarness, name: &str) -> Color {
    h.stoat
        .theme
        .get(name)
        .fg
        .expect("the scope has a foreground")
}

/// The grid draws a four-cell gutter of row numbers, then each column as wide
/// as its name and Type Tag or its widest cell, a column of numbers flush
/// right, under the Query Editor's one empty line and the chip strip. Inside
/// stoatty the tags draw as small text runs and a hairline rules the header
/// off, which the frame's text draws as `─` past the names.
#[test]
fn the_grid_shows_names_then_rows() {
    let h = shown_as_table(TestHarness::default(), "sales.csv", SALES_CSV);
    let buf = h.rendered_buffer();
    let text = h.rendered_text();

    assert_eq!(
        rows(&h, 6),
        [
            "",
            with_corner("   1", RAW_CORNER, 80).as_str(),
            "  chips and the column menu w\u{2026} 10 rows \
             \u{2502}  sort   filter   group   join   edit",
            "      order_id int  date date   region string  product string  qty int",
            "   1         10241  2026-10-13  west           stoat tee             6",
            "   2         10242  2026-10-12  west           ermine mug            9",
        ],
    );
    assert_eq!(
        text.lines()
            .nth(3)
            .map(|row| row.chars().take(6).collect::<String>()),
        Some(format!(" {}", "\u{2500}".repeat(5))),
        "the hairline under the header's gutter",
    );
    assert_eq!(
        [buf[(6, 3)].modifier, buf[(13, 4)].modifier],
        [Modifier::BOLD, Modifier::empty()],
        "header and first row style",
    );
    let small = h.stoat.theme.type_scale(TypeRole::Small);
    assert_eq!(
        decode_stream(&h.stoat.surface.apc_scene.all_bytes())
            .into_iter()
            .filter_map(|command| match command {
                Command::TextRun(run) if run.row == 48 => Some((run.text, run.scale)),
                _ => None,
            })
            .collect::<Vec<_>>(),
        ["int", "date", "string", "string", "int"].map(|tag| (tag.to_string(), small)),
        "the header's tags as small text runs",
    );
    assert_eq!(
        text.lines()
            .last()
            .map(|row| row.trim_end_matches('\u{2500}')),
        Some(
            " NOR  (unnamed)  data view \u{b7} table  sales.csv  raw csv  7 cols \u{b7} comma \
             \u{b7} header"
        ),
        "status row, its facts cut at the pane's end",
    );
}

/// A result with no rows says why on its first body row, under the header of a
/// CSV, which its document still holds, and under a JSON file's tree header.
#[test]
fn an_empty_result_says_why_on_its_first_row() {
    let rows_of = |name, text| rows(&shown_as_table(TestHarness::default(), name, text), 5);
    let query = with_corner("   1", RAW_CORNER, 80);

    assert_eq!(
        [rows_of("empty.csv", "a,b\n"), rows_of("bad.json", "[{]")],
        [
            [
                "",
                query.as_str(),
                "  chips and the column menu wr\u{2026} 0 rows \
                 \u{2502}  sort   filter   group   join   edit",
                "      a string  b string",
                "  no rows",
            ],
            [
                "",
                query.as_str(),
                "  view  tree   table  chips and the col\u{2026}  \
                 sort   filter   group   join   edit",
                "      path                          type              value",
                "  bad.json: line 1, column 3: missing } for the object on line 1",
            ],
        ],
    );
}

/// A result with no rows writes each wide char of its message in two cells,
/// as the parse error of a file of a wide name reads it. A message longer
/// than its row ends short of a wide char that would cross the row's end.
#[test]
fn an_empty_result_gives_a_wide_char_two_cells() {
    let message =
        |name: &str| rows(&shown_as_table(TestHarness::default(), name, "[{]"), 5).swap_remove(4);
    let long = format!("ab{}.json", "\u{6771}".repeat(40));
    let clipped = format!("  ab{}", "\u{6771} ".repeat(37));

    assert_eq!(
        ["\u{6771}\u{4eac}.json", long.as_str()].map(message),
        [
            "  \u{6771} \u{4eac} .json: line 1, column 3: missing } for the object on line 1",
            clipped.trim_end(),
        ],
    );
}

/// A control char in a file's name draws as its picture wherever a cell
/// shows the name, so the parse error of a file named with an escape reads
/// U+241B and no cell holds the escape itself, the status bar's included.
#[test]
fn a_control_char_in_a_file_name_draws_as_its_picture() {
    let h = shown_in_cells("a\u{1b}b.json", "[{]");

    assert_eq!(
        (rows(&h, 5).swap_remove(4), h.control_cells()),
        (
            "  a\u{241b}b.json: line 1, column 3: missing } for the object on line 1".to_string(),
            0,
        ),
    );
}

/// The date column ends at cell 31, past the frame's column at 30 in a
/// 31-column window, and inside the frame at 32 columns.
#[test]
fn a_column_that_ends_past_the_frame_is_left_off() {
    let header = |width| {
        let h = TestHarness::with_size(width, 24);
        rows(&shown_as_table(h, "sales.csv", SALES_CSV), 4).pop()
    };

    assert_eq!(
        [header(31), header(32)],
        [
            Some("      order_id int".to_string()),
            Some("      order_id int  date date".to_string()),
        ],
    );
}

#[test]
fn rows_stop_above_the_frame() {
    let h = shown_as_table(TestHarness::with_size(80, 5), "sales.csv", SALES_CSV);

    assert_eq!(
        rows(&h, 4),
        [
            "",
            "      order_id int  date date   region string  product string  qty int",
            "   1         10241  2026-10-13  west           stoat tee             6",
            "",
        ],
    );
}

/// Each name is followed by its Type Tag, the kind the reader inferred for
/// the column, on a row that takes the header's surface from end to end. The
/// cursor's column, the first, takes its own fill, so the gap cell read sits
/// after the second column.
#[test]
fn the_header_carries_names_and_type_tags() {
    let h = shown_in_cells("sales.csv", SALES_CSV);
    let surface = h.stoat.theme.get(scope::UI_TABLE_HEADER).bg;
    let bg = |x| Some(h.rendered_buffer()[(x, 3)].bg);

    assert_eq!(
        (rows(&h, 4).pop(), [bg(1), bg(30), bg(118)]),
        (
            Some(
                "      order_id int  date date   region string  product string  qty int  \
                 revenue decimal  rep string"
                    .to_string()
            ),
            [surface; 3],
        ),
    );
}

/// A CSV column with no value in any row keeps the kind its reader inferred,
/// which a JSON column with none would not have. So does a column whose name
/// the header writes in backticks.
#[test]
fn a_csv_column_of_empty_cells_keeps_its_read_tag() {
    let h = shown_in_cells("sparse.csv", "a,b,count\n1,,\n2,,\n");

    assert_eq!(
        rows(&h, 4).pop(),
        Some("      a int  b string  `count` string".to_string()),
    );
}

/// A name and tag too wide for the widest column keep the name and drop the
/// tag.
#[test]
fn a_header_too_wide_for_its_column_drops_its_tag() {
    let name = format!("{}nam", "long_".repeat(7));
    let h = shown_in_cells("wide.csv", &format!("{name}\na\nb\n"));

    assert_eq!(rows(&h, 4).pop(), Some(format!("      {name}")));
}

/// A cell longer than the widest column ends in U+2026 at the column's end.
#[test]
fn a_cell_too_long_for_its_column_ends_in_an_ellipsis() {
    let h = shown_in_cells("note.csv", &format!("note\n{}\n", "x".repeat(50)));

    assert_eq!(
        rows(&h, 5).pop(),
        Some(format!("   1  {}\u{2026}", "x".repeat(39))),
    );
}

/// A column of numbers ends each cell in one column, and a column of text
/// starts each cell in one.
#[test]
fn numbers_align_right_and_text_left() {
    let h = shown_in_cells("sales.csv", SALES_CSV);
    let qty = [6, 9, 4, 2, 10, 11, 10, 9, 9, 11];
    let region = [
        "west", "west", "south", "south", "east", "west", "east", "south", "north", "east",
    ];

    assert_eq!(
        (4..14)
            .map(|y| (field(&h, y, 63..70), field(&h, y, 32..45)))
            .collect::<Vec<_>>(),
        qty.iter()
            .zip(region)
            .map(|(qty, region)| (format!("{qty:>7}"), format!("{region:<13}")))
            .collect::<Vec<_>>(),
    );
}

/// A wide char takes two cells of its grid cell, so the char after it stands
/// at its own column. A column is as wide as the cells its text takes, so a
/// cell wider than its header pushes the next column right.
#[test]
fn a_wide_char_takes_two_cells_of_its_grid_cell() {
    let first_row = |city: &str| {
        let h = shown_in_cells("cities.csv", &format!("city,n\n{city},1\n"));
        rows(&h, 5).pop()
    };
    let tokyo = "\u{6771} \u{4eac} ";

    assert_eq!(
        [
            first_row("\u{6771}\u{4eac}x"),
            first_row(&format!("{}x", "\u{6771}\u{4eac}".repeat(3))),
        ],
        [
            Some(format!("   1  {tokyo}x            1")),
            Some(format!("   1  {}x      1", tokyo.repeat(3))),
        ],
    );
}

/// A name and a cell too wide for the widest column end in U+2026 inside it,
/// by the cells their wide chars take.
#[test]
fn a_wide_text_too_long_for_its_column_ends_in_an_ellipsis_inside_it() {
    let long = "\u{6771}\u{4eac}".repeat(13);
    let h = shown_in_cells("cities.csv", &format!("{long},n\n{long},1\n"));
    let cut = format!("{}\u{6771} \u{2026}", "\u{6771} \u{4eac} ".repeat(9));

    assert_eq!(
        rows(&h, 5).split_off(3),
        [
            format!("      `{cut}  n int"),
            format!("   1  {cut}       1")
        ],
    );
}

/// A column of numbers stands a wide char's cells flush right, its header's
/// name and a stray string among its numbers alike. The name is no plain name,
/// so it reads in backticks.
#[test]
fn a_number_column_stands_a_wide_char_flush_right() {
    let tokyo = "\u{6771}\u{4eac}";
    let numbers: String = (1..10).map(|n| format!("{n}\n")).collect();
    let h = shown_in_cells("cities.csv", &format!("{tokyo}\n{numbers}{tokyo}\n"));

    assert_eq!(
        [3, 4, 13].map(|y| field(&h, y, 6..16)),
        [
            "`\u{6771} \u{4eac} ` int",
            "         1",
            "    \"\u{6771} \u{4eac} \"",
        ],
    );
}

/// A line break in a grid cell draws as its picture in a cell of its own,
/// which its column's width counts, so no control char reaches the terminal.
#[test]
fn a_control_char_in_a_grid_cell_draws_as_its_picture() {
    let h = shown_in_cells("note.csv", "x,n\n\"ab\ncd\nef\ngh\",1\n");

    assert_eq!(
        (rows(&h, 5).split_off(3), h.control_cells()),
        (
            vec![
                "      x string     n int".to_string(),
                "   1  ab\u{240a}cd\u{240a}ef\u{240a}gh      1".to_string(),
            ],
            0,
        ),
    );
}

/// An integer, a string, a date, and a decimal each take their own scope's
/// color, under a theme whose decimals differ from its text, which
/// ermine_night's do not.
#[test]
fn cells_take_their_kind_color() {
    let src = format!(
        "{DEFAULT_KEYMAP}\ntheme numbered inherits ermine_night {{ \
         ui.table.cell.number.fg = \"#010203\"; }}",
    );
    let h = shown_under(&src, "numbered", "sales.csv", SALES_CSV);

    assert_eq!(
        [
            ink(&h, 69, 4),
            ink(&h, 32, 4),
            ink(&h, 20, 4),
            ink(&h, 81, 4)
        ],
        [
            scope::UI_TABLE_CELL_INT,
            scope::UI_TABLE_CELL_STRING,
            scope::UI_TABLE_CELL_DATE,
            scope::UI_TABLE_CELL_NUMBER,
        ]
        .map(|name| scope_fg(&h, name)),
    );
}

/// A column of whole numbers that never repeat, the sales table's `order_id`,
/// draws every cell in the key color, the board's muted gray, while `qty`,
/// whose numbers repeat, keeps the int color.
#[test]
fn a_key_column_reads_muted() {
    let h = shown_in_cells("sales.csv", SALES_CSV);
    let inks = |x| (4..14).map(|y| ink(&h, x, y)).collect::<Vec<_>>();

    assert_eq!(
        [inks(13), inks(69)],
        [CELL_KEY, CELL_INT].map(|[r, g, b]| vec![Color::Rgb(r, g, b); 10]),
    );
}

/// A word in a column the reader read as integers takes the mixed color and
/// its quotes, and the column's tag stays `int`.
#[test]
fn a_stray_cell_takes_the_mixed_color() {
    let h = shown_in_cells("sales.csv", &SALES_CSV.replacen(",6,", ",n/a,", 1));

    assert_eq!(
        (field(&h, 4, 63..70), ink(&h, 67, 4), field(&h, 3, 63..70)),
        (
            "  \"n/a\"".to_string(),
            scope_fg(&h, scope::UI_TABLE_CELL_MIXED),
            "qty int".to_string(),
        ),
    );
}

/// A record with no value at a column's path draws a dash there in the grid,
/// and a null reads `null`, both in the null color.
#[test]
fn a_missing_cell_draws_a_dash() {
    let mut h = shown_in_cells("orders.json", ORDERS_JSON);
    h.type_keys("t");
    h.snapshot();
    let null = scope_fg(&h, scope::UI_TABLE_CELL_NULL);

    assert_eq!(
        (
            field(&h, 5, 91..95),
            ink(&h, 91, 5),
            field(&h, 6, 91..95),
            ink(&h, 91, 6),
        ),
        ("\u{2014}   ".to_string(), null, "null".to_string(), null),
    );
}

/// A string in a column of numbers keeps its quotes and draws in the mixed
/// color, so its stray type reads at a glance, where the column's numbers
/// read bare in the number color. The `total` column ends at 119, its
/// numbers flush right, on a screen wide enough to show it whole.
#[test]
fn a_stray_string_keeps_its_quotes() {
    let mut h = TestHarness::with_size(130, 24);
    h.stoat.stoatty = false;
    let mut h = shown_as_table(h, "orders.json", ORDERS_JSON);
    h.type_keys("t");
    h.snapshot();
    let number = scope_fg(&h, scope::UI_TABLE_CELL_NUMBER);
    let mixed = scope_fg(&h, scope::UI_TABLE_CELL_MIXED);

    assert_eq!(
        (
            field(&h, 4, 112..119),
            ink(&h, 114, 4),
            field(&h, 5, 112..119),
            ink(&h, 112, 5),
        ),
        (
            "  52.00".to_string(),
            number,
            "\"59.00\"".to_string(),
            mixed
        ),
    );
}

/// A list cell of a file's table shows its count, as `[2]` for an order of two
/// items, and a column of lists stands its counts flush right, as a column of
/// numbers does.
///
/// The `items` column runs from 79 to 88, as wide as its header `items list`,
/// so the header and each count end at cell 88.
#[test]
fn a_list_column_aligns_right() {
    let mut h = shown_in_cells("orders.json", ORDERS_JSON);
    h.type_keys("t");
    h.snapshot();

    assert_eq!(
        (3..7).map(|y| field(&h, y, 79..89)).collect::<Vec<_>>(),
        ["items list", "       [2]", "       [1]", "       [3]"],
    );
}

/// A record's fields head the grid as Path Columns, each headed by its path,
/// as `customer.name` and `customer.tier` are.
#[test]
fn path_columns_head_the_grid() {
    let mut h = shown_in_cells("orders.json", ORDERS_JSON);
    h.type_keys("t");
    h.snapshot();

    assert_eq!(
        [field(&h, 3, 35..48), field(&h, 3, 57..70)],
        ["customer.name", "customer.tier"],
    );
}

/// Under its root row the tree reads each record's fields as rows of a label,
/// a type, and a value, a closed record or list as a preview, and a key some
/// records lack with its schema note.
#[test]
fn the_tree_draws_path_type_value_and_schema() {
    let h = shown_in_cells("orders.json", ORDERS_JSON);

    assert_eq!(
        [3, 5, 6, 7, 8, 9, 10, 11].map(|y| tree_cells(&h, y)),
        [
            ["path", "type", "value", "schema"],
            ["  \u{25be} [0]", "object \u{b7} 6 keys", "", ""],
            ["      order_id", "number", "10241", ""],
            ["      status", "string", "\"paid\"", ""],
            [
                "    \u{25b8} customer",
                "object \u{b7} 2 keys",
                "{\u{2026}}",
                ""
            ],
            [
                "    \u{25b8} items",
                "array \u{b7} 2",
                "[{\u{2026}}, {\u{2026}}]",
                ""
            ],
            [
                "      coupon",
                "string",
                "\"ERM10\"",
                "\u{25b2} only in 2 of 3"
            ],
            ["      total", "number", "52.00", ""],
        ]
        .map(|row| row.map(String::from)),
    );
}

/// A tree in cells in a pane too narrow for its columns cuts the one that
/// reaches the pane's edge and draws none after it.
///
/// The value column starts at cell 54, and a 60 cell terminal's last two cells
/// stay blank, so the column's name and the coupon's value keep 3 chars and
/// U+2026, and the coupon's schema note draws nowhere.
#[test]
fn a_narrow_tree_in_cells_cuts_its_columns_at_the_edge() {
    let h = shown_in_cells_at(60, "orders.json", ORDERS_JSON);
    let shown = rows(&h, 11);
    let row = |path: &str, kind: &str, value: &str| format!("{path:<36}{kind:<18}{value}");

    assert_eq!(
        [&shown[3], &shown[10]],
        [
            &row("      path", "type", "val\u{2026}"),
            &row("            coupon", "string", "\"ER\u{2026}"),
        ],
    );
}

/// The tree opens under a root row that reads `$`, the path of the whole
/// result, typed as an array of the result's 3 records. The root row draws no
/// value and no note, and each record's row stands two cells right of it.
#[test]
fn the_tree_opens_under_a_root_row() {
    let h = shown_in_cells("orders.json", ORDERS_JSON);
    let row = |path: &str, kind: &str| format!("{:<36}{kind}", format!("      {path}"));

    assert_eq!(
        rows(&h, 6)[4..],
        [
            row("\u{25be} $", "array \u{b7} 3"),
            row("  \u{25be} [0]", "object \u{b7} 6 keys"),
        ],
    );
}

/// A lone record's tree draws the record as its root row, `$` tagged `struct`
/// and typed by the struct's name, and its fields one level in, each label in
/// the key color.
#[test]
fn a_lone_record_draws_under_its_own_root_row() {
    let h = shown_in_cells("theme.ron", "Theme(name: \"a\", dim: 0.5)\n");

    assert_eq!(
        ([4, 5].map(|y| tree_cells(&h, y)), ink(&h, 10, 5)),
        (
            [
                ["\u{25be} $ struct", "Theme", "", ""],
                ["    name", "string", "\"a\"", ""],
            ]
            .map(|row| row.map(String::from)),
            scope_fg(&h, scope::UI_TABLE_TREE_KEY),
        ),
    );
}

/// A YAML stream's tree has no root row, so its first document draws on the
/// body's first row at the path column's first cell, each labeled U+2014,
/// tagged `doc`, and typed by its place in the stream. No Path Column reads a
/// stream, so a key one document lacks draws no note.
#[test]
fn a_yaml_stream_draws_its_documents_on_the_first_body_row() {
    let h = shown_in_cells("ci.yaml", "a: 1\n---\nb: 2\n");

    assert_eq!(
        [4, 5, 6, 7].map(|y| tree_cells(&h, y)),
        [
            ["\u{25be} \u{2014} doc", "document 1 of 2", "", ""],
            ["    a", "int", "1", ""],
            ["\u{25be} \u{2014} doc", "document 2 of 2", "", ""],
            ["    b", "int", "2", ""],
        ]
        .map(|row| row.map(String::from)),
    );
}

/// A RON struct's row reads its `struct` tag one cell after its label, the
/// root's too, each cell of the word in the foreground and the background of
/// the struct tag's scope.
#[test]
fn a_struct_row_reads_its_tag_after_its_key() {
    let h = shown_in_cells("theme.ron", FORMATS_RON);
    let style = h.stoat.theme.get(scope::UI_TABLE_TREE_TAG_STRUCT);
    let buf = h.rendered_buffer();
    let colors: Vec<_> = (10..16).map(|x| (buf[(x, 4)].fg, buf[(x, 4)].bg)).collect();

    assert_eq!(
        (tree_cells(&h, 4)[0].clone(), colors),
        (
            "\u{25be} $ struct".to_string(),
            vec![
                (
                    style.fg.expect("a word color"),
                    style.bg.expect("a box color")
                );
                6
            ],
        ),
    );
}

/// Each tag reads its word in its own scope's colors, a variant's `enum`, a
/// tuple's `tuple`, and a YAML anchor's `&anchor` and alias's `*alias`, the
/// last two in the one alias scope.
#[test]
fn each_tag_reads_in_its_scope_colors() {
    let shown = |name: &str, text: &str| {
        let mut h = themed(TestHarness::with_size(120, 24), &tag_theme(), "tags");
        h.stoat.stoatty = false;
        shown_as_table(h, name, text)
    };
    let (ron, yaml) = (
        shown("theme.ron", FORMATS_RON),
        shown("ci.yaml", "a: &x 1\nb: *x\n"),
    );
    let chip = |h: &TestHarness, x: u16, y: u16| {
        let cell = &h.rendered_buffer()[(x, y)];
        (tree_cells(h, y)[0].clone(), (cell.fg, cell.bg))
    };
    let colors = |name: &str| {
        let style = ron.stoat.theme.get(name);
        (
            style.fg.expect("a word color"),
            style.bg.expect("a box color"),
        )
    };
    let (alias, tuple) = (
        colors(scope::UI_TABLE_TREE_TAG_ALIAS),
        colors(scope::UI_TABLE_TREE_TAG_TUPLE),
    );

    assert_eq!(
        [
            chip(&ron, 17, 9),
            chip(&ron, 17, 10),
            chip(&yaml, 12, 5),
            chip(&yaml, 12, 6),
        ],
        [
            ("    accent enum", colors(scope::UI_TABLE_TREE_TAG_ENUM)),
            ("    gutter tuple", tuple),
            ("    a &anchor", alias),
            ("    b *alias", alias),
        ]
        .map(|(path, colors)| (path.to_string(), colors)),
    );
}

/// A theme that sets no tag scope reads a tag's word in the `ui.text`
/// foreground on the row's own background, with no box.
#[test]
fn a_theme_with_no_tag_scope_reads_tags_in_the_text_color() {
    let src = format!("{DEFAULT_KEYMAP}\ntheme bare {{ ui.text.fg = \"#010203\"; }}");
    let mut h = themed(TestHarness::with_size(120, 24), &src, "bare");
    h.stoat.stoatty = false;
    let h = shown_as_table(h, "theme.ron", "Theme(name: \"a\")\n");
    let buf = h.rendered_buffer();
    let colors: Vec<_> = (10..16).map(|x| (buf[(x, 4)].fg, buf[(x, 4)].bg)).collect();

    assert_eq!(
        (tree_cells(&h, 4)[0].clone(), colors),
        (
            "\u{25be} $ struct".to_string(),
            vec![(Color::Rgb(1, 2, 3), buf[(9, 4)].bg); 6],
        ),
    );
}

/// A tag needs a blank cell and its word inside the path column after its
/// row's label. A label one cell longer than that leaves the tag out and
/// keeps the whole column.
#[test]
fn a_tag_with_no_room_after_its_label_is_left_out() {
    let text = "Theme(abcdefghijklmnopq: Panel(r: 1), abcdefghijklmnopqr: Panel(r: 1))\n";
    let h = shown_in_cells("theme.ron", text);

    assert_eq!(
        [5, 7].map(|y| tree_cells(&h, y)[0].clone()),
        [
            "  \u{25be} abcdefghijklmnopq struct",
            "  \u{25be} abcdefghijklmnopqr",
        ],
    );
}

/// A tuple variant's value reads its name in `ui.table.tree.variant`, its
/// parentheses and its comma in `ui.table.cell.null`, and its numbers in
/// `ui.table.cell.int`. Its row ends in the note `tuple variant`, past the
/// cells that split a tree of records into its value and schema columns.
#[test]
fn a_tuple_variant_colors_its_name_its_numbers_and_its_brackets() {
    let mut h = shown_in_cells("theme.ron", FORMATS_RON);
    h.type_keys("j j j l");
    h.snapshot();
    let [name, punct, number] = [
        scope::UI_TABLE_TREE_VARIANT,
        scope::UI_TABLE_CELL_NULL,
        scope::UI_TABLE_CELL_INT,
    ]
    .map(|id| scope_fg(&h, id));

    assert_eq!(
        (
            tree_cells(&h, 10),
            (54..66).map(|x| ink(&h, x, 10)).collect::<Vec<_>>(),
        ),
        (
            ["        shadow enum", "", "Drop(14, 32)  tuple var", "ant"].map(String::from),
            vec![
                name, name, name, name, punct, number, number, punct, punct, number, number, punct,
            ],
        ),
    );
}

/// A leaf row reads the comment that ends its line one blank cell after its
/// value, in `ui.text.disabled`, and its value keeps its own color.
#[test]
fn a_comment_follows_its_value_in_the_disabled_color() {
    let mut h = shown_in_cells("ci.yaml", FORMATS_YAML);
    h.type_keys("j j l j l");
    h.snapshot();
    let [string, comment] = ["syntax.string", scope::UI_TEXT_DISABLED].map(|id| scope_fg(&h, id));

    assert_eq!(
        (
            field(&h, 11, 54..118).trim_end().to_string(),
            [77].into_iter()
                .chain(79..91)
                .map(|x| ink(&h, x, 11))
                .collect::<Vec<_>>(),
        ),
        (
            "\"cargo test --workspace\" # all crates".to_string(),
            [vec![string], vec![comment; 12]].concat(),
        ),
    );
}

/// A comment cut short by its value column keeps its first char and U+2026,
/// and one with room for fewer than two chars is left out.
#[test]
fn a_comment_short_of_room_ends_in_an_ellipsis_or_is_left_out() {
    let [fits, full] = [17, 18].map(|chars| format!("\"{}\"", "a".repeat(chars)));
    let h = shown_in_cells("list.jsonc", &commented_pair(&fits, &full));

    assert_eq!(
        [6, 9].map(|y| tree_cells(&h, y)[2].clone()),
        [format!("{fits} /\u{2026}"), full],
    );
}

/// A JSONC array of two records whose `a` reads `first` and then `second`,
/// each ending its line in the comment `// c`.
fn commented_pair(first: &str, second: &str) -> String {
    format!("[{{\"a\": {first}, // c\n  \"b\": 1}},\n {{\"a\": {second}, // c\n  \"b\": 1}}]\n")
}

/// A tree row gives each wide char of its key, its value, and its comment two
/// cells, so the char after one stands at its own column. A key's tag stands a
/// blank cell past both cells of its last char.
#[test]
fn a_tree_row_gives_a_wide_char_two_cells() {
    let tokyo = "\u{6771}\u{4eac}";
    let jsonc = shown_in_cells(
        "list.jsonc",
        &format!("[{{\"{tokyo}\": \"{tokyo}x\", // {tokyo}x\n  \"b\": 1}}]\n"),
    );
    let yaml = shown_in_cells("city.yaml", &format!("{tokyo}: &a 1\n"));
    let wide = "\u{6771} \u{4eac}";

    assert_eq!(
        (tree_cells(&jsonc, 6), tree_cells(&yaml, 5)[0].clone()),
        (
            [
                format!("      {wide}"),
                "string".to_string(),
                format!("\"{wide} x\" // {wide} x"),
                String::new(),
            ],
            format!("    {wide}  &anchor"),
        ),
    );
}

/// A row's format note stands two blank cells past both cells of its
/// comment's last wide char.
#[test]
fn a_note_stands_past_a_wide_comment() {
    let h = shown_in_cells(
        "theme.ron",
        "Theme(shadow: Tucked, // \u{6771}\u{4eac}\n)\n",
    );

    assert_eq!(
        field(&h, 5, 54..119).trim_end(),
        "Tucked // \u{6771} \u{4eac}   unit variant",
    );
}

/// A tree's key, value, and comment wider than their room by the cells their
/// wide chars take end in U+2026 inside it.
#[test]
fn a_wide_tree_text_past_its_room_ends_in_an_ellipsis_inside_it() {
    let long = "\u{6771}".repeat(12);
    let h = shown_in_cells(
        "list.jsonc",
        &format!("[{{\"{long}\": \"{long}\",\n  \"b\": 1 // {long}\n}}]\n"),
    );
    let wide = |count: usize| "\u{6771} ".repeat(count);

    assert_eq!(
        [(6, 0), (6, 2), (7, 2)].map(|(y, column)| tree_cells(&h, y)[column].clone()),
        [
            format!("      {}\u{2026}", wide(10)),
            format!("\"{}\u{2026}", wide(10)),
            format!("1 // {}\u{2026}", wide(8)),
        ],
    );
}

/// A row ends in its format's note two blank cells after its value, in
/// `ui.text.muted`, and an open row, which reads no value, starts the note
/// two blank cells into its value column.
#[test]
fn a_note_reads_muted_after_its_value_in_cells() {
    let mut h = shown_in_cells("theme.ron", FORMATS_RON);
    h.type_keys("j j l");
    h.snapshot();
    let muted = scope_fg(&h, scope::UI_TEXT_MUTED);
    let read = |y: u16, note: Range<u16>| {
        (
            field(&h, y, 54..119).trim_end().to_string(),
            note.map(|x| ink(&h, x, y)).collect::<Vec<_>>(),
        )
    };

    assert_eq!(
        [read(7, 56..78), read(9, 62..74)],
        [
            ("  key is an enum variant".to_string(), vec![muted; 22]),
            ("Tucked  unit variant".to_string(), vec![muted; 12]),
        ],
    );
}

/// A note follows the comment after a row's value two blank cells after the
/// comment, in a YAML stream's tree as in a lone record's.
#[test]
fn a_note_follows_a_comment_in_cells() {
    let mut h = shown_in_cells("ci.yaml", COMMENTED_MERGE);
    h.type_keys("j j l");
    h.snapshot();

    assert_eq!(
        [7, 8].map(|y| field(&h, y, 54..119).trim_end().to_string()),
        [
            "*base # shared  keys merged in below".to_string(),
            "1  from *base".to_string(),
        ],
    );
}

/// A note cut short by the body's right keeps what fits and ends in U+2026,
/// and a value that fills its column leaves no room for one.
#[test]
fn a_note_short_of_room_ends_in_an_ellipsis_or_is_left_out() {
    let [short, full] = [18, 20].map(ones_variant);
    let value = |variant: &str| {
        let h = shown_in_cells("theme.ron", &format!("(v: {variant})\n"));
        field(&h, 5, 54..119).trim_end().to_string()
    };
    let read = [short.as_str(), full.as_str()].map(value);

    assert_eq!(read, [format!("{short}  tupl\u{2026}"), full]);
}

/// A tree of a query's rows reads a row's format note in its `schema`
/// column, in `ui.text.muted`, and a row with a schema note reads that note
/// there instead.
#[test]
fn a_list_tree_reads_a_note_in_its_schema_column() {
    let mut h = shown_in_cells("ci.yaml", MERGED_TS);
    ran_query(&mut h, "at **.t");
    let [muted, note] =
        [scope::UI_TEXT_MUTED, scope::UI_TABLE_TREE_NOTE].map(|id| scope_fg(&h, id));

    assert_eq!(
        [7, 8].map(|y| (tree_cells(&h, y)[3].clone(), ink(&h, 78, y))),
        [
            (format!("\u{25b2} {MERGED_T_NOTE}"), note),
            ("from *a".to_string(), muted),
        ],
    );
}

/// The tuple variant `Drop` over `ones` elements that each read `1`.
fn ones_variant(ones: usize) -> String {
    format!("Drop({})", vec!["1"; ones].join(", "))
}

/// A lone record's or a YAML stream's tree in cells reads `path`, `type`,
/// and `value` over its columns and no `schema`. Its value takes the 64
/// cells from the value column to the body's right, so a value one longer
/// ends in U+2026 there.
#[test]
fn a_lone_record_or_stream_tree_has_no_schema_column() {
    let value = format!("\"{}\"", "a".repeat(63));
    let ron = shown_in_cells("theme.ron", &format!("Theme(name: {value})\n"));
    let yaml = shown_in_cells("ci.yaml", &format!("name: {value}\n---\nb: 2\n"));
    let header = ["path", "type", "value", ""].map(String::from);
    let cut = format!("\"{}\u{2026} ", "a".repeat(62));

    assert_eq!(
        [&ron, &yaml].map(|h| (tree_cells(h, 3), field(h, 5, 54..119))),
        [(header.clone(), cut.clone()), (header, cut)],
    );
}

/// A tree over a file with a problem leads each row with a mark column, the
/// root's too, so every label stands two cells right of a clean file's. The
/// rows of the values the parse recovered, the list that ended in a trailing
/// comma and the record around it, hold a dot there in `ui.diagnostic.error`.
#[test]
fn a_recovered_tree_row_opens_with_a_red_dot() {
    let h = shown_in_cells("tags.json", TAGS_JSON);

    assert_eq!(
        (rows(&h, 8)[4..].to_vec(), ink(&h, 6, 7)),
        (
            tags_tree(["  ", "\u{25cf} ", "  ", "\u{25cf} "]),
            scope_fg(&h, scope::UI_DIAGNOSTIC_ERROR),
        ),
    );
}

/// The same records with no trailing comma hold no problem, so their tree
/// draws no mark column and each label keeps its cells.
#[test]
fn a_clean_file_draws_no_mark_column() {
    let h = shown_in_cells("tags.json", &TAGS_JSON.replace(",]", "]"));

    assert_eq!(rows(&h, 8)[4..], tags_tree([""; 4]));
}

/// A marked tree gives each label two cells less room, so a key that a clean
/// tree's path column holds whole ends in U+2026 once a trailing comma marks
/// the tree.
#[test]
fn a_marked_tree_cuts_a_label_two_cells_sooner() {
    let key = "k".repeat(21);
    let label = |text: String| tree_cells(&shown_in_cells("long.json", &text), 6)[0].clone();

    assert_eq!(
        [
            label(format!("[{{\"{key}\": 1}}]")),
            label(format!("[{{\"{key}\": 1,}}]")),
        ],
        [
            format!("      {key}"),
            format!("        {}\u{2026}", &key[..19])
        ],
    );
}

/// A tree pane with room inside its frame for its header alone draws no root
/// row on the frame under the header.
#[test]
fn a_tree_with_no_body_rows_draws_no_root() {
    let mut h = TestHarness::with_size(120, 4);
    h.stoat.stoatty = false;
    let h = shown_as_table(h, "orders.json", ORDERS_JSON);
    let header = format!("{:<36}{:<18}{:<24}schema", "      path", "type", "value");

    assert_eq!(rows(&h, 3), [String::new(), header, String::new()]);
}

/// A tree draws its root's `$` and a record's place in the text color, a key
/// in the key color, a type in the header's type color, a string in the
/// theme's string color, a number in the int color, a closed record in the
/// null color, and a schema note in the note color.
#[test]
fn the_tree_colors_each_part() {
    let h = shown_in_cells("orders.json", ORDERS_JSON);

    assert_eq!(
        [
            ink(&h, 8, 4),
            ink(&h, 36, 4),
            ink(&h, 10, 5),
            ink(&h, 12, 6),
            ink(&h, 36, 6),
            ink(&h, 54, 7),
            ink(&h, 54, 6),
            ink(&h, 54, 8),
            ink(&h, 78, 10),
        ],
        [
            scope::UI_TEXT,
            scope::UI_TABLE_HEADER_TYPE,
            scope::UI_TEXT,
            scope::UI_TABLE_TREE_KEY,
            scope::UI_TABLE_HEADER_TYPE,
            "syntax.string",
            scope::UI_TABLE_CELL_INT,
            scope::UI_TABLE_CELL_NULL,
            scope::UI_TABLE_TREE_NOTE,
        ]
        .map(|name| scope_fg(&h, name)),
    );
}

/// A JSON table's strip reads `view` and the `tree` and `table` chips after
/// its query's chips, the shown layout's chip on the on fill and the other on
/// the off fill, and `t` swaps the fills.
#[test]
fn the_view_chips_show_the_layout() {
    let mut h = shown_in_cells("orders.json", ORDERS_JSON);
    let fills = |h: &TestHarness| {
        let buf = h.rendered_buffer();
        (buf[(8, 2)].bg, buf[(15, 2)].bg)
    };
    let tree = fills(&h);
    h.type_keys("t");
    h.snapshot();
    let fill = |name| h.stoat.theme.get(name).bg.expect("a chip fill");
    let (on, off) = (
        fill(scope::UI_TABLE_VIEW_ON),
        fill(scope::UI_TABLE_VIEW_OFF),
    );

    assert_eq!(
        (field(&h, 2, 2..21), tree, fills(&h)),
        ("view  tree   table ".to_string(), (on, off), (off, on)),
    );
}

/// A theme with no header style draws the names bold in its text color.
#[test]
fn a_theme_without_a_header_style_draws_bold_names() {
    let h = shown_under("theme bare { }", "bare", "sales.csv", SALES_CSV);

    assert_eq!(h.rendered_buffer()[(6, 3)].modifier, Modifier::BOLD);
}

/// Each row's number stands right-aligned in the gutter, from 1.
#[test]
fn rows_are_numbered_from_one() {
    let h = shown_in_cells("sales.csv", SALES_CSV);

    assert_eq!(
        (4..14).map(|y| field(&h, y, 1..5)).collect::<Vec<_>>(),
        (1..=10).map(|n| format!("{n:>3} ")).collect::<Vec<_>>(),
    );
}

/// With the cursor on the second row of the date column, whose cells run from
/// 19 to 30 after the gutter, the row fills from the gutter to the frame, and
/// the column's header cell and the cursor's own cell take the column color.
#[test]
fn the_cursor_row_and_column_header_are_filled() {
    let mut h = shown_under(&cursor_theme(), "marked", "sales.csv", SALES_CSV);
    h.type_keys("j l");
    h.snapshot();

    assert_eq!(
        (runs_of(&h, ROW_CURSOR), runs_of(&h, COLUMN_CURSOR)),
        (
            vec![(5, 1..19), (5, 31..119)],
            vec![(3, 19..31), (5, 19..31)]
        ),
    );
}

/// A cursor on the row numbers fills its row from the gutter to the frame,
/// and neither the cell nor the header of the column it left.
#[test]
fn the_cursor_on_the_row_numbers_fills_no_cell() {
    let mut h = TestHarness::with_size(120, 24);
    h.stoat.stoatty = false;
    let mut h = shown_duck(themed(h, &cursor_theme(), "marked"), ORDERS_SQL);
    h.type_keys("h");
    h.snapshot();

    assert_eq!(
        (runs_of(&h, ROW_CURSOR), runs_of(&h, COLUMN_CURSOR)),
        (vec![(4, 1..119)], Vec::new()),
    );
}

/// A tree cursor on a row no Path Column reads, as a record's own row or its
/// `customer` record's, fills that row alone from the gutter to the frame, and
/// `j j j` moves the fill from the first record down to its `customer`.
#[test]
fn the_tree_cursor_row_is_filled() {
    let mut h = shown_under(&cursor_theme(), "marked", "orders.json", ORDERS_JSON);
    let top = tree_fills(&h);
    h.type_keys("j j j");
    h.snapshot();

    assert_eq!(
        (top, tree_fills(&h)),
        ((vec![(5, 1..119)], vec![]), (vec![(8, 1..119)], vec![])),
    );
}

/// A tree cursor on a row a Path Column reads marks each shown row of that
/// column from the gutter to the frame in the column cursor's fill, its own
/// row among them, and fills no row in the row cursor's.
///
/// With the cursor on the first record's `status`, the `status` rows of all
/// three records are marked, and the marks go while the Query Editor holds
/// the keys.
#[test]
fn rows_of_the_cursors_key_are_marked_across_records() {
    let mut h = shown_under(&cursor_theme(), "marked", "orders.json", ORDERS_JSON);
    let mut fills = Vec::new();
    for keys in ["j j", "Tab"] {
        h.type_keys(keys);
        h.snapshot();
        fills.push(tree_fills(&h));
    }

    let status = vec![(7, 1..119), (14, 1..119), (20, 1..119)];
    assert_eq!(fills, [(vec![], status), (vec![], vec![])]);
}

/// The tree's cursor opens on the first record's row under the root row, and
/// `k` keeps it there, since the root row is no stop of the cursor.
#[test]
fn the_tree_cursor_never_rests_on_the_root() {
    let mut h = shown_under(&cursor_theme(), "marked", "orders.json", ORDERS_JSON);
    h.type_keys("k k");
    h.snapshot();
    let ws = h.stoat.active_workspace();
    let cursor = ws.focused_table().expect("a table").tree_cursor;

    assert_eq!((cursor, runs_of(&h, ROW_CURSOR)), (0, vec![(5, 1..119)]));
}

/// A split leaves the table in the pane on the left and moves the focus to a
/// table of its own on the right. The unfocused pane fades every color, so
/// the cursor's header cell and row read as the cells beside them.
#[test]
fn an_unfocused_table_draws_no_cursor() {
    let mut h = shown_under(&cursor_theme(), "marked", "sales.csv", SALES_CSV);
    h.type_action("SplitRight()");
    h.snapshot();
    let bg = |x, y| h.rendered_buffer()[(x, y)].bg;

    assert_eq!(
        (field(&h, 3, 6..14), [bg(10, 3), bg(10, 4)]),
        ("order_id".to_string(), [bg(25, 3), bg(10, 5)]),
    );
}

/// A frame 12 rows tall holds six of the ten rows under the query and the chip
/// strip, and five of the seven columns, so the last row and the last column
/// scroll the grid to them.
#[test]
fn the_grid_draws_from_its_scroll() {
    let mut h = shown_as_table(TestHarness::with_size(80, 12), "sales.csv", SALES_CSV);
    h.type_keys("G End");
    h.snapshot();

    assert_eq!(
        rows(&h, 11),
        [
            "",
            with_corner("   1", RAW_CORNER, 80).as_str(),
            "  chips and the column menu w\u{2026} 10 rows \
             \u{2502}  sort   filter   group   join   edit",
            "      region string  product string  qty int  revenue decimal  rep string",
            "   5  east           ermine mug           10           140.00  sol",
            "   6  west           den lamp             11           649.00  rue",
            "   7  east           whisker pen          10            62.50  ada",
            "   8  south          stoat tee             9           216.00  lin",
            "   9  north          ermine mug            9           126.00  rue",
            "  10  east           stoat tee            11           264.00  kai",
            "",
        ],
    );
}

/// Inside stoatty a Type Tag draws over an opaque box of the background it is
/// given, so the cursor's column, the first, gives its tag the cursor's fill
/// and the others keep ermine_night's header surface.
#[test]
fn the_cursor_columns_tag_sits_on_its_fill() {
    let h = themed(TestHarness::default(), &cursor_theme(), "marked");
    let h = shown_as_table(h, "sales.csv", SALES_CSV);
    let surface = [0x1b, 0x1d, 0x22];

    assert_eq!(
        decode_stream(&h.stoat.surface.apc_scene.all_bytes())
            .into_iter()
            .filter_map(|command| match command {
                Command::TextRun(run) if run.row == 48 => Some((run.text, run.bg)),
                _ => None,
            })
            .collect::<Vec<_>>(),
        [
            ("int", [4, 5, 6]),
            ("date", surface),
            ("string", surface),
            ("string", surface),
            ("int", surface),
        ]
        .map(|(tag, bg)| (tag.to_string(), Some(bg))),
    );
}

/// Five narrow columns fit the frame and the first wide one does not, so a
/// step to the last column scrolls the grid by five, which still leaves it
/// off past the wide one before it, and the scroll moves on until it shows.
#[test]
fn the_cursor_column_is_drawn_whole() {
    let wide = "w".repeat(40);
    let text = format!("a,b,c,d,e,f,g\n1,2,3,4,5,{wide},{wide}\n");
    let mut h = shown_as_table(TestHarness::default(), "wide.csv", &text);
    h.type_keys("End");
    h.snapshot();
    let body = format!("   1  {wide}");
    let query = with_corner("   1", RAW_CORNER, 80);

    assert_eq!(
        rows(&h, 5),
        [
            "",
            query.as_str(),
            "  chips and the column menu wri\u{2026} 1 row \
             \u{2502}  sort   filter   group   join   edit",
            "      g string",
            body.as_str(),
        ],
    );
}

/// A cursor past the rows its run has sent, where it stands until the run of a
/// shorter result ends, fills no row, and its column's header keeps its fill.
#[test]
fn a_cursor_past_the_rows_sent_fills_no_row() {
    let mut h = shown_under(&cursor_theme(), "marked", "sales.csv", SALES_CSV);
    let ws = h.stoat.active_workspace_mut();
    ws.focused_table_mut().expect("a table").cursor = (10, 1);
    h.snapshot();

    assert_eq!(
        (runs_of(&h, ROW_CURSOR), runs_of(&h, COLUMN_CURSOR)),
        (vec![], vec![(3, 19..31)]),
    );
}

/// A pane that shrinks under the cursor's row scrolls the rows, so the cursor's
/// row, the tenth, is the last of the four rows the body holds under the query
/// and the chip strip.
#[test]
fn a_pane_shrunk_under_the_cursor_scrolls_to_its_row() {
    let mut h = shown_under(&cursor_theme(), "marked", "sales.csv", SALES_CSV);
    h.type_keys("G");
    h.resize(120, 10);
    h.snapshot();

    assert_eq!(
        (
            field(&h, 7, 1..5),
            runs_of(&h, ROW_CURSOR),
            runs_of(&h, COLUMN_CURSOR)
        ),
        (
            " 10 ".to_string(),
            vec![(7, 1..5), (7, 19..119)],
            vec![(3, 5..19), (7, 5..19)]
        ),
    );
}

/// A pane that shrinks while a run reads keeps its scroll, since the rows so far
/// are not the result's. The cursor's row then lies past the last row of the
/// frame, where a fill would write outside it, so the row draws no fill.
#[test]
fn a_pane_shrunk_while_a_run_reads_fills_no_row() {
    let mut h = shown_under(&cursor_theme(), "marked", "sales.csv", SALES_CSV);
    h.type_keys("G");
    h.hold_blocking();
    {
        let ws = h.stoat.active_workspace();
        let table = ws.focused_table().expect("a table");
        let buffer = ws
            .buffers
            .get(table.source.buffer().expect("a file table"))
            .expect("the buffer");
        let mut buffer = buffer.write().expect("poisoned");
        let len = buffer.rope().len();
        buffer.edit(len..len, "10251,2026-10-05,east,den lamp,1,59.00,ada\n");
    }
    h.settle();
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.resize(120, 10);
    h.snapshot();

    assert_eq!(
        (runs_of(&h, ROW_CURSOR), runs_of(&h, COLUMN_CURSOR)),
        (vec![], vec![(3, 5..19)]),
    );
}

/// A pane that grows scrolls back up as far as the rows fill it, so a grid
/// scrolled to its last row shows its first rows again.
#[test]
fn a_grown_pane_shows_the_rows_above() {
    let mut h = shown_as_table(TestHarness::with_size(120, 12), "sales.csv", SALES_CSV);
    h.type_keys("G");
    h.snapshot();
    let scrolled = field(&h, 4, 1..5);
    h.resize(120, 24);
    h.snapshot();

    assert_eq!(
        (
            scrolled,
            (4..14).map(|y| field(&h, y, 1..5)).collect::<Vec<_>>()
        ),
        (
            "  5 ".to_string(),
            (1..=10).map(|n| format!("{n:>3} ")).collect::<Vec<_>>()
        ),
    );
}

/// A raw table's grid sits in a dashed ring set in from the island, with its
/// Frame Label cut into the ring's top edge near the right.
#[test]
fn a_raw_table_declares_a_dashed_ring_and_its_label() {
    let h = shown_framed(TestHarness::default(), "sales.csv", SALES_CSV.as_bytes());
    let label = "sales.csv \u{b7} raw \u{b7} in memory";

    assert_eq!(frame_marks(&h), ring_and_label(&h, RAW, label));
}

/// A compressed source's Frame Label names gzip, the format its text was
/// decompressed from.
#[test]
fn a_gzip_source_names_gzip() {
    let bytes = test_harness::gzip(SALES_CSV.as_bytes());
    let h = shown_framed(TestHarness::default(), "sales.csv.gz", &bytes);
    let label = "sales.csv.gz \u{b7} raw \u{b7} gzip \u{b7} in memory \u{b7} read only";

    assert_eq!(frame_marks(&h), ring_and_label(&h, RAW, label));
}

/// default_dark leaves the frame's scopes unset, so its raw tables declare no
/// ring, and the top row stays clear of a label.
#[test]
fn a_theme_without_the_frame_scopes_draws_no_frame() {
    let h = themed(TestHarness::default(), DEFAULT_KEYMAP, "default_dark");
    let h = shown_framed(h, "sales.csv", SALES_CSV.as_bytes());

    assert_eq!(
        (frame_marks(&h), rows(&h, 1)),
        (vec![], vec![String::new()])
    );
}

/// A query that groups derives rows that map to no one record of the source,
/// so the grid sits in a light ring whose label counts them, and the status
/// row's kind reads `query` in the label's color.
#[test]
fn a_grouped_result_draws_the_query_frame() {
    let mut h = shown_framed(TestHarness::default(), "sales.csv", SALES_CSV.as_bytes());
    ran_query(&mut h, "group {region} (aggregate {n = count this})");
    let kind = decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .find_map(|command| match command {
            Command::TextRun(run) if run.text.starts_with(" query") => Some(run.color),
            _ => None,
        });
    let label = "query \u{b7} 4 rows \u{b7} read only";

    assert_eq!(
        (frame_marks(&h), kind),
        (ring_and_label(&h, QUERY, label).to_vec(), Some(QUERY_LABEL)),
    );
}

/// A filter keeps each row's record, so its result sits in the raw frame,
/// even after a query that grouped.
#[test]
fn a_filtered_result_keeps_the_raw_frame() {
    let mut h = shown_framed(TestHarness::default(), "sales.csv", SALES_CSV.as_bytes());
    ran_query(&mut h, "group {region} (aggregate {n = count this})");
    ran_query(&mut h, "filter qty > 1");
    let label = "sales.csv \u{b7} raw \u{b7} in memory";

    assert_eq!(frame_marks(&h), ring_and_label(&h, RAW, label));
}

/// A relation's own rows sit in a solid teal ring set in from the island, its
/// Frame Label naming the database file and the relation, and the status row's
/// kind reads `duckdb table` in the label's color.
#[test]
fn a_relation_declares_a_solid_teal_ring_and_its_label() {
    let h = framed_duck(SALES_SQL);
    let kind = decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .find_map(|command| match command {
            Command::TextRun(run) if run.text == " duckdb table " => Some(run.color),
            _ => None,
        });
    let label = "duckdb \u{b7} stoat.duckdb \u{203a} main.sales";

    assert_eq!(
        (duck_marks(&h, label), kind),
        (ring_and_label(&h, DUCK, label).to_vec(), Some(DUCK_LABEL)),
    );
}

/// A group over a relation derives rows that map to no one row of it, so the
/// grid leaves the teal ring for the query frame.
#[test]
fn a_grouped_relation_result_draws_the_query_frame() {
    let mut h = framed_duck(SALES_SQL);
    ran_query(&mut h, "group {region} (aggregate {n = count this})");
    let label = "query \u{b7} 4 rows \u{b7} read only";
    let duck = "duckdb \u{b7} stoat.duckdb \u{203a} main.sales";

    assert_eq!(
        (frame_marks(&h), duck_marks(&h, duck)),
        (ring_and_label(&h, QUERY, label).to_vec(), vec![]),
    );
}

/// A relation an apply made ends its Frame Label in the time of the apply, on
/// a chip that widens to hold it.
#[test]
fn the_frame_label_of_a_created_table_shows_its_time() {
    let mut h = framed_duck(SALES_SQL);
    ran_query(&mut h, "into rev");
    let at = h.stoat.executor.system_now();
    h.type_keys("Enter");
    h.settle();
    h.snapshot();
    let label = format!(
        "duckdb \u{b7} stoat.duckdb \u{203a} main.rev \u{b7} {}",
        write::created_text(at),
    );

    assert_eq!(
        duck_marks(&h, &label),
        ring_and_label(&h, DUCK, &label).to_vec(),
    );
}

/// The status row reads the source's name, its kind, and its facts, and the
/// cursor's place at its right end.
#[test]
fn the_status_row_shows_the_source() {
    let h = shown_as_table(TestHarness::with_size(120, 24), "sales.csv", SALES_CSV);

    assert_eq!(
        status_runs(&h),
        [
            " NOR  (unnamed)  data view \u{b7} table  sales.csv  raw csv  7 cols \u{b7} comma \
             \u{b7} header row ",
            " 1 / 10 \u{b7} order_id",
        ],
    );
}

/// An edit that leaves the file unreadable keeps the rows of the text before it,
/// so the status row reads why the file does not read in place of that text's
/// facts. They come back once the file reads again.
#[test]
fn the_status_row_says_why_an_edited_source_does_not_read() {
    let mut h = shown_as_table(TestHarness::with_size(140, 24), "orders.json", ORDERS_JSON);
    let read = status_runs(&h);
    let edited = ["[{]", ORDERS_JSON].map(|text| {
        rewrite_source(&h, text);
        rerun(&mut h);
        status_runs(&h)
    });
    let unread = [
        " NOR  (unnamed)  data view \u{b7} table  orders.json [+]  raw json  orders.json: line 1, \
         column 3: missing } for the object on line 1 ",
        " $[0]",
    ];

    assert_eq!(edited, [unread.map(str::to_string).to_vec(), read]);
}

/// A cell written since the file's last save marks the source's name, and the
/// save takes the mark off.
#[test]
fn the_status_row_marks_an_unsaved_source() {
    let mut h = shown_as_table(TestHarness::with_size(120, 24), "sales.csv", SALES_CSV);
    h.type_keys("Enter 7 Enter");
    h.settle();
    h.snapshot();
    let unsaved = status_runs(&h);
    action_handlers::dispatch(&mut h.stoat, &SaveBuffer);
    h.settle();
    h.snapshot();

    assert_eq!(
        [unsaved, status_runs(&h)].map(|runs| runs[0].clone()),
        ["sales.csv [+]", "sales.csv"].map(|name| format!(
            " NOR  (unnamed)  data view \u{b7} table  {name}  raw csv  7 cols \u{b7} comma \
             \u{b7} header row "
        )),
    );
}

/// A relation's status row reads its qualified name, its kind, its columns,
/// rows, and comment, with no data chip, and the cursor's column before its
/// row at its right end.
#[test]
fn the_status_row_of_a_relation_shows_its_facts() {
    let h = shown_duck(TestHarness::with_size(120, 24), SALES_SQL);

    assert_eq!(
        status_runs(&h),
        [
            " NOR  test main.sales  duckdb table  7 cols \u{b7} 10 rows \u{b7} imported from \
             sales.csv ",
            " order_id \u{b7} row 1",
        ],
    );
}

/// The status row of a view that holds a catalog reads its database's file
/// name as its kind and counts the database's tables and views and the
/// workspace's raw files, with the place a relation's reads.
#[test]
fn the_status_row_of_a_catalog_view_reads_its_counts() {
    let h = catalog_with_a_file(TestHarness::with_size(120, 24));

    assert_eq!(
        status_runs(&h),
        [
            " NOR  test main.sales  stoat.duckdb  3 tables \u{b7} 1 view \u{b7} 1 raw file ",
            " order_id \u{b7} row 1",
        ],
    );
}

/// A relation's status row counts its nested columns and names the open row
/// in its facts, and reads the place of a detail row as its row and the
/// detail row's path.
#[test]
fn the_status_row_of_an_open_row_names_it_and_the_detail_path() {
    let mut h = shown_duck(TestHarness::with_size(120, 24), ORDERS_SQL);
    h.type_keys("j h l j j j");
    h.snapshot();

    assert_eq!(
        status_runs(&h),
        [
            " NOR  test main.orders  duckdb table  6 cols \u{b7} 3 nested \u{b7} 3 rows \
             \u{b7} row 2 expanded ",
            " row 2 \u{b7} customer.tier",
        ],
    );
}

/// The place on the row numbers reads the cursor's row alone.
#[test]
fn the_status_place_on_the_row_numbers_reads_the_row() {
    let mut h = shown_duck(TestHarness::with_size(120, 24), ORDERS_SQL);
    h.type_keys("h");
    h.snapshot();

    assert_eq!(
        status_runs(&h),
        [
            " NOR  test main.orders  duckdb table  6 cols \u{b7} 3 nested \u{b7} 3 rows ",
            " row 1",
        ],
    );
}

/// The place counts the cursor's row from 1 and reads its column's name.
#[test]
fn the_status_row_shows_the_cursor_place() {
    let mut h = shown_as_table(TestHarness::with_size(120, 24), "sales.csv", SALES_CSV);
    h.type_keys("j j l");
    h.snapshot();

    assert_eq!(
        status_runs(&h).last().map(String::as_str),
        Some(" 3 / 10 \u{b7} date"),
    );
}

/// A JSON root array's facts count its elements and the keys they hold, and
/// its grid's place counts the cursor's row and reads its column's name.
#[test]
fn a_json_table_counts_its_records() {
    let mut h = shown_as_table(TestHarness::with_size(140, 24), "orders.json", ORDERS_JSON);
    h.type_keys("t");
    h.snapshot();

    assert_eq!(
        status_runs(&h),
        [
            " NOR  (unnamed)  data view \u{b7} table  orders.json  raw json  array of 3 objects \
             \u{b7} 7 keys seen \u{b7} 2 schema warnings ",
            " 1 / 3 \u{b7} order_id",
        ],
    );
}

/// A JSON table's status row counts the keys its records hold and the uneven
/// ones, and its tree's place reads the cursor row's path.
#[test]
fn the_status_row_counts_keys_and_warnings() {
    let mut h = shown_as_table(TestHarness::with_size(140, 24), "orders.json", ORDERS_JSON);
    let top = status_runs(&h).pop();
    h.type_keys("j j");
    h.snapshot();

    assert_eq!(
        (top, status_runs(&h)),
        (
            Some(" $[0]".to_string()),
            vec![
                " NOR  (unnamed)  data view \u{b7} table  orders.json  raw json  array of 3 \
                 objects \u{b7} 7 keys seen \u{b7} 2 schema warnings "
                    .to_string(),
                " $[0].status".to_string(),
            ],
        ),
    );
}

/// A RON struct's status row reads its kind and its struct with no count of
/// keys, and the place at its right reads the path of the cursor's row, the
/// struct's first field.
#[test]
fn the_status_row_of_a_ron_tree_reads_its_struct() {
    let h = shown_as_table(
        TestHarness::with_size(140, 24),
        "theme.ron",
        "Theme(a: 1, b: 2)\n",
    );

    assert_eq!(
        status_runs(&h),
        [
            " NOR  (unnamed)  data view \u{b7} table  theme.ron  raw ron  struct Theme \u{b7} 2 \
             fields ",
            " $.a",
        ],
    );
}

/// A compressed source's kind says gzip, and its facts end with the file's
/// size on disk and its text's size.
#[test]
fn a_gzip_status_row_reads_both_sizes() {
    let bytes = test_harness::gzip(SALES_CSV.as_bytes());
    let h = shown_bytes(TestHarness::with_size(120, 24), "sales.csv.gz", &bytes);
    let sizes = format!("{} B \u{2192} {} B", bytes.len(), SALES_CSV.len());

    assert_eq!(
        status_runs(&h).first().map(String::as_str),
        Some(
            format!(
                " NOR  (unnamed)  data view \u{b7} table  sales.csv.gz  raw csv \u{b7} gzip  \
                 7 cols \u{b7} comma \u{b7} header row \u{b7} {sizes} "
            )
            .as_str()
        ),
    );
}

/// The grid's status row splits its source's name as an editor's row splits
/// its file's, the extension in the data tag's color after the stem.
#[test]
fn the_grid_status_name_colors_its_suffix() {
    let h = shown_in_cells("sales.csv", SALES_CSV);

    assert_eq!(
        (field(&h, 23, 36..45), [40, 41, 44].map(|x| ink(&h, x, 23))),
        (
            "sales.csv".to_string(),
            [scope::UI_TEXT, scope::UI_TAG_DATA, scope::UI_TAG_DATA].map(|name| scope_fg(&h, name)),
        ),
    );
}

/// The row draws the kind in the color of the frame's label, and a theme that
/// leaves the label's scope unset draws the kind as muted as the facts.
#[test]
fn the_kind_takes_the_frame_label_color() {
    let colors = |h: TestHarness| {
        let runs = decode_stream(&h.stoat.surface.apc_scene.all_bytes());
        let color = |text: &str| {
            runs.iter().find_map(|command| match command {
                Command::TextRun(run) if run.text.starts_with(text) => Some(run.color),
                _ => None,
            })
        };
        (color(" raw csv"), color(" 7 cols"))
    };
    let (kind, _) = colors(shown_as_table(
        TestHarness::default(),
        "sales.csv",
        SALES_CSV,
    ));
    let dark = themed(TestHarness::default(), DEFAULT_KEYMAP, "default_dark");
    let (dark_kind, dark_facts) = colors(shown_as_table(dark, "sales.csv", SALES_CSV));

    assert_eq!(
        (kind, dark_kind.is_some(), dark_kind == dark_facts),
        (Some(RAW_LABEL), true, true),
    );
}

/// Before the source's first read the row reads the name and the kind, with
/// no facts and no place.
#[test]
fn a_table_before_its_first_read_shows_no_facts() {
    let h = TestHarness::with_size(120, 24);
    h.hold_blocking();
    let h = shown_as_table(h, "sales.csv", SALES_CSV);

    assert_eq!(
        status_runs(&h),
        [" NOR  (unnamed)  data view \u{b7} table  sales.csv  raw csv "],
    );
}

/// A two-line query takes the two rows between the frame's top row and the chip
/// strip, and the strip holds its two steps' chips above the header. The `take`
/// line's text and the cells after it stand on the query's surface, and the
/// `select` line on the Step Chip's ground.
#[test]
fn the_query_rows_sit_between_the_label_and_the_strip() {
    let mut h = shown_in_cells("sales.csv", SALES_CSV);
    {
        let ws = h.stoat.active_workspace();
        let table = ws.focused_table().expect("a table");
        let query = ws.buffers.get(table.query_buffer).expect("the query");
        query
            .write()
            .expect("poisoned")
            .edit(0..0, "take 2\nselect {qty}");
    }
    h.snapshot();
    let [surface, step] =
        [scope::UI_TABLE_QUERY, scope::UI_TABLE_CHIP_STEP].map(|name| h.stoat.theme.get(name).bg);
    let bg = |x, y| Some(h.rendered_buffer()[(x, y)].bg);

    assert_eq!(
        (rows(&h, 5), [bg(6, 1), bg(20, 1), bg(6, 2)]),
        (
            [
                "",
                "   1  take 2",
                with_corner("   2  select {qty}", RAW_CORNER, 120).as_str(),
                "   take 2 \u{d7}   1 column \u{d7}  chips and the column menu write into the \
                 qu\u{2026} 10 rows \u{2502}  sort   filter   group   join   edit",
                "      order_id int  date date   region string  product string  qty int  \
                 revenue decimal  rep string",
            ]
            .map(String::from)
            .to_vec(),
            [surface, surface, step],
        ),
    );
}

/// Inside stoatty the query's line numbers draw over a box of the query's
/// surface, which ermine_night darkens from the editor surface.
#[test]
fn the_query_gutter_sits_on_the_query_surface() {
    let h = shown_as_table(TestHarness::default(), "sales.csv", SALES_CSV);

    assert_eq!(
        decode_stream(&h.stoat.surface.apc_scene.all_bytes())
            .into_iter()
            .filter_map(|command| match command {
                Command::TextRun(run) if run.row == 16 => Some((run.text, run.bg)),
                _ => None,
            })
            .collect::<Vec<_>>(),
        [("1".to_string(), Some([0x14, 0x16, 0x19]))],
    );
}

/// While the query holds the focus, the grid draws no cursor of its own.
#[test]
fn a_focused_query_takes_the_cursor_off_the_grid() {
    let mut h = shown_under(&cursor_theme(), "marked", "sales.csv", SALES_CSV);
    h.type_keys("Tab");
    h.snapshot();

    assert_eq!(
        (runs_of(&h, ROW_CURSOR), runs_of(&h, COLUMN_CURSOR)),
        (vec![], vec![]),
    );
}

/// While the grid holds the focus, the query draws no cursor of its own, so
/// its row keeps the query's surface from the gutter to the frame.
#[test]
fn a_focused_grid_draws_no_query_cursor() {
    let h = shown_in_cells("sales.csv", SALES_CSV);
    let surface = h
        .stoat
        .theme
        .get(scope::UI_TABLE_QUERY)
        .bg
        .expect("the query surface");
    let query_row: Vec<_> = runs_of(&h, surface)
        .into_iter()
        .filter(|(row, _)| *row == 1)
        .collect();

    assert_eq!(query_row, [(1, 1..119)]);
}

/// The focused query's line shows what is wrong with the query after its text,
/// and the gutter marks the line as an error.
#[test]
fn the_focused_query_line_shows_its_message() {
    let mut h = shown_in_cells("sales.csv", SALES_CSV);
    h.type_keys("i");
    h.type_text("filter region ==");
    h.type_keys("Escape");
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.snapshot();

    let line = " E 1  filter region ==   expected an expression";

    assert_eq!(
        rows(&h, 2),
        ["", with_corner(line, RAW_CORNER, 120).as_str()],
    );
}

/// The token of a parse refusal in a table view's own query reads as a file's error does, in
/// red on the tint of its clause. Only a query hosted over a file's text sets it on the error
/// ground.
#[test]
fn a_table_views_query_keeps_its_problem_off_the_error_ground() {
    let mut h = shown_in_cells("sales.csv", SALES_CSV);
    h.type_keys("i");
    h.type_text("filter region = \"west\"");
    h.type_keys("Escape");
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.snapshot();
    let cell = &h.rendered_buffer()[(20, 1)];
    let theme = |scope| h.stoat.theme.get(scope);

    assert_eq!(
        (cell.symbol(), Some(cell.fg), Some(cell.bg)),
        (
            "=",
            theme("ui.diagnostic.error").fg,
            theme("ui.table.chip.filter").bg,
        ),
    );
}

/// The query's step word and its string draw in the theme's `keyword.kit` and
/// `string` colors.
#[test]
fn the_query_draws_keywords_and_strings_in_their_theme_colors() {
    let mut h = shown_in_cells("sales.csv", SALES_CSV);
    h.type_keys("i");
    h.type_text("filter region == \"west\"");
    h.type_keys("Escape");
    h.snapshot();
    let fg = |x| Some(h.rendered_buffer()[(x, 1)].fg);
    let theme = |scope| h.stoat.theme.get(scope).fg;

    assert_eq!(
        [fg(6), fg(24)],
        [theme("syntax.keyword.kit"), theme("syntax.string")],
    );
}

/// Under ermine_night a query's step word draws bold in magenta, a field in
/// blue, an operator in gray, and a string in green, as board TableRaw draws a
/// query. Every cell of a token takes the token's one style.
#[test]
fn the_query_keyword_reads_bold_magenta() {
    let mut h = shown_under(DEFAULT_KEYMAP, "ermine_night", "sales.csv", SALES_CSV);
    ran_query(&mut h, "filter region == \"west\"");
    let token = |cols: Range<u16>| {
        let buf = h.rendered_buffer();
        let mut styles: Vec<(Color, bool)> = cols
            .map(|x| {
                (
                    buf[(x, 1)].fg,
                    buf[(x, 1)].modifier.contains(Modifier::BOLD),
                )
            })
            .collect();
        styles.dedup();
        styles
    };

    assert_eq!(
        [token(6..12), token(13..19), token(20..22), token(23..29)],
        [
            [(Color::Rgb(0xc5, 0x9a, 0xf0), true)],
            [(Color::Rgb(0x7f, 0xb0, 0xff), false)],
            [(Color::Rgb(0x7c, 0x83, 0x90), false)],
            [(Color::Rgb(0x8f, 0xd1, 0x8a), false)],
        ],
    );
}

/// The frame after Enter grows a one-line query shows both lines, with neither
/// held above the query's rows.
#[test]
fn a_query_that_grows_a_line_shows_both() {
    let mut h = shown_in_cells("sales.csv", SALES_CSV);
    h.type_keys("i");
    h.type_text("take 2");
    // The run loop paints once per key. The harness's capture paints twice,
    // and its second paint would hide a first one drawn to the old height.
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    let frame = h.render_composited();

    assert_eq!(
        frame_rows(&frame, 3),
        [
            "",
            "   1  take 2",
            with_corner("   2", RAW_CORNER, 120).as_str(),
        ],
    );
}

/// A query's last row ends in a label for its language and the frame's kind,
/// `raw` while each row keeps its record and `query` once a group derives
/// them. The label takes `ui.table.chip.close`'s color, and its last char
/// stands at column 117.
#[test]
fn the_query_corner_label_names_kit() {
    let mut h = shown_in_cells("sales.csv", SALES_CSV);
    ran_query(&mut h, "take 2\nselect {qty}");
    let raw = rows(&h, 3);
    let group = "group {region} (aggregate {n = count this})";
    ran_query(&mut h, group);

    assert_eq!(
        (raw, rows(&h, 2), ink(&h, 117, 1)),
        (
            vec![
                String::new(),
                "   1  take 2".to_string(),
                with_corner("   2  select {qty}", RAW_CORNER, 120),
            ],
            vec![
                String::new(),
                with_corner(&format!("   1  {group}"), QUERY_CORNER, 120),
            ],
            scope_fg(&h, "ui.table.chip.close"),
        ),
    );
}

/// A relation's query ends in a label that names duckdb while each row keeps
/// its row of the relation, and `query` once a group derives them, in the same
/// color as a file's.
#[test]
fn the_query_corner_of_a_relation_names_duckdb() {
    let mut h = duck_in_cells(SALES_SQL);
    ran_query(&mut h, "take 2\nselect {qty}");
    let duck = rows(&h, 3);
    let group = "group {region} (aggregate {n = count this})";
    ran_query(&mut h, group);

    assert_eq!(
        (duck, rows(&h, 2), ink(&h, 117, 1)),
        (
            vec![
                String::new(),
                "   1  take 2".to_string(),
                with_corner("   2  select {qty}", DUCK_CORNER, 120),
            ],
            vec![
                String::new(),
                with_corner(&format!("   1  {group}"), QUERY_CORNER, 120),
            ],
            scope_fg(&h, "ui.table.chip.close"),
        ),
    );
}

/// The corner label draws only while a blank cell stands between it and the
/// last row's text. The label starts at column 101, so a line of 94 x's,
/// which ends at column 99, keeps it, and one of 95 hides it. A line of 95
/// above a short last line keeps it. The x's are not a Kit step, so the gutter
/// marks their line as an error.
#[test]
fn a_long_query_line_hides_the_corner_label() {
    let mut h = shown_in_cells("sales.csv", SALES_CSV);
    let line = |chars| format!(" E 1  {}", "x".repeat(chars));
    ran_query(&mut h, &"x".repeat(94));
    let kept = rows(&h, 2);
    ran_query(&mut h, &"x".repeat(95));
    let hidden = rows(&h, 2);
    ran_query(&mut h, &format!("{}\ntake 2", "x".repeat(95)));

    assert_eq!(
        [kept, hidden, rows(&h, 3)],
        [
            vec![String::new(), with_corner(&line(94), RAW_CORNER, 120)],
            vec![String::new(), line(95)],
            vec![
                String::new(),
                line(95),
                with_corner("   2  take 2", RAW_CORNER, 120),
            ],
        ],
    );
}

/// Row `text` of a query in a pane `width` cells wide, ending in the corner
/// label `words`.
///
/// Two cells stand between the label and the pane's right edge, the query's
/// last, which stays blank, and the frame's.
fn with_corner(text: &str, words: &str, width: u16) -> String {
    let start = usize::from(width - 2) - words.chars().count();
    format!("{text:<start$}{words}")
}

/// Replaces the focused table's query with `text` and waits out the run's
/// debounce, so the frame shows the rows the query keeps.
pub(crate) fn ran_query(h: &mut TestHarness, text: &str) {
    {
        let ws = h.stoat.active_workspace();
        let table = ws.focused_table().expect("a table");
        let query = ws.buffers.get(table.query_buffer).expect("the query");
        let mut query = query.write().expect("poisoned");
        let len = query.rope().len();
        query.edit(0..len, text);
    }
    rerun(h);
}

/// Makes `text` the whole text of the file that the focused table reads.
fn rewrite_source(h: &TestHarness, text: &str) {
    let ws = h.stoat.active_workspace();
    let table = ws.focused_table().expect("a table");
    let source = table.source.buffer().and_then(|file| ws.buffers.get(file));
    let source = source.expect("a file table");
    let mut source = source.write().expect("poisoned");
    let len = source.rope().len();
    source.edit(0..len, text);
}

/// Waits out the focused table's run debounce and paints a frame, as after an
/// edit of its query or its file.
fn rerun(h: &mut TestHarness) {
    h.settle();
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.snapshot();
}

/// The strip reads each kind of chip after its word, the hint, the count of the
/// rows the run kept out of the file's, then the Capability Strip.
#[test]
fn the_strip_reads_chips_then_count_then_capabilities() {
    let mut h = shown_in_cells("sales.csv", SALES_CSV);
    ran_query(&mut h, "filter region == \"west\"\nsort {-revenue}");
    let strip = "  filter  region == \"west\" \u{d7}  sort  \u{2193} revenue \u{d7}  chips and \
                 the c\u{2026} 3 of 10 rows \u{2502}  sort   filter   group   join   edit";

    assert_eq!(rows(&h, 4).pop(), Some(strip.to_string()));
}

/// A chip gives each wide char of its label two cells, so its close mark and
/// the chip after it stand past both cells of the label's last char.
#[test]
fn a_chip_gives_a_wide_char_two_cells() {
    let mut h = shown_in_cells("cities.csv", "city,n\n\u{6771}\u{4eac},1\n");
    ran_query(&mut h, "filter city == \"\u{6771}\u{4eac}\"\nsort {n}");

    assert_eq!(
        field(&h, 3, 0..39),
        "  filter  city == \"\u{6771} \u{4eac} \" \u{d7}  sort  \u{2191} n \u{d7}",
    );
}

/// The strip of a RON file whose root is a struct counts it as one struct,
/// after the view switch and the hint.
#[test]
fn the_strip_of_a_ron_tree_counts_one_struct() {
    let h = shown_in_cells("theme.ron", "Theme(name: \"a\", dim: 0.5)\n");
    let strip = "  view  tree   table  chips and the column menu write into the query\u{2026} 1 \
                 struct \u{2502}  sort   filter   group   join   edit";

    assert_eq!(rows(&h, 3).pop(), Some(strip.to_string()));
}

/// A kind's word stands before its first chip and not again.
#[test]
fn each_kind_of_chip_has_one_word() {
    let mut h = shown_in_cells("sales.csv", SALES_CSV);
    ran_query(&mut h, "filter qty > 5 && qty < 11\nsort {-qty, date}");
    let strip = "  filter  qty > 5 \u{d7}   qty < 11 \u{d7}  sort  \u{2193} qty \u{d7}   \
                 \u{2191} date \u{d7}  chip\u{2026} 6 of 10 rows \u{2502}  sort   filter   \
                 group   join   edit";

    assert_eq!(rows(&h, 4).pop(), Some(strip.to_string()));
}

/// A label cell of each kind of chip takes its kind's colors, and the close
/// mark takes the close color on its chip's box. A mutation's chip takes the
/// set colors, and an `into`'s the sink colors.
///
/// A Scope Chip and a Sink Chip read their keyword and end in no close mark.
#[test]
fn chips_take_their_kind_colors() {
    let mut h = TestHarness::with_size(124, 24);
    h.stoat.stoatty = false;
    let mut h = shown_as_table(h, "sales.csv", SALES_CSV);
    ran_query(
        &mut h,
        "filter qty > 1 | sort {date} | at x | take 2 | delete | into o",
    );
    let cell = |x| {
        let cell = &h.rendered_buffer()[(x, 2)];
        (Some(cell.fg), Some(cell.bg))
    };
    let colors = |name| {
        let style = h.stoat.theme.get(name);
        (style.fg, style.bg)
    };

    assert_eq!(
        (
            rows(&h, 3).pop(),
            [
                cell(10),
                cell(27),
                cell(38),
                cell(45),
                cell(56),
                cell(67),
                cell(18)
            ]
        ),
        (
            Some(
                "  filter  qty > 1 \u{d7}  sort  \u{2191} date \u{d7}   at x   take 2 \u{d7}   \
                 delete \u{d7}   into o  10 rows \u{2502}  sort   filter   group   join   edit"
                    .to_string()
            ),
            [
                colors(scope::UI_TABLE_CHIP_FILTER),
                colors(scope::UI_TABLE_CHIP_SORT),
                colors(scope::UI_TABLE_CHIP_SCOPE),
                colors(scope::UI_TABLE_CHIP_STEP),
                colors(scope::UI_TABLE_CHIP_SET),
                colors(scope::UI_TABLE_CHIP_SINK),
                (
                    colors(scope::UI_TABLE_CHIP_CLOSE).0,
                    colors(scope::UI_TABLE_CHIP_FILTER).1
                ),
            ],
        ),
    );
}

/// Each close mark on the strip takes a press by its chip's place among all the
/// chips, in cells and in pixels. A Scope Chip and a Sink Chip take none.
#[test]
fn a_scope_or_sink_chip_takes_no_press() {
    let hits = |mut h: TestHarness| -> Vec<StripHit> {
        ran_query(&mut h, "filter qty > 1 | at x | take 2 | into o");
        let table = h.stoat.active_workspace().focused_table();
        let hits = &table.expect("a table").strip_hits;
        hits.iter().map(|&(hit, ..)| hit).collect()
    };

    assert_eq!(
        [
            hits(shown_in_cells("sales.csv", SALES_CSV)),
            hits(shown_in_pixels("sales.csv", SALES_CSV)),
        ],
        [[StripHit::CloseChip(0), StripHit::CloseChip(2)]; 2],
    );
}

/// A Sink Chip takes ermine's green on its `tint_ours` whether its write waits
/// or its run refuses it.
#[test]
fn an_into_chip_draws_in_the_sink_scope() {
    let chip = |query| {
        let mut h = shown_under(DEFAULT_KEYMAP, "ermine_night", "sales.csv", SALES_CSV);
        ran_query(&mut h, query);
        let label = &h.rendered_buffer()[(3, 2)];
        let colors = [label.bg, label.fg].map(|color| style_rgb(Some(color)));
        (label.symbol().to_string(), colors)
    };

    assert_eq!(
        [chip("into rev"), chip("into \"out.txt\"")],
        [
            ("i".to_string(), SINK_CHIP.map(Some)),
            ("i".to_string(), SINK_CHIP.map(Some)),
        ],
    );
}

/// A table whose run leaves its `into` write pending reads the apply key and
/// what the write does in place of the strip's hint, the key in the strip's
/// key color and the words in the hint's disabled gray.
#[test]
fn the_strip_hint_reads_the_apply_key_for_a_pending_into() {
    let mut h = shown_under(DEFAULT_KEYMAP, "ermine_night", "sales.csv", SALES_CSV);
    ran_query(&mut h, "into rev");
    let inks = |cols: Range<u16>| -> Vec<Color> { cols.map(|x| ink(&h, x, 2)).collect() };
    let [key, words] =
        [scope::UI_DATA_STRIP_KEY, scope::UI_TEXT_DISABLED].map(|name| scope_fg(&h, name));
    let row = format!(
        "{:<71}10 rows \u{2502}  sort   filter   group   join   edit",
        "   into rev  Enter apply \u{b7} creates main.rev"
    );

    assert_eq!(
        (rows(&h, 3).pop(), inks(13..18), inks(18..43)),
        (Some(row), vec![key; 5], vec![words; 25]),
    );
}

/// A row a filter skips is counted beside the rows it kept, in the mixed color.
#[test]
fn a_skip_is_counted_beside_the_rows() {
    let mut h = shown_in_cells("sales.csv", &SALES_CSV.replacen(",6,", ",n/a,", 1));
    ran_query(&mut h, "filter qty >= 3");

    assert_eq!(
        (rows(&h, 3).pop(), ink(&h, 54, 2)),
        (
            Some(
                "  filter  qty \u{2265} 3 \u{d7}  chips and the \u{2026} 8 of 10 rows \u{b7} 1 \
                 skipped: qty is a string \u{2502}  sort   filter   group   join   edit"
                    .to_string()
            ),
            scope_fg(&h, scope::UI_TABLE_CELL_MIXED)
        ),
    );
}

/// Notes that do not fit after the count give way to a count of how many are
/// left off, from the last one on. The row count stands alone where that does
/// not fit either.
#[test]
fn notes_that_do_not_fit_are_counted() {
    let text = SALES_CSV.replacen(",6,", ",n/a,", 1);
    let [skipped, region, product] = [
        " \u{b7} 1 skipped: qty is a string",
        " \u{b7} 8 region is a string",
        " \u{b7} 8 product is a string",
    ];
    let left = "filter  qty \u{2265} 3 \u{d7}  +1 chip\u{2026} ";
    let strips = [
        (60, "+2  ", String::new()),
        (61, "", " \u{b7} +3".to_string()),
        (89, left, " \u{b7} +3".to_string()),
        (90, "", format!("{skipped} \u{b7} +2")),
        (
            131,
            "+2 chips and the\u{2026} ",
            format!("{skipped}{region} \u{b7} +1"),
        ),
        (132, "", format!("{skipped}{region}{product}")),
    ];

    for (width, left, notes) in strips {
        let mut h = shown_in_cells_at(width, "sales.csv", &text);
        ran_query(&mut h, THREE_NOTES);
        let strip =
            format!("  {left}8 of 10 rows{notes} \u{2502}  sort   filter   group   join   edit");
        assert_eq!(rows(&h, 3).pop(), Some(strip), "at {width} columns");
    }
}

/// An entry of the Capability Strip that the source cannot do is struck
/// through, and one it can is not. A compressed csv takes no edit, so its
/// `edit` is struck.
#[test]
fn an_unlit_capability_is_struck() {
    let mut h = TestHarness::with_size(120, 24);
    h.stoat.stoatty = false;
    let h = shown_bytes(h, "sales.csv.gz", &test_harness::gzip(SALES_CSV.as_bytes()));
    let modifier = |x| h.rendered_buffer()[(x, 2)].modifier;
    let struck = Modifier::CROSSED_OUT;

    assert_eq!(
        (field(&h, 2, 81..118), [82, 89, 98, 106, 113].map(modifier)),
        (
            " sort   filter   group   join   edit ".to_string(),
            [
                Modifier::empty(),
                Modifier::empty(),
                Modifier::empty(),
                Modifier::empty(),
                struck
            ]
        ),
    );
}

/// Chips that do not fit before the count give way to a count of how many are
/// left off.
#[test]
fn chips_past_the_count_are_counted() {
    let mut h = shown_as_table(TestHarness::default(), "sales.csv", SALES_CSV);
    ran_query(&mut h, "filter qty > 1 && qty > 2 && qty > 3 && qty > 4");

    let strip = "  filter  qty > 1 \u{d7}  +3   8 of 10 rows \u{2502}  sort   filter   group   \
                 join   edit";

    assert_eq!(rows(&h, 3).pop(), Some(strip.to_string()));
}

/// Inside stoatty each chip and each lit capability draws in a box of its
/// color and each unlit capability in a ring of the hairline color, and a
/// hairline under the strip rules it off, which the frame's text draws as a
/// rule glyph in the strip's margin. A compressed csv takes no edit, so its
/// `edit` is the ring.
#[test]
fn the_strip_boxes_its_lit_capabilities_and_rings_the_rest() {
    let bytes = test_harness::gzip(SALES_CSV.as_bytes());
    let mut h = shown_bytes(TestHarness::default(), "sales.csv.gz", &bytes);
    ran_query(&mut h, "filter qty > 1");
    let panels: Vec<_> = decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|command| match command {
            Command::Panel(panel) if panel.top == 2 => Some((
                panel.left,
                panel.width,
                panel.style,
                panel.border,
                panel.fill,
            )),
            _ => None,
        })
        .collect();
    let lit = [0x1b, 0x2a, 0x2d];
    let boxed = |left, width, fill| (left, width, BorderStyle::None_, fill, Some(fill));
    let margin = h
        .rendered_text()
        .lines()
        .nth(2)
        .map(|row| row.chars().take(2).collect::<String>());

    assert_eq!(
        (panels, margin),
        (
            vec![
                (72, 6, BorderStyle::Light, HAIRLINE, None),
                boxed(65, 6, lit),
                boxed(57, 7, lit),
                boxed(48, 8, lit),
                boxed(41, 6, lit),
                boxed(9, 11, FILTER_CHIP[0]),
            ],
            Some(" \u{2500}".to_string()),
        ),
    );
}

/// The Capability Strip lights `group` and `join` beside `sort` and `filter`,
/// each on the lit fill, and `edit` with them for a csv the table writes back.
#[test]
fn the_strip_lights_join_and_group() {
    let h = shown_in_cells("sales.csv", SALES_CSV);
    let on = h.stoat.theme.get(scope::UI_TABLE_CAPABILITY_ON).bg;
    let lit: Vec<String> = runs_of(&h, on.expect("a lit fill"))
        .into_iter()
        .filter(|&(y, _)| y == 2)
        .map(|(y, cols)| field(&h, y, cols))
        .collect();

    assert_eq!(lit, [" sort ", " filter ", " group ", " join ", " edit "]);
}

/// A relation's cells write back to no file, so its strip lights every
/// capability but `edit`.
#[test]
fn the_strip_of_a_relation_leaves_edit_unlit() {
    let h = duck_in_cells(SALES_SQL);
    let on = h.stoat.theme.get(scope::UI_TABLE_CAPABILITY_ON).bg;
    let lit: Vec<String> = runs_of(&h, on.expect("a lit fill"))
        .into_iter()
        .filter(|&(y, _)| y == 2)
        .map(|(y, cols)| field(&h, y, cols))
        .collect();

    assert_eq!(lit, [" sort ", " filter ", " group ", " join "]);
}

/// A relation's strip reads how long its run took after its count, one cell
/// past the count's noun in cells, and 6 px past the count at the Small size
/// in the muted gray in pixels.
#[test]
fn the_strip_of_a_relation_shows_the_run_time() {
    let cells = duck_in_cells(SALES_SQL);
    let h = duck_in_pixels(SALES_SQL);
    let [top, right, _, _] = frame_inner(&h);
    let (runs, _) = strip_end(&h, top + 4 + 18 + 4 + 1);

    let time = "\u{b7} 0 ms";
    let counted = sized_px(&h, TypeRole::Caption, "10 rows");
    let timed = 6 + sized_px(&h, TypeRole::Small, time);
    let count = right - 8 - capabilities_px(&h) - 7 - 6 - timed - counted;
    assert_eq!(
        (rows(&cells, 3).pop(), &runs[1..3]),
        (
            Some(
                "  chips and the column menu write into the query \u{b7} edits re-de\u{2026} \
                 10 rows \u{b7} 0 ms \u{2502}  sort   filter   group   join   edit"
                    .to_string()
            ),
            &[
                sized_run(&h, TypeRole::Caption, count, GRAY, "10 rows"),
                sized_run(&h, TypeRole::Small, count + counted + 6, MUTED, time),
            ][..],
        ),
    );
}

/// A relation's tab reads its qualified name in one color, since no file's
/// extension tints a suffix of it.
#[test]
fn the_tab_of_a_relation_reads_its_qualified_name() {
    let mut h = TestHarness::with_size(120, 24);
    h.stoat.stoatty = false;
    h.stoat.settings.ui_tab_bar = Some(TabBarMode::Always);
    h.stoat.active_workspace_mut().name = "ws".to_string();
    let h = shown_duck(h, SALES_SQL);
    let text = h.rendered_text();
    let bar = text.lines().next().expect("the tab bar row");
    let start = bar[..bar.find("main.sales").expect("the bar names the relation")]
        .chars()
        .count() as u16;
    let buf = h.rendered_buffer();
    let colors: Vec<Color> = (start..start + 10).map(|x| buf[(x, 0)].fg).collect();
    let one_run = vec![colors[0]; 10];

    assert_eq!((bar.trim_end(), colors), (" ws   main.sales", one_run));
}

/// A database file's view lists its catalog in the pane's first 26 columns,
/// each row indented by what it stands for, then its name in its kind's color
/// and its label in the disabled text color. The column after the panel shows
/// the window ground, and the row of the shown relation, `sales`, fills across
/// the panel with the selection background.
#[test]
fn the_catalog_panel_lists_the_database_in_cells() {
    let h = catalog_in_cells_at(120);
    let area = focused_area(&h);
    let (panel, lines) = (area.x..area.x + 26, area.y..area.y + 7);
    let rows = [
        (" stoat.duckdb db", "ui.table.catalog.database"),
        ("  main schema", "ui.text.muted"),
        ("    reps table \u{b7} 6", "ui.text"),
        ("    sales table \u{b7} 10", "ui.text"),
        ("    rev_by_rep view", "ui.table.catalog.view"),
        ("  staging schema", "ui.text.muted"),
        ("    returns_raw table \u{b7} 2", "ui.text"),
    ];
    let inks = |row: &str, y: u16| {
        let name = row.len() - row.trim_start().len();
        let label = name + row[name..].find(' ').expect("a label") + 1;
        [name, label].map(|at| ink(&h, panel.start + at as u16, y))
    };
    let buf = h.rendered_buffer();
    let ground = h.stoat.theme.get("ui.surface.ground").bg;
    let selected = h.stoat.theme.get("ui.selection").bg.expect("a selection");
    let panel_runs: Vec<_> = runs_of(&h, selected)
        .into_iter()
        .filter(|(_, run)| run.start < panel.end)
        .collect();
    let label = scope_fg(&h, "ui.text.disabled");

    assert_eq!(
        (
            lines
                .clone()
                .map(|y| field(&h, y, panel.clone()))
                .collect::<Vec<_>>(),
            rows.iter()
                .zip(lines.clone())
                .map(|(&(row, _), y)| inks(row, y))
                .collect::<Vec<_>>(),
            lines
                .map(|y| (buf[(panel.end, y)].symbol(), Some(buf[(panel.end, y)].bg)))
                .collect::<Vec<_>>(),
            panel_runs,
        ),
        (
            rows.map(|(row, _)| format!("{row:<26}")).to_vec(),
            rows.map(|(_, scope)| [scope_fg(&h, scope), label]).to_vec(),
            vec![(" ", ground); 7],
            vec![(area.y + 3, panel)],
        ),
    );
}

/// A catalog row gives each wide char of its name two cells, so its label
/// stands a blank cell past both cells of the name's last char. A name wider
/// than the panel by its cells ends in U+2026 inside it.
#[test]
fn a_catalog_row_gives_a_wide_char_two_cells() {
    let (tokyo, long) = ("\u{6771}\u{4eac}", "\u{6771}".repeat(12));
    let mut h = TestHarness::with_size(120, 24);
    h.stoat.stoatty = false;
    let h = shown_catalog(
        h,
        &format!(
            "CREATE TABLE \"{tokyo}\" (n INTEGER); INSERT INTO \"{tokyo}\" VALUES (1); \
             CREATE TABLE \"{long}\" (n INTEGER); INSERT INTO \"{long}\" VALUES (1);"
        ),
    );
    let area = focused_area(&h);

    assert_eq!(
        [2, 3].map(|row| field(&h, area.y + row, area.x..area.x + 26)),
        [
            format!("{:<26}", "    \u{6771} \u{4eac}  table \u{b7} 1"),
            format!("    {}\u{2026} ", "\u{6771} ".repeat(10)),
        ],
    );
}

/// A theme that sets no `ui.text.disabled`, as default_dark, draws a catalog
/// row's label in `ui.text.muted`, not in the `ui.text` its parent scope gives.
#[test]
fn a_catalog_label_falls_back_to_muted_text() {
    let mut h = themed(
        TestHarness::with_size(120, 24),
        DEFAULT_KEYMAP,
        "default_dark",
    );
    h.stoat.stoatty = false;
    let h = shown_catalog(h, &catalog_sql());
    let area = focused_area(&h);

    assert_eq!(
        (
            h.stoat.theme.try_get_own("ui.text.disabled"),
            ink(&h, area.x + 9, area.y + 2),
        ),
        (None, scope_fg(&h, "ui.text.muted")),
    );
}

/// The `files` heading draws at the database's indent in
/// `ui.table.catalog.files` with its label `raw`, and a file's path at a
/// schema's indent in `ui.text.dim`.
#[test]
fn the_files_section_draws_its_heading_and_files() {
    let mut h = TestHarness::with_size(120, 24);
    h.stoat.stoatty = false;
    let h = catalog_with_a_file(h);
    let area = focused_area(&h);
    let inks = |x: u16, y: u16, len: u16| (x..x + len).map(|x| ink(&h, x, y)).collect::<Vec<_>>();

    assert_eq!(
        (
            field(&h, area.y + 7, area.x..area.x + 10),
            inks(area.x + 1, area.y + 7, 5),
            field(&h, area.y + 8, area.x..area.x + 14),
            inks(area.x + 2, area.y + 8, 11),
        ),
        (
            " files raw".to_string(),
            vec![scope_fg(&h, "ui.table.catalog.files"); 5],
            "  returns.csv ".to_string(),
            vec![scope_fg(&h, "ui.text.dim"); 11],
        ),
    );
}

/// A catalog row marked new draws its name in `ui.table.catalog.created`.
#[test]
fn a_created_table_draws_in_the_created_color() {
    let mut h = catalog_in_cells_at(120);
    if let Some(catalog) = focused_catalog(&mut h) {
        catalog.rows[2].kind = CatalogKind::Created;
    }
    h.snapshot();
    let area = focused_area(&h);

    assert_eq!(
        (area.x + 4..area.x + 8)
            .map(|x| ink(&h, x, area.y + 2))
            .collect::<Vec<_>>(),
        vec![scope_fg(&h, "ui.table.catalog.created"); 4],
    );
}

/// A pane under 80 cells wide draws a database file's view without its
/// catalog panel, each row under the tab row and over the status row as the
/// view draws with no catalog.
#[test]
fn a_narrow_pane_draws_no_catalog_panel() {
    let inner = |h: TestHarness| {
        let text = h.rendered_text();
        let rows: Vec<String> = text.lines().map(str::to_string).collect();
        rows[1..rows.len() - 1].to_vec()
    };

    assert_eq!(
        inner(catalog_in_cells_at(79)),
        inner(duck_in_cells_at(79, &catalog_sql())),
    );
}

/// A press on the catalog panel lands on no row of the grid beside it, so the
/// cursor stays where it was, and the panel takes the keys.
#[test]
fn a_press_on_the_catalog_panel_moves_no_cursor() {
    let mut h = catalog_in_cells_at(120);
    let area = focused_area(&h);
    press(&mut h, area.x + 10, area.y + 6);

    assert_eq!(
        press_state(&h),
        ((0, 0), None, TableFocus::Catalog, "normal")
    );
}

/// A pixel press on the catalog panel lands on the row under it, the rows
/// 18 px apart from 4 px under the pane's top, and a pixel press on the grid
/// beside it lands on the cell under it. The pane's pool reports both from
/// the pane's corner.
///
/// The last px of the third row lands on `reps`, which selects it and gives
/// the panel the keys. The press on `south` then gives the grid the keys back
/// with the cursor on that cell. A press with no report stands for the middle
/// of its cell, so one on the panel's second cell row, 27 px down, lands on
/// `main`.
#[test]
fn pixel_presses_land_on_the_catalog_row_and_the_grid_cell_under_them() {
    let mut h = catalog_in_pixels(120);
    let area = focused_area(&h);
    let (left, top) = (i32::from(area.x) * 9, i32::from(area.y) * 18);
    let pressed = |h: &TestHarness| {
        let (cursor, menu, focus, _) = press_state(h);
        let catalog = h
            .stoat
            .active_workspace()
            .focused_table()
            .and_then(|table| table.catalog.as_ref());
        (catalog.map(|catalog| catalog.selected), cursor, menu, focus)
    };
    pool_press(&mut h, [left + 50, top + 4 + 3 * 18 - 1]);
    let on_panel = pressed(&h);
    let [x, y] = run_px(&h, 2, "south").map(|px| i32::try_from(px).expect("a px"));
    pool_press(&mut h, [left + x + 4, top + y + 8]);
    let on_grid = pressed(&h);
    press(&mut h, area.x + 5, area.y + 1);

    assert_eq!(
        [on_panel, on_grid, pressed(&h)],
        [
            (Some(2), (0, 0), None, TableFocus::Catalog),
            (Some(2), (2, 2), None, TableFocus::Grid),
            (Some(1), (2, 2), None, TableFocus::Catalog),
        ],
    );
}

/// A pixel table beside its catalog stands on two islands, each with the
/// sides of the island the view draws alone but where the two face.
///
/// The panel's island owns the pane's first 25 columns and reaches 4 px past
/// them, so it ends 230 px from its left side, 1 px into the window margin.
/// The grid's island owns the columns from the 27th and reaches 6 px back, so
/// the two stand 8 px apart. The two columns between them show the window
/// ground.
#[test]
fn the_catalog_panel_is_its_own_island_230_px_wide() {
    let h = catalog_in_pixels(120);
    let area = focused_area(&h);
    let alone = islands(&duck_in_pixels(&catalog_sql()));
    let [(_, [top, right, bottom, left])] = alone[..] else {
        panic!("one island under the view alone, not {alone:?}");
    };
    let grid = Rect {
        x: area.x + 27,
        width: area.width - 27,
        ..area
    };
    let buf = h.rendered_buffer();
    let between: Vec<_> = (area.y..area.bottom())
        .flat_map(|y| [25, 26].map(|x| Some(buf[(area.x + x, y)].bg)))
        .collect();
    let ground = h.stoat.theme.get("ui.surface.ground").bg;

    assert_eq!(
        (islands(&h), between),
        (
            vec![
                (
                    Rect { width: 25, ..area },
                    [top, Edge::Outset(4), bottom, left]
                ),
                (grid, [top, right, bottom, Edge::Outset(6)]),
            ],
            vec![ground; 2 * usize::from(area.height)],
        ),
    );
}

/// A pixel catalog draws only the rows whose 18 px fit above its island's
/// bottom.
///
/// On a terminal 8 rows high the pane takes 6, 108 px, and its island reaches
/// 12 px down into the status band, so it ends 120 px under the pane's top.
/// The sixth row ends 112 px under it and the seventh would end at 130 px, so
/// the panel lists the rows down to `staging`, and `returns_raw` draws
/// nowhere.
#[test]
fn catalog_rows_stop_at_the_island_bottom() {
    let h = themed(
        TestHarness::with_size(120, 8),
        DEFAULT_KEYMAP,
        "ermine_night",
    );
    let h = shown_catalog(pixel_stoatty(h), &catalog_sql());
    let texts: Vec<String> = catalog_marks(&h, ..)
        .0
        .into_iter()
        .map(|(_, run)| run.3)
        .collect();
    let cut = placed(&h)
        .into_iter()
        .any(|(_, command)| matches!(command, Command::TextRun(run) if run.text == "returns_raw"));

    assert_eq!(
        (focused_area(&h).height, cut, texts),
        (
            6,
            false,
            [
                "stoat.duckdb",
                "db",
                "main",
                "schema",
                "reps",
                "table \u{b7} 6",
                "sales",
                "table \u{b7} 10",
                "rev_by_rep",
                "view",
                "staging",
                "schema",
            ]
            .map(String::from)
            .to_vec(),
        ),
    );
}

/// A pixel catalog draws a row every 18 px from 4 px under its island's top,
/// the name at the Caption size 8, 20, or 32 px into the island by what the
/// row stands for, and the label at the Small size 6 px after the name.
///
/// The island's left stands 1 px into the window margin. With no tab bar its
/// top is the pane's, so the first row's top stands 4 px under the pane's.
/// Under a shown tab bar the island reaches 4 px up into the bar's band, so
/// the first row's top is the pane's.
#[test]
fn catalog_rows_sit_on_an_18_px_pitch_at_the_board_indents() {
    let mut banded = themed(
        TestHarness::with_size(120, 24),
        DEFAULT_KEYMAP,
        "ermine_night",
    );
    banded.stoat.settings.ui_tab_bar = Some(TabBarMode::Always);
    let banded = shown_catalog(pixel_stoatty(banded), &catalog_sql());
    let h = catalog_in_pixels(120);
    let rows = [
        (8, "stoat.duckdb", "db", "ui.table.catalog.database"),
        (20, "main", "schema", "ui.text.muted"),
        (32, "reps", "table \u{b7} 6", "ui.text"),
        (32, "sales", "table \u{b7} 10", "ui.text"),
        (32, "rev_by_rep", "view", "ui.table.catalog.view"),
        (20, "staging", "schema", "ui.text.muted"),
        (32, "returns_raw", "table \u{b7} 2", "ui.text"),
    ];
    let runs = |h: &TestHarness, below: i32| {
        let area = focused_area(h);
        let left = i32::from(area.x) * 9 - 1;
        let rgb = |name| style_rgb(Some(scope_fg(h, name))).expect("an RGB color");
        let small = h.stoat.theme.type_scale(TypeRole::Small);
        let tops = (i32::from(area.y) * 18 + below..).step_by(18);
        rows.iter()
            .zip(tops)
            .flat_map(|(&(indent, name, sub, scope), y)| {
                let name = sized_run(h, TypeRole::Caption, left + indent, rgb(scope), name);
                let advance = text_run::advance_sixteenths(name.3.chars().count(), name.1);
                let col = name.0 + i16::try_from(advance + M1.cols(6)).expect("a label col");
                let label = (col, small, rgb("ui.text.disabled"), sub.to_string());
                [(y, name), (y, label)]
            })
            .collect::<Vec<_>>()
    };

    assert_eq!(
        [
            catalog_marks(&h, catalog_rows(&h)).0,
            catalog_marks(&banded, catalog_rows(&banded)).0,
        ],
        [runs(&h, 4), runs(&banded, 0)],
    );
}

/// The selected row of a pixel catalog, the shown relation's, fills one bar
/// across its island, 230 px wide from the island's left and 18 px tall, in
/// the `ui.selection` background with square corners.
#[test]
fn the_selected_catalog_row_is_one_bar_across_the_panel() {
    let h = catalog_in_pixels(120);
    let area = focused_area(&h);
    let selected = style_rgb(h.stoat.theme.get("ui.selection").bg).expect("an RGB selection");
    let left = px_col(i32::from(area.x) * 9 - 1);
    let top = i32::from(area.y) * 18 + 4 + 3 * 18;

    assert_eq!(
        catalog_marks(&h, catalog_rows(&h)).1,
        [(left, M1.px_cols(230), top, M1.rows16(18), selected, 0)],
    );
}

/// A catalog panel's foot stands a blank line under its rows. A rule runs a
/// cell inside each side of the panel in `ui.divider`, and the lines under it
/// list the panel's labeled keys from the second cell, wrapped by whole hint,
/// each key in `ui.table.catalog.key` and the words after it in
/// `ui.text.muted`.
#[test]
fn the_catalog_foot_lists_its_keys_under_a_rule() {
    let h = catalog_in_cells_at(120);
    let area = focused_area(&h);
    let (x, y) = (area.x, area.y + 7);
    let (rule, key, words) = (
        scope_fg(&h, "ui.divider"),
        scope_fg(&h, "ui.table.catalog.key"),
        scope_fg(&h, "ui.text.muted"),
    );

    assert_eq!(
        (
            (y..y + 5)
                .map(|y| field(&h, y, x..x + 26))
                .collect::<Vec<_>>(),
            [
                (1, 1),
                (24, 1),
                (1, 2),
                (5, 2),
                (9, 2),
                (12, 2),
                (16, 2),
                (1, 3),
                (3, 3),
                (1, 4),
                (3, 4),
                (15, 4),
                (17, 4)
            ]
            .map(|(dx, dy)| ink(&h, x + dx, y + dy)),
        ),
        (
            vec![
                " ".repeat(26),
                format!(" {} ", "\u{2500}".repeat(24)),
                format!("{:<26}", " Tab grid \u{b7} Ret open \u{b7}"),
                format!("{:<26}", " i import csv \u{b7}"),
                format!("{:<26}", " n new table \u{b7} d drop"),
            ],
            [
                rule, rule, key, words, words, key, words, key, words, key, words, key, words
            ],
        ),
    );
}

/// A catalog panel draws its foot only where the rule and every line of its
/// keys fit under its rows, and draws none for a keymap that labels none of
/// its keys. A pane 12 rows high fits the seven rows, the blank line, the
/// rule, and the three lines of keys, and one 11 rows high fits none of the
/// foot.
#[test]
fn a_catalog_foot_draws_only_where_it_fits() {
    let foot = |rows: u16, hints: bool| {
        let mut h = TestHarness::with_size(120, rows);
        h.stoat.stoatty = false;
        let mut h = shown_catalog(h, &catalog_sql());
        if !hints && let Some(catalog) = focused_catalog(&mut h) {
            catalog.hints.clear();
        }
        h.snapshot();
        let area = focused_area(&h);
        let lines = (area.y + 8..area.bottom())
            .map(|y| field(&h, y, area.x..area.x + 26).trim_end().to_string())
            .collect::<Vec<_>>();
        (area.height, lines)
    };

    assert_eq!(
        [foot(12, true), foot(13, true), foot(13, false)],
        [
            (11, vec![String::new(), String::new(), String::new()]),
            (
                12,
                vec![
                    format!(" {}", "\u{2500}".repeat(24)),
                    " Tab grid \u{b7} Ret open \u{b7}".to_string(),
                    " i import csv \u{b7}".to_string(),
                    " n new table \u{b7} d drop".to_string(),
                ],
            ),
            (
                12,
                vec![String::new(), String::new(), String::new(), String::new()],
            ),
        ],
    );
}

/// A pixel catalog's foot rules a 1 px line 8 px under its last row, 8 px
/// inside each side of its island, in `ui.divider`. The keys follow at the
/// Small size from 8 px in, wrapped by whole hint, on lines 15 px apart from
/// 6 px under the rule, each run centered on its line. Four hints wrap after
/// the second, whose ` \u{b7}` ends the first line.
#[test]
fn the_catalog_foot_in_pixels_sits_on_the_board_pitch() {
    let mut h = catalog_in_pixels(120);
    if let Some(catalog) = focused_catalog(&mut h) {
        catalog.hints = [
            ("Tab", "grid"),
            ("Ret", "open"),
            ("i", "import"),
            ("d", "drop"),
        ]
        .map(|(key, label)| (key.to_string(), label.to_string()))
        .to_vec();
    }
    h.snapshot();
    let left = i32::from(focused_area(&h).x) * 9 - 1 + 8;
    let rule_top = catalog_rows(&h).end + 8;
    let rgb = |name| style_rgb(Some(scope_fg(&h, name))).expect("an RGB color");
    let small = h.stoat.theme.type_scale(TypeRole::Small);
    let line = |top: i32, texts: [&str; 4]| {
        let mut chars = 0;
        texts
            .into_iter()
            .enumerate()
            .map(|(index, text)| {
                let advance = text_run::advance_sixteenths(chars, small);
                let col = px_col(left) + i16::try_from(advance).expect("a col in the panel");
                chars += text.chars().count();
                let scope = ["ui.table.catalog.key", "ui.text.muted"][index % 2];
                (top, (col, small, rgb(scope), text.to_string()))
            })
            .collect::<Vec<_>>()
    };
    let runs = [
        line(
            rule_top + 5,
            ["Tab", " grid \u{b7} ", "Ret", " open \u{b7}"],
        ),
        line(rule_top + 20, ["i", " import \u{b7} ", "d", " drop"]),
    ]
    .concat();
    let bar = (
        px_col(left),
        M1.px_cols(214),
        rule_top,
        M1.rows16(1),
        rgb("ui.divider"),
        0,
    );

    assert_eq!(catalog_marks(&h, catalog_rows(&h).end..), (runs, vec![bar]));
}

/// A pixel catalog draws its foot only where the foot's last line ends above
/// its island's bottom, and draws none for a keymap that labels none of its
/// keys. The foot's third line ends 190 px under the pane's top. On a
/// terminal 11 rows high the island ends 174 px under it, and on one 12 rows
/// high at 192 px.
#[test]
fn a_pixel_catalog_foot_draws_only_where_it_fits() {
    let foot = |height: u16, hints: bool| {
        let h = themed(
            TestHarness::with_size(120, height),
            DEFAULT_KEYMAP,
            "ermine_night",
        );
        let mut h = shown_catalog(pixel_stoatty(h), &catalog_sql());
        if !hints && let Some(catalog) = focused_catalog(&mut h) {
            catalog.hints.clear();
        }
        h.snapshot();
        let (runs, bars) = catalog_marks(&h, catalog_rows(&h).end..);
        (
            runs.into_iter().map(|(_, run)| run.3).collect::<Vec<_>>(),
            bars.len(),
        )
    };

    assert_eq!(
        [foot(11, true), foot(12, true), foot(12, false)],
        [
            (vec![], 0),
            (
                [
                    "Tab",
                    " grid \u{b7} ",
                    "Ret",
                    " open \u{b7}",
                    "i",
                    " import csv \u{b7}",
                    "n",
                    " new table \u{b7} ",
                    "d",
                    " drop",
                ]
                .map(String::from)
                .to_vec(),
                1,
            ),
            (vec![], 0),
        ],
    );
}

/// The table name prompt draws its box titled ` new table ` over the catalog
/// panel, as wide as the panel and hanging under its first row, which keeps
/// the database in view. The typed name stands in the box's one row.
#[test]
fn the_table_name_prompt_draws_its_titled_box_over_the_panel() {
    let mut h = catalog_in_cells_at(120);
    let area = focused_area(&h);
    let (x, y) = (area.x, area.y);
    let database = field(&h, y, x..x + 27);
    h.type_keys("Tab Tab n");
    h.type_text("top_reps");
    h.snapshot();

    assert_eq!(
        (y..y + 4)
            .map(|y| field(&h, y, x..x + 27))
            .collect::<Vec<_>>(),
        [
            database,
            format!("\u{250c} new table {}\u{2510} ", "\u{2500}".repeat(13)),
            format!("\u{2502}{:<24}\u{2502} ", "top_reps"),
            format!("\u{2514}{}\u{2518} ", "\u{2500}".repeat(24)),
        ],
    );
}

/// The drop confirm draws its box over the middle of the frame, 56 cells wide
/// and 6 rows high. It shows the table's kind and its name, counts its rows
/// beside the database file's name, and lists its keys on its last row.
#[test]
fn the_drop_confirm_names_the_relation_and_lists_its_keys() {
    let mut h = catalog_in_cells_at(120);
    h.type_keys("Tab Tab d");
    h.snapshot();
    let side = |text: &str| format!("\u{2502} {text:<52} \u{2502}");
    let edge = |left: char, right: char| format!("{left}{}{right}", "\u{2500}".repeat(54));

    assert_eq!(
        (9..15).map(|y| field(&h, y, 32..88)).collect::<Vec<_>>(),
        [
            edge('\u{250c}', '\u{2510}'),
            side("drop table main.sales?"),
            side("10 rows \u{b7} stoat.duckdb"),
            side(""),
            side("Ret drop  Esc cancel"),
            edge('\u{2514}', '\u{2518}'),
        ],
    );
}

/// The drop confirm's docked hints box waits for the hints toggle, since the
/// confirm's last row lists its keys. Turned on, the box lists the confirm's
/// keys.
#[test]
fn the_drop_confirm_lists_its_keys_in_the_hints_box_on_request() {
    let mut h = catalog_in_cells_at(120);
    h.type_keys("Tab Tab d");
    h.snapshot();
    let listed = |h: &TestHarness| {
        h.stoat.hints_cache.as_ref().map(|cache| {
            cache
                .rows
                .iter()
                .map(|row| (row.keys.clone(), row.action.clone()))
                .collect::<Vec<_>>()
        })
    };
    let hidden = listed(&h);
    h.stoat.key_hints_visible = true;
    h.snapshot();

    assert_eq!(
        (hidden, listed(&h)),
        (
            None,
            Some(vec![
                ("Ret".to_string(), "drop".to_string()),
                ("Esc".to_string(), "cancel".to_string()),
            ]),
        ),
    );
}

/// The last line of a held join pick's box.
const JOIN_HINT: &str =
    "pick a column in each table, then J: the join is written into the Kit buffer, never hidden";

/// The body rows of `h`'s focused table view as its last paint fit them.
fn body_rows(h: &TestHarness) -> u16 {
    let ws = h.stoat.active_workspace();
    ws.focused_table().expect("a table").viewport.0
}

/// A held join pick draws its box in cells on the three rows over the frame's
/// bottom border, a cell inside the frame, with no ring. The body gives up
/// those three rows.
///
/// The title reads bold in `ui.text`, the sides in `ui.text.dim` with their
/// dots in `ui.text.muted` and the `=` in `ui.table.catalog.key`, and the hint
/// in `ui.text.muted`. The 90-char hint takes the 89 cells of a 120-cell pane
/// beside the catalog with an ellipsis in its last.
#[test]
fn the_join_box_reads_the_held_pick() {
    let mut h = catalog_in_cells_at(120);
    let open = body_rows(&h);
    h.type_keys("End J");
    h.snapshot();
    let area = focused_area(&h);
    let (cols, top) = (area.x + 29..area.right() - 2, area.bottom() - 4);
    let rows: Vec<String> = (top..top + 3)
        .map(|y| field(&h, y, cols.clone()).trim_end().to_string())
        .collect();
    let buf = h.rendered_buffer();
    let inks = [(0, 0), (0, 1), (6, 1), (8, 1), (12, 1), (14, 1), (0, 2)].map(|(x, line)| {
        let cell = &buf[(cols.start + x, top + line)];
        (cell.fg, cell.modifier.contains(Modifier::BOLD))
    });
    let fg = |name| (scope_fg(&h, name), false);

    assert_eq!(
        (rows, [open, body_rows(&h)], inks),
        (
            vec![
                "join \u{b7} built from the grid".to_string(),
                "sales \u{b7} rep = ...".to_string(),
                format!("{}\u{2026}", &JOIN_HINT[..88]),
            ],
            [18, 15],
            [
                (scope_fg(&h, scope::UI_TEXT), true),
                fg(scope::UI_TEXT_DIM),
                fg(scope::UI_TEXT_MUTED),
                fg(scope::UI_TEXT_DIM),
                fg(scope::UI_TABLE_CATALOG_KEY),
                fg(scope::UI_TEXT_DIM),
                fg(scope::UI_TEXT_MUTED),
            ],
        ),
    );
}

/// A join line gives each wide char two cells, and a run too long for the
/// room ends in U+2026 inside it.
///
/// The column's cut ends a cell short of the room, which no wide char fits,
/// and the line ends at the cut, so that cell stays blank.
#[test]
fn a_join_line_gives_a_wide_char_two_cells() {
    let (tokyo, long) = ("\u{6771}\u{4eac}", format!("x{}", "\u{6771}".repeat(45)));
    let mut h = TestHarness::with_size(120, 24);
    h.stoat.stoatty = false;
    let mut h = shown_catalog(
        h,
        &format!(
            "CREATE TABLE \"{tokyo}\" (\"{long}\" INTEGER); \
             INSERT INTO \"{tokyo}\" VALUES (1);"
        ),
    );
    h.type_keys("End J");
    h.snapshot();
    let area = focused_area(&h);

    assert_eq!(
        field(&h, area.bottom() - 3, area.x + 29..area.right() - 2),
        format!(
            "\u{6771} \u{4eac}  \u{b7} `x{}\u{2026} ",
            "\u{6771} ".repeat(39)
        ),
    );
}

/// A held join pick's pixel box is a backdrop ring in `ui.border.inactive`
/// with 6 px corners, 6 px inside the frame's inner left, right, and bottom,
/// and 61 px tall. Its three lines stand 8 px inside the ring's stroke at the
/// Caption size, from 4 px under it and 18 px apart. The title reads bold in
/// `ui.text`, the sides in `ui.text.dim` with their dots in `ui.text.muted`
/// and the `=` in `ui.table.catalog.key`, and the hint in `ui.text.muted`.
///
/// The ring's 1 px strokes and 8 px pads leave its 800 px box 782 px of text,
/// which fits 86 chars of 9 px, the hint's first 85 and an ellipsis.
#[test]
fn the_join_box_in_pixels_sits_6_px_inside_the_frame() {
    let mut h = catalog_in_pixels(120);
    h.type_keys("End J");
    h.snapshot();
    let [_, right, bottom, left] = frame_inner(&h);
    let top = bottom - 6 - 61;
    let rgb = |name| style_rgb(h.stoat.theme.get(name).fg).expect("an RGB color");
    let border = rgb(scope::UI_BORDER_INACTIVE);
    let mut rings = Vec::new();
    let mut runs = Vec::new();
    for (nudge, command) in placed(&h) {
        match command {
            Command::Panel(ring)
                if ring.border == border && ring.fill.is_none() && outer(&ring, nudge)[2] > top =>
            {
                rings.push((outer(&ring, nudge), ring.corner_radius, ring.backdrop));
            },
            Command::TextRun(run) if (top..bottom).contains(&px_top(run.row, nudge)) => {
                runs.push((
                    run.col,
                    px_top(run.row, nudge),
                    run.text,
                    run.color,
                    run.bold,
                ));
            },
            _ => {},
        }
    }

    let caption = h.stoat.theme.type_scale(TypeRole::Caption);
    let at = |chars| {
        let advance = text_run::advance_sixteenths(chars, caption);
        px_col(left + 15) + i16::try_from(advance).expect("a column on screen")
    };
    let lines = [
        (
            0,
            5,
            "join \u{b7} built from the grid",
            scope::UI_TEXT,
            true,
        ),
        (0, 23, "sales", scope::UI_TEXT_DIM, false),
        (5, 23, " \u{b7} ", scope::UI_TEXT_MUTED, false),
        (8, 23, "rep", scope::UI_TEXT_DIM, false),
        (11, 23, " = ", scope::UI_TABLE_CATALOG_KEY, false),
        (14, 23, "...", scope::UI_TEXT_DIM, false),
        (
            0,
            41,
            &format!("{}\u{2026}", &JOIN_HINT[..85]),
            scope::UI_TEXT_MUTED,
            false,
        ),
    ]
    .map(|(chars, line, text, name, bold)| {
        (at(chars), top + line - 2, text.to_string(), rgb(name), bold)
    });

    assert_eq!(
        (rings, runs),
        (
            vec![([top, right - 6, bottom - 6, left + 6], 6, true)],
            lines.to_vec(),
        ),
    );
}

/// A press on a held join pick's box in cells lands on no body row, since the
/// body gave up the box's rows. In a pane 15 rows high the body would show a
/// sale on the box's first row.
#[test]
fn a_press_on_the_join_box_moves_no_cursor() {
    let mut h = TestHarness::with_size(120, 16);
    h.stoat.stoatty = false;
    let mut h = shown_catalog(h, &catalog_sql());
    h.type_keys("J");
    h.snapshot();
    let area = focused_area(&h);
    press(&mut h, area.x + 40, area.bottom() - 4);

    assert_eq!(
        (area.height, press_state(&h)),
        (15, ((0, 0), None, TableFocus::Grid, "normal")),
    );
}

/// The report of a catalog view's join of `main.sales` and `main.reps`.
const SALES_REPS_REPORT: &str = "inner \u{b7} 10 of 10 rows match \u{b7} 0 unmatched";

/// Pick `rep` of `main.sales` in `h`, show `main.reps` from the panel, pick
/// its `id`, and paint the frame once the count lands.
fn join_sales_and_reps(h: &mut TestHarness) {
    h.type_keys("End J Tab Tab k Enter");
    h.settle();
    h.type_keys("Tab J");
    h.settle();
    h.snapshot();
}

/// The count's report follows the join line in cells three cells after it,
/// in `ui.text.muted`.
#[test]
fn the_join_box_shows_its_report_after_the_line() {
    let mut h = catalog_in_cells_at(120);
    join_sales_and_reps(&mut h);
    let area = focused_area(&h);
    let (x, y) = (area.x + 29, area.bottom() - 3);

    assert_eq!(
        (
            field(&h, y, x..area.right() - 2).trim_end().to_string(),
            ink(&h, x + 26, y),
        ),
        (
            format!("sales \u{b7} rep = reps \u{b7} id   {SALES_REPS_REPORT}"),
            scope_fg(&h, scope::UI_TEXT_MUTED),
        ),
    );
}

/// A pixel join box draws the count's report at the Caption size in
/// `ui.text.muted` 24 px after the line's 23 chars, 43 sixteenths of a
/// 9 px cell.
#[test]
fn the_join_box_report_in_pixels_stands_24_px_after_the_line() {
    let mut h = catalog_in_pixels(120);
    join_sales_and_reps(&mut h);
    let [_, _, bottom, left] = frame_inner(&h);
    let line = bottom - 6 - 61 + 21;
    let runs: Vec<_> = placed(&h)
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::TextRun(run) if px_top(run.row, nudge) == line => {
                Some((run.col, run.text, run.color))
            },
            _ => None,
        })
        .collect();

    let rgb = |name| style_rgb(h.stoat.theme.get(name).fg).expect("an RGB color");
    let (dim, muted) = (rgb(scope::UI_TEXT_DIM), rgb(scope::UI_TEXT_MUTED));
    let caption = h.stoat.theme.type_scale(TypeRole::Caption);
    let at = |chars, gap| {
        let advance = text_run::advance_sixteenths(chars, caption) + gap;
        px_col(left + 15) + i16::try_from(advance).expect("a column on screen")
    };
    assert_eq!(
        runs,
        [
            (at(0, 0), "sales", dim),
            (at(5, 0), " \u{b7} ", muted),
            (at(8, 0), "rep", dim),
            (at(11, 0), " = ", rgb(scope::UI_TABLE_CATALOG_KEY)),
            (at(14, 0), "reps", dim),
            (at(18, 0), " \u{b7} ", muted),
            (at(21, 0), "id", dim),
            (at(23, 43), SALES_REPS_REPORT, muted),
        ]
        .map(|(col, text, color)| (col, text.to_string(), color)),
    );
}

/// A pane that narrows past the catalog panel's 80 cells draws no panel, so a
/// panel that held the keys hands them to the grid, and `Tab` in the query
/// then goes back to the grid.
#[test]
fn a_pane_too_narrow_for_the_panel_returns_the_keys_to_the_grid() {
    let state = |h: &TestHarness| {
        let table = h.stoat.active_workspace().focused_table().expect("a table");
        (
            table.focus,
            table.catalog.as_ref().map(|catalog| catalog.shown),
        )
    };
    let mut h = catalog_in_cells_at(120);
    h.type_keys("Tab Tab");
    let held = state(&h);
    h.resize(79, 24);
    let narrowed = state(&h);
    h.type_keys("Tab Tab");

    assert_eq!(
        [held, narrowed, state(&h)],
        [
            (TableFocus::Catalog, Some(true)),
            (TableFocus::Grid, Some(false)),
            (TableFocus::Grid, Some(false)),
        ],
    );
}

/// The screen px rows from the top of `h`'s focused pane down to where the
/// seven rows of [`catalog_sql`]'s catalog end in a pixel island whose rows
/// start 4 px under the pane's top, above where the panel's foot stands.
fn catalog_rows(h: &TestHarness) -> Range<i32> {
    let top = i32::from(focused_area(h).y) * 18;
    top..top + 4 + 7 * 18
}

/// The catalog of `h`'s focused table view.
fn focused_catalog(h: &mut TestHarness) -> Option<&mut Catalog> {
    h.stoat
        .active_workspace_mut()
        .focused_table_mut()
        .and_then(|table| table.catalog.as_mut())
}

/// The Table Frame of a pixel table beside its catalog stands 6 px inside the
/// grid's island, which reaches 6 px before the grid's first column, so the
/// ring's left runs on that column's left edge. Its other sides stand where
/// they stand under the view alone.
#[test]
fn the_table_frame_stands_inside_the_grid_island() {
    let h = catalog_in_pixels(120);
    let area = focused_area(&h);
    let [top, right, bottom, _] = frame_inner(&duck_in_pixels(&catalog_sql()));

    assert_eq!(
        frame_inner(&h),
        [top, right, bottom, (i32::from(area.x) + 27) * 9 + 1],
    );
}

/// A terminal that is not stoatty draws a database file's view with its
/// catalog in the pane's first 26 columns of cells, and declares no island.
#[test]
fn a_cell_terminal_keeps_the_cell_catalog() {
    let mut h = pixel_stoatty(themed(
        TestHarness::with_size(120, 24),
        DEFAULT_KEYMAP,
        "ermine_night",
    ));
    h.stoat.stoatty = false;
    let h = shown_catalog(h, &catalog_sql());
    let area = focused_area(&h);

    assert_eq!(
        (islands(&h), field(&h, area.y, area.x..area.x + 26)),
        (vec![], format!("{:<26}", " stoat.duckdb db")),
    );
}

/// A press with no pool report on a pixel table beside its catalog maps the
/// middle of its cell from the grid's first column, so a press on a cell of
/// the grid moves the cursor there. A press on the panel then leaves the
/// grid's cursor where it was.
#[test]
fn a_pixel_press_beside_the_catalog_maps_from_the_grid() {
    let mut h = catalog_in_pixels(120);
    let area = focused_area(&h);
    let line = grid_line(&h, 1, Some(2));
    let (col, ..) = grid_runs(&h, line)
        .into_iter()
        .find(|run| run.3 == "south")
        .expect("a run of south on the third row");
    let x = u16::try_from((i32::from(col) * 9 / 16 + 4) / 9).expect("a cell on screen");
    let y = (area.y..area.bottom())
        .find(|row| (line..line + 18).contains(&(i32::from(*row) * 18 + 9)))
        .expect("a cell whose middle lies on the third row");

    press(&mut h, x, y);
    let on_grid = press_state(&h).0;
    press(&mut h, area.x + 10, y);

    assert_eq!([on_grid, press_state(&h).0], [(2, 2), (2, 2)]);
}

/// The rect and the sides of each island over the rows of `h`'s focused pane,
/// a backdrop panel in the editor surface's fill, in the order they go out.
fn islands(h: &TestHarness) -> Vec<(Rect, [Edge; 4])> {
    let area = focused_area(h);
    placed(h)
        .into_iter()
        .filter_map(|(_, command)| match command {
            Command::Panel(panel)
                if panel.backdrop
                    && panel.fill == Some(SURFACE)
                    && (panel.top, panel.height) == (area.y, area.height) =>
            {
                let rect = Rect::new(panel.left, panel.top, panel.width, panel.height);
                Some((rect, panel.edges))
            },
            _ => None,
        })
        .collect()
}

/// The text runs, each with its px top, and the bars that `h` draws with their
/// tops on the screen px rows `rows` of its focused pane, left of its 26th
/// column, where only a pixel catalog panel draws.
fn catalog_marks(
    h: &TestHarness,
    rows: impl RangeBounds<i32>,
) -> (Vec<(i32, StripRun)>, Vec<StripBar>) {
    let area = focused_area(h);
    let end = px_col((i32::from(area.x) + 25) * 9);
    let pane = i32::from(area.y) * 18..i32::from(area.bottom()) * 18;
    let within = |top: i32| pane.contains(&top) && rows.contains(&top);
    let (mut runs, mut bars) = (vec![], vec![]);
    for (nudge, command) in placed(h) {
        match command {
            Command::TextRun(run) if run.col < end && within(px_top(run.row, nudge)) => {
                let top = px_top(run.row, nudge);
                runs.push((top, (run.col, run.scale, run.color, run.text)));
            },
            Command::Bar(bar) if bar.x < end && within(px_top(bar.y, nudge)) => {
                let top = px_top(bar.y, nudge);
                bars.push((bar.x, bar.width, top, bar.height, bar.color, bar.radius));
            },
            _ => {},
        }
    }
    (runs, bars)
}

/// The header of a relation whose rows came straight from DuckDB follows each
/// column's name with its DuckDB type, in the header's type color. Each column
/// is as wide as its name and type, but the dates', whose cells are wider.
#[test]
fn the_header_of_a_relation_carries_duckdb_types() {
    let h = duck_in_cells(SALES_SQL);
    let header = "      order_id BIGINT  date DATE   region VARCHAR  product VARCHAR  \
                  qty INTEGER  revenue DECIMAL(10,2)  rep VARCHAR";

    assert_eq!(
        (
            rows(&h, 4).pop(),
            [15, 28, 42, 59, 72, 89, 108].map(|x| ink(&h, x, 3)),
        ),
        (
            Some(header.to_string()),
            [scope_fg(&h, scope::UI_TABLE_HEADER_TYPE); 7],
        ),
    );
}

/// A query DuckDB runs only in part leaves the native engine to finish its
/// rows, so the header names the columns with no Type Tag beside them.
#[test]
fn a_natively_finished_relation_result_carries_no_tags() {
    let mut h = duck_in_cells(SALES_SQL);
    ran_query(&mut h, "derive {double = qty * 2}");
    let header = rows(&h, 4).pop().expect("the header row");

    assert_eq!(
        header.split_whitespace().collect::<Vec<_>>(),
        [
            "order_id", "date", "region", "product", "qty", "revenue", "rep", "double"
        ],
    );
}

/// The Column Menu of a relation's column reads the column's DuckDB type in
/// its heading, between its name and its distinct count.
#[test]
fn the_column_menu_of_a_relation_reads_the_duckdb_type() {
    let mut h = duck_in_cells(SALES_SQL);
    h.type_keys("l l l m");
    h.snapshot();
    let heading = h
        .rendered_text()
        .lines()
        .position(|line| line.contains("product \u{b7} VARCHAR \u{b7} 4 distinct"));

    assert_eq!(heading, Some(5));
}

/// A relation's pixel header draws each column's DuckDB type 5 px after its
/// name, at the Small size and not bold, in the header's type color. Each
/// column is as wide as its name and type at the Ui size, but the dates',
/// whose cells are wider, and a column of numbers stands both flush right.
#[test]
fn the_pixel_header_of_a_relation_tags_each_column() {
    let h = duck_in_pixels(SALES_SQL);
    let runs: Vec<_> = header_runs(&h).into_iter().take(4).collect();

    assert_eq!(
        runs,
        [
            tagged_column(&h, &[], 15, true, ("order_id", "BIGINT"), &[]),
            tagged_column(&h, &[15], 10, false, ("date", "DATE"), &[]),
        ]
        .concat(),
    );
}

/// A relation's sorted column draws the sort's mark 4 px after its DuckDB
/// type, which stays 5 px after the name.
#[test]
fn a_sorted_relation_column_draws_its_mark_after_the_tag() {
    let mut h = duck_in_pixels(SALES_SQL);
    ran_query(&mut h, "sort {-qty}");
    let qty: Vec<_> = header_runs(&h)
        .into_iter()
        .skip_while(|(.., text)| text != "qty")
        .take(3)
        .collect();
    let mark = [("\u{25bc}", SORT_CHIP[1])];

    assert_eq!(
        qty,
        tagged_column(&h, &[15, 10, 14, 15], 13, true, ("qty", "INTEGER"), &mark),
    );
}

/// A file's pixel header draws each column's name alone, with no Type Tag.
#[test]
fn the_pixel_header_of_a_csv_draws_no_tag() {
    let h = shown_in_pixels("sales.csv", SALES_CSV);
    let texts: Vec<String> = header_runs(&h).into_iter().map(|(.., text)| text).collect();

    assert_eq!(texts, SALES_COLUMNS.map(|(name, ..)| name));
}

/// The header of a relation with nested columns tags a STRUCT with its field
/// names alone, a list of STRUCTs with the bare word, and a list with its
/// element, while a scalar keeps DuckDB's own text.
#[test]
fn the_header_of_a_nested_relation_reads_short_tags() {
    let h = duck_in_cells_at(160, ORDERS_SQL);
    let header = rows(&h, 4).pop().expect("the header row");

    assert_eq!(
        parts(&header),
        [
            "order_id BIGINT",
            "customer STRUCT(name, tier, since)",
            "items STRUCT[]",
            "tags VARCHAR[]",
            "meta JSON",
            "total DECIMAL(10,2)",
        ],
    );
}

/// A filter on a field inside a STRUCT marks the STRUCT's column, between its
/// name and its Type Tag, and no other column.
#[test]
fn a_filter_inside_a_struct_marks_its_column() {
    let mut h = duck_in_cells_at(160, ORDERS_SQL);
    ran_query(&mut h, "filter customer.tier == \"gold\"");
    let header = rows(&h, 4).pop().expect("the header row");

    assert_eq!(
        parts(&header),
        [
            "order_id BIGINT",
            "customer \u{25bf} STRUCT(name, tier, since)",
            "items STRUCT[]",
            "tags VARCHAR[]",
            "meta JSON",
            "total DECIMAL(10,2)",
        ],
    );
}

/// A relation's pixel header draws a STRUCT column's field names as its Type
/// Tag, 5 px after the column's name at the Small size.
#[test]
fn the_pixel_header_of_a_nested_relation_reads_short_tags() {
    let h = duck_in_pixels_at(160, ORDERS_SQL);
    let customer: Vec<_> = header_runs(&h)
        .into_iter()
        .skip_while(|(.., text)| text != "customer")
        .take(2)
        .collect();

    assert_eq!(
        customer,
        tagged_column(
            &h,
            &[15],
            34,
            false,
            ("customer", "STRUCT(name, tier, since)"),
            &[]
        ),
    );
}

/// A relation's STRUCT, list, and JSON cells read as their previews in the
/// grid. A STRUCT's marks are muted, its field names take the tree's key color,
/// and its strings the string color. A JSON cell reads its stored text in a
/// string cell's color.
#[test]
fn a_nested_cell_reads_its_preview() {
    let h = duck_in_cells_at(160, ORDERS_SQL);
    let row = rows(&h, 5).pop().expect("body row 0");
    let inks = [
        (23, scope::UI_TEXT_MUTED),
        (24, scope::UI_TABLE_TREE_KEY),
        (30, "syntax.string"),
        (93, scope::UI_TABLE_CELL_STRING),
    ];

    assert_eq!(
        (parts(&row), inks.map(|(x, _)| ink(&h, x, 4))),
        (
            vec![
                "\u{25b8} 1",
                "10245",
                "{name: \"Rue\", tier: \"gold\", \u{2026}}",
                "[{\u{2026}}]",
                "[\"gift\", \"vip\"]",
                r#"{"source":"web","coupon":null}"#,
                "118.00",
            ],
            inks.map(|(_, name)| scope_fg(&h, name)),
        ),
    );
}

/// A row with a nested value leads its number with U+25B8, and with U+25BE
/// once `h l` opens it. The cell grid writes the mark in the gutter's first
/// cell, and the pixel grid draws it in the number's run, which still ends 26
/// px into the frame.
///
/// A harness draws the Small size at a full cell, where the mark, its space,
/// and a digit would start left of the frame's inner left, so the pixel run
/// leaves the space out.
#[test]
fn a_row_with_a_nested_cell_leads_with_its_expander() {
    let mut cells = duck_in_cells(ORDERS_SQL);
    let closed = [4, 5].map(|y| field(&cells, y, 1..4));
    cells.type_keys("h l");
    cells.snapshot();
    let pixels = duck_in_pixels(ORDERS_SQL);

    assert_eq!(
        (closed, field(&cells, 4, 1..4), lead_runs(&pixels, 0)),
        (
            ["\u{25b8} 1".to_string(), "\u{25b8} 2".to_string()],
            "\u{25be} 1".to_string(),
            row_number(&pixels, "\u{25b8}1"),
        ),
    );
}

/// Kai's open row lists its nested values in the cell grid, a row each under
/// it after the block's accent cell, as the StructTable board lists them, and
/// the third row follows the block. A detail row fills the body in
/// `ui.table.detail`'s background.
#[test]
fn an_open_row_lists_its_nested_values_under_it() {
    let mut h = duck_in_cells(ORDERS_SQL);
    h.type_keys("j h l");
    h.snapshot();
    let accents: String = (6..17).map(|y| field(&h, y, 1..2)).collect();
    let details: Vec<String> = (6..17).map(|y| field(&h, y, 2..119)).collect();
    let item = |sku: &str, qty: u8| format!("{{sku: \"{sku}\", qty: {qty}}}");
    let items = [item("mat", 1), item("pen", 4), item("mug", 1)];

    assert_eq!(
        (
            accents,
            details.iter().map(|row| parts(row)).collect::<Vec<_>>(),
            field(&h, 17, 1..4),
            h.rendered_buffer()[(60, 6)].bg,
        ),
        (
            "\u{258e}".repeat(11),
            vec![
                vec!["customer", "STRUCT"],
                vec!["name", "VARCHAR", "\"Kai\""],
                vec!["tier", "VARCHAR", "\"gold\""],
                vec!["since", "VARCHAR", "\"2019\""],
                vec!["items", "STRUCT[] \u{b7} 3"],
                vec!["[0]", "{sku, qty}", items[0].as_str()],
                vec!["[1]", "{sku, qty}", items[1].as_str()],
                vec!["[2]", "{sku, qty}", items[2].as_str()],
                vec!["meta", "JSON"],
                vec!["source", "string", "\"web\""],
                vec!["note", "string", "\"wrap it\""],
            ],
            "\u{25b8} 3".to_string(),
            Color::Rgb(DETAIL_FILL[0], DETAIL_FILL[1], DETAIL_FILL[2]),
        ),
    );
}

/// Kai's open row draws its block at the StructTable board's offsets in a
/// pixel grid.
///
/// The block fills the frame's inner width from the top of the line under the
/// row, 2 px over its first detail row to 2 px under its last, with a 2 px
/// accent at its left. A column's own row reads its label 44 px into the
/// frame and a part's 60 px in, each type at the Small size 162 px in, and
/// each value 280 px in. The third row follows 2 px under the block.
#[test]
fn an_open_row_draws_its_block_at_the_board_offsets() {
    let mut h = duck_in_pixels(ORDERS_SQL);
    h.type_keys("j h l");
    h.snapshot();
    let [_, right, _, left] = frame_inner(&h);
    let inner = M1.px_cols(u32::try_from(right - left).expect("a frame on screen"));
    let (top, height) = (grid_line(&h, 1, Some(2)), M1.rows16(202));
    let (ui, small) = (TypeRole::Ui, TypeRole::Small);

    assert_eq!(
        (
            body_bars(&h, &[DETAIL_FILL, DETAIL_ACCENT]),
            line_runs(&h, top + 2),
            line_runs(&h, top + 20),
            line_runs(&h, top + 204).into_iter().take(1).collect(),
        ),
        (
            vec![
                (DETAIL_FILL, px_col(left), top, inner, height),
                (DETAIL_ACCENT, px_col(left), top, M1.cols(2), height),
            ],
            vec![
                tree_run(&h, 44, ui, false, TREE_KEY, "customer"),
                tree_run(&h, 162, small, false, TREE_TYPE, "STRUCT"),
            ],
            vec![
                tree_run(&h, 60, ui, false, TREE_KEY, "name"),
                tree_run(&h, 162, small, false, TREE_TYPE, "VARCHAR"),
                tree_run(&h, 280, ui, false, TREE_STRING, "\"Kai\""),
            ],
            row_number(&h, "\u{25b8}3"),
        ),
    );
}

/// A detail row in a frame too narrow for its texts cuts the one that reaches
/// a cell's pad before the frame's inner right and draws none after it.
///
/// That bound leaves the label 28 px in a 12 cell terminal and the type 18 px
/// in a 24 cell one. A harness draws both sizes at a full cell of 9 px, so they
/// keep 3 and 2 chars, U+2026 among them.
#[test]
fn a_narrow_pixel_detail_cuts_its_texts_at_the_frame() {
    let runs = |width| {
        let mut h = duck_in_pixels_at(width, ORDERS_SQL);
        h.type_keys("j h l");
        h.snapshot();
        let texts = line_runs(&h, grid_line(&h, 1, Some(2)) + 2);
        texts.into_iter().map(|(.., text)| text).collect::<Vec<_>>()
    };

    assert_eq!(
        [12, 24].map(runs),
        [vec!["cu\u{2026}"], vec!["customer", "S\u{2026}"]],
    );
}

/// A pixel body fits one line fewer while a row is open, since the 6 px of
/// the block's pads and the gap after it do not fit the 18 px pitch of its
/// lines.
#[test]
fn the_pixel_body_fits_one_line_fewer_under_an_open_row() {
    let mut h = duck_in_pixels(ORDERS_SQL);
    let viewport = |h: &TestHarness| {
        let ws = h.stoat.active_workspace();
        ws.focused_table().expect("a table").viewport.0
    };
    let closed = viewport(&h);
    h.type_keys("j h l");
    h.snapshot();

    assert_eq!((closed, viewport(&h)), (17, 16));
}

/// The cursor's detail row of a STRUCT's field offers `+ column` after its
/// value in `ui.table.detail`'s foreground, two cells after the value in a
/// cell grid and 18 px after it at the Small size in a pixel grid. The
/// field's row above it, away from the cursor, offers nothing, nor does a
/// list's element under the cursor, which no name reads.
#[test]
fn the_cursors_detail_row_offers_plus_column() {
    let mut cells = duck_in_cells(ORDERS_SQL);
    let mut pixels = duck_in_pixels(ORDERS_SQL);
    for h in [&mut cells, &mut pixels] {
        h.type_keys("j h l j j j");
        h.snapshot();
    }
    let (name_row, tier_row) = (field(&cells, 7, 2..119), field(&cells, 8, 2..119));
    let plus_ink = ink(&cells, 40, 8);
    cells.type_keys("j j j");
    cells.snapshot();
    let element_row = field(&cells, 11, 2..119);

    let (ui, small) = (TypeRole::Ui, TypeRole::Small);
    let gold = tree_run(&pixels, 280, ui, false, TREE_STRING, "\"gold\"");
    let after_gold = text_run::advance_sixteenths(6, gold.2) + M1.cols(18);
    let plus = (
        gold.0 + i16::try_from(after_gold).expect("a run on screen"),
        DETAIL_ACCENT,
        pixels.stoat.theme.type_scale(small),
        false,
        "+ column".to_string(),
    );

    assert_eq!(
        (
            parts(&name_row),
            parts(&tier_row),
            plus_ink,
            parts(&element_row),
            line_runs(&pixels, grid_line(&pixels, 1, Some(2)) + 38),
        ),
        (
            vec!["name", "VARCHAR", "\"Kai\""],
            vec!["tier", "VARCHAR", "\"gold\"", "+ column"],
            scope_fg(&cells, "ui.table.detail"),
            vec!["[0]", "{sku, qty}", "{sku: \"mat\", qty: 1}"],
            vec![
                tree_run(&pixels, 60, ui, false, TREE_KEY, "tier"),
                tree_run(&pixels, 162, small, false, TREE_TYPE, "VARCHAR"),
                gold,
                plus,
            ],
        ),
    );
}

/// A detail row gives each wide char of its field's name and value two cells,
/// so the char after one stands at its own column, and `+ column` stands two
/// cells past both cells of the value's last.
#[test]
fn a_detail_row_gives_a_wide_char_two_cells() {
    let tokyo = "\u{6771}\u{4eac}";
    let mut h = duck_in_cells(&format!(
        "CREATE TABLE cities (city STRUCT(\"{tokyo}\" VARCHAR)); \
         INSERT INTO cities VALUES ({{'{tokyo}': '{tokyo}x'}});"
    ));
    h.type_keys("h l j j");
    h.snapshot();
    let wide = "\u{6771} \u{4eac} ";

    assert_eq!(
        field(&h, 6, 8..49),
        format!(
            "{wide}{}VARCHAR{}\"{wide}x\"  + column",
            " ".repeat(7),
            " ".repeat(6)
        ),
    );
}

/// A detail row's field name, type, and value wider than their room by the
/// cells their wide chars take end in U+2026 inside it, and a type gives a
/// wide char two cells.
#[test]
fn a_wide_detail_text_past_its_room_ends_in_an_ellipsis_inside_it() {
    let (long, value) = ("\u{6771}".repeat(6), "\u{6771}".repeat(44));
    let mut h = duck_in_cells(&format!(
        "CREATE TABLE t (s STRUCT(\"{long}\" VARCHAR), l STRUCT(\"{long}\" INTEGER)[]); \
         INSERT INTO t VALUES ({{'{long}': '{value}'}}, [{{'{long}': 1}}]);"
    ));
    h.type_keys("h l");
    h.snapshot();
    let wide = |count: usize| "\u{6771} ".repeat(count);

    assert_eq!(
        [field(&h, 6, 8..119), field(&h, 8, 19..49)],
        [
            format!("{}\u{2026}  VARCHAR      \"{}\u{2026} ", wide(4), wide(42)),
            format!("{{{}\u{2026} {{{}: 1}}", wide(5), wide(6)),
        ],
    );
}

/// A relation's list column stands its name and its previews at its left, as a
/// column of text does.
///
/// The `tags` column runs from 76 to 90, as wide as Rue's two tags, so the
/// header and Kai's one tag show where a shorter text starts.
#[test]
fn a_list_column_of_a_relation_starts_at_the_left() {
    let h = duck_in_cells_at(160, ORDERS_SQL);

    assert_eq!(
        (3..6).map(|y| field(&h, y, 76..91)).collect::<Vec<_>>(),
        [
            "tags VARCHAR[] ",
            "[\"gift\", \"vip\"]",
            "[\"gift\"]       "
        ],
    );
}

/// A relation's preview gives a wide char two cells, so the part after it
/// stands past both, as the list's `]` stands after its string's quote. The
/// column is as wide as the cells the preview takes.
#[test]
fn a_relation_preview_gives_a_wide_char_two_cells() {
    let h = duck_in_cells(&format!(
        "CREATE TABLE cities (tags VARCHAR[], n INTEGER); \
         INSERT INTO cities VALUES (['{}'], 1);",
        "\u{6771}\u{4eac}".repeat(4),
    ));

    assert_eq!(
        [3, 4].map(|y| field(&h, y, 6..37)),
        [
            format!("tags VARCHAR[]{}n INTEGER", " ".repeat(8)),
            format!(
                "[\"{}\"]{}1",
                "\u{6771} \u{4eac} ".repeat(4),
                " ".repeat(10)
            ),
        ],
    );
}

/// A relation's preview whose wide chars take more cells than the widest
/// column ends in U+2026 inside the column, which is as wide as the cut
/// preview's cells.
#[test]
fn a_wide_preview_too_long_for_its_column_ends_in_an_ellipsis_inside_it() {
    let h = duck_in_cells(&format!(
        "CREATE TABLE cities (tags VARCHAR[], n INTEGER); \
         INSERT INTO cities VALUES (['{}'], 1);",
        "\u{6771}\u{4eac}".repeat(13),
    ));

    assert_eq!(
        field(&h, 4, 6..56),
        format!(
            "[\"{}\u{2026}{}1",
            "\u{6771} \u{4eac} ".repeat(9),
            " ".repeat(10)
        ),
    );
}

/// A relation's pixel STRUCT cell draws a run per part of its preview at the Ui
/// size, from 6 px inside the column, each where the one before it ends.
///
/// The marks are muted, the field names blue, and the strings green, as the
/// tree draws a key and a string. The JSON cell draws its stored text in a
/// string cell's gray.
#[test]
fn a_struct_cell_draws_one_run_per_part() {
    let h = duck_in_pixels_at(160, ORDERS_SQL);
    let (customer, at) = column_runs(&h, 0, &[15], 34);
    let (meta, meta_at) = column_runs(&h, 0, &[15, 34, 15, 15], 33);
    let rue = [
        ("{", MUTED),
        ("name", TREE_KEY),
        (": ", MUTED),
        ("\"Rue\"", TREE_STRING),
        (", ", MUTED),
        ("tier", TREE_KEY),
        (": ", MUTED),
        ("\"gold\"", TREE_STRING),
        (", \u{2026}}", MUTED),
    ];
    let stored = [(r#"{"source":"web","coupon":null}"#, GRAY)];

    assert_eq!(
        [customer, meta],
        [
            chained_runs(&h, at, &rue),
            chained_runs(&h, meta_at, &stored)
        ],
    );
}

/// The Frame Label of [`shown_framed`]'s focused table, then the cells of the
/// word `edit` that end its Capability Strip as their text, their foreground,
/// and whether they are struck through.
fn label_and_edit(h: &TestHarness) -> (Option<String>, (String, Color, bool)) {
    let label = frame_marks(h)
        .into_iter()
        .find_map(|command| match command {
            Command::TextRun(run) => Some(run.text),
            _ => None,
        });
    let word = &h.rendered_buffer()[(72, 2)];
    let struck = word.modifier.contains(Modifier::CROSSED_OUT);
    (label, (field(h, 2, 72..76), word.fg, struck))
}

/// The `edit` word of [`label_and_edit`] in the foreground of scope `name`,
/// struck through when `struck`.
fn edit_entry(h: &TestHarness, name: &str, struck: bool) -> (String, Color, bool) {
    ("edit".to_string(), scope_fg(h, name), struck)
}

/// A csv the table writes back lights `edit`, and its Frame Label leaves
/// `read only` off.
#[test]
fn an_editable_csv_lights_edit_and_drops_read_only() {
    let h = shown_framed(TestHarness::default(), "sales.csv", SALES_CSV.as_bytes());
    let label = "sales.csv \u{b7} raw \u{b7} in memory";

    assert_eq!(
        label_and_edit(&h),
        (
            Some(label.to_string()),
            edit_entry(&h, scope::UI_TABLE_CAPABILITY_ON, false),
        ),
    );
}

/// A compressed csv's cells take no edit, so `edit` stays unlit and struck,
/// and its Frame Label keeps `read only`.
#[test]
fn a_gz_csv_keeps_edit_unlit_and_read_only() {
    let bytes = test_harness::gzip(SALES_CSV.as_bytes());
    let h = shown_framed(TestHarness::default(), "sales.csv.gz", &bytes);
    let label = "sales.csv.gz \u{b7} raw \u{b7} gzip \u{b7} in memory \u{b7} read only";

    assert_eq!(
        label_and_edit(&h),
        (
            Some(label.to_string()),
            edit_entry(&h, scope::UI_TABLE_CAPABILITY_OFF, true),
        ),
    );
}

/// A query result's rows come from no one field of the file, so a result over
/// a csv the table writes back keeps `edit` unlit and its label `read only`.
#[test]
fn a_query_result_keeps_edit_unlit() {
    let mut h = shown_framed(TestHarness::default(), "sales.csv", SALES_CSV.as_bytes());
    ran_query(&mut h, "group {region} (aggregate {n = count this})");
    let label = "query \u{b7} 4 rows \u{b7} read only";

    assert_eq!(
        label_and_edit(&h),
        (
            Some(label.to_string()),
            edit_entry(&h, scope::UI_TABLE_CAPABILITY_OFF, true),
        ),
    );
}

/// With no query the strip draws no chip, and the count reads the rows alone,
/// as many as the file holds.
#[test]
fn an_empty_query_shows_the_count_alone() {
    let h = shown_in_cells("sales.csv", SALES_CSV);

    assert_eq!(
        rows(&h, 3).pop(),
        Some(
            "  chips and the column menu write into the query \u{b7} edits re-derive \
             th\u{2026} 10 rows \u{2502}  sort   filter   group   join   edit"
                .to_string()
        )
    );
}

/// The rows of a filter's clause take the filter chip's background and a sort's
/// the sort chip's, out past the end of the text.
#[test]
fn a_filter_line_takes_the_filter_tint_and_a_sort_line_the_sort_tint() {
    let mut h = shown_in_cells("sales.csv", SALES_CSV);
    ran_query(&mut h, "filter region == \"west\"\nsort {-revenue}");
    let bg = |y| Some(h.rendered_buffer()[(100, y)].bg);
    let tint = |name| h.stoat.theme.get(name).bg;

    assert_eq!(
        [bg(1), bg(2)],
        [
            tint(scope::UI_TABLE_CHIP_FILTER),
            tint(scope::UI_TABLE_CHIP_SORT)
        ],
    );
}

/// The line of each step takes its chip's scope, an `into`'s the sink scope
/// with no write waiting, and an `at` line and a `take` line keep the query's
/// surface. The theme colors each scope apart, since ermine_night's set and
/// sink chips share one ground.
#[test]
fn each_query_line_takes_its_chips_scope() {
    let src = "theme apart { \
               ui.table.query.bg = \"#000001\"; \
               ui.table.chip.filter.bg = \"#000002\"; \
               ui.table.chip.sort.bg = \"#000003\"; \
               ui.table.chip.scope.bg = \"#000004\"; \
               ui.table.chip.step.bg = \"#000005\"; \
               ui.table.chip.set.bg = \"#000006\"; \
               ui.table.chip.sink.bg = \"#000007\"; }";
    let mut h = shown_under(src, "apart", "sales.csv", SALES_CSV);
    ran_query(
        &mut h,
        "filter qty > 1\nsort {date}\nat x\ntake 2\nselect {qty}\n\
         group {qty} (take 1)\nset {qty = 1}\ninto o",
    );
    let grounds: Vec<Color> = (1..9).map(|y| h.rendered_buffer()[(100, y)].bg).collect();

    assert_eq!(
        grounds,
        [2, 3, 1, 1, 5, 5, 6, 7].map(|blue| Color::Rgb(0, 0, blue)),
    );
}

/// A clause written across two lines tints both, and the line of a `take` keeps
/// the query's surface.
#[test]
fn a_two_line_step_tints_both_rows() {
    let mut h = shown_in_cells("sales.csv", SALES_CSV);
    ran_query(&mut h, "filter (region ==\n\"west\")\ntake 2");
    let bg = |y| Some(h.rendered_buffer()[(100, y)].bg);
    let filter = h.stoat.theme.get(scope::UI_TABLE_CHIP_FILTER).bg;
    let surface = h.stoat.theme.get(scope::UI_TABLE_QUERY).bg;

    assert_eq!([bg(1), bg(2), bg(3)], [filter, filter, surface]);
}

/// A filtered column's name carries the filter mark and a sorted one's the
/// sort's arrow, each in its chip's foreground, and a column neither reads
/// carries none.
#[test]
fn filtered_and_sorted_columns_carry_their_marks() {
    let mut h = shown_in_cells("sales.csv", SALES_CSV);
    ran_query(&mut h, "filter region == \"west\"\nsort {-revenue}");

    assert_eq!(
        (rows(&h, 5).pop(), ink(&h, 39, 4), ink(&h, 82, 4)),
        (
            Some(
                "      order_id int  date date   region \u{25bf} string  product string  qty int  \
                 revenue \u{25bc} decimal  rep string"
                    .to_string()
            ),
            scope_fg(&h, scope::UI_TABLE_CHIP_FILTER),
            scope_fg(&h, scope::UI_TABLE_CHIP_SORT),
        ),
    );
}

/// Inside stoatty each clause row carries a bar in its chip's foreground at the
/// query's left edge, the first chip's on a row two chips share.
#[test]
fn a_clause_row_carries_its_chips_bar_inside_stoatty() {
    let mut h = shown_as_table(TestHarness::default(), "sales.csv", SALES_CSV);
    ran_query(
        &mut h,
        "filter region == \"west\"\nsort {-revenue}\nfilter qty > 1 | sort {date}",
    );
    let bars: Vec<_> = decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|command| match command {
            Command::Bar(bar) if bar.width == 4 => Some((bar.x, bar.y, bar.height, bar.color)),
            _ => None,
        })
        .collect();

    assert_eq!(
        bars,
        [
            (16, 16, 16, [0xe8, 0xbd, 0x6a]),
            (16, 32, 16, [0x7f, 0xb0, 0xff]),
            (16, 48, 16, [0xe8, 0xbd, 0x6a]),
        ],
    );
}

/// Inside stoatty the number of a tinted query line draws over its tint, and
/// that of a `take` line over the query's surface.
#[test]
fn a_clause_rows_number_draws_over_its_tint() {
    let mut h = shown_as_table(TestHarness::default(), "sales.csv", SALES_CSV);
    ran_query(
        &mut h,
        "filter (region ==\n\"west\")\nsort {-revenue} | filter qty > 1\ntake 2",
    );

    let number = |text: &str, ground| (text.to_string(), MUTED, Some(ground));
    assert_eq!(
        query_numbers(&h, 4),
        [
            number("1", FILTER_CHIP[0]),
            number("2", FILTER_CHIP[0]),
            number("3", SORT_CHIP[0]),
            number("4", QUERY_SURFACE),
        ],
    );
}

/// A theme that moves nothing but a chip's background moves the ground of its
/// line's number.
#[test]
fn a_clause_rows_number_follows_its_chips_background() {
    let mut h = shown_as_table(TestHarness::default(), "sales.csv", SALES_CSV);
    ran_query(&mut h, "filter qty > 1");
    let src = format!(
        "{DEFAULT_KEYMAP}\ntheme marked inherits ermine_night \
         {{ ui.table.chip.filter.bg = \"#123456\"; }}",
    );
    let mut h = themed(h, &src, "marked");
    h.snapshot();

    assert_eq!(
        query_numbers(&h, 1),
        [("1".to_string(), MUTED, Some([0x12, 0x34, 0x56]))],
    );
}

/// An unfocused query drawn in cells inside stoatty fades its line numbers,
/// their grounds, and its bars as the pane's cells fade.
#[test]
fn an_unfocused_cell_query_fades_its_numbers_and_bars() {
    let mut h = shown_as_table(TestHarness::default(), "sales.csv", SALES_CSV);
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    ran_query(&mut h, "filter region == \"west\"\ntake 2");
    let drawn = |h: &TestHarness| (query_numbers(h, 2), clause_bars(h));
    let focused = drawn(&h);
    h.type_action("SplitDown()");
    h.snapshot();

    let faded = |fade| {
        let number = |text: &str, ground| {
            let [ink, ground] = [MUTED, ground].map(|rgb| dim_rgb(rgb, QUERY_SURFACE, fade));
            (text.to_string(), ink, Some(ground))
        };
        (
            vec![number("1", FILTER_CHIP[0]), number("2", QUERY_SURFACE)],
            vec![(16, dim_rgb(FILTER_CHIP[1], SURFACE, fade))],
        )
    };
    assert_eq!([focused, drawn(&h)], [0.0, 0.5].map(faded));
}

/// The line numbers of the first `lines` query lines of a table drawn in cells
/// inside stoatty at the frame's top, from the top line down, each with its ink
/// and the ground it draws over.
fn query_numbers(h: &TestHarness, lines: i16) -> Vec<(String, [u8; 3], Option<[u8; 3]>)> {
    let mut runs: Vec<_> = decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|command| match command {
            Command::TextRun(run) if (16..16 + 16 * lines).contains(&run.row) => {
                Some((run.row, run.text, run.color, run.bg))
            },
            _ => None,
        })
        .collect();
    runs.sort();
    runs.into_iter()
        .map(|(_, text, ink, ground)| (text, ink, ground))
        .collect()
}

/// The row and the color of each clause bar of a table drawn in cells inside
/// stoatty.
fn clause_bars(h: &TestHarness) -> Vec<(i16, [u8; 3])> {
    decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|command| match command {
            Command::Bar(bar) if bar.width == 4 => Some((bar.y, bar.color)),
            _ => None,
        })
        .collect()
}

/// A selection on a tinted row keeps its own background, and the cells past
/// the text take the tint.
#[test]
fn a_tint_leaves_a_selection_its_own_background() {
    let mut h = shown_in_cells("sales.csv", SALES_CSV);
    ran_query(&mut h, "filter region == \"west\"\nsort {-revenue}");
    // Writing the query leaves its cursor on the last line, the sort's, which `x`
    // selects.
    h.type_keys("Tab x");
    h.snapshot();
    let bg = |x| Some(h.rendered_buffer()[(x, 2)].bg);

    assert_eq!(
        [bg(8), bg(100)],
        [
            h.stoat.theme.get(scope::UI_SELECTION_EDITOR).bg,
            h.stoat.theme.get(scope::UI_TABLE_CHIP_SORT).bg
        ],
    );
}

/// A filter typed before its run lands widens its column for the mark at
/// once, so the column keeps its Type Tag.
#[test]
fn a_mark_widens_its_column_before_the_run() {
    let mut h = shown_in_cells("sales.csv", SALES_CSV);
    {
        let ws = h.stoat.active_workspace();
        let table = ws.focused_table().expect("a table");
        let query = ws.buffers.get(table.query_buffer).expect("the query");
        query
            .write()
            .expect("poisoned")
            .edit(0..0, "filter region == \"west\"");
    }
    h.settle();
    h.snapshot();

    let header = "      order_id int  date date   region \u{25bf} string  product string  qty int  \
                  revenue decimal  rep string";

    assert_eq!(rows(&h, 4).pop(), Some(header.to_string()));
}

/// A name that fills its column at the widest a column draws leaves no room
/// for a mark, which drops rather than writing past the column.
#[test]
fn a_mark_drops_where_the_name_fills_its_column() {
    let name = "n".repeat(44);
    let mut h = shown_in_cells("wide.csv", &format!("{name}\na\nb\n"));
    ran_query(&mut h, &format!("filter {name} == \"a\""));

    assert_eq!(
        rows(&h, 4).pop(),
        Some(format!("      {}\u{2026}", "n".repeat(39))),
    );
}

/// The Column Menu opens under its column's header, product's from column 47.
/// It shows the column's name, Type Tag, and distinct count, lists its
/// entries with a rule after `in` and after the last, and ends with what the
/// selected entry adds. The selected entry takes the list's selection and the
/// rest the raised surface. The grid's cursor row keeps its fill outside the
/// box, which spans columns 47 to 103, up to the cursor column's slot from 46.
#[test]
fn the_menu_names_its_column_and_what_it_adds() {
    let mut h = shown_under(&cursor_theme(), "marked", "sales.csv", SALES_CSV);
    h.type_keys("l l l m");
    h.snapshot();
    let text = h.rendered_text();
    let lines: Vec<&str> = text.lines().collect();
    let buf = h.rendered_buffer();
    let theme = &h.stoat.theme;
    let surfaces = (
        buf[(47, 4)].symbol(),
        [Some(buf[(49, 6)].bg), Some(buf[(49, 7)].bg)],
        runs_of(&h, ROW_CURSOR),
    );

    let rows = [
        "product \u{b7} string \u{b7} 4 distinct",
        "=  \"stoat tee\"",
        "\u{2260}  \"stoat tee\"",
        "contains \u{2026}",
        "in ( pick values \u{2026} )",
        "sort \u{25b2}",
        "sort \u{25bc}",
        "group by product",
        "hide column",
        "adds filter product == \"stoat tee\"",
    ]
    .map(|needle| lines.iter().position(|line| line.contains(needle)));
    assert_eq!(
        (rows, surfaces),
        (
            [5, 6, 7, 8, 9, 11, 12, 13, 14, 16].map(Some),
            (
                "\u{250c}",
                [
                    theme.list_selected(scope::UI_SELECTION).bg,
                    theme.get(scope::UI_SURFACE_RAISED).bg,
                ],
                vec![(4, 1..46), (4, 104..119)],
            ),
        ),
    );
}

/// A Column Menu over a result with no rows hangs under its column's header as
/// over rows. On order_id, the cursor's column, its box stands from column 6
/// of the first body row over the end of the no-rows message. Its filters read
/// `missing`, the cell no row holds.
#[test]
fn the_menu_draws_over_a_result_with_no_rows() {
    let mut h = shown_in_cells("sales.csv", SALES_CSV);
    ran_query(&mut h, "filter qty > 100");
    h.type_keys("m");
    h.snapshot();
    let bar = "\u{2500}".repeat(56);
    let edge = |head: &str, [left, right]: [char; 2]| format!("{head:6}{left}{bar}{right}");
    let line = |text: &str| format!("{:6}\u{2502} {text:55}\u{2502}", "");
    let rule = format!("{:6}\u{2502}{bar}\u{2502}", "");
    let text = h.rendered_text();

    assert_eq!(
        text.lines()
            .skip(4)
            .take(14)
            .map(str::trim_end)
            .collect::<Vec<_>>(),
        [
            edge("  no r", ['\u{250c}', '\u{2510}']),
            line("order_id \u{b7} int \u{b7} 0 distinct"),
            line("=  missing"),
            line("\u{2260}  missing"),
            line("contains \u{2026}"),
            line("in ( pick values \u{2026} )"),
            rule.clone(),
            line("sort \u{25b2}"),
            line("sort \u{25bc}"),
            line("group by order_id"),
            line("hide column"),
            rule,
            line("adds filter missing order_id"),
            edge("", ['\u{2514}', '\u{2518}']),
        ],
    );
}

/// The Column Menu is as wide as its widest line's cells, a wide char counting
/// two, and writes each wide char on two cells. A pane too narrow for the box
/// cuts each line by its cells and ends it in U+2026 inside the box.
#[test]
fn the_menu_measures_and_cuts_its_lines_by_cells() {
    let csv = format!("\u{6771}\u{4eac}\n{}\n", "\u{6771}".repeat(16));
    let menu = |width: u16| {
        let mut h = TestHarness::with_size(width, 24);
        h.stoat.stoatty = false;
        let mut h = shown_as_table(h, "cities.csv", &csv);
        h.type_keys("m");
        h.snapshot();
        let text = h.rendered_text();
        let lines: Vec<String> = text
            .lines()
            .map(|line| line.trim_end().to_string())
            .collect();
        [4, 5, 6, 16].map(|y| lines[y].clone())
    };
    let bar = |cells: usize| "\u{2500}".repeat(cells);
    let line =
        |lead: &str, text: &str, cells: usize| format!("{lead}\u{2502} {text:<cells$}\u{2502}");
    let (name, wide) = ("`\u{6771} \u{4eac} `", |count: usize| {
        "\u{6771} ".repeat(count)
    });

    assert_eq!(
        [menu(120), menu(31)],
        [
            [
                format!("   1  \u{250c}{}\u{2510}", bar(58)),
                line(
                    "      ",
                    &format!("{name} \u{b7} string \u{b7} 1 distinct"),
                    57
                ),
                line("      ", &format!("=  \"{}\"", wide(16)), 57),
                line(
                    "      ",
                    &format!("adds filter {name} == \"{}\"", wide(16)),
                    57
                ),
            ],
            [
                format!("\u{250c}{}\u{2510}", bar(29)),
                line(
                    "",
                    &format!("{name} \u{b7} string \u{b7} 1 distin\u{2026}"),
                    28
                ),
                line("", &format!("=  \"{}\u{2026}", wide(11)), 28),
                line(
                    "",
                    &format!("adds filter {name} == \"{}\u{2026}", wide(1)),
                    28
                ),
            ],
        ],
    );
}

/// `h` with its focused table showing the Import Notice, in a frame rendered
/// after.
fn noticed(mut h: TestHarness) -> TestHarness {
    h.stoat
        .active_workspace_mut()
        .focused_table_mut()
        .expect("a focused table")
        .notice = true;
    h.snapshot();
    h
}

/// The lines inside the Import Notice of `h`'s frame at [`shown_in_cells`]'s
/// size, whose box takes columns 78 to 117.
fn notice_lines(h: &TestHarness) -> Vec<String> {
    let buf = h.rendered_buffer();
    (buf.area.top()..buf.area.bottom())
        .filter(|&y| [78, 117].map(|x| buf[(x, y)].symbol()) == ["\u{2502}"; 2])
        .map(|y| field(h, y, 80..116).trim_end().to_string())
        .collect()
}

/// The Import Notice stands at the lower right of the grid, which spans
/// columns 1 to 118 and rows 3 to 21. Its right edge is a cell inside the
/// grid's and its bottom a row above the grid's. No cell past the box takes
/// its raised surface, and the grid left of it keeps its text, the last sales
/// row on the box's top row. On that surface its heading takes the text color
/// in bold, its body and the words of its keys the dim text, and its keys the
/// strip's key color.
#[test]
fn the_import_notice_draws_at_the_grids_lower_right() {
    let left = |h: &TestHarness| (13..21).map(|y| field(h, y, 1..78)).collect::<Vec<_>>();
    let h = shown_in_cells("sales.csv", SALES_CSV);
    let plain = left(&h);
    let h = noticed(h);

    let bar = "\u{2500}".repeat(38);
    let line = |text: &str| format!("\u{2502} {text:37}\u{2502}");
    let theme = &h.stoat.theme;
    let buf = h.rendered_buffer();
    let ink = |(x, y)| {
        let cell = &buf[(x, y)];
        (Some(cell.fg), cell.modifier.contains(Modifier::BOLD))
    };
    let raised = theme
        .get(scope::UI_SURFACE_RAISED)
        .bg
        .expect("a raised surface");
    let dim = (theme.get(scope::UI_TEXT_DIM).fg, false);

    assert_eq!(
        (
            (13..21).map(|y| field(&h, y, 78..118)).collect::<Vec<_>>(),
            left(&h),
            plain[0].split_whitespace().collect::<Vec<_>>(),
            runs_of(&h, raised),
            [(80, 14), (80, 16), (80, 18), (90, 18), (84, 19)].map(ink),
        ),
        (
            vec![
                format!("\u{250c}{bar}\u{2510}"),
                line("Import to DuckDB for joins, group"),
                line("and edits"),
                line("raw csv gives sort and filter only,"),
                line("on the parsed text"),
                line("Space T i import as table"),
                line("Esc stay raw"),
                format!("\u{2514}{bar}\u{2518}"),
            ],
            plain.clone(),
            vec!["10", "10250", "2026-10-04", "east", "stoat", "tee", "11"],
            (13..21).map(|y| (y, 78..118)).collect::<Vec<_>>(),
            [
                (theme.get(scope::UI_TEXT).fg, true),
                dim,
                (theme.get(scope::UI_DATA_STRIP_KEY).fg, false),
                dim,
                dim,
            ],
        ),
    );
}

/// The notice's body names the file's format, and only a compressed file's
/// says the import reads through the gzip, which takes it to three lines.
#[test]
fn the_import_notice_names_the_gz_only_for_a_compressed_file() {
    let gzip = {
        let mut h = TestHarness::with_size(120, 24);
        h.stoat.stoatty = false;
        let bytes = test_harness::gzip(SALES_CSV.as_bytes());
        noticed(shown_bytes(h, "sales.csv.gz", &bytes))
    };
    let csv = noticed(shown_in_cells("sales.csv", SALES_CSV));
    let tsv = noticed(shown_in_cells("regions.tsv", "id\tregion\n1\twest\n"));
    let heading = ["Import to DuckDB for joins, group", "and edits"];
    let keys = ["Space T i import as table", "Esc stay raw"];
    let lines = |body: &[&str]| -> Vec<String> {
        heading
            .iter()
            .chain(body)
            .chain(&keys)
            .map(|line| line.to_string())
            .collect()
    };

    assert_eq!(
        [&gzip, &csv, &tsv].map(notice_lines),
        [
            lines(&[
                "raw csv gives sort and filter only,",
                "on the parsed text \u{b7} the .gz is read",
                "through, never rewritten",
            ]),
            lines(&["raw csv gives sort and filter only,", "on the parsed text"]),
            lines(&["raw tsv gives sort and filter only,", "on the parsed text"]),
        ],
    );
}

/// A grid narrower than the box and four cells, or shorter than the box and
/// three rows, draws no notice. At 46 by 24 the grid is 44 cells wide, and at
/// 120 by 16 it is 11 rows tall, the least that takes a csv's 8-row box.
#[test]
fn a_small_grid_draws_no_import_notice() {
    let shows = |(width, height)| {
        let mut h = TestHarness::with_size(width, height);
        h.stoat.stoatty = false;
        let h = noticed(shown_as_table(h, "sales.csv", SALES_CSV));
        h.rendered_text().contains("Import to DuckDB")
    };

    assert_eq!(
        [(45, 24), (46, 24), (120, 15), (120, 16)].map(shows),
        [false, true, false, true],
    );
}

/// Inside stoatty the Import Notice is one box 360 px wide, 640 sixteenths, in
/// the raised surface with 6 px corners, which hides what it covers. Its right
/// edge stands 3 px inside the frame ring's inner right edge and its bottom
/// 1 px above the ring's inner bottom edge.
///
/// The harness draws the Caption size at a full cell, so 38 chars fit the
/// 344 px inside the pads, and a csv's heading and body take two lines each.
/// The box is then 90 px tall, with 6 px pads, five lines 14 px apart, and 4 px
/// more after the heading and after the body. Each line's run starts 8 px
/// inside the box and centers its 18 px row on the line, 2 px over the line's
/// top.
///
/// The heading reads bold in `ui.text`, the body in `ui.text.dim`, and the
/// last line holds both keys in `ui.data.strip.key` with their words dim. No
/// cell that stoat renders, before the scene composites over it, holds the
/// heading's words.
#[test]
fn the_pixel_import_notice_stands_inside_the_frame_ring() {
    let mut h = noticed(shown_in_pixels("sales.csv", SALES_CSV));
    let cells: String = h
        .stoat
        .render()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    let [_, right, bottom, _] = frame_inner(&h);
    let (left, top, bottom) = (right - 3 - 360, bottom - 1 - 90, bottom - 1);
    let height = px_row16(bottom).abs_diff(px_row16(top));
    let bar = (RAISED, px_col(left), px_row16(top), 640, height, 6);

    let rgb = |name| style_rgb(h.stoat.theme.get(name).fg).expect("an RGB color");
    let (text, dim, key) = (
        rgb(scope::UI_TEXT),
        rgb(scope::UI_TEXT_DIM),
        rgb(scope::UI_DATA_STRIP_KEY),
    );
    let caption = h.stoat.theme.type_scale(TypeRole::Caption);
    let at = |chars| {
        let advance = text_run::advance_sixteenths(chars, caption);
        px_col(left + 8) + i16::try_from(advance).expect("a column on screen")
    };
    let runs = [
        (0, 6, "Import to DuckDB for joins, group and", text, true),
        (0, 20, "edits", text, true),
        (0, 38, "raw csv gives sort and filter only, on", dim, false),
        (0, 52, "the parsed text", dim, false),
        (0, 70, "Space T i", key, false),
        (9, 70, " import as table \u{b7} ", dim, false),
        (28, 70, "Esc", key, false),
        (31, 70, " stay raw", dim, false),
    ]
    .map(|(chars, line, words, color, bold)| {
        (at(chars), top + line - 2, words.to_string(), color, bold)
    });

    assert_eq!(
        (notice_px(&h), cells.contains("Import to DuckDB")),
        ((vec![bar], runs.to_vec()), false),
    );
}

/// A pixel table whose frame ring is narrower than 380 px draws no Import
/// Notice. On a terminal 45 cells wide the ring is 377 px wide, and at 46
/// cells 386.
#[test]
fn a_narrow_pixel_pane_draws_no_import_notice() {
    assert_eq!(
        [45, 46].map(|width| pixel_notice_at(width, 24)),
        [([377, 394], false), ([386, 394], true)],
    );
}

/// A pixel table whose frame ring is shorter than the Import Notice's box and
/// 40 px draws no notice. A csv's box is 90 px tall in the harness, and on a
/// terminal 9 rows tall the ring is 124 px tall, at 10 rows 142.
#[test]
fn a_short_pixel_pane_draws_no_import_notice() {
    assert_eq!(
        [9, 10].map(|height| pixel_notice_at(120, height)),
        [([1052, 124], false), ([1052, 142], true)],
    );
}

/// An unfocused pane's pixel Import Notice fades its box and its runs toward
/// the surface as the pane's colors do.
#[test]
fn the_pixel_import_notice_fades_with_its_pane() {
    let mut h = noticed(shown_in_pixels("sales.csv", SALES_CSV));
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    h.type_action("SplitDown()");
    h.snapshot();
    let (bars, runs) = notice_px(&h);
    let drawn = (
        bars.iter().map(|bar| bar.0).collect::<Vec<_>>(),
        runs.iter().map(|run| run.3).collect::<Vec<_>>(),
    );

    let rgb = |name| style_rgb(h.stoat.theme.get(name).fg).expect("an RGB color");
    let [text, dim, key] = [scope::UI_TEXT, scope::UI_TEXT_DIM, scope::UI_DATA_STRIP_KEY]
        .map(|name| dim_rgb(rgb(name), SURFACE, 0.5));
    assert_eq!(
        drawn,
        (
            vec![dim_rgb(RAISED, SURFACE, 0.5)],
            vec![text, text, dim, dim, key, dim, key, dim],
        ),
    );
}

/// The frame ring of `sales.csv`'s pixel table with its Import Notice on a
/// terminal `width` by `height` cells, as the ring's px width and height, and
/// whether the notice's box draws.
fn pixel_notice_at(width: u16, height: u16) -> ([i32; 2], bool) {
    let h = themed(
        TestHarness::with_size(width, height),
        DEFAULT_KEYMAP,
        "ermine_night",
    );
    let h = noticed(shown_as_pixel_table(h, "sales.csv", SALES_CSV));
    let [top, right, bottom, left] = frame_inner(&h);
    (
        [right - left + 2, bottom - top + 2],
        !notice_px(&h).0.is_empty(),
    )
}

/// The occluding bars of `h`'s scene with round corners, a pixel Import
/// Notice's box, then the runs inside the first of them that go out after it,
/// each in the order the scene draws them.
fn notice_px(h: &TestHarness) -> (Vec<NoticeBar>, Vec<NoticeRun>) {
    let (mut bars, mut runs): (Vec<NoticeBar>, Vec<NoticeRun>) = (Vec::new(), Vec::new());
    for (nudge, command) in placed(h) {
        match command {
            Command::Bar(bar) if bar.occludes && bar.radius > 0 => {
                bars.push((bar.color, bar.x, bar.y, bar.width, bar.height, bar.radius));
            },
            Command::TextRun(run) => {
                let top = px_top(run.row, nudge);
                let inside = bars.first().is_some_and(|&(_, x, y, width, height, _)| {
                    let right = x + i16::try_from(width).expect("a box on screen");
                    let bottom = y + i16::try_from(height).expect("a box on screen");
                    (x..right).contains(&run.col)
                        && (px_top(y, [0; 2])..px_top(bottom, [0; 2])).contains(&top)
                });
                if inside {
                    runs.push((run.col, top, run.text, run.color, run.bold));
                }
            },
            _ => {},
        }
    }
    (bars, runs)
}

/// The sixteenths of an 18 px row from the screen's top to px `px`.
fn px_row16(px: i32) -> i16 {
    let row = M1.px_rows16(u32::try_from(px).expect("a px on screen"));
    i16::try_from(row).expect("a row on screen")
}

/// `h` with its csv and tsv files opening as Text, as the `data_view.open`
/// setting shows them.
fn shows_text(mut h: TestHarness) -> TestHarness {
    for extension in ["csv", "tsv"] {
        h.stoat
            .settings
            .data_view_open
            .insert(extension.to_string(), DataOpen::Text);
    }
    h
}

/// A harness at 120 by 24 with no stoatty scene whose csv and tsv files open
/// as Text.
fn text_in_cells() -> TestHarness {
    let mut h = TestHarness::with_size(120, 24);
    h.stoat.stoatty = false;
    shows_text(h)
}

/// `h` showing [`SALES_CSV`] as `sales.csv`, a file the process cannot write.
fn unwritable_csv(mut h: TestHarness) -> TestHarness {
    let path = Path::new("/test").join("sales.csv");
    h.fake_fs().insert_file(&path, SALES_CSV.as_bytes());
    h.fake_fs().set_read_only(&path, true);
    h.open_file(&path);
    h.settle();
    h.snapshot();
    h
}

/// `h` showing `text` as the file `name`, in the presentation the file opens
/// in.
fn opened(mut h: TestHarness, name: &str, text: &str) -> TestHarness {
    let path = h.write_file(name, text);
    h.open_file(&path);
    h.settle();
    h.snapshot();
    h
}

/// The first `count` rows of `h`'s focused pane, as [`rows`] reads them.
fn pane_rows(h: &TestHarness, count: usize) -> Vec<String> {
    let top = usize::from(focused_area(h).y);
    rows(h, top + count).split_off(top)
}

/// The editor of `h`'s focused pane.
fn focused_editor(h: &TestHarness) -> &EditorState {
    let ws = h.stoat.active_workspace();
    match ws.panes.pane(ws.panes.focus()).view {
        View::Editor(id) => &ws.editors[id],
        ref view => panic!("the focused pane shows {view:?}"),
    }
}

/// The bars in [`STRIP_LINE`] that `h`'s scene draws on the focused pane's
/// first two rows, each with the nudge it draws under.
fn strip_bars(h: &TestHarness) -> Vec<([i16; 2], BarCommand)> {
    let area = focused_area(h);
    let rows = area.y as i16 * 16..(area.y as i16 + 2) * 16;
    let mut nudge = [0, 0];
    decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|command| match command {
            Command::Nudge(offset) => {
                nudge = offset;
                None
            },
            Command::Bar(bar) if bar.color == STRIP_LINE && rows.contains(&bar.y) => {
                Some((nudge, bar))
            },
            _ => None,
        })
        .collect()
}

/// A left press at `column`, `row` of `h` and its release, and the effect the
/// press owes.
fn press(h: &mut TestHarness, column: u16, row: u16) -> UpdateEffect {
    let effect = h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        column,
        row,
    ));
    h.stoat.update(mouse_event(
        MouseEventKind::Up(MouseButton::Left),
        column,
        row,
    ));
    effect
}

/// The strip row of `h`'s focused pane, which starts at the pane's left end,
/// with `left` from its first cell and `tail` ending one cell inside its right
/// end.
fn strip_row(h: &TestHarness, left: &str, tail: &str) -> String {
    let width = usize::from(focused_area(h).width);
    let room = width - left.chars().count() - tail.chars().count() - 1;
    format!("{left}{}{tail}", " ".repeat(room))
}

/// The panels on `h`'s status row, the frame's last row, in the box color of
/// the Data View chip.
fn data_chip_panels(h: &TestHarness) -> Vec<PanelCommand> {
    let row = h.rendered_buffer().area.bottom() - 1;
    decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|command| match command {
            Command::Panel(panel) if panel.top == row && panel.fill == Some(DATA_CHIP_BOX) => {
                Some(panel)
            },
            _ => None,
        })
        .collect()
}

/// The Data View chip's panel with `edges` over the 19 cells of
/// ` data view · table ` on `h`'s status row.
///
/// The harness draws every type role at a full cell, so the chip's box starts
/// after the five cells of ` NOR ` and the eleven of ` (unnamed) `, and holds
/// one cell per char.
fn table_chip_panel(h: &TestHarness, edges: [Edge; 4]) -> PanelCommand {
    PanelCommand {
        top: h.rendered_buffer().area.bottom() - 1,
        left: focused_area(h).x + 16,
        width: 19,
        height: 1,
        style: BorderStyle::None_,
        border: DATA_CHIP_BOX,
        corner_radius: 4,
        fill: Some(DATA_CHIP_BOX),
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
}

/// A csv file shown as Text draws the strip on its pane's first row, the chip
/// and the note at the left and the chord at the right, and its first line on
/// the row under the strip.
#[test]
fn text_of_a_csv_draws_the_header_strip_in_cells() {
    let h = shown_bytes(text_in_cells(), "sales.csv", SALES_CSV.as_bytes());

    assert_eq!(
        pane_rows(&h, 2),
        [
            strip_row(&h, "  text  raw bytes, no grid", "Space T t data view"),
            "  1  order_id,date,region,product,qty,revenue,rep".to_string(),
        ],
    );
}

/// A gzip csv's strip says its text is a decompressed copy and read only,
/// with a rule between those words and the chord.
#[test]
fn the_strip_of_a_gzip_csv_says_read_only() {
    let bytes = test_harness::gzip(SALES_CSV.as_bytes());
    let h = shown_bytes(text_in_cells(), "sales.csv.gz", &bytes);

    assert_eq!(
        pane_rows(&h, 1),
        [strip_row(
            &h,
            "  text  raw bytes, no grid",
            "gzip \u{b7} decompressed in memory \u{b7} read only \u{2502} Space T t data view",
        )],
    );
}

/// The strip of a csv the process cannot write says read only, with a rule
/// between those words and the chord, since no ring draws under a strip.
#[test]
fn the_strip_of_a_csv_with_no_write_access_says_read_only() {
    let h = unwritable_csv(text_in_cells());

    assert_eq!(
        pane_rows(&h, 1),
        [strip_row(
            &h,
            "  text  raw bytes, no grid",
            "read only \u{2502} Space T t data view",
        )],
    );
}

/// Under pixel rows the strip of a csv the process cannot write draws
/// `read only` between its note and the rule before the chord.
///
/// The harness draws type at a full cell, 16 sixteenths a char. The tail
/// stands 18 sixteenths in from the strip's right end, its parts 14 apart,
/// so `read only` starts 492 before that, and the chip's word 29 in from
/// the left past the pad and the chip's own pad.
#[test]
fn the_pixel_strip_of_a_csv_with_no_write_access_says_read_only() {
    let h = unwritable_csv(shows_text(stoatty_at(PROTOCOL_VERSION)));
    let area = focused_area(&h);
    let rows = area.y as i16 * 16..(area.y as i16 + 2) * 16;
    let (left, right) = (area.x as i16 * 16, area.right() as i16 * 16 - 18);

    assert_eq!(
        decode_stream(&h.stoat.surface.apc_scene.all_bytes())
            .into_iter()
            .filter_map(|command| match command {
                Command::TextRun(run) if rows.contains(&run.row) => Some((run.col, run.text)),
                _ => None,
            })
            .collect::<Vec<_>>(),
        [
            (left + 29, "text"),
            (left + 118, "raw bytes, no grid"),
            (right - 492, "read only"),
            (right - 334, "\u{2502}"),
            (right - 304, "Space T t"),
            (right - 160, " data view"),
        ]
        .map(|(col, text)| (col, text.to_string())),
    );
}

/// The data chord on a json file shows its Text under a strip that names the
/// Data View marks the text leaves out.
#[test]
fn the_strip_of_json_text_names_what_text_leaves_out() {
    let mut h = opened(text_in_cells(), "orders.json", ORDERS_JSON);
    h.type_keys("space T t");
    h.settle();
    h.snapshot();

    assert_eq!(
        pane_rows(&h, 1),
        [strip_row(
            &h,
            &format!("  text  {STRUCTURED_NOTE}"),
            "Space T t data view",
        )],
    );
}

/// A file with no data extension keeps no head rows, so its first line
/// stands on the pane's first row.
#[test]
fn a_file_with_no_data_extension_draws_no_strip() {
    let h = opened(text_in_cells(), "notes.txt", "alpha\nbeta\n");

    assert_eq!(
        (focused_editor(&h).head_rows, pane_rows(&h, 1)),
        (0, vec!["  1  alpha".to_string()]),
    );
}

/// Under pixel rows the chip's box stands 3 px down and 16 px tall and the
/// rule 22 px down, each on the cell row that holds its top, and the text's
/// cells start on the third row, 36 px down.
///
/// The chip's box starts 10 px in, 18 sixteenths of a 9 px cell. The harness
/// draws type at a full cell, so the chip's word advances four cells inside
/// its two 6 px pads, 86 sixteenths in all.
#[test]
fn the_strip_draws_at_22_px_under_pixel_rows() {
    let h = text_strip_at(PROTOCOL_VERSION);
    let area = focused_area(&h);
    let (left, top) = (area.x as i16 * 16, area.y as i16 * 16);
    let bar = |nudge, x, y, width, height, radius| {
        (
            nudge,
            BarCommand {
                x,
                y,
                width,
                height,
                color: STRIP_LINE,
                occludes: false,
                hatch: None,
                radius,
                corners: 0,
            },
        )
    };
    let editor = focused_editor(&h);

    assert_eq!(
        (
            strip_bars(&h),
            (editor.head_px, editor.head_rows),
            editor.text_rect.map(|text| text.y),
        ),
        (
            vec![
                bar([0, 3], left + 18, top, 86, 14, 4),
                bar([0, 4], left, top + 16, area.width * 16, 1, 0),
            ],
            (27, 2),
            Some(area.y + 2),
        ),
    );
}

/// Under a stoatty at protocol 45 the strip's pane asks for its text rows 9
/// px under its last head row, so the first text row stands 27 px under the
/// pane's top.
///
/// The paint of the text rises with the rows under a nudge of 9 px, which ends
/// before the strip sends its own. A bar in the editor surface covers the half
/// row that the rise leaves under the last text row, 8 sixteenths of it.
#[test]
fn a_text_strip_pane_asks_for_an_inset_of_nine() {
    let h = text_strip_at(PROTOCOL_VERSION);
    let area = focused_area(&h);
    let lane = pane_lane(&h, 0);
    let covers: Vec<BarCommand> = lane
        .iter()
        .filter_map(|command| match command {
            Command::Bar(bar) if bar.occludes => Some(*bar),
            _ => None,
        })
        .collect();
    let surface = style_rgb(h.stoat.theme.get(scope::UI_BACKGROUND).bg).expect("an RGB surface");

    assert_eq!(
        (grid_insets(&lane), nudges(&lane), covers),
        (
            vec![risen_rows(area)],
            vec![[0, -9], [0, 0], [0, 3], [0, 2], [0, 4], [0, 0]],
            vec![BarCommand {
                x: area.x as i16 * 16,
                y: (area.bottom() - 1) as i16 * 16 + 8,
                width: area.width * 16,
                height: 8,
                color: surface,
                occludes: true,
                hatch: None,
                radius: 0,
                corners: 0,
            }],
        ),
    );
}

/// Under a stoatty before protocol 45 the strip's pane sends no inset and no
/// nudge of its text, and its cells read as they do at 45.
#[test]
fn a_text_strip_pane_below_protocol_45_sends_no_inset() {
    let below = text_strip_at(GRID_INSET_PROTOCOL - 1);
    let lane = pane_lane(&below, 0);

    assert_eq!(
        (grid_insets(&lane), nudges(&lane), rows(&below, 24)),
        (
            Vec::new(),
            vec![[0, 3], [0, 2], [0, 4], [0, 0]],
            rows(&text_strip_at(GRID_INSET_PROTOCOL), 24),
        ),
    );
}

/// A float that shows the strip asks for its own text rows to rise, after the
/// split pane under it asks for its rows.
#[test]
fn a_text_strip_float_raises_its_rows_under_its_head() {
    let mut h = text_strip_at(PROTOCOL_VERSION);
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    action_handlers::dispatch(&mut h.stoat, &FloatToggle);
    h.stoat.render();

    let ws = h.stoat.active_workspace();
    let split = ws.panes.pane(ws.panes.split_pane_ids()[0]).area;
    let float = ws.panes.pane(ws.panes.focus());
    let View::Editor(editor) = float.view else {
        panic!("the float shows an editor");
    };

    assert_eq!(
        (
            grid_insets(&decode_stream(&h.stoat.surface.apc_scene.all_bytes())),
            ws.editors[editor].text_inset,
        ),
        (vec![risen_rows(split), risen_rows(float.area)], 9),
    );
}

/// A strip's pane raises the icon of a diagnostic on its text with its rows,
/// and the pane painted after it keeps its icons in their cells.
#[test]
fn a_text_strip_pane_raises_its_diagnostic_icons_alone() {
    let mut h = text_strip_at(PROTOCOL_VERSION);
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    let notes = h.write_file("notes.txt", "alpha\nbeta\n");
    h.open_file(&notes);
    h.settle();
    h.seed_diagnostics("/test/sales.csv", vec![test_fixture::diag(1, 0, "")]);
    h.seed_diagnostics(&notes, vec![test_fixture::diag(1, 0, "")]);
    h.stoat.render();

    let icons = |nth| -> Vec<[i16; 2]> {
        pane_lane(&h, nth)
            .into_iter()
            .filter_map(|command| match command {
                Command::Icon(icon) => Some(icon.offset),
                _ => None,
            })
            .collect()
    };

    assert_eq!([icons(0), icons(1)], [vec![[0, -9]], vec![[0, 0]]]);
}

/// A hover over a strip pane's text rows draws 9 px up with them, and after
/// its box asks for its cells to rise as far.
#[test]
fn a_hover_over_risen_text_rises_with_it() {
    let mut h = text_strip_at(PROTOCOL_VERSION);
    open_hover(&mut h, &["hovered"]);
    let area = h.stoat.pending_hover.as_ref().expect("the hover").area;
    let lane = overlay_lane(&h);

    assert_eq!(
        (nudges(&lane), grid_insets(&lane), rise_order(&lane)),
        (
            vec![[0, -9], [0, 0]],
            vec![overlay_rows(area)],
            vec!["nudge", "panel", "nudge", "inset"],
        ),
    );
}

/// A hover that reaches past a strip pane's text rows keeps its cells, so it
/// sends no nudge and asks for no rise. One wider than a split pane reaches
/// into the pane beside it. From the right pane it reaches into the left one
/// and to the window's edge past the pane, and from the left pane it reaches
/// into the right one.
#[test]
fn a_hover_past_risen_text_keeps_its_cells() {
    let mut h = text_strip_at(PROTOCOL_VERSION);
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    let from_right = hover_past_pane(&mut h, &[&"w".repeat(70)]);
    h.stoat.active_workspace_mut().panes.focus_next();
    let from_left = hover_past_pane(&mut h, &[&"w".repeat(70)]);

    assert_eq!(
        [from_right, from_left],
        [
            (9, [true, true, false, false], Vec::new(), Vec::new()),
            (9, [false, true, false, false], Vec::new(), Vec::new()),
        ],
    );
}

/// A tall hover past a strip pane's text rows keeps its cells. One from the
/// pane under another reaches into the pane over it, and one from the pane
/// over reaches into the pane under it.
#[test]
fn a_tall_hover_past_risen_text_keeps_its_cells() {
    let mut h = text_strip_at(PROTOCOL_VERSION);
    action_handlers::dispatch(&mut h.stoat, &SplitDown);
    let from_under = hover_past_pane(&mut h, &["hovered"; 12]);
    h.stoat.active_workspace_mut().panes.focus_next();
    let from_over = hover_past_pane(&mut h, &["hovered"; 12]);

    assert_eq!(
        [from_under, from_over],
        [
            (9, [false, false, true, false], Vec::new(), Vec::new()),
            (9, [false, false, false, true], Vec::new(), Vec::new()),
        ],
    );
}

/// A hover that a slide places over a strip pane's text rows keeps its cells
/// under a terminal before protocol 46, as the slide's marks around it do,
/// since that terminal draws a mark on its cells under any nudge.
#[test]
fn a_placed_hover_keeps_its_cells_where_marks_take_no_nudge() {
    let mut h = text_strip_at(SKETCH_NUDGE_PROTOCOL - 1);
    let area = focused_area(&h);
    let first_text_row = area.y + focused_editor(&h).head_rows;
    place_hover(&mut h, Rect::new(area.x + 4, first_text_row + 1, 20, 3));
    let lane = overlay_lane(&h);

    assert_eq!(
        (nudges(&lane), grid_insets(&lane)),
        (Vec::new(), Vec::new())
    );
}

/// A hover that a slide places over a strip pane's text rows rises with them
/// under a terminal that moves the slide's marks by a nudge, as a hover that
/// the cursor places does.
#[test]
fn a_placed_hover_over_risen_text_rises_with_it() {
    let mut h = text_strip_at(SKETCH_NUDGE_PROTOCOL);
    let area = focused_area(&h);
    let first_text_row = area.y + focused_editor(&h).head_rows;
    let placed = Rect::new(area.x + 4, first_text_row + 1, 20, 3);
    place_hover(&mut h, placed);
    let lane = overlay_lane(&h);

    assert_eq!(
        (nudges(&lane), grid_insets(&lane), rise_order(&lane)),
        (
            vec![[0, -9], [0, 0]],
            vec![overlay_rows(placed)],
            vec!["nudge", "panel", "nudge", "inset"],
        ),
    );
}

/// A hover that a slide places on a strip pane's last head row rides no pool,
/// though the pane's risen pool reaches that row, since a head row does not
/// scroll. One placed on the first text row rides the pane's pool.
#[test]
fn a_hover_on_the_last_head_row_rides_no_pool() {
    let mut h = text_strip_at(PROTOCOL_VERSION);
    let area = focused_area(&h);
    let first_text_row = area.y + focused_editor(&h).head_rows;
    let pool = {
        let panes = &h.stoat.active_workspace().panes;
        panes.pane(panes.focus()).index
    };
    let anchor = |h: &mut TestHarness, y: u16| {
        place_hover(h, Rect::new(area.x + 4, y, 20, 3));
        h.stoat.pending_hover.as_ref().expect("the hover").anchor
    };

    assert_eq!(
        [
            anchor(&mut h, first_text_row - 1),
            anchor(&mut h, first_text_row)
        ],
        [None, Some((pool, 0.0))],
    );
}

/// A completion popup over a strip pane's text rows rises with them as a
/// hover does, its selected row's box included.
#[test]
fn a_completion_over_risen_text_rises_with_it() {
    let mut h = text_strip_at(PROTOCOL_VERSION);
    let item = |label: &str| CompletionItem {
        label: label.into(),
        source: CompletionSource::Lsp,
        kind: None,
        detail: None,
        replace_range: completion::unused_replace_range(),
        lead: None,
        insert_text: label.into(),
        is_snippet: false,
        documentation: None,
        lsp_item: None,
        server: None,
    };
    let mut popup = CompletionPopup::showing(vec![item("alpha"), item("beta")]);
    popup.selected_idx = Some(0);
    h.stoat.pending_completion = Some(popup);
    h.stoat.render();
    let (_, layout) = completion_popup_layout(&mut h.stoat).expect("the popup anchors");
    let lane = overlay_lane(&h);

    assert_eq!(
        (nudges(&lane), grid_insets(&lane), rise_order(&lane)),
        (
            vec![[0, -9], [0, 0]],
            vec![overlay_rows(layout.popup_area)],
            vec!["nudge", "panel", "panel", "nudge", "inset"],
        ),
    );
}

/// Each popup that the cursor places over a strip pane's text rows rises with
/// them as a hover does, and after its box asks for the box's cells to rise
/// as far.
///
/// They anchor on the second text row. The rename input, which would rather
/// open over its line, opens under it, since the strip takes the rows above.
#[test]
fn every_cursor_popup_over_risen_text_rises_with_it() {
    let opens: [PopupOpen; 4] = [
        ("signature help", |h, at| {
            h.stoat.pending_signature_help = Some(SignatureHelpPopup {
                label: "fn total(qty: u32)".to_string(),
                active_param: None,
                doc: None,
                anchor_offset: at,
            });
        }),
        ("code action picker", |h, at| {
            h.stoat.pending_code_action_picker = Some(CodeActionPicker {
                entries: vec![CodeActionEntry::Direct {
                    title: "fix the row".to_string(),
                    edit: Box::default(),
                    command: None,
                    server: String::new(),
                }],
                anchor_offset: at,
                selected_idx: 0,
                server: String::new(),
                requested_at: None,
            });
        }),
        ("symbol picker", |h, at| {
            h.stoat.pending_symbol_picker = Some(SymbolPicker {
                entries: vec![SymbolEntry {
                    title: "total".to_string(),
                    symbol: SymbolKey([0; 16]),
                }],
                anchor_offset: at,
                selected_idx: 0,
            });
        }),
        ("rename input", |h, at| {
            let executor = h.stoat.executor.clone();
            let input = InputView::create(
                h.stoat.active_workspace_mut(),
                executor,
                SubmitTarget::RenameSymbol,
                "total",
                "insert",
            );
            let buffer_id = input.buffer_id;
            h.stoat.rename_input = Some(RenameInputState {
                input,
                source_uri: Uri::from_str("file:///test/sales.csv").expect("a uri"),
                symbol_position: Position::new(1, 0),
                anchor_offset: at,
                server: None,
                buffer_id,
            });
        }),
    ];

    let second_line = SALES_CSV.find('\n').expect("a second line") + 1;
    for (popup, open) in opens {
        let mut h = text_strip_at(PROTOCOL_VERSION);
        open(&mut h, second_line);
        h.stoat.render();
        let lane = overlay_lane(&h);
        let boxed = first_box(&lane).unwrap_or_else(|| panic!("the {popup} rises with no box"));

        assert_eq!(
            (nudges(&lane), grid_insets(&lane)),
            (vec![[0, -9], [0, 0]], vec![overlay_rows(boxed)]),
            "the {popup}",
        );
    }
}

/// A diagnostic popover on a strip pane's risen text lifts its box and its
/// icon 9 px as the gutter's icon rises, since neither takes the nudge that
/// its rows draw under.
#[test]
fn a_diagnostic_popover_on_risen_text_lifts_its_offsets() {
    let mut h = text_strip_at(PROTOCOL_VERSION);
    h.seed_diagnostics(
        "/test/sales.csv",
        vec![test_fixture::diag(1, 0, "a bad row")],
    );
    h.type_keys("j");
    h.stoat.render();
    let offsets: Vec<[i16; 2]> = pane_lane(&h, 0)
        .into_iter()
        .filter_map(|command| match command {
            Command::Popover(popover) => Some(popover.offset),
            Command::Icon(icon) => Some(icon.offset),
            _ => None,
        })
        .collect();

    assert_eq!(offsets, [[0, -9], [3, -3], [3, -3]]);
}

/// Open a hover of `lines` at the file's start in `h`'s focused pane, and
/// paint it.
fn open_hover(h: &mut TestHarness, lines: &[&str]) {
    let editor = h.stoat.focused_editor_ids().expect("focused editor").0;
    h.stoat.pending_hover = Some(HoverPopup::new(
        lines
            .iter()
            .map(|line| vec![(line.to_string(), Style::default())])
            .collect(),
        0,
        editor,
    ));
    h.stoat.render();
}

/// The text inset of `h`'s focused pane, the sides of that pane that a hover
/// of `lines` reaches past as left, right, top, and bottom, and the nudges and
/// grid insets of the overlay lane that the hover paints.
fn hover_past_pane(
    h: &mut TestHarness,
    lines: &[&str],
) -> (u8, [bool; 4], Vec<[i16; 2]>, Vec<GridInsetCommand>) {
    open_hover(h, lines);
    let area = h.stoat.pending_hover.as_ref().expect("the hover").area;
    let pane = focused_area(h);
    let lane = overlay_lane(h);
    (
        focused_editor(h).text_inset,
        [
            area.x < pane.x,
            area.right() > pane.right(),
            area.y < pane.y,
            area.bottom() > pane.bottom(),
        ],
        nudges(&lane),
        grid_insets(&lane),
    )
}

/// Open a hover in `h`'s focused pane that a slide places over `rect`, and
/// paint it.
fn place_hover(h: &mut TestHarness, rect: Rect) {
    let editor = h.stoat.focused_editor_ids().expect("focused editor").0;
    let mut popup = HoverPopup::new(
        vec![vec![("hovered".to_string(), Style::default())]],
        0,
        editor,
    );
    popup.placement = Some(rect);
    h.stoat.pending_hover = Some(popup);
    h.stoat.render();
}

/// The commands of `h`'s overlay lane in order.
fn overlay_lane(h: &TestHarness) -> Vec<Command> {
    decode_stream(h.stoat.surface.apc_scene.lane_bytes(OVERLAY_LANE))
}

/// The inset that raises the cells of an overlay over `area` as far as a
/// strip pane's text rows rise.
fn overlay_rows(area: Rect) -> GridInsetCommand {
    GridInsetCommand {
        top: area.y - 1,
        left: area.x,
        width: area.width,
        height: area.height + 1,
        inset: 9,
    }
}

/// The cells of the first panel in `lane` after its first nudge, which is a
/// risen overlay's box.
fn first_box(lane: &[Command]) -> Option<Rect> {
    lane.iter()
        .skip_while(|command| !matches!(command, Command::Nudge(_)))
        .find_map(|command| match command {
            Command::Panel(panel) => {
                Some(Rect::new(panel.left, panel.top, panel.width, panel.height))
            },
            _ => None,
        })
}

/// The nudges, panels, and grid insets of `lane` from its first nudge on,
/// which is where a risen overlay starts, each as its kind.
fn rise_order(lane: &[Command]) -> Vec<&'static str> {
    lane.iter()
        .skip_while(|command| !matches!(command, Command::Nudge(_)))
        .filter_map(|command| match command {
            Command::Nudge(_) => Some("nudge"),
            Command::Panel(_) => Some("panel"),
            Command::GridInset(_) => Some("inset"),
            _ => None,
        })
        .collect()
}

/// A pane with no head sends the same scene to a stoatty before protocol 45
/// as to one at it.
#[test]
fn a_plain_pane_sends_the_same_bytes_at_either_protocol() {
    let scene = |protocol| {
        opened(stoatty_at(protocol), "notes.txt", "alpha\nbeta\n")
            .stoat
            .surface
            .apc_scene
            .all_bytes()
    };

    assert_eq!(scene(GRID_INSET_PROTOCOL - 1), scene(GRID_INSET_PROTOCOL));
}

/// A harness at 120 by 24 on a stoatty at `protocol` with a 9 by 18 px cell
/// and the scale 1.
fn stoatty_at(protocol: u32) -> TestHarness {
    let mut h = TestHarness::with_size(120, 24);
    h.stoat.stoatty = true;
    h.stoat.stoatty_protocol = protocol;
    h.stoat.surface.cell_pixels = Some((9, 18));
    h.stoat.surface.display_scale = Some(1.0);
    h
}

/// [`SALES_CSV`] shown as Text under [`stoatty_at`] `protocol`, where its
/// strip keeps 27 px over two cell rows.
fn text_strip_at(protocol: u32) -> TestHarness {
    shown_bytes(
        shows_text(stoatty_at(protocol)),
        "sales.csv",
        SALES_CSV.as_bytes(),
    )
}

/// The commands of the scene lane of `h`'s split pane `nth` in layout order.
fn pane_lane(h: &TestHarness, nth: usize) -> Vec<Command> {
    let panes = &h.stoat.active_workspace().panes;
    let index = panes.pane(panes.split_pane_ids()[nth]).index;
    decode_stream(h.stoat.surface.apc_scene.lane_bytes(content_lane(index)))
}

/// The grid insets in `commands`, in order.
fn grid_insets(commands: &[Command]) -> Vec<GridInsetCommand> {
    commands
        .iter()
        .filter_map(|command| match command {
            Command::GridInset(inset) => Some(*inset),
            _ => None,
        })
        .collect()
}

/// The inset that raises the text rows of a strip's pane over `area` 9 px
/// under its last head row, from that row to the pane's bottom.
fn risen_rows(area: Rect) -> GridInsetCommand {
    GridInsetCommand {
        top: area.y + 1,
        left: area.x,
        width: area.width,
        height: area.height - 1,
        inset: 9,
    }
}

/// The offset of each nudge in `lane`, in order.
fn nudges(lane: &[Command]) -> Vec<[i16; 2]> {
    lane.iter()
        .filter_map(|command| match command {
            Command::Nudge(offset) => Some(*offset),
            _ => None,
        })
        .collect()
}

/// A press on the strip focuses the pane and owes a redraw, and it moves no
/// cursor, since the strip holds no text.
#[test]
fn a_press_on_the_strip_moves_no_cursor() {
    let mut h = shown_bytes(text_in_cells(), "sales.csv", SALES_CSV.as_bytes());
    h.type_keys("j j");
    let area = focused_area(&h);
    let effect = press(&mut h, area.x + 30, area.y);

    assert_eq!(
        (effect, h.cursor_display_positions()),
        (UpdateEffect::Redraw, vec![(2, 0)]),
    );
}

/// A press on the first row under the strip lands on the first line, and one
/// two rows lower on the third.
#[test]
fn a_press_under_the_strip_lands_on_the_row_it_shows() {
    let mut h = shown_bytes(text_in_cells(), "sales.csv", SALES_CSV.as_bytes());
    let text = focused_editor(&h).text_rect.expect("a painted text area");
    let mut at = |row| {
        press(&mut h, text.x + 2, row);
        h.cursor_display_positions()
    };

    assert_eq!([at(text.y), at(text.y + 2)], [vec![(0, 2)], vec![(2, 2)]]);
}

/// A gzip csv shown as Text under stoatty draws the strip and no dashed ring
/// or label, since the strip's words carry the read-only mark.
#[test]
fn a_read_only_strip_draws_no_ring() {
    let bytes = test_harness::gzip(SALES_CSV.as_bytes());
    let h = shown_framed(shows_text(TestHarness::default()), "sales.csv.gz", &bytes);

    assert_eq!(
        (focused_editor(&h).head_rows, frame_marks(&h)),
        (1, Vec::new()),
    );
}

/// A table's status row names its Data View in a chip before the file's
/// name, its words in the chip's teal.
#[test]
fn the_status_row_chips_a_table_as_data_view() {
    let h = shown_as_table(TestHarness::with_size(120, 24), "sales.csv", SALES_CSV);
    let words = decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .find_map(|command| match command {
            Command::TextRun(run) if run.text == " data view \u{b7} table " => Some(run.color),
            _ => None,
        });

    assert_eq!(
        (status_runs(&h), words),
        (
            vec![
                " NOR  (unnamed)  data view \u{b7} table  sales.csv  raw csv  7 cols \u{b7} \
                 comma \u{b7} header row "
                    .to_string(),
                " 1 / 10 \u{b7} order_id".to_string(),
            ],
            Some(DATA_CHIP_WORDS),
        ),
    );
}

/// A Structured Text file in Data View names it in a chip before the name of
/// the editor's file, and reads its format and facts after the name.
#[test]
fn the_status_row_chips_structured_text() {
    let h = opened(TestHarness::with_size(120, 24), "orders.json", ORDERS_JSON);

    assert_eq!(
        status_runs(&h),
        [
            " NOR  (unnamed)  data view \u{b7} structured text  /test/orders.json  json  parsed \
             \u{b7} 3 records ",
            " $  1:1",
        ],
    );
}

/// The chip stands before the name only where the row holds the whole name
/// after it, so a row one cell too narrow for both keeps the name alone.
///
/// At 64 columns the name's closing pad is the row's last cell, which the
/// frame's text trims. At 63 the row holds the format's word after the name,
/// but not the facts, since those would leave the position no room.
#[test]
fn a_row_too_narrow_for_the_chip_keeps_the_name() {
    let runs = |width| {
        status_runs(&opened(
            TestHarness::with_size(width, 24),
            "orders.json",
            ORDERS_JSON,
        ))
    };

    assert_eq!(
        [runs(64), runs(63)],
        [
            vec![" NOR  (unnamed)  data view \u{b7} structured text  /test/orders.json"],
            vec![" NOR  (unnamed) /test/orders.json  json ", " $  1:1"],
        ],
    );
}

/// A row too narrow for the path and the position keeps the position, since
/// the path only says where the position's byte sits in the document.
///
/// At 48 columns the path stands between the format's word and the position.
/// At 47 the row drops the path. The rich bar and the cell fallback that a
/// foreign terminal gets read alike once the rich bar's rule reads blank.
#[test]
fn a_row_too_narrow_for_the_path_keeps_the_position() {
    let row = |width, stoatty| {
        let mut h = TestHarness::with_size(width, 24);
        h.stoat.stoatty = stoatty;
        let text = opened(h, "orders.json", ORDERS_JSON).rendered_text();
        let last = text.lines().last().unwrap_or_default();
        last.replace('\u{2500}', " ").trim_end().to_string()
    };
    let rows = [
        " NOR  (unnamed) /test/orders.json  json  $  1:1",
        " NOR  (unnamed) /test/orders.json  json    1:1",
    ];

    assert_eq!(
        [true, false].map(|stoatty| [row(48, stoatty), row(47, stoatty)]),
        [rows, rows],
    );
}

/// A modified file's mark follows the format's word only where the row holds
/// the word and the mark before the position. Elsewhere the name keeps the
/// mark, so a narrow row still says that the file is modified.
///
/// At 48 columns the name keeps the mark, and the format's word finds no room
/// after it. At 49 the mark follows the format's word. The chip measures the
/// name with its mark, so at 67 the row leaves the chip out and keeps the
/// mark after the format's word, and at 68 the chip stands before the marked
/// name.
#[test]
fn a_row_too_narrow_for_the_mark_after_the_format_keeps_it_with_the_name() {
    let runs = |width| {
        let mut h = opened(
            TestHarness::with_size(width, 24),
            "orders.json",
            ORDERS_JSON,
        );
        h.type_keys("j 4 l i x escape");
        h.snapshot();
        status_runs(&h)
    };

    assert_eq!(
        [48, 49, 67, 68].map(runs),
        [
            vec![" NOR  (unnamed) /test/orders.json [+] ", " 2:6"],
            vec![" NOR  (unnamed) /test/orders.json  json  [+] 2:6"],
            vec![
                " NOR  (unnamed) /test/orders.json  json  [+]",
                " $[0].order_id  2:6",
            ],
            vec![" NOR  (unnamed)  data view \u{b7} structured text  /test/orders.json [+]"],
        ],
    );
}

/// A table format shown as Text reads its format and its line count after
/// the name, and no chip. A final newline ends the last line, and a single
/// line reads in the singular.
#[test]
fn text_of_a_csv_reads_its_format_and_line_count() {
    let runs = |name, text| {
        status_runs(&opened(
            shows_text(TestHarness::with_size(120, 24)),
            name,
            text,
        ))
    };

    assert_eq!(
        [runs("sales.csv", SALES_CSV), runs("pair.csv", "a,b")],
        [
            [
                " NOR  (unnamed) /test/sales.csv  text \u{b7} csv \u{b7} 11 lines ",
                " 1:1",
            ],
            [
                " NOR  (unnamed) /test/pair.csv  text \u{b7} csv \u{b7} 1 line ",
                " 1:1",
            ],
        ],
    );
}

/// A Structured Text format shown as Text reads its format alone.
#[test]
fn text_of_json_reads_its_format_alone() {
    let mut h = TestHarness::with_size(120, 24);
    h.stoat
        .settings
        .data_view_open
        .insert("json".to_string(), DataOpen::Text);
    let h = opened(h, "orders.json", ORDERS_JSON);

    assert_eq!(
        status_runs(&h),
        [
            " NOR  (unnamed) /test/orders.json  text \u{b7} json ",
            " 1:1"
        ],
    );
}

/// A gzip csv shown as Text reads its Text words in place of the read-only
/// note that names its sizes.
#[test]
fn text_of_a_gzip_csv_drops_the_read_only_note() {
    let bytes = test_harness::gzip(SALES_CSV.as_bytes());
    let h = shown_bytes(
        shows_text(TestHarness::with_size(120, 24)),
        "sales.csv.gz",
        &bytes,
    );

    assert_eq!(
        status_runs(&h),
        [
            " NOR  (unnamed) /test/sales.csv.gz  text \u{b7} csv \u{b7} 11 lines ",
            " 1:1",
        ],
    );
}

/// A file that holds no data reads neither a chip nor Text words.
#[test]
fn a_rust_file_reads_no_presentation() {
    let h = opened(TestHarness::with_size(120, 24), "main.rs", "fn main() {}\n");

    assert_eq!(status_runs(&h), [" NOR  (unnamed) /test/main.rs ", " 1:1"]);
}

/// Under a known cell width the chip stands its label's px plus 12 wide.
///
/// The harness draws the 19 chars at a full 9 px cell, so the box is 171 px
/// around a 153 px label and a 165 px chip, which stands 3 px inside each end
/// and 1 px inside the row's top and bottom.
#[test]
fn the_data_chip_draws_at_its_label_plus_twelve_px() {
    let mut h = TestHarness::with_size(120, 24);
    h.stoat.stoatty_protocol = PROTOCOL_VERSION;
    h.stoat.surface.cell_pixels = Some((9, 18));
    h.stoat.surface.display_scale = Some(1.0);
    let h = shown_as_table(h, "sales.csv", SALES_CSV);
    let edges = [
        Edge::Inset(1),
        Edge::Inset(3),
        Edge::Inset(1),
        Edge::Inset(3),
    ];

    assert_eq!(data_chip_panels(&h), [table_chip_panel(&h, edges)]);
}

/// An editor's row draws its chip again when the cell width moves, though its
/// segments hold still, since the chip's edges stand at px of the cell.
///
/// The 29 chars of ` data view · structured text ` take 29 cells around a
/// 27-char label, which leaves 6 px of a 9 px cell's box and 24 px of an 18
/// px cell's box beside the chip.
#[test]
fn the_data_chip_follows_a_cell_width_change() {
    let mut h = TestHarness::with_size(120, 24);
    h.stoat.stoatty_protocol = PROTOCOL_VERSION;
    h.stoat.surface.cell_pixels = Some((9, 18));
    h.stoat.surface.display_scale = Some(1.0);
    let mut h = opened(h, "orders.json", ORDERS_JSON);
    let edges = |h: &TestHarness| {
        data_chip_panels(h)
            .into_iter()
            .map(|panel| panel.edges)
            .collect::<Vec<_>>()
    };
    let narrow = edges(&h);
    h.stoat.surface.cell_pixels = Some((18, 36));
    h.snapshot();

    assert_eq!(
        [narrow, edges(&h)],
        [
            [
                Edge::Inset(1),
                Edge::Inset(3),
                Edge::Inset(1),
                Edge::Inset(3)
            ],
            [
                Edge::Inset(1),
                Edge::Inset(12),
                Edge::Inset(1),
                Edge::Inset(12)
            ],
        ]
        .map(|edges| vec![edges]),
    );
}

/// A terminal that states no cell size draws the chip as a File Kind Tag's
/// panel, 2 px inside each end.
#[test]
fn the_data_chip_keeps_the_tag_panel_without_cell_px() {
    let h = shown_as_table(TestHarness::with_size(120, 24), "sales.csv", SALES_CSV);
    let edges = [
        Edge::Inset(1),
        Edge::Inset(2),
        Edge::Inset(1),
        Edge::Inset(2),
    ];

    assert_eq!(data_chip_panels(&h), [table_chip_panel(&h, edges)]);
}

/// A pixel table rules off its one-line Query Editor and its chip strip in the
/// board's divider color and its header in the board's hairline color, at the
/// boards' heights, each rule on the px over the region under it.
#[test]
fn a_pixel_table_stacks_its_regions_at_the_board_heights() {
    let h = shown_in_pixels("sales.csv", SALES_CSV);
    let area = focused_area(&h);
    let look = TableBox::of(M1, area, [0; 4], 1, false);
    let rule = |top: u32, color| (u32::from(area.y) * 18 + top - 1, color);

    assert_eq!(
        rules(&h),
        [
            rule(look.strip_top(), STRIP_LINE),
            rule(look.header_top(), STRIP_LINE),
            rule(look.body_top(), HAIRLINE),
        ],
    );
}

/// A pixel table's rows draw their text as runs on the lines the boards'
/// heights give them, the header's centered in its 20 px band.
#[test]
fn a_pixel_tables_rows_draw_their_text_on_their_lines() {
    let h = shown_in_pixels("sales.csv", SALES_CSV);
    let area = focused_area(&h);
    let look = TableBox::of(M1, area, [0; 4], 1, false);
    let runs = placed(&h);
    let line_of = |text: &str| {
        runs.iter().find_map(|(nudge, command)| match command {
            Command::TextRun(run) if run.text == text => {
                Some(i32::from(run.row) * 18 / 16 + i32::from(nudge[1]))
            },
            _ => None,
        })
    };
    let line = |top: u32| i32::try_from(u32::from(area.y) * 18 + top).ok();

    assert_eq!(
        ["order_id", "10241", "10242"].map(line_of),
        [
            line(look.header_top() + 1),
            line(look.row_top(0)),
            line(look.row_top(1)),
        ],
    );
}

/// A pixel table draws its text as runs and its fills as bars, so the grid
/// stoat renders, before its scene composites over it, holds no symbol in the
/// table's pane.
#[test]
fn a_pixel_table_writes_no_cells() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    let area = focused_area(&h);
    let grid = h.stoat.render();
    let written: Vec<(u16, u16)> = (area.top()..area.bottom())
        .flat_map(|y| (area.left()..area.right()).map(move |x| (x, y)))
        .filter(|&cell| grid[cell].symbol() != " ")
        .collect();

    assert_eq!(written, []);
}

/// A stoatty before the ink protocol lays a table out in cells though it reads
/// pixel rows, as a stoatty that states no cell size does.
#[test]
fn a_table_before_the_ink_protocol_keeps_its_cells() {
    let shown = |cell_pixels| {
        let mut h = themed(
            TestHarness::with_size(120, 24),
            DEFAULT_KEYMAP,
            "ermine_night",
        );
        h.stoat.stoatty_protocol = INK_PROTOCOL - 1;
        h.stoat.surface.cell_pixels = cell_pixels;
        h.stoat.surface.display_scale = Some(1.0);
        rows(&shown_as_table(h, "sales.csv", SALES_CSV), 6)
    };

    assert_eq!(shown(Some((9, 18))), shown(None));
}

/// A pixel table's Frame Label is a box of the surface 12 px tall, its right
/// end 12 px in from the ring's inner right and its top 7 px over the ring's
/// inner top, with the text 5 px into the box on a line centered on it. The box
/// is a filled panel, which cuts the ring under it.
///
/// A pane under another starts the line in the row between them, and a pane at
/// the screen's top keeps the line on screen.
#[test]
fn the_frame_label_stands_twelve_px_inside_the_frame_corner() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    h.type_action("SplitDown()");
    h.snapshot();
    let label = "sales.csv \u{b7} raw \u{b7} in memory";
    let small = h.stoat.theme.type_scale(TypeRole::Small);
    let top_of = |row: i16, nudge: [i16; 2]| i32::from(row) * 18 / 16 + i32::from(nudge[1]);
    let (mut frames, mut boxes, mut runs) = (vec![], vec![], vec![]);
    for (nudge, command) in placed(&h) {
        match command {
            Command::Panel(ring) if ring.style == BorderStyle::Dashed => {
                frames.push(outer(&ring, nudge));
            },
            Command::Panel(plain) if !plain.backdrop && plain.fill == Some(SURFACE) => {
                boxes.push(outer(&plain, nudge));
            },
            Command::TextRun(run) if run.text == label => {
                runs.push((run.col, top_of(run.row, nudge), run.scale, run.color));
            },
            _ => {},
        }
    }

    let advance = i32::from(text_run::advance_sixteenths(label.chars().count(), small));
    let text = (advance * 9 + 15) / 16;
    let col = |px: i32| M1.px_cols(u32::try_from(px).expect("a box on screen"));
    let (mut label_box, mut run) = (vec![], vec![]);
    for &[top, right, _, _] in &frames {
        let (end, top) = (right - 1 - 12, top + 1 - 7);
        let start = end - text - 2 * 5;
        label_box.push([top, end, top + 12, start]);
        run.push((col(start + 5) as i16, (top - 3).max(0), small, RAW_LABEL));
    }
    assert_eq!((boxes, runs), (label_box, run));
}

/// The px of `panel`'s box at a 9 by 18 px cell and the scale 1 under `nudge`,
/// top, right, bottom, then left.
fn outer(panel: &PanelCommand, nudge: [i16; 2]) -> [i32; 4] {
    let reach = |side: usize| match panel.edges[side] {
        Edge::Inset(px) => -i32::from(px),
        Edge::Outset(px) => i32::from(px),
        edge => panic!("a box edge {edge:?}"),
    };
    let [x, y, width, height] = [panel.left, panel.top, panel.width, panel.height].map(i32::from);
    let dy = i32::from(nudge[1]);
    [
        y * 18 + dy - reach(0),
        (x + width) * 9 + reach(1),
        (y + height) * 18 + dy + reach(2),
        x * 9 - reach(3),
    ]
}

/// A pixel table's Query Editor box fills with the query surface from the
/// frame's inner top to the rule under it, its 4 px pads with its lines, across
/// the frame's inner width.
#[test]
fn the_query_box_fills_its_padding_and_rows() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    ran_query(&mut h, "filter region == \"west\"\nsort {-revenue}");
    let fills: Vec<_> = placed(&h)
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::Bar(bar) if bar.color == QUERY_SURFACE => {
                Some((bar.x, bar.width, px_top(bar.y, nudge), bar.height))
            },
            _ => None,
        })
        .collect();

    let [top, right, _, left] = frame_inner(&h);
    assert_eq!(
        fills,
        [(
            px_col(left),
            M1.px_cols(u32::try_from(right - left).expect("a frame on screen")),
            top,
            M1.rows16(4 + 2 * 18 + 4),
        )],
    );
}

/// A pixel table's query text draws at the Ui size from 43 px into the frame,
/// past the board's number column and the line's number in it, on its line
/// 4 px under the frame's inner top. The corner label ends the line.
#[test]
fn the_query_text_starts_past_the_number_column() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    ran_query(&mut h, "take 2");
    let [top, right, _, left] = frame_inner(&h);
    let line: Vec<_> = placed(&h)
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::TextRun(run) if px_top(run.row, nudge) == top + 4 => {
                Some((run.col, run.scale, run.text))
            },
            _ => None,
        })
        .collect();

    let ui = h.stoat.theme.type_scale(TypeRole::Ui);
    let small = h.stoat.theme.type_scale(TypeRole::Small);
    let col = |chars: usize| px_col(left + 43) + text_run::advance_sixteenths(chars, ui) as i16;
    let number = px_col(left + 26) - text_run::advance_sixteenths(1, small) as i16;
    let corner =
        px_col(right - 8) - text_run::advance_sixteenths(RAW_CORNER.chars().count(), small) as i16;
    assert_eq!(
        line,
        [
            (number, small, "1".to_string()),
            (col(0), ui, "take".to_string()),
            (col(5), ui, "2".to_string()),
            (corner, small, RAW_CORNER.to_string()),
        ],
    );
}

/// A focused query's cursor is a block in the text color, one char wide and
/// 15 px tall from 1 px under its line's top, with the char it covers over it
/// in the editor surface. A query the grid holds the focus from draws none.
#[test]
fn the_focused_query_draws_a_fifteen_px_cursor() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    h.type_keys("i");
    h.type_text("take 2");
    h.type_keys("Escape Home");
    h.snapshot();
    let focused = caret_parts(&h);
    h.type_keys("Tab");
    h.snapshot();

    let [top, _, _, left] = frame_inner(&h);
    let width = text_run::advance_sixteenths(1, h.stoat.theme.type_scale(TypeRole::Ui));
    let col = px_col(left + 43);
    assert_eq!(
        [focused, caret_parts(&h)],
        [
            (
                vec![(col, top + 4 + 1, width, M1.rows16(15))],
                vec![(col, top + 4, "t".to_string())],
            ),
            (vec![], vec![]),
        ],
    );
}

/// A cursor on an emoji covers the one cell of the emoji, so the chars behind
/// it draw as they do behind a letter.
#[test]
fn a_query_cursor_on_an_emoji_keeps_the_chars_behind_it() {
    let line = |glyph: &str| {
        let mut h = shown_in_pixels("sales.csv", SALES_CSV);
        h.type_keys("i");
        h.type_text(&format!("{glyph}b"));
        h.type_keys("Escape Home");
        h.snapshot();
        let [top, ..] = frame_inner(&h);
        let mut runs = grid_runs(&h, top + 4);
        for (.., text) in &mut runs {
            *text = text.replace(glyph, "x");
        }
        runs
    };
    assert_eq!(line("\u{2764}\u{fe0f}"), line("x"));
}

/// A selection in a focused pixel query washes the chars it covers but the
/// cursor's, from where the first of them draws at the Ui advance. The line's
/// only other bar is its gutter's rule.
#[test]
fn a_selection_in_a_pixel_query_washes_under_its_chars() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    h.type_keys("i");
    h.type_text("take 25");
    h.type_keys("Escape Home l l v l l");
    h.snapshot();
    let [top, _, _, left] = frame_inner(&h);
    let fills: Vec<_> = placed(&h)
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::Bar(bar) if px_top(bar.y, nudge) == top + 4 => {
                Some((bar.x, bar.width, bar.color))
            },
            _ => None,
        })
        .collect();

    let ui = h.stoat.theme.type_scale(TypeRole::Ui);
    let advance = |chars| text_run::advance_sixteenths(chars, ui);
    let wash = style_rgb(h.stoat.theme.get(scope::UI_SELECTION_EDITOR).bg).expect("an RGB wash");
    assert_eq!(
        fills,
        [
            (px_col(left + 34), M1.cols(1), STRIP_LINE),
            (
                px_col(left + 43) + advance(2) as i16,
                advance(4) - advance(2),
                wash,
            ),
        ],
    );
}

/// An unfocused pixel table's query box fades toward the surface as the pane's
/// colors do.
#[test]
fn an_unfocused_pixel_query_box_fades_with_its_pane() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    h.type_action("SplitDown()");
    h.snapshot();
    let boxes: Vec<[u8; 3]> = placed(&h)
        .into_iter()
        .filter_map(|(_, command)| match command {
            Command::Bar(bar) if bar.height == M1.rows16(4 + 18 + 4) => Some(bar.color),
            _ => None,
        })
        .collect();

    assert_eq!(boxes, [dim_rgb(QUERY_SURFACE, SURFACE, 0.5), QUERY_SURFACE]);
}

/// The caret at the end of a query line one cell short of the frame's width
/// stays on the query's line with line numbers off, as the query wraps its text
/// inside the room past the board's number column.
#[test]
fn a_query_line_as_wide_as_the_frame_keeps_its_caret() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Off);
    let [top, right, _, left] = frame_inner(&h);
    let cells = usize::try_from((right - left) / 9).expect("a frame on screen");
    h.type_keys("i");
    h.type_text(&"x".repeat(cells - 1));
    h.type_keys("Escape");
    h.snapshot();
    let (blocks, _) = caret_parts(&h);

    let tops: Vec<i32> = blocks.iter().map(|&(_, top, _, _)| top).collect();
    assert_eq!(tops, [top + 4 + 1]);
}

/// A pixel query's corner label draws on its last line alone, at the Small
/// size in `ui.table.chip.close`, its advance ending 8 px inside the frame's
/// inner right.
#[test]
fn a_pixel_query_corner_label_ends_inside_the_frame() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    ran_query(&mut h, "take 2\nselect {qty}");
    let [top, right, _, _] = frame_inner(&h);
    let small = h.stoat.theme.type_scale(TypeRole::Small);
    let start =
        px_col(right - 8) - text_run::advance_sixteenths(RAW_CORNER.chars().count(), small) as i16;

    assert_eq!(
        corner_runs(&h),
        [(
            start,
            top + 4 + 18,
            small,
            RAW_CORNER.to_string(),
            CORNER_INK
        )],
    );
}

/// A pixel query's corner label draws only while one char at the Ui size
/// stands between it and the last line's text.
///
/// The harness draws a Ui char a cell, 16 sixteenths, wide. The text starts at
/// sixteenth 103 and the label at 1607, 94 chars on, so a line of 93 chars
/// leaves one char between them and keeps the label, and one of 94 hides it.
/// The focused query's caret on the last char still counts the char it covers.
///
/// Each line filters on a string of x's, so no error message follows it.
#[test]
fn a_long_pixel_query_line_hides_the_corner_label() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    let [top, ..] = frame_inner(&h);
    let small = h.stoat.theme.type_scale(TypeRole::Small);
    let line = |chars: usize| format!("filter region == \"{}\"", "x".repeat(chars - 19));
    ran_query(&mut h, &line(93));
    let kept = corner_runs(&h);
    ran_query(&mut h, &line(94));
    let hidden = corner_runs(&h);
    h.type_keys("Tab End");
    h.snapshot();

    assert_eq!(
        [kept, hidden, corner_runs(&h)],
        [
            vec![(1607, top + 4, small, RAW_CORNER.to_string(), CORNER_INK)],
            vec![],
            vec![],
        ],
    );
}

/// An unfocused pixel query's corner label fades toward the surface as the
/// pane's colors do.
#[test]
fn an_unfocused_pixel_query_corner_label_fades_with_its_pane() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    h.type_action("SplitDown()");
    h.snapshot();
    let inks: Vec<[u8; 3]> = corner_runs(&h).into_iter().map(|run| run.4).collect();

    assert_eq!(inks, [dim_rgb(CORNER_INK, SURFACE, 0.5), CORNER_INK]);
}

/// Each text run of `h`'s scene whose text is a corner label, as its left, px
/// top, scale, text, and color.
fn corner_runs(h: &TestHarness) -> Vec<(i16, i32, u16, String, [u8; 3])> {
    let corners = [RAW_CORNER, QUERY_CORNER, DUCK_CORNER];
    placed(h)
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::TextRun(run) if corners.contains(&run.text.as_str()) => {
                let top = px_top(run.row, nudge);
                Some((run.col, top, run.scale, run.text, run.color))
            },
            _ => None,
        })
        .collect()
}

/// A focused query in cells keeps the editor's cursor block on the char under
/// its cursor.
#[test]
fn a_focused_query_in_cells_keeps_its_cursor_block() {
    let mut h = shown_in_cells("sales.csv", SALES_CSV);
    h.type_keys("i");
    h.type_text("take 2");
    h.type_keys("Escape Home");
    h.snapshot();
    let cursor = h.stoat.theme.cursor_style();
    let cell = &h.rendered_buffer()[(6, 1)];
    let block =
        cursor.bg.is_none_or(|bg| cell.bg == bg) && cell.modifier.contains(cursor.add_modifier);

    assert_eq!((cell.symbol(), block), ("t", true));
}

/// A pixel query numbers each line at the Small size, ending 26 px into the
/// frame, muted but for the cursor's line in the text color while the query
/// holds the focus. A 1 px rule in the divider color runs down each line 34 px
/// into the frame. With the grid focused every number is muted.
#[test]
fn the_query_numbers_its_lines_in_the_gutter() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    h.type_keys("i");
    h.type_text("take 2");
    h.type_keys("Enter");
    h.type_text("select {qty}");
    h.type_keys("Escape");
    h.snapshot();
    let focused = gutter_parts(&h, 2);
    h.type_keys("Tab");
    h.snapshot();

    let numbers = |[first, second]: [[u8; 3]; 2]| {
        vec![
            gutter_number(&h, 0, "1", first),
            gutter_number(&h, 1, "2", second),
        ]
    };
    let rules = vec![gutter_rule(&h, 0), gutter_rule(&h, 1)];
    assert_eq!(
        [focused, gutter_parts(&h, 2)],
        [
            (numbers([MUTED, CARET]), rules.clone()),
            (numbers([MUTED, MUTED]), rules),
        ],
    );
}

/// A wrapped query line numbers only its first row, and the line under it
/// takes its number on the row after the wrap. Every row keeps its rule.
#[test]
fn a_wrapped_query_line_numbers_only_its_first_row() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    let [_, right, _, left] = frame_inner(&h);
    let cells = usize::try_from((right - left) / 9).expect("a frame on screen");
    ran_query(
        &mut h,
        &format!("{}\ntake 2\nselect {{qty}}", "x".repeat(cells)),
    );

    assert_eq!(
        gutter_parts(&h, 3),
        (
            vec![
                gutter_number(&h, 0, "1", MUTED),
                gutter_number(&h, 2, "2", MUTED),
            ],
            (0..3).map(|line| gutter_rule(&h, line)).collect(),
        ),
    );
}

/// A one-line query scrolled to its wrapped line's last row numbers that row
/// with the line's number, as the editor's gutter does.
#[test]
fn a_query_scrolled_into_a_wrapped_line_keeps_its_number() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    let [_, right, _, left] = frame_inner(&h);
    let cells = usize::try_from((right - left) / 9).expect("a frame on screen");
    h.type_keys("i");
    h.type_text(&"x".repeat(cells));
    h.type_keys("Escape");
    h.snapshot();
    let scroll = {
        let ws = h.stoat.active_workspace();
        let table = ws.focused_table().expect("a table");
        ws.editors[table.query_editor].scroll_row
    };

    assert_eq!(
        (scroll, gutter_parts(&h, 1).0),
        (1, vec![gutter_number(&h, 0, "1", CARET)]),
    );
}

/// An unfocused pixel query's rule and numbers fade toward the surface as the
/// pane's colors do.
///
/// A number is told from the grid's row number in the same column by the rule
/// on its line.
#[test]
fn an_unfocused_pixel_query_gutter_fades_with_its_pane() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    let (number, ..) = gutter_number(&h, 0, "1", MUTED);
    h.type_action("SplitDown()");
    h.snapshot();
    let commands = placed(&h);
    let is_rule = |bar: &BarCommand| (bar.width, bar.height) == (M1.cols(1), M1.rows16(18));
    let ruled: Vec<i32> = commands
        .iter()
        .filter_map(|(nudge, command)| match command {
            Command::Bar(bar) if is_rule(bar) => Some(px_top(bar.y, *nudge)),
            _ => None,
        })
        .collect();
    let gutters: Vec<[u8; 3]> = commands
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::TextRun(run)
                if (run.col, run.text.as_str()) == (number, "1")
                    && ruled.contains(&px_top(run.row, nudge)) =>
            {
                Some(run.color)
            },
            Command::Bar(bar) if is_rule(&bar) => Some(bar.color),
            _ => None,
        })
        .collect();

    let faded = |rgb| dim_rgb(rgb, SURFACE, 0.5);
    assert_eq!(
        gutters,
        [faded(STRIP_LINE), faded(MUTED), STRIP_LINE, MUTED],
    );
}

/// A pixel query's filter line and sort line each tint across the frame's
/// inner width in their chip's background, with a 2 px accent at the inner
/// left in its foreground and the gutter's rule over the tint. A `take` line
/// keeps the query's surface.
#[test]
fn a_clause_row_tints_its_whole_row_in_pixels() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    ran_query(&mut h, "filter region == \"west\"\nsort {-revenue}\ntake 2");
    let [top, right, _, left] = frame_inner(&h);
    let inner = M1.px_cols(u32::try_from(right - left).expect("a frame on screen"));

    let bar = |line: i32, x, width, color| (x, top + 4 + line * 18, width, M1.rows16(18), color);
    let rule = |line| bar(line, px_col(left + 34), M1.cols(1), STRIP_LINE);
    let clause = |line, [tint, accent]: [[u8; 3]; 2]| {
        [
            bar(line, px_col(left), inner, tint),
            bar(line, px_col(left), M1.cols(2), accent),
            rule(line),
        ]
    };
    assert_eq!(
        line_bars(&h, 3),
        [
            &clause(0, FILTER_CHIP)[..],
            &clause(1, SORT_CHIP),
            &[rule(2)]
        ]
        .concat(),
    );
}

/// An unfocused pixel query's clause tint and accent fade toward the surface
/// as the pane's colors do. The split beside it takes a table of its own,
/// whose empty query tints no row.
#[test]
fn an_unfocused_pixel_clause_tint_fades_with_its_pane() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    ran_query(&mut h, "filter region == \"west\"");
    let [.., left] = frame_inner(&h);
    h.type_action("SplitDown()");
    h.snapshot();

    let faded = FILTER_CHIP.map(|rgb| dim_rgb(rgb, SURFACE, 0.5));
    let either = [FILTER_CHIP, faded].concat();
    let drawn: Vec<[u8; 3]> = placed(&h)
        .into_iter()
        .filter_map(|(_, command)| match command {
            Command::Bar(bar) if bar.x == px_col(left) && either.contains(&bar.color) => {
                Some(bar.color)
            },
            _ => None,
        })
        .collect();

    assert_eq!(drawn, faded);
}

/// A pixel chip strip sets its words and chips at the Caption size as the
/// TableRaw board does, before the hint its cells draw.
///
/// The word `filter` starts 8 px into the frame and each piece stands 6 px past
/// the one before it, the word `sort` 8 px further. A chip is a 16 px box with
/// 4 px corners, 4 px under the strip's top in its kind's background. Its label
/// starts 6 px in, its close mark 8 px past the label, and the box ends 6 px
/// past the mark.
#[test]
fn the_strip_draws_sixteen_px_chips_at_the_caption_size() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    ran_query(&mut h, "filter region == \"west\"\nsort {-revenue}");
    let (west, revenue) = ("region == \"west\"", "\u{2193} revenue");
    let [top, _, _, left] = frame_inner(&h);
    let strip = top + 4 + 2 * 18 + 4 + 1;

    let px = |text: &str| sized_px(&h, TypeRole::Caption, text);
    let run = |at, color, text: &str| sized_run(&h, TypeRole::Caption, at, color, text);
    let filter_chip = left + 8 + px("filter") + 6;
    let filter_mark = filter_chip + 6 + px(west) + 8;
    let filter_end = filter_mark + px("\u{d7}") + 6;
    let sort_word = filter_end + 6 + 8;
    let sort_chip = sort_word + px("sort") + 6;
    let sort_mark = sort_chip + 6 + px(revenue) + 8;
    let sort_end = sort_mark + px("\u{d7}") + 6;
    assert_eq!(
        strip_chips(&h, strip),
        (
            vec![
                run(left + 8, MUTED, "filter"),
                run(filter_chip + 6, FILTER_CHIP[1], west),
                run(filter_mark, CORNER_INK, "\u{d7}"),
                run(sort_word, MUTED, "sort"),
                run(sort_chip + 6, SORT_CHIP[1], revenue),
                run(sort_mark, CORNER_INK, "\u{d7}"),
            ],
            vec![
                chip_box(strip, filter_chip..filter_end, FILTER_CHIP[0]),
                chip_box(strip, sort_chip..sort_end, SORT_CHIP[0]),
            ],
        ),
    );
}

/// A pixel chip strip draws the chips its cells fit, then a muted count of the
/// rest 6 px past the last of them.
#[test]
fn a_pixel_strip_counts_the_chips_it_leaves_off() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    let either = "region == \"west\" || region == \"east\"";
    ran_query(&mut h, &format!("filter {either}\nsort {{-revenue}}"));
    let [top, _, _, left] = frame_inner(&h);
    let strip = top + 4 + 2 * 18 + 4 + 1;

    let px = |text: &str| sized_px(&h, TypeRole::Caption, text);
    let run = |at, color, text: &str| sized_run(&h, TypeRole::Caption, at, color, text);
    let chip = left + 8 + px("filter") + 6;
    let mark = chip + 6 + px(either) + 8;
    let end = mark + px("\u{d7}") + 6;
    assert_eq!(
        strip_chips(&h, strip),
        (
            vec![
                run(left + 8, MUTED, "filter"),
                run(chip + 6, FILTER_CHIP[1], either),
                run(mark, CORNER_INK, "\u{d7}"),
                run(end + 6, MUTED, "+1"),
            ],
            vec![chip_box(strip, chip..end, FILTER_CHIP[0])],
        ),
    );
}

/// A pixel chip strip too narrow for its count cuts the count short as its
/// cells do, and draws as many words of its Capability Strip as its cells fit,
/// the last 8 px inside the frame's right.
#[test]
fn a_narrow_pixel_strip_cuts_its_count_short() {
    let mut h = shown_in_pixels_at(21, "sales.csv", SALES_CSV);
    ran_query(&mut h, "filter qty > 1 && qty > 2");
    let [top, right, _, left] = frame_inner(&h);
    let strip = top + 4 + 18 + 4 + 1;
    let (mut runs, mut bars) = strip_parts(&h, strip);
    runs.sort();
    bars.sort();

    let edit = right - 8 - 4 - sized_px(&h, TypeRole::Small, "edit");
    let join = edit - 4 - 4 - 4 - sized_px(&h, TypeRole::Small, "join");
    assert_eq!(
        (
            runs.into_iter()
                .map(|(col, .., text)| (col, text))
                .collect::<Vec<_>>(),
            bars,
        ),
        (
            vec![
                (px_col(left + 8), "+".to_string()),
                (px_col(join), "join".to_string()),
                (px_col(edit), "edit".to_string()),
            ],
            vec![
                word_box(strip, join - 4..edit - 8, CAPABILITY_ON[0]),
                word_box(strip, edit - 4..right - 8, CAPABILITY_ON[0]),
            ],
        ),
    );
}

/// An unfocused pixel strip's chip box, label, and close mark fade toward the
/// surface as the pane's colors do. The split beside it takes a table of its
/// own, whose empty query draws no chip.
#[test]
fn an_unfocused_pixel_strip_fades_its_chips_with_its_pane() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    ran_query(&mut h, "filter region == \"west\"");
    h.type_action("SplitDown()");
    h.snapshot();
    let drawn: Vec<[u8; 3]> = placed(&h)
        .into_iter()
        .filter_map(|(_, command)| match command {
            Command::Bar(bar) if (bar.height, bar.radius) == (M1.rows16(16), 4) => Some(bar.color),
            Command::TextRun(run) if ["region == \"west\"", "\u{d7}"].contains(&&*run.text) => {
                Some(run.color)
            },
            _ => None,
        })
        .collect();

    let faded = |rgb| dim_rgb(rgb, SURFACE, 0.5);
    assert_eq!(
        drawn,
        [FILTER_CHIP[0], FILTER_CHIP[1], CORNER_INK].map(faded)
    );
}

/// A pixel chip strip closes on its hint, its row count between two rules, and
/// its Capability Strip, 6 px apart and 8 px inside the frame's right, as the
/// TableRaw board sets them.
///
/// Each rule is 1 px wide and 12 px tall, 6 px under the strip's top, in the
/// hairline color, and the count reads at the Caption size in the theme's
/// gray. The hint ends 6 px left of the left rule at the Small size in the
/// disabled gray, cut short 6 px past the chip before it.
#[test]
fn the_strip_count_reads_gray_between_hairline_dividers() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    ran_query(&mut h, "filter region == \"west\"");
    let [top, right, _, _] = frame_inner(&h);
    let strip = top + 4 + 18 + 4 + 1;

    let block = right - 8 - capabilities_px(&h);
    let count = block - 6 - 1 - 6 - sized_px(&h, TypeRole::Caption, "3 of 10 rows");
    let hint = "chips and the column menu write into the qu\u{2026}";
    let hint_at = count - 6 - 1 - 6 - sized_px(&h, TypeRole::Small, hint);
    let rule = |x| (px_col(x), M1.cols(1), strip + 6, M1.rows16(12), HAIRLINE, 0);
    let sort = block..block + 4 + sized_px(&h, TypeRole::Small, "sort") + 4;
    let (runs, bars) = strip_end(&h, strip);
    assert_eq!(
        (&runs[..2], &bars[..3]),
        (
            &[
                sized_run(&h, TypeRole::Small, hint_at, CORNER_INK, hint),
                sized_run(&h, TypeRole::Caption, count, GRAY, "3 of 10 rows"),
            ][..],
            &[
                rule(count - 7),
                rule(block - 7),
                word_box(strip, sort, CAPABILITY_ON[0]),
            ][..],
        ),
    );
}

/// A JSON file's pixel view switch is one box 16 px tall with 4 px outer
/// corners, its halves sharing an edge and each word 6 px inside its half, and
/// the muted word `view` stands 6 px left of the box. The half of the table's
/// layout reads lit, so switching the layout swaps the halves' colors.
#[test]
fn the_view_switch_joins_its_halves() {
    let mut h = shown_in_pixels("orders.json", ORDERS_JSON);
    let [top, _, _, left] = frame_inner(&h);
    let strip = top + 4 + 18 + 4 + 1;
    let parts = |h: &TestHarness| {
        let (mut runs, _) = strip_parts(h, strip);
        runs.retain(|run| ["view", "tree", "table"].contains(&run.3.as_str()));
        runs.sort();
        let halves: Vec<_> = placed(h)
            .into_iter()
            .filter_map(|(nudge, command)| match command {
                Command::Bar(bar) if px_top(bar.y, nudge) == strip + 4 => Some((
                    bar.x,
                    bar.width,
                    bar.height,
                    bar.color,
                    bar.radius,
                    bar.corners,
                )),
                _ => None,
            })
            .collect();
        (runs, halves)
    };
    let tree_view = parts(&h);
    h.type_keys("t");
    h.snapshot();
    let grid_view = parts(&h);

    let caption_px = |text| sized_px(&h, TypeRole::Caption, text);
    let view = left + 8 + 8;
    let tree = view + caption_px("view") + 6;
    let table = tree + 6 + caption_px("tree") + 6;
    let end = table + 6 + caption_px("table") + 6;

    let caption = |at, color, text| sized_run(&h, TypeRole::Caption, at, color, text);
    let half = |x: Range<i32>, color, corners| {
        let width = u16::try_from(px_col(x.end) - px_col(x.start)).expect("a half on screen");
        (px_col(x.start), width, M1.rows16(16), color, 4, corners)
    };
    let drawn = |[tree_ink, table_ink]: [[[u8; 3]; 2]; 2]| {
        (
            vec![
                caption(view, MUTED, "view"),
                caption(tree + 6, tree_ink[1], "tree"),
                caption(table + 6, table_ink[1], "table"),
            ],
            vec![
                half(
                    tree..table,
                    tree_ink[0],
                    CORNER_TOP_LEFT | CORNER_BOTTOM_LEFT,
                ),
                half(
                    table..end,
                    table_ink[0],
                    CORNER_TOP_RIGHT | CORNER_BOTTOM_RIGHT,
                ),
            ],
        )
    };
    assert_eq!(
        [tree_view, grid_view],
        [drawn([VIEW_ON, VIEW_OFF]), drawn([VIEW_OFF, VIEW_ON])]
    );
}

/// An unfocused pixel view switch's word, halves, and half words fade toward
/// the surface as the pane's colors do.
///
/// The split under the table shows the file's Structured Text, whose strip
/// draws a view switch of its own, so the colors come from the table pane's
/// lane alone.
#[test]
fn an_unfocused_pixel_view_switch_fades_with_its_pane() {
    let mut h = shown_in_pixels("orders.json", ORDERS_JSON);
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    h.type_action("SplitDown()");
    h.snapshot();
    let words = ["view", "tree", "table"];
    let drawn: Vec<[u8; 3]> = pane_lane(&h, 0)
        .into_iter()
        .filter_map(|command| match command {
            Command::Bar(bar) if bar.corners != 0 => Some(bar.color),
            Command::TextRun(run) if words.contains(&run.text.as_str()) => Some(run.color),
            _ => None,
        })
        .collect();

    let whole = [MUTED, VIEW_ON[0], VIEW_ON[1], VIEW_OFF[0], VIEW_OFF[1]];
    assert_eq!(drawn, whole.map(|rgb| dim_rgb(rgb, SURFACE, 0.5)));
}

/// A JSON file's pixel strip keeps the chars of its hint that fit from 6 px
/// past its view switch to the pieces at its right.
#[test]
fn a_pixel_strip_keeps_its_hint_past_its_view_switch() {
    let h = shown_in_pixels("orders.json", ORDERS_JSON);
    let [top, ..] = frame_inner(&h);
    let (runs, _) = strip_parts(&h, top + 4 + 18 + 4 + 1);
    let hints: Vec<_> = runs
        .into_iter()
        .map(|run| run.3)
        .filter(|text| text.starts_with("chips"))
        .collect();

    assert_eq!(
        hints,
        ["chips and the column menu write into the query \u{b7} edits\u{2026}"]
    );
}

/// A pixel strip whose table's write waits reads the apply key in the strip's
/// key color, then what the write does in the hint's color from where the
/// key's advance ends, each at the Small size.
#[test]
fn the_pixel_strip_hint_reads_the_apply_key() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    ran_query(&mut h, "into rev");
    let [top, ..] = frame_inner(&h);
    let (runs, _) = strip_parts(&h, top + 4 + 18 + 4 + 1);
    let at = runs
        .iter()
        .position(|run| run.3 == "Enter")
        .expect("the apply key");
    let col = runs[at].0;
    let hint: Vec<_> = runs.into_iter().skip(at).take(2).collect();

    let scale = h.stoat.theme.type_scale(TypeRole::Small);
    let key_advance =
        i16::try_from(text_run::advance_sixteenths(5, scale)).expect("a key on screen");
    let rgb = |name| style_rgb(h.stoat.theme.get(name).fg).expect("an RGB color");

    assert_eq!(
        hint,
        [
            (
                col,
                scale,
                rgb(scope::UI_DATA_STRIP_KEY),
                "Enter".to_string()
            ),
            (
                col + key_advance,
                scale,
                rgb(scope::UI_TABLE_CHIP_CLOSE),
                " apply \u{b7} creates main.rev".to_string()
            ),
        ],
    );
}

/// A pixel Sink Chip whose run leaves its write pending draws its box and
/// label in ermine's green on its `tint_ours`, as its cells do.
#[test]
fn a_pending_into_draws_its_pixel_chip_in_the_sink_scope() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    ran_query(&mut h, "into rev");
    let [top, _, _, left] = frame_inner(&h);
    let strip = top + 4 + 18 + 4 + 1;
    let (mut runs, mut bars) = strip_parts(&h, strip);
    let hint = runs
        .iter()
        .find_map(|run| (run.3 == "Enter").then_some(run.0))
        .expect("the apply key");
    runs.retain(|run| run.0 < hint);
    bars.retain(|bar| bar.0 < hint);

    let px = |text: &str| sized_px(&h, TypeRole::Caption, text);
    let run = |at, color, text: &str| sized_run(&h, TypeRole::Caption, at, color, text);
    let chip = left + 8;

    assert_eq!(
        (runs, bars),
        (
            vec![run(chip + 6, SINK_CHIP[1], "into rev")],
            vec![chip_box(
                strip,
                chip..chip + 6 + px("into rev") + 6,
                SINK_CHIP[0]
            )],
        ),
    );
}

/// A cell strip's row count reads in the theme's gray, and the rule before its
/// Capability Strip in the hairline color.
#[test]
fn a_cell_strip_count_reads_gray_by_a_hairline_rule() {
    let h = shown_under(DEFAULT_KEYMAP, "ermine_night", "sales.csv", SALES_CSV);
    let buf = h.rendered_buffer();
    let inked = |color| -> String {
        (0..buf.area.width)
            .filter(|&x| style_rgb(Some(buf[(x, 2)].fg)) == Some(color))
            .map(|x| buf[(x, 2)].symbol())
            .collect()
    };

    assert_eq!([inked(GRAY), inked(HAIRLINE)], ["10 rows", "\u{2502}"]);
}

/// A pixel strip's notes on the rows a step skipped follow its count at the
/// Caption size in the mixed color, and end 6 px left of the rule before the
/// Capability Strip.
#[test]
fn a_pixel_strip_reads_its_skip_notes_after_its_count() {
    let mut h = shown_in_pixels("sales.csv", &SALES_CSV.replacen(",6,", ",n/a,", 1));
    ran_query(&mut h, "filter qty >= 3");
    let [top, right, _, _] = frame_inner(&h);
    let (runs, _) = strip_end(&h, top + 4 + 18 + 4 + 1);

    let (count, notes) = ("8 of 10 rows", " \u{b7} 1 skipped: qty is a string");
    let both = format!("{count}{notes}");
    let at = right - 8 - capabilities_px(&h) - 7 - 6 - sized_px(&h, TypeRole::Caption, &both);
    let caption = h.stoat.theme.type_scale(TypeRole::Caption);
    let offset = text_run::advance_sixteenths(count.chars().count(), caption);
    let mixed = style_rgb(h.stoat.theme.get(scope::UI_TABLE_CELL_MIXED).fg);
    assert_eq!(
        &runs[1..3],
        [
            sized_run(&h, TypeRole::Caption, at, GRAY, count),
            (
                px_col(at) + i16::try_from(offset).expect("a short count"),
                caption,
                mixed.expect("a mixed color"),
                notes.to_string(),
            ),
        ],
    );
}

/// A pixel strip reads the notes that its cells fit, and their count of the
/// ones that are left off.
#[test]
fn a_pixel_strip_counts_the_notes_its_cells_leave_off() {
    let notes = |width| {
        let text = SALES_CSV.replacen(",6,", ",n/a,", 1);
        let mut h = shown_in_pixels_at(width, "sales.csv", &text);
        ran_query(&mut h, THREE_NOTES);
        let [top, ..] = frame_inner(&h);
        let (runs, _) = strip_parts(&h, top + 4 + 18 + 4 + 1);
        let texts = runs.into_iter().map(|run| run.3);
        texts
            .filter(|text| text.starts_with(" \u{b7}"))
            .collect::<String>()
    };

    assert_eq!(
        [62, 63, 92].map(notes),
        [
            "",
            " \u{b7} +3",
            " \u{b7} 1 skipped: qty is a string \u{b7} +2",
        ],
    );
}

/// A pixel strip draws its hint only when four or more of its chars fit
/// before the pieces at its right.
#[test]
fn a_pixel_strip_draws_its_hint_only_when_four_chars_fit() {
    let hint = |width| {
        let h = shown_in_pixels_at(width, "sales.csv", SALES_CSV);
        let [top, ..] = frame_inner(&h);
        let (runs, _) = strip_parts(&h, top + 4 + 18 + 4 + 1);
        runs.into_iter()
            .find(|run| run.3.starts_with('c'))
            .map(|run| run.3)
    };

    assert_eq!(
        [hint(19), hint(20)],
        [None, Some("chi\u{2026}".to_string())]
    );
}

/// An unfocused pixel strip's rules and row count fade toward the surface as
/// the pane's colors do, and the focused split beside it draws its own whole.
#[test]
fn an_unfocused_pixel_strip_fades_its_count_and_rules_with_its_pane() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    h.type_action("SplitDown()");
    h.snapshot();
    let rule = (M1.cols(1), M1.rows16(12));
    let drawn: Vec<[u8; 3]> = placed(&h)
        .into_iter()
        .filter_map(|(_, command)| match command {
            Command::Bar(bar) if (bar.width, bar.height) == rule => Some(bar.color),
            Command::TextRun(run) if run.text.ends_with(" rows") => Some(run.color),
            _ => None,
        })
        .collect();

    let whole = [HAIRLINE, HAIRLINE, GRAY];
    let faded = whole.map(|rgb| dim_rgb(rgb, SURFACE, 0.5));
    assert_eq!(drawn, [faded, whole].concat());
}

/// An unlit Capability Strip word reads in the disabled gray 4 px inside a
/// hairline ring 14 px tall with 4 px corners, struck through 7 px under the
/// ring's top by a 1 px bar as wide as the word.
///
/// The ring is a backdrop, which leaves the word and its strike showing
/// inside it.
#[test]
fn an_unlit_capability_is_ringed_and_struck() {
    let h = gzip_sales_in_pixels();
    let [top, right, ..] = frame_inner(&h);
    let strip = top + 4 + 18 + 4 + 1;
    let (runs, bars) = strip_parts(&h, strip);
    let rings: Vec<_> = placed(&h)
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::Panel(ring) if ring.border == HAIRLINE => Some((
                outer(&ring, nudge),
                ring.style,
                ring.corner_radius,
                ring.fill,
                ring.backdrop,
            )),
            _ => None,
        })
        .collect();

    let text = right - 8 - 4 - sized_px(&h, TypeRole::Small, "edit");
    let small = h.stoat.theme.type_scale(TypeRole::Small);
    let strike = (
        px_col(text),
        text_run::advance_sixteenths(4, small),
        strip + 5 + 7,
        M1.rows16(1),
        CAPABILITY_OFF,
        0,
    );
    assert_eq!(
        (
            rings,
            runs.into_iter()
                .filter(|run| run.3 == "edit")
                .collect::<Vec<_>>(),
            bars.into_iter()
                .filter(|bar| bar.4 == CAPABILITY_OFF)
                .collect::<Vec<_>>(),
        ),
        (
            vec![(
                [strip + 5, right - 8, strip + 5 + 14, text - 4],
                BorderStyle::Light,
                4,
                None,
                true,
            )],
            vec![sized_run(&h, TypeRole::Small, text, CAPABILITY_OFF, "edit")],
            vec![strike],
        ),
    );
}

/// An unlit Capability Strip word's ring goes out after the frame's ring, which
/// stands around the strip.
#[test]
fn an_unlit_capability_ring_follows_the_frame() {
    let h = gzip_sales_in_pixels();
    let stroked: Vec<_> = placed(&h)
        .into_iter()
        .filter_map(|(_, command)| match command {
            Command::Panel(panel) if panel.style != BorderStyle::None_ => {
                Some((panel.style, panel.border))
            },
            _ => None,
        })
        .collect();

    assert_eq!(
        stroked,
        [
            (BorderStyle::Dashed, RAW_RING),
            (BorderStyle::Light, HAIRLINE)
        ]
    );
}

/// Each lit Capability Strip word reads in the board's teal 4 px inside a box
/// of its dark teal 14 px tall with 4 px corners, and the boxes stand 4 px
/// apart. A csv the table writes back lights all five.
#[test]
fn a_lit_capability_fills_its_chip() {
    let h = shown_in_pixels("sales.csv", SALES_CSV);
    let [top, right, ..] = frame_inner(&h);
    let strip = top + 4 + 18 + 4 + 1;
    let (mut runs, mut bars) = strip_parts(&h, strip);
    runs.retain(|run| run.2 == CAPABILITY_ON[1]);
    bars.retain(|bar| bar.4 == CAPABILITY_ON[0]);
    runs.sort();
    bars.sort();

    let mut at = right - 8 - capabilities_px(&h);
    let (mut words, mut boxes) = (vec![], vec![]);
    for word in ["sort", "filter", "group", "join", "edit"] {
        let end = at + 4 + sized_px(&h, TypeRole::Small, word) + 4;
        words.push(sized_run(
            &h,
            TypeRole::Small,
            at + 4,
            CAPABILITY_ON[1],
            word,
        ));
        boxes.push(word_box(strip, at..end, CAPABILITY_ON[0]));
        at = end + 4;
    }
    assert_eq!((runs, bars), (words, boxes));
}

/// An unfocused pixel Capability Strip's rings, strikes, words, and boxes fade
/// toward the surface as the pane's colors do, and the focused split beside it
/// draws its own whole.
#[test]
fn an_unfocused_pixel_capability_strip_fades_with_its_pane() {
    let mut h = gzip_sales_in_pixels();
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    h.type_action("SplitDown()");
    h.snapshot();
    let words = ["sort", "filter", "group", "join", "edit"];
    let small = h.stoat.theme.type_scale(TypeRole::Small);
    let strike = (text_run::advance_sixteenths(4, small), M1.rows16(1));
    let drawn: Vec<[u8; 3]> = placed(&h)
        .into_iter()
        .filter_map(|(_, command)| match command {
            Command::Panel(ring) if ring.style == BorderStyle::Light && ring.fill.is_none() => {
                Some(ring.border)
            },
            Command::Bar(bar)
                if bar.height == M1.rows16(14) || (bar.width, bar.height) == strike =>
            {
                Some(bar.color)
            },
            Command::TextRun(run) if words.contains(&run.text.as_str()) => Some(run.color),
            _ => None,
        })
        .collect();

    let whole = [
        vec![CAPABILITY_OFF, CAPABILITY_OFF],
        [CAPABILITY_ON; 4].concat(),
        vec![HAIRLINE],
    ]
    .concat();
    let faded = whole
        .iter()
        .map(|&rgb| dim_rgb(rgb, SURFACE, 0.5))
        .collect();
    assert_eq!(drawn, [faded, whole].concat());
}

/// A pixel grid's columns are as wide as the longer of their names and their
/// widest cells at the Ui size, with 6 px at each side, from 34 px into the
/// frame. Each name draws bold in the header's color 6 px inside its column,
/// flush right in a column of numbers.
#[test]
fn grid_columns_are_content_wide_plus_six_px_padding() {
    let h = shown_in_pixels("sales.csv", SALES_CSV);
    let names = SALES_COLUMNS.map(|(name, ..)| name);

    assert_eq!(
        grid_runs(&h, grid_line(&h, 1, None)),
        grid_row(&h, names, [CARET; 7], true),
    );
}

/// A pixel grid's body cell stands 6 px inside its column in the color of what
/// it holds, and a number's run ends 6 px inside its column's right edge.
///
/// `order_id`, whose numbers never repeat, reads in the key color.
#[test]
fn a_numeric_column_ends_six_px_inside_its_right_edge() {
    let h = shown_in_pixels("sales.csv", SALES_CSV);
    let cells = [
        "10241",
        "2026-10-13",
        "west",
        "stoat tee",
        "6",
        "144.00",
        "ada",
    ];
    let colors = [CELL_KEY, CELL_DATE, GRAY, GRAY, CELL_INT, CARET, GRAY];

    assert_eq!(
        grid_runs(&h, grid_line(&h, 1, Some(0))),
        grid_row(&h, cells, colors, false),
    );
}

/// A pixel grid's column of lists stands its `[n]` cells flush right, as a
/// column of numbers stands its digits, so each count ends where the `items`
/// name ends, the name being the column's widest text.
#[test]
fn a_pixel_list_column_aligns_right() {
    let mut h = shown_in_pixels("orders.json", ORDERS_JSON);
    h.type_keys("t");
    h.snapshot();
    let ui = h.stoat.theme.type_scale(TypeRole::Ui);
    let end = |row, text: &str| {
        let advance = text_run::advance_sixteenths(text.chars().count(), ui);
        let run = grid_runs(&h, grid_line(&h, 1, row))
            .into_iter()
            .find(|run| run.3 == text)
            .expect("the run");
        run.0 + i16::try_from(advance).expect("a run on screen")
    };
    let ends = [
        (None, "items"),
        (Some(0), "[2]"),
        (Some(1), "[1]"),
        (Some(2), "[3]"),
    ]
    .map(|(row, text)| end(row, text));

    assert_eq!(ends, [ends[0]; 4]);
}

/// A pixel grid's cell longer than its column, which holds at most 40 chars,
/// shows its first 39 chars and U+2026, the last ending at the column's right
/// pad.
#[test]
fn a_long_cell_ends_in_an_ellipsis_inside_its_padding() {
    let long = "abcdefghij".repeat(6);
    let h = shown_in_pixels("long.csv", &format!("id,note\n1,{long}\n"));
    let look = TableBox::of(M1, focused_area(&h), [0; 4], 1, false);
    let ui = h.stoat.theme.type_scale(TypeRole::Ui);
    let px = |chars| i32::try_from(look.column_px(chars, ui)).expect("a column on screen");
    let advance =
        |chars| i16::try_from(text_run::advance_sixteenths(chars, ui)).expect("a run on screen");
    let [.., left] = frame_inner(&h);
    let note = left + 34 + px(3);
    let runs = grid_runs(&h, grid_line(&h, 1, Some(0)));
    let end = runs
        .last()
        .map(|(col, _, _, text)| col + advance(text.chars().count()));

    assert_eq!(
        (runs, end),
        (
            vec![
                (
                    px_col(note - 6) - advance(1),
                    CELL_INT,
                    false,
                    "1".to_string()
                ),
                (
                    px_col(note + 6),
                    GRAY,
                    false,
                    format!("{}\u{2026}", &long[..39])
                ),
            ],
            Some(px_col(note + px(40) - 6)),
        ),
    );
}

/// A pixel grid's header, and a pixel tree's, is a band 20 px tall across the
/// frame in the header's background, with the hairline under it.
#[test]
fn the_header_band_is_twenty_px_over_a_hairline() {
    for (name, text) in [("sales.csv", SALES_CSV), ("orders.json", ORDERS_JSON)] {
        let h = shown_in_pixels(name, text);
        let area = focused_area(&h);
        let look = TableBox::of(M1, area, [0; 4], 1, false);
        let [_, right, _, left] = frame_inner(&h);
        let width = M1.px_cols(u32::try_from(right - left).expect("a frame on screen"));
        let top =
            i32::from(area.y) * 18 + i32::try_from(look.header_top()).expect("a header on screen");
        let bands: Vec<_> = placed(&h)
            .into_iter()
            .filter_map(|(nudge, command)| match command {
                Command::Bar(bar) if bar.color == HEADER_BAND => {
                    Some((bar.x, px_top(bar.y, nudge), bar.width, bar.height))
                },
                _ => None,
            })
            .collect();

        assert_eq!(
            (bands, rules(&h).pop()),
            (
                vec![(px_col(left), top, width, M1.rows16(20))],
                Some((u32::try_from(top + 20).expect("a rule on screen"), HAIRLINE)),
            ),
            "{name}",
        );
    }
}

/// A pixel grid's column that the query filters and sorts by draws the filter
/// mark in the filter chip's color and the sort's triangle in the sort chip's,
/// each 4 px after the run before it. A column of numbers ends the last mark 6
/// px inside its right edge.
///
/// The query keeps 7 rows, whose widest product is `ermine mug`, and the
/// revenue column's width counts each of its two marks as a space and a glyph.
#[test]
fn a_filtered_sorted_column_draws_both_marks() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    ran_query(&mut h, "filter revenue > 100\nsort {-revenue}");
    let ui = h.stoat.theme.type_scale(TypeRole::Ui);
    let advance = |chars| i16::try_from(text_run::advance_sixteenths(chars, ui)).expect("a run");
    let gap = i16::try_from(M1.cols(4)).expect("a gap");
    let look = TableBox::of(M1, focused_area(&h), [0; 4], 2, false);
    let [.., left] = frame_inner(&h);
    let through_revenue: i32 = [8, 10, 6, 10, 3, 7 + 2 + 2]
        .map(|chars| i32::try_from(look.column_px(chars, ui)).expect("a column on screen"))
        .iter()
        .sum();
    let sort = px_col(left + 34 + through_revenue - 6) - advance(1);
    let filter = sort - gap - advance(1);
    let name = filter - gap - advance(7);
    let runs = grid_runs(&h, grid_line(&h, 2, None));

    assert_eq!(
        runs.into_iter()
            .filter(|run| run.0 >= name)
            .take(3)
            .collect::<Vec<_>>(),
        [
            (name, CARET, true, "revenue".to_string()),
            (filter, FILTER_CHIP[1], true, "\u{25bf}".to_string()),
            (sort, SORT_CHIP[1], true, "\u{25bc}".to_string()),
        ],
    );
}

/// A pixel grid's 34 px lead holds each body row's number alone, at the Small
/// size in `ui.table.row.number`, its right end 8 px short of the lead's end.
///
/// Rows 0, 1, and 9 read `1`, `2`, and `10`, so a two-digit number ends where a
/// one-digit one does.
#[test]
fn row_numbers_end_eight_px_inside_the_lead() {
    let h = shown_in_pixels("sales.csv", SALES_CSV);

    assert_eq!(
        [0, 1, 9].map(|row| lead_runs(&h, row)),
        ["1", "2", "10"].map(|text| row_number(&h, text)),
    );
}

/// A scrolled pixel grid numbers each row it shows by the row's place in the
/// result, as the cell grid does, so its last row at the end of 40 reads `40`.
#[test]
fn a_scrolled_pixel_grid_numbers_rows_by_their_place_in_the_result() {
    let csv = (1..=40).fold("n\n".to_string(), |csv, n| csv + &format!("{n}\n"));
    let mut h = shown_in_pixels("count.csv", &csv);
    let ws = h.stoat.active_workspace_mut();
    ws.focused_table_mut().expect("a table").cursor = (39, 0);
    h.snapshot();
    let ws = h.stoat.active_workspace();
    let last = ws.focused_table().expect("a table").viewport.0 - 1;

    assert_eq!(lead_runs(&h, last), row_number(&h, "40"));
}

/// A pixel grid fills its cursor's 18 px row across the frame in
/// `ui.table.row.cursor`, then the cursor's cell across its column, pads
/// included, in `ui.table.column.cursor`. `j l` moves both a row down and a
/// column right.
#[test]
fn the_cursor_row_fills_eighteen_px_and_the_cell_its_padded_column() {
    let mut h = shown_in_pixels_under(&cursor_theme(), "marked", "sales.csv", SALES_CSV);
    let first = cursor_bars(&h);
    h.type_keys("j l");
    h.snapshot();

    assert_eq!(
        (first, cursor_bars(&h)),
        (cursor_at(&h, 0, 0), cursor_at(&h, 1, 1)),
    );
}

/// A pixel grid's cursor on the row numbers fills its row across the frame
/// and no cell of the column it left.
#[test]
fn the_pixel_cursor_on_the_row_numbers_fills_the_row_alone() {
    let h = themed(TestHarness::with_size(120, 24), &cursor_theme(), "marked");
    let mut h = shown_duck(pixel_stoatty(h), ORDERS_SQL);
    h.type_keys("h");
    h.snapshot();

    assert_eq!(cursor_bars(&h), vec![cursor_row(&h, 0)]);
}

/// A split leaves the pixel grid in the pane above and moves the focus to a
/// grid of its own below. Only the grid below fills its cursor's row and cell,
/// though the pane above draws its colors unfaded.
#[test]
fn an_unfocused_pixel_grid_fills_no_cursor() {
    let mut h = shown_in_pixels_under(&cursor_theme(), "marked", "sales.csv", SALES_CSV);
    h.stoat.settings.ui_inactive_dim = Some(0.0);
    h.type_action("SplitDown()");
    h.snapshot();
    let area = focused_area(&h);
    let focused = i32::from(area.y) * 18..i32::from(area.bottom()) * 18;

    assert_eq!(
        cursor_bars(&h)
            .into_iter()
            .map(|(color, _, top, ..)| (color, focused.contains(&top)))
            .collect::<Vec<_>>(),
        [(ROW_CURSOR_RGB, true), (COLUMN_CURSOR_RGB, true)],
    );
}

/// A pixel grid fills no cursor while its Query Editor holds the keys, though
/// its pane holds the focus.
#[test]
fn a_pixel_grid_fills_no_cursor_while_its_query_holds_the_keys() {
    let mut h = shown_in_pixels_under(&cursor_theme(), "marked", "sales.csv", SALES_CSV);
    let grid = cursor_bars(&h);
    h.type_keys("Tab");
    h.snapshot();

    assert_eq!((grid, cursor_bars(&h)), (cursor_at(&h, 0, 0), vec![]));
}

/// A boxed modal with no scrim fades the focused pane behind it, and the
/// cursor's row and cell in its pixel grid fade with it.
#[test]
fn a_pixel_grid_cursor_fades_under_a_boxed_modal() {
    let mut h = shown_in_pixels_under(&cursor_theme(), "marked", "sales.csv", SALES_CSV);
    h.stoat.settings.ui_modal_scrim = Some(0.0);
    h.stoat.settings.ui_modal_dim = Some(0.5);
    h.type_action("SwitchWorkspace()");
    h.snapshot();
    let faded = [ROW_CURSOR_RGB, COLUMN_CURSOR_RGB].map(|rgb| dim_rgb(rgb, SURFACE, 0.5));
    let drawn: Vec<[u8; 3]> = placed(&h)
        .into_iter()
        .filter_map(|(_, command)| match command {
            Command::Bar(bar) if faded.contains(&bar.color) && bar.height == M1.rows16(18) => {
                Some(bar.color)
            },
            _ => None,
        })
        .collect();

    assert_eq!(drawn, faded);
}

/// The pixel Column Menu hangs from date's left edge at the body's top. Its
/// box is 54 cells wide, group by's 50-char adds line with a pad cell and a
/// border cell at each side, and 14 rows of 18 px tall.
///
/// One occluding bar in the raised surface spans the box, after the grid's
/// last run, so stoatty hides the cells under it. It goes out under no nudge,
/// since stoatty hides what it covers where it would stand under none. Each
/// line of the menu draws on a row of its own inside the border, two cells in,
/// and each rule one cell in. The selected entry fills its row inside the
/// border.
#[test]
fn the_column_menu_hangs_under_its_column_in_pixels() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    h.type_keys("l m");
    h.snapshot();
    let (x, top) = date_corner(&h);
    let (last_cell, menu_box) = run_and_menu_box(&h, "kai");
    let adds = "adds filter date == @2026-10-13";

    assert_eq!(
        (last_cell < menu_box, placed(&h)[menu_box].0, menu_px(&h)),
        (true, [0, 0], date_menu(x, top, 8, "@2026-10-13", adds)),
    );
}

/// A pixel Column Menu too wide to hang from rep's left edge in a frame 80
/// cells wide moves left until its 53-cell box ends at the frame's inner
/// right.
#[test]
fn a_pixel_column_menu_moves_left_to_end_inside_the_frame() {
    let mut h = shown_in_pixels_at(80, "sales.csv", SALES_CSV);
    h.type_keys("l l l l l l m");
    h.snapshot();
    let [_, right, ..] = frame_inner(&h);
    let (x, top) = (px_col(right - 53 * 9), grid_line(&h, 1, Some(0)));

    assert_eq!(
        menu_px(&h).0,
        [
            (RAISED, true, x, top, 53 * 16, 14 * 16),
            (LIST_SELECTED, false, x + 16, top + 36, 51 * 16, 16),
        ],
    );
}

/// A pixel Column Menu over a body of two rows ends at the body's bottom, its
/// top border on the first row and its heading on the second.
#[test]
fn a_pixel_column_menu_ends_at_the_bottom_of_a_short_body() {
    let h = themed(
        TestHarness::with_size(120, 9),
        DEFAULT_KEYMAP,
        "ermine_night",
    );
    let mut h = shown_as_pixel_table(h, "sales.csv", SALES_CSV);
    h.type_keys("l m");
    h.snapshot();
    let (x, top) = date_corner(&h);
    let body_rows = TableBox::of(M1, focused_area(&h), [0; 4], 1, false).body_rows;
    let heading = "date \u{b7} date \u{b7} 8 distinct".to_string();

    assert_eq!(
        (body_rows, menu_px(&h)),
        (
            2,
            (
                vec![(RAISED, true, x, top, 54 * 16, 2 * 16)],
                vec![(x + 32, top + 18, heading)],
            ),
        ),
    );
}

/// A pixel Column Menu over a result with no rows hangs from date's left edge
/// at the body's top as over rows. Its filters read `missing`, the cell no row
/// holds.
///
/// The no-rows message stands left of the box on the first body row. It goes
/// out before the box, as rows do, so a box over it hides it.
#[test]
fn a_pixel_column_menu_draws_over_a_result_with_no_rows() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    ran_query(&mut h, "filter qty > 100");
    h.type_keys("l m");
    h.snapshot();
    let (x, top) = date_corner(&h);
    let [.., left] = frame_inner(&h);
    let (message, menu_box) = run_and_menu_box(&h, "no rows");
    let no_rows = (px_col(left + 34), MUTED, false, "no rows".to_string());

    assert_eq!(
        (message < menu_box, menu_px(&h), grid_runs(&h, top)),
        (
            true,
            date_menu(x, top, 0, "missing", "adds filter missing date"),
            vec![no_rows],
        ),
    );
}

/// A pixel grid whose query keeps no rows says so on its first body row, muted,
/// from 34 px into the frame.
#[test]
fn a_pixel_grid_with_no_rows_says_so_past_its_lead() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    ran_query(&mut h, "filter qty > 100");
    let [.., left] = frame_inner(&h);

    assert_eq!(
        grid_runs(&h, grid_line(&h, 1, Some(0))),
        [(px_col(left + 34), MUTED, false, "no rows".to_string())],
    );
}

/// A pixel grid's column name too long for its column ends in U+2026 at the
/// column's right pad and leaves its marks off.
///
/// The column is the widest a column draws, 40 chars, so its name keeps 39 of
/// its 45 chars and the ellipsis, and its filter mark finds no room.
#[test]
fn a_long_pixel_column_name_ends_in_an_ellipsis_without_marks() {
    let name = "x".repeat(45);
    let mut h = shown_in_pixels("long.csv", &format!("{name},b\n1,2\n"));
    ran_query(&mut h, &format!("filter {name} == 1"));
    let look = TableBox::of(M1, focused_area(&h), [0; 4], 1, false);
    let ui = h.stoat.theme.type_scale(TypeRole::Ui);
    let column = |chars| i32::try_from(look.column_px(chars, ui)).expect("a column on screen");
    let [.., left] = frame_inner(&h);
    let b_end = left + 34 + column(40) + column(3) - 6;
    let b = px_col(b_end) - i16::try_from(text_run::advance_sixteenths(1, ui)).expect("a run");

    assert_eq!(
        grid_runs(&h, grid_line(&h, 1, None)),
        [
            (
                px_col(left + 34 + 6),
                CARET,
                true,
                format!("{}\u{2026}", "x".repeat(39)),
            ),
            (b, CARET, true, "b".to_string()),
        ],
    );
}

/// A pixel grid too narrow for every column scrolls its columns until the
/// cursor's is drawn whole, and writes back how many it shows.
///
/// At 60 cells the frame fits the columns from `order_id` through `revenue`,
/// and from `date` through `rep`.
#[test]
fn a_narrow_pixel_grid_scrolls_to_the_cursors_column() {
    let mut h = shown_in_pixels_at(60, "sales.csv", SALES_CSV);
    let ws = h.stoat.active_workspace_mut();
    ws.focused_table_mut().expect("a table").cursor = (0, 6);
    h.snapshot();
    let names: Vec<String> = grid_runs(&h, grid_line(&h, 1, None))
        .into_iter()
        .map(|run| run.3)
        .collect();
    let ws = h.stoat.active_workspace();
    let shown = ws.focused_table().expect("a table").viewport.1;

    assert_eq!(
        (names, shown),
        (
            ["date", "region", "product", "qty", "revenue", "rep"]
                .map(String::from)
                .to_vec(),
            6,
        ),
    );
}

/// A column wider than the pane shows cut to it once the cursor stands there,
/// in cells and in pixels.
///
/// Past the row numbers a 30 cell terminal holds 22 cells of the column, and 21
/// chars in pixels, the last of them U+2026.
#[test]
fn a_column_wider_than_the_pane_shows_cut() {
    let csv = format!("id,note\n1,{}\n", "n".repeat(60));
    let mut cells = shown_in_cells_at(30, "notes.csv", &csv);
    let mut pixels = shown_in_pixels_at(30, "notes.csv", &csv);
    for h in [&mut cells, &mut pixels] {
        h.type_keys("l");
        h.snapshot();
    }

    let cut = |chars: usize| format!("{}\u{2026}", "n".repeat(chars));
    let runs = [None, Some(0)].map(|row| grid_runs(&pixels, grid_line(&pixels, 1, row)));
    assert_eq!(
        (
            [3, 4].map(|y| field(&cells, y, 6..30).trim_end().to_string()),
            runs.map(|runs| runs.into_iter().map(|run| run.3).collect::<Vec<_>>()),
        ),
        (
            ["note string".to_string(), cut(21)],
            [vec!["note".to_string()], vec![cut(20)]],
        ),
    );
}

/// An unfocused pane's pixel grid fades its header band, its names, its cells,
/// and its row numbers toward the surface as the pane's colors do, and the
/// focused split beside it draws its own whole.
///
/// Row 3's number is the one `3` either pane draws.
#[test]
fn an_unfocused_pixel_grid_fades_with_its_pane() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    h.type_action("SplitDown()");
    h.snapshot();
    let drawn: Vec<[u8; 3]> = placed(&h)
        .into_iter()
        .filter_map(|(_, command)| match command {
            Command::Bar(bar) if bar.height == M1.rows16(20) => Some(bar.color),
            Command::TextRun(run) if ["order_id", "10241", "3"].contains(&run.text.as_str()) => {
                Some(run.color)
            },
            _ => None,
        })
        .collect();

    let whole = [HEADER_BAND, CARET, CELL_KEY, ROW_NUMBER];
    let faded = whole.map(|rgb| dim_rgb(rgb, SURFACE, 0.5));
    assert_eq!(drawn, [faded, whole].concat());
}

/// Inside stoatty the hairline under a cell grid's header takes the strip
/// rule's color, as the TableRaw board rules its header off.
#[test]
fn a_cell_grid_rules_its_header_off_in_the_strip_rules_color() {
    let h = shown_as_table(
        themed(TestHarness::default(), DEFAULT_KEYMAP, "ermine_night"),
        "sales.csv",
        SALES_CSV,
    );
    let header = i16::try_from(focused_area(&h).y + 3).expect("a header row") * 16;
    let hairlines: Vec<[u8; 3]> = decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|command| match command {
            Command::Bar(bar) if bar.height == 1 && bar.y == header + 15 => Some(bar.color),
            _ => None,
        })
        .collect();

    assert_eq!(hairlines, [HAIRLINE]);
}

/// A pixel tree of records stands its columns 8 px past its 34 px numbered
/// lead and then 8 px past each of its 260, 160, and 200 px columns, before
/// its `schema` column, as the StructRaw board sets them.
///
/// The header names the columns bold. The root row reads [`root_runs`] with no
/// number. A record's row leads with the record's number, steps its label 16 px
/// in, reads it in the text color, and draws no run for its open value. A key's
/// row steps its label 16 px further, in `ui.table.tree.key`, and reads its
/// type at the Small size in `ui.table.header.type` and its value in the number
/// color. Row 8 holds the second record.
#[test]
fn tree_columns_stand_at_the_board_offsets() {
    let h = shown_in_pixels("orders.json", ORDERS_JSON);
    let (ui, small) = (TypeRole::Ui, TypeRole::Small);
    let header = [(42, "path"), (310, "type"), (478, "value"), (686, "schema")]
        .map(|(x, name)| tree_run(&h, x, ui, true, CARET, name));

    assert_eq!(
        (
            tree_runs(&h, None),
            [0, 1, 2, 8].map(|row| lead_runs(&h, row)),
            [0, 1, 2].map(|row| tree_runs(&h, Some(row))),
        ),
        (
            header.to_vec(),
            [
                Vec::new(),
                row_number(&h, "1"),
                Vec::new(),
                row_number(&h, "2")
            ],
            [
                root_runs(&h),
                vec![
                    tree_run(&h, 58, ui, false, CARET, "\u{25be} [0]"),
                    tree_run(&h, 310, small, false, TREE_TYPE, "object \u{b7} 6 keys"),
                ],
                vec![
                    tree_run(&h, 74, ui, false, TREE_KEY, "  order_id"),
                    tree_run(&h, 310, small, false, TREE_TYPE, "number"),
                    tree_run(&h, 478, ui, false, CELL_INT, "10241"),
                ],
            ],
        ),
    );
}

/// A pixel tree row whose key some records lack ends in its schema note at the
/// Small size in `ui.table.tree.note`, 8 px past the 200 px value column.
#[test]
fn a_tree_schema_note_reads_small_in_yellow() {
    let h = shown_in_pixels("orders.json", ORDERS_JSON);
    let note = "\u{25b2} only in 2 of 3";

    assert_eq!(
        tree_runs(&h, Some(6)).pop(),
        Some(tree_run(&h, 686, TypeRole::Small, false, TREE_NOTE, note)),
    );
}

/// A focused pixel tree fills its cursor's 18 px row across the frame in
/// `ui.table.row.cursor` while no Path Column reads the row, from the first
/// record's row under the root row, and `j j j` moves the fill down to the
/// record's `customer`. The tree fills no row while its Query Editor holds the
/// keys.
#[test]
fn a_focused_pixel_tree_fills_its_cursor_row() {
    let mut h = shown_in_pixels_under(&cursor_theme(), "marked", "orders.json", ORDERS_JSON);
    let mut fills = vec![cursor_bars(&h)];
    for keys in ["j j j", "Tab"] {
        h.type_keys(keys);
        h.snapshot();
        fills.push(cursor_bars(&h));
    }

    assert_eq!(
        fills,
        [vec![cursor_row(&h, 1)], vec![cursor_row(&h, 4)], vec![]]
    );
}

/// A focused pixel tree with its cursor on a row a Path Column reads marks
/// each shown row of that column with an 18 px bar across the frame in
/// `ui.table.column.cursor`, its own row among them, and draws no row cursor.
///
/// With the cursor on the first record's `status`, the `status` rows of all
/// three records are marked, and the marks go while the Query Editor holds
/// the keys.
#[test]
fn a_pixel_tree_marks_the_rows_of_the_cursors_key() {
    let mut h = shown_in_pixels_under(&cursor_theme(), "marked", "orders.json", ORDERS_JSON);
    let mut fills = Vec::new();
    for keys in ["j j", "Tab"] {
        h.type_keys(keys);
        h.snapshot();
        fills.push(cursor_bars(&h));
    }

    let status = [3, 10, 16].map(|row| column_mark(&h, row));
    assert_eq!(fills, [status.to_vec(), vec![]]);
}

/// A pixel tree whose query keeps no rows says so on its first body row, muted,
/// from 34 px into the frame.
#[test]
fn a_pixel_tree_with_no_rows_says_so() {
    let mut h = shown_in_pixels("orders.json", ORDERS_JSON);
    ran_query(&mut h, "filter order_id > 99999");

    assert_eq!(
        tree_runs(&h, Some(0)),
        [tree_run(&h, 34, TypeRole::Ui, false, MUTED, "no rows")],
    );
}

/// A pixel tree in a frame too narrow for its columns cuts the column that
/// reaches the frame's inner right and draws none after it.
///
/// A 60 cell terminal's frame ends 32 px into the 200 px value column, so the
/// column's name and the coupon's value keep two chars and U+2026, and the
/// schema column draws neither its name nor the coupon's note.
#[test]
fn a_narrow_pixel_tree_cuts_its_columns_at_the_frame() {
    let h = shown_in_pixels_at(60, "orders.json", ORDERS_JSON);
    let (ui, small) = (TypeRole::Ui, TypeRole::Small);
    let header = [(42, "path"), (310, "type"), (478, "va\u{2026}")]
        .map(|(x, name)| tree_run(&h, x, ui, true, CARET, name));

    assert_eq!(
        (tree_runs(&h, None), tree_runs(&h, Some(6))),
        (
            header.to_vec(),
            vec![
                tree_run(&h, 74, ui, false, TREE_KEY, "  coupon"),
                tree_run(&h, 310, small, false, TREE_TYPE, "string"),
                tree_run(&h, 478, ui, false, TREE_STRING, "\"E\u{2026}"),
            ],
        ),
    );
}

/// A tree of records ends each value at its 200 px value column, room for 22
/// chars at the Ui size, so a longer value keeps 21 chars and U+2026 though
/// the frame runs on past the column.
#[test]
fn a_pixel_tree_s_value_ends_at_its_column_s_end() {
    let text = r#"[{"a": "abcdefghijklmnopqrstuvwxyz"}, {"a": "b"}]"#;
    let h = shown_in_pixels("letters.json", text);
    let (ui, small) = (TypeRole::Ui, TypeRole::Small);

    assert_eq!(
        tree_runs(&h, Some(2)),
        [
            tree_run(&h, 74, ui, false, TREE_KEY, "  a"),
            tree_run(&h, 310, small, false, TREE_TYPE, "string"),
            tree_run(
                &h,
                478,
                ui,
                false,
                TREE_STRING,
                "\"abcdefghijklmnopqrst\u{2026}"
            ),
        ],
    );
}

/// A pixel tree draws a leaf row's comment as one run at the Ui size in
/// `ui.text.disabled`, starting 8 px after the end of its value's run.
#[test]
fn a_comment_run_starts_eight_px_after_its_value() {
    let mut h = shown_in_pixels("ci.yaml", FORMATS_YAML);
    h.type_keys("j j l j l");
    h.snapshot();
    let [.., left] = frame_inner(&h);
    let (start, ui) = (px_col(left + 452), h.stoat.theme.type_scale(TypeRole::Ui));
    let value = "\"cargo test --workspace\"";
    let comment = start + after_value(value.len(), ui);
    let runs: Vec<_> = line_runs(&h, grid_line(&h, 1, Some(7)))
        .into_iter()
        .filter(|run| run.0 >= start)
        .collect();

    assert_eq!(
        runs,
        [
            (start, TREE_STRING, ui, false, value.to_string()),
            (comment, TREE_COMMENT, ui, false, "# all crates".to_string()),
        ],
    );
}

/// A pixel tree's comment cut short by its value column keeps its first char
/// and U+2026, and one with room for fewer than two chars is left out.
#[test]
fn a_pixel_comment_short_of_room_ends_in_an_ellipsis_or_is_left_out() {
    let [fits, full] = [17, 18].map(|chars| format!("\"{}\"", "a".repeat(chars)));
    let h = shown_in_pixels("list.jsonc", &commented_pair(&fits, &full));
    let [.., left] = frame_inner(&h);
    let (start, ui) = (px_col(left + 478), h.stoat.theme.type_scale(TypeRole::Ui));
    let runs = |row| -> Vec<TreeRun> {
        line_runs(&h, grid_line(&h, 1, Some(row)))
            .into_iter()
            .filter(|run| run.0 >= start)
            .collect()
    };
    let value = |text: &str| (start, TREE_STRING, ui, false, text.to_string());
    let comment = start + after_value(fits.len(), ui);

    assert_eq!(
        [2, 5].map(runs),
        [
            vec![
                value(&fits),
                (comment, TREE_COMMENT, ui, false, "/\u{2026}".to_string()),
            ],
            vec![value(&full)],
        ],
    );
}

/// The sixteenths from the start of a pixel tree row's value of `chars` chars
/// at `scale` to the start of the comment after it, the value's advance and
/// 8 px.
fn after_value(chars: usize, scale: u16) -> i16 {
    let advance = text_run::advance_sixteenths(chars, scale) + M1.px_cols(8);
    i16::try_from(advance).expect("an advance on screen")
}

/// A pixel tree draws a row's format note as one run at the Small size in
/// `ui.text.muted`, 16 px after the end of its value, and an open row, which
/// reads no value, starts the note 16 px into its value column.
#[test]
fn a_note_run_follows_its_value_by_sixteen_px() {
    let mut h = shown_in_pixels("theme.ron", FORMATS_RON);
    h.type_keys("j j l");
    h.snapshot();
    let [.., left] = frame_inner(&h);
    let start = px_col(left + 452);
    let [ui, small] = [TypeRole::Ui, TypeRole::Small].map(|role| h.stoat.theme.type_scale(role));
    let note = |col: i16, text: &str| (col, TREE_FORMAT_NOTE, small, false, text.to_string());

    assert_eq!(
        [3, 5].map(|row| runs_from(&h, start, row)),
        [
            vec![note(start + before_note(0, ui), "key is an enum variant")],
            vec![
                (start, TREE_VARIANT, ui, false, "Tucked".to_string()),
                note(start + before_note(6, ui), "unit variant"),
            ],
        ],
    );
}

/// A pixel tree draws a row's format note 16 px after the end of the comment
/// that follows its value, in a YAML stream's tree as in a lone record's.
#[test]
fn a_note_run_follows_a_comment_by_sixteen_px() {
    let mut h = shown_in_pixels("ci.yaml", COMMENTED_MERGE);
    h.type_keys("j j l");
    h.snapshot();
    let [.., left] = frame_inner(&h);
    let start = px_col(left + 452);
    let [ui, small] = [TypeRole::Ui, TypeRole::Small].map(|role| h.stoat.theme.type_scale(role));
    let comment = start + after_value(5, ui);

    assert_eq!(
        runs_from(&h, start, 3),
        [
            (start, TREE_NULL, ui, false, "*base".to_string()),
            (comment, TREE_COMMENT, ui, false, "# shared".to_string()),
            (
                comment + before_note(8, ui),
                TREE_FORMAT_NOTE,
                small,
                false,
                "keys merged in below".to_string(),
            ),
        ],
    );
}

/// A pixel note cut short by the frame's inner right keeps what fits and ends
/// in U+2026, and a value that fills its column leaves no room for one.
#[test]
fn a_pixel_note_short_of_room_ends_in_an_ellipsis_or_is_left_out() {
    let notes = |ones: usize| -> Vec<(i16, [u8; 3], String)> {
        let variant = ones_variant(ones);
        let h = shown_in_pixels("theme.ron", &format!("(v: {variant})\n"));
        let [.., left] = frame_inner(&h);
        let ui = h.stoat.theme.type_scale(TypeRole::Ui);
        let col = px_col(left + 452) + before_note(variant.len(), ui);
        runs_from(&h, col, 1)
            .into_iter()
            .map(|run| (run.0 - col, run.1, run.4))
            .collect()
    };

    assert_eq!(
        [18, 20].map(notes),
        [
            vec![(0, TREE_FORMAT_NOTE, "tuple\u{2026}".to_string())],
            Vec::new()
        ],
    );
}

/// A pixel tree of a query's rows draws a row's format note in its schema
/// column at the Small size in `ui.text.muted`, and a row with a schema note
/// draws that note there instead.
#[test]
fn a_pixel_list_tree_draws_a_note_in_its_schema_column() {
    let mut h = shown_in_pixels("ci.yaml", MERGED_TS);
    ran_query(&mut h, "at **.t");
    let [.., left] = frame_inner(&h);
    let small = TypeRole::Small;
    let schema = format!("\u{25b2} {MERGED_T_NOTE}");

    assert_eq!(
        [3, 4].map(|row| runs_from(&h, px_col(left + 686), row)),
        [
            vec![tree_run(&h, 686, small, false, TREE_NOTE, &schema)],
            vec![tree_run(&h, 686, small, false, TREE_FORMAT_NOTE, "from *a")],
        ],
    );
}

/// The sixteenths from the start of a pixel tree row's text of `chars` chars
/// at `scale` to the start of the format note after it, the text's advance
/// and 16 px.
fn before_note(chars: usize, scale: u16) -> i16 {
    let advance = text_run::advance_sixteenths(chars, scale) + M1.px_cols(16);
    i16::try_from(advance).expect("an advance on screen")
}

/// The runs on body row `row` of `h`'s pixel tree that start at the sixteenth
/// `start` or right of it, under a one-line query, in the order the scene
/// draws them.
fn runs_from(h: &TestHarness, start: i16, row: u16) -> Vec<TreeRun> {
    line_runs(h, grid_line(h, 1, Some(row)))
        .into_iter()
        .filter(|run| run.0 >= start)
        .collect()
}

/// A scrolled pixel tree draws its rows from its scroll under its root row,
/// which stays on the first body row. With the cursor on the tree's last row
/// the last body row reads the last record's last key. The viewport counts the
/// rows that scroll, so that body row's index is the viewport's height.
#[test]
fn a_scrolled_pixel_tree_draws_from_its_scroll() {
    let mut h = shown_in_pixels("orders.json", ORDERS_JSON);
    let ws = h.stoat.active_workspace_mut();
    ws.focused_table_mut().expect("a table").tree_cursor = 19;
    h.snapshot();
    let ws = h.stoat.active_workspace();
    let last = ws.focused_table().expect("a table").viewport.0;
    let (ui, small) = (TypeRole::Ui, TypeRole::Small);

    assert_eq!(
        (tree_runs(&h, Some(0)), tree_runs(&h, Some(last))),
        (
            root_runs(&h),
            vec![
                tree_run(&h, 74, ui, false, TREE_KEY, "  total"),
                tree_run(&h, 310, small, false, TREE_TYPE, "number"),
                tree_run(&h, 478, ui, false, CELL_INT, "77.50"),
            ],
        ),
    );
}

/// A pixel tree over a file with a problem steps each path 16 px further in,
/// the root's too, past the board's 8 px mark and its 8 px gap. The row of a
/// value the parse recovered draws its dot at the path column's left at the
/// Small size in the error color.
#[test]
fn a_recovered_pixel_tree_row_opens_with_a_red_dot() {
    let h = shown_in_pixels("tags.json", TAGS_JSON);
    let (ui, small) = (TypeRole::Ui, TypeRole::Small);

    assert_eq!(
        [0, 3].map(|row| tree_runs(&h, Some(row))),
        [
            vec![
                tree_run(&h, 58, ui, false, CARET, "\u{25be} $"),
                tree_run(&h, 310, small, false, TREE_TYPE, "array \u{b7} 2"),
            ],
            vec![
                tree_run(&h, 42, small, false, TREE_ERROR, "\u{25cf}"),
                tree_run(&h, 90, ui, false, TREE_KEY, "\u{25b8} tags"),
                tree_run(&h, 310, small, false, TREE_TYPE, "array \u{b7} 1"),
                tree_run(&h, 478, ui, false, TREE_NULL, "[\"a\"]"),
            ],
        ],
    );
}

/// A pixel tree of a lone record draws the record as its root row, typed by
/// the struct's name and tagged `struct`. A YAML stream draws no root row, so
/// its first document stands at the path column's left on the first body row,
/// tagged `doc`. Neither tree numbers a row in its lead.
#[test]
fn a_pixel_tree_draws_a_lone_record_and_a_stream_s_documents() {
    let ron = shown_in_pixels("theme.ron", "Theme(name: \"a\", dim: 0.5)\n");
    let yaml = shown_in_pixels("ci.yaml", "a: 1\n---\nb: 2\n");
    let (ui, small) = (TypeRole::Ui, TypeRole::Small);

    assert_eq!(
        [&ron, &yaml].map(|h| line_runs(h, grid_line(h, 1, Some(0)))),
        [
            vec![
                tree_run(&ron, 16, ui, false, CARET, "\u{25be} $"),
                tree_run(&ron, 274, small, false, TREE_TYPE, "Theme"),
                tag_run(&ron, 16, 3, TAG_STRUCT, "struct"),
            ],
            vec![
                tree_run(&yaml, 16, ui, false, CARET, "\u{25be} \u{2014}"),
                tree_run(&yaml, 274, small, false, TREE_TYPE, "document 1 of 2"),
                tag_run(&yaml, 16, 3, TAG_DOC, "doc"),
            ],
        ],
    );
}

/// A pixel tree's tag chip is a box 14 px tall with all four corners rounded
/// at 4 px, 2 px under its row's top and 4 px after its label's end, in its
/// tag scope's background, with its word 4 px inside it at the Small size in
/// the scope's foreground.
#[test]
fn a_tag_chip_stands_four_px_after_its_label_fourteen_px_tall() {
    let h = shown_in_pixels("theme.ron", FORMATS_RON);
    let [.., left] = frame_inner(&h);
    let top = grid_line(&h, 1, Some(0));
    let px = |chars, role| {
        let advance = text_run::advance_sixteenths(chars, h.stoat.theme.type_scale(role));
        (i32::from(advance) * 9 + 15) / 16
    };
    let chip = left + 16 + px(3, TypeRole::Ui) + 4;
    let end = chip + 4 + px(6, TypeRole::Small) + 4;
    let bars: Vec<_> = placed(&h)
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::Bar(bar) if (top..top + 18).contains(&px_top(bar.y, nudge)) => {
                let top = px_top(bar.y, nudge);
                Some((
                    bar.color,
                    bar.x,
                    top,
                    bar.width,
                    bar.height,
                    bar.radius,
                    bar.corners,
                ))
            },
            _ => None,
        })
        .collect();
    let small = h.stoat.theme.type_scale(TypeRole::Small);

    assert_eq!(
        (bars, line_runs(&h, top).pop()),
        (
            vec![(
                TAG_STRUCT_BOX,
                px_col(chip),
                top + 2,
                u16::try_from(px_col(end) - px_col(chip)).expect("a chip on screen"),
                M1.rows16(14),
                4,
                0,
            )],
            Some((
                px_col(chip + 4),
                TAG_STRUCT,
                small,
                false,
                "struct".to_string()
            )),
        ),
    );
}

/// A body row's chip follows its label, which steps in 16 px per level of
/// depth and past the root's, so the `enum` word on a field's row stands 8 px
/// past the advance of its label from 32 px in.
#[test]
fn a_body_row_s_chip_follows_its_indented_label() {
    let h = shown_in_pixels("theme.ron", FORMATS_RON);

    assert_eq!(
        line_runs(&h, grid_line(&h, 1, Some(5))).pop(),
        Some(tag_run(&h, 32, 8, TAG_ENUM, "enum")),
    );
}

/// An unfocused pane's pixel tree fades its tag chips' boxes and words toward
/// the surface as the pane's colors do.
///
/// The focused split opens the file in its structured text view, so the
/// unfocused pane draws the one chip. The single-pane chip test pins the
/// colors a focused tree draws.
#[test]
fn an_unfocused_pixel_tree_fades_its_tag_chips_with_its_pane() {
    let mut h = shown_in_pixels("theme.ron", "Theme(name: \"a\")\n");
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    h.type_action("SplitDown()");
    h.snapshot();
    let faded = [TAG_STRUCT_BOX, TAG_STRUCT].map(|rgb| dim_rgb(rgb, SURFACE, 0.5));
    let boxes = [TAG_STRUCT_BOX, faded[0]];
    let drawn: Vec<[u8; 3]> = placed(&h)
        .into_iter()
        .filter_map(|(_, command)| match command {
            Command::Bar(bar) if boxes.contains(&bar.color) => Some(bar.color),
            Command::TextRun(run) if run.text == "struct" => Some(run.color),
            _ => None,
        })
        .collect();

    assert_eq!(drawn, faded);
}

/// A pixel chip that ends on the path column's end still draws, and one 9 px
/// past it does not.
///
/// A lone record's tree ends its path column 266 px in, and a key's row at
/// depth 6 starts its label 128 px in. A 5-char key's `&anchor` chip ends at
/// 266 px, and a 6-char key's at 275 px.
#[test]
fn a_pixel_chip_that_ends_on_the_path_column_s_end_draws() {
    let text = "a:\n  b:\n    c:\n      d:\n        e:\n          f:\n            \
                ghijk: &x 1\n            ghijkl: &y 2\n";
    let mut h = shown_in_pixels("nest.yaml", text);
    for _ in 0..10 {
        h.type_action("TableExpand()");
    }
    h.snapshot();
    let [.., left] = frame_inner(&h);
    let path = |row| {
        let runs = line_runs(&h, grid_line(&h, 1, Some(row)));
        let end = px_col(left + 266);
        runs.into_iter()
            .filter(|run| run.0 < end)
            .collect::<Vec<_>>()
    };
    let key = |text| tree_run(&h, 128, TypeRole::Ui, false, TREE_KEY, text);

    assert_eq!(
        [7, 8].map(path),
        [
            vec![key("  ghijk"), tag_run(&h, 128, 7, TAG_ALIAS, "&anchor")],
            vec![key("  ghijkl")],
        ],
    );
}

/// A pixel chip whose background has no RGB value, such as `reset`, draws its
/// word with no box.
#[test]
fn a_pixel_chip_with_no_rgb_background_draws_no_box() {
    let src = format!(
        "{DEFAULT_KEYMAP}\ntheme plain inherits ermine_night {{ \
         ui.table.tree.tag.struct = {{ fg: \"#010203\", bg: reset }}; }}",
    );
    let h = shown_in_pixels_under(&src, "plain", "theme.ron", "Theme(name: \"a\")\n");
    let top = grid_line(&h, 1, Some(0));
    let boxes = placed(&h)
        .into_iter()
        .filter(|(nudge, command)| match command {
            Command::Bar(bar) => {
                bar.radius == 4 && (top..top + 18).contains(&px_top(bar.y, *nudge))
            },
            _ => false,
        })
        .count();

    assert_eq!(
        (boxes, line_runs(&h, top).pop()),
        (0, Some(tag_run(&h, 16, 3, [1, 2, 3], "struct"))),
    );
}

/// A pixel tree draws no chip after a label that leaves it no room inside the
/// path column, and the label keeps the whole column.
#[test]
fn a_pixel_tag_with_no_room_after_its_label_is_left_out() {
    let h = shown_in_pixels("theme.ron", "Theme(abcdefghijklmnopqrstuv: Panel(r: 1))\n");
    let top = grid_line(&h, 1, Some(1));
    let chips = placed(&h)
        .into_iter()
        .filter(|(nudge, command)| match command {
            Command::Bar(bar) => {
                bar.color == TAG_STRUCT_BOX && (top..top + 18).contains(&px_top(bar.y, *nudge))
            },
            _ => false,
        })
        .count();
    let (ui, small) = (TypeRole::Ui, TypeRole::Small);

    assert_eq!(
        (chips, line_runs(&h, top)),
        (
            0,
            vec![
                tree_run(
                    &h,
                    32,
                    ui,
                    false,
                    TREE_KEY,
                    "\u{25be} abcdefghijklmnopqrstuv"
                ),
                tree_run(&h, 274, small, false, TREE_TYPE, "Panel"),
            ],
        ),
    );
}

/// A pixel tree draws a tuple variant's value as a run per part, its name in
/// the variant color, its parentheses and its comma in the null color, and
/// its numbers in the int color, each at the advance of the chars before it.
/// The note `tuple variant` follows the last part.
#[test]
fn a_variant_value_draws_one_run_per_ink() {
    let mut h = shown_in_pixels("theme.ron", FORMATS_RON);
    h.type_keys("j j j l");
    h.snapshot();
    let [.., left] = frame_inner(&h);
    let (start, ui) = (px_col(left + 452), h.stoat.theme.type_scale(TypeRole::Ui));
    let small = h.stoat.theme.type_scale(TypeRole::Small);
    let runs: Vec<_> = line_runs(&h, grid_line(&h, 1, Some(6)))
        .into_iter()
        .filter(|run| run.0 >= start)
        .collect();
    let parts = [
        (0, TREE_VARIANT, "Drop"),
        (4, TREE_NULL, "("),
        (5, CELL_INT, "14"),
        (7, TREE_NULL, ", "),
        (9, CELL_INT, "32"),
        (11, TREE_NULL, ")"),
    ];
    let note = (
        start + before_note(12, ui),
        TREE_FORMAT_NOTE,
        small,
        false,
        "tuple variant".to_string(),
    );

    assert_eq!(
        runs,
        parts
            .map(|(chars, color, text)| {
                let advance = i16::try_from(text_run::advance_sixteenths(chars, ui))
                    .expect("an advance on screen");
                (start + advance, color, ui, false, text.to_string())
            })
            .into_iter()
            .chain([note])
            .collect::<Vec<_>>(),
    );
}

/// An unfocused pane's pixel tree fades each part of a variant's value, and
/// the comment and note after it, toward the surface as the pane's colors do.
///
/// The focused split opens the file in its structured text view, so only the
/// unfocused pane draws the value in faded colors. The single-pane value,
/// comment, and note tests pin the colors a focused tree draws.
#[test]
fn an_unfocused_pixel_tree_fades_a_variant_s_parts_comment_and_note_with_its_pane() {
    let mut h = shown_in_pixels("theme.ron", "Theme(\n    drop: Drop(14, 32), // d\n)\n");
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    h.type_action("SplitDown()");
    h.snapshot();
    let [name, punct, number, comment, note] = [
        TREE_VARIANT,
        TREE_NULL,
        CELL_INT,
        TREE_COMMENT,
        TREE_FORMAT_NOTE,
    ]
    .map(|rgb| dim_rgb(rgb, SURFACE, 0.5));
    let parts = [
        ("Drop", name),
        ("(", punct),
        ("14", number),
        (", ", punct),
        ("32", number),
        (")", punct),
        ("// d", comment),
        ("tuple variant", note),
    ];
    let drawn: Vec<(String, [u8; 3])> = placed(&h)
        .into_iter()
        .filter_map(|(_, command)| match command {
            Command::TextRun(run) if parts.contains(&(run.text.as_str(), run.color)) => {
                Some((run.text, run.color))
            },
            _ => None,
        })
        .collect();

    assert_eq!(drawn, parts.map(|(text, rgb)| (text.to_string(), rgb)));
}

/// A lone record's pixel tree leads 8 px and sets its path and type columns
/// 250 and 170 px wide, as the StructFormats board does, so its header reads
/// `path`, `type`, and `value` 16, 274, and 452 px in, with no `schema`. The
/// field `name` under the root row steps 16 px in and has no number.
#[test]
fn a_lone_record_tree_leads_eight_px_with_the_board_columns() {
    let h = shown_in_pixels("theme.ron", "Theme(name: \"a\", dim: 0.5)\n");
    let (ui, small) = (TypeRole::Ui, TypeRole::Small);
    let header = [(16, "path"), (274, "type"), (452, "value")]
        .map(|(x, name)| tree_run(&h, x, ui, true, CARET, name));

    assert_eq!(
        [None, Some(1)].map(|row| line_runs(&h, grid_line(&h, 1, row))),
        [
            header.to_vec(),
            vec![
                tree_run(&h, 32, ui, false, TREE_KEY, "  name"),
                tree_run(&h, 274, small, false, TREE_TYPE, "string"),
                tree_run(&h, 452, ui, false, TREE_STRING, "\"a\""),
            ],
        ],
    );
}

/// A press on a body cell, `product` on the third row, moves the cursor there
/// and gives the grid the keys, leaving the query in normal mode. Its release
/// over another cell moves nothing.
#[test]
fn a_press_on_a_cell_moves_the_cursor() {
    let mut h = shown_in_cells("sales.csv", SALES_CSV);
    h.type_keys("i");
    let down = mouse_event(MouseEventKind::Down(MouseButton::Left), 47, 6);
    let effect = h.stoat.update(down);
    h.stoat
        .update(mouse_event(MouseEventKind::Up(MouseButton::Left), 20, 5));

    assert_eq!(
        (effect, press_state(&h)),
        (
            UpdateEffect::Redraw,
            ((2, 3), None, TableFocus::Grid, "normal")
        ),
    );
}

/// A press on a body cell while the cell editor holds the keys gives them to
/// the grid, and the editor closes with nothing written, its editor and
/// buffer gone.
#[test]
fn a_press_on_a_cell_closes_the_cell_editor() {
    let mut h = shown_in_cells("sales.csv", SALES_CSV);
    h.type_keys("j l Enter");
    let input = focused_cell_edit(&h).input.clone();
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), 47, 6));
    h.settle();
    let ws = h.stoat.active_workspace();
    let table = ws.focused_table().expect("a table");

    assert_eq!(
        (
            (table.cursor, table.focus, h.stoat.focused_mode()),
            table.cell_edit.is_none(),
            ws.editors.contains_key(input.editor_id),
            ws.buffers.get(input.buffer_id).is_some(),
        ),
        (((2, 3), TableFocus::Grid, "normal"), true, false, false),
    );
}

/// The cell editor paints the text typed into it across its cell's slot, from
/// the cell before the cell's text, with its block cursor after it.
#[test]
fn the_cell_editor_paints_over_its_cell() {
    let mut h = shown_in_cells("sales.csv", SALES_CSV);
    h.type_keys("j l Enter");
    h.type_text("x");
    h.snapshot();
    let cursor = h.stoat.theme.cursor_style();
    let cell = &h.rendered_buffer()[(30, 5)];
    let block =
        cursor.bg.is_none_or(|bg| cell.bg == bg) && cell.modifier.contains(cursor.add_modifier);

    assert_eq!(
        (rows(&h, 6).swap_remove(5), block),
        (
            "   2         10242 2026-10-12x  west           ermine mug            9           126.00  rue"
                .to_string(),
            true,
        ),
    );
}

/// The cell editor hides its cell's value, so a text shorter than the value
/// stands alone in the slot, in a column of flush right numbers too. Every other
/// cell of the grid keeps its value.
#[test]
fn the_cell_editor_hides_the_value_under_it() {
    for (to_cell, value, edited) in [
        (
            "j l",
            "2026-10-12",
            "   2         10242 x            west           ermine mug            9           126.00  rue",
        ),
        (
            "j",
            "10242",
            "   2 x              2026-10-12  west           ermine mug            9           126.00  rue",
        ),
    ] {
        let mut h = shown_in_cells("sales.csv", SALES_CSV);
        let mut body = rows(&h, 14).split_off(4);
        body[1] = edited.to_string();

        let erase = "Backspace ".repeat(value.len());
        h.type_keys(&format!("{to_cell} Enter {erase}"));
        h.type_text("x");
        h.snapshot();

        assert_eq!(rows(&h, 14)[4..], body, "the editor over {value}");
    }
}

/// The cell editor shows a text longer than its cell's slot from its start while
/// the cursor fits, and past that with the cursor in the slot's last cells, both
/// cells of a wide char.
#[test]
fn the_cell_editor_follows_its_cursor_along_a_long_text() {
    let drawn = |note: &str, steps: &[&str]| -> Vec<(String, Vec<usize>)> {
        let mut h = shown_in_cells("notes.csv", &format!("id,note,qty\n1,{note},7\n"));
        let block = h.stoat.theme.cursor_style().bg.expect("a cursor color");
        steps
            .iter()
            .map(|keys| {
                h.type_keys(keys);
                h.snapshot();
                let slot = (13..55).map(|x| &h.rendered_buffer()[(x, 4)]);
                (
                    slot.clone().map(|cell| cell.symbol()).collect(),
                    slot.enumerate()
                        .filter_map(|(at, cell)| (cell.bg == block).then_some(at))
                        .collect(),
                )
            })
            .collect()
    };
    let shows = |text: &str, cursor: &[usize]| (text.to_owned(), cursor.to_vec());

    assert_eq!(
        drawn(LONG_NOTE, &["l Enter", "X Y Z", "Left Left", "Home"]),
        [
            shows(" a crack along its base and was sent back ", &[41]),
            shows("crack along its base and was sent backXYZ ", &[41]),
            shows("a crack along its base and was sent backXY", &[41]),
            shows("The lamp came with a crack along its base ", &[0]),
        ],
    );
    assert_eq!(
        drawn(&"漢字".repeat(15), &["l Enter", "Left", "Home"]),
        [
            shows(&format!(" {} ", "漢 字 ".repeat(10)), &[41]),
            shows(&format!("字 {}", "漢 字 ".repeat(10)), &[40, 41]),
            shows(&format!("{}漢 ", "漢 字 ".repeat(10)), &[0, 1]),
        ],
    );
}

/// The cell editor of a pixel grid shows the line that its caret stands on. A
/// line longer than the column shows from its start while the caret fits, and
/// past that with the caret on the column's last char.
#[test]
fn the_pixel_cell_editor_follows_its_caret_along_a_long_text() {
    let drawn = |note: &str, steps: &[&str]| -> Vec<(String, Option<i16>, Option<String>)> {
        let mut h = shown_in_pixels("notes.csv", &format!("id,note,qty\n1,{note},7\n"));
        let line = grid_line(&h, 1, Some(0));
        let (start, ..) = grid_runs(&h, line).swap_remove(1);
        let glyph = text_run::advance_sixteenths(1, h.stoat.theme.type_scale(TypeRole::Ui)) as i16;
        steps
            .iter()
            .map(|keys| {
                h.type_keys(keys);
                h.snapshot();
                let (blocks, mut covered) = caret_parts(&h);
                let text = grid_runs(&h, line)
                    .into_iter()
                    .find_map(|(col, .., text)| (col == start).then_some(text));
                (
                    text.expect("the editor's text"),
                    blocks.first().map(|(col, ..)| (col - start) / glyph),
                    covered.pop().map(|(.., ch)| ch),
                )
            })
            .collect()
    };
    let shows = |text: &str, caret, covered: Option<&str>| {
        (text.to_owned(), Some(caret), covered.map(str::to_owned))
    };

    assert_eq!(
        drawn(LONG_NOTE, &["l Enter", "X Y Z", "Left Left", "Home"]),
        [
            shows(" crack along its base and was sent back", 39, None),
            shows("ack along its base and was sent backXYZ", 39, None),
            shows("crack along its base and was sent backXY", 39, Some("Y")),
            shows("The lamp came with a crack along its bas", 0, Some("T")),
        ],
    );
    assert_eq!(
        drawn("\"first line\nsecond\"", &["l Enter", "Up"]),
        [shows("second", 6, None), shows("first line", 6, Some("l"))],
    );
}

/// The cell editor of a pixel grid fills its cell's box in the Query Editor's
/// surface and draws the typed text in the text color 6 px into the box, cut to
/// the chars of the column, with the caret over the char it stands on. The
/// grid draws no run of its own for the cell.
#[test]
fn the_cell_editor_draws_over_its_pixel_cell() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    h.type_keys("j l l Enter");
    h.type_text("xyz");
    h.type_keys("Left Left");
    h.snapshot();

    let line = grid_line(&h, 1, Some(1));
    let (_, x, top, width, height) = cursor_at(&h, 1, 2)[1];
    let fills: Vec<CursorBar> = placed(&h)
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::Bar(bar) if bar.color == QUERY_SURFACE && px_top(bar.y, nudge) == line => {
                Some((bar.color, bar.x, line, bar.width, bar.height))
            },
            _ => None,
        })
        .collect();
    let regions: Vec<GridRun> = grid_runs(&h, line)
        .into_iter()
        .filter(|(.., text)| text.starts_with("west"))
        .collect();
    let mut texts = [""; 7];
    texts[2] = "westxy";
    let typed = grid_row(&h, texts, [CARET; 7], false).swap_remove(2);
    let ui = h.stoat.theme.type_scale(TypeRole::Ui);
    let caret = typed.0 + i16::try_from(text_run::advance_sixteenths(5, ui)).expect("a col");
    let block = (
        caret,
        line + 1,
        text_run::advance_sixteenths(1, ui),
        M1.rows16(15),
    );

    assert_eq!(
        (fills, regions, caret_parts(&h)),
        (
            vec![(QUERY_SURFACE, x, top, width, height)],
            vec![typed],
            (vec![block], vec![(caret, line, "y".to_string())]),
        ),
    );
}

/// A press on the `date` header of the table in a split's right pane moves
/// the cursor to the column and opens the column's Column Menu, since a press
/// maps through the regions of its own pane.
#[test]
fn a_press_on_a_header_opens_its_menu() {
    let mut h = shown_in_cells("sales.csv", SALES_CSV);
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    h.settle();
    h.snapshot();
    let area = focused_area(&h);
    let effect = press(&mut h, area.x + 20, area.y + 3);

    assert_eq!(
        (effect, press_state(&h)),
        (
            UpdateEffect::Redraw,
            ((0, 1), Some(1), TableFocus::Menu, "normal")
        ),
    );
}

/// A table that drew at the boards' pixels and then in cells, as under a
/// theme with no plate colors, maps a press through its cells.
#[test]
fn a_press_after_a_cell_paint_maps_through_the_cells() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    h.stoat.stoatty = false;
    h.snapshot();
    press(&mut h, 47, 6);

    assert_eq!(press_state(&h).0, (2, 3));
}

/// A press on the third row's number closes the open Column Menu and moves the
/// cursor to the row, in the column the menu was open on.
#[test]
fn a_press_on_a_row_number_closes_the_menu() {
    let mut h = shown_in_cells("sales.csv", SALES_CSV);
    press(&mut h, 20, 3);
    h.snapshot();
    let effect = press(&mut h, 2, 6);

    assert_eq!(
        (effect, press_state(&h)),
        (
            UpdateEffect::Redraw,
            ((2, 1), None, TableFocus::Grid, "normal")
        ),
    );
}

/// A press on a pixel table lands on the cell under the pixel its pane's pool
/// reports, whichever grid cell the report carries.
///
/// With no report the middle of the pressed cell stands for the pixel. The
/// first cell whose middle lies in the region column, 6 px left of its text,
/// lands there although its left edge lies in the date column.
#[test]
fn a_pixel_press_maps_through_the_box() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    let (pool, area) = {
        let panes = &h.stoat.active_workspace().panes;
        let pane = panes.pane(panes.focus());
        (pane.index, pane.area)
    };
    let ([x, y], [_, below]) = (run_px(&h, 2, "south"), run_px(&h, 3, "south"));

    event_loop::deliver_window_event(
        &mut h.stoat,
        WindowIpcEvent::PoolMouse {
            window: 0,
            pool,
            kind: MouseKind::Press(IpcMouseButton::Left),
            col: area.x,
            row: area.y,
            cell_col: u16::try_from(x + 4).expect("a px in the pane"),
            cell_row: u16::try_from(y + 8).expect("a px in the pane"),
            mods: 0,
        },
    );
    let reported = press_state(&h).0;

    let cell_row = (0..area.height)
        .find(|row| (below..below + 18).contains(&(u32::from(*row) * 18 + 9)))
        .expect("a cell whose middle lies on the fourth row");
    let cell_col = u16::try_from((x - 2) / 9).expect("a cell in the pane");
    press(&mut h, area.x + cell_col, area.y + cell_row);

    assert_eq!([reported, press_state(&h).0], [(2, 2), (3, 2)]);
}

/// A press on a chip's close mark removes the chip's clause from the query,
/// and the strip lists the chips left.
///
/// The press on the last mark takes the sort, and the press on the filter's
/// mark then leaves the query empty.
#[test]
fn a_press_on_a_chip_close_removes_its_clause() {
    let mut h = shown_in_cells("sales.csv", SALES_CSV);
    ran_query(&mut h, "filter region == \"west\"\nsort {-revenue}");
    let mut seen = vec![query_chips(&h)];
    for strip in [3, 2] {
        let mark = *text_cols(&h, strip, "\u{d7}").last().expect("a close mark");
        press(&mut h, mark, strip);
        rerun(&mut h);
        seen.push(query_chips(&h));
    }

    let west = "region == \"west\"".to_string();
    assert_eq!(
        seen,
        [
            (
                "filter region == \"west\"\nsort {-revenue}".to_string(),
                vec![west.clone(), "\u{2193} revenue".to_string()],
            ),
            ("filter region == \"west\"".to_string(), vec![west]),
            (String::new(), vec![]),
        ],
    );
}

/// A press within 4 px of a pixel chip's close mark removes the chip's clause,
/// and a press 5 px off removes nothing.
#[test]
fn a_pixel_press_beside_a_close_mark_removes_its_clause() {
    let mut h = shown_in_pixels("sales.csv", SALES_CSV);
    ran_query(&mut h, "filter region == \"west\"\nsort {-revenue}");

    let [top, _, _, left] = frame_inner(&h);
    let px = |text: &str| sized_px(&h, TypeRole::Caption, text);
    let filter_mark = left + 8 + px("filter") + 6 + 6 + px("region == \"west\"") + 8;
    let sort_chip = filter_mark + px("\u{d7}") + 6 + 6 + 8 + px("sort") + 6;
    let sort_mark_end = sort_chip + 6 + px("\u{2193} revenue") + 8 + px("\u{d7}");
    let (two_lines, one_line) = (top + 45 + 12, top + 27 + 12);

    let mut texts = vec![];
    for at in [
        [filter_mark - 5, two_lines],
        [sort_mark_end + 3, two_lines],
        [filter_mark - 4, one_line],
    ] {
        pool_press(&mut h, at);
        rerun(&mut h);
        texts.push(query_chips(&h).0);
    }

    assert_eq!(
        texts,
        [
            "filter region == \"west\"\nsort {-revenue}",
            "filter region == \"west\"",
            "",
        ],
    );
}

/// A press on a half of a JSON table's view switch shows the table in that
/// half's layout, from the cell before the half's word to the cell after it.
/// A press on the half shown keeps the layout.
#[test]
fn a_press_on_the_table_word_switches_the_layout() {
    let mut h = shown_in_cells("orders.json", ORDERS_JSON);
    let (tree, table) = (text_cols(&h, 2, "tree")[0], text_cols(&h, 2, "table")[0]);
    let mut layouts = vec![layout(&h)];
    for col in [tree + 4, table - 1, tree + 4] {
        press(&mut h, col, 2);
        h.snapshot();
        layouts.push(layout(&h));
    }

    assert_eq!(
        layouts,
        [
            TableLayout::Tree,
            TableLayout::Tree,
            TableLayout::Grid,
            TableLayout::Tree,
        ],
    );
}

/// A press on a half of a pixel view switch shows the table in that half's
/// layout, from the first px of the `table` half's box to the last px of the
/// `tree` half's. A press on the half shown keeps the layout.
#[test]
fn a_pixel_press_on_a_view_word_switches_the_layout() {
    let mut h = shown_in_pixels("orders.json", ORDERS_JSON);
    let [top, _, _, left] = frame_inner(&h);
    let caption_px = |text| sized_px(&h, TypeRole::Caption, text);
    let tree = left + 8 + 8 + caption_px("view") + 6;
    let table = tree + 6 + caption_px("tree") + 6;

    let mut layouts = vec![layout(&h)];
    for x in [table - 1, table, table - 1] {
        pool_press(&mut h, [x, top + 27 + 12]);
        h.snapshot();
        layouts.push(layout(&h));
    }

    assert_eq!(
        layouts,
        [
            TableLayout::Tree,
            TableLayout::Tree,
            TableLayout::Grid,
            TableLayout::Tree,
        ],
    );
}

/// The focused table's cursor, the column its Column Menu is open on, the part
/// that takes its keys, and its query editor's mode.
fn press_state(h: &TestHarness) -> ((usize, usize), Option<usize>, TableFocus, &str) {
    let ws = h.stoat.active_workspace();
    let table = ws.focused_table().expect("a table");
    (
        table.cursor,
        table.menu.as_ref().map(|menu| menu.column),
        table.focus,
        ws.editors[table.query_editor].mode.as_str(),
    )
}

/// The px from the corner of `h`'s focused pane where the first run of `text`
/// on body row `row` of its pixel grid starts, and the px top of the row.
fn run_px(h: &TestHarness, row: u16, text: &str) -> [u32; 2] {
    let area = focused_area(h);
    let line = grid_line(h, 1, Some(row));
    let (col, ..) = grid_runs(h, line)
        .into_iter()
        .find(|run| run.3 == text)
        .expect("a run of the text on the row");
    let x = i32::from(col) * 9 / 16 - i32::from(area.x) * 9;
    let y = line - i32::from(area.y) * 18;
    [x, y].map(|px| u32::try_from(px).expect("a px in the pane"))
}

/// Delivers a left press that the pool of `h`'s focused pane reports at screen
/// px `[x, y]`.
fn pool_press(h: &mut TestHarness, [x, y]: [i32; 2]) {
    let (pool, area) = {
        let panes = &h.stoat.active_workspace().panes;
        let pane = panes.pane(panes.focus());
        (pane.index, pane.area)
    };
    let inside = |px: i32, cells: u16, cell: i32| {
        u16::try_from(px - i32::from(cells) * cell).expect("a px in the pane")
    };

    event_loop::deliver_window_event(
        &mut h.stoat,
        WindowIpcEvent::PoolMouse {
            window: 0,
            pool,
            kind: MouseKind::Press(IpcMouseButton::Left),
            col: area.x,
            row: area.y,
            cell_col: inside(x, area.x, 9),
            cell_row: inside(y, area.y, 18),
            mods: 0,
        },
    );
}

/// The focused table's query text and the labels of the chips its strip
/// lists.
fn query_chips(h: &TestHarness) -> (String, Vec<String>) {
    let ws = h.stoat.active_workspace();
    let table = ws.focused_table().expect("a table");
    let query = ws.buffers.get(table.query_buffer).expect("the query");
    let text = query.read().expect("poisoned").rope().to_string();
    let labels = table.chips.iter().map(|chip| chip.label.clone()).collect();
    (text, labels)
}

/// The layout `h`'s focused table shows its rows in.
fn layout(h: &TestHarness) -> TableLayout {
    h.stoat
        .active_workspace()
        .focused_table()
        .expect("a table")
        .layout
}

/// The screen columns where `text` starts on screen row `y` of `h`'s frame,
/// left to right.
fn text_cols(h: &TestHarness, y: u16, text: &str) -> Vec<u16> {
    let buf = h.rendered_buffer();
    let text: Vec<String> = text.chars().map(String::from).collect();
    let cells: Vec<&str> = (buf.area.left()..buf.area.right())
        .map(|x| buf[(x, y)].symbol())
        .collect();
    cells
        .windows(text.len())
        .zip(buf.area.left()..)
        .filter(|(window, _)| *window == text.as_slice())
        .map(|(_, x)| x)
        .collect()
}

/// The [`strip_parts`] that start left of the strip's hint, the pieces of its
/// chips.
fn strip_chips(h: &TestHarness, strip: i32) -> (Vec<StripRun>, Vec<StripBar>) {
    let (runs, bars) = strip_parts(h, strip);
    let hint = hint_col(&runs);
    (
        runs.into_iter().filter(|run| run.0 < hint).collect(),
        bars.into_iter().filter(|bar| bar.0 < hint).collect(),
    )
}

/// The [`strip_parts`] from the strip's hint on, the pieces against the
/// frame's right, in order from the left.
fn strip_end(h: &TestHarness, strip: i32) -> (Vec<StripRun>, Vec<StripBar>) {
    let (mut runs, mut bars) = strip_parts(h, strip);
    let hint = hint_col(&runs);
    runs.retain(|run| run.0 >= hint);
    bars.retain(|bar| bar.0 >= hint);
    runs.sort();
    bars.sort();
    (runs, bars)
}

/// Where the run of a chip strip's hint starts among `runs`.
fn hint_col(runs: &[StripRun]) -> i16 {
    runs.iter()
        .find_map(|run| run.3.starts_with("chips").then_some(run.0))
        .expect("the strip's hint")
}

/// The runs on the line and the bars in the band of the chip strip whose top
/// stands at px `strip` in `h`'s scene.
fn strip_parts(h: &TestHarness, strip: i32) -> (Vec<StripRun>, Vec<StripBar>) {
    let (mut runs, mut bars) = (vec![], vec![]);
    for (nudge, command) in placed(h) {
        match command {
            Command::TextRun(run) if px_top(run.row, nudge) == strip + 3 => {
                runs.push((run.col, run.scale, run.color, run.text));
            },
            Command::Bar(bar) if (strip..strip + 24).contains(&px_top(bar.y, nudge)) => {
                let top = px_top(bar.y, nudge);
                bars.push((bar.x, bar.width, top, bar.height, bar.color, bar.radius));
            },
            _ => {},
        }
    }
    (runs, bars)
}

/// A pixel chip box from px `x.start` to `x.end`, 16 px tall and 4 px under the
/// top of a strip at px `strip`, with 4 px corners in `color`.
fn chip_box(strip: i32, x: Range<i32>, color: [u8; 3]) -> StripBar {
    let width = u16::try_from(px_col(x.end) - px_col(x.start)).expect("a chip on screen");
    (px_col(x.start), width, strip + 4, M1.rows16(16), color, 4)
}

/// A pixel Capability Strip word's box from px `x.start` to `x.end`, 14 px
/// tall and 5 px under the top of a strip at px `strip`, with 4 px corners in
/// `color`.
fn word_box(strip: i32, x: Range<i32>, color: [u8; 3]) -> StripBar {
    let width = u16::try_from(px_col(x.end) - px_col(x.start)).expect("a word on screen");
    (px_col(x.start), width, strip + 5, M1.rows16(14), color, 4)
}

/// A [`StripRun`] of `text` from px `at` at the size `h`'s theme gives `role`.
fn sized_run(h: &TestHarness, role: TypeRole, at: i32, color: [u8; 3], text: &str) -> StripRun {
    let scale = h.stoat.theme.type_scale(role);
    (px_col(at), scale, color, text.to_string())
}

/// The px `text` advances at the size `h`'s theme gives `role`, up to a whole
/// px at a 9 px cell.
fn sized_px(h: &TestHarness, role: TypeRole, text: &str) -> i32 {
    let scale = h.stoat.theme.type_scale(role);
    let advance = text_run::advance_sixteenths(text.chars().count(), scale);
    (i32::from(advance) * 9 + 15) / 16
}

/// The px a pixel strip's whole Capability Strip spans at the Small size of
/// `h`'s theme, each word 4 px inside its box and each box 4 px from the next.
fn capabilities_px(h: &TestHarness) -> i32 {
    ["sort", "filter", "group", "join", "edit"]
        .map(|word| 4 + sized_px(h, TypeRole::Small, word) + 4)
        .into_iter()
        .reduce(|span, word| span + 4 + word)
        .expect("five words")
}

/// The runs that start left of the gutter's rule and the bars in the divider
/// color that `h`'s scene draws on the first `lines` lines of its pixel query.
///
/// The harness draws every type role at a full cell, so the runs part from the
/// query's text by where they start, not by their scale.
fn gutter_parts(h: &TestHarness, lines: i32) -> (Vec<GutterNumber>, Vec<GutterRule>) {
    let [top, _, _, left] = frame_inner(h);
    let on_lines = |row: i16, nudge| {
        let top_px = px_top(row, nudge);
        (top + 4..top + 4 + lines * 18).contains(&top_px)
    };
    let rule = px_col(left + 34);
    let (mut numbers, mut rules) = (vec![], vec![]);
    for (nudge, command) in placed(h) {
        match command {
            Command::TextRun(run) if run.col < rule && on_lines(run.row, nudge) => {
                let top_px = px_top(run.row, nudge);
                numbers.push((run.col, top_px, run.scale, run.text, run.color));
            },
            Command::Bar(bar) if bar.color == STRIP_LINE && on_lines(bar.y, nudge) => {
                rules.push((bar.x, px_top(bar.y, nudge), bar.width, bar.height));
            },
            _ => {},
        }
    }
    (numbers, rules)
}

/// The number `text` that a pixel query's gutter draws on query line `line` of
/// `h` in `color`, ending 26 px into the frame at the Small size.
fn gutter_number(h: &TestHarness, line: i32, text: &str, color: [u8; 3]) -> GutterNumber {
    let [top, _, _, left] = frame_inner(h);
    let small = h.stoat.theme.type_scale(TypeRole::Small);
    let advance = text_run::advance_sixteenths(text.len(), small);
    (
        px_col(left + 26) - advance as i16,
        top + 4 + line * 18,
        small,
        text.to_string(),
        color,
    )
}

/// The rule that a pixel query's gutter draws down query line `line` of `h`,
/// 1 px wide and 34 px into the frame.
fn gutter_rule(h: &TestHarness, line: i32) -> GutterRule {
    let [top, _, _, left] = frame_inner(h);
    (
        px_col(left + 34),
        top + 4 + line * 18,
        M1.cols(1),
        M1.rows16(18),
    )
}

/// Each bar that `h`'s scene draws on the first `lines` lines of its pixel
/// query, in the order the scene draws them.
fn line_bars(h: &TestHarness, lines: i32) -> Vec<QueryBar> {
    let [top, ..] = frame_inner(h);
    let on_lines = top + 4..top + 4 + lines * 18;
    placed(h)
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::Bar(bar) => {
                let y = px_top(bar.y, nudge);
                on_lines
                    .contains(&y)
                    .then_some((bar.x, y, bar.width, bar.height, bar.color))
            },
            _ => None,
        })
        .collect()
}

/// Each bar in the query caret's color in `h`'s scene, and each run in the
/// color of the char a caret covers.
fn caret_parts(h: &TestHarness) -> (Vec<CaretBlock>, Vec<CaretChar>) {
    let (mut blocks, mut chars) = (vec![], vec![]);
    for (nudge, command) in placed(h) {
        match command {
            Command::Bar(bar) if bar.color == CARET => {
                blocks.push((bar.x, px_top(bar.y, nudge), bar.width, bar.height));
            },
            Command::TextRun(run) if run.color == SURFACE => {
                chars.push((run.col, px_top(run.row, nudge), run.text));
            },
            _ => {},
        }
    }
    (blocks, chars)
}

/// The px of the frame inside the ring of `h`'s pixel table, top, right,
/// bottom, then left.
fn frame_inner(h: &TestHarness) -> [i32; 4] {
    let rings: Vec<_> = placed(h)
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::Panel(ring)
                if ring.style == BorderStyle::Dashed
                    || [QUERY_RING, DUCK_RING].contains(&ring.border) =>
            {
                Some(outer(&ring, nudge))
            },
            _ => None,
        })
        .collect();
    let [[top, right, bottom, left]] = rings[..] else {
        panic!("one frame ring, not {rings:?}");
    };
    [top + 1, right - 1, bottom - 1, left + 1]
}

/// The px top of a scene row `row` sixteenths of an 18 px row down, under
/// `nudge`.
fn px_top(row: i16, nudge: [i16; 2]) -> i32 {
    i32::from(row) * 18 / 16 + i32::from(nudge[1])
}

/// The sixteenths of a 9 px cell from the screen's left to px `px`.
fn px_col(px: i32) -> i16 {
    let col = M1.px_cols(u32::try_from(px).expect("a px on screen"));
    i16::try_from(col).expect("a column on screen")
}

/// The runs on the line whose top stands at screen px `line` in `h`'s scene,
/// from 34 px into its pixel table's frame on, in the order the scene draws
/// them.
fn grid_runs(h: &TestHarness, line: i32) -> Vec<GridRun> {
    let [.., left] = frame_inner(h);
    let lead = px_col(left + 34);
    placed(h)
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::TextRun(run) if px_top(run.row, nudge) == line && run.col >= lead => {
                Some((run.col, run.color, run.bold, run.text))
            },
            _ => None,
        })
        .collect()
}

/// The screen px top of the line of the header of `h`'s pixel grid, centered in
/// its 20 px band, or of its body row `row`, under a query of `query_lines`
/// lines.
fn grid_line(h: &TestHarness, query_lines: u32, row: Option<u16>) -> i32 {
    let area = focused_area(h);
    let look = TableBox::of(M1, area, [0; 4], query_lines, false);
    let top = row.map_or(look.header_top() + 1, |row| look.row_top(row));
    i32::from(area.y) * 18 + i32::try_from(top).expect("a line on screen")
}

/// The runs that `h`'s pixel grid draws `texts` in across the
/// [`SALES_COLUMNS`] at the Ui size, in `colors` and bold where `bold`.
///
/// The columns stand from 34 px into the frame, each as wide as its chars with
/// 6 px at each side. A text stands 6 px inside its column, and a number's ends
/// 6 px inside the column's right edge.
fn grid_row(h: &TestHarness, texts: [&str; 7], colors: [[u8; 3]; 7], bold: bool) -> Vec<GridRun> {
    let look = TableBox::of(M1, focused_area(h), [0; 4], 1, false);
    let ui = h.stoat.theme.type_scale(TypeRole::Ui);
    let [.., left] = frame_inner(h);
    let mut x = left + 34;
    SALES_COLUMNS
        .into_iter()
        .zip(texts)
        .zip(colors)
        .map(|(((_, chars, numeric), text), color)| {
            let width = i32::try_from(look.column_px(chars, ui)).expect("a column on screen");
            let advance = text_run::advance_sixteenths(text.chars().count(), ui);
            let col = match numeric {
                true => px_col(x + width - 6) - i16::try_from(advance).expect("a run on screen"),
                false => px_col(x + 6),
            };
            x += width;
            (col, color, bold, text.to_string())
        })
        .collect()
}

/// The runs from 34 px into the header line of `h`'s pixel grid, each with its
/// scale, as [`tree_runs`] reads them on a tree's header line, which a grid's
/// shares.
fn header_runs(h: &TestHarness) -> Vec<TreeRun> {
    tree_runs(h, None)
}

/// The runs a relation's pixel header draws for its column `chars` wide that
/// stands after columns of `before` chars, under a one-line query.
///
/// The name draws bold at the Ui size in the header's color, its DuckDB type
/// 5 px after it at the Small size in [`HEADER_TYPE`], and each of `marks`
/// 4 px after what it follows, bold at the Ui size. A column of numbers stands
/// them flush right, 6 px inside its right edge, and any other 6 px inside its
/// left.
fn tagged_column(
    h: &TestHarness,
    before: &[u16],
    chars: u16,
    numeric: bool,
    (name, tag): (&str, &str),
    marks: &[(&str, [u8; 3])],
) -> Vec<TreeRun> {
    let look = TableBox::of(M1, focused_area(h), [0; 4], 1, false);
    let ui = h.stoat.theme.type_scale(TypeRole::Ui);
    let small = h.stoat.theme.type_scale(TypeRole::Small);
    let px = |chars| i32::try_from(look.column_px(chars, ui)).expect("a column on screen");
    let gap = |board_px| i16::try_from(M1.cols(board_px)).expect("a gap on screen");
    let advance = |text: &str, scale| {
        let sixteenths = text_run::advance_sixteenths(text.chars().count(), scale);
        i16::try_from(sixteenths).expect("a run on screen")
    };

    let [.., left] = frame_inner(h);
    let x = left + 34 + before.iter().map(|&chars| px(chars)).sum::<i32>();
    let label = advance(name, ui)
        + gap(5)
        + advance(tag, small)
        + marks
            .iter()
            .map(|(mark, _)| gap(4) + advance(mark, ui))
            .sum::<i16>();
    let mut col = match numeric {
        true => px_col(x + px(chars) - 6) - label,
        false => px_col(x + 6),
    };

    let mut runs = vec![(col, CARET, ui, true, name.to_string())];
    col += advance(name, ui) + gap(5);
    runs.push((col, HEADER_TYPE, small, false, tag.to_string()));
    col += advance(tag, small);
    for &(mark, color) in marks {
        col += gap(4);
        runs.push((col, color, ui, true, mark.to_string()));
        col += advance(mark, ui);
    }
    runs
}

/// The runs on body row `row` of `h`'s pixel grid that start inside its column
/// `chars` wide standing after columns of `before` chars, under a one-line
/// query, and the col 6 px inside the column where a text flush left starts.
fn column_runs(h: &TestHarness, row: u16, before: &[u16], chars: u16) -> (Vec<TreeRun>, i16) {
    let look = TableBox::of(M1, focused_area(h), [0; 4], 1, false);
    let ui = h.stoat.theme.type_scale(TypeRole::Ui);
    let px = |chars| i32::try_from(look.column_px(chars, ui)).expect("a column on screen");
    let [.., left] = frame_inner(h);
    let x = left + 34 + before.iter().map(|&chars| px(chars)).sum::<i32>();

    let cols = px_col(x)..px_col(x + px(chars));
    let runs = tree_runs(h, Some(row))
        .into_iter()
        .filter(|run| cols.contains(&run.0))
        .collect();
    (runs, px_col(x + 6))
}

/// Runs of `parts` at the Ui size of `h`'s theme from col `col` on, each where
/// the one before it ends, as a pixel grid draws a cell's preview.
fn chained_runs(h: &TestHarness, mut col: i16, parts: &[(&str, [u8; 3])]) -> Vec<TreeRun> {
    let ui = h.stoat.theme.type_scale(TypeRole::Ui);
    parts
        .iter()
        .map(|&(text, color)| {
            let run = (col, color, ui, false, text.to_string());
            let advance = text_run::advance_sixteenths(text.chars().count(), ui);
            col += i16::try_from(advance).expect("a run on screen");
            run
        })
        .collect()
}

/// The runs in the 34 px lead of body row `row` of `h`'s pixel grid, under a
/// one-line query, in the order the scene draws them.
fn lead_runs(h: &TestHarness, row: u16) -> Vec<LeadRun> {
    let [.., left] = frame_inner(h);
    let (lead, line) = (px_col(left + 34), grid_line(h, 1, Some(row)));
    placed(h)
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::TextRun(run) if px_top(run.row, nudge) == line && run.col < lead => {
                Some((run.col, run.color, run.scale, run.bold, run.text))
            },
            _ => None,
        })
        .collect()
}

/// The lead of a pixel grid row whose number, with any mark before it, reads
/// `text`, one run at the Small size in `ui.table.row.number`, its right end 26
/// px into the frame.
fn row_number(h: &TestHarness, text: &str) -> Vec<LeadRun> {
    let [.., left] = frame_inner(h);
    let small = h.stoat.theme.type_scale(TypeRole::Small);
    let advance = text_run::advance_sixteenths(text.chars().count(), small);
    let col = px_col(left + 26) - i16::try_from(advance).expect("a run on screen");
    vec![(col, ROW_NUMBER, small, false, text.to_string())]
}

/// The bars of `h`'s scene in [`ROW_CURSOR_RGB`] or [`COLUMN_CURSOR_RGB`], in
/// the order the scene draws them.
fn cursor_bars(h: &TestHarness) -> Vec<CursorBar> {
    placed(h)
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::Bar(bar) if [ROW_CURSOR_RGB, COLUMN_CURSOR_RGB].contains(&bar.color) => {
                Some((
                    bar.color,
                    bar.x,
                    px_top(bar.y, nudge),
                    bar.width,
                    bar.height,
                ))
            },
            _ => None,
        })
        .collect()
}

/// The bars a focused pixel grid in `h` fills its cursor with on body row `row`
/// in the [`SALES_COLUMNS`] column `column`, under a one-line query.
///
/// The row's bar spans the frame's inner width, and the cell's spans its column
/// from edge to edge, 6 px pads included. Each is 18 px tall.
fn cursor_at(h: &TestHarness, row: u16, column: usize) -> Vec<CursorBar> {
    let look = TableBox::of(M1, focused_area(h), [0; 4], 1, false);
    let ui = h.stoat.theme.type_scale(TypeRole::Ui);
    let px = |chars| i32::try_from(look.column_px(chars, ui)).expect("a column on screen");
    let [.., left] = frame_inner(h);
    let x = left
        + 34
        + SALES_COLUMNS[..column]
            .iter()
            .map(|&(_, chars, _)| px(chars))
            .sum::<i32>();
    let end = x + px(SALES_COLUMNS[column].1);

    let (top, height) = (grid_line(h, 1, Some(row)), M1.rows16(18));
    let cell = u16::try_from(px_col(end) - px_col(x)).expect("a column on screen");
    vec![
        cursor_row(h, row),
        (COLUMN_CURSOR_RGB, px_col(x), top, cell, height),
    ]
}

/// The bar a focused pixel table in `h` fills its cursor's body row `row` with
/// across the frame's inner width, 18 px tall, under a one-line query.
fn cursor_row(h: &TestHarness, row: u16) -> CursorBar {
    let [_, right, _, left] = frame_inner(h);
    let inner = M1.px_cols(u32::try_from(right - left).expect("a frame on screen"));
    let top = grid_line(h, 1, Some(row));
    (ROW_CURSOR_RGB, px_col(left), top, inner, M1.rows16(18))
}

/// The bars of `h`'s scene in one of `colors` from the top of the first body
/// row of its pixel grid down, under a one-line query, in the order the scene
/// draws them.
///
/// A bar over the body leaves out the header's band, whose color the board
/// gives an open row's detail block too.
fn body_bars(h: &TestHarness, colors: &[[u8; 3]]) -> Vec<CursorBar> {
    let body = grid_line(h, 1, Some(0));
    placed(h)
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::Bar(bar) if colors.contains(&bar.color) && px_top(bar.y, nudge) >= body => {
                let top = px_top(bar.y, nudge);
                Some((bar.color, bar.x, top, bar.width, bar.height))
            },
            _ => None,
        })
        .collect()
}

/// Every run on the line whose top stands at screen px `line` in `h`'s scene,
/// in the order the scene draws them.
fn line_runs(h: &TestHarness, line: i32) -> Vec<TreeRun> {
    placed(h)
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::TextRun(run) if px_top(run.row, nudge) == line => {
                Some((run.col, run.color, run.scale, run.bold, run.text))
            },
            _ => None,
        })
        .collect()
}

/// The bar a focused pixel tree in `h` marks its body row `row` with when the
/// row reads the cursor's column, placed as [`cursor_row`] places the cursor's
/// row but in [`COLUMN_CURSOR_RGB`].
fn column_mark(h: &TestHarness, row: u16) -> CursorBar {
    let (_, x, top, width, height) = cursor_row(h, row);
    (COLUMN_CURSOR_RGB, x, top, width, height)
}

/// The left edge of the date column of `h`'s pixel grid, in sixteenths from
/// the screen's left, and the screen px top of its first body row, under a
/// one-line query.
fn date_corner(h: &TestHarness) -> (i16, i32) {
    let look = TableBox::of(M1, focused_area(h), [0; 4], 1, false);
    let ui = h.stoat.theme.type_scale(TypeRole::Ui);
    let order_id = look.column_px(SALES_COLUMNS[0].1, ui);
    let [.., left] = frame_inner(h);
    let date = left + 34 + i32::try_from(order_id).expect("a column on screen");
    (px_col(date), grid_line(h, 1, Some(0)))
}

/// The bars of `h`'s scene in [`RAISED`] or [`LIST_SELECTED`], a pixel Column
/// Menu's box and its selected entry, then the runs inside the first of them
/// that go out after it, each in the order the scene draws them.
fn menu_px(h: &TestHarness) -> (Vec<MenuBar>, Vec<MenuRun>) {
    let (mut bars, mut runs): (Vec<MenuBar>, Vec<MenuRun>) = (Vec::new(), Vec::new());
    for (nudge, command) in placed(h) {
        match command {
            Command::Bar(bar) if [RAISED, LIST_SELECTED].contains(&bar.color) => {
                let top = px_top(bar.y, nudge);
                bars.push((bar.color, bar.occludes, bar.x, top, bar.width, bar.height));
            },
            Command::TextRun(run) => {
                let top = px_top(run.row, nudge);
                let inside = bars.first().is_some_and(|&(_, _, x, y, width, height)| {
                    let right = x + i16::try_from(width).expect("a box on screen");
                    let bottom = y + i32::from(height) * 18 / 16;
                    (x..right).contains(&run.col) && (y..bottom).contains(&top)
                });
                if inside {
                    runs.push((run.col, top, run.text));
                }
            },
            _ => {},
        }
    }
    (bars, runs)
}

/// Where `h`'s scene draws its first run of `text` and its pixel Column Menu's
/// box, the first bar in [`RAISED`], as positions in the scene's draw order.
fn run_and_menu_box(h: &TestHarness, text: &str) -> (usize, usize) {
    let scene = placed(h);
    let at = |found: &dyn Fn(&Command) -> bool| {
        let at = scene.iter().position(|(_, command)| found(command));
        at.expect("a command in the scene")
    };
    let run = at(&|command| matches!(command, Command::TextRun(run) if run.text == text));
    let menu_box = at(&|command| matches!(command, Command::Bar(bar) if bar.color == RAISED));
    (run, menu_box)
}

/// What [`menu_px`] reads for a pixel Column Menu on the date column of
/// [`SALES_CSV`] whose box's top-left corner stands at `x` and screen px `top`,
/// with its first entry selected.
///
/// Its heading counts `distinct` values, its filters read `value`, and its last
/// row reads `adds`. The box is 54 cells wide and 14 rows tall.
fn date_menu(
    x: i16,
    top: i32,
    distinct: usize,
    value: &str,
    adds: &str,
) -> (Vec<MenuBar>, Vec<MenuRun>) {
    let heading = format!("date \u{b7} date \u{b7} {distinct} distinct");
    let (equal, not_equal) = (format!("=  {value}"), format!("\u{2260}  {value}"));
    let rule = "\u{2500}".repeat(52);
    let lines = [
        heading.as_str(),
        &equal,
        &not_equal,
        "contains \u{2026}",
        "in ( pick values \u{2026} )",
        &rule,
        "sort \u{25b2}",
        "sort \u{25bc}",
        "group by date",
        "hide column",
        &rule,
        adds,
    ];
    let runs = lines.into_iter().zip(1..).map(|(text, row)| {
        let col = if text == rule { x + 16 } else { x + 32 };
        (col, top + 18 * row, text.to_string())
    });

    let bars = vec![
        (RAISED, true, x, top, 54 * 16, 14 * 16),
        (LIST_SELECTED, false, x + 16, top + 36, 52 * 16, 16),
    ];
    (bars, runs.collect())
}

/// The runs from 34 px into `h`'s pixel tree on the line of its header, or of
/// its body row `row`, under a one-line query, in the order the scene draws
/// them.
fn tree_runs(h: &TestHarness, row: Option<u16>) -> Vec<TreeRun> {
    let [.., left] = frame_inner(h);
    let (lead, line) = (px_col(left + 34), grid_line(h, 1, row));
    placed(h)
        .into_iter()
        .filter_map(|(nudge, command)| match command {
            Command::TextRun(run) if px_top(run.row, nudge) == line && run.col >= lead => {
                Some((run.col, run.color, run.scale, run.bold, run.text))
            },
            _ => None,
        })
        .collect()
}

/// A run of `text` that `h`'s pixel tree draws `x` px into its frame, at the
/// size `h`'s theme gives `role`, bold where `bold`, in `color`.
fn tree_run(
    h: &TestHarness,
    x: i32,
    role: TypeRole,
    bold: bool,
    color: [u8; 3],
    text: &str,
) -> TreeRun {
    let [.., left] = frame_inner(h);
    let scale = h.stoat.theme.type_scale(role);
    (px_col(left + x), color, scale, bold, text.to_string())
}

/// The run of the word `tag` in the chip after a pixel tree row's label of
/// `chars` chars that starts `x` px into `h`'s frame, in `color`.
///
/// The chip starts 4 px after the label's advance at the Ui size, and its
/// word stands 4 px inside it at the Small size.
fn tag_run(h: &TestHarness, x: i32, chars: usize, color: [u8; 3], tag: &str) -> TreeRun {
    let ui = h.stoat.theme.type_scale(TypeRole::Ui);
    let label = (i32::from(text_run::advance_sixteenths(chars, ui)) * 9 + 15) / 16;
    tree_run(h, x + label + 8, TypeRole::Small, false, color, tag)
}

/// The runs of the root row of `h`'s pixel tree over [`ORDERS_JSON`], its open
/// `$` at the path column's left and its type of an array of the 3 records.
fn root_runs(h: &TestHarness) -> Vec<TreeRun> {
    vec![
        tree_run(h, 42, TypeRole::Ui, false, CARET, "\u{25be} $"),
        tree_run(h, 310, TypeRole::Small, false, TREE_TYPE, "array \u{b7} 3"),
    ]
}

/// The focused table's open cell editor.
fn focused_cell_edit(h: &TestHarness) -> &CellEdit {
    h.stoat
        .active_workspace()
        .focused_table()
        .and_then(|table| table.cell_edit.as_ref())
        .expect("an open cell editor")
}
