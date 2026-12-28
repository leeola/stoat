use crossterm::event::{MouseButton, MouseEventKind};
use ratatui::layout::Rect;
use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use stoat::{
    EventLoop,
    action_handlers::dispatch,
    apc_emit,
    app::Stoat,
    buffer_registry::RetainedLspTokens,
    diff_changes,
    diff_changes::StackStamp,
    display_map::highlights::{BufferSemanticTokens, SemanticTokenHighlight},
    minimap::{
        ClassTable, EdgeClass, LineRuns, MAX_COLUMNS, MinimapDrag, RowMark, Run,
        SINGLE_MINIMAP_STRIP_ID, SYNC_SLICE,
        diff_changes::{header_bar, row_changes, summarize_rows},
        emit,
        emit::convert_minimap_runs,
        grey_row, rail_strip_id, summarize_line,
    },
    pane::{DockPanel, DockSide, DockVisibility, FocusTarget, View},
    test_fixture::{
        apply_minimap, drain_apc, marked_rows, minimap_declarations, mouse_event, rail_mark,
    },
    test_harness::TestHarness,
    theme::Theme,
    window::MAIN_WINDOW_NAME,
    workspace::{Workspace, diff::WorktreeBase},
};
use stoat_config::MinimapMode;
use stoat_language::HighlightId;
use stoat_text::Bias;
use stoatty_protocol::{
    PROTOCOL_VERSION,
    command::{Command, LineSummary},
};
use tokio::sync::mpsc::UnboundedReceiver;

/// `files` staged as changes under a focused changes view, painted once at
/// a width that pairs each modified line with its base line.
fn files_of(files: &[(&str, &str, &str)]) -> TestHarness {
    let mut h = TestHarness::with_size(120, 24);
    h.stoat.settings.editor_minimap = Some(MinimapMode::Off);
    h.stage_review_scenario("/repo", files);
    h.cover_with_diff_changes(false);
    h.settle();
    let _ = h.stoat.render();
    h
}

/// One file whose excerpt shows a context row, a modified row, a context
/// row, a deleted base row, and the empty row after the last newline.
fn one_file() -> TestHarness {
    files_of(&[("a.txt", "a\nb\nc\nd\n", "a\nB\nc\n")])
}

/// The lines `summarize_rows` gives the focused stack's `rows`, with
/// `table`, or the harness's own class table for `None`.
fn stack_lines(
    h: &mut TestHarness,
    rows: Range<usize>,
    table: Option<&ClassTable>,
) -> Vec<LineRuns> {
    let id = h
        .stoat
        .active_workspace()
        .focused_diff_changes_id()
        .expect("a focused changes view");
    let ws_id = h.stoat.active_workspace;
    let Stoat {
        workspaces,
        minimap_class_table,
        ..
    } = &mut h.stoat;
    let Workspace {
        diff_changes_views,
        editors,
        ..
    } = &mut workspaces[ws_id];
    let state = &mut diff_changes_views[id];
    diff_changes::layout_stack(state, editors);
    let table = table.unwrap_or(minimap_class_table);
    summarize_rows(state, editors, rows, table)
}

fn runs(lines: &[LineRuns]) -> Vec<Vec<Run>> {
    lines.iter().map(|line| line.as_slice().to_vec()).collect()
}

/// Every row draws its text in the diff gray, one run per word at full
/// weight from column 8, and the header row a bar in the gray. An added
/// row takes one added mark across its text, a refined modified row an
/// added mark over its changed span alone, and the base row of a removal a
/// removed mark across its text. An unchanged row takes its text alone.
#[test]
fn rows_take_grey_text_and_the_marks_of_their_change() {
    let table = ClassTable::from_theme(&Theme::empty());
    let mut h = files_of(&[(
        "a.txt",
        "a\nlet x = 1;\nc\nd\n",
        "new one\na\nlet x = 2;\nc\n",
    )]);
    let run = |start_col, len, kind| Run {
        start_col,
        len,
        class: table.edge_class(kind),
        weight: 255,
    };
    let text = |start_col, len| run(start_col, len, EdgeClass::DiffText);

    let (_, total) = layout(&mut h);
    let lines = runs(&stack_lines(&mut h, 0..total, Some(&table)));
    assert_eq!(
        lines,
        vec![
            vec![text(0, MAX_COLUMNS as u8)],
            vec![text(8, 3), text(12, 3), run(8, 7, EdgeClass::MarkAdded)],
            vec![text(8, 1)],
            vec![
                text(8, 3),
                text(12, 1),
                text(14, 1),
                text(16, 2),
                run(16, 1, EdgeClass::MarkAdded),
            ],
            vec![text(8, 1)],
            vec![text(8, 1), run(8, 1, EdgeClass::MarkRemoved)],
            vec![],
        ],
    );
}

/// Fourteen changed files of 39 lines under a focused changes view at 120
/// by 24 with the per-pane strip, each excerpt a header and 39 rows, so
/// the stack's 560 rows fold 5 to a band of the 138-row strip.
///
/// Lines 0 to 3 hold, and then each block of five lines changes or holds
/// in turn, so no fold hides more than line 0. Excerpt `k`'s header is
/// stack row `40 * k`, and its line `n` stack row `40 * k + 1 + n`.
fn banded_stack() -> (TestHarness, UnboundedReceiver<Vec<u8>>) {
    let line = |n: usize, edit: bool| match edit && n >= 4 && ((n - 4) / 5).is_multiple_of(2) {
        true => format!("line {n} edit"),
        false => format!("line {n}"),
    };
    let file = |edit: bool| {
        (0..39)
            .map(|n| line(n, edit))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let files: Vec<(String, String, String)> = (0..14)
        .map(|k| (format!("f{k:02}.txt"), file(false), file(true)))
        .collect();
    let staged: Vec<(&str, &str, &str)> = files
        .iter()
        .map(|(path, base, text)| (path.as_str(), base.as_str(), text.as_str()))
        .collect();

    let mut h = TestHarness::with_size(120, 24);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty_protocol = 13;
    h.stoat.set_diff_warm_auto(true);
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    h.stage_review_scenario("/repo", &staged);
    stack_over(&mut h, "f00.txt");
    (h, rx)
}

/// A stack past the strip folds its rows into bands of 5 in the Fit tier,
/// 112 for 560 stack rows. Each band that holds a header draws the header
/// bar, and band 2, the held lines 9 to 13, draws its representative, line
/// 11, in the diff gray with no mark. The thumb ships the 23-row viewport
/// in bands.
#[test]
fn a_stack_past_the_strip_folds_into_bands() {
    let (mut h, mut rx) = banded_stack();
    let commands = frame(&mut h, &mut rx);
    let mut store = Vec::new();
    apply(&mut store, &commands);

    let header = convert_minimap_runs(header_bar(&h.stoat.minimap_class_table));
    let headers: Vec<usize> = (0..store.len()).filter(|&at| store[at] == header).collect();
    let context = convert_minimap_runs(grey_row(
        summarize_line("line 11", &[], RowMark::NONE),
        &LineRuns::default(),
        &h.stoat.minimap_class_table,
    ));
    let rows = h
        .stoat
        .active_workspace()
        .focused_diff_changes()
        .map(|state| state.rows);
    let thumb = strip_frames(&commands)
        .1
        .last()
        .map(|view| (view.1, view.2));

    assert_eq!(
        (rows, store.len(), headers, store[2].clone(), thumb),
        (
            Some(560),
            112,
            (0..14).map(|k| 8 * k).collect(),
            context,
            Some((0, 23 * 256 / 5))
        ),
    );
}

/// A press on a strip of bands lands the cursor on the middle stack row of
/// the band under it, and scrolls that row to the middle of the view. The
/// third cell's middle is band 15, stack rows 75 to 79.
#[test]
fn a_press_on_a_band_lands_on_its_middle_stack_row() {
    let (mut h, mut rx) = banded_stack();
    frame(&mut h, &mut rx);
    let strip = h
        .stoat
        .active_workspace()
        .focused_diff_changes()
        .and_then(|state| state.minimap_rect)
        .expect("the paint reserved a strip");
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        strip.x + 3,
        strip.y + 2,
    ));

    let Workspace {
        diff_changes_views,
        editors,
        ..
    } = h.stoat.active_workspace_mut();
    let state = diff_changes_views
        .values_mut()
        .next()
        .expect("a changes view");
    let scroll = state.scroll;
    assert_eq!(
        (diff_changes::cursor_stack_row(state, editors), scroll),
        (Some(77), 77 - 23 / 2),
    );
}

