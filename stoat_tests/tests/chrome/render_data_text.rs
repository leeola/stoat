use ratatui::{
    buffer::Cell,
    style::{Color, Modifier},
};
use stoat::{action_handlers, test_harness::TestHarness};
use stoat_action::SetTheme;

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
