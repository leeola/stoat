use ast_grep_core::Pattern;
use crossterm::event::{Event, KeyModifiers, MouseEvent, MouseEventKind};
use std::path::{Path, PathBuf};
use stoat::{
    EventLoop,
    code_search::{SearchMatch, SearchMode, ast, ast::AstLang},
    debounce::{CODE_SEARCH_AST_DEBOUNCE, CODE_SEARCH_DEBOUNCE},
    display_map::DisplayPoint,
    picker::PreviewSource,
    render::modal_surfaces,
    test_harness::{TestHarness, editor, large_text},
};

/// Show `focus` out of `files`, all of them in the repository at `/repo`.
fn show_file(files: &[(&str, &str)], focus: &str) -> TestHarness {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/repo");
    for (name, contents) in files {
        h.fake_fs()
            .insert_file(root.join(name), contents.as_bytes());
    }
    h.stoat.active_workspace_mut().git_root = root.clone();
    stoat::action_handlers::dispatch(
        &mut h.stoat,
        &stoat_action::OpenFile {
            path: root.join(focus),
        },
    );
    h.settle();
    h
}

/// Open the code-search modal with a `.rs` file focused, leaving it in regex
/// mode. The focused rust buffer resolves rust as the target language, so
/// Shift-Tab into AST mode is available.
fn open_over_focused(files: &[(&str, &str)], focus: &str) -> TestHarness {
    let mut h = show_file(files, focus);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCodeSearch);
    h
}

/// Open the code-search modal with a `.rs` file focused, then Shift-Tab into
/// AST mode.
fn open_ast_over(files: &[(&str, &str)], focus: &str) -> TestHarness {
    let mut h = open_over_focused(files, focus);
    h.type_keys("backtab");
    h
}

/// Type an AST `query` and fire the longer AST debounce so the scan lands.
fn run_ast_query(h: &mut TestHarness, query: &str) {
    h.type_text(query);
    h.settle();
    h.advance_clock(CODE_SEARCH_AST_DEBOUNCE);
}

fn open_over(files: &[(&str, &str)]) -> TestHarness {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/repo");
    for (name, contents) in files {
        h.fake_fs()
            .insert_file(root.join(name), contents.as_bytes());
    }
    h.stoat.active_workspace_mut().git_root = root;
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCodeSearch);
    h
}

/// Type `query`, arm the debounce, then fire it so the streamed scan lands.
fn run_query(h: &mut TestHarness, query: &str) {
    h.type_text(query);
    h.settle();
    h.advance_clock(CODE_SEARCH_DEBOUNCE);
}

/// The prompt's text, for asserting what a recall wrote into it.
fn prompt_text(h: &TestHarness) -> String {
    let ws = h.stoat.active_workspace();
    h.stoat
        .code_search
        .as_ref()
        .expect("the modal is open")
        .input
        .text(ws)
}

/// Alt-Up walks back through submitted queries, newest first, and Alt-Down
/// walks toward the newest again.
#[test]
fn alt_up_and_alt_down_walk_the_submitted_queries() {
    let mut h = open_over(&[("a.rs", "alpha\nbeta\n")]);
    run_query(&mut h, "alpha");
    h.type_keys("enter");

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCodeSearch);
    run_query(&mut h, "beta");
    h.type_keys("enter");

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCodeSearch);
    h.type_keys("alt-up");
    assert_eq!(prompt_text(&h), "beta", "the newest query comes back first");
    h.type_keys("alt-up");
    assert_eq!(prompt_text(&h), "alpha", "and the one before it next");
    h.type_keys("alt-down");
    assert_eq!(prompt_text(&h), "beta", "Alt-Down walks toward the newest");
}

/// A recalled query re-arms the scan, so the recall lists matches rather
/// than filling the prompt over an empty list.
#[test]
fn a_recalled_query_re_runs_the_scan() {
    let mut h = open_over(&[("a.rs", "alpha\nbeta\n")]);
    run_query(&mut h, "alpha");
    h.type_keys("enter");

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCodeSearch);
    h.type_keys("alt-up");
    h.settle();
    h.advance_clock(CODE_SEARCH_DEBOUNCE);

    assert_eq!(prompt_text(&h), "alpha", "the recall filled the prompt");
    assert_eq!(
        h.stoat.code_search.as_ref().expect("open").matches.len(),
        1,
        "and the scan ran for it"
    );
}

