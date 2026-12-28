use std::{path::PathBuf, sync::Arc};
use stoat::{
    alloc_trim,
    picker::{
        BaseId, PREVIEW_BYTE_LIMIT, PathPicker, Preview, PreviewPolicy, PreviewSource, Scan,
        ScanOutcome,
    },
    test_fixture::picker::{narrowing_base, p},
};

#[test]
fn live_buffer_then_file_previews_disk_when_no_buffer() {
    let mut h = stoat::test_harness::TestHarness::default();
    let executor = h.stoat.executor.clone();
    let language_registry = h.stoat.language_registry.clone();
    let fs = stoat::host::FakeFs::new();
    fs.insert_files(std::iter::once((
        p("/repo/on_disk.txt"),
        b"disk content\n".as_slice(),
    )));

    let ws = h.stoat.active_workspace_mut();
    let mut picker = PathPicker::new(ws, executor, p("/repo"), None);
    picker.all_paths = vec![p("/repo/on_disk.txt")];
    picker.refilter("");

    // The selected path has no open buffer, so the unified LiveBufferThenFile
    // policy -- the palette's buffer picker among them -- falls back to disk
    // rather than clearing the pane.
    picker.sync_preview(
        ws,
        &fs,
        &language_registry,
        PreviewPolicy::LiveBufferThenFile,
    );

    let shown = {
        let buffer = ws
            .buffers
            .get(picker.preview.buffer)
            .expect("preview buffer");
        let guard = buffer.read().expect("preview buffer poisoned");
        guard.rope().to_string()
    };
    assert!(
        shown.contains("disk content"),
        "no-buffer path falls back to the disk file, got {shown:?}"
    );

    picker.dispose(ws);
}

#[test]
fn a_gzip_file_previews_as_its_text_in_its_inner_language() {
    let fs = stoat::host::FakeFs::new();
    fs.insert_file("/repo/a.rs.gz", stoat::test_harness::gzip(b"fn a() {}\n"));
    assert_eq!(
        previewed(&fs, "/repo/a.rs.gz"),
        ("fn a() {}\n".to_string(), Some("rust")),
    );
}

/// The text decompresses past the cap, so only the decoder's limit keeps
/// the pane at the size a plain file's prefix gets.
#[test]
fn a_gzip_preview_stops_at_the_byte_cap() {
    let text = "0123456789\n".repeat(20_000);
    let fs = stoat::host::FakeFs::new();
    fs.insert_file(
        "/repo/big.txt.gz",
        stoat::test_harness::gzip(text.as_bytes()),
    );
    assert_eq!(
        previewed(&fs, "/repo/big.txt.gz").0,
        text[..PREVIEW_BYTE_LIMIT]
    );
}

#[test]
fn a_cut_gzip_stream_previews_the_text_before_the_cut() {
    let full: String = (0..4000).map(|i| format!("line {i}\n")).collect();
    let bytes = stoat::test_harness::gzip(full.as_bytes());
    let fs = stoat::host::FakeFs::new();
    fs.insert_file("/repo/cut.txt.gz", &bytes[..bytes.len() * 3 / 5]);

    let (shown, _) = previewed(&fs, "/repo/cut.txt.gz");
    assert!(
        !shown.is_empty() && full.starts_with(&shown),
        "the pane shows a leading run of the text, got {} bytes",
        shown.len(),
    );
}

#[test]
fn a_corrupt_gzip_stream_previews_as_unreadable() {
    let fs = stoat::host::FakeFs::new();
    fs.insert_file("/repo/bad.gz", [0x1f, 0x8b, 0xff, 0xff, 0xff, 0xff]);
    assert_eq!(previewed(&fs, "/repo/bad.gz").0, "<unreadable>");
}

/// The text a preview of `path` on `fs` shows, and the language it paints
/// that text in.
fn previewed(fs: &stoat::host::FakeFs, path: &str) -> (String, Option<&'static str>) {
    preview_of(fs, PreviewSource::File(p(path)))
}

