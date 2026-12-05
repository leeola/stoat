use crate::{grammar, highlight_map::HighlightMap, indent::IndentQueries};
use std::{
    path::Path,
    sync::{Arc, Mutex, OnceLock},
};
use stoat_text::auto_pairs::DEFAULT_PAIRS;
use tree_sitter::{CaptureQuantifier, Language as TsLanguage, Query};

pub struct Language {
    pub name: &'static str,
    pub extensions: &'static [&'static str],
    /// File names that select this language whole, such as `.bashrc`, for
    /// files that carry no extension.
    ///
    /// A name matches a path's whole file name, case-sensitively, ahead of its
    /// extension. The tools that read these files find them by their exact
    /// spelling, so `pkgbuild` is not a `PKGBUILD`.
    pub file_names: &'static [&'static str],
    /// Interpreter names that select this language from a script's shebang,
    /// such as `bash` in `#!/usr/bin/env bash`.
    ///
    /// Only a file that its name leaves without a language reads its shebang,
    /// through [`LanguageRegistry::for_file`].
    pub shebangs: &'static [&'static str],
    pub grammar: TsLanguage,
    /// The query every paint reads, compiled on first use through
    /// [`Self::highlight_query`].
    highlight: HighlightQuery,
    /// Theme-resolved capture index -> [`crate::HighlightId`] table. Mutable
    /// so the host can rebuild it when the active theme changes via
    /// [`Language::set_highlight_map`]. Defaults to an empty map
    /// (every lookup returns [`crate::HighlightId::DEFAULT`]) until the host
    /// installs one. The host's `parse_buffer_step` calls
    /// `id_for_highlight(span.id)` to look up the rendered style;
    /// spans whose id is `DEFAULT` are rendered without a foreground.
    pub highlight_map: Mutex<HighlightMap>,
    /// Inner languages parsed inside specific node kinds of this grammar.
    /// Markdown injects the markdown-inline grammar inside `inline` nodes and
    /// resolves fenced code blocks to their info-string language. Rust injects
    /// markdown inside `doc_comment` nodes.
    pub injections: Vec<LanguageInjection>,
    /// The query that captures injection host nodes by kind, built from
    /// [`Self::injections`] on first use through [`Self::injection_query`].
    injection: OnceLock<Option<Query>>,
    /// The action-driven queries, compiled the first time one is asked for.
    ///
    /// None of these is read to paint a frame, and each costs tens of
    /// milliseconds to compile, so a session that never runs a bracket motion
    /// never pays for `brackets.scm`.
    ///
    /// Every language of this name in the process shares them, so each query
    /// compiles once per process rather than once per registry.
    aux: &'static AuxQueries,
    /// Line-comment markers for languages that have them, ordered with the
    /// toggle token first (e.g. `["//", "///", "//!"]` for rust, `["#"]` for
    /// toml). Empty for languages without line comments (e.g. JSON, markdown).
    ///
    /// The first entry is the one the `ToggleComments` action inserts and
    /// removes, so a language whose extra tokens carry meaning (rust doc
    /// comments) still toggles with the plain marker.
    ///
    /// Continuing a comment onto a new line instead picks the longest entry
    /// matching the line, which is what keeps `/// x` continuing as `///`
    /// rather than degrading to the `//` that also matches it.
    pub line_comments: &'static [&'static str],
    /// The brackets and quotes insert mode pairs, as `(open, close)`.
    ///
    /// Every bundled language takes [`DEFAULT_PAIRS`], the set common to
    /// bracket syntax everywhere. The table is per-language because the right
    /// answer differs by syntax. A language whose apostrophe marks a lifetime
    /// rather than a string wants it dropped from the set.
    pub pairs: &'static [(char, char)],
    /// The pair that opens and closes a block comment, for languages that have
    /// one.
    ///
    /// A language with no line comments has this as its only way to comment,
    /// which is what lets `ToggleComments` work in JSON at all. A language with
    /// both prefers the line tokens, since commenting whole lines one by one is
    /// what a toggle over line ranges means.
    ///
    /// One pair, where a language defines several. The extras are alternate
    /// spellings of the same construct, so recognizing the plain pair covers
    /// what a toggle writes and reads back.
    pub block_comments: Option<(&'static str, &'static str)>,
    /// Languages a fenced code block's info string may resolve to, for a
    /// grammar carrying an [`InjectionInner::Fence`] injection. Late-bound: the
    /// registry fills it after every language exists, since a fence host (e.g.
    /// markdown) may need to resolve to a language that already holds it (e.g.
    /// rust, which injects markdown into doc comments). Empty for grammars with
    /// no fence injection.
    pub fence_candidates: OnceLock<Vec<Arc<Language>>>,
}

/// The queries no frame needs, held as source until something asks.
///
/// Each is compiled at most once, on first access. A source that does not match
/// the bundled grammar compiles to nothing and stays that way, which is the
/// best-effort contract every reader already tolerates.
#[derive(Default)]
struct AuxQueries {
    brackets: LazyQuery,
    indents: LazyQuery,
    /// The indents query split by where a new line's indent starts walking the
    /// tree, built the first time a new line asks.
    indent_split: OnceLock<Option<IndentQueries>>,
    textobjects: LazyQuery,
    /// The textobjects query split into one query per kind of object, each
    /// with the kind's name, built the first time a kind is asked for.
    textobject_kinds: OnceLock<Vec<(String, Query)>>,
    outline: LazyQuery,
    tags: LazyQuery,
}

impl AuxQueries {
    /// The queries of the language called `name`, shared by every registry in
    /// the process.
    ///
    /// A query compiles from static source against a static grammar, so every
    /// language of one name compiles the same queries. Each editor builds its
    /// own registry, and a test process builds one for each editor that a test
    /// opens. Shared queries compile once per process instead.
    ///
    /// The first call for a name builds the set with `build`, and later calls
    /// for that name hand back the same set. Each bundled language always pairs
    /// its name with the same sources, which is what makes the name a key.
    fn shared(name: &'static str, build: impl FnOnce() -> AuxQueries) -> &'static AuxQueries {
        static SHARED: Mutex<Vec<(&'static str, &'static AuxQueries)>> = Mutex::new(Vec::new());

        let mut shared = SHARED.lock().expect("shared aux queries poisoned");
        if let Some((_, queries)) = shared.iter().find(|(known, _)| *known == name) {
            return queries;
        }

        let queries: &'static AuxQueries = Box::leak(Box::new(build()));
        shared.push((name, queries));
        queries
    }

    fn new(
        brackets: Option<&'static str>,
        indents: Option<&'static str>,
        textobjects: Option<&'static str>,
        outline: Option<&'static str>,
        tags: Option<&'static str>,
    ) -> AuxQueries {
        AuxQueries {
            brackets: LazyQuery::new(brackets),
            indents: LazyQuery::new(indents),
            indent_split: OnceLock::new(),
            textobjects: LazyQuery::new(textobjects),
            textobject_kinds: OnceLock::new(),
            outline: LazyQuery::new(outline),
            tags: LazyQuery::new(tags),
        }
    }

    /// The indents query split by where a new line's indent starts walking the
    /// tree, built on the first call.
    fn split_indents(&self, grammar: &TsLanguage) -> Option<&IndentQueries> {
        self.indent_split
            .get_or_init(|| {
                let query = self.indents.get(grammar)?;
                Some(IndentQueries::split(grammar, query, self.indents.src?))
            })
            .as_ref()
    }

    /// The textobjects query split into one query per kind of object, built for
    /// every kind on the first call.
    fn split_textobjects(&self, grammar: &TsLanguage) -> &[(String, Query)] {
        self.textobject_kinds.get_or_init(|| {
            match (self.textobjects.get(grammar), self.textobjects.src) {
                (Some(query), Some(src)) => split_by_kind(grammar, query, src),
                _ => Vec::new(),
            }
        })
    }

    /// Compiles every query in the set that has not compiled yet.
    fn warm(&self, grammar: &TsLanguage) {
        self.brackets.get(grammar);
        self.split_indents(grammar);
        self.split_textobjects(grammar);
        self.outline.get(grammar);
        self.tags.get(grammar);
    }
}

/// One optional query, compiled from its source the first time it is read.
#[derive(Default)]
struct LazyQuery {
    /// `None` for a grammar that ships no such file, which compiles to nothing
    /// without being asked.
    src: Option<&'static str>,
    compiled: OnceLock<Option<Query>>,
}

impl LazyQuery {
    fn new(src: Option<&'static str>) -> LazyQuery {
        LazyQuery {
            src,
            compiled: OnceLock::new(),
        }
    }

