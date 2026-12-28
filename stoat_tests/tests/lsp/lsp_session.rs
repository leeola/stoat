use lsp_types::{
    CodeActionProviderCapability, CompletionOptions, DiagnosticSeverity,
    FoldingRangeProviderCapability, HoverProviderCapability, NumberOrString, OneOf, RenameOptions,
    SemanticTokensFullOptions, SemanticTokensOptions, SemanticTokensServerCapabilities,
    ServerCapabilities, SignatureHelpOptions, TextDocumentSyncKind,
    request::{
        CodeActionRequest, Completion, DocumentHighlightRequest, DocumentSymbolRequest,
        FoldingRangeRequest, HoverRequest, InlayHintRequest, PrepareRenameRequest, References,
        Request, SemanticTokensFullRequest, SignatureHelpRequest,
    },
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use stoat::{
    action_handlers,
    app::{PendingSpawn, SpawnScope},
    completion::{
        CompletionPopup, CompletionSource, request::COMPLETION_DEBOUNCE, snippet::ActiveSnippet,
    },
    lsp::{requests::CodeActionPicker, signature_help::SignatureHelpPopup},
    symbol_finder::SymbolPicker,
    test_fixture::{
        install_two_servers, open_buffer, open_kit_with_server, open_stcfg_with_server, seed,
    },
    test_harness::TestHarness,
    workspace::WorkspaceId,
};
use stoat_action::{
    Action, CodeAction, Format, FormatSelections, GotoDeclaration, GotoDefinition,
    GotoImplementation, GotoTypeDefinition, Hover, OpenFile, OpenSymbolPicker,
    OpenWorkspaceSymbolPicker, ReflowComment, RenameSymbol, ToggleInlayHints,
};

#[test]
fn did_open_dispatched_on_first_open() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);
    action_handlers::dispatch(
        &mut h.stoat,
        &OpenFile {
            path: root.join("a.rs"),
        },
    );
    h.settle();
    let opens = h.fake_lsp().observed_opens();
    assert_eq!(opens.len(), 1, "expected exactly one did_open");
    assert!(opens[0].text_document.uri.as_str().ends_with("/a.rs"));
    assert_eq!(opens[0].text_document.text, "fn a() {}\n");
    assert_eq!(opens[0].text_document.language_id, "rust");
}

/// The delivered-text snapshot and the payload the server received have to
/// be the same text. The incremental `did_change` path computes its
/// positions against the snapshot while the server holds the payload, so
/// any drift between them puts every later edit at the wrong offset.
///
/// Both now come off the buffer's own rope, one as a clone and one as a
/// string built in the dispatch task, which is what keeps them equal
/// without materializing the buffer twice on the open path.
#[test]
fn did_open_records_the_text_it_delivered() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);
    action_handlers::dispatch(
        &mut h.stoat,
        &OpenFile {
            path: root.join("a.rs"),
        },
    );
    h.settle();

    let opens = h.fake_lsp().observed_opens();
    let [open] = &opens[..] else {
        panic!("one open, got {}", opens.len());
    };
    let buffer_id = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(&root.join("a.rs"))
        .expect("the opened buffer");

    let delivered = h
        .stoat
        .lsp_last_delivered_text
        .lock()
        .expect("lsp text mutex")
        .get(&buffer_id)
        .map(|rope| rope.to_string());
    assert_eq!(
        delivered.as_deref(),
        Some(open.text_document.text.as_str()),
        "the snapshot the next did_change diffs against is what the server got",
    );
    assert_eq!(
        delivered.as_deref(),
        Some("fn a() {}\n"),
        "and both are the buffer's text rather than something rebuilt",
    );
}

#[test]
fn did_open_not_redispatched_on_reopen() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);
    for _ in 0..3 {
        action_handlers::dispatch(
            &mut h.stoat,
            &OpenFile {
                path: root.join("a.rs"),
            },
        );
        h.settle();
    }
    let opens = h.fake_lsp().observed_opens();
    assert_eq!(
        opens.len(),
        1,
        "did_open should fire exactly once per buffer lifetime"
    );
}

#[test]
fn auto_spawn_skipped_when_a_real_host_is_installed() {
    let mut h = TestHarness::with_size(80, 24);
    h.stoat.set_lsp_auto_spawn(true);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);
    open_buffer(&mut h, root.join("a.rs"));
    assert!(
        !h.stoat.lsp_registry.spawn_attempted_any(),
        "FakeLsp is a non-noop host, so opening a rust buffer attempts no spawn",
    );
}

#[test]
fn a_buffer_with_no_language_still_spawns_the_globals() {
    let mut h = TestHarness::with_size(80, 24);
    h.allow_host_swap();
    h.stoat.set_lsp_host(Arc::new(stoat::host::NoopLsp));
    h.stoat.set_lsp_auto_spawn(true);
    // In-process, so the spawn this drives opens no process.
    h.stoat.settings.lsp_globals = Some(vec!["stcfg-ls".to_string()]);
    let root = seed(&mut h, &[("notes.txt", "hello\n")]);

    open_buffer(&mut h, root.join("notes.txt"));

    assert!(
        h.stoat.lsp_registry.spawn_attempted("stcfg-ls"),
        "a buffer with no language of its own still calls for the globals",
    );
}

