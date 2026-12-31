//! Renders stoat fixtures headlessly on the `ermine_night` theme and checks
//! that their frames show the Ermine colors.
//!
//! A scene is 160 by 50 cells at font 15, which fills 1440 by 900 pixels, the
//! size of an Ermine design board. A check reads the color that most pixels of
//! a region hold. A glyph covers less of a text cell than its background does,
//! so the dominant color of a cell is its background.
//!
//! The token constants restate the `ermine_night` theme block in config.stcfg.

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use stoatty_bin::{
    config,
    headless::{HeadlessSession, Scene, Snapshot, script},
};
use stoatty_render::render;
use tempfile::TempDir;

#[path = "support/scene.rs"]
mod support;

const COLS: u16 = 160;
const ROWS: u16 = 50;
const FONT_SIZE: u32 = 15;

/// The px a status row's elements draw above their grid row, which centers
/// them in the 24 px status band. The island stops twice this far above the
/// status row, where the band's ground starts.
const STATUS_ROW_PAD: u32 = 3;

/// The px the tab bar's elements draw below its grid row, which centers them
/// in the 32 px tab bar band. The island under the bar starts twice this far
/// below the bar's row, where the band ends.
const TAB_BAR_PAD: u32 = 7;

/// The px the active tab's pill stands outside the bar's row at the top and
/// the bottom inside the band, which makes the pill 22 px on the 18 px row.
const TAB_PILL_OUTSET: u32 = 2;

const ACCENT: [u8; 3] = [0x7f, 0xb0, 0xff];
const BASE: [u8; 3] = [0x17, 0x19, 0x1e];
const TRAY: [u8; 3] = [0x14, 0x16, 0x19];
const CHROME: [u8; 3] = [0x12, 0x14, 0x18];
const GROUND: [u8; 3] = [0x0c, 0x0e, 0x11];
const HOVER: [u8; 3] = [0x2c, 0x30, 0x39];
const OVERLAY: [u8; 3] = [0x25, 0x28, 0x30];
const RAISED: [u8; 3] = [0x1e, 0x21, 0x27];
const HATCH: [u8; 3] = [0x1b, 0x1d, 0x22];
const BAR_TRACK: [u8; 3] = [0x26, 0x2a, 0x32];
const FOLD_BUTTON: [u8; 3] = [0x1f, 0x2a, 0x3d];
const TEXT: [u8; 3] = [0xdf, 0xe2, 0xe8];
const TEXT_DIM: [u8; 3] = [0xa3, 0xa9, 0xb5];
const HAIRLINE: [u8; 3] = [0x2e, 0x32, 0x3b];
const DIVIDER: [u8; 3] = [0x22, 0x25, 0x2b];
const SOFT_RULE: [u8; 3] = [0x2a, 0x2e, 0x36];
const NUMBER: [u8; 3] = [0xf2, 0xa8, 0x69];
const STRONG: [u8; 3] = [0x3e, 0x43, 0x4e];
const TINT_ACCENT: [u8; 3] = [0x22, 0x30, 0x49];
const TINT_INTERNAL: [u8; 3] = [0x1b, 0x2a, 0x2d];
/// The box of a Parsed Cmd's Kind Chip, which `ui.run.kind` gives the tint of
/// the internal Source Tag.
const KIND_TINT: [u8; 3] = TINT_INTERNAL;
const TINT_SPECIAL: [u8; 3] = [0x2a, 0x22, 0x36];
const TINT_SUCCESS: [u8; 3] = [0x1d, 0x2a, 0x1f];
const TINT_FILTER: [u8; 3] = [0x29, 0x25, 0x1b];
const TINT_SORT: [u8; 3] = [0x1d, 0x24, 0x33];
/// The ground of a step chip and of its query line, which `ui.table.chip.step`
/// takes from `tint_step`.
const TINT_STEP: [u8; 3] = [0x22, 0x20, 0x2b];
const SPECIAL: [u8; 3] = [0xc5, 0x9a, 0xf0];
const DANGER: [u8; 3] = [0xf2, 0x77, 0x7f];
const SUCCESS: [u8; 3] = [0x8f, 0xd1, 0x8a];
const WARNING: [u8; 3] = [0xe8, 0xbd, 0x6a];
const WASH: [u8; 3] = [0x2a, 0x3c, 0x5a];
const TAB_WASH: [u8; 3] = [0x24, 0x35, 0x52];
const CURSOR_SECONDARY: [u8; 3] = [0x8a, 0x90, 0x9c];
const CURSOR_LINE: [u8; 3] = [0x1b, 0x1e, 0x24];
/// The cursor line's fill in an editor that shows a data file,
/// `ui.cursorline.data`.
const DATA_CURSOR_LINE: [u8; 3] = [0x1c, 0x22, 0x30];
/// A key's quotes in Structured Text, `syntax.property.quote.data`, dimmer
/// than the key's [`ACCENT`].
const KEY_QUOTE: [u8; 3] = [0x4d, 0x6a, 0x94];
/// A string's quotes in Structured Text, `syntax.string.quote.data`, dimmer
/// than the string's [`SUCCESS`].
const STRING_QUOTE: [u8; 3] = [0x5f, 0x8a, 0x5c];
/// The ground under a problem's text, `ui.diagnostic.error.ground`.
const ERROR_GROUND: [u8; 3] = [0x3a, 0x1e, 0x22];
/// The ground under a value a hosted filter tests, `ui.data.ground.tested`.
const GROUND_TESTED: [u8; 3] = [0x3a, 0x32, 0x20];
/// The ground under a value a hosted `set` previews, `ui.data.ground.written`.
const GROUND_WRITTEN: [u8; 3] = [0x25, 0x40, 0x2a];
/// The ground under the value a Value Menu acts on, `ui.data.ground.picked`.
const GROUND_PICKED: [u8; 3] = [0x2a, 0x3a, 0x52];
/// A changed cell's box in a table diff's HEAD grid, `diff.data.cell.removed`.
const CELL_REMOVED: [u8; 3] = [0x4a, 0x23, 0x28];
/// A changed cell's box in a table diff's working grid, `diff.data.cell.added`.
const CELL_ADDED: [u8; 3] = [0x25, 0x40, 0x2a];
/// The ground of a dropped row in a table diff's HEAD grid,
/// `diff.data.row.removed`.
const ROW_REMOVED: [u8; 3] = [0x24, 0x19, 0x1c];
/// The ground of an added row in a table diff's working grid,
/// `diff.data.row.added`.
const ROW_ADDED: [u8; 3] = [0x17, 0x21, 0x19];
/// An indent guide's bar, `ui.virtual.indent_guide`.
const INDENT_GUIDE: [u8; 3] = [0x27, 0x2b, 0x33];
/// A quiet line-end note, such as a container's size, `ui.text.disabled`.
const QUIET_NOTE: [u8; 3] = [0x5b, 0x61, 0x6d];
const READONLY_FRAME: [u8; 3] = [0x8a, 0x76, 0x50];
/// The solid ring of a DuckDB relation's table, `ui.table.frame.duck`.
const DUCK_FRAME: [u8; 3] = [0x2f, 0x5a, 0x61];
/// A table header's DuckDB Type Tag, `ui.table.header.type`.
const TYPE_TAG: [u8; 3] = [0x5b, 0x61, 0x6d];
const TABLE_QUERY: [u8; 3] = [0x14, 0x16, 0x19];
/// [`TABLE_QUERY`] in a pane without the keys, whose colors blend 14 percent
/// toward [`BASE`] as `ui.inactive_dim` sets.
const FADED_TABLE_QUERY: [u8; 3] = [0x14, 0x16, 0x1a];
const TABLE_CURSOR_ROW: [u8; 3] = [0x1c, 0x1f, 0x25];
const SELECT: [u8; 3] = [0x23, 0x32, 0x4a];
const TINT_OURS: [u8; 3] = [0x18, 0x24, 0x1b];
/// The tint of a `set` step's chip and query line, which `ui.table.chip.set`
/// takes from the ours tint.
const TINT_SET: [u8; 3] = TINT_OURS;
/// The tint of an `into` step's chip and query line, which
/// `ui.table.chip.sink` takes from the ours tint.
const TINT_SINK: [u8; 3] = TINT_OURS;
const TINT_THEIRS: [u8; 3] = [0x23, 0x1d, 0x2e];
const TINT_CONFLICT: [u8; 3] = [0x2a, 0x1b, 0x1d];
const MERGED_HEAD: [u8; 3] = [0x1b, 0x1d, 0x22];
const CHIP_CONFLICT: [u8; 3] = [0x33, 0x20, 0x1f];
const CONFLICT: [u8; 3] = [0xf5, 0x9a, 0xa0];
const TINT_MERGE: [u8; 3] = [0x2a, 0x1d, 0x21];
const INFO: [u8; 3] = [0x6c, 0xc7, 0xd6];
const MUTED: [u8; 3] = [0x83, 0x8a, 0x98];
const BLAME_SURFACE: [u8; 3] = [0x14, 0x16, 0x1a];
const BLAME_SELECTED: [u8; 3] = [0x1b, 0x22, 0x30];
const BLAME_AGE_1: [u8; 3] = [0x4f, 0x5a, 0x6e];
const BLAME_AGE_2: [u8; 3] = [0x5d, 0x79, 0xa8];
const BLAME_AGE_4: [u8; 3] = [0xa9, 0xc8, 0xff];
const TINT_WARNING: [u8; 3] = [0x2e, 0x2a, 0x1e];
const STRIP_TEXT: [u8; 3] = [0x3a, 0x3f, 0x49];

/// [`BASE`] under the boards' modal overlay, `rgba(8,9,11,0.45)`, as the
/// renderer blends it. The exact blend is #101215, and the headless adapter
/// rounds the red channel a level up.
const SCRIM_BASE: [u8; 3] = [0x11, 0x12, 0x15];

/// [`GROUND`] under the boards' modal overlay, as the renderer blends it. The
/// exact blend is #0a0c0e, and the headless adapter rounds the red channel a
/// level up.
const SCRIM_GROUND: [u8; 3] = [0x0b, 0x0c, 0x0e];

/// The primary cursor's opaque block, the terminal palette's cursor color. The
/// color comes from stoatty's own palette rather than a theme scope.
const CURSOR_PRIMARY: [u8; 3] = [0xdf, 0xe2, 0xe8];

/// The minimap's viewport band, the accent at 18 percent over the surface. The
/// band draws over the strip's runs, so a run under it takes the same 18
/// percent of the accent.
const BAND_FILL: [u8; 3] = [0x2a, 0x34, 0x47];

/// A diff strip's gray text under the viewport band.
const BAND_STRIP_TEXT: [u8; 3] = [0x46, 0x53, 0x6a];

/// [`SUCCESS`] under the viewport band, as an added Change Mark draws there.
const BAND_MARK_ADDED: [u8; 3] = [0x8c, 0xcb, 0x9f];

/// [`DANGER`] under the viewport band, as a removed Change Mark draws there.
const BAND_MARK_REMOVED: [u8; 3] = [0xdd, 0x81, 0x96];

/// [`CONFLICT`] under the viewport band, as a conflict view's mark draws
/// there.
const BAND_MARK_CONFLICT: [u8; 3] = [0xe0, 0x9e, 0xb1];

/// The wait for rust-analyzer to load the fixture crate and answer, the bound
/// the live LSP tests allow.
const LSP_DEADLINE: Duration = Duration::from_secs(90);

/// A pixel rectangle as `(x, y, width, height)`.
type PixelRect = (u32, u32, u32, u32);

/// The normal-mode chip fills with the accent, and a blank text cell fills
/// with the base surface.
///
/// The boards draw a 16 by 34 px chip on the 18 px row. Its box is the five
/// cells from column 1. The status row draws [`STATUS_ROW_PAD`] px up in its
/// band. The chip stands one pixel inside that row's top and bottom, five
/// inside the box's start, and six inside its end.
///
/// The checks read the pixel row or column on each side of each edge, ground
/// outside and accent inside. An edge one pixel off then fails a check. The
/// column checks read the rows between the chip's 4 px corners.
#[test]
fn the_basic_diff_scene_draws_on_the_ermine_palette() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "basic-diff", "unstaged.txt", "");

    let (x, row_top, width, height) = cell_rect(2, ROWS - 1, 1, 1);
    let y = row_top - STATUS_ROW_PAD;
    expect_region(
        &shot,
        &mut home,
        (x, y + 1, width, height - 2),
        ACCENT,
        "mode_chip",
    );
    for (row, want, what) in [
        (y, GROUND, "mode_chip_top"),
        (y + 1, ACCENT, "mode_chip_top_row"),
        (y + height - 2, ACCENT, "mode_chip_bottom_row"),
        (y + height - 1, GROUND, "mode_chip_bottom"),
    ] {
        expect_region(&shot, &mut home, (x, row, width, 1), want, what);
    }

    let (start, ..) = cell_rect(1, ROWS - 1, 1, 1);
    let (end, ..) = cell_rect(6, ROWS - 1, 1, 1);
    for (column, want, what) in [
        (start + 4, GROUND, "mode_chip_start"),
        (start + 5, ACCENT, "mode_chip_first_column"),
        (end - 7, ACCENT, "mode_chip_last_column"),
        (end - 6, GROUND, "mode_chip_end"),
    ] {
        let rect = (column, y + 5, 1, height - 10);
        expect_region(&shot, &mut home, rect, want, what);
    }

    expect_region(
        &shot,
        &mut home,
        cell_rect(80, 11, 1, 1),
        BASE,
        "blank_text_cell",
    );
}

/// The modified row's git lanes sit left of its number, the hunk lane in the
/// modified color and the state lane in the unstaged color, one pixel apart.
///
/// The pane starts one column in, past the window's chrome margin. At 9-pixel
/// cells the hunk lane's 6/16 snaps to the first three pixel columns of that
/// cell, the boards' 3 px. The state lane starts one sixteenth later, which
/// leaves the fourth column on the base surface and takes the fifth to the
/// seventh. The tab bar's band takes rows 0 and 1, so the changed row is row
/// 5, `4 four changed`.
#[test]
fn the_gutter_draws_the_hunk_and_state_lanes_left_of_the_number() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "basic-diff", "unstaged.txt", "");
    let (x, y, _, height) = cell_rect(1, 5, 1, 1);

    expect_region(&shot, &mut home, (x, y, 3, height), ACCENT, "hunk_lane");
    expect_region(&shot, &mut home, (x + 3, y, 1, height), BASE, "lane_gap");
    expect_region(
        &shot,
        &mut home,
        (x + 4, y, 3, height),
        DANGER,
        "state_lane",
    );
}

/// A modified row's git bar reads removed on the base side and added on the
/// live side of the split diff, and the base side outlines the cell beside
/// the cursor.
///
/// The changed row is row 5, `4 four` on the left and `4 four changed` on the
/// right. A bar is too narrow to lead its cell's colors, so the check finds the
/// pixel columns the color fills over the row's whole height, which a glyph
/// never does.
///
/// The base side's removed lane stands 3 px in from the base half's left edge,
/// as the boards pad the base half by 3 px. It fills pixel columns 3 to 5 of
/// the pane's first cell, column 1. The live side's added lane fills columns 0
/// to 2 of cell 76, right of the divider.
///
/// The row is unstaged, and the unstaged state lane takes the removed color
/// too. It stands 2 px right of each side's hunk lane, at columns 8 to 10 of
/// cell 1 and 5 to 7 of cell 76.
///
/// The cursor opens on the row's first column, so the ghost outlines the base
/// text's first cell, column 7. Its dashed outline rounds its corners at 4 px
/// inside the cell, so the cell's top row holds none of its dim pixels, its
/// left side holds some, and the next cell holds none.
#[test]
fn a_modified_row_reads_removed_on_the_base_side_and_added_on_the_live_side() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>df<Settle>",
    );
    let (_, y, _, height) = cell_rect(0, 5, 1, 1);
    let bars = [DANGER, SUCCESS, ACCENT].map(|color| bar_columns(&shot, (y, height), color));

    let lane = |col: u16, from: u32| -> Vec<u32> {
        let (x, _, _, _) = cell_rect(col, 5, 1, 1);
        (x + from..x + from + 3).collect()
    };
    let expected = [
        [lane(1, 3), lane(1, 8), lane(76, 5)].concat(),
        lane(76, 0),
        Vec::new(),
    ];
    if bars != expected {
        let frame = keep_frame(&shot, &mut home, "diff_git_bars");
        let [removed, added, modified] = &bars;
        panic!(
            "the bars sit at {removed:?} removed, {added:?} added, and {modified:?} modified, not \
             {expected:?}; the frame is {}",
            frame.display(),
        );
    }

    let row_dims = |col: u16, dy: u32| {
        let (x, _, width, _) = cell_rect(col, 5, 1, 1);
        pixels_of(&shot, (x, y + dy, width, 1), TEXT_DIM)
    };
    let side_dims = {
        let (x, _, _, _) = cell_rect(7, 5, 1, 1);
        pixels_of(&shot, (x, y, 1, height), TEXT_DIM)
    };
    let ghost = (row_dims(7, 0), side_dims > 0, row_dims(8, 1));
    if ghost != (0, true, 0) {
        let frame = keep_frame(&shot, &mut home, "diff_ghost_cursor");
        panic!(
            "the ghost's dim pixels read {ghost:?} on the cell top, its left side, and the next \
             cell; the frame is {}",
            frame.display(),
        );
    }
}

/// The split diff's two gutter lanes sit 2 px apart, as the DiffSplit board
/// draws them, where the plain editor's sit 1 px apart.
///
/// Row 5 is a modified row. The live side's gutter starts in cell 76, right of
/// the divider, where the added lane takes the cell's pixel columns 0 to 2 and
/// the unstaged state lane its columns 5 to 7. The base side's state lane
/// takes the same color, so the check reads the pixels of cell 76 alone.
#[test]
fn the_split_diff_s_gutter_lanes_sit_two_pixels_apart() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>df<Settle>",
    );
    let (x, y, width, height) = cell_rect(76, 5, 1, 1);
    let lanes = [SUCCESS, DANGER].map(|color| {
        bar_columns(&shot, (y, height), color)
            .into_iter()
            .filter(|column| (x..x + width).contains(column))
            .map(|column| column - x)
            .collect::<Vec<_>>()
    });

    if lanes != [vec![0, 1, 2], vec![5, 6, 7]] {
        let frame = keep_frame(&shot, &mut home, "diff_gutter_lanes");
        panic!(
            "the live side's added and state lanes fill pixel columns {lanes:?} of cell 76, not \
             0 to 2 and 5 to 7; the frame is {}",
            frame.display(),
        );
    }
}

/// The base side of the split diff recedes as a whole behind the live side.
///
/// Row 7, `6 six`, is context on both sides. The left text starts at column 7
/// and the right at column 82. The base side paints the context color, which
/// alone reaches about two thirds of the live text, so only the fade brings the
/// left text's peak below three fifths of the right's.
#[test]
fn the_base_side_of_the_split_diff_recedes_behind_the_live_side() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>df<Settle>",
    );
    let base = brightest(&shot, cell_rect(7, 7, 5, 1));
    let live = brightest(&shot, cell_rect(82, 7, 5, 1));

    if u16::from(base) * 5 >= u16::from(live) * 3 {
        let frame = keep_frame(&shot, &mut home, "diff_base_side");
        panic!(
            "the base text peaks at {base} beside the live text's {live}; the frame is {}",
            frame.display(),
        );
    }
}

/// The split diff's status row sits on the window ground under both halves
/// and on the divider's cell, as the revised DiffSplit and DiffChanges boards
/// draw the footer with no fill behind its halves. The mode chip leads the
/// target half, which is the pane's own row, so the base half shows no chip.
///
/// Row 49 is the status row. Column 30 lies in the base half and column 130 in
/// the target half. Column 75 is the diff's divider, and every pixel of its
/// 9 px cell keeps the ground. The chip's box takes cells 76 to 80, and its
/// panel's fill shows in each of cells 77 to 80.
#[test]
fn the_split_diff_s_status_halves_sit_on_the_ground() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>df<Settle>",
    );
    expect_region(
        &shot,
        &mut home,
        cell_rect(30, 49, 1, 1),
        GROUND,
        "diff_status_base_half",
    );
    expect_region(
        &shot,
        &mut home,
        cell_rect(130, 49, 1, 1),
        GROUND,
        "diff_status_target_half",
    );

    let rect = cell_rect(75, 49, 1, 1);
    let (_, _, width, height) = rect;
    let ground = pixels_of(&shot, rect, GROUND);
    if ground != (width * height) as usize {
        let frame = keep_frame(&shot, &mut home, "diff_status_divider");
        panic!(
            "{ground} of the {} pixels of the divider cell read {}, not all of them; the frame \
             is {}",
            width * height,
            hex(GROUND),
            frame.display(),
        );
    }

    let accent = |col: u16, cols: u16| pixels_of(&shot, cell_rect(col, 49, cols, 1), ACCENT);
    let chip = (77..=80).map(|col| accent(col, 1)).collect::<Vec<_>>();
    let base = accent(0, 75);
    if chip.contains(&0) || base > 0 {
        let frame = keep_frame(&shot, &mut home, "diff_status_chip");
        panic!(
            "the chip's fill reads {chip:?} pixels in cells 77 to 80 and {base} left of the \
             divider, not some in each and none left of it; the frame is {}",
            frame.display(),
        );
    }
}

/// The split diff draws no frame on its base half, as the DiffSplit board pads
/// the half by 3 px and draws no border around it.
///
/// Row 4, `3 three`, is context with no hunk mark. The pane's first cell,
/// column 1, reads the editor surface on its first three pixel columns. The
/// divider cell, column 75, holds the hairline on one pixel column and the
/// surface on the others.
#[test]
fn the_split_diff_draws_no_frame_on_its_base_half() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>df<Settle>",
    );
    let (x, y, _, height) = cell_rect(1, 4, 1, 1);
    let divider = cell_rect(75, 4, 1, 1);
    let got = [
        pixels_of(&shot, (x, y, 3, height), BASE),
        pixels_of(&shot, divider, HAIRLINE),
        pixels_of(&shot, divider, BASE),
    ];

    let (_, _, width, _) = divider;
    let want = [3 * height, height, (width - 1) * height].map(|pixels| pixels as usize);
    if got != want {
        let frame = keep_frame(&shot, &mut home, "diff_no_base_frame");
        panic!(
            "the pad's surface, the divider's hairline, and the divider's surface read {got:?} \
             pixels, not {want:?}; the frame is {}",
            frame.display(),
        );
    }
}

/// The split diff's mid divider draws in the hairline color, as the DiffSplit
/// board draws the rule between its halves.
///
/// Row 4, `3 three`, is context on both sides. The divider is column 75, and
/// its hairline takes the cell's pixel column 5. The check reads the row's
/// middle pixel row.
#[test]
fn the_split_diff_s_mid_divider_draws_in_the_hairline_color() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>df<Settle>",
    );
    let (x, y, _, height) = cell_rect(75, 4, 1, 1);
    let at = (((y + height / 2) * shot.width + x + 5) * 4) as usize;
    let pixel = [shot.rgba[at], shot.rgba[at + 1], shot.rgba[at + 2]];

    if pixel
        .into_iter()
        .zip(HAIRLINE)
        .any(|(got, want)| got.abs_diff(want) > 6)
    {
        let frame = keep_frame(&shot, &mut home, "diff_mid_divider");
        panic!(
            "the mid divider's pixel at x {} reads {}, not within 6 of {}; the frame is {}",
            x + 5,
            hex(pixel),
            hex(HAIRLINE),
            frame.display(),
        );
    }
}

/// The split diff ends in its buffer's minimap strip on the editor surface, as
/// a plain editor does.
///
/// The single band keeps its seven columns over the split diff, as
/// [`expect_strip_band`] reads them. The file's lines draw their text in the
/// strip's gray on the band's first row.
#[test]
fn the_split_diff_ends_in_the_minimap_strip_on_the_editor_surface() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>df<Settle>",
    );
    expect_strip_band(&shot, &mut home, "diff_strip");
}

/// The changes view ends in its stack's minimap strip on the editor surface,
/// in the band the split diff ends in.
///
/// The band keeps its seven columns, as [`expect_strip_band`] reads them. The
/// stack's first file header draws its bar across the band's first row, and
/// the file's lines draw their text, all in the strip's gray.
#[test]
fn the_changes_view_ends_in_the_minimap_strip_on_the_editor_surface() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>dc<Settle>",
    );
    expect_strip_band(&shot, &mut home, "changes_strip");
}

/// The split diff's strip draws a green Change Mark at least 12 px wide over
/// the changed part of a row, and no lane and no red, as the Minimap boards
/// draw a diff's strip.
///
/// The file's line 4 gains ` changed`, a modification that pairs with its
/// base line, so display row 3 marks the added text alone and no row marks a
/// removal. The strip's lines start at row 2's top at a 3 px pitch, so the
/// mark's full pixel rows are 9 and 10 below that top. The 12 px mark starts
/// at a fractional x, so it covers 11 pixels whole. The viewport band covers
/// the whole file, so the mark reads [`BAND_MARK_ADDED`]. The strip's third
/// and fourth pixel columns, where a lane drew, read the band's fill over the
/// file's lines.
#[test]
fn the_split_diff_s_strip_marks_its_changed_rows() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>df<Settle>",
    );
    let (x, y, width, height) = cell_rect(152, 2, 7, 2);

    let marked: Vec<u32> = (y..y + height)
        .filter(|&row| longest_run(&shot, (x, row, width), BAND_MARK_ADDED) >= 11)
        .map(|row| row - y)
        .collect();
    let red = (y..y + height)
        .flat_map(|row| (x..x + width).map(move |col| (col, row)))
        .filter(|&(col, row)| {
            let [red, green, _] = pixel(&shot, col, row);
            red >= green.saturating_add(0x30)
        })
        .count();
    let lane = (y + 2..=y + 18)
        .flat_map(|row| [x + 2, x + 3].map(|col| pixel(&shot, col, row)))
        .filter(|&color| color != BAND_FILL)
        .count();
    if (marked.as_slice(), red, lane) == (&[9, 10][..], 0, 0) {
        return;
    }

    let frame = keep_frame(&shot, &mut home, "diff_strip_marks");
    panic!(
        "the strip's pixel rows with 11 px of {} read {marked:?}, not [9, 10], with {red} \
         red pixels and {lane} lane pixels off {}; the frame is {}",
        hex(BAND_MARK_ADDED),
        hex(BAND_FILL),
        frame.display(),
    );
}

/// The single band rounds its viewport band's corners at 4 px and outlines
/// the band in the accent at 90 percent, as the Editor board draws the band.
///
/// The band's last cell is column 158 on row 2, where the thumb starts at the
/// file's top. The band's own island starts 4 px above that row, and its 6 px
/// top-left arc clips the thumb's top-left corner, so the check reads the
/// thumb's top-right corner. On the band's last pixel column, the thumb's top
/// pixel row lies past the arc and keeps the editor surface. The fifth pixel
/// row, the first past the 4 px arc, reads the outline, the accent at 90
/// percent over the band's color. Two pixels in, past the end of every strip
/// line, that row reads the band's color, the accent at 18 percent over the
/// surface.
#[test]
fn the_viewport_band_rounds_its_corners() {
    const BAND: [u8; 3] = [0x2a, 0x34, 0x47];
    const OUTLINE: [u8; 3] = [0x77, 0xa4, 0xed];

    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "basic-diff", "unstaged.txt", "");
    let (x, y, width, _) = cell_rect(158, 2, 1, 1);
    let x = x + width - 1;

    expect_region(&shot, &mut home, (x, y, 1, 1), BASE, "band_corner");
    expect_region(
        &shot,
        &mut home,
        (x, y + 4, 1, 1),
        OUTLINE,
        "band_outline_past_the_arc",
    );
    expect_region(
        &shot,
        &mut home,
        (x - 2, y + 4, 1, 1),
        BAND,
        "band_inside_the_outline",
    );
}

/// The changes view heads each file with a row on the raised surface, between
/// two hairlines, and the divide's hairline runs through it.
///
/// Row 2 is the first file's header. Its counts end left of the divider,
/// column 75, and its path starts right of it, so the cells from column 2 to
/// column 31 hold no text, and the cells from column 10 to column 40 hold no
/// pixel of the text color. The hairlines take the top and bottom pixel rows
/// of the header row. The path's runs take no background, so the top hairline
/// runs unbroken over cells 77 to 86, where the path's name shows. The divide
/// takes one pixel column of the divider's cell.
///
/// The file's File Kind Tag reads `modified` on its box left of the counts.
/// The box is 14 sixteenths of the row tall and wider than its text, so the
/// cells left of the divider hold at least 14 by 30 pixels of its color.
#[test]
fn the_changes_view_heads_each_file_on_the_raised_surface() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>dc<Settle>",
    );

    let (x, y, width, height) = cell_rect(2, 2, 30, 1);
    expect_region(
        &shot,
        &mut home,
        (x, y, width, height),
        RAISED,
        "changes_header",
    );
    expect_region(
        &shot,
        &mut home,
        (x, y, width, 1),
        HAIRLINE,
        "changes_header_top",
    );
    expect_region(
        &shot,
        &mut home,
        (x, y + height - 1, width, 1),
        HAIRLINE,
        "changes_header_bottom",
    );

    let counts_half_text = pixels_of(&shot, cell_rect(10, 2, 31, 1), TEXT);
    let path = cell_rect(77, 2, 10, 1);
    let (path_x, _, path_width, _) = path;
    let path_top = pixels_of(&shot, (path_x, y, path_width, 1), HAIRLINE);
    let path_text = pixels_of(&shot, path, TEXT);
    let divide = {
        let (cell_x, _, cell_width, _) = cell_rect(75, 2, 1, 1);
        bar_columns(&shot, (y, height), HAIRLINE)
            .into_iter()
            .filter(|column| (cell_x..cell_x + cell_width).contains(column))
            .count()
    };
    let tag_box = pixels_of(&shot, cell_rect(1, 2, 74, 1), FOLD_BUTTON);
    if counts_half_text > 0
        || path_top != path_width as usize
        || path_text == 0
        || divide != 1
        || tag_box < 14 * 30
    {
        let frame = keep_frame(&shot, &mut home, "changes_header_layout");
        panic!(
            "the header reads {counts_half_text} text pixels in cells 10 to 40, {path_top} of \
             {path_width} hairline pixels over the path, {path_text} text pixels in the path's \
             cells, {divide} divide columns in cell 75, and {tag_box} pixels of the tag's box \
             left of the divider; the frame is {}",
            frame.display(),
        );
    }
}

/// The changes view pins the File Header of the file under the stack's top
/// edge to the stack's first row while the stack scrolls under it.
///
/// The scene is 22 rows tall, and the tab bar's band and the status band take
/// two rows each, so the stack shows 18. The two deleted files above
/// hunks.txt fold to their headers, so hunks.txt takes stack rows 5 to 19 of
/// 35. Two pages put the cursor on the stack's last row and the scroll on the
/// last page, row 17, which lies inside hunks.txt, past its header and before
/// its last row. The stack lists the staged move renamed-to.txt after
/// hunks.txt, so its header row and fold row add to the page. Row 2 then shows hunks.txt's header
/// on the raised surface over its bottom hairline. Where the cover fails, the resident pool's
/// composite shows a stack row there.
///
/// The pinned header casts its shadow on row 3, which the stack's pool
/// composites. A strip 2 px under that row's top edge takes about 0.38 of
/// black and a strip 16 px under it none. The two strips share the row's
/// surface, so a diff tint or a hatch there cancels out.
#[test]
fn the_changes_view_pins_the_file_header_over_its_scrolling_stack() {
    let mut home = support::scratch_home();
    let mut session = spawn_scene(Scene {
        rows: 22,
        ..ermine_scene("diff-kinds", "hunks.txt", home.path())
    });
    play(&mut session, "<Space>dc<Settle><C-f><C-f><Settle>");
    let shot = session.snapshot().expect("a snapshot");
    drop(session);

    let (x, y, width, height) = cell_rect(2, 2, 30, 1);
    expect_region(
        &shot,
        &mut home,
        (x, y, width, height),
        RAISED,
        "pinned_header",
    );
    expect_region(
        &shot,
        &mut home,
        (x, y + height - 1, width, 1),
        HAIRLINE,
        "pinned_header_bottom",
    );

    let (x, y, width, _) = cell_rect(20, 3, 12, 1);
    let [near, far] = [2, 16].map(|down| dominant_color(&shot, (x, y + down, width, 1)));
    if !near.iter().zip(far).all(|(&near, far)| near < far) {
        let frame = keep_frame(&shot, &mut home, "pinned_header_shadow");
        panic!(
            "the row under the pinned header reads {} 2 px under its top edge and {} 16 px \
             under it, not darker near the header; the frame is {}",
            hex(near),
            hex(far),
            frame.display(),
        );
    }
}

/// The changes view folds the unchanged lines between two hunks into a fold
/// row under the boards' hatch, and the divide's hairline runs through it.
///
/// The view opens on hunks.txt's line 1, which the editor held on its first
/// row. The pinned File Header covers that row, so the stack shows hunks.txt's
/// header in place on row 2 and line 1 under it on row 3, past the files the
/// stack lists above it. Its fold row is row 9, under the row of its line 6 on
/// the base surface. The fold hides seven
/// lines, so the row carries one Fold Button, whose box covers most of columns
/// 1 and 2. The count and the range end against the divide, so the count's
/// muted text shows in the cells from column 61 to column 74. The divide takes
/// one pixel column of the divider's cell, column 75. A text file's language
/// has no outline query, so the row names no Scope. The cells from column 4 to
/// column 60, and from column 77 to column 148 right of the divide, hold no
/// text. They take the base surface under the hatch's lines, which the stack's
/// resident pool composites from its pages.
#[test]
fn the_changes_view_folds_unchanged_lines_into_a_hatched_row() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "diff-kinds", "hunks.txt", "<Space>dc<Settle>");

    expect_region(
        &shot,
        &mut home,
        cell_rect(2, 8, 30, 1),
        BASE,
        "changes_row_above_fold",
    );
    expect_region(
        &shot,
        &mut home,
        cell_rect(1, 9, 2, 1),
        FOLD_BUTTON,
        "changes_fold_button",
    );
    for (rect, what) in [
        (cell_rect(4, 9, 57, 1), "changes_fold_row"),
        (cell_rect(77, 9, 72, 1), "changes_fold_row_right"),
    ] {
        expect_hatch(&shot, &mut home, rect, (BASE, HATCH), what);
    }

    let (_, y, _, height) = cell_rect(0, 9, 1, 1);
    let count = pixels_of(&shot, cell_rect(61, 9, 14, 1), MUTED);
    let divide = {
        let (cell_x, _, cell_width, _) = cell_rect(75, 9, 1, 1);
        bar_columns(&shot, (y, height), HAIRLINE)
            .into_iter()
            .filter(|column| (cell_x..cell_x + cell_width).contains(column))
            .count()
    };
    if count == 0 || divide != 1 {
        let frame = keep_frame(&shot, &mut home, "changes_fold_row_divide");
        panic!(
            "the fold row reads {count} muted pixels in cells 61 to 74 and {divide} divide \
             columns in cell 75; the frame is {}",
            frame.display(),
        );
    }
}

/// The panes stand 8 px in from each window edge, as every board draws its
/// island, and a blank text cell inside them stays on the base surface.
///
/// Each margin column is 9 px wide, and the island reaches 1 px into it. On
/// row 4, pixel columns 0 to 7 keep the ground and column 8 takes the
/// base surface. On the right the minimap band's own island reaches pixel
/// column 1431, the margin column's first, so 1432 to 1439 keep the ground.
#[test]
fn the_panes_sit_eight_pixels_in_from_each_window_edge() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "basic-diff", "unstaged.txt", "");
    expect_region(
        &shot,
        &mut home,
        cell_rect(80, 4, 1, 1),
        BASE,
        "blank_text_cell",
    );

    let (_, y, _, height) = cell_rect(0, 4, 1, 1);
    let row = |from: u32, to: u32| {
        (from..to)
            .map(|x| pixel(&shot, x, y + height / 2))
            .collect::<Vec<_>>()
    };
    let (left, right) = (row(0, 9), row(1431, 1440));
    let want = (
        [vec![GROUND; 8], vec![BASE]].concat(),
        [vec![BASE], vec![GROUND; 8]].concat(),
    );
    if (left.clone(), right.clone()) != want {
        let frame = keep_frame(&shot, &mut home, "window_margins");
        panic!(
            "row 4 reads {:?} at pixel columns 0 to 8 and {:?} at 1431 to 1439, not the ground \
             up to the island's edge 8 px in; the frame is {}",
            left.into_iter().map(hex).collect::<Vec<_>>(),
            right.into_iter().map(hex).collect::<Vec<_>>(),
            frame.display(),
        );
    }
}

/// Two panes side by side stand 8 px apart, as the StartSplit board draws
/// them.
///
/// The gap column, 75, is 9 px wide. The left island reaches its first pixel
/// column, 675, and the right island none of it, so 676 to 683 keep the
/// ground. Pixel row 189 lies on row 10, past the file's lines, and the check
/// reads no pixel of the right pane's own cells, where a changed row's gutter
/// lane draws.
#[test]
fn side_by_side_panes_stand_eight_pixels_apart() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>as<Settle>",
    );
    let gap: Vec<[u8; 3]> = (675..684).map(|x| pixel(&shot, x, 189)).collect();

    if gap != [vec![BASE], vec![GROUND; 8]].concat() {
        let frame = keep_frame(&shot, &mut home, "side_by_side_gap");
        panic!(
            "pixel row 189 reads {:?} across the gap column, not the left island's last pixel \
             and then the ground; the frame is {}",
            gap.into_iter().map(hex).collect::<Vec<_>>(),
            frame.display(),
        );
    }
}

/// Two stacked panes meet at the upper pane's status row, whose 24 px band is
/// the gap between them, as the PaneStatus board stacks its islands.
///
/// The band takes the last 6 px of the spare row 24 and all of the status row
/// 25, from pixel row 444 to 467. The upper island stops at pixel row 443, and
/// the lower island starts at 468. Pixel column 720 lies in the middle of both
/// panes, where the row holds no text. Down that column, pixel row 443 reads
/// the base surface, the band's 24 pixel rows read the ground, and 468 reads
/// the base surface again. The upper pane's name draws in the status row's
/// first cells. `j` moves the focused lower pane's cursor off its first row,
/// so that row carries no cursor line fill.
#[test]
fn stacked_panes_meet_at_the_upper_pane_s_status_row() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>avj<Settle>",
    );
    let column: Vec<[u8; 3]> = (443..469).map(|y| pixel(&shot, 720, y)).collect();
    let name = brightest(&shot, cell_rect(1, 25, 12, 1));

    if column != [vec![BASE], vec![GROUND; 24], vec![BASE]].concat() || name <= 0x80 {
        let frame = keep_frame(&shot, &mut home, "stacked_status_row");
        panic!(
            "pixel column 720 reads {:?} down pixel rows 443 to 468, not the upper island's \
             base, the ground down the status band, and then the lower island's base, or the \
             row's first cells peak at {name:#04x}, not the pane's name; the frame is {}",
            column.into_iter().map(hex).collect::<Vec<_>>(),
            frame.display(),
        );
    }
}

/// An island's corners round at 6 px against the ground, as every board draws
/// a pane.
///
/// `<Space>av` stacks two panes. Each island starts at pixel column 8, a pixel
/// into the margin. The upper island starts at pixel row 32, where the tab
/// bar's band ends, so its top-left arc centers on (14, 38). The lower island
/// starts at pixel row 468, under the upper pane's status band, so its arc
/// centers on (14, 474). Each arc leaves the pixel at its island's top-left
/// corner and the pixel right of it on the ground. 8 px along, the top edge
/// runs straight, with the ground on the pixel row over it and the base
/// surface on its first pixel row. The pixel 8 px down the left edge reads the
/// base surface too.
///
/// The lower arc lies inside the lower pane's first cell, where only the
/// ground the island paints over its corner clears the cell. `j` moves the
/// focused lower pane's cursor off its first row, so that row carries no
/// cursor line fill.
#[test]
fn an_island_rounds_its_corners_against_the_ground() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>avj<Settle>",
    );
    let corners = [32, 468].map(|top| {
        [(8, top), (9, top), (16, top - 1), (16, top), (8, top + 8)]
            .map(|(x, y)| pixel(&shot, x, y))
    });

    if corners != [[GROUND, GROUND, GROUND, BASE, BASE]; 2] {
        let frame = keep_frame(&shot, &mut home, "island_corner");
        panic!(
            "the islands' top-left corners read {:?} at (8, top), (9, top), (16, top - 1), \
             (16, top), and (8, top + 8) for the tops 32 and 468, not the ground outside each \
             island and the base surface inside it; the frame is {}",
            corners.map(|corner| corner.map(hex)),
            frame.display(),
        );
    }
}

/// The keys that split the pane and float the right one, so a Medium float
/// stands over the one split pane left.
///
/// The pane tree lays out in cells (1, 2, 150, 46): a margin column, the tab
/// bar's two rows, two status rows, and the minimap band with its gap. The
/// float's box is cells (36, 7, 80, 36), centred in it.
const FLOAT_KEYS: &str = "<Space>as<Space>at<Settle>";

/// A float stands on a ground plate 720 by 640 px, the FloatStates board's
/// `width: 720px; height: 640px`.
///
/// The plate reaches the box's side columns whole and stands 4 px inside its
/// top and bottom rows, so it spans pixel columns 324 to 1043 and pixel rows
/// 130 to 769. Each edge reads one pixel on each side, the ground inside and
/// the pane under the float outside.
#[test]
fn a_float_draws_on_a_720_by_640_ground_plate() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "basic-diff", "unstaged.txt", FLOAT_KEYS);
    let edges = [
        ("left", (323, 450), (324, 450)),
        ("right", (1044, 450), (1043, 450)),
        ("top", (684, 129), (684, 130)),
        ("bottom", (800, 770), (800, 769)),
    ];
    for (side, (outside_x, outside_y), (inside_x, inside_y)) in edges {
        let outside = pixel(&shot, outside_x, outside_y);
        let inside = pixel(&shot, inside_x, inside_y);
        if outside == GROUND || inside != GROUND {
            let frame = keep_frame(&shot, &mut home, "float_plate");
            panic!(
                "the float plate's {side} edge reads {} outside and {} inside, where only the \
                 inside belongs to the ground {}; the frame is {}",
                hex(outside),
                hex(inside),
                hex(GROUND),
                frame.display(),
            );
        }
    }
}

/// A float's Island stands 8 px inside its plate's sides, the board's
/// `padding: 0 8px`, under the header's 28 px and over the status row's 24.
///
/// The Island spans pixel columns 332 to 1035 and pixel rows 158 to 745. Pixel
/// row 450 crosses no text, since the file has seven lines, and reads the
/// ground on columns 324 to 331 and 1036 to 1043 and the base surface on 332
/// and 1035. Pixel column 684 lies between the header's name and its keys, and
/// reads the ground down rows 130 to 157 and the base surface on 158. Pixel
/// column 640 lies in the gap between the status row's left segments and the
/// ones its right end holds, and reads the base surface on row 745 and the
/// ground down 746 to 769.
#[test]
fn a_floats_island_stands_eight_px_inside_its_plate_under_a_28_px_header() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "basic-diff", "unstaged.txt", FLOAT_KEYS);
    let row = |from: u32, to: u32| {
        (from..=to)
            .map(|x| pixel(&shot, x, 450))
            .collect::<Vec<_>>()
    };
    let column =
        |x: u32, from: u32, to: u32| (from..=to).map(|y| pixel(&shot, x, y)).collect::<Vec<_>>();
    let found = [
        row(324, 332),
        row(1035, 1043),
        column(684, 130, 158),
        column(640, 745, 769),
    ];
    let want = [
        [vec![GROUND; 8], vec![BASE]].concat(),
        [vec![BASE], vec![GROUND; 8]].concat(),
        [vec![GROUND; 28], vec![BASE]].concat(),
        [vec![BASE], vec![GROUND; 24]].concat(),
    ];

    if found != want {
        let frame = keep_frame(&shot, &mut home, "float_island");
        panic!(
            "the float's edges read {:?} on pixel row 450 at columns 324 to 332 and 1035 to \
             1043, and {:?} down pixel columns 684 (rows 130 to 158) and 640 (rows 745 to \
             769), not the plate's ground up to the Island 8 px in, under a 28 px header and \
             over a 24 px status row; the frame is {}",
            found[..2]
                .iter()
                .map(|run| run.iter().copied().map(hex).collect::<Vec<_>>())
                .collect::<Vec<_>>(),
            found[2..]
                .iter()
                .map(|run| run.iter().copied().map(hex).collect::<Vec<_>>())
                .collect::<Vec<_>>(),
            frame.display(),
        );
    }
}

/// A float's header draws its number on a chip in the tab wash, with its name
/// beside it in bright text, 9 px over the header row's cells.
///
/// The chip is a bar, 4 px round, over pixel columns 334 to 353 and pixel
/// rows 135 to 152, with its number in the middle. The 6 by 8 pixels of its
/// left padding from (334, 139) lie inside its rounded corners and left of the
/// number's run, so each one reads the tab wash. The header's first 60 px
/// peak bright, with the number and the start of the name.
#[test]
fn a_floats_header_chip_draws_on_the_tab_wash() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "basic-diff", "unstaged.txt", FLOAT_KEYS);
    let pad = pixels_of(&shot, (334, 139, 6, 8), TAB_WASH);
    let peak = brightest(&shot, (334, 135, 60, 18));

    if pad != 48 || peak <= 0x80 {
        let frame = keep_frame(&shot, &mut home, "float_header_chip");
        panic!(
            "the chip's left padding holds {pad} of its 48 pixels in the tab wash {}, and the \
             header's start peaks at {peak:#04x}, not a chip and a bright name; the frame is {}",
            hex(TAB_WASH),
            frame.display(),
        );
    }
}

/// Nothing dims behind a float. A blank cell of the pane under it, left of its
/// box, keeps the base surface, which a scrim would darken.
#[test]
fn nothing_dims_behind_a_float() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "basic-diff", "unstaged.txt", FLOAT_KEYS);
    expect_region(
        &shot,
        &mut home,
        cell_rect(10, 30, 10, 1),
        BASE,
        "behind_float",
    );
}

/// A docked float is the right pane of a split again, its Island 8 px from
/// the left pane's, as side by side panes stand.
///
/// The gap column, 75, is 9 px wide. The left Island reaches its first pixel
/// column, 675, and 676 to 683 keep the ground on pixel row 189, past the
/// file's lines.
#[test]
fn a_docked_float_is_the_right_pane_of_a_split() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>as<Space>at<Space>at<Settle>",
    );
    let gap: Vec<[u8; 3]> = (675..684).map(|x| pixel(&shot, x, 189)).collect();

    if gap != [vec![BASE], vec![GROUND; 8]].concat() {
        let frame = keep_frame(&shot, &mut home, "docked_float_gap");
        panic!(
            "pixel row 189 reads {:?} across the gap column, not the left Island's last pixel \
             and then the ground; the frame is {}",
            gap.into_iter().map(hex).collect::<Vec<_>>(),
            frame.display(),
        );
    }
}

/// The Pane Picker badges a float with its number in the middle of its box.
///
/// `<Space>aw` walks the focus from the float to the split pane, and
/// `<Space>ae` opens the picker. The float's badge is the 9 by 6 cells at
/// (71, 22), centred in its box, filled in the board's `#7fb0ff`. The focused
/// split pane takes no badge, so its blank rows left of the float hold no
/// accent pixel.
#[test]
fn the_pane_picker_badges_a_float_with_its_number() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>as<Space>at<Space>aw<Space>ae<Settle>",
    );
    let badge = pixels_of(&shot, cell_rect(71, 22, 9, 6), ACCENT);
    let beside = pixels_of(&shot, cell_rect(2, 20, 30, 20), ACCENT);

    if badge <= 2000 || beside > 0 {
        let frame = keep_frame(&shot, &mut home, "float_badge");
        panic!(
            "the float's badge cells hold {badge} accent pixels of 8748, and the split pane's \
             blank rows beside it {beside}, not a filled badge on the float and none on the \
             focused pane; the frame is {}",
            frame.display(),
        );
    }
}

/// The keys that open the commit message on the `basic-diff` fixture, in a
/// Largest float over the one pane.
///
/// The pane tree lays out in cells (1, 2, 150, 46), so the float's box is
/// cells (12, 3, 128, 44), four fifths of the 160 column window across, and
/// its body runs over cell rows 5 to 44. Its island spans pixel columns 116 to
/// 1251, the board's 1152 px less its `padding: 0 8px`, and ends on pixel row
/// 821, 12 px under the body's last row.
///
/// The fixture holds one staged and one unstaged modification over one commit,
/// so the file column, the taller of the tray's two, makes the columns 92 px
/// high. The tray is 141 px from its top rule on pixel row 681 to the island's
/// foot. The branch row takes rows 682 to 703 over a rule on 704, the columns
/// take 705 to 796, and the key line takes 798 to 821 under its rule on 797.
const COMMIT_KEYS: &str = ":git commit<Enter><Settle>";

/// The commit tray stands on the float island's foot, 141 px high, ruled off
/// the message and between its rows in the divider color.
///
/// Pixel column 1100 lies right of every text on the rows it crosses. Down it,
/// the message's base surface ends on row 680 and the tray's top rule takes
/// row 681. The tray fills row 682 under that rule, the branch row's rule takes
/// row 704, and the key line's rule takes 797. The tray reaches row 821 at the
/// island's foot, and the ground starts on row 822.
#[test]
fn the_commit_tray_starts_on_a_divider_rule_141_px_over_the_island_s_foot() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "basic-diff", "unstaged.txt", COMMIT_KEYS);
    let rows = [680, 681, 682, 704, 797, 821, 822];
    let found = rows.map(|y| pixel(&shot, 1100, y));
    let want = [BASE, DIVIDER, TRAY, DIVIDER, DIVIDER, TRAY, GROUND];

    if found != want {
        let frame = keep_frame(&shot, &mut home, "commit_tray_rules");
        panic!(
            "pixel column 1100 reads {:?} at pixel rows {rows:?}, not {:?}, the message's base \
             over the tray's top rule, its two inner rules, and the ground under its foot; the \
             frame is {}",
            found.map(hex),
            want.map(hex),
            frame.display(),
        );
    }
}

/// The commit tray spans the float island's width and rounds its foot with
/// the island's 6 px corner arcs.
///
/// Pixel row 706 crosses the top of the columns, clear of their text. It reads
/// the ground on column 115 and the tray on 116, the island's left edge, and
/// the tray on 1251 and the ground on 1252, its right edge. The island's
/// bottom-left corner pixel (116, 821) lies outside the arc and reads the
/// ground.
#[test]
fn the_tray_fills_the_island_s_width_and_rounds_its_foot() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "basic-diff", "unstaged.txt", COMMIT_KEYS);
    let points = [(115, 706), (116, 706), (1251, 706), (1252, 706), (116, 821)];
    let found = points.map(|(x, y)| pixel(&shot, x, y));
    let want = [GROUND, TRAY, TRAY, GROUND, GROUND];

    if found != want {
        let frame = keep_frame(&shot, &mut home, "commit_tray_width");
        panic!(
            "the tray's edges read {:?} at pixels {points:?}, not {:?}, the ground outside the \
             island's sides and its rounded corner; the frame is {}",
            found.map(hex),
            want.map(hex),
            frame.display(),
        );
    }
}

/// The commit tray's two columns part on a 1 px rule in the divider color, on
/// pixel column 683, 567 px in from the island's left edge.
///
/// Pixel row 766 crosses the columns under their heads, clear of their text.
/// It reads the tray on column 682, the rule on 683, and the tray on 684.
#[test]
fn the_tray_s_columns_part_on_a_one_px_rule() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "basic-diff", "unstaged.txt", COMMIT_KEYS);
    let found = [682, 683, 684].map(|x| pixel(&shot, x, 766));
    let want = [TRAY, DIVIDER, TRAY];

    if found != want {
        let frame = keep_frame(&shot, &mut home, "commit_tray_columns");
        panic!(
            "pixel row 766 reads {:?} on pixel columns 682 to 684, not {:?}, a 1 px rule between \
             the tray's columns; the frame is {}",
            found.map(hex),
            want.map(hex),
            frame.display(),
        );
    }
}

/// The staged file's row draws its kind tag in the accent on a box of
/// `#1f2a3d`, the board's tag on a modified file.
///
/// The columns start on pixel row 705, and the file column's first row sits
/// under 4 px of padding and the 20 px section head, on rows 729 to 746. The
/// tag's box covers pixel columns 126 to 157, 10 px into the island, and rows
/// 730 to 745.
///
/// The tag's text draws below the cell scale, and antialiasing leaves no pixel
/// of it in the exact accent. So the text counts by hue, as a pixel whose blue
/// stands more than 60 over its red, as the accent's does and the box's does
/// not.
#[test]
fn the_staged_row_draws_its_tag_on_the_modified_chip() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "basic-diff", "unstaged.txt", COMMIT_KEYS);
    let tag = (126, 730, 32, 16);
    let accent = |[r, _, b]: [u8; 3]| i32::from(b) - i32::from(r) > 60;
    let fill = pixels_of(&shot, tag, FOLD_BUTTON);
    let ink = pixels_where(&shot, tag, accent);

    if fill <= 200 || ink == 0 {
        let frame = keep_frame(&shot, &mut home, "commit_tray_tag");
        panic!(
            "the staged row's tag box {tag:?} holds {fill} pixels of {} and {ink} of the \
             accent's hue, not a box of over 200 such pixels around accent text; the frame is {}",
            hex(FOLD_BUTTON),
            frame.display(),
        );
    }
}

/// The commit message's text area ends over the tray, which keeps the float
/// body's last eight rows.
///
/// The tray's 141 px, less the island's 12 px under the body's last row, round
/// up to 8 rows, cell rows 37 to 44. Cells 60 to 79 of row 36, a blank stretch
/// of the message's last row, read the base surface, and the same cells of row
/// 38 read the tray.
#[test]
fn the_message_text_ends_over_the_tray() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "basic-diff", "unstaged.txt", COMMIT_KEYS);

    expect_region(
        &shot,
        &mut home,
        cell_rect(60, 36, 20, 1),
        BASE,
        "the message's last row",
    );
    expect_region(
        &shot,
        &mut home,
        cell_rect(60, 38, 20, 1),
        TRAY,
        "the tray's branch row",
    );
}

/// A docked commit message keeps its tray at the foot of its pane's island.
///
/// `<Space>at` docks the float as the right pane of a split, cell columns 76
/// to 150. The pane's island ends 12 px into row 48, under the pane's last
/// content row, on pixel row 875. So the tray's top rule takes pixel row 735,
/// 141 px over the island's foot. Down pixel column 1300 the message's base
/// reads on row 734, the rule on 735, and the tray on 736.
#[test]
fn a_docked_message_keeps_its_tray_at_its_island_s_foot() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        ":git commit<Enter><Settle><Space>at<Settle>",
    );
    let found = [734, 735, 736].map(|y| pixel(&shot, 1300, y));
    let want = [BASE, DIVIDER, TRAY];

    if found != want {
        let frame = keep_frame(&shot, &mut home, "docked_commit_tray");
        panic!(
            "pixel column 1300 reads {:?} on pixel rows 734 to 736, not {:?}, the docked \
             message's base over the tray's top rule; the frame is {}",
            found.map(hex),
            want.map(hex),
            frame.display(),
        );
    }
}

/// Each pane's island draws no band inside its bottom edge and shades nothing
/// on the margin beside it, as every revised board draws its panes.
///
/// The island reaches 1 px into the one-column margin and stops 8 px from the
/// window's edge, so pixel column 3 keeps the ground. Row 47 is the pane's
/// last content row. The island reaches 12 px into row 48, the spare row of
/// the status band, and stops 6 px above the status row. Every pixel of cell
/// 80 from row 47's top down to that edge, far from the island's 6 px corner
/// arcs, reads the base surface. The pixel row under the edge keeps the
/// ground.
#[test]
fn the_island_draws_no_band_inside_its_bottom_edge() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "basic-diff", "unstaged.txt", "");
    let (_, y, _, height) = cell_rect(0, 4, 1, 1);

    expect_region(
        &shot,
        &mut home,
        (3, y, 1, height),
        GROUND,
        "margin_beside_the_pane",
    );

    let (x, top, width, _) = cell_rect(80, ROWS - 3, 1, 1);
    let (_, status_top, ..) = cell_rect(80, ROWS - 1, 1, 1);
    let height = status_top - 2 * STATUS_ROW_PAD - top;
    let base = pixels_of(&shot, (x, top, width, height), BASE);
    let ground = pixels_of(&shot, (x, top + height, width, 1), GROUND);
    if base != (width * height) as usize || ground != width as usize {
        let frame = keep_frame(&shot, &mut home, "bottom_edge");
        panic!(
            "{base} of the {} pixels of cell 80 from the pane's last row down to the island's \
             bottom edge read {}, and {ground} of the {width} under that edge read {}, not all \
             of them; the frame is {}",
            width * height,
            hex(BASE),
            hex(GROUND),
            frame.display(),
        );
    }
}

/// The status row sits on the ground, and its hairline takes the bar's own
/// color, so no line shows above the bar. Its branch glyph draws as a glyph.
///
/// The hairline is the top pixel row of the status row, which draws
/// [`STATUS_ROW_PAD`] px up in its band. The check reads it over a blank cell
/// of the bar. The branch glyph, U+2387, draws in column 122, the
/// first glyph cell of the right-aligned repo segment. A glyph's strokes blend
/// through many colors there, and the empty box that a missing glyph draws
/// keeps to a few along its straight edges.
#[test]
fn the_status_row_sits_on_the_ground_with_no_hairline() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "basic-diff", "unstaged.txt", "");
    let (x, y, width, _) = cell_rect(80, ROWS - 1, 1, 1);

    let colors = distinct_colors(&shot, cell_rect(122, ROWS - 1, 1, 1));
    if colors <= 12 {
        let frame = keep_frame(&shot, &mut home, "branch_glyph");
        panic!(
            "the branch glyph's cell holds {colors} colors, as few as an empty box draws; the \
             frame is {}",
            frame.display(),
        );
    }

    expect_region(
        &shot,
        &mut home,
        cell_rect(20, ROWS - 1, 1, 1),
        GROUND,
        "status_text_cell",
    );
    expect_region(
        &shot,
        &mut home,
        (x, y - STATUS_ROW_PAD, width, 1),
        GROUND,
        "status_hairline",
    );
}

/// The tab bar sits on the ground over a lone tab, and the active tab draws as
/// a 22 px pill in the accent wash, with its corners rounded at 4 px.
///
/// The bar leads with the workspace name, whose length follows the session's
/// random name, so the check reads row 0 as runs of color rather than at a
/// fixed column. The bar's row draws [`TAB_BAR_PAD`] px down in its 32 px
/// band, and the pill stands [`TAB_PILL_OUTSET`] px outside that row at the
/// top and the bottom, from pixel row 5 to 26. The tab's left edge is the
/// first wash pixel of the row's middle, where the edge runs straight. Pixel
/// column 8 of the tab lies in its pad cell, past the arc. It reads the ground
/// on the pixel rows over and under the pill, and the wash on the pill's first
/// and last pixel rows. On the pill's second pixel row the arc takes the wash
/// out of the tab's first pixel column.
#[test]
fn the_tab_bar_sits_on_the_ground_with_the_active_tab_in_a_pill() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "many-files", "src/alpha.txt", "");

    expect_row_runs(&shot, &mut home, 0, &[GROUND, TAB_WASH, GROUND], "tab_bar");

    let (_, row_top, _, height) = cell_rect(0, 0, 1, 1);
    let middle = row_top + TAB_BAR_PAD + height / 2;
    let Some(left) = (0..shot.width).find(|&x| pixel(&shot, x, middle) == TAB_WASH) else {
        let frame = keep_frame(&shot, &mut home, "tab_bar_middle");
        panic!(
            "no pixel of the bar's middle pixel row {middle} reads {}; the frame is {}",
            hex(TAB_WASH),
            frame.display(),
        );
    };

    let top = row_top + TAB_BAR_PAD - TAB_PILL_OUTSET;
    let bottom = row_top + TAB_BAR_PAD + height + TAB_PILL_OUTSET - 1;
    let column = [top - 1, top, bottom, bottom + 1].map(|y| pixel(&shot, left + 8, y));
    let corner = pixel(&shot, left, top + 1);
    if column != [GROUND, TAB_WASH, TAB_WASH, GROUND] || corner == TAB_WASH {
        let frame = keep_frame(&shot, &mut home, "tab_pill");
        panic!(
            "the tab's pixel column {} reads {:?} on pixel rows {}, {top}, {bottom}, and {}, not \
             the ground, the wash, the wash, and the ground, or its first column's second pixel \
             reads {}, not rounded off; the frame is {}",
            left + 8,
            column.map(hex),
            top - 1,
            bottom + 1,
            hex(corner),
            frame.display(),
        );
    }
}

/// The split diff's tab bar ends in its layout chips as the DiffSplit board
/// draws them. The focused `files` chip is a box on the hover surface one
/// pixel inside the bar's row, and the `changes` chip is text on the ground.
///
/// The bar's row draws [`TAB_BAR_PAD`] px down in its band, so the checks read
/// the row there. The bar ends in a pad cell at column 159, so the `changes`
/// chip takes columns 150 to 158 and the `files` chip columns 143 to 149.
#[test]
fn the_tab_bar_boxes_the_focused_layout_s_chip_inside_its_row() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>df<Settle>",
    );
    let (_, row_top, _, height) = cell_rect(0, 0, 1, 1);
    let top = row_top + TAB_BAR_PAD;
    let band = |col: u16, (dy, rows): (u32, u32)| {
        let (x, _, width, _) = cell_rect(col, 0, 1, 1);
        dominant_color(&shot, (x, top + dy, width, rows))
    };

    let files: Vec<[[u8; 3]; 3]> = (143..150)
        .map(|col| [(0, 1), (1, height - 2), (height - 1, 1)].map(|rows| band(col, rows)))
        .collect();
    let changes: Vec<[u8; 3]> = (150..159).map(|col| band(col, (0, height))).collect();
    if files != [[GROUND, HOVER, GROUND]; 7] || changes != [GROUND; 9] {
        let frame = keep_frame(&shot, &mut home, "tab_bar_layout_chips");
        panic!(
            "the files chip's columns read {:?} on their first, middle, and last pixel rows, \
             and the changes chip's columns read {:?}; the frame is {}",
            files.iter().map(|rows| rows.map(hex)).collect::<Vec<_>>(),
            changes.iter().map(|&color| hex(color)).collect::<Vec<_>>(),
            frame.display(),
        );
    }
}

/// The finder's list and preview Islands stand 8 px apart.
///
/// The list ends before cell 73, the separator column, and the preview starts
/// at cell 74. Cell row 25 is blank in both panes, and on its middle pixel row
/// the two Islands stand 8 px apart across the separator.
#[test]
fn the_finder_islands_stand_eight_pixels_apart() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>p<Settle>",
    );

    expect_islands_apart(&shot, &mut home, 73, 25, "finder_islands");
}

/// The finder's plate stops one cell inside each side of the window.
///
/// The `deep-paths` list holds a 161-char path, so the plate reaches the cap,
/// the window less one column at each side. The modal rect is the 158 by 32
/// cells from cell (1, 9), and the plate's sides stand 11 px outside its inner
/// rect, which runs from cell 2 to cell 157. So on pixel row 455 the plate's
/// ground runs from pixel 7 to pixel 1432, and the pixels 6 and 1433 outside it
/// read the shadowed panes. The files hold one short line each, so the preview
/// takes the 37 cells of 60 columns of text at Preview Scale. The list is cells
/// 2 to 119, and its Island and the preview's stand 8 px apart across the
/// separator column, cell 120.
#[test]
fn the_finder_plate_stops_one_cell_inside_each_side_of_the_window() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "deep-paths", "src/main.rs", "<Space>p<Settle>");

    expect_plate_sides(&shot, &mut home, (7, 1432), "capped_plate");
    expect_islands_apart(&shot, &mut home, 120, 30, "capped_islands");
}

/// The finder's plate narrows with its results.
///
/// The plate reaches the cap at open, as
/// `the_finder_plate_stops_one_cell_inside_each_side_of_the_window` reads it.
/// The query `q` keeps one 44-char path, which fits a list of 47 cells, and
/// the preview keeps its 37 cells, so the plate refits to the 87 cells from
/// cell 36. Its inner rect runs from cell 37 to cell 121, so on pixel row 455
/// the plate's ground runs from pixel 322 to pixel 1108. The list is cells 37
/// to 83, and its Island and the preview's stand 8 px apart across the
/// separator column, cell 84.
#[test]
fn the_finder_plate_narrows_with_its_results() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "deep-paths",
        "src/main.rs",
        "<Space>p<Settle>q<Settle>",
    );

    expect_plate_sides(&shot, &mut home, (322, 1108), "narrowed_plate");
    expect_islands_apart(&shot, &mut home, 84, 30, "narrowed_islands");
}

/// The palette's argument picker opens at its smallest plate.
///
/// The labels of `many-files` are all shorter than 30 chars and its lines are
/// short, so the plate holds a 33-cell list and takes the 82 cells of its
/// floor, which leave the preview 46 cells. The modal rect is the 82 cells from
/// cell 39, and the box is 24 rows from cell row 13. So on pixel row 455, in
/// the box's body, the plate's ground runs from pixel 349 to pixel 1090, and
/// the list's Island and the preview's stand 8 px apart across the separator
/// column, cell 73.
#[test]
fn the_argument_picker_opens_at_its_smallest_plate() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "many-files",
        "src/alpha.txt",
        ":o<Space><Settle>",
    );

    expect_plate_sides(&shot, &mut home, (349, 1090), "argument_plate");
    expect_islands_apart(&shot, &mut home, 73, 30, "argument_islands");
}

/// The palette's argument picker stops its plate one cell inside each side of
/// the window.
///
/// The `deep-paths` list holds a 161-char path, so the plate reaches the cap,
/// as the finder's plate does there. The box is 22 rows from cell row 14, so
/// pixel row 455 lies in its body, and the list is cells 2 to 119, before the
/// separator column, cell 120.
#[test]
fn the_argument_picker_plate_stops_one_cell_inside_each_side_of_the_window() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "deep-paths",
        "src/main.rs",
        ":o<Space><Settle>",
    );

    expect_plate_sides(&shot, &mut home, (7, 1432), "capped_argument_plate");
    expect_islands_apart(&shot, &mut home, 120, 30, "capped_argument_islands");
}

/// The palette's header is the Cmd Line on the plate's ground, with no title.
///
/// The palette's modal rect is the 128 by 25 cells from cell (16, 12), so the
/// inner rect starts at cell (17, 13), the header band is the pixel rows 234
/// to 265, and the header text draws 1 px right and 7 px down of its cells.
/// The 24-char cwd advances 348 sixteenths at the Ui scale of 232, the glyph
/// starts at 362, and the empty input starts at 391. The caret block there is
/// a bar one char's 15 sixteenths wide, 1 sixteenth under the row's top and 13
/// high. So the one box of the text color in the band covers the pixels from
/// (374, 242) to (381, 256), the 15 px of the boards' caret.
///
/// The cwd in the info color and the dim glyph peak above the ground and at
/// most at 0xd6, where a bold title in `#c59af0` peaks at 0xf0. The row's
/// middle reads the ground, and the muted count ends at the inner rect's right
/// edge. The list Island's top edge stands under the 32 px band.
#[test]
fn the_palette_header_is_the_cmd_line_on_the_ground() {
    let mut home = support::scratch_home();
    let shot = palette_frame(home.path(), ":<Settle>");

    expect_color_box(
        &shot,
        &mut home,
        TEXT,
        234..266,
        (374, 242, 381, 256),
        "cmd_line_caret",
    );
    expect_region(
        &shot,
        &mut home,
        cell_rect(60, 13, 40, 1),
        GROUND,
        "cmd_line_middle",
    );

    let lead = brightest(&shot, (154, 234, 219, 32));
    let count = brightest(&shot, (1230, 241, 56, 18));
    let edge = [pixel(&shot, 700, 265), pixel(&shot, 700, 266)];
    if !(0x12..=0xd6).contains(&lead) || !(0x12..=0x98).contains(&count) || edge != [GROUND, BASE] {
        let frame = keep_frame(&shot, &mut home, "cmd_line");
        panic!(
            "the cwd and the glyph peak at {lead:#04x}, the count peaks at {count:#04x}, and \
             the pixels (700, 265) and (700, 266) read {} and {}, where the cwd and glyph peak \
             in 0x12 to 0xd6, the count in 0x12 to 0x98, and the band's ground {} meets the \
             list's base {}; the frame is {}",
            hex(edge[0]),
            hex(edge[1]),
            hex(GROUND),
            hex(BASE),
            frame.display(),
        );
    }
}

/// A palette line wider than the Cmd Line's row adds a header row, and the
/// body Island under the header starts one row lower.
///
/// A free-typed argument has no status, so a row holds 112 chars from the
/// input's column at 391 sixteenths. The first row breaks after the last space
/// that fits, so `run`, a space, the 60 `a`, and a space fill its 65 chars.
/// The second row holds the 56 `b` and the caret, which starts 812 sixteenths
/// into the row, at pixel 831 of the row from pixel 259.
///
/// The end of the first row reads the ground, where a wrap at the row's last
/// cell puts `b` chars. The pixels (700, 283) and (700, 284) read the band's
/// ground and the list's base, 18 px under the edge of a one-row header.
#[test]
fn a_long_palette_line_adds_a_header_row() {
    let mut home = support::scratch_home();
    let keys = format!(":run {} {}<Settle>", "a".repeat(60), "b".repeat(56));
    let shot = palette_frame(home.path(), &keys);

    expect_region(&shot, &mut home, (831, 259, 8, 18), TEXT, "wrapped_caret");
    expect_region(
        &shot,
        &mut home,
        (841, 259, 8, 18),
        GROUND,
        "wrapped_caret_end",
    );
    expect_region(
        &shot,
        &mut home,
        (945, 241, 60, 18),
        GROUND,
        "wrapped_first_row_end",
    );

    let edge = [pixel(&shot, 700, 283), pixel(&shot, 700, 284)];
    if edge != [GROUND, BASE] {
        let frame = keep_frame(&shot, &mut home, "wrapped_header");
        panic!(
            "the pixels (700, 283) and (700, 284) read {} and {}, where the band's ground {} \
             meets the list's base {}; the frame is {}",
            hex(edge[0]),
            hex(edge[1]),
            hex(GROUND),
            hex(BASE),
            frame.display(),
        );
    }
}

/// A palette line whose head names a command draws the token at full strength
/// and the rest of the command's name after it as a ghost at half strength.
///
/// `:o x` opens the argument picker on a plate of its own. `list_rows_hint`
/// answers the 2 files of `basic-diff`, so the box is the recommended 22 rows
/// from cell row 14. No label is over 30 chars, so the plate is the smallest
/// argument plate, the 82 cells from cell 39. The inner rect starts at cell
/// (40, 15), 23 cells right of and 2 rows under the inner rect of the root box,
/// so the header text stands 207 px right of and 36 px under its place there.
///
/// The token `o` stands in the pixel columns 581 to 588 and the ghost `pen` in
/// 589 to 613, on the pixel rows 277 to 294. The caret block stands in 630 to
/// 637 on 15 of those rows, 278 to 292, so the text color holds most of the
/// rect read there. The token peaks at the 0xf0 of `#c59af0`, and the ghost
/// peaks at the 0x81 of `#695481`.
#[test]
fn the_cmd_line_draws_an_alias_with_its_ghost() {
    let mut home = support::scratch_home();
    let shot = palette_frame(home.path(), ":o x<Settle>");

    let token = brightest(&shot, (581, 277, 8, 18));
    let ghost = brightest(&shot, (591, 277, 20, 18));
    if token <= 0x81 || !(0x12..=0x81).contains(&ghost) {
        let frame = keep_frame(&shot, &mut home, "cmd_line_ghost");
        panic!(
            "the token peaks at {token:#04x} and the ghost at {ghost:#04x}, where the token \
             peaks above 0x81 and the ghost in 0x12 to 0x81; the frame is {}",
            frame.display(),
        );
    }
    expect_region(
        &shot,
        &mut home,
        (630, 277, 8, 18),
        TEXT,
        "cmd_line_ghost_caret",
    );
}

/// A root row's box is 20 px high and 1 px from the next, and its columns
/// stand 8 px apart.
///
/// The list is the 126 cells from cell 17 on the cell rows 15 to 25, so row k
/// covers the pixel rows 270 + 21k to 289 + 21k. The selected first row's box
/// stands 1 px inside each end of the list, so the tab wash fills the pixels
/// from (154, 270) to (1285, 289) and no other pixel of the rows 268 to 290.
/// The name and alias columns take the longest name and first alias of the
/// whole list, 25 and 18 cells, so the signature starts 732 sixteenths into
/// the list. Its 28 chars at the Ui scale of 232 end at pixel column 793, and
/// each description starts 8 px later, at 801. So on the 180 pixel rows from
/// 291 the columns 795 to 800 read the base, and row 1's description
/// brightens the pixels from 801.
#[test]
fn a_root_row_is_twenty_pixels_high() {
    let mut home = support::scratch_home();
    let shot = palette_frame(home.path(), ":<Settle>");

    expect_color_box(
        &shot,
        &mut home,
        TAB_WASH,
        268..291,
        (154, 270, 1285, 289),
        "root_row_box",
    );
    let gap = brightest(&shot, (795, 291, 6, 180));
    let desc = brightest(&shot, (801, 292, 9, 18));
    if gap != 0x1e || desc <= 0x60 {
        let frame = keep_frame(&shot, &mut home, "root_row_columns");
        panic!(
            "the gap before the descriptions peaks at {gap:#04x}, where it reads the base's \
             0x1e, and row 1's description peaks at {desc:#04x}, where it draws above 0x60; \
             the frame is {}",
            frame.display(),
        );
    }
}

/// A root row ends in its Source Tag, a rounded box in the overlay color with
/// the `built-in` label over it, 8 px inside the row's box.
///
/// The list is the 126 cells from cell 17 on the cell rows 15 to 25, and row
/// 1's box covers the pixel rows 291 to 310. At the Small scale of 208 the
/// label `built-in` advances 104 sixteenths, so its box is 122 sixteenths wide
/// and ends at pixel column 1278, 9 px inside the list's right edge. The box
/// stands 2 px under the row's top and is 16 px high, so it covers the pixels
/// from (1209, 293) to (1277, 308). On the selected row 0 the box stands over
/// the row's wash, and the label's left pad reads the box's color. The bold
/// name of row 1 draws in the text color from pixel column 162, 1 px under the
/// row's top.
#[test]
fn a_root_row_ends_in_a_built_in_tag() {
    let mut home = support::scratch_home();
    let shot = palette_frame(home.path(), ":<Settle>");

    expect_color_box(
        &shot,
        &mut home,
        OVERLAY,
        291..311,
        (1209, 293, 1277, 308),
        "built_in_tag",
    );
    expect_region(
        &shot,
        &mut home,
        (1210, 278, 3, 2),
        OVERLAY,
        "built_in_tag_over_the_wash",
    );

    let name = pixels_of(&shot, (162, 292, 117, 18), TEXT);
    if name == 0 {
        let frame = keep_frame(&shot, &mut home, "root_row_name");
        panic!(
            "the name column of row 1 holds no pixel in the text color {}; the frame is {}",
            hex(TEXT),
            frame.display(),
        );
    }
}

/// The doc island is 150 px high, 8 px under the list's Island.
///
/// The list is the cell rows 15 to 25, and its Island ends 8 px under them,
/// at pixel row 475. The doc is the cell rows 27 to 34, and its Island stands
/// 2 px over them and 4 px under them, so it covers the pixel rows 484 to 633.
/// At pixel column 700 the rows 475, 484, and 633 read the base, and the rows
/// 476, 483, and 634 read the plate's ground.
#[test]
fn the_doc_island_is_one_hundred_and_fifty_pixels_high() {
    let mut home = support::scratch_home();
    let shot = palette_frame(home.path(), ":<Settle>");

    let rows = [475, 484, 633, 476, 483, 634].map(|y| pixel(&shot, 700, y));
    if rows != [BASE, BASE, BASE, GROUND, GROUND, GROUND] {
        let frame = keep_frame(&shot, &mut home, "doc_island");
        panic!(
            "at pixel column 700 the rows 475, 484, 633, 476, 483, and 634 read {}, where \
             the first three read the base {} and the rest the ground {}; the frame is {}",
            rows.map(hex).join(", "),
            hex(BASE),
            hex(GROUND),
            frame.display(),
        );
    }
}

/// The doc island under the command list names the selected command and ends
/// its first line in the command's Source Tag, 10 px after the name.
///
/// The doc is the cell rows 27 to 34, and its first line stands 6 px into its
/// first row, on the pixel rows 492 to 509 from pixel column 162. The name
/// `files` advances 5 cells, so the tag's box starts 10 px after it, 114
/// sixteenths into the doc, and stands 1 px under the line's top. Its 122
/// sixteenths, the label's 104 at the Small scale of 208 and 9 at each side,
/// cover the pixels from (217, 493) to (285, 508). The 4 px under the first
/// line read the base, and the usage line draws in the text color from pixel
/// row 514.
#[test]
fn the_doc_island_tags_the_selected_command() {
    let mut home = support::scratch_home();
    let shot = palette_frame(home.path(), ":files<Settle>");

    expect_color_box(
        &shot,
        &mut home,
        OVERLAY,
        484..512,
        (217, 493, 285, 508),
        "doc_tag",
    );
    expect_region(&shot, &mut home, (162, 510, 200, 4), BASE, "doc_item_gap");
    let usage = brightest(&shot, (162, 514, 90, 18));
    if usage <= 0xa0 {
        let frame = keep_frame(&shot, &mut home, "doc_usage");
        panic!(
            "the usage line peaks at {usage:#04x}, where it draws above 0xa0; the frame is {}",
            frame.display(),
        );
    }
}

/// The root list ends in the `action` row under a 1 px rule, and the row's
/// Source Tag reads `internal` on the internal tint.
///
/// Thirty pages down select the last row, since a page steps half of the 9
/// rows that the list shows whole. The list's 11 cell rows hold 199 px, and
/// the `action` row takes 28 px with the 7 px of space over its box, so 8 rows
/// of 21 px stand over it, where 9 would need 217. The 7 px start at pixel row
/// 438, and the rule runs along pixel row 442, 4 px down. The selected row's
/// box covers the pixel rows 445 to 464 in the tab wash, 1 px inside each end
/// of the list, and its tag's box covers the pixels from (1209, 447) to (1277,
/// 462). The row above keeps its `built-in` tag, and the space over the rule
/// reads the base.
///
/// The palette settles before the pages, since a page before the list's first
/// frame steps one row.
#[test]
fn the_root_list_ends_in_the_action_row_under_a_rule() {
    let mut home = support::scratch_home();
    let keys = format!(":<Settle>{}<Settle>", "<PageDown>".repeat(30));
    let shot = palette_frame(home.path(), &keys);

    let rule = longest_run(&shot, (170, 442, 1000), DIVIDER);
    if rule != 1000 {
        let frame = keep_frame(&shot, &mut home, "action_rule");
        panic!(
            "the longest run of the divider color {} on the pixel row 442 is {rule} px, where \
             the rule runs 1000 px from x 170; the frame is {}",
            hex(DIVIDER),
            frame.display(),
        );
    }
    expect_color_box(
        &shot,
        &mut home,
        TAB_WASH,
        440..468,
        (154, 445, 1285, 464),
        "action_row_wash",
    );
    expect_color_box(
        &shot,
        &mut home,
        TINT_INTERNAL,
        440..468,
        (1209, 447, 1277, 462),
        "internal_tag",
    );
    expect_region(
        &shot,
        &mut home,
        (1210, 425, 3, 2),
        OVERLAY,
        "built_in_tag_above",
    );
    expect_region(&shot, &mut home, (500, 439, 1, 1), BASE, "action_row_space");
}

/// A pick list marks its selected row with the tab wash.
///
/// The `demo` list holds two rows, so the palette box is the 128 by 22 cells
/// from cell (16, 14). The list starts on cell row 17, pixel row 306, and its
/// rows are pixel rows. The selected first row's box reads the tab wash 20 px
/// high from pixel (154, 306) to (1285, 325), 1 px inside each end of the
/// list. Pixel row 326, the 1 px between the two rows, reads the base, and so
/// does the second row at pixel (500, 333).
///
/// The config file holds two backslashes before each `n`, and the config
/// reader turns them into one, so `printf` prints the two rows.
#[test]
// The scratch config is this test's own disk state, set up before the child runs.
#[allow(clippy::disallowed_methods)]
fn the_pick_list_marks_its_selected_row() {
    let mut home = support::scratch_home();
    std::fs::write(
        home.path().join("config/stoat/config.stcfg"),
        concat!(
            "on init {\n    direnv.load = false;\n}\n",
            r#"command demo { arg item = pick("printf 'alpha\\nbeta\\n'"); "#,
            r#"run = shell("true"); output = notify; }"#,
            "\n",
        ),
    )
    .expect("the scratch stoat config");
    let shot = palette_frame(home.path(), ":demo<Space><Wait:500><Settle>");

    expect_color_box(
        &shot,
        &mut home,
        TAB_WASH,
        304..327,
        (154, 306, 1285, 325),
        "pick_row",
    );
    expect_region(&shot, &mut home, (500, 326, 1, 1), BASE, "pick_row_gap");
    expect_region(&shot, &mut home, (500, 333, 1, 1), BASE, "pick_second_row");
}

/// The `action` list draws each PascalCase name bold in the info color, and
/// no row ends in a Source Tag.
///
/// The bare token lists the internal actions from the list's top, pixel row
/// 270. The second row's name then stands from pixel column 162 on the pixel
/// rows 292 to 309, in its 22 cells. A root row's tag stands in the pixels
/// from x 1200 to 1286, and those pixels hold no tag box of either tint over
/// the 198 pixel rows from 270.
#[test]
fn the_action_list_draws_names_in_the_info_color_and_no_tag() {
    let mut home = support::scratch_home();
    let shot = palette_frame(home.path(), ":action <Settle>");

    let name = pixels_of(&shot, (162, 292, 198, 18), INFO);
    let tags = [OVERLAY, TINT_INTERNAL].map(|tint| pixels_of(&shot, (1200, 270, 87, 198), tint));
    if name == 0 || tags != [0, 0] {
        let frame = keep_frame(&shot, &mut home, "action_list");
        panic!(
            "the second row's name holds {name} pixels of {}, where it holds some, and the tag \
             column holds {} pixels of {} and {} of {}, where it holds none; the frame is {}",
            hex(INFO),
            tags[0],
            hex(OVERLAY),
            tags[1],
            hex(TINT_INTERNAL),
            frame.display(),
        );
    }
}

/// The palette's key line ends in the note that names the two namespaces.
///
/// The key line is the plate's, on cell row 35, and its text draws 7 px down.
/// The ground shows behind the line's middle, between the hints at its left
/// end and the note at its right end. The note brightens the pixels from x
/// 1010 to 1280.
#[test]
fn the_palette_key_line_ends_in_the_namespace_note() {
    let mut home = support::scratch_home();
    let shot = palette_frame(home.path(), ":<Settle>");

    expect_key_line(&shot, &mut home, 35, (17, 143), 800, "palette_key_line");
    let note = brightest(&shot, (1010, 637, 270, 18));
    if note <= 0x11 {
        let frame = keep_frame(&shot, &mut home, "palette_note");
        panic!(
            "the brightest channel at the key line's right end is {note:#04x}, where the note \
             draws brighter than 0x11; the frame is {}",
            frame.display(),
        );
    }
}

/// Up on the palette's first row lists History under a `history` chip.
///
/// Two commands run first, so History holds two lines. The chip
/// `history 1 / 2` advances 176 sixteenths at the Caption scale of 216, so its
/// box is 198 sixteenths wide, and it ends 4 sixteenths inside the row's end at
/// cell 143.
///
/// History draws pixel rows on a list from cell 17 to cell 143. The selected
/// first row's box reads the tab wash from pixel row 270, 20 px high and 1 px
/// inside each end of the list. One Island covers the row between the list
/// and the doc, cell row 26. The second row starts 1 px under that box, so its
/// line stands on pixel row 292. Its U+21BA mark draws in the disabled color
/// from pixel 162, 8 px into its box, and its age `now` draws muted at the
/// Caption size from pixel 1254 to the 1278 that ends 8 px inside the box.
#[test]
fn up_lists_history_under_a_chip() {
    let mut home = support::scratch_home();
    let shot = palette_frame(
        home.path(),
        ":pwd<Enter><Settle>:wrap<Enter><Settle>:<Up><Settle>",
    );

    expect_color_box(
        &shot,
        &mut home,
        TINT_SPECIAL,
        234..266,
        (1174, 241, 1285, 258),
        "history_chip",
    );
    expect_color_box(
        &shot,
        &mut home,
        TAB_WASH,
        268..291,
        (154, 270, 1285, 289),
        "history_selected_row",
    );
    expect_region(&shot, &mut home, (700, 480, 1, 1), BASE, "history_island");
    let mark = brightest(&shot, (162, 292, 9, 18));
    let age = brightest(&shot, (1254, 292, 24, 18));
    if !(0x1e < mark && mark <= 0x6d && 0x1e < age && age <= 0x98) {
        let frame = keep_frame(&shot, &mut home, "history_rows");
        panic!(
            "the second row's mark reads {mark:#04x}, where it draws above 0x1e and at most \
             0x6d, and its age reads {age:#04x}, where it draws above 0x1e and at most 0x98; \
             the frame is {}",
            frame.display(),
        );
    }
}

/// The words typed before Up narrow History in any order, under a chip that
/// names them.
///
/// The command `:o unstaged.txt` runs first. The needle `txt o` holds the two
/// words of that line in the other order, so only the word rule finds the
/// line. The chip `history · txt o · 1 / 1` is 23 chars, which advance 311
/// sixteenths, so its box is 333 sixteenths wide, and it ends 4 sixteenths
/// inside the row's end at cell 143.
#[test]
fn keywords_narrow_history_under_a_wider_chip() {
    let mut home = support::scratch_home();
    let shot = palette_frame(
        home.path(),
        ":o unstaged.txt<Enter><Settle>:txt o<Up><Settle>",
    );

    expect_color_box(
        &shot,
        &mut home,
        TINT_SPECIAL,
        234..266,
        (1098, 241, 1285, 258),
        "keyword_chip",
    );
}

/// The rows of modified files in the `:o` list end in the `M` mark, and
/// S-Tab steps the list to those files alone.
///
/// The smallest argument plate holds its list in cells 40 to 72, each label
/// from cell 41, pixel column 369, and a mark in the pixel columns 638 to 646,
/// 11 px inside the list's right edge. The selected result is the first, whose
/// box starts on the top pixel row of the first cell row from 10 whose pixel
/// (623, row * 18 + 9) reads the tab wash, and the results after it stand
/// 21 px apart from that pixel row y.
/// Under All the list reads `.gitignore`, `Cargo.toml`, `src/main.rs`, and
/// `src/util.rs`, so the third result, from y + 42, holds text and the `M` of
/// `src/main.rs` in the danger color, whose red stands more than 60 over its
/// blue. Under Modified, the second result, from y + 21, holds the `M` of
/// `src/util.rs`, and the 20 pixel rows from y + 42 are blank.
///
/// Both lists take their marks from a background git status pass, which can
/// answer after the frame has stood still for a settle's 250 ms, so each frame
/// waits for its marks before it is read.
#[test]
fn the_file_argument_marks_modified_rows_and_cycles_to_them() {
    let selected_top = |shot: &Snapshot| {
        (10..40u32)
            .find(|&row| pixel(shot, 623, row * 18 + 9) == TAB_WASH)
            .map(|row| row * 18)
    };
    let marked = |shot: &Snapshot, y: u32| {
        let danger = |[r, _, b]: [u8; 3]| i32::from(r) - i32::from(b) > 60;
        pixels_where(shot, (638, y, 9, 20), danger) > 0
    };

    let mut home = support::scratch_home();
    let mut session = spawn_settled(home.path(), "rust-diff", "Cargo.toml");
    play(&mut session, ":o<Space>");
    wait_for(&mut session, "the All list's marks", |shot| {
        selected_top(shot).is_some_and(|y| marked(shot, y + 42))
    });
    let all = session.snapshot().expect("a snapshot");
    play(&mut session, "<S-Tab>");
    wait_for(&mut session, "the Modified list", |shot| {
        selected_top(shot).is_some_and(|y| marked(shot, y + 21))
    });
    let modified = session.snapshot().expect("a snapshot");
    let checks = match (selected_top(&all), selected_top(&modified)) {
        (Some(all_y), Some(modified_y)) => [
            (
                "the third result holds the M of src/main.rs",
                marked(&all, all_y + 42),
            ),
            (
                "the third result holds text",
                distinct_colors(&all, (369, all_y + 42, 9, 20)) > 1,
            ),
            (
                "the second result holds the M of src/util.rs",
                marked(&modified, modified_y + 21),
            ),
            (
                "the Modified list holds two results",
                distinct_colors(&modified, (369, modified_y + 42, 279, 20)) == 1,
            ),
        ],
        _ => [("each frame holds a selected row", false); 4],
    };

    let failed: Vec<&str> = checks
        .iter()
        .filter(|(_, held)| !held)
        .map(|(check, _)| *check)
        .collect();
    if !failed.is_empty() {
        let all_frame = keep_frame(&all, &mut home, "file_argument_all");
        let modified_frame = keep_frame(&modified, &mut home, "file_argument_modified");
        panic!(
            "the file argument list fails {failed:?}; the frames are {} and {}",
            all_frame.display(),
            modified_frame.display(),
        );
    }
}

/// The frame the basic-diff scene settles on after `keys` play, where the
/// child's home is `home` and its temporary files go under `home/t`.
///
/// The fixture then lives at `<home>/t/stoat-fixture-` and six more chars, so a
/// Cmd Line's cwd reads `~/t/stoat-fixture-` and those six chars, 24 chars on
/// every host. The home is canonical, as the fixture's own path is. The
/// session ends before this returns, as in [`settled_frame`].
fn palette_frame(home: &Path, keys: &str) -> Snapshot {
    let home = home.canonicalize().expect("a canonical scratch home");
    let temp = home.join("t");
    std::fs::create_dir(&temp).expect("the scratch temporary directory");

    let mut scene = ermine_scene("basic-diff", "unstaged.txt", &home);
    scene.extra_env.extend([
        ("HOME".to_owned(), home.to_string_lossy().into_owned()),
        ("TMPDIR".to_owned(), temp.to_string_lossy().into_owned()),
    ]);
    let mut session = spawn_scene(scene);
    wait_for_diff(&mut session);

    play(&mut session, keys);
    session.snapshot().expect("a snapshot")
}

/// Panics unless a plate's ground on pixel row 455 runs from pixel `left` to
/// pixel `right`, where the pixel outside each of them reads off the plate.
fn expect_plate_sides(shot: &Snapshot, home: &mut TempDir, (left, right): (u32, u32), what: &str) {
    let reads = [left - 1, left, right, right + 1].map(|x| pixel(shot, x, 455));
    if reads.map(|color| color == GROUND) == [false, true, true, false] {
        return;
    }

    let frame = keep_frame(shot, home, what);
    panic!(
        "{what}: the pixels {}, {left}, {right}, and {} of pixel row 455 read {}, where only \
         {left} and {right} belong to the ground {}; the frame is {}",
        left - 1,
        right + 1,
        reads.map(hex).join(", "),
        hex(GROUND),
        frame.display(),
    );
}

/// The finder plate casts the boards' modal shadow, `0 18px 40px
/// rgba(0,0,0,0.6)`, which reaches past 60 px under the plate.
///
/// The box's modal rect is the 82 by 32 cells from cell (39, 9), and the
/// plate's bottom edge stands 10 px into its last row, cell row 40. The pixel
/// 30 px under that edge at the plate's middle column lies 12 px past the
/// shadow rect's bottom, where the blur still lays about a sixth of black over
/// the editor surface under the overlay, [`SCRIM_BASE`]. The shadow lies over
/// the overlay, as the boards lay it.
#[test]
fn the_file_finder_box_casts_the_modal_shadow() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>p<Settle>",
    );

    let (x, _, width, _) = cell_rect(39, 9, 82, 32);
    let (_, last_row, _, _) = cell_rect(39, 40, 1, 1);
    let plate_bottom = last_row + 10;
    let under = dominant_color(&shot, (x + width / 2, plate_bottom + 30, 1, 1));
    if under
        .iter()
        .zip(SCRIM_BASE)
        .any(|(&found, overlaid)| found >= overlaid)
    {
        let frame = keep_frame(&shot, &mut home, "finder_shadow");
        panic!(
            "the pixel 30 px under the finder plate reads {}, not darker than {} in every \
             channel; the frame is {}",
            hex(under),
            hex(SCRIM_BASE),
            frame.display(),
        );
    }
}

/// The file finder's box is the boards' ground plate, `background: #0c0e11`,
/// with no hairline, and its preview pane sits on the base surface.
///
/// The box's modal rect is the 82 by 32 cells from cell (39, 9), so its inner
/// rect runs from cell (40, 10) up to cell (120, 40). The plate's top is the top
/// of the header row, cell row 10. Its sides stand 11 px outside the inner
/// rect, and its bottom stands 10 px into the modal rect's last row, cell row
/// 40. Each edge reads one pixel on each side, the ground inside and the
/// shadowed panes outside. The header row reads the ground where no text
/// covers it, and no pixel along the plate's sides takes the hairline color.
///
/// The base cell sits in the preview, under the six lines of the file it shows.
///
/// The rule under the preview's path header runs 2 px into cell row 13, the
/// preview's first row, on pixel row 236, 24 px under the preview Island's
/// top, in the divider color, as a rule on the editor surface draws. The pixel
/// row above it reads the base surface.
///
/// The preview draws at Preview Scale from pixel (666, 239), 5 px into cell
/// (74, 13), and numbers its lines in four 5 px digit cells, pixels 666 to
/// 685, before its rule. Source row r takes the 11 pixel rows from 239 + 11r,
/// so the pixel rows 252 to 262 hold the numbers of rows 1 and 2 in the muted
/// color and no text, and peak above the base surface and at most at the
/// muted color. The pixel rows 329 to 339 lie past the file's seven lines,
/// which end at pixel row 316, and hold no number.
#[test]
fn the_file_finder_box_draws_as_the_ground_plate() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>p<Settle>",
    );

    let (left, top, _, _) = cell_rect(40, 10, 1, 1);
    let (right, last_row, _, _) = cell_rect(120, 40, 1, 1);
    let (left, right, bottom) = (left - 11, right + 11, last_row + 10);
    let (middle_x, middle_y) = ((left + right) / 2, (top + bottom) / 2);
    let edges = [
        ("left", (left - 1, middle_y), (left, middle_y)),
        ("right", (right, middle_y), (right - 1, middle_y)),
        ("top", (middle_x, top - 1), (middle_x, top)),
        ("bottom", (middle_x, bottom), (middle_x, bottom - 1)),
    ];
    for (side, (outside_x, outside_y), (inside_x, inside_y)) in edges {
        let outside = pixel(&shot, outside_x, outside_y);
        let inside = pixel(&shot, inside_x, inside_y);
        if outside == GROUND || inside != GROUND {
            let frame = keep_frame(&shot, &mut home, "finder_plate");
            panic!(
                "the plate's {side} edge reads {} outside and {} inside, where only the \
                 inside belongs to the ground {}; the frame is {}",
                hex(outside),
                hex(inside),
                hex(GROUND),
                frame.display(),
            );
        }
    }

    expect_region(
        &shot,
        &mut home,
        cell_rect(60, 10, 20, 1),
        GROUND,
        "finder_header",
    );
    let sides = [
        (left, top, 9, bottom - top),
        (right - 9, top, 9, bottom - top),
    ];
    let hairline: usize = sides
        .into_iter()
        .map(|side| pixels_of(&shot, side, STRONG))
        .sum();
    if hairline > 0 {
        let frame = keep_frame(&shot, &mut home, "finder_hairline");
        panic!(
            "{hairline} pixels on the plate's sides take the hairline color {}; the frame is {}",
            hex(STRONG),
            frame.display(),
        );
    }

    expect_region(
        &shot,
        &mut home,
        cell_rect(110, 27, 1, 1),
        BASE,
        "finder_preview",
    );

    let (x, _, width, _) = cell_rect(110, 12, 1, 1);
    expect_region(
        &shot,
        &mut home,
        (x, 235, width, 1),
        BASE,
        "preview_header_over_rule",
    );
    expect_region(
        &shot,
        &mut home,
        (x, 236, width, 1),
        DIVIDER,
        "preview_header_rule",
    );

    let peak = |color: [u8; 3]| color.into_iter().max().expect("a color has channels");
    let first = brightest(&shot, (666, 252, 20, 11));
    let past_end = brightest(&shot, (666, 329, 20, 11));
    if !(peak(BASE) + 1..=peak(MUTED)).contains(&first) || past_end != peak(BASE) {
        let frame = keep_frame(&shot, &mut home, "preview_numbers");
        panic!(
            "the number column peaks at {first:#04x} on the first row and at {past_end:#04x} \
             past the file's end; the frame is {}",
            frame.display(),
        );
    }
}

/// The finder preview's path header is the boards' 24 px band over a 1 px rule.
///
/// On the smallest plate the preview is cells 74 to 119, its header is cell
/// row 12, and its Island's top is pixel row 212. The rule fills the 417 px of
/// pixel row 236 from pixel column 666, 24 px under that top, and pixel row
/// 233, where the rule stood on whole cells, reads the base. The shown lines
/// of a one-line file draw at the Caption size in the muted color, 1 px over
/// the header's first row, and end 10 px inside the Island, so the pixels from
/// (1004, 215) peak above the base and at most at the muted color, and the 6 px
/// right of them read the base.
///
/// The preview's pool starts on cell row 13, the rule's row, 5 px into it.
/// The 2 px under the rule, pixel rows 237 and 238, show the live Island in
/// the base, and the number of the first source line lights the pixels from
/// (666, 239).
#[test]
fn the_preview_header_is_a_twenty_four_pixel_band() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "many-files",
        "src/alpha.txt",
        "<Space>p<Settle>",
    );

    let rule = longest_run(&shot, (666, 236, 417), DIVIDER);
    let label = brightest(&shot, (1004, 215, 69, 18));
    if rule != 417 || pixel(&shot, 900, 233) != BASE || !(0x1f..=0x98).contains(&label) {
        let frame = keep_frame(&shot, &mut home, "preview_header_band");
        panic!(
            "the rule's longest run on pixel row 236 is {rule} px where it is 417, pixel \
             (900, 233) reads {}, and the label peaks at {label:#04x}; the frame is {}",
            hex(pixel(&shot, 900, 233)),
            frame.display(),
        );
    }
    let base = BASE.into_iter().max().expect("a color has channels");
    let under_rule = brightest(&shot, (666, 237, 417, 2));
    let number = brightest(&shot, (666, 239, 60, 11));
    if under_rule != base || number <= 0x40 {
        let frame = keep_frame(&shot, &mut home, "preview_first_line");
        panic!(
            "the 2 px under the rule peak at {under_rule:#04x} where they read the base's \
             {base:#04x}, and the first line's number peaks at {number:#04x}, at most 0x40; \
             the frame is {}",
            frame.display(),
        );
    }
    expect_region(
        &shot,
        &mut home,
        (1074, 215, 6, 18),
        BASE,
        "preview_header_label_end",
    );
}

/// The file finder's preview draws at Preview Scale, so its lines stand on the
/// 11 px pitch of a 5 by 11 px cell, where the grid's 9 by 18 px cell stands
/// them 18 px apart.
///
/// The preview starts at pixel (666, 239), 5 px into cell (74, 13), and its
/// digits take its first four scaled cells, pixels 666 to 685, which hold no
/// rule and no text. The pixel rows there that hold a digit form one band per
/// line, and the first five bands start at pixel rows 241, 252, 263, 274, and
/// 285.
#[test]
fn the_finder_preview_draws_at_preview_scale() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>p<Settle>",
    );

    let base = BASE.into_iter().max().expect("a color has channels");
    let lit = |y: u32| brightest(&shot, (666, y, 20, 1)) > base;
    let tops: Vec<u32> = (239..400)
        .filter(|&y| lit(y) && !lit(y - 1))
        .take(5)
        .collect();
    if tops != [241, 252, 263, 274, 285] {
        let frame = keep_frame(&shot, &mut home, "preview_scale");
        panic!(
            "the preview's number bands start at pixel rows {tops:?}, not 11 px apart from row \
             241; the frame is {}",
            frame.display(),
        );
    }
}

/// The file finder's preview rules its number column off from its text as the
/// PreviewZoom board does, with a 1 px rule in the divider color 24 px right of
/// the preview's left edge.
///
/// The preview starts at pixel (666, 239), so the rule stands in pixel column
/// 690. On the first line's row, pixel row 244, that pixel reads the divider,
/// and the pixel on each side of it reads the base surface.
#[test]
fn the_finder_preview_rules_off_its_numbers() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>p<Settle>",
    );

    let row = [689, 690, 691].map(|x| pixel(&shot, x, 244));
    if row != [BASE, DIVIDER, BASE] {
        let frame = keep_frame(&shot, &mut home, "preview_rule");
        panic!(
            "pixels 689 to 691 of pixel row 244 read {}, {}, and {}, where the divider {} \
             stands between two pixels of the base {}; the frame is {}",
            hex(row[0]),
            hex(row[1]),
            hex(row[2]),
            hex(DIVIDER),
            hex(BASE),
            frame.display(),
        );
    }
}

/// A finder row draws no type-tag column. Its label starts one cell into the
/// list and reads its directory muted, its name bold in the text color, and
/// its extension bold in the tag color of the file type, as FinderShared draws
/// a row.
///
/// The list is cells 40 to 72 from pixel row 216, a label starts at cell 41,
/// pixel column 369, and the `M` of a modified file stands in the pixel
/// columns 638 to 646, 11 px inside the list's right edge, in the danger color.
/// Result k takes the pixel rows from 216 + 21k, 20 of them. The first result
/// from result 1 with a pixel there whose red stands more than 60 over its blue
/// is `src/main.rs`. Its pixel columns 369 to 404, `src/`, hold muted ink
/// and no pixel of the text or warm colors. The columns 405 to 440, `main`,
/// hold a pixel of the near-white text. The columns 441 to 467, `.rs`, hold a
/// pixel of the warm Rust tag color. In the result above it, `Cargo.toml`, the
/// columns 414 to 458, `.toml`, hold a pixel of the violet config tag color.
#[test]
fn the_finder_row_colors_its_directory_name_and_extension() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "rust-diff", "Cargo.toml", "<Space>p<Settle>");

    let count = |rect: PixelRect, pred: fn([u8; 3]) -> bool| pixels_where(&shot, rect, pred);
    fn gap(a: u8, b: u8) -> i32 {
        i32::from(a) - i32::from(b)
    }
    let marked = |y| count((638, y, 9, 20), |[r, _, b]| gap(r, b) > 60) > 0;
    let Some(y) = (1..23).map(|k| 216 + 21 * k).find(|&y| marked(y)) else {
        let frame = keep_frame(&shot, &mut home, "finder_row_colors");
        panic!(
            "no result from result 1 holds a danger mark in the pixel columns 638 to 646; the \
             frame is {}",
            frame.display(),
        );
    };

    let checks = [
        ("src/ holds ink", brightest(&shot, (369, y, 36, 20)) > 0x40),
        (
            "src/ holds no text-bright pixel",
            count((369, y, 36, 20), |[r, _, _]| r > 0xa0) == 0,
        ),
        (
            "src/ holds no warm pixel",
            count((369, y, 36, 20), |[r, _, b]| gap(r, b) > 40) == 0,
        ),
        (
            "main holds the near-white text",
            count((405, y, 36, 20), |[r, _, b]| {
                r > 0xa0 && gap(r, b).abs() <= 24
            }) > 0,
        ),
        (
            ".rs holds the warm Rust tag color",
            count((441, y, 27, 20), |[r, _, b]| gap(r, b) > 40) > 0,
        ),
        (
            ".toml holds the violet config tag color",
            count((414, y - 21, 45, 20), |[r, g, b]| {
                gap(b, g) > 30 && gap(r, g) > 20
            }) > 0,
        ),
    ];
    let failed: Vec<&str> = checks
        .iter()
        .filter(|(_, held)| !held)
        .map(|(check, _)| *check)
        .collect();
    if !failed.is_empty() {
        let frame = keep_frame(&shot, &mut home, "finder_row_colors");
        panic!(
            "on the result from pixel row {y}, src/main.rs, and the result above it, these \
             checks fail: {failed:?}; the frame is {}",
            frame.display(),
        );
    }
}

/// A selected finder result that wraps draws one box over both of its lines,
/// and its continuation line starts with the Wrap Mark two cells in.
///
/// The plate reaches the cap, so the list is cells 2 to 119 and its labels take
/// 115 cells from cell 3. The query `z` keeps only the 161-char path, whose
/// lines of 110 and 51 chars stand 1 px and 19 px under the list's top at pixel
/// row 216. Its box is those 36 px and 1 px over and under them, so the tab
/// wash fills the pixels from (19, 216) to (1076, 253) and no other pixel of
/// the pixel rows 212 to 257, and the pixel (860, 254) under the box reads the
/// base. On the continuation line, from pixel row 235, cell 3 holds one color,
/// and cell 5 holds the mark, brighter than the wash's 0x52 and at most 2 above
/// the 0x6d of the mark's color. The 18 pixel rows under the box hold the base
/// alone over the list.
#[test]
fn the_finder_boxes_every_row_of_a_wrapped_selection() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "deep-paths",
        "src/main.rs",
        "<Space>pz<Settle>",
    );

    expect_color_box(
        &shot,
        &mut home,
        TAB_WASH,
        212..258,
        (19, 216, 1076, 253),
        "wrapped_selection_box",
    );

    let mut failed = Vec::new();
    if pixel(&shot, 860, 254) != BASE {
        failed.push("the base at the pixel (860, 254) under the box".to_owned());
    }
    if distinct_colors(&shot, (27, 235, 9, 18)) != 1 {
        failed.push("one color in cell 3 of the continuation line".to_owned());
    }
    if !(0x53..=0x6f).contains(&brightest(&shot, (45, 235, 9, 18))) {
        failed.push("the Wrap Mark in cell 5 of the continuation line".to_owned());
    }
    let under = (18, 254, 1062, 18);
    if distinct_colors(&shot, under) != 1 || pixel(&shot, under.0, under.1) != BASE {
        failed.push("the base alone under the box".to_owned());
    }
    if !failed.is_empty() {
        let frame = keep_frame(&shot, &mut home, "wrapped_selection");
        panic!(
            "these checks fail: {failed:?}; the frame is {}",
            frame.display(),
        );
    }
}

/// The finder colors a C file's extension with the C tag, the accent in
/// ermine_night.
///
/// The query `z` keeps only the 161-char path, which ends in `.c`. Its second
/// line, from pixel row 235, holds 51 chars from cell 7, so `.c` stands in
/// cells 56 and 57, from pixel column 504. Those 18 by 18 px hold a pixel whose
/// blue stands more than 60 over its red, as the accent's does and the tab wash
/// under it does not.
#[test]
fn the_finder_colors_a_c_extension() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "deep-paths",
        "src/main.rs",
        "<Space>pz<Settle>",
    );

    let accent = |[r, _, b]: [u8; 3]| i32::from(b) - i32::from(r) > 60;
    if pixels_where(&shot, (504, 235, 18, 18), accent) == 0 {
        let frame = keep_frame(&shot, &mut home, "c_extension");
        panic!(
            "the cells of .c hold no pixel of the accent; the frame is {}",
            frame.display(),
        );
    }
}

/// A finder result that wraps grows by one 18 px line, and each neighbour keeps
/// a 20 px row of its own.
///
/// The plate reaches the cap, so the labels take 115 cells from cell 3. The
/// query `v` keeps the three long paths, and the second, the 161-char path,
/// takes two lines. The selected result's box in the tab wash covers its lines
/// and 1 px over and under them, as
/// `the_finder_boxes_every_row_of_a_wrapped_selection` reads it. With each
/// result selected in turn, the box spans the pixel rows 216 to 235, 237 to
/// 274, and 276 to 295, so the results stand 21 px apart and the wrapped one
/// is 18 px taller than its neighbours.
///
/// The box reads the rows of the wash rather than the rows of the text, whose
/// top moves by a pixel with the glyphs a line holds, as a `/` stands taller
/// than a letter.
#[test]
fn a_wrapped_finder_row_grows_by_one_line_and_its_neighbours_keep_one_row() {
    let mut home = support::scratch_home();
    let mut session = spawn_settled(home.path(), "deep-paths", "src/main.rs");
    let steps = [
        ("<Space>pv<Settle>", 216, 235, "first_result_box"),
        ("<Down><Settle>", 237, 274, "wrapped_result_box"),
        ("<Down><Settle>", 276, 295, "third_result_box"),
    ];
    for (keys, top, bottom, what) in steps {
        play(&mut session, keys);
        let shot = session.snapshot().expect("a snapshot");
        expect_color_box(
            &shot,
            &mut home,
            TAB_WASH,
            212..300,
            (19, top, 1076, bottom),
            what,
        );
    }
}

/// The code search preview marks the line its selected match lands on, as the
/// PreviewZoom board draws that row.
///
/// The preview starts at pixel (585, 90), cell (65, 5), and lays its lines on
/// the 11 px Preview Scale row. The query matches the sixth line of
/// staged.txt, so the mark takes pixel rows 145 to 155. On pixel row 150 a
/// 2 px accent bar fills pixel columns 585 and 586, and the tab wash follows
/// it out to the text. Pixel row 144, above the mark, reads the base surface.
#[test]
fn the_code_search_preview_marks_the_match_line() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>/foxtrot<Settle>",
    );

    let mark = [585, 586, 587, 700].map(|x| pixel(&shot, x, 150));
    let above = [585, 587, 700].map(|x| pixel(&shot, x, 144));
    if mark != [ACCENT, ACCENT, TAB_WASH, TAB_WASH] || above != [BASE; 3] {
        let frame = keep_frame(&shot, &mut home, "preview_mark");
        panic!(
            "pixel row 150 reads {} at columns 585, 586, 587, and 700, where the mark is \
             two pixels of the accent {} and then the tab wash {}; pixel row 144 reads {} at \
             columns 585, 587, and 700, where the base is {}; the frame is {}",
            mark.map(hex).join(", "),
            hex(ACCENT),
            hex(TAB_WASH),
            above.map(hex).join(", "),
            hex(BASE),
            frame.display(),
        );
    }
}

/// The commit picker's diff preview draws at Preview Scale, so its rows stand
/// on the 11 px pitch of a 5 by 11 px cell, where the grid's 9 by 18 px cell
/// stands them 18 px apart.
///
/// The initial commit's diff shows staged.txt's six lines in its right column,
/// and pixels 740 to 799 of that column hold their numbers and text. The pixel
/// rows there that hold text form one band per row, and the first five bands
/// start at pixel rows 427, 438, 449, 460, and 471.
#[test]
fn the_commit_picker_preview_draws_at_preview_scale() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>hl<Settle>",
    );

    let base = BASE.into_iter().max().expect("a color has channels");
    let lit = |y: u32| brightest(&shot, (740, y, 60, 1)) > base;
    let tops: Vec<u32> = (405..600)
        .filter(|&y| lit(y) && !lit(y - 1))
        .take(5)
        .collect();
    if tops != [427, 438, 449, 460, 471] {
        let frame = keep_frame(&shot, &mut home, "commit_preview_scale");
        panic!(
            "the commit diff's text bands start at pixel rows {tops:?}, not 11 px apart from \
             row 427; the frame is {}",
            frame.display(),
        );
    }
}

/// The Pane Picker draws its badge as the board draws it.
///
/// The badge is an accent box of 9 by 6 cells with 10 px corners and a 2 px
/// border in the window ground, and a shadow falls under it.
///
/// `<Space>as` splits the window and moves the focus to the right pane, so the
/// one badge sits in the left pane. That pane takes columns 1 to 74, and rows
/// 2 to 47 between the tab bar's band and its status band, so the box centers
/// with its top-left cell at (33, 22).
/// The cell one in from that corner lies inside the box and left of the digit.
///
/// The pixel on the box's left edge four rows down lies outside the 10 px
/// arc, so it shows neither the fill nor the border. The pixel 40 px along the
/// top edge and one row down lies on the border. The shadow falls 10 px down,
/// so the blank pane 14 px under the box's middle darkens, and the pane 14 px
/// over it keeps the base.
#[test]
fn the_pane_picker_badge_draws_the_accent_box() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>as<Settle><Space>ae<Settle>",
    );
    let (col, row) = (33, 22);

    expect_region(
        &shot,
        &mut home,
        cell_rect(col + 1, row + 1, 1, 1),
        ACCENT,
        "pane_badge_fill",
    );

    let (x, y, width, height) = cell_rect(col, row, 9, 6);
    let pixel = |x: u32, y: u32| dominant_color(&shot, (x, y, 1, 1));
    let (corner, border) = (pixel(x, y + 4), pixel(x + 40, y + 1));
    let middle = x + width / 2;
    let (under, over) = (pixel(middle, y + height + 14), pixel(middle, y - 14));
    let shaded = under
        .iter()
        .zip(BASE)
        .all(|(&channel, base)| channel < base);
    if [ACCENT, CHROME].contains(&corner) || border != CHROME || !shaded || over != BASE {
        let frame = keep_frame(&shot, &mut home, "pane_badge_chrome");
        panic!(
            "pane_badge_chrome: the corner pixel reads {}, the border pixel {}, and the pixels \
             under and over the box {} and {}; want a corner on neither the fill nor the \
             border, a {} border, a shadow darker than {} in each channel under the box, and \
             {} over it; the frame is {}",
            hex(corner),
            hex(border),
            hex(under),
            hex(over),
            hex(CHROME),
            hex(BASE),
            hex(BASE),
            frame.display(),
        );
    }
}

/// A line typed at a Run pane runs in a bash of its own, and the pane shows
/// the line's output under its header and nothing past it.
///
/// `<Space>t` turns the lone pane into a Run pane. The stack sits on the
/// prompt, so the line's block starts at pixel row 793 and its output `ok`
/// takes the pixel rows 819 to 835 from 10 px into the content, in the dim
/// text color. The pane over the block stays blank.
#[test]
fn a_run_pane_line_runs_in_its_own_bash() {
    let mut home = support::scratch_home();
    let shot = run_pane_frame(
        home.path(),
        "<Space>t<Settle>echo ok<Enter>",
        "the line's output",
        |shot| pixels_of(shot, (30, 819, 200, 17), TEXT_DIM) > 0,
    );

    let output = pixels_of(&shot, (30, 819, 200, 17), TEXT_DIM);
    let above = brightest(&shot, (20, 760, 1400, 30));
    let base = BASE.into_iter().max().unwrap_or_default();
    if output == 0 || above > base {
        let frame = keep_frame(&shot, &mut home, "run_pane_own_bash");
        panic!(
            "the output row reads {output} dim text pixels, and the pane over the block peaks \
             at {above}; want dim text on the output row and a blank pane over the block; the \
             frame is {}",
            frame.display(),
        );
    }
}

/// A Run Block's header ends in its status at the pane's right end, and the
/// prompt carries no exit flag.
///
/// `echo ok` and `false` run in the lone Run pane, and the stack sits on the
/// prompt, so the header of the first is the pixel rows 769 to 786 and that of
/// the second 817 to 834. The right end of the first holds the green success
/// mark and the second the red failure mark, each beside its runtime in gray
/// ink. The prompt, the pixel rows 849 to 866, holds no red pixel, because the
/// status carries the exit.
///
/// The marks draw at the caption size, where a pixel that a stroke covers in
/// part blends with the pane, so each check reads a pixel's hue rather than
/// its exact color.
#[test]
fn the_run_block_header_ends_in_its_status() {
    fn gap(a: u8, b: u8) -> i32 {
        i32::from(a) - i32::from(b)
    }
    let green = |[r, g, b]: [u8; 3]| gap(g, r) > 30 && gap(g, b) > 30;
    let red = |[r, g, b]: [u8; 3]| gap(r, g) > 60 && gap(r, b) > 60;
    let gray = |[r, g, b]: [u8; 3]| {
        let (low, high) = (r.min(g).min(b), r.max(g).max(b));
        high > 70 && high - low < 24
    };
    let [ok, failed] = [769, 817].map(|y| (1150, y, 270, 18));

    let mut home = support::scratch_home();
    let shot = run_pane_frame(
        home.path(),
        "<Space>t<Settle>echo ok<Enter><Settle>false<Enter>",
        "the marks of both headers",
        |shot| pixels_where(shot, ok, green) > 0 && pixels_where(shot, failed, red) > 0,
    );

    let marks = [
        pixels_where(&shot, ok, green),
        pixels_where(&shot, failed, red),
    ];
    let runtimes = [
        pixels_where(&shot, ok, gray),
        pixels_where(&shot, failed, gray),
    ];
    let flag = pixels_where(&shot, (20, 849, 360, 18), red);
    if marks.contains(&0) || runtimes.contains(&0) || flag > 0 {
        let frame = keep_frame(&shot, &mut home, "run_block_status");
        panic!(
            "the headers' right ends read {marks:?} mark pixels and {runtimes:?} gray pixels, \
             and the prompt row {flag} red pixels; want marks and runtimes on both headers \
             and no flag; the frame is {}",
            frame.display(),
        );
    }
}

/// A Run pane's stack sits on its prompt 12 px inside the pane's Island,
/// between the rule that ends its block and the rule over the prompt.
///
/// `echo ok` runs in the lone Run pane, columns 1 to 158 and rows 2 to 47,
/// whose Island is x 8 to 1431 and y 32 to 875, so the content is x 20 to
/// 1419. The prompt's rule is pixel row 841 and the block's rule pixel row
/// 840, both across the content. The Island's pad beside the content keeps
/// the base on those rows, as do the empty pane over the stack and the left
/// edge of a passed block's body. The output row is the pixel rows 819 to
/// 835, and its text starts 10 px into the content in the dim text color.
#[test]
fn the_run_stack_sits_on_the_prompt_between_two_rules() {
    let mut home = support::scratch_home();
    let shot = run_pane_frame(
        home.path(),
        "<Space>t<Settle>echo ok<Enter>",
        "the line's output",
        |shot| pixels_of(shot, (30, 819, 18, 17), TEXT_DIM) > 0,
    );

    expect_region(
        &shot,
        &mut home,
        (20, 841, 1400, 1),
        HAIRLINE,
        "run_prompt_rule",
    );
    expect_region(
        &shot,
        &mut home,
        (20, 840, 1400, 1),
        RAISED,
        "run_block_rule",
    );
    expect_region(&shot, &mut home, (9, 840, 11, 2), BASE, "run_rule_inset");
    expect_region(
        &shot,
        &mut home,
        (1420, 840, 11, 2),
        BASE,
        "run_rule_inset_right",
    );
    for (x, want, what) in [
        (19, BASE, "run_rule_before_left"),
        (20, RAISED, "run_rule_left"),
        (1419, RAISED, "run_rule_right"),
        (1421, BASE, "run_rule_after_right"),
    ] {
        expect_region(&shot, &mut home, (x, 840, 1, 1), want, what);
    }
    expect_region(
        &shot,
        &mut home,
        cell_rect(2, 20, 100, 20),
        BASE,
        "run_empty_pane",
    );
    expect_region(&shot, &mut home, (20, 819, 2, 17), BASE, "run_passed_body");

    let output = pixels_of(&shot, (30, 819, 18, 17), TEXT_DIM);
    let gutter = pixels_of(&shot, (22, 819, 8, 17), TEXT_DIM);
    if output == 0 || gutter > 0 {
        let frame = keep_frame(&shot, &mut home, "run_stack_output");
        panic!(
            "the output reads {output} dim text pixels from x 30 and {gutter} from x 22 to x \
             29; want the output to start 10 px into the content; the frame is {}",
            frame.display(),
        );
    }
}

/// The Run pane prompt colors a cargo line's first word and shows its Kind
/// Chip at its right, as the line is typed.
///
/// `cargo test` sits at the prompt of the lone Run pane, the pixel rows 848 to
/// 867, with no Enter. `cargo` draws in the command color, so the prompt's
/// left end holds pixels of the special color, and the chip's box at its
/// right end covers at least 14 pixel rows of 40 pixels in its tint.
#[test]
fn the_run_prompt_shows_its_kind_chip() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>t<Settle>cargo test<Settle>",
    );

    let (token, tint) = (
        pixels_of(&shot, (20, 848, 270, 20), SPECIAL),
        pixels_of(&shot, (972, 848, 448, 20), KIND_TINT),
    );
    if token == 0 || tint < 14 * 40 {
        let frame = keep_frame(&shot, &mut home, "run_prompt_chip");
        panic!(
            "the prompt row reads {token} special pixels at its left and {tint} tint pixels \
             at its right; want the command color on `cargo` and a chip box of at least 560 \
             tint pixels; the frame is {}",
            frame.display(),
        );
    }
}

/// A failed block's body carries the danger bar at the content's left edge.
///
/// `echo boom; false` prints `boom` on the output row, the pixel rows 819 to
/// 835, and exits 1. The bar covers the two pixels from x 20 on that row, and
/// the two pixels right of it keep the base.
#[test]
fn a_failed_body_carries_the_danger_bar_in_pixels() {
    let mut home = support::scratch_home();
    let shot = run_pane_frame(
        home.path(),
        "<Space>t<Settle>echo boom; false<Enter>",
        "the failure bar",
        |shot| dominant_color(shot, (20, 819, 2, 17)) == DANGER,
    );

    expect_region(
        &shot,
        &mut home,
        (20, 819, 2, 17),
        DANGER,
        "run_failure_bar",
    );
    expect_region(
        &shot,
        &mut home,
        (22, 819, 2, 17),
        BASE,
        "run_failure_bar_edge",
    );
}

/// A Cmd whose output asks for the alternate screen hands off to a terminal
/// tab and leaves a Stub, which carries the run color's bar beside its rows.
///
/// `printf '\033\133?1049h'` prints the request, so its line runs again in a
/// new tab, where it ends at once and the tab closes. The line names `[` by
/// its octal code, because the prompt pairs a typed bracket with its closer.
///
/// The block is then the header on the pixel rows 775 to 792, the 18 px Stub
/// row 796 to 813, and the hint 814 to 835. The bar covers the two pixels from
/// x 20 beside the Stub row and the hint, and the two pixels right of it keep
/// the base. The header's status reads `tab closed` in the muted color, with
/// no pixel of the run color.
#[test]
fn a_handed_off_cmd_leaves_a_stub_with_its_bar() {
    let mut home = support::scratch_home();
    let shot = run_pane_frame(
        home.path(),
        "<Space>t<Settle>printf '\\033\\133?1049h'<Enter>",
        "the Stub's bar",
        |shot| dominant_color(shot, (20, 796, 2, 40)) == SPECIAL,
    );

    expect_region(&shot, &mut home, (20, 796, 2, 40), SPECIAL, "stub_bar");
    expect_region(&shot, &mut home, (22, 796, 2, 40), BASE, "stub_bar_edge");
    expect_region(&shot, &mut home, (20, 795, 2, 1), BASE, "stub_bar_over");
    expect_region(&shot, &mut home, (20, 796, 2, 1), SPECIAL, "stub_bar_top");

    let status = (1150, 775, 270, 18);
    let (muted, run) = (
        pixels_of(&shot, status, MUTED),
        pixels_of(&shot, status, SPECIAL),
    );
    if muted == 0 || run > 0 {
        let frame = keep_frame(&shot, &mut home, "stub_status");
        panic!(
            "the header's right end reads {muted} muted pixels and {run} run color pixels; \
             want the muted status and no run color; the frame is {}",
            frame.display(),
        );
    }
}

/// A line whose program is in the full-terminal list hands off at submit, and
/// its Stub stays with no first run of the program under `TERM=dumb`.
///
/// A fake `htop` exits at once, so its tab closes. The block is then the header
/// on the pixel rows 775 to 792, the 18 px Stub row 796 to 813, and the hint
/// 814 to 835, with the run color's bar beside the Stub row and the hint. The
/// header's status reads in the muted color. A first run of this program in
/// the block would end in the success mark, so the header's right end holds no
/// pixel of that color.
#[test]
fn a_listed_program_leaves_a_stub_at_submit() {
    let mut home = support::scratch_home();
    fake_program(home.path(), "htop", "#!/bin/sh\nexit 0\n");
    let mut session = spawn_scene(ermine_scene_with_bin(
        "basic-diff",
        "unstaged.txt",
        home.path(),
    ));
    wait_for_diff(&mut session);
    play(&mut session, "<Space>t<Settle>htop<Enter>");
    wait_for_color(&mut session, (20, 796, 2, 40), SPECIAL, "the Stub's bar");
    let shot = session.snapshot().expect("a snapshot");

    expect_region(
        &shot,
        &mut home,
        (20, 796, 2, 40),
        SPECIAL,
        "listed_stub_bar",
    );
    expect_region(
        &shot,
        &mut home,
        (22, 796, 2, 40),
        BASE,
        "listed_stub_bar_edge",
    );

    let status = (1150, 775, 270, 18);
    let (muted, success) = (
        pixels_of(&shot, status, MUTED),
        pixels_of(&shot, status, SUCCESS),
    );
    if muted == 0 || success > 0 {
        let frame = keep_frame(&shot, &mut home, "listed_stub_status");
        panic!(
            "the header's right end reads {muted} muted pixels and {success} success pixels; \
             want the muted status and no success mark; the frame is {}",
            frame.display(),
        );
    }
}

/// A running block that `<C-j>` moves to Jobs draws as a Stub, with the bar
/// of the Job's state beside its rows.
///
/// `sleep 30` runs on in the tray, so the block is the header on the pixel
/// rows 775 to 792, the 18 px Stub row 796 to 813, and the hint 814 to 835.
/// The bar covers the two pixels from x 20 beside the Stub row and the hint,
/// and the two pixels right of it keep the base. The header's status reads in
/// the run color, and the key that leads the hint in the info color.
#[test]
fn a_block_pushed_to_jobs_draws_as_a_stub() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>t<Settle>sleep 30<Enter><Settle><C-j><Settle>",
    );

    expect_region(&shot, &mut home, (20, 796, 2, 40), SPECIAL, "job_stub_bar");
    expect_region(
        &shot,
        &mut home,
        (22, 796, 2, 40),
        BASE,
        "job_stub_bar_edge",
    );

    let (status, key) = (
        pixels_of(&shot, (1150, 775, 270, 18), SPECIAL),
        pixels_of(&shot, (30, 816, 27, 18), INFO),
    );
    if status == 0 || key == 0 {
        let frame = keep_frame(&shot, &mut home, "job_stub_status");
        panic!(
            "the header's right end reads {status} run color pixels and the hint row's key \
             {key} info pixels; want both; the frame is {}",
            frame.display(),
        );
    }
}

/// A Job that `<C-j>` pushes draws its Tray Chip at the right end of the tab
/// bar, the pill of the active tab on the raised fill with the run color's dot.
///
/// The chip reads `sleep 30` and an elapsed time of four characters at the
/// Caption scale 216, so it is 8 + 6 + 6 + 61 + 6 + 30 + 8 = 125 px wide, and
/// it ends 8 px inside the window, so its box covers the pixel columns 1307 to
/// 1431. The box stands [`TAB_PILL_OUTSET`] px outside the bar's row, which
/// draws [`TAB_BAR_PAD`] px down in its band, so it covers the pixel rows 5 to
/// 26, and its corner rounds off. The dot stands 8 px in, on the pixel columns
/// 1315 to 1320 and the pixel rows 13 to 18, and its corner rounds off too.
#[test]
fn a_pushed_job_draws_its_tray_chip() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "many-files",
        "src/alpha.txt",
        "<Space>t<Settle>sleep 30<Enter><Settle><C-j><Settle>",
    );

    expect_row_runs(
        &shot,
        &mut home,
        0,
        &[GROUND, TAB_WASH, GROUND, RAISED, GROUND],
        "tab_bar_with_tray",
    );

    let (left, right) = (1307, 1431);
    let (_, row_top, _, height) = cell_rect(0, 0, 1, 1);
    let top = row_top + TAB_BAR_PAD - TAB_PILL_OUTSET;
    let bottom = row_top + TAB_BAR_PAD + height + TAB_PILL_OUTSET - 1;
    let middle = row_top + TAB_BAR_PAD + height / 2;
    let column = 1360;
    let across = [left - 1, left, right, right + 1].map(|x| pixel(&shot, x, middle));
    let down = [top - 1, top, bottom, bottom + 1].map(|y| pixel(&shot, column, y));
    let corner = pixel(&shot, left, top);
    let (dot_left, dot_top) = (left + 8, row_top + TAB_BAR_PAD + 6);
    let dot = [
        pixel(&shot, dot_left + 2, dot_top + 3),
        pixel(&shot, dot_left, dot_top),
    ];
    let edges = [GROUND, RAISED, RAISED, GROUND];
    if across != edges || down != edges || corner == RAISED || dot != [SPECIAL, RAISED] {
        let frame = keep_frame(&shot, &mut home, "tray_chip");
        panic!(
            "across pixel row {middle} the box reads {:?}, down pixel column {} it reads \
             {:?}, its corner reads {}, and the dot's middle and corner read {:?}; want the \
             ground, the raised fill twice, and the ground each way, a rounded corner, and \
             the run color in a rounded dot; the frame is {}",
            across.map(hex),
            column,
            down.map(hex),
            hex(corner),
            dot.map(hex),
            frame.display(),
        );
    }
}

/// The Glance of a pushed Job hangs under its Tray Chip at the board's size,
/// 340 px wide with its right edge on the chip's, 6 px under the tab bar's
/// band.
///
/// The chip ends on the pixel 1431, so the box covers the pixel columns 1092
/// to 1431. It stands 2 px inside its first row 2 and 8 px past its last row
/// 4, so it covers the pixel rows 38 to 97, and its corner rounds off. Its
/// lines start 10 px in, which keeps the pad on the fill, and the first line,
/// 6 px under the box's top, reads in the text color.
#[test]
fn the_glance_hangs_under_its_chip_at_its_board_size() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "many-files",
        "src/alpha.txt",
        "<Space>t<Settle>sleep 30<Enter><Settle><C-j><Settle><Esc><Space>Jk<Settle>",
    );

    let (left, right, top, bottom) = (1092, 1431, 38, 97);
    let (row, column) = (60, 1200);
    let across = [left - 1, left, right, right + 1].map(|x| pixel(&shot, x, row));
    let down = [top - 1, top, bottom, bottom + 1].map(|y| pixel(&shot, column, y));
    let corner = pixel(&shot, left, top);
    let raised = |colors: [[u8; 3]; 4]| colors.map(|color| color == RAISED);
    let edges = [false, true, true, false];
    if raised(across) != edges || raised(down) != edges || corner == RAISED {
        let frame = keep_frame(&shot, &mut home, "job_glance");
        panic!(
            "across pixel row {row} the box reads {:?} on pixel columns {} to {}, down pixel \
             column {column} it reads {:?} on pixel rows {} to {}, and its corner reads {}; \
             want the raised fill on its first and last pixels and not past them, and a \
             rounded corner; the frame is {}",
            across.map(hex),
            left - 1,
            right + 1,
            down.map(hex),
            top - 1,
            bottom + 1,
            hex(corner),
            frame.display(),
        );
    }

    expect_region(
        &shot,
        &mut home,
        (left + 2, top + 8, 7, 46),
        RAISED,
        "job_glance_pad",
    );
    let first = brightest(&shot, (left + 10, top + 6, 200, 16));
    if first <= 0x98 {
        let frame = keep_frame(&shot, &mut home, "job_glance_first_line");
        panic!(
            "the first line's brightest channel reads {first:#04x}; want the text color, \
             above 0x98; the frame is {}",
            frame.display(),
        );
    }
}

/// A `locations` command at a Run pane prompt joins the stack as a block that
/// groups its matches by file.
///
/// A fake `rg` prints three matches in two files and exits 0. The header is
/// the pixel rows 708 to 725, the five body rows 729 to 813 hold a path, its
/// two matches, a path, and its match, and the hint is 814 to 835. A path
/// draws in the text color from x 30, 10 px into the content. A char at the Ui
/// scale advances 8.16 px, so a match's place draws in the muted color from x
/// 46 to x 87 and its text in the dim color from x 103, and the hint's first
/// key draws in the info color. The header's right end holds the success
/// mark, the muted count of matches, and the `cli` tag on its tint. A block
/// that exits 0 draws no bar.
#[test]
// The scratch config and the fake program are this test's own disk state, set
// up before the child runs.
#[allow(clippy::disallowed_methods)]
fn a_locations_block_groups_its_matches() {
    let mut home = support::scratch_home();
    std::fs::write(
        home.path().join("config/stoat/config.stcfg"),
        concat!(
            "on init {\n    direnv.load = false;\n}\n",
            r#"command rg = cli("rg --vimgrep", output: locations);"#,
            "\n",
        ),
    )
    .expect("the scratch stoat config");
    fake_program(
        home.path(),
        "rg",
        concat!(
            "#!/bin/sh\n",
            "printf '%s\\n' 'stoat/src/render/chrome.rs:412:4:fn zoomed(area: u16) -> u16 {' ",
            "'stoat/src/render/chrome.rs:431:8:fn zoomed_clamps() {' ",
            "'stoat/src/theme.rs:75:12:pub fn zoomed() {'\n",
        ),
    );
    let mut session = spawn_scene(ermine_scene_with_bin(
        "basic-diff",
        "unstaged.txt",
        home.path(),
    ));
    wait_for_diff(&mut session);
    play(&mut session, "<Space>t<Settle>rg zoomed<Enter>");
    wait_for(&mut session, "the first file's path", |shot| {
        pixels_of(shot, (30, 729, 234, 17), TEXT) > 0
    });
    let shot = session.snapshot().expect("a snapshot");

    let status = (1150, 708, 270, 18);
    let counts = [
        ("path", pixels_of(&shot, (30, 729, 234, 17), TEXT)),
        ("place", pixels_of(&shot, (40, 746, 50, 17), MUTED)),
        ("text", pixels_of(&shot, (100, 746, 270, 17), TEXT_DIM)),
        ("key", pixels_of(&shot, (30, 816, 45, 18), INFO)),
        ("mark", pixels_of(&shot, status, SUCCESS)),
        ("count", pixels_of(&shot, status, MUTED)),
    ];
    let tint = pixels_of(&shot, (972, 707, 448, 20), TINT_SUCCESS);
    if counts.iter().any(|(_, count)| *count == 0) || tint <= 200 {
        let frame = keep_frame(&shot, &mut home, "locations_block");
        panic!(
            "the block reads {counts:?} pixels of its colors and {tint} pixels of the tag's \
             tint; want each color above 0 and the tint above 200; the frame is {}",
            frame.display(),
        );
    }
    expect_region(
        &shot,
        &mut home,
        (20, 729, 2, 107),
        BASE,
        "locations_no_bar",
    );
}

/// A Parsed Cmd's header ends in its Kind Chip, its label in the info color
/// on the chip's tint.
///
/// A fake `cargo` that exits at once runs `cargo test` in the lone Run pane,
/// so the block is its header alone, the pixel rows 816 to 835 over the
/// prompt. The chip's box covers at least 14 pixel rows of 40 pixels in the
/// tint, and its label draws in the info color over it.
///
/// The label draws at the small size, where few pixels take the info color
/// whole, so the check reads the label's hue rather than its exact color.
#[test]
fn the_kind_chip_stands_on_its_tint() {
    let mut home = support::scratch_home();
    fake_program(home.path(), "cargo", "#!/bin/sh\nexit 0\n");
    let mut session = spawn_scene(ermine_scene_with_bin(
        "basic-diff",
        "unstaged.txt",
        home.path(),
    ));
    wait_for_diff(&mut session);
    play(
        &mut session,
        "<Space>t<Settle>cargo test<Enter><Settle:500>",
    );
    let shot = session.snapshot().expect("a snapshot");

    fn gap(a: u8, b: u8) -> i32 {
        i32::from(a) - i32::from(b)
    }
    let info = |[r, g, b]: [u8; 3]| gap(g, r) > 40 && gap(b, r) > 40;
    let header = (972, 816, 448, 20);
    let (tint, ink) = (
        pixels_of(&shot, header, KIND_TINT),
        pixels_where(&shot, header, info),
    );
    if tint < 14 * 40 || ink == 0 {
        let frame = keep_frame(&shot, &mut home, "kind_chip");
        panic!(
            "the header's right end reads {tint} tint pixels and {ink} info pixels; want a chip \
             box of at least 560 tint pixels under an info label; the frame is {}",
            frame.display(),
        );
    }
}

/// A running `cargo test` Cmd draws its progress bar over its first body row,
/// filled to the share of its tests that finished.
///
/// A fake `cargo` prints `running 4 tests` and two `ok` lines and then
/// sleeps, so the block's three output rows are the pixel rows 785 to 835. The
/// bar is the first row's top two pixel rows, 785 and 786, from x 30 to x
/// 1419, and half of it is filled. The pixel rows under the bar keep the base.
#[test]
fn a_running_cargo_test_draws_its_progress_bar() {
    let mut home = support::scratch_home();
    fake_program(
        home.path(),
        "cargo",
        "#!/bin/sh\nprintf 'running 4 tests\\ntest a ... ok\\ntest b ... ok\\n'\nexec sleep 30\n",
    );
    let mut session = spawn_scene(ermine_scene_with_bin(
        "basic-diff",
        "unstaged.txt",
        home.path(),
    ));
    wait_for_diff(&mut session);
    play(&mut session, "<Space>t<Settle>cargo test<Enter>");
    wait_for_color(
        &mut session,
        (40, 785, 600, 2),
        SPECIAL,
        "the progress bar's fill",
    );
    let shot = session.snapshot().expect("a snapshot");

    expect_region(
        &shot,
        &mut home,
        (40, 785, 600, 2),
        SPECIAL,
        "progress_fill",
    );
    expect_region(
        &shot,
        &mut home,
        (800, 785, 600, 2),
        DIVIDER,
        "progress_track",
    );
    expect_region(&shot, &mut home, (300, 788, 300, 2), BASE, "progress_under");
}

/// A finished `cargo test` Cmd draws its report in place of its output, and
/// the hint row follows it as the newest block's last row.
///
/// A fake `cargo` prints the output of a run with one failure and exits 101,
/// so the header is the pixel rows 725 to 742, the four report rows 746 to
/// 813, and the hint 814 to 835. The
/// summary row reads its passed count in the success color and its failed
/// count in the danger color, the failure bar runs beside the body through
/// the hint row, and the header's status reads the failed count in the danger
/// color.
///
/// The header's status draws at the caption size, where a pixel that a stroke
/// covers in part blends with the pane, so the text checks read a pixel's hue
/// rather than its exact color.
///
/// The fake runs as a child of the Cmd and can print late under load, after
/// the frame has gone quiet, so the test waits for the summary row's danger
/// ink rather than for a quiet frame.
#[test]
fn a_finished_cargo_test_draws_its_report() {
    const OUTPUT: &str = concat!(
        "running 3 tests\n",
        "test render::chrome::tests::zoomed_clamps ... ok\n",
        "test render::chrome::tests::zoomed_negative_steps ... FAILED\n",
        "test render::chrome::tests::slow_case ... ignored\n",
        "\n",
        "failures:\n",
        "\n",
        "---- render::chrome::tests::zoomed_negative_steps stdout ----\n",
        "\n",
        "thread 'render::chrome::tests::zoomed_negative_steps' (48213) panicked at ",
        "stoat/src/render/chrome.rs:412:9:\n",
        "assertion `left == right` failed\n",
        "  left: 18\n",
        " right: 16\n",
        "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n",
        "\n",
        "\n",
        "failures:\n",
        "    render::chrome::tests::zoomed_negative_steps\n",
        "\n",
        "test result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; ",
        "finished in 0.02s\n",
    );
    let mut home = support::scratch_home();
    fake_program(
        home.path(),
        "cargo",
        &format!("#!/bin/sh\ncat <<'EOF'\n{OUTPUT}EOF\nexit 101\n"),
    );
    let mut session = spawn_scene(ermine_scene_with_bin(
        "basic-diff",
        "unstaged.txt",
        home.path(),
    ));

    fn gap(a: u8, b: u8) -> i32 {
        i32::from(a) - i32::from(b)
    }
    let green = |[r, g, b]: [u8; 3]| gap(g, r) > 30 && gap(g, b) > 30;
    let red = |[r, g, b]: [u8; 3]| gap(r, g) > 60 && gap(r, b) > 60;
    let summary = (30, 746, 360, 17);

    wait_for_diff(&mut session);
    play(&mut session, "<Space>t<Settle>cargo test<Enter>");
    wait_for(&mut session, "the report's summary row", |shot| {
        pixels_where(shot, summary, red) > 0
    });
    let shot = session.snapshot().expect("a snapshot");
    let inks = [
        pixels_where(&shot, summary, green),
        pixels_where(&shot, summary, red),
        pixels_where(&shot, (1150, 725, 270, 18), red),
    ];
    if inks.contains(&0) {
        let frame = keep_frame(&shot, &mut home, "cargo_report");
        panic!(
            "the summary row reads {} green and {} red pixels and the header's right end {} \
             red pixels; want each over 0; the frame is {}",
            inks[0],
            inks[1],
            inks[2],
            frame.display(),
        );
    }
    expect_region(
        &shot,
        &mut home,
        (20, 746, 2, 90),
        DANGER,
        "cargo_report_bar",
    );
}

/// The Run Block's plate holds one Island between its Cmd Line and its key
/// line.
///
/// The `block` command `hello` runs `true`, which prints nothing, so the body
/// holds one line, the shell text that opens it. `top` is the first pixel row
/// from y 40 where x 720 reads the ground, the plate's top. The Island starts
/// 32 px under it, as the board's 32 px Cmd Line sets it, and is the pixel
/// rows `top + 32` to `top + 60`, 6 px of pad over and under its 17 px line,
/// which starts 10 px inside it in the muted color that a step writes its
/// shell text in. The 24 px key line follows the Island, and the plate ends on
/// its last pixel row, `top + 84`.
///
/// The block takes the width of the palette's plate from the last frame that
/// drew it, and opens on a narrower plate when no frame did. So the typed line
/// settles ahead of its `<Enter>`.
#[test]
// The scratch config is this test's own disk state, set up before the child runs.
#[allow(clippy::disallowed_methods)]
fn the_run_block_plate_holds_one_island_between_its_cmd_line_and_its_key_line() {
    let mut home = support::scratch_home();
    std::fs::write(
        home.path().join("config/stoat/config.stcfg"),
        concat!(
            "on init {\n    direnv.load = false;\n}\n",
            r#"command hello { run = shell("true"); }"#,
            "\n",
        ),
    )
    .expect("the scratch stoat config");
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        ":hello<Settle><Enter><Settle:500>",
    );

    let top = (40..shot.height)
        .find(|&y| pixel(&shot, 720, y) == GROUND)
        .expect("the plate's top");
    expect_region(
        &shot,
        &mut home,
        (700, top + 4, 40, 24),
        GROUND,
        "run_block_cmd_line",
    );
    expect_region(
        &shot,
        &mut home,
        (700, top + 33, 40, 4),
        BASE,
        "run_block_island_pad_over",
    );
    expect_region(
        &shot,
        &mut home,
        (700, top + 56, 40, 4),
        BASE,
        "run_block_island_pad_under",
    );
    expect_region(
        &shot,
        &mut home,
        (152, top + 38, 7, 17),
        BASE,
        "run_block_line_inset",
    );
    expect_region(
        &shot,
        &mut home,
        (700, top + 62, 40, 22),
        GROUND,
        "run_block_key_line",
    );
    let line = pixels_of(&shot, (160, top + 38, 27, 17), MUTED);
    let (last, past) = (pixel(&shot, 700, top + 84), pixel(&shot, 700, top + 85));
    if line == 0 || last != GROUND || past == GROUND {
        let frame = keep_frame(&shot, &mut home, "run_block_plate_end");
        panic!(
            "the line reads {line} muted pixels from x 160, and the pixel rows {} and {} \
             read {} and {}; want the line's text 10 px inside the Island and the plate ending \
             on {}; the frame is {}",
            top + 84,
            top + 85,
            hex(last),
            hex(past),
            top + 84,
            frame.display(),
        );
    }
}

/// The which-key box docks on the status bar as a card on the raised surface.
///
/// The card's cells end above the two rows of the status band, so its footer
/// row is three rows above the status row. The cell two columns left of the
/// window's right edge sits in that footer row.
#[test]
fn the_space_box_docks_as_a_card_on_the_raised_surface() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "basic-diff", "unstaged.txt", "<Space><Settle>");

    expect_region(
        &shot,
        &mut home,
        cell_rect(157, 46, 1, 1),
        RAISED,
        "hints_card",
    );
}

/// The commits view lists the rebase fixture's history under the graph
/// header's row, with the lane graph left of its rows. The header row stays on
/// the base. A blank cell on the selected first row, the row under the header,
/// fills with the tab wash, and one two rows below stays on the base.
///
/// The selected commit adds `ast.txt`, so the preview's one row under its label
/// is an added line, tinted whole past its text.
#[test]
fn the_commits_view_selects_its_first_row_beside_the_lane_graph() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "rebase",
        "base.txt",
        "<C-;>OpenCommits<Enter><Settle>",
    );

    expect_region(
        &shot,
        &mut home,
        cell_rect(30, 2, 1, 1),
        BASE,
        "graph_header_row",
    );
    expect_region(
        &shot,
        &mut home,
        cell_rect(30, 3, 1, 1),
        TAB_WASH,
        "selected_commit_row",
    );
    expect_region(
        &shot,
        &mut home,
        cell_rect(30, 5, 1, 1),
        BASE,
        "unselected_commit_row",
    );
    expect_region(
        &shot,
        &mut home,
        cell_rect(120, 9, 1, 1),
        TINT_OURS,
        "added_preview_row",
    );
}

/// The diff view keeps the which-key box docked as the same card with no key
/// held, so the cell in the card's footer row is still on the raised surface.
///
/// The card's cells take columns 128 to 159 and rows 36 to 47, above the two
/// rows of the status band, and the card takes the HintBox board's docked
/// shape. Its fill reaches into row 48, the band's spare row, and stops 6 px
/// above the status row, on the band's ground. Its top-left corner alone
/// rounds, so that corner's pixel leaves the raised surface and the top-right
/// corner's keeps it. A fillet curves out from its bottom-left corner, so the
/// pixel left of that corner on the card's last pixel row takes the raised
/// surface too.
#[test]
fn the_diff_view_keeps_its_box_docked_on_the_raised_surface() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        "<Space>di<Settle>",
    );

    expect_region(
        &shot,
        &mut home,
        cell_rect(157, 46, 1, 1),
        RAISED,
        "diff_hints_card",
    );

    let pixel = |x: u32, y: u32| {
        let at = ((y * shot.width + x) * 4) as usize;
        [shot.rgba[at], shot.rgba[at + 1], shot.rgba[at + 2]]
    };
    let (left, top, _, _) = cell_rect(128, 36, 1, 1);
    let (right, _, width, _) = cell_rect(159, 36, 1, 1);
    let (_, status_top, ..) = cell_rect(0, ROWS - 1, 1, 1);
    let bottom = status_top - 2 * STATUS_ROW_PAD;
    let corners = [
        pixel(left, top),
        pixel(right + width - 1, top),
        pixel(left - 1, bottom - 1),
    ];
    if corners[0] == RAISED || corners[1..] != [RAISED; 2] {
        let frame = keep_frame(&shot, &mut home, "diff_hints_card_corners");
        panic!(
            "the card's top-left, top-right, and fillet pixels read {:?}, not a rounded top-left \
             and {} at the other two; the frame is {}",
            corners.map(hex),
            hex(RAISED),
            frame.display(),
        );
    }
}

/// The finder's selected row is one box in the tab wash with 4 px corners, and
/// no accent edge runs inside it.
///
/// The selected row is the list's first, from pixel row 216, the top of cell
/// row 12, and its first cell is cell 40, from pixel column 360. The box stands
/// 1 px inside that cell, so the row's first pixel column keeps the list's
/// Island, on the base surface. The box spans pixel columns 361 to 653, 3 px
/// inside the row's last cell, and pixel rows 216 to 235, and its 4 px arcs
/// leave the base at the four corner pixels. A blank pixel in the row's middle
/// reads the tab wash, and no pixel of the row's first cell takes the accent.
#[test]
fn the_finder_marks_its_selected_row_with_a_rounded_wash() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "many-files",
        "src/alpha.txt",
        "<Space>p<Settle>",
    );

    expect_region(
        &shot,
        &mut home,
        (563, 225, 1, 1),
        TAB_WASH,
        "selected_row_middle",
    );
    expect_region(
        &shot,
        &mut home,
        (360, 216, 1, 20),
        BASE,
        "selected_row_first_column",
    );
    for (x, y) in [(361, 216), (653, 216), (361, 235), (653, 235)] {
        let what = format!("selected_row_corner_{x}_{y}");
        expect_region(&shot, &mut home, (x, y, 1, 1), BASE, &what);
    }

    let accent = (360..369)
        .flat_map(|x| (216..236).map(move |y| (x, y)))
        .filter(|&(x, y)| pixel(&shot, x, y) == ACCENT)
        .count();
    if accent > 0 {
        let frame = keep_frame(&shot, &mut home, "selected_row_accent");
        panic!(
            "{accent} pixels of the selected row's first cell take the accent; the frame is {}",
            frame.display(),
        );
    }
}

/// The finder's selected row is a box 20 px high, its 18 px line with 1 px
/// over and under it, as FinderShared sets a row's height.
///
/// The box fills the pixels from (361, 216) to (653, 235), so no other pixel of
/// the pixel rows 212 to 239 takes the tab wash, and the pixel row 236 under
/// the box reads the base.
#[test]
fn the_finder_selected_row_is_twenty_pixels_high() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "many-files",
        "src/alpha.txt",
        "<Space>p<Settle>",
    );

    expect_color_box(
        &shot,
        &mut home,
        TAB_WASH,
        212..240,
        (361, 216, 653, 235),
        "selected_row_box",
    );
    expect_region(
        &shot,
        &mut home,
        (563, 236, 1, 1),
        BASE,
        "selected_row_under",
    );
}

/// The finder's rows stand 21 px apart, each 20 px row with 1 px under it.
///
/// A result's text is one band of the pixel rows that hold a pixel above 0x70
/// in some channel, in the pixel columns 369 to 502 of the labels. The tops of
/// the first five bands from pixel row 216 stand 21 px apart.
#[test]
fn the_finder_rows_stand_twenty_one_pixels_apart() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "many-files",
        "src/alpha.txt",
        "<Space>p<Settle>",
    );

    let inked = |y: u32| (369..503).any(|x| pixel(&shot, x, y).iter().any(|&c| c > 0x70));
    let tops: Vec<u32> = (216..331)
        .filter(|&y| inked(y) && !inked(y - 1))
        .take(5)
        .collect();
    let gaps: Vec<u32> = tops.windows(2).map(|pair| pair[1] - pair[0]).collect();
    if gaps != [21; 4] {
        let frame = keep_frame(&shot, &mut home, "finder_row_pitch");
        panic!(
            "the bands of label text start on the pixel rows {tops:?}, where five bands stand \
             21 px apart; the frame is {}",
            frame.display(),
        );
    }
}

/// The finder's header names its scopes as pills, and the active scope's pill
/// is the one box on the tab wash.
///
/// The header row is cell row 10, and its pills `all`, `modified`, and
/// `workspaces` end 4 sixteenths inside the row's end at cell 120. Each pill is
/// its text with 11 sixteenths at each side, 4 sixteenths from the next. A box
/// draws 1 px right and 7 px down of its sixteenths, each edge on the nearest
/// pixel. With `all` active, its box runs from 1558 to 1621 sixteenths across
/// the screen, so the tab wash fills the pixels from (877, 187) to (912, 204)
/// and no other pixel of the header's 32 px band, pixel rows 180 to 211. After
/// Shift-Tab the box moves to `modified`, from 1625 to 1755 sixteenths, which
/// fills the pixels from (915, 187) to (987, 204).
#[test]
fn the_finder_header_boxes_its_active_scope_pill() {
    let mut home = support::scratch_home();
    let mut session = spawn_settled(home.path(), "many-files", "src/alpha.txt");

    play(&mut session, "<Space>p<Settle>");
    let all = session.snapshot().expect("a snapshot");
    expect_color_box(
        &all,
        &mut home,
        TAB_WASH,
        180..212,
        (877, 187, 912, 204),
        "header_pill_all",
    );

    play(&mut session, "<S-Tab><Settle>");
    let modified = session.snapshot().expect("a snapshot");
    expect_color_box(
        &modified,
        &mut home,
        TAB_WASH,
        180..212,
        (915, 187, 987, 204),
        "header_pill_modified",
    );
}

/// The Buffer Finder ends the row of an unsaved buffer in a round dot in the
/// warning color, and its header boxes the `buffers` pill.
///
/// The one row is the selected row from pixel row 216, and the list's right
/// edge is pixel column 657. The dot is 6 px across and ends 11 px inside that
/// edge, 8 px inside the box of the row, and stands 6 px under the box's top,
/// so it covers the pixels 640 to 645 by 222 to 227. Its pixels (642, 224) and
/// (643, 225) read the warning color, and the pixels (639, 224) and (646, 224)
/// at its sides read the tab wash. Its round corner leaves the pixel (640, 222)
/// clear of the warning color. The `buffers` pill stands 4 sixteenths before
/// `modified`, which ends 4 sixteenths inside the header's end at cell 120. So
/// its box runs from 1665 to 1782 sixteenths across cell row 10 and fills the
/// pixels from (938, 187) to (1002, 204).
#[test]
fn the_buffer_finder_marks_an_unsaved_buffer_with_a_dot() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "many-files",
        "src/alpha.txt",
        "ix<Esc><Space>bb<Settle>",
    );

    let dot = [(642, 224), (643, 225), (639, 224), (646, 224)].map(|(x, y)| pixel(&shot, x, y));
    let corner = pixel(&shot, 640, 222);
    if dot != [WARNING, WARNING, TAB_WASH, TAB_WASH] || corner == WARNING {
        let frame = keep_frame(&shot, &mut home, "buffer_dot");
        panic!(
            "the pixels (642, 224), (643, 225), (639, 224), and (646, 224) read {}, where the \
             dot is two pixels of the warning {} between two of the tab wash {}; the corner \
             pixel (640, 222) reads {}, which the round dot leaves clear of the warning; the \
             frame is {}",
            dot.map(hex).join(", "),
            hex(WARNING),
            hex(TAB_WASH),
            hex(corner),
            frame.display(),
        );
    }

    expect_color_box(
        &shot,
        &mut home,
        TAB_WASH,
        180..212,
        (938, 187, 1002, 204),
        "buffers_pill",
    );
}

/// The window behind the finder takes the boards' overlay,
/// `rgba(8,9,11,0.45)`, outside the plate and its shadow.
///
/// The overlay lies over the editor's text, its surface, and the window's
/// ground alike. The first line's text peaks at the 0xe8 of [`TEXT`] before the
/// finder opens, and at 0x84 or 0x85 under the overlay. The window's left
/// margin reads [`SCRIM_GROUND`]. Down the editor's left columns, under its two
/// lines, most of the surface reads [`SCRIM_BASE`], and none of it the bare
/// [`BASE`].
#[test]
fn the_window_behind_the_finder_takes_the_overlay() {
    let mut home = support::scratch_home();
    let mut session = spawn_settled(home.path(), "many-files", "src/alpha.txt");
    play(&mut session, "<Space>p<Settle>");
    let after = session.snapshot().expect("a snapshot");

    let text = brightest(&after, cell_rect(6, 2, 17, 1));
    let surface = (20, 300, 60, 400);
    let (overlaid, bare) = (
        pixels_of(&after, surface, SCRIM_BASE),
        pixels_of(&after, surface, BASE),
    );
    if !(0x84..=0x85).contains(&text) || overlaid <= 12_000 || bare != 0 {
        let frame = keep_frame(&after, &mut home, "modal_overlay");
        panic!(
            "the text under the overlay peaks at {text:#x}, and of the surface's 24000 pixels \
             {overlaid} read {} and {bare} read {}, most of them {}; the frame is {}",
            hex(SCRIM_BASE),
            hex(BASE),
            hex(dominant_color(&after, surface)),
            frame.display(),
        );
    }
    expect_region(
        &after,
        &mut home,
        (0, 100, 8, 700),
        SCRIM_GROUND,
        "overlay_ground",
    );
}

/// The finder ends in its key line on the plate's ground, in the inner rect's
/// last row, with no raised fill and no rule above it.
///
/// The box's modal rect is the 82 by 32 cells from cell (39, 9), so the inner
/// rect runs from cell 40 to cell 119 and its last row is cell row 39. The
/// line's keys end well short of pixel column 1000. No cell of the frame is
/// raised, and the docked key hints box waits for its toggle under the finder.
#[test]
fn the_finder_ends_in_a_key_line_on_the_ground() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "many-files",
        "src/alpha.txt",
        "<Space>p<Settle>",
    );

    let raised = cells_of(&shot, RAISED);
    if !raised.is_empty() {
        let frame = keep_frame(&shot, &mut home, "finder_raised");
        panic!(
            "the cells {raised:?} take the raised surface; the frame is {}",
            frame.display(),
        );
    }
    expect_key_line(&shot, &mut home, 39, (40, 120), 1000, "finder_key_line");
}

/// The session picker's ground plate runs from the top of its header row to
/// its key line, which ends the plate 10 px into the modal rect's last row.
///
/// The box is the S size, 80 columns and seven rows, a third of the way down
/// the 43 rows the 50-row window leaves around it. So it starts at cell
/// (40, 14), the inner rect runs from cell (41, 15) to cell 118, and the key
/// line is its last row, cell row 19. The top edge reads one pixel on each
/// side, the ground inside and the shadowed panes outside, in the inner rect's
/// first cell, which the plate's corner arcs leave whole. The line's keys end
/// and its legend starts clear of pixel column 840.
///
/// The session's root reads `~/t/stoat-fixture-` and six more chars, as
/// [`palette_frame`] places it, so it fits the path column on one line on
/// every host, where a longer root would wrap and grow the box.
#[test]
fn the_session_picker_plate_ends_in_its_key_line() {
    let mut home = support::scratch_home();
    let shot = palette_frame(home.path(), "<C-a><C-f><Settle>");

    let (column, top, _, _) = cell_rect(41, 15, 1, 1);
    let (outside, inside) = (
        pixel(&shot, column + 2, top - 1),
        pixel(&shot, column + 2, top),
    );
    if outside == GROUND || inside != GROUND {
        let frame = keep_frame(&shot, &mut home, "session_plate");
        panic!(
            "the plate's top edge reads {} outside and {} inside, where only the inside \
             belongs to the ground {}; the frame is {}",
            hex(outside),
            hex(inside),
            hex(GROUND),
            frame.display(),
        );
    }
    expect_key_line(&shot, &mut home, 19, (41, 119), 840, "session_key_line");
}

/// The help header names both scopes. The active `applicable` sits in a chip
/// box on the tab wash, and `all` follows as text on the plate's ground.
///
/// The box is `applicable` with 11 sixteenths at each side, and it ends 4
/// sixteenths before the pill of `all`, which ends 4 sixteenths inside the
/// header's end at cell 143. So it runs from 2060 to 2217 sixteenths across the
/// screen. The header row is cell row 3, and the box draws 1 px right and 7 px
/// down of its sixteenths, each edge on the nearest pixel. So the tab wash
/// fills the pixels from (1160, 61) to (1247, 78), and no other pixel of the
/// header's 32 px band, pixel rows 54 to 85, takes it. In that band, the 32 px
/// from x 1252 hold `all` with no box, so most of them keep the ground.
#[test]
fn the_help_header_names_both_scopes() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "basic-diff", "unstaged.txt", "?<Settle>");

    expect_color_box(
        &shot,
        &mut home,
        TAB_WASH,
        54..86,
        (1160, 61, 1247, 78),
        "help_active_scope",
    );
    expect_region(
        &shot,
        &mut home,
        (1252, 61, 32, 18),
        GROUND,
        "help_inactive_scope",
    );
}

/// The help modal's detail pane is an Island on the base surface, 8 px right of
/// the list's Island.
///
/// The list ends before cell 82, the separator column, and the detail starts at
/// cell 83. Cell row 30 is blank in both panes, and on its middle pixel row the
/// two Islands stand 8 px apart across the separator. A blank cell low in the
/// detail reads the base surface.
#[test]
fn the_help_detail_draws_on_the_editor_surface() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "basic-diff", "unstaged.txt", "?<Settle>");

    expect_islands_apart(&shot, &mut home, 82, 30, "help_islands");
    expect_region(
        &shot,
        &mut home,
        cell_rect(110, 38, 1, 1),
        BASE,
        "help_detail",
    );
}

/// A hover ends in a footer row on the raised surface, inside the overlay box.
///
/// The server loads the crate before it answers, so the hover key plays again
/// until a raised row shows, each try waiting a fixed time. The raised cells
/// form one run in one row, and the box's fill surrounds that run.
#[test]
fn a_hover_ends_in_a_footer_on_the_raised_surface() {
    let mut home = support::scratch_home();
    let mut session = spawn_loaded(home.path());
    play(&mut session, "/Greeter<Enter>");

    let deadline = Instant::now() + LSP_DEADLINE;
    let (shot, raised) = loop {
        play(&mut session, "<Esc><Space>li<Wait:2000>");
        let shot = session.snapshot().expect("a snapshot");
        let raised = cells_of(&shot, RAISED);
        if !raised.is_empty() {
            break (shot, raised);
        }
        assert!(
            Instant::now() < deadline,
            "no hover opened before the deadline"
        );
    };

    let (first, row) = raised[0];
    let last = raised[raised.len() - 1].0;
    if raised != (first..=last).map(|col| (col, row)).collect::<Vec<_>>() {
        let frame = keep_frame(&shot, &mut home, "footer_run");
        panic!(
            "the raised cells {raised:?} are not one run in one row; the frame is {}",
            frame.display(),
        );
    }

    let middle = (first + last) / 2;
    for (col, row, what) in [
        (first - 1, row, "box_left_edge"),
        (last + 1, row, "box_right_edge"),
        (middle, row - 1, "box_body"),
        (middle, row + 1, "box_bottom_edge"),
    ] {
        expect_region(&shot, &mut home, cell_rect(col, row, 1, 1), OVERLAY, what);
    }
}

/// A completion row of a function leads with its badge on the function tint,
/// and the selected first row is a box in the tab wash with 4 px corners.
///
/// The server loads the crate before it answers, so the completion key plays
/// again until the tint shows. The popup opens with no row selected, so Tab
/// then selects the first row. The prefix `mai` names the fixture's `main`
/// function. Every badge sits in the box's first column, so the tinted cells
/// all share one column.
///
/// The badge's box stands 1 px inside its row, so the first tinted cell's
/// first pixel row shows the row's box. Its pixel column 0 lies outside the
/// box's corner arc and keeps the overlay, and its column 4 lies on the box's
/// straight top edge.
#[test]
fn a_function_completion_leads_with_its_badge_on_the_function_tint() {
    let mut home = support::scratch_home();
    let mut session = spawn_loaded(home.path());
    play(&mut session, "/unused<Enter>omai");

    let deadline = Instant::now() + LSP_DEADLINE;
    loop {
        play(&mut session, "<C-Space><Wait:2000>");
        let shot = session.snapshot().expect("a snapshot");
        if !cells_of(&shot, TINT_ACCENT).is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no function completion showed before the deadline"
        );
    }

    play(&mut session, "<Tab><Settle>");
    let shot = session.snapshot().expect("a snapshot");
    let tinted = cells_of(&shot, TINT_ACCENT);

    if tinted.is_empty() || tinted.iter().any(|&(col, _)| col != tinted[0].0) {
        let frame = keep_frame(&shot, &mut home, "completion_badges");
        panic!(
            "the function tint cells {tinted:?} are not one badge column; the frame is {}",
            frame.display(),
        );
    }

    let (col, row) = tinted[0];
    let (x, y, _, _) = cell_rect(col, row, 1, 1);
    expect_region(
        &shot,
        &mut home,
        (x, y, 1, 1),
        OVERLAY,
        "selected_row_corner",
    );
    expect_region(
        &shot,
        &mut home,
        (x + 4, y, 1, 1),
        TAB_WASH,
        "selected_row_top_edge",
    );
}

/// A selection washes its range, the primary cursor is the terminal's own
/// opaque block, and a secondary cursor takes the theme's cursor block.
///
/// The text starts in cell 6, and the tab bar's band takes rows 0 and 1.
/// `jjvll` selects `3 t` on row 4, so the wash covers the `3` and the blank
/// cell after it, and the primary cursor sits on the `t` in cell 8. `<Esc>CC`
/// copies the selection onto the next two rows, and the newest, on row 6,
/// takes the primary, which leaves the cursor on row 4 secondary.
#[test]
fn the_selection_scene_paints_the_wash_and_both_cursor_kinds() {
    let mut home = support::scratch_home();
    let mut session = spawn_settled(home.path(), "basic-diff", "unstaged.txt");

    play(&mut session, "jjvll<Settle>");
    let selected = session.snapshot().expect("a snapshot");
    expect_region(
        &selected,
        &mut home,
        cell_rect(7, 4, 1, 1),
        WASH,
        "selection_wash",
    );
    expect_region(
        &selected,
        &mut home,
        cell_rect(8, 4, 1, 1),
        CURSOR_PRIMARY,
        "primary_cursor",
    );

    play(&mut session, "<Esc>CC<Settle>");
    let copied = session.snapshot().expect("a snapshot");
    expect_region(
        &copied,
        &mut home,
        cell_rect(8, 4, 1, 1),
        CURSOR_SECONDARY,
        "secondary_cursor",
    );
    expect_region(
        &copied,
        &mut home,
        cell_rect(8, 6, 1, 1),
        CURSOR_PRIMARY,
        "copied_primary_cursor",
    );
}

/// The focused editor fills its cursor line across the gutter and the text,
/// and the row above keeps the base surface.
///
/// The tab bar's band takes rows 0 and 1, so `jj` puts the cursor on row 4,
/// `3 three`, a row with no git lane. Cell 1 holds the lanes, and cell 80 lies
/// past the line's end.
#[test]
fn the_cursor_line_carries_its_fill() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "basic-diff", "unstaged.txt", "jj<Settle>");

    for (rect, want, what) in [
        (cell_rect(80, 4, 1, 1), CURSOR_LINE, "cursor_line_text"),
        (cell_rect(1, 4, 1, 1), CURSOR_LINE, "cursor_line_gutter"),
        (cell_rect(80, 3, 1, 1), BASE, "row_above_the_cursor_line"),
    ] {
        expect_region(&shot, &mut home, rect, want, what);
    }
}

/// A gzip file's pane rings its text in the dashed read-only hairline.
///
/// The tab bar's band takes rows 0 and 1, so the first content row is row 2,
/// and the ring's top edge is that row's first pixel row. Three pixels in
/// five carry the dashed stroke, so the stroke's color leads a run of them,
/// and the run two pixels down lies under the stroke on the editor surface.
/// Cells 20 to 60 lie clear of the ring's rounded corners and of the label at
/// its right end. `j` moves the cursor to row 3, so row 2 carries no cursor
/// line fill.
#[test]
fn a_read_only_pane_draws_the_dashed_ring_over_its_text() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "read-only", "CHANGELOG.md.gz", "j<Settle>");
    let (x, y, width, _) = cell_rect(20, 2, 40, 1);

    expect_region(
        &shot,
        &mut home,
        (x, y, width, 1),
        READONLY_FRAME,
        "ring_top_edge",
    );
    expect_region(
        &shot,
        &mut home,
        (x, y + 2, width, 1),
        BASE,
        "under_the_ring",
    );
}

/// A gzip csv opens as the table grid, so the status row leads with the Data
/// View chip.
///
/// [`expect_data_view_chip`] reads the chip.
#[test]
fn a_csv_opens_as_the_table_grid() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "data-view", "data/sales.csv.gz", "");

    expect_data_view_chip(&shot, &mut home, "csv_opens_as_grid");
}

/// A DuckDB table draws a solid teal frame, a cyan Frame Label, a Type Tag
/// after each column's name, and four lit capability words.
///
/// The csv whose rows the relation holds opens as a table with a dashed ring,
/// a label of another color, no tag, and five lit words, so the scene reads
/// that table beside the relation's. The csv's frame stands where the raw
/// table scene measures it, the border from (14, 40) to (1425, 869). The
/// relation's view lists its database's catalog on an island of its own at
/// the pane's left, so its border runs from x 252 instead, 238 px right.
///
/// On y 400, under the catalog's rows, the catalog's island fills 230 px of
/// the surface from x 8, 1 px into the window margin. The window ground shows
/// in the margin's 8 px before it and in the 8 px after it, where the grid's
/// island starts 6 px before the frame's border.
///
/// The label and the tags are thin text, so they count by nearness to their
/// colors. The tags count against the csv header's count over the same
/// pixels, a band where no tag draws.
///
/// The strip's lit words fill 14 px pills from y 73. On y 74, above the words'
/// glyphs, each pill's fill runs unbroken, and the csv's five pills end in
/// `edit`. The relation lights the four before it and leaves `edit`, which a
/// relation cannot do, without a fill.
#[test]
fn a_duckdb_table_draws_its_frame_tags_and_capabilities() {
    let mut home = support::scratch_home();
    let duck = table_frame(home.path(), "duck-table", "stoat.duckdb", "");
    let csv = table_frame(home.path(), "data-view", "data/sales.csv", "");
    let near_count = |shot: &Snapshot, rect: PixelRect, color: [u8; 3]| {
        pixels_where(shot, rect, |pixel| near(pixel, color))
    };
    let (label, header) = ((1100, 33, 314, 13), (286, 94, 1132, 18));
    let lit = |shot| fill_runs(shot, (700, 74, 720), TINT_INTERNAL);
    let (duck_lit, csv_lit) = (lit(&duck), lit(&csv));

    let checks = [
        (
            "the frame's bottom edge is solid",
            longest_run(&duck, (252, 869, 1174), DUCK_FRAME) >= 1142,
        ),
        (
            "the csv's bottom edge is dashed",
            longest_run(&csv, (14, 869, 1412), READONLY_FRAME) < 40,
        ),
        (
            "the frame's left edge",
            near_count(&duck, (252, 60, 1, 700), DUCK_FRAME) == 700,
        ),
        (
            "the catalog's island",
            fill_runs(&duck, (0, 400, 252), BASE) == [(8, 230)],
        ),
        (
            "the ground beside the catalog's island",
            fill_runs(&duck, (0, 400, 252), GROUND) == [(0, 8), (238, 8)],
        ),
        (
            "the label's ink on the top border",
            near_count(&duck, label, INFO) > 30,
        ),
        (
            "no cyan ink on the csv's top border",
            near_count(&csv, label, INFO) == 0,
        ),
        (
            "Type Tag ink in the header band",
            near_count(&duck, header, TYPE_TAG) > near_count(&csv, header, TYPE_TAG) + 100,
        ),
        (
            "four lit capability words, the csv's before edit",
            duck_lit.len() == 4 && csv_lit.len() == 5 && csv_lit.starts_with(&duck_lit),
        ),
    ];
    expect_checks(&duck, &mut home, &checks, "duck_table");
}

/// A nested DuckDB table previews its nested cells in the tree's colors, and
/// its open row draws a detail block with the cursor on one of its rows.
///
/// The keys open order 10243, the second row, from its row number, and move
/// down to the block's `tier` row. The body's first row starts at y 114 on an
/// 18 px pitch, so row 1 runs from y 114 and the open row from y 132. The
/// block runs from y 150 to 352, a 2 px pad, eleven detail rows from y 152,
/// and a 2 px pad, and row 3 starts at y 354 past a 2 px gap. The `name` row
/// runs from y 170 and the `tier` row from y 188.
///
/// The view lists its database's catalog on an island of its own at the
/// pane's left, so the frame's border runs from x 252, and the frame's inside
/// from x 253, where the block's accent draws.
///
/// The block's fill and the cursor's fill count by their exact colors, since
/// the block's color lies within [`near`] of the pane's. Text counts by
/// nearness to its color. A detail name starts 44 px into the frame, at x
/// 297, and a value 280 px in, at x 533, where `+ column` follows the value
/// of the cursor's row alone.
///
/// `+ column` draws at the Small size, where few pixels take the info color
/// whole, so it counts by hue, as a pixel whose green and blue each pass its
/// red by more than 40. The green of a value never reaches that blue.
#[test]
fn a_nested_duckdb_table_draws_its_previews_and_its_open_row() {
    let mut home = support::scratch_home();
    let shot = table_frame(
        home.path(),
        "duck-nested",
        "stoat.duckdb",
        "jhl<Settle>jjj<Settle>",
    );
    let near_count =
        |rect: PixelRect, color: [u8; 3]| pixels_where(&shot, rect, |pixel| near(pixel, color));
    let info_ink = |rect: PixelRect| {
        pixels_where(&shot, rect, |[r, g, b]| {
            g > r.saturating_add(40) && b > r.saturating_add(40)
        })
    };
    let row_1 = (287, 114, 1132, 18);

    let checks = [
        (
            "the block's accent",
            pixels_of(&shot, (253, 150, 2, 202), INFO) == 404,
        ),
        (
            "the block's fill over its pad and first two rows",
            pixels_of(&shot, (900, 150, 500, 38), HATCH) == 19000,
        ),
        (
            "the cursor's detail row",
            pixels_of(&shot, (900, 188, 500, 18), TABLE_CURSOR_ROW) == 9000,
        ),
        (
            "the gap under the block",
            pixels_of(&shot, (255, 352, 1162, 2), BASE) == 2324,
        ),
        (
            "row 3's preview under the gap",
            near_count((287, 354, 1132, 18), SUCCESS) > 20,
        ),
        ("row 1's preview keys", near_count(row_1, ACCENT) > 20),
        ("row 1's preview strings", near_count(row_1, SUCCESS) > 20),
        ("row 1's preview marks", near_count(row_1, MUTED) > 20),
        (
            "the detail names",
            near_count((297, 152, 110, 18), ACCENT) > 20,
        ),
        (
            "+ column on the cursor's row",
            info_ink((533, 188, 600, 18)) > 20,
        ),
        (
            "no + column on the name row",
            info_ink((533, 170, 600, 18)) == 0,
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "duck_nested");
}

/// A DuckDB file opens with its catalog's panel on an island of its own.
///
/// The island is 230 px wide from x 8. The ground shows in the 8 px after it,
/// and the grid's island starts at x 246, 6 px before the frame's border at
/// x 252.
///
/// The panel's rows stand 18 px apart from y 40, 4 px under the island's top
/// at y 36. They list the database, `main`, `reps`, `sales`, the view
/// `rev_by_rep` from y 112, `staging`, `returns_raw`, the `files` heading
/// from y 166, and `data/returns.csv`. The selected row is the row of the
/// relation the database lists first, so its checks read whole pixel columns
/// rather than one row. Its bar crosses the island with square corners, so the
/// columns at the island's two ends hold the bar's full 18 px, and the
/// columns past them hold none of it.
///
/// The `files` heading and the file's row land with the walk of the
/// workspace's files. The walk runs off the run loop and can end after the
/// first frame settles, so the scene waits for the heading's ink anywhere
/// over the panel's rows. A heading out of its place then fails the check of
/// its row rather than the wait.
///
/// The names draw at the Caption size, where antialiasing leaves few pixels
/// within [`near`] of their colors, so each counts by hue. The database's cyan
/// is a pixel whose green and blue each pass its red by more than 40. The
/// view's violet is one whose blue passes its green by more than 40 and whose
/// red passes it by more than 20. The heading's amber is one whose red passes
/// its blue by more than 30 and whose green passes it by more than 20. The
/// labels' gray passes none of these.
#[test]
fn a_duckdb_file_opens_with_its_catalog_panel() {
    let mut home = support::scratch_home();
    let cyan = |[r, g, b]: [u8; 3]| g > r.saturating_add(40) && b > r.saturating_add(40);
    let violet = |[r, g, b]: [u8; 3]| b > g.saturating_add(40) && r > g.saturating_add(20);
    let amber = |[r, g, b]: [u8; 3]| r > b.saturating_add(30) && g > b.saturating_add(20);
    let (rows, heading) = ((8, 36, 230, 300), (16, 166, 60, 18));
    let shot = {
        let mut session = spawn_settled(home.path(), "duck-catalog", "stoat.duckdb");
        wait_for(&mut session, "the catalog's files heading", |shot| {
            pixels_where(shot, rows, amber) > 10
        });
        session.snapshot().expect("a snapshot")
    };

    let checks = [
        (
            "the selected row's left end",
            pixels_of(&shot, (8, 36, 1, 300), SELECT) == 18,
        ),
        (
            "no selected row before the island",
            pixels_of(&shot, (0, 36, 8, 300), SELECT) == 0,
        ),
        (
            "the selected row's right end",
            pixels_of(&shot, (237, 36, 1, 300), SELECT) == 18,
        ),
        (
            "no selected row past the island",
            pixels_of(&shot, (238, 36, 8, 300), SELECT) == 0,
        ),
        (
            "the ground between the islands",
            pixels_of(&shot, (238, 60, 8, 300), GROUND) == 2400,
        ),
        (
            "the panel's fill on a row with no text",
            pixels_of(&shot, (200, 300, 38, 18), BASE) == 684,
        ),
        (
            "the grid's island before the frame",
            pixels_of(&shot, (246, 300, 6, 18), BASE) == 108,
        ),
        (
            "the frame's left border",
            pixels_where(&shot, (252, 60, 1, 600), |pixel| near(pixel, DUCK_FRAME)) == 600,
        ),
        (
            "the database row's name",
            pixels_where(&shot, (16, 40, 110, 18), cyan) > 20,
        ),
        (
            "the view row's name",
            pixels_where(&shot, (40, 112, 180, 18), violet) > 20,
        ),
        (
            "the files heading",
            pixels_where(&shot, heading, amber) > 10,
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "duck_catalog");
}

/// The csv of the `duck-table` fixture opens raw, with its Import Notice in a
/// raised box at the ring's lower right, and Escape takes the box down.
///
/// The ring's right and bottom borders run at x 1425 and y 869, where the raw
/// table scene measures them. The box stops 3 px short of the right border and
/// 1 px short of the bottom one, and it is 360 px wide. Its heading, two lines
/// of body, and key line take 14 px each, between 6 px of padding above and
/// below and a 4 px gap before the body and another before the keys, so the box
/// is 76 px tall. Its rect is 360 by 76 px from (1062, 792), with the heading's
/// line from y 798 and the key line from y 848.
///
/// The box's top 4 pixel rows read the raised surface inside its 6 px corners,
/// and the column at x 1058, 4 px left of the box, holds none of it. The
/// heading and the keys are thin caption text, so they count by nearness to
/// their colors.
///
/// The notice shows once per file, and a saved workspace remembers the files
/// it offered. A second session could then open with no notice whatever Escape
/// does, so the frame after Escape comes from the same session.
#[test]
fn a_raw_csv_offers_the_duckdb_import() {
    let mut home = support::scratch_home();
    let (shown, dismissed) = {
        let mut session = spawn_settled(home.path(), "duck-table", "data/sales.csv");
        let shown = session.snapshot().expect("a snapshot");
        play(&mut session, "<Esc><Settle>");
        (shown, session.snapshot().expect("a snapshot"))
    };
    let near_count =
        |rect: PixelRect, color: [u8; 3]| pixels_where(&shown, rect, |pixel| near(pixel, color));
    let (heading, keys) = ((1070, 798, 344, 14), (1070, 848, 344, 14));

    expect_region(
        &shown,
        &mut home,
        (1068, 792, 348, 4),
        RAISED,
        "notice_padding",
    );
    let checks = [
        ("the heading's text ink", near_count(heading, TEXT) > 200),
        ("the key line's cyan ink", near_count(keys, INFO) > 10),
        (
            "no raised pixel 4 px left of the box",
            pixels_of(&shown, (1058, 792, 1, 76), RAISED) == 0,
        ),
    ];
    expect_checks(&shown, &mut home, &checks, "import_notice");

    let dismissed_checks = [(
        "no raised pixel in the box's rect after Escape",
        pixels_of(&dismissed, (1062, 792, 360, 76), RAISED) == 0,
    )];
    expect_checks(
        &dismissed,
        &mut home,
        &dismissed_checks,
        "import_notice_dismissed",
    );
}

/// An `into` typed in the query and applied from the grid writes the csv's
/// rows to a table it creates in DuckDB, and the pane shows that table in its
/// teal ring with the time of the write in the Frame Label.
///
/// The fixture's `stoat.duckdb` already holds `main.sales`, so the write
/// creates `rev`, a table the database lacks. The first Escape leaves insert
/// mode in the query, and the second gives the grid the keys. Enter applies
/// the write once the strip's hint reads the apply key, which only a finished
/// run that previews the write shows.
///
/// The ring stands where the raw table scene measures its frame, the border
/// from (14, 40) to (1425, 869). Its top edge breaks for the label's box, from
/// x 1022 to 1412. The box fills with the surface from y 34 to 45, of which
/// the first 2 px stand over the pane's cells. The side edges are 1 px
/// columns, too thin for a pixel row's fill runs, so they count by nearness
/// down x 14 and x 1425.
///
/// The DuckDB table scene reads its label, which ends without a time, inside
/// the 314 px from x 1100. With the time, the label's cyan ink runs 372 px,
/// from x 1032 to 1403.
#[test]
fn an_into_applied_from_the_grid_shows_the_created_table() {
    let mut home = support::scratch_home();
    let created = {
        let mut session = spawn_settled(home.path(), "duck-table", "data/sales.csv");
        play(&mut session, "iinto rev<Esc><Esc><Settle>");
        wait_for(&mut session, "the strip's apply key", |shot| {
            pixels_where(shot, (15, 68, 1085, 24), |[r, g, b]| {
                g > r.saturating_add(30) && b > r.saturating_add(30)
            }) > 0
        });

        play(&mut session, "<Enter>");
        wait_for(&mut session, "the created table's teal ring", |shot| {
            !fill_runs(shot, (14, 40, 1412), DUCK_FRAME).is_empty()
        });
        session.snapshot().expect("a snapshot")
    };
    let near_count =
        |rect: PixelRect, color: [u8; 3]| pixels_where(&created, rect, |pixel| near(pixel, color));
    let ink: Vec<u32> = (1022..1413)
        .filter(|&x| near_count((x, 33, 1, 13), INFO) > 0)
        .collect();

    let checks = [
        (
            "the top edge on both sides of the label",
            fill_runs(&created, (14, 40, 1412), DUCK_FRAME) == [(19, 1003), (1413, 8)],
        ),
        (
            "the surface in the label's left pad",
            pixels_of(&created, (1022, 34, 5, 12), BASE) == 5 * 12,
        ),
        (
            "the bottom edge",
            fill_runs(&created, (14, 869, 1412), DUCK_FRAME) == [(19, 1402)],
        ),
        (
            "the left edge",
            near_count((14, 60, 1, 700), DUCK_FRAME) == 700,
        ),
        (
            "the right edge",
            near_count((1425, 60, 1, 700), DUCK_FRAME) == 700,
        ),
        (
            "the label's ink from x 1032 to 1403",
            (ink.first(), ink.last()) == (Some(&1032), Some(&1403)),
        ),
    ];
    expect_checks(&created, &mut home, &checks, "created_table");
}

/// The data chord flips the csv to its Text, under a 22 px header strip.
///
/// The tab bar's band takes rows 0 and 1, so the content top is pixel row 36.
/// The strip's rule takes the pixel row 22 px down, 58, across the pane's 150
/// cells from pixel column 9, and the pixel rows 57 and 59 on either side of
/// it read the base. The chip's box stands 10 px into the pane and 3 px down,
/// 16 px tall and 43 px wide for the word `text` at the caption size and its
/// 6 px pads, so it spans the pixels from (19, 39) to (61, 54).
///
/// The strip, its rule, and a 4 px pad take 27 px. The text's first row, row
/// 4, rises 9 px from its cell edge to pixel row 63, 27 px under the content
/// top, so the pixel rows 59 to 62 hold the base alone. The risen row holds
/// the header line's number and text from cell 2, past the lane column, and
/// its ink reaches into the pixel rows 63 to 71, which row 3 holds at rest.
/// While the strip shows, the gzip file draws no read-only ring, so no pixel
/// from the content top to the status row takes the ring's color.
#[test]
fn the_data_chord_shows_text_under_a_22_px_strip() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "data-view",
        "data/sales.csv.gz",
        "<Space>Tt<Settle>",
    );

    expect_region(&shot, &mut home, (9, 57, 1350, 1), BASE, "over_the_rule");
    expect_region(&shot, &mut home, (9, 59, 1350, 1), BASE, "under_the_rule");
    expect_color_box(
        &shot,
        &mut home,
        DIVIDER,
        36..58,
        (19, 39, 61, 54),
        "strip_chip_box",
    );

    let checks = [
        (
            "the rule spans the pane",
            longest_run(&shot, (9, 58, 1350), DIVIDER) == 1350,
        ),
        (
            "the base alone between the rule and the text",
            distinct_colors(&shot, (9, 59, 1350, 4)) == 1 && pixel(&shot, 9, 59) == BASE,
        ),
        (
            "the header line's glyphs from pixel row 63",
            brightest(&shot, (18, 63, 149 * 9, 9)) > 0x80,
        ),
        (
            "no read-only ring",
            pixels_of(&shot, cell_rect(0, 2, 160, 47), READONLY_FRAME) == 0,
        ),
    ];
    let failed: Vec<&str> = checks
        .iter()
        .filter(|(_, held)| !held)
        .map(|(check, _)| *check)
        .collect();
    if !failed.is_empty() {
        let frame = keep_frame(&shot, &mut home, "data_strip");
        panic!(
            "these checks fail: {failed:?}; the frame is {}",
            frame.display(),
        );
    }
}

/// The Text presentation's first text row stands 27 px under the pane's
/// content top, right under the strip, its rule, and its 4 px pad.
///
/// The tab bar's band takes rows 0 and 1, so the content top is pixel row 36,
/// and the strip, its rule, and its pad take the pixel rows 36 to 62. The first
/// text row's cells are row 4, at pixel row 72 at rest, and the row rises 9 px
/// to the pixel rows 63 to 80. The toggle keeps the table's cursor on the first
/// data line, so `gg` puts it on the header line, whose cursor line then fills
/// the risen row. At cell 80, past every line's end, the pixel rows 62 and 81
/// read the base on either side of that fill.
///
/// The header's first field, `order_id`, takes the eight text columns from
/// cell 6, past the gutter. It draws in its column's color, so its ink counts
/// as any pixel brighter than 0x80 in a channel, which no surface reaches. The
/// ink lies in the risen row and none of it in the pad's pixel rows 59 to 62.
///
/// The status band takes rows 48 and 49, so the last text row is row 47, at
/// the pixel rows 846 to 863 at rest. Its rise leaves the pixel rows 855 to 863
/// under it, which read the base.
#[test]
fn the_text_strip_sets_its_first_row_27_pixels_under_the_pane_top() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "data-view",
        "data/sales.csv",
        "<Space>Tt<Settle>gg<Settle>",
    );
    let (x, _, width, height) = cell_rect(80, 0, 1, 1);
    let (_, last_row, ..) = cell_rect(80, ROWS - 3, 1, 1);
    let (text_x, _, text_width, _) = cell_rect(6, 0, 8, 1);
    let ink = |y, rows| {
        pixels_where(&shot, (text_x, y, text_width, rows), |[r, g, b]| {
            r.max(g).max(b) > 0x80
        })
    };

    expect_region(
        &shot,
        &mut home,
        (x, 63, width, height),
        DATA_CURSOR_LINE,
        "first_text_row",
    );
    let half = height / 2;
    let checks = [
        ("pixel row 62 reads the base", pixel(&shot, x, 62) == BASE),
        (
            "pixel row 63 reads the cursor line",
            pixel(&shot, x, 63) == DATA_CURSOR_LINE,
        ),
        (
            "pixel row 80 reads the cursor line",
            pixel(&shot, x, 80) == DATA_CURSOR_LINE,
        ),
        ("pixel row 81 reads the base", pixel(&shot, x, 81) == BASE),
        ("the header's ink in the risen row", ink(63, height) > 0),
        ("no ink in the pad", ink(59, 4) == 0),
        (
            "the base under the last text row",
            pixels_of(&shot, (x, last_row + half, width, half), BASE) == (width * half) as usize,
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "text_strip_first_row");
}

/// A float that shows the strip sets its first text row 27 px under its body's
/// top, as a split pane does.
///
/// [`FLOAT_KEYS`] gives the float the box of cells (36, 7, 80, 36), so its body
/// takes the rows 9 to 40 between its header row and its status row, and its
/// content top is pixel row 162. The strip, its rule, and its pad take the
/// pixel rows 162 to 188. The first text row, row 11, stands at pixel row 198
/// at rest and rises 9 px to the pixel rows 189 to 206. The float's plate is
/// declared before the float's rect, so it holds none of those rows. `gg` puts
/// the float's cursor line on the header row, and at cell 100, past every
/// line's end, the pixel rows 188 and 207 read the base on either side of it.
///
/// The float's text starts at cell 42, under the block cursor. The seven text
/// columns after it hold `rder_id`, whose glyphs reach into the risen row's top
/// half, the pixel rows 189 to 197, which belong to the head at rest. No ink
/// lies in the pad's pixel rows 185 to 188.
///
/// The last text row, row 40, takes the pixel rows 720 to 737 at rest. Its rise
/// leaves the pixel rows 729 to 737 under it, which read the base.
#[test]
fn a_text_strip_float_sets_its_first_row_27_pixels_under_its_body_top() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "data-view",
        "data/sales.csv",
        &format!("<Space>Tt<Settle>{FLOAT_KEYS}gg<Settle>"),
    );
    let (x, _, width, height) = cell_rect(100, 0, 1, 1);
    let (_, last_row, ..) = cell_rect(100, 40, 1, 1);
    let (text_x, _, text_width, _) = cell_rect(43, 0, 7, 1);
    let ink = |y, rows| {
        pixels_where(&shot, (text_x, y, text_width, rows), |[r, g, b]| {
            r.max(g).max(b) > 0x80
        })
    };

    expect_region(
        &shot,
        &mut home,
        (x, 189, width, height),
        DATA_CURSOR_LINE,
        "first_float_row",
    );
    let half = height / 2;
    let checks = [
        ("pixel row 188 reads the base", pixel(&shot, x, 188) == BASE),
        (
            "pixel row 189 reads the cursor line",
            pixel(&shot, x, 189) == DATA_CURSOR_LINE,
        ),
        (
            "pixel row 206 reads the cursor line",
            pixel(&shot, x, 206) == DATA_CURSOR_LINE,
        ),
        ("pixel row 207 reads the base", pixel(&shot, x, 207) == BASE),
        (
            "the header's ink in the risen row's top half",
            ink(189, half) > 0,
        ),
        ("no ink in the pad", ink(185, 4) == 0),
        (
            "the base under the last text row",
            pixels_of(&shot, (x, last_row + half, width, half), BASE) == (width * half) as usize,
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "float_strip_first_row");
}

/// Each of six data panes side by side draws its text on the pixel rows of its
/// line numbers.
///
/// A pane's strip ends inside a cell, so the terminal raises the cells of its
/// text 9 px to stand right under the strip. The program places the line
/// numbers there itself. The first text row of each pane takes the pixel rows
/// 63 to 80.
///
/// The first five panes are 25 cells wide, hold the same text, and lack the
/// focus, so the fifth pane reads 900 px right of the first as the first does.
/// The sixth pane has the focus, and its cursor line fills its first text row.
/// At pixel column 1212, between the row's `[` and its note, the pixel rows 62
/// and 81 read the base on either side of that fill. The row's number draws in
/// the pixel columns 1165 to 1171, with its ink in the same pixel rows.
#[test]
fn six_data_panes_draw_their_text_beside_its_line_numbers() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "data-view",
        "orders.json",
        &"<Space>as<Settle>".repeat(5),
    );
    let first_row: Vec<[u8; 3]> = (62..82).map(|y| pixel(&shot, 1212, y)).collect();
    let number_ink = |y, rows| {
        pixels_where(&shot, (1165, y, 7, rows), |[r, g, b]| {
            r.max(g).max(b) > 0x80
        })
    };

    let checks = [
        (
            "the fifth pane reads as the first",
            (59..856).all(|y| (9..225).all(|x| pixel(&shot, x, y) == pixel(&shot, x + 900, y))),
        ),
        (
            "the sixth pane's first text row on the pixel rows 63 to 80",
            first_row == [vec![BASE], vec![DATA_CURSOR_LINE; 18], vec![BASE]].concat(),
        ),
        ("its number's ink in those rows", number_ink(63, 18) > 0),
        ("no number's ink over them", number_ink(59, 4) == 0),
    ];
    expect_checks(&shot, &mut home, &checks, "six_data_panes");
}

/// The Blame Card under a risen cursor line stands 4 px under the line, as it
/// stands under a line at rest.
///
/// `gg5j` puts the cursor on the sixth line, whose cells are row 9, at the
/// pixel rows 162 to 179 at rest, and which rises 9 px to the pixel rows 153
/// to 170. The card opens on the rows under the line and rises with them, so
/// the pixel rows 171 to 174 read the base and the box's fill starts at pixel
/// row 175. The probe takes the cells 25 to 78, inside the box and past the
/// gutter's rule and the block cursor. The wait for the card reads the pixel
/// rows 184 to 219, which its box covers whether it rises or not.
#[test]
fn the_blame_card_stands_4_px_under_a_risen_cursor_line() {
    let mut home = support::scratch_home();
    let mut session = spawn_settled(home.path(), "data-view", "data/sales.csv");
    play(
        &mut session,
        "<Space>Tt<Settle>gg<Settle>5j<Settle><Space>ha",
    );
    let (_, line, _, height) = cell_rect(1, 9, 1, 1);
    wait_for_color(
        &mut session,
        (11, line + 1, 156, height - 1),
        BLAME_SELECTED,
        "the blame",
    );
    play(&mut session, "K");
    let (x, _, width, _) = cell_rect(25, 0, 54, 1);
    wait_for_color(&mut session, (x, 184, width, 36), RAISED, "the blame card");
    let shot = session.snapshot().expect("a snapshot");

    let checks = [
        (
            "pixel row 170 reads the cursor line",
            pixels_of(&shot, (x, 170, width, 1), DATA_CURSOR_LINE) == width as usize,
        ),
        (
            "the pixel rows 171 to 174 read the base",
            pixels_of(&shot, (x, 171, width, 4), BASE) == (width * 4) as usize,
        ),
        (
            "pixel row 175 reads the card's fill",
            pixels_of(&shot, (x, 175, width, 1), RAISED) == width as usize,
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "blame_card_under_risen_line");
}

/// A walkthrough slide over a risen csv stands its label box, the label's text,
/// and its card 9 px above their cells, as the rows under them stand.
///
/// The fixture's tour rings the den lamp order on line 7, whose cells are row
/// 10, at the pixel rows 180 to 197 at rest, and which rises 9 px to the pixel
/// rows 171 to 188. `a` labels the order in a box over the cells 56 to 80 of
/// the rows 10 to 12, which rises to the pixel rows 171 to 224, and the label's
/// text on row 11 rises to the pixel rows 189 to 206. The card over the cells
/// 108 to 149 of the rows 10 to 13 rises to the pixel rows 171 to 242.
///
/// So pixel row 176 reads the label box's fill, where a box on its cells starts
/// lower, and pixel row 228 reads the base, which that box still fills. The
/// pixel rows 207 to 221 under the label's text hold no ink, where text on its
/// cells draws. The card's pixel rows 178 and 245 read its fill and the base
/// in the same way. Each probe takes columns inside its box, clear of the
/// box's rounded corners and its text.
#[test]
fn a_walkthrough_slide_stands_on_a_risen_csv_row() {
    let mut home = support::scratch_home();
    let mut session = spawn_settled(home.path(), "data-tour", "data/sales.csv");
    play(
        &mut session,
        "<Space>Tt<Settle>:walkthrough tour<Enter><Settle><Space>W<Settle>a",
    );
    let (label_x, _, label_width, _) = cell_rect(60, 0, 16, 1);
    let (text_x, _, text_width, _) = cell_rect(58, 0, 19, 1);
    let (card_x, _, card_width, _) = cell_rect(112, 0, 34, 1);
    wait_for(&mut session, "the label and the card", |shot| {
        dominant_color(shot, (label_x, 182, label_width, 40)) == HOVER
            && dominant_color(shot, (card_x, 182, card_width, 58)) == HOVER
            && pixels_of(shot, (text_x, 189, text_width, 27), HOVER) < (text_width * 27) as usize
    });
    let shot = session.snapshot().expect("a snapshot");
    let row_reads =
        |x, y, width, color| pixels_of(&shot, (x, y, width, 1), color) == width as usize;

    let checks = [
        (
            "pixel row 176 reads the label box's fill",
            row_reads(label_x, 176, label_width, HOVER),
        ),
        (
            "pixel row 228 reads the base under the label box",
            row_reads(label_x, 228, label_width, BASE),
        ),
        (
            "no ink in the pixel rows 207 to 221 under the label's text",
            pixels_of(&shot, (text_x, 207, text_width, 15), HOVER) == (text_width * 15) as usize,
        ),
        (
            "pixel row 178 reads the card's fill",
            row_reads(card_x, 178, card_width, HOVER),
        ),
        (
            "pixel row 245 reads the base under the card",
            row_reads(card_x, 245, card_width, BASE),
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "walkthrough_slide_on_risen_row");
}

/// The data chord's second press returns the csv to the table grid, and the
/// status row's Data View chip with it.
///
/// [`expect_data_view_chip`] reads the chip, which the Text presentation
/// draws none of.
#[test]
fn the_data_chord_returns_to_the_grid() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "data-view",
        "data/sales.csv.gz",
        "<Space>Tt<Settle><Space>Tt<Settle>",
    );

    expect_data_view_chip(&shot, &mut home, "chord_returns_to_grid");
}

/// The raw csv table draws its Query Editor, strip, header, and body rows at
/// the board heights, inside a dashed read-only frame.
///
/// The frame's border is the pixel box from (14, 40) to (1425, 869). Inside
/// it, the Query Editor's one line takes y 41 to 66 on the query surface, with
/// its rule at y 67. The strip takes y 68 to 91, with its rule at y 92, and
/// the header takes y 93 to 112 on the hatch, with its hairline at y 113. The
/// body rows start at y 114, the first under the cursor's fill. Each rule
/// spans the frame's inside, x 15 to 1424.
///
/// The frame's top side draws 3 px dashes 2 px apart, a gap at x 32 and 33
/// and a dash from x 34. Left of the Frame Label its longest run of the frame
/// color is one dash.
///
/// The last body row ends at y 851 and the pane's cells at y 863, so the
/// frame's bottom side stands past the cells. Left of the Import Notice the
/// island's surface fills the frame's inside down to that side and shows in
/// the gaps of its dashes.
#[test]
fn the_raw_table_draws_its_regions_at_the_board_heights() {
    let mut home = support::scratch_home();
    let shot = sales_table_frame(home.path(), "");

    let checks = [
        (
            "the Query Editor's line on its surface",
            pixels_of(&shot, (20, 45, 1400, 18), TABLE_QUERY) >= 1400 * 18 * 9 / 10,
        ),
        (
            "the query's rule at y 67",
            dominant_color(&shot, (15, 67, 1410, 1)) == DIVIDER,
        ),
        (
            "the strip's rule at y 92",
            dominant_color(&shot, (15, 92, 1410, 1)) == DIVIDER,
        ),
        (
            "the header's hairline at y 113",
            dominant_color(&shot, (15, 113, 1410, 1)) == HAIRLINE,
        ),
        (
            "the header's hatch from y 93",
            dominant_color(&shot, (20, 93, 1, 20)) == HATCH,
        ),
        (
            "the cursor row from y 114",
            dominant_color(&shot, (15, 114, 1410, 18)) == TABLE_CURSOR_ROW,
        ),
        (
            "the frame's top side in 3 px dashes",
            longest_run(&shot, (30, 40, 1000), READONLY_FRAME) == 3,
        ),
        (
            "a gap at x 33 and a dash at x 34",
            [pixel(&shot, 33, 40), pixel(&shot, 34, 40)] == [BASE, READONLY_FRAME],
        ),
        (
            "the island's surface from the last row to the bottom side",
            pixels_of(&shot, (20, 852, 1000, 17), BASE) == 1000 * 17,
        ),
        (
            "the island's surface in the gaps of the bottom side",
            [READONLY_FRAME, BASE].map(|color| pixels_of(&shot, (20, 869, 1000, 1), color))
                == [600, 400],
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "raw_table_regions");
}

/// Two typed clauses tint their rows of the Query Editor, and the strip draws
/// their chips beside the lit capabilities.
///
/// The keys type `filter region == "west"` and `sort -revenue` on the Query
/// Editor's two lines and return to the grid. The filter's row takes y 45 to
/// 62 and the sort's y 63 to 80. Each fills with its chip's tint from x 17,
/// behind a 2 px bar of the chip's color at x 15 and 16.
///
/// Two lines make the Query Editor 44 px tall, so its rule moves to y 85 and
/// the strip takes y 86 to 109, with its rule at y 110. Each chip's tint fills
/// the 16 px from 4 px under the strip's top, y 90 to 105, and the lit
/// capabilities' tint fills 14 px at the strip's right, y 91 to 104. No other
/// row from the query's rule to the strip's holds a pixel of the three tints.
#[test]
fn the_raw_table_strip_draws_its_chips_and_capabilities() {
    let mut home = support::scratch_home();
    let shot = sales_table_frame(
        home.path(),
        "ifilter region == \"west\"<Enter>sort -revenue<Esc><Tab><Settle>",
    );

    let strip_rows = |color| -> Vec<u32> {
        (85..=110)
            .filter(|&y| pixels_of(&shot, (15, y, 1410, 1), color) > 0)
            .collect()
    };
    let checks = [
        (
            "the filter clause's bar",
            bar_columns(&shot, (45, 18), WARNING) == [15, 16],
        ),
        (
            "the sort clause's bar",
            bar_columns(&shot, (63, 18), ACCENT) == [15, 16],
        ),
        (
            "the filter clause's row on its tint",
            dominant_color(&shot, (17, 45, 1408, 18)) == TINT_FILTER,
        ),
        (
            "the sort clause's row on its tint",
            dominant_color(&shot, (17, 63, 1408, 18)) == TINT_SORT,
        ),
        (
            "the filter chip's 16 px tint",
            strip_rows(TINT_FILTER) == (90..106).collect::<Vec<u32>>(),
        ),
        (
            "the sort chip's 16 px tint",
            strip_rows(TINT_SORT) == (90..106).collect::<Vec<u32>>(),
        ),
        (
            "the capabilities' 14 px tint",
            strip_rows(TINT_INTERNAL) == (91..105).collect::<Vec<u32>>(),
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "raw_table_strip");
}

/// The JSON tree draws its four columns, its view switch, and the rows the
/// cursor's key marks.
///
/// `:table` opens the records of `orders.json` as the tree. Its header reads
/// the columns' names from x 57, 325, 493, and 701, past the 34 px lead and
/// the 8 px gaps around the 260, 160, and 200 px `path`, `type`, and `value`
/// columns. Each name's ink starts within 5 px of its column's left, and the
/// 8 px before that hold none.
///
/// The strip's view switch fills its lit `tree` half on the strong surface
/// and its unlit `table` half on the hover surface. The halves stand 16 px
/// tall from y 72 and touch, with no column between them.
///
/// The cursor opens on the first record's row, y 132 to 149. Two `j` presses
/// move it onto the record's `status` key, which marks the `status` row of
/// every record on the select surface, y 168 to 185, 294 to 311, and 402 to
/// 419. At least 90 percent of each band is that surface and its text is the
/// rest. No other pixel row inside the frame holds it.
#[test]
fn the_json_tree_draws_its_columns_and_switch() {
    let mut home = support::scratch_home();
    let shot = {
        let mut session = spawn_settled(home.path(), "data-view", "orders.json");
        play(&mut session, ":table<Enter>");
        wait_for_color(
            &mut session,
            (15, 132, 1410, 18),
            TABLE_CURSOR_ROW,
            "the tree's first record",
        );
        play(&mut session, "jj<Settle>");
        session.snapshot().expect("a snapshot")
    };

    let headed = |x: u32| {
        brightest(&shot, (x - 8, 93, 8, 20)) < 0x40 && brightest(&shot, (x, 93, 5, 20)) > 0x80
    };
    let run = |columns: &[u32]| {
        !columns.is_empty() && columns.windows(2).all(|pair| pair[1] == pair[0] + 1)
    };
    let columns_of = |color| -> Vec<u32> {
        (15..1425)
            .filter(|&x| pixels_of(&shot, (x, 41, 1, 828), color) > 0)
            .collect()
    };
    let rows_of = |color| -> Vec<u32> {
        (41..869)
            .filter(|&y| pixels_of(&shot, (15, y, 1410, 1), color) > 0)
            .collect()
    };

    let (lit, unlit) = (columns_of(STRONG), columns_of(HOVER));
    let switch_rows: Vec<u32> = (72..88).collect();
    let status_rows = [168, 294, 402];
    let marked: Vec<u32> = status_rows
        .into_iter()
        .flat_map(|top| top..top + 18)
        .collect();
    let checks = [
        (
            "the header's names from x 57, 325, 493, and 701",
            [57, 325, 493, 701].into_iter().all(headed),
        ),
        ("the switch's lit half", run(&lit)),
        (
            "the unlit half from the column after the lit half",
            run(&unlit) && lit.last().map(|x| x + 1) == unlit.first().copied(),
        ),
        (
            "both halves 16 px tall from y 72",
            [rows_of(STRONG), rows_of(HOVER)] == [switch_rows.clone(), switch_rows],
        ),
        (
            "the status rows on the select surface",
            status_rows
                .into_iter()
                .all(|y| pixels_of(&shot, (15, y, 1410, 18), SELECT) >= 1410 * 18 * 9 / 10),
        ),
        (
            "the select surface on the status rows alone",
            rows_of(SELECT) == marked,
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "json_tree");
}

/// The RON tree draws its root row, its fields one level in past the flat
/// lead, and its chips and variant in the colors board StructFormats draws
/// `theme.ron` in.
///
/// `:table` opens the tree under a one-line query, so the body's top is y 114
/// and the inner left x 15. The flat tree's 8 px lead and its gaps put the
/// path column at x 31 and the value column at x 467. The root row `$` takes
/// y 114 to 131, and tree row i the 18 px from y 132 + 18 i. `jjl` opens
/// `Island` and `jjjl` opens `Overlay`, so rows 2, 4, and 9 are `Island`, its
/// `shadow`, and `gutter`.
///
/// The root row and row 2 carry a `struct` chip, row 4 an `enum` chip, and
/// row 9 a `tuple` chip, each in its tag's tint, as [`chip_at`] reads them.
/// The lead and the 24 px left of the fields' level hold only the base over
/// rows 0 and 1, and the open mark of row 1, `panels`, inks from x 47, one
/// level in.
/// Row 4's value `Tucked` draws in the variant's yellow, and its note
/// `unit variant` right of it in the muted gray.
#[test]
fn the_ron_tree_draws_its_root_tags_and_flat_lead() {
    let mut home = support::scratch_home();
    let shot = tree_frame(
        home.path(),
        "theme.ron",
        (132, SELECT),
        "jjl<Settle>jjjl<Settle>",
    );
    let row = |i: u32| 132 + 18 * i;

    let yellow = |[r, g, b]: [u8; 3]| r > b.saturating_add(60) && g > b.saturating_add(40);
    let value = (467, row(4), 200, 18);
    let note = last_column_where(&shot, value, yellow).map(|x| (x + 1, row(4), 666 - x, 18));

    let checks = [
        (
            "the root row's struct chip",
            chip_at(&shot, 114, TINT_SPECIAL),
        ),
        ("Island's struct chip", chip_at(&shot, row(2), TINT_SPECIAL)),
        ("shadow's enum chip", chip_at(&shot, row(4), TINT_FILTER)),
        ("gutter's tuple chip", chip_at(&shot, row(9), TINT_INTERNAL)),
        (
            "the lead on the base",
            pixels_of(&shot, (15, row(0), 8, 36), BASE) == 8 * 36,
        ),
        (
            "the base left of the fields' level",
            pixels_of(&shot, (23, row(0), 24, 36), BASE) == 24 * 36,
        ),
        (
            "panels' open mark from x 47",
            pixels_where(&shot, (47, row(1), 9, 18), inked) > 0,
        ),
        ("Tucked in the variant's yellow", note.is_some()),
        (
            "its note in the muted gray",
            note.is_some_and(|band| muted_ink_in(&shot, band)),
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "ron_tree");
}

/// The YAML tree draws each document as a top row with no root row over it,
/// with the chips and the parts of values board StructFormats draws for
/// `ci.yaml`.
///
/// `:table` opens the tree under a one-line query, and a stream has no root
/// row, so tree row i takes the 18 px from y 114 + 18 i. `jl`, `jjjl`, and
/// `jl` open `defaults`, `jobs`, and `test`, so rows 0 and 11 are the two
/// documents, row 1 `defaults`, row 6 the merge key `<<`, and row 9 `run`.
///
/// The documents' `doc` chips draw on the overlay surface, and the chips of
/// the anchor and the alias in the internal tint, as [`chip_at`] reads them.
/// A document's row stands at no indent, so its open mark inks left of x 47,
/// where row 1's path starts one level in. The merge key's value and its note
/// draw in the muted gray. Row 9's string draws in the green, and its comment
/// `# all crates` right of it in the quiet gray.
#[test]
fn the_yaml_tree_draws_its_documents_with_no_root_row() {
    let mut home = support::scratch_home();
    let shot = tree_frame(
        home.path(),
        "ci.yaml",
        (114, TABLE_CURSOR_ROW),
        "jl<Settle>jjjl<Settle>jl<Settle>",
    );
    let row = |i: u32| 114 + 18 * i;

    let green = |[r, g, b]: [u8; 3]| g > r.saturating_add(30) && g > b.saturating_add(30);
    let value = (467, row(9), 250, 18);
    let comment = last_column_where(&shot, value, green).map(|x| (x + 1, row(9), 300, 18));
    let quiet = QUIET_NOTE.into_iter().max().expect("a color has channels");

    let checks = [
        ("the first document's chip", chip_at(&shot, row(0), OVERLAY)),
        (
            "the second document's chip",
            chip_at(&shot, row(11), OVERLAY),
        ),
        ("the anchor's chip", chip_at(&shot, row(1), TINT_INTERNAL)),
        ("the alias's chip", chip_at(&shot, row(6), TINT_INTERNAL)),
        (
            "the first document's open mark left of x 47",
            pixels_where(&shot, (15, row(0), 32, 18), inked) > 0,
        ),
        (
            "the base left of x 47 on row 1",
            pixels_of(&shot, (15, row(1), 32, 18), BASE) == 32 * 18,
        ),
        (
            "the merge key's value and note in the muted gray",
            muted_ink_in(&shot, (467, row(6), 250, 18)),
        ),
        ("run's string in the green", comment.is_some()),
        (
            "its comment in the quiet gray",
            comment.is_some_and(|band| {
                pixels_where(&shot, band, quiet_ink) > 0
                    && (quiet - 13..=quiet).contains(&brightest(&shot, band))
            }),
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "yaml_tree");
}

/// The data-diff fixture's csv diffs as two grids, its HEAD rows in the left
/// half and its working rows in the right, as board TableDiff draws them.
///
/// The diff stands in the pane's island, x 8 to 1359, a pixel past the pane on
/// each side. A hairline at x 683 divides it into a left half of 675 px from
/// x 8 and a right half of 676 px from x 684. From the island's top the diff
/// draws a 24 px strip, the strip's rule, a 20 px header, the header's
/// hairline, a 2 px gap, and its rows, 18 px each. The scene finds the strip's
/// rule as R, the first pixel row under the content top, y 36, where the
/// divider's color runs over a third of the pane. The hairline at x 683 cuts
/// the rule, so its longest run spans one half. The header's hairline is then
/// R + 21, and the diff's row k starts at R + 24 + 18k.
///
/// The csv pairs 22 rows. Orders 10241 to 10260 pair by key as k 0 to 19, and
/// the two orders the working side adds follow as k 20 and 21. The changed
/// cells fill boxes in both halves, two at k 3 for the qty and revenue of
/// 10244, and one each at k 7 and 11 for the region of 10248 and the rep of
/// 10252. Orders 10246 and 10256, k 5 and 15, are gone from the working side,
/// so their left halves take the removed tint and their right halves the hatch
/// of an absent row. The added orders take the reverse. The tints start right
/// of the lanes, which each half draws 3 px wide and 4 px in from its left edge
/// on a row it changes, red on the left and green on the right.
///
/// A box's top and bottom pixel rows round its corners, so two boxes that meet
/// at k 3 read there as two runs.
#[test]
fn a_csv_diffs_as_two_grids() {
    let mut home = support::scratch_home();
    let shot = {
        let mut session = spawn_settled(home.path(), "data-diff", "data/sales.csv");
        play(&mut session, "<Space>df");
        wait_for(&mut session, "the diff's changed cells", |shot| {
            pixels_of(shot, (8, 36, 1352, 828), CELL_REMOVED) > 0
        });
        session.snapshot().expect("a snapshot")
    };

    let Some(rule) =
        (36..shot.height).find(|&y| longest_run(&shot, (8, y, 1352), DIVIDER) > 1350 / 3)
    else {
        let frame = keep_frame(&shot, &mut home, "data_diff");
        panic!(
            "no pixel row under the content top runs the divider's color over a third of the \
             pane; the frame is {}",
            frame.display(),
        );
    };
    let row_top = |k: u32| rule + 24 + 18 * k;
    let (left, right) = ((8, 675), (684, 676));
    let only_in = |(x, width): (u32, u32), color: [u8; 3], rows: &[u32]| {
        let inside: usize = rows
            .iter()
            .map(|&k| pixels_of(&shot, (x, row_top(k), width, 18), color))
            .sum();
        inside > 0 && inside == pixels_of(&shot, (0, 0, shot.width, shot.height), color)
    };
    let edge_runs = |(x, width): (u32, u32), color: [u8; 3], rows: &[u32]| {
        rows.iter()
            .flat_map(|&k| [row_top(k), row_top(k) + 17])
            .map(|y| {
                fill_runs(&shot, (x, y, width), color)
                    .into_iter()
                    .map(|(start, run)| (start - x, run))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };

    let changed = [3, 7, 11];
    let boxes = edge_runs(left, CELL_REMOVED, &changed);
    let checks = [
        (
            "the strip's rule across both halves, cut at x 683",
            fill_runs(&shot, (8, rule, 1352), DIVIDER) == [(8, 675), (684, 676)],
        ),
        (
            "the header's hairline across the island at R + 21",
            longest_run(&shot, (8, rule + 21, 1352), HAIRLINE) == 1352,
        ),
        (
            "the removed cells' fill only in the left half's rows k 3, 7, and 11",
            only_in(left, CELL_REMOVED, &changed),
        ),
        (
            "the added cells' fill only in the right half's rows k 3, 7, and 11",
            only_in(right, CELL_ADDED, &changed),
        ),
        (
            "two removed boxes at k 3 and one each at k 7 and 11, each 18 px tall",
            boxes.iter().map(Vec::len).collect::<Vec<_>>() == [2, 2, 1, 1, 1, 1],
        ),
        (
            "an added box at each removed box's place in the right grid",
            edge_runs(right, CELL_ADDED, &changed) == boxes,
        ),
        (
            "the removed tint only in the left half's rows k 5 and 15",
            only_in(left, ROW_REMOVED, &[5, 15]),
        ),
        (
            "the removed tint from the lane to the divider",
            edge_runs(left, ROW_REMOVED, &[5, 15]) == vec![vec![(7, 668)]; 4],
        ),
        (
            "the added tint only in the right half's rows k 20 and 21",
            only_in(right, ROW_ADDED, &[20, 21]),
        ),
        (
            "the added tint from the lane to the island's edge",
            edge_runs(right, ROW_ADDED, &[20, 21]) == vec![vec![(7, 669)]; 4],
        ),
        (
            "a 3 px red lane at x 4 to 6 of the island on row k 3",
            bar_columns(&shot, (row_top(3), 18), DANGER) == [12, 13, 14],
        ),
        (
            "a 3 px green lane at x 4 to 6 of the right half on row k 3",
            bar_columns(&shot, (row_top(3), 18), SUCCESS) == [688, 689, 690],
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "data_diff");

    for (rect, what) in [
        ((684, row_top(5), 676, 18), "data_diff_dropped_10246"),
        ((684, row_top(15), 676, 18), "data_diff_dropped_10256"),
        ((8, row_top(20), 675, 18), "data_diff_added_10301"),
        ((8, row_top(21), 675, 18), "data_diff_added_10302"),
    ] {
        expect_hatch(&shot, &mut home, rect, (BASE, HATCH), what);
    }
}

/// The data-diff fixture's settings file diffs as its own text on two sides,
/// its rows aligned by path, as board StructDiff draws it.
///
/// The diff stands in the pane's island as the csv's does, a left half of
/// 675 px from x 8 and a right half of 676 px from x 684, parted by the
/// hairline at x 683. The scene finds the strip's rule as R, as
/// [`a_csv_diffs_as_two_grids`] finds it. Under the 1 px rule the body pads
/// its top 4 px, so the diff's row k starts at R + 5 + 18k.
///
/// The body shows 18 rows. Lines 1 to 5 are k 0 to 4, the fold over lines 6
/// to 11 is k 5, and lines 12 to 14 are k 6 to 8. The removed `modal` panel is
/// k 9 and the added `popout` panel k 10. Lines 16 to 18 are k 11 to 13 and
/// the added `space.J` key k 14. The keys' closing bracket, base line 19 and
/// working line 20, is k 15, the removed `telemetry` key k 16, and line 21
/// k 17.
///
/// A changed value fills a box under its bytes in each half, red on the left
/// and green on the right, for `line_numbers` on k 3 and the island's `radius`
/// on k 8. The comma the working `space.g` line gains takes a green box on
/// k 13, and the comma the base's closing bracket loses a red box on k 15. A
/// row that one side lacks hatches that side's half and takes the removed or
/// the added tint in the other. The fold hatches both halves past its caption,
/// which takes 60 to about 250 px into each. The tab width's `4` on k 4 inks
/// in the number color, which no text of k 0 takes. Each half draws a 1 px
/// rule 45 px in, past its line numbers.
///
/// Text ink blends with its row at its edges, so the number color reads by its
/// hue, and a box counts by the columns where any of its pixels shows.
#[test]
fn a_json_file_diffs_as_text_aligned_by_path() {
    let mut home = support::scratch_home();
    let shot = {
        let mut session = spawn_settled(home.path(), "data-diff", "config/settings.json");
        play(&mut session, "<Space>df");
        wait_for(&mut session, "the diff's changed values", |shot| {
            pixels_of(shot, (8, 36, 1352, 828), CELL_REMOVED) > 0
        });
        session.snapshot().expect("a snapshot")
    };

    let Some(rule) =
        (36..shot.height).find(|&y| longest_run(&shot, (8, y, 1352), DIVIDER) > 1350 / 3)
    else {
        let frame = keep_frame(&shot, &mut home, "structured_diff");
        panic!(
            "no pixel row under the content top runs the divider's color over a third of the \
             pane; the frame is {}",
            frame.display(),
        );
    };
    let row_top = |k: u32| rule + 5 + 18 * k;
    let (left, right) = ((8, 675), (684, 676));
    let only_in = |(x, width): (u32, u32), color: [u8; 3], rows: &[u32]| {
        let inside: usize = rows
            .iter()
            .map(|&k| pixels_of(&shot, (x, row_top(k), width, 18), color))
            .sum();
        inside > 0 && inside == pixels_of(&shot, (0, 0, shot.width, shot.height), color)
    };
    let boxes = |(x, width): (u32, u32), color: [u8; 3], rows: [u32; 3]| {
        rows.map(|k| {
            let filled = |column: u32| pixels_of(&shot, (column, row_top(k), 1, 18), color) > 0;
            (x..x + width)
                .filter(|&column| filled(column) && (column == x || !filled(column - 1)))
                .count()
        })
    };
    let orange = |[r, g, b]: [u8; 3]| r > g.saturating_add(50) && g > b.saturating_add(40);
    let number_ink = |k: u32| pixels_where(&shot, (8, row_top(k), 1352, 18), orange);
    let rule_at = |x: u32| {
        let column = |x| pixels_of(&shot, (x, row_top(1), 1, 18), DIVIDER);
        [column(x - 1), column(x), column(x + 1)] == [0, 18, 0]
    };

    let checks = [
        (
            "the removed fill only in the left half's rows k 3, 8, and 15",
            only_in(left, CELL_REMOVED, &[3, 8, 15]),
        ),
        (
            "the added fill only in the right half's rows k 3, 8, and 13",
            only_in(right, CELL_ADDED, &[3, 8, 13]),
        ),
        (
            "one removed box on each of the rows k 3, 8, and 15",
            boxes(left, CELL_REMOVED, [3, 8, 15]) == [1; 3],
        ),
        (
            "one added box on each of the rows k 3, 8, and 13",
            boxes(right, CELL_ADDED, [3, 8, 13]) == [1; 3],
        ),
        (
            "the removed tint only in the left half's rows k 9 and 16",
            only_in(left, ROW_REMOVED, &[9, 16]),
        ),
        (
            "the added tint only in the right half's rows k 10 and 14",
            only_in(right, ROW_ADDED, &[10, 14]),
        ),
        (
            "the number color's ink on row k 4 and none on row k 0",
            number_ink(4) > 0 && number_ink(0) == 0,
        ),
        (
            "a 1 px rule 45 px into each half on row k 1",
            rule_at(8 + 45) && rule_at(684 + 45),
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "structured_diff");

    for (rect, what) in [
        (
            (8 + 300, row_top(5), 675 - 300, 18),
            "structured_diff_fold_base",
        ),
        (
            (684 + 300, row_top(5), 676 - 300, 18),
            "structured_diff_fold_working",
        ),
        ((684, row_top(9), 676, 18), "structured_diff_dropped_modal"),
        ((8, row_top(10), 675, 18), "structured_diff_added_popout"),
        ((8, row_top(14), 675, 18), "structured_diff_added_space_j"),
        (
            (684, row_top(16), 676, 18),
            "structured_diff_dropped_telemetry",
        ),
    ] {
        expect_hatch(&shot, &mut home, rect, (BASE, HATCH), what);
    }
}

/// The table's status row reads its file's name, then its kind in the frame
/// label's warm color, then its facts, muted.
///
/// Past the mode chip and the Data View chip, board TableRaw's row reads the
/// stem `sales` of `sales.csv.gz` in the text color and its suffix in green,
/// then `raw csv · gzip` in #c9b383 and the facts in the muted gray.
///
/// The scene reads the status band, y 876 to 899, over cells 23 to 99, past
/// both chips and before the row's right segments. The row's small glyphs
/// blend with the band, so each color reads by its hue. Text has each channel
/// over 0xc0. Warm has red more than 40 over blue and green more than 20 over
/// blue. Muted has blue at least 16 over red, green less than 20 over red, and
/// a channel over 0x70. Each shows, and the columns of each end before those
/// of the next start.
#[test]
fn the_table_status_row_names_the_file_and_its_kind() {
    let mut home = support::scratch_home();
    let shot = sales_table_frame(home.path(), "");

    fn gap(a: u8, b: u8) -> i32 {
        i32::from(a) - i32::from(b)
    }
    let hues: [fn([u8; 3]) -> bool; 3] = [
        |[r, g, b]| r.min(g).min(b) > 0xc0,
        |[r, g, b]| gap(r, b) > 40 && gap(g, b) > 20,
        |[r, g, b]| gap(b, r) >= 16 && gap(g, r) < 20 && r.max(g).max(b) > 0x70,
    ];
    let [name, kind, facts] = hues.map(|hue| {
        (207..900)
            .filter(|&x| pixels_where(&shot, (x, 876, 1, 24), hue) > 0)
            .collect::<Vec<u32>>()
    });
    let checks = [
        ("the name in the text color", !name.is_empty()),
        ("the kind in the warm color", !kind.is_empty()),
        ("the facts muted", !facts.is_empty()),
        ("the name before the kind", name.last() < kind.first()),
        ("the kind before the facts", kind.last() < facts.first()),
    ];
    expect_checks(&shot, &mut home, &checks, "table_status_row");
}

/// A finder row of a data file ends in its `opens as` chip, on the chip's
/// tint.
///
/// The finder's list takes cells 33 to 65 from pixel row 216, and its results
/// stand 21 px apart, 20 px each. An empty query lists the fixture's eleven
/// files in path order, so `orders.json` is the tenth, in the pixel rows 405
/// to 424. Its `json` chip ends the row, inside the list's right third, the
/// cells 55 to 65 from pixel column 495. There the tint takes exactly the 16
/// pixel rows 407 to 422, 2 px inside the row's top and bottom.
#[test]
fn a_finder_row_of_a_data_file_carries_its_tag_chip() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "data-view",
        "data/sales.csv.gz",
        "<Space>p<Settle>",
    );

    let tinted: Vec<u32> = (405..425)
        .filter(|&y| pixels_of(&shot, (495, y, 99, 1), TINT_INTERNAL) > 0)
        .collect();
    if tinted != (407..423).collect::<Vec<u32>>() {
        let frame = keep_frame(&shot, &mut home, "finder_tag_chip");
        panic!(
            "the right third of the orders.json row holds the chip's tint on the pixel rows \
             {tinted:?}, not 407 to 422; the frame is {}",
            frame.display(),
        );
    }
}

/// The strip over Structured Text lights `text` in its view switch and rules
/// itself off across the pane, as the board StructText draws them.
///
/// The tab bar's band takes rows 0 and 1, so the content top is pixel row 36,
/// and the pane's left is pixel column 9. The switch's lit box stands 3 px
/// down for 16 px, the pixel rows 39 to 54. It starts past a 10 px pad,
/// `json`, an 8 px gap, `view`, and another 8 px gap. At the caption's 13.5
/// sixteenths of the 9 px cell a char, those come to 18, 54, 14, 54, and 14
/// sixteenths, so the box starts 86.6 px into the pane. It holds `text` inside
/// two 6 px pads, 76 sixteenths or 42.75 px, so it snaps to the pixel columns
/// 96 to 137. No pixel of the strip's left half takes the lit `#3e434e`
/// outside that box. Only the box's left corners round, so the reads of its
/// sides take pixel row 47, between the corners and clear of `text`, and the
/// reads of its top and bottom take pixel column 120, which `text` leaves
/// clear on those rows.
///
/// The rule takes pixel row 58, 22 px down, across the pane's 150 cells, and
/// the pixel rows 57 and 59 read the base on either side of it.
#[test]
fn structured_text_strip_lights_text_and_draws_its_rule() {
    let mut home = support::scratch_home();
    let shot = structured_frame(home.path(), "orders.json", "");
    let lit = |rect| pixels_of(&shot, rect, STRONG);

    let checks = [
        (
            "every lit pixel of the switch in the box",
            lit((96, 39, 42, 16)) > 0 && lit((96, 39, 42, 16)) == lit((9, 36, 720, 22)),
        ),
        (
            "the box's left side at pixel column 96",
            pixel(&shot, 95, 47) == BASE && pixel(&shot, 96, 47) == STRONG,
        ),
        (
            "the box's right side at pixel column 137",
            pixel(&shot, 137, 47) == STRONG && pixel(&shot, 138, 47) == BASE,
        ),
        (
            "the box's top at pixel row 39",
            pixel(&shot, 120, 38) == BASE && pixel(&shot, 120, 39) == STRONG,
        ),
        (
            "the box's bottom at pixel row 54",
            pixel(&shot, 120, 54) == STRONG && pixel(&shot, 120, 55) == BASE,
        ),
        (
            "the rule spans the pane",
            longest_run(&shot, (9, 58, 1350), DIVIDER) == 1350,
        ),
        (
            "the base on either side of the rule",
            pixels_of(&shot, (9, 57, 1350, 1), BASE) == 1350
                && pixels_of(&shot, (9, 59, 1350, 1), BASE) == 1350,
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "structured_strip");
}

/// A key and a string value of Structured Text take the board StructText's
/// token colors, each with its quotes dimmer than its word.
///
/// The first record's line, line 2, is the second text row, the pixel rows 81
/// to 98. Its text starts at pixel column 72, past the pane's 63 px gutter
/// from pixel column 9. After two blanks and `{`, the key `"order_id"` takes
/// the text columns 3 to 12. Its word takes the pixel columns 108 to 179, and
/// its quotes take 99 to 107 and 180 to 188. The value `"paid"` takes the
/// text columns 32 to 37. Its word takes 369 to 404, and its quotes take 360
/// to 368 and 405 to 413.
///
/// The words draw at the body size, so their strokes cover pixels of their
/// exact colors, `#7fb0ff` and `#8fd18a`. A thin quote covers no pixel whole,
/// so no pixel shows its exact color, and its color shows as a bound instead.
/// The quote inks its cell in its word's hue, and no pixel of it is brighter
/// in any channel than `#4d6a94` for a key or `#5f8a5c` for a string. A quote
/// in its word's color would exceed that bound at the same coverage. No pixel
/// of the key takes the string's green.
#[test]
fn structured_text_tokens_take_the_board_colors() {
    let mut home = support::scratch_home();
    let shot = structured_frame(home.path(), "orders.json", "");
    let row = |x, width| (x, 81, width, 18);
    let blue = |[r, g, b]: [u8; 3]| b > r.saturating_add(40) && r.max(g).max(b) > 0x40;
    let green = |[r, g, b]: [u8; 3]| g > r.saturating_add(20) && g > b.saturating_add(20);
    let quoted = |cells: [u32; 2], color: [u8; 3], hue: fn([u8; 3]) -> bool| {
        let bound = color.into_iter().max().expect("a color has channels");
        cells.into_iter().all(|x| {
            pixels_where(&shot, row(x, 9), hue) > 0
                && pixels_where(&shot, row(x, 9), |[r, g, b]| r.max(g).max(b) > bound) == 0
        })
    };

    let checks = [
        (
            "the key's word in the accent",
            pixels_of(&shot, row(108, 72), ACCENT) > 0,
        ),
        (
            "the key's quotes in the key quote color",
            quoted([99, 180], KEY_QUOTE, blue),
        ),
        (
            "no string green in the key",
            pixels_where(&shot, row(99, 90), |[r, g, b]| {
                g > r.saturating_add(30) && g > b.saturating_add(30)
            }) == 0,
        ),
        (
            "the string's word in the green",
            pixels_of(&shot, row(369, 36), SUCCESS) > 0,
        ),
        (
            "the string's quotes in the string quote color",
            quoted([360, 405], STRING_QUOTE, green),
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "structured_tokens");
}

/// The gutter of Structured Text ends in its rule 54 px into the pane, and
/// the text starts 63 px in, as the board StructText draws them.
///
/// The pane's left is pixel column 9, so the rule takes pixel column 63 and
/// the text starts at 72, past the 63 px gutter. The rule runs down every row
/// of text. `orders.json` holds nine lines and a final newline, so the editor
/// shows ten lines, whose rows rise 9 px under the strip to the pixel rows 63
/// to 242. The 8 px between the rule and the text, the pixel columns 64 to 71,
/// hold no ink on any of those rows. The `]` that closes the list on line 9,
/// the pixel rows 207 to 224, inks the first text column, the pixel columns 72
/// to 80.
#[test]
fn the_gutter_rule_stands_54_px_in_and_the_text_63() {
    let mut home = support::scratch_home();
    let shot = structured_frame(home.path(), "orders.json", "");
    let ink = |[r, g, b]: [u8; 3]| r.max(g).max(b) > 0x40;

    let checks = [
        (
            "the rule down the ten text rows",
            pixels_of(&shot, (63, 63, 1, 180), DIVIDER) == 180,
        ),
        (
            "the base on either side of the rule",
            pixel(&shot, 62, 90) == BASE && pixel(&shot, 64, 90) == BASE,
        ),
        (
            "no ink between the rule and the text",
            pixels_where(&shot, (64, 63, 8, 180), ink) == 0,
        ),
        (
            "the `]` in the first text column",
            pixels_where(&shot, (72, 207, 9, 18), ink) > 0,
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "structured_gutter_rule");
}

/// A container's size note stands 24 px past its line's end in the quiet
/// color, as the board StructText draws the root list's count of its objects.
///
/// The root line, line 1, is the first text row, the pixel rows 63 to 80. Its
/// text is `[` alone at pixel column 72, so the line ends at pixel column 81,
/// and the note's run starts 24 px later, 43 sixteenths of a 9 px cell, at
/// 105.2 px. No pixel from 81 to 104 holds ink, and the note's italic `a`
/// inks the 4 pixel columns from 105.
///
/// The note draws at the caption size, so its color shows in its brightest
/// pixels rather than in a count of exact ones. Those reach within 13 steps of
/// 0x6d, the brightest channel of the quiet color `#5b616d`, and none passes
/// it, so a note in a brighter or a dimmer gray fails.
#[test]
fn a_size_note_follows_its_line_in_the_quiet_color() {
    let mut home = support::scratch_home();
    let shot = structured_frame(home.path(), "orders.json", "");
    let quiet = QUIET_NOTE.into_iter().max().expect("a color has channels");

    let checks = [
        (
            "no ink between the line's end and the note",
            pixels_where(&shot, (81, 63, 24, 18), quiet_ink) == 0,
        ),
        (
            "the note's ink from pixel column 105",
            pixels_where(&shot, (105, 63, 4, 18), quiet_ink) > 0,
        ),
        (
            "the note's brightest pixel near the quiet color's",
            (quiet - 13..=quiet).contains(&brightest(&shot, (105, 63, 200, 18))),
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "structured_size_note");
}

/// A folded record draws its placeholder as a chip after its opening brace,
/// as the board StructText draws it.
///
/// `jj` puts the cursor on line 3, inside the first record, and `za` folds the
/// record onto its first line, line 2, the pixel rows 81 to 98. `k` takes the
/// cursor and its line's fill up to line 1, so the chip stands on the base.
/// The brace takes text column 2, the pixel columns 90 to 98, and the chip's
/// box starts 4 px inside the next cell, at pixel column 103. It stands 2 px
/// under the row's top for 14 px, the pixel rows 83 to 96.
///
/// The box's corners round, so the reads of its left side take pixel row 88,
/// and the reads of its top and bottom take pixel column 160, which the chip's
/// caption text leaves clear on those rows.
#[test]
fn a_folded_record_draws_its_chip() {
    let mut home = support::scratch_home();
    let shot = structured_frame(home.path(), "orders.json", "jjza<Settle>k<Settle>");

    let checks = [
        (
            "the box's left side at pixel column 103",
            pixel(&shot, 102, 88) == BASE && pixel(&shot, 103, 88) == DIVIDER,
        ),
        (
            "the box's top at pixel row 83",
            pixel(&shot, 160, 82) == BASE && pixel(&shot, 160, 83) == DIVIDER,
        ),
        (
            "the box's bottom at pixel row 96",
            pixel(&shot, 160, 96) == DIVIDER && pixel(&shot, 160, 97) == BASE,
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "structured_fold_chip");
}

/// A line with a problem stands the problem's text on the error ground, marks
/// the gutter's lane with a dot, and ends its note in a fix chip, as the board
/// StructTextErrors draws them.
///
/// `data/stoat.json` holds the board's nine problems. Line 4, the pixel rows
/// 117 to 134, ends its list in a trailing comma at text column 38, the pixel
/// columns 414 to 422. The ground `#3a1e22` fills that cell, and the columns
/// 413 and 423 and the rows 116 and 135 beside it read the base. The gutter's
/// mark lane, its first 8 px from the pane's left at pixel column 9, holds the
/// dot in `#f2777f` on that row, and none on line 2, which holds no problem.
///
/// The line ends at text column 41, pixel column 441, and its note `trailing
/// comma` starts 24 px later, so one fix chip stands past the line's end.
/// The chip's box, `#1b2a2d`, stands 2 px under the row's top for 14 px, the
/// pixel rows 119 to 132, whose top and bottom its caption label leaves clear.
#[test]
fn an_error_line_has_its_ground_dot_and_fix_chip() {
    let mut home = support::scratch_home();
    let shot = structured_frame(home.path(), "data/stoat.json", "");
    let red = |[r, g, b]: [u8; 3]| r > g.saturating_add(60) && r > b.saturating_add(60);
    let chips = fill_runs(&shot, (441, 119, 900), TINT_INTERNAL);
    let middle = chips.first().map(|&(x, width)| x + width / 2);

    let checks = [
        (
            "the comma's cell on the ground across",
            pixel(&shot, 413, 120) == BASE
                && pixel(&shot, 414, 120) == ERROR_GROUND
                && pixel(&shot, 422, 120) == ERROR_GROUND
                && pixel(&shot, 423, 120) == BASE,
        ),
        (
            "the comma's cell on the ground down",
            pixel(&shot, 418, 116) == BASE
                && pixel(&shot, 418, 117) == ERROR_GROUND
                && pixel(&shot, 418, 134) == ERROR_GROUND
                && pixel(&shot, 418, 135) == BASE,
        ),
        (
            "the dot in the mark lane",
            pixels_where(&shot, (9, 117, 8, 18), red) > 0,
        ),
        (
            "no dot on a line without a problem",
            pixels_where(&shot, (9, 81, 8, 18), red) == 0,
        ),
        ("one chip past the note", chips.len() == 1),
        (
            "the chip's box from pixel row 119 to 132",
            middle.is_some_and(|x| {
                pixel(&shot, x, 118) == BASE
                    && pixel(&shot, x, 119) == TINT_INTERNAL
                    && pixel(&shot, x, 132) == TINT_INTERNAL
                    && pixel(&shot, x, 133) == BASE
            }),
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "structured_error_line");
}

/// A line of Structured Text draws an indent guide at each two-cell step of
/// its indent, as deep as the document nests on the line, as the board
/// StructText draws them.
///
/// `data/shapes.json` ends in a list of 250 items, one a line under its
/// `samples` key, so each item nests two deep behind four blanks. The list
/// opens folded with its first three items shown, lines 6 to 8, the pixel rows
/// 153 to 206. The text starts at pixel column 72, so each item's guides stand
/// at the pixel columns 72 and 90, the text's left and two cells, 18 px, past
/// it. Each guide is one pixel wide in `#272b33`, with the base at 73 and 91.
#[test]
fn indent_guides_stand_at_two_cell_steps() {
    let mut home = support::scratch_home();
    let shot = structured_frame(home.path(), "data/shapes.json", "");
    let column = |x, color| pixels_of(&shot, (x, 153, 1, 54), color) == 54;

    let checks = [
        ("a guide at the text's left", column(72, INDENT_GUIDE)),
        ("the base past the first guide", column(73, BASE)),
        ("a guide two cells in", column(90, INDENT_GUIDE)),
        ("the base past the second guide", column(91, BASE)),
    ];
    expect_checks(&shot, &mut home, &checks, "structured_indent_guides");
}

/// The cursor line of a data file fills in the boards' blue-black, `#1c2230`,
/// from its text row's top to its bottom.
///
/// The cursor opens on `orders.json`'s first line. Its text row stands 27 px
/// under the content top at pixel row 36, so it takes the pixel rows 63 to 80.
/// At cell 80, past the line's text and its note, the fill covers the row, and
/// the pixel rows 62 and 81 read the base on either side of it.
#[test]
fn the_cursor_line_of_a_data_file_is_blue_black() {
    let mut home = support::scratch_home();
    let shot = structured_frame(home.path(), "orders.json", "");
    let (x, _, width, height) = cell_rect(80, 0, 1, 1);

    expect_region(
        &shot,
        &mut home,
        (x, 63, width, height),
        DATA_CURSOR_LINE,
        "structured_cursor_line",
    );
    let checks = [
        ("pixel row 62 reads the base", pixel(&shot, x, 62) == BASE),
        (
            "pixel row 63 reads the cursor line",
            pixel(&shot, x, 63) == DATA_CURSOR_LINE,
        ),
        (
            "pixel row 80 reads the cursor line",
            pixel(&shot, x, 80) == DATA_CURSOR_LINE,
        ),
        ("pixel row 81 reads the base", pixel(&shot, x, 81) == BASE),
    ];
    expect_checks(&shot, &mut home, &checks, "structured_cursor_line_edges");
}

/// A list of more than 200 items opens with its first three items shown and
/// the rest folded, its opening line counting its items and its closing line
/// the folded ones, as the board StructTextShapes draws them.
///
/// `data/shapes.json`'s `samples` list opens on line 5, the pixel rows 135 to
/// 152, where `"samples": [` ends at text column 14, pixel column 198. Its
/// note, which counts the 250 items and the 3 shown, starts 24 px later, at
/// pixel column 222. The three shown items take the next three rows, and the
/// fold hides the other 247, so the list's closing line, line 256, takes the
/// next row, the pixel rows 207 to 224. There `]` takes text column 2, the
/// pixel columns 90 to 98, and its note, which counts the 247 folded items,
/// starts 24 px past the line's end, at pixel column 123. Each note inks the 4
/// px from its start, and no ink stands between its line's end and its start.
#[test]
fn a_big_array_opens_folded_with_its_two_notes() {
    let mut home = support::scratch_home();
    let shot = structured_frame(home.path(), "data/shapes.json", "");
    let noted = |end: u32, y: u32| {
        pixels_where(&shot, (end, y, 24, 18), quiet_ink) == 0
            && pixels_where(&shot, (end + 24, y, 4, 18), quiet_ink) > 0
    };

    let checks = [
        (
            "the opening line's note from pixel column 222",
            noted(198, 135),
        ),
        (
            "the closing line's note from pixel column 123",
            noted(99, 207),
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "structured_big_array");
}

/// A one-line JSON file opens in View Format, laid out over 13 rows behind the
/// gutter's rule, as the board StructViewFormat draws `data/response.json`.
///
/// The pane's left is pixel column 9 and its top is pixel row 36, and the
/// strip's 27 px put the first text row at the pixel rows 63 to 80. The
/// gutter's lanes end in the rule 64 px into the pane, so the rule takes pixel
/// column 73 down all 13 rows, the pixel rows 63 to 296. The plain Structured
/// Text gutter's rule, 54 px in at pixel column 63, does not draw.
///
/// The board's text starts 73 px in, which is no cell edge, so the text starts
/// at the next one, 81 px in. The pixel columns 74 to 89 hold no ink on any of
/// the 13 rows, and the cursor's block on the `{` that opens row 1 inks the
/// pixel columns 90 to 98.
///
/// The cursor's row alone takes the data cursor line's ground, which runs from
/// the block to the pane's right edge along the row's top pixel row. The
/// strip's `view formatted` chip takes its tint from 3 px under the pane's top
/// for 16 px, the pixel rows 39 to 54. Row 14, the pixel rows 297 to 314,
/// holds no ink.
#[test]
fn view_format_lays_a_one_line_file_out_in_thirteen_rows() {
    let mut home = support::scratch_home();
    let shot = view_format_frame(home.path(), "data/response.json", 13, "");
    let tinted: Vec<u32> = (36..63)
        .filter(|&y| pixels_of(&shot, (9, y, 1350, 1), TINT_INTERNAL) > 0)
        .collect();

    let checks = [
        (
            "the rule 64 px in down the 13 rows",
            pixels_of(&shot, (73, 63, 1, 234), DIVIDER) == 234,
        ),
        (
            "no rule 54 px in",
            pixels_of(&shot, (63, 63, 1, 234), DIVIDER) == 0,
        ),
        (
            "no ink between the rule and the text",
            pixels_where(&shot, (74, 63, 16, 234), inked) == 0,
        ),
        (
            "ink in the first text column of row 1",
            pixels_where(&shot, (90, 63, 9, 18), inked) > 0,
        ),
        (
            "the cursor row's ground from its block to the pane's edge",
            pixels_of(&shot, (99, 63, 1260, 1), DATA_CURSOR_LINE) == 1260,
        ),
        (
            "no cursor row ground on rows 2 to 13",
            pixels_of(&shot, (9, 81, 1350, 216), DATA_CURSOR_LINE) == 0,
        ),
        (
            "the chip's tint on the pixel rows 39 to 54",
            tinted == (39..55).collect::<Vec<u32>>(),
        ),
        (
            "no ink on row 14",
            pixels_where(&shot, (9, 297, 1350, 18), inked) == 0,
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "view_format_layout");
}

/// `space T v` turns View Format off, so `data/response.json` shows as
/// written, one line that ends in its quiet note.
///
/// The line's 201 characters hold no space, so they wrap after the `-` of the
/// second `ERM-07`, the last place to break before the pane's right edge. The
/// line takes the first two text rows, the pixel rows 63 to 98, and the 11
/// rows the layout drew under them, the pixel rows 99 to 296, hold no ink.
///
/// The second row holds the line's last 92 characters from 81 px into the
/// pane, behind the wrap mark, so the text ends 909 px in, at pixel column
/// 918. The note stands past it in the quiet color.
#[test]
fn view_format_off_shows_one_line_and_its_note() {
    let mut home = support::scratch_home();
    let shot = view_format_frame(home.path(), "data/response.json", 13, "<Space>Tv<Settle>");

    let checks = [
        (
            "no ink on the rows the layout drew under the line",
            pixels_where(&shot, (9, 99, 1350, 198), inked) == 0,
        ),
        (
            "the quiet color past the text's end on the line's last row",
            pixels_of(&shot, (918, 81, 441, 18), QUIET_NOTE) > 0,
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "view_format_off");
}

/// A sort of `$.editor` marks the four lines it moved in the gutter's lane
/// and notes the two whose comma it changed, as the board StructStyleEdits
/// draws `data/settings.jsonc` after its sort.
///
/// The pane's left is pixel column 9 and its top is pixel row 36, and the
/// strip's 27 px put text row n at the pixel rows from 63 + 18 (n - 1). Four
/// steps down put the cursor on line 5, inside `$.editor`, so the data menu's
/// `s` sorts that object's keys. Its four entries land on lines 4 to 7, and
/// each of those rows sets the sign in `#7fb0ff` in the gutter's mark lane,
/// the first 8 px of the pane. No other row of the file's 11 sets one.
///
/// Once the git diff of the sorted buffer lands, its hunk lane takes the
/// lane's first pixel column, 9, on the same rows in the same blue, so the
/// sign counts in the 7 px after it. The sign's thin strokes cover no pixel
/// whole, so it counts by its hue, blue more than 40 over red with a channel
/// over 0x40, which neither the base nor the cursor line's fill reaches.
///
/// The text starts at pixel column 72, and the sorted lines 4 to 7 end after
/// 23, 31, 22, and 40 characters. `line_numbers` takes a comma on line 5 and
/// `wrap` gives its own up on line 7, so each of those lines ends in a quiet
/// note in `#5b616d` past its text. Lines 4 and 6 keep their commas and end in
/// no note. The plain gutter's rule stands 54 px into the pane, at pixel
/// column 63, down the 11 rows.
#[test]
fn a_sort_marks_its_moved_lines() {
    let mut home = support::scratch_home();
    let shot = structured_frame(home.path(), "data/settings.jsonc", "jjjj<Space>Ts<Settle>");
    let top = |line: u32| 63 + (line - 1) * 18;
    let blue = |[r, g, b]: [u8; 3]| b > r.saturating_add(40) && r.max(g).max(b) > 0x40;
    let signed: Vec<u32> = (1..=11)
        .filter(|&line| pixels_where(&shot, (10, top(line), 7, 18), blue) > 0)
        .collect();
    let noted: Vec<u32> = [(4, 23), (5, 31), (6, 22), (7, 40)]
        .into_iter()
        .filter(|&(line, chars)| {
            let end = 72 + chars * 9;
            pixels_of(&shot, (end, top(line), 1359 - end, 18), QUIET_NOTE) > 0
        })
        .map(|(line, _)| line)
        .collect();

    let checks = [
        ("the sign on lines 4 to 7 alone", signed == [4, 5, 6, 7]),
        ("a note past lines 5 and 7 alone", noted == [5, 7]),
        (
            "the rule 54 px in down the 11 rows",
            pixels_of(&shot, (63, 63, 1, 198), DIVIDER) == 198,
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "sort_marks");
}

/// A Format lays the board's minified object out over five lines and notes
/// the line counts on the first, as the board StructStyleEdits draws
/// `data/min.json` after its Format.
///
/// The file opens in View Format, and `space T v` shows it as written, one
/// line. The Format writes its five lines, so the text rows 1 to 5, the pixel
/// rows 63 to 152, hold ink from the text's left at pixel column 72, and row 6
/// holds none. The note of the counts, one line before and five after, stands
/// 24 px past the `{` that is line 1, in the warning color `#e8bd6a`, so the
/// pixels of row 1 past the brace's cell take that color.
#[test]
fn format_notes_the_rewrite() {
    let mut home = support::scratch_home();
    let shot = view_format_frame(
        home.path(),
        "data/min.json",
        5,
        "<Space>Tv<Settle><Space>Tf<Settle>",
    );
    let inked_rows: Vec<u32> = (1..=6)
        .filter(|&line| pixels_where(&shot, (72, 63 + (line - 1) * 18, 1287, 18), inked) > 0)
        .collect();

    let checks = [
        (
            "ink on the text rows 1 to 5 alone",
            inked_rows == [1, 2, 3, 4, 5],
        ),
        (
            "the warning color past the brace on row 1",
            pixels_of(&shot, (81, 63, 1278, 18), WARNING) > 0,
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "format_note");
}

/// A filter over Structured Text tints its query line, hides the record it
/// drops behind one hatched row, and grounds the values it tests, as the board
/// StructQueryFilter draws them.
///
/// The keys type `filter status == "paid"` on the Query Editor's one line and
/// return to the text. The file holds three records on the lines 2 to 3, 4 to
/// 5, and 6 to 8 between `[` and `]`, and the filter keeps the first and the
/// third.
///
/// One query line makes the head 58 px tall under the content top at pixel
/// row 36. The query box takes the pixel rows 36 to 61 on the query surface,
/// which also fills the 4 px the island reaches into the tab bar's band. Its
/// line takes the pixel rows 40 to 57 on the filter's tint, behind a 2 px bar
/// of the filter's color at x 9 and 10. The box's rule takes pixel row 62, the
/// strip the pixel rows 63 to 88, and the strip's rule pixel row 89, each rule
/// across the pane's 1350 px from x 9. The 4 px pad under it, the pixel rows
/// 90 to 93, holds only the base.
///
/// The text rows start at pixel row 94 with `[`, whose row the cursor line
/// fills. The first record takes the pixel rows 112 to 147 and the third the
/// pixel rows 166 to 219, and each grounds its `"paid"` on its first line, at
/// pixel rows 121 and 175. The `[` row's pixel row 103 holds none of that
/// ground. The dropped record takes one row, the pixel rows 148 to 165, under
/// the boards' hatch on either side of its label. The label's run starts 64 px
/// into the row and its ink ends left of x 400, so the gutter's 63 px from x 9
/// and the pixels from x 400 to the pane's right edge read as the hatch.
#[test]
fn a_filter_over_structured_text_reshapes_it() {
    let mut home = support::scratch_home();
    let shot = filtered_frame(home.path(), "<Space>Tqifilter status == \"paid\"<Esc><Esc>");

    expect_region(
        &shot,
        &mut home,
        (9, 36, 1350, 4),
        TABLE_QUERY,
        "filter_query_box",
    );
    expect_region(
        &shot,
        &mut home,
        (400, 40, 800, 18),
        TINT_FILTER,
        "filter_query_line",
    );
    for (rect, what) in [
        ((9, 148, 63, 18), "filter_dropped_row_gutter"),
        ((400, 148, 959, 18), "filter_dropped_row"),
    ] {
        expect_hatch(&shot, &mut home, rect, (BASE, HATCH), what);
    }

    let tested = |y| pixels_of(&shot, (9, y, 1350, 1), GROUND_TESTED);
    let checks = [
        (
            "the filter's 2 px bar",
            bar_columns(&shot, (40, 18), WARNING) == [9, 10],
        ),
        (
            "the query box's rule across the pane",
            longest_run(&shot, (9, 62, 1350), DIVIDER) == 1350,
        ),
        (
            "the strip's rule across the pane",
            longest_run(&shot, (9, 89, 1350), DIVIDER) == 1350,
        ),
        (
            "the base alone in the pad",
            pixels_of(&shot, (9, 90, 1350, 4), BASE) == 1350 * 4,
        ),
        (
            "pixel row 94 reads the cursor line",
            pixel(&shot, 700, 94) == DATA_CURSOR_LINE,
        ),
        ("no tested ground on the `[` row", tested(103) == 0),
        ("the first record's tested ground", tested(121) > 0),
        ("the third record's tested ground", tested(175) > 0),
    ];
    expect_checks(&shot, &mut home, &checks, "structured_filter");
}

/// A grouped query shows its result, boxes the edit it refuses under it, and
/// drills into the records behind a group in a pane beside it, as the board
/// JsonQueryGroup draws them.
///
/// The first keys type a `filter`, a `group` and a `sort` on the Query
/// Editor's three lines and move to the text, which is `[`, the three groups,
/// and `]`. Three query lines make the head 94 px tall under the content top
/// at pixel row 36, so each chip's 16 px box takes the pixel rows 104 to 119.
/// The tag `derived · read only` closes that row in a box 157 px wide from
/// x 1193, whose round corners take 2 px off either end of its first and last
/// pixel row.
///
/// The text rows start at pixel row 130, so the groups start at the pixel rows
/// 148, 166 and 184. The cursor stands on the first group. The note past its
/// text counts its source records in the info color, where the notes of the
/// other two are gray.
///
/// The second keys add a `set` on a fourth line, which the result refuses. The
/// head is 112 px tall then, and `]` takes the pixel rows 220 to 237. The box
/// stands 12 px under it and 8 px inside the pane, 34 px tall for its one line
/// of text.
///
/// `<Enter>` opens the first group's records in a split, from x 684, under two
/// `filter` lines that make a 76 px head with its chip boxes on the pixel rows
/// 86 to 101. The result keeps its box in the 667 px at the left, 52 px tall
/// there for two lines of text. `<Backspace>` closes the split again.
///
/// The chips and the query's tints follow the typed text, and a run lands a
/// debounce after the last edit. So each wait reads a mark that only a run
/// draws: the tag, the box, and the cyan `Backspace` at the end of the drilled
/// pane's chip row.
#[test]
fn a_grouped_query_shows_its_result_and_drills_in() {
    let mut home = support::scratch_home();
    let mut session = structured_session(home.path(), "json-query-group", "orders.json");
    let inked_in = |shot: &Snapshot, rect: PixelRect, color: [u8; 3]| {
        pixels_where(shot, rect, |pixel| near(pixel, color)) > 0
    };
    let box_rows = |shot: &Snapshot, width: u32, ground: [u8; 3]| -> Vec<u32> {
        (230..700)
            .filter(|&y| pixels_of(shot, (9, y, width, 1), ground) > 0)
            .collect()
    };

    let tag = (700, 104, 650, 16);
    play(
        &mut session,
        "<Space>Tqifilter status == \"paid\"<Enter>\
         group {customer.tier} (aggregate {orders = count this, revenue = sum total})<Enter>\
         sort {-revenue}<Esc><Tab>",
    );
    wait_for(&mut session, "the result's tag", |shot| {
        pixels_of(shot, tag, TINT_STEP) > 0
    });
    let result = session.snapshot().expect("a snapshot");

    expect_region(
        &result,
        &mut home,
        (1100, 148, 100, 18),
        DATA_CURSOR_LINE,
        "group_cursor_line",
    );
    let checks = [
        (
            "the tag's ground",
            pixels_of(&result, tag, TINT_STEP) > 16 * 90,
        ),
        (
            "the tag's box alone at the row's end",
            [104, 119].map(|y| fill_runs(&result, (700, y, 659), TINT_STEP)) == [[(1195, 153)]; 2],
        ),
        (
            "the info color on the cursor's row alone",
            [148, 166, 184].map(|y| inked_in(&result, (400, y, 959, 18), INFO))
                == [true, false, false],
        ),
        (
            "no box under the result",
            box_rows(&result, 1350, TABLE_QUERY).is_empty(),
        ),
    ];
    expect_checks(&result, &mut home, &checks, "group_result");

    play(&mut session, "<Space>Tqoset {orders = 0}<Esc><Tab>");
    wait_for_color(
        &mut session,
        (100, 256, 1000, 20),
        TABLE_QUERY,
        "the refusal's box",
    );
    let refused = session.snapshot().expect("a snapshot");

    let boxed = (17, 250, 1334, 34);
    let checks = [
        (
            "the box 12 px under the result",
            box_rows(&refused, 1350, TABLE_QUERY) == Vec::from_iter(250..284),
        ),
        (
            "the box 8 px inside the pane",
            pixels_of(&refused, (17, 256, 1334, 4), TABLE_QUERY) == 1334 * 4
                && pixels_of(&refused, (9, 256, 1350, 4), BASE) == 16 * 4,
        ),
        (
            "the refusal's code in the danger color",
            inked_in(&refused, boxed, DANGER),
        ),
        (
            "the steps' keywords in the special color",
            inked_in(&refused, boxed, SPECIAL),
        ),
    ];
    expect_checks(&refused, &mut home, &checks, "group_refusal");

    let cyan = |[r, g, b]: [u8; 3]| g > r.saturating_add(40) && b > r.saturating_add(40);
    play(&mut session, "<Enter>");
    wait_for(&mut session, "the drilled pane's way back", |shot| {
        pixels_where(shot, (684, 86, 666, 16), cyan) > 0
    });
    let drilled = session.snapshot().expect("a snapshot");

    let checks = [
        (
            "the drilled pane's two filter lines",
            pixels_of(&drilled, (1000, 40, 200, 36), TINT_FILTER) == 200 * 36,
        ),
        (
            "the box under the result at the left",
            box_rows(&drilled, 667, FADED_TABLE_QUERY) == Vec::from_iter(250..302),
        ),
    ];
    expect_checks(&drilled, &mut home, &checks, "group_drilled");

    play(&mut session, "<Backspace>");
    wait_for_color(
        &mut session,
        (800, 58, 500, 18),
        TINT_STEP,
        "the result at its full width",
    );
}

/// An `into` previews the file it would write, and `Enter` writes that file and
/// takes the `into` out of the query, as the board JsonQueryInto draws them.
///
/// The keys type a `filter`, a `select` and the `into` on the Query Editor's
/// three lines, which make the head 94 px tall under the content top at pixel
/// row 36. The `into` takes the pixel rows 76 to 93. Its chip is the last of the
/// three, in a box 157 px wide from x 405 on the pixel rows 104 to 119, whose
/// round corners take 2 px off either end of its first and last pixel row.
///
/// The preview is `[`, the 14 orders that the filter keeps, and `]`, each on a
/// row of 18 px from pixel row 130. A small green `+` marks each of those rows
/// in the gutter's first 8 px, from x 9, with its ink on the pixel columns 11
/// to 15. The status row reads `into · preview` in the green of the format word
/// before it.
///
/// `<Enter>` starts the write, and the `into` leaves the query once the write has
/// ended well. The head over the other two lines is 76 px tall, so the file's
/// own text starts at pixel row 112. One hatched row hides each run of orders
/// that the filter drops. The first run is the file's second order, on the pixel
/// rows 148 to 165.
///
/// A run lands a debounce after the last edit, so each wait reads a mark that
/// only a run draws, the `+` of the preview's last row and then the hatch. An
/// edge of a glyph can read the hatch's color by chance, so that wait reads from
/// x 1220, right of every line of the file.
#[test]
fn an_into_previews_its_file_and_enter_writes_it() {
    let mut home = support::scratch_home();
    let mut session = into_session(home.path(), "paid-gold.json");
    let green = |[r, g, b]: [u8; 3]| g > r.saturating_add(20) && g > b.saturating_add(20);
    let marked_rows = |shot: &Snapshot| -> Vec<u32> {
        (112..860)
            .step_by(18)
            .filter(|&y| pixels_where(shot, (9, y, 16, 18), green) > 0)
            .collect()
    };
    let green_words = |shot: &Snapshot| pixels_where(shot, (9, 876, 700, 24), green);

    wait_for(&mut session, "the preview's last row", |shot| {
        pixels_where(shot, (9, 400, 16, 18), inked) > 0
    });
    let preview = session.snapshot().expect("a snapshot");

    let mark_columns = (9..25).filter(|&x| pixels_where(&preview, (x, 130, 1, 288), green) > 0);
    let checks = [
        (
            "a `+` on each row of the preview alone",
            marked_rows(&preview) == Vec::from_iter((130..418).step_by(18)),
        ),
        (
            "each `+` in the gutter's first 8 px",
            mark_columns.eq(11..16),
        ),
        (
            "the `into` line's ground",
            pixels_of(&preview, (700, 76, 600, 18), TINT_SINK) == 600 * 18,
        ),
        (
            "the `into` chip's box",
            [104, 119].map(|y| fill_runs(&preview, (9, y, 1350), TINT_SINK)) == [[(407, 153)]; 2],
        ),
    ];
    expect_checks(&preview, &mut home, &checks, "into_preview");

    play(&mut session, "<Enter>");
    wait_for(&mut session, "the first dropped order's row", |shot| {
        pixels_of(shot, (1220, 148, 130, 18), HATCH) > 0
    });
    let written = session.snapshot().expect("a snapshot");

    let dropped = (400, 148, 959, 18);
    expect_hatch(&written, &mut home, dropped, (BASE, HATCH), "into_dropped");
    let checks = [
        (
            "no ground of an `into` in the head",
            pixels_of(&written, (9, 40, 1350, 80), TINT_SINK) == 0,
        ),
        (
            "no `+` on the file's rows",
            marked_rows(&written).is_empty(),
        ),
        (
            "the status row without `into · preview`",
            green_words(&written) < green_words(&preview),
        ),
    ];
    expect_checks(&written, &mut home, &checks, "into_written");
}

/// An `into` whose target exists says in a box under its preview that it needs
/// a mode, as the board JsonQueryInto draws it.
///
/// The query stands on three lines, so the 16 rows of its preview start at pixel
/// row 130, and the last one ends on pixel row 417. The box stands 12 px under
/// that row and 8 px inside the pane, 34 px tall for its one line of text.
///
/// The text draws at 12 px, where few strokes cover a pixel whole, so the scene
/// tells its colors by their hues. `needs a mode` draws in the danger color,
/// `into` and `mode` in the accent, and `replace` and `append` in the special
/// color.
#[test]
fn an_existing_target_reads_in_a_box() {
    let mut home = support::scratch_home();
    let mut session = into_session(home.path(), "orders-gold.json");
    wait_for_color(
        &mut session,
        (100, 432, 1000, 20),
        TABLE_QUERY,
        "the box of the existing target",
    );
    let shot = session.snapshot().expect("a snapshot");

    let red = |[r, g, b]: [u8; 3]| r > g.saturating_add(60) && r > b.saturating_add(60);
    let accent = |[r, _, b]: [u8; 3]| i32::from(b) - i32::from(r) > 60;
    let violet = |[r, g, b]: [u8; 3]| b > g.saturating_add(40) && r > g.saturating_add(20);
    let box_rows: Vec<u32> = (418..860)
        .filter(|&y| pixels_of(&shot, (9, y, 1350, 1), TABLE_QUERY) > 0)
        .collect();
    let boxed = (17, 430, 1334, 34);

    let checks = [
        (
            "the box 12 px under the preview",
            box_rows == Vec::from_iter(430..464),
        ),
        (
            "the box 8 px inside the pane",
            pixels_of(&shot, (17, 436, 1334, 4), TABLE_QUERY) == 1334 * 4
                && pixels_of(&shot, (9, 436, 1350, 4), BASE) == 16 * 4,
        ),
        (
            "`needs a mode` in the danger color",
            pixels_where(&shot, boxed, red) > 0,
        ),
        (
            "`into` and `mode` in the accent",
            pixels_where(&shot, boxed, accent) > 0,
        ),
        (
            "the modes in the special color",
            pixels_where(&shot, boxed, violet) > 0,
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "into_existing_target");
}

/// The Query Finder lists the saved queries in a popout over the pane, and an
/// empty query lists the last query that ran over the file, as the board
/// JsonQueryInto draws them.
///
/// The popout stands 10 px inside the pane, 1330 px wide from x 19, with its
/// top on pixel row 46. Its header is 28 px tall with a rule on its last pixel
/// row, 73, and the title at its left in the info color. A row of 24 px follows
/// for each of the fixture's four queries, with the first one selected, so the
/// popout ends on pixel row 169. No text of it stands at x 900, so the pixel
/// column there reads its fills alone.
///
/// The popout's shadow falls on the pane under it, so the ground 10 px under it
/// is darker than the ground 400 px under it. Both read from x 1220, right of
/// every line of the file.
///
/// The second keys run a `filter` and move to the text, where the query joins
/// the file's history once its run has ended. The wait for that run reads the
/// hatch of a row that hides orders. It reads from x 1220 too, since an edge of
/// a glyph can read the hatch's color by chance.
///
/// The last keys clear the query. Its one line, on the pixel rows 40 to 57,
/// lists the `filter` and its age right of the caret, and a bar takes the
/// line's first 2 px, from x 9. The line's corner reads `query history · this
/// file` from x 1168, where a query with text reads the shorter `query · Kit ·
/// raw` from x 1227. The bar and the words draw in the quiet gray.
#[test]
fn the_query_finder_and_the_history_draw_as_the_board() {
    let mut home = support::scratch_home();
    let mut session = structured_session(home.path(), "json-query-into", "orders.json");
    play(&mut session, ":query-open<Enter>");
    wait_for_color(
        &mut session,
        (400, 74, 300, 24),
        SELECT,
        "the finder's selected query",
    );
    let finder = session.snapshot().expect("a snapshot");

    let cyan = |[r, g, b]: [u8; 3]| g > r.saturating_add(40) && b > r.saturating_add(40);
    let rows_of = |color: [u8; 3]| -> Vec<u32> {
        (36..200)
            .filter(|&y| pixel(&finder, 900, y) == color)
            .collect()
    };
    let across = |y, color| fill_runs(&finder, (9, y, 1350), color) == [(19, 1330)];
    let [under, far] = [179, 569].map(|y| dominant_color(&finder, (1220, y, 90, 1)));

    let checks = [
        (
            "the popout's fill in its header and under the selected row",
            across(146, RAISED) && rows_of(RAISED) == Vec::from_iter((46..73).chain(98..170)),
        ),
        (
            "the header's rule",
            across(73, SOFT_RULE) && rows_of(SOFT_RULE) == [73],
        ),
        (
            "the selected row's band",
            across(75, SELECT) && rows_of(SELECT) == Vec::from_iter(74..98),
        ),
        (
            "the title in the info color",
            pixels_where(&finder, (19, 46, 120, 27), cyan) > 0,
        ),
        (
            "the popout's shadow",
            under.iter().zip(far).all(|(&near, far)| near < far),
        ),
    ];
    expect_checks(&finder, &mut home, &checks, "query_finder");

    play(
        &mut session,
        "<Esc><Space>Tqifilter status == \"refunded\"<Esc><Tab>",
    );
    wait_for(&mut session, "a row that hides orders", |shot| {
        pixels_of(shot, (1220, 94, 130, 500), HATCH) > 0
    });
    play(&mut session, "<Space>Tq%d");
    wait_for(&mut session, "the history's bar", |shot| {
        !bar_columns(shot, (40, 18), QUIET_NOTE).is_empty()
    });
    let history = session.snapshot().expect("a snapshot");

    let quiet = QUIET_NOTE.into_iter().max().expect("a color has channels");
    let quiet_alone = |rect| {
        pixels_where(&history, rect, quiet_ink) > 0
            && (quiet - 13..=quiet).contains(&brightest(&history, rect))
    };
    let checks = [
        (
            "the bar on the pane's first 2 px",
            bar_columns(&history, (40, 18), QUIET_NOTE) == [9, 10],
        ),
        (
            "the last query in the quiet gray",
            quiet_alone((57, 40, 360, 18)),
        ),
        (
            "the history's corner label in the quiet gray",
            quiet_alone((1160, 40, 66, 18)),
        ),
    ];
    expect_checks(&history, &mut home, &checks, "query_history");
}

/// A query that does not parse marks its token at fault and says why under its
/// chip row, over the text it leaves as it was, as the board JsonQueryErrors
/// draws them.
///
/// The keys type `filter status = "paid"` on the Query Editor's one line and
/// return to the text. The `=` is the 15th character of the line, in the 9 px
/// from x 165. The error's ground fills its cell on the pixel rows 40 to 57,
/// and the glyph leaves the first six of them bare. A wave in the danger color
/// runs along the cell's foot, with most of its ink on the pixel rows 55 to 57.
/// It is 1 px thick, so the scene tells it by its hue.
///
/// The chip row takes the pixel rows 63 to 88 behind a 2 px edge in the danger
/// color at x 9 and 10. The refusal's line follows on the pixel rows 96 to 113.
/// It opens with a dot and `parse` in the danger color from x 49 and ends in
/// the fix chip, a box 128 px wide from x 530 on the pixel rows 98 to 111.
///
/// The text starts at pixel row 126, under a row of the pane's ground. A query
/// with no message starts it at pixel row 94.
#[test]
fn a_parse_refusal_reads_under_its_token() {
    let mut home = support::scratch_home();
    let shot = errors_frame(
        home.path(),
        "<Space>Tqifilter status = \"paid\"<Esc><Esc>",
        "the refusal's fix chip",
        |shot| message_holds(shot, TINT_INTERNAL),
    );

    expect_region(
        &shot,
        &mut home,
        (165, 40, 9, 7),
        ERROR_GROUND,
        "parse_token",
    );
    expect_color_box(
        &shot,
        &mut home,
        ERROR_GROUND,
        36..126,
        (165, 40, 173, 57),
        "parse_token_ground",
    );
    expect_color_box(
        &shot,
        &mut home,
        TINT_INTERNAL,
        90..126,
        (530, 98, 657, 111),
        "parse_fix_chip",
    );

    let red = |[r, g, b]: [u8; 3]| r > g.saturating_add(40) && r > b.saturating_add(40);
    let wave = |x, width| pixels_where(&shot, (x, 55, width, 3), red);
    let danger = |x, width| pixels_of(&shot, (x, 96, width, 18), DANGER);
    let checks = [
        ("the wave under the token", wave(165, 9) > 0),
        (
            "no wave beside the token",
            wave(11, 150) == 0 && wave(180, 1179) == 0,
        ),
        (
            "the red edge of the chip row",
            bar_columns(&shot, (63, 26), DANGER) == [9, 10],
        ),
        (
            "the danger color at the line's start alone",
            danger(49, 60) > 0 && danger(109, 1250) == 0,
        ),
        (
            "the text from pixel row 126, under the base",
            text_top(&shot) == Some(126) && pixel(&shot, 700, 125) == BASE,
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "parse_refusal");
}

/// The records that a filter could not judge show among its matches on demand,
/// and the footer counts them, as the board JsonQueryErrors draws them.
///
/// The filter compares the totals with a number, and the three totals that are
/// strings stand on the lines 3, 11 and 19 of the file. With those records
/// shown, no record hides, so each of the file's 26 lines keeps its place in
/// the text from pixel row 94 on. A skipped total stands on the error's ground,
/// in the 63 px from x 801, and its line ends in a note in the danger color.
///
/// The footer closes the pane, with a rule across the pane at pixel row 829.
/// Its first line takes the pixel rows 834 to 851 and counts the skipped
/// records in the warning color. The second takes the pixel rows 852 to 869 and
/// gives the keys in the info color.
#[test]
fn skipped_records_show_with_their_footer() {
    let mut home = support::scratch_home();
    let shot = shown_skips_frame(home.path());

    expect_color_box(
        &shot,
        &mut home,
        ERROR_GROUND,
        94..274,
        (801, 130, 863, 147),
        "first_skipped_total",
    );

    let text_rows = |color| -> Vec<u32> {
        (94..562)
            .step_by(18)
            .filter(|&y| lines_inked(&shot, [y], 18, color) == [true])
            .collect()
    };
    let checks = [
        (
            "the footer's rule alone at the pane's foot",
            foot_rules(&shot) == [829],
        ),
        (
            "the skipped records' count on the first line alone",
            lines_inked(&shot, [834, 852], 18, WARNING) == [true, false],
        ),
        (
            "the keys on the second line alone",
            lines_inked(&shot, [834, 852], 18, INFO) == [false, true],
        ),
        (
            "the error's ground on the lines of the skipped totals alone",
            text_rows(ERROR_GROUND) == [130, 274, 418],
        ),
        (
            "the notes in the danger color on those lines alone",
            text_rows(DANGER) == [130, 274, 418],
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "shown_skips");
}

/// A query that keeps no record counts what each of its steps left, down to the
/// one that left none, as the board JsonQueryErrors draws it.
///
/// The keys type `filter status == "paid" | filter customer.tier == "platinum"`
/// on the Query Editor's one line and return to the text. The source and the
/// two filters take a line of 20 px each from pixel row 96. The counts end in a
/// column whose right edge is x 420, 372 px past the steps' left at x 49. The
/// last one is a zero in the danger color. It is a single glyph with thin
/// strokes, so the scene tells it by its hue.
///
/// The line under them, from pixel row 156, lists the tiers that the paid
/// orders do have, in the green of a string. The text starts at pixel row 188.
#[test]
fn no_match_counts_its_steps() {
    let mut home = support::scratch_home();
    let shot = errors_frame(
        home.path(),
        "<Space>Tqifilter status == \"paid\" | filter customer.tier == \"platinum\"<Esc><Esc>",
        "the tiers of the paid orders",
        |shot| message_holds(shot, SUCCESS),
    );

    let red = |[r, g, b]: [u8; 3]| r > g.saturating_add(40) && r > b.saturating_add(40);
    let lines = [96, 116, 136, 156];
    let checks = [
        (
            "the red zero at the end of its column on the third line alone",
            lines.map(|y| last_column_where(&shot, (9, y, 1350, 20), red))
                == [None, None, Some(418), None],
        ),
        (
            "the green values on the closing line alone",
            lines_inked(&shot, lines, 20, SUCCESS) == [false, false, false, true],
        ),
        ("the text from pixel row 188", text_top(&shot) == Some(188)),
    ];
    expect_checks(&shot, &mut home, &checks, "no_match");
}

/// A test for null counts the records that lack its path and offers the filter
/// that keeps them too, as the board JsonQueryErrors draws it.
///
/// The keys type `filter shipped_at == null` on the Query Editor's one line and
/// return to the text. Three orders have a null there, and three have no
/// `shipped_at` at all. The first line of the message, on the pixel rows 96 to
/// 113, counts the latter in the warning color. The second, on the pixel rows
/// 114 to 131, reads the filter that keeps both, its keywords in the special
/// color. It ends in the fix chip, a box 127 px wide from x 783 on the pixel
/// rows 116 to 129. The text starts at pixel row 144.
#[test]
fn a_null_test_names_what_is_missing() {
    let mut home = support::scratch_home();
    let shot = errors_frame(
        home.path(),
        "<Space>Tqifilter shipped_at == null<Esc><Esc>",
        "the message's fix chip",
        |shot| message_holds(shot, TINT_INTERNAL),
    );

    expect_color_box(
        &shot,
        &mut home,
        TINT_INTERNAL,
        90..144,
        (783, 116, 909, 129),
        "missing_fix_chip",
    );
    let checks = [
        (
            "the records without the path on the first line alone",
            lines_inked(&shot, [96, 114], 18, WARNING) == [true, false],
        ),
        (
            "the filter's keywords on the second line alone",
            lines_inked(&shot, [96, 114], 18, SPECIAL) == [false, true],
        ),
        ("the text from pixel row 144", text_top(&shot) == Some(144)),
    ];
    expect_checks(&shot, &mut home, &checks, "missing_path");
}

/// A filter over nested items keeps the orders that hold a match and marks the
/// values that matched, as the first pane of the board JsonQueryNested draws
/// them.
///
/// The keys type `filter any items (i -> i.qty >= 2)` and `sort {-total}` on
/// the Query Editor's two lines and return to the text. Of the file's 24
/// orders the filter keeps the first, on the lines 2 to 10, and the third, on
/// the lines 19 to 28, each for its lamp. The sort puts the third first, since
/// its total is larger.
///
/// Two query lines make the head 76 px tall under the content top at pixel
/// row 36. The lines take the pixel rows 40 to 57 and 58 to 75, each on its
/// step's tint. Each chip's 16 px box takes the pixel rows 86 to 101. The
/// filter's is 171 px wide from x 19 and the sort's 80 px from x 196, and the
/// round corners take 2 and 3 px off either end of their first and last pixel
/// rows.
///
/// The text rows start at pixel row 112 with `[`. The third order takes the
/// pixel rows 130 to 309 and the first the pixel rows 328 to 489. One hatched
/// row under each hides the orders that follow it in the file, with a label
/// that ends left of x 400.
///
/// A text cell is 9 px wide, the first one from x 72. A lamp's quantity is the
/// digit at column 29, from x 333, of line 24 on the pixel rows 220 to 237 and
/// of line 7 on the pixel rows 418 to 435. A match's note starts 24 px past its
/// line's end, at x 519 on line 24 and at x 510 on line 7, and its ink 1 px
/// after that. Each order's first row notes its path, `$[2]` or `$[0]`, in the
/// quiet gray, with ink up to x 151.
#[test]
fn a_filter_over_nested_items_marks_what_matched() {
    let mut home = support::scratch_home();
    let shot = nested_frame(
        home.path(),
        "<Space>Tqifilter any items (i -> i.qty >= 2)<Enter>sort {-total}<Esc><Esc>",
    );

    for (y, tint, what) in [
        (40, TINT_FILTER, "nested_filter_line"),
        (58, TINT_SORT, "nested_sort_line"),
    ] {
        expect_region(&shot, &mut home, (400, y, 800, 18), tint, what);
    }
    for (y, what) in [
        (310, "nested_orders_after_the_third"),
        (490, "nested_order_after_the_first"),
    ] {
        expect_hatch(&shot, &mut home, (400, y, 959, 18), (BASE, HATCH), what);
    }
    expect_match_marks(
        &shot,
        &mut home,
        &[((333, 220, 9, 18), 520), ((333, 418, 9, 18), 511)],
        "nested_quantities",
    );

    let box_edges = |tint| [86, 101].map(|y| fill_runs(&shot, (9, y, 1350), tint));
    let path = |y| {
        let row = (105, y, 700, 18);
        let end = last_column_where(&shot, row, quiet_ink);
        (end, pixels_where(&shot, row, warm_ink))
    };
    let checks = [
        (
            "the filter's chip",
            box_edges(TINT_FILTER) == [[(21, 167)]; 2],
        ),
        ("the sort's chip", box_edges(TINT_SORT) == [[(199, 74)]; 2]),
        (
            "the orders' quiet paths",
            [130, 328].map(path) == [(Some(151), 0); 2],
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "nested_chrome");
}

/// A filter whose path descends finds a string at any depth and marks it, as
/// the second pane of the board JsonQueryNested draws it.
///
/// The keys type `filter has **.sku "lamp"` on the Query Editor's one line and
/// return to the text. The first and the third order hold a lamp, and with no
/// sort they stand in the file's order.
///
/// One query line makes the head 58 px tall under the content top at pixel
/// row 36, so the text rows start at pixel row 94 with `[`. The first order
/// takes the pixel rows 112 to 273 and the third the pixel rows 292 to 471,
/// each with one hatched row under it for the orders that follow it in the
/// file.
///
/// A match is the whole string with its quotes, 54 px wide from x 198. It
/// takes the pixel rows 202 to 219 on line 7 and 382 to 399 on line 24. Its
/// note starts 24 px past its line's end, at x 510 on line 7 and at x 519 on
/// line 24, and its ink 1 px after that.
#[test]
fn a_descent_marks_the_string_it_found() {
    let mut home = support::scratch_home();
    let shot = nested_frame(
        home.path(),
        "<Space>Tqifilter has **.sku \"lamp\"<Esc><Esc>",
    );

    for (y, what) in [
        (274, "descent_order_after_the_first"),
        (472, "descent_orders_after_the_third"),
    ] {
        expect_hatch(&shot, &mut home, (400, y, 959, 18), (BASE, HATCH), what);
    }
    expect_match_marks(
        &shot,
        &mut home,
        &[((198, 202, 54, 18), 511), ((198, 382, 54, 18), 520)],
        "descent_strings",
    );
}

/// The lines and chips of a `group` and a `select` stand on the step purple,
/// and those of an `into` on the sink green, as the boards JsonQueryGroup and
/// JsonQueryInto draw them.
///
/// The first keys type `group {customer.tier} (aggregate {orders = count
/// this})` and `select {tier, orders}` on the Query Editor's two lines and
/// leave its insert mode. The second keys type `select {order_id, total}` and
/// `into orders_gold` the same way. An `into` a table previews, so no
/// refusal's row stands between the lines and the chips.
///
/// Two query lines make the head 76 px tall under the content top at pixel
/// row 36. The lines take the pixel rows 40 to 57 and 58 to 75, each on its
/// step's tint behind a 2 px bar of the step's color at x 9 and 10. The box's
/// rule takes pixel row 80, the chip row the pixel rows 81 to 106 with each
/// chip's 16 px box on the pixel rows 86 to 101, and the strip's rule pixel
/// row 107.
///
/// A chip's box hugs its label at the caption size. The `group`'s box is
/// 163 px wide from x 19, and the `select`'s after it 87 px from x 188. The
/// tag `derived · read only` closes the row on the same purple, in a box 157 px
/// wide from x 1193, 10 px inside the pane. The second keys start the
/// `select`'s box at x 19, and the `into`'s after it is 134 px wide from
/// x 112. The round corners take 2 px off either end of a box's first and last
/// pixel row.
///
/// The chips follow the typed text, and the tag waits for the run, which lands
/// a debounce after the last edit. So the first scene waits for purple right
/// of its chips.
#[test]
fn step_and_sink_chips_and_lines_take_their_tints() {
    let mut home = support::scratch_home();
    let head = |keys: &str, x: u32, ground: [u8; 3]| {
        let mut session = structured_session(home.path(), "data-view", "orders.json");
        play(&mut session, keys);
        wait_for(&mut session, "the chip row's last box", |shot| {
            pixels_of(shot, (x, 86, 1359 - x, 16), ground) > 0
        });
        session.snapshot().expect("a snapshot")
    };
    let grouped = head(
        "<Space>Tqigroup {customer.tier} (aggregate {orders = count this})<Enter>\
         select {tier, orders}<Esc>",
        700,
        TINT_STEP,
    );
    let written = head(
        "<Space>Tqiselect {order_id, total}<Enter>into orders_gold<Esc>",
        9,
        TINT_SINK,
    );

    for (shot, y, tint, what) in [
        (&grouped, 40, TINT_STEP, "group_query_line"),
        (&grouped, 58, TINT_STEP, "select_query_line"),
        (&written, 40, TINT_STEP, "written_select_line"),
        (&written, 58, TINT_SINK, "into_query_line"),
    ] {
        expect_region(shot, &mut home, (400, y, 800, 18), tint, what);
    }

    let box_edges = |shot: &Snapshot, tint| [86, 101].map(|y| fill_runs(shot, (9, y, 1350), tint));
    let checks = [
        (
            "the group line's 2 px bar",
            bar_columns(&grouped, (40, 18), SPECIAL) == [9, 10],
        ),
        (
            "the select line's 2 px bar",
            bar_columns(&grouped, (58, 18), SPECIAL) == [9, 10],
        ),
        (
            "the boxes of the group, the select, and the derived tag",
            box_edges(&grouped, TINT_STEP) == [[(21, 159), (190, 83), (1195, 153)]; 2],
        ),
    ];
    expect_checks(&grouped, &mut home, &checks, "grouped_chrome");

    let checks = [
        (
            "the select line's 2 px bar",
            bar_columns(&written, (40, 18), SPECIAL) == [9, 10],
        ),
        (
            "the into line's 2 px bar",
            bar_columns(&written, (58, 18), SUCCESS) == [9, 10],
        ),
        (
            "the box of the select",
            box_edges(&written, TINT_STEP) == [[(21, 83)]; 2],
        ),
        (
            "the box of the into",
            box_edges(&written, TINT_SINK) == [[(114, 130)]; 2],
        ),
    ];
    expect_checks(&written, &mut home, &checks, "written_chrome");
}

/// A `set` preview tints its query line and marks each value it would write,
/// as the board StructQueryMutate draws them.
///
/// The keys type `filter status == "paid"` and `set many:true {status =
/// "shipped"}` on the Query Editor's two lines and leave its insert mode. The
/// set writes the status of the first and the third record, so the preview
/// shows `"shipped"` in place of each `"paid"` and notes the second record as
/// not matched.
///
/// Two query lines make the head 76 px tall under the content top at pixel
/// row 36. The filter's line takes the pixel rows 40 to 57, and the set's line
/// the pixel rows 58 to 75 on the set's tint, behind a 2 px bar of the set's
/// green at x 9 and 10. The box's rule takes pixel row 80 and the strip's rule
/// pixel row 107, and past the 4 px pad under it the text rows start at pixel
/// row 112 with `[`.
///
/// The first record's `status` line takes the pixel rows 130 to 147 and the
/// third record's the pixel rows 202 to 219. Each stands its `"shipped"` on
/// the written ground and draws a green plus in its mark lane, the gutter's
/// first 8 px from x 9. The second record's lines, the pixel rows 166 to 201,
/// hold neither.
///
/// Enter writes both values as one undo step and takes the `set` out of the
/// query. The box closes on one line with its rule on pixel row 62, and no
/// written ground remains in the pane.
#[test]
fn a_set_preview_marks_its_writes() {
    let mut home = support::scratch_home();
    let (preview, applied) = set_preview_frames(
        home.path(),
        "<Space>Tqifilter status == \"paid\"<Enter>set many:true {status = \"shipped\"}<Esc>",
    );

    expect_region(
        &preview,
        &mut home,
        (500, 58, 700, 18),
        TINT_SET,
        "set_query_line",
    );

    let written = |y, rows| pixels_of(&preview, (9, y, 1350, rows), GROUND_WRITTEN);
    let plus = |y, rows| {
        pixels_where(&preview, (9, y, 8, rows), |[r, g, b]| {
            g > r.saturating_add(20) && g > b.saturating_add(20)
        })
    };
    let checks = [
        (
            "the set's 2 px bar",
            bar_columns(&preview, (58, 18), SUCCESS) == [9, 10],
        ),
        ("the first record's written ground", written(130, 18) > 0),
        ("the first record's plus", plus(130, 18) > 0),
        (
            "neither on the second record's lines",
            written(166, 36) == 0 && plus(166, 36) == 0,
        ),
        (
            "the third record's written ground and plus",
            written(202, 18) > 0 && plus(202, 18) > 0,
        ),
    ];
    expect_checks(&preview, &mut home, &checks, "set_preview");

    let checks = [
        (
            "no written ground in the pane",
            pixels_of(&applied, (9, 36, 1350, 828), GROUND_WRITTEN) == 0,
        ),
        (
            "the one-line box's rule",
            longest_run(&applied, (9, 62, 1350), DIVIDER) == 1350,
        ),
    ];
    expect_checks(&applied, &mut home, &checks, "set_applied");
}

/// An `at` shows each item it keeps under a hatched row that reads the item's
/// path and its order, as the board JsonQueryAt draws them.
///
/// The keys type `at items` and `filter sku == "lamp"` on the Query Editor's
/// two lines and return to the text. Of the file's 14 items the filter keeps
/// three, each in an order of its own.
///
/// Two query lines make the head 76 px tall under the content top at pixel
/// row 36. The chip row takes the pixel rows 81 to 106, and its first chip
/// reads `at items` in the scope's cyan. The chip's 16 px box takes the pixel
/// rows 86 to 101 and is 73 px wide from x 19, and its round corners take 2 px
/// off either end of its first and last pixel row.
///
/// The text rows start at pixel row 112 with the row over the first lamp, and
/// the lamp's line takes the pixel rows 130 to 147. The other two follow in
/// the same way from the pixel rows 148 and 184 on. A path such as
/// `$[0].items[1]` starts at x 73 in the quiet gray and ends left of x 173. Its
/// `order 10241` follows 8 px after it in the muted gray, with ink up to
/// x 262. Every lamp's line ends left of x 700.
#[test]
fn at_heads_each_item_with_its_path() {
    let mut home = support::scratch_home();
    let shot = items_frame(
        home.path(),
        "<Space>Tqiat items<Enter>filter sku == \"lamp\"<Esc><Tab>",
        "the lamp the filter finds",
        |shot| pixels_of(shot, (9, 130, 1350, 18), GROUND_TESTED) > 0,
    );

    let heads = [112, 148, 184];
    for (y, what) in heads.into_iter().zip([
        "at_row_over_the_first_lamp",
        "at_row_over_the_second_lamp",
        "at_row_over_the_third_lamp",
    ]) {
        expect_hatch(&shot, &mut home, (400, y, 900, 18), (BASE, HATCH), what);
    }

    let quiet = QUIET_NOTE.into_iter().max().expect("a color has channels");
    let path = |y| (quiet - 13..=quiet).contains(&brightest(&shot, (73, y, 100, 18)));
    let order = |y| {
        let words = (173, y, 227, 18);
        let end = last_column_where(&shot, words, quiet_ink);
        (end, muted_ink_in(&shot, words))
    };

    let hatch = |y| pixels_of(&shot, (700, y, 600, 18), HATCH);
    let box_edges = [86, 101].map(|y| fill_runs(&shot, (9, y, 1350), TINT_INTERNAL));
    let label = pixels_where(&shot, (21, 86, 69, 16), |pixel| near(pixel, INFO));
    let checks = [
        ("the paths in the quiet gray", heads.map(path) == [true; 3]),
        (
            "the orders in the muted gray",
            heads.map(order) == [(Some(262), true); 3],
        ),
        (
            "no hatch right of the lamps' lines",
            [130, 166, 202].map(hatch) == [0; 3],
        ),
        ("the scope's chip", box_edges == [[(21, 69)]; 2]),
        ("the chip's label in the scope's cyan", label > 0),
    ];
    expect_checks(&shot, &mut home, &checks, "at_items");
}

/// A `set` after an `at` says under the query what it writes and marks each
/// value at its own line, as the board JsonQueryAt draws it.
///
/// The keys add `set many:true {price = 42.0}` to the query of
/// [`at_heads_each_item_with_its_path`] and leave the Query Editor's insert
/// mode, so the preview stands over the three lamps.
///
/// Three query lines and a row under them make the head 122 px tall under the
/// content top at pixel row 36. The set's line takes the pixel rows 76 to 93
/// on the set's tint. The row under it reads `preview · 3 values in 3 orders ·
/// each written at its own line` in the set's green on the pixel rows 98 to
/// 115. Its text starts at x 49, and its ink ends at x 544. The box's rule
/// takes pixel row 126.
///
/// The text rows start at pixel row 158 with the row over the first lamp. The
/// lamps' lines take the pixel rows from 176, 212, and 248 on, and each stands
/// its price on the written ground.
#[test]
fn a_scoped_set_says_what_it_writes() {
    let mut home = support::scratch_home();
    let shot = items_frame(
        home.path(),
        "<Space>Tqiat items<Enter>filter sku == \"lamp\"<Enter>set many:true {price = 42.0}<Esc>",
        "the set's preview",
        |shot| pixels_of(shot, (9, 158, 1350, 300), GROUND_WRITTEN) > 0,
    );

    expect_region(
        &shot,
        &mut home,
        (500, 76, 700, 18),
        TINT_SET,
        "scoped_set_query_line",
    );

    let green = |[r, g, b]: [u8; 3]| g > r.saturating_add(20) && g > b.saturating_add(20);
    let written: Vec<u32> = (158..860)
        .step_by(18)
        .filter(|&y| pixels_of(&shot, (9, y, 1350, 18), GROUND_WRITTEN) > 0)
        .collect();
    let checks = [
        (
            "no green ink left of x 49",
            pixels_where(&shot, (9, 98, 40, 18), green) == 0,
        ),
        (
            "the count's green ink up to x 544",
            last_column_where(&shot, (49, 98, 1310, 18), green) == Some(544),
        ),
        (
            "the box's rule under the count",
            longest_run(&shot, (9, 126, 1350), DIVIDER) == 1350,
        ),
        (
            "the written ground on the lamps' lines alone",
            written == [176, 212, 248],
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "scoped_set");
}

/// A `flatten` shows its rows as a table in place of the text, as the board
/// JsonQueryAt draws it.
///
/// The keys type `flatten items` and a `select` of two fields of an order and
/// three of its items on the Query Editor's two lines and move to the table,
/// which has a row for each of the file's 14 items. A table has no minimap
/// beside it, so the pane takes the 1422 px from x 9.
///
/// Two query lines make the head 76 px tall under the content top at pixel
/// row 36. The table's header takes the pixel rows 116 to 137, its rule pixel
/// row 138, and each row 20 px from pixel row 139 on. The columns run from
/// x 17 to 401 with no frame around them. The two of the order end at x 227
/// and read muted in the header, and the three of the items read in the
/// accent.
///
/// The cursor's cell, the first, fills from x 17 to 101 in the selection's
/// blue, and the cursor's row fills the columns after it. The second row holds
/// the first order's lamp, its strings in green between numbers in orange.
///
/// The last row ends on pixel row 418. The line under the table takes the
/// pixel rows 429 to 446 in the muted gray, with 10 px of the base over it.
#[test]
fn a_flatten_stands_as_a_table() {
    let mut home = support::scratch_home();
    let shot = items_frame(
        home.path(),
        "<Space>Tqiflatten items<Enter>select {order_id, customer.tier, sku = items.sku, \
         qty = items.qty, price = items.price}<Esc><Tab>",
        "the table's cursor row",
        |shot| pixels_of(shot, (17, 139, 200, 20), TABLE_CURSOR_ROW) > 0,
    );

    let runs = |y, color| fill_runs(&shot, (9, y, 1422), color);
    let near_count =
        |rect: PixelRect, color: [u8; 3]| pixels_where(&shot, rect, |pixel| near(pixel, color));
    let checks = [
        (
            "the rule on pixel row 138 alone",
            [137, 138, 139].map(|y| runs(y, SOFT_RULE)) == [vec![], vec![(17, 385)], vec![]],
        ),
        (
            "the order's fields in the muted gray",
            muted_ink_in(&shot, (17, 116, 211, 22)),
        ),
        (
            "the items' fields in the accent",
            near_count((228, 116, 174, 22), ACCENT) > 0,
        ),
        (
            "the lamp's numbers in orange",
            near_count((17, 159, 85, 20), NUMBER) > 0
                && near_count((297, 159, 105, 20), NUMBER) > 0,
        ),
        (
            "the lamp's strings in green",
            near_count((102, 159, 195, 20), SUCCESS) > 0,
        ),
        ("the cursor's cell", runs(139, SELECT) == [(17, 85)]),
        (
            "the cursor's row past its cell",
            runs(139, TABLE_CURSOR_ROW) == [(102, 300)],
        ),
        (
            "no hatch beside the rows",
            pixels_of(&shot, (700, 116, 600, 300), HATCH) == 0,
        ),
        (
            "the base over the line under the table",
            pixels_of(&shot, (9, 419, 1422, 10), BASE) == 1422 * 10,
        ),
        (
            "that line in the muted gray",
            muted_ink_in(&shot, (17, 429, 900, 18)),
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "flatten_table");
}

/// A query over a large file says how far its scan is, over the matches it has
/// found so far, as the board JsonQueryLarge draws them.
///
/// The keys type `filter level == "error"` on the Query Editor's one line and
/// leave its insert mode. The fixture holds the scan at 46% of the file, past
/// the first four errors.
///
/// The chip row takes the pixel rows 63 to 92, between the rule under the query
/// and its own at pixel row 93. The scan's bar is 180 px wide from x 628 and
/// 6 px tall, on the pixel rows 75 to 80. The part that is read takes the 82 px
/// up to x 709 in the accent, and the track the rest. The row ends in `Esc`, in
/// the info color from x 1271, and `cancel`.
///
/// The text starts at pixel row 98 with a hatched row, whose green `streaming`
/// starts at x 93. The four matches take the pixel rows from 116, 152, 188, and
/// 224 on. A hatched row under each stands for the records hidden after it. No
/// line with its note reaches x 1000 there, so past it a hatch alone takes its
/// color.
///
/// The tab reads `events.ndjson` in its 126 px, the extension in the info color
/// from 59 px in. The status row reads `scanning 46%` in the accent from x 565.
#[test]
fn a_scan_draws_its_bar_and_its_matches() {
    let mut home = support::scratch_home();
    let shot = scan_frame(home.path(), "filter level == \"error\"", |shot| {
        pixels_of(shot, (1220, 100, 130, 1), HATCH) > 0
    });

    expect_hatch(
        &shot,
        &mut home,
        (9, 98, 80, 18),
        (BASE, HATCH),
        "streaming_row",
    );

    let bar = |y, color| fill_runs(&shot, (9, y, 1350), color);
    let rules: Vec<u32> = (59..98)
        .filter(|&y| longest_run(&shot, (9, y, 1350), DIVIDER) == 1350)
        .collect();
    let text_rows = |(x, width), color| -> Vec<u32> {
        (98..860)
            .step_by(18)
            .filter(|&y| pixels_of(&shot, (x, y, width, 18), color) > 0)
            .collect()
    };
    let tab = (0..shot.width)
        .find(|&x| pixel(&shot, x, 16) == TAB_WASH)
        .expect("the tab bar holds a tab");

    let checks = [
        (
            "the bar's read part, then its track",
            (bar(78, ACCENT), bar(78, BAR_TRACK)) == (vec![(629, 81)], vec![(710, 98)]),
        ),
        (
            "the bar's six pixel rows",
            [74, 75, 80, 81].map(|y| bar(y, ACCENT).len()) == [0, 1, 1, 0],
        ),
        ("the chip row between its rules", rules == [62, 93]),
        (
            "the info color on the chip row's `Esc` alone",
            rects_inked(
                &shot,
                [(9, 63, 1262, 30), (1271, 63, 23, 30), (1294, 63, 65, 30)],
                INFO,
            ) == [false, true, false],
        ),
        (
            "green ink at the first row's start alone",
            rects_inked(&shot, [(90, 98, 90, 18), (180, 98, 1179, 18)], SUCCESS) == [true, false],
        ),
        (
            "the tested ground on the matches' rows alone",
            text_rows((9, 1350), GROUND_TESTED) == [116, 152, 188, 224],
        ),
        (
            "the hatch on the first row and under each match",
            text_rows((1000, 359), HATCH) == [98, 134, 170, 206, 242],
        ),
        (
            "the info color on the tab's extension alone",
            rects_inked(&shot, [(tab, 5, 59, 22), (tab + 59, 5, 67, 22)], INFO) == [false, true],
        ),
        (
            "the accent on the status row's scan alone",
            rects_inked(&shot, [(50, 876, 510, 24), (560, 876, 110, 24)], ACCENT) == [false, true],
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "scan_bar");
}

/// A sort over a scan says that it holds the rows back, in a box over the text
/// it leaves as it was, as the board JsonQueryLarge draws it.
///
/// The keys type `filter level == "error" | sort {-ts} | take 200` on the Query
/// Editor's one line and leave its insert mode.
///
/// The box stands 12 px under the chip row's rule and 8 px inside the pane, on
/// the pixel rows 106 to 143. Its one line takes the pixel rows 116 to 133 and
/// starts with `sort holds rows` in the accent, up to x 151.
///
/// The text follows 8 px under the box, from pixel row 152 on, where the gutter's
/// rule at x 69 starts. No record hides, so no row is hatched. A hatch would
/// cross the pane, past the longest note of the file, which ends at x 1196.
#[test]
fn a_sort_over_a_scan_draws_its_box() {
    let mut home = support::scratch_home();
    let shot = scan_frame(
        home.path(),
        "filter level == \"error\" | sort {-ts} | take 200",
        |shot| pixels_of(shot, (1220, 110, 130, 1), TABLE_QUERY) > 0,
    );

    expect_color_box(
        &shot,
        &mut home,
        TABLE_QUERY,
        94..152,
        (17, 106, 1350, 143),
        "scan_box",
    );

    let around = [
        (9, 94, 1350, 12),
        (9, 106, 8, 38),
        (1351, 106, 8, 38),
        (9, 144, 1350, 8),
    ];
    let checks = [
        (
            "the box's fill over its line",
            pixels_of(&shot, (17, 112, 1334, 4), TABLE_QUERY) == 1334 * 4,
        ),
        (
            "the base around the box",
            around.map(|rect| pixels_of(&shot, rect, BASE))
                == [1350 * 12, 8 * 38, 8 * 38, 1350 * 8],
        ),
        (
            "the accent at the line's start alone",
            rects_inked(&shot, [(17, 116, 153, 18), (170, 116, 1181, 18)], ACCENT) == [true, false],
        ),
        (
            "the text from pixel row 152",
            (94..876).find(|&y| pixel(&shot, 69, y) == DIVIDER) == Some(152),
        ),
        (
            "no hatch past the text's notes",
            pixels_of(&shot, (1250, 152, 109, 700), HATCH) == 0,
        ),
    ];
    expect_checks(&shot, &mut home, &checks, "held_scan");
}

/// The Value Menu hangs its popout from the value under the cursor and stands
/// the value on the picked ground, as the board StructQueryMenu draws them.
///
/// The keys `j` and `fg` put the cursor on the `g` of `"gold"` on line 2, and
/// `space v` opens the menu on `"gold"`. The head shows the selected row's
/// Ghost Line as the query's line 1, so it is 58 px tall and the text rows
/// start at pixel row 94. Line 2, the cursor row, takes the pixel rows 112 to
/// 129. Its pixel row 121 holds the picked ground under the value, and the
/// `[` row's pixel row 103 holds none.
///
/// The popout hangs from the value's first cell, its `"` at text column 76 and
/// pixel column 756, under the cursor row. It is 430 px wide, to x 1185, and
/// 118 px tall, the pixel rows 130 to 247. That height is a 4 px pad, five
/// 22 px rows, and a 4 px pad, and the popout's shadow fades its last 4 px
/// toward the base. The selected first row's band fills the pixel rows 134 to
/// 155 across the popout, and its top pixel row crosses no glyph. The other
/// rows stand on the raised surface.
///
/// Each row's Kit starts 122 px in and ends left of x 1130, so from x 1130 to
/// 420 px into the popout the pixel rows 160 to 243 read as the raised
/// surface. On pixel row 189, through the third row's text, no run of pixels
/// off the two fills is as wide as the label column's 80 px.
#[test]
fn the_value_menu_hangs_from_its_value() {
    let mut home = support::scratch_home();
    let shot = structured_frame(home.path(), "orders.json", "jfg<Space>v<Settle>");

    expect_region(
        &shot,
        &mut home,
        (906, 134, 270, 22),
        SELECT,
        "value_menu_selected_row",
    );
    expect_region(
        &shot,
        &mut home,
        (1130, 160, 46, 84),
        RAISED,
        "value_menu_rows",
    );

    let picked = |y| pixels_of(&shot, (9, y, 1350, 1), GROUND_PICKED);
    let off_fill = longest_run_where(&shot, (756, 189, 430), |got| {
        !near(got, RAISED) && !near(got, SELECT)
    });
    let checks = [
        (
            "the band from the value's first cell, 430 px wide",
            fill_runs(&shot, (740, 134, 460), SELECT) == [(756, 430)],
        ),
        (
            "the popout's top under the cursor row",
            pixel(&shot, 1150, 129) == DATA_CURSOR_LINE && pixel(&shot, 1150, 130) == RAISED,
        ),
        ("no off-fill run as wide as the label column", off_fill < 80),
        ("no picked ground on the `[` row", picked(103) == 0),
        ("the picked ground under the value", picked(121) > 0),
    ];
    expect_checks(&shot, &mut home, &checks, "value_menu");
}

/// The conflict view paints as the MergeGrid on the Ermine palette.
///
/// The fixture pauses a merge with one conflict in `file.txt`. The tab bar's
/// band takes rows 0 and 1, and the minimap band takes the window's last seven
/// columns before its margin, past a gap column. So the view spans 150 cells,
/// with sides of 48 cells at x 1 and 103 and the merged column of 54 cells at
/// x 49. The column header is row 2 and the File Header row 3, the File Header
/// on the head color across all three columns. `1 shared header` is row 4, and
/// the chunk's first row is row 5, where each column takes its side's tint.
/// The ours bar sits 7/16 into its column and is 6/16 wide, so at 9-pixel
/// cells it snaps to pixel columns 4 to 6 of the column's first cell, the
/// board's `margin-left: 4px; width: 3px`.
///
/// The File Header's tag and counts end before cell 49, its path starts past
/// cell 50, and its place starts past cell 140, so the checked spans of row 3
/// read the head color. The chunk's chip ends 12/16 before the merged column's
/// right edge at cell 103, and its box reaches back past cell 91. The check
/// reads the 10 cells from cell 91, which the box covers but for a pixel row at
/// its top and its bottom, so they read the chip's fill.
#[test]
fn the_conflict_view_paints_the_merge_grid() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "conflict",
        "file.txt",
        "<C-;>Conflict<Enter><Settle>",
    );

    for (col, row, want, what) in [
        (5, 5, TINT_OURS, "ours_conflict_row"),
        (55, 5, TINT_CONFLICT, "merged_conflict_row"),
        (113, 5, TINT_THEIRS, "theirs_conflict_row"),
        (55, 2, MERGED_HEAD, "merged_header"),
        (5, 3, MERGED_HEAD, "ours_file_header"),
        (55, 3, MERGED_HEAD, "merged_file_header"),
        (113, 3, MERGED_HEAD, "theirs_file_header"),
        (5, 4, BASE, "context_row"),
    ] {
        expect_region(&shot, &mut home, cell_rect(col, row, 20, 1), want, what);
    }
    let (x, y, _, height) = cell_rect(1, 5, 1, 1);
    expect_region(&shot, &mut home, (x + 4, y, 3, height), SUCCESS, "ours_bar");
    expect_region(
        &shot,
        &mut home,
        cell_rect(103 - 12, 5, 10, 1),
        CHIP_CONFLICT,
        "conflict_chip",
    );
}

/// The conflict view's strip follows the merged column and marks the open
/// chunk's lines in the conflict pink, with no added or removed mark, as the
/// MergeKindsView board draws the strip.
///
/// The merged file's open chunk holds its marker block on display rows 1 to 5.
/// The strip's lines start at row 2's top at a 3 px pitch, so the block's
/// marks take full pixel rows 3 and 4 below that top through rows 15 and 16.
/// Each marker line's text is narrower than the 12 px a mark takes at least,
/// so each mark is 12 px wide. It starts at a fractional x, so it covers 11
/// pixels whole. The viewport band covers the whole file, so a mark reads
/// [`BAND_MARK_CONFLICT`]. No pixel of the band reads an added or a removed
/// mark, bare or under the viewport band.
#[test]
fn the_conflict_view_s_strip_marks_the_open_conflict() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "conflict",
        "file.txt",
        "<C-;>Conflict<Enter><Settle>",
    );
    let (x, y, width, height) = cell_rect(152, 2, 7, 2);

    let runs: Vec<(u32, u32)> = (y..y + height)
        .map(|row| {
            (
                row - y,
                longest_run(&shot, (x, row, width), BAND_MARK_CONFLICT),
            )
        })
        .filter(|&(_, run)| run > 0)
        .collect();
    let marked: Vec<u32> = runs
        .iter()
        .filter(|&&(_, run)| run >= 11)
        .map(|&(row, _)| row)
        .collect();
    let other_marks = (y..y + height)
        .flat_map(|row| (x..x + width).map(move |col| (col, row)))
        .map(|(col, row)| pixel(&shot, col, row))
        .filter(|&color| {
            [SUCCESS, BAND_MARK_ADDED, DANGER, BAND_MARK_REMOVED]
                .into_iter()
                .any(|mark| {
                    color
                        .into_iter()
                        .zip(mark)
                        .all(|(got, want)| got.abs_diff(want) <= 6)
                })
        })
        .count();
    let want: &[u32] = &[3, 4, 6, 7, 9, 10, 12, 13, 15, 16];
    if (marked.as_slice(), other_marks) == (want, 0) {
        return;
    }

    let frame = keep_frame(&shot, &mut home, "conflict_strip_marks");
    panic!(
        "the strip's pixel rows with 11 px of {} read {marked:?}, not {want:?}, from the runs \
         {runs:?}, with {other_marks} pixels of an added or a removed mark; the frame is {}",
        hex(BAND_MARK_CONFLICT),
        frame.display(),
    );
}

/// The tab bar ends in the conflict chip while the conflict view is focused.
///
/// The chip reads `merge theirs U+00B7 1 conflict left U+00B7 1 of 1 files`
/// at the Caption scale with 8 px of pad at each side. That is 40 cells that
/// end one cell before the bar's right edge, so cells 121 to 133 of the bar's
/// row lie inside it on its fill. The row draws [`TAB_BAR_PAD`] px down in its
/// band, so the check reads it there.
#[test]
fn the_tab_bar_ends_in_the_conflict_chip() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "conflict",
        "file.txt",
        "<C-;>Conflict<Enter><Settle>",
    );

    let (x, y, width, height) = cell_rect(121, 0, 12, 1);
    expect_region(
        &shot,
        &mut home,
        (x, y + TAB_BAR_PAD, width, height),
        CHIP_CONFLICT,
        "conflict_chip",
    );
}

/// During a merge a changes view's tab bar holds the merge badge left of its
/// layout chips.
///
/// The badge reads `merge theirs U+00B7 1 conflict U+00B7 1 file` at the
/// Caption scale with 8 px of pad at each side. That is 31 cells, which end a
/// blank cell before the 17 cells of the layout chips at the bar's end, so the
/// badge takes cells 111 to 141, and cells 113 to 124 lie inside it on its
/// fill. The row draws [`TAB_BAR_PAD`] px down in its band, so the check reads
/// it there.
#[test]
fn the_changes_view_s_tab_bar_names_the_merge() {
    let mut home = support::scratch_home();
    let shot = settled_frame(home.path(), "conflict", "file.txt", "<Space>dc<Settle>");

    let (x, y, width, height) = cell_rect(113, 0, 12, 1);
    expect_region(
        &shot,
        &mut home,
        (x, y + TAB_BAR_PAD, width, height),
        CHIP_CONFLICT,
        "merge_badge",
    );
}

/// The git status modal names the merge in progress in its banner and leads
/// its sections with the conflicted file.
///
/// A listed file opens the largest box, 156 columns by 46 rows from column 2
/// and row 2. Beside a stack at Preview Scale its list's cells span columns 3
/// to 62. Row 3 is the header. Rows 5 to 7 are the banner, whose bar is the
/// first pixel column of column 3 and whose rule is row 7's last pixel row.
/// Row 8 heads the conflicted section with its band under a gap that shows the
/// list's Island. Columns 22 to 29 lie between the count, which ends in column
/// 20, and the keys, which start in column 49. Row 9 holds its file, whose bar
/// sits 4 px into column 3. Row 46 is the key line, which spans the box.
#[test]
fn the_git_status_modal_names_the_merge_in_its_banner() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "conflict",
        "file.txt",
        ":git status<Enter><Settle>",
    );

    expect_region(
        &shot,
        &mut home,
        cell_rect(22, 8, 8, 1),
        TINT_CONFLICT,
        "conflicted_head_band",
    );
    let (x, y, width, _) = cell_rect(22, 8, 8, 1);
    expect_region(
        &shot,
        &mut home,
        (x, y + 1, width, 2),
        BASE,
        "conflicted_head_gap",
    );
    expect_region(
        &shot,
        &mut home,
        cell_rect(34, 5, 10, 3),
        TINT_MERGE,
        "banner_rows",
    );
    let (x, y, width, _) = cell_rect(34, 7, 10, 1);
    expect_region(
        &shot,
        &mut home,
        (x, y + 17, width, 1),
        RAISED,
        "banner_rule",
    );
    let (x, y, _, height) = cell_rect(3, 5, 1, 3);
    expect_region(&shot, &mut home, (x, y, 1, height), CONFLICT, "banner_bar");
    let (x, y, _, height) = cell_rect(3, 9, 1, 1);
    expect_region(
        &shot,
        &mut home,
        (x + 4, y, 3, height),
        DANGER,
        "conflicted_bar",
    );
    expect_key_line(&shot, &mut home, 46, (3, 157), 840, "status_key_line");
}

/// The git status modal colors each file's bar by its section, the staged
/// file's in success and the unstaged file's in danger, and its list and patch
/// stand on two Islands.
///
/// The largest box has its header on row 3. With no banner, row 5 heads the
/// staged section over its file on row 6, and row 7 heads the unstaged
/// section over its file on row 8. Beside a stack at Preview Scale the list
/// ends before column 63, the separator column, and the patch starts at
/// column 64. Row 40 is blank in both, and on its middle pixel row the two
/// Islands stand 8 px apart.
#[test]
fn the_git_status_modal_bars_each_file_in_its_section_color() {
    let mut home = support::scratch_home();
    let shot = settled_frame(
        home.path(),
        "basic-diff",
        "unstaged.txt",
        ":git status<Enter><Settle>",
    );

    for (row, want, what) in [(6, SUCCESS, "staged_bar"), (8, DANGER, "unstaged_bar")] {
        let (x, y, _, height) = cell_rect(3, row, 1, 1);
        expect_region(&shot, &mut home, (x + 4, y, 3, height), want, what);
    }
    expect_islands_apart(&shot, &mut home, 63, 40, "status_islands");
}

/// The Blame Column draws its surface 158 px wide from the pane's left edge
/// and each run's 2 px bar in the color of its commit's age, as the BlameView
/// board draws them. A divider takes the top pixel row of each run's first
/// line past the file's first line.
///
/// The cursor rests on the uncommitted line 34, so no commit is selected. File
/// line n shows on row n + 1, and the pane starts at x 9. The bar takes x 9
/// and 10, the surface x 11 to 166, and the editor surface shows from x 167.
/// Lines 2, 5, 15, and 27 belong to the four commits from the oldest, and line
/// 34 is uncommitted. Line 4 starts the second commit's run on row 5.
#[test]
fn the_blame_column_draws_its_surface_and_each_run_in_its_age_color() {
    let mut home = support::scratch_home();
    let shot = blamed_frame(home.path(), "34G<Settle>");

    let runs = [
        (3, BLAME_AGE_1),
        (6, BLAME_AGE_2),
        (16, ACCENT),
        (28, BLAME_AGE_4),
        (35, MUTED),
    ];
    let (_, y, _, _) = cell_rect(0, 5, 1, 1);
    let found = (
        runs.map(|(row, color)| column_bars(&shot, row, color)),
        runs.map(|(row, _)| surface_color(&shot, row)),
        column_bars(&shot, 3, BLAME_SURFACE),
        pixel(&shot, 167, y + 9),
        [y - 1, y, y + 1].map(|y| pixel(&shot, 13, y)),
    );

    let want = (
        runs.map(|_| vec![9, 10]),
        runs.map(|_| BLAME_SURFACE),
        (11..=166).collect::<Vec<u32>>(),
        BASE,
        [BLAME_SURFACE, DIVIDER, BLAME_SURFACE],
    );
    if found != want {
        let frame = keep_frame(&shot, &mut home, "blame_column");
        panic!(
            "the bars, the surfaces, row 3's surface columns, the pixel past the surface, and \
             the divider's three pixels read {found:?}, not {want:?}; the frame is {}",
            frame.display(),
        );
    }
}

/// Every run of the cursor's commit draws the selected surface, as the
/// BlameView board tints both runs of its cursor's commit.
///
/// The cursor rests on line 18, in the second run of the third commit. That
/// commit holds lines 14 to 16 and 18 to 20, which show on rows 15 to 17 and
/// 19 to 21. Rows 14, 18, and 22 show lines of the first commit.
#[test]
fn the_cursor_commit_tints_every_run_of_it() {
    let mut home = support::scratch_home();
    let shot = blamed_frame(home.path(), "18G<Settle>");

    let found: Vec<[u8; 3]> = (14..=22).map(|row| surface_color(&shot, row)).collect();
    let (plain, tint) = (BLAME_SURFACE, BLAME_SELECTED);
    if found != [plain, tint, tint, tint, plain, tint, tint, tint, plain] {
        let frame = keep_frame(&shot, &mut home, "blame_selection");
        let colors = found.iter().map(|&color| hex(color)).collect::<Vec<_>>();
        panic!(
            "rows 14 to 22 of the column read {colors:?}; the frame is {}",
            frame.display(),
        );
    }
}

/// A blame checkout draws its banner under the tab bar until the return, as
/// the BlameCheckout board draws it.
///
/// The scene checks out the third commit from line 18, and the confirm stashes
/// the uncommitted line. The banner's band takes rows 2 and 3, pixel rows 36
/// to 71. Its box draws 2 px down and stands 4 px outside row 2, so it fills
/// pixel rows 34 to 59, with the ground on pixel rows 33 and 62. The island
/// under the banner reaches 4 px into row 3, so its base surface starts at
/// pixel row 68. Pixel column 720 lies clear of the banner's texts.
#[test]
fn a_blame_checkout_draws_its_banner_under_the_tab_bar() {
    let mut home = support::scratch_home();
    let shot = checked_out_frame(home.path());

    let found = [33, 47, 62, 70].map(|y| pixel(&shot, 720, y));
    if found != [GROUND, TINT_WARNING, GROUND, BASE] {
        let frame = keep_frame(&shot, &mut home, "checkout_banner");
        panic!(
            "pixel column 720 reads {:?} at pixel rows 33, 47, 62, and 70, not the ground, the \
             banner's tint, the ground, and the island's base; the frame is {}",
            found.map(hex),
            frame.display(),
        );
    }
}

/// The frame the `fixture` scene with `file` open settles on after `keys` play.
///
/// The session ends before this returns, so the child is gone before its
/// scratch home is.
fn settled_frame(home: &Path, fixture: &str, file: &str, keys: &str) -> Snapshot {
    let mut session = spawn_settled(home, fixture, file);
    play(&mut session, keys);
    session.snapshot().expect("a snapshot")
}

/// The frame the basic-diff scene settles on after `keys` run a line in its Run
/// pane, once `landed` holds of it, where `what` shows.
///
/// The line prints and ends on its shell's own time, so the scene waits for
/// `what` as [`wait_for`] does. The session ends before this returns, as in
/// [`settled_frame`].
fn run_pane_frame(
    home: &Path,
    keys: &str,
    what: &str,
    landed: impl Fn(&Snapshot) -> bool,
) -> Snapshot {
    let mut session = spawn_settled(home, "basic-diff", "unstaged.txt");
    play(&mut session, keys);
    wait_for(&mut session, what, landed);
    session.snapshot().expect("a snapshot")
}

/// The frame the `data-view` scene settles on with `data/sales.csv.gz` open as
/// its table grid, once the grid's rows land and `keys` play, as
/// [`table_frame`] gives it.
fn sales_table_frame(home: &Path, keys: &str) -> Snapshot {
    table_frame(home, "data-view", "data/sales.csv.gz", keys)
}

/// The frame the `fixture` scene settles on with `file` open as its table grid
/// under a one-line query, once the grid's rows land and `keys` play.
///
/// A table's rows land from a run that can end after the first frame settles,
/// so the scene waits for the cursor's fill on the first body row, y 114 to
/// 131. The session ends before this returns, as in [`settled_frame`].
fn table_frame(home: &Path, fixture: &str, file: &str, keys: &str) -> Snapshot {
    let mut session = spawn_settled(home, fixture, file);
    wait_for_color(
        &mut session,
        (15, 114, 1410, 18),
        TABLE_CURSOR_ROW,
        "the table's cursor row",
    );
    play(&mut session, keys);
    session.snapshot().expect("a snapshot")
}

/// The frame the `data-view` scene settles on with the tree of `file` open
/// under a one-line query, once the tree's rows land and `keys` play.
///
/// `:table` opens the tree, whose rows land from a run as a table's do, so
/// the scene waits for `fill` on the tree's first row, the 18 pixel rows from
/// `first`, where the cursor opens. The cursor's row takes the cursor's fill,
/// or [`SELECT`] when a Path Column reads it, as one does each field of a RON
/// struct. The session ends before this returns, as in [`settled_frame`].
fn tree_frame(home: &Path, file: &str, (first, fill): (u32, [u8; 3]), keys: &str) -> Snapshot {
    let mut session = spawn_settled(home, "data-view", file);
    play(&mut session, ":table<Enter>");
    wait_for_color(
        &mut session,
        (15, first, 1410, 18),
        fill,
        "the tree's first row",
    );
    play(&mut session, keys);
    session.snapshot().expect("a snapshot")
}

/// The frame the `data-view` scene settles on with `file` open as Structured
/// Text, once its parse lands and `keys` play.
///
/// [`structured_session`] waits for the parse. The session ends before this
/// returns, as in [`settled_frame`].
fn structured_frame(home: &Path, file: &str, keys: &str) -> Snapshot {
    let mut session = structured_session(home, "data-view", file);
    play(&mut session, keys);
    session.snapshot().expect("a snapshot")
}

/// The frame the `data-view` scene settles on with `orders.json` open as
/// Structured Text, once `keys` type a filter that drops a record and the
/// filter's run lands.
///
/// The run lands a debounce after the last edit, which can be after the frame
/// settles. Every line of the file ends left of pixel column 1150, and the
/// dropped record's row draws the boards' hatch across the pane, so the scene
/// waits for a hatch pixel from that column on the text rows. The session
/// ends before this returns, as in [`settled_frame`].
fn filtered_frame(home: &Path, keys: &str) -> Snapshot {
    let mut session = structured_session(home, "data-view", "orders.json");
    play(&mut session, keys);
    wait_for(&mut session, "the dropped record's row", |shot| {
        pixels_of(shot, (1150, 94, 200, 300), HATCH) > 0
    });
    session.snapshot().expect("a snapshot")
}

/// The frame the `json-query-nested` scene settles on with `orders.json` open
/// as Structured Text, once `keys` type a filter that finds a value and the
/// filter's run lands.
///
/// The run lands a debounce after the last edit, which can be after the frame
/// settles. The filter stands each value it finds on the tested ground, so the
/// scene waits for a pixel of that ground on the text rows. The session ends
/// before this returns, as in [`settled_frame`].
fn nested_frame(home: &Path, keys: &str) -> Snapshot {
    let mut session = structured_session(home, "json-query-nested", "orders.json");
    play(&mut session, keys);
    wait_for(&mut session, "the value the filter finds", |shot| {
        pixels_of(shot, (9, 94, 1350, 500), GROUND_TESTED) > 0
    });
    session.snapshot().expect("a snapshot")
}

/// The frame the `json-query-at` scene settles on with `orders.json` open as
/// Structured Text, once `keys` type a query over the orders' items and
/// `landed` holds of the frame, where `what` shows.
///
/// The query's run lands a debounce after the last edit, which can be after
/// the frame settles, so `landed` asks for a mark that the run alone draws. The
/// session ends before this returns, as in [`settled_frame`].
fn items_frame(
    home: &Path,
    keys: &str,
    what: &str,
    landed: impl Fn(&Snapshot) -> bool,
) -> Snapshot {
    let mut session = structured_session(home, "json-query-at", "orders.json");
    play(&mut session, keys);
    wait_for(&mut session, what, landed);
    session.snapshot().expect("a snapshot")
}

/// The frames the `data-view` scene settles on with `orders.json` open as
/// Structured Text, once `keys` type a query that ends in a `set` and its
/// preview lands, and then once `Enter` applies the preview.
///
/// Each run lands a debounce after the query's last edit, which can be after
/// the frame settles. The preview stands each value it writes on the written
/// ground, so the scene waits for a pixel of that ground on the text rows.
/// The apply takes the `set` out of the query, and the next run draws no
/// written ground, so the scene then waits for none to remain there. The
/// session ends before this returns, as in [`settled_frame`].
fn set_preview_frames(home: &Path, keys: &str) -> (Snapshot, Snapshot) {
    let written = |shot: &Snapshot| pixels_of(shot, (9, 94, 1350, 300), GROUND_WRITTEN);
    let mut session = structured_session(home, "data-view", "orders.json");
    play(&mut session, keys);
    wait_for(&mut session, "the set's preview", |shot| written(shot) > 0);
    let preview = session.snapshot().expect("a snapshot");

    play(&mut session, "<Enter>");
    wait_for(&mut session, "the applied writes", |shot| {
        written(shot) == 0
    });
    (preview, session.snapshot().expect("a snapshot"))
}

/// A session of the `json-query-into` scene with `orders.json` open as
/// Structured Text, once a query of the paid orders of gold customers into the
/// file `target` stands on the Query Editor's three lines.
///
/// The query's run lands a debounce after the last edit, which can be after
/// the frame settles, so a scene waits for a mark that the run alone draws.
fn into_session(home: &Path, target: &str) -> HeadlessSession {
    let mut session = structured_session(home, "json-query-into", "orders.json");
    let keys = format!(
        "<Space>Tqifilter status == \"paid\" && customer.tier == \"gold\"<Enter>\
         select {{order_id, total}}<Enter>\
         into \"{target}\"<Esc>"
    );
    play(&mut session, &keys);
    session
}

/// The frame the `json-query-errors` scene settles on with `orders.json` open
/// as Structured Text, once `keys` type a query and return to the text and
/// `landed` holds of the frame, where `what` shows.
///
/// The query's run lands a debounce after the last edit, which can be after
/// the frame settles, so `landed` asks for a mark that the run alone draws. The
/// session ends before this returns, as in [`settled_frame`].
fn errors_frame(
    home: &Path,
    keys: &str,
    what: &str,
    landed: impl Fn(&Snapshot) -> bool,
) -> Snapshot {
    let mut session = structured_session(home, "json-query-errors", "orders.json");
    play(&mut session, keys);
    wait_for(&mut session, what, landed);
    session.snapshot().expect("a snapshot")
}

/// The frame the `json-query-large` scene settles on with `events.ndjson` open
/// as Structured Text, once `query` is typed and `landed` holds of the frame.
///
/// The Query Editor opens on a blank query, which runs too, and its scan draws
/// the same bar. So `landed` asks for a mark under the chip row that the typed
/// query's run alone draws. The mark stands past x 1196, where the longest note
/// of the file ends, since the edge of a letter can hold any color between its
/// ink and its ground.
///
/// The one `<Esc>` leaves the insert mode, and a second would stop the scan. The
/// session ends before this returns, as in [`settled_frame`].
fn scan_frame(home: &Path, query: &str, landed: impl Fn(&Snapshot) -> bool) -> Snapshot {
    let mut session = spawn_settled(home, "json-query-large", "events.ndjson");
    play(&mut session, &format!("<Space>Tqi{query}<Esc>"));
    wait_for(&mut session, "the scan of the typed query", landed);
    session.snapshot().expect("a snapshot")
}

/// The frame the `json-query-errors` scene settles on with `orders.json` open
/// as Structured Text, once a filter of the totals over 50 has run and
/// `space T k` shows the records it skipped.
///
/// The chord finds no skipped record before the run has ended. The footer that
/// counts them stands from then on, so the scene waits for its rule and plays
/// the chord after it. Nothing else in the text stands on the error's ground, so
/// the scene then waits for a pixel of that ground on the text rows. The session
/// ends before this returns, as in [`settled_frame`].
fn shown_skips_frame(home: &Path) -> Snapshot {
    let mut session = structured_session(home, "json-query-errors", "orders.json");
    play(&mut session, "<Space>Tqifilter total > 50<Esc><Esc>");
    wait_for(&mut session, "the footer's rule", |shot| {
        !foot_rules(shot).is_empty()
    });

    play(&mut session, "<Space>Tk");
    wait_for(&mut session, "a skipped total", |shot| {
        pixels_of(shot, (9, 94, 1350, 700), ERROR_GROUND) > 0
    });
    session.snapshot().expect("a snapshot")
}

/// The pixel rows from 700 to 879 of `shot`, the foot of its lone pane, that a
/// rule takes across the pane.
fn foot_rules(shot: &Snapshot) -> Vec<u32> {
    (700..880)
        .filter(|&y| longest_run(shot, (9, y, 1350), DIVIDER) == 1350)
        .collect()
}

/// The pixel row that the text starts on in `shot`, a frame of a file's text
/// under a one-line query, or `None` while the query has the keys.
///
/// The cursor stands on the text's first row, and its fill shows while the text
/// has the keys. A message between the chip row and the text moves that row
/// down. No message reaches x 1000, so past it the fill stands alone.
///
/// A text that holds the result of an earlier run fades under a query that does
/// not parse. That moves the fill by 3 a channel at most, which [`near`] allows.
fn text_top(shot: &Snapshot) -> Option<u32> {
    (90..860).find(|&y| longest_run(shot, (1000, y, 300), DATA_CURSOR_LINE) == 300)
}

/// Whether the message between the chip row and the text of `shot`, a frame that
/// [`text_top`] reads, holds a pixel of exactly `color`.
///
/// The answer is `false` while the query has the keys, so a script that ends by
/// returning them to the text has been read to its end once it is `true`.
fn message_holds(shot: &Snapshot, color: [u8; 3]) -> bool {
    text_top(shot).is_some_and(|top| pixels_of(shot, (9, 90, 1350, top - 90), color) > 0)
}

/// Whether each of the lines of `shot` that start at the pixel rows `tops`, each
/// `height` px tall, holds ink of `color` in the lone pane's 1350 px.
fn lines_inked<const N: usize>(
    shot: &Snapshot,
    tops: [u32; N],
    height: u32,
    color: [u8; 3],
) -> [bool; N] {
    tops.map(|y| pixels_where(shot, (9, y, 1350, height), |pixel| near(pixel, color)) > 0)
}

/// Whether each of `rects` in `shot` holds ink of `color`.
fn rects_inked<const N: usize>(
    shot: &Snapshot,
    rects: [PixelRect; N],
    color: [u8; 3],
) -> [bool; N] {
    rects.map(|rect| pixels_where(shot, rect, |pixel| near(pixel, color)) > 0)
}

/// A session of the `fixture` scene with `file` open as Structured Text, once
/// its parse lands.
///
/// The parse lands off the main thread, so the first frame can settle before
/// the text takes its colors and notes. The root's size note lands with them,
/// 24 px past the root line's one character, from pixel column 105 of the
/// first text row, the pixel rows 63 to 80, so the session waits for its ink
/// there.
fn structured_session(home: &Path, fixture: &str, file: &str) -> HeadlessSession {
    let mut session = spawn_settled(home, fixture, file);
    wait_for(&mut session, "the root's size note", |shot| {
        pixels_where(shot, (105, 63, 400, 18), quiet_ink) > 0
    });
    session
}

/// The frame the `data-view` scene settles on with the one-line `file` open in
/// View Format, once its layout over `rows` rows lands and `keys` play.
///
/// The layout lands off the main thread, so the first frame can settle on the
/// line as written. The layout's last row opens with the `}` that closes the
/// line, in the pixel columns 90 to 98, so the scene waits for its ink there.
/// The first text row takes the pixel rows 63 to 80, and each row after it
/// 18 px more. The session ends before this returns, as in
/// [`settled_frame`].
fn view_format_frame(home: &Path, file: &str, rows: u32, keys: &str) -> Snapshot {
    let mut session = spawn_settled(home, "data-view", file);
    let last = 63 + (rows - 1) * 18;
    wait_for(&mut session, "the layout's last row", |shot| {
        pixels_where(shot, (90, last, 9, 18), inked) > 0
    });
    play(&mut session, keys);
    session.snapshot().expect("a snapshot")
}

/// Whether `pixel` reads as a quiet note's ink in a data file's text rows.
///
/// A note draws in a gray at the caption size, where few strokes cover a
/// pixel whole. Its ink is any gray brighter than the fills those rows hold,
/// such as the cursor line, the indent guides, and the chips.
fn quiet_ink([r, g, b]: [u8; 3]) -> bool {
    let (high, low) = (r.max(g).max(b), r.min(g).min(b));
    high > 70 && high - low < 24
}

/// Whether `pixel` reads as a match's note, the filter's amber, in a data
/// file's text rows.
///
/// A number in the text is as warm, so this tells a note only past the text of
/// its line.
fn warm_ink([r, _, b]: [u8; 3]) -> bool {
    i32::from(r) - i32::from(b) > 60
}

/// Whether `rect` of `shot` holds ink of [`MUTED`] and no pixel brighter.
///
/// A run at the caption size covers few pixels whole, so its ink is any gray
/// brighter than the brightest channel of [`QUIET_NOTE`], which a quiet run
/// never passes. No pixel passes the brightest channel of [`MUTED`], so a run
/// in the text color fails.
fn muted_ink_in(shot: &Snapshot, rect: PixelRect) -> bool {
    let [quiet, muted] =
        [QUIET_NOTE, MUTED].map(|color| color.into_iter().max().expect("a color has channels"));
    let gray = |[r, g, b]: [u8; 3]| {
        let (high, low) = (r.max(g).max(b), r.min(g).min(b));
        high > quiet && high - low < 24
    };
    pixels_where(shot, rect, gray) > 0 && brightest(shot, rect) <= muted
}

/// Whether the pixel tree row from pixel row `top` of `shot` carries a chip
/// of `tint` in its path column, x 31 to 280.
///
/// A chip is a box 14 px tall, 2 px under its row's top, so `tint` fills
/// exactly the pixel rows from `top + 2` to `top + 15`. The narrowest box,
/// the `doc` chip's, keeps 278 pixels of its tint around its word, so a chip
/// shows at least 250 of them.
fn chip_at(shot: &Snapshot, top: u32, tint: [u8; 3]) -> bool {
    let rows: Vec<u32> = (top..top + 18)
        .filter(|&y| pixels_of(shot, (31, y, 250, 1), tint) > 0)
        .collect();
    rows == (top + 2..top + 16).collect::<Vec<u32>>()
        && pixels_of(shot, (31, top + 2, 250, 14), tint) >= 250
}

/// Whether `pixel` is inked in a data file's text rows, by a glyph or the
/// cursor's block, rather than a fill.
///
/// Every fill those rows hold, such as the base, the cursor line, the gutter's
/// rule, and the indent guides, keeps each channel at or under 0x40.
fn inked([r, g, b]: [u8; 3]) -> bool {
    r.max(g).max(b) > 0x40
}

/// The frame the blame scene settles on with its Blame Column on, once the
/// blame lands and `keys` play.
///
/// The session ends before this returns, as in [`settled_frame`].
fn blamed_frame(home: &Path, keys: &str) -> Snapshot {
    let mut session = spawn_settled(home, "blame", "src/chrome.rs");
    play(&mut session, "<Space>ha");
    wait_for_blame(&mut session);
    play(&mut session, keys);
    session.snapshot().expect("a snapshot")
}

/// The frame the blame scene settles on once the checkout of the third commit
/// from line 18 lands, past the confirm that stashes the uncommitted line.
///
/// The confirm opens once a read of the tree lands, so the `<Enter>` waits for
/// the plate's ground on the confirm's title row. The session ends before this returns,
/// as in [`settled_frame`].
fn checked_out_frame(home: &Path) -> Snapshot {
    let mut session = spawn_settled(home, "blame", "src/chrome.rs");
    play(&mut session, "<Space>ha");
    wait_for_blame(&mut session);

    play(&mut session, "18Gc");
    let title_row = cell_rect(95, 22, 10, 1);
    wait_for_color(&mut session, title_row, GROUND, "the checkout confirm");
    play(&mut session, "<Enter>");
    wait_for_color(
        &mut session,
        (720, 47, 1, 1),
        TINT_WARNING,
        "the checkout banner",
    );
    session.snapshot().expect("a snapshot")
}

/// A session of the `fixture` scene with `file` open, once its first frame
/// settles.
///
/// The basic-diff scene also waits for its file's diff, which lands after the
/// first frame. Under load, a settle sometimes ends before the diff lands, and
/// the frame then shows no gutter lanes and no file counts in the status row.
fn spawn_settled(home: &Path, fixture: &str, file: &str) -> HeadlessSession {
    let mut session = spawn_scene(ermine_scene(fixture, file, home));
    if fixture == "basic-diff" {
        wait_for_diff(&mut session);
    }
    session
}

/// A session of the `rust-lsp` scene, once its rust-analyzer has loaded the
/// crate.
///
/// The progress of the load moves the status row until the load ends, so the
/// first frame settles no sooner. That wait has the time of a start and of a
/// load, since a busy machine can hold the server back for longer than a stoat
/// takes to start.
fn spawn_loaded(home: &Path) -> HeadlessSession {
    let scene = ermine_scene("rust-lsp", "src/main.rs", home);
    spawn_within(scene, support::STARTUP_TIMEOUT + LSP_DEADLINE)
}

/// Wait until the basic-diff scene's modified row, row 5, shows its hunk lane
/// in the accent, and then until the frame settles.
fn wait_for_diff(session: &mut HeadlessSession) {
    let (x, y, _, height) = cell_rect(1, 5, 1, 1);
    let deadline = Instant::now() + support::STARTUP_TIMEOUT;
    while dominant_color(&session.snapshot().expect("a snapshot"), (x, y, 3, height)) != ACCENT {
        assert!(
            Instant::now() < deadline,
            "the basic-diff scene's diff did not land"
        );
        play(session, "<Wait:100>");
    }

    session
        .wait_settled(support::SETTLE, support::STARTUP_TIMEOUT)
        .expect("the frame with the diff settles");
}

/// Wait until the blame scene's row 3 draws the selected surface, and then
/// until the frame settles.
///
/// Row 3 shows line 2, a line of the commit of the cursor's line 1. The column
/// draws its plain surface until the blame lands, so only the selection marks
/// the landed blame.
fn wait_for_blame(session: &mut HeadlessSession) {
    let deadline = Instant::now() + support::STARTUP_TIMEOUT;
    while surface_color(&session.snapshot().expect("a snapshot"), 3) != BLAME_SELECTED {
        assert!(
            Instant::now() < deadline,
            "the blame scene's blame did not land"
        );
        play(session, "<Wait:100>");
    }

    session
        .wait_settled(support::SETTLE, support::STARTUP_TIMEOUT)
        .expect("the frame with the blame settles");
}

/// Wait until most pixels of `rect` read `color`, where `what` shows, and then
/// until the frame settles.
fn wait_for_color(session: &mut HeadlessSession, rect: PixelRect, color: [u8; 3], what: &str) {
    let deadline = Instant::now() + support::STARTUP_TIMEOUT;
    while dominant_color(&session.snapshot().expect("a snapshot"), rect) != color {
        assert!(Instant::now() < deadline, "{what} did not show");
        play(session, "<Wait:100>");
    }

    session
        .wait_settled(support::SETTLE, support::STARTUP_TIMEOUT)
        .expect("the frame settles");
}

/// Wait until `landed` holds of the frame, where `what` shows, and then until
/// the frame settles.
///
/// A command prints and ends when its shell gets to it, and the frame can be
/// quiet for long before that. A `<Settle>` alone can end before a slow shell
/// has started, so a scene that checks what a command shows waits for it with
/// this or with [`wait_for_color`].
fn wait_for(session: &mut HeadlessSession, what: &str, landed: impl Fn(&Snapshot) -> bool) {
    let deadline = Instant::now() + support::STARTUP_TIMEOUT;
    while !landed(&session.snapshot().expect("a snapshot")) {
        assert!(Instant::now() < deadline, "{what} did not show");
        play(session, "<Wait:100>");
    }

    session
        .wait_settled(support::SETTLE, support::STARTUP_TIMEOUT)
        .expect("the frame settles");
}

/// A session of `scene`, once its first frame settles.
fn spawn_scene(scene: Scene) -> HeadlessSession {
    spawn_within(scene, support::STARTUP_TIMEOUT)
}

/// A session of `scene`, once its first frame settles, which it must do before
/// `timeout` has passed.
fn spawn_within(scene: Scene, timeout: Duration) -> HeadlessSession {
    let mut session = HeadlessSession::spawn(scene).unwrap_or_else(|error| {
        panic!(
            "{error}. With no wgpu adapter, enter the devshell with `nix develop`, which \
             registers lavapipe"
        )
    });

    session
        .wait_settled(support::SETTLE, timeout)
        .expect("the first frame settles; a stoat built without its fixture feature exits at once");
    session
}

/// Play the key script `keys` into `session`.
fn play(session: &mut HeadlessSession, keys: &str) {
    session
        .type_keys(&script::parse(keys).expect("a key script"))
        .expect("the keys play");
}

/// The `fixture` scene with `file` open on the `ermine_night` theme, at
/// [`COLS`] by [`ROWS`] cells and [`FONT_SIZE`] on the software adapter, with
/// config, data, and state under `home`.
///
/// The scene names its theme rather than taking the embedded config's default,
/// so the checks keep their palette when the default changes. A fixture opens
/// no file of its own, so the scene names one.
fn ermine_scene(fixture: &str, file: &str, home: &Path) -> Scene {
    let mut config = config::embedded_default();
    config.theme = "ermine_night".to_owned();

    Scene {
        program: support::stoat_binary().to_string_lossy().into_owned(),
        args: ["--fixture", fixture, file].map(String::from).to_vec(),
        working_directory: Some(home.to_owned()),
        stoat_dir: None,
        window_socket_dir: None,
        cols: COLS,
        rows: ROWS,
        font_size: FONT_SIZE,
        terminal_font_size: config.terminal_font_size,
        scale_factor: 1.0,
        theme: config.resolve_theme(),
        theme_name: config.theme,
        font_family: config.font_family,
        ligatures: config.ligatures,
        cursor_animation: config.cursor_animation,
        software: true,
        extra_env: support::scratch_env(home),
    }
}

/// The [`ermine_scene`] of `fixture` and `file`, with `<home>/bin` first on its
/// child's `PATH`, so a program that [`fake_program`] writes there stands in
/// for the real one in the Cmds the scene runs.
fn ermine_scene_with_bin(fixture: &str, file: &str, home: &Path) -> Scene {
    Scene {
        stoat_dir: Some(home.join("bin")),
        ..ermine_scene(fixture, file, home)
    }
}

/// Write the shell script `script` to `<home>/bin/<name>` as an executable.
// The fake program is this test's own disk state, set up before the child runs.
#[allow(clippy::disallowed_methods)]
fn fake_program(home: &Path, name: &str, script: &str) {
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).expect("the scene's bin directory");
    let path = bin.join(name);
    std::fs::write(&path, script).expect("the fake program");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .expect("an executable fake program");
}

/// The pixels that `cols` by `rows` cells cover, from the cell at `col` and
/// `row`.
fn cell_rect(col: u16, row: u16, cols: u16, rows: u16) -> PixelRect {
    let [width, height] = render::cell_size(FONT_SIZE, 1.0).map(|side| side as u32);
    (
        u32::from(col) * width,
        u32::from(row) * height,
        u32::from(cols) * width,
        u32::from(rows) * height,
    )
}

/// Panics unless the dominant color of `rect` in `shot` is `want`.
///
/// A miss saves the frame as `<what>.png` in `home` and keeps `home` past the
/// test, so the frame the panic names is there to open.
fn expect_region(shot: &Snapshot, home: &mut TempDir, rect: PixelRect, want: [u8; 3], what: &str) {
    let found = dominant_color(shot, rect);
    if found == want {
        return;
    }

    let frame = keep_frame(shot, home, what);
    panic!(
        "{what}: most pixels of {rect:?} are {}, not {}; the frame is {}",
        hex(found),
        hex(want),
        frame.display(),
    );
}

/// Panics unless every check of `checks` holds, naming each one that fails.
///
/// A miss saves the frame as [`expect_region`] does.
fn expect_checks(shot: &Snapshot, home: &mut TempDir, checks: &[(&str, bool)], what: &str) {
    let failed: Vec<&str> = checks
        .iter()
        .filter(|(_, held)| !held)
        .map(|(check, _)| *check)
        .collect();
    if failed.is_empty() {
        return;
    }

    let frame = keep_frame(shot, home, what);
    panic!(
        "{what}: these checks fail: {failed:?}; the frame is {}",
        frame.display(),
    );
}

/// Panics unless cell row `row` holds a plate's key line on the ground, with
/// the plate ending 10 px into the row under it.
///
/// Across the cells `cols`, from their first cell to the cell before their
/// last, no pixel row from 2 px above the row to 6 px into it takes the
/// hairline, where the cell look rules its footer off. At the line's middle
/// pixel row, `blank_x` reads the ground behind the line. Under it the pixel
/// 1 px above the plate's bottom edge reads the ground, and the pixel at the
/// edge does not. A miss saves the frame as [`expect_region`] does.
fn expect_key_line(
    shot: &Snapshot,
    home: &mut TempDir,
    row: u16,
    cols: (u16, u16),
    blank_x: u32,
    what: &str,
) {
    let (left, top, _, height) = cell_rect(cols.0, row, 1, 1);
    let (right, _, _, _) = cell_rect(cols.1, row, 1, 1);
    let ruled: Vec<u32> = (top - 2..top + 6)
        .filter(|&y| (left..right).any(|x| pixel(shot, x, y) == HAIRLINE))
        .collect();
    let bottom = top + height + 10;
    let reads = [
        pixel(shot, blank_x, top + height / 2),
        pixel(shot, blank_x, bottom - 1),
        pixel(shot, blank_x, bottom),
    ];
    if ruled.is_empty() && reads[0] == GROUND && reads[1] == GROUND && reads[2] != GROUND {
        return;
    }

    let frame = keep_frame(shot, home, what);
    panic!(
        "{what}: the hairline takes the pixel rows {ruled:?}, and column {blank_x} reads {} \
         in the line, {} above the plate's bottom edge, and {} at it; the frame is {}",
        hex(reads[0]),
        hex(reads[1]),
        hex(reads[2]),
        frame.display(),
    );
}

/// Panics unless the pixels of `color` in the pixel rows `rows` fill a box
/// that spans exactly `want`, the inclusive `(left, top, right, bottom)`.
///
/// Every pixel of the color in those rows counts, so a second element in it
/// widens the box and fails. A miss saves the frame as [`expect_region`] does.
fn expect_color_box(
    shot: &Snapshot,
    home: &mut TempDir,
    color: [u8; 3],
    rows: Range<u32>,
    want: (u32, u32, u32, u32),
    what: &str,
) {
    let found = rows
        .flat_map(|y| (0..shot.width).map(move |x| (x, y)))
        .filter(|&(x, y)| pixel(shot, x, y) == color)
        .fold(None, |found: Option<(u32, u32, u32, u32)>, (x, y)| {
            Some(match found {
                None => (x, y, x, y),
                Some((left, top, right, bottom)) => {
                    (left.min(x), top.min(y), right.max(x), bottom.max(y))
                },
            })
        });
    if found == Some(want) {
        return;
    }

    let frame = keep_frame(shot, home, what);
    panic!(
        "{what}: the pixels of {} span {found:?}, not {want:?}; the frame is {}",
        hex(color),
        frame.display(),
    );
}

/// Panics unless the status row leads with the Data View chip, its words in
/// the info color on its tint.
///
/// The status row is row 49, and its elements draw 3 px above it, so the
/// chip's panel, 1 px inside the row's top and bottom, takes the pixel rows
/// 880 to 895. Its box starts on cell 6, the next whole cell past the mode
/// chip, and the 19 chars of ` data view · table ` take 17 cells there at the
/// caption size, 153 px. The 129 px label and its 6 px pads make a 141 px
/// panel, centered in the pixel columns 60 to 200. More than half of the
/// panel's 2256 pixels take the tint. The words draw at the caption size,
/// where few pixels take the info color whole, so the check reads their hue.
/// A miss saves the frame as [`expect_region`] does.
fn expect_data_view_chip(shot: &Snapshot, home: &mut TempDir, what: &str) {
    fn gap(a: u8, b: u8) -> i32 {
        i32::from(a) - i32::from(b)
    }
    let info = |[r, g, b]: [u8; 3]| gap(g, r) > 40 && gap(b, r) > 40;
    let chip = (60, 880, 141, 16);
    let (tint, ink) = (
        pixels_of(shot, chip, TINT_INTERNAL),
        pixels_where(shot, chip, info),
    );
    if tint > 141 * 16 / 2 && ink > 0 {
        return;
    }

    let frame = keep_frame(shot, home, what);
    panic!(
        "{what}: the status row's chip panel reads {tint} tint pixels and {ink} info pixels; want \
         more than 1128 tint pixels under an info label; the frame is {}",
        frame.display(),
    );
}

/// Panics unless two Islands stand 8 px apart across the separator column
/// `separator`, on the middle pixel row of cell row `row`.
///
/// The left Island reaches the separator's first pixel, the next 8 px read the
/// ground, and the right Island starts at the next column's first pixel. Each
/// of the ten pixels is read alone, so a gap one pixel off fails. A miss saves
/// the frame as [`expect_region`] does.
fn expect_islands_apart(shot: &Snapshot, home: &mut TempDir, separator: u16, row: u16, what: &str) {
    let (x, y, _, height) = cell_rect(separator, row, 1, 1);
    let y = y + height / 2;
    let found: Vec<[u8; 3]> = (x..x + 10).map(|x| pixel(shot, x, y)).collect();
    let mut want = vec![BASE];
    want.extend([GROUND; 8]);
    want.push(BASE);
    if found == want {
        return;
    }

    let frame = keep_frame(shot, home, what);
    panic!(
        "{what}: the pixels from ({x}, {y}) read {:?}, not the base, 8 px of the ground, and \
         the base; the frame is {}",
        found.iter().map(|&color| hex(color)).collect::<Vec<_>>(),
        frame.display(),
    );
}

/// Panics unless `rect` of `shot` reads as the boards' hatch, the `ground` of
/// `colors` under 1 px lines of its `lines` every 7 px at 135 degrees.
///
/// The lines are placed by the screen pixel, so the check takes their phase
/// from the first line pixel. It then wants exactly the pixels on that phase's
/// diagonals in `lines` and every other pixel in `ground`. A miss saves the
/// frame as [`expect_region`] does.
fn expect_hatch(
    shot: &Snapshot,
    home: &mut TempDir,
    rect: PixelRect,
    (ground, lines): ([u8; 3], [u8; 3]),
    what: &str,
) {
    let (x, y, width, height) = rect;
    let at = |px: u32, py: u32| {
        let i = ((py * shot.width + px) * 4) as usize;
        [shot.rgba[i], shot.rgba[i + 1], shot.rgba[i + 2]]
    };
    let mut phase = None;
    'find: for py in y..y + height {
        for px in x..x + width {
            if at(px, py) == lines {
                phase = Some((px + py) % 7);
                break 'find;
            }
        }
    }
    let hatched = phase.is_some_and(|phase| {
        (y..y + height).all(|py| {
            (x..x + width).all(|px| {
                let want = match (px + py) % 7 == phase {
                    true => lines,
                    false => ground,
                };
                at(px, py) == want
            })
        })
    });
    if hatched {
        return;
    }

    let frame = keep_frame(shot, home, what);
    panic!(
        "{what}: {rect:?} is not {} under lines of {} every 7 px; the frame is {}",
        hex(ground),
        hex(lines),
        frame.display(),
    );
}

/// Panics unless the text rows of `shot`, a [`nested_frame`], mark exactly
/// `matches`, top to bottom. Each is the box of a value the filter found and
/// the pixel column where the ink of its line's note starts.
///
/// [`GROUND_TESTED`] fills a value's box but for the one pixel at each corner,
/// which shows the base, and stands on no other pixel row. A note draws in the
/// filter's amber on its value's row. No other row holds ink that warm from
/// pixel column 504 on, where the file's longest line ends. A miss saves the
/// frame as [`expect_region`] does.
fn expect_match_marks(
    shot: &Snapshot,
    home: &mut TempDir,
    matches: &[(PixelRect, u32)],
    what: &str,
) {
    let grounds: Vec<(u32, u32, u32)> = (94..594)
        .filter_map(|y| {
            let tested = |x: &u32| pixel(shot, *x, y) == GROUND_TESTED;
            Some((y, (9..1359).find(tested)?, (9..1359).rev().find(tested)?))
        })
        .collect();
    let rounded: Vec<(u32, u32, u32)> = matches
        .iter()
        .flat_map(|&((x, y, width, height), _)| {
            (0..height).map(move |row| {
                let inset = u32::from(row == 0 || row == height - 1);
                (y + row, x + inset, x + width - 1 - inset)
            })
        })
        .collect();

    let on_the_base = |&((x, y, width, height), _): &(PixelRect, u32)| {
        let (right, bottom) = (x + width - 1, y + height - 1);
        [(x, y), (right, y), (x, bottom), (right, bottom)]
            .into_iter()
            .all(|(x, y)| pixel(shot, x, y) == BASE)
    };

    let notes: Vec<(u32, u32)> = (94..594)
        .step_by(18)
        .filter_map(|y| {
            let start = (504..1359).find(|&x| pixels_where(shot, (x, y, 1, 18), warm_ink) > 0)?;
            Some((y, start))
        })
        .collect();
    let noted: Vec<(u32, u32)> = matches
        .iter()
        .map(|&((_, y, _, _), start)| (y, start))
        .collect();

    let checks = [
        ("the tested grounds", grounds == rounded),
        (
            "the base at the grounds' corners",
            matches.iter().all(on_the_base),
        ),
        ("the amber notes", notes == noted),
    ];
    expect_checks(shot, home, &checks, what);
}

/// Panics unless each of the single band's seven columns, 152 to 158, reads
/// as the editor surface from row 2 under the tab bar's band to row 47 above
/// the status band, and a diff strip draws its text on row 2.
///
/// The strip's runs, its marks, and its viewport band cover few of a column's
/// pixels, so each column reads as the surface that a text strip sits on. A
/// short file's diff strip rows fill row 2 and draw their text in the strip's
/// gray, as [`strip_text_pixels`] counts it. A miss saves the frame as
/// [`expect_region`] does.
fn expect_strip_band(shot: &Snapshot, home: &mut TempDir, what: &str) {
    for col in 152..=158 {
        expect_region(shot, home, cell_rect(col, 2, 1, 46), BASE, what);
    }

    let text = strip_text_pixels(shot, cell_rect(152, 2, 7, 1));
    if text > 0 {
        return;
    }

    let frame = keep_frame(shot, home, what);
    panic!(
        "{what}: the band's first row holds no pixel of the strip's gray text; the frame is {}",
        frame.display(),
    );
}

/// Panics unless the dominant colors of `row`'s cells, merged into runs of one
/// color, read `want` from left to right.
///
/// A miss saves the frame as [`expect_region`] does.
fn expect_row_runs(shot: &Snapshot, home: &mut TempDir, row: u16, want: &[[u8; 3]], what: &str) {
    let mut runs: Vec<[u8; 3]> = Vec::new();
    for col in 0..COLS {
        let color = dominant_color(shot, cell_rect(col, row, 1, 1));
        if runs.last() != Some(&color) {
            runs.push(color);
        }
    }
    if runs == want {
        return;
    }

    let frame = keep_frame(shot, home, what);
    let colors = |colors: &[[u8; 3]]| colors.iter().map(|&color| hex(color)).collect::<Vec<_>>();
    panic!(
        "{what}: row {row} reads {:?}, not {:?}; the frame is {}",
        colors(&runs),
        colors(want),
        frame.display(),
    );
}

/// Save `shot` as `<what>.png` in `home` and keep `home` past the test, so the
/// frame a failure names is there to open.
fn keep_frame(shot: &Snapshot, home: &mut TempDir, what: &str) -> PathBuf {
    let frame = home.path().join(format!("{what}.png"));
    support::save(shot, &frame);
    home.disable_cleanup(true);
    frame
}

/// The `(col, row)` of every cell whose dominant color in `shot` is `color`,
/// row by row.
fn cells_of(shot: &Snapshot, color: [u8; 3]) -> Vec<(u16, u16)> {
    (0..ROWS)
        .flat_map(|row| (0..COLS).map(move |col| (col, row)))
        .filter(|&(col, row)| dominant_color(shot, cell_rect(col, row, 1, 1)) == color)
        .collect()
}

/// The pixel columns of `shot` that `color` fills over the whole band of rows
/// from `y`, left to right.
fn bar_columns(shot: &Snapshot, (y, height): (u32, u32), color: [u8; 3]) -> Vec<u32> {
    (0..shot.width)
        .filter(|&x| {
            (y..y + height).all(|row| {
                let at = ((row * shot.width + x) * 4) as usize;
                shot.rgba[at..at + 3] == color
            })
        })
        .collect()
}

/// The pixel columns of the Blame Column's 18 cells from column 1 that `color`
/// fills over the whole band of `row`, left to right.
fn column_bars(shot: &Snapshot, row: u16, color: [u8; 3]) -> Vec<u32> {
    let (x, y, width, height) = cell_rect(1, row, 18, 1);
    bar_columns(shot, (y, height), color)
        .into_iter()
        .filter(|column| (x..x + width).contains(column))
        .collect()
}

/// The dominant color of the Blame Column's surface on `row`, right of the
/// run's bar and under a divider.
///
/// A label's glyphs cover less of the row than the surface under them does.
fn surface_color(shot: &Snapshot, row: u16) -> [u8; 3] {
    let (_, y, _, height) = cell_rect(1, row, 1, 1);
    dominant_color(shot, (11, y + 1, 156, height - 1))
}

/// How many pixels of `rect` in `shot` are exactly `color`.
fn pixels_of(shot: &Snapshot, (x, y, width, height): PixelRect, color: [u8; 3]) -> usize {
    (y..y + height)
        .flat_map(|row| {
            let start = ((row * shot.width + x) * 4) as usize;
            let end = start + (width * 4) as usize;
            shot.rgba[start..end].as_chunks::<4>().0
        })
        .filter(|pixel| pixel[..3] == color)
        .count()
}

/// The largest channel of any pixel in `rect` of `shot`.
fn brightest(shot: &Snapshot, (x, y, width, height): PixelRect) -> u8 {
    (y..y + height)
        .flat_map(|row| {
            let start = ((row * shot.width + x) * 4) as usize;
            let end = start + (width * 4) as usize;
            shot.rgba[start..end]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|pixel| pixel[0].max(pixel[1]).max(pixel[2]))
        })
        .max()
        .expect("the rectangle holds pixels")
}

/// The count of pixels of `rect` in `shot` whose `[red, green, blue]` passes
/// `pred`.
fn pixels_where(
    shot: &Snapshot,
    (x, y, width, height): PixelRect,
    pred: impl Fn([u8; 3]) -> bool,
) -> usize {
    (y..y + height)
        .flat_map(|row| {
            let start = ((row * shot.width + x) * 4) as usize;
            let end = start + (width * 4) as usize;
            shot.rgba[start..end]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|pixel| [pixel[0], pixel[1], pixel[2]])
        })
        .filter(|&rgb| pred(rgb))
        .count()
}

/// The rightmost pixel column of `rect` in `shot` that holds a pixel whose
/// `[red, green, blue]` passes `pred`, or `None` when no pixel does.
fn last_column_where(
    shot: &Snapshot,
    (x, y, width, height): PixelRect,
    pred: impl Fn([u8; 3]) -> bool,
) -> Option<u32> {
    (x..x + width)
        .rev()
        .find(|&col| pixels_where(shot, (col, y, 1, height), &pred) > 0)
}

/// The pixels of `rect` in `shot` that draw a diff strip's text, within 6 of
/// [`STRIP_TEXT`] or of [`BAND_STRIP_TEXT`] under the viewport band.
///
/// A pixel that a run covers in part blends with the surface or the band and
/// misses both, so the count is the runs' fully covered pixels.
fn strip_text_pixels(shot: &Snapshot, (x, y, width, height): PixelRect) -> usize {
    let near = |pixel: &[u8], color: [u8; 3]| {
        pixel
            .iter()
            .zip(color)
            .all(|(&got, want)| got.abs_diff(want) <= 6)
    };
    (y..y + height)
        .flat_map(|row| {
            let start = ((row * shot.width + x) * 4) as usize;
            let end = start + (width * 4) as usize;
            shot.rgba[start..end].as_chunks::<4>().0
        })
        .filter(|pixel| near(&pixel[..3], STRIP_TEXT) || near(&pixel[..3], BAND_STRIP_TEXT))
        .count()
}

/// The longest run of pixels within 6 of `color` on pixel row `y` of `shot`,
/// in the `width` pixels from `x`.
fn longest_run(shot: &Snapshot, (x, y, width): (u32, u32, u32), color: [u8; 3]) -> u32 {
    longest_run_where(shot, (x, y, width), |got| near(got, color))
}

/// The longest run of pixels whose `[red, green, blue]` passes `pred` on pixel
/// row `y` of `shot`, in the `width` pixels from `x`.
fn longest_run_where(
    shot: &Snapshot,
    (x, y, width): (u32, u32, u32),
    pred: impl Fn([u8; 3]) -> bool,
) -> u32 {
    let (mut longest, mut run) = (0, 0);
    for col in x..x + width {
        run = if pred(pixel(shot, col, y)) {
            run + 1
        } else {
            0
        };
        longest = longest.max(run);
    }
    longest
}

/// Whether every channel of `got` is within 6 of `want`'s.
///
/// Antialiasing moves a thin glyph's pixels off its exact color, so a count of
/// exact pixels can miss a glyph the frame shows.
fn near(got: [u8; 3], want: [u8; 3]) -> bool {
    got.into_iter()
        .zip(want)
        .all(|(got, want)| got.abs_diff(want) <= 6)
}

/// The start and the length of each run of 8 or more pixels within 6 of
/// `color` on pixel row `y` of `shot`, in the `width` pixels from `x`, left to
/// right.
///
/// On a pixel row clear of glyphs, a fill such as a lit capability's pill makes
/// one run. A row that crosses glyphs splits the fill between their strokes.
fn fill_runs(shot: &Snapshot, (x, y, width): (u32, u32, u32), color: [u8; 3]) -> Vec<(u32, u32)> {
    let mut runs = Vec::new();
    let mut start = None;
    for col in x..=x + width {
        let inside = col < x + width && near(pixel(shot, col, y), color);
        match (inside, start) {
            (true, None) => start = Some(col),
            (false, Some(from)) => {
                if col - from >= 8 {
                    runs.push((from, col - from));
                }
                start = None;
            },
            _ => {},
        }
    }
    runs
}

/// The RGB color that the most pixels of `rect` in `shot` hold.
///
/// A tie in the count goes to the larger color, so the answer does not depend
/// on the order of the count map.
fn dominant_color(shot: &Snapshot, (x, y, width, height): PixelRect) -> [u8; 3] {
    let mut counts: HashMap<[u8; 3], u32> = HashMap::new();
    for row in y..y + height {
        let start = ((row * shot.width + x) * 4) as usize;
        let end = start + (width * 4) as usize;
        for pixel in shot.rgba[start..end].as_chunks::<4>().0 {
            *counts.entry([pixel[0], pixel[1], pixel[2]]).or_default() += 1;
        }
    }

    counts
        .into_iter()
        .max_by_key(|&(color, count)| (count, color))
        .map(|(color, _)| color)
        .expect("the rectangle holds pixels")
}

/// How many distinct RGB colors the pixels of `rect` in `shot` hold.
fn distinct_colors(shot: &Snapshot, (x, y, width, height): PixelRect) -> usize {
    let mut colors: HashSet<[u8; 3]> = HashSet::new();
    for row in y..y + height {
        let start = ((row * shot.width + x) * 4) as usize;
        let end = start + (width * 4) as usize;
        for pixel in shot.rgba[start..end].as_chunks::<4>().0 {
            colors.insert([pixel[0], pixel[1], pixel[2]]);
        }
    }
    colors.len()
}

/// The RGB color of pixel `(x, y)` in `shot`.
fn pixel(shot: &Snapshot, x: u32, y: u32) -> [u8; 3] {
    let at = ((y * shot.width + x) * 4) as usize;
    [shot.rgba[at], shot.rgba[at + 1], shot.rgba[at + 2]]
}

fn hex([red, green, blue]: [u8; 3]) -> String {
    format!("#{red:02x}{green:02x}{blue:02x}")
}
