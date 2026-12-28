use std::{collections::HashMap, path::Path, sync::Arc};
use stoat::{
    EventLoop,
    action_handlers::terminal::{respawn_terminal_panes, show_terminal},
    app::{Stoat, UpdateEffect},
    file_finder::OpenIntent,
    pane::{DockVisibility, PaneTree, View},
    run::PtyNotification,
    term_session::TermId,
    test_fixture::{action_handlers_terminal::args, fake_term_session, with_extended_windows},
    toggle::Toggle,
    view_lifecycle,
    window::{MAIN_WINDOW, MAIN_WINDOW_NAME},
    workspace::{LayoutSlot, Workspace, WorkspaceId, view_kind},
};
use stoat_action::SplitNewRight;

#[test]
fn terminal_action_opens_terminal_pane() {
    let mut h = stoat::test_harness::TestHarness::default();
    let fake = Arc::new(stoat::host::FakeTerminalSession::new());
    h.stoat.terminal_host = Arc::new(stoat::host::FakeTerminalHost::new(fake));
    h.allow_host_swap();

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);

    let ws = h.stoat.active_workspace();
    let focused = ws.panes.focus();
    let View::Terminal(term_id) = ws.panes.pane(focused).view else {
        panic!("focused pane should hold a terminal view");
    };
    assert!(
        ws.terms.contains_key(term_id),
        "spawned terminal session is stored",
    );
}

/// Open a terminal in the focused pane, then cover it the way an `open`
/// request that names the terminal does. The buffer sits in front and the
/// shell is recorded behind it.
fn hide_a_live_terminal(h: &mut stoat::test_harness::TestHarness) -> TermId {
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);

    let ws = h.stoat.active_workspace_mut();
    let focused = ws.panes.focus();
    let pane = ws.panes.pane_mut(focused);
    let View::Terminal(term_id) = pane.view else {
        panic!("the terminal action should leave a terminal in the focused pane");
    };
    let covering = pane
        .prev_view
        .take()
        .expect("the view the terminal replaced");
    pane.prev_view = Some(std::mem::replace(&mut pane.view, covering));
    term_id
}

fn focused_view_terminal(h: &stoat::test_harness::TestHarness) -> TermId {
    let ws = h.stoat.active_workspace();
    let View::Terminal(term_id) = ws.panes.pane(ws.panes.focus()).view else {
        panic!("focused pane should hold a terminal view");
    };
    term_id
}

#[test]
fn showing_a_covered_terminal_puts_it_in_the_focused_pane() {
    let mut h = stoat::test_harness::TestHarness::default();
    let hidden = hide_a_live_terminal(&mut h);

    show_terminal(&mut h.stoat, hidden, OpenIntent::Replace);

    assert_eq!(
        (
            focused_view_terminal(&h),
            h.stoat.focused_mode().to_string(),
            h.stoat.active_workspace().panes.split_pane_ids().len(),
        ),
        (hidden, "normal".to_string(), 1),
    );
}

#[test]
fn showing_a_covered_terminal_with_a_split_intent_opens_a_pane_for_it() {
    let mut h = stoat::test_harness::TestHarness::default();
    let hidden = hide_a_live_terminal(&mut h);

    show_terminal(&mut h.stoat, hidden, OpenIntent::VSplit);

    assert_eq!(
        (
            focused_view_terminal(&h),
            h.stoat.active_workspace().panes.split_pane_ids().len(),
        ),
        (hidden, 2),
    );
}

/// Two views over one PTY fight for its input, so a shown terminal takes
/// focus where it is and a split intent adds nothing.
#[test]
fn showing_a_shown_terminal_focuses_its_pane_and_adds_no_view() {
    let mut h = stoat::test_harness::TestHarness::default();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);
    let terminal_pane = h.stoat.active_workspace().panes.focus();
    let term_id = focused_view_terminal(&h);
    stoat::action_handlers::dispatch(&mut h.stoat, &SplitNewRight);

    show_terminal(&mut h.stoat, term_id, OpenIntent::VSplit);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (ws.panes.focus(), ws.panes.split_pane_ids().len()),
        (terminal_pane, 2),
    );
}

#[test]
fn showing_a_terminal_in_a_hidden_dock_opens_the_dock_and_focuses_it() {
    let mut h = stoat::test_harness::TestHarness::default();
    let hidden = hide_a_live_terminal(&mut h);
    show_in_a_dock(&mut h.stoat, hidden);

    show_terminal(&mut h.stoat, hidden, OpenIntent::Replace);

    let ws = h.stoat.active_workspace();
    let (id, dock) = ws.docks.iter().next().expect("the dock");
    assert_eq!(
        (ws.focus, dock.visibility),
        (
            stoat::pane::FocusTarget::Dock(id),
            DockVisibility::Open { width: 30 },
        ),
    );
}

#[test]
fn the_terminal_action_returns_to_the_shell_it_hid() {
    let mut h = stoat::test_harness::TestHarness::default();
    let hidden = hide_a_live_terminal(&mut h);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);

    assert_eq!(
        focused_view_terminal(&h),
        hidden,
        "the shell behind the buffer comes back",
    );
    assert_eq!(
        h.fake_terminal_host().spawns().len(),
        1,
        "returning to a live shell starts no second one",
    );
    assert!(
        matches!(
            h.stoat
                .active_workspace()
                .panes
                .pane(h.stoat.active_workspace().panes.focus())
                .prev_view,
            Some(View::Editor(_)),
        ),
        "the buffer it covered is what the next toggle returns to",
    );
    assert_eq!(h.stoat.focused_mode(), "normal");
}

/// A file leaves the shell whose pane it opens in behind it. The terminal
/// action, a quit and the pane finder each return to that shell.
#[test]
fn a_shell_comes_back_from_behind_a_file_that_opened_in_its_pane() {
    let back_through = |way: fn(&mut stoat::test_harness::TestHarness)| {
        let mut h = stoat::test_harness::TestHarness::default();
        let shell = h.open_shell();
        h.open_file(Path::new("/a.txt"));

        way(&mut h);

        (
            focused_view(&h) == View::Terminal(shell),
            h.stoat.active_workspace().terms.len(),
        )
    };
    assert_eq!(
        [
            back_through(|h| {
                stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);
            }),
            back_through(|h| {
                stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Quit);
            }),
            back_through(|h| pick_from_the_pane_finder(h, "term")),
        ],
        [(true, 1); 3],
    );
}

/// The pane finder returns to an agent that a file opened over, also from
/// another tab, and so do a quit and a buffer close. The agent is one again. It
/// keeps its last frame when its program exits, where a terminal's view goes.
#[test]
fn an_agent_comes_back_from_behind_a_file_that_opened_in_its_pane() {
    let back_through = |way_back: fn(&mut stoat::test_harness::TestHarness)| {
        let mut h = stoat::test_harness::TestHarness::default();
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SpawnClaude);
        let agent = focused_view(&h);
        h.open_file(Path::new("/a.txt"));

        way_back(&mut h);

        let ws = h.stoat.active_workspace();
        let pane = ws.panes.pane(ws.panes.focus());
        (
            matches!(agent, View::Agent(_)) && pane.view == agent,
            pane.prev_view.as_ref().map(view_kind),
            ws.terms.len(),
        )
    };
    assert_eq!(
        [
            back_through(|h| pick_from_the_pane_finder(h, "agent")),
            back_through(|h| {
                stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::NewTab);
                pick_from_the_pane_finder(h, "agent");
            }),
            back_through(|h| {
                stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Quit);
            }),
            back_through(|h| {
                stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CloseBuffer);
            }),
        ],
        [
            (true, Some("editor"), 1),
            (true, Some("editor"), 1),
            (true, None, 1),
            (true, None, 1),
        ],
    );
}

