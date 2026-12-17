use serde_json::{Value, json};
use std::{
    path::PathBuf,
    process,
    time::{Duration, UNIX_EPOCH},
};
use stoat::{
    action_handlers, app,
    pane::Axis,
    session_report::{buffers, focus, layout, selection, session_info},
    test_fixture::{open_buffer, seed},
    test_harness::TestHarness,
    walkthrough,
    walkthrough::{Location, Walkthrough},
    window::MAIN_WINDOW,
    workspace::WorkspaceUid,
};
use stoat_action::Terminal;
use stoat_text::{Bias, SelectionGoal};

/// A fresh harness with `text` as `main.rs`, open in its focused pane and
/// with no paint yet, and the session's uid.
fn open_text(text: &str) -> (TestHarness, WorkspaceUid) {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("main.rs", text)]);
    open_buffer(&mut h, root.join("main.rs"));
    let uid = h.stoat.active_workspace().uid;
    (h, uid)
}

/// [`open_text`] on a 60-line file, with the file's lines.
fn sixty_line_file() -> (TestHarness, WorkspaceUid, Vec<String>) {
    let lines: Vec<String> = (1..=60).map(|n| format!("line {n}")).collect();
    let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
    let (h, uid) = open_text(&text);
    (h, uid, lines)
}

#[test]
fn session_info_names_the_workspace_and_its_focused_file() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("src/a.rs", "fn a() {}\n")]);
    open_buffer(&mut h, root.join("src/a.rs"));

    let ws = h.stoat.active_workspace();
    let last_active_ms = ws
        .last_active
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    assert_eq!(
        session_info(&h.stoat, ws.uid),
        json!({
            "uid": ws.uid.to_string(),
            "pid": process::id(),
            "name": "lsp-did-open-test",
            "git_root": "/lsp-did-open-test",
            "repo_root": null,
            "active": true,
            "last_active_ms": last_active_ms,
            "tab": 0,
            "tabs": 1,
            "workspaces": 1,
            "focus": "/lsp-did-open-test/src/a.rs",
        }),
    );
}

#[test]
fn focus_reports_the_file_its_cursor_and_the_lines_on_screen() {
    let (mut h, uid, _) = sixty_line_file();
    h.type_keys("3 0 j");
    h.snapshot();

    let (scroll_row, rows) = {
        let ws = h.stoat.active_workspace();
        let (editor_id, _) = ws.focused_editor().expect("an editor has focus");
        let editor = &ws.editors[editor_id];
        let rows = editor.viewport_rows.expect("a paint sized the editor");
        (editor.scroll_row, rows)
    };
    assert_eq!(
        focus(&mut h.stoat, uid, false)["editor"],
        json!({
            "path": "/lsp-did-open-test/main.rs",
            "relative_path": "main.rs",
            "dirty": false,
            "mode": "normal",
            "pinned": false,
            "diff_view": false,
            "line_count": 61,
            "cursor": { "line": 31, "col": 1 },
            "visible": { "first": scroll_row + 1, "last": scroll_row + rows },
        }),
    );
}

#[test]
fn focus_text_returns_exactly_the_visible_lines() {
    let (mut h, uid, lines) = sixty_line_file();
    h.type_keys("3 0 j");
    h.snapshot();

    let report = focus(&mut h.stoat, uid, true);
    let editor = &report["editor"];
    let line = |end: &str| editor["visible"][end].as_u64().expect("a visible line") as usize;
    let expected: String = lines[line("first") - 1..line("last")]
        .iter()
        .map(|line| format!("{line}\n"))
        .collect();
    assert_eq!(editor["visible_text"], expected);
}

#[test]
fn focus_before_any_paint_reports_no_visible_lines() {
    let (mut h, uid, _) = sixty_line_file();

    let report = focus(&mut h.stoat, uid, true);
    assert_eq!(
        [
            &report["editor"]["visible"],
            &report["editor"]["visible_text"]
        ],
        [&Value::Null, &Value::Null],
    );
}

#[test]
fn focus_with_the_palette_open_names_it() {
    let mut h = TestHarness::with_size(80, 24);
    h.type_keys(":");

    let uid = h.stoat.active_workspace().uid;
    assert_eq!(focus(&mut h.stoat, uid, false)["modal"], "palette");
}

