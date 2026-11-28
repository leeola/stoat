use crate::{
    action_handlers::{pane_editor_ids, split_selection::RegexSelectKind},
    app::{Stoat, UpdateEffect},
    buffer::BufferId,
    diff_changes,
    editor_state::{EditorId, EditorState, ScrollGlide},
    editor_view,
    input_history::InputHistory,
    input_view::{InputView, SubmitTarget},
    jumplist,
    jumplist::JumpEntry,
    multi_buffer::MultiBufferSnapshot,
    workspace::Workspace,
};
use regex_cursor::{engines::meta, regex_automata::util::syntax, Input};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, ops::Range, sync::Arc};
use stoat_text::{char_is_word, Anchor, Rope, Selection};

/// The search pattern compiled for the engine that matches over a rope or over
/// one byte slice.
pub(crate) type CursorRegex = meta::Regex;

/// The selections of an excerpt editor that a search landing replaced, which
/// the prompt puts back when its preview leaves that excerpt.
type Displaced = (EditorId, Arc<[Selection<Anchor>]>);

/// The whole text of a buffer that a search last scanned, held so that each
/// scan runs over one byte slice.
///
/// The rope's leaves hold 128 bytes. A scan across them steps a tree cursor
/// per leaf and defeats the regex engine's prefilters, so on a large file a
/// scan that finds nothing costs several times a scan of one slice. Each
/// keystroke of a search prompt, and each `n` and `N`, scans the same buffers,
/// so one copy serves them all until a buffer's text moves.
///
/// The held texts belong to the buffers that the last scan covers. That is the
/// buffer of each excerpt for a search over a changes view, and one buffer for
/// any other scan. Each copy costs the memory of its buffer's text beside the
/// rope.
pub struct SearchText {
    pub buffer: BufferId,
    version: u64,
    pub text: Arc<String>,
}

impl SearchText {
    /// Drop the text of `buffer` from `held`, so a closed buffer's text does
    /// not outlive it.
    pub(crate) fn forget(held: &mut Vec<SearchText>, buffer: BufferId) {
        held.retain(|text| text.buffer != buffer);
    }
}

/// Direction the search was opened in. Forward (`/`) finds matches at
/// or after the cursor; Reverse (`?`) finds matches before the cursor.
/// `SearchNext` repeats in this direction; `SearchPrev` repeats in the
/// opposite direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SearchDirection {
    Forward,
    Reverse,
}

impl SearchDirection {
    fn flipped(self) -> Self {
        match self {
            Self::Forward => Self::Reverse,
            Self::Reverse => Self::Forward,
        }
    }
}

/// Active state while the user is typing a search query into the
/// input modal. Disposed by [`search_submit`] / [`search_cancel`].
///
/// Everything past [`Self::input`] is the origin the preview computes from:
/// where the editor stood when the prompt opened. Each keystroke restores the
/// origin selections and jumps again from them, so a preview never builds on
/// the previous preview's landing. The view follows each landing from where it
/// stands.
pub struct SearchInputState {
    pub input: InputView,
    pub direction: SearchDirection,
    /// Whether the submitted match joins the selection set rather than
    /// replacing the primary, decided by the mode the prompt opened in.
    ///
    /// Recorded at open rather than read at submit, so the same keystrokes
    /// behave the same way whether or not the user left select mode while
    /// typing the pattern.
    pub extend: bool,
    /// The pane editor's selection set when the prompt opened.
    ///
    /// Recomputing every preview from this, rather than from wherever the last
    /// one landed, is what lets backspace walk a query back: the preview for
    /// `fo` is the same whether the user typed up to it or deleted down to it.
    /// It also bounds an extend-mode preview to origin-plus-one range, where
    /// chaining collects a range per keystroke.
    origin_selections: Arc<[Selection<Anchor>]>,
    /// The pane editor's scroll position when the prompt opened, as
    /// `(scroll_row, scroll_offset)`. Restored only when the query stops naming
    /// a match and on cancel, so an emptied prompt glides back to where the
    /// search started.
    origin_view: (u32, f32),
    /// The jumplist entry for the origin, captured before the prompt took
    /// focus. `None` when no editor was focused.
    ///
    /// [`search_submit`] pushes this once the query compiles, hit or miss, as
    /// the Helix regex prompt does. It pushes this rather than reading the
    /// position at submit time, which by then is the preview's landing rather
    /// than the origin `C-o` must return to.
    origin_jump: Option<JumpEntry>,
    /// The query the live preview last ran for.
    ///
    /// The preview syncs once per frame, so without this every idle frame
    /// redoes the restore-and-jump for a query that has not changed.
    previewed: Option<String>,
    /// The pane editor's buffer when the prompt opened. Over a changes view,
    /// that is the buffer of the focused excerpt.
    ///
    /// A preview that lands in another excerpt moves the focus there, and the
    /// origin selections belong to this buffer's excerpt. So each restore gives
    /// this excerpt the focus first.
    origin_buffer: Option<BufferId>,
    /// The selections of another excerpt that the last preview replaced.
    ///
    /// The next keystroke, Escape, and Enter give them back before the jump
    /// runs again from the origin, so a preview leaves no trace in a file it
    /// moves away from.
    displaced: Option<Displaced>,
}

/// Persisted query + direction from the most recent submitted search.
///
/// `SearchNext` and `SearchPrev` consume this. It clears when the search input
/// is cancelled with an empty submit.
#[derive(Clone, Debug)]
pub struct LastSearch {
    pub query: String,
    pub(crate) direction: SearchDirection,
    /// [`Self::query`] compiled, so repeating the search costs a refcount bump
    /// rather than a rebuild on every press.
    ///
    /// `None` until the first repeat compiles it, and for a pattern that does
    /// not compile. The query is kept either way, because it is also what the
    /// search register pastes, which does not need it to be searchable.
    ///
    /// Compiled for the cursor engine rather than the plain one, so a repeat
    /// runs over the buffer's chunks instead of a flattened copy of it.
    pub regex: Option<CursorRegex>,
}