/// A folder without a watch raises no event for a file made there, so a search
/// reads the disk and not the list that the index build left.
#[test]
fn a_search_in_an_unwatched_folder_finds_a_later_file() {
    let mut h = TestHarness::default();
    h.fake_fs().insert_file("/repo/a.rs", "needle\n");
    h.fake_git().add_repo("/repo");
    h.fake_fs_watcher().fail_watches_of("/repo");
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");
    h.stoat.start_index_build();
    h.settle();
    h.stoat.drain_index_updates();

    h.fake_fs().insert_file("/repo/b.rs", "needle\n");
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCodeSearch);
    run_query(&mut h, "needle");

    let finder = h.stoat.code_search.as_ref().expect("the modal is open");
    let mut found: Vec<&Path> = finder.matches.iter().map(|m| &*m.path).collect();
    found.sort();
    assert_eq!(found, ["/repo/a.rs", "/repo/b.rs"].map(Path::new));
}

/// The needle filters the walk, so typing narrows what Alt-Up reaches.
#[test]
fn the_typed_text_is_the_needle_the_walk_filters_on() {
    let mut h = open_over(&[("a.rs", "alpha\nbeta\n")]);
    run_query(&mut h, "alpha");
    h.type_keys("enter");
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCodeSearch);
    run_query(&mut h, "beta");
    h.type_keys("enter");

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCodeSearch);
    run_query(&mut h, "al");
    h.type_keys("alt-up");

    assert_eq!(
        prompt_text(&h),
        "alpha",
        "the needle skips the newer query it does not match"
    );
}
/// Open `name` under the root, type `insert` into it, and leave it dirty
/// and unsaved, then open the code-search modal over the workspace.
fn open_over_with_edit(files: &[(&str, &str)], name: &str, insert: &str) -> TestHarness {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/repo");
    for (file, contents) in files {
        h.fake_fs()
            .insert_file(root.join(file), contents.as_bytes());
    }
    h.stoat.active_workspace_mut().git_root = root.clone();

    h.open_file(&root.join(name));
    h.settle();
    h.type_keys("i");
    h.type_text(insert);
    h.type_keys("escape");
    h.settle();

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCodeSearch);
    h
}

/// A search reads the buffer the user is editing, not the file behind it.
/// The word typed here exists nowhere on disk.
#[test]
fn an_unsaved_edit_is_searchable() {
    let mut h = open_over_with_edit(&[("a.rs", "fn saved() {}\n")], "a.rs", "// scribbled\n");
    run_query(&mut h, "scribbled");

    let finder = h.stoat.code_search.as_ref().expect("modal open");
    assert_eq!(
        finder.matches.len(),
        1,
        "the unsaved word matches: {:?}",
        finder.matches,
    );
    assert!(finder.matches[0].path.ends_with("a.rs"));
}

/// The overlay replaces the file rather than adding to it, so text present
/// only on disk does not match while the buffer over it is edited.
#[test]
fn a_dirty_buffer_hides_what_only_disk_holds() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/repo");
    h.fake_fs()
        .insert_file(root.join("a.rs"), b"fn kept() {}\n");
    h.stoat.active_workspace_mut().git_root = root.clone();

    h.open_file(&root.join("a.rs"));
    h.settle();
    h.type_keys("i");
    h.type_text("// edited\n");
    h.type_keys("escape");
    h.settle();

    // The file moves on under the open buffer, which is what an external
    // write does. The buffer never saw this word, so a search that reads
    // the buffer must not find it.
    h.fake_fs()
        .insert_file(root.join("a.rs"), b"fn kept() {}\nfn disk_only() {}\n");

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCodeSearch);
    run_query(&mut h, "disk_only");

    let finder = h.stoat.code_search.as_ref().expect("modal open");
    assert!(
        finder.matches.is_empty(),
        "text only on disk must not match under a dirty buffer: {:?}",
        finder.matches,
    );
}

/// A buffer the walk never offers still matches, which is what lets a file
/// that has never been written show up at all.
#[test]
fn a_dirty_buffer_outside_the_walk_still_matches() {
    // The walk is rooted at /repo, so a buffer under /elsewhere is never
    // offered to it.
    let mut h = TestHarness::default();
    h.fake_fs()
        .insert_file(PathBuf::from("/elsewhere/b.rs"), b"fn other() {}\n");
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");

    h.open_file(Path::new("/elsewhere/b.rs"));
    h.settle();
    h.type_keys("i");
    h.type_text("// offsite\n");
    h.type_keys("escape");
    h.settle();

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCodeSearch);
    run_query(&mut h, "offsite");

    let finder = h.stoat.code_search.as_ref().expect("modal open");
    assert_eq!(
        finder.matches.len(),
        1,
        "an unwalked dirty buffer still matches: {:?}",
        finder.matches,
    );
}

