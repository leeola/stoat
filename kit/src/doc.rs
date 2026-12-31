//! A parsed source file, kept as a tree of nodes that read as Kit values.
//!
//! A value read from a file remembers the node it came from. A step can then
//! say where a record came from, as `@path` and `@line` do, and a mutation can
//! check that a record still has exactly one origin before it writes back.
//!
//! One arena serves every raw format. A keyed node is an object, a mapping, a
//! struct, or a row, and a list node is an array, a sequence, a tuple, or the
//! rows of a table.
//!
//! Beside the tree, a document holds the tokens of its text, which an editor
//! colors. A node finds the comments around its entry among them, so an edit
//! that moves the entry can move its comments with it.

use crate::{
    doc::{
        json::Dialect,
        problem::{Level, Problem, ProblemKind},
        token::{Token, TokenKind},
    },
    shape,
    temporal::Temporal,
    value::{Kind, Scalar},
};
use rust_decimal::Decimal;
use std::{
    cell::LazyCell,
    collections::{HashMap, HashSet},
    fmt::{self, Debug, Display, Formatter},
    iter,
    ops::Range,
    sync::Arc,
};

pub mod csv;
pub mod json;
pub mod problem;
pub mod ron;
pub mod token;

/// The flag of a [`Node`] the reader had to guess at, or that holds such a
/// node.
const RECOVERED: u8 = 1;

/// The flag of a number [`Node`] whose text spells it outside JSON, such as
/// `0x1F` for 31.
///
/// A dialect that takes the spelling records no problem, so the flag stands
/// apart from [`RECOVERED`].
const RESPELLED: u8 = 2;

/// The flag of a container [`Node`] whose first byte is its opening bracket,
/// such as the `{` of a JSON object.
const OPENED: u8 = 4;

/// The flag of a container [`Node`] whose last byte is its closing bracket.
///
/// A container whose closer is missing lacks it, though its first byte is
/// its opening bracket.
const CLOSED: u8 = 8;

/// The flag of a [`Node`] whose key the reader respelled, such as a JSON key
/// in single quotes or with none.
const KEY_REPAIRED: u8 = 16;

/// The flag of a [`Node`] that a YAML alias or merge key copied in, whose
/// value only its anchor's text spells.
const ALIASED: u8 = 32;

/// The most nodes one alias copies. An alias of an anchor over more reads as
/// null, so a small text cannot nest aliases into a vast document.
const ALIAS_LIMIT: usize = 10_000;

/// The most nodes the aliases of one document copy in all, so a text of many
/// aliases of one large anchor cannot grow the document without bound.
///
/// A merge key counts each record it reads too. A text of many merge keys over one
/// list of empty records would otherwise take long to read and copy nothing.
const ALIAS_BUDGET: usize = 1_000_000;

/// The id of a document's root, the first node a builder adds.
const ROOT: NodeId = NodeId(0);

/// A parsed file, the text it was read from and the tree of its nodes.
///
/// A [`DocBuilder`] makes one, and a [`NodeRef`] reads it.
///
/// A document can also hold a chunk of a file, some of its records over the whole of
/// its text, as [`json::chunk::chunks`] reads a large one.
#[derive(Clone, Debug)]
pub struct Doc {
    name: Arc<str>,
    text: Arc<str>,
    nodes: Vec<Node>,
    strings: Vec<Arc<str>>,
    records: Vec<NodeId>,
    columns: Vec<DocColumn>,
    /// The offset each line starts at, the first line's 0 first, which the chunks of
    /// one text share.
    lines: Arc<[u32]>,
    /// What the reader found wrong, in the order of their spans.
    problems: Vec<Problem>,
    /// The tokens of the text in text order, none empty and none overlapping
    /// another, so [`Doc::tokens_in`] finds a range's by binary search.
    tokens: Vec<Token>,
    /// Whether the default records are the root's children in order, as the
    /// elements of a root array are, so [`Doc::node_at`] finds the root's
    /// child at an offset by binary search over them.
    records_are_children: bool,
    /// The top of each copy that a YAML alias or merge key made, with the node it
    /// copies, in the order of the tops. [`NodeRef::original`] reads it.
    ///
    /// A merge key over an alias stands among them with the value at the anchor,
    /// which [`NodeRef::merged_value`] reads.
    originals: Vec<(NodeId, NodeId)>,
    /// The count of the whole document's nodes between its root and a chunk's first
    /// record, 0 for a whole document. [`NodeRef::id`] and [`Doc::get`] read it.
    base: u32,
    format: Format,
    revision: u64,
}

/// The place of a node in its [`Doc`].
///
/// Ids order as the nodes open, so a container comes before the values it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(u32);

/// A text a reader cannot read, and where in it the problem starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocError {
    /// The line, from 1.
    pub line: u32,
    /// The character on the line, from 1.
    pub column: u32,
    pub message: String,
}

/// A table's header cell, with the kind the reader inferred for its column.
#[derive(Clone, Debug, PartialEq)]
pub struct DocColumn {
    pub name: Arc<str>,
    pub span: Range<usize>,
    pub kind: Kind,
}

/// The syntax a document's text is written in, which decides how a value
/// written back into the text is spelled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// A table whose cells the byte splits, such as `,` in a CSV file.
    Delimited(u8),
    Json(Dialect),
    /// Rust's object notation, whose structs and enum variants read as
    /// tagged values.
    Ron,
    /// YAML, whose anchors and aliases share one value between places, and
    /// whose `---` starts each of several documents.
    Yaml,
}

impl Format {
    /// The characters that end a line, and with it a comment that runs to the end
    /// of one.
    pub(crate) fn line_breaks(self) -> &'static [char] {
        match self {
            Format::Json(dialect) => dialect.line_breaks(),
            Format::Yaml => &['\n', '\r'],
            Format::Delimited(_) | Format::Ron => &['\n'],
        }
    }
}

/// How the text writes a node, where its format writes one kind of value
/// more than one way, such as a RON record as a map or as a struct's fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// The one way the format writes the node's kind, as every JSON node is.
    Plain,
    /// A record in braces, whose keys are values, as a RON map is.
    Map,
    /// A record in parentheses, whose keys are field names, as a RON struct
    /// is.
    Fields,
    /// A list in parentheses, as a RON tuple is.
    Tuple,
    /// A string with no escapes, between `r"` and `"` or with `#`s around
    /// both quotes.
    RawString,
    /// A string of one character in single quotes, as a RON char is.
    Char,
    /// A string of bytes, such as the RON `b"xy"` or `br"xy"`, read as UTF-8
    /// with U+FFFD for the bytes that spell no character.
    Bytes,
    /// A range of numbers, such as the RON `0..5`, read as the string of its
    /// text.
    Range,
    /// A null written `None`, the RON option that holds nothing.
    OptionNone,
    /// The list of a YAML file's documents, the root of a file of more than
    /// one.
    Documents,
    /// A copy of the value an alias such as `*defaults` refers to, read in
    /// the alias's place.
    Alias,
    /// The entry `<<` of a YAML merge key, which copies the entries of other
    /// records into its mapping.
    ///
    /// One whose value is an alias is a null. Any other is the record that its
    /// text holds, or the list of records.
    Merge,
    /// An entry that a merge key copied in from a record that it reads.
    Merged,
    /// An entry of a mapping with a merge key whose key a merged record
    /// holds too, so this entry's value wins over the merged one.
    Overrides,
}

/// The keys of the entries that a YAML merge key reads, each with the anchor that
/// its value comes through.
///
/// A key has no anchor where the merge key holds the record in its own text.
pub type MergedKeys = HashMap<Arc<str>, Option<Arc<str>>>;

/// Builds a [`Doc`] node by node, in the order a reader meets them in the
/// text.
///
/// Each node joins the container opened last as its next child. A reader
/// opens a list, a record, or a tagged value, adds what it holds, and closes
/// it at the offset where it ends.
pub struct DocBuilder {
    name: Arc<str>,
    text: Arc<str>,
    nodes: Vec<Node>,
    strings: Vec<Arc<str>>,
    interned: HashMap<Arc<str>, u32>,
    records: Vec<NodeId>,
    columns: Vec<DocColumn>,
    /// The containers still open, innermost last, each with the last child
    /// added to it.
    open: Vec<(NodeId, Option<NodeId>)>,
    /// The last node added while no container was open.
    top: Option<NodeId>,
    /// The offset each line starts at, which [`Self::line`] reads while the
    /// document is still being built.
    lines: Arc<[u32]>,
    problems: Vec<Problem>,
    tokens: Vec<Token>,
    format: Format,
    /// The bytes of the key of the node added next, which
    /// [`Self::key_span`] records.
    pending_key: Option<Range<usize>>,
    /// What each interned anchor name was last set on, which an alias of the
    /// name reads.
    anchors: HashMap<u32, Anchored>,
    /// The count of the nodes aliases have copied, which [`ALIAS_BUDGET`]
    /// bounds.
    copied: usize,
    /// The top of each copy with the node it copies, as the [`Doc`] holds them.
    originals: Vec<(NodeId, NodeId)>,
    /// The [`Doc`]'s own `base`.
    base: u32,
    /// The position of the root's first child, a chunk's first record.
    first_position: u32,
    /// Whether the document is a chunk, which records no tokens.
    chunked: bool,
}

/// What a YAML anchor stands on.
#[derive(Clone, Copy)]
enum Anchored {
    Node(NodeId),
    /// A key, by the kind of the node that would hold it as a value, since no node
    /// holds a key.
    Key(NodeKind),
}

/// Where a chunk of a text starts in the document of the whole text.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ChunkStart {
    /// The count of the nodes that the records before the chunk hold.
    pub(crate) nodes: u32,
    /// The index of the chunk's first record.
    pub(crate) records: u32,
}

/// A node of a [`Doc`], held with the document so it reads on its own.
///
/// A clone costs a reference count.
#[derive(Clone)]
pub struct NodeRef {
    doc: Arc<Doc>,
    id: NodeId,
}

/// One node of the arena.
///
/// Siblings link from their parent's `first_child` through `next_sibling`,
/// so a node has one size whatever it holds.
///
/// A merged entry that [`DocBuilder::settle_merges`] takes out of its record stays
/// in the arena under that record. No sibling links to it, and it links to none.
#[derive(Clone, Debug)]
struct Node {
    kind: NodeKind,
    start: u32,
    end: u32,
    /// The bytes of the key the text spells the node under, quotes included,
    /// empty for a node with none.
    key_start: u32,
    key_end: u32,
    /// The bytes of the separator after the node's value, such as the comma
    /// after an entry, empty for a node with none.
    sep_start: u32,
    sep_end: u32,
    parent: Option<NodeId>,
    key: Option<u32>,
    position: u32,
    first_child: Option<NodeId>,
    next_sibling: Option<NodeId>,
    /// The count of the node's children, without the `<<` of a YAML merge key.
    child_count: u32,
    /// [`RECOVERED`], [`RESPELLED`], [`OPENED`], [`CLOSED`],
    /// [`KEY_REPAIRED`], and [`ALIASED`], each set or not.
    flags: u8,
    form: Form,
    /// The interned name of the YAML anchor the node is under, or of the
    /// anchor its value comes through for a form [`NodeRef::alias`] reads.
    mark: Option<u32>,
}

/// What a [`Node`] holds.
#[derive(Clone, Copy, Debug)]
enum NodeKind {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Decimal(Decimal),
    /// A string. `None` reads it from the text at the node's span, and an id
    /// reads it from the interned strings, for a string the text spells
    /// otherwise, such as in quotes or with escapes.
    Str(Option<u32>),
    Temporal(Temporal),
    List,
    Record,
    /// A tagged value and its interned tag. Its one child, when it has one, is
    /// its payload.
    Tagged(u32),
}

impl Doc {
    /// The name of the file the document was read from.
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn format(&self) -> Format {
        self.format
    }

    /// The revision of the text the document was read from, such as the
    /// version of the buffer that held it, which is 0 until
    /// [`Doc::at_revision`] sets another.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The document, marked as read from the text at `revision`.
    ///
    /// A write set computed over the document records its revision, so an
    /// apply can tell that the text has moved on since. The document is copied
    /// whole only when another holder shares it at another revision.
    pub fn at_revision(self: Arc<Self>, revision: u64) -> Arc<Doc> {
        if self.revision == revision {
            return self;
        }
        let mut doc = Arc::unwrap_or_clone(self);
        doc.revision = revision;
        Arc::new(doc)
    }

    /// A table's header cells, empty for a format that has no header.
    pub fn columns(&self) -> &[DocColumn] {
        &self.columns
    }

    /// The count of the default records, the records a query reads before any
    /// `at`.
    pub fn record_count(&self) -> usize {
        self.records.len()
    }

