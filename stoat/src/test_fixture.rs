//! The fixtures a test shares with tests in other modules.
//!
//! A subsystem that moved out of app.rs took its tests with it, and those tests
//! still need what app.rs's own tests need: an open modal's real layout, a
//! scratch buffer on screen, the APC batches a frame queued. Leaving them inside
//! app.rs's private test module would mean widening app internals just so a test
//! elsewhere could reach them, so they live here instead, where every module's
//! tests can name them and nothing production-facing changes.
//!
//! Everything here reads the app through state that is already visible, so
//! nothing widened to make the module possible.

use crate::{
    action_handlers,
    app::{modal_split_share, modal_zoom_steps, ModalKind},
    badge::{Anchor, Badge, BadgeSource, BadgeState},
    diff_map::{DiffHunkStatus, GutterMark, MarkState},
    editor_state::EditorId,
    event_loop::EventLoop,
    host::{lsp::IncomingRequest, FakeTerminalSession},
    keymap::{KeymapState, ResolvedAction, ResolvedArg, StateValue},
    keymap_state::StoatKeymapState,
    lsp::drain,
    pane::FocusTarget,
    term_screen::TermScreen,
    term_session::TermSession,
    test_harness::TestHarness,
    theme::Theme,
    walkthrough::{self, Location, Point, Walkthrough},
};
use crossterm::event::{Event, KeyModifiers, MouseEvent, MouseEventKind};
use lsp_types::{
    notification::{DidChangeWatchedFiles, Notification},
    Diagnostic, DiagnosticSeverity, DidChangeWatchedFilesRegistrationOptions, FileSystemWatcher,
    GlobPattern, NumberOrString, Position, Range, Registration, RegistrationParams,
    ServerCapabilities, SymbolInformation, SymbolKind, WatchKind,
};
use ratatui::layout::Rect;
use std::{path::PathBuf, sync::Arc};
use stoat_action::{OpenFile, OpenFileFinder};
use stoat_config::{MinimapMode, Value};
use stoat_widgets::ApcScene;
use stoatty_protocol::command::{self, LineSummary, MinimapRun};
use tokio::sync::mpsc::UnboundedReceiver;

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
    crate::modal_surfaces::open_palette_arg_layout(
        &h.stoat,
        modal_zoom_steps(&h.stoat.modal_zoom, ModalKind::Palette),
    )
    .expect("the open argument picker fits the test terminal")
}

