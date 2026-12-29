use lsp_types::{NumberOrString, SemanticToken, SemanticTokensFullDeltaResult, ServerCapabilities};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use stoat::{
    EventLoop, action_handlers, app, cursor_motion,
    display_map::highlights::BufferSemanticTokens,
    host::{FakeLsp, LspHost, lsp::IncomingRequest},
    keymap::{KeymapState, StateValue},
    keymap_state::StoatKeymapState,
    lsp::{
        LspSymbolKind,
        semantic_tokens::{anchor_tokens, apply_semantic_tokens, semantic_tokens_trigger},
        sync,
    },
    test_fixture::{
        install_two_servers,
        lsp_semantic_tokens::{edit, tok},
        open_buffer, open_stcfg_with_server, seed,
    },
    test_harness::TestHarness,
};
use stoat_action::OpenFile;

/// [`enable_semantic_tokens`] with `legend` as the server's token types,
/// so a test sends a type that the one-type legend lacks.
fn enable_semantic_tokens_with_legend(h: &TestHarness, legend: &[&'static str]) {
    use lsp_types::{
        SemanticTokenType, SemanticTokensFullOptions, SemanticTokensLegend, SemanticTokensOptions,
        SemanticTokensServerCapabilities, ServerCapabilities,
    };
    h.fake_lsp().set_capabilities(ServerCapabilities {
        semantic_tokens_provider: Some(SemanticTokensServerCapabilities::SemanticTokensOptions(
            SemanticTokensOptions {
                legend: SemanticTokensLegend {
                    token_types: legend.iter().copied().map(SemanticTokenType::new).collect(),
                    token_modifiers: vec![],
                },
                full: Some(SemanticTokensFullOptions::Bool(true)),
                range: None,
                work_done_progress_options: Default::default(),
            },
        )),
        ..Default::default()
    });
}

fn enable_semantic_tokens(h: &TestHarness) {
    enable_semantic_tokens_with_legend(h, &["function"]);
}

/// [`enable_semantic_tokens`] with the server also advertising that it
/// answers `full/delta`.
fn enable_semantic_token_deltas(h: &TestHarness) {
    use lsp_types::{
        SemanticTokenType, SemanticTokensFullOptions, SemanticTokensLegend, SemanticTokensOptions,
        SemanticTokensServerCapabilities, ServerCapabilities,
    };
    h.fake_lsp().set_capabilities(ServerCapabilities {
        semantic_tokens_provider: Some(SemanticTokensServerCapabilities::SemanticTokensOptions(
            SemanticTokensOptions {
                legend: SemanticTokensLegend {
                    token_types: vec![SemanticTokenType::new("function")],
                    token_modifiers: vec![],
                },
                full: Some(SemanticTokensFullOptions::Delta { delta: Some(true) }),
                range: None,
                work_done_progress_options: Default::default(),
            },
        )),
        ..Default::default()
    });
}

/// The first pull has nothing to diff against, so it asks for the whole
/// set. Once the server has named a result, the next pull asks only for what
/// changed, and the spans it installs are the ones the equivalent full reply
/// would have.
#[test]
fn a_second_token_pull_asks_for_a_delta_and_installs_the_same_spans() {
    use lsp_types::{SemanticTokens, SemanticTokensDelta, SemanticTokensResult};
    let mut h = TestHarness::with_size(24, 4);
    enable_semantic_token_deltas(&h);
    let root = seed(&mut h, &[("main.rs", "let x = y\n")]);
    let path = root.join("main.rs");
    let uri = path.to_str().unwrap().to_string();
    open_buffer(&mut h, path.clone());

    h.fake_lsp().set_semantic_tokens_full(
        &uri,
        SemanticTokensResult::Tokens(SemanticTokens {
            result_id: Some("r1".into()),
            data: vec![tok(1), tok(2)],
        }),
    );
    // Arms the trigger now that a reply is programmed for it to receive.
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(550));
    assert_eq!(lsp_token_count(&mut h), 2, "the first pull is a full one");
    assert!(
        h.fake_lsp().observed_semantic_token_deltas().is_empty(),
        "with nothing to name, it could not have asked for a delta",
    );

    // The delta drops the second token and adds two in its place.
    h.fake_lsp().set_semantic_tokens_full_delta(
        &uri,
        SemanticTokensFullDeltaResult::TokensDelta(SemanticTokensDelta {
            result_id: Some("r2".into()),
            edits: vec![edit(5, 5, Some(vec![3, 4]))],
        }),
    );
    h.type_keys("i");
    h.type_text("z");
    h.advance_clock(Duration::from_millis(550));

    let asked = h.fake_lsp().observed_semantic_token_deltas();
    assert_eq!(
        asked
            .iter()
            .map(|p| p.previous_result_id.clone())
            .collect::<Vec<_>>(),
        ["r1"],
        "the second pull named the result the first one came back with",
    );
    assert_eq!(
        lsp_token_count(&mut h),
        3,
        "and the spliced stream is what got installed",
    );
}