/// A shell that opens in front of a waiting agent leaves it there when the
/// reader can open the view between them again, and a quit returns to the
/// agent. A shell, a Run view and the conflict view hold work of their own, so
/// each of them takes the agent's place.
#[test]
fn a_shell_leaves_an_agent_behind_a_view_that_can_open_again() {
    let agent_behind = |file: &str, steps: &[&dyn stoat_action::Action]| {
        let mut h = stoat::test_harness::TestHarness::default();
        let files = ["a.rs", "sales.csv"].map(|name| (name, "id\n1\n", "id\n2\n"));
        h.stage_review_scenario("/repo", &files);
        h.fake_git().add_repo("/repo").conflicted_file(
            "c.txt",
            Some("base\n"),
            Some("ours\n"),
            Some("theirs\n"),
        );
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SpawnClaude);
        let agent = focused_view(&h);
        h.open_file(&Path::new("/repo").join(file));
        h.settle();
        for step in steps {
            stoat::action_handlers::dispatch(&mut h.stoat, *step);
            h.settle_diff_jobs();
            h.settle();
        }

        let shell = View::Terminal(h.open_shell());
        let (behind, latched) = {
            let ws = h.stoat.active_workspace();
            let pane = ws.panes.pane(ws.panes.focus());
            assert_eq!(pane.view, shell);
            (pane.prev_view.as_ref().map(view_kind), pane.diff_mode)
        };
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Quit);
        (behind, latched, focused_view(&h) == agent)
    };

    let diff = stoat_action::DiffFiles { rev: None };
    assert_eq!(
        [
            agent_behind("a.rs", &[]),
            agent_behind("a.rs", &[&diff]),
            agent_behind("sales.csv", &[]),
            agent_behind("a.rs", &[&stoat_action::OpenCommits]),
            agent_behind("a.rs", &[&stoat_action::DiffChanges]),
            agent_behind("a.rs", &[&stoat_action::Terminal]),
            agent_behind("a.rs", &[&stoat_action::OpenRun]),
            agent_behind("a.rs", &[&stoat_action::Conflict]),
        ],
        [
            (Some("agent"), false, true),
            (Some("agent"), false, true),
            (Some("agent"), false, true),
            (Some("agent"), false, true),
            (Some("agent"), false, true),
            (Some("terminal"), false, false),
            (Some("run"), false, false),
            (Some("editor"), false, false),
        ],
    );
}

/// Open the pane finder and take the row that `query` finds first.
fn pick_from_the_pane_finder(h: &mut stoat::test_harness::TestHarness, query: &str) {
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenPaneFinder);
    h.type_text(query);
    h.type_keys("enter");
}

fn focused_view(h: &stoat::test_harness::TestHarness) -> View {
    let ws = h.stoat.active_workspace();
    ws.panes.pane(ws.panes.focus()).view.clone()
}

/// A pane keeps one view behind its front, so a file over a session that covers
/// another view ends one of the two. The front session stays, except that a
/// shell gives way to an agent and to a commits list.
#[test]
fn a_file_over_a_session_keeps_one_view_behind_it() {
    let behind_the_file = |covered: &dyn stoat_action::Action, front: &dyn stoat_action::Action| {
        let mut h = stoat::test_harness::TestHarness::default();
        h.seed_linear_history("/repo", &[("a1b2c3d4", "one", &[("a.rs", "1\n")])]);
        h.stoat.active_workspace_mut().git_root = "/repo".into();
        let [covered, front] = [covered, front].map(|action| {
            stoat::action_handlers::dispatch(&mut h.stoat, action);
            let ws = h.stoat.active_workspace_mut();
            let focused = ws.panes.focus();
            let pane = ws.panes.pane_mut(focused);
            pane.prev_view = None;
            std::mem::replace(&mut pane.view, View::Label(String::new()))
        });
        let ws = h.stoat.active_workspace_mut();
        let focused = ws.panes.focus();
        let pane = ws.panes.pane_mut(focused);
        pane.view = front.clone();
        pane.prev_view = Some(covered.clone());

        h.open_file(Path::new("/a.txt"));

        let ws = h.stoat.active_workspace();
        let kept = match &ws.panes.pane(focused).prev_view {
            Some(view) if *view == front => "front",
            Some(view) if *view == covered => "covered",
            _ => "none",
        };
        (kept, ws.terms.len(), ws.commit_lists.len())
    };

    let (shell, agent, list) = (
        &stoat_action::Terminal,
        &stoat_action::SpawnClaude,
        &stoat_action::OpenCommits,
    );
    assert_eq!(
        [
            behind_the_file(shell, shell),
            behind_the_file(agent, shell),
            behind_the_file(list, shell),
            behind_the_file(shell, agent),
            behind_the_file(agent, agent),
            behind_the_file(list, agent),
        ],
        [
            ("front", 1, 0),
            ("covered", 1, 0),
            ("covered", 0, 1),
            ("front", 1, 0),
            ("front", 1, 0),
            ("front", 1, 0),
        ],
    );
}

/// An agent that has exited keeps its last frame until a file takes its pane.
/// It does not wait behind the file, and a shell on either side of it does.
#[test]
fn an_exited_agent_leaves_the_place_behind_a_file_to_a_shell() {
    type Steps = fn(&mut stoat::test_harness::TestHarness);
    let behind_the_file = |before: Steps, after: Steps| {
        let mut h = stoat::test_harness::TestHarness::default();
        before(&mut h);
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SpawnClaude);
        let View::Agent(agent) = focused_view(&h) else {
            panic!("the claude action shows an agent");
        };
        h.exit_shell(agent);
        after(&mut h);

        h.open_file(Path::new("/b.txt"));

        let ws = h.stoat.active_workspace();
        let behind = ws.panes.pane(ws.panes.focus()).prev_view.as_ref();
        (
            behind.map(view_kind),
            ws.terms.contains_key(agent),
            ws.terms.len(),
        )
    };
    let shell_and_file: Steps = |h| {
        h.open_shell();
        h.open_file(Path::new("/a.txt"));
    };
    let shell: Steps = |h| {
        h.open_shell();
    };
    assert_eq!(
        [
            behind_the_file(|_| {}, |_| {}),
            behind_the_file(shell_and_file, |_| {}),
            behind_the_file(|_| {}, shell),
        ],
        [
            (None, false, 0),
            (Some("terminal"), false, 1),
            (Some("terminal"), false, 1),
        ],
    );
}

/// A shell that the pane finder brings to another pane leaves the shell that
/// waits there in its place, so both of them run on. The file in front goes, and
/// so does an agent that has exited.
#[test]
fn a_shell_brought_to_another_pane_keeps_the_shell_that_waits_there() {
    let keeps_behind = |front: fn(&mut stoat::test_harness::TestHarness)| {
        let mut h = stoat::test_harness::TestHarness::default();
        let there = h.open_shell();
        h.open_file(Path::new("/a.txt"));
        stoat::action_handlers::dispatch(&mut h.stoat, &SplitNewRight);
        let here = h.open_shell();
        h.open_file(Path::new("/b.txt"));
        front(&mut h);

        show_terminal(&mut h.stoat, there, OpenIntent::Replace);

        let ws = h.stoat.active_workspace();
        let pane = ws.panes.pane(ws.panes.focus());
        (
            pane.view == View::Terminal(there),
            pane.prev_view == Some(View::Terminal(here)),
            ws.terms.len(),
        )
    };
    assert_eq!(
        [
            keeps_behind(|_| {}),
            keeps_behind(|h| {
                stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SpawnClaude);
                let View::Agent(agent) = focused_view(h) else {
                    panic!("the claude action shows an agent");
                };
                h.exit_shell(agent);
            }),
        ],
        [(true, true, 2); 2],
    );
}

/// An agent that has exited has nothing to return to, so a quit on the shell in
/// front of it closes the pane.
#[test]
fn a_quit_over_an_exited_agent_closes_the_pane() {
    let mut h = stoat::test_harness::TestHarness::default();
    stoat::action_handlers::dispatch(&mut h.stoat, &SplitNewRight);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SpawnClaude);
    let View::Agent(agent) = focused_view(&h) else {
        panic!("the claude action shows an agent");
    };
    h.exit_shell(agent);
    h.open_shell();

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Quit);

    let ws = h.stoat.active_workspace();
    assert_eq!((ws.panes.split_pane_ids().len(), ws.terms.len()), (1, 0));
}

/// A session that a dock or another pane shows too runs on there, and a file
/// that takes its pane keeps nothing behind it.
#[test]
fn a_shell_shown_elsewhere_does_not_wait_behind_a_file() {
    let after_the_file = |show_elsewhere: fn(&mut Stoat, TermId)| {
        let mut h = stoat::test_harness::TestHarness::default();
        let shell = h.open_shell();
        show_elsewhere(&mut h.stoat, shell);

        h.open_file(Path::new("/a.txt"));

        let ws = h.stoat.active_workspace();
        (
            ws.panes.pane(ws.panes.focus()).prev_view.clone(),
            ws.terms.contains_key(shell),
        )
    };
    assert_eq!(
        [
            after_the_file(show_in_a_dock),
            after_the_file(|stoat, shell| {
                let panes = &mut stoat.active_workspace_mut().panes;
                let side = panes.split(stoat::pane::Axis::Vertical);
                panes.pane_mut(side).view = View::Terminal(shell);
            }),
        ],
        [(None, true), (None, true)],
    );
}

