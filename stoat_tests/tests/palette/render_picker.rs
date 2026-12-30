use ratatui::{
    buffer::{Buffer, Cell},
    layout::Rect,
    style::{Color, Modifier},
};
use std::{path::PathBuf, sync::Arc};
use stoat::{
    input_view::{InputView, SubmitTarget},
    picker::{Preview, PreviewSource, ScaledPreview},
    render::{
        editor::resolve_chrome,
        picker::{
            FILTER_PROMPT, FilterHeader, filter_header, paint_preview_numbers,
            render_picker_preview, test_support,
        },
    },
    test_fixture,
    test_fixture::render_picker::{
        FINDER_HEADER, PLATE_CHIP_FILL, PLATE_CHIP_TEXT, PLATE_GROUND, PLATE_LABEL, PLATE_MUTED,
        PLATE_TEXT, painted_title_header, plate_caret_bar, plate_chip_bar, plate_commands,
        plate_header_theme, plate_run, title_meta,
    },
    theme::{Theme, scope},
    theme_colors::style_rgb,
};
use stoat_widgets::text_run;
use stoatty_protocol::command::{Command, decode_stream};

/// A bar a paint draws, as `(x, y, width, height, color)` in sixteenths of
/// a cell from the paint's area.
type BarDraw = (i16, i16, u16, u16, [u8; 3]);

/// What a preview's paint marks: the rows whose every cell takes the list's
/// selected background, each bar it draws, and the color of each number's
/// run, top down.
type PreviewMarks = (Vec<u16>, Vec<BarDraw>, Vec<[u8; 3]>);

const PLATE_DELETED: [u8; 3] = [8, 8, 8];

/// The buffer and the scene of `header` painted into the inner rect
/// (2, 1, 60, 4) over an input that holds `ab`, under
/// [`plate_header_theme`], by a scene that reads nudges where `nudges`
/// holds.
///
/// Every cell of the 64 by 6 buffer holds `x` before the paint.
fn painted_header(header: &FilterHeader<'_>, nudges: bool) -> (Buffer, stoat_widgets::ApcScene) {
    let theme = plate_header_theme();
    let mut h = stoat::test_harness::TestHarness::default();
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let input = InputView::create(ws, executor, SubmitTarget::FileFinder, "ab", "insert");

    let mut buf = Buffer::filled(Rect::new(0, 0, 64, 6), Cell::new("x"));
    let mut scene = stoat_widgets::ApcScene::new();
    scene.set_nudge_protocol(nudges);
    filter_header(
        &mut buf,
        Rect::new(2, 1, 60, 4),
        header,
        &input,
        ws,
        &theme,
        &resolve_chrome(&theme),
        &mut scene,
    );
    (buf, scene)
}

/// Under the plate the header row is runs 1 px right and 7 px down of its
/// cells, with no rule under it.
///
/// The label leads in its bold color, and the prompt and the query follow
/// 14 sixteenths apart. From the right, the row ends 4 sixteenths inside
/// its end, and each chip takes its text with 11 sixteenths at each side, 4
/// sixteenths from the next, so `all` stands last and the active
/// `applicable` before it over a rounded bar of that span. The count ends
/// 14 sixteenths left of that bar. The caret after `ab` covers a blank, so
/// it draws last as its bar alone, 1 sixteenth under the row's top and 13
/// high in the text color.
#[test]
fn a_plate_header_draws_its_parts_as_nudged_runs() {
    let header = FilterHeader {
        label: "Help",
        prompt: FILTER_PROMPT,
        count: Some((14, 890)),
        chips: &[("applicable", true), ("all", false)],
    };
    assert_eq!(
        plate_commands(&painted_header(&header, true).1),
        vec![
            Command::Nudge([1, 7]),
            plate_chip_bar(732, 16, 182),
            plate_run(32, "Help", PLATE_LABEL, PLATE_GROUND, true),
            plate_run(110, FILTER_PROMPT, PLATE_MUTED, PLATE_GROUND, false),
            plate_run(140, "ab", PLATE_TEXT, PLATE_GROUND, false),
            plate_run(574, "14 of 890", PLATE_MUTED, PLATE_GROUND, false),
            plate_run(743, "applicable", PLATE_CHIP_TEXT, PLATE_CHIP_FILL, false),
            plate_run(929, "all", PLATE_MUTED, PLATE_GROUND, false),
            plate_caret_bar(172),
            Command::Nudge([0, 0]),
        ],
    );
}

