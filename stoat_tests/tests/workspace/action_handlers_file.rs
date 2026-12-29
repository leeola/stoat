use crate::table;
use futures::{FutureExt, channel::oneshot};
use lsp_types::{
    OneOf, SaveOptions, ServerCapabilities, TextDocumentSyncCapability, TextDocumentSyncKind,
    TextDocumentSyncOptions, TextDocumentSyncSaveOptions,
};
use std::{
    mem,
    path::{Path, PathBuf},
};
use stoat::{
    EventLoop, Stoat,
    action_handlers::dispatch,
    app::UpdateEffect,
    buffer::BufferId,
    buffer_registry::ReadOnly,
    host::{FakeFsOp, FsHost},
    lsp::sync,
    pane::{DockPanel, DockSide, DockVisibility, FocusTarget, PaneId, View},
    test_fixture::table::ORDERS_JSON,
    test_harness,
    test_harness::{TestHarness, editor},
    window::{MAIN_WINDOW, MAIN_WINDOW_NAME},
    workspace::WorkspaceId,
};
use stoat_action::{
    ForceSaveBuffer, ForceWriteQuit, GotoLastAccessed, NewWorkspace, OpenFile, SaveBuffer,
    SplitRight, WriteQuit,
};
use stoatty_protocol::command;

/// Open `name` (seeded with `seed`) under `root`, dirty the buffer with a
/// leading insert, and return its absolute path. The open records the disk
/// mtime baseline the save guard checks against.
fn open_edited(h: &mut TestHarness, root: &Path, name: &str, seed: &[u8]) -> PathBuf {
    let path = root.join(name);
    h.fake_fs().insert_file(&path, seed);
    h.stoat.active_workspace_mut().git_root = root.to_path_buf();
    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();
    // A `.gz` name reads on the pool, and the run loop is what installs it.
    stoat::buffer_lifecycle::install_pending_opens(&mut h.stoat);
    edit_focused(h, "edited ");
    path
}

/// Insert `text` at the start of the focused buffer.
fn edit_focused(h: &mut TestHarness, text: &str) {
    let buffer_id = stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;
    let buffer = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer");
    buffer.write().expect("poisoned").edit(0..0, text);
}

#[test]
fn open_config_seeds_a_layering_stub_when_missing() {
    let mut h = TestHarness::with_size(80, 10);
    let path = PathBuf::from("/cfg/config.stcfg");

    stoat::action_handlers::file::open_config_at(&mut h.stoat, &path, stoat::app::USER_CONFIG_SEED);

    let mut bytes = Vec::new();
    h.fake_fs()
        .read(&path, &mut bytes)
        .expect("the missing config was seeded");
    assert_eq!(bytes, stoat::app::USER_CONFIG_SEED.as_bytes());

    let buffer_id = stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;
    assert_eq!(h.buffer_text(buffer_id), stoat::app::USER_CONFIG_SEED);
}

#[test]
fn open_config_opens_an_existing_config_unmodified() {
    let mut h = TestHarness::with_size(80, 10);
    let path = PathBuf::from("/cfg/config.stcfg");
    let custom = "format_on_save = true;\n";
    h.fake_fs().insert_file(&path, custom.as_bytes());

    stoat::action_handlers::file::open_config_at(&mut h.stoat, &path, stoat::app::USER_CONFIG_SEED);

    let mut bytes = Vec::new();
    h.fake_fs()
        .read(&path, &mut bytes)
        .expect("config readable");
    assert_eq!(
        bytes,
        custom.as_bytes(),
        "an existing config is opened without being overwritten"
    );

    let buffer_id = stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;
    assert_eq!(h.buffer_text(buffer_id), custom);
}

#[test]
fn open_config_seeds_a_stoatty_layering_stub_when_missing() {
    let mut h = TestHarness::with_size(80, 10);
    let path = PathBuf::from("/cfg/stoatty/config.toml");

    stoat::action_handlers::file::open_config_at(
        &mut h.stoat,
        &path,
        stoat::app::STOATTY_CONFIG_SEED,
    );

    let mut bytes = Vec::new();
    h.fake_fs()
        .read(&path, &mut bytes)
        .expect("the missing stoatty config was seeded");
    assert_eq!(bytes, stoat::app::STOATTY_CONFIG_SEED.as_bytes());

    let buffer_id = stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;
    assert_eq!(h.buffer_text(buffer_id), stoat::app::STOATTY_CONFIG_SEED);
}

#[test]
fn open_config_opens_an_existing_stoatty_config_unmodified() {
    let mut h = TestHarness::with_size(80, 10);
    let path = PathBuf::from("/cfg/stoatty/config.toml");
    let custom = "font_size = 22\n";
    h.fake_fs().insert_file(&path, custom.as_bytes());

    stoat::action_handlers::file::open_config_at(
        &mut h.stoat,
        &path,
        stoat::app::STOATTY_CONFIG_SEED,
    );

    let mut bytes = Vec::new();
    h.fake_fs()
        .read(&path, &mut bytes)
        .expect("config readable");
    assert_eq!(
        bytes,
        custom.as_bytes(),
        "an existing stoatty config is opened without being overwritten"
    );
}

#[test]
fn open_config_rejects_an_unknown_target() {
    let mut h = TestHarness::with_size(80, 10);
    let before = h.fake_fs().ops().len();

    stoat::action_handlers::file::open_config(&mut h.stoat, Some("emacs"));

    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("open-config: expected stoat or stoatty"),
    );
    assert_eq!(
        h.fake_fs().ops().len(),
        before,
        "an unknown target touches the filesystem not at all"
    );
}

/// A config naming a theme, setting format_on_save, and binding a key that
/// the default keymap leaves free in normal mode.
const RELOADED_CONFIG: &str = "theme swapped { ui.text.fg = \"#abcdef\"; }\n\
     on init { theme = swapped; format_on_save = false; }\n\
     on key { mode == normal { F2 -> SaveBuffer(); } }\n";

fn binds_f2(stoat: &Stoat) -> bool {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let state = stoat::keymap_state::StoatKeymapState::from_stoat(stoat);
    stoat
        .keymap
        .lookup(&state, &KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE))
        .is_some()
}

#[test]
fn config_save_swaps_the_keymap_settings_and_theme() {
    let mut h = TestHarness::default();
    let config = PathBuf::from("/cfg/config.stcfg");
    assert!(!binds_f2(&h.stoat), "F2 is free in the default keymap");

    stoat::action_handlers::file::maybe_apply_config_save(
        &mut h.stoat,
        &config,
        RELOADED_CONFIG,
        Some(config.as_path()),
        None,
    );

    assert_eq!(
        h.stoat.settings.format_on_save,
        Some(false),
        "settings swap"
    );
    assert_eq!(h.stoat.theme.name, "swapped", "theme swaps");
    assert!(binds_f2(&h.stoat), "the new binding resolves");
    assert_eq!(h.stoat.pending_message.as_deref(), Some("config reloaded"));
}

/// The terminal fills what no cell covers with its default colors, so a saved
/// config hands it those of its theme as `:theme` does.
#[test]
fn config_save_hands_the_terminal_the_default_colors_of_its_theme() {
    let mut h = TestHarness::default();
    let config = Path::new("/cfg/config.stcfg");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    stoat::action_handlers::file::maybe_apply_config_save(
        &mut h.stoat,
        config,
        RELOADED_CONFIG,
        Some(config),
        None,
    );

    let sent: Vec<Vec<u8>> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    assert_eq!(sent, [b"\x1b]10;#abcdef\x1b\\"]);
}

#[test]
fn config_save_with_a_syntax_error_keeps_the_running_config() {
    let mut h = TestHarness::default();
    let config = PathBuf::from("/cfg/config.stcfg");
    let theme_before = h.stoat.theme.name.clone();

    stoat::action_handlers::file::maybe_apply_config_save(
        &mut h.stoat,
        &config,
        "on init { format_on_save = ",
        Some(config.as_path()),
        None,
    );

    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("config parse failed; keeping the current config")
    );
    assert_eq!(h.stoat.theme.name, theme_before, "the theme is untouched");
    assert!(!binds_f2(&h.stoat), "no keymap was swapped in");
}

