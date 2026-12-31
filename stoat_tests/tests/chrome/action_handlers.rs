use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use std::{path::Path, sync::Arc, time::Duration};
use stoat::{
    EventLoop,
    action_handlers::{close_topmost_modal, dispatch, workspace},
    app::{Stoat, UpdateEffect, focused_editor_mut},
    buffer::OPS_COMPACT_THRESHOLD,
    event_loop,
    file_content::{OpenContent, read_open_content, read_text_via_host},
    host::{FakeTerminalSession, FsHost},
    jumplist,
    keymap_state::{ActiveModal, active_modal},
    multi_buffer::MultiBuffer,
    pane::{
        Axis, DockPanel, DockSide, DockVisibility, FloatSize, FocusTarget, Pane, PaneId, Placement,
        View,
    },
    rebase::{ActiveRebase, RebasePause, RebaseState},
    review_walk::{ReturnRef, ReviewWalk},
    selection::SelectionsCollection,
    table::TABLE_RUN_DEBOUNCE,
    term_session::TermId,
    test_fixture::{fake_term_session, table::SALES_CSV, with_extended_windows},
    test_harness::{draw_type_at_full_cell, editor, keys, stoat},
    view_lifecycle::scratch_editor_view,
    window::{MAIN_WINDOW, MAIN_WINDOW_NAME, WindowId},
    workspace::{Workspace, view_kind},
};
use stoat_action::{
    Action, CloseOtherPanes, ClosePane, DetachPane, DiffFiles, FloatToggle, FocusLeft, FocusPane,
    FocusRight, ForceQuit, ForceQuitAll, JumpBackward, MoveDown, MovePaneLeft, MovePaneNext,
    MovePaneRight, NewTab, OpenFile, OpenFileFinderHSplit, OpenFileFinderVSplit, OpenSearchInput,
    PageUp, PrevTab, Quit, QuitAll, ReattachPane, RecordMacro, RenameWorkspace, ReplayMacro,
    SaveSelection, SendPaneNextWindow, SendPanePrevWindow, SetTheme, SpawnClaude, SplitNewRight,
    SplitRight, TogglePaneGlobal, TogglePaneWiden,
};
use stoat_config::Settings;
use stoat_scheduler::TestScheduler;
use stoat_text::{Bias, BufferId, SelectionGoal};
use stoatty_protocol::window_ipc::WindowIpcEvent;

fn stoat_with_config(user: Option<String>) -> Stoat {
    draw_type_at_full_cell();
    let scheduler = Arc::new(TestScheduler::new());
    let mut stoat = Stoat::new_with_user_config(
        scheduler.executor(),
        Settings::default(),
        std::path::PathBuf::new(),
        user,
        Vec::new(),
        None,
    );
    stoat.update(Event::Resize(80, 24));
    // Stands in for the ident handshake, as the shared harness does, so
    // these read as a real stoatty session rather than a foreign terminal.
    stoat.stoatty = true;
    stoat
}

/// A preview session bakes its syntax colors at build, so a theme switch
/// has to drop the cached ones and anything already building. Leaving them
/// would paint the old theme's colors under the new one.
#[test]
fn set_theme_drops_the_cached_commit_previews() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_linear_history("/repo", &[("a1b2c3d4", "one", &[("a.rs", "fn a() {}\n")])]);
    h.open_commits("/repo");

    {
        let ws = h.stoat.active_workspace_mut();
        let commits = ws.focused_commits_mut().expect("the commits view is open");
        let doc = Arc::new(stoat::review_session::DiffDocument::default());
        commits.preview_sessions.insert("a1b2c3d4".into(), doc);
        commits.requested_preview = Some("a1b2c3d4".into());
        assert!(
            commits.preview_sessions.mark_used("a1b2c3d4"),
            "the session is cached before the switch"
        );
    }

    dispatch(
        &mut h.stoat,
        &SetTheme {
            name: "default_dark".into(),
        },
    );

    let ws = h.stoat.active_workspace_mut();
    let commits = ws.focused_commits_mut().expect("still open");
    assert_eq!(
        (
            commits.preview_sessions.mark_used("a1b2c3d4"),
            commits.requested_preview.is_some(),
        ),
        (false, false),
        "the switch dropped the cached session and the pending request"
    );
}
#[test]
fn set_theme_switches_active_theme() {
    use ratatui::style::Color;
    use stoat::theme::scope::UI_TEXT;

    let mut stoat = stoat_with_config(Some("theme mine { ui.text.fg = \"#abcdef\"; }".to_string()));
    assert_eq!(stoat.theme.name, "ermine_night");

    let effect = dispatch(
        &mut stoat,
        &SetTheme {
            name: "mine".to_string(),
        },
    );
    assert_eq!(effect, UpdateEffect::Redraw);
    assert_eq!(stoat.theme.name, "mine");
    assert_eq!(
        stoat.theme.get(UI_TEXT).fg,
        Some(Color::Rgb(0xab, 0xcd, 0xef))
    );
}

/// The foreground a retained tree-sitter token channel currently resolves
/// `keyword`-scoped tokens to, and how many tokens carry that scope.
fn keyword_channel_color(
    h: &mut stoat::test_harness::TestHarness,
) -> (Option<ratatui::style::Color>, usize) {
    let keyword = stoat::display_map::syntax_theme::highlight_id_for_key("keyword")
        .expect("keyword is a theme key");
    let style_id = h
        .stoat
        .syntax_styles
        .id_for_highlight(keyword)
        .expect("keyword resolves");

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    let snapshot = editor.display_map.snapshot();
    let channels = snapshot.semantic_token_highlights();
    let color = channels
        .values()
        .next()
        .map(|channel| channel.interner[style_id].foreground)
        .unwrap_or_default();
    let count = channels
        .values()
        .flat_map(|channel| channel.iter())
        .filter(|token| token.style == style_id)
        .count();
    (color, count)
}

/// A theme switch recolors tokens already on screen, with no edit to force
/// a reparse. This is the reported bug: a keyword kept the previous theme's
/// color, and further switches never reset it.
#[test]
fn set_theme_recolors_retained_tree_sitter_tokens() {
    let mut h = stoat::test_harness::TestHarness::with_size(24, 4);
    let path = std::path::PathBuf::from("/theme-swap/a.rs");
    h.fake_fs()
        .insert_files(std::iter::once((path.clone(), b"fn a() {}\n".as_slice())));
    h.stoat.active_workspace_mut().git_root = "/theme-swap".into();
    h.open_file(&path);
    h.snapshot();

    let (dark, count) = keyword_channel_color(&mut h);
    assert!(count > 0, "the parse produced keyword-scoped tokens");

    dispatch(
        &mut h.stoat,
        &SetTheme {
            name: "gruvbox-light".to_string(),
        },
    );
    let (light, after) = keyword_channel_color(&mut h);
    assert_eq!(after, count, "the same tokens are retained, not dropped");
    assert_ne!(
        light, dark,
        "the retained channel resolves keywords through the new theme"
    );

    dispatch(
        &mut h.stoat,
        &SetTheme {
            name: "ermine_night".to_string(),
        },
    );
    assert_eq!(
        keyword_channel_color(&mut h).0,
        dark,
        "switching back restores the original color rather than sticking"
    );
}

/// A parse takes the style table of its start along. The JSON file is colored
/// by the parse of its document, the Rust file by its tree.
#[test]
fn a_parse_that_a_theme_switch_overtakes_lands_in_the_new_theme() {
    let themed = |name| {
        let mut h = stoat::test_harness::TestHarness::with_size(80, 8);
        let path = h.write_file(name, "{\"a\": 1}\n");
        h.open_file(&path);
        h.snapshot();

        h.hold_blocking();
        h.edit_focused(0..0, " ");
        h.snapshot();
        h.advance_clock(TABLE_RUN_DEBOUNCE);
        dispatch(
            &mut h.stoat,
            &SetTheme {
                name: "gruvbox-light".to_string(),
            },
        );
        h.run_held_blocking();
        h.settle();
        h.snapshot();

        let interner = h.stoat.syntax_styles.interner.clone();
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        let snapshot = editor.display_map.snapshot();
        snapshot
            .semantic_token_highlights()
            .values()
            .map(|channel| !channel.is_empty() && Arc::ptr_eq(&channel.interner, &interner))
            .collect::<Vec<_>>()
    };
    assert_eq!(["a.rs", "a.json"].map(themed), [[true], [true]]);
}

/// A saved config can bring another theme. The tokens on the screen take it as
/// they do from `:theme`, and so do the pages that a terminal buffers.
#[test]
fn a_config_reload_recolors_retained_tree_sitter_tokens() {
    let mut h = stoat::test_harness::TestHarness::with_size(24, 4);
    let path = h.write_file("a.rs", "fn a() {}\n");
    h.open_file(&path);
    h.snapshot();
    let before = keyword_channel_color(&mut h);

    h.stoat
        .reload_user_config("on init { theme = \"gruvbox-light\"; }");
    assert_eq!(h.stoat.theme_epoch, 1, "the reload should stale the pages");
    let reloaded = keyword_channel_color(&mut h);
    assert_ne!(reloaded, before, "the reload should recolor the keyword");

    dispatch(
        &mut h.stoat,
        &SetTheme {
            name: "gruvbox-light".to_string(),
        },
    );
    assert_eq!(reloaded, keyword_channel_color(&mut h));
}

/// A minimap class is a theme-key index, so what a strip holds means the
/// same under any palette. Rebuilding it re-resolves every token on the run
/// loop and re-sends every line for a change of colors alone.
#[test]
fn set_theme_keeps_the_minimap_and_re_declares_its_palette() {
    use stoat::{apc_emit, minimap::emit::emit_minimap, test_fixture::drain_apc};
    use stoatty_protocol::command::Command;

    let mut h = stoat::test_harness::TestHarness::with_size(120, 24);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);

    let root = std::path::PathBuf::from("/theme-minimap");
    let path = root.join("a.rs");
    h.fake_fs()
        .insert_file(&path, b"fn a() {}\nfn b() {}\nfn c() {}\n");
    h.stoat.active_workspace_mut().git_root = root;
    h.open_file(&path);
    h.settle();

    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    emit_minimap(&mut h.stoat);
    let built = drain_apc(&mut rx);
    assert!(
        built
            .iter()
            .any(|cmd| matches!(cmd, Command::MinimapLines(_))),
        "the strip is built before the switch, got {built:?}",
    );

    let stores: Vec<(u32, u64)> = h
        .stoat
        .surface
        .ledger
        .minimap_content
        .values()
        .map(|content| (content.content_id(), content.synced_version()))
        .collect();
    assert!(!stores.is_empty(), "a strip is held for the open buffer");
    let palette = |cmds: &[Command]| {
        cmds.iter().find_map(|cmd| match cmd {
            Command::Minimap(strip) => Some(strip.palette.clone()),
            _ => None,
        })
    };
    let before = palette(&built).expect("the strip was declared");

    dispatch(
        &mut h.stoat,
        &SetTheme {
            name: "gruvbox-light".to_string(),
        },
    );
    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    emit_minimap(&mut h.stoat);
    let after = drain_apc(&mut rx);

    assert_eq!(
        h.stoat
            .surface
            .ledger
            .minimap_content
            .values()
            .map(|content| (content.content_id(), content.synced_version()))
            .collect::<Vec<_>>(),
        stores,
        "every strip is kept where it was",
    );
    assert!(
        !after
            .iter()
            .any(|cmd| matches!(cmd, Command::MinimapLines(_))),
        "and no line is re-sent, got {after:?}",
    );
    assert!(
        palette(&after).is_some_and(|palette| palette != before),
        "while the strip is re-declared in the new theme's colors",
    );

    // A config reload replaces the theme by the other door and keeps the
    // same invariant.
    h.stoat
        .reload_user_config("theme mine { ui.text.fg = \"#123456\"; }");
    let _ = h.stoat.render();
    apc_emit::emit_apc_scene(&mut h.stoat);
    emit_minimap(&mut h.stoat);
    let reloaded = drain_apc(&mut rx);

    assert_eq!(
        h.stoat
            .surface
            .ledger
            .minimap_content
            .values()
            .map(|content| (content.content_id(), content.synced_version()))
            .collect::<Vec<_>>(),
        stores,
        "a reload keeps them too",
    );
    assert!(
        !reloaded
            .iter()
            .any(|cmd| matches!(cmd, Command::MinimapLines(_))),
        "and re-sends no line, got {reloaded:?}",
    );
}

#[test]
fn gruvbox_light_is_selectable_as_a_builtin() {
    use ratatui::style::Color;
    use stoat::theme::scope::UI_BACKGROUND;

    let mut stoat = stoat_with_config(None);

    dispatch(
        &mut stoat,
        &SetTheme {
            name: "gruvbox-light".to_string(),
        },
    );

    assert_eq!(stoat.theme.name, "gruvbox-light");
    assert_eq!(
        stoat.theme.get(UI_BACKGROUND).bg,
        Some(Color::Rgb(0xfb, 0xf1, 0xc7)),
        "the builtin carries its light background through the import",
    );
}

#[test]
fn one_light_is_selectable_as_a_builtin() {
    use ratatui::style::Color;
    use stoat::theme::scope::UI_BACKGROUND;

    let mut stoat = stoat_with_config(None);

    dispatch(
        &mut stoat,
        &SetTheme {
            name: "one-light".to_string(),
        },
    );

    assert_eq!(stoat.theme.name, "one-light");
    assert_eq!(
        stoat.theme.get(UI_BACKGROUND).bg,
        Some(Color::Rgb(0xfa, 0xfa, 0xfa)),
        "the builtin carries its light background through the import",
    );
}

#[test]
fn a_theme_switch_pushes_its_colors_as_terminal_defaults() {
    let mut stoat = stoat_with_config(Some(
        "theme mine { ui.text.fg = \"#abcdef\"; ui.background.bg = \"#123456\"; }".to_string(),
    ));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    stoat.set_apc_tx(tx);

    dispatch(
        &mut stoat,
        &SetTheme {
            name: "mine".to_string(),
        },
    );

    let sent: Vec<u8> = std::iter::from_fn(|| rx.try_recv().ok())
        .flatten()
        .collect();
    assert_eq!(
        sent,
        b"\x1b]10;#abcdef\x1b\\\x1b]11;#123456\x1b\\".to_vec(),
        "the switch hands the terminal both defaults, foreground then background",
    );
}

#[test]
fn a_theme_without_a_background_pushes_only_the_foreground() {
    let mut stoat = stoat_with_config(Some("theme mine { ui.text.fg = \"#abcdef\"; }".to_string()));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    stoat.set_apc_tx(tx);

    dispatch(
        &mut stoat,
        &SetTheme {
            name: "mine".to_string(),
        },
    );

    let sent: Vec<u8> = std::iter::from_fn(|| rx.try_recv().ok())
        .flatten()
        .collect();
    assert_eq!(
        sent,
        b"\x1b]10;#abcdef\x1b\\".to_vec(),
        "a color the theme does not define is left to the terminal",
    );
}

/// The pool content versions hash `theme_epoch`, so it has to move on a
/// real switch and hold still on a failed one. Otherwise a buffered page
/// either glides back in the old theme's colors or refills for nothing.
#[test]
fn set_theme_bumps_the_epoch_only_when_it_switches() {
    let mut stoat = stoat_with_config(Some("theme mine { ui.text.fg = \"#abcdef\"; }".to_string()));
    assert_eq!(stoat.theme_epoch, 0, "a fresh session starts at zero");

    dispatch(
        &mut stoat,
        &SetTheme {
            name: "mine".to_string(),
        },
    );
    assert_eq!(stoat.theme_epoch, 1, "a switch stales every buffered page");

    dispatch(
        &mut stoat,
        &SetTheme {
            name: "nonexistent".to_string(),
        },
    );
    assert_eq!(
        stoat.theme_epoch, 1,
        "a theme that failed to load repaints nothing, so nothing is staled",
    );
}

