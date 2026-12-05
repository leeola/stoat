use ratatui::{
    buffer::{Buffer, Cell},
    layout::Rect,
};
use std::{collections::BTreeMap, ops::Range, path::PathBuf};
use stoat::{
    file_finder::FileFinder,
    render::{
        chrome::{ISLAND_BOTTOM, ISLAND_GAP, ISLAND_SIDE, ISLAND_TOP},
        editor::resolve_chrome,
        file_finder::{finder_layout, paint_preview_header, render_file_finder, FinderLayout},
    },
    test_fixture::{column_rules, plate_islands},
    theme::{scope, Theme},
    workspace::Workspace,
    EventLoop,
};
use stoat_widgets::ApcScene;
use stoatty_protocol::command::{decode_stream, BarCommand, Command, TextRunCommand};

/// A query that matches no file keeps the full box. The list's first row
/// reads `no file matches ` in the muted color and then the query in the
/// text color. The preview's cells, its path header's among them, read
/// `no preview` in the disabled color, centered.
#[test]
fn a_finder_with_no_match_keeps_its_full_box() {
    let mut h = stoat::test_harness::TestHarness::default();
    let root = PathBuf::from("/no-match");
    h.fake_fs()
        .insert_files([(root.join("a.rs"), "fn a() {}".as_bytes())]);
    h.stoat.active_workspace_mut().git_root = root;
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenFileFinder);
    h.settle();
    h.type_text("zzqxj");
    h.settle();
    let mut finder = h.stoat.file_finder.take().expect("the finder is open");
    let theme = h.stoat.theme.clone();
    let chrome = resolve_chrome(&theme);
    let area = Rect::new(0, 0, 200, 40);
    let mut buf = Buffer::empty(area);
    render_file_finder(
        &mut finder,
        h.stoat.active_workspace_mut(),
        None,
        &BTreeMap::new(),
        &theme,
        &chrome,
        area,
        0,
        None,
        None,
        false,
        &mut buf,
        &mut ApcScene::new(),
    );

    let layout = finder_layout(area, &finder, None, 0, None, None).expect("the finder fits");
    let preview = layout.preview.expect("a preview beside the list");
    let pane = layout
        .preview_header
        .map_or(preview, |header| header.union(preview));
    let (list, middle) = (layout.list, pane.y + pane.height / 2);
    let note_x = pane.x + (pane.width - 10) / 2;
    let read = |x: u16, y: u16, len: u16| {
        (x..x + len)
            .map(|x| buf[(x, y)].symbol())
            .collect::<String>()
    };
    let fg = |name: &str| theme.get(name).fg;
    assert_eq!(
        (
            finder.shows_no_match(),
            read(list.x + 1, list.y, 21),
            [buf[(list.x + 1, list.y)].fg, buf[(list.x + 17, list.y)].fg],
            read(note_x, middle, 10),
            buf[(note_x, middle)].fg,
        ),
        (
            true,
            "no file matches zzqxj".to_owned(),
            [fg(scope::UI_TEXT_MUTED), fg(scope::UI_TEXT)].map(Option::unwrap),
            "no preview".to_owned(),
            fg(scope::UI_TEXT_DISABLED).unwrap(),
        ),
    );
}

/// A finder whose preview pads its top gives the path header one row, and
/// the preview starts on the row under it. With no pad the header keeps
/// its two rows.
#[test]
fn a_pixel_preview_header_takes_one_row() {
    let mut h = stoat::test_harness::TestHarness::default();
    let root = PathBuf::from("/header-rows");
    h.fake_fs()
        .insert_files([(root.join("a.rs"), "fn a() {}".as_bytes())]);
    h.stoat.active_workspace_mut().git_root = root;
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenFileFinder);
    h.settle();
    let mut finder = h.stoat.file_finder.take().expect("the finder is open");
    let area = Rect::new(0, 0, 200, 40);
    let mut rows = |pad: [u8; 4]| {
        finder.active_core().preview.pad = pad;
        let layout = finder_layout(area, &finder, None, 0, None, None).expect("the finder fits");
        let header = layout.preview_header.expect("a preview header");
        let preview = layout.preview.expect("a preview beside the list");
        (header.height, preview.y - header.y)
    };

    assert_eq!([rows([0, 5, 0, 0]), rows([0; 4])], [(1, 1), (2, 2)]);
}