/// The open finder's layout, sized from the same content and zoom the
/// renderer would read, so a test rect matches the painted one.
pub fn finder_layout(h: &TestHarness) -> crate::render::file_finder::FinderLayout {
    crate::modal_surfaces::open_finder_layout(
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
    h.stoat.cell_pixels = Some((9, 18));
    h.stoat.display_scale = Some(1.0);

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

/// Drain every APC batch currently queued on `rx` into one decoded command
/// list. A plain editor pane fills its pages asynchronously, so one
/// `emit_smooth_scroll` pushes the region/scroll batch plus a fill batch per
/// page. Draining folds them together so a test reads the whole emit at once.
pub fn drain_apc(rx: &mut UnboundedReceiver<Vec<u8>>) -> Vec<command::Command> {
    let mut cmds = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        cmds.extend(command::decode_stream(&batch));
    }
    cmds
}

/// `store` with the lengths and the splices of `commands` to minimap content
/// `content_id` applied, as the terminal applies them.
pub fn apply_minimap(store: &mut Vec<LineSummary>, content_id: u32, commands: &[command::Command]) {
    for cmd in commands {
        match cmd {
            command::Command::MinimapLen(len) if len.content_id == content_id => {
                store.resize(len.lines as usize, LineSummary::default());
            },
            command::Command::MinimapLines(splice) if splice.content_id == content_id => {
                let start = splice.start as usize;
                store.splice(start..start + splice.removed as usize, splice.lines.clone());
            },
            _ => {},
        }
    }
}

/// The minimap strips `commands` declare, as their strip id, left column,
/// width, and content id.
pub fn minimap_declarations(commands: &[command::Command]) -> Vec<(u32, u16, u16, u32)> {
    commands
        .iter()
        .filter_map(|cmd| match cmd {
            command::Command::Minimap(strip) => {
                Some((strip.strip_id, strip.left, strip.width, strip.content_id))
            },
            _ => None,
        })
        .collect()
}

/// The rows of a minimap `store` that carry runs, each beside its index.
pub fn marked_rows(store: &[LineSummary]) -> Vec<(usize, Vec<MinimapRun>)> {
    store
        .iter()
        .enumerate()
        .filter(|(_, row)| !row.is_empty())
        .map(|(at, row)| (at, row.to_vec()))
        .collect()
}

/// A Coverage Rail row's mark in `class`, two of the rail's three columns.
pub fn rail_mark(class: u8) -> Vec<MinimapRun> {
    vec![MinimapRun {
        start_col: 0,
        len: 2,
        class,
        weight: 255,
    }]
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

/// Bring up the in-process stcfg server against an empty `config.stcfg`.
///
/// Resets the registry so no injected sole host suppresses auto-spawn, opens
/// the file (queuing the in-process spawn), then drives one `update` so the
/// parked host installs. Returns the file path.
pub fn open_stcfg_with_server(h: &mut TestHarness) -> PathBuf {
    h.stoat.lsp_registry = crate::lsp::registry::LspRegistry::new();
    h.stoat.set_lsp_auto_spawn(true);

    let root = PathBuf::from("/cfg");
    let path = root.join("config.stcfg");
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

/// An error diagnostic one column wide at `(line, col)`, for a test whose
/// subject is what the editor does with a diagnostic rather than what is in it.
pub fn diag(line: u32, col: u32, message: &str) -> Diagnostic {
    Diagnostic {
        range: Range::new(Position::new(line, col), Position::new(line, col + 1)),
        severity: Some(DiagnosticSeverity::ERROR),
        code: None,
        code_description: None,
        source: None,
        message: message.to_string(),
        related_information: None,
        tags: None,
        data: None,
    }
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

/// A synthetic mouse event at a screen cell, for a test driving the router
/// through the same entry the terminal uses.
pub fn mouse_event(kind: MouseEventKind, column: u16, row: u16) -> Event {
    Event::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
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

/// A one-character function symbol at `(line, col)` in `file`, in the flat
/// shape a server that reports no nesting sends.
pub fn flat_symbol(name: &str, file: &str, line: u32, col: u32) -> SymbolInformation {
    use lsp_types::{Location, Uri};
    use std::str::FromStr;
    #[allow(deprecated)]
    SymbolInformation {
        name: name.to_string(),
        kind: SymbolKind::FUNCTION,
        tags: None,
        deprecated: None,
        location: Location {
            uri: Uri::from_str(&format!("file://{file}")).expect("uri"),
            range: Range::new(Position::new(line, col), Position::new(line, col + 1)),
        },
        container_name: None,
    }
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

/// A `workspace/didChangeWatchedFiles` registration of one watcher, in the
/// shape a server sends it.
pub fn watched_files_registration(
    id: &str,
    glob_pattern: GlobPattern,
    kind: Option<WatchKind>,
) -> Registration {
    let options = DidChangeWatchedFilesRegistrationOptions {
        watchers: vec![FileSystemWatcher { glob_pattern, kind }],
    };
    Registration {
        id: id.to_string(),
        method: DidChangeWatchedFiles::METHOD.to_string(),
        register_options: Some(serde_json::to_value(options).expect("watcher options serialize")),
    }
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

/// A terminal session over a fake PTY, with a `rows` by `cols` screen.
///
/// The fake comes back beside the session, for a test that reads what the
/// session wrote to its PTY or scripts what the PTY reports.
pub fn fake_term_session(rows: u16, cols: u16) -> (TermSession, Arc<FakeTerminalSession>) {
    let fake = Arc::new(FakeTerminalSession::new());
    let session = TermSession::new(
        TermScreen::new(rows, cols),
        fake.clone(),
        TermSession::next_token(),
    );
    (session, fake)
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

/// The Islands of a modal plate that `scene` declares, as each one's cells and
/// edges in declaration order.
///
/// An Island is a backdrop panel in the theme's editor surface, which sets it
/// apart from the plate's own panels. Without the plate look there are none.
pub fn plate_islands(theme: &Theme, scene: &ApcScene) -> Vec<(Rect, [command::Edge; 4])> {
    let Some(plate) = crate::render::chrome::plate_colors(theme, scene) else {
        return Vec::new();
    };
    scene
        .panels()
        .filter(|panel| panel.backdrop && panel.fill == Some(plate.surface))
        .map(|panel| {
            let cells = Rect::new(panel.left, panel.top, panel.width, panel.height);
            (cells, panel.edges)
        })
        .collect()
}

/// The hairline bars that `scene` declares down the middle of column `x`, as a
/// separator column's `chrome::vline` draws them.
pub fn column_rules(scene: &ApcScene, x: u16) -> usize {
    let middle = i16::try_from(x).expect("a column on screen") * 16 + 8;
    command::decode_stream(scene.bytes())
        .into_iter()
        .filter(
            |cmd| matches!(cmd, command::Command::Bar(bar) if bar.x == middle && bar.width == 1),
        )
        .count()
}

/// The hairline bars that `scene` declares across the middle of row `y`, as a
/// separator row's `chrome::hline` draws them.
pub fn row_rules(scene: &ApcScene, y: u16) -> usize {
    let middle = i16::try_from(y).expect("a row on screen") * 16 + 8;
    command::decode_stream(scene.bytes())
        .into_iter()
        .filter(
            |cmd| matches!(cmd, command::Command::Bar(bar) if bar.y == middle && bar.height == 1),
        )
        .count()
}

/// The gutter mark of an unstaged row of kind `status`.
pub fn mark(status: DiffHunkStatus) -> GutterMark {
    GutterMark {
        status,
        state: MarkState::Unstaged,
    }
}

pub fn field(state: &StoatKeymapState<'_>, name: &str) -> Option<String> {
    match state.get(name) {
        Some(StateValue::String(s)) => Some(s.to_string()),
        _ => None,
    }
}
pub fn resolved(name: &str, args: Vec<Value>) -> ResolvedAction {
    ResolvedAction {
        name: name.to_string(),
        args: args
            .into_iter()
            .map(|value| ResolvedArg { name: None, value })
            .collect(),
    }
}

pub fn corner_badge(label: &str) -> Badge {
    Badge {
        source: BadgeSource::Walkthrough,
        anchor: Anchor::BottomRight,
        state: BadgeState::Complete,
        label: label.to_owned(),
        detail: None,
    }
}

pub fn action(name: &str) -> ResolvedAction {
    ResolvedAction {
        name: name.to_string(),
        args: Vec::new(),
    }
}

/// The diff editors, cell readers, and RGB diff themes that the tests of `render::review` in
/// The diff editors, cell readers, and RGB diff themes that the tests of `render::review` in
/// `stoat` and in `stoat_tests` share.
pub mod render_review {
    use crate::{
        buffer::{BufferId, TextBuffer},
        diff_map::{DiffHunk, DiffHunkStatus, DiffMap, TokenDetail},
        editor_state::EditorState,
        render::review::{
            fold_row_placeholder, render_diff_view, BufferNumbering, DiffColumns, DiffDials,
            DiffLayout,
        },
        theme::Theme,
    };
    use ratatui::{buffer::Buffer, layout::Rect, style::Style};
    use std::sync::{Arc, RwLock};
    use stoat_language::structural_diff;
    use stoat_scheduler::{Executor, TestScheduler};
    use stoat_text::Point;

    pub fn buffer_text(buf: &Buffer, y: u16) -> String {
        (buf.area.x..buf.area.x + buf.area.width)
            .map(|x| buf[(x, y)].symbol().chars().next().unwrap_or(' '))
            .collect()
    }

    /// The cell columns a diff view paints over `area` for files under a
    /// hundred lines, whose gutters take two digits.
    pub fn two_digit_columns(area: Rect) -> DiffColumns {
        DiffColumns::compute(area, DiffLayout::diff_view(2, None))
    }

    /// The cell columns of a 120-wide diff view of files under a hundred
    /// lines, as the 120-wide renders with no scene lay it out.
    pub fn wide_columns() -> DiffColumns {
        two_digit_columns(Rect::new(0, 0, 120, 8))
    }

    /// The left text cells, up to the mid-divider in the two-column layout.
    pub fn left_text(cols: &DiffColumns) -> std::ops::Range<u16> {
        cols.left_text_x..cols.left_text_x + cols.left_content_w as u16
    }

    /// The right text cells.
    pub fn right_text(cols: &DiffColumns) -> std::ops::Range<u16> {
        cols.right_text_x..cols.right_text_x + cols.right_content_w as u16
    }

    /// The cells the left line number shows in.
    pub fn left_num(cols: &DiffColumns) -> std::ops::Range<u16> {
        number_cells(cols, cols.left_x, cols.left_num_x)
    }

    /// The cells a line number shows in on the side that starts at `side_x`.
    ///
    /// A cell gutter writes the number into its field at `num_x`. A rich
    /// gutter's run ends at its sixteenth offset and composites from the cell
    /// it starts in, so a number of up to two digits lands in the cells before
    /// the offset's own cell. The first of those cells also holds the lanes.
    pub fn number_cells(cols: &DiffColumns, side_x: u16, num_x: u16) -> std::ops::Range<u16> {
        match cols.rich {
            Some(rich) => side_x..side_x + rich.number_right / 16,
            None => num_x..num_x + (cols.status_left_x - cols.left_num_x),
        }
    }

    /// A diff-view editor over `text`, diffed against `base`, with the view and
    /// its deleted-block splicing enabled.
    pub fn diff_editor(base: &str, text: &str) -> EditorState {
        let executor = Executor::new(Arc::new(TestScheduler::new()));
        let mut tb = TextBuffer::with_text(BufferId::new(0), text);
        tb.diff_map = Some(DiffMap::from_structural_changes(
            structural_diff::diff(base, text),
            Arc::new(base.to_string()),
            text,
        ));
        let shared = Arc::new(RwLock::new(tb));
        let mut editor = EditorState::new(BufferId::new(0), shared, executor, crate::test_notify());
        editor.set_diff_view(true);
        editor
    }

    /// A diff-view editor over `text` with a hand-built diff map, for hunk shapes
    /// the structural differ will not synthesize from plain text (e.g. moves).
    pub fn diff_editor_with_map(text: &str, dm: DiffMap) -> EditorState {
        let executor = Executor::new(Arc::new(TestScheduler::new()));
        let mut tb = TextBuffer::with_text(BufferId::new(0), text);
        tb.diff_map = Some(dm);
        let shared = Arc::new(RwLock::new(tb));
        let mut editor = EditorState::new(BufferId::new(0), shared, executor, crate::test_notify());
        editor.set_diff_view(true);
        editor
    }

    /// A diff-view editor over the lines `1` to `20`, with one refined
    /// `Modified` hunk over the rows `live`.
    ///
    /// The hunk's base holds `removed` lines named `b<n>` from the hunk's first
    /// line on, and its first and last rows are the marked runs. The rows above
    /// and below the hunk match the base.
    pub fn hunk_editor(live: std::ops::Range<u32>, removed: u32) -> EditorState {
        let text: String = (1..=20).map(|n| format!("{n}\n")).collect();
        let head: String = (1..=live.start).map(|n| format!("{n}\n")).collect();
        let lines: String = (live.start + 1..=live.start + removed)
            .map(|n| format!("b{n}\n"))
            .collect();
        let tail: String = (live.end + 1..=20).map(|n| format!("{n}\n")).collect();
        let dm = DiffMap::from_hunks(
            [DiffHunk {
                status: DiffHunkStatus::Modified,
                unstaged_lines: std::iter::once(live.clone()).collect(),
                marked_rows: vec![live.start..live.start + 1, live.end - 1..live.end],
                relocated_rows: Vec::new(),
                buffer_start_line: live.start,
                buffer_line_range: live,
                base_byte_range: head.len()..head.len() + lines.len() - 1,
                anchor_range: None,
                token_detail: Some(Arc::new(TokenDetail {
                    buffer_spans: Vec::new(),
                    base_spans: Vec::new(),
                    tree: false,
                })),
            }],
            Some(Arc::new(format!("{head}{lines}{tail}"))),
        );
        diff_editor_with_map(&text, dm)
    }

    /// A [`hunk_editor`] whose hunk over rows 4 to 15 has ten base lines, with
    /// a fold row over its rows 6 to 13.
    pub fn hunk_fold_row_editor() -> EditorState {
        let mut editor = hunk_editor(4..16, 10);
        editor.display_map.fold_with(vec![(
            Point::new(6, 0)..Point::new(13, 2),
            fold_row_placeholder(8),
        )]);
        editor
    }

    /// `editor` painted in cells as a diff view over `area`, from its scroll row.
    pub fn paint_cells(editor: &mut EditorState, area: Rect) -> Buffer {
        let mut buf = Buffer::empty(area);
        render_diff_view(
            editor,
            area,
            Style::default(),
            &rgb_diff_theme(),
            &mut buf,
            false,
            None,
            None,
            false,
            DiffDials::shipped(),
            BufferNumbering::Absolute,
            &[],
            false,
        );
        buf
    }

    /// A minimal theme whose diff colors resolve to RGB, so the change washes
    /// engage when rendering a hand-built diff editor off the harness.
    pub fn rgb_diff_theme() -> Theme {
        rgb_diff_theme_with("")
    }

    /// [`rgb_diff_theme`] with the settings in `extra` added to its block.
    pub fn rgb_diff_theme_with(extra: &str) -> Theme {
        let src = format!(
            r##"theme rgbtest {{
            diff.context.fg  = "#808080";
            diff.added.fg    = "#00ff00";
            diff.modified.fg = "#ffff00";
            diff.deleted.fg  = "#ff0000";
            diff.moved.fg    = "#0000ff";
            diff.staged.fg   = "#00ffff";
            diff.unstaged.fg = "#ff00ff";
            diff.approved.fg = "#ff8000";
            diff.unapproved.fg = "#8000ff";
            ui.background.bg = "#282c34";
            {extra}
        }}"##
        );
        let (config, _) = stoat_config::parse(&src);
        Theme::from_config(&config.expect("theme config parses"), "rgbtest")
            .expect("rgb theme builds")
    }

    /// The glyphs of row `y` across `cols`, for locating a rendered line.
    pub fn line_text(buf: &Buffer, y: u16, cols: std::ops::Range<u16>) -> String {
        cols.map(|x| buf[(x, y)].symbol().chars().next().unwrap_or(' '))
            .collect()
    }

    /// The first row whose glyphs across `cols` start with `needle`.
    pub fn row_holding(buf: &Buffer, cols: std::ops::Range<u16>, needle: &str) -> u16 {
        (0..buf.area.height)
            .find(|&y| line_text(buf, y, cols.clone()).starts_with(needle))
            .unwrap_or_else(|| panic!("no row across {cols:?} starts with {needle:?}"))
    }

    /// `a` a's, a space, then `b` b's: a line that wraps after the space when
    /// the a's and the space fit the width and the whole line does not.
    pub fn long_line(a: usize, b: usize) -> String {
        format!("{} {}", "a".repeat(a), "b".repeat(b))
    }

    /// The trimmed glyphs of a continuation row whose text is `text`, which
    /// open with the Wrap Mark and the space after it.
    pub fn continued(text: String) -> String {
        format!("\u{21b3} {text}")
    }
}

/// The span prose that the tests of `workspace::diff` in `stoat` and in `stoat_tests` share.
pub mod workspace_diff {
    use crate::diff_map::{DiffMap, ProseChange};

    /// The prose marks of every span in `dm`, buffer side then base side, with
    /// each run of equal marks merged into one.
    pub fn span_prose(dm: &DiffMap) -> Vec<ProseChange> {
        let mut prose: Vec<ProseChange> = dm
            .hunks()
            .filter_map(|hunk| hunk.token_detail.as_deref())
            .flat_map(|detail| detail.buffer_spans.iter().chain(&detail.base_spans))
            .map(|span| span.prose)
            .collect();
        prose.dedup();
        prose
    }
}

/// The diff maps and scope text that the tests of `diff_changes` in `stoat` and in `stoat_tests`
/// The diff maps and scope text that the tests of `diff_changes` in `stoat` and in `stoat_tests`
/// The diff maps and scope text that the tests of `diff_changes` in `stoat` and in `stoat_tests`
/// share.
pub mod diff_changes {
    use crate::{
        diff_changes::scope_parts, diff_map::DiffMap, display_map::FoldScope,
        theme::FULL_CELL_SCALE,
    };
    use std::sync::Arc;
    use stoat_language::structural_diff;

    /// The map a structural diff of `base` against `text` gives.
    pub fn map_of(base: &str, text: &str) -> DiffMap {
        DiffMap::from_structural_changes(
            structural_diff::diff(base, text),
            Arc::new(base.to_string()),
            text,
        )
    }

    /// Lines `1` to `n`, one per line.
    pub fn numbered(n: u32) -> String {
        (1..=n).map(|line| format!("{line}\n")).collect()
    }

    /// The text of every run of `scope`, with room for all of it.
    pub fn scope_text(scope: &FoldScope) -> String {
        scope_parts(scope, u16::MAX, FULL_CELL_SCALE)
            .iter()
            .map(|part| part.text.as_str())
            .collect()
    }
}

/// The palette, area, and bar shape that the tests of `render::conflict_view::grid` in `stoat` and
/// The palette and area that the tests of `render::conflict_view::grid` in `stoat` and in
/// `stoat_tests` draw with.
pub mod render_conflict_view_grid {
    use ratatui::{layout::Rect, style::Color};

    pub const SUCCESS: [u8; 3] = [0x8f, 0xd1, 0x8a];
    pub const SPECIAL: [u8; 3] = [0xc5, 0x9a, 0xf0];
    pub const DANGER: [u8; 3] = [0xf2, 0x77, 0x7f];
    pub const MUTED: [u8; 3] = [0x83, 0x8a, 0x98];
    pub const TEXT: [u8; 3] = [0xdf, 0xe2, 0xe8];
    pub const DIVIDER: [u8; 3] = [0x22, 0x25, 0x2b];
    pub const CHIP_CONFLICT: [u8; 3] = [0x33, 0x20, 0x1f];
    pub const CHIP_OURS: [u8; 3] = [0x1d, 0x2a, 0x1f];
    pub const CHIP_THEIRS: [u8; 3] = [0x2a, 0x22, 0x36];

    /// The paint area, wide enough that the merged column ends past its chip, and
    /// tall enough to hold the eleven rows of the one-sided edits test under the
    /// two header rows.
    pub const AREA: Rect = Rect::new(0, 0, 158, 13);

    pub fn rgb([r, g, b]: [u8; 3]) -> Color {
        Color::Rgb(r, g, b)
    }
}

/// The palette entries and names that the tests of `command_palette` in `stoat` and in
/// `stoat_tests` share.
pub mod command_palette {
    use crate::{
        command_palette::{input_group, refilter, Availability, PaletteCommand, PaletteScope},
        user_command::CommandSet,
    };
    use stoat_action::registry;

    /// The registry entry that `command` names. These tests list no user
    /// command, so a user command fails the test.
    pub fn entry_of(command: &PaletteCommand) -> &'static registry::RegistryEntry {
        match command {
            PaletteCommand::Action(entry) => entry,
            PaletteCommand::User(command) => panic!("`{}` is a user command", command.name),
        }
    }

    /// The command names the palette lists for `text`, in display order. Use
    /// this for ranking and display assertions, which are about the text the
    /// user sees.
    pub fn names_for(text: &str) -> Vec<&'static str> {
        entries_for(text, PaletteScope::All, &Availability::default())
            .iter()
            .map(|e| e.command_name.as_str())
            .collect()
    }

    pub fn entries_for(
        text: &str,
        scope: PaletteScope,
        availability: &Availability,
    ) -> Vec<&'static registry::RegistryEntry> {
        let mut filtered = Vec::new();
        let mut match_indices = Vec::new();
        let mut selected = 0;
        refilter(
            text,
            input_group(text, availability, &CommandSet::default()),
            scope,
            availability,
            &CommandSet::default(),
            &mut filtered,
            &mut match_indices,
            &mut selected,
        );
        filtered.iter().map(entry_of).collect()
    }

    /// The user command `greet`, which takes one argument.
    pub const GREET: &str =
        r#"command greet { arg who = text; run = shell("echo hello {who}"); output = notify; }"#;
}

/// The paths and narrowing candidates that the tests of `picker` in `stoat` and in `stoat_tests`
/// share.
pub mod picker {
    use std::path::PathBuf;

    pub fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    /// A candidate set with enough shared substructure that most queries keep
    /// some rows and drop others, which is where a wrong subset shows up.
    pub fn narrowing_base() -> Vec<PathBuf> {
        let mut base: Vec<PathBuf> = Vec::new();
        for dir in ["src", "srv", "Src", "tests", "docs/deep"] {
            for stem in ["main", "Main", "lib", "loader", "mod", "read_me"] {
                for ext in ["rs", "md"] {
                    base.push(p(&format!("/repo/{dir}/{stem}.{ext}")));
                }
            }
        }
        base
    }
}

/// The palette rows, layouts, and cell metrics that the tests of `render::command_palette` in
/// The plate palette, runs, and row readers that the tests of `render::picker` in `stoat` and in
/// The plate palette, runs, and row readers that the tests of `render::picker` in `stoat` and in
/// The plate palette, runs, and row readers that the tests of `render::picker` in `stoat` and in
/// `stoat_tests` share.
pub mod render_picker {
    use crate::{
        render::picker::{plate_header, FilterHeader, PlateHeader, FILTER_PROMPT},
        theme::Theme,
    };
    use ratatui::{
        buffer::Buffer,
        layout::Rect,
        style::{Color, Style},
    };
    use stoatty_protocol::command::{decode_stream, BarCommand, Command, TextRunCommand};

    /// The header a finder-like modal paints, its chip at the row's end.
    pub const FINDER_HEADER: FilterHeader<'static> = FilterHeader {
        label: "Files",
        prompt: FILTER_PROMPT,
        count: Some((14, 890)),
        chips: &[("S-Tab \u{00B7} git only", true)],
    };

    pub const PLATE_GROUND: [u8; 3] = [1, 1, 1];
    pub const PLATE_LABEL: [u8; 3] = [3, 3, 3];
    pub const PLATE_TEXT: [u8; 3] = [4, 4, 4];
    pub const PLATE_MUTED: [u8; 3] = [5, 5, 5];
    pub const PLATE_CHIP_TEXT: [u8; 3] = [6, 6, 6];
    pub const PLATE_CHIP_FILL: [u8; 3] = [7, 7, 7];

    /// A theme of the `PLATE_` colors, whose plate needs a scene that reads
    /// nudges.
    pub fn plate_header_theme() -> Theme {
        let src = r##"theme t {
            ui.surface.ground.bg = "#010101";
            ui.background.bg = "#020202";
            ui.modal.label = { fg: "#030303", modifiers: [bold] };
            ui.text.fg = "#040404";
            ui.text.muted.fg = "#050505";
            ui.chip = { fg: "#060606", bg: "#070707" };
            diff.deleted.fg = "#080808";
            ui.border.inactive.fg = "#090909";
        }"##;
        let (config, _) = stoat_config::parse(src);
        Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads")
    }

    /// A plate header run of `text` at `col` sixteenths on the header row.
    pub fn plate_run(col: i16, text: &str, color: [u8; 3], bg: [u8; 3], bold: bool) -> Command {
        Command::TextRun(TextRunCommand {
            col,
            row: 16,
            scale: 256,
            color,
            bg: Some(bg),
            bold,
            italic: false,
            follow: 0,
            anchor: None,
            text: text.to_owned(),
        })
    }

    /// The block caret's bar at `col` sixteenths on the header row, 1
    /// sixteenth under the row's top and 13 high in the text color.
    pub fn plate_caret_bar(col: i16) -> Command {
        Command::Bar(BarCommand {
            x: col,
            y: 17,
            width: 16,
            height: 13,
            color: PLATE_TEXT,
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        })
    }

    /// The rounded bar of an active chip, `width` sixteenths from `x` on the
    /// header row at `y`.
    pub fn plate_chip_bar(x: i16, y: i16, width: u16) -> Command {
        Command::Bar(BarCommand {
            x,
            y,
            width,
            height: 16,
            color: PLATE_CHIP_FILL,
            occludes: false,
            hatch: None,
            radius: 4,
            corners: 0,
        })
    }

    /// The commands of a scene, less the ends that close its runs.
    pub fn plate_commands(scene: &stoat_widgets::ApcScene) -> Vec<Command> {
        decode_stream(scene.bytes())
            .into_iter()
            .filter(|command| *command != Command::TextRunEnd)
            .collect()
    }

    /// A muted span and a sha span in their own colors, the meta that every
    /// title header test paints.
    pub fn title_meta() -> [(String, Style); 2] {
        [
            (
                "fake \u{b7} ".to_owned(),
                Style::default().fg(Color::Rgb(5, 5, 5)),
            ),
            ("c1".to_owned(), Style::default().fg(Color::Rgb(10, 10, 10))),
        ]
    }

    /// The buffer and the scene of a title header of `Commit`, `two`, `meta`,
    /// and the read-only chip, which [`plate_header`] paints into the inner
    /// rect (2, 1, `width`, 4) under a theme of the `PLATE_` colors, by a
    /// scene that reads nudges where `nudges` holds.
    pub fn painted_title_header(
        meta: &[(String, Style)],
        width: u16,
        nudges: bool,
    ) -> (Buffer, stoat_widgets::ApcScene) {
        let theme = {
            let src = r##"theme t {
                ui.surface.ground.bg = "#010101";
                ui.background.bg = "#020202";
                ui.modal.label = { fg: "#030303", modifiers: [bold] };
                ui.text.fg = "#040404";
                ui.text.muted.fg = "#050505";
                ui.preview.chip = { fg: "#060606", bg: "#070707" };
                ui.border.inactive.fg = "#090909";
            }"##;
            let (config, _) = stoat_config::parse(src);
            Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads")
        };
        let header = PlateHeader {
            label: "Commit",
            title: "two",
            meta,
            chip: Some("preview \u{b7} read-only"),
        };
        let mut buf = Buffer::empty(Rect::new(0, 0, width + 4, 6));
        let mut scene = stoat_widgets::ApcScene::new();
        scene.set_nudge_protocol(nudges);
        plate_header(
            &mut buf,
            Rect::new(2, 1, width, 4),
            &header,
            &theme,
            &mut scene,
        );
        (buf, scene)
    }
}