    /// The count of the nodes the document holds, its root included.
    pub(crate) fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// The node the whole text read as.
    pub fn root(self: &Arc<Self>) -> NodeRef {
        self.node(ROOT)
    }

    /// The default records, the records a query reads before any `at`, in the
    /// order the reader marked them.
    pub fn records(self: &Arc<Self>) -> impl Iterator<Item = NodeRef> {
        self.records.iter().map(|&id| self.node(id))
    }

    /// The default record at `index` of [`Doc::records`].
    pub fn record(self: &Arc<Self>, index: usize) -> Option<NodeRef> {
        self.records.get(index).map(|&id| self.node(id))
    }

    /// The default record and the field that hold byte `offset` of the text,
    /// as an index into [`Doc::records`] and one into the record's
    /// [`NodeRef::entries`], or `None` for a document with no record.
    ///
    /// A byte between two fields, or past a record's last field, belongs to
    /// the field before it. A byte before the first record, as in a table's
    /// header, belongs to the first record, under the column whose header cell
    /// starts at or before it.
    pub fn cell_at(self: &Arc<Self>, offset: usize) -> Option<(usize, usize)> {
        let first = *self.records.first()?;
        if offset < self.nodes[index(first)].start as usize {
            // A column a long row adds past the header has no header cell, and
            // its span is the empty one at the start of the text.
            let column = self
                .columns
                .iter()
                .enumerate()
                .rposition(|(at, column)| {
                    (at == 0 || column.span.start > 0) && column.span.start <= offset
                })
                .unwrap_or(0);
            return Some((0, column));
        }

        // A reader marks records as it meets them, so they lie in text order.
        let record = self
            .records
            .partition_point(|&id| self.nodes[index(id)].start as usize <= offset)
            .saturating_sub(1);
        let field = self
            .record(record)?
            .entries()
            .iter()
            .rposition(|(_, node)| node.span().start <= offset)
            .unwrap_or(0);
        Some((record, field))
    }

    /// The deepest node whose entry holds byte `offset` of the text, or the
    /// root where no entry does.
    ///
    /// An offset on a key, a colon, or the separator after a value reads the
    /// entry's node, and one in the blank space between entries reads their
    /// container. At the end of the text an entry that ends there holds the
    /// offset too, so a cursor after a file's last byte reads the value it
    /// follows.
    ///
    /// A binary search over the default records finds the root's child when
    /// the records are the root's children, as a root array's elements are.
    /// Every other container walks its children up to the offset.
    pub fn node_at(self: &Arc<Self>, offset: usize) -> NodeRef {
        let mut id = ROOT;
        while let Some(child) = self.child_at(id, offset) {
            id = child;
        }
        self.node(id)
    }

    /// The path of the node [`Doc::node_at`] answers for byte `offset`, such
    /// as `$[1].status`, which a status row draws for the cursor.
    pub fn path_at(self: &Arc<Self>, offset: usize) -> String {
        self.node_at(offset).path()
    }

    /// What the reader found wrong in the text, in the order of their spans.
    pub fn problems(&self) -> &[Problem] {
        &self.problems
    }

    /// The count of the problems that are errors, zero for a text that
    /// follows its format's grammar.
    pub fn error_count(&self) -> usize {
        self.problems
            .iter()
            .filter(|problem| problem.level == Level::Error)
            .count()
    }

    /// The first problem where the reader had to guess what the text means,
    /// as [`Problem::guessed`] decides.
    ///
    /// A document with none reads as its safe fixes would repair it.
    pub fn guessed(&self) -> Option<&Problem> {
        self.problems.iter().find(|problem| problem.guessed())
    }

    /// The tokens that touch `range` of the text, each that ends past its
    /// start and starts before its end, in text order.
    ///
    /// An empty range inside a token answers that token, and one between two
    /// tokens answers none. A document whose reader records no tokens, as a
    /// table's does, answers none. The answer costs two binary searches, so a
    /// caller can ask for each line it draws.
    pub fn tokens_in(&self, range: Range<usize>) -> &[Token] {
        let first = self
            .tokens
            .partition_point(|token| token.end as usize <= range.start);
        let last = self
            .tokens
            .partition_point(|token| (token.start as usize) < range.end);
        &self.tokens[first..last.max(first)]
    }

    /// The comments from byte `at` on that stand before any other token.
    fn comments_from(&self, at: usize) -> impl Iterator<Item = Range<usize>> {
        let after = self
            .tokens
            .partition_point(|token| (token.start as usize) < at);
        self.tokens[after..]
            .iter()
            .take_while(|token| token.kind == TokenKind::Comment)
            .map(Token::span)
    }

    /// The end of the comments that start after byte `at` on its line, one after
    /// another, or `at` where none does.
    fn line_comments_end(&self, at: usize) -> usize {
        let breaks = self.format.line_breaks();
        self.comments_from(at)
            .take_while(|comment| !self.text[at..comment.start].contains(breaks))
            .last()
            .map_or(at, |comment| comment.end)
    }

    /// The text before byte `at` on its line, without a byte order mark, which can
    /// open the first line and takes no column.
    pub(crate) fn line_before(&self, at: usize) -> &str {
        let before = &self.text[..at];
        let line = before
            .rsplit(self.format.line_breaks())
            .next()
            .unwrap_or(before);
        line.trim_start_matches('\u{feff}')
    }

    /// The text from byte `at` to the end of its line, without the line break.
    pub(crate) fn line_after(&self, at: usize) -> &str {
        let after = &self.text[at..];
        after
            .split(self.format.line_breaks())
            .next()
            .unwrap_or(after)
    }

    /// The column of byte `at` on its line, from 0, counted in the characters of
    /// [`Self::line_before`].
    pub(crate) fn column_at(&self, at: usize) -> usize {
        self.line_before(at).chars().count()
    }

    /// The line and the column of byte `at` of the text, each from 1, the
    /// column counted in characters.
    ///
    /// An offset inside a character counts from the character's start, and
    /// an offset past the end counts from the end.
    pub fn position(&self, at: usize) -> (u32, u32) {
        let at = self.text.floor_char_boundary(at);
        let line = line_of(&self.lines, at);
        let start = self.lines[line as usize - 1] as usize;
        (line, offset(self.text[start..at].chars().count() + 1))
    }

    /// The count of the text's lines.
    ///
    /// A line break at the very end of the text ends its last line and opens
    /// none, so a file saved with a final line break counts the lines an
    /// editor shows. An empty text has one empty line.
    pub fn line_count(&self) -> u32 {
        offset(self.lines.len() - usize::from(self.text.ends_with('\n')))
    }

    /// The bytes of line `line` of the text, from 1, without its line break.
    ///
    /// A `\r\n` break leaves out its `\r` too. Line 0 and a line past
    /// [`Doc::line_count`] answer `None`.
    pub fn line_span(&self, line: u32) -> Option<Range<usize>> {
        if line == 0 || line > self.line_count() {
            return None;
        }
        let index = line as usize - 1;
        let start = self.lines[index] as usize;
        let end = self
            .lines
            .get(index + 1)
            .map_or(self.text.len(), |&next| next as usize - 1);
        let end = end - usize::from(self.text.as_bytes()[start..end].last() == Some(&b'\r'));
        Some(start..end)
    }

    /// The node at `id` in this document, or `None` for an id past its nodes.
    ///
    /// An id holds only a place in its document, so an id from another
    /// document answers whatever node holds that place here. A chunk takes the
    /// ids of the whole document, and answers only those of the nodes it holds.
    pub fn get(self: &Arc<Self>, id: NodeId) -> Option<NodeRef> {
        let id = match id {
            ROOT => ROOT,
            NodeId(at) => NodeId(at.checked_sub(self.base).filter(|&at| at > 0)?),
        };
        (index(id) < self.nodes.len()).then(|| self.node(id))
    }

    /// Each merge key that stands in the text of a YAML file, in text order.
    pub(crate) fn merge_keys(self: &Arc<Self>) -> impl Iterator<Item = NodeRef> {
        self.nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| node.form == Form::Merge && node.flags & ALIASED == 0)
            .map(|(at, _)| self.node(NodeId(offset(at))))
    }

    fn node(self: &Arc<Self>, id: NodeId) -> NodeRef {
        NodeRef {
            doc: Arc::clone(self),
            id,
        }
    }

    /// The child of `parent` whose entry holds byte `offset`, as
    /// [`Doc::node_at`] reads it.
    fn child_at(&self, parent: NodeId, offset: usize) -> Option<NodeId> {
        let start = |id: NodeId| self.nodes[index(id)].entry_span().start;
        let child = if parent == ROOT && self.records_are_children {
            let after = self.records.partition_point(|&id| start(id) <= offset);
            self.records[..after].last().copied()
        } else {
            iter::successors(self.nodes[index(parent)].first_child, |&id| {
                self.nodes[index(id)].next_sibling
            })
            .take_while(|&id| start(id) <= offset)
            .last()
        };
        child.filter(|&id| self.holds(id, offset))
    }

    /// Whether the entry of `id` holds byte `offset`, the entry's end counting
    /// as inside only at the end of the text.
    fn holds(&self, id: NodeId, offset: usize) -> bool {
        let entry = self.nodes[index(id)].entry_span();
        entry.contains(&offset) || (offset == entry.end && offset == self.text.len())
    }
}

impl DocBuilder {
    /// A builder for the document of `text`, read from the file `name`.
    pub fn new(name: &str, text: Arc<str>) -> DocBuilder {
        let lines = line_starts(&text);
        DocBuilder {
            chunked: false,
            ..DocBuilder::chunk(name, text, lines, ChunkStart::default())
        }
    }

    /// A builder for a chunk of `text`, a document of some of its records.
    ///
    /// The first child of the root is the record at `start`, and `lines` are the
    /// [`line_starts`] of the text, which its chunks share. Each node answers the id,
    /// the position, and the path that it has in the whole document, as long as the
    /// reader adds the nodes that it adds for the whole text, in the same order.
    ///
    /// The root of the document it builds holds only the chunk's records, so a reader of
    /// the file's root needs the whole document. A chunk records no tokens, so its nodes
    /// find no comments and no colons.
    pub(crate) fn chunk(
        name: &str,
        text: Arc<str>,
        lines: Arc<[u32]>,
        start: ChunkStart,
    ) -> DocBuilder {
        DocBuilder {
            name: Arc::from(name),
            text,
            nodes: Vec::new(),
            strings: Vec::new(),
            interned: HashMap::new(),
            records: Vec::new(),
            columns: Vec::new(),
            open: Vec::new(),
            top: None,
            lines,
            problems: Vec::new(),
            tokens: Vec::new(),
            format: Format::Json(Dialect::Json),
            pending_key: None,
            anchors: HashMap::new(),
            copied: 0,
            originals: Vec::new(),
            base: start.nodes,
            first_position: start.records,
            chunked: true,
        }
    }

    /// Adds a value that holds no other value, spelled at `span` of the text,
    /// under `key` when its container is keyed.
    ///
    /// A string that differs from its span's text, as a string in quotes
    /// does, is stored once however often it repeats.
    pub fn scalar(&mut self, key: Option<&str>, span: Range<usize>, value: Scalar<'_>) -> NodeId {
        let kind = match value {
            Scalar::Str(value) if self.text.get(span.clone()) == Some(value) => NodeKind::Str(None),
            value => self.scalar_kind(value),
        };
        self.push(kind, key, span)
    }

    /// Opens a list at offset `start`, the parent of each node added until
    /// [`Self::close`].
    pub fn open_list(&mut self, key: Option<&str>, start: usize) -> NodeId {
        self.open(NodeKind::List, key, start)
    }

    /// Opens a record at offset `start`, the parent of each node added until
    /// [`Self::close`].
    pub fn open_record(&mut self, key: Option<&str>, start: usize) -> NodeId {
        self.open(NodeKind::Record, key, start)
    }

    /// Opens a value tagged `tag` at offset `start`.
    ///
    /// Its one child is its payload, a list for a tuple variant, a record for
    /// a struct, or a scalar. A unit variant has none.
    pub fn open_tagged(&mut self, key: Option<&str>, start: usize, tag: &str) -> NodeId {
        let tag = self.intern(tag);
        self.open(NodeKind::Tagged(tag), key, start)
    }

    /// Marks `id`, a container just opened, as one whose first byte is its
    /// opening bracket.
    pub fn bracketed(&mut self, id: NodeId) {
        self.nodes[index(id)].flags |= OPENED;
    }

