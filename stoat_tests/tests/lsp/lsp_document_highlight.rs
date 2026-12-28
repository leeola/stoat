use lsp_types::{
    DocumentHighlightKind, NumberOrString, OneOf, ServerCapabilities,
    request::DocumentHighlightRequest,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use stoat::{
    EventLoop, action_handlers,
    app::{self, PendingSpawn, SpawnScope},
    display_map::{HighlightKey, HighlightLayer},
    host::{FakeLsp, lsp::IncomingRequest},
    test_fixture::{open_buffer, seed},
    test_harness::TestHarness,
};
use stoat_action::{FocusLeft, FocusRight, GotoDefinition, SplitRight};

/// The two `foo` of [`open_on_foo`]'s file.
const FOOS: [(u32, u32, u32, DocumentHighlightKind); 2] = [
    (0, 0, 3, DocumentHighlightKind::READ),
    (0, 8, 11, DocumentHighlightKind::READ),
];

fn enable_document_highlight(h: &TestHarness) {
    h.fake_lsp().set_capabilities(highlight_capabilities());
}

fn highlight_capabilities() -> ServerCapabilities {
    ServerCapabilities {
        document_highlight_provider: Some(OneOf::Left(true)),
        ..Default::default()
    }
}

/// Open a file with the cursor on the first `foo` in it.
fn open_on_foo(h: &mut TestHarness) -> PathBuf {
    let path = seed(h, &[("main.rs", "foo bar foo\n")]).join("main.rs");
    open_buffer(h, path.clone());
    h.type_keys("escape");
    path
}

/// Have `server` answer for the first `foo` of `path` with both.
fn light_foos(server: &FakeLsp, path: &Path) {
    server.set_highlights(path.to_str().expect("utf-8 path"), 0, 0, &FOOS);
}

/// Run the background pass of a frame with no event before it, and wait out the
/// request it sends.
fn run_a_frame(h: &mut TestHarness) {
    h.stoat.drive_background();
    h.advance_clock(Duration::from_millis(250));
}

/// Run a frame in which the server says that its semantic tokens are out of
/// date.
fn refresh(h: &mut TestHarness) {
    h.fake_lsp()
        .push_incoming_request(IncomingRequest::SemanticTokensRefresh {
            id: NumberOrString::Number(9),
        });
    run_a_frame(h);
}

/// How many places are lit up as read.
fn lit(h: &mut TestHarness) -> usize {
    doc_highlight_count(h, HighlightLayer::DocumentHighlightRead)
}

fn doc_highlight_count(h: &mut TestHarness, layer: HighlightLayer) -> usize {
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let snapshot = editor.display_map.snapshot();
    snapshot
        .text_highlights()
        .get(&HighlightKey::layer(layer))
        .map(|hl| hl.1.len())
        .unwrap_or(0)
}

#[test]
fn snapshot_document_highlight_read_write() {
    let mut h = TestHarness::with_size(24, 4);
    enable_document_highlight(&h);
    let root = seed(&mut h, &[("main.rs", "foo bar foo\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_highlights(
        path.to_str().unwrap(),
        0,
        0,
        &[
            (0, 0, 3, DocumentHighlightKind::WRITE),
            (0, 8, 11, DocumentHighlightKind::READ),
        ],
    );
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(250));
    h.assert_snapshot("document_highlight_read_write");
}

#[test]
fn document_highlight_re_requests_on_cursor_move() {
    let mut h = TestHarness::with_size(24, 4);
    enable_document_highlight(&h);
    let root = seed(&mut h, &[("main.rs", "foo bar foo\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    let p = path.to_str().unwrap();
    h.fake_lsp().set_highlights(
        p,
        0,
        0,
        &[
            (0, 0, 3, DocumentHighlightKind::READ),
            (0, 8, 11, DocumentHighlightKind::READ),
        ],
    );
    h.fake_lsp()
        .set_highlights(p, 0, 1, &[(0, 0, 3, DocumentHighlightKind::READ)]);

    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(250));
    assert_eq!(
        doc_highlight_count(&mut h, HighlightLayer::DocumentHighlightRead),
        2
    );

    h.type_keys("l");
    h.advance_clock(Duration::from_millis(250));
    assert_eq!(
        doc_highlight_count(&mut h, HighlightLayer::DocumentHighlightRead),
        1
    );
}

/// The answer to the request moves the cursor after the key that asked.
#[test]
fn a_jump_lights_the_symbol_it_lands_on() {
    let mut h = TestHarness::with_size(24, 4);
    h.fake_lsp().set_capabilities(ServerCapabilities {
        definition_provider: Some(OneOf::Left(true)),
        ..highlight_capabilities()
    });
    let files = [("main.rs", "foo();\n"), ("a.rs", "fn foo() {}\nfoo();\n")];
    let root = seed(&mut h, &files);
    let (from, to) = (root.join("main.rs"), root.join("a.rs"));
    let (from_file, to_file) = (from.to_str().unwrap(), to.to_str().unwrap());
    h.fake_lsp().set_definition(from_file, 0, 0, to_file, 0, 3);
    h.fake_lsp().set_highlights(
        to_file,
        0,
        3,
        &[
            (0, 3, 6, DocumentHighlightKind::READ),
            (1, 0, 3, DocumentHighlightKind::READ),
        ],
    );
    open_buffer(&mut h, from.clone());
    h.type_keys("escape");

    action_handlers::dispatch(&mut h.stoat, &GotoDefinition);
    h.settle();
    run_a_frame(&mut h);

    assert_eq!(lit(&mut h), 2);
}

/// A reader who waits for the server presses no key.
#[test]
fn a_server_that_comes_up_lights_the_symbol_under_the_cursor() {
    let mut h = TestHarness::with_size(24, 4);
    let path = open_on_foo(&mut h);

    let server = Arc::new(FakeLsp::new());
    server.set_capabilities(highlight_capabilities());
    light_foos(&server, &path);
    let ready = PendingSpawn {
        server: "rust-analyzer".to_string(),
        scope: SpawnScope::Language("rust".to_string()),
        result: Ok(server),
    };
    let parked = h.stoat.pending_lsp_host.clone();
    parked.lock().expect("pending lsp host mutex").push(ready);
    run_a_frame(&mut h);

    assert_eq!(lit(&mut h), 2);
}

/// A server that still loads the project answers with none. It announces the end
/// of that for its semantic tokens alone.
#[test]
fn a_server_that_has_loaded_lights_the_symbol_under_the_cursor() {
    let mut h = TestHarness::with_size(24, 4);
    enable_document_highlight(&h);
    let path = open_on_foo(&mut h);
    h.advance_clock(Duration::from_millis(250));
    let loading = lit(&mut h);

    light_foos(h.fake_lsp(), &path);
    refresh(&mut h);

    assert_eq!((loading, lit(&mut h)), (0, 2));
}

/// rust-analyzer refreshes its tokens after each edit too, and a symbol that
/// goes plain until the answer blinks.
#[test]
fn a_refresh_keeps_the_symbol_lit_until_the_answer() {
    let mut h = TestHarness::with_size(24, 4);
    enable_document_highlight(&h);
    let path = open_on_foo(&mut h);
    light_foos(h.fake_lsp(), &path);
    h.advance_clock(Duration::from_millis(250));

    let server = h.fake_lsp().clone();
    server.set_pending_mode::<DocumentHighlightRequest>(true);
    refresh(&mut h);
    let asked = lit(&mut h);

    let (_, answer) = server
        .take_pending::<DocumentHighlightRequest>()
        .expect("a second request");
    answer.send(None).expect("an open request");
    h.settle();

    assert_eq!((asked, lit(&mut h)), (2, 0));
}

/// A file that is shown again, or in a second pane, gets an editor of its own. A
/// request from outside splits the pane with no event.
#[test]
fn a_file_shown_again_lights_the_symbol_under_the_cursor() {
    let lit_after = |show: fn(&mut TestHarness)| {
        let mut h = TestHarness::with_size(60, 6);
        enable_document_highlight(&h);
        let path = open_on_foo(&mut h);
        light_foos(h.fake_lsp(), &path);
        h.advance_clock(Duration::from_millis(250));

        show(&mut h);
        run_a_frame(&mut h);
        lit(&mut h)
    };

    let reopened = lit_after(|h| {
        let root = seed(h, &[("README.md", "read me\n")]);
        open_buffer(h, root.join("README.md"));
        open_buffer(h, root.join("main.rs"));
    });
    let split = lit_after(|h| {
        action_handlers::dispatch(&mut h.stoat, &SplitRight);
    });

    assert_eq!([reopened, split], [2, 2]);
}

/// No server reads README.md, so nothing is asked while it has the focus.
#[test]
fn a_server_that_loads_behind_another_file_lights_the_symbol_later() {
    let mut h = TestHarness::with_size(60, 6);
    let server = h.install_lsp_server("rust", "ra");
    server.set_capabilities(highlight_capabilities());
    h.open_side_by_side(
        ("/p/main.rs", "foo bar foo\n"),
        ("/p/README.md", "read me\n"),
    );
    h.type_action("FocusLeft()");
    h.advance_clock(Duration::from_millis(250));
    action_handlers::dispatch(&mut h.stoat, &FocusRight);

    light_foos(&server, Path::new("/p/main.rs"));
    server.push_incoming_request(IncomingRequest::SemanticTokensRefresh {
        id: NumberOrString::Number(9),
    });
    run_a_frame(&mut h);
    action_handlers::dispatch(&mut h.stoat, &FocusLeft);
    run_a_frame(&mut h);

    assert_eq!(lit(&mut h), 2);
}

/// Every workspace numbers its buffers from the same start, so the two files
/// share a buffer id, a version and a cursor offset. A request from outside
/// switches the workspace with no event.
#[test]
fn a_switch_of_the_workspace_lights_the_symbol_there() {
    let mut h = TestHarness::with_size(24, 4);
    enable_document_highlight(&h);
    let launch = h.stoat.active_workspace;
    let path = open_on_foo(&mut h);
    light_foos(h.fake_lsp(), &path);

    h.type_action("NewWorkspace()");
    let other = seed(&mut h, &[("other.rs", "bar\n")]).join("other.rs");
    open_buffer(&mut h, other);
    h.type_keys("escape");
    action_handlers::workspace::switch_active_workspace(&mut h.stoat, launch);
    run_a_frame(&mut h);

    assert_eq!(lit(&mut h), 2);
}

#[test]
fn document_highlight_cleared_in_insert_mode() {
    let mut h = TestHarness::with_size(24, 4);
    enable_document_highlight(&h);
    let root = seed(&mut h, &[("main.rs", "foo bar foo\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_highlights(
        path.to_str().unwrap(),
        0,
        0,
        &[
            (0, 0, 3, DocumentHighlightKind::READ),
            (0, 8, 11, DocumentHighlightKind::READ),
        ],
    );
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(250));
    assert_eq!(
        doc_highlight_count(&mut h, HighlightLayer::DocumentHighlightRead),
        2
    );

    h.type_keys("i");
    assert_eq!(
        doc_highlight_count(&mut h, HighlightLayer::DocumentHighlightRead),
        0
    );
}