/// The header ends in one pill per scope, `all`, `modified`, and
/// `workspaces` for a finder over files. Under a dead scene the active
/// scope's pill takes the `ui.chip` background, and each other pill reads in
/// `ui.text.muted` with no chip background. Shift-Tab moves the chip
/// background to `modified`.
#[test]
fn the_header_names_each_scope_and_boxes_the_active_one() {
    let mut h = stoat::test_harness::TestHarness::default();
    let root = PathBuf::from("/pills");
    h.fake_fs()
        .insert_files([(root.join("a.rs"), "fn a() {}".as_bytes())]);
    h.stoat.active_workspace_mut().git_root = root;
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenFileFinder);
    h.settle();
    let mut finder = h.stoat.file_finder.take().expect("the finder is open");
    let theme = h.stoat.theme.clone();
    let chip = theme.get(scope::UI_CHIP).bg.expect("a chip background");
    let muted = theme.get(scope::UI_TEXT_MUTED).fg.expect("a muted color");

    let before = header_end(&mut finder, h.stoat.active_workspace_mut(), &theme);
    finder.toggle_scope();
    let after = header_end(&mut finder, h.stoat.active_workspace_mut(), &theme);

    let text: String = before.iter().map(Cell::symbol).collect();
    let chipped = |cells: &[Cell]| cells.iter().all(|cell| cell.bg == chip);
    let plain = before[6..16]
        .iter()
        .all(|cell| cell.fg == muted && cell.bg != chip);
    assert_eq!(
        (text, chipped(&before[..5]), plain, chipped(&after[6..16])),
        (" all   modified   workspaces ".to_owned(), true, true, true),
    );
}

/// The Buffer Finder names itself `Buffers` and pills its two scopes. The
/// rows of the two unsaved buffers end in a dot, a glyph under a dead scene,
/// and the row of the saved one ends blank. The key line names the Buffer
/// Finder's own keys.
#[test]
fn the_buffer_finder_reads_buffers_and_names_its_keys() {
    let mut h = stoat::test_harness::TestHarness::default();
    let root = PathBuf::from("/buffers");
    h.fake_fs().insert_files([
        (root.join("a.rs"), "fn a() {}".as_bytes()),
        (root.join("b.rs"), "fn b() {}".as_bytes()),
        (root.join("c.rs"), "fn c() {}".as_bytes()),
    ]);
    h.stoat.active_workspace_mut().git_root = root.clone();
    for name in ["a.rs", "b.rs", "c.rs"] {
        let path = root.join(name);
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenFile { path });
    }
    h.settle();
    for name in ["a.rs", "c.rs"] {
        let buffers = &h.stoat.active_workspace().buffers;
        let id = buffers
            .id_for_path(&root.join(name))
            .expect("an open buffer");
        let buffer = buffers.get(id).expect("a buffer");
        buffer.write().expect("poisoned").edit(0..0, "// ");
    }
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenBufferPicker);
    h.settle();
    let mut finder = h.stoat.file_finder.take().expect("the finder is open");
    let theme = h.stoat.theme.clone();

    let (buf, layout) = painted_finder(&mut finder, h.stoat.active_workspace_mut(), &theme);

    let text = |y: u16, xs: Range<u16>| xs.map(|x| buf[(x, y)].symbol()).collect::<String>();
    let (inner, list) = (layout.inner, layout.list);
    let header = text(inner.y, inner.left()..inner.right());
    let rows: Vec<(String, String)> = (list.y..list.y + 3)
        .map(|y| {
            let label = text(y, list.left()..list.right() - 1).trim().to_owned();
            (label, buf[(list.right() - 1, y)].symbol().to_owned())
        })
        .collect();
    let footer = layout.footer.expect("a key line");
    let keys = text(footer.y, footer.left()..footer.right());
    assert_eq!(
        (
            header.starts_with("Buffers "),
            header.ends_with(" buffers   modified "),
            rows,
            keys.trim_end(),
        ),
        (
            true,
            true,
            vec![
                ("a.rs".to_owned(), "\u{25cf}".to_owned()),
                ("b.rs".to_owned(), " ".to_owned()),
                ("c.rs".to_owned(), "\u{25cf}".to_owned()),
            ],
            " Enter switch  S-Tab scope  Esc close",
        ),
        "the header reads {header:?}",
    );
}

