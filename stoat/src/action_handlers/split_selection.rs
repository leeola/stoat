use crate::{
    action_handlers::search,
    app::{Stoat, UpdateEffect},
    editor_state::EditorState,
    editor_view,
    fold_reveal::PeekedFolds,
    input_view::{InputView, SubmitTarget},
    jumplist,
    search_state::{self, CursorRegex, RegexSelectKind, ShownPreview, SplitSelectionInputState},
};
use std::{collections::VecDeque, mem, sync::Arc};
use stoat_text::{Anchor, Bias, Rope, next_char_boundary};

/// The most previews a prompt keeps for a return to their pattern.
///
/// Each one holds a selection per match, so a prompt typed through a long
/// pattern keeps the latest few rather than every one.
const SHOWN_PREVIEWS: usize = 8;

pub(super) fn open(stoat: &mut Stoat, kind: RegexSelectKind) -> UpdateEffect {
    if stoat.split_selection_input.is_some() {
        return UpdateEffect::None;
    }
    let origin = search::prompt_origin(stoat);

    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let input = InputView::create(ws, executor, SubmitTarget::SplitSelection, "", "insert");
    stoat.split_selection_input = Some(SplitSelectionInputState {
        input,
        kind,
        origin,
        previewed: None,
        shown: VecDeque::new(),
        peeked: PeekedFolds::default(),
    });
    UpdateEffect::Redraw
}

/// Bring the open regex prompt's live preview up to date with what is typed.
///
/// A no-op when no prompt is open, or when the pattern has not changed since
/// the last sync. Otherwise the prompt's transform runs again from the
/// selections captured at open, so the preview shown is always the one that
/// pattern alone produces. The view follows the result from where it stands.
///
/// A pattern that the prompt showed before, over the same buffer, installs the
/// set it showed then, so a Backspace back to it scans nothing.
///
/// The folds over the result open, and the next keystroke folds again the ones
/// that its preview leaves.
///
/// The preview is silent. A pattern that is empty, does not compile yet, or
/// selects nothing is an ordinary state mid-typing. It glides the view back to
/// the origin, gives the folds back, and raises no status message the way a
/// submit does.
pub fn sync_regex_preview(stoat: &mut Stoat) {
    let Some(state) = stoat.split_selection_input.as_ref() else {
        return;
    };
    let pattern = state.input.text(stoat.active_workspace());
    if state.previewed.as_deref() == Some(pattern.as_str()) {
        return;
    }

    let mut state = stoat
        .split_selection_input
        .take()
        .expect("prompt still open");
    state.previewed = Some(pattern.clone());
    state.origin = search::start_from_origin(stoat, state.origin.take(), &mut state.peeked);

    match preview(stoat, &mut state, pattern) {
        true => follow_landing(stoat, &mut state.peeked),
        false => {
            let peeked = mem::take(&mut state.peeked);
            search::restore_origin_view(stoat, state.origin.as_ref(), peeked);
        },
    }
    stoat.split_selection_input = Some(state);
}

/// Land the set that `pattern` gives from the origin, and report whether one
/// landed.
///
/// A pattern that the prompt showed before over the same text installs the set it
/// showed then. Any other one keeps what it shows for a return to it.
fn preview(stoat: &mut Stoat, state: &mut SplitSelectionInputState, pattern: String) -> bool {
    let smart_case = search_state::smart_case(stoat);
    let Some(origin) = &state.origin else {
        return false;
    };
    let Some(editor) = search::pane_editor(stoat) else {
        return false;
    };
    let version = editor.display_map.buffer_snapshot().version();

    let shown = state.shown.iter().find(|shown| {
        shown.editor == origin.editor && shown.version == version && shown.pattern == pattern
    });
    if let Some(shown) = shown {
        if let Some(selections) = &shown.selections {
            editor.selections.restore(Arc::clone(selections));
        }
        return shown.selections.is_some();
    }

    let regex = (!pattern.is_empty())
        .then(|| search_state::compile_cursor_regex(&pattern, smart_case))
        .flatten();
    let Some(regex) = regex else {
        return false;
    };

    let landed = apply_kind(editor, state.kind, &regex);
    state.shown.push_front(ShownPreview {
        pattern,
        editor: origin.editor,
        version,
        selections: landed.then(|| editor.selections.shared_anchors()),
    });
    state.shown.truncate(SHOWN_PREVIEWS);
    landed
}