/// A harness whose settings start a server for the Rust files with a program
/// that does not exist.
fn harness_with_a_failing_server() -> TestHarness {
    let mut h = TestHarness::with_size(80, 24);
    h.allow_host_swap();
    h.stoat.set_lsp_host(Arc::new(stoat::host::NoopLsp));
    let settings = &mut h.stoat.settings;
    settings
        .lsp_server_lists
        .insert("rust".to_string(), vec!["extra-linter".to_string()]);
    settings.lsp_commands.insert(
        "extra-linter".to_string(),
        vec!["/no/such/program".to_string(), "--stdio".to_string()],
    );
    h
}

/// The message of a failed start opens with the program that was tried, so the
/// test needs no server to run.
#[test]
fn a_server_with_a_command_starts_that_program() {
    let mut h = harness_with_a_failing_server();
    h.stoat.set_lsp_auto_spawn(true);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);

    open_buffer(&mut h, root.join("a.rs"));

    let reported = h.stoat.pending_message.as_deref().expect("a failed start");
    assert_eq!(
        reported.split(": ").take(2).collect::<Vec<_>>(),
        ["lsp", "/no/such/program"]
    );
}

/// A reader who waits for the server presses no key. A server that is up is
/// handed over the way a failed one is, so the test needs no server to run.
#[test]
fn the_end_of_a_start_wakes_the_run_loop() {
    let mut h = harness_with_a_failing_server();
    h.stoat.settings.lsp_globals = Some(Vec::new());
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);
    open_buffer(&mut h, root.join("a.rs"));

    h.stoat.set_lsp_auto_spawn(true);
    stoat::lsp::drain::reopen_buffers(&mut h.stoat, None);

    assert!(
        h.wakes_when_parked(h.stoat.redraw_notify.clone()),
        "a start that ends should ask for the pass that installs it"
    );
}

/// The reason that a hover over `file` reports, a failed start by the program
/// that was tried alone.
///
/// The starts that opening the file calls for end first where `settles` holds,
/// and still go on otherwise.
fn hover_reason(h: &mut TestHarness, file: &str, settles: bool) -> String {
    let path = h.stoat.active_workspace().git_root.join(file);
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    if settles {
        h.settle();
    }

    h.stoat.pending_message = None;
    action_handlers::dispatch(&mut h.stoat, &Hover);

    let message = h.stoat.pending_message.take().expect("a report");
    message.split(": ").nth(1).expect("a reason").to_string()
}

/// `emoji-ls` serves every buffer and is up in all three cases. The Rust server
/// has failed before the Kit file opens, which says nothing about the Kit
/// server.
#[test]
fn an_action_says_why_no_server_of_its_language_runs() {
    let mut h = harness_with_a_failing_server();
    h.stoat.set_lsp_auto_spawn(true);
    seed(
        &mut h,
        &[("a.txt", "a\n"), ("a.rs", "a\n"), ("a.kit", "from a\n")],
    );

    let reasons = [("a.txt", true), ("a.rs", true), ("a.kit", false)]
        .map(|(file, settles)| hover_reason(&mut h, file, settles));
    assert_eq!(
        reasons,
        [
            "no language server running",
            "/no/such/program",
            "server still starting",
        ]
    );
}

/// The second server of the JSON file waits for the environment. The first one,
/// which serves the Rust file too, has failed before. The Kit server runs inside
/// the editor and waits for nothing.
#[test]
fn an_action_reports_a_wait_for_the_environment_over_that_file_alone() {
    let mut h = harness_with_a_failing_server();
    h.stoat.set_lsp_auto_spawn(true);
    h.stoat.settings.lsp_server_lists.insert(
        "json".to_string(),
        vec!["extra-linter".to_string(), "other-linter".to_string()],
    );
    seed(
        &mut h,
        &[("a.rs", "a\n"), ("a.json", "{}\n"), ("a.kit", "from a\n")],
    );
    hover_reason(&mut h, "a.rs", true);
    h.stoat.active_workspace_mut().env.state = stoat::project_env::EnvLoadState::Loading;

    let reasons = [("a.json", true), ("a.rs", true), ("a.kit", false)]
        .map(|(file, settles)| hover_reason(&mut h, file, settles));
    assert_eq!(
        reasons,
        [
            "server start waiting on the project environment",
            "/no/such/program",
            "server still starting",
        ]
    );
}