#[test]
fn config_save_does_not_reload_when_auto_reload_is_off() {
    let mut h = TestHarness::default();
    let config = PathBuf::from("/cfg/config.stcfg");
    h.stoat.settings.config_auto_reload = Some(false);
    let before = h.stoat.settings.format_on_save;

    stoat::action_handlers::file::maybe_apply_config_save(
        &mut h.stoat,
        &config,
        RELOADED_CONFIG,
        Some(config.as_path()),
        None,
    );

    assert_eq!(
        h.stoat.settings.format_on_save, before,
        "settings untouched"
    );
    assert!(!binds_f2(&h.stoat), "keymap untouched");
    assert_eq!(h.stoat.pending_message, None);
}

#[test]
fn saving_a_file_other_than_the_config_does_not_reload() {
    let mut h = TestHarness::default();
    let config = PathBuf::from("/cfg/config.stcfg");
    let before = h.stoat.settings.format_on_save;

    stoat::action_handlers::file::maybe_apply_config_save(
        &mut h.stoat,
        &PathBuf::from("/src/main.rs"),
        RELOADED_CONFIG,
        Some(config.as_path()),
        None,
    );

    assert_eq!(
        h.stoat.settings.format_on_save, before,
        "settings untouched"
    );
    assert!(!binds_f2(&h.stoat), "keymap untouched");
    assert_eq!(h.stoat.pending_message, None);
}

/// Save `path` through the config hook with an APC channel installed, and
/// return every command the emit put on the wire.
fn config_save_commands(
    h: &mut TestHarness,
    path: &Path,
    stoatty_config: &Path,
) -> Vec<command::Command> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    stoat::action_handlers::file::maybe_apply_config_save(
        &mut h.stoat,
        path,
        "",
        None,
        Some(stoatty_config),
    );

    let mut bytes = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        bytes.extend_from_slice(&batch);
    }
    command::decode_stream(&bytes)
}

/// Dispatch `action` with an APC channel installed, and return every
/// command the handler put on the wire.
fn commands_from(h: &mut TestHarness, action: &dyn stoat_action::Action) -> Vec<command::Command> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    dispatch(&mut h.stoat, action);

    let mut bytes = Vec::new();
    while let Ok(batch) = rx.try_recv() {
        bytes.extend_from_slice(&batch);
    }
    command::decode_stream(&bytes)
}

#[test]
fn font_size_actions_step_the_terminal_under_stoatty() {
    use stoatty_protocol::command::Command;

    let mut h = TestHarness::default();

    assert_eq!(
        commands_from(&mut h, &stoat_action::FontSizeInc),
        vec![Command::FontStep { delta: 1 }],
        "inc asks for one size larger"
    );
    assert_eq!(
        commands_from(&mut h, &stoat_action::FontSizeDec),
        vec![Command::FontStep { delta: -1 }],
        "and dec for one smaller"
    );
    assert_eq!(
        h.stoat.pending_message, None,
        "a terminal that can act on it needs no explanation"
    );
}

/// A foreign terminal swallows the frame, so the command has to say why
/// nothing happened rather than appear to work.
#[test]
fn font_size_actions_report_the_requirement_outside_stoatty() {
    let mut h = TestHarness::default();
    h.stoat.stoatty = false;

    assert_eq!(
        commands_from(&mut h, &stoat_action::FontSizeInc),
        Vec::new(),
        "nothing goes on the wire"
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("font size needs stoatty")
    );
}

#[test]
fn saving_the_stoatty_config_emits_a_reload() {
    let mut h = TestHarness::default();
    let stoatty_config = PathBuf::from("/cfg/stoatty/config.toml");

    let commands = config_save_commands(&mut h, &stoatty_config, &stoatty_config);

    assert_eq!(
        commands,
        vec![command::Command::ConfigReload],
        "exactly one reload reaches the terminal"
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("stoatty config reloaded")
    );
}

#[test]
fn saving_the_stoatty_config_emits_nothing_when_auto_reload_is_off() {
    let mut h = TestHarness::default();
    let stoatty_config = PathBuf::from("/cfg/stoatty/config.toml");
    h.stoat.settings.config_auto_reload = Some(false);

    let commands = config_save_commands(&mut h, &stoatty_config, &stoatty_config);

    assert!(commands.is_empty(), "no reload is emitted: {commands:?}");
    assert_eq!(h.stoat.pending_message, None);
}

#[test]
fn saving_another_file_emits_no_stoatty_reload() {
    let mut h = TestHarness::default();
    let stoatty_config = PathBuf::from("/cfg/stoatty/config.toml");

    let commands = config_save_commands(&mut h, &PathBuf::from("/src/main.rs"), &stoatty_config);

    assert!(commands.is_empty(), "no reload is emitted: {commands:?}");
    assert_eq!(h.stoat.pending_message, None);
}

#[test]
fn save_buffer_writes_rope_to_path() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/save-test");
    h.fake_fs().insert_file(root.join("a.txt"), b"original\n");
    h.stoat.active_workspace_mut().git_root = root.clone();
    let path = root.join("a.txt");
    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();

    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("editor");
    let buffer_id = editor.buffer_id;
    let buffer = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer");
    {
        let mut guard = buffer.write().expect("poisoned");
        guard.edit(0..0, "edited ");
    }
    assert!(editor::focused_dirty(&h.stoat));

    assert_eq!(dispatch(&mut h.stoat, &SaveBuffer), UpdateEffect::Redraw);

    let writes: Vec<_> = h
        .fake_fs()
        .ops()
        .into_iter()
        .filter(|op| matches!(op, FakeFsOp::WriteAtomic { .. }))
        .collect();
    assert_eq!(
        writes,
        [FakeFsOp::WriteAtomic {
            path: path.clone(),
            len: b"edited original\n".len(),
        }],
        "save must go through the atomic write path exactly once",
    );

    let mut written = Vec::new();
    h.fake_fs()
        .read(&path, &mut written)
        .expect("file readable");
    assert_eq!(written, b"edited original\n");
}

fn enable_format_on_save(h: &mut TestHarness) {
    h.stoat.settings.format_on_save = Some(true);
    advertise_formatting(h);
}

fn advertise_formatting(h: &TestHarness) {
    h.fake_lsp().set_capabilities(ServerCapabilities {
        document_formatting_provider: Some(OneOf::Left(true)),
        ..Default::default()
    });
}

fn open_rs(h: &mut TestHarness, root: &Path, name: &str, content: &[u8]) -> PathBuf {
    let path = root.join(name);
    h.fake_fs().insert_file(&path, content);
    h.stoat.active_workspace_mut().git_root = root.to_path_buf();
    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();
    path
}

fn whole_file_edit(new_text: &str) -> lsp_types::TextEdit {
    use lsp_types::{Position, Range, TextEdit};
    TextEdit {
        range: Range::new(Position::new(0, 0), Position::new(1, 0)),
        new_text: new_text.to_string(),
    }
}

fn on_disk(h: &TestHarness, path: &Path) -> Vec<u8> {
    let mut buf = Vec::new();
    h.fake_fs().read(path, &mut buf).expect("file readable");
    buf
}

/// The text of every content change the fake server received, in order.
fn observed_texts(h: &TestHarness) -> Vec<String> {
    h.fake_lsp()
        .observed_changes()
        .into_iter()
        .flat_map(|change| change.content_changes)
        .map(|content| content.text)
        .collect()
}

#[test]
fn format_on_save_formats_then_writes() {
    let mut h = TestHarness::default();
    enable_format_on_save(&mut h);
    let root = PathBuf::from("/fos-format");
    let path = open_rs(&mut h, &root, "a.rs", b"fn  main (){}\n");
    h.fake_lsp().set_formatting(
        path.to_str().unwrap(),
        vec![whole_file_edit("fn main() {}\n")],
    );

    dispatch(&mut h.stoat, &SaveBuffer);
    h.settle();

    assert_eq!(on_disk(&h, &path), b"fn main() {}\n");
}

#[test]
fn a_format_on_save_answer_wakes_the_run_loop() {
    let mut h = TestHarness::default();
    enable_format_on_save(&mut h);
    let root = PathBuf::from("/fos-wake");
    let path = open_rs(&mut h, &root, "a.rs", b"fn  main (){}\n");
    h.fake_lsp().set_formatting(
        path.to_str().unwrap(),
        vec![whole_file_edit("fn main() {}\n")],
    );
    // The open leaves a permit. This drain clears it, so the format
    // answer's wake is the only one to observe.
    let redraw = h.stoat.redraw_notify.clone();
    let _ = redraw.notified().now_or_never();

    // `settle` drives the pump, and the write that the pump arms notifies on
    // its own. Only the scheduler runs here, so the format task is the one
    // source of a wake.
    dispatch(&mut h.stoat, &SaveBuffer);
    h.run_until_parked();

    let notified = redraw.notified();
    tokio::pin!(notified);
    assert!(
        notified.enable(),
        "the format answer wakes the loop, so the pump applies it without a key",
    );
}