/// The palette layouts and cell metrics that the tests of `render::command_palette` in `stoat` and
/// in `stoat_tests` share.
pub mod render_command_palette {
    use crate::render::{
        command_palette::{palette_filter_layout, DOC_ROWS},
        pixel_rows::RowMetrics,
    };
    use ratatui::layout::Rect;

    pub fn layout(
        area: Rect,
        content_rows: u16,
        zoom: i8,
    ) -> crate::render::command_palette::PaletteFilterLayout {
        palette_filter_layout(area, content_rows, zoom, 1, DOC_ROWS)
            .expect("the area hosts the palette")
    }

    /// The metrics of a 9 by 18 px cell at a display scale of 1.
    pub const M1: RowMetrics = RowMetrics {
        cell: [9, 18],
        scale: 1.0,
    };
}

/// The cell shape, placements, and command readers that the tests of `image_emit` in `stoat` and in
/// The cell shape and command reader that the tests of `image_emit` in `stoat` and in `stoat_tests`
/// share.
pub mod image_emit {
    use stoatty_protocol::{
        command::{decode_stream, Command},
        kitty::Action,
    };

    /// An 8x16 cell, the ordinary shape, so a square image needs twice as many
    /// columns as rows to come out square on screen.
    pub const CELL: (u16, u16) = (8, 16);