/// `extra-linter` fails to start, and the other two run inside the editor.
/// `stcfg-ls` is kept to diagnostics, and `emoji-ls` gets the hover that it
/// cannot answer.
///
/// A text file has no server of its own, so the global ones are the only ones
/// that could answer.
#[test]
fn an_action_reports_the_server_that_could_still_have_answered() {
    let names = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
    let reason = |file: &str, rust: &[&str], globals: &[&str]| {
        let mut h = harness_with_a_failing_server();
        h.stoat.set_lsp_auto_spawn(true);
        let settings = &mut h.stoat.settings;
        settings
            .lsp_server_lists
            .insert("rust".to_string(), names(rust));
        settings.lsp_globals = Some(names(globals));
        settings.lsp_only.extend([
            ("stcfg-ls".to_string(), names(&["diagnostics"])),
            ("emoji-ls".to_string(), names(&["hover"])),
        ]);
        seed(&mut h, &[(file, "a\n")]);
        hover_reason(&mut h, file, true)
    };

    assert_eq!(
        [
            reason("a.rs", &["stcfg-ls", "extra-linter"], &[]),
            reason("a.rs", &["emoji-ls", "extra-linter"], &[]),
            reason("a.txt", &[], &["emoji-ls", "extra-linter"]),
            reason("a.rs", &["stcfg-ls"], &["extra-linter"]),
            reason("a.rs", &["stcfg-ls"], &[]),
            reason("a.rs", &["emoji-ls"], &["extra-linter"]),
            reason("a.txt", &[], &["emoji-ls"]),
            reason("a.txt", &[], &["stcfg-ls"]),
        ],
        [
            "/no/such/program",
            "/no/such/program",
            "/no/such/program",
            "/no/such/program",
            "server does not support hover",
            "server does not support hover",
            "server does not support hover",
            "no language server running",
        ]
    );
}

/// Both servers of the Rust files start, and only the failure has landed.
#[test]
fn an_action_reports_a_start_that_goes_on_before_one_that_failed() {
    let mut h = harness_with_a_failing_server();
    h.stoat.set_lsp_auto_spawn(true);
    h.stoat.settings.lsp_server_lists.insert(
        "rust".to_string(),
        vec!["extra-linter".to_string(), "kit-ls".to_string()],
    );
    let root = seed(&mut h, &[("a.rs", "a\n")]);
    let path = root.join("a.rs");
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path });
    h.stoat
        .pending_lsp_host
        .lock()
        .expect("pending lsp host mutex")
        .push(PendingSpawn {
            server: "extra-linter".to_string(),
            scope: SpawnScope::Language("rust".to_string()),
            result: Err("/no/such/program: gone".to_string()),
        });
    stoat::lsp::drain::install_pending_lsp_host(&mut h.stoat);

    assert_eq!(hover_reason(&mut h, "a.rs", false), "server still starting");
}

/// The one server of the file fails to start, and the settings give it nothing
/// but the feature that the action asks for.
///
/// Over a changes view the symbol list goes to every file of the stack.
#[test]
fn each_action_reports_the_server_of_its_own_feature() {
    let actions: [(&dyn Action, &str); 13] = [
        (&Hover, "hover"),
        (&GotoDefinition, "goto-definition"),
        (&GotoDeclaration, "goto-declaration"),
        (&GotoTypeDefinition, "goto-type-definition"),
        (&GotoImplementation, "goto-implementation"),
        (&CodeAction, "code-action"),
        (&RenameSymbol, "rename-symbol"),
        (&OpenSymbolPicker, "document-symbols"),
        (&OpenWorkspaceSymbolPicker, "workspace-symbols"),
        (&ToggleInlayHints, "inlay-hints"),
        (&Format, "format"),
        (&FormatSelections, "format"),
        (&ReflowComment, "format"),
    ];
    let report = |h: &mut TestHarness, action: &dyn Action, feature: &str| {
        h.stoat
            .settings
            .lsp_only
            .insert("extra-linter".to_string(), vec![feature.to_string()]);
        h.stoat.pending_message = None;
        action_handlers::dispatch(&mut h.stoat, action);

        let message = h.stoat.pending_message.take().unwrap_or_default();
        let program = message.split(": ").nth(1).unwrap_or_default().to_string();
        (action.kind(), program)
    };

    let mut h = harness_with_a_failing_server();
    h.stoat.set_lsp_auto_spawn(true);
    h.stage_review_scenario("/repo", &[("a.rs", "// a\n", "// b\n")]);
    open_buffer(&mut h, PathBuf::from("/repo/a.rs"));
    h.snapshot();
    let over_the_file = actions.map(|(action, feature)| report(&mut h, action, feature));

    h.cover_with_diff_changes(false);
    h.settle();
    let over_the_changes = report(&mut h, &OpenSymbolPicker, "document-symbols");

    let failed = |kind| (kind, "/no/such/program".to_string());
    assert_eq!(
        (over_the_file, over_the_changes),
        (
            actions.map(|(action, _)| failed(action.kind())),
            failed(OpenSymbolPicker.kind()),
        )
    );
}