/// A format answer that lands after a pump polled its request asks for the
/// pass that writes the buffer.
///
/// A request's own task asks for a pass before it stores its answer, and
/// that ask sometimes goes to the pump that finds the request still
/// running. The request here asks for nothing itself, so only the pump's
/// poll asks again.
#[test]
fn a_format_answer_polled_before_it_lands_asks_for_the_pass_that_writes() {
    let mut h = TestHarness::default();
    let path = open_rs(&mut h, &PathBuf::from("/fos-late"), "a.rs", b"fn a() {}\n");
    let buffer_id = h.stoat.focused_editor_ids().expect("editor").1;
    let workspace = h.stoat.active_workspace;
    let outcome = stoat::buffer_registry::FormatOnSaveOutcome {
        workspace,
        buffer_id,
        uri: stoat::lsp::util::path_to_uri(&path).expect("a file uri"),
        path,
        edits: None,
        version: stoat::action_handlers::file::buffer_version(&h.stoat, buffer_id)
            .expect("the open buffer"),
        encoding: stoat::host::OffsetEncoding::Utf16,
        force: false,
    };
    let (tx, rx) = oneshot::channel();
    let task = h
        .stoat
        .executor
        .spawn(async move { rx.await.expect("the test answers") });
    h.stoat
        .pending_format_on_save
        .push(stoat::buffer_registry::PendingFormatOnSave {
            workspace,
            buffer_id,
            task,
        });
    assert!(
        !stoat::action_handlers::file::pump_format_on_save(&mut h.stoat),
        "the pump finds the request still running",
    );

    assert!(tx.send(outcome).is_ok(), "the request awaits its answer");
    let asked = h.wakes_when_parked(h.stoat.redraw_notify.clone());
    assert_eq!(
        (
            asked,
            stoat::action_handlers::file::pump_format_on_save(&mut h.stoat)
        ),
        (true, true),
        "the landed answer asks for a pass, and that pass's pump writes the buffer",
    );
}

#[test]
fn format_on_save_timeout_writes_original() {
    use std::time::Duration;
    let mut h = TestHarness::default();
    enable_format_on_save(&mut h);
    let root = PathBuf::from("/fos-timeout");
    let path = open_rs(&mut h, &root, "a.rs", b"fn  main (){}\n");
    h.fake_lsp().set_formatting(
        path.to_str().unwrap(),
        vec![whole_file_edit("fn main() {}\n")],
    );
    h.fake_lsp()
        .set_request_delay("textDocument/formatting", Duration::from_millis(600));

    dispatch(&mut h.stoat, &SaveBuffer);
    // The 500ms budget elapses before the delayed format returns.
    h.advance_clock(Duration::from_millis(500));
    h.settle();

    assert_eq!(on_disk(&h, &path), b"fn  main (){}\n");
}

#[test]
fn format_on_save_discards_edits_computed_before_a_keystroke() {
    // The editor stays interactive while the request runs, so a keystroke
    // inside the budget moves every offset the parked edits name.
    use std::time::Duration;
    let mut h = TestHarness::default();
    enable_format_on_save(&mut h);
    let root = PathBuf::from("/fos-stale");
    let path = open_rs(&mut h, &root, "a.rs", b"fn  main (){}\n");
    h.fake_lsp().set_formatting(
        path.to_str().unwrap(),
        vec![whole_file_edit("fn main() {}\n")],
    );
    h.fake_lsp()
        .set_request_delay("textDocument/formatting", Duration::from_millis(100));

    dispatch(&mut h.stoat, &SaveBuffer);
    h.edit_focused(0..0, "// typed\n");
    h.advance_clock(Duration::from_millis(200));

    let buffer_id = stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;
    assert_eq!(
        h.buffer_text(buffer_id),
        "// typed\nfn  main (){}\n",
        "the stale format must not rewrite what the user typed",
    );
    assert_eq!(
        on_disk(&h, &path),
        b"// typed\nfn  main (){}\n",
        "the write must land the buffer as it stands",
    );
}

#[test]
fn format_on_save_flushes_the_pending_did_change_first() {
    // Without the flush the edit sits in the 50ms debounce and the server
    // formats the text it was told about last, which is one edit behind.
    use lsp_types::TextDocumentSyncKind;
    let mut h = TestHarness::default();
    enable_format_on_save(&mut h);
    h.fake_lsp()
        .set_text_document_sync(TextDocumentSyncKind::FULL);
    let root = PathBuf::from("/fos-flush");
    let path = open_rs(&mut h, &root, "a.rs", b"fn  main (){}\n");
    h.edit_focused(0..0, "// typed\n");
    sync::notify_buffer_changes_pending(&mut h.stoat);

    dispatch(&mut h.stoat, &SaveBuffer);
    h.settle();

    assert_eq!(
        observed_texts(&h),
        ["// typed\nfn  main (){}\n"],
        "the save must deliver the edit before it asks the server to format",
    );
    assert_eq!(on_disk(&h, &path), b"// typed\nfn  main (){}\n");
}

#[test]
fn format_on_save_sends_the_formatted_text_to_the_server() {
    let mut h = TestHarness::default();
    enable_format_on_save(&mut h);
    h.fake_lsp()
        .set_text_document_sync(TextDocumentSyncKind::FULL);
    let root = PathBuf::from("/fos-sync");
    let path = open_rs(&mut h, &root, "a.rs", b"fn  main (){}\n");
    h.fake_lsp().set_formatting(
        path.to_str().unwrap(),
        vec![whole_file_edit("fn main() {}\n")],
    );

    dispatch(&mut h.stoat, &SaveBuffer);
    h.settle();
    h.advance_clock(sync::LSP_DID_CHANGE_DEBOUNCE);

    assert_eq!(
        observed_texts(&h),
        ["fn main() {}\n"],
        "the server hears the formatted text with no input event",
    );
}

#[test]
fn format_on_save_disabled_writes_unformatted() {
    let mut h = TestHarness::default();
    h.stoat.settings.format_on_save = Some(false);
    advertise_formatting(&h);
    let root = PathBuf::from("/fos-disabled");
    let path = open_rs(&mut h, &root, "a.rs", b"fn  main (){}\n");
    h.fake_lsp().set_formatting(
        path.to_str().unwrap(),
        vec![whole_file_edit("fn main() {}\n")],
    );

    dispatch(&mut h.stoat, &SaveBuffer);
    h.settle();

    assert_eq!(on_disk(&h, &path), b"fn  main (){}\n");
    assert!(h.stoat.pending_format_on_save.is_empty());
}

#[test]
fn an_unset_format_on_save_formats() {
    let mut h = TestHarness::default();
    h.stoat.settings.format_on_save = None;
    advertise_formatting(&h);
    let root = PathBuf::from("/fos-unset");
    let path = open_rs(&mut h, &root, "a.rs", b"fn  main (){}\n");
    h.fake_lsp().set_formatting(
        path.to_str().unwrap(),
        vec![whole_file_edit("fn main() {}\n")],
    );

    dispatch(&mut h.stoat, &SaveBuffer);
    h.settle();

    assert_eq!(on_disk(&h, &path), b"fn main() {}\n");
}

#[test]
fn save_buffer_failed_write_keeps_file_and_dirty() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/save-fail");
    h.fake_fs().insert_file(root.join("a.txt"), b"original\n");
    h.stoat.active_workspace_mut().git_root = root.clone();
    let path = root.join("a.txt");
    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();

    let buffer_id = stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;
    let buffer = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer");
    {
        let mut guard = buffer.write().expect("poisoned");
        guard.edit(0..0, "edited ");
    }
    assert!(editor::focused_dirty(&h.stoat));

    h.fake_fs()
        .fail_writes_to(&path, std::io::ErrorKind::PermissionDenied);
    assert_eq!(dispatch(&mut h.stoat, &SaveBuffer), UpdateEffect::Redraw);
    h.settle();

    let mut written = Vec::new();
    h.fake_fs()
        .read(&path, &mut written)
        .expect("file readable");
    assert_eq!(
        written, b"original\n",
        "failed save leaves disk bytes intact"
    );
    assert!(
        editor::focused_dirty(&h.stoat),
        "failed save keeps buffer dirty"
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("save failed: /save-fail/a.txt: injected write failure"),
        "failed save surfaces an error message",
    );
}

