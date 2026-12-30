use crossterm::event::{Event, MouseButton, MouseEventKind};
use std::{ops::Range, path::PathBuf, sync::Arc};
use stoat::{
    EventLoop,
    action_handlers::{
        dispatch, movement,
        view::{PageDir, ViewAlign, WindowAlign, align_view, goto_window, page_motion},
    },
    app::{Stoat, UpdateEffect, focused_editor_mut},
    diff_map::{DiffHunk, DiffHunkStatus, DiffMap},
    display_map::{DisplayPoint, GutterNumbering},
    editor_state::{EditorState, PendingLanding, ScrollGlide},
    editor_view::{
        center_jump_on_cursor, center_jump_on_span, clamp_cursor_to_view, cursor_display_row,
        ensure_cursor_in_view, follow_jump, follow_shorter_text, frame_jump_on_block, land_jump,
        land_jump_on_row, max_scroll_offset, max_scroll_row, scroll_editor, wheel_scroll,
        wheel_scroll_by,
    },
    host::FsHost,
    multi_buffer::ShownRange,
    pane::{Axis, View},
    render::editor::resolve_chrome,
    test_fixture::mouse_event,
    test_harness::{
        TestHarness, editor,
        editor::{focused_cursor_point, focused_head_row, place_cursor},
        stoat,
    },
    workspace::diff::DIFF_SETTLE,
};
use stoat_action::{Action, AddSelectionBelow, HalfPageDown, PageDown, PageUp, SplitRight};
use stoat_config::LineNumbers;
use stoat_text::{Bias, Point, SelectionGoal, cursor_offset};

#[test]
fn ensure_cursor_in_view_follows_cursor_and_noops_when_visible() {
    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..100).map(|i| format!("line {i:02}\n")).collect();
    let path = h.write_file("long.rs", &body);
    h.open_file(&path);

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = Some(10);

    movement::set_cursor_row(editor, 50);
    editor.scroll_row = 0;
    assert!(
        ensure_cursor_in_view(editor, 0),
        "a below-viewport cursor scrolls the view",
    );
    assert_eq!(
        editor.scroll_row, 41,
        "a below-viewport cursor pulls the view down to it",
    );

    movement::set_cursor_row(editor, 45);
    editor.scroll_row = 41;
    assert!(
        !ensure_cursor_in_view(editor, 0),
        "an already-visible cursor does not scroll",
    );
    assert_eq!(
        editor.scroll_row, 41,
        "an already-visible cursor leaves the view put",
    );

    movement::set_cursor_row(editor, 8);
    editor.scroll_row = 41;
    assert!(
        ensure_cursor_in_view(editor, 0),
        "an above-viewport cursor scrolls the view",
    );
    assert_eq!(
        editor.scroll_row, 8,
        "an above-viewport cursor pulls the view up to it",
    );
}

#[test]
fn ensure_cursor_in_view_holds_scrolloff_margin() {
    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..100).map(|i| format!("line {i:02}\n")).collect();
    let path = h.write_file("long.rs", &body);
    h.open_file(&path);

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = Some(10);

    // A downward jump past the viewport keeps 3 rows below the cursor, so
    // the cursor lands on row 6 of the 10-row view (scroll_row = 50 - 6).
    movement::set_cursor_row(editor, 50);
    editor.scroll_row = 0;
    assert!(ensure_cursor_in_view(editor, 3));
    assert_eq!(
        editor.scroll_row, 44,
        "downward jump keeps a 3-row margin below the cursor",
    );

    // An upward jump keeps 3 rows above the cursor (scroll_row = 8 - 3).
    movement::set_cursor_row(editor, 8);
    editor.scroll_row = 44;
    assert!(ensure_cursor_in_view(editor, 3));
    assert_eq!(
        editor.scroll_row, 5,
        "upward jump keeps a 3-row margin above the cursor",
    );
}

#[test]
fn follow_jump_glides_a_far_move_from_the_pre_jump_row() {
    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..100).map(|i| format!("line {i:02}\n")).collect();
    let path = h.write_file("long.rs", &body);
    h.open_file(&path);

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = Some(10);

    movement::set_cursor_row(editor, 50);
    editor.scroll_row = 0;
    editor.scroll_offset = 0.0;
    editor.scroll_glide = ScrollGlide::None;

    assert!(follow_jump(editor, 3), "a far jump scrolls the view");
    assert_eq!(editor.scroll_row, 44, "the view follows the cursor");
    assert_eq!(
        editor.scroll_offset, 0.0,
        "the glide starts from the pre-jump row so the cursor rides the content"
    );
    assert_eq!(
        editor.scroll_glide,
        ScrollGlide::Page,
        "a far jump arms the glide that ships the cursor anchor"
    );
}

#[test]
fn page_motion_glides_from_the_declared_rest() {
    let mut h = harness_with_long_buffer();
    let mut glide_start = |row: u32, frac: f32, offset: f32| {
        {
            let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
            editor.viewport_rows = Some(10);
            editor.scroll_row = row;
            editor.scroll_frac = frac;
            editor.scroll_offset = offset;
            editor.scroll_glide = ScrollGlide::None;
        }
        dispatch(&mut h.stoat, &PageDown);
        focused_editor_mut(&mut h.stoat)
            .expect("focused editor")
            .scroll_offset
    };
    assert_eq!(
        (glide_start(0, 0.0, 0.4), glide_start(10, 0.4, 10.4)),
        (0.0, 10.4),
        "a stale sub-row reseeds to the row, and a wheel rest glides from its fraction"
    );
}

/// A far jump from a wheel rest glides from the rest, fraction included,
/// so its first frame does not jump back to the row.
#[test]
fn far_jumps_glide_from_a_wheel_rest_fraction() {
    let jumps: [fn(&mut EditorState) -> bool; 4] = [
        |editor| follow_jump(editor, 3),
        |editor| land_jump(editor, 3),
        |editor| frame_jump_on_block(editor, 900..954, 3, true),
        |editor| center_jump_on_cursor(editor, true, 2),
    ];
    let starts = jumps.map(|jump| {
        let mut h = framing_harness();
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.scroll_row = 0;
        editor.scroll_frac = 0.4;
        editor.scroll_offset = 0.4;
        editor.scroll_glide = ScrollGlide::None;
        let moved = jump(editor);
        (
            moved,
            editor.scroll_frac,
            editor.scroll_offset,
            editor.scroll_glide,
        )
    });
    assert_eq!(
        starts,
        [(true, 0.0, 0.4, ScrollGlide::Page); 4],
        "every far jump lands on the row grid and glides from the wheel rest",
    );
}

/// A jump lands in the middle rather than at the edge the walk arrived
/// from, and the bias keeps rows of where the reader came from on screen.
#[test]
fn center_jump_lands_the_cursor_at_center_plus_the_bias() {
    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..100).map(|i| format!("line {i:02}\n")).collect();
    let path = h.write_file("long.rs", &body);
    h.open_file(&path);

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    // Viewport 10, so the center row is 5 and a bias of 2 lands 7 or 3.
    editor.viewport_rows = Some(10);

    movement::set_cursor_row(editor, 50);
    editor.scroll_row = 0;
    editor.scroll_offset = 0.0;
    editor.scroll_glide = ScrollGlide::None;

    assert!(center_jump_on_cursor(editor, true, 2), "a far jump scrolls");
    assert_eq!(
        editor.scroll_row, 43,
        "a downward landing sits two rows past center, so what stays on \
         screen above it is where the reader came from",
    );
    assert_eq!(
        (editor.scroll_offset, editor.scroll_glide),
        (0.0, ScrollGlide::Page),
        "and the glide starts from the pre-jump row, as every jump follow does",
    );

    movement::set_cursor_row(editor, 8);
    editor.scroll_row = 43;
    assert!(
        center_jump_on_cursor(editor, false, 2),
        "the reversal scrolls too"
    );
    assert_eq!(
        editor.scroll_row, 5,
        "an upward landing sits two rows short of center",
    );
}

/// A change jump lands on a chunk, so the chunk's midpoint takes the
/// target rather than its first row. The one-sided band and the bias read
/// that midpoint, exactly as the cursor version reads the cursor row.
#[test]
fn center_jump_on_span_puts_the_span_midpoint_at_the_target() {
    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..100).map(|i| format!("line {i:02}\n")).collect();
    let path = h.write_file("long.rs", &body);
    h.open_file(&path);

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    // Viewport 10, so the center row is 5 and a six-row span at 50..56 has
    // midpoint 53.
    editor.viewport_rows = Some(10);
    editor.scroll_row = 0;
    editor.scroll_offset = 0.0;
    editor.scroll_glide = ScrollGlide::None;

    assert!(
        center_jump_on_span(editor, 50..56, true, 0),
        "a far jump scrolls"
    );
    assert_eq!(
        (editor.scroll_row, editor.scroll_offset, editor.scroll_glide),
        (48, 0.0, ScrollGlide::Page),
        "the whole span sits centered, two viewport rows above it and two \
         below, and the glide starts from the pre-jump row",
    );

    assert!(
        !center_jump_on_span(editor, 50..56, true, 0),
        "the same span, wholly on screen and not past the target, holds \
         the view rather than pulling it back",
    );

    editor.scroll_row = 0;
    assert!(
        center_jump_on_span(editor, 50..56, true, 2),
        "the biased jump scrolls too"
    );
    assert_eq!(
        editor.scroll_row, 46,
        "a downward landing sits two rows past center, so what stays on \
         screen above the chunk is where the reader came from",
    );
}

/// A chunk near the document end pins the view to the bottom rather than
/// scrolling blank space in behind it.
#[test]
fn center_jump_on_span_clamps_at_the_document_end() {
    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..100).map(|i| format!("line {i:02}\n")).collect();
    let path = h.write_file("long.rs", &body);
    h.open_file(&path);

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = Some(10);
    editor.scroll_row = 0;

    // A 101-row document in a viewport of 10 bottoms out at row 91, and
    // the midpoint of 97 against a target of 5 asks for 92.
    center_jump_on_span(editor, 95..99, true, 0);
    assert_eq!(
        editor.scroll_row, 91,
        "the span's own arithmetic is clamped to the bottom-most scroll",
    );
}

/// A cross-file hop opens its target at the top, so a backward landing
/// sits below every visible row. The band is one-sided only for a landing
/// the reader can already see.
#[test]
fn center_jump_centers_an_off_screen_landing_either_way() {
    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..100).map(|i| format!("line {i:02}\n")).collect();
    let path = h.write_file("long.rs", &body);
    h.open_file(&path);

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = Some(10);

    movement::set_cursor_row(editor, 50);
    editor.scroll_row = 0;

    assert!(
        center_jump_on_cursor(editor, false, 2),
        "a backward hop onto a row past the last visible one still scrolls",
    );
    assert_eq!(
        editor.scroll_row, 47,
        "and it lands two rows short of center, the way a backward jump does",
    );
}

/// A hop the reader can already see stays put, so the view does not pull
/// itself out from under them for a row or two.
#[test]
fn center_jump_leaves_a_landing_short_of_the_band() {
    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..100).map(|i| format!("line {i:02}\n")).collect();
    let path = h.write_file("long.rs", &body);
    h.open_file(&path);

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = Some(10);

    movement::set_cursor_row(editor, 3);
    editor.scroll_row = 0;

    assert!(
        !center_jump_on_cursor(editor, true, 2),
        "a landing above the band leaves the view alone",
    );
    assert_eq!(editor.scroll_row, 0, "and the view stays where it was");
}

/// The last rows of a file cannot be centered without scrolling blank
/// space into view, so the landing pins to the bottom instead.
#[test]
fn center_jump_clamps_at_the_document_end() {
    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..100).map(|i| format!("line {i:02}\n")).collect();
    let path = h.write_file("long.rs", &body);
    h.open_file(&path);

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = Some(10);

    movement::set_cursor_row(editor, 99);
    editor.scroll_row = 0;
    let max = max_scroll_row(editor.display_map.snapshot().line_count(), 10);

    assert!(center_jump_on_cursor(editor, true, 2));
    assert_eq!(
        editor.scroll_row, max,
        "the view stops at the last full screen",
    );
    assert!(
        max < 99 - 7,
        "which is short of the row centering alone would ask for",
    );
}

/// A bias past half the viewport would put the landing off screen, so it
/// caps at the half.
#[test]
fn center_jump_caps_the_bias_at_half_the_viewport() {
    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..100).map(|i| format!("line {i:02}\n")).collect();
    let path = h.write_file("long.rs", &body);
    h.open_file(&path);

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = Some(10);

    movement::set_cursor_row(editor, 50);
    editor.scroll_row = 0;

    assert!(center_jump_on_cursor(editor, true, 99));
    assert_eq!(
        editor.scroll_row, 41,
        "the bias caps at four, so the landing sits on the last row of the \
         ten the viewport holds",
    );
}

#[test]
fn a_block_on_screen_leaves_the_view_alone() {
    let mut h = framing_harness();
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.scroll_row = 90;
    assert_eq!(
        (
            frame_jump_on_block(editor, 900..954, 3, true),
            editor.scroll_row
        ),
        (false, 90),
    );
}

