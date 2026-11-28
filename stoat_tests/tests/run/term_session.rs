use stoat::{term_session::TermSession, test_fixture::fake_term_session};

fn session_with(text: &[u8]) -> TermSession {
    let (mut session, _) = fake_term_session(4, 20);
    session.term.feed(text);
    session
}

/// Select from viewport cell `anchor` to `head`, both `(row, col)`, as a
/// press and a drag do.
fn select(session: &mut TermSession, anchor: (usize, usize), head: (usize, usize)) {
    session.term.start_selection(anchor.0, anchor.1);
    session.term.extend_selection(head.0, head.1);
}

#[test]
fn contains_spans_full_middle_rows_in_reading_order() {
    let mut session = session_with(b"");
    select(&mut session, (0, 3), (2, 1));
    let range = session.painted_selection().expect("the drag marked cells");
    let contains = |row, col| range.contains(session.term.grid_point(row, col));
    assert!(
        !contains(0, 2),
        "a col before the anchor on the first row is out"
    );
    assert!(contains(0, 3), "the anchor cell is in");
    assert!(
        contains(1, 19),
        "any col on a fully-spanned middle row is in"
    );
    assert!(contains(2, 1), "the head cell is in");
    assert!(
        !contains(2, 2),
        "a col past the head on the last row is out"
    );
}

#[test]
fn selection_text_reads_a_single_row_span() {
    let mut session = session_with(b"hello world");
    select(&mut session, (0, 0), (0, 4));
    assert_eq!(session.selection_text().as_deref(), Some("hello"));
}

#[test]
fn selection_text_joins_rows_and_trims_trailing_blanks() {
    let mut session = session_with(b"abc\r\ndef");
    select(&mut session, (0, 0), (1, 2));
    assert_eq!(session.selection_text().as_deref(), Some("abc\ndef"));
}

#[test]
fn selection_text_is_none_over_blank_cells() {
    let mut session = session_with(b"");
    select(&mut session, (0, 0), (0, 5));
    assert_eq!(session.selection_text(), None);
}

/// A copy reads each character once with its marks, and a tab as the tab
/// the program wrote, up to the next tab stop.
#[test]
fn selection_text_reads_characters_as_written() {
    assert_eq!(
        [
            read_span("a\u{4e2d}b", (0, 0), (0, 3)),
            read_span("\u{4e2d}b", (0, 1), (0, 2)),
            read_span("e\u{301}x", (0, 0), (0, 1)),
            read_span("a\t  b", (0, 0), (0, 10)),
        ],
        ["a\u{4e2d}b", "\u{4e2d}b", "e\u{301}x", "a\t  b"].map(|text| Some(text.to_string())),
        "a wide character, one from its second column, a combining mark, a tab",
    );
}

/// A row the program wrapped joins the next one with no line break. A span
/// that ends on the spacer a wrapped wide character leaves at the end of the
/// top row reads up to that spacer.
#[test]
fn selection_text_joins_a_wrapped_row() {
    let wide = format!("{}\u{4e2d}", "x".repeat(19));
    assert_eq!(
        [
            read_span(&"x".repeat(25), (0, 0), (1, 4)),
            read_span(&wide, (0, 0), (1, 1)),
            read_span(&wide, (0, 0), (0, 19)),
        ],
        [
            Some("x".repeat(25)),
            Some(wide.clone()),
            Some("x".repeat(19))
        ],
    );
}

/// The text a selection from `anchor` to `head` copies on a screen fed
/// `text`.
fn read_span(text: &str, anchor: (usize, usize), head: (usize, usize)) -> Option<String> {
    let mut session = session_with(text.as_bytes());
    select(&mut session, anchor, head);
    session.selection_text()
}
