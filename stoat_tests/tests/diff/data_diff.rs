use crossterm::event::{Event, MouseButton, MouseEventKind};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier},
};
use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use stoat::{
    EventLoop,
    action_handlers::{self, pane},
    apc_emit,
    app::{self, DEFAULT_KEYMAP, UpdateEffect, WindowIpc},
    buffer::BufferId,
    buffer_lifecycle,
    data_diff::{self, DataDiffBody},
    data_view::Presentation,
    editor_state::EditorId,
    host::FsHost,
    input_parse::{self, InputStep},
    minimap::{EdgeClass, MinimapDrag, SINGLE_MINIMAP_STRIP_ID, emit},
    pane::{Axis, DockPanel, DockSide, DockVisibility, FocusTarget, View},
    render::{TypeScale, review},
    table::{self, TABLE_RUN_DEBOUNCE},
    test_fixture::{
        apply_minimap, drain_apc, minimap_declarations, mouse_event,
        table::{ITEMS_JSON, SALES_HEAD, SALES_WORK, SETTINGS_HEAD, SETTINGS_WORK},
    },
    test_harness::{TestHarness, editor},
    theme::{Theme, TypeRole, scope},
    theme_colors::{dim_rgb, style_rgb},
    window::MAIN_WINDOW_NAME,
    workspace::{self, diff::DiffBase},
};
use stoat_action::{
    CloseBuffer, DataDiffOpen, DiffFiles, SaveBuffer, ShowDataView, ShowText, SplitRight, Terminal,
};
use stoat_config::{MinimapMode, TabBarMode};
use stoat_text::Point;
use stoat_widgets::text_run;
use stoatty_protocol::{
    INK_PROTOCOL,
    command::{Command, Edge, MinimapRun, PanelCommand, decode_stream},
    window_ipc::{MouseButton as IpcMouseButton, MouseKind, WindowIpcEvent},
};
use tokio::sync::mpsc::{self, UnboundedReceiver};

/// The TableDiff board's sales file, whose working text differs from HEAD.
const SALES: &str = "/repo/data/sales.csv";

/// [`SALES`] as [`grid_in`] stages it, its path in the repository, its HEAD
/// text, and its working text.
const SALES_FILE: (&str, &str, &str) = ("data/sales.csv", SALES_HEAD, SALES_WORK);

/// The StructDiff board's settings file as [`grid_in`] stages it, its path in
/// the repository, its HEAD text, and its working text.
const SETTINGS_FILE: (&str, &str, &str) = ("config/settings.json", SETTINGS_HEAD, SETTINGS_WORK);

/// The Island's surface under ermine_night, which an absent half fills with
/// and an unfocused pane's colors fade toward.
const ISLAND: [u8; 3] = [0x17, 0x19, 0x1e];

/// The TableDiff board's strip fill, which an absent half's hatch also draws
/// in.
const STRIP: [u8; 3] = [0x1b, 0x1d, 0x22];

/// The TableDiff board's rule under the strip.
const STRIP_RULE: [u8; 3] = [0x22, 0x25, 0x2b];

/// The TableDiff board's rule under the header and its divider.
const HAIRLINE: [u8; 3] = [0x2e, 0x32, 0x3b];

/// The TableDiff board's fill of a changed cell on the base half.
const CELL_REMOVED: [u8; 3] = [0x4a, 0x23, 0x28];

/// The TableDiff board's fill of a changed cell on the working half.
const CELL_ADDED: [u8; 3] = [0x25, 0x40, 0x2a];

/// The TableDiff board's fill of a removed pair's base half.
const ROW_REMOVED: [u8; 3] = [0x24, 0x19, 0x1c];

/// The TableDiff board's fill of an added pair's working half.
const ROW_ADDED: [u8; 3] = [0x17, 0x21, 0x19];

/// The TableDiff board's key chip fill.
const KEY_CHIP: [u8; 3] = [0x1b, 0x2a, 0x2d];

/// The StructDiff board's token colors, which ermine_night gives a data
/// file's key quotes, keys, punctuation, string quotes, strings, numbers, and
/// literals, in that order.
const TOKENS: [[u8; 3]; 7] = [
    [0x4d, 0x6a, 0x94],
    [0x7f, 0xb0, 0xff],
    [0x7c, 0x83, 0x90],
    [0x5f, 0x8a, 0x5c],
    [0x8f, 0xd1, 0x8a],
    [0xf2, 0xa8, 0x69],
    [0xc5, 0x9a, 0xf0],
];

/// A text run of a harness's scene as the cell it starts in, its scale, its
/// color, and its text.
type CellRun = ((i32, i32), u16, [u8; 3], String);

/// A bar of a harness's scene in px at the harness's cell, under the nudge in
/// force where it stands.
#[derive(Debug)]
struct ScreenBar {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    color: [u8; 3],
    radius: u8,
    corners: u8,
    hatch: Option<[u8; 3]>,
}

/// A text run of a harness's scene in px at the harness's cell, from its start
/// to the end of its advance, under the nudge in force where it stands.
#[derive(Debug)]
struct ScreenRun {
    text: String,
    x: i32,
    end: i32,
    y: i32,
    scale: u16,
    color: [u8; 3],
    bold: bool,
}

/// What a harness's scene draws on the Island over a pane, in px from the
/// Island's top-left corner.
struct Marks {
    /// The Island's width and height.
    size: [i32; 2],
    /// The bars that start on the Island.
    bars: Vec<ScreenBar>,
    /// The text runs that start on the Island.
    runs: Vec<ScreenRun>,
}

impl Marks {
    /// Each run on the line `line` px into the Island, in screen order, as its
    /// text, its px from the Island's left, its color, and whether it is bold.
    fn runs_on(&self, line: i32) -> Vec<(String, i32, [u8; 3], bool)> {
        self.on_line(line)
            .into_iter()
            .map(|run| (run.text.clone(), run.x, run.color, run.bold))
            .collect()
    }

    /// The text of each run on the line `line` px into the Island, in screen
    /// order.
    fn texts_on(&self, line: i32) -> Vec<&str> {
        self.on_line(line)
            .into_iter()
            .map(|run| run.text.as_str())
            .collect()
    }

    fn on_line(&self, line: i32) -> Vec<&ScreenRun> {
        let mut runs: Vec<&ScreenRun> = self.runs.iter().filter(|run| run.y == line).collect();
        runs.sort_by_key(|run| run.x);
        runs
    }
}

/// A harness `width` by `height` whose focused pane shows the grid of
/// [`SALES`].
fn sales_grid(width: u16, height: u16) -> TestHarness {
    grid_in(TestHarness::with_size(width, height), SALES_FILE)
}

/// `h` with its focused pane showing `file` in the repository at `/repo`, its
/// path there, its HEAD text, and its working text.
///
/// A csv or tsv file shows as its grid, and a JSON, RON, or YAML file as its
/// text in Data View.
fn grid_in(mut h: TestHarness, (path, head, work): (&str, &str, &str)) -> TestHarness {
    h.stage_review_scenario("/repo", &[(path, head, work)]);
    // The root resolved as no repository before the seed, and the diff chord
    // binds only in a repository.
    h.stoat.active_workspace_mut().repo_root = Some(PathBuf::from("/repo"));
    h.open_file(&Path::new("/repo").join(path));
    h.settle();
    h
}

/// [`sales_grid`] at 160 by 40, with the diff toggle pressed on the grid.
fn sales_diff() -> TestHarness {
    let mut h = sales_grid(160, 40);
    toggle(&mut h);
    h
}

/// [`sales_grid`] `width` by `height` with the diff open, drawn once so the
/// diff knows how many pairs its body shows.
fn drawn_diff(width: u16, height: u16) -> TestHarness {
    let mut h = sales_grid(width, height);
    toggle(&mut h);
    h.snapshot();
    h
}

/// Press the diff toggle and let what it starts land.
fn toggle(h: &mut TestHarness) {
    h.type_keys("space d f");
    h.settle();
}

/// The kind of view each split pane shows, in pane order.
fn pane_kinds(h: &TestHarness) -> Vec<&'static str> {
    let panes = &h.stoat.active_workspace().panes;
    panes
        .split_pane_ids()
        .into_iter()
        .map(|id| workspace::view_kind(&panes.pane(id).view))
        .collect()
}

/// The view of the focused pane, and the cursor of the table it shows.
fn grid_place(h: &TestHarness) -> (View, Option<(usize, usize)>) {
    let ws = h.stoat.active_workspace();
    let view = ws.panes.pane(ws.panes.focus()).view.clone();
    let cursor = match view {
        View::Table(id) => ws.tables.get(id).map(|table| table.cursor),
        _ => None,
    };
    (view, cursor)
}

/// The added, removed, changed-row, and changed-cell counts of the focused
/// data diff's body.
fn counts(h: &TestHarness) -> Option<(usize, usize, usize, usize)> {
    match &h.stoat.active_workspace().focused_data_diff()?.body {
        DataDiffBody::Table(sides) => {
            let diff = &sides.diff;
            Some((
                diff.added,
                diff.removed,
                diff.changed_rows,
                diff.changed_cells,
            ))
        },
        DataDiffBody::Tree(_) | DataDiffBody::Pending | DataDiffBody::Failed(_) => None,
    }
}

/// The focused diff's cursor, the first pair its body shows, and the count of
/// pairs the body has room for.
fn place(h: &TestHarness) -> ((usize, usize), usize, u16) {
    let diff = h
        .stoat
        .active_workspace()
        .focused_data_diff()
        .expect("a focused data diff");
    (diff.cursor, diff.scroll, diff.viewport)
}

/// The sha of the revision the workspace diffs against, `None` on the
/// working tree's own base.
fn revision(h: &TestHarness) -> Option<String> {
    match h.stoat.active_workspace().diff_base() {
        Some(DiffBase::Rev { sha, .. }) => sha.clone(),
        _ => None,
    }
}

/// The index and the text of each rendered row that holds `text`.
fn rows_with(h: &mut TestHarness, text: &str) -> Vec<(usize, String)> {
    h.snapshot();
    h.rendered_text()
        .lines()
        .enumerate()
        .filter(|(_, row)| row.contains(text))
        .map(|(y, row)| (y, row.to_string()))
        .collect()
}

/// The index of the one rendered row that holds `text`, in the frame the last
/// capture took.
fn row_of(h: &TestHarness, text: &str) -> u16 {
    let rows: Vec<usize> = h
        .rendered_text()
        .lines()
        .enumerate()
        .filter(|(_, row)| row.contains(text))
        .map(|(y, _)| y)
        .collect();
    let [y] = rows.as_slice() else {
        panic!("one row holds {text}: {rows:?}");
    };
    u16::try_from(*y).expect("a row index")
}

/// The symbols of the `count` cells from each U+6771 on the one row of a
/// fresh frame that holds the char, left to right.
fn cells_from_u6771(h: &mut TestHarness, count: u16) -> Vec<Vec<String>> {
    h.snapshot();
    let y = row_of(h, "\u{6771}");
    let buf = h.rendered_buffer();
    let symbol = |x: u16| buf[(x, y)].symbol().to_string();
    (buf.area.left()..buf.area.right())
        .filter(|&x| symbol(x) == "\u{6771}")
        .map(|x| (x..x + count).map(symbol).collect())
        .collect()
}

/// The backgrounds across cells `xs` of row `y`, one per run of equal cells.
fn bg_runs(buf: &Buffer, y: u16, xs: Range<u16>) -> Vec<Color> {
    let mut bgs: Vec<Color> = xs.map(|x| buf[(x, y)].bg).collect();
    bgs.dedup();
    bgs
}

/// The cell rects the frame's hatched bars cover, each with its fill and its
/// hatch color.
fn hatched_rects(h: &TestHarness) -> Vec<(Rect, [u8; 3], [u8; 3])> {
    decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|command| match command {
            Command::Bar(bar) => bar.hatch.map(|hatch| {
                let cells = Rect::new(
                    (bar.x / 16) as u16,
                    (bar.y / 16) as u16,
                    bar.width / 16,
                    bar.height / 16,
                );
                (cells, bar.color, hatch)
            }),
            _ => None,
        })
        .collect()
}