#[test]
fn a_framed_jump_glides_only_inside_one_buffer() {
    let mut h = framing_harness();
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    let mut frame = |glide| {
        editor.scroll_row = 0;
        editor.scroll_offset = 0.0;
        editor.scroll_glide = ScrollGlide::None;
        frame_jump_on_block(editor, 900..954, 3, glide);
        (editor.scroll_row, editor.scroll_offset, editor.scroll_glide)
    };
    assert_eq!(
        [frame(true), frame(false)],
        [(93, 0.0, ScrollGlide::Page), (93, 0.0, ScrollGlide::None)],
        "the block centers either way, and only a jump inside one buffer \
         glides there",
    );
}

/// A 200-line buffer of nine-byte lines in a viewport of 20, with the
/// cursor on row 102. Rows 100 through 105 span bytes `900..954`.
fn framing_harness() -> TestHarness {
    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..200).map(|i| format!("line {i:03}\n")).collect();
    let path = h.write_file("long.rs", &body);
    h.open_file(&path);

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = Some(20);
    movement::set_cursor_row(editor, 102);
    h
}

#[test]
fn follow_jump_snaps_a_single_row_move() {
    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..100).map(|i| format!("line {i:02}\n")).collect();
    let path = h.write_file("long.rs", &body);
    h.open_file(&path);

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = Some(10);

    // One row past the bottom margin, the follow every plain j at the edge does.
    movement::set_cursor_row(editor, 7);
    editor.scroll_row = 0;
    editor.scroll_offset = 0.0;
    editor.scroll_glide = ScrollGlide::None;

    assert!(follow_jump(editor, 3), "the margin follow still scrolls");
    assert_eq!(editor.scroll_row, 1, "the view moves exactly one row");
    assert_eq!(
        editor.scroll_glide,
        ScrollGlide::None,
        "a one-row follow stays a snap, keeping plain motion immediate"
    );
}

#[test]
fn follow_jump_leaves_a_visible_cursor_alone() {
    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..100).map(|i| format!("line {i:02}\n")).collect();
    let path = h.write_file("long.rs", &body);
    h.open_file(&path);

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = Some(10);

    movement::set_cursor_row(editor, 45);
    editor.scroll_row = 41;
    editor.scroll_glide = ScrollGlide::None;

    assert!(!follow_jump(editor, 0), "an in-view cursor does not scroll");
    assert_eq!(
        editor.scroll_glide,
        ScrollGlide::None,
        "no view move arms no glide"
    );
}

#[test]
fn land_jump_centers_a_cursor_past_the_band() {
    let mut h = jump_fixture(50, 0);
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    let moved = land_jump(editor, 3);
    assert_eq!(
        (
            moved,
            editor.scroll_row,
            editor.scroll_offset,
            editor.scroll_glide
        ),
        (true, 46, 0.0, ScrollGlide::Page),
        "the cursor lands on the middle row, gliding from the pre-jump row",
    );
}

#[test]
fn land_jump_leaves_a_cursor_inside_the_band() {
    let mut h = jump_fixture(45, 39);
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    let moved = land_jump(editor, 3);
    assert_eq!(
        (moved, editor.scroll_row, editor.scroll_glide),
        (false, 39, ScrollGlide::None),
        "a cursor six rows down a ten-row view sits inside the band, off the center row",
    );
}

#[test]
fn land_jump_floats_the_last_rows_by_the_padding() {
    let mut h = jump_fixture(100, 0);
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    let max_scroll = max_scroll_row(editor.display_map.snapshot().line_count(), 10);
    land_jump(editor, 3);
    assert_eq!(editor.scroll_row, max_scroll + 3);
}

#[test]
fn land_jump_pins_the_top() {
    let mut h = jump_fixture(2, 50);
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    land_jump(editor, 3);
    assert_eq!(editor.scroll_row, 0);
}

/// A jump puts the cursor's row on the named screen row, though the cursor
/// already shows on another row, and a row past the view's last row lands on
/// the last row. A move over one row glides from the rest before the jump,
/// and a one-row move snaps.
#[test]
fn land_jump_on_row_puts_the_cursor_on_its_row() {
    assert_eq!(
        [
            landed_on_row(50, 0, 2),
            landed_on_row(45, 39, 2),
            landed_on_row(50, 0, 40),
            landed_on_row(45, 39, 5),
        ],
        [
            (true, 48, 0.0, ScrollGlide::Page),
            (true, 43, 39.0, ScrollGlide::Page),
            (true, 41, 0.0, ScrollGlide::Page),
            (true, 40, 39.0, ScrollGlide::None),
        ],
    );
}

/// From a view resting half a row past row 39, a landing on the row the cursor
/// already shows on keeps the view and its wheel fraction. A landing that
/// moves rests on the row grid and glides from the fractional rest.
#[test]
fn land_jump_on_row_drops_a_wheel_fraction_only_when_it_moves() {
    let land_from_rest = |screen_row| {
        let mut h = jump_fixture(45, 39);
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.scroll_frac = 0.5;
        let moved = land_jump_on_row(editor, screen_row, 3);
        (
            moved,
            editor.scroll_row,
            editor.scroll_frac,
            editor.scroll_offset,
            editor.scroll_glide,
        )
    };

    assert_eq!(
        [land_from_rest(6), land_from_rest(2)],
        [
            (false, 39, 0.5, 39.0, ScrollGlide::None),
            (true, 43, 0.0, 39.5, ScrollGlide::Page),
        ],
    );
}

/// Near the file's end a row landing scrolls past the last full view, as far
/// as a centered landing goes and no further.
#[test]
fn land_jump_on_row_floats_the_last_rows_by_the_padding() {
    let max_scroll = {
        let mut h = jump_fixture(99, 0);
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        max_scroll_row(editor.display_map.snapshot().line_count(), 10)
    };
    assert_eq!(
        (
            max_scroll,
            landed_on_row(99, 0, 6).1,
            landed_on_row(99, 0, 0).1
        ),
        (91, 93, 94),
        "row 6 lands past the last full view, and row 0 stops the padding past it",
    );
}

/// The view paints once before the center is set, so a paint that
/// replays its cached pane leaves the view where it was.
#[test]
fn a_pending_landing_centers_at_the_paint() {
    let mut h = jump_fixture(50, 0);
    h.snapshot();
    focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .pending_landing = Some(PendingLanding::Center { scrolloff: 3 });
    h.snapshot();

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    let viewport = editor.viewport_rows.expect("a painted view");
    assert_eq!(
        (
            editor.scroll_row,
            editor.scroll_glide,
            editor.pending_landing
        ),
        (50 - (viewport - 1) / 2, ScrollGlide::None, None),
    );
}

/// A row landing set before the paint puts the cursor's row on its screen
/// row at the paint, as a swap.
#[test]
fn a_pending_landing_puts_the_cursor_on_its_row_at_the_paint() {
    let mut h = jump_fixture(50, 0);
    h.snapshot();
    focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .pending_landing = Some(PendingLanding::Row {
        screen_row: 2,
        scrolloff: 3,
    });
    h.snapshot();

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    assert_eq!(
        (
            editor.scroll_row,
            editor.scroll_glide,
            editor.pending_landing
        ),
        (50 - 2, ScrollGlide::None, None),
    );
}

/// A long file paints a new width with its old wrapping while the rewrap
/// runs on the pool, and the center lands again once the rows rewrap.
#[test]
fn a_pending_landing_waits_for_the_rewrap() {
    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..150)
        .map(|i| format!("line {i:03} {}\n", "word ".repeat(12)))
        .collect();
    let path = h.write_file("wrapped.rs", &body);
    h.open_file(&path);
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    movement::set_cursor_row(editor, 120);
    editor.pending_landing = Some(PendingLanding::Center { scrolloff: 3 });

    h.stoat.update(Event::Resize(30, 12));
    h.stoat.render();
    let rewrapping = focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .display_map
        .rewrap_pending();
    h.run_until_parked();
    h.stoat.render();

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    let viewport = editor.viewport_rows.expect("a painted view");
    let cursor_row = cursor_display_row(editor);
    assert_eq!(
        (rewrapping, editor.scroll_row, editor.pending_landing),
        (true, cursor_row - (viewport - 1) / 2, None),
    );
}

/// An edit ahead of the paint moves the landing along with the text. The follow
/// of a key leaves the landing to the paint.
#[test]
fn a_block_in_an_unpainted_editor_lands_with_its_text_at_the_paint() {
    let landed_after = |range: Range<usize>, text: String| {
        let mut h = unpainted_framing_harness();
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        let ahead_of_the_paint = (
            frame_jump_on_block(editor, 900..954, 3, true),
            follow_jump(editor, 3),
            editor.scroll_row,
        );
        h.edit_focused(range, &text);

        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        (
            ahead_of_the_paint,
            (editor.viewport_rows, editor.scroll_row),
            (editor.scroll_glide, editor.pending_landing),
        )
    };

    let landed_at = |row| {
        (
            (false, false, 0),
            (Some(11), row),
            (ScrollGlide::None, None),
        )
    };
    assert_eq!(
        [
            landed_after(0..0, "inserted\n".repeat(3)),
            landed_after(900..954, "rewritten\n".repeat(4)),
        ],
        [landed_at(101), landed_at(97)],
        "the block three rows further down, and the four rows that take its place",
    );
}

/// The first follow asks for the paint that lands the view, and the next one
/// leaves the landing to that paint.
#[test]
fn a_follow_in_an_unpainted_editor_lands_at_the_paint() {
    let mut h = unpainted_framing_harness();
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    movement::set_cursor_row(editor, 100);
    editor.scroll_row = 0;
    let followed = [follow_jump(editor, 3), follow_jump(editor, 3)];
    let ahead_of_the_paint = editor.scroll_row;
    h.snapshot();

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    assert_eq!(
        (
            followed,
            ahead_of_the_paint,
            (editor.viewport_rows, editor.scroll_row),
            (editor.scroll_glide, editor.pending_landing),
        ),
        ([true, false], 0, (Some(11), 95), (ScrollGlide::None, None)),
    );
}

/// Keys typed ahead of a paint can split a pane whose jump waits for that
/// paint.
#[test]
fn a_split_ahead_of_the_paint_lands_the_jump_in_both_panes() {
    let mut h = unpainted_framing_harness();
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    frame_jump_on_block(editor, 900..954, 3, false);

    dispatch(&mut h.stoat, &SplitRight);
    h.snapshot();

    assert_eq!(h.editor_scroll_rows(), [98, 98]);
}

/// [`framing_harness`] with an editor that no paint has measured, as a jump
/// into another file opens one.
fn unpainted_framing_harness() -> TestHarness {
    let mut h = framing_harness();
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = None;
    editor.scroll_row = 0;
    h
}

/// A 100-line file in a 10-row view, with the cursor on `cursor_row`, the
/// view at `scroll_row`, and the file's first wrap off the pool.
fn jump_fixture(cursor_row: u32, scroll_row: u32) -> TestHarness {
    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..100).map(|i| format!("line {i:02}\n")).collect();
    let path = h.write_file("long.rs", &body);
    h.open_file(&path);
    h.settle();

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = Some(10);
    movement::set_cursor_row(editor, cursor_row);
    editor.scroll_row = scroll_row;
    editor.scroll_offset = scroll_row as f32;
    editor.scroll_glide = ScrollGlide::None;
    h
}

/// Land a jump on `screen_row` in a [`jump_fixture`] of `cursor_row` and
/// `scroll_row`, and answer whether the view moved, with its scroll, its
/// offset, and its glide.
fn landed_on_row(
    cursor_row: u32,
    scroll_row: u32,
    screen_row: u32,
) -> (bool, u32, f32, ScrollGlide) {
    let mut h = jump_fixture(cursor_row, scroll_row);
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    let moved = land_jump_on_row(editor, screen_row, 3);
    (
        moved,
        editor.scroll_row,
        editor.scroll_offset,
        editor.scroll_glide,
    )
}

/// A plain editor has no block rows, so the display-row bound equals the
/// old buffer-row bound exactly and non-review scrolling is unchanged.
#[test]
fn max_scroll_offset_matches_buffer_rows_without_blocks() {
    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..30).map(|i| format!("line {i:02}\n")).collect();
    let path = h.write_file("plain.rs", &body);
    h.open_file(&path);

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = Some(10);

    let expected = {
        let snapshot = editor.display_map.snapshot();
        let buffer_snapshot = snapshot.buffer_snapshot();
        buffer_snapshot.rope().max_point().row.saturating_sub(9)
    };
    assert_eq!(
        max_scroll_offset(editor) as u32,
        expected,
        "no blocks means the display bound equals the buffer-row bound",
    );
}

