use std::path::{Path, PathBuf};
use stoat::{
    EventLoop,
    action_handlers::{commits, dispatch, movement},
    app::{Stoat, UpdateEffect, focused_editor_mut},
    buffer::BufferId,
    buffer_lifecycle::{
        OPEN_SYNC_MAX_BYTES, defer_excerpt_open, install_pending_opens, open_buffer_unshown,
        open_file, open_file_in_pane, open_file_now, show_revision, show_scratch_with_text,
    },
    buffer_registry::{OpenOrigin, ReadOnly},
    conflict_session,
    diff_changes::{self, DiffChangesState},
    file_content::OpenContent,
    host::FsHost,
    jumplist,
    pane::View,
    test_harness,
    test_harness::{TestHarness, editor},
    window::MAIN_WINDOW,
    workspace::view_kind,
};
use stoat_action::{
    Action, CloseAllBuffers, CloseBuffer, CloseDiffChanges, CloseOtherBuffers, Conflict,
    DiffChanges, DiffFiles, FocusLeft, FocusRight, ForceCloseAllBuffers, ForceCloseBuffer,
    ForceCloseOtherBuffers, GotoLastAccessed, GotoNextChange, GotoTab, JumpBackward, JumpForward,
    MovePaneLeft, NewBuffer, NewTab, OpenBuffer, OpenCommits, OpenFile, OpenJumplistPicker,
    OpenRun, Quit, SaveBuffer, SaveSelection, SendPaneNextWindow, SetMark, SpawnClaude, SplitRight,
    ToggleTab,
};
use stoat_text::LineEnding;

fn focused_buffer_id(stoat: &mut Stoat) -> BufferId {
    focused_editor_mut(stoat).expect("editor").buffer_id
}

fn open_path(h: &mut TestHarness, content: &[u8]) -> (PathBuf, BufferId) {
    let root = PathBuf::from("/close-test");
    let path = root.join("file.txt");
    h.fake_fs().insert_file(&path, content);
    h.stoat.active_workspace_mut().git_root = root;
    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();
    let buffer_id = focused_editor_mut(&mut h.stoat).expect("editor").buffer_id;
    (path, buffer_id)
}

/// A revision shows a file's text at a commit in the focused pane, in a
/// read-only buffer with no path that takes the file's language. Its line
/// endings read as LF, as an open's do. The tab names the file and the
/// commit, a save refuses and names the commit, and the jump back returns
/// to the file.
#[test]
fn show_revision_shows_a_commit_read_only_and_jumps_back() {
    let mut h = TestHarness::default();
    let path = PathBuf::from("/repo/a.rs");
    h.fake_fs().insert_file(&path, b"fn two() {}\n");
    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();
    let file = focused_buffer_id(&mut h.stoat);

    let revision = show_revision(&mut h.stoat, &path, "a1b2c3d4e5", "fn one() {}\r\n");
    let shown = {
        let ws = h.stoat.active_workspace();
        let text = ws.buffers.get(revision).map(|buffer| {
            let buffer = buffer.read().expect("buffer");
            buffer.snapshot.visible_text.to_string()
        });
        (
            text,
            ws.buffers.language_for(revision).map(|lang| lang.name),
            ws.buffers.read_only(revision),
            ws.buffers.path_for(revision).map(Path::to_path_buf),
            ws.tab_title(0),
        )
    };
    let focused = focused_buffer_id(&mut h.stoat);
    dispatch(&mut h.stoat, &SaveBuffer);
    let refusal = h.stoat.pending_message.clone();
    dispatch(&mut h.stoat, &JumpBackward);

    assert_eq!(
        (
            focused == revision,
            shown,
            refusal,
            focused_buffer_id(&mut h.stoat) == file
        ),
        (
            true,
            (
                Some("fn one() {}\n".to_owned()),
                Some("rust"),
                Some(ReadOnly::Revision),
                None,
                "a.rs @ a1b2c3d".to_owned(),
            ),
            Some("a.rs is read only: a revision of a1b2c3d".to_owned()),
            true,
        ),
    );
}

/// `NewBuffer` shows a scratch with no path in the focused pane and asks
/// for a repaint. The file the pane showed stays open, and the jump back
/// returns to it.
#[test]
fn new_shows_a_scratch_and_the_jump_back_returns_to_the_file() {
    let mut h = TestHarness::default();
    let (_, file) = open_path(&mut h, b"hello\n");
    let effect = dispatch(&mut h.stoat, &NewBuffer);
    let scratch = focused_buffer_id(&mut h.stoat);
    let shown = {
        let ws = h.stoat.active_workspace();
        (
            effect,
            scratch != file,
            ws.buffers.path_for(scratch).map(Path::to_path_buf),
            ws.buffers.get(file).is_some(),
        )
    };
    dispatch(&mut h.stoat, &JumpBackward);

    assert_eq!(
        (shown, focused_buffer_id(&mut h.stoat) == file),
        ((UpdateEffect::Redraw, true, None, true), true),
    );
}

/// Open a 100-line `name` in the focused pane and return its id.
///
/// The 40x12 harness the callers use gives the text area 11 rows. Its center
/// is screen row 5, and its band inside the default scrolloff of 3 runs from
/// row 3 to row 7, so a row in that band other than 5 tells a landing on the
/// row from a center.
fn open_long_file(h: &mut TestHarness, name: &str) -> BufferId {
    let body: String = (0..100).map(|i| format!("line {i:03}\n")).collect();
    let path = h.write_file(name, &body);
    h.open_file(&path);
    let editor = focused_editor_mut(&mut h.stoat).expect("editor");
    assert_eq!(editor.viewport_rows, Some(11), "the text area's rows");
    editor.buffer_id
}

/// Put the focused cursor on buffer row `row` under a view whose top is row
/// `top`, then paint, so the cursor sits on screen row `row - top`.
fn place_cursor(h: &mut TestHarness, row: u32, top: u32) {
    let editor = focused_editor_mut(&mut h.stoat).expect("editor");
    movement::set_cursor_row(editor, row);
    editor.scroll_row = top;
    editor.scroll_offset = top as f32;
    h.snapshot();
}

/// The focused buffer, the row of its cursor, and the top row of its view.
fn landing(h: &mut TestHarness) -> (BufferId, u32, u32) {
    let row = editor::focused_cursor_point(&mut h.stoat).row;
    let editor = focused_editor_mut(&mut h.stoat).expect("editor");
    (editor.buffer_id, row, editor.scroll_row)
}

/// A walk back to a file an open left lands its cursor on the screen row it
/// held there, and the walk forward lands the other file's cursor on the row
/// the walk back left it on. Centering would put the tops at 45 and 25.
#[test]
fn a_walk_between_files_lands_each_cursor_on_its_recorded_screen_row() {
    let mut h = TestHarness::with_size(40, 12);
    let a = open_long_file(&mut h, "a.rs");
    place_cursor(&mut h, 50, 44);
    let b = open_long_file(&mut h, "b.rs");
    place_cursor(&mut h, 30, 26);

    dispatch(&mut h.stoat, &JumpBackward);
    h.snapshot();
    let back = landing(&mut h);
    dispatch(&mut h.stoat, &JumpForward);
    h.snapshot();

    assert_eq!((back, landing(&mut h)), ((a, 50, 44), (b, 30, 26)));
}

/// A walk away from a file gives its entry the screen row the reader left the
/// cursor on, so the next walk back lands there. The row of the first visit
/// would put the top at 44, and centering at 45.
#[test]
fn a_walk_back_lands_on_the_row_the_reader_last_left() {
    let mut h = TestHarness::with_size(40, 12);
    let a = open_long_file(&mut h, "a.rs");
    place_cursor(&mut h, 50, 44);
    open_long_file(&mut h, "b.rs");
    place_cursor(&mut h, 30, 26);
    dispatch(&mut h.stoat, &JumpBackward);
    h.snapshot();
    place_cursor(&mut h, 50, 47);

    dispatch(&mut h.stoat, &JumpForward);
    h.snapshot();
    dispatch(&mut h.stoat, &JumpBackward);
    h.snapshot();

    assert_eq!(landing(&mut h), (a, 50, 47));
}

/// A walk back to a selection saved in the file on screen lands its cursor on
/// the screen row it held at the save, where centering would put the top at
/// 45.
#[test]
fn a_walk_back_in_one_file_lands_the_cursor_on_its_saved_screen_row() {
    let mut h = TestHarness::with_size(40, 12);
    let a = open_long_file(&mut h, "a.rs");
    place_cursor(&mut h, 50, 44);
    dispatch(&mut h.stoat, &SaveSelection);
    place_cursor(&mut h, 0, 0);

    dispatch(&mut h.stoat, &JumpBackward);

    assert_eq!(landing(&mut h), (a, 50, 44));
}

/// A jump taken in a painted file records the row of the text area its cursor
/// sits on, and one taken with the cursor off the painted rows records none.
#[test]
fn a_jump_in_a_file_records_the_screen_row_of_its_cursor() {
    let mut h = TestHarness::with_size(40, 12);
    open_long_file(&mut h, "a.rs");
    place_cursor(&mut h, 50, 44);
    jumplist::push_jump(&mut h.stoat);
    let editor = focused_editor_mut(&mut h.stoat).expect("editor");
    movement::set_cursor_row(editor, 90);
    editor.scroll_row = 44;
    jumplist::push_jump(&mut h.stoat);

    let ws = h.stoat.active_workspace();
    let jumplist = &ws.panes.pane(ws.panes.focus()).jumplist;
    let rows: Vec<_> = jumplist
        .entries()
        .iter()
        .map(|entry| entry.file_screen_row)
        .collect();
    assert_eq!(rows, [Some(6), None]);
}

/// A second `NewBuffer` on an untouched scratch drops that scratch, as a
/// displaced scratch with no typed text drops, so the workspace holds no
/// more buffers than before.
#[test]
fn new_on_an_untouched_scratch_replaces_it() {
    let mut h = TestHarness::default();
    dispatch(&mut h.stoat, &NewBuffer);
    let first = focused_buffer_id(&mut h.stoat);
    let before = h.stoat.active_workspace().buffers.len();
    dispatch(&mut h.stoat, &NewBuffer);
    let second = focused_buffer_id(&mut h.stoat);
    let ws = h.stoat.active_workspace();

    assert_eq!(
        (
            ws.buffers.get(first).is_none(),
            ws.buffers.len(),
            second != first
        ),
        (true, before, true),
    );
}