/// The words of `text`, one space apart.
fn words(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Replaces the whole text of [`SALES`]'s buffer with `text`.
fn set_text(h: &TestHarness, text: &str) {
    let id = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(Path::new(SALES))
        .expect("the file's buffer");
    replace(h, id, text);
}

/// Replaces the whole text of buffer `id` with `text`.
fn replace(h: &TestHarness, id: BufferId, text: &str) {
    let buffer = h
        .stoat
        .active_workspace()
        .buffers
        .get(id)
        .expect("the buffer");
    let mut buffer = buffer.write().expect("buffer poisoned");
    let len = buffer.rope().len();
    buffer.edit(0..len, text);
}

/// Runs `text` as the focused grid's query, past the run's debounce.
fn run_query(h: &mut TestHarness, text: &str) {
    let query = h
        .stoat
        .active_workspace()
        .focused_table()
        .expect("a focused table")
        .query_buffer;
    replace(h, query, text);
    h.settle();
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.settle();
}

/// The view the focused data diff covers.
fn covered(h: &TestHarness) -> View {
    let diff = h.stoat.active_workspace().focused_data_diff();
    diff.and_then(|diff| diff.covered.clone())
        .expect("a covered view")
}

/// The focused view and its table's cursor after `keys` and then Enter.
fn entered(h: &mut TestHarness, keys: &str) -> (View, Option<(usize, usize)>) {
    h.type_keys(keys);
    h.type_keys("enter");
    h.settle();
    grid_place(h)
}

/// Names revision `base0`, whose sales file is the working text, as the base
/// of the focused diff.
fn rebase(h: &mut TestHarness) {
    h.fake_git()
        .add_repo("/repo")
        .commit("base0", &[("data/sales.csv", SALES_WORK)]);
    action_handlers::dispatch(
        &mut h.stoat,
        &DiffFiles {
            rev: Some("base0".to_string()),
        },
    );
    h.settle();
}

/// How the file of the focused view presents.
fn shown(h: &TestHarness) -> Option<Presentation> {
    h.stoat.focused_presentation().map(|(_, shown)| shown)
}

/// The diff has no editor to take the keys, so the save goes to its file.
#[test]
fn a_save_over_a_data_diff_writes_its_file() {
    let mut h = sales_diff();
    set_text(&h, "id,name\n1,ada\n");
    action_handlers::dispatch(&mut h.stoat, &SaveBuffer);
    h.settle();
    let mut saved = Vec::new();
    h.fake_fs()
        .read(Path::new(SALES), &mut saved)
        .expect("the file");

    assert_eq!(
        (
            h.stoat.active_workspace().focused_data_diff().is_some(),
            saved.as_slice()
        ),
        (true, b"id,name\n1,ada\n".as_slice()),
    );
}

/// A close over a diff leaves the pane on the file or the shell it showed
/// before, at the width it had without the diff.
#[test]
fn a_close_over_a_data_diff_returns_the_pane_to_what_it_showed_before() {
    let left = [false, true].map(|over_a_shell| {
        let mut h = diff_over_a_file(over_a_shell);
        let shown = |h: &TestHarness| {
            let ws = h.stoat.active_workspace();
            let view = &ws.panes.pane(ws.panes.focus()).view;
            (ws.view_title(view), ws.panes.widened().is_some())
        };
        let diffed = shown(&h);
        action_handlers::dispatch(&mut h.stoat, &CloseBuffer);
        h.settle();
        (diffed, shown(&h))
    });

    let diffed = ("sales.csv".to_string(), true);
    assert_eq!(
        left,
        ["a.rs", "term"].map(|title| (diffed.clone(), (title.to_string(), false)))
    );
}

#[test]
fn a_close_of_another_file_keeps_a_data_diff() {
    let mut h = diff_over_a_file(false);
    let buffers = &h.stoat.active_workspace().buffers;
    let other = buffers.id_for_path(Path::new("/repo/a.rs"));
    buffer_lifecycle::close_buffer_by_id(&mut h.stoat, other.expect("the file is open"));
    h.settle();

    assert_eq!(pane_kinds(&h), ["data_diff"]);
}

/// The diff of [`SALES`] in a pane that showed `a.rs` before, and a shell after
/// it when `over_a_shell`.
fn diff_over_a_file(over_a_shell: bool) -> TestHarness {
    let mut h = sales_diff();
    h.fake_fs().insert_file("/repo/a.rs", b"fn a() {}\n");
    h.open_file(Path::new("/repo/a.rs"));
    h.settle();
    if over_a_shell {
        action_handlers::dispatch(&mut h.stoat, &Terminal);
        let panes = &mut h.stoat.active_workspace_mut().panes;
        let pane = panes.pane_mut(panes.focus());
        pane.prev_view = Some(pane.view.clone());
    }

    h.open_file(Path::new(SALES));
    h.settle();
    toggle(&mut h);
    h
}

/// The text the diff map of [`SALES`] measures against.
fn text_base(h: &TestHarness) -> Option<String> {
    let ws = h.stoat.active_workspace();
    let shared = ws.buffers.get(ws.buffers.id_for_path(Path::new(SALES))?)?;
    let guard = shared.read().expect("buffer poisoned");
    Some(guard.diff_map.as_ref()?.base_text()?.to_string())
}

/// The focused diff's cursor and the status message after `keys`.
fn walk_to(h: &mut TestHarness, keys: &str) -> ((usize, usize), Option<String>) {
    h.type_keys(keys);
    (place(h).0, h.stoat.pending_message.clone())
}

/// The index of the status row, the one row that reads `table diff` or
/// `structured diff`, in the frame the last capture took.
fn status_y(h: &TestHarness) -> u16 {
    let kind = match h.rendered_text().contains("structured diff") {
        true => "structured diff",
        false => "table diff",
    };
    row_of(h, kind)
}

/// The text of the status row, as [`status_y`] finds it, with the bar's rule
/// read as the blanks it fills.
fn status_row(h: &TestHarness) -> String {
    let y = status_y(h);
    let rendered = h.rendered_text();
    let row = rendered
        .lines()
        .nth(usize::from(y))
        .expect("the status row");
    row.replace('\u{2500}', " ")
}

/// The text of the status row on each side of the divider, the working half
/// with no trailing blanks.
fn status_halves(h: &mut TestHarness) -> (String, String) {
    h.snapshot();
    let divider = {
        let ws = h.stoat.active_workspace();
        review::diff_divider_x(ws.panes.pane(ws.panes.focus()).area).expect("two halves")
    };
    split_status(h, divider)
}

/// The text of the status row on each side of column `divider` in the frame
/// the last capture took, the working half with no trailing blanks.
fn split_status(h: &TestHarness, divider: u16) -> (String, String) {
    let row: Vec<char> = status_row(h).chars().collect();
    let (base, working) = row.split_at(usize::from(divider));
    (
        base.iter().collect(),
        working[1..]
            .iter()
            .collect::<String>()
            .trim_end()
            .to_string(),
    )
}

/// The foregrounds of the status row's cells that show `text`, one per run
/// of equal cells.
fn status_fgs(h: &TestHarness, text: &str) -> Vec<Color> {
    let y = status_y(h);
    let row: Vec<char> = status_row(h).chars().collect();
    let text: Vec<char> = text.chars().collect();
    let start = row
        .windows(text.len())
        .position(|cells| cells == text.as_slice())
        .expect("the status row shows the text");
    let column = |at: usize| u16::try_from(at).expect("a column");

    let buf = h.rendered_buffer();
    let mut fgs: Vec<Color> = (column(start)..column(start + text.len()))
        .map(|x| buf[(x, y)].fg)
        .collect();
    fgs.dedup();
    fgs
}

/// A stoatty harness `width` by `height` that reads pixel rows and inks at a
/// 9 by 18 px cell and the scale 1, under ermine_night with the scope lines
/// of `overrides`.
fn pixel_harness(width: u16, height: u16, overrides: &str) -> TestHarness {
    let mut h = TestHarness::with_size(width, height);
    h.stoat.theme = {
        let src = format!("{DEFAULT_KEYMAP}\ntheme board inherits ermine_night {{ {overrides} }}");
        let (config, _) = stoat_config::parse(&src);
        Theme::from_config(&config.expect("the config parses"), "board")
            .expect("the theme loads")
            .into()
    };
    h.stoat.stoatty = true;
    h.stoat.stoatty_protocol = INK_PROTOCOL;
    h.stoat.surface.cell_pixels = Some((9, 18));
    h.stoat.surface.display_scale = Some(1.0);
    h
}

/// `h` with the diff toggle pressed on the grid of `file`, as [`grid_in`]
/// stages it, and drawn once.
fn diff_in(h: TestHarness, file: (&str, &str, &str)) -> TestHarness {
    let mut h = grid_in(h, file);
    toggle(&mut h);
    h.snapshot();
    h
}

/// [`sales_diff`] in a [`pixel_harness`] under ermine_night, where the diff
/// draws at the TableDiff board's pixel sizes.
fn sales_diff_in_pixels() -> TestHarness {
    sales_diff_in_pixels_at(pixel_harness(160, 40, ""))
}

/// [`sales_diff_in_pixels`] in the pixel harness `h`.
fn sales_diff_in_pixels_at(h: TestHarness) -> TestHarness {
    diff_in(h, SALES_FILE)
}

/// [`settings_diff`] in a [`pixel_harness`] under ermine_night, where the
/// diff draws at the StructDiff board's pixel sizes.
fn settings_diff_in_pixels() -> TestHarness {
    diff_in(pixel_harness(160, 40, ""), SETTINGS_FILE)
}

/// The area of `h`'s focused pane.
fn focused_area(h: &TestHarness) -> Rect {
    let panes = &h.stoat.active_workspace().panes;
    panes.pane(panes.focus()).area
}

/// The rows of the focused pane's cells that a fresh frame of `h` writes
/// anything but blanks in.
fn written_rows(h: &mut TestHarness) -> Vec<String> {
    let area = focused_area(h);
    let buf = h.stoat.render();
    (area.top()..area.bottom())
        .map(|y| {
            (area.left()..area.right())
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .filter(|row| !row.trim().is_empty())
        .collect()
}

/// The px of a cell of `h`'s terminal, across then down.
fn cell(h: &TestHarness) -> [i32; 2] {
    let (width, height) = h
        .stoat
        .surface
        .cell_pixels
        .expect("a terminal that reports its cell");
    [i32::from(width), i32::from(height)]
}

/// The px of `sixteenths` of a cell `cell` px across, rounded.
fn screen_px(sixteenths: i32, cell: i32) -> i32 {
    (sixteenths * cell + 8).div_euclid(16)
}

/// The screen px box of the Island over `area` in `h`'s scene, its left, top,
/// width, then height.
///
/// A margin side crosses the cell beside the area and stops its px short of
/// the far side. A gap side crosses half of that, rounded down at the top and
/// the left and up at the bottom and the right, as the terminal resolves it.
fn island(h: &TestHarness, area: Rect) -> [i32; 4] {
    let panels: Vec<PanelCommand> = placed(h)
        .into_iter()
        .filter_map(|(_, command)| match command {
            Command::Panel(panel)
                if panel.backdrop
                    && [panel.left, panel.top, panel.width, panel.height]
                        == [area.x, area.y, area.width, area.height] =>
            {
                Some(panel)
            },
            _ => None,
        })
        .collect();
    let [panel] = panels[..] else {
        panic!("one Island over {area:?}, not {panels:?}");
    };

    let [width, height] = cell(h);
    let reach = |side: usize| {
        let across = match side % 2 {
            0 => height,
            _ => width,
        };
        match panel.edges[side] {
            Edge::Inset(px) => -i32::from(px),
            Edge::Margin(px) => across - i32::from(px),
            Edge::Gap(px) if side == 0 || side == 3 => (across - i32::from(px)).div_euclid(2),
            Edge::Gap(px) => (across - i32::from(px) + 1).div_euclid(2),
            edge => panic!("an Island edge {edge:?}"),
        }
    };
    let [top, left] = [reach(0), reach(3)];
    [
        i32::from(area.x) * width - left,
        i32::from(area.y) * height - top,
        i32::from(area.width) * width + left + reach(1),
        i32::from(area.height) * height + top + reach(2),
    ]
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

/// Each bar of `h`'s scene in screen px.
fn screen_bars(h: &TestHarness) -> Vec<ScreenBar> {
    let [width, height] = cell(h);
    placed(h)
        .into_iter()
        .filter_map(|([_, nudge], command)| {
            let Command::Bar(bar) = command else {
                return None;
            };
            let x = i32::from(bar.x);
            Some(ScreenBar {
                x: screen_px(x, width),
                y: screen_px(i32::from(bar.y), height) + i32::from(nudge),
                width: screen_px(x + i32::from(bar.width), width) - screen_px(x, width),
                height: screen_px(i32::from(bar.height), height),
                color: bar.color,
                radius: bar.radius,
                corners: bar.corners,
                hatch: bar.hatch,
            })
        })
        .collect()
}

/// Each text run of `h`'s scene in screen px.
fn screen_runs(h: &TestHarness) -> Vec<ScreenRun> {
    let [width, height] = cell(h);
    placed(h)
        .into_iter()
        .filter_map(|([_, nudge], command)| {
            let Command::TextRun(run) = command else {
                return None;
            };
            let col = i32::from(run.col);
            let chars = run.text.chars().count();
            let advance = i32::from(text_run::advance_sixteenths(chars, run.scale));
            Some(ScreenRun {
                x: screen_px(col, width),
                end: screen_px(col + advance, width),
                y: screen_px(i32::from(run.row), height) + i32::from(nudge),
                scale: run.scale,
                color: run.color,
                bold: run.bold,
                text: run.text,
            })
        })
        .collect()
}

/// What `h`'s scene draws on the Island over `area`.
fn marks(h: &TestHarness, area: Rect) -> Marks {
    let [left, top, width, height] = island(h, area);
    let on_island = |x: i32, y: i32| (0..width).contains(&x) && (0..height).contains(&y);
    let bars = screen_bars(h)
        .into_iter()
        .map(|bar| ScreenBar {
            x: bar.x - left,
            y: bar.y - top,
            ..bar
        })
        .filter(|bar| on_island(bar.x, bar.y))
        .collect();
    let runs = screen_runs(h)
        .into_iter()
        .map(|run| ScreenRun {
            x: run.x - left,
            end: run.end - left,
            y: run.y - top,
            ..run
        })
        .filter(|run| on_island(run.x, run.y))
        .collect();
    Marks {
        size: [width, height],
        bars,
        runs,
    }
}

/// The RGB foreground of `scope` in `h`'s theme.
fn fg(h: &TestHarness, scope: &str) -> [u8; 3] {
    style_rgb(h.stoat.theme.get(scope).fg).expect("an RGB foreground")
}

/// Each tint of a Structured Diff in `m` on the rows whose tops stand at
/// `rows` px, in the order the diff draws them.
///
/// A tint reads as its row's top, its px from its half's left, its width, its
/// height, its corner radius, and its color, which a removed tint takes on
/// the base half and an added one on the working half.
fn tints_on(m: &Marks, rows: &[i32]) -> Vec<(i32, i32, i32, i32, u8, [u8; 3])> {
    let working = (m.size[0] - 1) / 2 + 1;
    m.bars
        .iter()
        .filter(|bar| rows.contains(&bar.y))
        .filter_map(|bar| {
            let half = match bar.color {
                CELL_REMOVED => 0,
                CELL_ADDED => working,
                _ => return None,
            };
            Some((
                bar.y,
                bar.x - half,
                bar.width,
                bar.height,
                bar.radius,
                bar.color,
            ))
        })
        .collect()
}

/// [`drawn_diff`] with the minimap in `mode`.
fn drawn_diff_with(width: u16, height: u16, mode: MinimapMode) -> TestHarness {
    let mut h = sales_grid(width, height);
    h.stoat.settings.editor_minimap = Some(mode);
    toggle(&mut h);
    h.snapshot();
    h
}

/// The diff of `file`, as [`grid_in`] stages it, `width` by `height` on a
/// stoatty of protocol 13 with the minimap in `mode`, beside the receiver of
/// the frames the app sends the terminal.
fn diff_on_stoatty(
    file: (&str, &str, &str),
    width: u16,
    height: u16,
    mode: MinimapMode,
) -> (TestHarness, UnboundedReceiver<Vec<u8>>) {
    let mut h = TestHarness::with_size(width, height);
    let (tx, rx) = mpsc::unbounded_channel();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty_protocol = 13;
    h.stoat.settings.editor_minimap = Some(mode);
    let mut h = grid_in(h, file);
    toggle(&mut h);
    (h, rx)
}

/// Paint a frame, send its scene and its minimap frames, and decode what went
/// out.
fn frame(h: &mut TestHarness, rx: &mut UnboundedReceiver<Vec<u8>>) -> Vec<Command> {
    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    emit::emit_minimap(&mut h.stoat);
    drain_apc(rx)
}

/// The minimap strip that the focused diff's last paint reserved.
fn strip_rect(h: &TestHarness) -> Option<Rect> {
    h.stoat
        .active_workspace()
        .focused_data_diff()
        .expect("a focused data diff")
        .minimap_rect
}

/// The content store of the focused diff's strip.
fn strip_store(h: &TestHarness) -> u32 {
    let ws = h.stoat.active_workspace();
    let id = ws.focused_data_diff_id().expect("a focused data diff");
    h.stoat.surface.ledger.data_diff_strips[&(h.stoat.active_workspace, id)].content_id()
}

/// The lines that `commands` leave in the store of the focused diff's strip.
fn strip_lines(h: &TestHarness, commands: &[Command]) -> Vec<Vec<MinimapRun>> {
    let mut store = Vec::new();
    apply_minimap(&mut store, strip_store(h), commands);
    store.iter().map(|line| line.to_vec()).collect()
}

/// A strip line of one full-weight bar from the strip's left edge, `len`
/// columns of the strip's 120 in the color of `class`.
fn bar(h: &TestHarness, len: u8, class: EdgeClass) -> Vec<MinimapRun> {
    vec![MinimapRun {
        start_col: 0,
        len,
        class: h.stoat.minimap_class_table.edge_class(class),
        weight: u8::MAX,
    }]
}

/// The strip lines of the board's 22 pairs. The three changed pairs run 70
/// percent of the strip in the modified color, the two removed and the two
/// added pairs 90 percent in their side's color, and the rest 80 percent in
/// the diff gray.
fn board_bars(h: &TestHarness) -> Vec<Vec<MinimapRun>> {
    (0..22)
        .map(|pair| match pair {
            3 | 7 | 11 => bar(h, 84, EdgeClass::Modified),
            5 | 15 => bar(h, 108, EdgeClass::Removed),
            20 | 21 => bar(h, 108, EdgeClass::Added),
            _ => bar(h, 96, EdgeClass::DiffText),
        })
        .collect()
}

/// The strip lines of a Structured Diff that shows `count` rows, every bar 85
/// percent of the strip. The rows in `changed`, `removed`, and `added` take
/// their colors and the rest the diff gray.
fn tree_bars(
    h: &TestHarness,
    count: usize,
    [changed, removed, added]: [&[usize]; 3],
) -> Vec<Vec<MinimapRun>> {
    (0..count)
        .map(|row| {
            let class = match row {
                _ if changed.contains(&row) => EdgeClass::Modified,
                _ if removed.contains(&row) => EdgeClass::Removed,
                _ if added.contains(&row) => EdgeClass::Added,
                _ => EdgeClass::DiffText,
            };
            bar(h, 102, class)
        })
        .collect()
}

/// The index of `h`'s focused pane, which its strip goes by.
fn focused_index(h: &TestHarness) -> u32 {
    let panes = &h.stoat.active_workspace().panes;
    panes.pane(panes.focus()).index
}

/// The strip, the top, and the height of each thumb `commands` place, the
/// top and the height in 1/256ths of a pair.
fn thumbs(commands: &[Command]) -> Vec<(u32, u32, u32)> {
    commands
        .iter()
        .filter_map(|command| match command {
            Command::MinimapView(view) => Some((view.strip_id, view.top_256, view.visible_256)),
            _ => None,
        })
        .collect()
}

/// The content store of each strip `commands` drop.
fn drops(commands: &[Command]) -> Vec<u32> {
    commands
        .iter()
        .filter_map(|command| match command {
            Command::MinimapDrop(drop) => Some(drop.content_id),
            _ => None,
        })
        .collect()
}

/// [`SALES_HEAD`] with 580 rows added after its 20, so its diff against HEAD
/// holds 600 pairs.
fn long_sales() -> String {
    let added: String = (10261..10841)
        .map(|order| format!("{order},2026-10-01,west,stoat tee,1,24.00,ada\n"))
        .collect();
    format!("{SALES_HEAD}{added}")
}

/// The focused diff's cursor pair after a left press at column `x` of row
/// `y` and its release.
fn press_at(h: &mut TestHarness, x: u16, y: u16) -> usize {
    h.stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), x, y));
    h.stoat
        .update(mouse_event(MouseEventKind::Up(MouseButton::Left), x, y));
    place(h).0.0
}

/// The columns of the divider in the one rendered row that holds `text`.
fn divider_columns(h: &mut TestHarness, text: &str) -> Vec<usize> {
    let rows = rows_with(h, text);
    let [(_, row)] = rows.as_slice() else {
        panic!("one row holds {text}: {rows:?}");
    };
    row.chars()
        .enumerate()
        .filter(|&(_, c)| c == '\u{2502}')
        .map(|(x, _)| x)
        .collect()
}

/// A 160 by 40 harness whose focused pane shows the Structured Diff of
/// [`SETTINGS_FILE`], drawn once so the diff knows how many rows its body
/// shows.
fn settings_diff() -> TestHarness {
    let mut h = grid_in(TestHarness::with_size(160, 40), SETTINGS_FILE);
    toggle(&mut h);
    h.snapshot();
    h
}

/// The words of each half of the one rendered row that holds `text`, split at
/// the divider.
///
/// Each half draws a rule after its line numbers, so the divider is the one
/// U+2502 of the strip's row.
fn tree_halves(h: &mut TestHarness, text: &str) -> (String, String) {
    let rows = rows_with(h, text);
    let [(_, row)] = rows.as_slice() else {
        panic!("one row holds {text}: {rows:?}");
    };
    let rendered = h.rendered_text();
    let strip = rendered
        .lines()
        .nth(usize::from(focused_area(h).y))
        .expect("the strip's row");
    let columns: Vec<usize> = strip
        .chars()
        .enumerate()
        .filter(|&(_, c)| c == '\u{2502}')
        .map(|(x, _)| x)
        .collect();
    let [divider] = columns[..] else {
        panic!("one divider on the strip: {columns:?}");
    };

    let row: Vec<char> = row.chars().collect();
    let half = |cells: &[char]| words(&cells.iter().collect::<String>());
    (half(&row[..divider]), half(&row[divider + 1..]))
}

/// The HEAD text and the working text of a table of 24 columns and three rows,
/// which no pane of these tests shows whole.
///
/// They differ in the first cell of the second row and in the last cell of the
/// third. The first column repeats a value, so the second one pairs the rows.
fn wide_texts() -> [String; 2] {
    ["old", "new"].map(|changed| {
        let cell = |row: usize, column: usize| match (row, column) {
            (0, _) => format!("col{column:02}"),
            (2, 1) | (3, 24) => changed.to_string(),
            (_, 1) => "same".to_string(),
            _ => format!("r{row}c{column:02}"),
        };
        let line = |row| (1..=24).map(|column| cell(row, column)).collect::<Vec<_>>();
        (0..=3).map(|row| line(row).join(",") + "\n").collect()
    })
}

/// The words of the header and of the first row pair that a fresh frame of the
/// focused Table Diff draws, in cells or on the pixel surface.
fn head_and_first_pair(h: &mut TestHarness) -> [String; 2] {
    h.snapshot();
    let area = focused_area(h);
    if h.stoat.surface.cell_pixels.is_some() {
        let m = marks(h, area);
        return [26, 48].map(|line| m.texts_on(line).join(" "));
    }
    let rendered = h.rendered_text();
    let rows: Vec<&str> = rendered.lines().skip(usize::from(area.y)).collect();
    [1, 2].map(|row| words(rows[row]))
}

/// Each text run of `h`'s scene that holds `text`.
fn runs_with(h: &TestHarness, text: &str) -> Vec<CellRun> {
    placed(h)
        .into_iter()
        .filter_map(|(_, command)| match command {
            Command::TextRun(run) if run.text.contains(text) => {
                let at = (i32::from(run.col) / 16, i32::from(run.row) / 16);
                Some((at, run.scale, run.color, run.text))
            },
            _ => None,
        })
        .collect()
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

/// The change walk's place the status row reads in the frame the last capture
/// took, from `change` through the count of changes.
fn status_walk(h: &TestHarness) -> String {
    let row = status_row(h);
    let walk = row.split_once("change ").map_or("", |(_, walk)| walk);
    let place: Vec<&str> = walk.split_whitespace().take(3).collect();
    format!("change {}", place.join(" "))
}

#[test]
fn the_diff_toggle_on_a_grid_opens_the_table_diff() {
    let mut h = sales_diff();
    let halves: Vec<(String, String)> = rows_with(&mut h, "10244")
        .iter()
        .map(|(_, row)| {
            let (base, working) = row.split_once('\u{2502}').expect("the divider");
            (words(base), words(working))
        })
        .collect();

    assert_eq!(
        (h.stoat.current_view(), halves),
        (
            Some("data_diff"),
            vec![(
                "\u{258c} 4 10244 2026-10-03 south stoat tee 2 48.00 ada".to_string(),
                "\u{258c} 4 10244 2026-10-03 south stoat tee 4 96.00 ada".to_string(),
            )],
        ),
    );
}

#[test]
fn a_second_toggle_puts_the_grid_back() {
    let mut h = sales_grid(160, 40);
    h.type_keys("j j l");
    let grid = grid_place(&h);
    toggle(&mut h);
    let shown = (
        h.stoat.current_view(),
        h.stoat.active_workspace().panes.widened().is_some(),
    );
    toggle(&mut h);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            shown,
            grid_place(&h),
            ws.panes.widened().is_some(),
            ws.data_diffs.len()
        ),
        ((Some("data_diff"), true), grid, false, 0),
    );
}

