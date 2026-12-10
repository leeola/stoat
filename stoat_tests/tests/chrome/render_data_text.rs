use ratatui::{
    buffer::Cell,
    layout::Rect,
    style::{Color, Modifier},
};
use stoat::{
    action_handlers, pane::View, table::TABLE_RUN_DEBOUNCE, test_harness::TestHarness,
    theme_colors::dim_rgb,
};
use stoat_action::SetTheme;
use stoatty_protocol::{
    PROTOCOL_VERSION,
    command::{
        BarCommand, Command, decode_stream,
        panel::{CORNER_BOTTOM_LEFT, CORNER_TOP_LEFT},
    },
};

/// ermine_night's box of the Structured strip's lit view word, the board's
/// `#3e434e`, and the strip's rule, its divider color.
const LIT_BOX: [u8; 3] = [0x3e, 0x43, 0x4e];
const STRIP_RULE: [u8; 3] = [0x22, 0x25, 0x2b];

/// ermine_night's editor surface, which an unfocused pane's colors fade
/// toward.
const SURFACE: [u8; 3] = [0x17, 0x19, 0x1e];

/// ermine_night's colors for the Structured strip's words, as the StructText
/// board draws them. In order they color the format word, the lit view word,
/// the strip's muted words, the hints' chords, and the rules between the
/// tail's parts.
const FORMAT_WORD: [u8; 3] = [0x8f, 0xd1, 0x8a];
const LIT_WORD: [u8; 3] = [0xdf, 0xe2, 0xe8];
const MUTED: [u8; 3] = [0x83, 0x8a, 0x98];
const CHORD: [u8; 3] = [0x6c, 0xc7, 0xd6];
const GAP_RULE: [u8; 3] = [0x3e, 0x43, 0x4e];

/// ermine_night's colors for a data file's tokens, as the StructText and
/// StructTextRon boards draw them.
const KEY: Color = Color::Rgb(0x7f, 0xb0, 0xff);
const KEY_QUOTE: Color = Color::Rgb(0x4d, 0x6a, 0x94);
const STRING: Color = Color::Rgb(0x8f, 0xd1, 0x8a);
const STRING_QUOTE: Color = Color::Rgb(0x5f, 0x8a, 0x5c);
const ESCAPE: Color = Color::Rgb(0x6c, 0xc7, 0xd6);
const NUMBER: Color = Color::Rgb(0xf2, 0xa8, 0x69);
const LITERAL: Color = Color::Rgb(0xc5, 0x9a, 0xf0);
const PUNCT: Color = Color::Rgb(0x7c, 0x83, 0x90);
const COMMENT: Color = Color::Rgb(0x5b, 0x61, 0x6d);
const TYPE_NAME: Color = Color::Rgb(0xe8, 0xbd, 0x6a);
const ERROR: Color = Color::Rgb(0xf2, 0x77, 0x7f);

const ORDER: &str = "{\n  \"id\": 10245,\n  \"status\": \"shipped\"\n}\n";

/// A RON struct with a comment, an escape, a literal, a named payload, and a
/// stray byte where an entry should start.
const THEME: &str =
    "(\n    // shades\n    name: \"a\\tb\",\n    dark: true,\n    base: Shade(1),\n    @\n)\n";

/// Opens `text` as the file `name`, which shows in Data View, and renders a
/// frame with no stoatty scene, so its text lands in cells with its colors.
fn shown(name: &str, text: &str) -> TestHarness {
    shown_in("ermine_night", name, text)
}

/// [`shown`] under the theme `theme`.
fn shown_in(theme: &str, name: &str, text: &str) -> TestHarness {
    let mut h = TestHarness::with_size(80, 12);
    h.stoat.stoatty = false;
    action_handlers::dispatch(&mut h.stoat, &SetTheme { name: theme.into() });
    let path = h.write_file(name, text);
    h.open_file(&path);
    h.settle();
    h.snapshot();
    h
}

