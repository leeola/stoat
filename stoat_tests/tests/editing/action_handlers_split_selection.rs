use crossterm::event::{Event, KeyCode};
use std::sync::Arc;
use stoat::{
    EventLoop,
    action_handlers::{dispatch, search},
    app::UpdateEffect,
    editor_state::ScrollGlide,
    search_state,
    test_harness::{TestHarness, editor, keys},
};
use stoat_action as action;
use stoat_action::Action;

fn select_range(h: &mut TestHarness, start: usize, end: usize) {
    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("editor");
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    let start_anchor = buf_snap.anchor_at(start, stoat_text::Bias::Right);
    let end_anchor = buf_snap.anchor_at(end, stoat_text::Bias::Right);
    editor
        .selections
        .transform(buf_snap, |s| stoat_text::Selection {
            id: s.id,
            start: start_anchor,
            end: end_anchor,
            reversed: false,
            goal: stoat_text::SelectionGoal::None,
        });
}

#[test]
fn open_creates_input_modal_in_prompt_mode() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc 123 def");
    assert_eq!(
        dispatch(&mut h.stoat, &action::SplitSelection),
        UpdateEffect::Redraw
    );
    assert!(h.stoat.split_selection_input.is_some());
    assert_eq!(h.stoat.focused_mode(), "insert");
}

/// The bar reads back the typed pattern behind a `select:` label, the way it
/// reads back a search query behind `/`.
#[test]
fn the_select_prompt_shows_the_typed_pattern() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("foo bar");
    dispatch(&mut h.stoat, &action::SelectRegex);
    h.type_text("fo");

    let prompt = search_state::prompt_display(&mut h.stoat).expect("the prompt is open");
    h.snapshot();
    assert_eq!(
        (
            prompt.label,
            prompt.text.as_str(),
            prompt.cursor,
            h.rendered_text().contains("select:fo"),
        ),
        ("select:", "fo", 2, true),
        "the prompt names the kind, the text, and the caret, and the bar paints them",
    );
}

#[test]
fn the_split_prompt_is_labeled_split() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("foo bar");
    dispatch(&mut h.stoat, &action::SplitSelection);

    assert_eq!(
        search_state::prompt_display(&mut h.stoat).map(|prompt| prompt.label),
        Some("split:"),
    );
}

/// The pane editor's selection ranges, as `(start, end)` byte offsets.
///
/// The focused editor is the prompt's own while it is open, so
/// `editor::selection_spans` reads the wrong one here.
fn pane_spans(h: &mut TestHarness) -> Vec<(usize, usize)> {
    let editor = search::pane_editor(&mut h.stoat).expect("pane holds an editor");
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    editor
        .selections
        .all_anchors()
        .iter()
        .map(|sel| {
            (
                buf_snap.resolve_anchor(&sel.start),
                buf_snap.resolve_anchor(&sel.end),
            )
        })
        .collect()
}

/// Types into the open prompt and runs the preview a frame runs.
fn preview(h: &mut TestHarness, text: &str) {
    h.type_text(text);
    stoat::action_handlers::split_selection::sync_regex_preview(&mut h.stoat);
}

/// `text` selected whole, with the regex prompt `action` opens over it.
fn prompt_over(text: &str, action: &dyn Action) -> TestHarness {
    let mut h = TestHarness::default();
    h.seed_focused_buffer(text);
    select_range(&mut h, 0, text.len());
    dispatch(&mut h.stoat, action);
    h
}

#[test]
fn typing_a_select_pattern_previews_its_matches() {
    let mut h = prompt_over("foo bar foo", &action::SelectRegex);
    preview(&mut h, "foo");
    assert_eq!(pane_spans(&mut h), [(0, 3), (8, 11)]);
}

/// Each sync starts from the origin rather than from the last preview, so
/// `foo` finds the matches that the `fo` preview cut short, and backspace
/// walks the preview back.
#[test]
fn each_keystroke_previews_from_the_origin() {
    let mut h = prompt_over("foo bar foo", &action::SelectRegex);
    preview(&mut h, "fo");
    let fo = pane_spans(&mut h);
    preview(&mut h, "o");
    let foo = pane_spans(&mut h);
    h.type_keys("backspace");
    stoat::action_handlers::split_selection::sync_regex_preview(&mut h.stoat);

    assert_eq!(
        [fo, foo, pane_spans(&mut h)],
        [
            vec![(0, 2), (8, 10)],
            vec![(0, 3), (8, 11)],
            vec![(0, 2), (8, 10)]
        ],
    );
}

