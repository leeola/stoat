use ratatui::layout::Rect;
use std::{ops::Range, path::PathBuf, sync::Arc, time::Duration};
use stoat::{
    EventLoop, action_handlers, apc_emit, app,
    app::Stoat,
    buffer::BufferId,
    display_map::{
        DisplayPoint,
        highlights::{HighlightStyleId, HighlightStyleInterner},
    },
    editor_state::EditorId,
    minimap::{
        BuildWindow, RowMark, SINGLE_MINIMAP_STRIP_ID, SYNC_SLICE,
        density::Density,
        emit::{
            convert_minimap_runs, emit_minimap, minimap_build_window, minimap_line_tokens,
            minimap_view_window, strip_density,
        },
    },
    pane::View,
    test_fixture::{drain_apc, focused_editor_pane_area, mouse_event},
    theme_colors,
};
use stoat_action::OpenFile;
use stoat_config::MinimapMode;
use stoat_text::Bias;
use tokio::sync::mpsc::UnboundedReceiver;

/// Give every strip a zero budget, so each sync covers one slice per stage.
///
/// The harness clock moves only when a test moves it, so the default budget
/// never ends a sync. A test that needs a file to take several syncs sets
/// this after the render that creates the strip.
fn one_slice_per_sync(stoat: &mut Stoat) {
    for content in stoat.surface.ledger.minimap_content.values_mut() {
        content.budget = Duration::ZERO;
    }
}

/// The rows a parse reports have to reach the strip that paints them.
///
/// Splices do not show this. A sweep queues nothing for a row whose
/// summary is unchanged, so a scoped sweep and a full one emit the same
/// frames and differ only in how many rows they re-summarize. What the
/// scope does change is whether the sweep finishes inside one sync. At one
/// slice per sync, a full sweep of a file of several slices outruns one
/// sync, which the strip reports as still pending.
#[test]
fn an_edit_sweeps_without_spilling_past_one_sync() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    // Several slices, so a full sweep outruns one sync, which the last leg
    // asserts rather than assumes.
    let total = 4 * SYNC_SLICE as usize;
    let body: String = vec!["fn a() {}"; total].join("\n");
    let root = PathBuf::from("/minimap");
    let path = root.join("big.rs");
    h.fake_fs().insert_file(&path, body.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    h.resize(80, 24);

    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    one_slice_per_sync(&mut h.stoat);
    for _ in 0..400 {
        emit_minimap(&mut h.stoat);
        if !h.stoat.minimap_build_pending {
            break;
        }
    }
    assert!(
        !h.stoat.minimap_build_pending,
        "the fixture must settle its build and first full sweep",
    );

    // Insert a `let` on the second line, restaining that row alone.
    let (_, buffer_id) = h.stoat.focused_editor_ids().expect("a focused editor");
    {
        let buffer = h
            .stoat
            .active_workspace()
            .buffers
            .get(buffer_id)
            .expect("buffer");
        buffer.write().expect("poisoned").edit(10..10, "let z = 1;");
    }

    // One settle only spawns the parse. Installing its result takes another
    // trip through the background drive.
    let target = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer")
        .read()
        .expect("poisoned")
        .snapshot
        .version;
    for _ in 0..10 {
        h.stoat.drive_background();
        h.settle();
        if h.stoat.active_workspace().buffers.syntax_version(buffer_id) == Some(target) {
            break;
        }
    }
    assert_eq!(
        h.stoat.active_workspace().buffers.syntax_version(buffer_id),
        Some(target),
        "the edit's reparse must land before the strip can sweep for it",
    );

    emit_minimap(&mut h.stoat);
    assert!(
        !h.stoat.minimap_build_pending,
        "a one-row recolor must not leave a multi-sync sweep outstanding",
    );

    // The scope is only visible against a full sweep this fixture cannot
    // finish in one sync. Turning the highlighting off and on again asks
    // for one, since a change with no rows behind it covers everything.
    h.stoat.syntax_highlight = false;
    for _ in 0..400 {
        emit_minimap(&mut h.stoat);
        if !h.stoat.minimap_build_pending {
            break;
        }
    }
    assert!(
        !h.stoat.minimap_build_pending,
        "the fixture must settle before the full sweep it is measured against",
    );

    h.stoat.syntax_highlight = true;
    emit_minimap(&mut h.stoat);
    assert!(
        h.stoat.minimap_build_pending,
        "a full sweep must outrun one sync, or the scoped sweep proves nothing",
    );
}

#[test]
fn minimap_emits_declare_and_line_summaries() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/minimap");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"alpha\nbravo\ncharlie\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    h.resize(120, 24);

    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    emit_minimap(&mut h.stoat);
    let first = drain_apc(&mut rx);
    assert!(
        first.iter().any(|cmd| matches!(cmd, Command::Minimap(_))),
        "the first frame declares the strip, got {first:?}"
    );
    assert!(
        first
            .iter()
            .any(|cmd| matches!(cmd, Command::MinimapLines(_))),
        "the first frame sends the initial line summaries, got {first:?}"
    );

    h.type_keys("i z");
    h.settle();
    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    emit_minimap(&mut h.stoat);
    let edited = drain_apc(&mut rx);
    assert!(
        edited
            .iter()
            .any(|cmd| matches!(cmd, Command::MinimapLines(_))),
        "an edit splices the changed line, got {edited:?}"
    );
}

/// A file longer than the strip's window sends its length and then only
/// the window's lines, over as many idle emits as the budget takes. A
/// scroll moves the window, and the emits after it cover only the lines
/// the new window adds.
#[test]
fn a_large_file_builds_only_the_window_its_view_needs() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    // Eight slices long, at a height whose window takes two slices, so a
    // window fills over two syncs at one slice each.
    let total = 8 * SYNC_SLICE;
    let body: String = vec!["ln"; total as usize].join("\n");
    let root = PathBuf::from("/minimap");
    let path = root.join("big.txt");
    h.fake_fs().insert_file(&path, body.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    h.resize(80, 60);
    let editor_id = h.stoat.focused_editor_ids().expect("focused editor").0;

    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    one_slice_per_sync(&mut h.stoat);
    let (first_lens, first_rows) = build_until_idle(&mut h, &mut rx);
    let first = expected_window(&mut h, editor_id, total);

    {
        let editor = h
            .stoat
            .active_workspace_mut()
            .editors
            .get_mut(editor_id)
            .expect("editor");
        editor.scroll_row = total - 50;
        editor.scroll_offset = (total - 50) as f32;
    }
    let _ = h.stoat.render();
    let (second_lens, second_rows) = build_until_idle(&mut h, &mut rx);
    let second = expected_window(&mut h, editor_id, total);

    assert!(
        first.start == 0 && first.end < second.start && second.end == total,
        "two windows of a file longer than both, apart: {first:?} {second:?}",
    );
    assert_eq!(
        [(first_lens, first_rows), (second_lens, second_rows)],
        [(vec![total], first.collect()), (vec![], second.collect())],
        "the length goes once, and each window's lines go exactly once",
    );
}