    /// Closes the container opened last, at offset `end` of the text.
    ///
    /// A container marked recovered marks the container that holds it too, so
    /// every container around a guess reads recovered.
    pub fn close(&mut self, end: usize) {
        let Some((id, _)) = self.open.pop() else {
            return;
        };
        let node = &mut self.nodes[index(id)];
        node.end = offset(end);
        if node.flags & RECOVERED != 0 {
            self.mark_open_recovered();
        }
    }

    /// Closes the container opened last at `bracket`, its closing bracket,
    /// which ends the container's span.
    pub fn close_at(&mut self, bracket: Range<usize>) {
        if let Some(&(id, _)) = self.open.last() {
            self.nodes[index(id)].flags |= CLOSED;
        }
        self.close(bracket.end);
    }

    /// Records `span` as the bytes of the key of the node added next, quotes
    /// included.
    pub fn key_span(&mut self, span: Range<usize>) {
        self.pending_key = Some(span);
    }

    /// Records `span` as the separator after the value of `id`, such as the
    /// comma after an entry.
    pub fn separator(&mut self, id: NodeId, span: Range<usize>) {
        let node = &mut self.nodes[index(id)];
        node.sep_start = offset(span.start);
        node.sep_end = offset(span.end);
    }

    /// Marks `id` as a default record, one a query reads before any `at`.
    pub fn mark_record(&mut self, id: NodeId) {
        self.records.push(id);
    }

    /// Records `problem`, something the reader found wrong in the text.
    pub fn problem(&mut self, problem: Problem) {
        self.problems.push(problem);
    }

    /// Records the bytes of `span` as a token of `kind`.
    ///
    /// A reader records tokens in text order. A token that is empty, or that
    /// starts before the last one ends, is dropped, so the tokens never
    /// overlap. The builder of a chunk drops every token.
    pub fn token(&mut self, kind: TokenKind, span: Range<usize>) {
        if self.chunked {
            return;
        }

        let last_end = self.tokens.last().map_or(0, |token| token.end as usize);
        if span.is_empty() || span.start < last_end {
            return;
        }
        self.tokens.push(Token {
            kind,
            start: offset(span.start),
            end: offset(span.end),
        });
    }

    /// Marks `id`, a node the reader had to guess at, as recovered, and the
    /// container open around it.
    pub fn mark_recovered(&mut self, id: NodeId) {
        self.nodes[index(id)].flags |= RECOVERED;
        self.mark_open_recovered();
    }

    /// Marks the container opened last as recovered, one that holds an error
    /// in its own text, such as a missing comma between its entries.
    pub fn mark_open_recovered(&mut self) {
        if let Some(&(id, _)) = self.open.last() {
            self.nodes[index(id)].flags |= RECOVERED;
        }
    }

    /// Marks `id`, a number whose text spells it outside JSON, as respelled.
    pub fn mark_respelled(&mut self, id: NodeId) {
        self.nodes[index(id)].flags |= RESPELLED;
    }

    /// Marks `id` as a node whose key the reader respelled, such as a JSON
    /// key in single quotes, which [`NodeRef::repaired_keys`] counts.
    pub fn mark_key_repaired(&mut self, id: NodeId) {
        self.nodes[index(id)].flags |= KEY_REPAIRED;
    }

    /// Sets how the text writes `id`, which is [`Form::Plain`] until a
    /// reader sets another.
    pub fn set_form(&mut self, id: NodeId, form: Form) {
        self.nodes[index(id)].form = form;
    }

    /// Sets `name` as the YAML anchor of `id`, the node an alias of `name`
    /// copies until a later anchor takes the name.
    ///
    /// A reader sets a container's anchor as it opens the container, so an
    /// alias inside the container reads the anchor as still open.
    pub fn anchor(&mut self, id: NodeId, name: &str) {
        let name = self.intern(name);
        self.nodes[index(id)].mark = Some(name);
        self.anchors.insert(name, Anchored::Node(id));
    }

    /// Sets `name` as the YAML anchor of a key that reads as `value`, which an
    /// alias of `name` reads until a later anchor takes the name.
    pub fn anchor_key(&mut self, name: &str, value: Scalar<'_>) {
        let kind = self.scalar_kind(value);
        let name = self.intern(name);
        self.anchors.insert(name, Anchored::Key(kind));
    }

    /// Ends the YAML anchors set so far, as each document of a stream starts with
    /// none.
    pub fn end_anchors(&mut self) {
        self.anchors.clear();
    }

    /// Adds under `key` a copy of the value the anchor `name` holds, for the
    /// alias spelled at `span`, such as `*defaults`.
    ///
    /// Each node of the copy reads as [`NodeRef::aliased`] and keeps the span
    /// its original was read at, but the copy's top takes `span`. The top has
    /// the form [`Form::Alias`] and reads `name` as its
    /// [`NodeRef::alias`]. An anchor that is unknown, still open, or over
    /// 10,000 nodes adds a null of that form and mark in place of the copy,
    /// as does an alias past the million nodes a document's aliases copy.
    ///
    /// The copy of a key is a scalar without a [`NodeRef::original`], since no node
    /// holds the key.
    pub fn alias(&mut self, key: Option<&str>, span: Range<usize>, name: &str) -> NodeId {
        let id = if let Some(kind) = self.anchored_key(name) {
            let id = self.push(kind, key, span);
            self.nodes[index(id)].flags |= ALIASED;
            id
        } else if let Some((source, run)) = self.anchored(name) {
            self.copy(source, run, key, span)
        } else {
            self.push(NodeKind::Null, key, span)
        };

        let name = self.intern(name);
        self.through(id, Form::Alias, Some(name));
        id
    }

    /// Records a [`ProblemKind::MissingAnchor`] warning at each alias whose name no
    /// anchor above it in its document has.
    ///
    /// The tokens tell, so a YAML reader calls this after the last one is recorded.
    pub fn check_aliases(&mut self) {
        let missing = token::aliases(&self.text, &self.tokens)
            .filter(|alias| alias.anchor.is_none())
            .map(|alias| Problem {
                kind: ProblemKind::MissingAnchor,
                // An error with no fix is a guess, for which a caller refuses the whole
                // document. Here it reads but for the one value.
                level: Level::Warning,
                message: format!("no anchor `{}` above", alias.name),
                span: alias.span,
                fix: None,
            });
        self.problems.extend(missing);
    }

    /// Adds the entry `<<` of a YAML merge key, for the alias spelled at
    /// `span`, and then a copy of each entry it merges in, and answers the `<<`
    /// entry and the keys that it reads.
    ///
    /// The anchor `name` holds a record or a list of records. The first record
    /// that holds a key gives the entry of it, and a key in `skip` gets none. A
    /// reader passes as `skip` the keys of the mapping's own entries, and marks
    /// each of them that the answer holds with [`Self::overrides`].
    ///
    /// The `<<` entry is a null of the form [`Form::Merge`] that takes the
    /// pending key's span. Each copied entry has the form [`Form::Merged`]
    /// and the empty span at the end of `span`, so a record's entries stay
    /// in the order of the text. Each reads `name` as its
    /// [`NodeRef::alias`], and each node a copy holds reads as
    /// [`NodeRef::aliased`].
    ///
    /// A record can merge others itself. Its own merge key is then neither
    /// copied nor answered, since the entries it brought in stand beside it.
    ///
    /// An anchor that [`Self::alias`] would read as null, or that holds anything
    /// else, merges no entry and answers no key.
    ///
    /// See also:
    /// - [`Self::merge_value`] for a merge key whose own text holds the records.
    /// - [`Self::settle_merges`] for a mapping with several merge keys.
    pub fn merge(
        &mut self,
        span: Range<usize>,
        name: &str,
        skip: &HashSet<&str>,
    ) -> (NodeId, MergedKeys) {
        let merge = self.push(NodeKind::Null, Some("<<"), span);
        let read = self
            .anchored(name)
            .and_then(|(source, _)| Some((source, self.records_of(source)?)));
        let name = self.intern(name);
        self.through(merge, Form::Merge, Some(name));
        self.uncount(merge);

        let Some((source, records)) = read else {
            return (merge, MergedKeys::new());
        };
        self.originals.push((merge, source));
        (merge, self.merge_records(merge, records, Some(name), skip))
    }

    /// Makes `id`, an entry `<<` whose value is a record or a list of records, a
    /// merge key, and answers the keys that it reads.
    ///
    /// The entry is the last one added, and its value is closed. It keeps what it
    /// holds and takes the form [`Form::Merge`]. The entries it merges in go after
    /// it as [`Self::merge`] adds them. One from an element that is an alias reads
    /// the name of that as its [`NodeRef::alias`], and any other reads none.
    ///
    /// Any other value answers `None` and stays a field of the name `<<`, and so
    /// does a value that [`Self::alias`] would not copy because of its size.
    pub fn merge_value(&mut self, id: NodeId, skip: &HashSet<&str>) -> Option<MergedKeys> {
        self.copyable(id)?;
        let records = self.records_of(id)?;
        self.set_form(id, Form::Merge);
        self.uncount(id);
        Some(self.merge_records(id, records, None, skip))
    }

    /// Marks `id`, an entry of a mapping with a merge key, as an entry whose value
    /// wins over one that the merge key reads.
    ///
    /// The value of that one comes through the anchor `name`, as [`MergedKeys`]
    /// holds it. Of several merge keys that read the key, the last one counts.
    pub fn overrides(&mut self, id: NodeId, name: Option<&str>) {
        let name = name.map(|name| self.intern(name));
        self.through(id, Form::Overrides, name);
    }

    /// Takes out of the record opened last each merged entry that another entry of it
    /// replaces.
    ///
    /// An entry of a later merge key replaces that of an earlier one, and an entry of
    /// the mapping's own replaces both. A reader calls this after the last entry of a
    /// mapping with several merge keys, since the anchor that a later one reads can
    /// stand between the two.
    pub fn settle_merges(&mut self) {
        let Some(&(record, _)) = self.open.last() else {
            return;
        };
        let entries: Vec<NodeId> = self.children(record).collect();
        let read = |id: NodeId| (self.nodes[index(id)].form, self.nodes[index(id)].key);

        let mut taken: HashSet<Option<u32>> = entries
            .iter()
            .map(|&id| read(id))
            .filter(|(form, _)| !matches!(form, Form::Merge | Form::Merged))
            .map(|(_, key)| key)
            .collect();

        // A record can hold a key twice, so the keys of a merge key are taken only once
        // all of its entries are seen.
        let mut brought = Vec::new();
        let mut kept = Vec::with_capacity(entries.len());
        for &id in entries.iter().rev() {
            let (form, key) = read(id);
            match form {
                Form::Merged if taken.contains(&key) => continue,
                Form::Merged => brought.push(key),
                Form::Merge => taken.extend(brought.drain(..)),
                _ => {},
            }
            kept.push(id);
        }
        kept.reverse();

        self.nodes[index(record)].child_count -= offset(entries.len() - kept.len());
        for id in entries {
            self.nodes[index(id)].next_sibling = None;
        }
        for (position, &id) in kept.iter().enumerate() {
            let node = &mut self.nodes[index(id)];
            node.position = offset(position);
            node.next_sibling = kept.get(position + 1).copied();
        }
    }

    pub fn set_columns(&mut self, columns: Vec<DocColumn>) {
        self.columns = columns;
    }

    /// Sets the syntax of the document's text, which is JSON until a reader
    /// sets another.
    pub fn set_format(&mut self, format: Format) {
        self.format = format;
    }

    /// The finished document.
    ///
    /// A builder that added nothing finishes with a null root, so
    /// [`Doc::root`] always answers. A container still open ends where it
    /// starts. The problems sort by their spans, and problems with the same
    /// span keep the order they were recorded in.
    pub fn finish(mut self) -> Arc<Doc> {
        if self.nodes.is_empty() {
            self.push(NodeKind::Null, None, 0..0);
        }
        self.problems
            .sort_by_key(|problem| (problem.span.start, problem.span.end));
        let records_are_children = self.records.iter().copied().eq(self.children(ROOT));

        Arc::new(Doc {
            name: self.name,
            text: self.text,
            nodes: self.nodes,
            strings: self.strings,
            records: self.records,
            columns: self.columns,
            lines: self.lines,
            problems: self.problems,
            tokens: self.tokens,
            records_are_children,
            originals: self.originals,
            base: self.base,
            format: self.format,
            revision: 0,
        })
    }

    /// The line of byte `at` of the text, from 1, as a node that starts there
    /// reads it.
    pub(crate) fn line(&self, at: usize) -> u32 {
        line_of(&self.lines, at)
    }

    fn open(&mut self, kind: NodeKind, key: Option<&str>, start: usize) -> NodeId {
        let id = self.push(kind, key, start..start);
        self.open.push((id, None));
        id
    }