/// Open a 20-line buffer with a deleted-line block anchored above buffer row
/// 1, so display rows sit below their buffer rows for every row past the
/// block. The harness comes back with a 10-row viewport and deleted blocks
/// shown. A deletion diff is the cache-coherent way to add block rows in a
/// test (a `diff_version` bump forces the snapshot rebuild).
fn open_with_deleted_block(h: &mut TestHarness) {
    let body: String = (0..20).map(|i| format!("line {i:02}\n")).collect();
    let path = h.write_file("diff.rs", &body);
    h.open_file(&path);

    let dm = {
        let mut dm = DiffMap::default();
        dm.set_base_text(Arc::new("a\nb\nc\n".to_string()));
        dm.push_hunk(DiffHunk {
            status: DiffHunkStatus::Deleted,
            unstaged_lines: std::iter::once(1..1).collect(),
            marked_rows: Vec::new(),
            relocated_rows: Vec::new(),
            buffer_start_line: 1,
            buffer_line_range: 1..1,
            base_byte_range: 0..5,
            anchor_range: None,
            token_detail: None,
        });
        dm
    };
    {
        let ws = h.stoat.active_workspace();
        let focused = ws.panes.focus();
        let editor_id = match ws.panes.pane(focused).view {
            View::Editor(id) => id,
            _ => panic!("focused pane is not an editor"),
        };
        let buffer_id = ws.editors[editor_id].buffer_id;
        let buffer = ws.buffers.get(buffer_id).expect("buffer");
        buffer.write().expect("poisoned").diff_map = Some(dm);
    }

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = Some(10);
    editor.display_map.set_show_deleted_blocks(true);
}

/// The focused editor's block cursor as a display row, mapped through the
/// display map so inserted block rows are accounted for.
fn focused_cursor_display_row(h: &mut TestHarness) -> u32 {
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    let snapshot = editor.display_map.snapshot();
    let buffer_snapshot = snapshot.buffer_snapshot();
    let sel = editor.selections.newest_anchor();
    let tail = buffer_snapshot.resolve_anchor(&sel.tail());
    let head = buffer_snapshot.resolve_anchor(&sel.head());
    let cursor = cursor_offset(buffer_snapshot.rope(), tail, head);
    let point = buffer_snapshot.rope().offset_to_point(cursor);
    snapshot.buffer_to_display(point).row
}

/// Block rows -- review chunk headers or deleted-line blocks -- add display
/// rows the buffer does not have. The scroll bound must count them, and the
/// cursor-follow must reach the last display row, or the last content sits
/// below a false bottom.
#[test]
fn scroll_bound_reaches_last_row_past_block_rows() {
    let mut h = TestHarness::with_size(40, 12);
    open_with_deleted_block(&mut h);

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    let (buffer_rows, line_count) = {
        let s = editor.display_map.snapshot();
        (s.buffer_line_count(), s.line_count())
    };
    assert!(
        line_count > buffer_rows,
        "the deletion adds block rows: {line_count} display vs {buffer_rows} buffer",
    );

    assert_eq!(
        max_scroll_offset(editor) as u32,
        line_count - 10,
        "the bound clamps on display rows, not buffer rows",
    );

    movement::set_cursor_row(editor, buffer_rows - 1);
    editor.scroll_row = 0;
    ensure_cursor_in_view(editor, 0);
    // The cursor is zero-width on the empty final row, so it reaches it and
    // the view scrolls all the way to the bound.
    assert_eq!(
        editor.scroll_row,
        line_count - 10,
        "following the cursor to the final row reaches the display bound",
    );
}

#[test]
fn set_cursor_row_anchors_display_row_past_a_block() {
    let mut h = TestHarness::with_size(40, 12);
    open_with_deleted_block(&mut h);

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    movement::set_cursor_row(editor, 12);
    let scroll = editor.scroll_row;

    let cursor_row = focused_cursor_display_row(&mut h);
    assert!(
        cursor_row > 12,
        "the block shifts buffer row 12 to a lower display row",
    );
    assert_eq!(
        cursor_row - scroll,
        2,
        "the cursor's display row keeps the intended 2-row top margin",
    );
}

/// A removed line draws under line 0 and holds no text of the buffer, so a
/// step passes over it to the line on its far side, in the column it left.
#[test]
fn a_step_over_a_removed_line_keeps_its_count_and_column() {
    let mut h = TestHarness::with_size(40, 12);
    open_with_deleted_block(&mut h);
    let mut land = |from: u32, delta: i32| {
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        place_cursor(editor, from, 3);
        movement::move_vertical(&mut h.stoat, delta, false);
        focused_cursor_point(&mut h.stoat)
    };

    assert_eq!(
        [land(0, 1), land(1, -1), land(0, 5), land(5, -5)],
        [1, 0, 5, 0].map(|row| Point::new(row, 3)),
    );
}

#[test]
fn page_motion_pins_cursor_to_its_screen_row_past_a_block() {
    let mut h = TestHarness::with_size(40, 12);
    open_with_deleted_block(&mut h);
    {
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        place_cursor(editor, 0, 0);
        editor.scroll_row = 0;
    }

    page_motion(&mut h.stoat, PageDir::Down, true);

    let cursor_row = focused_cursor_display_row(&mut h);
    let scroll = focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .scroll_row;
    assert!(cursor_row > 0, "the half-page jump moves the cursor down");
    assert_eq!(
        cursor_row, scroll,
        "the cursor stays pinned to the screen row it started on",
    );
}

#[test]
fn align_view_top_uses_cursor_display_row_past_a_block() {
    let mut h = TestHarness::with_size(40, 12);
    open_with_deleted_block(&mut h);
    {
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        place_cursor(editor, 8, 0);
    }

    align_view(
        focused_editor_mut(&mut h.stoat).expect("focused editor"),
        ViewAlign::Top,
    );

    let cursor_row = focused_cursor_display_row(&mut h);
    let scroll = focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .scroll_row;
    assert!(
        cursor_row > 8,
        "the block shifts buffer row 8 below display row 8",
    );
    assert_eq!(
        scroll, cursor_row,
        "align Top puts the cursor's display row at the viewport top",
    );
}

/// The row a window goto names is a display row, so a block above it puts
/// the cursor on an earlier buffer line than the row's own number.
///
/// Scrolled to display row 11 with a scrolloff of 2, the top landing is
/// display row 13, which the deleted-line block renders an earlier buffer
/// line at. Treating the display row as a buffer row lands three lines low.
#[test]
fn goto_window_top_lands_on_the_display_line_past_a_block() {
    let mut h = TestHarness::with_size(40, 12);
    open_with_deleted_block(&mut h);
    h.stoat.settings.scrolloff = Some(2);
    {
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.scroll_row = 11;
    }

    let band_top = 13;
    let expected_row = {
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        let snapshot = editor.display_map.snapshot();
        snapshot
            .display_to_buffer(DisplayPoint::new(band_top, 0))
            .expect("a buffer line renders at the band's top")
            .row
    };

    goto_window(&mut h.stoat, WindowAlign::Top, false);

    assert!(
        expected_row < band_top,
        "the band's top row maps to an earlier buffer row past the block",
    );
    assert_eq!(
        focused_cursor_point(&mut h.stoat).row,
        expected_row,
        "goto Top lands on the buffer line rendered at the band's top",
    );
}

fn open_hundred_lines(h: &mut TestHarness) {
    let body: String = (0..100).map(|i| format!("line {i:02}\n")).collect();
    let path = h.write_file("long.rs", &body);
    h.open_file(&path);
}

/// Where the clamp puts a cursor on each of `rows` in a view of ten rows that
/// rests at `scroll` over a hundred lines, or `None` for one that stays.
fn clamped<const N: usize>(rows: [u32; N], scroll: (u32, f32)) -> [Option<Point>; N] {
    rows.map(|row| {
        let mut h = TestHarness::with_size(40, 12);
        open_hundred_lines(&mut h);
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.viewport_rows = Some(10);
        place_cursor(editor, row, 5);
        (editor.scroll_row, editor.scroll_frac) = scroll;
        clamp_cursor_to_view(editor, 3).then(|| focused_cursor_point(&mut h.stoat))
    })
}

#[test]
fn clamp_cursor_to_view_pulls_above_band_cursor_to_the_top() {
    let mut h = TestHarness::with_size(40, 12);
    open_hundred_lines(&mut h);
    {
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.viewport_rows = Some(10);
        place_cursor(editor, 0, 5);
        editor.scroll_row = 40;
        // band = [40+3, 40+9-3] = [43, 46]; the row-0 cursor sits above it.
        assert!(
            clamp_cursor_to_view(editor, 3),
            "an above-band cursor moves"
        );
        assert_eq!(editor.scroll_row, 40, "the view is left untouched");
    }
    assert_eq!(
        focused_cursor_point(&mut h.stoat),
        Point::new(43, 5),
        "the cursor lands on the band top with its column preserved",
    );
}

#[test]
fn clamp_cursor_to_view_is_a_noop_inside_the_band() {
    let mut h = TestHarness::with_size(40, 12);
    open_hundred_lines(&mut h);
    {
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.viewport_rows = Some(10);
        place_cursor(editor, 45, 5);
        editor.scroll_row = 40;
        assert!(
            !clamp_cursor_to_view(editor, 3),
            "an in-band cursor does not move and returns false"
        );
        assert_eq!(editor.scroll_row, 40);
    }
    assert_eq!(
        focused_cursor_point(&mut h.stoat),
        Point::new(45, 5),
        "the cursor is left where it was"
    );
}

/// No row stands above a view at the top of its text, so the cursor needs no
/// margin there and stays on any of the first rows. A view that rests one row
/// further down, or a part of one, keeps the margin. Each keeps the one at its
/// bottom.
#[test]
fn clamp_cursor_to_view_keeps_no_upper_margin_at_the_top() {
    let rows = [0, 1, 2, 3, 50];
    let pulled = |row: u32| Some(Point::new(row, 5));
    assert_eq!(
        [(0, 0.0), (0, 0.5), (1, 0.0)].map(|scroll| clamped(rows, scroll)),
        [
            [None, None, None, None, pulled(6)],
            [pulled(3), pulled(3), pulled(3), None, pulled(6)],
            [pulled(4), pulled(4), pulled(4), pulled(4), pulled(7)],
        ],
    );
}

/// No row stands below a view on its last page, so the cursor needs no margin
/// there and stays on any of the last rows, as it does in a view past that
/// page. A view that rests one row further up, or a part of one, keeps the
/// margin. Each keeps the one at its top.
///
/// Row 100 is the empty one behind the last newline.
#[test]
fn clamp_cursor_to_view_keeps_no_lower_margin_on_the_last_page() {
    let rows = [50, 98, 99, 100];
    let pulled = |row: u32| Some(Point::new(row, 5));
    let pulled_empty = |row: u32| Some(Point::new(row, 0));
    assert_eq!(
        [(91, 0.0), (92, 0.0), (90, 0.5), (90, 0.0)].map(|scroll| clamped(rows, scroll)),
        [
            [pulled(94), None, None, None],
            [pulled(95), None, None, None],
            [pulled(93), pulled(96), pulled(96), pulled_empty(96)],
            [pulled(93), pulled(96), pulled(96), pulled_empty(96)],
        ],
    );
}

/// Three removed lines make 24 display rows out of 21 buffer rows, so the last
/// page of ten rows starts at row 14.
#[test]
fn clamp_cursor_to_view_counts_removed_lines_into_the_last_page() {
    let mut h = TestHarness::with_size(40, 12);
    open_with_deleted_block(&mut h);
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");

    let landed = [14, 13].map(|scroll_row| {
        place_cursor(editor, 19, 0);
        editor.scroll_row = scroll_row;
        clamp_cursor_to_view(editor, 3);
        cursor_display_row(editor)
    });
    assert_eq!(landed, [22, 19]);
}

#[test]
fn clamp_cursor_to_view_extends_in_select_mode() {
    let mut h = TestHarness::with_size(40, 12);
    open_hundred_lines(&mut h);
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = Some(10);
    editor.mode = "select".to_string();
    place_cursor(editor, 0, 0);
    editor.scroll_row = 40;
    assert!(clamp_cursor_to_view(editor, 3));

    let snapshot = editor.display_map.snapshot();
    let buffer_snapshot = snapshot.buffer_snapshot();
    let sel = editor.selections.newest_anchor();
    let tail_row = buffer_snapshot
        .rope()
        .offset_to_point(buffer_snapshot.resolve_anchor(&sel.tail()))
        .row;
    let head_row = buffer_snapshot
        .rope()
        .offset_to_point(buffer_snapshot.resolve_anchor(&sel.head()))
        .row;
    assert_eq!(tail_row, 0, "select mode keeps the anchor at its origin");
    assert_eq!(head_row, 43, "the head extends down to the band top");
}

