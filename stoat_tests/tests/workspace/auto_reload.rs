use std::{
    collections::HashSet,
    mem,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};
use stoat::{
    EventLoop,
    action_handlers::{
        dispatch,
        file::{drain_followed_change, follow_change_now},
        workspace::switch_active_workspace,
    },
    app,
    app::{UpdateEffect, focused_editor_mut},
    auto_reload::{
        collapse_to_offset, editor_cursor_row, ensure_auto_reload_poll, open_log_buffer, open_logs,
        pump_auto_reload, pump_auto_reload_install, reload_all, reload_clean_buffers,
        reload_focused, set_auto_reload_config, set_buffer_auto_reload, stat_and_read_buffer,
        toggle_follow_changes, toggle_follow_reload, toggle_live_reload,
    },
    buffer::BufferId,
    buffer_lifecycle,
    buffer_registry::AutoReloadMode,
    debounce,
    debounce::FS_WATCH_DEBOUNCE,
    diff_map::DiffMap,
    editor_state::{EditorState, ScrollGlide},
    editor_view,
    host::{FsEventKind, FsHost},
    pane::View,
    test_harness,
    test_harness::{LARGE_TEXT_ROWS, TestHarness, editor, large_text},
    workspace::WorkspaceId,
};
use stoat_action::{
    Action, CloseConflict, Conflict, ConflictPickOurs, DiffChanges, LiveReload, MoveDown, NewTab,
    OpenFile, PrevTab, Undo,
};
use stoat_language::structural_diff;

/// Latin-1 bytes, which are not valid UTF-8.
const NOT_UTF8: &[u8] = b"caf\xe9 au lait\n";

/// Reload flashes by buffer, each span as its `(start, end)` offsets.
type Flashes = Vec<(BufferId, Vec<(usize, usize)>)>;

/// mtime baseline the save guard checks against.
fn open_edited(h: &mut TestHarness, root: &Path, name: &str, seed: &[u8]) -> PathBuf {
    let path = root.join(name);
    h.fake_fs().insert_file(&path, seed);
    h.stoat.active_workspace_mut().git_root = root.to_path_buf();
    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();
    let buffer_id = focused_editor_mut(&mut h.stoat).expect("editor").buffer_id;
    let buffer = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer");
    buffer.write().expect("poisoned").edit(0..0, "edited ");
    path
}

#[test]
fn auto_reload_reports_undecodable_content_once_per_change() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/auto-reload-latin1");
    let (path, id) = open_auto_reload(&mut h, &root, "log.txt", b"line1\n");

    h.fake_fs().insert_file(&path, NOT_UTF8);
    pump_poll(&mut h);

    assert_eq!(h.buffer_text(id), "line1\n", "the buffer keeps what it had");
    let message = h.stoat.pending_message.as_deref().unwrap_or("");
    assert!(
        message.contains("log.txt") && message.contains("utf-8"),
        "following must say why it stopped, got {message:?}"
    );

    // Polling twice a second, a version that cannot be decoded must not be
    // re-read and re-reported until the file changes again.
    h.stoat.pending_message = None;
    pump_poll(&mut h);
    assert_eq!(
        h.stoat.pending_message, None,
        "the same undecodable version must not report again"
    );
}

/// A gzip file reloads as the text it holds, as it opened, and the
/// registry records the file's new length on disk.
#[test]
fn auto_reload_decompresses_a_gzip_file() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/auto-reload-gzip");
    let seed = test_harness::gzip(b"line1\n");
    let (path, id) = open_auto_reload(&mut h, &root, "log.txt.gz", &seed);

    let gz = test_harness::gzip(b"line1\nline2\n");
    h.fake_fs().insert_file(&path, &gz);
    pump_poll(&mut h);

    assert_eq!(
        (
            h.buffer_text(id),
            h.stoat.pending_message.clone(),
            h.stoat.active_workspace().buffers.disk_len(id),
        ),
        ("line1\nline2\n".to_string(), None, Some(gz.len() as u64))
    );
}

/// A poll records the file's length with its mtime whatever the read finds,
/// for a version the buffer rejects and for one whose text the buffer
/// already holds.
#[test]
fn a_poll_records_the_length_of_a_rejected_or_matching_file() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/auto-reload-len");
    let (path, id) = open_auto_reload(&mut h, &root, "log.txt", b"one\ntwo\n");
    let disk_len = |h: &TestHarness| h.stoat.active_workspace().buffers.disk_len(id);

    h.fake_fs().insert_file(&path, NOT_UTF8);
    pump_poll(&mut h);
    let rejected = disk_len(&h);

    let crlf = b"one\r\ntwo\r\n";
    h.fake_fs().insert_file(&path, crlf);
    pump_poll(&mut h);

    assert_eq!(
        (rejected, disk_len(&h), h.buffer_text(id)),
        (
            Some(NOT_UTF8.len() as u64),
            Some(crlf.len() as u64),
            "one\ntwo\n".to_string()
        )
    );
}

/// Open `name` (seeded with `seed`) under `root`, flag it auto-reload, and
/// arm the poll. Returns the absolute path and buffer id.
fn open_auto_reload(
    h: &mut TestHarness,
    root: &Path,
    name: &str,
    seed: &[u8],
) -> (PathBuf, BufferId) {
    let path = root.join(name);
    h.fake_fs().insert_file(&path, seed);
    h.stoat.active_workspace_mut().git_root = root.to_path_buf();
    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();
    // A `.gz` name reads on the pool, and the run loop is what installs it.
    buffer_lifecycle::install_pending_opens(&mut h.stoat);
    let id = focused_editor_mut(&mut h.stoat).expect("editor").buffer_id;
    h.stoat
        .active_workspace_mut()
        .buffers
        .set_auto_reload(id, AutoReloadMode::Tail);
    ensure_auto_reload_poll(&mut h.stoat);
    (path, id)
}

fn focused_cursor_row(h: &mut TestHarness) -> u32 {
    editor_cursor_row(focused_editor_mut(&mut h.stoat).expect("editor"))
}

/// Drive one poll pass, standing in for the tick the timer sends in
/// production, and report whether the reader sees anything move.
///
/// The tick only stats and spawns. What the run loop paints for is the
/// install, which reaches the reads once the pool has run them, so the
/// settle between the two is the same wait production makes.
fn pump_poll(h: &mut TestHarness) -> bool {
    pump_auto_reload(&mut h.stoat);
    // Not a settle, which drives the install itself and leaves nothing for
    // the call below to report. The reads finish on the pool and the
    // install is what the run loop paints for.
    h.run_until_parked();
    pump_auto_reload_install(&mut h.stoat)
}

/// The run loop paints a poll tick only when the pump reports one, so a
/// buffer following an idle file has to cost no frames.
#[test]
fn only_the_poll_that_reloads_asks_for_a_repaint() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/auto-reload-quiet");
    let (path, id) = open_auto_reload(&mut h, &root, "log.txt", b"line1\n");

    assert!(!pump_poll(&mut h), "an unchanged file asks for no repaint");

    h.fake_fs().insert_file(&path, b"line1\nline2\n");

    assert!(pump_poll(&mut h), "the reload asks for a repaint");
    assert_eq!(h.buffer_text(id), "line1\nline2\n");
    assert!(
        !pump_poll(&mut h),
        "the poll after the reload lands asks for no repaint",
    );
}

#[test]
fn pump_auto_reload_appends_and_keeps_the_buffer_clean() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/auto-reload-append");
    let (path, id) = open_auto_reload(&mut h, &root, "log.txt", b"line1\n");

    h.fake_fs().insert_file(&path, b"line1\nline2\n");
    pump_poll(&mut h);

    assert_eq!(h.buffer_text(id), "line1\nline2\n");
    assert!(
        !editor::focused_dirty(&h.stoat),
        "a reloaded buffer stays clean"
    );
}

/// Buffer ids and fresh versions repeat across workspaces, so each read
/// lands in the workspace that started it, and a read still out for one
/// workspace does not hold back the other's.
#[test]
fn a_reload_lands_in_the_workspace_that_started_it() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/auto-reload-owner");
    let (path, id) = open_auto_reload(&mut h, &root, "log.txt", b"line1\n");
    let launch = h.stoat.active_workspace;
    let other = h.create_workspace();
    h.set_active_workspace(other);
    let (other_path, other_id) = open_auto_reload(&mut h, &root, "other.txt", b"other\n");
    assert_eq!(other_id, id, "each workspace numbers its first file alike");

    h.set_active_workspace(launch);
    h.fake_fs().insert_file(&path, b"line1\nline2\n");
    pump_auto_reload(&mut h.stoat);
    h.set_active_workspace(other);
    h.fake_fs().insert_file(&other_path, b"other\nmore\n");
    pump_auto_reload(&mut h.stoat);
    h.run_until_parked();
    pump_auto_reload_install(&mut h.stoat);

    let texts = [launch, other].map(|ws| {
        h.set_active_workspace(ws);
        h.buffer_text(id)
    });
    assert_eq!(texts, ["line1\nline2\n", "other\nmore\n"]);
}

/// A poll made while another workspace is on screen keeps the follow
/// armed, so the followed file reloads on return.
#[test]
fn following_survives_a_workspace_round_trip() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/auto-reload-round-trip");
    let (path, id) = open_auto_reload(&mut h, &root, "log.txt", b"line1\n");
    let launch = h.stoat.active_workspace;
    let other = h.create_workspace();

    h.set_active_workspace(other);
    pump_poll(&mut h);
    h.set_active_workspace(launch);
    h.fake_fs().insert_file(&path, b"line1\nline2\n");
    pump_poll(&mut h);

    assert_eq!(
        (h.stoat.auto_reload_poll.is_some(), h.buffer_text(id)),
        (true, "line1\nline2\n".to_owned()),
        "the follow outlives a poll spent in another workspace",
    );
}

/// A followed write that lands in a background workspace leaves its panes
/// as they were, since nobody looks at them.
#[test]
fn a_background_follow_leaves_the_panes_alone() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/auto-reload-background-follow");
    let (path, id) = open_auto_reload(&mut h, &root, "log.txt", b"line1\n");
    h.stoat
        .active_workspace_mut()
        .buffers
        .set_auto_reload(id, AutoReloadMode::Follow);
    h.stoat.follow_changes = true;
    let (_, shown) = open_auto_reload(&mut h, &root, "shown.txt", b"shown\n");
    let launch = h.stoat.active_workspace;

    h.fake_fs().insert_file(&path, b"line1\nline2\n");
    pump_auto_reload(&mut h.stoat);
    h.run_until_parked();
    let other = h.create_workspace();
    h.set_active_workspace(other);
    pump_auto_reload_install(&mut h.stoat);
    h.set_active_workspace(launch);

    assert_eq!(
        (
            focused_editor_mut(&mut h.stoat).expect("editor").buffer_id,
            h.buffer_text(id),
        ),
        (shown, "line1\nline2\n".to_owned()),
        "the read edits the followed buffer and leaves the pane on its file",
    );
}

#[test]
fn pump_auto_reload_normalizes_before_the_prefix_diff() {
    // The re-read is compared against the buffer to find the common prefix.
    // Carriage returns still in the disk text diverge on the first line, so
    // an ordinary append would be read as a whole-file rewrite, and the
    // buffer would take the carriage returns as content.
    let mut h = TestHarness::default();
    let root = PathBuf::from("/auto-reload-crlf");
    let (path, id) = open_auto_reload(&mut h, &root, "log.txt", b"line1\r\n");

    h.fake_fs().insert_file(&path, b"line1\r\nline2\r\n");
    pump_poll(&mut h);

    assert_eq!(h.buffer_text(id), "line1\nline2\n");
}

#[test]
fn pump_auto_reload_appends_across_a_chunk_boundary() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/auto-reload-chunks");
    // Larger than one rope chunk, so the streaming compare walks several
    // chunks before reaching the append point.
    let seed = "abcdefghij\n".repeat(200);
    let (path, id) = open_auto_reload(&mut h, &root, "log.txt", seed.as_bytes());

    let appended = format!("{seed}tail line\n");
    h.fake_fs().insert_file(&path, appended.as_bytes());
    pump_poll(&mut h);

    assert_eq!(h.buffer_text(id), appended);
    assert!(
        !editor::focused_dirty(&h.stoat),
        "a chunk-boundary append stays clean"
    );
}

#[test]
fn pump_auto_reload_replaces_on_a_mid_chunk_change() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/auto-reload-chunk-replace");
    let seed = "abcdefghij\n".repeat(200);
    let (path, id) = open_auto_reload(&mut h, &root, "log.txt", seed.as_bytes());

    // Flip a byte deep inside the buffer, so the compare finds a mismatch
    // mid-chunk and full-replaces rather than appending.
    let mut changed = seed.into_bytes();
    changed[1500] = b'Z';
    h.fake_fs().insert_file(&path, &changed);
    pump_poll(&mut h);

    assert_eq!(
        h.buffer_text(id).into_bytes(),
        changed,
        "a mid-chunk change replaces the buffer"
    );
}

#[test]
fn pump_auto_reload_skips_dirty_buffers() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/auto-reload-dirty");
    let (path, id) = open_auto_reload(&mut h, &root, "log.txt", b"line1\n");
    h.stoat
        .active_workspace()
        .buffers
        .get(id)
        .expect("buffer")
        .write()
        .expect("poisoned")
        .edit(0..0, "x");

    h.fake_fs().insert_file(&path, b"line1\nline2\n");
    pump_poll(&mut h);

    assert_eq!(
        h.buffer_text(id),
        "xline1\n",
        "a dirty buffer keeps its in-memory edits"
    );
}

#[test]
fn pump_auto_reload_tail_follows_a_last_line_cursor() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/auto-reload-tail");
    // The seed has no trailing newline, so the last line "ccc" carries
    // content and a col-0 cursor on it sits before the append point. Natural
    // anchoring leaves such a cursor put. Only the tail-follow carries it to
    // the new end.
    let (path, id) = open_auto_reload(&mut h, &root, "log.txt", b"aaa\nbbb\nccc");
    dispatch(&mut h.stoat, &MoveDown);
    dispatch(&mut h.stoat, &MoveDown);
    assert_eq!(
        focused_cursor_row(&mut h),
        2,
        "cursor starts on the last line"
    );

    h.fake_fs().insert_file(&path, b"aaa\nbbb\nccc\nddd\n");
    pump_poll(&mut h);

    assert_eq!(h.buffer_text(id), "aaa\nbbb\nccc\nddd\n");
    assert_eq!(
        focused_cursor_row(&mut h),
        4,
        "a last-line cursor follows the append to the new end"
    );
}

/// A reload that puts the cursor at the end of a shorter file leaves no blank row
/// under the text.
#[test]
fn a_reload_that_drops_the_last_lines_keeps_the_end_at_the_bottom_edge() {
    let body: String = (0..60).map(|i| format!("line {i}\n")).collect();
    let shorter = body.strip_suffix("line 59\n").expect("the last line");

    let ends = ["on", "follow"].map(|mode| {
        let mut h = TestHarness::with_size(40, 12);
        let root = PathBuf::from("/auto-reload-shorter");
        let (path, _) = open_auto_reload(&mut h, &root, "log.txt", body.as_bytes());
        set_buffer_auto_reload(&mut h.stoat, mode);
        h.snapshot();
        h.type_keys("g e j");

        h.fake_fs().insert_file(&path, shorter.as_bytes());
        pump_poll(&mut h);

        let editor = focused_editor_mut(&mut h.stoat).expect("editor");
        (
            editor.display_map.line_count(),
            editor.scroll_row,
            editor_view::max_scroll_offset(editor),
        )
    });

    assert_eq!(ends, [(60, 49, 49.0); 2]);
}