/// The open search or regex prompt as the status bar paints it.
///
/// The prompt is the only thing on screen that shows the typed text, so it
/// carries the caret position as well as the text. A snapshot rather than a
/// borrow of the input state, because the caret resolves through a mutable
/// workspace and the frame holds that borrow for the whole paint.
pub struct StatusPrompt {
    /// What the prompt is for, painted ahead of the text. A search shows `/`
    /// or `?` for its direction, and the regex modal shows `select:` or
    /// `split:` for its kind.
    pub label: &'static str,
    /// The text typed so far.
    pub text: String,
    /// Caret position as a byte offset into [`Self::text`].
    ///
    /// Always a char boundary in `0..=text.len()`, so a painter splits the text
    /// there with no check of its own. [`prompt_display`] establishes that: the
    /// offset comes from the input's own editor, and the paint path has no way
    /// to recover from a bad one.
    pub cursor: usize,
}

impl LastSearch {
    pub fn new(query: String, direction: SearchDirection, smart_case: bool) -> Self {
        Self {
            regex: compile_cursor_regex(&query, smart_case),
            query,
            direction,
        }
    }

    /// A pattern with no compiled regex, as a state file restores it.
    ///
    /// The first repeat compiles it, under the smart-case setting of the
    /// session it runs in.
    pub fn uncompiled(query: String, direction: SearchDirection) -> Self {
        Self {
            query,
            direction,
            regex: None,
        }
    }
}

/// The open search or regex prompt, or `None` when neither input is open.
///
/// Takes `&mut Stoat` because resolving the caret snapshots the input editor's
/// display map, so the frame must call it before it borrows the workspace.
pub fn prompt_display(stoat: &mut Stoat) -> Option<StatusPrompt> {
    let (label, editor_id, text) = {
        let (label, input) = match &stoat.search_input {
            Some(state) => {
                let label = match state.direction {
                    SearchDirection::Forward => "/",
                    SearchDirection::Reverse => "?",
                };
                (label, &state.input)
            },
            None => {
                let state = stoat.split_selection_input.as_ref()?;
                let label = match state.kind {
                    RegexSelectKind::Select => "select:",
                    RegexSelectKind::Split => "split:",
                };
                (label, &state.input)
            },
        };
        (label, input.editor_id, input.text(stoat.active_workspace()))
    };

    // The caret marks where the next key lands. A mid-text insert cursor is a
    // one-wide range, and its head is one cluster past that point.
    let offset = stoat.newest_cursor_offset(editor_id).unwrap_or(text.len());

    let cursor = (0..=offset.min(text.len()))
        .rev()
        .find(|&at| text.is_char_boundary(at))
        .unwrap_or(0);

    Some(StatusPrompt {
        label,
        text,
        cursor,
    })
}

pub(super) fn open_search_input(stoat: &mut Stoat) -> UpdateEffect {
    open_input(stoat, SearchDirection::Forward)
}

pub(super) fn open_reverse_search_input(stoat: &mut Stoat) -> UpdateEffect {
    open_input(stoat, SearchDirection::Reverse)
}

fn open_input(stoat: &mut Stoat, direction: SearchDirection) -> UpdateEffect {
    if stoat.search_input.is_some() {
        return UpdateEffect::None;
    }
    let extend = stoat.in_select_mode();

    // Captured before InputView::create, which moves focus onto the prompt's
    // own editor. After it, both of these answer for that editor rather than
    // the pane's.
    let origin_jump = super::focused_editor_mut(stoat).map(jumplist::live_entry);
    let origin = pane_editor(stoat).map(|editor| {
        (
            editor.selections.shared_anchors(),
            (editor.scroll_row, editor.scroll_offset),
            editor.buffer_id,
        )
    });

    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let input = InputView::create(ws, executor, SubmitTarget::Search, "", "insert");
    let (origin_selections, origin_view, origin_buffer) = match origin {
        Some((selections, view, buffer)) => (selections, view, Some(buffer)),
        None => (Arc::from([]), (0, 0.0), None),
    };
    stoat.search_input = Some(SearchInputState {
        input,
        direction,
        extend,
        origin_selections,
        origin_view,
        origin_jump,
        previewed: None,
        origin_buffer,
        displaced: None,
    });
    UpdateEffect::Redraw
}

/// The focused pane's editor, or `None` when that pane shows no editor.
///
/// A changes view answers its focused excerpt's editor. A search there starts
/// in that excerpt's file and goes on through the files of the stack.
///
/// The search and regex prompt paths reach the editor this way rather than
/// through [`super::focused_editor_mut`], because while a prompt is open focus
/// sits on the prompt's own input view, which that one answers with instead.
pub fn pane_editor(stoat: &mut Stoat) -> Option<&mut EditorState> {
    let ws = stoat.active_workspace_mut();
    let (editor_id, _) = pane_editor_ids(ws)?;
    ws.editors.get_mut(editor_id)
}

/// Put the pane editor back where the open prompt found it.
///
/// Both halves come back together only when the reader abandons a prompt. A
/// re-run from the origin restores the selections alone, so the view follows
/// the new landing from where the reader looks.
pub(super) fn restore_origin(
    stoat: &mut Stoat,
    selections: Arc<[Selection<Anchor>]>,
    view: (u32, f32),
) {
    restore_origin_selections(stoat, selections);
    restore_origin_view(stoat, view);
}

/// Put the pane editor's selections back where the open prompt found them.
///
/// The view stays where it stands.
pub(super) fn restore_origin_selections(stoat: &mut Stoat, selections: Arc<[Selection<Anchor>]>) {
    if let Some(editor) = pane_editor(stoat) {
        editor.selections.restore(selections);
    }
}

/// Put the pane editor's view back where the open prompt found it.
///
/// The view goes back as a glide rather than a jump, which
/// [`crate::app::Stoat::tick_scroll_anim`] eases and snaps past its
/// three-viewport bound.
pub(super) fn restore_origin_view(stoat: &mut Stoat, view: (u32, f32)) {
    let Some(editor) = pane_editor(stoat) else {
        return;
    };
    let (row, offset) = view;
    if editor.scroll_row != row {
        editor.scroll_row = row;
        editor.scroll_glide = ScrollGlide::Page;
    } else {
        editor.scroll_offset = offset;
    }
}

