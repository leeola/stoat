use crossterm::event::{MouseButton, MouseEventKind};
use std::{collections::HashMap, path::PathBuf};
use stoat::{
    apc_emit,
    app::{ModalKind, MIN_PREVIEW_ROWS},
    commit_list::Preview,
    commit_picker::{CommitColumn, CommitPicker, CommitPickerRole},
    render::commit_picker::MIN_LIST_ROWS,
    test_fixture::{
        commit_picker::{
            graph_theme, graph_theme_with, merge_history, node_discs, picker, GRAPH_BG,
        },
        render_commit_picker::{painted, painted_graph},
    },
    EventLoop,
};
use stoatty_protocol::command;

/// The `modal == commit_picker` keymap block reaches the handlers, over a
/// picker opened the way a user opens one.
///
/// Worth pinning because an unresolvable action name in config.stcfg is
/// silently dropped, so a mistyped binding would leave the modal inert with
/// nothing else to catch it. Opening through `:git ls` rather than
/// installing the picker by hand is what makes that real. The block is
/// gated on insert mode, and only the true open path proves the picker
/// lands there.
#[test]
fn the_keymap_block_drives_the_picker() {
    let mut h = seeded_repo_harness();
    h.type_text(":git ls");
    h.type_keys("enter");
    h.settle();
    let selected = |h: &stoat::test_harness::TestHarness| {
        h.stoat
            .commit_picker
            .as_ref()
            .and_then(|p| p.selected_commit())
            .map(|c| c.sha.to_string())
    };
    assert_eq!(
        selected(&h).as_deref(),
        Some("c3d4e5f6"),
        "the browser opens on the newest commit"
    );

    h.type_keys("down");
    h.settle();
    assert_eq!(
        selected(&h).as_deref(),
        Some("b2c3d4e5"),
        "Down steps one commit back through history"
    );

    h.type_keys("ctrl-f");
    h.settle();
    assert_eq!(
        selected(&h).as_deref(),
        Some("a1b2c3d4"),
        "Ctrl-f pages by half the viewport, which this short list clamps \
         to the oldest commit"
    );

    h.type_keys("ctrl-b");
    h.settle();
    assert_eq!(
        selected(&h).as_deref(),
        Some("c3d4e5f6"),
        "and Ctrl-b pages back the same distance"
    );

    h.type_keys("escape");
    h.settle();
    assert!(h.stoat.commit_picker.is_none(), "Escape closes the picker");
}

/// The seeded history puts `main` on the newest commit and `feature` one
/// back, leaving the oldest with no branch, so the jumps have a tip to reach
/// in one direction and nothing to reach in the other.
#[test]
fn the_keymap_block_jumps_between_branch_tips() {
    let mut h = seeded_repo_harness();
    h.type_text(":git ls");
    h.type_keys("enter");
    h.settle();
    let selected = |h: &stoat::test_harness::TestHarness| {
        h.stoat
            .commit_picker
            .as_ref()
            .and_then(|p| p.selected_commit())
            .map(|c| c.sha.to_string())
    };

    h.type_keys("ctrl-down");
    h.settle();
    assert_eq!(
        selected(&h).as_deref(),
        Some("b2c3d4e5"),
        "Ctrl-Down jumps down the list to feature's tip"
    );

    h.type_keys("ctrl-down");
    h.settle();
    assert_eq!(
        selected(&h).as_deref(),
        Some("b2c3d4e5"),
        "the oldest commit carries no branch, so there is nowhere further \
         down to jump"
    );

    h.type_keys("ctrl-up");
    h.settle();
    assert_eq!(
        selected(&h).as_deref(),
        Some("c3d4e5f6"),
        "and Ctrl-Up jumps back up to main's tip"
    );
}

/// The two roles share every row, so the header's label is the only thing
/// telling the user whether picking a commit starts a review or just closes
/// the listing.
#[test]
fn the_header_names_the_role_the_picker_was_opened_for() {
    let mut h = seeded_picker_harness();
    h.snapshot();
    let pick_base = h.rendered_text();
    assert!(
        pick_base.contains("Commits \u{00B7} review from commit"),
        "a base picker says what selecting a row will start:\n{pick_base}"
    );
    assert!(
        !pick_base.contains(" git log "),
        "and does not also claim to be a listing"
    );

    let mut h = seeded_repo_harness();
    h.type_text(":git ls");
    h.type_keys("enter");
    h.settle();
    h.snapshot();
    let browse = h.rendered_text();
    assert!(
        browse.contains("Commits \u{00B7} git log"),
        "a browser names itself for what it shows:\n{browse}"
    );
    assert!(
        !browse.contains(" review from commit "),
        "and never offers to start a review it will not start"
    );
}

/// Foreground of the header cell under `label`, on the row the labels are
/// painted on.
fn header_fg(h: &stoat::test_harness::TestHarness, label: &str) -> ratatui::style::Color {
    let text = h.rendered_text();
    let (y, line) = text
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("Commit") && line.contains("Branch"))
        .expect("the header row is painted");
    let x = line.find(label).expect("the label is painted") as u16;
    h.rendered_buffer()[(x, y as u16)].fg
}

/// Scoping is only usable if the table says which column it scoped to, so
/// the active header has to look different from the rest.
#[test]
fn a_scoped_column_stands_out_from_the_dimmed_ones() {
    let mut h = seeded_picker_harness();
    h.snapshot();
    assert_eq!(
        header_fg(&h, "Commit"),
        header_fg(&h, "Title"),
        "with no column scoped every header reads the same"
    );

    h.stoat
        .commit_picker
        .as_mut()
        .expect("picker open")
        .filter_column = Some(CommitColumn::Title);
    h.snapshot();
    assert_ne!(
        header_fg(&h, "Title"),
        header_fg(&h, "Commit"),
        "the scoped column's header separates from the others"
    );
    assert_eq!(
        header_fg(&h, "Commit"),
        header_fg(&h, "Author"),
        "and every column it is not scoped to still reads alike"
    );
}