/// Park the cursor, a buffer-local mark, and a jumplist entry on row 3, so
/// a reload can be checked against three anchors that ride the same edit.
fn anchor_row_3(h: &mut TestHarness, id: BufferId) {
    let offset = {
        let editor = focused_editor_mut(&mut h.stoat).expect("editor");
        let snapshot = editor.display_map.snapshot();
        let offset = snapshot
            .buffer_snapshot()
            .rope()
            .point_to_offset(stoat_text::Point::new(3, 0));
        collapse_to_offset(editor, offset, 0);
        offset
    };

    let anchor = {
        let editor = focused_editor_mut(&mut h.stoat).expect("editor");
        let snapshot = editor.display_map.snapshot();
        snapshot
            .buffer_snapshot()
            .anchor_at(offset, stoat_text::Bias::Right)
    };
    h.stoat
        .active_workspace_mut()
        .marks
        .insert((id, 'a'), anchor);
    stoat::jumplist::push_jump(&mut h.stoat);
}

/// The rows the cursor, the mark, and the jumplist entry parked by
/// [`anchor_row_3`] now resolve to.
fn anchored_rows(h: &mut TestHarness, id: BufferId) -> (u32, u32, u32) {
    let cursor = focused_cursor_row(h);

    let mark = *h
        .stoat
        .active_workspace()
        .marks
        .get(&(id, 'a'))
        .expect("mark stored");
    let jump = {
        let ws = h.stoat.active_workspace();
        let pane = ws.panes.pane(ws.panes.focus());
        let entry = pane.jumplist.entries().last().expect("jump recorded");
        entry.selections.first().expect("selection").start
    };

    let editor = focused_editor_mut(&mut h.stoat).expect("editor");
    let snapshot = editor.display_map.snapshot();
    let buf = snapshot.buffer_snapshot();
    let row_of = |anchor| buf.rope().offset_to_point(buf.resolve_anchor(&anchor)).row;
    (cursor, row_of(mark), row_of(jump))
}

/// Replacing the whole buffer deletes every fragment the anchors point
/// into, and they all resolve to the same place afterwards. Editing only
/// the changed span leaves everything below it where it was.
#[test]
fn pump_auto_reload_keeps_anchors_below_a_mid_file_change() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/auto-reload-anchors");
    let (path, id) = open_auto_reload(&mut h, &root, "log.txt", b"l0\nl1\nl2\nl3\nl4\n");
    anchor_row_3(&mut h, id);
    assert_eq!(
        anchored_rows(&mut h, id),
        (3, 3, 3),
        "all three start on row 3"
    );

    h.fake_fs().insert_file(&path, b"l0\nCHANGED\nl2\nl3\nl4\n");
    pump_poll(&mut h);

    assert_eq!(h.buffer_text(id), "l0\nCHANGED\nl2\nl3\nl4\n");
    assert_eq!(anchored_rows(&mut h, id), (3, 3, 3));
}

#[test]
fn reload_keeps_anchors_below_a_mid_file_change() {
    let mut h = TestHarness::default();
    let root = Path::new("/reload-anchors");
    let path = root.join("a.txt");
    let id = open_plain(&mut h, root, "a.txt", b"l0\nl1\nl2\nl3\nl4\n");
    anchor_row_3(&mut h, id);

    h.fake_fs().insert_file(&path, b"l0\nCHANGED\nl2\nl3\nl4\n");
    reload_focused(&mut h.stoat, false);

    assert_eq!(h.buffer_text(id), "l0\nCHANGED\nl2\nl3\nl4\n");
    assert_eq!(anchored_rows(&mut h, id), (3, 3, 3));
}

/// A line both texts share keeps its anchors when the file changed above
/// and below it. One span from the first change to the last covers the
/// line and collapses them to its edge.
#[test]
fn reload_keeps_anchors_between_two_changes() {
    let mut h = TestHarness::default();
    let root = Path::new("/reload-anchors");
    let path = root.join("a.txt");
    let id = open_plain(&mut h, root, "a.txt", b"l0\nl1\nl2\nl3\nl4\nl5\n");
    anchor_row_3(&mut h, id);

    h.fake_fs()
        .insert_file(&path, b"NEW\nl0\nl1\nl2\nl3\nl4\nCHANGED\n");
    reload_focused(&mut h.stoat, false);

    assert_eq!(h.buffer_text(id), "NEW\nl0\nl1\nl2\nl3\nl4\nCHANGED\n");
    assert_eq!(anchored_rows(&mut h, id), (4, 4, 4));
}

/// The ranges each of the active workspace's reload flashes covers, by
/// buffer, resolved through the buffer's snapshot.
fn flashed(h: &TestHarness) -> Flashes {
    let ws = h.stoat.active_workspace();
    ws.reload_flashes
        .iter()
        .map(|flash| {
            let buffer = ws.buffers.get(flash.buffer).expect("buffer");
            let guard = buffer.read().expect("buffer poisoned");
            let spans = flash
                .spans
                .iter()
                .map(|(start, end)| {
                    (
                        guard.snapshot.resolve_anchor(start),
                        guard.snapshot.resolve_anchor(end),
                    )
                })
                .collect();
            (flash.buffer, spans)
        })
        .collect()
}

/// The reloaded buffer, and the reload flashes of `new` written over `old` and
/// reloaded, as [`flashed`] reads them.
fn reload_flashed(old: &[u8], new: &[u8]) -> (BufferId, Flashes) {
    let mut h = TestHarness::default();
    let root = Path::new("/reload-flash");
    let id = open_plain(&mut h, root, "a.txt", old);
    h.fake_fs().insert_file(root.join("a.txt"), new);
    reload_focused(&mut h.stoat, false);
    (id, flashed(&h))
}

/// Each range of new text a reload inserted or replaced flashes.
#[test]
fn a_reload_flashes_its_changed_ranges() {
    let (id, flashes) = reload_flashed(b"l0\nl1\nl2\n", b"NEW\nl0\nl1\nl2\nCHANGED\n");
    assert_eq!(flashes, [(id, vec![(0, 4), (13, 21)])]);
}

/// A followed file's appended text flashes.
#[test]
fn a_pump_append_flashes_the_appended_text() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/reload-flash-append");
    let (path, id) = open_auto_reload(&mut h, &root, "log.txt", b"line1\n");

    h.fake_fs().insert_file(&path, b"line1\nline2\n");
    pump_poll(&mut h);

    assert_eq!(flashed(&h), [(id, vec![(6, 12)])]);
}

/// A pure deletion leaves no new text, so the line that took its place
/// flashes.
#[test]
fn a_deletion_reload_flashes_its_seam_line() {
    let (id, flashes) = reload_flashed(b"l0\nl1\nl2\n", b"l0\nl2\n");
    assert_eq!(flashes, [(id, vec![(3, 6)])]);
}

/// A deletion at the end of the file leaves only the empty last row, so the
/// line above it flashes.
#[test]
fn a_tail_deletion_flashes_the_line_above_the_empty_last_row() {
    let (id, flashes) = reload_flashed(b"l0\nl1\n", b"l0\n");
    assert_eq!(flashes, [(id, vec![(0, 3)])]);
}

/// A second reload of a buffer whose flash still fades replaces that flash
/// with its own, at the start of its fade.
#[test]
fn a_second_reload_restarts_the_flash() {
    let mut h = TestHarness::default();
    let root = Path::new("/reload-flash-again");
    let id = open_plain(&mut h, root, "a.txt", b"l0\n");
    h.fake_fs().insert_file(root.join("a.txt"), b"l0\nl1\n");
    reload_focused(&mut h.stoat, false);
    app::tick_animation(&mut h.stoat, 0.3);
    h.fake_fs().insert_file(root.join("a.txt"), b"l0\nl1\nl2\n");
    reload_focused(&mut h.stoat, false);

    let ages: Vec<f32> = h
        .stoat
        .active_workspace()
        .reload_flashes
        .iter()
        .map(|flash| flash.age)
        .collect();
    assert_eq!((flashed(&h), ages), (vec![(id, vec![(6, 9)])], vec![0.0]));
}

/// A reload that finds the file as the buffer holds it flashes nothing.
#[test]
fn an_unchanged_reload_flashes_nothing() {
    assert_eq!(reload_flashed(b"l0\nl1\n", b"l0\nl1\n").1, []);
}

/// A flash keeps the frame timer running through its fade, and the tick
/// past its end drops it and stops the timer.
#[test]
fn a_flash_ages_out_at_its_total() {
    let mut h = TestHarness::default();
    let root = Path::new("/reload-flash-age");
    open_plain(&mut h, root, "a.txt", b"l0\n");
    h.fake_fs().insert_file(root.join("a.txt"), b"l0\nl1\n");
    reload_focused(&mut h.stoat, false);

    let mut ages = vec![(flashed(&h).len(), app::animating(&h.stoat))];
    for dt in [0.3, 0.4] {
        app::tick_animation(&mut h.stoat, dt);
        ages.push((flashed(&h).len(), app::animating(&h.stoat)));
    }

    assert_eq!(ages, [(1, true), (1, true), (0, false)]);
}

/// A reload that changes two separate regions undoes in one step.
#[test]
fn a_reload_of_two_changes_undoes_in_one_step() {
    let mut h = TestHarness::default();
    let root = Path::new("/reload-undo");
    let path = root.join("a.txt");
    let id = open_plain(&mut h, root, "a.txt", b"l0\nl1\nl2\nl3\n");

    h.fake_fs()
        .insert_file(&path, b"NEW\nl0\nl1\nl2\nCHANGED\n");
    reload_focused(&mut h.stoat, false);
    dispatch(&mut h.stoat, &Undo);

    assert_eq!(h.buffer_text(id), "l0\nl1\nl2\nl3\n");
}

/// A cursor inside a function the reload rewrote lands in that function,
/// at the same row offset, though the function above it grew.
#[test]
fn reload_lands_a_cursor_in_its_rewritten_function() {
    let mut h = TestHarness::default();
    let root = Path::new("/reload-landing");
    let path = root.join("a.rs");
    let old = b"fn a() {\n    1\n}\n\nfn b() {\n    let x = 1;\n    x\n}\n";
    let new = "fn a() {\n    1\n    2\n    3\n    4\n}\n\nfn b() {\n    let y = 2;\n    y\n}\n";
    let id = open_plain(&mut h, root, "a.rs", old);
    {
        let editor = focused_editor_mut(&mut h.stoat).expect("editor");
        let snapshot = editor.display_map.snapshot();
        let offset = snapshot
            .buffer_snapshot()
            .rope()
            .point_to_offset(stoat_text::Point::new(6, 4));
        collapse_to_offset(editor, offset, 0);
    }

    h.fake_fs().insert_file(&path, new.as_bytes());
    reload_focused(&mut h.stoat, false);

    assert_eq!(
        (h.buffer_text(id), focused_cursor_row(&mut h)),
        (new.to_string(), 9),
        "two rows into fn b, the `y` row",
    );
}

/// The lines `l<n>` for each `n` of `rows`, one per line.
fn numbered(rows: Range<usize>) -> String {
    rows.map(|n| format!("l{n}\n")).collect()
}

/// The 200 numbered lines with `count` new lines inserted before line
/// `row`.
fn with_lines_at(row: usize, count: usize) -> String {
    let new: String = (0..count).map(|n| format!("new{n}\n")).collect();
    numbered(0..row) + &new + &numbered(row..200)
}

/// Lines `l0` to `l199` in a painted editor whose view starts at row 100
/// with the cursor on row 105, and the file's path and buffer.
fn seated_file(root: &str) -> (TestHarness, PathBuf, BufferId) {
    let mut h = TestHarness::default();
    let root = Path::new(root);
    let id = open_plain(&mut h, root, "a.txt", numbered(0..200).as_bytes());
    let _ = h.stoat.render();
    place_view(&mut h, 100, 105);
    (h, root.join("a.txt"), id)
}

/// Put the focused view's top on row `top` and its cursor on row
/// `cursor`, at rest.
fn place_view(h: &mut TestHarness, top: u32, cursor: u32) {
    let editor = focused_editor_mut(&mut h.stoat).expect("editor");
    let offset = editor
        .display_map
        .snapshot()
        .buffer_snapshot()
        .rope()
        .point_to_offset(stoat_text::Point::new(cursor, 0));
    collapse_to_offset(editor, offset, 0);
    editor.scroll_row = top;
    editor.scroll_frac = 0.0;
    editor.scroll_offset = top as f32;
    editor.scroll_glide = ScrollGlide::None;
}

/// The text on each row of the focused view, top to bottom.
fn screen_text(h: &mut TestHarness) -> Vec<String> {
    let editor = focused_editor_mut(&mut h.stoat).expect("editor");
    let rows = editor.viewport_rows.expect("a painted view");
    let top = editor.scroll_row;
    let snapshot = editor.display_map.snapshot();
    (top..top + rows)
        .map(|row| snapshot.display_line(row))
        .collect()
}

/// The focused view's scroll row, wheel fraction, offset, and glide.
fn view_state(h: &mut TestHarness) -> (u32, f32, f32, ScrollGlide) {
    let editor = focused_editor_mut(&mut h.stoat).expect("editor");
    (
        editor.scroll_row,
        editor.scroll_frac,
        editor.scroll_offset,
        editor.scroll_glide,
    )
}

/// Whether a reload holds the focused view.
fn held(h: &mut TestHarness) -> bool {
    focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .view_hold
        .is_some()
}

/// Thirty lines that arrive above the view leave the text on its screen
/// rows. The cursor keeps its screen row, so the view moves down with the
/// thirty lines and does not glide.
#[test]
fn a_reload_holds_the_screen_text_when_lines_arrive_above_the_view() {
    let (mut h, path, _) = seated_file("/reload-seat-arrive");
    let before = screen_text(&mut h);

    h.fake_fs()
        .insert_file(&path, with_lines_at(10, 30).as_bytes());
    reload_focused(&mut h.stoat, false);
    let _ = h.stoat.render();

    assert_eq!(
        (screen_text(&mut h), view_state(&mut h)),
        (before, (130, 0.0, 130.0, ScrollGlide::None)),
    );
}

/// A selected line keeps its screen row. The selection's head sits on the
/// next line's start, and the seat holds the cursor's own cell, the
/// selected line's last one.
#[test]
fn a_reload_holds_a_selected_line_on_its_row() {
    let (mut h, path, _) = seated_file("/reload-seat-line");
    h.type_keys("x");
    let before = screen_text(&mut h);

    h.fake_fs()
        .insert_file(&path, with_lines_at(10, 30).as_bytes());
    reload_focused(&mut h.stoat, false);
    let _ = h.stoat.render();

    assert_eq!((screen_text(&mut h), view_state(&mut h).0), (before, 130),);
}

