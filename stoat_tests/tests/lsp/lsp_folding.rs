use lsp_types::{FoldingRange, NumberOrString, ServerCapabilities};
use std::time::Duration;
use stoat::{
    EventLoop, action_handlers, app,
    host::{LspHost, lsp::IncomingRequest},
    test_fixture::{install_two_servers, open_buffer, seed},
    test_harness::TestHarness,
};
use stoat_action::SplitRight;
use stoat_text::{Anchor, Point};

fn enable_folding_range(h: &TestHarness) {
    use lsp_types::{FoldingRangeProviderCapability, ServerCapabilities};
    h.fake_lsp().set_capabilities(ServerCapabilities {
        folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
        ..Default::default()
    });
}

fn crease_point_ranges(h: &mut TestHarness) -> Vec<std::ops::Range<Point>> {
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    let resolve = |a: &Anchor| buf_snap.rope().offset_to_point(buf_snap.resolve_anchor(a));
    snapshot
        .crease_snapshot()
        .crease_items_with_offsets(&resolve)
        .into_iter()
        .map(|(_, range)| range)
        .collect()
}

/// A harness with `main.rs` open, which holds the three lines of `fn a`, and a
/// server that has no answer about its folding ranges.
fn harness_with_one_function() -> TestHarness {
    let mut h = TestHarness::with_size(40, 10);
    enable_folding_range(&h);
    let root = seed(&mut h, &[("main.rs", "fn a() {\n    x;\n}\n")]);
    open_buffer(&mut h, root.join("main.rs"));
    h
}

/// [`harness_with_one_function`] whose server answers one range over `fn a`,
/// with `text` to draw where it is folded.
fn harness_with_one_fold(text: Option<&str>) -> TestHarness {
    let h = harness_with_one_function();
    answer_one_fold(&h, text);
    h
}

fn answer_one_fold(h: &TestHarness, text: Option<&str>) {
    let path = h.stoat.active_workspace().git_root.join("main.rs");
    h.fake_lsp()
        .set_folding_ranges(path.to_str().expect("utf8 path"), vec![one_fold(text)]);
}

fn one_fold(text: Option<&str>) -> FoldingRange {
    FoldingRange {
        start_line: 0,
        start_character: None,
        end_line: 2,
        end_character: None,
        kind: None,
        collapsed_text: text.map(str::to_string),
    }
}

/// A server's text for a folded range draws on one row, with each run of blanks
/// and line breaks in it as one space. A blank text counts as none.
#[test]
fn a_fold_text_from_a_server_draws_on_one_row() {
    let folded = |text| {
        let mut h = harness_with_one_fold(Some(text));
        h.type_keys("escape");
        h.advance_clock(Duration::from_millis(550));
        h.type_keys("z a");
        h.snapshot();

        let screen = h.rendered_text();
        let (_, rows) = screen.split_once('\u{2502}').expect("a gutter");
        rows.lines()
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_string()
    };

    assert_eq!(
        ["{ 3 lines }", "{\n  3 lines\n}", "\n"].map(folded),
        ["fn a() {{ 3 lines }", "fn a() {{ 3 lines }", "fn a() {..."],
    );
}

#[test]
fn folding_ranges_land_as_creases() {
    let mut h = harness_with_one_fold(None);
    h.type_keys("escape");
    let before = h.blocking_calls();
    h.advance_clock(Duration::from_millis(550));
    assert_eq!(
        crease_point_ranges(&mut h),
        vec![Point::new(0, 8)..Point::new(2, 1)]
    );
    assert!(
        h.blocking_calls() > before,
        "and were anchored on the pool rather than the run loop",
    );
}

/// rust-analyzer has no answer while it loads its files. It refreshes its
/// semantic tokens after that, and never its folding ranges.
#[test]
fn a_token_refresh_asks_for_the_folding_ranges_again() {
    let mut h = harness_with_one_function();
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(550));
    let loading = crease_point_ranges(&mut h);

    answer_one_fold(&h, None);
    h.fake_lsp()
        .push_incoming_request(IncomingRequest::SemanticTokensRefresh {
            id: NumberOrString::Number(9),
        });
    h.stoat.drive_background();
    h.advance_clock(Duration::from_millis(550));

    assert_eq!(
        (loading, crease_point_ranges(&mut h)),
        (vec![], vec![Point::new(0, 8)..Point::new(2, 1)])
    );
}

/// A linter that leads the servers of a language knows no folds, and leaves
/// them to the server after it.
#[test]
fn the_first_server_that_offers_folds_gives_them() {
    let mut h = TestHarness::with_size(40, 10);
    enable_folding_range(&h);
    let capabilities = (*h.fake_lsp().capabilities()).clone();
    let (linter, server) = install_two_servers(&mut h, capabilities);
    linter.set_capabilities(ServerCapabilities::default());
    let root = seed(&mut h, &[("main.rs", "fn a() {\n    x;\n}\n")]);
    let path = root.join("main.rs");
    server.set_folding_ranges(path.to_str().expect("utf8 path"), vec![one_fold(None)]);

    open_buffer(&mut h, path);
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(550));

    assert_eq!(
        crease_point_ranges(&mut h),
        [Point::new(0, 8)..Point::new(2, 1)]
    );
}

/// A file that is shown again, or in a second pane, gets an editor of its own.
#[test]
fn a_file_shown_again_has_its_folds() {
    let folds_after = |show: fn(&mut TestHarness)| {
        let mut h = harness_with_one_fold(None);
        h.type_keys("escape");
        h.advance_clock(Duration::from_millis(550));

        show(&mut h);
        h.stoat.drive_background();
        h.advance_clock(Duration::from_millis(550));
        crease_point_ranges(&mut h)
    };

    let reopened = folds_after(|h| {
        let root = seed(h, &[("README.md", "read me\n")]);
        open_buffer(h, root.join("README.md"));
        open_buffer(h, root.join("main.rs"));
    });
    let split = folds_after(|h| {
        action_handlers::dispatch(&mut h.stoat, &SplitRight);
    });

    let fold = vec![Point::new(0, 8)..Point::new(2, 1)];
    assert_eq!([reopened, split], [fold.clone(), fold]);
}

/// A reply's lines name the text the request measured. An edit that lands
/// while the request is in flight moves that text, and each crease has to
/// move with it rather than stay at the offsets the text had.
///
/// Text typed at either edge of a fold stays outside it. The header line
/// and the closing line keep what was typed on them in view.
#[test]
fn folding_ranges_stay_on_the_text_the_request_measured() {
    let mut h = harness_with_one_fold(None);

    // Arm the request, then edit the registry directly. That leaves the
    // in-flight task alone. An edit by key replaces it with a new request.
    h.type_keys("escape");
    let buffer_id = app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;
    {
        let buffers = &h.stoat.active_workspace().buffers;
        let shared = buffers.get(buffer_id).expect("buffer");
        let mut buffer = shared.write().expect("poisoned");
        // At the end edge after the `}`, at the start edge after the `{`,
        // and a line above the fold.
        buffer.edit(17..17, "Y");
        buffer.edit(8..8, "X");
        buffer.edit(0..0, "// c\n");
    }
    h.advance_clock(Duration::from_millis(550));

    assert_eq!(
        crease_point_ranges(&mut h),
        vec![Point::new(1, 9)..Point::new(3, 1)],
        "the fold moved down a row with the body of fn a, edges excluded",
    );
}