    /// The graphics commands in a batch, in order, as (action, id, placement,
    /// free data).
    pub fn actions(batch: &[u8]) -> Vec<(Action, u32, u32, bool)> {
        decode_stream(batch)
            .into_iter()
            .filter_map(|command| match command {
                Command::Kitty(frame) => Some((
                    frame.control.action,
                    frame.control.id,
                    frame.control.placement,
                    frame.control.delete.free_data,
                )),
                _ => None,
            })
            .collect()
    }
}

/// The per-page endpoints that the tests of `smooth_scroll` in `stoat` and in `stoat_tests` share.
pub mod smooth_scroll {
    use crate::display_map::{highlights::HighlightEndpoints, DisplaySnapshot};
    use std::sync::Arc;

    /// The endpoints a page resolved for itself before a refill began sharing
    /// one set across its pages, which is the behavior these tests pin.
    pub fn page_endpoints(
        snapshot: &DisplaySnapshot,
        top_row: u32,
        height: u16,
    ) -> Arc<HighlightEndpoints> {
        snapshot.highlighted_endpoints(top_row..top_row + height as u32)
    }
}

/// The completion items and popups that the tests of `completion::request` in `stoat` and in
/// `stoat_tests` share.
pub mod completion_request {
    use crate::completion::{CompletionItem, CompletionPopup, CompletionSource};
    use std::sync::Arc;