/// The banded stack on a stoatty of the current protocol under a Thumb
/// Minimum of 5 rows, whose cap of 4 stack rows a band stops the 560 rows
/// from fitting the 138-row strip. The strip scrolls at 4 rows a band
/// beside a Coverage Rail of 112 rows at 5 stack rows each.
fn railed_stack() -> (TestHarness, UnboundedReceiver<Vec<u8>>) {
    let (mut h, rx) = banded_stack();
    h.stoat.stoatty_protocol = PROTOCOL_VERSION;
    h.stoat.settings.editor_minimap_thumb_min_rows = Some(5);
    (h, rx)
}

/// The focused pane's index and its changes view's strip rect.
fn focused_strip(h: &TestHarness) -> (u32, Rect) {
    let ws = h.stoat.active_workspace();
    let strip = ws
        .focused_diff_changes()
        .and_then(|state| state.minimap_rect)
        .expect("the paint reserved a strip");
    (ws.panes.pane(ws.panes.focus()).index, strip)
}

/// The content ids `commands` drop.
fn drops(commands: &[Command]) -> Vec<u32> {
    commands
        .iter()
        .filter_map(|command| match command {
            Command::MinimapDrop(drop) => Some(drop.content_id),
            _ => None,
        })
        .collect()
}

/// A stack that stops fitting its strip declares a Coverage Rail in the
/// strip's last cell on the frame after the rail's pass, though nothing
/// else on the pane moved. The rail holds the 560 stack rows at 5 a row
/// and marks each band of edited lines, the odd rows, in the added lane of
/// their Change Marks. Its thumb covers the 138 rows of 4 stack rows the
/// strip shows.
#[test]
fn a_stack_past_the_cap_declares_a_rail_over_its_rows() {
    let (mut h, mut rx) = banded_stack();
    h.stoat.stoatty_protocol = PROTOCOL_VERSION;
    // The status band takes two rows, so 25 keep the 23-row pane whose
    // 138-row strip the counts below assume.
    h.resize(120, 25);
    frame(&mut h, &mut rx);
    frame(&mut h, &mut rx);
    h.stoat.settings.editor_minimap_thumb_min_rows = Some(5);
    let first = frame(&mut h, &mut rx);
    let second = frame(&mut h, &mut rx);

    let (pane, strip) = focused_strip(&h);
    let content_id = strip_id(&h);
    let mut rail = Vec::new();
    apply_minimap(&mut rail, content_id + 1, &first);
    let rail_view = strip_frames(&first)
        .1
        .into_iter()
        .find(|view| view.0 == rail_strip_id(pane));
    let added = h.stoat.minimap_class_table.edge_class(EdgeClass::Added);

    assert_eq!(
        (
            minimap_declarations(&second),
            rail.len(),
            marked_rows(&rail),
            rail_view
        ),
        (
            vec![
                (pane, strip.x, strip.width - 1, content_id),
                (
                    rail_strip_id(pane),
                    strip.x + strip.width - 1,
                    1,
                    content_id + 1
                ),
            ],
            112,
            (1..112)
                .step_by(2)
                .map(|row| (row, rail_mark(added)))
                .collect(),
            Some((rail_strip_id(pane), 0, 138 * 4 * 256 / 5)),
        ),
        "the strip and the rail declared, the rail's rows, its marks, and \
         its view",
    );
}

/// A press on the rail lands the cursor on the stack row the rail shows
/// under it, and scrolls that row to the middle of the view. Cell 10's
/// middle is rail row 63, whose band of 5 stack rows centers on row 317.
#[test]
fn a_rail_press_lands_on_its_stack_row() {
    let (mut h, mut rx) = railed_stack();
    frame(&mut h, &mut rx);
    let (_, strip) = focused_strip(&h);
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        strip.x + strip.width - 1,
        strip.y + 10,
    ));

    let drag = h.stoat.minimap_drag;
    let Workspace {
        diff_changes_views,
        editors,
        ..
    } = h.stoat.active_workspace_mut();
    let (id, state) = diff_changes_views
        .iter_mut()
        .next()
        .expect("a changes view");
    let scroll = state.scroll;
    assert_eq!(
        (diff_changes::cursor_stack_row(state, editors), scroll, drag),
        (
            Some(317),
            317 - 23 / 2,
            Some(MinimapDrag::DiffChangesRail(id))
        ),
    );
}

/// The rail drops once the strip shows none. Under the default Thumb
/// Minimum a band holds up to 11 stack rows, so the stack fits. Under a
/// Thumb Minimum of 23 the cap is one stack row a row, so the strip holds
/// a line per stack row.
#[test]
fn a_rail_drops_once_the_strip_shows_none() {
    for thumb_min_rows in [2, 23] {
        let (mut h, mut rx) = railed_stack();
        frame(&mut h, &mut rx);
        let held =
            h.stoat.surface.ledger.diff_changes_strips[&h.stoat.active_workspace].held_rail_id();

        h.stoat.settings.editor_minimap_thumb_min_rows = Some(thumb_min_rows);
        let dropped = drops(&frame(&mut h, &mut rx));
        let rail = strip_id(&h) + 1;

        assert_eq!(
            (
                held,
                dropped,
                h.stoat.surface.ledger.diff_changes_strips[&h.stoat.active_workspace]
                    .held_rail_id()
            ),
            (Some(rail), vec![rail], None),
            "under a Thumb Minimum of {thumb_min_rows}",
        );
    }
}

/// Closing the last changes view drops the strip's rail with the strip.
#[test]
fn closing_the_last_changes_view_drops_its_rail() {
    let (mut h, mut rx) = railed_stack();
    frame(&mut h, &mut rx);
    let content_id = strip_id(&h);

    dispatch(&mut h.stoat, &stoat_action::CloseDiffChanges);
    assert_eq!(drops(&frame(&mut h, &mut rx)), [content_id, content_id + 1]);
}

