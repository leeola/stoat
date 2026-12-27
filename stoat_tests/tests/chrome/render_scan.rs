//! What the pane of a large data file says while the run of the query hosted over its text
//! reads the file, as the JsonQueryLarge board draws it.

use crate::render_data_text::{MUTED, host_query, in_pixels, inked, status_tail};
use std::time::Duration;
use stoat::{
    table::scan::{HeldScan, ScanLimits},
    test_fixture::table::events_ndjson,
    test_harness::TestHarness,
};

/// ermine_night's colors for the status row of a data file. In order they color the format
/// word, the share that a scan has read, and the words of a filter.
const FORMAT_WORD: [u8; 3] = [0x8f, 0xd1, 0x8a];
const SCANNING: [u8; 3] = [0x7f, 0xb0, 0xff];
const QUERY_WORDS: [u8; 3] = [0xe8, 0xbd, 0x6a];

/// A query that keeps two of each 1,024 [`events`].
const ERRORS: &str = "filter level == \"error\"";

/// 2,048 events shown in a window 200 cells wide.
fn events() -> TestHarness {
    in_pixels(200, "events.ndjson", events_ndjson(2048).as_bytes())
}

/// Hosts `query` over `h`'s focused text, whose run stays out once it has read `records`
/// of them and says that it has read for 8 seconds.
fn scan(h: &mut TestHarness, query: &str, records: u64) {
    h.stoat.scan_limits = ScanLimits {
        stream_bytes: 1_000,
        held: Some(HeldScan {
            records,
            elapsed: Duration::from_secs(8),
        }),
        ..ScanLimits::default()
    };
    host_query(h, query);
}

#[test]
fn the_status_row_reads_the_size_and_the_share() {
    let mut h = events();
    let tails = [1024, 2048].map(|records| {
        scan(&mut h, ERRORS, records);
        status_tail(&h)
    });

    let scanning = |share| {
        inked(&[
            ("ndjson \u{b7} 63.5 KB", FORMAT_WORD),
            (share, SCANNING),
            ("$[0]", MUTED),
            ("1:1", MUTED),
        ])
    };
    assert_eq!(tails, ["scanning 50%", "scanning 99%"].map(scanning));
}

/// The words of the query and of its count come once the run has ended, and a file of
/// fewer than 50 MB reads no size then.
#[test]
fn the_share_goes_with_the_end_of_the_scan() {
    let mut h = events();
    scan(&mut h, ERRORS, 1024);
    h.stoat.scan_limits.held = None;
    host_query(&mut h, "filter level == \"debug\"");

    assert_eq!(
        status_tail(&h)[..3],
        inked(&[
            ("ndjson", FORMAT_WORD),
            ("filtered", QUERY_WORDS),
            ("2,044 of 2,048", MUTED),
        ]),
    );
}

/// What a save would write follows the share, as it follows the words of a query.
#[test]
fn the_share_leads_the_unsaved_edits() {
    let mut h = events();
    h.type_keys("o Escape");
    scan(&mut h, ERRORS, 1024);

    assert_eq!(
        status_tail(&h)[1..4],
        inked(&[
            ("scanning 50%", SCANNING),
            ("[+]", MUTED),
            ("1 edit \u{b7} saves 1 byte", MUTED),
        ]),
    );
}

/// The result of the run before stands in place of the file's text while the next run is out.
/// Its format word is its own, so the file's size is left out. The text that an `into` would
/// write reads the file's format and its size.
#[test]
fn a_query_text_reads_the_size_beside_the_files_own_format() {
    let shown = |query| {
        let mut h = events();
        host_query(&mut h, query);
        scan(&mut h, ERRORS, 1024);
        status_tail(&h)[..2].to_vec()
    };

    assert_eq!(
        [shown("distinct {level}"), shown("into \"copy.json\"")],
        [
            inked(&[("json", FORMAT_WORD), ("scanning 50%", SCANNING)]),
            inked(&[
                ("ndjson \u{b7} 63.5 KB", FORMAT_WORD),
                ("scanning 50%", SCANNING),
            ]),
        ],
    );
}
