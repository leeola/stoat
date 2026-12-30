//! Editor autocomplete (LSP, path, word). This module owns the
//! shared [`CompletionSource`] enum, the unified [`CompletionItem`]
//! shape every source produces, and the dispatch entry that asks
//! each source whether the current cursor context invites it.
//!
//! Per-source fetch routines (path entries via
//! [`crate::host::FsHost`], LSP completion via
//! [`crate::host::LspHost`], rope-walk word source) live in
//! sibling submodules.

pub mod accept;
pub mod lsp;
pub mod path;
pub mod preview;
pub mod request;
pub mod resolve;
pub mod snippet;
pub mod word;

use crate::{
    buffer::TextBufferSnapshot,
    fuzzy::{self, Pattern},
};
use ratatui::layout::Rect;
use std::{ops::Range, sync::Arc};
use stoat_text::{Anchor, Bias, char_is_mark, char_is_word};

/// Identifies which subsystem produced a completion item; consumed
/// by the dispatch entry to decide whether the source applies in
/// the current cursor context, and by the popup renderer to badge
/// each row by origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompletionSource {
    /// Items returned by `textDocument/completion` from the active
    /// LSP server.
    Lsp,
    /// Filesystem entries when the cursor sits on a path-like
    /// prefix.
    Path,
    /// Word-shaped tokens scraped from the focused buffer's rope.
    Word,
}

/// High-level category badge shared across sources. The popup
/// paints a one- or two-letter glyph derived from this; LSP
/// completion items map to the closest variant, the path source
/// uses [`CompletionItemKind::File`] / [`CompletionItemKind::Folder`],
/// the word source uses [`CompletionItemKind::Other`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionItemKind {
    Function,
    Method,
    Variable,
    Field,
    Module,
    Class,
    Struct,
    Enum,
    Constant,
    Keyword,
    File,
    Folder,
    Snippet,
    Other,
}

/// One row in the completion popup. The unified shape lets the
/// popup renderer, the acceptance handler, and the persistence
/// layer treat every source identically; per-source extras (LSP
/// text edits, snippet placeholders) extend this struct as the
/// items 85/89 land them.
#[derive(Debug, Clone, PartialEq)]
pub struct CompletionItem {
    /// The text the popup renders for this row.
    pub label: String,
    /// Which source produced the item.
    pub source: CompletionSource,
    /// Optional badge category. Sources omit when they cannot infer
    /// one; the popup falls back to a blank gutter.
    pub kind: Option<CompletionItemKind>,
    /// Single-line summary painted dimmed beside the label when
    /// the terminal width permits.
    pub detail: Option<String>,
    /// Longer documentation for the item, shown in the popup detail
    /// footer. LSP items often leave this `None` until resolved via
    /// [`crate::host::LspHost::completion_resolve`]. Non-LSP sources
    /// never set it.
    pub documentation: Option<String>,
    /// The span of source-buffer text acceptance replaces, anchored so it
    /// still names that text after the reader types on.
    ///
    /// Sources scope this to the current prefix at minimum; LSP items widen it
    /// to the server's `text_edit.range`. Each source mints it via
    /// [`anchor_range`] against the snapshot it read.
    pub replace_range: Range<Anchor>,
    /// The text in front of the popup's prefix that the item is matched by
    /// as well, such as `background-` where accepting it replaces the whole
    /// of a typed `background-c`. `None` for an item that is matched by the
    /// prefix alone.
    pub lead: Option<String>,
    /// Text inserted into the buffer when the user accepts this
    /// row.
    pub insert_text: String,
    /// `true` when [`Self::insert_text`] uses LSP snippet syntax
    /// (`$N`, `${N}`, `${N:default}`). Acceptance routes snippets
    /// through [`crate::completion::snippet::parse`] to expand
    /// placeholders into multi-cursor selections; non-snippet items
    /// insert the text verbatim.
    pub is_snippet: bool,
    /// The raw server item for an LSP source, retained so the popup
    /// can issue `completionItem/resolve` for the selected row.
    /// `None` for non-LSP sources.
    pub lsp_item: Option<Box<lsp_types::CompletionItem>>,
    /// The registry name of the server that produced an LSP item, so
    /// `completionItem/resolve` and additional-text-edit resolution route back
    /// to it when several servers contribute completions. `None` for non-LSP
    /// sources.
    ///
    /// Shared rather than owned per item, since a server's whole answer names
    /// the same one and a large answer runs to thousands of items.
    pub server: Option<Arc<str>>,
}