/// The cells of `line` where it first shows in `h`'s frame, blanks left out.
fn cells(h: &TestHarness, line: &str) -> Vec<Cell> {
    let buf = h.rendered_buffer();
    let area = buf.area;
    (area.top()..area.bottom())
        .find_map(|y| {
            let row: Vec<_> = (area.left()..area.right()).map(|x| &buf[(x, y)]).collect();
            let start = (0..row.len()).find(|&at| {
                row[at..]
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>()
                    .starts_with(line)
            })?;
            Some(row[start..start + line.chars().count()].to_vec())
        })
        .expect("the frame shows the line")
        .into_iter()
        .filter(|cell| cell.symbol() != " ")
        .cloned()
        .collect()
}

/// Each glyph of `line` where it first shows in `h`'s frame, with its
/// foreground, blanks left out.
fn inks(h: &TestHarness, line: &str) -> Vec<(char, Color)> {
    cells(h, line)
        .iter()
        .map(|cell| (cell.symbol().chars().next().expect("a glyph"), cell.fg))
        .collect()
}

/// `runs` a glyph at a time, each glyph in its run's color, blanks left out.
fn glyphs(runs: &[(&str, Color)]) -> Vec<(char, Color)> {
    runs.iter()
        .flat_map(|&(text, color)| text.chars().map(move |glyph| (glyph, color)))
        .filter(|&(glyph, _)| glyph != ' ')
        .collect()
}

#[test]
fn a_json_line_colors_key_quotes_string_number_and_punctuation() {
    let h = shown("orders.json", ORDER);

    assert_eq!(
        [
            inks(&h, "\"id\": 10245,"),
            inks(&h, "\"status\": \"shipped\"")
        ],
        [
            glyphs(&[
                ("\"", KEY_QUOTE),
                ("id", KEY),
                ("\"", KEY_QUOTE),
                (":", PUNCT),
                ("10245", NUMBER),
                (",", PUNCT),
            ]),
            glyphs(&[
                ("\"", KEY_QUOTE),
                ("status", KEY),
                ("\"", KEY_QUOTE),
                (":", PUNCT),
                ("\"", STRING_QUOTE),
                ("shipped", STRING),
                ("\"", STRING_QUOTE),
            ]),
        ],
    );
}

/// Text draws a string's quotes in the string's color, as tree-sitter colors
/// them, where Data View shades them apart.
#[test]
fn text_presentation_keeps_tree_sitter_colors() {
    let mut h = shown("orders.json", ORDER);
    let data_view = inks(&h, "\"shipped\"")[0];
    h.type_keys("space T t");
    h.settle();
    h.snapshot();

    assert_eq!(
        (data_view, inks(&h, "\"shipped\"")[0]),
        (('"', STRING_QUOTE), ('"', STRING)),
    );
}

/// The StructTextRon board draws a type name in yellow, and the same file's
/// comment, escape, literal, and a stray byte each take their own color.
#[test]
fn a_ron_file_colors_type_names_escapes_literals_comments_and_errors() {
    let h = shown("theme.ron", THEME);
    let italic = cells(&h, "// shades")
        .iter()
        .map(|cell| cell.modifier.contains(Modifier::ITALIC))
        .collect::<Vec<_>>();

    assert_eq!(
        (
            [
                inks(&h, "// shades"),
                inks(&h, "name: \"a\\tb\","),
                inks(&h, "dark: true,"),
                inks(&h, "base: Shade(1),"),
                inks(&h, "@"),
            ],
            italic,
        ),
        (
            [
                glyphs(&[("// shades", COMMENT)]),
                glyphs(&[
                    ("name", KEY),
                    (":", PUNCT),
                    ("\"", STRING_QUOTE),
                    ("a", STRING),
                    ("\\t", ESCAPE),
                    ("b", STRING),
                    ("\"", STRING_QUOTE),
                    (",", PUNCT),
                ]),
                glyphs(&[("dark", KEY), (":", PUNCT), ("true", LITERAL), (",", PUNCT)]),
                glyphs(&[
                    ("base", KEY),
                    (":", PUNCT),
                    ("Shade", TYPE_NAME),
                    ("(", PUNCT),
                    ("1", NUMBER),
                    (")", PUNCT),
                    (",", PUNCT),
                ]),
                glyphs(&[("@", ERROR)]),
            ],
            vec![true; 8],
        ),
    );
}