/// A scroll clamp leaves behind a goal column a later vertical motion can
/// use, in the space that motion reads it in.
///
/// The goal is cells counted along the whole buffer line, so a motion lands
/// in the same place whatever wrap does to the rows in between. A clamp
/// measuring it along one display row instead both moves the cursor to the
/// wrong column itself and leaves that column behind as the goal, which the
/// next motion then reads as a whole-line one.
#[test]
fn a_scroll_clamp_keeps_the_cursor_column_under_wrap() {
    // Lines long enough to wrap at this width, so a display row covers only
    // part of a buffer line and the two column spaces come apart.
    //
    // No spaces in them, since a wrap breaking at a word boundary leaves a
    // display row too narrow to hold the goal column. The rows this gives
    // are all wide enough, so nothing clips and the column is preserved
    // exactly.
    let body: String = (0..60).map(|_| format!("{}\n", "x".repeat(62))).collect();

    let mut h = TestHarness::with_size(40, 12);
    let path = h.write_file("wrapped.rs", &body);
    h.open_file(&path);

    // Cells along the display row, which is the unit a vertical motion's
    // goal is counted in. A buffer-line column is a different number under
    // wrap, and is not what the clamp undertakes to hold.
    let visual_column = |h: &mut TestHarness| {
        let point = focused_cursor_point(&mut h.stoat);
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor
            .display_map
            .snapshot()
            .buffer_to_display(point)
            .column
    };

    {
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.viewport_rows = Some(10);
        place_cursor(editor, 0, 47);
    }
    assert_eq!(
        visual_column(&mut h),
        18,
        "the cursor starts part way along a wrapped row",
    );

    {
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.scroll_row = 30;
        assert!(clamp_cursor_to_view(editor, 3), "the clamp fires");
        editor.scroll_row = 0;
    }
    assert_eq!(
        visual_column(&mut h),
        18,
        "the clamp moves the cursor down its rows, not across its columns",
    );

    dispatch(&mut h.stoat, &stoat_action::MoveDown);
    assert_eq!(
        visual_column(&mut h),
        18,
        "and the goal it left behind is the one a motion reads",
    );
}

#[test]
fn clamp_cursor_to_view_clamps_column_to_a_short_edge_line() {
    let mut h = TestHarness::with_size(40, 12);
    let mut body = String::from("0123456789\n");
    body.push_str(&"ab\n".repeat(99));
    let path = h.write_file("mixed.rs", &body);
    h.open_file(&path);
    {
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.viewport_rows = Some(10);
        place_cursor(editor, 0, 6);
        editor.scroll_row = 40;
        assert!(clamp_cursor_to_view(editor, 3));
    }
    // The band-top row 43 is "ab" (length 2), so the goal column 6 clamps
    // onto the line's end rather than overrunning it.
    assert_eq!(
        focused_cursor_point(&mut h.stoat),
        Point::new(43, 2),
        "the goal column clamps to the short line's length",
    );
}

/// A scroll clamp lands its cursor on the same cell whether or not it is
/// dragging an anchor behind it.
///
/// The clamp places a cursor the way a vertical motion does, so select mode
/// changes what the selection covers, never where the clamp puts its far
/// end.
#[test]
fn clamp_cursor_to_view_extends_onto_the_cell_a_move_lands_on() {
    let cell_after = |select: bool| {
        let mut h = TestHarness::with_size(40, 12);
        let mut body = String::from("0123456789\n");
        body.push_str(&"ab\n".repeat(99));
        let path = h.write_file("mixed.rs", &body);
        h.open_file(&path);
        {
            let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
            editor.viewport_rows = Some(10);
            if select {
                editor.mode = "select".to_string();
            }
            place_cursor(editor, 0, 6);
            editor.scroll_row = 40;
            assert!(clamp_cursor_to_view(editor, 3), "the clamp fires");
        }
        focused_cursor_point(&mut h.stoat)
    };

    assert_eq!(
        cell_after(true),
        cell_after(false),
        "extending to the band top covers the cell moving there lands on",
    );
}

fn harness_with_long_buffer() -> TestHarness {
    let mut h = TestHarness::with_size(40, 12);
    let body: String = (0..200).map(|i| format!("line {i}\n")).collect();
    let path = h.write_file("glide.rs", &body);
    h.open_file(&path);
    h
}

/// Trackpad travel worth less than a line still moves the target, and the
/// remainder rests between two rows rather than rounding to one.
#[test]
fn fractional_wheel_travel_rests_between_two_rows() {
    let mut h = harness_with_long_buffer();
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = Some(10);

    // Three rows to a line, so a fifth of a line is 0.6 of a row.
    wheel_scroll_by(editor, 0.2);
    assert_eq!(
        (editor.scroll_row, editor.scroll_glide),
        (0, ScrollGlide::Wheel),
        "the first travel stays inside row zero and arms the glide",
    );
    assert!(
        (editor.scroll_frac - 0.6).abs() < 1e-5,
        "resting six tenths of a row down, got {}",
        editor.scroll_frac,
    );

    wheel_scroll_by(editor, 0.2);
    assert_eq!(editor.scroll_row, 1, "the second travel crosses a row");
    assert!(
        (editor.scroll_frac - 0.2).abs() < 1e-5,
        "and carries the remainder, got {}",
        editor.scroll_frac,
    );
}

/// The document bounds hold for fractional travel the way they do for a
/// notch, so a trackpad cannot drift the target past either end.
#[test]
fn fractional_wheel_travel_clamps_at_both_ends() {
    let mut h = harness_with_long_buffer();
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = Some(10);

    wheel_scroll_by(editor, -0.5);
    assert_eq!(
        (editor.scroll_row, editor.scroll_frac),
        (0, 0.0),
        "travel up from the top rests on the first row",
    );

    let max = max_scroll_offset(editor);
    wheel_scroll_by(editor, 1000.0);
    assert_eq!(
        editor.scroll_row as f32 + editor.scroll_frac,
        max,
        "and travel past the tail rests exactly on the bound",
    );
}

/// A jump near the end of a text leaves the view past its last page. Travel down
/// keeps such a view in place, and travel up moves it by its own length.
#[test]
fn wheel_travel_down_never_moves_a_view_up() {
    let mut h = harness_with_long_buffer();
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = Some(10);
    let past = max_scroll_offset(editor) + 5.0;

    let moved = [(0.0, 1.0), (0.5, 1.0), (0.0, -1.0)].map(|(frac, lines)| {
        editor.scroll_row = past as u32;
        editor.scroll_frac = frac;
        wheel_scroll_by(editor, lines);
        editor.scroll_row as f32 + editor.scroll_frac - (past + frac)
    });

    assert_eq!(moved, [0.0, 0.0, -3.0]);
}

/// A search that lands near the end of a text leaves blank rows under the text.
/// No key that asks for a row further down moves such a view up, not even by the
/// part of a row that a wheel left it at.
#[test]
fn no_key_down_moves_the_view_up() {
    let keys = [
        "z j", "3 z j", "ctrl-d", "ctrl-f", "z z", "z t", "j j j", "g e",
    ];
    let moved = [("line 197", 2.0), ("line 199", 3.5)].map(|(query, past)| {
        keys.map(|keys| {
            let mut h = harness_with_long_buffer();
            h.snapshot();
            h.type_keys("/");
            h.type_text(query);
            h.type_keys("enter");
            h.snapshot();

            let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
            editor.scroll_frac = past % 1.0;
            let rest = editor.scroll_row as f32 + editor.scroll_frac;
            assert_eq!(rest - max_scroll_offset(editor), past);

            h.type_keys(keys);
            let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
            editor.scroll_row as f32 + editor.scroll_frac - rest
        })
    });

    assert_eq!(moved, [[0.0; 8], [0.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.0, 0.0]]);
}

/// The last page of the 101 rows starts at row 91. A jump or a follow that asks for
/// a row further down leaves a view two rows past it alone, and a follow of a text
/// that became shorter takes the view back to it.
#[test]
fn a_jump_down_keeps_a_view_past_its_end() {
    let mut h = jump_fixture(100, 93);
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    let mut end_of = |go: fn(&mut EditorState) -> bool| {
        editor.scroll_row = 93;
        (go(editor), editor.scroll_row)
    };

    assert_eq!(
        [
            end_of(|editor| center_jump_on_cursor(editor, true, 0)),
            end_of(|editor| center_jump_on_span(editor, 97..101, true, 0)),
            end_of(|editor| frame_jump_on_block(editor, 784..800, 3, true)),
            end_of(|editor| ensure_cursor_in_view(editor, 3)),
            end_of(|editor| follow_jump(editor, 3)),
        ],
        [(false, 93); 5],
    );
    assert_eq!(
        end_of(|editor| follow_shorter_text(editor, 3)),
        (true, 91),
        "a shorter text should end at the bottom edge",
    );
}

/// A pane that takes the focus back keeps its view past the end, also from a pane
/// that shows a longer text.
#[test]
fn focusing_a_pane_keeps_its_view_past_the_end() {
    let mut h = harness_with_long_buffer();
    let body: String = (0..60).map(|i| format!("line {i}\n")).collect();
    let short = h.write_file("short.rs", &body);
    dispatch(&mut h.stoat, &SplitRight);
    h.open_file(&short);
    h.snapshot();
    h.type_keys("/");
    h.type_text("line 57");
    h.type_keys("enter g e j");

    let ends = ["", "ctrl-a ctrl-w", "ctrl-a ctrl-w"].map(|keys| {
        h.type_keys(keys);
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        (editor.scroll_row, max_scroll_offset(editor))
    });

    assert_eq!(ends, [(52, 50.0), (0, 190.0), (52, 50.0)]);
}

/// A line deleted at the end of a text leaves no blank row under the text.
#[test]
fn deleting_the_last_rows_keeps_the_end_at_the_bottom_edge() {
    let mut h = harness_with_long_buffer();
    h.snapshot();
    h.type_keys("g e");

    let rests = ["x d", "k x d", "A Enter Enter", "Backspace", "Backspace"].map(|keys| {
        h.type_keys(keys);
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        let rows = editor.display_map.line_count();
        (rows, editor.scroll_row as f32 - max_scroll_offset(editor))
    });

    assert_eq!(
        rests,
        [(200, 0.0), (199, 0.0), (201, 0.0), (200, 0.0), (199, 0.0)]
    );
}

/// A notch is one line of travel, so the whole-row step every wheel report
/// has always taken is unchanged.
#[test]
fn a_notch_still_steps_three_whole_rows() {
    let mut h = harness_with_long_buffer();
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = Some(10);

    wheel_scroll(editor, true);
    assert_eq!((editor.scroll_row, editor.scroll_frac), (3, 0.0));
}

/// Only wheel travel rests unaligned. A keyboard motion after one lands on
/// the row grid rather than inheriting the fraction.
#[test]
fn a_page_motion_clears_a_resting_fraction() {
    let mut h = harness_with_long_buffer();
    {
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.viewport_rows = Some(10);
        wheel_scroll_by(editor, 0.2);
        assert_ne!(editor.scroll_frac, 0.0, "the wheel rests off the grid");
    }

    page_motion(&mut h.stoat, PageDir::Down, false);

    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    assert_eq!(
        editor.scroll_frac, 0.0,
        "the page motion lands on a whole row",
    );
}

#[test]
fn wheel_scroll_advances_the_target_and_clamps_at_the_tail() {
    let mut h = harness_with_long_buffer();
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = Some(10);

    wheel_scroll(editor, true);
    assert_eq!(
        editor.scroll_row, 3,
        "a down report advances the target three rows"
    );
    assert_eq!(
        editor.scroll_glide,
        ScrollGlide::Wheel,
        "and arms a wheel glide"
    );
    assert_eq!(
        editor.scroll_offset, 0.0,
        "the offset lags at the pre-report row for the tick to ease up"
    );

    wheel_scroll(editor, true);
    assert_eq!(
        editor.scroll_row, 6,
        "repeated reports accumulate the target"
    );

    let max = max_scroll_offset(editor) as u32;
    editor.scroll_row = max;
    wheel_scroll(editor, true);
    assert_eq!(
        editor.scroll_row, max,
        "a report cannot advance past the document tail"
    );

    wheel_scroll(editor, false);
    assert_eq!(
        editor.scroll_row,
        max - 3,
        "an up report retreats the target"
    );
}

#[test]
fn wheel_scroll_leaves_the_cursor_anchored() {
    let mut h = harness_with_long_buffer();
    let before = focused_head_row(&mut h.stoat);
    {
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.viewport_rows = Some(10);
        wheel_scroll(editor, true);
        assert_eq!(
            editor.scroll_row, 3,
            "the report advances the view three rows"
        );
    }
    assert_eq!(
        focused_head_row(&mut h.stoat),
        before,
        "but the selection stays anchored to its line until the glide settles"
    );
}

#[test]
fn wheel_scroll_reseeds_a_drifted_offset_only_off_glide() {
    let mut h = harness_with_long_buffer();
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.viewport_rows = Some(10);

    editor.scroll_row = 10;
    editor.scroll_offset = 0.0;
    wheel_scroll(editor, true);
    assert_eq!(
        editor.scroll_offset as u32, 10,
        "off-glide, a drifted offset reseeds from scroll_row before gliding"
    );

    editor.scroll_offset = 0.0;
    wheel_scroll(editor, true);
    assert_eq!(
        editor.scroll_offset, 0.0,
        "mid-glide the lagging offset is left alone"
    );

    editor.scroll_row = 10;
    editor.scroll_frac = 0.0;
    editor.scroll_offset = 10.4;
    editor.scroll_glide = ScrollGlide::None;
    wheel_scroll(editor, true);
    assert_eq!(
        (editor.scroll_offset, editor.scroll_glide),
        (10.0, ScrollGlide::Wheel),
        "a stale sub-row offset reseeds from the row before gliding"
    );
}

