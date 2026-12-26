use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
};
use stoat::{
    EventLoop,
    action_handlers::dispatch,
    host::FsHost,
    keymap_state::{ActiveModal, active_modal},
    table::{self, TABLE_RUN_DEBOUNCE, TableFocus},
    test_harness::TestHarness,
};
use stoat_action::{OpenQueryFinder, SetTheme, ShowText};
use stoatty_protocol::command::{Command, decode_stream};

const ORDERS: &str = "[{\"id\": 1, \"status\": \"paid\"}, {\"id\": 2, \"status\": \"open\"}]\n";

/// The query `paid` as a save writes it over `orders.json`, and its steps.
const PAID: &str = "from \"orders.json\"\nfilter status == \"paid\"\n";
const PAID_STEPS: &str = "filter status == \"paid\"";

/// A workspace at `/test` with three files that saves `queries`, each a name and its
/// text.
fn saving(queries: &[(&str, &str)]) -> TestHarness {
    let mut h = TestHarness::with_size(80, 16);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/test");
    h.write_file("orders.json", ORDERS);
    h.write_file("sales.csv", "region,revenue\nwest,120\n");
    h.write_file("a.rs", "fn a() {}\n");
    for (name, text) in queries {
        h.write_file(&format!(".stoat/queries/{name}.kit"), text);
    }
    h
}

/// The workspace of [`saving`] with `query` typed over `orders.json`.
fn querying(query: &str, queries: &[(&str, &str)]) -> TestHarness {
    let mut h = saving(queries);
    h.open_file(Path::new("/test/orders.json"));
    h.settle();
    h.type_keys("space T q i");
    h.type_text(query);
    h.type_keys("Escape");
    h
}

/// Opens `file` in the focused pane and the finder over it.
fn find_over(h: &mut TestHarness, file: &str) {
    h.open_file(&Path::new("/test").join(file));
    h.settle();
    open_finder(h);
}

fn open_finder(h: &mut TestHarness) {
    h.type_keys(":");
    h.type_text("query-open");
    h.type_keys("Enter");
}

/// What a key leaves of the finder and the focused pane.
#[derive(Clone, Debug, PartialEq)]
struct Left {
    finder: bool,
    /// The name of the file the pane shows.
    file: Option<String>,
    /// The text of the pane's query, and what has the keys of its table.
    query: Option<(String, TableFocus)>,
    status: Option<String>,
}

fn left(h: &TestHarness) -> Left {
    let ws = h.stoat.active_workspace();
    let file = h
        .stoat
        .focused_file_buffer()
        .and_then(|buffer| ws.buffers.path_for(buffer))
        .and_then(|path| Some(path.file_name()?.to_string_lossy().into_owned()));
    let query = table::query_table_id(ws).map(|id| {
        let table = &ws.tables[id];
        (h.buffer_text(table.query_buffer), table.focus)
    });
    Left {
        finder: h.stoat.query_finder.is_some(),
        file,
        query,
        status: h.stoat.pending_message.clone(),
    }
}

/// The row the open finder has selected.
fn selected(h: &TestHarness) -> Option<usize> {
    let finder = h.stoat.query_finder.as_ref()?;
    Some(finder.picker.selected())
}

/// The finder closed over `file`, with `query` in its Query Editor, which has the keys.
fn written(file: &str, query: &str) -> Left {
    Left {
        finder: false,
        file: Some(file.to_string()),
        query: Some((query.to_string(), TableFocus::Query)),
        status: None,
    }
}

/// The finder shut over `file` with the status `status`, and no query under it.
fn refused(file: &str, status: &str) -> Left {
    Left {
        finder: false,
        file: Some(file.to_string()),
        query: None,
        status: Some(status.to_string()),
    }
}

#[test]
fn query_open_with_none_saved_reports_it() {
    let mut h = saving(&[]);
    find_over(&mut h, "a.rs");
    assert_eq!(
        left(&h),
        refused("a.rs", "no saved queries in this workspace")
    );
}

/// One query that does not read keeps the finder shut, so the list never lacks a query
/// in silence.
#[test]
fn a_saved_query_that_does_not_read_is_reported() {
    let mut h = saving(&[("paid", PAID)]);
    h.fake_fs()
        .insert_file("/test/.stoat/queries/bad.kit", [0xff]);
    find_over(&mut h, "a.rs");
    assert_eq!(
        left(&h),
        refused(
            "a.rs",
            "/test/.stoat/queries/bad.kit: invalid utf-8 sequence of 1 bytes from index 0",
        ),
    );
}