/// default_dark mutes a data file's quotes and draws a stray byte in its red,
/// and leaves the other kinds to their families' colors.
#[test]
fn default_dark_mutes_quotes_and_reds_stray_bytes() {
    let muted = Color::Rgb(0x63, 0x6d, 0x83);
    let red = Color::Rgb(0xe0, 0x6c, 0x75);
    let json = shown_in("default_dark", "orders.json", ORDER);
    let ron = shown_in("default_dark", "theme.ron", THEME);

    assert_eq!(
        [
            inks(&json, "\"id\"")[0],
            inks(&json, "\"shipped\"")[0],
            inks(&ron, "@")[0],
        ],
        [('"', muted), ('"', muted), ('@', red)],
    );
}

/// Under pixel rows a json file's Structured strip boxes its lit word 3 px down
/// and 16 px tall, after the format word and `view`, and draws its rule 22 px
/// down, each on the cell row that holds its top. The text keeps the 27 px of
/// the Text strip's head and starts on the pane's third row.
///
/// The harness draws type at a full cell, so each word advances a cell a char.
/// The box starts 10 px, `json`, 8 px, `view`, and 8 px in, 18, 64, 14, 64, and
/// 14 sixteenths of a 9 px cell, and it holds `text` inside two 6 px pads, 86
/// sixteenths in all. Only its left corners round, since it opens the switch.
#[test]
fn the_structured_strip_places_its_box_and_rule_in_px() {
    let h = structured_in_pixels();
    let ws = h.stoat.active_workspace();
    let pane = ws.panes.pane(ws.panes.focus());
    let View::Editor(id) = pane.view else {
        panic!("the focused pane shows {:?}", pane.view);
    };
    let editor = &ws.editors[id];
    let area = pane.area;
    let (left, top) = (area.x as i16 * 16, area.y as i16 * 16);
    let bar = |nudge, x, y, width, height, color, radius, corners| {
        (
            nudge,
            BarCommand {
                x,
                y,
                width,
                height,
                color,
                occludes: false,
                hatch: None,
                radius,
                corners,
            },
        )
    };

    assert_eq!(
        (
            strip_bars(&h, area),
            (editor.head_px, editor.head_rows),
            editor.text_rect.map(|text| text.y),
        ),
        (
            vec![
                bar(
                    [0, 3],
                    left + 174,
                    top,
                    86,
                    14,
                    LIT_BOX,
                    4,
                    CORNER_TOP_LEFT | CORNER_BOTTOM_LEFT,
                ),
                bar([0, 4], left, top + 16, area.width * 16, 1, STRIP_RULE, 0, 0),
            ],
            (27, 2),
            Some(area.y + 2),
        ),
    );
}

