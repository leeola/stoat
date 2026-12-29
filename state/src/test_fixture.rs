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
//!
//! The fixtures here need no harness, so the state's own tests reach them. The
//! ones that drive a `TestHarness` live in `stoat`'s `test_fixture`, which
//! re-exports these beside its own.
//!
//! A fixture that paints through render lives in render's own `test_fixture`,
//! since render sits above the state.

use crate::{
    app::Stoat,
    badge::{Anchor, Badge, BadgeSource, BadgeState},
    diff_map::{DiffHunkStatus, GutterMark, MarkState},
    host::FakeTerminalSession,
    keymap::{KeymapState, ResolvedAction, ResolvedArg, StateValue},
    keymap_state::StoatKeymapState,
    term_screen::TermScreen,
    term_session::TermSession,
    ui::ApcBatch,
    window::WindowId,
};
use crossterm::event::{Event, KeyModifiers, MouseEvent, MouseEventKind};
use lsp_types::{
    Diagnostic, DiagnosticSeverity, DidChangeWatchedFilesRegistrationOptions,
    DocumentDiagnosticReport, DocumentDiagnosticReportResult, FileSystemWatcher,
    FullDocumentDiagnosticReport, GlobPattern, Position, Range, Registration,
    RelatedFullDocumentDiagnosticReport, SymbolInformation, SymbolKind, WatchKind,
    notification::{DidChangeWatchedFiles, Notification},
};
use std::sync::Arc;
use stoat_config::Value;
use stoat_widgets::ApcScene;
use stoatty_protocol::{
    PROTOCOL_VERSION,
    command::{self, LineSummary, MinimapRun},
};
use tokio::sync::mpsc::UnboundedReceiver;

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

