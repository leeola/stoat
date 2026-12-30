//! The prompts that type a pattern or a shell command, the search state that
//! outlives them, and the compilers that turn a typed pattern into a regex.
//!
//! `Stoat` holds each open prompt's input state, and the status bar paints the
//! open prompt through [`prompt_display`]. The last search keeps its direction
//! and its compiled pattern, so `n` and `N` repeat it without a rebuild.
//!
//! The search prompt, the regex select and split prompts, the selection
//! filter, and the code search all compile through one smart-case rule, so
//! they agree about what a pattern matches.

use crate::{
    app::Stoat,
    buffer::BufferId,
    diff_changes::{DiffChangesId, StackHold},
    editor_state::EditorId,
    editor_view::ViewPlace,
    fold_reveal::PeekedFolds,
    input_view::InputView,
    jumplist::JumpEntry,
};
use regex_cursor::{engines::meta, regex_automata::util::syntax};
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, sync::Arc};
use stoat_text::{Anchor, Selection};

/// The search pattern compiled for the engine that matches over a rope or over
/// one byte slice.
pub type CursorRegex = meta::Regex;

/// The selections of an excerpt editor that a search landing replaced, which
/// the prompt puts back when its preview leaves that excerpt.
pub type Displaced = (EditorId, Arc<[Selection<Anchor>]>);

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
    pub fn flipped(self) -> Self {
        match self {
            Self::Forward => Self::Reverse,
            Self::Reverse => Self::Forward,
        }
    }
}