/// A two-stop tour over `main.rs`, stored where `open` reads it, whose
/// titled first stop carries one annotation.
fn store_tour(h: &mut TestHarness) {
    let text = "fn one() {}\nfn two() {}\n";
    let root = seed(h, &[("main.rs", text)]);
    let location = |range: &str| {
        let Ok(walkthrough::RangeSpec::Points(range)) = walkthrough::parse_range(range) else {
            panic!("{range} is an L:C-L:C range");
        };
        let snippet = walkthrough::snippet_for(text, range).expect("the range fits");
        Location {
            path: PathBuf::from("main.rs"),
            range,
            snippet,
        }
    };

    let mut tour = Walkthrough::new("tour".to_owned(), "Tour".to_owned(), None);
    tour.add_stop(
        Some("first".to_owned()),
        String::new(),
        location("1:1-1:11"),
        None,
        None,
    )
    .expect("append");
    tour.add_stop(None, String::new(), location("2:1-2:11"), None, None)
        .expect("append");
    let name = location("1:4-1:6");
    tour.add_annotation(
        "s1",
        None,
        name.range,
        name.snippet,
        "the name".to_owned(),
        String::new(),
    )
    .expect("s1 exists");

    h.fake_fs().insert_file(
        root.join(".stoat/walkthroughs/tour.json"),
        serde_json::to_string(&tour).expect("serialize"),
    );
}

#[test]
fn focus_names_the_open_tour_and_its_stop() {
    let mut h = TestHarness::with_size(80, 24);
    store_tour(&mut h);
    let uid = h.stoat.active_workspace().uid;

    action_handlers::walkthrough::open(&mut h.stoat, "tour");
    action_handlers::walkthrough::next_annotation(&mut h.stoat, 1);
    let on_annotation = focus(&mut h.stoat, uid, false)["walkthrough"].clone();

    action_handlers::walkthrough::next(&mut h.stoat, 1);
    let on_untitled = focus(&mut h.stoat, uid, false)["walkthrough"].clone();

    assert_eq!(
        [on_annotation, on_untitled],
        [
            json!({
                "slug": "tour",
                "title": "Tour",
                "stop": { "id": "s1", "index": 1, "count": 2, "title": "first" },
                "annotation": { "id": "a1", "label": "the name", "index": 1, "count": 1 },
            }),
            json!({
                "slug": "tour",
                "title": "Tour",
                "stop": { "id": "s2", "index": 2, "count": 2, "title": null },
                "annotation": null,
            }),
        ],
    );
}

#[test]
fn focus_without_a_tour_reports_null() {
    let mut h = TestHarness::with_size(80, 24);
    let uid = h.stoat.active_workspace().uid;
    assert_eq!(focus(&mut h.stoat, uid, false)["walkthrough"], Value::Null);
}

#[test]
fn focus_on_a_background_workspace_reports_inactive() {
    let mut h = TestHarness::with_size(80, 24);
    let background = h.stoat.active_workspace().uid;
    // WorkspaceUid::now reads the fake clock. Without this step, the new
    // workspace gets the same uid as the first one.
    h.advance_clock(Duration::from_secs(1));
    h.type_action("NewWorkspace()");
    h.type_keys(":");

    let report = focus(&mut h.stoat, background, false);
    assert_eq!(
        [&report["workspace"]["active"], &report["modal"]],
        [&json!(false), &Value::Null],
    );
}

#[test]
fn a_forward_selection_reports_its_first_and_last_byte() {
    let (mut h, uid) = open_text("abc\ndef\n");
    h.type_keys("v l l");

    assert_eq!(
        selection(&h.stoat, uid, false)["selections"],
        json!([{
            "primary": true,
            "reversed": false,
            "empty": false,
            "start": { "line": 1, "col": 1 },
            "end": { "line": 1, "col": 3 },
            "cursor": { "line": 1, "col": 3 },
            "range": "1:1-1:3",
        }]),
    );
}

#[test]
fn a_reversed_selection_keeps_its_cursor_on_the_start() {
    let (mut h, uid) = open_text("abc\ndef\n");
    h.type_keys("l l v h h");

    let report = selection(&h.stoat, uid, false);
    let first = &report["selections"][0];
    assert_eq!(
        (&first["reversed"], &first["cursor"]),
        (&json!(true), &first["start"]),
    );
}

#[test]
fn selection_text_returns_the_covered_bytes() {
    let (mut h, uid) = open_text("abc\ndef\n");
    h.type_keys("v l l");

    assert_eq!(
        selection(&h.stoat, uid, true)["selections"][0]["text"],
        "abc"
    );
}

