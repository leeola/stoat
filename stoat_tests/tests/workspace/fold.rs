use crate::agent_goto::goto;
use crossterm::event::{Event, KeyCode, MouseButton, MouseEventKind};
use std::{
    ops::Range,
    path::{Path, PathBuf},
};
use stoat::{
    EventLoop,
    action_handlers::{self, lsp},
    app::{self, UpdateEffect},
    buffer::BufferId,
    data_view::Presentation,
    display_map::{Crease, CreaseId, FoldPlaceholder, InlayPoint, PreviewPart, PreviewText},
    editor_state::ScrollGlide,
    editor_view,
    host::ShellOutput,
    table::TABLE_RUN_DEBOUNCE,
    test_fixture::mouse_event,
    test_harness::{TestHarness, editor, keys},
    workspace::diff,
};
use stoat_action::{FocusLeft, ShowText, TableView};
use stoat_config::LineNumbers;
use stoat_text::{Bias, Point};

/// Five lines whose two blocks nest, the inner one from `  b {` to its `  }`.
const NESTED: &str = "a {\n  b {\n    c\n  }\n}";

/// Four orders, the third spread over a line per key as the StructText board
/// draws its records, with a record after it.
const ORDERS: &str = "[\n  {\"order_id\": 10241},\n  {\"order_id\": 10242},\n  {\n    \
                      \"order_id\": 10243,\n    \"status\": \"paid\",\n    \"customer\": \
                      \"Kai\",\n    \"items\": 3,\n    \"coupon\": null,\n    \"total\": \
                      77.5,\n    \"placed\": \"2026-12-01\"\n  },\n  {\"order_id\": 10244}\n]";

/// [`ORDERS`] with its third record folded.
const ORDERS_THIRD_FOLDED: &str = "[\n  {\"order_id\": 10241},\n  {\"order_id\": 10242},\n  { \
                                   $[2] \u{b7} 7 keys },\n  {\"order_id\": 10244}\n]";

/// An order whose tags list spans lines.
const TAGGED: &str = "{\n  \"tags\": [\n    \"gift\",\n    \"vip\"\n  ]\n}";

/// A list of two records, each over three lines.
const TWO_RECORDS: &str = "[\n  {\n    \"a\": 1\n  },\n  {\n    \"b\": 2\n  }\n]";

/// A record `m` that a fold hides from the middle of one line to the middle of
/// the next, so its row draws text on both sides of the label.
const MIXED: &str = "{\n  \"m\": {\"n\": 1,\n    \"o\": 2}, \"z\": 3\n}";

/// A block around two more, the first holding `cat` and the second named `car`,
/// with a line after it.
const TWO_BLOCKS: &str = "a {\n  b {\n    cat\n  }\n  car {\n    e\n  }\n}\nz";

/// The size notes Data View draws for [`ORDERS`], the array's and then each
/// record's, in line order.
const ORDERS_NOTES: [&str; 5] = [
    "array \u{b7} 4 objects",
    "$[0] \u{b7} 1 key",
    "$[1] \u{b7} 1 key",
    "$[2] \u{b7} 7 keys",
    "$[3] \u{b7} 1 key",
];

#[test]
fn the_fold_key_hides_the_rows_of_the_innermost_crease_and_shows_them_again() {
    let mut h = open_with_creases(NESTED, &[(0, 4), (1, 3)]);
    h.type_keys("j j z a");
    let folded = (shown(&mut h), editor::focused_cursor_point(&mut h.stoat));
    h.type_keys("z a");
    let unfolded = (shown(&mut h), editor::focused_cursor_point(&mut h.stoat));

    assert_eq!(
        [folded, unfolded],
        [
            (lines("a {\n  b {<1-3>\n}"), Point::new(1, 5)),
            (lines(NESTED), Point::new(1, 5)),
        ]
    );
}

#[test]
fn the_fold_key_with_no_crease_sets_a_status() {
    let mut h = open_with_creases(NESTED, &[(0, 1), (3, 4)]);
    h.type_keys("j j z a");
    let status = h.stoat.pending_message.clone();

    assert_eq!(
        (status.as_deref(), shown(&mut h)),
        (Some("no fold here"), lines(NESTED))
    );
}

#[test]
fn unfolding_a_fold_keeps_the_folds_inside_it() {
    let mut h = open_with_creases(NESTED, &[(0, 4), (1, 3)]);
    h.type_keys("j j z a k z a");
    let outer_folded = shown(&mut h);
    h.type_keys("z a");

    assert_eq!(
        [outer_folded, shown(&mut h)],
        [lines("a {<0-4>"), lines("a {\n  b {<1-3>\n}")]
    );
}

#[test]
fn of_two_creases_with_one_start_the_fold_key_folds_the_shorter() {
    let mut h = open_with_creases(NESTED, &[(1, 2), (1, 3)]);
    h.type_keys("j j z a");

    assert_eq!(shown(&mut h), lines("a {\n  b {<1-2>\n  }\n}"));
}

/// The cursor on the empty row a fold ends on stays there, drawn after the
/// placeholder, and the key unfolds from it.
#[test]
fn the_fold_key_unfolds_from_the_empty_row_a_fold_ends_on() {
    let text = "a {\n  b\n\n}";
    let mut h = open_with_creases(text, &[(0, 2)]);
    h.type_keys("j j z a");
    let folded = (shown(&mut h), editor::focused_cursor_point(&mut h.stoat));
    h.type_keys("z a");

    assert_eq!(
        (folded, shown(&mut h)),
        ((lines("a {<0-2>\n}"), Point::new(2, 0)), lines(text))
    );
}

#[test]
fn a_folded_record_reads_its_path_and_key_count_between_its_braces() {
    let mut h = open_data("orders.json", ORDERS);
    h.type_keys("j j j j z a");

    assert_eq!(shown(&mut h), third_folded());
}

/// An edit inside a folded array, as another view of the file makes one,
/// keeps the fold, and the fold reads the count of the parse that follows in
/// place of the count it read.
#[test]
fn an_edit_inside_a_folded_array_keeps_the_fold_and_updates_its_count() {
    let mut h = open_data("order.json", TAGGED);
    let buffer = focused_buffer(&h);
    h.type_keys("j j z a");
    let folded = (shown(&mut h), data_folds(&mut h, buffer));
    add_a_tag(&mut h);

    assert_eq!(
        [folded, (shown(&mut h), data_folds(&mut h, buffer))],
        [
            (tags_folded("2 items"), (2, 1)),
            (tags_folded("3 items"), (2, 1)),
        ]
    );
}