#[test]
fn a_global_server_reopens_every_language_it_now_serves() {
    let mut h = TestHarness::with_size(80, 24);
    h.allow_host_swap();
    h.stoat.set_lsp_host(Arc::new(stoat::host::NoopLsp));
    h.stoat.settings.lsp_globals = Some(vec!["emoji-ls".to_string()]);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n"), ("b.json", "{}\n")]);
    open_buffer(&mut h, root.join("a.rs"));
    open_buffer(&mut h, root.join("b.json"));

    let global = Arc::new(stoat::host::FakeLsp::new());
    h.stoat
        .pending_lsp_host
        .lock()
        .expect("pending lsp host mutex")
        .push(PendingSpawn {
            server: "emoji-ls".to_string(),
            scope: SpawnScope::Global,
            result: Ok(global.clone()),
        });

    stoat::lsp::drain::install_pending_lsp_host(&mut h.stoat);
    h.settle();

    let mut opened: Vec<String> = global
        .observed_opens()
        .iter()
        .map(|open| open.text_document.uri.as_str().to_string())
        .collect();
    opened.sort();
    assert_eq!(opened.len(), 2, "opened: {opened:?}");
    assert!(opened[0].ends_with("/a.rs"));
    assert!(opened[1].ends_with("/b.json"));
}

#[test]
fn lsp_spawn_defers_while_env_loading() {
    let mut h = TestHarness::with_size(80, 24);
    h.allow_host_swap();
    h.stoat.set_lsp_host(Arc::new(stoat::host::NoopLsp));
    h.stoat.set_lsp_auto_spawn(true);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);
    h.stoat.active_workspace_mut().env.state = stoat::project_env::EnvLoadState::Loading;

    open_buffer(&mut h, root.join("a.rs"));

    // Names the server rather than asking whether any spawn happened. The
    // in-process global has no environment to wait for and starts regardless.
    assert!(
        !h.stoat.lsp_registry.spawn_attempted("rust-analyzer"),
        "the subprocess spawn is deferred, not attempted, while the env loads",
    );
    let buffer_id = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(&root.join("a.rs"));
    assert!(buffer_id.is_some());
    assert_eq!(h.stoat.lsp_spawn_deferred, buffer_id);
}

/// A file given on the command line opens before any frame has started the
/// env load. The open starts it, so the subprocess server waits for the
/// environment instead of spawning without it.
///
/// No settle follows the open. A settle lets the load land, and the landing
/// re-fires the deferred spawn.
#[test]
fn lsp_spawn_starts_the_env_load_and_waits_for_it() {
    let mut h = TestHarness::with_size(80, 24);
    h.allow_host_swap();
    h.stoat.set_lsp_host(Arc::new(stoat::host::NoopLsp));
    h.stoat.set_lsp_auto_spawn(true);
    h.stoat.set_env_auto_load(true);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);

    action_handlers::dispatch(
        &mut h.stoat,
        &OpenFile {
            path: root.join("a.rs"),
        },
    );

    let buffer_id = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(&root.join("a.rs"))
        .expect("the opened buffer");
    assert_eq!(
        (
            h.stoat.lsp_registry.spawn_attempted("rust-analyzer"),
            h.stoat.lsp_spawn_deferred,
            h.stoat.active_workspace().env.state,
        ),
        (
            false,
            Some(buffer_id),
            stoat::project_env::EnvLoadState::Loading,
        ),
    );
}

#[test]
fn env_install_consumes_lsp_deferral() {
    let mut h = TestHarness::with_size(80, 24);
    h.allow_host_swap();
    h.stoat.set_lsp_host(Arc::new(stoat::host::NoopLsp));
    h.stoat.set_lsp_auto_spawn(true);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);
    let ws_id = h.stoat.active_workspace;
    h.stoat.active_workspace_mut().env.state = stoat::project_env::EnvLoadState::Loading;
    open_buffer(&mut h, root.join("a.rs"));
    assert!(h.stoat.lsp_spawn_deferred.is_some());

    // Install a real host so the re-fired spawn is gated at the noop check,
    // keeping the test free of a real language-server process, then land
    // the env.
    h.stoat.set_lsp_host(Arc::new(stoat::host::FakeLsp::new()));
    h.stoat.pending_env.lock().expect("pending env mutex").push(
        stoat::project_env::PendingEnvLoad {
            workspace: ws_id,
            root,
            manual: false,
            outcome: Ok(Vec::new()),
        },
    );
    stoat::project_env::install_pending(&mut h.stoat);

    assert_eq!(
        h.stoat.lsp_spawn_deferred, None,
        "install consumes the deferral"
    );
    assert_eq!(
        h.stoat.active_workspace().env.state,
        stoat::project_env::EnvLoadState::Loaded,
    );
}