    /// The compiled query, compiling it on the first call.
    ///
    /// A source that fails against the bundled grammar yields nothing and is
    /// not retried. These are optional files that may lag a grammar bump, so
    /// dropping one is better than failing the build over it, and every reader
    /// already handles their absence.
    fn get(&self, grammar: &TsLanguage) -> Option<&Query> {
        self.compiled
            .get_or_init(|| self.src.and_then(|src| Query::new(grammar, src).ok()))
            .as_ref()
    }
}

/// The highlight query, compiled from its source the first time it is read.
///
/// Unlike a [`LazyQuery`], every language ships one and every paint reads it.
/// A source that fails against the bundled grammar is a build defect, so it
/// panics rather than compiling to nothing.
struct HighlightQuery {
    src: &'static str,
    compiled: OnceLock<Query>,
}

impl HighlightQuery {
    fn new(src: &'static str) -> HighlightQuery {
        HighlightQuery {
            src,
            compiled: OnceLock::new(),
        }
    }

    /// The compiled query, compiling it on the first call.
    fn get(&self, name: &str, grammar: &TsLanguage) -> &Query {
        self.compiled.get_or_init(|| {
            Query::new(grammar, self.src)
                .unwrap_or_else(|e| panic!("highlight query for {name} failed to compile: {e}"))
        })
    }
}

impl Language {
    /// Compiles every query an editor action reads, ahead of the first action
    /// that reads one.
    ///
    /// Each of these queries compiles on its first read, on the reading
    /// thread. Without a warm-up, the first Enter, bracket motion, or
    /// textobject press in a language pays that compile on the thread that
    /// handles the key.
    ///
    /// Blocks the calling thread for the compiles, which for rust add up to
    /// tens of milliseconds, so call it on a pool thread. A read that arrives
    /// while a compile runs waits for that compile alone. Later calls return
    /// at once.
    pub fn warm_queries(&self) {
        self.aux.warm(&self.grammar);
    }

    /// Bracket-pair query loaded from `brackets.scm`. Captures `@open` and
    /// `@close` for matched bracket-like tokens, driving the editor's
    /// match-brackets motion through [`crate::matching_bracket`]. `None` for
    /// grammars that ship no `brackets.scm`.
    ///
    /// Compiled on the first call, which costs tens of milliseconds.
    pub fn bracket_query(&self) -> Option<&Query> {
        self.aux.brackets.get(&self.grammar)
    }

    /// Indent query loaded from `indents.scm`. Captures `@indent` and `@end`
    /// markers for grammar-driven auto-indentation. Compiled on the first call.
    pub fn indent_query(&self) -> Option<&Query> {
        self.aux.indents.get(&self.grammar)
    }

    /// [`Self::indent_query`] split by where a new line's indent starts walking
    /// the tree, which [`crate::newline_indent`] reads. Built on the first call.
    ///
    /// `None` for grammars that ship no `indents.scm`.
    pub fn newline_indent_queries(&self) -> Option<&IndentQueries> {
        self.aux.split_indents(&self.grammar)
    }

    /// Textobjects query loaded from `textobjects.scm`. Captures
    /// `@function.around` / `@function.inside`, `@class.around` /
    /// `@class.inside`, `@parameter.around` / `@parameter.inside`,
    /// `@comment.around` / `@comment.inside`, plus auxiliaries (`@entry`,
    /// `@test`) used by `select_textobject_around` and
    /// `select_textobject_inner`. `None` for languages without structural
    /// textobjects (json, markdown).
    ///
    /// Compiled on the first call.
    pub fn textobjects_query(&self) -> Option<&Query> {
        self.aux.textobjects.get(&self.grammar)
    }

    /// The part of [`Self::textobjects_query`] whose patterns capture the kind
    /// of object `capture_name` names, compiled on the first call.
    ///
    /// A press asks for one kind of object. The whole query also runs every
    /// other kind's patterns, and a pattern not rooted at one node, such as
    /// rust's `#[test]` sequence, walks the enclosing list whatever byte
    /// window the cursor sets. In a large test module that costs a press tens
    /// of milliseconds.
    ///
    /// The kind is the capture name up to its first `.`, and a capture that
    /// starts with `_` is a pattern's helper rather than a kind. The split is
    /// into queries of their own because the full query is shared by every
    /// reader, and disabling its patterns changes what the others see.
    ///
    /// `None` when the language has no textobjects query or no pattern
    /// captures `capture_name`.
    pub fn textobject_query_for(&self, capture_name: &str) -> Option<&Query> {
        let kind = capture_kind(capture_name);
        self.aux
            .split_textobjects(&self.grammar)
            .iter()
            .find(|(name, _)| name == kind)
            .map(|(_, query)| query)
            .filter(|query| query.capture_index_for_name(capture_name).is_some())
    }

    /// Outline query loaded from `outline.scm`. Captures `@item` (a
    /// definition's full range), `@name` (its identifier), `@context` (keyword
    /// and modifier tokens), and `@annotation` (attributes, doc comments) for
    /// the symbols a file defines. `None` for languages without an
    /// `outline.scm` (e.g. toml).
    ///
    /// Compiled on the first call.
    pub fn outline_query(&self) -> Option<&Query> {
        self.aux.outline.get(&self.grammar)
    }

    /// Tags query loaded from `tags.scm`. Captures `@reference.call` at each
    /// call site (free functions, method calls, and macro invocations) for
    /// building a call graph. `None` for languages without a `tags.scm` (only
    /// rust ships one).
    ///
    /// Compiled on the first call.
    pub fn tags_query(&self) -> Option<&Query> {
        self.aux.tags.get(&self.grammar)
    }