#[test]
fn keyboard_scroll_syncs_offset_and_clears_glide() {
    let mut h = harness_with_long_buffer();
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");

    editor.scroll_glide = ScrollGlide::Wheel;
    editor.scroll_offset = 4.2;
    assert!(
        scroll_editor(editor, true, 3),
        "scrolling down moves scroll_row"
    );
    assert_eq!(
        editor.scroll_glide,
        ScrollGlide::None,
        "keyboard scroll cancels the glide"
    );
    assert_eq!(
        editor.scroll_offset as u32, editor.scroll_row,
        "offset syncs to the integer row"
    );
}

fn set_focused_viewport_rows(stoat: &mut Stoat, rows: Option<u32>) {
    let ws = stoat.active_workspace_mut();
    let focused = ws.panes.focus();
    let editor_id = match ws.panes.pane(focused).view {
        View::Editor(id) => id,
        _ => panic!("focused pane is not an editor"),
    };
    ws.editors[editor_id].viewport_rows = rows;
}

/// A cursor the scrolled view still clears is left where it is, so a page
/// reads the file without dragging the edit point along.
///
/// The last page of the buffer is where this shows, since only a clamped
/// scroll travels less than the distance to the cursor.
#[test]
fn page_down_leaves_a_cursor_the_clamped_scroll_clears() {
    let mut stoat = stoat();
    let text: String = (0..30).map(|i| format!("line{i:02}\n")).collect();
    editor::seed_focused_buffer(&mut stoat, &text);
    set_focused_viewport_rows(&mut stoat, Some(10));
    for _ in 0..25 {
        dispatch(&mut stoat, &stoat_action::MoveDown);
    }
    // The view-follow runs in the key loop rather than the dispatch, so
    // drive it here to reach the resting view of a real press.
    ensure_cursor_in_view(focused_editor_mut(&mut stoat).expect("focused editor"), 3);
    assert_eq!(editor::cursor_display_positions(&mut stoat), vec![(25, 0)]);
    assert_eq!(editor::editor_scroll_rows(&stoat), vec![19]);

    // The scroll clamps at 21, two rows on, which leaves row 25 well below
    // the top edge of 24.
    dispatch(&mut stoat, &PageDown);
    assert_eq!(
        editor::cursor_display_positions(&mut stoat),
        vec![(25, 0)],
        "the view moved and the cursor did not"
    );
    assert_eq!(editor::editor_scroll_rows(&stoat), vec![21]);
}

/// A page up at the top of the buffer moves nothing, since the pull only
/// works against the direction the view travels.
#[test]
fn page_up_at_the_top_leaves_the_cursor_alone() {
    let mut stoat = stoat();
    let text: String = (0..100).map(|i| format!("line{i:02}\n")).collect();
    editor::seed_focused_buffer(&mut stoat, &text);
    set_focused_viewport_rows(&mut stoat, Some(10));
    for _ in 0..4 {
        dispatch(&mut stoat, &stoat_action::MoveDown);
    }
    assert_eq!(editor::cursor_display_positions(&mut stoat), vec![(4, 0)]);

    dispatch(&mut stoat, &PageUp);
    assert_eq!(editor::cursor_display_positions(&mut stoat), vec![(4, 0)]);
    assert_eq!(editor::editor_scroll_rows(&stoat), vec![0]);
}

/// Half a page carries the cursor with it, which is the other family and
/// the reason both still exist.
#[test]
fn half_page_down_carries_the_cursor() {
    let mut stoat = stoat();
    let text: String = (0..100).map(|i| format!("line{i:02}\n")).collect();
    editor::seed_focused_buffer(&mut stoat, &text);
    set_focused_viewport_rows(&mut stoat, Some(10));

    dispatch(&mut stoat, &HalfPageDown);
    assert_eq!(editor::cursor_display_positions(&mut stoat), vec![(5, 0)]);
    assert_eq!(editor::editor_scroll_rows(&stoat), vec![5]);
}

#[test]
fn page_down_with_unrendered_editor_uses_default_viewport() {
    let mut stoat = stoat();
    let text: String = (0..30).map(|i| format!("line{i:02}\n")).collect();
    editor::seed_focused_buffer(&mut stoat, &text);
    set_focused_viewport_rows(&mut stoat, None);
    dispatch(&mut stoat, &PageDown);
    assert_eq!(
        editor::cursor_display_positions(&mut stoat),
        vec![(14, 0)],
        "a page of viewport 20, scroll clamped to 11, cursor to the edge at 14"
    );
}

/// Half of a one-row viewport is no rows, so the key does nothing rather
/// than rounding itself up to a whole row of travel.
#[test]
fn half_page_down_does_nothing_for_one_row_viewport() {
    let mut stoat = stoat();
    editor::seed_focused_buffer(&mut stoat, "a\nb\nc\n");
    set_focused_viewport_rows(&mut stoat, Some(1));
    assert_eq!(
        dispatch(&mut stoat, &HalfPageDown),
        UpdateEffect::None,
        "a zero-row delta moves neither the view nor the cursor"
    );
    assert_eq!(editor::cursor_display_positions(&mut stoat), vec![(0, 0)]);
    assert_eq!(editor::editor_scroll_rows(&stoat), vec![0]);
}

/// An odd viewport splits into a short half and a long one, and the half
/// page takes the short one.
#[test]
fn half_page_down_floors_an_odd_viewport() {
    let mut stoat = stoat();
    let text: String = (0..30).map(|i| format!("line{i:02}\n")).collect();
    editor::seed_focused_buffer(&mut stoat, &text);
    set_focused_viewport_rows(&mut stoat, Some(9));
    dispatch(&mut stoat, &HalfPageDown);
    assert_eq!(editor::cursor_display_positions(&mut stoat), vec![(4, 0)]);
    assert_eq!(editor::editor_scroll_rows(&stoat), vec![4]);
}

#[test]
fn half_page_down_extends_the_selection_in_select_mode() {
    let mut stoat = stoat();
    editor::seed_focused_buffer(&mut stoat, "a\nb\nc\nd\ne\nf\n");
    set_focused_viewport_rows(&mut stoat, Some(4));
    stoat.set_focused_mode("select".into());
    dispatch(&mut stoat, &HalfPageDown);
    // Half of viewport 4 is two rows, so the anchor holds at the top and
    // the head extends down to row 2 rather than collapsing there.
    assert_eq!(editor::selection_spans(&mut stoat), vec![(0, 5, false)]);
    assert_eq!(
        editor::cursor_display_positions(&mut stoat),
        vec![(2, 0)],
        "the block cursor covers row 2's cell, not the newline before it",
    );
}

#[test]
fn page_down_collapses_multi_cursors_to_one() {
    let mut stoat = stoat();
    let text: String = (0..30).map(|i| format!("line{i:02}\n")).collect();
    editor::seed_focused_buffer(&mut stoat, &text);
    set_focused_viewport_rows(&mut stoat, Some(10));
    dispatch(&mut stoat, &AddSelectionBelow);
    assert_eq!(editor::head_offsets(&mut stoat).len(), 2);
    dispatch(&mut stoat, &PageDown);
    // The view scrolls a page to row 10 and leaves both cursors above it,
    // so both are pulled down to the top edge and collapse to the same
    // target via the transform dedupe.
    assert_eq!(editor::head_offsets(&mut stoat).len(), 1);
    assert_eq!(editor::cursor_display_positions(&mut stoat), vec![(13, 0)]);
}

/// A stoat on a hundred numbered lines, with a ten-row viewport.
fn on_a_hundred_lines() -> Stoat {
    let mut stoat = stoat();
    let text: String = (0..100).map(|i| format!("line{i:02}\n")).collect();
    editor::seed_focused_buffer(&mut stoat, &text);
    set_focused_viewport_rows(&mut stoat, Some(10));
    stoat
}

/// The cursor after `action` with `count` pending, on a fresh stoat that
/// first runs `before`.
fn cursor_after(
    before: &[&dyn Action],
    count: Option<u32>,
    action: &dyn Action,
) -> Vec<(u32, u32)> {
    let mut stoat = on_a_hundred_lines();
    for step in before {
        dispatch(&mut stoat, *step);
    }
    stoat.pending_count = count;
    dispatch(&mut stoat, action);
    editor::cursor_display_positions(&mut stoat)
}

/// A count before PageDown scrolls one page, as in Helix, where only z j
/// and z k read a count.
#[test]
fn a_count_before_page_down_scrolls_one_page() {
    assert_eq!(
        cursor_after(&[], Some(3), &PageDown),
        cursor_after(&[], None, &PageDown),
    );
}

#[test]
fn page_down_arms_a_scroll_glide() {
    let mut stoat = stoat();
    let text: String = (0..100).map(|i| format!("line{i:02}\n")).collect();
    editor::seed_focused_buffer(&mut stoat, &text);
    set_focused_viewport_rows(&mut stoat, Some(10));

    dispatch(&mut stoat, &PageDown);

    let editor = focused_editor_mut(&mut stoat).expect("focused editor");
    assert_eq!(
        editor.scroll_row, 10,
        "PageDown jumps scroll_row a full viewport"
    );
    assert_eq!(
        editor.scroll_offset, 0.0,
        "scroll_offset lags at the pre-jump row so the pool eases up to it"
    );
    assert_eq!(
        editor.scroll_glide,
        ScrollGlide::Page,
        "a page glide is armed"
    );
}

#[test]
fn a_count_before_half_page_down_scrolls_one_half_page() {
    assert_eq!(
        cursor_after(&[], Some(3), &HalfPageDown),
        cursor_after(&[], None, &HalfPageDown),
    );
}

#[test]
fn a_count_before_page_up_scrolls_one_page() {
    let four_pages: [&dyn Action; 4] = [&PageDown, &PageDown, &PageDown, &PageDown];
    assert_eq!(
        cursor_after(&four_pages, Some(3), &PageUp),
        cursor_after(&four_pages, None, &PageUp),
    );
}

fn page_scratch_content() -> String {
    (0..30).map(|i| format!("line{i:02}\n")).collect()
}

#[test]
fn snapshot_page_down_scrolls_and_moves_cursor() {
    let mut h = TestHarness::with_size(30, 10);
    let path = h.write_file("s.txt", &page_scratch_content());
    h.open_file(&path);
    h.type_keys("ctrl-f");
    h.assert_snapshot("snapshot_page_down_scrolls_and_moves_cursor");
}

#[test]
fn snapshot_page_up_after_page_down_returns_to_top() {
    let mut h = TestHarness::with_size(30, 10);
    let path = h.write_file("s.txt", &page_scratch_content());
    h.open_file(&path);
    h.type_keys("ctrl-f ctrl-b");
    h.assert_snapshot("snapshot_page_up_after_page_down_returns_to_top");
}

#[test]
fn snapshot_half_page_down() {
    let mut h = TestHarness::with_size(30, 10);
    let path = h.write_file("s.txt", &page_scratch_content());
    h.open_file(&path);
    h.type_keys("ctrl-d");
    h.assert_snapshot("snapshot_half_page_down");
}

#[test]
fn snapshot_half_page_up_from_bottom() {
    let mut h = TestHarness::with_size(30, 10);
    let path = h.write_file("s.txt", &page_scratch_content());
    h.open_file(&path);
    h.type_keys("ctrl-f ctrl-f ctrl-u");
    h.assert_snapshot("snapshot_half_page_up_from_bottom");
}

#[test]
fn snapshot_page_down_clamps_at_last_line() {
    let mut h = TestHarness::with_size(30, 10);
    let path = h.write_file("s.txt", "a\nb\nc\n");
    h.open_file(&path);
    h.type_keys("ctrl-f");
    h.assert_snapshot("snapshot_page_down_clamps_at_last_line");
}

#[test]
fn snapshot_page_up_at_top_is_noop() {
    let mut h = TestHarness::with_size(30, 10);
    let path = h.write_file("s.txt", &page_scratch_content());
    h.open_file(&path);
    h.type_keys("ctrl-b");
    h.assert_snapshot("snapshot_page_up_at_top_is_noop");
}

/// The top landing is measured from the scrolled view, a scrolloff below
/// its first visible row, and moves the cursor without moving the view.
#[test]
fn goto_window_top_after_scroll_lands_below_the_scroll_row() {
    let mut h = TestHarness::with_size(30, 10);
    let path = h.write_file("s.txt", &page_scratch_content());
    h.open_file(&path);
    h.stoat.settings.scrolloff = Some(2);
    h.type_keys("ctrl-f");
    let scroll_before = h.editor_scroll_rows();
    let scroll_row = scroll_before[0];
    dispatch(&mut h.stoat, &stoat_action::GotoWindowTop);
    let positions = h.cursor_display_positions();
    assert_eq!(positions, vec![(scroll_row + 2, 0)]);
    assert_eq!(h.editor_scroll_rows(), scroll_before);
}