fn wheel(h: &mut stoat::test_harness::TestHarness, down: bool, col: u16, row: u16) {
    use crossterm::event::{Event, KeyModifiers, MouseEvent, MouseEventKind};
    h.stoat.update(Event::Mouse(MouseEvent {
        kind: if down {
            MouseEventKind::ScrollDown
        } else {
            MouseEventKind::ScrollUp
        },
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    }));
}

fn press(h: &mut stoat::test_harness::TestHarness, kind: MouseEventKind, col: u16, row: u16) {
    use crossterm::event::{Event, KeyModifiers, MouseEvent};
    h.stoat.update(Event::Mouse(MouseEvent {
        kind,
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    }));
}

fn layout(
    h: &stoat::test_harness::TestHarness,
) -> stoat::render::commit_picker::CommitPickerLayout {
    let lanes = h.stoat.commit_picker.as_ref().and_then(|p| p.graph_lanes);
    stoat::render::commit_picker::commit_picker_layout(
        h.stoat.size(),
        lanes,
        0,
        stoat::app::modal_split_share(&h.stoat.modal_split, ModalKind::CommitPicker),
    )
    .expect("the picker fits the test terminal")
}

/// Every APC command emitted since the last drain.
fn drained_apc(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>) -> Vec<command::Command> {
    let mut cmds = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        cmds.extend(command::decode_stream(&batch));
    }
    cmds
}

/// The picker's selected commit with its diff built, so the preview has
/// something to pool. Panics if the background build never lands.
fn harness_with_preview() -> stoat::test_harness::TestHarness {
    built_preview(seeded_picker_harness())
}

/// A picker over one commit that adds a 60-line file, with its diff built.
/// The diff outgrows the preview pane at both cell sizes, so a scroll past
/// its end clamps short of row 0.
///
/// The file's path wraps its chunk label in the 94 column preview and fits
/// on one line at the 169 columns of Preview Scale, so a clamp that counts
/// rows at the wrong width lands on the wrong row.
fn long_diff_harness() -> stoat::test_harness::TestHarness {
    let mut h = stoat::test_harness::TestHarness::default();
    h.resize(100, 24);
    let text: String = (1..=60).map(|n| format!("line {n}\n")).collect();
    let path =
        "stoat_tests/tests/preview/a_chunk_label_long_enough_to_wrap_in_the_preview_but_not_at_preview_scale.txt";
    h.seed_linear_history(
        "/repo",
        &[("a1b2c3d4", "feat: add a file", &[(path, text.as_str())])],
    );
    h.fake_git()
        .add_repo("/repo")
        .branch("main", "a1b2c3d4")
        .set_head_branch("main");
    h.stoat.active_workspace_mut().git_root = "/repo".into();

    let repo = h
        .stoat
        .git_host
        .discover(std::path::Path::new("/repo"))
        .expect("seeded repo");
    let commits = repo.log_from("a1b2c3d4", 100);
    let executor = h.stoat.executor.clone();
    let mut picker = CommitPicker::new(
        h.stoat.active_workspace_mut(),
        executor,
        CommitPickerRole::PickBase,
        PathBuf::from("/repo"),
        repo,
        "a1b2c3d4".to_string(),
        SEEDED_NOW_EPOCH,
    );
    picker.set_commits(commits, HashMap::new(), "");
    h.stoat.commit_picker = Some(picker);
    built_preview(h)
}

/// `h` once its picker's selected commit has its diff built. Panics if the
/// background build never lands.
fn built_preview(mut h: stoat::test_harness::TestHarness) -> stoat::test_harness::TestHarness {
    h.settle();
    h.snapshot();
    h.settle();
    let picker = h.stoat.commit_picker.as_ref().expect("open");
    let sha = picker
        .selected_commit()
        .expect("a row is selected")
        .sha
        .clone();
    assert!(
        matches!(picker.preview_sessions.get(&sha), Preview::Built(_)),
        "the selected commit's diff builds during settle"
    );
    h
}

#[test]
fn the_diff_preview_is_pooled_and_retired() {
    use stoatty_protocol::command::{Command, PoolDropCommand, PoolKind, PoolRegionCommand};

    let mut h = harness_with_preview();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    apc_emit::emit_smooth_scroll(&mut h.stoat);
    let preview = layout(&h).preview.expect("the diff pane is present");
    let expected = PoolRegionCommand {
        pool: stoat::pool_state::non_pane_pool::COMMIT_PICKER_PREVIEW,
        top: preview.y,
        left: preview.x,
        width: preview.width,
        height: preview.height,
        window: 0,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    };
    assert!(
        drained_apc(&mut rx).contains(&Command::PoolRegion(expected)),
        "the diff declares a pool at the preview rect"
    );

    h.stoat.commit_picker = None;
    apc_emit::emit_smooth_scroll(&mut h.stoat);
    assert!(
        drained_apc(&mut rx).contains(&Command::PoolDrop(PoolDropCommand {
            pool: stoat::pool_state::non_pane_pool::COMMIT_PICKER_PREVIEW,
        })),
        "closing the picker retires it"
    );
}