/// Bring the open search prompt's live preview up to date with what is typed.
///
/// A no-op when no prompt is open, or when the query has not changed since the
/// last sync. Otherwise the jump runs again from the selections captured at
/// open, so the preview shown is always the one that query alone produces. The
/// view lands as [`editor_view::land_jump`] lands a jump, so a keystroke that
/// keeps its match inside the padding band moves nothing on screen.
///
/// Over a changes view, the preview opens the fold that hides its cursor and
/// scrolls the stack to it, as a key that moves the cursor does. So the stack
/// shows each landing, and the restored cursor after a query that names no
/// match, in the frame of the keystroke.
///
/// The preview is deliberately silent. A query that wraps, matches nothing, or
/// does not compile yet is an ordinary state mid-typing, so none of them raises
/// a status message the way a submit does. A query with no usable match
/// restores the origin view as well.
///
/// Runs from `drive_background` rather than the paint, so the preview lands in
/// the same frame as the keystroke that caused it.
pub fn sync_search_preview(stoat: &mut Stoat) {
    let Some(state) = stoat.search_input.as_ref() else {
        return;
    };
    let query = state.input.text(stoat.active_workspace());
    let previewed = state.previewed.as_deref() == Some(query.as_str());
    // Typing after a recall ends the walk, so the next Alt-Up captures the
    // edited text as a fresh needle.
    stoat
        .active_workspace_mut()
        .search_history
        .reset_if_edited(&query);
    if previewed {
        return;
    }

    let state = stoat.search_input.as_mut().expect("prompt still open");
    state.previewed = Some(query.clone());
    let direction = state.direction;
    let extend = state.extend;
    let selections = Arc::clone(&state.origin_selections);
    let view = state.origin_view;
    let origin_buffer = state.origin_buffer;
    let displaced = state.displaced.take();

    return_to_origin(stoat, origin_buffer, displaced);
    restore_origin_selections(stoat, selections);

    let regex = (!query.is_empty())
        .then(|| compile_cursor_regex(&query, smart_case(stoat)))
        .flatten();
    let (outcome, displaced) = match regex {
        Some(regex) => jump_to_match(stoat, &regex, direction, extend),
        None => (SearchOutcome::NoMatch, None),
    };
    stoat
        .search_input
        .as_mut()
        .expect("prompt still open")
        .displaced = displaced;

    let scrolloff = stoat.settings.scrolloff.unwrap_or(3);
    let over_stack = stoat.active_workspace().focused_diff_changes_id().is_some();
    if !outcome.moved() {
        restore_origin_view(stoat, view);
    } else if !over_stack && let Some(editor) = pane_editor(stoat) {
        editor_view::land_jump(editor, scrolloff);
    }

    // The key epilogue opens the fold over a changes view's cursor and scrolls
    // the stack to it, but it runs before this sync moves the cursor.
    if over_stack {
        diff_changes::reveal_cursor(stoat);
        diff_changes::follow_cursor(stoat, scrolloff);
    }
}

/// Submit the search query and keep where the preview landed.
///
/// Stores [`LastSearch`] for `n` / `N` to repeat. Returns true when the modal
/// was open, so the prompt-submit router short-circuits.
///
/// The jump re-runs from the origin selections the prompt captured rather than
/// from the preview's landing. Repeated from the origin it finds the same match
/// again, where a search on from the preview skips past it to the next one.
///
/// The view stays where the preview left it. It glides back to the origin only
/// when the query names no match.
///
/// A query that compiles records the origin on the jumplist, so a jump back
/// returns to where the search started, even after a query that matched
/// nothing.
pub(crate) fn search_submit(stoat: &mut Stoat) -> bool {
    let Some(state) = stoat.search_input.take() else {
        return false;
    };
    let query = state.input.text(stoat.active_workspace());
    let direction = state.direction;
    let extend = state.extend;
    let ws = stoat.active_workspace_mut();
    state.input.dispose(ws);

    return_to_origin(stoat, state.origin_buffer, state.displaced);
    restore_origin_selections(stoat, state.origin_selections);

    if query.is_empty() {
        restore_origin_view(stoat, state.origin_view);
        return true;
    }

    stoat
        .active_workspace_mut()
        .search_history
        .push(query.clone());

    let last = LastSearch::new(query, direction, smart_case(stoat));
    let outcome = last
        .regex
        .as_ref()
        .map(|regex| jump_to_match(stoat, regex, direction, extend).0);
    let moved = outcome.is_some_and(SearchOutcome::moved);
    if !moved {
        restore_origin_view(stoat, state.origin_view);
    }
    if last.regex.is_some()
        && let Some(entry) = state.origin_jump
    {
        jumplist::push_entry(stoat, entry);
    }
    if last.regex.is_none() {
        stoat.set_status(format!("invalid regex: {}", last.query));
    }
    tracing::info!(
        target: "stoat::search",
        query = %last.query,
        ?direction,
        ?outcome,
        "search"
    );
    stoat.active_workspace_mut().last_search = Some(last);
    true
}

/// Recall the previous submitted pattern into the search prompt, fish-style.
///
/// Returns `None` when no search prompt is open. The already-typed text is the
/// needle, and a pattern matches when it holds each of its words. The live
/// preview reads the prompt's text on the next sync, so a recalled pattern
/// previews exactly as a typed one does.
pub(crate) fn search_history_prev(stoat: &mut Stoat) -> Option<UpdateEffect> {
    recall(stoat, |history, current| history.prev(current))
}

/// Recall the next pattern toward the newest, restoring the originally-typed
/// text past the newest match. Returns `None` when no search prompt is open.
pub(crate) fn search_history_next(stoat: &mut Stoat) -> Option<UpdateEffect> {
    recall(stoat, |history, current| history.next(current))
}

/// Walk the search history with `step` and write the result into the prompt.
fn recall(
    stoat: &mut Stoat,
    step: impl FnOnce(&mut InputHistory, &str) -> Option<String>,
) -> Option<UpdateEffect> {
    let active_idx = stoat.active_workspace;
    let current = {
        let ws = &stoat.workspaces[active_idx];
        stoat.search_input.as_ref()?.input.text(ws)
    };

    let ws = &mut stoat.workspaces[active_idx];
    let recalled = step(&mut ws.search_history, &current)?;
    let state = stoat.search_input.as_mut()?;
    state.input.replace_text(ws, &recalled);
    Some(UpdateEffect::Redraw)
}

/// Cancel the input modal, putting the pane editor back where the prompt found
/// it. Disposes the embedded [`InputView`].
pub(crate) fn search_cancel(stoat: &mut Stoat) -> bool {
    let Some(state) = stoat.search_input.take() else {
        return false;
    };
    let ws = stoat.active_workspace_mut();
    state.input.dispose(ws);

    return_to_origin(stoat, state.origin_buffer, state.displaced);
    restore_origin(stoat, state.origin_selections, state.origin_view);
    true
}