/// A plate header with no label starts at its prompt, and a count of no
/// shown entries reads its zero in the deleted color and the rest muted.
#[test]
fn a_plate_header_reads_a_zero_count_in_the_deleted_color() {
    let header = FilterHeader {
        label: "",
        prompt: FILTER_PROMPT,
        count: Some((0, 214)),
        chips: &[],
    };
    assert_eq!(
        plate_commands(&painted_header(&header, true).1),
        vec![
            Command::Nudge([1, 7]),
            plate_run(32, FILTER_PROMPT, PLATE_MUTED, PLATE_GROUND, false),
            plate_run(62, "ab", PLATE_TEXT, PLATE_GROUND, false),
            plate_run(860, "0", PLATE_DELETED, PLATE_GROUND, false),
            plate_run(876, " of 214", PLATE_MUTED, PLATE_GROUND, false),
            plate_caret_bar(94),
            Command::Nudge([0, 0]),
        ],
    );
}

/// A label wider than the plate header's row clips at the row's end. The
/// prompt, the query, the count, and the chip find no room after it.
#[test]
fn a_plate_header_clips_a_label_wider_than_its_row() {
    let label = "L".repeat(70);
    let header = FilterHeader {
        label: &label,
        prompt: FILTER_PROMPT,
        count: Some((1, 2)),
        chips: &[("all", true)],
    };
    assert_eq!(
        plate_commands(&painted_header(&header, true).1),
        vec![
            Command::Nudge([1, 7]),
            plate_run(32, &"L".repeat(60), PLATE_LABEL, PLATE_GROUND, true),
            Command::Nudge([0, 0]),
        ],
    );
}

/// Under the plate the header row's cells blank to the plate's ground, so
/// no glyph stands under the runs. The cells around the row keep theirs.
#[test]
fn a_plate_header_blanks_its_row_to_the_ground() {
    let (buf, _) = painted_header(&FINDER_HEADER, true);
    let row: Vec<_> = (0..64)
        .map(|x| (buf[(x, 1)].symbol(), buf[(x, 1)].bg))
        .collect();
    assert_eq!(
        (row, buf[(10, 2)].symbol()),
        (
            [
                vec![("x", Color::Reset); 2],
                vec![(" ", Color::Rgb(1, 1, 1)); 60],
                vec![("x", Color::Reset); 2],
            ]
            .concat(),
            "x",
        ),
    );
}

/// A scene that reads no nudges keeps the cell look, which rules the
/// header's second row off from the body and nudges nothing.
#[test]
fn a_header_without_the_plate_rules_its_second_row() {
    let (_, scene) = painted_header(&FINDER_HEADER, false);
    let nudges = plate_commands(&scene)
        .into_iter()
        .filter(|command| matches!(command, Command::Nudge(_)))
        .count();
    assert_eq!((test_fixture::row_rules(&scene, 2), nudges), (1, 0));
}

/// Without the plate a title header is cells. The label and the bold title
/// lead. From the right, the chip's padded box ends the row, and the meta
/// stands one column left of it, each span in its own color. A rule closes
/// the header on the next row, and nothing nudges.
#[test]
fn a_cell_title_header_sets_its_meta_and_chip_flush_right() {
    let (buf, scene) = painted_title_header(&title_meta(), 60, false);
    let style = |x: u16| (buf[(x, 1)].fg, buf[(x, 1)].modifier);
    let rgb = |v: u8| Color::Rgb(v, v, v);
    let nudges = plate_commands(&scene)
        .into_iter()
        .filter(|command| matches!(command, Command::Nudge(_)))
        .count();
    assert_eq!(
        (
            test_support::row_text(&buf, 1),
            [2, 9, 31, 38, 42].map(style),
            (test_fixture::row_rules(&scene, 2), nudges),
        ),
        (
            format!(
                "  Commit two{}fake \u{b7} c1  preview \u{b7} read-only   ",
                " ".repeat(19)
            ),
            [
                (rgb(3), Modifier::BOLD),
                (rgb(4), Modifier::BOLD),
                (rgb(5), Modifier::empty()),
                (rgb(10), Modifier::empty()),
                (rgb(6), Modifier::empty()),
            ],
            (1, 0),
        ),
    );
}