#[test]
fn snapshot_save_failure_shows_status_message() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/save-fail");
    h.fake_fs().insert_file(root.join("a.txt"), b"original\n");
    h.stoat.active_workspace_mut().git_root = root.clone();
    let path = root.join("a.txt");
    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();

    let buffer_id = stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;
    let buffer = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer");
    {
        let mut guard = buffer.write().expect("poisoned");
        guard.edit(0..0, "edited ");
    }

    h.fake_fs()
        .fail_writes_to(&path, std::io::ErrorKind::PermissionDenied);
    dispatch(&mut h.stoat, &SaveBuffer);
    h.assert_snapshot("save_failure_shows_status_message");
}

#[test]
fn snapshot_clean_frame_has_no_status_message() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/save-clean");
    h.fake_fs().insert_file(root.join("a.txt"), b"original\n");
    h.stoat.active_workspace_mut().git_root = root.clone();
    dispatch(
        &mut h.stoat,
        &OpenFile {
            path: root.join("a.txt"),
        },
    );
    h.settle();
    h.assert_snapshot("clean_frame_has_no_status_message");
}

#[test]
fn save_buffer_refuses_when_disk_changed() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/save-guard");
    let path = open_edited(&mut h, &root, "a.txt", b"original\n");
    h.fake_fs().insert_file(&path, b"external\n");

    assert_eq!(dispatch(&mut h.stoat, &SaveBuffer), UpdateEffect::Redraw);
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("file changed on disk; use :w! to overwrite"),
    );
    assert!(
        editor::focused_dirty(&h.stoat),
        "refused save keeps buffer dirty"
    );
    let mut written = Vec::new();
    h.fake_fs().read(&path, &mut written).expect("readable");
    assert_eq!(written, b"external\n", "refused save leaves disk untouched");
}

/// The focused buffer's id.
fn focused_id(h: &mut TestHarness) -> BufferId {
    stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id
}

/// A compressed buffer's text is not its file's, so a save refuses, the
/// gzip bytes stay, and the buffer stays dirty.
#[test]
fn save_refuses_a_compressed_buffer_and_leaves_the_file() {
    let mut h = TestHarness::default();
    let bytes = test_harness::gzip(b"original\n");
    let path = open_edited(&mut h, Path::new("/save-gz"), "notes.txt.gz", &bytes);

    dispatch(&mut h.stoat, &SaveBuffer);
    h.settle();

    assert_eq!(
        (
            on_disk(&h, &path),
            editor::focused_dirty(&h.stoat),
            h.stoat.pending_message.as_deref()
        ),
        (
            bytes,
            true,
            Some("notes.txt.gz is read only: decompressed from gzip in memory")
        )
    );
}

/// The result of a query is no file's text, so each save command writes nothing
/// there and says what the text is. The commands that also quit stay.
#[test]
fn a_save_of_a_result_says_it_is_a_query_result() {
    let (mut h, ..) = table::reshaped_over(ORDERS_JSON, "group {status} (take 1)");
    h.type_keys("Tab");
    let said = ["w", "w!", "wq", "wq!"].map(|command| {
        table::run_command(&mut h, command);
        h.stoat.pending_message.take()
    });

    let mut written = h.fake_fs().ops();
    written.retain(|op| matches!(op, FakeFsOp::Write { .. } | FakeFsOp::WriteAtomic { .. }));
    let refusal = Some("result.json is read only: a query's result".to_string());
    assert_eq!(
        (said, written, h.stoat.quit_requested),
        ([(); 4].map(|()| refusal.clone()), vec![], false),
    );
}

/// The text that a query's `into` would write is no file's text, so a save there
/// writes nothing. It says what the text is, under the extension of its format.
#[test]
fn a_save_of_an_into_preview_says_it_is_a_preview() {
    let extensions = ["json", "ndjson", "csv"];
    let said = extensions.map(|extension| {
        let query = format!("select {{order_id}}\ninto \"ids.{extension}\"");
        let (mut h, ..) = table::reshaped_at_root(&query);
        h.type_keys("Tab");
        table::run_command(&mut h, "w");

        let mut written = h.fake_fs().ops();
        written.retain(|op| matches!(op, FakeFsOp::Write { .. } | FakeFsOp::WriteAtomic { .. }));
        (h.stoat.pending_message.take(), written)
    });

    let refusal = |extension| format!("output.{extension} is read only: the preview of an into");
    assert_eq!(
        said,
        extensions.map(|extension| (Some(refusal(extension)), vec![])),
    );
}

/// The force overrides the disk guard alone, so `:w!` still refuses a file
/// the process lacks write access to.
#[test]
fn force_save_refuses_a_read_only_file() {
    let mut h = TestHarness::default();
    let path = open_edited(&mut h, Path::new("/save-ro"), "a.txt", b"original\n");
    h.fake_fs().set_read_only(&path, true);

    dispatch(&mut h.stoat, &ForceSaveBuffer);
    h.settle();

    assert_eq!(
        (on_disk(&h, &path), h.stoat.pending_message.as_deref()),
        (b"original\n".to_vec(), Some("Path is read only"))
    );
}

/// Each save probes the file again, so a file opened read-only saves once
/// it becomes writable, and its tag lifts.
#[test]
fn a_save_lands_once_the_file_becomes_writable() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/save-chmod");
    let path = root.join("a.txt");
    h.fake_fs().insert_file(&path, b"original\n");
    h.fake_fs().set_read_only(&path, true);
    h.stoat.active_workspace_mut().git_root = root;
    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();
    edit_focused(&mut h, "edited ");
    let id = focused_id(&mut h);

    dispatch(&mut h.stoat, &SaveBuffer);
    let refused = (
        h.stoat.pending_message.clone(),
        h.stoat.active_workspace().buffers.read_only(id),
    );
    h.fake_fs().set_read_only(&path, false);
    dispatch(&mut h.stoat, &SaveBuffer);
    h.settle();

    assert_eq!(
        (
            refused,
            on_disk(&h, &path),
            h.stoat.active_workspace().buffers.read_only(id)
        ),
        (
            (
                Some("Path is read only".to_string()),
                Some(ReadOnly::Permission)
            ),
            b"edited original\n".to_vec(),
            None
        )
    );
}

/// A file made read-only since the open gains its tag at the save, which
/// refuses.
#[test]
fn a_save_tags_a_file_that_became_read_only() {
    let mut h = TestHarness::default();
    let path = open_edited(&mut h, Path::new("/save-late-ro"), "a.txt", b"original\n");
    let id = focused_id(&mut h);
    let before = h.stoat.active_workspace().buffers.read_only(id);
    h.fake_fs().set_read_only(&path, true);

    dispatch(&mut h.stoat, &SaveBuffer);

    assert_eq!(
        (before, h.stoat.active_workspace().buffers.read_only(id)),
        (None, Some(ReadOnly::Permission))
    );
}

#[test]
fn a_crlf_file_saves_back_as_crlf_unchanged() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/crlf-roundtrip");
    let path = open_rs(&mut h, &root, "a.rs", b"one\r\ntwo\r\n");

    dispatch(&mut h.stoat, &ForceSaveBuffer);
    h.settle();

    assert_eq!(on_disk(&h, &path), b"one\r\ntwo\r\n");
}

/// The write takes the text it was armed with, so a buffer typed into while
/// it flies is dirty against what reached the disk and says so.
#[test]
fn a_save_leaves_a_buffer_typed_into_mid_write_dirty() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/save-raced");
    let path = open_edited(&mut h, &root, "a.txt", b"original\n");

    dispatch(&mut h.stoat, &SaveBuffer);
    let buffer_id = stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;
    h.stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer")
        .write()
        .expect("poisoned")
        .edit(0..0, "later ");
    h.settle();

    assert_eq!(
        on_disk(&h, &path),
        b"edited original\n",
        "the disk holds the text the write was armed with",
    );
    assert!(
        editor::focused_dirty(&h.stoat),
        "and the buffer stays dirty, holding text the disk does not",
    );
}

