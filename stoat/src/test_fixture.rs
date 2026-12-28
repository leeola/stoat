//! The fixtures that drive a [`TestHarness`], which tests in other modules and in
//! `stoat_tests` share.
//!
//! The fixtures that need no harness live in [`stoat_state::test_fixture`], where the
//! state's own tests reach them, or in [`crate::render::test_fixture`] when they
//! paint, and each is re-exported here by name.

pub use crate::render::test_fixture::{
    plate_islands, render_command_palette, render_commit_picker, render_picker, render_review,
    render_run_pane,
};
use crate::{
    action_handlers,
    app::{ModalKind, modal_split_share, modal_zoom_steps},
    completion::CompletionPopup,
    editor_state::EditorId,
    event_loop::EventLoop,
    host::lsp::IncomingRequest,
    lsp::{
        drain, hover::HoverPopup, requests::CodeActionPicker, signature_help::SignatureHelpPopup,
    },
    pane::FocusTarget,
    symbol_finder::SymbolPicker,
    test_harness::TestHarness,
    walkthrough::{self, Location, Point, Walkthrough},
};
use lsp_types::{NumberOrString, Registration, RegistrationParams, ServerCapabilities};
use ratatui::layout::Rect;
use std::{path::PathBuf, sync::Arc};
use stoat_action::{OpenFile, OpenFileFinder};
use stoat_config::MinimapMode;
pub use stoat_state::test_fixture::{
    action, apply_minimap, column_rules, command_palette, commit_picker, commit_preview,
    completion_request, corner_badge, diag, diff_changes, diff_rows, drain_apc, drain_apc_window,
    fake_term_session, field, flat_symbol, full_report, image_emit, lsp_semantic_tokens, lsp_util,
    mark, marked_rows, minimap_declarations, mouse_event, picker, rail_mark, render_completion,
    render_conflict_view_grid, render_job_glance, render_job_list, resolved, row_rules,
    smooth_scroll, table, user_command_run, watched_files_registration, with_extended_windows,
    workspace_diff,
};

/// The open help modal's layout, sized from the same content and zoom the
/// renderer would read, so a test rect matches the painted one.
pub fn help_layout(h: &TestHarness) -> crate::render::help::HelpLayout {
    let help = h.stoat.help.as_ref().expect("the help modal is open");
    crate::render::help::help_layout(
        h.stoat.size(),
        crate::render::help::help_content_rows(help),
        modal_zoom_steps(&h.stoat.modal_zoom, ModalKind::Help),
    )
    .expect("the help modal fits the test viewport")
}

/// The open palette's sizing inputs, so a test lays its box out exactly as
/// the renderer would, as the content rows, the zoom steps, the header rows
/// that the last frame drew, and the doc's rows.
pub fn palette_sizing(h: &TestHarness) -> (u16, i8, u16, u16) {
    let palette = h
        .stoat
        .command_palette
        .as_ref()
        .expect("the palette is open");
    (
        palette.list_rows_hint(),
        modal_zoom_steps(&h.stoat.modal_zoom, ModalKind::Palette),
        palette.header_rows,
        palette.doc_rows(),
    )
}

/// The open argument picker's layout, sized from the same inputs the renderer
/// reads, so a test rect matches the painted one.
pub fn palette_arg_layout(h: &TestHarness) -> crate::render::command_palette::PaletteArgLayout {
    crate::render::modal_surfaces::open_palette_arg_layout(
        &h.stoat,
        modal_zoom_steps(&h.stoat.modal_zoom, ModalKind::Palette),
    )
    .expect("the open argument picker fits the test terminal")
}

/// The open finder's layout, sized from the same content and zoom the
/// renderer would read, so a test rect matches the painted one.
pub fn finder_layout(h: &TestHarness) -> crate::render::file_finder::FinderLayout {
    crate::render::modal_surfaces::open_finder_layout(
        &h.stoat,
        modal_zoom_steps(&h.stoat.modal_zoom, ModalKind::FileFinder),
    )
    .expect("the open finder fits the test terminal")
}