/// Thirty lines that leave above the view leave the text on its screen
/// rows, and the view moves up with them.
#[test]
fn a_reload_holds_the_screen_text_when_lines_leave_above_the_view() {
    let (mut h, path, _) = seated_file("/reload-seat-leave");
    let before = screen_text(&mut h);

    let shorter = numbered(0..10) + &numbered(40..200);
    h.fake_fs().insert_file(&path, shorter.as_bytes());
    reload_focused(&mut h.stoat, false);
    let _ = h.stoat.render();

    assert_eq!(
        (screen_text(&mut h), view_state(&mut h)),
        (before, (70, 0.0, 70.0, ScrollGlide::None)),
    );
}

/// A view that rests between two rows keeps its wheel fraction through
/// the reload.
#[test]
fn a_reload_keeps_the_wheel_fraction() {
    let (mut h, path, _) = seated_file("/reload-seat-fraction");
    {
        let editor = focused_editor_mut(&mut h.stoat).expect("editor");
        editor.scroll_frac = 0.5;
        editor.scroll_offset = 100.5;
    }
    let before = screen_text(&mut h);

    h.fake_fs()
        .insert_file(&path, with_lines_at(10, 30).as_bytes());
    reload_focused(&mut h.stoat, false);
    let _ = h.stoat.render();

    assert_eq!(
        (screen_text(&mut h), view_state(&mut h)),
        (before, (130, 0.5, 130.5, ScrollGlide::None)),
    );
}

/// A reload through its key keeps the cursor on its screen row, though
/// sixty lines arrive between the view's top and the cursor on its last
/// row. The key's follow starts a glide after the moved cursor, and the
/// seat lands the view in place of that glide.
#[test]
fn a_reload_through_its_key_starts_no_glide() {
    let (mut h, path, _) = seated_file("/reload-seat-key");
    let viewport = focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .viewport_rows
        .expect("a painted view");
    place_view(&mut h, 100, 100 + viewport - 1);

    h.fake_fs()
        .insert_file(&path, with_lines_at(110, 60).as_bytes());
    h.type_keys("space r");
    let _ = h.stoat.render();
    let editor = focused_editor_mut(&mut h.stoat).expect("editor");
    let screen_row = editor_view::cursor_display_row(editor) - editor.scroll_row;

    assert_eq!(
        (screen_row, editor.scroll_glide),
        (viewport - 1, ScrollGlide::None),
    );
}

/// A view whose cursor is off screen holds its top row, so its text stays
/// put though the cursor above the view does not move.
#[test]
fn a_reload_seats_the_top_row_when_the_cursor_is_off_screen() {
    let (mut h, path, _) = seated_file("/reload-seat-top");
    place_view(&mut h, 100, 5);
    let before = screen_text(&mut h);

    h.fake_fs()
        .insert_file(&path, with_lines_at(10, 30).as_bytes());
    reload_focused(&mut h.stoat, false);
    let _ = h.stoat.render();

    assert_eq!(
        (screen_text(&mut h), focused_cursor_row(&mut h)),
        (before, 5),
    );
}

/// A diff map that lands after the reload splices five removed base rows
/// above a diff view, and the text on the screen stays put, five rows
/// further down the display.
#[test]
fn a_diff_map_that_lands_after_a_reload_keeps_the_screen_text() {
    let (mut h, path, id) = seated_file("/reload-seat-diff");
    focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .set_diff_view(true);
    let _ = h.stoat.render();
    place_view(&mut h, 100, 105);

    let new = with_lines_at(10, 30);
    h.fake_fs().insert_file(&path, new.as_bytes());
    reload_focused(&mut h.stoat, false);
    let _ = h.stoat.render();
    let before = screen_text(&mut h);

    let lines: Vec<&str> = new.split_inclusive('\n').collect();
    let base = lines[..20].concat() + "gone0\ngone1\ngone2\ngone3\ngone4\n" + &lines[20..].concat();
    let map = DiffMap::from_structural_changes(
        structural_diff::diff(&base, &new),
        Arc::new(base.clone()),
        &new,
    );
    h.stoat
        .active_workspace_mut()
        .install_test_diff_map(id, map);
    let _ = h.stoat.render();

    assert_eq!((screen_text(&mut h), view_state(&mut h).0), (before, 135),);
}

/// A deliberate move after the hold's first paint releases the view.
/// Another writer's scroll keeps its row, and a held screen row that a
/// layout flip sets puts the cursor, row 135, on screen row 3.
#[test]
fn a_deliberate_move_releases_the_view() {
    let after = |deliberate: fn(&mut EditorState)| {
        let (mut h, path, _) = seated_file("/reload-seat-deliberate");
        h.fake_fs()
            .insert_file(&path, with_lines_at(10, 30).as_bytes());
        reload_focused(&mut h.stoat, false);
        let _ = h.stoat.render();

        deliberate(focused_editor_mut(&mut h.stoat).expect("editor"));
        let _ = h.stoat.render();
        (view_state(&mut h).0, held(&mut h))
    };

    assert_eq!(
        [
            after(|editor| editor.scroll_row = 50),
            after(|editor| editor.held_screen_row = Some(3)),
        ],
        [(50, false), (132, false)],
    );
}

/// The reader's next key releases the view, so a reload never fights a
/// move the reader makes.
#[test]
fn a_key_after_a_reload_releases_the_view() {
    let (mut h, path, _) = seated_file("/reload-seat-release");
    h.fake_fs()
        .insert_file(&path, with_lines_at(10, 30).as_bytes());
    reload_focused(&mut h.stoat, false);
    let _ = h.stoat.render();
    let held_after_reload = held(&mut h);

    h.type_keys("j");

    assert_eq!((held_after_reload, held(&mut h)), (true, false));
}

/// Another writer can move the cursor within a reloaded view, which holds its
/// text and not its cursor.
#[test]
fn a_cursor_that_moves_in_a_reloaded_view_scrolls_nothing() {
    let (mut h, path, _) = seated_file("/reload-seat-cursor");
    h.fake_fs()
        .insert_file(&path, with_lines_at(10, 30).as_bytes());
    reload_focused(&mut h.stoat, false);
    let _ = h.stoat.render();

    place_view(&mut h, 130, 140);
    let _ = h.stoat.render();
    assert_eq!((view_state(&mut h).0, held(&mut h)), (130, true));
}

/// A function of `lines` lines, and one below it whose variable is `name`.
fn two_functions(lines: usize, name: &str) -> String {
    let above = "    1;\n".repeat(lines);
    format!("fn a() {{\n{above}}}\n\nfn b() {{\n    let {name} = 1;\n    {name}\n}}\n")
}

/// A cursor that lands in its rewritten function keeps its screen row, though
/// the function above it grew.
#[test]
fn a_reload_that_lands_the_cursor_keeps_its_screen_row() {
    let mut h = TestHarness::default();
    let root = Path::new("/reload-seat-landing");
    open_plain(&mut h, root, "a.rs", two_functions(50, "x").as_bytes());
    let _ = h.stoat.render();
    place_view(&mut h, 40, 55);

    h.fake_fs()
        .insert_file(root.join("a.rs"), two_functions(80, "y"));
    reload_focused(&mut h.stoat, false);
    let _ = h.stoat.render();
    assert_eq!((focused_cursor_row(&mut h), view_state(&mut h).0), (85, 70));
}

/// Open a second tab, and go back to the file with its view placed as by
/// [`place_view`].
///
/// The first wrap of the text has landed by then, since a view that waits for
/// it holds its place over a reload too.
fn place_view_beside_a_tab(h: &mut TestHarness, top: u32, cursor: u32) {
    dispatch(&mut h.stoat, &NewTab);
    dispatch(&mut h.stoat, &PrevTab);
    h.snapshot();
    h.settle();
    h.snapshot();

    place_view(h, top, cursor);
    h.snapshot();
}

/// Reload `path` with each of `texts` in turn while the second tab is in front,
/// and paint the file again. `then` follows each reload, in that tab.
fn reload_behind_a_tab(
    h: &mut TestHarness,
    path: &Path,
    texts: impl IntoIterator<Item = String>,
    then: fn(&mut TestHarness),
) {
    dispatch(&mut h.stoat, &PrevTab);
    h.snapshot();
    for text in texts {
        h.fake_fs().insert_file(path, text);
        reload_clean_buffers(&mut h.stoat);
        then(h);
    }

    dispatch(&mut h.stoat, &PrevTab);
    h.snapshot();
}

/// A view behind a tab follows a reload at its next paint, and more reloads can
/// come before that.
#[test]
fn reloads_behind_a_tab_keep_the_screen_text() {
    let shown: Vec<String> = (100..122).map(|n| format!("l{n}")).collect();
    for (reloads, cursor) in [(1, 105), (2, 105), (3, 105), (1, 5), (2, 5), (3, 5)] {
        let (mut h, path, _) = seated_file("/reload-tab");
        place_view_beside_a_tab(&mut h, 100, cursor);

        let texts = (1..=reloads).map(|n| with_lines_at(10, 30 * n));
        reload_behind_a_tab(&mut h, &path, texts, |_| {});
        assert_eq!(
            screen_text(&mut h),
            shown,
            "{reloads} reloads with the cursor on row {cursor} should keep the text"
        );
    }
}

/// Each reload lands the cursor with its function. An input in the tab in front
/// puts the view behind it back on its row ahead of the next one, and so does a
/// look at the file.
#[test]
fn reloads_behind_a_tab_land_the_cursor_on_its_screen_row() {
    let between: [fn(&mut TestHarness); 3] = [
        |_| {},
        |h| h.type_keys("j"),
        |h| {
            for _ in 0..2 {
                dispatch(&mut h.stoat, &PrevTab);
                h.snapshot();
            }
        },
    ];
    let rows = between.map(|then| {
        let mut h = TestHarness::default();
        let root = Path::new("/reload-tab-landing");
        open_plain(&mut h, root, "a.rs", two_functions(110, "x").as_bytes());
        place_view_beside_a_tab(&mut h, 105, 114);

        let texts = [two_functions(130, "y"), two_functions(170, "z")];
        reload_behind_a_tab(&mut h, &root.join("a.rs"), texts, then);
        (focused_cursor_row(&mut h), cursor_screen_row(&mut h))
    });
    assert_eq!(rows, [(174, 9); 3]);
}

/// The view keeps its rows also where the file ends above its last one.
#[test]
fn a_reload_that_cuts_the_last_lines_leaves_blank_rows() {
    let (mut h, path, _) = seated_file("/reload-seat-cut");
    h.fake_fs().insert_file(&path, numbered(0..110));
    reload_focused(&mut h.stoat, false);
    let _ = h.stoat.render();
    assert_eq!(view_state(&mut h).0, 100);
}

/// The cursor stands on row 148 of the reloaded text, and a view of 11 rows
/// leaves three of them under it.
#[test]
fn a_reload_holds_the_cursor_in_a_window_that_gets_lower() {
    let (mut h, path, _) = seated_file("/reload-seat-lower");
    place_view(&mut h, 100, 118);
    h.fake_fs()
        .insert_file(&path, with_lines_at(10, 30).as_bytes());
    reload_focused(&mut h.stoat, false);
    let _ = h.stoat.render();
    let before = view_state(&mut h).0;

    h.resize(80, 12);
    assert_eq!((before, view_state(&mut h).0), (130, 141));
}

/// 200 lines of two rows each in a painted editor whose cursor is on row 5 of
/// the view, with one more line ahead of them on the disk.
fn wrapped_view(root: &str) -> TestHarness {
    let long: String = (0..200)
        .map(|n| format!("l{n}{}\n", " word".repeat(20)))
        .collect();
    let mut h = TestHarness::default();
    let root = Path::new(root);
    open_plain(&mut h, root, "a.txt", long.as_bytes());
    h.snapshot();
    h.settle();
    h.snapshot();

    place_view(&mut h, 205, 105);
    h.fake_fs()
        .insert_file(root.join("a.txt"), format!("new\n{long}"));
    h
}

/// The row of the focused view that its cursor is on.
fn cursor_screen_row(h: &mut TestHarness) -> u32 {
    let editor = focused_editor_mut(&mut h.stoat).expect("editor");
    editor_view::cursor_display_row(editor) - editor.scroll_row
}

/// A reload can come before the paint that shows the rows of a finished rewrap.
#[test]
fn a_reload_right_behind_a_rewrap_keeps_the_cursor_on_its_screen_row() {
    let mut h = wrapped_view("/reload-seat-landed");
    h.hold_blocking();
    h.resize(60, 24);
    h.run_held_blocking();
    h.run_until_parked();

    reload_focused(&mut h.stoat, false);
    h.settle();
    h.snapshot();
    assert_eq!((held(&mut h), cursor_screen_row(&mut h)), (true, 5));
}

/// An input can come before the paint that puts a reloaded view back.
#[test]
fn an_input_ahead_of_the_paint_of_a_reload_finds_the_view_in_place() {
    let mut h = wrapped_view("/reload-seat-unpainted");
    reload_focused(&mut h.stoat, false);
    h.type_keys("j");
    let held_after = held(&mut h);
    h.snapshot();
    assert_eq!((held_after, cursor_screen_row(&mut h)), (false, 6));
}

/// The reader's input releases the view while the rows of a new width are on
/// their way too, or in place with no paint of them. The view then keeps the
/// place the input left it in.
#[test]
fn an_input_around_a_rewrap_releases_a_reloaded_view_in_place() {
    let views = [false, true].map(|landed| {
        let mut h = wrapped_view("/reload-seat-rewrap");
        reload_focused(&mut h.stoat, false);
        h.snapshot();
        h.hold_blocking();
        h.resize(60, 24);

        if landed {
            h.run_held_blocking();
            h.run_until_parked();
            cursor_screen_row(&mut h);
        }
        let held_ahead = held(&mut h);
        h.type_keys("j");
        let held_after = held(&mut h);

        h.run_held_blocking();
        h.settle();
        h.snapshot();
        (held_ahead, held_after, cursor_screen_row(&mut h))
    });
    assert_eq!(views, [(true, false, 6); 2]);
}

/// A tail follower and a followed reload move the view on purpose, so
/// neither takes a seat, and each cursor goes where its mode sends it.
#[test]
fn a_tail_follower_and_a_followed_reload_take_no_seat() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/reload-seat-tail");
    let (path, _) = open_auto_reload(&mut h, &root, "log.txt", b"aaa\nbbb\nccc");
    dispatch(&mut h.stoat, &MoveDown);
    dispatch(&mut h.stoat, &MoveDown);
    let _ = h.stoat.render();
    h.fake_fs().insert_file(&path, b"aaa\nbbb\nccc\nddd\n");
    pump_poll(&mut h);
    let tail = (focused_cursor_row(&mut h), held(&mut h));

    let mut h = TestHarness::default();
    let root = PathBuf::from("/reload-seat-follow");
    let (path, id) = open_auto_reload(&mut h, &root, "log.txt", b"a\nb\nc\nd\n");
    h.stoat
        .active_workspace_mut()
        .buffers
        .set_auto_reload(id, AutoReloadMode::Follow);
    let _ = h.stoat.render();
    h.fake_fs().insert_file(&path, b"a\nb\nCHANGED\nd\n");
    pump_poll(&mut h);
    let follow = (focused_cursor_row(&mut h), held(&mut h));

    assert_eq!((tail, follow), ((4, false), (2, false)));
}