/// A file long enough to span rope chunks, since the line endings are
/// restored a chunk at a time and a boundary is where that parts from
/// restoring the whole text at once.
#[test]
fn a_multi_chunk_crlf_file_saves_back_as_crlf() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/crlf-chunks");
    let seed: Vec<u8> = (0..400)
        .flat_map(|n| format!("line {n}\r\n").into_bytes())
        .collect();
    let path = open_rs(&mut h, &root, "a.rs", &seed);

    dispatch(&mut h.stoat, &ForceSaveBuffer);
    h.settle();

    assert_eq!(on_disk(&h, &path), seed, "every terminator comes back");
}

/// A carriage return with no newline after it is content, so it survives
/// the open and the save writes it back where it was. Read as a terminator
/// instead, it hands the file back with a line the user never wrote.
#[test]
fn a_lone_carriage_return_saves_back_unchanged() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/lone-cr-roundtrip");
    let path = open_rs(&mut h, &root, "a.rs", b"one\rtwo\n");

    dispatch(&mut h.stoat, &ForceSaveBuffer);
    h.settle();

    assert_eq!(on_disk(&h, &path), b"one\rtwo\n");
}

/// The terminator flattens on open and comes back on save, while the
/// content one either side of it is left alone.
#[test]
fn a_crlf_file_holding_a_lone_carriage_return_round_trips() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/mixed-cr-roundtrip");
    let path = open_rs(&mut h, &root, "a.rs", b"one\rtwo\r\nthree\r\n");

    dispatch(&mut h.stoat, &ForceSaveBuffer);
    h.settle();

    assert_eq!(on_disk(&h, &path), b"one\rtwo\r\nthree\r\n");
}

/// Restore the workspace `h` last saved into a fresh one, the way
/// `--continue` does.
fn restore_session(h: &mut TestHarness) {
    let state_path = PathBuf::from("/state/session.ron");
    h.stoat.workspaces[h.stoat.active_workspace]
        .save_state(&state_path, &*h.stoat.fs_host)
        .expect("save state");

    let target = h.create_workspace();
    h.set_active_workspace(target);
    h.stoat.spawn_workspace_restore(target, state_path);
    h.settle();
    h.stoat.drive_background();
}

/// The buffer normalised the terminators away on open, so nothing but the
/// session record says the file was CRLF. A restore that forgets rewrites
/// every line of the file on the first save.
#[test]
fn a_restored_crlf_file_still_saves_back_as_crlf() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/crlf-restore");
    let path = open_rs(&mut h, &root, "a.rs", b"one\r\ntwo\r\n");

    restore_session(&mut h);

    dispatch(&mut h.stoat, &ForceSaveBuffer);
    h.settle();

    assert_eq!(on_disk(&h, &path), b"one\r\ntwo\r\n");
}

/// The guard compares against the mtime recorded when the file was read, so
/// a restore that forgets it leaves every restored buffer overwriting
/// whatever else touched the file meanwhile.
#[test]
fn a_restored_buffer_still_refuses_a_save_over_a_disk_change() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/mtime-restore");
    let path = open_rs(&mut h, &root, "a.txt", b"original\n");

    restore_session(&mut h);
    h.fake_fs().insert_file(&path, b"external\n");

    dispatch(&mut h.stoat, &SaveBuffer);
    h.settle();

    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("file changed on disk; use :w! to overwrite"),
    );
    assert_eq!(on_disk(&h, &path), b"external\n");
}

#[test]
fn a_crlf_buffer_holds_no_carriage_returns() {
    // The whole point of normalizing on load is that nothing downstream has
    // to know about them. A carriage return left in the buffer is
    // addressable content. The cursor stops on it, and appending at a line
    // end lands between it and the newline.
    let mut h = TestHarness::default();
    let root = PathBuf::from("/crlf-buffer");
    open_rs(&mut h, &root, "a.rs", b"one\r\ntwo\r\n");

    let buffer_id = stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;
    let text = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer")
        .read()
        .expect("poisoned")
        .rope()
        .to_string();
    assert_eq!(text, "one\ntwo\n");
}

#[test]
fn an_edited_crlf_file_saves_uniformly_crlf() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/crlf-edit");
    let path = open_rs(&mut h, &root, "a.rs", b"one\r\ntwo\r\n");

    let buffer_id = stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;
    h.stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer")
        .write()
        .expect("poisoned")
        .edit(0..0, "zero\n");

    dispatch(&mut h.stoat, &ForceSaveBuffer);
    h.settle();

    assert_eq!(on_disk(&h, &path), b"zero\r\none\r\ntwo\r\n");
}

#[test]
fn an_lf_file_is_left_alone() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/lf-untouched");
    let path = open_rs(&mut h, &root, "a.rs", b"one\ntwo\n");

    dispatch(&mut h.stoat, &ForceSaveBuffer);
    h.settle();

    assert_eq!(on_disk(&h, &path), b"one\ntwo\n");
}

#[test]
fn reopening_a_buffer_keeps_the_baseline_it_was_opened_with() {
    // Re-opening a path already in the registry hands back the edited
    // buffer and drops the text just read. Taking the mtime that came with
    // that discarded read would move the baseline onto the external write,
    // and the guard would then be comparing it against itself.
    let mut h = TestHarness::default();
    let root = PathBuf::from("/reopen-guard");
    let path = open_edited(&mut h, &root, "a.txt", b"original\n");
    h.fake_fs().insert_file(&path, b"external\n");

    dispatch(&mut h.stoat, &OpenFile { path: path.clone() });
    h.settle();

    assert_eq!(dispatch(&mut h.stoat, &SaveBuffer), UpdateEffect::Redraw);
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("file changed on disk; use :w! to overwrite"),
    );
    assert_eq!(
        on_disk(&h, &path),
        b"external\n",
        "a save after reopening must still refuse to clobber the disk"
    );
}

#[test]
fn a_format_on_save_write_refuses_a_change_that_landed_while_formatting() {
    // The save-time guard runs before the format request goes out, and the
    // write lands up to the format budget later. A file changing inside
    // that window is invisible to a check that already happened.
    let mut h = TestHarness::default();
    enable_format_on_save(&mut h);
    let root = PathBuf::from("/fos-guard");
    let path = open_rs(&mut h, &root, "a.rs", b"fn  main (){}\n");
    h.fake_lsp().set_formatting(
        path.to_str().unwrap(),
        vec![whole_file_edit("fn main() {}\n")],
    );

    dispatch(&mut h.stoat, &SaveBuffer);
    h.fake_fs().insert_file(&path, b"external\n");
    h.settle();

    assert_eq!(
        on_disk(&h, &path),
        b"external\n",
        "the deferred write must re-check before landing"
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("file changed on disk; use :w! to overwrite"),
    );
}

#[test]
fn a_forced_format_on_save_write_still_overwrites() {
    // Forcing the save has to survive the trip through the format request,
    // or :w! would start refusing whenever format-on-save is enabled.
    let mut h = TestHarness::default();
    enable_format_on_save(&mut h);
    let root = PathBuf::from("/fos-force");
    let path = open_rs(&mut h, &root, "a.rs", b"fn  main (){}\n");
    h.fake_lsp().set_formatting(
        path.to_str().unwrap(),
        vec![whole_file_edit("fn main() {}\n")],
    );

    dispatch(&mut h.stoat, &ForceSaveBuffer);
    h.fake_fs().insert_file(&path, b"external\n");
    h.settle();

    assert_eq!(on_disk(&h, &path), b"fn main() {}\n");
}

#[test]
fn force_save_buffer_overwrites_disk_change() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/force-guard");
    let path = open_edited(&mut h, &root, "a.txt", b"original\n");
    h.fake_fs().insert_file(&path, b"external\n");

    assert_eq!(
        dispatch(&mut h.stoat, &ForceSaveBuffer),
        UpdateEffect::Redraw
    );
    h.settle();
    assert!(!editor::focused_dirty(&h.stoat), "force save clears dirty");
    let mut written = Vec::new();
    h.fake_fs().read(&path, &mut written).expect("readable");
    assert_eq!(
        written, b"edited original\n",
        "force save overwrites the external edit",
    );
}