/// The tab reads as the grid's file does, its stem after the diff's mark and
/// then its extension in the data tag's color.
#[test]
fn the_tab_reads_the_file_after_a_diff_mark() {
    let h = sales_diff();
    let ws = h.stoat.active_workspace();

    assert_eq!(
        (ws.tab_title(0), ws.tab_label(0)),
        (
            "\u{b1} sales.csv".to_string(),
            (
                "\u{b1} sales".to_string(),
                Some((".csv".to_string(), scope::UI_TAG_DATA))
            ),
        ),
    );
}

/// A session saved while the diff shows keeps the view the grid saves as,
/// the editor under the table, so a restore opens the file's grid.
#[test]
fn a_saved_session_holds_the_grid_under_the_diff() {
    let mut h = sales_grid(160, 40);
    let covered = h
        .stoat
        .active_workspace()
        .focused_table()
        .and_then(|table| table.covered.clone());
    toggle(&mut h);
    let saved = {
        let state = h.stoat.active_workspace_mut().to_state();
        state.panes.pane(state.panes.focus()).view.clone()
    };

    assert_eq!(Some(saved), covered);
}

/// A revision named over the diff re-reads it against that commit and keeps
/// the view, and the toggle that closes the diff drops the revision, as
/// closing the text diff does.
#[test]
fn a_revision_re_bases_the_diff_until_the_toggle_closes_it() {
    let mut h = sales_diff();
    rebase(&mut h);
    let rebased = (h.stoat.current_view(), counts(&h), revision(&h));
    toggle(&mut h);

    assert_eq!(
        (rebased, h.stoat.current_view(), revision(&h)),
        (
            (
                Some("data_diff"),
                Some((0, 0, 0, 0)),
                Some("base0".to_string())
            ),
            Some("table"),
            None,
        ),
    );
}

#[test]
fn q_closes_the_table_diff() {
    let mut h = sales_diff();
    h.type_keys("q");
    h.settle();

    assert_eq!(
        (
            h.stoat.current_view(),
            h.stoat.active_workspace().data_diffs.len()
        ),
        (Some("table"), 0),
    );
}

/// A split pressed on the diff closes it and splits nothing, as on the text
/// diff, so the diff never ends up narrow beside a new pane.
#[test]
fn a_split_on_the_table_diff_closes_it_and_splits_nothing() {
    let mut h = sales_diff();
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    h.settle();

    assert_eq!(
        (pane_kinds(&h), h.stoat.pending_message.as_deref()),
        (vec!["table"], Some("diff closed")),
    );
}

/// A pair that one version lacks gives that version's half the absent
/// surface. Its cells take the absent fill, and one hatched bar stripes them
/// in the absent foreground.
#[test]
fn a_one_sided_row_faces_a_hatched_half() {
    let mut h = sales_diff();
    h.snapshot();
    let area = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).area
    };
    let divider = review::diff_divider_x(area).expect("two halves");
    let (base, working) = (area.left()..divider, divider + 1..area.right());
    let half = |xs: &Range<u16>, y: u16| Rect::new(xs.start, y, xs.end - xs.start, 1);
    let absent = h.stoat.theme.get(scope::DIFF_ABSENT);
    let fill = absent.bg.expect("the theme fills an absent half");
    let (fill_rgb, hatch) = (
        style_rgb(absent.bg).expect("an rgb fill"),
        style_rgb(absent.fg).expect("an rgb hatch"),
    );
    let [removed, removed_too, added, added_too] =
        ["10246", "10256", "10301", "10302"].map(|order| row_of(&h, order));

    let buf = h.rendered_buffer();
    assert_eq!(
        (
            [
                bg_runs(buf, removed, working.clone()),
                bg_runs(buf, added, base.clone())
            ],
            hatched_rects(&h),
        ),
        (
            [vec![fill], vec![fill]],
            vec![
                (half(&working, removed), fill_rgb, hatch),
                (half(&working, removed_too), fill_rgb, hatch),
                (half(&base, added), fill_rgb, hatch),
                (half(&base, added_too), fill_rgb, hatch),
            ],
        ),
    );
}

#[test]
fn a_buffer_edit_re_reads_the_diff() {
    let mut h = sales_diff();
    let before = counts(&h);
    set_text(&h, SALES_HEAD);
    h.settle();

    assert_eq!(
        (before, counts(&h)),
        (Some((2, 2, 3, 4)), Some((0, 0, 0, 0)))
    );
}

/// A data file diffs against its own HEAD text, also when a link led to it.
#[test]
fn a_data_file_opened_through_a_link_diffs_as_itself() {
    let mut h = sales_grid(160, 40);
    h.fake_fs()
        .insert_symlink("/repo/data/link.csv", "sales.csv");
    h.open_file(Path::new("/repo/data/link.csv"));
    h.settle();
    toggle(&mut h);

    assert_eq!(counts(&h), Some((2, 2, 3, 4)));
}

/// A read that lands with fewer pairs pulls the cursor and the scroll onto
/// the last pair, and the cursor onto the last column.
#[test]
fn a_landed_read_keeps_the_cursor_on_its_pairs() {
    let mut h = sales_diff();
    {
        let diff = h
            .stoat
            .active_workspace_mut()
            .focused_data_diff_mut()
            .expect("a focused data diff");
        diff.cursor = (30, 9);
        diff.scroll = 25;
    }
    set_text(&h, SALES_HEAD);
    h.settle();

    let diff = h.stoat.active_workspace().focused_data_diff();
    assert_eq!(
        diff.map(|diff| (diff.cursor, diff.scroll)),
        Some(((19, 6), 19))
    );
}

#[test]
fn a_narrow_pane_draws_the_working_side() {
    let mut h = sales_grid(80, 30);
    toggle(&mut h);
    let changed = rows_with(&mut h, "10244");
    let removed = rows_with(&mut h, "10246");
    let dividers = h.rendered_text().matches('\u{2502}').count();

    assert_eq!(
        (
            changed
                .iter()
                .map(|(_, row)| words(row))
                .collect::<Vec<_>>(),
            removed
                .iter()
                .map(|(_, row)| words(row))
                .collect::<Vec<_>>(),
            dividers,
        ),
        (
            vec!["\u{258c} 4 10244 2026-10-03 south stoat tee 4 96.00 ada".to_string()],
            vec!["\u{258c} 6 10246 2026-10-31 west den lamp 11 649.00 rue".to_string()],
            0,
        ),
    );
}

#[test]
fn a_split_keeps_the_covered_grid() {
    let mut h = sales_diff();
    pane::split_pane(&mut h.stoat, Axis::Vertical);
    h.settle();

    assert_eq!(pane_kinds(&h), ["data_diff", "table"]);
}

/// Closing a pane that shows the diff disposes the diff and the grid under
/// it, and leaves the split's own grid.
#[test]
fn closing_the_diff_pane_disposes_the_grid_under_it() {
    let mut h = sales_diff();
    pane::split_pane(&mut h.stoat, Axis::Vertical);
    h.settle();
    let shown = {
        let panes = &h.stoat.active_workspace().panes;
        let ids = panes.split_pane_ids().into_iter();
        ids.filter(|id| matches!(panes.pane(*id).view, View::DataDiff(_)))
            .collect::<Vec<_>>()
    };
    pane::close_pane_by_id(&mut h.stoat, shown[0]);
    h.settle();

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            shown.len(),
            pane_kinds(&h),
            ws.data_diffs.len(),
            ws.tables.len()
        ),
        (1, vec!["table"], 0, 1)
    );
}

/// The run loop takes no second pass for a pump's answer, so a read wakes it
/// when it lands.
#[test]
fn a_read_wakes_the_run_loop_when_it_lands() {
    let mut h = sales_grid(160, 40);
    h.hold_blocking();
    action_handlers::dispatch(&mut h.stoat, &DiffFiles { rev: None });
    let reading = counts(&h).is_none();
    h.run_held_blocking();
    let redraw = Arc::clone(&h.stoat.redraw_notify);
    let woke = h.wakes_when_parked(redraw);
    let landed = data_diff::pump_data_diffs(&mut h.stoat);
    let rested = data_diff::pump_data_diffs(&mut h.stoat);

    assert_eq!([reading, woke, landed, rested], [true, true, true, false]);
}

#[test]
fn the_cursor_walks_pairs_and_columns() {
    let mut h = drawn_diff(160, 40);
    h.type_keys("j j j l l l l");

    assert_eq!(place(&h), ((3, 4), 0, 37));
}

#[test]
fn a_count_moves_that_many_pairs() {
    let mut h = drawn_diff(160, 40);
    h.type_keys("5 j");

    assert_eq!(place(&h), ((5, 0), 0, 37));
}

/// `G` scrolls the body until the last pair is its last row.
#[test]
fn the_last_row_key_scrolls_the_body() {
    let mut h = drawn_diff(160, 12);
    h.type_keys("G");
    h.snapshot();

    assert_eq!(
        (place(&h), row_of(&h, "10254"), row_of(&h, "10302")),
        (((21, 0), 13, 9), 2, 10)
    );
}

#[test]
fn the_cursor_stops_on_the_last_column() {
    let mut h = drawn_diff(160, 40);
    h.type_keys("End l");

    assert_eq!(place(&h), ((0, 6), 0, 37));
}

/// The arrows, `k`, `h`, `g`, `Home`, and the page keys move the diff's
/// cursor as they move the grid's, each press here undoing or redoing the
/// one before it.
#[test]
fn the_other_grid_keys_move_the_cursor() {
    let mut h = drawn_diff(160, 12);
    let keys = [
        "Down", "Down", "Right", "Right", "Up", "k", "Left", "h", "PageDown", "PageUp", "Ctrl-f",
        "Ctrl-b", "End", "Home", "G", "g",
    ];
    let places = keys.map(|key| {
        h.type_keys(key);
        let (cursor, scroll, _) = place(&h);
        (cursor, scroll)
    });

    assert_eq!(
        places,
        [
            ((1, 0), 0),
            ((2, 0), 0),
            ((2, 1), 0),
            ((2, 2), 0),
            ((1, 2), 0),
            ((0, 2), 0),
            ((0, 1), 0),
            ((0, 0), 0),
            ((9, 0), 1),
            ((0, 0), 0),
            ((9, 0), 1),
            ((0, 0), 0),
            ((0, 6), 0),
            ((0, 0), 0),
            ((21, 0), 13),
            ((0, 0), 0),
        ]
    );
}

/// A walk to a change past the halves' ends scrolls both sideways until its
/// column shows whole on each, and a walk back to a change before their first
/// column shows that one again.
///
/// The working half is a cell wider here, and that cell starts the column after
/// the ones both show.
#[test]
fn a_walk_scrolls_a_table_diff_to_the_changed_column() {
    let [head, work] = wide_texts();
    let file = ("data/wide.csv", &*head, &*work);
    let mut h = diff_in(TestHarness::with_size(127, 12), file);
    let shown = ["] g", "] g", "[ g"].map(|keys| {
        h.type_keys(keys);
        let pair = format!("\u{258c}  {}", place(&h).0.0 + 1);
        ["\u{25cf}", &pair].map(|text| tree_halves(&mut h, text))
    });

    let halves = |base: &str, working: &str| (base.to_string(), working.to_string());
    let start = [
        halves(
            "col01 \u{25cf} col02 key col03 col04 col05 col06 col07 col08",
            "col01 \u{25cf} col02 key col03 col04 col05 col06 col07 col08 \u{2026}",
        ),
        halves(
            "\u{258c} 2 old r2c02 r2c03 r2c04 r2c05 r2c06 r2c07 r2c08",
            "\u{258c} 2 new r2c02 r2c03 r2c04 r2c05 r2c06 r2c07 r2c08 \u{2026}",
        ),
    ];
    let names = "col17 col18 col19 col20 col21 col22 col23 col24 \u{25cf}";
    let end = [
        halves(names, names),
        halves(
            "\u{258c} 3 r3c17 r3c18 r3c19 r3c20 r3c21 r3c22 r3c23 old",
            "\u{258c} 3 r3c17 r3c18 r3c19 r3c20 r3c21 r3c22 r3c23 new",
        ),
    ];
    assert_eq!(shown, [start.clone(), end, start]);
}

/// In a scrolled Table Diff the cursor's fill and a changed cell's tint stand
/// under the texts of their own columns.
#[test]
fn a_scrolled_table_diff_fills_and_tints_its_cells() {
    let [head, work] = wide_texts();
    let file = ("data/wide.csv", &*head, &*work);
    let mut h = diff_in(TestHarness::with_size(127, 12), file);
    h.type_keys("] g ] g h");
    h.snapshot();

    let y = row_of(&h, "r3c23");
    let row: Vec<_> = (0..127).map(|x| &h.rendered_buffer()[(x, y)]).collect();
    let text_on = |scope| {
        let bg = h.stoat.theme.get(scope).bg;
        let cells = row.iter().filter(|cell| Some(cell.bg) == bg);
        words(&cells.map(|cell| cell.symbol()).collect::<String>())
    };

    assert_eq!(
        [
            scope::UI_TABLE_COLUMN_CURSOR,
            scope::DIFF_DATA_CELL_REMOVED,
            scope::DIFF_DATA_CELL_ADDED,
        ]
        .map(text_on),
        ["r3c23r3c23", "old", "new"],
    );
}

/// The columns rest while the cursor moves among the ones that show whole, and
/// scroll by as many as bring its column in where it leaves them.
#[test]
fn the_column_keys_scroll_a_table_diff_past_its_edges() {
    let [head, work] = wide_texts();
    let file = ("data/wide.csv", &*head, &*work);
    let mut h = diff_in(TestHarness::with_size(80, 12), file);
    let shown = ["End", "1 1 h", "h", "Home", "1 0 l", "l", "l", "l"].map(|keys| {
        h.type_keys(keys);
        let [header, _] = head_and_first_pair(&mut h);
        let mut whole = header.split(' ').filter(|name| name.starts_with("col"));
        [whole.next(), whole.next_back()]
            .map(|name| &name.expect("a column at each end")[3..])
            .join("-")
    });

    assert_eq!(
        shown,
        [
            "13-24", "13-24", "12-23", "01-11", "01-11", "02-13", "02-13", "03-14"
        ],
    );
}

/// A pane with room for every column shows them all wherever the cursor is,
/// also once it grows to that width, and a pane a cell short of it scrolls to
/// the last one.
#[test]
fn a_table_diff_that_fits_its_pane_shows_every_column() {
    let shown = [
        (TestHarness::with_size(70, 30), [70, 71]),
        (pixel_harness(72, 40, ""), [72, 73]),
    ]
    .map(|(h, widths)| {
        let mut h = diff_in(h, SALES_FILE);
        h.type_keys("End");
        widths.map(|width| {
            h.resize(width, 30);
            head_and_first_pair(&mut h)[0].clone()
        })
    });

    let rest = "date region \u{25cf} product qty \u{25cf} revenue \u{25cf} rep \u{25cf}";
    let ends = [rest.to_string(), format!("order_id key {rest}")];
    assert_eq!(shown, [ends.clone(), ends]);
}

/// A column wider than the pane shows cut to it while the cursor is on it, as
/// the first column.
#[test]
fn a_column_wider_than_the_pane_shows_cut_under_the_cursor() {
    let letters = "abcdefghijklmnopqrstuvwxyz";
    let [head, work] =
        ["0", "1"].map(|n| format!("id,note_{letters},n\n7,{letters}{letters},{n}\n"));
    let shown = [TestHarness::with_size(30, 12), pixel_harness(30, 40, "")].map(|h| {
        let mut h = diff_in(h, ("data/note.csv", &head, &work));
        ["Home", "l", "l"].map(|keys| {
            h.type_keys(keys);
            head_and_first_pair(&mut h).join(" / ")
        })
    });

    assert_eq!(
        shown,
        [
            [
                "id key note_abcdefghijkl\u{2026} / \u{258c} 1 7 abcdefghijklmnopq\u{2026}",
                "note_abcdefghijklmnopqrs\u{2026} / \u{258c} 1 abcdefghijklmnopqrstuvwx\u{2026}",
                "n \u{25cf} / \u{258c} 1 1",
            ],
            [
                "id key / 1 7",
                "note_abcdefghijklmnop\u{2026} / 1 abcdefghijklmnopqrstu\u{2026}",
                "n \u{25cf} / 1 1",
            ],
        ],
    );
}

#[test]
fn the_table_diff_paints_in_cells() {
    let mut h = sales_diff();
    h.assert_snapshot("data_diff_table_cells");
}

#[test]
fn the_walk_visits_seven_changes_in_row_order() {
    let mut h = drawn_diff(160, 40);
    let (pairs, columns): (Vec<usize>, Vec<usize>) =
        (0..7).map(|_| walk_to(&mut h, "] g").0).unzip();
    assert_eq!(
        (pairs, columns),
        (vec![3, 5, 7, 11, 15, 20, 21], vec![4, 4, 2, 6, 6, 6, 6])
    );
}

#[test]
fn the_walk_wraps_when_wrap_is_set() {
    let mut h = drawn_diff(160, 40);
    let wrapped = [walk_to(&mut h, "[ g"), walk_to(&mut h, "] g")];
    h.stoat.change_walk_wrap = false;
    let stopped = [walk_to(&mut h, "[ g"), walk_to(&mut h, "G ] g")];

    let said = |text: &str| Some(text.to_string());
    assert_eq!(
        (wrapped, stopped),
        (
            [((21, 0), said("wrapped")), ((3, 4), said("wrapped"))],
            [
                ((3, 4), said("no more changes")),
                ((21, 4), said("no more changes"))
            ],
        )
    );
}

#[test]
fn a_count_walks_that_many_changes() {
    let mut h = drawn_diff(160, 40);
    assert_eq!(walk_to(&mut h, "3 ] g"), ((7, 2), None));
}

#[test]
fn the_walk_keys_bind_outside_a_repository() {
    let mut h = drawn_diff(160, 40);
    h.stoat.active_workspace_mut().repo_root = None;
    let cursors =
        ["] g", "] h", "space g n", "[ g", "[ h", "space g p"].map(|keys| walk_to(&mut h, keys).0);
    assert_eq!(cursors, [(3, 4), (5, 4), (7, 2), (5, 2), (3, 4), (21, 4)]);
}

#[test]
fn the_side_buttons_walk_the_changes() {
    let mut h = drawn_diff(160, 40);
    let cursors = [
        IpcMouseButton::Back,
        IpcMouseButton::Back,
        IpcMouseButton::Forward,
    ]
    .map(|button| {
        h.stoat
            .handle_window_ipc(WindowIpc::Event(WindowIpcEvent::Mouse {
                window: 0,
                kind: MouseKind::Press(button),
                col: 0,
                row: 0,
                mods: 0,
            }));
        place(&h).0
    });
    assert_eq!(cursors, [(3, 4), (5, 4), (3, 4)]);
}