/// A count picks which visible row the goto lands on, counting in from the
/// edge it names.
///
/// The digit rides the chord. `g` binds to a mode switch alone, which
/// leaves the pending count for `t` to read. A handler that never reads it
/// lands every count on the row a bare `gt` reaches.
#[test]
fn goto_window_with_a_count_counts_rows_in_from_its_edge() {
    // A fresh view per gesture, since a landing near an edge scrolls the
    // view and leaves the next gesture counting from a moved one. The tall
    // window is what puts rows between the two scrolloff bands for a count
    // to cross.
    let landed = |keys: &str| {
        let mut h = TestHarness::with_size(30, 20);
        let path = h.write_file("s.txt", &page_scratch_content());
        h.open_file(&path);
        h.type_keys("ctrl-f");
        h.type_keys(keys);
        h.cursor_display_positions()[0].0
    };

    let (top, bottom) = (landed("g t"), landed("g b"));
    assert!(bottom > top + 2, "the viewport holds rows to count across");

    assert_eq!(landed("3 g t"), top + 2, "the third row down from the top");
    assert_eq!(
        landed("3 g b"),
        bottom - 2,
        "the third row up from the bottom",
    );
    assert_eq!(
        landed("3 g c"),
        landed("g c"),
        "the middle has no edge to count in from",
    );
}

/// Every window goto lands inside the scrolloff band rather than on the
/// visible edge, and the middle is measured across the same band's rows.
///
/// The edge row is where the next scroll drags the view away from, so a
/// cursor left there does not stay at the row the user aimed for.
#[test]
fn goto_window_lands_inside_the_scrolloff_band() {
    let mut h = TestHarness::with_size(30, 20);
    let path = h.write_file("s.txt", &page_scratch_content());
    h.open_file(&path);
    h.stoat.settings.scrolloff = Some(2);
    {
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.viewport_rows = Some(10);
        editor.scroll_row = 5;
    }

    dispatch(&mut h.stoat, &stoat_action::GotoWindowTop);
    assert_eq!(
        h.cursor_display_positions(),
        vec![(7, 0)],
        "two rows below the first visible row",
    );

    dispatch(&mut h.stoat, &stoat_action::GotoWindowBottom);
    assert_eq!(
        h.cursor_display_positions(),
        vec![(12, 0)],
        "two rows above the last visible row",
    );

    dispatch(&mut h.stoat, &stoat_action::GotoWindowCenter);
    assert_eq!(
        h.cursor_display_positions(),
        vec![(9, 0)],
        "the middle of the ten visible rows",
    );

    // A count long enough to cross the window stops at the far band rather
    // than running off the rows the window holds.
    h.stoat.pending_count = Some(9);
    dispatch(&mut h.stoat, &stoat_action::GotoWindowTop);
    assert_eq!(
        h.cursor_display_positions(),
        vec![(12, 0)],
        "counting down from the top stops at the bottom band",
    );

    h.stoat.pending_count = Some(9);
    dispatch(&mut h.stoat, &stoat_action::GotoWindowBottom);
    assert_eq!(
        h.cursor_display_positions(),
        vec![(7, 0)],
        "counting up from the bottom stops at the top band",
    );
}

/// A file ending partway down the window centers on the middle of its own
/// text, not on the middle of the window.
///
/// The rows below the last line hold nothing to put a cursor on, so
/// counting them into the middle aims past the end of the file and lands
/// on the last line instead of the middle one.
#[test]
fn goto_window_center_measures_the_text_not_the_window() {
    let mut h = TestHarness::with_size(30, 20);
    let path = h.write_file("s.txt", "a\nb\nc\nd\ne\n");
    h.open_file(&path);
    h.stoat.settings.scrolloff = Some(0);
    {
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.viewport_rows = Some(20);
    }

    dispatch(&mut h.stoat, &stoat_action::GotoWindowCenter);
    assert_eq!(
        h.cursor_display_positions(),
        vec![(2, 0)],
        "five lines center on the third",
    );
}

#[test]
fn goto_window_center_lands_at_viewport_midpoint() {
    let mut h = TestHarness::with_size(30, 10);
    let path = h.write_file("s.txt", &page_scratch_content());
    h.open_file(&path);
    h.type_keys("ctrl-f");
    let scroll_before = h.editor_scroll_rows();
    let scroll_row = scroll_before[0];
    dispatch(&mut h.stoat, &stoat_action::GotoWindowCenter);
    let positions = h.cursor_display_positions();
    assert!(positions[0].0 > scroll_row);
    assert_eq!(h.editor_scroll_rows(), scroll_before);
}

#[test]
fn goto_window_bottom_lands_at_last_visible_row() {
    let mut h = TestHarness::with_size(30, 10);
    let path = h.write_file("s.txt", &page_scratch_content());
    h.open_file(&path);
    h.type_keys("ctrl-f");
    let scroll_before = h.editor_scroll_rows();
    let scroll_row = scroll_before[0];
    dispatch(&mut h.stoat, &stoat_action::GotoWindowBottom);
    let positions = h.cursor_display_positions();
    assert!(
        positions[0].0 > scroll_row,
        "bottom row {} must be below scroll_row {}",
        positions[0].0,
        scroll_row
    );
    assert_eq!(h.editor_scroll_rows(), scroll_before);
}

/// A file with fewer rows than two scrolloffs has no row far enough from
/// both edges, so the band's two bounds cross.
///
/// The upper bound settles it, which keeps the landing inside the text.
/// Taking the lower one instead aims past the end of a three-line file.
#[test]
fn goto_window_clamps_to_buffer_end() {
    let mut h = TestHarness::with_size(30, 10);
    let path = h.write_file("s.txt", "a\nb\nc\n");
    h.open_file(&path);
    dispatch(&mut h.stoat, &stoat_action::GotoWindowBottom);
    assert_eq!(
        h.cursor_display_positions(),
        vec![(0, 0)],
        "a file shorter than two scrolloffs collapses onto its first row",
    );
}

#[test]
fn align_view_top_scrolls_so_cursor_at_top() {
    let mut h = TestHarness::with_size(30, 10);
    let path = h.write_file("s.txt", &page_scratch_content());
    h.open_file(&path);
    h.type_keys("ctrl-f");
    let head_before = h.cursor_display_positions();
    dispatch(&mut h.stoat, &stoat_action::AlignViewTop);
    let scroll = h.editor_scroll_rows()[0];
    let head_after = h.cursor_display_positions();
    assert_eq!(
        scroll, head_before[0].0,
        "scroll_row should equal cursor row"
    );
    assert_eq!(head_after, head_before, "cursor row must not move");
}

#[test]
fn align_view_center_puts_cursor_at_midpoint() {
    let mut h = TestHarness::with_size(30, 10);
    let path = h.write_file("s.txt", &page_scratch_content());
    h.open_file(&path);
    h.type_keys("ctrl-f");
    let head_before = h.cursor_display_positions();

    dispatch(&mut h.stoat, &stoat_action::AlignViewCenter);
    assert_eq!(
        h.editor_scroll_rows(),
        vec![8],
        "the cursor sits on row 12, four rows down a nine-row view"
    );
    assert_eq!(
        h.cursor_display_positions(),
        head_before,
        "cursor row must not move"
    );
}

/// Centering measures from the last visible row, so an even viewport
/// leaves one more row below the cursor than above it.
#[test]
fn align_view_center_measures_from_the_last_row() {
    let mut stoat = stoat();
    let text: String = (0..30).map(|i| format!("line{i:02}\n")).collect();
    editor::seed_focused_buffer(&mut stoat, &text);
    set_focused_viewport_rows(&mut stoat, Some(10));
    for _ in 0..20 {
        dispatch(&mut stoat, &stoat_action::MoveDown);
    }

    dispatch(&mut stoat, &stoat_action::AlignViewCenter);
    assert_eq!(
        editor::editor_scroll_rows(&stoat),
        vec![16],
        "rows 16 through 25, with the cursor fourth of ten"
    );
    assert_eq!(editor::cursor_display_positions(&mut stoat), vec![(20, 0)]);
}

/// An odd viewport has a true middle row, and the cursor lands on it.
#[test]
fn align_view_center_lands_on_the_middle_of_an_odd_viewport() {
    let mut stoat = stoat();
    let text: String = (0..30).map(|i| format!("line{i:02}\n")).collect();
    editor::seed_focused_buffer(&mut stoat, &text);
    set_focused_viewport_rows(&mut stoat, Some(9));
    for _ in 0..20 {
        dispatch(&mut stoat, &stoat_action::MoveDown);
    }

    dispatch(&mut stoat, &stoat_action::AlignViewCenter);
    assert_eq!(
        editor::editor_scroll_rows(&stoat),
        vec![16],
        "rows 16 through 24, with the cursor fifth of nine"
    );
    assert_eq!(editor::cursor_display_positions(&mut stoat), vec![(20, 0)]);
}

#[test]
fn align_view_bottom_puts_cursor_at_last_visible_row() {
    let mut h = TestHarness::with_size(30, 10);
    let path = h.write_file("s.txt", &page_scratch_content());
    h.open_file(&path);
    h.type_keys("ctrl-f");
    let head_before = h.cursor_display_positions();
    let cursor_row = head_before[0].0;
    dispatch(&mut h.stoat, &stoat_action::AlignViewBottom);
    let scroll = h.editor_scroll_rows()[0];
    let head_after = h.cursor_display_positions();
    assert!(
        scroll <= cursor_row,
        "scroll {scroll} should be at or above cursor {cursor_row}"
    );
    assert_eq!(head_after, head_before, "cursor row must not move");
}

#[test]
fn align_view_clamps_to_max_scroll() {
    let mut h = TestHarness::with_size(30, 10);
    let path = h.write_file("s.txt", "a\nb\nc\n");
    h.open_file(&path);
    dispatch(&mut h.stoat, &stoat_action::AlignViewBottom);
    let scroll = h.editor_scroll_rows()[0];
    assert_eq!(
        scroll, 0,
        "buffer shorter than viewport must clamp scroll_row to 0"
    );
}

#[test]
fn scroll_down_increments_scroll_row() {
    let mut h = TestHarness::with_size(30, 10);
    let path = h.write_file("s.txt", &page_scratch_content());
    h.open_file(&path);
    let head_before = h.cursor_display_positions();
    let scroll_before = h.editor_scroll_rows()[0];
    dispatch(&mut h.stoat, &stoat_action::ScrollDown);
    assert_eq!(h.editor_scroll_rows()[0], scroll_before + 1);
    assert_eq!(
        h.cursor_display_positions(),
        head_before,
        "cursor must not move"
    );
}

#[test]
fn scroll_up_decrements_scroll_row() {
    let mut h = TestHarness::with_size(30, 10);
    let path = h.write_file("s.txt", &page_scratch_content());
    h.open_file(&path);
    h.type_keys("ctrl-f");
    let scroll_before = h.editor_scroll_rows()[0];
    assert!(scroll_before > 0);
    let head_before = h.cursor_display_positions();
    dispatch(&mut h.stoat, &stoat_action::ScrollUp);
    assert_eq!(h.editor_scroll_rows()[0], scroll_before - 1);
    assert_eq!(
        h.cursor_display_positions(),
        head_before,
        "cursor must not move"
    );
}

#[test]
fn scroll_up_at_top_is_noop() {
    let mut h = TestHarness::with_size(30, 10);
    let path = h.write_file("s.txt", &page_scratch_content());
    h.open_file(&path);
    dispatch(&mut h.stoat, &stoat_action::ScrollUp);
    assert_eq!(h.editor_scroll_rows()[0], 0);
}

#[test]
fn scroll_down_clamps_at_max_scroll() {
    let mut h = TestHarness::with_size(30, 10);
    let path = h.write_file("s.txt", "a\nb\nc\n");
    h.open_file(&path);
    for _ in 0..5 {
        dispatch(&mut h.stoat, &stoat_action::ScrollDown);
    }
    assert_eq!(
        h.editor_scroll_rows()[0],
        0,
        "buffer shorter than viewport keeps scroll_row at 0"
    );
}

#[test]
fn count_prefix_scroll_down_advances_n_rows() {
    let mut h = TestHarness::with_size(30, 10);
    let path = h.write_file("s.txt", &page_scratch_content());
    h.open_file(&path);
    let scroll_before = h.editor_scroll_rows()[0];
    h.type_keys("3 z j");
    assert_eq!(h.editor_scroll_rows()[0], scroll_before + 3);
}

#[test]
fn count_prefix_scroll_up_walks_back_n_rows() {
    let mut h = TestHarness::with_size(30, 10);
    let path = h.write_file("s.txt", &page_scratch_content());
    h.open_file(&path);
    h.type_keys("3 z j");
    let scroll_before = h.editor_scroll_rows()[0];
    assert!(scroll_before >= 3);
    h.type_keys("3 z k");
    assert_eq!(h.editor_scroll_rows()[0], scroll_before - 3);
}