    /// The highlight query, compiled on the first call.
    ///
    /// Every paint reads it. The first call on a language from
    /// [`LanguageRegistry::deferred`] blocks for the compile, which takes tens
    /// of milliseconds against the rust grammar. [`LanguageRegistry::standard`]
    /// compiles it up front.
    ///
    /// Panics when the bundled source fails to compile against the grammar.
    pub fn highlight_query(&self) -> &Query {
        self.highlight.get(self.name, &self.grammar)
    }

    /// The query that captures injection host nodes by kind, built from
    /// [`Self::injections`] on the first call.
    ///
    /// The pattern at each index matches the host nodes of the injection at the
    /// same index of [`Self::injections`]. `None` for a language with no
    /// injections.
    pub fn injection_query(&self) -> Option<&Query> {
        self.injection
            .get_or_init(|| build_injection_query(self.name, &self.grammar, &self.injections))
            .as_ref()
    }

    /// Capture names from the highlight query, in capture-index order.
    /// Used by callers that want to build a [`HighlightMap`] against a
    /// host theme without having to crack open `highlight_query`.
    ///
    /// Compiles the highlight query on the first call, as
    /// [`Self::highlight_query`] does.
    pub fn highlight_capture_names(&self) -> &[&str] {
        self.highlight_query().capture_names()
    }

    /// Replace the cached theme-resolved [`HighlightMap`]. Call this
    /// from the host when the active theme changes. Cheap (just an
    /// `Arc` swap inside a `Mutex`); does not force a reparse.
    pub fn set_highlight_map(&self, map: HighlightMap) {
        *self.highlight_map.lock().expect("highlight map poisoned") = map;
    }

    /// Snapshot the current [`HighlightMap`].
    pub fn highlight_map(&self) -> HighlightMap {
        self.highlight_map
            .lock()
            .expect("highlight map poisoned")
            .clone()
    }
}

/// How a [`LanguageInjection`] resolves the language to parse a host range as.
pub enum InjectionInner {
    /// Parse each host node's byte range as the language `name` names.
    ///
    /// Named rather than held, and filled by the registry once every language
    /// exists, as [`Language::fence_candidates`] is. Holding it would mean a
    /// grammar could not be compiled until the one it injects had been, and
    /// that wait buys nothing. The injection query is built from host node
    /// kinds alone, and the inner language is not read until a parse descends
    /// into one.
    Fixed {
        name: &'static str,
        language: OnceLock<Arc<Language>>,
    },
    /// Parse each fenced code block's content as the language its info string
    /// names, resolved against the host language's `fence_candidates`. The
    /// injection's `host_node_kind` is ignored, since the query matches fenced
    /// blocks directly.
    Fence,
}

/// Pairs an inner-language rule with the host node kind it applies to.
///
/// The host parser produces a tree. For each node whose kind matches
/// `host_node_kind` the inner parser runs over its byte range. A
/// [`InjectionInner::Fence`] rule instead matches fenced code blocks and
/// resolves each fence's language from its info string.
pub struct LanguageInjection {
    pub host_node_kind: &'static str,
    pub inner: InjectionInner,
    /// How the host nodes divide into documents.
    ///
    /// Every injection naming one inner language must agree on this. A
    /// disagreement puts a merged layer over the same text as that language's
    /// own per-node ones.
    ///
    /// Ignored for [`InjectionInner::Fence`], where each fence is its own
    /// document by construction.
    pub grouping: InjectionGrouping,
}

/// How an injection's host nodes divide into documents to parse.
///
/// The choice trades a construct's reach against what one keystroke costs. A
/// document spanning several host nodes sees constructs that cross them, and
/// pays by reparsing whole whenever a host node is added or dropped, since no
/// incremental parse survives a change to its range set.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InjectionGrouping {
    /// Each host node is a complete document.
    ///
    /// A markdown paragraph's inline text is one. An edit reparses that node
    /// and leaves the rest of the file's layers alone.
    PerRange,
    /// Every host node in the file is one document.
    ///
    /// The general form for a language whose constructs run anywhere across
    /// its host nodes. One added host node reparses the file's whole layer,
    /// which is why a language whose documents have boundaries wants
    /// [`Self::CombinedBlocks`] instead.
    Combined,
    /// Each run of host nodes on consecutive rows is a document.
    ///
    /// A rust doc comment's fenced block opens on one `doc_comment` line and
    /// closes on another, so parsing each line alone never sees a fence. The
    /// run bounds how far those lines reach. Code between two doc comments
    /// ends one document and starts another, so a fence left open in one
    /// function's docs stops at the end of them.
    ///
    /// Adding a `///` line then reparses its own run rather than the file's
    /// every doc comment.
    CombinedBlocks,
}

impl InjectionGrouping {
    /// Whether host nodes parse together rather than one document each.
    pub(crate) fn is_combined(self) -> bool {
        !matches!(self, InjectionGrouping::PerRange)
    }
}

pub struct LanguageRegistry {
    languages: Vec<Arc<Language>>,
}

impl LanguageRegistry {
    /// The bundled languages, with the queries a paint reads compiled up front.
    ///
    /// Each language compiles on its own thread, so the wall clock is the
    /// slowest language rather than the sum. An editor reads every language's
    /// highlight capture names as soon as it builds the registry, and a registry
    /// from [`Self::deferred`] compiles them there one after another.
    pub fn standard() -> Self {
        let registry = Self::deferred();

        // No language waits on another. An injection query is built from host
        // node kinds alone, so each thread compiles its own language's two
        // queries and nothing else.
        std::thread::scope(|s| {
            for language in &registry.languages {
                s.spawn(|| {
                    language.highlight_query();
                    language.injection_query();
                });
            }
        });
        registry
    }

    /// The bundled languages, with every query left to compile on first use.
    ///
    /// A short-lived caller pays only for the queries it reads. A command-line
    /// diff runs once per changed file and parses with the grammar alone, so it
    /// reads none.
    pub fn deferred() -> Self {
        let registry = Self {
            languages: vec![
                Arc::new(make_rust()),
                Arc::new(make_json()),
                Arc::new(make_toml()),
                Arc::new(make_yaml()),
                Arc::new(make_ron()),
                Arc::new(make_csv()),
                Arc::new(make_bash()),
                Arc::new(make_fish()),
                Arc::new(make_git_commit()),
                Arc::new(make_markdown()),
                Arc::new(make_markdown_inline()),
            ],
        };

        // Both kinds of injection are wired now that every language exists,
        // which is the earliest either can be. A named injection would
        // otherwise force its host to wait for it, and a fence resolves its
        // info-string token against the whole set, which includes languages
        // that inject the fence host back (rust hosts markdown in its doc
        // comments, and markdown fences resolve to rust).
        for lang in &registry.languages {
            let mut hosts_fence = false;
            for injection in &lang.injections {
                match &injection.inner {
                    InjectionInner::Fixed { name, language } => {
                        if let Some(inner) = registry.by_name(name) {
                            let _ = language.set(inner);
                        }
                    },
                    InjectionInner::Fence => hosts_fence = true,
                }
            }
            if hosts_fence {
                let _ = lang.fence_candidates.set(registry.languages.clone());
            }
        }
        registry
    }