/// The query goes in without its `from`, since the Query Editor reads that file, and one
/// undo takes it out whole.
#[test]
fn enter_writes_the_query_over_its_open_file() {
    let mut h = saving(&[("first", "take 1\n"), ("paid", PAID)]);
    find_over(&mut h, "orders.json");
    h.type_text("pa");
    h.type_keys("Enter");
    let entered = left(&h);
    h.type_keys("u");

    assert_eq!(
        [entered, left(&h)],
        [PAID_STEPS, ""].map(|query| written("orders.json", query)),
    );
}

/// Enter reads the typed text even with no frame between the two.
#[test]
fn enter_right_after_the_typed_text_takes_its_match() {
    let mut h = saving(&[("first", "take 1\n"), ("paid", PAID)]);
    find_over(&mut h, "orders.json");
    for code in [KeyCode::Char('p'), KeyCode::Char('a'), KeyCode::Enter] {
        let key = KeyEvent::new(code, KeyModifiers::NONE);
        h.stoat.update(Event::Key(key));
    }
    assert_eq!(left(&h), written("orders.json", PAID_STEPS));
}

/// The source opens in the focused pane, a json as its text and a csv as its table.
#[test]
fn enter_opens_the_source_of_a_query_first() {
    let sources = ["orders.json", "sales.csv"];
    let entered = sources.map(|source| {
        let mut h = saving(&[("one", &format!("from \"{source}\"\ntake 1\n"))]);
        find_over(&mut h, "a.rs");
        h.type_keys("Enter");
        left(&h)
    });
    assert_eq!(entered, sources.map(|source| written(source, "take 1")));
}

/// The file of a query that keeps its `from` opens too.
#[test]
fn enter_opens_the_file_of_a_source_that_stays() {
    let texts = [
        "from left = \"orders.json\"\njoin r (==id)",
        "from (from \"orders.json\")\nfilter left > 1\njoin r (==id)",
    ];
    let entered = texts.map(|text| {
        let mut h = saving(&[("one", &format!("{text}\n"))]);
        find_over(&mut h, "a.rs");
        h.type_keys("Enter");
        left(&h)
    });
    assert_eq!(entered, texts.map(|text| written("orders.json", text)));
}

/// A file that the pane shows is not read again, so a disk that fails keeps no query out.
#[test]
fn a_source_on_show_is_not_read_again() {
    let sources = ["orders.json", "sales.csv"];
    let entered = sources.map(|source| {
        let mut h = saving(&[("one", &format!("from \"{source}\"\ntake 1\n"))]);
        find_over(&mut h, source);
        let path = Path::new("/test").join(source);
        h.fake_fs()
            .fail_next_read(path, ErrorKind::PermissionDenied);
        h.type_keys("Enter");
        left(&h)
    });
    assert_eq!(entered, sources.map(|source| written(source, "take 1")));
}

/// A pane that shows the result of a query is the pane of the file the query reads, so
/// the finder does not read that file again either.
#[test]
fn a_result_on_show_stands_for_its_file() {
    let mut h = querying("aggregate {n = count this}", &[("paid", PAID)]);
    h.advance_clock(TABLE_RUN_DEBOUNCE);
    h.settle();
    let shows_result = {
        let ws = h.stoat.active_workspace();
        table::query_table_id(ws).is_some_and(|id| ws.tables[id].derived.is_some())
    };
    open_finder(&mut h);
    h.fake_fs()
        .fail_next_read("/test/orders.json", ErrorKind::PermissionDenied);
    h.type_keys("Enter");
    assert_eq!(
        (shows_result, left(&h)),
        (true, written("orders.json", PAID_STEPS))
    );
}

/// A source that is open and not on disk is in the workspace.
#[test]
fn a_source_that_only_a_buffer_holds_opens() {
    let mut h = saving(&[("paid", PAID)]);
    let orders = Path::new("/test/orders.json");
    h.open_file(orders);
    h.fake_fs().remove_file(orders).expect("the file is there");
    find_over(&mut h, "a.rs");
    h.type_keys("Enter");
    assert_eq!(left(&h), written("orders.json", PAID_STEPS));
}