    /// Adds a node as the next child of the container opened last, or as the
    /// next top-level node when none is open.
    fn push(&mut self, kind: NodeKind, key: Option<&str>, span: Range<usize>) -> NodeId {
        let id = NodeId(offset(self.nodes.len()));
        let key = key.map(|key| self.intern(key));
        let (parent, previous) = match self.open.last_mut() {
            Some((parent, last)) => (Some(*parent), last.replace(id)),
            None => (None, self.top.replace(id)),
        };

        let position = match previous {
            Some(previous) => self.nodes[index(previous)].position + 1,
            None if parent == Some(ROOT) => self.first_position,
            None => 0,
        };
        match (previous, parent) {
            (Some(previous), _) => self.nodes[index(previous)].next_sibling = Some(id),
            (None, Some(parent)) => self.nodes[index(parent)].first_child = Some(id),
            (None, None) => {},
        }
        if let Some(parent) = parent {
            self.nodes[index(parent)].child_count += 1;
        }

        let key_span = self.pending_key.take().unwrap_or_default();
        self.nodes.push(Node {
            kind,
            start: offset(span.start),
            end: offset(span.end),
            key_start: offset(key_span.start),
            key_end: offset(key_span.end),
            sep_start: 0,
            sep_end: 0,
            parent,
            key,
            position,
            first_child: None,
            next_sibling: None,
            child_count: 0,
            flags: 0,
            form: Form::Plain,
            mark: None,
        });
        id
    }

    fn intern(&mut self, text: &str) -> u32 {
        if let Some(&id) = self.interned.get(text) {
            return id;
        }
        let id = offset(self.strings.len());
        let text: Arc<str> = Arc::from(text);
        self.strings.push(Arc::clone(&text));
        self.interned.insert(text, id);
        id
    }

    /// Sets `id`'s form to `form` and its mark to the interned name of the anchor
    /// its value comes through.
    fn through(&mut self, id: NodeId, form: Form, name: Option<u32>) {
        let node = &mut self.nodes[index(id)];
        node.form = form;
        node.mark = name;
    }

    /// Takes `merge`, the `<<` of a merge key, out of the count of its record's fields.
    fn uncount(&mut self, merge: NodeId) {
        if let Some(record) = self.nodes[index(merge)].parent {
            self.nodes[index(record)].child_count -= 1;
        }
    }

    fn children(&self, id: NodeId) -> impl Iterator<Item = NodeId> {
        iter::successors(self.nodes[index(id)].first_child, |&id| {
            self.nodes[index(id)].next_sibling
        })
    }

    /// The records that a merge key over `source` reads, or `None` where `source` is
    /// neither a record nor a list of records.
    fn records_of(&self, source: NodeId) -> Option<Vec<NodeId>> {
        let records = match self.nodes[index(source)].kind {
            NodeKind::List => self.children(source).collect(),
            _ => vec![source],
        };
        let is_record = |&id: &NodeId| matches!(self.nodes[index(id)].kind, NodeKind::Record);
        records.iter().all(is_record).then_some(records)
    }

    /// Adds a copy of each entry that the merge key `merge` takes from `records`, and
    /// answers the keys of all of them.
    ///
    /// The value of each entry comes through the anchor `name`, or else through
    /// that of the record's own alias.
    fn merge_records(
        &mut self,
        merge: NodeId,
        records: Vec<NodeId>,
        name: Option<u32>,
        skip: &HashSet<&str>,
    ) -> MergedKeys {
        self.copied += records.len();
        let end = self.nodes[index(merge)].end as usize;
        let mut taken: HashSet<u32> = HashSet::new();
        let mut keys = MergedKeys::new();
        for record in records {
            let element = &self.nodes[index(record)];
            let name = name.or(element.mark.filter(|_| element.form == Form::Alias));
            let entries: Vec<NodeId> = self
                .children(record)
                .filter(|&id| self.nodes[index(id)].form != Form::Merge)
                .collect();

            let mut read = Vec::with_capacity(entries.len());
            for entry in entries {
                let Some(key) = self.nodes[index(entry)].key else {
                    continue;
                };
                read.push(key);
                let text = Arc::clone(&self.strings[key as usize]);
                if taken.contains(&key) || skip.contains(&*text) {
                    continue;
                }
                if let Some(run) = self.subtree(entry) {
                    let copy = self.copy(entry, run, Some(&text), end..end);
                    self.through(copy, Form::Merged, name);
                }
            }

            // A record can hold a key twice, and both of its entries go in.
            taken.extend(&read);
            for key in read {
                keys.entry(Arc::clone(&self.strings[key as usize]))
                    .or_insert_with(|| name.map(|name| Arc::clone(&self.strings[name as usize])));
            }
        }
        keys
    }

    /// The kind of a node that holds `value`, with a string interned.
    fn scalar_kind(&mut self, value: Scalar<'_>) -> NodeKind {
        match value {
            Scalar::Null => NodeKind::Null,
            Scalar::Bool(value) => NodeKind::Bool(value),
            Scalar::Int(value) => NodeKind::Int(value),
            Scalar::Float(value) => NodeKind::Float(value),
            Scalar::Decimal(value) => NodeKind::Decimal(value),
            Scalar::Str(value) => NodeKind::Str(Some(self.intern(value))),
            Scalar::Temporal(value) => NodeKind::Temporal(value),
        }
    }

    /// The kind of the key the anchor `name` was last set on, or `None` for an
    /// unknown anchor and for one on a node.
    fn anchored_key(&self, name: &str) -> Option<NodeKind> {
        match *self.anchors.get(self.interned.get(name)?)? {
            Anchored::Key(kind) => Some(kind),
            Anchored::Node(_) => None,
        }
    }

    /// The node the anchor `name` was last set on and the arena run of its
    /// subtree, when an alias can copy it.
    ///
    /// An unknown anchor, one on a key, a node still open, a subtree past
    /// [`ALIAS_LIMIT`] nodes, and one past what [`ALIAS_BUDGET`] leaves answer
    /// `None`.
    fn anchored(&self, name: &str) -> Option<(NodeId, Range<usize>)> {
        let &Anchored::Node(id) = self.anchors.get(self.interned.get(name)?)? else {
            return None;
        };
        if self.open.iter().any(|&(open, _)| open == id) {
            return None;
        }
        self.copyable(id).map(|run| (id, run))
    }

    /// The arena run of the subtree of `id`, a closed node, when a copy of it
    /// takes no more than [`ALIAS_LIMIT`] nodes and what [`ALIAS_BUDGET`] leaves.
    fn copyable(&self, id: NodeId) -> Option<Range<usize>> {
        let run = self.subtree(id)?;
        (self.copied + run.len() <= ALIAS_BUDGET).then_some(run)
    }

    /// The arena run of the subtree of `id`, a closed node, or `None` for a
    /// subtree past [`ALIAS_LIMIT`] nodes.
    ///
    /// A builder adds each subtree as one run, and every later node outside
    /// it hangs from a node before it, so the run ends at the first node
    /// whose parent comes before `id`.
    fn subtree(&self, id: NodeId) -> Option<Range<usize>> {
        let start = index(id);
        let mut end = start + 1;
        while self
            .nodes
            .get(end)
            .is_some_and(|node| node.parent.is_some_and(|parent| index(parent) >= start))
        {
            end += 1;
            if end - start > ALIAS_LIMIT {
                return None;
            }
        }
        Some(start..end)
    }

    /// Adds under `key` a copy of the subtree `run` of `source`, its top
    /// read at `span`, and answers the copy's top.
    ///
    /// Every node of the copy is flagged [`ALIASED`]. Below the top each keeps
    /// the spans its original was read at. The top's brackets are not at
    /// `span`, so it loses their flags, and a string the top read from its
    /// text keeps its value interned.
    fn copy(
        &mut self,
        source: NodeId,
        run: Range<usize>,
        key: Option<&str>,
        span: Range<usize>,
    ) -> NodeId {
        let original = self.nodes[index(source)].clone();
        let kind = match original.kind {
            NodeKind::Str(None) => {
                let text = Arc::clone(&self.text);
                let value = text
                    .get(original.start as usize..original.end as usize)
                    .unwrap_or_default();
                NodeKind::Str(Some(self.intern(value)))
            },
            kind => kind,
        };
        let top = self.push(kind, key, span);
        let moved = |id: NodeId| NodeId(id.0 - offset(run.start) + top.0);

        let node = &mut self.nodes[index(top)];
        node.first_child = original.first_child.map(moved);
        node.child_count = original.child_count;
        node.flags = (original.flags & !(OPENED | CLOSED | KEY_REPAIRED)) | ALIASED;
        node.form = original.form;
        node.mark = original.mark;
        if original.flags & RECOVERED != 0 {
            self.mark_open_recovered();
        }

        for at in run.start + 1..run.end {
            let mut node = self.nodes[at].clone();
            node.parent = node.parent.map(moved);
            node.first_child = node.first_child.map(moved);
            node.next_sibling = node.next_sibling.map(moved);
            node.flags |= ALIASED;
            self.nodes.push(node);
        }

        // The top of a copy inside the run keeps its span, so it leads to the node
        // that its original copies.
        let inner = {
            let before = |end| self.originals.partition_point(|&(top, _)| index(top) < end);
            before(run.start + 1)..before(run.end)
        };
        self.originals.push((top, source));
        for at in inner {
            let (top, original) = self.originals[at];
            self.originals.push((moved(top), original));
        }

        self.copied += run.len();
        top
    }
}

impl NodeRef {
    pub fn kind(&self) -> Kind {
        match self.node().kind {
            NodeKind::Null => Kind::Null,
            NodeKind::Bool(_) => Kind::Bool,
            NodeKind::Int(_) => Kind::Int,
            NodeKind::Float(_) => Kind::Float,
            NodeKind::Decimal(_) => Kind::Decimal,
            NodeKind::Str(_) => Kind::String,
            NodeKind::Temporal(_) => Kind::Date,
            NodeKind::List => Kind::List,
            NodeKind::Record => Kind::Record,
            NodeKind::Tagged(_) => Kind::Tagged,
        }
    }