    fn by_name(&self, name: &str) -> Option<Arc<Language>> {
        self.languages.iter().find(|l| l.name == name).cloned()
    }

    /// The language a file's name selects, by its whole name or by its
    /// extension.
    ///
    /// A whole name that a language lists, such as `.bashrc`, selects that
    /// language ahead of any extension. A dotfile has no extension to match.
    ///
    /// A `.gz` suffix names a compression, not a language, so the extension
    /// under it decides, and `main.rs.gz` reads as Rust. Only one `.gz` layer
    /// is looked through, so `a.gz` and `a.rs.gz.gz` select nothing.
    pub fn for_path(&self, path: &Path) -> Option<Arc<Language>> {
        if let Some(name) = path.file_name().and_then(|name| name.to_str())
            && let Some(lang) = self.languages.iter().find(|l| l.file_names.contains(&name))
        {
            return Some(lang.clone());
        }

        let ext = match path.extension()?.to_str()? {
            gz if gz.eq_ignore_ascii_case("gz") => {
                Path::new(path.file_stem()?).extension()?.to_str()?
            },
            ext => ext,
        };
        self.languages
            .iter()
            .find(|l| l.extensions.iter().any(|e| e.eq_ignore_ascii_case(ext)))
            .cloned()
    }

    /// The language a script's first line names as its interpreter, as in
    /// `#!/bin/sh` or `#!/usr/bin/env -S bash -e`.
    ///
    /// The interpreter is the last path component of the line's first word.
    /// When that is `env`, the first later word that is not a flag names the
    /// interpreter. A line that does not start with `#!` names none.
    pub fn for_shebang(&self, first_line: &str) -> Option<Arc<Language>> {
        let mut words = first_line.strip_prefix("#!")?.split_whitespace();
        let mut interpreter = words.next()?.rsplit('/').next()?;
        if interpreter == "env" {
            interpreter = words.find(|word| !word.starts_with('-'))?;
        }

        self.languages
            .iter()
            .find(|l| l.shebangs.contains(&interpreter))
            .cloned()
    }

    /// The language a file selects by its name, or else by the interpreter its
    /// first line names.
    ///
    /// The name decides first, so `main.rs` reads as Rust whatever its first
    /// line names.
    pub fn for_file(&self, path: &Path, first_line: &str) -> Option<Arc<Language>> {
        self.for_path(path).or_else(|| self.for_shebang(first_line))
    }

    pub fn languages(&self) -> &[Arc<Language>] {
        &self.languages
    }

    /// Resolve a fenced code block's info-string `token` to a registered
    /// language, matching its name or one extension case-insensitively.
    pub fn language_for_fence_token(&self, token: &str) -> Option<Arc<Language>> {
        language_for_fence_token(token, &self.languages)
    }
}

/// Resolve a fenced code block's info-string `token` to a language in
/// `languages`, matching its name or one extension case-insensitively.
///
/// Returns [`None`] for an empty or whitespace-only token, or one that names no
/// registered language. Shared by the hover renderer and the buffer fence
/// injection so both resolve fences identically.
pub fn language_for_fence_token(token: &str, languages: &[Arc<Language>]) -> Option<Arc<Language>> {
    let token = token.trim();
    if token.is_empty() {
        return None;
    }
    languages
        .iter()
        .find(|lang| {
            lang.name.eq_ignore_ascii_case(token)
                || lang
                    .extensions
                    .iter()
                    .any(|ext| ext.eq_ignore_ascii_case(token))
        })
        .cloned()
}

/// Optional auxiliary query sources bundled alongside `highlights.scm`.
/// Each is loaded best-effort: a query that fails to compile against the
/// grammar (e.g. references a node kind the grammar version does not
/// expose) is silently set to `None` so the build never breaks. Required
/// queries (e.g. `highlights.scm`) still panic on compile failure.
#[derive(Default)]
struct AuxQuerySources {
    brackets: Option<&'static str>,
    indents: Option<&'static str>,
    textobjects: Option<&'static str>,
    outline: Option<&'static str>,
    tags: Option<&'static str>,
    line_comments: &'static [&'static str],
    block_comments: Option<(&'static str, &'static str)>,
    /// `None` takes [`DEFAULT_PAIRS`], which is what every bundled language
    /// wants so far.
    pairs: Option<&'static [(char, char)]>,
}

fn make_language(
    name: &'static str,
    extensions: &'static [&'static str],
    grammar: TsLanguage,
    highlight_src: &'static str,
    aux: AuxQuerySources,
) -> Language {
    make_language_with_injections(name, extensions, grammar, highlight_src, Vec::new(), aux)
}

fn make_language_with_injections(
    name: &'static str,
    extensions: &'static [&'static str],
    grammar: TsLanguage,
    highlight_src: &'static str,
    injections: Vec<LanguageInjection>,
    aux: AuxQuerySources,
) -> Language {
    let AuxQuerySources {
        brackets,
        indents,
        textobjects,
        outline,
        tags,
        line_comments,
        block_comments,
        pairs,
    } = aux;

    Language {
        name,
        extensions,
        file_names: &[],
        shebangs: &[],
        grammar,
        highlight: HighlightQuery::new(highlight_src),
        highlight_map: Mutex::new(HighlightMap::default()),
        injections,
        injection: OnceLock::new(),
        aux: AuxQueries::shared(name, || {
            AuxQueries::new(brackets, indents, textobjects, outline, tags)
        }),
        line_comments,
        block_comments,
        pairs: pairs.unwrap_or(DEFAULT_PAIRS),
        fence_candidates: OnceLock::new(),
    }
}

/// Build a tree-sitter [`Query`] that captures every host node configured in
/// `injections`. Each injection's `host_node_kind` becomes one query pattern
/// of the form `((<kind>) @injection)`. The capture index per pattern is
/// the same as the index in [`Language::injections`], so the highlight code
/// can map a capture back to its injection by [`tree_sitter::QueryMatch::pattern_index`].
fn build_injection_query(
    name: &'static str,
    grammar: &TsLanguage,
    injections: &[LanguageInjection],
) -> Option<Query> {
    if injections.is_empty() {
        return None;
    }
    let mut source = String::new();
    for injection in injections {
        match &injection.inner {
            InjectionInner::Fixed { .. } => {
                source.push_str("((");
                source.push_str(injection.host_node_kind);
                source.push_str(") @injection)\n");
            },
            InjectionInner::Fence => {
                source.push_str(
                    "(fenced_code_block (info_string (language) @injection.language) \
                     (code_fence_content) @injection.content)\n",
                );
            },
        }
    }
    let query = Query::new(grammar, &source)
        .unwrap_or_else(|e| panic!("injection query for {name} failed to compile: {e}"));
    Some(query)
}