#[test]
fn the_status_row_reads_the_change_and_the_counts() {
    let mut h = drawn_diff(160, 40);
    let off = status_halves(&mut h);
    h.type_keys("] g");
    let first = status_halves(&mut h);
    h.type_keys("] g ] g");
    let third = status_halves(&mut h);

    let halves = |walk: &str, place: &str| {
        let lead = format!(" vs HEAD \u{b7} table diff  {walk} ");
        let name = " NOR  repo data/sales.csv ";
        (
            format!("{lead:<60} +2 \u{2212}2 ~4 cells "),
            format!("{name:<width$}{place}", width = 82 - place.chars().count()),
        )
    };
    assert_eq!(
        [off, first, third],
        [
            halves("change - / 7", " row 1 \u{b7} order_id"),
            halves("change 1 / 7", " row 4 \u{b7} qty"),
            halves("change 3 / 7", " row 7 \u{b7} region"),
        ]
    );
}

/// A diff whose one change is a cell reads that count alone.
#[test]
fn a_diff_of_one_changed_cell_reads_its_count_alone() {
    let mut h = drawn_diff(160, 40);
    set_text(
        &h,
        &SALES_HEAD.replace(
            "10241,2026-10-13,west,stoat tee,6,",
            "10241,2026-10-13,west,stoat tee,7,",
        ),
    );
    h.settle();
    let (base, _) = status_halves(&mut h);

    let lead = " vs HEAD \u{b7} table diff  change 1 / 1 ";
    assert_eq!(base, format!("{lead:<67} ~1 cell "));
}

#[test]
fn a_diff_with_no_changes_reads_no_counts() {
    let mut h = drawn_diff(160, 40);
    set_text(&h, SALES_HEAD);
    h.settle();
    let (base, _) = status_halves(&mut h);

    assert_eq!(
        (base, walk_to(&mut h, "] g")),
        (
            format!("{:<76}", " vs HEAD \u{b7} table diff  change - / 0 "),
            ((0, 0), Some("no more changes".to_string())),
        )
    );
}

#[test]
fn the_counts_take_their_status_colors() {
    let h = drawn_diff(160, 40);
    assert_eq!(
        ["+2", "\u{2212}2", "~4 cells"].map(|text| status_fgs(&h, text)),
        [
            vec![Color::Rgb(0x8f, 0xd1, 0x8a)],
            vec![Color::Rgb(0xf2, 0x77, 0x7f)],
            vec![Color::Rgb(0x7f, 0xb0, 0xff)],
        ]
    );
}

#[test]
fn a_narrow_status_row_reads_the_status_after_the_name() {
    let mut h = sales_grid(99, 30);
    toggle(&mut h);
    h.snapshot();
    let left = " NOR  repo data/sales.csv  vs HEAD \u{b7} table diff  change - / 7  +2 \u{2212}2 \
                ~4 cells ";
    assert_eq!(status_row(&h), format!("{left:<81} row 1 \u{b7} order_id"));
}

/// Enter closes the diff onto the grid it covered, with the grid's cursor on
/// the working record of the cursor's pair and on the cursor's column.
#[test]
fn enter_lands_the_grid_on_the_working_cell() {
    let mut h = sales_diff();
    let grid = covered(&h);
    assert_eq!(
        (
            entered(&mut h, "] g"),
            h.stoat.active_workspace().data_diffs.len()
        ),
        ((grid, Some((3, 4))), 0),
    );
}

/// A pair the working text drops lands on the working record of the pair
/// below it, the row of 10247.
#[test]
fn enter_on_a_removed_row_lands_below_it() {
    let mut h = sales_diff();
    assert_eq!(entered(&mut h, "] g ] g").1, Some((5, 4)));
}

/// A dropped pair with no working row below it lands on the working text's
/// last record.
#[test]
fn enter_on_a_removed_last_row_lands_on_the_last_record() {
    let mut h = sales_diff();
    set_text(
        &h,
        &SALES_HEAD.replace("10260,2026-10-20,south,burrow mat,12,462.00,rue\n", ""),
    );
    h.settle();
    assert_eq!(entered(&mut h, "G").1, Some((18, 0)));
}

/// Under a query that sorts the rows and picks the columns, the grid's cursor
/// still lands on the working record's cell.
#[test]
fn enter_on_a_queried_grid_lands_on_the_record_cell() {
    let mut h = sales_grid(160, 40);
    run_query(&mut h, "sort {-order_id}\nselect {order_id, qty, revenue}");
    toggle(&mut h);
    assert_eq!(entered(&mut h, "] g").1, Some((16, 1)));
}

/// A column the working text drops lands on the grid's first column.
#[test]
fn enter_on_a_removed_column_lands_on_the_first_column() {
    let mut h = sales_diff();
    let text: String = SALES_WORK
        .lines()
        .map(|line| format!("{}\n", line.rsplit_once(',').expect("a comma").0))
        .collect();
    set_text(&h, &text);
    h.settle();
    assert_eq!(entered(&mut h, "j j end").1, Some((2, 0)));
}

/// Enter closes the diff as its toggle does, so a revision named over the
/// diff goes with it, and the frame repaints.
#[test]
fn enter_drops_a_revision_base() {
    let mut h = sales_diff();
    rebase(&mut h);
    let named = revision(&h);
    let effect = action_handlers::dispatch(&mut h.stoat, &DataDiffOpen);
    assert_eq!(
        (named, effect, h.stoat.current_view(), revision(&h)),
        (
            Some("base0".to_string()),
            UpdateEffect::Redraw,
            Some("table"),
            None
        ),
    );
}

/// The data chord turns the file to Text, and its text diff takes the pane,
/// widened over the tab, with the Table Diff gone.
#[test]
fn the_data_chord_swaps_the_table_diff_for_the_text_diff() {
    let mut h = sales_diff();
    h.type_keys("space T t");
    h.settle_diff_jobs();

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            h.stoat.current_view(),
            shown(&h),
            ws.panes.widened().is_some(),
            ws.data_diffs.len(),
        ),
        (Some("diff"), Some(Presentation::Text), true, 0),
    );
}

/// A second chord turns the file back to Data View, and the Table Diff opens
/// again over the grid it covered before.
#[test]
fn the_data_chord_returns_from_the_text_diff() {
    let mut h = sales_diff();
    let grid = covered(&h);
    h.type_keys("space T t");
    h.settle_diff_jobs();
    h.type_keys("space T t");
    h.settle();

    assert_eq!(
        (
            h.stoat.current_view(),
            shown(&h),
            covered(&h),
            h.stoat.active_workspace().panes.widened().is_some(),
        ),
        (Some("data_diff"), Some(Presentation::DataView), grid, true),
    );
}

/// A revision named over the Table Diff stays through both swaps, so each
/// view diffs against it.
#[test]
fn the_data_chord_keeps_a_revision_base() {
    let mut h = sales_diff();
    rebase(&mut h);
    h.type_keys("space T t");
    h.settle_diff_jobs();
    let text = (h.stoat.current_view(), revision(&h), text_base(&h));
    h.type_keys("space T t");
    h.settle();

    assert_eq!(
        (text, h.stoat.current_view(), revision(&h), counts(&h)),
        (
            (
                Some("diff"),
                Some("base0".to_string()),
                Some(SALES_WORK.to_string())
            ),
            Some("data_diff"),
            Some("base0".to_string()),
            Some((0, 0, 0, 0)),
        ),
    );
}

/// The text command swaps the Table Diff for the text diff, and the data
/// command swaps back, each repainting the frame.
#[test]
fn the_presentation_commands_swap_the_diffs() {
    let mut h = sales_diff();
    let to_text = action_handlers::dispatch(&mut h.stoat, &ShowText);
    h.settle_diff_jobs();
    let text = h.stoat.current_view();
    let to_data = action_handlers::dispatch(&mut h.stoat, &ShowDataView);
    h.settle();

    assert_eq!(
        (to_text, text, to_data, h.stoat.current_view()),
        (
            UpdateEffect::Redraw,
            Some("diff"),
            UpdateEffect::Redraw,
            Some("data_diff")
        ),
    );
}

/// The data chord swaps a JSON file's Structured Diff for its text diff and
/// back, as it swaps a table file's Table Diff.
#[test]
fn the_data_chord_swaps_a_structured_file_s_diffs() {
    let file = ("data/a.json", "{\"a\": 1}\n", "{\"a\": 2}\n");
    let mut h = grid_in(TestHarness::with_size(160, 40), file);
    toggle(&mut h);
    let opened = (h.stoat.current_view(), shown(&h));
    h.type_keys("space T t");
    h.settle_diff_jobs();
    let text = (h.stoat.current_view(), shown(&h));
    h.type_keys("space T t");
    h.settle();

    assert_eq!(
        [opened, text, (h.stoat.current_view(), shown(&h))],
        [
            (Some("data_diff"), Some(Presentation::DataView)),
            (Some("diff"), Some(Presentation::Text)),
            (Some("data_diff"), Some(Presentation::DataView)),
        ],
    );
}

#[test]
fn the_diff_toggle_on_structured_text_opens_the_structured_diff() {
    let mut h = settings_diff();
    let halves = tree_halves(&mut h, "line_numbers");

    assert_eq!(
        (h.stoat.current_view(), halves, status_walk(&h), place(&h)),
        (
            Some("data_diff"),
            (
                "\u{258c} 4\u{2502} \"line_numbers\": \"absolute\",".to_string(),
                "\u{258c} 4\u{2502} \"line_numbers\": \"relative\",".to_string(),
            ),
            "change - / 6".to_string(),
            ((0, 0), 0, 38),
        ),
    );
}

/// The walk lands on the rows of the two changed values, the removed and the
/// added panel, the added key, and the removed key, then goes round.
#[test]
fn the_walk_visits_six_changes() {
    let mut h = settings_diff();
    let walked: Vec<(usize, Option<String>, String)> = (0..7)
        .map(|_| {
            let ((row, _), said) = walk_to(&mut h, "] g");
            h.snapshot();
            (row, said, status_walk(&h))
        })
        .collect();

    let step = |row: usize, said: Option<&str>, at: usize| {
        (row, said.map(str::to_string), format!("change {at} / 6"))
    };
    assert_eq!(
        walked,
        [
            step(3, None, 1),
            step(8, None, 2),
            step(9, None, 3),
            step(10, None, 4),
            step(14, None, 5),
            step(16, None, 6),
            step(3, Some("wrapped"), 1),
        ],
    );
}

#[test]
fn the_structured_diff_paints_in_cells() {
    let mut h = settings_diff();
    h.assert_snapshot("data_diff_tree_cells");
}

/// The walk scrolls the body as little as shows the change it lands on, and
/// the body draws its rows from the scroll on.
#[test]
fn the_walk_scrolls_the_structured_diff() {
    let mut h = grid_in(TestHarness::with_size(160, 12), SETTINGS_FILE);
    toggle(&mut h);
    h.snapshot();
    h.type_keys("6 ] g");
    h.snapshot();
    let area = focused_area(&h);
    let rendered = h.rendered_text();
    let rows: Vec<String> = rendered
        .lines()
        .skip(usize::from(area.y) + 1)
        .take(usize::from(area.height) - 1)
        .map(words)
        .collect();

    assert_eq!(
        (place(&h), rows.first(), rows.last()),
        (
            ((16, 0), 7, 10),
            Some(&"13\u{2502} \"panels\": [ \u{2502} 13\u{2502} \"panels\": [".to_string()),
            Some(&"\u{258c} 20\u{2502} \"telemetry\": false \u{2502}".to_string()),
        ),
    );
}

/// Six unchanged keys between the editor's changes fold into one hatched row
/// on each side. Its caption run counts them and gives the side's lines, from
/// the column where a row's text starts.
#[test]
fn a_fold_row_names_its_keys_and_lines() {
    let mut h = settings_diff();
    let label = "\u{22ef} 6 unchanged keys \u{b7} 6\u{2013}11";
    let [divider] = divider_columns(&mut h, "matched on")[..] else {
        panic!("one divider on the strip");
    };
    let divider = u16::try_from(divider).expect("a column");
    let area = focused_area(&h);
    let y = area.y + 6;

    let caption = h.stoat.theme.type_scale(TypeRole::Caption);
    let muted = fg(&h, scope::UI_TEXT_MUTED);
    let run = |x: u16| {
        let at = (i32::from(x) + 7, i32::from(y));
        (at, caption, muted, label.to_string())
    };
    let hatches: Vec<Rect> = hatched_rects(&h)
        .into_iter()
        .map(|(rect, ..)| rect)
        .filter(|rect| rect.y == y)
        .collect();

    assert_eq!(
        (
            hatches,
            runs_with(&h, "unchanged"),
            tree_halves(&mut h, "unchanged")
        ),
        (
            vec![
                Rect::new(area.x, y, divider - area.x, 1),
                Rect::new(divider + 1, y, area.right() - divider - 1, 1),
            ],
            vec![run(area.x), run(divider + 1)],
            (label.to_string(), label.to_string()),
        ),
    );
}

/// A fold reads each side's own lines, and a narrow diff draws its working
/// half.
#[test]
fn a_fold_reads_each_side_s_lines() {
    let head = record(&(1..=12).collect::<Vec<u32>>());
    let work = head
        .replacen("  \"b\"", "  \"x\": 0,\n  \"b\"", 1)
        .replacen("12\n", "99\n", 1);
    let open = |width: u16| {
        let file = ("config/keys.json", head.as_str(), work.as_str());
        let mut h = grid_in(TestHarness::with_size(width, 30), file);
        toggle(&mut h);
        h
    };
    let narrow: Vec<String> = rows_with(&mut open(70), "unchanged")
        .iter()
        .map(|(_, row)| words(row))
        .collect();

    let label = |lines: &str| format!("\u{22ef} 8 unchanged keys \u{b7} {lines}");
    assert_eq!(
        (tree_halves(&mut open(160), "unchanged"), narrow),
        (
            (label("4\u{2013}11"), label("5\u{2013}12")),
            vec![label("5\u{2013}12")]
        ),
    );
}

/// A fold over a list's elements counts items, and one over lines where no
/// node starts counts its lines.
#[test]
fn a_fold_with_no_keys_counts_items_or_lines() {
    let list = |last: u32| {
        format!("{{\n  \"a\": [\n    1,\n    2,\n    3,\n    4,\n    5,\n    {last}\n  ]\n}}\n")
    };
    let notes = |value: u32| {
        let notes = "  // note\n".repeat(5);
        format!("{{\n  \"a\": {value},\n{notes}  \"b\": {value}\n}}\n")
    };
    let label = |path: &str, head: String, work: String| {
        let mut h = grid_in(TestHarness::with_size(160, 40), (path, &head, &work));
        toggle(&mut h);
        tree_halves(&mut h, "unchanged").1
    };

    assert_eq!(
        [
            label("config/list.json", list(6), list(7)),
            label("config/notes.jsonc", notes(1), notes(2)),
        ],
        [
            "\u{22ef} 4 unchanged items \u{b7} 3\u{2013}6",
            "\u{22ef} 3 unchanged lines \u{b7} 4\u{2013}6",
        ],
    );
}

/// Enter on a fold shows its rows in its place, with the cursor on the first,
/// and the frame repaints.
#[test]
fn enter_on_a_fold_opens_it() {
    let mut h = settings_diff();
    h.type_keys("5 j");
    let effect = action_handlers::dispatch(&mut h.stoat, &DataDiffOpen);
    let entries = h
        .stoat
        .active_workspace()
        .focused_data_diff()
        .expect("the diff")
        .shown()
        .len();

    let scrolloff = "6\u{2502} \"scrolloff\": 3,".to_string();
    assert_eq!(
        (
            effect,
            place(&h),
            entries,
            tree_halves(&mut h, "\"scrolloff\""),
            rows_with(&mut h, "unchanged")
        ),
        (
            UpdateEffect::Redraw,
            ((5, 0), 0, 38),
            23,
            (scrolloff.clone(), scrolloff),
            Vec::new()
        ),
    );
}

/// The cursor goes no further down than the last shown entry, since a closed
/// fold shows its rows as one.
#[test]
fn the_cursor_stops_on_the_last_shown_entry() {
    let mut h = settings_diff();
    h.type_keys("G");
    assert_eq!(place(&h), ((17, 0), 0, 38));
}

/// The cursor's row below a fold lights its line numbers, as the shown entry
/// the cursor stands on.
#[test]
fn the_cursor_row_below_a_fold_lights_its_numbers() {
    let mut h = settings_diff();
    h.type_keys("8 j");
    let area = focused_area(&h);
    let buf = h.stoat.render();
    let [text, muted] = [scope::UI_TEXT, scope::UI_TEXT_MUTED].map(|scope| {
        let [r, g, b] = fg(&h, scope);
        Color::Rgb(r, g, b)
    });
    let number = |y: u16| buf[(area.x + 4, y)].fg;
    assert_eq!([number(area.y + 8), number(area.y + 9)], [muted, text]);
}

/// A narrow half clips a fold's words at its end, and a half with no room past
/// its numbers draws none.
#[test]
fn a_narrow_half_clips_a_fold_s_words() {
    let fold_runs = |width: u16| {
        let mut h = grid_in(TestHarness::with_size(width, 30), SETTINGS_FILE);
        toggle(&mut h);
        h.snapshot();
        let row = i32::from(focused_area(&h).y) + 6;
        let runs = placed(&h)
            .into_iter()
            .filter_map(|(_, command)| match command {
                Command::TextRun(run) if i32::from(run.row) / 16 == row => Some(run.text),
                _ => None,
            });
        runs.collect::<Vec<String>>()
    };
    assert_eq!(
        [fold_runs(18), fold_runs(7)],
        [vec!["\u{22ef} 6 unchang".to_string()], Vec::new()],
    );
}

/// The cursor on a fold draws its words in the text color, as the cursor's
/// row draws its line numbers.
#[test]
fn the_cursor_on_a_fold_lights_its_words() {
    let mut h = settings_diff();
    h.type_keys("5 j");
    h.snapshot();
    let colors: Vec<[u8; 3]> = runs_with(&h, "unchanged")
        .into_iter()
        .map(|(_, _, color, _)| color)
        .collect();
    assert_eq!(colors, [fg(&h, scope::UI_TEXT); 2]);
}

/// With no scene a fold's words go muted in the cells over its hatch, and no
/// run draws them.
#[test]
fn a_fold_row_writes_its_words_in_cells_without_a_scene() {
    let mut h = TestHarness::with_size(160, 40);
    h.stoat.stoatty = false;
    let mut h = grid_in(h, SETTINGS_FILE);
    toggle(&mut h);
    h.snapshot();
    let area = focused_area(&h);
    let first = {
        let buf = h.stoat.render();
        let cell = &buf[(area.x + 7, area.y + 6)];
        (cell.symbol().to_string(), cell.fg)
    };

    let [r, g, b] = fg(&h, scope::UI_TEXT_MUTED);
    let label = "\u{22ef} 6 unchanged keys \u{b7} 6\u{2013}11".to_string();
    assert_eq!(
        (
            first,
            tree_halves(&mut h, "unchanged"),
            runs_with(&h, "unchanged")
        ),
        (
            ("\u{22ef}".to_string(), Color::Rgb(r, g, b)),
            (label.clone(), label),
            Vec::new()
        ),
    );
}