/// The paint generation moves when something a pane paints from outside its
/// display map moves, and holds otherwise.
///
/// The theme, the settings the renderer reads directly, and the search
/// query all reach the screen without passing through a display layer, so a
/// cache keyed on the display snapshot alone would hold a pane still
/// through a theme switch.
#[test]
fn a_theme_or_config_install_moves_the_paint_generation() {
    let mut stoat = stoat_with_config(Some("theme mine { ui.text.fg = \"#abcdef\"; }".to_string()));
    assert_eq!(stoat.paint_generation, 0, "a fresh session starts at zero");

    dispatch(
        &mut stoat,
        &SetTheme {
            name: "mine".to_string(),
        },
    );
    assert_eq!(stoat.paint_generation, 1, "a theme switch repaints panes");

    dispatch(
        &mut stoat,
        &SetTheme {
            name: "nonexistent".to_string(),
        },
    );
    assert_eq!(
        stoat.paint_generation, 1,
        "a theme that failed to load repaints nothing",
    );

    stoat.reload_user_config("theme mine { ui.text.fg = \"#123456\"; }");
    assert_eq!(
        stoat.paint_generation, 2,
        "a reload replaces the theme and the settings the renderer reads",
    );

    stoat.reload_user_config("this is not config {{{");
    assert_eq!(
        stoat.paint_generation, 2,
        "a parse failure keeps the current config, so it repaints nothing",
    );
}

#[test]
fn set_theme_unknown_keeps_theme_and_warns() {
    let mut stoat = stoat_with_config(None);
    assert_eq!(stoat.theme.name, "ermine_night");

    dispatch(
        &mut stoat,
        &SetTheme {
            name: "nonexistent".to_string(),
        },
    );
    assert_eq!(
        stoat.theme.name, "ermine_night",
        "an unknown theme keeps the current one",
    );
    assert!(
        stoat.pending_message.is_some(),
        "an unknown theme sets a status message",
    );
}

#[test]
fn dispatch_quit() {
    assert_eq!(dispatch(&mut stoat(), &Quit), UpdateEffect::Quit);
}

#[test]
fn dispatch_quit_with_splits_closes_pane() {
    let mut stoat = stoat();
    dispatch(&mut stoat, &SplitRight);
    assert_eq!(stoat.active_workspace().panes.pane_count(), 2);
    assert_eq!(dispatch(&mut stoat, &Quit), UpdateEffect::Redraw);
    assert_eq!(stoat.active_workspace().panes.pane_count(), 1);
}

#[test]
fn quit_on_the_last_pane_refuses_over_unsaved_edits() {
    let mut stoat = stoat();
    editor::seed_focused_buffer(&mut stoat, "unsaved");
    assert_eq!(
        (
            dispatch(&mut stoat, &Quit),
            stoat.pending_message.as_deref()
        ),
        (
            UpdateEffect::Redraw,
            Some("1 unsaved buffer remaining: <scratch>")
        )
    );
}

#[test]
fn force_quit_exits_over_unsaved_edits() {
    let mut stoat = stoat();
    editor::seed_focused_buffer(&mut stoat, "unsaved");
    assert_eq!(dispatch(&mut stoat, &ForceQuit), UpdateEffect::Quit);
}

/// A quit on the only pane of an Extended Window empties the pane, and the
/// window and the process stay.
#[test]
fn quit_on_a_window_s_last_pane_empties_it_and_keeps_the_window() {
    let mut h = a_txt_split();
    dispatch(&mut h.stoat, &DetachPane);

    let effect = dispatch(&mut h.stoat, &Quit);

    assert_eq!(
        (
            effect,
            h.stoat.windows.len(),
            focused_window_name(&h),
            lone_scratch(&mut h.stoat),
            h.stoat.in_window(MAIN_WINDOW, |stoat| {
                stoat.active_workspace().panes.split_pane_ids().len()
            }),
        ),
        (UpdateEffect::Redraw, 2, "w2".to_owned(), true, 1),
    );
}

/// A forced quit on the only pane of an Extended Window keeps the process,
/// and a buffer with unsaved edits that the pane showed stays.
#[test]
fn force_quit_on_a_window_s_last_pane_keeps_the_process() {
    let mut h = a_txt_split();
    dispatch(&mut h.stoat, &DetachPane);
    editor::seed_focused_buffer(&mut h.stoat, "unsaved");

    let effect = dispatch(&mut h.stoat, &ForceQuit);

    assert_eq!(
        (
            effect,
            h.stoat.windows.len(),
            h.stoat.active_workspace().buffers.dirty_buffers().len(),
        ),
        (UpdateEffect::Redraw, 2, 1),
    );
}

#[test]
fn quit_closes_one_of_two_panes_over_unsaved_edits() {
    let mut stoat = stoat();
    dispatch(&mut stoat, &SplitRight);
    editor::seed_focused_buffer(&mut stoat, "unsaved");
    assert_eq!(
        (
            dispatch(&mut stoat, &Quit),
            stoat.active_workspace().panes.pane_count(),
            stoat.pending_message.as_deref()
        ),
        (UpdateEffect::Redraw, 1, None)
    );
}

fn focused_buffer(stoat: &mut Stoat) -> BufferId {
    focused_editor_mut(stoat).expect("an editor").buffer_id
}

/// Open `/quit/a.rs` and give it unsaved edits, then open the clean
/// `/quit/b.rs` over it in the same pane. Returns both buffer ids.
fn open_unsaved_then_clean(h: &mut stoat::test_harness::TestHarness) -> (BufferId, BufferId) {
    h.fake_fs().insert_file("/quit/a.rs", "a\n");
    h.fake_fs().insert_file("/quit/b.rs", "b\n");
    h.open_file(Path::new("/quit/a.rs"));
    h.seed_focused_buffer("edited\n");
    let unsaved = focused_buffer(&mut h.stoat);
    h.open_file(Path::new("/quit/b.rs"));
    (unsaved, focused_buffer(&mut h.stoat))
}

/// The refused quit brings the unsaved edits into view, and a backward
/// jump returns to the clean buffer, as Helix's switch records the jump.
#[test]
fn quit_on_a_clean_last_pane_shows_the_first_unsaved_buffer() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (unsaved, clean) = open_unsaved_then_clean(&mut h);

    let effect = dispatch(&mut h.stoat, &Quit);
    let shown = focused_buffer(&mut h.stoat);
    let status = h.stoat.pending_message.clone();
    dispatch(&mut h.stoat, &JumpBackward);

    assert_eq!(
        (
            effect,
            shown,
            status.as_deref(),
            focused_buffer(&mut h.stoat)
        ),
        (
            UpdateEffect::Redraw,
            unsaved,
            Some("1 unsaved buffer remaining: a.rs"),
            clean
        )
    );
}

#[test]
fn quit_on_an_unsaved_last_pane_stays_on_it() {
    let mut h = stoat::test_harness::TestHarness::default();
    let (_, shown) = open_unsaved_then_clean(&mut h);
    h.seed_focused_buffer("edited\n");
    assert_eq!(
        (
            dispatch(&mut h.stoat, &Quit),
            focused_buffer(&mut h.stoat),
            h.stoat.pending_message.as_deref()
        ),
        (
            UpdateEffect::Redraw,
            shown,
            Some("2 unsaved buffers remaining: a.rs, b.rs")
        )
    );
}

/// The exit ends every workspace, so unsaved edits in another one refuse
/// it too. The pane stays, since those edits are not in this workspace.
#[test]
fn quit_on_the_last_pane_refuses_over_another_workspaces_unsaved_edits() {
    let mut h = stoat::test_harness::TestHarness::default();
    let home = h.stoat.active_workspace;
    let other = h.create_workspace();
    h.set_active_workspace(other);
    h.seed_focused_buffer("unsaved");
    h.set_active_workspace(home);
    let shown = focused_buffer(&mut h.stoat);
    assert_eq!(
        (
            dispatch(&mut h.stoat, &Quit),
            focused_buffer(&mut h.stoat),
            h.stoat.pending_message.as_deref()
        ),
        (
            UpdateEffect::Redraw,
            shown,
            Some("1 unsaved buffer remaining: <scratch>")
        )
    );
}

/// The space chord ends with a refused quit, as a Helix minor mode ends
/// after one key.
#[test]
fn a_refused_space_q_returns_to_normal_mode() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("unsaved");
    h.type_keys("space q");
    assert_eq!(
        (h.stoat.focused_mode(), h.stoat.pending_message.as_deref()),
        ("normal", Some("1 unsaved buffer remaining: <scratch>"))
    );
}

#[test]
fn move_pane_right_swaps_content_and_follows_focus() {
    let mut stoat = stoat();
    dispatch(&mut stoat, &SplitRight);
    let right = stoat.active_workspace().panes.focus();
    let left = {
        let ids = stoat.active_workspace().panes.split_pane_ids();
        *ids.iter().find(|&&id| id != right).expect("a left pane")
    };
    stoat.active_workspace_mut().panes.set_focus(left);
    let moved = editor::editor_id_in_pane(&stoat, left);

    dispatch(&mut stoat, &MovePaneRight);

    assert_eq!(
        stoat.active_workspace().panes.focus(),
        right,
        "focus follows the content into the right slot"
    );
    assert_eq!(
        editor::editor_id_in_pane(&stoat, right),
        moved,
        "the content moved with focus"
    );
    assert_eq!(
        stoat.active_workspace().panes.pane_count(),
        2,
        "no pane was created or destroyed"
    );
}

#[test]
fn move_pane_against_the_edge_reports_and_changes_nothing() {
    let mut stoat = stoat();
    dispatch(&mut stoat, &SplitRight);
    let right = stoat.active_workspace().panes.focus();
    let editor = editor::editor_id_in_pane(&stoat, right);

    dispatch(&mut stoat, &MovePaneRight);

    assert_eq!(
        stoat.active_workspace().panes.focus(),
        right,
        "focus unchanged"
    );
    assert_eq!(
        editor::editor_id_in_pane(&stoat, right),
        editor,
        "content unchanged"
    );
    assert_eq!(
        stoat.pending_message.as_deref(),
        Some("no pane in that direction")
    );
}

#[test]
fn move_pane_next_wraps_from_the_last() {
    let mut stoat = stoat();
    dispatch(&mut stoat, &SplitRight);
    dispatch(&mut stoat, &SplitRight);

    let ids = stoat.active_workspace().panes.split_pane_ids();
    let (first, last) = (ids[0], *ids.last().expect("panes"));
    stoat.active_workspace_mut().panes.set_focus(last);
    let moved = editor::editor_id_in_pane(&stoat, last);

    dispatch(&mut stoat, &MovePaneNext);

    assert_eq!(
        stoat.active_workspace().panes.focus(),
        first,
        "next from the last wraps to the first"
    );
    assert_eq!(
        editor::editor_id_in_pane(&stoat, first),
        moved,
        "the content followed to the first slot"
    );
}

#[test]
fn move_with_a_dock_focused_reports() {
    let mut stoat = stoat();
    dispatch(&mut stoat, &SplitRight);

    let ws = stoat.active_workspace_mut();
    let dock = ws.docks.insert(DockPanel {
        view: View::Label("dock".into()),
        side: DockSide::Left,
        visibility: DockVisibility::Open { width: 20 },
        default_width: 20,
        window: MAIN_WINDOW_NAME.to_owned(),
        area: Default::default(),
    });
    ws.focus = FocusTarget::Dock(dock);

    dispatch(&mut stoat, &MovePaneRight);

    assert_eq!(stoat.pending_message.as_deref(), Some("no pane to move"));
    assert!(
        matches!(stoat.active_workspace().focus, FocusTarget::Dock(_)),
        "focus stays on the dock"
    );
}

#[test]
fn move_from_a_widened_pane_unwidens_and_still_moves() {
    let mut stoat = stoat();
    dispatch(&mut stoat, &SplitRight);
    let right = stoat.active_workspace().panes.focus();
    let left = {
        let ids = stoat.active_workspace().panes.split_pane_ids();
        *ids.iter().find(|&&id| id != right).expect("a left pane")
    };

    assert!(
        stoat.active_workspace_mut().panes.widen(right),
        "the focused pane widens"
    );
    let moved = editor::editor_id_in_pane(&stoat, right);

    dispatch(&mut stoat, &MovePaneLeft);

    assert_eq!(
        stoat.active_workspace().panes.widened(),
        None,
        "the move collapsed the widen first"
    );
    assert_eq!(
        stoat.active_workspace().panes.focus(),
        left,
        "focus followed into the left slot"
    );
    assert_eq!(
        editor::editor_id_in_pane(&stoat, left),
        moved,
        "the content moved despite the widen"
    );
}

#[test]
fn split_inherits_source_cursor_and_scroll() {
    let mut stoat = stoat();
    editor::seed_focused_buffer(&mut stoat, &"x\n".repeat(100));
    focused_editor_mut(&mut stoat)
        .expect("focused editor")
        .viewport_rows = Some(20);

    // Drive real keypresses so the update path's view-follow scrolls the
    // source pane, matching a user who navigated before splitting.
    for _ in 0..50 {
        stoat.update(Event::Key(keys::key(KeyCode::Char('j'))));
    }

    let source_pane = stoat.active_workspace().panes.focus();
    let source_editor = editor::editor_id_in_pane(&stoat, source_pane);
    let cursor = editor::primary_head_offset(&mut stoat);
    let scroll = editor::editor_scroll_row(&stoat, source_editor);
    assert!(scroll > 0, "moving past one screen scrolls the source pane");

    dispatch(&mut stoat, &SplitRight);

    let new_pane = stoat.active_workspace().panes.focus();
    assert_ne!(new_pane, source_pane, "the split focuses a new pane");
    let new_editor = editor::editor_id_in_pane(&stoat, new_pane);
    assert_ne!(new_editor, source_editor, "the new pane has its own editor");
    assert_eq!(
        editor::primary_head_offset(&mut stoat),
        cursor,
        "the new pane inherits the source cursor",
    );
    assert_eq!(
        editor::editor_scroll_row(&stoat, new_editor),
        scroll,
        "the new pane inherits the source viewport",
    );

    stoat.active_workspace_mut().panes.set_focus(source_pane);
    assert_eq!(
        editor::primary_head_offset(&mut stoat),
        cursor,
        "the source cursor is unchanged",
    );
    assert_eq!(
        editor::editor_scroll_row(&stoat, source_editor),
        scroll,
        "the source viewport is unchanged",
    );
}

#[test]
fn dispatch_quit_all_exits_with_splits() {
    let mut stoat = stoat();
    dispatch(&mut stoat, &SplitRight);
    dispatch(&mut stoat, &SplitRight);
    assert_eq!(stoat.active_workspace().panes.pane_count(), 3);
    assert_eq!(dispatch(&mut stoat, &QuitAll), UpdateEffect::Quit);
}

#[test]
fn dispatch_focus_pane_by_number() {
    let mut stoat = stoat();
    dispatch(&mut stoat, &SplitRight);
    dispatch(&mut stoat, &SplitRight);
    let ids = stoat.active_workspace().panes.split_pane_ids();
    assert_eq!(ids.len(), 3);

    dispatch(&mut stoat, &FocusPane { index: 2 });
    assert_eq!(
        stoat.active_workspace().panes.focus(),
        ids[1],
        "FocusPane(2) focuses the second pane in layout order",
    );

    dispatch(&mut stoat, &FocusPane { index: 9 });
    assert_eq!(
        stoat.active_workspace().panes.focus(),
        ids[1],
        "an out-of-range index leaves focus unchanged",
    );
    assert_eq!(stoat.pending_message.as_deref(), Some("no pane 9"));
}

