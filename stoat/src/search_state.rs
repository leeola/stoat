//! The search state that the workspace, the state file, and the status bar
//! read, and the compilers that turn a typed pattern into a regex.
//!
//! The last search keeps its direction and its compiled pattern, so `n` and
//! `N` repeat it without a rebuild. The search prompt, the regex select and
//! split prompts, the selection filter, and the code search all compile
//! through one smart-case rule, so they agree about what a pattern matches.

use crate::app::Stoat;
use regex_cursor::{engines::meta, regex_automata::util::syntax};
use serde::{Deserialize, Serialize};

/// The search pattern compiled for the engine that matches over a rope or over
/// one byte slice.
pub(crate) type CursorRegex = meta::Regex;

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
    pub(crate) fn flipped(self) -> Self {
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
    ///
    /// [`prompt_display`]: crate::action_handlers::search::prompt_display
    pub cursor: usize,
}

/// The smart-case setting, defaulting to enabled.
pub(crate) fn smart_case(stoat: &Stoat) -> bool {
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