/// A `.gz` name reads on the pool, since its size on disk understates its
/// text. The buffer holds the decompressed text in the inner name's
/// language, is tagged compressed, and stays out of LSP, and the file
/// keeps its gzip bytes.
#[test]
fn a_gzip_file_opens_as_its_text_with_the_inner_language_and_no_lsp() {
    let mut h = TestHarness::with_size(80, 24);
    let root = Path::new("/gz");
    let path = root.join("main.rs.gz");
    let bytes = test_harness::gzip(b"fn main() {}\n");
    h.fake_fs().insert_file(&path, &bytes);
    h.stoat.active_workspace_mut().git_root = root.to_path_buf();

    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    let deferred = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(&path)
        .is_none();
    h.settle();
    install_pending_opens(&mut h.stoat);
    let mut on_disk = Vec::new();
    h.fake_fs().read(&path, &mut on_disk).expect("read");
    let buffers = &h.stoat.active_workspace().buffers;
    let id = buffers
        .id_for_path(&path)
        .expect("the buffer installs once the read finishes");
    let text = buffers
        .get(id)
        .expect("buffer")
        .read()
        .expect("poisoned")
        .rope()
        .to_string();

    assert_eq!(
        (
            deferred,
            text,
            buffers.language_for(id).map(|l| l.name),
            buffers.read_only(id),
            h.stoat.lsp_opened.contains(&id),
            on_disk,
        ),
        (
            true,
            "fn main() {}\n".to_string(),
            Some("rust"),
            Some(ReadOnly::Compressed),
            false,
            bytes,
        ),
    );
}

/// A script with no extension opens in the language its shebang names,
/// whether its read happens in place or on the pool.
#[test]
fn a_script_with_no_extension_opens_in_its_shebang_language() {
    let mut h = TestHarness::with_size(80, 24);
    let root = Path::new("/scripts");
    let plain = root.join("run");
    let packed = root.join("hook.gz");
    h.fake_fs()
        .insert_file(&plain, b"#!/usr/bin/env bash\necho hi\n");
    h.fake_fs().insert_file(
        &packed,
        test_harness::gzip(b"#!/usr/bin/env fish\necho hi\n"),
    );
    h.stoat.active_workspace_mut().git_root = root.to_path_buf();

    for path in [&plain, &packed] {
        dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    }
    h.settle();
    install_pending_opens(&mut h.stoat);

    let buffers = &h.stoat.active_workspace().buffers;
    let language = |path: &Path| {
        let id = buffers.id_for_path(path)?;
        buffers.language_for(id).map(|l| l.name)
    };
    assert_eq!(
        [language(&plain), language(&packed)],
        [Some("bash"), Some("fish")],
    );
}

/// A shebang that was typed into an open script selects the script's language
/// when it is opened again.
#[test]
fn a_typed_shebang_selects_the_language_on_the_next_open() {
    let mut h = TestHarness::with_size(80, 24);
    let path = h.write_file("run", "echo hi\n");
    let open = |h: &mut TestHarness| {
        dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
        let id = focused_buffer_id(&mut h.stoat);
        let buffers = &h.stoat.active_workspace().buffers;
        let language = buffers.language_for(id).map(|language| language.name);
        (language, buffers.get(id).expect("buffer"))
    };

    let (plain, buffer) = open(&mut h);
    buffer.write().expect("poisoned").edit(0..0, "#!/bin/sh\n");
    let (typed, _) = open(&mut h);

    assert_eq!((plain, typed), (None, Some("bash")));
}

/// A file the process lacks write access to opens tagged with the
/// permission, and unlike a compressed one it still reaches the server.
#[test]
fn a_file_the_process_cannot_write_opens_read_only() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/close-test");
    let path = root.join("locked.txt");
    h.fake_fs().insert_file(&path, b"locked\n");
    h.fake_fs().set_read_only(&path, true);
    h.stoat.active_workspace_mut().git_root = root;

    dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    let id = focused_buffer_id(&mut h.stoat);

    assert_eq!(
        (
            h.stoat.active_workspace().buffers.read_only(id),
            h.stoat.lsp_opened.contains(&id)
        ),
        (Some(ReadOnly::Permission), true)
    );
}

/// An unshown open registers the file and reaches the language server, and
/// no pane shows it. A second open of the path answers the same buffer.
#[test]
fn a_buffer_opens_with_no_pane_to_show_it() {
    let mut h = TestHarness::default();
    let path = PathBuf::from("/close-test/unshown.txt");
    h.fake_fs().insert_file(&path, b"unshown\n");
    let workspace = h.stoat.active_workspace;

    let (id, _) = open_buffer_unshown(&mut h.stoat, workspace, &path, OpenOrigin::Visited)
        .expect("the file opens");
    let again = open_buffer_unshown(&mut h.stoat, workspace, &path, OpenOrigin::Visited)
        .map(|(again, _)| again);

    let ws = h.stoat.active_workspace();
    let shown = ws.panes.split_panes().any(
        |(_, pane)| matches!(pane.view, View::Editor(editor) if ws.editors[editor].buffer_id == id),
    );
    assert_eq!(
        (
            ws.buffers.id_for_path(&path),
            h.stoat.lsp_opened.contains(&id),
            shown,
            again,
        ),
        (Some(id), true, false, Some(id)),
    );
}

/// Each spelling of a path opens the one buffer of the file it leads to. A `..`
/// behind a link leads out of the folder that the link points at, as it does
/// for the system. A link in any other place keeps its name.
#[test]
fn each_spelling_of_a_path_opens_the_file_it_leads_to() {
    let mut h = TestHarness::default();
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");
    h.fake_fs().insert_dir("/far/dir");
    h.fake_fs().insert_symlink("/repo/link", "/far/dir");

    let rows = [
        ("a.txt", "/repo/a.txt"),
        ("./a.txt", "/repo/a.txt"),
        ("sub/deep/../../a.txt", "/repo/a.txt"),
        ("/repo/sub/../a.txt", "/repo/a.txt"),
        ("../a.txt", "/a.txt"),
        ("../../a.txt", "/a.txt"),
        ("link/a.txt", "/repo/link/a.txt"),
        ("link/sub/../a.txt", "/repo/link/a.txt"),
        ("link/../a.txt", "/far/a.txt"),
    ];
    let opened = rows.map(|(spelled, _)| {
        let id = open_file(&mut h.stoat, Path::new(spelled), OpenOrigin::Named)?;
        let buffers = &h.stoat.active_workspace().buffers;
        buffers.path_for(id).map(Path::to_path_buf)
    });

    let files = ["/a.txt", "/far/a.txt", "/repo/a.txt", "/repo/link/a.txt"];
    assert_eq!(
        (opened, path_buffers(&h)),
        (
            rows.map(|(_, path)| Some(PathBuf::from(path))),
            files.map(PathBuf::from).to_vec(),
        ),
    );
}

/// A file that is open shows again at once, whatever its size, and nothing asks
/// the disk for it. That holds for a jump into it too, and for an open that
/// shows it in no pane.
#[test]
fn an_open_file_shows_again_with_no_read() {
    let mut h = TestHarness::with_size(80, 24);
    let large_path = ask_for_a_large_file(&mut h);
    h.settle();
    install_pending_opens(&mut h.stoat);
    let large = focused_buffer_id(&mut h.stoat);
    let small_path = h.write_file("small.txt", "small\n");
    let small = open_file(&mut h.stoat, &small_path, OpenOrigin::Named).expect("the file opens");

    let opened = h.fake_fs().ops().len();
    let mut show = |open: fn(&mut Stoat, &Path, OpenOrigin) -> Option<BufferId>, path: &Path| {
        open(&mut h.stoat, path, OpenOrigin::Named);
        focused_buffer_id(&mut h.stoat)
    };
    let shown = [
        show(open_file, &large_path),
        show(open_file, &small_path),
        show(open_file_now, &large_path),
    ];
    let workspace = h.stoat.active_workspace;
    let unshown = open_buffer_unshown(&mut h.stoat, workspace, &small_path, OpenOrigin::Named)
        .map(|(id, _)| id);

    assert_eq!(
        (shown, unshown, h.fake_fs().ops().split_off(opened)),
        ([large, small, large], Some(small), vec![]),
    );
}

/// The jump back from an open file that shows again returns to the file whose
/// place it took.
#[test]
fn the_jump_back_from_an_open_file_returns_to_the_one_before_it() {
    let mut h = TestHarness::default();
    let (a, b) = open_two(&mut h);
    let again = open_named(&mut h, "a.txt");

    dispatch(&mut h.stoat, &JumpBackward);

    assert_eq!((again, focused_buffer_id(&mut h.stoat)), (a, b));
}

/// A file can be opened another way while a read of it runs on the pool. Its
/// buffer keeps what that open found on the disk, which a save is checked
/// against.
#[test]
fn a_late_read_of_an_open_file_leaves_its_buffer_as_it_is() {
    let mut h = TestHarness::with_size(80, 24);
    let path = ask_for_a_large_file(&mut h);
    h.fake_fs().insert_file(&path, b"short\r\n");
    h.fake_fs().set_read_only(&path, true);
    let found = h.fake_fs().metadata(&path).expect("metadata");
    let id = open_file_now(&mut h.stoat, &path, OpenOrigin::Visited).expect("the file opens");

    let reading = h.stoat.pending_file_opens.len();
    h.settle();
    install_pending_opens(&mut h.stoat);

    let buffers = &h.stoat.active_workspace().buffers;
    let buffer = buffers.get(id).expect("buffer");
    let text = buffer.read().expect("poisoned").rope().to_string();
    assert_eq!(
        (
            (reading, h.stoat.pending_file_opens.len()),
            (text.as_str(), buffers.line_ending(id)),
            buffers.read_only(id),
            buffers.disk_mtime(id).zip(buffers.disk_len(id)),
        ),
        (
            (1, 0),
            ("short\n", LineEnding::Crlf),
            Some(ReadOnly::Permission),
            found.map(|meta| (meta.modified, meta.len)),
        ),
    );
}

/// The metadata read before the pool's read is what the install records,
/// so a large file the process lacks write access to keeps its kind, its
/// mtime, and its length.
#[test]
fn a_large_read_only_file_keeps_its_kind_mtime_and_length_through_the_pool() {
    let mut h = TestHarness::with_size(80, 24);
    let root = Path::new("/big");
    let path = root.join("locked.txt");
    h.fake_fs()
        .insert_file(&path, vec![b'x'; OPEN_SYNC_MAX_BYTES as usize + 16]);
    h.fake_fs().set_read_only(&path, true);
    let mtime = h
        .fake_fs()
        .metadata(&path)
        .expect("metadata")
        .expect("exists")
        .modified;
    h.stoat.active_workspace_mut().git_root = root.to_path_buf();

    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();
    install_pending_opens(&mut h.stoat);

    let buffers = &h.stoat.active_workspace().buffers;
    let id = buffers
        .id_for_path(&path)
        .expect("the buffer installs once the read finishes");
    assert_eq!(
        (
            buffers.read_only(id),
            buffers.disk_mtime(id),
            buffers.disk_len(id)
        ),
        (
            Some(ReadOnly::Permission),
            Some(mtime),
            Some(OPEN_SYNC_MAX_BYTES + 16)
        )
    );
}