    /// The value the node holds when it holds no other value, or `None` for a
    /// list, a record, or a tagged value.
    pub fn scalar(&self) -> Option<Scalar<'_>> {
        Some(match self.node().kind {
            NodeKind::Null => Scalar::Null,
            NodeKind::Bool(value) => Scalar::Bool(value),
            NodeKind::Int(value) => Scalar::Int(value),
            NodeKind::Float(value) => Scalar::Float(value),
            NodeKind::Decimal(value) => Scalar::Decimal(value),
            NodeKind::Str(interned) => Scalar::Str(self.string(interned)),
            NodeKind::Temporal(value) => Scalar::Temporal(value),
            NodeKind::List | NodeKind::Record | NodeKind::Tagged(_) => return None,
        })
    }

    /// The name the node has in its record, which `@key` answers, or `None`
    /// for a list element.
    pub fn key(&self) -> Option<&str> {
        self.key_of(self.id)
    }

    /// The node's place among its siblings, from 0, which `@index` answers.
    pub fn position(&self) -> u32 {
        self.node().position
    }

    /// The node that holds this one, or `None` for the root.
    pub fn parent(&self) -> Option<NodeRef> {
        self.node().parent.map(|id| self.with(id))
    }

    /// The first node this one holds, or `None` for a node that holds none.
    ///
    /// A tagged node's first node is its payload.
    pub fn first_child(&self) -> Option<NodeRef> {
        self.node().first_child.map(|id| self.with(id))
    }

    /// The node after this one among the nodes of its container, or `None`
    /// for the last of them.
    pub fn next_sibling(&self) -> Option<NodeRef> {
        self.node().next_sibling.map(|id| self.with(id))
    }

    /// The node before this one among the nodes of its container, or `None`
    /// for the first of them.
    pub fn previous_sibling(&self) -> Option<NodeRef> {
        // A builder adds each node's subtree as one run of the arena, so the
        // node just before this one is the last of the previous sibling's
        // subtree, or the parent itself for a first child. The walk up from
        // it costs that subtree's depth, not this node's position.
        //
        // An entry that a later merge key replaced can stand between the two, and
        // links to no sibling.
        let parent = self.node().parent;
        let mut id = NodeId(self.id.0.checked_sub(1)?);
        while Some(id) != parent {
            let node = &self.doc.nodes[index(id)];
            if node.next_sibling == Some(self.id) {
                return Some(self.with(id));
            }
            id = match node.parent == parent {
                true => NodeId(id.0.checked_sub(1)?),
                false => node.parent?,
            };
        }
        None
    }

    /// The last field named `name` of a record node, or of a tagged node's
    /// payload.
    pub fn child(&self, name: &str) -> Option<NodeRef> {
        match self.node().kind {
            NodeKind::Record => self
                .direct_children()
                .filter(|&id| self.key_of(id) == Some(name))
                .last()
                .map(|id| self.with(id)),
            NodeKind::Tagged(_) => self.payload()?.child(name),
            _ => None,
        }
    }

    /// The element at `index` of a list node, or of a tagged node's payload.
    ///
    /// A negative index counts back from the end, so `-1` is the last element.
    /// The read walks the list to the element, so its cost grows with the
    /// index.
    pub fn at(&self, index: i64) -> Option<NodeRef> {
        match self.node().kind {
            NodeKind::List => {
                let len = i64::from(self.node().child_count);
                let at = if index < 0 { len + index } else { index };
                let at = usize::try_from(at).ok()?;
                self.direct_children().nth(at).map(|id| self.with(id))
            },
            NodeKind::Tagged(_) => self.payload()?.at(index),
            _ => None,
        }
    }

    /// The nodes a list or a record holds, or that a tagged node's payload
    /// holds, in order.
    pub fn children(&self) -> Vec<NodeRef> {
        match self.node().kind {
            NodeKind::List | NodeKind::Record => {
                self.direct_children().map(|id| self.with(id)).collect()
            },
            NodeKind::Tagged(_) => self
                .payload()
                .map_or_else(Vec::new, |payload| payload.children()),
            _ => Vec::new(),
        }
    }

    /// The fields of a record node, or of a tagged node's payload, with their
    /// names, in order.
    pub fn entries(&self) -> Vec<(Arc<str>, NodeRef)> {
        match self.node().kind {
            NodeKind::Record => self
                .direct_children()
                .filter_map(|id| {
                    let key = self.doc.nodes[index(id)].key?;
                    Some((Arc::clone(&self.doc.strings[key as usize]), self.with(id)))
                })
                .collect(),
            NodeKind::Tagged(_) => self
                .payload()
                .map_or_else(Vec::new, |payload| payload.entries()),
            _ => Vec::new(),
        }
    }

    /// A tagged node's payload, or `None` for a unit variant or a node that is
    /// not tagged.
    pub fn payload(&self) -> Option<NodeRef> {
        match self.node().kind {
            NodeKind::Tagged(_) => self.node().first_child.map(|id| self.with(id)),
            _ => None,
        }
    }

    /// The count `len` answers, a list's elements, a record's fields, or a
    /// string's characters. The `<<` of a YAML merge key is no field.
    pub fn len(&self) -> Option<usize> {
        match self.node().kind {
            NodeKind::List | NodeKind::Record => Some(self.node().child_count as usize),
            NodeKind::Str(interned) => Some(self.string(interned).chars().count()),
            NodeKind::Tagged(_) => self.payload()?.len(),
            _ => None,
        }
    }

    /// Whether [`NodeRef::len`] is zero, or `None` for a node it does not
    /// count.
    pub fn is_empty(&self) -> Option<bool> {
        self.len().map(|len| len == 0)
    }

    /// How the text writes the node, such as a RON record as a map.
    pub fn form(&self) -> Form {
        self.node().form
    }

    /// The name of the YAML anchor the node is under, such as `defaults` for
    /// `&defaults`, or `None` for a node with none.
    ///
    /// A node whose value comes through an anchor answers `None`, and
    /// [`NodeRef::alias`] that anchor.
    pub fn anchor(&self) -> Option<&str> {
        self.mark().filter(|_| !self.reads_anchor())
    }

    /// The name of the YAML anchor the node's value comes through, such as
    /// `defaults` for `*defaults`, or `None` for a node no alias reaches.
    ///
    /// An alias's copy answers its anchor, and so do a merge key `<<` over an
    /// alias, an entry it merged in, and an entry of its mapping that overrides
    /// one. Where a merge key holds a record in its own text, the entries of that
    /// record come through no anchor.
    pub fn alias(&self) -> Option<&str> {
        self.mark().filter(|_| self.reads_anchor())
    }

    /// Whether the node's mark is the anchor that its value comes through, and not
    /// one that the node is under.
    fn reads_anchor(&self) -> bool {
        match self.node().form {
            Form::Alias | Form::Merged | Form::Overrides => true,
            Form::Merge => self.kind() == Kind::Null,
            _ => false,
        }
    }

    /// Whether a YAML alias or merge key copied the node in, so the text spells
    /// its value only where the original stands.
    ///
    /// The copy's top stands at the alias, and the nodes below it keep the
    /// spans of their originals, so no write can land on the copy itself.
    pub fn aliased(&self) -> bool {
        self.node().flags & ALIASED != 0
    }

    /// Whether the node is an entry that a YAML merge key brought in from a record in
    /// the merge key's own text, such as `a` of `<<: {a: 1}`.
    ///
    /// The original stands in the same merge key, so a note at both would say the same
    /// thing twice in one place.
    pub fn merged_in_place(&self) -> bool {
        self.form() == Form::Merged && self.alias().is_none()
    }

    /// The node that a YAML alias or merge key copied this one from, or `None` for
    /// a node that stands where its text does.
    ///
    /// Only the top of a copy answers one. It stands at the alias, and the text of
    /// its value stands at the original, as does that of its key when a merge key
    /// brought it in. The original can be a part of a copy in turn, such as an entry
    /// whose value is an alias.
    pub fn original(&self) -> Option<NodeRef> {
        self.source().filter(|_| self.form() != Form::Merge)
    }

    /// The node that this one is a copy of, one copy nearer to the text, or `None`
    /// for a node that stands where its text does.
    ///
    /// Each node of a copy answers one, where [`Self::original`] leads from the top
    /// of a copy inside another straight to the anchor of the inner one.
    pub fn copy_of(&self) -> Option<NodeRef> {
        let above = |node: &NodeRef| node.parent().filter(NodeRef::aliased);
        let top = iter::successors(Some(self.clone()), above).last()?;
        let original = top.original()?;
        // A copy holds the nodes of its original in their order.
        Some(self.with(NodeId(original.id.0 + (self.id.0 - top.id.0))))
    }

    /// The record or the list of records that a YAML merge key reads, or `None` for
    /// any other node and for a merge key over an alias of anything else.
    ///
    /// The value of an alias stands at the anchor.
    pub(crate) fn merged_value(&self) -> Option<NodeRef> {
        match self.kind() {
            _ if self.form() != Form::Merge => None,
            Kind::Null => self.source(),
            _ => Some(self.clone()),
        }
    }

    /// The node that the document's `originals` hold for this one.
    fn source(&self) -> Option<NodeRef> {
        let originals = &self.doc.originals;
        let at = originals
            .binary_search_by_key(&index(self.id), |&(top, _)| index(top))
            .ok()?;
        Some(self.with(originals[at].1))
    }

    /// The tag of a tagged node, which `@tag` answers.
    pub fn tag(&self) -> Option<&str> {
        match self.node().kind {
            NodeKind::Tagged(tag) => Some(&self.doc.strings[tag as usize]),
            _ => None,
        }
    }

    /// The byte range of the text the node was read from.
    pub fn span(&self) -> Range<usize> {
        let node = self.node();
        node.start as usize..node.end as usize
    }

    /// The node's text as the source spells it, so a number keeps its digits
    /// and `52.00` stays `52.00`.
    pub fn text(&self) -> &str {
        self.doc.text.get(self.span()).unwrap_or_default()
    }

    /// The bytes of the key the text spells the node under, quotes included,
    /// or `None` for a node with no key in the text, such as a list element
    /// or a table's cell.
    pub fn key_span(&self) -> Option<Range<usize>> {
        let node = self.node();
        nonempty(node.key_start, node.key_end)
    }

    /// The bytes of the separator after the node's value, such as the comma
    /// after an entry, or `None` where none follows, as after a container's
    /// last entry.
    pub fn separator(&self) -> Option<Range<usize>> {
        let node = self.node();
        nonempty(node.sep_start, node.sep_end)
    }

    /// The bytes of the node's whole entry in its container, from its key
    /// through the separator after it, with blank space between them.
    ///
    /// A node with no key starts the entry, and one with no separator ends
    /// it.
    pub fn entry_span(&self) -> Range<usize> {
        self.node().entry_span()
    }

    /// The bytes of the node's entry, from the mark that opens it in a YAML file.
    ///
    /// That is the dash of a list's item, the `---` of a document and the `?` of a
    /// key. The tag and the anchor of a value with no key count as marks too. An
    /// entry that no mark opens has the range of its [`Self::entry_span`], and so
    /// does one that a YAML merge key brings in, which has no text of its own.
    pub fn marked_span(&self) -> Range<usize> {
        let entry = self.entry_span();
        if self.doc.format != Format::Yaml || self.form() == Form::Merged {
            return entry;
        }

        let opening = &self.doc.tokens[self.opening()];
        let mark = opening
            .iter()
            .find(|token| token.kind != TokenKind::Comment);
        mark.map_or(entry.start, |mark| mark.start as usize)..entry.end
    }

    /// The bytes of the tag in front of the node's value in a YAML file, such as
    /// `!Ref`, or `None` for a value with no tag.
    ///
    /// The value reads without its tag, as `!!str 12` reads as 12. A tag with no
    /// value behind it is the text of an empty value, so it does not count here. An
    /// alias, and an entry that a merge key brings in, have their tag where
    /// [`Self::original`] stands.
    pub fn tag_span(&self) -> Option<Range<usize>> {
        if self.doc.format != Format::Yaml || self.form() == Form::Merged {
            return None;
        }

        let before = match self.key_span() {
            Some(key) => self.doc.tokens_in(key.end..self.span().start),
            None => &self.doc.tokens[self.opening()],
        };
        let text = &self.doc.text;
        before.iter().map(Token::span).find(|token| {
            // The name of an anchor can start with a `!` too.
            text[token.clone()].starts_with('!') && !text[..token.start].ends_with('&')
        })
    }

    /// The byte of the node's opening bracket, such as the `{` of a JSON
    /// object, or `None` for a node the text opens with no bracket, such as a
    /// scalar or the root list of an NDJSON file.
    pub fn open_bracket(&self) -> Option<Range<usize>> {
        let node = self.node();
        let start = node.start as usize;
        (node.flags & OPENED != 0).then(|| start..start + 1)
    }

    /// The byte of the node's closing bracket, or `None` for a node the text
    /// closes with no bracket, as a container whose closer is missing.
    pub fn close_bracket(&self) -> Option<Range<usize>> {
        let node = self.node();
        let end = node.end as usize;
        (node.flags & CLOSED != 0).then(|| end - 1..end)
    }

    /// The byte of the colon between the node's key and its value, or `None`
    /// for a node with no key in the text or whose colon is missing.
    pub fn colon(&self) -> Option<Range<usize>> {
        let key = self.key_span()?;
        self.doc
            .tokens_in(key.end..self.span().start)
            .iter()
            .find(|token| token.kind == TokenKind::Punct)
            .map(Token::span)
    }

    /// The blank space and the comments between the node's entry and what
    /// comes before it in its container.
    ///
    /// The trivia starts after the trailing trivia of the entry before, or
    /// after the opening bracket for a container's first entry. In a container
    /// with no bracket, such as a YAML block, the first entry has only the
    /// comments right above it, and none from beside the key that holds the
    /// block. The trivia starts at the start of the text for the root, and where
    /// no token stands above those comments, as for the first record of an NDJSON
    /// file.
    ///
    /// An entry that a YAML merge key brings in has no text in the container, so it
    /// has the empty range at the merge key's alias.
    pub fn leading_trivia(&self) -> Range<usize> {
        let end = self.entry_span().start;
        if self.form() == Form::Merged {
            return end..end;
        }

        let start = match (self.previous_written(), self.parent()) {
            (Some(previous), _) => previous.trailing_trivia().end,
            (None, Some(parent)) => parent
                .open_bracket()
                .map_or_else(|| self.block_trivia_start(), |bracket| bracket.end),
            (None, None) => 0,
        };
        start..end
    }

    /// The byte where the leading trivia of the first entry of a container with
    /// no bracket starts, the end of the last token above [`Self::opening`].
    ///
    /// The comments beside that token are about what holds the container, as in
    /// `jobs: # all of them`, so the trivia starts after those.
    fn block_trivia_start(&self) -> usize {
        let doc = &self.doc;
        let above = doc.tokens[..self.opening().start].last();
        above.map_or(0, |token| doc.line_comments_end(token.end as usize))
    }

    /// The tokens in front of the node's entry that open it, by their places in the
    /// document, with the comments among them and above them.
    ///
    /// The mark that opens an entry of a YAML file belongs to it. That is the dash of
    /// a list's item and the `---` of a document, which stand before the tag and the
    /// anchor of the value, and the `?` of a key. A tag or an anchor in front of a
    /// block's first key belongs to the block.
    ///
    /// An entry whose key has no text starts at its value, so its `:` opens it too.
    fn opening(&self) -> Range<usize> {
        let doc = &self.doc;
        let start = self.entry_span().start;
        let mut keyed = self.key_span().is_some();
        let before = doc
            .tokens
            .partition_point(|token| (token.start as usize) < start);

        let mut marked = false;
        let above = doc.tokens[..before].iter().rposition(|token| {
            let text = &doc.text[token.span()];
            let own = match (token.kind, text) {
                (TokenKind::Comment, _) => true,
                _ if marked => false,
                (TokenKind::TypeName, _) | (TokenKind::Punct, "-" | "---" | ":") => !keyed,
                (TokenKind::Punct, "?") => true,
                _ => false,
            };
            match text {
                ":" => keyed = true,
                _ => marked |= token.kind == TokenKind::Punct,
            }
            !own
        });
        above.map_or(0, |above| above + 1)..before
    }

    /// The comments after the node's entry that are about it, one after another
    /// from the entry's end, with the blank space before them.
    ///
    /// Those are the comments that start on the line where the entry ends, and the
    /// lines of comments below that stand deeper than the entries of the container.
    /// Such a line goes on with the comment beside the entry, or stands in a YAML
    /// block whose entries are all commented out. A comment in the entries' own
    /// column is about what comes after it. Where comments stand in front of an entry
    /// on its line, the first of them gives the entry its column.
    ///
    /// An entry with no such comment has the empty range at its end. So does an
    /// entry that a YAML merge key brings in, since a comment beside the merge key is
    /// about the key.
    pub fn trailing_trivia(&self) -> Range<usize> {
        let start = self.entry_span().end;
        if self.form() == Form::Merged {
            return start..start;
        }

        let doc = &self.doc;
        let breaks = doc.format.line_breaks();
        // A column costs the length of its line, which is the whole text of a
        // minified file, so only an entry with a comment below asks for its own.
        let column = LazyCell::new(|| self.entry_column());

        let (mut line, mut end) = (start, start);
        for comment in doc.comments_from(start) {
            if doc.text[line..comment.start].contains(breaks) {
                let own_line = doc.text[end..comment.start].contains(breaks);
                if !own_line || doc.column_at(comment.start) <= *column {
                    break;
                }
                line = comment.start;
            }
            end = comment.end;
        }
        start..end
    }

    /// The comments that start on the line where the node's entry ends, one
    /// after another from the entry's end, with the blank space before them.
    ///
    /// An entry with no such comment has the empty range at its end.
    pub(crate) fn line_comments(&self) -> Range<usize> {
        let start = self.entry_span().end;
        start..self.doc.line_comments_end(start)
    }

    /// The byte where the node's entry starts on its line, with the comments in front
    /// of it there.
    ///
    /// An entry lines up with the others at the first of those comments and not at its
    /// own start, as in `/* a */ "a": 1`. The `?` of a YAML key counts as one of them.
    pub(crate) fn line_head(&self) -> usize {
        let doc = &self.doc;
        let breaks = doc.format.line_breaks();
        let mut head = self.entry_span().start;
        let before = doc
            .tokens
            .partition_point(|token| (token.start as usize) < head);

        for token in doc.tokens[..before].iter().rev() {
            let span = token.span();
            let own = token.kind == TokenKind::Comment || &doc.text[span.clone()] == "?";
            if !own || doc.text[span.end..head].contains(breaks) {
                break;
            }
            head = span.start;
        }
        head
    }

    /// The column that the entries around the node's own stand in.
    ///
    /// The entries of a YAML block share the column of the block, since a dash, an
    /// anchor or a `?` can stand before the entry itself. Elsewhere each can have a
    /// column of its own, that of its [`Self::line_head`], so it is the deeper one of
    /// the node's entry and the next. The entries that a YAML merge key brings in stand
    /// in none and do not count.
    fn entry_column(&self) -> usize {
        let doc = &self.doc;
        if doc.format == Format::Yaml
            && let Some(block) = self.parent()
            && block.open_bracket().is_none()
        {
            return doc.column_at(block.span().start);
        }

        let own = doc.column_at(self.line_head());
        self.next_written()
            .map_or(own, |next| own.max(doc.column_at(next.line_head())))
    }

    /// The entry before the node in the text of its container, past the ones that a
    /// YAML merge key brings in, which have no text there.
    pub(crate) fn previous_written(&self) -> Option<NodeRef> {
        iter::successors(self.previous_sibling(), NodeRef::previous_sibling)
            .find(|entry| entry.form() != Form::Merged)
    }

    /// The entry after the node in the text of its container, past the ones that a
    /// YAML merge key brings in, which have no text there.
    pub(crate) fn next_written(&self) -> Option<NodeRef> {
        iter::successors(self.next_sibling(), NodeRef::next_sibling)
            .find(|entry| entry.form() != Form::Merged)
    }

    /// The bytes that move with the node's entry when an edit moves it.
    ///
    /// The chunk runs from the first comment of the entry's leading trivia,
    /// or from the entry's start, through its trailing trivia. So a comment above
    /// the entry travels with it, and so does one after it on its line with the
    /// deeper lines that it goes on over.
    ///
    /// The chunk of an entry that a YAML merge key brings in is empty.
    pub fn chunk_span(&self) -> Range<usize> {
        let leading = self.leading_trivia();
        let start = self
            .doc
            .tokens_in(leading.clone())
            .iter()
            .find(|token| token.kind == TokenKind::Comment)
            .map_or(leading.end, |token| token.start as usize);
        start..self.trailing_trivia().end
    }

    /// The byte where the text of the node's entry starts, with the comments above it.
    ///
    /// That is the start of its chunk, except in a YAML file. There the mark that opens
    /// the entry, its tag and its anchor stand in front of the chunk, and a document
    /// starts below the `...` that ends the one before it.
    pub(crate) fn written_start(&self) -> usize {
        if self.doc.format != Format::Yaml {
            return self.chunk_span().start;
        }

        let from = self.leading_trivia().start;
        self.doc.tokens[self.opening()]
            .iter()
            .map(|token| token.start as usize)
            .find(|&start| start >= from)
            .unwrap_or(self.entry_span().start)
    }

    /// The line the node starts on, from 1, which `@line` answers.
    pub fn line(&self) -> u32 {
        line_of(&self.doc.lines, self.node().start as usize)
    }

    /// Whether the reader had to guess at the node or at something it holds,
    /// which a tree marks beside the node.
    ///
    /// The root never reads recovered. It holds every error of the text, so a
    /// mark on it would say nothing the document's problems do not.
    pub fn recovered(&self) -> bool {
        self.faulty() && self.node().parent.is_some()
    }

    /// Whether the node's text holds an error, which a copy of the text would
    /// repeat.
    ///
    /// It answers as [`Self::recovered`] does but for the root, whose text a
    /// write can copy as it can any other.
    pub(crate) fn faulty(&self) -> bool {
        self.node().flags & RECOVERED != 0
    }

    /// Whether the node is a number its reader read from a spelling outside
    /// JSON, such as `2_000` or `0x1F`, so its text does not spell its value.
    ///
    /// A grid cell and a query literal of such a number write its value,
    /// since Kit reads none of those spellings. A dialect that takes the
    /// spelling leaves the node unrecovered, but it is respelled all the same.
    pub fn respelled(&self) -> bool {
        self.node().flags & RESPELLED != 0
    }

    /// The count of the nodes at and under this one whose keys the reader
    /// respelled, which a record's size note draws as `(2 recovered)`.
    ///
    /// The count costs one pass over the node's subtree.
    pub fn repaired_keys(&self) -> usize {
        // A builder adds each node's subtree as one run of the arena, so the
        // run ends at the next sibling of the nearest node on the way up that
        // has one.
        let end = iter::successors(Some(self.id), |&id| self.doc.nodes[index(id)].parent)
            .find_map(|id| self.doc.nodes[index(id)].next_sibling)
            .map_or(self.doc.nodes.len(), index);
        self.doc.nodes[index(self.id)..end]
            .iter()
            .filter(|node| node.flags & KEY_REPAIRED != 0)
            .count()
    }

    /// Whether the node is one of its document's default records, the records a
    /// query reads before any `at`.
    pub fn is_record(&self) -> bool {
        if self.doc.records_are_children {
            return self.node().parent == Some(ROOT);
        }
        self.doc.records.contains(&self.id)
    }

    /// The path from the document's root to the node, which `@path` answers,
    /// such as `$[1].customer.tier` or `$.panels.Overlay`.
    ///
    /// Each key adds `.name`, in backticks when it is no plain name, and each
    /// list element adds `[n]`. A tagged value's payload adds nothing, so the
    /// path reads through a tag as a Kit path does.
    pub fn path(&self) -> String {
        let mut path = String::from("$");
        for id in self.steps_below(ROOT) {
            let node = &self.doc.nodes[index(id)];
            match self.key_of(id) {
                Some(key) if is_name(key) => {
                    path.push('.');
                    path.push_str(key);
                },
                Some(key) => {
                    path.push_str(".`");
                    path.push_str(key);
                    path.push('`');
                },
                None => {
                    path.push('[');
                    path.push_str(&node.position.to_string());
                    path.push(']');
                },
            }
        }
        path
    }

    /// The path from the node's default record to the node as Kit text, each
    /// list index widened to `[*]`, such as `items[*].sku`.
    ///
    /// A query step on the text reads the same place in every record, as
    /// `filter customer.tier == "gold"` filters a whole file by one cell. The
    /// record is the root when the root is the document's one record, and
    /// else the root's child that holds the node. The record itself and the
    /// root above the records answer `None`.
    ///
    /// A key that is no plain name goes in backticks, as does a first key that
    /// would read as a literal, `this`, `in`, or a built-in function. A path
    /// that starts at a list index starts with `this`, since a Kit path cannot
    /// start with `[`.
    pub fn record_path(&self) -> Option<String> {
        let record = if self.doc.records == [ROOT] {
            ROOT
        } else {
            iter::successors(Some(self.id), |&id| self.doc.nodes[index(id)].parent)
                .find(|&id| self.doc.nodes[index(id)].parent == Some(ROOT))?
        };
        let steps = self.steps_below(record);
        if steps.is_empty() {
            return None;
        }

        let second = steps.get(1).and_then(|&id| self.key_of(id));

        let mut path = String::new();
        for (at, &id) in steps.iter().enumerate() {
            match self.key_of(id) {
                Some(key) => {
                    if at > 0 {
                        path.push('.');
                    }
                    if is_name(key) && !(at == 0 && shape::is_reserved(key, second)) {
                        path.push_str(key);
                    } else {
                        path.push('`');
                        path.push_str(key);
                        path.push('`');
                    }
                },
                None => {
                    if at == 0 {
                        path.push_str("this");
                    }
                    path.push_str("[*]");
                },
            }
        }
        Some(path)
    }

    /// The node's place in its document, equal for two refs to one node.
    ///
    /// A node of a chunk answers the id that the same node has in the whole document.
    pub fn id(&self) -> NodeId {
        match self.id {
            ROOT => ROOT,
            NodeId(at) => NodeId(at + self.doc.base),
        }
    }

    /// Where the node stands among the nodes of every text, the same for a node of a
    /// chunk and for that node in another chunk or in the whole document.
    ///
    /// Two streams of a text read it in chunks of their own, so a run that joins a file
    /// with itself meets one record in two documents, whose nodes are not equal.
    ///
    /// The byte where the node starts tells apart the nodes that share an id in two
    /// readings of one text, such as a CSV text read with its header and without it.
    /// Readings that differ in the delimiter alone can give two nodes one place, so
    /// each of those needs a text of its own.
    pub(crate) fn place(&self) -> (usize, NodeId, u32) {
        (self.doc.text.as_ptr().addr(), self.id(), self.node().start)
    }

    /// The same node of `doc`, a whole document of `text`, for a node of a chunk
    /// of `text`, and the node itself for one of any other text.
    ///
    /// The root of a chunk can end before the text does. It then has the id of
    /// the whole root and not its span, so it stays as it is.
    pub fn moved_to(&self, text: &Arc<str>, doc: &Arc<Doc>) -> NodeRef {
        Arc::ptr_eq(&self.doc.text, text)
            .then(|| doc.get(self.id()))
            .flatten()
            .filter(|node| node.span() == self.span())
            .unwrap_or_else(|| self.clone())
    }

    /// The document the node belongs to.
    pub fn doc(&self) -> &Arc<Doc> {
        &self.doc
    }

    fn node(&self) -> &Node {
        &self.doc.nodes[index(self.id)]
    }

    fn with(&self, id: NodeId) -> NodeRef {
        NodeRef {
            doc: Arc::clone(&self.doc),
            id,
        }
    }

    fn mark(&self) -> Option<&str> {
        self.node()
            .mark
            .map(|mark| &*self.doc.strings[mark as usize])
    }

    fn key_of(&self, id: NodeId) -> Option<&str> {
        self.doc.nodes[index(id)]
            .key
            .map(|key| &*self.doc.strings[key as usize])
    }

    /// The nodes a path spells from below `top` down to this node, outermost
    /// first, or every node below the root when `top` does not hold this one.
    ///
    /// A tagged value's payload spells nothing, so a path reads through a tag
    /// as a Kit path does.
    fn steps_below(&self, top: NodeId) -> Vec<NodeId> {
        let mut steps = Vec::new();
        let mut id = self.id;
        while id != top {
            let Some(parent) = self.doc.nodes[index(id)].parent else {
                break;
            };
            if !matches!(self.doc.nodes[index(parent)].kind, NodeKind::Tagged(_)) {
                steps.push(id);
            }
            id = parent;
        }
        steps.reverse();
        steps
    }

    fn string(&self, interned: Option<u32>) -> &str {
        match interned {
            None => self.text(),
            Some(id) => &self.doc.strings[id as usize],
        }
    }

    /// The ids of the node's own children, first to last.
    fn direct_children(&self) -> impl Iterator<Item = NodeId> {
        iter::successors(self.node().first_child, |&id| {
            self.doc.nodes[index(id)].next_sibling
        })
    }
}