/// The editor under a Structured Diff waits in normal mode and comes back in
/// it when q closes the diff, with no chord left open from the toggle.
#[test]
fn the_covered_editor_waits_and_comes_back_in_normal_mode() {
    let mut h = settings_diff();
    let View::Editor(editor) = covered(&h) else {
        panic!("a covered editor");
    };
    let waiting = h.stoat.active_workspace().editors[editor].mode.clone();
    h.type_keys("q");
    h.settle();

    assert_eq!(
        (
            waiting.as_str(),
            h.stoat.current_view(),
            h.stoat.focused_mode()
        ),
        ("normal", Some("file"), "normal"),
    );
}

/// The base half of the status row reads the walk and the counts of added
/// and removed entries and changed values, and the working half ends in the
/// path of the cursor's node.
#[test]
fn the_status_row_shows_the_cursor_s_path() {
    let mut h = settings_diff();
    h.type_keys("] g");
    let lead = " vs HEAD \u{b7} structured diff  change 1 / 6 ";
    let name = " NOR  repo config/settings.json ";
    let place = " $.editor.line_numbers";
    assert_eq!(
        status_halves(&mut h),
        (
            format!("{lead:<66} +2 \u{2212}2 ~2 "),
            format!("{name:<width$}{place}", width = 82 - place.chars().count()),
        ),
    );
}

/// On a key the working text drops the path is the base node's, and a diff
/// that adds nothing reads only its removed and changed counts.
#[test]
fn the_status_row_shows_a_removed_key_s_path() {
    let mut h = settings_diff();
    let work = SETTINGS_HEAD
        .replace("absolute", "relative")
        .replace("  },\n  \"telemetry\": false\n", "  }\n");
    let buffer = h
        .stoat
        .active_workspace()
        .focused_data_diff()
        .expect("the diff")
        .buffer;
    replace(&h, buffer, &work);
    h.settle();
    h.type_keys("2 ] g");

    let lead = " vs HEAD \u{b7} structured diff  change 2 / 2 ";
    let name = " NOR  repo config/settings.json ";
    let place = " $.telemetry";
    assert_eq!(
        status_halves(&mut h),
        (
            format!("{lead:<69} \u{2212}1 ~1 "),
            format!("{name:<width$}{place}", width = 82 - place.chars().count()),
        ),
    );
}

/// The lead gives a Structured Diff's kind before its read lands, with no
/// walk, counts, or path.
#[test]
fn a_pending_structured_diff_shows_its_kind() {
    let mut h = settings_diff();
    h.stoat
        .active_workspace_mut()
        .focused_data_diff_mut()
        .expect("the diff")
        .body = DataDiffBody::Pending;
    h.stoat.paint_generation += 1;
    assert_eq!(
        status_halves(&mut h),
        (
            format!("{:<76}", " vs HEAD \u{b7} structured diff "),
            " NOR  repo config/settings.json".to_string(),
        ),
    );
}

/// Enter closes the diff onto the editor it covered, with the editor's cursor
/// on the opening quote of the changed value under the diff's cursor.
#[test]
fn enter_lands_the_editor_on_the_value() {
    let mut h = settings_diff();
    h.type_keys("] g enter");
    h.settle();
    assert_eq!(
        (
            h.stoat.current_view(),
            editor::focused_cursor_point(&mut h.stoat)
        ),
        (Some("file"), Point::new(3, 20)),
    );
}

/// A value below the rows the editor showed lands centered, as a jump lands.
#[test]
fn enter_centers_a_value_below_the_editor_s_rows() {
    let mut h = grid_in(TestHarness::with_size(160, 12), SETTINGS_FILE);
    toggle(&mut h);
    h.type_keys("4 ] g enter");
    h.snapshot();
    let point = editor::focused_cursor_point(&mut h.stoat);
    let editor = app::focused_editor_mut(&mut h.stoat).expect("the editor");
    let viewport = editor.viewport_rows.expect("a painted editor");

    assert_eq!(
        (point, editor.scroll_row),
        (Point::new(14, 4), 14 - (viewport - 1) / 2),
    );
}

/// A value in a container the reader folded lands with that fold open, and so in
/// the place it has in the open text.
#[test]
fn enter_opens_the_fold_over_the_value() {
    let landed = ["", "g g z a g g"].map(|fold| {
        let mut h = grid_in(TestHarness::with_size(160, 12), SETTINGS_FILE);
        h.type_keys(fold);
        toggle(&mut h);
        h.type_keys("4 ] g enter");
        h.snapshot();
        let point = editor::focused_cursor_point(&mut h.stoat);
        let editor = app::focused_editor_mut(&mut h.stoat).expect("the editor");
        (point, editor.scroll_row, editor.display_map.line_count())
    });

    assert_eq!(landed[1], landed[0]);
}

/// The diff toggle on a structured file shown as Text opens its text diff.
#[test]
fn the_toggle_on_structured_text_shown_as_text_opens_the_text_diff() {
    let mut h = grid_in(TestHarness::with_size(160, 40), SETTINGS_FILE);
    h.type_keys("space T t");
    h.settle();
    let before = shown(&h);
    toggle(&mut h);

    assert_eq!(
        (before, h.stoat.current_view()),
        (Some(Presentation::Text), Some("diff")),
    );
}

/// A Structured Diff has one column, so the column keys rest while the row
/// keys move.
#[test]
fn the_column_keys_rest_on_a_structured_diff() {
    let mut h = settings_diff();
    let moved = ["l l", "j", "h"].map(|keys| {
        h.type_keys(keys);
        place(&h).0
    });
    assert_eq!(moved, [(0, 0), (1, 0), (1, 0)]);
}

/// The diff toggle on a structured file's text diff closes the text diff,
/// though the file presents as Data View, since that editor already shows a
/// change.
#[test]
fn the_toggle_on_a_structured_text_diff_closes_it() {
    let mut h = settings_diff();
    h.type_keys("ctrl-t");
    h.settle_diff_jobs();
    h.type_keys("ctrl-t");
    h.settle();
    let text = (h.stoat.current_view(), shown(&h));
    toggle(&mut h);

    assert_eq!(
        (
            text,
            h.stoat.current_view(),
            h.stoat.active_workspace().data_diffs.len()
        ),
        (
            (Some("diff"), Some(Presentation::DataView)),
            Some("file"),
            0
        ),
    );
}

/// A line that an entry only one text holds faces a hatched half, and a line
/// of a value that the other text holds on fewer lines faces a blank one.
#[test]
fn only_a_lone_entry_s_line_faces_a_hatched_half() {
    let head = "{\n  \"a\": [1, 2],\n  \"b\": 1,\n  \"c\": 3\n}\n";
    let work = "{\n  \"a\": [\n    1,\n    2\n  ],\n  \"c\": 3\n}\n";
    let mut h = grid_in(TestHarness::with_size(160, 40), ("data/a.json", head, work));
    toggle(&mut h);
    h.snapshot();
    let area = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).area
    };
    let divider = review::diff_divider_x(area).expect("two halves");
    let absent = h.stoat.theme.get(scope::DIFF_ABSENT);
    let removed = row_of(&h, "\"b\"");

    let working = Rect::new(divider + 1, removed, area.right() - divider - 1, 1);
    assert_eq!(
        hatched_rects(&h),
        vec![(
            working,
            style_rgb(absent.bg).expect("an rgb fill"),
            style_rgb(absent.fg).expect("an rgb hatch"),
        )],
    );
}

/// One column draws each row's working line, or its base line on a row that
/// the working text lacks. A strip too narrow for its counts drops the words
/// before the key chip.
#[test]
fn a_narrow_structured_diff_draws_the_working_side() {
    let mut h = grid_in(TestHarness::with_size(70, 30), SETTINGS_FILE);
    toggle(&mut h);
    let shown = ["line_numbers", "modal", "popout"].map(|text| {
        let rows = rows_with(&mut h, text);
        rows.iter().map(|(_, row)| words(row)).collect::<Vec<_>>()
    });
    let strip = {
        let rendered = h.rendered_text();
        let y = usize::from(focused_area(&h).y);
        rendered.lines().nth(y).map(words)
    };

    let line = |text: &str| vec![text.to_string()];
    assert_eq!(
        (shown, divider_columns(&mut h, "\"theme\""), strip),
        (
            [
                line("\u{258c} 4\u{2502} \"line_numbers\": \"relative\","),
                line(
                    "\u{258c} 15\u{2502} { \"role\": \"modal\", \"radius\": 6, \"shadow\": \"drop\" }"
                ),
                line(
                    "\u{258c} 15\u{2502} { \"role\": \"popout\", \"radius\": 1, \"shadow\": \"overhang\" }"
                ),
            ],
            vec![5],
            Some("config/settings.json role +2 keys \u{2212}2 keys ~2 values".to_string()),
        ),
    );
}

/// In cells each token draws in its kind's color, and a changed value keeps
/// its tokens' colors over the tint's fill.
#[test]
fn a_cell_row_draws_its_tokens_over_their_tints() {
    let mut h = pixel_harness(160, 40, "");
    h.stoat.stoatty = false;
    let mut h = diff_in(h, SETTINGS_FILE);
    let rows = rows_with(&mut h, "line_numbers");
    let [(y, row)] = rows.as_slice() else {
        panic!("one row holds the key: {rows:?}");
    };
    let start = row.chars().position(|c| c == '"').expect("the key's quote");
    let rgb = |[r, g, b]: [u8; 3]| Color::Rgb(r, g, b);
    let [key_quote, key, punct, string_quote, string, ..] = TOKENS.map(rgb);
    let [text, tint] = [fg(&h, scope::UI_TEXT), CELL_REMOVED].map(rgb);

    let buf = h.rendered_buffer();
    let column = |at: usize| u16::try_from(at).expect("a column");
    let mut cells: Vec<(Color, bool)> = (start..start + "\"line_numbers\": \"absolute\",".len())
        .map(|x| {
            let cell = &buf[(column(x), column(*y))];
            (cell.fg, cell.bg == tint)
        })
        .collect();
    cells.dedup();

    assert_eq!(
        cells,
        [
            (key_quote, false),
            (key, false),
            (key_quote, false),
            (punct, false),
            (text, false),
            (string_quote, true),
            (string, true),
            (string_quote, true),
            (punct, false),
        ],
    );
}

/// A Structured Diff on a terminal that draws pixel rows draws every mark as
/// a bar or a run, so the frame's cells under the pane stay blank.
#[test]
fn a_structured_diff_on_a_pixel_terminal_writes_no_cell() {
    let written = written_rows(&mut settings_diff_in_pixels());
    assert_eq!(written, Vec::<String>::new());
}

/// From the Island's top, the strip fills 24 px with the Structured Diff's
/// words on it and its 1 px rule after it, and the divider parts the halves
/// down the whole Island. The first row stands at 29 px with each half's 1 px
/// rule 45 px in, and the body takes the 18 px rows that fit whole under it.
#[test]
fn the_first_row_stands_29_px_below_the_island_top() {
    let h = settings_diff_in_pixels();
    let m = marks(&h, focused_area(&h));
    let [width, height] = m.size;
    let working = (width - 1) / 2 + 1;
    let boxes = |color: [u8; 3]| -> Vec<_> {
        m.bars
            .iter()
            .filter(|bar| bar.color == color && bar.hatch.is_none() && bar.y < 29 + 18)
            .map(|bar| (bar.x, bar.y, bar.width, bar.height, bar.radius, bar.corners))
            .collect()
    };

    assert_eq!(
        (
            [STRIP, STRIP_RULE, HAIRLINE].map(boxes),
            m.texts_on(3),
            m.texts_on(29),
            i32::from(place(&h).2),
        ),
        (
            [
                vec![(0, 0, width, 24, 6, 3)],
                vec![
                    (0, 24, width, 1, 0, 0),
                    (45, 29, 1, 18, 0, 0),
                    (working + 45, 29, 1, 18, 0, 0),
                ],
                vec![(working - 1, 0, 1, height, 0, 0)],
            ],
            vec![
                "arrays matched on",
                "role",
                "+2 keys",
                "\u{2212}2 keys",
                "~2 values",
                "config/",
                "settings",
                ".json",
            ],
            vec!["1", "{", "1", "{"],
            (height - 29) / 18,
        ),
    );
}

/// Each half numbers its lines in small type flush right 37 px from the
/// half's left, muted but on the cursor's row.
#[test]
fn the_line_numbers_end_at_37_px_and_light_on_the_cursor_row() {
    let h = settings_diff_in_pixels();
    let m = marks(&h, focused_area(&h));
    let working = (m.size[0] - 1) / 2 + 1;
    let small = h.stoat.theme.type_scale(TypeRole::Small);
    let [text, muted] = [scope::UI_TEXT, scope::UI_TEXT_MUTED].map(|scope| fg(&h, scope));
    let numbers: Vec<_> = m
        .runs
        .iter()
        .filter(|run| (29..29 + 18 * 2).contains(&run.y))
        .filter(|run| run.x < 45 || (working..working + 45).contains(&run.x))
        .map(|run| (run.text.as_str(), run.end, run.scale, run.color))
        .collect();

    assert_eq!(
        numbers,
        [
            ("1", 37, small, text),
            ("1", working + 37, small, text),
            ("2", 37, small, muted),
            ("2", working + 37, small, muted),
        ],
    );
}

/// A changed value tints its own bytes on each half, 18 px tall with 2 px
/// corners, from 54 px plus the advance of the chars before it and as wide as
/// its chars, each 9 px at the body size.
#[test]
fn a_changed_value_is_tinted_under_its_bytes_alone() {
    let h = settings_diff_in_pixels();
    let m = marks(&h, focused_area(&h));
    let [line_4, line_14] = [3, 8].map(|shown| 29 + 18 * shown);

    assert_eq!(
        tints_on(&m, &[line_4, line_14]),
        [
            (line_4, 54 + 9 * 20, 9 * 10, 18, 2, CELL_REMOVED),
            (line_4, 54 + 9 * 20, 9 * 10, 18, 2, CELL_ADDED),
            (line_14, 54 + 9 * 34, 9, 18, 2, CELL_REMOVED),
            (line_14, 54 + 9 * 34, 9, 18, 2, CELL_ADDED),
        ],
    );
}

/// A comma that moves to another line tints one char on the side that holds
/// it, the working line that gains it and the base line that loses it.
#[test]
fn a_moved_comma_is_tinted_on_its_side() {
    let h = settings_diff_in_pixels();
    let m = marks(&h, focused_area(&h));
    let [working_18, base_19] = [13, 15].map(|shown| 29 + 18 * shown);

    assert_eq!(
        tints_on(&m, &[working_18, base_19]),
        [
            (working_18, 54 + 9 * 29, 9, 18, 2, CELL_ADDED),
            (base_19, 54 + 9 * 3, 9, 18, 2, CELL_REMOVED),
        ],
    );
}

/// A wide char takes two cells of a pixel row, so a value's tint stands the
/// cells of the text before it in, not its chars.
#[test]
fn a_tint_past_a_wide_char_stands_its_cells_in() {
    let file = ("data/t.json", "{\"\u{6771}\": 1}\n", "{\"\u{6771}\": 2}\n");
    let h = diff_in(pixel_harness(160, 40, ""), file);
    let m = marks(&h, focused_area(&h));

    assert_eq!(
        tints_on(&m, &[29]),
        [
            (29, 54 + 9 * 7, 9, 18, 2, CELL_REMOVED),
            (29, 54 + 9 * 7, 9, 18, 2, CELL_ADDED),
        ],
    );
}

/// Each token draws in the board's color for its kind, on a removed row as on
/// any other, and the blanks between tokens draw nothing.
#[test]
fn tokens_draw_in_the_board_colors() {
    let h = settings_diff_in_pixels();
    let m = marks(&h, focused_area(&h));
    let base_text = |shown: i32| {
        m.on_line(29 + 18 * shown)
            .into_iter()
            .filter(|run| (54..(m.size[0] - 1) / 2).contains(&run.x))
            .map(|run| (run.text.as_str(), run.color))
            .collect::<Vec<_>>()
    };
    let [key_quote, key, punct, string_quote, string, number, literal] = TOKENS;
    let keyed = |name| {
        [
            ("\"", key_quote),
            (name, key),
            ("\"", key_quote),
            (":", punct),
        ]
    };

    assert_eq!(
        [base_text(1), base_text(4), base_text(16)],
        [
            vec![
                ("\"", key_quote),
                ("theme", key),
                ("\"", key_quote),
                (":", punct),
                ("\"", string_quote),
                ("ermine_night", string),
                ("\"", string_quote),
                (",", punct),
            ],
            [&keyed("tab_width")[..], &[("4", number), (",", punct)]].concat(),
            [&keyed("telemetry")[..], &[("false", literal)]].concat(),
        ],
    );
}

/// A closed fold hatches both halves of its row and writes its words in muted
/// caption type 60 px into each half.
#[test]
fn the_fold_row_writes_its_caption_60_px_in() {
    let h = settings_diff_in_pixels();
    let m = marks(&h, focused_area(&h));
    let [width, _] = m.size;
    let working = (width - 1) / 2 + 1;
    let row = 29 + 18 * 5;
    let hatched: Vec<_> = m
        .bars
        .iter()
        .filter_map(|bar| Some((bar.y, bar.x, bar.width, bar.color, bar.hatch?)))
        .filter(|&(y, ..)| y == row)
        .collect();
    let words: Vec<_> = m
        .on_line(row)
        .into_iter()
        .map(|run| (run.text.as_str(), run.x, run.scale, run.color))
        .collect();
    let caption = h.stoat.theme.type_scale(TypeRole::Caption);
    let muted = fg(&h, scope::UI_TEXT_MUTED);
    let label = "\u{22ef} 6 unchanged keys \u{b7} 6\u{2013}11";

    assert_eq!(
        (hatched, words),
        (
            vec![
                (row, 0, working - 1, ISLAND, STRIP),
                (row, working, width - working, ISLAND, STRIP),
            ],
            vec![
                (label, 60, caption, muted),
                (label, working + 60, caption, muted)
            ],
        ),
    );
}

/// A pane too narrow for two halves draws one column across its Island, each
/// row's working line or a removed line's base line, and a fold's working
/// words.
#[test]
fn a_narrow_pixel_structured_diff_draws_one_column() {
    let h = diff_in(pixel_harness(80, 40, ""), SETTINGS_FILE);
    let m = marks(&h, focused_area(&h));
    let [width, _] = m.size;
    let row = |shown: i32| 29 + 18 * shown;
    let filled = |color: [u8; 3]| -> Vec<_> {
        m.bars
            .iter()
            .filter(|bar| bar.color == color)
            .map(|bar| (bar.y, bar.x, bar.width, bar.hatch.is_some()))
            .collect()
    };
    let numbers: Vec<String> = m
        .runs
        .iter()
        .filter(|run| run.y >= 29 && run.x < 45)
        .map(|run| run.text.clone())
        .collect();
    let lines = [
        1, 2, 3, 4, 5, 12, 13, 14, 15, 15, 16, 17, 18, 19, 20, 20, 21,
    ];

    assert_eq!(
        (
            [ISLAND, ROW_REMOVED, ROW_ADDED, HAIRLINE].map(filled),
            numbers,
            m.texts_on(row(5)),
        ),
        (
            [
                vec![(row(5), 0, width, true)],
                vec![(row(9), 0, width, false), (row(16), 0, width, false)],
                vec![(row(10), 0, width, false), (row(14), 0, width, false)],
                vec![],
            ],
            lines.map(|line: u32| line.to_string()).to_vec(),
            vec!["\u{22ef} 6 unchanged keys \u{b7} 6\u{2013}11"],
        ),
    );
}