/// The offset a match reports has to index the text it was found in, since
/// selecting it jumps the live buffer to that byte.
#[test]
fn a_match_offset_indexes_the_edited_buffer() {
    let inserted = "// pad pad pad\n";
    let mut h = open_over_with_edit(&[("a.rs", "fn target() {}\n")], "a.rs", inserted);
    run_query(&mut h, "target");

    let finder = h.stoat.code_search.as_ref().expect("modal open");
    assert_eq!(finder.matches.len(), 1, "one match: {:?}", finder.matches);
    let found = &finder.matches[0];

    let text = {
        let ws = h.stoat.active_workspace();
        let id = ws
            .buffers
            .id_for_path(Path::new("/repo/a.rs"))
            .expect("the buffer is open");
        let buffer = ws.buffers.get(id).expect("the buffer is open");
        let read = buffer.read().expect("buffer poisoned");
        read.snapshot.visible_text.to_string()
    };
    assert!(
        text[found.offset..].starts_with("target"),
        "offset {} must land on the match in the buffer, found {:?}",
        found.offset,
        &text[found.offset..(found.offset + 10).min(text.len())],
    );
    assert!(
        found.offset > inserted.len() - 2,
        "and must have moved past the inserted text, got {}",
        found.offset,
    );
}

/// Twelve matches over a viewport of six, so a page is three rows and both
/// ends clamp within two pages.
#[test]
fn paging_steps_half_the_viewport_and_clamps() {
    let lines: String = (0..12).map(|i| format!("fn hit{i}() {{}}\n")).collect();
    let mut h = open_over(&[("a.rs", &lines)]);
    run_query(&mut h, "hit");

    let finder = h.stoat.code_search.as_mut().expect("modal open");
    assert_eq!(finder.matches.len(), 12);
    finder.viewport_rows = Some(6);

    finder.page(1);
    assert_eq!(finder.selected, 3, "a page down is half the viewport");
    finder.page(1);
    assert_eq!(finder.selected, 6);
    finder.page(-1);
    assert_eq!(finder.selected, 3, "a page up steps back by the same half");

    finder.page(1);
    finder.page(1);
    finder.page(1);
    assert_eq!(
        finder.selected, 11,
        "paging past the end clamps to the last"
    );
    finder.page(-1);
    finder.page(-1);
    finder.page(-1);
    finder.page(-1);
    finder.page(-1);
    assert_eq!(
        finder.selected, 0,
        "paging past the start clamps to the first"
    );
}

/// The viewport is only unset between opening the modal and its first
/// render, a window the harness closes on its own, so it is cleared here to
/// reach the fallback path.
#[test]
fn paging_with_an_unset_viewport_steps_one_row() {
    let lines: String = (0..4).map(|i| format!("fn hit{i}() {{}}\n")).collect();
    let mut h = open_over(&[("a.rs", &lines)]);
    run_query(&mut h, "hit");

    let finder = h.stoat.code_search.as_mut().expect("modal open");
    finder.viewport_rows = None;

    finder.page(1);
    assert_eq!(finder.selected, 1, "an unset viewport steps a single row");
}

/// The unit tests above call `page` directly and so cannot see the keymap.
/// This covers the wiring instead. Ctrl-f has to reach the handler rather
/// than doing nothing, which is the whole point of the item.
#[test]
fn ctrl_f_pages_the_code_search_selection() {
    let lines: String = (0..12).map(|i| format!("fn hit{i}() {{}}\n")).collect();
    let mut h = open_over(&[("a.rs", &lines)]);
    run_query(&mut h, "hit");
    let _ = h.snapshot();

    let before = h.stoat.code_search.as_ref().expect("modal open").selected;
    assert_eq!(before, 0);
    let viewport = h
        .stoat
        .code_search
        .as_ref()
        .expect("modal open")
        .viewport_rows
        .expect("the render stamped the viewport");

    h.type_keys("ctrl-f");
    assert_eq!(
        h.stoat.code_search.as_ref().expect("modal open").selected,
        viewport.div_ceil(2).max(1),
        "Ctrl-F pages down by half the rendered list height"
    );

    h.type_keys("ctrl-b");
    assert_eq!(
        h.stoat.code_search.as_ref().expect("modal open").selected,
        0,
        "Ctrl-B pages back up"
    );
}