/// Under pixel rows a json file's Structured strip sets its words on its first
/// row. The bold format word starts 10 px in, and `view` and the switch each
/// stand 8 px past the part before, with the switch's words 6 px inside their
/// boxes. The tail ends 10 px inside the pane's right end with its status,
/// shape, and hints 8 px from the rules between them, and its chords in the
/// key color.
///
/// The harness draws type at a full cell, 16 sixteenths a char, and 10, 8, and
/// 6 px of a 9 px cell are 18, 14, and 11 sixteenths. The tail's 1144
/// sixteenths hold 41 chars of hints, 17 of status, 8 of shape, two rules, and
/// four gaps.
#[test]
fn the_structured_strip_sets_its_words_at_the_board_gaps() {
    let h = structured_in_pixels();
    let area = focused_area(&h);
    let tail = area.width as i16 * 16 - 18 - 1144;
    let run = |col, text: &str, color, bold| (col, text.to_string(), color, bold);

    assert_eq!(
        strip_runs(&h, area),
        [
            run(18, "json", FORMAT_WORD, true),
            run(96, "view", MUTED, false),
            run(185, "text", LIT_WORD, false),
            run(271, "tree", MUTED, false),
            run(357, "table", MUTED, false),
            run(tail, "parsed \u{b7} 0 errors", MUTED, false),
            run(tail + 286, "\u{2502}", GAP_RULE, false),
            run(tail + 316, "1 object", MUTED, false),
            run(tail + 458, "\u{2502}", GAP_RULE, false),
            run(tail + 488, "z a", CHORD, false),
            run(tail + 536, " fold \u{b7} ", MUTED, false),
            run(tail + 664, "]d", CHORD, false),
            run(tail + 696, " next error \u{b7} ", MUTED, false),
            run(tail + 920, "Space T c", CHORD, false),
            run(tail + 1064, " view", MUTED, false),
        ],
    );
}

/// An unfocused pane's Structured strip fades its words, its box, and its rule
/// toward the surface as the pane's colors do.
#[test]
fn an_unfocused_structured_strip_fades_with_its_pane() {
    let mut h = structured_in_pixels();
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    let area = focused_area(&h);
    h.type_action("SplitDown()");
    h.snapshot();
    let faded = |colors: &[[u8; 3]]| -> Vec<[u8; 3]> {
        colors
            .iter()
            .map(|&rgb| dim_rgb(rgb, SURFACE, 0.5))
            .collect()
    };
    let words = [
        FORMAT_WORD,
        MUTED,
        LIT_WORD,
        MUTED,
        MUTED,
        MUTED,
        GAP_RULE,
        MUTED,
        GAP_RULE,
        CHORD,
        MUTED,
        CHORD,
        MUTED,
        CHORD,
        MUTED,
    ];

    assert_eq!(
        (
            strip_runs(&h, area)
                .into_iter()
                .map(|(.., color, _)| color)
                .collect::<Vec<_>>(),
            strip_bars(&h, area)
                .into_iter()
                .map(|(_, bar)| bar.color)
                .collect::<Vec<_>>(),
        ),
        (faded(&words), faded(&[LIT_BOX, STRIP_RULE])),
    );
}

/// Under pixel rows a pane too narrow for the whole tail drops the status with
/// its rule, and one too narrow for the switch and its pads sets no word.
///
/// The words left of the tail take 466 sixteenths with their pads, and the
/// whole tail and its gap take 1158 more. So a pane 102 cells wide keeps every
/// word, one 101 wide drops the status, one 30 wide keeps only the words left
/// of the tail, and one 29 wide keeps none. Each island keeps a cell of the
/// window at either side of its pane.
#[test]
fn a_narrowing_pixel_strip_drops_its_status_then_every_word() {
    let texts = |pane_width: u16| {
        let h = structured_in_pixels_at(pane_width + 2);
        let area = focused_area(&h);
        let texts: Vec<_> = strip_runs(&h, area)
            .into_iter()
            .map(|(_, text, ..)| text)
            .collect();
        (area.width, texts)
    };
    let left = ["json", "view", "text", "tree", "table"];
    let shape = [
        "1 object",
        "\u{2502}",
        "z a",
        " fold \u{b7} ",
        "]d",
        " next error \u{b7} ",
        "Space T c",
        " view",
    ];

    let words = |parts: &[&[&str]]| -> Vec<String> {
        parts.concat().into_iter().map(str::to_string).collect()
    };

    assert_eq!(
        [102, 101, 30, 29].map(texts),
        [
            (
                102,
                words(&[&left, &["parsed \u{b7} 0 errors", "\u{2502}"], &shape]),
            ),
            (101, words(&[&left, &shape])),
            (30, words(&[&left])),
            (29, vec![]),
        ],
    );
}