/// The band over a focused changes view shows the stack's rail in its
/// last cell.
#[test]
fn the_band_shows_the_changes_view_rail() {
    let (mut h, mut rx) = railed_stack();
    h.stoat.settings.editor_minimap = Some(MinimapMode::Single);
    frame(&mut h, &mut rx);
    let declared = minimap_declarations(&frame(&mut h, &mut rx));
    let band = h
        .stoat
        .surface
        .single_minimap_rect
        .expect("single mode reserves a band");
    let content_id = strip_id(&h);

    assert_eq!(
        declared,
        [
            (SINGLE_MINIMAP_STRIP_ID, band.x, band.width - 1, content_id),
            (
                rail_strip_id(SINGLE_MINIMAP_STRIP_ID),
                band.x + band.width - 1,
                1,
                content_id + 1
            ),
        ],
    );
}

/// Any range yields the lines the whole walk gives its rows, a range that
/// starts past the first excerpt included, and a range past the last row
/// stops at it.
#[test]
fn a_range_yields_the_lines_of_its_rows() {
    let table = ClassTable::from_theme(&Theme::empty());
    let mut h = files_of(&[
        ("a.txt", "a\nb\nc\nd\n", "a\nB\nc\n"),
        ("b.txt", "x\n", "y\n"),
    ]);
    let (headers, count) = layout(&mut h);
    let first = headers[1];
    let whole = runs(&stack_lines(&mut h, 0..count, Some(&table)));

    let ranges = [first..count, 1..3, 2..first + 2, count - 1..count + 5];
    assert_eq!(
        ranges
            .clone()
            .map(|rows| runs(&stack_lines(&mut h, rows, Some(&table)))),
        ranges.map(|rows| whole[rows.start..rows.end.min(count)].to_vec()),
    );
}

/// Put a token of the first syntax scope over `bytes` of the focused
/// excerpt's buffer, and answer the class it resolves to.
fn token_over(h: &mut TestHarness, bytes: Range<usize>) -> u8 {
    let style = h
        .stoat
        .syntax_styles
        .id_for_highlight(HighlightId(0))
        .expect("the first theme key resolves");
    let interner = h.stoat.syntax_styles.interner.clone();
    let (editor_id, buffer_id) = h.stoat.focused_editor_ids().expect("an excerpt");
    let spans: Arc<[SemanticTokenHighlight]> = {
        let shared = h
            .stoat
            .active_workspace()
            .buffers
            .get(buffer_id)
            .expect("buffer");
        let snap = shared.read().expect("poisoned").snapshot.clone();
        Arc::from(vec![SemanticTokenHighlight {
            range: snap.anchor_at(bytes.start, Bias::Right)..snap.anchor_at(bytes.end, Bias::Left),
            style,
        }])
    };
    h.stoat.active_workspace_mut().editors[editor_id]
        .display_map
        .set_semantic_token_highlights(buffer_id, spans, interner);
    h.stoat.minimap_class_table.class_of(style)
}

/// A row whose buffer row no kept run holds reads as a fold's placeholder,
/// so it takes no mark though its buffer row changed. A hunk that lands
/// under a fold before the stack refolds thus marks nothing there. The
/// removed base row keeps its mark.
#[test]
fn a_row_outside_the_kept_runs_takes_no_mark() {
    let mut h = one_file();
    let table = ClassTable::from_theme(&Theme::empty());
    let snapshot = {
        let ws = h.stoat.active_workspace_mut();
        let (editor_id, _) = ws.focused_editor().expect("an excerpt");
        ws.editors[editor_id].display_map.snapshot()
    };
    let marked = |kept: Option<Range<u32>>| -> Vec<bool> {
        let kept: Vec<Range<u32>> = kept.into_iter().collect();
        row_changes(&snapshot, 0..5, &kept, &table)
            .iter()
            .map(|line| !line.as_slice().is_empty())
            .collect()
    };

    assert_eq!(
        [marked(Some(0..4)), marked(None)],
        [
            vec![false, true, false, true, false],
            vec![false, false, false, true, false],
        ],
    );
}

/// A refined row with more changed spans than a band keeps of one class
/// takes one added mark from its first span's start to its last span's
/// end, so its text keeps its room in the row. The four changed digits
/// start at strip columns 14, 21, 29, and 37.
#[test]
fn a_row_past_three_changed_spans_takes_one_mark() {
    let table = ClassTable::from_theme(&Theme::empty());
    let mut h = files_of(&[(
        "a.txt",
        "alpha 1 beta 2 gamma 3 delta 4 omega\n",
        "alpha 5 beta 6 gamma 7 delta 8 omega\n",
    )]);
    let run = |start_col, len, kind| Run {
        start_col,
        len,
        class: table.edge_class(kind),
        weight: 255,
    };
    let words = [(8, 5), (14, 1), (16, 4), (21, 1), (23, 5), (29, 1), (31, 5)];
    let text = words
        .into_iter()
        .chain([(37, 1), (39, 5)])
        .map(|(start_col, len)| run(start_col, len, EdgeClass::DiffText));

    let lines = runs(&stack_lines(&mut h, 1..2, Some(&table)));
    assert_eq!(
        lines,
        [text
            .chain([run(14, 24, EdgeClass::MarkAdded)])
            .collect::<Vec<_>>()],
    );
}

/// A row draws its text in the diff gray though a token colors its line,
/// under the mark of its change, and a base row spliced in for a removal
/// takes the removed mark.
#[test]
fn a_row_draws_its_text_in_the_diff_grey() {
    let mut h = one_file();
    // B is byte 2 of "a\nB\nc\n".
    let class = token_over(&mut h, 2..3);
    let (_, total) = layout(&mut h);
    let lines = runs(&stack_lines(&mut h, 0..total, None));

    let table = &h.stoat.minimap_class_table;
    let run = |kind| Run {
        start_col: 8,
        len: 1,
        class: table.edge_class(kind),
        weight: 255,
    };
    assert_eq!(
        (class != 0, [lines[2].clone(), lines[4].clone()]),
        (
            true,
            [
                vec![run(EdgeClass::DiffText), run(EdgeClass::MarkAdded)],
                vec![run(EdgeClass::DiffText), run(EdgeClass::MarkRemoved)],
            ]
        ),
    );
}

/// A tab-indented row's text and the mark of its change both start at the
/// column the tab leaves, so the mark lies over the text.
#[test]
fn a_tab_indented_row_marks_its_change_past_the_tab() {
    let mut h = files_of(&[("a.txt", "\tx\n", "\ty\n")]);
    let lines = runs(&stack_lines(&mut h, 1..2, None));

    let table = &h.stoat.minimap_class_table;
    let run = |kind| Run {
        start_col: 12,
        len: 1,
        class: table.edge_class(kind),
        weight: 255,
    };
    assert_eq!(
        lines,
        [vec![run(EdgeClass::DiffText), run(EdgeClass::MarkAdded)]]
    );
}

/// A fold's placeholder row draws the placeholder in the diff gray with no
/// mark and no tokens, though the hidden row under it holds a token.
#[test]
fn a_fold_placeholder_row_takes_no_tokens() {
    let base: String = (1..=20).map(|n| format!("{n}\n")).collect();
    let mut h = files_of(&[("a.txt", &base, &base.replace("\n15\n", "\nFIFTEEN\n"))]);
    token_over(&mut h, 0..1);
    let placeholder = {
        let ws = h.stoat.active_workspace_mut();
        let (editor_id, _) = ws.focused_editor().expect("an excerpt");
        ws.editors[editor_id].display_map.snapshot().display_line(0)
    };

    let lines = runs(&stack_lines(&mut h, 1..2, None));
    let text = summarize_line(&placeholder, &[], RowMark::NONE);
    let table = &h.stoat.minimap_class_table;
    assert_eq!(
        lines,
        [grey_row(text, &LineRuns::default(), table)
            .as_slice()
            .to_vec()]
    );
}

