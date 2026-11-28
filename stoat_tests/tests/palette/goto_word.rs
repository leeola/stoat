/// A harness over "alpha beta gamma", whose three words label as a/b/c and
/// span 0..5, 6..10 and 11..16.
fn word_buffer(root: &str) -> stoat::test_harness::TestHarness {
    use std::path::PathBuf;
    let mut h = stoat::test_harness::TestHarness::default();
    let root = PathBuf::from(root);
    h.fake_fs()
        .insert_files([(root.join("buf.rs"), b"alpha beta gamma\n".as_ref())]);
    h.stoat.active_workspace_mut().git_root = root.clone();
    stoat::action_handlers::dispatch(
        &mut h.stoat,
        &stoat_action::OpenFile {
            path: root.join("buf.rs"),
        },
    );
    h
}

/// The window spans display rows, so a line above it that soft-wraps
/// changes which buffer lines it shows. The labels land on the words the
/// window shows, not on the buffer lines whose numbers match its rows.
#[test]
fn g_w_labels_the_window_below_a_wrapped_line() {
    let mut h = stoat::test_harness::TestHarness::with_size(40, 12);
    let text = format!("{}\nab cd\nef gh\nij kl\nmn op\n", "-".repeat(30));
    let path = h.write_file("wrap.txt", &text);
    h.open_file(&path);
    {
        let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("editor");
        editor.viewport_rows = Some(2);
        editor.display_map.set_wrap_width(Some(10));
        stoat::action_handlers::movement::set_cursor_row(editor, 1);
        editor.scroll_row = 5;
    }

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::GotoWord);
    let mut ranges: Vec<(usize, usize)> = h
        .stoat
        .pending_goto_word
        .as_ref()
        .expect("labels armed")
        .values()
        .copied()
        .collect();
    ranges.sort_unstable();
    assert_eq!(
        ranges,
        [(31, 33), (34, 36), (37, 39), (40, 42)],
        "the words of the two lines the window shows"
    );
}

#[test]
fn g_w_arms_pending_labels_and_typing_jumps_cursor() {
    use std::path::PathBuf;
    let mut h = stoat::test_harness::TestHarness::default();
    let root = PathBuf::from("/goto-word-test");
    h.fake_fs()
        .insert_files([(root.join("buf.rs"), b"alpha beta gamma\n".as_ref())]);
    h.stoat.active_workspace_mut().git_root = root.clone();
    stoat::action_handlers::dispatch(
        &mut h.stoat,
        &stoat_action::OpenFile {
            path: root.join("buf.rs"),
        },
    );

    h.type_keys("g w");
    let labels = h
        .stoat
        .pending_goto_word
        .as_ref()
        .expect("labels should be armed")
        .clone();
    // Three words, all two characters or more, each labelled over its whole
    // span rather than at its start alone.
    assert_eq!(labels.len(), 3);
    assert_eq!(labels.get("a"), Some(&(0, 5)));
    assert_eq!(labels.get("b"), Some(&(6, 10)));
    assert_eq!(labels.get("c"), Some(&(11, 16)));

    h.type_keys("c");
    assert!(h.stoat.pending_goto_word.is_none());
    assert_eq!(
        stoat::test_harness::editor::selection_spans(&mut h.stoat),
        vec![(11, 16, false)],
        "the one selection covers gamma, running forward",
    );
}

/// A label ahead of the selection grows it forward, keeping the start the
/// user came from rather than collapsing onto the word.
#[test]
fn select_g_w_extends_forward_to_the_label() {
    let mut h = word_buffer("/extend-word-fwd");
    h.type_keys("v l l");
    assert_eq!(
        stoat::test_harness::editor::selection_spans(&mut h.stoat),
        vec![(0, 3, false)],
        "test setup: a forward selection over the first three characters",
    );

    h.type_keys("g w");
    h.type_keys("c");
    assert_eq!(
        stoat::test_harness::editor::selection_spans(&mut h.stoat),
        vec![(0, 16, false)],
        "the selection reaches gamma's end from where it started",
    );
}

/// A label behind the selection grows it backward, keeping the end.
#[test]
fn select_g_w_extends_backward_to_the_label() {
    let mut h = word_buffer("/extend-word-back");
    h.type_keys("1 2 l v l l");
    assert_eq!(
        stoat::test_harness::editor::selection_spans(&mut h.stoat),
        vec![(12, 15, false)],
        "test setup: a selection inside gamma",
    );

    h.type_keys("g w");
    h.type_keys("a");
    assert_eq!(
        stoat::test_harness::editor::selection_spans(&mut h.stoat),
        vec![(0, 15, true)],
        "the selection reaches back to alpha's start, keeping its own end",
    );
}

/// The jump crosses the viewport in one press, so the place it left is on
/// the jumplist and one step back returns there.
#[test]
fn g_w_pushes_the_origin_onto_the_jumplist() {
    use std::path::PathBuf;
    let mut h = stoat::test_harness::TestHarness::default();
    let root = PathBuf::from("/goto-word-jumplist");
    h.fake_fs()
        .insert_files([(root.join("buf.rs"), b"alpha beta gamma\n".as_ref())]);
    h.stoat.active_workspace_mut().git_root = root.clone();
    stoat::action_handlers::dispatch(
        &mut h.stoat,
        &stoat_action::OpenFile {
            path: root.join("buf.rs"),
        },
    );
    h.type_keys("l l");
    let origin = stoat::test_harness::editor::selection_spans(&mut h.stoat);

    h.type_keys("g w");
    h.type_keys("c");
    assert_eq!(
        stoat::test_harness::editor::selection_spans(&mut h.stoat),
        vec![(11, 16, false)],
    );

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpBackward);
    assert_eq!(
        stoat::test_harness::editor::selection_spans(&mut h.stoat),
        origin,
        "one step back returns to where the jump started",
    );
}

/// The key that drops the labels reaches nothing else, so Escape does not
/// also run what normal mode binds it to.
#[test]
fn escape_drops_the_labels_and_nothing_else() {
    use std::path::PathBuf;
    let mut h = stoat::test_harness::TestHarness::default();
    let root = PathBuf::from("/goto-word-cancel");
    h.fake_fs()
        .insert_files([(root.join("buf.rs"), b"alpha beta gamma\n".as_ref())]);
    h.stoat.active_workspace_mut().git_root = root.clone();
    stoat::action_handlers::dispatch(
        &mut h.stoat,
        &stoat_action::OpenFile {
            path: root.join("buf.rs"),
        },
    );
    h.stoat.key_hints_visible = true;

    h.type_keys("g w");
    assert!(h.stoat.pending_goto_word.is_some(), "labels armed");

    h.type_keys("escape");
    assert!(h.stoat.pending_goto_word.is_none(), "labels dropped");
    assert!(
        h.stoat.key_hints_visible,
        "normal mode binds Escape to dismissing the hints, which this press never reached"
    );
}