#[test]
fn every_cursor_is_reported_with_the_primary_marked() {
    let (mut h, uid) = open_text("abc\ndef\n");
    h.type_action("AddSelectionBelow()");

    let report = selection(&h.stoat, uid, false);
    let primaries: Vec<&Value> = report["selections"]
        .as_array()
        .expect("a selection list")
        .iter()
        .map(|selection| &selection["primary"])
        .collect();
    assert_eq!(
        (&report["count"], primaries),
        (&json!(2), vec![&json!(false), &json!(true)]),
    );
}

#[test]
fn a_multibyte_column_counts_bytes() {
    let (mut h, uid) = open_text("\u{e9}a\n");
    h.type_keys("l");

    assert_eq!(
        selection(&h.stoat, uid, false)["selections"][0]["start"],
        json!({ "line": 1, "col": 3 }),
    );
}

#[test]
fn a_zero_width_selection_reports_empty() {
    let (mut h, uid) = open_text("abc\ndef\n");
    {
        let editor = app::focused_editor_mut(&mut h.stoat).expect("an editor has focus");
        let anchor = editor
            .display_map
            .buffer_snapshot()
            .anchor_at(0, Bias::Left);
        editor
            .selections
            .set_single_range(anchor, anchor, false, SelectionGoal::None);
    }

    let report = selection(&h.stoat, uid, false);
    let only = &report["selections"][0];
    let origin = json!({ "line": 1, "col": 1 });
    assert_eq!(
        [
            &only["empty"],
            &only["start"],
            &only["end"],
            &only["cursor"]
        ],
        [&json!(true), &origin, &origin, &origin],
    );
}

#[test]
fn buffers_lists_each_file_with_its_dirty_state_and_panes() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n"), ("b.rs", "fn b() {}\n")]);
    open_buffer(&mut h, root.join("a.rs"));
    h.stoat.active_workspace_mut().panes.split(Axis::Vertical);
    open_buffer(&mut h, root.join("b.rs"));
    h.edit_focused(0..0, "x");

    let uid = h.stoat.active_workspace().uid;
    assert_eq!(
        buffers(&h.stoat, uid)["buffers"],
        json!([
            {
                "path": "/lsp-did-open-test/a.rs",
                "relative_path": "a.rs",
                "dirty": false,
                "origin": "named",
                "preview": false,
                "read_only": false,
                "shown": [{ "tab": 0, "pane": 0 }],
            },
            {
                "path": "/lsp-did-open-test/b.rs",
                "relative_path": "b.rs",
                "dirty": true,
                "origin": "named",
                "preview": false,
                "read_only": false,
                "shown": [{ "tab": 0, "pane": 1 }],
            },
        ]),
    );
}

#[test]
fn a_scratch_buffer_lists_with_no_path() {
    let h = TestHarness::with_size(80, 24);

    let uid = h.stoat.active_workspace().uid;
    assert_eq!(
        buffers(&h.stoat, uid),
        json!({
            "count": 1,
            "buffers": [{
                "path": null,
                "relative_path": null,
                "dirty": false,
                "origin": "visited",
                "preview": false,
                "read_only": false,
                "shown": [{ "tab": 0, "pane": 0 }],
            }],
        }),
    );
}

/// A buffer that only an Extended Window shows reports that window and its
/// pane, whichever window holds the focus.
#[test]
fn a_buffer_shown_in_another_window_reports_its_window() {
    let mut h = TestHarness::with_size(80, 24);
    let w = h.open_window("left", 40, 10);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);
    h.stoat.focus_window(w);
    open_buffer(&mut h, root.join("a.rs"));

    let uid = h.stoat.active_workspace().uid;
    let shown = |h: &TestHarness| buffers(&h.stoat, uid)["buffers"][0]["shown"].clone();
    let from_left = shown(&h);
    h.stoat.focus_window(MAIN_WINDOW);

    assert_eq!(
        [from_left, shown(&h)],
        [
            json!([{ "window": "left", "pane": 0 }]),
            json!([{ "window": "left", "pane": 0 }])
        ],
    );
}

/// Every pane `area` in a `layout` report, taken out so the rest of the
/// report holds only what the report itself decides.
fn take_areas(report: &mut Value) -> Vec<Value> {
    let mut areas = Vec::new();
    for tab in report["tabs"].as_array_mut().expect("a tab list") {
        for pane in tab["panes"].as_array_mut().expect("a pane list") {
            areas.extend(pane.as_object_mut().expect("a pane object").remove("area"));
        }
    }
    areas
}