/// `files` staged as changes under a focused changes view, on a stoatty of
/// protocol 13, in a window short enough that the changes view scrolls.
///
/// The changes view covers the first file's editor with no landing, so no
/// held screen row scrolls the first frame off the top of the stack. A file
/// whose base equals its buffer stays clean, so no excerpt shows it. Diff
/// maps stay warm, as in the app, so an edit refolds its excerpt.
fn strip_harness_of(
    files: &[(String, String, String)],
) -> (TestHarness, UnboundedReceiver<Vec<u8>>) {
    let (mut h, rx) = strip_terminal();
    let (changed, clean): (Vec<(&str, &str, &str)>, Vec<_>) = files
        .iter()
        .map(|(path, base, buffer)| (path.as_str(), base.as_str(), buffer.as_str()))
        .partition(|(_, base, buffer)| base != buffer);
    h.stage_review_scenario("/repo", &changed);
    for (path, text, _) in clean {
        h.fake_git().add_repo("/repo").head_file(path, text);
        h.fake_fs()
            .insert_file(Path::new(&format!("/repo/{path}")), text.as_bytes());
    }
    stack_over(&mut h, &files[0].0);
    (h, rx)
}

/// A harness on a stoatty of protocol 13 with warm diff maps, in a window
/// short enough that the changes view scrolls.
fn strip_terminal() -> (TestHarness, UnboundedReceiver<Vec<u8>>) {
    let mut h = TestHarness::with_size(100, 10);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    h.stoat.set_apc_tx(tx);
    h.stoat.stoatty_protocol = 13;
    h.stoat.set_diff_warm_auto(true);
    (h, rx)
}

/// Open /repo/`first` and cover its editor with a changes view, with the
/// excerpts folded.
fn stack_over(h: &mut TestHarness, first: &str) {
    h.open_file(Path::new(&format!("/repo/{first}")));
    h.cover_with_diff_changes(false);
    h.settle_diff_jobs();
}

/// `count` changed one-line files under a focused changes view.
fn strip_harness(count: usize) -> (TestHarness, UnboundedReceiver<Vec<u8>>) {
    let files: Vec<(String, String, String)> = (0..count)
        .map(|i| (format!("f{i:03}.txt"), format!("{i}\n"), format!("{i}!\n")))
        .collect();
    strip_harness_of(&files)
}

/// Paint a frame, emit its scene and its minimap frames, and decode what
/// went out.
fn frame(h: &mut TestHarness, rx: &mut UnboundedReceiver<Vec<u8>>) -> Vec<Command> {
    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    emit::emit_minimap(&mut h.stoat);
    drain_apc(rx)
}

type Splice = (u32, u32, u32, Vec<LineSummary>);

/// The splices and the thumbs among `commands`, each in order.
fn strip_frames(commands: &[Command]) -> (Vec<Splice>, Vec<(u32, u32, u32)>) {
    let mut splices = Vec::new();
    let mut views = Vec::new();
    for command in commands {
        match command {
            Command::MinimapLines(splice) => splices.push((
                splice.content_id,
                splice.start,
                splice.removed,
                splice.lines.clone(),
            )),
            Command::MinimapView(view) => {
                views.push((view.strip_id, view.top_256, view.visible_256))
            },
            _ => {},
        }
    }
    (splices, views)
}

fn strip_id(h: &TestHarness) -> u32 {
    h.stoat.surface.ledger.diff_changes_strips[&h.stoat.active_workspace].content_id()
}

/// The changes view's scroll and its painted rows.
fn view_of(h: &TestHarness) -> (usize, usize) {
    let state = h
        .stoat
        .active_workspace()
        .focused_diff_changes()
        .expect("a focused changes view");
    (state.scroll, state.viewport_rows)
}

/// Each excerpt's header row and the total rows of the focused stack.
fn layout(h: &mut TestHarness) -> (Vec<usize>, usize) {
    let ws = h.stoat.active_workspace_mut();
    let id = ws
        .focused_diff_changes_id()
        .expect("a focused changes view");
    let Workspace {
        diff_changes_views,
        editors,
        ..
    } = ws;
    let state = &mut diff_changes_views[id];
    let total = diff_changes::layout_stack(state, editors);
    (
        state.excerpts.iter().map(|excerpt| excerpt.top).collect(),
        total,
    )
}

/// The stack's `rows` in the wire form the strip sends.
fn wire_lines(h: &mut TestHarness, rows: Range<usize>) -> Vec<LineSummary> {
    stack_lines(h, rows, None)
        .into_iter()
        .map(convert_minimap_runs)
        .collect()
}

/// Replace `range` in the open buffer of `file` with `text`, then let the
/// changes view refold over the diff map that follows.
fn edit_and_refold(h: &mut TestHarness, file: &str, range: Range<usize>, text: &str) {
    edit_buffer(h, file, range, text);
    h.settle_diff_jobs();
}

/// Replace `range` in the open buffer of `file` with `text`, with its diff
/// map left as it was.
fn edit_buffer(h: &mut TestHarness, file: &str, range: Range<usize>, text: &str) {
    let ws = h.stoat.active_workspace();
    let buffer_id = ws
        .buffers
        .id_for_path(Path::new(file))
        .expect("an open buffer");
    ws.buffers
        .get(buffer_id)
        .expect("buffer")
        .write()
        .expect("buffer poisoned")
        .edit(range, text);
}

/// `store` with each of `commands`' strip splices applied, as the terminal
/// applies them.
fn apply(store: &mut Vec<LineSummary>, commands: &[Command]) {
    for (_, start, removed, lines) in strip_frames(commands).0 {
        let start = start as usize;
        store.splice(start..start + removed as usize, lines);
    }
}

/// Pin the strip's time budget to zero, so each frame sends one slice.
///
/// The test scheduler's clock stands still within a frame, so under the
/// default budget one frame sends every slice.
fn one_slice_per_frame(h: &mut TestHarness) {
    let _ = h.stoat.render();
    let ws_id = h.stoat.active_workspace;
    h.stoat
        .surface
        .ledger
        .diff_changes_strips
        .get_mut(&ws_id)
        .expect("the paint makes the strip")
        .budget = Duration::ZERO;
}

/// The first frame fills the strip with every stack row in one splice, and
/// places the thumb over the painted rows on the band.
#[test]
fn the_first_frame_fills_the_strip_and_places_its_thumb() {
    let (mut h, mut rx) = strip_harness(8);
    let frames = strip_frames(&frame(&mut h, &mut rx));
    let (_, rows) = view_of(&h);
    let (_, total) = layout(&mut h);
    assert_eq!(
        frames,
        (
            vec![(strip_id(&h), 0, 0, wire_lines(&mut h, 0..total))],
            vec![(SINGLE_MINIMAP_STRIP_ID, 0, rows as u32 * 256)],
        ),
    );
}

