//! The parsed document of each structured data file a workspace's views read.
//!
//! A JSON, NDJSON, JSONC, JSON5, RON, or YAML file can show in several views at
//! once, as its editor in Data View, a table or a tree over it, and the marks
//! those views draw. A view that parsed the text on its own would parse the
//! file once per view and again after every edit. The store parses each such
//! buffer once per version, and every view takes that one document.
//!
//! A parse runs on a blocking thread, so a file of any size parses without
//! holding up a frame. While a parse is out, the last document stays in use.
//!
//! The document's tokens also color the file's editors in Data View. They fill
//! the token channel that a tree-sitter parse fills for any other file, so a
//! key, a quote, and a value each draw as the reader read them.
//!
//! Each editor of the file also holds the document's [`ParseFacts`], which the
//! header strip of its Structured Text reads.
//!
//! Every object and array of the document that spans lines is a fold range of
//! the file's editors in Data View. Its fold keeps the brackets and reads the
//! container's size note between them, such as `$[2] · 7 keys`.
//!
//! The same size notes stand at the ends of the lines in Data View, each on
//! the line that opens its container, as the editors'
//! [`LineMarks`](crate::line_marks::LineMarks). A RON file's lines read the
//! Rust types their text spells in their place. A string whose text holds
//! escapes notes that they stay as typed, such as
//! `escapes kept as typed: \" and \n`. A line whose value breaks its
//! siblings' shape reads the tree view's schema note there as a warning, such
//! as `▲ only in 2 of 3`.
//!
//! The same marks hold how deep the document nests on each line, which the
//! editors draw as indent guides.
//!
//! The document's errors and warnings stand in the workspace's diagnostics
//! while an editor shows the file in Data View, under the source `data`, so
//! its editors underline them, their gutters mark the lines, and the
//! diagnostic keys walk them. A note stands nowhere.
//!
//! An editor of a file in Data View also counts the file's unsaved edits for
//! its status row, and in View Format it notes each one on its row with the
//! bytes the last save left there, as [`sync_edits`] keeps them.

use crate::{
    app::Stoat,
    buffer::{BufferId, SharedBuffer, TextBufferSnapshot},
    buffer_registry::{BufferRegistry, ReadOnly},
    data_view::{self, DataFormat, Presentation},
    data_yaml,
    diagnostics::{DiagnosticSet, PublishedSpan},
    display_map::{
        BufferSemanticTokens, Crease, DEFAULT_TAB_SIZE, DisplaySnapshot, FoldId, FoldPlaceholder,
        GutterNumbering, HighlightStyleInterner, InlayId, InlayKind, InlayPoint,
        syntax_theme::{self, SyntaxStyles},
    },
    editor_state::{EditorId, EditorState},
    host::OffsetEncoding,
    line_marks::{LineMarks, LineNote, MarkLayer, NoteKind},
    lsp::{pending::Pending, semantic_tokens, util},
    table::{self, SourceFormat, TABLE_RUN_DEBOUNCE},
    workspace::Workspace,
};
use lsp_types::{Diagnostic, DiagnosticSeverity, Range as LspRange};
use slotmap::SlotMap;
use std::{
    any::TypeId,
    borrow::Cow,
    cmp::{Ordering, Reverse},
    collections::{BTreeMap, HashMap},
    hash::{DefaultHasher, Hash, Hasher},
    iter, mem,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};
use stoat_config::DataOpen;
use stoat_kit::{
    doc::{
        Doc, DocError, Format, NodeRef,
        problem::{self, Level, Problem},
        token::TokenKind,
    },
    shape,
    style::layout::{self, Gap},
    value::Kind,
};
use stoat_language::LanguageRegistry;
use stoat_scheduler::Executor;
use stoat_text::{Anchor, Bias, Point, Rope, cursor_offset};
use tokio::sync::Notify;

/// The most fold ranges one document gives its editors.
///
/// A crease query scans the crease list from its start, as
/// [`CreaseSnapshot::query_row`](crate::display_map::CreaseSnapshot::query_row)
/// does, so a document of more containers creases only its first ones, in
/// document order.
const FOLD_LIMIT: usize = 20_000;

/// The most items a list opens with unfolded.
///
/// A list of more items opens with its first [`LIST_SHOWN`] items shown and the
/// rest folded, so a file of thousands of records opens on its first lines with
/// the list's closing bracket in view.
const LIST_FOLD_OVER: usize = 200;

/// The items a list of more than [`LIST_FOLD_OVER`] items opens with shown.
const LIST_SHOWN: usize = 3;

/// The items the fold key on a list's closing line brings out of the list's
/// folded tail.
pub(crate) const LIST_PAGE: usize = 200;

/// The most notes one line of a data file keeps, more than fit after the
/// line's text in a pane.
///
/// A minified file has every note on its one line, and an editor reads a
/// line's notes again at each paint, so the cap bounds that read.
const NOTES_PER_LINE: usize = 8;

/// The mark before a schema note, the tree view's up triangle.
const SCHEMA_NOTE_MARK: &str = "\u{25b2} ";

/// The fewest levels the value under the cursor lies inside the first value
/// of its line for the cursor line to note the value's path.
const PATH_NOTE_DEPTH: usize = 3;

/// The chord that a fix chip shows before what the fix does, as the
/// StructTextErrors board writes it.
///
/// The chord spells out `ApplyDataFix`'s binding in the data chord, so a
/// rebinding of it has to change it here too.
pub(crate) const FIX_CHORD: &str = "Space T a";

/// The mode of the data menu that Space T opens, whose `s` sorts the keys of
/// the object around the cursor.
const DATA_MENU: &str = "space_data";

/// The columns between two indent guides of a text whose indentation shows
/// no unit, the step of a two-space file.
const FALLBACK_INDENT: u32 = 2;

/// The source a document's problems stand under in the workspace's
/// diagnostics, which each of their diagnostics also carries as its
/// `source`.
const DATA_SOURCE: &str = "data";

/// The mean bytes a line of a JSON or RON text runs past which the text reads
/// as minified, so it opens in View Format.
const MINIFIED_LINE: usize = 200;

/// The quiet note at the end of the first line of a minified text the reader
/// chose to show as written, which says what the toggle gives back.
const MINIFIED_NOTE: &str = "minified opens in View Format by default";

/// The status of a turn to View Format on a file whose layout differs from
/// its text in too many places to draw, so the file shows as written.
pub const TOO_LARGE_STATUS: &str = "too large for View Format";

/// The most unsaved edits of a buffer that View Format notes, the first ones
/// in text order.
///
/// The notes are made anew for each version of the text, so the cap bounds
/// that cost on a buffer that a replace-all changed in thousands of places.
const EDIT_NOTES: usize = 200;

/// The most characters an edit's note reads of the bytes the last save left
/// in its span.
const EDIT_NOTE_CHARS: usize = 24;

/// The most places one document's layout may differ from its text for View
/// Format to draw it.
///
/// Each place costs every editor of the file an inlay or a fold, which a
/// landing compares again, so a document past this many shows as written.
const GAP_LIMIT: usize = 100_000;

/// A note the marks builder found, as the byte it stands at, its kind, its
/// text, and its chip, before the note is anchored.
type FoundNote = (usize, NoteKind, String, Option<String>);

/// A layout inlay an editor holds, with the anchor and text it was spliced in
/// with, which a later install matches against the layout it wants.
type LayoutInlay = (InlayId, Anchor, Arc<str>);

/// A gap as it draws over an editor's text, behind the real offset of its start
/// and the real bytes it hides.
///
/// The gap is a copy of its own where a fold cuts it short.
type DrawnGap<'a> = (usize, Range<usize>, Cow<'a, LayoutGap>);

/// The last document of each structured buffer that a view of the workspace
/// reads.
///
/// See also:
/// - [`pump`], which starts each parse and takes in each one that lands.
#[derive(Default)]
pub struct StructuredDocs {
    entries: HashMap<BufferId, Entry>,
}

/// What the header strip of Structured Text says about the last document
/// parsed from its buffer.
///
/// An editor holds them in [`EditorState::parse`], and its pane's cache key
/// hashes them, so a landing that changes them repaints the strip.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ParseFacts {
    pub format: DataFormat,
    /// The problems where the text breaks its format's grammar.
    pub errors: usize,
    /// The problems where the text reads as written but holds something its
    /// format does not define, such as a comment in JSON.
    pub warnings: usize,
    /// The document's shape as a count or a name, such as `1,200 records` for
    /// a list at the root, `7 keys` for a record, or `struct Theme` for a
    /// named RON struct.
    pub shape: String,
    /// Whether [`Self::shape`] names the struct at the document's root rather
    /// than counting its parts.
    ///
    /// A status row reads a name alone, where it reads a count after the
    /// word `parsed`.
    pub named: bool,
}

/// A list whose tail an editor holds folded past its first items.
///
/// A list of more than 200 items opens this way, so a file of thousands of
/// records opens on its first lines with the list's closing bracket in view.
/// The fold hides everything from the end of the last shown item's line to the
/// end of the last item's line, so the closing line keeps its own row.
///
/// See also:
/// - [`page_list_tail`], which the fold key runs on the closing line to show a page more.
#[derive(Clone, Debug)]
pub struct ListTailFold {
    /// The list's opening bracket.
    pub open: Anchor,
    /// The list's closing bracket, on the line the fold key pages from.
    pub close: Anchor,
    /// Where the fold starts, at the end of the line where the last shown item
    /// ends.
    pub start: Anchor,
    /// Where the fold ends, at the end of the last item's line.
    pub end: Anchor,
    /// The items the list held when the fold last moved.
    pub total: usize,
    /// The items before the fold.
    pub shown: usize,
}

/// What the fold key did on a row, as [`page_list_tail`] reads the row.
pub enum TailPress {
    /// The row closes no list whose tail stands folded, so the key folds or
    /// unfolds there as on any other row.
    Elsewhere,
    /// The fold's start moved a page on, or the fold opened whole.
    Paged,
    /// The row closes such a list, and no document of the text as it stands
    /// has landed to count the list's items, so nothing changed.
    Parsing,
}

/// What the store holds of a buffer for a reader of one version of its text.
pub(crate) enum SharedDoc {
    /// The document parsed from that version.
    Parsed(Arc<Doc>),
    /// No document of that version yet, while a parse of the buffer is out
    /// or waits for its text to hold still.
    Parsing,
    /// No document of that version and no parse to wait for, as for a buffer
    /// no view reads or a version whose parse failed.
    Absent,
}

/// The layout View Format drew over an editor's text, which the next install
/// compares, so a landing changes only the inlays that differ.
///
/// An editor holds one in [`EditorState::view_format`] while [`pump`] shows
/// its buffer in View Format.
pub(crate) struct ViewFormat {
    /// The revision of the document whose layout stands, and the fold layer's
    /// version after the install.
    ///
    /// A landing moves the first, and a fold made or opened moves the second.
    /// Either lays the text out again, since a fold the reader holds wins over
    /// the layout inside it.
    stamp: (u64, usize),
    /// Each layout inlay with the anchor and text it was spliced in with, in
    /// text order.
    inlays: Vec<LayoutInlay>,
    /// What the editor's gutter showed before the layout, which it shows again
    /// once the layout goes.
    numbering: GutterNumbering,
}

/// The store's part of one buffer.
#[derive(Default)]
struct Entry {
    /// The last document parsed, with the buffer version it was parsed from.
    ///
    /// A parse that fails leaves the document in place.
    doc: Option<(u64, Arc<Doc>)>,
    /// The token channel of the last document, which colors the buffer's
    /// editors in Data View.
    ///
    /// Its anchors carry it across the edits made since its parse, so it
    /// stays in place until the next document lands.
    channel: Option<BufferSemanticTokens>,
    /// The facts of the last document, which each editor of the buffer holds.
    facts: Option<Arc<ParseFacts>>,
    /// The fold ranges of the last document, which each editor of the buffer
    /// holds as creases while one shows the buffer in Data View.
    folds: Option<Folds>,
    /// The line notes of the last document, which each editor of the buffer
    /// draws while one shows the buffer in Data View.
    marks: Option<Arc<LineMarks>>,
    /// The diagnostics of the last document's problems, which stand in the
    /// workspace's diagnostics while an editor shows the buffer in Data View.
    problems: Option<Problems>,
    /// The canonical layout of the last document, which the buffer's editors
    /// draw in View Format.
    ///
    /// Only a parse that starts while View Format is on lays its document out,
    /// so a document parsed while it was off holds [`Layout::Unasked`].
    layout: Layout,
    /// The path the problems stand published under, or `None` while they
    /// stand nowhere.
    ///
    /// The store clears this path when the buffer leaves Data View, so a
    /// buffer whose path moved or went away clears what it published.
    published: Option<PathBuf>,
    /// Whether an editor showed the buffer in Data View at the last pump.
    shown: bool,
    /// The parse that is out, which answers with the version it parsed.
    job: Pending<(u64, Result<Parsed, DocError>)>,
    /// The wait for the text to hold still before the next parse starts.
    debounce: Pending<()>,
    /// The version the last parse started from or the debounce waits for,
    /// `None` until the first parse starts.
    wanted: Option<u64>,
    /// The version the last parse that laid its document out started from.
    ///
    /// A turn to View Format starts that parse at once. When it fails to read
    /// the text, no parse starts again until the text changes.
    laid: Option<u64>,
}

/// A document a parse read, with the token channel of its text, its facts,
/// its fold ranges, its line notes, the diagnostics of its problems, and its
/// layout when the parse was asked for one.
struct Parsed {
    doc: Arc<Doc>,
    channel: BufferSemanticTokens,
    facts: ParseFacts,
    folds: Folds,
    marks: LineMarks,
    problems: Problems,
    layout: Layout,
}

/// The diagnostics of a document's errors and warnings, each with its span
/// anchored in the text the document was read from.
struct Problems {
    diagnostics: Vec<Diagnostic>,
    /// One per entry of `diagnostics`, in the same order.
    spans: Vec<PublishedSpan>,
}

/// The fold ranges of one document, anchored in the text it was read from.
struct Folds {
    /// The ranges an editor creases while it shows the text as written, each
    /// container whose brackets stand on different lines.
    written: FoldRanges,
    /// The ranges an editor creases while it draws the document's layout, each
    /// container the layout breaks over rows, or `None` for a document parsed
    /// with no layout.
    ///
    /// Both sets stand, so an editor's creases follow View Format as it turns
    /// on and off without a parse.
    laid: Option<FoldRanges>,
    /// The lists of more than [`LIST_FOLD_OVER`] items, in document order,
    /// whose tails an editor folds when it first takes the document.
    ///
    /// They stay out of each set's hash, since only an editor that holds no
    /// creases folds them. A document whose [`Reader`] folds no tails has none.
    tails: Vec<Tail>,
}

/// One set of fold ranges of a document, anchored in the text it was read
/// from.
struct FoldRanges {
    /// A hash of `ranges`, which an editor keeps beside the creases it made
    /// from them, so a landing with the same ranges and labels changes no
    /// crease.
    hash: u64,
    /// The span between the brackets of each container, in document order,
    /// with the label its fold reads.
    ranges: Arc<[(Range<Anchor>, Arc<str>)]>,
}

/// A list of more than [`LIST_FOLD_OVER`] items, anchored in the text it was
/// read from.
struct Tail {
    open: Anchor,
    close: Anchor,
    /// The span past the list's first [`LIST_SHOWN`] items, as [`tail_span`]
    /// reads it.
    fold: Range<Anchor>,
    total: usize,
}

/// The canonical layout of one document, which View Format draws over the
/// unchanged text.
#[derive(Default)]
enum Layout {
    /// No parse laid the document out, as for one that ran while View Format
    /// was off.
    #[default]
    Unasked,
    /// The places where the layout differs from the text, in text order.
    Gaps(Arc<[LayoutGap]>),
    /// The layout differs from the text in more than [`GAP_LIMIT`] places, so
    /// the document shows as written.
    TooLarge,
}

/// A place between two tokens where the canonical layout differs from the
/// text, anchored in the text the document was read from.
#[derive(Clone)]
struct LayoutGap {
    /// The end of the token before the place, where the layout's blank text
    /// draws.
    ///
    /// It binds left, so text typed there lands after the blank text, on the
    /// row the layout opens.
    at: Anchor,
    /// The real blank bytes between the two tokens, empty where the tokens
    /// touch.
    ///
    /// It binds as a fold does, so text typed at either edge stays shown.
    hide: Range<Anchor>,
    /// The blank text the layout draws in place of `hide`.
    text: Arc<str>,
}

/// The tag of the placeholder of a fold over a container of a structured
/// file, which tells the folds the store relabels and takes back from the
/// rest.
struct DataFold;

/// The tag of the placeholder of a fold over a long list's tail, which tells
/// those folds from the ones over whole containers.
struct ListTail;

/// The tag of the empty placeholder of a fold over real blank bytes that View
/// Format draws its own blank text in place of.
struct LayoutFold;

/// How a buffer's text parses into a document, its colors, and its facts.
struct Reader<'a> {
    path: &'a Path,
    format: SourceFormat,
    /// Whether the parse lays the document out for View Format.
    layout: bool,
    /// Whether the editors draw the document's line notes, which count the keys
    /// and the items of the file's values. A text that a query gives draws none.
    noted: bool,
    /// Whether an editor that first takes the document folds the tails of its long
    /// lists.
    ///
    /// The text that an `into` would write shows its records by pages. A folded tail
    /// would hide most of them once the last page shows.
    tails: bool,
    /// The editor's languages, whose YAML grammar a YAML text parses with.
    languages: &'a LanguageRegistry,
    /// The theme's syntax styles, which the document's tokens draw in.
    styles: &'a SyntaxStyles,
}

