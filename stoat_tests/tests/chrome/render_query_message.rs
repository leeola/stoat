//! What a hosted query's head says is wrong with the query, as the JsonQueryErrors board
//! draws it. A block between the chip row and the file's text says why the query does not
//! parse, and the token it is about takes a mark in the query itself. The block of a preview
//! that its file outran gives the keys that end it, and that of a null test counts the records
//! that lack its path. The block of a query that is slow over a large file says which step makes
//! it so, as the JsonQueryLarge board asks. Any other refusal reads on a row of the query box.
//! The foot of the pane counts the records that the query could not judge.

use crate::{
    render_data_text::{
        CHORD, DIAGNOSTIC_ERROR, ERROR_GROUND, FIX_BOX, FIX_LABEL, HeadBar, MANY_INKS, MULTI,
        MUTED, PAID, PUNCT, QUERY_SURFACE, RAW_CORNER, SHIPPED, STRIP_RULE, SURFACE, TESTED_GROUND,
        UNNAMED, WARNING, WHOLE_END, advance, bars_in, box_bars, chip_row_end, edge_to_edge,
        ends_row, first_page, focused_area, focused_editor, focused_pool, head_bars,
        history_in_cells, host_query, hosted_in_cells, hosted_in_pixels, hosted_in_pixels_of,
        in_pixels, inks, pane_px, pane_rows, placed, row_words, unbatched, under_text,
    },
    render_scan,
    render_table::themed,
};
use ratatui::{
    buffer::{Buffer, Cell},
    style::{Color, Modifier},
};
use std::ops::Range;
use stoat::{
    EventLoop, action_handlers, apc_emit,
    app::DEFAULT_KEYMAP,
    render::TypeScale,
    table::{self, TABLE_RUN_DEBOUNCE},
    test_fixture::{
        drain_apc,
        render_job_list::M1,
        table::{ITEMS_JSON, ORDERS_JSON},
    },
    test_harness::{self, TestHarness},
    theme::{FULL_CELL_SCALE, PanelRole, TypeRole},
    theme_colors::dim_rgb,
};
use stoat_action::OpenFileFinder;
use stoat_config::Settings;
use stoat_kit::{
    diag::{Code, Diagnostic},
    edit::TextEdit,
    span::Span,
};
use stoatty_protocol::command::{BarCommand, Command, TextRunCommand};
use tokio::sync::mpsc;

/// ermine_night's `ui.text.dim`, the JsonQueryErrors board's `#a3a9b5`, which the words
/// of the block draw in, and its `ui.text`.
const TEXT_DIM: [u8; 3] = [0xa3, 0xa9, 0xb5];
const TEXT: [u8; 3] = [0xdf, 0xe2, 0xe8];

/// The colors that ermine_night gives a string and a `null` of a query, which the values of a
/// path draw in.
const STRING: [u8; 3] = [0x8f, 0xd1, 0x8a];
const CONSTANT: [u8; 3] = [0xc5, 0x9a, 0xf0];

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

/// A query that reads a field by the name of a built-in function, which a run refuses and
/// one edit repairs.
const BARE_NAME: &str = "filter count > 3";

/// The words of the refusal's row under [`BARE_NAME`], in the color that ermine_night gives
/// them, and the label of the chip after them.
const BARE_NAME_WORDS: [(&str, [u8; 3]); 1] = [(
    "\u{25cf} E-arg \u{b7} `count` is a built-in function, so a field of that name is written \
     `this.count` or in backticks",
    DIAGNOSTIC_ERROR,
)];
const BARE_NAME_FIX: &str = "Space T a write this.count";

/// A query that previews a write to the price of each item, and one that previews the paid
/// orders as a file of their own.
const REPRICED: &str = "at items | set many:true {price = 42.0}";
const PAID_COPY: &str = "filter status == \"paid\" | into \"copy.json\"";

/// The words of the block of [`stale`], a line each in the board's colors under ermine_night.
const STALE_WORDS: [(&str, [u8; 3]); 2] = [
    ("\u{25cf} E-stale", DIAGNOSTIC_ERROR),
    (
        " orders.json changed since the preview (line 2 edited) \u{b7} nothing written",
        TEXT_DIM,
    ),
];
const STALE_KEYS: [(&str, [u8; 3]); 4] = [
    ("Space T r", CHORD),
    (" re-run the preview \u{b7} ", TEXT_DIM),
    ("Esc", CHORD),
    (" drop it", TEXT_DIM),
];

/// A query that keeps two orders of [`ORDERS_JSON`] and cannot judge the third, which holds its
/// total as a string, alone and before a step that makes other rows of the orders. The foot is
/// what a cell terminal writes under those rows, which have no place for the skipped order.
const SKIPS: &str = "filter total > 50";
const SKIPS_ITEMS: &str = "filter total > 50\nflatten items";
const SKIPS_COUNTED: &str = "filter total > 50\naggregate {orders = count this}";
const SKIPS_FOOT: [&str; 2] = [
    "    2 matched \u{b7} 1 skipped: total is a string",
    "    Space T a compare as number: as float total",
];

/// A query that keeps no order of [`ORDERS_JSON`], since neither of the two that its first step
/// leaves has the tier that its second asks for.
const NONE: &str = "filter status == \"paid\" | filter customer.tier == \"platinum\"";

/// The words of the line that ends the block under [`NONE`], in the board's colors under
/// ermine_night. Both orders that its first step leaves have the same tier.
const NONE_CLOSING: [(&str, [u8; 3]); 4] = [
    ("no matches", MUTED),
    (" \u{b7} customer.tier has 1 value here: ", MUTED),
    ("\"gold\"", STRING),
    (" 2", MUTED),
];

/// A query that keeps the order of [`ORDERS_JSON`] whose coupon is null. It leaves out the one
/// with a coupon and the one that has no such key.
const NULL_COUPON: &str = "filter coupon == null";

/// The words of the line that ends the block under [`NULL_COUPON`], in the board's colors under
/// ermine_night, and the label of the chip after them.
const ADD_NO_COUPON: [(&str, [u8; 3]); 14] = [
    ("missing equals nothing; to include them: ", MUTED),
    ("filter", MANY_INKS[2]),
    (" ", MUTED),
    ("coupon", MANY_INKS[0]),
    (" ", MUTED),
    ("==", MANY_INKS[1]),
    (" ", MUTED),
    ("null", CONSTANT),
    (" ", MUTED),
    ("||", MANY_INKS[1]),
    (" ", MUTED),
    ("missing", MANY_INKS[2]),
    (" ", MUTED),
    ("coupon", MANY_INKS[0]),
];
const ADD_NO_COUPON_FIX: &str = "Space T a add it";

/// A query that descends through every level of each order, the words of the block that warns of
/// it over a file of 200,000 records, and the label of the chip after them.
const DESCENT: &str = "at **.sku";
const DESCENT_WORDS: [(&str, [u8; 3]); 2] = [
    ("\u{25cf} W-descent-scan", WARNING),
    (
        " \u{b7} unbounded ** reads every level of 200,000 records",
        TEXT_DIM,
    ),
];
const DESCENT_FIX: &str = "Space T a add depth:1..3";

/// The red edge of the chip row under a query of one line, 2 px wide and as tall as the row,
/// as [`bars_in`] reads it.
const EDGE: HeadBar = (27, 26, 0, 4, DIAGNOSTIC_ERROR, 0, 0);

/// What the first eight rows of a pane's text under its head show.
#[derive(Debug, PartialEq)]
struct ShownText {
    /// Each cell, as its symbol, its foreground, and its background.
    cells: Vec<(String, Color, Color)>,
    /// Each bar and text run, with the px from the head's foot to its top in place of the row
    /// it stands on.
    scene: Vec<(i32, Command)>,
}

