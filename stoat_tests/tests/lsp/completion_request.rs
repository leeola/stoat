mod harness_tests {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use lsp_types::{
        CompletionContext as LspCompletionContext, CompletionItem as LspCompletionItem,
        CompletionOptions, CompletionTextEdit, CompletionTriggerKind, Position, Range,
        ServerCapabilities, TextEdit,
    };
    use std::{path::PathBuf, sync::Arc, time::Duration};
    use stoat::{
        EventLoop,
        action_handlers::dispatch,
        completion::{
            CompletionItem, CompletionPopup, CompletionSource,
            request::{
                COMPLETION_DEBOUNCE, NARROW_INLINE_MAX, Refill, install_refill, pump,
                rank_by_prefix,
            },
        },
        test_fixture::{
            completion_request::{popup_over, served, word},
            open_scratch_at,
        },
        test_harness::TestHarness,
    };
    use stoat_action::{FocusLeft, FocusRight, OpenFile, SplitRight};

    fn enable_completion(h: &TestHarness) {
        h.fake_lsp().set_capabilities(ServerCapabilities {
            completion_provider: Some(CompletionOptions::default()),
            ..ServerCapabilities::default()
        });
    }

    fn enable_completion_with_triggers(h: &TestHarness, triggers: &[&str]) {
        h.fake_lsp().set_capabilities(ServerCapabilities {
            completion_provider: Some(CompletionOptions {
                trigger_characters: Some(triggers.iter().map(|t| t.to_string()).collect()),
                ..CompletionOptions::default()
            }),
            ..ServerCapabilities::default()
        });
    }

    fn open_scratch(h: &mut TestHarness, contents: &str) -> PathBuf {
        open_scratch_at(h, "/ws/buf.rs", contents)
    }

    /// The labels the popup shows, in the order it shows them.
    fn shown(popup: &CompletionPopup) -> Vec<String> {
        popup.rows().map(|i| i.label.clone()).collect()
    }

    #[test]
    fn trigger_character_fires_immediately_with_context() {
        let mut h = TestHarness::default();
        enable_completion_with_triggers(&h, &["."]);
        open_scratch(&mut h, "");

        h.type_keys("i");
        h.type_text(".");
        // A trigger character skips the prefix debounce, so no clock advance.
        h.settle();

        let observed = h.fake_lsp().observed_completions();
        assert_eq!(
            observed.len(),
            1,
            "trigger char issues an immediate request"
        );
        assert_eq!(
            observed[0].context,
            Some(LspCompletionContext {
                trigger_kind: CompletionTriggerKind::TRIGGER_CHARACTER,
                trigger_character: Some(".".to_string()),
            }),
        );
    }

    #[test]
    fn a_trigger_character_reaches_the_server_before_the_request_naming_it() {
        use lsp_types::{TextDocumentSyncCapability, TextDocumentSyncKind};
        let mut h = TestHarness::default();
        h.fake_lsp().set_capabilities(ServerCapabilities {
            completion_provider: Some(CompletionOptions {
                trigger_characters: Some(vec![".".to_string()]),
                ..CompletionOptions::default()
            }),
            text_document_sync: Some(TextDocumentSyncCapability::Kind(
                TextDocumentSyncKind::INCREMENTAL,
            )),
            ..ServerCapabilities::default()
        });
        open_scratch(&mut h, "");

        h.type_keys("i");
        h.type_text(".");
        // No clock advance, so the change debounce has not run out on its own.
        h.settle();

        assert_eq!(
            h.fake_lsp().observed_completions().len(),
            1,
            "the trigger character issues its request at once",
        );

        let changes = h.fake_lsp().observed_changes();
        let sent: Vec<String> = changes
            .iter()
            .flat_map(|c| c.content_changes.iter().map(|e| e.text.clone()))
            .collect();
        assert_eq!(
            sent,
            vec![".".to_string()],
            "the request named a position past a character the server was never sent",
        );
    }

    #[test]
    fn each_host_is_asked_in_the_encoding_it_negotiated() {
        use stoat::host::OffsetEncoding;

        let mut h = TestHarness::default();
        let utf8 = h.install_lsp_server("rust", "utf8");
        let utf16 = h.install_lsp_server("rust", "utf16");
        for (host, encoding) in [
            (&utf8, OffsetEncoding::Utf8),
            (&utf16, OffsetEncoding::Utf16),
        ] {
            // Capabilities first: setting them replaces the struct the encoding
            // is stored in.
            host.set_capabilities(ServerCapabilities {
                completion_provider: Some(CompletionOptions::default()),
                ..ServerCapabilities::default()
            });
            host.set_offset_encoding(encoding);
        }

        // é is two UTF-8 bytes but one UTF-16 unit, so a cursor after "éab"
        // sits at character 4 for the first server and 3 for the second.
        let path = PathBuf::from("/ws/buf.rs");
        h.fake_fs()
            .insert_files(std::iter::once((path.clone(), "".as_bytes())));
        h.stoat.active_workspace_mut().git_root = PathBuf::from("/ws");
        dispatch(&mut h.stoat, &OpenFile { path });
        h.settle();

        h.type_keys("i");
        h.type_text("\u{e9}ab");
        h.advance_clock(COMPLETION_DEBOUNCE);

        let character = |host: &Arc<stoat::host::FakeLsp>| {
            host.observed_completions()[0]
                .text_document_position
                .position
                .character
        };
        assert_eq!(character(&utf8), 4, "utf-8 counts e-acute as two");
        assert_eq!(character(&utf16), 3, "utf-16 counts it as one");
    }

    /// Two completion servers on one language, only `second` declaring `:`.
    ///
    /// This is the shape the emoji server arrives in. The language own server
    /// has no interest in the character a second server exists to answer.
    fn install_two_servers_one_declaring_colon(
        h: &mut TestHarness,
    ) -> (Arc<stoat::host::FakeLsp>, Arc<stoat::host::FakeLsp>) {
        let (first, second) = stoat::test_fixture::install_two_servers(
            h,
            ServerCapabilities {
                completion_provider: Some(CompletionOptions::default()),
                ..ServerCapabilities::default()
            },
        );
        second.set_capabilities(ServerCapabilities {
            completion_provider: Some(CompletionOptions {
                trigger_characters: Some(vec![":".to_string()]),
                ..CompletionOptions::default()
            }),
            ..ServerCapabilities::default()
        });
        (first, second)
    }

    #[test]
    fn a_secondary_servers_trigger_fires_the_immediate_path() {
        let mut h = TestHarness::with_size(80, 24);
        let (first, second) = install_two_servers_one_declaring_colon(&mut h);
        open_scratch(&mut h, "");

        h.type_keys("i");
        h.type_text(":");
        h.settle();

        assert_eq!(
            second.observed_completions().len(),
            1,
            "the server that declared the character answers it without the debounce",
        );
        assert_eq!(
            first.observed_completions().len(),
            1,
            "the fan-out still reaches every completion server",
        );
    }

    #[test]
    fn each_server_is_told_the_trigger_kind_it_declared() {
        let mut h = TestHarness::with_size(80, 24);
        let (first, second) = install_two_servers_one_declaring_colon(&mut h);
        open_scratch(&mut h, "");

        h.type_keys("i");
        h.type_text(":");
        h.settle();

        assert_eq!(
            second.observed_completions()[0].context,
            Some(LspCompletionContext {
                trigger_kind: CompletionTriggerKind::TRIGGER_CHARACTER,
                trigger_character: Some(":".to_string()),
            }),
        );
        assert_eq!(
            first.observed_completions()[0].context,
            Some(LspCompletionContext {
                trigger_kind: CompletionTriggerKind::INVOKED,
                trigger_character: None,
            }),
            "a server never told the editor about this character did not trigger on it",
        );
    }

    #[test]
    fn plain_letter_keeps_the_debounce_and_sends_invoked() {
        let mut h = TestHarness::default();
        enable_completion_with_triggers(&h, &["."]);
        open_scratch(&mut h, "");

        h.type_keys("i");
        h.type_text("f");
        h.settle();
        assert!(
            h.fake_lsp().observed_completions().is_empty(),
            "a plain letter waits out the debounce",
        );

        h.advance_clock(COMPLETION_DEBOUNCE);
        let observed = h.fake_lsp().observed_completions();
        assert_eq!(
            observed.len(),
            1,
            "the request fires after the quiet window"
        );
        assert_eq!(
            observed[0].context,
            Some(LspCompletionContext {
                trigger_kind: CompletionTriggerKind::INVOKED,
                trigger_character: None,
            }),
        );
    }

    #[test]
    fn a_modal_open_over_a_mid_word_cursor_does_not_trigger_completion() {
        let mut h = TestHarness::default();
        enable_completion(&h);
        open_scratch(&mut h, "Greeter");

        // Sit the editor cursor inside `Greeter`, then open the finder over it.
        // The finder is an insert-mode input that leaves focus on the editor, so
        // without the modal gate `trigger` would arm a completion for the word.
        h.type_keys("ll");
        h.type_keys("space p");
        h.advance_clock(COMPLETION_DEBOUNCE);
        h.settle();

        assert!(
            h.fake_lsp().observed_completions().is_empty(),
            "a modal open must not arm a completion from the editor cursor"
        );
        assert!(
            h.stoat.pending_completion.is_none(),
            "no completion popup shows beneath a modal"
        );
    }

    #[test]
    fn identifier_in_insert_mode_opens_popup_after_debounce() {
        let mut h = TestHarness::default();
        enable_completion(&h);
        open_scratch(&mut h, "");
        h.fake_lsp()
            .set_completions("/ws/buf.rs", 0, 3, &["foobar", "foobaz"]);

        h.type_keys("i");
        h.type_text("foo");
        assert!(
            h.stoat.pending_completion.is_none(),
            "popup arrives only after debounce"
        );
        h.advance_clock(COMPLETION_DEBOUNCE);

        let popup = h.stoat.pending_completion.clone().expect("popup armed");
        let got = shown(&popup);
        assert!(
            got.iter().any(|l| l == "foobar"),
            "expected foobar in {got:?}",
        );
        assert!(
            got.iter().any(|l| l == "foobaz"),
            "expected foobaz in {got:?}",
        );
    }

    /// A motion moves the cursor without touching the buffer version, so the
    /// signature dedupe would sit the event out. The popup still has to notice
    /// the cursor leaving the range it was filtered for, which is why the range
    /// check runs ahead of that dedupe.
    #[test]
    fn a_motion_out_of_range_dismisses_the_popup() {
        let mut h = TestHarness::default();
        enable_completion(&h);
        open_scratch(&mut h, "");
        h.fake_lsp()
            .set_completions("/ws/buf.rs", 0, 7, &["foobar", "foobaz"]);

        // Typed past column zero, so the prefix has somewhere to leave from.
        h.type_keys("i");
        h.type_text("bar foo");
        h.advance_clock(COMPLETION_DEBOUNCE);
        let popup = h.stoat.pending_completion.clone().expect("popup armed");
        assert!(popup.prefix_range.start > 0, "the prefix has room to leave");

        let version = |h: &mut TestHarness| {
            let (_, buffer_id) = h.stoat.focused_editor_ids().expect("focused editor");
            let ws = h.stoat.active_workspace();
            ws.buffers
                .get(buffer_id)
                .expect("buffer")
                .read()
                .expect("poisoned")
                .version()
        };
        let before = version(&mut h);

        // Arrowing back off the prefix moves the cursor and edits nothing.
        h.type_keys("left left left left");
        assert_eq!(version(&mut h), before, "a motion changes no text");
        assert!(
            h.stoat.pending_completion.is_none(),
            "the cursor left the range the popup was filtered for",
        );
    }

    #[test]
    fn a_re_query_bumps_the_generation_while_a_stable_popup_does_not() {
        let mut h = TestHarness::default();
        enable_completion(&h);
        open_scratch(&mut h, "");
        h.fake_lsp()
            .set_completions("/ws/buf.rs", 0, 3, &["foobar", "foobaz"]);

        assert_eq!(h.stoat.completion_generation, 0, "no completion armed yet");

        h.type_keys("i");
        h.type_text("foo");
        h.advance_clock(COMPLETION_DEBOUNCE);
        assert!(h.stoat.pending_completion.is_some(), "popup armed");
        assert_eq!(
            h.stoat.completion_generation, 1,
            "installing a popup bumps the generation"
        );

        // Settling with no new query leaves the popup in place, so the pool's
        // content version stays put across emits.
        h.settle();
        assert_eq!(
            h.stoat.completion_generation, 1,
            "a stable popup does not bump the generation"
        );

        // Extending the prefix re-queries and installs fresh items.
        h.fake_lsp()
            .set_completions("/ws/buf.rs", 0, 4, &["foobar"]);
        h.type_text("b");
        h.advance_clock(COMPLETION_DEBOUNCE);
        assert!(h.stoat.pending_completion.is_some(), "re-query re-armed");
        assert_eq!(
            h.stoat.completion_generation, 2,
            "a re-query bumps the generation so the pool refills"
        );
    }

    #[test]
    fn path_prefix_in_insert_opens_path_popup() {
        let mut h = TestHarness::default();
        enable_completion(&h);
        h.fake_fs().insert_file("/ws/lib.rs", b"");
        h.fake_fs().insert_file("/ws/main.rs", b"");
        let path = PathBuf::from("/ws/buf.rs");
        h.fake_fs()
            .insert_files(std::iter::once((path.clone(), b"".as_slice())));
        h.stoat.active_workspace_mut().git_root = PathBuf::from("/ws");
        dispatch(&mut h.stoat, &OpenFile { path });
        h.settle();

        h.type_keys("i");
        h.type_text("./");
        h.advance_clock(COMPLETION_DEBOUNCE);

        let popup = h
            .stoat
            .pending_completion
            .clone()
            .expect("path popup armed");
        let mut got: Vec<String> = shown(&popup)
            .into_iter()
            .filter(|l| l == "lib.rs" || l == "main.rs" || l == "buf.rs")
            .collect();
        got.sort();
        assert_eq!(got, vec!["buf.rs", "lib.rs", "main.rs"]);
        for item in popup.rows() {
            if matches!(item.label.as_str(), "lib.rs" | "main.rs" | "buf.rs") {
                assert_eq!(item.source, CompletionSource::Path);
            }
        }
    }

    /// A query reads `data/` from the workspace root and `~/` as a folder there,
    /// so a Kit file offers neither its own folder's paths nor the home
    /// folder's, which a file of code does.
    #[test]
    fn a_kit_file_offers_the_paths_its_query_reads() {
        let offered = |file: &str, typed: &str| {
            let mut h = TestHarness::default();
            h.fake_env().set("HOME", "/home/u");
            h.fake_fs().insert_file("/ws/data/root.csv", b"");
            h.fake_fs().insert_file("/ws/queries/data/folder.csv", b"");
            h.fake_fs().insert_file("/home/u/home.csv", b"");
            open_scratch_at(&mut h, file, "");
            h.stoat.active_workspace_mut().git_root = PathBuf::from("/ws");

            h.type_keys("i");
            h.type_text(typed);
            h.advance_clock(COMPLETION_DEBOUNCE);

            let popup = h.stoat.pending_completion.as_ref();
            popup.map_or(String::new(), |popup| shown(popup).join(" "))
        };

        let typed = ["from \"data/", "from \"~/"];
        assert_eq!(
            ["/ws/queries/q.kit", "/ws/queries/q.rs"]
                .map(|file| typed.map(|typed| offered(file, typed))),
            [["root.csv", ""], ["folder.csv", "home.csv"]],
        );
    }

    #[test]
    fn whitespace_context_leaves_popup_empty() {
        let mut h = TestHarness::default();
        enable_completion(&h);
        h.fake_lsp().set_completions("/ws/buf.rs", 0, 0, &["foo"]);
        open_scratch(&mut h, "");

        h.type_keys("i");
        h.type_text("   ");
        h.advance_clock(COMPLETION_DEBOUNCE);

        assert!(
            h.stoat.pending_completion.is_none(),
            "whitespace prefix should not arm the popup",
        );
    }

    #[test]
    fn leaving_insert_mode_clears_state() {
        let mut h = TestHarness::default();
        enable_completion(&h);
        open_scratch(&mut h, "");
        h.fake_lsp().set_completions("/ws/buf.rs", 0, 3, &["foo"]);

        h.type_keys("i");
        h.type_text("foo");
        h.advance_clock(COMPLETION_DEBOUNCE);
        assert!(h.stoat.pending_completion.is_some());

        // First Esc dismisses the popup but stays in insert; second
        // Esc actually exits insert mode. Trigger fires after each
        // event, sees mode != insert on the second pass, and clears
        // every completion-related field.
        h.type_keys("escape escape");
        assert_eq!(h.stoat.focused_mode(), "normal");
        assert!(h.stoat.pending_completion.is_none());
        assert!(!h.stoat.pending_completion_request.is_pending());
        assert!(h.stoat.last_completion_signature.is_none());
    }

    #[test]
    fn rapid_typing_cancels_in_flight_request() {
        let mut h = TestHarness::default();
        enable_completion(&h);
        open_scratch(&mut h, "");
        h.fake_lsp()
            .set_request_delay("textDocument/completion", Duration::from_millis(500));
        h.fake_lsp().set_completions("/ws/buf.rs", 0, 3, &["foo"]);

        h.type_keys("i");
        h.type_text("f");
        h.advance_clock(COMPLETION_DEBOUNCE);
        h.type_text("o");
        h.advance_clock(COMPLETION_DEBOUNCE);
        h.type_text("o");
        h.advance_clock(COMPLETION_DEBOUNCE);
        h.advance_clock(Duration::from_millis(500));

        let cancelled = h.fake_lsp().cancelled_requests();
        let completion_cancellations = cancelled
            .iter()
            .filter(|m| m == &"textDocument/completion")
            .count();
        assert!(
            completion_cancellations >= 2,
            "expected at least 2 cancelled completion requests, got {cancelled:?}",
        );
    }

    #[test]
    fn esc_dismisses_popup_and_leaves_insert_in_one_press() {
        let mut h = TestHarness::default();
        enable_completion(&h);
        open_scratch(&mut h, "");
        h.fake_lsp().set_completions("/ws/buf.rs", 0, 3, &["foo"]);

        h.type_keys("i");
        h.type_text("foo");
        h.advance_clock(COMPLETION_DEBOUNCE);
        assert!(h.stoat.pending_completion.is_some());

        h.type_keys("escape");
        assert!(
            h.stoat.pending_completion.is_none(),
            "one escape closes the popup"
        );
        assert!(!h.stoat.pending_completion_request.is_pending());
        assert_eq!(
            h.stoat.focused_mode(),
            "normal",
            "the same escape also leaves insert mode",
        );

        h.type_keys("i");
        h.type_text("x");
        assert!(
            h.stoat.pending_completion_request.is_pending(),
            "typing after re-entering insert arms a fresh request",
        );
    }

    /// An identifier context asks the server and the buffer both, and the scan
    /// of the second runs beside the first rather than after it has answered.
    /// Both sets still have to reach the popup.
    #[test]
    fn an_identifier_popup_carries_the_servers_items_and_the_buffers_words() {
        let mut h = TestHarness::default();
        enable_completion(&h);
        open_scratch(&mut h, "foxtrot\n");
        h.fake_lsp()
            .set_completions("/ws/buf.rs", 0, 10, &["foobar"]);

        // Typed at the end of the line, so the word already on it is a token of
        // its own for the scan to find rather than part of the prefix.
        h.type_keys("A");
        h.type_text(" fo");
        h.advance_clock(COMPLETION_DEBOUNCE);

        let popup = h.stoat.pending_completion.as_ref().expect("popup armed");
        let mut got = shown(popup);
        got.sort();
        assert_eq!(got, ["foobar", "foxtrot"]);
    }

    /// A path context lists a directory, which is filesystem IO the run loop
    /// must not do. The listing answers from the pool, and its entries still
    /// have to reach the popup.
    #[test]
    fn a_path_popup_carries_the_directory_listing() {
        let mut h = TestHarness::default();
        enable_completion(&h);
        open_scratch(&mut h, "");
        h.fake_fs().insert_files([
            (PathBuf::from("/ws/notes.md"), b"n".as_slice()),
            (PathBuf::from("/ws/other.rs"), b"o".as_slice()),
        ]);

        h.type_keys("i");
        h.type_text("./");
        h.advance_clock(COMPLETION_DEBOUNCE);

        let popup = h.stoat.pending_completion.as_ref().expect("popup armed");
        let mut got = shown(popup);
        got.sort();
        assert_eq!(
            got,
            ["buf.rs", "notes.md", "other.rs"],
            "the directory the prefix names lists into the popup",
        );
    }

    /// A refill as `ask_again` builds one: the survivors it took off the popup,
    /// then the fresh answer, ranked together.
    fn refill_of(
        survivors: Vec<CompletionItem>,
        fresh: Vec<CompletionItem>,
        generation: u64,
    ) -> Refill {
        let count = survivors.len();
        let mut items = survivors;
        items.extend(fresh);
        let matches = rank_by_prefix(&items, "app");
        Refill {
            items,
            matches,
            survivors: count,
            prefix: "app".to_string(),
            prefix_range: 0..3,
            incomplete: Vec::new(),
            generation,
        }
    }

    /// The merge and its order come off the pool, so the popup takes the whole
    /// list as it arrives.
    #[test]
    fn a_landed_re_ask_installs_the_list_it_was_given() {
        let mut h = TestHarness::default();
        h.stoat.pending_completion = Some(popup_over(vec![word("appleseed")], "app"));
        let generation = h.stoat.completion_generation;

        install_refill(
            &mut h.stoat,
            refill_of(
                vec![word("appleseed")],
                vec![served("append", None, None)],
                generation,
            ),
        );

        let popup = h
            .stoat
            .pending_completion
            .as_ref()
            .expect("popup installed");
        let mut got = shown(popup);
        got.sort();
        assert_eq!(
            got,
            ["append", "appleseed"],
            "the survivor and the fresh answer both show",
        );
    }

    /// Accepting or dismissing while the re-ask is in flight takes the popup
    /// down, and merging must not put back what it was holding.
    #[test]
    fn a_re_ask_landing_on_a_dismissed_popup_installs_the_fresh_items_alone() {
        let mut h = TestHarness::default();
        assert!(h.stoat.pending_completion.is_none(), "nothing is open");
        let generation = h.stoat.completion_generation;

        install_refill(
            &mut h.stoat,
            refill_of(
                vec![word("appleseed")],
                vec![served("append", None, None)],
                generation,
            ),
        );

        let popup = h
            .stoat
            .pending_completion
            .as_ref()
            .expect("popup installed");
        assert_eq!(shown(popup), ["append"]);
    }

    /// A popup installed while the re-ask was in flight holds items the
    /// survivors were never part of, so they go the way a dismissal's do.
    #[test]
    fn a_re_ask_landing_on_a_replaced_popup_installs_the_fresh_items_alone() {
        let mut h = TestHarness::default();
        h.stoat.pending_completion = Some(popup_over(vec![word("zebra")], "app"));
        let generation = h.stoat.completion_generation.wrapping_sub(1);

        install_refill(
            &mut h.stoat,
            refill_of(
                vec![word("appleseed")],
                vec![served("append", None, None)],
                generation,
            ),
        );

        let popup = h
            .stoat
            .pending_completion
            .as_ref()
            .expect("popup installed");
        assert_eq!(shown(popup), ["append"]);
    }

    /// A popup open over `foo`, from a server that answered completely.
    fn popup_over_foo(h: &mut TestHarness) -> usize {
        enable_completion(h);
        open_scratch(h, "");
        h.fake_lsp()
            .set_completions("/ws/buf.rs", 0, 3, &["foobar", "foobaz", "fooqux"]);

        h.type_keys("i");
        h.type_text("foo");
        h.advance_clock(COMPLETION_DEBOUNCE);
        assert!(
            h.stoat.pending_completion.is_some(),
            "the session has to be open for typing on to refine anything"
        );

        h.fake_lsp().observed_completions().len()
    }

    #[test]
    fn typing_on_narrows_the_popup_without_asking_again() {
        let mut h = TestHarness::default();
        let asked = popup_over_foo(&mut h);

        h.type_text("b");

        let popup = h
            .stoat
            .pending_completion
            .clone()
            .expect("the popup survives the keystroke");
        assert_eq!(
            shown(&popup),
            ["foobar", "foobaz"],
            "the rows the longer prefix cannot match are gone"
        );
        assert_eq!(
            h.fake_lsp().observed_completions().len(),
            asked,
            "and the server was not asked again"
        );
    }

    /// A keystroke over an open popup rewrites which rows it shows. The items
    /// themselves are what a large answer makes expensive to move, and nothing
    /// about them changed, so the narrowed popup holds the same list.
    #[test]
    fn narrowing_leaves_the_item_list_where_it_is() {
        let mut h = TestHarness::default();
        popup_over_foo(&mut h);

        let before = h
            .stoat
            .pending_completion
            .as_ref()
            .expect("the popup is open")
            .items
            .clone();

        h.type_text("b");

        let popup = h
            .stoat
            .pending_completion
            .as_ref()
            .expect("the popup survives the keystroke");
        assert!(
            Arc::ptr_eq(&before, &popup.items),
            "the same items answer the longer prefix",
        );
        assert!(
            popup.matches.len() < before.len(),
            "and the narrowing happened in the index",
        );
    }

    /// Type `text` without the harness's render.
    ///
    /// The render drives the pumps, which lands a narrow inside the keystroke
    /// that armed it. These tests are about the window before it lands, so they
    /// drive the key alone.
    fn type_unrendered(h: &mut TestHarness, text: &str) {
        for ch in text.chars() {
            press_unrendered(h, KeyCode::Char(ch));
        }
    }

    /// Press `code` with no modifier and no render after it, as
    /// [`type_unrendered`] types.
    fn press_unrendered(h: &mut TestHarness, code: KeyCode) {
        let _ = h
            .stoat
            .update(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    /// A popup large enough that its narrow goes to the blocking pool.
    ///
    /// One row per label, `NARROW_INLINE_MAX` of them plus the two the tests
    /// look for, so the narrow is over the threshold whichever way it lands.
    fn large_popup(h: &mut TestHarness) {
        enable_completion(h);
        open_scratch(h, "");

        let mut labels: Vec<String> = (0..NARROW_INLINE_MAX)
            .map(|i| format!("foo_filler_{i:04}"))
            .collect();
        labels.push("foobar".into());
        labels.push("foobaz".into());
        let borrowed: Vec<&str> = labels.iter().map(String::as_str).collect();
        h.fake_lsp().set_completions("/ws/buf.rs", 0, 3, &borrowed);

        h.type_keys("i");
        h.type_text("foo");
        h.advance_clock(COMPLETION_DEBOUNCE);
        assert!(
            h.stoat.pending_completion.as_ref().expect("popup").len() > NARROW_INLINE_MAX,
            "the fixture has to reach the off-thread branch",
        );
    }

    /// The Backspace asks the server again, and the popup keeps its rows until
    /// the answer lands. Tab takes one of those rows, whatever the narrow for the
    /// deleted letter would leave of them.
    #[test]
    fn a_backspace_drops_a_narrow_that_has_not_landed() {
        let mut h = TestHarness::default();
        large_popup(&mut h);

        type_unrendered(&mut h, "b");
        press_unrendered(&mut h, KeyCode::Backspace);
        press_unrendered(&mut h, KeyCode::Tab);

        let popup = h.stoat.pending_completion.as_ref().expect("popup");
        let text = h.buffer_text_at(&PathBuf::from("/ws/buf.rs"));
        assert_eq!(
            (popup.len(), text.as_str()),
            (NARROW_INLINE_MAX + 2, "foo_filler_0000"),
            "tab should take the first row on the screen"
        );
    }

    /// A narrow scored against a popup that has since been replaced names rows
    /// of an item list that is no longer there. Installing it pins the popup to
    /// whatever now sits at those positions.
    #[test]
    fn a_narrow_from_a_replaced_popup_is_dropped() {
        let mut h = TestHarness::default();
        large_popup(&mut h);

        type_unrendered(&mut h, "b");
        assert!(
            h.stoat.pending_completion_request.is_pending(),
            "the narrow is in flight",
        );

        // Run the pool job and the task around it, so what is left is a landed
        // answer nobody has installed yet.
        for _ in 0..8 {
            h.tick();
        }

        // Stands in for something else installing, which is the only thing that
        // moves this counter.
        h.stoat.completion_generation = h.stoat.completion_generation.wrapping_add(1);
        let generation = h.stoat.completion_generation;
        let rows_before = h.stoat.pending_completion.as_ref().expect("popup").len();

        let changed = pump(&mut h.stoat);

        assert!(!changed, "the stale narrow installs nothing");
        assert_eq!(
            (
                h.stoat.completion_generation,
                h.stoat.pending_completion.as_ref().expect("popup").len()
            ),
            (generation, rows_before),
            "and leaves the popup it landed on alone",
        );
    }

    /// Tab inside the window a pooled narrow runs in selects from the rows the
    /// narrow is about to show, not the ones it replaces, so the accept takes a
    /// narrowed row.
    #[test]
    fn tab_during_a_narrow_selects_a_narrowed_row() {
        let mut h = TestHarness::default();
        large_popup(&mut h);

        type_unrendered(&mut h, "bar");
        assert!(
            h.stoat.pending_completion_request.is_pending(),
            "the narrow is in flight when Tab arrives",
        );

        press_unrendered(&mut h, KeyCode::Tab);
        let accepted = stoat::completion::accept::execute(&mut h.stoat);
        assert!(
            matches!(accepted, stoat::app::UpdateEffect::Redraw),
            "the accept landed",
        );

        assert_eq!(
            h.stoat
                .active_workspace()
                .buffers
                .get(
                    h.stoat
                        .active_workspace()
                        .buffers
                        .id_for_path(&PathBuf::from("/ws/buf.rs"))
                        .expect("the buffer is open")
                )
                .expect("buffer")
                .read()
                .expect("buffer lock")
                .rope()
                .to_string(),
            "foobar",
            "the narrowed first row is what Tab selected",
        );
    }

    /// Typing past what any item answers closes the popup rather than leaving
    /// an empty one open. The items are all still there, so the rows it shows
    /// are what says whether it has anything to say.
    #[test]
    fn narrowing_to_nothing_closes_the_popup() {
        let mut h = TestHarness::default();
        popup_over_foo(&mut h);

        h.type_text("zzz");

        assert!(
            h.stoat.pending_completion.is_none(),
            "no item answers the longer prefix",
        );
    }

    #[test]
    fn typing_on_narrows_within_the_keystroke() {
        let mut h = TestHarness::default();
        popup_over_foo(&mut h);

        h.type_text("bar");
        let popup = h.stoat.pending_completion.clone().expect("popup");

        assert_eq!(
            shown(&popup),
            ["foobar"],
            "narrowed before any debounce could have elapsed"
        );
    }

    #[test]
    fn deleting_back_asks_again() {
        let mut h = TestHarness::default();
        let asked = popup_over_foo(&mut h);
        h.fake_lsp()
            .set_completions("/ws/buf.rs", 0, 2, &["fizz", "foobar"]);

        h.type_keys("backspace");
        h.advance_clock(COMPLETION_DEBOUNCE);

        assert!(
            h.fake_lsp().observed_completions().len() > asked,
            "a shorter prefix can match items the longer one never fetched"
        );
    }

    /// The popup outlives the Backspace, and typing on outgrows it with another
    /// text than it was asked for.
    #[test]
    fn a_text_that_diverged_from_the_popups_asks_again() {
        for (typed, then, labels, shown) in [
            ("foo", "xy", ["foo", "foxy"], "0: foxy foo"),
            ("my-", "xc", ["my-color", "myxcot"], "0: myxcot my-color"),
        ] {
            let mut h = TestHarness::default();
            enable_completion_with_triggers(&h, &["-"]);
            open_scratch(&mut h, "");
            offer(&h, &labels, true);
            popups_after_each_key(&mut h, typed);

            press_unrendered(&mut h, KeyCode::Backspace);
            type_unrendered(&mut h, then);
            let outgrown = popup_text(&h);
            h.advance_clock(COMPLETION_DEBOUNCE);

            assert_eq!([outgrown.as_str(), &popup_text(&h)], ["", shown]);
        }
    }

    /// The popup as the offset that it stands at and its rows, or an empty text
    /// where none is open.
    fn popup_text(h: &TestHarness) -> String {
        let popup = h.stoat.pending_completion.as_ref();
        popup.map_or_else(String::new, |popup| {
            format!("{}: {}", popup.anchor_offset, shown(popup).join(" "))
        })
    }

    /// The [`popup_text`] a debounce after each key of `typed`, in insert mode.
    fn popups_after_each_key(h: &mut TestHarness, typed: &str) -> Vec<String> {
        h.type_keys("i");
        let after = |key: char| {
            h.type_text(&key.to_string());
            h.advance_clock(COMPLETION_DEBOUNCE);
            h.settle();
            popup_text(h)
        };
        typed.chars().map(after).collect()
    }

    /// Have the server offer `labels` at the first nine columns of the first
    /// line, over all the text in front of the cursor where `whole` is set and
    /// with no edit of its own otherwise.
    fn offer(h: &TestHarness, labels: &[&str], whole: bool) {
        for column in 1..=9 {
            let line = Range::new(Position::new(0, 0), Position::new(0, column));
            let item = |label: &&str| LspCompletionItem {
                label: label.to_string(),
                text_edit: whole
                    .then(|| CompletionTextEdit::Edit(TextEdit::new(line, label.to_string()))),
                ..LspCompletionItem::default()
            };
            let items = labels.iter().map(item).collect();
            h.fake_lsp()
                .set_completion_items("/ws/buf.rs", 0, column, items);
        }
    }

    #[test]
    fn a_name_typed_behind_a_dot_narrows_the_open_popup() {
        let mut h = TestHarness::default();
        enable_completion_with_triggers(&h, &["."]);
        open_scratch(&mut h, "");
        h.fake_lsp()
            .set_completions("/ws/buf.rs", 0, 2, &["carrot", "bar", "baz"]);

        assert_eq!(
            popups_after_each_key(&mut h, "x.bar"),
            [
                "",
                "2: carrot bar baz",
                "2: bar baz",
                "2: bar baz",
                "2: bar"
            ],
        );
    }

    #[test]
    fn a_server_item_accepted_behind_a_dot_keeps_the_text_in_front_of_it() {
        for text in ["x.", "n/x."] {
            let mut h = TestHarness::default();
            enable_completion_with_triggers(&h, &["."]);
            let path = open_scratch(&mut h, "");
            offer(&h, &["bar"], false);

            popups_after_each_key(&mut h, text);
            h.type_keys("tab");

            assert_eq!(h.buffer_text_at(&path), format!("{text}bar"));
        }
    }

    /// The answer to the `.` is still on its way when the next letter comes, and
    /// the request for that letter takes its place.
    #[test]
    fn a_letter_typed_ahead_of_the_member_list_asks_for_it() {
        let mut h = TestHarness::default();
        enable_completion_with_triggers(&h, &["."]);
        open_scratch(&mut h, "");
        offer(&h, &["foo", "bar", "baz"], false);
        assert_eq!(popups_after_each_key(&mut h, "foo")[2], "0: foo");

        type_unrendered(&mut h, ".b");
        h.advance_clock(COMPLETION_DEBOUNCE);

        assert_eq!(popup_text(&h), "4: bar baz foo");
    }

    /// The cursors in front of the newest one type and delete along, which moves
    /// the newest one's text.
    #[test]
    fn a_popup_follows_its_text_while_several_cursors_type() {
        let mut h = TestHarness::default();
        enable_completion(&h);
        open_scratch(&mut h, "\n\n\n");
        h.fake_lsp()
            .set_completions("/ws/buf.rs", 2, 1, &["foobar", "foobaz", "fig"]);
        h.type_keys("2 C i f");
        h.advance_clock(COMPLETION_DEBOUNCE);

        let popups = ["o", "o", "backspace"].map(|key| {
            h.type_keys(key);
            popup_text(&h)
        });

        assert_eq!(
            popups,
            ["6: foobar foobaz", "8: foobar foobaz", "6: foobar foobaz"],
        );
    }

    /// Both editors are in insert mode. The one on the left has letters typed
    /// ahead of the place where the popup stands in the other text.
    #[test]
    fn a_popup_does_not_follow_the_focus_into_another_buffer() {
        let mut h = TestHarness::default();
        enable_completion(&h);
        open_scratch_at(&mut h, "/ws/left.rs", "\n\n");
        dispatch(&mut h.stoat, &SplitRight);
        open_scratch(&mut h, "\n\n");
        h.fake_lsp()
            .set_completions("/ws/buf.rs", 1, 1, &["foobar"]);

        dispatch(&mut h.stoat, &FocusLeft);
        h.type_keys("j i f up a b down end");
        dispatch(&mut h.stoat, &FocusRight);
        h.type_keys("j i f");
        h.advance_clock(COMPLETION_DEBOUNCE);
        let open = popup_text(&h);

        dispatch(&mut h.stoat, &FocusLeft);
        h.stoat.update(Event::FocusGained);

        assert_eq!([open.as_str(), &popup_text(&h)], ["1: foobar", ""]);
    }

    #[test]
    fn a_trigger_character_no_row_holds_closes_the_popup_ahead_of_the_answer() {
        let mut h = TestHarness::default();
        enable_completion_with_triggers(&h, &["."]);
        let path = open_scratch(&mut h, "");
        offer(&h, &["foobar"], false);
        assert_eq!(popups_after_each_key(&mut h, "foo")[2], "0: foobar");

        type_unrendered(&mut h, ".");
        assert_eq!(popup_text(&h), "");

        press_unrendered(&mut h, KeyCode::Tab);
        assert_eq!(h.buffer_text_at(&path), "foo.");
    }

    #[test]
    fn a_trigger_character_in_a_name_narrows_the_popup_ahead_of_the_answer() {
        for stops_early in [false, true] {
            let mut h = TestHarness::default();
            enable_completion_with_triggers(&h, &["-"]);
            open_scratch(&mut h, "");
            offer(&h, &["my-color", "myth"], true);
            if stops_early {
                h.fake_lsp().set_completions_incomplete("/ws/buf.rs", 0, 2);
            }
            h.type_keys("i m y");
            h.advance_clock(COMPLETION_DEBOUNCE);

            type_unrendered(&mut h, "-");
            let narrowed = popup_text(&h);
            h.settle();

            assert_eq!(
                [narrowed.as_str(), &popup_text(&h)],
                ["0: my-color", "0: my-color myth"],
            );
        }
    }

    /// A server can declare letters, and the narrow of a large list then gives
    /// way to the request for the letter.
    #[test]
    fn a_trigger_letter_over_a_large_popup_asks_at_once_and_tab_does_not_wait() {
        for (tab, text) in [(false, "foob"), (true, "foobar")] {
            let mut h = TestHarness::default();
            large_popup(&mut h);
            enable_completion_with_triggers(&h, &["b"]);
            let asked = h.fake_lsp().observed_completions().len();

            type_unrendered(&mut h, "b");
            if tab {
                press_unrendered(&mut h, KeyCode::Tab);
            }
            h.settle();

            let asked = h.fake_lsp().observed_completions().len() - asked;
            let buffer = h.buffer_text_at(&PathBuf::from("/ws/buf.rs"));
            assert_eq!((asked, buffer.as_str()), (1, text));
        }
    }

    #[test]
    fn a_dashed_name_narrows_by_all_the_text_an_item_replaces() {
        let mut h = TestHarness::default();
        enable_completion_with_triggers(&h, &["-"]);
        open_scratch(&mut h, "");
        offer(&h, &["cyan", "my-color", "my-size"], true);

        assert_eq!(
            popups_after_each_key(&mut h, "my-c"),
            [
                "0: my-color my-size cyan",
                "0: my-color my-size",
                "0: my-color my-size cyan",
                "0: my-color",
            ],
        );
    }

    /// Without an edit, the server leaves it to the editor which text a name
    /// replaces.
    #[test]
    fn a_name_of_two_words_without_an_edit_keeps_its_popup_and_is_replaced_whole() {
        let all = "0: map map-indexed max";
        let narrowed = [all, all, "0: map map-indexed"];
        for (stops_early, first_word, second_word) in [
            (false, narrowed, "0: map-indexed"),
            (true, [all; 3], "0: map-indexed map max"),
        ] {
            let mut h = TestHarness::default();
            enable_completion(&h);
            let path = open_scratch(&mut h, "");
            offer(&h, &["map", "map-indexed", "max"], false);
            for column in (1..=9).filter(|_| stops_early) {
                h.fake_lsp()
                    .set_completions_incomplete("/ws/buf.rs", 0, column);
            }

            let popups = popups_after_each_key(&mut h, "map-in");
            assert_eq!(popups[..3], first_word);
            assert_eq!(popups[3..], [second_word; 3]);

            h.type_keys("tab");
            assert_eq!(h.buffer_text_at(&path), "map-indexed");
        }
    }

    #[test]
    fn a_word_behind_a_minus_is_asked_for_on_its_own() {
        for (stops_early, first_word, last) in [
            (false, "0: foo", "4: bar baz"),
            (true, "0: foo bar baz", "4: bar baz foo"),
        ] {
            let mut h = TestHarness::default();
            enable_completion(&h);
            let path = open_scratch(&mut h, "");
            offer(&h, &["foo", "bar", "baz"], false);
            for column in (1..=9).filter(|_| stops_early) {
                h.fake_lsp()
                    .set_completions_incomplete("/ws/buf.rs", 0, column);
            }

            assert_eq!(
                popups_after_each_key(&mut h, "foo-ba"),
                [
                    "0: foo bar baz",
                    first_word,
                    first_word,
                    "",
                    "4: bar baz foo",
                    last
                ],
            );

            h.type_keys("tab");
            assert_eq!(h.buffer_text_at(&path), "foo-bar");
        }
    }

    #[test]
    fn a_word_behind_a_minus_is_asked_for_over_a_long_list() {
        let mut h = TestHarness::default();
        large_popup(&mut h);
        h.fake_lsp().set_completions("/ws/buf.rs", 0, 5, &["bar"]);

        type_unrendered(&mut h, "-b");
        h.advance_clock(COMPLETION_DEBOUNCE);

        assert_eq!(popup_text(&h), "4: bar");
    }

    /// One server answered in full, so only the other is asked again for the
    /// second word of the name.
    #[test]
    fn a_re_ask_in_the_middle_of_a_name_keeps_what_the_other_server_offered() {
        let mut h = TestHarness::default();
        let [full, early] = ["full", "early"].map(|name| h.install_lsp_server("rust", name));
        for host in [&full, &early] {
            host.set_capabilities(ServerCapabilities {
                completion_provider: Some(CompletionOptions::default()),
                ..ServerCapabilities::default()
            });
        }
        full.set_completions("/ws/buf.rs", 0, 3, &["map-indexed"]);
        for column in 3..=5 {
            early.set_completions("/ws/buf.rs", 0, column, &["mapper"]);
            early.set_completions_incomplete("/ws/buf.rs", 0, column);
        }
        open_scratch(&mut h, "");

        assert_eq!(
            popups_after_each_key(&mut h, "map-i")[2..],
            [
                "0: map-indexed mapper",
                "0: map-indexed mapper",
                "0: map-indexed mapper"
            ],
        );
    }

    #[test]
    fn a_path_popup_follows_every_letter_of_the_name() {
        let mut h = TestHarness::default();
        for name in ["bar.txt", "bat-x.txt", "carrot.txt"] {
            h.fake_fs()
                .insert_file(PathBuf::from("/ws/sub").join(name), b"");
        }
        open_scratch(&mut h, "");

        assert_eq!(
            popups_after_each_key(&mut h, "sub/BAT-x.")[3..],
            [
                "4: bar.txt bat-x.txt carrot.txt",
                "4: bar.txt bat-x.txt",
                "4: bar.txt bat-x.txt",
                "4: bat-x.txt bar.txt",
                "4: bat-x.txt",
                "4: bat-x.txt",
                "4: bat-x.txt",
            ],
        );
    }

    #[test]
    fn a_name_asked_for_in_its_middle_is_matched_whole() {
        let mut h = TestHarness::default();
        enable_completion(&h);
        h.fake_fs().insert_file("/ws/a/bat-x.txt", b"");
        let path = open_scratch(&mut h, "");
        offer(&h, &["index", "map-indexed"], false);
        h.type_keys("i");

        let mut asked = |text: &str| {
            h.type_text(text);
            h.advance_clock(COMPLETION_DEBOUNCE);
            let popup = popup_text(&h);
            h.type_keys("tab enter");
            format!("{popup} > {}", h.buffer_text_at(&path))
        };
        assert_eq!(
            [asked("map-in"), asked(" a/BAT-x")],
            [
                "0: map-indexed index > map-indexed",
                "14: bat-x.txt > map-indexed a/bat-x.txt",
            ],
        );
    }

    /// `cyan` replaces the last word alone and `my-color` all of the name.
    #[test]
    fn the_popup_stands_still_while_the_cursor_is_in_the_name() {
        let after_each = |keys: [&str; 3]| {
            let mut h = TestHarness::default();
            enable_completion_with_triggers(&h, &["-"]);
            let path = open_scratch(&mut h, "");
            offer(&h, &["my-color", "cyan"], false);
            h.type_keys("i");
            h.type_text("my-c");
            h.advance_clock(COMPLETION_DEBOUNCE);
            keys.map(|key| {
                h.type_keys(key);
                format!("{} {}", h.buffer_text_at(&path), popup_text(&h))
            })
        };

        let rows = "0: my-color cyan";
        assert_eq!(
            after_each(["tab", "tab", "tab"]),
            ["my-color", "my-cyan", "my-color"].map(|text| format!("{text} {rows}")),
        );
        assert_eq!(
            after_each(["left", "left", "left"]),
            ["my-c"; 3].map(|text| format!("{text} {rows}")),
        );
        assert_eq!(
            after_each(["backspace", "backspace", "backspace"]),
            ["my-", "my", "m"].map(|text| format!("{text} {rows}")),
        );
    }

    #[test]
    fn a_trigger_character_asks_again_even_though_the_prefix_grew() {
        // A dot is both a trigger character and a prefix character, so typing
        // one extends the prefix and would otherwise be narrowed from what is
        // held, leaving the server that asked to answer it unasked.
        let mut h = TestHarness::default();
        enable_completion_with_triggers(&h, &["."]);
        open_scratch(&mut h, "");
        h.fake_lsp()
            .set_completions("/ws/buf.rs", 0, 3, &["foobar", "foobaz"]);

        h.type_keys("i");
        h.type_text("foo");
        h.advance_clock(COMPLETION_DEBOUNCE);
        let asked = h.fake_lsp().observed_completions().len();

        h.type_text(".");
        h.settle();

        assert!(
            h.fake_lsp().observed_completions().len() > asked,
            "the server declared the character its own, so it answers it"
        );
    }

    #[test]
    fn a_server_that_stopped_early_is_asked_again() {
        let mut h = TestHarness::default();
        enable_completion(&h);
        open_scratch(&mut h, "");
        h.fake_lsp()
            .set_completions("/ws/buf.rs", 0, 3, &["foobar"]);
        h.fake_lsp().set_completions_incomplete("/ws/buf.rs", 0, 3);
        h.fake_lsp()
            .set_completions("/ws/buf.rs", 0, 4, &["foobarred"]);

        h.type_keys("i");
        h.type_text("foo");
        h.advance_clock(COMPLETION_DEBOUNCE);
        let asked = h.fake_lsp().observed_completions().len();

        h.type_text("b");
        h.advance_clock(COMPLETION_DEBOUNCE);

        assert!(
            h.fake_lsp().observed_completions().len() > asked,
            "the server said it had more to say, so it is asked rather than narrowed"
        );
        let popup = h.stoat.pending_completion.clone().expect("popup");
        assert!(
            shown(&popup).contains(&"foobarred".to_string()),
            "and what it then offered is shown: {:?}",
            shown(&popup)
        );
    }

    #[test]
    fn a_re_ask_says_it_is_refining_an_incomplete_list() {
        let mut h = TestHarness::default();
        enable_completion(&h);
        open_scratch(&mut h, "");
        h.fake_lsp()
            .set_completions("/ws/buf.rs", 0, 3, &["foobar"]);
        h.fake_lsp().set_completions_incomplete("/ws/buf.rs", 0, 3);
        h.fake_lsp()
            .set_completions("/ws/buf.rs", 0, 4, &["foobarred"]);

        h.type_keys("i");
        h.type_text("foo");
        h.advance_clock(COMPLETION_DEBOUNCE);
        let asked = h.fake_lsp().observed_completions().len();

        h.type_text("b");
        h.advance_clock(COMPLETION_DEBOUNCE);

        assert_eq!(
            h.fake_lsp().observed_completions()[asked].context,
            Some(LspCompletionContext {
                trigger_kind: CompletionTriggerKind::TRIGGER_FOR_INCOMPLETE_COMPLETIONS,
                trigger_character: None,
            }),
            "a server narrowing its own unfinished list is told that is what this is",
        );
    }

    /// A re-ask asks one server again and leaves every other source alone, so
    /// what the popup holds from elsewhere lands with the answer. The re-asked
    /// server's own earlier items give way to its new ones.
    #[test]
    fn a_re_ask_lands_with_the_rows_the_popup_held() {
        let mut h = TestHarness::default();
        enable_completion(&h);
        open_scratch(&mut h, "appleseed\n\n");
        h.fake_lsp()
            .set_completions("/ws/buf.rs", 1, 3, &["apply_theme"]);
        h.fake_lsp().set_completions_incomplete("/ws/buf.rs", 1, 3);
        h.fake_lsp()
            .set_completions("/ws/buf.rs", 1, 4, &["apples"]);

        h.type_keys("j");
        h.type_keys("i");
        h.type_text("app");
        h.advance_clock(COMPLETION_DEBOUNCE);

        h.type_text("l");
        h.advance_clock(COMPLETION_DEBOUNCE);

        let popup = h.stoat.pending_completion.clone().expect("popup");
        let mut got = shown(&popup);
        got.sort();
        assert_eq!(
            got,
            ["apples", "appleseed"],
            "the word the buffer offers survives beside the fresh answer, and \
             the re-asked server's earlier item goes",
        );
    }

    /// The rows of that server go with it, and what is left is all there is.
    #[test]
    fn a_popup_outlives_the_server_that_stopped_early() {
        let mut h = TestHarness::default();
        open_scratch(&mut h, "");
        h.type_keys("i");
        h.type_text("app");
        h.stoat.pending_completion = Some(CompletionPopup {
            incomplete: vec!["test".into()],
            ..popup_over(vec![word("appleseed"), served("apply", None, None)], "app")
        });

        h.type_text("l");

        let popup = h.stoat.pending_completion.as_ref().expect("popup");
        assert_eq!(
            (popup_text(&h), popup.incomplete.as_slice()),
            ("0: appleseed".to_string(), [].as_slice()),
        );
    }

    /// Re-asking a server replaces the popup only when its answer lands, a
    /// debounce later, so refining has to leave the old one standing rather
    /// than taking it. Taking it blanks the popup for that window, and servers
    /// mark their lists incomplete routinely enough for that to be most
    /// keystrokes.
    ///
    /// What it shows through that window is what the reader has typed toward.
    /// The rows the ask went out on answer a shorter prefix than the cursor
    /// sits at by the time the answer lands.
    #[test]
    fn re_asking_a_server_narrows_the_popup_while_it_answers() {
        let mut h = TestHarness::default();
        enable_completion(&h);
        open_scratch(&mut h, "");
        h.fake_lsp()
            .set_completions("/ws/buf.rs", 0, 3, &["foobar", "foxtrot"]);
        h.fake_lsp().set_completions_incomplete("/ws/buf.rs", 0, 3);
        h.fake_lsp()
            .set_completions("/ws/buf.rs", 0, 4, &["foobarred"]);

        h.type_keys("i");
        h.type_text("foo");
        h.advance_clock(COMPLETION_DEBOUNCE);
        let popup = h.stoat.pending_completion.as_ref().expect("popup");
        let mut got = shown(popup);
        got.sort();
        assert_eq!(
            got,
            ["foobar", "foxtrot"],
            "both rows answer the prefix the server was asked for",
        );

        h.type_text("b");
        let popup = h
            .stoat
            .pending_completion
            .as_ref()
            .expect("the popup holds while the re-query is in flight");
        assert_eq!(
            (
                shown(popup),
                popup.prefix.as_str(),
                popup.prefix_range.clone()
            ),
            (vec!["foobar".to_string()], "foob", 0..4),
            "and shows the row the grown prefix matches, over the span the reader \
             typed, rather than the pair fetched for the shorter one",
        );
    }

    /// A row accepted inside a re-ask window replaces the text the reader has
    /// typed, not the shorter prefix the ask went out on. The popup's range is
    /// what acceptance replaces, so a stale one leaves the keystrokes since
    /// behind the accepted row.
    #[test]
    fn accepting_during_a_re_ask_replaces_what_was_typed() {
        let mut h = TestHarness::default();
        enable_completion(&h);
        open_scratch(&mut h, "");
        h.fake_lsp()
            .set_completions("/ws/buf.rs", 0, 3, &["foobar", "foxtrot"]);
        h.fake_lsp().set_completions_incomplete("/ws/buf.rs", 0, 3);

        h.type_keys("i");
        h.type_text("foo");
        h.advance_clock(COMPLETION_DEBOUNCE);
        h.type_text("b");
        assert!(
            h.stoat.pending_completion_request.is_pending(),
            "the re-ask is in flight when Tab arrives",
        );
        h.type_keys("tab");

        stoat::completion::accept::execute(&mut h.stoat);

        assert_eq!(
            h.stoat
                .active_workspace()
                .buffers
                .get(
                    h.stoat
                        .active_workspace()
                        .buffers
                        .id_for_path(&PathBuf::from("/ws/buf.rs"))
                        .expect("the buffer is open")
                )
                .expect("buffer")
                .read()
                .expect("buffer lock")
                .rope()
                .to_string(),
            "foobar",
            "the row lands over every character the prefix covers",
        );
    }

    #[test]
    fn the_installed_popup_is_already_ranked() {
        let mut h = TestHarness::default();
        enable_completion(&h);
        open_scratch(&mut h, "");

        // Offered worst-first, so arrival order and ranked order disagree.
        h.fake_lsp()
            .set_completions("/ws/buf.rs", 0, 3, &["f_o_o_bar", "foobar"]);

        h.type_keys("i");
        h.type_text("foo");
        h.advance_clock(COMPLETION_DEBOUNCE);

        let popup = h.stoat.pending_completion.clone().expect("popup armed");
        let got = shown(&popup);
        let contiguous = got
            .iter()
            .position(|l| l == "foobar")
            .expect("the contiguous match is offered");
        let scattered = got
            .iter()
            .position(|l| l == "f_o_o_bar")
            .expect("the scattered match is offered");

        assert!(
            contiguous < scattered,
            "the popup is ranked where it is installed rather than left in arrival order: {got:?}"
        );
    }
}