/// A live scene with a scaled cell lays the preview out at Preview Scale. A
/// 60 by 30 area of 9 by 18 pixel cells holds 49 rows of 5 by 11 pixel
/// cells, which the call returns, the editor's viewport takes, and the
/// preview records. The area's own cells blank to the editor surface.
#[test]
fn a_scaled_preview_lays_out_at_the_scaled_grid_and_blanks_its_cells() {
    let area = Rect::new(4, 2, 60, 30);

    assert_eq!(
        painted_preview(area, Some([9, 18]), None),
        (
            49,
            Some(49),
            Some(ScaledPreview {
                area,
                rows: 49,
                cols: 108
            }),
            true
        ),
    );
}

/// Without a scaled cell the preview keeps the grid. It lays out the area's
/// 30 rows, records nothing, and paints its text into the area's cells.
#[test]
fn a_preview_with_no_scaled_cell_paints_its_cells() {
    assert_eq!(
        painted_preview(Rect::new(4, 2, 60, 30), None, None),
        (30, Some(30), None, false),
    );
}

/// A scaled preview's grid leaves out its pad at the scene's display scale,
/// rounded to the nearest px. The 60 by 30 area's 540 px hold 49 rows of
/// 11 px. A top pad of 7 logical px at scale 1.75 is 12.25 px, which leaves
/// 528 px, 48 rows. A top pad of 5 at scale 2.5 is 12.5 px, which rounds to
/// 13 and leaves 527 px, 47 rows.
#[test]
fn a_scaled_preview_leaves_out_its_pad() {
    let area = Rect::new(4, 2, 60, 30);
    let rows = |pad| painted_preview(area, Some([9, 18]), pad).0;
    assert_eq!(
        [
            rows(None),
            rows(Some(([0, 7, 0, 0], 1.75))),
            rows(Some(([0, 5, 0, 0], 2.5)))
        ],
        [49, 48, 47],
    );
}