/// A landing near the stack's top pads the stack above its first excerpt,
/// and the strip holds the excerpt's rows alone. The first frame fills the
/// strip from the excerpt's header bar, and the thumb starts on that line,
/// over the excerpt rows the view shows under the pad.
#[test]
fn the_strip_holds_no_line_for_a_lead_pad() {
    let (mut h, mut rx) = lead_padded_stack(1);
    let frames = strip_frames(&frame(&mut h, &mut rx));
    let (lead, content, rows) = {
        let state = h
            .stoat
            .active_workspace()
            .focused_diff_changes()
            .expect("a focused changes view");
        (state.lead_rows, state.content_rows(), state.viewport_rows)
    };
    let (pane, _) = focused_strip(&h);
    assert_eq!(
        (lead > 0, frames),
        (
            true,
            (
                vec![(strip_id(&h), 0, 0, wire_lines(&mut h, content))],
                vec![(pane, 0, (rows - lead) as u32 * 256)],
            ),
        ),
    );
}

/// A strip of bands folds the excerpts' rows alone, so its first band holds
/// the first excerpt's header past the lead pad rows and draws the header
/// bar.
#[test]
fn a_banded_strip_starts_at_the_header_past_a_lead_pad() {
    let (mut h, mut rx) = lead_padded_stack(16);
    let (splices, _) = strip_frames(&frame(&mut h, &mut rx));
    let lead = h
        .stoat
        .active_workspace()
        .focused_diff_changes()
        .map(|state| state.lead_rows);
    let per_row = h.stoat.surface.ledger.diff_changes_strips[&h.stoat.active_workspace]
        .density
        .lines_per_row;
    let first = splices.first().map(|splice| splice.3[0].clone());
    let bar = convert_minimap_runs(header_bar(&h.stoat.minimap_class_table));
    assert_eq!(
        (lead.is_some_and(|lead| lead > 0), per_row > 1, first),
        (true, true, Some(bar)),
    );
}

/// A press on the strip lands on the excerpt row its line shows, past the
/// lead pad rows that hold no line. Cell 0's middle is line 3, the
/// excerpt's fourth row.
#[test]
fn a_press_past_a_lead_pad_lands_on_its_excerpt_row() {
    let (mut h, mut rx) = lead_padded_stack(1);
    frame(&mut h, &mut rx);
    let (_, strip) = focused_strip(&h);
    h.stoat.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        strip.x + 1,
        strip.y,
    ));

    let Workspace {
        diff_changes_views,
        editors,
        ..
    } = h.stoat.active_workspace_mut();
    let state = diff_changes_views
        .values_mut()
        .next()
        .expect("a changes view");
    let lead = state.lead_rows;
    assert_eq!(
        (lead > 0, diff_changes::cursor_stack_row(state, editors)),
        (true, Some(lead + 3)),
    );
}

/// A changes view with the per-pane strip over `count` copies of a 60-line
/// file changed at line 41, landed from line 41 of the first copy at the foot
/// of a 24-row window. The stack holds fewer rows above that line than the
/// editor did, so it pads its top to keep the line's screen row.
fn lead_padded_stack(count: usize) -> (TestHarness, UnboundedReceiver<Vec<u8>>) {
    let (mut h, rx) = strip_terminal();
    h.resize(120, 24);
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    let base: String = (1..=60).map(|n| format!("{n}\n")).collect();
    let working = base.replace("\n41\n", "\nFORTY-ONE\n");
    let names: Vec<String> = (0..count).map(|k| format!("f{k:02}.txt")).collect();
    let files: Vec<(&str, &str, &str)> = names
        .iter()
        .map(|name| (name.as_str(), base.as_str(), working.as_str()))
        .collect();
    h.stage_review_scenario("/repo", &files);
    h.open_file(Path::new("/repo/f00.txt"));
    h.type_keys("4 1 G");
    dispatch(&mut h.stoat, &stoat_action::DiffChanges);
    h.settle();
    (h, rx)
}

/// A scroll moves the thumb alone, and a dial step sends neither lines nor
/// a thumb.
#[test]
fn a_scroll_moves_the_thumb_and_a_dial_step_sends_nothing() {
    let (mut h, mut rx) = strip_harness(8);
    frame(&mut h, &mut rx);

    dispatch(&mut h.stoat, &stoat_action::DiffChangesLast);
    let scrolled = strip_frames(&frame(&mut h, &mut rx));
    let (top, rows) = view_of(&h);
    h.stoat.diff_soften = 1;
    let dialed = strip_frames(&frame(&mut h, &mut rx));
    assert_eq!(
        (top > 0, scrolled, dialed),
        (
            true,
            (
                vec![],
                vec![(SINGLE_MINIMAP_STRIP_ID, top as u32 * 256, rows as u32 * 256)]
            ),
            (vec![], vec![]),
        ),
    );
}

/// A refold that grows one excerpt resends that excerpt's rows alone. The
/// excerpts below it only moved, so they send nothing.
#[test]
fn a_refold_resends_its_excerpts_rows_alone() {
    let (mut h, mut rx) = strip_harness(8);
    frame(&mut h, &mut rx);
    let (tops, held) = layout(&mut h);

    edit_and_refold(&mut h, "/repo/f000.txt", 0..0, "x\ny\nz\n");
    let (splices, _) = strip_frames(&frame(&mut h, &mut rx));
    let (grown, total) = layout(&mut h);
    assert_eq!(
        (total, splices),
        (
            held + 3,
            vec![(
                strip_id(&h),
                0,
                tops[1] as u32,
                wire_lines(&mut h, 0..grown[1])
            )]
        ),
    );
}

/// An edit that keeps an excerpt's layout resends the line of the row it
/// touched alone. The diff landing after it keeps its hunk's rows but
/// widens the hunk's changed span, so it resends that row once more, with
/// the Change Mark over the whole edit.
#[test]
fn an_edit_that_keeps_the_layout_resends_its_row_alone() {
    let (mut h, mut rx) = strip_harness(8);
    frame(&mut h, &mut rx);

    edit_buffer(&mut h, "/repo/f000.txt", 1..2, "!!!!");
    let edited: Vec<(u32, u32, u32)> = strip_frames(&frame(&mut h, &mut rx))
        .0
        .into_iter()
        .map(|(id, start, removed, _)| (id, start, removed))
        .collect();
    h.settle_diff_jobs();
    let landed = strip_frames(&frame(&mut h, &mut rx)).0;
    let id = strip_id(&h);
    assert_eq!(
        (edited, landed),
        (vec![(id, 1, 1)], vec![(id, 1, 1, wire_lines(&mut h, 1..2))]),
    );
}

/// A parse resends no row, since every row draws its text in one gray and
/// reads no syntax token. An edit resends its row alone, whether its parse
/// lands before the edit's frame or after it, and the terminal's lines
/// match the stack's. The hunk has no fold above it, so the header and its
/// Scope row take lines 0 and 1, and the edited row is line 3.
#[test]
fn a_parse_resends_no_row() {
    let base = "fn a() {}\nfn b() {}\nfn c() {}\n";
    let text = base.replace("b()", "b2()");
    let at = text.find("b2").expect("the hunk") + 1;
    let (mut h, mut rx) = strip_harness_of(&[("a.rs".to_string(), base.to_string(), text)]);
    let mut store = Vec::new();
    apply(&mut store, &frame(&mut h, &mut rx));
    let parse = |h: &mut TestHarness| {
        for _ in 0..2 {
            h.stoat.drive_background();
            h.settle();
        }
    };
    let mut spans = Vec::new();
    let mut take = |h: &mut TestHarness, rx: &mut UnboundedReceiver<Vec<u8>>| {
        let commands = frame(h, rx);
        apply(&mut store, &commands);
        spans.push(
            strip_frames(&commands)
                .0
                .into_iter()
                .map(|(_, start, removed, lines)| (start, removed, lines.len()))
                .collect::<Vec<_>>(),
        );
    };

    edit_buffer(&mut h, "/repo/a.rs", at..at + 1, "3");
    parse(&mut h);
    take(&mut h, &mut rx);
    edit_buffer(&mut h, "/repo/a.rs", at..at + 1, "4");
    take(&mut h, &mut rx);
    parse(&mut h);
    take(&mut h, &mut rx);

    let (_, total) = layout(&mut h);
    assert_eq!(
        (spans, store),
        (
            vec![vec![(3, 1, 1)], vec![(3, 1, 1)], vec![]],
            wire_lines(&mut h, 0..total)
        ),
    );
}