#[test]
fn quit_on_a_pane_that_covers_a_shell_returns_to_the_shell() {
    returns_to_the_covered_shell(&stoat_action::Quit);
}

#[test]
fn a_buffer_close_on_a_pane_that_covers_a_shell_returns_to_the_shell() {
    returns_to_the_covered_shell(&stoat_action::CloseBuffer);
}

/// Each full-window screen gives back the width it took when a quit returns the
/// pane to its shell, and so does a latched diff on an unchanged file. A pane
/// the user widened over a file stays wide.
#[test]
fn quit_returns_to_a_shell_at_the_panes_own_width() {
    let quit_over = |file: &str, steps: &[&dyn stoat_action::Action]| {
        let mut h = stoat::test_harness::TestHarness::default();
        let files = ["a.rs", "sales.csv"].map(|name| (name, "id\n1\n", "id\n2\n"));
        h.stage_review_scenario("/repo", &files);
        h.fake_fs().insert_file("/repo/same.rs", b"id\n");
        h.fake_git()
            .add_repo("/repo")
            .head_file("same.rs", "id\n")
            .conflicted_file("c.txt", Some("base\n"), Some("ours\n"), Some("theirs\n"));

        let hidden = hide_a_live_terminal(&mut h);
        h.open_file(&Path::new("/repo").join(file));
        h.settle();
        for step in steps {
            stoat::action_handlers::dispatch(&mut h.stoat, *step);
            h.settle_diff_jobs();
            h.settle();
        }

        let widened = |stoat: &Stoat| stoat.active_workspace().panes.widened().is_some();
        let screen = (h.stoat.current_view(), widened(&h.stoat));
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Quit);
        assert_eq!(focused_view_terminal(&h), hidden);
        (screen, widened(&h.stoat))
    };

    let diff = stoat_action::DiffFiles { rev: None };
    let unchanged = stoat_action::OpenFile {
        path: "/repo/same.rs".into(),
    };
    assert_eq!(
        [
            quit_over("a.rs", &[&stoat_action::OpenCommits]),
            quit_over("a.rs", &[&stoat_action::Conflict]),
            quit_over("a.rs", &[&stoat_action::DiffChanges]),
            quit_over("sales.csv", &[&diff]),
            quit_over("a.rs", &[&diff]),
            quit_over("a.rs", &[&diff, &unchanged]),
            quit_over("a.rs", &[&stoat_action::TogglePaneWiden]),
        ],
        [
            ((Some("commits"), true), false),
            ((Some("conflict"), true), false),
            ((Some("diff_changes"), true), false),
            ((Some("data_diff"), true), false),
            ((Some("diff"), true), false),
            ((Some("file"), true), false),
            ((Some("file"), true), true),
        ]
    );
}

/// The diff latch ends with the file a close takes off the shell, so the next
/// changed file that the shell opens shows plain at the pane's own width.
#[test]
fn a_file_opened_from_a_shell_that_came_back_shows_plain() {
    let open_after = |close: &dyn stoat_action::Action| {
        let mut h = stoat::test_harness::TestHarness::default();
        let files = ["a.rs", "b.rs"].map(|name| (name, "one\n", "two\n"));
        h.stage_review_scenario("/repo", &files);
        let hidden = hide_a_live_terminal(&mut h);
        h.open_file(Path::new("/repo/a.rs"));
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::DiffFiles { rev: None });
        h.settle_diff_jobs();
        assert_eq!(h.stoat.current_view(), Some("diff"));

        stoat::action_handlers::dispatch(&mut h.stoat, close);
        assert_eq!(focused_view_terminal(&h), hidden);
        let latched = Toggle::DiffView.is_on(&h.stoat);

        let panes = &mut h.stoat.active_workspace_mut().panes;
        let shell_pane = panes.focus();
        panes.pane_mut(shell_pane).prev_view = Some(View::Terminal(hidden));
        h.open_file(Path::new("/repo/b.rs"));
        h.settle_diff_jobs();
        (
            latched,
            h.stoat.current_view(),
            h.stoat.active_workspace().panes.widened().is_some(),
        )
    };

    assert_eq!(
        [
            open_after(&stoat_action::Quit),
            open_after(&stoat_action::CloseBuffer),
        ],
        [(false, Some("file"), false); 2],
    );
}

/// A pane the user widened stays wide while a close returns another pane from
/// its diff to its shell.
#[test]
fn a_close_that_returns_a_pane_to_its_shell_keeps_another_panes_widen() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stage_review_scenario("/repo", &[("a.rs", "one\n", "two\n")]);
    let hidden = hide_a_live_terminal(&mut h);
    let shell_pane = h.stoat.active_workspace().panes.focus();
    h.open_file(Path::new("/repo/a.rs"));
    stoat::action_handlers::dispatch(&mut h.stoat, &SplitNewRight);
    let wide_pane = h.stoat.active_workspace().panes.focus();
    h.open_file(Path::new("/repo/a.rs"));

    h.stoat.active_workspace_mut().panes.set_focus(shell_pane);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::DiffFiles { rev: None });
    assert_eq!(h.stoat.current_view(), Some("diff"));
    h.stoat.active_workspace_mut().panes.set_focus(wide_pane);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::TogglePaneWiden);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::CloseBuffer);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (ws.panes.pane(shell_pane).view.clone(), ws.panes.widened()),
        (View::Terminal(hidden), Some(wide_pane)),
    );
}

/// A view that takes a full-window screen's place takes the pane's own width, a
/// shell that comes back from behind the screen included. It stays wide over a
/// commits list that waits behind it, and in a pane that the user widened.
///
/// A pane keeps one view behind its front. A shell that opens over another view
/// keeps that view there, so a list that waited there goes, and the width goes
/// with it.
#[test]
fn a_view_that_replaces_a_full_window_screen_takes_the_panes_own_width() {
    let wide_after = |shell: bool, file: &str, steps: &[&dyn stoat_action::Action]| {
        let mut h = stoat::test_harness::TestHarness::default();
        let files = ["a.rs", "b.rs", "sales.csv"].map(|name| (name, "id\n1\n", "id\n2\n"));
        h.stage_review_scenario("/repo", &files);
        h.fake_git().add_repo("/repo").conflicted_file(
            "c.txt",
            Some("base\n"),
            Some("ours\n"),
            Some("theirs\n"),
        );
        if shell {
            hide_a_live_terminal(&mut h);
        }

        h.open_file(&Path::new("/repo").join(file));
        h.settle();
        for step in steps {
            stoat::action_handlers::dispatch(&mut h.stoat, *step);
            h.settle_diff_jobs();
            h.settle();
        }
        (
            h.stoat.current_view(),
            h.stoat.active_workspace().panes.widened().is_some(),
        )
    };

    let commits = stoat_action::OpenCommits;
    let diff = stoat_action::DiffFiles { rev: None };
    let file = stoat_action::OpenFile {
        path: "/repo/b.rs".into(),
    };
    let run = stoat_action::OpenRun;
    let shell = stoat_action::Terminal;
    assert_eq!(
        [
            wide_after(true, "a.rs", &[&commits, &file]),
            wide_after(true, "a.rs", &[&commits, &run]),
            wide_after(true, "a.rs", &[&stoat_action::Conflict, &run]),
            wide_after(true, "a.rs", &[&stoat_action::DiffChanges, &run]),
            wide_after(true, "sales.csv", &[&diff, &run]),
            wide_after(true, "a.rs", &[&diff, &run]),
            wide_after(false, "a.rs", &[&diff, &run]),
            wide_after(false, "a.rs", &[&diff, &shell]),
            wide_after(true, "a.rs", &[&diff, &shell]),
            wide_after(false, "a.rs", &[&commits, &file]),
            wide_after(false, "a.rs", &[&commits, &run]),
            wide_after(false, "a.rs", &[&commits, &shell]),
            wide_after(false, "a.rs", &[&commits, &file, &diff, &run]),
            wide_after(false, "a.rs", &[&commits, &file, &diff, &shell]),
            wide_after(false, "a.rs", &[&commits, &file, &shell]),
            wide_after(false, "a.rs", &[&commits, &shell, &shell]),
            wide_after(
                false,
                "a.rs",
                &[&commits, &stoat_action::SpawnClaude, &file]
            ),
            wide_after(
                false,
                "a.rs",
                &[&stoat_action::SpawnClaude, &file, &commits, &shell],
            ),
            wide_after(true, "a.rs", &[&stoat_action::TogglePaneWiden, &run]),
            wide_after(true, "a.rs", &[&stoat_action::TogglePaneWiden, &shell]),
            wide_after(
                false,
                "a.rs",
                &[
                    &stoat_action::TogglePaneWiden,
                    &shell,
                    &file,
                    &stoat_action::SpawnClaude,
                    &file,
                ],
            ),
        ],
        [
            (Some("file"), false),
            (None, false),
            (None, false),
            (None, false),
            (None, false),
            (None, false),
            (None, false),
            (None, false),
            (None, false),
            (Some("file"), true),
            (None, true),
            (None, true),
            (None, true),
            (None, false),
            (None, false),
            (None, false),
            (Some("file"), false),
            (None, false),
            (None, true),
            (None, true),
            (Some("file"), true),
        ]
    );
}