/// A landed parse repaints the strip with its document's facts, though the
/// landing moves no buffer version.
///
/// The minimap stays off, so the strip spans the window's first row.
#[test]
fn a_landed_parse_repaints_the_strip_with_its_facts() {
    let mut h = TestHarness::with_size(120, 12);
    h.stoat.minimap_override = Some(false);
    h.stoat.stoatty = false;
    let path = h.write_file("order.json", ORDER);
    h.open_file(&path);
    h.settle();
    h.type_keys("j j A ,");
    h.snapshot();
    let waiting = first_row(&h);
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.snapshot();
    let strip = |status: &str| {
        let left = " json view  text  tree table";
        let tail = format!(
            "{status} \u{2502} 1 object \u{2502} z a fold \u{b7} ]d next error \u{b7} Space T c view"
        );
        let room = 120 - left.chars().count() - tail.chars().count() - 1;
        format!("{left}{}{tail} ", " ".repeat(room))
    };

    assert_eq!(
        (waiting, first_row(&h)),
        (
            strip("parsed \u{b7} 0 errors"),
            strip("parsed \u{b7} 1 error")
        ),
    );
}

/// [`ORDER`] shown in Data View under ermine_night, on a 120 by 24 harness
/// whose stoatty reads pixel rows at a 9 by 18 px cell and the scale 1.
///
/// The minimap stays off, so the pane spans the window.
fn structured_in_pixels() -> TestHarness {
    structured_in_pixels_at(120)
}

/// [`structured_in_pixels`] on a terminal `width` cells wide.
fn structured_in_pixels_at(width: u16) -> TestHarness {
    let mut h = TestHarness::with_size(width, 24);
    h.stoat.minimap_override = Some(false);
    h.stoat.stoatty = true;
    h.stoat.stoatty_protocol = PROTOCOL_VERSION;
    h.stoat.cell_pixels = Some((9, 18));
    h.stoat.display_scale = Some(1.0);
    action_handlers::dispatch(
        &mut h.stoat,
        &SetTheme {
            name: "ermine_night".into(),
        },
    );
    let path = h.write_file("order.json", ORDER);
    h.open_file(&path);
    h.settle();
    h.snapshot();
    h
}

fn focused_area(h: &TestHarness) -> Rect {
    let panes = &h.stoat.active_workspace().panes;
    panes.pane(panes.focus()).area
}

/// The bars that `h`'s scene draws on the first two rows of `area`, each with
/// the nudge it draws under.
fn strip_bars(h: &TestHarness, area: Rect) -> Vec<([i16; 2], BarCommand)> {
    let rows = area.y as i16 * 16..(area.y as i16 + 2) * 16;
    let mut nudge = [0, 0];
    decode_stream(&h.stoat.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|command| match command {
            Command::Nudge(offset) => {
                nudge = offset;
                None
            },
            Command::Bar(bar) if rows.contains(&bar.y) => Some((nudge, bar)),
            _ => None,
        })
        .collect()
}

/// The text runs that `h`'s scene sets on the first row of `area`, each as its
/// col from the area's left, its text, its color, and whether it is bold.
fn strip_runs(h: &TestHarness, area: Rect) -> Vec<(i16, String, [u8; 3], bool)> {
    let (left, row) = (area.x as i16 * 16, area.y as i16 * 16);
    decode_stream(&h.stoat.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|command| match command {
            Command::TextRun(run) if run.row == row => {
                Some((run.col - left, run.text, run.color, run.bold))
            },
            _ => None,
        })
        .collect()
}

/// The text of the first row of `h`'s frame.
fn first_row(h: &TestHarness) -> String {
    let buf = h.rendered_buffer();
    (buf.area.left()..buf.area.right())
        .map(|x| buf[(x, buf.area.top())].symbol())
        .collect()
}