/// A frame that resends one excerpt's touched rows and grows the excerpt
/// above it leaves the terminal's lines equal to the stack's, with the
/// touched rows sent alone.
#[test]
fn touched_rows_below_a_grown_excerpt_land_on_their_lines() {
    let files: Vec<(String, String, String)> = [
        ("a.txt", "a\nb\n", "a\nB\n"),
        ("b.txt", "c\nd\ne\n", "c\nD\ne\n"),
    ]
    .map(|(path, base, buffer)| (path.to_string(), base.to_string(), buffer.to_string()))
    .into();
    let (mut h, mut rx) = strip_harness_of(&files);
    let mut store = Vec::new();
    apply(&mut store, &frame(&mut h, &mut rx));
    let (tops, _) = layout(&mut h);

    // "c\nD\ne\n" holds "D\ne" at bytes 2 to 5, the last two rows.
    edit_buffer(&mut h, "/repo/b.txt", 2..5, "DD\nEE");
    edit_buffer(&mut h, "/repo/a.txt", 0..0, "z\n");
    let commands = frame(&mut h, &mut rx);
    apply(&mut store, &commands);
    let (grown, total) = layout(&mut h);
    let spans: Vec<(u32, u32, usize)> = strip_frames(&commands)
        .0
        .into_iter()
        .map(|(_, start, removed, lines)| (start, removed, lines.len()))
        .collect();
    assert_eq!(
        (spans, store),
        (
            vec![(tops[1] as u32 + 2, 2, 2), (0, tops[1] as u32, grown[1])],
            wire_lines(&mut h, 0..total),
        ),
    );
}

/// An edit while a long excerpt fills resends the touched rows the
/// terminal holds, and the fill sends the rows past them as they stand.
///
/// Until the diff lands, a row's Change Marks follow the spans of the
/// stale diff as the edits drift them, which a later edit moves on rows it
/// left alone. So the rows' text matches as the edits stand, and their
/// marks match once the diff lands, which refills the excerpt a slice per
/// frame.
#[test]
fn an_edit_during_a_fill_resends_only_the_rows_held() {
    let lines = SYNC_SLICE as usize + 40;
    let base: String = (0..lines).map(|n| format!("{n}\n")).collect();
    let buffer: String = (0..lines).map(|n| format!("{n}!\n")).collect();
    let (mut h, mut rx) = strip_harness_of(&[("long.txt".to_string(), base, buffer.clone())]);
    one_slice_per_frame(&mut h);
    let mut store = Vec::new();
    apply(&mut store, &frame(&mut h, &mut rx));

    let past_held = buffer.find("\n530!").expect("row 530") + 1;
    edit_buffer(&mut h, "/repo/long.txt", past_held..past_held, "x");
    let commands = frame(&mut h, &mut rx);
    apply(&mut store, &commands);
    // "0!\n1!\n2!\n3!\n4!\n5!" puts the 5 of row 5 at byte 15.
    edit_buffer(&mut h, "/repo/long.txt", 15..15, "y");
    let held = frame(&mut h, &mut rx);
    apply(&mut store, &held);

    let (_, total) = layout(&mut h);
    let spans = |commands: &[Command]| {
        strip_frames(commands)
            .0
            .into_iter()
            .map(|(_, start, removed, lines)| (start, removed, lines.len() as u32))
            .collect::<Vec<_>>()
    };
    let text_class = h.stoat.minimap_class_table.edge_class(EdgeClass::DiffText);
    let text = |lines: &[LineSummary]| -> Vec<Vec<(u8, u8)>> {
        lines
            .iter()
            .map(|line| {
                line.iter()
                    .filter(|run| run.class == text_class)
                    .map(|run| (run.start_col, run.len))
                    .collect()
            })
            .collect()
    };
    let fill = (spans(&commands), spans(&held), text(&store));
    let standing = text(&wire_lines(&mut h, 0..total));
    h.settle_diff_jobs();
    for _ in 0..3 {
        apply(&mut store, &frame(&mut h, &mut rx));
    }
    assert_eq!(
        (fill, store),
        (
            (
                vec![(SYNC_SLICE, 0, total as u32 - SYNC_SLICE)],
                vec![(6, 1, 1)],
                standing,
            ),
            wire_lines(&mut h, 0..total),
        ),
    );
}

/// A base switch that moves no text resends the rows of the hunks it
/// changed alone. Under the index only C is unstaged, and under HEAD one
/// hunk marks B and C, so the rows of B and C go out.
#[test]
fn a_base_switch_resends_the_rows_of_the_hunks_it_changed() {
    let (mut h, mut rx) = strip_terminal();
    h.stage_index_scenario("/repo", &[("e.txt", "a\nb\nc\n", "a\nB\nc\n", "a\nB\nC\n")]);
    h.stoat
        .active_workspace_mut()
        .set_worktree_base(WorktreeBase::Index);
    stack_over(&mut h, "e.txt");
    frame(&mut h, &mut rx);

    h.stoat
        .active_workspace_mut()
        .set_worktree_base(WorktreeBase::Head);
    h.settle_diff_jobs();
    let (splices, _) = strip_frames(&frame(&mut h, &mut rx));
    assert_eq!(splices, [(strip_id(&h), 2, 2, wire_lines(&mut h, 2..4))]);
}

/// A hunk that lands inside the rows an excerpt already shows resends its
/// row alone when it lands with its edit, and so does its revert, on its
/// edit's frame and on the landing that takes the mark away.
#[test]
fn a_hunk_inside_the_shown_rows_resends_its_row_alone() {
    let base: String = (0..12).map(|n| format!("{n}\n")).collect();
    let buffer = base
        .replace("\n3\n", "\nTHREE\n")
        .replace("\n8\n", "\nEIGHT\n");
    let at = buffer.find("\n5\n").expect("row 5") + 1;
    let (mut h, mut rx) = strip_harness_of(&[("a.txt".to_string(), base, buffer)]);
    let mut store = Vec::new();
    apply(&mut store, &frame(&mut h, &mut rx));
    let mut spans = Vec::new();
    let mut take = |h: &mut TestHarness, rx: &mut UnboundedReceiver<Vec<u8>>| {
        let commands = frame(h, rx);
        apply(&mut store, &commands);
        spans.push(
            strip_frames(&commands)
                .0
                .into_iter()
                .map(|(_, start, removed, lines)| (start, removed, lines.len()))
                .collect::<Vec<_>>(),
        );
    };

    // Row 5 lies between the hunks on rows 3 and 8, whose runs already
    // show rows 0 to 11, so neither the hunk nor its revert toggles a fold.
    edit_buffer(&mut h, "/repo/a.txt", at..at + 1, "FIVE");
    h.settle_diff_jobs();
    take(&mut h, &mut rx);
    edit_buffer(&mut h, "/repo/a.txt", at..at + 4, "5");
    take(&mut h, &mut rx);
    h.settle_diff_jobs();
    take(&mut h, &mut rx);

    let (_, total) = layout(&mut h);
    assert_eq!(
        (spans, store),
        (vec![vec![(6, 1, 1)]; 3], wire_lines(&mut h, 0..total)),
    );
}