/// How the views of a workspace read one structured buffer.
struct Read {
    format: SourceFormat,
    /// Whether an editor shows the buffer in Data View.
    shown: bool,
}

/// The unsaved edits of one buffer, read once for all of its editors.
struct BufferEdits {
    /// The text the edits were read from, which a layer's anchors are made in.
    snapshot: TextBufferSnapshot,
    /// The spans a save would change, as
    /// [`TextBuffer::changes_since_save`](crate::buffer::TextBuffer::changes_since_save)
    /// reads them.
    changes: Vec<(Range<usize>, String)>,
    /// The bytes the spans change, each the longer of its saved and its
    /// present length.
    bytes: usize,
    /// The layer of the spans, made for the first editor that asks for it.
    layer: Option<Arc<MarkLayer>>,
}

impl StructuredDocs {
    /// The last document parsed from `buffer`, with the buffer version it was
    /// parsed from, or `None` for a buffer with no document.
    ///
    /// A parse of a later version leaves the document in place until it lands.
    pub fn latest(&self, buffer: BufferId) -> Option<&(u64, Arc<Doc>)> {
        self.entries.get(&buffer)?.doc.as_ref()
    }

    /// What the store holds of `buffer` for a reader of its text at `version`.
    pub(crate) fn shared(&self, buffer: BufferId, version: u64) -> SharedDoc {
        let Some(entry) = self.entries.get(&buffer) else {
            return SharedDoc::Absent;
        };
        match &entry.doc {
            Some((parsed, doc)) if *parsed == version => SharedDoc::Parsed(Arc::clone(doc)),
            _ if entry.job.is_pending() || entry.debounce.is_pending() => SharedDoc::Parsing,
            _ => SharedDoc::Absent,
        }
    }

    /// The token channel that colors `buffer`'s editors, or `None` while no
    /// editor shows the buffer in Data View or no document of it has landed.
    ///
    /// An editor the store colors draws this channel in place of a tree-sitter
    /// parse's.
    pub fn colors(&self, buffer: BufferId) -> Option<&BufferSemanticTokens> {
        self.entries.get(&buffer)?.colors()
    }

    /// The facts of the last document parsed from `buffer`, or `None` for a
    /// buffer with no document.
    pub fn facts(&self, buffer: BufferId) -> Option<&Arc<ParseFacts>> {
        self.entries.get(&buffer)?.facts.as_ref()
    }

    /// Whether the layout of the last document parsed from `buffer` differs
    /// from its text in too many places for View Format to draw, so the file
    /// shows as written.
    ///
    /// False before a parse has laid the document out.
    pub fn too_large_to_lay_out(&self, buffer: BufferId) -> bool {
        self.entries
            .get(&buffer)
            .is_some_and(|entry| matches!(entry.layout, Layout::TooLarge))
    }

    /// Drop what the store holds of `buffer`, whose text gives way to another
    /// one as a whole.
    ///
    /// The next [`pump`] then reads the buffer as one that just opened. Its
    /// parse starts at once, and the long lists of a result fold.
    ///
    /// The editors of the buffer keep the colors, the notes, and the folds they
    /// draw of the document, so the caller gives each a new [`EditorState`].
    pub(crate) fn forget(&mut self, buffer: BufferId) {
        self.entries.remove(&buffer);
    }

    /// Re-point every token channel the store keeps at `interner`.
    ///
    /// Called on a theme switch, so that an editor seeded from a kept channel
    /// draws the theme in use.
    pub fn swap_token_interners(&mut self, interner: &Arc<HighlightStyleInterner>) {
        for channel in self
            .entries
            .values_mut()
            .filter_map(|entry| entry.channel.as_mut())
        {
            *channel = channel.with_interner(Arc::clone(interner));
        }
    }
}

impl ParseFacts {
    /// The facts of `doc`, the document of a buffer's text read as `format`.
    ///
    /// A list at the root reads its records, such as `1,200 records`, and a
    /// record reads its keys, such as `7 keys`. Any other root reads the first
    /// fact of the shape a table's status row gives it, such as `struct Theme`
    /// or `1 object`.
    fn of(doc: &Arc<Doc>, format: SourceFormat) -> ParseFacts {
        let count = |level: Level| {
            doc.problems()
                .iter()
                .filter(|problem| problem.level == level)
                .count()
        };
        let root = doc.root();
        let shape = match root.kind() {
            Kind::List => table::counted(doc.record_count(), "record"),
            Kind::Record => table::counted(root.len().unwrap_or_default(), "key"),
            _ => {
                let facts = table::facts(format, doc);
                facts
                    .split(" \u{b7} ")
                    .next()
                    .unwrap_or_default()
                    .to_string()
            },
        };
        // The one shape `table::facts` words as a name, `struct Theme`, is a
        // RON root tagged over a record.
        let named = format == SourceFormat::Ron
            && root
                .payload()
                .is_some_and(|payload| payload.kind() == Kind::Record);
        ParseFacts {
            format: data_format(format),
            errors: count(Level::Error),
            warnings: count(Level::Warning),
            shape,
            named,
        }
    }
}

impl Entry {
    /// The channel that colors the buffer's editors, while one shows the
    /// buffer in Data View.
    fn colors(&self) -> Option<&BufferSemanticTokens> {
        self.channel.as_ref().filter(|_| self.shown)
    }

    /// Takes in the parse that landed, answering whether one did.
    ///
    /// A parse that read the text replaces the document, its channel, its
    /// facts, its fold ranges, its notes, its problems, and its layout, and one
    /// that failed leaves them in place.
    ///
    /// The channel takes the colors of `styles`. The parse brings the style
    /// table of its start, and the theme can change while it runs.
    fn land(&mut self, styles: &SyntaxStyles, redraw: &Arc<Notify>) -> bool {
        let Some((version, parsed)) = self.job.poll(redraw) else {
            return false;
        };
        if let Ok(Parsed {
            doc,
            channel,
            facts,
            folds,
            marks,
            problems,
            layout,
        }) = parsed
        {
            self.doc = Some((version, doc));
            self.channel = Some(channel.with_interner(styles.interner.clone()));
            self.facts = Some(Arc::new(facts));
            self.folds = Some(folds);
            self.marks = Some(Arc::new(marks));
            self.problems = Some(problems);
            self.layout = layout;
        }
        true
    }

    /// The gaps of the last document's layout with the buffer version the
    /// document was parsed from, or `None` while no layout stands to draw.
    fn laid_out(&self) -> Option<(u64, &[LayoutGap])> {
        match (&self.layout, &self.doc) {
            (Layout::Gaps(gaps), Some((version, _))) => Some((*version, gaps)),
            _ => None,
        }
    }

    /// Brings what the buffer publishes in `diagnostics` in line with whether
    /// an editor shows it in Data View.
    ///
    /// While one does, the last document's problems stand under `path`, and
    /// a landing publishes them again. Once none does, they clear. A call that
    /// would publish what already stands leaves the set alone, since every
    /// publish moves the set's versions and the caches that watch them.
    fn publish(&mut self, diagnostics: &mut DiagnosticSet, path: &Path, shown: bool, landed: bool) {
        let standing = self.published.as_deref() == Some(path);
        if let Some(published) = self
            .published
            .take_if(|published| !shown || published != path)
        {
            clear(diagnostics, published);
        }
        let Some(problems) = self
            .problems
            .as_ref()
            .filter(|_| shown && (landed || !standing))
        else {
            return;
        };
        diagnostics.replace_from_server(
            path.to_path_buf(),
            DATA_SOURCE.into(),
            problems.diagnostics.clone(),
            problems.spans.clone(),
        );
        self.published = Some(path.to_path_buf());
    }

    /// Starts the parse the text of `source` wants, answering whether one
    /// started.
    ///
    /// The first parse starts at once. A later one waits for the text to hold
    /// still for [`TABLE_RUN_DEBOUNCE`], and only one parse is out at a time.
    /// A reader that lays the document out starts a parse at once while the
    /// last document has no layout, so a turn to View Format shows without
    /// waiting for an edit.
    fn advance(
        &mut self,
        source: &SharedBuffer,
        reader: &Reader<'_>,
        executor: &Executor,
        redraw: &Arc<Notify>,
    ) -> bool {
        if self.job.is_pending() {
            return false;
        }

        let version = source.read().expect("buffer poisoned").version();
        let unlaid =
            reader.layout && matches!(self.layout, Layout::Unasked) && self.laid != Some(version);
        if unlaid {
            self.wanted = Some(version);
            self.debounce.clear();
        } else if self.wanted != Some(version) {
            let first = self.wanted.is_none();
            self.wanted = Some(version);
            if !first {
                let timer = executor.timer(TABLE_RUN_DEBOUNCE);
                self.debounce
                    .arm(executor.spawn_with_redraw(Arc::clone(redraw), timer));
                return false;
            }
        } else if self.debounce.poll(redraw).is_none() {
            return false;
        }

        self.start(source, reader, executor, redraw);
        true
    }

    /// Starts a parse of `source`'s text on a blocking thread, which wakes
    /// `redraw` when it lands.
    ///
    /// The document comes back marked with the version it was parsed from, so
    /// a write computed over it records the text it read. Its channel, its
    /// fold ranges, its notes, its problems, and its layout are anchored in
    /// that same text, so the colors land on their tokens, the ranges and
    /// notes on their containers, each problem on its bytes, and each gap
    /// between its tokens however the buffer moved since.
    fn start(
        &mut self,
        source: &SharedBuffer,
        reader: &Reader<'_>,
        executor: &Executor,
        redraw: &Arc<Notify>,
    ) {
        let snapshot = source.read().expect("buffer poisoned").snapshot.clone();
        let version = snapshot.version;
        let name = reader
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let format = reader.format;
        let yaml = data_yaml::grammar(reader.languages);
        let styles = reader.styles.clone();
        let noted = reader.noted;
        let tails = reader.tails;
        let lays_out = reader.layout;
        if lays_out {
            self.laid = Some(version);
        }

        let parse = executor.spawn_blocking(move || {
            let text = Arc::from(snapshot.visible_text.to_string());
            let parsed = table::read_doc(&name, text, format, yaml.as_deref()).map(|doc| {
                let doc = doc.at_revision(version);
                let channel = channel(&doc, &snapshot, &styles);
                let facts = ParseFacts::of(&doc, format);
                let gaps = lays_out.then(|| layout::gaps(&doc));
                let folds = Folds::of(&doc, &snapshot, gaps.as_deref(), tails);
                let mut marks = doc_marks(&doc, &snapshot, version);
                if !noted {
                    marks.notes.clear();
                }
                let problems = problems_of(&doc, &snapshot);
                let layout = match gaps {
                    Some(gaps) => lay_out(gaps, &doc, &snapshot),
                    None => Layout::Unasked,
                };
                Parsed {
                    doc,
                    channel,
                    facts,
                    folds,
                    marks,
                    problems,
                    layout,
                }
            });
            (version, parsed)
        });
        // The slot's own waker comes with its next poll, and the run loop makes
        // no pass for a pump's answer, so the landing wakes the loop itself.
        self.job
            .arm(executor.spawn_with_redraw(Arc::clone(redraw), parse));
    }
}

impl Folds {
    /// The fold ranges of `doc`, anchored in `snapshot`, the text it was read
    /// from.
    ///
    /// They hold the ranges of its layout when `gaps`, the gaps of its canonical
    /// layout, are given, and its long lists when `tails` is set.
    fn of(
        doc: &Arc<Doc>,
        snapshot: &TextBufferSnapshot,
        gaps: Option<&[Gap]>,
        tails: bool,
    ) -> Folds {
        Folds {
            written: FoldRanges::of(fold_ranges(doc, None), snapshot),
            laid: gaps.map(|gaps| FoldRanges::of(fold_ranges(doc, Some(gaps)), snapshot)),
            tails: match tails {
                true => long_lists(doc, snapshot),
                false => Vec::new(),
            },
        }
    }
}

impl FoldRanges {
    /// `ranges` anchored in `snapshot`, the text they were read from.
    ///
    /// Each range binds its start right and its end left, as a fold does, so
    /// text typed just inside a bracket stays out of it.
    fn of(ranges: Vec<(Range<usize>, String)>, snapshot: &TextBufferSnapshot) -> FoldRanges {
        let ranges: Arc<[_]> = ranges
            .into_iter()
            .map(|(range, label)| {
                let start = snapshot.anchor_at(range.start, Bias::Right);
                let end = snapshot.anchor_at(range.end, Bias::Left);
                (start..end, Arc::from(label))
            })
            .collect();
        let hash = {
            let mut hasher = DefaultHasher::new();
            ranges.hash(&mut hasher);
            hasher.finish()
        };
        FoldRanges { hash, ranges }
    }
}

impl BufferEdits {
    /// The unsaved edits of `source` as its text stands.
    fn of(source: &SharedBuffer) -> BufferEdits {
        let guard = source.read().expect("buffer poisoned");
        let changes = guard.changes_since_save();
        let bytes = changes
            .iter()
            .map(|(range, saved)| range.len().max(saved.len()))
            .sum();
        BufferEdits {
            snapshot: guard.snapshot.clone(),
            changes,
            bytes,
            layer: None,
        }
    }

    /// The layer of the edits, stamped `stamp`, with `doc` read from the text
    /// they were read from, as [`edit_layer`] makes it.
    fn layer(&mut self, doc: &Doc, stamp: u64) -> Arc<MarkLayer> {
        let layer = self
            .layer
            .get_or_insert_with(|| Arc::new(edit_layer(&self.changes, doc, &self.snapshot, stamp)));
        Arc::clone(layer)
    }
}

/// Takes in each parse that landed and starts each one a buffer's text wants,
/// over the structured buffers that the active workspace's views read.
///
/// A buffer no view reads leaves the store with its document. The first parse
/// of a buffer starts at once. A later one waits until the text holds still
/// for [`TABLE_RUN_DEBOUNCE`], as a table's run does, and starts once no parse
/// of the buffer is out.
///
/// A landed document's channel colors the buffer's editors while one shows the
/// buffer in Data View, and the last channel colors them when the buffer turns
/// to Data View. When it turns away, its editors take the tree-sitter colors
/// back.
///
/// Each landing gives the buffer's editors the document's facts, and a buffer
/// that leaves the store takes them back from its editors.
///
/// While an editor shows the buffer in Data View, every editor of the buffer
/// holds a crease over each fold range of the last document, including an
/// editor opened after the landing. When the buffer turns away or leaves the
/// store, its editors give up those creases and open the folds made from them.
///
/// An editor that takes the creases while it holds none also folds the tail of
/// each list of more than 200 items past its third item. A later landing folds
/// no tail, and drops each editor's record of a tail whose fold is gone. A diff
/// view holds no folded tail, since one could hide a change, so the lists fold
/// once the view closes.
///
/// While an editor shows the buffer in Data View, every editor of the buffer
/// also draws the line notes of the last document, and it gives them up when
/// the buffer turns away or leaves the store.
///
/// While an editor shows the buffer in Data View, the last document's errors
/// and warnings also stand in the diagnostics of the buffer's path under the
/// source `data`, so its editors underline them and the diagnostic keys walk
/// them. Each landing replaces them, and they clear when the buffer turns
/// away or leaves the store.
///
/// A text that a query gives, its result or the JSON or NDJSON that its `into`
/// would write, reads as a file of its format does. Its editors draw no line notes
/// and take no path under their cursors, and it publishes no diagnostics, since it
/// is the text of no file. The text of an `into` folds no list tail either, as its
/// pane shows the records by pages.
///
/// While an editor shows the buffer in Data View, it holds the path of the
/// value under its cursor in the last document, which is read again when the
/// cursor or the buffer's version moves and the document is of that version.
/// The editors give their paths back when the buffer turns away or leaves the
/// store.
///
/// While an editor shows the buffer in Data View and View Format is on, by the
/// reader's choice or else by the shape of the text, every editor of the
/// buffer outside of a diff view draws the last document's canonical layout
/// over its text, and a turn to View Format with no layout standing parses at
/// once. A cursor on a blank the layout comes to hide steps past the hidden
/// blanks. The layout comes off when View Format turns off, when it would
/// differ from the text in more than 100,000 places, and when the buffer turns
/// away or leaves the store.
///
/// The parse that first lays a document out sets the status
/// [`TOO_LARGE_STATUS`] when it lands with a layout too large to draw while
/// the reader chose View Format for the buffer. The turn that asked for that
/// layout had none to read, so this is where a file that opened as written
/// says why it stays so. A View Format that stands by the shape of the text
/// says nothing, nor does a later parse that finds the layout too large again.
///
/// Each pump ends by bringing the editors' unsaved edits and the marks of a
/// sort or format in line with their buffers, as [`sync_edits`] does, so a
/// landing notes them in its frame. It then aims the focused editor's
/// [`EditorState::sort_target`] while that editor holds the data menu open,
/// and takes the target away once the menu closes.
///
/// Answers whether a parse started or landed, an editor's View Format
/// changed, an editor's sort or format marks went, or a sort target landed,
/// moved, or went, so a caller that drives the pumps to rest runs a started
/// parse to its landing.
pub fn pump(stoat: &mut Stoat) -> bool {
    let focused = stoat.focused_editor_ids().map(|(editor, _)| editor);
    let Stoat {
        workspaces,
        active_workspace,
        executor,
        redraw_notify,
        settings,
        language_registry,
        syntax_styles,
        diagnostics,
        ..
    } = stoat;
    let ws = &mut workspaces[*active_workspace];
    let read = read_buffers(ws, &settings.data_view_open);

    let left: Vec<BufferId> = ws
        .structured
        .entries
        .iter()
        .filter(|(buffer, entry)| {
            entry.colors().is_some() && !read.get(buffer).is_some_and(|read| read.shown)
        })
        .map(|(buffer, _)| *buffer)
        .collect();
    let gone: Vec<BufferId> = ws
        .structured
        .entries
        .keys()
        .filter(|buffer| !read.contains_key(buffer))
        .copied()
        .collect();
    ws.structured.entries.retain(|buffer, entry| {
        let kept = read.contains_key(buffer);
        if !kept && let Some(path) = entry.published.take() {
            clear(diagnostics, path);
        }
        kept
    });

    let mut moved = false;
    let mut too_large = false;
    for (buffer, Read { format, shown }) in read {
        let (Some(source), Some(path)) = (ws.buffers.get(buffer), ws.buffers.data_name(buffer))
        else {
            continue;
        };
        let read_only = ws.buffers.read_only(buffer);
        let reader = Reader {
            path,
            format,
            layout: shown && shows_view_format(&ws.buffers, buffer, data_format(format)),
            noted: !read_only.is_some_and(ReadOnly::is_query_text),
            tails: !matches!(read_only, Some(ReadOnly::Output(_))),
            languages: language_registry,
            styles: syntax_styles,
        };
        let entry = ws.structured.entries.entry(buffer).or_default();
        let unasked = matches!(entry.layout, Layout::Unasked);
        let landed = entry.land(syntax_styles, redraw_notify);
        too_large |= unasked
            && matches!(entry.layout, Layout::TooLarge)
            && ws.buffers.view_format(buffer) == Some(true);
        let started = entry.advance(&source, &reader, executor, redraw_notify);
        moved |= landed || started;
        if landed {
            note(&mut ws.editors, buffer, entry.facts.as_ref());
            for editor in ws
                .editors
                .values_mut()
                .filter(|editor| editor.buffer_id == buffer)
            {
                drop_unfolded_tails(editor);
            }
        }

        let turned = shown && !entry.shown;
        entry.shown = shown;
        if let Some(path) = ws.buffers.path_for(buffer) {
            entry.publish(diagnostics, path, shown, landed);
        }
        if let Some(channel) = entry.colors().filter(|_| landed || turned) {
            install(&mut ws.editors, buffer, channel);
        }
        moved |= format_view(
            &mut ws.editors,
            buffer,
            entry.laid_out().filter(|_| reader.layout),
        );
        crease(
            &mut ws.editors,
            buffer,
            entry.folds.as_ref().filter(|_| shown),
        );
        mark(
            &mut ws.editors,
            buffer,
            entry.marks.as_ref().filter(|_| shown),
        );
        if shown && reader.noted {
            locate(&mut ws.editors, buffer, entry.doc.as_ref());
        } else {
            forget_paths(&mut ws.editors, buffer);
        }
    }

    for buffer in left {
        if let Some(tokens) = ws.buffers.tokens_for(buffer) {
            install(&mut ws.editors, buffer, tokens);
        }
    }
    for buffer in gone {
        note(&mut ws.editors, buffer, None);
        moved |= format_view(&mut ws.editors, buffer, None);
        crease(&mut ws.editors, buffer, None);
        mark(&mut ws.editors, buffer, None);
        forget_paths(&mut ws.editors, buffer);
    }
    moved |= sync_edits(ws);
    moved |= aim_sorts(ws, &settings.data_view_open, focused);
    if too_large {
        stoat.set_status(TOO_LARGE_STATUS);
    }
    moved
}

