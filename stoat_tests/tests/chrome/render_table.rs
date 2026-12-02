use ratatui::style::Modifier;
use stoat::{test_fixture::table::SALES_CSV, test_harness::TestHarness};

/// Opens `text` as the file `name` in `h`, shows it as a table, and renders a
/// frame.
fn shown_as_table(mut h: TestHarness, name: &str, text: &str) -> TestHarness {
    let path = h.write_file(name, text);
    h.open_file(&path);
    h.type_keys("space T");
    h.settle();
    h.snapshot();
    h
}

fn rows(h: &TestHarness, count: usize) -> Vec<String> {
    h.rendered_text()
        .lines()
        .take(count)
        .map(str::to_string)
        .collect()
}

#[test]
fn the_grid_shows_names_then_rows() {
    let h = shown_as_table(TestHarness::default(), "sales.csv", SALES_CSV);
    let buf = h.rendered_buffer();
    let text = h.rendered_text();

    assert_eq!(
        rows(&h, 4),
        [
            "",
            "  order_id  date        region  product      qty  revenue  rep",
            "  10241     2026-10-13  west    stoat tee    6    144.00   ada",
            "  10242     2026-10-12  west    ermine mug   9    126.00   rue",
        ],
    );
    assert_eq!(
        [buf[(2, 1)].modifier, buf[(2, 2)].modifier],
        [Modifier::BOLD, Modifier::empty()],
        "header and first row style",
    );
    assert_eq!(
        text.lines()
            .last()
            .map(|row| row.trim_end_matches('\u{2500}')),
        Some(" NOR  (unnamed) [table] "),
        "status row",
    );
}

#[test]
fn an_empty_result_says_why_on_its_first_row() {
    let rows_of = |name, text| rows(&shown_as_table(TestHarness::default(), name, text), 3);

    assert_eq!(
        [rows_of("empty.csv", "a,b\n"), rows_of("bad.json", "[{]")],
        [
            ["", "", "  no rows"],
            [
                "",
                "",
                "  bad.json: line 1, column 3: expected a member name or '}'",
            ],
        ],
    );
}

#[test]
fn a_column_that_ends_past_the_frame_is_left_off() {
    let header = |width| {
        let h = TestHarness::with_size(width, 24);
        rows(&shown_as_table(h, "sales.csv", SALES_CSV), 2).pop()
    };

    assert_eq!(
        [header(31), header(32)],
        [
            Some("  order_id  date".to_string()),
            Some("  order_id  date        region".to_string()),
        ],
    );
}

#[test]
fn rows_stop_above_the_frame() {
    let h = shown_as_table(TestHarness::with_size(80, 5), "sales.csv", SALES_CSV);

    assert_eq!(
        rows(&h, 4),
        [
            "",
            "  order_id  date        region  product      qty  revenue  rep",
            "  10241     2026-10-13  west    stoat tee    6    144.00   ada",
            "",
        ],
    );
}