/// A row that one side lacks hatches that side's half, and the other half
/// fills its row in the removed or the added surface.
#[test]
fn a_one_sided_row_faces_a_hatched_half_in_pixels() {
    let h = settings_diff_in_pixels();
    let m = marks(&h, focused_area(&h));
    let [width, _] = m.size;
    let (half, working) = ((width - 1) / 2, (width - 1) / 2 + 1);
    let row = |shown: i32| 29 + 18 * shown;
    let filled = |color: [u8; 3]| -> Vec<_> {
        m.bars
            .iter()
            .filter(|bar| bar.color == color && bar.y != row(5))
            .map(|bar| (bar.y, bar.x, bar.width, bar.hatch.is_some()))
            .collect()
    };
    let base = |shown: i32, hatched: bool| (row(shown), 0, half, hatched);
    let work = |shown: i32, hatched: bool| (row(shown), working, width - working, hatched);

    assert_eq!(
        [ISLAND, ROW_REMOVED, ROW_ADDED].map(filled),
        [
            vec![
                work(9, true),
                base(10, true),
                base(14, true),
                work(16, true)
            ],
            vec![base(9, false), base(16, false)],
            vec![work(10, false), work(14, false)],
        ],
    );
}

/// Each changed half leads with its 3 px lane bar 4 px in, red on the base
/// half and green on the working one, and a half that matches the other
/// draws none.
#[test]
fn each_changed_half_leads_with_its_lane_bar() {
    let h = settings_diff_in_pixels();
    let m = marks(&h, focused_area(&h));
    let working = (m.size[0] - 1) / 2 + 1;
    let lanes = |scope: &str, left: i32, rows: &[i32]| {
        let color = fg(&h, scope);
        let found: Vec<_> = m
            .bars
            .iter()
            .filter(|bar| bar.color == color)
            .map(|bar| (bar.x, bar.y, bar.width, bar.height))
            .collect();
        let expected: Vec<_> = rows
            .iter()
            .map(|shown| (left + 4, 29 + 18 * shown, 3, 18))
            .collect();
        (found, expected)
    };

    let (deleted, base) = lanes(scope::DIFF_DELETED, 0, &[3, 8, 9, 13, 15, 16]);
    let (added, work) = lanes(scope::DIFF_ADDED, working, &[3, 8, 10, 13, 14, 15]);
    assert_eq!((deleted, added), (base, work));
}

/// The cursor on a fold lights its words on both halves.
#[test]
fn the_cursor_on_a_pixel_fold_lights_its_words() {
    let mut h = settings_diff_in_pixels();
    h.type_keys("5 j");
    h.snapshot();
    let m = marks(&h, focused_area(&h));
    let colors: Vec<[u8; 3]> = m
        .on_line(29 + 18 * 5)
        .into_iter()
        .map(|run| run.color)
        .collect();

    assert_eq!(colors, [fg(&h, scope::UI_TEXT); 2]);
}

/// The body takes the rows whose 18 px fit whole in the Island under its
/// 29 px top at any cell height, and records their count as the diff's
/// viewport.
#[test]
fn the_tree_body_takes_the_rows_that_fit_the_island() {
    let mut h = pixel_harness(160, 20, "");
    h.stoat.surface.cell_pixels = Some((9, 16));
    let h = diff_in(h, SETTINGS_FILE);
    let [left, top, width, height] = island(&h, focused_area(&h));
    let mut tops: Vec<i32> = screen_runs(&h)
        .into_iter()
        .map(|run| (run.x - left, run.y - top))
        .filter(|&(x, y)| (0..width).contains(&x) && (29..height).contains(&y))
        .map(|(_, y)| y)
        .collect();
    tops.dedup();
    let rows: Vec<i32> = (0..14).map(|row| 29 + 18 * row).collect();

    assert_eq!((height, place(&h).2, tops), (298, 14, rows));
}

/// A tint wider than its half's room ends with the last char the half draws,
/// as the line's text does, short of the divider.
#[test]
fn a_long_tint_ends_with_the_chars_its_half_draws() {
    let long = "x".repeat(200);
    let head = format!("{{\"a\": \"{long}\"}}\n");
    let work = format!("{{\"a\": \"{long}y\"}}\n");
    let h = diff_in(pixel_harness(160, 40, ""), ("data/a.json", &head, &work));
    let m = marks(&h, focused_area(&h));
    let [width, _] = m.size;
    let half = (width - 1) / 2;
    let text_end = 54 + 9 * ((half - 54) / 9);
    let base_end = m
        .on_line(29)
        .into_iter()
        .filter(|run| run.x < half)
        .map(|run| run.end)
        .max();

    assert_eq!(
        (tints_on(&m, &[29]).first().copied(), base_end),
        (
            Some((29, 54 + 9 * 6, text_end - 54 - 9 * 6, 18, 2, CELL_REMOVED)),
            Some(text_end),
        ),
    );
}

/// A theme whose tint has no fill colors a changed value's text in the
/// tint's color and weight instead, so the change still shows in cells.
#[test]
fn a_tint_with_no_fill_colors_its_text() {
    let mut h = TestHarness::with_size(160, 40);
    h.stoat.stoatty = false;
    h.stoat.theme = {
        let (config, _) = stoat_config::parse(DEFAULT_KEYMAP);
        Theme::from_config(&config.expect("the config parses"), "default_dark")
            .expect("the theme loads")
            .into()
    };
    let mut h = diff_in(h, SETTINGS_FILE);
    let rows = rows_with(&mut h, "line_numbers");
    let [(y, row)] = rows.as_slice() else {
        panic!("one row holds the key: {rows:?}");
    };
    let start = row.chars().position(|c| c == 'a').expect("the value");
    let column = |at: usize| u16::try_from(at).expect("a column");
    let tint = h.stoat.theme.get(scope::DIFF_DATA_CELL_REMOVED);

    let buf = h.rendered_buffer();
    let mut cells: Vec<(Color, bool)> = (start - 1..start + "absolute\"".len())
        .map(|x| {
            let cell = &buf[(column(x), column(*y))];
            (cell.fg, cell.modifier.contains(Modifier::BOLD))
        })
        .collect();
    cells.dedup();
    assert_eq!(cells, [(tint.fg.expect("a tint color"), true)]);
}

/// A tab runs to its next stop, four columns past the line's start, in blanks.
#[test]
fn a_tab_runs_to_its_next_stop() {
    let file = ("data/t.json", "{\n\t\"a\": 1\n}\n", "{\n\t\"a\": 2\n}\n");
    let mut h = grid_in(TestHarness::with_size(160, 40), file);
    toggle(&mut h);
    let rows = rows_with(&mut h, "\"a\"");
    let [(_, row)] = rows.as_slice() else {
        panic!("one row holds the key: {rows:?}");
    };
    let divider = review::diff_divider_x(focused_area(&h)).expect("two halves");

    let blanks: String = row.chars().skip(7).take(4).collect();
    let keys: Vec<usize> = row
        .match_indices("\"a\"")
        .map(|(at, _)| row[..at].chars().count())
        .collect();
    assert_eq!(
        (blanks, keys),
        ("    ".to_string(), vec![11, usize::from(divider) + 12]),
    );
}

/// A tab after a token runs to the next stop past the token, so the value
/// after the tab stands on that stop.
#[test]
fn a_tab_after_a_token_runs_to_its_next_stop() {
    let file = ("data/t.json", "{\"ab\":\t7}\n", "{\"ab\":\t8}\n");
    let mut h = grid_in(TestHarness::with_size(160, 40), file);
    toggle(&mut h);
    let rows = rows_with(&mut h, "\"ab\"");
    let [(_, row)] = rows.as_slice() else {
        panic!("one row holds the key: {rows:?}");
    };
    let divider = review::diff_divider_x(focused_area(&h)).expect("two halves");
    let column = |value: char| row.chars().position(|c| c == value);

    assert_eq!(
        (column('7'), column('8')),
        (Some(15), Some(usize::from(divider) + 16)),
    );
}

/// A line too long for its half clips at the half's end, so the working half
/// stops short of the minimap strip's columns.
#[test]
fn a_long_line_clips_at_its_half_s_end() {
    let long = "x".repeat(200);
    let head = format!("{{\"a\": \"{long}\"}}\n");
    let work = format!("{{\"a\": \"{long}y\"}}\n");
    let mut h = TestHarness::with_size(160, 40);
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    let mut h = grid_in(h, ("data/a.json", &head, &work));
    toggle(&mut h);
    let rows = rows_with(&mut h, "xxx");
    let [(_, row)] = rows.as_slice() else {
        panic!("one row holds the value: {rows:?}");
    };
    let strip = h
        .stoat
        .active_workspace()
        .focused_data_diff()
        .and_then(|diff| diff.minimap_rect)
        .expect("a minimap strip");

    let row: Vec<char> = row.chars().collect();
    assert_eq!((row.len(), row.last()), (usize::from(strip.x), Some(&'x')));
}

/// A wide char takes two cells of a Table Diff's cell, so the char after it
/// stands at its own column on each half.
#[test]
fn a_wide_char_takes_two_cells_of_a_table_diff_cell() {
    let file = (
        "data/t.csv",
        "place,n\n\u{6771}\u{4eac}x,1\n",
        "place,n\n\u{6771}\u{4eac}x,2\n",
    );
    let mut h = grid_in(TestHarness::with_size(160, 40), file);
    toggle(&mut h);

    assert_eq!(
        cells_from_u6771(&mut h, 5),
        vec![["\u{6771}", " ", "\u{4eac}", " ", "x"]; 2],
    );
}

/// A wide char takes two cells of a Structured Diff's line, so the char after
/// it and the token after that stand at their own columns on each half.
#[test]
fn a_wide_char_takes_two_cells_of_a_structured_diff_line() {
    let file = (
        "data/t.json",
        "{\"k\": \"\u{6771}\u{4eac}\", \"n\": 1}\n",
        "{\"k\": \"\u{6771}\u{4eac}\", \"n\": 2}\n",
    );
    let mut h = grid_in(TestHarness::with_size(160, 40), file);
    toggle(&mut h);

    assert_eq!(
        cells_from_u6771(&mut h, 6),
        vec![["\u{6771}", " ", "\u{4eac}", " ", "\"", ","]; 2],
    );
}

/// A control char in a Structured Diff's line draws as its picture in a cell
/// of its own, so the token after it stands at its own column on each half.
#[test]
fn a_control_char_in_a_structured_diff_line_draws_as_its_picture() {
    let file = (
        "data/t.json",
        "{\"k\": \"a\u{1b}b\", \"n\": 1}\n",
        "{\"k\": \"a\u{1b}b\", \"n\": 2}\n",
    );
    let mut h = grid_in(TestHarness::with_size(160, 40), file);
    toggle(&mut h);

    assert_eq!(
        tree_halves(&mut h, "\u{241b}"),
        (
            "\u{258c} 1\u{2502} {\"k\": \"a\u{241b}b\", \"n\": 1}".to_string(),
            "\u{258c} 1\u{2502} {\"k\": \"a\u{241b}b\", \"n\": 2}".to_string(),
        ),
    );
}

/// A numeric column's wide name stands flush right, its touched mark in the
/// column's last cell, where the column's values end.
#[test]
fn a_wide_numeric_column_name_stands_flush_right_with_its_mark() {
    let file = (
        "data/t.csv",
        "id,\u{91d1}\u{984d}\n1,4321\n",
        "id,\u{91d1}\u{984d}\n1,4329\n",
    );
    let mut h = grid_in(TestHarness::with_size(160, 40), file);
    toggle(&mut h);

    let [header, values] = ["\u{25cf}", "432"].map(|text| {
        let rows = rows_with(&mut h, text);
        let [(_, row)] = rows.as_slice() else {
            panic!("one row holds {text}: {rows:?}");
        };
        row.clone()
    });

    let ends = |row: &str, text: &str| -> Vec<usize> {
        row.match_indices(text)
            .map(|(at, _)| row[..at].chars().count() + text.chars().count())
            .collect()
    };

    assert_eq!(
        ends(&header, "\u{91d1} \u{984d}  \u{25cf}"),
        [ends(&values, "4321"), ends(&values, "4329")].concat(),
    );
}

/// A column of wide values takes the cells they draw in, so each value shows
/// whole on its half.
#[test]
fn a_column_of_wide_values_shows_each_one_whole() {
    let file = (
        "data/t.csv",
        "id,c,n\n1,\u{6771}\u{4eac},1\n",
        "id,c,n\n1,\u{6771}\u{4eac},2\n",
    );
    let mut h = grid_in(TestHarness::with_size(160, 40), file);
    toggle(&mut h);

    assert_eq!(
        cells_from_u6771(&mut h, 4),
        vec![["\u{6771}", " ", "\u{4eac}", " "]; 2],
    );
}

/// A query hosted behind a structured file's text waits under the Structured
/// Diff, so the text comes back with it when the diff closes.
#[test]
fn a_hosted_query_waits_under_the_structured_diff() {
    let query = "filter role == \"island\"";
    let mut h = grid_in(TestHarness::with_size(160, 40), SETTINGS_FILE);
    h.type_keys("space T q i");
    h.type_text(query);
    h.type_keys("Escape Escape");
    toggle(&mut h);
    let opened = h.stoat.current_view();
    toggle(&mut h);

    let ws = h.stoat.active_workspace();
    let hosted = match ws.panes.pane(ws.panes.focus()).view {
        View::Editor(editor) => table::hosted(ws, editor),
        _ => None,
    };
    let text = hosted.and_then(|id| {
        let buffer = ws.buffers.get(ws.tables.get(id)?.query_buffer)?;
        let text = buffer.read().expect("buffer poisoned").rope().to_string();
        Some(text)
    });
    assert_eq!(
        (opened, h.stoat.current_view(), text),
        (Some("data_diff"), Some("file"), Some(query.to_string())),
    );
}

/// The table that a hosted `flatten` shows in place of a structured file's text
/// waits under the Structured Diff in normal mode, and takes the keys in it when
/// `q` closes the diff.
#[test]
fn a_flatten_table_waits_and_comes_back_in_normal_mode() {
    let work = ITEMS_JSON.replace("40.0", "42.0");
    let file = ("data/orders.json", ITEMS_JSON, work.as_str());
    let mut h = grid_in(TestHarness::with_size(160, 40), file);
    h.type_keys("space T q i");
    h.type_text("flatten items");
    h.type_keys("Escape Tab");
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.settle();
    h.snapshot();
    let table = h
        .stoat
        .active_workspace()
        .focused_grid_id()
        .expect("the rows of the flatten");
    toggle(&mut h);
    let waiting = h.stoat.active_workspace().tables[table].mode.clone();
    let opened = h.stoat.current_view();
    h.type_keys("q");
    h.settle();

    assert_eq!(
        (
            (opened, waiting.as_str()),
            h.stoat.active_workspace().focused_grid_id(),
            h.stoat.focused_mode(),
        ),
        ((Some("data_diff"), "normal"), Some(table), "normal"),
    );
}

/// The third order of [`ITEMS_JSON`] with its tier changed since HEAD, under
/// `query` hosted over the text, and the text's editor. The query has the keys.
fn changed_tier(query: &str) -> (TestHarness, EditorId) {
    let head = ITEMS_JSON.replace("silver", "bronze");
    let file = ("data/orders.json", head.as_str(), ITEMS_JSON);
    let mut h = grid_in(TestHarness::with_size(160, 40), file);
    let focused = h.stoat.active_workspace().focused_editor();
    let (editor, _) = focused.expect("the text");

    h.type_keys("space T q i");
    h.type_text(query);
    h.type_keys("Escape");
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.settle();
    h.snapshot();
    (h, editor)
}

/// The cell of the table hosted over `editor`'s text, and whether it has the
/// keys.
fn hosted_cell(h: &TestHarness, editor: EditorId) -> ((usize, usize), bool) {
    let ws = h.stoat.active_workspace();
    let id = table::hosted(ws, editor).expect("a hosted table");
    (ws.tables[id].cursor, ws.focused_grid_id() == Some(id))
}

/// Opens a diff over [`changed_tier`] with `open`, steps to its change, and leaves
/// it with `leave`.
fn change_from(h: &mut TestHarness, open: &str, leave: &str) {
    h.type_keys(open);
    h.settle_diff_jobs();
    h.snapshot();
    h.type_keys("] g");
    h.type_keys(leave);
    h.snapshot();
}

/// Feeds `keys` as one burst, which the event loop handles before it pumps or
/// paints, and paints once after it.
fn burst(h: &mut TestHarness, keys: &str) {
    for step in input_parse::parse_input_sequence(keys).expect("keys") {
        if let InputStep::Key(key) = step {
            h.stoat.update(Event::Key(key));
        }
    }
    h.snapshot();
}

/// A changes view that closes, a change that it opens, and a step out of the
/// Structured Diff each place a cursor in the file that the pane shows. It is
/// the text's, and not that of the query over it.
///
/// A changes view lands at the start of the changed row, and the Structured Diff
/// on the changed value.
#[test]
fn a_change_opens_in_the_text_under_a_query() {
    let landed = [("c", "q"), ("c", "Enter"), ("f", "Enter")].map(|(open, leave)| {
        let (mut h, editor) = changed_tier("take 3");
        change_from(&mut h, &format!("space d {open}"), leave);
        let focused = h.stoat.active_workspace().focused_editor();
        (
            focused.map(|(id, _)| id) == Some(editor),
            h.stoat.newest_cursor_offset(editor),
        )
    });

    let row = ITEMS_JSON.find("  { \"order_id\": 10243");
    let tier = ITEMS_JSON.find("\"silver\"");
    assert_eq!(landed, [row, row, tier].map(|offset| (true, offset)));
}

/// The table that a `flatten` shows goes to the first row of the changed order,
/// and to the changed value's column where the step lands on it.
#[test]
fn a_change_opens_on_its_cell_of_the_flatten_table() {
    let landed = [("c", "q"), ("f", "Enter")].map(|(open, leave)| {
        let (mut h, editor) = changed_tier("flatten items");
        change_from(&mut h, &format!("space d {open}"), leave);
        hosted_cell(&h, editor)
    });

    assert_eq!(landed, [((3, 0), true), ((3, 1), true)]);
}

/// A change that the changes view opens shows in the diff view of the text, which
/// has the keys there. The table follows the text's cursor once the view closes,
/// although keys can arrive in one burst with either step.
#[test]
fn the_flatten_table_follows_a_jump_once_the_diff_view_closes() {
    let (mut h, editor) = changed_tier("flatten items");
    change_from(&mut h, "Tab space d c", "");
    burst(&mut h, "<Enter>f1");
    let under = (
        hosted_cell(&h, editor),
        h.stoat.newest_cursor_offset(editor),
    );
    burst(&mut h, "<Space>dffv");

    assert_eq!(
        (under, hosted_cell(&h, editor)),
        ((((0, 0), false), ITEMS_JSON.find("10243")), ((3, 1), true)),
    );
}

