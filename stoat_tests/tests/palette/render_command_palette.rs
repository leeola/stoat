use ratatui::{buffer::Buffer, layout::Rect};
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
};
use stoat::{
    cli_spec::RG_HELP,
    command_palette::PaletteBlock,
    host::ShellOutput,
    render::{
        chrome::{ISLAND_BOTTOM, ISLAND_GAP, ISLAND_SIDE, ISLAND_TOP},
        command_palette::{
            PIXEL_DOC_EDGE, PIXEL_LIST_EDGE, block_pixels, palette_arg_layout,
            render_command_palette, run_block_origin,
        },
        editor::resolve_chrome,
    },
    run::Cmd,
    test_fixture::{
        plate_islands,
        render_command_palette::{M1, layout},
        row_rules,
    },
    test_harness::TestHarness,
    theme::Theme,
    theme_colors::style_rgb,
};
use stoatty_protocol::command::{Command, Edge, decode_stream};

/// The list of a file argument names its open, completion, scope, and
/// history keys.
#[test]
fn the_file_argument_key_line_reads_open_complete_scope_and_history() {
    assert_eq!(
        arg_key_line(":o "),
        " Enter open  Tab complete  S-Tab scope  \u{2191} history",
    );
}

/// The key line of an argument stage names `C-Enter` after its `Enter`
/// pair while the parsed command starts a Cmd, as the built-in `run` and a
/// `block` command do and `cd` does not. The list of a `dir` argument
/// names it too.
#[test]
fn the_typing_key_line_offers_run_as_job_for_a_cmd() {
    let key_line = |input: &str| {
        let mut h = TestHarness::with_size(160, 50);
        h.stoat.reload_user_config(concat!(
            "command greet { arg who = text; run = shell(\"echo {who}\"); }\n",
            "command look { arg at = dir; run = shell(\"ls {at}\"); }",
        ));
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCommandPalette);
        h.type_text(input);
        h.settle();
        h.snapshot();
        h.rendered_text()
            .replace('\u{2500}', " ")
            .lines()
            .find(|row| row.contains("Tab complete"))
            .expect("a key line")
            .to_owned()
    };
    let [greet, run, cd, look] = ["greet x", "run ls", "cd x", "look x"].map(key_line);

    assert_eq!(
        [
            greet.contains("Enter run  C-Enter run as Job  Tab complete"),
            run.contains("C-Enter run as Job"),
            cd.contains("C-Enter"),
            look.contains("Enter run  C-Enter run as Job  Tab complete"),
        ],
        [true, true, false, true],
        "{greet:?} {run:?} {cd:?} {look:?}",
    );
}

/// Every other argument list keeps the palette's key line, whose Enter
/// runs the command.
#[test]
fn any_other_argument_keeps_the_palette_key_line() {
    assert_eq!(
        arg_key_line(":cd "),
        " Enter run  Tab complete  S-Tab scope  \u{2191} history",
    );
}

/// The key line of the palette after `keys`, painted into a 200 by 40 area
/// under a dead scene, with its trailing blanks cut.
fn arg_key_line(keys: &str) -> String {
    let mut h = TestHarness::default();
    h.type_text(keys);
    h.settle();
    let mut palette = h.stoat.command_palette.take().expect("the palette is open");
    let theme = h.stoat.theme.clone();
    let chrome = resolve_chrome(&theme);
    let area = Rect::new(0, 0, 200, 40);
    let mut buf = Buffer::empty(area);
    let mut scene = stoat_widgets::ApcScene::new();
    scene.set_live(false);
    render_command_palette(
        &mut palette,
        h.stoat.active_workspace_mut(),
        None,
        &BTreeMap::new(),
        &theme,
        &chrome,
        area,
        0,
        None,
        0,
        &HashMap::new(),
        false,
        &mut buf,
        &mut scene,
    );

    let footer = palette_arg_layout(area, &palette, None, 0, None)
        .expect("the palette fits")
        .footer;
    let text: String = (footer.left()..footer.right())
        .map(|x| buf[(x, footer.y)].symbol())
        .collect();
    text.trim_end().to_owned()
}