/// Give a changes view back the excerpt focus that the open prompt found, and
/// give back the selections that a preview replaced in another excerpt.
///
/// This runs before each restore of the origin selections, because those go to
/// the focused excerpt's editor. Outside a changes view it has no effect, since
/// no preview there replaces the selections of another editor.
fn return_to_origin(
    stoat: &mut Stoat,
    origin_buffer: Option<BufferId>,
    displaced: Option<Displaced>,
) {
    if let Some((editor_id, selections)) = displaced
        && let Some(editor) = stoat.active_workspace_mut().editors.get_mut(editor_id)
    {
        editor.selections.restore(selections);
    }
    if let Some(buffer) = origin_buffer {
        super::diff_changes::focus_stack_buffer(stoat, buffer);
    }
}

pub(super) fn search_next(stoat: &mut Stoat) -> UpdateEffect {
    repeat_search(stoat, |direction| direction, false)
}

pub(super) fn search_prev(stoat: &mut Stoat) -> UpdateEffect {
    repeat_search(stoat, SearchDirection::flipped, false)
}

pub(super) fn extend_search_next(stoat: &mut Stoat) -> UpdateEffect {
    repeat_search(stoat, |direction| direction, true)
}

pub(super) fn extend_search_prev(stoat: &mut Stoat) -> UpdateEffect {
    repeat_search(stoat, SearchDirection::flipped, true)
}

/// Repeat the stored search once per pending count, walking the direction
/// `resolve` answers for the one the search was submitted in.
///
/// A step that finds nothing ends the walk rather than failing the press, so
/// the steps before it keep their landing. Only a buffer holding no match at
/// all reaches that, since the search wraps.
///
/// The count is taken before the pattern is read, so a press with nothing
/// stored still consumes it. A count of zero clamps to one: an unbound digit
/// becomes a pending count, so a keymap that frees 0 otherwise sends `0 n`
/// here as a walk of no steps.
///
/// The last step's outcome is what reaches the status bar. A repeat is the
/// only search that reports, so a submitted one stays silent about both the
/// wrap and the empty buffer.
fn repeat_search(
    stoat: &mut Stoat,
    resolve: impl Fn(SearchDirection) -> SearchDirection,
    extend: bool,
) -> UpdateEffect {
    let count = stoat.take_pending_count().unwrap_or(1).max(1);
    // Redraw either way, since a stored pattern that never compiled reports
    // from here. A press with no search at all repaints for nothing, which
    // costs one frame and keeps the branch simple.
    let Some((regex, direction)) = repeat_target(stoat) else {
        return UpdateEffect::Redraw;
    };
    let direction = resolve(direction);

    let mut outcome = SearchOutcome::NoMatch;
    for _ in 0..count {
        outcome = jump_to_match(stoat, &regex, direction, extend).0;
        if !outcome.moved() {
            break;
        }
    }
    tracing::debug!(
        target: "stoat::search",
        ?outcome,
        count,
        ?direction,
        "search repeated"
    );

    match outcome {
        SearchOutcome::Landed => {},
        // The message names what the walk covered, so a select mode walk over
        // a changes view, which wraps inside one file, names the document.
        SearchOutcome::Wrapped => match stack_scan(stoat.active_workspace(), extend) {
            Some(_) => stoat.set_status("Wrapped around the changes"),
            None => stoat.set_status("Wrapped around document"),
        },
        SearchOutcome::NoMatch => stoat.set_status("No more matches"),
    }
    UpdateEffect::Redraw
}

/// Set the search pattern to what the selections hold, so `n` walks the other
/// places that text occurs.
///
/// Each selection is escaped and the alternatives are joined with `|`.
/// Duplicates collapse, so selecting the same word twice searches for it once.
///
/// With `detect_word_boundaries`, a selection edge that sits on a word boundary
/// is anchored there with `\b`. Selecting a whole word then finds that word
/// rather than every occurrence inside a longer one, while a selection cut
/// mid-word stays unanchored and matches anywhere.
pub(super) fn search_selection(stoat: &mut Stoat, detect_word_boundaries: bool) -> UpdateEffect {
    let Some(editor) = super::focused_editor_mut(stoat) else {
        return UpdateEffect::None;
    };
    let snapshot = editor.display_map.snapshot();
    let buffer_snapshot = snapshot.buffer_snapshot();
    let rope = buffer_snapshot.rope();

    // Dedup keeping the order the selections arrived in. A set alone answers
    // membership but hands back no order, which leaves nothing for a test to
    // pin and no reason for the user to expect one alternative before another.
    let mut seen = HashSet::new();
    let mut alternatives: Vec<String> = Vec::new();
    for sel in editor.selections.all_anchors() {
        let from = buffer_snapshot.resolve_anchor(&sel.start);
        let to = buffer_snapshot.resolve_anchor(&sel.end);

        let prefix = match detect_word_boundaries && is_at_word_start(rope, from) {
            true => "\\b",
            false => "",
        };
        let suffix = match detect_word_boundaries && is_at_word_end(rope, to) {
            true => "\\b",
            false => "",
        };
        let word = regex::escape(&rope.slice(from..to).to_string());

        let alternative = format!("{prefix}{word}{suffix}");
        if seen.insert(alternative.clone()) {
            alternatives.push(alternative);
        }
    }

    let pattern = alternatives.join("|");
    stoat.set_status(format!("search pattern set to '{pattern}'"));
    set_pattern(stoat, pattern);
    UpdateEffect::Redraw
}

/// Make `pattern` what the next repeat searches for.
///
/// For the paths that name a pattern outright rather than reading one from the
/// search prompt. The direction is forward, since nothing about a named pattern
/// says which way to read it.
///
/// Reports nothing of its own. A caller that wants the reader told says so in
/// its own words.
pub fn set_pattern(stoat: &mut Stoat, pattern: String) {
    let smart_case = smart_case(stoat);
    stoat.active_workspace_mut().last_search = Some(LastSearch::new(
        pattern,
        SearchDirection::Forward,
        smart_case,
    ));
}

/// Whether a word starts at `index`, which is where a `\b` before the selection
/// means something.
///
/// The rope end starts no word. At offset 0 the character alone decides, since
/// nothing precedes it to break against.
fn is_at_word_start(rope: &Rope, index: usize) -> bool {
    let Some(ch) = rope.chars_at(index).next() else {
        return false;
    };
    let Some(prev) = rope.reversed_chars_at(index).next() else {
        return char_is_word(ch);
    };
    !char_is_word(prev) && char_is_word(ch)
}