/// A blank typed between the bracket and the fold stays in front of the fold
/// when the fold takes its fresh count.
#[test]
fn a_fold_behind_a_typed_blank_takes_its_count_and_leaves_the_blank() {
    let mut h = open_data("order.json", TAGGED);
    h.type_keys("j j z a i space Escape");
    let gift = TAGGED.find("\"gift\"").expect("in the text") + 1;
    insert(&mut h, gift, "\"new\",\n    ");
    h.settle();
    h.advance_clock(TABLE_RUN_DEBOUNCE);

    assert_eq!(
        shown(&mut h),
        noted(
            "{\n  \"tags\": [  3 items ]\n}",
            &[0, 1],
            &["object \u{b7} 1 key", "3 items"],
        ),
    );
}

/// A cursor in front of a folded container's label pairs as at the end of the text, since
/// the reader does not see the quote that the hidden text starts with. No quote typed there
/// steps over it, Backspace leaves it, and Enter does not take it for a closer.
///
/// On the label itself, a quote and the Backspace after it leave the text as it was.
#[test]
fn typing_at_a_label_leaves_the_hidden_text_alone() {
    let text = "{\n  \"m\": {\"n\": 1,\n    \"o\": 2}\n}";
    let typed = [
        "a \"",
        "a \" x \" : 2 ,",
        "a \" \" Backspace Backspace",
        "a \" Delete Enter",
        "l a \" Backspace",
    ]
    .map(|keys| {
        let mut h = open_data("order.json", text);
        h.type_keys(&format!("j 7 l z a {keys}"));
        h.focused_buffer_text()
    });

    assert_eq!(
        typed,
        ["\"\"", "\"x\":2,", "", "\"\n    ", ""]
            .map(|ahead| text.replace("{\"n\"", &format!("{{{ahead}\"n\""))),
    );
}

/// The first step onto a label leaves its fold, since text typed there goes in
/// front of the fold. A key that takes the cursor into the hidden text opens
/// the fold, and it stays open once the cursor leaves it.
#[test]
fn a_fold_opens_for_a_cursor_in_its_text_and_not_for_one_on_its_label() {
    let inside = ["l l", "l l g g", "l a", "g l", "3 g g", "/ o enter"];

    assert_eq!(mixed_after("l"), folded_around(MIXED));
    assert_eq!(inside.map(mixed_after), inside.map(|_| shown_whole(MIXED)));
}

/// An edit of the text under a label opens its fold, from on the label, from
/// either side of it, and from further off where it reaches the hidden text.
#[test]
fn an_edit_into_the_text_under_a_label_opens_its_fold() {
    let edits = [
        ("l d", "\"n\"", "n\""),
        ("l i delete", "\"n\"", "n\""),
        ("1 9 l i backspace", "2}", "}"),
        ("1 9 l i ctrl-u", "\"o\": 2}", "}"),
        ("g h i ctrl-k", "  \"m\": {\"n\": 1,", ""),
        ("g h alt-j", ",\n   ", ","),
    ];

    assert_eq!(
        edits.map(|(keys, ..)| mixed_after(keys)),
        edits.map(|(_, taken, left)| shown_whole(&MIXED.replace(taken, left))),
    );
}

/// A command piped over text under a label opens its fold as an edit by hand
/// does, since the prompt leaves the pane its editor.
#[test]
fn a_pipe_over_the_text_under_a_label_opens_its_fold() {
    let mut h = open_data("order.json", MIXED);
    h.fake_shell.set_response(
        "cat",
        ShellOutput {
            stdout: b"N".to_vec(),
            stderr: Vec::new(),
            exit_code: 0,
        },
    );
    h.type_keys("j 7 l z a l | c a t enter");

    let piped = (h.focused_buffer_text(), display_lines(&mut h));
    assert_eq!(piped, shown_whole(&MIXED.replace("\"n\"", "Nn\"")));
}

/// An undo from elsewhere in the file puts the cursor on the label, so the text
/// that it brings back shows.
#[test]
fn an_undo_into_the_text_under_a_label_opens_its_fold_from_afar() {
    let text = "{\n  \"m\": [1,\n    2], \"z\": 3\n}";
    let mut h = open_data("order.json", text);
    h.type_keys("j 8 l r 5");
    h.settle();
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.type_keys("h z a g g");
    let folded = display_lines(&mut h);
    h.type_keys("u");

    assert_eq!(
        (folded, h.focused_buffer_text(), display_lines(&mut h)),
        (
            lines("{\n  \"m\": [ 2 items ], \"z\": 3\n}"),
            text.to_owned(),
            lines(text),
        ),
    );
}

/// A fold that opens above the cursor moves the cursor's row down, and the view
/// goes with it. It does so for a key that leaves the cursor on its byte, and
/// for a prompt whose first letter lands the preview.
#[test]
fn a_fold_that_opens_above_the_cursor_takes_the_view_along() {
    let members: String = (0..200)
        .map(|n| format!("    \"k{n}\": {n},\n").replace("k180", "x180"))
        .collect();
    let text = format!(
        "{{\n  \"m\": {{\n{}\n  }}\n}}",
        members.trim_end_matches(",\n")
    );
    let below = [
        ("j z a f } ; i", "backspace", 202),
        ("j z a f } l", "x", 202),
        ("j z a f } l", "X", 202),
        ("2 0 2 g g v j 2 l z a", "~", 202),
        ("j z a g g /", "x", 182),
        ("j z a % s", "x", 182),
    ];

    let shown = below.map(|(folding, opening, _)| {
        let mut h = open_data("order.json", &text);
        h.type_keys(folding);
        let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
        editor.scroll_row = 0;
        h.snapshot();
        h.type_keys(opening);
        h.snapshot();

        let cursor = editor::focused_cursor_point(&mut h.stoat);
        let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
        let row = editor.display_map.snapshot().buffer_to_display(cursor).row;
        let rows = editor.viewport_rows.expect("a painted editor");
        (
            row,
            row.checked_sub(editor.scroll_row)
                .is_some_and(|down| down < rows),
        )
    });
    assert_eq!(shown, below.map(|(.., row)| (row, true)));
}

/// Text typed on either side of a label stays outside the fold, and an edit
/// elsewhere on its row leaves its text alone. The fold key folds again from
/// inside. An edit that takes the hidden text whole leaves nothing to show, and
/// its undo brings the fold back.
#[test]
fn a_fold_stays_while_the_keys_stay_off_its_text() {
    let kept = [
        ("a space", "{\"n\"", "{ \"n\""),
        ("1 9 l i space", "2}", "2 }"),
        ("g h d", "  \"m\"", " \"m\""),
        ("l l z a", "", ""),
        ("f } d u", "", ""),
        ("1 9 l T { d u", "", ""),
    ];

    assert_eq!(
        kept.map(|(keys, ..)| mixed_after(keys)),
        kept.map(|(_, taken, left)| folded_around(&MIXED.replace(taken, left))),
    );
}