#[test]
fn typing_a_pattern_streams_matches() {
    let mut h = open_over(&[
        ("a.rs", "fn alpha() {}\nfn beta() {}\n"),
        ("b.rs", "fn alpha_again() {}\n"),
    ]);
    run_query(&mut h, "alpha");

    let finder = h.stoat.code_search.as_ref().expect("code search open");
    let mut snippets: Vec<&str> = finder.matches.iter().map(|m| m.snippet.as_str()).collect();
    snippets.sort();
    assert_eq!(snippets, ["fn alpha() {}", "fn alpha_again() {}"]);
}

/// The workspace scan answers the smart-case rule the buffer search does,
/// so an all-lowercase query reaches a hit of any case.
#[test]
fn a_lowercase_query_reaches_an_uppercase_hit() {
    let mut h = open_over(&[("a.rs", "fn Alpha() {}\n")]);
    run_query(&mut h, "alpha");

    let finder = h.stoat.code_search.as_ref().expect("code search open");
    let snippets: Vec<&str> = finder.matches.iter().map(|m| m.snippet.as_str()).collect();
    assert_eq!(snippets, ["fn Alpha() {}"]);
}

/// Turning smart case off holds every query to the case it was typed in.
#[test]
fn a_case_sensitive_setting_holds_a_query_to_its_case() {
    let mut h = open_over(&[("a.rs", "fn Alpha() {}\n")]);
    h.stoat.settings.search_smart_case = Some(false);
    run_query(&mut h, "alpha");

    let finder = h.stoat.code_search.as_ref().expect("code search open");
    let snippets: Vec<&str> = finder.matches.iter().map(|m| m.snippet.as_str()).collect();
    assert_eq!(snippets, [] as [&str; 0]);
}

/// The scan runs the regex over a file's whole text, so an anchor has to
/// mean a line boundary or it would only ever reach the first line.
#[test]
fn an_anchor_matches_a_line_rather_than_the_file() {
    let mut h = open_over(&[("a.rs", "alpha\nbeta\n")]);
    run_query(&mut h, "^beta");

    let finder = h.stoat.code_search.as_ref().expect("code search open");
    let snippets: Vec<&str> = finder.matches.iter().map(|m| m.snippet.as_str()).collect();
    assert_eq!(snippets, ["beta"]);
}

/// A session walks the tree once and scans what that walk found from then
/// on, so a refined query has to still reach every file. A cache missing
/// what the first query did not match would show up here as the broader
/// second query finding less than the narrower first one.
#[test]
fn a_refined_query_still_reaches_every_file() {
    let mut h = open_over(&[
        ("a.rs", "fn alpha() {}\n"),
        ("b.rs", "fn alphabet() {}\n"),
        ("c.rs", "fn alphanumeric() {}\n"),
    ]);
    run_query(&mut h, "fn");
    run_query(&mut h, " alpha");

    let finder = h.stoat.code_search.as_ref().expect("code search open");
    let mut snippets: Vec<&str> = finder.matches.iter().map(|m| m.snippet.as_str()).collect();
    snippets.sort();
    assert_eq!(
        snippets,
        ["fn alpha() {}", "fn alphabet() {}", "fn alphanumeric() {}"]
    );
}

/// The one walk per session is what a file appearing afterwards makes
/// visible. A modal lives for seconds and is reopened per search, so a
/// query never seeing a file created under it is the accepted price of not
/// re-walking the tree per keystroke.
#[test]
fn a_file_created_after_the_first_query_does_not_match_the_next() {
    let mut h = open_over(&[("a.rs", "fn alpha() {}\n")]);
    run_query(&mut h, "fn");

    h.fake_fs()
        .insert_file(PathBuf::from("/repo/b.rs"), b"fn alpha_again() {}\n");
    run_query(&mut h, " alpha");

    let finder = h.stoat.code_search.as_ref().expect("code search open");
    let snippets: Vec<&str> = finder.matches.iter().map(|m| m.snippet.as_str()).collect();
    assert_eq!(
        snippets,
        ["fn alpha() {}"],
        "the second query scans the first walk, which predates b.rs"
    );
}