/// Paint a file finder's preview into `area` under a live scene whose scaled
/// cell is `cell`, with `pad` the preview's pad and the scene's display
/// scale. Answers the rows the call returns, the editor's viewport rows,
/// what the preview records, and whether every cell of `area` is a blank
/// on the editor surface.
fn painted_preview(
    area: Rect,
    cell: Option<[u16; 2]>,
    pad: Option<([u8; 4], f32)>,
) -> (u16, Option<u32>, Option<ScaledPreview>, bool) {
    let mut h = stoat::test_harness::TestHarness::with_size(120, 40);
    let root = PathBuf::from("/scaled-preview");
    let text: String = (1..=80).map(|n| format!("line {n}\n")).collect();
    h.fake_fs().insert_file(root.join("a.txt"), text.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    h.type_keys("space p");
    h.settle();

    let theme = h.stoat.theme.clone();
    let chrome = resolve_chrome(&theme);
    let mut buf = Buffer::empty(Rect::new(0, 0, 70, 34));
    let mut scene = stoat_widgets::ApcScene::new();
    scene.set_scaled_cell(cell);
    let mut finder = h.stoat.file_finder.take().expect("the finder is open");
    let preview = &mut finder.active_core().preview;
    if let Some((pad, scale)) = pad {
        preview.pad = pad;
        scene.set_pixel_rows(cell.map(|cell| (cell, scale)));
    }
    let ws = h.stoat.active_workspace_mut();
    let rows = render_picker_preview(preview, area, &theme, &chrome, ws, &mut buf, &mut scene);

    let viewport = ws
        .editors
        .get(preview.editor)
        .and_then(|editor| editor.viewport_rows);
    let blank = stoat::render::surface_blank(&theme);
    let blanked = (area.top()..area.bottom())
        .all(|y| (area.left()..area.right()).all(|x| buf[(x, y)] == blank));
    (rows, viewport, preview.scaled, blanked)
}

/// At Preview Scale a 10-line file's column takes its four digit cells and
/// two more. Each number's run ends at the digits' edge, 64 sixteenths, and
/// one bar rules the column off 13 sixteenths into the fifth cell, 3
/// sixteenths wide, down the four rows, in the divider color.
#[test]
fn a_scaled_preview_rules_off_its_numbers() {
    let (width, ends, bars, divider) = numbered_preview(true);

    assert_eq!(
        (width, ends, bars),
        (6, vec![64; 4], vec![(77, 0, 3, 64, divider)]),
    );
}

/// At the grid's cell the column keeps its one cell before the text, its
/// numbers end 24 sixteenths short of the text, and nothing rules it off.
#[test]
fn a_grid_preview_keeps_its_column_and_draws_no_rule() {
    let (width, ends, bars, _) = numbered_preview(false);

    assert_eq!((width, ends, bars), (5, vec![56; 4], vec![]));
}

/// Number the first four rows of a finder's preview of a 10-line file under
/// a live scene, `scaled` or at the grid's cell. Answers the column's width,
/// the right edge of each number's run in sixteenths, each bar the paint
/// draws, and the theme's divider color.
fn numbered_preview(scaled: bool) -> (u16, Vec<i16>, Vec<BarDraw>, [u8; 3]) {
    let mut h = stoat::test_harness::TestHarness::with_size(120, 40);
    let root = PathBuf::from("/numbered-preview");
    let text: String = (1..=10).map(|n| format!("line {n}\n")).collect();
    h.fake_fs().insert_file(root.join("a.txt"), text.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    h.type_keys("space p");
    h.settle();

    let theme = h.stoat.theme.clone();
    let finder = h.stoat.file_finder.take().expect("the finder is open");
    let snapshot = h
        .stoat
        .active_workspace_mut()
        .editors
        .get_mut(finder.active_core_ref().preview.editor)
        .expect("the preview's editor")
        .display_map
        .snapshot();
    let area = Rect::new(0, 0, 40, 4);
    let mut buf = Buffer::empty(area);
    let mut scene = stoat_widgets::ApcScene::new();
    let width = paint_preview_numbers(
        &snapshot, 0, area, &theme, &mut buf, &mut scene, scaled, None,
    );

    let (mut ends, mut bars) = (Vec::new(), Vec::new());
    for command in decode_stream(scene.bytes()) {
        match command {
            Command::TextRun(run) => {
                let advance = text_run::advance_sixteenths(run.text.len(), run.scale);
                ends.push(run.col + advance as i16);
            },
            Command::Bar(bar) => bars.push((bar.x, bar.y, bar.width, bar.height, bar.color)),
            _ => {},
        }
    }
    let divider = style_rgb(theme.get(scope::UI_DIVIDER).fg).expect("the theme sets a divider");
    (width, ends, bars, divider)
}

/// A grid preview marks the row its target line starts on. Line 3, synced a
/// third of the way down six rows, scrolls the pane one line, so the mark
/// sits on row 2. That row's cells take the list's selected background, an
/// accent bar 4 sixteenths wide stands at its left edge, and its number
/// draws in the text color. A preview with no target marks nothing.
#[test]
fn a_preview_marks_its_target_row() {
    let (theme, marked) = marked_preview(Some(3));
    let (_, unmarked) = marked_preview(None);
    let rgb = |name: &str| style_rgb(theme.get(name).fg).expect("an RGB color");
    let (text, muted) = (rgb(scope::UI_TEXT), rgb(scope::UI_TEXT_MUTED));
    let accent = rgb(scope::UI_BORDER_FOCUSED);

    assert_eq!(
        marked,
        (
            vec![2],
            vec![(0, 32, 4, 16, accent)],
            vec![muted, muted, text, muted, muted, muted],
        ),
    );
    assert_eq!(unmarked, (vec![], vec![], vec![muted; 6]));
}

/// The first paints of a preview keep a line near the end of its text on the row
/// that the sync aimed it at, with blank rows below the text.
#[test]
fn the_first_paints_keep_a_line_near_the_end_on_its_row() {
    let mut h = stoat::test_harness::TestHarness::default();
    let text: String = (1..=1000).map(|n| format!("line {n}\n")).collect();
    h.fake_fs().insert_file("/repo/a.txt", text.as_bytes());

    let stoat = &mut h.stoat;
    let (fs, languages) = (&*stoat.fs_host, &stoat.language_registry);
    let ws = &mut stoat.workspaces[stoat.active_workspace];
    let mut preview = Preview::new(ws, stoat.executor.clone());
    let source = PreviewSource::File("/repo/a.txt".into());
    preview.sync_at_line(ws, fs, languages, source, 994, 24);

    let shown = [(); 2].map(|()| {
        let rows = painted_rows(&mut h, &mut preview);
        rows.iter().position(|row| row.contains("line 995"))
    });
    assert_eq!(shown, [Some(8); 2]);
}

/// A preview that gets another text ahead of its paint shows that one from the
/// top. The line it was opened for is gone with its text.
#[test]
fn a_preview_shows_another_text_from_its_top() {
    let mut h = stoat::test_harness::TestHarness::default();
    let lines: String = (1..=1000).map(|n| format!("line {n}\n")).collect();
    let huge = format!("{}\n{lines}", "x".repeat(5_000));
    h.fake_fs().insert_file("/repo/huge.txt", huge.as_bytes());
    h.fake_fs().insert_file("/repo/lines.txt", lines.as_bytes());

    let stoat = &mut h.stoat;
    let (fs, languages) = (&*stoat.fs_host, &stoat.language_registry);
    let ws = &mut stoat.workspaces[stoat.active_workspace];
    let mut preview = Preview::new(ws, stoat.executor.clone());
    let [huge, lines] =
        ["/repo/huge.txt", "/repo/lines.txt"].map(|path| PreviewSource::File(path.into()));
    preview.sync_at_line(ws, fs, languages, huge, 4, 24);
    preview.sync(ws, fs, languages, lines);

    assert_eq!(painted_rows(&mut h, &mut preview)[0].trim(), "line 1");
}

/// The rows of text that a paint of `preview` puts into 40 columns and 24 rows.
///
/// The rewrap that the paint starts has landed by the time this returns.
fn painted_rows(h: &mut stoat::test_harness::TestHarness, preview: &mut Preview) -> Vec<String> {
    let theme = h.stoat.theme.clone();
    let (chrome, area) = (resolve_chrome(&theme), Rect::new(0, 0, 40, 24));
    let mut buf = Buffer::empty(area);
    let mut scene = stoat_widgets::ApcScene::new();
    let ws = h.stoat.active_workspace_mut();
    render_picker_preview(preview, area, &theme, &chrome, ws, &mut buf, &mut scene);
    h.run_until_parked();

    (0..area.height)
        .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect())
        .collect()
}

/// Paint a finder's live grid preview of a 10-line file into six rows,
/// synced to 0-based `target` when it is set. Answers the theme and what
/// the paint marks.
fn marked_preview(target: Option<u32>) -> (Arc<Theme>, PreviewMarks) {
    let mut h = stoat::test_harness::TestHarness::with_size(120, 40);
    let root = PathBuf::from("/marked-preview");
    let file = root.join("a.txt");
    let text: String = (1..=10).map(|n| format!("line {n}\n")).collect();
    h.fake_fs().insert_file(file.clone(), text.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    h.type_keys("space p");
    h.settle();

    let theme = h.stoat.theme.clone();
    let chrome = resolve_chrome(&theme);
    let area = Rect::new(0, 0, 40, 6);
    let mut finder = h.stoat.file_finder.take().expect("the finder is open");
    let preview = &mut finder.active_core().preview;
    let index = h.stoat.active_workspace;
    let ws = &mut h.stoat.workspaces[index];
    if let Some(line) = target {
        let (fs, languages) = (&*h.stoat.fs_host, &h.stoat.language_registry);
        let source = PreviewSource::File(file);
        preview.sync_at_line(ws, fs, languages, source, line, usize::from(area.height));
    }
    let mut buf = Buffer::empty(area);
    let mut scene = stoat_widgets::ApcScene::new();
    render_picker_preview(preview, area, &theme, &chrome, ws, &mut buf, &mut scene);

    let selected = theme.list_selected(scope::UI_SELECTION).bg;
    let marked_rows = (area.top()..area.bottom())
        .filter(|&y| (area.left()..area.right()).all(|x| Some(buf[(x, y)].bg) == selected))
        .collect();
    let (mut bars, mut runs) = (Vec::new(), Vec::new());
    for command in decode_stream(scene.bytes()) {
        match command {
            Command::Bar(bar) => bars.push((bar.x, bar.y, bar.width, bar.height, bar.color)),
            Command::TextRun(run) => runs.push((run.row, run.color)),
            _ => {},
        }
    }
    // A run batch groups its runs by color, so the stream is not top down.
    runs.sort_unstable();
    let colors = runs.into_iter().map(|(_, color)| color).collect();
    (theme, (marked_rows, bars, colors))
}