/// The write streams off the run loop, so the quit waits for it rather than
/// exiting over a file still on its way to disk.
#[test]
fn write_quit_saves_and_quits_the_last_pane() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/wq-save");
    let path = open_edited(&mut h, &root, "a.txt", b"original\n");

    assert_eq!(dispatch(&mut h.stoat, &WriteQuit), UpdateEffect::Redraw);
    assert!(
        !h.stoat.quit_requested,
        "the quit waits for the write it armed"
    );

    h.settle();
    assert!(h.stoat.quit_requested, "and lands once the write does");
    assert_eq!(
        on_disk(&h, &path),
        b"edited original\n",
        "wq wrote the buffer"
    );
    assert!(
        !editor::focused_dirty(&h.stoat),
        "wq cleared the dirty flag"
    );
}

#[test]
fn write_quit_with_a_second_pane_closes_only_its_pane() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/wq-split");
    let path = open_edited(&mut h, &root, "a.txt", b"original\n");
    let first = h.stoat.active_workspace().panes.focus();
    dispatch(&mut h.stoat, &SplitRight);

    dispatch(&mut h.stoat, &WriteQuit);
    h.settle();

    assert_eq!(
        (
            h.stoat.quit_requested,
            h.stoat.active_workspace().panes.split_pane_ids()
        ),
        (false, vec![first]),
        "wq closes the pane it was pressed in and keeps the app",
    );
    assert_eq!(on_disk(&h, &path), b"edited original\n");
}

#[test]
fn a_deferred_write_quit_drops_after_a_workspace_switch() {
    let mut h = TestHarness::default();
    let (workspace, _, buffer_id) = defer_main_write_quit(&mut h);
    let other = h.create_workspace();
    h.set_active_workspace(other);

    stoat::action_handlers::file::finish_deferred_quit(&mut h.stoat, true, workspace, buffer_id);

    assert_eq!(
        (
            h.stoat.quit_requested,
            h.stoat.active_workspace().panes.split_pane_ids().len()
        ),
        (false, 1),
        "the quit names a pane of the workspace it left",
    );
}

/// A `:wq` whose write lands after the focus moved to another window drops,
/// though that window's layout holds a pane under the same id.
#[test]
fn a_deferred_write_quit_drops_after_the_focus_moves_to_another_window() {
    let mut h = TestHarness::with_size(80, 24);
    let w = h.open_window("w2", 40, 10);
    let (workspace, pane, buffer_id) = defer_main_write_quit(&mut h);
    h.stoat.focus_window(w);

    stoat::action_handlers::file::finish_deferred_quit(&mut h.stoat, true, workspace, buffer_id);

    let panes = &h.stoat.active_workspace().panes;
    assert_eq!(
        (
            h.stoat.quit_requested,
            h.stoat.quit_after_save,
            panes.split_pane_ids().len(),
            panes.contains(pane),
        ),
        (false, None, 1, true),
    );
}

/// A `:wq` whose write lands while its window holds the focus closes its
/// pane, with another window open beside it.
#[test]
fn a_deferred_write_quit_closes_its_pane_while_its_window_holds_the_focus() {
    let mut h = TestHarness::with_size(80, 24);
    h.open_window("w2", 40, 10);
    dispatch(&mut h.stoat, &SplitRight);
    let (workspace, _, buffer_id) = defer_main_write_quit(&mut h);

    stoat::action_handlers::file::finish_deferred_quit(&mut h.stoat, true, workspace, buffer_id);

    assert_eq!(
        (
            h.stoat.quit_requested,
            h.stoat.active_workspace().panes.split_pane_ids().len()
        ),
        (false, 1),
    );
}

/// A `:wq` pressed in an Extended Window behind an earlier save closes its
/// pane there once the buffer's latest text is on disk, so the window rides
/// the quit through the second save.
#[test]
fn a_deferred_write_quit_in_an_extended_window_closes_its_pane_there() {
    let mut h = TestHarness::with_size(80, 24);
    let w = h.open_window("w2", 40, 10);
    h.stoat.focus_window(w);
    let path = open_edited(&mut h, Path::new("/wq-window"), "a.txt", b"one\n");
    dispatch(&mut h.stoat, &SplitRight);
    dispatch(&mut h.stoat, &SaveBuffer);
    edit_focused(&mut h, "more ");

    dispatch(&mut h.stoat, &WriteQuit);
    h.settle();

    assert_eq!(
        (
            on_disk(&h, &path),
            h.stoat.quit_requested,
            h.stoat.active_workspace().panes.split_pane_ids().len()
        ),
        (b"more edited one\n".to_vec(), false, 1),
    );
}

/// Defer a `:wq` on the focused pane of the main window, as a write still on
/// its way leaves it. Returns the quit's workspace, pane and buffer.
fn defer_main_write_quit(h: &mut TestHarness) -> (WorkspaceId, PaneId, BufferId) {
    let workspace = h.stoat.active_workspace;
    let pane = h.stoat.active_workspace().panes.focus();
    let buffer_id = h.stoat.focused_editor_ids().expect("editor").1;
    h.stoat.quit_after_save = Some((workspace, MAIN_WINDOW, pane, buffer_id, false));
    (workspace, pane, buffer_id)
}

/// A save of one buffer leaves a save of another alone. A `:wq` pressed
/// while another buffer's write is on its way writes its own buffer, and
/// quits only once that write lands, so a failed write of its own keeps the
/// app though the other write landed first.
#[test]
fn write_quit_behind_another_buffers_write_waits_for_its_own() {
    let press = |fail_own_write: bool| {
        let mut h = TestHarness::default();
        let root = PathBuf::from("/wq-two");
        let a = open_edited(&mut h, &root, "a.txt", b"one\n");
        let b = open_edited(&mut h, &root, "b.txt", b"two\n");
        if fail_own_write {
            h.fake_fs()
                .fail_writes_to(&a, std::io::ErrorKind::PermissionDenied);
        }

        dispatch(&mut h.stoat, &SaveBuffer);
        dispatch(&mut h.stoat, &GotoLastAccessed);
        dispatch(&mut h.stoat, &WriteQuit);
        h.settle();
        (
            [on_disk(&h, &a), on_disk(&h, &b)],
            [dirty_at(&h, &a), dirty_at(&h, &b)],
            h.stoat.quit_requested,
        )
    };

    assert_eq!(
        [press(false), press(true)],
        [
            (
                [b"edited one\n".to_vec(), b"edited two\n".to_vec()],
                [false, false],
                true
            ),
            (
                [b"one\n".to_vec(), b"edited two\n".to_vec()],
                [true, false],
                false
            ),
        ],
    );
}

/// A `:wq` behind a write of the same buffer quits only once the buffer's
/// latest text is on disk. An edit inside the write window saves again
/// before the quit, and a failed second write keeps the app and the edit.
#[test]
fn write_quit_behind_an_earlier_save_writes_the_latest_text() {
    let press = |fail_second_write: bool| {
        let mut h = TestHarness::default();
        let path = open_edited(&mut h, Path::new("/wq-again"), "a.txt", b"one\n");
        dispatch(&mut h.stoat, &SaveBuffer);
        edit_focused(&mut h, "more ");
        if fail_second_write {
            h.fake_fs()
                .fail_writes_to(&path, std::io::ErrorKind::PermissionDenied);
        }

        dispatch(&mut h.stoat, &WriteQuit);
        h.settle();
        (
            on_disk(&h, &path),
            dirty_at(&h, &path),
            h.stoat.quit_requested,
        )
    };

    assert_eq!(
        [press(false), press(true)],
        [
            (b"more edited one\n".to_vec(), false, true),
            (b"edited one\n".to_vec(), true, false),
        ],
    );
}

/// Whether the buffer open at `path` holds edits its file lacks.
fn dirty_at(h: &TestHarness, path: &Path) -> bool {
    let buffers = &h.stoat.active_workspace().buffers;
    let id = buffers.id_for_path(path).expect("buffer open");
    buffers
        .get(id)
        .expect("buffer")
        .read()
        .expect("poisoned")
        .dirty
}

/// A save of one buffer while another formats goes ahead, so both files
/// take their formatted text.
#[test]
fn a_save_while_another_buffer_formats_still_formats_and_writes() {
    let mut h = TestHarness::default();
    enable_format_on_save(&mut h);
    let root = PathBuf::from("/fos-two");
    let a = open_rs(&mut h, &root, "a.rs", b"fn  a (){}\n");
    let b = open_rs(&mut h, &root, "b.rs", b"fn  b (){}\n");
    for (path, formatted) in [(&a, "fn a() {}\n"), (&b, "fn b() {}\n")] {
        h.fake_lsp()
            .set_formatting(path.to_str().unwrap(), vec![whole_file_edit(formatted)]);
    }

    dispatch(&mut h.stoat, &SaveBuffer);
    dispatch(&mut h.stoat, &GotoLastAccessed);
    dispatch(&mut h.stoat, &SaveBuffer);
    h.settle();

    assert_eq!(
        [on_disk(&h, &a), on_disk(&h, &b)],
        [b"fn a() {}\n".to_vec(), b"fn b() {}\n".to_vec()],
    );
}