/// A stoatty that draws scaled pools takes the diff as a resident pool at
/// Preview Scale, and the emit paints its pages at the scaled grid.
/// Scrolled past its end, the pool rests where the diff's last row meets
/// the bottom of the scaled rows.
#[test]
fn the_commit_picker_preview_declares_a_scaled_pool() {
    use stoatty_protocol::command::PoolKind;

    let preview = layout(&long_diff_harness())
        .preview
        .expect("the diff pane is present");
    let (rows, cols) = scaled_preview_grid(preview);
    let emitted = emitted_preview_pool(stoatty_protocol::POOL_SCALE_PROTOCOL);
    let (filled, painted) = &emitted.first_page;

    assert!(
        emitted.diff_rows > usize::from(rows) && !painted.is_empty(),
        "the diff outgrows the scaled pane and draws components on its page"
    );
    assert_eq!(
        (
            emitted.region.kind,
            emitted.region.resident,
            emitted.row,
            filled == painted,
        ),
        (
            PoolKind::Scaled {
                scale: stoat::picker::PREVIEW_SCALE,
                rows,
                cols,
            },
            true,
            Some(emitted.diff_rows - usize::from(rows)),
            true,
        ),
    );
}

/// A stoatty before the scaled pool protocol draws no scaled pool, so the
/// diff keeps its grid pool.
#[test]
fn the_commit_picker_preview_keeps_a_grid_pool_before_protocol_38() {
    use stoatty_protocol::command::PoolKind;

    let emitted = emitted_preview_pool(stoatty_protocol::POOL_SCALE_PROTOCOL - 1);

    assert_eq!(
        (emitted.region.kind, emitted.region.resident),
        (PoolKind::Grid, false),
    );
}

/// Outside stoatty a scroll past the diff's end clamps by the rows the
/// preview paints at its width, which count every line its wrapped chunk
/// label takes.
#[test]
fn a_diff_preview_clamps_by_the_lines_its_wrapped_label_takes() {
    let mut h = long_diff_harness();
    h.stoat.commit_picker.as_mut().expect("open").preview_scroll = usize::MAX;
    h.stoat.render();

    let preview = layout(&h).preview.expect("the diff pane is present");
    let diff_rows = selected_diff_rows(&h, preview.width);
    let scroll = h.stoat.commit_picker.as_ref().expect("open").preview_scroll;

    assert!(
        diff_rows > selected_diff_rows(&h, u16::MAX),
        "the chunk label wraps at the preview's width"
    );
    assert_eq!(scroll, diff_rows - usize::from(preview.height));
}

/// At Preview Scale the live diff leaves its cells blank for the resident
/// pool, and the render clamps the scroll by the scaled rows the pool shows
/// rather than by the rect's grid rows.
#[test]
fn a_scaled_diff_preview_blanks_its_cells_and_clamps_by_scaled_rows() {
    let mut h = long_diff_harness();
    draws_scaled_pools(&mut h, stoatty_protocol::POOL_SCALE_PROTOCOL);
    h.stoat.commit_picker.as_mut().expect("open").preview_scroll = usize::MAX;
    let buf = h.stoat.render();

    let preview = layout(&h).preview.expect("the diff pane is present");
    let (rows, cols) = scaled_preview_grid(preview);
    let diff_rows = selected_diff_rows(&h, cols);
    let blank = stoat::render::surface_blank(&h.stoat.theme);
    let blanked = (preview.top()..preview.bottom())
        .all(|y| (preview.left()..preview.right()).all(|x| buf[(x, y)] == blank));
    let scroll = h.stoat.commit_picker.as_ref().expect("open").preview_scroll;

    assert!(
        diff_rows > usize::from(rows),
        "the diff outgrows the scaled pane"
    );
    assert_eq!((scroll, blanked), (diff_rows - usize::from(rows), true));
}

/// The detail keys step the diff by half the rows on show. Those are the
/// rect's grid rows before the scaled pool protocol and the scaled rows
/// from it on.
#[test]
fn the_preview_rows_are_the_scaled_rows_at_preview_scale() {
    let mut h = harness_with_preview();
    let preview = layout(&h).preview.expect("the diff pane is present");
    let (rows, _) = scaled_preview_grid(preview);

    let mut answered = Vec::new();
    for protocol in [
        stoatty_protocol::POOL_SCALE_PROTOCOL - 1,
        stoatty_protocol::POOL_SCALE_PROTOCOL,
    ] {
        draws_scaled_pools(&mut h, protocol);
        answered.push(stoat::render::modal_surfaces::modal_preview_rows(&h.stoat));
    }

    assert_eq!(
        answered,
        [Some(usize::from(preview.height)), Some(usize::from(rows))],
    );
}

/// Make `h`'s terminal a stoatty at `protocol` with a 9 by 18 px cell.
fn draws_scaled_pools(h: &mut stoat::test_harness::TestHarness, protocol: u32) {
    h.stoat.stoatty = true;
    h.stoat.stoatty_protocol = protocol;
    h.stoat.cell_pixels = Some((9, 18));
}

/// The `(rows, cols)` of Preview Scale cells over `preview` at a 9 by 18 px
/// cell.
fn scaled_preview_grid(preview: ratatui::layout::Rect) -> (u16, u16) {
    stoat_widgets::pool::scaled_grid(
        preview.width,
        preview.height,
        [9, 18],
        stoat::picker::PREVIEW_SCALE,
    )
}

/// The row count of the selected commit's built diff, painted `width` cells
/// wide.
fn selected_diff_rows(h: &stoat::test_harness::TestHarness, width: u16) -> usize {
    let picker = h.stoat.commit_picker.as_ref().expect("open");
    let sha = &picker.selected_commit().expect("a row is selected").sha;
    let Preview::Built(session) = picker.preview_sessions.get(sha) else {
        panic!("the selected commit's diff is built");
    };
    stoat::render::commits::preview_row_count(session, width)
}

