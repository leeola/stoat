use lsp_types::{Diagnostic, DiagnosticSeverity};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
};
use std::{ops::Range, path::PathBuf, sync::Arc};
use stoat::{
    EventLoop, LineNumbers,
    diagnostic_spans::{EolCursor, ResolvedDiag, RowSeverity},
    display_map::{
        DisplayMap, DisplaySnapshot, GutterNumbering, HighlightKey, HighlightLayer, HighlightStyle,
        InlayKind, PreviewPart, PreviewText,
    },
    line_marks::{LineMarks, LineNote, MarkLayer, NoteKind},
    multi_buffer::ShownRange,
    picker::RowMetrics,
    render::{
        editor::{
            CursorLine, gutter_width_digits, measure_gutter_width, render_editor_with_overlay,
            resolve_rich_gutter,
        },
        review::DiffDials,
        serialize_buffer,
    },
    smooth_scroll::{self, PageBlame, PageDiagnostics, PageGutter},
    test_fixture::smooth_scroll::page_endpoints,
    test_harness::{TestHarness, editor::place_cursor},
    theme::{Theme, scope},
    theme_colors::{self, BlameColors},
};
use stoat_action::OpenFile;
use stoat_config::WrapMode;
use stoat_widgets::ApcScene;
use stoatty_protocol::command::{
    BarCommand, Command, TextRunCommand, decode, decode_stream, encode_fill_decorations_into,
    encode_fill_end,
};

/// A decoded bar as its place, its size, and its color.
type BarDraw = (i16, i16, u16, u16, [u8; 3]);

/// A decoded text run as its text, its place, its color, and whether it
/// slants.
type RunDraw = (String, i16, i16, [u8; 3], bool);

/// Ten numbered lines that a page and a live paint both show.
///
/// The combining mark on line zero occupies no cell of its own, so both
/// paths must join it to the cell its base went into. Without it a byte
/// comparison of the two passes over a paint loop that drops marks.
const PAGE_DOC: &str = "l\u{301}ine zero\nline one\nline two\nline three\nline four\nline five\nline six\nline seven\nline eight\nline nine\n";

/// The fill `#1c2230` of a cursor line faded halfway to the editor surface.
const FADED_LINE_FILL: [u8; 3] = [0x1a, 0x1e, 0x27];