    /// A buffer-word item, which carries no server fields.
    pub fn word(label: &str) -> CompletionItem {
        CompletionItem {
            label: label.to_string(),
            source: CompletionSource::Word,
            kind: None,
            detail: None,
            documentation: None,
            replace_range: crate::completion::unused_replace_range(),
            insert_text: label.to_string(),
            is_snippet: false,
            lsp_item: None,
            server: None,
        }
    }

    /// A server item, optionally carrying the two fields a server uses to steer
    /// matching and ordering.
    pub fn served(
        label: &str,
        filter_text: Option<&str>,
        sort_text: Option<&str>,
    ) -> CompletionItem {
        CompletionItem {
            source: CompletionSource::Lsp,
            lsp_item: Some(Box::new(lsp_types::CompletionItem {
                label: label.to_string(),
                filter_text: filter_text.map(str::to_string),
                sort_text: sort_text.map(str::to_string),
                ..Default::default()
            })),
            server: Some(Arc::from("test")),
            ..word(label)
        }
    }

    /// A popup over `prefix`, anchored at the start of the line.
    pub fn popup_over(items: Vec<CompletionItem>, prefix: &str) -> CompletionPopup {
        CompletionPopup {
            prefix_range: 0..prefix.len(),
            prefix: prefix.to_string(),
            ..CompletionPopup::showing(items)
        }
    }
}