impl CompletionItem {
    /// The pattern that this item is matched by while the popup's prefix is
    /// `prefix`, `None` where nothing is typed for it.
    pub fn pattern(&self, prefix: &str) -> Option<Pattern> {
        match &self.lead {
            Some(lead) => self.source.pattern(&format!("{lead}{prefix}")),
            None => self.source.pattern(prefix),
        }
    }

    /// The text that [`Self::pattern`] is matched against, which is the
    /// `filterText` where a server set one and the label otherwise.
    pub fn match_text(&self) -> &str {
        self.lsp_item
            .as_ref()
            .and_then(|lsp| lsp.filter_text.as_deref())
            .unwrap_or(&self.label)
    }
}

/// In-flight completion popup. Held on
/// [`crate::Stoat::pending_completion`] while the popup is showing;
/// the trigger pipeline (item 83) replaces the items as the prefix
/// changes and clears the field when the cursor leaves the text that
/// the items replace; the acceptance handler (item 89) consumes the
/// entry on `Enter`.
#[derive(Debug, Clone, PartialEq)]
pub struct CompletionPopup {
    /// Every item the sources answered with, in the order they answered.
    ///
    /// Held once and never reordered. A keystroke narrows the popup by
    /// rewriting [`Self::matches`], which moves four bytes per row rather than
    /// a struct of four `String`s, and a large answer runs to thousands of
    /// rows. Shared so a request that merges into this list moves the survivors
    /// rather than copying them.
    ///
    /// Read through [`Self::rows`] or [`Self::row`]. Indexing this directly
    /// reads an item the popup is not showing, in an order it is not showing
    /// them in.
    pub items: Arc<[CompletionItem]>,
    /// The rows the popup paints, as `(index into items, score)`, in display
    /// order.
    ///
    /// The score is kept beside the index because ranking reads it and
    /// scoring is the same pass that decides the match, so a caller that
    /// narrows has it already.
    pub matches: Vec<(u32, u32)>,
    /// The selected row, as an index into [`Self::matches`].
    ///
    /// `None` until a selection key moves onto a row, so that typing on never
    /// accepts a row the reader did not choose.
    pub selected_idx: Option<usize>,
    /// Byte offset in the buffer the popup is anchored to. The
    /// renderer maps this to a screen cell via the focused editor's
    /// display map.
    ///
    /// The text that the items are matched by starts here, which is ahead
    /// of [`Self::prefix_range`] by the longest [`CompletionItem::lead`].
    pub anchor_offset: usize,
    /// Byte range the popup matches against, which starts at the word that
    /// the sources were asked for and ends at the cursor.
    ///
    /// It can hold more than that word. A name such as `map-indexed` keeps
    /// the popup of its first word open behind the `-`.
    pub prefix_range: Range<usize>,
    /// The text these items were fetched for.
    ///
    /// Kept alongside the range because the range moves with the buffer as the
    /// reader types on, so it cannot say what the items already answer. Typing
    /// a longer prefix that starts with this one asks a narrower question than
    /// the items were fetched for, which they can answer without asking again.
    pub prefix: String,
    /// Servers that marked their list incomplete, meaning they stopped early
    /// and want asking again rather than having the client narrow what they
    /// gave.
    ///
    /// Empty is the ordinary case and the one that lets a further keystroke be
    /// answered from these items alone. A name here means that server has more
    /// to say about a longer prefix, so it is asked again while the rest are
    /// carried across.
    pub incomplete: Vec<String>,
}