/// A query whose source is no file, one that reads otherwise without its source, and one
/// with no source go whole into the query of the focused pane.
#[test]
fn a_query_keeps_a_source_that_the_pane_does_not_stand_for() {
    let texts = [
        "from events\ntake 1",
        "from \"orders.json\"\njoin r (orders.id == right.id)",
        "from \"orders.json\"\njoin r (==id)",
        "take 1",
    ];
    let entered = texts.map(|text| {
        let mut h = querying("take 2", &[("one", &format!("{text}\n"))]);
        open_finder(&mut h);
        h.type_keys("Enter");
        left(&h)
    });
    assert_eq!(entered, texts.map(|text| written("orders.json", text)));
}

#[test]
fn a_query_whose_file_is_gone_changes_nothing() {
    let mut h = saving(&[("gone", "from \"gone.json\"\ntake 1\n")]);
    find_over(&mut h, "a.rs");
    h.type_keys("Enter");
    assert_eq!(
        left(&h),
        refused("a.rs", "gone.json is not in this workspace")
    );
}

/// A pane that hosts no query takes none, and the query behind a file that shows as text
/// keeps what it holds.
#[test]
fn a_pane_with_no_query_takes_none() {
    let mut code = saving(&[("first", "take 1\n")]);
    find_over(&mut code, "a.rs");

    let mut text = querying("take 2", &[("first", "take 1\n")]);
    dispatch(&mut text.stoat, &ShowText);
    open_finder(&mut text);

    let entered = [code, text].map(|mut h| {
        h.type_keys("Enter");
        left(&h)
    });
    let behind = Left {
        query: Some(("take 2".to_string(), TableFocus::Grid)),
        ..refused("orders.json", "no query for this file")
    };
    assert_eq!(entered, [refused("a.rs", "no query for this file"), behind]);
}

/// Escape and Ctrl-C close the finder, and so does Enter on a list that nothing matches.
/// None leaves an editor or a buffer of the finder behind.
#[test]
fn escape_closes_the_finder() {
    let closed = ["Escape", "C-c", "z z Enter"].map(|keys| {
        let mut h = saving(&[("paid", PAID)]);
        h.open_file(Path::new("/test/orders.json"));
        h.settle();
        let slots = |h: &TestHarness| {
            let ws = h.stoat.active_workspace();
            (left(h), ws.editors.len(), ws.buffers.len())
        };
        let before = slots(&h);

        open_finder(&mut h);
        let shown = active_modal(&h.stoat);
        h.type_keys(keys);
        (shown, slots(&h) == before)
    });
    assert_eq!(closed, [(Some(ActiveModal::QueryFinder), true); 3]);
}

/// A chord that opens the finder does not wait in the pane under it.
#[test]
fn the_finder_ends_the_chord_that_opens_it() {
    let mut h = saving(&[("paid", PAID)]);
    h.stoat.set_focused_mode("space".into());
    dispatch(&mut h.stoat, &OpenQueryFinder);
    h.type_keys("Escape");
    assert_eq!(h.stoat.focused_mode(), "normal");
}

#[test]
fn the_recall_key_opens_the_finder_again() {
    let mut h = saving(&[("paid", PAID)]);
    find_over(&mut h, "a.rs");
    h.type_keys("Escape space '");
    assert_eq!(active_modal(&h.stoat), Some(ActiveModal::QueryFinder));
}

/// Each row shows a query's name, its source, and its steps, under the typed text and a
/// count of every saved query.
#[test]
fn the_finder_lists_name_source_and_steps() {
    let mut h = saving(&[
        (
            "lamp-items",
            "from \"orders.json\"\nat items\nfilter sku == \"lamp\"\n",
        ),
        ("paid", PAID),
        (
            "error-events-by-service",
            "from events\nfilter level == \"error\"\nsort {-at}\ntake 20\n",
        ),
        ("first", "take 1\n"),
    ]);
    find_over(&mut h, "orders.json");
    h.type_text("er");
    h.type_keys("Down");
    h.assert_snapshot("query_finder_rows");
}