#[test]
fn stcfg_buffer_completes_settings_via_in_process_server() {
    use stoat::completion::{CompletionSource, request::COMPLETION_DEBOUNCE};

    let mut h = TestHarness::with_size(80, 24);
    h.allow_host_swap();
    open_stcfg_with_server(&mut h);

    h.type_text("on init { form");

    // did_change (50ms) syncs the buffer to the server before the completion
    // request (150ms) reads it.
    h.advance_clock(stoat::lsp::sync::LSP_DID_CHANGE_DEBOUNCE);
    h.advance_clock(COMPLETION_DEBOUNCE);

    let popup = h
        .stoat
        .pending_completion
        .clone()
        .expect("completion popup armed");
    let format_item = popup
        .items
        .iter()
        .find(|item| item.label == "format_on_save")
        .expect("in-process stcfg server offers format_on_save");
    assert_eq!(format_item.source, CompletionSource::Lsp);
}

#[test]
fn any_buffer_completes_emoji_shortcodes_and_accepting_leaves_the_glyph() {
    use stoat::completion::{CompletionSource, request::COMPLETION_DEBOUNCE};

    let mut h = TestHarness::with_size(80, 24);
    h.allow_host_swap();
    // Markdown has no server of its own, so only the global one answers.
    h.stoat.lsp_registry = stoat::lsp::registry::LspRegistry::new();
    h.stoat.set_lsp_auto_spawn(true);
    let root = seed(&mut h, &[("notes.md", "")]);
    open_buffer(&mut h, root.join("notes.md"));

    h.type_keys("i");
    h.type_text("hi :smil");
    // did_change syncs the buffer to the server before the completion
    // request reads it.
    h.advance_clock(stoat::lsp::sync::LSP_DID_CHANGE_DEBOUNCE);
    h.advance_clock(COMPLETION_DEBOUNCE);

    let popup = h
        .stoat
        .pending_completion
        .clone()
        .expect("completion popup armed");
    // The display row rather than the position in the arrival order, since
    // the selection names a row the popup shows.
    let smile = popup
        .rows()
        .position(|item| item.label == ":smile:")
        .expect("the shortcode server offers :smile:");
    assert_eq!(
        popup.row(smile).expect("the row just found").source,
        CompletionSource::Lsp
    );

    h.stoat
        .pending_completion
        .as_mut()
        .expect("popup")
        .selected_idx = Some(smile);
    action_handlers::dispatch(&mut h.stoat, &stoat_action::AcceptCompletion);

    let buffer_id = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(&root.join("notes.md"))
        .expect("the buffer is open");
    let text = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer")
        .read()
        .expect("buffer lock")
        .rope()
        .to_string();
    assert_eq!(
        text, "hi \u{1f604}",
        "accepting leaves the emoji, not the shortcode",
    );
}

#[test]
fn stcfg_buffer_reports_syntax_error_diagnostics() {
    use lsp_types::DiagnosticSeverity;

    let mut h = TestHarness::with_size(80, 24);
    h.allow_host_swap();
    let path = open_stcfg_with_server(&mut h);

    h.type_text("on init { format_on_save = ");

    // did_change (50ms) syncs before the pull-diagnostics request (300ms).
    h.advance_clock(stoat::lsp::sync::LSP_DID_CHANGE_DEBOUNCE);
    h.advance_clock(Duration::from_millis(300));

    let diagnostics: Vec<_> = h
        .stoat
        .diagnostics
        .iter()
        .find(|(diag_path, _)| *diag_path == path)
        .map(|(_, diags)| diags.to_vec())
        .expect("diagnostics recorded for config.stcfg");
    assert!(
        diagnostics
            .iter()
            .any(|diag| diag.severity == Some(DiagnosticSeverity::ERROR)),
        "expected a syntax-error diagnostic, got {diagnostics:?}",
    );
}

#[test]
fn the_format_action_formats_a_kit_buffer() {
    let mut h = TestHarness::with_size(80, 24);
    h.allow_host_swap();
    let path = open_kit_with_server(&mut h);

    h.type_text("filter  a==1");
    h.type_keys("escape");
    action_handlers::dispatch(&mut h.stoat, &Format);
    h.settle();

    assert_eq!(h.buffer_text_at(&path), "filter a == 1");
}

#[test]
fn a_kit_buffer_reports_an_unknown_function() {
    let mut h = TestHarness::with_size(80, 24);
    h.allow_host_swap();
    let path = open_kit_with_server(&mut h);

    h.type_text("filter frob x");

    // did_change (50ms) syncs before the pull-diagnostics request (300ms).
    h.advance_clock(stoat::lsp::sync::LSP_DID_CHANGE_DEBOUNCE);
    h.advance_clock(Duration::from_millis(300));

    let reported: Vec<_> = h
        .stoat
        .diagnostics
        .iter()
        .find(|(diag_path, _)| *diag_path == path)
        .map(|(_, diags)| {
            diags
                .iter()
                .map(|diag| (diag.severity, diag.code.clone()))
                .collect()
        })
        .expect("diagnostics recorded for query.kit");
    assert_eq!(
        reported,
        [(
            Some(DiagnosticSeverity::ERROR),
            Some(NumberOrString::String("E-name".to_string()))
        )],
    );
}