#[test]
fn pump_auto_reload_leaves_a_mid_file_cursor_put() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/auto-reload-mid");
    let (path, _) = open_auto_reload(&mut h, &root, "log.txt", b"a\nb\nc\nd\n");
    assert_eq!(focused_cursor_row(&mut h), 0, "cursor starts mid-file");

    h.fake_fs().insert_file(&path, b"a\nb\nc\nd\ne\n");
    pump_poll(&mut h);

    assert_eq!(
        focused_cursor_row(&mut h),
        0,
        "a mid-file cursor stays put through an append"
    );
}

#[test]
fn pump_auto_reload_follow_jumps_to_the_first_changed_line() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/auto-reload-follow-mid");
    let (path, id) = open_auto_reload(&mut h, &root, "log.txt", b"a\nb\nc\nd\n");
    h.stoat
        .active_workspace_mut()
        .buffers
        .set_auto_reload(id, AutoReloadMode::Follow);
    assert_eq!(focused_cursor_row(&mut h), 0, "cursor starts at the top");

    h.fake_fs().insert_file(&path, b"a\nb\nCHANGED\nd\n");
    pump_poll(&mut h);

    assert_eq!(h.buffer_text(id), "a\nb\nCHANGED\nd\n");
    assert_eq!(
        focused_cursor_row(&mut h),
        2,
        "follow jumps the cursor to the first changed line"
    );
    assert!(
        !editor::focused_dirty(&h.stoat),
        "a followed reload stays clean"
    );
}

#[test]
fn pump_auto_reload_follow_jumps_to_the_appended_content() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/auto-reload-follow-append");
    let (path, id) = open_auto_reload(&mut h, &root, "log.txt", b"a\nb\n");
    h.stoat
        .active_workspace_mut()
        .buffers
        .set_auto_reload(id, AutoReloadMode::Follow);
    assert_eq!(focused_cursor_row(&mut h), 0, "cursor starts at the top");

    h.fake_fs().insert_file(&path, b"a\nb\nc\nd\n");
    pump_poll(&mut h);

    assert_eq!(h.buffer_text(id), "a\nb\nc\nd\n");
    assert_eq!(
        focused_cursor_row(&mut h),
        2,
        "follow jumps the cursor to the start of the appended content"
    );
}

/// A repo where `a.rs` and `b.rs` both differ from HEAD on their second
/// row.
fn changed_repo() -> TestHarness {
    let mut h = TestHarness::with_size(80, 24);
    h.stage_review_scenario(
        "/repo",
        &[
            ("a.rs", "a\nb\nc\n", "a\nB\nc\n"),
            ("b.rs", "x\ny\nz\n", "x\nY\nz\n"),
        ],
    );
    h
}

/// The [`changed_repo`] with follow on and `a.rs` open in the focused pane.
fn follow_harness() -> TestHarness {
    let mut h = changed_repo();
    h.open_file(Path::new("/repo/a.rs"));
    h.stoat.follow_changes = true;
    h
}

/// Watch the active workspace's root, and return that workspace beside a second
/// one over the repository at `/other`.
fn second_workspace(h: &mut TestHarness) -> (WorkspaceId, WorkspaceId) {
    h.stoat.watch_active_root();
    h.fake_git().add_repo("/other");

    let away = h.create_workspace();
    h.stoat.workspaces[away].git_root = PathBuf::from("/other");
    (h.stoat.active_workspace, away)
}

/// The [`changed_repo`] with live reload on and both files open, `a.rs`
/// focused, and the buffer ids of `a.rs` and `b.rs`.
fn live_reload_harness() -> (TestHarness, BufferId, BufferId) {
    let mut h = changed_repo();
    h.open_file(Path::new("/repo/b.rs"));
    h.open_file(Path::new("/repo/a.rs"));
    h.stoat.live_reload = true;

    let id = |h: &TestHarness, path: &str| {
        h.stoat
            .active_workspace()
            .buffers
            .id_for_path(Path::new(path))
            .expect("open buffer")
    };
    let (a, b) = (id(&h, "/repo/a.rs"), id(&h, "/repo/b.rs"));
    (h, a, b)
}

/// The focused buffer's path, whether its editor shows the diff view, and
/// its cursor row, which together say where a follow left the reader.
fn landing(h: &mut TestHarness) -> (PathBuf, bool, u32) {
    let editor = focused_editor_mut(&mut h.stoat).expect("editor");
    let (id, diff_view, row) = (
        editor.buffer_id,
        editor.diff_view,
        editor_cursor_row(editor),
    );
    let path = h
        .stoat
        .active_workspace()
        .buffers
        .path_for(id)
        .expect("path");
    (path.to_path_buf(), diff_view, row)
}

/// Report a `kind` event on `path` and drain it, as the run loop does when
/// the watch wakes it.
fn watched_write(h: &mut TestHarness, path: &str, kind: FsEventKind) {
    h.fake_fs_watcher().inject(Path::new(path), kind);
    debounce::drain_fs_watch_events(&mut h.stoat);
}

#[test]
fn follow_changes_opens_an_unopened_file_in_the_diff_view() {
    let mut h = follow_harness();
    assert!(follow_change_now(&mut h.stoat, Path::new("/repo/b.rs")));
    h.settle();
    assert_eq!(landing(&mut h), (PathBuf::from("/repo/b.rs"), true, 1));
}

#[test]
fn follow_changes_brings_an_open_buffer_to_the_focused_pane() {
    let mut h = follow_harness();
    h.open_file(Path::new("/repo/b.rs"));
    h.fake_fs().insert_file("/repo/a.rs", b"a\nB\nC\n");

    assert!(follow_change_now(&mut h.stoat, Path::new("/repo/a.rs")));
    h.run_until_parked();
    pump_auto_reload_install(&mut h.stoat);

    assert_eq!(landing(&mut h), (PathBuf::from("/repo/a.rs"), true, 2));
    assert!(
        !editor::focused_dirty(&h.stoat),
        "a followed reload stays clean"
    );
}

/// Nobody asked for the file that a write brings, whether it was open before or
/// not. So the pane goes on waiting for the large one that was asked for there.
#[test]
fn a_followed_write_leaves_the_pane_waiting_for_a_large_file() {
    let shown_after = |front: &str, written: &str| {
        let mut h = follow_harness();
        h.open_file(Path::new(front));
        let path = h.write_file(
            "big.txt",
            &"x".repeat(buffer_lifecycle::OPEN_SYNC_MAX_BYTES as usize + 16),
        );
        dispatch(&mut h.stoat, &OpenFile { path });

        h.fake_fs().insert_file(written, b"written\n");
        assert!(follow_change_now(&mut h.stoat, Path::new(written)));
        h.run_until_parked();
        pump_auto_reload_install(&mut h.stoat);
        let followed = editor::focused_buffer_path(&h.stoat);

        h.settle();
        buffer_lifecycle::install_pending_opens(&mut h.stoat);
        [followed, editor::focused_buffer_path(&h.stoat)]
    };

    assert_eq!(
        [
            shown_after("/repo/b.rs", "/repo/a.rs"),
            shown_after("/repo/a.rs", "/repo/b.rs"),
        ],
        [
            ["/repo/a.rs", "/test/big.txt"].map(PathBuf::from),
            ["/repo/b.rs", "/test/big.txt"].map(PathBuf::from),
        ],
    );
}

/// The pane is lower than the rows that the view of an editor counts on before
/// its first paint, so a view placed ahead of that paint hides the line.
///
/// A file that was not open lands once its hunks do, which can be after a paint
/// of the file's first rows.
#[test]
fn a_followed_write_shows_the_line_it_changed() {
    let (base, file) = (numbered(0..300), Path::new("/repo/long.txt"));
    let written = base.replace("l200\n", "changed\n");
    let shown_on = |open_before: bool, painted_early: bool| {
        let mut h = TestHarness::with_size(80, 12);
        h.stage_review_scenario(
            "/repo",
            &[("a.rs", "a\n", "b\n"), ("long.txt", &base, &written)],
        );
        h.fake_fs().insert_file(file, &base);
        if open_before {
            h.open_file(file);
        }
        h.open_file(Path::new("/repo/a.rs"));
        h.stoat.follow_changes = true;

        h.fake_fs().insert_file(file, &written);
        assert!(follow_change_now(&mut h.stoat, file));
        if painted_early {
            h.stoat.render();
        }
        h.settle();
        pump_auto_reload_install(&mut h.stoat);
        h.settle();
        h.stoat.render();
        screen_text(&mut h).iter().position(|row| row == "changed")
    };

    assert_eq!(
        [(false, false), (false, true), (true, false)]
            .map(|(open_before, painted_early)| shown_on(open_before, painted_early)),
        [Some(5), Some(7), Some(5)],
    );
}

/// Where `long.txt` is when another program writes it.
#[derive(Clone, Copy, PartialEq)]
enum Written {
    InTheDiffView,
    BehindAnotherFile,
    InTheChangesView,
    BelowTheChangesViewsRows,
    EmptyBelowTheChangesViewsRows,
}

/// `long.txt` in a window 80 cells wide, open as `at` has it, with the writes of
/// another program followed. Its text is [`long_text`] with nothing gone, or
/// none. A changed file sorts before it and a tall one after it.
fn narrow_follow_harness(at: Written) -> TestHarness {
    let tall = (numbered(0..60), numbered(100..160));
    let above = match at {
        Written::BelowTheChangesViewsRows | Written::EmptyBelowTheChangesViewsRows => {
            (tall.0.as_str(), tall.1.as_str())
        },
        _ => ("a\n", "b\n"),
    };
    let mut h = TestHarness::with_size(80, 30);
    h.stage_review_scenario(
        "/repo",
        &[("a.txt", above.0, above.1), ("z.txt", &tall.0, &tall.1)],
    );
    match at {
        Written::EmptyBelowTheChangesViewsRows => {
            h.fake_git().add_repo("/repo").added("long.txt", "");
            h.fake_fs().insert_file("/repo/long.txt", "");
        },
        _ => h.stage_review_scenario(
            "/repo",
            &[("long.txt", &numbered(0..300), &long_text(0..0, ""))],
        ),
    }

    h.open_file(Path::new("/repo/long.txt"));
    match at {
        Written::InTheDiffView => {
            h.stoat.toggle_diff_view();
        },
        Written::BehindAnotherFile => h.open_file(Path::new("/repo/a.txt")),
        _ => {
            h.cover_with_diff_changes(false);
        },
    }
    h.settle();
    h.stoat.render();
    h.stoat.follow_changes = true;
    h
}

/// Three hundred numbered lines with `l10` changed and `come` in the place of
/// the lines `gone`.
fn long_text(gone: Range<usize>, come: &str) -> String {
    let changed = |rows: Range<usize>| numbered(rows).replace("l10\n", "early\n");
    changed(0..gone.start) + come + &changed(gone.end..300)
}

/// Follow a write of `written` to `long.txt`, and return the screen row of the
/// cursor in the frame ahead of its hunks and the row of the text `WRITTEN` in
/// the frame with them. Each comes with whether the view moved there with no
/// ease.
fn follow_long(h: &mut TestHarness, written: &str) -> [(Option<u16>, bool); 2] {
    let file = Path::new("/repo/long.txt");
    h.fake_fs().insert_file(file, written);
    take_swap(h);
    assert!(follow_change_now(&mut h.stoat, file));
    h.run_until_parked();
    h.stoat.drive_background();
    // The changes view lands a pass after the reload.
    h.stoat.drive_background();
    h.stoat.render();

    // The first wrap of the text lands here, and its hunks wait for a pump.
    h.run_until_parked();
    h.stoat.render();
    let ahead = focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .cursor_screen_cell
        .map(|(_, row)| row);
    let ahead = (ahead, take_swap(h));

    h.settle();
    let late = frame_row(h, "WRITTEN");
    [ahead, (late, take_swap(h))]
}

/// Whether the focused view last moved with no ease, which it reports once.
fn take_swap(h: &mut TestHarness) -> bool {
    if let Some(state) = h.stoat.active_workspace_mut().focused_diff_changes_mut() {
        return mem::take(&mut state.pool_swap);
    }
    let editor = focused_editor_mut(&mut h.stoat).expect("editor");
    mem::take(&mut editor.pool_swap)
}

/// The first row of a painted frame that shows `text`.
fn frame_row(h: &mut TestHarness, text: &str) -> Option<u16> {
    let buf = h.render_composited();
    let row = buf
        .content
        .chunks(usize::from(buf.area.width))
        .position(|row| {
            let cells: String = row.iter().map(|cell| cell.symbol()).collect();
            cells.contains(text)
        })?;
    u16::try_from(row).ok()
}

/// The hunks of a written text land after a paint of it. A narrow view shows
/// each line that they remove on a row of its own above the changed line.
///
/// The view goes to the line with an ease and takes the removed rows in with
/// none.
#[test]
fn a_followed_line_keeps_its_row_when_its_hunks_land() {
    let rows = [
        (Written::InTheDiffView, 12..112),
        (Written::BehindAnotherFile, 150..250),
        (Written::BehindAnotherFile, 150..155),
        (Written::InTheChangesView, 12..112),
        (Written::BelowTheChangesViewsRows, 12..112),
    ]
    .map(|(at, gone)| {
        let mut h = narrow_follow_harness(at);
        follow_long(&mut h, &long_text(gone, "WRITTEN\n"))
    });
    assert_eq!(
        rows,
        [13, 14, 14, 12, 14].map(|row| [(Some(row), false), (Some(row), true)]),
    );
}

/// A file that no pane shows wraps on the pool, and its hunks can land in the
/// same pass.
#[test]
fn a_followed_line_keeps_its_row_when_its_hunks_land_with_the_first_wrap() {
    let mut h = narrow_follow_harness(Written::BehindAnotherFile);
    let file = Path::new("/repo/long.txt");
    h.fake_fs()
        .insert_file(file, long_text(150..155, "WRITTEN\n"));
    assert!(follow_change_now(&mut h.stoat, file));
    h.run_until_parked();
    h.stoat.drive_background();

    let ahead = frame_row(&mut h, "WRITTEN");
    h.settle();
    assert_eq!((ahead, frame_row(&mut h, "WRITTEN")), (Some(14), Some(14)));
}