/// Under the plate look the command list and the doc pane draw as Islands
/// stacked across the separator row, which draws no rule.
#[test]
fn under_the_plate_the_list_and_the_doc_pane_draw_as_islands() {
    let mut h = TestHarness::default();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCommandPalette);
    let mut palette = h.stoat.command_palette.take().expect("the palette is open");
    let theme = h.stoat.theme.clone();
    let chrome = resolve_chrome(&theme);
    let area = Rect::new(0, 0, 200, 40);
    let mut buf = Buffer::empty(area);
    let mut scene = stoat_widgets::ApcScene::new();
    scene.set_nudge_protocol(true);
    render_command_palette(
        &mut palette,
        h.stoat.active_workspace_mut(),
        None,
        &BTreeMap::new(),
        &theme,
        &chrome,
        area,
        0,
        None,
        0,
        &HashMap::new(),
        false,
        &mut buf,
        &mut scene,
    );

    let layout = layout(area, palette.list_rows_hint(), 0);
    assert_eq!(
        (
            plate_islands(&theme, &scene),
            row_rules(&scene, layout.doc.y - 1)
        ),
        (
            vec![
                (
                    layout.list,
                    [ISLAND_TOP, ISLAND_SIDE, ISLAND_GAP, ISLAND_SIDE]
                ),
                (
                    layout.doc,
                    [ISLAND_GAP, ISLAND_SIDE, ISLAND_BOTTOM, ISLAND_SIDE]
                ),
            ],
            0,
        ),
    );
}