/// Another pane over the same file has folds of its own, so an edit there of
/// the text this pane folds leaves the fold of this pane.
#[test]
fn an_edit_in_a_second_pane_leaves_the_fold_of_the_first() {
    let mut h = open_data("records.json", TWO_RECORDS);
    h.type_keys("j 2 l z a l");
    h.type_action("SplitRight()");
    h.type_keys("3 g g d");
    h.type_action("FocusLeft()");
    h.type_keys("h l");

    let edited = TWO_RECORDS.replace("    \"a\"", "   \"a\"");
    let folded = "[\n  { $[0] \u{b7} 1 key },\n  {\n    \"b\": 2\n  }\n]";
    assert_eq!(
        (h.focused_buffer_text(), display_lines(&mut h)),
        (edited, lines(folded)),
    );
}

/// An applied `set` writes into many records at once, so it opens none of the
/// ones the reader folded, not even one whose label the cursor stands on. Its
/// undo in the text puts the cursor back on that label, and opens that one
/// alone.
#[test]
fn an_applied_set_leaves_the_folded_records_folded() {
    let mut h = open_data("records.json", TWO_RECORDS);
    h.type_keys("j z a j z a k 3 l space T q i");
    h.type_text("set many:true {a = 5}");
    h.type_keys("escape");
    for _ in 0..2 {
        h.settle();
        h.advance_clock(TABLE_RUN_DEBOUNCE);
    }
    h.type_keys("enter");

    let written = (h.focused_buffer_text(), display_lines(&mut h));
    h.type_keys("escape u");
    let undone = (h.focused_buffer_text(), display_lines(&mut h));

    let first = "  {\n    \"a\": 1\n  }";
    let rows = |first: &str| lines(&format!("[\n{first},\n  {{ $[1] \u{b7} 1 key }}\n]"));
    assert_eq!(
        (written.0.matches("\"a\": 5").count(), written.1, undone),
        (
            2,
            rows("  { $[0] \u{b7} 1 key }"),
            (TWO_RECORDS.to_owned(), rows(first)),
        ),
    );
}

/// A value that a preview draws in place of the text is no fold the reader
/// made, so a cursor in it leaves it.
#[test]
fn a_cursor_in_a_previewed_value_leaves_the_preview() {
    let mut h = open_data("pair.json", "[1234,\n 2]");
    let five = PreviewText::new([("5", PreviewPart::Number)]);
    app::focused_editor_mut(&mut h.stoat)
        .expect("an editor")
        .set_value_previews(vec![(1..5, five)]);
    h.type_keys("3 l");

    assert_eq!(display_lines(&mut h), ["[5,", " 2]"]);
}

/// `x` takes whole lines, and the row of a folded container draws several as
/// one. So the fold opens and shows the line that `x` took, from in front of
/// the label and from behind it. It opens too where `Alt-x` cuts a selection
/// down to some of its lines. Lines that hold the container whole leave it.
#[test]
fn a_line_selection_opens_the_fold_it_takes_a_part_of() {
    let keys = ["x", "X", "f ] ; x", "v f ] alt-; alt-x", "f ] x"];
    let selected = keys.map(|keys| {
        let mut h = open_data("order.json", TAGGED);
        h.type_keys(&format!("j z a {keys}"));
        (display_lines(&mut h), editor::selection_spans(&mut h.stoat))
    });

    let (first, last) = ((2, 14, false), (36, 40, false));
    let folded = lines("{\n  \"tags\": [ 2 items ]\n}");
    assert_eq!(
        selected,
        [
            (lines(TAGGED), vec![first]),
            (lines(TAGGED), vec![first]),
            (lines(TAGGED), vec![last]),
            (lines(TAGGED), vec![(2, 36, true)]),
            (folded, vec![(2, 40, false)]),
        ],
    );
}

/// A selection grown down over folded rows leaves each fold whose label its
/// cursor crosses, so a reader selects the rows as they are drawn.
#[test]
fn a_selection_grown_onto_a_label_leaves_its_fold() {
    let mut h = open_data("orders.json", ORDERS);
    h.type_keys("3 j z a k 6 l v j");

    assert_eq!(
        (
            display_lines(&mut h),
            editor::focused_cursor_point(&mut h.stoat)
        ),
        (lines(ORDERS_THIRD_FOLDED), Point::new(3, 3)),
    );
}

/// Each cursor opens the folds over it, and with several cursors each opens its
/// own.
#[test]
fn every_cursor_opens_the_fold_over_it() {
    let mut h = open_data("records.json", TWO_RECORDS);
    h.type_keys("j z a j z a % s");
    h.type_text("\\{");
    h.type_keys("enter l");
    let on_the_labels = display_lines(&mut h);
    h.type_keys("l");

    assert_eq!(
        [on_the_labels, display_lines(&mut h)],
        [
            lines("[\n  { $[0] \u{b7} 1 key },\n  { $[1] \u{b7} 1 key }\n]"),
            lines(TWO_RECORDS),
        ],
    );
}

/// The preview of a search opens the folds over its match, at each level. The
/// next keystroke folds again the ones its match leaves. A pattern without a
/// match folds all of them again, and so does Escape. Enter keeps the ones over
/// its landing open. The preview of a regex selection does the same.
#[test]
fn a_prompts_preview_opens_the_folds_over_its_match_alone() {
    let shown = ["/", "% s"].map(|prompt| {
        let mut h = open_with_creases(TWO_BLOCKS, &[(0, 7), (1, 3), (4, 6)]);
        h.type_keys("j z a j z a g g z a");
        [
            format!("{prompt} c a"),
            "r".to_owned(),
            "x".to_owned(),
            "backspace".to_owned(),
            "escape".to_owned(),
            format!("{prompt} c a r enter"),
        ]
        .map(|keys| {
            h.type_keys(&keys);
            display_lines(&mut h)
        })
    });

    let folded = lines("a {<0-7>\nz");
    let outer_open = lines("a {\n  b {<1-3>\n  car {<4-6>\n}\nz");
    let each = [
        lines("a {\n  b {\n    cat\n  }\n  car {<4-6>\n}\nz"),
        outer_open.clone(),
        folded.clone(),
        outer_open.clone(),
        folded,
        outer_open,
    ];
    assert_eq!(shown, [each.clone(), each]);
}

/// Keys that the program reads in one batch submit a pattern that no preview
/// has shown. The fold that the last preview opened folds again even so.
#[test]
fn a_submit_ahead_of_its_preview_folds_again_what_it_leaves() {
    let landed = ["/", "% s"].map(|prompt| {
        let mut h = open_with_creases(TWO_BLOCKS, &[(0, 7), (1, 3), (4, 6)]);
        h.type_keys(&format!("j z a j z a g g z a {prompt} c a"));
        for code in [KeyCode::Char('r'), KeyCode::Enter] {
            h.stoat.update(Event::Key(keys::key(code)));
        }
        display_lines(&mut h)
    });

    let outer_open = lines("a {\n  b {<1-3>\n  car {<4-6>\n}\nz");
    assert_eq!(landed, [outer_open.clone(), outer_open]);
}