/// The lines that a write removes at the top of a file come in above the line
/// that the reload holds, once the hunks land. No text stands above that line,
/// so a view that shows the file from its top shows them and lets the line go
/// down. A view too short for all of them puts the line in its middle.
///
/// The line keeps its row where the view has room for them above it, and where
/// the view hides lines ahead of the write.
#[test]
fn a_write_that_removes_the_first_lines_shows_them_in_a_view_at_the_top() {
    let shown = |name: &str, changes_view: bool, gone: Range<usize>, hidden: isize| {
        let file = Path::new("/repo").join(name);
        let text = |gone: usize| numbered(gone..60) + "x\n";
        let [old, new] = ["a\n", "b\n"].map(|line| line.repeat(60));

        let mut h = TestHarness::with_size(80, 30);
        h.stoat.set_diff_warm_auto(true);
        h.stage_review_scenario(
            "/repo",
            &[
                ("a.txt", &old, &new),
                (name, &numbered(0..60), &text(gone.start)),
                ("z.txt", &old, &new),
            ],
        );
        h.open_file(&file);
        if changes_view {
            dispatch(&mut h.stoat, &DiffChanges);
        } else {
            h.stoat.toggle_diff_view();
        }
        h.settle();
        h.type_keys("g g");
        if let Some(state) = h.stoat.active_workspace_mut().focused_diff_changes_mut() {
            let header = state.focused_excerpt().expect("a focused excerpt").top;
            state.scroll = header.strict_add_signed(hidden);
        } else {
            let editor = focused_editor_mut(&mut h.stoat).expect("editor");
            editor.scroll_row = hidden as u32;
        }
        h.stoat.render();

        h.fake_fs().insert_file(&file, text(gone.end));
        reload_focused(&mut h.stoat, false);
        h.stoat.render();
        h.settle_diff_jobs();
        [0, gone.end - 1, gone.end].map(|line| frame_row(&mut h, &format!("l{line}")))
    };

    assert_eq!(
        [
            shown("0.txt", false, 0..2, 0),
            shown("0.txt", true, 0..2, 0),
            shown("b.txt", true, 0..2, 0),
            shown("b.txt", true, 0..2, -3),
        ],
        [[0, 1, 2], [1, 2, 3], [1, 2, 3], [2, 3, 4]].map(|rows| rows.map(Some)),
        "the diff view, the first and a later file of the changes view, then one three rows down",
    );
    assert_eq!(
        [
            shown("0.txt", false, 0..40, 0),
            shown("0.txt", true, 0..40, 0),
            shown("0.txt", false, 2..4, 1),
            shown("0.txt", true, 2..4, 2),
            shown("0.txt", false, 0..1, 1),
        ],
        [
            [None, Some(13), Some(14)],
            [None, Some(13), Some(14)],
            [None, Some(0), Some(1)],
            [None, None, Some(1)],
            [None, None, Some(0)],
        ],
        "more lines than the view holds, then a view that hides some of them already",
    );
}

/// A followed write at the first line of a file puts the cursor there and holds
/// the line as a reload does. So the lines that the write removed show above it
/// in a view at the top, and a view that hides some keeps the line on its row.
#[test]
fn a_followed_write_at_the_first_line_shows_the_lines_removed_above_it() {
    let shown = |gone: usize, scroll: u32, written: &str, lines: [&str; 3]| {
        let file = Path::new("/repo/a.txt");
        let text = |gone: usize| numbered(gone..60) + "x\n";
        let mut h = TestHarness::with_size(80, 30);
        h.stoat.set_diff_warm_auto(true);
        h.stage_review_scenario("/repo", &[("a.txt", &numbered(0..60), &text(gone))]);
        h.open_file(file);
        h.stoat.toggle_diff_view();
        h.settle();
        h.type_keys("g g");
        focused_editor_mut(&mut h.stoat).expect("editor").scroll_row = scroll;
        h.stoat.render();

        h.stoat.follow_changes = true;
        h.fake_fs()
            .insert_file(file, written.to_string() + &text(gone + 2));
        assert!(follow_change_now(&mut h.stoat, file));
        h.run_until_parked();
        pump_auto_reload_install(&mut h.stoat);
        h.stoat.render();
        h.settle_diff_jobs();
        lines.map(|line| frame_row(&mut h, line))
    };

    assert_eq!(
        [
            shown(0, 0, "", ["l0", "l1", "l2"]),
            shown(20, 17, "new\n", ["l0", "l21", "new"]),
        ],
        [[Some(0), Some(1), Some(2)], [None, Some(2), Some(3)]],
    );
}

/// A changes view holds the cursor's line on its row from the open to the
/// reader's next key. The first line of a file goes down past the lines removed
/// above it, and that lower row is the one that a write in between keeps.
#[test]
fn a_write_under_an_open_that_let_the_first_line_down_keeps_its_row() {
    let text = numbered(10..60);
    let mut h = TestHarness::with_size(80, 30);
    h.stoat.set_diff_warm_auto(true);
    h.stage_review_scenario("/repo", &[("a.txt", &numbered(0..60), &text)]);
    h.open_file(Path::new("/repo/a.txt"));
    dispatch(&mut h.stoat, &DiffChanges);
    h.settle();
    let opened = frame_row(&mut h, "l10");

    h.fake_fs()
        .insert_file("/repo/a.txt", format!("new\n{text}"));
    reload_focused(&mut h.stoat, false);
    h.stoat.render();
    h.settle_diff_jobs();
    assert_eq!(
        [opened, frame_row(&mut h, "l10")],
        [Some(11); 2],
        "the line should stand under the header and ten removed lines",
    );
}

/// The changes view shows no row for the line until its hunks land. The key
/// hints cover the last rows of the view, so the line lands above them.
#[test]
fn a_followed_line_that_the_changes_view_hides_lands_with_its_hunks() {
    let far = long_text(150..250, "WRITTEN\n");
    let first = format!("WRITTEN\n{}", numbered(0..60));
    let landed = [
        (Written::InTheChangesView, far),
        (Written::EmptyBelowTheChangesViewsRows, first),
    ]
    .map(|(at, written)| {
        let mut h = narrow_follow_harness(at);
        let [_, (row, _)] = follow_long(&mut h, &written);
        (landing(&mut h).2, row)
    });
    assert_eq!(landed, [(150, Some(14)), (0, Some(14))]);
}

#[test]
fn follow_changes_lands_on_the_change_in_a_large_file() {
    let mut h = follow_harness();
    h.fake_git()
        .add_repo("/repo")
        .with_fs(h.fake_fs())
        .modified("large.txt", &large_text("one"), &large_text("two"));

    let large = PathBuf::from("/repo/large.txt");
    assert!(follow_change_now(&mut h.stoat, &large));
    h.settle();
    assert_eq!(landing(&mut h), (large, true, LARGE_TEXT_ROWS));
}

#[test]
fn follow_changes_skips_a_dirty_buffer() {
    let mut h = follow_harness();
    let a = focused_editor_mut(&mut h.stoat).expect("editor").buffer_id;
    h.stoat
        .active_workspace()
        .buffers
        .get(a)
        .expect("buffer")
        .write()
        .expect("poisoned")
        .edit(0..0, "x");
    h.open_file(Path::new("/repo/b.rs"));
    h.fake_fs().insert_file("/repo/a.rs", b"a\nB\nC\n");

    assert!(!follow_change_now(&mut h.stoat, Path::new("/repo/a.rs")));
    h.settle();
    assert_eq!(
        (landing(&mut h), h.buffer_text(a)),
        (
            (PathBuf::from("/repo/b.rs"), false, 0),
            "xa\nB\nc\n".to_string()
        ),
    );
}

#[test]
fn a_watched_write_follows_once_its_window_closes() {
    let mut h = follow_harness();
    watched_write(&mut h, "/repo/b.rs", FsEventKind::Modified);
    h.settle();
    assert_eq!(
        landing(&mut h),
        (PathBuf::from("/repo/a.rs"), false, 0),
        "nothing lands while the window is open"
    );

    h.advance_clock(FS_WATCH_DEBOUNCE);
    assert_eq!(landing(&mut h), (PathBuf::from("/repo/b.rs"), true, 1));
}

/// A session started below the repository root follows a write anywhere
/// in the repository, the scope the diff view reads.
#[test]
fn a_write_outside_the_workspace_root_follows() {
    let mut h = follow_harness();
    {
        let ws = h.stoat.active_workspace_mut();
        ws.git_root = PathBuf::from("/repo/sub");
        ws.repo_root = Some(PathBuf::from("/repo"));
        ws.repo_root_for = Some(ws.git_root.clone());
    }
    watched_write(&mut h, "/repo/b.rs", FsEventKind::Modified);
    h.advance_clock(FS_WATCH_DEBOUNCE);

    assert_eq!(landing(&mut h), (PathBuf::from("/repo/b.rs"), true, 1));
}

/// A write that the workspace has not followed at a switch waits for the way
/// back, and the last one of all is followed. A write can be new at the switch,
/// in the open window or still queued for the drain.
#[test]
fn a_write_behind_another_workspace_follows_on_the_way_back() {
    let landings = [(0, 0), (2, 0), (1, 1)].map(|(drained, queued)| {
        let mut h = follow_harness();
        let changed = [("a.txt", "a\nb\n", "a\nB\n"), ("b.txt", "x\ny\n", "X\ny\n")];
        h.stage_review_scenario("/repo", &changed);
        let (home, away) = second_workspace(&mut h);

        let written = ["/repo/b.txt", "/repo/a.txt"];
        for path in &written[..drained] {
            watched_write(&mut h, path, FsEventKind::Modified);
        }
        for path in &written[drained..drained + queued] {
            let event = (PathBuf::from(path), FsEventKind::Modified);
            h.stoat.fs_watch_backlog.push_back(event);
        }
        switch_active_workspace(&mut h.stoat, away);
        let open_window = h.stoat.follow_timer.is_some();
        for path in &written[drained + queued..] {
            watched_write(&mut h, path, FsEventKind::Modified);
        }
        h.advance_clock(FS_WATCH_DEBOUNCE);
        let there = h.stoat.active_workspace().buffers.open_paths();

        switch_active_workspace(&mut h.stoat, home);
        let before = landing(&mut h);
        debounce::drain_fs_watch_events(&mut h.stoat);
        h.advance_clock(FS_WATCH_DEBOUNCE);
        (open_window, there, before, landing(&mut h))
    });

    let followed = (
        false,
        Vec::new(),
        (PathBuf::from("/repo/a.rs"), false, 0),
        (PathBuf::from("/repo/a.txt"), true, 1),
    );
    assert_eq!(landings, [followed.clone(), followed.clone(), followed]);
}

/// The fake holds no base for the new file, so the row is left out.
#[test]
fn a_file_in_a_directory_that_arrives_with_it_follows() {
    let mut h = follow_harness();
    h.fake_fs().insert_file("/repo/new/c.rs", "c\n");
    watched_write(&mut h, "/repo/new", FsEventKind::Created);
    debounce::drain_fs_watch_events(&mut h.stoat);
    h.advance_clock(FS_WATCH_DEBOUNCE);

    let (path, diff_view, _) = landing(&mut h);
    assert_eq!((path, diff_view), (PathBuf::from("/repo/new/c.rs"), true));
}

/// The followed file opens in the diff view at once, and its cursor waits
/// for the hunks.
#[test]
fn a_followed_write_to_an_unopened_file_lands_after_its_base_resolves() {
    let mut h = follow_harness();
    h.stoat.follow_pending = Some(PathBuf::from("/repo/b.rs"));
    h.stoat.follow_tx.try_send(()).expect("follow channel open");

    assert!(drain_followed_change(&mut h.stoat));
    let b = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(Path::new("/repo/b.rs"))
        .expect("open buffer");
    assert_eq!(
        (
            landing(&mut h),
            h.stoat.active_workspace().diff_map_pending(b)
        ),
        ((PathBuf::from("/repo/b.rs"), true, 0), true),
        "the file opens with its hunks on the pool",
    );

    h.settle();
    assert_eq!(
        landing(&mut h),
        (PathBuf::from("/repo/b.rs"), true, 1),
        "the cursor lands on the first change once the hunks are in",
    );
}

#[test]
fn a_git_write_during_the_resolve_drops_the_seeded_base() {
    let mut h = follow_harness();
    h.stoat.set_diff_warm_auto(true);
    h.fake_fs().insert_file("/repo/new.rs", "n\n");

    assert!(follow_change_now(&mut h.stoat, Path::new("/repo/b.rs")));
    h.stoat.active_workspace_mut().invalidate_all_diffs();
    h.settle();
    assert_eq!(
        landing(&mut h),
        (PathBuf::from("/repo/b.rs"), true, 1),
        "the landing still happens",
    );

    assert!(follow_change_now(&mut h.stoat, Path::new("/repo/new.rs")));
    h.stoat.active_workspace_mut().invalidate_all_diffs();
    h.settle();
    h.settle_diff_jobs();
    // The diff makes two lookups, one for the resolve the write overtook
    // and one after it.
    assert_eq!(
        h.fake_git().rename_source_calls(Path::new("/repo")),
        2,
        "the next diff of the new file resolves its base again",
    );
}

#[test]
fn a_save_renamed_over_its_target_follows_the_target() {
    let mut h = follow_harness();
    watched_write(&mut h, "/repo/b.rs", FsEventKind::Renamed);
    h.advance_clock(FS_WATCH_DEBOUNCE);
    assert_eq!(landing(&mut h), (PathBuf::from("/repo/b.rs"), true, 1));
}

/// The rename takes a save's temporary file away, and a slow disk puts that
/// rename past the follow window.
#[test]
fn a_saves_temporary_file_is_not_followed() {
    let mut h = follow_harness();
    let temp = "/repo/.stoat-save-Ab12Cd";
    h.fake_fs().insert_file(temp, b"a\nB\nc\n");
    watched_write(&mut h, temp, FsEventKind::Created);
    h.advance_clock(FS_WATCH_DEBOUNCE);
    assert_eq!(landing(&mut h), (PathBuf::from("/repo/a.rs"), false, 0));
}

#[test]
fn a_file_gone_before_the_drain_leaves_the_write_before_it() {
    let mut h = follow_harness();
    watched_write(&mut h, "/repo/b.rs", FsEventKind::Modified);
    watched_write(&mut h, "/repo/.lock", FsEventKind::Created);
    h.advance_clock(FS_WATCH_DEBOUNCE);
    assert_eq!(landing(&mut h), (PathBuf::from("/repo/b.rs"), true, 1));
}

#[test]
fn follow_changes_skips_a_path_that_is_gone() {
    let mut h = follow_harness();
    assert!(!follow_change_now(&mut h.stoat, Path::new("/repo/gone.rs")));
    assert_eq!(landing(&mut h), (PathBuf::from("/repo/a.rs"), false, 0));
}

#[test]
fn follow_changes_off_ignores_writes() {
    let mut h = follow_harness();
    watched_write(&mut h, "/repo/b.rs", FsEventKind::Modified);
    toggle_follow_changes(&mut h.stoat);
    assert_eq!(
        (
            h.stoat.follow_pending.clone(),
            h.stoat.follow_timer.is_some()
        ),
        (None, false),
        "turning follow off drops the write still in its window"
    );

    watched_write(&mut h, "/repo/b.rs", FsEventKind::Modified);
    h.advance_clock(FS_WATCH_DEBOUNCE);
    assert_eq!(landing(&mut h), (PathBuf::from("/repo/a.rs"), false, 0));
}

/// Neither a git rule nor the walk's own ignore file lets a write to the
/// file it names pull the pane.
#[test]
fn a_write_to_an_ignored_file_is_not_followed() {
    let rules: [fn(&mut TestHarness); 2] = [
        |h| {
            h.fake_git().add_repo("/repo").ignored("b.rs");
        },
        |h| h.fake_fs().insert_file("/repo/.stoatignore", b"b.rs\n"),
    ];
    let landings = rules.map(|ignore| {
        let mut h = follow_harness();
        ignore(&mut h);
        watched_write(&mut h, "/repo/b.rs", FsEventKind::Modified);
        h.advance_clock(FS_WATCH_DEBOUNCE);
        landing(&mut h)
    });
    assert_eq!(
        landings,
        [
            (PathBuf::from("/repo/a.rs"), false, 0),
            (PathBuf::from("/repo/a.rs"), false, 0),
        ],
        "a git-ignored and a stoatignored write each leave the pane on a.rs",
    );
}