/// A pattern that does not compile yet is an ordinary state mid-typing, so
/// the preview goes back to the origin and says nothing.
#[test]
fn a_partial_pattern_keeps_the_origin_silently() {
    let mut h = prompt_over("foo bar foo", &action::SelectRegex);
    preview(&mut h, "fo");
    preview(&mut h, "[");
    assert_eq!(
        (pane_spans(&mut h), h.stoat.pending_message.as_deref()),
        (vec![(0, 11)], None),
    );
}

#[test]
fn a_pattern_matching_nothing_keeps_the_origin_silently() {
    let mut h = prompt_over("foo bar foo", &action::SelectRegex);
    preview(&mut h, "foo");
    preview(&mut h, "zzz");
    assert_eq!(
        (pane_spans(&mut h), h.stoat.pending_message.as_deref()),
        (vec![(0, 11)], None),
    );
}

/// A key whose pattern is empty or does not compile leaves the selection set
/// as it stood when the origin is in place already, so the pane replays. A
/// failing key after a preview puts the origin back.
#[test]
fn a_failing_pattern_over_the_origin_keeps_the_selection_set() {
    let mut h = prompt_over("foo bar foo", &action::SelectRegex);
    let identity = |h: &mut TestHarness| {
        search::pane_editor(&mut h.stoat)
            .expect("pane holds an editor")
            .selections
            .identity()
    };

    let mut identities = vec![identity(&mut h)];
    preview(&mut h, "(");
    identities.push(identity(&mut h));
    h.type_keys("backspace");
    stoat::action_handlers::split_selection::sync_regex_preview(&mut h.stoat);
    identities.push(identity(&mut h));
    for text in ["foo", "[", "["] {
        preview(&mut h, text);
        identities.push(identity(&mut h));
    }

    let kept: Vec<bool> = identities
        .windows(2)
        .map(|pair| pair[0] == pair[1])
        .collect();
    assert_eq!(
        (kept, pane_spans(&mut h)),
        (vec![true, true, false, false, true], vec![(0, 11)]),
        "`(` and the empty pattern keep the open set, `foo` and `foo[` each \
         install one, and `foo[[` keeps the restored origin",
    );
}

/// A Backspace back to a pattern installs the very set that pattern showed,
/// so the preview scans nothing.
#[test]
fn a_pattern_shown_before_installs_the_set_it_showed() {
    let mut h = prompt_over("foo bar foo", &action::SelectRegex);
    let installed = |h: &mut TestHarness| {
        search::pane_editor(&mut h.stoat)
            .expect("pane holds an editor")
            .selections
            .shared_anchors()
    };
    preview(&mut h, "fo");
    let fo = installed(&mut h);
    preview(&mut h, "o");
    h.type_keys("backspace");
    stoat::action_handlers::split_selection::sync_regex_preview(&mut h.stoat);

    assert_eq!(
        (Arc::ptr_eq(&installed(&mut h), &fo), pane_spans(&mut h)),
        (true, vec![(0, 2), (8, 10)]),
        "the Backspace back to `fo` installs the set `fo` showed",
    );
}

/// An edit while the prompt is open makes a return to a pattern scan
/// again, since the edit changes what the pattern matches.
#[test]
fn an_edit_scans_a_shown_pattern_again() {
    let mut h = prompt_over("foo bar foo", &action::SelectRegex);
    preview(&mut h, "fo");
    preview(&mut h, "o");
    let buffer_id = search::pane_editor(&mut h.stoat)
        .expect("pane holds an editor")
        .buffer_id;
    h.stoat
        .active_workspace()
        .buffers
        .get(buffer_id)
        .expect("buffer exists")
        .write()
        .expect("buffer poisoned")
        .edit(4..4, "fo ");
    h.type_keys("backspace");
    stoat::action_handlers::split_selection::sync_regex_preview(&mut h.stoat);

    assert_eq!(
        pane_spans(&mut h),
        vec![(0, 2), (4, 6), (11, 13)],
        "`fo` finds the match the edit inserted inside the selection",
    );
}