/// The tokens and edits that the tests of `lsp::semantic_tokens` in `stoat` and in `stoat_tests`
/// share.
pub mod lsp_semantic_tokens {
    use lsp_types::{SemanticToken, SemanticTokensEdit};

    /// A one-character token identified by `n`, which it carries as its column
    /// step so a splice's output says which of the originals survived where.
    /// Every token stays on the first line, so a converted stream lands inside a
    /// single-line fixture buffer.
    pub fn tok(n: u32) -> SemanticToken {
        SemanticToken {
            delta_line: 0,
            delta_start: n,
            length: 1,
            token_type: 0,
            token_modifiers_bitset: 0,
        }
    }

    pub fn edit(start: u32, delete_count: u32, data: Option<Vec<u32>>) -> SemanticTokensEdit {
        SemanticTokensEdit {
            start,
            delete_count,
            data: data.map(|ns| ns.into_iter().map(tok).collect()),
        }
    }
}

/// The protocol positions that the tests of `lsp::util` in `stoat` and in `stoat_tests` share.
pub mod lsp_util {
    use lsp_types::Position;

    pub fn pos(line: u32, character: u32) -> Position {
        Position::new(line, character)
    }
}

/// The completion item that the tests of `render::completion` in `stoat` and in `stoat_tests` build
/// on.
pub mod render_completion {
    use crate::completion::{CompletionItem, CompletionSource};

