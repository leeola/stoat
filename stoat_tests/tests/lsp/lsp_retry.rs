use lsp_types::{
    FoldingRangeProviderCapability, OneOf, SemanticTokensFullOptions, SemanticTokensOptions,
    SemanticTokensServerCapabilities, ServerCapabilities,
    error_codes::{CONTENT_MODIFIED, REQUEST_FAILED},
    request::{
        DocumentHighlightRequest, FoldingRangeRequest, InlayHintRequest, Request,
        SemanticTokensFullRequest,
    },
};
use std::time::Duration;
use stoat::{
    host::lsp::LspResponseError,
    test_fixture::{open_buffer, seed},
    test_harness::TestHarness,
};

/// Whether the editor sends a request of kind `R` again after the server refused
/// it with `code`. It sends the first on `keys` or on its own.
fn asked_again<R>(code: i64, keys: &str) -> bool
where
    R: Request,
    R::Params: Send + 'static,
    R::Result: Send + 'static,
{
    let mut h = TestHarness::with_size(40, 8);
    let server = h.fake_lsp().clone();
    server.set_capabilities(ServerCapabilities {
        document_highlight_provider: Some(OneOf::Left(true)),
        inlay_hint_provider: Some(OneOf::Left(true)),
        folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
        semantic_tokens_provider: Some(SemanticTokensServerCapabilities::SemanticTokensOptions(
            SemanticTokensOptions {
                full: Some(SemanticTokensFullOptions::Bool(true)),
                ..Default::default()
            },
        )),
        ..Default::default()
    });
    server.set_pending_mode::<R>(true);
    let refusal = LspResponseError {
        code,
        message: "refused".to_string(),
        data: None,
    };
    server.refuse_next_request(R::METHOD, refusal);

    let path = seed(&mut h, &[("main.rs", "foo bar foo\n")]).join("main.rs");
    open_buffer(&mut h, path);
    h.type_keys("escape");
    h.capture("prime");
    h.type_keys(keys);
    h.advance_clock(Duration::from_millis(1100));

    server.pending_count(R::METHOD) == 1
}

/// rust-analyzer refuses what is in flight while more of the project loads, and
/// announces nothing once it could answer. No key repeats these requests.
#[test]
fn a_request_goes_out_again_after_the_project_moved() {
    assert_eq!(
        [
            asked_again::<SemanticTokensFullRequest>(CONTENT_MODIFIED, ""),
            asked_again::<FoldingRangeRequest>(CONTENT_MODIFIED, ""),
            asked_again::<DocumentHighlightRequest>(CONTENT_MODIFIED, ""),
            asked_again::<InlayHintRequest>(CONTENT_MODIFIED, "space l h"),
            asked_again::<FoldingRangeRequest>(REQUEST_FAILED, ""),
        ],
        [true, true, true, true, false]
    );
}