#[test]
fn a_kit_buffer_completes_a_step_keyword() {
    let mut h = TestHarness::with_size(80, 24);
    h.allow_host_swap();
    open_kit_with_server(&mut h);

    h.type_text("fil");

    // did_change (50ms) syncs the buffer to the server before the completion
    // request (150ms) reads it.
    h.advance_clock(stoat::lsp::sync::LSP_DID_CHANGE_DEBOUNCE);
    h.advance_clock(COMPLETION_DEBOUNCE);

    let popup = h
        .stoat
        .pending_completion
        .clone()
        .expect("completion popup armed");
    let offered: Vec<_> = popup
        .items
        .iter()
        .map(|item| (item.label.as_str(), item.source))
        .collect();
    assert_eq!(offered, [("filter", CompletionSource::Lsp)]);
}

/// Typing on past a dotted function's dot narrows the popup to the functions
/// whose whole names match, since the editor reads `text.lo` as one prefix.
#[test]
fn a_kit_buffer_completes_a_dotted_function_past_its_dot() {
    let mut h = TestHarness::with_size(80, 24);
    h.allow_host_swap();
    open_kit_with_server(&mut h);

    h.type_text("filter text.");
    h.advance_clock(stoat::lsp::sync::LSP_DID_CHANGE_DEBOUNCE);
    h.advance_clock(COMPLETION_DEBOUNCE);
    h.type_text("lo");

    let popup = h
        .stoat
        .pending_completion
        .clone()
        .expect("completion popup armed");
    let shown: Vec<&str> = popup.rows().map(|item| item.label.as_str()).collect();
    assert_eq!(shown, ["text.lower"]);
}

#[test]
fn each_language_routes_did_open_to_its_own_server() {
    let mut h = TestHarness::with_size(80, 24);
    let rust_server = Arc::new(stoat::host::FakeLsp::new());
    let json_server = Arc::new(stoat::host::FakeLsp::new());
    h.stoat
        .lsp_registry
        .insert("rust-analyzer".into(), rust_server.clone());
    h.stoat
        .lsp_registry
        .set_language("rust".into(), "rust-analyzer".into());
    h.stoat
        .lsp_registry
        .insert("json-ls".into(), json_server.clone());
    h.stoat
        .lsp_registry
        .set_language("json".into(), "json-ls".into());

    let root = seed(&mut h, &[("a.rs", "fn a() {}\n"), ("b.json", "{}\n")]);
    open_buffer(&mut h, root.join("a.rs"));
    open_buffer(&mut h, root.join("b.json"));

    let rust_opens = rust_server.observed_opens();
    assert_eq!(rust_opens.len(), 1, "rust server sees only the rust file");
    assert!(rust_opens[0].text_document.uri.as_str().ends_with("/a.rs"));

    let json_opens = json_server.observed_opens();
    assert_eq!(json_opens.len(), 1, "json server sees only the json file");
    assert!(
        json_opens[0]
            .text_document
            .uri
            .as_str()
            .ends_with("/b.json")
    );
}

#[test]
fn did_open_falls_back_to_plaintext_when_no_language() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("note.txt", "hello\n")]);
    action_handlers::dispatch(
        &mut h.stoat,
        &OpenFile {
            path: root.join("note.txt"),
        },
    );
    h.settle();
    let opens = h.fake_lsp().observed_opens();
    assert_eq!(opens.len(), 1);
    assert_eq!(opens[0].text_document.language_id, "plaintext");
}

#[test]
fn did_open_separate_files_each_dispatch() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "x\n"), ("b.rs", "y\n")]);
    action_handlers::dispatch(
        &mut h.stoat,
        &OpenFile {
            path: root.join("a.rs"),
        },
    );
    action_handlers::dispatch(
        &mut h.stoat,
        &OpenFile {
            path: root.join("b.rs"),
        },
    );
    h.settle();
    let opens = h.fake_lsp().observed_opens();
    assert_eq!(opens.len(), 2);
}

/// Open `a.rs` in the launch workspace, then `b.rs` in a new workspace,
/// and return the launch workspace.
///
/// Every workspace numbers its buffers from the same start, so `b.rs` takes
/// the buffer id `a.rs` holds in the launch workspace.
fn a_then_b_in_a_new_workspace(h: &mut TestHarness) -> WorkspaceId {
    let root = seed(h, &[("a.rs", "fn a() {}\n"), ("b.rs", "fn b() {}\n")]);
    let launch = h.stoat.active_workspace;
    open_buffer(h, root.join("a.rs"));
    h.type_action("NewWorkspace()");
    open_buffer(h, root.join("b.rs"));
    launch
}

/// The file name an observed URI ends in.
fn file_name(uri: &str) -> String {
    uri.rsplit('/').next().unwrap_or_default().to_string()
}

