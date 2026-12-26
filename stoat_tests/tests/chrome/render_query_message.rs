//! What a hosted query's head says is wrong with the query, as the JsonQueryErrors board
//! draws it. A block between the chip row and the file's text gives the reason, and the
//! token it is about takes a mark in the query itself.

use crate::{
    render_data_text::{
        DIAGNOSTIC_ERROR, ERROR_GROUND, FIX_BOX, FIX_LABEL, HeadBar, MANY_INKS, RAW_CORNER,
        SURFACE, UNNAMED, WHOLE_END, advance, bars_in, box_bars, edge_to_edge, ends_row,
        focused_area, focused_editor, head_bars, history_in_cells, host_query, hosted_in_cells,
        hosted_in_pixels, hosted_in_pixels_of, in_pixels, inks, pane_rows, placed, row_words,
    },
    render_table::themed,
};
use ratatui::{
    buffer::Cell,
    style::{Color, Modifier},
};
use stoat::{
    EventLoop,
    app::DEFAULT_KEYMAP,
    render::TypeScale,
    table::{self, TABLE_RUN_DEBOUNCE},
    test_fixture::{render_job_list::M1, table::ORDERS_JSON},
    test_harness::TestHarness,
    theme::{FULL_CELL_SCALE, PanelRole, TypeRole},
    theme_colors::dim_rgb,
};
use stoatty_protocol::command::Command;

/// ermine_night's `ui.text.dim`, the JsonQueryErrors board's `#a3a9b5`, which the words
/// of the block draw in, and its `ui.text`.
const TEXT_DIM: [u8; 3] = [0xa3, 0xa9, 0xb5];
const TEXT: [u8; 3] = [0xdf, 0xe2, 0xe8];

/// A query that assigns where it should compare, which does not parse and which one edit
/// repairs.
const ASSIGNS: &str = "filter status = \"paid\"";

/// The words of the block under [`ASSIGNS`], in the board's colors under ermine_night, and
/// the label of the chip after them.
const ASSIGNS_WORDS: [(&str, [u8; 3]); 2] = [
    ("\u{25cf} parse", DIAGNOSTIC_ERROR),
    (
        " 1:15 \u{b7} = only assigns inside { }; compare with ==",
        TEXT_DIM,
    ),
];
const ASSIGNS_FIX: &str = "Space T a use ==";

/// A query that does not parse reads why in a 32 px block under its chip row, as the
/// JsonQueryErrors board draws it. The line stands 6 px into the block and 40 px into the
/// head, with the refusal's place after its red opening. The fix chip stands two chars past
/// the words, in a box 14 px tall that starts 2 px into the line.
///
/// The query box keeps no row for the refusal, so it closes where an accepted query's does,
/// and the head of a one-line query is 90 px tall in all.
#[test]
fn a_parse_refusal_reads_in_a_32_px_block_under_the_chip_row() {
    let h = hosted_in_pixels(ASSIGNS);
    let editor = focused_editor(&h);
    let radius = h.stoat.theme.panel(PanelRole::Island).corner_radius;
    let look = {
        let ws = h.stoat.active_workspace();
        let id = table::query_table_id(ws).expect("a hosted query");
        ws.tables[id].pixel_box.expect("a pixel head")
    };
    let (words, chip) = block(&h, &ASSIGNS_WORDS, ASSIGNS_FIX);

    assert_eq!(
        (
            row_words(&h, 60),
            bars_in(&h, 54..86),
            head_bars(&h),
            (editor.head_px, editor.head_rows, look.frame[3]),
        ),
        (words, vec![chip], box_bars(26, radius), (90, 5, 90)),
    );
}

/// A terminal that draws no pixel rows writes the block on a row of its own under the chip
/// row, four cells in, on the pane's own surface. The text follows it.
#[test]
fn a_cell_terminal_writes_the_parse_refusal_under_the_chip_row() {
    let h = hosted_in_cells(80, "filter (");
    let editor = focused_editor(&h);
    let width = focused_area(&h).width;

    assert_eq!(
        (
            pane_rows(&h, 4),
            (editor.head_px, editor.head_rows),
            cell_grounds(&h, 2),
        ),
        (
            vec![
                ends_row(width, "E 1  filter (", RAW_CORNER),
                ends_row(width, " filter  ( \u{d7}", WHOLE_END),
                "    \u{25cf} parse 1:9 \u{b7} expected an expression".to_string(),
                "  1\u{25be}  [   array \u{b7} 3 objects".to_string(),
            ],
            (0, 3),
            vec![(SURFACE, usize::from(width))],
        ),
    );
}

