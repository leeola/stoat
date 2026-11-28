use std::path::PathBuf;
use stoat::{
    action_handlers::focused_editor_mut, app::UpdateEffect, test_fixture::open_scratch_at,
    test_harness::TestHarness,
};
use stoat_action::{
    registry, GotoNextClass, GotoNextComment, GotoNextEntry, GotoNextFunction, GotoNextParameter,
    GotoNextTest, GotoNextXmlElement, GotoPrevClass, GotoPrevFunction,
};

fn seed(h: &mut TestHarness, name: &str, contents: &str) -> PathBuf {
    let path = open_scratch_at(h, &format!("/textobject-nav-test/{name}"), contents);
    h.stoat.drive_background();
    let _ = h.stoat.render();
    h.settle();
    h.stoat.drive_background();
    let _ = h.stoat.render();
    h.settle();
    path
}

fn jump(h: &mut TestHarness, offset: usize) {
    stoat::action_handlers::movement::jump_to_offset(&mut h.stoat, offset);
}

/// Text the primary selection covers, which is the object the motion
/// landed on rather than the offset it starts at.
fn selected<'s>(h: &mut TestHarness, src: &'s str) -> &'s str {
    let editor = focused_editor_mut(&mut h.stoat).expect("editor");
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    let sel = editor.selections.newest_anchor();
    let start = buf_snap.resolve_anchor(&sel.start);
    let end = buf_snap.resolve_anchor(&sel.end);
    &src[start..end]
}

/// The motion selects the whole object, not only the keyword that opens it.
#[test]
fn next_function_selects_whole_body() {
    let src = "fn alpha() {}\nfn beta() { 1 }\nfn gamma() {}\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, 0);

    stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextFunction);
    assert_eq!(selected(&mut h, src), "fn beta() { 1 }");
    stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextFunction);
    assert_eq!(selected(&mut h, src), "fn gamma() {}");
}

/// The motion records where it left, so a jump back returns to the reading
/// position rather than to the object.
#[test]
fn next_function_pushes_a_jump() {
    let src = "fn alpha() {}\nfn beta() {}\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, 3);
    let origin = h.primary_head_offset();

    stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextFunction);
    assert_ne!(h.primary_head_offset(), origin, "the motion moved");

    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpBackward);
    assert_eq!(h.primary_head_offset(), origin);
}

/// A press with nothing ahead records the origin too, as Helix's motion
/// pushes on every press in a buffer with a syntax tree.
#[test]
fn next_function_with_nothing_ahead_still_records_the_origin() {
    let src = "fn alpha() {}\nfn beta() {}\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, src.find("fn beta").expect("beta"));
    let origin = h.primary_head_offset();

    stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextFunction);
    assert_eq!(h.primary_head_offset(), origin, "nothing lies ahead");

    h.type_keys("l l");
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::JumpBackward);
    assert_eq!(h.primary_head_offset(), origin);
}

/// A buffer with no syntax tree records nothing, as Helix's motion pushes
/// only when the buffer has one.
#[test]
fn next_function_without_a_syntax_tree_records_nothing() {
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "notes.txt", "fn alpha() {}\nfn beta() {}\n");
    h.settle();
    jump(&mut h, 3);
    let before = h.jumplist_len();

    stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextFunction);
    assert_eq!(h.jumplist_len(), before);
}

/// A buffer with no syntax tree says so on the status row, as Helix's
/// motion does, and asks for the frame that paints the row.
#[test]
fn next_function_without_a_syntax_tree_reports_on_the_status_row() {
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "notes.txt", "fn alpha() {}\n");
    h.settle();

    assert_eq!(
        (
            stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextFunction),
            h.stoat.pending_message.as_deref(),
        ),
        (
            UpdateEffect::Redraw,
            Some("Syntax-tree is not available in current buffer"),
        ),
    );
}