/// Persisted query + direction from the most recent submitted search.
///
/// `SearchNext` and `SearchPrev` consume this. It clears when the search input
/// is cancelled with an empty submit.
#[derive(Clone, Debug)]
pub struct LastSearch {
    pub query: String,
    pub direction: SearchDirection,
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

/// The open prompt as the status bar paints it.
///
/// The prompt is the only thing on screen that shows the typed text, so it
/// carries the caret position as well as the text. A snapshot rather than a
/// borrow of the input state, because the caret resolves through a mutable
/// workspace and the frame holds that borrow for the whole paint.
pub struct StatusPrompt {
    /// What the prompt is for, painted ahead of the text. A search shows `/`
    /// or `?` for its direction, and every other prompt shows a word and a
    /// colon, such as `select:`, `keep:` or `pipe:`.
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
///
/// A workspace holds the texts of its own buffers. Buffer ids and versions
/// repeat across workspaces, so a text that all of them shared would answer for
/// another file.
pub struct SearchText {
    pub buffer: BufferId,
    pub version: u64,
    pub text: Arc<String>,
}

impl SearchText {
    /// Drop the text of `buffer` from `held`, so a closed buffer's text does
    /// not outlive it.
    pub(crate) fn forget(held: &mut Vec<SearchText>, buffer: BufferId) {
        held.retain(|text| text.buffer != buffer);
    }
}

/// Where a prompt found the view that it opened over, which each preview starts
/// from.
///
/// It belongs to that view alone. The reader can focus another pane while the
/// prompt is open, and a prompt that goes on there takes another origin.
pub struct PromptOrigin {
    /// The editor of the pane, or over a changes view the one of its focused
    /// excerpt.
    ///
    /// Recomputing every preview from [`Self::selections`], rather than from
    /// wherever the last one landed, is what lets backspace walk a pattern back.
    /// The preview for `fo` is the same whether the user typed up to it or deleted
    /// down to it.
    pub editor: EditorId,
    pub buffer: BufferId,
    /// The changes view that shows [`Self::editor`], or `None` for a pane's own
    /// editor.
    ///
    /// A preview that lands in another excerpt moves the focus there, so a restore
    /// gives the excerpt of [`Self::buffer`] the focus first.
    pub stack: Option<DiffChangesId>,
    /// Whether the view was in select mode, where the match of a search joins the
    /// selections rather than replaces the primary.
    pub extend: bool,
    pub selections: Arc<[Selection<Anchor>]>,
    /// Where the view stood, or `None` for a changes view with no paint yet.
    pub view: Option<OriginView>,
    /// The jumplist entry for the origin, which a submit pushes once the pattern
    /// compiles, as the Helix regex prompt does. By then the cursor stands on the
    /// preview's landing.
    pub jump: Option<JumpEntry>,
}

/// Where the view of a [`PromptOrigin`] stood.
#[derive(Clone, Copy)]
pub enum OriginView {
    Editor(ViewPlace),
    /// A changes view, whose excerpts scroll as one stack.
    Stack(StackHold),
}

/// Active state while the user is typing a search query into the
/// input modal. Disposed by `search_submit` / `search_cancel`.
///
/// Each keystroke restores the selections of [`Self::origin`] and jumps again
/// from them, so a preview never builds on the previous preview's landing. The
/// view follows each landing from where it stands.
pub struct SearchInputState {
    pub input: InputView,
    pub direction: SearchDirection,
    /// `None` when no editor was focused.
    ///
    /// Its view is restored only when the query stops matching and on cancel, so
    /// an emptied prompt glides back to where the search started.
    pub origin: Option<PromptOrigin>,
    /// The query the live preview last ran for.
    ///
    /// The preview syncs once per frame, so without this every idle frame
    /// redoes the restore-and-jump for a query that has not changed.
    pub previewed: Option<String>,
    /// The selections of another excerpt that the last preview replaced.
    ///
    /// The next keystroke, Escape, and Enter give them back before the jump
    /// runs again from the origin, so a preview leaves no trace in a file it
    /// moves away from.
    pub displaced: Option<Displaced>,
    /// The folds that the last preview opened to show its landing.
    ///
    /// The next keystroke folds again the ones that its preview leaves, and
    /// Escape folds all of them. Enter leaves the ones over its landing open.
    pub peeked: PeekedFolds,
}

/// Whether the regex modal splits selections at matches or replaces them with
/// the matches. The modal, input state, and submit path are shared. Only the
/// transform differs, which the preview and the submit both apply.
#[derive(Copy, Clone)]
pub enum RegexSelectKind {
    Split,
    Select,
}

/// Active state while the user types the regex pattern into the input modal,
/// for either splitting on or selecting matches. Disposed by `submit` /
/// `cancel`.
pub struct SplitSelectionInputState {
    pub input: InputView,
    pub kind: RegexSelectKind,
    /// `None` when no editor was focused.
    ///
    /// Its view is restored when the pattern is empty or does not compile, when a
    /// select finds no match, and on cancel. Any other pattern leaves the view to
    /// follow its landing from where it stands.
    pub origin: Option<PromptOrigin>,
    /// The pattern the live preview last ran for.
    ///
    /// The preview syncs once per frame, so without this every idle frame
    /// redoes the restore and the transform for a pattern that has not changed.
    pub previewed: Option<String>,
    /// The previews shown since the prompt opened, newest first.
    ///
    /// A Backspace back to an earlier pattern installs the set that pattern
    /// showed rather than scanning the selections again.
    pub shown: VecDeque<ShownPreview>,
    /// The folds that the last preview opened to show its landing, as
    /// [`SearchInputState::peeked`] holds them for a search.
    pub peeked: PeekedFolds,
}

/// The set that one pattern's preview installed, kept for a return to the
/// pattern.
pub struct ShownPreview {
    pub pattern: String,
    pub editor: EditorId,
    /// The version of the buffer the preview ran over. An edit while the prompt
    /// is open changes what the pattern matches.
    pub version: u64,
    /// `None` when the pattern selected nothing and the preview showed the
    /// origin.
    pub selections: Option<Arc<[Selection<Anchor>]>>,
}

/// Active state while the user is typing the keep- or remove-
/// selections regex into the input modal. The `remove` flag picks
/// between the two operations at submit time.
pub struct FilterSelectionsInputState {
    pub input: InputView,
    pub remove: bool,
    /// `None` when no editor was focused.
    ///
    /// The prompt previews nothing, so its view and its selections change only by
    /// a press or a scroll under it. The submit filters these selections, and a
    /// cancel gives them back with the view.
    pub origin: Option<PromptOrigin>,
}

/// Which shell-integration operation the input modal will perform on
/// submit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellAction {
    Pipe,
    PipeTo,
    InsertOutput,
    AppendOutput,
    KeepPipe,
}

/// Active state while the user is typing the shell command.
pub struct ShellInputState {
    pub input: InputView,
    pub action: ShellAction,
}

/// The open search, regex, selection filter or shell prompt, or `None` when no
/// such input is open.
///
/// Takes `&mut Stoat` because resolving the caret snapshots the input editor's
/// display map, so the frame must call it before it borrows the workspace.
pub fn prompt_display(stoat: &mut Stoat) -> Option<StatusPrompt> {
    let (label, editor_id, text) = {
        let (label, input) = open_prompt(stoat)?;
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

/// The label and the input of the prompt that [`prompt_display`] shows.
fn open_prompt(stoat: &Stoat) -> Option<(&'static str, &InputView)> {
    if let Some(state) = &stoat.search_input {
        let label = match state.direction {
            SearchDirection::Forward => "/",
            SearchDirection::Reverse => "?",
        };
        return Some((label, &state.input));
    }
    if let Some(state) = &stoat.split_selection_input {
        let label = match state.kind {
            RegexSelectKind::Select => "select:",
            RegexSelectKind::Split => "split:",
        };
        return Some((label, &state.input));
    }
    if let Some(state) = &stoat.filter_selections_input {
        let label = if state.remove { "remove:" } else { "keep:" };
        return Some((label, &state.input));
    }

    let state = stoat.shell_input.as_ref()?;
    let label = match state.action {
        ShellAction::Pipe => "pipe:",
        ShellAction::PipeTo => "pipe-to:",
        ShellAction::InsertOutput => "insert-output:",
        ShellAction::AppendOutput => "append-output:",
        ShellAction::KeepPipe => "keep-pipe:",
    };
    Some((label, &state.input))
}

/// The smart-case setting, defaulting to enabled.
pub fn smart_case(stoat: &Stoat) -> bool {
    stoat.settings.search_smart_case.unwrap_or(true)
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
pub fn compile_cursor_regex(pattern: &str, smart_case: bool) -> Option<CursorRegex> {
    CursorRegex::builder()
        .syntax(
            syntax::Config::new()
                .multi_line(true)
                .case_insensitive(case_insensitive(pattern, smart_case)),
        )
        .build(pattern)
        .ok()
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