/// A pixel pick list whose command failed draws the command's text as one
/// run in `ui.error` where a row's label starts, 1 px into the list's first
/// row.
#[test]
fn a_failed_pixel_pick_list_draws_its_text_where_a_label_starts() {
    let failed = ShellOutput {
        stdout: Vec::new(),
        stderr: b"ls: no such dir\n".to_vec(),
        exit_code: 1,
    };
    let mut h = pick_palette(r#"pick("ls")"#, failed);
    let (commands, _) = pixel_palette(&mut h);
    let list = stoat::render::modal_surfaces::boxed_modal_surfaces(&h.stoat)
        .expect("the palette is open")
        .list;
    let error = style_rgb(h.stoat.theme.get(stoat::theme::scope::UI_ERROR).fg);

    let at = commands.iter().position(
        |command| matches!(command, Command::TextRun(run) if run.text == "ls: no such dir"),
    );
    let note = at.and_then(|at| match (&commands[at - 1], &commands[at]) {
        (Command::Nudge(nudge), Command::TextRun(run)) => {
            Some((*nudge, run.row, run.col, Some(run.color)))
        },
        _ => None,
    });
    assert_eq!(
        note,
        Some(([0, 1], list.y as i16 * 16, list.x as i16 * 16 + 16, error))
    );
}

/// A pixel pick list beside a preview boxes its selected row 1 px inside
/// the list's left end and 3 px inside its right end, by the preview's
/// Island.
#[test]
fn a_pixel_pick_list_beside_a_preview_boxes_its_row_three_pixels_in() {
    let rows = ShellOutput {
        stdout: b"a\nb\n".to_vec(),
        stderr: Vec::new(),
        exit_code: 0,
    };
    let mut h = pick_palette(r#"pick("ls", preview: "cat {line}")"#, rows);
    let (commands, _) = pixel_palette(&mut h);
    let list = stoat::render::modal_surfaces::boxed_modal_surfaces(&h.stoat)
        .expect("the palette is open")
        .list;

    let boxes: Vec<(i16, u16)> = commands
        .iter()
        .filter_map(|command| match command {
            Command::Bar(bar) if bar.y == list.y as i16 * 16 && bar.radius == 4 => {
                Some((bar.x, bar.width))
            },
            _ => None,
        })
        .collect();
    assert_eq!(boxes, [(list.x as i16 * 16 + 2, list.width * 16 - 7)]);
}

/// A pixel `cli` list draws its flags as pixel rows, the first flag's label
/// bold where a row's label starts, and pages by the rows that fit. Its doc
/// island takes the pixel doc's edges, 8 px under the list's Island and
/// 2 px over the doc's first row, and its name line draws as a run.
#[test]
fn a_pixel_cli_list_draws_pixel_rows_over_a_pixel_doc() {
    let mut h = TestHarness::with_size(120, 30);
    let help = ShellOutput {
        stdout: RG_HELP.as_bytes().to_vec(),
        stderr: Vec::new(),
        exit_code: 0,
    };
    h.fake_shell.set_response("rg --help", help);
    h.stoat
        .reload_user_config(r#"command rg = cli("rg", output: notify);"#);
    h.type_text(":rg -");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();
    let (commands, islands) = pixel_palette(&mut h);
    let list = stoat::render::modal_surfaces::boxed_modal_surfaces(&h.stoat)
        .expect("the palette is open")
        .list;
    let palette = h.stoat.command_palette.as_ref().expect("palette open");
    let (_, _, cli) = palette.cli_list.as_ref().expect("a cli list");

    let at = |row: u16, col: u16| {
        commands.iter().any(|command| {
            matches!(command, Command::TextRun(run)
                if run.row == row as i16 * 16 && run.col == col as i16 * 16 + 16 && run.bold)
        })
    };
    let doc_name = commands.iter().any(|command| {
        matches!(command, Command::TextRun(run)
            if run.text == "rg" && run.row >= list.bottom() as i16 * 16)
    });
    let edges: Vec<[Edge; 4]> = islands.into_iter().map(|(_, edges)| edges).collect();
    assert_eq!(
        (at(list.y, list.x), cli.viewport_rows, doc_name, edges),
        (
            true,
            Some(M1.fit(list.height)),
            true,
            vec![
                [ISLAND_TOP, ISLAND_SIDE, PIXEL_LIST_EDGE, ISLAND_SIDE],
                [PIXEL_DOC_EDGE, ISLAND_SIDE, ISLAND_BOTTOM, ISLAND_SIDE],
            ],
        ),
    );
}

/// A 120 by 30 harness with the command `peek`, whose argument is the pick
/// `pick`, open in the palette over the list of `ls`, which the fake shell
/// answers with `output`.
fn pick_palette(pick: &str, output: ShellOutput) -> TestHarness {
    let mut h = TestHarness::with_size(120, 30);
    h.stoat.reload_user_config(&format!(
        r#"command peek {{ arg f = {pick}; run = shell("cat {{f}}"); }}"#
    ));
    h.fake_shell.set_response("ls", output);
    h.type_text(":peek ");
    let _ = h.snapshot();
    h.settle();
    let _ = h.snapshot();
    h
}

/// The commands and the Islands that [`pixel_palette_on`] answers for the cell
/// of [`M1`].
fn pixel_palette(h: &mut TestHarness) -> (Vec<Command>, Vec<(Rect, [Edge; 4])>) {
    pixel_palette_on(h, M1.cell)
}

/// The commands, less the ends of their runs, that the open palette of `h`
/// paints into the harness's area under a live scene whose lists lay their
/// rows out by a `cell` of that many px at the display scale of [`M1`], for a
/// terminal that starts a page at its pool's inset and reads `ink` frames, and
/// the Islands among them.
fn pixel_palette_on(h: &mut TestHarness, cell: [u16; 2]) -> (Vec<Command>, Vec<(Rect, [Edge; 4])>) {
    let mut palette = h.stoat.command_palette.take().expect("the palette is open");
    let specs = std::mem::take(&mut h.stoat.cli_specs);
    let theme = h.stoat.theme.clone();
    let chrome = resolve_chrome(&theme);
    let area = h.stoat.size();
    let mut buf = Buffer::empty(area);
    let mut scene = stoat_widgets::ApcScene::new();
    scene.set_nudge_protocol(true);
    scene.set_scaled_cell(Some(cell));
    scene.set_pixel_rows(Some((cell, M1.scale)));
    scene.set_ink_protocol(true);
    render_command_palette(
        &mut palette,
        h.stoat.active_workspace_mut(),
        None,
        &BTreeMap::new(),
        &theme,
        &chrome,
        area,
        0,
        None,
        0,
        &specs,
        true,
        &mut buf,
        &mut scene,
    );
    h.stoat.command_palette = Some(palette);
    h.stoat.cli_specs = specs;
    let commands = decode_stream(scene.bytes())
        .into_iter()
        .filter(|command| *command != Command::TextRunEnd)
        .collect();
    (commands, plate_islands(&theme, &scene))
}

/// A harness whose palette shows a Run Block over a Cmd of `line` that
/// printed `output`, which exited 0 where `finished` holds and else runs.
fn run_block_over(line: &str, output: &[u8], finished: bool) -> TestHarness {
    let mut h = TestHarness::with_size(120, 40);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCommandPalette);
    let mut cmd = Cmd::new(line.to_owned(), PathBuf::from("/w"), 60);
    cmd.feed(output);
    cmd.finished = finished;
    cmd.exit_status = finished.then_some(0);
    let id = h.stoat.active_workspace_mut().cmds.insert(cmd);
    let origin = run_block_origin(h.stoat.size());
    let palette = h
        .stoat
        .command_palette
        .as_mut()
        .expect("the palette is open");
    palette.block = Some(PaletteBlock {
        cmd: id,
        origin,
        rows: 0,
    });
    h
}

/// The cells and the edges of the plate that `commands` declare, the
/// backdrop panel in the ground of `theme`.
fn plate_panel(commands: &[Command], theme: &Theme) -> Option<(Rect, [Edge; 4])> {
    let ground = style_rgb(stoat::theme_colors::ground_surface(theme))?;
    commands.iter().find_map(|command| match command {
        Command::Panel(panel) if panel.backdrop && panel.fill == Some(ground) => {
            let cells = Rect::new(panel.left, panel.top, panel.width, panel.height);
            Some((cells, panel.edges))
        },
        _ => None,
    })
}

/// Each command of `commands` but the nudges, with the nudge in force where
/// it stands.
fn under_nudges(commands: &[Command]) -> Vec<([i16; 2], &Command)> {
    let mut nudge = [0, 0];
    commands
        .iter()
        .filter_map(|command| match command {
            Command::Nudge(offset) => {
                nudge = *offset;
                None
            },
            command => Some((nudge, command)),
        })
        .collect()
}

/// The pixel layout of a Run Block whose body wants `wanted` lines, with
/// `room` rows, under the theme of a fresh harness and a scene that reads
/// nudges and inks on a 9 px cell `height` px high at scale 1.
fn laid_out(height: u16, wanted: u16, room: u16) -> Option<(u16, u16)> {
    let theme = TestHarness::with_size(80, 24).stoat.theme.clone();
    let mut scene = stoat_widgets::ApcScene::new();
    scene.set_nudge_protocol(true);
    scene.set_ink_protocol(true);
    scene.set_pixel_rows(Some(([9, height], 1.0)));
    block_pixels(&theme, &scene, wanted, room, false).map(|pixels| (pixels.lines, pixels.fit.rows))
}

/// A Run Block shows the most lines whose Island keeps the plate over the
/// area's last row. Seven 17 px lines fill seven 18 px rows, and the
/// sixteenth line of a roomy plate ends in the fifteenth row.
#[test]
fn a_pixel_run_block_holds_the_lines_that_fit_its_room() {
    assert_eq!(
        [laid_out(18, 16, 7), laid_out(18, 16, 16)],
        [Some((7, 7)), Some((16, 15))],
    );
}

/// A cell over 25 logical px high puts the Island's bottom inside its one
/// row, so a Run Block keeps its cells there.
#[test]
fn a_run_block_keeps_its_cells_on_a_cell_over_25_px_high() {
    assert_eq!(
        [laid_out(25, 1, 8), laid_out(26, 1, 8)],
        [Some((1, 1)), None],
    );
}

/// A finished Cmd's one line `one` stands in an Island 12 px and 17 px
/// high, 10 px inside it, so the Island ends 7 px under its one row. The
/// key line centers in the 24 px under the Island, and the plate ends where
/// the key line does.
#[test]
fn a_pixel_run_block_island_is_twelve_pixels_and_seventeen_a_line_high() {
    let mut h = run_block_over("echo one", b"one", true);
    let (commands, islands) = pixel_palette(&mut h);
    let header_rows = h
        .stoat
        .command_palette
        .as_ref()
        .expect("the palette")
        .header_rows;
    let [(island, edges)] = islands[..] else {
        panic!("one Island, got {islands:?}");
    };

    let placed = under_nudges(&commands);
    let run = |text: &str| {
        placed.iter().find_map(|(at, command)| match command {
            Command::TextRun(run) if run.text == text => Some((*at, run.col, run.row)),
            _ => None,
        })
    };
    let body = (island.x as i16 * 16, island.y as i16 * 16);
    let plate = plate_panel(&commands, &h.stoat.theme);
    assert_eq!(
        (
            (island.height, edges[2]),
            run("one"),
            run("Enter").map(|(at, ..)| at),
            plate.map(|(cells, edges)| (cells.height, edges[2])),
        ),
        (
            (1, Edge::Outset(7)),
            Some(([0, 2], body.0 + 12, body.1)),
            Some([1, 10]),
            Some((header_rows + 3, Edge::Outset(13))),
        ),
    );
}

/// A window that got narrower leaves less room than the Cmd's grid has
/// columns. A row is cut after the columns that a Cmd started on this plate
/// has, on a 7 px cell too, where 10 px beside each end take more than two
/// cells.
#[test]
fn the_rows_of_a_run_block_end_inside_a_narrower_plate() {
    let output = "0123456789".repeat(6);
    let mut h = run_block_over("echo", output.as_bytes(), true);
    h.resize(50, 40);

    let mut rows = |cell: [u16; 2]| {
        let (commands, islands) = pixel_palette_on(&mut h, cell);
        let [(island, _)] = islands[..] else {
            panic!("one Island, got {islands:?}");
        };
        let runs: Vec<(i16, String)> = commands
            .into_iter()
            .filter_map(|command| match command {
                Command::TextRun(run) if run.text.starts_with("0123") => {
                    Some((run.col - island.x as i16 * 16, run.text))
                },
                _ => None,
            })
            .collect();
        (island.width, runs)
    };
    let cut = |col: i16| (46, vec![(col, output[..44].to_owned())]);
    assert_eq!([rows([9, 18]), rows([7, 14])], [cut(12), cut(21)]);
}

/// A running build's progress bar draws 5 px under the top of the Island's
/// first row, from 10 px inside each side, and pushes the line under it
/// 8 px down. The Island then ends 15 px under its row, past the room of
/// one cell under the key line, so the plate takes one more row and ends
/// 3 px into it.
#[test]
fn a_running_parsed_block_draws_its_bar_over_its_lines() {
    let output = b"    Building [=========>            ] 212/480: stoat\r";
    let mut h = run_block_over("cargo build", output, false);
    let (commands, islands) = pixel_palette(&mut h);
    let header_rows = h
        .stoat
        .command_palette
        .as_ref()
        .expect("the palette")
        .header_rows;
    let [(island, edges)] = islands[..] else {
        panic!("one Island, got {islands:?}");
    };

    let placed = under_nudges(&commands);
    let bars: Vec<(i16, i16, u16)> = placed
        .iter()
        .filter_map(|(at, command)| match command {
            Command::Bar(bar) if *at == [0, 5] && bar.height == 2 => {
                Some((bar.x, bar.y, bar.width))
            },
            _ => None,
        })
        .collect();
    let line = placed.iter().find_map(|(at, command)| match command {
        Command::TextRun(run) if run.text.starts_with("Building") => Some(*at),
        _ => None,
    });
    let plate = plate_panel(&commands, &h.stoat.theme);
    let (x, y) = (island.x as i16 * 16 + 12, island.y as i16 * 16);
    let width = island.width * 16 - 24;
    let fill = (u32::from(width) * 212 / 480) as u16;
    assert_eq!(
        (
            bars,
            line,
            edges[2],
            plate.map(|(cells, edges)| (cells.height, edges[2]))
        ),
        (
            vec![(x, y, width), (x, y, fill)],
            Some([0, 10]),
            Edge::Outset(15),
            Some((header_rows + 4, Edge::Outset(3))),
        ),
    );
}