/// Whether a word ends at `index`, which is where a `\b` after the selection
/// means something.
///
/// Neither end of the rope ends a word. At offset 0 nothing precedes the
/// boundary, and at the rope end nothing follows it.
fn is_at_word_end(rope: &Rope, index: usize) -> bool {
    let Some(ch) = rope.chars_at(index).next() else {
        return false;
    };
    let Some(prev) = rope.reversed_chars_at(index).next() else {
        return false;
    };
    char_is_word(prev) && !char_is_word(ch)
}

/// The pattern and direction a repeat press searches with, or `None` when
/// nothing has been searched for or the stored pattern does not compile.
///
/// A stored pattern with no compiled regex compiles here, under the current
/// smart-case setting, and keeps the result for the presses after it. A
/// pattern that a state file restored arrives that way.
///
/// Reports the stored pattern that does not compile, and stays silent when no
/// search has happened at all. The user typed a pattern in the first case and
/// earned an answer. The second names nothing that failed.
///
/// Clones the regex, which is a refcount bump, rather than the whole
/// [`LastSearch`], which copies the query text on every press. The query is
/// copied on the failure arm alone, which is not a press being repeated.
fn repeat_target(stoat: &mut Stoat) -> Option<(CursorRegex, SearchDirection)> {
    let smart_case = smart_case(stoat);
    let last = stoat.active_workspace_mut().last_search.as_mut()?;
    if last.regex.is_none() {
        last.regex = compile_cursor_regex(&last.query, smart_case);
    }
    if let Some(regex) = last.regex.clone() {
        return Some((regex, last.direction));
    }

    let query = last.query.clone();
    stoat.set_status(format!("invalid regex: {query}"));
    None
}

/// How a search step ended, which is what `n` and `N` report and a submitted
/// search stays silent about.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SearchOutcome {
    /// A match lay ahead of the selection, so there is nothing to say.
    Landed,
    /// Nothing lay ahead, so the scan resumed from the buffer's other end.
    Wrapped,
    /// The buffer holds no match at all.
    NoMatch,
}

impl SearchOutcome {
    /// Whether the step landed on a match, wrapping to reach it or not.
    fn moved(self) -> bool {
        !matches!(self, SearchOutcome::NoMatch)
    }
}

/// Find the next match of `regex` from the focused editor's primary selection,
/// walking in `direction` with wrap-around, and give it to the primary
/// selection as its new range.
///
/// The whole match becomes the selection, so the operation after a search acts
/// on the matched text. The primary's direction carries over, and every other
/// selection is left alone.
///
/// With `extend`, the match joins the set as an additional range instead, so
/// select mode collects every match walked through rather than moving one
/// selection over them. The added range takes the primary, so the next press
/// walks on from it.
///
/// The search starts at the edge of the primary range the walk moves away from,
/// its end going forward and its start going back. A start taken from the
/// cursor instead puts a reverse repeat inside the match it just landed on,
/// which finds that same match again.
///
/// Over a changes view the walk goes on through the files of the stack, as
/// [`jump_in_stack`] walks them, and the answer holds the selections of another
/// excerpt that the landing replaced. A select mode walk stays in the focused
/// excerpt's file, because one selection set holds the ranges of one buffer.
///
/// Takes the pattern already compiled, since `n` and `N` repeat one that
/// [`LastSearch`] built when it was submitted.
fn jump_to_match(
    stoat: &mut Stoat,
    regex: &CursorRegex,
    direction: SearchDirection,
    extend: bool,
) -> (SearchOutcome, Option<Displaced>) {
    match stack_scan(stoat.active_workspace(), extend) {
        None => (jump_in_editor(stoat, regex, direction, extend), None),
        Some((at, stack)) => jump_in_stack(stoat, regex, direction, at, &stack),
    }
}

/// [`jump_to_match`] in the one buffer of the focused editor, which wraps
/// inside that buffer.
fn jump_in_editor(
    stoat: &mut Stoat,
    regex: &CursorRegex,
    direction: SearchDirection,
    extend: bool,
) -> SearchOutcome {
    let Some(editor) = pane_editor(stoat) else {
        return SearchOutcome::NoMatch;
    };
    let snapshot = editor.display_map.snapshot();
    let buffer_snapshot = snapshot.buffer_snapshot();
    let (reversed, from) = {
        let sel = editor.selections.newest_anchor();
        let from = match direction {
            SearchDirection::Forward => buffer_snapshot.resolve_anchor(&sel.end),
            SearchDirection::Reverse => buffer_snapshot.resolve_anchor(&sel.start),
        };
        (sel.reversed, from)
    };

    let text = search_text(&mut stoat.search_text, buffer_snapshot);
    keep_texts(&mut stoat.search_text, &[buffer_snapshot.buffer_id()]);
    let target = match direction {
        SearchDirection::Forward => find_forward(regex, &text, from),
        SearchDirection::Reverse => find_reverse(regex, &text, from),
    };
    let Some(hit) = target else {
        return SearchOutcome::NoMatch;
    };
    // An empty match at the very start of the buffer selects nothing and lands
    // nowhere, so there is no jump to make.
    if hit.end == 0 {
        return SearchOutcome::NoMatch;
    }

    let Some(editor) = pane_editor(stoat) else {
        return SearchOutcome::NoMatch;
    };
    match extend {
        true => editor
            .selections
            .add_range(hit.start..hit.end, reversed, buffer_snapshot),
        false => editor
            .selections
            .replace_primary(hit.start..hit.end, reversed, buffer_snapshot),
    }
    match hit.wrapped {
        true => SearchOutcome::Wrapped,
        false => SearchOutcome::Landed,
    }
}