impl CompletionPopup {
    /// A popup showing every one of `items`, in the order given.
    ///
    /// The match index is built to show all of them, unscored, which is what a
    /// caller that already has the rows it wants needs. The request pipeline
    /// scores and reorders through that index rather than through the items.
    ///
    /// Every other field takes its zero value, so a caller names only what it
    /// cares about through functional update syntax.
    pub fn showing(items: Vec<CompletionItem>) -> Self {
        Self {
            matches: (0..items.len() as u32).map(|index| (index, 0)).collect(),
            items: items.into(),
            selected_idx: None,
            anchor_offset: 0,
            prefix_range: 0..0,
            prefix: String::new(),
            incomplete: Vec::new(),
        }
    }

    /// How many rows the popup shows, which is what a selection is bounded by.
    pub fn len(&self) -> usize {
        self.matches.len()
    }

    /// Whether the popup shows nothing, which is what closes it.
    pub fn is_empty(&self) -> bool {
        self.matches.is_empty()
    }

    /// The item at display row `row`, or `None` past the last one.
    pub fn row(&self, row: usize) -> Option<&CompletionItem> {
        self.items.get(self.matches.get(row)?.0 as usize)
    }

    /// The items the popup shows, in display order.
    pub fn rows(&self) -> impl Iterator<Item = &CompletionItem> {
        self.matches
            .iter()
            .filter_map(|&(index, _)| self.items.get(index as usize))
    }

    /// The selected item, or `None` when no row is selected.
    pub fn selected(&self) -> Option<&CompletionItem> {
        self.row(self.selected_idx?)
    }

    /// Selects the row `step` rows below the selected one.
    ///
    /// The step wraps past the last row to the first. With no row selected,
    /// the first row takes the selection, as the Helix menu does for its
    /// forward keys. A `step` of zero counts as one, and a step longer than
    /// the list counts as the whole list.
    pub fn select_next(&mut self, step: usize) {
        let len = self.len();
        if len == 0 {
            return;
        }
        let step = step.clamp(1, len);
        self.selected_idx = Some(self.selected_idx.map_or(0, |row| (row + step) % len));
    }

    /// Selects the row `step` rows above the selected one.
    ///
    /// The step wraps past the first row to the last. With no row selected,
    /// the selection lands `step` rows above the end, so one step selects the
    /// last row, as the Helix menu does for its backward keys. `step` counts
    /// as it does for [`Self::select_next`].
    pub fn select_prev(&mut self, step: usize) {
        let len = self.len();
        if len == 0 {
            return;
        }
        let step = step.clamp(1, len);
        self.selected_idx = Some(
            self.selected_idx
                .map_or(len - step, |row| (row + len - step) % len),
        );
    }

    /// Moves the popup with its text after an edit in front of it.
    ///
    /// The edit took the text from offset `from` to offset `to`, and the popup
    /// moves by the same distance. The end of [`Self::prefix_range`] moves no
    /// further, even with letters typed right there. The items are not matched by
    /// those yet, and a range that held them would keep the popup open over rows
    /// that do not fit.
    pub(crate) fn move_with_text(&mut self, from: usize, to: usize) {
        let moved = |at: usize| (at + to).saturating_sub(from);
        self.anchor_offset = moved(self.anchor_offset);
        self.prefix_range = moved(self.prefix_range.start)..moved(self.prefix_range.end);
    }
}

/// State the dispatch entry hands to each source so it can decide
/// whether to fire and what to match against. Borrowed view over
/// the focused buffer's rope; the caller computes prefix bounds.
pub struct CompletionContext<'a> {
    /// Byte offset of the cursor in the buffer.
    pub cursor_offset: usize,
    /// The word immediately preceding the cursor, which completions
    /// should match against. Empty behind a `.` or a `/`.
    pub prefix: &'a str,
    /// Byte range of [`Self::prefix`] in the buffer.
    pub prefix_range: Range<usize>,
    /// The path or the chain of names that ends at the cursor, such as
    /// `./src/lib` or `foo.bar`, whose last word is [`Self::prefix`].
    pub path: &'a str,
}