/// What an emit from a stoatty sends for the diff's pool.
struct EmittedPreview {
    region: command::PoolRegionCommand,
    /// The row the pool's scroll target lands on, when the emit sends one.
    row: Option<usize>,
    /// The row count of the selected commit's diff.
    diff_rows: usize,
    /// The components of the first page the emit fills, then those of the
    /// same page painted at the region's page grid.
    first_page: (Vec<command::Command>, Vec<command::Command>),
}

/// What an emit from a stoatty at `protocol` sends for the long diff's pool,
/// with the preview scrolled past its end.
fn emitted_preview_pool(protocol: u32) -> EmittedPreview {
    use stoatty_protocol::command::Command;

    let mut h = long_diff_harness();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    draws_scaled_pools(&mut h, protocol);
    h.stoat.commit_picker.as_mut().expect("open").preview_scroll = usize::MAX;
    apc_emit::emit_smooth_scroll(&mut h.stoat);

    let pool = stoat::pool_state::non_pane_pool::COMMIT_PICKER_PREVIEW;
    let commands = drained_apc(&mut rx);
    let region = commands
        .iter()
        .find_map(|command| match command {
            Command::PoolRegion(region) if region.pool == pool => Some(*region),
            _ => None,
        })
        .expect("the diff declares its pool");
    let rows = usize::from(region.page_rows());
    let row = commands.iter().find_map(|command| match command {
        Command::Scroll(scroll) if scroll.pool == pool => {
            let within = (usize::from(scroll.fraction) * rows + 32768) / 65536;
            Some(scroll.page as usize * rows + within)
        },
        _ => None,
    });

    let fill_at = commands
        .iter()
        .position(|command| matches!(command, Command::Fill(fill) if fill.pool == pool));
    let first_page = fill_at.map_or_else(
        || (Vec::new(), Vec::new()),
        |at| {
            let Command::Fill(fill) = &commands[at] else {
                unreachable!("the position matched a fill");
            };
            let filled = commands[at + 1..]
                .iter()
                .take_while(|command| !matches!(command, Command::FillEnd))
                .cloned()
                .collect();
            let picker = h.stoat.commit_picker.as_ref().expect("open");
            let sha = &picker.selected_commit().expect("a row is selected").sha;
            let Preview::Built(session) = picker.preview_sessions.get(sha) else {
                panic!("the selected commit's diff is built");
            };
            let painted =
                command::decode_stream(&stoat::smooth_scroll::render_commit_picker_preview_page(
                    session,
                    fill.index,
                    &h.stoat.theme,
                    stoat::render::commits::PreviewDials::from_stoat(&h.stoat),
                    region.page_cols(),
                    region.page_rows(),
                ));
            (filled, painted)
        },
    );

    EmittedPreview {
        region,
        row,
        diff_rows: selected_diff_rows(&h, region.page_cols()),
        first_page,
    }
}

/// A page and the live painter show the same diff rows for the same offset,
/// so a glide shows no shift as the pool composites over them.
#[test]
fn a_preview_page_paints_what_the_live_skip_shows() {
    let h = harness_with_preview();
    let preview = layout(&h).preview.expect("the diff pane is present");
    let picker = h.stoat.commit_picker.as_ref().expect("open");
    let sha = picker
        .selected_commit()
        .expect("a row is selected")
        .sha
        .clone();
    let Preview::Built(session) = picker.preview_sessions.get(&sha) else {
        panic!("the diff was built above");
    };

    let area = ratatui::layout::Rect::new(0, 0, preview.width, preview.height);
    for page in [0u64, 1] {
        let dials = stoat::render::commits::PreviewDials::from_stoat(&h.stoat);
        let pooled = stoat::smooth_scroll::render_commit_picker_preview_page(
            session,
            page,
            &h.stoat.theme,
            dials,
            preview.width,
            preview.height,
        );

        let mut live = stoat::smooth_scroll::page_buffer(area, &h.stoat.theme);
        let mut scene = stoat_widgets::ApcScene::new();
        stoat::render::commits::render_commit_preview(
            session,
            &h.stoat.theme,
            area,
            page as usize * preview.height as usize,
            dials,
            &mut live,
            &mut scene,
        );
        let mut expected = stoat::render::serialize_buffer(&live);
        expected.extend_from_slice(scene.buffer());

        assert_eq!(pooled, expected, "page {page} matches the live skip");
    }
}

#[test]
fn the_commit_table_is_pooled_and_retired() {
    use stoatty_protocol::command::{Command, PoolDropCommand, PoolKind, PoolRegionCommand};

    let mut h = seeded_picker_harness();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    apc_emit::emit_smooth_scroll(&mut h.stoat);
    let body = layout(&h).body();
    let expected = PoolRegionCommand {
        pool: stoat::pool_state::non_pane_pool::COMMIT_PICKER_LIST,
        top: body.y,
        left: body.x,
        width: body.width,
        height: body.height,
        window: 0,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    };
    assert!(
        drained_apc(&mut rx).contains(&Command::PoolRegion(expected)),
        "the picker declares a pool spanning its graph column and table"
    );

    h.stoat.commit_picker = None;
    apc_emit::emit_smooth_scroll(&mut h.stoat);
    assert!(
        drained_apc(&mut rx).contains(&Command::PoolDrop(PoolDropCommand {
            pool: stoat::pool_state::non_pane_pool::COMMIT_PICKER_LIST,
        })),
        "closing the picker retires its pool"
    );
}

