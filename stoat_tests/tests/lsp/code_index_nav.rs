use codegraph::{Confidence, Dir, Edge, EdgeKind, FileId, FileShard, Symbol, SymbolKey, Target};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use std::{ops::Range, path::PathBuf, sync::Arc};
use stoat::{
    EventLoop,
    action_handlers::{dispatch, workspace},
    app::{Stoat, UpdateEffect},
    code_index::{
        build,
        nav::{
            goto_callee, goto_caller, install_trail, jump_to_symbol, mark_trail_end,
            mark_trail_start, nearest_diff_target, present_or_pick, symbol_at_cursor, trail_clear,
            trail_next, trail_prev,
        },
    },
    host::FakeFs,
    test_harness::{TestHarness, draw_type_at_full_cell},
};
use stoat_action::{CloseWorkspace, GotoDiffCalleeDown, NewTab, OpenFile, SplitRight, registry};
use stoat_config::Settings;
use stoat_language::SymbolKind;
use stoat_scheduler::TestScheduler;

fn sym(key: u8, file: FileId, name: &str, def_range: Range<usize>) -> Symbol {
    Symbol {
        key: SymbolKey([key; 16]),
        file,
        name: name.to_string(),
        kind: SymbolKind::Function,
        container: vec![],
        def_range,
        name_range: 0..1,
        body_hash: [0u8; 32],
    }
}

fn foo_shard(file: FileId) -> FileShard {
    FileShard {
        content_hash: [0u8; 32],
        symbols: vec![sym(1, file, "foo", 0..11)],
        edges: vec![],
    }
}

fn stoat_with_repo() -> Stoat {
    draw_type_at_full_cell();
    let scheduler = Arc::new(TestScheduler::new());
    let mut stoat = Stoat::new(
        scheduler.executor(),
        Settings::default(),
        PathBuf::from("/repo"),
    );
    stoat.persistence_disabled = true;
    stoat
}

#[test]
fn jump_to_symbol_opens_file_and_symbol_at_cursor_round_trips() {
    let mut stoat = stoat_with_repo();
    let fs = Arc::new(FakeFs::new());
    fs.insert_file("/repo/src/a.rs", "fn foo() {}\n");
    stoat.set_fs_host(fs);

    let file = build::file_id("src/a.rs");
    let key = SymbolKey([1u8; 16]);
    {
        let ws = stoat.active_workspace_mut();
        ws.code_graph.insert_shard(foo_shard(file));
        ws.file_paths.insert(file, PathBuf::from("src/a.rs"));
    }

    assert_ne!(jump_to_symbol(&mut stoat, key), UpdateEffect::None);
    assert_eq!(
        symbol_at_cursor(&mut stoat),
        Some(key),
        "the jump lands the cursor inside the symbol, which resolves back to it",
    );
}

/// An open reads a file over 1 MiB in the background. The jump reads it
/// first, so the cursor lands in the symbol rather than in the buffer that
/// had focus.
#[test]
fn jump_to_symbol_in_a_large_file_lands_in_the_symbol() {
    let mut stoat = stoat_with_repo();
    let fs = Arc::new(FakeFs::new());
    let big = format!("fn foo() {{}}\n{}", "\n".repeat(1 << 20));
    fs.insert_file("/repo/src/a.rs", big.as_str());
    stoat.set_fs_host(fs);

    let file = build::file_id("src/a.rs");
    let key = SymbolKey([1u8; 16]);
    {
        let ws = stoat.active_workspace_mut();
        ws.code_graph.insert_shard(foo_shard(file));
        ws.file_paths.insert(file, PathBuf::from("src/a.rs"));
    }

    jump_to_symbol(&mut stoat, key);
    assert_eq!(symbol_at_cursor(&mut stoat), Some(key));
}

#[test]
fn jump_to_symbol_is_noop_for_an_unknown_key() {
    let mut stoat = stoat_with_repo();
    assert_eq!(
        jump_to_symbol(&mut stoat, SymbolKey([9u8; 16])),
        UpdateEffect::None
    );
}