#[test]
fn count_prefix_scroll_down_clamps_at_max_scroll() {
    let mut h = TestHarness::with_size(30, 10);
    let path = h.write_file("s.txt", &page_scratch_content());
    h.open_file(&path);
    h.type_keys("9 9 z j");
    let scroll = h.editor_scroll_rows()[0];
    let saturating = h.editor_scroll_rows()[0];
    h.type_keys("z j");
    assert_eq!(
        h.editor_scroll_rows()[0],
        saturating,
        "scroll_row should be at max_scroll after huge count; further scroll-down is a no-op (got {scroll} -> {})",
        h.editor_scroll_rows()[0]
    );
}

const TWELVE: &str = "zero\none\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\neleven\n";

/// A harness numbering lines absolutely over [`TWELVE`], opened from the
/// returned path.
fn twelve_lines() -> (TestHarness, PathBuf) {
    let mut h = TestHarness::with_size(30, 10);
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    let path = h.write_file("twelve.txt", TWELVE);
    h.open_file(&path);
    (h, path)
}

/// [`twelve_lines`] showing rows 8 and 9, then rows 1 and 2, with the cursor
/// on the first shown row.
fn reordered_twelve() -> (TestHarness, PathBuf) {
    let (mut h, path) = twelve_lines();
    h.show_line_ranges(&[(8..10, None), (1..3, None)], None);
    h.type_keys("k k");
    (h, path)
}

/// The rows of the focused pane's content area, gutter included, as a fresh
/// frame paints them.
fn pane_rows(h: &mut TestHarness) -> Vec<String> {
    h.snapshot();
    let area = {
        let ws = h.stoat.active_workspace();
        ws.panes.pane(ws.panes.focus()).area
    };
    h.rendered_text()
        .lines()
        .skip(usize::from(area.y))
        .take(usize::from(area.height))
        .map(|row| {
            let cells: String = row
                .chars()
                .skip(usize::from(area.x))
                .take(usize::from(area.width))
                .collect();
            cells.trim_end().to_string()
        })
        .collect()
}

/// The row of the text area that a fresh frame paints the primary cursor on.
fn cursor_screen_row(h: &mut TestHarness) -> Option<u16> {
    h.snapshot();
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    let top = editor.text_rect.expect("a painted text rect").y;
    editor.cursor_screen_cell.map(|(_, row)| row - top)
}

#[test]
fn shown_ranges_draw_in_list_order_with_real_line_numbers() {
    let (mut h, _) = twelve_lines();
    h.show_line_ranges(&[(8..10, None), (1..3, None)], None);

    assert_eq!(
        pane_rows(&mut h),
        [
            "  9  │eight",
            " 10  │nine",
            "  2  │one",
            "  3  │two",
            "",
            "",
            "",
            "",
            ""
        ]
    );
}

#[test]
fn showing_ranges_moves_the_cursors_on_hidden_rows_to_the_nearest_shown_point() {
    let offset = |row: usize, column: usize| {
        TWELVE
            .split_inclusive('\n')
            .take(row)
            .map(str::len)
            .sum::<usize>()
            + column
    };
    let landing = |start: usize, end: usize| {
        let (mut h, _) = twelve_lines();
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        let snapshot = editor.display_map.buffer_snapshot();
        editor.selections.set_single_range(
            snapshot.anchor_at(start, Bias::Left),
            snapshot.anchor_at(end, Bias::Right),
            false,
            SelectionGoal::None,
        );
        h.show_line_ranges(&[(8..10, None), (1..3, None)], None);
        editor::selection_spans(&mut h.stoat)
    };

    assert_eq!(
        [
            landing(offset(0, 0), offset(0, 1)),
            landing(offset(5, 2), offset(5, 3)),
            landing(offset(11, 0), offset(11, 1)),
            landing(offset(2, 0), offset(3, 0)),
        ],
        [
            [(offset(1, 0), offset(1, 1), false)],
            [(offset(8, 0), offset(8, 1), false)],
            [(offset(9, 4), offset(10, 0), false)],
            [(offset(2, 0), offset(3, 0), false)],
        ],
        "a hidden cursor lands on the next shown range in file order, else on the end of the \
         previous one, and a selection whose cursor shows keeps its span"
    );
}

#[test]
fn typing_inside_a_reordered_range_edits_the_real_line() {
    let (mut h, _) = reordered_twelve();
    h.type_keys("i");
    h.type_text("X");
    h.type_keys("escape");

    assert_eq!(h.focused_buffer_text(), TWELVE.replace("eight", "Xeight"));
    assert_eq!(
        pane_rows(&mut h)[..4],
        ["  9  │Xeight", " 10  │nine", "  2  │one", "  3  │two"]
    );
}

#[test]
fn undo_inside_shown_ranges_is_the_buffers_undo() {
    let (mut h, _) = reordered_twelve();
    h.type_keys("i");
    h.type_text("X");
    h.type_keys("escape u");

    assert_eq!(h.focused_buffer_text(), TWELVE);
    assert_eq!(
        pane_rows(&mut h)[..4],
        ["  9  │eight", " 10  │nine", "  2  │one", "  3  │two"]
    );
}

#[test]
fn opening_a_line_below_a_shown_range_stays_shown() {
    let (mut h, _) = reordered_twelve();
    h.type_keys("j o");
    h.type_text("y");
    h.type_keys("escape");

    assert_eq!(
        pane_rows(&mut h)[..5],
        [
            "  9  │eight",
            " 10  │nine",
            " 11  │y",
            "  2  │one",
            "  3  │two"
        ]
    );
}

/// A plain terminal writes each label seven cells into its row, over the
/// gutter's columns, with no number beside it.
#[test]
fn hidden_run_row_shows_its_label_in_cells() {
    let (mut h, _) = twelve_lines();
    h.stoat.stoatty = false;
    h.show_line_ranges(
        &[(8..10, None), (1..3, Some("lines 2-3"))],
        Some("the rest"),
    );

    assert_eq!(
        pane_rows(&mut h),
        [
            "  9  eight",
            " 10  nine",
            "       lines 2-3",
            "  2  one",
            "  3  two",
            "       the rest",
            "",
            "",
            ""
        ]
    );
}

#[test]
fn moving_down_skips_a_hidden_run_row() {
    let (mut h, _) = twelve_lines();
    h.show_line_ranges(&[(1..3, None), (8..10, Some("lines 9-10"))], None);
    h.type_keys("j j");

    assert_eq!(
        (
            focused_cursor_point(&mut h.stoat),
            cursor_screen_row(&mut h)
        ),
        (Point::new(8, 0), Some(3)),
        "the second j steps over the label row onto the range under it"
    );
}

/// A hidden-run row takes no step of a count, and neither a step across one
/// nor a step toward one at the edge moves the cursor off its column.
#[test]
fn a_count_passes_over_hidden_run_rows() {
    let land = |keys: &str| {
        let (mut h, _) = twelve_lines();
        h.show_line_ranges(
            &[(1..3, None), (8..10, Some("lines 9-10"))],
            Some("the rest"),
        );
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        place_cursor(editor, 1, 2);
        h.type_keys(keys);
        focused_cursor_point(&mut h.stoat)
    };

    assert_eq!(
        ["2 j", "3 j", "9 j", "2 j k", "9 j 2 k", "9 j j"].map(land),
        [8, 9, 9, 2, 2, 9].map(|row| Point::new(row, 2)),
    );
}

/// A plain terminal writes each row's `line:column` label right-aligned in a
/// number column four characters wider than the line digits, so a soft-wrap
/// row shows the column its text resumes at.
///
/// The column takes the gutter to nine cells, which leaves a 21-cell text area
/// and wraps at 20.
#[test]
fn line_column_gutter_shows_in_cells() {
    let mut h = TestHarness::with_size(30, 10);
    h.stoat.settings.editor_line_numbers = Some(LineNumbers::Absolute);
    h.stoat.stoatty = false;
    let path = h.write_file("wrap.txt", "alpha\nabcdefghijklmnopqrstuvwxyz\ngolf\n");
    h.open_file(&path);
    h.set_gutter_numbering(GutterNumbering::LineColumn);

    assert_eq!(
        pane_rows(&mut h),
        [
            "    1:1  alpha",
            "    2:1  abcdefghijklmnopqrst",
            "   2:21    \u{21b3} uvwxyz",
            "    3:1  golf",
            "    4:1",
            "",
            "",
            "",
            ""
        ]
    );
}

/// Under shown ranges each row's label reads its real line, and the
/// hidden-run row between two ranges takes no label and breaks the hairline.
#[test]
fn line_column_numbering_labels_shown_ranges_with_real_lines() {
    let (mut h, _) = twelve_lines();
    h.show_line_ranges(&[(8..10, None), (1..3, Some("lines 2-3"))], None);
    h.set_gutter_numbering(GutterNumbering::LineColumn);

    assert_eq!(
        pane_rows(&mut h),
        [
            "    9:1  │eight",
            "   10:1  │nine",
            "       lines 2-3",
            "    2:1  │one",
            "    3:1  │two",
            "",
            "",
            "",
            ""
        ]
    );
}

/// Under `line:column` numbering every row of a soft-wrapped line carries a
/// label of its own, so the cursor fill covers the cursor's display row alone.
#[test]
fn one_row_of_a_wrapped_line_fills_under_line_column_numbering() {
    let mut h = TestHarness::with_size(40, 10);
    let path = h.write_file(
        "wrap.txt",
        &format!("alpha\n{}\nomega\n", "word ".repeat(12)),
    );
    h.open_file(&path);
    h.set_gutter_numbering(GutterNumbering::LineColumn);
    place_cursor(
        focused_editor_mut(&mut h.stoat).expect("focused editor"),
        1,
        40,
    );
    h.snapshot();

    let fill = resolve_chrome(&h.stoat.theme)
        .cursor_line
        .expect("the shipped theme fills the cursor line");
    let text = focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .text_rect
        .expect("a painted text rect");
    let buf = h.rendered_buffer();
    let filled: Vec<usize> = (text.top()..text.bottom())
        .map(|y| {
            let cells = text.left()..text.right();
            cells.filter(|&x| buf[(x, y)].bg == fill).count()
        })
        .collect();

    let mut expected = vec![0; usize::from(text.height)];
    expected[2] = usize::from(text.width);
    assert_eq!(
        filled, expected,
        "every text cell of the cursor's row, the line's second, fills, and no other"
    );
}

#[test]
fn a_diff_view_refuses_shown_ranges() {
    let (mut h, _) = twelve_lines();
    h.show_line_ranges(&[(8..10, None)], None);
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    editor.set_diff_view(true);
    let cleared = !editor.display_map.shows_ranges();
    let before = pane_rows(&mut h);

    let shown = ShownRange {
        range: 0..5,
        label_above: None,
    };
    let took = focused_editor_mut(&mut h.stoat)
        .expect("focused editor")
        .set_shown_ranges(vec![shown], None);

    assert_eq!(
        (cleared, took, pane_rows(&mut h)),
        (true, false, before),
        "turning the diff view on clears the ranges, and it refuses new ones"
    );
}

#[test]
fn clearing_shown_ranges_keeps_the_cursor_row() {
    let (mut h, _) = twelve_lines();
    h.show_line_ranges(&[(3..5, None), (0..1, None)], None);
    h.type_keys("k");
    let before = (
        focused_cursor_point(&mut h.stoat),
        cursor_screen_row(&mut h),
    );

    h.clear_shown_ranges();

    assert_eq!(
        [
            before,
            (
                focused_cursor_point(&mut h.stoat),
                cursor_screen_row(&mut h)
            )
        ],
        [(Point::new(4, 0), Some(1)); 2],
        "the cursor on line 5 stays on the second screen row"
    );
}

/// A label above the first range takes a row of its own. A view at the top of
/// the text starts on that row, though the cursor stands on the line under it.
///
/// A scrolled view keeps the cursor's line where it stood. So does a view that
/// a label under the first range pushes down.
#[test]
fn a_label_over_the_first_range_shows_in_a_view_at_the_top() {
    let first_rows = |scroll: u32, cursor: u32, ranges: &[(Range<u32>, Option<&str>)]| {
        let (mut h, _) = twelve_lines();
        {
            let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
            let snapshot = editor.display_map.buffer_snapshot();
            let at = snapshot.rope().point_to_offset(Point::new(cursor, 0));
            editor.selections.set_single_range(
                snapshot.anchor_at(at, Bias::Left),
                snapshot.anchor_at(at + 1, Bias::Right),
                false,
                SelectionGoal::None,
            );
            editor.scroll_row = scroll;
        }
        h.show_line_ranges(ranges, None);
        pane_rows(&mut h)[..2].to_vec()
    };
    let label = Some("label");

    assert_eq!(
        [
            first_rows(0, 0, &[(2..12, label)]),
            first_rows(2, 2, &[(2..12, label)]),
            first_rows(0, 5, &[(0..2, label), (2..12, label)]),
            first_rows(0, 5, &[(0..2, None), (2..12, label)]),
        ],
        [
            ["       label", "  3  │two"],
            ["  3  │two", "  4  │three"],
            ["  2  │one", "       label"],
            ["  2  │one", "       label"],
        ],
    );
}