/// A fix chip follows the words by two cells in a cell terminal, its label between two
/// blanks on the chip's own ground.
#[test]
fn a_cell_terminal_writes_the_fix_as_a_chip() {
    let h = hosted_in_cells(100, ASSIGNS);
    let words: String = ASSIGNS_WORDS.iter().map(|(text, _)| *text).collect();
    let line = format!("{words}   {ASSIGNS_FIX}");
    let before = 4 + words.chars().count() + 2;
    let after = usize::from(focused_area(&h).width) - before - 18;
    let inked: Vec<_> = ASSIGNS_WORDS
        .into_iter()
        .chain([(ASSIGNS_FIX, FIX_LABEL)])
        .flat_map(|(text, [r, g, b])| {
            let glyphs = text.chars().filter(|&glyph| glyph != ' ');
            glyphs.map(move |glyph| (glyph, Color::Rgb(r, g, b)))
        })
        .collect();

    assert_eq!(
        (
            pane_rows(&h, 3).swap_remove(2),
            inks(&h, &line),
            cell_grounds(&h, 2),
        ),
        (
            format!("    {line}"),
            inked,
            vec![(SURFACE, before), (FIX_BOX, 18), (SURFACE, after)],
        ),
    );
}

/// The words of a block give way to its chip, cut with U+2026. A pane with no room for the
/// chip alone leaves it out, and the words take the whole line.
///
/// The chip's box is 154 px and stands 18 px past the words, which start 40 px in and end
/// 10 px short of the head's right side. In cells the chip takes 18 cells and stands two past
/// the words, which start four cells in and end one short.
#[test]
fn a_narrow_block_cuts_its_words_before_its_chip() {
    let px = |width| {
        let h = hosted_in_pixels_of(width, ASSIGNS);
        let words = row_words(&h, 60).into_iter().map(|(_, text, _)| text);
        (
            focused_area(&h).width,
            words.collect::<Vec<_>>(),
            bars_in(&h, 54..86).len(),
        )
    };
    let cells = |width| {
        let h = hosted_in_cells(width, ASSIGNS);
        (focused_area(&h).width, pane_rows(&h, 3).swap_remove(2))
    };

    let runs = |texts: &[&str]| texts.iter().map(|text| text.to_string()).collect();
    assert_eq!(
        [px(40), px(26)],
        [
            (
                38,
                runs(&["\u{25cf} parse", " 1:15\u{2026}", ASSIGNS_FIX]),
                1
            ),
            (24, runs(&["\u{25cf} parse", " 1:15 \u{b7} = \u{2026}"]), 0),
        ],
    );
    assert_eq!(
        [cells(40), cells(24)],
        [
            (
                40,
                format!("    \u{25cf} parse 1:15 \u{b7}\u{2026}   {ASSIGNS_FIX}")
            ),
            (24, "    \u{25cf} parse 1:15 \u{b7} = o\u{2026}".to_string()),
        ],
    );
}

/// A pixel block draws in RGB, so a theme that gives the chip's box no such color has no
/// chip there, and words that it gives none draw in its text color.
#[test]
fn a_pixel_block_takes_only_rgb_colors() {
    let bare = "theme bare inherits ermine_night { \
                ui.data.fix.bg = \"reset\"; ui.text.dim.fg = \"reset\"; }";
    let mut h = {
        let h = in_pixels(120, "orders.json", ORDERS_JSON.as_bytes());
        themed(h, &format!("{DEFAULT_KEYMAP}\n{bare}"), "bare")
    };
    host_query(&mut h, ASSIGNS);

    let [opening, (reason, _)] = ASSIGNS_WORDS;
    assert_eq!(
        (row_words(&h, 60), bars_in(&h, 54..86)),
        (edge_to_edge(&h, 40, &[opening, (reason, TEXT)]), vec![]),
    );
}

/// The block of an unfocused pane fades toward the surface as the pane's colors do, its
/// chip included.
#[test]
fn an_unfocused_block_fades_with_its_pane() {
    let (h, above) = unfocused_in_pixels();
    let colors = row_words(&h, 60 - above)
        .into_iter()
        .map(|(_, _, color)| color);
    let grounds = bars_in(&h, 54 - above..86 - above)
        .into_iter()
        .map(|bar| bar.4);

    assert_eq!(
        colors.chain(grounds).collect::<Vec<_>>(),
        [DIAGNOSTIC_ERROR, TEXT_DIM, FIX_LABEL, FIX_BOX].map(faded),
    );
}