/// Brings each editor's count of its buffer's unsaved edits, and the mark
/// layer it draws over the notes of its document, in line with the buffer.
///
/// An editor of a buffer shown in Data View counts the spans a save would
/// change and the bytes they change, again whenever the buffer's version
/// moves or a save leaves the buffer clean. While the editor draws View
/// Format over a modified buffer, it also notes each of the first 200 spans
/// on its row with the bytes the last save left there, over a ground on the
/// token that holds the span.
///
/// The notes are read once a document of the buffer's text as it stands has
/// landed, since the token comes from that document. Until then the editor
/// keeps the notes it holds, each anchored to its bytes. A save, a turn to
/// the text as written, and a buffer that leaves Data View take the notes
/// away, and the last takes the count away too.
///
/// An editor that shows its text as written by the reader's choice, where the
/// shape of the text would show it in View Format, notes the end of its first
/// line that the file opens in View Format by default, as [`written_layer`]
/// words it. The note follows the choice, and the shape at each version.
///
/// A file whose layout the store found too large to draw takes no such note,
/// since it shows as written whatever the choice. The store holds that
/// finding only until a parse runs while the file shows as written, so an
/// edit there brings the note back.
///
/// The marks of an editor's last sort or format describe the text that edit
/// left. They go once the buffer's version moves past the one it left, which
/// any edit, undo, or redo does, and when the buffer leaves Data View.
/// Answers whether the sort or format marks of an editor went.
///
/// [`pump`] runs it after its landings. A save lands after that pump, so the
/// run loop runs it again once the saves and reloads are in, which takes the
/// notes away in the frame the save lands.
pub fn sync_edits(ws: &mut Workspace) -> bool {
    let Workspace {
        editors,
        buffers,
        structured,
        ..
    } = ws;
    let mut read: HashMap<BufferId, BufferEdits> = HashMap::new();
    let mut marks_went = false;
    for editor in editors.values_mut() {
        let buffer = editor.buffer_id;
        let shown = structured.entries.get(&buffer).filter(|entry| entry.shown);
        let Some((entry, source)) = shown.zip(buffers.get(buffer)) else {
            editor.save_delta = None;
            editor.view_marks = None;
            marks_went |= editor.style_marks.take().is_some();
            continue;
        };

        let (version, dirty) = {
            let guard = source.read().expect("buffer poisoned");
            (guard.version(), guard.dirty)
        };
        let outdated = editor
            .style_marks
            .as_ref()
            .is_some_and(|(layer, _)| layer.stamp != version);
        if outdated {
            editor.style_marks = None;
            marks_went = true;
        }
        let doc = entry
            .doc
            .as_ref()
            .filter(|(parsed, _)| *parsed == version)
            .map(|(_, doc)| doc);
        let stale = editor
            .save_delta
            .is_none_or(|(counted, edits, _)| counted != version || (edits > 0 && !dirty));
        let laid = editor.view_format.is_some() && dirty;
        let unmarked = laid
            && doc.is_some()
            && editor
                .view_marks
                .as_ref()
                .is_none_or(|layer| layer.stamp != version);
        let written = editor.view_format.is_none()
            && buffers.view_format(buffer) == Some(false)
            && !matches!(entry.layout, Layout::TooLarge);
        if written {
            let behind = editor
                .view_marks
                .as_ref()
                .is_none_or(|layer| layer.stamp != version + 1);
            if behind {
                editor.view_marks = buffers
                    .path_for(buffer)
                    .and_then(table::source_format)
                    .and_then(|format| written_layer(&source, data_format(format), version))
                    .map(Arc::new);
            }
        } else if !laid {
            editor.view_marks = None;
        }
        if !stale && !unmarked {
            continue;
        }

        let edits = read
            .entry(buffer)
            .or_insert_with(|| BufferEdits::of(&source));
        if stale {
            editor.save_delta = Some((version, edits.changes.len(), edits.bytes));
        }
        if let Some(doc) = doc.filter(|_| unmarked) {
            editor.view_marks = Some(edits.layer(doc, version));
        }
    }
    marks_went
}

/// Lays the text of editor `id` out again over the ranges and the folds it
/// shows, when the editor draws View Format.
///
/// A layout draws nothing outside the shown ranges, so a change of the ranges
/// brings out text that still draws as written. [`pump`] would lay that text
/// out a turn later, and nothing wakes the run loop for that turn. Code that
/// changes the ranges after the pump runs this in the same turn.
///
/// It draws nothing in a fold either, so code that opens a fold and then scrolls
/// to a cursor in its text runs this in between.
pub(crate) fn lay_out_shown(ws: &mut Workspace, id: EditorId) {
    let Workspace {
        editors,
        structured,
        ..
    } = ws;
    let Some(editor) = editors.get_mut(id).filter(|editor| editor.view_formatted()) else {
        return;
    };

    let entry = structured.entries.get(&editor.buffer_id);
    if let Some((revision, gaps)) = entry.and_then(Entry::laid_out) {
        install_layout(editor, revision, gaps);
    }
}

/// The last document parsed from `buffer`, when it was parsed from the text as
/// it stands.
///
/// `None` while the parse of an edit is out, after a parse that failed, and for
/// a buffer no view reads.
pub fn standing_doc(ws: &Workspace, buffer: BufferId) -> Option<Arc<Doc>> {
    let version = ws
        .buffers
        .get(buffer)?
        .read()
        .expect("buffer poisoned")
        .version();
    match ws.structured.shared(buffer, version) {
        SharedDoc::Parsed(doc) => Some(doc),
        SharedDoc::Parsing | SharedDoc::Absent => None,
    }
}

/// The path of the value under the cursor of `editor`, an editor of a buffer
/// shown in Data View.
///
/// It reads as [`EditorState::data_path`] does once [`pump`] has read the
/// cursor where it stands, so it holds for a cursor that moved since the last
/// pump, as the keys of one batch move it. While the parse of an edit is out
/// it reads the path the editor holds, and before a document of the buffer
/// lands it reads `None`. Over a text that a hosted query gives, where the
/// editor holds no path, it reads the one in that text.
pub fn cursor_path(ws: &Workspace, editor: EditorId) -> Option<String> {
    let editor = ws.editors.get(editor)?;
    let doc = ws
        .structured
        .entries
        .get(&editor.buffer_id)
        .and_then(|entry| entry.doc.as_ref());
    match read_path(editor, doc) {
        Some((_, _, path, _)) => Some(path),
        None => editor
            .data_path
            .as_ref()
            .map(|(_, _, path, _)| path.clone()),
    }
}

/// The note the cursor of `editor` reads, as the byte offset whose row it ends,
/// its kind, and its text.
///
/// The row of an offset is its line under line numbering and its display row
/// under `line:column` numbering.
///
/// Over a query's result it is an action note that counts the source records
/// behind the record on the cursor's line, as [`EditorState::record_notes`]
/// holds it. It stands at the start of that line, so a record that layout breaks
/// over rows reads it on the row that opens the record, wherever in the record
/// the cursor is. `None` for a cursor on any other line and for a record that
/// has none to count.
///
/// Over any other text it is a quiet note at the cursor's offset, the path of
/// the value under the cursor that the status row reads too. Only a value three
/// or more levels inside the first value of its line takes it, as
/// [`EditorState::data_path`] records it. `None` for any other cursor and for
/// an editor that holds no path.
pub fn cursor_note(editor: &EditorState) -> Option<(usize, NoteKind, &str)> {
    if !editor.record_notes.is_empty() {
        let (_, offset) = cursor_byte(editor);
        let buffer = editor.display_map.buffer_snapshot();
        let line = buffer.rope().offset_to_point(offset).row;
        let record = line.checked_sub(1)? as usize;
        let note = editor.record_notes.get(record)?.as_deref()?;

        let start = buffer.rope().point_to_offset(Point::new(line, 0));
        return Some((start, NoteKind::Action, note));
    }

    let (_, _, path, inline) = editor.data_path.as_ref()?;
    if !inline {
        return None;
    }

    let (_, offset) = cursor_byte(editor);
    Some((offset, NoteKind::Quiet, path))
}

/// The innermost container of `kind` that holds `node` or is `node`, of
/// those the text opens with a bracket, which is the container a sort from
/// `node` puts in order.
pub fn container_around(node: NodeRef, kind: Kind) -> Option<NodeRef> {
    iter::successors(Some(node), NodeRef::parent)
        .find(|node| node.kind() == kind && node.open_bracket().is_some())
}

/// Whether a sort reads files of `format`, the JSON dialects and RON.
///
/// The containers of the others keep their order in kit, a YAML block
/// mapping since its entries take no commas and a delimited file's rows
/// since they must stay under their header, so a sort there writes nothing.
pub fn sorts(format: DataFormat) -> bool {
    match format {
        DataFormat::Json
        | DataFormat::Jsonc
        | DataFormat::Json5
        | DataFormat::Ndjson
        | DataFormat::Ron => true,
        DataFormat::Yaml | DataFormat::Csv | DataFormat::Tsv => false,
    }
}

/// Shows a page more of the folded tail of the list that closes on buffer row
/// `row` of `editor`, as the fold key does on that list's closing line.
///
/// The fold's start moves 200 items on, and the fold opens whole when no more
/// than 200 items remain past the ones shown. `doc` is [`standing_doc`] of the
/// editor's buffer, which counts the items, and without it the press changes
/// nothing.
pub fn page_list_tail(editor: &mut EditorState, doc: Option<&Arc<Doc>>, row: u32) -> TailPress {
    let snapshot = editor.display_map.snapshot();
    let buffer = snapshot.buffer_snapshot();
    let rope = buffer.rope();
    let closes_on_row =
        |tail: &ListTailFold| rope.offset_to_point(buffer.resolve_anchor(&tail.close)).row == row;

    let Some((index, fold)) = editor
        .list_tails
        .iter()
        .enumerate()
        .filter(|(_, tail)| closes_on_row(tail))
        .find_map(|(index, tail)| Some((index, tail_fold(&snapshot, tail)?)))
    else {
        return TailPress::Elsewhere;
    };
    let Some(doc) = doc else {
        return TailPress::Parsing;
    };

    editor.display_map.retain_folds(|id, _| id != fold);
    let tail = &mut editor.list_tails[index];
    let open = buffer.resolve_anchor(&tail.open);
    match next_page(doc, open, tail.shown, rope) {
        Some((total, span)) => {
            let range = rope.offset_to_point(span.start)..rope.offset_to_point(span.end);
            editor
                .display_map
                .fold_with(vec![(range, tail_placeholder())]);
            tail.start = buffer.anchor_at(span.start, Bias::Right);
            tail.end = buffer.anchor_at(span.end, Bias::Left);
            tail.shown += LIST_PAGE;
            tail.total = total;
        },
        None => {
            editor.list_tails.remove(index);
        },
    }
    TailPress::Paged
}

/// Drops each record of `editor`'s [`EditorState::list_tails`] whose fold is
/// gone, as after the fold key opened it from its first row.
///
/// A record whose fold's ends do not stand in one shown range stays. Such a
/// fold draws nothing while the ranges show, so the text cannot say whether it
/// stands, and the fold key leaves it folded for when they clear.
pub fn drop_unfolded_tails(editor: &mut EditorState) {
    let snapshot = editor.display_map.snapshot();
    editor.list_tails.retain(|tail| {
        !snapshot.shows_span(&(tail.start..tail.end)) || tail_fold(&snapshot, tail).is_some()
    });
}

/// Whether a file of `format` has a canonical layout for View Format to draw,
/// as JSON in each dialect and RON have.
///
/// YAML and the delimited formats have none.
pub fn has_layout(format: DataFormat) -> bool {
    match format {
        DataFormat::Json
        | DataFormat::Jsonc
        | DataFormat::Json5
        | DataFormat::Ndjson
        | DataFormat::Ron => true,
        DataFormat::Yaml | DataFormat::Csv | DataFormat::Tsv => false,
    }
}

/// Whether a data file of `format` shows in View Format, given the reader's
/// `choice` and the `lines` and `len` bytes of its text.
///
/// A file with no layout never does. Otherwise the choice decides, and with
/// none a JSON, JSONC, JSON5, or RON text of one line shows laid out, as does
/// one whose lines run longer than 200 bytes on average. An NDJSON text holds
/// a record a line by design, so it shows laid out only by choice.
pub fn view_format_on(format: DataFormat, choice: Option<bool>, lines: u32, len: usize) -> bool {
    if !has_layout(format) {
        return false;
    }

    match (choice, format) {
        (Some(on), _) => on,
        (None, DataFormat::Ndjson) => false,
        (None, _) => lines == 1 || len > MINIFIED_LINE.saturating_mul(lines as usize),
    }
}

/// Whether `buffer`, a data file of `format`, shows in View Format by the
/// reader's choice or else by the shape of its text, as [`view_format_on`]
/// reads them.
///
/// False for an unknown buffer.
pub fn shows_view_format(buffers: &BufferRegistry, buffer: BufferId, format: DataFormat) -> bool {
    let Some(source) = buffers.get(buffer) else {
        return false;
    };
    let (lines, len) = {
        let guard = source.read().expect("buffer poisoned");
        (text_lines(guard.rope()), guard.rope().len())
    };
    view_format_on(format, buffers.view_format(buffer), lines, len)
}

/// The lines of `rope`'s text, where a line break at its end opens no line of
/// its own, so an empty text has none.
pub fn text_lines(rope: &Rope) -> u32 {
    let end = rope.max_point();
    end.row + u32::from(end.column > 0)
}

/// The theme scope a document token of `kind` draws in, as the token channel
/// colors a structured file's text.
///
/// A painter of text that no document holds, such as a value a `set`
/// previews, takes its colors from here, so the text draws as the file's own
/// tokens of that kind draw.
pub fn token_scope(kind: TokenKind) -> String {
    syntax_theme::theme_scope_for_key(stem(kind))
}

/// Installs `channel` as the token channel of each editor of `buffer`.
fn install(
    editors: &mut SlotMap<EditorId, EditorState>,
    buffer: BufferId,
    channel: &BufferSemanticTokens,
) {
    for editor in editors
        .values_mut()
        .filter(|editor| editor.buffer_id == buffer)
    {
        editor
            .display_map
            .set_semantic_token_channel(buffer, channel.clone(), true);
    }
}