/// The text a preview of `source` shows, and the language it paints that
/// text in.
fn preview_of(fs: &stoat::host::FakeFs, source: PreviewSource) -> (String, Option<&'static str>) {
    let mut h = stoat::test_harness::TestHarness::default();
    let executor = h.stoat.executor.clone();
    let language_registry = h.stoat.language_registry.clone();
    let ws = h.stoat.active_workspace_mut();
    let mut preview = Preview::new(ws, executor);
    preview.sync(ws, fs, &language_registry, source);

    let text = ws
        .buffers
        .get(preview.buffer)
        .expect("preview buffer")
        .read()
        .expect("preview buffer poisoned")
        .rope()
        .to_string();
    let language = ws
        .buffers
        .language_for(preview.buffer)
        .map(|language| language.name);
    preview.dispose(ws);
    (text, language)
}

/// A preview's parses ran on the pool, so its dispose, which every picker's
/// close goes through, asks the run loop to return the pages their trees
/// held.
#[test]
fn a_dispose_asks_for_a_trim() {
    let mut h = stoat::test_harness::TestHarness::default();
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let preview = Preview::new(ws, executor);
    alloc_trim::run_pending();
    let before = alloc_trim::pending();

    preview.dispose(ws);

    assert_eq!((before, alloc_trim::pending()), (false, true));
}

/// A source with no language previews as plain text, even after a source
/// that had one. The parse reads the language, so a kept one paints the
/// new text as code of the old source.
#[test]
fn a_source_with_no_language_drops_the_language_before_it() {
    let mut h = stoat::test_harness::TestHarness::default();
    let executor = h.stoat.executor.clone();
    let language_registry = h.stoat.language_registry.clone();
    let fs = stoat::host::FakeFs::new();
    fs.insert_files([("/repo/a.rs", "fn a() {}\n"), ("/repo/b.txt", "plain\n")]);

    let ws = h.stoat.active_workspace_mut();
    let mut preview = Preview::new(ws, executor);
    let mut language_after = |path: &str| {
        preview.sync(ws, &fs, &language_registry, PreviewSource::File(p(path)));
        ws.buffers
            .language_for(preview.buffer)
            .map(|language| language.name)
    };

    assert_eq!(
        [language_after("/repo/a.rs"), language_after("/repo/b.txt")],
        [Some("rust"), None],
    );
}

/// A sync to a line records the line as the pane's target. A plain sync of
/// the same source drops it, and so does a clear, so the pane marks no line
/// that the selection after it does not name.
#[test]
fn sync_at_line_records_its_line_and_sync_forgets_it() {
    let mut h = stoat::test_harness::TestHarness::default();
    let executor = h.stoat.executor.clone();
    let language_registry = h.stoat.language_registry.clone();
    let fs = stoat::host::FakeFs::new();
    fs.insert_files([("/repo/a.txt", "one\ntwo\nthree\nfour\n")]);

    let ws = h.stoat.active_workspace_mut();
    let mut preview = Preview::new(ws, executor);
    let source = || PreviewSource::File(p("/repo/a.txt"));
    let mut targets = Vec::new();

    preview.sync_at_line(ws, &fs, &language_registry, source(), 2, 24);
    targets.push(preview.target_line);
    preview.sync(ws, &fs, &language_registry, source());
    targets.push(preview.target_line);
    preview.sync_at_line(ws, &fs, &language_registry, source(), 3, 24);
    targets.push(preview.target_line);
    preview.clear(ws);
    targets.push(preview.target_line);

    assert_eq!(targets, [Some(2), None, Some(3), None]);
}

#[test]
fn a_preview_with_no_line_stops_at_the_byte_cap() {
    let text = numbered(10_000);
    let fs = stoat::host::FakeFs::new();
    fs.insert_file("/repo/big.txt", &text);
    assert_eq!(
        previewed(&fs, "/repo/big.txt").0,
        text[..PREVIEW_BYTE_LIMIT]
    );
}

/// The first read of `big.txt` ends below row 8191, and the longer one below
/// row 65,535.
#[test]
fn a_line_past_the_byte_cap_takes_one_longer_read() {
    let fs = stoat::host::FakeFs::new();
    fs.insert_files([
        ("/repo/big.txt", numbered(70_000)),
        ("/repo/small.txt", numbered(40)),
    ]);
    let big = |line| ("/repo/big.txt", line);

    assert_eq!(
        aimed(
            &fs,
            &[
                big(8175),
                big(8177),
                big(65_535),
                ("/repo/small.txt", 20),
                big(50_000),
                big(65_536),
                big(9),
            ],
        ),
        [
            shown("8167", "8175", 1),
            shown("8169", "8177", 2),
            shown("65527", "65535", 2),
            shown("12", "20", 3),
            shown("49992", "50000", 3),
            shown("<past the first 1 MiB>", "", 3),
            shown("1", "9", 3),
        ],
    );
}