/// `Quit` on a float closes the float and hands the focus back to the split
/// pane, and the app stays open.
#[test]
fn quit_closes_a_float_and_returns_the_focus_to_the_split_pane() {
    let (mut stoat, splits, _) = floated_stoat(1);
    let effect = dispatch(&mut stoat, &Quit);
    let panes = &stoat.active_workspace().panes;

    assert_eq!(
        (effect, panes.pane_count(), panes.float_ids(), panes.focus()),
        (UpdateEffect::Redraw, 1, vec![], splits[0]),
    );
}

/// A float closes over the last split pane, which the tree refuses only to a
/// split pane.
#[test]
fn close_pane_closes_a_float_over_the_last_split_pane() {
    let (mut stoat, splits, _) = floated_stoat(1);
    dispatch(&mut stoat, &ClosePane);
    let panes = &stoat.active_workspace().panes;

    assert_eq!(
        (panes.shown_pane_ids(), panes.focus()),
        (splits.clone(), splits[0]),
    );
}

/// A split issued from a float is refused with a status, from the split
/// actions and from the file finder's split openers, which open no finder.
/// The layout keeps its panes.
#[test]
fn a_split_from_a_float_is_refused_with_a_status() {
    let (mut stoat, splits, float) = floated_stoat(1);
    let splitters: [&dyn Action; 4] = [
        &SplitRight,
        &SplitNewRight,
        &OpenFileFinderHSplit,
        &OpenFileFinderVSplit,
    ];
    for split in splitters {
        dispatch(&mut stoat, split);
    }

    assert_eq!(
        (
            stoat.active_workspace().panes.shown_pane_ids(),
            stoat.file_finder.is_none(),
            stoat.pending_message.as_deref()
        ),
        (
            [splits, vec![float]].concat(),
            true,
            Some("a floating pane does not split")
        ),
    );
}

/// A move from a float, by direction or in turn, is refused with a status,
/// since a float holds no place in the layout to trade.
#[test]
fn moving_a_float_is_refused_with_a_status() {
    let (mut stoat, splits, float) = floated_stoat(2);
    let statuses = [&MovePaneLeft as &dyn Action, &MovePaneNext].map(|action| {
        stoat.pending_message = None;
        dispatch(&mut stoat, action);
        stoat.pending_message.clone()
    });

    assert_eq!(
        (statuses, stoat.active_workspace().panes.shown_pane_ids()),
        (
            [
                Some("a floating pane does not move".to_string()),
                Some("a floating pane does not move".to_string())
            ],
            [splits, vec![float]].concat(),
        ),
    );
}

/// Widen, close-others, and detach each refuse on a float with a status of
/// their own, and the layout keeps both split panes after each.
#[test]
fn widen_close_others_and_detach_are_refused_on_a_float() {
    let (mut stoat, splits, float) = floated_stoat(2);
    let shown = [splits, vec![float]].concat();
    let refused = [
        &TogglePaneWiden as &dyn Action,
        &CloseOtherPanes,
        &DetachPane,
    ]
    .map(|action| {
        dispatch(&mut stoat, action);
        let panes = &stoat.active_workspace().panes;
        (
            stoat.pending_message.clone(),
            panes.shown_pane_ids() == shown && panes.widened().is_none(),
        )
    });

    assert_eq!(
        refused,
        [
            "a floating pane does not widen",
            "a floating pane does not close others",
            "a floating pane does not detach",
        ]
        .map(|status| (Some(status.to_string()), true)),
    );
}

/// A directional focus from a float stays on the float, which has no
/// neighbor in the layout, and hops to neither open dock beside the layout.
#[test]
fn a_directional_focus_from_a_float_stays_on_the_float() {
    let (mut stoat, _, float) = floated_stoat(2);
    for side in [DockSide::Left, DockSide::Right] {
        stoat.active_workspace_mut().docks.insert(DockPanel {
            view: View::Label("dock".into()),
            side,
            visibility: DockVisibility::Open { width: 20 },
            default_width: 20,
            window: MAIN_WINDOW_NAME.to_owned(),
            area: Default::default(),
        });
    }
    let focus_after = |stoat: &mut Stoat, action: &dyn Action| {
        dispatch(stoat, action);
        let ws = stoat.active_workspace();
        (ws.panes.focus(), ws.focus)
    };

    assert_eq!(
        [
            focus_after(&mut stoat, &FocusLeft),
            focus_after(&mut stoat, &FocusRight)
        ],
        [(float, FocusTarget::SplitPane); 2],
    );
}

/// A directional focus off the layout's edge reaches the seated window's dock
/// on that side and passes over the docks of another window, which come first
/// in the workspace's dock order.
#[test]
fn a_directional_focus_skips_the_docks_of_another_window() {
    let mut stoat = stoat();
    let insert_docks = |stoat: &mut Stoat, window: &str| {
        [DockSide::Left, DockSide::Right].map(|side| {
            stoat.active_workspace_mut().docks.insert(DockPanel {
                view: View::Label("dock".into()),
                side,
                visibility: DockVisibility::Open { width: 20 },
                default_width: 20,
                window: window.to_owned(),
                area: Default::default(),
            })
        })
    };
    insert_docks(&mut stoat, "w2");
    let seated = insert_docks(&mut stoat, MAIN_WINDOW_NAME);
    let focus_after = |stoat: &mut Stoat, action: &dyn Action| {
        stoat.active_workspace_mut().focus = FocusTarget::SplitPane;
        dispatch(stoat, action);
        stoat.active_workspace().focus
    };

    assert_eq!(
        [
            focus_after(&mut stoat, &FocusLeft),
            focus_after(&mut stoat, &FocusRight)
        ],
        seated.map(FocusTarget::Dock),
    );
}

/// `FloatToggle` lifts the focused split pane onto a Medium plate over the
/// layout, keeping the focus on it, and a second press docks it back to the
/// right of the split pane that stayed.
#[test]
fn float_toggle_floats_the_focused_split_pane_and_docks_it_back() {
    let mut stoat = stoat();
    dispatch(&mut stoat, &SplitRight);
    let panes = |stoat: &Stoat| {
        let panes = &stoat.active_workspace().panes;
        (panes.split_pane_ids(), panes.float_ids(), panes.focus())
    };
    let (split, _, right) = panes(&stoat);
    let left = split[0];
    dispatch(&mut stoat, &FloatToggle);
    let floated = (panes(&stoat), stoat.active_workspace().panes.float_stack());
    dispatch(&mut stoat, &FloatToggle);
    let docked = panes(&stoat);

    assert_eq!(
        (
            floated,
            docked,
            stoat.active_workspace().panes.pane(right).placement.clone()
        ),
        (
            (
                (vec![left], vec![right], right),
                vec![(right, FloatSize::Medium)]
            ),
            (vec![left, right], vec![], right),
            Placement::Split
        ),
    );
}

/// `FloatToggle` on the last split pane floats nothing and says why.
#[test]
fn float_toggle_on_the_last_split_pane_reports_and_floats_nothing() {
    let mut stoat = stoat();
    dispatch(&mut stoat, &FloatToggle);

    assert_eq!(
        (
            stoat.active_workspace().panes.float_ids(),
            stoat.pending_message.as_deref()
        ),
        (vec![], Some("the last pane does not float")),
    );
}

/// `FloatToggle` reports on the only split pane of a window, which keeps its
/// place as the last pane does, and on a dock focus, which holds no pane.
#[test]
fn float_toggle_reports_on_a_window_s_only_pane_and_a_dock() {
    let mut stoat = stoat();
    dispatch(&mut stoat, &SplitRight);
    with_extended_windows(&mut stoat);
    dispatch(&mut stoat, &DetachPane);
    dispatch(&mut stoat, &FloatToggle);
    let moved = stoat.pending_message.clone();
    stoat.focus_window(MAIN_WINDOW);
    let ws = stoat.active_workspace_mut();
    let dock = ws.docks.insert(DockPanel {
        view: View::Label("dock".into()),
        side: DockSide::Left,
        visibility: DockVisibility::Open { width: 20 },
        default_width: 20,
        window: MAIN_WINDOW_NAME.to_owned(),
        area: Default::default(),
    });
    ws.focus = FocusTarget::Dock(dock);
    dispatch(&mut stoat, &FloatToggle);

    assert_eq!(
        (
            moved.as_deref(),
            stoat.pending_message.as_deref(),
            stoat.active_workspace().panes.float_ids()
        ),
        (
            Some("the last pane does not float"),
            Some("no pane to float"),
            vec![]
        ),
    );
}

/// A detach opens a window and moves the focused pane into it with its view,
/// its jumplist and its buffer history, and the main layout keeps the pane
/// beside it.
#[test]
fn detach_moves_the_pane_and_its_history_into_a_fresh_window() {
    let mut h = a_txt_split();
    let carried = |pane: &Pane| {
        (
            pane.view.clone(),
            format!("{:?}", pane.jumplist),
            pane.buffer_history.clone(),
        )
    };
    let recorded = {
        let panes = &h.stoat.active_workspace().panes;
        carried(panes.pane(panes.focus()))
    };

    dispatch(&mut h.stoat, &DetachPane);

    let shown: Vec<_> = h
        .stoat
        .active_workspace()
        .panes
        .shown_panes()
        .map(|(_, pane)| carried(pane))
        .collect();
    assert_eq!(
        (
            h.stoat.windows.len(),
            focused_window_name(&h),
            shown,
            h.stoat.in_window(MAIN_WINDOW, |stoat| {
                stoat.active_workspace().panes.split_pane_ids().len()
            }),
        ),
        (2, "w2".to_owned(), vec![recorded], 1),
    );
}

/// A detach reports and opens no window on a layout's only split pane, and
/// without a stoatty that gives each window a screen.
#[test]
fn detach_reports_on_a_last_pane_and_without_stoatty() {
    let refused = |linked: bool, splits: usize| {
        let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
        if linked {
            with_extended_windows(&mut h.stoat);
        }
        for _ in 0..splits {
            dispatch(&mut h.stoat, &SplitRight);
        }
        dispatch(&mut h.stoat, &DetachPane);
        (h.stoat.pending_message.clone(), h.stoat.windows.len())
    };

    assert_eq!(
        [refused(true, 0), refused(false, 1)],
        [
            (Some("the last pane does not detach".to_owned()), 1),
            (Some("needs stoatty".to_owned()), 1),
        ],
    );
}

/// A reattach moves the focused pane and the focus to the main layout, and
/// the window the pane left stays open on an empty scratch pane.
#[test]
fn reattach_moves_the_pane_to_main_and_leaves_a_scratch_pane() {
    let mut h = a_txt_split();
    let view = focused_view(&h);
    dispatch(&mut h.stoat, &DetachPane);
    let w = h.stoat.windows.focused;

    dispatch(&mut h.stoat, &ReattachPane);

    assert_eq!(
        (
            h.stoat.windows.focused,
            h.stoat.windows.len(),
            h.stoat.active_workspace().panes.split_pane_ids().len(),
            focused_view(&h) == view,
            h.stoat.in_window(w, lone_scratch),
        ),
        (MAIN_WINDOW, 2, 2, true, true),
    );
}

/// A reattach gives the moved pane the focus over a dock of the main window
/// that holds it, as a jump to that dock from another window leaves it.
#[test]
fn reattach_takes_the_focus_from_a_dock_of_the_main_window() {
    let mut h = a_txt_split();
    dispatch(&mut h.stoat, &DetachPane);
    let view = focused_view(&h);
    let ws = h.stoat.active_workspace_mut();
    let dock = ws.docks.insert(DockPanel {
        view: View::Label("dock".into()),
        side: DockSide::Left,
        visibility: DockVisibility::Open { width: 20 },
        default_width: 20,
        window: MAIN_WINDOW_NAME.to_owned(),
        area: Default::default(),
    });
    ws.focus = FocusTarget::Dock(dock);

    dispatch(&mut h.stoat, &ReattachPane);

    assert_eq!(
        (h.stoat.active_workspace().focus, focused_view(&h)),
        (FocusTarget::SplitPane, view),
    );
}

/// A detach from a pane of an Extended Window opens another window for the
/// pane, and the window it left keeps its other pane.
#[test]
fn detach_from_an_extended_window_opens_another_window() {
    let mut h = a_txt_split();
    dispatch(&mut h.stoat, &DetachPane);
    dispatch(&mut h.stoat, &SplitRight);

    dispatch(&mut h.stoat, &DetachPane);

    let w2 = h
        .stoat
        .windows
        .by_name("w2")
        .expect("the first detach opened w2");
    assert_eq!(
        (
            h.stoat.windows.len(),
            focused_window_name(&h),
            h.stoat.in_window(w2, |stoat| {
                stoat.active_workspace().panes.split_pane_ids().len()
            }),
        ),
        (3, "w3".to_owned(), 1),
    );
}

/// A reattach with the focus in the main window reports and moves no pane.
#[test]
fn reattach_in_the_main_window_reports() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let panes = h.stoat.active_workspace().panes.split_pane_ids();

    dispatch(&mut h.stoat, &ReattachPane);

    assert_eq!(
        (
            h.stoat.pending_message.as_deref(),
            h.stoat.active_workspace().panes.split_pane_ids()
        ),
        (Some("pane is in the main window"), panes),
    );
}

/// Two sends from the main window walk the focused pane into `w2` and then
/// `w3` with the focus, and `w2` keeps a scratch pane once the pane leaves.
#[test]
fn send_next_moves_the_pane_one_window_along_and_the_focus_with_it() {
    let (mut h, w2, w3) = three_windows();
    dispatch(&mut h.stoat, &SplitRight);
    let view = focused_view(&h);

    let mut send = || {
        dispatch(&mut h.stoat, &SendPaneNextWindow);
        (
            h.stoat.windows.focused,
            focused_view(&h) == view,
            h.stoat.active_workspace().panes.shown_panes().count(),
        )
    };
    let steps = [send(), send()];

    assert_eq!(
        (steps, h.stoat.in_window(w2, lone_scratch)),
        ([(w2, true, 1), (w3, true, 1)], true),
    );
}

/// A send past either end of Window order reports and moves nothing, since
/// the order does not wrap, and a send back from the last window lands in the
/// one before it.
#[test]
fn send_prev_walks_back_and_neither_send_wraps() {
    let (mut h, w2, w3) = three_windows();
    let panes = h.stoat.active_workspace().panes.split_pane_ids();

    dispatch(&mut h.stoat, &SendPanePrevWindow);
    let first = (
        h.stoat.pending_message.clone(),
        h.stoat.windows.focused,
        h.stoat.active_workspace().panes.split_pane_ids() == panes,
    );
    h.stoat.focus_window(w3);
    dispatch(&mut h.stoat, &SendPaneNextWindow);
    let last = (h.stoat.pending_message.clone(), h.stoat.windows.focused);
    dispatch(&mut h.stoat, &SendPanePrevWindow);

    assert_eq!(
        (first, last, h.stoat.windows.focused),
        (
            (Some("no previous window".to_owned()), MAIN_WINDOW, true),
            (Some("no next window".to_owned()), w3),
            w2,
        ),
    );
}

/// A send of a window's only pane leaves an empty scratch pane in its place.
#[test]
fn send_from_a_window_s_only_pane_leaves_a_scratch_pane() {
    let (mut h, w2, _) = three_windows();
    open_a_txt(&mut h);
    let view = focused_view(&h);

    dispatch(&mut h.stoat, &SendPaneNextWindow);

    assert_eq!(
        (
            h.stoat.windows.focused,
            focused_view(&h) == view,
            h.stoat.in_window(MAIN_WINDOW, lone_scratch),
        ),
        (w2, true, true),
    );
}

