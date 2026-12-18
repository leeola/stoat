use codegraph::SymbolKey;
use lsp_types::{
    DocumentSymbolResponse, MessageType, NumberOrString, WorkDoneProgress, WorkDoneProgressBegin,
};
use std::{
    iter,
    path::{Path, PathBuf},
    sync::Arc,
};
use stoat::{
    action_handlers::dispatch,
    app::focused_editor_mut,
    completion::{self, CompletionItem, CompletionPopup, CompletionSource},
    diff_map::{
        ChangeKind, ChangeSpan, DiffHunk, DiffHunkStatus, DiffMap, ProseChange, TokenDetail,
    },
    host::LspNotification,
    lsp::{
        requests::{CodeActionEntry, CodeActionPicker},
        signature_help::SignatureHelpPopup,
    },
    symbol_finder::{SymbolEntry, SymbolPicker},
    test_fixture::{self, enable_document_symbols_and_hover, flat_symbol, open_buffer, seed},
    test_harness::TestHarness,
};
use stoat_action::{OpenSymbolPicker, ToggleLspStatus};
use stoat_language::structural_diff::{BufferRef, MoveMetadata, MoveSource, Side};
use stoatty_protocol::command::{self, Command};

/// A cursor popup's name, the picture it must show, and the setup that opens
/// it over the focused editor.
type PopupCase = (&'static str, &'static str, fn(&mut TestHarness));

/// Each cursor popup draws a control char of its text as its picture, the
/// signature help's doc row included.
#[test]
fn every_cursor_popup_draws_a_control_char_as_its_picture() {
    let opens: [PopupCase; 4] = [
        ("signature help", "fn a\u{241b}b()", |h| {
            h.stoat.pending_signature_help = Some(SignatureHelpPopup {
                label: "fn a\u{1b}b()".to_string(),
                active_param: None,
                doc: Some("rings \u{7}".to_string()),
                anchor_offset: 0,
            });
        }),
        ("code action picker", "fix\u{241b}it", |h| {
            h.stoat.pending_code_action_picker = Some(CodeActionPicker {
                entries: vec![CodeActionEntry::Direct {
                    title: "fix\u{1b}it".to_string(),
                    edit: Box::default(),
                    command: None,
                    server: String::new(),
                }],
                anchor_offset: 0,
                selected_idx: 0,
                server: String::new(),
                requested_at: None,
            });
        }),
        ("symbol picker", "total  /p\u{241b}.rs", |h| {
            h.stoat.pending_symbol_picker = Some(SymbolPicker {
                entries: vec![SymbolEntry {
                    title: "total  /p\u{1b}.rs".to_string(),
                    symbol: SymbolKey([0; 16]),
                }],
                anchor_offset: 0,
                selected_idx: 0,
            });
        }),
        ("completion", "a\u{241b}b", |h| {
            let mut popup = CompletionPopup::showing(vec![CompletionItem {
                label: "a\u{1b}b".into(),
                source: CompletionSource::Lsp,
                kind: None,
                detail: None,
                replace_range: completion::unused_replace_range(),
                insert_text: "ab".into(),
                is_snippet: false,
                documentation: None,
                lsp_item: None,
                server: None,
            }]);
            popup.selected_idx = Some(0);
            h.stoat.pending_completion = Some(popup);
        }),
    ];

    for (popup, picture, open) in opens {
        let mut h = in_cells();
        open_seeded(&mut h, "main.rs", "fn main() {}\n");
        open(&mut h);
        assert_eq!(
            painted(&mut h, picture),
            (0, true),
            "the {popup} should draw each control char as its picture",
        );
    }
}

#[test]
fn a_control_char_in_a_symbol_doc_draws_as_its_picture() {
    let mut h = in_cells();
    enable_document_symbols_and_hover(&h);
    let path = open_seeded(&mut h, "main.rs", "fn aaa() {}\n");
    let file = path.to_str().expect("a utf-8 path");
    h.fake_lsp().set_document_symbols(
        file,
        DocumentSymbolResponse::Flat(vec![flat_symbol("aaa", file, 0, 3)]),
    );
    h.fake_lsp()
        .set_hover(file, 0, 3, "rings a\u{1b}b\n\n```\nx\u{7}y\n```");
    dispatch(&mut h.stoat, &OpenSymbolPicker);
    h.settle();

    assert_eq!(
        painted(&mut h, "rings a\u{241b}b"),
        (0, true),
        "the doc pane should draw each control char as its picture",
    );
}

/// The LSP error card and the pinned status card's progress row draw a
/// control char of the server's text as its picture.
#[test]
fn a_control_char_in_an_lsp_card_draws_as_its_picture() {
    let mut h = in_cells();
    let server = h.install_lsp_server("rust", "rust-analyzer");
    open_seeded(&mut h, "main.rs", "fn main() {}\n");
    server.push_notification(LspNotification::Progress {
        token: NumberOrString::Number(1),
        value: WorkDoneProgress::Begin(WorkDoneProgressBegin {
            title: "index\u{1b}ing".into(),
            cancellable: None,
            message: None,
            percentage: None,
        }),
    });
    h.drain_lsp();
    dispatch(&mut h.stoat, &ToggleLspStatus);
    h.stoat.lsp_message = Some((MessageType::ERROR, "load \u{1b} failed".to_string()));

    assert_eq!(
        (
            painted(&mut h, "index\u{241b}ing"),
            h.rendered_text().contains("load \u{241b} failed"),
        ),
        ((0, true), true),
        "both cards should draw each control char as its picture",
    );
}