/// The switch closes the launch workspace's document, the new file opens as
/// a document of its own, and its edit reaches the server as a change to
/// that file alone.
#[test]
fn a_second_workspace_mirrors_its_own_documents() {
    let mut h = TestHarness::with_size(80, 24);
    h.fake_lsp()
        .set_text_document_sync(TextDocumentSyncKind::FULL);
    a_then_b_in_a_new_workspace(&mut h);

    h.edit_focused(0..0, "x");
    stoat::lsp::sync::notify_buffer_changes_pending(&mut h.stoat);
    h.advance_clock(Duration::from_millis(60));

    let fake = h.fake_lsp();
    let opens: Vec<String> = fake
        .observed_opens()
        .iter()
        .map(|open| file_name(open.text_document.uri.as_str()))
        .collect();
    let closes: Vec<String> = fake
        .observed_closes()
        .iter()
        .map(|close| file_name(close.text_document.uri.as_str()))
        .collect();
    let changes: Vec<(String, String)> = fake
        .observed_changes()
        .iter()
        .map(|change| {
            let text = change.content_changes[0].text.clone();
            (file_name(change.text_document.uri.as_str()), text)
        })
        .collect();
    assert_eq!(
        (opens, closes, changes),
        (
            vec!["a.rs".to_string(), "b.rs".to_string()],
            vec!["a.rs".to_string()],
            vec![("b.rs".to_string(), "xfn b() {}\n".to_string())]
        ),
    );
}

/// Leaving the second workspace closes its document and opens the launch
/// workspace's again, whether the reader switches back or closes it.
#[test]
fn leaving_the_second_workspace_reopens_the_launch_documents() {
    let leave = |by_close: bool| {
        let mut h = TestHarness::with_size(80, 24);
        let launch = a_then_b_in_a_new_workspace(&mut h);

        match by_close {
            true => h.type_action("CloseWorkspace()"),
            false => action_handlers::workspace::switch_active_workspace(&mut h.stoat, launch),
        }
        h.settle();

        let fake = h.fake_lsp();
        let closes: Vec<String> = fake
            .observed_closes()
            .iter()
            .map(|close| file_name(close.text_document.uri.as_str()))
            .collect();
        let last_open = fake
            .observed_opens()
            .last()
            .map(|open| file_name(open.text_document.uri.as_str()));
        (closes, last_open)
    };

    let left = (
        vec!["a.rs".to_string(), "b.rs".to_string()],
        Some("a.rs".to_string()),
    );
    assert_eq!([leave(false), leave(true)], [left.clone(), left]);
}

/// Whether the editor gives up a request of kind `R`, which it sends in `a.rs`
/// on `keys` or on its own, once another workspace shows.
fn given_up_by_a_switch<R>(keys: &str) -> bool
where
    R: Request,
    R::Params: Send + 'static,
    R::Result: Send + 'static,
{
    let mut h = TestHarness::with_size(60, 12);
    let (server, _) = install_two_servers(&mut h, asking_capabilities());
    server.set_pending_mode::<R>(true);
    let path = seed(&mut h, &[("a.rs", "foo bar foo\n")]).join("a.rs");
    let launch = h.stoat.active_workspace;
    h.type_action("NewWorkspace()");
    let next = h.stoat.active_workspace;
    action_handlers::workspace::switch_active_workspace(&mut h.stoat, launch);

    open_buffer(&mut h, path);
    h.type_keys("escape");
    h.capture("prime");
    h.type_keys(keys);
    h.advance_clock(Duration::from_millis(600));
    let (_, answer) = server.take_pending::<R>().expect("a request in flight");

    action_handlers::workspace::switch_active_workspace(&mut h.stoat, next);
    h.settle();
    answer.is_closed()
}

fn asking_capabilities() -> ServerCapabilities {
    ServerCapabilities {
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        references_provider: Some(OneOf::Left(true)),
        document_highlight_provider: Some(OneOf::Left(true)),
        document_symbol_provider: Some(OneOf::Left(true)),
        code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
        rename_provider: Some(OneOf::Right(RenameOptions {
            prepare_provider: Some(true),
            work_done_progress_options: Default::default(),
        })),
        inlay_hint_provider: Some(OneOf::Left(true)),
        folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
        completion_provider: Some(CompletionOptions::default()),
        signature_help_provider: Some(SignatureHelpOptions {
            trigger_characters: Some(vec!["(".to_string()]),
            ..Default::default()
        }),
        semantic_tokens_provider: Some(SemanticTokensServerCapabilities::SemanticTokensOptions(
            SemanticTokensOptions {
                full: Some(SemanticTokensFullOptions::Bool(true)),
                ..Default::default()
            },
        )),
        ..Default::default()
    }
}

