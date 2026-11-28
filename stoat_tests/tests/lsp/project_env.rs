use std::{path::PathBuf, sync::Arc};
use stoat::{
    host::{FakeShell, ShellOutput},
    project_env::{ensure_loaded, install_pending, EnvLoadState, PendingEnvLoad},
    test_harness::TestHarness,
};

fn setup(h: &mut TestHarness, response: ShellOutput) -> Arc<FakeShell> {
    h.fake_shell
        .set_response("TERM=dumb direnv export json", response);
    h.stoat.set_env_auto_load(true);
    h.stoat.active_workspace_mut().git_root = PathBuf::from("/proj");
    h.fake_shell.clone()
}

fn out(stdout: &[u8], stderr: &[u8], exit_code: i32) -> ShellOutput {
    ShellOutput {
        stdout: stdout.to_vec(),
        stderr: stderr.to_vec(),
        exit_code,
    }
}

#[test]
fn json_diff_lands_with_message() {
    let mut h = TestHarness::with_size(80, 24);
    setup(
        &mut h,
        out(
            br#"{"FOO":"bar","BAZ":null,"DIRENV_FILE":"/proj/.envrc"}"#,
            b"",
            0,
        ),
    );
    ensure_loaded(&mut h.stoat);
    h.settle();
    install_pending(&mut h.stoat);

    let ws = h.stoat.active_workspace();
    assert_eq!(ws.env.state, EnvLoadState::Loaded);
    assert_eq!(
        ws.env.diff,
        vec![
            ("BAZ".to_string(), None),
            ("DIRENV_FILE".to_string(), Some("/proj/.envrc".to_string())),
            ("FOO".to_string(), Some("bar".to_string())),
        ]
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("direnv: 3 vars (1 unset) from /proj/.envrc")
    );
}