/// A file that a shell opens takes the place of the view that the shell covers.
/// A commits list there goes, and the width goes with it. So it is for a file
/// that reads in the background. A folder opens nothing, so the list keeps both.
#[test]
fn a_file_from_a_shell_over_a_list_takes_the_panes_own_width() {
    let after_open = |path: &str| {
        let mut h = stoat::test_harness::TestHarness::default();
        h.stage_review_scenario("/repo", &[("a.rs", "a\n", "b\n")]);
        h.fake_fs().insert_file("/repo/d/x.rs", "");
        h.fake_fs()
            .insert_file("/repo/huge.txt", vec![b'x'; (1 << 20) + 16]);
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCommits);
        let shell = h.open_shell();

        h.open_from_shell(shell, Path::new(path));
        stoat::buffer_lifecycle::install_pending_opens(&mut h.stoat);

        let ws = h.stoat.active_workspace();
        (
            h.stoat.current_view(),
            ws.commit_lists.len(),
            ws.panes.widened().is_some(),
        )
    };

    assert_eq!(
        ["/repo/a.rs", "/repo/huge.txt", "/repo/d"].map(after_open),
        [
            (Some("file"), 0, false),
            (Some("file"), 0, false),
            (None, 1, true)
        ],
    );
}

/// A large file opens in its pane once it is read, and the reader can have
/// widened another pane by then. The open takes a commits list off its own
/// pane, and the other pane stays wide.
#[test]
fn a_file_that_opens_in_a_covered_pane_leaves_the_widened_pane_wide() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stage_review_scenario("/repo", &[("a.rs", "a\n", "b\n")]);
    h.fake_fs()
        .insert_file("/huge.txt", vec![b'x'; (1 << 20) + 16]);
    for step in [
        &SplitNewRight as &dyn stoat_action::Action,
        &stoat_action::OpenCommits,
        &stoat_action::SpawnClaude,
        &stoat_action::OpenFile {
            path: "/huge.txt".into(),
        },
        &stoat_action::FocusLeft,
        &stoat_action::TogglePaneWiden,
    ] {
        stoat::action_handlers::dispatch(&mut h.stoat, step);
        h.settle();
    }

    let panes = &h.stoat.active_workspace().panes;
    let beside = panes.focus();
    let (covered, agent) = panes
        .split_panes()
        .find(|(_, pane)| matches!(pane.view, View::Agent(_)))
        .map(|(id, pane)| (id, pane.view.clone()))
        .expect("the agent stays in front while the file reads");
    stoat::buffer_lifecycle::install_pending_opens(&mut h.stoat);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            ws.panes.pane(covered).prev_view.clone(),
            ws.commit_lists.len(),
            ws.panes.widened(),
        ),
        (Some(agent), 0, Some(beside)),
    );
}

/// A full-window screen that closes over a file from the commits list leaves the
/// pane as wide as the tab, because the list waits behind the file. So does a
/// file that opens over a changes view of the list itself. Without the list, the
/// pane takes its own width.
#[test]
fn a_screen_that_closes_in_front_of_a_waiting_list_leaves_the_pane_wide() {
    let png = {
        let mut out = std::io::Cursor::new(Vec::new());
        image::RgbaImage::new(1, 1)
            .write_to(&mut out, image::ImageFormat::Png)
            .expect("encode png");
        out.into_inner()
    };
    let shown_after = |steps: &[&dyn stoat_action::Action]| {
        let mut h = stoat::test_harness::TestHarness::default();
        let files = ["a.rs", "b.rs", "sales.csv"].map(|name| (name, "id\n1\n", "id\n2\n"));
        h.stage_review_scenario("/repo", &files);
        h.fake_git().add_repo("/repo").conflicted_file(
            "c.txt",
            Some("base\n"),
            Some("ours\n"),
            Some("theirs\n"),
        );
        h.fake_fs().insert_file("/repo/pic.png", png.clone());
        h.fake_fs().insert_file("/repo/d.duckdb", "");
        h.fake_duck
            .seed(Path::new("/repo/d.duckdb"), "create table t (id int)")
            .expect("the database seeds");

        for step in steps {
            stoat::action_handlers::dispatch(&mut h.stoat, *step);
            h.settle_diff_jobs();
            h.settle();
        }

        let ws = h.stoat.active_workspace();
        let pane = ws.panes.pane(ws.panes.focus());
        (
            h.stoat.current_view(),
            pane.prev_view.as_ref().map(view_kind),
            ws.panes.widened().is_some(),
        )
    };

    let [text, other, data, image, database] = ["a.rs", "b.rs", "sales.csv", "pic.png", "d.duckdb"]
        .map(|name| stoat_action::OpenFile {
            path: Path::new("/repo").join(name),
        });
    let commits = stoat_action::OpenCommits;
    let changes = stoat_action::DiffChanges;
    let conflict = stoat_action::Conflict;
    let diff = stoat_action::DiffFiles { rev: None };

    let closes: [(&[&dyn stoat_action::Action], _); 11] = [
        (&[&text, &diff, &diff], Some("file")),
        (&[&data, &diff, &diff], Some("table")),
        (&[&text, &changes, &changes], Some("file")),
        (&[&text, &conflict, &conflict], Some("file")),
        (&[&text, &changes, &other], Some("file")),
        (&[&text, &changes, &image], None),
        (&[&text, &changes, &database], Some("table")),
        (&[&data, &diff, &other], Some("file")),
        (&[&changes, &other], Some("file")),
        (&[&changes, &image], None),
        (&[&changes, &database], Some("table")),
    ];

    assert_eq!(
        closes.map(|(steps, _)| {
            let from_the_list = [&[&commits as &dyn stoat_action::Action], steps].concat();
            [shown_after(&from_the_list), shown_after(steps)]
        }),
        closes.map(|(_, view)| [(view, Some("commits"), true), (view, None, false)]),
    );
}

/// A view brought to the front from beneath a changes view leaves the pane as
/// wide as the tab for the commits list that waits behind it.
#[test]
fn a_view_revealed_in_front_of_a_waiting_list_leaves_the_pane_wide() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stage_review_scenario("/repo", &[("a.rs", "a\n", "b\n")]);
    let mut shown_after = |step: &dyn stoat_action::Action| {
        stoat::action_handlers::dispatch(&mut h.stoat, step);
        h.settle();
        let panes = &h.stoat.active_workspace().panes;
        panes.pane(panes.focus()).view.clone()
    };
    shown_after(&stoat_action::OpenCommits);
    let file = shown_after(&stoat_action::OpenFile {
        path: "/repo/a.rs".into(),
    });
    let over = shown_after(&stoat_action::DiffChanges);

    view_lifecycle::reveal_view(&mut h.stoat, &file);

    let panes = &h.stoat.active_workspace().panes;
    assert_eq!(
        (
            view_kind(&over),
            &panes.pane(panes.focus()).view,
            panes.widened()
        ),
        ("diff_changes", &file, Some(panes.focus())),
    );
}

/// Dispatch `action` on a pane that covers a live shell, and assert the
/// shell comes back in that pane with no record left and no second spawn.
fn returns_to_the_covered_shell(action: &dyn stoat_action::Action) {
    let mut h = stoat::test_harness::TestHarness::default();
    let hidden = hide_a_live_terminal(&mut h);

    let effect = stoat::action_handlers::dispatch(&mut h.stoat, action);

    let ws = h.stoat.active_workspace();
    let no_record = ws.panes.pane(ws.panes.focus()).prev_view.is_none();
    assert_eq!(
        (
            effect,
            focused_view_terminal(&h),
            no_record,
            h.stoat.focused_mode(),
            h.fake_terminal_host().spawns().len(),
        ),
        (UpdateEffect::Redraw, hidden, true, "normal", 1),
    );
}

#[test]
fn closing_a_pane_over_a_covered_shell_ends_the_shell() {
    assert_eq!(
        close_over_a_covered_shell(&stoat_action::ClosePane, |_, _| {}),
        (false, true),
    );
}

