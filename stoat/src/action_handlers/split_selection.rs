use crate::{
    action_handlers::search,
    app::{Stoat, UpdateEffect},
    editor_state::EditorState,
    editor_view,
    input_view::{InputView, SubmitTarget},
    jumplist,
    jumplist::JumpEntry,
    search_state::{self, CursorRegex},
};
use std::{collections::VecDeque, sync::Arc};
use stoat_text::{next_char_boundary, Anchor, Bias, Rope, Selection};

/// The most previews a prompt keeps for a return to their pattern.
///
/// Each one holds a selection per match, so a prompt typed through a long
/// pattern keeps the latest few rather than every one.
const SHOWN_PREVIEWS: usize = 8;

/// Whether the regex modal splits selections at matches or replaces them with
/// the matches. The modal, input state, and submit path are shared. Only the
/// transform differs, which the preview and the submit both apply.
#[derive(Copy, Clone)]
pub(crate) enum RegexSelectKind {
    Split,
    Select,
}

/// Active state while the user types the regex pattern into the input modal,
/// for either splitting on or selecting matches. Disposed by [`submit`] /
/// [`cancel`].
pub struct SplitSelectionInputState {
    pub(crate) input: InputView,
    pub(crate) kind: RegexSelectKind,
    /// The pane editor's selection set when the prompt opened.
    ///
    /// Each preview starts from this rather than from wherever the last one
    /// landed, so backspace walks a pattern back. The preview for `fo` is the
    /// same whether the user typed up to it or deleted down to it.
    origin_selections: Arc<[Selection<Anchor>]>,
    /// The pane editor's scroll position when the prompt opened, as
    /// `(scroll_row, scroll_offset)`. Restored when the pattern is empty or
    /// does not compile, when a select finds no match, and on cancel. Any other
    /// pattern leaves the view to follow its landing from where it stands.
    origin_view: (u32, f32),
    /// The jumplist entry for the origin, captured before the prompt took
    /// focus. `None` when no editor was focused.
    ///
    /// [`submit`] pushes this once the pattern compiles, whether or not it
    /// matches, as the Helix regex prompt does.
    origin_jump: Option<JumpEntry>,
    /// The pattern the live preview last ran for.
    ///
    /// The preview syncs once per frame, so without this every idle frame
    /// redoes the restore and the transform for a pattern that has not changed.
    previewed: Option<String>,
    /// The previews shown since the prompt opened, newest first.
    ///
    /// A Backspace back to an earlier pattern installs the set that pattern
    /// showed rather than scanning the selections again.
    shown: VecDeque<ShownPreview>,
}

/// The set that one pattern's preview installed, kept for a return to the
/// pattern.
struct ShownPreview {
    pattern: String,
    /// The version of the buffer the preview ran over. An edit while the prompt
    /// is open changes what the pattern matches.
    version: u64,
    /// `None` when the pattern selected nothing and the preview showed the
    /// origin.
    selections: Option<Arc<[Selection<Anchor>]>>,
}