    pub fn make_item(label: &str) -> CompletionItem {
        CompletionItem {
            label: label.into(),
            source: CompletionSource::Lsp,
            kind: None,
            detail: None,
            replace_range: crate::completion::unused_replace_range(),
            insert_text: label.into(),
            is_snippet: false,
            documentation: None,
            lsp_item: None,
            server: None,
        }
    }
}

/// The commits, pickers, graph themes, and graph paint readers that the tests of `commit_picker` in
/// `stoat` and in `stoat_tests` share.
pub mod commit_picker {
    use crate::{
        buffer::BufferId,
        commit_graph,
        commit_list::PreviewCache,
        commit_picker::{CommitPicker, CommitPickerRole, COMMIT_COLUMNS},
        editor_state::EditorId,
        host::CommitInfo,
        input_view::{InputView, SubmitTarget},
    };
    use std::{collections::HashMap, path::PathBuf};
    use stoatty_protocol::command;

    pub fn commit(sha: &str, summary: &str) -> CommitInfo {
        CommitInfo {
            sha: sha.to_string(),
            short_sha: sha.chars().take(7).collect(),
            summary: summary.to_string(),
            author_name: "test".into(),
            author_email: "t@t".into(),
            time: 0,
            parents: Vec::new(),
        }
    }

    /// A picker over `commits` (newest first) with `branches` as
    /// `(name, sha)` pairs, opened over `ref_sha`.
    pub fn picker(
        commits: Vec<CommitInfo>,
        branches: &[(&str, &str)],
        ref_sha: &str,
    ) -> CommitPicker {
        let mut branch_tips: HashMap<String, Vec<String>> = HashMap::new();
        for (name, sha) in branches {
            branch_tips
                .entry((*sha).to_string())
                .or_default()
                .push((*name).to_string());
        }
        let mut p = CommitPicker {
            role: CommitPickerRole::PickBase,
            workdir: PathBuf::from("/repo"),
            repo: {
                let host = crate::host::FakeGit::new();
                host.add_repo("/repo");
                crate::host::GitHost::discover(&host, std::path::Path::new("/repo"))
                    .expect("the repo was just added")
            },
            ref_sha: ref_sha.to_string(),
            input: InputView {
                editor_id: EditorId::default(),
                buffer_id: BufferId::new(0),
                target: SubmitTarget::CommitPicker,
            },
            commits,
            branch_tips,
            filtered: Vec::new(),
            match_indices: Vec::new(),
            last_pattern: None,
            selected: 0,
            viewport_rows: None,
            preview_sessions: PreviewCache::default(),
            pending_preview: None,
            pending_commits: None,
            requested_preview: None,
            filter_column: None,
            preview_scroll: 0,
            // The fixture's commits sit at epoch zero, so this dates every row
            // to "now" and keeps the age column out of the row assertions.
            now_epoch: 0,
            scope_stack: Vec::new(),
            scope_label: None,
            range_from: None,
            graph: (Vec::new(), 0),
            graph_lanes: None,
            col_widest: [0; COMMIT_COLUMNS],
            filter_generation: 0,
            rows: Vec::new(),
            commits_generation: 0,
            last_filter_key: None,
        };
        p.rebuild_rows();
        p.graph = commit_graph::assign_lanes(&p.commits);
        p.refilter("");
        p
    }

    /// A history whose newest commit merges a side branch back into the
    /// mainline, so the graph has a two-parent row to draw.
    pub fn merge_history() -> Vec<CommitInfo> {
        let mut merge = commit("mmm0000", "merge the feature");
        merge.parents = vec!["bbb2222".into(), "fff4444".into()];
        let mut mainline = commit("bbb2222", "rename the gadget");
        mainline.parents = vec!["aaa1111".into()];
        let mut feature = commit("fff4444", "add the widget");
        feature.parents = vec!["aaa1111".into()];

        vec![
            merge,
            mainline,
            feature,
            commit("aaa1111", "initial import"),
        ]
    }

    /// A theme stating both the RGB foreground the graph's rich path gates on
    /// and the modal background its blends and halos are drawn from, rather
    /// than relying on whatever the default carries.
    pub fn graph_theme() -> crate::theme::Theme {
        graph_theme_with("")
    }

    /// [`graph_theme`] with the scope lines of `extra` added.
    pub fn graph_theme_with(extra: &str) -> crate::theme::Theme {
        let src = format!(
            r##"theme t {{ ui.text.fg = "#ffffff"; ui.modal.palette.bg = "#282c34"; {extra} }}"##
        );
        let (config, _) = stoat_config::parse(&src);
        crate::theme::Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads")
    }