#[test]
fn layout_lists_the_panes_of_the_active_tab_with_their_geometry() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);
    open_buffer(&mut h, root.join("a.rs"));
    h.stoat.active_workspace_mut().panes.split(Axis::Vertical);
    action_handlers::dispatch(&mut h.stoat, &Terminal);
    h.snapshot();

    let uid = h.stoat.active_workspace().uid;
    let mut report = layout(&h.stoat, uid);
    let areas = take_areas(&mut report);
    assert_eq!(
        report,
        json!({
            "size": { "cols": 80, "rows": 24 },
            "window": "main",
            "active_tab": 0,
            "focus": "pane",
            "tabs": [{
                "index": 0,
                "title": "term",
                "active": true,
                "renamed": false,
                "panes": [
                    {
                        "index": 0,
                        "focused": false,
                        "widened": false,
                        "kind": "editor",
                        "title": "a.rs",
                        "path": "/lsp-did-open-test/a.rs",
                    },
                    {
                        "index": 1,
                        "focused": true,
                        "widened": false,
                        "kind": "terminal",
                        "title": "term",
                        "path": null,
                    },
                ],
            }],
            "windows": [],
            "docks": [],
        }),
    );

    let inside = |area: &Value| {
        let [x, y, width, height] =
            ["x", "y", "width", "height"].map(|key| area[key].as_u64().expect("a number"));
        width > 0 && height > 0 && x + width <= 80 && y + height <= 24
    };
    assert!(
        areas.len() == 2 && areas.iter().all(inside),
        "two non-empty pane areas inside the 80x24 terminal: {areas:?}"
    );
}

#[test]
fn a_parked_tab_lists_its_panes_without_geometry() {
    let mut h = TestHarness::with_size(80, 24);
    h.type_action("NewTab()");
    h.snapshot();

    let uid = h.stoat.active_workspace().uid;
    let report = layout(&h.stoat, uid);
    let parked_pane = json!({
        "index": 0,
        "focused": true,
        "widened": false,
        "kind": "editor",
        "title": "scratch",
        "path": null,
    });
    assert_eq!(
        (
            &report["active_tab"],
            &report["tabs"][0]["panes"],
            report["tabs"][1]["panes"][0].get("area").is_some(),
        ),
        (&json!(1), &json!([parked_pane]), true),
    );
}

/// What a `layout` report says about windows.
///
/// The fields are the name of the window that holds the focus, the number of
/// panes in tab 0, and each window layout as its name, whether it is seated,
/// its number of panes, and whether its first pane carries an `area`.
type WindowSummary = (Value, usize, Vec<(String, bool, usize, bool)>);

/// The [`WindowSummary`] of the `layout` report on the active session.
fn window_summary(h: &TestHarness) -> WindowSummary {
    let report = layout(&h.stoat, h.stoat.active_workspace().uid);
    let panes = |holder: &Value| holder["panes"].as_array().expect("a pane list").len();
    let windows = report["windows"]
        .as_array()
        .expect("a window list")
        .iter()
        .map(|window| {
            (
                window["name"].as_str().expect("a window name").to_owned(),
                window["seated"].as_bool().expect("a seated flag"),
                panes(window),
                window["panes"][0].get("area").is_some(),
            )
        })
        .collect();
    (report["window"].clone(), panes(&report["tabs"][0]), windows)
}

#[test]
fn layout_lists_the_seated_window_with_geometry() {
    let mut h = TestHarness::with_size(80, 24);
    let w = h.open_window("left", 40, 10);
    h.stoat.focus_window(w);
    h.snapshot();

    assert_eq!(
        window_summary(&h),
        (json!("left"), 1, vec![("left".to_owned(), true, 1, true)]),
    );
}

#[test]
fn layout_lists_a_parked_window_layout_without_geometry() {
    let mut h = TestHarness::with_size(80, 24);
    h.open_window("left", 40, 10);
    h.snapshot();

    assert_eq!(
        window_summary(&h),
        (json!("main"), 1, vec![("left".to_owned(), false, 1, false)]),
    );
}

#[test]
fn a_changes_view_pane_reports_its_kind_and_title() {
    let mut h = TestHarness::with_size(80, 24);
    h.cover_with_diff_changes(false);

    let report = layout(&h.stoat, h.stoat.active_workspace().uid);
    let pane = &report["tabs"][0]["panes"][0];
    assert_eq!(
        (&pane["kind"], &pane["title"], &pane["widened"]),
        (&json!("diff_changes"), &json!("diff-changes"), &json!(true)),
    );
}