#[test]
fn closing_a_pane_keeps_a_covered_shell_that_a_dock_shows() {
    assert_eq!(
        close_over_a_covered_shell(&stoat_action::ClosePane, show_in_a_dock),
        (true, false),
    );
}

#[test]
fn closing_a_tab_over_a_covered_shell_ends_the_shell() {
    let away_and_back = |stoat: &mut Stoat, _| {
        stoat::action_handlers::dispatch(stoat, &stoat_action::NewTab);
        stoat::action_handlers::dispatch(stoat, &stoat_action::PrevTab);
    };
    assert_eq!(
        close_over_a_covered_shell(&stoat_action::CloseTab, away_and_back),
        (false, true),
    );
}

/// A shell that exits beside another pane takes along a file, a table or an
/// agent that has exited too. An agent that still runs lives on.
#[test]
fn an_exited_shell_takes_along_any_covered_view_but_a_running_session() {
    let covers: [fn(&mut stoat::test_harness::TestHarness); 4] = [
        |h| h.open_file(Path::new("/a.txt")),
        |h| {
            h.fake_fs().insert_file("/t.csv", "a,b\n1,2\n");
            h.open_file(Path::new("/t.csv"));
        },
        |h| {
            h.stoat.set_agent_socket_dir("/state".into());
            stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SpawnClaude);
        },
        |h| {
            stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SpawnClaude);
            let View::Agent(agent) = focused_view(h) else {
                panic!("the claude action shows an agent");
            };
            h.exit_shell(agent);
        },
    ];
    let held = |h: &stoat::test_harness::TestHarness| {
        let ws = h.stoat.active_workspace();
        (ws.editors.len(), ws.tables.len(), ws.terms.len())
    };

    let steps = covers.map(|cover| {
        let mut h = stoat::test_harness::TestHarness::default();
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
        cover(&mut h);
        h.settle();
        let shell = h.open_shell();
        let covered = held(&h);

        h.exit_shell(shell);
        (covered, held(&h))
    });
    assert_eq!(
        steps,
        [
            ((2, 0, 1), (1, 0, 0)),
            ((3, 1, 1), (1, 0, 0)),
            ((1, 0, 2), (1, 0, 1)),
            ((1, 0, 2), (1, 0, 0)),
        ],
    );
}

/// A shell that exits gives its pane to the agent or the shell that waits behind
/// it, as a quit does, wherever that pane stands. The session rests in normal
/// mode there, where its keys reach the program. No other pane changes, and the
/// focus stays.
#[test]
fn an_exited_shell_gives_its_pane_to_the_session_behind_it() {
    type Step = fn(&mut stoat::test_harness::TestHarness);
    let split: Step = |h| {
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    };
    let places: [(&str, Step, Step); 6] = [
        ("beside another pane", split, |_| {}),
        ("without the focus", split, |h| {
            stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusLeft);
        }),
        (
            "in a float",
            |h| {
                stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
                stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::FloatToggle);
            },
            |_| {},
        ),
        ("in a parked tab", split, |h| {
            stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::NewTab);
        }),
        (
            "in a parked window layout",
            |h| {
                let window = h.open_window("w2", 100, 30);
                h.stoat.focus_window(window);
                stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
            },
            |h| h.stoat.focus_window(MAIN_WINDOW),
        ),
        ("in a background session", split, |h| {
            let other = h.create_workspace();
            stoat::action_handlers::workspace::switch_active_workspace(&mut h.stoat, other);
        }),
    ];
    let state = |ws: &Workspace| {
        let panes = ws.pane_trees().flat_map(|tree| {
            tree.shown_panes().map(|(id, pane)| {
                (
                    tree.focus() == id,
                    pane.view.clone(),
                    pane.prev_view.clone(),
                )
            })
        });
        let sessions = ws.terms.iter().map(|(id, term)| (id, term.mode.clone()));
        (panes.collect::<Vec<_>>(), sessions.collect::<Vec<_>>())
    };

    for session in [
        &stoat_action::SpawnClaude as &dyn stoat_action::Action,
        &stoat_action::Terminal,
    ] {
        for (place, fill, leave) in places {
            let mut h = stoat::test_harness::TestHarness::default();
            fill(&mut h);
            stoat::action_handlers::dispatch(&mut h.stoat, session);
            let waiting = focused_view(&h);
            let (View::Agent(id) | View::Terminal(id)) = waiting else {
                panic!("the action shows a session");
            };
            h.stoat.active_workspace_mut().terms[id].mode = "prefix".into();
            let shell = h.open_shell();
            let workspace = h.stoat.active_workspace;
            leave(&mut h);

            let (mut panes, _) = state(&h.stoat.workspaces[workspace]);
            for (_, view, behind) in &mut panes {
                if *view == View::Terminal(shell) {
                    (*view, *behind) = (waiting.clone(), None);
                }
            }
            h.stoat
                .handle_pty_notification(PtyNotification::TermExited {
                    workspace,
                    term_id: shell,
                });

            assert_eq!(
                state(&h.stoat.workspaces[workspace]),
                (panes, vec![(id, "normal".to_owned())]),
                "{} should come back {place}",
                view_kind(&waiting),
            );
        }
    }
}

/// What every pane of every layout shows, with what it covers, and then what
/// every dock shows.
fn shown_views(h: &stoat::test_harness::TestHarness) -> Vec<String> {
    let ws = h.stoat.active_workspace();
    let kind = |view: &View| match view {
        View::Agent(id) | View::Terminal(id) => match ws.terms.get(*id) {
            Some(agent) if agent.exited => "ended agent",
            Some(_) => "agent",
            None => "gone",
        },
        other => view_kind(other),
    };

    let panes = ws.pane_trees().flat_map(PaneTree::shown_panes);
    panes
        .map(|(_, pane)| match &pane.prev_view {
            Some(behind) => format!("{} over {}", kind(&pane.view), kind(behind)),
            None => kind(&pane.view).to_owned(),
        })
        .chain(ws.docks.values().map(|dock| kind(&dock.view).to_owned()))
        .collect()
}

/// An agent that shows in one pane does not come back in a second pane when the
/// shell in front of it there exits. That pane closes, also in a parked tab.
#[test]
fn an_exited_shell_leaves_the_agent_behind_it_where_that_agent_shows() {
    let after_the_exit = |leave: &[&dyn stoat_action::Action]| {
        let mut h = stoat::test_harness::TestHarness::default();
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SpawnClaude);
        let shell = h.open_shell();
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusLeft);
        pick_from_the_pane_finder(&mut h, "agent");
        for action in leave {
            stoat::action_handlers::dispatch(&mut h.stoat, *action);
        }

        h.exit_shell(shell);

        let ws = h.stoat.active_workspace();
        ws.pane_trees()
            .map(|tree| {
                tree.shown_panes()
                    .map(|(_, pane)| view_kind(&pane.view))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        [
            after_the_exit(&[]),
            after_the_exit(&[&stoat_action::NewTab])
        ],
        [vec![vec!["agent"]], vec![vec!["editor"], vec!["agent"]]],
    );
}