#[test]
fn a_background_write_lands_in_the_workspace_that_started_it() {
    let mut h = TestHarness::default();
    let first = h.stoat.active_workspace;
    open_edited(&mut h, Path::new("/ws-first"), "a.txt", b"original\n");
    let second = h.create_workspace();
    h.set_active_workspace(second);
    open_edited(&mut h, Path::new("/ws-second"), "b.txt", b"other\n");

    h.set_active_workspace(first);
    dispatch(&mut h.stoat, &SaveBuffer);
    h.set_active_workspace(second);
    h.settle();

    let mut dirty = |workspace| {
        h.set_active_workspace(workspace);
        editor::focused_dirty(&h.stoat)
    };
    assert_eq!(
        [dirty(first), dirty(second)],
        [false, true],
        "the write marks its own buffer clean and leaves the other workspace's",
    );
}

#[test]
fn a_format_on_save_lands_in_the_workspace_that_started_it() {
    let mut h = TestHarness::default();
    enable_format_on_save(&mut h);
    let first = h.stoat.active_workspace;
    let path = open_rs(&mut h, Path::new("/fos-first"), "a.rs", b"fn  main (){}\n");
    h.fake_lsp().set_formatting(
        path.to_str().unwrap(),
        vec![whole_file_edit("fn main() {}\n")],
    );
    let second = h.create_workspace();
    h.set_active_workspace(second);
    let other = open_rs(
        &mut h,
        Path::new("/fos-second"),
        "b.rs",
        b"fn  other (){}\n",
    );

    h.set_active_workspace(first);
    dispatch(&mut h.stoat, &SaveBuffer);
    h.set_active_workspace(second);
    h.settle();

    assert_eq!(
        [on_disk(&h, &path), on_disk(&h, &other)],
        [b"fn main() {}\n".to_vec(), b"fn  other (){}\n".to_vec()],
        "the formatted text lands in its own file and the other file stays",
    );
}

#[test]
fn write_quit_refuses_when_disk_changed() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/wq-guard");
    let path = open_edited(&mut h, &root, "a.txt", b"original\n");
    h.fake_fs().insert_file(&path, b"external\n");

    assert_eq!(dispatch(&mut h.stoat, &WriteQuit), UpdateEffect::Redraw);
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("file changed on disk; use :w! to overwrite"),
    );
    assert_eq!(
        on_disk(&h, &path),
        b"external\n",
        "aborted wq leaves disk untouched"
    );
    assert!(
        editor::focused_dirty(&h.stoat),
        "aborted wq keeps the buffer dirty"
    );
}

#[test]
fn force_write_quit_overwrites_a_disk_change_and_quits() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/wq-force-guard");
    let path = open_edited(&mut h, &root, "a.txt", b"original\n");
    h.fake_fs().insert_file(&path, b"external\n");

    dispatch(&mut h.stoat, &ForceWriteQuit);
    h.settle();

    assert_eq!(
        (on_disk(&h, &path), h.stoat.quit_requested),
        (b"edited original\n".to_vec(), true)
    );
}

/// The last pane writes its own buffer and then stays over another unsaved
/// one, which it brings into view. The forced form exits over it.
#[test]
fn write_quit_on_the_last_pane_stays_over_another_unsaved_buffer() {
    let press = |action: &dyn stoat_action::Action| {
        let mut h = TestHarness::default();
        let root = PathBuf::from("/wq-other");
        open_edited(&mut h, &root, "a.txt", b"one\n");
        let b = open_edited(&mut h, &root, "b.txt", b"two\n");

        dispatch(&mut h.stoat, action);
        h.settle();

        let shown = h.stoat.focused_editor_ids().expect("editor").1;
        let buffers = &h.stoat.active_workspace().buffers;
        (
            on_disk(&h, &b),
            h.stoat.quit_requested,
            h.stoat.pending_message.clone(),
            buffers.path_for(shown).map(Path::to_path_buf),
        )
    };

    let path = |name: &str| Some(Path::new("/wq-other").join(name));
    assert_eq!(
        [press(&WriteQuit), press(&ForceWriteQuit)],
        [
            (
                b"edited two\n".to_vec(),
                false,
                Some("1 unsaved buffer remaining: a.txt".to_string()),
                path("a.txt"),
            ),
            (b"edited two\n".to_vec(), true, None, path("b.txt")),
        ],
    );
}

#[test]
fn write_quit_on_scratch_buffer_reports_nothing_to_write() {
    let mut h = TestHarness::default();

    assert_eq!(dispatch(&mut h.stoat, &WriteQuit), UpdateEffect::Redraw);
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("nothing to write; use :q to quit"),
    );
}

#[test]
fn write_quit_with_format_on_save_defers_the_quit_until_the_write_lands() {
    let mut h = TestHarness::default();
    enable_format_on_save(&mut h);
    let root = PathBuf::from("/wq-fos");
    let path = open_rs(&mut h, &root, "a.rs", b"fn  main (){}\n");
    h.fake_lsp().set_formatting(
        path.to_str().unwrap(),
        vec![whole_file_edit("fn main() {}\n")],
    );

    let pane = h.stoat.active_workspace().panes.focus();
    let buffer_id = h.stoat.focused_editor_ids().expect("editor").1;
    assert_eq!(dispatch(&mut h.stoat, &WriteQuit), UpdateEffect::Redraw);
    assert_eq!(
        h.stoat.quit_after_save,
        Some((
            h.stoat.active_workspace,
            MAIN_WINDOW,
            pane,
            buffer_id,
            false
        )),
        "the quit defers behind the formatted write"
    );
    assert!(!h.stoat.quit_requested);

    h.settle();

    assert_eq!(
        on_disk(&h, &path),
        b"fn main() {}\n",
        "the formatted write landed"
    );
    assert_eq!(
        h.stoat.quit_after_save, None,
        "the deferred quit is consumed"
    );
    assert!(h.stoat.quit_requested, "the landed write requests the quit");
}

/// The force rides the deferred quit, so the formatted write exits over
/// another unsaved buffer.
#[test]
fn force_write_quit_with_format_on_save_exits_over_another_unsaved_buffer() {
    let mut h = TestHarness::default();
    enable_format_on_save(&mut h);
    let root = PathBuf::from("/wq-fos-force");
    let other = open_edited(&mut h, &root, "b.txt", b"two\n");
    let path = open_rs(&mut h, &root, "a.rs", b"fn  main (){}\n");
    h.fake_lsp().set_formatting(
        path.to_str().unwrap(),
        vec![whole_file_edit("fn main() {}\n")],
    );

    let pane = h.stoat.active_workspace().panes.focus();
    let buffer_id = h.stoat.focused_editor_ids().expect("editor").1;
    dispatch(&mut h.stoat, &ForceWriteQuit);
    let deferred = h.stoat.quit_after_save;
    h.settle();

    assert_eq!(
        (
            deferred,
            on_disk(&h, &path),
            dirty_at(&h, &other),
            h.stoat.quit_requested
        ),
        (
            Some((h.stoat.active_workspace, MAIN_WINDOW, pane, buffer_id, true)),
            b"fn main() {}\n".to_vec(),
            true,
            true
        ),
    );
}

#[test]
fn write_quit_deferred_write_failure_aborts_the_quit() {
    let mut h = TestHarness::default();
    enable_format_on_save(&mut h);
    let root = PathBuf::from("/wq-fos-fail");
    let path = open_rs(&mut h, &root, "a.rs", b"fn  main (){}\n");
    h.fake_lsp().set_formatting(
        path.to_str().unwrap(),
        vec![whole_file_edit("fn main() {}\n")],
    );
    h.fake_fs()
        .fail_writes_to(&path, std::io::ErrorKind::PermissionDenied);

    assert_eq!(dispatch(&mut h.stoat, &WriteQuit), UpdateEffect::Redraw);
    assert!(h.stoat.quit_after_save.is_some());

    h.settle();

    assert_eq!(
        h.stoat.quit_after_save, None,
        "the deferred quit is consumed"
    );
    assert!(
        !h.stoat.quit_requested,
        "a failed deferred write aborts the quit"
    );
}