/// A change of the folds wraps the whole file again, so a keystroke whose match
/// stays in the fold the preview opened changes none.
#[test]
fn a_preview_that_stays_in_an_opened_fold_changes_no_fold() {
    let mut h = open_data("records.json", &numbers(500));
    let versions = ["/ 4", "0", "0"].map(|keys| {
        h.type_keys(keys);
        let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
        editor.display_map.snapshot().version()
    });

    assert_eq!(versions, [versions[0]; 3]);
}

/// A match that ends on the first byte a fold hides, or behind the last one,
/// stands outside of it, so a fold that the preview opened folds again there.
#[test]
fn a_preview_folds_again_what_its_match_leaves_by_a_byte() {
    let left = [("/ \\ { \" n", "backspace"), ("/ 2", "}")].map(|(into, past)| {
        [into.to_owned(), format!("{into} {past}")].map(|keys| mixed_after(&keys))
    });
    assert_eq!(
        left,
        [(); 2].map(|_| [shown_whole(MIXED), folded_around(MIXED)])
    );
}

/// A prompt that closes over another file than the one its preview opened a
/// fold in puts no fold there.
#[test]
fn a_prompt_closed_over_another_file_folds_nothing_in_it() {
    let mut h = open_data("records.json", &numbers(500));
    h.type_keys("/ 4 0 0");
    let other = h.write_file("other.json", TWO_RECORDS);
    goto(&mut h, &other, "1");
    h.type_keys("escape");

    assert_eq!(display_lines(&mut h), lines(TWO_RECORDS));
}

/// A preview opens folds in the pane that its prompt opened over, so they fold
/// again there, whichever pane the prompt goes on or closes over.
#[test]
fn a_prompt_closed_over_another_pane_folds_again_what_it_opened() {
    let left = [
        ("/ 4 0 0", "escape"),
        ("/ 4 0 0", "0"),
        ("% s 4 0 0", "escape"),
    ];
    let left = left.map(|(keys, end)| {
        let mut h = open_data("records.json", &numbers(500));
        h.type_action("SplitRight()");
        h.type_keys(keys);
        let opened = tails(&mut h);

        action_handlers::dispatch(&mut h.stoat, &FocusLeft);
        h.type_keys(end);
        if end != "escape" {
            h.type_keys("escape");
        }
        let beside = tails(&mut h);
        h.type_action("FocusRight()");
        [opened, beside, tails(&mut h)]
    });
    let folded = vec![(500, 3)];
    assert_eq!(
        left,
        [(); 3].map(|()| [vec![], folded.clone(), folded.clone()])
    );
}

/// The ids of editors, buffers, and folds repeat across workspaces. So a key
/// that switches to another workspace opens nothing for the edits that its file
/// holds.
#[test]
fn a_switch_to_another_workspace_opens_no_fold_there() {
    let mut h = open_data("order.json", MIXED);
    h.type_keys("j 9 l r k h h z a");
    h.type_action("NewWorkspace()");
    let copy = h.write_file("copy.json", MIXED);
    h.open_file(&copy);
    h.settle();
    h.type_keys("j 7 l z a");
    h.type_action("SwitchWorkspace()");
    h.type_keys("enter");

    let shown = (h.focused_buffer_text(), display_lines(&mut h));
    let folded = lines("{\n  \"m\": { 2 keys }, \"z\": 3\n}");
    assert_eq!(shown, (MIXED.replace("\"n\"", "\"k\""), folded));
}

/// A list's tail opens whole for a cursor in it, and for an edit that joins its
/// first line onto the last one shown. A key that stays on the shown lines
/// leaves it, also one that takes the last of them whole.
#[test]
fn a_list_tail_opens_for_a_cursor_in_it_and_for_an_edit_into_it() {
    let after = |keys: &str| {
        let mut h = open_data("records.json", &numbers(500));
        h.type_keys(&format!("3 j {keys}"));
        tails(&mut h)
    };
    let opened = ["5 l", "x x", "8 g g", "A delete", "alt-j", "/ 4 0 0 enter"].map(after);
    let kept = ["4 l", "x", "x d", "A space", "j j", "/ 4 0 0 escape"].map(after);

    assert_eq!(
        (opened, kept),
        ([(); 6].map(|_| vec![]), [(); 6].map(|_| vec![(500, 3)]))
    );
}

/// A landing in a folded tail opens the tail ahead of the view, so the view
/// comes to rest where it does over the open list. The preview of a prompt, the
/// answer of a language server, and an agent's goto all land after a key.
#[test]
fn a_landing_in_a_folded_tail_rests_where_it_does_in_the_open_list() {
    let landings: [fn(&mut TestHarness, &Path); 4] = [
        |h, _| h.type_keys("/ 4 0 0"),
        |h, _| h.type_keys("% s 4 0 0"),
        |h, path| {
            let item = numbers(500).find("400").expect("in the list");
            lsp::apply_jump(&mut h.stoat, path, item, None);
        },
        |h, path| {
            goto(h, path, "401");
        },
    ];
    let landed = |opening: &str| {
        landings.map(|land| {
            let mut h = open_data("records.json", &numbers(500));
            h.type_keys(opening);
            h.snapshot();
            let path = editor::focused_buffer_path(&h.stoat);
            land(&mut h, &path);

            let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
            (editor.scroll_row, editor.display_map.line_count())
        })
    };

    let folded = landed("");
    assert_eq!(folded, landed("3 j z a g g"));
    assert_eq!(folded.map(|(row, _)| row > 380), [true; 4]);
}

/// An array's fold takes its fresh count alone, so the record folded around
/// it stays folded, and opening the record shows the array still folded.
#[test]
fn a_fold_inside_a_folded_record_takes_its_count_alone() {
    let mut h = open_data("order.json", TAGGED);
    h.type_keys("j j z a k z a");
    add_a_tag(&mut h);
    let outer = shown(&mut h);
    h.type_keys("z a");

    assert_eq!(
        [outer, shown(&mut h)],
        [
            noted("{ object \u{b7} 1 key }", &[0], &["object \u{b7} 1 key"]),
            tags_folded("3 items"),
        ]
    );
}

/// A file turned from Data View to Text opens its data folds and keeps no
/// fold range over its containers.
#[test]
fn a_file_turned_to_text_opens_its_data_folds() {
    let mut h = open_data("order.json", TAGGED);
    h.type_keys("j j z a");
    action_handlers::dispatch(&mut h.stoat, &ShowText);
    h.settle();
    let opened = shown(&mut h);
    h.type_keys("z a");

    assert_eq!(
        (opened, h.stoat.pending_message.as_deref()),
        (lines(TAGGED), Some("no fold here"))
    );
}