#[test]
fn escape_after_a_preview_restores_the_origin() {
    let mut h = prompt_over("foo bar foo", &action::SelectRegex);
    preview(&mut h, "foo");
    h.type_keys("escape");
    assert_eq!(
        (h.stoat.split_selection_input.is_some(), pane_spans(&mut h)),
        (false, vec![(0, 11)]),
    );
}

#[test]
fn enter_keeps_the_preview_landing() {
    let mut h = prompt_over("foo bar foo", &action::SelectRegex);
    preview(&mut h, "foo");
    let previewed = pane_spans(&mut h);
    h.type_keys("enter");
    assert_eq!(
        (
            h.stoat.split_selection_input.is_some(),
            previewed,
            pane_spans(&mut h)
        ),
        (false, vec![(0, 3), (8, 11)], vec![(0, 3), (8, 11)]),
    );
}

/// Keys typed faster than a frame reach Enter before their preview does,
/// so Enter applies the whole pattern from the origin. Over the stale `fo`
/// preview it finds no `foo` and selects nothing.
///
/// The keys go through `update` alone, which runs no frame and so no sync.
#[test]
fn enter_ahead_of_the_preview_applies_the_whole_pattern() {
    let mut h = prompt_over("foo bar foo", &action::SelectRegex);
    preview(&mut h, "fo");
    h.stoat.update(Event::Key(keys::key(KeyCode::Char('o'))));
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    assert_eq!(
        (pane_spans(&mut h), h.stoat.pending_message.as_deref()),
        (vec![(0, 3), (8, 11)], None),
    );
}

#[test]
fn typing_a_split_pattern_previews_the_pieces() {
    let mut h = prompt_over("abc 123 def", &action::SplitSelection);
    preview(&mut h, "\\d+");
    assert_eq!(pane_spans(&mut h), [(0, 4), (7, 11)]);
}

/// A hundred `line N` rows with `needle` on row 80, selected whole, with
/// the select prompt open over them.
fn needle_prompt() -> TestHarness {
    let text: String = (0..100)
        .map(|row| match row {
            80 => "needle\n".to_string(),
            _ => format!("line {row}\n"),
        })
        .collect();
    prompt_over(&text, &action::SelectRegex)
}

/// The pane editor's view, as `(scroll_row, scroll_offset, scroll_glide)`.
fn pane_view(h: &mut TestHarness) -> (u32, f32, ScrollGlide) {
    let editor = search::pane_editor(&mut h.stoat).expect("pane holds an editor");
    (editor.scroll_row, editor.scroll_offset, editor.scroll_glide)
}

/// Finish the pane editor's glide the way the run loop's animation does,
/// and return the view it rests at.
fn finish_glide(h: &mut TestHarness) -> (u32, f32, ScrollGlide) {
    let editor = search::pane_editor(&mut h.stoat).expect("pane holds an editor");
    editor.scroll_offset = editor.scroll_row as f32;
    editor.scroll_glide = ScrollGlide::None;
    pane_view(h)
}

/// The preview follows its primary below the view. After that, neither a
/// keystroke that keeps the match nor Enter moves the view.
///
/// The frame runs the sync from `drive_background`, which this test calls in
/// place of the sync to cover that path.
#[test]
fn a_preview_scrolls_to_its_match_and_enter_keeps_it() {
    let mut h = needle_prompt();
    h.type_text("need");
    h.stoat.drive_background();
    let landed = finish_glide(&mut h);

    h.type_text("le");
    h.stoat.drive_background();
    let typed = pane_view(&mut h);
    h.type_keys("enter");
    assert_eq!(
        (landed.0 > 0, typed, pane_view(&mut h)),
        (true, landed, landed),
        "the preview scrolled to the match, and the next key and Enter kept that view",
    );
}

/// A pattern that stops selecting anything glides the view back to where
/// the prompt opened, along with the selections.
#[test]
fn a_pattern_that_stops_matching_glides_the_view_back() {
    let mut h = needle_prompt();
    preview(&mut h, "needle");
    let landed = finish_glide(&mut h);
    preview(&mut h, "x");
    assert_eq!(
        (landed.0 > 0, pane_view(&mut h)),
        (true, (0, landed.0 as f32, ScrollGlide::Page)),
        "the view glides from the landing back to the origin row",
    );
}