/// A base switch that changes the text of a removed base line resends
/// that line's row alone. The index removed X before c, and HEAD removed
/// b there.
#[test]
fn a_base_switch_that_changes_a_removed_line_resends_its_row() {
    let (mut h, mut rx) = strip_terminal();
    h.stage_index_scenario(
        "/repo",
        &[("d.txt", "a\nb\nc\nd\n", "a\nX\nc\nd\n", "a\nc\nd\n")],
    );
    h.stoat
        .active_workspace_mut()
        .set_worktree_base(WorktreeBase::Index);
    stack_over(&mut h, "d.txt");
    let mut store = Vec::new();
    apply(&mut store, &frame(&mut h, &mut rx));

    h.stoat
        .active_workspace_mut()
        .set_worktree_base(WorktreeBase::Head);
    h.settle_diff_jobs();
    let commands = frame(&mut h, &mut rx);
    apply(&mut store, &commands);
    let (_, total) = layout(&mut h);
    assert_eq!(
        (strip_frames(&commands).0, store),
        (
            vec![(strip_id(&h), 2, 1, wire_lines(&mut h, 2..3))],
            wire_lines(&mut h, 0..total),
        ),
    );
}

/// A stack past one slice fills over several frames, and the frames
/// between keep the build pending.
#[test]
fn a_long_stack_fills_a_slice_per_frame() {
    let lines = SYNC_SLICE as usize + 40;
    let base: String = (0..lines).map(|n| format!("{n}\n")).collect();
    let buffer: String = (0..lines).map(|n| format!("{n}!\n")).collect();
    let (mut h, mut rx) = strip_harness_of(&[("long.txt".to_string(), base, buffer)]);
    one_slice_per_frame(&mut h);

    // The paint fits each excerpt to the pane, which settles its rows.
    let first = strip_frames(&frame(&mut h, &mut rx)).0;
    let (_, total) = layout(&mut h);
    let pending = h.stoat.minimap_build_pending;
    let second = strip_frames(&frame(&mut h, &mut rx)).0;
    let spans = |splices: &[Splice]| {
        splices
            .iter()
            .map(|(_, start, removed, lines)| (*start, *removed, lines.len() as u32))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        (
            spans(&first),
            pending,
            spans(&second),
            h.stoat.minimap_build_pending
        ),
        (
            vec![(0, 0, SYNC_SLICE)],
            true,
            vec![(SYNC_SLICE, 0, total as u32 - SYNC_SLICE)],
            false,
        ),
    );
}

/// The strip goes when the workspace's last changes view closes.
#[test]
fn closing_the_last_changes_view_drops_the_strip() {
    let (mut h, mut rx) = strip_harness(8);
    frame(&mut h, &mut rx);
    let content_id = strip_id(&h);

    dispatch(&mut h.stoat, &stoat_action::CloseDiffChanges);
    let drops: Vec<u32> = frame(&mut h, &mut rx)
        .iter()
        .filter_map(|command| match command {
            Command::MinimapDrop(drop) => Some(drop.content_id),
            _ => None,
        })
        .collect();
    assert_eq!(
        (
            drops,
            h.stoat
                .surface
                .ledger
                .diff_changes_strips
                .contains_key(&h.stoat.active_workspace)
        ),
        (vec![content_id], false),
    );
}

/// The strip lives across a flip to the per-file diff and back, so the
/// flip back sends no line of a stack that did not move. The per-file
/// diff's own strip goes with the flip back. A close after it drops the
/// strip, since no changes view and no parked stack remain.
#[test]
fn the_strip_lives_across_a_flip_until_a_close() {
    let (mut h, mut rx) = strip_harness(8);
    frame(&mut h, &mut rx);
    let content_id = strip_id(&h);
    let mut press = |h: &mut TestHarness, key: &str| {
        h.type_keys(key);
        h.settle();
        let commands = frame(h, &mut rx);
        let splices: Vec<Splice> = strip_frames(&commands)
            .0
            .into_iter()
            .filter(|splice| splice.0 == content_id)
            .collect();
        let drops: Vec<u32> = commands
            .iter()
            .filter_map(|command| match command {
                Command::MinimapDrop(drop) => Some(drop.content_id),
                _ => None,
            })
            .collect();
        let held = h
            .stoat
            .surface
            .ledger
            .diff_changes_strips
            .get(&h.stoat.active_workspace)
            .map(|strip| strip.content_id());
        (held, splices, drops)
    };

    let flipped = press(&mut h, "Ctrl-t");
    let diff_strips: Vec<u32> = h
        .stoat
        .surface
        .ledger
        .diff_view_strips
        .values()
        .map(|strip| strip.content_id())
        .collect();
    let back = press(&mut h, "Ctrl-t");
    let closed = press(&mut h, "q");
    assert_eq!(
        (diff_strips.len(), [flipped, back, closed]),
        (
            1,
            [
                (Some(content_id), vec![], vec![]),
                (Some(content_id), vec![], diff_strips.clone()),
                (None, vec![], vec![content_id]),
            ]
        ),
    );
}

/// An edit and its parse while the stack is parked resend the edited row
/// alone on the flip back, since the strip counts the parse's rows for a
/// parked excerpt as for a live one. The header and the Scope row of the
/// hunk take lines 0 and 1, so the edited row is line 3.
#[test]
fn an_edit_during_a_park_resends_its_row_alone_on_the_flip_back() {
    let base = "fn a() {}\nfn b() {}\nfn c() {}\n";
    let text = base.replace("b()", "b2()");
    let at = text.find("b2").expect("the hunk") + 1;
    let (mut h, mut rx) = strip_harness_of(&[("a.rs".to_string(), base.to_string(), text)]);
    frame(&mut h, &mut rx);

    h.type_keys("Ctrl-t");
    h.settle();
    frame(&mut h, &mut rx);
    edit_buffer(&mut h, "/repo/a.rs", at..at + 1, "3");
    for _ in 0..2 {
        h.stoat.drive_background();
        h.settle();
    }

    h.type_keys("Ctrl-t");
    h.settle();
    let (splices, _) = strip_frames(&frame(&mut h, &mut rx));
    assert_eq!(
        splices,
        vec![(strip_id(&h), 3, 1, wire_lines(&mut h, 3..4))]
    );
}

/// In per-pane mode a changes view places its thumb on its own strip, where
/// the paint reserved one.
#[test]
fn a_per_pane_changes_view_places_its_thumb_on_its_own_strip() {
    let (mut h, mut rx) = strip_harness(8);
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    h.resize(120, 10);
    let (_, views) = strip_frames(&frame(&mut h, &mut rx));
    let ws = h.stoat.active_workspace();
    let index = ws.panes.pane(ws.panes.focus()).index;
    let (_, rows) = view_of(&h);
    assert_eq!(views, [(index, 0, rows as u32 * 256)]);
}