/// A layout's last pane cannot close when the shell in it exits. An agent behind
/// that shell stays where it shows, and the pane shows a scratch editor. An
/// agent that has exited comes back when nothing else shows it.
#[test]
fn an_exited_shell_in_a_last_pane_leaves_the_agent_where_it_shows() {
    type Step = fn(&mut stoat::test_harness::TestHarness);
    let claude: Step = |h| {
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SpawnClaude);
    };
    let exit: Step = |h| {
        let View::Agent(agent) = focused_view(h) else {
            panic!("the agent shows in front");
        };
        h.exit_shell(agent);
    };
    let window: Step = |h| {
        let window = h.open_window("w2", 100, 30);
        h.stoat.focus_window(window);
    };
    let main_window: Step = |h| h.stoat.focus_window(MAIN_WINDOW);
    let new_tab: Step = |h| {
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::NewTab);
    };
    let prev_tab: Step = |h| {
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::PrevTab);
    };
    let pick: Step = |h| pick_from_the_pane_finder(h, "agent");
    let float: Step = |h| {
        stoat::action_handlers::dispatch(&mut h.stoat, &SplitNewRight);
        pick_from_the_pane_finder(h, "agent");
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::FloatToggle);
    };
    let close: Step = |h| {
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::ClosePane);
    };
    let dock: Step = |h| {
        let ws = h.stoat.active_workspace();
        let Some(View::Agent(agent)) = ws.panes.pane(ws.panes.focus()).prev_view else {
            panic!("the shell covers the agent");
        };
        show_in_a_dock(&mut h.stoat, agent);
    };

    let after_the_exit = |before: &[Step], beside: &[Step]| {
        let mut h = stoat::test_harness::TestHarness::default();
        before.iter().for_each(|step| step(&mut h));
        let shell = h.open_shell();
        beside.iter().for_each(|step| step(&mut h));
        h.exit_shell(shell);
        shown_views(&h)
    };
    assert_eq!(
        [
            after_the_exit(&[claude], &[new_tab, pick, prev_tab]),
            after_the_exit(&[claude], &[new_tab, pick]),
            after_the_exit(&[window, claude], &[main_window, pick]),
            after_the_exit(&[claude], &[float]),
            after_the_exit(&[claude], &[float, new_tab]),
            after_the_exit(&[window, claude], &[float, main_window]),
            after_the_exit(&[claude], &[dock]),
            after_the_exit(&[claude], &[dock, new_tab]),
            after_the_exit(&[window, claude], &[dock, main_window]),
            after_the_exit(&[claude], &[float, close, new_tab]),
            after_the_exit(&[claude, exit], &[new_tab, pick]),
            after_the_exit(&[claude, exit], &[]),
            after_the_exit(&[claude, exit], &[new_tab]),
            after_the_exit(&[window, claude, exit], &[main_window]),
        ],
        [
            vec!["editor", "agent over editor"],
            vec!["agent over editor", "editor"],
            vec!["agent over editor", "editor"],
            vec!["editor", "agent over editor"],
            vec!["editor", "editor", "agent over editor"],
            vec!["editor", "editor", "agent over editor"],
            vec!["editor", "agent"],
            vec!["editor", "editor", "agent"],
            vec!["editor", "editor", "agent"],
            vec!["editor", "editor"],
            vec!["ended agent over editor", "editor"],
            vec!["ended agent"],
            vec!["editor", "ended agent"],
            vec!["editor", "ended agent"],
        ],
    );
}

/// A commits list or a changes view that goes leaves the agent beneath it where
/// another tab shows it. Its pane closes, and the last pane of a tab shows a
/// file. A file that opens over the changes view keeps the pane.
#[test]
fn a_cover_that_goes_leaves_the_agent_beneath_it_where_it_shows() {
    let open = stoat_action::OpenFile {
        path: "/repo/a.rs".into(),
    };
    let ways: [[&dyn stoat_action::Action; 2]; 3] = [
        [&stoat_action::OpenCommits, &stoat_action::CloseCommits],
        [&stoat_action::DiffChanges, &stoat_action::CloseDiffChanges],
        [&stoat_action::DiffChanges, &open],
    ];
    let shown_after = |[cover, next]: [&dyn stoat_action::Action; 2], split: bool| {
        let mut h = stoat::test_harness::TestHarness::default();
        h.stage_review_scenario("/repo", &[("a.rs", "a\n", "b\n")]);
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SpawnClaude);
        let shell = h.open_shell();

        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::NewTab);
        if split {
            stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
        }
        pick_from_the_pane_finder(&mut h, "agent");
        stoat::action_handlers::dispatch(&mut h.stoat, cover);
        h.settle();

        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::PrevTab);
        h.exit_shell(shell);
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::NextTab);
        stoat::action_handlers::dispatch(&mut h.stoat, next);
        shown_views(&h)
    };

    assert_eq!(
        ways.map(|way| [false, true].map(|split| shown_after(way, split))),
        [
            [vec!["editor", "agent"], vec!["editor", "agent"]],
            [vec!["editor", "agent"], vec!["editor", "agent"]],
            [vec!["editor", "agent"], vec!["editor", "editor", "agent"]],
        ],
    );
}

/// An agent that shows nowhere else comes back when the commits list or the
/// changes view over it closes, also when it has exited.
#[test]
fn a_cover_that_closes_gives_back_an_agent_that_nothing_else_shows() {
    let covers: [[&dyn stoat_action::Action; 2]; 2] = [
        [&stoat_action::OpenCommits, &stoat_action::CloseCommits],
        [&stoat_action::DiffChanges, &stoat_action::CloseDiffChanges],
    ];
    let shown_after = |[cover, close]: [&dyn stoat_action::Action; 2], exits: bool| {
        let mut h = stoat::test_harness::TestHarness::default();
        h.stage_review_scenario("/repo", &[("a.rs", "a\n", "b\n")]);
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SpawnClaude);
        let View::Agent(agent) = focused_view(&h) else {
            panic!("the agent shows in front");
        };
        if exits {
            h.exit_shell(agent);
        }

        stoat::action_handlers::dispatch(&mut h.stoat, cover);
        h.settle();
        stoat::action_handlers::dispatch(&mut h.stoat, close);
        shown_views(&h)
    };

    assert_eq!(
        covers.map(|cover| [false, true].map(|exits| shown_after(cover, exits))),
        [[["agent"], ["ended agent"]]; 2],
    );
}

/// The palette over a shell takes text on when that shell exits, whether the pane
/// shows the file behind the shell, closes, or returns to an agent.
#[test]
fn the_palette_over_a_shell_that_exits_keeps_taking_text() {
    let typed = |fill: &[&dyn stoat_action::Action]| {
        let mut h = stoat::test_harness::TestHarness::default();
        for action in fill {
            stoat::action_handlers::dispatch(&mut h.stoat, *action);
        }
        let shell = h.open_shell();
        stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::OpenCommandPalette);
        h.type_text("ab");

        h.exit_shell(shell);
        h.type_text("cd");

        let palette = h.stoat.command_palette.as_ref().expect("an open palette");
        let input = palette.focused_input().expect("the palette's input");
        input.text(h.stoat.active_workspace())
    };
    assert_eq!(
        [
            typed(&[]),
            typed(&[&stoat_action::SplitRight]),
            typed(&[&stoat_action::SplitRight, &stoat_action::SpawnClaude]),
        ],
        ["abcd"; 3],
    );
}

/// A shell that exits with the focus hands it to the editor beside it in normal
/// mode, so a key meant for the shell types nothing into the file.
#[test]
fn an_exited_shell_leaves_the_editor_beside_it_in_normal_mode() {
    let mut h = stoat::test_harness::TestHarness::default();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    let shell = h.open_shell();
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusLeft);
    h.stoat.set_focused_mode("insert".into());
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::FocusRight);

    h.exit_shell(shell);

    assert_eq!(h.stoat.focused_mode(), "normal");
}

/// A pane keeps one view behind its front. A hidden shell that comes back in
/// front of another shell keeps that shell, and the file behind it goes.
#[test]
fn a_shell_shown_over_another_shell_ends_the_view_behind_that_one() {
    let mut h = stoat::test_harness::TestHarness::default();
    let hidden = hide_a_live_terminal(&mut h);
    let ws = h.stoat.active_workspace_mut();
    ws.panes.split(stoat::pane::Axis::Vertical);
    h.open_file(Path::new("/a.txt"));
    let shell = h.open_shell();

    show_terminal(&mut h.stoat, hidden, OpenIntent::Replace);

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            focused_view_terminal(&h),
            ws.panes.pane(ws.panes.focus()).prev_view.clone(),
            ws.editors.len(),
        ),
        (hidden, Some(View::Terminal(shell)), 1),
    );
}

/// While a large file from a shell still reads, the shell stands in front of
/// its own record. A second shell there covers the first and leaves it alive.
#[test]
fn a_second_shell_keeps_the_first_while_its_file_still_reads() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.fake_fs()
        .insert_file("/huge.txt", vec![b'x'; (1 << 20) + 16]);
    let first = h.open_shell();
    h.hold_blocking();
    h.open_from_shell(first, Path::new("/huge.txt"));

    let second = h.open_shell();

    let ws = h.stoat.active_workspace();
    assert_eq!(
        (
            first != second,
            ws.terms.contains_key(first),
            ws.panes.pane(ws.panes.focus()).prev_view.clone(),
        ),
        (true, true, Some(View::Terminal(first))),
    );
}

/// Cover a live shell in a second pane, run `before`, dispatch `close`,
/// and report whether the session lives on and whether its child was
/// killed.
fn close_over_a_covered_shell(
    close: &dyn stoat_action::Action,
    before: impl FnOnce(&mut Stoat, TermId),
) -> (bool, bool) {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat
        .active_workspace_mut()
        .panes
        .split(stoat::pane::Axis::Vertical);
    let hidden = hide_a_live_terminal(&mut h);
    before(&mut h.stoat, hidden);

    stoat::action_handlers::dispatch(&mut h.stoat, close);
    h.settle();

    (
        h.stoat.active_workspace().terms.contains_key(hidden),
        h.fake_terminal().was_killed(),
    )
}