/// A send reports and moves nothing for a floating pane and without a
/// stoatty that gives each window a screen.
#[test]
fn send_reports_on_a_float_and_without_stoatty() {
    let (mut h, _, _) = three_windows();
    dispatch(&mut h.stoat, &SplitRight);
    dispatch(&mut h.stoat, &FloatToggle);
    dispatch(&mut h.stoat, &SendPaneNextWindow);

    let mut bare = stoat::test_harness::TestHarness::with_size(80, 24);
    dispatch(&mut bare.stoat, &SendPaneNextWindow);

    assert_eq!(
        [
            h.stoat.pending_message.as_deref(),
            bare.stoat.pending_message.as_deref(),
        ],
        [
            Some("a floating pane does not move to another window"),
            Some("needs stoatty"),
        ],
    );
}

/// A pane sent into a window that a send left with a scratch pane takes the
/// scratch pane's place.
#[test]
fn a_pane_sent_into_a_vacated_window_takes_the_scratch_pane_s_place() {
    let (mut h, w2, _) = three_windows();
    dispatch(&mut h.stoat, &SplitRight);
    let other = {
        let panes = &h.stoat.active_workspace().panes;
        panes
            .split_pane_ids()
            .into_iter()
            .find(|&id| id != panes.focus())
            .expect("the split left a second pane")
    };
    dispatch(&mut h.stoat, &SendPaneNextWindow);
    dispatch(&mut h.stoat, &SendPanePrevWindow);
    let vacated = h.stoat.in_window(w2, lone_scratch);

    h.stoat.active_workspace_mut().panes.set_focus(other);
    let view = focused_view(&h);
    dispatch(&mut h.stoat, &SendPaneNextWindow);

    assert_eq!(
        (
            vacated,
            h.stoat.windows.focused,
            h.stoat.active_workspace().panes.shown_panes().count(),
            focused_view(&h) == view,
        ),
        (true, w2, 1, true),
    );
}

/// `space a >` sends the focused pane to the next window and `space a <`
/// sends it back.
#[test]
fn space_a_angle_brackets_send_the_pane_both_ways() {
    let (mut h, w2, _) = three_windows();

    h.type_keys("space a >");
    let sent = h.stoat.windows.focused;
    h.type_keys("space a <");

    assert_eq!((sent, h.stoat.windows.focused), (w2, MAIN_WINDOW));
}

/// A running terminal lifted out of one of two split panes leaves its session
/// for the holder with its process, and the slot it leaves closes. The
/// session lays out again beside the column the lift starts.
#[test]
fn pane_global_lifts_a_running_terminal_out_of_its_session() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    dispatch(&mut h.stoat, &SplitRight);
    let token = show_a_terminal(&mut h);

    dispatch(&mut h.stoat, &TogglePaneGlobal);

    let current = laid_out(&mut h);
    let holder = h.stoat.global_holder.expect("the lift creates the holder");
    assert_eq!(
        (
            h.stoat.active_workspace().terms.len(),
            h.stoat.active_workspace().panes.split_pane_ids().len(),
            term_tokens(&h.stoat.workspaces[holder]),
            matches!(column_views(&h).as_slice(), [View::Terminal(_)]),
            h.stoat.global_focus,
            current,
        ),
        (0, 1, vec![token], true, false, true),
    );
}

/// A window's only pane keeps its slot with a scratch editor when it goes
/// global.
#[test]
fn lifting_a_window_s_only_pane_leaves_a_scratch_pane() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    show_view(&mut h, View::Label("x".into()));

    dispatch(&mut h.stoat, &TogglePaneGlobal);

    assert_eq!(
        (
            h.stoat.active_workspace().panes.split_pane_ids().len(),
            lone_scratch(&mut h.stoat),
            column_views(&h),
        ),
        (1, true, vec![View::Label("x".into())]),
    );
}

/// A lifted terminal that covered a view shows that view again in its slot,
/// so the layout keeps its panes.
#[test]
fn lifting_a_terminal_shows_the_view_it_covered() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    dispatch(&mut h.stoat, &SplitRight);
    let slot = h.stoat.active_workspace().panes.focus();
    let under = focused_view(&h);
    h.open_shell();

    dispatch(&mut h.stoat, &TogglePaneGlobal);

    let panes = &h.stoat.active_workspace().panes;
    let pane = panes.pane(slot);
    assert_eq!(
        (&pane.view, &pane.prev_view, panes.split_pane_ids().len()),
        (&under, &None, 2),
    );
}

/// A program shows in one place, so a lifted terminal leaves a shell that it
/// covered in the tab that shows it. The slot closes then, as it does when the
/// shell has ended there, and a layout's only split pane takes a scratch editor.
///
/// A shell that nothing else shows comes back, and so does an agent that has
/// ended, with its last output.
#[test]
fn lifting_a_terminal_leaves_a_covered_program_where_it_shows() {
    type Cover = fn(&mut stoat::test_harness::TestHarness);
    let hidden_shell: Cover = |h| {
        h.open_shell();
        h.open_shell();
    };
    let shell_in_a_tab: Cover = |h| {
        cover_a_shell_of_another_tab(h);
        dispatch(&mut h.stoat, &PrevTab);
    };
    let ended_shell: Cover = |h| {
        let shell = cover_a_shell_of_another_tab(h);
        h.exit_shell(shell);
        dispatch(&mut h.stoat, &PrevTab);
    };
    let ended_agent: Cover = |h| {
        show_an_ended_agent(h);
        h.open_shell();
    };

    let tabs_after_the_lift = |cover: Cover, split: bool| {
        let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
        if split {
            open_a_txt(&mut h);
            dispatch(&mut h.stoat, &SplitNewRight);
        }
        cover(&mut h);
        dispatch(&mut h.stoat, &TogglePaneGlobal);

        let ws = h.stoat.active_workspace();
        let shown = |tree| match ws.untouched_scratch_view(tree) {
            Some(_) => vec!["scratch"],
            None => {
                let panes = tree.shown_panes();
                panes.map(|(_, pane)| view_kind(&pane.view)).collect()
            },
        };
        let tabs = ws.pane_trees().map(|tree| shown(tree).join(" "));
        tabs.collect::<Vec<_>>()
    };

    assert_eq!(
        [hidden_shell, shell_in_a_tab, ended_shell, ended_agent]
            .map(|cover| [false, true].map(|split| tabs_after_the_lift(cover, split))),
        [
            [vec!["terminal"], vec!["editor terminal"]],
            [vec!["scratch", "terminal"], vec!["editor", "terminal"]],
            [vec!["scratch", "scratch"], vec!["editor", "scratch"]],
            [vec!["agent"], vec!["editor agent"]],
        ],
    );
}

/// A shell or an agent that a lifted terminal covered comes back in normal mode,
/// where its keys reach the program, whatever chord it was left in. An agent that
/// has ended does too.
#[test]
fn lifting_a_terminal_ends_the_chord_of_the_session_it_covered() {
    let sessions: [fn(&mut stoat::test_harness::TestHarness); 3] = [
        |h| {
            h.open_shell();
        },
        |h| {
            dispatch(&mut h.stoat, &SpawnClaude);
        },
        show_an_ended_agent,
    ];
    for show in sessions {
        let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
        show(&mut h);
        let session = focused_view(&h);
        h.type_keys("ctrl-a");
        assert_eq!(h.stoat.focused_mode(), "prefix");

        h.open_shell();
        dispatch(&mut h.stoat, &TogglePaneGlobal);

        assert_eq!(
            (focused_view(&h), h.stoat.focused_mode()),
            (session, "normal"),
        );
    }
}

/// A shell that a lifted terminal covered comes back without the diff latch of
/// the slot, so the changed file that opens next shows plain. A diff that comes
/// back keeps its latch.
#[test]
fn a_lift_ends_the_diff_latch_where_a_shell_comes_back() {
    let after_the_lift = |shells: usize| {
        let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
        let files = ["a.rs", "b.rs"].map(|name| (name, "one\n", "two\n"));
        h.stage_review_scenario("/repo", &files);
        h.open_file(Path::new("/repo/a.rs"));
        dispatch(&mut h.stoat, &DiffFiles { rev: None });
        h.settle_diff_jobs();
        for _ in 0..shells {
            h.open_shell();
        }

        dispatch(&mut h.stoat, &TogglePaneGlobal);
        let slot = view_kind(&focused_view(&h));
        h.open_file(Path::new("/repo/b.rs"));
        h.settle_diff_jobs();
        (slot, h.stoat.current_view())
    };

    assert_eq!(
        [1, 2].map(after_the_lift),
        [("editor", Some("diff")), ("terminal", Some("file"))],
    );
}

/// An editor, a float, a dock and a window too narrow for a column each refuse
/// the lift with a status, before any holder exists.
#[test]
fn pane_global_refuses_what_cannot_leave_its_session() {
    let refuse = |mut h: stoat::test_harness::TestHarness| {
        dispatch(&mut h.stoat, &TogglePaneGlobal);
        (h.stoat.pending_message.clone(), h.stoat.global_holder)
    };
    let editor = stoat::test_harness::TestHarness::with_size(80, 24);
    let mut float = stoat::test_harness::TestHarness::with_size(80, 24);
    dispatch(&mut float.stoat, &SplitRight);
    dispatch(&mut float.stoat, &FloatToggle);
    let mut dock = stoat::test_harness::TestHarness::with_size(80, 24);
    show_view(&mut dock, View::Label("x".into()));
    focus_a_dock(&mut dock.stoat);
    let mut narrow = stoat::test_harness::TestHarness::with_size(40, 24);
    show_view(&mut narrow, View::Label("x".into()));

    assert_eq!(
        [refuse(editor), refuse(float), refuse(dock), refuse(narrow)],
        [
            "editor panes stay in their session",
            "a floating pane does not go global",
            "a dock does not go global",
            "the window is too narrow for a global pane",
        ]
        .map(|status| (Some(status.to_owned()), None)),
    );
}

/// A window that holds a column takes another pane, here an image, however
/// narrow it is.
#[test]
fn a_window_with_a_column_takes_a_pane_at_any_width() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 24);
    h.stoat
        .add_global_pane(MAIN_WINDOW, View::Label("a".into()));
    let image = View::Image {
        path: "/w/a.png".into(),
        px: (4, 4),
    };
    show_view(&mut h, image.clone());

    dispatch(&mut h.stoat, &TogglePaneGlobal);

    assert_eq!(column_views(&h), [View::Label("a".into()), image]);
}

/// The lift refuses exactly the widths at which the window could not show the
/// column the lift would start, with and without the island margins.
#[test]
fn the_narrowest_window_a_pane_lifts_in_shows_its_column() {
    let lift = |width, stoatty| {
        let mut h = stoat::test_harness::TestHarness::with_size(width, 24);
        if stoatty {
            with_extended_windows(&mut h.stoat);
        }
        show_view(&mut h, View::Label("x".into()));
        dispatch(&mut h.stoat, &TogglePaneGlobal);
        (
            h.stoat.island_margin(),
            h.stoat.global_holder.is_some(),
            h.stoat.global_column_cols() > 0,
        )
    };
    assert_eq!(
        [
            lift(40, false),
            lift(41, false),
            lift(42, true),
            lift(43, true)
        ],
        [
            (0, false, false),
            (0, true, true),
            (1, false, false),
            (1, true, true)
        ],
    );
}

/// The focused Global Pane goes back to the shown session with its terminal.
/// It splits in to the right of the session's focused pane, which holds text
/// and so stays, takes the focus, and the session lays out again at the full
/// width the column gave back.
#[test]
fn pane_global_hands_the_focused_global_pane_back() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    h.seed_focused_buffer("text\n");
    dispatch(&mut h.stoat, &SplitRight);
    let token = show_a_terminal(&mut h);
    dispatch(&mut h.stoat, &TogglePaneGlobal);
    let anchor = h.stoat.active_workspace().panes.focus();
    h.stoat.global_focus = true;

    dispatch(&mut h.stoat, &TogglePaneGlobal);

    let current = laid_out(&mut h);
    let ws = h.stoat.active_workspace();
    let focused_token = match focused_view(&h) {
        View::Terminal(term) => ws.terms.get(term).map(|session| session.token),
        _ => None,
    };
    let (left, right) = (
        ws.panes.pane(anchor).area,
        ws.panes.pane(ws.panes.focus()).area,
    );
    assert_eq!(
        (
            h.stoat.global_column(MAIN_WINDOW).is_none(),
            term_tokens(ws),
            focused_token,
            h.stoat.global_focus,
            ws.panes.split_pane_ids().len(),
            (right.x > left.x, right.y == left.y),
            current,
        ),
        (true, vec![token], Some(token), false, 2, (true, true), true),
    );
}

/// A hand back takes the column's focused pane, which is the newest after a
/// lift, and leaves the rest in the column. The focus goes with the pane.
#[test]
fn a_hand_back_takes_the_column_s_focused_pane() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    for name in ["a", "b"] {
        h.stoat
            .add_global_pane(MAIN_WINDOW, View::Label(name.into()));
    }
    h.stoat.global_focus = true;

    dispatch(&mut h.stoat, &TogglePaneGlobal);

    assert_eq!(
        (column_views(&h), focused_view(&h), h.stoat.global_focus),
        (
            vec![View::Label("a".into())],
            View::Label("b".into()),
            false
        ),
    );
}

/// A toggle while the focus reads global in a window that holds no Global
/// Pane gives the focus back to the session and changes nothing else.
#[test]
fn a_toggle_with_no_global_pane_gives_the_focus_back() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    h.stoat.global_focus = true;

    dispatch(&mut h.stoat, &TogglePaneGlobal);

    assert_eq!(
        (
            h.stoat.global_focus,
            h.stoat.global_holder,
            lone_scratch(&mut h.stoat)
        ),
        (false, None, true),
    );
}

/// A pane handed back to a session that shows one empty scratch pane takes
/// that pane's place.
#[test]
fn a_pane_handed_back_takes_a_lone_scratch_pane_s_place() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    show_view(&mut h, View::Label("x".into()));
    dispatch(&mut h.stoat, &TogglePaneGlobal);
    h.stoat.global_focus = true;

    dispatch(&mut h.stoat, &TogglePaneGlobal);

    assert_eq!(
        (
            h.stoat.active_workspace().panes.split_pane_ids().len(),
            focused_view(&h),
        ),
        (1, View::Label("x".into())),
    );
}

/// A pane handed back starts with no history, though the split it arrives by
/// copies its anchor's, and takes the focus from a dock.
#[test]
fn a_pane_handed_back_starts_with_no_history_and_takes_the_focus() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    dispatch(&mut h.stoat, &SplitRight);
    show_view(&mut h, View::Label("x".into()));
    dispatch(&mut h.stoat, &TogglePaneGlobal);
    jumplist::push_jump(&mut h.stoat);
    jumplist::record_change_landing(&mut h.stoat);
    {
        let ws = h.stoat.active_workspace_mut();
        let focus = ws.panes.focus();
        ws.panes
            .pane_mut(focus)
            .buffer_history
            .push(BufferId::new(7));
    }
    let anchor = focused_history(&h);
    focus_a_dock(&mut h.stoat);
    h.stoat.global_focus = true;

    dispatch(&mut h.stoat, &TogglePaneGlobal);

    assert_eq!(
        (
            anchor,
            focused_history(&h),
            matches!(h.stoat.active_workspace().focus, FocusTarget::SplitPane),
            focused_view(&h),
        ),
        ((1, 1, true), (0, 0, false), true, View::Label("x".into())),
    );
}

