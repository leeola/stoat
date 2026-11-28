use stoat::{lsp::hosts::shutdown_lsp, test_harness::TestHarness};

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