#[test]
fn present_or_pick_one_jumps_without_a_picker() {
    let mut stoat = stoat_with_repo();
    let fs = Arc::new(FakeFs::new());
    fs.insert_file("/repo/src/a.rs", "fn foo() {}\n");
    stoat.set_fs_host(fs);

    let file = build::file_id("src/a.rs");
    let key = SymbolKey([1u8; 16]);
    {
        let ws = stoat.active_workspace_mut();
        ws.code_graph.insert_shard(foo_shard(file));
        ws.file_paths.insert(file, PathBuf::from("src/a.rs"));
    }

    assert_ne!(present_or_pick(&mut stoat, vec![key]), UpdateEffect::None);
    assert!(
        stoat.pending_symbol_picker.is_none(),
        "a lone candidate jumps directly, opening no picker",
    );
    assert_eq!(symbol_at_cursor(&mut stoat), Some(key));
}

#[test]
fn present_or_pick_many_opens_the_picker() {
    let mut stoat = stoat_with_repo();
    let file = build::file_id("src/a.rs");
    let (foo, bar) = (SymbolKey([1u8; 16]), SymbolKey([2u8; 16]));
    {
        let ws = stoat.active_workspace_mut();
        ws.code_graph.insert_shard(FileShard {
            content_hash: [0u8; 32],
            symbols: vec![sym(1, file, "foo", 0..11), sym(2, file, "bar", 12..23)],
            edges: vec![],
        });
        ws.file_paths.insert(file, PathBuf::from("src/a.rs"));
    }

    present_or_pick(&mut stoat, vec![foo, bar]);
    let picker = stoat
        .pending_symbol_picker
        .as_ref()
        .expect("several candidates open the picker");
    assert_eq!(
        picker.entries.iter().map(|e| e.symbol).collect::<Vec<_>>(),
        vec![foo, bar],
        "nav picker entries carry their symbol key",
    );
}