#[test]
fn submit_splits_selection_on_regex() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc 123 def");
    select_range(&mut h, 0, 11);
    dispatch(&mut h.stoat, &action::SplitSelection);
    h.type_text("\\d+");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    let spans = editor::selection_spans(&mut h.stoat);
    assert_eq!(spans, vec![(0, 4, false), (7, 11, false)]);
}

/// The selections after `pattern` goes through the prompt `opener` opens
/// over the whole of `abc 123 def`, and a jump back follows.
fn submit_then_jump_back(opener: &dyn Action, pattern: &str) -> Vec<(usize, usize, bool)> {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc 123 def");
    select_range(&mut h, 0, 11);
    dispatch(&mut h.stoat, opener);
    h.type_text(pattern);
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    dispatch(&mut h.stoat, &action::JumpBackward);
    editor::selection_spans(&mut h.stoat)
}

/// Enter records the selection the prompt opened over, so a jump back
/// returns to it, as Helix's regex prompt does.
#[test]
fn split_submit_records_the_origin_on_the_jumplist() {
    assert_eq!(
        submit_then_jump_back(&action::SplitSelection, "\\d+"),
        vec![(0, 11, false)],
    );
}

#[test]
fn select_regex_submit_records_the_origin_on_the_jumplist() {
    assert_eq!(
        submit_then_jump_back(&action::SelectRegex, "\\d+"),
        vec![(0, 11, false)],
    );
}

/// A select that finds nothing still records the origin, since the push
/// rides on the pattern compiling rather than on a match.
#[test]
fn select_regex_with_no_match_still_records_the_origin() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc 123 def");
    select_range(&mut h, 0, 11);
    let before = h.jumplist_len();
    dispatch(&mut h.stoat, &action::SelectRegex);
    h.type_text("zzz");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    assert_eq!(h.jumplist_len(), before + 1);
}

/// Splitting on adjacent separators leaves a cursor between them.
///
/// The gap between two touching matches is a position the user split at as
/// much as any other, so it becomes a cursor rather than vanishing. Dropping
/// it loses a piece the split asked for.
#[test]
fn splitting_on_adjacent_matches_leaves_a_cursor_between_them() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("a,,b");
    select_range(&mut h, 0, 4);
    dispatch(&mut h.stoat, &action::SplitSelection);
    h.type_text(",");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    assert_eq!(
        editor::selection_spans(&mut h.stoat),
        vec![(0, 1, false), (2, 3, false), (3, 4, false)],
        "the two letters, and a cursor for the gap between the commas",
    );
}

/// A pattern matching the empty string selects each position it names.
///
/// Every empty match picks out somewhere inside the selection, and each
/// becomes a cursor there. The one exception is a match on the selection's
/// own end, which sits outside what was searched.
#[test]
fn selecting_an_empty_matching_pattern_lands_a_cursor_per_position() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc");
    select_range(&mut h, 0, 3);
    dispatch(&mut h.stoat, &action::SelectRegex);
    h.type_text("o*");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    assert_eq!(
        editor::selection_spans(&mut h.stoat),
        vec![(0, 1, false), (1, 2, false), (2, 3, false)],
        "one cursor per position, the match on the end excluded",
    );
}

/// An empty line is a line, so splitting on newlines leaves a cursor on it.
#[test]
fn splitting_on_newlines_keeps_a_cursor_on_an_empty_line() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("a\n\nb");
    select_range(&mut h, 0, 4);
    dispatch(&mut h.stoat, &action::SplitSelectionOnNewline);
    assert_eq!(
        editor::selection_spans(&mut h.stoat),
        vec![(0, 1, false), (2, 3, false), (3, 4, false)],
        "the two letters, and a cursor for the line between them",
    );
}