#[test]
fn revert_diff_keeps_inherited_env_by_default() {
    let mut h = TestHarness::with_size(80, 24);
    setup(&mut h, out(br#"{"FOO":null,"DIRENV_FILE":null}"#, b"", 0));
    ensure_loaded(&mut h.stoat);
    h.settle();
    install_pending(&mut h.stoat);

    let ws = h.stoat.active_workspace();
    assert_eq!(ws.env.state, EnvLoadState::Loaded);
    assert!(
        ws.env.diff.is_empty(),
        "a pure-revert diff is skipped so children keep the inherited env"
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("direnv: keeping inherited env (no .envrc at /proj)")
    );
}

#[test]
fn revert_diff_applies_when_unset_on_exit_opts_in() {
    let mut h = TestHarness::with_size(80, 24);
    setup(&mut h, out(br#"{"FOO":null,"DIRENV_FILE":null}"#, b"", 0));
    h.stoat.settings.direnv_unset_on_exit = Some(true);
    ensure_loaded(&mut h.stoat);
    h.settle();
    install_pending(&mut h.stoat);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        ws.env.diff,
        vec![("DIRENV_FILE".to_string(), None), ("FOO".to_string(), None),]
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("direnv: 2 vars (2 unset) from /proj")
    );
}

#[test]
fn mixed_leave_diff_keeps_inherited_env() {
    let mut h = TestHarness::with_size(80, 24);
    setup(
        &mut h,
        out(
            br#"{"PATH":"/usr/bin","CC":null,"DIRENV_FILE":null}"#,
            b"",
            0,
        ),
    );
    ensure_loaded(&mut h.stoat);
    h.settle();
    install_pending(&mut h.stoat);

    let ws = h.stoat.active_workspace();
    assert_eq!(ws.env.state, EnvLoadState::Loaded);
    assert!(
        ws.env.diff.is_empty(),
        "a leave diff that also sets PATH is still a revert, so children keep the inherited env"
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("direnv: keeping inherited env (no .envrc at /proj)")
    );
}

#[test]
fn mixed_leave_diff_applies_when_unset_on_exit_opts_in() {
    let mut h = TestHarness::with_size(80, 24);
    setup(
        &mut h,
        out(
            br#"{"PATH":"/usr/bin","CC":null,"DIRENV_FILE":null}"#,
            b"",
            0,
        ),
    );
    h.stoat.settings.direnv_unset_on_exit = Some(true);
    ensure_loaded(&mut h.stoat);
    h.settle();
    install_pending(&mut h.stoat);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        ws.env.diff,
        vec![
            ("CC".to_string(), None),
            ("DIRENV_FILE".to_string(), None),
            ("PATH".to_string(), Some("/usr/bin".to_string())),
        ]
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("direnv: 3 vars (2 unset) from /proj")
    );
}

#[test]
fn blocked_envrc_stderr_surfaces_as_message() {
    let mut h = TestHarness::with_size(80, 24);
    setup(
        &mut h,
        out(
            b"",
            b"direnv: error /proj/.envrc is blocked. Run `direnv allow`.",
            1,
        ),
    );
    ensure_loaded(&mut h.stoat);
    h.settle();
    install_pending(&mut h.stoat);

    assert_eq!(h.stoat.active_workspace().env.state, EnvLoadState::Loaded);
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("direnv: direnv: error /proj/.envrc is blocked. Run `direnv allow`.")
    );
}

#[test]
fn empty_stdout_stays_silent() {
    let mut h = TestHarness::with_size(80, 24);
    setup(&mut h, out(b"", b"", 0));
    ensure_loaded(&mut h.stoat);
    h.settle();
    install_pending(&mut h.stoat);

    let ws = h.stoat.active_workspace();
    assert_eq!(ws.env.state, EnvLoadState::Loaded);
    assert!(ws.env.diff.is_empty());
    assert_eq!(h.stoat.pending_message, None);
}

#[test]
fn direnv_load_disabled_parks_off_without_running() {
    let mut h = TestHarness::with_size(80, 24);
    let fake = setup(&mut h, out(b"{}", b"", 0));
    h.stoat.settings.direnv_load = Some(false);
    ensure_loaded(&mut h.stoat);
    h.settle();

    assert_eq!(h.stoat.active_workspace().env.state, EnvLoadState::Off);
    assert!(
        fake.invocations().is_empty(),
        "direnv must not run when disabled"
    );
}

#[test]
fn reload_env_runs_and_swaps_diff_even_when_load_disabled() {
    let mut h = TestHarness::with_size(80, 24);
    let fake = setup(&mut h, out(br#"{"FOO":"new"}"#, b"", 0));
    h.stoat.settings.direnv_load = Some(false);
    h.stoat.active_workspace_mut().env.diff = vec![("OLD".to_string(), Some("stale".to_string()))];

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ReloadEnv);
    assert_eq!(h.stoat.active_workspace().env.state, EnvLoadState::Loading);
    h.settle();
    install_pending(&mut h.stoat);

    let ws = h.stoat.active_workspace();
    assert_eq!(ws.env.state, EnvLoadState::Loaded);
    assert_eq!(
        ws.env.diff,
        vec![("FOO".to_string(), Some("new".to_string()))]
    );
    assert_eq!(fake.invocations().len(), 1, "reload must run direnv once");
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("direnv: 1 vars (0 unset) from /proj")
    );
}

#[test]
fn cd_reloads_env_for_the_new_root() {
    let mut h = TestHarness::with_size(80, 24);
    let fake = setup(
        &mut h,
        out(br#"{"OLD":"1","DIRENV_FILE":"/proj/.envrc"}"#, b"", 0),
    );
    h.stoat.active_workspace_mut().env.diff = vec![("OLD".to_string(), Some("1".to_string()))];
    h.fake_fs().insert_dir("/proj2");

    fake.set_response(
        "TERM=dumb direnv export json",
        out(br#"{"NEW":"2","DIRENV_FILE":"/proj2/.envrc"}"#, b"", 0),
    );
    stoat::action_handlers::dispatch(
        &mut h.stoat,
        &stoat_action::SetCwd {
            path: "/proj2".to_string(),
        },
    );
    h.settle();
    install_pending(&mut h.stoat);

    let ws = h.stoat.active_workspace();
    assert_eq!(ws.git_root, PathBuf::from("/proj2"));
    assert_eq!(
        ws.env.diff,
        vec![
            ("DIRENV_FILE".to_string(), Some("/proj2/.envrc".to_string())),
            ("NEW".to_string(), Some("2".to_string())),
        ]
    );
    assert_eq!(
        fake.invocations().last().and_then(|i| i.cwd.clone()),
        Some(PathBuf::from("/proj2")),
        "direnv reran in the new root"
    );
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("direnv: 2 vars (0 unset) from /proj2/.envrc")
    );
}

/// A load for the old root that lands after a `:cd`, here behind the new
/// root's load in the same turn, installs nothing.
#[test]
fn a_load_for_the_root_a_cd_left_never_installs() {
    let mut h = TestHarness::with_size(80, 24);
    setup(
        &mut h,
        out(br#"{"NEW":"2","DIRENV_FILE":"/proj2/.envrc"}"#, b"", 0),
    );
    h.fake_fs().insert_dir("/proj2");
    let ws_id = h.stoat.active_workspace;

    stoat::action_handlers::dispatch(
        &mut h.stoat,
        &stoat_action::SetCwd {
            path: "/proj2".to_string(),
        },
    );
    h.settle();
    h.stoat
        .pending_env
        .lock()
        .expect("pending env mutex")
        .push(PendingEnvLoad {
            workspace: ws_id,
            root: PathBuf::from("/proj"),
            manual: false,
            outcome: Ok(vec![("OLD".to_string(), Some("1".to_string()))]),
        });
    install_pending(&mut h.stoat);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (ws.env.state, ws.env.diff.clone()),
        (
            EnvLoadState::Loaded,
            vec![
                ("DIRENV_FILE".to_string(), Some("/proj2/.envrc".to_string())),
                ("NEW".to_string(), Some("2".to_string())),
            ]
        ),
        "the new root's diff stands, and the old root's load installs nothing",
    );
}

#[test]
fn cd_with_reload_disabled_clears_diff_without_running() {
    let mut h = TestHarness::with_size(80, 24);
    let fake = setup(
        &mut h,
        out(br#"{"NEW":"2","DIRENV_FILE":"/proj2/.envrc"}"#, b"", 0),
    );
    h.stoat.settings.direnv_reload_on_cd = Some(false);
    h.stoat.active_workspace_mut().env.diff = vec![("OLD".to_string(), Some("1".to_string()))];
    h.fake_fs().insert_dir("/proj2");

    stoat::action_handlers::dispatch(
        &mut h.stoat,
        &stoat_action::SetCwd {
            path: "/proj2".to_string(),
        },
    );
    ensure_loaded(&mut h.stoat);
    h.settle();

    let ws = h.stoat.active_workspace();
    assert_eq!(ws.git_root, PathBuf::from("/proj2"));
    assert!(
        ws.env.diff.is_empty(),
        "the old root's diff is cleared even when the reload is disabled"
    );
    assert_eq!(
        ws.env.state,
        EnvLoadState::Off,
        "the env parks off, so the next background pump loads nothing"
    );
    assert!(
        fake.invocations().is_empty(),
        "reload_on_cd = false runs no direnv, not even on the next pump"
    );
}

#[test]
fn reload_env_while_loading_only_messages() {
    let mut h = TestHarness::with_size(80, 24);
    let fake = setup(&mut h, out(br#"{"FOO":"bar"}"#, b"", 0));
    h.stoat.active_workspace_mut().env.state = EnvLoadState::Loading;

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ReloadEnv);

    assert_eq!(h.stoat.active_workspace().env.state, EnvLoadState::Loading);
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("direnv: reload already running")
    );
    assert!(
        fake.invocations().is_empty(),
        "in-flight reload must not re-run direnv"
    );
}