/// One cache serves both modes, since Shift-Tab switches mode inside a
/// session and either mode walks the same root. The regex query here is what
/// walks. The AST scan after it reads what that walk found, which is why the
/// file written in between does not match.
#[test]
fn ast_mode_scans_the_walk_regex_mode_published() {
    let mut h = open_over_focused(&[("a.rs", "fn alpha() {}\n")], "a.rs");
    run_query(&mut h, "alpha");

    h.fake_fs()
        .insert_file(PathBuf::from("/repo/b.rs"), b"fn alpha() {}\n");
    h.type_keys("backtab");
    h.settle();
    h.advance_clock(CODE_SEARCH_AST_DEBOUNCE);

    let finder = h.stoat.code_search.as_ref().expect("code search open");
    assert_eq!(
        finder.matches.len(),
        1,
        "the AST scan reads the regex walk, which predates b.rs: {:?}",
        finder.matches,
    );
    assert!(finder.matches[0].path.ends_with("a.rs"));
}

#[test]
fn selecting_a_match_scrolls_the_preview_to_its_line() {
    let content: String = (0..20)
        .map(|i| if i == 14 { "target here\n" } else { "filler\n" })
        .collect();
    let mut h = open_over(&[("a.rs", &content)]);
    run_query(&mut h, "target");

    let preview_editor = {
        let finder = h.stoat.code_search.as_ref().expect("code search open");
        assert_eq!(finder.matches.len(), 1, "one match on line 15");
        finder.preview.editor
    };
    let scroll_row = h
        .stoat
        .active_workspace()
        .editors
        .get(preview_editor)
        .expect("preview editor")
        .scroll_row;
    // The match sits on line 14, and the preview puts it a third of the
    // way down its pane. No frame has measured the pane here, so the
    // third comes off Preview::ROWS_FALLBACK.
    assert_eq!(
        scroll_row,
        14 - (stoat::picker::Preview::ROWS_FALLBACK / 3) as u32,
        "the preview scrolls the match line a third of the way down"
    );
}

#[test]
fn enter_opens_the_file_at_the_match() {
    let mut h = open_over(&[("a.rs", "fn alpha() {}\nfn beta() {}\n")]);
    run_query(&mut h, "beta");
    h.type_keys("enter");

    assert!(h.stoat.code_search.is_none(), "selecting closes the modal");
    let (buffer_id, offset) = h.stoat.focused_cursor_pos().expect("focused cursor");
    let ws = h.stoat.active_workspace();
    let buffer = ws.buffers.get(buffer_id).expect("buffer");
    let row = buffer
        .read()
        .expect("poisoned")
        .rope()
        .offset_to_point(offset)
        .row;
    assert_eq!(row, 1, "the cursor lands on beta's line");
}

/// The preview first reads the start of a file. It reads on for a match further
/// down, and says so for one past the most that it reads.
#[test]
fn the_preview_shows_a_match_far_down_a_closed_file() {
    let word = |line: usize| match line {
        10_000 | 60_000 | 66_000 => "needle",
        _ => "filler",
    };
    let text: String = (1..=70_000)
        .map(|line| format!("{} {line:>8}\n", word(line)))
        .collect();
    let mut h = open_over(&[("big.txt", &text)]);
    h.resize(120, 30);
    run_query(&mut h, "needle");

    let panes = ["", "down", "down", "up"].map(|key| {
        h.type_keys(key);
        let frame = h.snapshot().content.clone();
        frame
            .lines()
            .filter_map(|row| match row.split('│').collect::<Vec<_>>()[..] {
                [_, _, preview, _] => Some(preview.split_whitespace().collect::<Vec<_>>()),
                _ => None,
            })
            .filter(|words| !words.is_empty())
            .map(|words| words.join(" "))
            .collect::<Vec<_>>()
    });

    let rows = modal_surfaces::modal_preview_rows(&h.stoat).expect("a preview pane");
    let around = |line: usize| -> Vec<String> {
        let top = line - rows / 3;
        (top..top + rows)
            .map(|line| format!("{line} {} {line}", word(line)))
            .collect()
    };
    let past = vec!["<past the first 1 MiB>".to_owned()];
    assert_eq!(
        panes,
        [around(10_000), around(60_000), past, around(60_000)]
    );
}