/// In select mode the motion grows the selection out to the object rather
/// than replacing it.
#[test]
fn select_mode_next_function_extends_to_the_object() {
    let src = "fn alpha() {}\nfn beta() {}\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, 0);
    h.type_keys("v");

    stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextFunction);
    assert_eq!(
        selected(&mut h, src),
        "fn alpha() {}\nfn beta() {}",
        "the span reaches from where it started through the object",
    );
}

/// The anchor of a reversed selection is its right end, so extending
/// forward releases everything to the left of it.
#[test]
fn select_mode_next_function_extends_from_a_reversed_anchor() {
    let src = "fn alpha() {}\nfn beta() {}\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, 6);
    h.type_keys("v h h h");
    assert_eq!(h.selection_spans(), vec![(3, 7, true)], "reversed to start");

    stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextFunction);
    assert_eq!(
        h.selection_spans(),
        vec![(7, 26, false)],
        "the span starts at the anchor, not at the head it just left",
    );
}

/// Each new object kind names a capture prefix the query already knows, so
/// the menu reaches parameters, comments, tests, and entries.
#[test]
fn the_object_motions_reach_each_kind() {
    let src = "fn a() {}\n// note\n#[test]\nfn t(alpha: u8) { [77, 88]; }\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();

    for (action, expected) in [
        (&GotoNextComment as &dyn stoat_action::Action, "// note"),
        (&GotoNextParameter, "alpha: u8"),
        (&GotoNextEntry, "77"),
        (&GotoNextTest, "fn t(alpha: u8) { [77, 88]; }"),
    ] {
        jump(&mut h, 0);
        stoat::action_handlers::dispatch(&mut h.stoat, action);
        assert_eq!(selected(&mut h, src), expected);
    }
}

/// A kind no shipped query captures answers nothing, which leaves its key a
/// no-op rather than an error.
///
/// The buffer holds objects a captured kind reaches, so the motion standing
/// still says the capture is absent rather than the file is empty.
#[test]
fn an_uncaptured_object_kind_is_a_noop() {
    let src = "fn a() {}\nfn b() {}\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, 0);
    let before = h.primary_head_offset();

    stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextXmlElement);
    assert_eq!(h.primary_head_offset(), before);
}

/// The whole menu is reachable from select mode, and a motion reached that
/// way extends.
///
/// The chord sits in a bracket submode when its second key arrives, so the
/// motion asks whether the pane builds a selection rather than comparing
/// the mode against `select` by name.
#[test]
fn the_select_bracket_menu_reaches_the_object_motions() {
    let src = "fn a() {}\nfn b() {}\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, 0);

    h.type_keys("v");
    h.type_keys("] f");
    assert_eq!(h.stoat.focused_mode(), "select", "and it returns to select");
    assert_eq!(
        selected(&mut h, src),
        "fn a() {}\nfn b() {}",
        "the span grew out to the object rather than replacing the selection",
    );
}

/// A count steps that many objects in one press.
#[test]
fn count_prefix_next_function() {
    let src = "fn alpha() {}\nfn beta() {}\nfn gamma() {}\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, 0);

    h.stoat.pending_count = Some(2);
    stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextFunction);
    assert_eq!(selected(&mut h, src), "fn gamma() {}");
}

/// Stepping back from inside a function reaches the one before it, not the
/// one the cursor is already in.
///
/// The backward walk compares each object's end against the cursor. The
/// enclosing function's end is past the cursor, so it is skipped where a
/// comparison on its start matches it.
#[test]
fn prev_function_from_inside_body() {
    let src = "fn alpha() {}\nfn beta() { 1 }\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, src.find("1").expect("body"));

    stoat::action_handlers::dispatch(&mut h.stoat, &GotoPrevFunction);
    assert_eq!(selected(&mut h, src), "fn alpha() {}");
}