/// The excerpts that a search over the focused changes view walks, in stack
/// order, and the position of the focused excerpt among them.
///
/// An excerpt that shows no rows is left out, because the stack's focus does
/// not move to it.
///
/// `None` outside a changes view, while the focused excerpt shows no rows, and
/// for a select mode walk, whose one selection set holds the ranges of one
/// buffer only.
fn stack_scan(ws: &Workspace, extend: bool) -> Option<(usize, Vec<(EditorId, BufferId)>)> {
    if extend {
        return None;
    }
    let state = ws.focused_diff_changes()?;
    if !state.focused_excerpt()?.shows_rows() {
        return None;
    }
    let folded: Vec<(usize, EditorId, BufferId)> = state
        .excerpts
        .iter()
        .enumerate()
        .filter(|(_, excerpt)| excerpt.shows_rows())
        .map(|(index, excerpt)| (index, excerpt.editor_id, excerpt.buffer_id))
        .collect();
    let at = folded
        .iter()
        .position(|&(index, _, _)| index == state.focused)?;
    let stack = folded
        .into_iter()
        .map(|(_, editor_id, buffer_id)| (editor_id, buffer_id))
        .collect();
    Some((at, stack))
}

/// Find the next match of `regex` across the files of the focused changes
/// view, from the focused excerpt's primary selection, and land it.
///
/// `stack` lists the excerpts whose diff maps have landed, in stack order, and
/// `at` is the focused one's position, as [`stack_scan`] answers them. The scan
/// reads the whole text of each file, its folded rows too.
///
/// A match in the focused file lands as [`jump_in_editor`] lands one. A match
/// in another excerpt moves the focus there and becomes that excerpt's primary
/// selection, and the answer holds the selections that it replaced.
fn jump_in_stack(
    stoat: &mut Stoat,
    regex: &CursorRegex,
    direction: SearchDirection,
    at: usize,
    stack: &[(EditorId, BufferId)],
) -> (SearchOutcome, Option<Displaced>) {
    let active = stoat.active_workspace;
    let (reversed, from) = {
        let Some(editor) = stoat.workspaces[active].editors.get_mut(stack[at].0) else {
            return (SearchOutcome::NoMatch, None);
        };
        let snapshot = editor.display_map.snapshot();
        let buffer_snapshot = snapshot.buffer_snapshot();
        let sel = editor.selections.newest_anchor();
        let from = match direction {
            SearchDirection::Forward => buffer_snapshot.resolve_anchor(&sel.end),
            SearchDirection::Reverse => buffer_snapshot.resolve_anchor(&sel.start),
        };
        (sel.reversed, from)
    };

    let found = {
        let editors = &mut stoat.workspaces[active].editors;
        let held = &mut stoat.search_text;
        stack_legs(direction, at, stack.len(), from)
            .into_iter()
            .find_map(|(index, leg, wrapped)| {
                let editor = editors.get_mut(stack[index].0)?;
                let snapshot = editor.display_map.snapshot();
                let text = search_text(held, snapshot.buffer_snapshot());
                // An empty match at the very start of a file selects nothing
                // and lands nowhere, so the scan goes on past it.
                let hit = leg.find(regex, &text).filter(|hit| hit.end != 0)?;
                Some((index, Hit { wrapped, ..hit }))
            })
    };
    let buffers: Vec<BufferId> = stack.iter().map(|&(_, buffer_id)| buffer_id).collect();
    keep_texts(&mut stoat.search_text, &buffers);

    let Some((index, hit)) = found else {
        return (SearchOutcome::NoMatch, None);
    };
    let outcome = match hit.wrapped {
        true => SearchOutcome::Wrapped,
        false => SearchOutcome::Landed,
    };
    let (editor_id, buffer_id) = stack[index];
    let Some(editor) = stoat.workspaces[active].editors.get_mut(editor_id) else {
        return (SearchOutcome::NoMatch, None);
    };
    let snapshot = editor.display_map.snapshot();
    let buffer_snapshot = snapshot.buffer_snapshot();
    if index == at {
        editor
            .selections
            .replace_primary(hit.start..hit.end, reversed, buffer_snapshot);
        return (outcome, None);
    }

    let displaced = (editor_id, editor.selections.shared_anchors());
    editor
        .selections
        .replace_primary(hit.start..hit.end, false, buffer_snapshot);
    super::diff_changes::focus_stack_buffer(stoat, buffer_id);
    (outcome, Some(displaced))
}

/// How one step of a stack scan reads the file of its excerpt.
#[derive(Clone, Copy)]
enum Leg {
    /// The first match at or after the offset.
    After(usize),
    /// The last match that ends at or before the offset.
    Before(usize),
    /// The last match that starts at or after the offset.
    From(usize),
}

impl Leg {
    fn find(self, regex: &CursorRegex, text: &str) -> Option<Hit> {
        let len = text.len();
        match self {
            Leg::After(at) => next_match_at_or_after(regex, text, at.min(len)),
            Leg::Before(end) => last_match_in(regex, text, 0..end.min(len)),
            Leg::From(start) => last_match_in(regex, text, start.min(len)..len),
        }
    }
}

/// The steps of a stack scan from `from` in the excerpt at `at`, as
/// `(excerpt, leg, wrapped)` in the order the scan takes them.
///
/// A forward scan reads the rest of the focused file, then the excerpts after
/// it, and wraps to the excerpts before it and the start of the focused file. A
/// reverse scan mirrors it, with the nearest excerpt first. With one excerpt
/// the steps are the scan of one buffer.
fn stack_legs(
    direction: SearchDirection,
    at: usize,
    len: usize,
    from: usize,
) -> Vec<(usize, Leg, bool)> {
    let mut legs = Vec::with_capacity(len + 1);
    match direction {
        SearchDirection::Forward => {
            legs.push((at, Leg::After(from), false));
            legs.extend((at + 1..len).map(|index| (index, Leg::After(0), false)));
            legs.extend((0..at).map(|index| (index, Leg::After(0), true)));
            legs.push((at, Leg::After(0), true));
        },
        SearchDirection::Reverse => {
            legs.push((at, Leg::Before(from), false));
            legs.extend(
                (0..at)
                    .rev()
                    .map(|index| (index, Leg::Before(usize::MAX), false)),
            );
            legs.extend(
                (at + 1..len)
                    .rev()
                    .map(|index| (index, Leg::Before(usize::MAX), true)),
            );
            legs.push((at, Leg::From(from), true));
        },
    }
    legs
}