impl CompletionContext<'_> {
    /// The range that `text` replaces where no edit of a server says so.
    ///
    /// That is [`Self::prefix`] with the names in front of it that `text`
    /// begins with, since those would stand there twice. No rule for the chars
    /// of a name fits every language. `data.frame` is one name in some, and in
    /// others `frame` is a member of `data`.
    pub(crate) fn range_replaced_by(&self, text: &str) -> Range<usize> {
        let in_word = |ch: char| char_is_word(ch) || char_is_mark(ch);
        let ahead = self.path.strip_suffix(self.prefix).unwrap_or_default();

        let lead = ahead
            .char_indices()
            .rev()
            .map(|(at, _)| ahead.split_at(at))
            .take_while(|(_, lead)| lead.len() <= text.len())
            .filter(|(before, lead)| !(before.ends_with(in_word) && lead.starts_with(in_word)))
            .filter(|(_, lead)| {
                let start = text.get(..lead.len());
                start.is_some_and(|start| start.eq_ignore_ascii_case(lead))
            })
            .last()
            .map_or(0, |(_, lead)| lead.len());
        self.prefix_range.start - lead..self.prefix_range.end
    }
}

impl CompletionSource {
    /// Whether this source should fire given the current cursor
    /// context. Path source triggers at the end of a path; LSP
    /// and Word source trigger on identifier-shaped prefixes. Each
    /// per-source fetch routine (added in items 84-86) is
    /// responsible for returning items consistent with its
    /// predicate.
    pub fn applies(&self, ctx: &CompletionContext<'_>) -> bool {
        match self {
            CompletionSource::Path => is_path_like(ctx),
            CompletionSource::Lsp => is_identifier_like(ctx),
            CompletionSource::Word => is_identifier_like(ctx),
        }
    }

    /// The pattern that an item of this source is matched by when the
    /// reader typed `typed` for it, `None` where that asks for nothing.
    ///
    /// The path source lists a name in any case, so a path item is
    /// matched in any case too.
    pub fn pattern(&self, typed: &str) -> Option<Pattern> {
        match self {
            CompletionSource::Path => fuzzy::parse_literal(&typed.to_lowercase()),
            CompletionSource::Lsp | CompletionSource::Word => fuzzy::parse_literal(typed),
        }
    }
}

/// The on-screen rectangles of the completion popup, derived from `stoat` by
/// render's `completion_popup_layout`, plus the
/// scroll offset of the first visible row.
///
/// The popup is cursor-anchored, so the rects move with the cursor each frame.
/// Shared by the renderer and the smooth-scroll emit so the pooled list region
/// matches the painted one exactly.
pub struct CompletionLayout {
    /// The bordered popup rect.
    pub popup_area: Rect,
    /// The scrolling row region inside the border, which is also the pool
    /// region. It leaves out the footer's hairline and detail rows when a
    /// detail shows.
    pub inner: Rect,
    /// Index of the first visible item, the list's scroll offset.
    pub viewport_top: usize,
    /// The detail and documentation line of the selected row, painted on the
    /// footer row under the hairline below [`Self::inner`].
    ///
    /// `None` when no row is selected, when the selected row has neither, or
    /// when the box leaves no list row above the footer.
    pub detail: Option<String>,
}

/// What a computed completion geometry is only valid for.
///
/// The frame tick carries the cursor and the pane rects, which move once a
/// frame at most. The rest is the popup itself, because a caller that changes
/// the popup and emits again without a repaint asks for geometry the paint
/// never produced, and the tick alone hands it the previous answer.
///
/// The labels are not hashed. A re-query is what replaces them, and it bumps
/// the generation.
#[derive(PartialEq)]
pub struct LayoutKey {
    pub tick: u64,
    pub generation: u64,
    /// The popup's own geometry inputs, or `None` when no popup is open.
    pub popup: Option<(usize, Option<usize>, Range<usize>, usize)>,
}

