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

use crate::{
    app::Stoat,
    buffer::{BufferId, SharedBuffer, TextBufferSnapshot},
    data_view::{self, DataFormat, Presentation},
    data_yaml,
    display_map::{BufferSemanticTokens, HighlightStyleInterner, syntax_theme::SyntaxStyles},
    editor_state::{EditorId, EditorState},
    lsp::{pending::Pending, semantic_tokens},
    table::{self, SourceFormat, TABLE_RUN_DEBOUNCE},
    workspace::Workspace,
};
use slotmap::SlotMap;
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::Arc,
};
use stoat_config::DataOpen;
use stoat_kit::{
    doc::{Doc, DocError, problem::Level, token::TokenKind},
    value::Kind,
};
use stoat_language::LanguageRegistry;
use stoat_scheduler::Executor;
use tokio::sync::Notify;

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
    /// a list at the root or `struct Theme` for a named RON struct.
    pub shape: String,
    /// Whether the buffer refuses edits, as a gzip file's decompressed text
    /// does.
    pub read_only: bool,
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
    /// Whether an editor showed the buffer in Data View at the last pump.
    shown: bool,
    /// The parse that is out, which answers with the version it parsed.
    job: Pending<(u64, Result<Parsed, DocError>)>,
    /// The wait for the text to hold still before the next parse starts.
    debounce: Pending<()>,
    /// The version the last parse started from or the debounce waits for,
    /// `None` until the first parse starts.
    wanted: Option<u64>,
}

/// A document a parse read, with the token channel of its text and its facts.
struct Parsed {
    doc: Arc<Doc>,
    channel: BufferSemanticTokens,
    facts: ParseFacts,
}

/// How a buffer's text parses into a document, its colors, and its facts.
struct Reader<'a> {
    path: &'a Path,
    format: SourceFormat,
    /// Whether the buffer refuses edits.
    read_only: bool,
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
    /// A list at the root reads its records, such as `1,200 records`. Any
    /// other root reads the first fact of the shape a table's status row
    /// gives it, such as `struct Theme` or `1 object`.
    fn of(doc: &Arc<Doc>, format: SourceFormat, read_only: bool) -> ParseFacts {
        let count = |level: Level| {
            doc.problems()
                .iter()
                .filter(|problem| problem.level == level)
                .count()
        };
        let shape = match doc.root().kind() {
            Kind::List => table::counted(doc.record_count(), "record"),
            _ => {
                let facts = table::facts(format, doc);
                facts
                    .split(" \u{b7} ")
                    .next()
                    .unwrap_or_default()
                    .to_string()
            },
        };
        ParseFacts {
            format: data_format(format),
            errors: count(Level::Error),
            warnings: count(Level::Warning),
            shape,
            read_only,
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
    /// A parse that read the text replaces the document, its channel, and its
    /// facts, and one that failed leaves all three in place.
    fn land(&mut self, redraw: &Arc<Notify>) -> bool {
        let Some((version, parsed)) = self.job.poll(redraw) else {
            return false;
        };
        if let Ok(Parsed {
            doc,
            channel,
            facts,
        }) = parsed
        {
            self.doc = Some((version, doc));
            self.channel = Some(channel);
            self.facts = Some(Arc::new(facts));
        }
        true
    }

    /// Starts the parse the text of `source` wants, answering whether one
    /// started.
    ///
    /// The first parse starts at once. A later one waits for the text to hold
    /// still for [`TABLE_RUN_DEBOUNCE`], and only one parse is out at a time.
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
        if self.wanted != Some(version) {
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
    /// a write computed over it records the text it read. Its channel is
    /// anchored in that same text, so the colors land on their tokens however
    /// the buffer moved since.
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
        let (format, read_only) = (reader.format, reader.read_only);
        let yaml = data_yaml::grammar(reader.languages);
        let styles = reader.styles.clone();

        let parse = executor.spawn_blocking(move || {
            let text = Arc::from(snapshot.visible_text.to_string());
            let parsed = table::read_doc(&name, text, format, yaml.as_deref()).map(|doc| {
                let doc = doc.at_revision(version);
                let channel = channel(&doc, &snapshot, &styles);
                let facts = ParseFacts::of(&doc, format, read_only);
                Parsed {
                    doc,
                    channel,
                    facts,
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
/// Answers whether a parse started or landed, so a caller that drives the
/// pumps to rest runs a started parse to its landing.
pub fn pump(stoat: &mut Stoat) -> bool {
    let Stoat {
        workspaces,
        active_workspace,
        executor,
        redraw_notify,
        settings,
        language_registry,
        syntax_styles,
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
    ws.structured
        .entries
        .retain(|buffer, _| read.contains_key(buffer));

    let mut moved = false;
    for (buffer, Read { format, shown }) in read {
        let (Some(source), Some(path)) = (ws.buffers.get(buffer), ws.buffers.path_for(buffer))
        else {
            continue;
        };
        let reader = Reader {
            path,
            format,
            read_only: ws.buffers.read_only(buffer).is_some(),
            languages: language_registry,
            styles: syntax_styles,
        };
        let entry = ws.structured.entries.entry(buffer).or_default();
        let landed = entry.land(redraw_notify);
        let started = entry.advance(&source, &reader, executor, redraw_notify);
        moved |= landed || started;
        if landed {
            note(&mut ws.editors, buffer, entry.facts.as_ref());
        }

        let turned = shown && !entry.shown;
        entry.shown = shown;
        if let Some(channel) = entry.colors().filter(|_| landed || turned) {
            install(&mut ws.editors, buffer, channel);
        }
    }

    for buffer in left {
        if let Some(tokens) = ws.buffers.tokens_for(buffer) {
            install(&mut ws.editors, buffer, tokens);
        }
    }
    for buffer in gone {
        note(&mut ws.editors, buffer, None);
    }
    moved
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
        let Some(format) = ws.buffers.path_for(buffer).and_then(table::source_format) else {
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
    use super::{ParseFacts, data_format, stem};
    use crate::{
        data_view::DataFormat,
        display_map::syntax_theme,
        table::{self, SourceFormat},
    };
    use std::sync::Arc;
    use stoat_kit::doc::token::TokenKind;

    /// The facts count a document's errors and warnings apart, and read a
    /// list root's records, a named RON struct's name, and any other root as
    /// one object.
    #[test]
    fn the_facts_count_problems_by_level_and_read_the_shape() {
        let facts = |format, text: &str| {
            let doc = table::read_doc("a", Arc::from(text), format, None).expect("the text reads");
            ParseFacts::of(&doc, format, false)
        };
        let read = |format, errors, warnings, shape: &str| ParseFacts {
            format,
            errors,
            warnings,
            shape: shape.to_string(),
            read_only: false,
        };

        assert_eq!(
            [
                facts(SourceFormat::Json, "[{\"a\": 1}, {\"a\": 2}, {\"a\": 3}]"),
                facts(SourceFormat::Json, "// a\n{\"a\": [1,],}"),
                facts(SourceFormat::Ron, "Theme(name: \"a\", dark: true)"),
                facts(SourceFormat::Ndjson, "{\"a\": 1}\n{\"a\": 2}\n"),
            ],
            [
                read(DataFormat::Json, 0, 0, "3 records"),
                read(DataFormat::Json, 2, 1, "1 object"),
                read(DataFormat::Ron, 0, 0, "struct Theme"),
                read(DataFormat::Ndjson, 0, 0, "2 records"),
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
}