/// A dock in focus keeps the split pane's text diff from the data command,
/// which reads the dock's view and finds no data file there.
#[test]
fn the_data_command_from_a_dock_keeps_the_text_diff() {
    let mut h = sales_diff();
    h.type_keys("space T t");
    h.settle_diff_jobs();
    let ws = h.stoat.active_workspace_mut();
    let dock = ws.docks.insert(DockPanel {
        view: View::Label("dock".into()),
        side: DockSide::Left,
        visibility: DockVisibility::Open { width: 20 },
        default_width: 20,
        window: MAIN_WINDOW_NAME.to_owned(),
        area: Default::default(),
    });
    ws.focus = FocusTarget::Dock(dock);
    action_handlers::dispatch(&mut h.stoat, &ShowDataView);

    assert_eq!(
        (pane_kinds(&h), h.stoat.pending_message.as_deref()),
        (vec!["editor"], Some("no data view for this file")),
    );
}

/// A presentation command keeps a diff that already shows it and sets no
/// status.
#[test]
fn a_presentation_command_keeps_the_diff_that_shows_it() {
    let mut h = sales_diff();
    action_handlers::dispatch(&mut h.stoat, &ShowDataView);
    let table = (h.stoat.current_view(), h.stoat.pending_message.clone());
    h.type_keys("space T t");
    h.settle_diff_jobs();
    action_handlers::dispatch(&mut h.stoat, &ShowText);

    assert_eq!(
        (
            table,
            h.stoat.current_view(),
            h.stoat.pending_message.clone()
        ),
        ((Some("data_diff"), None), Some("diff"), None),
    );
}

/// The changes key covers the Table Diff with the changes view, and the
/// view's close puts the Table Diff back, widened over the tab.
#[test]
fn the_changes_key_covers_a_table_diff_and_returns() {
    let mut h = sales_diff();
    let diff = grid_place(&h);
    h.type_keys("ctrl-t");
    h.settle();
    let covering = h.stoat.current_view();
    h.type_keys("q");
    h.settle();

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            covering,
            grid_place(&h),
            ws.panes.widened().is_some(),
            ws.diff_changes_views.len(),
        ),
        (Some("diff_changes"), diff, true, 0),
    );
}

/// An open of another file over the diff closes the diff and the grid under
/// it, and that file's editor takes the pane at its own width.
#[test]
fn an_open_over_the_table_diff_closes_it() {
    let mut h = sales_diff();
    h.fake_fs().insert_file("/repo/notes.txt", "notes\n");
    h.open_file(Path::new("/repo/notes.txt"));
    h.settle();

    let ws = h.stoat.active_workspace();
    let shown = ws.focused_buffer().and_then(|id| ws.buffers.path_for(id));
    assert_eq!(
        (
            pane_kinds(&h),
            shown,
            ws.data_diffs.len(),
            ws.tables.len(),
            ws.panes.widened()
        ),
        (
            vec!["editor"],
            Some(Path::new("/repo/notes.txt")),
            0,
            0,
            None
        ),
    );
}

/// An open of the diff's own file closes the diff to the grid it covered,
/// which stays the file's one table.
#[test]
fn an_open_of_the_diffed_file_lands_on_its_grid() {
    let mut h = sales_diff();
    let grid = covered(&h);
    h.open_file(Path::new(SALES));
    h.settle();

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (grid_place(&h).0, ws.data_diffs.len(), ws.tables.len()),
        (grid, 0, 1),
    );
}

/// The changes key pressed twice flips a Table Diff through the changes view
/// to the file's text diff, and the Table Diff closes with it.
#[test]
fn the_changes_key_twice_lands_on_the_text_diff() {
    let mut h = sales_diff();
    h.type_keys("ctrl-t");
    h.settle_diff_jobs();
    h.type_keys("ctrl-t");
    h.settle();

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (h.stoat.current_view(), ws.data_diffs.len(), ws.tables.len()),
        (Some("diff"), 0, 1),
    );
}

/// From the Island's top, the strip fills 24 px across the Island with its
/// top corners rounded as the Island's are, and its 1 px rule follows. The
/// header rule stands under the 20 px header, the divider parts the halves
/// down the whole Island, and the first changed pair's lane bar stands on its
/// row, 18 px a row under 48.
#[test]
fn the_strip_header_and_rows_stand_at_the_board_heights() {
    let h = sales_diff_in_pixels();
    let m = marks(&h, focused_area(&h));
    let [width, height] = m.size;
    let boxes = |color: [u8; 3]| -> Vec<_> {
        m.bars
            .iter()
            .filter(|bar| bar.color == color && bar.hatch.is_none())
            .map(|bar| (bar.x, bar.y, bar.width, bar.height, bar.radius, bar.corners))
            .collect()
    };
    let lane = boxes(fg(&h, scope::DIFF_DELETED)).into_iter().next();

    assert_eq!(
        ([STRIP, STRIP_RULE, HAIRLINE].map(boxes), lane, place(&h).2),
        (
            [
                vec![(0, 0, width, 24, 6, 3)],
                vec![(0, 24, width, 1, 0, 0)],
                vec![
                    (0, 45, width, 1, 0, 0),
                    ((width - 1) / 2, 0, 1, height, 0, 0)
                ],
            ],
            Some((4, 48 + 18 * 3, 3, 18, 0, 0)),
            36,
        ),
    );
}

/// Each changed cell fills its column's padded box on both halves, 18 px
/// tall with 2 px corners, so the fills of a pair stand at the same place in
/// their halves.
#[test]
fn a_changed_cell_fills_its_padded_box_on_each_side() {
    let h = sales_diff_in_pixels();
    let m = marks(&h, focused_area(&h));
    let working = (m.size[0] - 1) / 2 + 1;
    let boxes = |color: [u8; 3], half: i32| -> Vec<_> {
        m.bars
            .iter()
            .filter(|bar| bar.color == color)
            .map(|bar| (bar.y, bar.x - half, bar.width, bar.height, bar.radius))
            .collect()
    };
    let changed = vec![
        (48 + 18 * 3, 446, 53, 18, 2),
        (48 + 18 * 3, 499, 89, 18, 2),
        (48 + 18 * 7, 259, 80, 18, 2),
        (48 + 18 * 11, 588, 53, 18, 2),
    ];

    assert_eq!(
        (boxes(CELL_REMOVED, 0), boxes(CELL_ADDED, working)),
        (changed.clone(), changed),
    );
}

/// A changed cell's fill stands at its column's px at a cell whose sixteenths
/// fall between px, each edge on the sixteenth nearest its px.
#[test]
fn a_changed_cell_fills_its_box_at_any_cell_width() {
    let mut h = pixel_harness(160, 40, "");
    h.stoat.surface.cell_pixels = Some((11, 18));
    let h = sales_diff_in_pixels_at(h);
    let m = marks(&h, focused_area(&h));
    let fills: Vec<_> = m
        .bars
        .iter()
        .filter(|bar| bar.color == CELL_REMOVED)
        .map(|bar| (bar.y, bar.x, bar.width))
        .collect();

    assert_eq!(
        fills,
        [
            (48 + 18 * 3, 528, 63),
            (48 + 18 * 3, 591, 107),
            (48 + 18 * 7, 303, 96),
            (48 + 18 * 11, 698, 63),
        ],
    );
}

/// A pair that one version lacks hatches that version's whole half, and the
/// other half fills its row in the removed or the added surface.
#[test]
fn a_one_sided_pair_faces_a_hatched_half() {
    let h = sales_diff_in_pixels();
    let m = marks(&h, focused_area(&h));
    let [width, _] = m.size;
    let half = (width - 1) / 2;
    let row = |pair: i32| 48 + 18 * pair;
    let hatched: Vec<_> = m
        .bars
        .iter()
        .filter_map(|bar| Some((bar.y, bar.x, bar.width, bar.color, bar.hatch?)))
        .collect();
    let filled = |color: [u8; 3]| -> Vec<_> {
        m.bars
            .iter()
            .filter(|bar| bar.color == color && bar.hatch.is_none())
            .map(|bar| (bar.y, bar.x, bar.width))
            .collect()
    };
    let working = (half + 1, width - half - 1);

    assert_eq!(
        (hatched, filled(ROW_REMOVED), filled(ROW_ADDED)),
        (
            vec![
                (row(5), working.0, working.1, ISLAND, STRIP),
                (row(15), working.0, working.1, ISLAND, STRIP),
                (row(20), 0, half, ISLAND, STRIP),
                (row(21), 0, half, ISLAND, STRIP),
            ],
            vec![(row(5), 0, half), (row(15), 0, half)],
            vec![
                (row(20), working.0, working.1),
                (row(21), working.0, working.1)
            ],
        ),
    );
}

/// Each half numbers its records in small muted type, flush right 37 px from
/// the half's left.
#[test]
fn the_ordinals_draw_at_the_small_size_and_end_at_37_px() {
    let h = sales_diff_in_pixels();
    let m = marks(&h, focused_area(&h));
    let small = h.stoat.theme.type_scale(TypeRole::Small);
    let muted = fg(&h, scope::UI_TEXT_MUTED);
    let ordinals = |half: i32| -> Vec<_> {
        m.runs
            .iter()
            .filter(|run| (48..48 + 18 * 22).contains(&run.y))
            .filter(|run| (0..45).contains(&(run.x - half)))
            .map(|run| (run.text.clone(), run.end - half, run.scale, run.color))
            .collect()
    };
    let numbered: Vec<_> = (1..=20)
        .map(|record| (record.to_string(), 37, small, muted))
        .collect();

    assert_eq!(
        [ordinals(0), ordinals((m.size[0] - 1) / 2 + 1)],
        [numbered.clone(), numbered],
    );
}

/// The surface draws every mark as a bar or a run, so the frame's cells
/// under the pane stay blank.
#[test]
fn no_cell_is_written_under_the_surface() {
    let written = written_rows(&mut sales_diff_in_pixels());
    assert_eq!(written, Vec::<String>::new());
}

/// With another pane focused, the diff's colors fade toward the Island's
/// surface as an unfocused pane's cells do, and its cursor's cell shows no
/// fill.
#[test]
fn an_unfocused_table_diff_fades_its_colors() {
    let mut h = sales_diff_in_pixels_at(pixel_harness(300, 40, ""));
    pane::split_pane(&mut h.stoat, Axis::Vertical);
    h.settle();
    h.snapshot();
    let area = {
        let panes = &h.stoat.active_workspace().panes;
        let diff = panes
            .split_pane_ids()
            .into_iter()
            .find(|id| matches!(panes.pane(*id).view, View::DataDiff(_)));
        panes.pane(diff.expect("the diff's pane")).area
    };
    let m = marks(&h, area);
    let fade = h.stoat.painted_inactive_dim();
    let dim = |rgb: [u8; 3]| dim_rgb(rgb, ISLAND, fade);
    let cursor =
        style_rgb(h.stoat.theme.get(scope::UI_TABLE_COLUMN_CURSOR).bg).expect("an RGB fill");
    let fills: Vec<[u8; 3]> = m
        .bars
        .iter()
        .filter(|bar| bar.radius == 2)
        .map(|bar| bar.color)
        .collect();
    let hatches: Vec<_> = m
        .bars
        .iter()
        .filter_map(|bar| Some((bar.color, bar.hatch?)))
        .collect();
    let cursors = m
        .bars
        .iter()
        .filter(|bar| [cursor, dim(cursor)].contains(&bar.color))
        .count();
    let ordinal = m
        .runs
        .iter()
        .find(|run| run.y == 48 && run.x < 45)
        .map(|run| run.color);
    let [removed, added] = [CELL_REMOVED, CELL_ADDED].map(dim);

    assert_eq!(
        (pane_kinds(&h), fade > 0.0, fills, hatches, cursors, ordinal),
        (
            vec!["data_diff", "table"],
            true,
            vec![
                removed, removed, added, added, removed, added, removed, added
            ],
            vec![(dim(ISLAND), dim(STRIP)); 4],
            0,
            Some(dim(fg(&h, scope::UI_TEXT_MUTED))),
        ),
    );
}

/// A pane too narrow for two halves draws one column across its Island, each
/// pair's working half or a removed pair's base half, with the strip's path
/// first and its counts after.
#[test]
fn a_narrow_pixel_diff_draws_one_column_across_the_island() {
    let h = sales_diff_in_pixels_at(pixel_harness(80, 40, ""));
    let m = marks(&h, focused_area(&h));
    let [width, _] = m.size;
    let filled = |color: [u8; 3]| -> Vec<_> {
        m.bars
            .iter()
            .filter(|bar| bar.color == color && bar.hatch.is_none())
            .map(|bar| (bar.y, bar.x, bar.width))
            .collect()
    };
    let row = |pair: i32| 48 + 18 * pair;

    assert_eq!(
        (
            m.bars.iter().filter(|bar| bar.hatch.is_some()).count(),
            filled(HAIRLINE),
            filled(ROW_REMOVED),
            filled(ROW_ADDED),
            filled(CELL_REMOVED).len(),
            filled(CELL_ADDED).len(),
            m.texts_on(3),
        ),
        (
            0,
            vec![(45, 0, width)],
            vec![(row(5), 0, width), (row(15), 0, width)],
            vec![(row(20), 0, width), (row(21), 0, width)],
            0,
            4,
            vec![
                "data/",
                "sales",
                ".csv",
                "rows matched on",
                "order_id",
                "+2",
                "\u{2212}2",
                "~3 rows \u{b7} 4 cells",
            ],
        ),
    );
}

/// A narrow strip drops the words of how the rows pair where the counts fill
/// the room after the path, and the header drops a column that would cross
/// the Island's side with every column after it.
#[test]
fn a_narrow_strip_and_header_drop_what_does_not_fit() {
    let h = sales_diff_in_pixels_at(pixel_harness(60, 40, ""));
    let m = marks(&h, focused_area(&h));
    let changed = m.bars.iter().filter(|bar| bar.color == CELL_ADDED).count();

    assert_eq!(
        (m.size[0], m.texts_on(3), m.texts_on(26), changed),
        (
            524,
            vec![
                "data/",
                "sales",
                ".csv",
                "order_id",
                "+2",
                "\u{2212}2",
                "~3 rows \u{b7} 4 cells"
            ],
            vec![
                "order_id", "key", "date", "region", "\u{25cf}", "product", "qty", "\u{25cf}"
            ],
            2,
        ),
    );
}

/// On the pixel surface too, a walk to a change past the halves' ends brings its
/// column in on both, where the changed cell and the cursor fill its box.
///
/// The working half is a px wider here, the one px that an eighth column lacks
/// on the base half.
#[test]
fn a_walk_scrolls_a_pixel_diff_to_the_changed_column() {
    let [head, work] = wide_texts();
    let file = ("data/wide.csv", &*head, &*work);
    let mut h = diff_in(pixel_harness(118, 40, ""), file);
    h.type_keys("] g ] g");
    h.snapshot();

    let m = marks(&h, focused_area(&h));
    let cursor =
        style_rgb(h.stoat.theme.get(scope::UI_TABLE_COLUMN_CURSOR).bg).expect("an RGB fill");
    let boxes = [CELL_REMOVED, CELL_ADDED, cursor].map(|color| {
        let filled = m.bars.iter().filter(|bar| bar.color == color);
        filled
            .map(|bar| (bar.x, bar.y, bar.width))
            .collect::<Vec<_>>()
    });

    let row = 48 + 18 * 2;
    let working = (m.size[0] - 1) / 2 + 1;
    let [removed, added] = [0, working].map(|half| (half + 363, row, 71));
    assert_eq!(
        (m.texts_on(26), m.texts_on(row), boxes),
        (
            [[
                "col18", "col19", "col20", "col21", "col22", "col23", "col24", "\u{25cf}"
            ]; 2]
                .concat(),
            [
                [
                    "3", "r3c18", "r3c19", "r3c20", "r3c21", "r3c22", "r3c23", "old"
                ],
                [
                    "3", "r3c18", "r3c19", "r3c20", "r3c21", "r3c22", "r3c23", "new"
                ],
            ]
            .concat(),
            [vec![removed], vec![added], vec![removed, added]],
        ),
    );
}

/// A strip too narrow for the whole path cuts it to the chars that fit.
#[test]
fn a_strip_too_narrow_for_the_path_cuts_it() {
    let h = sales_diff_in_pixels_at(pixel_harness(15, 40, ""));
    let m = marks(&h, focused_area(&h));

    assert_eq!(
        (m.size[0], m.texts_on(3)),
        (119, vec!["data/", "sales", "."])
    );
}

/// The counts lay right to left from 10 px short of the divider, 8 px apart,
/// the key's name on a chip 6 px wider each side, and the path starts 10 px
/// past the divider, each run in its scope's color.
#[test]
fn the_strip_counts_end_short_of_the_divider_and_the_path_starts_past_it() {
    let h = sales_diff_in_pixels();
    let m = marks(&h, focused_area(&h));
    let half = (m.size[0] - 1) / 2;
    let chip: Vec<_> = m
        .bars
        .iter()
        .filter(|bar| bar.color == KEY_CHIP)
        .map(|bar| (bar.x, bar.y, bar.width, bar.height, bar.radius))
        .collect();
    let advance = |text: &str| 9 * i32::try_from(text.chars().count()).expect("a short run");
    let changed = "~3 rows \u{b7} 4 cells";
    let touched = half - 10 - advance(changed);
    let deleted = touched - 8 - advance("\u{2212}2");
    let added = deleted - 8 - advance("+2");
    let key = added - 8 - (advance("order_id") + 12);
    let words = key - 8 - advance("rows matched on");
    let path = half + 1 + 10;
    let run =
        |text: &str, x: i32, scope: &str, bold: bool| (text.to_string(), x, fg(&h, scope), bold);

    assert_eq!(
        (m.runs_on(3), chip),
        (
            vec![
                run("rows matched on", words, scope::UI_TEXT_MUTED, false),
                run("order_id", key + 6, scope::DIFF_DATA_KEY, false),
                run("+2", added, scope::DIFF_ADDED, false),
                run("\u{2212}2", deleted, scope::DIFF_DELETED, false),
                run(changed, touched, scope::DIFF_DATA_TOUCHED, false),
                run("data/", path, scope::UI_TEXT_MUTED, false),
                run("sales", path + advance("data/"), scope::UI_TEXT, true),
                run(
                    ".csv",
                    path + advance("data/sales"),
                    scope::UI_TAG_DATA,
                    false
                ),
            ],
            vec![(key, 4, advance("order_id") + 12, 16, 4)],
        ),
    );
}