#[test]
fn a_dead_recorded_shell_spawns_a_fresh_one() {
    let mut h = stoat::test_harness::TestHarness::default();
    let hidden = hide_a_live_terminal(&mut h);
    h.stoat.active_workspace_mut().terms.remove(hidden);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);

    assert_ne!(
        focused_view_terminal(&h),
        hidden,
        "a record outliving its session is no shell to return to",
    );
    assert_eq!(h.fake_terminal_host().spawns().len(), 2);
}

/// Hide a shell, then have `show_elsewhere` put it on another surface, and
/// assert the action spawns rather than returning to it.
fn refuses_a_shell_shown_elsewhere(show_elsewhere: impl FnOnce(&mut Stoat, TermId)) {
    let mut h = stoat::test_harness::TestHarness::default();
    let hidden = hide_a_live_terminal(&mut h);
    let covered = h.stoat.active_workspace().panes.focus();

    show_elsewhere(&mut h.stoat, hidden);
    h.stoat.active_workspace_mut().panes.set_focus(covered);

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);

    assert_ne!(
        focused_view_terminal(&h),
        hidden,
        "one PTY driven from two surfaces fights over its input",
    );
    assert_eq!(h.fake_terminal_host().spawns().len(), 2);
}

#[test]
fn a_shell_another_pane_shows_spawns_a_fresh_one() {
    refuses_a_shell_shown_elsewhere(|stoat, hidden| {
        let ws = stoat.active_workspace_mut();
        let side = ws.panes.split(stoat::pane::Axis::Vertical);
        ws.panes.pane_mut(side).view = View::Terminal(hidden);
    });
}

#[test]
fn a_shell_a_dock_shows_spawns_a_fresh_one() {
    refuses_a_shell_shown_elsewhere(show_in_a_dock);
}

#[test]
fn a_shell_another_tab_shows_spawns_a_fresh_one() {
    refuses_a_shell_shown_elsewhere(|stoat, hidden| {
        stoat::action_handlers::dispatch(stoat, &stoat_action::NewTab);
        let ws = stoat.active_workspace_mut();
        let pane = ws.panes.focus();
        ws.panes.pane_mut(pane).view = View::Terminal(hidden);
        stoat::action_handlers::dispatch(stoat, &stoat_action::PrevTab);
    });
}

#[test]
fn a_shell_a_window_shows_spawns_a_fresh_one() {
    refuses_a_shell_shown_elsewhere(|stoat, hidden| {
        let w = stoat.windows.open("w2".to_owned());
        stoat.focus_window(w);
        let ws = stoat.active_workspace_mut();
        let pane = ws.panes.focus();
        ws.panes.pane_mut(pane).view = View::Terminal(hidden);
        stoat.focus_window(MAIN_WINDOW);
    });
}

/// Show `term` in a hidden dock, a surface that keeps the session alive
/// with no pane on it.
fn show_in_a_dock(stoat: &mut Stoat, term: TermId) {
    use stoat::pane::{DockPanel, DockSide, DockVisibility};

    stoat.active_workspace_mut().docks.insert(DockPanel {
        view: View::Terminal(term),
        side: DockSide::Right,
        visibility: DockVisibility::Hidden,
        default_width: 30,
        window: MAIN_WINDOW_NAME.to_owned(),
        area: Default::default(),
    });
}

/// A terminal that moves to another window drops the grid its pool had in
/// the window it left, and its screen fits its pane in the window it joins.
#[test]
fn a_moved_terminal_is_fitted_to_its_window() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    with_extended_windows(&mut h.stoat);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::SplitRight);
    let term = {
        let ws = h.stoat.active_workspace_mut();
        let (session, _) = fake_term_session(10, 20);
        let term = ws.terms.insert(session);
        let pane = ws.panes.focus();
        ws.panes.pane_mut(pane).view = View::Terminal(term);
        ws.term_pool_grids.insert(term, (5, 9));
        term
    };

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::DetachPane);

    let ws = h.stoat.active_workspace();
    let area = ws.panes.pane(ws.panes.focus()).area;
    let screen = &ws.terms[term].term;
    assert_eq!(
        (
            ws.term_pool_grids.get(&term),
            (screen.rows(), screen.cols())
        ),
        (None, (usize::from(area.height), usize::from(area.width))),
    );
}

/// A terminal moved to another workspace keeps its session and drops the pool
/// grid its pane reported, and what its reader reports under the workspace it
/// left lands where it went.
#[test]
fn a_moved_terminal_keeps_its_session_and_its_output_follows_it() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let (session_id, term, token) = a_session_terminal(&mut h);
    h.stoat.workspaces[session_id]
        .term_pool_grids
        .insert(term, (5, 9));
    let holder = h.stoat.ensure_global_holder();
    let moved = h
        .stoat
        .move_term(session_id, term, holder)
        .expect("the terminal should move");

    h.stoat
        .pty_tx
        .try_send(PtyNotification::TermOutput {
            workspace: session_id,
            agent_id: term,
            data: b"hi".to_vec(),
        })
        .expect("the channel should have room");
    h.settle();

    let origin = &h.stoat.workspaces[session_id];
    let landed = &h.stoat.workspaces[holder].terms[moved];
    let start: String = landed
        .term
        .row(0)
        .iter()
        .take(2)
        .map(|cell| cell.ch)
        .collect();
    assert_eq!(
        (
            (origin.terms.len(), origin.term_pool_grids.len()),
            landed.token == token,
            start,
            h.stoat.term_route(session_id, term),
        ),
        ((0, 0), true, "hi".to_owned(), (holder, moved)),
        "the terminal should keep its session and take its reader's output where it went",
    );
}

/// The holder's panes show in whichever session is shown, so output of a
/// terminal that a Global Pane shows marks the frame dirty.
#[test]
fn output_of_a_global_terminal_marks_the_frame_dirty() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let (session_id, term, _, moved) = a_terminal_in_the_holder(&mut h);
    h.stoat
        .add_global_pane(MAIN_WINDOW, View::Terminal(moved))
        .expect("the main window should be open");

    let effect = h
        .stoat
        .handle_pty_notification(PtyNotification::TermOutput {
            workspace: session_id,
            agent_id: term,
            data: b"hi".to_vec(),
        });

    assert_eq!(
        (effect, h.stoat.pty_dirty),
        (UpdateEffect::None, true),
        "output that a Global Pane shows should mark the frame dirty",
    );
}

/// A terminal moved away and back keeps one route, from the pair its reader
/// was spawned with to where the terminal is now.
#[test]
fn a_terminal_moved_twice_is_still_routed_from_its_first_home() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let (session_id, term, _) = a_session_terminal(&mut h);
    let holder = h.stoat.ensure_global_holder();
    let moved = h
        .stoat
        .move_term(session_id, term, holder)
        .expect("the terminal should move");
    let back = h
        .stoat
        .move_term(holder, moved, session_id)
        .expect("the terminal should move back");

    assert_eq!(
        h.stoat.term_routes,
        HashMap::from([((session_id, term), (session_id, back))]),
        "the route should run from the reader's pair to where the terminal is",
    );
}

/// A move to a workspace that is gone moves nothing.
#[test]
fn a_terminal_moved_to_a_closed_workspace_stays_put() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let (session_id, term, _) = a_session_terminal(&mut h);

    let moved = h.stoat.move_term(session_id, term, WorkspaceId::default());

    assert_eq!(
        (
            moved,
            h.stoat.workspaces[session_id].terms.contains_key(term),
            h.stoat.term_routes.len(),
        ),
        (None, true, 0),
        "a move to a closed workspace should leave the terminal where it is",
    );
}

/// A Global terminal whose child exits takes its Global Pane, and with the
/// window's last one the window's column, and leaves the session's panes.
#[test]
fn a_global_terminal_that_exits_takes_its_pane_and_its_column() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let (session_id, term, holder, moved) = a_terminal_in_the_holder(&mut h);
    h.stoat
        .add_global_pane(MAIN_WINDOW, View::Terminal(moved))
        .expect("the main window should be open");
    let panes = h.stoat.workspaces[session_id].panes.split_pane_ids().len();

    let effect = h
        .stoat
        .handle_pty_notification(PtyNotification::TermExited {
            workspace: session_id,
            term_id: term,
        });

    assert_eq!(
        (
            effect,
            h.stoat.global_column(MAIN_WINDOW).is_none(),
            h.stoat.workspaces[holder].terms.len(),
            h.stoat.term_routes.len(),
            h.stoat.workspaces[session_id].panes.split_pane_ids().len(),
        ),
        (UpdateEffect::Redraw, true, 0, 0, panes),
        "the exit should repaint without the Global Pane, its column and the terminal, and leave the session's panes",
    );
}

