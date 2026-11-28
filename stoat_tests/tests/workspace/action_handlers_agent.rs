use stoat::{pane::View, test_harness::TestHarness};

/// The `EDITOR` value the agent is handed, read back from `spawns`.
///
/// It resolves this test binary's own path, so it cannot be written into an
/// expected literal. Reading it back pins the rest of the vector in full
/// while leaving the one unpinnable value to its own assertion.
fn editor_command(env: &[(String, String)]) -> String {
    env.iter()
        .find(|(key, _)| key == "EDITOR")
        .map(|(_, value)| value.clone())
        .expect("the agent is always handed an editor command")
}

#[test]
fn an_agent_ends_the_shell_it_replaces_unless_another_pane_shows_it() {
    let lives = |split: bool| {
        let mut h = TestHarness::default();
        h.stoat.set_agent_socket_dir("/state".into());
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);
        let ws = h.stoat.active_workspace();
        let View::Terminal(shell) = ws.panes.pane(ws.panes.focus()).view else {
            panic!("the terminal action shows a shell");
        };
        if split {
            stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
        }

        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SpawnClaude);

        h.stoat.active_workspace().terms.contains_key(shell)
    };

    assert_eq!(
        (lives(false), lives(true)),
        (false, true),
        "the agent ends the shell it replaced, and keeps one another pane shows"
    );
}

#[test]
fn agent_spawn_carries_the_session_pair() {
    let mut h = TestHarness::default();
    h.stoat.set_agent_socket_dir("/state".into());

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SpawnClaude);

    let ws = h.stoat.active_workspace();
    assert!(
        matches!(ws.panes.pane(ws.panes.focus()).view, View::Agent(_)),
        "the focused pane holds the spawned agent",
    );

    let spawns = h.fake_terminal_host().spawns();
    assert_eq!(spawns.len(), 1);
    let editor = editor_command(&spawns[0].env);
    assert_eq!(
        spawns[0].env,
        vec![
            ("STOAT_SESSION".to_string(), ws.uid.to_string()),
            (
                "STOAT_AGENT_SOCK".to_string(),
                format!("/state/agent-{}.sock", ws.uid),
            ),
            ("EDITOR".to_string(), editor.clone()),
            ("VISUAL".to_string(), editor.clone()),
        ],
        "the agent is told which session and socket own it",
    );
    assert!(
        editor.ends_with(" api open --wait --split"),
        "the editor bridge runs this binary's api open, got {editor:?}",
    );
}

// The server task is enqueued but never polled, since it needs a live
// reactor. The directory is a path nothing binds.
#[test]
fn an_agent_spawn_serves_its_workspaces_socket() {
    let mut h = TestHarness::default();
    h.stoat
        .set_agent_socket_dir("/stoat-test-never-served".into());
    h.stoat.set_serve_agent_sockets(true);
    let uid = h.stoat.active_workspace().uid();

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SpawnClaude);

    assert_eq!(
        h.stoat.agent_servers.keys().collect::<Vec<_>>(),
        vec![&uid],
        "the agent's hooks call back over this socket, so something has to be on it",
    );
}

#[test]
fn agent_spawn_omits_the_session_pair_without_a_socket_dir() {
    let mut h = TestHarness::default();

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SpawnClaude);

    let spawns = h.fake_terminal_host().spawns();
    assert_eq!(spawns.len(), 1);
    let editor = editor_command(&spawns[0].env);
    assert_eq!(
        spawns[0].env,
        vec![
            ("EDITOR".to_string(), editor.clone()),
            ("VISUAL".to_string(), editor),
        ],
        "no socket dir means no session to name, but the editor bridge stands",
    );
}

/// The agent action runs `claude` itself, with no argument.
#[test]
fn the_agent_action_runs_claude_with_no_argument() {
    let mut h = TestHarness::default();

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SpawnClaude);

    let spawns: Vec<(String, Vec<String>)> = h
        .fake_terminal_host()
        .spawns()
        .into_iter()
        .map(|spawn| (spawn.program, spawn.args))
        .collect();
    assert_eq!(spawns, vec![("claude".to_string(), Vec::new())]);
}