/// A painted diff view, twelve rows high, of the lines `l1` to `l40`, whose
/// base has the lines `r1` to `r<removed>` ahead of them.
fn removed_at_the_top(removed: u32) -> TestHarness {
    let text: String = (1..=40).map(|n| format!("l{n}\n")).collect();
    let gone: String = (1..=removed).map(|n| format!("r{n}\n")).collect();
    let mut h = TestHarness::with_size(40, 13);
    h.stage_review_scenario("/repo", &[("s.txt", &format!("{gone}{text}"), &text)]);
    h.open_file(&PathBuf::from("/repo/s.txt"));
    h.stoat.toggle_diff_view();
    h.settle();
    h.snapshot();
    h
}

/// No cursor goes to the rows of lines removed at the top of a file, so a move
/// to the first line brings them into view itself. It shows as many as fit with
/// the cursor clear of the bottom edge. `g g` does so from the first line too.
///
/// A step to the first line inside the view's margins moves no row.
#[test]
fn a_move_to_the_first_line_shows_the_lines_removed_above_it() {
    let view = |removed: u32, scroll: u32, cursor: u32, keys: &str| {
        let mut h = removed_at_the_top(removed);
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        movement::set_cursor_row(editor, cursor);
        editor.scroll_row = scroll;
        h.type_keys(keys);

        let (cursor, screen_row) = (
            focused_cursor_point(&mut h.stoat).row,
            cursor_screen_row(&mut h),
        );
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        let first = editor
            .display_map
            .snapshot()
            .display_line(editor.scroll_row);
        (first, cursor, screen_row)
    };
    let at = |text: &str, screen_row| (text.to_string(), 0, Some(screen_row));

    assert_eq!(
        ["g g", "1 G", "v g g"].map(|keys| view(3, 20, 25, keys)),
        [at("r1", 3), at("r1", 3), at("r1", 3)],
    );
    assert_eq!(
        [
            view(20, 30, 20, "g g"),
            view(20, 18, 1, "k"),
            view(20, 17, 0, "g g"),
            view(20, 0, 0, "g g"),
            view(20, 14, 1, "k"),
        ],
        [
            at("r13", 8),
            at("r13", 8),
            at("r13", 8),
            at("r13", 8),
            at("r15", 6),
        ],
    );
}

/// A press on the row of a line removed at the top of a file puts the cursor at
/// the start of the first line, the nearest text to it.
#[test]
fn a_press_on_a_line_removed_at_the_top_goes_to_the_first_line() {
    let mut h = removed_at_the_top(3);
    let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
    let text = editor.text_rect.expect("a painted text rect");
    let pressed = [0, 2, 3, 4].map(|row| {
        h.stoat.update(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            text.x + 1,
            text.y + row,
        ));
        focused_cursor_point(&mut h.stoat)
    });
    assert_eq!(
        pressed,
        [(0, 0), (0, 0), (0, 1), (1, 1)].map(|(row, column)| Point::new(row, column))
    );
}

/// A row of a line removed at the top of a file has no text above it to take a
/// cursor. A motion that ends on one goes to the first line, on the column it
/// carries, as it does in a file with no such rows.
#[test]
fn a_scroll_onto_the_lines_removed_at_the_top_keeps_the_column() {
    let after = |row: u32, scroll: u32, motion: fn(&mut Stoat)| {
        let mut h = removed_at_the_top(20);
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        place_cursor(editor, row, 1);
        editor.scroll_row = scroll;
        motion(&mut h.stoat);
        focused_cursor_point(&mut h.stoat)
    };
    let half_page_up = |stoat: &mut Stoat| {
        page_motion(stoat, PageDir::Up, true);
    };
    let wheel = |stoat: &mut Stoat| {
        clamp_cursor_to_view(focused_editor_mut(stoat).expect("focused editor"), 3);
    };

    assert_eq!(
        [
            after(0, 12, half_page_up),
            after(3, 15, half_page_up),
            after(3, 0, wheel),
        ],
        [Point::new(0, 1); 3],
    );
}

/// A diff brings rows above the cursor's line and takes them away as its view
/// opens and closes, and as an edit changes it. So does a window that gets room
/// for two columns, which show a replaced line beside its replacement. The
/// scroll stays, and a line that leaves the view that way comes back on the row
/// it had.
///
/// No text stands above the first line of a file. A view at the top of the file
/// lets that line down, so the lines removed above it show. A view too short
/// for all of them puts the line in its middle.
///
/// A view that loses the line's row to a shorter window shows it on its last
/// row.
#[test]
fn a_diff_that_moves_its_rows_keeps_the_cursors_line_in_view() {
    type Step = fn(&mut TestHarness);
    let flip: Step = |h| {
        h.type_keys("Escape");
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.set_diff_view(!editor.diff_view);
    };
    let [narrow, wide]: [Step; 2] = [
        |h| {
            h.type_keys("Escape");
            h.resize(60, 13);
        },
        |h| {
            h.type_keys("Escape");
            h.resize(130, 13);
        },
    ];
    let [short, tall]: [Step; 2] = [|h| h.resize(60, 8), |h| h.resize(60, 13)];

    let cut: Step = |h| h.type_keys("2 0 x d");
    let cut_ahead_of_a_page: Step = |h| {
        edit_ahead(h, "2 0 x d");
        h.type_keys("ctrl-d");
    };
    let cut_ahead_of_a_press: Step = |h| {
        edit_ahead(h, "2 0 x d 5 k");
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        let text = editor.text_rect.expect("a painted text rect");
        let press = MouseEventKind::Down(MouseButton::Left);
        h.stoat.update(mouse_event(press, text.x, text.y + 10));
    };
    let cut_ahead_of_a_scroll: Step = |h| {
        edit_ahead(h, "2 0 x d");
        dispatch(&mut h.stoat, &stoat_action::ScrollUp);
    };
    let insert_beside_the_focus: Step = |h| {
        let (_, buffer_id) = h.stoat.focused_editor_ids().expect("focused editor");
        let ws = h.stoat.active_workspace_mut();
        let buffer = ws.buffers.get(buffer_id).expect("an open buffer");
        let beside = ws.panes.split(Axis::Vertical);
        ws.panes.pane_mut(beside).view = View::Label("beside".into());

        for count in [2, 20] {
            let lines = "n\n".repeat(count);
            buffer.write().expect("poisoned").edit(0..0, &lines);
            h.snapshot();
        }
        h.stoat.active_workspace_mut().panes.close(beside);
    };

    let lines = |prefix: &str, count: u32| -> String {
        (1..=count).map(|n| format!("{prefix}{n}\n")).collect()
    };
    let views = |removed: u32, added: u32, row: u32, scroll: u32, steps: &[Step]| {
        let [base, text] = [("r", removed), ("n", added)]
            .map(|(prefix, count)| lines(prefix, count) + &lines("l", 60) + prefix);
        let mut h = TestHarness::with_size(60, 13);
        h.stoat.set_diff_warm_auto(true);
        h.stage_review_scenario("/repo", &[("s.txt", &base, &text)]);
        h.open_file(&PathBuf::from("/repo/s.txt"));
        h.settle_diff_jobs();

        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        movement::set_cursor_row(editor, row);
        editor.scroll_row = scroll;
        h.snapshot();
        let view = |step: &Step| {
            step(&mut h);
            h.settle_diff_jobs();
            let screen_row = cursor_screen_row(&mut h);
            (h.editor_scroll_rows()[0], screen_row)
        };
        steps.iter().map(view).collect::<Vec<_>>()
    };
    let at = |views: &[(u32, u16)]| -> Vec<_> {
        let view = |&(scroll, screen_row)| (scroll, Some(screen_row));
        views.iter().map(view).collect()
    };

    assert_eq!(
        [
            views(3, 0, 0, 0, &[flip, flip]),
            views(20, 0, 0, 0, &[flip, flip]),
            views(3, 0, 5, 0, &[flip, flip]),
            views(3, 0, 11, 0, &[flip, flip]),
            views(20, 0, 5, 0, &[flip, flip]),
        ],
        [
            at(&[(0, 3), (0, 0)]),
            at(&[(14, 6), (0, 0)]),
            at(&[(0, 8), (0, 5)]),
            at(&[(3, 11), (3, 8)]),
            at(&[(20, 5), (0, 5)]),
        ],
        "removed lines should show as the diff opens and hide as it closes",
    );
    assert_eq!(
        [
            views(20, 20, 0, 0, &[flip, wide, narrow]),
            views(20, 20, 25, 22, &[flip, wide, narrow]),
        ],
        [
            at(&[(14, 6), (0, 0), (14, 6)]),
            at(&[(42, 3), (22, 3), (42, 3)]),
        ],
        "replaced lines should move beside their replacements in a wide window",
    );
    assert_eq!(
        [
            views(0, 0, 0, 0, &[flip, cut]),
            views(8, 0, 0, 0, &[flip, cut]),
            views(0, 0, 10, 7, &[flip, cut]),
        ],
        [
            at(&[(0, 0), (14, 6)]),
            at(&[(0, 8), (20, 8)]),
            at(&[(7, 3), (27, 3)]),
        ],
        "twenty lines cut in the diff should show as removed",
    );
    assert_eq!(
        [
            cut_ahead_of_a_page,
            cut_ahead_of_a_press,
            cut_ahead_of_a_scroll,
        ]
        .map(|step| views(0, 0, 10, 7, &[flip, step])),
        [
            at(&[(7, 3), (33, 3)]),
            at(&[(7, 3), (22, 10)]),
            at(&[(7, 3), (26, 4)]),
        ],
        "an input should keep the row that it leaves the line on",
    );
    assert_eq!(
        views(0, 0, 10, 7, &[flip, insert_beside_the_focus]),
        at(&[(7, 3), (27, 5)]),
        "a view without the focus should keep the row of its last paint",
    );
    assert_eq!(
        views(20, 0, 25, 14, &[flip, short, tall]),
        at(&[(34, 11), (39, 6), (34, 11)]),
        "the line should stand on the last of seven rows",
    );
}

/// Type `keys` that edit the focused file, and leave the hunks of the edit to
/// land in the frame of the next input.
fn edit_ahead(h: &mut TestHarness, keys: &str) {
    h.type_keys(keys);
    h.advance_clock(DIFF_SETTLE * 2);
    h.stoat.drive_background();
    h.run_until_parked();
}

/// Ranges that go on under the last one that shows move no row in view, so the view stays
/// where the reader has it, also while it glides there. Any other change holds the cursor's
/// row in its place.
#[test]
fn ranges_added_under_the_last_one_leave_the_view() {
    let shown = |ranges: &[(Range<u32>, Option<&str>)]| {
        let (mut h, _) = twelve_lines();
        h.show_line_ranges(&[(0..4, Some("lead")), (5..6, None)], Some("tail"));
        let editor = focused_editor_mut(&mut h.stoat).expect("focused editor");
        editor.scroll_row = 3;
        editor.scroll_frac = 0.5;
        editor.scroll_glide = ScrollGlide::Wheel;
        editor.held_screen_row = None;

        let snapshot = editor.display_map.buffer_snapshot();
        let at = |row| snapshot.rope().point_to_offset(Point::new(row, 0));
        let ranges = ranges.iter().map(|(rows, label)| ShownRange {
            range: at(rows.start)..at(rows.end),
            label_above: label.map(Arc::from),
        });
        editor.set_shown_ranges(ranges.collect(), Some("tail".into()));
        let glide = editor.scroll_glide;
        (editor.scroll_frac, glide, editor.held_screen_row)
    };

    let [lead, label] = ["lead", "label"].map(Some);
    let (kept, landed) = (
        (0.5, ScrollGlide::Wheel, None),
        (0.0, ScrollGlide::None, Some(0)),
    );
    assert_eq!(
        [
            shown(&[(0..4, lead), (5..6, None), (8..10, label)]),
            shown(&[(0..4, lead), (5..6, None)]),
            shown(&[(0..4, lead)]),
            shown(&[(0..3, lead), (5..6, None)]),
            shown(&[(0..4, lead), (5..7, None)]),
            shown(&[(0..4, None), (5..6, None)]),
        ],
        [kept, kept, landed, landed, landed, landed],
    );
}

#[test]
fn write_saves_the_whole_buffer_under_shown_ranges() {
    let (mut h, path) = reordered_twelve();
    h.type_keys("i");
    h.type_text("X");
    h.type_keys("escape");
    h.type_text(":w");
    h.type_keys("enter");
    h.settle();

    let mut on_disk = Vec::new();
    h.fake_fs()
        .read(&path, &mut on_disk)
        .expect("file readable");
    assert_eq!(
        String::from_utf8(on_disk),
        Ok(TWELVE.replace("eight", "Xeight"))
    );
}