/// A counted step resumes past the object it reached, so the second step
/// leaves the first object rather than descending into it.
///
/// Everything nested inside the first function starts after the first
/// function's own start, so resuming there leaves the inner one still
/// ahead and the second step lands on it.
#[test]
fn count_prefix_next_function_steps_over_a_nested_one() {
    let src = "fn head() { 1 }\nfn outer() { fn inner() {} }\nfn tail() {}\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, src.find('1').expect("body"));

    h.stoat.pending_count = Some(2);
    stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextFunction);
    assert_eq!(selected(&mut h, src), "fn tail() {}");
}

/// A count reaching past the last object walks as far as it goes and stops
/// there, rather than abandoning the whole motion.
///
/// A user pressing a large count means "as far as this goes", and giving
/// up on the step that runs out throws away the ground already covered.
#[test]
fn count_prefix_past_the_last_function_keeps_the_last_reached() {
    let src = "fn alpha() {}\nfn beta() {}\nfn gamma() {}\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, 0);

    h.stoat.pending_count = Some(5);
    stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextFunction);
    assert_eq!(selected(&mut h, src), "fn gamma() {}");
}

/// A backward step lands on the object whose end is nearest, which for a
/// nested pair is the one written around the other.
///
/// Both functions above the cursor end before it, so both are candidates.
/// The outer one starts first and ends last, so picking by start reaches
/// the inner function and steps over the very object containing it.
#[test]
fn prev_function_takes_the_outer_of_a_nested_pair() {
    let src = "fn outer() { fn inner() {} }\nfn after() { 1 }\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, src.find('1').expect("body"));

    stoat::action_handlers::dispatch(&mut h.stoat, &GotoPrevFunction);
    assert_eq!(selected(&mut h, src), "fn outer() { fn inner() {} }");
}

/// A forward step lands on the nearest start ahead, so a nested pair is
/// entered at the outer function rather than the one written inside it.
///
/// The backward step reads the far bound and the forward one the near
/// bound, and only the backward rule changes which of a nested pair wins.
/// This holds the forward answer steady across that.
#[test]
fn next_function_takes_the_nearest_start() {
    let src = "fn before() { 1 }\nfn outer() { fn inner() {} }\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, src.find('1').expect("body"));

    stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextFunction);
    assert_eq!(selected(&mut h, src), "fn outer() { fn inner() {} }");
}

/// Every cursor walks from where it stands, so three cursors reach three
/// different objects. The index behind the walk is shared between them, and
/// a shared index that answered from one cursor's position would land all
/// three on the same object.
#[test]
fn each_cursor_steps_to_its_own_function() {
    let src = "fn one() { zz }\nfn two() {}\nfn three() { zz }\nfn four() {}\nfn five() { zz }\nfn six() {}\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();

    // One cursor in every marked body, which is one in every other
    // function.
    h.type_keys("%");
    h.type_keys("s");
    h.type_text("zz");
    h.type_keys("Enter");
    assert_eq!(h.selection_spans().len(), 3, "one cursor per marked body");

    stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextFunction);

    let landed: Vec<&str> = h
        .selection_spans()
        .into_iter()
        .map(|(start, end, _)| &src[start..end])
        .collect();
    assert_eq!(
        landed,
        ["fn two() {}", "fn four() {}", "fn six() {}"],
        "each cursor took the function after its own",
    );
}

/// A counted press over several cursors steps each cursor its own count of
/// functions, although one window answers them all.
#[test]
fn each_cursor_steps_its_own_count_of_functions() {
    let src = "fn one() { zz }\nfn two() {}\nfn three() { zz }\nfn four() {}\nfn five() {}\nfn six() {}\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();

    h.type_keys("%");
    h.type_keys("s");
    h.type_text("zz");
    h.type_keys("Enter");
    assert_eq!(h.selection_spans().len(), 2, "one cursor per marked body");

    h.stoat.pending_count = Some(2);
    stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextFunction);

    let landed: Vec<&str> = h
        .selection_spans()
        .into_iter()
        .map(|(start, end, _)| &src[start..end])
        .collect();
    assert_eq!(
        landed,
        ["fn three() { zz }", "fn five() {}"],
        "each cursor took the second function after its own",
    );
}