/// A pooled page and the live painter cover the same rows with the same
/// geometry, so a glide shows no shift as the pool composites over them.
#[test]
fn page_zero_paints_what_the_live_table_paints() {
    let h = seeded_picker_harness();
    let picker = h.stoat.commit_picker.as_ref().expect("open");
    let body = layout(&h).body();
    let lanes = picker.graph_lanes;

    let pooled = stoat::smooth_scroll::render_commit_picker_list_page(
        picker,
        lanes,
        0,
        &h.stoat.theme,
        body.width,
        body.height,
    );

    let mut live = stoat::smooth_scroll::page_buffer(
        ratatui::layout::Rect::new(0, 0, body.width, body.height),
        &h.stoat.theme,
    );
    let graph_cells = lanes
        .map(stoat::render::commit_picker::graph_width)
        .unwrap_or(0);
    let table = ratatui::layout::Rect::new(graph_cells, 0, body.width - graph_cells, body.height);
    stoat::render::commit_picker::paint_commit_picker_rows(
        picker,
        0,
        ratatui::layout::Rect::new(table.x, 0, table.width, 0),
        table,
        &h.stoat.theme,
        false,
        &mut live,
        &mut stoat_widgets::ApcScene::new(),
    );
    let live_bytes = stoat::render::serialize_buffer(&live);

    assert!(
        pooled.starts_with(&live_bytes),
        "the page's cells match the live painter's before its graph frames"
    );
}

#[test]
fn the_graph_column_shifts_the_table_right() {
    let h = seeded_picker_harness();
    let size = h.stoat.size();

    let default_split = stoat::picker::DEFAULT_LIST_SHARE;
    let without = stoat::render::commit_picker::commit_picker_layout(size, None, 0, default_split)
        .expect("fits");
    let with = stoat::render::commit_picker::commit_picker_layout(size, Some(1), 0, default_split)
        .expect("fits");

    assert!(without.graph.is_none());
    let graph = with.graph.expect("one lane reserves a column");
    assert_eq!(graph.width, 3, "two cells for the lane plus a separator");
    assert_eq!(with.list.x, without.list.x + 3, "the table starts after it");
    assert_eq!(with.list.width, without.list.width - 3);
    assert_eq!(
        with.preview.map(|r| r.width),
        without.preview.map(|r| r.width),
        "the diff keeps the modal's full width"
    );
}

/// The table/diff separator is draggable, so the share the drag records has
/// to move the boundary while the floor that keeps the history readable
/// survives a drag all the way to the top.
#[test]
fn the_share_moves_the_table_diff_boundary_down_to_its_floor() {
    let size = seeded_picker_harness().stoat.size();
    let layout = |share| {
        stoat::render::commit_picker::commit_picker_layout(size, None, 0, share).expect("fits")
    };

    let default = layout(stoat::picker::DEFAULT_LIST_SHARE);
    let tall = layout(7_000);
    assert!(
        tall.list.height > default.list.height,
        "a larger share gives the table more rows: {} vs {}",
        tall.list.height,
        default.list.height
    );
    assert_eq!(
        tall.preview.map(|r| r.height),
        Some(default.list.height + default.preview.expect("a diff fits").height - tall.list.height),
        "and the diff gives up exactly what the table gained"
    );

    assert_eq!(
        layout(0).list.height,
        MIN_LIST_ROWS,
        "a share dragged to nothing still leaves the table its floor"
    );
}

#[test]
fn a_rich_theme_strokes_the_graph_and_writes_no_glyphs() {
    let h = seeded_picker_harness();
    let p = h.stoat.commit_picker.as_ref().expect("open");
    let (buf, mut scene) = painted_graph(p, &h.stoat.theme, true);

    let frames = scene
        .buffer()
        .windows(b"polyline".len())
        .filter(|w| *w == b"polyline")
        .count();
    assert!(
        frames >= 3,
        "a three-commit history strokes at least one node per row, got {frames}"
    );
    assert!(
        buf.content().iter().all(|cell| cell.symbol() == " "),
        "the stroked path writes no glyphs"
    );
}

#[test]
fn a_theme_without_rgb_falls_back_to_glyphs() {
    let h = seeded_picker_harness();
    let p = h.stoat.commit_picker.as_ref().expect("open");
    let (buf, mut scene) = painted_graph(p, &stoat::theme::Theme::empty(), true);

    assert!(scene.buffer().is_empty(), "the fallback emits no frames");
    let painted: String = (0..3)
        .map(|y| buf.cell((0, y)).expect("in bounds").symbol().to_owned())
        .collect();
    assert_eq!(
        painted, "◉◉●",
        "each row's node lands in lane 0, and the two branch tips take the \
         ringed glyph while the commit under them takes the plain one"
    );

    let merge = picker(merge_history(), &[], "mmm0000");
    let (buf, _) = painted_graph(&merge, &stoat::theme::Theme::empty(), true);
    assert_eq!(
        buf.cell((0, 0)).expect("in bounds").symbol(),
        "○",
        "and a merge takes the hollow glyph, the fallback's stand-in for \
         the ring the stroked path draws"
    );
}