/// The picker guard reads keys ahead of the keymap and closes on anything
/// it does not name, so an arrow it does not name dismisses the picker.
#[test]
fn the_symbol_picker_steps_on_the_arrows() {
    let mut stoat = stoat_with_repo();
    let file = build::file_id("src/a.rs");
    let (foo, bar) = (SymbolKey([1u8; 16]), SymbolKey([2u8; 16]));
    {
        let ws = stoat.active_workspace_mut();
        ws.code_graph.insert_shard(FileShard {
            content_hash: [0u8; 32],
            symbols: vec![sym(1, file, "foo", 0..11), sym(2, file, "bar", 12..23)],
            edges: vec![],
        });
        ws.file_paths.insert(file, PathBuf::from("src/a.rs"));
    }
    present_or_pick(&mut stoat, vec![foo, bar]);

    let press = |stoat: &mut Stoat, code| {
        stoat.update(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
        stoat
            .pending_symbol_picker
            .as_ref()
            .expect("the arrow steps the picker rather than closing it")
            .selected_idx
    };

    let after_down = press(&mut stoat, KeyCode::Down);
    let after_up = press(&mut stoat, KeyCode::Up);

    assert_eq!(
        (after_down, after_up),
        (1, 0),
        "down walks toward the last entry and up walks back"
    );
}

#[test]
fn present_or_pick_empty_is_noop() {
    let mut stoat = stoat_with_repo();
    assert_eq!(present_or_pick(&mut stoat, vec![]), UpdateEffect::None);
}

#[test]
fn goto_caller_and_callee_step_the_call_axis() {
    let mut stoat = stoat_with_repo();
    let fs = Arc::new(FakeFs::new());
    fs.insert_file("/repo/src/a.rs", "fn caller() {}\nfn callee() {}\n");
    stoat.set_fs_host(fs);

    let file = build::file_id("src/a.rs");
    let (caller, callee) = (SymbolKey([1u8; 16]), SymbolKey([2u8; 16]));
    {
        let ws = stoat.active_workspace_mut();
        ws.code_graph.insert_shard(FileShard {
            content_hash: [0u8; 32],
            symbols: vec![
                sym(1, file, "caller", 0..14),
                sym(2, file, "callee", 15..29),
            ],
            edges: vec![Edge {
                from: caller,
                to: Target::Sym(callee),
                kind: EdgeKind::Calls,
                site_range: 4..10,
                confidence: Confidence::Resolved,
            }],
        });
        ws.file_paths.insert(file, PathBuf::from("src/a.rs"));
    }

    jump_to_symbol(&mut stoat, callee);
    assert_eq!(symbol_at_cursor(&mut stoat), Some(callee));
    goto_caller(&mut stoat);
    assert_eq!(
        symbol_at_cursor(&mut stoat),
        Some(caller),
        "GotoCaller steps up to the calling symbol",
    );

    goto_callee(&mut stoat);
    assert_eq!(
        symbol_at_cursor(&mut stoat),
        Some(callee),
        "GotoCallee steps down to the called symbol",
    );
}

fn call_edge(from: SymbolKey, to: SymbolKey) -> Edge {
    Edge {
        from,
        to: Target::Sym(to),
        kind: EdgeKind::Calls,
        site_range: 0..1,
        confidence: Confidence::Resolved,
    }
}

#[test]
fn nearest_diff_target_skips_unchanged_symbols() {
    let mut stoat = stoat_with_repo();
    let file = FileId(0);
    let (foo, bar, baz) = (
        SymbolKey([1u8; 16]),
        SymbolKey([2u8; 16]),
        SymbolKey([3u8; 16]),
    );
    {
        let ws = stoat.active_workspace_mut();
        ws.code_graph.insert_shard(FileShard {
            content_hash: [0u8; 32],
            symbols: vec![
                sym(1, file, "foo", 0..10),
                sym(2, file, "bar", 10..20),
                sym(3, file, "baz", 20..30),
            ],
            edges: vec![call_edge(foo, bar), call_edge(bar, baz)],
        });
        ws.changed_ranges.insert(file, vec![0..10, 20..30]);
    }

    assert_eq!(
        nearest_diff_target(stoat.active_workspace(), baz, Dir::Up),
        Some(foo),
        "skips the unchanged caller bar and lands on the changed caller foo",
    );
}

/// A repo with a four-deep call chain, the cursor parked at its unchanged
/// head, and answers `baz`, the first changed symbol below it.
///
/// `foo` calls `bar` calls `baz` calls `qux`, of which only the last two
/// carry a working-tree change. A hop down from `foo` has an unchanged
/// neighbor to skip past, and one landing on `baz` still has `qux` below it
/// to move on to.
fn stage_changed_callee(h: &mut TestHarness) -> SymbolKey {
    h.stage_review_scenario(
        "/repo",
        &[(
            "a.rs",
            "fn foo() {}\nfn bar() {}\nfn baz() {}\nfn qux() {}\n",
            "fn foo() {}\nfn bar() {}\nfn baz() { z(); }\nfn qux() { z(); }\n",
        )],
    );

    let file = build::file_id("a.rs");
    let (foo_key, bar_key, baz_key, qux_key) = (
        SymbolKey([1u8; 16]),
        SymbolKey([2u8; 16]),
        SymbolKey([3u8; 16]),
        SymbolKey([4u8; 16]),
    );
    {
        let ws = h.stoat.active_workspace_mut();
        ws.code_graph.insert_shard(FileShard {
            content_hash: [0u8; 32],
            symbols: vec![
                sym(1, file, "foo", 0..12),
                sym(2, file, "bar", 12..24),
                sym(3, file, "baz", 24..42),
                sym(4, file, "qux", 42..60),
            ],
            edges: vec![
                call_edge(foo_key, bar_key),
                call_edge(bar_key, baz_key),
                call_edge(baz_key, qux_key),
            ],
        });
        ws.file_paths.insert(file, PathBuf::from("a.rs"));
    }

    jump_to_symbol(&mut h.stoat, foo_key);
    assert_eq!(
        symbol_at_cursor(&mut h.stoat),
        Some(foo_key),
        "parked in foo"
    );
    baz_key
}

/// Every press used to walk the whole changeset on the run loop. That is the
/// repo's status, a HEAD blob and a disk read per changed file, and a diff
/// each.
///
/// What this pins is the deferral rather than the thread. The test scheduler
/// runs a blocking closure inline, so the scan's work happens on this stack
/// either way. When the cursor moves is what tells the two apart.
#[test]
fn a_diff_filtered_hop_lands_when_its_scan_does() {
    let mut h = TestHarness::with_size(40, 20);
    let baz = stage_changed_callee(&mut h);

    dispatch(&mut h.stoat, &GotoDiffCalleeDown);
    assert_eq!(
        symbol_at_cursor(&mut h.stoat),
        Some(SymbolKey([1u8; 16])),
        "the keypress moves the cursor nowhere itself",
    );
    assert!(
        h.stoat.pending_diff_nav_jump.is_some(),
        "it leaves a scan for the pump to apply",
    );

    h.settle();
    assert_eq!(
        symbol_at_cursor(&mut h.stoat),
        Some(baz),
        "which is where the hop lands, skipping past the unchanged neighbor",
    );
    assert!(
        !h.stoat.active_workspace().changed_ranges.is_empty(),
        "the landed scan installs the ranges it found",
    );
    assert!(
        h.stoat.pending_diff_nav_jump.is_none(),
        "and the scan is spent once applied",
    );
}

/// The scan describes the tree of the workspace that the hop was pressed in, so
/// what it found goes there. The hop is over once the reader has left, also for
/// a workspace over the same repository, which knows the same symbols.
#[test]
fn a_hop_lands_in_no_other_workspace() {
    let mut h = TestHarness::with_size(40, 20);
    stage_changed_callee(&mut h);
    let asker = h.stoat.active_workspace;

    let next = h.create_workspace();
    h.set_active_workspace(next);
    stage_changed_callee(&mut h);
    let baz = 24..42;
    let known = vec![baz];
    h.stoat
        .active_workspace_mut()
        .changed_ranges
        .insert(build::file_id("a.rs"), known.clone());
    h.set_active_workspace(asker);

    dispatch(&mut h.stoat, &GotoDiffCalleeDown);
    workspace::switch_active_workspace(&mut h.stoat, next);
    h.settle();

    assert_eq!(
        symbol_at_cursor(&mut h.stoat),
        Some(SymbolKey([1u8; 16])),
        "the other workspace should keep its cursor",
    );
    let ranges = |id| h.stoat.workspaces[id].changed_ranges.values().next();
    assert_eq!(ranges(next), Some(&known), "it should keep its ranges");
    assert!(ranges(asker).is_some(), "the scan should reach its asker");
}

/// The hop leaves from the cursor of one text, so it moves no cursor once the
/// reader has another text in front of them.
///
/// Each tab and each window counts its panes from the same start, so the first
/// pane of a new one has the id of the pane that the hop was pressed in.
#[test]
fn a_hop_lands_only_where_it_was_pressed() {
    let keeps_its_cursor = |place: &str, leave: fn(&mut TestHarness)| {
        let mut h = TestHarness::with_size(80, 20);
        stage_changed_callee(&mut h);

        dispatch(&mut h.stoat, &GotoDiffCalleeDown);
        leave(&mut h);
        assert!(
            h.stoat.pending_diff_nav_jump.is_some(),
            "the scan should outlast the way to {place}"
        );
        let cursor = h.stoat.focused_cursor_pos();
        h.settle();

        assert_eq!(
            h.stoat.focused_cursor_pos(),
            cursor,
            "{place} should keep its cursor"
        );
    };

    keeps_its_cursor("a split", |h| {
        dispatch(&mut h.stoat, &SplitRight);
    });
    keeps_its_cursor("a tab", |h| {
        dispatch(&mut h.stoat, &NewTab);
    });
    keeps_its_cursor("a window", |h| {
        let window = h.open_window("side", 40, 10);
        h.stoat.focus_window(window);
    });
    keeps_its_cursor("a file", |h| {
        let path = h.write_file("other.rs", "fn other() {}\n");
        dispatch(&mut h.stoat, &OpenFile { path });
    });
    keeps_its_cursor("the workspace that stays open", |h| {
        h.create_workspace();
        dispatch(&mut h.stoat, &CloseWorkspace);
    });
}

/// Two presses inside one scan window ask the same question of the same
/// tree, so the second replaces the first rather than queueing behind it.
#[test]
fn a_second_hop_press_replaces_the_scan_in_flight() {
    let mut h = TestHarness::with_size(40, 20);
    let baz = stage_changed_callee(&mut h);
    let jumps = |h: &TestHarness| {
        let panes = &h.stoat.active_workspace().panes;
        panes.pane(panes.focus()).jumplist.entries().len()
    };
    let before = jumps(&h);

    dispatch(&mut h.stoat, &GotoDiffCalleeDown);
    dispatch(&mut h.stoat, &GotoDiffCalleeDown);
    h.settle();

    assert_eq!(
        symbol_at_cursor(&mut h.stoat),
        Some(baz),
        "both presses left foo, so the pair lands one hop down",
    );
    assert_eq!(
        jumps(&h) - before,
        1,
        "the burst records one jump, not one per press",
    );
}

#[test]
fn trail_walks_the_path_between_two_marks() {
    let mut stoat = stoat_with_repo();
    let fs = Arc::new(FakeFs::new());
    fs.insert_file("/repo/src/a.rs", "fn foo() {}\nfn bar() {}\nfn baz() {}\n");
    stoat.set_fs_host(fs);

    let file = build::file_id("src/a.rs");
    let (foo, bar, baz) = (
        SymbolKey([1u8; 16]),
        SymbolKey([2u8; 16]),
        SymbolKey([3u8; 16]),
    );
    {
        let ws = stoat.active_workspace_mut();
        ws.code_graph.insert_shard(FileShard {
            content_hash: [0u8; 32],
            symbols: vec![
                sym(1, file, "foo", 0..11),
                sym(2, file, "bar", 12..23),
                sym(3, file, "baz", 24..35),
            ],
            edges: vec![call_edge(foo, bar), call_edge(bar, baz)],
        });
        ws.file_paths.insert(file, PathBuf::from("src/a.rs"));
    }

    jump_to_symbol(&mut stoat, foo);
    mark_trail_start(&mut stoat);
    jump_to_symbol(&mut stoat, baz);
    mark_trail_end(&mut stoat);
    assert_eq!(
        symbol_at_cursor(&mut stoat),
        Some(foo),
        "marking the end starts the trail at the start symbol",
    );

    trail_next(&mut stoat);
    assert_eq!(
        symbol_at_cursor(&mut stoat),
        Some(bar),
        "TrailNext visits bar between the endpoints",
    );

    trail_next(&mut stoat);
    assert_eq!(
        symbol_at_cursor(&mut stoat),
        Some(baz),
        "TrailNext reaches baz"
    );

    trail_prev(&mut stoat);
    assert_eq!(
        symbol_at_cursor(&mut stoat),
        Some(bar),
        "TrailPrev steps back to bar",
    );
    assert_eq!(
        stoat.pending_message.as_deref(),
        Some("trail 2/3: bar"),
        "each step says where along the trail it landed and on what",
    );
}

/// Both marks landing in one definition is what a trail of one stop is,
/// and it is ordinary rather than an edge. The note has to read as one
/// stop, since "1 stops" tells the reader the count is generated and
/// leaves them wondering what it miscounted.
#[test]
fn a_trail_inside_one_definition_reads_as_one_stop() {
    let mut stoat = stoat_with_repo();
    let fs = Arc::new(FakeFs::new());
    fs.insert_file("/repo/src/a.rs", "fn foo() {}\n");
    stoat.set_fs_host(fs);

    let file = build::file_id("src/a.rs");
    let foo = SymbolKey([1u8; 16]);
    {
        let ws = stoat.active_workspace_mut();
        ws.code_graph.insert_shard(FileShard {
            content_hash: [0u8; 32],
            symbols: vec![sym(1, file, "foo", 0..11)],
            edges: vec![],
        });
        ws.file_paths.insert(file, PathBuf::from("src/a.rs"));
    }

    jump_to_symbol(&mut stoat, foo);
    mark_trail_start(&mut stoat);
    jump_to_symbol(&mut stoat, foo);
    mark_trail_end(&mut stoat);

    assert_eq!(
        stoat.pending_message.as_deref(),
        Some("trail: 1 stop"),
        "one stop is one stop",
    );
}

/// Which end a reader marks first says nothing about which one calls the
/// other, so marking the callee first has to find the same code path. It
/// reads from the mark they made first, which is the direction they asked
/// to walk it in.
#[test]
fn a_trail_marked_end_first_walks_the_same_path_backward() {
    let mut stoat = stoat_with_repo();
    let fs = Arc::new(FakeFs::new());
    fs.insert_file("/repo/src/a.rs", "fn foo() {}\nfn bar() {}\nfn baz() {}\n");
    stoat.set_fs_host(fs);

    let file = build::file_id("src/a.rs");
    let (foo, bar, baz) = (
        SymbolKey([1u8; 16]),
        SymbolKey([2u8; 16]),
        SymbolKey([3u8; 16]),
    );
    {
        let ws = stoat.active_workspace_mut();
        ws.code_graph.insert_shard(FileShard {
            content_hash: [0u8; 32],
            symbols: vec![
                sym(1, file, "foo", 0..11),
                sym(2, file, "bar", 12..23),
                sym(3, file, "baz", 24..35),
            ],
            edges: vec![call_edge(foo, bar), call_edge(bar, baz)],
        });
        ws.file_paths.insert(file, PathBuf::from("src/a.rs"));
    }

    // baz is the callee, and it is marked first.
    jump_to_symbol(&mut stoat, baz);
    mark_trail_start(&mut stoat);
    assert_eq!(
        stoat.pending_message.as_deref(),
        Some("trail start marked"),
        "the start gives a sign it was taken",
    );
    assert!(
        stoat
            .active_workspace()
            .trail
            .as_ref()
            .is_some_and(|trail| trail.is_armed()),
        "a start alone arms the trail without anything to walk yet",
    );

    jump_to_symbol(&mut stoat, foo);
    mark_trail_end(&mut stoat);
    assert_eq!(
        stoat.pending_message.as_deref(),
        Some("trail: 3 stops"),
        "the reversed pair still relates, and the count says so",
    );
    assert_eq!(
        symbol_at_cursor(&mut stoat),
        Some(baz),
        "the trail starts where the reader marked first",
    );

    trail_next(&mut stoat);
    assert_eq!(symbol_at_cursor(&mut stoat), Some(bar));
    trail_next(&mut stoat);
    assert_eq!(
        symbol_at_cursor(&mut stoat),
        Some(foo),
        "and runs back up the call chain to the end mark",
    );
}

/// The badge is the only sign a trail is live, so its label has to say
/// which of the two states it is in. A half-marked trail has no position
/// to report, and a walked one has nothing else worth the room.
#[test]
fn the_badge_names_the_trail_state_it_is_in() {
    let mut stoat = stoat_with_repo();
    let fs = Arc::new(FakeFs::new());
    fs.insert_file("/repo/src/a.rs", "fn foo() {}\nfn bar() {}\n");
    stoat.set_fs_host(fs);

    let file = build::file_id("src/a.rs");
    let (foo, bar) = (SymbolKey([1u8; 16]), SymbolKey([2u8; 16]));
    {
        let ws = stoat.active_workspace_mut();
        ws.code_graph.insert_shard(FileShard {
            content_hash: [0u8; 32],
            symbols: vec![sym(1, file, "foo", 0..11), sym(2, file, "bar", 12..23)],
            edges: vec![call_edge(foo, bar)],
        });
        ws.file_paths.insert(file, PathBuf::from("src/a.rs"));
    }
    let label = |stoat: &Stoat| {
        stoat
            .active_workspace()
            .trail
            .as_ref()
            .map(|trail| trail.badge().label)
    };

    assert_eq!(label(&stoat), None, "no trail, no badge");

    jump_to_symbol(&mut stoat, foo);
    mark_trail_start(&mut stoat);
    assert_eq!(
        label(&stoat).as_deref(),
        Some("trail armed"),
        "a start alone has no position to report",
    );

    jump_to_symbol(&mut stoat, bar);
    mark_trail_end(&mut stoat);
    assert_eq!(
        label(&stoat).as_deref(),
        Some("trail 1/2"),
        "computing the path parks the reader on its first stop",
    );

    trail_next(&mut stoat);
    assert_eq!(
        label(&stoat).as_deref(),
        Some("trail 2/2"),
        "and the label follows every step",
    );

    trail_clear(&mut stoat);
    assert_eq!(label(&stoat), None, "clearing takes the badge with it");
}

/// Marking a new start replaces a trail, so before this the only way to be
/// rid of one was to make another. A badge showing the active trail has
/// nothing to go dark for until a trail simply ends.
#[test]
fn clearing_drops_the_trail_and_says_so() {
    let mut stoat = stoat_with_repo();
    let fs = Arc::new(FakeFs::new());
    fs.insert_file("/repo/src/a.rs", "fn foo() {}\n");
    stoat.set_fs_host(fs);

    let file = build::file_id("src/a.rs");
    {
        let ws = stoat.active_workspace_mut();
        ws.code_graph.insert_shard(FileShard {
            content_hash: [0u8; 32],
            symbols: vec![sym(1, file, "foo", 0..11)],
            edges: vec![],
        });
        ws.file_paths.insert(file, PathBuf::from("src/a.rs"));
    }

    assert_eq!(
        trail_clear(&mut stoat),
        UpdateEffect::None,
        "nothing to clear reports nothing",
    );

    jump_to_symbol(&mut stoat, SymbolKey([1u8; 16]));
    mark_trail_start(&mut stoat);
    assert!(stoat.active_workspace().trail.is_some());

    assert_eq!(trail_clear(&mut stoat), UpdateEffect::Redraw);
    assert!(
        stoat.active_workspace().trail.is_none(),
        "the trail is gone rather than replaced by another",
    );
    assert_eq!(stoat.pending_message.as_deref(), Some("trail cleared"));
}

/// Two ways a trail comes to nothing, which used to look identical from
/// the outside. Both were a silent no-op.
#[test]
fn every_trail_dead_end_says_which_one_it_was() {
    let mut stoat = stoat_with_repo();
    let fs = Arc::new(FakeFs::new());
    fs.insert_file("/repo/src/a.rs", "fn foo() {}\nfn bar() {}\n");
    stoat.set_fs_host(fs);

    let file = build::file_id("src/a.rs");
    let (foo, bar) = (SymbolKey([1u8; 16]), SymbolKey([2u8; 16]));
    {
        let ws = stoat.active_workspace_mut();
        ws.code_graph.insert_shard(FileShard {
            content_hash: [0u8; 32],
            symbols: vec![sym(1, file, "foo", 0..11), sym(2, file, "bar", 12..23)],
            edges: vec![],
        });
        ws.file_paths.insert(file, PathBuf::from("src/a.rs"));
    }

    jump_to_symbol(&mut stoat, foo);
    mark_trail_end(&mut stoat);
    assert_eq!(
        stoat.pending_message.as_deref(),
        Some("no trail start marked"),
        "an end with no start says so rather than doing nothing",
    );

    mark_trail_start(&mut stoat);
    jump_to_symbol(&mut stoat, bar);
    mark_trail_end(&mut stoat);
    assert_eq!(
        stoat.pending_message.as_deref(),
        Some("no call relation; direct trail"),
        "two unrelated symbols still give a trail, named as the fallback \
         it is rather than passing for a two-stop path",
    );
}

/// The text of each row the `space l` box lists.
fn space_lsp_rows(h: &mut TestHarness) -> Vec<String> {
    h.type_keys("space l");
    h.render_composited();
    let rows = h
        .stoat
        .hints_cache
        .as_ref()
        .expect("the space l chord laid out its box")
        .rows
        .iter()
        .map(|row| row.action.clone())
        .collect();
    h.type_keys("escape");
    rows
}

#[test]
fn the_space_l_box_lists_each_trail_key_in_its_phase() {
    let mut h = TestHarness::default();
    let listed = |rows: &[String]| {
        [
            "MarkTrailStart",
            "MarkTrailEnd",
            "TrailNext",
            "TrailPrev",
            "TrailClear",
        ]
        .map(|name| {
            let desc = registry::lookup(name).expect("registered").def.short_desc();
            rows.iter().any(|row| row == desc)
        })
    };
    let scratch = listed(&space_lsp_rows(&mut h));

    mark_trail_start(&mut h.stoat);
    let armed = listed(&space_lsp_rows(&mut h));

    install_trail(&mut h.stoat, &[SymbolKey([1u8; 16]), SymbolKey([2u8; 16])]);
    assert_eq!(
        [scratch, armed, listed(&space_lsp_rows(&mut h))],
        [
            [true, false, false, false, false],
            [true, true, false, false, true],
            [true, false, true, true, true],
        ],
        "start, end, next, prev, and clear rows with no trail, an armed one, and a path",
    );
}