    /// The modal background [`graph_theme`] declares, which is the color every
    /// halo and merge hole is drawn in.
    pub const GRAPH_BG: [u8; 3] = [0x28, 0x2c, 0x34];

    /// Every node disc the graph emitted, in emission order, as
    /// `(width, color)`. A node is the zero-length path the renderer draws as a
    /// disc, so the lane runs between rows -- which carry two or more points --
    /// are left out.
    pub fn node_discs(scene: &mut stoat_widgets::ApcScene) -> Vec<(u16, [u8; 3])> {
        use stoatty_protocol::command::Command;

        command::decode_stream(scene.buffer())
            .into_iter()
            .filter_map(|cmd| match cmd {
                Command::Polyline(line) if line.points.len() == 1 => Some((line.width, line.color)),
                _ => None,
            })
            .collect()
    }

    /// Paint `p`'s graph into a fresh buffer and scene under `theme`, returning
    /// both so a test can look at either path's output.
    ///
    /// `live` is whether the host can draw APC components, the other half of the
    /// rich-versus-glyph decision alongside the theme's colors.
    pub fn painted_graph(
        p: &CommitPicker,
        theme: &crate::theme::Theme,
        live: bool,
    ) -> (ratatui::buffer::Buffer, stoat_widgets::ApcScene) {
        painted(
            &crate::render::commit_picker::picker_graph(p, theme),
            theme,
            live,
        )
    }

    /// Paint `graph` into a fresh 8 by 4 buffer and scene under `theme`.
    pub fn painted(
        graph: &crate::render::commit_picker::GraphPaint<'_>,
        theme: &crate::theme::Theme,
        live: bool,
    ) -> (ratatui::buffer::Buffer, stoat_widgets::ApcScene) {
        let area = ratatui::layout::Rect::new(0, 0, 8, 4);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        let mut scene = stoat_widgets::ApcScene::new();
        scene.set_live(live);
        crate::render::commit_picker::paint_commit_graph(
            graph, 0, area, theme, &mut buf, &mut scene,
        );
        (buf, scene)
    }
}

/// The argument lists that the tests of `action_handlers::terminal` in `stoat` and in `stoat_tests`
/// share.
pub mod action_handlers_terminal {
    pub fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }
}

/// The shell outputs and invocation reader that the tests of `user_command::run` and
/// `action_handlers::user_command`, in `stoat` and in `stoat_tests`, share.
pub mod user_command_run {
    use crate::host::ShellOutput;
    use stoat_host::FakeShell;

    pub fn output(stdout: &[u8], stderr: &[u8], exit_code: i32) -> ShellOutput {
        ShellOutput {
            stdout: stdout.to_vec(),
            stderr: stderr.to_vec(),
            exit_code,
        }
    }

    /// The lines that `shell` ran, in order.
    pub fn ran(shell: &FakeShell) -> Vec<String> {
        shell.invocations().into_iter().map(|run| run.cmd).collect()
    }
}

/// The Cmds, status theme, and status reader that the tests of `render::run_pane` in `stoat` and in
/// `stoat_tests` share.
pub mod render_run_pane {
    use crate::{render::run_pane::status_parts, run::Cmd, theme::Theme};
    use ratatui::style::Color;
    use std::{
        path::PathBuf,
        time::{Duration, Instant},
    };

    pub fn block_with(rows: &str, error: Option<&str>) -> Cmd {
        let mut block = Cmd::new("cmd".to_owned(), PathBuf::from("/repo"), 20);
        block.grid.feed(rows.as_bytes());
        block.error = error.map(str::to_owned);
        block
    }

    /// A theme with the colors of a Run Block's status, finished or running.
    pub fn status_theme() -> Theme {
        let (config, _) = stoat_config::parse(
            r##"theme t {
                ui.badge.complete.fg = "#8fd18a";
                ui.error.fg = "#f2777f";
                ui.text.muted.fg = "#838a98";
                ui.statusline.run.fg = "#c59af0";
            }"##,
        );
        Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads")
    }

    /// A Cmd that finished with `exit_status` after running for `ran`, on its
    /// `run_count`th run.
    pub fn finished(exit_status: Option<i32>, ran: Duration, run_count: u32) -> Cmd {
        let mut cmd = block_with("", None);
        let started = Instant::now();
        cmd.started = Some(started);
        cmd.ended = Some(started + ran);
        cmd.finished = true;
        cmd.exit_status = exit_status;
        cmd.run_count = run_count;
        cmd
    }

    /// The text and the foreground of each part of `cmd`'s status.
    pub fn status(cmd: &Cmd, theme: &Theme) -> Vec<(String, Option<Color>)> {
        status_parts(cmd, &slotmap::SlotMap::with_key(), theme)
            .into_iter()
            .map(|part| (part.text, part.style.fg))
            .collect()
    }
}

/// The cell metrics that the tests of `render::job_list` in `stoat` and in `stoat_tests` share.
pub mod render_job_list {
    use crate::render::pixel_rows::RowMetrics;

    /// The board's 9 by 18 px cell at the scale 1.
    pub const M1: RowMetrics = RowMetrics {
        cell: [9, 18],
        scale: 1.0,
    };

    /// The board's cell at the scale 2, 18 by 36 physical px.
    pub const M2: RowMetrics = RowMetrics {
        cell: [18, 36],
        scale: 2.0,
    };
}

/// The cell metrics that the tests of `render::job_glance` in `stoat` and in `stoat_tests` share.
pub mod render_job_glance {
    use crate::render::pixel_rows::RowMetrics;

    /// The board's 9 by 18 px cell at the scale 1.
    pub const M1: RowMetrics = RowMetrics {
        cell: [9, 18],
        scale: 1.0,
    };
}