#[test]
fn save_refreshes_disk_mtime_so_next_save_succeeds() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/save-restat");
    let path = open_edited(&mut h, &root, "a.txt", b"original\n");

    assert_eq!(dispatch(&mut h.stoat, &SaveBuffer), UpdateEffect::Redraw);
    h.settle();
    assert!(!editor::focused_dirty(&h.stoat));

    let buffer_id = stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;
    let buffer = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer");
    buffer.write().expect("poisoned").edit(0..0, "more ");

    assert_eq!(dispatch(&mut h.stoat, &SaveBuffer), UpdateEffect::Redraw);
    h.settle();
    assert!(
        !editor::focused_dirty(&h.stoat),
        "second save succeeds because the first refreshed the mtime baseline",
    );
    let mut written = Vec::new();
    h.fake_fs().read(&path, &mut written).expect("readable");
    assert_eq!(written, b"more edited original\n");
}

#[test]
fn save_buffer_clears_dirty_flag() {
    let mut h = TestHarness::default();
    let root = PathBuf::from("/save-dirty");
    h.fake_fs().insert_file(root.join("a.txt"), b"x");
    h.stoat.active_workspace_mut().git_root = root.clone();
    dispatch(
        &mut h.stoat,
        &OpenFile {
            path: root.join("a.txt"),
        },
    );
    h.settle();

    let buffer_id = stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;
    let buffer = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer");
    {
        let mut guard = buffer.write().expect("poisoned");
        guard.edit(1..1, "y");
    }
    assert!(editor::focused_dirty(&h.stoat));

    dispatch(&mut h.stoat, &SaveBuffer);
    h.settle();
    assert!(!editor::focused_dirty(&h.stoat));
}

/// Sync options declaring `save`, the field a server sets to ask for save
/// notifications at all.
fn save_sync(save: Option<TextDocumentSyncSaveOptions>) -> Option<TextDocumentSyncCapability> {
    Some(TextDocumentSyncCapability::Options(
        TextDocumentSyncOptions {
            save,
            ..TextDocumentSyncOptions::default()
        },
    ))
}

/// Save a dirty buffer against a server declaring `sync`, and answer the
/// text of every save notification it received.
fn saves_under_sync(sync: Option<TextDocumentSyncCapability>) -> Vec<Option<String>> {
    let mut h = TestHarness::default();
    h.fake_lsp().set_capabilities(ServerCapabilities {
        text_document_sync: sync,
        ..ServerCapabilities::default()
    });
    open_edited(&mut h, &PathBuf::from("/did-save-gate"), "a.txt", b"note\n");

    dispatch(&mut h.stoat, &SaveBuffer);
    h.settle();

    h.fake_lsp()
        .observed_saves()
        .into_iter()
        .map(|params| params.text)
        .collect()
}

/// A save that lands after the reader left its workspace sends no save
/// notification, since the servers no longer hold that document.
#[test]
fn a_save_landing_after_its_workspace_was_left_sends_no_did_save() {
    let mut h = TestHarness::default();
    h.fake_lsp().set_capabilities(ServerCapabilities {
        text_document_sync: save_sync(Some(TextDocumentSyncSaveOptions::Supported(true))),
        ..ServerCapabilities::default()
    });
    open_edited(&mut h, Path::new("/did-save-left"), "a.txt", b"note\n");

    dispatch(&mut h.stoat, &SaveBuffer);
    dispatch(&mut h.stoat, &NewWorkspace);
    h.settle();

    assert_eq!(h.fake_lsp().observed_saves().len(), 0);
}

/// The saved text is a whole copy of the file per notification, so it goes
/// only to a server that set `include_text`. Every other shape of the
/// capability asks for the notification alone.
#[test]
fn did_save_carries_the_text_only_where_the_server_asked_for_it() {
    let include = |flag| {
        save_sync(Some(TextDocumentSyncSaveOptions::SaveOptions(
            SaveOptions { include_text: flag },
        )))
    };
    assert_eq!(
        saves_under_sync(include(Some(true))),
        [Some("edited note\n".to_string())],
        "include_text true carries the saved text",
    );
    assert_eq!(
        saves_under_sync(include(Some(false))),
        [None],
        "include_text false carries no text",
    );
    assert_eq!(
        saves_under_sync(include(None)),
        [None],
        "an absent include_text carries no text",
    );
    assert_eq!(
        saves_under_sync(save_sync(Some(TextDocumentSyncSaveOptions::Supported(
            true
        )))),
        [None],
        "bare save support carries no text",
    );
    assert_eq!(
        saves_under_sync(Some(TextDocumentSyncCapability::Kind(
            TextDocumentSyncKind::FULL
        ))),
        [None],
        "the bare kind form predates the save field and carries no text",
    );
}

/// A server asks for save notifications by declaring `save`. One that
/// declines, or never mentions saves, is left alone entirely.
#[test]
fn did_save_skips_a_server_that_asked_for_no_save_notification() {
    assert_eq!(
        saves_under_sync(save_sync(Some(TextDocumentSyncSaveOptions::Supported(
            false
        )))),
        [],
        "a declined save reaches the server not at all",
    );
    assert_eq!(
        saves_under_sync(save_sync(None)),
        [],
        "sync options without a save field ask for no notification",
    );
    assert_eq!(
        saves_under_sync(None),
        [],
        "a server declaring no text sync at all asks for no notification",
    );
}

/// A raw path holding a space parses as no URI at all. A notification built
/// that way reaches no server, and the work a save drives never fires.
///
/// The sync capability is armed because a server that declares none is sent
/// no save notification at all, which leaves nothing here to name.
#[test]
fn a_save_names_the_document_by_the_uri_the_open_registered() {
    let mut h = TestHarness::default();
    h.fake_lsp()
        .set_text_document_sync(TextDocumentSyncKind::FULL);
    let root = PathBuf::from("/save uri");
    let path = root.join("my file.txt");
    h.fake_fs().insert_file(&path, b"x");
    h.stoat.active_workspace_mut().git_root = root;
    dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();

    dispatch(&mut h.stoat, &SaveBuffer);
    h.settle();

    let saved: Vec<String> = h
        .fake_lsp()
        .observed_saves()
        .iter()
        .map(|params| params.text_document.uri.as_str().to_string())
        .collect();
    let opened: Vec<String> = h
        .fake_lsp()
        .observed_opens()
        .iter()
        .map(|params| params.text_document.uri.as_str().to_string())
        .collect();
    assert_eq!(opened, ["file:///save%20uri/my%20file.txt"]);
    assert_eq!(saved, opened);
}

/// A focused dock takes the save for the file it shows, and the file of the
/// pane beside it stays unsaved.
#[test]
fn a_save_from_a_dock_writes_its_file() {
    let mut h = TestHarness::default();
    let docked = open_edited(&mut h, Path::new("/dock"), "docked.txt", b"one\n");
    let ws = h.stoat.active_workspace_mut();
    let pane = ws.panes.pane_mut(ws.panes.focus());
    let view = mem::replace(&mut pane.view, View::Label("pane".into()));
    let dock = ws.docks.insert(DockPanel {
        view,
        side: DockSide::Left,
        visibility: DockVisibility::Open { width: 20 },
        default_width: 20,
        window: MAIN_WINDOW_NAME.to_owned(),
        area: Default::default(),
    });
    let beside = open_edited(&mut h, Path::new("/dock"), "beside.txt", b"two\n");
    h.stoat.active_workspace_mut().focus = FocusTarget::Dock(dock);
    dispatch(&mut h.stoat, &SaveBuffer);
    h.settle();

    assert_eq!(
        [docked, beside].map(|path| on_disk(&h, &path)),
        [b"edited one\n".to_vec(), b"two\n".to_vec()],
    );
}

#[test]
fn save_buffer_on_scratch_buffer_is_noop() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("scratch text");
    assert!(editor::focused_dirty(&h.stoat));
    assert_eq!(dispatch(&mut h.stoat, &SaveBuffer), UpdateEffect::None);
    assert!(
        editor::focused_dirty(&h.stoat),
        "scratch buffer dirty flag preserved when no path",
    );
}