/// Alt-. after a function jump repeats the jump, since the motion records
/// itself the way a find does.
#[test]
fn repeat_last_motion_replays_a_function_jump() {
    let src = "fn alpha() {}\nfn beta() {}\nfn gamma() {}\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, 0);

    stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextFunction);
    stoat::action_handlers::dispatch(&mut h.stoat, &stoat_action::RepeatLastMotion);
    assert_eq!(selected(&mut h, src), "fn gamma() {}");
}

/// An object running to the end of the buffer offers nothing to step to,
/// the way `mi f` already refuses to select one.
///
/// A file with no trailing newline ends inside its last function, so that
/// function has no closing boundary to land on.
#[test]
fn next_function_refuses_an_object_at_the_buffer_end() {
    let src = "fn a() {}\nfn b() {}";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, 0);

    let before = h.primary_head_offset();
    stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextFunction);
    assert_eq!(
        h.primary_head_offset(),
        before,
        "the last function is refused"
    );
}

/// A refused object is not replaced by the next candidate, so a nested one
/// ending before the buffer does not stand in for the outer one.
///
/// The refusal comes after the winner is chosen. Dropping the reaching
/// objects from the candidates first leaves the inner function as the
/// nearest start ahead, and the step then lands inside the very object the
/// rule refuses.
#[test]
fn a_refused_object_does_not_fall_back_to_a_nested_one() {
    let src = "fn a() {}\nfn outer() { fn inner() {} }";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, 0);

    let before = h.primary_head_offset();
    stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextFunction);
    assert_eq!(
        h.primary_head_offset(),
        before,
        "the inner function does not replace the refused outer one",
    );
}

#[test]
fn next_function_no_op_after_last() {
    let src = "fn only() {}\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    let after_last = src.len() - 1;
    jump(&mut h, after_last);
    let before = h.primary_head_offset();
    stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextFunction);
    assert_eq!(h.primary_head_offset(), before);
}

#[test]
fn prev_function_jumps_backward() {
    let src = "fn alpha() {}\nfn beta() {}\nfn gamma() {}\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, src.len());
    stoat::action_handlers::dispatch(&mut h.stoat, &GotoPrevFunction);
    let last = h.primary_head_offset();
    assert_eq!(&src[last..last + 9], "fn gamma(");
    stoat::action_handlers::dispatch(&mut h.stoat, &GotoPrevFunction);
    let mid = h.primary_head_offset();
    assert_eq!(&src[mid..mid + 8], "fn beta(");
}

#[test]
fn prev_function_no_op_before_first() {
    let src = "fn only() {}\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, 0);
    let before = h.primary_head_offset();
    stoat::action_handlers::dispatch(&mut h.stoat, &GotoPrevFunction);
    assert_eq!(h.primary_head_offset(), before);
}

#[test]
fn next_class_finds_struct_enum_trait_impl() {
    let src = "struct Foo {}\nenum Bar { A }\ntrait Baz {}\nimpl Foo {}\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, 0);
    stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextClass);
    assert_eq!(selected(&mut h, src), "enum Bar { A }");
    stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextClass);
    assert_eq!(selected(&mut h, src), "trait Baz {}");
    stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextClass);
    assert_eq!(selected(&mut h, src), "impl Foo {}");
}

#[test]
fn prev_class_jumps_backward_through_definitions() {
    let src = "struct Foo {}\nenum Bar { A }\nimpl Foo {}\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, src.len());
    stoat::action_handlers::dispatch(&mut h.stoat, &GotoPrevClass);
    let last = h.primary_head_offset();
    assert!(src[last..].starts_with("impl Foo"), "{}", &src[last..]);
    stoat::action_handlers::dispatch(&mut h.stoat, &GotoPrevClass);
    let mid = h.primary_head_offset();
    assert!(src[mid..].starts_with("enum Bar"), "{}", &src[mid..]);
}