/// Writes the document's name and the node's path, not the arena behind it.
impl Debug for NodeRef {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeRef")
            .field("doc", &self.doc.name)
            .field("path", &self.path())
            .finish()
    }
}

/// Two refs are equal when they hold one node of one document, so nodes
/// compare by their place and not by their value.
impl PartialEq for NodeRef {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.doc, &other.doc) && self.id == other.id
    }
}

impl Eq for NodeRef {}

impl Node {
    /// The bytes of the node's whole entry, as [`NodeRef::entry_span`]
    /// describes it.
    fn entry_span(&self) -> Range<usize> {
        let start =
            nonempty(self.key_start, self.key_end).map_or(self.start as usize, |key| key.start);
        let end = nonempty(self.sep_start, self.sep_end)
            .map_or(self.end as usize, |separator| separator.end);
        start..end
    }
}

impl DocError {
    /// The error `message` at the byte offset `at` of `text`.
    ///
    /// An offset inside a character counts from the character's start.
    fn at(text: &str, at: usize, message: impl Into<String>) -> DocError {
        let at = (0..=at.min(text.len()))
            .rev()
            .find(|&i| text.is_char_boundary(i))
            .unwrap_or(0);
        let before = &text[..at];
        let line_start = before.rfind('\n').map_or(0, |i| i + 1);
        DocError {
            line: offset(before.matches('\n').count() + 1),
            column: offset(before[line_start..].chars().count() + 1),
            message: message.into(),
        }
    }
}