/// One frame's completion geometry, so the frame's two consumers compute it
/// once between them.
///
/// The paint and the pool emit both need the same rects, and both run inside a
/// single Redraw. Producing them locks the focused buffer for the match prefix
/// and measures every visible label, which is what makes computing them twice
/// worth avoiding.
///
/// `layout` is `None` when no popup shows that frame. That answer is kept
/// rather than treated as an empty memo, since establishing it costs the second
/// consumer the same work all over again.
pub struct CompletionLayoutMemo {
    pub key: LayoutKey,
    pub layout: Option<(String, CompletionLayout)>,
}

/// Returns the sources that apply, in priority order
/// (Path, then Lsp, then Word). The popup state (item 87) and the
/// request pipeline (item 83) call this to decide which sources to
/// ask for items on each keystroke.
pub fn applicable_sources(ctx: &CompletionContext<'_>) -> Vec<CompletionSource> {
    let mut sources = Vec::with_capacity(3);
    for source in [
        CompletionSource::Path,
        CompletionSource::Lsp,
        CompletionSource::Word,
    ] {
        if source.applies(ctx) {
            sources.push(source);
        }
    }
    sources
}

/// Anchor the byte range a source measured against the snapshot it measured it
/// on, giving [`CompletionItem::replace_range`].
///
/// The reader keeps typing while the request is in flight, and the popup then
/// outlives several more keystrokes, so byte offsets frozen at fetch name the
/// wrong text by the time `Tab` reaches them -- a mid-character offset at worst,
/// and a span that misses what was typed since at best.
///
/// The start biases left and the end right, so text typed at either edge of the
/// span joins what acceptance replaces rather than being left stranded beside
/// it. A zero-width range (a server insert, a fresh path segment) grows the same
/// way, which is what lets it swallow the characters typed after it opened.
pub(crate) fn anchor_range(buffer: &TextBufferSnapshot, range: Range<usize>) -> Range<Anchor> {
    buffer.anchor_at(range.start, Bias::Left)..buffer.anchor_at(range.end, Bias::Right)
}

/// A replace range for fixtures that never accept the item they build.
#[cfg(any(test, feature = "test-support"))]
pub fn unused_replace_range() -> Range<Anchor> {
    Anchor::min()..Anchor::min()
}

/// Where an item's replace range sits in the text it was minted against.
#[cfg(test)]
pub(crate) fn replace_offsets(buffer: &TextBufferSnapshot, item: &CompletionItem) -> Range<usize> {
    buffer.resolve_anchor(&item.replace_range.start)..buffer.resolve_anchor(&item.replace_range.end)
}

/// The range a source mints for `range` in the focused buffer.
///
/// Tests that install a popup directly skip the request pipeline, so they have
/// no snapshot of their own to mint against.
#[cfg(any(test, feature = "test-support"))]
pub fn anchor_range_in_focused(stoat: &crate::app::Stoat, range: Range<usize>) -> Range<Anchor> {
    let (_, buffer_id) = stoat.focused_editor_ids().expect("focused editor");
    let ws = stoat.active_workspace();
    let buffer = ws.buffers.get(buffer_id).expect("buffer present");
    let guard = buffer.read().expect("buffer lock");
    anchor_range(&guard.snapshot, range)
}

/// Path detection. Returns true when the text in front of the cursor
/// contains a `/`, whether or not a name is typed behind it, and for a
/// `~` right in front of the cursor.
fn is_path_like(ctx: &CompletionContext<'_>) -> bool {
    ctx.path.contains('/') || ctx.path.ends_with('~')
}