/// The first match of `query` in a file of 1,000 lines, shown in the preview.
/// Line 500 holds `needle` twice and line 700 once. Any other line holds its
/// number.
fn open_over_long_file(query: &str) -> TestHarness {
    let text: String = (1..=1000)
        .map(|line| match line {
            500 => "needle needle\n".to_owned(),
            700 => "needle\n".to_owned(),
            _ => format!("{line}\n"),
        })
        .collect();
    let mut h = open_over(&[("long.txt", &text)]);
    h.resize(120, 30);
    run_query(&mut h, query);
    h.snapshot();
    h.settle();
    h
}

/// One notch of the wheel down over the preview.
fn wheel_down(h: &mut TestHarness) {
    let pane = modal_surfaces::boxed_modal_surfaces(&h.stoat)
        .and_then(|surfaces| surfaces.preview)
        .expect("a preview pane");
    h.stoat.update(Event::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: pane.x + 2,
        row: pane.y + 2,
        modifiers: KeyModifiers::NONE,
    }));
}

fn preview_rows(h: &TestHarness) -> u32 {
    modal_surfaces::modal_preview_rows(&h.stoat).expect("a preview pane") as u32
}

/// The 1-based line in the row of the preview where a match stands.
fn line_in_match_row(h: &TestHarness) -> u32 {
    let editor = modal_surfaces::modal_preview_editor(&h.stoat).expect("a preview pane");
    h.stoat.active_workspace().editors[editor].scroll_row + preview_rows(h) / 3 + 1
}

/// The page keys move the preview by half its rows and the wheel moves it by
/// three. It stays there while the run loop turns and while more matches land.
#[test]
fn the_preview_pages_and_stays_where_it_was_left() {
    let mut h = open_over_long_file("needle");
    let half = preview_rows(&h) / 2;

    let mut lines = vec![line_in_match_row(&h)];
    for key in ["ctrl-d", "ctrl-d", "ctrl-u"] {
        h.type_keys(key);
        h.snapshot();
        lines.push(line_in_match_row(&h));
    }

    wheel_down(&mut h);
    h.snapshot();
    lines.push(line_in_match_row(&h));

    let finder = h.stoat.code_search.as_mut().expect("code search open");
    finder.push_matches(finder.matches.clone());
    h.snapshot();
    lines.push(line_in_match_row(&h));

    let wheeled = 500 + half + 3;
    assert_eq!(
        lines,
        [
            500,
            500 + half,
            500 + 2 * half,
            500 + half,
            wheeled,
            wheeled
        ]
    );
}

/// `C-d` and the wheel stop at the last page of the preview's text. A match near
/// the end leaves the preview past that page, and neither moves it back up.
#[test]
fn the_preview_stops_at_the_end_of_its_text() {
    let lines = ["970", "995"].map(|query| {
        let mut h = open_over_long_file(query);
        let mut lines = vec![line_in_match_row(&h)];
        for key in ["ctrl-d", "ctrl-d", "ctrl-d", "wheel", "ctrl-u"] {
            match key {
                "wheel" => wheel_down(&mut h),
                key => h.type_keys(key),
            }
            lines.push(line_in_match_row(&h));
        }
        lines
    });

    assert_eq!(
        lines,
        [
            vec![970, 980, 988, 988, 988, 978],
            vec![995, 995, 995, 995, 995, 985],
        ],
    );
}

/// A preview that was paged away from its match returns to the match that a
/// step selects, on another line and on the same one. A list that shrinks under
/// the selection, a resize, another query with the same first match, and an
/// open of the file return it too.
#[test]
fn a_paged_preview_returns_to_the_match() {
    let acts: [fn(&mut TestHarness); 6] = [
        |h| h.type_keys("down"),
        |h| h.type_keys("down down"),
        |h| {
            let finder = h.stoat.code_search.as_mut().expect("code search open");
            finder.matches.drain(..2);
        },
        |h| h.resize(120, 40),
        |h| {
            h.type_keys("backspace");
            h.advance_clock(CODE_SEARCH_DEBOUNCE);
        },
        |h| h.open_file(Path::new("/repo/long.txt")),
    ];

    let shown = acts.map(|act| {
        let mut h = open_over_long_file("needle");
        h.type_keys("ctrl-d");
        let paged = line_in_match_row(&h) != 500;

        act(&mut h);
        h.snapshot();
        h.settle();
        let finder = h.stoat.code_search.as_ref().expect("code search open");
        let of_buffer = matches!(finder.preview.source(), Some(PreviewSource::Buffer(_)));
        (paged, line_in_match_row(&h), of_buffer)
    });

    assert_eq!(
        shown,
        [
            (true, 500, false),
            (true, 700, false),
            (true, 700, false),
            (true, 500, false),
            (true, 500, false),
            (true, 500, true),
        ],
    );
}