/// Writes `line L, column C: message`.
impl Display for DocError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "line {}, column {}: {}",
            self.line, self.column, self.message
        )
    }
}

/// Refuses a text past `u32::MAX` bytes, which a document's offsets cannot
/// reach.
fn check_size(text: &str) -> Result<(), DocError> {
    match u32::try_from(text.len()) {
        Ok(_) => Ok(()),
        Err(_) => Err(DocError::at(
            text,
            0,
            "the text is larger than the 4 GiB a document holds",
        )),
    }
}

/// Whether `key` reads as a plain name in a path, ASCII letters, digits, and
/// `_`, not led by a digit.
fn is_name(key: &str) -> bool {
    let mut chars = key.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn index(id: NodeId) -> usize {
    id.0 as usize
}

/// The bytes `start..end` of a node's part, or `None` for the empty range
/// that stands for a part the node lacks.
fn nonempty(start: u32, end: u32) -> Option<Range<usize>> {
    (start < end).then_some(start as usize..end as usize)
}

/// The offset each line of `text` starts at, the first line's 0 first.
pub(crate) fn line_starts(text: &str) -> Arc<[u32]> {
    iter::once(0)
        .chain(text.match_indices('\n').map(|(at, _)| offset(at + 1)))
        .collect()
}

/// The offset past the byte order mark that starts `text`, 0 for a text with none.
pub(crate) fn after_bom(text: &str) -> usize {
    text.strip_prefix('\u{feff}')
        .map_or(0, |rest| text.len() - rest.len())
}

/// The line, from 1, of byte `at` of a text whose lines start at the offsets
/// `lines`.
fn line_of(lines: &[u32], at: usize) -> u32 {
    offset(lines.partition_point(|&start| start as usize <= at))
}

/// A byte offset or a count as a `u32`, saturating past `u32::MAX`, past which
/// no reader reads.
fn offset(at: usize) -> u32 {
    u32::try_from(at).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::{
        Doc, DocBuilder, DocError, Form, NodeId, NodeRef,
        csv::{self, CsvOptions},
        json::{self, Dialect},
        token::{Token, TokenKind},
    };
    use crate::{
        fixtures,
        value::{Kind, Record, Scalar, Tagged, Value},
    };
    use std::{
        collections::hash_map::DefaultHasher,
        hash::{Hash, Hasher},
        ops::Range,
        sync::Arc,
    };

    const ORDERS: &str = "[{\"order_id\": 10241, \"customer\": {\"tier\": \"gold\"}, \"tags\": \
                          [\"gift\"], \"total\": 52.00}, {\"order_id\": 10242, \"odd key\": null}]";

    /// A builder that finds the span of each token in the text after the token
    /// before it.
    struct Build<'a> {
        builder: DocBuilder,
        text: &'a str,
        at: usize,
    }

    impl Build<'_> {
        fn new<'a>(name: &str, text: &'a str) -> Build<'a> {
            Build {
                builder: DocBuilder::new(name, Arc::from(text)),
                text,
                at: 0,
            }
        }

        fn span(&mut self, token: &str) -> Range<usize> {
            let start = self.at + self.text[self.at..].find(token).expect("the token");
            self.at = start + token.len();
            start..self.at
        }

        /// Steps past the quoted name of a field, when there is one.
        fn key(&mut self, key: Option<&str>) {
            if let Some(key) = key {
                self.span(&format!("\"{key}\""));
            }
        }

        fn scalar(&mut self, key: Option<&str>, token: &str, value: Scalar<'_>) {
            self.key(key);
            let span = self.span(token);
            self.builder.scalar(key, span, value);
        }

        fn open(&mut self, key: Option<&str>, bracket: &str) -> NodeId {
            self.key(key);
            let start = self.span(bracket).start;
            match bracket {
                "[" => self.builder.open_list(key, start),
                _ => self.builder.open_record(key, start),
            }
        }

        fn close(&mut self, bracket: &str) {
            let end = self.span(bracket).end;
            self.builder.close(end);
        }
    }

    /// The document of the orders `text` spells, over whatever lines, built as
    /// the JSON reader builds it.
    fn orders(text: &str) -> Arc<Doc> {
        let mut b = Build::new("orders.json", text);
        b.open(None, "[");
        let first = b.open(None, "{");
        b.scalar(Some("order_id"), "10241", Scalar::Int(10241));
        b.open(Some("customer"), "{");
        b.scalar(Some("tier"), "\"gold\"", Scalar::Str("gold"));
        b.close("}");
        b.open(Some("tags"), "[");
        b.scalar(None, "\"gift\"", Scalar::Str("gift"));
        b.close("]");
        b.scalar(Some("total"), "52.00", Scalar::Float(52.0));
        b.close("}");
        let second = b.open(None, "{");
        b.scalar(Some("order_id"), "10242", Scalar::Int(10242));
        b.scalar(Some("odd key"), "null", Scalar::Null);
        b.close("}");
        b.close("]");

        b.builder.mark_record(first);
        b.builder.mark_record(second);
        b.builder.finish()
    }

    fn hash_of(value: &Value) -> u64 {
        let mut hasher = DefaultHasher::new();
        value.hash(&mut hasher);
        hasher.finish()
    }

    fn text(value: &str) -> Value {
        Value::Str(Arc::from(value))
    }

    fn list(elements: &[Value]) -> Value {
        Value::List(Arc::from(elements))
    }

    fn record(fields: &[(&str, Value)]) -> Value {
        let fields = fields
            .iter()
            .map(|(name, value)| (Arc::from(*name), value.clone()))
            .collect();
        Value::Record(Arc::new(Record::new(fields)))
    }

    #[test]
    fn a_node_reads_as_the_value_it_holds() {
        let root = Value::from(orders(ORDERS).root());
        let first = root.index(0).expect("a first record");
        let owned = record(&[
            ("order_id", Value::Int(10241)),
            ("customer", record(&[("tier", text("gold"))])),
            ("tags", list(&[text("gift")])),
            ("total", Value::Float(52.0)),
        ]);
        let fields: Vec<bool> = owned
            .entries()
            .iter()
            .map(|(name, value)| first.field(name).as_ref() == Some(value))
            .collect();

        assert_eq!(
            (
                fields,
                first == owned,
                hash_of(&first) == hash_of(&owned),
                root.index(1) == Some(first.clone()),
                first.field("tags") == Some(list(&[text("toy")])),
            ),
            (vec![true; 4], true, true, false, false),
        );
    }

    #[test]
    fn paths_name_the_origin() {
        let root = orders(ORDERS).root();
        let first = root.at(0).expect("a first record");
        let nodes = [
            Some(root.clone()),
            first
                .child("customer")
                .and_then(|customer| customer.child("tier")),
            first.child("tags").and_then(|tags| tags.at(0)),
            root.at(-1).and_then(|second| second.child("odd key")),
        ];

        assert_eq!(
            nodes.map(|node| node.map(|node| node.path())),
            [
                Some("$".to_string()),
                Some("$[0].customer.tier".to_string()),
                Some("$[0].tags[0]".to_string()),
                Some("$[1].`odd key`".to_string()),
            ],
        );
    }

    #[test]
    fn children_keep_their_origin() {
        let order_id = Value::from(orders(ORDERS).root())
            .index(1)
            .and_then(|record| record.field("order_id"));

        assert_eq!(
            order_id.as_ref().and_then(Value::origin).map(NodeRef::path),
            Some("$[1].order_id".to_string()),
        );
    }

    #[test]
    fn text_keeps_the_source_spelling() {
        let total = Value::from(orders(ORDERS).root())
            .index(0)
            .and_then(|record| record.field("total"))
            .expect("a total");

        assert_eq!(
            (
                total.scalar(),
                total.origin().map(NodeRef::text),
                total.to_string()
            ),
            (
                Some(Scalar::Float(52.0)),
                Some("52.00"),
                "52.00".to_string()
            ),
        );
    }

    #[test]
    fn line_spans_leave_out_their_breaks() {
        let text = "[1,\r\n 2,\n\n 3]\n";
        let doc = json::read("t.json", Arc::from(text), Dialect::Json);
        let lines: Vec<Option<&str>> = (0..6)
            .map(|line| doc.line_span(line).map(|span| &text[span]))
            .collect();

        assert_eq!(
            (doc.line_count(), lines),
            (
                4,
                vec![None, Some("[1,"), Some(" 2,"), Some(""), Some(" 3]"), None]
            ),
        );
    }

    #[test]
    fn a_text_with_no_final_break_counts_its_last_line() {
        let text = "[1,\n 2]";
        let doc = json::read("t.json", Arc::from(text), Dialect::Json);
        assert_eq!(
            (doc.line_count(), doc.line_span(2).map(|span| &text[span])),
            (2, Some(" 2]"))
        );
    }

    #[test]
    fn lines_count_from_one() {
        let doc = orders(
            "[{\"order_id\": 10241, \"customer\": {\"tier\": \"gold\"}, \"tags\": [\"gift\"], \
             \"total\": 52.00},\n {\"order_id\": 10242,\n  \"odd key\": null}]",
        );
        let root = doc.root();
        let second = root.at(1).expect("a second record");
        let nodes = [
            Some(root.clone()),
            root.at(0),
            Some(second.clone()),
            second.child("order_id"),
            second.child("odd key"),
        ];

        assert_eq!(
            nodes.map(|node| node.map(|node| node.line())),
            [Some(1), Some(1), Some(2), Some(2), Some(3)],
        );
    }

    #[test]
    fn records_are_the_marked_nodes() {
        let doc = orders(ORDERS);
        let paths: Vec<String> = doc.records().map(|record| record.path()).collect();

        assert_eq!(
            (doc.name(), doc.record_count(), paths),
            (
                "orders.json",
                2,
                vec!["$[0]".to_string(), "$[1]".to_string()]
            ),
        );
    }

    #[test]
    fn a_tagged_node_reads_through_its_payload() {
        let text = "(shadow: Drop(8, 24))";
        let mut b = Build::new("theme.ron", text);
        b.open(None, "(");
        b.span("shadow");
        let start = b.span("Drop").start;
        b.builder.open_tagged(Some("shadow"), start, "Drop");
        let start = b.span("(").start;
        b.builder.open_list(None, start);
        b.scalar(None, "8", Scalar::Int(8));
        b.scalar(None, "24", Scalar::Int(24));
        b.close(")");
        b.builder.close(b.at);
        b.close(")");
        let shadow = Value::from(b.builder.finish().root())
            .field("shadow")
            .expect("a shadow");
        let drop = |blur: i64| {
            Value::Tagged(Arc::new(Tagged {
                tag: Arc::from("Drop"),
                payload: Some(list(&[Value::Int(8), Value::Int(blur)])),
            }))
        };
        let second = shadow.index(1);

        assert_eq!(
            (
                shadow == drop(24),
                shadow == drop(25),
                hash_of(&shadow) == hash_of(&drop(24)),
                shadow.to_string(),
                second.as_ref().and_then(Value::origin).map(NodeRef::path),
            ),
            (
                true,
                false,
                true,
                "Drop(8, 24)".to_string(),
                Some("$.shadow[1]".to_string())
            ),
        );
    }

    #[test]
    fn an_empty_builder_finishes_with_a_null_root() {
        let doc = DocBuilder::new("empty.json", Arc::from("")).finish();

        assert_eq!(
            (doc.root().kind(), doc.root().path(), doc.record_count()),
            (Kind::Null, "$".to_string(), 0)
        );
    }

    /// A token that is empty, or that starts before the last one ends, is
    /// dropped, so the tokens never overlap.
    #[test]
    fn a_builder_drops_a_token_out_of_order() {
        let mut builder = DocBuilder::new("t.json", Arc::from("abcdef"));
        for span in [0..2, 1..3, 2..2, 2..4, 3..6] {
            builder.token(TokenKind::Punct, span);
        }
        let doc = builder.finish();

        assert_eq!(
            doc.tokens_in(0..6)
                .iter()
                .map(Token::span)
                .collect::<Vec<_>>(),
            [0..2, 2..4]
        );
    }

    /// A document read anew is at revision 0. Marking a shared document
    /// leaves the other holder's revision as it was, and marking a document
    /// at its own revision keeps the same document.
    #[test]
    fn a_revision_marks_a_copy_of_a_shared_document() {
        let doc = DocBuilder::new("t.json", Arc::from("")).finish();
        let marked = Arc::clone(&doc).at_revision(3);
        let again = Arc::clone(&marked).at_revision(3);

        assert_eq!(
            (
                doc.revision(),
                marked.revision(),
                Arc::ptr_eq(&again, &marked)
            ),
            (0, 3, true)
        );
    }

    #[test]
    fn a_node_knows_its_key_position_and_parent() {
        let first = orders(ORDERS).root().at(0).expect("a first record");
        let total = first.child("total").expect("a total");
        let tier = first
            .child("customer")
            .and_then(|customer| customer.child("tier"))
            .expect("a tier");

        assert_eq!(
            (
                total.key(),
                total.position(),
                total.parent().map(|parent| parent.path()),
                tier.len(),
                first.key(),
            ),
            (Some("total"), 3, Some("$[0]".to_string()), Some(4), None),
        );
    }

    /// A node of an equal value, and the node at the same place of an equal
    /// document, are other nodes.
    #[test]
    fn a_node_equals_itself_alone() {
        let [doc, twin] =
            ["a.json", "a.json"].map(|name| json::read(name, Arc::from("[1, 1]"), Dialect::Json));
        let first = doc.root().at(0);

        assert_eq!(
            [(&doc, 0), (&doc, 1), (&twin, 0)].map(|(doc, at)| doc.root().at(at) == first),
            [true, false, false],
        );
    }

    #[test]
    fn a_record_node_reads_its_last_duplicate_field() {
        let text = "{\"a\": 1, \"a\": 2}";
        let mut b = Build::new("twice.json", text);
        b.open(None, "{");
        b.scalar(Some("a"), "1", Scalar::Int(1));
        b.scalar(Some("a"), "2", Scalar::Int(2));
        b.close("}");
        let field = b.builder.finish().root().child("a");

        assert_eq!(
            field.map(|field| field.text().to_string()),
            Some("2".to_string())
        );
    }

    #[test]
    fn an_error_inside_a_character_counts_from_its_start() {
        assert_eq!(
            DocError::at("x\n\u{e9}y", 3, "here"),
            DocError {
                line: 2,
                column: 1,
                message: "here".to_string(),
            },
        );
    }

    /// The cell of the first byte of each of `needles` in `text`, read as a
    /// CSV file with a header.
    fn cells_at(text: &str, needles: &[&str]) -> Vec<Option<(usize, usize)>> {
        let doc =
            csv::parse("t.csv", Arc::from(text), CsvOptions::default()).expect("the csv reads");
        needles
            .iter()
            .map(|needle| doc.cell_at(text.find(needle).expect("a needle of the text")))
            .collect()
    }

    /// The line break after `2`, the first byte of `\n3`, belongs to the last
    /// field of the record before it, and the header's `b` to the first record.
    #[test]
    fn a_byte_maps_to_its_record_and_field() {
        assert_eq!(
            cells_at("a,b\n1,2\n3,4\n", &["1", "2", "4", "\n3", "b"]),
            [
                Some((0, 0)),
                Some((0, 1)),
                Some((1, 1)),
                Some((0, 1)),
                Some((0, 1))
            ],
        );
    }

    #[test]
    fn a_doc_with_no_record_has_no_cell() {
        assert_eq!(cells_at("a,b\n", &["a", "b"]), [None, None]);
    }

    /// The third column has no header cell, so each header byte stays under
    /// the header cell that holds it.
    #[test]
    fn a_header_byte_skips_the_columns_a_long_row_added() {
        assert_eq!(
            cells_at("a,b\n1,2,3\n", &["a", "b"]),
            [Some((0, 0)), Some((0, 1))],
        );
    }

    fn read(text: &str) -> Arc<Doc> {
        json::read("t.json", Arc::from(text), Dialect::Json)
    }

    /// Each node under each record of `doc` in text order, as its id, its span, its
    /// line, and its path.
    pub(crate) fn places(doc: &Arc<Doc>) -> Vec<(NodeId, Range<usize>, u32, String)> {
        let mut places = Vec::new();
        let mut unread: Vec<NodeRef> = doc.records().collect();
        unread.reverse();
        while let Some(node) = unread.pop() {
            places.push((node.id(), node.span(), node.line(), node.path()));
            unread.extend(node.children().into_iter().rev());
        }
        places
    }

    /// The node of `doc` whose [`NodeRef::path`] is `path`.
    fn node_of(doc: &Arc<Doc>, path: &str) -> NodeRef {
        (0..)
            .map_while(|id| doc.get(NodeId(id)))
            .find(|node| node.path() == path)
            .expect("a node at the path")
    }

    /// An alias reads as a copy of its anchor's value, each node of it
    /// aliased, its top at the alias and the rest where their originals
    /// stand. An anchor that is unknown, still open, or over 10,000 nodes
    /// reads as a null.
    #[test]
    fn an_alias_copies_what_its_anchor_holds() {
        let read = |count: usize| {
            let mut builder = DocBuilder::new("t.yaml", Arc::from("[&a [0], *a, &b [*b], *c]"));
            builder.open_list(None, 0);
            let a = builder.open_list(None, 4);
            builder.anchor(a, "a");
            for _ in 0..count {
                builder.scalar(None, 5..6, Scalar::Int(0));
            }
            builder.close(7);
            builder.alias(None, 9..11, "a");
            let b = builder.open_list(None, 16);
            builder.anchor(b, "b");
            builder.alias(None, 17..19, "b");
            builder.close(20);
            builder.alias(None, 22..24, "c");
            builder.close(25);
            builder.finish()
        };
        let (small, big) = (read(2), read(10_000));
        let alias = |doc: &Arc<Doc>, path| {
            let node = node_of(doc, path);
            let alias = node.alias().map(str::to_string);
            (
                node.kind(),
                node.len(),
                node.span(),
                node.form(),
                alias,
                node.aliased(),
            )
        };
        let through = |name: &str| Some(name.to_string());

        assert_eq!(
            [
                alias(&small, "$[1]"),
                alias(&small, "$[1][1]"),
                alias(&small, "$[2][0]"),
                alias(&small, "$[3]"),
                alias(&big, "$[1]"),
            ],
            [
                (Kind::List, Some(2), 9..11, Form::Alias, through("a"), true),
                (Kind::Int, None, 5..6, Form::Plain, None, true),
                (Kind::Null, None, 17..19, Form::Alias, through("b"), false),
                (Kind::Null, None, 22..24, Form::Alias, through("c"), false),
                (Kind::Null, None, 9..11, Form::Alias, through("a"), false),
            ],
        );
        assert_eq!(
            (
                node_of(&small, "$[0]").anchor(),
                node_of(&small, "$[1]").anchor()
            ),
            (Some("a"), None),
        );
    }

    /// A value, a key, a comma, and a record's `{` read their entry's node,
    /// and the line breaks after `[` and after a record's comma, and the end
    /// of the text, the root. The end of a text whose last record ends there
    /// reads that record. A root object with one key has one record and one
    /// child, and reads down through the child.
    #[test]
    fn an_offset_reads_the_deepest_node_and_its_path() {
        let text = fixtures::ORDERS;
        let doc = read(text);
        let at = |needle: &str| text.find(needle).expect("a needle of the text");
        let lines = "{\"a\": 1}\n{\"b\": 2}";
        let one_key = "{\"a\": {\"b\": 1}}";

        assert_eq!(
            [
                doc.path_at(at("\"refunded\"")),
                doc.path_at(at("\"tier\"")),
                doc.path_at(at("52.00},") + "52.00}".len()),
                doc.path_at(at("{\"order_id\": 10242")),
                doc.path_at(1),
                doc.path_at(at("52.00},") + "52.00},".len()),
                doc.path_at(text.len()),
                json::read("t.ndjson", Arc::from(lines), Dialect::Ndjson).path_at(lines.len()),
                read(one_key).path_at(one_key.find('1').expect("the 1")),
            ],
            [
                "$[1].status",
                "$[0].customer.tier",
                "$[0]",
                "$[1]",
                "$",
                "$",
                "$",
                "$[1]",
                "$.a.b"
            ],
        );
    }

    /// A key that is no plain name goes in backticks, as do `null` and a
    /// built-in function's name as the first key, but not `in` or a function's
    /// name after it. A path from a list record starts with `this`.
    #[test]
    fn a_record_path_widens_its_indexes() {
        let orders = read(fixtures::ORDERS);
        let ci = read(fixtures::CI);
        let odd = read(
            r#"[{"null": {"in": {"odd key": 1}}}, [[2]],
                {"count": 1, "text": {"lower": 2, "len": 3}}]"#,
        );
        let record_path = |doc: &Arc<Doc>, path: &str| node_of(doc, path).record_path();

        assert_eq!(
            [
                record_path(&orders, "$[0].customer.tier"),
                record_path(&orders, "$[0].items[1].sku"),
                record_path(&orders, "$[0]"),
                record_path(&orders, "$"),
                record_path(&ci, "$.jobs.test.timeout"),
                record_path(&odd, "$[0].null.in.`odd key`"),
                record_path(&odd, "$[1][0][0]"),
                record_path(&odd, "$[2].count"),
                record_path(&odd, "$[2].text.lower"),
                record_path(&odd, "$[2].text.len"),
            ],
            [
                Some("customer.tier".to_string()),
                Some("items[*].sku".to_string()),
                None,
                None,
                Some("jobs.test.timeout".to_string()),
                Some("`null`.in.`odd key`".to_string()),
                Some("this[*][*]".to_string()),
                Some("`count`".to_string()),
                Some("`text`.lower".to_string()),
                Some("text.len".to_string()),
            ],
        );
    }

    /// `[]` holds one node, so the id of the first order, the second node of
    /// the orders, is past its nodes.
    #[test]
    fn a_node_reads_back_by_its_id() {
        let orders = read(fixtures::ORDERS);
        let first = orders.record(0).expect("a first order");

        assert_eq!(
            (
                orders.get(first.id()).map(|node| node.path()),
                read("[]").get(first.id()).map(|node| node.path()),
            ),
            (Some("$[0]".to_string()), None),
        );
    }
}