/// `space a g` lifts the focused pane, and the prefix chord's `Ctrl-g` lifts
/// a terminal, which leaves the chord first.
#[test]
fn space_a_g_and_the_prefix_ctrl_g_lift_the_pane() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    show_view(&mut h, View::Label("x".into()));
    h.type_keys("space a g");
    let label = column_views(&h);

    show_a_terminal(&mut h);
    h.type_keys("ctrl-a ctrl-g");

    let holder = h.stoat.global_holder.expect("the lift creates the holder");
    let modes: Vec<String> = h.stoat.workspaces[holder]
        .terms
        .values()
        .map(|session| session.mode.clone())
        .collect();
    assert_eq!(
        (label, column_views(&h).len(), modes),
        (vec![View::Label("x".into())], 2, vec!["normal".to_owned()]),
    );
}

/// Keys typed while a Global terminal holds the focus reach its child, and the
/// session editor beside it takes none of them.
#[test]
fn keys_reach_the_focused_global_terminal_and_not_the_session() {
    let (mut h, _, fake) = focused_global_terminal();

    h.type_keys("l s");

    assert_eq!(
        (
            fake.sent_bytes().concat(),
            h.buffer_text_at(Path::new("/w/a.txt"))
        ),
        (b"ls".to_vec(), "hello\n".to_owned()),
        "keys should reach the global terminal and leave the session alone",
    );
}

/// A split is refused on a Global Pane with a status, and the focus stays.
#[test]
fn a_split_is_refused_on_a_global_pane() {
    let (mut h, ..) = focused_global_terminal();

    dispatch(&mut h.stoat, &SplitRight);

    assert_eq!(
        (
            h.stoat.pending_message.clone(),
            h.stoat.active_workspace().panes.split_pane_ids().len(),
            h.stoat.global_focus,
        ),
        (Some("hand the global pane back first".to_owned()), 1, true),
    );
}

/// A focus move puts the focus back on the session pane and moves nothing,
/// and a pick by number leaves the Global Pane and then focuses that pane.
#[test]
fn a_focus_move_leaves_the_global_pane() {
    let (mut h, ..) = focused_global_terminal();
    let first = h.stoat.active_workspace().panes.focus();

    dispatch(&mut h.stoat, &FocusLeft);
    let moved = (
        h.stoat.global_focus,
        h.stoat.active_workspace().panes.focus(),
    );
    dispatch(&mut h.stoat, &SplitRight);
    h.stoat.enter_global_focus();
    dispatch(&mut h.stoat, &FocusPane { index: 1 });

    assert_eq!(
        (
            moved,
            h.stoat.global_focus,
            h.stoat.active_workspace().panes.focus()
        ),
        ((false, first), false, first),
    );
}

/// An action whose subject is not the focused pane runs in the shown session,
/// and the Global Pane keeps the focus.
#[test]
fn a_session_action_runs_in_the_shown_session_and_keeps_the_global_focus() {
    let (mut h, ..) = focused_global_terminal();

    dispatch(&mut h.stoat, &NewTab);

    let holder = h.stoat.global_holder.expect("the column made the holder");
    assert_eq!(
        (
            h.stoat.active_workspace().tabs.len(),
            h.stoat.workspaces[holder].tabs.len(),
            h.stoat.global_focus,
        ),
        (2, 1, true),
    );
}

/// The palette opens over the session while the Global Pane keeps the focus
/// underneath, and the toggle run from there hands the pane back.
#[test]
fn the_palette_opens_over_the_session_and_hands_the_pane_back() {
    let (mut h, term, _) = focused_global_terminal();
    let holder = h.stoat.global_holder.expect("the column made the holder");
    let editors = h.stoat.workspaces[holder].editors.len();
    let token = h.stoat.workspaces[holder].terms[term].token;

    dispatch(&mut h.stoat, &stoat_action::OpenCommandPalette);
    let opened = (
        active_modal(&h.stoat).is_some(),
        h.stoat.global_focus,
        h.stoat.workspaces[holder].editors.len() == editors,
    );
    close_topmost_modal(&mut h.stoat);
    dispatch(&mut h.stoat, &TogglePaneGlobal);

    assert_eq!(
        (
            opened,
            h.stoat.global_column(MAIN_WINDOW).is_none(),
            term_tokens(h.stoat.active_workspace()),
        ),
        ((true, true, true), true, vec![token]),
    );
}

/// A session action a Global terminal's prefix chord binds runs in the session
/// once the holder scope ends, and the chord leaves the terminal at rest.
#[test]
fn a_bound_session_action_runs_after_the_scope() {
    let (mut h, term, _) = focused_global_terminal();

    h.type_keys("ctrl-a c");

    let holder = h.stoat.global_holder.expect("the column made the holder");
    assert_eq!(
        (
            h.stoat.active_workspace().tabs.len(),
            h.stoat.global_deferred.len(),
            h.stoat.global_scope,
            h.stoat.workspaces[holder].terms[term].mode.clone(),
        ),
        (2, 0, None, "normal".to_owned()),
    );
}

/// A close on a Global Pane closes it and ends its terminal, and the column's
/// last pane takes the column and the focus with it.
#[test]
fn close_pane_closes_the_global_pane_and_ends_its_terminal() {
    let (mut h, ..) = focused_global_terminal();

    dispatch(&mut h.stoat, &ClosePane);

    let holder = h.stoat.global_holder.expect("the column made the holder");
    assert_eq!(
        (
            h.stoat.global_column(MAIN_WINDOW).is_none(),
            h.stoat.workspaces[holder].terms.len(),
            h.stoat.global_focus,
            h.stoat.active_workspace().panes.split_pane_ids().len(),
            h.stoat.term_routes.is_empty(),
        ),
        (true, 0, false, 1, true),
    );
}

/// A paste while a Global terminal holds the focus goes to its child, and the
/// session editor takes none of it.
#[test]
fn a_paste_goes_to_the_focused_global_terminal() {
    let (mut h, _, fake) = focused_global_terminal();

    h.stoat.update(Event::Paste("x".into()));

    assert_eq!(
        (
            fake.sent_bytes().concat(),
            h.buffer_text_at(Path::new("/w/a.txt"))
        ),
        (b"x".to_vec(), "hello\n".to_owned()),
        "a paste should reach the global terminal and leave the session alone",
    );
}

/// The terminal's history key and a page command each page the focused Global
/// terminal, and the session editor keeps its scroll.
#[test]
fn history_keys_and_page_commands_page_the_focused_global_terminal() {
    let (mut h, term, _) = focused_global_terminal();
    let holder = h.stoat.global_holder.expect("the column made the holder");
    let lines: Vec<String> = (0..200).map(|i| format!("l{i}")).collect();
    h.stoat.workspaces[holder].terms[term]
        .term
        .feed(lines.join("\r\n").as_bytes());
    h.stoat.render();
    let rows = h.stoat.workspaces[holder].terms[term].term.rows();
    let offset = |h: &stoat::test_harness::TestHarness| {
        h.stoat.workspaces[holder].terms[term].term.display_offset()
    };

    h.type_keys("shift-pageup");
    let keyed = offset(&h);
    dispatch(&mut h.stoat, &PageUp);

    assert_eq!(
        (keyed, offset(&h), h.editor_scroll_rows()),
        (rows, 2 * rows, vec![0, 0]),
        "the page keys should page the global terminal",
    );
}

/// Keys go to the palette that a Global terminal's `Ctrl-:` opens over the
/// session, and its `pane-global` hands the terminal back.
#[test]
fn keys_go_to_a_palette_opened_from_a_global_terminal() {
    let (mut h, term, fake) = focused_global_terminal();
    let holder = h.stoat.global_holder.expect("the column made the holder");
    let token = h.stoat.workspaces[holder].terms[term].token;

    h.stoat.update(Event::Key(KeyEvent::new(
        KeyCode::Char(':'),
        KeyModifiers::CONTROL,
    )));
    h.type_text("pane-global");
    h.type_keys("enter");

    assert_eq!(
        (
            fake.sent_bytes().concat(),
            h.stoat.global_column(MAIN_WINDOW).is_none(),
            term_tokens(h.stoat.active_workspace()),
            h.stoat.global_focus,
        ),
        (Vec::new(), true, vec![token], false),
    );
}

/// A wheel binding over the column resolves in the holder scope, and the
/// session action it binds runs once the scope ends, over either delivery.
#[test]
fn a_wheel_binding_over_the_column_runs_once_its_scope_ends() {
    let waiting = [false, true].map(|socket| {
        let (mut h, ..) = focused_global_terminal();
        h.stoat.render();
        match socket {
            false => {
                h.stoat.update(Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 60,
                    row: 5,
                    modifiers: KeyModifiers::ALT,
                }));
            },
            true => {
                event_loop::deliver_window_event(
                    &mut h.stoat,
                    WindowIpcEvent::Wheel {
                        window: MAIN_WINDOW.0,
                        col: 60,
                        row: 5,
                        mods: 0x4,
                        lines: 1.0,
                    },
                );
            },
        }
        h.stoat.global_deferred.len()
    });

    assert_eq!(
        waiting,
        [0, 0],
        "no bound action should wait past its scope"
    );
}

/// A macro replayed while a Global terminal holds the focus types its keys
/// into that terminal.
#[test]
fn a_macro_replayed_on_a_global_terminal_types_into_it() {
    let (mut h, _, fake) = focused_global_terminal();
    h.stoat.leave_global_focus();
    dispatch(&mut h.stoat, &RecordMacro);
    h.type_keys("l l");
    dispatch(&mut h.stoat, &RecordMacro);
    h.stoat.enter_global_focus();

    dispatch(&mut h.stoat, &ReplayMacro);
    h.stoat.update(Event::Key(keys::key(KeyCode::Char('@'))));

    assert_eq!(
        fake.sent_bytes().concat(),
        b"ll".to_vec(),
        "the replayed keys should reach the global terminal",
    );
}

/// A page key typed into a search prompt over a focused Global terminal stays
/// with the prompt, and the terminal keeps its view.
#[test]
fn a_prompt_over_a_global_terminal_keeps_its_page_keys() {
    let (mut h, term, _) = focused_global_terminal();
    let holder = h.stoat.global_holder.expect("the column made the holder");
    let lines: Vec<String> = (0..200).map(|i| format!("l{i}")).collect();
    h.stoat.workspaces[holder].terms[term]
        .term
        .feed(lines.join("\r\n").as_bytes());

    dispatch(&mut h.stoat, &OpenSearchInput);
    h.type_keys("pageup");

    assert_eq!(
        (
            active_modal(&h.stoat),
            h.stoat.workspaces[holder].terms[term].term.display_offset(),
        ),
        (Some(ActiveModal::Search), 0),
        "a page key in the prompt should leave the global terminal alone",
    );
}

/// An 80 by 24 harness under a stoatty that gives each window a screen,
/// with `/w/a.txt` open and split right, so the focused pane shows the file
/// beside a pane that shows it too.
fn a_txt_split() -> stoat::test_harness::TestHarness {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    with_extended_windows(&mut h.stoat);
    open_a_txt(&mut h);
    dispatch(&mut h.stoat, &SplitRight);
    h.settle();
    h
}

/// An 80 by 24 harness with the Extended Windows `w2` and `w3` open and the
/// focus back in the main window. Returns the harness, `w2` and `w3`.
fn three_windows() -> (stoat::test_harness::TestHarness, WindowId, WindowId) {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    let w2 = h.open_window("w2", 80, 24);
    let w3 = h.open_window("w3", 80, 24);
    h.stoat.focus_window(MAIN_WINDOW);
    (h, w2, w3)
}

/// Opens `/w/a.txt` in the focused pane.
fn open_a_txt(h: &mut stoat::test_harness::TestHarness) {
    let path = std::path::PathBuf::from("/w/a.txt");
    h.fake_fs().insert_file(&path, b"hello\n");
    dispatch(&mut h.stoat, &OpenFile { path });
    h.settle();
}

/// The view of the seated layout's focused pane.
fn focused_view(h: &stoat::test_harness::TestHarness) -> View {
    let panes = &h.stoat.active_workspace().panes;
    panes.pane(panes.focus()).view.clone()
}

/// Whether the seated layout is one empty scratch pane.
fn lone_scratch(stoat: &mut Stoat) -> bool {
    let ws = stoat.active_workspace();
    ws.untouched_scratch_view(&ws.panes).is_some()
}

/// Shows `view` in the seated layout's focused pane.
fn show_view(h: &mut stoat::test_harness::TestHarness, view: View) {
    let ws = h.stoat.active_workspace_mut();
    let focus = ws.panes.focus();
    ws.panes.pane_mut(focus).view = view;
}

/// Shows a running terminal of the active session in the focused pane, and
/// returns the terminal's token.
fn show_a_terminal(h: &mut stoat::test_harness::TestHarness) -> u64 {
    let (session, _) = fake_term_session(24, 80);
    let token = session.token;
    let term = h.stoat.active_workspace_mut().terms.insert(session);
    show_view(h, View::Terminal(term));
    token
}

/// Shows an agent whose program has ended in the focused pane.
fn show_an_ended_agent(h: &mut stoat::test_harness::TestHarness) {
    dispatch(&mut h.stoat, &SpawnClaude);
    let View::Agent(agent) = focused_view(h) else {
        panic!("the agent should show in front");
    };
    h.exit_shell(agent);
}

/// Opens a shell over another in the focused pane, and shows the covered one in
/// a tab of its own, which is on screen after it. Returns the covered shell.
fn cover_a_shell_of_another_tab(h: &mut stoat::test_harness::TestHarness) -> TermId {
    let shell = h.open_shell();
    h.open_shell();
    dispatch(&mut h.stoat, &NewTab);
    show_view(h, View::Terminal(shell));
    shell
}

/// An 80 by 24 harness with `/w/a.txt` open in its one session pane and a
/// terminal lifted from that pane into the main window's column, which holds
/// the focus.
///
/// Returns the harness, the terminal's id in the holder, and the fake session
/// behind the terminal.
fn focused_global_terminal() -> (
    stoat::test_harness::TestHarness,
    TermId,
    Arc<FakeTerminalSession>,
) {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 24);
    open_a_txt(&mut h);
    let (session, fake) = fake_term_session(24, 80);
    let term = h.stoat.active_workspace_mut().terms.insert(session);
    show_view(&mut h, View::Terminal(term));
    dispatch(&mut h.stoat, &TogglePaneGlobal);
    let term = match column_views(&h).as_slice() {
        [View::Terminal(term)] => *term,
        views => panic!("the column should show the lifted terminal, not {views:?}"),
    };
    assert!(
        h.stoat.enter_global_focus(),
        "the column should take the focus"
    );
    (h, term, fake)
}

/// The tokens of the terminals `ws` holds.
fn term_tokens(ws: &Workspace) -> Vec<u64> {
    ws.terms.values().map(|session| session.token).collect()
}

/// The views of the main window's global column, top to bottom.
fn column_views(h: &stoat::test_harness::TestHarness) -> Vec<View> {
    h.stoat
        .global_column(MAIN_WINDOW)
        .map_or_else(Vec::new, |column| {
            column
                .split_pane_ids()
                .into_iter()
                .map(|id| column.pane(id).view.clone())
                .collect()
        })
}

/// The focused pane's jumplist length, buffer history length, and whether it
/// holds a change landing.
fn focused_history(h: &stoat::test_harness::TestHarness) -> (usize, usize, bool) {
    let panes = &h.stoat.active_workspace().panes;
    let pane = panes.pane(panes.focus());
    (
        pane.jumplist.entries().len(),
        pane.buffer_history.len(),
        pane.change_landing.is_some(),
    )
}