/// A pane open and an excerpt open of one large file read apart, since one read
/// installs in panes and the other in a changes view. Repeated opens of either
/// kind still share one read.
#[test]
fn a_pane_open_and_an_excerpt_open_of_one_large_file_read_apart() {
    let mut h = TestHarness::with_size(80, 24);
    let root = Path::new("/big");
    let path = root.join("a.txt");
    h.fake_fs()
        .insert_file(&path, vec![b'x'; OPEN_SYNC_MAX_BYTES as usize + 16]);
    h.stoat.active_workspace_mut().git_root = root.to_path_buf();
    let view = h
        .stoat
        .active_workspace_mut()
        .diff_changes_views
        .insert(DiffChangesState::default());
    let focus = h.stoat.active_workspace().panes.focus();

    let deferred = [
        defer_excerpt_open(&mut h.stoat, &path, view, "a.txt"),
        defer_excerpt_open(&mut h.stoat, &path, view, "a.txt"),
    ];
    open_file_in_pane(&mut h.stoat, focus, &path, OpenOrigin::Visited);
    open_file_in_pane(&mut h.stoat, focus, &path, OpenOrigin::Visited);
    assert_eq!(
        (deferred, h.stoat.pending_file_opens.len()),
        ([true, true], 2)
    );
}

/// Each tab and each window counts its panes from the same start, so the first
/// pane of a new one has the id of the pane that asked for the file.
#[test]
fn a_large_file_shows_in_the_pane_that_asked_for_it() {
    let shown_after = |leave: fn(&mut TestHarness), back: fn(&mut TestHarness)| {
        let mut h = TestHarness::with_size(80, 24);
        let big = ask_for_a_large_file(&mut h);
        leave(&mut h);
        let path = h.write_file("small.txt", "small\n");
        dispatch(&mut h.stoat, &OpenFile { path });

        h.settle();
        install_pending_opens(&mut h.stoat);
        let left = editor::focused_buffer_path(&h.stoat);
        back(&mut h);
        let asked = editor::focused_buffer_path(&h.stoat);
        [left, asked].map(|path| path == big)
    };

    let tab = shown_after(
        |h| {
            dispatch(&mut h.stoat, &NewTab);
        },
        |h| {
            dispatch(&mut h.stoat, &ToggleTab);
        },
    );
    let between = shown_after(
        |h| {
            dispatch(&mut h.stoat, &NewTab);
            let path = h.write_file("between.txt", "between\n");
            dispatch(&mut h.stoat, &OpenFile { path });
            dispatch(&mut h.stoat, &NewTab);
        },
        |h| {
            dispatch(&mut h.stoat, &ToggleTab);
        },
    );
    let window = shown_after(
        |h| {
            let window = h.open_window("side", 40, 10);
            h.stoat.focus_window(window);
        },
        |h| h.stoat.focus_window(MAIN_WINDOW),
    );
    let from_window = shown_after(
        |h| {
            let window = h.open_window("side", 40, 10);
            h.stoat.focus_window(window);
            dispatch(&mut h.stoat, &NewTab);
        },
        |h| {
            h.stoat.focus_window(MAIN_WINDOW);
            dispatch(&mut h.stoat, &GotoTab { index: 1 });
        },
    );
    let sent = shown_after(
        |h| {
            h.open_window("side", 40, 10);
            dispatch(&mut h.stoat, &SendPaneNextWindow);
            h.stoat.focus_window(MAIN_WINDOW);
        },
        |h| {
            let window = h.stoat.windows.by_name("side").expect("the window is open");
            h.stoat.focus_window(window);
        },
    );
    let swapped = shown_after(
        |h| {
            dispatch(&mut h.stoat, &SplitRight);
            dispatch(&mut h.stoat, &MovePaneLeft);
        },
        |h| {
            dispatch(&mut h.stoat, &FocusRight);
        },
    );

    assert_eq!(
        [
            ("tab", tab),
            ("the tab between", between),
            ("window", window),
            ("window and tab", from_window),
            ("sent to a window", sent),
            ("swapped panes", swapped)
        ],
        [
            ("tab", [false, true]),
            ("the tab between", [false, false]),
            ("window", [false, true]),
            ("window and tab", [false, true]),
            ("sent to a window", [false, true]),
            ("swapped panes", [false, true]),
        ],
    );
}

/// What was asked for last stays in front, with the keys, as the second of two
/// small files does. The large one is open then, and no pane shows it.
#[test]
fn a_large_file_leaves_what_was_opened_since_in_front() {
    let stays = |what: &str, open: fn(&mut TestHarness)| {
        let mut h = TestHarness::with_size(80, 24);
        let big = ask_for_a_large_file(&mut h);
        open(&mut h);
        let front = |h: &TestHarness| {
            let panes = &h.stoat.active_workspace().panes;
            let view = panes.pane(panes.focus()).view.clone();
            (view, h.stoat.focused_mode().to_owned())
        };
        let before = front(&h);
        h.settle();
        install_pending_opens(&mut h.stoat);

        assert_eq!(
            (front(&h), listed(&h).contains(&big)),
            (before, true),
            "{what} should stay in front of an open file"
        );
    };

    stays("a file that is typed into", |h| {
        let path = h.write_file("small.txt", "small\n");
        dispatch(&mut h.stoat, &OpenFile { path });
        h.type_keys("i w o r d s");
    });
    stays("the file before it, opened again,", |h| {
        let path = h.write_file("small.txt", "small\n");
        dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
        ask_for_a_large_file(h);
        dispatch(&mut h.stoat, &OpenFile { path });
    });
    stays("a split", |h| {
        dispatch(&mut h.stoat, &SplitRight);
    });
    stays("an image", open_a_png);
    stays("a shell", |h| {
        h.open_shell();
    });
    stays("a run", |h| {
        dispatch(&mut h.stoat, &OpenRun);
    });
    stays("a commits list", |h| {
        h.stage_review_scenario("/repo", &[("a.rs", "a\n", "b\n")]);
        dispatch(&mut h.stoat, &OpenCommits);
    });
    stays("a commits list that a file covered", |h| {
        h.stage_review_scenario("/repo", &[("a.rs", "a\n", "b\n")]);
        dispatch(&mut h.stoat, &OpenCommits);
        let path = h.write_file("small.txt", "small\n");
        dispatch(&mut h.stoat, &OpenFile { path });
        ask_for_a_large_file(h);
        dispatch(&mut h.stoat, &OpenCommits);
    });
    stays("the changes", |h| {
        h.stage_review_scenario("/repo", &[("a.rs", "a\n", "b\n")]);
        dispatch(&mut h.stoat, &DiffChanges);
    });
    stays("the diff of a text", |h| {
        show_the_diff(h, ("a.txt", "a\n", "b\n"));
    });
    stays("the diff of a data file", |h| {
        show_the_diff(h, ("a.json", "{\"a\": 1}\n", "{\"a\": 2}\n"));
    });
    stays("the conflict view", show_a_conflict);
    stays("a conflict view that a shell covered", |h| {
        show_a_conflict(h);
        h.open_shell();
        ask_for_a_large_file(h);
        conflict_session::reveal_conflict_view(&mut h.stoat);
    });
}

/// Turn on the diff of `(path, head, work)` in the focused pane, after a large
/// file was asked for over the text of that file.
fn show_the_diff(h: &mut TestHarness, file: (&str, &str, &str)) {
    h.stage_review_scenario("/repo", &[file]);
    let path = Path::new("/repo").join(file.0);
    dispatch(&mut h.stoat, &OpenFile { path });
    ask_for_a_large_file(h);
    dispatch(&mut h.stoat, &DiffFiles { rev: None });
}

/// Show the conflict view of a repository with one conflicted file in the
/// focused pane.
fn show_a_conflict(h: &mut TestHarness) {
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    h.fake_git().add_repo("/repo").conflicted_file(
        "a.txt",
        Some("base\n"),
        Some("ours\n"),
        Some("theirs\n"),
    );
    dispatch(&mut h.stoat, &Conflict);
    h.settle();
}

/// Of two large files asked for in one pane, the last one shows, whichever read
/// lands first.
#[test]
fn the_large_file_that_was_asked_for_last_shows() {
    let shown_after = |last_lands_first: bool| {
        let mut h = TestHarness::with_size(80, 24);
        let last = h.write_file("last.txt", &"y".repeat(OPEN_SYNC_MAX_BYTES as usize + 16));
        let ask_for_the_last = |h: &mut TestHarness| {
            dispatch(&mut h.stoat, &OpenFile { path: last.clone() });
        };
        if last_lands_first {
            ask_for_the_last(&mut h);
        }
        let big = ask_for_a_large_file(&mut h);
        ask_for_the_last(&mut h);
        h.settle();
        install_pending_opens(&mut h.stoat);

        let shown = editor::focused_buffer_path(&h.stoat);
        (shown == last, listed(&h) == [big, last])
    };

    assert_eq!([false, true].map(shown_after), [(true, true); 2]);
}

/// A close asks for no other file, so the pane goes on waiting for the large
/// one. A changes view that closes lands on the file its cursor is in.
#[test]
fn a_large_file_shows_after_what_was_in_front_of_it_closed() {
    let shown_after = |open: fn(&mut TestHarness), close: &dyn Action| {
        let mut h = TestHarness::with_size(80, 24);
        h.stage_review_scenario("/repo", &[("a.txt", "a\n", "A\n"), ("b.txt", "b\n", "B\n")]);
        h.open_file(Path::new("/repo/a.txt"));
        open(&mut h);
        ask_for_a_large_file(&mut h);

        dispatch(&mut h.stoat, close);
        let closed = editor::focused_buffer_path(&h.stoat);
        h.settle();
        install_pending_opens(&mut h.stoat);
        [closed, editor::focused_buffer_path(&h.stoat)]
    };

    let text = shown_after(|h| h.open_file(Path::new("/repo/b.txt")), &CloseBuffer);
    let changes = shown_after(
        |h| {
            dispatch(&mut h.stoat, &DiffChanges);
            h.settle();
            dispatch(&mut h.stoat, &GotoNextChange);
        },
        &CloseDiffChanges,
    );

    assert_eq!(
        [text, changes],
        [
            ["/repo/a.txt", "/test/big.txt"].map(PathBuf::from),
            ["/repo/b.txt", "/test/big.txt"].map(PathBuf::from),
        ],
    );
}