/// The byte cap can fall into a line, or into a character. The line still shows
/// from its start, and the read still goes on past the character.
#[test]
fn a_long_line_shows_its_start_and_the_line_after_it() {
    let wide = format!("a{}\nlast\n", "\u{e9}".repeat(PREVIEW_BYTE_LIMIT));
    let fs = stoat::host::FakeFs::new();
    fs.insert_files([
        ("/repo/endless.txt", "x".repeat(20 * PREVIEW_BYTE_LIMIT)),
        ("/repo/wide.txt", wide.clone()),
    ]);
    let (endless, start) = ("x".repeat(24), wide.chars().take(24).collect::<String>());

    assert_eq!(
        aimed(&fs, &[("/repo/endless.txt", 0), ("/repo/wide.txt", 1)]),
        [shown(&endless, &endless, 2), shown(&start, "last", 4)],
    );
}

/// A gzip stream is cut in its text or, when it holds the text as it is, in
/// its own bytes.
#[test]
fn a_cut_gzip_stream_takes_the_longer_read_too() {
    let text = numbered(12_000);
    let mut stored = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
    for block in text.as_bytes().chunks(0xffff) {
        let len = block.len() as u16;
        stored.push(0);
        stored.extend(len.to_le_bytes());
        stored.extend((!len).to_le_bytes());
        stored.extend(block);
    }

    let fs = stoat::host::FakeFs::new();
    fs.insert_file(
        "/repo/packed.gz",
        stoat::test_harness::gzip(text.as_bytes()),
    );
    fs.insert_file("/repo/stored.gz", stored);

    assert_eq!(
        aimed(&fs, &[("/repo/packed.gz", 9000), ("/repo/stored.gz", 9000)]),
        [shown("8992", "9000", 2), shown("8992", "9000", 4)],
    );
}

/// A longer read adds nothing to a text that ends at a byte that is no UTF-8,
/// nor to a file that cannot be read. The pane shows the last row that it has,
/// however large the line number of a language server is.
#[test]
fn a_line_past_a_text_that_ends_early_shows_its_last_row() {
    let fs = stoat::host::FakeFs::new();
    fs.insert_file(
        "/repo/latin.txt",
        [b"caf\xe9\n", numbered(10_000).as_bytes()].concat(),
    );

    assert_eq!(
        aimed(
            &fs,
            &[("/repo/latin.txt", 9000), ("/repo/gone.txt", u32::MAX)]
        ),
        [shown("caf", "", 1), shown("<unreadable>", "", 2)],
    );
}

/// `rows` lines of 16 bytes, each with its 0-based number.
fn numbered(rows: u32) -> String {
    (0..rows).map(|row| format!("{row:>15}\n")).collect()
}

/// What a pane of 24 rows shows for each path and 0-based line that a
/// selection moves to in turn: the text at its top, the text of the line, and
/// the reads up to then.
fn aimed(fs: &stoat::host::FakeFs, targets: &[(&str, u32)]) -> Vec<(String, String, usize)> {
    let mut h = stoat::test_harness::TestHarness::default();
    let executor = h.stoat.executor.clone();
    let language_registry = h.stoat.language_registry.clone();
    let ws = h.stoat.active_workspace_mut();
    let mut preview = Preview::new(ws, executor);

    let aim = |&(path, line): &(&str, u32)| {
        let source = PreviewSource::File(p(path));
        preview.sync_at_line(ws, fs, &language_registry, source, line, 24);

        let top = ws.editors.get(preview.editor).expect("editor").scroll_row;
        let buffer = ws.buffers.get(preview.buffer).expect("preview buffer");
        let text = buffer.read().expect("poisoned").rope().to_string();
        let row = |at: u32| {
            let row = text.lines().nth(at as usize).unwrap_or_default();
            row.trim().chars().take(24).collect()
        };
        (row(top), row(line), fs.ops().len())
    };
    targets.iter().map(aim).collect()
}

fn shown(top: &str, line: &str, reads: usize) -> (String, String, usize) {
    (top.to_owned(), line.to_owned(), reads)
}