/// The whole text of `buffer`, from `held` when it holds that buffer at its
/// current version, and otherwise collected from the rope and held, in place of
/// any older text of that buffer.
fn search_text(held: &mut Vec<SearchText>, buffer: &MultiBufferSnapshot) -> Arc<String> {
    let id = buffer.buffer_id();
    if let Some(text) = held
        .iter()
        .find(|text| text.buffer == id && text.version == buffer.version())
    {
        return Arc::clone(&text.text);
    }

    let rope = buffer.rope();
    let mut text = String::with_capacity(rope.len());
    text.extend(rope.chunks());
    let text = Arc::new(text);
    let entry = SearchText {
        buffer: id,
        version: buffer.version(),
        text: Arc::clone(&text),
    };
    match held.iter_mut().find(|held| held.buffer == id) {
        Some(slot) => *slot = entry,
        None => held.push(entry),
    }
    text
}

/// Drop the held text of every buffer outside `buffers`, the buffers that the
/// last scan covers.
fn keep_texts(held: &mut Vec<SearchText>, buffers: &[BufferId]) {
    held.retain(|text| buffers.contains(&text.buffer));
}

/// A match a search step reached, and whether the scan ran off the end of the
/// buffer and resumed from the other side to get there.
///
/// The wrap travels with the span because only the scan that did it knows it
/// happened, and `n` reports it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Hit {
    start: usize,
    end: usize,
    wrapped: bool,
}

/// The first match at or after `from`, wrapping to the start of the buffer when
/// nothing lies ahead.
///
/// `from` is the primary selection's end, so the match it currently covers is
/// already behind the bound and a repeat advances.
fn find_forward(regex: &CursorRegex, text: &str, from: usize) -> Option<Hit> {
    if let Some(hit) = next_match_at_or_after(regex, text, from.min(text.len())) {
        return Some(hit);
    }
    next_match_at_or_after(regex, text, 0).map(|hit| Hit {
        wrapped: true,
        ..hit
    })
}

/// The last match ending at or before `from`, or the last in the rest of the
/// file when there is none, so a reverse search wraps around.
///
/// `from` is the primary selection's start, and a match reaching past it covers
/// ground the cursor already stands on, so a repeat lands on the match it just
/// left. Bounding the scan rather than filtering its results is what excludes
/// one, since a match has to fit inside the bound to count at all.
///
/// The bound moves the match span alone, so an assertion in the pattern still
/// reads the text on either side of it and the offsets stay buffer offsets.
///
/// The wrap arm scans from `from` afresh rather than reading on from the first
/// scan, so a run of overlapping candidates aligns from the cursor.
fn find_reverse(regex: &CursorRegex, text: &str, from: usize) -> Option<Hit> {
    let from = from.min(text.len());
    if let Some(hit) = last_match_in(regex, text, 0..from) {
        return Some(hit);
    }
    last_match_in(regex, text, from..text.len()).map(|hit| Hit {
        wrapped: true,
        ..hit
    })
}

/// The last match of `regex` that fits inside `range` of `text`.
///
/// The bound moves the match span alone, so an assertion in the pattern still
/// reads the text on either side of it, and the offsets stay buffer offsets.
/// The hit is never marked as wrapped.
fn last_match_in(regex: &CursorRegex, text: &str, range: Range<usize>) -> Option<Hit> {
    regex
        .find_iter(Input::new(text.as_bytes()).range(range))
        .last()
        .map(|m| Hit {
            start: m.start(),
            end: m.end(),
            wrapped: false,
        })
}

/// The first regex match whose start is at or after `at`.
///
/// The scan is bounded to `at..` on the input rather than by slicing, so the
/// offsets it reports are buffer offsets. A zero-width pattern still reports a
/// match before the bound, which is why the start is checked.
///
/// The hit is never marked as wrapped. Only the caller knows whether this scan
/// is the first one or the one that resumed from the buffer's start.
fn next_match_at_or_after(regex: &CursorRegex, text: &str, at: usize) -> Option<Hit> {
    if at > text.len() {
        return None;
    }
    let m = regex.find(Input::new(text.as_bytes()).range(at..text.len()))?;
    if m.start() >= at {
        Some(Hit {
            start: m.start(),
            end: m.end(),
            wrapped: false,
        })
    } else {
        None
    }
}

/// The smart-case setting, defaulting to enabled.
pub(crate) fn smart_case(stoat: &Stoat) -> bool {
    stoat.settings.search_smart_case.unwrap_or(true)
}

/// Whether `pattern` matches any case, given the smart-case setting.
///
/// A pattern typed without any uppercase character carries no evidence the case
/// matters, and lowercase is what a hurried search looks like. One uppercase
/// character is a deliberate reach for shift, so the whole pattern turns
/// case-sensitive.
///
/// The rule lives here rather than at each call site so both compile paths
/// answer the same way, and the buffer search and the code search agree about
/// what matched.
fn case_insensitive(pattern: &str, smart_case: bool) -> bool {
    smart_case && !pattern.chars().any(char::is_uppercase)
}

/// Compile `pattern` into a [`regex::Regex`] with multiline mode on,
/// so `^` and `$` match line boundaries inside the buffer text.
pub(crate) fn compile_search_regex(
    pattern: &str,
    smart_case: bool,
) -> Result<regex::Regex, regex::Error> {
    regex::RegexBuilder::new(pattern)
        .multi_line(true)
        .case_insensitive(case_insensitive(pattern, smart_case))
        .build()
}

/// Compile `pattern` for the engine that matches over a rope's chunks, with the
/// same multiline and case modes [`compile_search_regex`] uses.
///
/// The two exist side by side because they suit different haystacks. This one
/// searches the buffer without flattening it. The plain one is what the code
/// search runs over the text of each file it reads.
pub(crate) fn compile_cursor_regex(pattern: &str, smart_case: bool) -> Option<CursorRegex> {
    CursorRegex::builder()
        .syntax(
            syntax::Config::new()
                .multi_line(true)
                .case_insensitive(case_insensitive(pattern, smart_case)),
        )
        .build(pattern)
        .ok()
}

#[cfg(test)]
mod tests {

    use crate::{
        buffer::{BufferId, TextBuffer},
        multi_buffer::MultiBuffer,
    };
    use std::sync::{Arc, RwLock};

    /// A match the scan reached without wrapping.
    fn hit(start: usize, end: usize) -> Option<super::Hit> {
        Some(super::Hit {
            start,
            end,
            wrapped: false,
        })
    }

    /// A match the scan reached only by running off one end of the buffer and
    /// resuming from the other.
    fn wrapped_hit(start: usize, end: usize) -> Option<super::Hit> {
        Some(super::Hit {
            start,
            end,
            wrapped: true,
        })
    }