/// A file turned to Text while a table still reads it opens its data folds
/// too, and its editor keeps no fold range over its containers.
#[test]
fn a_tabled_file_turned_to_text_opens_its_data_folds() {
    let mut h = open_data("order.json", TAGGED);
    h.type_keys("j j z a");
    let buffer = focused_buffer(&h);
    action_handlers::dispatch(&mut h.stoat, &TableView);
    h.settle();
    let held = data_folds(&mut h, buffer);
    h.stoat
        .active_workspace_mut()
        .buffers
        .set_presentation(buffer, Some(Presentation::Text));
    h.settle();

    assert_eq!([held, data_folds(&mut h, buffer)], [(2, 1), (0, 0)]);
}

/// A parse whose fold ranges and labels match the last one's, as after an
/// edit inside a string, leaves the file's creases standing.
#[test]
fn a_parse_with_the_same_fold_ranges_keeps_the_creases() {
    let mut h = open_data("order.json", TAGGED);
    let buffer = focused_buffer(&h);
    let before = crease_ids(&mut h);
    insert(&mut h, TAGGED.find("gift").expect("in the text"), "x");
    h.settle();
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    let landed = {
        let ws = h.stoat.active_workspace();
        let version = ws
            .buffers
            .get(buffer)
            .map(|source| source.read().expect("buffer poisoned").version());
        ws.structured.latest(buffer).map(|(parsed, _)| *parsed) == version
    };

    assert_eq!(
        (before.len(), crease_ids(&mut h), landed),
        (2, before, true)
    );
}

/// A press on the arrow lane of the third record's line folds the record, a
/// second press opens it, and neither moves the cursor. Each press asks for a
/// frame. The lane is two cells wide, and the first press takes the one left
/// of the arrow.
#[test]
fn a_press_on_the_arrow_folds_the_line_and_a_second_press_opens_it() {
    let mut h = open_data("orders.json", ORDERS);
    let effect = press(&mut h, 4, 3);
    let folded = (
        effect,
        shown(&mut h),
        editor::focused_cursor_point(&mut h.stoat),
    );
    let effect = press(&mut h, 5, 3);

    assert_eq!(
        [
            folded,
            (
                effect,
                shown(&mut h),
                editor::focused_cursor_point(&mut h.stoat)
            )
        ],
        [
            (UpdateEffect::Redraw, third_folded(), Point::zero()),
            (UpdateEffect::Redraw, orders(), Point::zero()),
        ]
    );
}

/// A press on the number of a line with an arrow places the cursor on the
/// line, as a press on any gutter cell does.
#[test]
fn a_press_on_the_number_does_not_fold() {
    let mut h = open_data("orders.json", ORDERS);
    press(&mut h, 3, 3);

    assert_eq!(
        (shown(&mut h), editor::focused_cursor_point(&mut h.stoat)),
        (orders(), Point::new(3, 0))
    );
}

/// A press on the arrow lane beside a line inside a record, which starts no
/// fold range and draws no arrow, places the cursor and leaves the record
/// open.
#[test]
fn a_press_beside_a_line_with_no_arrow_places_the_cursor() {
    let mut h = open_data("orders.json", ORDERS);
    press(&mut h, 5, 4);

    assert_eq!(
        (shown(&mut h), editor::focused_cursor_point(&mut h.stoat)),
        (orders(), Point::new(4, 0))
    );
}

/// Without pixel rows the gutter writes the arrow in the cell after the
/// number, and a press there folds the line.
#[test]
fn a_press_on_the_arrow_cell_of_a_cell_gutter_folds_the_line() {
    let mut h = open_data("orders.json", ORDERS);
    h.stoat.stoatty = false;
    press(&mut h, 3, 3);

    assert_eq!(
        (
            folded_rows(&mut h),
            editor::focused_cursor_point(&mut h.stoat)
        ),
        (Vec::from_iter(3..=11), Point::zero())
    );
}

/// Folding the first record moves the line that opens the second up two rows,
/// and the second record's arrow moves up with its line.
#[test]
fn an_arrow_below_a_fold_moves_up_with_its_line() {
    let mut h = open_data("pair.json", TWO_RECORDS);
    h.stoat.stoatty = false;
    h.type_keys("j z a");

    assert_eq!(
        arrows(&mut h),
        [(1, '\u{25be}'), (2, '\u{25b8}'), (3, '\u{25be}')]
    );
}

/// A value previewed on the line a crease opens on counts as no fold. The
/// line's arrow points down, the fold key folds the crease, and a second
/// press opens the crease and leaves the preview.
#[test]
fn the_fold_key_on_a_previewed_row_folds_its_crease() {
    let mut h = open_data("pair.json", "[1,\n 2]");
    h.stoat.stoatty = false;
    let five = PreviewText::new([("5", PreviewPart::Number)]);
    app::focused_editor_mut(&mut h.stoat)
        .expect("an editor")
        .set_value_previews(vec![(1..2, five)]);
    let previewed = (arrows(&mut h), display_lines(&mut h));
    h.type_keys("z a");
    let folded = (arrows(&mut h), display_lines(&mut h));
    h.type_keys("z a");

    assert_eq!(
        [previewed, folded, (arrows(&mut h), display_lines(&mut h))],
        [
            (vec![(1, '\u{25be}')], lines("[5,\n 2]")),
            (vec![(1, '\u{25b8}')], lines("[ array \u{b7} 2 items ]")),
            (vec![(1, '\u{25be}')], lines("[5,\n 2]")),
        ]
    );
}

/// The Blame Column moves the seven-cell gutter right, and the arrow lane with
/// it, so a press on the arrow beside the column folds the line.
#[test]
fn a_press_on_the_arrow_beside_the_blame_column_folds_the_line() {
    let mut h = TestHarness::with_size(120, 16);
    h.seed_linear_history("/repo", &[("c1", "one", &[("orders.json", ORDERS)])]);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");
    h.fake_fs().insert_file("/repo/orders.json", ORDERS);
    h.open_file(Path::new("/repo/orders.json"));
    h.settle();

    h.type_keys("space h a");
    h.settle();
    h.snapshot();
    let blame = app::focused_editor_mut(&mut h.stoat)
        .expect("an editor")
        .gutter_width
        - 7;
    press(&mut h, blame + 5, 3);

    assert_eq!(
        (blame > 0, folded_rows(&mut h)),
        (true, Vec::from_iter(3..=11))
    );
}

/// An editor without data folds draws no arrow lane, so a press in its gutter
/// beside a line a crease starts on places the cursor and folds nothing.
#[test]
fn a_gutter_without_the_arrow_lane_takes_no_press_as_a_fold() {
    let mut h = open_with_creases(NESTED, &[(0, 4), (1, 3)]);
    press(&mut h, 4, 1);

    assert_eq!(
        (shown(&mut h), editor::focused_cursor_point(&mut h.stoat)),
        (lines(NESTED), Point::new(1, 0))
    );
}