/// In single mode the band keeps tracking a changes view while a dock
/// holds focus, so the view keeps its thumb there.
#[test]
fn a_changes_view_keeps_its_thumb_while_a_dock_holds_focus() {
    let thumbs = |docked: bool| {
        let (mut h, mut rx) = strip_harness(8);
        if docked {
            let ws = h.stoat.active_workspace_mut();
            let dock = ws.docks.insert(DockPanel {
                view: View::Label("dock".into()),
                side: DockSide::Right,
                visibility: DockVisibility::Hidden,
                default_width: 30,
                window: MAIN_WINDOW_NAME.to_owned(),
                area: Default::default(),
            });
            ws.focus = FocusTarget::Dock(dock);
        }
        strip_frames(&frame(&mut h, &mut rx)).1
    };

    let undocked = thumbs(false);
    assert_ne!(undocked, [], "the changes view places a thumb on the band");
    assert_eq!(thumbs(true), undocked);
}

/// Turning syntax colors off sends no line, since the strip draws its text
/// in the diff gray either way.
#[test]
fn a_syntax_switch_sends_no_line() {
    let (mut h, mut rx) = strip_harness(8);
    frame(&mut h, &mut rx);

    h.stoat.syntax_highlight = false;
    let (splices, _) = strip_frames(&frame(&mut h, &mut rx));
    assert_eq!(splices, []);
}

/// A class table that gives other scopes a class sends every line again,
/// since the held lines carry the classes of the old one.
#[test]
fn a_class_table_change_sends_the_lines_again() {
    let (mut h, mut rx) = strip_harness(8);
    frame(&mut h, &mut rx);
    let (_, held) = layout(&mut h);

    h.stoat.minimap_class_table = ClassTable::from_theme(&Theme::empty());
    let (splices, _) = strip_frames(&frame(&mut h, &mut rx));
    assert_eq!(
        splices,
        [(strip_id(&h), 0, held as u32, wire_lines(&mut h, 0..held))]
    );
}

/// A parse that moves with no fold of its own resends nothing, since the
/// excerpt's rows read no syntax token.
#[test]
fn a_moved_parse_resends_nothing() {
    // The harness opens the first file, which parses it, and the stack
    // lists b.rs between a.rs and c.rs by path.
    let files: Vec<(String, String, String)> = ["b", "a", "c"]
        .map(|name| {
            (
                format!("{name}.rs"),
                format!("fn {name}() {{}}\n"),
                format!("fn {name}2() {{}}\n"),
            )
        })
        .into();
    let (mut h, mut rx) = strip_harness_of(&files);
    frame(&mut h, &mut rx);
    let buffer_id = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(Path::new("/repo/b.rs"))
        .expect("the stack opens b.rs");
    let parsed = h
        .stoat
        .active_workspace()
        .buffers
        .syntax_version(buffer_id)
        .is_some();

    h.stoat
        .active_workspace_mut()
        .buffers
        .clear_syntax(buffer_id);
    let (splices, _) = strip_frames(&frame(&mut h, &mut rx));
    assert_eq!((parsed, splices), (true, vec![]));
}

/// A diff landing in an open buffer that no excerpt shows moves the
/// workspace stamp but no excerpt, so the strip sends nothing.
#[test]
fn a_diff_landing_outside_the_stack_sends_nothing() {
    let files: Vec<(String, String, String)> =
        [("clean.txt", "c\n", "c\n"), ("a.txt", "a\n", "a!\n")]
            .map(|(path, base, buffer)| (path.to_string(), base.to_string(), buffer.to_string()))
            .into();
    let (mut h, mut rx) = strip_harness_of(&files);
    frame(&mut h, &mut rx);
    let before = StackStamp::read(h.stoat.active_workspace());

    let path = Path::new("/repo/clean.txt");
    let ws = h.stoat.active_workspace_mut();
    let clean = ws.buffers.id_for_path(path).expect("clean.txt is open");
    ws.invalidate_diff(clean, path);
    h.settle_diff_jobs();
    h.settle();
    let (splices, _) = strip_frames(&frame(&mut h, &mut rx));
    assert_eq!(
        (
            StackStamp::read(h.stoat.active_workspace()) != before,
            splices
        ),
        (true, vec![]),
    );
}

/// LSP tokens that arrive with no fold of their own resend nothing, since
/// the excerpt's rows read no token.
#[test]
fn arrived_lsp_tokens_resend_nothing() {
    let (mut h, mut rx) = strip_harness(8);
    frame(&mut h, &mut rx);
    let (_, buffer_id) = h.stoat.focused_editor_ids().expect("an excerpt");
    let token_version = |h: &TestHarness| {
        h.stoat
            .active_workspace()
            .buffers
            .lsp_token_version(buffer_id)
    };
    let before = token_version(&h);

    let interner = h.stoat.syntax_styles.interner.clone();
    let channel = BufferSemanticTokens::new(Arc::from(Vec::new()), interner, |_| 0);
    h.stoat.active_workspace_mut().buffers.store_lsp_tokens(
        buffer_id,
        RetainedLspTokens {
            version: 0,
            channel,
            out_of_date: false,
        },
    );
    let (splices, _) = strip_frames(&frame(&mut h, &mut rx));
    assert_eq!((token_version(&h) != before, splices), (true, vec![]));
}

/// A layout replaced before its fill ends removes only the lines the
/// terminal holds, and the slices after its first remove none.
#[test]
fn a_replacement_mid_fill_removes_the_lines_sent() {
    let lines = SYNC_SLICE as usize + 40;
    let base: String = (0..lines).map(|n| format!("{n}\n")).collect();
    let buffer: String = (0..lines).map(|n| format!("{n}!\n")).collect();
    let (mut h, mut rx) = strip_harness_of(&[("long.txt".to_string(), base, buffer)]);
    one_slice_per_frame(&mut h);
    frame(&mut h, &mut rx);

    edit_and_refold(&mut h, "/repo/long.txt", 0..0, "x\n");
    let spans: Vec<(u32, u32)> = (0..2)
        .flat_map(|_| strip_frames(&frame(&mut h, &mut rx)).0)
        .map(|(_, start, removed, _)| (start, removed))
        .collect();
    assert_eq!(spans, [(0, SYNC_SLICE), (SYNC_SLICE, 0)]);
}

/// A stack whose last file leaves the list empties the strip in one
/// splice.
#[test]
fn a_stack_with_no_excerpt_empties_the_strip() {
    let (mut h, mut rx) = strip_harness(1);
    h.stoat.set_diff_warm_auto(true);
    frame(&mut h, &mut rx);
    let (_, held) = layout(&mut h);

    // A commit of the change empties the tally, and the open buffer's map
    // holds no hunk against the new HEAD, so the file leaves the list.
    h.fake_git()
        .add_repo(PathBuf::from("/repo"))
        .clear_changes()
        .head_file("f000.txt", "0!\n");
    h.stoat.active_workspace_mut().invalidate_all_diffs();
    h.settle_diff_jobs();
    let (splices, _) = strip_frames(&frame(&mut h, &mut rx));
    assert_eq!(splices, [(strip_id(&h), 0, held as u32, vec![])]);
}