/// `body` open as file `name` in a 120 by 25 window under a terminal that
/// reads every protocol. Its status band takes two rows, so its strip is a
/// 23-cell band of 138 rows over a 23-line viewport.
fn open_in_band(
    name: &str,
    body: &str,
) -> (stoat::test_harness::TestHarness, UnboundedReceiver<Vec<u8>>) {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;

    let root = PathBuf::from("/minimap-bands");
    let path = root.join(name);
    h.fake_fs().insert_file(&path, body.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    h.resize(120, 25);
    (h, rx)
}

/// Emit until the minimap build settles, replay what it sent into `store`
/// as the terminal applies it, and answer the store lengths it sent.
fn settle_store(
    h: &mut stoat::test_harness::TestHarness,
    rx: &mut UnboundedReceiver<Vec<u8>>,
    store: &mut Vec<Vec<stoatty_protocol::command::MinimapRun>>,
) -> Vec<u32> {
    use stoatty_protocol::command::Command;

    let _ = h.stoat.render();
    let mut lens = Vec::new();
    for _ in 0..400 {
        emit_minimap(&mut h.stoat);
        for cmd in drain_apc(rx) {
            match cmd {
                Command::MinimapLen(len) => {
                    store.resize(len.lines as usize, Vec::new());
                    lens.push(len.lines);
                },
                Command::MinimapLines(splice) => {
                    let start = splice.start as usize;
                    let end = (start + splice.removed as usize).min(store.len());
                    store.splice(start..end, splice.lines.iter().map(|line| line.to_vec()));
                },
                _ => {},
            }
        }
        if !h.stoat.minimap_build_pending {
            break;
        }
    }
    lens
}

/// The runs a strip shows for a plain line `text` that carries no mark.
fn plain_runs(text: &str) -> Vec<stoatty_protocol::command::MinimapRun> {
    convert_minimap_runs(stoat::minimap::summarize_line(text, &[], RowMark::NONE)).to_vec()
}

/// `count` numbered lines, `line 0` on, with the rows of `blank` left
/// empty.
fn numbered(count: usize, blank: Range<usize>) -> Vec<String> {
    (0..count)
        .map(|i| match blank.contains(&i) {
            true => String::new(),
            false => format!("line {i}"),
        })
        .collect()
}

/// 1,200 lines fold 9 to a row on a 138-row band under the default Thumb
/// Minimum's cap of 11, so the store holds 134 rows. Each row is the
/// summary of one line of its band from the content column, and the thumb
/// covers the 23-line viewport over 9 lines a row.
#[test]
fn a_medium_file_fits_the_strip_as_bands() {
    use stoatty_protocol::command::Command;

    let lines = numbered(1_200, 0..0);
    let (mut h, mut rx) = open_in_band("numbered.txt", &lines.join("\n"));
    let mut store = Vec::new();
    let lens = settle_store(&mut h, &mut rx, &mut store);

    let _ = h.stoat.render();
    apc_emit::emit_smooth_scroll(&mut h.stoat);
    let visible = drain_apc(&mut rx)
        .into_iter()
        .rev()
        .find_map(|cmd| match cmd {
            Command::MinimapView(view) => Some(view.visible_256),
            _ => None,
        });
    let rows_show_their_bands = store.iter().enumerate().all(|(row, runs)| {
        (row * 9..(row * 9 + 9).min(1_200)).any(|line| plain_runs(&lines[line]) == *runs)
    });

    assert_eq!(
        (lens, store.len(), rows_show_their_bands, visible),
        (vec![134], 134, true, Some(23 * 256 / 9)),
    );
}

/// Lines appended past a multiple of the fold add a row, so the store is
/// sized again before the rows go out. 1,207 lines at 9 a row take 135
/// rows, one more than 1,200 lines do.
#[test]
fn an_edit_that_crosses_a_row_multiple_rebands_the_file() {
    let body = numbered(1_200, 0..0).join("\n");
    let (mut h, mut rx) = open_in_band("numbered.txt", &body);
    let mut store = Vec::new();
    settle_store(&mut h, &mut rx, &mut store);

    h.edit_focused(body.len()..body.len(), &"\nmore".repeat(7));
    let lens = settle_store(&mut h, &mut rx, &mut store);

    assert_eq!(
        (lens, store.len(), store.last().map(Vec::is_empty)),
        (vec![135], 135, Some(false)),
    );
}

/// A band whose lines are mostly blank draws an empty row. A twenty-line
/// blank gap from line 500 fills the band of row 56, and leaves the band of
/// row 57 two code lines of nine, under the share a row needs.
#[test]
fn a_blank_band_draws_an_empty_row() {
    let (mut h, mut rx) = open_in_band("numbered.txt", &numbered(1_200, 500..520).join("\n"));
    let mut store = Vec::new();
    settle_store(&mut h, &mut rx, &mut store);

    assert_eq!(
        (
            store.len(),
            store[55..59].iter().map(Vec::is_empty).collect::<Vec<_>>()
        ),
        (134, vec![false, true, true, false]),
    );
}

/// A 3,000-line Rust file under a Thumb Minimum of 1 folds 22 lines to a
/// row, past the Fit tier, so each of its 137 rows draws its band's outline
/// and no row holds more than three runs. A 40-line `impl` every 150 lines
/// starts 6 or 7 rows after the last one, so the row of each start leads
/// with an Item Rule. One more `impl` 50 lines in starts 2 rows after the
/// first and shares its rule.
#[test]
fn a_very_large_file_draws_shape_rows_and_item_rules() {
    use stoat::minimap::EdgeClass;
    use stoatty_protocol::command::{Command, MinimapRun};

    let impl_line = |line: usize, start: usize| match line - start {
        0 => format!("impl T{start} {{"),
        39 => "}".to_string(),
        _ => "    fn f() {}".to_string(),
    };
    let lines: Vec<String> = (0..3_000)
        .map(|line| match (line % 150, line) {
            (0..40, _) => impl_line(line, line - line % 150),
            (_, 50..90) => impl_line(line, 50),
            _ => "// filler".to_string(),
        })
        .collect();
    let (mut h, mut rx) = open_in_band("big.rs", &lines.join("\n"));
    h.stoat.settings.editor_minimap_thumb_min_rows = Some(1);
    let mut store = Vec::new();
    settle_store(&mut h, &mut rx, &mut store);

    let rule = MinimapRun {
        start_col: 8,
        len: 112,
        class: h.stoat.minimap_class_table.edge_class(EdgeClass::Rule),
        weight: 255,
    };
    let ruled: Vec<usize> = (0..store.len())
        .filter(|&row| store[row].first() == Some(&rule))
        .collect();
    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    let declared = drain_apc(&mut rx).into_iter().find_map(|cmd| match cmd {
        Command::Minimap(strip) => Some(strip.rule_class),
        _ => None,
    });
    assert_eq!(
        (
            store.len(),
            store.iter().map(Vec::len).max(),
            ruled,
            declared
        ),
        (
            137,
            Some(2),
            (0..3_000)
                .step_by(150)
                .map(|line| line / 22)
                .collect::<Vec<_>>(),
            Some(rule.class),
        ),
        "the rows, the most runs a row holds, the rows a rule leads, and the \
         rule class the strip declares",
    );
}

/// Emit until the minimap build settles, and replay what it sent into a
/// store per content id, beside the store lengths each one was sent.
fn settle_stores(
    h: &mut stoat::test_harness::TestHarness,
    rx: &mut UnboundedReceiver<Vec<u8>>,
) -> std::collections::BTreeMap<u32, (Vec<u32>, Vec<Vec<stoatty_protocol::command::MinimapRun>>)> {
    use stoatty_protocol::command::Command;

    let _ = h.stoat.render();
    let mut stores: std::collections::BTreeMap<u32, (Vec<u32>, Vec<Vec<_>>)> =
        std::collections::BTreeMap::new();
    for _ in 0..400 {
        emit_minimap(&mut h.stoat);
        for cmd in drain_apc(rx) {
            match cmd {
                Command::MinimapLen(len) => {
                    let (lens, store) = stores.entry(len.content_id).or_default();
                    store.resize(len.lines as usize, Vec::new());
                    lens.push(len.lines);
                },
                Command::MinimapLines(splice) => {
                    let (_, store) = stores.entry(splice.content_id).or_default();
                    let start = splice.start as usize;
                    let end = (start + splice.removed as usize).min(store.len());
                    store.splice(start..end, splice.lines.iter().map(|line| line.to_vec()));
                },
                _ => {},
            }
        }
        if !h.stoat.minimap_build_pending {
            break;
        }
    }
    stores
}

/// `count` numbered lines open in the band, with line `changed` unlike the
/// base, so the diff marks it modified.
fn open_changed_in_band(
    count: usize,
    changed: usize,
) -> (stoat::test_harness::TestHarness, UnboundedReceiver<Vec<u8>>) {
    let lines = numbered(count, 0..0);
    let text = lines.join("\n");
    let (h, rx) = open_in_band("numbered.txt", &text);
    let mut base = lines;
    base[changed] = format!("base {changed}");
    let base = base.join("\n");

    let buffer_id = h.stoat.focused_editor_ids().expect("editor").1;
    let dm = stoat::diff_map::DiffMap::from_structural_changes(
        stoat_language::structural_diff::diff(&base, &text),
        Arc::new(base.clone()),
        &text,
    );
    h.stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer")
        .write()
        .expect("poisoned")
        .diff_map = Some(dm);
    (h, rx)
}

/// The strips the frame declares, as their strip id, left column, width,
/// and content id.
fn declared_strips(
    h: &mut stoat::test_harness::TestHarness,
    rx: &mut UnboundedReceiver<Vec<u8>>,
) -> Vec<(u32, u16, u16, u32)> {
    use stoatty_protocol::command::Command;

    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    drain_apc(rx)
        .into_iter()
        .filter_map(|cmd| match cmd {
            Command::Minimap(strip) => {
                Some((strip.strip_id, strip.left, strip.width, strip.content_id))
            },
            _ => None,
        })
        .collect()
}

/// 6,000 lines want 44 to a row on the 138-row band, past the default
/// Thumb Minimum's cap of 11, so the strip scrolls and a Coverage Rail
/// takes the band's last cell. The rail holds the whole file at 44 lines a
/// row, 137 rows, with the hunk at line 5,000 marked on row 113, and its
/// thumb covers the 138 rows of 11 lines the strip shows.
#[test]
fn a_file_past_the_cap_declares_a_rail_with_its_hunks() {
    use stoat::minimap::{EdgeClass, rail_strip_id};
    use stoatty_protocol::command::{Command, MinimapRun};

    let (mut h, mut rx) = open_changed_in_band(6_000, 5_000);
    let stores = settle_stores(&mut h, &mut rx);
    let declared = declared_strips(&mut h, &mut rx);

    let band = h
        .stoat
        .surface
        .single_minimap_rect
        .expect("single mode reserves a band");
    let buffer_id = h.stoat.focused_editor_ids().expect("editor").1;
    let content = &h.stoat.surface.ledger.minimap_content[&(h.stoat.active_workspace, buffer_id)];
    let (strip_id, rail_id) = (content.content_id(), content.held_rail_id());
    let modified = h.stoat.minimap_class_table.edge_class(EdgeClass::Modified);

    apc_emit::emit_smooth_scroll(&mut h.stoat);
    let rail_view = drain_apc(&mut rx).into_iter().find_map(|cmd| match cmd {
        Command::MinimapView(view) if view.strip_id == rail_strip_id(SINGLE_MINIMAP_STRIP_ID) => {
            Some((view.top_256, view.visible_256))
        },
        _ => None,
    });
    let (rail_lens, rail_rows) = rail_id
        .and_then(|rail_id| stores.get(&rail_id))
        .cloned()
        .unwrap_or_default();
    let marked: Vec<(usize, Vec<MinimapRun>)> = rail_rows
        .into_iter()
        .enumerate()
        .filter(|(_, runs)| !runs.is_empty())
        .collect();

    assert_eq!(
        (declared, rail_lens, marked, rail_view),
        (
            vec![
                (SINGLE_MINIMAP_STRIP_ID, band.x, band.width - 1, strip_id),
                (
                    rail_strip_id(SINGLE_MINIMAP_STRIP_ID),
                    band.x + band.width - 1,
                    1,
                    strip_id + 1,
                ),
            ],
            vec![137],
            vec![(
                113,
                vec![MinimapRun {
                    start_col: 0,
                    len: 2,
                    class: modified,
                    weight: 255,
                }],
            )],
            Some((0, 138 * 11 * 256 / 44)),
        ),
        "the strip and the rail declared, the rail's length, its marked rows, \
         and its view",
    );
}

/// A file that fits its strip declares the strip alone across the band,
/// and sends nothing on a rail.
#[test]
fn a_fitting_file_declares_no_rail() {
    let (mut h, mut rx) = open_changed_in_band(1_200, 600);
    let stores = settle_stores(&mut h, &mut rx);
    let declared = declared_strips(&mut h, &mut rx);

    let band = h
        .stoat
        .surface
        .single_minimap_rect
        .expect("single mode reserves a band");
    let buffer_id = h.stoat.focused_editor_ids().expect("editor").1;
    let strip_id =
        h.stoat.surface.ledger.minimap_content[&(h.stoat.active_workspace, buffer_id)].content_id();

    assert_eq!(
        (declared, stores.keys().copied().collect::<Vec<_>>()),
        (
            vec![(SINGLE_MINIMAP_STRIP_ID, band.x, band.width, strip_id)],
            vec![strip_id],
        ),
    );
}

/// Emit until the minimap build settles, and answer the content ids the
/// emits dropped.
fn settle_drops(
    h: &mut stoat::test_harness::TestHarness,
    rx: &mut UnboundedReceiver<Vec<u8>>,
) -> Vec<u32> {
    use stoatty_protocol::command::Command;

    let _ = h.stoat.render();
    let mut dropped = Vec::new();
    for _ in 0..400 {
        emit_minimap(&mut h.stoat);
        dropped.extend(drain_apc(rx).into_iter().filter_map(|cmd| match cmd {
            Command::MinimapDrop(drop) => Some(drop.content_id),
            _ => None,
        }));
        if !h.stoat.minimap_build_pending {
            break;
        }
    }
    dropped
}

/// A file cut down until it fits its strip drops its Coverage Rail's store,
/// since the band then shows the strip alone.
#[test]
fn a_rail_drops_once_its_file_fits() {
    let (mut h, mut rx) = open_changed_in_band(6_000, 5_000);
    settle_stores(&mut h, &mut rx);
    let buffer_id = h.stoat.focused_editor_ids().expect("editor").1;
    let rail_id = h.stoat.surface.ledger.minimap_content[&(h.stoat.active_workspace, buffer_id)]
        .held_rail_id();

    let text = numbered(6_000, 0..0).join("\n");
    let cut = text
        .match_indices('\n')
        .nth(999)
        .expect("a thousandth line")
        .0;
    h.edit_focused(cut..text.len(), "");
    let dropped = settle_drops(&mut h, &mut rx);

    assert_eq!(
        (rail_id.is_some(), dropped),
        (true, rail_id.into_iter().collect::<Vec<_>>()),
    );
}

/// Closing a buffer whose strip shows a Coverage Rail drops the rail's
/// store with the buffer's own.
#[test]
fn closing_a_railed_buffer_drops_its_rail() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;

    let root = PathBuf::from("/minimap-rail-close");
    let small = root.join("small.txt");
    let big = root.join("big.txt");
    h.fake_fs().insert_file(&small, b"alpha\n");
    h.fake_fs()
        .insert_file(&big, numbered(6_000, 0..0).join("\n").as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path: small });
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path: big });
    h.settle();
    h.resize(120, 24);
    settle_stores(&mut h, &mut rx);
    let buffer_id = h.stoat.focused_editor_ids().expect("editor").1;
    let content = &h.stoat.surface.ledger.minimap_content[&(h.stoat.active_workspace, buffer_id)];
    let held = (Some(content.content_id()), content.held_rail_id());

    action_handlers::dispatch(&mut h.stoat, &stoat_action::CloseBuffer);
    h.settle();
    let dropped = settle_drops(&mut h, &mut rx);

    assert_eq!(
        (held.1.is_some(), dropped),
        (
            true,
            [held.0, held.1].into_iter().flatten().collect::<Vec<_>>()
        ),
    );
}