/// A data file shown as a diff keeps no arrow lane from the text it showed, so
/// a press where the lane was folds nothing.
#[test]
fn a_diff_view_keeps_no_arrow_lane_from_the_text() {
    let mut h = open_data("orders.json", ORDERS);
    h.snapshot();
    diff::enter_diff_view(&mut h.stoat);
    press(&mut h, 5, 3);
    let lane = app::focused_editor_mut(&mut h.stoat)
        .expect("an editor")
        .fold_arrow_lane
        .clone();

    assert_eq!((lane, folded_rows(&mut h)), (None, Vec::new()));
}

/// A list of more than 200 items opens on its first three items and its
/// closing line, which keeps its own number. The opening line counts the
/// items shown, and the closing line counts the ones folded.
#[test]
fn a_list_past_200_items_opens_showing_three() {
    let mut h = open_data("records.json", &numbers(500));
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    let (opening, closing) = (
        format!("[   {}", showing(500, 3)),
        format!("]   {}", folded(497)),
    );
    let rows = [
        ("1", opening.as_str()),
        ("2", "  1,"),
        ("3", "  2,"),
        ("4", "  3,"),
        ("502", closing.as_str()),
    ];

    assert_eq!(
        (numbered(&mut h), tails(&mut h)),
        (
            rows.map(|(number, text)| (number.to_owned(), guided(text)))
                .to_vec(),
            vec![(500, 3)]
        )
    );
}

#[test]
fn the_fold_key_on_the_closing_line_shows_a_page_more() {
    let mut h = open_data("records.json", &numbers(500));
    h.type_keys("j j j j z a");

    assert_eq!(
        (tails(&mut h), display_rows(&mut h)),
        (vec![(500, 203)], 205)
    );
}

/// A page the fold key opens moves the closing line, and the cursor on it,
/// a page of rows down. The view follows that line to its bottom row, gliding
/// from where it rested as the view does after a key's jump.
#[test]
fn a_page_keeps_the_closing_line_in_view() {
    let mut h = open_data("records.json", &numbers(500));
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    h.snapshot();
    h.type_keys("j j j j z a");
    let glide = {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
        (editor.scroll_offset, editor.scroll_glide)
    };
    let rows = numbered(&mut h);

    assert_eq!(
        (glide, &rows[rows.len() - 2..]),
        (
            (0.0, ScrollGlide::Page),
            &[
                ("204".to_owned(), guided("  203,")),
                ("502".to_owned(), format!("]   {}", folded(297))),
            ][..]
        )
    );
}

/// A page the fold key opens counts on the notes of the list's opening and
/// closing lines.
#[test]
fn the_notes_count_down_after_a_page_opens() {
    let mut h = open_data("records.json", &numbers(500));
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    let row = |h: &mut TestHarness, number: &str| {
        numbered(h)
            .into_iter()
            .find(|(at, _)| at == number)
            .map(|(_, text)| text)
    };
    let before = [row(&mut h, "1"), row(&mut h, "502")];
    h.type_keys("j j j j z a g g");
    let opening = row(&mut h, "1");
    h.type_keys("g e");

    assert_eq!(
        [before, [opening, row(&mut h, "502")]],
        [(3, 497), (203, 297)].map(|(shown, hidden)| [
            Some(format!("[   {}", showing(500, shown))),
            Some(format!("]   {}", folded(hidden))),
        ]),
    );
}

/// The fold opens whole once no more than a page of items remains past the
/// ones shown.
#[test]
fn the_fold_key_on_the_closing_line_opens_a_last_page_whole() {
    let mut h = open_data("records.json", &numbers(403));
    h.type_keys("j j j j z a z a");

    assert_eq!((tails(&mut h), display_rows(&mut h)), (vec![], 405));
}

/// A press while the parse of an edit is out has no count of the items to page
/// by, so it says so and leaves the fold in place. Once the parse lands, a
/// press pages by the count it reads.
#[test]
fn the_fold_key_on_the_closing_line_waits_for_the_parse() {
    let mut h = open_data("records.json", &numbers(500));
    h.type_keys("j j j j");
    insert(&mut h, "[".len(), "\n  0,");
    h.type_keys("z a");
    let waiting = (h.stoat.pending_message.clone(), tails(&mut h));
    h.settle();
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.type_keys("z a");

    assert_eq!(
        (waiting, tails(&mut h)),
        (
            (Some("parsing".to_owned()), vec![(500, 3)]),
            vec![(501, 203)]
        )
    );
}

#[test]
fn a_list_of_200_items_opens_unfolded() {
    let mut h = open_data("records.json", &numbers(200));

    assert_eq!((tails(&mut h), folded_rows(&mut h)), (vec![], vec![]));
}

/// A list that grows past 200 items after its document first landed stays
/// open, since only that first landing folds a list's tail.
#[test]
fn a_second_parse_folds_nothing() {
    let mut h = open_data("records.json", &numbers(100));
    let more: String = (101..=300).map(|n| format!(",\n  {n}")).collect();
    insert(&mut h, numbers(100).len() - "\n]".len(), &more);
    h.settle();
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    let shape = app::focused_editor_mut(&mut h.stoat)
        .expect("an editor")
        .parse
        .as_ref()
        .map(|facts| facts.shape.clone());

    assert_eq!(
        (tails(&mut h), folded_rows(&mut h), shape.as_deref()),
        (vec![], vec![], Some("300 records"))
    );
}

/// The fold key on the last shown item's line opens that list's whole tail, as
/// on any folded line, and that tail's record goes with its fold.
#[test]
fn opening_a_tail_from_its_first_row_drops_its_record_alone() {
    let text = format!("{{\n\"a\": {},\n\"b\": {}\n}}", numbers(500), numbers(500));
    let mut h = open_data("records.json", &text);
    h.type_keys("j j j j z a");

    assert_eq!((tails(&mut h), display_rows(&mut h)), (vec![(500, 3)], 509));
}

/// A last item that shares the closing bracket's line stays in view with it.
#[test]
fn a_last_item_on_the_closing_line_keeps_that_line_in_view() {
    let mut h = open_data("records.json", &numbers(500).replace("\n]", "]"));

    assert_eq!(
        shown(&mut h),
        noted(
            "[\n  1,\n  2,\n  3,\n  500]",
            &[0, 4],
            &[showing(500, 3).as_str(), folded(497).as_str()]
        )
    );
}

/// An edit that deletes the lines of a folded tail empties its fold, and the
/// landing that follows drops the tail's record.
#[test]
fn a_landing_drops_the_record_of_a_tail_whose_fold_is_gone() {
    let text = numbers(500);
    let mut h = open_data("records.json", &text);
    let tail = text.find("\n  4,").expect("a fourth item")..text.rfind('\n').expect("a last line");
    replace(&mut h, tail, "");
    h.settle();
    h.advance_clock(TABLE_RUN_DEBOUNCE);

    assert_eq!(tails(&mut h), vec![]);
}