/// Submit the regex modal. Reads the typed pattern, compiles it, and either
/// splits every selection at each match or replaces the selections with the
/// matches, per the modal's kind. Empty pattern, invalid regex, or no enclosing
/// editor close the input without changing selections. Returns `true` when the
/// input modal was open.
///
/// The transform runs from the selections the prompt opened over, not from the
/// preview on screen, so Enter lands what the last preview showed.
///
/// The view stays where the preview left it, and the folds over the result stay
/// open. An empty or invalid pattern, or a select that finds nothing, takes both
/// back to the origin.
///
/// A pattern that compiles records the origin on the jumplist, so a jump back
/// returns to the selections the prompt opened over, even after a select that
/// found nothing.
pub(crate) fn submit(stoat: &mut Stoat) -> bool {
    let Some(state) = stoat.split_selection_input.take() else {
        return false;
    };
    let query = state.input.text(stoat.active_workspace());
    let mut peeked = state.peeked;
    let ws = stoat.active_workspace_mut();
    state.input.dispose(ws);

    let origin = search::start_from_origin(stoat, state.origin, &mut peeked);

    if query.is_empty() {
        search::restore_origin_view(stoat, origin.as_ref(), peeked);
        return true;
    }
    let smart_case = search_state::smart_case(stoat);
    let Some(regex) = search_state::compile_cursor_regex(&query, smart_case) else {
        search::restore_origin_view(stoat, origin.as_ref(), peeked);
        stoat.set_status(format!("invalid regex: {query}"));
        return true;
    };
    if let Some(entry) = origin.as_ref().and_then(|origin| origin.jump.clone()) {
        jumplist::push_entry(stoat, entry);
    }
    let Some(editor) = search::pane_editor(stoat) else {
        return true;
    };
    if apply_kind(editor, state.kind, &regex) {
        follow_landing(stoat, &mut peeked);
    } else {
        search::restore_origin_view(stoat, origin.as_ref(), peeked);
        stoat.set_status("nothing selected");
    }
    true
}

/// Open the folds over the selections that the prompt landed, and bring the
/// primary into view from where the view stands.
fn follow_landing(stoat: &mut Stoat, peeked: &mut PeekedFolds) {
    search::follow_folds(stoat, peeked);

    let scrolloff = stoat.settings.scrolloff.unwrap_or(3);
    if let Some(editor) = search::pane_editor(stoat) {
        editor_view::follow_jump(editor, scrolloff);
    }
}

/// Apply `kind`'s transform to `editor`.
///
/// Returns `false` when a select found no match, which leaves the selections as
/// they were. A split always applies, since a selection with no match splits
/// into itself.
fn apply_kind(editor: &mut EditorState, kind: RegexSelectKind, regex: &CursorRegex) -> bool {
    match kind {
        RegexSelectKind::Split => {
            split_on_matches(editor, regex);
            true
        },
        RegexSelectKind::Select => select_on_matches(editor, regex),
    }
}

/// Widen every zero-width piece over one grapheme, so a split lands cursors
/// rather than positions.
///
/// A split names positions as much as spans. Two touching separators, an empty
/// line, and a pattern matching the empty string all pick out somewhere with
/// nothing between. Each is a place the user asked for a cursor, and stoat's
/// cursors cover a cell, so each piece takes the character after it. At the rope
/// end no character follows and the piece stays as it is.
pub(super) fn widen_pieces(rope: &Rope, pieces: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    pieces
        .into_iter()
        .map(|(start, end)| match start == end {
            true => (start, next_char_boundary(rope, start)),
            false => (start, end),
        })
        .collect()
}