/// Emit until the minimap build settles, the way idle frame ticks drive
/// it, and return the store lengths sent and the rows the splices covered.
fn build_until_idle(
    h: &mut stoat::test_harness::TestHarness,
    rx: &mut UnboundedReceiver<Vec<u8>>,
) -> (Vec<u32>, Vec<u32>) {
    use stoatty_protocol::command::Command;

    let mut lens = Vec::new();
    let mut rows = Vec::new();
    for emit in 0..400 {
        emit_minimap(&mut h.stoat);
        for cmd in drain_apc(rx) {
            match cmd {
                Command::MinimapLen(len) => lens.push(len.lines),
                Command::MinimapLines(lines) => {
                    rows.extend(lines.start..lines.start + lines.lines.len() as u32)
                },
                _ => {},
            }
        }
        assert!(
            emit > 0 || h.stoat.minimap_build_pending,
            "a window of two slices outlasts its first emit",
        );
        if !h.stoat.minimap_build_pending {
            break;
        }
    }
    rows.sort_unstable();
    (lens, rows)
}

/// The rows the focused editor's strip builds, cut to the file.
fn expected_window(
    h: &mut stoat::test_harness::TestHarness,
    editor_id: EditorId,
    total: u32,
) -> Range<u32> {
    let single = h.stoat.surface.single_minimap_rect;
    let single_mode = h.stoat.minimap_mode() == MinimapMode::Single;
    let thumb_min_rows = h.stoat.minimap_thumb_min_rows();
    let editor = h
        .stoat
        .active_workspace_mut()
        .editors
        .get_mut(editor_id)
        .expect("editor");
    let strip = if single_mode {
        single
    } else {
        editor.minimap_rect
    };
    let snapshot = editor.display_map.snapshot();
    let viewport = editor.viewport_rows.unwrap_or(0);
    let view = minimap_view_window(
        &snapshot,
        editor.scroll_row as f32 + editor.scroll_frac,
        viewport,
    );
    let density = strip_density(
        snapshot.buffer_line_count(),
        strip,
        u32::from(view.1),
        thumb_min_rows,
    );
    let window = minimap_build_window(view, viewport, strip, density);
    window.rows.start..window.rows.end.min(total)
}

#[test]
fn unfocused_pane_dims_its_minimap_declaration() {
    use stoat::theme_colors::{dim_rgb, style_rgb};
    use stoatty_protocol::command::{Command, MinimapCommand};

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    // Wide enough that each vertical split clears the minimap min-width gate.
    h.resize(260, 24);

    let a = h.write_file("a.txt", "alpha\nbravo\ncharlie\n");
    let b = h.write_file("b.txt", "delta\necho\nfoxtrot\n");
    h.open_file(&a);
    h.type_action("SplitRight()");
    h.open_file(&b);
    h.settle();

    let dim = h.stoat.painted_inactive_dim();
    let bg = style_rgb(
        h.stoat
            .theme
            .try_get(stoat::theme::scope::UI_BACKGROUND)
            .and_then(|s| s.bg),
    )
    .expect("test theme has an rgb background");
    let raw: Vec<[u8; 3]> = h.stoat.minimap_class_table.palette().to_vec();
    let dimmed: Vec<[u8; 3]> = raw.iter().map(|&c| dim_rgb(c, bg, dim)).collect();
    assert_ne!(raw, dimmed, "dim must actually change the palette");

    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    let minimaps: Vec<MinimapCommand> = drain_apc(&mut rx)
        .into_iter()
        .filter_map(|c| match c {
            Command::Minimap(m) => Some(m),
            _ => None,
        })
        .collect();

    let focused = minimaps
        .iter()
        .find(|m| m.palette == raw)
        .expect("the focused pane keeps the raw palette");
    let unfocused = minimaps
        .iter()
        .find(|m| m.palette == dimmed)
        .expect("the unfocused pane dims the palette");

    let [tr, tg, tb, ta] = focused.thumb;
    let [dr, dg, db] = dim_rgb([tr, tg, tb], bg, dim);
    assert_eq!(
        unfocused.thumb,
        [dr, dg, db, ta],
        "the unfocused thumb dims its rgb and keeps its alpha"
    );
    let [or, og, ob, oa] = focused
        .thumb_border
        .expect("the focused pane outlines its thumb");
    let [lr, lg, lb] = dim_rgb([or, og, ob], bg, dim);
    assert_eq!(
        unfocused.thumb_border,
        Some([lr, lg, lb, oa]),
        "the unfocused outline dims its rgb and keeps its alpha"
    );

    // The blend is held across frames rather than redone on each one, so a
    // change to the dim has to reach the next frame instead of the first
    // blend standing for the rest of the session.
    let widened = 0.6_f32;
    h.stoat.settings.ui_inactive_dim = Some(widened.into());
    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    let rewidened: Vec<[u8; 3]> = raw.iter().map(|&c| dim_rgb(c, bg, widened)).collect();
    assert!(
        drain_apc(&mut rx)
            .into_iter()
            .any(|c| matches!(c, Command::Minimap(m) if m.palette == rewidened)),
        "a changed dim re-blends the held palette",
    );
}

/// A strip declares the class table's whole palette to every terminal. The
/// palette fits the 64-entry cap of a terminal before protocol 13, so that
/// terminal reads it too.
#[test]
fn a_strip_declares_the_palette_its_terminal_reads() {
    use stoatty_protocol::command::Command;

    let declared = |protocol: u32| {
        let mut h = stoat::test_harness::TestHarness::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        h.stoat.set_apc_tx(tx);
        h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
        h.stoat.stoatty_protocol = protocol;
        h.resize(160, 24);
        let a = h.write_file("a.txt", "alpha\n");
        h.open_file(&a);
        h.settle();

        let _ = h.stoat.render();
        apc_emit::emit_apc_scene(&mut h.stoat);
        let palettes: Vec<Vec<[u8; 3]>> = drain_apc(&mut rx)
            .into_iter()
            .filter_map(|c| match c {
                Command::Minimap(m) => Some(m.palette),
                _ => None,
            })
            .collect();
        (palettes, h.stoat.minimap_class_table.palette().to_vec())
    };

    let (current, full) = declared(stoatty_protocol::PROTOCOL_VERSION);
    let (older, _) = declared(12);
    assert_eq!(
        (current, older, full.len() <= 64),
        (vec![full.clone()], vec![full], true)
    );
}

#[test]
fn single_minimap_mode_reserves_a_right_edge_band() {
    use stoat_config::MinimapMode;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.settings.editor_minimap = Some(MinimapMode::Single);
    h.resize(200, 24);

    let a = h.write_file("a.txt", "alpha\nbravo\n");
    let b = h.write_file("b.txt", "delta\necho\n");
    h.open_file(&a);
    h.type_action("SplitRight()");
    h.open_file(&b);
    h.settle();
    let _ = h.stoat.render();

    let full = h.stoat.size();
    let band = h
        .stoat
        .surface
        .single_minimap_rect
        .expect("single mode reserves a band");
    assert_eq!(
        band.x + band.width,
        full.width,
        "the band ends at the window right edge"
    );
    assert_eq!(band.y, full.y);
    assert_eq!(
        band.height,
        full.height - 1,
        "the band stops one row above the bottom status row"
    );
    assert!(band.width > 0, "the band has a real width");

    let focused_area = focused_editor_pane_area(&h);
    assert!(
        focused_area.x + focused_area.width <= band.x,
        "the focused pane stays left of the reserved band"
    );
    assert!(
        h.stoat
            .active_workspace()
            .editors
            .values()
            .all(|e| e.minimap_rect.is_none()),
        "single mode reserves no per-pane strips"
    );
}