/// Gives each editor of `buffer` the facts `facts`, or takes its facts away
/// for `None`.
fn note(
    editors: &mut SlotMap<EditorId, EditorState>,
    buffer: BufferId,
    facts: Option<&Arc<ParseFacts>>,
) {
    for editor in editors
        .values_mut()
        .filter(|editor| editor.buffer_id == buffer)
    {
        editor.parse = facts.cloned();
    }
}

/// Brings the data creases of each editor of `buffer` in line with `folds`,
/// or takes them back for `None`.
fn crease(editors: &mut SlotMap<EditorId, EditorState>, buffer: BufferId, folds: Option<&Folds>) {
    for editor in editors
        .values_mut()
        .filter(|editor| editor.buffer_id == buffer)
    {
        match folds {
            Some(folds) => {
                install_folds(editor, folds);
                settle_tails(editor, &folds.tails);
            },
            None => take_folds(editor),
        }
    }
}

/// Brings the View Format of each editor of `buffer` in line with `layout`,
/// the gaps of the document parsed from the buffer version beside them, or
/// takes it away for `None`, answering whether any editor changed.
///
/// A diff view sets each line beside the base line it replaced, and a base line
/// has no layout. So an editor that shows a diff takes none either.
fn format_view(
    editors: &mut SlotMap<EditorId, EditorState>,
    buffer: BufferId,
    layout: Option<(u64, &[LayoutGap])>,
) -> bool {
    let mut changed = false;
    for editor in editors
        .values_mut()
        .filter(|editor| editor.buffer_id == buffer)
    {
        changed |= match layout.filter(|_| !editor.diff_view) {
            Some((revision, gaps)) => install_layout(editor, revision, gaps),
            None => remove_layout(editor),
        };
    }
    changed
}

/// Gives each editor of `buffer` the notes `marks`, or takes its notes away
/// for `None`.
fn mark(
    editors: &mut SlotMap<EditorId, EditorState>,
    buffer: BufferId,
    marks: Option<&Arc<LineMarks>>,
) {
    for editor in editors
        .values_mut()
        .filter(|editor| editor.buffer_id == buffer)
    {
        editor.marks = marks.cloned();
    }
}

/// Brings [`EditorState::data_path`] of each editor of `buffer` to the path
/// under its cursor in `doc`, the last document parsed from the buffer with
/// the version it was parsed from.
///
/// An editor whose buffer version and cursor offset match its path keeps it,
/// and so does one that reads another version than `doc`'s, since the parse
/// of its version is out.
fn locate(
    editors: &mut SlotMap<EditorId, EditorState>,
    buffer: BufferId,
    doc: Option<&(u64, Arc<Doc>)>,
) {
    for editor in editors
        .values_mut()
        .filter(|editor| editor.buffer_id == buffer)
    {
        if let Some(read) = read_path(editor, doc) {
            editor.data_path = Some(read);
        }
    }
}

/// The path under `editor`'s cursor in `doc`, with the buffer version and
/// cursor offset it reads at and whether the cursor line notes it, or `None`
/// where the editor keeps the path it holds.
///
/// The editor keeps a path that reads its cursor where it stands, and keeps
/// any path while `doc` is of another version than its buffer's, since the
/// parse of that version is out.
///
/// The line notes a path [`PATH_NOTE_DEPTH`] or more levels inside the node
/// that the line's first non-blank byte reads. That byte reads the value of
/// a key the line opens on, so a line of one key and a scalar notes nothing.
fn read_path(
    editor: &EditorState,
    doc: Option<&(u64, Arc<Doc>)>,
) -> Option<(u64, usize, String, bool)> {
    let (version, offset) = cursor_byte(editor);
    let held = editor
        .data_path
        .as_ref()
        .is_some_and(|&(at, from, ..)| (at, from) == (version, offset));
    let (_, standing) = doc.filter(|(parsed, _)| !held && *parsed == version)?;

    let node = standing.node_at(offset);
    let first = first_non_blank(editor.display_map.buffer_snapshot().rope(), offset);
    let inside = depth(&node).saturating_sub(depth(&standing.node_at(first)));
    Some((version, offset, node.path(), inside >= PATH_NOTE_DEPTH))
}

/// The offset of the first byte of the line of `offset` in `rope` that is not
/// a blank, or of the line's end where the line holds only blanks.
fn first_non_blank(rope: &Rope, offset: usize) -> usize {
    let start = offset - rope.offset_to_point(offset).column as usize;
    let blanks = rope
        .chars_at(start)
        .take_while(|c| matches!(c, ' ' | '\t'))
        .count();
    start + blanks
}

/// How many nodes hold `node`, 0 for the root.
fn depth(node: &NodeRef) -> usize {
    iter::successors(node.parent(), NodeRef::parent).count()
}

/// The buffer version `editor` reads and the byte offset of its newest
/// cursor's cell, the byte whose line and column its status row reads.
fn cursor_byte(editor: &EditorState) -> (u64, usize) {
    let buffer = editor.display_map.buffer_snapshot();
    let selection = editor.selections.newest_anchor();
    let offset = cursor_offset(
        buffer.rope(),
        buffer.resolve_anchor(&selection.tail()),
        buffer.resolve_anchor(&selection.head()),
    );
    (buffer.version(), offset)
}

/// Takes the path under the cursor from each editor of `buffer`.
fn forget_paths(editors: &mut SlotMap<EditorId, EditorState>, buffer: BufferId) {
    for editor in editors
        .values_mut()
        .filter(|editor| editor.buffer_id == buffer)
    {
        editor.data_path = None;
    }
}

/// Aims [`EditorState::sort_target`] of the `focused` editor as
/// [`sort_target`] reads it, and takes the target from every other editor.
///
/// Answers whether a target landed, moved, or went.
fn aim_sorts(
    ws: &mut Workspace,
    open: &BTreeMap<String, DataOpen>,
    focused: Option<EditorId>,
) -> bool {
    let aimed = focused.and_then(|id| Some((id, sort_target(ws, open, id)?)));
    let mut moved = false;
    for (id, editor) in ws.editors.iter_mut() {
        let target = aimed.filter(|&(at, _)| at == id).map(|(_, target)| target);
        moved |= mem::replace(&mut editor.sort_target, target) != target;
    }
    moved
}

/// The opening bracket of the object that `s` of the data menu open in editor
/// `id` would put in order, anchored in the editor's text, or `None` where
/// the sort would refuse.
///
/// It reads the object as the sort does, around the cursor in the document of
/// the buffer's text as it stands, for a buffer the sort reads and the editor
/// may write, shown in Data View. An object already in order still reads,
/// since telling so walks the whole object.
fn sort_target(ws: &Workspace, open: &BTreeMap<String, DataOpen>, id: EditorId) -> Option<Anchor> {
    let editor = ws
        .editors
        .get(id)
        .filter(|editor| editor.mode == DATA_MENU)?;
    let buffer = editor.buffer_id;
    let Some((format, Presentation::DataView)) = data_view::presented(&ws.buffers, open, buffer)
    else {
        return None;
    };
    if !sorts(format) || ws.buffers.read_only(buffer).is_some() {
        return None;
    }

    let doc = standing_doc(ws, buffer)?;
    let (_, offset) = cursor_byte(editor);
    let bracket = container_around(doc.node_at(offset), Kind::Record)?.open_bracket()?;
    Some(
        editor
            .display_map
            .buffer_snapshot()
            .anchor_at(bracket.start, Bias::Right),
    )
}

/// Replaces `editor`'s data creases with a crease over each range of `folds`,
/// unless they were made from the same ranges and labels.
///
/// An editor that draws the document's layout takes the ranges of the layout,
/// and any other the ranges of the text as written.
///
/// A data fold keeps the placeholder it was folded under, so each one whose
/// container's label differs from its own folds again under the container's
/// label.
fn install_folds(editor: &mut EditorState, folds: &Folds) {
    let set = match &folds.laid {
        Some(laid) if editor.view_format.is_some() => laid,
        _ => &folds.written,
    };
    if editor.data_creases.0 == set.hash {
        return;
    }

    let (_, stale) = mem::take(&mut editor.data_creases);
    editor.display_map.remove_creases(stale);
    let creases = set
        .ranges
        .iter()
        .map(|(range, label)| Crease::inline(range.clone(), placeholder(label)));
    let ids = editor.display_map.insert_creases(creases);
    editor.data_creases = (set.hash, ids);

    relabel(editor, set);
}

/// Folds the tail of each list of `tails` in `editor`, unless the editor took
/// these folds before or shows a diff.
///
/// So the lists fold when a document first lands in the editor and once a diff
/// view over it closes, and a later landing folds none. An editor in View
/// Format folds none either, since its layout keeps them open.
fn settle_tails(editor: &mut EditorState, tails: &[Tail]) {
    if editor.diff_view || editor.tails_settled {
        return;
    }

    editor.tails_settled = true;
    if editor.view_format.is_none() {
        fold_tails(editor, tails);
    }
}

/// Folds the tail of each list of `tails` in `editor` and records each fold in
/// [`EditorState::list_tails`].
///
/// A tail that would hide a cursor stays open, so an editor that opens on a
/// line deep in a list keeps that line in view.
fn fold_tails(editor: &mut EditorState, tails: &[Tail]) {
    let snapshot = editor.display_map.snapshot();
    let buffer = snapshot.buffer_snapshot();
    let rope = buffer.rope();
    let cursors: Vec<usize> = editor
        .selections
        .all_anchors()
        .iter()
        .map(|selection| {
            let tail = buffer.resolve_anchor(&selection.tail());
            let head = buffer.resolve_anchor(&selection.head());
            cursor_offset(rope, tail, head)
        })
        .collect();

    let mut folds = Vec::new();
    for tail in tails {
        let hidden = buffer.resolve_anchor(&tail.fold.start)..buffer.resolve_anchor(&tail.fold.end);
        let hides_a_cursor = cursors
            .iter()
            .any(|&cursor| hidden.start < cursor && cursor < hidden.end);
        if hidden.is_empty() || hides_a_cursor {
            continue;
        }

        let range = rope.offset_to_point(hidden.start)..rope.offset_to_point(hidden.end);
        folds.push((range, tail_placeholder()));
        editor.list_tails.push(ListTailFold {
            open: tail.open,
            close: tail.close,
            start: tail.fold.start,
            end: tail.fold.end,
            total: tail.total,
            shown: LIST_SHOWN,
        });
    }
    editor.display_map.fold_with(folds);
}

/// Opens the folded tail of each list of `editor`.
pub(crate) fn open_tails(editor: &mut EditorState) {
    editor.list_tails.clear();
    editor
        .display_map
        .remove_folds_tagged(TypeId::of::<ListTail>());
}

/// The fold over `tail`'s list tail in `snapshot`, while it stands.
///
/// The fold is the list-tail fold that starts where `tail` records. An edit
/// that deletes the tail's lines collapses the fold, and the fold map drops
/// it.
fn tail_fold(snapshot: &DisplaySnapshot, tail: &ListTailFold) -> Option<FoldId> {
    let folds = snapshot.fold_snapshot();
    let inlays = folds.inlay_snapshot();
    let layer = inlays.buffer_snapshot();
    let offset = |point| layer.rope().point_to_offset(inlays.to_buffer_point(point));
    let start = layer.resolve_anchor(&tail.start);
    let everything = InlayPoint::default()..folds.to_inlay_point(folds.max_point());

    folds
        .folds_in_range(everything)
        .into_iter()
        .find(|fold| is_list_tail(&fold.placeholder) && offset(fold.range.start) == start)
        .map(|fold| fold.id)
}

/// Folds each data fold of `editor` again under the label of its range in
/// `folds`, where that label differs from the one the fold reads.
///
/// A fold's range is the one that starts where the fold starts, or with only
/// blanks ahead of the fold, as [`DisplaySnapshot::crease_fold`] pairs the two.
/// The blanks stay outside the fold. The fold is replaced alone, so the folds
/// inside it and around it stay folded.
fn relabel(editor: &mut EditorState, folds: &FoldRanges) {
    let (stale, fresh): (Vec<FoldId>, Vec<(Range<Point>, FoldPlaceholder)>) = {
        let snapshot = editor.display_map.snapshot();
        let buffer = snapshot.buffer_snapshot();
        let fold_snapshot = snapshot.fold_snapshot();
        let everything =
            InlayPoint::default()..fold_snapshot.to_inlay_point(fold_snapshot.max_point());
        fold_snapshot
            .folds_in_range(everything)
            .into_iter()
            .filter(|fold| fold.placeholder.type_tag == Some(TypeId::of::<DataFold>()))
            .filter_map(|fold| {
                let start = snapshot.fold_bytes(fold).start;
                let index = folds
                    .ranges
                    .partition_point(|(range, _)| buffer.resolve_anchor(&range.start) <= start)
                    .checked_sub(1)?;
                let (range, label) = &folds.ranges[index];

                let rope = buffer.rope();
                let own = rope
                    .chunks_in_range(buffer.resolve_anchor(&range.start)..start)
                    .all(|chunk| chunk.trim().is_empty());
                (own && *label != fold.placeholder.text).then(|| {
                    let end = buffer.resolve_anchor(&range.end);
                    let range = rope.offset_to_point(start)..rope.offset_to_point(end);
                    (fold.id, (range, placeholder(label)))
                })
            })
            .unzip()
    };
    if stale.is_empty() {
        return;
    }

    editor
        .display_map
        .retain_folds(|id, _| !stale.contains(&id));
    editor.display_map.fold_with(fresh);
}

/// Takes back `editor`'s data creases, opens its data folds and its list-tail
/// folds, and drops the records of its list tails.
fn take_folds(editor: &mut EditorState) {
    if editor.data_creases.0 == 0 && editor.data_creases.1.is_empty() {
        return;
    }

    let (_, creases) = mem::take(&mut editor.data_creases);
    editor.display_map.remove_creases(creases);
    editor.list_tails.clear();
    editor.tails_settled = false;
    let tags = [
        Some(TypeId::of::<DataFold>()),
        Some(TypeId::of::<ListTail>()),
    ];
    editor
        .display_map
        .retain_folds(|_, placeholder| !tags.contains(&placeholder.type_tag));
}

/// Whether a fold under `placeholder` hides the tail of a long list.
pub(crate) fn is_list_tail(placeholder: &FoldPlaceholder) -> bool {
    placeholder.type_tag == Some(TypeId::of::<ListTail>())
}

/// Whether a fold under `placeholder` hides blanks that View Format draws its
/// own blank text in place of.
pub(crate) fn is_layout_fold(placeholder: &FoldPlaceholder) -> bool {
    placeholder.type_tag == Some(TypeId::of::<LayoutFold>())
}

/// The placeholder of a data fold that reads `label`.
fn placeholder(label: &Arc<str>) -> FoldPlaceholder {
    FoldPlaceholder {
        text: Arc::clone(label),
        type_tag: Some(TypeId::of::<DataFold>()),
        ..FoldPlaceholder::default()
    }
}

/// The placeholder of a list tail's fold, empty so the last shown item's line
/// reads as the text spells it.
fn tail_placeholder() -> FoldPlaceholder {
    FoldPlaceholder {
        text: Arc::from(""),
        type_tag: Some(TypeId::of::<ListTail>()),
        ..FoldPlaceholder::default()
    }
}

/// Draws `gaps`, the layout of the document parsed from buffer version
/// `revision`, over `editor`'s text, answering whether it laid the text out
/// again.
///
/// Each gap draws its blank text as a layout inlay at its start, and a fold
/// with an empty placeholder hides its real bytes. An editor whose layout
/// stands from the same document under the same folds keeps it, and any other
/// changes only the inlays and folds that differ from the ones it holds.
///
/// The editor numbers its rows by line and column. The tails of its long lists
/// open, since a tail's fold ends past the line break of its last item's line
/// and would swallow the break the layout draws before the closing bracket.
///
/// A cursor on a blank the layout comes to hide steps onto the byte after its
/// run, as [`EditorState::leave_hidden_runs`] lands a cursor that jumped.
fn install_layout(editor: &mut EditorState, revision: u64, gaps: &[LayoutGap]) -> bool {
    let folded = editor.display_map.snapshot().version();
    if editor.view_format.as_ref().map(|held| held.stamp) == Some((revision, folded)) {
        return false;
    }

    open_tails(editor);

    let snapshot = editor.display_map.snapshot();
    let drawn = drawing_gaps(&snapshot, gaps);
    let (held, numbering) = match editor.view_format.take() {
        Some(held) => (held.inlays, held.numbering),
        None => (Vec::new(), editor.display_map.gutter_numbering()),
    };
    let inlays = splice_layout(editor, held, &drawn);
    fold_layout(editor, &snapshot, &drawn);
    editor
        .display_map
        .set_gutter_numbering(GutterNumbering::LineColumn);

    let stamp = (revision, editor.display_map.snapshot().version());
    editor.view_format = Some(ViewFormat {
        stamp,
        inlays,
        numbering,
    });
    editor.leave_hidden_runs(None, false);
    true
}

