//! Reads a YAML file into a kit [`Doc`] from the tree the editor's YAML
//! grammar parses.
//!
//! The editor parses YAML with tree-sitter to color it, so a table reads the
//! same tree and keeps no YAML parser of its own. A mapping reads as a
//! record, a sequence as a list, and a scalar by YAML's core schema. An alias
//! reads as a copy of its anchor's value, and a merge key `<<` copies in the
//! entries of the record or of the list of records it holds, so a query reads
//! the values a YAML loader would.
//!
//! See also:
//! - [`crate::table::read_doc`], which reads a `.yaml` or `.yml` table's source with [`read`].

use std::{
    borrow::Cow,
    cell::OnceCell,
    collections::{HashMap, HashSet},
    iter,
    ops::Range,
    sync::Arc,
};
use stoat_kit::{
    doc::{
        Doc, DocBuilder, Form, Format, MergedKeys, NodeId, json,
        problem::{Level, Problem, ProblemKind},
        token::TokenKind,
    },
    temporal::Temporal,
    value::Scalar,
};
use stoat_language::{Language, LanguageRegistry, Node};

/// The deepest a value nests before the reader stops reading it, so a text
/// of many open brackets cannot exhaust the stack.
const MAX_DEPTH: usize = 512;

/// The blank space around YAML's tokens and lines.
const BLANK: [char; 4] = [' ', '\t', '\r', '\n'];

/// The walk of one YAML tree into its document's builder.
struct Walk<'a> {
    text: &'a str,
    builder: DocBuilder,
    /// The count of the values open around the one being read.
    depth: usize,
    /// The document being read, or the tree's root for a text of at most one.
    document: Node<'a>,
    /// The anchors of `document` by their names, those of one name in text order,
    /// collected for its first alias in the place of a key.
    anchors: OnceCell<HashMap<&'a str, Vec<Anchor<'a>>>>,
}

/// An anchor, as an alias in the place of a key reads it.
struct Anchor<'a> {
    at: usize,
    /// The string of the scalar it stands on, or `None` on a collection.
    text: Option<Cow<'a, str>>,
    /// Whether that scalar is the plain `<<`, which makes a merge key.
    merges: bool,
}

/// How a flow scalar's text writes its characters.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Quoting {
    /// No quotes and no escapes, as `cargo test`.
    Plain,
    /// In `'`, with `''` for a quote.
    Single,
    /// In `"`, with `\` escapes.
    Double,
}

/// What the leaves under a node of the tree spell, which decides the kinds
/// of their tokens.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    /// A mapping's key, whose text and quotes color as a key's.
    Key,
    /// A value, whose text and quotes color as a string's.
    Value,
    /// A stretch the grammar could not parse, whose bytes all color as an
    /// error.
    Error,
}

/// Reads `text`, the YAML file `name`, into a document, from the tree that
/// `language`, the editor's YAML grammar, parses.
///
/// A file of one document reads that document's value as the root and as
/// the one record. A file of several reads as a list of the form
/// [`Form::Documents`] whose elements, the documents' values, are the
/// records. A file of no document reads as a null root with no record.
///
/// By the core schema, a plain scalar reads as a number, a bool, or a null,
/// and else as a string, so `2026-10-31` is a string. A quoted string reads its
/// escapes, and a string over several lines folds its line breaks as YAML
/// does. A block scalar keeps its line breaks after `|` and folds them after
/// `>`, chomped as its header says. A tag is skipped, so `!!str 12` reads as
/// 12.
///
/// [`json::number_value`] says which numbers are ints, decimals, and floats,
/// and `.inf` and `.nan` are floats. A number in `0x` or `0o` is an int when
/// it fits an `i64` and else a string.
///
/// An alias reads the last anchor of its name above it in its document. One on a
/// key gives the key, by the core schema too. An alias with no such anchor reads
/// as a null and records a [`ProblemKind::MissingAnchor`] warning.
///
/// A key reads as the string its scalar spells, and an alias in the place of a key
/// as that of the scalar it reads. An alias of a plain `<<` is a merge key too. A
/// collection in the place of a key reads as the text it is written with, and so
/// does an alias there that reads no scalar.
///
/// A block mapping or sequence spans its entries and the comments below them
/// that stand deeper than the key or the dash that holds it, up to the first
/// that does not. That one and those after it stand with the entry below. The
/// value of a document spans every comment below its entries.
///
/// The document holds a token for each leaf of the tree, so an editor colors
/// the file as it colors JSON and RON. A key's text and quotes color as a
/// key's, and a value's as a string's. An anchor, an alias, and a tag color
/// as a type name, and YAML's indicators, such as `:`, `-`, `|`, and `---`,
/// as punctuation. A directive's parts take no token.
///
/// Every text reads. Each stretch the grammar could not parse records a
/// [`ProblemKind::Syntax`] error, as does each token it found missing, and
/// the entries and items around them read as the tree holds them. The bytes
/// of such a stretch, and the text past the last document, take error
/// tokens. A caller that shows the values refuses a document for which
/// [`Doc::guessed`] answers.
pub fn read(name: &str, text: Arc<str>, language: &Language) -> Arc<Doc> {
    let mut builder = DocBuilder::new(name, Arc::clone(&text));
    builder.set_format(Format::Yaml);
    let Some(tree) = stoat_language::parse(language, &text, None) else {
        builder.problem(syntax_error(
            0..0,
            "the YAML grammar could not parse the text".to_string(),
        ));
        return builder.finish();
    };

    let mut walk = Walk {
        text: &text,
        builder,
        depth: 0,
        document: tree.root_node(),
        anchors: OnceCell::new(),
    };
    walk.problems(tree.root_node());
    walk.stream(tree.root_node());
    walk.tokens(tree.root_node());
    walk.builder.check_aliases();
    walk.builder.finish()
}

/// The YAML grammar of `registry`, which [`read`] takes, or `None` for a
/// registry that holds none.
pub fn grammar(registry: &LanguageRegistry) -> Option<Arc<Language>> {
    registry
        .languages()
        .iter()
        .find(|language| language.name == "yaml")
        .cloned()
}

impl<'a> Walk<'a> {
    /// Records a [`ProblemKind::Syntax`] error for each stretch of the tree
    /// the grammar could not parse, the outermost alone, for each token it
    /// found missing, and for text past the tree's end.
    fn problems(&mut self, root: Node<'_>) {
        let mut found = false;
        let mut cursor = root.walk();
        'walk: loop {
            let node = cursor.node();
            let problem = if node.is_error() {
                Some((self.span(node), "syntax error".to_string()))
            } else if node.is_missing() {
                let at = node.start_byte();
                Some((at..at, format!("missing {}", node.kind())))
            } else {
                None
            };

            match problem {
                Some((span, message)) => {
                    found = true;
                    self.builder.problem(syntax_error(span, message));
                },
                None if node.has_error() && cursor.goto_first_child() => continue,
                None => {},
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    break 'walk;
                }
            }
        }

        // The grammar can skip text with no error node a walk visits, as it
        // skips a stray `]` after a `---`, so the text past the tree's end
        // and an error the walk found no node for are errors too.
        let tail = self.text.get(root.end_byte()..).unwrap_or_default();
        let start = self.text.len() - tail.trim_start_matches(BLANK).len();
        let end = start + tail.trim_matches(BLANK).len();
        if end > start || (root.has_error() && !found) {
            self.builder
                .problem(syntax_error(start..end, "syntax error".to_string()));
        }
    }

    /// Reads the tree's root, a stream of documents, or the error node a
    /// text reads as when the grammar could place none of it.
    fn stream(&mut self, root: Node<'a>) {
        if root.is_error() {
            let id = self.value(root, None, None);
            self.builder.mark_record(id);
            return;
        }

        match documents(root).as_slice() {
            [] => {},
            [document] => {
                let id = self.held(*document);
                self.builder.mark_record(id);
            },
            documents => {
                let list = self.builder.open_list(None, 0);
                self.builder.set_form(list, Form::Documents);
                for &document in documents {
                    self.document = document;
                    self.anchors.take();
                    self.builder.end_anchors();
                    let id = self.held(document);
                    self.builder.mark_record(id);
                }
                self.builder.close(self.text.len());
            },
        }
    }

    /// Reads the value `node`, a document or a block sequence's item, holds,
    /// or a null for one that holds none, as `---` or `-` alone.
    ///
    /// The null of a document stands right after its `---`, where a value
    /// would, and not after the `...` that ends it.
    fn held(&mut self, node: Node<'_>) -> NodeId {
        let parts = children(node);
        let value = parts
            .iter()
            .find(|child| matches!(child.kind(), "block_node" | "flow_node") || child.is_error());
        match value {
            Some(&value) => {
                let item = node.kind() == "block_sequence_item";
                self.value(value, None, item.then(|| node.start_byte()))
            },
            None => {
                let mark = parts.iter().find(|child| child.kind() == "---");
                let end = self.span(*mark.unwrap_or(&node)).end;
                self.builder.scalar(None, end..end, Scalar::Null)
            },
        }
    }

    /// Reads `node`, a value of the tree, under `key`, and answers the node
    /// it adds.
    ///
    /// The key or the dash that holds the value starts at the byte `holder`,
    /// `None` for a document's value, as [`Self::block_end`] takes it.
    ///
    /// A value nested past [`MAX_DEPTH`] reads as a null with a
    /// [`ProblemKind::TooDeep`] error, and what it holds goes unread.
    fn value(&mut self, node: Node<'_>, key: Option<&str>, holder: Option<usize>) -> NodeId {
        let span = self.span(node);
        if self.depth == MAX_DEPTH {
            self.builder.problem(Problem {
                kind: ProblemKind::TooDeep,
                level: Level::Error,
                span: span.start..span.start + 1,
                message: format!("nests deeper than {MAX_DEPTH} levels"),
                fix: None,
            });
            return self.builder.scalar(key, span, Scalar::Null);
        }

        self.depth += 1;
        let id = match node.kind() {
            "block_node" | "flow_node" => {
                let (anchor, content) = parts(node);
                let anchor = anchor.map(|anchor| self.name(anchor));
                match content {
                    Some(content) => self.content(content, key, anchor, holder),
                    None => {
                        let id = self.builder.scalar(key, span, Scalar::Null);
                        self.anchor(id, anchor);
                        id
                    },
                }
            },
            _ => self.content(node, key, None, holder),
        };
        self.depth -= 1;
        id
    }

    /// Reads `content`, the value a node holds past its anchor and its tag,
    /// under `key`, and sets `anchor` on the node it adds.
    ///
    /// A container takes its anchor as it opens, so an alias inside it reads
    /// the anchor as still open. An error node in a value's place reads as a
    /// record when it holds a pair and else as a list.
    fn content(
        &mut self,
        content: Node<'_>,
        key: Option<&str>,
        anchor: Option<&str>,
        holder: Option<usize>,
    ) -> NodeId {
        let record = match content.kind() {
            "block_mapping" | "flow_mapping" => true,
            "block_sequence" | "flow_sequence" => false,
            "alias" => {
                let name = self.name(content);
                return self.builder.alias(key, content.byte_range(), name);
            },
            _ if content.is_error() => flattened(content).iter().any(|&(part, _)| is_pair(part)),
            _ => {
                let id = self.scalar(content, key);
                self.anchor(id, anchor);
                return id;
            },
        };

        let span = self.span(content);
        let id = match record {
            true => self.builder.open_record(key, span.start),
            false => self.builder.open_list(key, span.start),
        };
        let flow = matches!(content.kind(), "flow_mapping" | "flow_sequence");
        if flow {
            self.builder.bracketed(id);
        }
        self.anchor(id, anchor);
        match record {
            true => self.entries(content),
            false => self.items(content),
        }

        let closer = content
            .child(content.child_count().saturating_sub(1))
            .filter(|last| flow && matches!(last.kind(), "]" | "}") && !last.is_missing());
        match closer {
            Some(closer) => self.builder.close_at(closer.byte_range()),
            None => self.builder.close(self.block_end(content, holder)),
        }
        id
    }

    /// The end of `node`, the entry that starts at the byte `holder` or a part
    /// of it, less the comments below it that are about what follows.
    ///
    /// The grammar ends a block at the next key or dash, past every comment
    /// between the two. The block holds those that stand deeper than its
    /// entry, up to the first that does not. A document's value, which stands
    /// in no entry, holds them all.
    ///
    /// The last comment goes with the block to the end of its line, so none of its
    /// blanks stays behind a value that takes the block's place.
    ///
    /// A block with a block scalar at its bottom holds all of the scalar's text,
    /// which can end below the grammar's node, see [`Self::block`].
    fn block_end(&self, node: Node<'_>, holder: Option<usize>) -> usize {
        if !is_block(node) {
            return self.span(node).end;
        }

        let mut last = node;
        while is_block(last)
            && let Some(child) = children(last)
                .into_iter()
                .rfind(|child| child.kind() != "comment")
        {
            last = child;
        }
        let text_end = match last.kind() {
            "block_scalar" => self.block(last).1,
            _ => self.span(last).end,
        };

        let column = holder.map(|holder| self.column(holder));
        let below = self.text.get(text_end..node.end_byte()).unwrap_or_default();
        split_lines(below)
            .enumerate()
            .take_while(|&(row, (_, line))| {
                let comment = line.trim_start_matches(BLANK);
                row == 0
                    || comment.is_empty()
                    || column.is_none_or(|column| line.len() - comment.len() > column)
            })
            .filter(|(_, (_, line))| !line.trim_matches(BLANK).is_empty())
            .last()
            .map_or(text_end, |(_, (at, line))| text_end + at + line.len())
    }

    fn anchor(&mut self, id: NodeId, anchor: Option<&str>) {
        if let Some(name) = anchor {
            self.builder.anchor(id, name);
        }
    }

    /// Sets the anchor of `key`, the key of an entry that reads as `text`, when it
    /// has one.
    ///
    /// The key of a record is a text, but an alias of it reads the value, so `12`
    /// is an int there.
    fn anchor_key(&mut self, key: Node<'_>, text: &str) {
        let (Some(anchor), content) = parts(key) else {
            return;
        };
        let value = match content {
            Some(content) => self.core(content).unwrap_or(Scalar::Str(text)),
            None => Scalar::Null,
        };
        self.builder.anchor_key(self.name(anchor), value);
    }

    /// Reads the entries of `mapping`, a mapping or an error node in a
    /// record's place, into the record opened last.
    ///
    /// Each `<<` whose value is an alias, a record or a list of records is a merge
    /// key. It merges in the entries of those records, and an entry of a later one
    /// replaces that of an earlier one. Each entry of the mapping whose key one of
    /// them holds overrides the merged one, before the `<<` or after it.
    ///
    /// A key with no value, as `b` in `{a: 1, b}`, reads as a null. Of a broken
    /// stretch inside the mapping, only the pairs read.
    fn entries(&mut self, mapping: Node<'_>) {
        let flow = mapping.kind() == "flow_mapping";
        let parts: Vec<(Node<'_>, bool, bool)> = flattened(mapping)
            .into_iter()
            .map(|(part, broken)| (part, broken, self.is_merge_key(part)))
            .collect();

        let merges = parts.iter().filter(|(.., is_merge)| *is_merge).count();
        let keys: Vec<Cow<'a, str>> = match merges {
            0 => Vec::new(),
            _ => parts
                .iter()
                .filter(|&&(part, broken, is_merge)| !is_merge && is_entry(part, flow && !broken))
                .map(|&(part, ..)| self.key_text(part))
                .collect(),
        };
        let skip: HashSet<&str> = keys.iter().map(|key| &**key).collect();

        let mut own = Vec::new();
        let mut merged = MergedKeys::new();
        let mut last = None;
        for (part, broken, is_merge) in parts {
            if !is_entry(part, flow && !broken) {
                if part.kind() == ","
                    && !broken
                    && let Some(last) = last
                {
                    self.builder.separator(last, part.byte_range());
                }
                continue;
            }

            if is_merge {
                let (id, read) = self.merge(part, &skip);
                last = Some(id);
                match read {
                    Some(read) => merged.extend(read),
                    None => own.push((Cow::Borrowed("<<"), id)),
                }
                continue;
            }

            let (key, id) = self.entry(part);
            last = Some(id);
            own.push((key, id));
        }

        for (key, id) in own {
            if let Some(name) = merged.get(&*key) {
                self.builder.overrides(id, name.as_deref());
            }
        }
        if merges > 1 {
            self.builder.settle_merges();
        }
    }

    /// Reads the items of `sequence`, a sequence or an error node in a list's
    /// place, into the list opened last.
    ///
    /// An item with no value reads as a null, and a pair, as `a: 1` in
    /// `[a: 1]`, as a record of its one entry. A merge key merges there as in a
    /// mapping.
    fn items(&mut self, sequence: Node<'_>) {
        let mut last = None;
        for (part, broken) in flattened(sequence) {
            let id = match part.kind() {
                "block_sequence_item" => self.held(part),
                "block_node" | "flow_node" => self.value(part, None, None),
                _ if is_pair(part) => {
                    let id = self.builder.open_record(None, part.start_byte());
                    if self.is_merge_key(part) {
                        self.merge(part, &HashSet::new());
                    } else {
                        self.entry(part);
                    }
                    let end = self.span(part).end;
                    self.builder.close(end);
                    id
                },
                "," if !broken => {
                    if let Some(last) = last {
                        self.builder.separator(last, part.byte_range());
                    }
                    continue;
                },
                _ => continue,
            };
            last = Some(id);
        }
    }

    /// Reads `entry`, a pair or a key with no value, into the record opened
    /// last, and answers its key and the node its value adds.
    ///
    /// A key with no value reads as a null at the entry's end.
    fn entry(&mut self, entry: Node<'_>) -> (Cow<'a, str>, NodeId) {
        let holder = Some(entry.start_byte());
        let text = self.key_text(entry);
        if let Some(key) = key_of(entry) {
            let end = self.block_end(key, holder);
            self.builder.key_span(key.start_byte()..end);
            self.anchor_key(key, &text);
        }

        let value = is_pair(entry)
            .then(|| entry.child_by_field_name("value"))
            .flatten();
        let id = match value {
            Some(value) => self.value(value, Some(&text), holder),
            None => {
                let end = self.block_end(entry, holder);
                self.builder.scalar(Some(&text), end..end, Scalar::Null)
            },
        };
        (text, id)
    }

    /// Reads `pair`, whose key is `<<`, into the record opened last, and then each
    /// entry that it merges in whose key is not in `skip`.
    ///
    /// Answers the `<<` entry and the keys of the records it reads, or `None` where
    /// its value is neither an alias nor a record nor a list of records, so that it
    /// merges nothing.
    fn merge(&mut self, pair: Node<'_>, skip: &HashSet<&str>) -> (NodeId, Option<MergedKeys>) {
        let value = pair
            .child_by_field_name("value")
            .and_then(|value| parts(value).1);
        let Some(alias) = value.filter(|value| value.kind() == "alias") else {
            let (_, id) = self.entry(pair);
            return (id, self.builder.merge_value(id, skip));
        };

        if let Some(key) = pair.child_by_field_name("key") {
            self.builder.key_span(key.byte_range());
            self.anchor_key(key, "<<");
        }
        let (id, keys) = self
            .builder
            .merge(alias.byte_range(), self.name(alias), skip);
        (id, Some(keys))
    }

    /// Whether `part` is a pair whose key is the plain scalar `<<` or an alias of one,
    /// as that of a merge key is.
    fn is_merge_key(&self, part: Node<'_>) -> bool {
        is_pair(part)
            && part
                .child_by_field_name("key")
                .and_then(|key| parts(key).1)
                .is_some_and(|key| match key.kind() {
                    "alias" => self.anchored(key).is_some_and(|anchor| anchor.merges),
                    _ => self.is_merge_word(key),
                })
    }

    fn is_merge_word(&self, node: Node<'_>) -> bool {
        node.kind() == "plain_scalar" && self.slice(node) == "<<"
    }

    /// The text of the key of `entry`, the content of a scalar, as `a b` for
    /// `"a b"`, and else the key as written, as for a collection. An alias has the
    /// text of the scalar it reads. A pair with no key, as `: 2`, reads the key "".
    fn key_text(&self, entry: Node<'_>) -> Cow<'a, str> {
        let content = key_of(entry).and_then(|key| match key.kind() {
            "block_node" | "flow_node" => parts(key).1,
            _ => Some(key),
        });
        let Some(content) = content else {
            return Cow::Borrowed("");
        };

        let text = match content.kind() {
            "alias" => self
                .anchored(content)
                .and_then(|anchor| anchor.text.clone()),
            _ => self.string(content).map(|(text, _)| text),
        };
        text.unwrap_or_else(|| {
            let end = self.block_end(content, Some(entry.start_byte()));
            Cow::Borrowed(self.text.get(content.start_byte()..end).unwrap_or_default())
        })
    }

    /// The anchor that `alias`, which stands in the place of a key, reads. That is the
    /// last one of its name above it in its document.
    ///
    /// The builder has only the anchors above the entry being read, and a merge key
    /// asks for the keys below it too. So these come from the tree.
    fn anchored(&self, alias: Node<'_>) -> Option<&Anchor<'a>> {
        let anchors = self.anchors.get_or_init(|| self.collect_anchors());
        let named = anchors.get(self.name(alias))?;
        let above = named.partition_point(|anchor| anchor.at < alias.start_byte());
        named[..above].last()
    }

    /// The anchors of the document being read by their names.
    fn collect_anchors(&self) -> HashMap<&'a str, Vec<Anchor<'a>>> {
        let mut anchors: HashMap<&str, Vec<Anchor<'_>>> = HashMap::new();
        let mut cursor = self.document.walk();
        loop {
            let node = cursor.node();
            if matches!(node.kind(), "block_node" | "flow_node")
                && let (Some(anchor), content) = parts(node)
            {
                let text = match content {
                    Some(content) => self.string(content).map(|(text, _)| text),
                    None => Some(Cow::Borrowed("")),
                };
                anchors.entry(self.name(anchor)).or_default().push(Anchor {
                    at: anchor.start_byte(),
                    text,
                    merges: content.is_some_and(|content| self.is_merge_word(content)),
                });
            }

            if cursor.goto_first_child() {
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    return anchors;
                }
            }
        }
    }

    /// Adds the scalar `node` under `key`, read by the core schema.
    fn scalar(&mut self, node: Node<'_>, key: Option<&str>) -> NodeId {
        if let Some(value) = self.core(node) {
            return self.builder.scalar(key, node.byte_range(), value);
        }

        let (text, end) = self
            .string(node)
            .unwrap_or_else(|| (Cow::Borrowed(self.slice(node)), node.end_byte()));
        let span = node.start_byte()..end;
        self.builder.scalar(key, span, Scalar::Str(&text))
    }

    /// The string that `node`, a scalar, spells, and the byte where its text ends, or
    /// `None` for a node of another kind.
    fn string(&self, node: Node<'_>) -> Option<(Cow<'a, str>, usize)> {
        let raw = self.slice(node);
        let text = match node.kind() {
            "plain_scalar" => flow_text(raw, Quoting::Plain),
            "single_quote_scalar" => flow_text(quoted(raw), Quoting::Single),
            "double_quote_scalar" => flow_text(quoted(raw), Quoting::Double),
            "block_scalar" => {
                let (text, end) = self.block(node);
                return Some((Cow::Owned(text), end));
            },
            _ => return None,
        };
        Some((text, node.end_byte()))
    }

    /// The value that `node`, a scalar, reads as by the core schema, or `None` for
    /// one that reads as a string.
    fn core(&self, node: Node<'_>) -> Option<Scalar<'static>> {
        let word = node
            .named_child(0)
            .filter(|_| node.kind() == "plain_scalar")?;
        core(word.kind(), self.slice(node))
    }

    /// The string the block scalar `node` spells, and the byte where its text
    /// ends.
    ///
    /// Its lines lose the indent its header sets past its entry's column, or
    /// else the indent of its first line that holds more than spaces. A literal
    /// scalar, `|`, keeps their line breaks, and a folded one, `>`, folds them.
    /// The string ends in one line break, none when the header holds `-`, and
    /// each line break after its text when the header holds `+`.
    ///
    /// The text ends where its last line does, above the empty lines below it,
    /// or where the header does when it has no line, past a comment and the blanks
    /// that end it. A line of spaces is empty unless it is longer than the indent.
    fn block(&self, node: Node<'_>) -> (String, usize) {
        // The grammar ends the node at the last word of the text, except at the end
        // of the file. The blanks that end the text and the empty lines below it come
        // after that, and then the indent of the next entry, which is no part of it.
        let after = self.text.get(node.end_byte()..).unwrap_or_default();
        let blanks = &after[..after.len() - after.trim_start_matches(BLANK).len()];
        let below = blanks.rfind(['\r', '\n']).map_or(0, |at| at + 1);
        let raw = node.start_byte()..node.end_byte() + below;

        let mut lines = split_lines(self.text.get(raw).unwrap_or_default());
        let (_, head) = lines.next().unwrap_or_default();
        let header = head.split('#').next().unwrap_or_default();

        let mut lines: Vec<_> = lines.collect();
        let indent = match header.chars().find_map(|c| c.to_digit(10)) {
            Some(digit) => self
                .entry_start(node)
                .map_or((digit as usize).saturating_sub(1), |at| {
                    self.column(at) + digit as usize
                }),
            None => lines
                .iter()
                .find(|(_, line)| !line.trim_start_matches(' ').is_empty())
                .map_or(usize::MAX, |(_, line)| {
                    line.len() - line.trim_start_matches(' ').len()
                }),
        };
        let blank = |line: &str| line.len() <= indent && line.trim_matches(BLANK).is_empty();
        let mut breaks: usize = 0;
        while lines.last().is_some_and(|&(_, line)| blank(line)) {
            lines.pop();
            breaks += 1;
        }

        let text_end = match lines.last() {
            Some(&(start, line)) => start + line.len(),
            None if head.contains('#') => head.len(),
            None => head.trim_end_matches(BLANK).len(),
        };
        let chomped = if header.contains('-') {
            0
        } else if header.contains('+') {
            breaks.saturating_sub(usize::from(lines.is_empty()))
        } else {
            usize::from(!lines.is_empty() && breaks > 0)
        };

        let lines = lines.into_iter().map(|(_, line)| match blank(line) {
            true => "",
            false => line
                .get(indent..)
                .unwrap_or_else(|| line.trim_start_matches(' ')),
        });
        let mut out = match header.starts_with('>') {
            true => folded(lines),
            false => lines.collect::<Vec<_>>().join("\n"),
        };
        out.extend(iter::repeat_n('\n', chomped));
        (out, node.start_byte() + text_end)
    }

    /// The start of the mapping entry or the sequence item that holds `node`, whose
    /// column a block scalar's indentation indicator counts from.
    fn entry_start(&self, node: Node<'_>) -> Option<usize> {
        // `Node::parent` searches from the tree's root, past each document above this one.
        iter::successors(Some(self.document), |part| part.child_with_descendant(node))
            .take_while(|&part| part != node)
            .filter(|part| matches!(part.kind(), "block_mapping_pair" | "block_sequence_item"))
            .last()
            .map(|entry| entry.start_byte())
    }

    /// Records a token for each leaf of the tree under `root`, in text order,
    /// and an error token over the text past the tree's end.
    ///
    /// A quoted scalar, a block scalar, and an error node record their leaves
    /// and the bytes between them in one step, since those bytes lie in no
    /// leaf.
    fn tokens(&mut self, root: Node<'_>) {
        let mut cursor = root.walk();
        let mut parents: Vec<(Node<'_>, Role)> = Vec::new();
        let mut role = role_of(None, None, root);
        'walk: loop {
            let node = cursor.node();
            let gapped = node.is_error()
                || matches!(
                    node.kind(),
                    "double_quote_scalar" | "single_quote_scalar" | "block_scalar"
                );
            if gapped {
                self.gapped(node, role);
            } else if node.child_count() == 0
                && let Some(kind) = leaf_kind(node.kind(), role)
            {
                self.builder.token(kind, node.byte_range());
            }

            if !gapped && cursor.goto_first_child() {
                parents.push((node, role));
            } else {
                while !cursor.goto_next_sibling() {
                    if !cursor.goto_parent() {
                        break 'walk;
                    }
                    parents.pop();
                }
            }

            // The library looks for a field through each hidden node above the cursor, and
            // the grammar nests the documents of a stream in such nodes. So only the parts
            // of a pair, which alone have a field, ask for theirs.
            let parent = parents.last().copied();
            let field = parent
                .filter(|&(parent, _)| is_pair(parent))
                .and_then(|_| cursor.field_name());
            role = role_of(parent, field, cursor.node());
        }

        let tail = trimmed(self.text, root.end_byte()..self.text.len());
        self.builder.token(TokenKind::Error, tail);
    }

    /// Records the tokens of `node`, a quoted scalar, a block scalar, or an
    /// error node, in the role `role`, a token for each leaf under it and one
    /// for each run of its bytes that lies in no leaf.
    ///
    /// A quoted scalar's runs are its text, blank space and all, as a JSON
    /// string's runs are. A block scalar's runs and an error node's leave out
    /// the blank space at their ends, the line break after a header and the
    /// indent before a line.
    fn gapped(&mut self, node: Node<'_>, role: Role) {
        let gap = match role {
            Role::Key => TokenKind::Key,
            Role::Value => TokenKind::String,
            Role::Error => TokenKind::Error,
        };
        let quoted = role != Role::Error && node.kind() != "block_scalar";
        let text = self.text;
        let run = |range: Range<usize>| match quoted {
            true => range,
            false => trimmed(text, range),
        };

        let mut at = node.start_byte();
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            'leaves: loop {
                while cursor.goto_first_child() {}
                let leaf = cursor.node();
                self.builder.token(gap, run(at..leaf.start_byte()));
                if let Some(kind) = leaf_kind(leaf.kind(), role) {
                    self.builder.token(kind, leaf.byte_range());
                }
                at = leaf.end_byte();

                while !cursor.goto_next_sibling() {
                    if !cursor.goto_parent() {
                        break 'leaves;
                    }
                }
            }
        }
        self.builder.token(gap, run(at..node.end_byte()));
    }

    /// The name an anchor or an alias spells, `defaults` for `&defaults` or
    /// `*defaults`.
    fn name(&self, node: Node<'_>) -> &'a str {
        node.named_child(0).map_or("", |name| self.slice(name))
    }

    /// The column of the byte `at` as a reader counts it, in bytes.
    ///
    /// The mark a file can start with takes no column and a lone `\r` starts a
    /// line, where tree-sitter counts the one and not the other.
    fn column(&self, at: usize) -> usize {
        let line = self.text[..at].rfind(['\r', '\n']).map_or(0, |at| at + 1);
        self.text[line..at].trim_start_matches('\u{feff}').len()
    }

    fn slice(&self, node: Node<'_>) -> &'a str {
        self.text.get(node.byte_range()).unwrap_or_default()
    }

    /// The bytes of `node` less the blank space at its ends, which the
    /// grammar counts into a block container or a broken stretch.
    fn span(&self, node: Node<'_>) -> Range<usize> {
        trimmed(self.text, node.byte_range())
    }
}

fn syntax_error(span: Range<usize>, message: String) -> Problem {
    Problem {
        kind: ProblemKind::Syntax,
        level: Level::Error,
        span,
        message,
        fix: None,
    }
}

/// The anchor and the content of `node`, a `block_node` or a `flow_node`,
/// past its tag and its comments.
fn parts(node: Node<'_>) -> (Option<Node<'_>>, Option<Node<'_>>) {
    let mut anchor = None;
    let mut content = None;
    for child in named_children(node) {
        match child.kind() {
            "anchor" => anchor = anchor.or(Some(child)),
            "tag" | "comment" => {},
            _ => content = content.or(Some(child)),
        }
    }
    (anchor, content)
}

/// The children of `node` in order, each error node among them replaced by
/// its own children, which are flagged as parts of a broken stretch.
fn flattened(node: Node<'_>) -> Vec<(Node<'_>, bool)> {
    let mut parts = Vec::new();
    let mut stack: Vec<(Node<'_>, bool)> = children(node)
        .into_iter()
        .rev()
        .map(|child| (child, false))
        .collect();
    while let Some((part, broken)) = stack.pop() {
        match part.is_error() {
            true => stack.extend(children(part).into_iter().rev().map(|child| (child, true))),
            false => parts.push((part, broken)),
        }
    }
    parts
}

/// Whether the grammar counts the comments below `node` into it, as it does
/// for a block mapping, a block sequence, and what holds one.
fn is_block(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "block_node"
            | "block_mapping"
            | "block_mapping_pair"
            | "block_sequence"
            | "block_sequence_item"
    )
}

/// Whether `part` is an entry of a mapping, a pair or, where `bare` holds,
/// a key with no value.
fn is_entry(part: Node<'_>, bare: bool) -> bool {
    is_pair(part) || (bare && part.kind() == "flow_node")
}

fn is_pair(part: Node<'_>) -> bool {
    matches!(part.kind(), "block_mapping_pair" | "flow_pair")
}

/// The key of `entry`, a pair or a key with no value, or `None` for a pair
/// with no key.
fn key_of(entry: Node<'_>) -> Option<Node<'_>> {
    match is_pair(entry) {
        true => entry.child_by_field_name("key"),
        false => Some(entry),
    }
}

/// The documents of `stream`, the root of a tree.
///
/// The grammar reads a `...` that ends no document as a document of its own,
/// which YAML does not count. A `...` after a stretch that the grammar could not
/// place ends the broken document there, so that one counts.
fn documents(stream: Node<'_>) -> Vec<Node<'_>> {
    let mut documents = Vec::new();
    let mut broken = false;

    for part in children(stream) {
        if part.kind() != "document" {
            broken |= part.is_error();
            continue;
        }

        let stray = !broken && part.child(0).is_some_and(|first| first.kind() == "...");
        if !stray {
            documents.push(part);
        }
        broken = false;
    }
    documents
}

fn children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.children(&mut cursor).collect()
}

fn named_children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

/// The value a plain scalar of the grammar's `kind` reads as by the core
/// schema, or `None` for one that reads as a string.
///
/// An int past an `i64` and a float with no exponent read as decimals, by
/// [`json::number_value`]. An int past an `i64` in `0x` or `0o` reads as a
/// string.
fn core(kind: &str, text: &str) -> Option<Scalar<'static>> {
    // `json::number_value` takes a number as JSON spells it, with no leading `+`.
    let number = text.strip_prefix('+').unwrap_or(text);
    match kind {
        "null_scalar" => Some(Scalar::Null),
        "boolean_scalar" => Some(Scalar::Bool(text.eq_ignore_ascii_case("true"))),
        "integer_scalar" => int(number),
        "float_scalar" => Some(float(number)),
        "timestamp_scalar" => Temporal::parse(text).map(Scalar::Temporal),
        _ => None,
    }
}

/// An int in decimal, or one in `0x` or `0o` that fits an `i64`.
fn int(text: &str) -> Option<Scalar<'static>> {
    if let Some(hex) = text.strip_prefix("0x") {
        return i64::from_str_radix(hex, 16).ok().map(Scalar::Int);
    }
    if let Some(octal) = text.strip_prefix("0o") {
        return i64::from_str_radix(octal, 8).ok().map(Scalar::Int);
    }
    Some(json::number_value(text))
}