/// The refusal of a run stands while the run of a newer text is out, and with the place it
/// has in the text that was refused.
#[test]
fn a_block_keeps_its_place_while_the_next_run_is_out() {
    let mut h = hosted_in_cells(100, "take 3\nfilter (");
    let refused = pane_rows(&h, 4).swap_remove(3);
    h.hold_blocking();
    host_query(&mut h, "take 3\ntake 2");
    let running = pane_rows(&h, 4).swap_remove(3);
    h.run_held_blocking();
    h.settle();
    h.snapshot();

    let words = "    \u{25cf} parse 2:9 \u{b7} expected an expression";
    assert_eq!([refused, running], [words, words]);
    assert_eq!(
        focused_editor(&h).head_rows,
        3,
        "an accepted run should drop the block",
    );
}

/// The block stands until the next run answers, also over a query that was emptied since
/// and lists its file's history. A pane too short for both lists fewer queries, so the
/// head that says where the keys go still shows.
#[test]
fn a_short_pane_lists_fewer_queries_over_a_block() {
    let heads = [7, 6, 5].map(|rows| {
        let mut h = history_in_cells(rows);
        host_query(&mut h, "filter (");
        h.type_keys("% d");
        h.snapshot();
        let head = pane_rows(&h, focused_editor(&h).head_rows);
        let listed = head.iter().filter(|row| row.contains('\u{2191}')).count();
        (listed, head.last().cloned().unwrap_or_default())
    });

    let words = "    \u{25cf} parse 1:9 \u{b7} expected an expression";
    assert_eq!(heads, [3, 2, 1].map(|listed| (listed, words.to_string())));
}

/// A refusal that lands after the query's text moved past its run marks no text. One that
/// reads as the refusal before it but for its place repaints the block all the same, so the
/// frame shows what a fresh paint of the pane would.
#[test]
fn a_refusal_at_another_place_repaints_the_block() {
    let mut h = hosted_in_pixels("filter (");
    h.hold_blocking();
    host_query(&mut h, "take 3\nfilter (");
    h.type_keys("i");
    h.type_text("x");
    h.type_keys("Escape");
    let frame = |h: &mut TestHarness| (h.stoat.render(), h.stoat.surface.apc_scene.all_bytes());
    frame(&mut h);
    let steady = frame(&mut h);
    h.run_held_blocking();
    h.settle();
    let landed = frame(&mut h);
    h.stoat.surface.pane_cache.clear();
    let repainted = frame(&mut h);

    assert_ne!(steady.1, repainted.1, "the block should read another place");
    assert_eq!(landed, repainted, "the landed frame matches a fresh paint");
}

/// The token that a parse refusal is about stands on the error ground in its own ink, over a
/// wavy red line that is as wide as the token.
///
/// The line has a point every 1.5 px, in turn on a center 20.5 px down the pane, 1.5 px over
/// it, on it, and 1.5 px under it.
#[test]
fn the_token_of_a_parse_refusal_waves_on_the_error_ground() {
    let h = hosted_in_pixels(ASSIGNS);
    let col = text_col(14);
    let token = row_words(&h, 4).into_iter().find(|word| word.0 == col);
    let points = [
        [0, 18],
        [3, 17],
        [5, 18],
        [8, 20],
        [11, 18],
        [13, 17],
        [16, 18],
    ];

    assert_eq!(
        (grounds(&h), token, waves(&h)),
        (
            vec![(4, 18, col, 16, ERROR_GROUND, 0, 0)],
            Some((col, "=".to_string(), MANY_INKS[1])),
            vec![(
                points.map(|[x, y]| [col + x, y]).to_vec(),
                M1.cols(1),
                DIAGNOSTIC_ERROR
            )],
        ),
    );
}