/// A harness with its file finder open and painted over `files` one-line
/// files, under a stoatty whose finder list lays its rows out by pixels.
///
/// The stoatty speaks the current protocol, with a 9 by 18 px cell and a
/// display scale of 1, so a result row is 20 px high and 21 px from the next.
pub fn pixel_finder(files: usize) -> TestHarness {
    let mut h = TestHarness::default();
    h.stoat.stoatty_protocol = stoatty_protocol::PROTOCOL_VERSION;
    h.stoat.surface.cell_pixels = Some((9, 18));
    h.stoat.surface.display_scale = Some(1.0);

    let root = PathBuf::from("/pixel-finder");
    for n in 0..files {
        h.fake_fs()
            .insert_file(root.join(format!("f{n:02}.rs")), b"x\n");
    }
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFileFinder);
    h.settle();
    h.stoat.render();
    h
}

/// The layout of the open target picker of `kind`, sized from the same zoom
/// and split the renderer reads, so a test rect matches the painted one.
pub fn picker_layout(h: &TestHarness, kind: ModalKind) -> crate::render::picker::PickerLayout {
    crate::render::picker::target_picker_layout(
        h.stoat.size(),
        modal_zoom_steps(&h.stoat.modal_zoom, kind),
        modal_split_share(&h.stoat.modal_split, kind),
    )
    .expect("picker laid out")
}

/// The list rows of the open target picker of `kind`.
pub fn target_picker_rows(h: &TestHarness, kind: ModalKind) -> Rect {
    picker_layout(h, kind).list
}

/// Open a buffer long enough to fill a per-pane minimap strip, with the strip's
/// rect already reserved as a paint leaves it.
pub fn open_with_minimap_strip(h: &mut TestHarness) -> EditorId {
    h.stoat.settings.editor_minimap = Some(MinimapMode::PerPane);
    let body: String = (0..60)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    open_scratch_file(h, &body);
    let editor_id = h.stoat.focused_editor_ids().expect("editor").0;
    let editor = &mut h.stoat.active_workspace_mut().editors[editor_id];
    editor.minimap_rect = Some(Rect::new(72, 0, 8, 10));
    editor.viewport_rows = Some(20);
    editor_id
}

/// Open a buffer holding `contents`, for a test that needs a file on screen
/// rather than a particular one. Returns the path it was written to.
pub fn open_scratch_file(h: &mut TestHarness, contents: &str) -> PathBuf {
    open_scratch_at(h, "/ws/buf.txt", contents)
}

/// Open a buffer holding `contents` at `path`, with the workspace rooted at
/// the path's parent. Returns the path.
///
/// For a test whose subject depends on the file's name, such as a language
/// picked by its extension, or a snapshot that shows the path.
pub fn open_scratch_at(h: &mut TestHarness, path: &str, contents: &str) -> PathBuf {
    let path = PathBuf::from(path);
    h.fake_fs()
        .insert_files(std::iter::once((path.clone(), contents.as_bytes())));
    h.stoat.active_workspace_mut().git_root =
        path.parent().expect("path has a parent").to_path_buf();
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();
    path
}

/// Write `files` under a fake git root and make that root the active
/// workspace's, for a test whose subject is which file the editor picked.
/// Returns the root the relative names hang off.
///
/// Nothing is opened. The name of the root is arbitrary, and is kept as it is
/// only so the LSP tests that grew this helper go on writing the same paths.
pub fn seed(h: &mut TestHarness, files: &[(&str, &str)]) -> PathBuf {
    let root = PathBuf::from("/lsp-did-open-test");
    h.fake_fs().insert_files(
        files
            .iter()
            .map(|(rel, content)| (root.join(rel), content.as_bytes())),
    );
    h.stoat.active_workspace_mut().git_root = root.clone();
    root
}

/// Open `path` in the focused pane and settle, so whatever the open armed has
/// resolved before the test asserts.
pub fn open_buffer(h: &mut TestHarness, path: PathBuf) {
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
}