/// Each gap of `gaps` that draws over `snapshot`'s text, in text order.
///
/// A gap that starts in a fold with a placeholder draws nothing, so a container
/// the reader folded keeps its chip on one row. While ranges show, a gap outside
/// them draws nothing either, nor does one whose bytes reach from one range into
/// another.
///
/// A gap whose blanks reach such a fold hides them up to the fold and draws no
/// text. Blanks typed right behind a folded container's bracket stand there,
/// outside the fold, and the chip stays on the bracket's row.
///
/// The preview of a value stands for the value alone. The gaps inside the
/// value draw nothing, nor does a gap whose blanks the preview replaces, as a
/// key that goes into `{ }` does. The gap that ends where the value starts
/// draws, so the value keeps its blank or its row.
fn drawing_gaps<'a>(snapshot: &DisplaySnapshot, gaps: &'a [LayoutGap]) -> Vec<DrawnGap<'a>> {
    let buffer = snapshot.buffer_snapshot();
    let offsets = {
        let anchors: Vec<Anchor> = gaps
            .iter()
            .flat_map(|gap| [gap.at, gap.hide.start, gap.hide.end])
            .collect();
        buffer.resolve_anchors_batch(&anchors)
    };

    // The spans run in the order of their starts, so the first one a gap has
    // not passed is the earliest-starting fold that could hold it, and a fold
    // nested in another ends before the outer one is passed.
    let mut chips = snapshot
        .fold_spans(|placeholder| !placeholder.text.is_empty() && placeholder.preview.is_none())
        .into_iter()
        .peekable();
    let mut previews = snapshot
        .fold_spans(|placeholder| placeholder.preview.is_some())
        .into_iter()
        .peekable();
    let ranged = snapshot.shows_ranges();

    gaps.iter()
        .zip(offsets.as_chunks::<3>().0)
        .filter_map(|(gap, &[start, hide_start, hide_end])| {
            while chips.next_if(|chip| chip.end <= start).is_some() {}
            while previews.next_if(|value| value.end <= start).is_some() {}

            let chip_start = chips.peek().map_or(usize::MAX, |chip| chip.start);
            let hide = hide_start..hide_end.min(chip_start);
            let folded =
                chip_start <= start || previews.peek().is_some_and(|value| value.start < hide.end);
            let split = ranged && {
                let slot = snapshot.shown_slot(start);
                slot.is_none() || slot != snapshot.shown_slot(hide.end)
            };
            if folded || split {
                return None;
            }

            let gap = match chip_start <= hide_end {
                true => Cow::Owned(LayoutGap {
                    at: gap.at,
                    hide: gap.hide.start..buffer.anchor_at(chip_start, Bias::Left),
                    text: Arc::from(""),
                }),
                false => Cow::Borrowed(gap),
            };
            Some((start, hide, gap))
        })
        .collect()
}