/// The pair turns both modes on, and a second press turns both off and
/// drops the write each mode holds in its window.
#[test]
fn follow_reload_turns_both_modes_on_and_off_together() {
    let (mut h, _, _) = live_reload_harness();
    h.stoat.live_reload = false;
    let state = |h: &TestHarness| {
        (
            (h.stoat.follow_changes, h.stoat.live_reload),
            (
                h.stoat.follow_pending.is_some(),
                h.stoat.follow_timer.is_some(),
            ),
            (
                !h.stoat.live_reload_pending.is_empty(),
                h.stoat.live_reload_timer.is_some(),
            ),
        )
    };

    toggle_follow_reload(&mut h.stoat);
    watched_write(&mut h, "/repo/b.rs", FsEventKind::Modified);
    let held = state(&h);
    toggle_follow_reload(&mut h.stoat);

    assert_eq!(
        (held, state(&h)),
        (
            ((true, true), (true, true), (true, true)),
            ((false, false), (false, false), (false, false)),
        ),
        "on holds the write in both windows, and off drops both",
    );
}

/// With live reload off and no changes view open, a write to an open file
/// leaves its buffer at the text of its last read.
#[test]
fn a_write_with_live_reload_off_leaves_the_buffer() {
    let (mut h, a, _) = live_reload_harness();
    h.stoat.live_reload = false;
    h.fake_fs().insert_file("/repo/a.rs", b"a\nB\nC\n");
    watched_write(&mut h, "/repo/a.rs", FsEventKind::Modified);
    h.advance_clock(FS_WATCH_DEBOUNCE);
    h.settle();

    assert_eq!(
        h.buffer_text(a),
        "a\nB\nc\n",
        "the buffer should keep the text of its last read",
    );
}

#[test]
fn turning_live_reload_on_reads_a_file_that_moved_while_it_was_off() {
    let (mut h, a, _) = live_reload_harness();
    h.stoat.live_reload = false;
    h.fake_fs().insert_file("/repo/a.rs", b"a\nB\nC\n");

    toggle_live_reload(&mut h.stoat);
    h.advance_clock(FS_WATCH_DEBOUNCE);

    assert_eq!(
        h.buffer_text(a),
        "a\nB\nC\n",
        "a write from before the toggle reloads"
    );
}

#[test]
fn turning_follow_reload_on_lands_on_the_newest_file_that_moved() {
    let (mut h, a, _) = live_reload_harness();
    h.stoat.live_reload = false;
    h.fake_fs().insert_file("/repo/a.rs", b"a\nB\nC\n");
    h.fake_fs().insert_file("/repo/b.rs", b"x\nY\nZ\n");

    toggle_follow_reload(&mut h.stoat);
    h.advance_clock(FS_WATCH_DEBOUNCE);

    assert_eq!(
        (landing(&mut h), h.buffer_text(a)),
        (
            (PathBuf::from("/repo/b.rs"), true, 2),
            "a\nB\nC\n".to_string()
        ),
        "the newest write is followed, and the older one still reloads",
    );
}

/// A session started below the repository root follows a moved file anywhere
/// in the repository, as it follows a watched write.
#[test]
fn turning_follow_reload_on_follows_a_file_outside_the_workspace_root() {
    let (mut h, _, _) = live_reload_harness();
    h.stoat.live_reload = false;
    h.stoat.active_workspace_mut().git_root = "/repo/sub".into();
    h.stoat.sync_repo_root();
    h.fake_fs().insert_file("/repo/b.rs", b"x\nY\nZ\n");

    toggle_follow_reload(&mut h.stoat);
    h.advance_clock(FS_WATCH_DEBOUNCE);

    assert_eq!(landing(&mut h), (PathBuf::from("/repo/b.rs"), true, 2));
}

/// A log moves on every line it gains, so an open log outside the repo, one
/// under an ignored directory, a file in the git directory, and an ignored
/// file are each newer than the moved working-tree file. None of them is
/// followed, and each still reloads.
#[test]
fn turning_follow_reload_on_follows_only_a_working_tree_file() {
    let (mut h, _, _) = live_reload_harness();
    h.stoat.live_reload = false;
    h.fake_fs()
        .insert_file("/repo/.stoatignore", b".logs/\nskip.rs\n");
    let others = [
        "/logs/stoat.log",
        "/repo/.logs/stoat.log",
        "/repo/.git/COMMIT_EDITMSG",
        "/repo/skip.rs",
    ];
    let ids = others.map(|path| {
        h.fake_fs().insert_file(path, b"one\n");
        h.open_file(Path::new(path));
        h.stoat
            .active_workspace()
            .buffers
            .id_for_path(Path::new(path))
            .expect("open buffer")
    });
    h.open_file(Path::new("/repo/a.rs"));
    h.fake_fs().insert_file("/repo/a.rs", b"a\nB\nC\n");
    for path in others {
        h.fake_fs().insert_file(path, b"one\ntwo\n");
    }

    toggle_follow_reload(&mut h.stoat);
    h.advance_clock(FS_WATCH_DEBOUNCE);

    assert_eq!(
        (landing(&mut h), ids.map(|id| h.buffer_text(id))),
        (
            (PathBuf::from("/repo/a.rs"), true, 2),
            ["one\ntwo\n", "one\ntwo\n", "one\ntwo\n", "one\ntwo\n"].map(String::from)
        ),
        "only the working-tree write is followed, and every moved buffer reloads",
    );
}

#[test]
fn turning_live_reload_on_with_nothing_moved_holds_no_path() {
    let (mut h, _, _) = live_reload_harness();
    h.stoat.live_reload = false;

    toggle_follow_reload(&mut h.stoat);

    assert_eq!(
        (
            h.stoat.live_reload_pending.is_empty(),
            h.stoat.live_reload_timer.is_some(),
            h.stoat.follow_pending.clone(),
            h.stoat.follow_timer.is_some()
        ),
        (true, false, None, false),
        "a toggle over files that did not move holds nothing",
    );
}

/// The pair reads on only while both modes are on, so a press while one
/// mode is on alone turns both on.
#[test]
fn follow_reload_reads_off_while_one_mode_is_on() {
    let mut h = TestHarness::default();
    h.stoat.follow_changes = true;

    toggle_follow_reload(&mut h.stoat);

    assert_eq!((h.stoat.follow_changes, h.stoat.live_reload), (true, true));
}

fn focused_view(h: &TestHarness) -> View {
    let ws = h.stoat.active_workspace();
    ws.panes.pane(ws.panes.focus()).view.clone()
}

fn set_focused_view(h: &mut TestHarness, view: View) {
    let focus = h.stoat.active_workspace().panes.focus();
    h.stoat.active_workspace_mut().panes.pane_mut(focus).view = view;
}

/// The [`follow_harness`] with an agent label in the focused pane and a
/// write to `b.rs` that waits for an editor pane. The second value is the
/// editor view that the label replaced.
fn held_write() -> (TestHarness, View) {
    let mut h = follow_harness();
    let editor = focused_view(&h);
    set_focused_view(&mut h, View::Label("agent".into()));
    watched_write(&mut h, "/repo/b.rs", FsEventKind::Modified);
    h.advance_clock(FS_WATCH_DEBOUNCE);
    (h, editor)
}

/// A write whose window closes while no editor pane has focus waits in its
/// slot, and lands once an editor pane has focus again.
#[test]
fn a_write_while_no_editor_pane_has_focus_waits_for_one() {
    let (mut h, editor) = held_write();
    assert!(!drain_followed_change(&mut h.stoat));
    assert_eq!(
        (
            h.stoat.follow_pending.clone(),
            h.stoat.follow_timer.is_some(),
            focused_view(&h),
        ),
        (
            Some(PathBuf::from("/repo/b.rs")),
            false,
            View::Label("agent".into())
        ),
        "the write waits, and the label stays",
    );

    set_focused_view(&mut h, editor);
    assert!(drain_followed_change(&mut h.stoat));
    h.settle();
    assert_eq!(
        (landing(&mut h), h.stoat.follow_pending.clone()),
        ((PathBuf::from("/repo/b.rs"), true, 1), None),
    );
}

/// A followed write over the conflict view would take the pane and its picks
/// with it, so the write waits and lands in the pane that the view gives back.
#[test]
fn a_followed_write_waits_for_the_conflict_view_to_close() {
    let mut h = follow_harness();
    h.fake_git().add_repo("/repo").conflicted_file(
        "c.rs",
        Some("base\n"),
        Some("ours\n"),
        Some("theirs\n"),
    );
    let actions: [&dyn Action; 2] = [&Conflict, &ConflictPickOurs];
    for action in actions {
        dispatch(&mut h.stoat, action);
        h.settle();
    }

    watched_write(&mut h, "/repo/b.rs", FsEventKind::Modified);
    h.advance_clock(FS_WATCH_DEBOUNCE);
    let merged = focused_editor_mut(&mut h.stoat).expect("editor").buffer_id;
    assert_eq!(
        (
            h.stoat.current_view(),
            h.buffer_text(merged),
            h.stoat.follow_pending.clone(),
        ),
        (
            Some("conflict"),
            "ours\n".to_string(),
            Some(PathBuf::from("/repo/b.rs"))
        ),
        "the view should keep the pane and its pick",
    );

    dispatch(&mut h.stoat, &CloseConflict);
    h.settle();
    assert_eq!(
        (landing(&mut h), h.stoat.follow_pending.clone()),
        ((PathBuf::from("/repo/b.rs"), true, 1), None),
        "the write should land once the view closes",
    );
}

/// A later write replaces the held path and opens a window of its own. The
/// write waits for that window even when an editor pane has focus.
#[test]
fn a_write_during_the_hold_replaces_the_held_path() {
    let (mut h, editor) = held_write();
    h.fake_fs().insert_file("/repo/c.rs", b"c\n");
    watched_write(&mut h, "/repo/c.rs", FsEventKind::Created);
    set_focused_view(&mut h, editor);
    h.settle();
    assert_eq!(
        (
            h.stoat.follow_pending.clone(),
            h.stoat.follow_timer.is_some(),
            landing(&mut h),
        ),
        (
            Some(PathBuf::from("/repo/c.rs")),
            true,
            (PathBuf::from("/repo/a.rs"), false, 0)
        ),
        "the write waits for its window",
    );

    h.advance_clock(FS_WATCH_DEBOUNCE);
    assert_eq!(landing(&mut h).0, PathBuf::from("/repo/c.rs"));
}

/// The paths of the focused changes view's excerpts and of its focused
/// excerpt.
fn stack_files(h: &TestHarness) -> (Vec<String>, Option<String>) {
    let state = h
        .stoat
        .active_workspace()
        .focused_diff_changes()
        .expect("a changes view has focus");
    (
        state.excerpts.iter().map(|e| e.rel_path.clone()).collect(),
        state.focused_excerpt().map(|e| e.rel_path.clone()),
    )
}

/// A followed write over a changes view re-reads the written file and
/// focuses its excerpt with the cursor on the change, and the changes view
/// keeps the pane.
#[test]
fn a_followed_write_in_a_changes_view_focuses_the_files_excerpt() {
    let mut h = follow_harness();
    h.cover_with_diff_changes(false);
    h.settle();
    h.fake_fs().insert_file("/repo/b.rs", b"x\nY\nZ\n");

    assert!(follow_change_now(&mut h.stoat, Path::new("/repo/b.rs")));
    h.run_until_parked();
    pump_auto_reload_install(&mut h.stoat);
    h.settle();

    assert_eq!(
        (
            stack_files(&h).1,
            landing(&mut h),
            h.stoat.follow_pending.clone()
        ),
        (
            Some("b.rs".to_string()),
            (PathBuf::from("/repo/b.rs"), true, 2),
            None
        ),
    );
}

/// A followed write of a file the changes view does not list opens the file
/// as a buffer no pane shows, so its diff map lists it, and its new excerpt
/// takes the focus on its first shown row.
#[test]
fn a_followed_write_of_an_unlisted_file_in_a_changes_view_opens_its_excerpt() {
    let mut h = follow_harness();
    h.fake_git().add_repo("/repo").head_file("c.rs", "c\n");
    h.fake_fs().insert_file("/repo/c.rs", b"C\n");
    h.cover_with_diff_changes(false);
    h.settle();

    assert!(follow_change_now(&mut h.stoat, Path::new("/repo/c.rs")));
    h.settle();

    assert_eq!(
        (stack_files(&h), landing(&mut h)),
        (
            (
                vec!["a.rs".to_string(), "b.rs".to_string(), "c.rs".to_string()],
                Some("c.rs".to_string())
            ),
            (PathBuf::from("/repo/c.rs"), true, 0),
        ),
    );
}

/// A followed write in the tab in front of a changes view moves the cursor of
/// the file's excerpt too. The stack alone places the rows of that excerpt.
#[test]
fn a_followed_write_behind_a_tab_moves_no_row_of_the_changes_view() {
    let long = Path::new("/repo/long.txt");
    let frames = [Written::InTheChangesView, Written::BelowTheChangesViewsRows].map(|at| {
        let mut h = narrow_follow_harness(at);
        dispatch(&mut h.stoat, &NewTab);
        h.open_file(Path::new("/repo/a.txt"));
        h.fake_fs()
            .insert_file(long, long_text(12..17, "WRITTEN\n"));
        assert!(follow_change_now(&mut h.stoat, long));
        h.settle();

        dispatch(&mut h.stoat, &PrevTab);
        h.settle();
        let state = h
            .stoat
            .active_workspace_mut()
            .focused_diff_changes_mut()
            .expect("a changes view has focus");
        state.scroll = (state.excerpts[1].top + 6).saturating_sub(state.viewport_rows);
        [h.render_composited(), h.render_composited()]
    });
    for [first, second] in frames {
        assert_eq!(first, second);
    }
}

#[test]
fn turning_follow_off_drops_a_held_write() {
    let (mut h, editor) = held_write();
    toggle_follow_changes(&mut h.stoat);
    set_focused_view(&mut h, editor);
    assert_eq!(
        (
            h.stoat.follow_pending.clone(),
            drain_followed_change(&mut h.stoat)
        ),
        (None, false),
    );
}

#[test]
fn a_watched_write_reloads_every_open_buffer_in_place() {
    let (mut h, a, b) = live_reload_harness();
    h.fake_fs().insert_file("/repo/a.rs", b"a\nB\nC\n");
    h.fake_fs().insert_file("/repo/b.rs", b"x\nY\nZ\n");
    watched_write(&mut h, "/repo/a.rs", FsEventKind::Modified);
    watched_write(&mut h, "/repo/b.rs", FsEventKind::Modified);
    h.advance_clock(FS_WATCH_DEBOUNCE);

    assert_eq!(
        (
            landing(&mut h),
            h.buffer_text(a),
            h.buffer_text(b),
            editor::focused_dirty(&h.stoat)
        ),
        (
            (PathBuf::from("/repo/a.rs"), false, 0),
            "a\nB\nC\n".to_string(),
            "x\nY\nZ\n".to_string(),
            false
        ),
        "both buffers reload clean, and the pane, view, and cursor stay put",
    );
}