/// A delta naming a slice the retained stream does not have is refused, and
/// the whole set comes back instead. A patch applied where it does not fit
/// shifts every token after it without failing, so the round trip is what
/// keeps the highlights honest.
#[test]
fn a_delta_that_does_not_fit_pulls_the_whole_set() {
    use lsp_types::{SemanticTokens, SemanticTokensDelta, SemanticTokensResult};
    let mut h = TestHarness::with_size(24, 4);
    enable_semantic_token_deltas(&h);
    let root = seed(&mut h, &[("main.rs", "let x = y\n")]);
    let path = root.join("main.rs");
    let uri = path.to_str().unwrap().to_string();
    open_buffer(&mut h, path.clone());

    h.fake_lsp().set_semantic_tokens_full(
        &uri,
        SemanticTokensResult::Tokens(SemanticTokens {
            result_id: Some("r1".into()),
            data: vec![tok(1), tok(2)],
        }),
    );
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(550));
    assert_eq!(lsp_token_count(&mut h), 2, "the first pull is a full one");

    // Past the two tokens the stream holds, so the patch has nowhere to go.
    h.fake_lsp().set_semantic_tokens_full_delta(
        &uri,
        SemanticTokensFullDeltaResult::TokensDelta(SemanticTokensDelta {
            result_id: Some("r2".into()),
            edits: vec![edit(50, 5, Some(vec![3, 4]))],
        }),
    );
    h.fake_lsp().set_semantic_tokens_full(
        &uri,
        SemanticTokensResult::Tokens(SemanticTokens {
            result_id: Some("r3".into()),
            data: vec![tok(1)],
        }),
    );

    h.type_keys("i");
    h.type_text("z");
    h.advance_clock(Duration::from_millis(550));

    assert_eq!(
        lsp_token_count(&mut h),
        1,
        "the refused delta leaves the whole set to paint, not the stale one",
    );
}

fn lsp_token_count(h: &mut TestHarness) -> usize {
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let snapshot = editor.display_map.snapshot();
    snapshot
        .lsp_token_highlights()
        .values()
        .map(|channel| channel.len())
        .sum()
}

#[test]
fn snapshot_semantic_tokens_recolor_over_tree_sitter() {
    use lsp_types::{SemanticToken, SemanticTokens, SemanticTokensResult};
    let mut h = TestHarness::with_size(24, 4);
    enable_semantic_tokens(&h);
    let root = seed(&mut h, &[("main.rs", "let x = y\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_semantic_tokens_full(
        path.to_str().unwrap(),
        SemanticTokensResult::Tokens(SemanticTokens {
            result_id: None,
            data: vec![SemanticToken {
                delta_line: 0,
                delta_start: 8,
                length: 1,
                token_type: 0,
                token_modifiers_bitset: 0,
            }],
        }),
    );
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(550));
    assert_eq!(lsp_token_count(&mut h), 1);
    h.assert_snapshot("semantic_tokens_recolor");
}

/// A server sends one comment token over a whole doc comment line. The
/// token drops at decode, so the code span the grammar injects keeps its
/// markdown color under a live server.
#[test]
fn a_server_comment_token_leaves_the_doc_comment_markdown_painted() {
    use lsp_types::{SemanticToken, SemanticTokens, SemanticTokensResult};
    let mut h = TestHarness::with_size(40, 4);
    enable_semantic_tokens_with_legend(&h, &["comment"]);
    let root = seed(&mut h, &[("main.rs", "/// Call `foo` here.\nfn a() {}\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_semantic_tokens_full(
        path.to_str().unwrap(),
        SemanticTokensResult::Tokens(SemanticTokens {
            result_id: None,
            data: vec![SemanticToken {
                delta_line: 0,
                delta_start: 0,
                length: 20,
                token_type: 0,
                token_modifiers_bitset: 0,
            }],
        }),
    );
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(550));
    let tokens = lsp_token_count(&mut h);

    // The frame flow of `TestHarness::capture`. The first drive and frame
    // start the parse jobs, the settle runs them, and the second drive
    // installs their highlights.
    h.stoat.drive_background();
    h.render_composited();
    h.settle();
    h.stoat.drive_background();
    let buf = h.render_composited();
    let row = (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| &buf[(x, y)])
                .collect::<Vec<_>>()
        })
        .find(|cells| {
            let text: String = cells.iter().map(|cell| cell.symbol()).collect();
            text.contains("/// Call")
        })
        .expect("the doc comment row is on screen");
    let fg_of = |symbol: &str| {
        row.iter()
            .find(|cell| cell.symbol() == symbol)
            .map(|cell| cell.fg)
    };

    let theme_fg = |key: &str| h.stoat.theme.get(key).fg;
    assert_eq!(
        (tokens, fg_of("`"), fg_of("C")),
        (
            0,
            theme_fg("syntax.markup.text.literal"),
            theme_fg("syntax.comment"),
        ),
        "the code span keeps its markdown color and the prose its comment color",
    );
}