#[test]
fn json_buffer_with_no_textobjects_query_is_noop() {
    let src = "{\"a\": 1, \"b\": 2}\n";
    let mut h = TestHarness::with_size(40, 10);
    seed(&mut h, "data.json", src);
    h.settle();
    jump(&mut h, 0);
    let before = h.primary_head_offset();
    stoat::action_handlers::dispatch(&mut h.stoat, &GotoNextFunction);
    assert_eq!(h.primary_head_offset(), before);
    stoat::action_handlers::dispatch(&mut h.stoat, &GotoPrevClass);
    assert_eq!(h.primary_head_offset(), before);
}

#[test]
fn next_function_via_bracket_chord() {
    let src = "fn alpha() {}\nfn beta() {}\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, 0);
    h.type_keys("] f");
    assert_eq!(selected(&mut h, src), "fn beta() {}");
    assert_eq!(h.stoat.focused_mode(), "normal");
}

#[test]
fn prev_class_via_bracket_chord() {
    let src = "struct Foo {}\nstruct Bar {}\n";
    let mut h = TestHarness::with_size(60, 20);
    seed(&mut h, "main.rs", src);
    h.settle();
    jump(&mut h, src.len());
    h.type_keys("[ t");
    let off = h.primary_head_offset();
    assert!(src[off..].starts_with("struct Bar"), "{}", &src[off..]);
    assert_eq!(h.stoat.focused_mode(), "normal");
}

/// The text of each row the `]` box lists.
fn bracket_rows(h: &mut TestHarness) -> Vec<String> {
    h.type_keys("]");
    h.render_composited();
    let rows = h
        .stoat
        .hints_cache
        .as_ref()
        .expect("the ] chord laid out its box")
        .rows
        .iter()
        .map(|row| row.action.clone())
        .collect();
    h.type_keys("escape");
    rows
}

/// The object hops walk the syntax tree, so the `]` box lists them only
/// once a grammar parses the buffer. The newline and paragraph rows need no
/// grammar.
#[test]
fn the_bracket_box_lists_the_object_hops_only_with_a_grammar() {
    let mut h = TestHarness::with_size(150, 50);
    let listed = |rows: &[String]| {
        ["AddNewlineBelow", "GotoNextParagraph", "GotoNextFunction"].map(|name| {
            let desc = registry::lookup(name).expect("registered").def.short_desc();
            rows.iter().any(|row| row == desc)
        })
    };
    let scratch = listed(&bracket_rows(&mut h));

    seed(&mut h, "main.rs", "fn a() {}\n");
    assert_eq!(
        [scratch, listed(&bracket_rows(&mut h))],
        [[true, true, false], [true, true, true]],
        "a scratch buffer, then a rust file",
    );
}

/// The object-hop keys each bracket mode binds in the live state.
fn object_hop_keys(h: &TestHarness) -> [String; 4] {
    [
        "bracket_next",
        "bracket_prev",
        "select_bracket_next",
        "select_bracket_prev",
    ]
    .map(|mode| {
        h.stoat
            .active_keys_for_mode(mode)
            .into_iter()
            .map(|(key, _)| key.display_label())
            .filter(|label| ["f", "t", "a", "c", "T", "e", "x"].contains(&label.as_str()))
            .collect::<Vec<_>>()
            .join(" ")
    })
}

/// The select flavors gate their hops the same way the normal ones do.
#[test]
fn every_bracket_mode_binds_the_object_hops_only_with_a_grammar() {
    let mut h = TestHarness::with_size(60, 20);
    let scratch = object_hop_keys(&h);

    seed(&mut h, "main.rs", "fn a() {}\n");
    assert_eq!(
        [scratch, object_hop_keys(&h)],
        [[""; 4], ["f t a c T e x"; 4]],
        "a scratch buffer, then a rust file",
    );
}