/// A reader can ask for a file while the session restores. The restore replaces
/// the pane that asked, and the pane that has the focus then takes the file.
#[test]
fn a_large_file_shows_in_the_session_that_is_restored_while_it_reads() {
    let mut h = TestHarness::with_size(80, 24);
    h.open_side_by_side(("/left.txt", "left\n"), ("/right.txt", "right\n"));
    let session = PathBuf::from("/state/session.ron");
    h.stoat.workspaces[h.stoat.active_workspace]
        .save_state(&session, &*h.stoat.fs_host)
        .expect("save state");

    let restored = h.create_workspace();
    h.set_active_workspace(restored);
    ask_for_a_large_file(&mut h);
    h.stoat.spawn_workspace_restore(restored, session);
    h.settle();
    h.stoat.drive_background();

    let ws = h.stoat.active_workspace();
    let shown = ws.panes.split_panes().map(|(id, pane)| {
        let View::Editor(editor) = pane.view else {
            panic!("a pane shows no text");
        };
        let path = ws.buffers.path_for(ws.editors[editor].buffer_id);
        (path.map(Path::to_path_buf), id == ws.panes.focus())
    });
    assert_eq!(
        shown.collect::<Vec<_>>(),
        [
            (Some("/left.txt".into()), false),
            (Some("/test/big.txt".into()), true)
        ],
    );
}

/// A reader can pick a session while the one of the start still restores, so two
/// restores can end between two turns of the run loop. What the start opens
/// waits for the session of the start.
#[test]
fn two_restores_that_end_in_one_turn_both_install() {
    let mut h = TestHarness::with_size(80, 24);
    let [left, right, new] =
        ["left.txt", "right.txt", "new.txt"].map(|name| h.write_file(name, ""));
    let sessions = [&left, &right].map(|file| {
        let session = file.with_extension("ron");
        let saved = h.create_workspace();
        h.set_active_workspace(saved);
        h.open_file(file);
        h.stoat.workspaces[saved]
            .save_state(&session, &*h.stoat.fs_host)
            .expect("save state");
        session
    });

    let [started, picked] = sessions.map(|session| {
        let restored = h.create_workspace();
        h.stoat.spawn_workspace_restore(restored, session);
        restored
    });
    let asked = new.clone();
    h.stoat.start_open = Some((started, Box::new(move |stoat| stoat.open_file(&asked))));
    h.settle();
    h.stoat.drive_background();

    let open = [started, picked].map(|ws| h.stoat.workspaces[ws].buffers.open_paths());
    assert_eq!(open, [vec![left, new], vec![right]]);
}

/// `stoat --continue new.txt` asks for a session and for a file. The restore
/// installs only into a workspace that nobody has touched, so the file waits for
/// it. A session that cannot be read costs the reader no file.
#[test]
fn what_a_start_opens_shows_in_the_session_that_it_restores() {
    let shown = |session: &str| {
        let mut h = TestHarness::with_size(80, 24);
        h.open_side_by_side(("/left.txt", "left\n"), ("/right.txt", "right\n"));
        h.stoat.workspaces[h.stoat.active_workspace]
            .save_state(Path::new("/state/session.ron"), &*h.stoat.fs_host)
            .expect("save state");
        let new = h.write_file("new.txt", "new\n");

        let restored = h.create_workspace();
        h.set_active_workspace(restored);
        h.stoat
            .spawn_workspace_restore(restored, PathBuf::from(session));
        h.stoat.start_open = Some((restored, Box::new(move |stoat| stoat.open_file(&new))));
        h.settle();
        h.stoat.drive_background();

        let ws = h.stoat.active_workspace();
        ws.panes
            .split_panes()
            .map(|(id, pane)| {
                let View::Editor(editor) = pane.view else {
                    panic!("a pane shows no text");
                };
                let path = ws.buffers.path_for(ws.editors[editor].buffer_id);
                (path.map(Path::to_path_buf), id == ws.panes.focus())
            })
            .collect::<Vec<_>>()
    };

    assert_eq!(
        [shown("/state/session.ron"), shown("/state/none.ron")],
        [
            vec![
                (Some("/left.txt".into()), false),
                (Some("/test/new.txt".into()), true)
            ],
            vec![(Some("/test/new.txt".into()), true)],
        ],
    );
}

/// A reader can open an input while the session restores. The input keeps its
/// text and its keys, and its close leaves the panes of the session as they
/// are. The preview of a picker is a buffer of its own beside the input.
#[test]
fn an_open_input_keeps_its_text_over_the_session_that_restores() {
    let over_a_restore = |[open, close]: [&str; 2]| {
        let mut h = TestHarness::with_size(80, 24);
        h.open_side_by_side(("/left.txt", "left\n"), ("/right.txt", "right\n"));
        h.stoat.workspaces[h.stoat.active_workspace]
            .save_state(Path::new("/state/session.ron"), &*h.stoat.fs_host)
            .expect("save state");

        let restored = h.create_workspace();
        h.set_active_workspace(restored);
        h.stoat.active_workspace_mut().git_root = "/".into();
        h.type_keys(open);
        h.type_keys("l e f");
        h.settle();
        h.stoat
            .spawn_workspace_restore(restored, PathBuf::from("/state/session.ron"));
        h.settle();
        h.stoat.drive_background();

        h.type_keys("t");
        let (_, input) = h.stoat.active_modal_input().expect("an open input");
        let typed = editor::buffer_text(&h.stoat, input);
        h.type_keys(close);

        let ws = h.stoat.active_workspace();
        let texts = ws.panes.split_panes().map(|(_, pane)| {
            let View::Editor(shown) = pane.view else {
                return None;
            };
            let buffer = ws.editors.get(shown)?.buffer_id;
            ws.buffers.get(buffer)?;
            Some(editor::buffer_text(&h.stoat, buffer))
        });
        (
            typed,
            h.stoat.active_modal_input().is_some(),
            texts.collect::<Vec<_>>(),
        )
    };

    let rows = [":", "/", "space p"].map(|open| ["escape", "ctrl-c"].map(|close| [open, close]));
    let kept = (
        "left".to_owned(),
        false,
        ["left\n", "right\n"]
            .map(|text| Some(text.to_owned()))
            .to_vec(),
    );
    for row in rows.into_iter().flatten() {
        assert_eq!(over_a_restore(row), kept, "{row:?} should keep both texts");
    }
}

/// The buffer picker offers the file, so a reader who closed the pane too early
/// takes it from there.
#[test]
fn a_large_file_whose_pane_closed_is_open_in_no_pane() {
    let mut h = TestHarness::with_size(80, 24);
    dispatch(&mut h.stoat, &SplitRight);
    let big = ask_for_a_large_file(&mut h);
    dispatch(&mut h.stoat, &Quit);
    h.settle();
    install_pending_opens(&mut h.stoat);

    let ws = h.stoat.active_workspace();
    let buffer = ws.buffers.id_for_path(&big);
    assert_eq!(
        (
            ws.panes.pane_count(),
            listed(&h),
            ws.editors
                .values()
                .any(|editor| Some(editor.buffer_id) == buffer),
        ),
        (1, vec![big], false),
    );
}

/// The paths that the buffer picker lists.
fn listed(h: &TestHarness) -> Vec<PathBuf> {
    let ws = h.stoat.active_workspace();
    ws.buffers.listed_paths(&ws.held_buffers())
}

/// Each pane that asked for the file shows it, whichever asked first.
#[test]
fn a_large_file_shows_in_each_pane_that_asked_for_it() {
    let mut h = TestHarness::with_size(80, 24);
    let big = ask_for_a_large_file(&mut h);
    dispatch(&mut h.stoat, &SplitRight);
    dispatch(&mut h.stoat, &OpenFile { path: big.clone() });
    h.settle();
    install_pending_opens(&mut h.stoat);

    let second = editor::focused_buffer_path(&h.stoat);
    dispatch(&mut h.stoat, &FocusLeft);
    let first = editor::focused_buffer_path(&h.stoat);

    assert_eq!([first, second], [big.clone(), big]);
}

/// The keys stay with the file that is on its way to a shell's pane. A shell in
/// another tab takes its own.
#[test]
fn a_shell_in_another_tab_takes_its_keys_while_a_file_reads() {
    let mut h = TestHarness::with_size(80, 24);
    let big = ask_for_a_large_file(&mut h);
    dispatch(&mut h.stoat, &NewTab);
    let shell = h.open_shell();
    let beside = h.stoat.term_input_target();
    dispatch(&mut h.stoat, &OpenFile { path: big });

    assert_eq!(
        (beside, h.stoat.term_input_target()),
        (Some(shell), None),
        "only the pane that the file goes to should hold its keys back"
    );
}

/// A file that cannot be read gives the keys back to the shell in its pane.
#[test]
fn a_shell_takes_its_keys_again_once_the_read_of_a_file_fails() {
    let mut h = TestHarness::with_size(80, 24);
    let path = PathBuf::from("/latin1.txt");
    h.fake_fs()
        .insert_file(&path, vec![0xe9; OPEN_SYNC_MAX_BYTES as usize + 16]);
    let shell = h.open_shell();
    dispatch(&mut h.stoat, &OpenFile { path });
    let reading = h.stoat.term_input_target();
    h.settle();
    install_pending_opens(&mut h.stoat);

    assert_eq!((reading, h.stoat.term_input_target()), (None, Some(shell)));
}

/// Ask for a file too large to read on the run loop in the focused pane, and
/// answer its path.
fn ask_for_a_large_file(h: &mut TestHarness) -> PathBuf {
    let big = h.write_file("big.txt", &"x".repeat(OPEN_SYNC_MAX_BYTES as usize + 16));
    dispatch(&mut h.stoat, &OpenFile { path: big.clone() });
    big
}

#[test]
fn large_file_opens_on_the_background_pool() {
    use stoat::badge::BadgeSource;

    let mut h = TestHarness::with_size(80, 24);
    let root = Path::new("/big");
    let path = root.join("huge.txt");
    let big = vec![b'x'; OPEN_SYNC_MAX_BYTES as usize + 16];
    h.fake_fs().insert_file(&path, &big);
    h.stoat.active_workspace_mut().git_root = root.to_path_buf();

    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });

    assert!(
        h.stoat
            .active_workspace()
            .buffers
            .id_for_path(&path)
            .is_none(),
        "a large open defers past the synchronous dispatch"
    );
    assert!(
        h.stoat
            .active_workspace()
            .badges
            .find_by_source(BadgeSource::FileOpen)
            .is_some(),
        "the pending badge shows while the read runs"
    );

    h.settle();
    install_pending_opens(&mut h.stoat);

    let buffer_id = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(&path)
        .expect("the buffer installs once the read finishes");
    assert_eq!(
        h.stoat
            .active_workspace()
            .buffers
            .get(buffer_id)
            .expect("buffer")
            .read()
            .expect("poisoned")
            .rope()
            .len(),
        big.len(),
        "the full file content lands in the buffer"
    );
    assert!(
        h.stoat
            .active_workspace()
            .badges
            .find_by_source(BadgeSource::FileOpen)
            .is_none(),
        "the badge clears once no open is pending"
    );
}