/// Every workspace numbers its buffers from the same start. An answer that
/// landed after the switch would go to the file that has the asker's buffer id
/// there.
#[test]
fn a_switch_of_the_workspace_gives_up_the_requests_in_flight() {
    assert_eq!(
        [
            given_up_by_a_switch::<SemanticTokensFullRequest>(""),
            given_up_by_a_switch::<FoldingRangeRequest>(""),
            given_up_by_a_switch::<DocumentHighlightRequest>(""),
            given_up_by_a_switch::<InlayHintRequest>("space l h"),
            given_up_by_a_switch::<References>("space l R"),
            given_up_by_a_switch::<HoverRequest>("space l i"),
            given_up_by_a_switch::<CodeActionRequest>("space l a"),
            given_up_by_a_switch::<PrepareRenameRequest>("space l r"),
            given_up_by_a_switch::<DocumentSymbolRequest>("space l s"),
            given_up_by_a_switch::<Completion>("i f"),
            given_up_by_a_switch::<SignatureHelpRequest>("i ("),
        ],
        [true; 11]
    );
}

/// A popup, like the tabstops of an accepted snippet, holds offsets of the file
/// it came up over. No event follows a switch that a request from outside makes,
/// so the switch itself closes them.
#[test]
fn a_switch_of_the_workspace_closes_the_popups_over_the_text() {
    let mut h = TestHarness::with_size(60, 12);
    let next = h.create_workspace();
    h.stoat.pending_completion = Some(CompletionPopup::showing(Vec::new()));
    h.stoat.active_snippet = Some(ActiveSnippet {
        groups: Default::default(),
        exit: Vec::new(),
    });
    h.stoat.pending_signature_help = Some(SignatureHelpPopup {
        label: "f(x)".to_string(),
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

    action_handlers::workspace::switch_active_workspace(&mut h.stoat, next);

    assert_eq!(
        [
            h.stoat.pending_completion.is_some(),
            h.stoat.active_snippet.is_some(),
            h.stoat.pending_signature_help.is_some(),
            h.stoat.pending_code_action_picker.is_some(),
            h.stoat.pending_symbol_picker.is_some(),
        ],
        [false; 5]
    );
}

/// A server that hears of no close goes on from the text the reader discarded,
/// also in what it says about the files that use this one.
#[test]
fn closing_a_buffer_reaches_every_server_of_its_language() {
    let mut h = TestHarness::with_size(80, 24);
    let (primary, secondary) = install_two_servers(&mut h, ServerCapabilities::default());
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n")]);
    open_buffer(&mut h, root.join("a.rs"));
    h.type_action("CloseBuffer()");
    h.settle();

    let closed = [primary, secondary].map(|server| {
        let closes = server.observed_closes();
        let uris = closes.iter().map(|close| close.text_document.uri.as_str());
        uris.map(file_name).collect::<Vec<_>>()
    });
    assert_eq!(closed, [["a.rs"], ["a.rs"]]);
}

/// A compressed file stays off the servers, and they take the close of a
/// document that they do not hold for an error.
#[test]
fn closing_a_buffer_that_no_server_holds_reaches_none() {
    let mut h = TestHarness::with_size(80, 24);
    let buffers = &mut h.stoat.active_workspace_mut().buffers;
    let (packed, _) = buffers.open(Path::new("/w/a.rs.gz"), "fn a() {}\n");
    stoat::buffer_lifecycle::close_buffer_by_id(&mut h.stoat, packed);
    h.settle();
    assert_eq!(h.fake_lsp().observed_closes().len(), 0);
}

/// A buffer that opens in a workspace the servers do not mirror, as a
/// landing for a background workspace does, reaches no server.
#[test]
fn a_buffer_of_an_unmirrored_workspace_reaches_no_server() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("b.rs", "fn b() {}\n")]);
    let background = h.create_workspace();
    h.set_active_workspace(background);

    open_buffer(&mut h, root.join("b.rs"));

    assert_eq!(h.fake_lsp().observed_opens().len(), 0);
}

/// Closing a buffer of a workspace the servers do not mirror leaves the
/// mirrored document under the same buffer id open.
#[test]
fn closing_an_unmirrored_buffer_keeps_the_mirrored_document_open() {
    let mut h = TestHarness::with_size(80, 24);
    let root = seed(&mut h, &[("a.rs", "fn a() {}\n"), ("b.rs", "fn b() {}\n")]);
    open_buffer(&mut h, root.join("a.rs"));
    let a = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(&root.join("a.rs"));
    let background = h.create_workspace();
    h.set_active_workspace(background);
    open_buffer(&mut h, root.join("b.rs"));
    let b = h
        .stoat
        .active_workspace()
        .buffers
        .id_for_path(&root.join("b.rs"))
        .expect("b.rs opens");

    stoat::buffer_lifecycle::close_buffer_by_id(&mut h.stoat, b);
    h.settle();

    assert_eq!(
        (
            a,
            h.fake_lsp().observed_closes().len(),
            h.stoat.lsp_opened.contains(&b)
        ),
        (Some(b), 0, true),
    );
}