/// The File Finder's key line names its open, scope, and close keys.
#[test]
fn the_file_finder_key_line_reads_open_scope_and_close() {
    let mut h = stoat::test_harness::TestHarness::default();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenFileFinder);
    h.settle();
    let mut finder = h.stoat.file_finder.take().expect("the finder is open");
    let theme = h.stoat.theme.clone();

    let (buf, layout) = painted_finder(&mut finder, h.stoat.active_workspace_mut(), &theme);
    let footer = layout.footer.expect("a key line");
    let keys: String = (footer.left()..footer.right())
        .map(|x| buf[(x, footer.y)].symbol())
        .collect();
    assert_eq!(keys.trim_end(), " Enter open  S-Tab scope  Esc close");
}

/// The 29 cells that end the header row of `finder`, painted into a 200 by
/// 40 area under a dead scene.
fn header_end(finder: &mut FileFinder, ws: &mut Workspace, theme: &Theme) -> Vec<Cell> {
    let (buf, layout) = painted_finder(finder, ws, theme);
    let end = layout.inner.right();
    (end - 29..end)
        .map(|x| buf[(x, layout.inner.y)].clone())
        .collect()
}

/// Paint `finder` into a 200 by 40 area under a dead scene, and return the
/// cells and the finder's layout in that area.
fn painted_finder(
    finder: &mut FileFinder,
    ws: &mut Workspace,
    theme: &Theme,
) -> (Buffer, FinderLayout) {
    let area = Rect::new(0, 0, 200, 40);
    let chrome = resolve_chrome(theme);
    let mut buf = Buffer::empty(area);
    let mut scene = ApcScene::new();
    scene.set_live(false);
    render_file_finder(
        finder,
        ws,
        None,
        &BTreeMap::new(),
        theme,
        &chrome,
        area,
        0,
        None,
        None,
        false,
        &mut buf,
        &mut scene,
    );
    let layout = finder_layout(area, finder, None, 0, None, None).expect("the finder fits");
    (buf, layout)
}

/// Under the plate look the list and the preview with its path header draw
/// as Islands that face each other across the separator column, which
/// draws no rule.
#[test]
fn under_the_plate_the_list_and_the_preview_draw_as_islands() {
    let mut h = stoat::test_harness::TestHarness::default();
    let root = PathBuf::from("/islands");
    h.fake_fs()
        .insert_files([(root.join("a.rs"), "fn a() {}".as_bytes())]);
    h.stoat.active_workspace_mut().git_root = root;
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenFileFinder);
    h.settle();
    let mut finder = h.stoat.file_finder.take().expect("the finder is open");
    let theme = h.stoat.theme.clone();
    let chrome = resolve_chrome(&theme);
    let area = Rect::new(0, 0, 200, 40);
    let mut buf = Buffer::empty(area);
    let mut scene = ApcScene::new();
    scene.set_nudge_protocol(true);
    render_file_finder(
        &mut finder,
        h.stoat.active_workspace_mut(),
        None,
        &BTreeMap::new(),
        &theme,
        &chrome,
        area,
        0,
        None,
        None,
        false,
        &mut buf,
        &mut scene,
    );

    let layout = finder_layout(area, &finder, None, 0, None, None).expect("the finder fits");
    let preview = layout.preview.expect("a preview beside the list");
    let pane = layout
        .preview_header
        .map_or(preview, |header| header.union(preview));
    assert_eq!(
        (
            plate_islands(&theme, &scene),
            column_rules(&scene, layout.list.right())
        ),
        (
            vec![
                (
                    layout.list,
                    [ISLAND_TOP, ISLAND_GAP, ISLAND_BOTTOM, ISLAND_SIDE]
                ),
                (pane, [ISLAND_TOP, ISLAND_SIDE, ISLAND_BOTTOM, ISLAND_GAP]),
            ],
            0,
        ),
    );
}