/// One write waits for its window at the switch, and the other comes behind the
/// second workspace.
#[test]
fn live_reload_reads_what_changed_behind_another_workspace() {
    let mut h = changed_repo();
    let [a, b] =
        ["a.txt", "b.txt"].map(|name| open_plain(&mut h, Path::new("/repo"), name, b"before\n"));
    h.stoat.live_reload = true;
    let (home, away) = second_workspace(&mut h);

    h.fake_fs().insert_file("/repo/a.txt", "after\n");
    watched_write(&mut h, "/repo/a.txt", FsEventKind::Modified);
    switch_active_workspace(&mut h.stoat, away);
    let left = (
        h.stoat.live_reload_timer.is_some(),
        h.stoat.live_reload_pending.len(),
    );
    h.fake_fs().insert_file("/repo/b.txt", "after\n");
    watched_write(&mut h, "/repo/b.txt", FsEventKind::Modified);
    h.advance_clock(FS_WATCH_DEBOUNCE);

    switch_active_workspace(&mut h.stoat, home);
    debounce::drain_fs_watch_events(&mut h.stoat);
    h.advance_clock(FS_WATCH_DEBOUNCE);

    assert_eq!(
        (left, [a, b].map(|id| h.buffer_text(id))),
        ((false, 0), ["after\n"; 2].map(String::from)),
    );
}

/// No event tells which files differ in the tree that came back.
#[test]
fn live_reload_reads_the_open_files_of_a_tree_that_came_back() {
    let cases = [(true, false), (true, true), (false, false)];
    let texts = cases.map(|(live_reload, behind)| {
        let mut h = changed_repo();
        let id = open_plain(&mut h, Path::new("/repo"), "a.txt", b"before\n");
        h.stoat.live_reload = live_reload;
        let (home, away) = second_workspace(&mut h);
        if behind {
            switch_active_workspace(&mut h.stoat, away);
        }

        h.fake_fs().insert_file("/repo/a.txt", "after\n");
        watched_write(&mut h, "/repo", FsEventKind::Removed);
        if behind {
            switch_active_workspace(&mut h.stoat, home);
        }
        h.advance_clock(app::REPO_RETRY);
        h.advance_clock(FS_WATCH_DEBOUNCE);
        h.buffer_text(id)
    });

    assert_eq!(texts, ["after\n", "after\n", "before\n"].map(String::from));
}

#[test]
fn live_reload_leaves_a_last_line_cursor_put() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/live-reload-tail");
    let id = open_plain(&mut h, &root, "log.txt", b"aaa\nbbb\nccc");
    h.stoat.live_reload = true;
    dispatch(&mut h.stoat, &MoveDown);
    dispatch(&mut h.stoat, &MoveDown);

    h.fake_fs()
        .insert_file(root.join("log.txt"), b"aaa\nbbb\nccc\nddd\n");
    watched_write(&mut h, "/live-reload-tail/log.txt", FsEventKind::Modified);
    h.advance_clock(FS_WATCH_DEBOUNCE);

    assert_eq!(
        (h.buffer_text(id), focused_cursor_row(&mut h)),
        ("aaa\nbbb\nccc\nddd\n".to_string(), 2),
        "a live reload leaves a last-line cursor where it was, unlike a tail",
    );
}

#[test]
fn live_reload_skips_a_dirty_buffer() {
    let (mut h, a, _) = live_reload_harness();
    h.stoat
        .active_workspace()
        .buffers
        .get(a)
        .expect("buffer")
        .write()
        .expect("poisoned")
        .edit(0..0, "x");
    h.fake_fs().insert_file("/repo/a.rs", b"a\nB\nC\n");
    watched_write(&mut h, "/repo/a.rs", FsEventKind::Modified);
    h.advance_clock(FS_WATCH_DEBOUNCE);

    assert_eq!(
        h.buffer_text(a),
        "xa\nB\nc\n",
        "the unsaved edit survives the write"
    );
}

#[test]
fn live_reload_holds_only_open_buffers_while_on() {
    let (mut h, _, _) = live_reload_harness();
    h.fake_fs().insert_file("/repo/c.rs", b"new\n");
    watched_write(&mut h, "/repo/c.rs", FsEventKind::Created);
    h.stoat.live_reload = false;
    watched_write(&mut h, "/repo/a.rs", FsEventKind::Modified);

    assert_eq!(
        (
            h.stoat.live_reload_pending.is_empty(),
            h.stoat.live_reload_timer.is_some()
        ),
        (true, false),
        "a file with no buffer, and any write while off, holds nothing",
    );
}

#[test]
fn a_write_during_a_read_is_held_for_the_next_window() {
    let (mut h, a, _) = live_reload_harness();
    h.fake_fs().insert_file("/repo/a.rs", b"a\nB\nC\n");
    assert!(
        stat_and_read_buffer(
            &mut h.stoat,
            a,
            Path::new("/repo/a.rs"),
            AutoReloadMode::Off
        ),
        "the first write starts a read",
    );

    h.fake_fs().insert_file("/repo/a.rs", b"a\nB\nD\n");
    watched_write(&mut h, "/repo/a.rs", FsEventKind::Modified);
    h.advance_clock(FS_WATCH_DEBOUNCE);
    assert_eq!(
        h.stoat.live_reload_pending,
        HashSet::from([PathBuf::from("/repo/a.rs")]),
        "the path waits out another window while the first read is out",
    );

    h.advance_clock(FS_WATCH_DEBOUNCE);
    assert_eq!(
        (h.buffer_text(a), h.stoat.live_reload_pending.is_empty()),
        ("a\nB\nD\n".to_string(), true),
        "the next window reads the second write",
    );
}

#[test]
fn follow_and_live_reload_share_a_burst() {
    let (mut h, a, _) = live_reload_harness();
    h.stoat.follow_changes = true;
    h.fake_fs().insert_file("/repo/a.rs", b"a\nB\nC\n");
    h.fake_fs().insert_file("/repo/b.rs", b"x\nY\nZ\n");
    watched_write(&mut h, "/repo/a.rs", FsEventKind::Modified);
    watched_write(&mut h, "/repo/b.rs", FsEventKind::Modified);
    h.advance_clock(FS_WATCH_DEBOUNCE);
    h.advance_clock(FS_WATCH_DEBOUNCE);

    assert_eq!(
        (landing(&mut h), h.buffer_text(a)),
        (
            (PathBuf::from("/repo/b.rs"), true, 2),
            "a\nB\nC\n".to_string()
        ),
        "follow lands the last write, and live reload reloads the other in place",
    );
}

#[test]
fn live_reload_toggles_and_drops_the_held_writes() {
    let (mut h, a, _) = live_reload_harness();
    h.stoat.live_reload = false;

    dispatch(&mut h.stoat, &LiveReload);
    assert_eq!(
        (h.stoat.live_reload, h.stoat.pending_message.as_deref()),
        (true, Some("live reload on")),
    );

    h.fake_fs().insert_file("/repo/a.rs", b"a\nB\nC\n");
    watched_write(&mut h, "/repo/a.rs", FsEventKind::Modified);
    toggle_live_reload(&mut h.stoat);
    assert_eq!(
        (
            h.stoat.live_reload,
            h.stoat.live_reload_pending.is_empty(),
            h.stoat.live_reload_timer.is_some(),
            h.stoat.pending_message.as_deref()
        ),
        (false, true, false, Some("live reload off")),
        "turning live reload off drops the write still in its window",
    );

    h.advance_clock(FS_WATCH_DEBOUNCE);
    assert_eq!(
        h.buffer_text(a),
        "a\nB\nc\n",
        "no buffer reloads after the reader stops it"
    );
}

#[test]
fn pump_auto_reload_ignores_unflagged_buffers() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/auto-reload-unflagged");
    let path = root.join("log.txt");
    h.fake_fs().insert_file(&path, b"line1\n");
    h.stoat.active_workspace_mut().git_root = root;
    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();
    let id = focused_editor_mut(&mut h.stoat).expect("editor").buffer_id;
    ensure_auto_reload_poll(&mut h.stoat);

    h.fake_fs().insert_file(&path, b"line1\nline2\n");
    pump_poll(&mut h);

    assert_eq!(
        h.buffer_text(id),
        "line1\n",
        "an unflagged buffer is never reloaded"
    );
}

#[test]
fn pump_auto_reload_disarms_when_no_buffer_is_flagged() {
    let mut h = TestHarness::default();
    ensure_auto_reload_poll(&mut h.stoat);
    assert!(h.stoat.auto_reload_poll.is_some(), "poll armed");

    pump_poll(&mut h);

    assert!(
        h.stoat.auto_reload_poll.is_none(),
        "the pump drops the poll task when no buffer is flagged"
    );
}

#[test]
fn open_log_buffer_flags_auto_reload_and_tails() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/logs-open");
    let path = root.join("headless-stoat-1.log");
    h.fake_fs().insert_file(&path, b"line1\nline2\nline3\n");
    h.stoat.active_workspace_mut().git_root = root;

    assert_eq!(open_log_buffer(&mut h.stoat, &path), UpdateEffect::Redraw);

    let id = focused_editor_mut(&mut h.stoat).expect("editor").buffer_id;
    let flagged = h
        .stoat
        .active_workspace()
        .buffers
        .auto_reload_paths()
        .iter()
        .any(|(fid, _, _)| *fid == id);
    assert!(flagged, "the log buffer is flagged auto-reload");
    assert!(h.stoat.auto_reload_poll.is_some(), "the poll is armed");
    assert_eq!(
        focused_cursor_row(&mut h),
        3,
        "the cursor tails the last line"
    );
}

#[test]
fn open_log_buffer_tails_a_large_log() {
    let mut h = TestHarness::default();
    let path = h.write_file("headless-stoat-1.log", &large_text("last"));
    open_log_buffer(&mut h.stoat, &path);

    let id = h.stoat.focused_editor_ids().expect("the log is open").1;
    let buffers = &h.stoat.active_workspace().buffers;
    assert_eq!(
        (buffers.auto_reload_mode(id), focused_cursor_row(&mut h)),
        (AutoReloadMode::Tail, LARGE_TEXT_ROWS + 1),
    );
}

#[test]
fn open_log_buffer_reports_a_missing_log_file() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/logs-missing");
    let path = root.join("headless-stoat-1.log");
    h.stoat.active_workspace_mut().git_root = root;

    assert_eq!(open_log_buffer(&mut h.stoat, &path), UpdateEffect::Redraw);

    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("no log file for this session; started with --log-stderr?")
    );
    assert!(
        h.stoat.auto_reload_poll.is_none(),
        "no poll is armed for a missing log"
    );
    assert!(
        h.stoat
            .active_workspace()
            .buffers
            .id_for_path(&path)
            .is_none(),
        "no buffer is opened for a missing log"
    );
}

/// Open `name` (seeded with `seed`) under `root` and return its clean,
/// unflagged buffer id.
fn open_plain(h: &mut TestHarness, root: &Path, name: &str, seed: &[u8]) -> BufferId {
    let path = root.join(name);
    h.fake_fs().insert_file(&path, seed);
    h.stoat.active_workspace_mut().git_root = root.to_path_buf();
    dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    // A `.gz` name reads on the pool, and the run loop is what installs it.
    buffer_lifecycle::install_pending_opens(&mut h.stoat);
    focused_editor_mut(&mut h.stoat).expect("editor").buffer_id
}

fn is_flagged(h: &TestHarness, id: BufferId) -> bool {
    h.stoat
        .active_workspace()
        .buffers
        .auto_reload_paths()
        .iter()
        .any(|(fid, _, _)| *fid == id)
}

#[test]
fn set_buffer_auto_reload_on_flags_and_arms() {
    let mut h = TestHarness::default();
    let id = open_plain(&mut h, &PathBuf::from("/ar-on"), "a.txt", b"x\n");

    assert_eq!(
        set_buffer_auto_reload(&mut h.stoat, "on"),
        UpdateEffect::Redraw
    );

    assert!(is_flagged(&h, id), "the focused buffer is flagged");
    assert!(h.stoat.auto_reload_poll.is_some(), "the poll is armed");
    assert_eq!(h.stoat.pending_message.as_deref(), Some("auto-reload on"));
}

#[test]
fn set_buffer_auto_reload_off_clears_and_pump_disarms() {
    let mut h = TestHarness::default();
    let id = open_plain(&mut h, &PathBuf::from("/ar-off"), "a.txt", b"x\n");
    set_buffer_auto_reload(&mut h.stoat, "on");

    assert_eq!(
        set_buffer_auto_reload(&mut h.stoat, "OFF"),
        UpdateEffect::Redraw
    );
    assert!(!is_flagged(&h, id), "the flag is cleared");
    assert_eq!(h.stoat.pending_message.as_deref(), Some("auto-reload off"));

    pump_poll(&mut h);
    assert!(
        h.stoat.auto_reload_poll.is_none(),
        "the pump drops the poll after the last flag clears"
    );
}

#[test]
fn set_buffer_auto_reload_rejects_a_bogus_argument() {
    let mut h = TestHarness::default();
    let id = open_plain(&mut h, &PathBuf::from("/ar-bogus"), "a.txt", b"x\n");

    assert_eq!(
        set_buffer_auto_reload(&mut h.stoat, "maybe"),
        UpdateEffect::Redraw
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("auto-reload: expected on, off, or follow")
    );
    assert!(!is_flagged(&h, id), "no flag changed");
    assert!(h.stoat.auto_reload_poll.is_none(), "no poll armed");
}

#[test]
fn set_buffer_auto_reload_on_rejects_a_scratch_buffer() {
    let mut h = TestHarness::default();

    assert_eq!(
        set_buffer_auto_reload(&mut h.stoat, "on"),
        UpdateEffect::Redraw
    );

    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("buffer has no file to reload")
    );
    assert!(
        h.stoat.auto_reload_poll.is_none(),
        "no poll armed for a scratch buffer"
    );
}

#[test]
fn reload_replaces_a_clean_buffer_and_advances_the_mtime() {
    let mut h = TestHarness::default();
    let path = Path::new("/reload-clean").join("a.txt");
    let id = open_plain(&mut h, Path::new("/reload-clean"), "a.txt", b"old\n");
    let before = h.stoat.active_workspace().buffers.disk_mtime(id);

    h.fake_fs().insert_file(&path, b"new\n");
    let effect = reload_focused(&mut h.stoat, false);

    assert_eq!(effect, UpdateEffect::Redraw);
    assert_eq!(h.buffer_text(id), "new\n");
    assert!(
        !editor::focused_dirty(&h.stoat),
        "a reloaded buffer is clean"
    );
    assert!(
        h.stoat.active_workspace().buffers.disk_mtime(id) > before,
        "the reload records the advanced disk mtime",
    );
}