/// Single mode reserves no band while no split pane shows an editor or a
/// changes view, so panes of labels take every column. An editor pane
/// brings the band back, and the band leaves with it.
#[test]
fn single_minimap_mode_reserves_no_band_without_a_strip_pane() {
    use stoat_action::SplitRight;
    use stoat_config::MinimapMode;

    let label_focused = |h: &mut stoat::test_harness::TestHarness| {
        let ws = h.stoat.active_workspace_mut();
        let focus = ws.panes.focus();
        ws.panes.pane_mut(focus).view = View::Label("x".into());
    };
    let band = |h: &mut stoat::test_harness::TestHarness| {
        let _ = h.stoat.render();
        (
            h.stoat.surface.single_minimap_rect.is_some(),
            h.stoat.layout_size().width,
        )
    };

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.settings.editor_minimap = Some(MinimapMode::Single);
    h.resize(200, 24);

    label_focused(&mut h);
    let lone_label = band(&mut h);

    let a = h.write_file("a.txt", "alpha\n");
    action_handlers::dispatch(&mut h.stoat, &SplitRight);
    h.open_file(&a);
    let editor_beside = band(&mut h);

    label_focused(&mut h);
    let two_labels = band(&mut h);

    assert_eq!(
        [lone_label, editor_beside, two_labels],
        [(false, 200), (true, 193), (false, 200)],
        "the band and the pane tree's width with labels, with an editor beside, and with \
         labels again",
    );
}

/// Under islands a gap column parts the panes from the band, and the band
/// sits inside the window's right margin, so the window reads margin,
/// panes, gap, band, margin.
#[test]
fn under_islands_a_gap_column_parts_the_panes_from_the_band() {
    use stoat_config::MinimapMode;

    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.settings.editor_minimap = Some(MinimapMode::Single);
    h.resize(200, 24);
    let _ = h.stoat.render();

    let band = h
        .stoat
        .surface
        .single_minimap_rect
        .expect("single mode reserves a band");
    let panes = h.stoat.layout_size();
    assert_eq!(
        [panes.x, panes.x + panes.width, band.x + band.width],
        [1, band.x - 1, 199],
        "a margin, the panes up to the gap column, then the band one column short of the edge",
    );
}

#[test]
fn single_minimap_band_leaves_the_bottom_status_row_full_width() {
    use stoat_config::MinimapMode;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.settings.editor_minimap = Some(MinimapMode::Single);
    h.resize(200, 24);

    let a = h.write_file("a.txt", "alpha\nbravo\n");
    h.open_file(&a);
    h.settle();

    let size = h.stoat.size();
    let status_bg = h
        .stoat
        .theme
        .get(stoat::theme::scope::UI_STATUSBAR_FOCUSED)
        .bg
        .expect("theme has a focused status background");

    let buf = h.stoat.render();

    let band = h
        .stoat
        .surface
        .single_minimap_rect
        .expect("single mode reserves a band");
    assert_eq!(
        band.height,
        size.height - 1,
        "the band stops one row above the bottom status row"
    );

    let bottom = size.height - 1;
    assert_eq!(
        buf[(size.width - 1, bottom)].bg,
        status_bg,
        "the focused status bar reaches the window's last column"
    );
}

#[test]
fn single_minimap_mode_declares_one_strip_following_focus() {
    use stoat_config::MinimapMode;
    use stoatty_protocol::command::Command;

    let content_id = |h: &Stoat| -> u32 {
        let (editor_id, _) = h.focused_editor_ids().expect("focused editor");
        let buffer_id = h
            .active_workspace()
            .editors
            .get(editor_id)
            .expect("editor")
            .buffer_id;
        h.surface
            .ledger
            .minimap_content
            .get(&(h.active_workspace, buffer_id))
            .expect("minimap content for the focused buffer")
            .content_id()
    };
    let single_strips = |cmds: &[Command]| -> Vec<u32> {
        cmds.iter()
            .filter_map(|c| match c {
                Command::Minimap(m) if m.strip_id == u32::MAX => Some(m.content_id),
                _ => None,
            })
            .collect()
    };

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.settings.editor_minimap = Some(MinimapMode::Single);
    h.resize(200, 24);

    let a = h.write_file("a.txt", "alpha\nbravo\ncharlie\n");
    let b = h.write_file("b.txt", "delta\necho\nfoxtrot\n");
    h.open_file(&a);
    h.type_action("SplitRight()");
    h.open_file(&b);
    h.settle();

    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    let cmds = drain_apc(&mut rx);
    assert!(
        cmds.iter()
            .all(|c| !matches!(c, Command::Minimap(m) if m.strip_id != u32::MAX)),
        "single mode declares no per-pane strips, got {cmds:?}"
    );
    let b_content = content_id(&h.stoat);
    assert_eq!(
        single_strips(&cmds).last().copied(),
        Some(b_content),
        "the single strip shows the focused buffer"
    );

    h.type_action("FocusNext()");
    h.settle();
    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    let cmds = drain_apc(&mut rx);
    let a_content = content_id(&h.stoat);
    assert_ne!(a_content, b_content, "the two panes show different buffers");
    assert_eq!(
        single_strips(&cmds).last().copied(),
        Some(a_content),
        "the strip redeclares for the newly focused buffer"
    );
}

#[test]
fn minimap_drops_content_when_the_buffer_closes() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/minimap-drop");
    let a = root.join("a.txt");
    let b = root.join("b.txt");
    h.fake_fs().insert_file(&a, b"alpha\nbravo\n");
    h.fake_fs().insert_file(&b, b"charlie\ndelta\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path: a });
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path: b });
    h.settle();
    h.resize(80, 24);
    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    emit_minimap(&mut h.stoat);
    let _ = drain_apc(&mut rx);

    action_handlers::dispatch(&mut h.stoat, &stoat_action::CloseBuffer);
    h.settle();
    let _ = h.stoat.render();
    emit_minimap(&mut h.stoat);
    let closed = drain_apc(&mut rx);
    assert!(
        closed
            .iter()
            .any(|cmd| matches!(cmd, Command::MinimapDrop(_))),
        "closing a buffer drops its minimap content, got {closed:?}"
    );
}