/// The commands that the preview header of a finder over `src/a.rs` of 3
/// lines draws into `header` under the plate look, without the ends of the
/// text runs, and whether every cell stays blank.
fn plate_header_commands(header: Rect) -> (Vec<Command>, bool) {
    let mut h = stoat::test_harness::TestHarness::with_size(200, 40);
    let root = PathBuf::from("/header");
    h.fake_fs()
        .insert_files([(root.join("src/a.rs"), "one\ntwo\nthree".as_bytes())]);
    h.stoat.active_workspace_mut().git_root = root;
    h.type_keys("space p");
    h.settle();
    h.stoat.render();
    let finder = h.stoat.file_finder.take().expect("the finder is open");
    let src = r##"theme t {
            ui.surface.ground.bg = "#0c0e11";
            ui.background.bg = "#17191e";
            ui.text.fg = "#010101";
            ui.text.muted.fg = "#020202";
            ui.tag.rust.fg = "#030303";
            ui.divider.fg = "#040404";
        }"##;
    let (config, _) = stoat_config::parse(src);
    let theme = Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads");
    let area = Rect::new(0, 0, 80, 10);
    let mut buf = Buffer::empty(area);
    let mut scene = ApcScene::new();
    scene.set_nudge_protocol(true);
    paint_preview_header(
        &finder,
        header,
        None,
        &theme,
        h.stoat.active_workspace_mut(),
        &mut buf,
        &mut scene,
    );
    let commands = decode_stream(scene.bytes())
        .into_iter()
        .filter(|command| *command != Command::TextRunEnd)
        .collect();
    (commands, buf == Buffer::empty(area))
}

fn header_run(col: i16, text: &str, color: [u8; 3]) -> Command {
    Command::TextRun(TextRunCommand {
        col,
        row: 80,
        scale: 256,
        color,
        bg: None,
        bold: false,
        italic: false,
        follow: 0,
        anchor: None,
        text: text.to_owned(),
    })
}

fn header_rule(width: u16) -> Command {
    Command::Bar(BarCommand {
        x: 640,
        y: 96,
        width,
        height: 1,
        color: [4, 4, 4],
        occludes: false,
        hatch: None,
        radius: 0,
        corners: 0,
    })
}

/// Under the plate look the preview header draws its path from col 16 of
/// its first row and its shown lines ending 14 sixteenths inside it, both
/// 1 px right and 1 px over the row, and its rule 2 px into its second row
/// and 5 sixteenths past its right edge. Its rows hold no glyph.
#[test]
fn a_plate_preview_header_draws_its_path_and_lines_as_nudged_runs() {
    assert_eq!(
        plate_header_commands(Rect::new(40, 5, 30, 2)),
        (
            vec![
                Command::Nudge([1, -1]),
                header_run(656, "src/", [2, 2, 2]),
                header_run(720, "a", [1, 1, 1]),
                header_run(736, ".rs", [3, 3, 3]),
                header_run(962, "lines 1\u{2013}3", [2, 2, 2]),
                Command::Nudge([0, 2]),
                header_rule(485),
                Command::Nudge([0, 0]),
            ],
            true,
        )
    );
}

/// A plate header 13 cells wide puts the lines at col 50 and stops the path
/// at col 36, where `src/a.rs` does not fit, so it keeps the name and clips
/// it there, after `a`.
#[test]
fn a_narrow_plate_preview_header_keeps_the_name() {
    assert_eq!(
        plate_header_commands(Rect::new(40, 5, 13, 2)).0,
        [
            Command::Nudge([1, -1]),
            header_run(656, "a", [1, 1, 1]),
            header_run(690, "lines 1\u{2013}3", [2, 2, 2]),
            Command::Nudge([0, 2]),
            header_rule(213),
            Command::Nudge([0, 0]),
        ]
    );
}