#[test]
fn a_deferred_open_installs_into_the_workspace_that_asked() {
    let mut h = TestHarness::with_size(80, 24);
    let origin = h.stoat.active_workspace;
    let root = Path::new("/big-switch");
    let path = root.join("huge.txt");
    let big = vec![b'x'; OPEN_SYNC_MAX_BYTES as usize + 16];
    h.fake_fs().insert_file(&path, &big);
    h.stoat.active_workspace_mut().git_root = root.to_path_buf();

    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });

    // The read is still in flight when the user moves on.
    let elsewhere = h.create_workspace();
    h.set_active_workspace(elsewhere);

    h.settle();
    install_pending_opens(&mut h.stoat);

    assert!(
        h.stoat.workspaces[origin]
            .buffers
            .id_for_path(&path)
            .is_some(),
        "the buffer belongs to the workspace that asked for it"
    );
    assert!(
        h.stoat.workspaces[elsewhere]
            .buffers
            .id_for_path(&path)
            .is_none(),
        "and not to whichever one happened to be active"
    );
}

#[test]
fn a_deferred_open_clears_the_badge_it_raised() {
    use stoat::badge::BadgeSource;

    let mut h = TestHarness::with_size(80, 24);
    let origin = h.stoat.active_workspace;
    let root = Path::new("/big-badge");
    let path = root.join("huge.txt");
    let big = vec![b'x'; OPEN_SYNC_MAX_BYTES as usize + 16];
    h.fake_fs().insert_file(&path, &big);
    h.stoat.active_workspace_mut().git_root = root.to_path_buf();

    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    let elsewhere = h.create_workspace();
    h.set_active_workspace(elsewhere);

    h.settle();
    install_pending_opens(&mut h.stoat);

    assert!(
        h.stoat.workspaces[origin]
            .badges
            .find_by_source(BadgeSource::FileOpen)
            .is_none(),
        "the badge clears where it was raised, not where the user ended up"
    );
}

#[test]
fn a_deferred_open_whose_workspace_closed_is_dropped() {
    // The pane it was told to fill went with the workspace, and no other
    // workspace's pane of that key has anything to do with this file.
    let mut h = TestHarness::with_size(80, 24);
    let doomed = h.create_workspace();
    h.set_active_workspace(doomed);
    let root = Path::new("/big-closed");
    let path = root.join("huge.txt");
    let big = vec![b'x'; OPEN_SYNC_MAX_BYTES as usize + 16];
    h.fake_fs().insert_file(&path, &big);
    h.stoat.active_workspace_mut().git_root = root.to_path_buf();

    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });

    let survivor = h.create_workspace();
    h.set_active_workspace(survivor);
    h.stoat.workspaces.remove(doomed);

    h.settle();
    install_pending_opens(&mut h.stoat);

    assert!(
        h.stoat.workspaces[survivor]
            .buffers
            .id_for_path(&path)
            .is_none(),
        "the read does not fall through to whoever is left"
    );
    assert!(h.stoat.pending_file_opens.is_empty(), "and is not requeued");
}

#[test]
fn two_workspaces_opening_one_large_file_both_get_it() {
    let mut h = TestHarness::with_size(80, 24);
    let first = h.stoat.active_workspace;
    let root = Path::new("/big-shared");
    let path = root.join("huge.txt");
    let big = vec![b'x'; OPEN_SYNC_MAX_BYTES as usize + 16];
    h.fake_fs().insert_file(&path, &big);
    h.stoat.active_workspace_mut().git_root = root.to_path_buf();

    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });

    let second = h.create_workspace();
    h.set_active_workspace(second);
    h.stoat.active_workspace_mut().git_root = root.to_path_buf();
    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });

    h.settle();
    install_pending_opens(&mut h.stoat);

    assert!(
        h.stoat.workspaces[first]
            .buffers
            .id_for_path(&path)
            .is_some(),
        "the first workspace's request lands"
    );
    assert!(
        h.stoat.workspaces[second]
            .buffers
            .id_for_path(&path)
            .is_some(),
        "and the second's is not dropped as a duplicate of it"
    );
}

/// A lone latin-1 byte, which no UTF-8 decoder will take.
const NOT_UTF8: &[u8] = b"caf\xe9 au lait\n";

#[test]
fn opening_a_non_utf8_file_says_why() {
    let mut h = TestHarness::with_size(80, 24);
    let root = Path::new("/latin1");
    let path = root.join("cafe.txt");
    h.fake_fs().insert_file(&path, NOT_UTF8);
    h.stoat.active_workspace_mut().git_root = root.to_path_buf();

    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();

    assert!(
        h.stoat
            .active_workspace()
            .buffers
            .id_for_path(&path)
            .is_none(),
        "nothing opens"
    );
    let message = h.stoat.pending_message.as_deref().unwrap_or("");
    assert!(
        message.contains("cafe.txt") && message.contains("utf-8"),
        "the failure must name the file and what was wrong, got {message:?}"
    );
}

#[test]
fn a_deferred_open_of_a_non_utf8_file_says_why() {
    let mut h = TestHarness::with_size(80, 24);
    let root = Path::new("/latin1-big");
    let path = root.join("cafe.txt");
    let mut big = vec![b'x'; OPEN_SYNC_MAX_BYTES as usize + 16];
    big.extend_from_slice(NOT_UTF8);
    h.fake_fs().insert_file(&path, &big);
    h.stoat.active_workspace_mut().git_root = root.to_path_buf();

    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();
    install_pending_opens(&mut h.stoat);

    assert!(
        h.stoat
            .active_workspace()
            .buffers
            .id_for_path(&path)
            .is_none(),
        "nothing installs"
    );
    let message = h.stoat.pending_message.as_deref().unwrap_or("");
    assert!(
        message.contains("cafe.txt") && message.contains("utf-8"),
        "the deferred failure must reach the user too, got {message:?}"
    );
}

#[test]
fn small_file_opens_synchronously() {
    let mut h = TestHarness::with_size(80, 24);
    let root = Path::new("/small");
    let path = root.join("tiny.txt");
    h.fake_fs().insert_file(&path, b"hello\n");
    h.stoat.active_workspace_mut().git_root = root.to_path_buf();

    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });

    assert!(
        h.stoat
            .active_workspace()
            .buffers
            .id_for_path(&path)
            .is_some(),
        "a small file opens on the dispatch with no background read"
    );
}

#[test]
fn open_buffer_activates_live_modified_buffer() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/open-buffer-test");
    h.fake_fs().insert_file(root.join("a.txt"), b"disk-a\n");
    h.fake_fs().insert_file(root.join("b.txt"), b"disk-b\n");
    h.stoat.active_workspace_mut().git_root = root.clone();

    dispatch(
        &mut h.stoat,
        &OpenFile {
            path: root.join("a.txt"),
        },
    );
    h.settle();
    let a_id = focused_buffer_id(&mut h.stoat);
    {
        let buffer = h
            .stoat
            .active_workspace()
            .buffers
            .get(a_id)
            .expect("buffer");
        buffer.write().expect("poisoned").edit(0..0, "live-edit ");
    }

    dispatch(
        &mut h.stoat,
        &OpenFile {
            path: root.join("b.txt"),
        },
    );
    h.settle();
    assert_ne!(
        focused_buffer_id(&mut h.stoat),
        a_id,
        "focus moved to b.txt"
    );

    dispatch(
        &mut h.stoat,
        &OpenBuffer {
            path: root.join("a.txt"),
        },
    );
    h.settle();
    assert_eq!(
        focused_buffer_id(&mut h.stoat),
        a_id,
        "OpenBuffer activates the existing buffer rather than creating a new one",
    );
    let text = {
        let buffer = h
            .stoat
            .active_workspace()
            .buffers
            .get(a_id)
            .expect("buffer");
        let guard = buffer.read().expect("poisoned");
        guard.rope().to_string()
    };
    assert_eq!(
        text, "live-edit disk-a\n",
        "the live in-memory edit must survive, proving no disk reload",
    );
}

/// Open `name` under `/last-accessed` in the focused pane, returning its id.
fn open_named(h: &mut TestHarness, name: &str) -> BufferId {
    let path = Path::new("/last-accessed").join(name);
    h.fake_fs().insert_file(&path, name.as_bytes());
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/last-accessed");
    dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    focused_buffer_id(&mut h.stoat)
}

/// Open `a.txt` then `b.txt` in the focused pane, returning both ids in
/// open order. The pane ends on `b`, with `a` as the one to switch back to.
fn open_two(h: &mut TestHarness) -> (BufferId, BufferId) {
    (open_named(h, "a.txt"), open_named(h, "b.txt"))
}

/// Close `name`, a file already open under `/last-accessed`, from a second
/// pane, then focus back on the first.
///
/// Closing acts on the focused buffer, so a pane never closes a buffer out
/// of its own history. The second pane closes it out from under the first.
fn close_from_a_split(h: &mut TestHarness, name: &str) {
    dispatch(&mut h.stoat, &SplitRight);
    dispatch(
        &mut h.stoat,
        &OpenFile {
            path: Path::new("/last-accessed").join(name),
        },
    );
    h.settle();
    dispatch(&mut h.stoat, &CloseBuffer);
    h.settle();
    dispatch(&mut h.stoat, &FocusLeft);
}

#[test]
fn goto_last_accessed_alternates_between_the_pair() {
    let mut h = TestHarness::default();
    let (a, b) = open_two(&mut h);

    dispatch(&mut h.stoat, &GotoLastAccessed);
    h.settle();
    let first = focused_buffer_id(&mut h.stoat);

    dispatch(&mut h.stoat, &GotoLastAccessed);
    h.settle();
    let second = focused_buffer_id(&mut h.stoat);

    assert_eq!(
        (first, second),
        (a, b),
        "the pane walks back to the previous buffer, then returns"
    );
}

/// `g a` from select mode switches buffers and lands in normal mode, as a
/// Helix buffer switch does.
#[test]
fn g_a_from_select_mode_switches_and_lands_in_normal_mode() {
    let mut h = TestHarness::default();
    let (a, _) = open_two(&mut h);

    h.type_keys("v");
    h.type_keys("g a");
    h.settle();
    assert_eq!(
        (focused_buffer_id(&mut h.stoat), h.stoat.focused_mode()),
        (a, "normal"),
    );
}