/// A number the core schema calls a float, `.inf` and `.nan` among them, in
/// each case YAML spells them.
fn float(text: &str) -> Scalar<'static> {
    let (sign, unsigned) = match text.strip_prefix('-') {
        Some(unsigned) => (-1.0, unsigned),
        None => (1.0, text),
    };
    if unsigned.eq_ignore_ascii_case(".inf") {
        return Scalar::Float(sign * f64::INFINITY);
    }
    if unsigned.eq_ignore_ascii_case(".nan") {
        return Scalar::Float(f64::NAN);
    }
    json::number_value(text)
}

/// The text between a quoted scalar's quotes, or after the opening quote of
/// one whose closing quote is missing.
fn quoted(raw: &str) -> &str {
    let inner = raw.get(1..).unwrap_or_default();
    match raw.len() > 1 && raw.ends_with(['"', '\'']) {
        true => &inner[..inner.len() - 1],
        false => inner,
    }
}

/// The characters a flow scalar's `content` spells, its quotes off.
///
/// A line break and the blank space around it fold into one space, and each
/// further line break of a run reads as a line break, as YAML folds a flow
/// scalar. Single quotes read `''` as a quote. Double quotes read YAML's
/// escapes, and a `\` before a line break joins the two lines.
fn flow_text(content: &str, quoting: Quoting) -> Cow<'_, str> {
    let special: &[char] = match quoting {
        Quoting::Plain => &['\n', '\r'],
        Quoting::Single => &['\n', '\r', '\''],
        Quoting::Double => &['\n', '\r', '\\'],
    };
    if !content.contains(special) {
        return Cow::Borrowed(content);
    }

    let mut out = String::with_capacity(content.len());
    // A fold drops the blank space before a line break, but not blank space
    // an escape spells, which ends at or before this length.
    let mut kept = 0;
    let mut rest = content;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        match c {
            '\'' if quoting == Quoting::Single => {
                out.push('\'');
                rest = rest.strip_prefix('\'').unwrap_or(rest);
            },
            '\\' if quoting == Quoting::Double => {
                rest = match line_break(rest) {
                    Some(after) => escaped_break(after, &mut out),
                    None => escape(rest, &mut out),
                };
                kept = out.len();
            },
            '\n' | '\r' => {
                let end = out.trim_end_matches([' ', '\t']).len().max(kept);
                out.truncate(end);
                if c == '\r' {
                    rest = rest.strip_prefix('\n').unwrap_or(rest);
                }
                let mut breaks = 1;
                loop {
                    rest = rest.trim_start_matches([' ', '\t']);
                    let Some(after) = line_break(rest) else {
                        break;
                    };
                    rest = after;
                    breaks += 1;
                }
                match breaks {
                    1 => out.push(' '),
                    breaks => out.extend(iter::repeat_n('\n', breaks - 1)),
                }
            },
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// The lines of `text` without their line breaks, each with the byte of
/// `text` it starts at.
fn split_lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut rest = Some(text);
    iter::from_fn(move || {
        let line = rest?;
        let end = line.find(['\r', '\n']).unwrap_or(line.len());
        rest = line_break(&line[end..]);
        Some((text.len() - line.len(), &line[..end]))
    })
}

/// The text after the line break that starts `text`, `\r\n` as one, or
/// `None` when no line break starts it.
fn line_break(text: &str) -> Option<&str> {
    text.strip_prefix("\r\n")
        .or_else(|| text.strip_prefix('\n'))
        .or_else(|| text.strip_prefix('\r'))
}

/// Pushes onto `out` a line break for each empty line at the start of `text`,
/// the text after an escaped line break, and answers the text of the next
/// line past its leading blank space.
fn escaped_break<'t>(mut text: &'t str, out: &mut String) -> &'t str {
    loop {
        text = text.trim_start_matches([' ', '\t']);
        let Some(after) = line_break(text) else {
            return text;
        };
        out.push('\n');
        text = after;
    }
}

/// Pushes onto `out` the character the escape at the start of `text`, the
/// text after a `\`, spells, and answers the text after the escape.
///
/// An escape YAML does not define, and a hex escape short of its digits,
/// keep their text as written.
fn escape<'t>(text: &'t str, out: &mut String) -> &'t str {
    let Some(code) = text.chars().next() else {
        out.push('\\');
        return text;
    };
    let rest = &text[code.len_utf8()..];
    let digits = match code {
        'x' => 2,
        'u' => 4,
        'U' => 8,
        _ => 0,
    };
    let hex = rest
        .get(..digits)
        .filter(|hex| !hex.is_empty() && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .and_then(|hex| u32::from_str_radix(hex, 16).ok())
        .and_then(char::from_u32);
    if let Some(hex) = hex {
        out.push(hex);
        return &rest[digits..];
    }

    let spelled = match code {
        '0' => '\0',
        'a' => '\u{7}',
        'b' => '\u{8}',
        't' | '\t' => '\t',
        'n' => '\n',
        'v' => '\u{b}',
        'f' => '\u{c}',
        'r' => '\r',
        'e' => '\u{1b}',
        ' ' => ' ',
        '"' => '"',
        '/' => '/',
        '\\' => '\\',
        'N' => '\u{85}',
        '_' => '\u{a0}',
        'L' => '\u{2028}',
        'P' => '\u{2029}',
        _ => {
            out.push('\\');
            out.push(code);
            return rest;
        },
    };
    out.push(spelled);
    rest
}

/// The lines of a folded block scalar, joined as YAML folds them.
///
/// Two lines of text join with a space, but each empty line between them
/// reads as a line break, and the breaks around a line indented past the
/// others stay.
fn folded<'t>(lines: impl Iterator<Item = &'t str>) -> String {
    let indented = |line: &str| line.starts_with([' ', '\t']);
    let mut out = String::new();
    let mut previous: Option<&str> = None;
    let mut empty = 0;
    for line in lines {
        if line.is_empty() {
            empty += 1;
            continue;
        }

        let breaks = match previous {
            Some(previous) if indented(previous) || indented(line) => empty + 1,
            Some(_) if empty == 0 => {
                out.push(' ');
                0
            },
            _ => empty,
        };
        out.extend(iter::repeat_n('\n', breaks));
        out.push_str(line);
        previous = Some(line);
        empty = 0;
    }
    out
}