/// Focuses a left dock of the main window, open beside the split layout.
fn focus_a_dock(stoat: &mut Stoat) {
    let ws = stoat.active_workspace_mut();
    let dock = ws.docks.insert(DockPanel {
        view: View::Label("dock".into()),
        side: DockSide::Left,
        visibility: DockVisibility::Open { width: 20 },
        default_width: 20,
        window: MAIN_WINDOW_NAME.to_owned(),
        area: Default::default(),
    });
    ws.focus = FocusTarget::Dock(dock);
}

/// Whether the seated layout's split panes stand where a fresh layout at
/// [`Stoat::layout_size`] puts them.
fn laid_out(h: &mut stoat::test_harness::TestHarness) -> bool {
    let areas = |stoat: &Stoat| {
        let panes = &stoat.active_workspace().panes;
        panes
            .split_pane_ids()
            .into_iter()
            .map(|id| panes.pane(id).area)
            .collect::<Vec<_>>()
    };
    let before = areas(&h.stoat);
    let size = h.stoat.layout_size();
    h.stoat.active_workspace_mut().layout(size);
    before == areas(&h.stoat)
}

/// The name of the window that holds the focus.
fn focused_window_name(h: &stoat::test_harness::TestHarness) -> String {
    h.stoat
        .windows
        .get(h.stoat.windows.focused)
        .expect("the focused window is in the registry")
        .name
        .clone()
}

/// A pane keeps its view and its cursor through a float and a dock.
#[test]
fn float_toggle_keeps_the_panes_buffer_and_cursor() {
    let mut stoat = stoat();
    editor::seed_focused_buffer(&mut stoat, "alpha\nbeta\ngamma\n");
    dispatch(&mut stoat, &SplitRight);
    dispatch(&mut stoat, &MoveDown);
    let state = |stoat: &mut Stoat| {
        let ws = stoat.active_workspace();
        let view = ws.panes.pane(ws.panes.focus()).view.clone();
        (view, editor::cursor_buffer_positions(stoat))
    };
    let before = state(&mut stoat);
    dispatch(&mut stoat, &FloatToggle);
    let floated = state(&mut stoat);
    dispatch(&mut stoat, &FloatToggle);

    assert_eq!([floated, state(&mut stoat)], [before.clone(), before]);
}

/// `space a t` floats the focused split pane and ends the chord, and a second
/// press docks it back beside the split pane that stayed.
#[test]
fn space_a_t_floats_the_pane_and_a_second_press_docks_it() {
    let mut h = stoat::test_harness::TestHarness::default();
    dispatch(&mut h.stoat, &SplitRight);
    let focused = h.stoat.active_workspace().panes.focus();
    h.type_keys("space a t");
    let floated = (
        h.stoat.active_workspace().panes.float_ids(),
        h.stoat.focused_mode().to_string(),
    );
    h.type_keys("space a t");
    let panes = &h.stoat.active_workspace().panes;

    assert_eq!(
        (floated, panes.float_ids(), panes.split_pane_ids().len()),
        ((vec![focused], "normal".to_string()), vec![], 2),
    );
}

/// `space a q` closes a float over a single split pane and hands the focus
/// back to the split pane.
#[test]
fn space_a_q_closes_a_float_over_one_split_pane() {
    let mut h = stoat::test_harness::TestHarness::default();
    dispatch(&mut h.stoat, &SplitRight);
    dispatch(&mut h.stoat, &FloatToggle);
    let split = h.stoat.active_workspace().panes.split_pane_ids()[0];
    h.type_keys("space a q");
    let panes = &h.stoat.active_workspace().panes;

    assert_eq!(
        (panes.pane_count(), panes.float_ids(), panes.focus()),
        (1, vec![], split),
    );
}

/// A stoat with `splits` split panes side by side and a Medium float over
/// them that shows a scratch editor of its own, with the focus on the float.
/// Answers the split panes and the float.
fn floated_stoat(splits: usize) -> (Stoat, Vec<PaneId>, PaneId) {
    let mut stoat = stoat();
    for _ in 1..splits {
        dispatch(&mut stoat, &SplitRight);
    }
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let float = ws.panes.open_float(FloatSize::Medium);
    let view = scratch_editor_view(ws, executor);
    ws.panes.pane_mut(float).view = view;
    let splits = ws.panes.split_pane_ids();
    (stoat, splits, float)
}

#[test]
fn dispatch_quit_all_with_dirty_buffer_opens_modal() {
    let mut stoat = stoat();
    editor::seed_focused_buffer(&mut stoat, "unsaved");
    assert_eq!(dispatch(&mut stoat, &QuitAll), UpdateEffect::Redraw);
    assert!(stoat.quit_all_confirm.is_some());
}

#[test]
fn force_quit_all_exits_over_unsaved_edits_with_no_prompt() {
    let mut stoat = stoat();
    editor::seed_focused_buffer(&mut stoat, "unsaved");
    assert_eq!(
        (
            dispatch(&mut stoat, &ForceQuitAll),
            stoat.quit_all_confirm.is_none()
        ),
        (UpdateEffect::Quit, true)
    );
}

#[test]
fn quit_all_confirm_y_quits() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("unsaved");
    dispatch(&mut h.stoat, &QuitAll);
    assert!(h.stoat.quit_all_confirm.is_some());
    assert_eq!(
        h.stoat.update(Event::Key(keys::key(KeyCode::Char('y')))),
        UpdateEffect::Quit
    );
}

#[test]
fn quit_all_confirm_n_cancels() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("unsaved");
    dispatch(&mut h.stoat, &QuitAll);
    assert_eq!(
        h.stoat.update(Event::Key(keys::key(KeyCode::Char('n')))),
        UpdateEffect::Redraw
    );
    assert!(h.stoat.quit_all_confirm.is_none());
}

#[test]
fn quit_all_confirm_esc_cancels() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("unsaved");
    dispatch(&mut h.stoat, &QuitAll);
    assert_eq!(
        h.stoat.update(Event::Key(keys::key(KeyCode::Esc))),
        UpdateEffect::Redraw
    );
    assert!(h.stoat.quit_all_confirm.is_none());
}

#[test]
fn quit_all_confirm_ctrl_c_cancels() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_focused_buffer("unsaved");
    dispatch(&mut h.stoat, &QuitAll);
    let event = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(h.stoat.update(Event::Key(event)), UpdateEffect::Redraw);
    assert!(h.stoat.quit_all_confirm.is_none());
}

/// Opened from insert mode, the confirm takes its keys as from normal mode, so
/// an answer types nothing into the file behind it.
#[test]
fn the_quit_confirm_takes_its_keys_from_insert_mode() {
    let answers = [
        KeyCode::Char('y'),
        KeyCode::Enter,
        KeyCode::Char('n'),
        KeyCode::Esc,
    ]
    .map(|code| {
        let mut h = stoat::test_harness::TestHarness::default();
        h.seed_focused_buffer("unsaved");
        h.type_keys("i");
        dispatch(&mut h.stoat, &QuitAll);
        let effect = h.stoat.update(Event::Key(keys::key(code)));
        (
            effect,
            h.stoat.quit_all_confirm.is_some(),
            h.focused_buffer_text(),
        )
    });

    let answered = |effect, open| (effect, open, "unsaved".to_string());
    assert_eq!(
        answers,
        [
            answered(UpdateEffect::Quit, true),
            answered(UpdateEffect::Quit, true),
            answered(UpdateEffect::Redraw, false),
            answered(UpdateEffect::Redraw, false),
        ],
    );
}

/// A view that binds Enter leaves the key to the confirm over it.
#[test]
fn enter_confirms_the_quit_over_a_table_and_over_the_commits() {
    let over = |open: fn(&mut stoat::test_harness::TestHarness)| {
        let mut h = stoat::test_harness::TestHarness::default();
        h.seed_focused_buffer("unsaved");
        open(&mut h);
        dispatch(&mut h.stoat, &QuitAll);
        let effect = h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
        (h.stoat.current_view(), effect)
    };

    let table = over(|h| {
        h.fake_fs().insert_file("/repo/sales.csv", SALES_CSV);
        h.open_file(Path::new("/repo/sales.csv"));
        h.settle();
    });
    let commits = over(|h| {
        h.seed_linear_history("/repo", &[("c1", "first", &[("a.rs", "a\n")])]);
        h.open_commits("/repo");
    });
    assert_eq!(
        [table, commits],
        [
            (Some("table"), UpdateEffect::Quit),
            (Some("commits"), UpdateEffect::Quit),
        ],
    );
}

#[test]
fn split_new_right_uses_fresh_scratch_buffer() {
    let mut stoat = stoat();
    editor::seed_focused_buffer(&mut stoat, "original");

    let original_pane = stoat.active_workspace().panes.focus();
    let original_buffer_id = match stoat.active_workspace().panes.pane(original_pane).view {
        View::Editor(eid) => stoat.active_workspace().editors[eid].buffer_id,
        _ => panic!("focused pane is not an editor"),
    };

    dispatch(&mut stoat, &SplitNewRight);
    assert_eq!(stoat.active_workspace().panes.pane_count(), 2);

    let ws = stoat.active_workspace();
    let new_pane = ws.panes.focus();
    assert_ne!(new_pane, original_pane);

    let new_editor_id = match ws.panes.pane(new_pane).view {
        View::Editor(eid) => eid,
        _ => panic!("new pane is not an editor"),
    };
    let new_buffer_id = ws.editors[new_editor_id].buffer_id;
    assert_ne!(new_buffer_id, original_buffer_id);

    let new_buffer = ws.buffers.get(new_buffer_id).expect("buffer exists");
    let guard = new_buffer.read().expect("buffer poisoned");
    assert_eq!(guard.snapshot.visible_text.to_string(), "");

    let original_buffer = ws.buffers.get(original_buffer_id).expect("buffer exists");
    let original_guard = original_buffer.read().expect("buffer poisoned");
    assert_eq!(original_guard.snapshot.visible_text.to_string(), "original");
}

#[test]
fn type_action_direct() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.type_action("SetMode(space)");
    let last = h.frames().last().expect("no frames");
    assert_eq!(last.mode, "space");
}

#[test]
fn open_file_shows_in_focused_pane() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = h.write_file("test.txt", "hello world");

    h.open_file(&path);
    let frame = h.snapshot();
    assert_eq!(frame.pane_count, 1);
    h.assert_snapshot("open_file_shows_in_focused_pane");
}

#[test]
fn toggle_syntax_highlight_drops_coloring_then_restores() {
    let mut h = stoat::test_harness::TestHarness::default();
    let path = h.write_file("a.rs", "fn main() {\n    let x = 1;\n}\n");
    h.open_file(&path);

    let colored = h.stoat.render();

    dispatch(&mut h.stoat, &stoat_action::ToggleSyntaxHighlight);
    let plain = h.stoat.render();
    assert_ne!(
        colored, plain,
        "toggling syntax highlighting off recolors the render",
    );
    // The code is unchanged. The snapshot shows it in the default
    // foreground with search/diagnostic highlights still available.
    h.assert_snapshot("toggle_syntax_off");

    dispatch(&mut h.stoat, &stoat_action::ToggleSyntaxHighlight);
    let restored = h.stoat.render();
    assert_eq!(
        colored, restored,
        "toggling syntax highlighting back on restores the coloring",
    );
}

#[test]
fn toggle_minimap_flips_visibility() {
    let mut h = stoat::test_harness::TestHarness::default();
    assert!(h.stoat.minimap_enabled(), "enabled by default");
    dispatch(&mut h.stoat, &stoat_action::ToggleMinimap);
    assert!(!h.stoat.minimap_enabled(), "toggle hides the minimap");
    dispatch(&mut h.stoat, &stoat_action::ToggleMinimap);
    assert!(h.stoat.minimap_enabled(), "toggle shows it again");
}

#[test]
fn toggle_wrap_overrides_then_clears() {
    use stoat_config::WrapMode;
    let mut h = stoat::test_harness::TestHarness::default();
    let override_of = |h: &mut Stoat| focused_editor_mut(h).expect("focused editor").wrap_override;

    assert_eq!(override_of(&mut h.stoat), None, "no override by default");

    dispatch(&mut h.stoat, &stoat_action::ToggleWrap);
    assert_eq!(
        override_of(&mut h.stoat),
        Some(WrapMode::None),
        "the default editor_width mode toggles to none",
    );

    dispatch(&mut h.stoat, &stoat_action::ToggleWrap);
    assert_eq!(
        override_of(&mut h.stoat),
        None,
        "a second toggle clears the override",
    );

    h.stoat.settings.editor_wrap = Some(WrapMode::None);
    dispatch(&mut h.stoat, &stoat_action::ToggleWrap);
    assert_eq!(
        override_of(&mut h.stoat),
        Some(WrapMode::EditorWidth),
        "with wrap configured off, the toggle overrides to editor_width",
    );
}

#[test]
fn single_minimap_mode_resolves_and_survives_toggle() {
    use stoat_config::MinimapMode;
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.settings.editor_minimap = Some(MinimapMode::Single);
    assert_eq!(h.stoat.minimap_mode(), MinimapMode::Single);
    assert!(h.stoat.minimap_enabled(), "single mode shows the minimap");
    dispatch(&mut h.stoat, &stoat_action::ToggleMinimap);
    assert!(!h.stoat.minimap_enabled(), "toggle hides it in single mode");
    dispatch(&mut h.stoat, &stoat_action::ToggleMinimap);
    assert!(h.stoat.minimap_enabled(), "toggle shows it again");
    assert_eq!(
        h.stoat.minimap_mode(),
        MinimapMode::Single,
        "and it returns to single, not per-pane"
    );
}

#[test]
fn unset_editor_minimap_defaults_to_single() {
    use stoat_config::MinimapMode;
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.settings.editor_minimap = None;
    assert_eq!(
        h.stoat.minimap_mode(),
        MinimapMode::Single,
        "an unset editor.minimap defaults to the single strip"
    );
}

#[test]
fn toggle_key_hints_flips_visibility() {
    let mut h = stoat::test_harness::TestHarness::default();
    assert!(!h.stoat.key_hints_visible, "hidden by default");
    dispatch(&mut h.stoat, &stoat_action::ToggleKeyHints);
    assert!(h.stoat.key_hints_visible, "first toggle shows the hints");
    dispatch(&mut h.stoat, &stoat_action::ToggleKeyHints);
    assert!(!h.stoat.key_hints_visible, "second toggle hides the hints");
}

#[test]
fn dismiss_key_hints_hides_a_shown_box_and_no_ops_when_clear() {
    let mut h = stoat::test_harness::TestHarness::default();
    dispatch(&mut h.stoat, &stoat_action::ToggleKeyHints);
    assert!(h.stoat.key_hints_visible, "toggle shows the hints");

    let effect = dispatch(&mut h.stoat, &stoat_action::DismissKeyHints);
    assert!(!h.stoat.key_hints_visible, "dismiss hides the hints");
    assert_eq!(effect, UpdateEffect::Redraw, "hiding the box redraws");

    let effect = dispatch(&mut h.stoat, &stoat_action::DismissKeyHints);
    assert!(!h.stoat.key_hints_visible, "dismiss again stays hidden");
    assert_eq!(
        effect,
        UpdateEffect::None,
        "an already-hidden box schedules no frame"
    );
}

#[test]
fn toggle_key_hints_paints_the_overlay_in_normal_mode() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 60);

    assert!(
        !hint_box_visible(&mut h.stoat, "normal"),
        "normal mode shows no hint box by default",
    );
    dispatch(&mut h.stoat, &stoat_action::ToggleKeyHints);
    assert!(
        hint_box_visible(&mut h.stoat, "normal"),
        "toggling on paints the normal-mode hint box",
    );
    dispatch(&mut h.stoat, &stoat_action::DismissKeyHints);
    assert!(
        !hint_box_visible(&mut h.stoat, "normal"),
        "dismissing hides it again",
    );
}