/// Splices `editor`'s layout inlays from `held` to one for each gap of `drawn`
/// with blank text to draw, answering the inlays it holds after, in text
/// order.
fn splice_layout(
    editor: &mut EditorState,
    held: Vec<LayoutInlay>,
    drawn: &[DrawnGap<'_>],
) -> Vec<LayoutInlay> {
    let mut held: Vec<(usize, LayoutInlay)> = {
        let anchors: Vec<Anchor> = held.iter().map(|&(_, at, _)| at).collect();
        let offsets = editor
            .display_map
            .buffer_snapshot()
            .resolve_anchors_batch(&anchors);
        offsets.into_iter().zip(held).collect()
    };
    held.sort_by(|(a, (.., a_text)), (b, (.., b_text))| (a, a_text).cmp(&(b, b_text)));
    let wanted: Vec<(usize, &LayoutGap)> = drawn
        .iter()
        .filter(|(.., gap)| !gap.text.is_empty())
        .map(|(at, _, gap)| (*at, gap.as_ref()))
        .collect();

    let (remove, insert) = {
        let held: Vec<(usize, &str)> = held.iter().map(|(at, (.., text))| (*at, &**text)).collect();
        let wanted: Vec<(usize, &str)> = wanted.iter().map(|(at, gap)| (*at, &*gap.text)).collect();
        inlay_plan(&held, &wanted)
    };
    if remove.is_empty() && insert.is_empty() {
        return held.into_iter().map(|(_, inlay)| inlay).collect();
    }

    let removed = remove.iter().map(|&index| held[index].1.0).collect();
    let inserted = insert
        .iter()
        .map(|&index| {
            let (_, gap) = wanted[index];
            (gap.at, gap.text.to_string(), InlayKind::Layout)
        })
        .collect();
    let ids = editor.display_map.splice_inlays(removed, inserted);

    let mut kept: Vec<(usize, LayoutInlay)> = held
        .into_iter()
        .enumerate()
        .filter(|(index, _)| remove.binary_search(index).is_err())
        .map(|(_, inlay)| inlay)
        .collect();
    kept.extend(insert.iter().zip(ids).map(|(&index, id)| {
        let (at, gap) = wanted[index];
        (at, (id, gap.at, Arc::clone(&gap.text)))
    }));
    kept.sort_by_key(|&(at, _)| at);
    kept.into_iter().map(|(_, inlay)| inlay).collect()
}

/// Which of the `held` inlays to remove and which of the `wanted` ones to
/// insert, as indexes in ascending order, so the inlays held after are the
/// wanted ones.
///
/// Each inlay is its offset and its text, and both lists run in that order.
/// An inlay held at the offset and with the text of one wanted stays, so a
/// landing that changes a few places splices a few inlays.
fn inlay_plan(held: &[(usize, &str)], wanted: &[(usize, &str)]) -> (Vec<usize>, Vec<usize>) {
    let (mut remove, mut insert) = (Vec::new(), Vec::new());
    let (mut h, mut w) = (0, 0);
    while h < held.len() && w < wanted.len() {
        match held[h].cmp(&wanted[w]) {
            Ordering::Equal => {
                h += 1;
                w += 1;
            },
            Ordering::Less => {
                remove.push(h);
                h += 1;
            },
            Ordering::Greater => {
                insert.push(w);
                w += 1;
            },
        }
    }
    remove.extend(h..held.len());
    insert.extend(w..wanted.len());
    (remove, insert)
}

/// Folds the real bytes each gap of `drawn` hides under an empty placeholder,
/// unless the layout folds of `snapshot` hide just those bytes.
///
/// The folds stand in `editor`'s fold layer, where a fold key can open one, so
/// the check reads the folds standing rather than the ones last made.
fn fold_layout(editor: &mut EditorState, snapshot: &DisplaySnapshot, drawn: &[DrawnGap<'_>]) {
    let tag = Some(TypeId::of::<LayoutFold>());
    let hidden: Vec<(&Range<usize>, &LayoutGap)> = drawn
        .iter()
        .filter(|(_, hide, _)| !hide.is_empty())
        .map(|(_, hide, gap)| (hide, gap.as_ref()))
        .collect();
    let standing = snapshot.fold_spans(is_layout_fold);
    if hidden.iter().map(|&(hide, _)| hide).eq(&standing) {
        return;
    }

    editor
        .display_map
        .remove_folds_tagged(TypeId::of::<LayoutFold>());
    let ranges = hidden.iter().map(|(_, gap)| gap.hide.clone()).collect();
    editor.display_map.fold_anchored(
        ranges,
        FoldPlaceholder {
            text: Arc::from(""),
            merge_adjacent: false,
            type_tag: tag,
            ..FoldPlaceholder::default()
        },
    );
}

/// Takes View Format's layout out of `editor`, answering whether it held one.
///
/// The inlays and the folds over hidden runs go, and the gutter shows what it
/// did before the layout.
pub(crate) fn remove_layout(editor: &mut EditorState) -> bool {
    let Some(held) = editor.view_format.take() else {
        return false;
    };

    let ids = held.inlays.into_iter().map(|(id, ..)| id).collect();
    editor.display_map.splice_inlays(ids, Vec::new());
    editor
        .display_map
        .remove_folds_tagged(TypeId::of::<LayoutFold>());
    editor.display_map.set_gutter_numbering(held.numbering);
    true
}

/// The structured buffers of `ws` that a view reads, each with how the views
/// read it.
///
/// An editor reads its buffer while the buffer presents in Data View, by the
/// reader's choice or else by `open`. A table reads its file however the
/// buffer presents.
fn read_buffers(ws: &Workspace, open: &BTreeMap<String, DataOpen>) -> HashMap<BufferId, Read> {
    let tabled = ws
        .tables
        .values()
        .filter_map(|table| table.source.buffer())
        .map(|buffer| (buffer, false));
    let shown = ws
        .editors
        .values()
        .map(|editor| editor.buffer_id)
        .filter(|&buffer| {
            matches!(
                data_view::presented(&ws.buffers, open, buffer),
                Some((_, Presentation::DataView))
            )
        })
        .map(|buffer| (buffer, true));

    let mut read = HashMap::new();
    for (buffer, shown) in tabled.chain(shown) {
        let Some(format) = ws.buffers.data_name(buffer).and_then(table::source_format) else {
            continue;
        };
        if format.structured() {
            read.entry(buffer).or_insert(Read { format, shown }).shown |= shown;
        }
    }
    read
}

/// The token channel that colors `snapshot`'s text by `doc`'s tokens, each in
/// its kind's syntax theme key.
///
/// `doc` must be the document read from `snapshot`'s text, since its tokens
/// are offsets into that text.
fn channel(
    doc: &Doc,
    snapshot: &TextBufferSnapshot,
    styles: &SyntaxStyles,
) -> BufferSemanticTokens {
    let items: Vec<_> = doc
        .tokens_in(0..doc.text().len())
        .iter()
        .map(|token| (token.span(), Some(stem(token.kind)), None))
        .collect();
    let (tokens, ends, _) = semantic_tokens::anchor_tokens(&items, snapshot, styles);
    BufferSemanticTokens::with_resolved_ends(tokens, Arc::clone(&styles.interner), &ends)
}

/// The places where `gaps`, the canonical layout of `doc`, differs from its
/// text, anchored in `snapshot`, the text `doc` was read from.
///
/// The gap after the last token is left out, since the text's own end stands
/// for the line break the layout wants there. A layout that differs in more
/// than [`GAP_LIMIT`] places answers [`Layout::TooLarge`].
fn lay_out(mut gaps: Vec<Gap>, doc: &Arc<Doc>, snapshot: &TextBufferSnapshot) -> Layout {
    let text = doc.text();
    gaps.pop();
    gaps.retain(|gap| gap.text != text[gap.span.clone()]);
    if gaps.len() > GAP_LIMIT {
        return Layout::TooLarge;
    }

    let (starts, ends): (Vec<usize>, Vec<usize>) = gaps
        .iter()
        .map(|gap| (gap.span.start, gap.span.end))
        .unzip();
    let at = snapshot.anchors_at_batch(&starts, Bias::Left);
    let hide_starts = snapshot.anchors_at_batch(&starts, Bias::Right);
    let hide_ends = snapshot.anchors_at_batch(&ends, Bias::Left);
    let gaps = gaps
        .into_iter()
        .zip(at)
        .zip(hide_starts.into_iter().zip(hide_ends))
        .map(|((gap, at), (start, end))| LayoutGap {
            at,
            hide: start..end,
            text: Arc::from(gap.text),
        })
        .collect();
    Layout::Gaps(gaps)
}

/// The diagnostics of `doc`'s errors and warnings, each anchored in
/// `snapshot`, the text `doc` was read from.
///
/// A note publishes nothing. Each diagnostic covers the bytes [`covered`]
/// gives its problem, and its range counts UTF-16 units, the encoding a
/// reader assumes of a source that negotiated none.
fn problems_of(doc: &Doc, snapshot: &TextBufferSnapshot) -> Problems {
    let text = &snapshot.visible_text;
    let position = |offset| util::byte_offset_to_lsp_pos(text, offset, OffsetEncoding::Utf16);
    let (diagnostics, spans) = doc
        .problems()
        .iter()
        .filter_map(|problem| {
            let severity = match problem.level {
                Level::Error => DiagnosticSeverity::ERROR,
                Level::Warning => DiagnosticSeverity::WARNING,
                Level::Note => return None,
            };
            let span = covered(text, problem.span.clone());
            let diagnostic = Diagnostic {
                range: LspRange::new(position(span.start), position(span.end)),
                severity: Some(severity),
                source: Some(DATA_SOURCE.into()),
                message: problem.message.clone(),
                ..Diagnostic::default()
            };
            let anchors = (
                snapshot.anchor_at(span.start, Bias::Right),
                snapshot.anchor_at(span.end, Bias::Left),
            );
            Some((
                diagnostic,
                PublishedSpan {
                    anchors: Some(anchors),
                },
            ))
        })
        .unzip();
    Problems { diagnostics, spans }
}

/// The bytes of `text` that a problem at `span` marks.
///
/// An empty span, where something is missing, marks the char at its offset.
/// Where the offset ends a line it marks the last char before it past any
/// line breaks, so a closer missing after a file's last line marks that
/// line's last char. Only a text with no char before the offset keeps the
/// span empty.
fn covered(text: &Rope, span: Range<usize>) -> Range<usize> {
    let marked = marked(text, span);
    if !marked.is_empty() {
        return marked;
    }

    let mut after = marked.start;
    for before in text.reversed_chars_at(marked.start) {
        if !line_break(before) {
            return after - before.len_utf8()..after;
        }
        after -= before.len_utf8();
    }
    marked
}

/// The bytes of `text` that a problem at `span` grounds.
///
/// An empty span, where something is missing, marks the char at its offset,
/// so a missing comma grounds the blank where it belongs. Where the offset
/// ends a line or the text, the span stays empty, and stands for the cell
/// after the line's text.
fn marked(text: &Rope, span: Range<usize>) -> Range<usize> {
    let start = span.start.min(text.len());
    let end = span.end.clamp(start, text.len());
    if end > start {
        return start..end;
    }

    match text.chars_at(start).next().filter(|&at| !line_break(at)) {
        Some(at) => start..start + at.len_utf8(),
        None => start..start,
    }
}

fn line_break(at: char) -> bool {
    matches!(at, '\n' | '\r')
}

/// The grounds of `doc`'s errors and warnings in `text`, the text it was read
/// from, in the order of their starts.
///
/// Each problem grounds the bytes [`marked`] gives it, one ground for each
/// line those bytes reach, so no ground spans two lines. A problem whose
/// bytes hold no text of a line is an empty ground at its start.
fn ground_spans(doc: &Doc, text: &Rope) -> Vec<(Range<usize>, NoteKind)> {
    let mut grounds: Vec<(Range<usize>, NoteKind)> = doc
        .problems()
        .iter()
        .filter_map(|problem| {
            let kind = match problem.level {
                Level::Error => NoteKind::Error,
                Level::Warning => NoteKind::Warning,
                Level::Note => return None,
            };
            Some((marked(text, problem.span.clone()), kind))
        })
        .flat_map(|(span, kind)| line_parts(text, span).map(move |part| (part, kind)))
        .collect();
    grounds.sort_by_key(|(span, _)| (span.start, span.end));
    grounds
}

/// The parts of `span` that hold text of a line of `text`, one a line, or the
/// empty span at `span`'s start where no part does.
pub(crate) fn line_parts(text: &Rope, span: Range<usize>) -> impl Iterator<Item = Range<usize>> {
    let rows = text.offset_to_point(span.start).row..=text.offset_to_point(span.end).row;
    let parts: Vec<Range<usize>> = rows
        .map(|row| text.row_byte_range(row))
        .map(|line| span.start.max(line.start)..span.end.min(line.end))
        .filter(|part| !part.is_empty())
        .collect();
    let empty = parts.is_empty().then_some(span.start..span.start);
    parts.into_iter().chain(empty)
}

/// Clears the problems the store published under `path`.
fn clear(diagnostics: &mut DiagnosticSet, path: PathBuf) {
    diagnostics.replace_from_server(path, DATA_SOURCE.into(), Vec::new(), Vec::new());
}

/// The span between the brackets of each container of `doc` that breaks over
/// rows, in document order, with the label its fold reads.
///
/// Without `gaps` a container breaks over the lines of the text. With `gaps`,
/// the gaps of `doc`'s canonical layout, it breaks over the rows of the
/// layout, which View Format draws in place of the text's lines.
///
/// The label is the container's size note between two spaces, so a folded
/// record reads as `{ $[2] · 7 keys }`. The list stops at [`FOLD_LIMIT`]
/// ranges.
fn fold_ranges(doc: &Arc<Doc>, gaps: Option<&[Gap]>) -> Vec<(Range<usize>, String)> {
    spanning_containers(doc, gaps)
        .filter_map(|node| {
            let note = shape::size_note(&node)?;
            let inside = node.open_bracket()?.end..node.close_bracket()?.start;
            Some((inside, format!(" {note} ")))
        })
        .take(FOLD_LIMIT)
        .collect()
}

/// Each list of `doc` that spans lines and holds more than [`LIST_FOLD_OVER`]
/// items, in document order, anchored in `snapshot`, the text it was read
/// from.
///
/// A list whose items past the first [`LIST_SHOWN`] take no line of their own
/// has no tail to fold, so it is left out.
fn long_lists(doc: &Arc<Doc>, snapshot: &TextBufferSnapshot) -> Vec<Tail> {
    let rope = &snapshot.visible_text;
    spanning_containers(doc, None)
        .filter(|node| node.kind() == Kind::List)
        .filter_map(|list| {
            let total = list.len().filter(|&len| len > LIST_FOLD_OVER)?;
            let span = tail_span(&list, LIST_SHOWN, rope)?;
            Some(Tail {
                open: snapshot.anchor_at(list.open_bracket()?.start, Bias::Right),
                close: snapshot.anchor_at(list.close_bracket()?.start, Bias::Right),
                fold: snapshot.anchor_at(span.start, Bias::Right)
                    ..snapshot.anchor_at(span.end, Bias::Left),
                total,
            })
        })
        .collect()
}

/// The notes of `doc` at the ends of its lines, anchored in `snapshot`, the
/// text it was read from at buffer version `revision`.
///
/// Each node notes what [`quiet_note`] reads of it, at its [`note_start`]. Each
/// schema note of [`shape::doc_notes`] is a warning at the start of its node's
/// entry, behind the tree view's up triangle, such as `▲ only in 2 of 3`. Each
/// line that holds the start of a problem notes what [`problem_notes`] reads of
/// the line's problems.
///
/// A line keeps at most [`NOTES_PER_LINE`] notes, the heaviest first and
/// then in text order.
///
/// The marks also carry the depth of each line, as [`line_depths`] reads
/// it, and the text's indent width, as the editor's own indent detection
/// reads it, so the guides step as the text indents. They carry the bytes
/// each error and warning marks as its ground, as [`grounds`] anchors them.
fn doc_marks(doc: &Arc<Doc>, snapshot: &TextBufferSnapshot, revision: u64) -> LineMarks {
    let ron = doc.format() == Format::Ron;
    let quiet = noted_nodes(doc).filter_map(|node| {
        let text = quiet_note(&node, ron)?;
        Some((note_start(&node), NoteKind::Quiet, text, None))
    });
    let schema = shape::doc_notes(doc).into_iter().filter_map(|note| {
        let at = doc.get(note.node)?.entry_span().start;
        Some((
            at,
            NoteKind::Warning,
            format!("{SCHEMA_NOTE_MARK}{}", note.text),
            None,
        ))
    });
    let problems = problem_notes(doc, &snapshot.visible_text);
    let found = cap_lines(
        quiet.chain(schema).chain(problems).collect(),
        &snapshot.visible_text,
    );

    let offsets: Vec<usize> = found.iter().map(|(at, ..)| *at).collect();
    let notes = snapshot
        .anchors_at_batch(&offsets, Bias::Right)
        .into_iter()
        .zip(found)
        .map(|(at, (_, kind, text, chip))| LineNote {
            at,
            kind,
            text,
            chip,
        })
        .collect();

    let depths = {
        let found = line_depths(doc);
        let offsets: Vec<usize> = found.iter().map(|(at, _)| *at).collect();
        snapshot
            .anchors_at_batch(&offsets, Bias::Right)
            .into_iter()
            .zip(found)
            .map(|(at, (_, depth))| (at, depth))
            .collect()
    };
    let indent_width = stoat_text::detect_indent_style(&snapshot.visible_text)
        .map_or(FALLBACK_INDENT, |style| {
            style.indent_width(DEFAULT_TAB_SIZE as usize) as u32
        });

    LineMarks {
        revision,
        notes,
        depths,
        indent_width,
        grounds: grounds(doc, snapshot),
    }
}

/// The note of each line of `text`, the text `doc` was read from, that holds
/// the start of a problem of `doc`, at the line's first problem.
///
/// The note is what [`problem::line_note`] words of the line's problems in
/// text order, of the kind of the line's heaviest problem, with a remark
/// reading as a quiet note. A line whose problems carry fixes takes a chip
/// of [`FIX_CHORD`] and the fixes' labels, such as `Space T a remove`.
fn problem_notes(doc: &Doc, text: &Rope) -> Vec<FoundNote> {
    let lined: Vec<(u32, &Problem)> = doc
        .problems()
        .iter()
        .map(|problem| (text.offset_to_point(problem.span.start).row, problem))
        .collect();

    lined
        .chunk_by(|(above, _), (below, _)| above == below)
        .map(|line| {
            let problems: Vec<&Problem> = line.iter().map(|(_, problem)| *problem).collect();
            let kind = problems
                .iter()
                .map(|problem| match problem.level {
                    Level::Error => NoteKind::Error,
                    Level::Warning => NoteKind::Warning,
                    Level::Note => NoteKind::Quiet,
                })
                .fold(NoteKind::Quiet, NoteKind::max);
            let (note, label) = problem::line_note(&problems);
            let chip = (!label.is_empty()).then(|| format!("{FIX_CHORD} {label}"));
            (problems[0].span.start, kind, note, chip)
        })
        .collect()
}

/// The grounds of `doc`'s problems that [`ground_spans`] reads, anchored in
/// `snapshot`, the text `doc` was read from, as [`anchored_grounds`] anchors
/// them.
fn grounds(doc: &Doc, snapshot: &TextBufferSnapshot) -> Vec<(Range<Anchor>, NoteKind)> {
    anchored_grounds(ground_spans(doc, &snapshot.visible_text), snapshot)
}

/// The notes and grounds View Format draws for `changes`, the spans a save
/// would change in `snapshot` as
/// [`TextBuffer::changes_since_save`](crate::buffer::TextBuffer::changes_since_save)
/// reads them, with `doc` read from that same text, stamped `stamp`.
///
/// Each of the first [`EDIT_NOTES`] spans notes its start with the bytes the
/// last save left in it, as [`edit_note`] words them. It grounds the token of
/// `doc` that holds the whole span, or the span itself where no token does,
/// one ground a line, as a problem's bytes are grounded.
fn edit_layer(
    changes: &[(Range<usize>, String)],
    doc: &Doc,
    snapshot: &TextBufferSnapshot,
    stamp: u64,
) -> MarkLayer {
    let changes = &changes[..changes.len().min(EDIT_NOTES)];
    let starts: Vec<usize> = changes.iter().map(|(range, _)| range.start).collect();
    let notes = snapshot
        .anchors_at_batch(&starts, Bias::Right)
        .into_iter()
        .zip(changes)
        .map(|(at, (_, saved))| LineNote {
            at,
            kind: NoteKind::Edit,
            text: edit_note(saved),
            chip: None,
        })
        .collect();

    let text = &snapshot.visible_text;
    let mut spans: Vec<(Range<usize>, NoteKind)> = changes
        .iter()
        .map(|(range, _)| holding_token(doc, range).unwrap_or_else(|| range.clone()))
        .flat_map(|span| line_parts(text, span))
        .map(|part| (part, NoteKind::Edit))
        .collect();
    spans.sort_by_key(|(span, _)| (span.start, span.end));
    spans.dedup();

    MarkLayer {
        stamp,
        notes,
        grounds: anchored_grounds(spans, snapshot),
        ..MarkLayer::default()
    }
}

/// The span of the token of `doc` that holds all of `range`, or `None` where
/// no one token does, as for a range between two tokens or over several.
fn holding_token(doc: &Doc, range: &Range<usize>) -> Option<Range<usize>> {
    doc.tokens_in(range.clone())
        .iter()
        .map(|token| token.start as usize..token.end as usize)
        .find(|token| token.start <= range.start && range.end <= token.end)
}

/// The note of an unsaved edit whose span held `saved` at the last save, such
/// as `edited: was 2`.
///
/// The saved bytes read with each run of blanks and line breaks as one space
/// and none at either end, since a note draws on one row. They are cut to
/// [`EDIT_NOTE_CHARS`] characters, the last an ellipsis where any were cut. A
/// span that held nothing reads `edited: added`, and one that held only
/// blanks reads `edited: was blanks`.
fn edit_note(saved: &str) -> String {
    if saved.is_empty() {
        return "edited: added".to_string();
    }
    let was = saved.split_whitespace().collect::<Vec<_>>().join(" ");
    if was.is_empty() {
        return "edited: was blanks".to_string();
    }

    match was.chars().count() > EDIT_NOTE_CHARS {
        true => {
            let kept: String = was.chars().take(EDIT_NOTE_CHARS - 1).collect();
            format!("edited: was {kept}\u{2026}")
        },
        false => format!("edited: was {was}"),
    }
}

/// The layer of the quiet note that `source`, a file of `format` that the
/// reader chose to show as written, reads at the end of its first line, or
/// `None` where the shape of its text keeps it as written by itself.
///
/// The note says that the file opens in View Format by default, as
/// [`view_format_on`] reads the shape with no choice made. The stamp is one
/// past `version`, so the layer differs from the layer of the edits that View
/// Format draws at that version.
fn written_layer(source: &SharedBuffer, format: DataFormat, version: u64) -> Option<MarkLayer> {
    let guard = source.read().expect("buffer poisoned");
    let rope = guard.rope();
    if !view_format_on(format, None, text_lines(rope), rope.len()) {
        return None;
    }

    let note = LineNote {
        at: guard.snapshot.anchor_at(0, Bias::Left),
        kind: NoteKind::Quiet,
        text: MINIFIED_NOTE.to_owned(),
        chip: None,
    };
    Some(MarkLayer {
        stamp: version + 1,
        notes: vec![note],
        ..MarkLayer::default()
    })
}

/// `found`, grounds of bytes of `snapshot` in the order of their starts,
/// anchored in `snapshot`.
///
/// A ground's start binds right and its end left, as a published span's do,
/// so text typed at either edge stays out of it. An empty ground ends at its
/// own start anchor, which keeps it empty however the text moves.
pub(crate) fn anchored_grounds(
    found: Vec<(Range<usize>, NoteKind)>,
    snapshot: &TextBufferSnapshot,
) -> Vec<(Range<Anchor>, NoteKind)> {
    let (starts, ends): (Vec<usize>, Vec<usize>) =
        found.iter().map(|(span, _)| (span.start, span.end)).unzip();
    let starts = snapshot.anchors_at_batch(&starts, Bias::Right);
    let ends = snapshot.anchors_at_batch(&ends, Bias::Left);

    found
        .into_iter()
        .zip(starts.into_iter().zip(ends))
        .map(|((span, kind), (start, end))| match span.is_empty() {
            true => (start..start, kind),
            false => (start..end, kind),
        })
        .collect()
}

/// The depth of each line of `doc`'s text whose depth differs from the line
/// before it, as the line's first byte and its depth, in line order.
///
/// A line reads the deepest node whose entry holds its first non-blank byte,
/// or its end where it has none, as [`Doc::node_at`] finds that node, and
/// takes its depth as [`line_depth`] reads it. One walk over the nodes in
/// text order serves every line, since `node_at` walks a container's
/// entries from its first, which a line at a time would make quadratic in a
/// long object.
fn line_depths(doc: &Arc<Doc>) -> Vec<(usize, u8)> {
    let text = doc.text();
    let bytes = text.as_bytes();
    let holds = |node: &NodeRef, offset: usize| {
        let entry = node.entry_span();
        entry.contains(&offset) || (offset == entry.end && offset == text.len())
    };

    let mut nodes = in_text_order(doc).peekable();
    let mut chain = vec![(doc.root(), 0)];
    let mut depths = Vec::new();
    let mut last = None;
    let starts = iter::once(0).chain(text.match_indices('\n').map(|(at, _)| at + 1));
    for start in starts {
        let blanks = bytes[start..]
            .iter()
            .take_while(|byte| matches!(byte, b' ' | b'\t'))
            .count();
        let first = start + blanks;

        while let Some((node, depth)) = nodes.next_if(|(node, _)| node.entry_span().start <= first)
        {
            let opens = node.entry_span().start;
            while chain.len() > 1 && chain.last().is_some_and(|(top, _)| !holds(top, opens)) {
                chain.pop();
            }
            chain.push((node, depth));
        }
        while chain.len() > 1 && chain.last().is_some_and(|(top, _)| !holds(top, first)) {
            chain.pop();
        }

        let depth = chain
            .last()
            .map_or(0, |(node, depth)| line_depth(node, *depth, start, first));
        if last != Some(depth) {
            depths.push((start, depth));
            last = Some(depth);
        }
    }
    depths
}

/// Every node of `doc` below its root with its depth, the root's children at
/// 1, in the order their entries start in the text.
///
/// A tagged node's payload stands a level under it, as its first child.
///
/// The copy at a YAML alias or merge key comes without the nodes in it, since their
/// places are those of the value that it copies.
fn in_text_order(doc: &Arc<Doc>) -> impl Iterator<Item = (NodeRef, u8)> {
    let mut stack: Vec<(NodeRef, u8)> = doc
        .root()
        .first_child()
        .map(|child| (child, 1))
        .into_iter()
        .collect();
    iter::from_fn(move || {
        let (node, depth) = stack.pop()?;
        stack.extend(node.next_sibling().map(|sibling| (sibling, depth)));
        if !node.aliased() {
            stack.extend(
                node.first_child()
                    .map(|child| (child, depth.saturating_add(1))),
            );
        }
        Some((node, depth))
    })
}

/// The depth of a line that starts at byte `start`, read from `node`, the
/// deepest node at depth `depth` whose entry holds the line's first byte
/// `first`.
///
/// A byte between a container's brackets that no entry of the container
/// holds is blank space or a comment among its entries, so the line takes
/// their depth, one under the container. A byte on the container's key,
/// its opening, or its closing bracket takes the container's own depth.
///
/// A line that starts inside a value whose text began on an earlier line,
/// such as a string spanning lines or one no quote closes, reads 0, since
/// its leading blanks are that value's text and no indent.
fn line_depth(node: &NodeRef, depth: u8, start: usize, first: usize) -> u8 {
    let span = node.span();
    match node.kind() {
        Kind::List | Kind::Record | Kind::Tagged => {
            let opens = node.open_bracket().map_or(span.start + 1, |open| open.end);
            let closes = node.close_bracket().map_or(span.end, |close| close.start);
            depth.saturating_add(u8::from((opens..closes).contains(&first)))
        },
        _ if span.start < start && span.contains(&first) => 0,
        _ => depth,
    }
}

/// The notes of `found` that their lines of `rope` keep, at most
/// [`NOTES_PER_LINE`] a line, in text order.
///
/// A line keeps its heaviest notes first, and of one kind the earliest, so it
/// keeps the notes it draws.
fn cap_lines(found: Vec<FoundNote>, rope: &Rope) -> Vec<FoundNote> {
    let mut lined: Vec<(u32, FoundNote)> = found
        .into_iter()
        .map(|note| (rope.offset_to_point(note.0).row, note))
        .collect();
    lined.sort_by_key(|(line, (at, kind, ..))| (*line, Reverse(*kind), *at));

    let mut kept = Vec::with_capacity(lined.len());
    let mut last_line = None;
    let mut on_line = 0;
    for (line, note) in lined {
        on_line = if last_line == Some(line) {
            on_line + 1
        } else {
            1
        };
        last_line = Some(line);
        if on_line <= NOTES_PER_LINE {
            kept.push(note);
        }
    }
    kept.sort_by_key(|(at, ..)| *at);
    kept
}

/// The quiet note `node` reads at the end of its line, or `None` for a node
/// that reads none.
///
/// A node of a RON document, `ron`, reads the Rust type its text spells, as
/// [`shape::type_note`] writes it, such as `struct Theme · 7 fields`,
/// `tuple (u8, u8)`, or `Option::Some`. A node of any other format reads its
/// size, as [`shape::size_note`] writes it for a container. A string that
/// reads neither reads its [`escape_note`].
fn quiet_note(node: &NodeRef, ron: bool) -> Option<String> {
    let note = if ron {
        shape::type_note(node)
    } else {
        shape::size_note(node)
    };
    note.or_else(|| escape_note(node))
}

/// The note of a string whose text holds escapes, which Data View shows as
/// the text spells them, such as `escapes kept as typed: \" and \n`.
///
/// The note names the string's distinct escapes in the order they first
/// appear, two at most, and ends in ` and more` when the string holds others.
fn escape_note(node: &NodeRef) -> Option<String> {
    if node.kind() != Kind::String {
        return None;
    }

    let doc = node.doc();
    let found = doc
        .tokens_in(node.span())
        .iter()
        .filter(|token| token.kind == TokenKind::Escape)
        .filter_map(|token| doc.text().get(token.span()));
    let mut escapes: Vec<&str> = Vec::with_capacity(3);
    for escape in found {
        if !escapes.contains(&escape) {
            escapes.push(escape);
        }
        if escapes.len() > 2 {
            break;
        }
    }

    let named = match escapes.as_slice() {
        [] => return None,
        [only] => only.to_string(),
        [first, second] => format!("{first} and {second}"),
        [first, second, ..] => format!("{first} and {second} and more"),
    };
    Some(format!("escapes kept as typed: {named}"))
}

/// Each node of `doc` whose line can hold its note, in document order.
///
/// A container with no line break between its [`note_start`] and its end is not
/// walked into, since what it holds shares the line of its note. So a minified
/// file answers its root alone, and a YAML block, which has no brackets, counts
/// from its key. A tagged value is always walked into, and its payload takes the
/// same rule.
///
/// The copy that a YAML alias reads as is not walked into either, since what it
/// holds stands on the lines of the anchored value. An entry that is
/// [`NodeRef::merged_in_place`] is left out, since its original has the note.
fn noted_nodes(doc: &Arc<Doc>) -> impl Iterator<Item = NodeRef> {
    let doc = Arc::clone(doc);
    let mut nodes = vec![doc.root()];
    iter::from_fn(move || {
        let node = nodes.pop()?;
        match node.kind() {
            Kind::Tagged => nodes.extend(node.payload()),
            Kind::List | Kind::Record if !node.aliased() => {
                let spans_lines = doc
                    .text()
                    .get(note_start(&node)..node.span().end)
                    .is_some_and(|text| text.contains('\n'));
                if spans_lines {
                    let children = node.children().into_iter().rev();
                    nodes.extend(children.filter(|child| !child.merged_in_place()));
                }
            },
            _ => {},
        }
        Some(node)
    })
}

/// The byte that the quiet note of `node` stands at, its opening bracket.
///
/// The note of a node that the text opens with no bracket stands at the start of
/// its entry, such as at the key of a YAML block.
fn note_start(node: &NodeRef) -> usize {
    node.open_bracket()
        .map_or(node.entry_span().start, |open| open.start)
}

/// Each container of `doc` that breaks over rows, in document order.
///
/// The copies that YAML aliases and merge keys make are left out, since the brackets in
/// them are those of the values they copy.
///
/// Without `gaps` a container breaks where its brackets stand on different
/// lines of the text. With `gaps`, the gaps of `doc`'s canonical layout, it
/// breaks where the layout puts its brackets on different rows.
fn spanning_containers(doc: &Arc<Doc>, gaps: Option<&[Gap]>) -> impl Iterator<Item = NodeRef> {
    let doc = Arc::clone(doc);
    let mut nodes = vec![doc.root()];
    iter::from_fn(move || {
        while let Some(node) = nodes.pop() {
            if node.aliased() {
                continue;
            }

            let brackets = node.open_bracket().zip(node.close_bracket());
            // A container that stays on one row holds none that breaks, so the
            // walk skips what it holds, and a file with no break costs one
            // check.
            if let Some((open, close)) = &brackets
                && !breaks(doc.text(), gaps, open.end..close.start)
            {
                continue;
            }

            // A tagged node's children are its payload's, so the walk steps to
            // the payload itself, whose brackets are the ones the text spells.
            match node.kind() {
                Kind::Tagged => nodes.extend(node.payload()),
                _ => nodes.extend(node.children().into_iter().rev()),
            }
            if brackets.is_some() {
                return Some(node);
            }
        }
        None
    })
}

/// Whether the container whose brackets hold `inside`, bytes of `text`,
/// breaks over the lines of the text or, with `gaps`, over the rows of the
/// canonical layout.
fn breaks(text: &str, gaps: Option<&[Gap]>, inside: Range<usize>) -> bool {
    match gaps {
        // The gap before the closing bracket tells rather than the one after
        // the opening bracket, since a comment that follows the opening
        // bracket keeps the bracket's line and puts the break after itself.
        // The gaps stand in text order, so their ends rise.
        Some(gaps) => gaps
            .binary_search_by_key(&inside.end, |gap| gap.span.end)
            .is_ok_and(|found| gaps[found].text.contains('\n')),
        None => text.get(inside).is_some_and(|span| span.contains('\n')),
    }
}

/// The span of `list`'s tail past its first `shown` items, in the bytes of
/// `rope`, the text the list was read from.
///
/// The span runs from the end of the line where item `shown` ends to the end
/// of the line where the last item ends, so the closing bracket's line keeps
/// its own row. A last item that ends on the closing bracket's line ends the
/// span on the line above instead. `None` when no line lies past the first
/// end.
fn tail_span(list: &NodeRef, shown: usize, rope: &Rope) -> Option<Range<usize>> {
    let row = |offset: usize| rope.offset_to_point(offset).row;
    let line_end = |row: u32| rope.point_to_offset(Point::new(row, rope.line_len(row)));

    let first = row(list.at(i64::try_from(shown).ok()? - 1)?.span().end);
    let above_close = row(list.close_bracket()?.start).checked_sub(1)?;
    let last = row(list.at(-1)?.span().end).min(above_close);
    (first < last).then(|| line_end(first)..line_end(last))
}

/// The items of the list of `doc` whose opening bracket is at byte `open`, and
/// the span of its tail once a page more of it shows past the first `shown`
/// items.
///
/// `None` when no list opens at `open`, or when no more than a page of its
/// items remains past the first `shown`, so the tail opens whole.
fn next_page(
    doc: &Arc<Doc>,
    open: usize,
    shown: usize,
    rope: &Rope,
) -> Option<(usize, Range<usize>)> {
    let list = doc.node_at(open);
    if list.open_bracket()?.start != open {
        return None;
    }
    Some((list.len()?, tail_span(&list, shown + LIST_PAGE, rope)?))
}

/// The syntax theme key a document token of `kind` draws in.
///
/// A string and a number take the keys a tree-sitter capture resolves through.
/// The other kinds take the `.data` keys, since the boards color a key, a
/// quote, and a literal apart from any other language's tokens. A theme that
/// sets no `.data` scope draws each in its family's color.
fn stem(kind: TokenKind) -> &'static str {
    match kind {
        TokenKind::Key | TokenKind::FieldName => "property.data",
        TokenKind::KeyQuote => "property.quote.data",
        TokenKind::String => "string",
        TokenKind::StringQuote => "string.quote.data",
        TokenKind::Escape => "string.escape.data",
        TokenKind::Number => "number",
        TokenKind::Literal => "constant.data",
        TokenKind::Punct => "punctuation.data",
        TokenKind::Comment => "comment.data",
        TokenKind::TypeName => "type.data",
        TokenKind::Error => "error.data",
    }
}

/// The data format of a file whose text reads as `format`, which the same
/// extension gives.
fn data_format(format: SourceFormat) -> DataFormat {
    match format {
        SourceFormat::Csv => DataFormat::Csv,
        SourceFormat::Tsv => DataFormat::Tsv,
        SourceFormat::Json => DataFormat::Json,
        SourceFormat::Jsonc => DataFormat::Jsonc,
        SourceFormat::Json5 => DataFormat::Json5,
        SourceFormat::Ndjson => DataFormat::Ndjson,
        SourceFormat::Ron => DataFormat::Ron,
        SourceFormat::Yaml => DataFormat::Yaml,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FOLD_LIMIT, NOTES_PER_LINE, ParseFacts, data_format, doc_marks, edit_layer, fold_ranges,
        inlay_plan, stem, view_format_on,
    };
    use crate::{
        buffer::{BufferId, TextBuffer},
        data_view::DataFormat,
        data_yaml,
        display_map::syntax_theme,
        line_marks::{LineMarks, NoteKind},
        multi_buffer::MultiBuffer,
        table::{self, SourceFormat},
    };
    use std::sync::{Arc, RwLock};
    use stoat_kit::{doc::token::TokenKind, style::layout};
    use stoat_language::LanguageRegistry;

    /// The settings file of the StructTextErrors board, which breaks JSON
    /// nine times and holds one comment.
    const BOARD_JSON: &str = r#"{
  "name": "stoat",
  "version": "0.4.0",
  "features": ["diff", "tables", "ron",],
  "editor": {
    "tab_width": 4
    "line_numbers": "relative",
    'theme': "ermine_night",
    wrap: true,
  },
  // local overrides
  "limits": { "max_files": 2_000, "timeout": .5 },
  "motd": "welcome to
  "owner": "lee"
"#;

    /// The facts count a document's errors and warnings apart, and read a
    /// list root's records, a record root's keys, and a named RON struct's
    /// name, the one shape that names rather than counts.
    #[test]
    fn the_facts_count_problems_by_level_and_read_the_shape() {
        let facts = |format, text: &str| {
            let doc = table::read_doc("a", Arc::from(text), format, None).expect("the text reads");
            ParseFacts::of(&doc, format)
        };
        let read = |format, errors, warnings, shape: &str, named| ParseFacts {
            format,
            errors,
            warnings,
            shape: shape.to_string(),
            named,
        };

        assert_eq!(
            [
                facts(SourceFormat::Json, "[{\"a\": 1}, {\"a\": 2}, {\"a\": 3}]"),
                facts(SourceFormat::Json, "// a\n{\"a\": [1,], \"b\": 2,}"),
                facts(SourceFormat::Ron, "Theme(name: \"a\", dark: true)"),
                facts(SourceFormat::Ron, "Shade(1)"),
                facts(SourceFormat::Ndjson, "{\"a\": 1}\n{\"a\": 2}\n"),
            ],
            [
                read(DataFormat::Json, 0, 0, "3 records", false),
                read(DataFormat::Json, 2, 1, "2 keys", false),
                read(DataFormat::Ron, 0, 0, "struct Theme", true),
                read(DataFormat::Ron, 0, 0, "1 object", false),
                read(DataFormat::Ndjson, 0, 0, "2 records", false),
            ],
        );
    }

    /// Each source format reads as the data format of the same extension.
    #[test]
    fn each_source_format_reads_as_its_data_format() {
        let formats = [
            SourceFormat::Csv,
            SourceFormat::Tsv,
            SourceFormat::Json,
            SourceFormat::Jsonc,
            SourceFormat::Json5,
            SourceFormat::Ndjson,
            SourceFormat::Ron,
            SourceFormat::Yaml,
        ];

        assert_eq!(
            formats.map(data_format),
            [
                DataFormat::Csv,
                DataFormat::Tsv,
                DataFormat::Json,
                DataFormat::Jsonc,
                DataFormat::Json5,
                DataFormat::Ndjson,
                DataFormat::Ron,
                DataFormat::Yaml,
            ],
        );
    }

    /// A one-line or long-line JSON text opens in View Format and a short-line
    /// one does not. The reader's choice overrides that, except on YAML, which
    /// has no layout, and NDJSON opens laid out only by choice.
    #[test]
    fn view_format_is_automatic_for_one_line_and_long_line_json_only() {
        let rows = [
            (DataFormat::Json, None, 1, 40),
            (DataFormat::Jsonc, None, 11, 300),
            (DataFormat::Json, None, 3, 900),
            (DataFormat::Json, None, 3, 600),
            (DataFormat::Json, Some(false), 1, 40),
            (DataFormat::Ndjson, None, 1, 40),
            (DataFormat::Ndjson, Some(true), 1, 40),
            (DataFormat::Yaml, Some(true), 1, 40),
        ];

        assert_eq!(
            rows.map(|(format, choice, lines, len)| view_format_on(format, choice, lines, len)),
            [true, false, true, false, false, false, true, false],
        );
    }

    /// An inlay held at the offset and with the text of one wanted stays. Every
    /// other held inlay goes and every other wanted one comes, a changed text
    /// at a kept offset among them.
    #[test]
    fn inlay_plan_keeps_what_matches_and_names_the_rest() {
        let held = [(1, "\n  "), (12, " "), (18, "\n  "), (30, " ")];
        let wanted = [(1, "\n  "), (12, "\n"), (18, "\n  "), (25, " "), (40, "\n")];

        assert_eq!(inlay_plan(&held, &wanted), (vec![1, 3], vec![1, 3, 4]));
    }

    /// Each kind draws through a key the syntax theme knows, so no token goes
    /// uncolored for a misspelled key.
    #[test]
    fn each_token_kind_maps_to_its_stem() {
        let kinds = [
            TokenKind::Key,
            TokenKind::KeyQuote,
            TokenKind::String,
            TokenKind::StringQuote,
            TokenKind::Escape,
            TokenKind::Number,
            TokenKind::Literal,
            TokenKind::Punct,
            TokenKind::TypeName,
            TokenKind::FieldName,
            TokenKind::Comment,
            TokenKind::Error,
        ];

        assert_eq!(
            kinds.map(|kind| {
                let key = stem(kind);
                (key, syntax_theme::highlight_id_for_key(key).is_some())
            }),
            [
                ("property.data", true),
                ("property.quote.data", true),
                ("string", true),
                ("string.quote.data", true),
                ("string.escape.data", true),
                ("number", true),
                ("constant.data", true),
                ("punctuation.data", true),
                ("type.data", true),
                ("property.data", true),
                ("comment.data", true),
                ("error.data", true),
            ],
        );
    }

    /// Each container whose brackets stand on different lines is a fold range
    /// from its open bracket's end to its close bracket's start, in document
    /// order and labeled with its size note, and one whose brackets share a
    /// line is none. A RON struct's range is its payload's parentheses.
    #[test]
    fn fold_ranges_cover_each_multi_line_container_between_its_brackets() {
        let ranges = |format, text: &str| {
            let doc = table::read_doc("a", Arc::from(text), format, None).expect("the text reads");
            fold_ranges(&doc, None)
        };
        let json =
            "{\n  \"a\": [\n    1,\n    {\"b\": 2}\n  ],\n  \"c\": {\n    \"d\": true\n  }\n}";
        let at = |needle: &str| json.find(needle).expect("in the text");
        let ron = "Theme(\n    name: \"a\",\n    dark: true,\n)";
        let label = |note: &str| format!(" {note} ");

        assert_eq!(
            (
                ranges(SourceFormat::Json, json),
                ranges(SourceFormat::Ron, ron)
            ),
            (
                vec![
                    (1..json.len() - 1, label("object \u{b7} 2 keys")),
                    (at("[") + 1..at("]"), label("2 items")),
                    (at("{\n    ") + 1..at("}\n}"), label("1 key")),
                ],
                vec![(6..ron.len() - 1, label("2 keys"))],
            ),
        );
    }

    /// The copies at an alias and at a merge key hold the brackets of the anchored
    /// value, which folds once.
    #[test]
    fn a_yaml_value_folds_once_beside_its_aliases() {
        let text = concat!(
            "base: &base\n  net:\n    hosts: [\n      a,\n      b\n    ]\n",
            "one: *base\nall:\n- *base\njob:\n  <<: *base\nlast: {\n  c: 1\n}\n",
        );
        let yaml = data_yaml::grammar(&LanguageRegistry::deferred());
        let doc = table::read_doc("a", Arc::from(text), SourceFormat::Yaml, yaml.as_deref())
            .expect("the text reads");
        let at = |needle: &str| text.find(needle).expect("in the text");

        assert_eq!(
            fold_ranges(&doc, None),
            [
                (at("[") + 1..at("]"), " 2 items ".to_string()),
                (at("{") + 1..at("}"), " 1 key ".to_string()),
            ],
        );
    }

    /// A document of more multi-line containers than [`FOLD_LIMIT`] gives the
    /// first ones in document order.
    #[test]
    fn fold_ranges_stop_at_the_limit() {
        let text = format!("[\n{}[\n]\n]", "[\n],\n".repeat(FOLD_LIMIT - 1));
        let doc = table::read_doc("a", Arc::from(text), SourceFormat::Json, None)
            .expect("the text reads");
        let ranges = fold_ranges(&doc, None);

        assert_eq!(
            (ranges.len(), ranges.last().map(|(range, _)| range.start)),
            (FOLD_LIMIT, Some(3 + 5 * (FOLD_LIMIT - 2))),
        );
    }

    /// The StructViewFormat board's response, minified on one line, has no
    /// container that spans lines. With its layout's gaps the ranges hold the
    /// root, the `items` list, and the `links` record, the containers the
    /// layout breaks over rows, and not the two item records it keeps inline.
    #[test]
    fn fold_ranges_with_a_layout_cover_each_container_the_layout_breaks() {
        let text = r#"{"order_id":10245,"status":"pending","total":37.0,"items":[{"sku":"ERM-01","qty":2,"price":18.5},{"sku":"ERM-07","qty":1,"price":15.0}],"links":{"self":"/v1/orders/10245","pay":"/v1/orders/10245/pay"}}"#;
        let doc = table::read_doc("a", Arc::from(text), SourceFormat::Json, None)
            .expect("the text reads");
        let at = |needle: &str| text.find(needle).expect("in the text");
        let label = |note: &str| format!(" {note} ");

        assert_eq!(
            (
                fold_ranges(&doc, None),
                fold_ranges(&doc, Some(&layout::gaps(&doc)))
            ),
            (
                vec![],
                vec![
                    (1..text.len() - 1, label("object \u{b7} 5 keys")),
                    (at("[") + 1..at("]"), label("2 items")),
                    (at("{\"self\"") + 1..text.len() - 2, label("2 keys")),
                ],
            ),
        );
    }

    /// A list the text spells over lines and the layout keeps on its key's
    /// row folds in the text and not under the layout, which View Format draws
    /// in place of the text's lines.
    #[test]
    fn fold_ranges_with_a_layout_leave_out_a_container_the_layout_keeps_inline() {
        let text = "{\n  \"a\": [\n    1\n  ]\n}\n";
        let doc = table::read_doc("a", Arc::from(text), SourceFormat::Json, None)
            .expect("the text reads");
        let gaps = layout::gaps(&doc);
        let starts = |gaps| {
            fold_ranges(&doc, gaps)
                .into_iter()
                .map(|(range, _)| range.start)
                .collect::<Vec<_>>()
        };

        assert_eq!(
            (starts(None), starts(Some(&gaps))),
            (vec![1, text.find('[').expect("a list") + 1], vec![1]),
        );
    }

    /// A comment after a list's `[` stays on the bracket's line, and the
    /// layout breaks the list after the comment, so the list folds under the
    /// layout though the blank right after its bracket holds no line break.
    #[test]
    fn fold_ranges_with_a_layout_cover_a_list_a_comment_breaks() {
        let text = "{\"a\":[ // why\n1]}";
        let doc = table::read_doc("a", Arc::from(text), SourceFormat::Jsonc, None)
            .expect("the text reads");
        let starts: Vec<usize> = fold_ranges(&doc, Some(&layout::gaps(&doc)))
            .into_iter()
            .map(|(range, _)| range.start)
            .collect();

        assert_eq!(starts, [1, text.find('[').expect("a list") + 1]);
    }

    /// Each container notes its size on the line its bracket opens. A record
    /// on one line notes itself alone, and a RON container reads its Rust
    /// type. A RON line whose comma ends its container also reads that RON
    /// allows the comma.
    #[test]
    fn each_container_notes_its_size_on_the_line_that_opens_it() {
        let json = "[\n  {\n    \"id\": 1,\n    \"tags\": [\"a\", \"b\"],\n    \"none\": []\n  },\n  {\"id\": 2, \"tags\": [[1]], \"none\": []}\n]";
        let ron = "Theme(\n    name: \"a\",\n    colors: {\n        \"bg\": (1, 2),\n    },\n    sizes: [1, 2, 3],\n    pad: (1, 2),\n)";
        let quiet = |line, text: &str| (line, NoteKind::Quiet, text.to_string(), None);

        assert_eq!(
            (
                notes(SourceFormat::Json, json),
                notes(SourceFormat::Ron, ron)
            ),
            (
                vec![
                    quiet(0, "array \u{b7} 2 objects"),
                    quiet(1, "$[0] \u{b7} 3 keys"),
                    quiet(3, "2 items"),
                    quiet(4, "empty array"),
                    quiet(6, "$[1] \u{b7} 3 keys"),
                ],
                vec![
                    quiet(0, "struct Theme \u{b7} 4 fields"),
                    quiet(2, "map \u{b7} 1"),
                    quiet(3, "tuple (u8, u8) \u{b7} trailing comma: allowed in RON"),
                    quiet(5, "list \u{b7} 3"),
                    quiet(6, "tuple (u8, u8) \u{b7} trailing comma: allowed in RON"),
                ],
            ),
        );
    }

    /// A YAML block notes its size at its key, so what a block of one line below
    /// the key holds has that line for its own note.
    #[test]
    fn a_yaml_block_of_one_line_notes_its_size() {
        let text = "server:\n  tls: {a: 1, b: 2}\nlist:\n- {x: 1, y: 2}\n";
        let quiet = |line, text: &str| (line, NoteKind::Quiet, text.to_string(), None);
        assert_eq!(
            notes(SourceFormat::Yaml, text),
            [
                quiet(0, "object \u{b7} 2 keys \u{b7} 1 key"),
                quiet(1, "2 keys"),
                quiet(2, "1 item"),
                quiet(3, "2 keys"),
            ],
        );
    }

    /// What a flow mapping holds shares the line of its bracket, where its note
    /// stands. The nodes in an alias's copy stand on the lines of their originals.
    #[test]
    fn a_yaml_flow_or_alias_below_its_key_notes_its_size_alone() {
        let text = "base: &base\n  tls: {a: 1, b: 2}\ncopy:\n  *base\nflow:\n  {x: {y: 1}}\n";
        let quiet = |line, text: &str| (line, NoteKind::Quiet, text.to_string(), None);
        assert_eq!(
            notes(SourceFormat::Yaml, text),
            [
                quiet(0, "object \u{b7} 3 keys \u{b7} 1 key"),
                quiet(1, "2 keys"),
                quiet(2, "1 key"),
                quiet(5, "1 key"),
            ],
        );
    }

    /// An entry of a record in the text of a merge key has its note where it stands in
    /// that text. One that comes through an alias has its note at the merge key.
    #[test]
    fn a_yaml_merge_key_notes_each_size_once() {
        let text = concat!(
            "base: &base\n  net: {a: 1}\njob:\n  <<:\n    tls: {b: 1, c: 2}\n",
            "  own: {d: 1}\nall:\n  <<: *base\n",
        );
        let quiet = |line, text: &str| (line, NoteKind::Quiet, text.to_string(), None);
        assert_eq!(
            notes(SourceFormat::Yaml, text),
            [
                quiet(0, "object \u{b7} 3 keys \u{b7} 1 key"),
                quiet(1, "1 key"),
                quiet(2, "2 keys"),
                quiet(3, "1 key"),
                quiet(4, "2 keys"),
                quiet(5, "1 key"),
                quiet(6, "1 key"),
                quiet(7, "1 key"),
            ],
        );
    }

    /// A RON value notes the Rust type its text spells. A named struct notes
    /// its name on its tag's line, and its fields read none of their own.
    /// The commas after `Panel`'s one field and after `Panel` itself, the last
    /// field of each struct, read that RON allows them.
    #[test]
    fn a_ron_value_notes_the_rust_type_it_spells() {
        let ron = r##"(
    pad: (1, 300),
    accent: Some("x"),
    missing: None,
    banner: r#"a "b""#,
    shadow: Tucked,
    drop: Drop(14, 32),
    panel: Panel(
        radius: 2,
    ),
)"##;
        let quiet = |line, text: &str| (line, NoteKind::Quiet, text.to_string(), None);

        assert_eq!(
            notes(SourceFormat::Ron, ron),
            [
                quiet(0, "struct \u{b7} 7 fields"),
                quiet(1, "tuple (u8, u16)"),
                quiet(2, "Option::Some"),
                quiet(3, "Option::None"),
                quiet(4, "raw string: quotes inside, no escapes"),
                quiet(5, "unit variant"),
                quiet(6, "tuple variant"),
                quiet(7, "struct Panel \u{b7} 1 field"),
                quiet(8, "trailing comma: allowed in RON"),
                quiet(9, "trailing comma: allowed in RON"),
            ],
        );
    }

    /// A key that one record of three holds notes that record's line as a
    /// warning behind the tree view's up triangle, in place of its size.
    #[test]
    fn a_key_missing_from_most_records_notes_its_line_as_a_warning() {
        let json = "[\n  {\"id\": 1},\n  {\"id\": 2, \"coupon\": \"x\"},\n  {\"id\": 3}\n]";
        let quiet = |line, text: &str| (line, NoteKind::Quiet, text.to_string(), None);

        assert_eq!(
            notes(SourceFormat::Json, json),
            [
                quiet(0, "array \u{b7} 3 objects"),
                quiet(1, "$[0] \u{b7} 1 key"),
                (
                    2,
                    NoteKind::Warning,
                    "\u{25b2} only in 1 of 3".to_string(),
                    None,
                ),
                quiet(3, "$[2] \u{b7} 1 key"),
            ],
        );
    }

    /// An integer above 2^53 notes as a warning that it shows as typed, and
    /// 2^53 itself notes nothing.
    #[test]
    fn a_number_past_two_to_the_53_notes_that_it_shows_as_typed() {
        let json = "{\n  \"edge\": 9007199254740992,\n  \"big\": 9007199254740993\n}";

        assert_eq!(
            notes(SourceFormat::Json, json),
            [
                (0, NoteKind::Quiet, "object \u{b7} 2 keys".to_string(), None),
                (
                    2,
                    NoteKind::Warning,
                    "\u{25b2} above 2^53: shown as typed, never rounded".to_string(),
                    None,
                ),
            ],
        );
    }

    /// A string's escapes stay as its text spells them, and the string's
    /// line says so in the board's words in each format that writes
    /// escapes. A named struct around the string notes only its name. The
    /// RON string's comma ends the struct, so its line also reads that RON
    /// allows the comma.
    #[test]
    fn a_string_with_two_escapes_names_both() {
        let string = r#""leave at the \"back\" door\nring twice""#;
        let quiet = |line, text: &str| (line, NoteKind::Quiet, text.to_string(), None);
        let escapes = |line| quiet(line, r#"escapes kept as typed: \" and \n"#);

        assert_eq!(
            (
                notes(
                    SourceFormat::Json,
                    &format!("{{\n  \"id\": 1,\n  \"note\": {string}\n}}")
                ),
                notes(
                    SourceFormat::Ron,
                    &format!("Order(\n    id: 1,\n    note: {string},\n)")
                ),
                notes(SourceFormat::Yaml, &format!("id: 1\nnote: {string}\n")),
            ),
            (
                vec![quiet(0, "object \u{b7} 2 keys"), escapes(2)],
                vec![
                    quiet(0, "struct Order \u{b7} 2 fields"),
                    quiet(
                        2,
                        "escapes kept as typed: \\\" and \\n \u{b7} trailing comma: allowed in RON",
                    ),
                ],
                vec![quiet(0, "object \u{b7} 2 keys"), escapes(1)],
            ),
        );
    }

    /// A string with four distinct escapes, one of them twice, names the
    /// first two it holds and says there are more.
    #[test]
    fn a_string_with_four_escapes_names_two_and_more() {
        let json = r#"{
  "path": "C:\\dir\\a\tb\/c\n"
}"#;

        assert_eq!(
            notes(SourceFormat::Json, json),
            [
                (0, NoteKind::Quiet, "object \u{b7} 1 key".to_string(), None),
                (
                    1,
                    NoteKind::Quiet,
                    r#"escapes kept as typed: \\ and \t and more"#.to_string(),
                    None,
                ),
            ],
        );
    }

    /// A string with no escapes reads no note of its own.
    #[test]
    fn a_plain_string_has_no_note() {
        assert_eq!(
            notes(SourceFormat::Json, "{\n  \"note\": \"ring twice\"\n}"),
            [(0, NoteKind::Quiet, "object \u{b7} 1 key".to_string(), None)],
        );
    }

    /// A minified file keeps [`NOTES_PER_LINE`] notes on its one line, its
    /// warnings ahead of the array's size and in text order.
    #[test]
    fn a_line_keeps_its_heaviest_notes_up_to_the_cap() {
        let records: Vec<String> = (0..12).map(|key| format!("{{\"k{key}\": 1}}")).collect();
        let json = format!("[{}]", records.join(", "));
        let warning = "\u{25b2} only in 1 of 12";

        assert_eq!(
            notes(SourceFormat::Json, &json),
            [(
                0,
                NoteKind::Warning,
                [warning; NOTES_PER_LINE].join(" \u{b7} "),
                None,
            )],
        );
    }

    /// Each line takes the depth of the first value on it. A comment among
    /// an object's keys takes the keys' depth, and a closing bracket takes
    /// its own container's.
    #[test]
    fn depths_follow_the_nesting_of_each_line() {
        let jsonc = "{\n  \"a\": {\n    // three\n    \"b\": [\n      1,\n      2\n    ],\n    \"c\": 3\n  }\n}";

        assert_eq!(
            depths(SourceFormat::Jsonc, jsonc),
            (2, vec![0, 1, 2, 2, 3, 3, 2, 2, 1, 0])
        );
    }

    /// A comment above a YAML key takes that key's depth, and one inside the
    /// block before it the depth of the block's entries.
    #[test]
    fn a_yaml_comment_reads_the_depth_of_the_entries_it_stands_among() {
        let yaml =
            "a:\n  b:\n    k: 1\n    # in b\n  # about c\n  c: 2\n# about d\nd: 3\n# in none\n";

        assert_eq!(
            depths(SourceFormat::Yaml, yaml).1,
            [1, 2, 3, 3, 2, 2, 1, 1, 1, 0]
        );
    }

    /// The copy at an alias holds the places of the anchored value, and the lines after
    /// the alias still stand in the mappings around it.
    #[test]
    fn a_comment_after_a_yaml_alias_reads_the_depth_of_its_mapping() {
        let yaml = concat!(
            "base: &base\n  net: {a: 1}\none:\n  two:\n    x: *base\n    # in two\n    y: 2\n",
            "  # in one\n  z:\n    <<: *base\n    # in z\n    k:\n      m: 1\n",
        );

        assert_eq!(
            depths(SourceFormat::Yaml, yaml).1,
            [1, 2, 1, 2, 3, 3, 3, 2, 2, 3, 3, 3, 4, 0]
        );
    }

    /// The lines after a RON string that no quote closes stand inside the
    /// string, so they read no depth.
    #[test]
    fn the_lines_inside_an_unclosed_string_read_no_depth() {
        let ron = "(\n    name: \"open,\n    other: 1,\n)";

        assert_eq!(depths(SourceFormat::Ron, ron), (4, vec![0, 1, 0, 0]));
    }

    /// The guides step by the width the text indents by, a tab by the tab
    /// size, and by two columns in a text that indents nowhere.
    #[test]
    fn the_indent_width_follows_the_text() {
        let indented =
            |unit: &str| format!("{{\n{unit}\"a\": {{\n{unit}{unit}\"b\": 1\n{unit}}}\n}}");
        let texts = [
            indented("  "),
            indented("    "),
            indented("\t"),
            "{\"a\": 1}".to_string(),
        ];
        let nested = vec![0, 1, 2, 1, 0];

        assert_eq!(
            texts.map(|text| depths(SourceFormat::Json, &text)),
            [
                (2, nested.clone()),
                (4, nested.clone()),
                (4, nested),
                (2, vec![0])
            ],
        );
    }

    /// The board file notes each line that holds a problem with the line's
    /// messages in the kind of its heaviest problem, and a line whose
    /// problems have fixes with a chip of the fix chord and their labels. A
    /// line with two problems reads both, and the comment's warning has no
    /// fix. A problem's note takes its line from the line's quiet note.
    #[test]
    fn the_board_file_notes_each_problem_line_with_its_message_and_fix() {
        let quiet = |line, text: &str| (line, NoteKind::Quiet, text.to_string(), None);
        let error = |line, text: &str, fix: &str| {
            let chip = Some(format!("Space T a {fix}"));
            (line, NoteKind::Error, text.to_string(), chip)
        };
        let comment = "comment: not JSON, kept \u{b7} JSONC would allow it";

        assert_eq!(
            notes(SourceFormat::Json, BOARD_JSON),
            [
                quiet(0, "object \u{b7} 7 keys (2 recovered)"),
                error(3, "trailing comma", "remove"),
                quiet(4, "4 keys (2 recovered)"),
                error(5, "missing comma before \"line_numbers\"", "insert ,"),
                error(7, "single quotes", "use \"theme\""),
                error(8, "unquoted key, trailing comma", "quote it \u{b7} remove"),
                (10, NoteKind::Warning, comment.to_string(), None),
                error(
                    11,
                    "number: no _ separators, no leading .",
                    "2000 \u{b7} 0.5"
                ),
                error(12, "unterminated string: closed at end of line", "close \""),
                error(14, "missing } for the object on line 1", "insert }"),
            ],
        );
    }

    /// The grounds of a read take each error's and warning's bytes, one ground
    /// a line. A comment over three lines grounds the text of each and none
    /// on its blank line, a comma missing inside a line grounds the blank
    /// where it belongs, and a comma or a closer missing at a line's end is an
    /// empty ground there.
    #[test]
    fn the_grounds_take_each_problem_s_bytes_a_line_at_a_time() {
        let text = "/* a\n\nb */\n{\"a\": 1 \"b\": [2,],\n  \"c\": 3\n  \"d\": 4\n";
        let (marks, multi) = read_marks(SourceFormat::Json, text);

        assert_eq!(
            marks.grounds_in(&multi.snapshot(), 0..text.len()),
            [
                (0..4, NoteKind::Warning),
                (6..10, NoteKind::Warning),
                (18..19, NoteKind::Error),
                (26..27, NoteKind::Error),
                (38..38, NoteKind::Error),
                (48..48, NoteKind::Error),
            ],
        );
    }

    /// Each changed span notes its start with the bytes the save left there
    /// and grounds the token that holds it. The `2` replaced by a `3` reads
    /// `was 2` over the `3`, and the `X` typed into `ab` reads `added` over
    /// the string's text. A space taken from between two tokens reads
    /// `blanks` on an empty ground where it stood. A long memo collapses its
    /// double space and is cut with an ellipsis.
    #[test]
    fn an_edit_notes_its_saved_bytes_and_grounds_its_token() {
        let saved = r#"{"qty": 2, "sku": "ab", "memo": "first  line of a long memo"}"#;
        let mut buffer = TextBuffer::with_text(BufferId::new(0), saved);
        buffer.mark_clean();
        buffer.edit(33..59, "x");
        buffer.edit(20..20, "X");
        buffer.edit(10..11, "");
        buffer.edit(8..9, "3");
        let text = buffer.rope().to_string();
        let doc = table::read_doc("a", Arc::from(text.as_str()), SourceFormat::Json, None)
            .expect("the text reads");
        let layer = edit_layer(&buffer.changes_since_save(), &doc, &buffer.snapshot, 7);

        let multi = MultiBuffer::singleton(Arc::new(RwLock::new(buffer)));
        let snapshot = multi.snapshot();
        let notes: Vec<(usize, NoteKind, &str)> = layer
            .notes
            .iter()
            .map(|note| {
                (
                    snapshot.resolve_anchor(&note.at),
                    note.kind,
                    note.text.as_str(),
                )
            })
            .collect();
        assert_eq!(
            (
                text.as_str(),
                layer.stamp,
                notes,
                layer.grounds_in(&snapshot, 0..text.len()),
            ),
            (
                r#"{"qty": 3,"sku": "aXb", "memo": "x"}"#,
                7,
                vec![
                    (8, NoteKind::Edit, "edited: was 2"),
                    (10, NoteKind::Edit, "edited: was blanks"),
                    (19, NoteKind::Edit, "edited: added"),
                    (
                        33,
                        NoteKind::Edit,
                        "edited: was first line of a long me\u{2026}"
                    ),
                ],
                vec![
                    (8..9, NoteKind::Edit),
                    (10..10, NoteKind::Edit),
                    (18..21, NoteKind::Edit),
                    (33..34, NoteKind::Edit),
                ],
            ),
        );
    }

    /// The line notes of `text` read as `format`, each as the line it stands
    /// on, its kind, its text, and its chip.
    fn notes(format: SourceFormat, text: &str) -> Vec<(u32, NoteKind, String, Option<String>)> {
        let (marks, multi) = read_marks(format, text);
        marks.notes_in(&multi.snapshot(), 0..u32::MAX)
    }

    /// The indent width the marks of `text` read as `format` step by, and the
    /// depth each line of `text` takes.
    fn depths(format: SourceFormat, text: &str) -> (u32, Vec<u8>) {
        let (marks, multi) = read_marks(format, text);
        let lines = text.split('\n').count() as u32;
        let depths = marks.depths_in(&multi.snapshot(), 0..lines);
        (marks.indent_width, depths)
    }

    /// The marks of `text` read as `format`, with the buffer they anchor in.
    fn read_marks(format: SourceFormat, text: &str) -> (LineMarks, MultiBuffer) {
        let yaml = data_yaml::grammar(&LanguageRegistry::deferred());
        let doc =
            table::read_doc("a", Arc::from(text), format, yaml.as_deref()).expect("the text reads");
        let buffer = TextBuffer::with_text(BufferId::new(0), text);
        let marks = doc_marks(&doc, &buffer.snapshot, 1);
        (marks, MultiBuffer::singleton(Arc::new(RwLock::new(buffer))))
    }
}