pub(super) fn open(stoat: &mut Stoat, kind: RegexSelectKind) -> UpdateEffect {
    if stoat.split_selection_input.is_some() {
        return UpdateEffect::None;
    }
    let (origin_selections, origin_view) = search::pane_editor(stoat)
        .map(|editor| {
            (
                editor.selections.shared_anchors(),
                (editor.scroll_row, editor.scroll_offset),
            )
        })
        .unwrap_or((Arc::from([]), (0, 0.0)));
    // Captured before InputView::create moves focus onto the prompt's own
    // editor.
    let origin_jump = super::focused_editor_mut(stoat).map(jumplist::live_entry);

    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let input = InputView::create(ws, executor, SubmitTarget::SplitSelection, "", "insert");
    stoat.split_selection_input = Some(SplitSelectionInputState {
        input,
        kind,
        origin_selections,
        origin_view,
        origin_jump,
        previewed: None,
        shown: VecDeque::new(),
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
/// The preview is silent. A pattern that is empty, does not compile yet, or
/// selects nothing is an ordinary state mid-typing. It glides the view back to
/// the origin and raises no status message the way a submit does.
pub fn sync_regex_preview(stoat: &mut Stoat) {
    let Some(state) = stoat.split_selection_input.as_ref() else {
        return;
    };
    let pattern = state.input.text(stoat.active_workspace());
    if state.previewed.as_deref() == Some(pattern.as_str()) {
        return;
    }
    let version =
        search::pane_editor(stoat).map(|editor| editor.display_map.buffer_snapshot().version());

    let state = stoat
        .split_selection_input
        .as_mut()
        .expect("prompt still open");
    state.previewed = Some(pattern.clone());
    let kind = state.kind;
    let origin = Arc::clone(&state.origin_selections);
    let view = state.origin_view;
    let shown = version.and_then(|version| {
        state
            .shown
            .iter()
            .find(|shown| shown.version == version && shown.pattern == pattern)
            .map(|shown| shown.selections.clone())
    });

    let scrolloff = stoat.settings.scrolloff.unwrap_or(3);
    let landed = match shown {
        Some(shown) => show_again(stoat, origin, shown, scrolloff),
        None => preview_from_origin(stoat, pattern, kind, origin, version, scrolloff),
    };
    if !landed {
        search::restore_origin_view(stoat, view);
    }
}

/// Install the set that a pattern showed before, or the origin when it selected
/// nothing, and report whether a set landed.
fn show_again(
    stoat: &mut Stoat,
    origin: Arc<[Selection<Anchor>]>,
    shown: Option<Arc<[Selection<Anchor>]>>,
    scrolloff: u32,
) -> bool {
    let Some(selections) = shown else {
        restore_origin_if_moved(stoat, origin);
        return false;
    };
    if let Some(editor) = search::pane_editor(stoat) {
        editor.selections.restore(selections);
        editor_view::follow_jump(editor, scrolloff);
    }
    true
}

/// Run the prompt's transform for `pattern` from the origin, keep what it
/// showed against the buffer `version`, and report whether a set landed.
fn preview_from_origin(
    stoat: &mut Stoat,
    pattern: String,
    kind: RegexSelectKind,
    origin: Arc<[Selection<Anchor>]>,
    version: Option<u64>,
    scrolloff: u32,
) -> bool {
    let regex = (!pattern.is_empty())
        .then(|| search_state::compile_cursor_regex(&pattern, search_state::smart_case(stoat)))
        .flatten();
    restore_origin_if_moved(stoat, origin);

    let Some(regex) = regex else {
        return false;
    };
    let Some(editor) = search::pane_editor(stoat) else {
        return false;
    };
    let landed = apply_kind(editor, kind, &regex, scrolloff);
    let selections = landed.then(|| editor.selections.shared_anchors());
    if let (Some(version), Some(state)) = (version, stoat.split_selection_input.as_mut()) {
        state.shown.push_front(ShownPreview {
            pattern,
            version,
            selections,
        });
        state.shown.truncate(SHOWN_PREVIEWS);
    }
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
/// The view stays where the preview left it. An empty or invalid pattern, or a
/// select that finds nothing, glides it back to the origin.
///
/// A pattern that compiles records the origin on the jumplist, so a jump back
/// returns to the selections the prompt opened over, even after a select that
/// found nothing.
pub(crate) fn submit(stoat: &mut Stoat) -> bool {
    let Some(state) = stoat.split_selection_input.take() else {
        return false;
    };
    let query = state.input.text(stoat.active_workspace());
    let ws = stoat.active_workspace_mut();
    state.input.dispose(ws);

    restore_origin_if_moved(stoat, state.origin_selections);

    if query.is_empty() {
        search::restore_origin_view(stoat, state.origin_view);
        return true;
    }
    let smart_case = search_state::smart_case(stoat);
    let Some(regex) = search_state::compile_cursor_regex(&query, smart_case) else {
        search::restore_origin_view(stoat, state.origin_view);
        stoat.set_status(format!("invalid regex: {query}"));
        return true;
    };
    if let Some(entry) = state.origin_jump {
        jumplist::push_entry(stoat, entry);
    }
    let scrolloff = stoat.settings.scrolloff.unwrap_or(3);
    if let Some(editor) = search::pane_editor(stoat)
        && !apply_kind(editor, state.kind, &regex, scrolloff)
    {
        search::restore_origin_view(stoat, state.origin_view);
        stoat.set_status("nothing selected");
    }
    true
}

/// Put the pane editor's selections back to `origin` unless they are that set
/// already.
///
/// A restore installs a new generation whatever the list held, and the pane
/// repaints on any new generation. A key whose pattern is empty or does not
/// compile after another such key finds the origin in place, so the pane
/// replays instead.
fn restore_origin_if_moved(stoat: &mut Stoat, origin: Arc<[Selection<Anchor>]>) {
    let Some(editor) = search::pane_editor(stoat) else {
        return;
    };
    if !Arc::ptr_eq(&editor.selections.shared_anchors(), &origin) {
        editor.selections.restore(origin);
    }
}

/// Apply `kind`'s transform to `editor` and scroll its primary into view.
///
/// Returns `false` when a select found no match, which leaves the selections
/// and the view as they were. A split always applies, since a selection with
/// no match splits into itself.
fn apply_kind(
    editor: &mut EditorState,
    kind: RegexSelectKind,
    regex: &CursorRegex,
    scrolloff: u32,
) -> bool {
    let applied = match kind {
        RegexSelectKind::Split => {
            split_on_matches(editor, regex);
            true
        },
        RegexSelectKind::Select => select_on_matches(editor, regex),
    };
    if applied {
        editor_view::follow_jump(editor, scrolloff);
    }
    applied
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

/// Cancel the input modal without splitting, putting the pane editor back where
/// the prompt found it. Returns `true` when the input modal was open.
pub(crate) fn cancel(stoat: &mut Stoat) -> bool {
    let Some(state) = stoat.split_selection_input.take() else {
        return false;
    };
    let ws = stoat.active_workspace_mut();
    state.input.dispose(ws);

    search::restore_origin(stoat, state.origin_selections, state.origin_view);
    true
}