/// Put a popup of each kind over the text under the cursor. The hover box is the
/// card of a tour when `pinned`.
///
/// See also:
/// - [`popups`] for which of them still stand.
pub fn raise_popups(h: &mut TestHarness, pinned: bool) {
    let (editor_id, _) = h.stoat.focused_editor_ids().expect("a focused editor");
    h.stoat.pending_hover = Some(HoverPopup {
        pinned,
        ..HoverPopup::new(Vec::new(), 0, editor_id)
    });
    h.stoat.pending_completion = Some(CompletionPopup::showing(Vec::new()));
    h.stoat.pending_signature_help = Some(SignatureHelpPopup {
        label: "f(x)".to_owned(),
        active_param: None,
        doc: None,
        anchor_offset: 0,
    });
    h.stoat.pending_code_action_picker = Some(CodeActionPicker {
        entries: Vec::new(),
        anchor_offset: 0,
        selected_idx: 0,
        server: String::new(),
        requested_at: None,
    });
    h.stoat.pending_symbol_picker = Some(SymbolPicker {
        entries: Vec::new(),
        anchor_offset: 0,
        selected_idx: 0,
    });
}

/// Which popups stand over the text, in the order completion, signature, code
/// actions, symbols, hover.
pub fn popups(h: &TestHarness) -> [bool; 5] {
    [
        h.stoat.pending_completion.is_some(),
        h.stoat.pending_signature_help.is_some(),
        h.stoat.pending_code_action_picker.is_some(),
        h.stoat.pending_symbol_picker.is_some(),
        h.stoat.pending_hover.is_some(),
    ]
}

/// Bring up the in-process stcfg server against an empty `config.stcfg`.
///
/// Returns the file path. A test that calls it calls `h.allow_host_swap()`
/// first, because it replaces the registry.
pub fn open_stcfg_with_server(h: &mut TestHarness) -> PathBuf {
    open_with_builtin_server(h, "/cfg", "config.stcfg")
}

/// Bring up the in-process Kit server against an empty `query.kit`.
///
/// Returns the file path. A test that calls it calls `h.allow_host_swap()`
/// first, because it replaces the registry.
pub fn open_kit_with_server(h: &mut TestHarness) -> PathBuf {
    open_with_builtin_server(h, "/kit", "query.kit")
}

/// Bring up the built-in server of the empty file `name` under `root`.
///
/// Resets the registry so no injected sole host suppresses auto-spawn, opens
/// the file (queuing the in-process spawn), then drives one `update` so the
/// parked host installs. Returns the file path.
fn open_with_builtin_server(h: &mut TestHarness, root: &str, name: &str) -> PathBuf {
    h.stoat.lsp_registry = crate::lsp::registry::LspRegistry::new();
    h.stoat.set_lsp_auto_spawn(true);

    let root = PathBuf::from(root);
    let path = root.join(name);
    h.fake_fs()
        .insert_files(std::iter::once((path.clone(), b"".as_slice())));
    h.stoat.active_workspace_mut().git_root = root;

    open_buffer(h, path.clone());
    h.type_keys("i");
    path
}

/// Open `name` holding `contents` and drive the parse to completion, for a test
/// whose subject reads the syntax tree rather than the text.
pub fn open_indent_buffer(h: &mut TestHarness, name: &str, contents: &[u8]) {
    let root = PathBuf::from("/indent");
    let path = root.join(name);
    h.fake_fs().insert_file(&path, contents);
    h.stoat.active_workspace_mut().git_root = root;
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
    // Three beats, because a parse is spawned and installed by different
    // passes. The first drive spawns the job, the settle runs it on the
    // pool, and the second drive polls its output into the registry, which
    // is where auto-indent reads the tree from.
    h.stoat.drive_background();
    h.settle();
    h.stoat.drive_background();
}

/// The screen rect of whatever holds focus, split pane or dock, so a test aims
/// a click at the same cells the paint used.
pub fn focused_editor_pane_area(h: &TestHarness) -> Rect {
    let ws = h.stoat.active_workspace();
    match ws.focus {
        FocusTarget::SplitPane => ws.panes.pane(ws.panes.focus()).area,
        FocusTarget::Dock(dock_id) => ws.docks.get(dock_id).expect("dock").area,
    }
}

/// Advertise document symbols on the fake server, for a test whose subject is
/// what the symbol picker or finder does with them.
pub fn enable_document_symbols(h: &TestHarness) {
    use lsp_types::{OneOf, ServerCapabilities};
    h.fake_lsp().set_capabilities(ServerCapabilities {
        document_symbol_provider: Some(OneOf::Left(true)),
        ..Default::default()
    });
}