/// A picker composes markdown with no file behind it, so the language
/// comes from the source rather than from a path.
#[test]
fn a_markdown_source_paints_with_the_markdown_grammar() {
    let text = "# Tour\n\nFrom the **entry** to the exit.\n";
    assert_eq!(
        preview_of(
            &stoat::host::FakeFs::new(),
            PreviewSource::Markdown(text.into())
        ),
        (text.to_owned(), Some("markdown")),
    );
}

#[test]
fn a_grown_path_set_keeps_the_display_cache() {
    let mut h = stoat::test_harness::TestHarness::default();
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let mut picker = PathPicker::new(ws, executor, p("/repo"), None);

    picker.all_paths = vec![p("/repo/one.rs"), p("/repo/two.rs")];
    picker.refilter("r");
    let built = picker
        .picklist
        .display
        .as_ref()
        .expect("a cache")
        .generation;

    picker.all_paths.push(p("/repo/three.rs"));
    // A walk batch leaves the results stale and everything else intact.
    picker.filter_valid = false;
    picker.refilter("r");

    let cache = picker.picklist.display.as_ref().expect("a cache");
    assert_eq!(
        cache.generation, built,
        "the batch extended the rows rather than rebuilding them"
    );
    assert_eq!(cache.rows.len(), 3, "and the arriving path has a row");
}

/// A capped scope hands over the same list on every keystroke, so what it
/// costs turns on whether the picker can tell. Rebuilding re-derives and
/// re-sorts a row per path and forgets what the shorter query matched.
#[test]
fn a_base_handed_over_again_keeps_the_display_cache() {
    let mut h = stoat::test_harness::TestHarness::default();
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let mut picker = PathPicker::new(ws, executor, p("/repo"), None);

    let base = vec![p("/repo/one.rs"), p("/repo/two.rs")];
    let id = BaseId {
        identity: 7,
        len: base.len(),
    };
    picker.refilter_with_base("o", &base, id);
    let built = picker
        .picklist
        .display
        .as_ref()
        .expect("a cache")
        .generation;

    picker.refilter_with_base("on", &base, id);
    assert_eq!(
        picker
            .picklist
            .display
            .as_ref()
            .expect("a cache")
            .generation,
        built,
        "the same base is the same base, whatever the query did"
    );

    // The set grew, which is what a streaming named scope does between
    // keystrokes. Its rows still describe what they described. A walk batch
    // is what stales the results without touching anything else, and is why
    // the unchanged query still reaches the base below.
    let grown = vec![p("/repo/one.rs"), p("/repo/two.rs"), p("/repo/on_top.rs")];
    picker.filter_valid = false;
    picker.refilter_with_base(
        "on",
        &grown,
        BaseId {
            identity: 7,
            len: grown.len(),
        },
    );
    let cache = picker.picklist.display.as_ref().expect("a cache");
    assert_eq!(
        cache.generation, built,
        "growing extended the rows rather than rebuilding them"
    );
    assert_eq!(cache.rows.len(), 3, "and the arriving path has a row");

    // A different list under the same length, which is the case an identity
    // exists to catch.
    picker.filter_valid = false;
    picker.refilter_with_base(
        "on",
        &grown,
        BaseId {
            identity: 8,
            len: grown.len(),
        },
    );
    assert_ne!(
        picker
            .picklist
            .display
            .as_ref()
            .expect("a cache")
            .generation,
        built,
        "a base that is not the one held has to be rebuilt"
    );
}

/// A picker over two walked paths, refiltered and then flipped to a scope's
/// base of one path, as a Shift-Tab away from All leaves it.
///
/// Returns the rows the walk derived before the flip.
fn flipped_to_a_scope(picker: &mut PathPicker) -> Arc<Vec<Arc<str>>> {
    picker.all_paths = vec![p("/repo/one.rs"), p("/repo/two.rs")];
    picker.refilter("r");
    let walked = Arc::clone(&picker.picklist.display.as_ref().expect("a cache").rows);

    picker.invalidate();
    let scoped = [p("/repo/scoped.rs")];
    picker.refilter_with_base(
        "r",
        &scoped,
        BaseId {
            identity: 3,
            len: 1,
        },
    );
    walked
}