/// `query`'s patterns grouped into one query per kind of object they capture,
/// in the order each kind first appears.
///
/// Each pattern is sliced out of `src`, the source `query` compiled from, so it
/// keeps its predicates. Which captures a pattern uses comes from the compiled
/// query rather than from the text, since a comment or a string in a pattern
/// holds an `@` at times. A pattern capturing several kinds joins each of their
/// queries, so a kind's query never misses one of its patterns.
///
/// A group that fails to compile is left out, on the best-effort contract of
/// the query it came from.
fn split_by_kind(grammar: &TsLanguage, query: &Query, src: &str) -> Vec<(String, Query)> {
    let mut groups: Vec<(&str, String)> = Vec::new();
    for pattern in 0..query.pattern_count() {
        let text = &src[query.start_byte_for_pattern(pattern)..query.end_byte_for_pattern(pattern)];
        let mut kinds: Vec<&str> = Vec::new();
        for (quantifier, name) in query
            .capture_quantifiers(pattern)
            .iter()
            .zip(query.capture_names())
        {
            let kind = capture_kind(name);
            if *quantifier != CaptureQuantifier::Zero
                && !name.starts_with('_')
                && !kinds.contains(&kind)
            {
                kinds.push(kind);
            }
        }

        for kind in kinds {
            match groups.iter_mut().find(|(name, _)| *name == kind) {
                Some((_, group)) => {
                    group.push('\n');
                    group.push_str(text);
                },
                None => groups.push((kind, text.to_owned())),
            }
        }
    }

    groups
        .into_iter()
        .filter_map(|(kind, group)| {
            let query = Query::new(grammar, &group).ok()?;
            Some((kind.to_owned(), query))
        })
        .collect()
}

/// The kind of object a textobject capture names, the part before its first
/// `.`.
fn capture_kind(capture_name: &str) -> &str {
    capture_name
        .split_once('.')
        .map_or(capture_name, |(kind, _)| kind)
}

fn make_rust() -> Language {
    make_language_with_injections(
        "rust",
        &["rs"],
        grammar::rust(),
        include_str!("../../vendor/zed/crates/languages/src/rust/highlights.scm"),
        // Doc comments host a combined markdown injection, so `/// **bold**`
        // renders as styled markdown. The `doc_comment` node covers the text
        // after the `///` marker. The marker keeps its rust comment style.
        //
        // Combined because a doc comment's markdown runs across lines while
        // each line is its own `doc_comment` node. A fenced block or a list
        // spanning several `///` lines is one construct, and per-node layers
        // would see only fragments of it.
        vec![LanguageInjection {
            host_node_kind: "doc_comment",
            inner: InjectionInner::Fixed {
                name: "markdown",
                language: OnceLock::new(),
            },
            grouping: InjectionGrouping::CombinedBlocks,
        }],
        AuxQuerySources {
            brackets: Some(include_str!(
                "../../vendor/zed/crates/languages/src/rust/brackets.scm"
            )),
            indents: Some(include_str!(
                "../../vendor/zed/crates/languages/src/rust/indents.scm"
            )),
            textobjects: Some(include_str!(
                "../../vendor/helix/runtime/queries/rust/textobjects.scm"
            )),
            outline: Some(include_str!(
                "../../vendor/zed/crates/languages/src/rust/outline.scm"
            )),
            tags: Some(include_str!("queries/rust/tags.scm")),
            line_comments: &["//", "///", "//!"],
            block_comments: Some(("/*", "*/")),
            pairs: None,
        },
    )
}

fn make_json() -> Language {
    make_language(
        "json",
        &["json", "jsonc", "json5", "ndjson", "jsonl"],
        grammar::json(),
        include_str!("../../vendor/zed/crates/languages/src/json/highlights.scm"),
        AuxQuerySources {
            brackets: Some(include_str!(
                "../../vendor/zed/crates/languages/src/json/brackets.scm"
            )),
            indents: Some(include_str!(
                "../../vendor/zed/crates/languages/src/json/indents.scm"
            )),
            textobjects: None,
            outline: Some(include_str!(
                "../../vendor/zed/crates/languages/src/json/outline.scm"
            )),
            tags: None,
            line_comments: &[],
            block_comments: Some(("/*", "*/")),
            pairs: None,
        },
    )
}

fn make_toml() -> Language {
    make_language(
        "toml",
        &["toml"],
        grammar::toml(),
        include_str!("../../vendor/helix/runtime/queries/toml/highlights.scm"),
        AuxQuerySources {
            textobjects: Some(include_str!(
                "../../vendor/helix/runtime/queries/toml/textobjects.scm"
            )),
            line_comments: &["#"],
            ..Default::default()
        },
    )
}

fn make_yaml() -> Language {
    make_language(
        "yaml",
        &["yaml", "yml"],
        grammar::yaml(),
        include_str!("../../vendor/zed/crates/grammars/src/yaml/highlights.scm"),
        AuxQuerySources {
            brackets: Some(include_str!(
                "../../vendor/zed/crates/grammars/src/yaml/brackets.scm"
            )),
            outline: Some(include_str!(
                "../../vendor/zed/crates/grammars/src/yaml/outline.scm"
            )),
            textobjects: Some(include_str!(
                "../../vendor/zed/crates/grammars/src/yaml/textobjects.scm"
            )),
            line_comments: &["#"],
            ..Default::default()
        },
    )
}

fn make_ron() -> Language {
    make_language(
        "ron",
        &["ron"],
        grammar::ron(),
        include_str!("../../vendor/helix/runtime/queries/ron/highlights.scm"),
        AuxQuerySources {
            line_comments: &["//"],
            block_comments: Some(("/*", "*/")),
            ..Default::default()
        },
    )
}

fn make_csv() -> Language {
    // CSV has no comment syntax and no auxiliary query, so the defaults are the
    // whole configuration.
    make_language(
        "csv",
        &["csv"],
        grammar::csv(),
        include_str!("../../vendor/helix/runtime/queries/csv/highlights.scm"),
        AuxQuerySources::default(),
    )
}

fn make_bash() -> Language {
    // The shell dialects among the grammar's file types. A zsh or ksh construct
    // that bash lacks parses as an error node, and the rest of the script keeps
    // its colors.
    Language {
        file_names: &[
            ".bashrc",
            ".bash_profile",
            ".bash_login",
            ".bash_logout",
            ".bash_aliases",
            ".profile",
            ".zshrc",
            ".zshenv",
            ".zprofile",
            ".zlogin",
            ".zlogout",
            ".xinitrc",
            ".xprofile",
            "PKGBUILD",
            "APKBUILD",
        ],
        shebangs: &["sh", "bash", "dash", "zsh"],
        ..make_language(
            "bash",
            &["sh", "bash", "zsh", "dash", "ksh", "ash"],
            grammar::bash(),
            include_str!("../../vendor/helix/runtime/queries/bash/highlights.scm"),
            AuxQuerySources {
                textobjects: Some(include_str!(
                    "../../vendor/helix/runtime/queries/bash/textobjects.scm"
                )),
                line_comments: &["#"],
                ..Default::default()
            },
        )
    }
}

fn make_fish() -> Language {
    Language {
        shebangs: &["fish"],
        ..make_language(
            "fish",
            &["fish"],
            grammar::fish(),
            include_str!("../../vendor/helix/runtime/queries/fish/highlights.scm"),
            AuxQuerySources {
                textobjects: Some(include_str!(
                    "../../vendor/helix/runtime/queries/fish/textobjects.scm"
                )),
                line_comments: &["#"],
                ..Default::default()
            },
        )
    }
}