/// A branch tip is the row a reader navigates by, so it has to be tellable
/// from the history running past it at a glance.
#[test]
fn a_branch_tip_strokes_a_wider_node_in_a_stronger_color() {
    use stoat::render::commit_picker::{BRANCH_NODE_DIAMETER, NODE_DIAMETER, NODE_HALO};

    let h = seeded_picker_harness();
    let p = h.stoat.commit_picker.as_ref().expect("open");
    let (_, mut scene) = painted_graph(p, &graph_theme(), true);
    let nodes = node_discs(&mut scene);

    let widths: Vec<u16> = nodes.iter().map(|&(width, _)| width).collect();
    assert_eq!(
        widths,
        [
            BRANCH_NODE_DIAMETER + NODE_HALO,
            BRANCH_NODE_DIAMETER,
            BRANCH_NODE_DIAMETER + NODE_HALO,
            BRANCH_NODE_DIAMETER,
            NODE_DIAMETER + NODE_HALO,
            NODE_DIAMETER,
        ],
        "main and feature sit on the first two rows and draw wide nodes, \
         leaving the commit below them an ordinary one, and each rides a \
         halo a touch wider than itself"
    );
    assert_eq!(
        nodes[0].1, GRAPH_BG,
        "the halo is drawn in the modal background, which is what cuts the \
         node out of the lane running through it"
    );
    assert_ne!(
        nodes[1].1, nodes[5].1,
        "and a tip keeps the raw lane color rather than the blended one \
         every other node shares"
    );
}