/// Selecting drops the selections that matched nothing, so what is left is
/// the matches and only the matches.
///
/// Keeping them would leave a cursor sitting where the user searched and
/// found nothing, which reads as a match that is not one.
#[test]
fn selecting_drops_the_selections_that_matched_nothing() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc xyz");
    select_range(&mut h, 0, 3);
    add_range(&mut h, 4, 7);

    dispatch(&mut h.stoat, &action::SelectRegex);
    h.type_text("b");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    assert_eq!(
        editor::selection_spans(&mut h.stoat),
        vec![(1, 2, false)],
        "only the selection that matched survives",
    );
}

/// Add a further selection, which mints its own id.
fn add_range(h: &mut TestHarness, start: usize, end: usize) {
    let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("editor");
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    editor.selections.extend_with_fresh_ids(
        vec![stoat_text::Selection {
            id: 0,
            start: buf_snap.anchor_at(start, stoat_text::Bias::Right),
            end: buf_snap.anchor_at(end, stoat_text::Bias::Right),
            reversed: false,
            goal: stoat_text::SelectionGoal::None,
        }],
        buf_snap,
    );
}

#[test]
fn submit_with_no_match_keeps_selection() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc def");
    select_range(&mut h, 0, 7);
    dispatch(&mut h.stoat, &action::SplitSelection);
    h.type_text("\\d+");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    let spans = editor::selection_spans(&mut h.stoat);
    assert_eq!(spans, vec![(0, 7, false)]);
}

#[test]
fn submit_with_no_match_passes_through() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc");
    dispatch(&mut h.stoat, &action::SplitSelection);
    h.type_text("\\d+");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    let spans = editor::selection_spans(&mut h.stoat);
    assert_eq!(spans, vec![(0, 1, false)]);
}

#[test]
fn submit_with_invalid_regex_keeps_selection() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc 123 def");
    select_range(&mut h, 0, 11);
    dispatch(&mut h.stoat, &action::SplitSelection);
    h.type_text("[unclosed");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    let spans = editor::selection_spans(&mut h.stoat);
    assert_eq!(spans, vec![(0, 11, false)]);
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("invalid regex: [unclosed"),
        "the pattern that failed is quoted back",
    );
}

#[test]
fn empty_submit_keeps_selection() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc 123 def");
    select_range(&mut h, 0, 11);
    dispatch(&mut h.stoat, &action::SplitSelection);
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    let spans = editor::selection_spans(&mut h.stoat);
    assert_eq!(spans, vec![(0, 11, false)]);
    assert!(h.stoat.split_selection_input.is_none());
}

#[test]
fn escape_cancels_input() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc 123 def");
    select_range(&mut h, 0, 11);
    dispatch(&mut h.stoat, &action::SplitSelection);
    h.stoat.update(Event::Key(keys::key(KeyCode::Esc)));
    let spans = editor::selection_spans(&mut h.stoat);
    assert_eq!(spans, vec![(0, 11, false)]);
    assert!(h.stoat.split_selection_input.is_none());
    assert_eq!(h.stoat.focused_mode(), "normal");
}

#[test]
fn select_regex_selects_every_match() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("foo bar foo");
    select_range(&mut h, 0, 11);
    dispatch(&mut h.stoat, &action::SelectRegex);
    h.type_text("foo");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    let spans = editor::selection_spans(&mut h.stoat);
    assert_eq!(spans, vec![(0, 3, false), (8, 11, false)]);
}

/// The first match is the primary, so keeping the primary keeps the front.
///
/// The collection reads the primary off the highest id and the producer
/// mints ascending. Without the hand-off the last match wins, which leaves
/// the next single-selection action working at the far end of what the user
/// searched.
#[test]
fn selecting_leaves_the_primary_on_the_first_match() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("foo bar foo");
    select_range(&mut h, 0, 11);
    dispatch(&mut h.stoat, &action::SelectRegex);
    h.type_text("foo");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));

    dispatch(&mut h.stoat, &action::KeepPrimarySelection);
    assert_eq!(
        editor::selection_spans(&mut h.stoat),
        vec![(0, 3, false)],
        "the front match survives, not the last",
    );
}

/// A split hands the primary to its first piece too.
#[test]
fn splitting_leaves_the_primary_on_the_first_piece() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("foo,bar,baz");
    select_range(&mut h, 0, 11);
    dispatch(&mut h.stoat, &action::SplitSelection);
    h.type_text(",");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));

    dispatch(&mut h.stoat, &action::KeepPrimarySelection);
    assert_eq!(
        editor::selection_spans(&mut h.stoat),
        vec![(0, 3, false)],
        "the first piece survives",
    );
}