/// Line 49 has 200,000 chars, which take many rows in the preview. A match below
/// it stands in the row where any match stands, in a text whose rows are laid
/// out at once, in one that the pool lays out, and near the end of a text.
#[test]
fn the_preview_shows_a_match_below_a_huge_line() {
    let shown = [(60, "^50$"), (1000, "^50$"), (1000, "^995$")].map(|(lines, query)| {
        let text: String = (1..=lines)
            .map(|line| match line {
                49 => format!("{}\n", "x".repeat(200_000)),
                _ => format!("{line}\n"),
            })
            .collect();
        let mut h = open_over(&[("huge.txt", &text)]);
        h.resize(120, 30);
        run_query(&mut h, query);
        h.snapshot();
        h.settle();

        let at = preview_rows(&h) / 3;
        let editor = modal_surfaces::modal_preview_editor(&h.stoat).expect("a preview pane");
        let editor = &mut h.stoat.active_workspace_mut().editors[editor];
        let row = DisplayPoint::new(editor.scroll_row + at, 0);
        let point = editor.display_map.snapshot().display_to_buffer(row);
        point.map(|point| point.row + 1)
    });

    assert_eq!(shown, [Some(50), Some(50), Some(995)]);
}

/// A pick in a large file waits for its text, and a pick in one that can no
/// longer be read moves no cursor.
#[test]
fn enter_lands_on_the_match_in_a_large_file() {
    let text = large_text("beta");
    let picked = |bytes: &[u8]| {
        let mut h = open_over_focused(&[("a.txt", "alpha\n"), ("big.txt", &text)], "a.txt");
        run_query(&mut h, "beta");
        h.fake_fs().insert_file("/repo/big.txt", bytes);
        h.type_keys("enter");
        (
            editor::focused_buffer_path(&h.stoat),
            h.primary_head_offset(),
        )
    };

    assert_eq!(
        [picked(text.as_bytes()), picked(b"caf\xe9\n")],
        [
            (PathBuf::from("/repo/big.txt"), 1 << 20),
            (PathBuf::from("/repo/a.txt"), 0),
        ],
    );
}

/// The pick opens the file in an editor that no paint has measured, so its view
/// lands in the rows that the pane has.
#[test]
fn enter_shows_the_match_in_a_low_window() {
    let rows: String = (1..=300)
        .map(|row| match row {
            200 => "beta\n".to_owned(),
            _ => format!("row {row}\n"),
        })
        .collect();
    let mut h = open_over_focused(&[("a.txt", "alpha\n"), ("long.txt", &rows)], "a.txt");
    run_query(&mut h, "beta");
    h.stoat.update(Event::Resize(40, 8));
    h.type_keys("enter");
    h.snapshot();

    let shown: Vec<String> = h
        .rendered_text()
        .lines()
        .filter_map(|line| Some(line.split_once('\u{2502}')?.1.trim_end().to_owned()))
        .collect();
    assert_eq!(
        shown,
        [
            "row 197", "row 198", "row 199", "beta", "row 201", "row 202", "row 203"
        ],
    );
}

#[test]
fn escape_disposes_the_scratch_buffers() {
    let mut h = TestHarness::default();
    let before = h.stoat.active_workspace().buffers.len();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCodeSearch);
    assert!(
        h.stoat.active_workspace().buffers.len() > before,
        "opening allocates the input and preview scratch buffers"
    );

    h.type_keys("escape");
    assert!(h.stoat.code_search.is_none(), "escape closes the modal");
    assert_eq!(
        h.stoat.active_workspace().buffers.len(),
        before,
        "closing disposes the scratch buffers"
    );
}

/// The pane behind the search takes the keys again when the search closes, so
/// the menu that opened the search has to be closed by then.
#[test]
fn the_search_leaves_the_space_menu() {
    let pane_behind = |close: &str| {
        let mut h = show_file(&[("a.rs", "alpha\nbeta\n")], "a.rs");
        h.type_keys("space /");
        run_query(&mut h, "beta");
        h.type_keys(close);

        let (_, offset) = h.stoat.focused_cursor_pos().expect("focused cursor");
        (h.stoat.focused_mode().to_owned(), offset)
    };
    assert_eq!(
        ["escape", "enter"].map(pane_behind),
        [("normal".to_owned(), 0), ("normal".to_owned(), 6)],
    );
}