#[test]
fn returning_from_a_scope_base_keeps_the_walk_rows() {
    let mut h = stoat::test_harness::TestHarness::default();
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let mut picker = PathPicker::new(ws, executor, p("/repo"), None);
    let walked = flipped_to_a_scope(&mut picker);

    picker.invalidate();
    picker.refilter("r");

    let returned = &picker.picklist.display.as_ref().expect("a cache").rows;
    assert!(
        Arc::ptr_eq(&walked, returned),
        "the return takes back the walk's rows rather than deriving them again"
    );
}

#[test]
fn a_rerooted_walk_derives_its_rows_afresh() {
    let mut h = stoat::test_harness::TestHarness::default();
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let mut picker = PathPicker::new(ws, executor.clone(), p("/repo"), None);
    flipped_to_a_scope(&mut picker);

    let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
    picker.reset_walk(rx, executor.spawn(async {}));
    picker.all_paths = vec![p("/repo/three.rs"), p("/repo/four.rs")];
    picker.refilter("r");

    let rows: Vec<&str> = picker
        .picklist
        .display
        .as_ref()
        .expect("a cache")
        .rows
        .iter()
        .map(|row| &**row)
        .collect();
    assert_eq!(
        rows,
        ["three.rs", "four.rs"],
        "a re-rooted walk is a different list, so the held rows do not apply"
    );
}

#[test]
fn lists_nothing_waits_for_the_walk_and_the_scan() {
    let mut h = stoat::test_harness::TestHarness::default();
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let mut picker = PathPicker::new(ws, executor.clone(), p("/repo"), None);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    picker.reset_walk(rx, executor.spawn(async {}));

    tx.send(vec![p("/repo/one.rs")]).expect("walk open");
    picker.pump_walk();
    picker.refilter("zzz");
    let streaming = picker.lists_nothing();

    drop(tx);
    picker.pump_walk();
    let walked = picker.lists_nothing();

    picker.begin_scan("zzzz").expect("a fuzzy query scans");
    let scanning = picker.lists_nothing();

    picker.refilter("one");
    let matched = picker.lists_nothing();

    picker.invalidate();
    let stale = picker.lists_nothing();

    assert_eq!(
        [streaming, walked, scanning, matched, stale],
        [false, true, false, false, false],
        "only a finished walk whose rows answer the query with no match lists nothing",
    );
}

fn walked_picker(h: &mut stoat::test_harness::TestHarness) -> PathPicker {
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let mut picker = PathPicker::new(ws, executor, p("/repo"), None);
    picker.all_paths = narrowing_base();
    picker
}

fn answered_query(picker: &PathPicker) -> Option<&str> {
    picker
        .picklist
        .last_filter
        .as_ref()
        .map(|(query, _)| query.as_str())
}

#[test]
fn a_burst_of_queries_lands_only_the_last() {
    let mut h = stoat::test_harness::TestHarness::default();
    let mut picker = walked_picker(&mut h);

    let scans: Vec<_> = ["m", "ma", "mai"]
        .into_iter()
        .map(|query| picker.begin_scan(query).expect("each query needs a scan"))
        .collect();

    let sink = picker.scan_sink();
    for (generation, scan) in scans {
        // The queries the burst outran gave up rather than finishing, so
        // only the last of them has anything to report.
        if let Some(outcome) = scan.run() {
            sink.send((generation, outcome))
                .expect("the picker is listening");
        }
    }

    assert!(picker.pump_scan(), "a result landed");
    assert_eq!(
        answered_query(&picker),
        Some("mai"),
        "the rows answer the last query typed, not one it outran"
    );
}

#[test]
fn a_scan_finishing_after_its_query_moved_on_is_dropped() {
    let mut h = stoat::test_harness::TestHarness::default();
    let mut picker = walked_picker(&mut h);

    // Finished before the next query supersedes it, which is the race the
    // generation guard is for. A scan still scoring when that happens gives
    // up instead and never reports at all.
    let (slow, first) = picker.begin_scan("m").expect("a scan");
    let late = first.run().expect("the query it answers is still current");

    let (quick, second) = picker.begin_scan("ma").expect("a scan");

    let sink = picker.scan_sink();
    sink.send((quick, second.run().expect("a current scan reports")))
        .expect("listening");
    assert!(picker.pump_scan());
    assert_eq!(answered_query(&picker), Some("ma"));

    // The earlier scan reports back late, having taken longer over a query
    // the user has since typed past.
    sink.send((slow, late)).expect("listening");
    assert!(
        !picker.pump_scan(),
        "the late result changes nothing rather than reverting the list"
    );
    assert_eq!(answered_query(&picker), Some("ma"));
}

