use ratatui::{buffer::Buffer, layout::Rect, style::Color};
use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};
use stoat::{
    action_handlers::{self, pane},
    data_diff::{self, DataDiffBody},
    pane::{Axis, View},
    render::review,
    test_fixture::table::{SALES_HEAD, SALES_WORK},
    test_harness::TestHarness,
    theme::scope,
    theme_colors::style_rgb,
    workspace::{self, diff::DiffBase},
};
use stoat_action::{DiffFiles, SplitRight};
use stoatty_protocol::command::{Command, decode_stream};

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
    let ws = h.stoat.active_workspace();
    let id = ws
        .buffers
        .id_for_path(Path::new(SALES))
        .expect("the file's buffer");
    let buffer = ws.buffers.get(id).expect("the file's buffer");
    let mut buffer = buffer.write().expect("buffer poisoned");
    let len = buffer.rope().len();
    buffer.edit(0..len, text);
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