/// A file turned to Text opens its list tail. Turned back to Data View, it
/// folds the tail again with the cursor on the closing line, and leaves the
/// tail open with the cursor in it.
#[test]
fn a_list_turned_back_to_data_view_folds_its_tail_unless_the_cursor_is_in_it() {
    let mut h = open_data("records.json", &numbers(500));
    let buffer = focused_buffer(&h);
    let turn = |h: &mut TestHarness, presentation| {
        h.stoat
            .active_workspace_mut()
            .buffers
            .set_presentation(buffer, Some(presentation));
        h.settle();
        (tails(h), display_rows(h))
    };
    let as_text = turn(&mut h, Presentation::Text);
    h.type_keys("g e");
    let back = turn(&mut h, Presentation::DataView);
    turn(&mut h, Presentation::Text);
    h.type_keys("g g j j j j j");
    let with_the_cursor_in_the_tail = turn(&mut h, Presentation::DataView);

    assert_eq!(
        [as_text, back, with_the_cursor_in_the_tail],
        [(vec![], 502), (vec![(500, 3)], 5), (vec![], 502)]
    );
}

/// A folded tail could hide a change, so a long list shows whole in a diff view,
/// whether its document lands before the view opens or after. Once the view
/// closes, the list folds as it does when its file opens.
#[test]
fn a_long_list_shows_whole_in_a_diff_view_and_folds_once_it_closes() {
    let shown = |landed_first: bool| {
        let mut h = TestHarness::with_size(60, 16);
        let path = h.write_file("records.json", &numbers(500));
        h.open_file(&path);
        if landed_first {
            h.settle();
        }

        diff::enter_diff_view(&mut h.stoat);
        let entered = (tails(&mut h), display_rows(&mut h));
        h.settle();
        let settled = (tails(&mut h), display_rows(&mut h));
        action_handlers::review::exit_diff_view(&mut h.stoat);
        h.settle();
        [entered, settled, (tails(&mut h), display_rows(&mut h))]
    };

    let expected = [(vec![], 502), (vec![], 502), (vec![(500, 3)], 5)];
    assert_eq!([true, false].map(shown), [expected.clone(), expected]);
}

/// The long list above the cursor opens with a diff view and folds once the view
/// closes, and the line of the cursor stays on its screen row.
#[test]
fn a_diff_over_a_long_list_keeps_the_cursor_on_its_row() {
    let cursor = |h: &mut TestHarness| {
        h.settle();
        h.snapshot();
        let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
        let row = editor_view::cursor_display_row(editor);
        (row, row - editor.scroll_row)
    };
    let text = format!("{{\n\"a\": {},\n\"b\": {}\n}}", numbers(500), numbers(500));
    let mut h = open_data("records.json", &text);
    h.type_keys("6 j");
    let folded = cursor(&mut h);
    diff::enter_diff_view(&mut h.stoat);
    let whole = cursor(&mut h);
    action_handlers::review::exit_diff_view(&mut h.stoat);

    assert_eq!([folded, whole, cursor(&mut h)], [(6, 6), (503, 6), (6, 6)]);
}

/// A search folds the tail that it peeked into again once it closes, but not in
/// a diff view that opened in between.
#[test]
fn a_closed_search_folds_no_tail_in_a_diff_view() {
    let mut h = open_data("records.json", &numbers(500));
    h.type_keys("/ 4 0 0");
    app::focused_editor_mut(&mut h.stoat)
        .expect("an editor")
        .set_diff_view(true);
    h.type_keys("escape");

    assert_eq!((tails(&mut h), display_rows(&mut h)), (vec![], 502));
}

/// A harness showing `text` as the structured file `name`, which opens in
/// Data View, with its first parse landed.
fn open_data(name: &str, text: &str) -> TestHarness {
    let mut h = TestHarness::with_size(60, 16);
    let path = h.write_file(name, text);
    h.open_file(&path);
    h.settle();
    h
}

/// The text of [`MIXED`] and the rows the editor lays out for it, once `m` is
/// folded with the cursor on its bracket and `keys` follow.
fn mixed_after(keys: &str) -> (String, Vec<String>) {
    let mut h = open_data("order.json", MIXED);
    h.type_keys(&format!("j 7 l z a {keys}"));
    (h.focused_buffer_text(), display_lines(&mut h))
}

/// `text`, an edit of [`MIXED`], and its rows while the fold of `m` stands.
fn folded_around(text: &str) -> (String, Vec<String>) {
    let folded = text.replace("\"n\": 1,\n    \"o\": 2", " 2 keys ");
    (text.to_owned(), lines(&folded))
}

/// `text` and its rows with no fold in it.
fn shown_whole(text: &str) -> (String, Vec<String>) {
    (text.to_owned(), lines(text))
}

fn focused_buffer(h: &TestHarness) -> BufferId {
    h.stoat
        .active_workspace()
        .focused_buffer()
        .expect("a buffer")
}

/// Inserts `text` at byte `at` of the focused editor's buffer.
fn insert(h: &mut TestHarness, at: usize, text: &str) {
    replace(h, at..at, text);
}

/// Replaces bytes `range` of the focused editor's buffer with `text`.
fn replace(h: &mut TestHarness, range: Range<usize>, text: &str) {
    let buffer = focused_buffer(h);
    let source = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer)
        .expect("the buffer");
    source.write().expect("buffer poisoned").edit(range, text);
}

/// A JSON array of the numbers 1 through `count`, one to a line.
fn numbers(count: usize) -> String {
    let items: Vec<String> = (1..=count).map(|n| format!("  {n}")).collect();
    format!("[\n{}\n]", items.join(",\n"))
}

/// The item count and the shown count of each list tail the focused editor
/// holds folded.
fn tails(h: &mut TestHarness) -> Vec<(usize, usize)> {
    app::focused_editor_mut(&mut h.stoat)
        .expect("an editor")
        .list_tails
        .iter()
        .map(|tail| (tail.total, tail.shown))
        .collect()
}

/// The rows the focused editor's text takes with its folds drawn.
fn display_rows(h: &mut TestHarness) -> u32 {
    app::focused_editor_mut(&mut h.stoat)
        .expect("an editor")
        .display_map
        .line_count()
}

/// The text of each row the focused editor lays out, its folds and previews
/// drawn, without the notes and guides Data View paints beside it.
fn display_lines(h: &mut TestHarness) -> Vec<String> {
    let snapshot = app::focused_editor_mut(&mut h.stoat)
        .expect("an editor")
        .display_map
        .snapshot();
    snapshot.display_lines(0..snapshot.line_count()).collect()
}

/// The line number left of the rule and the text right of it on each row the
/// focused editor draws.
fn numbered(h: &mut TestHarness) -> Vec<(String, String)> {
    h.snapshot();
    h.rendered_text()
        .lines()
        .filter_map(|row| row.split_once('│'))
        .map(|(gutter, text)| {
            let number = gutter.chars().filter(char::is_ascii_digit).collect();
            (number, text.trim_end().to_owned())
        })
        .collect()
}