/// Identifier-like prefix detection. Matches non-empty prefixes
/// that start with an alphabetic character or `_` and continue with
/// alphanumerics, `_`, or combining marks. A name behind a `/` is
/// rejected, since the Path source answers it instead.
fn is_identifier_like(ctx: &CompletionContext<'_>) -> bool {
    let mut chars = ctx.prefix.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if ctx.path.contains('/') || !(first.is_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| char_is_word(c) || char_is_mark(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx<'a>(path: &'a str, prefix: &'a str) -> CompletionContext<'a> {
        let cursor_offset = path.len();
        let prefix_start = cursor_offset.saturating_sub(prefix.len());
        CompletionContext {
            cursor_offset,
            prefix,
            prefix_range: prefix_start..cursor_offset,
            path,
        }
    }

    #[test]
    fn path_like_triggers_on_dot_slash() {
        assert!(is_path_like(&ctx("./", "")));
    }

    #[test]
    fn path_like_triggers_on_dot_dot_slash() {
        assert!(is_path_like(&ctx("../", "")));
    }

    #[test]
    fn path_like_triggers_on_root_slash() {
        assert!(is_path_like(&ctx("/", "")));
    }

    #[test]
    fn path_like_triggers_on_tilde() {
        assert!(is_path_like(&ctx("~", "")));
    }

    #[test]
    fn path_like_triggers_when_prefix_contains_slash() {
        assert!(is_path_like(&ctx("foo/bar", "bar")));
    }

    #[test]
    fn path_like_triggers_after_subpath_separator() {
        assert!(is_path_like(&ctx("src/", "")));
    }

    #[test]
    fn path_like_rejects_bare_identifier() {
        assert!(!is_path_like(&ctx("foo", "foo")));
    }

    #[test]
    fn path_like_rejects_empty() {
        assert!(!is_path_like(&ctx("", "")));
    }

    #[test]
    fn identifier_like_accepts_simple() {
        assert!(is_identifier_like(&ctx("foo", "foo")));
    }

    #[test]
    fn identifier_like_accepts_underscore_lead() {
        assert!(is_identifier_like(&ctx("_bar", "_bar")));
    }

    #[test]
    fn identifier_like_accepts_alphanumeric() {
        assert!(is_identifier_like(&ctx("foo_baz9", "foo_baz9")));
    }

    #[test]
    fn identifier_like_accepts_combining_marks() {
        assert!(is_identifier_like(&ctx("cafe\u{301}s", "cafe\u{301}s")));
    }

    #[test]
    fn identifier_like_rejects_empty_prefix() {
        assert!(!is_identifier_like(&ctx("foo", "")));
    }

    #[test]
    fn identifier_like_rejects_leading_digit() {
        assert!(!is_identifier_like(&ctx("9foo", "9foo")));
    }

    #[test]
    fn identifier_like_rejects_slashed_prefix() {
        assert!(!is_identifier_like(&ctx("foo/bar", "bar")));
    }

    #[test]
    fn applies_path_source_on_path_context() {
        let c = ctx("./", "");
        assert!(CompletionSource::Path.applies(&c));
        assert!(!CompletionSource::Lsp.applies(&c));
        assert!(!CompletionSource::Word.applies(&c));
    }

    #[test]
    fn applies_identifier_sources_on_identifier_context() {
        let c = ctx("foo", "foo");
        assert!(!CompletionSource::Path.applies(&c));
        assert!(CompletionSource::Lsp.applies(&c));
        assert!(CompletionSource::Word.applies(&c));
    }

    #[test]
    fn applicable_sources_returns_path_first_for_slashed_prefix() {
        let s = applicable_sources(&ctx("foo/bar", "bar"));
        assert_eq!(s, vec![CompletionSource::Path]);
    }

    #[test]
    fn applicable_sources_returns_lsp_then_word_for_identifier() {
        let s = applicable_sources(&ctx("foo", "foo"));
        assert_eq!(s, vec![CompletionSource::Lsp, CompletionSource::Word]);
    }

    #[test]
    fn applicable_sources_returns_path_only_for_path_segment_start() {
        let s = applicable_sources(&ctx("./", ""));
        assert_eq!(s, vec![CompletionSource::Path]);
    }

    #[test]
    fn applicable_sources_returns_empty_for_empty_prefix() {
        let s = applicable_sources(&ctx("", ""));
        assert!(s.is_empty());
    }

    #[test]
    fn completion_item_clone_round_trip() {
        let item = CompletionItem {
            label: "open_file".into(),
            source: CompletionSource::Lsp,
            kind: Some(CompletionItemKind::Function),
            detail: Some("fn open_file(path: &Path)".into()),
            replace_range: unused_replace_range(),
            lead: None,
            insert_text: "open_file(${1:path})".into(),
            is_snippet: true,
            documentation: None,
            lsp_item: None,
            server: None,
        };
        assert_eq!(item.clone(), item);
    }

    #[test]
    fn context_records_cursor_and_prefix_range() {
        let c = ctx("let.foo", "foo");
        assert_eq!(c.cursor_offset, 7);
        assert_eq!(c.prefix_range, 4..7);
        assert_eq!(c.prefix, "foo");
        assert_eq!(c.path, "let.foo");
    }

    #[test]
    fn a_text_replaces_the_names_in_front_of_the_word_that_it_begins_with() {
        for (path, prefix, text, replaced) in [
            ("foo.ba", "ba", "bar", "ba"),
            ("foo.", "", "bar", ""),
            ("data.f", "f", "data.frame", "data.f"),
            ("Data.f", "f", "data.frame", "Data.f"),
            ("a.data.f", "f", "data.frame", "data.f"),
            ("mydata.f", "f", "data.frame", "f"),
            ("map-in", "in", "map-indexed", "map-in"),
            ("x--am", "am", "--amend", "--am"),
            ("foo-", "", "foo", ""),
            ("e\u{301}t.a", "a", "t.ab", "a"),
        ] {
            let range = ctx(path, prefix).range_replaced_by(text);
            assert_eq!(&path[range], replaced, "{text} over {path}");
        }
    }

    #[test]
    fn completion_popup_round_trip() {
        let item = CompletionItem {
            label: "open_file".into(),
            source: CompletionSource::Lsp,
            kind: Some(CompletionItemKind::Function),
            detail: None,
            replace_range: unused_replace_range(),
            lead: None,
            insert_text: "open_file()".into(),
            is_snippet: false,
            documentation: None,
            lsp_item: None,
            server: None,
        };
        let popup = CompletionPopup {
            anchor_offset: 4,
            prefix_range: 4..7,
            ..CompletionPopup::showing(vec![item.clone()])
        };
        assert_eq!(popup.clone(), popup);
        assert_eq!(popup.rows().cloned().collect::<Vec<_>>(), [item]);
        assert_eq!(popup.selected_idx, None);
        assert_eq!(popup.anchor_offset, 4);
        assert_eq!(popup.prefix_range, 4..7);
    }

    #[test]
    fn completion_item_kind_covers_each_variant() {
        let kinds = [
            CompletionItemKind::Function,
            CompletionItemKind::Method,
            CompletionItemKind::Variable,
            CompletionItemKind::Field,
            CompletionItemKind::Module,
            CompletionItemKind::Class,
            CompletionItemKind::Struct,
            CompletionItemKind::Enum,
            CompletionItemKind::Constant,
            CompletionItemKind::Keyword,
            CompletionItemKind::File,
            CompletionItemKind::Folder,
            CompletionItemKind::Snippet,
            CompletionItemKind::Other,
        ];
        for kind in kinds {
            let item = CompletionItem {
                label: "x".into(),
                source: CompletionSource::Lsp,
                kind: Some(kind),
                detail: None,
                replace_range: unused_replace_range(),
                lead: None,
                insert_text: String::new(),
                is_snippet: false,
                documentation: None,
                lsp_item: None,
                server: None,
            };
            assert_eq!(item.kind, Some(kind));
        }
    }
}