/// `render_page_from_snapshot` must paint the same bytes as the existing pool
/// path, an unfocused `render_editor` over the same rows. Covers the first
/// page, a mid page, the partial last page, and a page past the document end,
/// exercising the page offset and the bottom/right clipping.
///
/// Each page paints unwrapped and wrapped at the pane width, so a
/// continuation row's Wrap Mark lands on the page as it lands live. A value
/// previewed on line one draws on the written ground on both paths, and so
/// do its pieces once a wrap cuts it.
#[test]
fn page_from_snapshot_matches_unfocused_render_editor() {
    use ratatui::layout::Rect;
    use std::path::PathBuf;
    use stoat::{
        LineNumbers,
        action_handlers::dispatch,
        app,
        diagnostic_spans::RowSeverity,
        render::{editor::render_editor_with_overlay, serialize_buffer},
        smooth_scroll::{PageGutter, page_buffer, render_page_from_snapshot},
        theme::{Theme, scope},
    };
    use stoat_action::OpenFile;
    use stoat_config::WrapMode;

    let mut h = TestHarness::default();
    let root = PathBuf::from("/page-snapshot");
    let path = root.join("doc.txt");
    h.fake_fs().insert_file(&path, PAGE_DOC.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    // The mark's own color and the written ground, so a page that paints
    // either in another style shows.
    let theme = {
        let (config, _) = stoat_config::parse(
            r##"theme marked { ui.text.disabled.fg = "#5b616d"; ui.data.ground.written.bg = "#25402a"; }"##,
        );
        Theme::from_config(&config.expect("the theme parses"), "marked").expect("the theme builds")
    };
    let fallback = theme.get(scope::UI_TEXT);
    let chrome = stoat::render::editor::resolve_chrome(&theme);
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let one = PAGE_DOC.find("one").expect("line one's word");
    let one_more = PreviewText::new([
        ("\"", PreviewPart::Quote),
        ("one more", PreviewPart::String),
        ("\"", PreviewPart::Quote),
    ]);
    editor.set_value_previews(vec![(one..one + 3, one_more)]);

    // With line numbers on in fallback mode, the page's degraded cell gutter
    // must match the live render's so the settle handoff shows no shift.
    let gutter = PageGutter::new(
        true,
        Arc::new(RowSeverity::default()),
        Arc::new(theme.clone()),
        None,
        None,
    );

    let pages = [WrapMode::None, WrapMode::EditorWidth]
        .into_iter()
        .flat_map(|wrap| [0u32, 4, 8, 40].map(|top_row| (wrap, top_row)));
    for (wrap, top_row) in pages {
        let area = Rect::new(0, 0, 12, 4);
        let mut expected = page_buffer(area, &theme);
        let saved = editor.scroll_row;
        editor.scroll_row = top_row;
        render_editor_with_overlay(
            editor,
            area,
            fallback,
            &theme,
            &chrome,
            &mut expected,
            false,
            false,
            LineNumbers::Absolute,
            false,
            None,
            None,
            None,
            None,
            true,
            None,
            0.0,
            DiffDials::shipped(),
            wrap,
            80,
            0,
            &[],
            false,
            None,
            None,
            false,
        );
        editor.scroll_row = saved;
        let expected = serialize_buffer(&expected);

        let snapshot = editor.display_map.snapshot();
        let got = render_page_from_snapshot(
            &snapshot,
            top_row,
            fallback,
            12,
            4,
            &gutter,
            false,
            0.0,
            DiffDials::shipped(),
            page_endpoints(&snapshot, top_row, 4),
            None,
            None,
        );

        assert_eq!(got, expected, "{wrap:?} page at top_row {top_row}");
    }
}

/// A page paints the diagnostic spans of its rows as the unfocused live grid
/// paints them, with the curly or dotted line that the frame stamps over each.
///
/// The error on row 1 curls, the hint on row 5 dots, and the unused code from
/// row 7 into row 8 mutes its text across the edge between two pages.
#[test]
fn a_page_paints_the_diagnostic_spans_of_the_unfocused_live_grid() {
    use lsp_types::DiagnosticTag;

    let unused = Diagnostic {
        tags: Some(vec![DiagnosticTag::UNNECESSARY]),
        ..diagnostic(DiagnosticSeverity::WARNING, (7, 0), (8, 4))
    };
    let diagnostics = vec![
        diagnostic(DiagnosticSeverity::ERROR, (1, 0), (1, 4)),
        diagnostic(DiagnosticSeverity::HINT, (5, 0), (5, 4)),
        unused,
    ];
    let pages = live_and_page_bytes(
        None,
        LineNumbers::Absolute,
        diagnostics,
        &[],
        &[0, 4, 8],
        GutterNumbering::Line,
        &[],
    );

    for (top_row, (live, page)) in [0, 4, 8].into_iter().zip(&pages) {
        assert_eq!(page, live, "page at top_row {top_row}");
    }
    assert!(
        find(&pages[0].1, b"4:3").is_some(),
        "the error on row 1 curls"
    );
}

/// Under shown ranges a page paints the diagnostic spans of each range it
/// holds as the live grid paints them.
///
/// Rows five and six show above rows one and two. The error runs from row
/// one into row six across the hidden rows between, and the hint sits on
/// hidden row three.
#[test]
fn a_page_of_shown_ranges_paints_the_diagnostic_spans_of_the_live_grid() {
    let diagnostics = vec![
        diagnostic(DiagnosticSeverity::ERROR, (1, 5), (6, 4)),
        diagnostic(DiagnosticSeverity::HINT, (3, 0), (3, 4)),
    ];
    let pages = live_and_page_bytes(
        None,
        LineNumbers::Absolute,
        diagnostics,
        &[(51, 70), (12, 30)],
        &[0],
        GutterNumbering::Line,
        &[],
    );

    assert_eq!(
        pages[0].1, pages[0].0,
        "the page of rows five, six, one, and two"
    );
    assert!(find(&pages[0].1, b"4:3").is_some(), "the error curls");
}

/// With line numbers off, a page keeps the one-column severity gutter of the
/// live grid. Under a theme whose severity colors are not RGB, each
/// diagnostic row takes its letter in column 0 on both, and the text starts
/// at column 1.
#[test]
fn a_numberless_page_keeps_the_severity_column() {
    let errors = [1, 5]
        .map(|row| diagnostic(DiagnosticSeverity::ERROR, (row, 0), (row, 4)))
        .to_vec();
    let pages = live_and_page_bytes(
        Some(Theme::empty()),
        LineNumbers::Off,
        errors,
        &[],
        &[0, 4],
        GutterNumbering::Line,
        &[],
    );

    for (top_row, (live, page)) in [0, 4].into_iter().zip(&pages) {
        assert_eq!(page, live, "page at top_row {top_row}");
    }
}

/// A page of an editor that labels its rows by `line:column` reserves the
/// wider number column the live grid reserves, and labels each row as the
/// live grid does.
#[test]
fn a_line_column_page_labels_its_rows_as_the_live_grid_does() {
    let pages = live_and_page_bytes(
        None,
        LineNumbers::Absolute,
        Vec::new(),
        &[],
        &[0, 4],
        GutterNumbering::LineColumn,
        &[],
    );

    for (top_row, (live, page)) in [0, 4].into_iter().zip(&pages) {
        assert_eq!(page, live, "page at top_row {top_row}");
    }
    assert!(
        find(&pages[1].1, b"5:1").is_some(),
        "the second page labels line five"
    );
}

/// A page of an editor that labels its rows by `line:column` marks the row
/// that shows where a diagnostic starts, as the live grid does, when a layout
/// breaks the diagnostic's line over rows.
///
/// The error covers "one", which the break at byte 17 moves to the third row,
/// so the row of "line " carries no mark. Under a theme whose severity colors
/// are not RGB, each paint writes the error's letter once.
#[test]
fn a_line_column_page_marks_the_laid_out_row_of_a_diagnostic_as_the_live_grid_does() {
    let pages = live_and_page_bytes(
        Some(Theme::empty()),
        LineNumbers::Absolute,
        vec![diagnostic(DiagnosticSeverity::ERROR, (1, 5), (1, 8))],
        &[],
        &[0, 2],
        GutterNumbering::LineColumn,
        &[(17, 0)],
    );
    let letters = |bytes: &[u8]| bytes.iter().filter(|&&byte| byte == b'E').count();

    for (top_row, (live, page)) in [0, 2].into_iter().zip(&pages) {
        assert_eq!(page, live, "page at top_row {top_row}");
    }
    assert_eq!(
        pages
            .iter()
            .map(|(live, _)| letters(live))
            .collect::<Vec<_>>(),
        [1, 1],
        "the error's letter in each paint",
    );
}

/// With line numbers off and RGB severity colors, a page marks each
/// diagnostic row of its one-column gutter with a sub-cell bar in the
/// severity color, as the live grid does under stoatty. The column's cells
/// hold no letter.
#[test]
fn a_numberless_page_bars_its_diagnostic_rows() {
    use stoat::{
        diagnostic_spans::RowSeverity,
        render::editor::resolve_chrome,
        smooth_scroll::{PageDiagnostics, render_page_from_snapshot},
        term_screen::TermScreen,
        theme::scope,
        theme_colors::style_rgb,
    };
    use stoatty_protocol::command::{BarCommand, decode_stream};

    let (snapshot, numbered, fallback) = rich_gutter_page();
    let theme = numbered.theme.clone();
    let gutter = PageGutter::new(
        false,
        Arc::new(RowSeverity::for_rows([(1, DiagnosticSeverity::ERROR)])),
        theme.clone(),
        None,
        None,
    )
    .diagnostics(PageDiagnostics {
        colors: resolve_chrome(&theme).severity,
        ..Default::default()
    });
    let bytes = render_page_from_snapshot(
        &snapshot,
        0,
        fallback,
        12,
        4,
        &gutter,
        false,
        0.0,
        DiffDials::shipped(),
        page_endpoints(&snapshot, 0, 4),
        None,
        None,
    );

    let bars: Vec<BarCommand> = decode_stream(&bytes)
        .into_iter()
        .filter_map(|command| match command {
            Command::Bar(bar) => Some(bar),
            _ => None,
        })
        .collect();
    let mut screen = TermScreen::new(4, 12);
    screen.feed(&bytes[..find(&bytes, b"\x1b_").unwrap_or(bytes.len())]);
    let column: Vec<char> = (0..4).map(|row| screen.row(row)[0].ch).collect();
    let error = style_rgb(theme.get(scope::UI_DIAGNOSTIC_ERROR).fg)
        .expect("the shipped error color is RGB");

    assert_eq!(
        (bars, column),
        (
            vec![BarCommand {
                x: 0,
                y: 16,
                width: 6,
                height: 16,
                color: error,
                occludes: false,
                hatch: None,
                radius: 0,
                corners: 0,
            }],
            vec![' '; 4],
        ),
        "one bar on row 1 in the error color, and no letter in the column",
    );
}

/// A page from a blamed gutter starts its text and its gutter 18 cells
/// further right than the page from the same gutter unblamed. With no
/// blame landed, its frames carry the column's surface as one bar on each
/// of the page's four rows.
#[test]
fn a_blamed_page_moves_its_text_past_the_blame_column() {
    use stoat::{smooth_scroll::render_page_from_snapshot, term_screen::TermScreen};
    use stoatty_protocol::command::{BarCommand, decode_stream};

    let (snapshot, gutter, fallback) = rich_gutter_page();
    let blamed = gutter.clone().blamed(Some(surface_only_blame()));
    let page = |gutter: &PageGutter| {
        let bytes = render_page_from_snapshot(
            &snapshot,
            0,
            fallback,
            60,
            4,
            gutter,
            false,
            0.0,
            DiffDials::shipped(),
            page_endpoints(&snapshot, 0, 4),
            None,
            None,
        );
        let mut screen = TermScreen::new(4, 60);
        screen.feed(&bytes[..find(&bytes, b"\x1b_").unwrap_or(bytes.len())]);
        let row: String = screen.row(0).iter().map(|cell| cell.ch).collect();
        let bars: Vec<BarCommand> = decode_stream(&bytes)
            .into_iter()
            .filter_map(|command| match command {
                Command::Bar(bar) => Some(bar),
                _ => None,
            })
            .collect();
        (row, bars)
    };

    let ((plain_row, plain_bars), (blamed_row, blamed_bars)) = (page(&gutter), page(&blamed));
    assert!(!plain_bars.is_empty(), "the gutter draws its separator");
    let (surfaces, rest): (Vec<_>, Vec<_>) =
        blamed_bars.into_iter().partition(|bar| bar.x < 18 * 16);
    let shifted_row: String = " "
        .repeat(18)
        .chars()
        .chain(plain_row.chars().take(42))
        .collect();
    let shifted_bars: Vec<BarCommand> = plain_bars
        .into_iter()
        .map(|bar| BarCommand {
            x: bar.x + 18 * 16,
            ..bar
        })
        .collect();
    let surface = |row: i16| BarCommand {
        x: 0,
        y: row * 16,
        width: 281,
        height: 16,
        color: [1, 2, 3],
        occludes: false,
        hatch: None,
        radius: 0,
        corners: 0,
    };
    assert_eq!(
        (blamed_row, surfaces, rest),
        (
            shifted_row,
            (0..4).map(surface).collect::<Vec<_>>(),
            shifted_bars
        ),
        "the text and the gutter past the column, and a surface bar left of them on each row",
    );
}

/// A decorations refill of a blamed page whose numberless gutter marks a
/// diagnostic with a letter writes the letter past the column, into the
/// cells nothing reads, and carries the column's surface on each row.
#[test]
fn a_blamed_numberless_decorations_refill_carries_the_surface() {
    use stoat::{diagnostic_spans::RowSeverity, smooth_scroll::render_page_decorations};
    use stoatty_protocol::command::decode_stream;

    let (snapshot, numbered, fallback) = rich_gutter_page();
    let gutter = PageGutter::new(
        false,
        Arc::new(RowSeverity::for_rows([(1, DiagnosticSeverity::ERROR)])),
        numbered.theme.clone(),
        numbered.rich.clone(),
        None,
    )
    .blamed(Some(surface_only_blame()));
    let bytes = render_page_decorations(
        &snapshot,
        1,
        0,
        60,
        4,
        &gutter,
        false,
        fallback,
        0.0,
        DiffDials::shipped(),
        None,
    );

    let surfaces: Vec<_> = decode_stream(&bytes)
        .into_iter()
        .filter_map(|command| match command {
            Command::Bar(bar) if bar.width == 281 => Some((bar.x, bar.y, bar.height, bar.color)),
            _ => None,
        })
        .collect();
    assert_eq!(surfaces, [0, 16, 32, 48].map(|y| (0, y, 16, [1, 2, 3])),);
}

/// A blamed page's frames hold the Blame Column that the live paint of the
/// same rows holds, bar for bar and run for run. The file holds two
/// commits and an uncommitted line, so the two pages cross three runs.
/// Both paints select the second commit, so its lines draw as the
/// selection.
#[test]
fn a_blamed_page_draws_the_column_the_live_paint_draws() {
    use ratatui::layout::Rect;
    use std::path::Path;
    use stoat::{
        app,
        diagnostic_spans::RowSeverity,
        render::{
            blame::{BlameLines, BlamePaint},
            editor::{render_editor_with_overlay, resolve_chrome},
        },
        smooth_scroll::{page_buffer, render_page_from_snapshot},
        test_harness::TestHarness,
        theme::scope,
    };
    use stoat_config::WrapMode;
    use stoat_widgets::ApcScene;

    let mut h = TestHarness::with_size(80, 24);
    h.seed_linear_history(
        "/repo",
        &[
            ("c1", "one", &[("a.rs", "one\ntwo\n")]),
            ("c2", "two", &[("a.rs", "one\ntwo\nthree\nfour\n")]),
        ],
    );
    h.stoat.active_workspace_mut().git_root = "/repo".into();
    h.fake_fs()
        .insert_file("/repo/a.rs", "one\ntwo\nthree\nfour\nfive\n");
    h.open_file(Path::new("/repo/a.rs"));
    h.type_keys("space h a");
    h.settle();
    h.stoat.render();

    let theme = h.stoat.theme.clone();
    let fallback = theme.get(scope::UI_TEXT);
    let chrome = resolve_chrome(&theme);
    let colors = chrome
        .blame
        .clone()
        .expect("the shipped theme resolves the column");
    let now_epoch = stoat::commit_picker::now_epoch(&h.stoat.executor);
    let (_, id) = h.stoat.focused_editor_ids().expect("a focused editor");
    let (rows, base, selected) = {
        let ws = h.stoat.active_workspace();
        let rows = ws.blame.rows(id).cloned().expect("the rows resolved");
        (
            rows,
            ws.blame.base(id).cloned(),
            ws.blame.commit_index(id, 2),
        )
    };
    assert_eq!(selected, Some(1), "line 3 holds the second commit");
    let gutter = PageGutter::new(
        true,
        Arc::new(RowSeverity::default()),
        theme.clone(),
        chrome.rich_gutter.clone(),
        None,
    )
    .blamed(Some(PageBlame {
        colors: colors.clone(),
        rows: Some(rows.clone()),
        base: base.clone(),
        now_epoch,
        selected,
    }));
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");

    for top_row in [0, 4] {
        let area = Rect::new(0, 0, 60, 4);
        let mut scene = ApcScene::new();
        let saved = editor.scroll_row;
        editor.scroll_row = top_row;
        render_editor_with_overlay(
            editor,
            area,
            fallback,
            &theme,
            &chrome,
            &mut page_buffer(area, &theme),
            false,
            false,
            LineNumbers::Absolute,
            false,
            None,
            None,
            None,
            Some(&mut scene),
            true,
            None,
            0.0,
            DiffDials::shipped(),
            WrapMode::None,
            80,
            0,
            &[],
            false,
            None,
            Some(BlamePaint {
                colors: &colors,
                lines: Some(BlameLines {
                    rows: &rows,
                    base: base.as_deref(),
                    now_epoch,
                    selected,
                }),
            }),
            false,
        );
        editor.scroll_row = saved;

        let snapshot = editor.display_map.snapshot();
        let page = render_page_from_snapshot(
            &snapshot,
            top_row,
            fallback,
            60,
            4,
            &gutter,
            false,
            0.0,
            DiffDials::shipped(),
            page_endpoints(&snapshot, top_row, 4),
            None,
            None,
        );
        let live = blame_column(scene.buffer());
        assert!(
            !live.0.is_empty() && !live.1.is_empty(),
            "the live paint at top_row {top_row} draws bars and a label",
        );
        assert_eq!(blame_column(&page), live, "page at top_row {top_row}");
    }
}

/// The bars and the text runs that `bytes` draws in the Blame Column, in
/// place order.
fn blame_column(bytes: &[u8]) -> (Vec<BarDraw>, Vec<RunDraw>) {
    use stoatty_protocol::command::decode_stream;

    let (mut bars, mut runs) = (Vec::new(), Vec::new());
    for command in decode_stream(bytes) {
        match command {
            Command::Bar(bar) => bars.push((bar.x, bar.y, bar.width, bar.height, bar.color)),
            Command::Bars(group) => bars.extend(
                group
                    .bars
                    .into_iter()
                    .map(|(x, y, width, height)| (x, y, width, height, group.color)),
            ),
            Command::TextRun(run) => runs.push((run.text, run.col, run.row, run.color, run.italic)),
            Command::TextRuns(group) => runs.extend(
                group
                    .runs
                    .into_iter()
                    .map(|(col, row, text)| (text, col, row, group.color, group.italic)),
            ),
            _ => {},
        }
    }
    bars.retain(|&(x, ..)| x < 18 * 16);
    runs.retain(|&(_, col, ..)| col < 18 * 16);
    bars.sort_by_key(|&(x, y, ..)| (y, x));
    runs.sort_by_key(|&(_, col, row, ..)| (row, col));
    (bars, runs)
}

/// A page's Blame Column in test colors, before a blame of its file
/// lands.
fn surface_only_blame() -> PageBlame {
    PageBlame {
        colors: BlameColors {
            surface: [1, 2, 3],
            ages: [[4, 4, 4]; 4],
            divider: [5, 5, 5],
            author: [6, 6, 6],
            date: [7, 7, 7],
            uncommitted: [8, 8, 8],
            selected: [9, 9, 9],
            selected_surface: [10, 10, 10],
            selected_author: [11, 11, 11],
            selected_date: [12, 12, 12],
            scale: 256,
        },
        rows: None,
        base: None,
        now_epoch: 0,
        selected: None,
    }
}

/// The bytes of an unfocused live paint of [`PAGE_DOC`] and of the page that
/// stands in for it, as one `(live, page)` pair for each of `top_rows`.
///
/// The live bytes carry the lines that the frame stamps under the
/// diagnostics. The file carries `diagnostics`, and the page takes its
/// gutter and its diagnostics from what the live paint resolved. `theme`
/// replaces the shipped theme when given. The editor shows the byte ranges
/// of `shown` in list order when any are given, and its gutter shows what
/// `numbering` chooses.
///
/// Each of `breaks` holds a byte offset where a layout inlay opens a row and
/// the blanks it gives that row, as View Format lays a line out.
fn live_and_page_bytes(
    theme: Option<Theme>,
    line_numbers: LineNumbers,
    diagnostics: Vec<Diagnostic>,
    shown: &[(usize, usize)],
    top_rows: &[u32],
    numbering: GutterNumbering,
    breaks: &[(usize, usize)],
) -> Vec<(Vec<u8>, Vec<u8>)> {
    use ratatui::layout::Rect;
    use std::path::PathBuf;
    use stoat::{
        action_handlers::dispatch,
        app,
        render::{
            editor::{render_editor_with_overlay, resolve_chrome},
            serialize_buffer,
        },
        smooth_scroll::{PageDiagnostics, page_buffer, render_page_from_snapshot},
        theme::scope,
        undercurl,
        undercurl::UndercurlBatch,
    };
    use stoat_action::OpenFile;
    use stoat_config::WrapMode;

    let mut h = TestHarness::default();
    let root = PathBuf::from("/page-diagnostics");
    let path = root.join("doc.txt");
    h.fake_fs().insert_file(&path, PAGE_DOC.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();
    h.seed_diagnostics(&path, diagnostics);
    if !shown.is_empty() {
        let ranges = shown
            .iter()
            .map(|&(start, end)| ShownRange {
                range: start..end,
                label_above: None,
            })
            .collect();
        app::focused_editor_mut(&mut h.stoat)
            .expect("focused editor")
            .display_map
            .set_shown_ranges(ranges, None);
    }
    app::focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .display_map
        .set_gutter_numbering(numbering);
    if !breaks.is_empty() {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        let inlays = {
            let buffer = editor.display_map.buffer_snapshot();
            breaks
                .iter()
                .map(|&(offset, blanks)| {
                    let anchor = buffer.anchor_at(offset, stoat_text::Bias::Right);
                    let text = format!("\n{}", " ".repeat(blanks));
                    (anchor, text, InlayKind::Layout)
                })
                .collect()
        };
        editor.display_map.splice_inlays(Vec::new(), inlays);
    }

    let theme = theme.map_or_else(|| h.stoat.theme.clone(), Arc::new);
    let fallback = theme.get(scope::UI_TEXT);
    let chrome = resolve_chrome(&theme);
    let set = h.stoat.diagnostics.clone();
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");

    top_rows
        .iter()
        .map(|&top_row| {
            let area = Rect::new(0, 0, 12, 4);
            let mut live = page_buffer(area, &theme);
            let mut undercurls = UndercurlBatch::default();
            undercurls.begin();
            let saved = editor.scroll_row;
            editor.scroll_row = top_row;
            render_editor_with_overlay(
                editor,
                area,
                fallback,
                &theme,
                &chrome,
                &mut live,
                false,
                false,
                line_numbers,
                false,
                None,
                None,
                Some((&path, &set)),
                None,
                true,
                Some(&mut undercurls),
                0.0,
                DiffDials::shipped(),
                WrapMode::None,
                80,
                0,
                &[],
                false,
                None,
                None,
                false,
            );
            editor.scroll_row = saved;
            undercurl::snapshot_cells(&live, undercurls.spans_mut());
            let mut expected = serialize_buffer(&live);
            expected.extend(undercurl::build(&live, undercurls.spans()));

            let cache = editor
                .gutter_severity_cache
                .as_ref()
                .expect("the live paint resolves the diagnostics");
            let gutter = PageGutter::new(
                line_numbers != LineNumbers::Off,
                cache.map.clone(),
                theme.clone(),
                None,
                None,
            )
            .diagnostics(PageDiagnostics {
                spans: cache.spans.clone(),
                colors: chrome.severity.clone(),
                ..Default::default()
            });
            let snapshot = editor.display_map.snapshot();
            let page = render_page_from_snapshot(
                &snapshot,
                top_row,
                fallback,
                12,
                4,
                &gutter,
                false,
                0.0,
                DiffDials::shipped(),
                page_endpoints(&snapshot, top_row, 4),
                None,
                None,
            );
            (expected, page)
        })
        .collect()
}

/// A diagnostic of `severity` from the buffer point `start` to `end`.
fn diagnostic(severity: DiagnosticSeverity, start: (u32, u32), end: (u32, u32)) -> Diagnostic {
    use lsp_types::{Position, Range};

    Diagnostic {
        range: Range::new(Position::new(start.0, start.1), Position::new(end.0, end.1)),
        severity: Some(severity),
        ..Default::default()
    }
}

#[test]
fn pooled_page_places_wide_chars_like_the_live_grid() {
    use ratatui::layout::Rect;
    use std::path::PathBuf;
    use stoat::{
        LineNumbers,
        action_handlers::dispatch,
        app,
        diagnostic_spans::RowSeverity,
        render::{editor::render_editor_with_overlay, serialize_buffer},
        smooth_scroll::{PageGutter, page_buffer, render_page_from_snapshot},
        theme::{Theme, scope},
    };
    use stoat_action::OpenFile;
    use stoat_config::WrapMode;

    let mut h = TestHarness::default();
    let root = PathBuf::from("/page-cjk");
    let path = root.join("doc.txt");
    h.fake_fs()
        .insert_file(&path, "\u{6c49}\u{5b57}ab\n".as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let theme = Theme::empty();
    let chrome = stoat::render::editor::resolve_chrome(&theme);
    let fallback = theme.get(scope::UI_TEXT);
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let gutter = PageGutter::new(
        true,
        Arc::new(RowSeverity::default()),
        Arc::new(theme.clone()),
        None,
        None,
    );

    let area = Rect::new(0, 0, 12, 2);
    let mut expected = page_buffer(area, &theme);
    render_editor_with_overlay(
        editor,
        area,
        fallback,
        &theme,
        &chrome,
        &mut expected,
        false,
        false,
        LineNumbers::Absolute,
        false,
        None,
        None,
        None,
        None,
        true,
        None,
        0.0,
        DiffDials::shipped(),
        WrapMode::None,
        80,
        0,
        &[],
        false,
        None,
        None,
        false,
    );
    let expected = serialize_buffer(&expected);

    let snapshot = editor.display_map.snapshot();
    let got = render_page_from_snapshot(
        &snapshot,
        0,
        fallback,
        12,
        2,
        &gutter,
        false,
        0.0,
        DiffDials::shipped(),
        page_endpoints(&snapshot, 0, 2),
        None,
        None,
    );

    assert_eq!(
        got, expected,
        "the pooled page places wide chars by display width like the live grid",
    );
}

/// A line far wider than the page carries wide chars past the right edge and
/// spans several rope chunks, so the pooled fill's skip to the next newline
/// must land on a char boundary and still reset the column for the next row.
#[test]
fn a_pooled_page_clips_an_over_wide_line_like_the_live_grid() {
    use ratatui::layout::Rect;
    use std::path::PathBuf;
    use stoat::{
        LineNumbers,
        action_handlers::dispatch,
        app,
        diagnostic_spans::RowSeverity,
        render::{editor::render_editor_with_overlay, serialize_buffer},
        smooth_scroll::{PageGutter, page_buffer, render_page_from_snapshot},
        theme::{Theme, scope},
    };
    use stoat_action::OpenFile;
    use stoat_config::WrapMode;

    let mut h = TestHarness::default();
    let root = PathBuf::from("/page-over-wide");
    let path = root.join("doc.txt");
    let line = format!(
        "{}{}{}",
        "x".repeat(10),
        "\u{6c49}".repeat(40),
        "y".repeat(30),
    );
    h.fake_fs()
        .insert_file(&path, format!("{line}\nsecond line\n").as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let theme = Theme::empty();
    let fallback = theme.get(scope::UI_TEXT);
    let chrome = stoat::render::editor::resolve_chrome(&theme);
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let gutter = PageGutter::new(
        true,
        Arc::new(RowSeverity::default()),
        Arc::new(theme.clone()),
        None,
        None,
    );

    let area = Rect::new(0, 0, 20, 3);
    let mut expected = page_buffer(area, &theme);
    render_editor_with_overlay(
        editor,
        area,
        fallback,
        &theme,
        &chrome,
        &mut expected,
        false,
        false,
        LineNumbers::Absolute,
        false,
        None,
        None,
        None,
        None,
        true,
        None,
        0.0,
        DiffDials::shipped(),
        WrapMode::None,
        80,
        0,
        &[],
        false,
        None,
        None,
        false,
    );
    let expected = serialize_buffer(&expected);

    let snapshot = editor.display_map.snapshot();
    let got = render_page_from_snapshot(
        &snapshot,
        0,
        fallback,
        20,
        3,
        &gutter,
        false,
        0.0,
        DiffDials::shipped(),
        page_endpoints(&snapshot, 0, 3),
        None,
        None,
    );

    assert_eq!(
        got, expected,
        "the pooled page clips the over-wide line where the live grid does",
    );
}

/// A pooled page for an unfocused pane must dim exactly as the live grid does:
/// threading `dim` changes the page bytes, and the change is precisely the
/// shared cell blend, so a glide over an inactive pane shows no undimmed flash.
#[test]
fn a_dimmed_page_is_the_undimmed_page_with_the_cell_blend() {
    use ratatui::{
        buffer::Buffer,
        layout::Rect,
        style::{Color, Style},
    };
    use std::path::PathBuf;
    use stoat::{
        action_handlers::dispatch,
        app,
        diagnostic_spans::RowSeverity,
        render::pane::dim_pane_content,
        smooth_scroll::{PageGutter, dim_page, render_page_from_snapshot},
        theme::scope,
        theme_colors::style_rgb,
    };
    use stoat_action::OpenFile;

    let mut h = TestHarness::default();
    let root = PathBuf::from("/page-dim");
    let path = root.join("doc.txt");
    h.fake_fs()
        .insert_file(&path, b"alpha\nbravo\ncharlie\ndelta\n");
    h.stoat.active_workspace_mut().git_root = root;
    dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let theme = h.stoat.theme.clone();
    let bg = style_rgb(theme.try_get(scope::UI_BACKGROUND).and_then(|s| s.bg))
        .expect("default theme has an rgb background");
    let fallback = theme.get(scope::UI_TEXT);
    let gutter = PageGutter::new(
        true,
        Arc::new(RowSeverity::default()),
        theme.clone(),
        None,
        None,
    );
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let snapshot = editor.display_map.snapshot();

    let undimmed = render_page_from_snapshot(
        &snapshot,
        0,
        fallback,
        12,
        4,
        &gutter,
        false,
        0.0,
        DiffDials::shipped(),
        page_endpoints(&snapshot, 0, 4),
        None,
        None,
    );
    let dimmed = render_page_from_snapshot(
        &snapshot,
        0,
        fallback,
        12,
        4,
        &gutter,
        false,
        0.5,
        DiffDials::shipped(),
        page_endpoints(&snapshot, 0, 4),
        None,
        None,
    );
    assert_ne!(undimmed, dimmed, "threading dim changes the page bytes");

    let area = Rect::new(0, 0, 12, 4);
    let mut via_page = Buffer::empty(area);
    via_page[(0, 0)]
        .set_char('x')
        .set_style(Style::default().fg(Color::Rgb(200, 100, 40)));
    let mut via_helper = via_page.clone();
    dim_page(&mut via_page, area, &theme, 0.5);
    dim_pane_content(&mut via_helper, area, bg, 0.5);
    assert_eq!(
        via_page, via_helper,
        "a page dims by exactly the live grid's cell blend"
    );
}

/// The focused editor's pooled page carries the walkthrough spotlight the
/// live grid paints, the dim and the lit annotation, so a glide composites
/// the colors the settled grid shows.
#[test]
fn a_lit_page_is_the_dimmed_page_with_the_annotation_recolored() {
    use ratatui::{buffer::Buffer, layout::Rect, style::Color};
    use std::path::PathBuf;
    use stoat::{
        action_handlers::dispatch,
        app,
        diagnostic_spans::RowSeverity,
        render::walkthrough::Spotlight,
        smooth_scroll::{PageGutter, light_page_range, render_page_from_snapshot},
        theme::scope,
    };
    use stoat_action::OpenFile;

    let mut h = TestHarness::default();
    let root = PathBuf::from("/page-lit");
    let path = root.join("doc.txt");
    h.fake_fs()
        .insert_file(&path, b"alpha\nbravo\ncharlie\ndelta\n");
    h.stoat.active_workspace_mut().git_root = root;
    dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let theme = h.stoat.theme.clone();
    let fallback = theme.get(scope::UI_TEXT);
    let gutter = PageGutter::new(true, Arc::new(RowSeverity::default()), theme, None, None);
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let snapshot = editor.display_map.snapshot();
    // "bravo" is the second line, offsets 6 through 10.
    let spotlight = |dim: f32| Spotlight {
        range: 6..=10,
        color: [1, 2, 3],
        dim,
    };

    let page = |spotlight: Option<&Spotlight>, dim: f32| {
        render_page_from_snapshot(
            &snapshot,
            0,
            fallback,
            12,
            4,
            &gutter,
            false,
            dim,
            DiffDials::shipped(),
            page_endpoints(&snapshot, 0, 4),
            None,
            spotlight,
        )
    };
    let lit_page = page(Some(&spotlight(0.5)), 0.0);
    assert_ne!(
        lit_page,
        page(None, 0.5),
        "the annotation is recolored over the dim",
    );
    assert_ne!(
        lit_page,
        page(Some(&spotlight(0.0)), 0.0),
        "and the spotlight dims the rest of the page",
    );

    let area = Rect::new(0, 0, 12, 4);
    let gutter_w = 3;
    let mut lit = Buffer::empty(area);
    light_page_range(&mut lit, area, gutter_w, 0, &snapshot, &spotlight(0.5));
    let mut expected = Buffer::empty(area);
    for x in gutter_w..gutter_w + 5 {
        expected[(x, 1)].set_fg(Color::Rgb(1, 2, 3));
    }
    assert_eq!(
        lit, expected,
        "the five cells of bravo take the marker color and no other cell changes",
    );
}

/// A conflict-view page must carry the same three columns as the live grid,
/// so a wheel glide over the pool does not drop to the bare center buffer
/// and back at settle. The grid's scene components ride the page after its
/// cells.
#[test]
fn conflict_view_page_paints_the_three_column_body() {
    use ratatui::layout::Rect;
    use std::path::PathBuf;
    use stoat::{
        render::{
            conflict_view::{GridPaint, render_conflict_rows},
            serialize_buffer,
        },
        smooth_scroll::{page_buffer, render_conflict_page_from_parts},
        test_harness::TestHarness,
        theme::scope,
    };
    use stoat_widgets::ApcScene;

    let mut h = TestHarness::with_size(150, 24);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");
    h.fake_git()
        .add_repo("/repo")
        .with_fs(h.fake_fs())
        .conflicted_file(
            "f.txt",
            Some("a\nbase\nz\n"),
            Some("a\nOURS\nz\n"),
            Some("a\nTHEIRS\nz\n"),
        );
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Conflict);
    h.settle();

    let theme = Arc::new(h.stoat.theme.clone());
    let fallback = theme.get(scope::UI_TEXT);
    let (snapshot, mut state) = {
        let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("center editor");
        (
            editor.display_map.snapshot(),
            editor.conflict_view.clone().expect("conflict view state"),
        )
    };

    let area = Rect::new(0, 0, 150, 8);
    let mut cells = page_buffer(area, &theme);
    let mut scene = ApcScene::new();
    {
        let (doc, derived) = Arc::make_mut(&mut state).derived(&snapshot);
        render_conflict_rows(
            &snapshot,
            doc,
            derived,
            0,
            area,
            fallback,
            &theme,
            &mut cells,
            None,
            None,
            Some(GridPaint {
                scene: &mut scene,
                cursor_row: None,
                chip_menu: None,
                layout: None,
                hover: None,
            }),
        );
    }
    let decorations = scene.buffer().clone();
    let mut expected = serialize_buffer(&cells);
    expected.extend_from_slice(&decorations);

    let got = render_conflict_page_from_parts(&snapshot, &state, &theme, 7, 0, fallback, 150, 8);
    assert_eq!(
        (
            decorations.is_empty(),
            got.windows(expected.len()).any(|w| w == expected)
        ),
        (false, true),
        "the conflict page carries the grid's cells and components inside its fill frames",
    );
}

/// A pooled page baked with a cursor line paints relative numbers in its
/// gutter, matching the live render so the settle handoff shows no shift.
#[test]
fn pooled_page_paints_relative_numbers() {
    use ratatui::{buffer::Buffer, layout::Rect};
    use std::path::PathBuf;
    use stoat::{
        action_handlers::dispatch,
        app,
        diagnostic_spans::RowSeverity,
        smooth_scroll::{PageGutter, paint_page_gutter},
        theme::Theme,
    };
    use stoat_action::OpenFile;

    let mut h = TestHarness::default();
    let root = PathBuf::from("/page-relnum");
    let path = root.join("doc.txt");
    h.fake_fs()
        .insert_file(&path, b"one\ntwo\nthree\nfour\nfive");
    h.stoat.active_workspace_mut().git_root = root;
    dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let theme = Theme::empty();
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let snapshot = editor.display_map.snapshot();

    // A cursor with two lines above it numbers every line by its distance from
    // line 3, which keeps its absolute number.
    let gutter = PageGutter::new(
        true,
        Arc::new(RowSeverity::default()),
        Arc::new(theme),
        None,
        Some(2),
    );
    let area = Rect::new(0, 0, 12, 5);
    let mut buf = Buffer::empty(area);
    let (width, _) = paint_page_gutter(
        &snapshot,
        0,
        5,
        &mut buf,
        area,
        &gutter,
        Style::default(),
        0.0,
        None,
    );

    let digits: Vec<String> = (0..5)
        .map(|y| {
            (0..width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
                .trim()
                .to_string()
        })
        .collect();
    assert_eq!(digits, ["2", "1", "3", "1", "2"]);
}

/// Split `bytes` into the sequence of decoded stoatty commands, ignoring the
/// raw page VT that rides between `fill`/`fill_end` markers.
fn commands(bytes: &[u8]) -> Vec<Command> {
    let mut out = Vec::new();
    let mut rest = bytes;
    while let Some(start) = find(rest, b"\x1b_") {
        let after = &rest[start..];
        let Some(end) = find(after, b"\x1b\\") else {
            break;
        };
        let frame = &after[..end + 2];
        if let Some(cmd) = decode(frame) {
            out.push(cmd);
        }
        rest = &after[end + 2..];
    }
    out
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// A refill resolves one set of endpoints across the pages it spawns, so
/// each page now chunks against a set reaching past its own rows. That is
/// only sound if a wider set paints the same bytes as the page's own, which
/// is what this holds it to. A file with syntax highlighting is the case
/// where endpoints exist to get wrong.
#[test]
fn a_shared_endpoint_set_paints_each_page_as_its_own_would() {
    use ratatui::style::Color;
    use std::path::PathBuf;
    use stoat::{
        action_handlers::dispatch,
        app,
        buffer::BufferId,
        diagnostic_spans::RowSeverity,
        display_map::highlights::{HighlightStyle, HighlightStyleInterner, SemanticTokenHighlight},
        smooth_scroll::{PageGutter, page_top_row, render_page_fill},
        theme::{Theme, scope},
    };
    use stoat_action::OpenFile;

    let mut h = TestHarness::default();
    let root = PathBuf::from("/shared-endpoints");
    let path = root.join("doc.rs");
    let source: String = (0..30)
        .map(|i| format!("fn f{i}() -> u32 {{ let x = {i}; x }}\n"))
        .collect();
    h.fake_fs().insert_file(&path, source.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let theme = Theme::empty();
    let fallback = theme.get(scope::UI_TEXT);
    let gutter = PageGutter::new(
        true,
        Arc::new(RowSeverity::default()),
        Arc::new(theme.clone()),
        None,
        None,
    );

    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");

    // A colored token on each row, so the shared set spans rows the page
    // being painted does not and there is something for a wrong span to
    // drop.
    let (tokens, interner) = {
        let mut interner = HighlightStyleInterner::default();
        let style_id = interner.push(HighlightStyle {
            foreground: Some(Color::Red),
            ..Default::default()
        });
        let snap = editor.display_map.snapshot().buffer_snapshot().clone();
        let tokens: Vec<SemanticTokenHighlight> = (0..30u32)
            .map(|row| {
                let start = snap.rope().point_to_offset(stoat_text::Point::new(row, 0));
                SemanticTokenHighlight {
                    range: snap.anchor_at(start, stoat_text::Bias::Right)
                        ..snap.anchor_at(start + 2, stoat_text::Bias::Left),
                    style: style_id,
                }
            })
            .collect();
        (Arc::from(tokens), Arc::new(interner))
    };
    editor
        .display_map
        .set_semantic_token_highlights(BufferId::new(0), tokens, interner);

    let snapshot = editor.display_map.snapshot();

    let height = 4u16;
    let pages = [2u64, 3, 4];
    let shared = {
        let top = page_top_row(pages[0], height);
        let bottom = page_top_row(pages[pages.len() - 1], height) + height as u32;
        snapshot.highlighted_endpoints(top..bottom)
    };
    assert!(
        !shared.is_empty(),
        "the fixture must carry highlights for this to test anything",
    );

    for index in pages {
        let own = page_endpoints(&snapshot, page_top_row(index, height), height);
        let fill = |endpoints| {
            render_page_fill(
                &snapshot,
                5,
                index,
                fallback,
                40,
                height,
                &gutter,
                false,
                0.0,
                DiffDials::shipped(),
                endpoints,
                None,
                None,
            )
        };
        assert_eq!(fill(shared.clone()), fill(own), "page {index}");
    }
}

#[test]
fn render_page_fill_wraps_the_page_in_fill_frames() {
    use std::path::PathBuf;
    use stoat::{
        action_handlers::dispatch,
        app,
        diagnostic_spans::RowSeverity,
        smooth_scroll::{PageGutter, render_page_fill, render_page_from_snapshot},
        theme::{Theme, scope},
    };
    use stoat_action::OpenFile;
    use stoatty_protocol::command::FillCommand;

    let mut h = TestHarness::default();
    let root = PathBuf::from("/page-fill");
    let path = root.join("doc.txt");
    h.fake_fs()
        .insert_file(&path, b"alpha\nbravo\ncharlie\ndelta\necho\nfoxtrot\n");
    h.stoat.active_workspace_mut().git_root = root;
    dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let fallback = Theme::empty().get(scope::UI_TEXT);
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let snapshot = editor.display_map.snapshot();
    let gutter = PageGutter::new(
        false,
        Arc::new(RowSeverity::default()),
        Arc::new(Theme::empty()),
        None,
        None,
    );

    let frame = render_page_fill(
        &snapshot,
        7,
        2,
        fallback,
        12,
        3,
        &gutter,
        false,
        0.0,
        DiffDials::shipped(),
        page_endpoints(&snapshot, 6, 3),
        None,
        None,
    );

    let cmds = commands(&frame);
    assert!(
        cmds.contains(&Command::Fill(FillCommand { pool: 7, index: 2 })),
        "frame opens with the slot's fill, got {cmds:?}"
    );
    assert!(
        cmds.contains(&Command::FillEnd),
        "frame closes the fill, got {cmds:?}"
    );

    let page = render_page_from_snapshot(
        &snapshot,
        2 * 3,
        fallback,
        12,
        3,
        &gutter,
        false,
        0.0,
        DiffDials::shipped(),
        page_endpoints(&snapshot, 6, 3),
        None,
        None,
    );
    assert!(
        find(&frame, &page).is_some(),
        "the page bytes ride between the fill markers"
    );
}

#[test]
fn rich_page_fill_carries_gutter_component_frames() {
    use stoat::smooth_scroll::render_page_fill;

    let (snapshot, gutter, fallback) = rich_gutter_page();
    let frame = render_page_fill(
        &snapshot,
        3,
        0,
        fallback,
        12,
        4,
        &gutter,
        false,
        0.0,
        DiffDials::shipped(),
        page_endpoints(&snapshot, 0, 4),
        None,
        None,
    );
    let cmds = commands(&frame);

    assert!(
        cmds.iter().any(|cmd| matches!(cmd, Command::TextRun(_))),
        "the rich page fill carries the scaled line-number runs, got {cmds:?}"
    );
    assert!(
        cmds.iter().any(|cmd| matches!(cmd, Command::Bar(_))),
        "the rich page fill carries the gutter separator bar, got {cmds:?}"
    );
}

/// A rich page lays its gutter out as scene components alone, so the page
/// cells under the gutter keep the page background.
#[test]
fn a_rich_page_gutter_writes_no_cell() {
    use ratatui::layout::Rect;
    use stoat::smooth_scroll::{page_buffer, paint_page_gutter};

    let (snapshot, gutter, fallback) = rich_gutter_page();
    let area = Rect::new(0, 0, 12, 4);
    let mut buf = page_buffer(area, gutter.theme());
    let (width, components) = paint_page_gutter(
        &snapshot, 0, 4, &mut buf, area, &gutter, fallback, 0.0, None,
    );

    assert_eq!(
        (width > 0, components.is_empty(), buf),
        (true, false, page_buffer(area, gutter.theme())),
        "the gutter reserves its columns and rides the scene, writing no cell",
    );
}

/// The snapshot of a six-line document, the rich page gutter of the shipped
/// theme, which numbers the document absolutely, and that theme's text style.
fn rich_gutter_page() -> (DisplaySnapshot, PageGutter, Style) {
    rich_gutter_page_showing(&[], None)
}

/// [`rich_gutter_page`] with the editor showing each run of `shown` rows, with
/// the label drawn above it, and `tail` under the last, when `shown` holds any.
fn rich_gutter_page_showing(
    shown: &[(Range<u32>, Option<&str>)],
    tail: Option<&str>,
) -> (DisplaySnapshot, PageGutter, Style) {
    use std::path::PathBuf;
    use stoat::{
        action_handlers::dispatch, app, diagnostic_spans::RowSeverity,
        render::editor::resolve_rich_gutter, theme::scope,
    };
    use stoat_action::OpenFile;

    let mut h = TestHarness::default();
    let root = PathBuf::from("/rich-page");
    let path = root.join("doc.txt");
    h.fake_fs()
        .insert_file(&path, b"alpha\nbravo\ncharlie\ndelta\necho\nfoxtrot\n");
    h.stoat.active_workspace_mut().git_root = root;
    dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    if !shown.is_empty() {
        h.show_line_ranges(shown, tail);
    }

    let theme = h.stoat.theme.clone();
    let fallback = theme.get(scope::UI_TEXT);
    let rich = resolve_rich_gutter(&theme, fallback)
        .expect("the shipped theme resolves the rich gutter colors");
    let gutter = PageGutter::new(
        true,
        Arc::new(RowSeverity::default()),
        theme,
        Some(rich),
        None,
    );

    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    (editor.display_map.snapshot(), gutter, fallback)
}

/// A pooled page draws a hidden-run row as the live grid draws it, one hatched
/// bar across the whole page and the label as a caption run seven cells and
/// two sixteenths in. The page gutter draws nothing on the row.
#[test]
fn a_pooled_page_draws_the_hidden_run_row() {
    let (drawn, _) = hidden_run_page(0.0);
    let expected = hidden_run_draws([0x17, 0x19, 0x1e], [0x1b, 0x1d, 0x22], [0x83, 0x8a, 0x98]);
    assert_eq!(drawn, [&expected; 2]);
}

/// A dimmed page fades the hidden-run row's hatch and label toward the rich
/// gutter's background, the ground the gutter fades its own colors toward.
#[test]
fn a_dimmed_page_fades_the_hidden_run_row_toward_the_gutter_ground() {
    let (drawn, ground) = hidden_run_page(0.5);
    let fade = |color| theme_colors::dim_rgb(color, ground, 0.5);
    let expected = hidden_run_draws(
        fade([0x17, 0x19, 0x1e]),
        fade([0x1b, 0x1d, 0x22]),
        fade([0x83, 0x8a, 0x98]),
    );
    assert_eq!(drawn, [&expected; 2]);
}

/// The bars and text runs on the third row of a 24-cell page dimmed by `dim`,
/// from its whole fill and from its decorations-only batch, with the rich
/// gutter's background.
///
/// The page shows rows 4 and 5, then rows 0 and 1 under the label
/// `alpha, bravo`, so its third row is the label's.
fn hidden_run_page(dim: f32) -> ([Vec<Command>; 2], [u8; 3]) {
    let (snapshot, gutter, fallback) =
        rich_gutter_page_showing(&[(4..6, None), (0..2, Some("alpha, bravo"))], None);
    let whole = smooth_scroll::render_page_from_snapshot(
        &snapshot,
        0,
        fallback,
        24,
        5,
        &gutter,
        false,
        dim,
        DiffDials::shipped(),
        page_endpoints(&snapshot, 0, 5),
        None,
        None,
    );
    let batch = smooth_scroll::render_page_decorations(
        &snapshot,
        3,
        0,
        24,
        5,
        &gutter,
        false,
        fallback,
        dim,
        DiffDials::shipped(),
        None,
    );

    let drawn = [whole, batch].map(|bytes| {
        decode_stream(&bytes)
            .into_iter()
            .filter(|command| match command {
                Command::Bar(bar) => bar.y <= 32 && 32 < bar.y + bar.height as i16,
                Command::TextRun(run) => run.row == 32,
                _ => false,
            })
            .collect()
    });
    (drawn, gutter.rich.expect("the fixture's rich gutter").bg)
}

/// The hatched bar and the label run [`hidden_run_page`] draws, in `fill`,
/// `lines`, and `label`.
fn hidden_run_draws(fill: [u8; 3], lines: [u8; 3], label: [u8; 3]) -> [Command; 2] {
    [
        Command::Bar(BarCommand {
            x: 0,
            y: 32,
            width: 24 * 16,
            height: 16,
            color: fill,
            occludes: false,
            hatch: Some(lines),
            radius: 0,
            corners: 0,
        }),
        Command::TextRun(TextRunCommand {
            col: 114,
            row: 32,
            scale: 256,
            color: label,
            bg: None,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: "alpha, bravo".to_owned(),
        }),
    ]
}

/// A decorations-only batch stands in for the components a whole fill lays
/// over its cells, so for one page and cursor line the two carry the same
/// bytes.
#[test]
fn a_decorations_batch_carries_the_components_a_whole_fill_lays_over_its_cells() {
    use std::path::PathBuf;
    use stoat::{
        action_handlers::dispatch,
        app,
        diagnostic_spans::RowSeverity,
        render::editor::resolve_rich_gutter,
        smooth_scroll::{PageGutter, render_page_decorations, render_page_fill},
        theme::scope,
    };
    use stoat_action::OpenFile;
    use stoatty_protocol::command::{encode_fill_decorations_into, encode_fill_end};

    let mut h = TestHarness::default();
    let root = PathBuf::from("/rich-decorations");
    let path = root.join("doc.txt");
    let body: String = (0..12).map(|i| format!("line {i}\n")).collect();
    h.fake_fs().insert_file(&path, body.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let theme = h.stoat.theme.clone();
    let fallback = theme.get(scope::UI_TEXT);
    let rich = resolve_rich_gutter(&theme, fallback)
        .expect("the shipped theme resolves the rich gutter colors");
    let gutter = PageGutter::new(
        true,
        Arc::new(RowSeverity::default()),
        theme.clone(),
        Some(rich),
        Some(6),
    );
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let snapshot = editor.display_map.snapshot();

    let fill = render_page_fill(
        &snapshot,
        3,
        1,
        fallback,
        12,
        4,
        &gutter,
        false,
        0.0,
        DiffDials::shipped(),
        page_endpoints(&snapshot, 4, 4),
        None,
        None,
    );
    let decorations = render_page_decorations(
        &snapshot,
        3,
        1,
        12,
        4,
        &gutter,
        false,
        fallback,
        0.0,
        DiffDials::shipped(),
        None,
    );

    let mut open = Vec::new();
    encode_fill_decorations_into(&mut open, 3, 1);
    let close = encode_fill_end();
    let components = decorations
        .strip_prefix(open.as_slice())
        .and_then(|rest| rest.strip_suffix(close.as_slice()))
        .expect("the batch is one decorations-only scope for page 1");
    assert!(!components.is_empty(), "page 1 has numbers to lay out");
    assert!(
        fill.ends_with(&[components, close.as_slice()].concat()),
        "the whole fill of page 1 closes with the same components"
    );
}

/// A decorations-only batch closes with the fold chips a whole fill lays over
/// its cells, so a refill that keeps a page's cells keeps its chips.
#[test]
fn a_decorations_batch_carries_the_fold_chips_a_whole_fill_lays() {
    let (tail, closes, gutter) = fold_chip_page(0.0);
    assert_eq!(
        (tail, closes),
        (
            fold_chip_draws(gutter, [0x22, 0x25, 0x2b], [0x83, 0x8a, 0x98]),
            true
        )
    );
}

/// A dimmed page fades its fold chip toward the editor surface, the ground the
/// page's gutter fades its own colors toward.
#[test]
fn a_dimmed_page_fades_its_fold_chip_toward_the_surface() {
    let (tail, closes, gutter) = fold_chip_page(0.5);
    let fade = |color| theme_colors::dim_rgb(color, [0x17, 0x19, 0x1e], 0.5);
    assert_eq!(
        (tail, closes),
        (
            fold_chip_draws(gutter, fade([0x22, 0x25, 0x2b]), fade([0x83, 0x8a, 0x98])),
            true
        )
    );
}

/// A page draws no chip over a value a fold previews, in its whole fill or in
/// a decorations-only batch, so it draws as a page with no fold does. The
/// preview stands on line 5's first word, which [`fold_chip_page`] folds.
#[test]
fn a_page_draws_no_chip_over_a_previewed_value() {
    let word = 5 * "line 0\n".len();
    let previewed = page_tail(0.0, |map| {
        let x = PreviewText::new([("x", PreviewPart::Literal)]);
        map.set_value_previews(vec![(word..word + 4, x)]);
    });
    assert_eq!(previewed, page_tail(0.0, |_| {}));
}

/// [`page_tail`] with line 5's first word folded, which reads `...` on the
/// page's second row.
fn fold_chip_page(dim: f32) -> (Vec<Command>, bool, i16) {
    page_tail(dim, |map| {
        map.fold(vec![
            stoat_text::Point::new(5, 0)..stoat_text::Point::new(5, 4),
        ]);
    })
}

/// The last three commands of the decorations-only batch for page 1 of a 12
/// by 4 page over twelve lines, dimmed by `dim`, once `install` has changed
/// the page's display map. With them, whether the page's whole fill closes
/// with the batch's components, and the sixteenths of the page's number
/// gutter.
///
/// The page shows lines 4 to 7. The gutter draws chips at a 9 by 18 px cell.
fn page_tail(dim: f32, install: impl FnOnce(&mut DisplayMap)) -> (Vec<Command>, bool, i16) {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/fold-chips");
    let path = root.join("doc.txt");
    let body: String = (0..12).map(|i| format!("line {i}\n")).collect();
    h.fake_fs().insert_file(&path, body.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    stoat::action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let theme = h.stoat.theme.clone();
    let fallback = theme.get(scope::UI_TEXT);
    let rich = resolve_rich_gutter(&theme, fallback)
        .expect("the shipped theme resolves the rich gutter colors");
    let gutter_w =
        measure_gutter_width(2, Some(rich.number_scale), false, GutterNumbering::Line) as i16 * 16;
    let gutter = PageGutter::new(
        true,
        Arc::new(RowSeverity::default()),
        theme,
        Some(rich),
        None,
    )
    .pixel_rows(Some(RowMetrics {
        cell: [9, 18],
        scale: 1.0,
    }));
    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    install(&mut editor.display_map);

    let (tail, closes) = batch_tail(&editor.display_map.snapshot(), (1, 4), &gutter, dim, 3);
    (tail, closes, gutter_w)
}

/// The last `count` commands of the decorations-only batch for page `index` of
/// `snapshot`, 12 cells by `height` rows and dimmed by `dim`, with whether the
/// page's whole fill closes with the batch's components.
fn batch_tail(
    snapshot: &DisplaySnapshot,
    (index, height): (u64, u16),
    gutter: &PageGutter,
    dim: f32,
    count: usize,
) -> (Vec<Command>, bool) {
    let fallback = gutter.theme.get(scope::UI_TEXT);
    let top_row = smooth_scroll::page_top_row(index, height);
    let fill = smooth_scroll::render_page_fill(
        snapshot,
        3,
        index,
        fallback,
        12,
        height,
        gutter,
        false,
        dim,
        DiffDials::shipped(),
        page_endpoints(snapshot, top_row, height),
        None,
        None,
    );
    let decorations = smooth_scroll::render_page_decorations(
        snapshot,
        3,
        index,
        12,
        height,
        gutter,
        false,
        fallback,
        dim,
        DiffDials::shipped(),
        None,
    );
    let mut open = Vec::new();
    encode_fill_decorations_into(&mut open, 3, index);
    let close = encode_fill_end();
    let components = decorations
        .strip_prefix(open.as_slice())
        .and_then(|rest| rest.strip_suffix(close.as_slice()))
        .expect("the batch is one decorations-only scope for the page");

    let drawn = decode_stream(components);
    (
        drawn[drawn.len().saturating_sub(count)..].to_vec(),
        fill.ends_with(&[components, close.as_slice()].concat()),
    )
}

/// The chip of [`fold_chip_page`] past a number gutter `gutter` sixteenths
/// wide, its box in `color` under its label in `label`.
///
/// The harness draws type at a full cell, so the label advances 48
/// sixteenths. A 9 by 18 px cell gives the chip's 4, 10, 9, 2, and 14 px as 7,
/// 18, 16, 2, and 12 sixteenths.
fn fold_chip_draws(gutter: i16, color: [u8; 3], label: [u8; 3]) -> Vec<Command> {
    vec![
        Command::Bar(BarCommand {
            x: gutter + 7,
            y: 16 + 2,
            width: 48 + 18,
            height: 12,
            color,
            occludes: false,
            hatch: None,
            radius: 4,
            corners: 0,
        }),
        Command::TextRun(TextRunCommand {
            col: gutter + 16,
            row: 16,
            scale: 256,
            color: label,
            bg: None,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
            text: "...".to_owned(),
        }),
        Command::TextRunEnd,
    ]
}

/// A decorations-only batch closes with the indent guides a whole fill lays,
/// so a refill that keeps a page's cells keeps its guides.
#[test]
fn a_decorations_batch_carries_the_guides_a_whole_fill_lays() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/guides");
    let path = root.join("doc.txt");
    h.fake_fs().insert_file(&path, b"{\n  a\n    b\n  c\n}\n");
    h.stoat.active_workspace_mut().git_root = root;
    stoat::action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let theme = h.stoat.theme.clone();
    let fallback = theme.get(scope::UI_TEXT);
    let rich = resolve_rich_gutter(&theme, fallback)
        .expect("the shipped theme resolves the rich gutter colors");
    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let snapshot = editor.display_map.snapshot();
    let gutter_w = measure_gutter_width(
        gutter_width_digits(&snapshot),
        Some(rich.number_scale),
        false,
        snapshot.gutter_numbering(),
    ) as i16
        * 16;
    let marks = {
        let buffer = snapshot.buffer_snapshot();
        let entry = |row, depth| {
            let start = buffer
                .rope()
                .point_to_offset(stoat_text::Point::new(row, 0));
            (buffer.anchor_at(start, stoat_text::Bias::Right), depth)
        };
        LineMarks {
            depths: vec![entry(1, 1), entry(2, 2), entry(3, 1), entry(4, 0)],
            indent_width: 2,
            ..LineMarks::default()
        }
    };
    let gutter = PageGutter::new(
        true,
        Arc::new(RowSeverity::default()),
        theme,
        Some(rich),
        None,
    )
    .pixel_rows(Some(RowMetrics {
        cell: [9, 18],
        scale: 1.0,
    }))
    .marks(Some(Arc::new(marks)));

    let guide = |col: i16, row: i16| {
        Command::Bar(BarCommand {
            x: gutter_w + col,
            y: row * 16,
            width: 2,
            height: 16,
            color: [0x27, 0x2b, 0x33],
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        })
    };

    assert_eq!(
        batch_tail(&snapshot, (0, 5), &gutter, 0.0, 4),
        (
            vec![guide(0, 1), guide(0, 2), guide(32, 2), guide(0, 3)],
            true
        ),
    );
}

/// A decorations-only batch closes with the corners that round a tested
/// ground, as a whole fill does, so a refill that keeps a page's cells keeps
/// them. A corner takes the fill of the cursor line on its row, faded as the
/// page fades, and the surface on every other row.
#[test]
fn a_decorations_batch_carries_the_ground_corners_a_whole_fill_lays() {
    let [(off_line, text), (on_line, _)] = [1, 2].map(|line| tested_ground_page(line, 4));
    let corners = |color| {
        let corners = [(32, 0), (32, 15), (78, 0), (78, 15)].map(|(x, y)| {
            Command::Bar(BarCommand {
                x: text + x,
                y,
                width: 2,
                height: 1,
                color,
                occludes: false,
                hatch: None,
                radius: 0,
                corners: 0,
            })
        });
        (corners.to_vec(), true)
    };
    assert_eq!(
        [off_line, on_line],
        [corners([0x17, 0x19, 0x1e]), corners(FADED_LINE_FILL)],
    );
}

/// A page fills its cursor line on each side of a tested ground, since the
/// terminal draws a page's bars over its cells. A whole fill and a
/// decorations-only batch both lay the bars, ahead of their other frames and
/// faded as the page fades.
#[test]
fn a_page_fills_its_cursor_line_on_each_side_of_a_tested_ground() {
    let ((drawn, closes), text) = tested_ground_page(2, usize::MAX);
    let bar = |x: i16, end: i16| {
        Command::Bar(BarCommand {
            x,
            y: 0,
            width: (end - x) as u16,
            height: 16,
            color: FADED_LINE_FILL,
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        })
    };
    assert_eq!(
        (&drawn[..2], closes),
        (&[bar(0, text + 32), bar(text + 80, 12 * 16)][..], true),
    );
}

/// [`batch_tail`] of a page that shows `charlie` alone, whose `arl` stands on
/// the tested ground, faded by half with the cursor on the 1-based `line`.
/// `charlie` is line 2. With it, the sixteenths of the page's number gutter.
fn tested_ground_page(line: u32, count: usize) -> ((Vec<Command>, bool), i16) {
    let mut h = alpha_bravo("/corners");
    let theme = h.stoat.theme.clone();
    let rich = resolve_rich_gutter(&theme, theme.get(scope::UI_TEXT))
        .expect("the shipped theme resolves the rich gutter colors");
    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let snapshot = editor.display_map.snapshot();
    let text = measure_gutter_width(
        gutter_width_digits(&snapshot),
        Some(rich.number_scale),
        false,
        snapshot.gutter_numbering(),
    ) as i16
        * 16;
    let layer = {
        let buffer = snapshot.buffer_snapshot();
        let arl = buffer.anchor_at(14, stoat_text::Bias::Right)
            ..buffer.anchor_at(17, stoat_text::Bias::Left);
        MarkLayer {
            grounds: vec![(arl, NoteKind::Tested)],
            ..MarkLayer::default()
        }
    };
    let gutter = PageGutter::new(
        true,
        Arc::new(RowSeverity::default()),
        theme,
        Some(rich),
        None,
    )
    .pixel_rows(Some(RowMetrics {
        cell: [9, 18],
        scale: 1.0,
    }))
    .layers(vec![Arc::new(layer)])
    .cursor_line(Some((CursorLine { line, row: None }, [0x1c, 0x22, 0x30])));

    (batch_tail(&snapshot, (1, 1), &gutter, 0.5, count), text)
}

/// Without fold chip metrics a pooled page paints a fold's placeholder in the
/// chip's cell colors, cell for cell as the live grid paints it.
#[test]
fn a_pooled_page_paints_a_fold_placeholder_as_the_live_grid_does() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/page-fold");
    let path = root.join("doc.txt");
    h.fake_fs().insert_file(&path, b"alpha bravo\ncharlie\n");
    h.stoat.active_workspace_mut().git_root = root;
    stoat::action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let theme = h.stoat.theme.clone();
    let fallback = theme.get(scope::UI_TEXT);
    let chrome = stoat::render::editor::resolve_chrome(&theme);
    let gutter = PageGutter::new(
        true,
        Arc::new(RowSeverity::default()),
        theme.clone(),
        None,
        None,
    );
    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.display_map.fold(vec![
        stoat_text::Point::new(0, 6)..stoat_text::Point::new(0, 11),
    ]);

    let area = Rect::new(0, 0, 20, 2);
    let mut live = smooth_scroll::page_buffer(area, &theme);
    render_editor_with_overlay(
        editor,
        area,
        fallback,
        &theme,
        &chrome,
        &mut live,
        false,
        false,
        LineNumbers::Absolute,
        false,
        None,
        None,
        None,
        None,
        true,
        None,
        0.0,
        DiffDials::shipped(),
        WrapMode::None,
        80,
        0,
        &[],
        false,
        None,
        None,
        false,
    );
    let chip = (Color::Rgb(0x83, 0x8a, 0x98), Color::Rgb(0x22, 0x25, 0x2b));
    let chipped: String = (0..20)
        .filter(|&x| (live[(x, 0)].fg, live[(x, 0)].bg) == chip)
        .map(|x| live[(x, 0)].symbol())
        .collect();

    let snapshot = editor.display_map.snapshot();
    let page = smooth_scroll::render_page_from_snapshot(
        &snapshot,
        0,
        fallback,
        20,
        2,
        &gutter,
        false,
        0.0,
        DiffDials::shipped(),
        page_endpoints(&snapshot, 0, 2),
        None,
        None,
    );

    assert_eq!(
        (chipped, page),
        ("...".to_string(), serialize_buffer(&live))
    );
}

/// A pooled page sets an error's ground under its text, and an empty
/// error's ground in the cell after its line, cell for cell as the live grid
/// sets them.
#[test]
fn a_pooled_page_grounds_an_error_as_the_live_grid_does() {
    let mut h = alpha_bravo("/page-ground");
    let ground = h
        .stoat
        .theme
        .get(scope::UI_DIAGNOSTIC_ERROR_GROUND)
        .bg
        .expect("the shipped theme grounds an error");
    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let marks = {
        let buffer = editor.display_map.buffer_snapshot();
        let bravo = buffer.anchor_at(6, stoat_text::Bias::Right)
            ..buffer.anchor_at(11, stoat_text::Bias::Left);
        let after = buffer.anchor_at(19, stoat_text::Bias::Right);
        Arc::new(LineMarks {
            grounds: vec![(bravo, NoteKind::Error), (after..after, NoteKind::Error)],
            ..LineMarks::default()
        })
    };
    editor.marks = Some(Arc::clone(&marks));
    let gutter = plain_page_gutter(&h).marks(Some(marks));
    let (live, page) = live_and_page(&mut h, &gutter, 20);

    assert_eq!(
        ([0, 1].map(|y| grounded(&live, y, ground)), page),
        (
            ["bravo".to_string(), " ".to_string()],
            serialize_buffer(&live)
        ),
    );
}

/// A pooled page sets an unsaved edit's ground under its text and notes the
/// edit after its line, cell for cell as the live grid does, from the mark
/// layer the editor holds.
#[test]
fn a_pooled_page_grounds_and_notes_an_edit_as_the_live_grid_does() {
    let mut h = alpha_bravo("/page-edit");
    let ground = h
        .stoat
        .theme
        .get(scope::UI_DATA_NOTE_EDIT_GROUND)
        .bg
        .expect("the shipped theme grounds an edit");
    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let layer = {
        let buffer = editor.display_map.buffer_snapshot();
        let bravo = buffer.anchor_at(6, stoat_text::Bias::Right)
            ..buffer.anchor_at(11, stoat_text::Bias::Left);
        let note = LineNote {
            at: bravo.start,
            kind: NoteKind::Edit,
            text: "edited: was b".to_string(),
            chip: None,
        };
        Arc::new(MarkLayer {
            notes: vec![note],
            grounds: vec![(bravo, NoteKind::Edit)],
            ..MarkLayer::default()
        })
    };
    editor.view_marks = Some(Arc::clone(&layer));
    let gutter = plain_page_gutter(&h).layers(vec![layer]);
    let (live, page) = live_and_page(&mut h, &gutter, 40);
    let first_row: String = (0..40).map(|x| live[(x, 0)].symbol()).collect();

    assert_eq!(
        (
            grounded(&live, 0, ground),
            first_row.trim_end().to_string(),
            page
        ),
        (
            "bravo".to_string(),
            "  1  alpha bravo   edited: was b".to_string(),
            serialize_buffer(&live)
        ),
    );
}

/// A pooled page's rich gutter draws the plain editor's hunk and state
/// lanes where the live gutter draws them, the hunk bar at the kind's full
/// color on a row the tree pass reached and on one it has not.
#[test]
fn a_pooled_page_gutter_draws_the_hunk_and_state_lanes() {
    use std::path::PathBuf;
    use stoat::{
        action_handlers::dispatch,
        app,
        diagnostic_spans::RowSeverity,
        diff_map::{DiffHunk, DiffHunkStatus, DiffMap, TokenDetail},
        minimap::color_to_rgb,
        render::editor::resolve_rich_gutter,
        smooth_scroll::{PageGutter, render_page_decorations},
        theme::scope,
    };
    use stoat_action::OpenFile;
    use stoatty_protocol::command::{BarCommand, encode_bar};

    let mut h = TestHarness::default();
    let root = PathBuf::from("/pooled-bar");
    let path = root.join("doc.txt");
    h.fake_fs().insert_file(&path, b"a\nB\nC\n");
    h.stoat.active_workspace_mut().git_root = root;
    dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let reached = DiffHunk {
        status: DiffHunkStatus::Modified,
        buffer_start_line: 1,
        buffer_line_range: 1..2,
        base_byte_range: 2..4,
        anchor_range: None,
        token_detail: Some(Arc::new(TokenDetail {
            buffer_spans: Vec::new(),
            base_spans: Vec::new(),
            tree: true,
        })),
        unstaged_lines: std::iter::once(1..2).collect(),
        marked_rows: std::iter::once(1..2).collect(),
        relocated_rows: Vec::new(),
    };
    let unreached = DiffHunk {
        buffer_start_line: 2,
        buffer_line_range: 2..3,
        base_byte_range: 4..6,
        token_detail: None,
        unstaged_lines: std::iter::once(2..3).collect(),
        marked_rows: Vec::new(),
        relocated_rows: Vec::new(),
        ..reached.clone()
    };
    let buffer_id = app::focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .buffer_id;
    h.stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer")
        .write()
        .expect("poisoned")
        .diff_map = Some(DiffMap::from_hunks(
        [reached, unreached],
        Some(Arc::new("a\nb\nc\n".to_string())),
    ));

    let theme = h.stoat.theme.clone();
    let fallback = theme.get(scope::UI_TEXT);
    let rich = resolve_rich_gutter(&theme, fallback)
        .expect("the shipped theme resolves the rich gutter colors");
    let gutter = PageGutter::new(
        true,
        Arc::new(RowSeverity::default()),
        theme.clone(),
        Some(rich),
        None,
    );
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let decorations = render_page_decorations(
        &editor.display_map.snapshot(),
        3,
        0,
        12,
        4,
        &gutter,
        false,
        fallback,
        0.0,
        DiffDials::shipped(),
        None,
    );

    let color = |scope: &str| color_to_rgb(theme.get(scope).fg.expect("the theme sets it"));
    let bar = |x, y, color| {
        let command = encode_bar(&BarCommand {
            x,
            y,
            width: 6,
            height: 16,
            color,
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        });
        decorations
            .windows(command.len())
            .any(|window| window == command.as_slice())
    };
    let (modified, unstaged) = (color(scope::DIFF_MODIFIED), color(scope::DIFF_UNSTAGED));
    assert_eq!(
        [
            bar(0, 16, modified),
            bar(7, 16, unstaged),
            bar(0, 32, modified),
            bar(7, 32, unstaged),
        ],
        [true; 4],
        "both lanes on rows 1 and 2, the hunk bar at full color on both",
    );
}

/// A plain editor's page fills the rows of its cursor line with one bar
/// across the page, ahead of the gutter's own bars, and a page with no
/// cursor line draws no such bar.
#[test]
fn a_page_draws_its_cursor_line_as_one_bar() {
    let fill = [0x1b, 0x1e, 0x24];
    let bars = |cursor_line| -> Vec<_> {
        wrapped_line_page(
            b"a\nabcdefghij\nc\n",
            GutterNumbering::Line,
            (0, 4),
            cursor_line,
        )
        .into_iter()
        .filter_map(|command| match command {
            Command::Bar(bar) => Some((bar.x, bar.y, bar.width, bar.height, bar.color)),
            _ => None,
        })
        .collect()
    };
    assert_eq!(
        bars(Some((CursorLine { line: 2, row: None }, fill))),
        [vec![(0, 16, 12 * 16, 32, fill)], bars(None)].concat(),
        "the fill spans the page over line 2's two rows, ahead of the gutter's own bars",
    );
}

/// A page's bars fill the cells of its cursor line that the live grid fills,
/// in a whole fill and in a decorations-only batch. A cell with a background
/// of its own keeps it.
///
/// The tested, edited, broken, and marked words carry a background each. So do
/// the hint `: i32`, and in cells the fold's `...`, the preview `7`, and the
/// chip of the line's note.
#[test]
fn a_page_fills_the_cells_of_its_cursor_line_that_the_live_grid_fills() {
    let expected = [
        "      8",
        "fffffftestedfeditedfffff",
        "ffffffffffbrokenffffffff",
        "ffffffffffffffff: i32fff",
        "ffffffffffmarkedf...f7ff",
        "ffffffffffffffffffffffff",
        "ffffffffffffffffff chip",
        "      end",
    ];
    assert_eq!(filled_line_rows("", 0.0, None), [expected; 3]);
}

/// Under a theme that gives a background to the text and to an error, the
/// cursor line's fill takes the text's cells alone, on a faded page as on the
/// live grid. Fold chips and notes that draw in px leave their cells to the
/// fill.
#[test]
fn a_page_fills_the_text_s_own_background_as_the_live_grid_does() {
    let metrics = RowMetrics {
        cell: [9, 18],
        scale: 1.0,
    };
    let expected = [
        "      8",
        "      testedfeditedf",
        "      ffffbrokenf",
        "      ffffffffff: i32f",
        "      ffffmarkedfffff7f",
        "      ffffffffshownff",
        "      fffffff",
        "      end",
    ];
    let styles = "ui.text.bg = \"#203040\"; ui.diagnostic.error.bg = \"#400000\";";
    assert_eq!(filled_line_rows(styles, 0.5, Some(metrics)), [expected; 3]);
}

/// The rows of a page whose cursor line holds cells of every kind that has a
/// background of its own, as the live grid, the page's whole fill, and its
/// decorations-only batch fill the line.
///
/// An `f` stands for a filled cell, and every other cell reads its symbol. The
/// line starts on the page's second row. `styles` joins the shipped theme, and
/// the page fades by `dim` and draws its fold chips and notes at `metrics`.
fn filled_line_rows(styles: &str, dim: f32, metrics: Option<RowMetrics>) -> [Vec<String>; 3] {
    let above = "0\n1\n2\n3\n4\n5\n6\n7\n8\n";
    let line = "tested edited broken hinted marked folded written and shown, too\n";
    let text = format!("{above}{line}end\n");
    let mut h = showing("/page-fill", &text);
    let theme = themed(styles);
    let fallback = theme.get(scope::UI_TEXT);
    let word = |word: &str| {
        let start = text.find(word).expect("a word of the line");
        start..start + word.len()
    };
    let column = |text: &str| (word(text).start - above.len()) as u32;

    let path = PathBuf::from("/page-fill/doc.txt");
    let shown = column("shown");
    let error = diagnostic(DiagnosticSeverity::ERROR, (9, shown), (9, shown + 5));
    h.seed_diagnostics(&path, vec![error]);
    let set = h.stoat.diagnostics.clone();
    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("focused editor");

    let (marks, layer, marked, hint) = {
        let buffer = editor.display_map.buffer_snapshot();
        let at = |text: &str| {
            let Range { start, end } = word(text);
            buffer.anchor_at(start, stoat_text::Bias::Right)
                ..buffer.anchor_at(end, stoat_text::Bias::Left)
        };
        let marks = LineMarks {
            grounds: vec![(at("broken"), NoteKind::Error)],
            ..LineMarks::default()
        };
        let note = LineNote {
            at: at("tested").start,
            kind: NoteKind::Edit,
            text: "note".to_string(),
            chip: Some("chip".to_string()),
        };
        let layer = MarkLayer {
            notes: vec![note],
            grounds: vec![
                (at("tested"), NoteKind::Tested),
                (at("edited"), NoteKind::Edit),
            ],
            ..MarkLayer::default()
        };
        (Arc::new(marks), Arc::new(layer), at("marked"), at("hinted"))
    };
    editor.marks = Some(Arc::clone(&marks));
    editor.view_marks = Some(Arc::clone(&layer));
    editor.display_map.highlight_text(
        HighlightKey::layer(HighlightLayer::DocumentHighlightRead),
        vec![marked],
        HighlightStyle {
            background: Some(Color::Rgb(1, 2, 3)),
            ..HighlightStyle::default()
        },
    );
    let seven = PreviewText::new([("7", PreviewPart::Number)]);
    editor.set_value_previews(vec![(word("written"), seven)]);
    let folded = column("folded");
    editor.display_map.fold(vec![
        stoat_text::Point::new(9, folded)..stoat_text::Point::new(9, folded + 6),
    ]);
    editor.display_map.splice_inlays(
        Vec::new(),
        vec![(hint.end, ": i32".to_string(), InlayKind::Hint)],
    );

    let area = Rect::new(0, 0, 24, 8);
    let mut live = smooth_scroll::page_buffer(area, &theme);
    let mut scene = ApcScene::new();
    scene.set_live(true);
    scene.set_nudge_protocol(true);
    scene.set_pixel_rows(metrics.map(|metrics| (metrics.cell, metrics.scale)));
    place_cursor(editor, 9, 0);
    editor.scroll_row = 8;
    render_editor_with_overlay(
        editor,
        area,
        fallback,
        &theme,
        &stoat::render::editor::resolve_chrome(&theme),
        &mut live,
        true,
        false,
        LineNumbers::Absolute,
        false,
        None,
        None,
        Some((&path, &set)),
        Some(&mut scene),
        true,
        None,
        dim,
        DiffDials::shipped(),
        WrapMode::EditorWidth,
        80,
        0,
        &[],
        false,
        None,
        None,
        true,
    );

    let fill = [0x1b, 0x1e, 0x24];
    let rich = resolve_rich_gutter(&theme, fallback)
        .expect("the shipped theme resolves the rich gutter colors");
    let faded = theme_colors::dim_rgb(fill, rich.bg, dim);
    let severities = editor
        .gutter_severity_cache
        .as_ref()
        .expect("the live paint resolves the diagnostics");
    let cursor = CursorLine {
        line: 10,
        row: None,
    };
    let gutter = PageGutter::new(
        true,
        Arc::new(RowSeverity::default()),
        theme,
        Some(rich),
        None,
    )
    .cursor_line(Some((cursor, fill)))
    .pixel_rows(metrics)
    .diagnostics(PageDiagnostics {
        spans: severities.spans.clone(),
        ..Default::default()
    })
    .marks(Some(marks))
    .layers(vec![layer]);
    let snapshot = editor.display_map.snapshot();
    let whole = smooth_scroll::render_page_from_snapshot(
        &snapshot,
        8,
        fallback,
        area.width,
        area.height,
        &gutter,
        false,
        dim,
        DiffDials::shipped(),
        page_endpoints(&snapshot, 8, area.height),
        None,
        None,
    );
    let batch = smooth_scroll::render_page_decorations(
        &snapshot,
        3,
        1,
        area.width,
        area.height,
        &gutter,
        false,
        fallback,
        dim,
        DiffDials::shipped(),
        None,
    );

    let rows = |filled: &dyn Fn(u16, u16) -> bool| -> Vec<String> {
        let cell = |x, y| match filled(x, y) {
            true => "f",
            false => live[(x, y)].symbol(),
        };
        (0..area.height)
            .map(|y| (0..area.width).map(|x| cell(x, y)).collect::<String>())
            .map(|row| row.trim_end().to_string())
            .collect()
    };
    let barred = |bytes: &[u8]| {
        let bars: Vec<BarCommand> = decode_stream(bytes)
            .into_iter()
            .filter_map(|command| match command {
                Command::Bar(bar) if (bar.color, bar.height % 16) == (faded, 0) => Some(bar),
                _ => None,
            })
            .collect();
        rows(&|x, y| {
            let (x, y) = (x as i16 * 16, y as i16 * 16);
            bars.iter().any(|bar| {
                (bar.x..bar.x + bar.width as i16).contains(&x)
                    && (bar.y..bar.y + bar.height as i16).contains(&y)
            })
        })
    };

    [
        rows(&|x, y| live[(x, y)].bg == Color::from(fill)),
        barred(&whole),
        barred(&batch),
    ]
}

/// The shipped theme with `styles` over it.
fn themed(styles: &str) -> Arc<Theme> {
    let shipped = stoat::app::DEFAULT_KEYMAP;
    let source = format!("{shipped}\ntheme filled inherits ermine_night {{ {styles} }}");
    let (config, _) = stoat_config::parse(&source);
    Arc::new(Theme::from_config(&config.expect("the theme parses"), "filled").expect("it loads"))
}

/// A decorations-only batch closes with the line notes and then the hidden-run
/// rows, as a whole fill does, so a refill that keeps a page's cells keeps
/// them.
#[test]
fn a_decorations_batch_carries_the_notes_and_hidden_runs_a_whole_fill_lays() {
    let (drawn, closes) = noted_page();
    let texts = drawn.iter().filter_map(|command| match command {
        Command::Bar(bar) if bar.hatch.is_some() => Some((bar.y / 16, "hatch")),
        Command::TextRun(run) => Some((run.row / 16, run.text.as_str())),
        _ => None,
    });
    assert_eq!(
        (texts.collect::<Vec<_>>(), closes),
        (vec![(0, "note"), (2, "hatch"), (2, "tail")], true)
    );
}

/// Under `line:column` numbering the fill takes the cursor's display row
/// alone, and a note on another row of the line holds back the diagnostic
/// message there. A decorations-only batch fills the cells where the message
/// would stand, as the whole fill does.
#[test]
fn a_decorations_batch_fills_the_cells_of_a_message_that_a_note_holds_back() {
    let (drawn, closes) = noted_page();
    let filled = drawn.iter().filter_map(|command| match command {
        Command::Bar(bar) if bar.hatch.is_none() => Some((bar.x / 16, bar.y / 16, bar.width / 16)),
        _ => None,
    });
    assert_eq!(
        (filled.collect::<Vec<_>>(), closes),
        (vec![(2, 1, 10)], true)
    );
}

/// [`batch_tail`] of a page over the line `to do`, which a layout breaks before
/// `do`, and over the row that stands for the hidden line below it.
///
/// The map numbers by `line:column`, and the page draws no number. The line's
/// note stands on the row of `to`, and the cursor on `do`, which an error
/// covers.
fn noted_page() -> (Vec<Command>, bool) {
    let mut h = showing("/noted", "to do\nhidden\n");
    h.show_line_ranges(&[(0..1, None)], Some("tail"));
    let map = &mut stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .display_map;
    map.set_gutter_numbering(GutterNumbering::LineColumn);
    let [to, before_do] = {
        let buffer = map.buffer_snapshot();
        [0, 3].map(|offset| buffer.anchor_at(offset, stoat_text::Bias::Right))
    };
    map.splice_inlays(
        Vec::new(),
        vec![(before_do, "\n".to_string(), InlayKind::Layout)],
    );

    let theme = themed("ui.diagnostic.error.bg = \"#400000\";");
    let rich = resolve_rich_gutter(&theme, theme.get(scope::UI_TEXT));
    let cursor = CursorLine {
        line: 1,
        row: Some(1),
    };
    let error = ResolvedDiag {
        start: 3,
        end: 5,
        severity: DiagnosticSeverity::ERROR,
        unnecessary: false,
        start_line: 0,
        end_line: 0,
        index: 0,
    };
    let note = LineNote {
        at: to,
        kind: NoteKind::Edit,
        text: "note".to_string(),
        chip: None,
    };
    let gutter = PageGutter::new(false, Arc::new(RowSeverity::default()), theme, rich, None)
        .cursor_line(Some((cursor, [0x1b, 0x1e, 0x24])))
        .pixel_rows(Some(RowMetrics {
            cell: [9, 18],
            scale: 1.0,
        }))
        .diagnostics(PageDiagnostics {
            spans: Arc::new([error]),
            messages: Arc::new(["bad".into()]),
            eol: Some(EolCursor {
                line: 0,
                readout: None,
                suppress: None,
            }),
            ..Default::default()
        })
        .layers(vec![Arc::new(MarkLayer {
            notes: vec![note],
            ..MarkLayer::default()
        })]);

    batch_tail(&map.snapshot(), (0, 3), &gutter, 0.0, usize::MAX)
}

/// Under `line:column` numbering a page fills the cursor's display row alone,
/// with its bar and with the box behind that row's label, where the cursor's
/// line wraps over the page's other row too.
#[test]
fn a_page_fills_the_cursor_row_alone_under_line_column_numbering() {
    let fill = [0x1b, 0x1e, 0x24];
    let cursor = CursorLine {
        line: 2,
        row: Some(2),
    };
    let page = wrapped_line_page(
        b"a\nabcdefghijklmnop\nc\n",
        GutterNumbering::LineColumn,
        (1, 2),
        Some((cursor, fill)),
    );

    let bars: Vec<_> = page
        .iter()
        .filter_map(|command| match command {
            Command::Bar(bar) if bar.color == fill => Some((bar.y, bar.height)),
            _ => None,
        })
        .collect();
    let runs: Vec<_> = page
        .iter()
        .filter_map(|command| match command {
            Command::TextRun(run) => Some((run.row, run.text.as_str(), run.bg == Some(fill))),
            _ => None,
        })
        .collect();
    assert_eq!(
        (bars, runs),
        (
            vec![(0, 16)],
            vec![
                (0, "2", true),
                (0, ":9", true),
                (16, "2", false),
                (16, ":13", false),
            ],
        ),
        "one bar over the page's first row, and only that row's label boxed in the fill",
    );
}

/// The commands that page `index` of `text` draws, `height` rows tall and 12
/// cells wide, wrapped at 8 under `numbering` and filling `cursor_line`.
fn wrapped_line_page(
    text: &[u8],
    numbering: GutterNumbering,
    (index, height): (u64, u16),
    cursor_line: Option<(CursorLine, [u8; 3])>,
) -> Vec<Command> {
    use stoat::{action_handlers::dispatch, app::focused_editor_mut};

    let mut h = TestHarness::default();
    let root = PathBuf::from("/page-cursor-line");
    let path = root.join("doc.txt");
    h.fake_fs().insert_file(&path, text);
    h.stoat.active_workspace_mut().git_root = root;
    dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let theme = h.stoat.theme.clone();
    let fallback = theme.get(scope::UI_TEXT);
    let rich = resolve_rich_gutter(&theme, fallback)
        .expect("the shipped theme resolves the rich gutter colors");
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.display_map.set_wrap_width(Some(8));
    editor.display_map.set_gutter_numbering(numbering);

    let gutter = PageGutter::new(
        true,
        Arc::new(RowSeverity::default()),
        theme,
        Some(rich),
        None,
    )
    .cursor_line(cursor_line);
    decode_stream(&smooth_scroll::render_page_decorations(
        &editor.display_map.snapshot(),
        3,
        index,
        12,
        height,
        &gutter,
        false,
        fallback,
        0.0,
        DiffDials::shipped(),
        None,
    ))
}

/// A pooled page marks an error with its icon for a terminal that stores
/// page icons. For a terminal that drops them, it marks the error with the
/// hint's dot run.
#[test]
fn a_pooled_page_marks_a_diagnostic_with_an_icon_or_a_dot() {
    use lsp_types::DiagnosticSeverity;
    use std::path::PathBuf;
    use stoat::{
        action_handlers::dispatch, app, diagnostic_spans::RowSeverity,
        render::editor::resolve_rich_gutter, smooth_scroll::render_page_decorations, theme::scope,
    };
    use stoat_action::OpenFile;
    use stoatty_protocol::command::decode_stream;

    let mut h = TestHarness::default();
    let root = PathBuf::from("/pooled-dot");
    let path = root.join("doc.txt");
    h.fake_fs().insert_file(&path, b"a\nb\n");
    h.stoat.active_workspace_mut().git_root = root;
    dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    let theme = h.stoat.theme.clone();
    let fallback = theme.get(scope::UI_TEXT);
    let rich = resolve_rich_gutter(&theme, fallback)
        .expect("the shipped theme resolves the rich gutter colors");
    let gutter = PageGutter::new(
        true,
        Arc::new(RowSeverity::for_rows([(0, DiagnosticSeverity::ERROR)])),
        theme.clone(),
        Some(rich),
        None,
    );
    let snapshot = app::focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .display_map
        .snapshot();
    let marks = |gutter: &PageGutter| {
        let decorations = render_page_decorations(
            &snapshot,
            3,
            0,
            12,
            4,
            gutter,
            false,
            fallback,
            0.0,
            DiffDials::shipped(),
            None,
        );
        let commands = decode_stream(&decorations);
        let dots = commands
            .iter()
            .filter(|command| matches!(command, Command::TextRun(run) if run.text == "\u{b7}"))
            .count();
        let icons = commands
            .iter()
            .filter(|command| matches!(command, Command::Icon(_)))
            .count();
        (dots, icons)
    };

    assert_eq!(
        [marks(&gutter.clone().page_icons(true)), marks(&gutter)],
        [(0, 1), (1, 0)],
        "an icon where the terminal stores it, and a dot where it drops it",
    );
}

/// A page of a picker's file preview numbers its lines as the live preview
/// does, so a glide shows no shift as the pool composites over the pane.
///
/// The three lines fill the first page and end on the first row of the page
/// at row 2, and the page past the end draws no number. Under a dead scene
/// the digits go into the column's cells, right-aligned before one blank
/// cell. A page at Preview Scale draws the numbers and the rule that a live
/// paint of the scaled column draws.
#[test]
fn a_preview_page_numbers_its_lines_as_the_live_preview_does() {
    use ratatui::layout::Rect;
    use std::path::PathBuf;
    use stoat::{
        diagnostic_spans::RowSeverity,
        render::{
            editor::resolve_chrome,
            picker::{NumberColumn, paint_preview_numbers, render_picker_preview},
            serialize_buffer,
        },
        smooth_scroll::{page_buffer, render_page_from_snapshot},
        test_harness::TestHarness,
        theme::scope,
        workspace::Workspace,
    };
    use stoat_widgets::ApcScene;
    use stoatty_protocol::command::decode_stream;

    let mut h = TestHarness::with_size(120, 30);
    let root = PathBuf::from("/preview-numbers");
    h.fake_fs()
        .insert_file(root.join("a.txt"), b"alpha\nbeta\ngamma");
    h.stoat.active_workspace_mut().git_root = root;
    h.type_keys("space p");
    h.settle();

    let theme = h.stoat.theme.clone();
    let fallback = theme.get(scope::UI_TEXT);
    let chrome = resolve_chrome(&theme);
    let gutter = PageGutter::new(
        false,
        Arc::new(RowSeverity::default()),
        theme.clone(),
        None,
        None,
    )
    .number_column(NumberColumn::Grid);
    let area = Rect::new(0, 0, 16, 2);
    let mut finder = h.stoat.file_finder.take().expect("the finder is open");
    let editor_id = finder.active_core_ref().preview.editor;
    let preview = &mut finder.active_core().preview;
    let ws = h.stoat.active_workspace_mut();

    let mut paint = |ws: &mut Workspace, top_row: u32, live: bool| {
        if let Some(editor) = ws.editors.get_mut(editor_id) {
            editor.scroll_row = top_row;
        }
        let mut buf = page_buffer(area, &theme);
        let mut scene = ApcScene::new();
        scene.set_live(live);
        render_picker_preview(preview, area, &theme, &chrome, ws, &mut buf, &mut scene);
        (buf, scene)
    };
    let numbers = |bytes: &[u8]| {
        decode_stream(bytes)
            .into_iter()
            .filter_map(|command| match command {
                Command::TextRun(run) => Some(run.text),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" ")
    };

    for (top_row, shown) in [(0, "1 2"), (2, "3"), (7, "")] {
        let (live, mut scene) = paint(ws, top_row, true);
        let mut expected = serialize_buffer(&live);
        expected.extend_from_slice(scene.buffer());

        let snapshot = ws
            .editors
            .get_mut(editor_id)
            .expect("the preview's editor")
            .display_map
            .snapshot();
        let page = render_page_from_snapshot(
            &snapshot,
            top_row,
            fallback,
            area.width,
            area.height,
            &gutter,
            false,
            0.0,
            DiffDials::shipped(),
            page_endpoints(&snapshot, top_row, area.height),
            None,
            None,
        );

        assert_eq!(
            (numbers(&page), page == expected),
            (shown.to_owned(), true),
            "the page at row {top_row} numbers its lines and paints as the live preview",
        );
    }

    let (dead, _) = paint(ws, 0, false);
    let first_row: String = (0..area.width).map(|x| dead[(x, 0)].symbol()).collect();
    assert_eq!(
        first_row.trim_end(),
        "   1 alpha",
        "the first row under a dead scene"
    );

    let snapshot = ws
        .editors
        .get_mut(editor_id)
        .expect("the preview's editor")
        .display_map
        .snapshot();
    let scaled = render_page_from_snapshot(
        &snapshot,
        0,
        fallback,
        area.width,
        area.height,
        &gutter.clone().number_column(NumberColumn::Scaled),
        false,
        0.0,
        DiffDials::shipped(),
        page_endpoints(&snapshot, 0, area.height),
        None,
        None,
    );
    let mut live = ApcScene::new();
    let mut cells = page_buffer(area, &theme);
    paint_preview_numbers(
        &snapshot, 0, area, &theme, &mut cells, &mut live, true, None,
    );
    let live = live.buffer().clone();
    let marks = |bytes: &[u8]| {
        decode_stream(bytes)
            .into_iter()
            .filter(|command| matches!(command, Command::TextRun(_) | Command::Bar(_)))
            .collect::<Vec<_>>()
    };
    let page_marks = marks(&scaled);
    assert_eq!(
        (
            page_marks
                .iter()
                .filter(|command| matches!(command, Command::Bar(_)))
                .count(),
            page_marks
        ),
        (1, marks(&live)),
        "a scaled page rules its numbers off where the live scaled column does",
    );
}

/// A page of a preview synced to a line marks that line's row as the live
/// preview marks it, cell for cell and component for component.
///
/// Line 1 of three, synced a third of the way down a 3-row pane, stays on
/// row 1. A page at Preview Scale draws the mark's bar 6 sixteenths wide,
/// the board's 2 px at the scaled cell, after the column's rule. A line
/// past the file's end marks no row.
#[test]
fn a_page_marks_the_target_row_as_the_live_paint_does() {
    use ratatui::layout::Rect;
    use std::path::PathBuf;
    use stoat::{
        diagnostic_spans::RowSeverity,
        picker::PreviewSource,
        render::{
            editor::resolve_chrome,
            picker::{NumberColumn, render_picker_preview},
            serialize_buffer,
        },
        smooth_scroll::{page_buffer, render_page_from_snapshot},
        test_harness::TestHarness,
        theme::scope,
    };
    use stoat_widgets::ApcScene;
    use stoatty_protocol::command::decode_stream;

    let mut h = TestHarness::with_size(120, 30);
    let root = PathBuf::from("/preview-mark");
    let file = root.join("a.txt");
    h.fake_fs().insert_file(file.clone(), b"alpha\nbeta\ngamma");
    h.stoat.active_workspace_mut().git_root = root;
    h.type_keys("space p");
    h.settle();

    let theme = h.stoat.theme.clone();
    let fallback = theme.get(scope::UI_TEXT);
    let chrome = resolve_chrome(&theme);
    let area = Rect::new(0, 0, 16, 3);
    let mut finder = h.stoat.file_finder.take().expect("the finder is open");
    let preview = &mut finder.active_core().preview;
    let index = h.stoat.active_workspace;
    let ws = &mut h.stoat.workspaces[index];
    let (fs, languages) = (&*h.stoat.fs_host, &h.stoat.language_registry);
    let source = PreviewSource::File(file);
    preview.sync_at_line(ws, fs, languages, source, 1, usize::from(area.height));

    let mut live = page_buffer(area, &theme);
    let mut scene = ApcScene::new();
    render_picker_preview(preview, area, &theme, &chrome, ws, &mut live, &mut scene);
    let mut expected = serialize_buffer(&live);
    expected.extend_from_slice(scene.buffer());

    let snapshot = ws
        .editors
        .get_mut(preview.editor)
        .expect("the preview's editor")
        .display_map
        .snapshot();
    let gutter = PageGutter::new(
        false,
        Arc::new(RowSeverity::default()),
        theme.clone(),
        None,
        None,
    );
    let page = |column: NumberColumn, target_line: Option<u32>| {
        render_page_from_snapshot(
            &snapshot,
            0,
            fallback,
            area.width,
            area.height,
            &gutter
                .clone()
                .number_column(column)
                .target_line(target_line),
            false,
            0.0,
            DiffDials::shipped(),
            page_endpoints(&snapshot, 0, area.height),
            None,
            None,
        )
    };
    let bars = |bytes: &[u8]| {
        decode_stream(bytes)
            .into_iter()
            .filter_map(|command| match command {
                Command::Bar(bar) => Some((bar.x, bar.y, bar.width, bar.height)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };

    let grid = page(NumberColumn::Grid, preview.target_line);
    assert_eq!(
        (bars(&grid), grid == expected),
        (vec![(0, 16, 4, 16)], true),
        "the grid page marks row 1 as the live preview does",
    );
    assert_eq!(
        bars(&page(NumberColumn::Scaled, preview.target_line)),
        vec![(77, 0, 3, 48), (0, 16, 6, 16)],
        "a scaled page rules its numbers off, then marks row 1 with the wider bar",
    );
    assert_eq!(
        bars(&page(NumberColumn::Grid, Some(9))),
        vec![],
        "a line past the file's end marks no row",
    );
}

/// A harness showing `alpha bravo` over `charlie` from a file under `root`.
fn alpha_bravo(root: &str) -> TestHarness {
    showing(root, "alpha bravo\ncharlie\n")
}

/// A harness showing `text` from a file under `root`.
fn showing(root: &str, text: &str) -> TestHarness {
    let mut h = TestHarness::default();
    let root = PathBuf::from(root);
    let path = root.join("doc.txt");
    h.fake_fs().insert_file(&path, text.as_bytes());
    h.stoat.active_workspace_mut().git_root = root;
    stoat::action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    h
}

/// A page gutter that numbers its lines in `h`'s theme, with no marks.
fn plain_page_gutter(h: &TestHarness) -> PageGutter {
    PageGutter::new(
        true,
        Arc::new(RowSeverity::default()),
        h.stoat.theme.clone(),
        None,
        None,
    )
}

/// The focused editor's first two rows `width` cells wide, painted by the
/// live grid, and as a pooled page with `gutter`, serialized.
fn live_and_page(h: &mut TestHarness, gutter: &PageGutter, width: u16) -> (Buffer, Vec<u8>) {
    let theme = h.stoat.theme.clone();
    let fallback = theme.get(scope::UI_TEXT);
    let chrome = stoat::render::editor::resolve_chrome(&theme);
    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("focused editor");

    let area = Rect::new(0, 0, width, 2);
    let mut live = smooth_scroll::page_buffer(area, &theme);
    render_editor_with_overlay(
        editor,
        area,
        fallback,
        &theme,
        &chrome,
        &mut live,
        false,
        false,
        LineNumbers::Absolute,
        false,
        None,
        None,
        None,
        None,
        true,
        None,
        0.0,
        DiffDials::shipped(),
        WrapMode::None,
        80,
        0,
        &[],
        false,
        None,
        None,
        false,
    );

    let snapshot = editor.display_map.snapshot();
    let page = smooth_scroll::render_page_from_snapshot(
        &snapshot,
        0,
        fallback,
        width,
        2,
        gutter,
        false,
        0.0,
        DiffDials::shipped(),
        page_endpoints(&snapshot, 0, 2),
        None,
        None,
    );
    (live, page)
}

/// The symbols of the cells of row `y` of `buf` that stand on `ground`.
fn grounded(buf: &Buffer, y: u16, ground: Color) -> String {
    (0..buf.area.width)
        .filter(|&x| buf[(x, y)].bg == ground)
        .map(|x| buf[(x, y)].symbol())
        .collect()
}