fn make_git_commit() -> Language {
    // The message files git writes and reads back after its editor exits.
    // They have no extension, so the whole name selects the language.
    Language {
        file_names: &["COMMIT_EDITMSG", "MERGE_MSG", "TAG_EDITMSG"],
        ..make_language(
            "git-commit",
            &[],
            grammar::git_commit(),
            include_str!("queries/git-commit/highlights.scm"),
            AuxQuerySources {
                line_comments: &["#"],
                ..Default::default()
            },
        )
    }
}

fn make_markdown() -> Language {
    // Inline nodes the block grammar emits parse as markdown-inline, for
    // emphasis, links and code spans.
    //
    // Per-node because the block grammar has already cut the document at every
    // boundary inline markup cannot cross, so one `inline` node holds one
    // complete run of it. Typing in one paragraph then leaves the rest of the
    // file's inline trees alone.
    let mut injections = vec![LanguageInjection {
        host_node_kind: "inline",
        inner: InjectionInner::Fixed {
            name: "markdown-inline",
            language: OnceLock::new(),
        },
        grouping: InjectionGrouping::PerRange,
    }];
    // Fenced code blocks parse as the language their info string names.
    injections.push(LanguageInjection {
        host_node_kind: "fenced_code_block",
        inner: InjectionInner::Fence,
        grouping: InjectionGrouping::PerRange,
    });
    make_language_with_injections(
        "markdown",
        &["md", "markdown"],
        grammar::markdown(),
        include_str!("../../vendor/zed/crates/languages/src/markdown/highlights.scm"),
        injections,
        AuxQuerySources {
            brackets: Some(include_str!(
                "../../vendor/zed/crates/languages/src/markdown/brackets.scm"
            )),
            indents: Some(include_str!(
                "../../vendor/zed/crates/languages/src/markdown/indents.scm"
            )),
            textobjects: None,
            outline: Some(include_str!(
                "../../vendor/zed/crates/languages/src/markdown/outline.scm"
            )),
            tags: None,
            line_comments: &[],
            block_comments: None,
            pairs: None,
        },
    )
}

fn make_markdown_inline() -> Language {
    // Registered without file extensions: this grammar only runs as an
    // injected layer inside markdown `inline` nodes. It must still be
    // reachable by name for injection lookup.
    make_language(
        "markdown-inline",
        &[],
        grammar::markdown_inline(),
        include_str!("../../vendor/zed/crates/languages/src/markdown-inline/highlights.scm"),
        AuxQuerySources::default(),
    )
}

#[cfg(test)]
mod tests {
    use super::{AuxQueries, LanguageRegistry, LazyQuery};
    use std::path::Path;
    use tree_sitter::Query;

    /// Nothing action-driven is compiled until something asks for it, which is
    /// what keeps it off the path to the first frame. Each costs tens of
    /// milliseconds, and a session may never run the motion that needs one.
    ///
    /// The query here is a private copy. Every registry in the process shares
    /// the bundled ones, so their state depends on which tests ran before.
    #[test]
    fn an_aux_query_waits_to_be_asked_for_and_then_is_compiled_once() {
        let reg = LanguageRegistry::standard();
        let rust = reg.for_path(Path::new("a.rs")).expect("rust");
        let brackets = LazyQuery::new(rust.aux.brackets.src);

        assert!(
            brackets.compiled.get().is_none(),
            "holding the source compiled nothing",
        );

        let first = brackets
            .get(&rust.grammar)
            .expect("rust ships brackets.scm") as *const _;
        assert_eq!(
            brackets.get(&rust.grammar).expect("still there") as *const _,
            first,
            "and asking again hands back the one already compiled",
        );
    }

    /// Two registries hand back one compile of an action query, so a second
    /// editor or preview does not compile it again.
    #[test]
    fn registries_share_one_compile_of_an_action_query() {
        let compiled = || {
            let reg = LanguageRegistry::deferred();
            let rust = reg.for_path(Path::new("a.rs")).expect("rust");
            rust.bracket_query().expect("rust ships brackets.scm") as *const Query
        };

        assert_eq!(
            compiled(),
            compiled(),
            "the second registry finds the first one's compile"
        );
    }

    /// A grammar that ships no such file has nothing to compile, and asking
    /// settles that rather than leaving it to be re-decided per call.
    #[test]
    fn an_absent_aux_query_is_settled_by_the_first_ask() {
        let reg = LanguageRegistry::standard();
        let rust = reg.for_path(Path::new("a.rs")).expect("rust");
        let absent = LazyQuery::new(None);

        assert!(absent.get(&rust.grammar).is_none());
        assert_eq!(
            absent.compiled.get(),
            Some(&None),
            "the answer is recorded, so a second ask is not another attempt",
        );
    }

    const NAMES: [&str; 11] = [
        "rust",
        "json",
        "toml",
        "yaml",
        "ron",
        "csv",
        "bash",
        "fish",
        "git-commit",
        "markdown",
        "markdown-inline",
    ];

    /// Each language's name, and whether its highlight and injection queries
    /// are compiled.
    fn compiled(reg: &LanguageRegistry) -> Vec<(&str, bool, bool)> {
        reg.languages()
            .iter()
            .map(|lang| {
                let highlight = lang.highlight.compiled.get().is_some();
                (lang.name, highlight, lang.injection.get().is_some())
            })
            .collect()
    }

    #[test]
    fn a_language_compiles_its_highlight_query_once() {
        let reg = LanguageRegistry::deferred();
        let rust = reg.for_path(Path::new("a.rs")).expect("rust");

        let first = rust.highlight_query() as *const Query;
        assert_eq!(
            rust.highlight_query() as *const Query,
            first,
            "the second call hands back the query the first compiled",
        );
    }

    /// A command that parses one file pays for no query until it reads one.
    #[test]
    fn a_deferred_registry_compiles_nothing() {
        assert_eq!(
            compiled(&LanguageRegistry::deferred()),
            NAMES.map(|name| (name, false, false)),
        );
    }

    /// The editor reads every capture name right after it builds the registry,
    /// so the build compiles them in parallel rather than leaving them to that
    /// read one by one.
    #[test]
    fn a_standard_registry_compiles_what_paints() {
        assert_eq!(
            compiled(&LanguageRegistry::standard()),
            NAMES.map(|name| (name, true, true)),
        );
    }