/// Drain every batch queued on the Extended Windows' APC channel and decode
/// the batches of `window`, in order, into one command list.
///
/// The batches of other windows are drained and dropped, so the channel is
/// empty afterwards, as [`drain_apc`] leaves the main one.
pub fn drain_apc_window(
    rx: &mut UnboundedReceiver<ApcBatch>,
    window: WindowId,
) -> Vec<command::Command> {
    let mut cmds = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        if batch.window == window {
            cmds.extend(command::decode_stream(&batch.bytes));
        }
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

/// The answer to a diagnostics pull that lists all of `diagnostics`, under the
/// `result_id` that the next pull hands back.
pub fn full_report(
    diagnostics: Vec<Diagnostic>,
    result_id: &str,
) -> DocumentDiagnosticReportResult {
    DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(
        RelatedFullDocumentDiagnosticReport {
            related_documents: None,
            full_document_diagnostic_report: FullDocumentDiagnosticReport {
                result_id: Some(result_id.to_string()),
                items: diagnostics,
            },
        },
    ))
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

/// Stand a stoatty that gives every window a screen behind `stoat`, the
/// state [`Stoat::extended_windows_on`] reads.
pub fn with_extended_windows(stoat: &mut Stoat) {
    stoat.stoatty = true;
    stoat.stoatty_protocol = PROTOCOL_VERSION;
    stoat.window_ipc_connected = true;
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

/// The diff-view editors that the tests of `diff_rows`, of `render::review`, and
/// of `stoat_tests` share.
pub mod diff_rows {
    use crate::{
        buffer::{BufferId, SharedBuffer, TextBuffer},
        diff_map::DiffMap,
        editor_state::EditorState,
    };
    use std::sync::{Arc, RwLock};
    use stoat_language::structural_diff;
    use stoat_scheduler::{Executor, TestScheduler};

    /// A diff-view editor over `text`, diffed against `base`, with the view and
    /// its deleted-block splicing enabled.
    pub fn diff_editor(base: &str, text: &str) -> EditorState {
        diff_editor_and_buffer(base, text).0
    }

    /// A [`diff_editor`] with the buffer it shows, whose hunks are anchored as
    /// a landed diff's are. An edit of the buffer leaves the diff stale.
    pub fn diff_editor_and_buffer(base: &str, text: &str) -> (EditorState, SharedBuffer) {
        let executor = Executor::new(Arc::new(TestScheduler::new()));
        let mut tb = TextBuffer::with_text(BufferId::new(0), text);
        let mut dm = DiffMap::from_structural_changes(
            structural_diff::diff(base, text),
            Arc::new(base.to_string()),
            text,
        );
        dm.anchor_hunks(&tb.snapshot);
        tb.diff_map = Some(dm);
        let buffer = Arc::new(RwLock::new(tb));

        let mut editor = EditorState::new(
            BufferId::new(0),
            buffer.clone(),
            executor,
            crate::test_notify(),
        );
        editor.set_diff_view(true);
        (editor, buffer)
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
}

/// The span prose that the tests of `workspace::diff` and of `stoat_tests` share.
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

/// The diff maps and scope text that the tests of `diff_changes` and of `stoat_tests` share.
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

/// The palette and area that the tests of `render::conflict_view::grid` and of `stoat_tests`
/// draw with.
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

/// The palette entries and names that the tests of `command_palette` and of `stoat_tests`
/// share.
pub mod command_palette {
    use crate::{
        command_palette::{Availability, PaletteCommand, PaletteScope, input_group, refilter},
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

/// The paths and narrowing candidates that the tests of `picker` and of `stoat_tests` share.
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

/// The cell shape and command reader that the tests of `image_emit` and of `stoat_tests` share.
pub mod image_emit {
    use stoatty_protocol::{
        command::{Command, decode_stream},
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

/// The per-page endpoints that the tests of `smooth_scroll` and of `stoat_tests` share.
pub mod smooth_scroll {
    use crate::display_map::{DisplaySnapshot, highlights::HighlightEndpoints};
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

/// The completion items and popups that the tests of `completion::request` and of `stoat_tests`
/// share.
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

/// The tokens and edits that the tests of `lsp::semantic_tokens` and of `stoat_tests` share.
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

/// The protocol positions that the tests of `lsp::util` and of `stoat_tests` share.
pub mod lsp_util {
    use lsp_types::Position;

    pub fn pos(line: u32, character: u32) -> Position {
        Position::new(line, character)
    }
}

/// The completion item that the tests of `render::completion` and of `stoat_tests` build on.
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

/// The commits, pickers, graph themes, and graph paint readers that the tests of `commit_picker`,
/// of `render::commit_picker`, and of `stoat_tests` share.
pub mod commit_picker {
    use crate::{
        buffer::BufferId,
        commit_graph,
        commit_list::PreviewCache,
        commit_picker::{COMMIT_COLUMNS, CommitPicker, CommitPickerRole},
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
}

/// The patch document that the tests of `commit_preview` and of `render::commit_patch` share.
pub mod commit_preview {
    use crate::{
        display_map::{FoldEnd, FoldScope, ScopeMark},
        review::ReviewFileInput,
        review_session::DiffDocument,
    };
    use std::{path::PathBuf, sync::Arc};
    use stoat_language::ScopeSegment;

    /// A document of `a.txt`, whose 40 lines change at line 5, gain a line
    /// after it, and change at line 32, and `b.txt`, a new file of one line.
    /// The first hunk of `a.txt` carries [`alpha_scope`].
    pub fn two_files() -> DiffDocument {
        let base: String = (1..=40).map(|n| format!("l{n}\n")).collect();
        let buffer: String = (1..=40)
            .map(|n| match n {
                5 => "L5\nnew\n".to_string(),
                32 => "L32\n".to_string(),
                _ => format!("l{n}\n"),
            })
            .collect();
        let mut doc = DiffDocument::default();
        doc.add_files(vec![
            input("a.txt", &base, &buffer),
            input("b.txt", "", "new\n"),
        ]);
        let first = doc.files[0].chunks[0];
        if let Some(chunk) = doc.chunks.get_mut(&first) {
            chunk.scope = Some(Arc::new(alpha_scope()));
        }
        doc
    }

    /// The Scope of a hunk inside `fn alpha`.
    pub fn alpha_scope() -> FoldScope {
        FoldScope {
            segments: vec![ScopeSegment {
                keyword: Some("fn".to_string()),
                name: "alpha".to_string(),
                item_range: 0..0,
                name_range: 0..0,
            }],
            split: None,
            end: FoldEnd::None,
            mark: ScopeMark::None,
        }
    }

    fn input(path: &str, base: &str, buffer: &str) -> ReviewFileInput {
        ReviewFileInput {
            path: PathBuf::from(path),
            rel_path: path.to_string(),
            language: None,
            base_text: Arc::new(base.to_string()),
            buffer_text: Arc::new(buffer.to_string()),
        }
    }
}

/// The shell outputs and invocation reader that the tests of `user_command::run`, of
/// `action_handlers::user_command`, and of `stoat_tests` share.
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

/// The cell metrics that the tests of `render::job_list` and of `stoat_tests` share.
pub mod render_job_list {
    use crate::picker::RowMetrics;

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

/// The cell metrics that the tests of `render::job_glance` and of `stoat_tests` share.
pub mod render_job_glance {
    use crate::picker::RowMetrics;

    /// The board's 9 by 18 px cell at the scale 1.
    pub const M1: RowMetrics = RowMetrics {
        cell: [9, 18],
        scale: 1.0,
    };
}

/// The files a table view's or a data diff's tests open, as the boards of the
/// Data View page draw them.
pub mod table {
    use crate::{
        buffer::BufferId,
        editor_state::EditorId,
        table::{SourceFormat, TableSource, TableState},
    };
    use std::sync::Arc;
    use stoat_kit::{
        chip::{self, Layout},
        doc::Doc,
        plan,
        run::{self, Event, RunOptions, Summary},
        source::{Catalog, DocRelation, Relation, Row, SourceError, SourceName, SourceOption},
        syntax::parser,
    };

    /// Ten sales rows, a CSV header and its data as the TableDiff board
    /// draws them.
    pub const SALES_CSV: &str = "order_id,date,region,product,qty,revenue,rep\n\
                                 10241,2026-10-13,west,stoat tee,6,144.00,ada\n\
                                 10242,2026-10-12,west,ermine mug,9,126.00,rue\n\
                                 10243,2026-10-03,south,ermine mug,4,56.00,mo\n\
                                 10244,2026-10-03,south,stoat tee,2,48.00,ada\n\
                                 10245,2026-10-31,east,ermine mug,10,140.00,sol\n\
                                 10246,2026-10-31,west,den lamp,11,649.00,rue\n\
                                 10247,2026-10-02,east,whisker pen,10,62.50,ada\n\
                                 10248,2026-10-10,south,stoat tee,9,216.00,lin\n\
                                 10249,2026-10-19,north,ermine mug,9,126.00,rue\n\
                                 10250,2026-10-04,east,stoat tee,11,264.00,kai\n";

    /// The twenty sales rows the TableDiff board draws on its HEAD side,
    /// orders 10241 through 10260.
    pub const SALES_HEAD: &str = "order_id,date,region,product,qty,revenue,rep\n\
                                  10241,2026-10-13,west,stoat tee,6,144.00,ada\n\
                                  10242,2026-10-12,west,ermine mug,9,126.00,rue\n\
                                  10243,2026-10-03,south,ermine mug,4,56.00,mo\n\
                                  10244,2026-10-03,south,stoat tee,2,48.00,ada\n\
                                  10245,2026-10-31,east,ermine mug,10,140.00,sol\n\
                                  10246,2026-10-31,west,den lamp,11,649.00,rue\n\
                                  10247,2026-10-02,east,whisker pen,10,62.50,ada\n\
                                  10248,2026-10-10,south,stoat tee,9,216.00,lin\n\
                                  10249,2026-10-19,north,ermine mug,9,126.00,rue\n\
                                  10250,2026-10-04,east,stoat tee,11,264.00,kai\n\
                                  10251,2026-10-23,west,den lamp,2,118.00,rue\n\
                                  10252,2026-10-07,south,den lamp,1,59.00,sol\n\
                                  10253,2026-10-25,north,whisker pen,9,56.25,mo\n\
                                  10254,2026-10-12,north,whisker pen,10,62.50,lin\n\
                                  10255,2026-10-03,north,stoat tee,3,72.00,rue\n\
                                  10256,2026-10-24,south,burrow mat,8,308.00,kai\n\
                                  10257,2026-10-04,south,ermine mug,10,140.00,lin\n\
                                  10258,2026-10-30,south,stoat tee,6,144.00,mo\n\
                                  10259,2026-10-25,north,ermine mug,1,14.00,kai\n\
                                  10260,2026-10-20,south,burrow mat,12,462.00,rue\n";

    /// The twenty sales rows the TableDiff board draws on its working side.
    ///
    /// Against [`SALES_HEAD`] it drops orders 10246 and 10256, changes two
    /// cells of 10244 and one each of 10248 and 10252, and adds 10301 and
    /// 10302 at the end.
    pub const SALES_WORK: &str = "order_id,date,region,product,qty,revenue,rep\n\
                                  10241,2026-10-13,west,stoat tee,6,144.00,ada\n\
                                  10242,2026-10-12,west,ermine mug,9,126.00,rue\n\
                                  10243,2026-10-03,south,ermine mug,4,56.00,mo\n\
                                  10244,2026-10-03,south,stoat tee,4,96.00,ada\n\
                                  10245,2026-10-31,east,ermine mug,10,140.00,sol\n\
                                  10247,2026-10-02,east,whisker pen,10,62.50,ada\n\
                                  10248,2026-10-10,east,stoat tee,9,216.00,lin\n\
                                  10249,2026-10-19,north,ermine mug,9,126.00,rue\n\
                                  10250,2026-10-04,east,stoat tee,11,264.00,kai\n\
                                  10251,2026-10-23,west,den lamp,2,118.00,rue\n\
                                  10252,2026-10-07,south,den lamp,1,59.00,rue\n\
                                  10253,2026-10-25,north,whisker pen,9,56.25,mo\n\
                                  10254,2026-10-12,north,whisker pen,10,62.50,lin\n\
                                  10255,2026-10-03,north,stoat tee,3,72.00,rue\n\
                                  10257,2026-10-04,south,ermine mug,10,140.00,lin\n\
                                  10258,2026-10-30,south,stoat tee,6,144.00,mo\n\
                                  10259,2026-10-25,north,ermine mug,1,14.00,kai\n\
                                  10260,2026-10-20,south,burrow mat,12,462.00,rue\n\
                                  10301,2026-11-01,west,den lamp,2,118.00,sol\n\
                                  10302,2026-11-02,north,ermine mug,6,84.00,ada\n";

    /// The 21 lines of JSON settings the StructDiff board draws on its HEAD
    /// side.
    ///
    /// The board folds lines 6 to 11 into one row of six unchanged keys, so
    /// those six editor keys are fixture values.
    pub const SETTINGS_HEAD: &str = r#"{
  "theme": "ermine_night",
  "editor": {
    "line_numbers": "absolute",
    "tab_width": 4,
    "scrolloff": 3,
    "wrap": false,
    "ruler": 100,
    "cursor_line": true,
    "indent_guides": true,
    "minimap": true
  },
  "panels": [
    { "role": "island", "radius": 6, "shadow": "tucked" },
    { "role": "modal", "radius": 6, "shadow": "drop" }
  ],
  "keys": {
    "space.g": "goto_submode"
  },
  "telemetry": false
}
"#;

    /// The 21 lines of JSON settings the StructDiff board draws on its working
    /// side.
    ///
    /// Against [`SETTINGS_HEAD`] it changes two values, puts a `popout` panel
    /// in place of the `modal` one, adds the `space.J` key, and drops
    /// `telemetry`. The board prints a comma after the `popout` item, the last
    /// of its array, which no JSON reader accepts, so the text has none.
    pub const SETTINGS_WORK: &str = r#"{
  "theme": "ermine_night",
  "editor": {
    "line_numbers": "relative",
    "tab_width": 4,
    "scrolloff": 3,
    "wrap": false,
    "ruler": 100,
    "cursor_line": true,
    "indent_guides": true,
    "minimap": true
  },
  "panels": [
    { "role": "island", "radius": 2, "shadow": "tucked" },
    { "role": "popout", "radius": 1, "shadow": "overhang" }
  ],
  "keys": {
    "space.g": "goto_submode",
    "space.J": "job_submode"
  }
}
"#;

    /// The rows of [`SALES_CSV`] as the DuckDB table `main.sales`, one batch
    /// that makes the table with native column types, fills it, and comments
    /// it, as a database the sales file was imported into holds it.
    pub const SALES_SQL: &str = "CREATE TABLE sales (order_id BIGINT, date DATE, \
                                 region VARCHAR, product VARCHAR, qty INTEGER, \
                                 revenue DECIMAL(10,2), rep VARCHAR); \
                                 INSERT INTO sales VALUES \
                                 (10241, '2026-10-13', 'west', 'stoat tee', 6, 144.00, 'ada'), \
                                 (10242, '2026-10-12', 'west', 'ermine mug', 9, 126.00, 'rue'), \
                                 (10243, '2026-10-03', 'south', 'ermine mug', 4, 56.00, 'mo'), \
                                 (10244, '2026-10-03', 'south', 'stoat tee', 2, 48.00, 'ada'), \
                                 (10245, '2026-10-31', 'east', 'ermine mug', 10, 140.00, 'sol'), \
                                 (10246, '2026-10-31', 'west', 'den lamp', 11, 649.00, 'rue'), \
                                 (10247, '2026-10-02', 'east', 'whisker pen', 10, 62.50, 'ada'), \
                                 (10248, '2026-10-10', 'south', 'stoat tee', 9, 216.00, 'lin'), \
                                 (10249, '2026-10-19', 'north', 'ermine mug', 9, 126.00, 'rue'), \
                                 (10250, '2026-10-04', 'east', 'stoat tee', 11, 264.00, 'kai'); \
                                 COMMENT ON TABLE sales IS 'imported from sales.csv';";

    /// The three orders the StructTable board draws, as the DuckDB table
    /// `main.orders`, one batch that makes the table with a STRUCT, a list of
    /// STRUCTs, a list, and a JSON column, then fills it in the board's order.
    ///
    /// The board shows a `since` for Kai alone, so the other two years are
    /// fixture values.
    pub const ORDERS_SQL: &str = r#"CREATE TABLE orders (order_id BIGINT,
    customer STRUCT("name" VARCHAR, tier VARCHAR, since VARCHAR),
    items STRUCT(sku VARCHAR, qty INTEGER)[], tags VARCHAR[], meta JSON,
    total DECIMAL(10,2));
INSERT INTO orders VALUES
    (10245, {'name': 'Rue', 'tier': 'gold', 'since': '2021'},
     [{'sku': 'lamp', 'qty': 2}], ['gift', 'vip'],
     '{"source":"web","coupon":null}', 118.00),
    (10243, {'name': 'Kai', 'tier': 'gold', 'since': '2019'},
     [{'sku': 'mat', 'qty': 1}, {'sku': 'pen', 'qty': 4}, {'sku': 'mug', 'qty': 1}],
     ['gift'], '{"source":"web","note":"wrap it"}', 77.50),
    (10241, {'name': 'Ada', 'tier': 'gold', 'since': '2023'},
     [{'sku': 'mug', 'qty': 2}, {'sku': 'tee', 'qty': 1}], ['gift', 'eu'],
     '{"source":"web","coupon":"ERM10"}', 52.00);"#;

    /// The columns of [`ORDERS_SQL`]'s table and their types as DuckDB spells
    /// them, as a relation's listing and a run's columns carry them.
    pub const ORDERS_TYPES: [(&str, &str); 6] = [
        ("order_id", "BIGINT"),
        (
            "customer",
            "STRUCT(\"name\" VARCHAR, tier VARCHAR, since VARCHAR)",
        ),
        ("items", "STRUCT(sku VARCHAR, qty INTEGER)[]"),
        ("tags", "VARCHAR[]"),
        ("meta", "JSON"),
        ("total", "DECIMAL(10,2)"),
    ];

    /// Three orders as the StructRaw board draws them, an array of JSON
    /// records with nested records, lists, a missing key, and a null.
    pub const ORDERS_JSON: &str = r#"[
  {"order_id": 10241, "status": "paid", "customer": {"name": "Ada", "tier": "gold"},
   "items": [{"sku": "mug", "qty": 2}, {"sku": "tee", "qty": 1}], "coupon": "ERM10", "total": 52.00},
  {"order_id": 10242, "status": "refunded", "customer": {"name": "Lin", "tier": "silver"},
   "items": [{"sku": "lamp", "qty": 2}], "total": "59.00"},
  {"order_id": 10243, "status": "paid", "customer": {"name": "Kai", "tier": "gold"},
   "items": [{"sku": "mat", "qty": 1}, {"sku": "pen", "qty": 4}, {"sku": "mug", "qty": 1}],
   "coupon": null, "total": 77.50}
]"#;

    /// Three orders with one item a line, as the JsonQueryAt board draws them,
    /// two gold orders and one silver order.
    pub const ITEMS_JSON: &str = r#"[
  { "order_id": 10241, "customer": { "tier": "gold" },
    "items": [
      { "sku": "mug", "qty": 2, "price": 14.0 },
      { "sku": "lamp", "qty": 1, "price": 40.0 }
    ] },
  { "order_id": 10242, "customer": { "tier": "gold" },
    "items": [
      { "sku": "lamp", "qty": 1, "price": 40.0 }
    ] },
  { "order_id": 10243, "customer": { "tier": "silver" },
    "items": [
      { "sku": "mat", "qty": 1, "price": 9.5 },
      { "sku": "lamp", "qty": 1, "price": 40.0 }
    ] }
]"#;

    /// The StructFormats board's `theme.ron`, a struct whose map holds two
    /// structs, with a unit variant, a tuple variant, an option, a tuple, and
    /// a float among its values.
    pub const FORMATS_RON: &str = r##"Theme(
    name: "ermine_night",
    panels: {
        Island: Panel(radius: 2, shadow: Tucked),
        Overlay: Panel(radius: 2, shadow: Drop(14, 32))
    },
    accent: Some("#7fb0ff"),
    gutter: (3, 3),
    dim: 0.36
)
"##;

    /// The StructFormats board's `ci.yaml`, a stream of two documents. The
    /// first merges its defaults into a job that overrides one of them, and
    /// a comment ends the line of a value.
    pub const FORMATS_YAML: &str = "\
defaults: &defaults
  runs-on: nixos
  timeout: 30
jobs:
  test:
    <<: *defaults
    timeout: 45
    run: cargo test --workspace  # all crates
  lint:
    run: cargo clippy --workspace
---
notify:
  channel: ci
";

    /// A catalog that answers its document to a query with no `from`, as a
    /// table over its own file does.
    pub struct Own(pub Arc<Doc>);

    impl Catalog for Own {
        fn implied(&self) -> Option<Arc<dyn Relation>> {
            Some(Arc::new(DocRelation(Arc::clone(&self.0))))
        }

        fn resolve(
            &self,
            _: SourceName<'_>,
            _: &[SourceOption],
        ) -> Result<Arc<dyn Relation>, SourceError> {
            Err(SourceError::Unknown)
        }
    }

    /// The rows that a run of `query` over `doc` keeps, and what its end
    /// counts.
    ///
    /// Each row carries the values that made the filters true, as the rows of a
    /// JSON, NDJSON, RON, or YAML file's table do.
    pub fn ran(doc: &Arc<Doc>, query: &str) -> (Vec<Row>, Summary) {
        let plan =
            plan::plan(&parser::parse(query).node, &Own(Arc::clone(doc))).expect("the query plans");
        let options = RunOptions {
            matches: true,
            ..RunOptions::default()
        };
        let mut kept = Vec::new();
        for event in run::run(&plan, options) {
            match event {
                Event::Rows(rows) => kept.extend(rows),
                Event::Done(summary) => return (kept, summary),
                _ => {},
            }
        }
        panic!("{query:?} ends without Done");
    }

    /// A table over the JSON file `name` with the chips of `query`, in no pane and
    /// with no run.
    pub fn over(name: &str, query: &str) -> TableState {
        let source = TableSource::File {
            buffer: BufferId::new(1),
            format: SourceFormat::Json,
        };
        let mut table = TableState::new(
            source,
            name.to_string(),
            None,
            EditorId::default(),
            BufferId::new(2),
        );
        table.chips = chip::chips(query, &parser::parse(query).node, Layout::Text);
        table
    }

    /// `count` events of an NDJSON log, one a line of 31 bytes, whose `n` counts up
    /// from 10,000.
    ///
    /// The `level` is `error` for the first of each 512 events and `debug` for the
    /// rest, so a filter on it keeps few rows of a long scan.
    pub fn events_ndjson(count: usize) -> String {
        let line = |i: usize| {
            let level = if i.is_multiple_of(512) {
                "error"
            } else {
                "debug"
            };
            format!("{{\"n\": {}, \"level\": \"{level}\"}}\n", 10_000 + i)
        };
        (0..count).map(line).collect()
    }

    /// A database whose catalog lists two schemas, as the TableDb board's
    /// does.
    ///
    /// The schema `main` holds [`SALES_SQL`]'s table, six reps, and a view of
    /// each rep's revenue, and the schema `staging` holds two returns.
    pub fn catalog_sql() -> String {
        format!(
            "{SALES_SQL} \
             CREATE TABLE reps (id VARCHAR, name VARCHAR, team VARCHAR); \
             INSERT INTO reps VALUES ('ada', 'Ada', 'north'), ('rue', 'Rue', 'west'), \
             ('mo', 'Mo', 'south'), ('sol', 'Sol', 'west'), \
             ('lin', 'Lin', 'north'), ('kai', 'Kai', 'south'); \
             CREATE VIEW rev_by_rep AS \
             SELECT rep, sum(revenue) AS revenue FROM sales GROUP BY rep; \
             CREATE SCHEMA staging; \
             CREATE TABLE staging.returns_raw (order_id BIGINT, reason VARCHAR); \
             INSERT INTO staging.returns_raw VALUES (10241, 'size'), (10246, 'broken');"
        )
    }
}