#[test]
fn space_pane_display_chord_suppresses_the_hint_box() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 60);

    h.type_keys("space a");
    assert!(
        hint_box_visible(&mut h.stoat, "space_pane_nav"),
        "the parent chord mode auto-shows its hint box",
    );

    h.type_keys("e");
    assert!(
        !hint_box_visible(&mut h.stoat, "space_pane_display"),
        "the display chord suppresses the hint box so only the badges show",
    );
}

/// A chord auto-shows its hint box for the one press it takes. Pinning it
/// turns it into a run, so the box goes rather than cover the text until
/// Escape.
#[test]
fn a_pinned_chord_hides_the_hint_box() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 60);

    h.type_keys("space g");
    assert!(
        hint_box_visible(&mut h.stoat, "space_goto"),
        "the unpinned chord auto-shows its hint box",
    );

    h.type_keys("g");
    assert!(
        !hint_box_visible(&mut h.stoat, "space_goto"),
        "pinning the chord takes the box down",
    );
}

/// The reader who wants the box through the run says so once in the config.
#[test]
fn pin_hides_hints_off_keeps_the_box_through_a_pinned_chord() {
    let settings = Settings {
        ui_pin_hides_hints: Some(false),
        ..Settings::default()
    };
    let mut h = stoat::test_harness::TestHarness::new_with_settings(160, 60, settings);

    h.type_keys("space g g");
    assert!(
        hint_box_visible(&mut h.stoat, "space_goto"),
        "the setting keeps the box up while the chord is pinned",
    );
}

/// The toggle is a session flag the paint reads last, so it reaches a box
/// the pin took down.
#[test]
fn the_key_hints_toggle_shows_the_box_a_pin_hid() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 60);

    h.type_keys("space g g");
    assert!(
        !hint_box_visible(&mut h.stoat, "space_goto"),
        "the pinned chord starts with no box",
    );

    dispatch(&mut h.stoat, &stoat_action::ToggleKeyHints);
    assert!(
        hint_box_visible(&mut h.stoat, "space_goto"),
        "the toggle forces the box back on while the pin holds",
    );
}

/// Whether a rendered frame carries the ` {title} ` hint-box title. The rich
/// frame draws the box off-grid, so the scene is composited back before the
/// scan.
fn hint_box_visible(stoat: &mut Stoat, title: &str) -> bool {
    use stoat::test_harness::apc;
    use stoatty_protocol::command;

    let needle = format!(" {title} ");
    let mut buf = stoat.render();
    let cmds = command::decode_stream(&stoat.surface.apc_scene.all_bytes());
    apc::composite_scene(&mut buf, &cmds);
    let area = buf.area;
    (area.y..area.y + area.height).any(|y| {
        let row: String = (area.x..area.x + area.width)
            .map(|x| buf[(x, y)].symbol())
            .collect();
        row.contains(&needle)
    })
}

fn version_badge_label(stoat: &Stoat) -> Option<String> {
    let id = stoat
        .badges
        .find_by_source(stoat::badge::BadgeSource::Version)?;
    stoat.badges.get(id).map(|b| b.label.clone())
}

#[test]
fn show_version_badge_appends_stoatty_when_inside_it() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.set_version_info("0.1.0 (aaa 2026-07-03)");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    h.stoat.set_apc_tx(tx);
    h.fake_env()
        .set("STOATTY_VERSION", "0.2.0 (bbb 2026-07-03)");

    dispatch(&mut h.stoat, &stoat_action::ShowVersion);

    assert_eq!(
        version_badge_label(&h.stoat).as_deref(),
        Some("stoat 0.1.0 (aaa 2026-07-03) | stoatty 0.2.0 (bbb 2026-07-03)"),
    );
}

#[test]
fn show_version_badge_is_dismissed_on_the_next_key() {
    let mut h = stoat::test_harness::TestHarness::default();
    dispatch(&mut h.stoat, &stoat_action::ShowVersion);
    assert!(
        version_badge_label(&h.stoat).is_some(),
        "the badge is shown after ShowVersion",
    );

    h.type_keys("j");
    assert!(
        version_badge_label(&h.stoat).is_none(),
        "the next key press retires the version badge",
    );
}

#[test]
fn dispatch_show_cwd_reports_git_root() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.stoat.active_workspace_mut().git_root = "/some/root".into();

    dispatch(&mut h.stoat, &stoat_action::ShowCwd);

    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("Current working directory is /some/root"),
    );
}

#[test]
fn open_file_replaces_focused_pane_does_not_split() {
    let mut h = stoat::test_harness::TestHarness::default();
    let a = h.write_file("a.txt", "file A");
    let b = h.write_file("b.txt", "file B");

    h.open_file(&a);
    h.open_file(&b);
    let frame = h.snapshot();
    assert_eq!(frame.pane_count, 1);
    h.assert_snapshot("open_file_replaces_focused_pane");
}

#[test]
fn split_then_open_creates_multi_pane_layout() {
    let mut h = stoat::test_harness::TestHarness::default();
    let a = h.write_file("a.txt", "AAA");
    let b = h.write_file("b.txt", "BBB");
    let c = h.write_file("c.txt", "CCC");

    h.open_file(&a);
    h.type_action("SplitRight()");
    h.open_file(&b);
    h.type_action("SplitRight()");
    h.open_file(&c);
    let frame = h.snapshot();
    assert_eq!(frame.pane_count, 3);
    h.assert_snapshot("split_then_open_three");
}

#[test]
fn open_missing_file_creates_empty_buffer() {
    let path = std::path::PathBuf::from("/test/does_not_exist.txt");

    let mut h = stoat::test_harness::TestHarness::default();
    h.open_file(&path);
    let frame = h.snapshot();
    assert_eq!(frame.pane_count, 1);
}

#[test]
fn open_file_via_fs_host_reads_from_fake_fs() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.fake_fs
        .insert_file("/work/hello.txt", b"greetings from fake fs");
    h.stoat.open_file(Path::new("/work/hello.txt"));
    let ws = h.stoat.active_workspace();
    let focused = ws.panes.focus();
    let editor_id = match ws.panes.pane(focused).view {
        View::Editor(id) => id,
        _ => panic!("focused pane is not an editor"),
    };
    let editor = ws.editors.get(editor_id).unwrap();
    let buffer = ws.buffers.get(editor.buffer_id).unwrap();
    let guard = buffer.read().unwrap();
    assert_eq!(
        guard.snapshot.visible_text.to_string(),
        "greetings from fake fs"
    );
}

#[test]
fn type_action_quit_from_space() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.type_keys("space");
    h.type_action("Quit");
}

#[test]
#[should_panic(expected = "unreachable")]
fn type_action_unreachable_panics() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.type_action("NonExistentAction");
}

#[test]
fn type_action_reaches_a_binding_gated_on_the_live_state() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.open_side_by_side(("/pair/a.txt", "a\n"), ("/pair/b.txt", "b\n"));
    h.type_action("DiffPair()");
    assert_eq!(
        focused_editor_mut(&mut h.stoat).map(|editor| editor.diff_view),
        Some(true),
        "space d D reaches DiffPair only under the live pair value",
    );
}

#[test]
fn new_workspace_adds_fresh_workspace_and_switches() {
    let mut h = stoat::test_harness::TestHarness::default();
    let original = h.stoat.active_workspace;
    assert_eq!(h.stoat.workspaces.len(), 1);

    h.type_action("NewWorkspace()");

    assert_eq!(h.stoat.workspaces.len(), 2);
    assert_ne!(h.stoat.active_workspace, original);
    let new_ws = h.stoat.active_workspace();
    assert_eq!(new_ws.panes.pane_count(), 1);
    assert_eq!(new_ws.editors.len(), 1);
    assert!(new_ws.rebase.is_none());
}

#[test]
fn copy_workspace_duplicates_pane_layout() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.type_action("SplitRight()");
    let before_pane_count = h.stoat.active_workspace().panes.pane_count();
    assert_eq!(before_pane_count, 2);

    h.type_action("CopyWorkspace()");

    assert_eq!(h.stoat.workspaces.len(), 2);
    let new_ws = h.stoat.active_workspace();
    assert_eq!(new_ws.panes.pane_count(), before_pane_count);
}

/// A copy installs through a restore, so it carries its source's layout for
/// each window that the source used.
#[test]
fn copy_workspace_carries_its_window_layouts() {
    let mut h = stoat::test_harness::TestHarness::default();
    let w = h.open_window("w2", 40, 10);
    h.stoat.focus_window(w);
    h.stoat.active_workspace_mut().panes.split(Axis::Vertical);
    h.stoat.focus_window(MAIN_WINDOW);

    dispatch(&mut h.stoat, &stoat_action::CopyWorkspace);
    h.settle();
    h.stoat.drive_background();

    let windows: Vec<(String, usize)> = h
        .stoat
        .active_workspace()
        .window_trees()
        .iter()
        .map(|(name, tree)| ((*name).to_owned(), tree.pane_count()))
        .collect();
    assert_eq!(
        (h.stoat.workspaces.len(), windows),
        (2, vec![("w2".to_owned(), 2)]),
        "a copy should carry the window layout its source used",
    );
}

#[test]
fn copy_workspace_clones_buffer_contents() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.fake_fs.insert_file("/work/note.txt", b"original text");
    h.stoat.open_file(Path::new("/work/note.txt"));

    h.type_action("CopyWorkspace()");

    let ws = h.stoat.active_workspace();
    let focused = ws.panes.focus();
    let editor_id = match &ws.panes.pane(focused).view {
        View::Editor(id) => *id,
        other => panic!("expected editor in focused pane, got {other:?}"),
    };
    let editor = ws.editors.get(editor_id).expect("editor missing");
    let buffer = ws.buffers.get(editor.buffer_id).expect("buffer missing");
    let guard = buffer.read().expect("buffer poisoned");
    assert_eq!(guard.snapshot.visible_text.to_string(), "original text");
}

/// A copy replays its buffers on the blocking pool rather than on the run
/// loop, so it waits under the restoring badge until the replay installs.
#[test]
fn copying_a_workspace_replays_on_the_pool() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.fake_fs.insert_file("/work/note.txt", b"original text");
    h.stoat.open_file(Path::new("/work/note.txt"));
    h.stoat.active_workspace_mut().name = "source".to_owned();
    h.settle();

    let hops = h.blocking_calls();
    let name = h.stoat.active_workspace().name.clone();
    let state = |h: &stoat::test_harness::TestHarness| {
        let ws = h.stoat.active_workspace();
        (
            ws.badges
                .find_by_source(stoat::badge::BadgeSource::SessionRestore)
                .is_some(),
            h.blocking_calls() - hops,
            ws.name.clone(),
            ws.buffers.open_paths(),
        )
    };
    dispatch(&mut h.stoat, &stoat_action::CopyWorkspace);
    let pending = state(&h);
    h.settle();
    h.stoat.drive_background();

    assert_eq!(
        [pending, state(&h)],
        [
            (true, 0, name.clone(), Vec::new()),
            (
                false,
                1,
                name,
                vec![Path::new("/work/note.txt").to_path_buf()]
            ),
        ],
        "the copy waits under its badge and its source's name until one pool hop \
         replays its buffers",
    );
}

/// A compacted history drops the insertions that a live anchor names, so a
/// copy re-takes its anchors against the replayed seed. A cursor inside the
/// appended run stays where it was instead of falling to the file's top.
#[test]
fn a_copy_keeps_a_cursor_inside_a_compacted_buffers_appended_run() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.fake_fs.insert_file("/work/long.txt", b"abcdefghij\n");
    h.stoat.open_file(Path::new("/work/long.txt"));
    let cursor = 11 + OPS_COMPACT_THRESHOLD / 2;

    let focused_buffer = |stoat: &mut Stoat| {
        let editor = focused_editor_mut(stoat).expect("an editor has the focus");
        let id = editor.buffer_id;
        stoat
            .active_workspace()
            .buffers
            .get(id)
            .expect("buffer open")
    };
    let buffer = focused_buffer(&mut h.stoat);
    {
        let mut guard = buffer.write().expect("buffer poisoned");
        for _ in 0..OPS_COMPACT_THRESHOLD {
            let end = guard.rope().len();
            guard.edit(end..end, "x");
        }
    }
    let multi = MultiBuffer::singleton(buffer).snapshot();
    let mut selections = SelectionsCollection::new();
    selections.insert_cursor(
        multi.anchor_at(cursor, Bias::Right),
        SelectionGoal::None,
        &multi,
    );
    focused_editor_mut(&mut h.stoat)
        .expect("an editor has the focus")
        .selections = selections;

    dispatch(&mut h.stoat, &stoat_action::CopyWorkspace);
    h.settle();
    h.stoat.drive_background();

    let head = focused_editor_mut(&mut h.stoat)
        .expect("the copy's editor has the focus")
        .selections
        .newest_anchor()
        .start;
    let landed = focused_buffer(&mut h.stoat)
        .read()
        .expect("buffer poisoned")
        .resolve_anchor(&head);
    assert_eq!(
        landed, cursor,
        "the copy's cursor stays inside the appended run"
    );
}

/// A copy leaves a blame checkout with its source, since the checkout's
/// HEAD and stash belong to the workspace that made them.
///
/// HEAD stands on the walk's commit, so a walk that reaches the copy passes
/// the check of HEAD and stays there.
#[test]
fn copy_workspace_leaves_a_blame_checkout_with_its_source() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.fake_git().add_repo("/repo").set_head("c1");
    h.stoat.active_workspace_mut().review_walk = Some(ReviewWalk::blame_checkout(
        "c1",
        ReturnRef::Branch("main".into()),
        None,
    ));
    let source = h.stoat.active_workspace;

    h.type_action("CopyWorkspace()");
    h.settle();
    h.stoat.drive_background();
    h.settle();
    assert_eq!(
        (
            h.stoat.workspaces[source].review_walk.is_some(),
            h.stoat.active_workspace().review_walk.is_some(),
        ),
        (true, false),
    );
}

/// A copy leaves a rebase with its source too, since the half-applied git state
/// belongs to the workspace that started it.
#[test]
fn copy_workspace_leaves_a_rebase_with_its_source() {
    let mut h = stoat::test_harness::TestHarness::default();
    let plan = RebaseState::new("/repo".into(), "c0".into(), Vec::new());
    let mut active = ActiveRebase::new(plan.clone(), None);
    active.pause = Some(RebasePause::Edit {
        cherry_picked_commit: "c1".into(),
    });
    let ws = h.stoat.active_workspace_mut();
    ws.rebase = Some(plan);
    ws.rebase_active = Some(active);
    let source = h.stoat.active_workspace;

    h.type_action("CopyWorkspace()");
    h.settle();
    h.stoat.drive_background();

    let rebases = |id| {
        let ws = &h.stoat.workspaces[id];
        (ws.rebase.is_some(), ws.rebase_active.is_some())
    };
    assert_eq!(
        [source, h.stoat.active_workspace].map(rebases),
        [(true, true), (false, false)]
    );
}

#[test]
fn copy_workspace_gets_distinct_uid() {
    let mut h = stoat::test_harness::TestHarness::default();
    let source_uid = h.stoat.active_workspace().uid;

    h.advance_clock(Duration::from_nanos(1));
    h.type_action("CopyWorkspace()");

    let copy_uid = h.stoat.active_workspace().uid;
    assert_ne!(
        source_uid, copy_uid,
        "copy must have its own uid so both workspaces can persist",
    );
}