    #[test]
    fn for_path_resolves_extensions() {
        let reg = LanguageRegistry::standard();
        assert_eq!(reg.for_path(Path::new("a.rs")).unwrap().name, "rust");
        assert_eq!(reg.for_path(Path::new("a.json")).unwrap().name, "json");
        assert_eq!(reg.for_path(Path::new("a.jsonc")).unwrap().name, "json");
        assert_eq!(reg.for_path(Path::new("a.json5")).unwrap().name, "json");
        assert_eq!(reg.for_path(Path::new("a.ndjson")).unwrap().name, "json");
        assert_eq!(reg.for_path(Path::new("a.jsonl")).unwrap().name, "json");
        assert_eq!(reg.for_path(Path::new("a.jsonl.gz")).unwrap().name, "json");
        assert_eq!(reg.for_path(Path::new("a.toml")).unwrap().name, "toml");
        assert_eq!(reg.for_path(Path::new("a.yaml")).unwrap().name, "yaml");
        assert_eq!(reg.for_path(Path::new("a.yml")).unwrap().name, "yaml");
        assert_eq!(reg.for_path(Path::new("a.ron")).unwrap().name, "ron");
        assert_eq!(reg.for_path(Path::new("a.csv")).unwrap().name, "csv");
        assert_eq!(
            ["a.sh", "a.bash", "a.zsh", "a.dash", "a.ksh", "a.ash"]
                .map(|path| reg.for_path(Path::new(path)).map(|lang| lang.name)),
            [Some("bash"); 6],
            "every shell dialect parses with the bash grammar",
        );
        assert_eq!(reg.for_path(Path::new("a.fish")).unwrap().name, "fish");
        assert_eq!(reg.for_path(Path::new("a.md")).unwrap().name, "markdown");
        assert_eq!(
            reg.for_path(Path::new("a.markdown")).unwrap().name,
            "markdown"
        );
        assert_eq!(reg.for_path(Path::new("a.RS")).unwrap().name, "rust");
        assert!(reg.for_path(Path::new("a.txt")).is_none());
        assert!(reg.for_path(Path::new("a.tsv")).is_none());
        assert!(reg.for_path(Path::new("noext")).is_none());
    }

    #[test]
    fn for_path_resolves_file_names() {
        let reg = LanguageRegistry::standard();
        let name = |path: &str| reg.for_path(Path::new(path)).map(|l| l.name);

        assert_eq!(
            [".bashrc", "/home/u/.profile", "PKGBUILD"].map(name),
            [Some("bash"); 3]
        );
        assert_eq!(
            ["/repo/.git/COMMIT_EDITMSG", "MERGE_MSG", "TAG_EDITMSG"].map(name),
            [Some("git-commit"); 3]
        );
        assert_eq!(
            [".bashrc.bak", "pkgbuild"].map(name),
            [None, None],
            "a name matches whole and in its exact case",
        );
    }

    #[test]
    fn for_shebang_names_the_interpreter() {
        let reg = LanguageRegistry::standard();
        let name = |line: &str| reg.for_shebang(line).map(|l| l.name);

        assert_eq!(
            [
                "#!/bin/sh",
                "#!/bin/bash",
                "#!/usr/bin/env bash",
                "#!/usr/bin/env -S bash -e",
                "#!/bin/dash",
                "#!/bin/zsh",
            ]
            .map(name),
            [Some("bash"); 6],
        );
        assert_eq!(name("#!/usr/bin/env fish"), Some("fish"));
        assert_eq!(
            ["#!/bin/python3", "/bin/sh"].map(name),
            [None, None],
            "an unknown interpreter or a line with no #! names nothing",
        );
    }

    #[test]
    fn for_file_prefers_the_extension() {
        let reg = LanguageRegistry::standard();
        let name = |path: &str| reg.for_file(Path::new(path), "#!/bin/sh").map(|l| l.name);

        assert_eq!(["a.rs", "run"].map(name), [Some("rust"), Some("bash")]);
    }

    #[test]
    fn for_path_looks_through_a_gz_suffix() {
        let reg = LanguageRegistry::standard();
        let name = |path: &str| reg.for_path(Path::new(path)).map(|l| l.name);

        assert_eq!(
            ["a.rs.gz", "a.json.GZ", "a.gz", "a.tar.gz", "a.rs.gz.gz"].map(name),
            [Some("rust"), Some("json"), None, None, None]
        );
    }

    #[test]
    fn language_for_fence_token_matches_name_or_extension() {
        let reg = LanguageRegistry::standard();
        let name = |t: &str| reg.language_for_fence_token(t).map(|l| l.name);

        // Name match, case-insensitive.
        assert_eq!(name("rust"), Some("rust"));
        assert_eq!(name("RUST"), Some("rust"));
        assert_eq!(name("Json"), Some("json"));

        // Extension match, case-insensitive.
        assert_eq!(name("rs"), Some("rust"));
        assert_eq!(name("RS"), Some("rust"));
        assert_eq!(name("md"), Some("markdown"));

        // A shell fence names its dialect, which the bash grammar parses, and a
        // fish fence names fish.
        assert_eq!(
            ["sh", "bash", "zsh", "fish"].map(name),
            [Some("bash"), Some("bash"), Some("bash"), Some("fish")]
        );

        // Surrounding whitespace is trimmed off the token.
        assert_eq!(name("  rust  "), Some("rust"));

        // Empty, whitespace-only, and unknown tokens resolve to nothing.
        assert_eq!(name(""), None);
        assert_eq!(name("   "), None);
        assert_eq!(name("cobol"), None);
    }

    #[test]
    fn standard_compiles_all_queries() {
        // Constructor unwraps query compile errors; this test triggers
        // those panics in CI to catch query/runtime mismatches early.
        let _reg = LanguageRegistry::standard();
    }

    #[test]
    fn standard_registers_expected_languages() {
        let reg = LanguageRegistry::standard();
        let names: Vec<&str> = reg.languages().iter().map(|l| l.name).collect();
        assert_eq!(
            names,
            vec![
                "rust",
                "json",
                "toml",
                "yaml",
                "ron",
                "csv",
                "bash",
                "fish",
                "git-commit",
                "markdown",
                "markdown-inline"
            ],
        );
    }

    #[test]
    fn markdown_inline_has_no_path_extension() {
        // markdown-inline runs as an injected layer, never as a host file.
        // `for_path` must not resolve to it for any extension.
        let reg = LanguageRegistry::standard();
        assert!(reg.for_path(Path::new("a.inline")).is_none());
    }

    #[test]
    fn highlight_capture_names_populated() {
        let reg = LanguageRegistry::standard();
        for lang in reg.languages() {
            assert!(
                !lang.highlight_capture_names().is_empty(),
                "{} highlight query has no captures",
                lang.name
            );
        }
    }

    /// Each git-commit capture is a theme key, so no part of a message goes
    /// unstyled for want of one.
    #[test]
    fn git_commit_captures_are_theme_keys() {
        let reg = LanguageRegistry::standard();
        let lang = reg
            .for_path(Path::new("COMMIT_EDITMSG"))
            .expect("the git-commit language");
        assert_eq!(
            lang.highlight_capture_names(),
            [
                "comment",
                "title.markup",
                "string",
                "constant",
                "property",
                "punctuation.delimiter",
            ],
        );
    }