/// A wave keeps the board's px on another cell and another display scale. A token that ends
/// between two points of the wave ends it at the height it has there.
#[test]
fn a_wave_ends_where_its_token_does() {
    let wave = |cell, scale| {
        let mut h = hosted_in_pixels(ASSIGNS);
        h.stoat.surface.cell_pixels = Some(cell);
        h.stoat.surface.display_scale = Some(scale);
        h.snapshot();
        let (mut points, ..) = waves(&h).swap_remove(0);
        let left = points[0][0];
        points.iter_mut().for_each(|point| point[0] -= left);
        points
    };
    let points = [
        [0, 16],
        [2, 15],
        [5, 16],
        [7, 18],
        [10, 16],
        [12, 15],
        [14, 16],
        [16, 17],
    ];

    assert_eq!([wave((10, 20), 1.0), wave((20, 40), 2.0)], [points, points]);
}

#[test]
fn only_the_first_problem_takes_the_ground() {
    let h = hosted_in_pixels("filter status = \"paid\"\nfilter total = 52");
    let starts: Vec<_> = waves(&h).iter().map(|(points, ..)| points[0]).collect();

    assert_eq!(
        (grounds(&h), starts),
        (
            vec![(4, 18, text_col(14), 16, ERROR_GROUND, 0, 0)],
            vec![[text_col(14), 18], [text_col(13), 34]],
        ),
    );
}

/// A query that parses and is refused for another reason draws the mark of a file's error, a
/// straight bar 1 px tall and 2 px over the foot of its line, on the query's own surface.
#[test]
fn a_refusal_of_a_query_that_parses_draws_no_wave() {
    let h = hosted_in_pixels(UNNAMED);
    let width = advance(6, FULL_CELL_SCALE) as u16;

    assert_eq!(
        (grounds(&h), waves(&h), bars_in(&h, 20..21)),
        (
            vec![],
            vec![],
            vec![(20, 1, text_col(7), width, DIAGNOSTIC_ERROR, 0, 0)],
        ),
    );
}

/// A cell terminal draws no wave, so the token keeps the red ink and the underline that a
/// file's error has there, on the error ground.
#[test]
fn a_cell_terminal_grounds_the_token() {
    let h = hosted_in_cells(80, ASSIGNS);
    let cell = token_cell(&h);

    assert_eq!(
        (
            cell.fg,
            cell.bg,
            cell.modifier.contains(Modifier::UNDERLINED),
            cell.underline_color,
        ),
        (rgb(DIAGNOSTIC_ERROR), rgb(ERROR_GROUND), true, Color::Reset),
    );
}

/// The caret and a selection show over the token's marks. A cell terminal paints both into
/// the token's cells, and a pixel head draws the caret as a block that covers its char.
#[test]
fn the_caret_and_a_selection_show_over_the_token() {
    let mut h = hosted_in_cells(80, ASSIGNS);
    let mut ground = |keys| {
        h.type_keys(keys);
        h.snapshot();
        Some(token_cell(&h).bg)
    };
    let grounds_of = [ground("space T q g h f ="), ground("v l")];
    let theme = &h.stoat.theme;

    assert_eq!(
        grounds_of,
        [theme.cursor_style().bg, theme.get("ui.selection.editor").bg],
    );

    let mut h = hosted_in_pixels(ASSIGNS);
    h.type_keys("space T q g h f =");
    h.snapshot();
    assert_eq!((grounds(&h), waves(&h)), (vec![], vec![]));
}

/// The marks of a token in an unfocused pane fade toward the surface as the pane's colors do.
#[test]
fn an_unfocused_token_fades_with_its_pane() {
    let (h, above) = unfocused_in_pixels();
    let ground = bars_in(&h, 4 - above..5 - above)
        .into_iter()
        .filter(|bar| bar.2 == text_col(14))
        .map(|bar| bar.4);
    let colors = ground.chain(waves(&h).into_iter().map(|wave| wave.2));

    assert_eq!(
        colors.collect::<Vec<_>>(),
        [ERROR_GROUND, DIAGNOSTIC_ERROR].map(faded),
    );
}

/// The marks follow their token through an edit, and stand until the next run answers. An
/// edit that repairs the query leaves the token in it, without a mark.
#[test]
fn the_marks_follow_their_token_until_the_next_run() {
    let mut h = hosted_in_pixels(ASSIGNS);
    let marks = |h: &TestHarness| {
        let starts = waves(h).into_iter().map(|(points, ..)| points[0][0]);
        (
            grounds(h).iter().map(|bar| bar.2).collect::<Vec<_>>(),
            starts.collect::<Vec<_>>(),
        )
    };
    h.type_keys("space T q g h i");
    h.type_text("  ");
    h.type_keys("Escape");
    h.snapshot();
    let typed = marks(&h);

    h.type_keys("f = a");
    h.type_text("=");
    h.type_keys("Escape Tab");
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.settle();
    h.snapshot();

    let col = text_col(16);
    assert_eq!(
        [typed, marks(&h)],
        [(vec![col], vec![col]), (vec![], vec![])],
    );
}