/// `:reload` reads a gzip file as the text it holds, as the open did, and
/// records the file's new length on disk.
#[test]
fn reload_decompresses_a_gzip_file() {
    let mut h = TestHarness::default();
    let root = Path::new("/reload-gzip");
    let id = open_plain(&mut h, root, "a.txt.gz", &test_harness::gzip(b"old text\n"));

    let gz = test_harness::gzip(b"new\n");
    h.fake_fs().insert_file(root.join("a.txt.gz"), &gz);
    reload_focused(&mut h.stoat, false);

    assert_eq!(
        (
            h.buffer_text(id),
            h.stoat.active_workspace().buffers.disk_len(id),
        ),
        ("new\n".to_string(), Some(gz.len() as u64))
    );
}

#[test]
fn reload_on_unchanged_disk_reports_up_to_date() {
    let mut h = TestHarness::default();
    let id = open_plain(&mut h, Path::new("/reload-same"), "a.txt", b"same\n");

    let effect = reload_focused(&mut h.stoat, false);

    assert_eq!(effect, UpdateEffect::Redraw);
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("already up to date")
    );
    assert_eq!(h.buffer_text(id), "same\n");
}

#[test]
fn reload_unforced_refuses_a_dirty_buffer() {
    let mut h = TestHarness::default();
    open_edited(&mut h, Path::new("/reload-dirty"), "a.txt", b"disk\n");
    let id = focused_editor_mut(&mut h.stoat).expect("editor").buffer_id;

    let effect = reload_focused(&mut h.stoat, false);

    assert_eq!(effect, UpdateEffect::Redraw);
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("unsaved changes; :reload! discards them"),
    );
    assert_eq!(
        h.buffer_text(id),
        "edited disk\n",
        "the unsaved edits survive"
    );
    assert!(editor::focused_dirty(&h.stoat), "the buffer stays dirty");
}

#[test]
fn reload_forced_discards_edits_and_reloads() {
    let mut h = TestHarness::default();
    let path = open_edited(&mut h, Path::new("/reload-force"), "a.txt", b"disk\n");
    let id = focused_editor_mut(&mut h.stoat).expect("editor").buffer_id;
    h.fake_fs().insert_file(&path, b"changed\n");

    let effect = reload_focused(&mut h.stoat, true);

    assert_eq!(effect, UpdateEffect::Redraw);
    assert_eq!(h.buffer_text(id), "changed\n");
    assert!(
        !editor::focused_dirty(&h.stoat),
        "the forced reload clears the dirty flag"
    );
}

#[test]
fn reload_reports_a_file_missing_on_disk() {
    let mut h = TestHarness::default();
    let path = Path::new("/reload-gone").join("a.txt");
    let id = open_plain(&mut h, Path::new("/reload-gone"), "a.txt", b"content\n");

    h.fake_fs().remove_file(&path).expect("remove");
    let effect = reload_focused(&mut h.stoat, false);

    assert_eq!(effect, UpdateEffect::Redraw);
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("file no longer exists on disk"),
    );
    assert_eq!(
        h.buffer_text(id),
        "content\n",
        "the buffer keeps its content"
    );
}

#[test]
fn reload_rejects_a_scratch_buffer() {
    let mut h = TestHarness::default();

    let effect = reload_focused(&mut h.stoat, false);

    assert_eq!(effect, UpdateEffect::Redraw);
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("buffer has no file to reload"),
    );
}

fn buffer_dirty(h: &TestHarness, id: BufferId) -> bool {
    h.stoat
        .active_workspace()
        .buffers
        .get(id)
        .expect("buffer")
        .read()
        .expect("poisoned")
        .dirty
}

#[test]
fn reload_all_unforced_reloads_clean_skips_dirty_reports_missing() {
    let mut h = TestHarness::default();
    let root = Path::new("/reload-all");
    let clean = root.join("clean.txt");
    let gone = root.join("gone.txt");
    let clean_id = open_plain(&mut h, root, "clean.txt", b"aaa\n");
    open_edited(&mut h, root, "dirty.txt", b"bbb\n");
    let dirty_id = focused_editor_mut(&mut h.stoat).expect("editor").buffer_id;
    let gone_id = open_plain(&mut h, root, "gone.txt", b"ccc\n");

    h.fake_fs().insert_file(&clean, b"AAA\n");
    h.fake_fs().remove_file(&gone).expect("remove");

    let effect = reload_all(&mut h.stoat, false);

    assert_eq!(effect, UpdateEffect::Redraw);
    assert_eq!(h.buffer_text(clean_id), "AAA\n", "the clean buffer reloads");
    assert_eq!(
        h.buffer_text(dirty_id),
        "edited bbb\n",
        "the dirty buffer keeps its edits",
    );
    assert_eq!(
        h.buffer_text(gone_id),
        "ccc\n",
        "the missing buffer keeps its content",
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("reloaded 1; 1 unsaved skipped (:reload-all! discards); 1 missing on disk"),
    );
}

#[test]
fn reload_all_forced_replaces_dirty_and_still_reports_missing() {
    let mut h = TestHarness::default();
    let root = Path::new("/reload-all-force");
    let dirty = root.join("dirty.txt");
    let gone = root.join("gone.txt");
    open_edited(&mut h, root, "dirty.txt", b"bbb\n");
    let dirty_id = focused_editor_mut(&mut h.stoat).expect("editor").buffer_id;
    let gone_id = open_plain(&mut h, root, "gone.txt", b"ccc\n");

    h.fake_fs().insert_file(&dirty, b"BBB\n");
    h.fake_fs().remove_file(&gone).expect("remove");

    let effect = reload_all(&mut h.stoat, true);

    assert_eq!(effect, UpdateEffect::Redraw);
    assert_eq!(
        h.buffer_text(dirty_id),
        "BBB\n",
        "the forced reload replaces the dirty buffer",
    );
    assert!(
        !buffer_dirty(&h, dirty_id),
        "the forced reload clears the dirty flag",
    );
    assert_eq!(
        h.buffer_text(gone_id),
        "ccc\n",
        "the missing buffer keeps its content",
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("reloaded 1; 1 missing on disk"),
    );
}

/// The forced form reads every buffer back, so it discards an unsaved edit
/// even when nothing rewrote the file under it.
#[test]
fn reload_all_forced_discards_an_edit_over_an_unmoved_file() {
    let mut h = TestHarness::default();
    open_edited(&mut h, Path::new("/reload-all-unmoved"), "a.txt", b"aaa\n");
    let id = focused_editor_mut(&mut h.stoat).expect("editor").buffer_id;

    reload_all(&mut h.stoat, true);

    assert_eq!(
        (
            h.buffer_text(id),
            buffer_dirty(&h, id),
            h.stoat.pending_message.as_deref()
        ),
        ("aaa\n".to_string(), false, Some("reloaded 1")),
        "the buffer holds the file's text again, clean",
    );
}

#[test]
fn reload_all_reports_up_to_date_when_nothing_changed() {
    let mut h = TestHarness::default();
    let root = Path::new("/reload-all-same");
    open_plain(&mut h, root, "a.txt", b"aaa\n");
    open_plain(&mut h, root, "b.txt", b"bbb\n");

    let effect = reload_all(&mut h.stoat, false);

    assert_eq!(effect, UpdateEffect::Redraw);
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("all files up to date"),
    );
}

/// A commit that no watcher event reported leaves the diff maps and the
/// tally on the tree before it, so a reload re-reads git with the buffers.
#[test]
fn reload_all_re_reads_the_git_state() {
    let mut h = changed_repo();
    h.stoat.set_diff_warm_auto(true);
    h.open_file(Path::new("/repo/a.rs"));
    h.settle_diff_jobs();
    h.stoat.active_workspace_mut().diff_warmed = true;

    let id = h.stoat.focused_editor_ids().expect("focused editor").1;
    let git_reads = |h: &TestHarness| {
        let ws = h.stoat.active_workspace();
        (ws.diff_map_current(id), ws.tally_pending(), ws.diff_warmed)
    };
    assert_eq!(git_reads(&h), (true, false, true), "the settled repository");

    reload_all(&mut h.stoat, false);
    assert_eq!(
        git_reads(&h),
        (false, true, false),
        "the map, the tally, and the warm each owe a fresh read",
    );
}

/// With no file open, a reload still re-reads git for the status bar's
/// repository tally.
#[test]
fn reload_all_with_no_open_file_re_reads_the_git_state() {
    let mut h = changed_repo();
    h.stoat.set_diff_warm_auto(true);
    h.settle_diff_jobs();
    h.stoat.active_workspace_mut().diff_warmed = true;
    assert!(
        !h.stoat.active_workspace().tally_pending(),
        "the tally landed"
    );

    reload_all(&mut h.stoat, false);
    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            h.stoat.pending_message.as_deref(),
            ws.tally_pending(),
            ws.diff_warmed
        ),
        (Some("no files to reload"), true, false),
    );
}

#[test]
fn space_r_discards_unsaved_edits_and_returns_to_normal() {
    let mut h = TestHarness::default();
    let path = open_edited(&mut h, Path::new("/space-r"), "a.txt", b"before\n");
    let id = focused_editor_mut(&mut h.stoat).expect("editor").buffer_id;

    h.fake_fs().insert_file(&path, b"after\n");
    h.type_keys("space r");

    assert_eq!(
        h.buffer_text(id),
        "after\n",
        "space r discards the unsaved edit and reloads the buffer from disk",
    );
    assert_eq!(
        h.stoat.focused_mode(),
        "normal",
        "space r returns to normal mode",
    );
}

#[test]
fn set_buffer_auto_reload_follow_twice_toggles_off() {
    let mut h = TestHarness::default();
    let id = open_plain(&mut h, &PathBuf::from("/ar-follow"), "a.txt", b"x\n");

    assert_eq!(
        set_buffer_auto_reload(&mut h.stoat, "follow"),
        UpdateEffect::Redraw
    );
    assert!(is_flagged(&h, id), "follow flags the buffer");
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("auto-reload follow")
    );

    assert_eq!(
        set_buffer_auto_reload(&mut h.stoat, "follow"),
        UpdateEffect::Redraw
    );
    assert!(!is_flagged(&h, id), "a second follow unflags the buffer");
    assert_eq!(h.stoat.pending_message.as_deref(), Some("auto-reload off"));
}

#[test]
fn set_buffer_auto_reload_follow_rejects_a_scratch_buffer() {
    let mut h = TestHarness::default();

    assert_eq!(
        set_buffer_auto_reload(&mut h.stoat, "follow"),
        UpdateEffect::Redraw
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("buffer has no file to reload")
    );
    assert!(
        h.stoat.auto_reload_poll.is_none(),
        "no poll armed for a scratch buffer"
    );
}

#[test]
fn set_auto_reload_config_flips_the_setting_both_ways() {
    let mut h = TestHarness::default();

    assert_eq!(
        set_auto_reload_config(&mut h.stoat, "off"),
        UpdateEffect::Redraw
    );
    assert_eq!(h.stoat.settings.config_auto_reload, Some(false));
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("auto-reload-config off")
    );

    assert_eq!(
        set_auto_reload_config(&mut h.stoat, "ON"),
        UpdateEffect::Redraw
    );
    assert_eq!(h.stoat.settings.config_auto_reload, Some(true));
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("auto-reload-config on")
    );
}

#[test]
fn set_auto_reload_config_rejects_a_bogus_argument() {
    let mut h = TestHarness::default();
    let before = h.stoat.settings.config_auto_reload;

    assert_eq!(
        set_auto_reload_config(&mut h.stoat, "sometimes"),
        UpdateEffect::Redraw
    );

    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("auto-reload-config: expected on or off")
    );
    assert_eq!(
        h.stoat.settings.config_auto_reload, before,
        "a bad argument leaves the setting untouched"
    );
}

#[test]
fn reloading_a_crlf_file_keeps_the_buffer_in_lf() {
    // `:e` re-reads from disk straight into the buffer, so it needs the
    // same normalization the open path does.
    let mut h = TestHarness::default();
    let root = PathBuf::from("/crlf-reload");
    let path = root.join("a.rs");
    h.fake_fs().insert_file(&path, b"one\r\ntwo\r\n");
    h.stoat.active_workspace_mut().git_root = root;
    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();
    h.fake_fs().insert_file(&path, b"one\r\ntwo\r\nthree\r\n");

    reload_focused(&mut h.stoat, true);
    h.settle();

    let id = focused_editor_mut(&mut h.stoat).expect("editor").buffer_id;
    assert_eq!(h.buffer_text(id), "one\ntwo\nthree\n");
}

#[test]
fn open_logs_reports_a_stoatty_target_outside_stoatty() {
    let mut h = TestHarness::default();

    assert_eq!(
        open_logs(&mut h.stoat, Some("stoatty")),
        UpdateEffect::Redraw
    );

    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("logs: not running inside stoatty"),
    );
    assert!(
        h.stoat.auto_reload_poll.is_none(),
        "no poll is armed when nothing opened"
    );
}

#[test]
fn open_logs_reports_an_unknown_target() {
    let mut h = TestHarness::default();

    assert_eq!(open_logs(&mut h.stoat, Some("x")), UpdateEffect::Redraw);

    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("logs: expected stoat or stoatty"),
    );
    assert!(
        h.stoat.auto_reload_poll.is_none(),
        "no poll is armed when nothing opened"
    );
}

#[test]
fn open_logs_opens_the_session_log() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/logs-session");
    let path = root.join("headless-stoat-1.log");
    h.fake_fs().insert_file(&path, b"line1\nline2\n");
    h.stoat.active_workspace_mut().git_root = root;
    h.stoat.set_session_log(path.clone());

    assert_eq!(open_logs(&mut h.stoat, None), UpdateEffect::Redraw);

    let id = focused_editor_mut(&mut h.stoat).expect("editor").buffer_id;
    assert_eq!(
        h.stoat.active_workspace().buffers.id_for_path(&path),
        Some(id),
        "the focused buffer is the session log",
    );
}

/// A read whose buffer moved while it ran is dropped, not applied.
///
/// The comparison happens on the pool against the text the buffer held
/// when the stat fired. An edit landing before the result does means the
/// spans it carries name text that has since moved, and applying them
/// would splice the file into the wrong place.
#[test]
fn a_reload_whose_buffer_moved_under_it_is_dropped() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/auto-reload-raced");
    let (path, id) = open_auto_reload(&mut h, &root, "log.txt", b"line1\n");

    h.fake_fs().insert_file(&path, b"line1\nline2\n");
    pump_auto_reload(&mut h.stoat);
    h.run_until_parked();

    // The user types while the read is out, which is what moves the
    // version the comparison was made against.
    {
        let buffer = h
            .stoat
            .active_workspace()
            .buffers
            .get(id)
            .expect("the buffer is open");
        let mut guard = buffer.write().expect("buffer poisoned");
        guard.edit(0..0, "typed\n");
    }

    assert!(
        !pump_auto_reload_install(&mut h.stoat),
        "the result answers a buffer that has since moved",
    );
    assert_eq!(
        h.buffer_text(id),
        "typed\nline1\n",
        "so the edit stands and the file's line never landed",
    );

    // The next poll reads again, against what the buffer holds now.
    h.stoat
        .active_workspace_mut()
        .buffers
        .get(id)
        .expect("the buffer is open")
        .write()
        .expect("buffer poisoned")
        .mark_clean();
    assert!(pump_poll(&mut h), "the poll after it reloads for real");
    assert_eq!(
        h.buffer_text(id),
        "line1\nline2\n",
        "and the file replaces what the buffer held",
    );
}