/// Split every selection at each match, keeping the gaps between matches.
fn split_on_matches(editor: &mut EditorState, regex: &CursorRegex) {
    let display_snapshot = editor.display_map.snapshot();
    let buffer_snapshot = display_snapshot.buffer_snapshot();
    let rope = buffer_snapshot.rope();
    let offsets = {
        let anchors: Vec<Anchor> = editor.selections.anchors().copied().collect();
        buffer_snapshot.resolve_anchors_batch(&anchors)
    };
    let spans = offsets.as_chunks::<2>().0;

    // A zero-width selection splits into itself, and only the general path
    // keeps it as it was, its anchors and its goal included.
    if spans.iter().any(|span| span[0] == span[1]) {
        editor
            .selections
            .split_each(buffer_snapshot, Bias::Right, |sel| {
                let start = buffer_snapshot.resolve_anchor(&sel.start);
                let end = buffer_snapshot.resolve_anchor(&sel.end);
                match start == end {
                    true => Vec::new(),
                    false => split_pieces(rope, regex, start, end),
                }
            });
        editor.selections.make_first_primary();
        return;
    }

    // The selections are disjoint and in document order, and each piece stays
    // inside its selection, so the pieces arrive in order.
    let pieces: Vec<(usize, usize)> = spans
        .iter()
        .flat_map(|span| split_pieces(rope, regex, span[0], span[1]))
        .collect();
    editor
        .selections
        .replace_sorted_from_offsets(&pieces, Bias::Right, buffer_snapshot);
}

/// The pieces that a split at each match of `regex` cuts `start..end` into,
/// with each zero-width piece widened.
fn split_pieces(rope: &Rope, regex: &CursorRegex, start: usize, end: usize) -> Vec<(usize, usize)> {
    let mut pieces: Vec<(usize, usize)> = Vec::new();
    let mut piece_start = start;
    for m in regex.find_iter(rope.regex_input(start..end)) {
        // Two matches touching leave nothing between them, and that gap is
        // still a position the user split at, so it becomes a cursor rather
        // than disappearing.
        pieces.push((piece_start, m.start()));
        piece_start = m.end();
    }
    if piece_start < end {
        pieces.push((piece_start, end));
    }
    widen_pieces(rope, pieces)
}

/// Replace the selections with every match found inside them.
///
/// Returns `false` and keeps the selections when nothing matches anywhere, so
/// the caller decides what an empty result says.
fn select_on_matches(editor: &mut EditorState, regex: &CursorRegex) -> bool {
    let display_snapshot = editor.display_map.snapshot();
    let buffer_snapshot = display_snapshot.buffer_snapshot();
    let rope = buffer_snapshot.rope();

    // Collected in one pass rather than asked twice. Whether anything matched
    // is a property of what was collected, so a scan of its own to answer that
    // would be the same work over the same ranges.
    let found: Vec<Vec<(usize, usize)>> = editor
        .selections
        .all_anchors()
        .iter()
        .map(|sel| {
            let start = buffer_snapshot.resolve_anchor(&sel.start);
            let end = buffer_snapshot.resolve_anchor(&sel.end);
            if start >= end {
                return Vec::new();
            }

            let matched = regex
                .find_iter(rope.regex_input(start..end))
                // A zero-width match on the selection's own end sits just
                // outside what was searched, which is what an anchor like
                // `$` produces. Every other empty match names a position
                // inside it and becomes a cursor there.
                .filter(|m| m.start() != end || m.start() != m.end())
                .map(|m| (m.start(), m.end()))
                .collect();
            widen_pieces(rope, matched)
        })
        .collect();

    if found.iter().all(Vec::is_empty) {
        return false;
    }

    // The whole set is replaced rather than each selection being split in
    // place, so a selection that matched nothing is gone rather than left
    // sitting where the user searched and found nothing. The guard above
    // returned already if that were every selection, so this is never empty.
    // A scan of the selections in document order finds the matches in order.
    let matches: Vec<(usize, usize)> = found.into_iter().flatten().collect();
    editor
        .selections
        .replace_sorted_from_offsets(&matches, Bias::Right, buffer_snapshot);
    true
}

/// Cancel the input modal without splitting, putting the view that it opened over
/// back where the prompt found it. Returns `true` when the input modal was open.
pub(crate) fn cancel(stoat: &mut Stoat) -> bool {
    let Some(state) = stoat.split_selection_input.take() else {
        return false;
    };
    let ws = stoat.active_workspace_mut();
    state.input.dispose(ws);

    search::restore_origin(stoat, state.origin, state.peeked);
    true
}