    #[test]
    fn highlight_map_resolves_against_theme_keys() {
        use crate::highlight_map::{HighlightId, HighlightMap};
        let reg = LanguageRegistry::standard();
        let rust = reg.languages().iter().find(|l| l.name == "rust").unwrap();

        // Sample theme: a few common syntax categories.
        let theme_keys = ["string", "keyword", "function", "comment", "type"];
        let map = HighlightMap::new(rust.highlight_capture_names(), &theme_keys);

        // The map must have the same length as the capture name table.
        assert_eq!(map.len(), rust.highlight_capture_names().len());

        // At least one capture should resolve against each theme key
        // (rust's highlights.scm uses these standard categories).
        let resolved: Vec<HighlightId> = (0..map.len() as u32).map(|i| map.get(i)).collect();
        for (theme_idx, theme_key) in theme_keys.iter().enumerate() {
            assert!(
                resolved.contains(&HighlightId(theme_idx as u32)),
                "no rust capture resolves to theme key {theme_key:?}",
            );
        }
    }

    #[test]
    fn highlight_map_install_and_read_back() {
        use crate::highlight_map::HighlightMap;
        let reg = LanguageRegistry::standard();
        let rust = reg.languages().iter().find(|l| l.name == "rust").unwrap();

        // Initially the cached map is empty (default).
        assert!(rust.highlight_map().is_empty());

        // Install a real one and read it back through the snapshot.
        let theme_keys = ["string", "keyword"];
        let map = HighlightMap::new(rust.highlight_capture_names(), &theme_keys);
        let expected_len = map.len();
        rust.set_highlight_map(map);
        assert_eq!(rust.highlight_map().len(), expected_len);
    }

    #[test]
    fn aux_queries_loaded_for_rust_and_json() {
        // Best-effort load: rust and json bundle both brackets.scm and
        // indents.scm. Markdown also bundles them. Confirm at least one
        // language exposes each so the loader is wired correctly.
        let reg = LanguageRegistry::standard();
        let rust = reg.languages().iter().find(|l| l.name == "rust").unwrap();
        assert!(
            rust.bracket_query().is_some(),
            "rust brackets.scm must compile against the bundled grammar"
        );
        assert!(
            rust.indent_query().is_some(),
            "rust indents.scm must compile against the bundled grammar"
        );
        let json = reg.languages().iter().find(|l| l.name == "json").unwrap();
        assert!(
            json.bracket_query().is_some(),
            "json brackets.scm must compile"
        );
    }

    #[test]
    fn textobjects_query_loaded_for_rust_and_toml() {
        let reg = LanguageRegistry::standard();
        let rust = reg.languages().iter().find(|l| l.name == "rust").unwrap();
        assert!(
            rust.textobjects_query().is_some(),
            "rust textobjects.scm must compile against the bundled grammar"
        );
        let toml = reg.languages().iter().find(|l| l.name == "toml").unwrap();
        assert!(
            toml.textobjects_query().is_some(),
            "toml textobjects.scm must compile against the bundled grammar"
        );
        let json = reg.languages().iter().find(|l| l.name == "json").unwrap();
        assert!(
            json.textobjects_query().is_none(),
            "json has no textobjects.scm; query should be None"
        );
    }

    /// A textobjects query that fails against its grammar yields nothing in
    /// silence, so the shell queries' compiles are asserted on their own.
    #[test]
    fn shell_textobjects_queries_compile() {
        let reg = LanguageRegistry::standard();
        let compiles = |name: &str| {
            let lang = reg.languages().iter().find(|l| l.name == name).unwrap();
            lang.textobjects_query().is_some()
        };
        assert_eq!(
            ["bash", "fish"].map(compiles),
            [true, true],
            "each textobjects.scm must compile against the bundled grammar"
        );
    }

    /// A press asks for one kind of object, so the textobjects query splits by
    /// kind. Every pattern lands in its kind's query, and a capture name that no
    /// pattern of its kind uses answers nothing.
    #[test]
    fn textobject_kinds_split_the_whole_query() {
        let reg = LanguageRegistry::standard();
        let rust = reg.languages().iter().find(|l| l.name == "rust").unwrap();
        let full = rust.textobjects_query().expect("rust textobjects.scm");

        assert_eq!(
            [
                "test.around",
                "comment.around",
                "comment.nowhere",
                "xml-element.around"
            ]
            .map(|name| rust.textobject_query_for(name).map(Query::pattern_count)),
            [Some(1), Some(3), None, None],
        );

        let kinds = rust
            .aux
            .textobject_kinds
            .get()
            .expect("built by the first ask");
        assert_eq!(
            kinds
                .iter()
                .map(|(kind, _)| kind.as_str())
                .collect::<Vec<_>>(),
            ["function", "class", "parameter", "comment", "test", "entry"],
        );
        assert_eq!(
            kinds
                .iter()
                .map(|(_, query)| query.pattern_count())
                .sum::<usize>(),
            full.pattern_count(),
            "every pattern lands in one kind",
        );
    }

    /// Warming a language compiles every query an action reads, so the first
    /// press that reads one finds it compiled.
    ///
    /// The language holds a private set of queries here. Every registry in the
    /// process shares the bundled set, so its state depends on which tests ran
    /// before.
    #[test]
    fn warming_leaves_no_action_query_to_compile() {
        let mut rust = super::make_rust();
        let bundled = rust.aux;
        rust.aux = Box::leak(Box::new(AuxQueries::new(
            bundled.brackets.src,
            bundled.indents.src,
            bundled.textobjects.src,
            bundled.outline.src,
            bundled.tags.src,
        )));
        let filled = |aux: &AuxQueries| {
            [
                aux.brackets.compiled.get().is_some(),
                aux.indents.compiled.get().is_some(),
                aux.indent_split.get().is_some(),
                aux.textobjects.compiled.get().is_some(),
                aux.textobject_kinds.get().is_some(),
                aux.outline.compiled.get().is_some(),
                aux.tags.compiled.get().is_some(),
            ]
        };

        assert_eq!(
            filled(rust.aux),
            [false; 7],
            "a fresh set compiles none of them up front"
        );
        rust.warm_queries();
        assert_eq!(
            filled(rust.aux),
            [true; 7],
            "warming leaves none of them for a press to compile"
        );
    }

    #[test]
    fn outline_query_loaded_for_rust_json_markdown() {
        let reg = LanguageRegistry::standard();
        for name in ["rust", "json", "markdown"] {
            let lang = reg.languages().iter().find(|l| l.name == name).unwrap();
            assert!(
                lang.outline_query().is_some(),
                "{name} outline.scm must compile against the bundled grammar"
            );
        }

        let json = reg.languages().iter().find(|l| l.name == "json").unwrap();
        assert!(
            json.outline_query()
                .as_ref()
                .unwrap()
                .capture_index_for_name("name")
                .is_some(),
            "json outline.scm must expose a @name capture"
        );
    }

    #[test]
    fn tags_query_loaded_for_rust() {
        let reg = LanguageRegistry::standard();
        let rust = reg.languages().iter().find(|l| l.name == "rust").unwrap();
        assert!(
            rust.tags_query()
                .as_ref()
                .expect("rust tags.scm must compile against the bundled grammar")
                .capture_index_for_name("reference.call")
                .is_some(),
            "rust tags.scm must expose a @reference.call capture"
        );

        let json = reg.languages().iter().find(|l| l.name == "json").unwrap();
        assert!(
            json.tags_query().is_none(),
            "json has no tags.scm; query should be None"
        );
    }
}