/// A split keeps a zero-width selection as it was, its goal included, and
/// splits the others.
#[test]
fn splitting_keeps_a_zero_width_selection_as_it_was() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("a,b");
    select_range(&mut h, 0, 2);
    {
        let editor = stoat::app::focused_editor_mut(&mut h.stoat).expect("editor");
        let snapshot = editor.display_map.snapshot();
        let buf_snap = snapshot.buffer_snapshot();
        let at_end = buf_snap.anchor_at(3, stoat_text::Bias::Right);
        let cursor = stoat_text::Selection {
            id: 0,
            start: at_end,
            end: at_end,
            reversed: false,
            goal: stoat_text::SelectionGoal::Column(4),
        };
        editor
            .selections
            .extend_with_fresh_ids(vec![cursor], buf_snap);
    }
    dispatch(&mut h.stoat, &action::SplitSelection);
    h.type_text(",");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));

    let goals: Vec<stoat_text::SelectionGoal> = stoat::app::focused_editor_mut(&mut h.stoat)
        .expect("editor")
        .selections
        .all_anchors()
        .iter()
        .map(|sel| sel.goal)
        .collect();
    assert_eq!(
        (editor::selection_spans(&mut h.stoat), goals),
        (
            vec![(0, 1, false), (3, 3, false)],
            vec![
                stoat_text::SelectionGoal::None,
                stoat_text::SelectionGoal::Column(4)
            ]
        ),
        "the first selection splits at the comma, and the cursor at the end keeps its goal",
    );
}

#[test]
fn select_regex_no_match_keeps_selection_and_messages() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abc def");
    select_range(&mut h, 0, 7);
    dispatch(&mut h.stoat, &action::SelectRegex);
    h.type_text("\\d+");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    let spans = editor::selection_spans(&mut h.stoat);
    assert_eq!(spans, vec![(0, 7, false)]);
    assert_eq!(h.stoat.pending_message.as_deref(), Some("nothing selected"));
}

/// A selection is matched where it sits in the buffer, so `^` asks whether
/// a line really starts there.
///
/// Matching it as a detached string makes the selection's own start count
/// as a line start, and an anchor then means something different depending
/// on where the user happened to cut. The search is bounded to the range
/// with the rest of the buffer still around it.
#[test]
fn an_anchor_does_not_match_part_way_along_a_line() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abcdef\n");
    select_range(&mut h, 3, 6);

    dispatch(&mut h.stoat, &action::SelectRegex);
    h.type_text("^d");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));

    assert_eq!(
        editor::selection_spans(&mut h.stoat),
        vec![(3, 6, false)],
        "no line starts at the selection, so nothing matched"
    );
    assert_eq!(h.stoat.pending_message.as_deref(), Some("nothing selected"));
}

/// A word boundary at the selection's edge consults the character outside
/// it, which is the other half of matching in place.
#[test]
fn a_word_boundary_sees_the_character_before_the_selection() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("abcdef ghi\n");
    select_range(&mut h, 3, 10);

    dispatch(&mut h.stoat, &action::SelectRegex);
    h.type_text("\\bdef");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));

    assert_eq!(
        editor::selection_spans(&mut h.stoat),
        vec![(3, 10, false)],
        "the c before the cut is a word character, so no boundary sits there"
    );
    assert_eq!(h.stoat.pending_message.as_deref(), Some("nothing selected"));
}

#[test]
fn select_regex_invalid_regex_keeps_selection() {
    let mut h = TestHarness::default();
    h.seed_focused_buffer("foo bar foo");
    select_range(&mut h, 0, 11);
    dispatch(&mut h.stoat, &action::SelectRegex);
    h.type_text("[unclosed");
    h.stoat.update(Event::Key(keys::key(KeyCode::Enter)));
    let spans = editor::selection_spans(&mut h.stoat);
    assert_eq!(spans, vec![(0, 11, false)]);
    assert_eq!(
        h.stoat.pending_message.as_deref(),
        Some("invalid regex: [unclosed"),
        "the pattern that failed is quoted back",
    );
}