#[test]
fn backtab_toggles_between_regex_and_ast() {
    let mut h = open_ast_over(&[("a.rs", "fn a() {}\n")], "a.rs");
    assert_eq!(
        h.stoat.code_search.as_ref().unwrap().mode,
        SearchMode::Ast,
        "open_ast_over lands in AST mode"
    );
    h.type_keys("backtab");
    assert_eq!(
        h.stoat.code_search.as_ref().unwrap().mode,
        SearchMode::Regex,
        "a second backtab returns to regex"
    );
}

/// The header's label names the mode, and in AST mode the language too.
#[test]
fn the_header_names_the_search_mode() {
    fn named_modes(h: &mut TestHarness) -> [bool; 2] {
        h.snapshot();
        let text = h.rendered_text();
        ["ast (rust)", "regex"]
            .map(|mode| text.contains(&format!("Search \u{00B7} {mode} \u{203A}")))
    }

    let mut h = open_ast_over(&[("a.rs", "fn a() {}\n")], "a.rs");
    let ast = named_modes(&mut h);
    h.type_keys("backtab");
    assert_eq!(
        (ast, named_modes(&mut h)),
        ([true, false], [false, true]),
        "the label names AST with its language, then regex after the toggle",
    );
}

#[test]
fn ast_mode_matches_target_language_and_skips_others() {
    let mut h = open_ast_over(
        &[("a.rs", "fn alpha() {}\n"), ("b.txt", "fn alpha() {}\n")],
        "a.rs",
    );
    run_ast_query(&mut h, "fn $NAME() {}");

    let finder = h.stoat.code_search.as_ref().unwrap();
    assert_eq!(
        finder.matches.len(),
        1,
        "only the rust file matches, the .txt is skipped"
    );
    assert!(finder.matches[0].path.ends_with("a.rs"));
}

/// The AST scan spreads the workspace over cores and over parse-cache
/// shards, so what it finds must not depend on which thread reached a file
/// or on how the paths hashed.
///
/// The reference stays serial and unsharded, which is what makes it a
/// reference rather than a second copy of the thing under test.
#[test]
fn a_fanned_ast_scan_finds_what_a_serial_one_does() {
    // Enough files to fill several shards and outrun one batch, and enough
    // shapes that a routing mistake drops a distinguishable match.
    let files: Vec<(String, String)> = (0..40)
        .map(|index| {
            (
                format!("src/mod{index}/file{index}.rs"),
                format!("fn f{index}() {{}}\nstruct S{index};\nfn g{index}() {{}}\n"),
            )
        })
        .collect();
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(name, text)| (name.as_str(), text.as_str()))
        .collect();

    let mut h = open_ast_over(&borrowed, "src/mod0/file0.rs");
    run_ast_query(&mut h, "fn $NAME() {}");

    let lang = AstLang::new(
        h.stoat
            .language_registry
            .for_path(Path::new("a.rs"))
            .expect("rust language"),
    );
    let pattern = Pattern::try_new("fn $NAME() {}", lang.clone()).expect("pattern compiles");
    let mut cache = ast::AstParseCache::new(ast::PARSE_CACHE_CAP);
    let mut expected = Vec::new();
    for (name, text) in &files {
        ast::ast_scan_file(
            text,
            &lang,
            &pattern,
            &PathBuf::from("/repo").join(name),
            &mut cache,
            &mut expected,
        );
    }

    let key = |m: &SearchMatch| (m.path.to_path_buf(), m.offset);
    let mut found: Vec<_> = h
        .stoat
        .code_search
        .as_ref()
        .expect("code search open")
        .matches
        .iter()
        .map(key)
        .collect();
    let mut expected: Vec<_> = expected.iter().map(key).collect();
    found.sort();
    expected.sort();

    assert!(!expected.is_empty(), "the fixture matches something");
    assert_eq!(found, expected, "the fan finds the serial scan's matches");
}

#[test]
fn ast_invalid_pattern_flags_the_placeholder() {
    let mut h = open_ast_over(&[("a.rs", "fn a() {}\n")], "a.rs");
    // Two top-level items are not a single ast-grep pattern node.
    h.type_text("fn a() {} fn b() {}");
    h.settle();
    let _ = h.snapshot();

    let finder = h.stoat.code_search.as_ref().unwrap();
    assert!(
        finder.invalid_pattern,
        "an unparseable pattern flags invalid"
    );
    assert!(finder.matches.is_empty());
}