impl ShownText {
    /// The text as a pane that fades by half shows it.
    fn faded(self) -> ShownText {
        let blend = |color| match color {
            Color::Rgb(r, g, b) => rgb(faded([r, g, b])),
            color => color,
        };
        let cells = self.cells.into_iter();
        let scene = self.scene.into_iter();

        ShownText {
            cells: cells
                .map(|(symbol, fg, bg)| (symbol, blend(fg), blend(bg)))
                .collect(),
            scene: scene
                .map(|(top, command)| (top, faded_command(command)))
                .collect(),
        }
    }
}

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
    let (words, chip) = fixed_line(&h, 60, &ASSIGNS_WORDS, ASSIGNS_FIX);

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
/// row, four cells in, on the pane's own surface. The text follows it. The red edge of the
/// chip row takes the row's first cell.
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
            inks(&h, "\u{258f}filter")[0],
        ),
        (
            vec![
                ends_row(width, "E 1  filter (", RAW_CORNER),
                ends_row(width, "\u{258f}filter  ( \u{d7}", WHOLE_END),
                "    \u{25cf} parse 1:9 \u{b7} expected an expression".to_string(),
                "  1\u{25be}  [   array \u{b7} 3 objects".to_string(),
            ],
            (0, 3),
            vec![(SURFACE, usize::from(width))],
            ('\u{258f}', rgb(DIAGNOSTIC_ERROR)),
        ),
    );
}