/// The words of a block from 40 px into the head at the Ui size, then the label of its chip
/// `fix`, as [`row_words`] reads them on the block's line, and the box of the chip as
/// [`bars_in`] reads it, where the block's line stands 60 px down.
fn block(
    h: &TestHarness,
    words: &[(&str, [u8; 3])],
    fix: &str,
) -> (Vec<(i16, String, [u8; 3])>, HeadBar) {
    let [ui, small] = [TypeRole::Ui, TypeRole::Small].map(|role| h.stoat.theme.type_scale(role));
    let chars: usize = words.iter().map(|(text, _)| text.chars().count()).sum();
    let left = M1.px_cols(40) as i16 + advance(chars + 2, ui);
    let width = advance(fix.chars().count(), small) as u16 + M1.cols(10);

    let label = (left + M1.cols(5) as i16, fix.to_string(), FIX_LABEL);
    let runs = edge_to_edge(h, 40, words).into_iter().chain([label]);
    (runs.collect(), (62, 14, left, width, FIX_BOX, 4, 0))
}

/// [`ASSIGNS`] hosted in a pixel pane that lost the focus to a split under it and fades by
/// half, with the px from its top down to the focused pane's.
fn unfocused_in_pixels() -> (TestHarness, i32) {
    let mut h = hosted_in_pixels(ASSIGNS);
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    let top = focused_area(&h).y;
    h.type_action("SplitDown()");
    h.snapshot();
    let above = i32::from(focused_area(&h).y - top) * 18;
    (h, above)
}

/// `color` as a pane that fades by half draws it.
fn faded(color: [u8; 3]) -> [u8; 3] {
    dim_rgb(color, SURFACE, 0.5)
}

/// The sixteenths from the pane's left to char `chars` of a hosted query's line, whose text
/// starts 30 px into the head.
fn text_col(chars: usize) -> i16 {
    53 + advance(chars, FULL_CELL_SCALE)
}

/// The bars of `h`'s query box in the error ground's color, as [`bars_in`] reads them.
fn grounds(h: &TestHarness) -> Vec<HeadBar> {
    bars_in(h, 4..40)
        .into_iter()
        .filter(|bar| bar.4 == ERROR_GROUND)
        .collect()
}

/// Each wave of `h`'s scene, as its points in sixteenths of a cell from the focused pane's
/// corner, the width of its line, and its color.
fn waves(h: &TestHarness) -> Vec<(Vec<[i16; 2]>, u16, [u8; 3])> {
    let area = focused_area(h);
    let [left, top] = [area.x, area.y].map(|cells| cells as i16 * 16);
    placed(h)
        .into_iter()
        .filter_map(|(_, command)| match command {
            Command::Polyline(line) => {
                let points = line.points.iter().map(|[x, y]| [x - left, y - top]);
                Some((points.collect(), line.width, line.color))
            },
            _ => None,
        })
        .collect()
}

/// The cell of the `=` that [`ASSIGNS`] does not parse at, in a cell terminal, past the five
/// cells of the query's gutter.
fn token_cell(h: &TestHarness) -> Cell {
    let area = focused_area(h);
    h.rendered_buffer()[(area.x + 5 + 14, area.y)].clone()
}

fn rgb([r, g, b]: [u8; 3]) -> Color {
    Color::Rgb(r, g, b)
}

/// Each run of cells with one ground on row `row` of `h`'s focused pane, with the count of
/// its cells.
fn cell_grounds(h: &TestHarness, row: u16) -> Vec<([u8; 3], usize)> {
    let area = focused_area(h);
    let buf = h.rendered_buffer();
    let mut grounds: Vec<([u8; 3], usize)> = Vec::new();
    for x in area.left()..area.right() {
        let Color::Rgb(r, g, b) = buf[(x, area.y + row)].bg else {
            panic!("a cell with no ground");
        };
        match grounds.last_mut() {
            Some((ground, cells)) if *ground == [r, g, b] => *cells += 1,
            _ => grounds.push(([r, g, b], 1)),
        }
    }
    grounds
}
