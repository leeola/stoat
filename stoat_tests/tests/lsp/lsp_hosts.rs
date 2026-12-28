use lsp_types::{
    FoldingRangeProviderCapability, NumberOrString, SemanticTokensFullOptions,
    SemanticTokensOptions, ServerCapabilities,
    request::{FoldingRangeRequest, Request, SemanticTokensFullRequest},
};
use std::{sync::Arc, time::Duration};
use stoat::{
    EventLoop,
    host::{FakeLsp, lsp::IncomingRequest},
    lsp::{hosts::shutdown_lsp, registry::LspRegistry},
    test_fixture::{install_two_servers, open_buffer, seed},
    test_harness::TestHarness,
};

/// Say what `server` offers, and have it hold each request for that so that
/// [`asked`] counts them.
fn offer(server: &FakeLsp, tokens: bool, folds: bool) {
    let tokens = SemanticTokensOptions {
        full: Some(SemanticTokensFullOptions::Bool(tokens)),
        ..Default::default()
    };
    server.set_capabilities(ServerCapabilities {
        semantic_tokens_provider: Some(tokens.into()),
        folding_range_provider: Some(FoldingRangeProviderCapability::Simple(folds)),
        ..Default::default()
    });
    server.set_pending_mode::<SemanticTokensFullRequest>(true);
    server.set_pending_mode::<FoldingRangeRequest>(true);
}

/// How many times `server` was asked for tokens and for folds.
fn asked(server: &FakeLsp) -> [usize; 2] {
    [
        SemanticTokensFullRequest::METHOD,
        FoldingRangeRequest::METHOD,
    ]
    .map(|method| server.pending_count(method))
}

/// Open the file `name` and let the requests about it go out.
fn open(h: &mut TestHarness, name: &str) {
    let path = seed(h, &[(name, "fn a() {\n}\n")]).join(name);
    open_buffer(h, path);
    h.type_keys("escape");
    h.advance_clock(Duration::from_millis(550));
}

/// Two servers of a language can offer the same. The one that is listed first
/// answers, and the other is not asked.
#[test]
fn the_first_of_two_servers_gives_tokens_and_folds() {
    let mut h = TestHarness::with_size(40, 8);
    let (first, second) = install_two_servers(&mut h, ServerCapabilities::default());
    offer(&first, true, true);
    offer(&second, true, true);
    open(&mut h, "a.rs");

    assert_eq!([asked(&first), asked(&second)], [[1, 1], [0, 0]]);
}

/// A server is told only of the files of its own language, so it knows nothing
/// of any other file.
#[test]
fn a_file_asks_only_the_servers_of_its_language() {
    let asked_for = |name| {
        let mut h = TestHarness::with_size(40, 8);
        h.allow_host_swap();
        let server = Arc::new(FakeLsp::new());
        offer(&server, true, true);
        h.stoat.lsp_registry = LspRegistry::new();
        h.stoat.lsp_registry.insert("ra".into(), server.clone());
        h.stoat
            .lsp_registry
            .set_language("rust".into(), "ra".into());

        open(&mut h, name);
        asked(&server)
    };

    assert_eq!(
        ["a.rs", "a.md", "a.txt"].map(asked_for),
        [[1, 1], [0, 0], [0, 0]]
    );
}

/// The tokens and the folds of a file can come from two servers. Each says for
/// itself that its project has moved on.
#[test]
fn a_refresh_asks_again_for_what_its_server_gives() {
    let mut h = TestHarness::with_size(40, 8);
    let (tokens, folds) = install_two_servers(&mut h, ServerCapabilities::default());
    offer(&tokens, true, false);
    offer(&folds, false, true);
    open(&mut h, "a.rs");

    let after_each = [&tokens, &folds].map(|server| {
        server.push_incoming_request(IncomingRequest::SemanticTokensRefresh {
            id: NumberOrString::Number(9),
        });
        h.stoat.drive_background();
        h.advance_clock(Duration::from_millis(550));
        [asked(&tokens), asked(&folds)]
    });

    assert_eq!(after_each, [[[2, 0], [0, 1]], [[2, 0], [0, 2]]]);
}

#[test]
fn shutdown_lsp_reaps_the_server_on_quit() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let h = TestHarness::default();
        assert!(!h.fake_lsp().was_shut_down());
        shutdown_lsp(&h.stoat).await;
        assert!(
            h.fake_lsp().was_shut_down(),
            "the quit teardown shuts the language server down",
        );
    });
}