/// [`enable_document_symbols`] with hover as well, for the finder tests that
/// read a symbol's documentation beside it.
pub fn enable_document_symbols_and_hover(h: &TestHarness) {
    use lsp_types::{HoverProviderCapability, OneOf, ServerCapabilities};
    h.fake_lsp().set_capabilities(ServerCapabilities {
        document_symbol_provider: Some(OneOf::Left(true)),
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        ..Default::default()
    });
}

/// Advertise workspace symbols on the fake server, for a test whose subject is
/// the workspace-scope finder.
pub fn enable_workspace_symbols(h: &TestHarness) {
    use lsp_types::{OneOf, ServerCapabilities};
    h.fake_lsp().set_capabilities(ServerCapabilities {
        workspace_symbol_provider: Some(OneOf::Left(true)),
        ..Default::default()
    });
}

/// Two fake servers registered under one language, both advertising `caps`, for
/// a test whose subject is what happens when a buffer has more than one.
pub fn install_two_servers(
    h: &mut TestHarness,
    caps: ServerCapabilities,
) -> (Arc<crate::host::FakeLsp>, Arc<crate::host::FakeLsp>) {
    use crate::lsp::registry::ServerSelector;
    let primary = Arc::new(crate::host::FakeLsp::new());
    primary.set_capabilities(caps.clone());
    let secondary = Arc::new(crate::host::FakeLsp::new());
    secondary.set_capabilities(caps);
    h.stoat
        .lsp_registry
        .insert("primary".into(), primary.clone());
    h.stoat
        .lsp_registry
        .insert("secondary".into(), secondary.clone());
    h.stoat.lsp_registry.set_selectors(
        "rust".into(),
        vec![
            ServerSelector::all("primary".into()),
            ServerSelector::all("secondary".into()),
        ],
    );
    (primary, secondary)
}

/// Deliver `registration` from the harness's server, as its
/// `client/registerCapability` request lands after startup.
pub fn register_capability(h: &mut TestHarness, registration: Registration) {
    h.fake_lsp()
        .push_incoming_request(IncomingRequest::RegisterCapability {
            id: NumberOrString::Number(1),
            params: RegistrationParams {
                registrations: vec![registration],
            },
        });
    drain::drain_lsp_incoming_requests(&mut h.stoat);
}

/// Store two tours under `/repo`, with the file their stops read.
///
/// `alpha` has a description and one titled stop. `zebra` has two untitled
/// stops and no description, so the pair covers both preview forms and two
/// stop counts.
pub fn store_two_tours(h: &mut TestHarness) {
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/repo");
    h.fake_fs()
        .insert_file("/repo/a.rs", "fn one() {}\nfn two() {}\n");

    let stop = |line: u32, snippet: &str| Location {
        path: PathBuf::from("a.rs"),
        range: walkthrough::Range {
            start: Point { line, col: 1 },
            end: Point { line, col: 11 },
        },
        snippet: snippet.to_owned(),
    };
    let alpha = {
        let mut tour = Walkthrough::new("alpha".to_owned(), "Alpha tour".to_owned(), None);
        tour.description = "Where it **starts**.".to_owned();
        let focus = stop(1, "fn one() {}");
        tour.add_stop(Some("entry".to_owned()), String::new(), focus, None, None)
            .expect("append");
        tour
    };
    let zebra = {
        let mut tour = Walkthrough::new("zebra".to_owned(), "Zebra tour".to_owned(), None);
        for (line, snippet) in [(1, "fn one() {}"), (2, "fn two() {}")] {
            tour.add_stop(None, String::new(), stop(line, snippet), None, None)
                .expect("append");
        }
        tour
    };

    for tour in [zebra, alpha] {
        h.fake_fs().insert_file(
            format!("/repo/.stoat/walkthroughs/{}.json", tour.slug),
            serde_json::to_string(&tour).expect("serialize"),
        );
    }
}

/// The argument lists that the tests of `action_handlers::terminal` in `stoat` and in `stoat_tests`
/// share.
pub mod action_handlers_terminal {
    pub fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }
}