/// Each name stands 4 px into its column's box in bold, a numeric column's
/// label flush right 4 px short of the box's end, and the key tag and the
/// touched mark 3 px after the name in their scopes' colors.
#[test]
fn the_header_names_stand_in_their_column_boxes() {
    let h = sales_diff_in_pixels();
    let m = marks(&h, focused_area(&h));
    let half = (m.size[0] - 1) / 2;
    let base: Vec<_> = m
        .runs_on(26)
        .into_iter()
        .filter(|run| run.1 < half)
        .collect();
    let text = fg(&h, scope::UI_TEXT);
    let named = |name: &str, x: i32| (name.to_string(), x, text, true);
    let marked = |mark: &str, x: i32, scope: &str| (mark.to_string(), x, fg(&h, scope), false);
    let touched = |x: i32| marked("\u{25cf}", x, scope::DIFF_DATA_TOUCHED);

    assert_eq!(
        base,
        [
            named("order_id", 55),
            marked("key", 130, scope::DIFF_DATA_KEY),
            named("date", 165),
            named("region", 263),
            touched(320),
            named("product", 343),
            named("qty", 456),
            touched(486),
            named("revenue", 509),
            touched(575),
            named("rep", 592),
            touched(622),
        ],
    );
}

/// A header whose name and marks overflow its column draws its name alone,
/// cut to the column's chars. The numeric key column's label stands flush
/// right as its cells do.
#[test]
fn a_header_too_wide_for_its_marks_draws_its_name_alone() {
    let name = "a column name longer than the widest column bound";
    let [head, work] = ["b", "c"].map(|last| format!("id,{name}\n1,a\n2,{last}\n"));
    let h = diff_in(pixel_harness(160, 40, ""), ("data/wide.csv", &head, &work));
    let m = marks(&h, focused_area(&h));
    let half = (m.size[0] - 1) / 2;
    let base: Vec<_> = m
        .runs_on(26)
        .into_iter()
        .filter(|run| run.1 < half)
        .map(|run| (run.0, run.1))
        .collect();

    assert_eq!(
        base,
        [
            ("id".to_string(), 55),
            ("key".to_string(), 76),
            (
                "a column name longer than the widest co\u{2026}".to_string(),
                111
            ),
        ],
    );
}

/// A pair's cells stand in their columns' boxes, a numeric column's flush
/// right 4 px short of the box's end and any other's 4 px in, and a changed
/// cell takes the changed cell's style over its row's.
#[test]
fn a_pairs_cells_stand_in_their_column_boxes() {
    let overrides =
        r##"diff.data.cell.removed = { fg: "#ff0000", bg: "#4a2328", modifiers: [bold] };"##;
    let h = sales_diff_in_pixels_at(pixel_harness(160, 40, overrides));
    let m = marks(&h, focused_area(&h));
    let half = (m.size[0] - 1) / 2;
    let base: Vec<_> = m
        .runs_on(48 + 18 * 3)
        .into_iter()
        .filter(|run| run.1 < half)
        .collect();
    let [muted, text] = [scope::UI_TEXT_MUTED, scope::UI_TEXT].map(|scope| fg(&h, scope));
    let cell = |value: &str, x: i32| (value.to_string(), x, text, false);
    let changed = |value: &str, x: i32| (value.to_string(), x, [0xff, 0, 0], true);

    assert_eq!(
        base,
        [
            ("4".to_string(), 28, muted, false),
            cell("10244", 112),
            cell("2026-10-03", 165),
            cell("south", 263),
            cell("stoat tee", 343),
            changed("2", 486),
            changed("48.00", 539),
            cell("ada", 592),
        ],
    );
}

/// The cursor's cell fills its column's box on both halves of its pair in the
/// column cursor's background, and follows the grid keys.
#[test]
fn the_cursor_cell_fills_on_both_halves_of_its_pair() {
    let mut h = sales_diff_in_pixels();
    let cursor =
        style_rgb(h.stoat.theme.get(scope::UI_TABLE_COLUMN_CURSOR).bg).expect("an RGB fill");
    let fills = |h: &TestHarness| -> Vec<_> {
        marks(h, focused_area(h))
            .bars
            .into_iter()
            .filter(|bar| bar.color == cursor)
            .map(|bar| (bar.x, bar.y, bar.width, bar.height))
            .collect()
    };
    let working = (marks(&h, focused_area(&h)).size[0] - 1) / 2 + 1;
    let first = fills(&h);
    h.type_keys("j l");
    h.snapshot();

    assert_eq!(
        (first, fills(&h)),
        (
            vec![(45, 48, 116, 18), (working + 45, 48, 116, 18)],
            vec![(161, 66, 98, 18), (working + 161, 66, 98, 18)],
        ),
    );
}

/// The body takes the row pairs whose 18 px rows fit whole in the Island
/// under the header at any cell height, and records their count as the
/// diff's viewport.
#[test]
fn the_body_takes_the_rows_that_fit_the_island() {
    let mut h = pixel_harness(160, 20, "");
    h.stoat.surface.cell_pixels = Some((9, 16));
    let h = sales_diff_in_pixels_at(h);
    let [left, top, _, height] = island(&h, focused_area(&h));
    let ordinals: Vec<(String, i32)> = screen_runs(&h)
        .into_iter()
        .filter(|run| (0..45).contains(&(run.x - left)) && run.y - top >= 48)
        .filter(|run| run.text.parse::<usize>().is_ok())
        .map(|run| (run.text, run.y - top))
        .collect();
    let rows: Vec<_> = (0..13)
        .map(|row| ((row + 1).to_string(), 48 + 18 * row))
        .collect();

    assert_eq!((height, place(&h).2, ordinals), (298, 13, rows));
}

/// A body with no diff to draw puts its message muted on the strip, cut to
/// the strip's room, with no header and no rows.
#[test]
fn a_body_with_no_diff_draws_its_message_on_the_strip() {
    let mut h = sales_diff_in_pixels();
    let shown = |h: &mut TestHarness, body: DataDiffBody| {
        h.stoat
            .active_workspace_mut()
            .focused_data_diff_mut()
            .expect("the diff")
            .body = body;
        h.stoat.paint_generation += 1;
        h.snapshot();
        let m = marks(h, focused_area(h));
        let colors: Vec<[u8; 3]> = m.bars.iter().map(|bar| bar.color).collect();
        (m.runs_on(3), colors)
    };
    let muted = fg(&h, scope::UI_TEXT_MUTED);
    let message = |text: String| (vec![(text, 10, muted, false)], vec![STRIP, STRIP_RULE]);

    assert_eq!(
        [
            shown(&mut h, DataDiffBody::Pending),
            shown(&mut h, DataDiffBody::Failed("x".repeat(200))),
        ],
        [message("reading the diff".into()), message("x".repeat(148))],
    );
}

/// Under the tab bar the Island's top reaches 4 px above the pane, and the
/// strip still fills from the Island's top.
#[test]
fn a_strip_under_the_tab_bar_rises_into_the_islands_reach() {
    let mut h = pixel_harness(160, 40, "");
    h.stoat.settings.ui_tab_bar = Some(TabBarMode::Always);
    let h = sales_diff_in_pixels_at(h);
    let area = focused_area(&h);
    let [_, top, ..] = island(&h, area);
    let m = marks(&h, area);
    let strip: Vec<_> = m
        .bars
        .iter()
        .filter(|bar| bar.color == STRIP && bar.width == m.size[0])
        .map(|bar| (bar.x, bar.y, bar.height))
        .collect();

    assert_eq!((i32::from(area.y) * 18 - top, strip), (4, vec![(0, 0, 24)]));
}

/// The pane declares its strip over the columns the paint reserved, and the
/// strip holds the bars of the board's 22 pairs in row order.
#[test]
fn the_strip_holds_twenty_two_lines_for_the_board_s_file() {
    let (mut h, mut rx) = diff_on_stoatty(SALES_FILE, 160, 40, MinimapMode::PerPane);
    let commands = frame(&mut h, &mut rx);
    let strip = strip_rect(&h).expect("a strip");

    assert_eq!(
        (minimap_declarations(&commands), strip_lines(&h, &commands)),
        (
            vec![(focused_index(&h), strip.x, strip.width, strip_store(&h))],
            board_bars(&h),
        ),
    );
}

/// A read that lands puts the bars of its pairs on the strip and cuts the
/// lines past the last of them.
#[test]
fn a_landed_read_replaces_the_strip_s_lines() {
    let (mut h, mut rx) = diff_on_stoatty(SALES_FILE, 160, 40, MinimapMode::PerPane);
    let mut commands = frame(&mut h, &mut rx);
    set_text(&h, SALES_HEAD);
    h.settle();
    commands.extend(frame(&mut h, &mut rx));

    assert_eq!(
        strip_lines(&h, &commands),
        vec![bar(&h, 96, EdgeClass::DiffText); 20]
    );
}

/// A pass that its budget stops before the diff's last pair keeps the frames
/// coming until a later one sends the rest. The 600 pairs of a file that adds
/// 580 rows to HEAD's 20 take two slices.
#[test]
fn a_long_diff_keeps_frames_coming_until_its_strip_fills() {
    let (mut h, mut rx) = diff_on_stoatty(SALES_FILE, 160, 40, MinimapMode::PerPane);
    let _ = frame(&mut h, &mut rx);
    set_text(&h, &long_sales());
    h.settle();
    {
        let id = h.stoat.active_workspace().focused_data_diff_id();
        let key = (h.stoat.active_workspace, id.expect("a focused data diff"));
        let strip = h
            .stoat
            .surface
            .ledger
            .data_diff_strips
            .get_mut(&key)
            .expect("a strip");
        strip.budget = Duration::ZERO;
    }
    let pending = [(); 2].map(|()| {
        let _ = frame(&mut h, &mut rx);
        h.stoat.minimap_build_pending
    });
    let pairs = h
        .stoat
        .active_workspace()
        .focused_data_diff()
        .map(|diff| diff.strip_marks().len());

    assert_eq!((pairs, pending), (Some(600), [true, false]));
}

/// The git status panel opened over a table diff keeps its lines in a store
/// of its own, so the diff's strip still holds the bars of its pairs.
#[test]
fn a_panel_over_a_table_diff_leaves_its_strip_s_lines() {
    let (mut h, mut rx) = diff_on_stoatty(SALES_FILE, 160, 40, MinimapMode::PerPane);
    let mut commands = frame(&mut h, &mut rx);
    h.type_text(":git status");
    h.type_keys("enter");
    h.settle();
    commands.extend(frame(&mut h, &mut rx));

    assert_eq!(
        (
            h.stoat.surface.ledger.git_status_strip.is_some(),
            strip_lines(&h, &commands)
        ),
        (true, board_bars(&h)),
    );
}

/// A Structured Diff's strip holds a line per row its body shows, the closed
/// fold as one, and Enter on the fold sends a line for each of its six rows.
#[test]
fn an_opened_fold_adds_its_rows_to_the_strip() {
    let (mut h, mut rx) = diff_on_stoatty(SETTINGS_FILE, 160, 40, MinimapMode::PerPane);
    let mut commands = frame(&mut h, &mut rx);
    let closed = strip_lines(&h, &commands);
    h.type_keys("5 j Enter");
    h.settle();
    commands.extend(frame(&mut h, &mut rx));

    assert_eq!(
        (closed, strip_lines(&h, &commands)),
        (
            tree_bars(&h, 18, [&[3, 8, 13, 15], &[9, 16], &[10, 14]]),
            tree_bars(&h, 23, [&[3, 13, 18, 20], &[14, 21], &[15, 19]]),
        ),
    );
}

/// A pane narrower than 108 columns keeps no strip, so the divider stands at
/// the pane's own middle.
#[test]
fn a_pane_under_108_columns_reserves_no_strip() {
    let mut h = drawn_diff_with(104, 30, MinimapMode::PerPane);
    assert_eq!(
        (strip_rect(&h), divider_columns(&mut h, "10244")),
        (None, vec![51])
    );
}

/// A strip at the pane's right edge leaves the body the columns left of it,
/// so the body splits at their middle and the status row splits where the
/// body does.
#[test]
fn the_status_row_splits_at_the_body_s_divider() {
    let mut h = drawn_diff_with(160, 40, MinimapMode::PerPane);
    let area = focused_area(&h);
    let strip = strip_rect(&h).expect("a strip");
    let divider = review::diff_divider_x(Rect {
        width: strip.x - area.x,
        ..area
    })
    .expect("two halves");
    let body = divider_columns(&mut h, "10244");
    let lead = " vs HEAD \u{b7} table diff  change - / 7 ";
    let (name, place) = (" NOR  repo data/sales.csv ", " row 1 \u{b7} order_id");

    assert_eq!(
        (divider, body, split_status(&h, divider)),
        (
            76,
            vec![76],
            (
                format!("{lead:<60} +2 \u{2212}2 ~4 cells "),
                format!("{name:<width$}{place}", width = 82 - place.chars().count()),
            ),
        ),
    );
}

/// The thumb covers the pairs the body shows from its first, stays put while
/// nothing moves, and follows the scroll once the cursor moves past the last.
#[test]
fn the_thumb_follows_the_scroll() {
    let (mut h, mut rx) = diff_on_stoatty(SALES_FILE, 160, 12, MinimapMode::PerPane);
    let first = thumbs(&frame(&mut h, &mut rx));
    let steady = thumbs(&frame(&mut h, &mut rx));
    h.type_keys("G");
    let moved = thumbs(&frame(&mut h, &mut rx));
    let index = focused_index(&h);

    assert_eq!(
        (place(&h), [first, steady, moved]),
        (
            ((21, 0), 13, 9),
            [
                vec![(index, 0, 9 * 256)],
                Vec::new(),
                vec![(index, 13 * 256, 9 * 256)]
            ],
        ),
    );
}

/// The single band over a focused table diff declares the diff's strip and
/// places the thumb over the pairs the body shows.
#[test]
fn the_band_shows_a_focused_table_diff_s_strip() {
    let (mut h, mut rx) = diff_on_stoatty(SALES_FILE, 160, 40, MinimapMode::Single);
    let commands = frame(&mut h, &mut rx);
    let band = h.stoat.surface.single_minimap_rect.expect("the band");
    let rows = u32::from(place(&h).2) * 256;

    assert_eq!(
        (minimap_declarations(&commands), thumbs(&commands)),
        (
            vec![(SINGLE_MINIMAP_STRIP_ID, band.x, band.width, strip_store(&h))],
            vec![(SINGLE_MINIMAP_STRIP_ID, 0, rows)],
        ),
    );
}

/// A diff that closes drops its strip's store, and a diff that opens again in
/// its place puts the thumb back over the same pairs.
#[test]
fn a_diff_that_opens_again_places_its_thumb_again() {
    let (mut h, mut rx) = diff_on_stoatty(SALES_FILE, 160, 40, MinimapMode::PerPane);
    let opened = frame(&mut h, &mut rx);
    let store = strip_store(&h);
    toggle(&mut h);
    let closed = frame(&mut h, &mut rx);
    toggle(&mut h);
    let again = frame(&mut h, &mut rx);
    let thumb = vec![(focused_index(&h), 0, u32::from(place(&h).2) * 256)];

    assert_eq!(
        (
            [&opened, &closed, &again].map(|commands| thumbs(commands)),
            drops(&closed),
        ),
        ([thumb.clone(), Vec::new(), thumb], vec![store]),
    );
}

/// With a per-pane strip the surface stops where the strip starts, so the
/// strip's ground, the header rule, and the divider span the diff's part of
/// the Island alone.
#[test]
fn a_pixel_diff_ends_where_its_strip_starts() {
    let mut h = pixel_harness(160, 40, "");
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    let h = sales_diff_in_pixels_at(h);
    let area = focused_area(&h);
    let strip = strip_rect(&h).expect("a strip");
    let [left, ..] = island(&h, area);
    let m = marks(&h, area);
    let width = i32::from(strip.x) * cell(&h)[0] - left;
    let boxes = |color: [u8; 3]| -> Vec<_> {
        m.bars
            .iter()
            .filter(|bar| bar.color == color && bar.hatch.is_none())
            .map(|bar| (bar.x, bar.y, bar.width, bar.height))
            .collect()
    };

    assert_eq!(
        (width, [STRIP, HAIRLINE].map(boxes)),
        (
            1360,
            [
                vec![(0, 0, width, 24)],
                vec![(0, 45, width, 1), ((width - 1) / 2, 0, 1, m.size[1])],
            ],
        ),
    );
}

/// A press on the strip puts the cursor on the pair that the pressed cell
/// points at, keeps its column, and scrolls the pair into view. Each cell
/// spans six of the strip's lines and points at its middle one, so the first
/// three cells land on pairs 3, 9, and 15, and the last cell on the last pair.
#[test]
fn a_press_on_the_strip_lands_the_cursor_on_that_pair() {
    let mut h = drawn_diff_with(160, 12, MinimapMode::PerPane);
    h.type_keys("l l");
    let strip = strip_rect(&h).expect("a strip");
    let cells = [strip.y, strip.y + 1, strip.y + 2, strip.bottom() - 1];
    let pairs = cells.map(|y| press_at(&mut h, strip.x, y));

    assert_eq!((pairs, place(&h)), ([3, 9, 15, 21], ((21, 2), 13, 9)));
}

/// A diff longer than the strip slides the strip's window with the scroll, as
/// the strip the terminal draws does, so a press resolves against the window
/// the scroll puts on the strip. At the last page of 600 pairs the strip's 11
/// cells show the last 66 pairs from 534, and its first cell points at 537.
#[test]
fn a_long_diff_scrubs_against_its_sliding_strip() {
    let mut h = drawn_diff_with(160, 12, MinimapMode::PerPane);
    set_text(&h, &long_sales());
    h.settle();
    h.type_keys("G");
    h.snapshot();
    let strip = strip_rect(&h).expect("a strip");
    let pressed = press_at(&mut h, strip.x, strip.y);

    assert_eq!(
        (strip.height, pressed, place(&h)),
        (11, 537, ((537, 0), 537, 9))
    );
}

/// A drag after a press on the strip moves the cursor with the pointer, and
/// the release ends the scrub.
#[test]
fn a_drag_follows_the_pointer() {
    let mut h = drawn_diff_with(160, 12, MinimapMode::PerPane);
    let strip = strip_rect(&h).expect("a strip");
    let id = h
        .stoat
        .active_workspace()
        .focused_data_diff_id()
        .expect("a focused data diff");
    let gesture = [
        (MouseEventKind::Down(MouseButton::Left), strip.y),
        (MouseEventKind::Drag(MouseButton::Left), strip.bottom() - 1),
        (MouseEventKind::Up(MouseButton::Left), strip.bottom() - 1),
    ]
    .map(|(kind, y)| {
        h.stoat.update(mouse_event(kind, strip.x, y));
        (place(&h).0.0, h.stoat.minimap_drag)
    });

    let drag = Some(MinimapDrag::DataDiff(id));
    assert_eq!(gesture, [(3, drag), (21, drag), (21, None)]);
}

/// The single band scrubs a focused table diff, as it scrubs a focused
/// editor.
#[test]
fn the_band_scrubs_a_focused_table_diff() {
    let mut h = drawn_diff_with(160, 12, MinimapMode::Single);
    let band = h.stoat.surface.single_minimap_rect.expect("the band");
    let id = h
        .stoat
        .active_workspace()
        .focused_data_diff_id()
        .expect("a focused data diff");
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        band.x,
        band.y + 1,
    ));

    assert_eq!(
        (place(&h).0, h.stoat.minimap_drag),
        ((9, 0), Some(MinimapDrag::DataDiff(id))),
    );
}