#[test]
fn a_walk_batch_leaves_the_same_querys_scan_running() {
    type Start = fn(&mut PathPicker) -> Option<(u64, Scan)>;

    let mut h = stoat::test_harness::TestHarness::default();
    let starts: [(&str, Start); 2] = [
        ("the walk", |picker| picker.begin_scan("m")),
        ("a caller's base", |picker| {
            let base = picker.all_paths.clone();
            let id = BaseId {
                identity: 4,
                len: base.len(),
            };
            picker.begin_scan_with_base("m", &base, id)
        }),
    ];

    for (source, start) in starts {
        let mut picker = walked_picker(&mut h);
        let (generation, kept) = start(&mut picker).expect("a scan");

        // What `pump_walk` does with a batch.
        picker.all_paths.push(p("/repo/src/more_main.rs"));
        picker.filter_valid = false;
        assert!(
            start(&mut picker).is_none(),
            "{source}: the batch waits for the scan out"
        );

        let finished = kept.run().expect("the kept scan runs to the end");
        assert!(
            lands(&mut picker, (generation, finished)),
            "{source}: the kept scan lands"
        );
        let landed = picker.picklist.filtered.len();

        let (_, next) = start(&mut picker).expect("the batch still needs a scan");
        assert_eq!(
            next.run().expect("a current scan reports").scored,
            landed + 1,
            "{source}: the next scan scores the landed rows and the arrival",
        );
    }
}

/// A scan for `query` that finished on its worker and has not reported yet.
fn finished_scan(picker: &mut PathPicker, query: &str) -> (u64, ScanOutcome) {
    let (generation, scan) = picker.begin_scan(query).expect("a scan");
    (
        generation,
        scan.run().expect("the query it answers is current"),
    )
}

/// Report a finished scan back to `picker`, and say whether it landed.
fn lands(picker: &mut PathPicker, finished: (u64, ScanOutcome)) -> bool {
    picker.scan_sink().send(finished).expect("listening");
    picker.pump_scan()
}

#[test]
fn an_erased_query_retires_the_scan_it_started() {
    let mut h = stoat::test_harness::TestHarness::default();
    let mut picker = walked_picker(&mut h);
    let late = finished_scan(&mut picker, "m");

    assert!(
        picker.begin_scan("").is_none(),
        "an empty query lists inline"
    );
    assert!(
        !lands(&mut picker, late),
        "the erased query's rows stay out"
    );
    assert_eq!(
        picker.picklist.filtered.len(),
        narrowing_base().len(),
        "the empty query lists every row",
    );
}

#[test]
fn a_scope_base_retires_the_walks_scan() {
    let mut h = stoat::test_harness::TestHarness::default();
    let mut picker = walked_picker(&mut h);
    let late = finished_scan(&mut picker, "m");

    let base = [p("/repo/src/main.rs"), p("/repo/lib.rs")];
    picker.invalidate();
    picker.refilter_with_base(
        "m",
        &base,
        BaseId {
            identity: 3,
            len: 2,
        },
    );

    assert!(!lands(&mut picker, late), "the walk's rows stay out");
    let rows: Vec<Option<&PathBuf>> = picker
        .picklist
        .filtered
        .iter()
        .map(|&i| picker.picklist.base.get(i))
        .collect();
    assert_eq!(rows, [Some(&base[0])], "every row indexes the scope's base");
}

#[test]
fn a_rerooted_walk_retires_its_scan() {
    let mut h = stoat::test_harness::TestHarness::default();
    let mut picker = walked_picker(&mut h);
    let late = finished_scan(&mut picker, "m");

    picker.all_paths.clear();
    picker.invalidate();

    assert!(!lands(&mut picker, late), "the old root's rows stay out");
    assert_eq!(
        picker.picklist.filtered,
        Vec::<usize>::new(),
        "the emptied base lists no rows",
    );
}