/// The block of the cursor is a panel, since the fill of the popout covers the grounds of
/// the cells under it. A theme that reverses the cell gives the block the color of text.
#[test]
fn the_finder_shows_the_cursor_of_its_prompt() {
    let blocks = ["ermine_night", "default_dark"].map(|theme| {
        let mut h = saving(&[("paid", PAID)]);
        let name = theme.into();
        dispatch(&mut h.stoat, &SetTheme { name });
        find_over(&mut h, "orders.json");
        h.type_text("pa");
        h.snapshot();

        let commands = decode_stream(&h.stoat.surface.apc_scene.all_bytes());
        let blocks = commands.iter().filter_map(|command| match command {
            Command::Panel(panel) if (panel.width, panel.height) == (1, 1) => {
                Some((panel.left, panel.top, panel.fill))
            },
            _ => None,
        });
        blocks.collect::<Vec<_>>()
    });
    assert_eq!(
        blocks,
        [[0x8a, 0x90, 0x9c], [0xfa, 0xfa, 0xfa]].map(|fill| vec![(17, 2, Some(fill))]),
    );
}

/// A finder with no room for the count beside the prompt drops the count.
#[test]
fn a_narrow_finder_drops_the_count() {
    let headers = [55, 54].map(|width| {
        let mut h = saving(&[("first", "take 1\n")]);
        h.resize(width, 16);
        find_over(&mut h, "orders.json");
        h.snapshot();
        let text = h.rendered_text();
        let header = text.lines().find(|line| line.contains("Query Finder"));
        header.map(|header| header.contains("1 saved \u{b7} .stoat/queries/"))
    });
    assert_eq!(headers, [Some(true), Some(false)]);
}

/// A page moves the selection by half the rows on show, and the list scrolls to keep it
/// in view.
#[test]
fn the_page_keys_scroll_the_finder() {
    let names: Vec<String> = (0..20).map(|n| format!("q{n:02}")).collect();
    let queries: Vec<(&str, &str)> = names.iter().map(|name| (&**name, "take 1\n")).collect();
    let mut h = saving(&queries);
    find_over(&mut h, "orders.json");
    h.snapshot();

    let shown = ["PageDown PageDown PageDown", "PageUp"].map(|keys| {
        h.type_keys(keys);
        h.snapshot();
        let text = h.rendered_text();
        let rows: Vec<String> = names
            .iter()
            .filter(|name| text.contains(name.as_str()))
            .cloned()
            .collect();
        (selected(&h), rows)
    });
    assert_eq!(
        shown,
        [
            (Some(15), names[6..16].to_vec()),
            (Some(10), names[1..11].to_vec())
        ],
    );
}

/// The finder stands over the focused pane alone. A press on a row there selects it, and
/// a second one enters its query.
#[test]
fn two_presses_on_a_row_enter_its_query() {
    let mut h = saving(&[("first", "take 1\n"), ("second", PAID)]);
    h.open_file(Path::new("/test/orders.json"));
    h.type_action("SplitRight()");
    open_finder(&mut h);
    h.snapshot();
    let text = h.rendered_text();
    let (row, column) = text
        .lines()
        .enumerate()
        .find_map(|(row, line)| Some((row, line[..line.find("second")?].chars().count())))
        .expect("the row");

    let mut press = || {
        h.stoat.update(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: column as u16,
            row: row as u16,
            modifiers: KeyModifiers::NONE,
        }));
        selected(&h)
    };
    let presses = [press(), press()];
    assert_eq!(
        (column > 40, presses, left(&h)),
        (true, [Some(1), None], written("orders.json", PAID_STEPS)),
    );
}

#[test]
fn the_toggled_hints_box_lists_the_keys_of_the_finder() {
    let mut h = saving(&[("paid", PAID)]);
    find_over(&mut h, "orders.json");
    h.stoat.key_hints_visible = true;
    h.snapshot();
    let hints = h.stoat.hints_cache.as_ref().expect("the hints box");
    let rows: Vec<(&str, &str)> = hints
        .rows
        .iter()
        .map(|row| (row.keys.as_str(), row.action.as_str()))
        .collect();
    assert_eq!(
        rows,
        [
            ("Up, C-p", "previous picker row"),
            ("Dn, C-n", "next picker row"),
            ("C-f, PgDn", "page the picker down"),
            ("C-b, PgUp", "page the picker up"),
        ],
    );
}