/// A fix chip follows the words by two cells in a cell terminal, its label between two
/// blanks on the chip's own ground. The row of a query that parses stands on the query's
/// surface around it, and the block of one that does not on the pane's.
#[test]
fn a_cell_terminal_writes_the_fix_as_a_chip() {
    let cases = [
        (ASSIGNS, &ASSIGNS_WORDS[..], ASSIGNS_FIX, 2, SURFACE),
        (
            BARE_NAME,
            &BARE_NAME_WORDS[..],
            BARE_NAME_FIX,
            1,
            QUERY_SURFACE,
        ),
    ];
    for (query, words, fix, row, ground) in cases {
        let h = hosted_in_cells(160, query);
        let text: String = words.iter().map(|(text, _)| *text).collect();
        let line = format!("{text}   {fix}");
        let before = 4 + text.chars().count() + 2;
        let chip = fix.chars().count() + 2;
        let after = usize::from(focused_area(&h).width) - before - chip;
        let inked: Vec<_> = words
            .iter()
            .chain([&(fix, FIX_LABEL)])
            .flat_map(|&(text, color)| {
                let glyphs = text.chars().filter(|&glyph| glyph != ' ');
                glyphs.map(move |glyph| (glyph, rgb(color)))
            })
            .collect();

        assert_eq!(
            (
                pane_rows(&h, row + 1).pop(),
                inks(&h, &line),
                cell_grounds(&h, row),
            ),
            (
                Some(format!("    {line}")),
                inked,
                vec![(ground, before), (FIX_BOX, chip), (ground, after)],
            ),
        );
    }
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

/// A preview that its file outran reads in a 52 px block under the chip row, as the
/// JsonQueryErrors board draws it. The line that gives what changed stands 8 px into the block,
/// and the line of the keys 18 px under it.
///
/// The block has no chip, and the chip row over it no red edge.
#[test]
fn a_stale_preview_reads_in_a_52_px_block_with_its_keys() {
    let h = stale(hosted_in_pixels(SHIPPED));
    let editor = focused_editor(&h);

    assert_eq!(
        (
            [62, 80].map(|top| row_words(&h, top)),
            [bars_in(&h, 54..106), edges(&h, 0)],
            (editor.head_px, editor.head_rows),
        ),
        (
            [&STALE_WORDS[..], &STALE_KEYS[..]].map(|line| edge_to_edge(&h, 40, line)),
            [vec![], vec![]],
            (110, 7),
        ),
    );
}

/// A cell terminal gives each line of a block a row of its own, four cells in, and the text
/// follows them.
#[test]
fn a_cell_terminal_writes_a_stale_preview_on_two_rows() {
    let h = stale(hosted_in_cells(120, SHIPPED));
    let [words, keys] = [&STALE_WORDS[..], &STALE_KEYS[..]].map(|line| {
        let text: String = line.iter().map(|(text, _)| *text).collect();
        format!("    {text}")
    });

    assert_eq!(
        (pane_rows(&h, 5).split_off(2), focused_editor(&h).head_rows),
        (
            vec![words, keys, "  1   [   array \u{b7} 3 objects".to_string()],
            4
        ),
    );
}

/// The chip row over a stale preview keeps the `preview` chip and the counts of the run that
/// refused it. It gives no key, since `Enter` writes nothing then. The counts of the items of an
/// `at` stand on a row of the query box, which the refusal takes away.
#[test]
fn a_stale_chip_row_offers_no_apply() {
    let items = {
        let mut h = in_pixels(120, "orders.json", ITEMS_JSON.as_bytes());
        host_query(&mut h, "at items\nset many:true {price = 42.0}");
        outrun(h, "14.0", "15.0")
    };

    assert_eq!(
        [
            chip_words(&stale(hosted_in_pixels(SHIPPED)), 1),
            chip_words(&items, 2),
        ],
        [
            vec![
                "status == \"paid\"",
                "\u{d7}",
                "set many:true {status = \"shippe\u{2026}",
                "\u{d7}",
                "preview",
                "1",
                " record \u{b7} 1 edit",
            ],
            vec![
                "at items",
                "set many:true {price = 42.0}",
                "\u{d7}",
                "preview"
            ],
        ],
    );
}

/// The keys that the block spells out do what it says, and each ends the block. The chord
/// previews the file as it stands, so the chip row gives the keys of a preview again. `Esc`
/// takes the `set` out of the query.
#[test]
fn the_keys_of_a_stale_block_end_it() {
    let after = [0, 2].map(|run| {
        let mut h = stale(hosted_in_pixels(SHIPPED));
        let (_, key, _) = row_words(&h, 80).swap_remove(run);
        h.type_keys(&key);
        h.advance_clock(TABLE_RUN_DEBOUNCE);
        h.settle();
        h.snapshot();
        let words = chip_words(&h, 1).split_off(2);
        (words.concat(), focused_editor(&h).head_px)
    });

    assert_eq!(
        after,
        [
            "+1preview1 record \u{b7} 1 edit\u{2502}Enter apply as one undo \u{b7} Esc discard",
            "1 of 3 records\u{2502}view only",
        ]
        .map(|words| (words.to_string(), 58)),
    );
}

/// A run that ends in an error keeps the counts of the run before, and `Enter` writes nothing of
/// them, so the chip row offers `Esc` alone. That holds for an error of the query and for one of
/// its file, over a `set`, over the items of an `at`, and over an `into`.
#[test]
fn a_refused_write_offers_no_enter() {
    let refused = [
        after(ORDERS_JSON, &[SHIPPED, MULTI]),
        after(
            ORDERS_JSON,
            &[SHIPPED, "filter status = \"paid\" | set {status = 1}"],
        ),
        unreadable(after(ORDERS_JSON, &[SHIPPED])),
        after(ITEMS_JSON, &[REPRICED, "at items | set {price = 42.0}"]),
        after(
            ORDERS_JSON,
            &[PAID_COPY, "filter status = \"paid\" | into \"copy.json\""],
        ),
        unreadable(after(ORDERS_JSON, &[PAID_COPY])),
    ];

    assert_eq!(
        refused.map(offered),
        [(); 6].map(|()| (
            "Esc discard".to_string(),
            Some("nothing to apply".to_string())
        )),
    );
}

/// A `set` that changes no value has no write, also inside the items of an `at`. One over the
/// records of another file has none for this one, and a read-only file takes none. The chip row
/// over each of these previews offers `Esc` alone.
#[test]
fn a_set_that_writes_nothing_offers_no_enter() {
    let packed = test_harness::gzip(ORDERS_JSON.as_bytes());
    let idle = [
        after(
            ORDERS_JSON,
            &["filter status == \"paid\" | set many:true {status = \"paid\"}"],
        ),
        after(
            ORDERS_JSON,
            &["filter status == \"void\" | set many:true {status = \"paid\"}"],
        ),
        after(
            ITEMS_JSON,
            &["at items | filter sku == \"lamp\" | set many:true {price = 40.0}"],
        ),
        beside(
            ("other.json", ORDERS_JSON),
            &format!("from \"other.json\" | {SHIPPED}"),
        ),
        after_over("orders.json.gz", &packed, &[SHIPPED]),
    ];

    assert_eq!(
        idle.map(offered),
        [
            "nothing to apply",
            "nothing to apply",
            "nothing to apply",
            "nothing to apply",
            "read only"
        ]
        .map(|status| ("Esc discard".to_string(), Some(status.to_string()))),
    );
}

/// The chip row offers `Enter` over every preview that it writes, also over a file to come that
/// holds no record. It keeps the key over an `into` whose target needs a mode, as the
/// JsonQueryInto board draws it, since `Enter` says there what the target needs.
#[test]
fn a_preview_that_enter_answers_keeps_its_key() {
    let previews = [
        after(ORDERS_JSON, &[SHIPPED]),
        after(ITEMS_JSON, &[REPRICED]),
        after(ORDERS_JSON, &[PAID_COPY]),
        after(
            ORDERS_JSON,
            &["filter status == \"void\" | into \"copy.json\""],
        ),
        beside(("copy.json", "[]\n"), PAID_COPY),
    ];

    let set = "Enter apply as one undo \u{b7} Esc discard";
    let into = "Enter write \u{b7} Esc discard";
    assert_eq!(
        previews.map(offered),
        [
            (set, "wrote 2 edits"),
            (set, "wrote 5 edits"),
            (into, "wrote copy.json \u{b7} 2 rows"),
            (into, "wrote copy.json \u{b7} 0 rows"),
            (
                into,
                "copy.json exists \u{2192} needs a mode: into mode:replace or append. Format \
                 follows the extension (.json, .ndjson, .csv).",
            ),
        ]
        .map(|(keys, status)| (keys.to_string(), Some(status.to_string()))),
    );
}

/// The run that finds its file unreadable takes `Enter` off the chip row, also once the query's
/// text moved past that run, which then marks nothing in the query. The preview of an `into`
/// draws nothing in the text, so the row alone changes.
#[test]
fn an_unreadable_file_repaints_the_chip_row() {
    let mut h = after(ORDERS_JSON, &[PAID_COPY]);
    rewrite(&h, "\n]", "\n");
    outgrow_run(&mut h);
    let running = keys(&h);
    end_run(&mut h);

    assert_eq!(
        [running, keys(&h)],
        ["Enter write \u{b7} Esc discard", "Esc discard"],
        "the row should lose `Enter` as the run ends",
    );
}

/// A run over a file that does not read keeps nothing of it, so the chip row ends in the reason
/// in place of the count of an earlier run. The words hold while the next run is out, and move
/// with the fault as it ends, also once the query's text moved past that run. The count comes
/// back with a text that reads.
#[test]
fn an_unreadable_file_says_so_at_the_end_of_the_chip_row() {
    let end = |h: &TestHarness| {
        let ws = h.stoat.active_workspace();
        let id = table::query_table_id(ws).expect("a hosted query");
        (ws.tables[id].result.running, chip_row_end(h))
    };
    let mut h = unreadable(after(ORDERS_JSON, &[PAID]));
    let mut ends = vec![end(&h)];
    for (was, now) in [("[", "\n["), ("}\n", "}\n]")] {
        rewrite(&h, was, now);
        outgrow_run(&mut h);
        ends.push(end(&h));
        end_run(&mut h);
        ends.push(end(&h));
    }

    let missing = |line: u32, from: u32| {
        format!("\u{25cf} line {line}, column 1: missing ] for the array on line {from}")
    };
    assert_eq!(
        ends,
        [
            (false, missing(9, 1)),
            (true, missing(9, 1)),
            (false, missing(10, 2)),
            (true, missing(10, 2)),
            (false, "2 of 3 records \u{2502} view only".to_string()),
        ],
        "each frame should read whether a run is out, and the end of the chip row",
    );
}

/// In pixels the reason draws in the color of a refusal, as the last words of the chip row. A
/// blank query that has the keys asks nothing of the file, so its chip row keeps the count.
#[test]
fn the_reason_of_an_unreadable_file_draws_as_a_refusal() {
    let filtered = row_words(&unreadable(hosted_in_pixels(PAID)), 31).pop();
    let blank = chip_row_end(&unreadable(after(ORDERS_JSON, &[""])));
    let reason = "\u{25cf} line 9, column 1: missing ] for the array on line 1";

    assert_eq!(
        (filtered.map(|(_, text, color)| (text, color)), &*blank),
        (Some((reason.to_string(), DIAGNOSTIC_ERROR)), WHOLE_END),
    );
}

/// A refusal that one edit repairs ends its row in the query box in the chip of that edit, as
/// the line of a parse refusal does. The chip stands two chars past the words, in a box 14 px
/// tall that starts 2 px into the line.
#[test]
fn a_refusal_with_a_fix_ends_in_its_chip() {
    let h = hosted_in_pixels_of(200, BARE_NAME);
    let (words, chip) = fixed_line(&h, 26, &BARE_NAME_WORDS, BARE_NAME_FIX);

    assert_eq!(
        (row_words(&h, 26), bars_in(&h, 22..50)),
        (words, vec![chip]),
    );
}

/// The words of a refusal give way to its chip, cut with U+2026, so the chip ends 10 px short
/// of the head's right side or before it.
#[test]
fn a_narrow_refusal_cuts_its_words_and_keeps_the_chip() {
    let h = hosted_in_pixels_of(80, BARE_NAME);
    let cut = "\u{25cf} E-arg \u{b7} `count` is a built-in function, \u{2026}";
    let (words, chip) = fixed_line(&h, 26, &[(cut, DIAGNOSTIC_ERROR)], BARE_NAME_FIX);
    let end = M1.px_cols(u32::from(focused_area(&h).width) * 9 - 10) as i16;

    assert_eq!(
        (
            row_words(&h, 26),
            bars_in(&h, 22..50),
            chip.2 + chip.3 as i16 <= end,
        ),
        (words, vec![chip], true),
    );
}

/// The fix of [`UNNAMED`] leaves a choice to the reader, so no key makes it.
#[test]
fn a_refusal_without_an_edit_has_no_chip() {
    let h = hosted_in_pixels(UNNAMED);

    assert_eq!((row_words(&h, 26).len(), bars_in(&h, 22..50)), (1, vec![]));
}

/// A refusal that differs from the one before it in its fix alone repaints its row, so the
/// frame shows what a fresh paint of the pane would.
#[test]
fn a_refusal_with_another_fix_repaints_its_row() {
    let mut h = hosted_in_pixels_of(200, BARE_NAME);
    let id = table::query_table_id(h.stoat.active_workspace()).expect("a hosted query");
    frame(&mut h);
    let steady = frame(&mut h);

    let table = &mut h.stoat.active_workspace_mut().tables[id];
    let mut refusal = table.refusal().expect("a refused run").clone();
    refusal.fix = None;
    table.refuse(None, refusal);
    let landed = frame(&mut h);
    h.stoat.surface.pane_cache.clear();

    assert_eq!((landed != steady, landed == frame(&mut h)), (true, true));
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

/// While a query does not parse, the text under its head keeps the rows of the last run that
/// ended, and dims as far as an unfocused pane does. The head stands at full strength over
/// it, and its chip row takes a red edge 2 px wide.
#[test]
fn a_query_that_does_not_parse_dims_the_result_it_keeps() {
    let (mut h, dimmed) = kept(hosted_in_pixels(PAID));
    let (_, opening, ink) = row_words(&h, 60).swap_remove(0);

    assert_eq!(
        (shown_text(&mut h), edges(&h, 0), (opening.as_str(), ink)),
        (dimmed, vec![EDGE], ASSIGNS_WORDS[0]),
    );
}

/// A cell terminal dims the cells of a kept result. The blank query keeps the whole text, so
/// the first query over a file dims that. The table of a kept `flatten` dims as a text does,
/// with the fills of its cursor. The matches of a run that had not ended are a result too.
#[test]
fn every_kind_of_result_dims_while_it_is_kept() {
    let table = |stoatty| {
        let mut h = in_pixels(120, "orders.json", ITEMS_JSON.as_bytes());
        host_query(&mut h, "flatten items");
        h.type_keys("Tab");
        h.stoat.stoatty = stoatty;
        h
    };
    let streaming = {
        let mut h = render_scan::events();
        render_scan::scan(&mut h, render_scan::ERRORS, 1024);
        h.type_keys("Tab");
        h
    };

    let hosts = [
        hosted_in_cells(100, PAID),
        hosted_in_pixels(""),
        table(true),
        table(false),
        streaming,
    ];
    for h in hosts {
        let (mut h, dimmed) = kept(h);
        assert_eq!(shown_text(&mut h), dimmed);
    }
}

#[test]
fn a_query_that_parses_again_lifts_the_dim() {
    let mut h = hosted_in_pixels(PAID);
    let accepted = frame(&mut h);
    refuse(&mut h);
    host_query(&mut h, PAID);
    h.type_keys("Tab");

    assert_eq!(frame(&mut h), accepted);
}

/// The scan of a sorted query sends no row before it ends, so its first report is what tells that
/// the query parses. The frame holds nothing of the refusal before it.
#[test]
fn a_scan_lifts_the_refusal_before_it() {
    let mut h = render_scan::events();
    render_scan::scan(&mut h, render_scan::SORTED, 1024);
    let scanned = frame(&mut h);
    refuse(&mut h);
    let refused = edges(&h, 0);
    render_scan::scan(&mut h, render_scan::SORTED, 1024);

    assert_eq!((refused, frame(&mut h)), (vec![EDGE], scanned));
}

/// A query that parses holds nothing, also where its run is refused. Nor does a query over a
/// file that no run has ended on, one in a pane with no room for the head that says why, or
/// any under a fade of 0.
#[test]
fn a_text_that_no_query_holds_keeps_its_colors() {
    let refused = |fade, rows| {
        let mut h = hosted_in_pixels(PAID);
        h.stoat.settings.ui_inactive_dim = Some(fade);
        refuse(&mut h);
        h.resize(120, rows);
        h.snapshot();
        h
    };
    let unread = {
        let mut h = in_pixels(120, "orders.json", ORDERS_JSON.as_bytes());
        h.hold_blocking();
        host_query(&mut h, ASSIGNS);
        h.run_held_blocking();
        h.settle();
        h.snapshot();
        h
    };
    let shown = [
        hosted_in_pixels(PAID),
        hosted_in_pixels(MULTI),
        stale(hosted_in_pixels(SHIPPED)),
        unread,
        refused(0.5, 7),
        refused(0.0, 24),
    ];

    let blocks = shown.each_ref().map(|h| focused_editor(h).head_px == 90);
    assert_eq!(
        (shown.map(|h| brace(&h)), blocks),
        ([PUNCT; 6], [false, false, false, true, false, true]),
    );
}

/// The fades of a kept text and of its pane do not add up. The text is no dimmer in a pane
/// without the focus, nor under a modal that fades the pane by less, but for the rounding of
/// a channel.
#[test]
fn a_kept_text_fades_once_with_its_pane() {
    let (mut h, _) = kept(hosted_in_pixels(PAID));
    h.stoat.settings.ui_modal_dim = Some(0.25);
    h.stoat.settings.ui_modal_scrim = Some(0.0);
    let focused = brace(&h);
    action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
    h.snapshot();
    let covered = brace(&h);
    h.type_keys("Escape");
    h.type_action("SplitDown()");
    h.snapshot();
    let apart = match (covered, focused) {
        (Color::Rgb(r, g, b), Color::Rgb(x, y, z)) => {
            r.abs_diff(x).max(g.abs_diff(y)).max(b.abs_diff(z))
        },
        _ => u8::MAX,
    };

    assert_eq!((brace(&h), apart <= 1), (focused, true));
}

/// A pooled page is as dim as the text it stands for, so a glide over a kept result never
/// flashes it bright. A pane with no room for the head shows both at full strength.
#[test]
fn a_pooled_page_dims_as_the_text_it_stands_for() {
    let page = |mut h: TestHarness, rows| {
        h.resize(120, rows);
        let (tx, mut rx) = mpsc::unbounded_channel();
        h.stoat.set_apc_tx(tx);
        apc_emit::emit_smooth_scroll(&mut h.stoat);
        h.settle();
        unbatched(first_page(drain_apc(&mut rx), focused_pool(&h)))
    };
    let accepted = |rows| page(hosted_in_pixels(PAID), rows);
    let refused = |rows| page(kept(hosted_in_pixels(PAID)).0, rows);

    let dimmed: Vec<_> = accepted(24).into_iter().map(faded_command).collect();
    assert_eq!(refused(24), dimmed);
    assert_eq!(refused(6), accepted(6));
}

/// The edge fades with its pane, and a pixel head draws none in a color with no RGB value. A
/// query that parses has no edge, also where its run is refused.
#[test]
fn the_red_edge_fades_with_its_pane() {
    let unfocused = {
        let (h, above) = unfocused_in_pixels();
        edges(&h, above)
    };
    let bare = {
        let theme = "theme bare inherits ermine_night { ui.diagnostic.error.fg = \"reset\"; }";
        let h = in_pixels(120, "orders.json", ORDERS_JSON.as_bytes());
        let mut h = themed(h, &format!("{DEFAULT_KEYMAP}\n{theme}"), "bare");
        host_query(&mut h, ASSIGNS);
        edges(&h, 0)
    };
    let (top, height, x, width, color, radius, corners) = EDGE;

    assert_eq!(
        [unfocused, bare, edges(&hosted_in_pixels(MULTI), 0)],
        [
            vec![(top, height, x, width, faded(color), radius, corners)],
            vec![],
            vec![],
        ],
    );
}

/// The fade of a pane and that of the text it keeps move apart. Each repaints a pane that
/// holds still, so the frame shows what a fresh paint of the pane would.
///
/// A modal fades the head and leaves a text that is dimmer already as it is.
#[test]
fn a_kept_text_repaints_as_either_fade_moves() {
    let (mut h, _) = kept(hosted_in_pixels(PAID));
    h.stoat.settings.ui_modal_dim = Some(0.25);
    h.stoat.settings.ui_modal_scrim = Some(0.0);
    action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
    h.snapshot();
    let mut after = |change: fn(&mut Settings)| {
        frame(&mut h);
        let steady = frame(&mut h);
        change(&mut h.stoat.settings);
        let landed = frame(&mut h);
        h.stoat.surface.pane_cache.clear();
        (landed != steady, landed == frame(&mut h))
    };

    let text = after(|settings| settings.ui_inactive_dim = Some(0.75));
    let head = after(|settings| settings.ui_modal_dim = Some(0.5));
    assert_eq!([text, head], [(true, true); 2]);
}

/// A query that keeps no record reads its source and its steps under the chip row, as the
/// JsonQueryErrors board draws them, each with the records it left. The block is 94 px tall.
///
/// A step keeps to a column of 300 px, which holds 33 chars, and its count ends 372 px from the
/// column's left side.
#[test]
fn no_match_counts_each_step_under_the_chip_row() {
    let h = hosted_in_pixels(NONE);
    let editor = focused_editor(&h);

    assert_eq!(
        (
            [61, 81, 101, 121].map(|top| row_words(&h, top)),
            (editor.head_px, editor.head_rows),
        ),
        (
            [
                step_line(&h, "from \"orders.json\"", ("3", TEXT), 412),
                step_line(&h, "filter status == \"paid\"", ("2", TEXT), 412),
                step_line(
                    &h,
                    "filter customer.tier == \"platinu\u{2026}",
                    ("0", DIAGNOSTIC_ERROR),
                    412,
                ),
                edge_to_edge(&h, 40, &NONE_CLOSING),
            ],
            (152, 9),
        ),
    );
}

/// The line that ends the block gives the values at the path that the empty filter compared,
/// each in the color it has in a query and with the count of its records.
#[test]
fn the_empty_step_lists_the_values_of_its_path() {
    let coupons = [
        ("no matches", MUTED),
        (" \u{b7} coupon has 2 values here: ", MUTED),
        ("\"ERM10\"", STRING),
        (" 1", MUTED),
        (" \u{b7} ", MUTED),
        ("null", CONSTANT),
        (" 1", MUTED),
    ];

    let cases = [
        (NONE, 121, NONE_CLOSING.as_slice()),
        ("filter coupon == \"x\"", 101, &coupons),
    ];
    for (query, top, runs) in cases {
        let h = hosted_in_pixels(query);
        assert_eq!(row_words(&h, top), edge_to_edge(&h, 40, runs), "{query}");
    }
}

/// No record reaches a step after the one that left none, so that step has nothing to say.
#[test]
fn steps_after_the_first_zero_stay_out() {
    let block = |query: &str| {
        let h = hosted_in_pixels(query);
        let foot = i32::from(focused_editor(&h).head_px);
        let words = (54..foot).flat_map(|top| row_words(&h, top));
        (foot, words.collect::<Vec<_>>())
    };

    assert_eq!(block(&format!("{NONE} | take 5")), block(NONE));
}

/// In cells a step takes 34 of them and its count ends 42 cells past the step's left side.
#[test]
fn a_cell_terminal_writes_the_step_counts() {
    let h = hosted_in_cells(120, NONE);
    let lines = [
        ("from \"orders.json\"", 3, TEXT),
        ("filter status == \"paid\"", 2, TEXT),
        ("filter customer.tier == \"platinum\"", 0, DIAGNOSTIC_ERROR),
    ];
    let texts = lines.map(|(step, count, _)| format!("    {step:<34}{count:>8}"));

    assert_eq!(
        texts.each_ref().map(|text| inks(&h, text).pop()),
        lines.map(|(_, count, ink)| Some((char::from(b'0' + count), rgb(ink)))),
    );
    assert_eq!(
        pane_rows(&h, 6).split_off(2),
        texts
            .into_iter()
            .chain([none_closing_row()])
            .collect::<Vec<_>>(),
    );
}

#[test]
fn a_match_draws_no_steps() {
    assert_eq!(focused_editor(&hosted_in_pixels(PAID)).head_px, 58);
}

/// The counts stay in a pane narrower than their column. They end where the line does, 10 px
/// inside the head's right side or a cell short of it, and the steps give way to them.
#[test]
fn a_narrow_pane_cuts_the_steps_before_their_counts() {
    let h = hosted_in_pixels_of(40, NONE);
    let width = focused_area(&h).width;
    let steps = [
        ("from \"orders.json\"", ("3", TEXT)),
        ("filter status == \"paid\"", ("2", TEXT)),
        (
            "filter customer.tier == \"plat\u{2026}",
            ("0", DIAGNOSTIC_ERROR),
        ),
    ];
    let end = u32::from(width) * 9 + 1 - 10;
    assert_eq!(
        (width, [61, 81, 101].map(|top| row_words(&h, top))),
        (
            38,
            steps.map(|(step, count)| step_line(&h, step, count, end))
        ),
    );

    let h = hosted_in_cells(40, NONE);
    let lines = [
        ("from \"orders.json\"", 3),
        ("filter status == \"paid\"", 2),
        ("filter customer.tier == \"platinu\u{2026}", 0),
    ];
    assert_eq!(
        pane_rows(&h, 5).split_off(2),
        lines.map(|(step, count)| format!("    {step:<33} {count}")),
    );
}

/// A pane that the steps would leave under three rows of text keeps its query and leaves them
/// out, since the query is what the reader changes then.
#[test]
fn a_short_pane_keeps_its_query_without_the_steps() {
    let head_rows = |mut h: TestHarness, rows| {
        let width = h.rendered_buffer().area.width;
        h.resize(width, rows);
        h.snapshot();
        let head = focused_editor(&h).head_rows;
        (head, focused_area(&h).height - head)
    };

    let cells = [10, 9].map(|rows| head_rows(hosted_in_cells(120, NONE), rows));
    let px = [14, 13].map(|rows| head_rows(hosted_in_pixels(NONE), rows));
    assert_eq!((cells, px), ([(6, 3), (2, 6)], [(9, 3), (4, 7)]));
}

/// The steps stand while the run of a newer query is out, and leave as it ends, also where it is
/// refused. A clear of the query takes them back at once.
#[test]
fn the_steps_stand_until_the_next_run_ends() {
    let drawn = |h: &TestHarness| {
        let rows = pane_rows(h, focused_area(h).height);
        rows.contains(&none_closing_row())
    };
    let around = |query| {
        let mut h = hosted_in_cells(120, NONE);
        h.hold_blocking();
        host_query(&mut h, query);
        let running = drawn(&h);
        h.run_held_blocking();
        h.settle();
        h.snapshot();
        [running, drawn(&h)]
    };
    let mut cleared = hosted_in_cells(120, NONE);
    cleared.type_keys("space T q % d");
    cleared.snapshot();

    assert_eq!([PAID, BARE_NAME].map(around), [[true, false]; 2]);
    assert!(!drawn(&cleared), "a clear should take the steps back");
}

/// The steps of an unfocused pane fade toward the surface as the pane's colors do, their counts
/// included. The pane stands left of the focused one.
#[test]
fn unfocused_steps_fade_with_their_pane() {
    let mut h = hosted_in_pixels_of(160, NONE);
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    h.type_action("SplitRight()");
    h.snapshot();
    let inks = [81, 101].map(|top| -> Vec<[u8; 3]> {
        let words = row_words(&h, top).into_iter();
        words.filter(|word| word.0 < 0).map(|word| word.2).collect()
    });

    assert_eq!(
        inks,
        [[TEXT_DIM, TEXT], [TEXT_DIM, DIAGNOSTIC_ERROR]].map(|inks| inks.map(faded).to_vec()),
    );
}

/// A null test reads the orders that have no such key apart from the ones it keeps, whose key is
/// null, as the JsonQueryErrors board draws them. The line under that holds the filter that keeps
/// both, in the colors of a query, and ends in the chip of the key that writes it.
///
/// The block is 50 px tall.
#[test]
fn a_null_test_counts_the_records_that_lack_the_path() {
    let h = hosted_in_pixels(NULL_COUPON);
    let editor = focused_editor(&h);
    let (advice, chip) = fixed_line(&h, 78, &ADD_NO_COUPON, ADD_NO_COUPON_FIX);

    assert_eq!(
        (
            [60, 78].map(|top| row_words(&h, top)),
            bars_in(&h, 54..104),
            (editor.head_px, editor.head_rows),
        ),
        ([no_coupon_line(&h, "1"), advice], vec![chip], (108, 6)),
    );
}

/// A null test that keeps no order counts the ones without the key where the steps would say
/// that nothing matches.
#[test]
fn the_missing_line_wins_over_the_step_counts() {
    let mut h = in_pixels(120, "orders.json", b"[{\"order_id\": 10242}]");
    host_query(&mut h, &format!("{NULL_COUPON} && order_id == 10242"));
    let (advice, _) = fixed_line(&h, 78, &ADD_NO_COUPON, ADD_NO_COUPON_FIX);

    let foot = i32::from(focused_editor(&h).head_px);
    let block: Vec<_> = (54..foot).flat_map(|top| row_words(&h, top)).collect();
    assert_eq!(block, [no_coupon_line(&h, "0"), advice].concat());
}

/// What a run warns of reads on a 28 px row under the chip row. The code draws in the color of a
/// warning and the message in that of the block's other words, 4 px into the row. The chip of
/// the key that applies the fix follows them.
#[test]
fn a_warning_reads_on_a_28_px_row_with_its_fix_chip() {
    let h = warned(DESCENT, descent(true));
    let editor = focused_editor(&h);
    let (words, chip) = fixed_line(&h, 58, &DESCENT_WORDS, DESCENT_FIX);

    assert_eq!(
        (
            row_words(&h, 58),
            bars_in(&h, 54..82),
            (editor.head_px, editor.head_rows),
        ),
        (words, vec![chip], (86, 5)),
    );
}

/// A fix that no key applies ends the message in its own words, and the row has no chip.
#[test]
fn a_fix_with_no_edit_has_no_chip() {
    let h = warned(DESCENT, descent(false));
    let [code, (message, ink)] = DESCENT_WORDS;
    let message = format!("{message} \u{b7} add depth:1..3");

    assert_eq!(
        (row_words(&h, 58), bars_in(&h, 54..82)),
        (edge_to_edge(&h, 40, &[code, (&message, ink)]), vec![]),
    );
}

/// Nothing in the query repairs a step that is slow, so the row of one reads its share of the
/// time alone.
#[test]
fn a_slow_step_reads_without_a_fix() {
    let took = Diagnostic::new(Code::SlowStep, Span::new(0, 13), "sort took 83% of 3.0 s");
    let h = warned("sort {-total}", took);
    let words = [
        ("\u{25cf} W-slow-step", WARNING),
        (" \u{b7} sort took 83% of 3.0 s", TEXT_DIM),
    ];

    assert_eq!(
        (row_words(&h, 58), bars_in(&h, 54..82)),
        (edge_to_edge(&h, 40, &words), vec![]),
    );
}

/// The records that a filter cannot judge count at the foot of the pane beside those that it
/// kept, with the reason. The line under them gives the key that shows them in the text and
/// the key of the comparison that reads them.
///
/// A rule as wide as those of the head parts the foot from the text. The foot is 47 px tall and
/// ends where the Island does, 12 px past the last row of the pane.
#[test]
fn skipped_records_count_at_the_foot() {
    let h = hosted_in_pixels(SKIPS);
    let (editor, rows) = (focused_editor(&h), i32::from(focused_area(&h).height));
    let (.., x, width, _, _, _) = rules_in(&h, 0..i32::from(editor.head_px)).swap_remove(1);
    let rule = rows * 18 + 12 - 47;

    let counts = [
        ("2", TEXT),
        (" matched", MUTED),
        (" \u{b7} ", MUTED),
        ("1 skipped: total is a string", WARNING),
    ];
    let keys = [
        ("Space T k", CHORD),
        (" show skipped", MUTED),
        (" \u{b7} ", MUTED),
        ("Space T a", CHORD),
        (" compare as number: ", MUTED),
        ("as", MANY_INKS[2]),
        (" ", MUTED),
        ("float", MANY_INKS[0]),
        (" ", MUTED),
        ("total", MANY_INKS[0]),
    ];
    assert_eq!(
        (
            foot_rules(&h),
            [rule + 5, rule + 23].map(|top| row_words(&h, top)),
            i32::from(editor.foot_rows),
        ),
        (
            vec![(rule, 1, x, width, STRIP_RULE, 0, 0)],
            [foot_line(&h, &counts), foot_line(&h, &keys)],
            rows - rule / 18,
        ),
    );
}

/// The text gives up each row that the foot reaches into. In a cell 16 px tall the foot ends 10
/// px past the last row, so its 47 px reach into the third row from the end.
#[test]
fn a_foot_keeps_each_row_that_it_reaches_into() {
    let mut h = hosted_in_pixels(SKIPS);
    h.stoat.surface.cell_pixels = Some((8, 16));
    h.snapshot();

    assert_eq!(focused_editor(&h).foot_rows, 3);
}

/// A run that judged every record leaves the text all the rows under the head. A query typed
/// after a clear leaves them too until it runs, since the clear took back the count.
#[test]
fn a_query_that_skips_nothing_keeps_no_foot() {
    let mut cleared = hosted_in_pixels(SKIPS);
    cleared.type_keys("space T q % d i");
    cleared.type_text(SKIPS);
    cleared.snapshot();

    let kept = [hosted_in_pixels(PAID), cleared].map(|h| focused_editor(&h).foot_rows);
    assert_eq!(kept, [0, 0]);
}

/// The key that shows the skipped records stands ahead of the comparison, and it offers to
/// hide them once they show.
#[test]
fn a_cell_terminal_writes_the_foot_on_its_last_rows() {
    let mut h = hosted_in_cells(80, SKIPS);
    let feet = ["", "space T k"].map(|keys| {
        h.type_keys(keys);
        h.snapshot();
        last_rows(&h, 2)
    });

    let [counts, cast] = SKIPS_FOOT;
    let foot = |key: &str| {
        let keys = format!("    Space T k {key} skipped \u{b7} {}", cast.trim_start());
        [counts.to_string(), keys]
    };
    assert_eq!(feet, ["show", "hide"].map(foot));
}

/// The value that stopped the filter stands on the ground of an error while its record shows
/// among the matches, and the reason after its line draws in an error's color. No match has
/// that ground, and the skipped value has none of a match.
#[test]
fn a_skipped_value_stands_on_the_error_ground() {
    let mut h = hosted_in_cells(120, SKIPS);
    h.type_keys("space T k");
    h.snapshot();
    let area = focused_area(&h);
    let buf = h.rendered_buffer();
    let drawn = |line: u16, shows: fn(&Cell) -> bool| -> String {
        let y = area.y + focused_editor(&h).head_rows + line - 1;
        (area.left()..area.right())
            .map(|x| &buf[(x, y)])
            .filter(|cell| shows(cell))
            .map(Cell::symbol)
            .collect()
    };
    let error = |cell: &Cell| cell.bg == rgb(ERROR_GROUND);
    let tested = |cell: &Cell| cell.bg == rgb(TESTED_GROUND);
    let noted = |cell: &Cell| cell.fg == rgb(DIAGNOSTIC_ERROR);

    assert_eq!(
        [3, 5].map(|line| [drawn(line, error), drawn(line, tested)]),
        [["", "52.00"], ["\"59.00\"", ""]].map(|grounds| grounds.map(String::from)),
    );
    assert_eq!(drawn(5, noted), "skipped: total is a string, not a number");
}

/// The ground of a skipped value has the rounded corners of the board in a pixel terminal, 1 px
/// off each corner of the cells of `"59.00"`.
#[test]
fn a_skipped_value_rounds_its_corners() {
    let mut h = hosted_in_pixels(SKIPS);
    h.type_keys("space T k");
    h.snapshot();
    let corners: Vec<(i32, i16, u16, [u8; 3])> = bars_in(&h, 130..148)
        .into_iter()
        .filter(|bar| bar.1 == 1)
        .map(|(top, _, x, width, color, ..)| (top, x, width, color))
        .collect();

    assert_eq!(
        corners,
        [
            (130, 912, 2, SURFACE),
            (147, 912, 2, SURFACE),
            (130, 1022, 2, SURFACE),
            (147, 1022, 2, SURFACE),
        ],
    );
}

/// The foot stays out of a pane that it would leave under three rows of text.
#[test]
fn a_foot_that_would_hide_the_text_stays_out() {
    let kept = [8, 7].map(|rows| {
        let mut h = hosted_in_cells(80, SKIPS);
        h.resize(80, rows);
        h.snapshot();
        let editor = focused_editor(&h);
        let text = focused_area(&h).height - editor.head_rows - editor.foot_rows;
        (text, editor.foot_rows)
    });

    assert_eq!(kept, [(3, 2), (4, 0)]);
}

/// The box that says why nothing runs stands under the last row of the text, and the count of
/// the run that the text shows stands on the last row of the pane. The count is that of the
/// records, which the one row of the result was made from.
///
/// No line offers the comparison, since the fix key repairs the refusal there.
#[test]
fn a_refusal_box_stands_over_the_skipped_count() {
    let h = refused_over_a_count(12);

    assert_eq!(
        (under_text(&h), focused_editor(&h).foot_rows),
        (
            [
                "",
                "  \u{25cf} E-provenance on set after aggregate: an aggregate has no single \
                 origin. Drill in first (\u{21b5}), then edit the records.",
                "",
                SKIPS_FOOT[0],
            ]
            .map(String::from)
            .to_vec(),
            3,
        ),
    );
}

/// The box stands alone where the text would keep fewer than three rows over both, since it
/// says why nothing ran.
#[test]
fn the_skipped_count_yields_to_a_refusal_box() {
    let h = refused_over_a_count(10);
    let rows = pane_rows(&h, focused_area(&h).height);
    let counts = rows.iter().filter(|row| row.contains("skipped"));

    assert_eq!((focused_editor(&h).foot_rows, counts.count()), (2, 0));
}

/// The table of a `flatten` starts under the head and ends over the foot.
#[test]
fn a_flatten_table_keeps_the_skipped_count() {
    let h = hosted_in_cells(80, SKIPS_ITEMS);
    let header = pane_rows(&h, focused_editor(&h).head_rows + 1).pop();
    let more = "  \u{22ef} 1 more row \u{b7} parent fields sit beside each item \u{b7} cells stay \
                editable: ea\u{2026}";

    assert_eq!(
        (header.as_deref(), last_rows(&h, 3)),
        (
            Some(" order_id  status  customer.name  customer.tier  items.sku  items.qty  coupon"),
            [more, SKIPS_FOOT[0], SKIPS_FOOT[1]]
                .map(String::from)
                .to_vec(),
        ),
    );
}

/// A pixel pane too short for a whole `flatten` table shows fewer of its rows, and its last line
/// ends over the rule of the foot.
#[test]
fn a_short_flatten_table_ends_over_the_foot() {
    let mut h = hosted_in_pixels(SKIPS_ITEMS);
    h.resize(120, 16);
    h.snapshot();
    let (rule, ..) = foot_rules(&h).swap_remove(0);
    let last = (0..rule + 5).rfind(|&top| !row_words(&h, top).is_empty());

    assert_eq!(last.map(|top| top + 18 <= rule), Some(true));
}

/// The foot fades with its pane, the rule over it included. The window is wide enough for
/// half of it to show the whole of each line.
#[test]
fn an_unfocused_foot_fades_with_its_pane() {
    let mut h = hosted_in_pixels_of(160, SKIPS);
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    let (rule, ..) = foot_rules(&h).swap_remove(0);
    let inks = |h: &TestHarness| -> Vec<[u8; 3]> {
        let words = [rule + 5, rule + 23].map(|top| row_words(h, top)).concat();
        let rules = bars_in(h, rule..rule + 1).into_iter().map(|bar| bar.4);
        rules
            .chain(words.into_iter().map(|(.., ink)| ink))
            .collect()
    };
    let bright = inks(&h);
    h.type_action("SplitRight()");
    h.snapshot();

    assert_eq!(inks(&h), bright.into_iter().map(faded).collect::<Vec<_>>());
}

/// The foot under a result that a parse refusal dims stands at full strength, as the head does.
#[test]
fn the_foot_of_a_kept_result_keeps_its_strength() {
    let inks = |mut h: TestHarness| {
        h.stoat.settings.ui_inactive_dim = Some(0.5);
        refuse(&mut h);
        let area = focused_area(&h);
        [area.x + 4, area.x + 16].map(|x| h.rendered_buffer()[(x, area.bottom() - 1)].fg)
    };

    let kept = [SKIPS, SKIPS_ITEMS].map(|query| inks(hosted_in_cells(80, query)));
    assert_eq!(kept, [[TEXT, WARNING].map(rgb); 2]);
}

/// The rows of a large file arrive ahead of its document, and what their run skipped counts once
/// that document is in. The pane repaints for its foot then, though nothing else in it moves, so
/// the frame shows what a fresh paint of the pane would.
#[test]
fn a_foot_that_lands_after_its_rows_repaints_the_pane() {
    let mut h = hosted_in_cells(80, SKIPS_COUNTED);
    h.stoat.scan_limits.stream_bytes = 0;
    h.hold_blocking();
    rewrite(&h, "\"59.00\"", "9.00");
    h.settle();
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.run_held_blocking();
    h.run_until_parked();
    table::pump_tables(&mut h.stoat);
    frame(&mut h);
    let streamed = frame(&mut h);

    h.settle();
    let landed = frame(&mut h);
    h.stoat.surface.pane_cache.clear();

    assert_eq!((landed != streamed, landed == frame(&mut h)), (true, true));
}

/// The words of a line that stands `top` px down the pane, from 40 px into the head at the Ui
/// size, then the label of its chip `fix`, as [`row_words`] reads them there, and the box of
/// the chip as [`bars_in`] reads it. A blank word draws nothing.
fn fixed_line(
    h: &TestHarness,
    top: i32,
    words: &[(&str, [u8; 3])],
    fix: &str,
) -> (Vec<(i16, String, [u8; 3])>, HeadBar) {
    let [ui, small] = [TypeRole::Ui, TypeRole::Small].map(|role| h.stoat.theme.type_scale(role));
    let chars: usize = words.iter().map(|(text, _)| text.chars().count()).sum();
    let left = M1.px_cols(40) as i16 + advance(chars + 2, ui);
    let width = advance(fix.chars().count(), small) as u16 + M1.cols(10);

    let label = (left + M1.cols(5) as i16, fix.to_string(), FIX_LABEL);
    let mut line = edge_to_edge(h, 40, words);
    line.retain(|(_, text, _)| !text.trim().is_empty());
    line.push(label);
    (line, (top + 2, 14, left, width, FIX_BOX, 4, 0))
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

/// The words of a line of the steps that reads `step`, from 40 px into `h`'s focused pane at the
/// Ui size, and then `count` in its color, which ends `end` px into the pane, as [`row_words`]
/// reads them.
fn step_line(
    h: &TestHarness,
    step: &str,
    (count, ink): (&str, [u8; 3]),
    end: u32,
) -> Vec<(i16, String, [u8; 3])> {
    let ui = h.stoat.theme.type_scale(TypeRole::Ui);
    let at = M1.px_cols(end) as i16 - advance(count.chars().count(), ui);
    let mut line = edge_to_edge(h, 40, &[(step, TEXT_DIM)]);
    line.push((at, count.to_string(), ink));
    line
}

/// The row that a cell terminal writes for [`NONE_CLOSING`].
fn none_closing_row() -> String {
    format!("    {}", NONE_CLOSING.map(|(text, _)| text).concat())
}

/// The first line of the block under [`NULL_COUPON`] where it keeps `matched` orders and leaves
/// out one without the key, as [`row_words`] reads it.
fn no_coupon_line(h: &TestHarness, matched: &str) -> Vec<(i16, String, [u8; 3])> {
    let words = [
        (matched, TEXT),
        (" matched (null) \u{b7} ", TEXT_DIM),
        ("1 record has no coupon at all", WARNING),
        (" and is not null", TEXT_DIM),
    ];
    edge_to_edge(h, 40, &words)
}

/// `query` over [`ORDERS_JSON`] as [`hosted_in_pixels`] shows it, once its run has sent
/// `warning`, which a real run sends only over a file of many records.
fn warned(query: &str, warning: Diagnostic) -> TestHarness {
    let mut h = hosted_in_pixels(query);
    let ws = h.stoat.active_workspace_mut();
    let id = table::query_table_id(ws).expect("a hosted query");
    ws.tables[id].result.warnings.push(warning);
    h.snapshot();
    h
}

/// What a run of [`DESCENT`] over 200,000 records warns of. Its fix has an edit where `writes`.
fn descent(writes: bool) -> Diagnostic {
    let bound = TextEdit {
        range: 2..2,
        text: " depth:1..3".to_string(),
    };
    let message = "unbounded ** reads every level of 200,000 records";
    Diagnostic::new(Code::DescentScan, Span::new(0, 9), message)
        .with_fix("add depth:1..3", writes.then_some(bound))
}

/// `h` with [`ASSIGNS`] in place of the query whose result it shows, and what that result
/// shows once it fades by half, which is the fade of an unfocused pane there.
fn kept(mut h: TestHarness) -> (TestHarness, ShownText) {
    h.stoat.settings.ui_inactive_dim = Some(0.5);
    h.snapshot();
    let dimmed = shown_text(&mut h).faded();
    refuse(&mut h);
    (h, dimmed)
}

/// Hosts [`ASSIGNS`] over `h`'s text and gives the keys back to the text.
fn refuse(h: &mut TestHarness) {
    host_query(h, ASSIGNS);
    h.type_keys("Tab");
    h.snapshot();
}

/// `h`, which hosts [`SHIPPED`], once the first order its preview writes to is held.
fn stale(h: TestHarness) -> TestHarness {
    outrun(h, "\"paid\"", "\"held\"")
}

/// `h` once the first `was` of its file reads `now` under the preview of its hosted query, and
/// once `Enter` over the preview is refused for it. The keys stay in the query.
fn outrun(mut h: TestHarness, was: &str, now: &str) -> TestHarness {
    h.type_keys("space T q");
    rewrite(&h, was, now);
    h.type_keys("Enter");
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.settle();
    h.snapshot();
    h
}

/// Writes `now` over the first `was` of the file that the query with the keys reads.
fn rewrite(h: &TestHarness, was: &str, now: &str) {
    let ws = h.stoat.active_workspace();
    let table = &ws.tables[table::query_table_id(ws).expect("a hosted query")];
    let file = table.source.buffer().and_then(|file| ws.buffers.get(file));
    let file = file.expect("the file");
    let mut file = file.write().expect("poisoned");
    let start = file.rope().to_string().find(was).expect("a value");
    file.edit(start..start + was.len(), now);
}

/// `h` once its file lost the bracket that closes it and the query with the keys ran over what is
/// left, which does not read.
fn unreadable(mut h: TestHarness) -> TestHarness {
    rewrite(&h, "\n]", "\n");
    h.snapshot();
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.settle();
    h.snapshot();
    h
}

/// Starts the run of the query with the keys over an edited file, types a blank after the query
/// while the run is out, and paints frames until one repeats. The run stays out until
/// [`end_run`].
fn outgrow_run(h: &mut TestHarness) {
    h.settle();

    // The run waits for the parse of the text, so the pool holds again once that ends.
    h.hold_blocking();
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.run_held_blocking();
    h.hold_blocking();

    h.type_keys("A");
    h.type_text(" ");
    h.type_keys("Escape");
    h.snapshot();
    h.snapshot();
}

/// Ends the run that [`outgrow_run`] holds out, and paints a frame.
fn end_run(h: &mut TestHarness) {
    h.run_held_blocking();
    h.settle();
    h.snapshot();
}

/// The file `orders.json` that holds `text`, once each of `queries` ran over it in turn, as
/// [`after_over`] shows it.
fn after(text: &str, queries: &[&str]) -> TestHarness {
    after_over("orders.json", text.as_bytes(), queries)
}

/// The file `name` that holds `bytes` as [`in_cells`] shows it, once each of `queries` ran over
/// it in turn. The keys stay in the query.
fn after_over(name: &str, bytes: &[u8], queries: &[&str]) -> TestHarness {
    let mut h = in_cells(name, bytes);
    for query in queries {
        host_query(&mut h, query);
    }
    h
}

/// [`ORDERS_JSON`] as [`after`] shows it once `query` ran over it, in a folder that also holds
/// the file `name` with `text`.
fn beside((name, text): (&str, &str), query: &str) -> TestHarness {
    let mut h = in_cells("orders.json", ORDERS_JSON.as_bytes());
    h.write_file(name, text);
    host_query(&mut h, query);
    h
}

/// The file `name` that holds `bytes` in a cell terminal wide enough for a whole chip row, in a
/// workspace rooted at the file's folder.
fn in_cells(name: &str, bytes: &[u8]) -> TestHarness {
    let mut h = in_pixels(240, name, bytes);
    h.stoat.stoatty = false;
    h.stoat.active_workspace_mut().git_root = "/test".into();
    h
}

/// The keys that the chip row over `h`'s query gives after its rule.
fn keys(h: &TestHarness) -> String {
    let rows = pane_rows(h, focused_editor(h).head_rows);
    let closing = rows.iter().find_map(|row| row.split_once("\u{2502} "));
    closing.expect("keys after a rule").1.to_string()
}

/// The [`keys`] over `h`'s query, and the status that `Enter` then sets.
fn offered(mut h: TestHarness) -> (String, Option<String>) {
    let keys = keys(&h);
    h.type_keys("Enter");
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.settle();
    (keys, h.stoat.pending_message.clone())
}

/// The words of the chip row of `h`'s head under a query of `lines` lines, left to right.
fn chip_words(h: &TestHarness, lines: i32) -> Vec<String> {
    let words = row_words(h, 13 + 18 * lines).into_iter();
    words.map(|(_, text, _)| text).collect()
}

/// The result of [`SKIPS_COUNTED`] in a cell window `rows` rows tall, under the refusal of a
/// `set` that cannot write to it.
fn refused_over_a_count(rows: u16) -> TestHarness {
    let mut h = hosted_in_cells(140, SKIPS_COUNTED);
    h.resize(140, rows);
    host_query(&mut h, &format!("{SKIPS_COUNTED}\nset {{orders = 0}}"));
    h.type_keys("Tab");
    h.snapshot();
    h
}

/// The rules of `h`'s focused pane whose tops stand in `tops`, as [`bars_in`] reads them. A
/// guide line stands upright in their color.
fn rules_in(h: &TestHarness, tops: Range<i32>) -> Vec<HeadBar> {
    let bars = bars_in(h, tops).into_iter();
    bars.filter(|bar| bar.1 == 1 && bar.4 == STRIP_RULE)
        .collect()
}

/// The [`rules_in`] of `h`'s focused pane under its head.
fn foot_rules(h: &TestHarness) -> Vec<HeadBar> {
    let end = i32::from(focused_area(h).height) * 18;
    rules_in(h, i32::from(focused_editor(h).head_px)..end)
}

/// `runs` edge to edge from 40 px into `h`'s focused pane, as [`row_words`] reads a line of the
/// foot. A blank one draws nothing.
fn foot_line(h: &TestHarness, runs: &[(&str, [u8; 3])]) -> Vec<(i16, String, [u8; 3])> {
    let mut line = edge_to_edge(h, 40, runs);
    line.retain(|(_, text, _)| !text.trim().is_empty());
    line
}

/// The last `count` rows of `h`'s focused pane, as [`pane_rows`] reads them.
fn last_rows(h: &TestHarness, count: u16) -> Vec<String> {
    let rows = focused_area(h).height;
    pane_rows(h, rows).split_off(usize::from(rows - count))
}

/// The cells and the scene of `h`'s next frame.
fn frame(h: &mut TestHarness) -> (Buffer, Vec<u8>) {
    (h.stoat.render(), h.stoat.surface.apc_scene.all_bytes())
}

/// The text under the head of `h`'s focused pane.
fn shown_text(h: &mut TestHarness) -> ShownText {
    let buf = h.stoat.render();
    let (editor, area) = (focused_editor(h), focused_area(h));
    let rows = area.top() + editor.head_rows..area.bottom();
    let cells = rows
        .take(8)
        .flat_map(|y| (area.left()..area.right()).map(move |x| (x, y)))
        .map(|at| (buf[at].symbol().to_string(), buf[at].fg, buf[at].bg));

    let foot = i32::from(editor.head_px);
    let end = (foot + 8 * 18).min(i32::from(area.height) * 18);
    let scene = placed(h).into_iter().filter_map(|(nudge, command)| {
        let (row, command) = match command {
            Command::Bar(bar) => (bar.y, Command::Bar(BarCommand { y: 0, ..bar })),
            Command::TextRun(run) => (run.row, Command::TextRun(TextRunCommand { row: 0, ..run })),
            _ => return None,
        };
        let top = pane_px(area, row, nudge);
        (foot..end).contains(&top).then_some((top - foot, command))
    });

    ShownText {
        cells: cells.collect(),
        scene: scene.collect(),
    }
}

/// `command` with each color of a bar or a text run as a pane that fades by half draws it.
fn faded_command(command: Command) -> Command {
    match command {
        Command::Bar(bar) => Command::Bar(BarCommand {
            color: faded(bar.color),
            hatch: bar.hatch.map(faded),
            ..bar
        }),
        Command::TextRun(run) => Command::TextRun(TextRunCommand {
            color: faded(run.color),
            bg: run.bg.map(faded),
            ..run
        }),
        command => command,
    }
}

/// The color of the brace that opens the first record in `h`'s frame.
fn brace(h: &TestHarness) -> Color {
    inks(h, "{\"order")[0].1
}

/// The bars 2 px wide at the left side of a head under its query of one line, as [`bars_in`]
/// reads them, in the pane that starts `above` px over `h`'s focused one.
fn edges(h: &TestHarness, above: i32) -> Vec<HeadBar> {
    bars_in(h, 26 - above..90 - above)
        .into_iter()
        .filter(|bar| bar.2 == 0 && bar.3 == M1.cols(2))
        .map(|bar| (bar.0 + above, bar.1, bar.2, bar.3, bar.4, bar.5, bar.6))
        .collect()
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