/// The role of `node`, which stands in the field `field` of `parent`, a
/// node and its role, or is the tree's root when `parent` is `None`.
///
/// A pair's key field holds a key and its value field a value, the nearest
/// pair deciding. A node directly in a flow mapping is a key with no value,
/// as `a` in `{a, b: 1}`. Any other node takes its parent's role.
fn role_of(parent: Option<(Node<'_>, Role)>, field: Option<&str>, node: Node<'_>) -> Role {
    if node.is_error() {
        return Role::Error;
    }
    let Some((parent, role)) = parent else {
        return Role::Value;
    };

    match field {
        Some("key") if is_pair(parent) => Role::Key,
        Some("value") if is_pair(parent) => Role::Value,
        _ if parent.kind() == "flow_mapping" && node.kind() == "flow_node" => Role::Key,
        _ => role,
    }
}

/// The kind of the token of a leaf of the grammar's `kind` in the role
/// `role`, or `None` for a leaf that takes no token, as a directive's parts.
fn leaf_kind(kind: &str, role: Role) -> Option<TokenKind> {
    let kind = match (kind, role) {
        (_, Role::Error) => TokenKind::Error,
        ("comment", _) => TokenKind::Comment,
        (":" | "-" | "," | "[" | "]" | "{" | "}" | "?" | "|" | ">" | "---" | "...", _) => {
            TokenKind::Punct
        },
        ("&" | "anchor_name" | "*" | "alias_name" | "tag", _) => TokenKind::TypeName,
        ("integer_scalar" | "float_scalar", _) => TokenKind::Number,
        ("boolean_scalar" | "null_scalar", _) => TokenKind::Literal,
        ("escape_sequence", _) => TokenKind::Escape,
        ("string_scalar" | "timestamp_scalar", Role::Key) => TokenKind::Key,
        ("string_scalar" | "timestamp_scalar", _) => TokenKind::String,
        ("\"" | "'", Role::Key) => TokenKind::KeyQuote,
        ("\"" | "'", _) => TokenKind::StringQuote,
        _ => return None,
    };
    Some(kind)
}

/// `range` of `text` less the blank space at its ends.
fn trimmed(text: &str, range: Range<usize>) -> Range<usize> {
    let slice = text.get(range.clone()).unwrap_or_default();
    let start = range.start + (slice.len() - slice.trim_start_matches(BLANK).len());
    start..start + slice.trim_matches(BLANK).len()
}

#[cfg(test)]
mod tests {
    use super::{grammar, read};
    use crate::test_fixture::table::FORMATS_YAML;
    use rust_decimal::Decimal;
    use std::{collections::HashSet, iter, ops::Range, sync::Arc};
    use stoat_kit::{
        diag::{Code, Diagnostic},
        doc::{
            Doc, Form, Format, NodeRef,
            json::{self, Dialect},
            problem::{Level, Problem, ProblemKind},
            token::TokenKind,
        },
        edit::{self, TextEdit},
        mutate, plan,
        run::{self, Event, RunOptions},
        shape::{self, Ink, Profile, RowTag, TreeRoot, ValueSpan},
        sink::Schema,
        source::{Catalog, DocRelation, Relation, Row, SourceError, SourceName, SourceOption},
        span::Span,
        style,
        syntax::parser,
        value::{Kind, Scalar, Value},
    };
    use stoat_language::LanguageRegistry;

    /// The CI file of the board's StructFormats frame, a job that merges its
    /// defaults and overrides one, then a second document.
    const CI_YAML: &str = "\
defaults: &defaults
  runs-on: nixos
  timeout: 30
jobs:
  test:
    <<: *defaults
    timeout: 45
    run: cargo test --workspace  # all crates
  lint: {}
---
x: 1
";

    /// A catalog that answers its document to a query with no `from`, as a
    /// table over its own file does.
    struct Own(Arc<Doc>);

    impl Catalog for Own {
        fn implied(&self) -> Option<Arc<dyn Relation>> {
            Some(Arc::new(DocRelation(Arc::clone(&self.0))))
        }

        fn resolve(
            &self,
            _: SourceName<'_>,
            _: &[SourceOption],
        ) -> Result<Arc<dyn Relation>, SourceError> {
            Err(SourceError::Unknown)
        }
    }

    fn doc(text: &str) -> Arc<Doc> {
        let yaml = grammar(&LanguageRegistry::deferred()).expect("the YAML grammar");
        read("t.yaml", Arc::from(text), &yaml)
    }

    fn child(node: &NodeRef, key: &str) -> NodeRef {
        node.child(key).expect("an entry of the key")
    }

    /// The string each value under `node` reads as, in order.
    fn strings(node: &NodeRef) -> Vec<Option<String>> {
        node.children()
            .iter()
            .map(|child| match child.scalar() {
                Some(Scalar::Str(text)) => Some(text.to_string()),
                _ => None,
            })
            .collect()
    }

    /// Each scalar at or under `node`, by its path and its value.
    fn scalars(node: &NodeRef) -> Vec<String> {
        match node.scalar() {
            Some(scalar) => vec![format!("{} {scalar:?}", node.path())],
            None => node.children().iter().flat_map(scalars).collect(),
        }
    }

    /// The warning on the alias `*x` at `alias` that reads no anchor.
    fn missing_anchor(alias: Range<usize>) -> Problem {
        Problem {
            kind: ProblemKind::MissingAnchor,
            level: Level::Warning,
            span: alias,
            message: "no anchor `x` above".to_string(),
            fix: None,
        }
    }

    fn messages(doc: &Doc) -> impl Iterator<Item = &str> {
        doc.problems().iter().map(|problem| &*problem.message)
    }

    /// The first value at or under `node` that the text spells with nothing.
    fn unspelled(node: &NodeRef) -> Option<NodeRef> {
        match node.span().is_empty() {
            true => Some(node.clone()),
            false => node.children().iter().find_map(unspelled),
        }
    }

    /// `text` with `edits` spliced in from the last to the first, so the ranges
    /// of the edits before each one still hold.
    fn applied(text: &str, edits: &[TextEdit]) -> String {
        let mut edited = text.to_string();
        for edit in edits.iter().rev() {
            edited.replace_range(edit.range.clone(), &edit.text);
        }
        edited
    }

    /// The rows that `query` gives over `text`.
    fn rows_of(text: &str, query: &str) -> Vec<Row> {
        let plan =
            plan::plan(&parser::parse(query).node, &Own(doc(text))).expect("the query plans");
        run::run(&plan, RunOptions::default())
            .flat_map(|event| match event {
                Event::Rows(rows) => rows,
                _ => Vec::new(),
            })
            .collect()
    }

    /// The path and the words of each schema note of `text`.
    fn schema_notes(text: &str) -> Vec<(String, String)> {
        let doc = doc(text);
        shape::doc_notes(&doc)
            .into_iter()
            .filter_map(|note| Some((doc.get(note.node)?.path(), note.text)))
            .collect()
    }

    /// `text` once `query`, which ends in `set`, has written into it, or why it
    /// is refused. The text must read with no problem but those it had.
    fn try_set(text: &str, query: &str) -> Result<String, Diagnostic> {
        let read = doc(text);
        let plan = plan::plan(&parser::parse(query).node, &Own(Arc::clone(&read)))
            .expect("the query plans");
        let write = match run::run(&plan, RunOptions::default()).last() {
            Some(Event::Done(summary)) => summary.write.expect("the query ends in set"),
            Some(Event::Error(refusal)) => return Err(refusal),
            _ => panic!("{query:?} ends without Done"),
        };
        let edited = applied(text, &write.text_edits());

        assert!(
            messages(&doc(&edited)).eq(messages(&read)),
            "{edited:?} should read"
        );
        Ok(edited)
    }

    /// The text [`try_set`] answers for a `set` that nothing refuses.
    fn set_over(text: &str, query: &str) -> String {
        try_set(text, query).expect("the set writes")
    }

    /// The tokens of `doc` in text order, each by its kind and its text.
    fn colors(doc: &Arc<Doc>) -> Vec<(TokenKind, &str)> {
        doc.tokens_in(0..doc.text().len())
            .iter()
            .map(|token| (token.kind, &doc.text()[token.span()]))
            .collect()
    }

    /// The board's CI file reads two documents, the first merging its
    /// defaults into a job whose own `timeout` overrides the merged one.
    #[test]
    fn the_board_file_reads_two_documents_with_its_merge() {
        let doc = doc(CI_YAML);
        let first = doc.record(0).expect("the first document");
        let test = child(&child(&first, "jobs"), "test");
        let entries = test.entries();

        assert_eq!(
            (
                doc.record_count(),
                doc.root().form(),
                child(&first, "defaults").anchor(),
                doc.problems(),
            ),
            (2, Form::Documents, Some("defaults"), &[][..]),
        );
        assert_eq!(
            entries
                .iter()
                .map(|(key, node)| (
                    &**key,
                    node.form(),
                    node.alias(),
                    node.aliased(),
                    node.scalar(),
                ))
                .collect::<Vec<_>>(),
            [
                (
                    "<<",
                    Form::Merge,
                    Some("defaults"),
                    false,
                    Some(Scalar::Null)
                ),
                (
                    "runs-on",
                    Form::Merged,
                    Some("defaults"),
                    true,
                    Some(Scalar::Str("nixos")),
                ),
                (
                    "timeout",
                    Form::Overrides,
                    Some("defaults"),
                    false,
                    Some(Scalar::Int(45))
                ),
                (
                    "run",
                    Form::Plain,
                    None,
                    false,
                    Some(Scalar::Str("cargo test --workspace")),
                ),
            ],
        );
    }

    /// A `...` ends the document before it, a broken one too. One with no document
    /// before it opens none, while a `---` opens one also with no value after it.
    #[test]
    fn a_stray_document_end_is_no_document() {
        let read = |text: &str| {
            let doc = doc(text);
            let records = doc.records().map(|record| record.text().to_string());
            (doc.root().form(), records.collect::<Vec<_>>())
        };
        let texts = |texts: &[&str]| texts.iter().map(|text| text.to_string()).collect();

        assert_eq!(
            [
                "a: 1\n...\n# c\n...\n---\nb: 2\n",
                "...\n--- 1\n... # c\n...\n",
                "a: 1\n...\n---\n...\n",
                "# c\n...\n",
                "{a: 1\n# c\n...\n...\n---\nb: 2\n",
                "{a: 1\n---\nb: 2\n...\n...\n",
            ]
            .map(read),
            [
                (Form::Documents, texts(&["a: 1", "b: 2"])),
                (Form::Plain, texts(&["1"])),
                (Form::Documents, texts(&["a: 1", ""])),
                (Form::Plain, texts(&[])),
                (Form::Documents, texts(&["", "b: 2"])),
                (Form::Plain, texts(&["b: 2"])),
            ],
        );
    }

    /// An alias reads as a copy of its anchor's value, its top at the alias.
    #[test]
    fn an_alias_reads_as_its_anchors_value() {
        let doc = doc("a: &x [1, 2]\nb: *x\n");
        let b = child(&doc.root(), "b");
        let items = b.children();

        assert_eq!(
            (
                items.iter().map(NodeRef::scalar).collect::<Vec<_>>(),
                b.form(),
                b.span(),
                b.alias(),
            ),
            (
                vec![Some(Scalar::Int(1)), Some(Scalar::Int(2))],
                Form::Alias,
                16..18,
                Some("x"),
            ),
        );
    }

    /// An alias of a key reads the key by the core schema, and a key that is a
    /// collection as its text. No node holds a key, so the alias has no original.
    #[test]
    fn an_alias_of_a_key_reads_the_key() {
        let keys = [
            ("&y k", Scalar::Str("k")),
            ("&y 12", Scalar::Int(12)),
            ("&y 0x1F", Scalar::Int(31)),
            ("&y 1.5", Scalar::Decimal(Decimal::new(15, 1))),
            ("&y true", Scalar::Bool(true)),
            ("&y ", Scalar::Null),
            ("&y '12'", Scalar::Str("12")),
            ("? &y |\n  a b\n", Scalar::Str("a b\n")),
            (r#"!t &y "\x41 b""#, Scalar::Str("A b")),
            ("&y [a, b]", Scalar::Str("[a, b]")),
        ];
        for (key, value) in keys {
            let doc = doc(&format!("a: &y 0\n{key}: 1\nd: *y\n"));
            let alias = child(&doc.root(), "d");
            assert_eq!(
                (alias.scalar(), alias.form(), alias.alias()),
                (Some(value), Form::Alias, Some("y")),
                "an alias of {key:?} should read it"
            );
            assert!(
                alias.aliased() && alias.original().is_none(),
                "an alias of {key:?} should be a copy of no node"
            );
        }

        let read = |text: &str| scalars(&doc(text).root()).join(", ");
        assert_eq!(
            [
                "&y k: *y\n",
                "&y k: &y 2\nd: *y\n",
                "[{&y k, d: *y}, &y j: 1, *y ]\n",
                "x: &x {}\n&y <<: *x\nd: *y\n",
            ]
            .map(read),
            [
                r#"$.k Str("k")"#,
                "$.k Int(2), $.d Int(2)",
                r#"$[0].k Null, $[0].d Str("k"), $[1].j Int(1), $[2] Str("j")"#,
                r#"$.`<<` Null, $.d Str("<<")"#,
            ],
        );
    }

    /// A key that is an alias has the text of the scalar it reads, and one that is a
    /// block scalar its string. An alias of a collection keeps the text it is written
    /// with, and so does one with no anchor above it in its document.
    #[test]
    fn a_key_reads_the_scalar_it_copies() {
        let keys = |text: &str| -> Vec<String> {
            let read = doc(text);
            let last = read.records().last().expect("a document").entries();
            last.into_iter().map(|(key, _)| key.to_string()).collect()
        };
        let cases: [(&str, &[&str]); 17] = [
            ("a: &x k\n*x : 1\n", &["a", "k"]),
            ("a: &x '1, 2'\n*x : 1\n", &["a", "1, 2"]),
            ("a: &x 0x1F\n*x : 1\n", &["a", "0x1F"]),
            ("a: &x >-\n  b\n  c\n*x : 1\n", &["a", "b c"]),
            ("a: &x\n*x : 1\n", &["a", ""]),
            ("a: &x k\nb: &x j\n*x : &x l\n", &["a", "b", "j"]),
            ("&x a: 1\nb: 2\n? *x\n: 3\n", &["a", "b", "a"]),
            (
                "m: &m {k: 1}\n<<: *m\na: &x k\n*x : 2\n",
                &["m", "<<", "a", "k"],
            ),
            ("a: &y {b: &x k}\n*x : 1\n", &["a", "k"]),
            ("a: &x k\nb: &x [j]\n*x : 1\n", &["a", "b", "*x"]),
            ("*x : 1\na: &x k\n", &["*x", "a"]),
            ("a: &x k\n---\n*x : 1\n", &["*x"]),
            ("a: &x k\n---\na: &x j\n*x : 1\n", &["a", "j"]),
            ("a: &x k\n*x : 1\n---\n*x : 1\n", &["*x"]),
            (
                "a: &x k\n*x : 1\n---\na:\n  b: &x |2\n      j\n*x : 1\n",
                &["a", "  j\n"],
            ),
            ("? |\n  a\n  b\n: 1\n", &["a\nb\n"]),
            ("? >-\n  a\n  b\n: 1\n", &["a b"]),
        ];

        assert_eq!(
            cases.map(|(text, _)| keys(text)),
            cases.map(|(_, keys)| keys)
        );
        assert_eq!(
            set_over("a: &x k\n*x : 2\n", "set {k = 5}"),
            "a: &x k\n*x : 5\n",
        );
    }

    /// Each document of a stream has anchors of its own, so an alias reads none of a
    /// document above it.
    #[test]
    fn an_anchor_ends_with_its_document() {
        let doc = doc("a: &x 1\nb: *x\n...\nb: *x\n---\na: &x 2\nb: *x\n---\nb: *x\n");
        assert_eq!(
            (scalars(&doc.root()), doc.problems()),
            (
                [
                    "$[0].a Int(1)",
                    "$[0].b Int(1)",
                    "$[1].b Null",
                    "$[2].a Int(2)",
                    "$[2].b Int(2)",
                    "$[3].b Null",
                ]
                .map(String::from)
                .to_vec(),
                [21..23, 49..51].map(missing_anchor).as_slice(),
            ),
        );
    }

    /// An alias whose name no anchor above it in its document has is a warning at the
    /// alias, wherever it stands. One inside the value of its anchor is none, since a
    /// YAML loader takes it.
    #[test]
    fn an_alias_with_no_anchor_above_it_is_a_warning() {
        let missing = [
            ("a: *x\n", 3..5),
            ("a: *x\nb: &x 1\nc: *x\n", 3..5),
            ("[&y 1, {b: *y, c: *x}]\n", 18..20),
            ("a: {<<: *x}\n", 8..10),
            ("a: {<<: [{b: 1}, *x]}\n", 17..19),
            ("*x : 1\n", 0..2),
        ];
        assert_eq!(
            missing
                .clone()
                .map(|(text, _)| doc(text).problems().to_vec()),
            missing.map(|(_, alias)| vec![missing_anchor(alias)]),
        );

        let read = [
            "a: &x [*x]\n",
            "{&x a: 1, b: *x}\n",
            "? [&x a]\n: *x\n",
            "a: '*x' # *x\n",
        ];
        assert_eq!(
            read.map(|text| doc(text).problems().to_vec()),
            read.map(|_| Vec::new()),
        );
    }

    /// A line half typed above an anchor can take it into a stretch that the grammar
    /// cannot place, which makes no alias below it a warning.
    #[test]
    fn a_broken_stretch_keeps_its_anchors() {
        let doc = doc("a:\n  k: 1\n  j\n  b: [&x, &z 1]\nc: [*x, *z, *y]\n");
        let messages: Vec<&str> = messages(&doc).collect();
        assert_eq!(messages, ["syntax error", "no anchor `y` above"]);
    }

    /// A plain scalar reads by the core schema, so a date is a string, and a
    /// quoted one reads its escapes. A number with a point or past 64 bits is a
    /// decimal, one with an exponent a float, and a hex number past 64 bits a
    /// string.
    #[test]
    fn scalars_read_their_core_schema_kinds() {
        let doc = doc(concat!(
            r#"[1, 0x1F, 0o17, 1.5, -.inf, true, ~, 2026-10-31, "a\tb", 'it''s', plain, "#,
            "99999999999999999999, 1e3, +.5, -1.5, +5, -99999999999999999999, +.inf, ",
            "0xFFFFFFFFFFFFFFFF]",
        ));
        let items = doc.root().children();
        let wide = Decimal::from(99_999_999_999_999_999_999_u128);

        assert_eq!(
            items.iter().map(NodeRef::scalar).collect::<Vec<_>>(),
            [
                Some(Scalar::Int(1)),
                Some(Scalar::Int(31)),
                Some(Scalar::Int(15)),
                Some(Scalar::Decimal(Decimal::new(15, 1))),
                Some(Scalar::Float(f64::NEG_INFINITY)),
                Some(Scalar::Bool(true)),
                Some(Scalar::Null),
                Some(Scalar::Str("2026-10-31")),
                Some(Scalar::Str("a\tb")),
                Some(Scalar::Str("it's")),
                Some(Scalar::Str("plain")),
                Some(Scalar::Decimal(wide)),
                Some(Scalar::Float(1000.0)),
                Some(Scalar::Decimal(Decimal::new(5, 1))),
                Some(Scalar::Decimal(Decimal::new(-15, 1))),
                Some(Scalar::Int(5)),
                Some(Scalar::Decimal(-wide)),
                Some(Scalar::Float(f64::INFINITY)),
                Some(Scalar::Str("0xFFFFFFFFFFFFFFFF")),
            ],
        );
    }

    /// A tab ends a plain scalar as a space does, and between two words it is a
    /// part of the text.
    #[test]
    fn a_tab_after_a_scalar_is_no_part_of_it() {
        let items = doc("- 80\t# http\n- true\t\n- ~ \t \n- [1.5\t, 1\t2]\n")
            .root()
            .children();
        let read = |node: &NodeRef| (node.text().to_string(), Value::Node(node.clone()).kind());

        assert_eq!(
            [&items[..3], &items[3].children()]
                .concat()
                .iter()
                .map(read)
                .collect::<Vec<_>>(),
            [
                ("80", Kind::Int),
                ("true", Kind::Bool),
                ("~", Kind::Null),
                ("1.5", Kind::Decimal),
                ("1\t2", Kind::String),
            ]
            .map(|(text, kind)| (text.to_string(), kind)),
        );
    }

    /// Kit reads no hex and no octal number and no leading `+`, so a query takes
    /// the number each of them means.
    #[test]
    fn a_number_writes_into_a_query_as_kit_reads_it() {
        let literals: Vec<_> = doc("[0x1F, 0o17, +5, +.5e1, 1.5e3]")
            .root()
            .children()
            .into_iter()
            .map(|node| edit::literal(&Value::Node(node)))
            .collect();
        assert_eq!(literals, ["31", "15", "5", "5.0f", "1.5e3"]);
    }

    /// A quoted or plain scalar over several lines folds its line breaks, and
    /// an escaped line break joins its lines.
    #[test]
    fn a_flow_scalar_folds_its_lines() {
        let doc = doc(concat!(
            "- \"x\\\n  y\"\n",
            "- \"p\n\n  q\"\n",
            "- 'it''s\n  folded'\n",
            "- \"\\x41\\u00e9\\t\\\n\n  z\"\n",
            "- one\n  two\n",
        ));

        assert_eq!(
            strings(&doc.root()),
            ["xy", "p\nq", "it's folded", "A\u{e9}\t\nz", "one two"]
                .map(|text| Some(text.to_string())),
        );
    }

    /// The digit of a header counts from the column of the entry that a reader
    /// sees. The mark a file can start with takes no column, and a lone `\r`
    /// starts a line.
    #[test]
    fn a_block_scalar_after_a_byte_order_mark_reads_its_digit() {
        let texts = [
            "a: |2\n    x\n",
            "  a: |2\n      x\n",
            "\u{feff}a: |2\n    x\n",
            "b: 1\ra: |2\n    x\n",
        ];
        assert_eq!(
            texts.map(|text| strings(&doc(text).root()).pop().flatten()),
            texts.map(|_| Some("  x\n".to_string())),
        );
    }

    /// The digit of a header counts from the innermost entry that holds the scalar, in
    /// each document of a stream.
    #[test]
    fn a_digit_counts_from_the_entry_that_holds_its_scalar() {
        let doc = doc(concat!(
            "a: |2\n    x\n",
            "---\n",
            "- b:\n    c: |2\n        y\n",
            "- - |2\n      z\n",
        ));

        assert_eq!(
            scalars(&doc.root()),
            [
                "$[0].a Str(\"  x\\n\")",
                "$[1][0].b.c Str(\"  y\\n\")",
                "$[1][1][0] Str(\"  z\\n\")",
            ],
        );
    }

    /// A literal block scalar keeps its line breaks and a folded one joins
    /// its lines, each ending as its header says. The first line with more than
    /// spaces sets the indent, and a line of spaces is empty up to there.
    #[test]
    fn a_block_scalar_keeps_or_folds_its_lines() {
        let blank = doc("- |+\n    \n\n");
        let doc = doc(concat!(
            "- |\n  a\n   b\n\n",
            "- |\n  c \n    \n\n",
            "- >\n  one\n  two\n\n  three\n    four\n",
            "- |-\n  k\n",
            "- |+\n  k\n\n\n",
            "- |+\n\n\n",
            "- |2\n     x\n   y\n",
            "- |\n \n  \t\n     \n    x\n",
            "- |\r  p\r\r  q \r",
            "- >\n  z",
        ));

        assert_eq!(
            [strings(&doc.root()), strings(&blank.root())].concat(),
            [
                "a\n b\n",
                "c \n  \n",
                "one two\nthree\n  four\n",
                "k",
                "k\n\n\n",
                "\n\n",
                "   x\n y\n",
                "\n\t\n   \n  x\n",
                "p\n\nq \n",
                "z",
                "\n\n",
            ]
            .map(|text| Some(text.to_string())),
        );
    }

    /// A comment on the line of a block scalar's header is no part of the text, and
    /// neither is one below it that stands left of the text, or left of the longest
    /// line of spaces where there is no text. A value put over the scalar leaves the
    /// one below.
    #[test]
    fn a_comment_beside_a_block_scalar_is_no_part_of_it() {
        let doc = doc(concat!(
            "- | # n\n      a\n",
            "- |- # n\n\n    \n     # b\n",
            "- |\n\n  \n \n   c\n # n\n",
            "- |\r\n   d\r\n # n\r\n",
            "- |\n    \n  # n\n",
        ));

        assert_eq!(doc.problems(), []);
        assert_eq!(
            strings(&doc.root()),
            ["a\n", "\n\n# b", "\n\n\nc\n", "d\n", ""].map(|text| Some(text.to_string())),
        );
        assert_eq!(
            [
                "b: |\r\n    x\r\n  # n\r\nc: 1\r\n",
                "b: | # m\n\n      x\n  # n\nc: 1\n",
            ]
            .map(|text| set_over(text, "set {b = 5}")),
            ["b: 5\r\n  # n\r\nc: 1\r\n", "b: 5\n  # n\nc: 1\n"].map(String::from),
        );
    }

    /// A broken file reads the entries the grammar could place, with a
    /// syntax error over the text it could not, a stray closer after the last
    /// document included.
    #[test]
    fn a_broken_file_reads_what_parses() {
        let broken = doc("a: 1\nb: [1, 2\nc: 3\n");
        let stray = doc("a: 1\n---\n]\n");
        let problems = |doc: &Arc<Doc>| {
            doc.problems()
                .iter()
                .map(|problem| (problem.kind, problem.span.clone(), problem.message.clone()))
                .collect::<Vec<_>>()
        };
        let entries = broken.root().entries();
        let syntax = |span| vec![(ProblemKind::Syntax, span, "syntax error".to_string())];

        assert_eq!(
            entries
                .iter()
                .map(|(key, node)| (&**key, node.scalar()))
                .collect::<Vec<_>>(),
            [("a", Some(Scalar::Int(1))), ("b", Some(Scalar::Null))],
        );
        assert_eq!(
            [problems(&broken), problems(&stray)],
            [syntax(8..18), syntax(9..10)],
        );
    }

    /// A list may stand in the column of its own key, so a dash there starts
    /// the next item or the next key.
    #[test]
    fn a_key_with_a_dash_ends_a_list_in_its_column() {
        let doc = doc("steps:\n- 4\n-O2: fast\nname: demo\n");

        assert_eq!(
            (doc.error_count(), scalars(&doc.root())),
            (
                0,
                vec![
                    "$.steps[0] Int(4)".to_string(),
                    "$.`-O2` Str(\"fast\")".to_string(),
                    "$.name Str(\"demo\")".to_string(),
                ],
            ),
        );
    }

    /// An item that lacks the blank behind its dash is an error, and the keys
    /// below its list read.
    ///
    /// An item with a colon looks like a key. The line below shows what it is,
    /// since neither an item nor a key further in can follow a key whose value
    /// is plain text.
    #[test]
    fn an_item_with_no_blank_behind_its_dash_keeps_the_keys_below_it() {
        let items: [(&str, &[&str]); 4] = [
            ("-http://x # a: b", &["-http://x # a: b"]),
            ("-uses: b\n- 5", &["-uses: b\n- 5"]),
            ("-uses: b\n  with: c", &["-uses: b\n  with: c"]),
            ("-uses: -1\n\n# n\n  with: c", &["-uses: -1", "with: c"]),
        ];

        for (item, errors) in items {
            let doc = doc(&format!("steps:\n- 4\n{item}\nname: demo\n"));
            let found: Vec<&str> = doc
                .problems()
                .iter()
                .map(|problem| &doc.text()[problem.span.clone()])
                .collect();

            assert_eq!(
                (found.as_slice(), scalars(&doc.root())),
                (
                    errors,
                    vec![
                        "$.steps[0] Int(4)".to_string(),
                        "$.name Str(\"demo\")".to_string(),
                    ],
                ),
            );
        }
    }

    /// A string in quotes goes on in any column below its first line, whatever
    /// that line starts with.
    #[test]
    fn a_string_in_quotes_goes_on_in_the_column_of_its_key() {
        for (value, text) in [
            ("'x\ny'", "x y"),
            ("\"x\n\\x41\"", "x A"),
            ("\"x\n..\\\"y\"", "x ..\"y"),
        ] {
            let doc = doc(&format!("a: {value}\nb: 1\nc: 2\n"));

            assert_eq!(
                (doc.error_count(), scalars(&doc.root())),
                (
                    0,
                    vec![
                        format!("$.a Str({text:?})"),
                        "$.b Int(1)".to_string(),
                        "$.c Int(2)".to_string(),
                    ],
                ),
            );
        }
    }

    /// A string that nothing closes is one error, and the keys below its item
    /// read. The quote of a string further down does not close it.
    #[test]
    fn a_string_with_no_end_keeps_the_keys_below_it() {
        for quote in ["\"", "'"] {
            for (open, below, read) in [
                ("'x", "z", "z"),
                ("'x\n  y", "' z'", " z"),
                ("\n    'x", "'#z'", "#z"),
            ] {
                let text = format!("first: 1\nsteps:\n- run: {open}\n- run: {below}\nlast: 1\n");
                let doc = doc(&text.replace('\'', quote));

                assert_eq!(
                    (doc.error_count(), scalars(&doc.root())),
                    (
                        1,
                        vec![
                            "$.first Int(1)".to_string(),
                            "$.steps[0].run Null".to_string(),
                            format!("$.steps[1].run Str({read:?})"),
                            "$.last Int(1)".to_string(),
                        ],
                    ),
                );
            }
        }
    }

    /// A line whose indent fits no block is one error, and the keys in quotes
    /// below it read.
    #[test]
    fn a_line_between_two_blocks_keeps_the_keys_in_quotes_below_it() {
        let doc = doc("\"a\":\n  \"b\": 1\n \"c\": 2\n  \"d\": 3\n\"e\": 4\n");

        assert_eq!(
            (doc.error_count(), scalars(&doc.root())),
            (
                1,
                vec![
                    "$.a.b Int(1)".to_string(),
                    "$.a.d Int(3)".to_string(),
                    "$.e Int(4)".to_string(),
                ],
            ),
        );
    }

    /// A flow collection keeps the bytes of its brackets and of the comma
    /// after each entry but its last, a merge entry's comma among them.
    #[test]
    fn a_flow_collection_keeps_its_brackets_and_commas() {
        let doc = doc("d: &d {p: 1}\nk: {a: 1, b: [2, 3]}\nm: {<<: *d, x: 2}\n");
        let root = doc.root();
        let k = child(&root, "k");
        let shape = |node: &NodeRef| {
            (
                node.open_bracket(),
                node.close_bracket(),
                node.children()
                    .iter()
                    .map(NodeRef::separator)
                    .collect::<Vec<_>>(),
            )
        };

        assert_eq!(
            [shape(&k), shape(&child(&k, "b")), shape(&child(&root, "m"))],
            [
                (Some(16..17), Some(32..33), vec![Some(21..22), None]),
                (Some(26..27), Some(31..32), vec![Some(28..29), None]),
                (Some(37..38), Some(50..51), vec![Some(44..45), None, None]),
            ],
        );
    }

    /// A value nested past the limit reads as a null with an error, so a text
    /// of many open brackets cannot exhaust the stack.
    #[test]
    fn a_value_nested_too_deep_reads_as_null() {
        let doc = doc(&format!("{}{}", "[".repeat(600), "]".repeat(600)));
        let chain: Vec<NodeRef> = iter::successors(Some(doc.root()), |node| node.at(0)).collect();
        let kinds = doc
            .problems()
            .iter()
            .map(|problem| (problem.kind, problem.span.clone()))
            .collect::<Vec<_>>();

        assert_eq!(
            (chain.len(), chain.last().and_then(NodeRef::scalar), kinds),
            (
                513,
                Some(Scalar::Null),
                vec![(ProblemKind::TooDeep, 512..513)]
            ),
        );
    }

    /// A pair colors its key apart from its value, and its anchor and its
    /// comment by their own kinds.
    #[test]
    fn a_pair_colors_its_key_its_anchor_and_its_comment() {
        let doc = doc("defaults: &defaults  # base\n  timeout: 30");

        assert_eq!(
            colors(&doc),
            [
                (TokenKind::Key, "defaults"),
                (TokenKind::Punct, ":"),
                (TokenKind::TypeName, "&"),
                (TokenKind::TypeName, "defaults"),
                (TokenKind::Comment, "# base"),
                (TokenKind::Key, "timeout"),
                (TokenKind::Punct, ":"),
                (TokenKind::Number, "30"),
            ],
        );
    }

    /// A quoted scalar colors its quotes, the runs of its text, and its
    /// escapes apart, and a run keeps its spaces.
    #[test]
    fn a_quoted_scalar_splits_at_its_escapes() {
        let doc = doc("k: \"a\\tb\"\nj: ' c '\n");

        assert_eq!(
            colors(&doc),
            [
                (TokenKind::Key, "k"),
                (TokenKind::Punct, ":"),
                (TokenKind::StringQuote, "\""),
                (TokenKind::String, "a"),
                (TokenKind::Escape, "\\t"),
                (TokenKind::String, "b"),
                (TokenKind::StringQuote, "\""),
                (TokenKind::Key, "j"),
                (TokenKind::Punct, ":"),
                (TokenKind::StringQuote, "'"),
                (TokenKind::String, " c "),
                (TokenKind::StringQuote, "'"),
            ],
        );
    }

    /// A collection that is a key colors its text as a key's, and so does a
    /// flow mapping's key with no value.
    #[test]
    fn a_collection_key_and_a_bare_key_color_as_keys() {
        let doc = doc("? [a]\n: {b, c: 1}\n");

        assert_eq!(
            colors(&doc),
            [
                (TokenKind::Punct, "?"),
                (TokenKind::Punct, "["),
                (TokenKind::Key, "a"),
                (TokenKind::Punct, "]"),
                (TokenKind::Punct, ":"),
                (TokenKind::Punct, "{"),
                (TokenKind::Key, "b"),
                (TokenKind::Punct, ","),
                (TokenKind::Key, "c"),
                (TokenKind::Punct, ":"),
                (TokenKind::Number, "1"),
                (TokenKind::Punct, "}"),
            ],
        );
    }

    /// A block scalar colors its header and its comment apart from its text,
    /// and a tag colors as a type name.
    #[test]
    fn a_block_scalar_colors_its_header_apart_from_its_text() {
        let doc = doc("- >- # c\n  x y\n- !!str true\n...\n");

        assert_eq!(
            colors(&doc),
            [
                (TokenKind::Punct, "-"),
                (TokenKind::Punct, ">-"),
                (TokenKind::Comment, "# c"),
                (TokenKind::String, "x y"),
                (TokenKind::Punct, "-"),
                (TokenKind::TypeName, "!!str"),
                (TokenKind::Literal, "true"),
                (TokenKind::Punct, "..."),
            ],
        );
    }

    /// The bytes of a stretch the grammar could not parse color as errors,
    /// those in no leaf among them, and so does a stray closer after the last
    /// document.
    #[test]
    fn a_broken_stretch_and_a_stray_closer_color_as_errors() {
        let broken = doc("a: 1\nb: [1, 2\nc: 3\n");
        let stray = doc("a: 1\n---\n]\n");

        assert_eq!(
            [colors(&broken), colors(&stray)],
            [
                vec![
                    (TokenKind::Key, "a"),
                    (TokenKind::Punct, ":"),
                    (TokenKind::Number, "1"),
                    (TokenKind::Key, "b"),
                    (TokenKind::Punct, ":"),
                    (TokenKind::Error, "["),
                    (TokenKind::Error, "1"),
                    (TokenKind::Error, ","),
                    (TokenKind::Error, "2"),
                    (TokenKind::Error, "c: 3"),
                ],
                vec![
                    (TokenKind::Key, "a"),
                    (TokenKind::Punct, ":"),
                    (TokenKind::Number, "1"),
                    (TokenKind::Punct, "---"),
                    (TokenKind::Error, "]"),
                ],
            ],
        );
    }

    /// A stream's documents are the tree's rows at depth 0, each labeled
    /// U+2014 at its `[n]` path, under no root row. No Path Column reads a
    /// stream, so documents of unlike keys raise no schema note.
    #[test]
    fn a_stream_has_no_root_row_and_labels_its_documents() {
        let rows: Vec<Row> = Arc::new(DocRelation(doc("a: 1\n---\nb: 2\n")))
            .scan()
            .collect();
        let none = HashSet::new();
        let tree: Vec<(String, String, Option<usize>)> =
            shape::tree_rows(&rows, &shape::columns(&rows), &none, &none, 2)
                .into_iter()
                .map(|row| (row.label, row.path, row.column))
                .collect();
        let row = |label: &str, path: &str| (label.to_string(), path.to_string(), None);

        assert_eq!(
            (shape::tree_root(&rows), shape::root_row(&rows), tree),
            (
                TreeRoot::Stream,
                None,
                vec![
                    row("\u{2014}", "[0]"),
                    row("a", "[0].a"),
                    row("\u{2014}", "[1]"),
                    row("b", "[1].b"),
                ],
            ),
        );
    }

    /// Documents of unlike keys, of unlike types under one key, and of unlike kinds
    /// raise no schema note. A list inside a document still does.
    #[test]
    fn a_stream_s_documents_are_not_held_against_each_other() {
        let mixed = ("$[0].a".to_string(), "mixed types".to_string());

        assert_eq!(
            [
                "a: 1\nc: x\n---\nc: 3\n---\n- 4\n",
                "a: [1, x]\n---\nb: 1\n"
            ]
            .map(schema_notes),
            [vec![], vec![mixed]],
        );
    }

    /// The values in the copy at an alias stand on the lines of the anchored value, which
    /// have the notes. The copy itself has a note of its own at the alias, and so has each
    /// entry that a merge key brings in through one. A record in the text of a merge key has
    /// its notes in that text alone.
    #[test]
    fn an_anchored_value_has_its_schema_notes_once() {
        let note = |path: &str, words: &str| (path.to_string(), words.to_string());
        let mixed = |path: &str| note(path, "mixed types");
        let large = |path: &str| note(path, "above 2^53: shown as typed, never rounded");

        assert_eq!(
            [
                "base: &base\n  ids: [1, a]\none: *base\ntwo: [*base]\nlast: [1, a]\n",
                "ids: &ids [1, a]\none: *ids\n",
                "base: &base\n  ids: [1, a]\n  net:\n    ids: [1, a]\njob:\n  <<: *base\n",
                "job:\n  <<:\n    ids: [1, a]\n    n: 9007199254740993\n",
                "ids: &ids [1, a]\njob:\n  <<: [{one: *ids}, {two: [1, a]}]\n  own: [1, a]\n",
            ]
            .map(schema_notes),
            [
                vec![mixed("$.base.ids"), mixed("$.last")],
                vec![mixed("$.ids"), mixed("$.one")],
                ["$.base.ids", "$.base.net.ids", "$.job.ids"]
                    .map(mixed)
                    .to_vec(),
                vec![mixed("$.job.`<<`.ids"), large("$.job.`<<`.n")],
                [
                    "$.ids",
                    "$.job.`<<`[0].one",
                    "$.job.`<<`[1].two",
                    "$.job.own",
                ]
                .map(mixed)
                .to_vec(),
            ],
        );
    }

    /// A stream's documents are its table's rows, one per document, with a
    /// column per key path any document holds and no cell where a document
    /// lacks the key.
    #[test]
    fn a_stream_is_a_row_per_document() {
        let rows: Vec<Row> = Arc::new(DocRelation(doc("a: 1\nb:\n  c: 2\n---\na: 3\n")))
            .scan()
            .collect();
        let columns = shape::columns(&rows);
        let names: Vec<&str> = columns.iter().map(|column| column.name.as_str()).collect();
        let cells: Vec<Vec<Option<String>>> = rows
            .iter()
            .map(|row| {
                columns
                    .iter()
                    .map(|column| {
                        shape::cell(row, column).map(|value| shape::cell_text(&value, false))
                    })
                    .collect()
            })
            .collect();
        let text = |text: &str| Some(text.to_string());

        assert_eq!(
            (names, cells),
            (
                vec!["a", "b.c"],
                vec![vec![text("1"), text("2")], vec![text("3"), None]],
            ),
        );
    }

    /// The grid and a table have a column for each entry that a merge key brings
    /// in, and none for its `<<`, also in a record inside a row. A query that gives
    /// the `<<` another name gets a column of that name.
    #[test]
    fn a_merge_key_has_no_column() {
        let columns_of = |(text, query): (&str, &str)| {
            let rows = rows_of(text, query);
            let grid = shape::columns(&rows);
            let names: Vec<&str> = grid.iter().map(|column| column.name.as_str()).collect();

            let mut schema = Schema::default();
            for row in &rows {
                schema.add(&row.value);
            }
            let table: Vec<String> = schema
                .finish(Span::new(0, 0))
                .expect("a table holds the rows")
                .iter()
                .map(|column| format!("{} {}", column.name, column.ty))
                .collect();

            let Profile { keys, warnings } = shape::profile(&grid, rows.len());
            let [names, table] = [names.join(", "), table.join(", ")];
            format!("{names} | {keys} keys, {warnings} uneven | {table}")
        };
        let flat = "x: &x {a: 1}\nrows:\n- {<<: *x, b: 2}\n- {a: 3, b: 4}\n";
        let nested = "x: &x {a: 1}\nrows:\n- who: {<<: *x, b: 2}\n- who: {a: 3, b: 4}\n";

        assert_eq!(
            [
                (flat, "at rows"),
                (nested, "at rows"),
                (flat, "at rows | select {m = `<<`, b}"),
            ]
            .map(columns_of),
            [
                "a, b | 2 keys, 0 uneven | a BIGINT, b BIGINT",
                "who.a, who.b | 2 keys, 0 uneven | who STRUCT(\"a\" BIGINT, \"b\" BIGINT)",
                "m, b | 2 keys, 1 uneven | m VARCHAR, b BIGINT",
            ],
        );
    }

    /// A mapping counts the keys that a loader reads, so the `<<` of a merge key is
    /// not among them, also after a step that makes a record. A mapping that merges an
    /// empty one has no key, and its tree row still opens on the `<<`.
    #[test]
    fn a_merge_key_is_not_counted_as_a_key() {
        let text = concat!(
            "x: &x {a: 1}\ne: &e {}\nrows:\n- {<<: *x, b: 2}\n- {<<: [*x, {c: 3}]}\n",
            "- {<<: *x, <<: {a: 4}}\n- {<<: *e}\n",
        );
        let counts = |steps: &str| {
            let rows = rows_of(text, &format!("at rows | {steps}select {{n = len this}}"));
            let counts: Vec<String> = rows.iter().map(|row| row.value.to_string()).collect();
            counts.join(" ")
        };
        assert_eq!(
            ["", "derive {k = 1} | "].map(counts),
            [
                "{n = 2} {n = 2} {n = 1} {n = 0}",
                "{n = 3} {n = 3} {n = 2} {n = 1}",
            ],
        );

        let rows = rows_of(text, "at rows");
        let closed = HashSet::from(["[0]", "[1]", "[2]"].map(String::from));
        let tree: Vec<String> = shape::tree_rows(&rows, &[], &closed, &HashSet::new(), 4)
            .iter()
            .map(|row| format!("{} {} {}", row.label, row.kind, row.value))
            .collect();
        assert_eq!(
            tree,
            [
                "[0] mapping \u{b7} 2 {\u{2026}}",
                "[1] mapping \u{b7} 2 {\u{2026}}",
                "[2] mapping \u{b7} 1 {\u{2026}}",
                "[3] mapping \u{b7} 0 ",
                "<< merge *e",
            ],
        );
    }

    /// A record that an alias copies has no text of its own, so its preview shows its
    /// fields, and the `<<` of a merge key is none. A record with a text shows that
    /// text.
    #[test]
    fn a_copied_record_previews_without_its_merge_key() {
        let doc = doc("x: &x {a: 1}\ny: &y {<<: *x, c: 5}\nz: *y\n");
        let previews = ["y", "z"].map(|key| {
            let value = Value::Node(child(&doc.root(), key));
            let runs = shape::preview(&value, 40, |text| text.chars().count());
            runs.into_iter().map(|run| run.text).collect::<String>()
        });

        assert_eq!(previews, ["{<<: *x, c: 5}", "{a: 1, c: 5}"]);
    }

    /// `@doc` counts a stream's documents from 1, one with no value too, for a
    /// value at any depth. A file of one document reads 1, and the list of a
    /// stream's documents, which `$` reads, is in none of them.
    #[test]
    fn the_document_number_counts_from_one() {
        let stream = "a: 7\n---\n---\na: [{b: 7}]\n";

        assert_eq!(
            [
                (stream, "filter exists a | set many:true {a = @doc}"),
                (
                    stream,
                    "filter exists a | derive {n = 1} | set many:true {a = @doc}"
                ),
                (stream, "at a[*] | set {b = @doc}"),
                (stream, "filter $.@doc == 1 | set {a = 0}"),
                ("a: 7\n", "filter $.@doc == 1 | set {a = a.@doc}"),
            ]
            .map(|(text, query)| set_over(text, query)),
            [
                "a: 1\n---\n---\na: 3\n",
                "a: 1\n---\n---\na: 3\n",
                "a: 7\n---\n---\na: [{b: 3}]\n",
                stream,
                "a: 1\n",
            ],
        );
    }

    /// A YAML tree types each row in YAML's words, a mapping by its count of
    /// keys and a scalar by what the core schema reads it as. A merge key
    /// reads `merge`, and each document of a stream reads its place.
    #[test]
    fn yaml_rows_read_mapping_and_scalar_words() {
        let rows: Vec<Row> = Arc::new(DocRelation(doc(FORMATS_YAML))).scan().collect();
        let collapsed = HashSet::from(["[1]".to_string()]);
        let expanded =
            HashSet::from(["[0].defaults", "[0].jobs", "[0].jobs.test"].map(String::from));
        let read: Vec<(String, String)> =
            shape::tree_rows(&rows, &shape::columns(&rows), &collapsed, &expanded, 2)
                .into_iter()
                .map(|row| (row.label, row.kind))
                .collect();
        let row = |label: &str, kind: &str| (label.to_string(), kind.to_string());

        assert_eq!(
            read,
            [
                row("\u{2014}", "document 1 of 2"),
                row("defaults", "mapping \u{b7} 2"),
                row("runs-on", "string"),
                row("timeout", "int"),
                row("jobs", "mapping \u{b7} 2"),
                row("test", "mapping \u{b7} 3"),
                row("<<", "merge"),
                row("runs-on", "string"),
                row("timeout", "int"),
                row("run", "string"),
                row("lint", "mapping \u{b7} 1"),
                row("\u{2014}", "document 2 of 2"),
            ],
        );
    }

    /// A YAML tree tags each document of a stream `doc`, a node under an
    /// anchor `&anchor`, and a merge key `*alias`. An entry the merge key
    /// copied in and one that overrides it carry no tag.
    #[test]
    fn yaml_rows_carry_doc_anchor_and_alias_tags() {
        let rows: Vec<Row> = Arc::new(DocRelation(doc(FORMATS_YAML))).scan().collect();
        let collapsed = HashSet::from(["[1]".to_string()]);
        let expanded =
            HashSet::from(["[0].defaults", "[0].jobs", "[0].jobs.test"].map(String::from));
        let read: Vec<(String, Option<RowTag>)> =
            shape::tree_rows(&rows, &shape::columns(&rows), &collapsed, &expanded, 2)
                .into_iter()
                .map(|row| (row.label, row.tag))
                .collect();
        let row = |label: &str, tag: Option<RowTag>| (label.to_string(), tag);

        assert_eq!(
            read,
            [
                row("\u{2014}", Some(RowTag::Doc)),
                row("defaults", Some(RowTag::Anchor)),
                row("runs-on", None),
                row("timeout", None),
                row("jobs", None),
                row("test", None),
                row("<<", Some(RowTag::Alias)),
                row("runs-on", None),
                row("timeout", None),
                row("run", None),
                row("lint", None),
                row("\u{2014}", Some(RowTag::Doc)),
            ],
        );
    }

    /// A merge key reads the alias it merges, in one span of punctuation. The
    /// entries it copies in, the one that overrides it, and every other value
    /// read their own text with no span.
    #[test]
    fn a_merge_key_reads_the_alias_it_merges() {
        let rows: Vec<Row> = Arc::new(DocRelation(doc(FORMATS_YAML))).scan().collect();
        let collapsed = HashSet::from(["[1]".to_string()]);
        let expanded =
            HashSet::from(["[0].defaults", "[0].jobs", "[0].jobs.test"].map(String::from));
        let read: Vec<(String, String, Vec<ValueSpan>)> =
            shape::tree_rows(&rows, &shape::columns(&rows), &collapsed, &expanded, 2)
                .into_iter()
                .map(|row| (row.label, row.value, row.spans))
                .collect();
        let row = |label: &str, value: &str| (label.to_string(), value.to_string(), Vec::new());
        let merge = (
            "<<".to_string(),
            "*defaults".to_string(),
            vec![ValueSpan {
                end: 9,
                ink: Ink::Punct,
            }],
        );

        assert_eq!(
            read,
            [
                row("\u{2014}", ""),
                row("defaults", ""),
                row("runs-on", "\"nixos\""),
                row("timeout", "30"),
                row("jobs", ""),
                row("test", ""),
                merge,
                row("runs-on", "\"nixos\""),
                row("timeout", "45"),
                row("run", "\"cargo test --workspace\""),
                row("lint", "{\u{2026}}"),
                row("\u{2014}", "{\u{2026}}"),
            ],
        );
    }

    /// A leaf row reads the comment that ends its line. The open `test` row,
    /// whose last line ends in that comment, reads none, as does every row
    /// whose line ends in none.
    #[test]
    fn a_leaf_row_carries_its_line_comment() {
        let rows: Vec<Row> = Arc::new(DocRelation(doc(FORMATS_YAML))).scan().collect();
        let collapsed = HashSet::from(["[1]".to_string()]);
        let expanded =
            HashSet::from(["[0].defaults", "[0].jobs", "[0].jobs.test"].map(String::from));
        let read: Vec<(String, Option<String>)> =
            shape::tree_rows(&rows, &shape::columns(&rows), &collapsed, &expanded, 2)
                .into_iter()
                .map(|row| (row.label, row.comment))
                .collect();
        let row = |label: &str| (label.to_string(), None);

        assert_eq!(
            read,
            [
                row("\u{2014}"),
                row("defaults"),
                row("runs-on"),
                row("timeout"),
                row("jobs"),
                row("test"),
                row("<<"),
                row("runs-on"),
                row("timeout"),
                ("run".to_string(), Some("# all crates".to_string())),
                row("lint"),
                row("\u{2014}"),
            ],
        );
    }

    /// A merge key reads the comment that ends its line, and the entry it
    /// copies in reads none, though the copy stands on that line. The entry
    /// it copies reads its own.
    #[test]
    fn a_merged_entry_reads_no_comment() {
        let text = "base: &base\n  a: 1  # one\ncopy:\n  <<: *base  # shared\n";
        let rows: Vec<Row> = Arc::new(DocRelation(doc(text))).scan().collect();
        let none = HashSet::new();
        let read: Vec<(String, Option<String>)> = shape::tree_rows(&rows, &[], &none, &none, 1)
            .into_iter()
            .map(|row| (row.label, row.comment))
            .collect();
        let row =
            |label: &str, comment: Option<&str>| (label.to_string(), comment.map(String::from));

        assert_eq!(
            read,
            [
                row("base", None),
                row("a", Some("# one")),
                row("copy", None),
                row("<<", Some("# shared")),
                row("a", None),
            ],
        );
    }

    /// A merge key notes that its keys follow it, an entry it copies in
    /// notes the anchor it comes from, and an entry that overrides one notes
    /// the anchor it overrides. Every other row reads no note.
    #[test]
    fn merge_rows_say_where_their_keys_come_from() {
        let rows: Vec<Row> = Arc::new(DocRelation(doc(FORMATS_YAML))).scan().collect();
        let collapsed = HashSet::from(["[1]".to_string()]);
        let expanded =
            HashSet::from(["[0].defaults", "[0].jobs", "[0].jobs.test"].map(String::from));
        let read: Vec<(String, Option<String>)> =
            shape::tree_rows(&rows, &shape::columns(&rows), &collapsed, &expanded, 2)
                .into_iter()
                .map(|row| (row.label, row.note))
                .collect();
        let row = |label: &str, note: Option<&str>| (label.to_string(), note.map(String::from));

        assert_eq!(
            read,
            [
                row("\u{2014}", None),
                row("defaults", None),
                row("runs-on", None),
                row("timeout", None),
                row("jobs", None),
                row("test", None),
                row("<<", Some("keys merged in below")),
                row("runs-on", Some("from *defaults")),
                row("timeout", Some("overrides *defaults")),
                row("run", None),
                row("lint", None),
                row("\u{2014}", None),
            ],
        );
    }

    /// An alias's copy notes the anchor it comes from, and the values inside
    /// the copy and the anchored value itself read no note.
    #[test]
    fn an_alias_says_where_its_value_comes_from() {
        let text = "base: &base\n  a: 1\ncopy: *base\n";
        let rows: Vec<Row> = Arc::new(DocRelation(doc(text))).scan().collect();
        let expanded = HashSet::from([".copy".to_string()]);
        let read: Vec<(String, Option<String>)> =
            shape::tree_rows(&rows, &[], &HashSet::new(), &expanded, 1)
                .into_iter()
                .map(|row| (row.label, row.note))
                .collect();
        let row = |label: &str, note: Option<&str>| (label.to_string(), note.map(String::from));

        assert_eq!(
            read,
            [
                row("base", None),
                row("a", None),
                row("copy", Some("from *base")),
                row("a", None),
            ],
        );
    }

    /// A comment below a block belongs to it where it stands deeper than the
    /// key or the dash that holds the block. The first that does not is about
    /// the entry below it, and so is each one after that.
    #[test]
    fn a_comment_below_a_block_goes_with_its_indent() {
        let chunks = |text: &str| -> Vec<String> {
            let doc = doc(text);
            doc.root()
                .children()
                .iter()
                .map(|child| doc.text()[child.chunk_span()].to_string())
                .collect()
        };

        assert_eq!(
            [
                "- a: 1\n# two\n- b: 2\n",
                "a:\n- 1\n# about c\nc: 1\n",
                "a:\n  - 1\n # last\nc: 1\n",
                "a:\n  b: 1 # one\n# about c\n  # still c\nc: 1\n",
                "a:\n  b:\n    k: 1\n    # in b\n  # in a\n# out\nc: 1\n",
                "a:\r\n  b: |\r\n    x\r\n# about c\r\nc:\r\n  d: |\r\n    y\r\n",
                "\u{feff}a:\n  b: 1\n  # in a\nc: 1\n",
                "? - 1\n  # in the key\n# about c\nc: 1\n",
            ]
            .map(chunks),
            [
                ["a: 1", "# two\n- b: 2"],
                ["a:\n- 1", "# about c\nc: 1"],
                ["a:\n  - 1\n # last", "c: 1"],
                ["a:\n  b: 1 # one", "# about c\n  # still c\nc: 1"],
                ["a:\n  b:\n    k: 1\n    # in b\n  # in a", "# out\nc: 1"],
                [
                    "a:\r\n  b: |\r\n    x",
                    "# about c\r\nc:\r\n  d: |\r\n    y"
                ],
                ["a:\n  b: 1\n  # in a", "c: 1"],
                ["- 1\n  # in the key", "# about c\nc: 1"],
            ],
        );
    }

    /// The marks of a block that opens with its first key belong to the block,
    /// and an entry that a merge key brings in has none.
    #[test]
    fn an_entry_starts_at_the_mark_that_opens_it() {
        let entries = |text: &str| -> Vec<String> {
            let doc = doc(text);
            let last = doc.root().children().pop().expect("an entry");
            [vec![last.clone()], last.children()]
                .concat()
                .iter()
                .map(|entry| doc.text()[entry.marked_span()].to_string())
                .collect()
        };

        assert_eq!(
            [
                "- a: 1\n",
                "- - 1\n",
                "- # a note\n  &x !t\n  a: 1\n",
                "- 1\n# above\n- !t {a: 1}\n",
                "a: 1\n--- # two\nb: 1\n",
                "? a\n: !t [&x 1]\n",
                "[1, !t 2]\n",
                "a: &a {b: 1}\nc:\n  <<: *a\n",
            ]
            .map(entries),
            [
                vec!["- a: 1", "a: 1"],
                vec!["- - 1", "- 1"],
                vec!["- # a note\n  &x !t\n  a: 1", "a: 1"],
                vec!["- !t {a: 1}", "a: 1"],
                vec!["--- # two\nb: 1", "b: 1"],
                vec!["? a\n: !t [&x 1]", "&x 1"],
                vec!["!t 2"],
                vec!["c:\n  <<: *a", "<<: *a", ""],
            ],
        );
    }

    /// The tag of a key belongs to the key, and an empty value spans its tag. An
    /// anchor, a string and a comment can hold a `!` too, and an entry that a merge
    /// key brings in has no text of its own.
    #[test]
    fn a_value_has_the_tag_in_front_of_it() {
        let tag = |text: &str| {
            let doc = doc(text);
            let entry = doc.root().children().pop().expect("an entry");
            entry.tag_span().map(|tag| doc.text()[tag].to_string())
        };
        for (text, expected) in [
            ("a: !Ref A\n", Some("!Ref")),
            ("- !!str 1\n", Some("!!str")),
            ("a: &x !t\n  b: 1\n", Some("!t")),
            ("- !<tag:x> &x [1]\n", Some("!<tag:x>")),
            ("a: 1\n--- !t\nb: 1\n", Some("!t")),
            ("? !k a\n: !t 1\n", Some("!t")),
            ("!k a: 1\n", None),
            ("- !k a: 1\n", None),
            ("a: !t\n", None),
            ("a: &!x 1\n", None),
            ("a: '!t'\n", None),
            ("a: # !t\n  1\n", None),
            ("<<:\n  a: !t\n", None),
        ] {
            assert_eq!(tag(text).as_deref(), expected, "{text}");
        }
    }

    /// The first entry of a block takes the comments right above it, as a later
    /// one does. It takes none from above or beside the key or the dash that
    /// holds the block, nor from the document before its own.
    #[test]
    fn a_comment_above_a_block_stays_out_of_its_first_entry() {
        let innermost = |(text, at): (&str, usize)| {
            let doc = doc(text);
            let mut entry = doc.root().children().swap_remove(at);
            while let Some(child) = entry.first_child() {
                entry = child;
            }
            doc.text()[entry.chunk_span()].to_string()
        };

        assert_eq!(
            [
                ("# top\na:\n  # about b\n  b: 1\n", 0),
                ("# top\na: # anchored\n  &x\n  b: 1\n", 0),
                ("# top\na: # about a\n  # about b\n  b: 1\n", 0),
                ("# top\n- b: 1\n", 0),
                ("# top\na:\n  # one\n  - 1\n", 0),
                ("# top\na:\n  # one\n  - &x !t 1\n", 0),
                ("# top\na:\n  # about b\n  ? b\n  : 1\n", 0),
                ("# top\nbase: &base\n  b: 1\ncopy: *base\n", 1),
                ("# top\na: 1\n---\n# about b\nb: 1\n", 1),
                ("# top\n---\n1\n---\n2\n", 0),
            ]
            .map(innermost),
            [
                "# about b\n  b: 1",
                "b: 1",
                "# about b\n  b: 1",
                "b: 1",
                "# one\n  - 1",
                "# one\n  - &x !t 1",
                "# about b\n  ? b\n  : 1",
                "b: 1",
                "# about b\nb: 1",
                "# top\n---\n1",
            ],
        );
    }

    /// A key that is a block ends where the block does, in its name and in its
    /// bytes.
    #[test]
    fn a_block_key_ends_above_the_comment_below_it() {
        let doc = doc("? - 1\n# about it\n: 2\n");
        let value = doc.root().first_child().expect("an entry");
        let written = value.key_span().map(|span| &doc.text()[span]);

        assert_eq!((value.key(), written), (Some("- 1"), Some("- 1")));
    }

    /// A value put in place of a block takes the comments the block holds with
    /// it and leaves each one below them.
    #[test]
    fn a_value_put_over_a_block_leaves_the_comments_below_it() {
        let text = "- - 1\n  - k: 2 # two\n\n    # in k\n  # in the list\n# next\n- 3\n";
        let doc = doc(text);
        let list = doc.root().at(0).expect("the first item");
        let record = list.at(1).expect("its second item");
        let over =
            |node: &NodeRef| applied(text, &style::replace_value(node, "6").expect("a value"));

        assert_eq!(
            (over(&list), over(&record)),
            (
                "- 6\n# next\n- 3\n".to_string(),
                "- - 1\n  - 6\n  # in the list\n# next\n- 3\n".to_string(),
            ),
        );
    }

    /// The last comment of a block goes with it to the end of its line, and so does
    /// the comment of a block scalar's header, so no blank of it stays behind a value.
    #[test]
    fn a_value_put_over_a_block_takes_the_line_of_its_last_comment() {
        let cases = [
            ("a:\n  b: 1\n  # n \t\nc: 1\n", "a: 5\nc: 1\n"),
            ("a:\r\n  - 1 # n\u{a0}\r\nc: 1\r\n", "a: 5\r\nc: 1\r\n"),
            ("c: 1\ra:\r  b: 1\r  # n\r# m\r", "c: 1\ra: 5\r# m\r"),
            ("a:\n  b: |\n    x\n  # n \n\n# m\n", "a: 5\n\n# m\n"),
            ("a: |+ # n\t\n\nc: 1\n", "a: 5\n\nc: 1\n"),
        ];

        assert_eq!(
            cases.map(|(text, _)| set_over(text, "set {a = 5}")),
            cases.map(|(_, text)| text.to_string()),
        );
        assert_eq!(set_over("b: 1\n# n\t\n", "set {this = 5}"), "5\n");
    }

    /// A value put in place of a block scalar, or of a block that ends in one,
    /// takes the scalar's text with it, the blanks that end the text too, and
    /// leaves the line breaks below.
    #[test]
    fn a_value_put_over_a_block_scalar_leaves_the_line_breaks_below_it() {
        let cases = [
            ("|\n  x\n", "5\n"),
            ("|+\n  x\n\n", "5\n\n"),
            (">-\n  x\n  y", "5"),
            ("|\n  x\t\n    \n  \n", "5\n  \n"),
            ("|\r\n  x\r\n", "5\r\n"),
            ("| # n\u{a0}\r\n    \r\n", "5\r\n    \r\n"),
            ("|\r  \t\r\r", "5\r\r"),
            ("|\n  \t\n", "5\n"),
        ];

        assert_eq!(
            cases.map(|(b, _)| set_over(&format!("a: 1\nb: {b}"), "set {b = 5}")),
            cases.map(|(_, b)| format!("a: 1\nb: {b}")),
        );
        assert_eq!(
            [
                set_over("x:\n  y: |\n\t\n  z: 3\n", "set {x.y = 5}"),
                set_over("a: 1\rb: |1\n   \u{a0}\n", "set {b = 5}"),
            ],
            ["x:\n  y: 5\n  z: 3\n", "a: 1\rb: 5\n"].map(String::from),
        );

        let blocks = "x:\n  y: |\n    1 \n    \t\n\n---\n- |\n 1\t\n\n---\nc: 1\n";
        let over = |place: &str| set_over(blocks, &format!("filter {place}"));
        assert_eq!(
            [
                over("@index == 0 | set {x.y = 5}"),
                over("@index == 0 | set {x = 5}"),
                over("@index == 1 | set {this = 5}"),
            ],
            [
                "x:\n  y: 5\n\n---\n- |\n 1\t\n\n---\nc: 1\n",
                "x: 5\n\n---\n- |\n 1\t\n\n---\nc: 1\n",
                "x:\n  y: |\n    1 \n    \t\n\n---\n5\n\n---\nc: 1\n",
            ]
            .map(String::from),
        );
    }

    /// YAML takes a list in the column of its key, and no other value. So a new
    /// text for a value below its key goes up beside the key, or in deeper than
    /// the key where a comment or an anchor holds the value on its line. A value
    /// beside its key and one that is deep enough stay in their columns.
    #[test]
    fn a_value_below_its_key_makes_room_for_a_new_one() {
        let cases = [
            ("a:\n- 1\n- 2\nc: 1\n", "a: 6\nc: 1\n"),
            ("a:\n  b: 1\nc: 1\n", "a: 6\nc: 1\n"),
            ("a:  \n\n- 1\n\nc: 1\n", "a: 6\n\nc: 1\n"),
            ("a:\r\n- 1\r\nc: 1\r\n", "a: 6\r\nc: 1\r\n"),
            ("a:\r- 1\rc: 1\r", "a: 6\rc: 1\r"),
            ("&k a:\n- 1\nc: *k\n", "&k a: 6\nc: *k\n"),
            ("? a\n:\n- 1\nc: 1\n", "? a\n: 6\nc: 1\n"),
            ("? a\n: - 1\n  - 2\nc: 1\n", "? a\n: 6\nc: 1\n"),
            ("{a:\n  1, c: 1}\n", "{a: 6, c: 1}\n"),
            ("a:  1\nc: 1\n", "a:  6\nc: 1\n"),
            ("a: # n\n- 1\nc: 1\n", "a: # n\n  6\nc: 1\n"),
            ("a: # n\r- 1\rc: 1\r", "a: # n\r  6\rc: 1\r"),
            ("a: &x\n- 1\nc: *x\n", "a: &x\n  6\nc: *x\n"),
            (
                "\u{feff}a: !!seq\n- 1\nc: 1\n",
                "\u{feff}a: !!seq\n  6\nc: 1\n",
            ),
            ("a:\n  # n:\n  b: 1\nc: 1\n", "a:\n  # n:\n  6\nc: 1\n"),
            ("&k a: # n\n- 1\nc: 1\n", "&k a: # n\n  6\nc: 1\n"),
            ("? a\n: # n\n  - 1\nc: 1\n", "? a\n: # n\n  6\nc: 1\n"),
            ("{a: # n\n1, c: 1}\n", "{a: # n\n6, c: 1}\n"),
            ("{a: # n\n[1], c: 1}\n", "{a: # n\n6, c: 1}\n"),
        ];
        assert_eq!(
            cases.map(|(text, _)| set_over(text, "set {a = 6}")),
            cases.map(|(_, edited)| edited.to_string()),
        );

        let nested = "x:\n  a: # n\n  - 1\n  b:\n  - 2\n  :\n  - 3\n  c: 1\n";
        let streamed = "---\n# n\n- 1\n---\nc: 1\n";
        assert_eq!(
            [
                set_over(nested, "set {x.a = 6, x.b = 7, x.`` = 8}"),
                set_over(streamed, "filter @index == 0\nset {this = 6}"),
            ],
            [
                "x:\n  a: # n\n    6\n  b: 7\n  :\n    8\n  c: 1\n",
                "---\n# n\n6\n---\nc: 1\n",
            ],
        );
    }

    /// A text put where a key, an item or a document has no value reads back as
    /// that value, and the rest of the file reads as before. A block key that a
    /// `?` opens has no place for one, and neither has a `...` with no document
    /// before it.
    #[test]
    fn a_value_with_no_text_takes_one_that_reads_back() {
        let filled = |text: &str| {
            let before = doc(text);
            let gap = unspelled(&before.root()).expect("a value with no text");
            let edited = applied(text, &style::replace_value(&gap, "6")?);

            let after = doc(&edited);
            let null = format!("{} Null", gap.path());
            let mut expected = scalars(&before.root());
            for line in expected.iter_mut().filter(|line| **line == null) {
                *line = format!("{} Int(6)", gap.path());
            }
            assert_eq!(
                (scalars(&after.root()), after.problems()),
                (expected, &[][..]),
                "{edited:?} should read back"
            );
            Some(edited)
        };

        assert_eq!(
            [
                "a:\n  b:\nc: 1\n",
                "b: # note\nc: 2\n",
                "b:   \n",
                "? b\n:\nc: 1\n",
                "{a: 1, b: }\n",
                "{a: 1, b}\n",
                "- 1\n-\n",
                "---\n",
                "---\n# note\n...\n",
                "? b\n",
                "...\n",
            ]
            .map(filled),
            [
                Some("a:\n  b: 6\nc: 1\n"),
                Some("b: 6 # note\nc: 2\n"),
                Some("b: 6   \n"),
                Some("? b\n: 6\nc: 1\n"),
                Some("{a: 1, b: 6 }\n"),
                Some("{a: 1, b: 6}\n"),
                Some("- 1\n- 6\n"),
                Some("--- 6\n"),
                Some("--- 6\n# note\n...\n"),
                None,
                None,
            ]
            .map(|text| text.map(String::from)),
        );
    }

    /// A key added after one with no value keeps a colon and a space of its
    /// own, whichever of the two that one lacks. The comma between them stands
    /// off a colon and a tag, where a YAML loader can misread it.
    #[test]
    fn a_key_after_one_with_no_value_keeps_its_colon() {
        let entries = [("c".to_string(), "6".to_string())];
        let added = |text: &str| {
            let edits = style::insert_keys(&doc(text).root(), &entries).expect("a flow mapping");
            let edited = applied(text, &edits);
            (scalars(&doc(&edited).root()), edited)
        };
        let read = || ["$.a Int(1)", "$.b Null", "$.c Int(6)"].map(String::from);

        assert_eq!(
            [
                "{a: 1, b}\n",
                "{a: 1, b: }\n",
                "{a: 1, b: &x !t}\n",
                "{a: 1, b: !t &x}\n",
                "{\n  a: 1,\n  b: # note\n}\n",
            ]
            .map(added),
            [
                "{a: 1, b, c: 6}\n",
                "{a: 1, b: , c: 6 }\n",
                "{a: 1, b: &x !t , c: 6}\n",
                "{a: 1, b: !t &x, c: 6}\n",
                "{\n  a: 1,\n  b: , # note\n  c: 6\n}\n",
            ]
            .map(|text| (read().to_vec(), text.to_string())),
        );
    }

    /// The lines of a mapping in brackets stand deeper than the key that holds it, also
    /// where a comment in it does not. The marks of a block's entry move that key in.
    /// YAML indents with blanks alone, so no key takes the column of a comment behind a
    /// tab.
    #[test]
    fn a_first_key_behind_a_comment_stands_deeper_than_its_holder() {
        let cases = [
            ("a: { # n\n  }\nb: 1\n", "a: { # n\n  \"c\": 6\n  }\nb: 1\n"),
            ("a: {\n# n\n}\n", "a: {\n# n\n  \"c\": 6\n}\n"),
            ("a: {\n\t# n\n}\n", "a: {\n\t# n\n  \"c\": 6\n}\n"),
            (
                "a:\n    k: { # n\n    }\n",
                "a:\n    k: { # n\n        \"c\": 6\n    }\n",
            ),
            (
                "- a: { # n\n    }\n  b: 1\n",
                "- a: { # n\n    \"c\": 6\n    }\n  b: 1\n",
            ),
            (
                "- - a: { # n\n      }\n",
                "- - a: { # n\n      \"c\": 6\n      }\n",
            ),
            (
                "? a\n: - b: { # n\n    }\n",
                "? a\n: - b: { # n\n      \"c\": 6\n    }\n",
            ),
            ("- { # n\n  }\n- 1\n", "- { # n\n    \"c\": 6\n  }\n- 1\n"),
            ("--- { # n\n}\n", "--- { # n\n  \"c\": 6\n}\n"),
            (
                "a: [\n      ? k\n  : { # n\n  }]\n",
                "a: [\n      ? k\n  : { # n\n      \"c\": 6\n  }]\n",
            ),
            (
                "a:\n  k: [\"x\ny\", { # n\n    }]\n",
                "a:\n  k: [\"x\ny\", { # n\n    \"c\": 6\n    }]\n",
            ),
        ];
        fn first_empty(node: NodeRef) -> Option<NodeRef> {
            match node.open_bracket().is_some() && node.first_child().is_none() {
                true => Some(node),
                false => node.children().into_iter().find_map(first_empty),
            }
        }
        let added = |text: &str| {
            let record = first_empty(doc(text).root()).expect("an empty record");
            let edits = style::insert_keys(&record, &[("c".to_string(), "6".to_string())]);
            let edited = applied(text, &edits.expect("it takes a key"));
            (doc(&edited).error_count(), edited)
        };
        assert_eq!(
            cases.map(|(text, _)| added(text)),
            cases.map(|(_, after)| (0, after.to_string())),
        );
    }

    /// A value can stand right after the colon of a key in brackets or in quotes.
    /// A key added after such an entry copies that only when it has quotes too,
    /// since `c:6` is one word.
    #[test]
    fn a_key_with_no_quotes_keeps_a_space_after_its_colon() {
        let cases = [
            ("{b: 2, [1]:1}", "{b: 2, [1]:1, c: 6}"),
            ("{b: 2, [1] :1}", "{b: 2, [1] :1, c   : 6}"),
            ("{b: 2, &k \"a\":1}", "{b: 2, &k \"a\":1, c: 6}"),
            ("{b: 2, \"a\":1}", "{b: 2, \"a\":1, \"c\":6}"),
            ("{b: 2, 'a':1}", "{b: 2, 'a':1, 'c':6}"),
        ];
        assert_eq!(
            cases.map(|(text, _)| set_over(text, "set {c = 6}")),
            cases.map(|(_, edited)| edited.to_string()),
        );
    }

    /// YAML reads no escape between single quotes. A quote there is written as two
    /// and a backslash as it is, and a name with a line break takes double quotes.
    #[test]
    fn a_key_in_single_quotes_takes_no_escapes() {
        let entries = ["it's", "a\\b", "a\nb"].map(|name| (name.to_string(), "6".to_string()));
        let text = "{'a': 1}\n";
        let edits = style::insert_keys(&doc(text).root(), &entries).expect("a flow mapping");
        let edited = applied(text, &edits);

        let root = doc(&edited).root();
        let children = root.children();
        assert_eq!(
            (
                edited.as_str(),
                children.iter().map(NodeRef::key).collect::<Vec<_>>(),
            ),
            (
                "{'a': 1, 'it''s': 6, 'a\\b': 6, \"a\\nb\": 6}\n",
                vec![Some("a"), Some("it's"), Some("a\\b"), Some("a\nb")],
            ),
        );
    }

    /// A YAML loader can read a bare `no` or `null` as a bool or a null, also as a
    /// key, so a new key of such a name takes quotes where the one before it has none.
    #[test]
    fn a_key_that_reads_as_a_bool_takes_quotes() {
        assert_eq!(
            ["a: 1\n", "{z: 0, a: 1}\n"]
                .map(|text| set_over(text, "set {no = 6, nope = 7, `Null` = 8}")),
            [
                "a: 1\n\"no\": 6\nnope: 7\n\"Null\": 8\n",
                "{z: 0, a: 1, \"no\": 6, nope: 7, \"Null\": 8}\n",
            ],
        );

        let words = ["true", "FALSE", "Yes", "oN", "off", "y", "N"];
        assert_eq!(
            words.map(|word| set_over("a: 1\n", &format!("set {{`{word}` = 6}}"))),
            words.map(|word| format!("a: 1\n\"{word}\": 6\n")),
        );
    }

    /// The comment lines below the last entry that stand deeper than it go on with
    /// the comment beside it or comment out the block it holds, so a new key goes
    /// in below them. Those in its own column stay below the key.
    ///
    /// A `?` before the key and a byte order mark leave the column of the block as
    /// it is, and the entries that a merge key brings in stand in none.
    #[test]
    fn a_key_goes_in_below_the_comment_lines_of_the_last_entry() {
        let cases = [
            (
                "a: 1 # a\n     # on\n# end\n",
                "a: 1 # a\n     # on\nc: 6\n# end\n",
            ),
            ("a: 1 # a\r # on\r# end\r", "a: 1 # a\r # on\rc: 6\r# end\r"),
            ("a:\n  # b: 1\n  # d: 2\n", "a:\n  # b: 1\n  # d: 2\nc: 6\n"),
            ("? a\n: 1\n # on\n", "? a\n: 1\n # on\nc: 6\n"),
            ("\u{feff}a: 1\n # on\n", "\u{feff}a: 1\n # on\nc: 6\n"),
            (
                "{\n  a: 1 # a\n   # on\n  # end\n}\n",
                "{\n  a: 1, # a\n   # on\n  c: 6\n  # end\n}\n",
            ),
            (
                "{\n  a: &x {b: 1},\n  <<: *x # a\n   # on\n}\n",
                "{\n  a: &x {b: 1},\n  <<: *x, # a\n   # on\n  c: 6\n}\n",
            ),
        ];

        assert_eq!(
            cases.map(|(text, _)| set_over(text, "set {c = 6}")),
            cases.map(|(_, edited)| edited.to_string()),
        );
    }

    /// A comment below a merge key is about the entry after it in the text where it
    /// stands in that entry's column. The entries that the key brings in do not
    /// count.
    #[test]
    fn a_comment_below_a_merge_key_goes_with_the_next_entry_of_the_text() {
        let text = "x: &x {p: 1}\nm: {<<: *x, # a\n      # b\n      b: 2}\n";
        let merge = doc(text).root().child("m").and_then(|m| m.first_child());
        let chunk = merge.expect("the merge key").chunk_span();
        assert_eq!(&text[chunk], "<<: *x, # a");
    }

    /// The comments around a merge key are about the key, so an entry that it brings
    /// in has none of them.
    #[test]
    fn a_merged_entry_has_an_empty_chunk() {
        let text = "x: &x {p: 1}\nm:\n  # above\n  <<: *x # beside\n";
        let entry = child(&child(&doc(text).root(), "m"), "p");
        let at = text.find(" # beside").expect("the end of the alias");
        assert_eq!(
            [
                entry.leading_trivia(),
                entry.trailing_trivia(),
                entry.chunk_span(),
            ],
            [at..at, at..at, at..at],
        );
    }

    /// A key added on a line of its own leaves the comment of the entry before it
    /// on that entry's line. One added to a line the entries share goes in before
    /// the comment, which would swallow it.
    #[test]
    fn a_key_goes_in_below_the_comment_of_the_last() {
        let cases = [
            ("{\n  a: 1 # note\n}\n", "{\n  a: 1, # note\n  c: 6\n}\n"),
            ("{\n  a: 1, # note\n}\n", "{\n  a: 1, # note\n  c: 6,\n}\n"),
            (
                "{\n  ? a : 1 # note\n}\n",
                "{\n  ? a : 1, # note\n  c : 6\n}\n",
            ),
            (
                "{\r\n  a: 1 # {b: 2}\r\n}\r\n",
                "{\r\n  a: 1, # {b: 2}\r\n  c: 6\r\n}\r\n",
            ),
            ("{\n  a: 1 # note\r}\n", "{\n  a: 1, # note\n  c: 6\r}\n"),
            (
                "{\n  a: 1 # note\u{a0}\n}\n",
                "{\n  a: 1, # note\u{a0}\n  c: 6\n}\n",
            ),
            ("{b: 2, a: 1 # note\n}\n", "{b: 2, a: 1, c: 6 # note\n}\n"),
        ];

        assert_eq!(
            cases.map(|(text, _)| set_over(text, "set {c = 6}")),
            cases.map(|(_, edited)| edited.to_string()),
        );
    }

    /// What a deletion of the entry at `path` leaves of `text`.
    fn less(text: &str, path: &[usize]) -> String {
        let doc = doc(text);
        let entry = path
            .iter()
            .fold(doc.root(), |node, &at| node.children().swap_remove(at));
        applied(text, &style::delete_entry(&entry).expect("a container"))
    }

    /// An entry of a block goes with its mark, its tag, its anchor and the comments above
    /// it, and leaves those of the next one. A comment beside the key of the block stays.
    ///
    /// The last one goes with the blank lines above it too, unless a block scalar has them
    /// as its text. A document leaves the next one its directives, and takes its own unless
    /// they can stand above the `---` of the next.
    #[test]
    fn a_deleted_entry_of_a_block_takes_its_own_lines() {
        let cases: [(&str, &[usize], &str); 30] = [
            ("- 1\n# two\n- 2\n", &[0], "# two\n- 2\n"),
            ("# one\n- 1\n- 2\n", &[0], "- 2\n"),
            ("-\n- 2\n", &[0], "- 2\n"),
            ("- !t 1\n- &x 2\n", &[0], "- &x 2\n"),
            ("[!t 1, &x 2]", &[0], "[&x 2]"),
            ("? a\n: 1\nb: 2\n", &[0], "b: 2\n"),
            ("?\n: 1\nb: 2\n", &[0], "b: 2\n"),
            ("a: 1\n\nb: 2\nc: 3\n", &[1], "a: 1\n\nc: 3\n"),
            ("- - 1\n  - 2\n", &[0, 0], "- - 2\n"),
            ("- &x a: 1\n  b: 2\n", &[0, 0], "- b: 2\n"),
            (
                "m: &x\n   # a\n  a: 1\n  b: 2\n",
                &[0, 0],
                "m: &x\n  b: 2\n",
            ),
            ("- a: 1\n  # b\n  b: 2\n", &[0, 0], "-\n  # b\n  b: 2\n"),
            ("m: # m\n  a: 1\n  b: 2\n", &[0, 0], "m: # m\n  b: 2\n"),
            ("- |\n  x\n- 2", &[1], "- |\n  x\n"),
            (
                "m:\n  - |+\n    x\n  - 2\n\nn: 3\n",
                &[0, 1],
                "m:\n  - |+\n    x\nn: 3\n",
            ),
            (
                "m:\n  - |\n    x\n  - 2\n\nn: 3\n",
                &[0, 1],
                "m:\n  - |\n    x\n\nn: 3\n",
            ),
            ("- |\n  x\n- 2\n    ", &[1], "- |\n  x\n"),
            (
                "m:\n  a: 1\n\n  b: 2\n\nn: 3\n",
                &[0, 1],
                "m:\n  a: 1\n\nn: 3\n",
            ),
            ("- 1\n- 2", &[1], "- 1"),
            ("- |\n  x\n\n- 2\n", &[1], "- |\n  x\n"),
            ("- |+\n  x\n\n- 2\n", &[1], "- |+\n  x\n\n"),
            ("- |+\n   x\n # x\n\n- 2\n", &[1], "- |+\n   x\n # x\n"),
            (
                "- m:\n  - |\n    x\n  - 2\n\n  n: 3\n",
                &[0, 0, 1],
                "- m:\n  - |\n    x\n\n  n: 3\n",
            ),
            ("1\n---\n2\n# three\n---\n3\n", &[1], "1\n# three\n---\n3\n"),
            (
                "1\n---\n2\n...\n # three\n3\n",
                &[1],
                "1\n...\n # three\n3\n",
            ),
            ("1\n...\n2\n", &[0], "2\n"),
            ("%YAML 1.2\n---\n1\n---\n2\n", &[0], "%YAML 1.2\n---\n2\n"),
            (
                "\u{feff}%YAML 1.2\n---\n1\n...\n%TAG !e! e:\n---\n!e!t 2\n",
                &[0],
                "\u{feff}%TAG !e! e:\n---\n!e!t 2\n",
            ),
            ("1\n\n...\n\n2\n", &[1], "1\n"),
            ("1\n...\n%YAML 1.2\n---\n2\n---\n3\n", &[1], "1\n---\n3\n"),
        ];
        let left = cases.map(|(text, path, _)| less(text, path));

        assert_eq!(left, cases.map(|(_, _, left)| left.to_string()));
        assert!(left.iter().all(|text| doc(text).problems().is_empty()));
    }

    /// A block with no entry reads as null, so the last to go leaves brackets.
    #[test]
    fn a_block_that_loses_its_only_entry_stays_a_container() {
        let cases: [(&str, &[usize], &str); 6] = [
            ("- 1\n", &[0], "[]\n"),
            ("- a: 1 # a\n", &[0, 0], "- {}\n"),
            (
                "m: # m\n  # a\n  a: 1\nn: 2\n",
                &[0, 0],
                "m: {} # m\nn: 2\n",
            ),
            ("1\n...\n- 2\n", &[1, 0], "1\n...\n[]\n"),
            ("[a: 1, 2]", &[0, 0], "[ {}, 2]"),
            ("[ # a\n a: 1, 2]", &[0, 0], "[ # a\n {}, 2]"),
        ];
        assert_eq!(
            cases.map(|(text, path, _)| less(text, path)),
            cases.map(|(_, _, left)| left.to_string()),
        );
    }

    /// The bracket takes the place of the deleted entry and its tag, since a line in
    /// brackets has to stand deeper than the block around them.
    #[test]
    fn a_bracket_stays_out_of_the_comment_above_a_deleted_entry() {
        let text = "m:\n  k: [1, # one\n    !t 2]\n";
        let list = child(&child(&doc(text).root(), "m"), "k");
        let last = list.at(-1).expect("an entry");
        let left = applied(text, &style::delete_entry(&last).expect("a container"));

        assert_eq!(left, "m:\n  k: [1  # one\n    ]\n");
        assert_eq!(doc(&left).problems(), [], "{left:?} should read");
    }

    /// The two entries that the merge key brings in stand behind it among the
    /// entries of the mapping and have no text there. So a delete takes neither, and
    /// one of an entry beside them takes its own text alone.
    #[test]
    fn a_delete_beside_a_merge_key_leaves_the_other_entries() {
        let cases: [(&str, &[Option<&str>]); 3] = [
            (
                "{\n  <<: *x, # a\n  b: 2, # b\n  a: 3 # c\n}",
                &[
                    Some("{\n  b: 2, # b\n  a: 3 # c\n}"),
                    None,
                    None,
                    Some("{\n  <<: *x, # a\n  a: 3 # c\n}"),
                    Some("{\n  <<: *x, # a\n  b: 2  # b\n}"),
                ],
            ),
            (
                "{<<: *x, # a\n    b: 2}",
                &[Some("{b: 2}"), None, None, Some("{<<: *x  # a\n    }")],
            ),
            (
                "{\n  # on b\n  b: *x, # b\n  # on x\n  <<: *x # a\n}",
                &[
                    Some("{\n  # on x\n  <<: *x # a\n}"),
                    Some("{\n  # on b\n  b: *x  # b\n}"),
                    None,
                    None,
                ],
            ),
        ];
        let file = |mapping: &str| format!("x: &x {{p: 1, q: 2}}\nm: {mapping}\n");
        let deletes = |mapping: &str| -> Vec<Option<String>> {
            let text = file(mapping);
            child(&doc(&text).root(), "m")
                .children()
                .iter()
                .map(|entry| Some(applied(&text, &style::delete_entry(entry)?)))
                .collect()
        };

        assert_eq!(
            cases.map(|(mapping, _)| deletes(mapping)),
            cases.map(|(_, left)| left.iter().map(|left| left.map(file)).collect::<Vec<_>>()),
        );
    }

    /// An alias reads the last anchor of its name above it, so an entry of a YAML
    /// file that moves past another can read another value or none.
    #[test]
    fn a_sort_leaves_the_order_of_a_yaml_file() {
        let edits = [
            "x: &x {p: 1}\nm: {<<: *x, b: 2, a: 3}\n",
            "{b: &x {p: 1}, a: *x}\n",
            "[&x b, *x, a]\n",
        ]
        .map(|text| {
            let root = doc(text).root();
            [style::sort_keys(&root), style::sort_values(&root)].concat()
        });
        assert_eq!(edits, [const { Vec::new() }; 3]);
    }

    /// A new key takes the blank space around the colon of the key before it and
    /// nothing else that stands between that key and its value.
    #[test]
    fn a_key_leaves_the_anchor_and_the_tag_of_the_last() {
        let cases = [
            (
                "m: {b: 2, a: &x 1}\nz: *x\n",
                "m: {b: 2, a: &x 1, c: 6}\nz: *x\n",
            ),
            ("m: {b: 2, a: !!str 1}\n", "m: {b: 2, a: !!str 1, c: 6}\n"),
            (
                "m: {b: 2, a: # n\n    1}\n",
                "m: {b: 2, a: # n\n    1, c: 6}\n",
            ),
            (
                "m: {b: 2, a:\n    # n\n    1}\n",
                "m: {b: 2, a:\n    # n\n    1, c:\n    6}\n",
            ),
            ("m: {b: 2, ? a\n  : 1}\n", "m: {b: 2, ? a\n  : 1, c: 6}\n"),
        ];

        assert_eq!(
            cases.map(|(text, _)| set_over(text, "set {m.c = 6}")),
            cases.map(|(_, edited)| edited.to_string()),
        );
    }

    /// A key added to a mapping that ends in a merge key goes in after it, and
    /// one added to a mapping that ends in an empty key goes in before that.
    #[test]
    fn a_key_goes_in_after_a_merge_key() {
        let cases = [
            ("{b: 2, <<: *x}", "{b: 2, <<: *x, c: 6}"),
            ("{b: 2, <<: *x,}", "{b: 2, <<: *x, c: 6,}"),
            ("{<<: *x, b: 2}", "{<<: *x, b: 2, c: 6}"),
            ("{\n  <<: *x # note\n}", "{\n  <<: *x, # note\n  c: 6\n}"),
            ("{a: 1, b: 2, : 3}", "{a: 1, b: 2, c: 6, : 3}"),
        ];
        let file = |mapping: &str| format!("x: &x {{a: 1, b: 1}}\nm: {mapping}\n");

        assert_eq!(
            cases.map(|(mapping, _)| set_over(&file(mapping), "set {m.c = 6}")),
            cases.map(|(_, edited)| file(edited)),
        );
        assert_eq!(
            try_set(&file("{: 3}"), "set {m.c = 6}").map_err(|refusal| refusal.code),
            Err(Code::Unsupported),
            "a mapping with no key to copy should keep its entry"
        );
    }

    /// A mapping in block style takes each new key on a line of its own, in the
    /// column of its first key. The line ends as the one above it does, and a
    /// file with no line break at its end gets none.
    #[test]
    fn a_block_takes_a_key_on_a_line_of_its_own() {
        let cases = [
            ("a: 1\nb: 2\n", "set {c = 6}", "a: 1\nb: 2\nc: 6\n"),
            ("a: 1", "set {c = 6}", "a: 1\nc: 6"),
            (
                "a: 1\r\nb: 2 # n",
                "set {c = 6}",
                "a: 1\r\nb: 2 # n\r\nc: 6",
            ),
            (
                "\u{feff}a: 1\r\nb: 2\r\n\r\n",
                "set {c = 6, d = 7}",
                "\u{feff}a: 1\r\nb: 2\r\nc: 6\r\nd: 7\r\n\r\n",
            ),
            (
                "m:\n   'a': 1\nz: 3\n",
                "set {m.c = 6, m.d = 7}",
                "m:\n   'a': 1\n   'c': 6\n   'd': 7\nz: 3\n",
            ),
            (
                "- &x a: 1\n- ? a\n  : 2\n",
                "at this | set many:true {c = 6}",
                "- &x a: 1\n  c: 6\n- ? a\n  : 2\n  c: 6\n",
            ),
        ];

        assert_eq!(
            cases.map(|(text, query, _)| set_over(text, query)),
            cases.map(|(.., edited)| edited.to_string()),
        );
    }

    /// Two mappings can end on one line, and the key of the inner one goes in
    /// above that of the outer one. The comments on that line and inside the inner
    /// mapping stay above the outer one's key, and those of the outer one below it.
    #[test]
    fn keys_of_nested_blocks_go_in_among_their_comments() {
        let cases = [
            ("x:\n  b: 1\n", "x:\n  b: 1\n  c: 6\nd: 7\n"),
            (
                "x:\n  b: 1 # on\n  # in\n# below\n",
                "x:\n  b: 1 # on\n  c: 6\n  # in\nd: 7\n# below\n",
            ),
        ];
        assert_eq!(
            cases.map(|(text, _)| set_over(text, "set {d = 7, x.c = 6}")),
            cases.map(|(_, edited)| edited.to_string()),
        );
    }

    /// A key goes in below whatever the last entry of a block holds. The empty
    /// lines under a `|+` scalar are a part of its text and stay above the key.
    #[test]
    fn a_key_goes_in_below_the_last_value_of_a_block() {
        let cases = [
            ("b:\n", "b:\nc: 6\n"),
            ("b: # note\n", "b: # note\nc: 6\n"),
            ("b: *x\n", "b: *x\nc: 6\n"),
            ("<<: *y\n", "<<: *y\nc: 6\n"),
            ("b: |\n  t\n\n", "b: |\n  t\nc: 6\n\n"),
            ("b: |+\n  t\n\n # n\n", "b: |+\n  t\n\n # n\nc: 6\n"),
            ("b: |+ # n\n\n", "b: |+ # n\n\nc: 6\n"),
            (
                "b:\n  - |+\n    t\n\n  # n\n\n",
                "b:\n  - |+\n    t\n\n  # n\nc: 6\n\n",
            ),
            (
                "b:\r\n  - >+ # n\r\n    t\r\n\r\n",
                "b:\r\n  - >+ # n\r\n    t\r\n\r\nc: 6\r\n",
            ),
            ("b: 2\n: 3\n", "b: 2\nc: 6\n: 3\n"),
        ];
        let file = |entry: &str| format!("x: &x 1\ny: &y {{p: 1}}\n{entry}");

        assert_eq!(
            cases.map(|(entry, _)| set_over(&file(entry), "set {c = 6}")),
            cases.map(|(_, edited)| file(edited)),
        );
        for (entry, edited) in cases {
            let mut read = scalars(&doc(&file(edited)).root());
            read.retain(|value| value != "$.c Int(6)");
            assert_eq!(
                read,
                scalars(&doc(&file(entry)).root()),
                "{entry:?} should keep its values"
            );
        }
    }

    /// One `set` can add a key below a value that it replaces or fills in.
    #[test]
    fn a_key_goes_in_below_a_replaced_value_of_a_block() {
        assert_eq!(
            ["a: 1\nb: 2 # n\n", "a: 1\nb:\n", "a: 1\nb: |+\n  t\n\n"]
                .map(|text| set_over(text, "set {b = 5, c = 6}")),
            [
                "a: 1\nb: 5 # n\nc: 6\n",
                "a: 1\nb: 5\nc: 6\n",
                "a: 1\nb: 5\n\nc: 6\n",
            ],
        );
    }

    /// A line below a scalar that ends the file with no line break would add one
    /// to its text, except after `|-` or where the scalar has no text. The `a: 1`
    /// of `[a: 1]` stands on no line of its own and takes no key either, nor does
    /// a merge key there.
    #[test]
    fn a_key_goes_in_only_where_it_changes_no_other_value() {
        let set = |text: &str, query: &str| {
            try_set(text, query).map_err(|refusal| (refusal.code, refusal.message))
        };
        let refused = |reason: &str| Err((Code::Unsupported, reason.to_string()));
        let text_ends = "a new key would add a line break to the text that ends the file";

        assert_eq!(
            ["a: |\n  t", "a: >+ # n\n  t", "a: |-\n  t", "a: |"]
                .map(|text| set(text, "set {c = 6}")),
            [
                refused(text_ends),
                refused(text_ends),
                Ok("a: |-\n  t\nc: 6".to_string()),
                Ok("a: |\nc: 6".to_string()),
            ],
        );
        assert_eq!(
            [
                set("[a: 1]\n", "at this | set {c = 6}"),
                set("x: &x {a: 1}\nl: [<<: *x]\n", "at l | set {a = 5}"),
            ],
            [(); 2].map(|()| refused("the file has no place for a new key in this record")),
        );
    }

    /// A `set` copies the text of a value to a place where it reads as that
    /// value, and spells the value anew for any other. Each case is the text of
    /// `a` with the texts it becomes as the value of the key `c` and inside the
    /// brackets of `l`, both above the anchor that the text of `a` can read.
    #[test]
    fn a_copied_value_reads_back_in_its_place() {
        let copied = |spelled: &str| {
            let text = format!("c: 3\nl: [4]\nx: &x 1\na:{spelled}\nz: 0\n");
            let edited = doc(&set_over(&text, "set {c = a, l = [a]}")).root();
            let copies = [
                child(&edited, "c"),
                child(&edited, "l").at(0).expect("the copy"),
            ];

            let value = Value::Node(child(&doc(&text).root(), "a"));
            assert_eq!(
                copies.clone().map(Value::Node),
                [value.clone(), value],
                "{spelled:?} should read back"
            );
            copies.map(|copy| copy.text().to_string())
        };
        let both = |spelled, text| (spelled, [text, text]);

        let cases = [
            both(" {b: 1}", "{b: 1}"),
            both(" [b, c: 1]", "[b, c: 1]"),
            both(" '&y, it''s'", "'&y, it''s'"),
            both(r#" "\x41, b""#, r#""\x41, b""#),
            both(" [!!str 5]", "[!!str 5]"),
            both(" 2026-01-02", "2026-01-02"),
            both(" 0x1F", "0x1F"),
            both(" ----- a & b", "----- a & b"),
            (" x, y", ["x, y", r#""x, y""#]),
            (" x [y]", ["x [y]", r#""x [y]""#]),
            (" x {y}", ["x {y}", r#""x {y}""#]),
            (" :8080", [":8080", r#"":8080""#]),
            (" h://x/?q", ["h://x/?q", r#""h://x/?q""#]),
            both("\n  b: 1\n  d: x, y", r#"{b: 1, d: "x, y"}"#),
            both(
                "\n  80: 1\n  ~: 2\n  'c d': 3\n  \"\\x41\": 4\n  :8080: 5",
                r#"{80: 1, ~: 2, 'c d': 3, "\x41": 4, ":8080": 5}"#,
            ),
            both(
                "\n  ? e, f\n  : 5\n  ? g\n    h\n  : 6\n  ? - i\n  : 7\n  ? j: 1\n  : 8",
                r#"{"e, f": 5, "g h": 6, "- i": 7, "j: 1": 8}"#,
            ),
            both(
                "\n  ? |\n    b\n    c\n  : 5\n  d: 6",
                r#"{"b\nc\n": 5, d: 6}"#,
            ),
            both(
                "\n  &z k: 9\n  !!int \"0\": 1\n  *x : 2",
                r#"{"k": 9, "0": 1, "1": 2}"#,
            ),
            both("\n  - 1\n  - - 0x2", "[1, [0x2]]"),
            both(
                "\n  - !!str on\n  - !!str &y # n\n    on\n  - !t on\n  - !t 'on'\n  - !t 0x1F",
                r#"["on", "on", "on", 'on', 0x1F]"#,
            ),
            both(
                "\n  - !!bool on\n  - !!float 1_0.5\n  - !!int 0b11\n  - !!timestamp 2026-01-02",
                "[on, 1_0.5, 0b11, 2026-01-02]",
            ),
            both(" |\n  one\n  two", r#""one\ntwo\n""#),
            both(" one\n  two", r#""one two""#),
            both(" one\r  two", r#""one two""#),
            both("", "null"),
            both(" |", r#""""#),
            both(" >", r#""""#),
            both(" &y", "null"),
            both(" *y", "null"),
            both(" !!str", "null"),
            both(" ---", r#""---""#),
            both(" ... z", r#""... z""#),
            both(" [*x, 2]", "[1, 2]"),
            both(" [&y 1]", "[1]"),
            both(" {&y k: 1}", r#"{"k": 1}"#),
            both(" {*x : 1}", r#"{"1": 1}"#),
        ];
        assert_eq!(
            cases.map(|(spelled, _)| copied(spelled)),
            cases.map(|(_, texts)| texts.map(String::from)),
        );
    }

    /// A plain text with a comma takes quotes wherever brackets stand around
    /// its new place, so it stays one value there.
    #[test]
    fn a_copy_inside_brackets_stays_one_value() {
        let over = |c: &str, query: &str| set_over(&format!("c: {c}\na: x, y\n"), query);

        assert_eq!(
            [
                over("{k: {j: 1}}", "set {c.k.j = a}"),
                over("[k: 1]", "at c\nset {k = @parent.a}"),
                over("{}", "set {c.k = a}"),
            ],
            [r#"{k: {j: "x, y"}}"#, r#"[k: "x, y"]"#, r#"{"k": "x, y"}"#,]
                .map(|c| format!("c: {c}\na: x, y\n")),
        );
    }

    /// The copy of a record holds each entry that its merge key brought in, spelled
    /// as at the anchor, and no `<<`. An alias that overrides one is spelled as the
    /// value it reads.
    #[test]
    fn a_copied_record_spells_the_entries_it_merged() {
        let file = |c: &str, a: &str| format!("c: {c}\nm: &m {{p: 1, q: 1}}\na:{a}\n");
        let cases = [
            (" {<<: *m, q: 2}", "{p: 1, q: 2}"),
            ("\n  <<: *m\n  q: 2", "{p: 1, q: 2}"),
            (" {<<: *m, &y p: *y, q: *z}", r#"{"p": "p", q: null}"#),
        ];

        assert_eq!(
            cases.map(|(a, _)| set_over(&file("3", a), "set {c = a}")),
            cases.map(|(a, c)| file(c, a)),
        );
    }

    /// A record that merges another holds both its `<<` and the entries merged in,
    /// so a merge of that record copies the entries alone. A `<<` in quotes is an
    /// entry like any other, and overrides no merge key.
    #[test]
    fn a_merge_of_a_merge_reads_each_entry_once() {
        let doc = doc(concat!(
            "n: &n {80: 1}\n",
            "m: &m {<<: *n, q: 2}\n",
            "a: &a {<<: *m, '<<': 3}\n",
            "b: {<<: *a, r: 4}\n",
        ));
        let entries = ["a", "b"].map(|name| child(&doc.root(), name).entries());
        let int = |int| Some(Scalar::Int(int));

        assert_eq!(
            entries.each_ref().map(|entries| {
                entries
                    .iter()
                    .map(|(key, node)| (&**key, node.form(), node.scalar()))
                    .collect::<Vec<_>>()
            }),
            [
                vec![
                    ("<<", Form::Merge, Some(Scalar::Null)),
                    ("80", Form::Merged, int(1)),
                    ("q", Form::Merged, int(2)),
                    ("<<", Form::Plain, int(3)),
                ],
                vec![
                    ("<<", Form::Merge, Some(Scalar::Null)),
                    ("80", Form::Merged, int(1)),
                    ("q", Form::Merged, int(2)),
                    ("<<", Form::Merged, int(3)),
                    ("r", Form::Plain, int(4)),
                ],
            ],
        );
    }

    /// A merge key takes a list of records or a record in the text as well as an
    /// alias, whose anchor can hold such a list. The first record that holds a key
    /// gives its value, and a key of the mapping's own wins over each.
    #[test]
    fn a_merge_key_reads_each_record_it_takes() {
        let cases = [
            (
                "<<: [*a, *b]",
                "<< Merge, p Merged *a 1, q Merged *a 1, r Overrides *b 3",
            ),
            (
                "<<: [*b, *a]",
                "<< Merge, q Merged *b 2, p Merged *a 1, r Overrides *b 3",
            ),
            (
                "<<:\n  - *a\n  - *b",
                "<< Merge, p Merged *a 1, q Merged *a 1, r Overrides *b 3",
            ),
            (
                "<<: *l",
                "<< Merge *l, q Merged *l 2, p Merged *l 1, r Overrides *l 3",
            ),
            ("<<: {p: 9}", "<< Merge, p Merged 9, r Plain 3"),
            ("<<:\n    p: 9", "<< Merge, p Merged 9, r Plain 3"),
            (
                "<<: [*b, {t: 4, r: 4}]",
                "<< Merge, q Merged *b 2, t Merged 4, r Overrides *b 3",
            ),
            (
                "<<: {<<: [*b], q: 5}",
                "<< Merge, q Merged 5, r Overrides 3",
            ),
            ("<<: []", "<< Merge, r Plain 3"),
        ];

        assert_eq!(
            cases.map(|(entry, _)| merging(entry)),
            cases.map(|(_, entries)| entries.to_string()),
        );
    }

    /// A mapping merges each of its merge keys. A later one gives the value of a key that
    /// both read, also where its anchor stands between the two. A key of the mapping's
    /// own wins over each, as does a `<<` that merges nothing over a merged `<<`.
    #[test]
    fn a_later_merge_key_wins_over_an_earlier_one() {
        let cases = [
            (
                "<<: *a\n  <<: *b",
                "<< Merge *a, p Merged *a 1, << Merge *b, q Merged *b 2, r Overrides *b 3",
            ),
            (
                "<<: *b\n  <<: *a",
                "<< Merge *b, << Merge *a, p Merged *a 1, q Merged *a 1, r Overrides *b 3",
            ),
            (
                "<<: *a\n  k: &e {q: 5}\n  <<: *e",
                "<< Merge *a, p Merged *a 1, k Plain, << Merge *e, q Merged *e 5, r Plain 3",
            ),
            (
                "q: 9\n  <<: *a\n  p: 8\n  <<: *b",
                "q Overrides *b 9, << Merge *a, p Overrides *a 8, << Merge *b, r Overrides *b 3",
            ),
            (
                "<<: [*a, *b]\n  <<: {q: 7}",
                "<< Merge, p Merged *a 1, << Merge, q Merged 7, r Overrides *b 3",
            ),
            (
                "<<: {p: 7, s: 7, s: 8}\n  <<: *l",
                "<< Merge, s Merged 7, s Merged 8, << Merge *l, q Merged *l 2, p Merged *l 1, r Overrides *l 3",
            ),
            (
                "<<: *a\n  \"<<\": *b",
                "<< Merge *a, p Merged *a 1, q Merged *a 1, << Alias *b, r Plain 3",
            ),
            (
                "<<: {'<<': 7}\n  <<: {p: 9}",
                "<< Merge, << Merged 7, << Merge, p Merged 9, r Plain 3",
            ),
            (
                "<<: 5\n  <<: {'<<': 7}",
                "<< Overrides 5, << Merge, r Plain 3",
            ),
        ];

        assert_eq!(
            cases.map(|(entry, _)| merging(entry)),
            cases.map(|(_, entries)| entries.to_string()),
        );
    }

    /// An entry that a later merge key replaces stands nowhere in the mapping, so the
    /// entries around it are neighbors, also in a copy of the mapping.
    #[test]
    fn the_entries_around_a_replaced_one_are_neighbors() {
        let doc =
            doc("a: &a {p: {t: 1}, q: 1}\nm: &m {<<: *a, k: &b {q: 2, p: 3}, <<: *b}\nn: *m\n");
        let mappings = ["m", "n"].map(|name| child(&doc.root(), name));
        let read = mappings.map(|mapping| {
            let last = mapping.children().pop();
            let back: Vec<String> = iter::successors(last, NodeRef::previous_sibling)
                .map(|node| format!("{} {}", node.position(), node.key().unwrap_or_default()))
                .collect();
            (mapping.len(), back.join(", "))
        });

        let entries = "4 p, 3 q, 2 <<, 1 k, 0 <<".to_string();
        assert_eq!(read, [(Some(3), entries.clone()), (Some(3), entries)]);
    }

    /// A pair that is an item of a list is a mapping of one entry, so a merge key
    /// there merges under the same rules.
    #[test]
    fn a_merge_key_can_be_the_one_pair_of_an_item() {
        let doc = doc(
            "x: &x {a: 1, c: 2}\nl: [<<: *x, b: 1, <<: [*x, {d: 3}], ? <<: {d: 3}, \"<<\": *x, &k <<: 4, *k : *x]\n",
        );
        let items = child(&doc.root(), "l").children();
        assert_eq!(
            items.iter().map(forms).collect::<Vec<_>>(),
            [
                "<< Merge *x, a Merged *x 1, c Merged *x 2",
                "b Plain 1",
                "<< Merge, a Merged *x 1, c Merged *x 2, d Merged 3",
                "<< Merge, d Merged 3",
                "<< Alias *x",
                "<< Plain 4",
                "<< Merge *x, a Merged *x 1, c Merged *x 2",
            ],
        );
    }

    /// An alias of a `<<` is a merge key too, and an alias of a `<<` in quotes is a
    /// field of that name.
    #[test]
    fn an_alias_of_a_merge_key_merges() {
        let cases = [
            (
                "&k <<: *a\n  *k : *b",
                "<< Merge *a, p Merged *a 1, << Merge *b, q Merged *b 2, r Overrides *b 3",
            ),
            (
                "&k <<: {}\n  *k : [*a, {t: 4}]",
                "<< Merge, << Merge, p Merged *a 1, q Merged *a 1, t Merged 4, r Plain 3",
            ),
            (
                "k: {&k '<<': 1}\n  *k : *a",
                "k Plain, << Alias *a, r Plain 3",
            ),
        ];
        assert_eq!(
            cases.map(|(entry, _)| merging(entry)),
            cases.map(|(_, entries)| entries.to_string()),
        );
    }

    /// A list merges whole or not at all, so one with an element that is no record
    /// stays a field. So does any other value that is no record, and a key in quotes.
    #[test]
    fn a_merge_key_with_no_record_is_a_field() {
        let entries = [
            "<<: [*a, 1]",
            "<<: [*a, [*b]]",
            "<<: [*a, ~]",
            "<<: [*nope]",
            "<<: ~",
            "\"<<\": [*a]",
            "'<<': {p: 9}",
        ];
        assert_eq!(
            entries.map(merging),
            entries.map(|_| "<< Plain, r Plain 3".to_string()),
        );
    }

    /// A merge key copies what it holds, so one over more nodes than an alias copies
    /// stays a field.
    #[test]
    fn a_merge_key_of_too_many_nodes_is_a_field() {
        let list = |records: usize| format!("<<: [{}]", vec!["{}"; records].join(", "));
        assert_eq!(
            [9_999, 10_000].map(|records| merging(&list(records))),
            ["<< Merge, r Plain 3", "<< Plain, r Plain 3"],
        );
    }

    /// A merge key that brings little in still reads each of its records, and all merge
    /// keys of a text read no more than so many.
    #[test]
    fn a_merge_key_past_the_most_records_reads_none() {
        let records = "{}, ".repeat(9_000);
        let mut text = format!("l: &l [{records}{{p: 1}}]\n");
        for at in 0..200 {
            text.push_str(&format!("m{at}: {{<<: *l}}\n"));
        }

        let doc = doc(&text);
        assert_eq!(
            ["m0", "m199"].map(|key| child(&doc.root(), key).children().len()),
            [2, 1],
        );
    }

    /// The entries of a mapping of `entry` and `r: 3` over two anchored records and a
    /// list of both, as [`forms`] gives them.
    fn merging(entry: &str) -> String {
        let doc = doc(&format!(
            "a: &a {{p: 1, q: 1}}\nb: &b {{q: 2, r: 2}}\nl: &l [*b, *a]\nc:\n  {entry}\n  r: 3\n"
        ));
        forms(&child(&doc.root(), "c"))
    }

    /// Each entry of `record` by its key, its form, the anchor it comes through, and
    /// its number.
    fn forms(record: &NodeRef) -> String {
        let entries: Vec<String> = record
            .entries()
            .iter()
            .map(|(key, node)| {
                let alias = node.alias().map(|name| format!(" *{name}"));
                let int = match node.scalar() {
                    Some(Scalar::Int(int)) => format!(" {int}"),
                    _ => String::new(),
                };
                format!("{key} {:?}{}{int}", node.form(), alias.unwrap_or_default())
            })
            .collect();
        entries.join(", ")
    }

    /// A list or a record of a merge key can have an anchor, which an alias reads as
    /// any other.
    #[test]
    fn the_value_of_a_merge_key_keeps_its_anchor() {
        let doc = doc("c: {<<: &m {t: 4}}\nd: *m\n");
        let merge = child(&child(&doc.root(), "c"), "<<");

        assert_eq!(
            (
                (merge.form(), merge.anchor(), merge.alias()),
                scalars(&child(&doc.root(), "d")),
            ),
            (
                (Form::Merge, Some("m"), None),
                vec!["$.d.t Int(4)".to_string()],
            ),
        );
    }

    /// A `**` finds a value that a merge key brings in beside the `<<`, and not a second
    /// time inside it.
    #[test]
    fn a_descent_reads_a_merged_value_once() {
        let text = "a: &a {t: {d: 1}}\nb: {<<: [*a, {u: {d: 2}}]}\nc: {<<: {t: {d: 3}}}\n";
        let plan = plan::plan(&parser::parse("at **.d").node, &Own(doc(text)));
        let paths: Vec<String> = run::run(&plan.expect("a plan"), RunOptions::default())
            .filter_map(|event| match event {
                Event::Rows(rows) => Some(rows),
                _ => None,
            })
            .flatten()
            .filter_map(|row| Some(row.origin?.path()))
            .collect();

        assert_eq!(paths, ["$.a.t.d", "$.b.t.d", "$.b.u.d", "$.c.t.d"]);
    }

    /// The rows of a mapping are the values that a loader reads in it, so the `<<` of a
    /// merge key gives none, and an edit of every row is no edit of the merge key. The
    /// `<<` still reads by its name.
    #[test]
    fn a_merge_key_gives_no_row_of_its_mapping() {
        let text = "x: &x {a: 1}\nm: {<<: *x, b: 2}\nn: {<<: [*x, {c: 3}]}\n";
        let values = |query: &str| {
            let rows = rows_of(text, query);
            let values: Vec<String> = rows.iter().map(|row| row.value.to_string()).collect();
            values.join(" ")
        };
        let made = "select {rows = [m, n]} | at rows | derive {k = 1} | at this";
        let cases = [
            ("at m", "1 2"),
            ("at m.*", "1 2"),
            ("at m.**", "1 2"),
            ("at n", "1 3"),
            ("at n.**", "1 3"),
            (made, "1 2 1 1 3 1"),
            ("at n.`<<`", "{a = 1} {c = 3}"),
            ("at n.**.`<<`", "[{a = 1}, {c = 3}]"),
            (
                "select {v = n.`<<`} | at **",
                "[{a = 1}, {c = 3}] {a = 1} 1 {c = 3} 3",
            ),
        ];
        assert_eq!(
            cases.map(|(query, _)| values(query)),
            cases.map(|(_, values)| values.to_string()),
        );

        let jobs =
            |k: &str| format!("e: &e {{}}\nm:\n  <<: *e\n  p: {{k: {k}}}\n  q: {{k: {k}}}\n");
        let edited = try_set(&jobs("1"), "at m | set many:true {k = 5}");
        assert_eq!(edited.expect("the edit writes"), jobs("5"));
    }

    /// A merge key over a list reads the aliases and the records in it, and opens like
    /// any list. An entry that comes from a record in the text of the merge key has a
    /// note on the `<<`, since no anchor holds it.
    #[test]
    fn a_merge_key_shows_the_records_it_takes() {
        let text = concat!(
            "a: &a {p: 1}\n",
            "b: {<<: [*a, {q: 2}], q: 3}\n",
            "c: {<<: [*a, {q: 2}, {}, *a]}\n",
            "d: {<<: &d {p: 9}}\n",
        );
        let rows: Vec<Row> = Arc::new(DocRelation(doc(text))).scan().collect();
        let expanded = HashSet::from([".b.`<<`".to_string()]);
        let tree = shape::tree_rows(&rows, &[], &HashSet::new(), &expanded, 1);
        let read: Vec<(&str, Option<RowTag>, &str, Option<&str>)> = tree
            .iter()
            .map(|row| (&*row.label, row.tag, &*row.value, row.note.as_deref()))
            .collect();
        let (anchor, alias) = (Some(RowTag::Anchor), Some(RowTag::Alias));
        let below = Some("keys merged in below");

        assert_eq!(
            read,
            [
                ("a", anchor, "", None),
                ("p", None, "1", None),
                ("b", None, "", None),
                ("<<", None, "", below),
                ("[0]", alias, "{\u{2026}}", Some("from *a")),
                ("[1]", None, "{\u{2026}}", None),
                ("p", None, "1", Some("from *a")),
                ("q", None, "3", Some("overrides <<")),
                ("c", None, "", None),
                ("<<", None, "[*a, {\u{2026}}, {}, +1]", below),
                ("p", None, "1", Some("from *a")),
                ("q", None, "2", Some("from <<")),
                ("d", None, "", None),
                ("<<", anchor, "{\u{2026}}", below),
                ("p", None, "9", Some("from <<")),
            ],
        );
    }

    /// The copy of a record holds the entries that its merge keys took from two records,
    /// and no `<<`.
    #[test]
    fn a_copy_spells_what_two_records_merged_in() {
        let merges = ["<<: [*a, *b]", "<<: *b, <<: *a"];
        let file = |merge: &str, d: &str| {
            format!("a: &a {{p: 1, q: 1}}\nb: &b {{q: 2, r: 2}}\nc: {{{merge}, r: 3}}\nd: {d}\n")
        };
        assert_eq!(
            merges.map(|merge| set_over(&file(merge, "0"), "set {d = c}")),
            merges.map(|merge| file(merge, "{p: 1, q: 1, r: 3}")),
        );
    }

    /// The text of a value that an alias or a merge key brought in stands at the
    /// anchor, and so does the key of an entry that was merged in. A loader reads
    /// `on` and a date by their text, so in quotes each is another value.
    #[test]
    fn a_copy_takes_its_text_from_the_anchor() {
        let file = |a: &str, c: &str| {
            format!(
                "x: &x on\nd: &d\n  when: 2026-10-31\n  'k y': *x\n  l: [on, 0x1F]\ny: *x\n\
                 m: &m {{<<: *d, 80: *x}}\na: {a}\nc: {c}\n"
            )
        };
        let d = "when: 2026-10-31, 'k y': on, l: [on, 0x1F]";
        let cases = [
            ("*x", "on".to_string()),
            ("[*x]", "[on]".to_string()),
            ("*d", format!("{{{d}}}")),
            ("{<<: *d, z: 1}", format!("{{{d}, z: 1}}")),
            ("*m", format!("{{{d}, 80: on}}")),
            ("{<<: *m}", format!("{{{d}, 80: on}}")),
        ];

        assert_eq!(
            cases
                .each_ref()
                .map(|(a, _)| set_over(&file(a, "0"), "set {c = a}")),
            cases.each_ref().map(|(a, c)| file(a, c)),
        );
    }

    /// The top of a copy leads to the node it copies, one copy at a time, and an
    /// alias with no anchor to none. A node below the top stands where its original
    /// does.
    #[test]
    fn a_copy_leads_to_its_original() {
        let doc = doc("x: &x 1\nd: &d {k: *x, l: [2]}\na: {<<: *d}\nb: *d\nc: *nope\n");
        let originals: Vec<(String, String)> = doc
            .root()
            .children()
            .into_iter()
            .flat_map(|child| [vec![child.clone()], child.children()].concat())
            .filter_map(|node| Some((node.path(), node.original()?.path())))
            .collect();

        assert_eq!(
            originals,
            [
                ("$.d.k", "$.x"),
                ("$.a.k", "$.d.k"),
                ("$.a.l", "$.d.l"),
                ("$.b", "$.d"),
                ("$.b.k", "$.x"),
            ]
            .map(|(copy, original)| (copy.to_string(), original.to_string())),
        );
    }

    /// A key of the file keeps its text in a copy, where a name that the query
    /// gives a value takes quotes. JSON takes no bare key, and an escape can mean
    /// another character in YAML, so no key goes from one format to the other as
    /// it stands.
    #[test]
    fn a_copied_key_keeps_its_text_in_its_format() {
        let text = "a:\n  80: 1\nb: 0\n";
        assert_eq!(
            set_over(text, "set {b = {a = a, c = a}}"),
            "a:\n  80: 1\nb: {a: {80: 1}, \"c\": {80: 1}}\n",
        );

        let yaml = Value::Node(child(&doc(text).root(), "a"));
        let json5 = json::read("t.json5", Arc::from(r"{'\x41': 1, b: 2}"), Dialect::Json5);
        assert_eq!(
            [
                mutate::spell(&yaml, Format::Json(Dialect::Json), false),
                mutate::spell(&Value::Node(json5.root()), Format::Yaml, false),
            ],
            [r#"{"80": 1}"#, r#"{"A": 1, "b": 2}"#],
        );
    }

    /// A plain string with a comma in it takes quotes in a list in brackets, where the
    /// comma would end the element, and keeps its text beside a key.
    #[test]
    fn a_plain_string_goes_over_a_value_by_its_place() {
        let root = doc("a: x, y\nb: 1\nc: [1]\n").root();
        let plain = Value::Node(child(&root, "a"));
        let over = |node: &NodeRef| mutate::spell_over(&plain, node);

        let element = child(&root, "c").children().remove(0);
        assert_eq!(
            [over(&child(&root, "b")), over(&element)],
            ["x, y", r#""x, y""#],
        );
    }

    /// A merge key takes nothing but a record. So a `set` that puts another value in
    /// place of a record that a merge key reads is refused, also where that record
    /// overrides an entry of another one. A plain alias reads any value.
    #[test]
    fn a_merge_key_keeps_its_record() {
        let refused = [
            ("x: &x {a: 1}\nm: {<<: *x}\n", "null"),
            ("&k x: !t &x # n\n  a: &a 1\nm:\n  - <<: *x\n", "5"),
            ("y: &y {x: 1}\n<<: *y\nx: &x {a: 1}\nm: {<<: *x}\n", "[1]"),
            ("y: &y {a: 1}\nx: &x {b: 2}\nm: {<<: *y, <<: *x}\n", "5"),
            ("x: &x {a: 1}\nl: [<<: *x]\n", "5"),
        ];
        assert_eq!(
            refused.map(
                |(text, value)| try_set(text, &format!("set {{x = {value}}}"))
                    .map_err(|refusal| (refusal.code, refusal.message))
            ),
            refused.map(|_| Err((
                Code::Type,
                "`<<: *x` takes a record, and this `set` puts another value there".to_string()
            ))),
        );

        let merged = "x: &x {a: 1, b: 2}\nz: {c: 3}\nm: {<<: *x}\n";
        let written = [
            (
                merged,
                "set {x = {a = 5}}",
                "x: &x {\"a\": 5}\nz: {c: 3}\nm: {<<: *x}\n",
            ),
            (
                merged,
                "set {x.d = 5}",
                "x: &x {a: 1, b: 2, d: 5}\nz: {c: 3}\nm: {<<: *x}\n",
            ),
            (
                merged,
                "set {z = 5}",
                "x: &x {a: 1, b: 2}\nz: 5\nm: {<<: *x}\n",
            ),
            (merged, "set {x = 5, m = 6}", "x: &x 5\nz: {c: 3}\nm: 6\n"),
            ("x: &x {a: 1}\nm: *x\n", "set {x = 5}", "x: &x 5\nm: *x\n"),
            (
                "x: &x 1\nm: {<<: *x}\n",
                "set {x = 5}",
                "x: &x 5\nm: {<<: *x}\n",
            ),
            (
                "x: &x {a: 1}\ny: &x {}\nm: {<<: *x}\n",
                "set {x = 5}",
                "x: &x 5\ny: &x {}\nm: {<<: *x}\n",
            ),
        ];
        assert_eq!(
            written.map(|(text, query, _)| set_over(text, query)),
            written.map(|(_, _, edited)| edited.to_string()),
        );
    }

    /// A merge key takes a list of records too, and each item of that list a record
    /// alone. So a `set` can put such a list in place of a record that a `<<` reads
    /// through an alias, and not in place of an item.
    #[test]
    fn a_merge_key_keeps_the_records_of_its_list() {
        let text = concat!(
            "a: &a {p: 1}\n",
            "b: &b {p: 1}\n",
            "l: &l [*a, {q: 2}]\n",
            "m: &m {<<: *l}\n",
            "n: {<<: [{t: 1}]}\n",
            "o: {<<: *b}\n",
            "p: *m\n",
        );
        let item = "an item of a `<<`";
        let refused = [
            ("set {a = 5}", "`*a` in a `<<`"),
            ("set {a = [{p = 5}]}", "`*a` in a `<<`"),
            ("set {l = 5}", "`<<: *l`"),
            ("set {l = [a, 5]}", "`<<: *l`"),
            ("set {b = [b, null]}", "`<<: *b`"),
            ("at l\nfilter q == 2\nset {this = 5}", item),
            ("at n.`<<`\nfilter t == 1\nset {this = [{t = 5}]}", item),
        ];
        assert_eq!(
            refused.map(|(query, _)| try_set(text, query)
                .map_err(|refusal| (refusal.code, refusal.message))),
            refused.map(|(_, what)| Err((
                Code::Type,
                format!("{what} takes a record, and this `set` puts another value there")
            ))),
        );

        let written = [
            ("set {a = {p = 5}}", "a: &a {p: 1}", "a: &a {\"p\": 5}"),
            ("set {l = [b]}", "[*a, {q: 2}]", "[{p: 1}]"),
            ("set {l = []}", "[*a, {q: 2}]", "[]"),
            ("set {l = b}", "[*a, {q: 2}]", "{p: 1}"),
            ("set {b = [{p = 5}]}", "&b {p: 1}", "&b [{\"p\": 5}]"),
            (
                "at l\nfilter q == 2\nset {this = {q = 5}}",
                "{q: 2}",
                "{\"q\": 5}",
            ),
            ("at n.`<<`\nfilter t == 1\nset {t = 5}", "t: 1", "t: 5"),
            (
                "set {l = 5, m = 6}",
                "[*a, {q: 2}]\nm: &m {<<: *l}",
                "5\nm: &m 6",
            ),
            (
                "set {a = 5, l = [b]}",
                "{p: 1}\nb: &b {p: 1}\nl: &l [*a, {q: 2}]",
                "5\nb: &b {p: 1}\nl: &l [{p: 1}]",
            ),
        ];
        assert_eq!(
            written.map(|(query, _, _)| set_over(text, query)),
            written.map(|(_, from, to)| text.replacen(from, to, 1)),
        );
    }

    /// The `<<` of a merge key takes no value of a `set`, since a loader reads
    /// nothing but a record there. That goes for a `set` over each `<<` of a file too.
    #[test]
    fn a_merge_key_takes_no_value() {
        let refusals = |merge: &str| {
            let text = format!("x: &x {{a: 1}}\nm: {{<<: {merge}, a: 2}}\n");
            ["set {m.`<<` = 6}", "at **.`<<`\nset many:true {this = 6}"].map(|query| {
                try_set(&text, query).map_err(|refusal| (refusal.code, refusal.message))
            })
        };
        let refused = |message: &str| [(); 2].map(|()| Err((Code::Alias, message.to_string())));

        assert_eq!(
            ["*x", "[*x]"].map(refusals),
            [
                refused("this value comes through `*x`, so edit the anchor"),
                refused("this value comes through `<<`, so edit it there"),
            ],
        );
    }

    /// No anchor holds the records in the text of a merge key. So a write that no key
    /// overrides there is refused with a word on the `<<`, as is one over the whole
    /// value of the merge key.
    #[test]
    fn a_write_through_a_merge_key_of_records_is_refused() {
        let text = "x: &x {a: 1}\nm: {<<: [*x, {r: {d: 1}, [k]: 2}]}\n";
        let queries = [
            "set {m.`<<` = [x]}",
            "set {m.r.d = 6}",
            "at m\nfilter this == 2\nset {this = 6}",
        ];

        assert_eq!(
            queries.map(
                |query| try_set(text, query).map_err(|refusal| (refusal.code, refusal.message))
            ),
            queries.map(|_| Err((
                Code::Alias,
                "this value comes through `<<`, so edit it there".to_string()
            ))),
        );
    }

    /// An alias in a mapping's own key is the one its value comes through, whatever the
    /// key overrides.
    #[test]
    fn a_write_to_an_alias_that_overrides_names_its_own_anchor() {
        let merges = ["*x", "[{a: 1}]"];
        assert_eq!(
            merges.map(|merge| {
                let text = format!("x: &x {{a: 1}}\ny: &y 2\nm: {{<<: {merge}, a: *y}}\n");
                try_set(&text, "set {m.a = 5}").map_err(|refusal| refusal.message)
            }),
            merges.map(|_| Err("this value comes through `*y`, so edit the anchor".to_string())),
        );
    }

    /// A job that merges the defaults takes a `timeout` of its own in place of the
    /// one it inherits. The anchor and every other line stay as they are.
    #[test]
    fn a_set_overrides_what_a_job_inherits() {
        let run = "    run: cargo clippy --workspace\n";
        let text = FORMATS_YAML.replace(run, &format!("    <<: *defaults\n{run}"));
        let query = "filter @doc == 1\nat jobs\nfilter timeout < 45\nset many:true {timeout = 45}";

        assert_eq!(
            set_over(&text, query),
            text.replace(run, &format!("{run}    timeout: 45\n")),
        );
    }

    /// A key overrides a merged one only when a loader reads the two as one, so it
    /// has the text that the key has at the anchor. Between brackets a key takes
    /// quotes where its text would end early.
    #[test]
    fn an_overriding_key_is_spelled_as_at_the_anchor() {
        let cases = [
            ("80", "{<<: *x, \"b\":2", ", 80: 6}"),
            ("\"80\"", "{b: 2, <<: *x", ", \"80\": 6}"),
            ("'q r'", "{<<: *x, b: 2", ", 'q r': 6}"),
            ("/u/{id}", "{b: 2, <<: *x", ", \"/u/{id}\": 6}"),
            ("/u/{id}", "\n  'b': 2\n  <<: *x", "\n  /u/{id}: 6"),
            ("2026-10-31", "\n  <<: *x\n  \"b\": 2", "\n  2026-10-31: 6"),
        ];
        let file = |key: &str, mapping: &str| {
            format!("w: &w\n  {key}: 1\nx: &x {{<<: *w}}\nm: {mapping}\n")
        };
        let end = |mapping: &str| if mapping.starts_with('{') { "}" } else { "" };

        assert_eq!(
            cases.map(|(key, mapping, _)| set_over(
                &file(key, &format!("{mapping}{}", end(mapping))),
                "at m\nfilter this == 1\nset {this = 6}"
            )),
            cases.map(|(key, mapping, added)| file(key, &format!("{mapping}{added}"))),
        );
    }

    /// A mapping takes no key for a value that it merges already. It takes one where
    /// the same `set` changes that value at the anchor, or on the way from there,
    /// since the mapping would read the change.
    #[test]
    fn a_merged_value_stays_until_its_anchor_changes() {
        let file = |[z, y, x, m]: [&str; 4]| {
            format!("z: &z {z}\ny: &y {{{y}}}\nx: &x {{{x}}}\nm: {{<<: *x{m}}}\n")
        };
        let (z, y, x) = ("1", "a: 1, r: {d: 1}", "<<: *y, b: 1, c: *z, s: {<<: *y}");
        let cases = [
            ("m.a = 1, m.b = 1, m.c = 1, m.r = m.r", [z, y, x, ""]),
            ("y.a = 1, m.a = 1", [z, y, x, ""]),
            ("y.r.d = 1, x.s.a = 1, m.r = m.r, m.s = m.s", [z, y, x, ""]),
            (
                "x.b = 5, m.a = 1",
                [z, y, "<<: *y, b: 5, c: *z, s: {<<: *y}", ""],
            ),
            ("y.e = 5, m.a = 1", [z, "a: 1, r: {d: 1}, e: 5", x, ""]),
            (
                "y.a = 5, x.a = 1, m.a = 1",
                [z, "a: 5, r: {d: 1}", &format!("{x}, a: 1"), ""],
            ),
            ("m.a = 1, y.a = 5", [z, "a: 5, r: {d: 1}", x, ", a: 1"]),
            ("x.a = 5, m.a = 1", [z, y, &format!("{x}, a: 5"), ", a: 1"]),
            (
                "x.s.a = 5, m.s = m.s",
                [
                    z,
                    y,
                    "<<: *y, b: 1, c: *z, s: {<<: *y, a: 5}",
                    ", s: {a: 1, r: {d: 1}}",
                ],
            ),
            ("z = 5, m.c = 1", ["5", y, x, ", c: 1"]),
            ("y = {a = 5}, m.a = 1", [z, "\"a\": 5", x, ", a: 1"]),
            (
                "y.r.d = 5, m.r = m.r",
                [z, "a: 1, r: {d: 5}", x, ", r: {d: 1}"],
            ),
            (
                "y.r.e = 5, m.r = m.r",
                [z, "a: 1, r: {d: 1, e: 5}", x, ", r: {d: 1}"],
            ),
            ("y.a = 5, m.a = 5", [z, "a: 5, r: {d: 1}", x, ", a: 5"]),
        ];

        assert_eq!(
            cases.map(|(fields, _)| set_over(&file([z, y, x, ""]), &format!("set {{{fields}}}"))),
            cases.map(|(_, edited)| file(edited)),
        );
    }

    /// A value that came from a list of records stays where neither its record nor the
    /// list changes. A mapping takes a key for one that does not, and that key goes
    /// over an entry of a record in the merge key's own text too.
    #[test]
    fn a_value_merged_from_a_list_stays_until_either_changes() {
        let file = |[a, l, m, n]: [&str; 4]| {
            format!(
                "a: &a {{{a}}}\nb: &b {{p: 2, q: 2}}\nl: &l [{l}]\n\
                 m: {{<<: *l{m}}}\nn: {{<<: [*a, {{t: 1}}]{n}}}\n"
            )
        };
        let (a, l) = ("p: 1", "*a, *b");
        let cases = [
            ("m.p = 1, m.q = 2, n.p = 1, n.t = 1", [a, l, "", ""]),
            ("a.p = 5, m.p = 1, n.p = 1", ["p: 5", l, ", p: 1", ", p: 1"]),
            ("a = {z = 1}, n.p = 1", ["\"z\": 1", l, "", ", p: 1"]),
            ("l = [b], m.p = 1", [a, "{p: 2, q: 2}", ", p: 1", ""]),
            ("m.q = 5, n.t = 5", [a, l, ", q: 5", ", t: 5"]),
        ];

        assert_eq!(
            cases.map(|(fields, _)| set_over(&file([a, l, "", ""]), &format!("set {{{fields}}}"))),
            cases.map(|(_, edited)| file(edited)),
        );
    }

    /// A mapping reads the value of the later of two merge keys, so it takes a key of its
    /// own where that one changes and none where the earlier one does.
    #[test]
    fn a_value_merged_twice_stays_until_the_later_one_changes() {
        let file = |[x, y, m]: [&str; 3]| {
            format!("x: &x {{{x}}}\ny: &y {{{y}}}\nm: {{<<: *x, <<: *y{m}}}\n")
        };
        let (x, y) = ("a: 1, c: 1", "a: 2, b: 2");
        let cases = [
            ("m.a = 2, m.b = 2, m.c = 1", [x, y, ""]),
            ("x.a = 5, m.a = 2", ["a: 5, c: 1", y, ""]),
            ("y.a = 5, m.a = 2", [x, "a: 5, b: 2", ", a: 2"]),
            ("x.c = 5, m.c = 1", ["a: 1, c: 5", y, ", c: 1"]),
            ("m.a = 1", [x, y, ", a: 1"]),
        ];

        assert_eq!(
            cases.map(|(fields, _)| set_over(&file([x, y, ""]), &format!("set {{{fields}}}"))),
            cases.map(|(_, edited)| file(edited)),
        );
    }

    /// A record that wins over the one a mapping reads a key from can gain the key in the
    /// same step, itself, by a record that it merges, or with a new value. The mapping needs
    /// a key of its own then. It takes none where the record that gains the key gives way.
    #[test]
    fn a_merged_value_gives_way_to_a_gained_key() {
        let file = |c: &str| {
            let records = "a: &a {p: 1, k: &k {r: 2}}\nb: &b {r: &r 2}\nl: &l [*a]";
            let lone = "w: &w {<<: *a}\nx: &x {<<: *a, r: *r}";
            let lists = "m: &m {<<: [*b, *a]}\nn: &n {<<: [*a, *b]}";
            format!("{records}\n{lone}\n{lists}\nc: {{{c}}}\n")
        };
        let set = |c: &str, fields: &str| set_over(&file(c), &format!("set {{{fields}}}"));
        let hidden = [
            ("<<: [*a, *b]", "a.r = 5"),
            ("<<: *b, <<: *a", "a.r = 5"),
            ("<<: *k, <<: *a", "a.r = 5"),
            ("<<: *b, <<: *l", "a.r = 5"),
            ("<<: [*w, *b]", "a.r = 5"),
            ("<<: [*w, *b]", "w = w, a.r = 5"),
            ("<<: *n", "a.r = 5"),
            ("<<: *b, <<: *a", "a.r = 5, b.r = 2"),
            ("<<: [*a, *b]", "a = {r = 5}"),
            ("<<: [*a, *b]", "a = n"),
            ("<<: *b, <<: *l", "l = [{r = 5}]"),
        ];
        let read = [
            ("<<: [*b, *a]", "a.r = 5"),
            ("<<: *a, <<: *b", "a.r = 5"),
            ("<<: [*m]", "a.r = 5"),
            ("<<: *x", "a.r = 5"),
            ("<<: *n", "a.r = 5, n.r = 2"),
            ("<<: [*a, *b]", "a.q = 5"),
            ("<<: [*a, *b]", "a = {q = 5}"),
            ("<<: *b, <<: *l", "l = [{q = 5}]"),
            ("<<: [*w, *b]", "w = {q = 5}, a.r = 5"),
        ];

        assert_eq!(
            hidden.map(|(c, step)| set(c, &format!("{step}, c.r = 2"))),
            hidden.map(|(c, step)| set(&format!("{c}, r: 2"), step)),
        );
        assert_eq!(
            read.map(|(c, step)| set(c, &format!("{step}, c.r = 2"))),
            read.map(|(c, step)| set(c, step)),
        );
        assert_eq!(
            ["<<: [*a, *b]", "<<: *b, <<: *a"].map(|c| set(c, "b.p = 5, c.p = 1")),
            ["<<: [*a, *b]", "<<: *b, <<: *a"].map(|c| file(c).replace("&r 2", "&r 2, p: 5")),
        );
    }

    /// Mappings can merge one record in more ways than a step could follow.
    #[test]
    fn a_set_ends_over_a_record_merged_in_many_ways() {
        let file = |a: &str| {
            let merges: String = (1..64)
                .map(|at| format!("a{at}: &a{at} {{<<: *a{0}, <<: *a{0}}}\n", at - 1))
                .collect();
            format!("a0: &a0 {{{a}}}\n{merges}b: &b {{r: 2}}\nc: {{<<: *b, <<: *a63}}\n")
        };
        assert_eq!(
            set_over(&file("p: 1"), "set {a0.q = 5, c.r = 2}"),
            file("p: 1, q: 5")
        );
    }

    /// A record can hold a key twice, and a loader reads the last. A mapping that
    /// merges both takes the key where either gets another value.
    #[test]
    fn a_key_overrides_both_of_two_merged_ones() {
        let text = "x: &x {a: 1, a: 2}\nm: {<<: *x, b: 0}\n";
        assert_eq!(
            set_over(text, "at m\nfilter @key == \"a\"\nset many:true {this = 1}"),
            "x: &x {a: 1, a: 2}\nm: {<<: *x, b: 0, a: 1}\n",
        );
    }

    /// A key of a mapping's own overrides the whole of a merged value, so no write
    /// goes inside one. Nor does it override a key with an anchor, a tag or an
    /// alias, or one that is a list, since its text alone does not tell the key. A
    /// mapping that is an alias takes no key at all.
    #[test]
    fn a_merged_value_that_no_key_overrides_is_refused() {
        let file = |key: &str| {
            format!("k: &k q\ny: &y {{{key}: 1, r: {{d: 1}}}}\nm: &m {{<<: *y}}\nn: {{l: *m}}\n")
        };
        let whole = "at m\nfilter this == 1\nset {this = 6}";
        let cases = [
            ("a", "set {m.r.d = 6}"),
            ("a", "set {m.r.e = 6}"),
            ("a", "set {n.l.a = 6}"),
            ("&j a", whole),
            ("!t a", whole),
            ("*k ", whole),
            ("[a]", whole),
        ];

        assert_eq!(
            cases.map(|(key, query)| try_set(&file(key), query)
                .map_err(|refusal| (refusal.code, refusal.message))),
            cases.map(|_| Err((
                Code::Alias,
                "this value comes through `*y`, so edit the anchor".to_string()
            ))),
        );
    }

    /// A `set` that takes an anchor out of the file is refused where an alias it
    /// leaves in place reads that anchor, which one of another document does not. A
    /// value that changes keeps an anchor of its own, also where the anchor is all
    /// the text it has.
    #[test]
    fn a_set_leaves_each_alias_its_anchor() {
        let refused = [
            "b: 0\nc: [&y 1, 2]\nd: *y\n",
            "b: &y 0\nc: [&y 1]\nd: *y\n",
            "b: 0\nc: {m: &y {k: 1}}\nd: {<<: *y}\n",
            "b: 0\nc:\n  &y k: 1\nd: *y\n",
        ];
        assert_eq!(
            refused.map(|text| try_set(text, "set {c = 5, b = 6}")
                .map_err(|refusal| (refusal.code, refusal.message))),
            refused.map(|_| Err((
                Code::Alias,
                "`*y` reads an anchor in a value that this `set` replaces".to_string()
            ))),
        );

        let written = [
            ("y: &y 0\nc: [&z 1]\nd: *y\n", "y: &y 0\nc: 5\nd: *y\n"),
            ("y: &y 0\nd: *y\nc: [&y 1]\n", "y: &y 0\nd: *y\nc: 5\n"),
            ("c: [&y 1]\nx: &y 0\nd: *y\n", "c: 5\nx: &y 0\nd: *y\n"),
            ("c: [&y 1, *y]\nd: 1\n", "c: 5\nd: 1\n"),
            ("c: &y 1\nd: *y\n", "c: &y 5\nd: *y\n"),
            ("c: &y # n\nd: *y\n", "c: &y 5 # n\nd: *y\n"),
            ("c:\n  &y !t\nd: *y\n", "c: &y 5\nd: *y\n"),
            ("{c: !t &y, d: *y}\n", "{c: &y 5, d: *y}\n"),
        ];
        assert_eq!(
            written.map(|(text, _)| set_over(text, "set {c = 5}")),
            written.map(|(_, edited)| edited.to_string()),
        );
        assert_eq!(
            [
                set_over("c: [&y 1]\nd: [*y]\n", "set {c = 5, d = 6}"),
                set_over(
                    "c: [&y 1]\n---\nd: *y\n",
                    "filter @index == 0 | set {c = 5}",
                ),
            ],
            ["c: 5\nd: 6\n", "c: 5\n---\nd: *y\n"],
        );
    }

    /// A value that the file holds already writes nothing, whatever a copy of it
    /// would be spelled. An alias inside it reads an anchor that the same `set`
    /// can change, so with one there only the value itself writes nothing, or a
    /// list of its own elements.
    #[test]
    fn a_set_of_the_value_there_writes_nothing() {
        let block = "a:\n  - b: 1\nc: # note\n    - b: &y 1\n";
        let aliased = "x: &x 1\nb: [*x, 2]\n";
        let merged = "x: &x {l: [1,2]}\nm: {<<: *x}\n";

        assert_eq!(
            [
                set_over(block, "set {a = a, c = a}"),
                set_over(merged, "set {m.l = m.l ++ []}"),
                set_over(aliased, "set {b = b}"),
                set_over(aliased, "set {x = 5, b = b ++ []}"),
                set_over(aliased, "set {x = 5, b = [1, 2]}"),
            ],
            [
                block,
                merged,
                aliased,
                "x: &x 5\nb: [*x, 2]\n",
                "x: &x 5\nb: [1, 2]\n",
            ],
        );
    }

    /// A sequence reads its count, and a number, a bool, and a null read the
    /// core schema's words, `int` for an integer past 64 bits too. The core
    /// schema has no timestamp, so a date reads `string`.
    #[test]
    fn yaml_rows_read_sequence_and_core_schema_words() {
        let text = concat!(
            "a: [1, 2]\nb: 1.5\nc: true\nd: null\ne: 2026-12-14\n",
            "f: 99999999999999999999\ng: 2.\n",
        );
        let rows: Vec<Row> = Arc::new(DocRelation(doc(text))).scan().collect();
        let collapsed = HashSet::from([".a".to_string()]);
        let read: Vec<(String, String)> =
            shape::tree_rows(&rows, &[], &collapsed, &HashSet::new(), 1)
                .into_iter()
                .map(|row| (row.label, row.kind))
                .collect();
        let row = |label: &str, kind: &str| (label.to_string(), kind.to_string());

        assert_eq!(
            read,
            [
                row("a", "sequence \u{b7} 2"),
                row("b", "float"),
                row("c", "bool"),
                row("d", "null"),
                row("e", "string"),
                row("f", "int"),
                row("g", "float"),
            ],
        );
    }

    /// A document row's place and its stream's count of documents group their
    /// thousands.
    #[test]
    fn a_document_row_groups_its_place_and_count() {
        let text = ["a: 1"; 1000].join("\n---\n");
        let rows: Vec<Row> = Arc::new(DocRelation(doc(&text))).scan().collect();
        let none = HashSet::new();
        let kinds: Vec<String> = shape::tree_rows(&rows, &[], &none, &none, rows.len())
            .into_iter()
            .filter(|row| row.depth == 0)
            .map(|row| row.kind)
            .collect();

        assert_eq!(
            (kinds.len(), kinds.first(), kinds.last()),
            (
                1000,
                Some(&"document 1 of 1,000".to_string()),
                Some(&"document 1,000 of 1,000".to_string()),
            ),
        );
    }
}