/// Each fold arrow a cell gutter writes on the screen, with the row it stands
/// on.
fn arrows(h: &mut TestHarness) -> Vec<(usize, char)> {
    h.snapshot();
    h.rendered_text()
        .lines()
        .enumerate()
        .flat_map(|(row, line)| {
            line.chars()
                .filter(|c| matches!(c, '\u{25be}' | '\u{25b8}'))
                .map(move |arrow| (row, arrow))
        })
        .collect()
}

/// Adds a third tag to [`TAGGED`] behind its `"vip"`, as another view of the
/// file would, and lands the parse that follows.
fn add_a_tag(h: &mut TestHarness) {
    let after_vip = TAGGED.find("\"vip\"").expect("in the text") + "\"vip\"".len();
    insert(h, after_vip, ",\n    \"new\"");
    h.settle();
    h.advance_clock(TABLE_RUN_DEBOUNCE);
}

/// The ids of the focused editor's creases.
fn crease_ids(h: &mut TestHarness) -> Vec<CreaseId> {
    let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
    editor
        .display_map
        .snapshot()
        .crease_snapshot()
        .creases()
        .map(|(id, _)| id)
        .collect()
}

/// The count of the creases of `buffer`'s editor, and the count of the folds
/// standing in it.
fn data_folds(h: &mut TestHarness, buffer: BufferId) -> (usize, usize) {
    let editor = h
        .stoat
        .active_workspace_mut()
        .editors
        .values_mut()
        .find(|editor| editor.buffer_id == buffer)
        .expect("the file's editor");
    let snapshot = editor.display_map.snapshot();
    let folds = snapshot.fold_snapshot();
    let everything = InlayPoint::default()..folds.to_inlay_point(folds.max_point());
    (
        snapshot.crease_snapshot().creases().count(),
        folds.folds_in_range(everything).len(),
    )
}

/// A harness showing `text` with a crease over each `(first, last)` pair of
/// rows.
///
/// Each crease runs from the end of its first row to the end of its last, the
/// span a language server's folding range covers. Its placeholder reads its
/// rows, as `<1-3>`, so a frame shows which crease folded.
fn open_with_creases(text: &str, rows: &[(u32, u32)]) -> TestHarness {
    let mut h = TestHarness::with_size(40, 10);
    let path = h.write_file("nested.txt", text);
    h.open_file(&path);

    let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
    let buffer = editor.display_map.buffer_snapshot();
    let line_end = |row, bias| {
        let rope = buffer.rope();
        buffer.anchor_at(
            rope.point_to_offset(Point::new(row, rope.line_len(row))),
            bias,
        )
    };
    let creases: Vec<_> = rows
        .iter()
        .map(|&(first, last)| {
            Crease::inline(
                line_end(first, Bias::Right)..line_end(last, Bias::Left),
                FoldPlaceholder {
                    text: format!("<{first}-{last}>").into(),
                    ..FoldPlaceholder::default()
                },
            )
        })
        .collect();
    editor.display_map.insert_creases(creases);
    h
}

/// The text of each row the focused editor draws, right of its gutter's rule.
fn shown(h: &mut TestHarness) -> Vec<String> {
    h.snapshot();
    h.rendered_text()
        .lines()
        .filter_map(|row| row.split_once('│'))
        .map(|(_, text)| text.trim_end().to_owned())
        .collect()
}

fn lines(text: &str) -> Vec<String> {
    text.lines().map(str::to_owned).collect()
}

/// The rows of `text` as Data View draws them, with each of `notes` three
/// cells past the end of the line of `text` at the same place in `at`.
fn noted(text: &str, at: &[usize], notes: &[&str]) -> Vec<String> {
    let mut rows: Vec<String> = text.lines().map(guided).collect();
    for (&line, note) in at.iter().zip(notes) {
        rows[line].push_str("   ");
        rows[line].push_str(note);
    }
    rows
}

/// `line` as Data View draws a line of JSON indented by two, an indent guide
/// in the first cell of each pair of blanks the line opens with.
fn guided(line: &str) -> String {
    let pairs = (line.len() - line.trim_start_matches(' ').len()) / 2;
    format!("{}{}", "\u{258f} ".repeat(pairs), &line[pairs * 2..])
}

/// The note of the opening line of a list of `total` items whose first
/// `shown` stand before its folded tail.
fn showing(total: usize, shown: usize) -> String {
    format!("{total} items \u{b7} showing {shown}")
}

/// The note of the closing line of a list whose tail folds `hidden` items.
fn folded(hidden: usize) -> String {
    format!("\u{2026} {hidden} folded \u{b7} z a opens \u{b7} a page at a time")
}

/// The rows Data View draws for [`ORDERS`]. Each of the six keys that only the
/// third order holds notes its line as a warning.
fn orders() -> Vec<String> {
    let third_alone = ["\u{25b2} only in 1 of 4"; 6];
    let notes = [&ORDERS_NOTES[..4], &third_alone, &ORDERS_NOTES[4..]].concat();
    noted(ORDERS, &[0, 1, 2, 3, 5, 6, 7, 8, 9, 10, 12], &notes)
}

/// The rows Data View draws for [`ORDERS_THIRD_FOLDED`], each order's note on
/// its own line.
fn third_folded() -> Vec<String> {
    noted(ORDERS_THIRD_FOLDED, &[0, 1, 2, 3, 4], &ORDERS_NOTES)
}

/// The rows Data View draws for [`TAGGED`] with its tags folded, the fold
/// reading `count`.
fn tags_folded(count: &str) -> Vec<String> {
    noted(
        &format!("{{\n  \"tags\": [ {count} ]\n}}"),
        &[0, 1],
        &["object \u{b7} 1 key", count],
    )
}

/// A left press and its release on cell `column` of the focused pane's text
/// row `row`, counted below the rows the pane keeps at its head, after a
/// paint, and the effect the press answers.
fn press(h: &mut TestHarness, column: u16, row: u16) -> UpdateEffect {
    h.snapshot();
    let area = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).area
    };
    let head = app::focused_editor_mut(&mut h.stoat)
        .expect("an editor")
        .head_rows;
    let (x, y) = (area.x + column, area.y + head + row);

    let effect = h
        .stoat
        .update(mouse_event(MouseEventKind::Down(MouseButton::Left), x, y));
    h.stoat
        .update(mouse_event(MouseEventKind::Up(MouseButton::Left), x, y));
    effect
}

/// The buffer rows a fold covers in the focused editor.
fn folded_rows(h: &mut TestHarness) -> Vec<u32> {
    let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor");
    let snapshot = editor.display_map.snapshot();
    let last = snapshot.buffer_snapshot().rope().max_point().row;
    (0..=last)
        .filter(|&row| snapshot.is_line_folded(row))
        .collect()
}