/// A Global terminal that no Global Pane shows goes when its child exits,
/// and nothing on screen changes.
#[test]
fn a_global_terminal_no_pane_shows_goes_without_a_repaint_when_it_exits() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let (session_id, term, holder, _) = a_terminal_in_the_holder(&mut h);

    let effect = h
        .stoat
        .handle_pty_notification(PtyNotification::TermExited {
            workspace: session_id,
            term_id: term,
        });

    assert_eq!(
        (effect, h.stoat.workspaces[holder].terms.len()),
        (UpdateEffect::None, 0),
        "the exit of a terminal no pane shows should drop it without a repaint",
    );
}

/// A live terminal of the active session that no pane shows, with the
/// session's id and the token its child was spawned with.
fn a_session_terminal(h: &mut stoat::test_harness::TestHarness) -> (WorkspaceId, TermId, u64) {
    let (session, _) = fake_term_session(24, 80);
    let token = session.token;
    let workspace = h.stoat.active_workspace;
    let term = h.stoat.workspaces[workspace].terms.insert(session);
    (workspace, term, token)
}

/// A live terminal spawned in the active session and held by the holder of
/// Global Panes, as the session's id, the id its reader reports with, the
/// holder's id, and the terminal's id in the holder.
fn a_terminal_in_the_holder(
    h: &mut stoat::test_harness::TestHarness,
) -> (WorkspaceId, TermId, WorkspaceId, TermId) {
    let (session_id, term, _) = a_session_terminal(h);
    let holder = h.stoat.ensure_global_holder();
    let moved = h
        .stoat
        .move_term(session_id, term, holder)
        .expect("the terminal should move");
    (session_id, term, holder, moved)
}

#[test]
fn terminal_spawn_resolves_shell_from_env() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.fake_env().set("SHELL", "/bin/fakesh");

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);

    let spawns = h.fake_terminal_host().spawns();
    assert_eq!(spawns.len(), 1, "the terminal action spawns one session");
    assert_eq!(
        spawns[0].program, "/bin/fakesh",
        "the program resolves from $SHELL through EnvHost, not the real environment",
    );
    assert!(
        spawns[0].args.is_empty(),
        "an env-resolved shell launches with no args",
    );
}

#[test]
fn terminal_spawn_carries_the_session_triple() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.set_agent_socket_dir("/state".into());

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);

    let ws = h.stoat.active_workspace();
    let View::Terminal(term_id) = ws.panes.pane(ws.panes.focus()).view else {
        panic!("focused pane should hold a terminal view");
    };
    let expected = vec![
        ("TERM".to_string(), "xterm-256color".to_string()),
        ("STOAT_SESSION".to_string(), ws.uid.to_string()),
        (
            "STOAT_AGENT_SOCK".to_string(),
            format!("/state/agent-{}.sock", ws.uid),
        ),
        (
            "STOAT_TERM_ID".to_string(),
            ws.terms[term_id].token.to_string(),
        ),
    ];

    let spawns = h.fake_terminal_host().spawns();
    assert_eq!(spawns.len(), 1);
    assert_eq!(
        spawns[0].env, expected,
        "the shell is told which instance, socket, and terminal pane owns it",
    );
}

// The server task is enqueued but never polled, since it needs a live
// reactor. The directory is a path nothing binds.
#[test]
fn a_terminal_spawn_serves_its_workspaces_socket() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat
        .set_agent_socket_dir("/stoat-test-never-served".into());
    h.stoat.set_serve_agent_sockets(true);
    let uid = h.stoat.active_workspace().uid();

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);

    assert_eq!(
        h.stoat.agent_servers.keys().collect::<Vec<_>>(),
        vec![&uid],
        "the shell's env names this socket, so something has to be on it",
    );
}

#[test]
fn terminal_spawn_omits_the_session_triple_without_a_socket_dir() {
    let mut h = stoat::test_harness::TestHarness::default();

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);

    let spawns = h.fake_terminal_host().spawns();
    assert_eq!(spawns.len(), 1);
    assert_eq!(
        spawns[0].env,
        vec![("TERM".to_string(), "xterm-256color".to_string())],
        "no socket dir means no parent instance to name",
    );
}

#[test]
fn terminal_shell_setting_beats_env() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.fake_env().set("SHELL", "/bin/fakesh");
    h.stoat.settings.terminal_shell = Some("/bin/zsh".to_owned());
    h.stoat.settings.terminal_args = Some(args(&["-l"]));

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::Terminal);

    let spawns = h.fake_terminal_host().spawns();
    assert_eq!(spawns.len(), 1);
    assert_eq!(
        spawns[0].program, "/bin/zsh",
        "the terminal.shell setting overrides the seeded $SHELL",
    );
    assert_eq!(
        spawns[0].args,
        args(&["-l"]),
        "terminal.args accompany the setting-resolved shell",
    );
}

#[test]
fn respawn_replaces_dead_terminal_with_live_session() {
    use stoat::term_session::TermId;

    let mut h = stoat::test_harness::TestHarness::default();
    let fake = Arc::new(stoat::host::FakeTerminalSession::new());
    h.stoat.terminal_host = Arc::new(stoat::host::FakeTerminalHost::new(fake));
    h.allow_host_swap();

    // A restored terminal pane names a session id that no longer exists.
    let ws = h.stoat.active_workspace_mut();
    let pane = ws.panes.focus();
    let dead_id = TermId::default();
    ws.panes.pane_mut(pane).view = View::Terminal(dead_id);

    respawn_terminal_panes(&mut h.stoat);

    let ws = h.stoat.active_workspace();
    let View::Terminal(new_id) = ws.panes.pane(pane).view else {
        panic!("dead terminal pane should be respawned as a terminal");
    };
    assert_ne!(new_id, dead_id, "respawned with a fresh session id");
    assert!(ws.terms.contains_key(new_id), "fresh session is stored");
}

#[test]
fn respawn_reaches_a_terminal_in_a_parked_tab() {
    use stoat::term_session::TermId;

    let mut h = stoat::test_harness::TestHarness::default();
    let fake = Arc::new(stoat::host::FakeTerminalSession::new());
    h.stoat.terminal_host = Arc::new(stoat::host::FakeTerminalHost::new(fake));
    h.allow_host_swap();

    // The terminal sits in tab 0, which parks once a second tab opens.
    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    let pane = ws.panes.focus();
    ws.panes.pane_mut(pane).view = View::Terminal(TermId::default());
    ws.new_tab(&executor);

    respawn_terminal_panes(&mut h.stoat);

    let ws = h.stoat.active_workspace();
    let parked = ws.tabs[0].parked.as_ref().expect("tab 0 parks");
    let View::Terminal(id) = parked.pane(pane).view else {
        panic!("the parked terminal pane stays a terminal");
    };
    assert_eq!(
        (
            id != TermId::default(),
            ws.terms.contains_key(id),
            ws.terms.len()
        ),
        (true, true, 1),
        "the parked pane names a fresh live session, the only one",
    );
}

/// A restore brings a window's layout back parked under its name, so a dead
/// terminal there gets a fresh session as one in a parked tab does.
#[test]
fn respawn_reaches_a_terminal_in_a_parked_window_layout() {
    let mut h = stoat::test_harness::TestHarness::default();
    let fake = Arc::new(stoat::host::FakeTerminalSession::new());
    h.stoat.terminal_host = Arc::new(stoat::host::FakeTerminalHost::new(fake));
    h.allow_host_swap();

    let executor = h.stoat.executor.clone();
    let ws = h.stoat.active_workspace_mut();
    ws.seat_layout(LayoutSlot::Window("w2".into()), &executor);
    let pane = ws.panes.focus();
    ws.panes.pane_mut(pane).view = View::Terminal(TermId::default());
    ws.seat_layout(LayoutSlot::Main, &executor);

    respawn_terminal_panes(&mut h.stoat);

    let ws = h.stoat.active_workspace();
    let View::Terminal(id) = ws.window_layouts["w2"].pane(pane).view else {
        panic!("the parked window's terminal pane stays a terminal");
    };
    assert_eq!(
        (
            id != TermId::default(),
            ws.terms.contains_key(id),
            ws.terms.len()
        ),
        (true, true, 1),
        "the parked window's pane should hold a fresh live session, the only one",
    );
}