#[test]
fn a_control_char_in_a_diagnostic_message_draws_as_its_picture() {
    let mut h = in_cells();
    let path = open_seeded(&mut h, "main.rs", "abc\n");
    h.seed_diagnostics(&path, vec![test_fixture::diag(0, 0, "bad \u{1b} thing")]);

    assert_eq!(
        painted(&mut h, "bad \u{241b} thing"),
        (0, true),
        "the message should draw each control char as its picture",
    );
}

/// The single-quote fix labels its chip with the text it quotes. Its quoting
/// escapes a C0 char but keeps a DEL or a C1 char.
#[test]
fn a_control_char_in_a_fix_label_draws_as_its_picture() {
    let mut h = in_cells();
    open_seeded(&mut h, "data.json", "{\"k\": 'a\u{7f}b\u{85}c'}\n");

    assert_eq!(
        painted(&mut h, "use \"a\u{2421}b\u{fffd}c\""),
        (0, true),
        "the fix chip should draw each control char as its picture",
    );
}

/// A diff view's live side draws a control char of a moved line as its
/// picture, and so does the chip that shows the source file of the move.
#[test]
fn a_control_char_in_a_diff_view_draws_as_its_picture() {
    let mut h = in_cells();
    h.stage_review_scenario("/repo", &[("a.rs", "keep\n", "keep\nmo\u{1b}ved\n")]);
    h.stoat.set_diff_warm_auto(true);
    h.open_file(Path::new("/repo/a.rs"));
    h.settle_diff_jobs();
    let editor = focused_editor_mut(&mut h.stoat).expect("an editor");
    editor.set_diff_view(true);
    let buffer_id = editor.buffer_id;
    let diff_map = DiffMap::from_hunks([move_hunk("/repo/b\u{1b}.rs", 1)], None);
    h.stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("the buffer")
        .write()
        .expect("an unpoisoned buffer")
        .diff_map = Some(diff_map);

    assert_eq!(
        painted(&mut h, "mo\u{241b}ved  <- b\u{241b}.rs:4"),
        (0, true),
        "the live side and the chip should draw each control char as its picture",
    );
}

/// Under stoatty the status bar draws the focused file's name as a scene run,
/// whose text streams to the terminal raw, so a control char in the name goes
/// out as its picture.
#[test]
fn a_control_char_in_a_scene_run_draws_as_its_picture() {
    let mut h = TestHarness::default();
    open_seeded(&mut h, "a\u{1b}b.json", "{}\n");
    h.render_composited();
    let runs: Vec<String> = command::decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .flat_map(|cmd| match cmd {
            Command::TextRun(run) => vec![run.text],
            Command::TextRuns(batch) => batch.runs.into_iter().map(|(_, _, text)| text).collect(),
            _ => Vec::new(),
        })
        .filter(|text| text.contains(['\u{1b}', '\u{241b}']))
        .collect();

    assert_eq!(
        runs,
        [" a\u{241b}b"],
        "the status bar's run of the name should read its picture",
    );
}

/// A harness that paints in cells, the frame a terminal without stoatty reads.
fn in_cells() -> TestHarness {
    let mut h = TestHarness::with_size(120, 30);
    h.stoat.stoatty = false;
    h
}

/// Open `name`, holding `text`, in `h`'s focused editor.
fn open_seeded(h: &mut TestHarness, name: &str, text: &str) -> PathBuf {
    let path = seed(h, &[(name, text)]).join(name);
    open_buffer(h, path.clone());
    path
}

/// How many cells of `h`'s next frame hold a control char, and whether the
/// frame shows `picture`.
fn painted(h: &mut TestHarness, picture: &str) -> (usize, bool) {
    h.snapshot();
    (h.control_cells(), h.rendered_text().contains(picture))
}

/// A hunk that marks buffer line `line` as a move whose source is line 4 of
/// `source`.
fn move_hunk(source: &str, line: u32) -> DiffHunk {
    let metadata = Arc::new(MoveMetadata {
        sources: vec![MoveSource {
            buffer: Some(BufferRef {
                path: PathBuf::from(source),
                fingerprint: [7; 32],
            }),
            side: Side::Lhs,
            byte_range: 0..0,
            line_range: 3..4,
        }],
    });
    DiffHunk {
        status: DiffHunkStatus::Moved,
        unstaged_lines: iter::once(line..line + 1).collect(),
        marked_rows: Vec::new(),
        relocated_rows: Vec::new(),
        buffer_start_line: line,
        buffer_line_range: line..line + 1,
        base_byte_range: 0..0,
        anchor_range: None,
        token_detail: Some(Arc::new(TokenDetail {
            buffer_spans: vec![ChangeSpan {
                byte_range: 0..0,
                kind: ChangeKind::Moved,
                move_metadata: Some(metadata),
                prose: ProseChange::None,
            }],
            base_spans: Vec::new(),
            tree: false,
        })),
    }
}
