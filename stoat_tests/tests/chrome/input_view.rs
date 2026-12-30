use lsp_types::{Position, Uri};
use ratatui::layout::Rect;
use std::str::FromStr;
use stoat::{
    action_handlers,
    input_view::{InputView, SubmitTarget},
    lsp::requests::RenameInputState,
    test_harness::TestHarness,
};
use stoat_action::OpenFileFinder;
use stoat_text::{Bias, SelectionGoal};

/// The caret counts the chars, not the bytes, before the cell the cursor
/// covers. A cursor at the text's end covers the cell past its last char.
#[test]
fn the_caret_counts_the_chars_before_the_cursor() {
    let mut h = TestHarness::default();
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let text = "a\u{00E9}b";
    let input = InputView::create(ws, executor, SubmitTarget::FileFinder, text, "insert");
    let at_end = input.caret(ws);

    let editor = ws
        .editors
        .get_mut(input.editor_id)
        .expect("the input's editor");
    let snapshot = editor.display_map.snapshot();
    let buffer = snapshot.buffer_snapshot();
    let after_accent = buffer.anchor_at(3, Bias::Right);
    editor.selections.transform(buffer, |selection| {
        let mut moved = selection.clone();
        moved.collapse_to(after_accent, SelectionGoal::None);
        moved
    });

    assert_eq!(
        (at_end, input.caret(ws)),
        ((text.to_owned(), 3), (text.to_owned(), 2)),
    );
}

/// The query of a finder, the rename box and the table name prompt each show a text
/// longer than their room around the cursor.
#[test]
fn a_one_row_input_shows_a_long_text_around_its_cursor() {
    let input = |h: &mut TestHarness, target| {
        let executor = h.stoat.executor.clone();
        InputView::create(
            h.stoat.active_workspace_mut(),
            executor,
            target,
            "",
            "insert",
        )
    };
    let drawn = |name: &str, room: Rect, open: &dyn Fn(&mut TestHarness)| {
        let mut h = TestHarness::with_size(80, 24);
        h.stoat.stoatty = false;
        let path = h.write_file(name, "id,n\n1,2\n");
        h.open_file(&path);
        h.settle();
        open(&mut h);
        let block = h.stoat.theme.cursor_style().bg.expect("a cursor color");

        [
            "1 2 3 4 5 6 7 8 9 a b c d e f g h i j k l m n o p q r s t",
            "left left",
            "home",
        ]
        .map(|keys| {
            h.type_keys(keys);
            h.settle();
            h.snapshot();
            let cells = (room.left()..room.right()).map(|x| &h.rendered_buffer()[(x, room.y)]);
            (
                cells.clone().map(|cell| cell.symbol()).collect::<String>(),
                cells
                    .enumerate()
                    .find_map(|(at, cell)| (cell.bg == block).then_some(at)),
            )
        })
    };
    let shows = |tail: &str, back: &str, head: &str| {
        [
            (format!("{tail} "), Some(tail.len())),
            (back.to_owned(), Some(back.len() - 1)),
            (head.to_owned(), Some(0)),
        ]
    };

    let box_24 = shows(
        "789abcdefghijklmnopqrst",
        "56789abcdefghijklmnopqrs",
        "123456789abcdefghijklmno",
    );
    assert_eq!(
        [
            drawn("a.txt", Rect::new(20, 3, 21, 1), &|h| {
                action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
                h.settle();
            }),
            drawn("a.txt", Rect::new(9, 2, 24, 1), &|h| {
                let input = input(h, SubmitTarget::RenameSymbol);
                let buffer_id = input.buffer_id;
                h.stoat.rename_input = Some(RenameInputState {
                    input,
                    source_uri: Uri::from_str("file:///test/a.txt").expect("a uri"),
                    symbol_position: Position::new(0, 3),
                    anchor_offset: 3,
                    server: None,
                    buffer_id,
                });
            }),
            drawn("a.csv", Rect::new(1, 2, 24, 1), &|h| {
                h.stoat.table_name_input = Some(input(h, SubmitTarget::TableName));
            }),
        ],
        [
            shows(
                "abcdefghijklmnopqrst",
                "89abcdefghijklmnopqrs",
                "123456789abcdefghijkl"
            ),
            box_24.clone(),
            box_24,
        ],
    );
}