/// The hover and the other token-guarded LSP keys bind only where the
/// cursor's token carries a symbol kind, so a const needs one.
#[test]
fn a_const_token_binds_the_token_guard() {
    use lsp_types::{SemanticToken, SemanticTokens, SemanticTokensResult};
    let mut h = TestHarness::with_size(24, 4);
    enable_semantic_tokens_with_legend(&h, &["const"]);
    let root = seed(&mut h, &[("main.rs", "const X: u32 = 1;\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_semantic_tokens_full(
        path.to_str().unwrap(),
        SemanticTokensResult::Tokens(SemanticTokens {
            result_id: None,
            data: vec![SemanticToken {
                delta_line: 0,
                delta_start: 6,
                length: 1,
                token_type: 0,
                token_modifiers_bitset: 0,
            }],
        }),
    );
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(550));
    cursor_motion::jump_to_offset(&mut h.stoat, 6);

    let buffer_id = app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;
    assert_eq!(
        h.stoat
            .active_workspace()
            .buffers
            .lsp_symbol_kind_at(buffer_id, 6),
        Some(Some(LspSymbolKind::Value)),
    );
    assert_eq!(
        StoatKeymapState::from_stoat(&h.stoat).get("token"),
        Some(&StateValue::String("value".into())),
    );
}

/// Every editor viewing the buffer installs the one channel the reply
/// built. Building a channel resolves every token end, which is the
/// largest item in the install and was paid once per editor.
#[test]
fn a_reply_installs_one_channel_into_every_editor() {
    let mut h = TestHarness::default();
    let buffer_id = app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;
    let (version, snapshot) = {
        let shared = h
            .stoat
            .active_workspace()
            .buffers
            .get(buffer_id)
            .expect("buffer");
        let read = shared.read().expect("buffer poisoned");
        (read.snapshot.version, read.snapshot.clone())
    };

    let second = {
        let ws = h.stoat.active_workspace();
        let buffer = ws.buffers.get(buffer_id).expect("buffer").clone();
        ws.seeded_editor(buffer_id, buffer, h.stoat.executor.clone())
    };
    let second = h.stoat.active_workspace_mut().editors.insert(second);

    let (tokens, ends, kinds) = anchor_tokens(
        &[(0..5, Some("function"), None)],
        &snapshot,
        &h.stoat.syntax_styles,
    );
    let channel = BufferSemanticTokens::with_resolved_ends(
        tokens,
        h.stoat.syntax_styles.interner.clone(),
        &ends,
    );
    apply_semantic_tokens(&mut h.stoat, buffer_id, version, channel, kinds);

    let ws = h.stoat.active_workspace_mut();
    let showing: Vec<_> = ws
        .editors
        .iter()
        .filter(|(_, editor)| editor.buffer_id == buffer_id)
        .map(|(id, _)| id)
        .collect();
    let installed: Vec<BufferSemanticTokens> = showing
        .iter()
        .map(|id| {
            ws.editors[*id]
                .display_map
                .snapshot()
                .lsp_token_highlights()
                .get(&buffer_id)
                .cloned()
                .expect("the reply installed")
        })
        .collect();

    assert!(showing.contains(&second), "both editors show the buffer");
    assert_eq!(installed.len(), 2, "and both took the reply");
    assert!(
        installed[0].shares_index(&installed[1]),
        "both editors hold the one build",
    );
}

/// A token can carry a scope, a kind, or both, so the styled and the kinded
/// subsets of one reply are different sequences. Anchoring walks each of
/// them as its own run of offsets, and a run built against the wrong subset
/// pairs every payload past the first divergence with someone else's span.
#[test]
fn a_reply_anchors_its_styles_and_kinds_onto_their_own_spans() {
    let mut h = TestHarness::default();
    let root = seed(&mut h, &[("main.rs", "alpha beta gamma delta\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path);

    let buffer_id = app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;
    let version = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer")
        .read()
        .expect("buffer poisoned")
        .snapshot
        .version;

    let snapshot = h
        .stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer")
        .read()
        .expect("buffer poisoned")
        .snapshot
        .clone();

    // The first token styles without a kind and the second kinds without a
    // style, so the two sequences diverge before the third, which is in
    // both.
    let (tokens, ends, kinds) = anchor_tokens(
        &[
            (0..5, Some("function"), None),
            (6..10, None, Some(LspSymbolKind::Type)),
            (11..16, Some("function"), Some(LspSymbolKind::Function)),
        ],
        &snapshot,
        &h.stoat.syntax_styles,
    );
    let channel = BufferSemanticTokens::with_resolved_ends(
        tokens.clone(),
        h.stoat.syntax_styles.interner.clone(),
        &ends,
    );
    apply_semantic_tokens(&mut h.stoat, buffer_id, version, channel, kinds);

    let ws = h.stoat.active_workspace();

    let spans: Vec<(usize, usize)> = tokens
        .iter()
        .map(|token| {
            (
                snapshot.resolve_anchor(&token.range.start),
                snapshot.resolve_anchor(&token.range.end),
            )
        })
        .collect();
    assert_eq!(
        spans,
        [(0, 5), (11, 16)],
        "the styled tokens keep the spans they arrived on, skipping the kind-only one"
    );

    assert_eq!(
        ws.buffers.lsp_symbol_kind_at(buffer_id, 7),
        Some(Some(LspSymbolKind::Type)),
        "the kind-only token indexes on its own span"
    );
    assert_eq!(
        ws.buffers.lsp_symbol_kind_at(buffer_id, 12),
        Some(Some(LspSymbolKind::Function)),
        "and the token carrying both lands its kind where its style went"
    );
}

/// A whole file's tokens are decoded and anchored off the run loop.
///
/// The decode builds a token per span and descends the rope once per
/// position, and the anchoring runs four batch passes over the result. On
/// the run loop that lands between two frames.
#[test]
fn a_reply_is_decoded_and_anchored_off_the_run_loop() {
    use lsp_types::{SemanticToken, SemanticTokens, SemanticTokensResult};
    let mut h = TestHarness::with_size(24, 4);
    enable_semantic_tokens(&h);
    let root = seed(&mut h, &[("main.rs", "let x = y\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_semantic_tokens_full(
        path.to_str().unwrap(),
        SemanticTokensResult::Tokens(SemanticTokens {
            result_id: None,
            data: vec![SemanticToken {
                delta_line: 0,
                delta_start: 8,
                length: 1,
                token_type: 0,
                token_modifiers_bitset: 0,
            }],
        }),
    );

    h.type_keys("escape");
    let before = h.blocking_calls();
    h.advance_clock(Duration::from_millis(550));

    assert_eq!(lsp_token_count(&mut h), 1, "the reply landed");
    assert!(
        h.blocking_calls() > before,
        "and reached the pool rather than the run loop",
    );
}

/// The offsets in a reply name the text the server measured them against.
/// An edit landing while the request is in flight moves that text out from
/// under them, and painting them anyway pins each token to whatever now
/// sits at its offset.
#[test]
fn a_semantic_token_reply_is_dropped_when_the_buffer_moved_under_it() {
    use lsp_types::{SemanticToken, SemanticTokens, SemanticTokensResult};
    let mut h = TestHarness::with_size(24, 4);
    enable_semantic_tokens(&h);
    let root = seed(&mut h, &[("main.rs", "let x = y\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_semantic_tokens_full(
        path.to_str().unwrap(),
        SemanticTokensResult::Tokens(SemanticTokens {
            result_id: None,
            data: vec![SemanticToken {
                delta_line: 0,
                delta_start: 8,
                length: 1,
                token_type: 0,
                token_modifiers_bitset: 0,
            }],
        }),
    );

    // Arm the request, then move the buffer while it sits in the debounce.
    // Editing the registry directly leaves the in-flight task alone, which
    // is the window a background pump's edit lands in.
    h.type_keys("escape");
    let buffer_id = app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .buffer_id;
    h.stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer")
        .write()
        .expect("poisoned")
        .edit(0..0, "inserted\n");

    h.advance_clock(Duration::from_millis(550));

    assert_eq!(
        lsp_token_count(&mut h),
        0,
        "the reply measured the text before the insert",
    );

    // The trigger is keyed on the buffer version, so the edit that dropped
    // the reply is itself what asks for the next one.
    semantic_tokens_trigger(&mut h.stoat);
    assert!(
        h.stoat.pending_semantic_tokens.is_pending(),
        "and a fresh request is already out for the moved text",
    );
}

/// Program `server` to answer a full pull of `path` with `data`.
fn answer_with(server: &FakeLsp, path: &Path, data: Vec<SemanticToken>) {
    use lsp_types::{SemanticTokens, SemanticTokensResult};
    server.set_semantic_tokens_full(
        path.to_str().expect("utf8 path"),
        SemanticTokensResult::Tokens(SemanticTokens {
            result_id: None,
            data,
        }),
    );
}

/// Have `server` say that its tokens are out of date, with no key pressed.
fn ask_for_refresh(h: &mut TestHarness, server: &FakeLsp) {
    server.push_incoming_request(IncomingRequest::SemanticTokensRefresh {
        id: NumberOrString::Number(9),
    });
    h.stoat.drive_background();
}

/// Open `a.rs` and then `b.rs`, each with one token from a server that has more
/// by then.
fn two_files_of_a_loading_server(h: &mut TestHarness) -> [PathBuf; 2] {
    enable_semantic_tokens(h);
    let root = seed(h, &[("a.rs", "let x = y\n"), ("b.rs", "let z = w\n")]);
    let paths = ["a.rs", "b.rs"].map(|name| root.join(name));
    for path in &paths {
        answer_with(h.fake_lsp(), path, vec![tok(1)]);
        open_buffer(h, path.clone());
        h.type_keys("escape");
        h.advance_clock(Duration::from_millis(550));
        answer_with(h.fake_lsp(), path, vec![tok(1), tok(2)]);
    }
    paths
}

/// A server that has loaded its project resolves more names, which no edit of
/// the text announces. The tokens on screen stay until the reply.
#[test]
fn a_refresh_replaces_the_tokens_without_a_key() {
    let mut h = TestHarness::with_size(24, 4);
    two_files_of_a_loading_server(&mut h);
    let server = h.fake_lsp().clone();

    ask_for_refresh(&mut h, &server);
    let asked = lsp_token_count(&mut h);
    h.advance_clock(Duration::from_millis(550));

    assert_eq!((asked, lsp_token_count(&mut h)), (1, 2));
    assert_eq!(
        server.observed_replies(),
        [(NumberOrString::Number(9), Ok(Value::Null))]
    );
}

/// Only the focused editor asks for tokens, so a refresh reaches every other
/// file of the server when it shows again.
#[test]
fn a_refreshed_file_asks_again_once_it_takes_the_focus() {
    let mut h = TestHarness::with_size(24, 4);
    let [a, _] = two_files_of_a_loading_server(&mut h);
    let server = h.fake_lsp().clone();
    ask_for_refresh(&mut h, &server);

    open_buffer(&mut h, a);
    let first_frame = lsp_token_count(&mut h);
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(550));

    assert_eq!((first_frame, lsp_token_count(&mut h)), (1, 2));
}

/// A server refreshes only the documents it holds, and it holds none of a
/// workspace that the reader has left.
#[test]
fn a_file_of_a_reentered_workspace_asks_again() {
    let mut h = TestHarness::with_size(24, 4);
    two_files_of_a_loading_server(&mut h);
    let launch = h.stoat.active_workspace;
    h.type_action("NewWorkspace()");

    action_handlers::workspace::switch_active_workspace(&mut h.stoat, launch);
    let first_frame = lsp_token_count(&mut h);
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(550));

    assert_eq!((first_frame, lsp_token_count(&mut h)), (1, 2));
}

/// A linter that leads the servers of a language gives no tokens, and leaves
/// them to the server after it.
#[test]
fn the_first_server_that_offers_tokens_gives_them() {
    let mut h = TestHarness::with_size(24, 4);
    enable_semantic_tokens(&h);
    let capabilities = (*h.fake_lsp().capabilities()).clone();
    let (linter, server) = install_two_servers(&mut h, capabilities);
    linter.set_capabilities(ServerCapabilities::default());
    let root = seed(&mut h, &[("a.rs", "let x = y\n")]);
    let path = root.join("a.rs");
    answer_with(&server, &path, vec![tok(1)]);

    open_buffer(&mut h, path.clone());
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(550));
    let loading = lsp_token_count(&mut h);
    answer_with(&server, &path, vec![tok(1), tok(2)]);
    ask_for_refresh(&mut h, &server);
    h.advance_clock(Duration::from_millis(550));

    assert_eq!((loading, lsp_token_count(&mut h)), (1, 2));
}

#[test]
fn a_refresh_leaves_the_tokens_of_another_server() {
    let mut h = TestHarness::with_size(24, 4);
    enable_semantic_tokens(&h);
    let capabilities = (*h.fake_lsp().capabilities()).clone();
    let (primary, secondary) = install_two_servers(&mut h, capabilities);
    let root = seed(&mut h, &[("a.rs", "let x = y\n")]);
    let path = root.join("a.rs");
    answer_with(&primary, &path, vec![tok(1)]);
    open_buffer(&mut h, path);
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(550));

    let asks = [secondary, primary].map(|server| {
        ask_for_refresh(&mut h, &server);
        h.stoat.pending_semantic_tokens.is_pending()
    });
    assert_eq!(asks, [false, true]);
}

fn one_full_token(path: &Path) -> impl Fn(&TestHarness) {
    use lsp_types::{SemanticToken, SemanticTokens, SemanticTokensResult};
    move |h: &TestHarness| {
        h.fake_lsp().set_semantic_tokens_full(
            path.to_str().expect("utf8 path"),
            SemanticTokensResult::Tokens(SemanticTokens {
                result_id: None,
                data: vec![SemanticToken {
                    delta_line: 0,
                    delta_start: 8,
                    length: 1,
                    token_type: 0,
                    token_modifiers_bitset: 0,
                }],
            }),
        );
    }
}

#[test]
fn switching_back_keeps_lsp_tokens_on_first_frame() {
    let mut h = TestHarness::with_size(24, 4);
    enable_semantic_tokens(&h);
    let root = seed(&mut h, &[("a.rs", "let x = y\n"), ("b.rs", "let z = w\n")]);
    let path_a = root.join("a.rs");

    open_buffer(&mut h, path_a.clone());
    one_full_token(&path_a)(&h);
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(550));
    assert_eq!(lsp_token_count(&mut h), 1, "A receives LSP tokens");

    open_buffer(&mut h, root.join("b.rs"));

    // Switch back to A with no debounce cycle. The fresh editor keeps the
    // LSP highlighting only if seeded from the registry's cached tokens.
    action_handlers::dispatch(&mut h.stoat, &OpenFile { path: path_a });
    assert!(
        lsp_token_count(&mut h) > 0,
        "re-shown buffer keeps LSP tokens on the first frame"
    );
}

#[test]
fn cached_lsp_tokens_skip_the_re_request() {
    let mut h = TestHarness::with_size(24, 4);
    enable_semantic_tokens(&h);
    let root = seed(&mut h, &[("a.rs", "let x = y\n")]);
    let path_a = root.join("a.rs");

    open_buffer(&mut h, path_a.clone());
    one_full_token(&path_a)(&h);
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(550));
    assert_eq!(lsp_token_count(&mut h), 1);

    // Re-triggering for the same unchanged version reinstalls the cached
    // tokens without spawning a second request.
    h.stoat.last_semantic_tokens_key = None;
    semantic_tokens_trigger(&mut h.stoat);
    assert!(
        !h.stoat.pending_semantic_tokens.is_pending(),
        "a version-current cache hit spawns no request"
    );
    assert_eq!(lsp_token_count(&mut h), 1, "cached tokens are reinstalled");
}

/// A cached reinstall after a theme switch paints the current theme.
///
/// The cache is keyed by buffer version alone, so a switch with no edit
/// reinstalls the same tokens forever. Before the interners were swapped
/// that meant reinstalling the colors of whichever theme was active when
/// the response landed.
#[test]
fn a_cached_reinstall_after_a_theme_switch_uses_the_new_theme() {
    use stoat::display_map::syntax_theme;
    use stoat_action::SetTheme;

    let mut h = TestHarness::with_size(24, 4);
    enable_semantic_tokens(&h);
    let root = seed(&mut h, &[("a.rs", "let x = y\n")]);
    let path = root.join("a.rs");

    open_buffer(&mut h, path.clone());
    one_full_token(&path)(&h);
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(550));
    assert_eq!(lsp_token_count(&mut h), 1);

    let function = syntax_theme::highlight_id_for_key("function").expect("function is a key");
    let color_now = |h: &mut TestHarness| {
        let style_id = h
            .stoat
            .syntax_styles
            .id_for_highlight(function)
            .expect("function resolves");
        let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
        let snapshot = editor.display_map.snapshot();
        snapshot
            .lsp_token_highlights()
            .values()
            .next()
            .map(|channel| channel.interner[style_id].foreground)
            .expect("a token channel is installed")
    };
    let before = color_now(&mut h);

    action_handlers::dispatch(
        &mut h.stoat,
        &SetTheme {
            name: "gruvbox-light".to_string(),
        },
    );

    // Force the version-hit path. The buffer is unedited, so the trigger
    // reinstalls the cached tokens rather than asking the server again.
    h.stoat.last_semantic_tokens_key = None;
    semantic_tokens_trigger(&mut h.stoat);
    assert!(
        !h.stoat.pending_semantic_tokens.is_pending(),
        "a version-current cache hit spawns no request"
    );
    assert_eq!(lsp_token_count(&mut h), 1, "cached tokens are reinstalled");
    assert_ne!(
        color_now(&mut h),
        before,
        "the reinstalled tokens carry the new theme's colors"
    );
}

/// A reply takes the style table of its request along, and a server that is
/// still starting can answer long after a theme switch.
#[test]
fn a_reply_that_a_theme_switch_overtakes_lands_in_the_new_theme() {
    let mut h = TestHarness::with_size(24, 4);
    enable_semantic_tokens(&h);
    let root = seed(&mut h, &[("a.rs", "let x = y\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path.clone());
    one_full_token(&path)(&h);
    h.type_keys("escape");

    action_handlers::dispatch(
        &mut h.stoat,
        &stoat_action::SetTheme {
            name: "gruvbox-light".to_string(),
        },
    );
    assert_eq!(lsp_token_count(&mut h), 0, "the reply should still be out");
    h.advance_clock(Duration::from_millis(550));

    let interner = h.stoat.syntax_styles.interner.clone();
    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let snapshot = editor.display_map.snapshot();
    let themed: Vec<bool> = snapshot
        .lsp_token_highlights()
        .values()
        .map(|channel| channel.len() == 1 && std::sync::Arc::ptr_eq(&channel.interner, &interner))
        .collect();
    assert_eq!(themed, [true]);
}

/// An applied token carries the shared theme table's id for its scope, not
/// an id minted per response. That is what lets a theme switch recolor
/// retained tokens by swapping the table.
#[test]
fn lsp_tokens_carry_the_shared_theme_table_id() {
    use lsp_types::{
        SemanticToken, SemanticTokenType, SemanticTokens, SemanticTokensFullOptions,
        SemanticTokensLegend, SemanticTokensOptions, SemanticTokensResult,
        SemanticTokensServerCapabilities, ServerCapabilities,
    };
    use stoat::display_map::syntax_theme;

    let mut h = TestHarness::with_size(24, 4);
    h.fake_lsp().set_capabilities(ServerCapabilities {
        semantic_tokens_provider: Some(SemanticTokensServerCapabilities::SemanticTokensOptions(
            SemanticTokensOptions {
                legend: SemanticTokensLegend {
                    token_types: vec![SemanticTokenType::new("keyword")],
                    token_modifiers: vec![],
                },
                full: Some(SemanticTokensFullOptions::Bool(true)),
                range: None,
                work_done_progress_options: Default::default(),
            },
        )),
        ..Default::default()
    });

    let root = seed(&mut h, &[("a.rs", "let x = y\n")]);
    let path = root.join("a.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp().set_semantic_tokens_full(
        path.to_str().unwrap(),
        SemanticTokensResult::Tokens(SemanticTokens {
            result_id: None,
            data: vec![SemanticToken {
                delta_line: 0,
                delta_start: 0,
                length: 3,
                token_type: 0,
                token_modifiers_bitset: 0,
            }],
        }),
    );
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(550));

    let expected = h
        .stoat
        .syntax_styles
        .id_for_highlight(
            syntax_theme::highlight_id_for_key("keyword").expect("keyword is a theme key"),
        )
        .expect("keyword resolves through the shared table");

    let editor = app::focused_editor_mut(&mut h.stoat).expect("focused editor");
    let snapshot = editor.display_map.snapshot();
    let ids: Vec<_> = snapshot
        .lsp_token_highlights()
        .values()
        .flat_map(|channel| channel.iter().map(|token| token.style))
        .collect();
    assert_eq!(ids, vec![expected]);
}

#[test]
fn an_edit_keeps_lsp_tokens_until_the_fresh_set_arrives() {
    use lsp_types::{SemanticToken, SemanticTokens, SemanticTokensResult};

    let mut h = TestHarness::with_size(24, 4);
    enable_semantic_tokens(&h);
    let root = seed(&mut h, &[("a.rs", "let x = y\n")]);
    let path_a = root.join("a.rs");
    let token = |delta_start: u32| SemanticToken {
        delta_line: 0,
        delta_start,
        length: 1,
        token_type: 0,
        token_modifiers_bitset: 0,
    };

    open_buffer(&mut h, path_a.clone());
    h.fake_lsp().set_semantic_tokens_full(
        path_a.to_str().unwrap(),
        SemanticTokensResult::Tokens(SemanticTokens {
            result_id: None,
            data: vec![token(8)],
        }),
    );
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(550));
    assert_eq!(lsp_token_count(&mut h), 1, "the first token set lands");

    // Editing re-requests behind the debounce. The stale anchored token
    // keeps painting in the meantime instead of clearing to plain.
    h.fake_lsp().set_semantic_tokens_full(
        path_a.to_str().unwrap(),
        SemanticTokensResult::Tokens(SemanticTokens {
            result_id: None,
            data: vec![token(0), token(2)],
        }),
    );
    h.type_keys("i");
    h.type_text("z");
    h.type_keys("escape");
    assert!(
        lsp_token_count(&mut h) > 0,
        "the stale token rides the edit while the new request is in flight",
    );

    h.advance_clock(Duration::from_millis(550));
    assert_eq!(
        lsp_token_count(&mut h),
        2,
        "the fresh set replaces the stale one",
    );
}

#[test]
fn stcfg_buffer_receives_semantic_tokens_from_the_in_process_server() {
    let mut h = TestHarness::with_size(80, 24);
    h.allow_host_swap();
    let path = open_stcfg_with_server(&mut h);

    // The closing brace and the space before it are what typing `{` and
    // then a space already wrote. Typing them again doubles them.
    h.type_text("on init { format_on_save = true;");
    h.type_keys("escape");

    let text = {
        let ws = h.stoat.active_workspace();
        let id = ws.buffers.id_for_path(&path).expect("buffer open");
        let buffer = ws.buffers.get(id).expect("buffer");
        let guard = buffer.read().expect("poisoned");
        guard.rope().to_string()
    };
    assert_eq!(
        text, "on init { format_on_save = true; }",
        "the buffer the server reads is the whole config block",
    );

    // did_change (50ms) syncs the buffer to the server before the semantic
    // tokens request (500ms debounce) reads it.
    h.advance_clock(sync::LSP_DID_CHANGE_DEBOUNCE);
    h.advance_clock(Duration::from_millis(550));

    assert!(
        lsp_token_count(&mut h) > 0,
        "the in-process stcfg server highlights the config buffer",
    );
}