/// The pane's only earlier buffer is the scratch it started on, which the
/// open dropped.
#[test]
fn goto_last_accessed_reports_when_the_pane_has_shown_nothing_else() {
    let mut h = TestHarness::default();
    let (_path, buffer_id) = open_path(&mut h, b"only\n");

    dispatch(&mut h.stoat, &GotoLastAccessed);
    h.settle();

    assert_eq!(
        (
            focused_buffer_id(&mut h.stoat),
            h.stoat.pending_message.as_deref()
        ),
        (buffer_id, Some("no previously shown buffer")),
        "a pane with no history stays put and says so"
    );
}

#[test]
fn a_split_inherits_the_buffer_history_of_its_origin() {
    let mut h = TestHarness::default();
    let (a, _) = open_two(&mut h);

    dispatch(&mut h.stoat, &SplitRight);
    dispatch(&mut h.stoat, &GotoLastAccessed);
    h.settle();

    assert_eq!(
        focused_buffer_id(&mut h.stoat),
        a,
        "the new pane switches back to a, as its origin does",
    );
}

#[test]
fn goto_last_accessed_reports_when_the_previous_buffer_was_closed() {
    let mut h = TestHarness::default();
    let (a, b) = open_two(&mut h);
    close_from_a_split(&mut h, "a.txt");

    dispatch(&mut h.stoat, &GotoLastAccessed);
    h.settle();

    let focused_pane = h.stoat.active_workspace().panes.focus();
    assert_eq!(
        (
            h.stoat.active_workspace().buffers.get(a).is_some(),
            focused_buffer_id(&mut h.stoat),
            h.stoat.pending_message.as_deref(),
            h.stoat
                .active_workspace()
                .panes
                .pane(focused_pane)
                .buffer_history
                .contains(&a),
        ),
        (false, b, Some("no previously shown buffer"), false),
        "a closed previous buffer reports, stays put, and leaves no entry"
    );
}

#[test]
fn goto_last_accessed_walks_past_a_closed_buffer() {
    let mut h = TestHarness::default();
    let (a, _) = open_two(&mut h);
    open_named(&mut h, "c.txt");
    close_from_a_split(&mut h, "b.txt");

    dispatch(&mut h.stoat, &GotoLastAccessed);
    h.settle();

    assert_eq!(
        focused_buffer_id(&mut h.stoat),
        a,
        "the switch passes over the closed b"
    );
}

#[test]
fn goto_last_accessed_passes_over_the_buffer_it_shows() {
    let mut h = TestHarness::default();
    let (a, _) = open_two(&mut h);
    open_named(&mut h, "c.txt");
    dispatch(&mut h.stoat, &GotoLastAccessed);
    h.settle();
    close_from_a_split(&mut h, "c.txt");

    dispatch(&mut h.stoat, &GotoLastAccessed);
    h.settle();

    assert_eq!(
        focused_buffer_id(&mut h.stoat),
        a,
        "the pane shows b, which holds the tail once c is gone"
    );
}

#[test]
fn close_buffer_drops_buffer_from_registry() {
    let mut h = TestHarness::default();
    let (_path, buffer_id) = open_path(&mut h, b"hello\n");
    assert!(h.stoat.active_workspace().buffers.get(buffer_id).is_some());
    assert_eq!(dispatch(&mut h.stoat, &CloseBuffer), UpdateEffect::Redraw);
    assert!(h.stoat.active_workspace().buffers.get(buffer_id).is_none());
}

/// The workspace keys a parse job, a diff job and its recorded version, a
/// settle timer, an index job, and a debounce to each buffer, and caches
/// each diffed file's HEAD and index blobs by path, with the file that its link
/// leads to. Nothing else drops any of it, so a session browsing hundreds of
/// files carried hundreds of doubled file texts until it exited.
#[test]
fn close_buffer_releases_its_workspace_state() {
    // A file that differs from HEAD, so the diff pipeline actually runs and
    // leaves the entries this is about.
    let mut h = TestHarness::with_size(80, 24);
    h.stage_review_scenario("/repo", &[("a.txt", "a\nb\n", "a\nc\n")]);
    h.fake_fs().insert_symlink("/repo/link.txt", "a.txt");
    h.stoat.set_diff_warm_auto(true);
    let path = PathBuf::from("/repo/link.txt");
    h.open_file(&path);
    h.settle_diff_jobs();

    let buffer_id = focused_editor_mut(&mut h.stoat).expect("editor").buffer_id;
    assert!(
        h.stoat
            .active_workspace()
            .holds_buffer_state(buffer_id, Some(&path)),
        "the open buffer accumulated state, or this proves nothing",
    );

    assert_eq!(dispatch(&mut h.stoat, &CloseBuffer), UpdateEffect::Redraw);
    assert!(
        !h.stoat
            .active_workspace()
            .holds_buffer_state(buffer_id, Some(&path)),
        "the close took every per-buffer entry and the path's cached base",
    );

    // The reopen no longer has a cached base to reuse, so it has to diff
    // again from the repo rather than come back blank.
    h.open_file(&path);
    h.settle_diff_jobs();
    let reopened = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(&path)
        .expect("the file reopened");
    let ws = h.stoat.active_workspace();
    assert!(
        ws.buffers
            .get(reopened)
            .expect("the reopened buffer")
            .read()
            .expect("buffer poisoned")
            .diff_map
            .is_some(),
        "the reopened file re-derived its diff from the repo",
    );
}

#[test]
fn close_buffer_replaces_editor_with_scratch() {
    let mut h = TestHarness::default();
    let (_path, original_id) = open_path(&mut h, b"hello\n");
    dispatch(&mut h.stoat, &CloseBuffer);
    let new_id = focused_editor_mut(&mut h.stoat).expect("editor").buffer_id;
    assert_ne!(new_id, original_id);
    let new_buffer = h
        .stoat
        .active_workspace()
        .buffers
        .get(new_id)
        .expect("scratch buffer exists");
    assert_eq!(new_buffer.read().expect("poisoned").rope().to_string(), "");
}

/// Every buffer with a path closes, the one whose file is gone too, and the
/// tab stays with its pane on a fresh scratch buffer.
#[test]
fn close_all_buffers_closes_every_path_buffer_and_keeps_the_tab() {
    let mut h = TestHarness::default();
    open_two(&mut h);
    h.stoat
        .fs_host
        .remove_file(Path::new("/last-accessed/a.txt"))
        .expect("a.txt removes");
    dispatch(&mut h.stoat, &CloseAllBuffers);

    let focused = focused_buffer_id(&mut h.stoat);
    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            ws.buffers.open_paths(),
            ws.tabs.len(),
            ws.buffers.is_untouched_scratch(focused),
            h.stoat.pending_message.as_deref(),
        ),
        (Vec::<PathBuf>::new(), 1, true, Some("closed 2 buffers")),
    );
}

/// One unsaved buffer keeps every buffer open, and the status names it.
#[test]
fn close_all_buffers_refuses_whole_with_an_unsaved_buffer() {
    let mut h = TestHarness::default();
    let (_, b) = open_two(&mut h);
    h.edit_focused(0..0, "x");
    dispatch(&mut h.stoat, &CloseAllBuffers);

    let focused = focused_buffer_id(&mut h.stoat);
    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            ws.buffers.open_paths(),
            focused,
            h.stoat.pending_message.as_deref(),
        ),
        (
            vec![
                PathBuf::from("/last-accessed/a.txt"),
                PathBuf::from("/last-accessed/b.txt")
            ],
            b,
            Some("1 unsaved: b.txt (buffer-close-all! discards)"),
        ),
    );
}

#[test]
fn force_close_all_buffers_discards_unsaved_edits() {
    let mut h = TestHarness::default();
    open_two(&mut h);
    h.edit_focused(0..0, "x");
    dispatch(&mut h.stoat, &ForceCloseAllBuffers);

    let focused = focused_buffer_id(&mut h.stoat);
    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            ws.buffers.open_paths(),
            ws.buffers.is_untouched_scratch(focused),
            h.stoat.pending_message.as_deref(),
        ),
        (Vec::<PathBuf>::new(), true, Some("closed 2 buffers")),
    );
}

/// Open `a.txt` and `c.txt` under `/last-accessed`, then `b.txt`, so the
/// focus ends on `b.txt`. With `dirty`, `c.txt` takes an unsaved edit while
/// it has the focus. Returns the ids in name order.
fn open_three(h: &mut TestHarness, dirty: bool) -> [BufferId; 3] {
    let a = open_named(h, "a.txt");
    let c = open_named(h, "c.txt");
    if dirty {
        h.edit_focused(0..0, "x");
    }
    let b = open_named(h, "b.txt");
    [a, b, c]
}

/// The paths of the open buffers that have one, in path order.
fn path_buffers(h: &TestHarness) -> Vec<PathBuf> {
    h.stoat
        .active_workspace()
        .buffers
        .summaries()
        .into_iter()
        .filter_map(|summary| summary.path)
        .collect()
}

#[test]
fn close_other_buffers_leaves_the_focused_one() {
    let mut h = TestHarness::default();
    let [_, b, _] = open_three(&mut h, false);
    dispatch(&mut h.stoat, &CloseOtherBuffers);

    assert_eq!(
        (
            path_buffers(&h),
            focused_buffer_id(&mut h.stoat),
            h.stoat.pending_message.as_deref(),
        ),
        (
            vec![PathBuf::from("/last-accessed/b.txt")],
            b,
            Some("closed 2 buffers"),
        ),
    );
}

/// The plain form closes the clean buffers and keeps the unsaved one, which
/// the pane shows, since the focused buffer is clean.
#[test]
fn close_other_buffers_keeps_an_unsaved_one_and_shows_it() {
    let mut h = TestHarness::default();
    let [_, _, c] = open_three(&mut h, true);
    dispatch(&mut h.stoat, &CloseOtherBuffers);

    assert_eq!(
        (
            path_buffers(&h),
            focused_buffer_id(&mut h.stoat),
            h.stoat.pending_message.as_deref(),
        ),
        (
            vec![
                PathBuf::from("/last-accessed/b.txt"),
                PathBuf::from("/last-accessed/c.txt"),
            ],
            c,
            Some("1 unsaved buffer remaining: c.txt"),
        ),
    );
}

#[test]
fn force_close_other_buffers_leaves_only_the_focused_one() {
    let mut h = TestHarness::default();
    let [_, b, _] = open_three(&mut h, true);
    dispatch(&mut h.stoat, &ForceCloseOtherBuffers);

    assert_eq!(
        (
            path_buffers(&h),
            focused_buffer_id(&mut h.stoat),
            h.stoat.pending_message.as_deref(),
        ),
        (
            vec![PathBuf::from("/last-accessed/b.txt")],
            b,
            Some("closed 2 buffers"),
        ),
    );
}