#[test]
fn copy_workspace_gives_a_commits_pane_a_list_of_its_own() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.seed_linear_history("/repo", &[("a1b2c3d4", "one", &[("a.rs", "1\n")])]);
    h.open_commits("/repo");
    let source = h.stoat.active_workspace;

    dispatch(&mut h.stoat, &stoat_action::CopyWorkspace);
    h.settle();
    h.stoat.drive_background();

    let copy = h.stoat.active_workspace();
    let live = match copy.panes.pane(copy.panes.focus()).view {
        View::Commits(id) => copy.commit_lists.contains_key(id),
        _ => false,
    };
    assert_eq!(
        (
            live,
            copy.commit_lists.len(),
            h.stoat.workspaces[source].commit_lists.len()
        ),
        (true, 1, 1),
        "the copy's commits pane names a list of its own, and the source keeps its list"
    );
}

#[test]
fn switch_workspace_opens_picker() {
    let mut h = stoat::test_harness::TestHarness::default();
    let first = h.stoat.active_workspace;
    h.type_action("NewWorkspace()");
    assert!(h.stoat.workspace_picker.is_none());

    h.type_action("SwitchWorkspace()");

    assert!(h.stoat.workspace_picker.is_some());
    let picker = h.stoat.workspace_picker.as_ref().unwrap();
    assert_eq!(
        picker.entries().iter().map(|e| e.id).collect::<Vec<_>>(),
        [Some(first)],
        "the untouched active workspace has no row"
    );
}

/// A launch that opens into its only workspace has nothing to pick from, so
/// the entry point the binary calls leaves the finder closed.
#[test]
fn the_bare_launch_entry_point_skips_a_lone_workspace() {
    let mut h = stoat::test_harness::TestHarness::default();
    assert!(h.stoat.workspace_picker.is_none());

    h.stoat.open_workspace_picker();

    assert!(
        h.stoat.workspace_picker.is_none(),
        "a lone row is the workspace the launch already sits in, so there is nothing to pick",
    );
}

/// A bare launch reaches the same finder the key does, through the entry
/// point the binary calls rather than through a dispatch.
#[test]
fn the_bare_launch_entry_point_opens_the_picker_with_a_second_workspace() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.type_action("NewWorkspace()");

    h.stoat.open_workspace_picker();

    let entries = h
        .stoat
        .workspace_picker
        .as_ref()
        .map(|picker| picker.entries().len());
    assert_eq!(
        entries,
        Some(1),
        "the other workspace is the one row to pick"
    );
}

/// An explicit ask deserves an answer, so the dispatch path opens the finder
/// where the bare-launch wrapper skips it.
#[test]
fn switch_workspace_opens_the_picker_even_when_lone() {
    let mut h = stoat::test_harness::TestHarness::default();

    h.type_action("SwitchWorkspace()");

    let entries = h
        .stoat
        .workspace_picker
        .as_ref()
        .map(|picker| picker.entries().len());
    assert_eq!(
        entries,
        Some(1),
        "SwitchWorkspace answers the ask at one row"
    );
}

/// The picker opens on the session focused before this one, so Enter alone
/// returns there. The test clock moves only when told, so it advances
/// between the switches to give each workspace its own focus instant.
#[test]
fn picker_enter_switches_to_selected_workspace() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.advance_clock(Duration::from_secs(1));
    h.type_action("NewWorkspace()");
    let second = h.stoat.active_workspace;
    h.advance_clock(Duration::from_secs(1));
    h.type_action("NewWorkspace()");
    assert_eq!(h.stoat.workspaces.len(), 3);

    h.type_action("SwitchWorkspace()");
    h.type_keys("enter");

    assert_eq!(
        (h.stoat.workspace_picker.is_none(), h.stoat.active_workspace),
        (true, second),
        "Enter closes the picker on the previous session"
    );
}

#[test]
fn picker_escape_closes_without_switching() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.type_action("NewWorkspace()");
    let before = h.stoat.active_workspace;

    h.type_action("SwitchWorkspace()");
    h.type_keys("escape");

    assert!(h.stoat.workspace_picker.is_none());
    assert_eq!(h.stoat.active_workspace, before);
}

#[test]
fn close_workspace_refuses_when_only_one_remains() {
    let mut h = stoat::test_harness::TestHarness::default();
    let only = h.stoat.active_workspace;

    dispatch(&mut h.stoat, &stoat_action::CloseWorkspace);

    assert_eq!(h.stoat.workspaces.len(), 1);
    assert_eq!(h.stoat.active_workspace, only);
}

#[test]
fn snapshot_workspace_picker_listing() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.type_action("NewWorkspace()");
    // NewWorkspace builds a Workspace via the production path, which
    // generates a random uid-derived name. Clear it before opening
    // the picker so the rendered snapshot is stable across runs.
    for (_, ws) in h.stoat.workspaces.iter_mut() {
        ws.name = String::new();
    }
    h.type_action("SwitchWorkspace()");
    h.assert_snapshot("workspace_picker_listing");
}

/// The picker's hints used to be a hand-written list that had already lost
/// track of Tab. Naming that binding pins the box to the keymap, so a
/// future hand-written list cannot quietly reintroduce the drift. The
/// picker shows its box on the hints toggle alone.
#[test]
fn the_picker_hints_list_every_binding_the_keymap_holds() {
    let mut h = stoat::test_harness::TestHarness::with_size(160, 40);
    h.stoat.key_hints_visible = true;
    h.type_action("SwitchWorkspace()");
    h.snapshot();

    let buf = h.rendered_buffer();
    let painted: String = (buf.area.y..buf.area.y + buf.area.height)
        .map(|row| {
            (buf.area.x..buf.area.x + buf.area.width)
                .map(|col| buf[(col, row)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");

    for expected in [
        "complete from the picker",
        "page the picker down",
        "rename the picker row's session",
        "toggle the workspace picker scope",
        "cancel prompt input",
    ] {
        assert!(
            painted.contains(expected),
            "the hints box lists {expected:?}, which config binds:\n{painted}"
        );
    }
}

#[test]
fn typing_in_the_picker_filters_the_list() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.type_action("NewWorkspace()");
    h.type_action("NewWorkspace()");
    let active = h.stoat.active_workspace;
    let ids: Vec<_> = h
        .stoat
        .workspaces
        .keys()
        .filter(|&id| id != active)
        .collect();
    h.stoat.workspaces[ids[0]].name = "alpha".into();
    h.stoat.workspaces[ids[1]].name = "beta".into();

    h.type_action("SwitchWorkspace()");
    assert_eq!(
        h.stoat.workspace_picker.as_ref().unwrap().filtered().len(),
        2,
        "both other workspaces list before filtering"
    );

    h.type_text("alph");

    let picker = h.stoat.workspace_picker.as_ref().unwrap();
    assert_eq!(picker.filtered().len(), 1, "typing narrows to the match");
    assert_eq!(
        picker.selected_entry().map(|e| e.basename.as_str()),
        Some("alpha")
    );
}

#[test]
fn fresh_workspace_is_fresh() {
    let h = stoat::test_harness::TestHarness::default();
    assert!(h.stoat.active_workspace().is_fresh());
}

#[test]
fn typing_in_scratch_breaks_freshness() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.edit_focused(0..0, "x");
    assert!(!h.stoat.active_workspace().is_fresh());
}

#[test]
fn opening_file_breaks_freshness() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.fake_fs.insert_file("/work/note.txt", b"hello");
    h.stoat.open_file(Path::new("/work/note.txt"));
    assert!(!h.stoat.active_workspace().is_fresh());
}

#[test]
fn splitting_pane_breaks_freshness() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.type_action("SplitRight()");
    assert!(!h.stoat.active_workspace().is_fresh());
}

#[test]
fn opening_a_tab_breaks_freshness() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.type_action("NewTab()");
    assert!(!h.stoat.active_workspace().is_fresh());
}

#[test]
fn a_file_buffer_behind_a_closed_pane_breaks_freshness() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.type_action("SplitRight()");
    h.fake_fs.insert_file("/work/note.txt", b"hello");
    h.stoat.open_file(Path::new("/work/note.txt"));
    h.type_action("ClosePane()");
    assert!(!h.stoat.active_workspace().is_fresh());
}

#[test]
fn an_open_workspace_picker_keeps_a_workspace_fresh() {
    let mut h = stoat::test_harness::TestHarness::default();
    workspace::open_workspace_picker(&mut h.stoat);
    assert!(h.stoat.workspace_picker.is_some(), "the picker is open");
    assert!(h.stoat.active_workspace().is_fresh());
}

#[test]
fn typing_in_a_picker_filter_keeps_a_workspace_fresh() {
    let mut h = stoat::test_harness::TestHarness::default();
    workspace::open_workspace_picker(&mut h.stoat);
    h.type_text("abc");
    assert!(h.stoat.workspace_picker.is_some(), "the picker is open");
    assert!(h.stoat.active_workspace().is_fresh());
}

#[test]
fn an_open_palette_keeps_a_workspace_fresh() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.type_keys(":");
    assert!(h.stoat.command_palette.is_some(), "the palette is open");
    assert!(h.stoat.active_workspace().is_fresh());
}

#[test]
fn a_file_open_behind_a_picker_breaks_freshness() {
    let mut h = stoat::test_harness::TestHarness::default();
    h.fake_fs.insert_file("/work/note.txt", b"hello");
    h.stoat.open_file(Path::new("/work/note.txt"));
    workspace::open_workspace_picker(&mut h.stoat);
    assert!(!h.stoat.active_workspace().is_fresh());
}

#[test]
fn close_workspace_switches_to_sibling() {
    let mut h = stoat::test_harness::TestHarness::default();
    let first = h.stoat.active_workspace;
    h.type_action("NewWorkspace()");
    let second = h.stoat.active_workspace;
    assert_ne!(first, second);

    h.type_action("CloseWorkspace()");

    assert_eq!(h.stoat.workspaces.len(), 1);
    assert_eq!(h.stoat.active_workspace, first);
    assert!(h.stoat.workspaces.get(second).is_none());
}

#[test]
fn rename_workspace_sets_active_workspace_name() {
    let mut stoat = stoat();
    dispatch(
        &mut stoat,
        &RenameWorkspace {
            name: "alpha".to_string(),
        },
    );
    assert_eq!(stoat.active_workspace().name, "alpha");
}

#[test]
fn rename_workspace_with_empty_name_clears_back_to_fallback() {
    let mut stoat = stoat();
    dispatch(
        &mut stoat,
        &RenameWorkspace {
            name: "alpha".to_string(),
        },
    );
    assert_eq!(stoat.active_workspace().name, "alpha");
    dispatch(
        &mut stoat,
        &RenameWorkspace {
            name: String::new(),
        },
    );
    assert_eq!(stoat.active_workspace().name, "");
}

#[test]
fn last_picker_action_records_command_palette() {
    let mut stoat = stoat();
    dispatch(&mut stoat, &stoat_action::OpenCommandPalette);
    assert_eq!(stoat.last_picker_action, Some("OpenCommandPalette"));
}

/// The palette owns an editor of its own, so a close leaves the pane
/// editor in the mode it held when the palette opened over it.
#[test]
fn open_command_palette_from_insert_mode_leaves_insert_behind_it() {
    let mut stoat = stoat();
    stoat.set_focused_mode("insert".into());

    dispatch(&mut stoat, &stoat_action::OpenCommandPalette);
    dispatch(&mut stoat, &stoat_action::CancelPromptInput);

    assert_eq!(stoat.focused_mode(), "insert");
}

#[test]
fn last_picker_recall_no_op_with_no_history() {
    let mut stoat = stoat();
    assert_eq!(
        dispatch(&mut stoat, &stoat_action::OpenLastPicker),
        UpdateEffect::None
    );
    assert!(stoat.command_palette.is_none());
    assert!(stoat.jumplist_picker.is_none());
    assert!(stoat.diagnostics_picker.is_none());
}

#[test]
fn last_picker_recall_reopens_jumplist_after_close() {
    let mut stoat = stoat();
    editor::seed_focused_buffer(&mut stoat, "alpha\nbeta\ngamma\n");
    dispatch(&mut stoat, &SaveSelection);
    dispatch(&mut stoat, &MoveDown);
    dispatch(&mut stoat, &SaveSelection);
    dispatch(&mut stoat, &stoat_action::OpenJumplistPicker);
    assert_eq!(
        stoat.last_picker_action,
        Some("OpenJumplistPicker"),
        "open should record the recall target"
    );
    stoat.jumplist_picker = None;
    assert_eq!(
        dispatch(&mut stoat, &stoat_action::OpenLastPicker),
        UpdateEffect::Redraw
    );
    assert!(stoat.jumplist_picker.is_some(), "recall should reopen");
}

/// The recall chord hands the space leader's mode back, and the order
/// decides which editor takes it. After the re-open, focus is the recalled
/// picker's own input, so a switch there drops it out of insert.
///
/// A picker that reopens but takes no keys reads as a broken chord. It sits
/// on screen, and nothing the user types reaches it.
#[test]
fn the_recall_chord_reopens_a_picker_that_takes_keys() {
    let mut h = stoat::test_harness::TestHarness::with_size(80, 20);
    dispatch(&mut h.stoat, &stoat_action::OpenCommandPalette);
    h.type_keys("escape");

    h.type_keys("space '");
    h.type_text("th");

    let palette = h
        .stoat
        .command_palette
        .as_ref()
        .expect("the chord reopens the palette");
    assert_eq!(
        palette.input.text(h.stoat.active_workspace()),
        "th",
        "the recalled palette takes the keys typed into it",
    );
    assert_eq!(h.stoat.focused_mode(), "insert", "its input stays live");
}

/// The text and compressed flag a read of `path` hands back, or the kind
/// of its error.
fn read_text(fs: &stoat::host::FakeFs, path: &str) -> Result<(String, bool), std::io::ErrorKind> {
    match read_open_content(fs, Path::new(path)) {
        Ok(OpenContent::Text { text, compressed }) => Ok((text, compressed)),
        Ok(_) => panic!("{path} read as something other than text"),
        Err(e) => Err(e.kind()),
    }
}

#[test]
fn a_gzip_file_opens_as_its_decompressed_text() {
    let fs = stoat::host::FakeFs::new();
    let bytes = stoat::test_harness::gzip(b"fn main() {}\n");
    fs.insert_file("/w/main.rs.gz", &bytes);

    let read = read_text(&fs, "/w/main.rs.gz");
    let mut on_disk = Vec::new();
    fs.read(Path::new("/w/main.rs.gz"), &mut on_disk)
        .expect("read");

    assert_eq!(
        (read, on_disk),
        (Ok(("fn main() {}\n".to_string(), true)), bytes),
        "the open decompresses in memory, and the file keeps its gzip bytes",
    );
}

#[test]
fn a_truncated_gzip_stream_fails_as_invalid_data() {
    let fs = stoat::host::FakeFs::new();
    let bytes = stoat::test_harness::gzip(b"fn main() {}\n");
    fs.insert_file("/w/cut.gz", &bytes[..bytes.len() / 2]);

    assert_eq!(
        read_text(&fs, "/w/cut.gz"),
        Err(std::io::ErrorKind::InvalidData)
    );
}

#[test]
fn read_text_via_host_decompresses_gzip() {
    let fs = stoat::host::FakeFs::new();
    fs.insert_file("/w/a.gz", stoat::test_harness::gzip(b"hello\n"));
    fs.insert_file("/w/b.txt", b"plain\n");
    let read = |path: &str| read_text_via_host(&fs, Path::new(path)).ok();

    assert_eq!(
        [read("/w/a.gz"), read("/w/b.txt")],
        [Some("hello\n".to_string()), Some("plain\n".to_string())]
    );
}
