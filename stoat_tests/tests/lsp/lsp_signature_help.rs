use lsp_types::{ParameterLabel, SignatureHelp, SignatureInformation};
use stoat::{
    action_handlers::workspace,
    lsp::signature_help::{SIGNATURE_HELP_DEBOUNCE, SignatureHelpPopup},
    test_fixture::{open_buffer, seed},
    test_harness::TestHarness,
};

fn enable_signature_help(h: &TestHarness) {
    use lsp_types::{ServerCapabilities, SignatureHelpOptions};
    h.fake_lsp().set_capabilities(ServerCapabilities {
        signature_help_provider: Some(SignatureHelpOptions {
            trigger_characters: Some(vec!["(".into(), ",".into()]),
            retrigger_characters: Some(vec![",".into()]),
            ..Default::default()
        }),
        ..Default::default()
    });
}

fn sig_help(active_param: u32) -> SignatureHelp {
    use lsp_types::ParameterInformation;
    SignatureHelp {
        signatures: vec![SignatureInformation {
            label: "fn add(x: i32, y: i32) -> i32".to_string(),
            documentation: None,
            parameters: Some(vec![
                ParameterInformation {
                    label: ParameterLabel::Simple("x: i32".into()),
                    documentation: None,
                },
                ParameterInformation {
                    label: ParameterLabel::Simple("y: i32".into()),
                    documentation: None,
                },
            ]),
            active_parameter: Some(active_param),
        }],
        active_signature: Some(0),
        active_parameter: Some(active_param),
    }
}

#[test]
fn signature_help_opens_on_trigger_char() {
    let mut h = TestHarness::with_size(80, 24);
    enable_signature_help(&h);
    let root = seed(&mut h, &[("main.rs", "")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    // After typing `(` the cursor sits at line 0, column 1.
    h.fake_lsp()
        .set_signature_help(path.to_str().unwrap(), 0, 1, sig_help(1));
    h.type_keys("i");
    h.type_text("(");
    h.advance_clock(SIGNATURE_HELP_DEBOUNCE);

    let popup = h.stoat.pending_signature_help.as_ref().expect("popup");
    assert_eq!(popup.label, "fn add(x: i32, y: i32) -> i32");
    assert_eq!(popup.active_param, Some(15..21));
}

/// Typing an argument list emits a trigger character per argument, and each
/// one both flushes the didChange window and asks the server. One window
/// covers the burst.
#[test]
fn a_burst_of_trigger_characters_asks_once() {
    let mut h = TestHarness::with_size(80, 24);
    enable_signature_help(&h);
    let root = seed(&mut h, &[("main.rs", "")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.type_keys("i");

    // Three trigger characters inside one window, since nothing advances
    // the clock between them.
    h.type_text("(a,b,");
    assert_eq!(
        h.fake_lsp().observed_signature_helps().len(),
        0,
        "the window is still open",
    );

    h.advance_clock(SIGNATURE_HELP_DEBOUNCE);

    assert_eq!(
        h.fake_lsp().observed_signature_helps().len(),
        1,
        "and the burst cost one request",
    );
}

/// The request that ends the window asks about the cursor of the workspace that
/// shows then, where the reader typed no trigger character.
#[test]
fn a_switch_of_the_workspace_ends_the_window_without_a_request() {
    let mut h = TestHarness::with_size(80, 24);
    enable_signature_help(&h);
    let root = seed(&mut h, &[("a.rs", ""), ("b.rs", "b()\n")]);
    let launch = h.stoat.active_workspace;
    h.type_action("NewWorkspace()");
    let next = h.stoat.active_workspace;
    open_buffer(&mut h, root.join("b.rs"));
    workspace::switch_active_workspace(&mut h.stoat, launch);
    open_buffer(&mut h, root.join("a.rs"));

    h.type_keys("i (");
    workspace::switch_active_workspace(&mut h.stoat, next);
    h.advance_clock(SIGNATURE_HELP_DEBOUNCE);

    assert_eq!(h.fake_lsp().observed_signature_helps().len(), 0);
}

#[test]
fn signature_help_retrigger_updates_active_parameter() {
    let mut h = TestHarness::with_size(80, 24);
    enable_signature_help(&h);
    let root = seed(&mut h, &[("main.rs", "")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    let p = path.to_str().unwrap();
    h.fake_lsp().set_signature_help(p, 0, 1, sig_help(0));
    h.fake_lsp().set_signature_help(p, 0, 3, sig_help(1));

    h.type_keys("i");
    h.type_text("(");
    h.advance_clock(SIGNATURE_HELP_DEBOUNCE);
    assert_eq!(
        h.stoat
            .pending_signature_help
            .as_ref()
            .expect("popup")
            .active_param,
        Some(7..13),
    );

    h.type_text("x,");
    h.advance_clock(SIGNATURE_HELP_DEBOUNCE);
    assert_eq!(
        h.stoat
            .pending_signature_help
            .as_ref()
            .expect("popup")
            .active_param,
        Some(15..21),
    );
}

#[test]
fn signature_help_cleared_on_leaving_insert() {
    let mut h = TestHarness::with_size(80, 24);
    enable_signature_help(&h);
    let root = seed(&mut h, &[("main.rs", "")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.fake_lsp()
        .set_signature_help(path.to_str().unwrap(), 0, 1, sig_help(1));

    h.type_keys("i");
    h.type_text("(");
    h.advance_clock(SIGNATURE_HELP_DEBOUNCE);
    assert!(h.stoat.pending_signature_help.is_some());

    h.type_keys("escape");
    h.settle();
    assert!(h.stoat.pending_signature_help.is_none());
}

#[test]
fn snapshot_signature_help_active_parameter_bold() {
    let mut h = TestHarness::with_size(60, 12);
    let root = seed(&mut h, &[("main.rs", "add()\n")]);
    let path = root.join("main.rs");
    open_buffer(&mut h, path.clone());
    h.stoat.pending_signature_help = Some(SignatureHelpPopup {
        label: "fn add(x: i32, y: i32) -> i32".to_string(),
        active_param: Some(15..21),
        doc: Some("adds two integers".to_string()),
        anchor_offset: 0,
    });
    h.assert_snapshot("signature_help_active_param_bold");
}