#[test]
fn minimap_view_tracks_the_scroll_position() {
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/minimap-view");
    let path = root.join("a.txt");
    let body: String = (0..200).map(|i| format!("line {i}\n")).collect();
    h.fake_fs().insert_file(&path, body.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    h.resize(120, 24);

    let _ = h.stoat.render();
    apc_emit::emit_smooth_scroll(&mut h.stoat);
    let first = drain_apc(&mut rx);
    let top_at_origin = first.iter().find_map(|cmd| match cmd {
        Command::MinimapView(v) => Some(v.top_256),
        _ => None,
    });
    assert_eq!(
        top_at_origin,
        Some(0),
        "the origin thumb sits at line 0, got {first:?}"
    );

    let editor_id = h.stoat.focused_editor_ids().expect("focused editor").0;
    {
        let editor = h
            .stoat
            .active_workspace_mut()
            .editors
            .get_mut(editor_id)
            .expect("editor");
        editor.scroll_row = 50;
        editor.scroll_offset = 50.0;
    }
    let _ = h.stoat.render();
    apc_emit::emit_smooth_scroll(&mut h.stoat);
    let scrolled = drain_apc(&mut rx);
    let top_after_scroll = scrolled.iter().find_map(|cmd| match cmd {
        Command::MinimapView(v) => Some(v.top_256),
        _ => None,
    });
    assert_eq!(
        top_after_scroll,
        Some(50 * 256),
        "the thumb tracks the scrolled top row, got {scrolled:?}"
    );
}

/// The window pads the view by two strip spans on each side. A strip draws
/// its cells times six lines and rides at most one span past the view,
/// so the window holds every line it draws, plus a span of scroll margin.
/// A strip shorter than the viewport pads by the viewport.
#[test]
fn the_build_window_pads_the_view_by_two_strip_spans() {
    let mut h = stoat::test_harness::TestHarness::default();
    let root = PathBuf::from("/minimap-window");
    let path = root.join("a.txt");
    h.fake_fs()
        .insert_file(&path, vec!["ln"; 3000].join("\n").as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    h.resize(80, 40);
    let _ = h.stoat.render();

    let editor_id = h.stoat.focused_editor_ids().expect("focused editor").0;
    let editor = h
        .stoat
        .active_workspace_mut()
        .editors
        .get_mut(editor_id)
        .expect("editor");
    editor.scroll_row = 1000;
    editor.scroll_frac = 0.0;
    editor.viewport_rows = Some(30);
    let snapshot = editor.display_map.snapshot();
    let view = minimap_view_window(&snapshot, 1000.0, 30);
    let strip = |height| Some(Rect::new(0, 0, 8, height));
    let window = |rows| BuildWindow { rows, from: 1000 };

    assert_eq!(
        [
            minimap_build_window(view, 30, None, Density::LINE),
            minimap_build_window(view, 30, strip(40), Density::LINE),
            minimap_build_window(view, 30, strip(20), Density::LINE),
        ],
        [window(640..1390), window(520..1510), window(640..1390)],
    );
}

/// Several soft-wrapped display rows share one buffer line, and the strip
/// draws one row per buffer line. An unconverted display top therefore
/// overruns the strip's scrollable span near the bottom of the file, which
/// pushes the thumb past the strip's bottom edge entirely.
#[test]
fn minimap_view_maps_wrapped_rows_to_buffer_lines() {
    use stoatty_protocol::command::Command;

    fn view_after_scroll(
        h: &mut stoat::test_harness::TestHarness,
        rx: &mut UnboundedReceiver<Vec<u8>>,
        editor_id: EditorId,
        display_row: u32,
    ) -> (u32, u32) {
        let _ = drain_apc(rx);
        {
            let editor = h
                .stoat
                .active_workspace_mut()
                .editors
                .get_mut(editor_id)
                .expect("editor");
            editor.scroll_row = display_row;
            editor.scroll_offset = display_row as f32;
        }
        let _ = h.stoat.render();
        apc_emit::emit_smooth_scroll(&mut h.stoat);
        let cmds = drain_apc(rx);
        cmds.iter()
            .rev()
            .find_map(|cmd| match cmd {
                Command::MinimapView(v) => Some((v.top_256, v.visible_256)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("a minimap view emit, got {cmds:?}"))
    }

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/minimap-wrap");
    let path = root.join("wide.txt");
    // No trailing newline, so every buffer line is a long one and the wrap
    // ratio stays uniform across the file.
    let body = (0..60)
        .map(|i| format!("{i}{}", "w".repeat(150)))
        .collect::<Vec<_>>()
        .join("\n");
    h.fake_fs().insert_file(&path, body.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    // Wide enough for the minimap strip to render at all, so the wrap comes
    // from the line length rather than a cramped pane.
    h.resize(120, 24);
    let _ = h.stoat.render();

    let editor_id = h.stoat.focused_editor_ids().expect("focused editor").0;
    // The emit measures the window against the pool region, so the expected
    // spans below must be derived from that same height.
    let pool_rows = {
        let panes = apc_emit::editor_pool_panes(&h.stoat);
        let (_, _, region) = panes[0];
        region.height as u32
    };
    let (display_rows, buffer_lines, mid, bottom) = {
        let editor = h
            .stoat
            .active_workspace_mut()
            .editors
            .get_mut(editor_id)
            .expect("editor");
        let snapshot = editor.display_map.snapshot();
        let display_rows = snapshot.line_count();
        let line_at = |row: u32| {
            snapshot
                .display_to_buffer(DisplayPoint::new(row, 0))
                .expect("a text row")
                .row
        };
        // The top display row, its buffer line, and the buffer lines the
        // pooled viewport covers from there.
        let window = |top_row: u32| {
            let last = (top_row + pool_rows - 1).min(display_rows - 1);
            (
                top_row,
                line_at(top_row),
                line_at(last) - line_at(top_row) + 1,
            )
        };
        let max_scroll = display_rows
            .saturating_sub(1)
            .saturating_sub(pool_rows.saturating_sub(1));
        (
            display_rows,
            snapshot.buffer_line_count(),
            window(display_rows / 2),
            window(max_scroll),
        )
    };
    assert_eq!(
        display_rows,
        buffer_lines * 2,
        "the fixture must soft-wrap every line into exactly two display rows"
    );

    let (mid_row, mid_line, mid_visible) = mid;
    let emitted = view_after_scroll(&mut h, &mut rx, editor_id, mid_row);
    assert_eq!(
        emitted,
        (mid_line * 256, mid_visible * 256),
        "display row {mid_row} maps to buffer line {mid_line} over {mid_visible} lines"
    );

    let (max_row, max_line, max_visible) = bottom;
    let (top_256, visible) = view_after_scroll(&mut h, &mut rx, editor_id, max_row);
    assert_eq!(
        (top_256, visible),
        (max_line * 256, max_visible * 256),
        "the bottom-scrolled top maps to buffer line {max_line} over {max_visible} lines"
    );
    assert_eq!(
        (top_256 + visible) / 256,
        buffer_lines,
        "the bottom-scrolled window ends exactly at the last buffer line, so the thumb \
         stays on the strip"
    );
}

#[test]
fn single_minimap_mode_syncs_content_for_every_visible_buffer() {
    use stoat_config::MinimapMode;
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.settings.editor_minimap = Some(MinimapMode::Single);
    h.resize(200, 24);

    let a = h.write_file("a.txt", "alpha\nbravo\ncharlie\n");
    let b = h.write_file("b.txt", "delta\necho\nfoxtrot\n");
    h.open_file(&a);
    h.type_action("SplitRight()");
    h.open_file(&b);
    h.settle();
    let _ = h.stoat.render();

    let buffer_ids: Vec<BufferId> = {
        let ws = h.stoat.active_workspace();
        ws.panes
            .split_panes()
            .filter_map(|(_, pane)| match pane.view {
                View::Editor(editor_id) => Some(ws.editors.get(editor_id)?.buffer_id),
                _ => None,
            })
            .collect()
    };
    assert_eq!(buffer_ids.len(), 2, "two visible editor buffers");
    let content_ids: Vec<u32> = buffer_ids
        .iter()
        .map(|&buffer_id| {
            h.stoat
                .surface
                .ledger
                .minimap_content
                .get(&(h.stoat.active_workspace, buffer_id))
                .expect("content for a visible buffer")
                .content_id()
        })
        .collect();

    emit_minimap(&mut h.stoat);
    let synced: std::collections::HashSet<u32> = drain_apc(&mut rx)
        .iter()
        .filter_map(|c| match c {
            Command::MinimapLines(l) => Some(l.content_id),
            _ => None,
        })
        .collect();
    for id in content_ids {
        assert!(
            synced.contains(&id),
            "single mode syncs minimap_lines for every visible buffer; missing {id}, got {synced:?}"
        );
    }
}

#[test]
fn single_minimap_view_follows_focus_and_rekeys_by_strip() {
    use stoat_config::MinimapMode;
    use stoatty_protocol::command::Command;

    let single_views = |cmds: &[Command]| -> Vec<u32> {
        cmds.iter()
            .filter_map(|c| match c {
                Command::MinimapView(v) if v.strip_id == u32::MAX => Some(v.top_256),
                _ => None,
            })
            .collect()
    };

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.settings.editor_minimap = Some(MinimapMode::Single);
    h.resize(200, 24);

    let a = h.write_file("a.txt", "alpha\nbravo\ncharlie\n");
    let b = h.write_file("b.txt", "delta\necho\nfoxtrot\n");
    h.open_file(&a);
    h.type_action("SplitRight()");
    h.open_file(&b);
    h.settle();

    let _ = h.stoat.render();
    apc_emit::emit_smooth_scroll(&mut h.stoat);
    let cmds = drain_apc(&mut rx);
    assert_eq!(
        single_views(&cmds).last().copied(),
        Some(0),
        "single mode emits a view frame for strip u32::MAX at the origin"
    );
    assert!(
        cmds.iter()
            .all(|c| !matches!(c, Command::MinimapView(v) if v.strip_id != u32::MAX)),
        "single mode emits no per-pane view frames, got {cmds:?}"
    );

    // Focus the other pane, also at offset 0. Without keying the dedup by
    // strip and storing the pool, the shared strip would skip this frame as
    // an unmoved viewport. The pool change forces the re-emit.
    h.type_action("FocusNext()");
    h.settle();
    let _ = h.stoat.render();
    apc_emit::emit_smooth_scroll(&mut h.stoat);
    let cmds = drain_apc(&mut rx);
    assert_eq!(
        single_views(&cmds).last().copied(),
        Some(0),
        "focusing another pane at the same offset re-emits the strip view"
    );
}

/// The band keeps tracking the editor that focus leaves for a pane with no
/// strip. It declares that editor's strip and feeds its thumb, and a press
/// on it scrolls that editor, whichever of two editor panes focus left.
#[test]
fn single_band_tracks_the_editor_focus_leaves_for_a_label() {
    use crossterm::event::{MouseButton, MouseEventKind};
    use stoat_action::SplitDown;
    use stoat_config::MinimapMode;
    use stoatty_protocol::command::Command;

    let tracked = |focus_left: bool| {
        let mut h = stoat::test_harness::TestHarness::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        h.stoat.set_apc_tx(tx);
        h.stoat.settings.editor_minimap = Some(MinimapMode::Single);
        h.resize(200, 24);

        let lines = |word: &str| -> String { (0..200).map(|i| format!("{word} {i}\n")).collect() };
        let a = h.write_file("a.txt", &lines("alpha"));
        let b = h.write_file("b.txt", &lines("bravo"));
        h.open_file(&a);
        h.type_action("SplitRight()");
        h.open_file(&b);
        if focus_left {
            h.type_action("FocusLeft()");
        }
        h.settle();
        let _ = h.stoat.render();
        let (editor, buffer) = h.stoat.focused_editor_ids().expect("a focused editor");

        // The split and the label land before the next paint, as an action
        // that splits into a pane with no strip does. A typed key paints
        // after it, which stamps the new pane while it still shows an editor.
        action_handlers::dispatch(&mut h.stoat, &SplitDown);
        h.settle();
        let ws = h.stoat.active_workspace_mut();
        let label = ws.panes.focus();
        ws.panes.pane_mut(label).view = View::Label("x".into());
        let _ = h.stoat.render();
        apc_emit::emit_apc_scene(&mut h.stoat);
        apc_emit::emit_smooth_scroll(&mut h.stoat);
        let commands = drain_apc(&mut rx);
        let declared: Vec<u32> = commands
            .iter()
            .filter_map(|command| match command {
                Command::Minimap(strip) if strip.strip_id == SINGLE_MINIMAP_STRIP_ID => {
                    Some(strip.content_id)
                },
                _ => None,
            })
            .collect();
        let thumb = commands.iter().rev().find_map(|command| match command {
            Command::MinimapView(view) if view.strip_id == SINGLE_MINIMAP_STRIP_ID => {
                Some(view.top_256)
            },
            _ => None,
        });
        let content = h.stoat.surface.ledger.minimap_content[&(h.stoat.active_workspace, buffer)]
            .content_id();

        let band = h
            .stoat
            .surface
            .single_minimap_rect
            .expect("single mode reserves a band");
        h.stoat.update(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            band.x + band.width / 2,
            band.y + band.height / 2,
        ));
        let scrolled = h.stoat.active_workspace().editors[editor].scroll_row > 0;
        (declared, thumb, content, scrolled)
    };

    for side in ["left", "right"] {
        let (declared, thumb, content, scrolled) = tracked(side == "left");
        assert_eq!(
            (declared, thumb, scrolled),
            (vec![content], Some(0), true),
            "the band declares, feeds the thumb of, and scrolls the {side} editor that focus \
             left",
        );
    }
}

/// The palette takes the list-modal width, so on a wide window its box
/// reaches the band and it undeclares the strip as the finder does.
#[test]
fn a_centered_modal_undeclares_the_single_strip() {
    use stoat_action::{OpenCommandPalette, OpenFileFinder};
    use stoat_config::MinimapMode;
    use stoatty_protocol::command::Command;

    let strip_declared = |cmds: &[Command]| -> bool {
        cmds.iter()
            .any(|c| matches!(c, Command::Minimap(m) if m.strip_id == u32::MAX))
    };

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.settings.editor_minimap = Some(MinimapMode::Single);
    h.resize(200, 24);

    let a = h.write_file("a.txt", "alpha\nbravo\ncharlie\n");
    h.open_file(&a);
    h.settle();

    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    assert!(
        strip_declared(&drain_apc(&mut rx)),
        "single mode declares the strip while no modal is open"
    );

    action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
    h.settle();
    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    assert!(
        !strip_declared(&drain_apc(&mut rx)),
        "opening the finder undeclares the strip so the modal owns the right edge"
    );

    h.stoat.file_finder = None;
    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    assert!(
        strip_declared(&drain_apc(&mut rx)),
        "closing the finder redeclares the strip"
    );

    action_handlers::dispatch(&mut h.stoat, &OpenCommandPalette);
    h.settle();
    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    assert!(
        !strip_declared(&drain_apc(&mut rx)),
        "opening the palette undeclares it too"
    );
}

#[test]
fn the_hints_box_draws_over_the_single_strip() {
    use stoat_config::MinimapMode;
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.stoat.settings.editor_minimap = Some(MinimapMode::Single);
    h.resize(200, 24);

    let a = h.write_file("a.txt", "alpha\nbravo\ncharlie\n");
    h.open_file(&a);
    h.settle();

    // The which-key box is standing hints, not a centered modal, so the strip
    // stays declared and the box draws on top of it.
    h.type_keys("space");
    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);

    let cmds = drain_apc(&mut rx);
    let strip_idx = cmds
        .iter()
        .position(|c| matches!(c, Command::Minimap(m) if m.strip_id == u32::MAX))
        .expect("the single strip stays declared under the hints box");
    // The status row's mode chip is a panel too, one row tall.
    let panel_idx = cmds
        .iter()
        .position(|c| matches!(c, Command::Panel(panel) if panel.height > 1))
        .expect("the hints box emits a panel");
    assert!(
        strip_idx < panel_idx,
        "the strip declares before the hints panel so the panel occludes their overlap"
    );
}

/// A plain text file whose line 1 the diff marks modified, open in an 80x24
/// pane, with the receiver of the frames the session sends and the file's
/// path.
fn modified_line_fixture() -> (
    stoat::test_harness::TestHarness,
    UnboundedReceiver<Vec<u8>>,
    PathBuf,
) {
    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/minimap-marks");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"keep\nnew\ntail\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();

    let buffer_id = h.stoat.focused_editor_ids().expect("editor").1;
    {
        let base = "keep\nold\ntail\n";
        let text = "keep\nnew\ntail\n";
        let dm = stoat::diff_map::DiffMap::from_structural_changes(
            stoat_language::structural_diff::diff(base, text),
            Arc::new(base.to_string()),
            text,
        );
        h.stoat
            .active_workspace()
            .buffers
            .get(buffer_id)
            .expect("buffer")
            .write()
            .expect("poisoned")
            .diff_map = Some(dm);
    }
    h.stoat
        .active_workspace_mut()
        .panes
        .resize(Rect::new(0, 0, 80, 24));
    (h, rx, path)
}

#[test]
fn minimap_marks_diff_and_diagnostic_lines() {
    use lsp_types::DiagnosticSeverity;
    use stoat::minimap::EdgeClass;
    use stoatty_protocol::command::{Command, MinimapRun};

    fn diag(line: u32, severity: DiagnosticSeverity) -> lsp_types::Diagnostic {
        lsp_types::Diagnostic {
            range: lsp_types::Range {
                start: lsp_types::Position { line, character: 0 },
                end: lsp_types::Position { line, character: 1 },
            },
            severity: Some(severity),
            ..Default::default()
        }
    }

    // The runs of buffer line `n` in the most recent emit that carries it.
    fn line_runs(cmds: &[Command], n: u32) -> Option<Vec<MinimapRun>> {
        cmds.iter().rev().find_map(|cmd| match cmd {
            Command::MinimapLines(l) => {
                let idx = n.checked_sub(l.start)? as usize;
                l.lines.get(idx).map(|runs| runs.to_vec())
            },
            _ => None,
        })
    }

    fn run(start_col: u8, len: u8, class: u8, weight: u8) -> MinimapRun {
        MinimapRun {
            start_col,
            len,
            class,
            weight,
        }
    }

    let (mut h, mut rx, path) = modified_line_fixture();
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;
    let buffer_id = h.stoat.focused_editor_ids().expect("editor").1;

    let modified = h.stoat.minimap_class_table.edge_class(EdgeClass::Modified);
    let error = h.stoat.minimap_class_table.edge_class(EdgeClass::Error);
    let lane = [run(0, 6, modified, 255), run(8, 112, modified, 41)];
    let tick = run(114, 6, error, 255);
    let (keep, new, tail) = (run(8, 4, 0, 190), run(8, 3, 0, 190), run(8, 4, 0, 190));

    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    emit_minimap(&mut h.stoat);
    let first = drain_apc(&mut rx);
    assert_eq!(
        line_runs(&first, 1),
        Some([&lane[..], &[new]].concat()),
        "the modified line takes the modified lane and tint, got {first:?}"
    );

    h.seed_diagnostics(path.clone(), vec![diag(1, DiagnosticSeverity::ERROR)]);
    let _ = h.stoat.render();
    emit_minimap(&mut h.stoat);
    let errored = drain_apc(&mut rx);
    assert_eq!(
        line_runs(&errored, 1),
        Some([&lane[..], &[new, tick]].concat()),
        "an error ticks the right edge beside the diff lane, got {errored:?}"
    );

    h.seed_diagnostics(path.clone(), vec![]);
    let _ = h.stoat.render();
    emit_minimap(&mut h.stoat);
    let cleared = drain_apc(&mut rx);
    assert_eq!(
        line_runs(&cleared, 1),
        Some([&lane[..], &[new]].concat()),
        "clearing the diagnostic drops the tick, got {cleared:?}"
    );
    let touched: Vec<u32> = cleared
        .iter()
        .filter_map(|c| match c {
            Command::MinimapLines(l) => Some(l.start),
            _ => None,
        })
        .collect();
    assert_eq!(touched, vec![1], "only the formerly-marked line re-splices");

    // A recomputed diff moves the hunk to line 2 with the buffer untouched,
    // so line 2 has to pick up a mark it has never carried before.
    {
        let base = "keep\nnew\nold\n";
        let text = "keep\nnew\ntail\n";
        let dm = stoat::diff_map::DiffMap::from_structural_changes(
            stoat_language::structural_diff::diff(base, text),
            Arc::new(base.to_string()),
            text,
        );
        h.stoat
            .active_workspace()
            .buffers
            .get(buffer_id)
            .expect("buffer")
            .write()
            .expect("poisoned")
            .diff_map = Some(dm);
    }
    let _ = h.stoat.render();
    emit_minimap(&mut h.stoat);
    let moved = drain_apc(&mut rx);
    assert_eq!(
        (line_runs(&moved, 2), line_runs(&moved, 1)),
        (Some([&lane[..], &[tail]].concat()), Some(vec![new])),
        "the newly-differing line takes the modified lane, and line 1 matches \
         the base again, so it carries its content alone, got {moved:?}"
    );

    h.seed_diagnostics(path, vec![diag(0, DiagnosticSeverity::ERROR)]);
    let _ = h.stoat.render();
    emit_minimap(&mut h.stoat);
    let on_clean = drain_apc(&mut rx);
    assert_eq!(
        line_runs(&on_clean, 0),
        Some(vec![keep, tick]),
        "a diagnostic ticks a line no hunk covers, got {on_clean:?}"
    );
}

/// The run classes of buffer line `n` in the most recent emit that carries
/// it.
fn line_classes(cmds: &[stoatty_protocol::command::Command], n: u32) -> Option<Vec<u8>> {
    use stoatty_protocol::command::Command;

    cmds.iter().rev().find_map(|cmd| match cmd {
        Command::MinimapLines(l) => {
            let idx = n.checked_sub(l.start)? as usize;
            l.lines
                .get(idx)
                .map(|runs| runs.iter().map(|run| run.class).collect())
        },
        _ => None,
    })
}

/// A changed row leads with its lane at full strength and a 16 percent tint
/// of the lane's color across its content, which keeps the plain syntax
/// classes. An unchanged row carries its content alone.
#[test]
fn a_diff_row_carries_its_tint() {
    use stoat::minimap::EdgeClass;
    use stoatty_protocol::command::{Command, MinimapRun};

    let (mut h, mut rx, _) = modified_line_fixture();
    let lane = h.stoat.minimap_class_table.edge_class(EdgeClass::Modified);
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;
    let cmds = emit_frame(&mut h, &mut rx);
    let runs = cmds.iter().rev().find_map(|cmd| match cmd {
        Command::MinimapLines(l) => l.lines.get(1usize.checked_sub(l.start as usize)?).cloned(),
        _ => None,
    });
    let runs = runs.expect("the modified line goes out");

    assert_eq!(
        (
            line_classes(&cmds, 0),
            runs[..2].to_vec(),
            runs[2..]
                .iter()
                .all(|run| run.class == 0 && run.start_col >= 8)
        ),
        (
            Some(vec![0]),
            vec![
                MinimapRun {
                    start_col: 0,
                    len: 6,
                    class: lane,
                    weight: 255,
                },
                MinimapRun {
                    start_col: 8,
                    len: 112,
                    class: lane,
                    weight: 41,
                },
            ],
            true,
        ),
        "the modified line takes its lane, then its tint, then its plain content",
    );
}

/// Paint a frame, send its scene and its minimap content, and return every
/// command the terminal receives.
fn emit_frame(
    h: &mut stoat::test_harness::TestHarness,
    rx: &mut UnboundedReceiver<Vec<u8>>,
) -> Vec<stoatty_protocol::command::Command> {
    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    emit_minimap(&mut h.stoat);
    drain_apc(rx)
}

/// The single band follows its editor into the diff view, where it
/// declares the editor's diff view strip in the class table's palette, as
/// it does over a plain editor, again at a theme switch. The declaration
/// names the class table's first Change Mark class, and the strip's rows
/// draw their text in the diff gray under their Change Marks.
///
/// Neither a soften step nor a syntax toggle sends a band or a row, since
/// neither the palette nor the rows hold a dial.
#[test]
fn a_diff_view_band_declares_the_syntax_palette() {
    use stoat::minimap::{EdgeClass, SINGLE_MINIMAP_STRIP_ID};
    use stoat_action::SetTheme;
    use stoatty_protocol::command::Command;

    let band = |cmds: &[Command]| {
        cmds.iter().find_map(|c| match c {
            Command::Minimap(m) if m.strip_id == SINGLE_MINIMAP_STRIP_ID => {
                Some((m.content_id, m.palette.clone(), m.mark_class))
            },
            _ => None,
        })
    };
    let splices = |cmds: &[Command]| {
        cmds.iter()
            .filter(|c| matches!(c, Command::MinimapLines(_)))
            .count()
    };

    let (mut h, mut rx, _) = modified_line_fixture();
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;
    h.stoat.diff_soften = 1;
    // The diff view's hints box shares the overlay lane with the band, so a
    // toggle mark that the box repaints sends the band again.
    h.stoat.screen_hints_hidden = true;
    h.resize(120, 24);
    stoat::workspace::diff::enter_diff_view(&mut h.stoat);
    let diff = emit_frame(&mut h, &mut rx);
    h.stoat.diff_soften = 0;
    let stepped = emit_frame(&mut h, &mut rx);
    h.stoat.diff_syntax = false;
    let flat = emit_frame(&mut h, &mut rx);

    let editor_id = h.stoat.focused_editor_ids().expect("editor").0;
    let strip = h.stoat.surface.ledger.diff_view_strips[&(h.stoat.active_workspace, editor_id)]
        .content_id();
    let table = &h.stoat.minimap_class_table;
    let first_palette = table.palette().to_vec();
    assert_eq!(
        (
            band(&diff),
            line_classes(&diff, 1),
            band(&stepped),
            band(&flat),
            (splices(&stepped), splices(&flat)),
        ),
        (
            Some((strip, first_palette.clone(), table.mark_class())),
            Some(vec![
                table.edge_class(EdgeClass::DiffText),
                table.edge_class(EdgeClass::MarkAdded),
            ]),
            None,
            None,
            (0, 0),
        ),
        "the band declares the diff view strip in the class table's palette over its \
         synced rows, and neither a soften step nor a syntax toggle sends a row",
    );

    action_handlers::dispatch(
        &mut h.stoat,
        &SetTheme {
            name: "gruvbox-light".to_string(),
        },
    );
    let themed = emit_frame(&mut h, &mut rx);

    let themed_palette = h.stoat.minimap_class_table.palette().to_vec();
    let mark_class = h.stoat.minimap_class_table.mark_class();
    assert_ne!(themed_palette, first_palette, "the theme moves the palette");
    assert_eq!(
        band(&themed),
        Some((strip, themed_palette, mark_class)),
        "a theme switch declares the class table's palette under the new theme",
    );
}

/// A strip declares the class table's palette for its focus, in the diff
/// view as in a plain editor. A focused strip takes the palette as it is,
/// and an unfocused strip takes it at the inactive dim. A terminal before
/// protocol 13 receives the same palettes.
#[test]
fn a_strip_declares_the_palette_for_its_focus() {
    use stoatty_protocol::command::Command;

    // A session per protocol, because a session's terminal changes protocol
    // only across a handshake, which the pane cache keys on.
    for protocol in [stoatty_protocol::PROTOCOL_VERSION, 12] {
        let mut h = stoat::test_harness::TestHarness::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        h.stoat.set_apc_tx(tx);
        h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
        h.stoat.stoatty_protocol = protocol;
        // Wide enough that each vertical split clears the minimap min-width
        // gate.
        h.resize(260, 24);
        let a = h.write_file("a.txt", "alpha\n");
        let b = h.write_file("b.txt", "bravo\n");
        // Sorted, because the frame says nothing about which pane declares
        // first. Each frame holds one diff pane and one plain pane under
        // opposite focus, and the strip ids tell the two apart.
        let mut declared = |h: &mut stoat::test_harness::TestHarness| {
            let mut palettes: Vec<(u32, Vec<[u8; 3]>)> = emit_frame(h, &mut rx)
                .into_iter()
                .filter_map(|c| match c {
                    Command::Minimap(m) => Some((m.strip_id, m.palette)),
                    _ => None,
                })
                .collect();
            palettes.sort();
            palettes.dedup();
            palettes
        };
        let focused_pane = |h: &stoat::test_harness::TestHarness| {
            let ws = h.stoat.active_workspace();
            ws.panes.pane(ws.panes.focus()).index
        };

        h.open_file(&a);
        h.type_action("SplitRight()");
        h.open_file(&b);
        h.type_action("FocusNext()");
        app::focused_editor_mut(&mut h.stoat)
            .expect("editor")
            .set_diff_view(true);
        let diff_pane = focused_pane(&h);
        let diff_focused = declared(&mut h);

        // The keys the harness finds for FocusNext leave a diff view rather
        // than move the focus, so the focus moves through the pane tree.
        h.stoat.active_workspace_mut().panes.focus_next();
        let plain_pane = focused_pane(&h);
        let diff_unfocused = declared(&mut h);

        let table = &h.stoat.minimap_class_table;
        let bg = theme_colors::style_rgb(
            h.stoat
                .theme
                .try_get(stoat::theme::scope::UI_BACKGROUND)
                .and_then(|s| s.bg),
        )
        .expect("the test theme has an rgb background");
        let dim = h.stoat.painted_inactive_dim();
        let dimmed = |palette: &[[u8; 3]]| -> Vec<[u8; 3]> {
            palette
                .iter()
                .map(|&c| theme_colors::dim_rgb(c, bg, dim))
                .collect()
        };
        let plain = table.palette().to_vec();
        let sorted = |mut pair: Vec<(u32, Vec<[u8; 3]>)>| {
            pair.sort();
            pair
        };
        assert_eq!(
            (diff_focused, diff_unfocused),
            (
                sorted(vec![
                    (diff_pane, plain.clone()),
                    (plain_pane, dimmed(&plain))
                ]),
                sorted(vec![(diff_pane, dimmed(&plain)), (plain_pane, plain)]),
            ),
            "at protocol {protocol}",
        );
    }
}

/// The style id and interner for the first `THEME_KEYS` scope, as the
/// production paths hand them to a token channel.
///
/// Tokens must intern through the shared table, since that is what the
/// minimap's class lookup is keyed by.
fn first_scope_style(stoat: &Stoat) -> (HighlightStyleId, Arc<HighlightStyleInterner>) {
    let style = stoat
        .syntax_styles
        .id_for_highlight(stoat_language::HighlightId(0))
        .expect("the first theme key resolves");
    (style, stoat.syntax_styles.interner.clone())
}

#[test]
fn minimap_colors_align_past_a_leading_tab() {
    use std::sync::Arc;
    use stoat::display_map::highlights::SemanticTokenHighlight;
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/minimap-tab");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"\tfoo\nbar\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let (editor_id, buffer_id) = {
        let ids = h.stoat.focused_editor_ids().expect("editor");
        (ids.0, ids.1)
    };

    // Give the token a real syntax scope so it maps to a class.
    let (style, interner) = first_scope_style(&h.stoat);
    let expected_class = h.stoat.minimap_class_table.class_of(style);
    assert_ne!(
        expected_class, 0,
        "the test style must map to a syntax class"
    );

    let range = {
        let shared = h
            .stoat
            .active_workspace()
            .buffers
            .get(buffer_id)
            .expect("buffer");
        let snap = shared.read().expect("poisoned").snapshot.clone();
        snap.anchor_at(1, Bias::Right)..snap.anchor_at(4, Bias::Left)
    };
    let tokens: Arc<[SemanticTokenHighlight]> =
        Arc::from(vec![SemanticTokenHighlight { range, style }]);
    h.stoat.active_workspace_mut().editors[editor_id]
        .display_map
        .set_semantic_token_highlights(buffer_id, tokens, interner);

    h.stoat
        .active_workspace_mut()
        .panes
        .resize(Rect::new(0, 0, 80, 24));
    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    emit_minimap(&mut h.stoat);
    let cmds = drain_apc(&mut rx);

    let line0 = cmds
        .iter()
        .rev()
        .find_map(|cmd| match cmd {
            Command::MinimapLines(l) if l.start == 0 => l.lines.first().cloned(),
            _ => None,
        })
        .expect("line 0 summary");

    // The tab expands content to column 12, where the token's colored run
    // starts. A token placed by display chunk lands past the raw line's
    // bytes and loses its color.
    assert_eq!(
        line0.first().map(|run| (run.start_col, run.class)),
        Some((12, expected_class)),
        "the run starts at the tab-expanded column in the syntax class, got {line0:?}"
    );
}

/// A strip over a buffer whose row 0 starts with a word in the first syntax
/// scope, built and drained once.
fn colored_word_strip() -> (stoat::test_harness::TestHarness, UnboundedReceiver<Vec<u8>>) {
    use stoat::display_map::highlights::SemanticTokenHighlight;

    let mut h = stoat::test_harness::TestHarness::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = PathBuf::from("/minimap-toggle");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"foo\nbar\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let (editor_id, buffer_id) = {
        let ids = h.stoat.focused_editor_ids().expect("editor");
        (ids.0, ids.1)
    };

    let (style, interner) = first_scope_style(&h.stoat);
    let colored_class = h.stoat.minimap_class_table.class_of(style);
    assert_ne!(
        colored_class, 0,
        "the test style must map to a syntax class"
    );

    let range = {
        let shared = h
            .stoat
            .active_workspace()
            .buffers
            .get(buffer_id)
            .expect("buffer");
        let snap = shared.read().expect("poisoned").snapshot.clone();
        snap.anchor_at(0, Bias::Right)..snap.anchor_at(3, Bias::Left)
    };
    let tokens: Arc<[SemanticTokenHighlight]> =
        Arc::from(vec![SemanticTokenHighlight { range, style }]);
    h.stoat.active_workspace_mut().editors[editor_id]
        .display_map
        .set_semantic_token_highlights(buffer_id, tokens, interner);
    h.stoat
        .active_workspace_mut()
        .panes
        .resize(Rect::new(0, 0, 80, 24));

    assert_eq!(
        synced_row0_class(&mut h, &mut rx),
        Some(colored_class),
        "line 0 is colored under syntax highlighting"
    );
    (h, rx)
}

/// Render a frame and sync the strips, and answer the class of the first
/// run in the last splice that resends row 0.
fn synced_row0_class(
    h: &mut stoat::test_harness::TestHarness,
    rx: &mut UnboundedReceiver<Vec<u8>>,
) -> Option<u8> {
    use stoatty_protocol::command::Command;

    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    emit_minimap(&mut h.stoat);
    drain_apc(rx).iter().rev().find_map(|cmd| match cmd {
        Command::MinimapLines(l) if l.start == 0 => l
            .lines
            .first()
            .and_then(|runs| runs.first())
            .map(|r| r.class),
        _ => None,
    })
}

#[test]
fn minimap_recolors_on_syntax_toggle() {
    let (mut h, mut rx) = colored_word_strip();

    // Toggling syntax off re-summarizes the built lines monochrome, with no
    // buffer edit.
    h.stoat.syntax_highlight = false;
    assert_eq!(
        synced_row0_class(&mut h, &mut rx),
        Some(0),
        "the toggle recolors line 0 monochrome"
    );
}

/// A class table that gives the word's scope no class recolors the row, as
/// a theme switch that takes the scope's foreground away does.
#[test]
fn minimap_recolors_on_a_class_table_change() {
    use stoat::{minimap::ClassTable, theme::Theme};

    let (mut h, mut rx) = colored_word_strip();

    h.stoat.minimap_class_table = ClassTable::from_theme(&Theme::empty());
    assert_eq!(
        synced_row0_class(&mut h, &mut rx),
        Some(0),
        "the new table recolors line 0 with no buffer edit"
    );
}

/// Several spans across several rows, including one that runs past a line
/// ending and one outside the asked-for range, so the bucketing has to clip
/// each piece to its own row and drop what the range does not reach.
#[test]
fn minimap_line_tokens_buckets_each_span_into_its_rows() {
    use std::sync::Arc;
    use stoat::display_map::highlights::SemanticTokenHighlight;

    let mut h = stoat::test_harness::TestHarness::default();
    let root = PathBuf::from("/minimap-buckets");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"aaaa\nbbbb\ncccc\ndddd\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let (editor_id, buffer_id) = {
        let ids = h.stoat.focused_editor_ids().expect("editor");
        (ids.0, ids.1)
    };
    let (style, interner) = first_scope_style(&h.stoat);
    let class = h.stoat.minimap_class_table.class_of(style);
    assert_ne!(class, 0, "the test style must map to a syntax class");

    // Rows are five bytes each. One span covers the tail of row 0 through
    // the head of row 2, one sits inside row 3, and one covers row 5, which
    // the file does not reach.
    let spans: Arc<[SemanticTokenHighlight]> = {
        let shared = h
            .stoat
            .active_workspace()
            .buffers
            .get(buffer_id)
            .expect("buffer");
        let snap = shared.read().expect("poisoned").snapshot.clone();
        let at = |start: usize, end: usize| SemanticTokenHighlight {
            range: snap.anchor_at(start, Bias::Right)..snap.anchor_at(end, Bias::Left),
            style,
        };
        Arc::from(vec![at(2, 12), at(16, 18), at(25, 27)])
    };
    h.stoat.active_workspace_mut().editors[editor_id]
        .display_map
        .set_semantic_token_highlights(buffer_id, spans, interner);

    let snapshot = h.stoat.active_workspace_mut().editors[editor_id]
        .display_map
        .snapshot();
    let tokens = minimap_line_tokens(
        &snapshot,
        buffer_id,
        h.stoat.syntax_highlight,
        &h.stoat.minimap_class_table,
        0..3,
    );

    let row = |row: u32| -> Vec<(usize, usize, u8)> {
        tokens.get(&row).map_or_else(Vec::new, |line| {
            line.iter()
                .map(|token| (token.range.start, token.range.end, token.class))
                .collect()
        })
    };
    assert_eq!(row(0), vec![(2, 4, class)], "clipped to the line's own end");
    assert_eq!(row(1), vec![(0, 4, class)], "the whole line between");
    assert_eq!(
        row(2),
        vec![(0, 2, class)],
        "clipped to where the span ends"
    );
    assert_eq!(row(3), Vec::new(), "outside the rows asked about");
    assert_eq!(tokens.len(), 3, "and no other row carries anything");
}

/// The editor paints an LSP token over the tree-sitter token under it, so
/// the strip carries the LSP token's class alone over that word.
#[test]
fn an_lsp_token_over_a_syntax_token_colors_the_strip_as_the_text() {
    use stoat::display_map::highlights::{BufferSemanticTokens, SemanticTokenHighlight};

    let mut h = stoat::test_harness::TestHarness::default();
    let root = PathBuf::from("/minimap-overlap");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"word rest\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let (editor_id, buffer_id) = h.stoat.focused_editor_ids().expect("editor");
    let style = |id| {
        h.stoat
            .syntax_styles
            .id_for_highlight(stoat_language::HighlightId(id))
            .expect("the theme key resolves")
    };
    let (syntax, lsp) = (style(0), style(2));
    let interner = h.stoat.syntax_styles.interner.clone();
    let classes = (
        h.stoat.minimap_class_table.class_of(syntax),
        h.stoat.minimap_class_table.class_of(lsp),
    );
    assert!(
        classes.0 != 0 && classes.1 != 0 && classes.0 != classes.1,
        "two distinct syntax classes, got {classes:?}",
    );

    let snap = {
        let shared = h
            .stoat
            .active_workspace()
            .buffers
            .get(buffer_id)
            .expect("buffer");
        shared.read().expect("poisoned").snapshot.clone()
    };
    let word = |style| -> Arc<[SemanticTokenHighlight]> {
        Arc::from(vec![SemanticTokenHighlight {
            range: snap.anchor_at(0, Bias::Right)..snap.anchor_at(4, Bias::Left),
            style,
        }])
    };
    let display_map = &mut h.stoat.active_workspace_mut().editors[editor_id].display_map;
    display_map.set_semantic_token_highlights(buffer_id, word(syntax), interner.clone());
    display_map.set_lsp_token_channel(
        buffer_id,
        BufferSemanticTokens::with_resolved_ends(word(lsp), interner, &[4]),
    );
    let snapshot = display_map.snapshot();

    let tokens = minimap_line_tokens(
        &snapshot,
        buffer_id,
        h.stoat.syntax_highlight,
        &h.stoat.minimap_class_table,
        0..1,
    );
    let row: Vec<(usize, usize, u8)> = tokens[&0]
        .iter()
        .map(|token| (token.range.start, token.range.end, token.class))
        .collect();
    assert_eq!(row, vec![(0, 4, classes.1)]);
}

/// A theme switch keeps the minimap's syntax highlighting.
///
/// Classifying by resolved color meant a switch left the token's stale
/// foreground matching nothing in the new table, so it classified 0 and the
/// token vanished from the strip. Classifying by style id is immune,
/// because the id names the scope rather than a color.
#[test]
fn minimap_keeps_its_classes_across_a_theme_switch() {
    use std::sync::Arc;
    use stoat::display_map::highlights::SemanticTokenHighlight;

    let mut h = stoat::test_harness::TestHarness::default();
    let root = PathBuf::from("/minimap-theme");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"foo\nbar\n");
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let (editor_id, buffer_id) = {
        let ids = h.stoat.focused_editor_ids().expect("editor");
        (ids.0, ids.1)
    };

    let (style, interner) = first_scope_style(&h.stoat);
    let expected = h.stoat.minimap_class_table.class_of(style);
    assert_ne!(expected, 0, "the test style must map to a syntax class");

    let range = {
        let shared = h
            .stoat
            .active_workspace()
            .buffers
            .get(buffer_id)
            .expect("buffer");
        let snap = shared.read().expect("poisoned").snapshot.clone();
        snap.anchor_at(0, Bias::Right)..snap.anchor_at(3, Bias::Left)
    };
    let tokens: Arc<[SemanticTokenHighlight]> =
        Arc::from(vec![SemanticTokenHighlight { range, style }]);
    h.stoat.active_workspace_mut().editors[editor_id]
        .display_map
        .set_semantic_token_highlights(buffer_id, tokens, interner);

    let row0_classes = |stoat: &mut Stoat| {
        let snapshot = stoat.active_workspace_mut().editors[editor_id]
            .display_map
            .snapshot();
        minimap_line_tokens(
            &snapshot,
            buffer_id,
            stoat.syntax_highlight,
            &stoat.minimap_class_table,
            0..1,
        )
        .remove(&0)
        .unwrap_or_default()
        .iter()
        .map(|token| token.class)
        .collect::<Vec<_>>()
    };
    assert_eq!(row0_classes(&mut h.stoat), vec![expected]);

    action_handlers::dispatch(
        &mut h.stoat,
        &stoat_action::SetTheme {
            name: "gruvbox-light".to_string(),
        },
    );

    let after = h.stoat.minimap_class_table.class_of(style);
    assert_ne!(after, 0, "the scope still has a class under the new theme");
    assert_eq!(
        row0_classes(&mut h.stoat),
        vec![after],
        "the token keeps its class instead of dropping off the strip"
    );
}
