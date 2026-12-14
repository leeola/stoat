use ratatui::{buffer::Buffer, layout::Rect, style::Color};
use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};
use stoat::{
    EventLoop,
    action_handlers::{self, pane},
    app::{UpdateEffect, WindowIpc},
    buffer::BufferId,
    data_diff::{self, DataDiffBody},
    data_view::Presentation,
    pane::{Axis, DockPanel, DockSide, DockVisibility, FocusTarget, View},
    render::review,
    table::TABLE_RUN_DEBOUNCE,
    test_fixture::table::{SALES_HEAD, SALES_WORK},
    test_harness::TestHarness,
    theme::scope,
    theme_colors::style_rgb,
    workspace::{self, diff::DiffBase},
};
use stoat_action::{DataDiffOpen, DiffFiles, ShowDataView, ShowText, SplitRight};
use stoatty_protocol::{
    command::{Command, decode_stream},
    window_ipc::{MouseButton, MouseKind, WindowIpcEvent},
};

/// The TableDiff board's sales file, whose working text differs from HEAD.
const SALES: &str = "/repo/data/sales.csv";

/// A harness `width` by `height` whose focused pane shows the grid of
/// [`SALES`].
fn sales_grid(width: u16, height: u16) -> TestHarness {
    let mut h = TestHarness::with_size(width, height);
    h.stage_review_scenario("/repo", &[("data/sales.csv", SALES_HEAD, SALES_WORK)]);
    // The root resolved as no repository before the seed, and the diff chord
    // binds only in a repository.
    h.stoat.active_workspace_mut().repo_root = Some(PathBuf::from("/repo"));
    h.open_file(Path::new(SALES));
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
        DataDiffBody::Pending | DataDiffBody::Failed(_) => None,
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

/// The backgrounds across cells `xs` of row `y`, one per run of equal cells.
fn bg_runs(buf: &Buffer, y: u16, xs: Range<u16>) -> Vec<Color> {
    let mut bgs: Vec<Color> = xs.map(|x| buf[(x, y)].bg).collect();
    bgs.dedup();
    bgs
}

/// The cell rects the frame's hatched bars cover, each with its fill and its
/// hatch color.
fn hatched_rects(h: &TestHarness) -> Vec<(Rect, [u8; 3], [u8; 3])> {
    decode_stream(&h.stoat.apc_scene.all_bytes())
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

/// The text of the status row, the one row that reads `table diff`, with the
/// bar's rule read as the blanks it fills.
fn status_row(h: &TestHarness) -> String {
    let y = row_of(h, "table diff");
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
    let y = row_of(h, "table diff");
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
        let state = h.stoat.active_workspace().to_state();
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
    let cursors = [MouseButton::Back, MouseButton::Back, MouseButton::Forward].map(|button| {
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
            format!("{lead:<63} +2 \u{2212}2 ~4 cells "),
            format!("{name:<width$}{place}", width = 79 - place.chars().count()),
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

#[test]
fn a_diff_with_no_changes_reads_no_counts() {
    let mut h = drawn_diff(160, 40);
    set_text(&h, SALES_HEAD);
    h.settle();
    let (base, _) = status_halves(&mut h);

    assert_eq!(
        (base, walk_to(&mut h, "] g")),
        (
            format!("{:<79}", " vs HEAD \u{b7} table diff  change - / 0 "),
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

/// The data chord on the text diff of a JSON file turns the file and keeps
/// the diff, since only a CSV or TSV file has a Table Diff.
#[test]
fn the_data_chord_keeps_the_text_diff_of_a_structured_file() {
    let mut h = TestHarness::with_size(160, 40);
    h.stage_review_scenario("/repo", &[("data/a.json", "{\"a\": 1}\n", "{\"a\": 2}\n")]);
    h.stoat.active_workspace_mut().repo_root = Some(PathBuf::from("/repo"));
    h.open_file(Path::new("/repo/data/a.json"));
    h.settle();
    toggle(&mut h);
    let before = (h.stoat.current_view(), shown(&h));
    h.type_keys("space T t");
    h.settle();

    assert_eq!(
        (before, h.stoat.current_view(), shown(&h)),
        (
            (Some("diff"), Some(Presentation::DataView)),
            Some("diff"),
            Some(Presentation::Text)
        ),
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