/// A lane takes the theme's `vcs.lane` color, and a lane the theme leaves
/// unset keeps its built-in one. A tip's node shows the lane color
/// unblended.
#[test]
fn the_lanes_take_the_themes_lane_colors() {
    let h = seeded_picker_harness();
    let p = h.stoat.commit_picker.as_ref().expect("open");
    let tip_color = |theme: &stoat::theme::Theme| {
        let (_, mut scene) = painted_graph(p, theme, true);
        node_discs(&mut scene)[1].1
    };

    assert_eq!(
        [
            tip_color(&graph_theme()),
            tip_color(&graph_theme_with(r##"vcs.lane.1.fg = "#010203";"##)),
        ],
        [[122, 162, 247], [1, 2, 3]],
        "the first lane's tip, built in and then themed"
    );
}

/// Under the plate look the graph stands on the table's Island, so its node
/// halos and merge holes paint the Island's surface, not the modal's.
#[test]
fn under_the_plate_the_graph_paints_the_island_surface() {
    const SURFACE: [u8; 3] = [0x17, 0x19, 0x1e];

    let mut h = seeded_picker_harness();
    let mut picker = h.stoat.commit_picker.take().expect("open");
    let theme =
        graph_theme_with(r##"ui.surface.ground.bg = "#0c0e11"; ui.background.bg = "#17191e";"##);
    let chrome = stoat::render::editor::resolve_chrome(&theme);
    let dials = stoat::render::commits::PreviewDials::from_stoat(&h.stoat);
    let area = ratatui::layout::Rect::new(0, 0, 160, 40);
    let mut buf = ratatui::buffer::Buffer::empty(area);
    let mut scene = stoat_widgets::ApcScene::new();
    scene.set_nudge_protocol(true);
    stoat::render::commit_picker::render_commit_picker(
        &mut picker,
        h.stoat.active_workspace_mut(),
        &theme,
        &chrome,
        area,
        0,
        stoat::picker::DEFAULT_LIST_SHARE,
        dials,
        &mut buf,
        &mut scene,
    );

    let mut grounds: Vec<[u8; 3]> = node_discs(&mut scene)
        .into_iter()
        .map(|(_, color)| color)
        .filter(|&color| color == GRAPH_BG || color == SURFACE)
        .collect();
    grounds.dedup();
    assert_eq!(grounds, [SURFACE]);
}

/// HEAD's node fills in the text color, and every other node keeps its own.
#[test]
fn heads_node_fills_in_the_text_color() {
    let h = seeded_picker_harness();
    let p = h.stoat.commit_picker.as_ref().expect("open");
    let theme = graph_theme();
    let colors = |graph: &stoat::render::commit_picker::GraphPaint<'_>| {
        let (_, mut scene) = painted(graph, &theme, true);
        node_discs(&mut scene)
            .into_iter()
            .map(|(_, color)| color)
            .collect::<Vec<_>>()
    };
    let plain = stoat::render::commit_picker::picker_graph(p, &theme);
    let headed = stoat::render::commit_picker::GraphPaint {
        head: Some(&p.commits[2].sha),
        ..stoat::render::commit_picker::picker_graph(p, &theme)
    };

    let mut expected = colors(&plain);
    expected[5] = [0xff, 0xff, 0xff];
    assert_eq!(
        colors(&headed),
        expected,
        "only the third row's fill changes, to the text color"
    );
}

/// An RGB theme says nothing about whether the host can stroke a path. A
/// foreign terminal running one used to get an empty column where the graph
/// belongs, so the glyph lanes have to come back on the host, not the theme.
#[test]
fn a_dead_scene_draws_the_graph_as_glyphs_despite_an_rgb_theme() {
    let h = seeded_picker_harness();
    let p = h.stoat.commit_picker.as_ref().expect("open");
    let (buf, mut scene) = painted_graph(p, &graph_theme(), false);

    let painted: String = (0..3)
        .map(|y| buf.cell((0, y)).expect("in bounds").symbol().to_owned())
        .collect();
    assert_eq!(
        painted, "◉◉●",
        "the same glyph lanes a non-RGB theme has always drawn"
    );
    assert!(
        scene.buffer().is_empty(),
        "and no stroked path is built for a host that cannot show one"
    );
}

/// The picker covers the pane behind it, so a wheel anywhere over it has to
/// act on the picker rather than falling through to that pane.
#[test]
fn a_wheel_over_the_list_walks_it_and_never_reaches_the_buffer() {
    let mut h = seeded_picker_harness();
    // Long enough that the buffer behind the modal has somewhere to scroll,
    // so its staying put is evidence rather than a clamp.
    h.seed_focused_buffer(&"line\n".repeat(200));
    h.snapshot();
    let scrolled = h.editor_scroll_rows();
    let list = layout(&h).list;
    let selected = h.stoat.commit_picker.as_ref().expect("open").selected;

    wheel(&mut h, true, list.x + 1, list.y + 1);

    assert_eq!(
        h.stoat.commit_picker.as_ref().expect("open").selected,
        selected + 1,
        "a notch over the rows steps the selection one commit"
    );
    assert_eq!(
        h.editor_scroll_rows(),
        scrolled,
        "and never reaches the editor the modal is covering"
    );
}

/// The picker covers a pane, so a press anywhere over it must not reach the
/// editor beneath and move a cursor the user cannot see.
#[test]
fn a_press_over_the_list_never_reaches_the_buffer() {
    let mut h = seeded_picker_harness();
    h.seed_focused_buffer(&"line\n".repeat(200));
    h.snapshot();
    let head = h.primary_head_offset();
    let list = layout(&h).list;

    press(
        &mut h,
        MouseEventKind::Down(MouseButton::Left),
        list.x + 4,
        list.y + 1,
    );

    assert_eq!(
        h.primary_head_offset(),
        head,
        "the cursor in the covered editor stays where it was"
    );
}

/// Dragging the row between the table and the diff is how the user gives one
/// of them more room, so the drag has to land the separator where the pointer
/// is and both panes have to keep a usable floor.
#[test]
fn dragging_the_separator_moves_the_table_diff_split() {
    let mut h = seeded_picker_harness();
    h.snapshot();
    let before = layout(&h);
    let separator = before.list.y + before.list.height;
    assert!(
        before.preview.is_some(),
        "the seeded modal is tall enough to show a diff"
    );

    press(
        &mut h,
        MouseEventKind::Down(MouseButton::Left),
        before.inner.x + 2,
        separator,
    );
    assert_eq!(
        h.stoat.modal_separator_drag,
        Some(ModalKind::CommitPicker),
        "a press on the separator arms the drag"
    );

    press(
        &mut h,
        MouseEventKind::Drag(MouseButton::Left),
        before.inner.x + 2,
        separator + 2,
    );
    let dragged = layout(&h);
    assert_eq!(
        dragged.list.height,
        before.list.height + 2,
        "the table grows to exactly where the pointer left the separator"
    );

    press(
        &mut h,
        MouseEventKind::Up(MouseButton::Left),
        before.inner.x + 2,
        separator + 2,
    );
    assert_eq!(
        h.stoat.modal_separator_drag, None,
        "releasing clears the arm"
    );

    press(
        &mut h,
        MouseEventKind::Drag(MouseButton::Left),
        before.inner.x + 2,
        separator + 5,
    );
    assert_eq!(
        layout(&h).list.height,
        dragged.list.height,
        "and a drag after the release moves nothing"
    );
}

#[test]
fn a_separator_drag_clamps_at_both_floors() {
    let mut h = seeded_picker_harness();
    h.snapshot();
    let before = layout(&h);
    let separator = before.list.y + before.list.height;
    let column = before.inner.x + 2;
    let body_height = before.footer.expect("a key line under the body").y - before.list.y;

    press(
        &mut h,
        MouseEventKind::Down(MouseButton::Left),
        column,
        separator,
    );
    press(
        &mut h,
        MouseEventKind::Drag(MouseButton::Left),
        column,
        before.inner.y + before.inner.height,
    );
    let bottom = layout(&h);
    assert_eq!(
        bottom.preview.map(|r| r.height),
        Some(MIN_PREVIEW_ROWS),
        "dragged to the modal's bottom the diff keeps its floor"
    );
    assert_eq!(
        bottom.list.height,
        body_height - MIN_PREVIEW_ROWS - 1,
        "and the table takes everything above it"
    );

    press(
        &mut h,
        MouseEventKind::Drag(MouseButton::Left),
        column,
        before.list.y,
    );
    assert_eq!(
        layout(&h).list.height,
        MIN_LIST_ROWS,
        "dragged to the top the table keeps its own floor"
    );
}

#[test]
fn a_wheel_over_the_diff_scrolls_it_and_leaves_the_selection_put() {
    let mut h = seeded_picker_harness();
    h.snapshot();
    let preview = layout(&h).preview.expect("the diff pane is present");
    let selected = h.stoat.commit_picker.as_ref().expect("open").selected;

    wheel(&mut h, true, preview.x + 1, preview.y + 1);

    let picker = h.stoat.commit_picker.as_ref().expect("open");
    assert_eq!(picker.selected, selected, "the list stays where it was");
    assert!(
        picker.preview_scroll > 0,
        "and the diff scrolls down instead"
    );
}

/// A position in one commit's diff means nothing in another's, so moving the
/// selection has to drop it.
#[test]
fn moving_the_selection_drops_the_diff_scroll() {
    let mut h = seeded_picker_harness();
    h.snapshot();
    let preview = layout(&h).preview.expect("the diff pane is present");
    wheel(&mut h, true, preview.x + 1, preview.y + 1);
    assert!(h.stoat.commit_picker.as_ref().expect("open").preview_scroll > 0);

    let list = layout(&h).list;
    wheel(&mut h, true, list.x + 1, list.y + 1);

    assert_eq!(
        h.stoat.commit_picker.as_ref().expect("open").preview_scroll,
        0,
        "the scroll does not survive onto a different commit's diff"
    );
}

#[test]
fn snapshot_commit_picker_open() {
    let mut h = seeded_picker_harness();
    h.assert_snapshot("commit_picker_open");
}

/// The picker is a boxed modal, so a press on one of its rows selects that
/// row rather than reaching the pane it covers.
#[test]
fn a_press_on_a_commit_row_selects_it() {
    use crossterm::event::{MouseButton, MouseEventKind};

    let mut h = seeded_picker_harness();
    h.snapshot();

    let lanes = h.stoat.commit_picker.as_ref().and_then(|p| p.graph_lanes);
    let layout = stoat::render::commit_picker::commit_picker_layout(
        h.stoat.size(),
        lanes,
        stoat::app::modal_zoom_steps(&h.stoat.modal_zoom, ModalKind::CommitPicker),
        stoat::app::modal_split_share(&h.stoat.modal_split, ModalKind::CommitPicker),
    )
    .expect("the picker lays out");

    h.stoat.update(stoat::test_fixture::mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        layout.list.x + 1,
        layout.list.y + 2,
    ));

    assert_eq!(
        h.stoat
            .commit_picker
            .as_ref()
            .expect("the press does not close the picker")
            .selected,
        2,
        "the press lands on the third row and selects it"
    );
}

/// Clock the seeded picker measures its ages against, three days and change
/// past the commits the fake repo dates to. Fixed so the age column reads
/// the same on every run rather than drifting with the wall clock, and off
/// the day boundary so commits seconds apart do not straddle a bucket.
const SEEDED_NOW_EPOCH: i64 = 1_700_000_000 + 3 * 86_400 + 3_600;

/// A harness with a three-commit `/repo`, `main` on its tip and `feature`
/// one commit back, and that repo as the workspace root so the git actions
/// find it.
fn seeded_repo_harness() -> stoat::test_harness::TestHarness {
    let mut h = stoat::test_harness::TestHarness::default();
    h.resize(100, 24);
    h.seed_linear_history(
        "/repo",
        &[
            ("a1b2c3d4", "feat: add a.rs", &[("a.rs", "fn a() {}\n")]),
            (
                "b2c3d4e5",
                "chore: tweak a",
                &[("a.rs", "fn a() {}\nfn a2() {}\n")],
            ),
            (
                "c3d4e5f6",
                "feat: add b.rs",
                &[("a.rs", "fn a() {}\nfn a2() {}\n"), ("b.rs", "fn b() {}\n")],
            ),
        ],
    );
    h.fake_git()
        .add_repo("/repo")
        .branch("main", "c3d4e5f6")
        .branch("feature", "b2c3d4e5")
        .set_head_branch("main");
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    h
}

/// [`seeded_repo_harness`] with a PickBase picker installed over that
/// history, which is the role a review walk starts from and `:git ls`
/// cannot produce.
/// The walk arrives filtered by whatever was typed while it ran.
///
/// Installing it unfiltered would not only show every row for an instant.
/// The default selection is taken over the filtered list, so an unfiltered
/// install lands the selection on a row the query excludes, and the preview
/// build that follows is spent on it.
#[test]
fn a_walk_arrives_filtered_by_the_query_it_is_given() {
    let mut h = seeded_repo_harness();

    let (commits, branch_tips) = {
        let repo = h
            .stoat
            .git_host
            .discover(std::path::Path::new("/repo"))
            .expect("seeded repo");
        let mut branch_tips: HashMap<String, Vec<String>> = HashMap::new();
        for (name, sha) in repo.local_branches() {
            branch_tips.entry(sha).or_default().push(name);
        }
        (repo.log_from("c3d4e5f6", 100), branch_tips)
    };

    let repo = h
        .stoat
        .git_host
        .discover(std::path::Path::new("/repo"))
        .expect("seeded repo");
    let executor = h.stoat.executor.clone();
    let mut picker = CommitPicker::new(
        h.stoat.active_workspace_mut(),
        executor,
        CommitPickerRole::PickBase,
        PathBuf::from("/repo"),
        repo,
        "c3d4e5f6".to_string(),
        SEEDED_NOW_EPOCH,
    );
    picker.set_commits(commits, branch_tips, "tweak");

    assert_eq!(picker.commits.len(), 3, "the whole walk is held");
    assert_eq!(
        picker.filtered.len(),
        1,
        "only the row the query names is listed",
    );
    assert_eq!(
        picker.selected_commit().map(|c| c.sha.clone()),
        Some("b2c3d4e5".to_string()),
        "and the selection starts on a row the query kept",
    );
}

fn seeded_picker_harness() -> stoat::test_harness::TestHarness {
    let mut h = seeded_repo_harness();

    let (commits, branch_tips) = {
        let repo = h
            .stoat
            .git_host
            .discover(std::path::Path::new("/repo"))
            .expect("seeded repo");
        let mut branch_tips: HashMap<String, Vec<String>> = HashMap::new();
        for (name, sha) in repo.local_branches() {
            branch_tips.entry(sha).or_default().push(name);
        }
        (repo.log_from("c3d4e5f6", 100), branch_tips)
    };

    let repo = h
        .stoat
        .git_host
        .discover(std::path::Path::new("/repo"))
        .expect("seeded repo");
    let executor = h.stoat.executor.clone();
    let mut picker = CommitPicker::new(
        h.stoat.active_workspace_mut(),
        executor,
        CommitPickerRole::PickBase,
        PathBuf::from("/repo"),
        repo,
        "c3d4e5f6".to_string(),
        SEEDED_NOW_EPOCH,
    );
    picker.set_commits(commits, branch_tips, "");
    h.stoat.commit_picker = Some(picker);
    h.settle();
    h
}