#[test]
fn an_inline_answer_retires_the_scan_still_out() {
    type Answer = fn(&mut PathPicker, &[PathBuf], BaseId);

    let mut h = stoat::test_harness::TestHarness::default();
    let base = narrowing_base();
    let id = BaseId {
        identity: 5,
        len: base.len(),
    };
    let answers: [(&str, Answer); 3] = [
        ("an erased query over a base", |picker, base, id| {
            assert!(picker.begin_scan_with_base("", base, id).is_none());
        }),
        ("a walk refilter", |picker, _, _| picker.refilter("ma")),
        ("a base refilter", |picker, base, id| {
            picker.refilter_with_base("ma", base, id);
        }),
    ];

    for (answer, run) in answers {
        let mut picker = walked_picker(&mut h);
        let late = finished_scan(&mut picker, "m");
        run(&mut picker, &base, id);
        assert!(!lands(&mut picker, late), "{answer} retires the scan");
    }
}

/// Deferring the matching over a caller's base has to reach the same rows
/// as doing it inline, or a scope that starts scanning starts answering
/// differently.
#[test]
fn a_deferred_base_scan_lands_where_an_inline_one_does() {
    let mut h = stoat::test_harness::TestHarness::default();
    let base = narrowing_base();
    let id = BaseId {
        identity: 7,
        len: base.len(),
    };

    let inline = {
        let mut picker = walked_picker(&mut h);
        picker.refilter_with_base("main", &base, id);
        picker.picklist.filtered.clone()
    };

    let mut picker = walked_picker(&mut h);
    let (generation, scan) = picker
        .begin_scan_with_base("main", &base, id)
        .expect("a scan");
    let sink = picker.scan_sink();
    sink.send((generation, scan.run().expect("a current scan reports")))
        .expect("listening");
    assert!(picker.pump_scan(), "the result landed");

    assert_eq!(picker.picklist.filtered, inline);
    assert!(!inline.is_empty(), "and the query matched something");
}

/// Settling a base-fed picker catches up against the base it was filtering.
///
/// The walk holds a different set, so settling against that would answer a
/// question the picker was never asked. The two are deliberately disjoint
/// here, which is what makes the wrong one visible.
#[test]
fn settling_a_base_fed_picker_uses_that_base_not_the_walk() {
    let mut h = stoat::test_harness::TestHarness::default();
    let mut picker = walked_picker(&mut h);

    let base = vec![p("/repo/scoped/keeper.rs"), p("/repo/scoped/other.rs")];
    let id = BaseId {
        identity: 11,
        len: base.len(),
    };
    let (_, _scan) = picker
        .begin_scan_with_base("keep", &base, id)
        .expect("a scan");

    // The typed query moved on before the scan could land.
    picker.settle_scan_with_base("keeper", &base, id);

    let rows: Vec<&PathBuf> = picker
        .picklist
        .filtered
        .iter()
        .map(|&i| &picker.picklist.base[i])
        .collect();
    assert_eq!(
        rows,
        vec![&p("/repo/scoped/keeper.rs")],
        "the row comes from the caller's base, which the walk does not hold",
    );
}

#[test]
fn settling_takes_the_rows_the_typed_query_wants() {
    let mut h = stoat::test_harness::TestHarness::default();
    let mut picker = walked_picker(&mut h);

    // A scan is out for a query the user has already typed past.
    let (orphaned, scan) = picker.begin_scan("m").expect("a scan");

    picker.settle_scan("mai");
    assert_eq!(
        answered_query(&picker),
        Some("mai"),
        "settling answers what is typed rather than waiting on what is out"
    );

    let sink = picker.scan_sink();
    sink.send((orphaned, scan.run().expect("settling does not cancel")))
        .expect("listening");
    assert!(
        !picker.pump_scan(),
        "and the scan it overtook can no longer land"
    );
}

/// A scan the next keystroke supersedes gives up where it stands.
///
/// The generation guard already drops such a result on arrival, which
/// spares the paint but not the scoring. Over a large repository a burst is
/// one full scan per keystroke, all but the last for nobody.
#[test]
fn a_superseded_scan_gives_up_rather_than_finishing() {
    let mut h = stoat::test_harness::TestHarness::default();
    let mut picker = walked_picker(&mut h);

    let (_, outrun) = picker.begin_scan("m").expect("a scan");
    let rows = picker.picklist.filtered.clone();

    // Starting the next query is what tells the one before it to stop.
    picker.begin_scan("ma").expect("a scan");

    assert!(
        outrun.run().is_none(),
        "the outrun scan reports nothing rather than a ranking",
    );
    assert_eq!(
        picker.picklist.filtered, rows,
        "and the rows on display stay as they were",
    );
}