#[test]
fn close_returns_the_pane_to_the_buffer_it_showed_before() {
    let mut h = TestHarness::default();
    let (a, b) = open_two(&mut h);
    dispatch(&mut h.stoat, &CloseBuffer);
    h.settle();

    assert_eq!(
        (
            focused_buffer_id(&mut h.stoat),
            h.stoat.active_workspace().buffers.get(b).is_some()
        ),
        (a, false),
        "the pane shows a again and b is gone",
    );
}

#[test]
fn repeated_closes_walk_back_through_the_shown_buffers() {
    let mut h = TestHarness::default();
    let (a, b) = open_two(&mut h);
    open_named(&mut h, "c.txt");
    let close = |h: &mut TestHarness| {
        dispatch(&mut h.stoat, &CloseBuffer);
        h.settle();
        focused_buffer_id(&mut h.stoat)
    };

    let landed = [close(&mut h), close(&mut h)];
    assert_eq!(landed, [b, a], "each close returns to the buffer before");

    let last = close(&mut h);
    let ws = h.stoat.active_workspace();
    let text = ws
        .buffers
        .get(last)
        .map(|buffer| buffer.read().expect("poisoned").rope().to_string());
    assert_eq!(
        (ws.buffers.path_for(last), text),
        (None, Some(String::new())),
        "and the last close leaves a pathless empty scratch",
    );
}

/// A latched diff pane re-enters the diff on the file a close returns it to.
#[test]
fn a_close_in_the_diff_view_reopens_the_prior_file_as_a_diff() {
    let mut h = TestHarness::with_size(80, 24);
    h.stage_review_scenario(
        "/repo",
        &[("a.txt", "a\nb\n", "a\nc\n"), ("b.txt", "d\ne\n", "d\nf\n")],
    );
    h.stoat.set_diff_warm_auto(true);
    h.open_file(Path::new("/repo/a.txt"));
    h.open_file(Path::new("/repo/b.txt"));
    h.settle_diff_jobs();
    dispatch(&mut h.stoat, &DiffFiles { rev: None });
    h.settle();

    dispatch(&mut h.stoat, &CloseBuffer);
    h.settle();

    let buffer_id = focused_buffer_id(&mut h.stoat);
    let diff_view = focused_editor_mut(&mut h.stoat).expect("editor").diff_view;
    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            ws.buffers.path_for(buffer_id),
            diff_view,
            ws.panes.pane(ws.panes.focus()).diff_mode
        ),
        (Some(Path::new("/repo/a.txt")), true, true),
        "the pane returns to a.txt and shows it as a diff",
    );
}

/// A pane starts on a scratch, and a close leaves one behind. Opening a file
/// moves the pane off it, and nothing else can reach it afterward.
#[test]
fn a_pane_moving_off_an_untouched_scratch_drops_it() {
    let mut h = TestHarness::default();
    let scratch = focused_editor_mut(&mut h.stoat).expect("editor").buffer_id;
    let before = h.stoat.active_workspace().buffers.len();

    open_path(&mut h, b"hello\n");

    let ws = h.stoat.active_workspace();
    assert!(
        ws.buffers.get(scratch).is_none(),
        "the scratch the pane left goes with it",
    );
    assert_eq!(
        ws.buffers.len(),
        before,
        "so the file takes the scratch's place rather than adding to it",
    );
}

/// Typed text is what separates a scratch worth keeping from one to drop,
/// and the buffer's own dirty flag is how that is read.
#[test]
fn a_scratch_holding_typed_text_survives_the_switch() {
    let mut h = TestHarness::default();
    let scratch = focused_editor_mut(&mut h.stoat).expect("editor").buffer_id;
    {
        let buffer = h
            .stoat
            .active_workspace()
            .buffers
            .get(scratch)
            .expect("the pane opens on a scratch");
        let mut guard = buffer.write().expect("poisoned");
        guard.edit(0..0, "kept");
    }

    open_path(&mut h, b"hello\n");

    assert!(
        h.stoat
            .active_workspace()
            .buffers
            .get(scratch)
            .is_some_and(|buffer| buffer.read().expect("poisoned").dirty),
        "a scratch with unsaved text stays",
    );
}

/// A split shows the same buffer through a second editor, so the pane that
/// moves off is not the last reader.
#[test]
fn a_scratch_a_second_split_shows_survives_the_switch() {
    let mut h = TestHarness::default();
    let scratch = focused_editor_mut(&mut h.stoat).expect("editor").buffer_id;
    dispatch(&mut h.stoat, &SplitRight);
    h.settle();

    open_path(&mut h, b"hello\n");

    assert!(
        h.stoat.active_workspace().buffers.get(scratch).is_some(),
        "the split still shows it, so it is not the pane's to drop",
    );
}

/// A command that prints nothing gives an empty scratch, which draws the first
/// character typed into it.
#[test]
fn a_scratch_of_no_output_draws_the_first_character_typed() {
    let mut h = TestHarness::default();
    show_scratch_with_text(&mut h.stoat, "");
    h.snapshot();
    h.type_keys("i a");

    let editor = focused_editor_mut(&mut h.stoat).expect("editor");
    assert_eq!(editor.display_map.snapshot().display_line(0), "a");
}

/// A clean scratch behind a shell can open in that shell's place, so it stays
/// while the pane goes from the one to the other.
#[test]
fn a_scratch_behind_a_shell_opens_in_front_of_it() {
    let mut h = TestHarness::default();
    let scratch = show_scratch_with_text(&mut h.stoat, "output\n");
    dispatch(&mut h.stoat, &SaveSelection);
    h.open_shell();

    dispatch(&mut h.stoat, &OpenJumplistPicker);
    h.type_keys("enter");

    let shown = focused_buffer_id(&mut h.stoat);
    let ws = h.stoat.active_workspace();
    let text = ws.buffers.get(shown).map(|buffer| {
        let buffer = buffer.read().expect("buffer");
        buffer.snapshot.visible_text.to_string()
    });
    assert_eq!(
        (shown, text.as_deref(), ws.editors.len()),
        (scratch, Some("output\n"), 1),
    );
}

/// The magic bytes decide, so a gzip file under another name opens on the
/// synchronous path, tagged compressed and out of LSP. The plain file
/// opened first shows that the server path is live.
#[test]
fn a_gzip_file_under_another_name_opens_compressed() {
    let mut h = TestHarness::default();
    let (_, plain) = open_path(&mut h, b"hello\n");
    let packed = PathBuf::from("/close-test/packed.txt");
    h.fake_fs()
        .insert_file(&packed, test_harness::gzip(b"fn main() {}\n"));

    dispatch(&mut h.stoat, &OpenFile { path: packed });
    h.settle();
    let id = focused_buffer_id(&mut h.stoat);
    let buffers = &h.stoat.active_workspace().buffers;
    let text = buffers
        .get(id)
        .expect("buffer")
        .read()
        .expect("poisoned")
        .rope()
        .to_string();

    assert_eq!(
        (
            text,
            buffers.read_only(id),
            h.stoat.lsp_opened.contains(&plain),
            h.stoat.lsp_opened.contains(&id)
        ),
        (
            "fn main() {}\n".to_string(),
            Some(ReadOnly::Compressed),
            true,
            false
        )
    );
}

#[test]
fn close_buffer_clears_the_state_keyed_by_the_buffer() {
    let mut h = TestHarness::default();
    let (_path, buffer_id) = open_path(&mut h, b"hello\n");
    assert!(h.stoat.lsp_opened.contains(&buffer_id));

    dispatch(&mut h.stoat, &SetMark);
    h.type_keys("a");
    h.type_keys("/");
    h.type_text("hello");
    h.type_keys("enter");
    let source = (buffer_id, String::from("default"));
    h.stoat
        .pull_diagnostic_result_ids
        .insert(source.clone(), String::from("rev-1"));
    h.stoat.last_pull_diagnostic_key.insert(buffer_id, (1, 0));
    let pending = h.stoat.spawn_woken(async { None });
    h.stoat.pending_pull_diagnostics.insert(source, pending);
    let held = |h: &TestHarness| {
        let ws = h.stoat.active_workspace();
        (ws.marks.len(), ws.search_text.len())
    };
    assert_eq!(held(&h), (1, 1), "the mark and the text the keys stored");

    dispatch(&mut h.stoat, &CloseBuffer);

    assert!(!h.stoat.lsp_opened.contains(&buffer_id));
    let retained = (
        h.stoat.pull_diagnostic_result_ids.len(),
        h.stoat.last_pull_diagnostic_key.len(),
        h.stoat.pending_pull_diagnostics.len(),
        held(&h),
    );
    assert_eq!(
        retained,
        (0, 0, 0, (0, 0)),
        "result ids, pull keys, pending pulls, marks and search texts",
    );
}

#[test]
fn close_buffer_refuses_when_dirty() {
    let mut h = TestHarness::default();
    let (_path, buffer_id) = open_path(&mut h, b"hello\n");
    let buffer = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer");
    {
        let mut guard = buffer.write().expect("poisoned");
        guard.edit(0..0, "x");
    }
    assert_eq!(
        (
            dispatch(&mut h.stoat, &CloseBuffer),
            h.stoat.active_workspace().buffers.get(buffer_id).is_some(),
            h.stoat.pending_message.as_deref(),
        ),
        (
            UpdateEffect::Redraw,
            true,
            Some("1 unsaved buffer remaining: file.txt"),
        ),
        "a dirty buffer stays open, and the status names it",
    );
}

#[test]
fn force_close_buffer_discards_unsaved_edits() {
    let mut h = TestHarness::default();
    let (a, b) = open_two(&mut h);
    h.edit_focused(0..0, "x");
    dispatch(&mut h.stoat, &ForceCloseBuffer);

    let focused = focused_buffer_id(&mut h.stoat);
    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            ws.buffers.open_paths(),
            focused,
            ws.buffers.get(b).is_some(),
            h.stoat.pending_message.as_deref(),
        ),
        (vec![PathBuf::from("/last-accessed/a.txt")], a, false, None),
    );
}

/// A raw path holding a space parses as no URI at all. A notification built
/// that way reaches no server, and the document leaks open there for a
/// buffer that no longer exists.
#[test]
fn a_close_releases_the_document_by_the_uri_the_open_registered() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/close uri");
    let path = root.join("my file.txt");
    h.fake_fs().insert_file(&path, b"hello\n");
    h.stoat.active_workspace_mut().git_root = root;
    dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    dispatch(&mut h.stoat, &CloseBuffer);
    h.settle();

    let closed: Vec<String> = h
        .fake_lsp()
        .observed_closes()
        .iter()
        .map(|params| params.text_document.uri.as_str().to_string())
        .collect();
    let opened: Vec<String> = h
        .fake_lsp()
        .observed_opens()
        .iter()
        .map(|params| params.text_document.uri.as_str().to_string())
        .collect();
    assert_eq!(opened, ["file:///close%20uri/my%20file.txt"]);
    assert_eq!(closed, opened);
}