    /// A forward search resumes from the byte after the cursor, which is inside
    /// the character whenever the cursor sits on a multibyte one.
    ///
    /// The scan is handed that mid-character byte as its lower bound and still
    /// reports the next match, rather than panicking on it or stepping over a
    /// match to reach a boundary. Every other search test is ASCII, where the
    /// byte after the cursor is always a character boundary and this cannot
    /// come up.
    #[test]
    fn find_forward_resumes_from_inside_a_multibyte_character() {
        let text = "\u{FC}ber \u{FC}ber";
        let regex = super::compile_cursor_regex("\u{FC}ber", false).expect("valid regex");

        // A selection covering the umlaut at 0 ends at 2, so the scan starts
        // there. The bound lands mid-character whenever a caller hands over an
        // offset the buffer clipped differently.
        assert_eq!(
            super::find_forward(&regex, text, 1),
            hit(6, 11),
            "a start inside the umlaut still reaches the next match",
        );
        assert_eq!(
            super::find_forward(&regex, text, 11),
            wrapped_hit(0, 5),
            "and with nothing after it, wraps rather than stalling there",
        );

        // Four bytes wide, so a start one byte in falls inside the character.
        let wide = "\u{1F600}x\u{1F600}x";
        let regex = super::compile_cursor_regex("x", false).expect("valid regex");
        assert_eq!(super::find_forward(&regex, wide, 1), hit(4, 5));
        assert_eq!(super::find_forward(&regex, wide, 6), hit(9, 10));
    }

    /// Case-insensitive search folds non-ASCII pairs, not just ASCII ones.
    #[test]
    fn find_forward_folds_non_ascii_case() {
        let text = "a\u{FC}b";
        let regex = super::compile_cursor_regex("(?i)\u{DC}", false).expect("valid regex");
        assert_eq!(
            super::find_forward(&regex, text, 0),
            hit(1, 3),
            "an uppercase umlaut pattern matches the lowercase one",
        );

        let sensitive = super::compile_cursor_regex("\u{DC}", false).expect("valid regex");
        assert_eq!(
            super::find_forward(&sensitive, text, 0),
            None,
            "and without the flag it does not, so the fold is what matched",
        );
    }

    /// An empty pattern reports a character boundary, never a byte inside a
    /// character.
    ///
    /// It matches everywhere, so the offset it reports is decided entirely by
    /// where the scan is allowed to start. From a cursor on a multibyte
    /// character that lower bound is mid-character, and what comes back is the
    /// boundary after it.
    #[test]
    fn find_forward_with_an_empty_pattern_reports_a_boundary() {
        let text = "\u{FC}ber \u{FC}ber";
        let regex = super::compile_cursor_regex("", false).expect("valid regex");
        assert_eq!(
            super::find_forward(&regex, text, 1),
            hit(2, 2),
            "the boundary after the umlaut, not the byte inside it",
        );
    }

    /// A match counts only where it ends at or before the cursor, so pin the
    /// ordinary pick, the two ways a match reaches past the bound, and the
    /// wrap-around, against a buffer with matches either side of the cursor.
    ///
    /// A match the cursor stands inside covers ground already read, so taking
    /// it lands a repeat back where it started.
    #[test]
    fn find_reverse_picks_the_last_match_before_the_cursor() {
        let regex = super::compile_cursor_regex("ab", false).expect("valid regex");
        let text = "ab..ab..ab";

        assert_eq!(
            super::find_reverse(&regex, text, 8),
            hit(4, 6),
            "the nearest match before the cursor wins, not the first or last",
        );
        assert_eq!(
            super::find_reverse(&regex, text, 9),
            hit(4, 6),
            "the match at 8 straddles the cursor, so the one before it answers",
        );
        assert_eq!(
            super::find_reverse(&regex, text, 5),
            hit(0, 2),
            "and a match ending one byte past the cursor is out on the same rule",
        );
        assert_eq!(
            super::find_reverse(&regex, text, 0),
            wrapped_hit(8, 10),
            "with nothing before the cursor it wraps to the last match",
        );
        assert_eq!(super::find_reverse(&regex, "nope", 2), None);
    }

    /// The wrap scan starts at the cursor, so a run of overlapping candidates
    /// lines up from there.
    ///
    /// A scan answers non-overlapping matches, and where it starts decides
    /// which ones those are. Over four `a`s the pattern matches at 0 and 2 from
    /// the buffer's start, but at 1 alone from the cursor, and the last of those
    /// two runs is a different span.
    #[test]
    fn a_wrapping_reverse_search_aligns_its_matches_from_the_cursor() {
        let regex = super::compile_cursor_regex("aa", false).expect("valid regex");
        let text = "aaaa";

        assert_eq!(
            super::find_reverse(&regex, text, 1),
            wrapped_hit(1, 3),
            "the run starts at the cursor, so it reaches 1..3 and stops",
        );
    }

    /// Chunks are far smaller than the file, so a match near the end of one
    /// spans the boundary into the next. The scan reads the held text that
    /// the chunks were joined into, and nothing else here reaches past a
    /// single chunk, so without this the join is untested.
    #[test]
    fn a_match_straddling_a_chunk_boundary_is_found_either_way() {
        let mut text = String::new();
        for row in 0..80 {
            text.push_str(&format!("filler line {row} with some words on it\n"));
        }
        let at = text.len();
        text.push_str("the needle_in_a_haystack sits here\n");
        for row in 0..80 {
            text.push_str(&format!("trailing line {row}\n"));
        }

        let buffer = TextBuffer::with_text(BufferId::new(0), &text);
        let snapshot = MultiBuffer::singleton(Arc::new(RwLock::new(buffer))).snapshot();
        let held = super::search_text(&mut Vec::new(), &snapshot);
        let needle = "needle_in_a_haystack";
        let regex = super::compile_cursor_regex(needle, false).expect("valid regex");
        let target = at + "the ".len();
        let end = target + needle.len();

        assert!(
            snapshot.rope().chunks().count() > 1,
            "the fixture has to span chunks for this to test anything"
        );
        assert_eq!(
            super::find_forward(&regex, &held, 0),
            hit(target, end),
            "found walking forward from the start"
        );
        assert_eq!(
            super::find_reverse(&regex, &held, held.len()),
            hit(target, end),
            "and walking back from the end"
        );
        assert_eq!(
            super::find_forward(&regex, &held, end),
            wrapped_hit(target, end),
            "and wrapping round when the selection covers it"
        );
    }
}