#[test]
fn close_buffer_on_scratch_buffer_succeeds() {
    let mut h = TestHarness::default();
    let editor = focused_editor_mut(&mut h.stoat).expect("editor");
    let scratch_id = editor.buffer_id;
    assert!(!editor::focused_dirty(&h.stoat));
    assert_eq!(dispatch(&mut h.stoat, &CloseBuffer), UpdateEffect::Redraw);
    assert!(h.stoat.active_workspace().buffers.get(scratch_id).is_none());
}

/// Opening an image used to report "cannot open", which reads as a broken
/// file rather than a file this is not an editor for.
#[test]
fn opening_an_image_shows_it_rather_than_refusing_it() {
    let mut h = TestHarness::with_size(40, 10);
    open_a_png(&mut h);

    let ws = h.stoat.active_workspace();
    let view = &ws.panes.pane(ws.panes.focus()).view;
    assert!(
        matches!(view, View::Image { px: (4, 2), .. }),
        "the pane shows the image and its size, got {view:?}",
    );
    assert!(
        !h.stoat
            .pending_message
            .as_deref()
            .unwrap_or_default()
            .contains("cannot open"),
        "and nothing reports it as unopenable",
    );
}

/// A walk opened from a commits list opens its first changed file over the
/// list, so an image there has to keep the list for the walk to return to.
#[test]
fn an_image_opened_over_a_commits_list_keeps_the_list_behind_it() {
    let mut h = TestHarness::with_size(90, 16);
    h.seed_linear_history("/repo", &[("a1b2c3d4", "one", &[("a.rs", "1\n")])]);
    h.open_commits("/repo");
    let list = h.stoat.active_workspace().focused_commits_id();

    open_a_png(&mut h);

    let ws = h.stoat.active_workspace();
    let focus = ws.panes.focus();
    assert_eq!(
        (
            list.is_some(),
            matches!(ws.panes.pane(focus).view, View::Image { .. }),
            commits::covered_commits(ws, focus)
        ),
        (true, true, list),
        "the image takes the pane, and the live list waits behind it"
    );
}

/// An `open` request that names a terminal records the shell behind its
/// pane before it opens its first path there, so an image in that pane
/// leaves the shell running for the pane to return to.
#[test]
fn an_image_opened_over_a_shell_the_pane_records_keeps_the_shell() {
    let mut h = TestHarness::with_size(40, 10);
    open_a_png(&mut h);
    let shell = h.open_shell();

    h.open_from_shell(shell, Path::new("/repo/pic.png"));

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            matches!(ws.panes.pane(ws.panes.focus()).view, View::Image { .. }),
            ws.terms.contains_key(shell)
        ),
        (true, true),
        "the image opens in the shell's pane, and the recorded shell lives on"
    );
}

/// An image and a database have no buffer. Each of them still leaves the shell
/// whose pane it opens in behind it, and a quit returns to that shell. A
/// changes view over the shell comes down first and gives back its width.
#[test]
fn a_file_without_a_buffer_leaves_the_shell_behind_it() {
    let opened = |changes: bool, open: fn(&mut TestHarness)| {
        let mut h = TestHarness::with_size(40, 10);
        h.stage_review_scenario("/repo", &[("a.rs", "a\n", "A\n")]);
        let shell = View::Terminal(h.open_shell());
        if changes {
            dispatch(&mut h.stoat, &DiffChanges);
        }

        open(&mut h);
        let (shown, behind, wide) = {
            let ws = h.stoat.active_workspace();
            let pane = ws.panes.pane(ws.panes.focus());
            let wide = ws.panes.widened().is_some();
            (view_kind(&pane.view), pane.prev_view.clone(), wide)
        };
        dispatch(&mut h.stoat, &Quit);

        let ws = h.stoat.active_workspace();
        (
            shown,
            behind.as_ref() == Some(&shell),
            wide,
            ws.panes.pane(ws.panes.focus()).view == shell,
            ws.terms.len(),
        )
    };
    let [image, table] = ["image", "table"].map(|kind| (kind, true, false, true, 1));
    assert_eq!(
        [
            opened(false, open_a_png),
            opened(true, open_a_png),
            opened(false, open_a_database),
            opened(true, open_a_database),
        ],
        [image, image, table, table],
    );
}

/// An image and a database open over a changes view as a text file does. The
/// stack parks with its folds and its focused file for the next changes view,
/// and the commits list beneath waits behind the file. A Run view and an agent
/// end both.
#[test]
fn a_file_without_a_buffer_parks_the_changes_view_it_opens_over() {
    let stack = |h: &TestHarness| {
        let state = h.stoat.active_workspace().focused_diff_changes();
        let state = state.expect("a changes view");
        let excerpts = state.excerpts.iter();
        let folds = excerpts.map(|excerpt| (excerpt.editor_id, excerpt.collapsed));
        (state.focused, folds.collect::<Vec<_>>())
    };
    let opened = |open: fn(&mut TestHarness)| {
        let mut h = TestHarness::with_size(90, 16);
        h.stage_review_scenario("/repo", &[("a.rs", "a\n", "A\n"), ("b.rs", "b\n", "B\n")]);
        h.open_commits("/repo");
        dispatch(&mut h.stoat, &DiffChanges);
        h.settle();

        let ws = h.stoat.active_workspace_mut();
        let id = ws.focused_diff_changes_id().expect("a changes view");
        diff_changes::toggle_file(&mut ws.diff_changes_views[id], &mut ws.editors, 0);
        let left = stack(&h);

        open(&mut h);
        let ws = h.stoat.active_workspace();
        let pane = ws.panes.pane(ws.panes.focus());
        let shown = view_kind(&pane.view);
        let behind = pane.prev_view.as_ref().map(view_kind);

        dispatch(&mut h.stoat, &DiffChanges);
        (shown, behind, stack(&h) == left)
    };

    assert_eq!(
        [
            opened(|h| {
                h.fake_fs().insert_file("/repo/c.rs", "c\n");
                h.open_file(Path::new("/repo/c.rs"));
            }),
            opened(open_a_png),
            opened(open_a_database),
            opened(|h| {
                dispatch(&mut h.stoat, &OpenRun);
            }),
            opened(|h| {
                dispatch(&mut h.stoat, &SpawnClaude);
            }),
        ],
        [
            ("editor", Some("commits"), true),
            ("image", Some("commits"), true),
            ("table", Some("commits"), true),
            ("run", None, false),
            ("agent", None, false),
        ],
    );
}

/// Seed a database with one table at `/repo/sales.duckdb` and open it in the
/// focused pane.
fn open_a_database(h: &mut TestHarness) {
    let path = Path::new("/repo/sales.duckdb");
    h.fake_fs().insert_file(path, "");
    h.fake_duck
        .seed(path, "create table sales (id int)")
        .expect("the database seeds");

    h.open_file(path);
}

/// Write a 4x2 PNG to `/repo/pic.png` and open it in the focused pane.
fn open_a_png(h: &mut TestHarness) {
    let png = {
        let buffer = image::RgbaImage::from_pixel(4, 2, image::Rgba([1, 2, 3, 255]));
        let mut out = std::io::Cursor::new(Vec::new());
        buffer
            .write_to(&mut out, image::ImageFormat::Png)
            .expect("encode png");
        out.into_inner()
    };
    h.fake_fs().insert_file("/repo/pic.png", png);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");

    dispatch(
        &mut h.stoat,
        &OpenFile {
            path: PathBuf::from("/repo/pic.png"),
        },
    );
    h.settle();
}

/// A background open normalizes and ropes off the run loop, so what
/// installs is a rope and the ending it was read with.
///
/// Neither survives the pool by accident. The rope is what the read
/// produced, and the ending is a fact about the file the rope no longer
/// holds, since normalizing is what took the terminators out of it.
#[test]
fn a_large_crlf_file_installs_its_rope_and_its_ending() {
    let mut h = TestHarness::with_size(80, 24);
    let root = Path::new("/big");
    let path = root.join("crlf.txt");

    let line = b"a line of text\r\n";
    let mut big = Vec::new();
    while big.len() <= OPEN_SYNC_MAX_BYTES as usize {
        big.extend_from_slice(line);
    }
    let lines = big.len() / line.len();
    h.fake_fs().insert_file(&path, &big);
    h.stoat.active_workspace_mut().git_root = root.to_path_buf();

    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();

    // Read before the install takes it, which is where the pool's work
    // shows. A read that only fetches bytes leaves text here and the run
    // loop the same walk over the file to do.
    {
        let pending = h.stoat.pending_file_opens.first().expect("one read is out");
        let held = pending.result.lock().expect("pending open mutex");
        let Some(Ok(OpenContent::Rope { rope, ending, .. })) = held.as_ref() else {
            panic!("the pool hands back a rope, not the bytes it read")
        };
        assert_eq!(*ending, LineEnding::Crlf, "with the ending it detected");
        assert_eq!(
            rope.len(),
            lines * (line.len() - 1),
            "and normalized before building",
        );
    }

    install_pending_opens(&mut h.stoat);

    let ws = h.stoat.active_workspace();
    let buffer_id = ws
        .buffers
        .id_for_path(&path)
        .expect("the buffer installs once the read finishes");
    assert_eq!(
        ws.buffers.line_ending(buffer_id),
        LineEnding::Crlf,
        "the ending the pool detected is what the buffer writes back with",
    );

    let rope = ws
        .buffers
        .get(buffer_id)
        .expect("buffer")
        .read()
        .expect("poisoned")
        .rope()
        .clone();
    assert_eq!(
        rope.len(),
        lines * (line.len() - 1),
        "and the rope holds the file with one terminator byte per line gone",
    );
}

/// A `.kit` file keeps the version its tokens were lexed at, which closing it
/// drops with the rest of its state.
#[test]
fn closing_a_kit_buffer_releases_its_lexed_version() {
    let mut h = TestHarness::with_size(80, 24);
    let path = h.write_file("q.kit", "filter a\n");
    h.open_file(&path);
    h.snapshot();
    let buffer_id = focused_buffer_id(&mut h.stoat);
    let holds = |h: &TestHarness| {
        h.stoat
            .active_workspace()
            .holds_buffer_state(buffer_id, Some(&path))
    };
    let open = holds(&h);

    assert_eq!(dispatch(&mut h.stoat, &CloseBuffer), UpdateEffect::Redraw);
    assert_eq!((open, holds(&h)), (true, false));
}
