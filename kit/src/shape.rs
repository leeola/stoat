//! Shapes a result's rows into the columns and cell texts a grid shows, and
//! into the rows a tree of them shows.
//!
//! Records carry no columns of their own. A JSON record nests, and two
//! records need not share a key, so the columns come from walking the rows.
//! A nested record flattens into path columns such as `customer.tier`, and a
//! key first seen in a later row appends its column there.

use crate::{
    doc::{Doc, Form, Format, NodeId, NodeRef, ron},
    reference,
    source::{DocRelation, Relation, Row},
    syntax::ast::{self, SegmentKind},
    value::{self, Kind, Scalar, Value},
};
use std::{
    cmp::{Ordering, Reverse},
    collections::{HashMap, HashSet},
    iter, mem,
    sync::Arc,
};

/// The longest path a nested record flattens to. A record deeper than this
/// is one column.
const MAX_DEPTH: usize = 4;

/// The elements a closed list's tree row and a list's [`preview`] show before
/// they count the rest.
const PREVIEW: usize = 3;

/// The fields a record's [`preview`] shows before it ends in an ellipsis.
const PREVIEW_FIELDS: usize = 2;

/// The label of a YAML stream's document in its tree, where the document has
/// no key and its place reads in its path.
const DOCUMENT_LABEL: &str = "\u{2014}";

/// Every kind in the order [`Kind`] declares them, which is the order of
/// [`KindCounts`]'s counts and the order that breaks a tie for the dominant
/// kind.
const KINDS: [Kind; 10] = [
    Kind::Null,
    Kind::Bool,
    Kind::Int,
    Kind::Float,
    Kind::Decimal,
    Kind::String,
    Kind::Date,
    Kind::List,
    Kind::Record,
    Kind::Tagged,
];

/// The words that read as something other than a field at the start of a
/// path, which a column name or a record path therefore puts in backticks
/// there, as it does the built-in functions that [`spells_function`] finds.
const RESERVED: [&str; 5] = ["true", "false", "null", "this", "in"];

/// 2^53, past which a double cannot hold every integer, so a reader that
/// keeps numbers as doubles rounds some of them.
const DOUBLE_EXACT: i64 = 1 << 53;

/// The note [`number_note`] gives an integer past [`DOUBLE_EXACT`].
const LARGE_INTEGER: &str = "above 2^53: shown as typed, never rounded";

/// The note [`type_note`] gives a raw string, whose quotes and backslashes
/// read as typed.
const RAW_STRING: &str = "raw string: quotes inside, no escapes";

/// The [`TreeRow::note`] of a RON map's first key when the key is an enum
/// variant.
const VARIANT_KEY: &str = "key is an enum variant";

/// The [`TreeRow::note`] of a YAML merge key, whose entries follow it.
const MERGED_BELOW: &str = "keys merged in below";

/// One column of a result, a path read from each row's value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    /// The path as Kit text, such as `customer.tier`, which reads back as
    /// the path.
    pub name: String,
    /// The fields the column reads, outermost first. The path is empty for
    /// the `this` column of rows whose values are no records.
    pub path: Vec<Arc<str>>,
    /// The kinds of the column's cells, one cell per row.
    pub kinds: KindCounts,
}

/// How many cells of a column hold each kind, and how many are missing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KindCounts {
    by_kind: [u64; KINDS.len()],
    /// The cells of rows that hold no value at the column's path.
    pub missing: u64,
}

impl KindCounts {
    /// Counts one cell, `None` being a missing one.
    pub fn add(&mut self, value: Option<&Value>) {
        match value {
            Some(value) => self.by_kind[value.kind() as usize] += 1,
            None => self.missing += 1,
        }
    }

    /// The count of cells that hold `kind`.
    pub fn count(&self, kind: Kind) -> u64 {
        self.by_kind[kind as usize]
    }

    /// The kind most cells hold, the earlier [`Kind`] winning a tie.
    ///
    /// Null cells decide only a column where no other kind is present, so a
    /// column of numbers with some nulls stays a number column. `None` when
    /// no cell is present.
    pub fn dominant(&self) -> Option<Kind> {
        KINDS
            .into_iter()
            .filter(|&kind| kind != Kind::Null && self.count(kind) > 0)
            .min_by_key(|&kind| Reverse(self.count(kind)))
            .or_else(|| (self.count(Kind::Null) > 0).then_some(Kind::Null))
    }

    /// Whether the present cells that are not null hold more than one kind.
    pub fn mixed(&self) -> bool {
        KINDS
            .into_iter()
            .filter(|&kind| kind != Kind::Null && self.count(kind) > 0)
            .count()
            > 1
    }

    /// Whether the dominant kind is a number.
    pub fn numeric(&self) -> bool {
        self.dominant().is_some_and(Kind::is_number)
    }
}

/// One row of a result drawn as a tree, a result row or a value somewhere
/// inside one.
///
/// The rows at depth 0 are the result rows, or the values of a lone record,
/// as [`TreeRoot`] tells. The fields of a record and the elements of a list
/// sit one deeper than it, after it while it is open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeRow {
    pub depth: u16,
    /// The result row's place in the result as `[n]`, U+2014 for a document
    /// of a YAML stream, a field's key, or an element's place in its list as
    /// `[i]`.
    pub label: String,
    /// The chip after the label, which tells what the format writes the value
    /// as where its kind does not, or `None` for a row with no chip.
    ///
    /// A RON struct, enum variant, or tuple carries one, as do a document of
    /// a YAML stream, a YAML node under an anchor, a YAML alias, and a merge
    /// key over one. An entry a merge key copied in carries none, nor does an
    /// entry that overrides one.
    pub tag: Option<RowTag>,
    /// The value's type as the tree shows it, in its format's own words.
    ///
    /// A RON value reads the Rust type its text spells. A struct reads its
    /// name, `Some(..)` and `None` read `Option`, a map `map · N`, a list
    /// `list · N`, a tuple its element types such as `(u8, u8)`, `()` itself,
    /// and a string `string`. A number or a bool reads the type [`type_note`]
    /// gives a tuple element, such as `u8` or `f32`. Any other variant and a
    /// struct with no name read nothing, since no RON text declares the types
    /// that hold them.
    ///
    /// A YAML value reads `mapping · N`, `sequence · N`, `string`, `int`,
    /// `float`, `bool`, `null`, or `timestamp`, and a merge key `merge`. A
    /// document of a YAML stream reads its place, as `document 1 of 2`.
    ///
    /// Any other value reads JSON's words. A record reads `object` and its
    /// count of keys, a list `array` and its count of elements, each of the
    /// three number kinds `number`, and a tagged value its tag.
    pub kind: String,
    /// The value as the tree shows it, empty for an open row.
    ///
    /// A scalar reads its cell text, a string in double quotes. A closed list
    /// reads its first three elements, then a count of the rest, in brackets
    /// or in a tuple's parentheses. Among the elements, a struct reads an
    /// ellipsis in parentheses, a record one in braces, and a list one in
    /// brackets.
    ///
    /// A closed struct reads an ellipsis in parentheses and a closed record
    /// one in braces. Any other tagged value reads its tag, then its payload
    /// in parentheses, such as `Drop(14, 32)` or `Some("#7fb0ff")`. A list
    /// payload reads every element as a closed list reads its elements, and a
    /// record payload reads an ellipsis.
    ///
    /// A RON `None` reads `None`, and a YAML merge key reads the alias it
    /// merges, such as `*defaults`. One that merges a list reads the aliases in
    /// it, such as `[*base, *ci]`, and an ellipsis for a record in it.
    pub value: String,
    /// The inks of the parts of [`Self::value`] in order, or none for a value
    /// that reads in the one style of its kind.
    ///
    /// The spans cover the value from its first byte. Each ends where the next
    /// starts, and the last ends at the value's end.
    ///
    /// A RON variant, tuple, or `None`, a closed RON struct, and a YAML merge
    /// key carry spans, since their formats spell those parts apart. Every
    /// other value carries none.
    pub spans: Vec<ValueSpan>,
    /// The comments that end the node's line in the source, such as
    /// `# all crates` or `// quiet`, or `None` for a node with none.
    ///
    /// Only a row that never opens carries one, since a container's last
    /// line would lend its comment to every row that ends there. A value no
    /// document read carries none, and neither does one a YAML alias or
    /// merge key copied in, whose text stands elsewhere.
    ///
    /// A comment over several lines reads on one, each run of line breaks
    /// with the blank space around it read as one space.
    pub comment: Option<String>,
    /// What the value's format says of the node, such as `unit variant` or
    /// `from *defaults`, or `None` for a node its format says nothing of.
    ///
    /// A RON map's first key reads `key is an enum variant` when it is one,
    /// such as `Tucked` or `Drop(1, 2)`. The keys after it read none, since a
    /// map's keys share one type. A RON variant that is no struct and no
    /// `Some(..)` reads its [`type_note`], as does a raw string.
    ///
    /// A YAML merge key reads `keys merged in below`. An alias's copy and an
    /// entry a merge key copied in read `from *` and the anchor, and an
    /// entry that overrides a merged one reads `overrides *` and the anchor.
    /// Where the merge key holds the record in its own text, `<<` stands in
    /// place of the anchor.
    ///
    /// The notes of one node join with ` · `. Unlike a schema note, a note
    /// tells nothing of the other records.
    pub note: Option<String>,
    /// The node's place in the result, such as `[0].customer.tier`, or
    /// `.customer.tier` in a lone record, which identifies the node from one
    /// run to the next.
    pub path: String,
    /// Whether the node opens.
    ///
    /// A record with a field and a list with an element open, and so does a
    /// tagged value over one. A tuple whose elements are all scalars or unit
    /// variants never opens, since its row reads it on one line.
    pub expandable: bool,
    /// Whether the node is open, with the rows inside it after it.
    pub expanded: bool,
    /// The index of the result row the node is in.
    pub record: usize,
    /// The index of the Path Column that reads the node, when one does.
    pub column: Option<usize>,
    /// The kind of the node's value, which picks the style its value draws
    /// in.
    pub value_kind: Kind,
    /// Whether the reader of the node's text had to guess at the node or at
    /// something it holds, as [`NodeRef::recovered`] answers.
    ///
    /// A value no document read, as one a query computed, never is.
    pub recovered: bool,
}

/// What a tree row's chip tells of its value, where the value's format
/// writes one kind of value in ways the kind alone does not tell apart.
///
/// A RON struct and a RON map both hold a record, and a tuple and a list
/// both hold a list. A YAML anchor or alias holds whatever it marks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowTag {
    /// A RON struct, with a name or without one.
    Struct,
    /// A RON enum variant that is no struct, `Some(..)` and `None` among
    /// them.
    Enum,
    /// A RON tuple.
    Tuple,
    /// A document of a YAML stream.
    Doc,
    /// A YAML node under an anchor, such as `&defaults`.
    Anchor,
    /// A YAML alias, such as `*defaults`, or a merge key that copies one in.
    Alias,
}

impl RowTag {
    /// The word the chip reads, which is the same for every row of the tag.
    pub fn label(self) -> &'static str {
        match self {
            RowTag::Struct => "struct",
            RowTag::Enum => "enum",
            RowTag::Tuple => "tuple",
            RowTag::Doc => "doc",
            RowTag::Anchor => "&anchor",
            RowTag::Alias => "*alias",
        }
    }
}

/// What a part of a tree row's value spells, which picks the color it draws
/// in.
///
/// A RON variant spells its name apart from its payload, and a tuple its
/// brackets apart from its elements, so each part reads in a color of its
/// own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ink {
    /// The name of a variant, such as `Drop` or `Some`, and the word `None`.
    Name,
    /// A bracket, a parenthesis, the `, ` between elements, the count of the
    /// elements a long tuple leaves out, the ellipsis that stands for a value
    /// held inside, or what a merge key merges.
    Punct,
    /// A number.
    Number,
    /// A string in its double quotes.
    String,
    /// Any other value, such as a bool.
    Plain,
}

/// One part of a tree row's value, from where the part before it ends to
/// `end`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValueSpan {
    /// The byte of [`TreeRow::value`] the part ends before.
    pub end: usize,
    pub ink: Ink,
}

/// The shape of what a tree's root holds, which decides the tree's root row
/// and its rows at depth 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeRoot {
    /// A result of records. The root row reads `$` as an array of them, and
    /// each record is a row at depth 0 labeled `[n]`.
    List,
    /// The one record that holds its document's whole value, as a RON file
    /// or a JSON file whose root is an object does. The root row is the
    /// record, and its values are the rows at depth 0.
    Record,
    /// The documents of a YAML stream. The tree has no root row, and each
    /// document is a row at depth 0 labeled U+2014, read by no Path Column so
    /// documents of unlike keys raise no schema note.
    Stream,
}

/// How many keys a result's records hold, and how many of those keys are
/// uneven across the records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Profile {
    /// The Path Columns, one per key path any record holds.
    pub keys: usize,
    /// The columns that some rows lack, or whose values that are not null are
    /// of more than one type.
    pub warnings: usize,
}

/// What a run of a value's [`preview`] shows, which picks the color it draws
/// in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewRole {
    /// Braces, brackets, separators, a count of the elements left out, and the
    /// ellipsis that ends a cut preview.
    Mark,
    /// A record's field name.
    Key,
    /// A string in its double quotes.
    Str,
    /// An int, a float, or a decimal.
    Number,
    /// A date, a time of day, or a timestamp.
    Date,
    Bool,
    Null,
    /// Text as a document stores it, such as a JSON cell's object, or a tagged
    /// value's display text.
    Stored,
}

/// A stretch of a value's [`preview`] that draws in one color.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewRun {
    pub text: String,
    pub role: PreviewRole,
}

/// A schema note on one node of a document, which a text view draws at the
/// end of the line that holds the node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocNote {
    /// The node the note is about, which [`Doc::get`] answers.
    pub node: NodeId,
    /// The words, such as `only in 2 of 3` or `mixed types`.
    pub text: String,
}

/// The columns found so far, in the order their paths were first seen.
#[derive(Default)]
struct Found {
    seen: HashSet<Vec<Arc<str>>>,
    columns: Vec<Column>,
    /// The paths whose values are one column each, whatever they hold.
    whole: HashSet<Vec<Arc<str>>>,
}

impl Found {
    /// Adds the column of each field of `record` under `prefix`, the fields
    /// of a nested record, tagged or not, in its place unless its path is one
    /// of [`Self::whole`].
    fn record(&mut self, record: &Value, prefix: &mut Vec<Arc<str>>) {
        for (key, value) in fields(record) {
            prefix.push(key);
            if held(&value).kind() == Kind::Record
                && prefix.len() < MAX_DEPTH
                && !self.whole.contains(prefix.as_slice())
            {
                self.record(&value, prefix);
            } else {
                self.add(prefix);
            }
            prefix.pop();
        }
    }

    fn add(&mut self, path: &[Arc<str>]) {
        if self.seen.contains(path) {
            return;
        }
        self.seen.insert(path.to_vec());
        self.columns.push(Column {
            name: name(path),
            path: path.to_vec(),
            kinds: KindCounts::default(),
        });
    }
}

/// A walk of a result's rows into [`TreeRow`]s, depth first.
struct Walk<'a> {
    columns: HashMap<&'a [Arc<str>], usize>,
    collapsed: &'a HashSet<String>,
    expanded: &'a HashSet<String>,
    /// The keys from the result row to the node walked, or `None` inside a
    /// list, where no Path Column reads.
    keys: Option<Vec<Arc<str>>>,
    rows: Vec<TreeRow>,
}

impl Walk<'_> {
    /// Adds the row of `value` at `path`, then the rows inside it when it is
    /// open.
    fn node(&mut self, value: &Value, label: String, path: String, depth: u16, record: usize) {
        let kind = value.kind();
        let expandable = opens(value);
        let expanded = expandable
            && match depth {
                0 => !self.collapsed.contains(&path),
                _ => self.expanded.contains(&path),
            };
        let column = self
            .keys
            .as_deref()
            .and_then(|keys| self.columns.get(keys).copied());
        let (text, spans) = match expanded {
            true => (String::new(), Vec::new()),
            false => row_value(value),
        };
        let comment = match expandable {
            true => None,
            false => line_comment(value),
        };
        self.rows.push(TreeRow {
            depth,
            label,
            tag: row_tag(value),
            kind: kind_text(value),
            value: text,
            spans,
            comment,
            note: format_note(value),
            path: path.clone(),
            expandable,
            expanded,
            record,
            column,
            value_kind: kind,
            recovered: value.origin().is_some_and(NodeRef::recovered),
        });
        if !expanded {
            return;
        }
        self.inside(value, &path, depth.saturating_add(1), record);
    }

    /// Adds the rows of the values `value` holds at `depth`, each at its path
    /// under `path`, and the rows inside each that is open.
    fn inside(&mut self, value: &Value, path: &str, depth: u16, record: usize) {
        if held(value).kind() == Kind::List {
            let keys = self.keys.take();
            for (index, element) in value.children().iter().enumerate() {
                let label = format!("[{index}]");
                let path = format!("{path}{label}");
                self.node(element, label, path, depth, record);
            }
            self.keys = keys;
            return;
        }
        for (key, field) in value.entries() {
            let mut field_path = path.to_string();
            push_key(&mut field_path, &key);
            if let Some(keys) = &mut self.keys {
                keys.push(Arc::clone(&key));
            }
            self.node(&field, key.to_string(), field_path, depth, record);
            if let Some(keys) = &mut self.keys {
                keys.pop();
            }
        }
    }
}

/// The runs of a [`preview`] as it is built, which take chars only while the
/// preview has room for them, so a long string or stored text is not copied
/// whole.
struct Runs {
    runs: Vec<PreviewRun>,
    /// The width the runs may still take, as [`Self::width_of`] measures it.
    room: usize,
    /// Whether a char met too little room, after which the runs take no more,
    /// so they stay a prefix of the preview.
    ///
    /// A wide char can miss the last of the room and leave some over, so the
    /// room alone does not tell a cut preview from a whole one.
    cut: bool,
    /// The width of one char, given as the text of that char alone.
    width_of: fn(&str) -> usize,
}

impl Runs {
    fn with_room(room: usize, width_of: fn(&str) -> usize) -> Runs {
        Runs {
            runs: Vec::new(),
            room,
            cut: false,
            width_of,
        }
    }

    /// Adds `value` as a whole preview, where a record or a list shows what it
    /// holds.
    fn value(&mut self, value: &Value) {
        if let Some(node) = value.origin()
            && matches!(value.kind(), Kind::Record | Kind::List)
            && !node.aliased()
        {
            return self.push(PreviewRole::Stored, node.text());
        }
        match value.kind() {
            Kind::Record => self.record(value),
            Kind::List => self.list(value),
            _ => self.part(value),
        }
    }

    /// Adds a record's first [`PREVIEW_FIELDS`] fields, each after its name.
    fn record(&mut self, record: &Value) {
        let fields = fields(record);
        self.push(PreviewRole::Mark, "{");
        for (index, (name, field)) in fields.iter().take(PREVIEW_FIELDS).enumerate() {
            if index > 0 {
                self.push(PreviewRole::Mark, ", ");
            }
            self.push(PreviewRole::Key, name);
            self.push(PreviewRole::Mark, ": ");
            self.part(field);
        }

        let close = match fields.len() > PREVIEW_FIELDS {
            true => ", \u{2026}}",
            false => "}",
        };
        self.push(PreviewRole::Mark, close);
    }

    /// Adds a list's first [`PREVIEW`] elements, then a count of the rest.
    ///
    /// The elements are read by index, so a long list is not copied to show a
    /// few.
    fn list(&mut self, list: &Value) {
        let len = list.len().unwrap_or_default();
        self.push(PreviewRole::Mark, "[");
        for index in 0..len.min(PREVIEW) {
            let Some(element) = i64::try_from(index).ok().and_then(|at| list.index(at)) else {
                break;
            };
            if index > 0 {
                self.push(PreviewRole::Mark, ", ");
            }
            self.part(&element);
        }

        if len > PREVIEW {
            self.push(PreviewRole::Mark, &format!(", +{}", len - PREVIEW));
        }
        self.push(PreviewRole::Mark, "]");
    }

    /// Adds `value` as one part of a record or a list, where a record or a
    /// list reads as an ellipsis in braces or brackets.
    fn part(&mut self, value: &Value) {
        let role = match value.scalar() {
            Some(Scalar::Str(text)) => {
                for piece in ["\"", text, "\""] {
                    self.push(PreviewRole::Str, piece);
                }
                return;
            },
            Some(Scalar::Null) => PreviewRole::Null,
            Some(Scalar::Bool(_)) => PreviewRole::Bool,
            Some(Scalar::Int(_) | Scalar::Float(_) | Scalar::Decimal(_)) => PreviewRole::Number,
            Some(Scalar::Temporal(_)) => PreviewRole::Date,
            None => match value.kind() {
                Kind::Record => return self.push(PreviewRole::Mark, "{\u{2026}}"),
                Kind::List => return self.push(PreviewRole::Mark, "[\u{2026}]"),
                _ => PreviewRole::Stored,
            },
        };
        self.push(role, &value.to_string());
    }

    /// Adds as much of `text` in `role` as the room takes.
    fn push(&mut self, role: PreviewRole, text: &str) {
        if self.cut {
            return;
        }

        let mut end = text.len();
        for (at, ch) in text.char_indices() {
            let width = (self.width_of)(&text[at..at + ch.len_utf8()]);
            if width > self.room {
                (end, self.cut) = (at, true);
                break;
            }
            self.room -= width;
        }
        append(&mut self.runs, role, &text[..end]);
    }
}

/// The columns of `rows`, in the order their paths first appear, with the
/// kinds of every row's cell counted.
///
/// A record's fields are columns in their order, and a nested record's
/// fields are columns under its path, such as `customer.tier`, down to four
/// levels. A tagged value over a record, such as the RON struct
/// `Panel(radius: 2)`, spreads as that record does, at the top and nested. A
/// list, a tuple, a variant with no record under it, a scalar, and a record
/// nested deeper are each one column. A row whose value is no record, tagged
/// or not, has the one column `this`.
///
/// The `<<` of a YAML merge key has no column. The entries it merged in have
/// theirs, as the record's own entries do.
///
/// See also:
/// - [`columns_under`] to keep the values at chosen paths one column each.
pub fn columns(rows: &[Row]) -> Vec<Column> {
    columns_under(rows, &[])
}

/// The columns of `rows` as [`columns`] finds them, where the value at each
/// path of `whole` is one column whatever it holds.
///
/// A record above such a path still spreads into its fields. The values a SQL
/// engine's statement returned stand at such paths, so a STRUCT or a JSON
/// object the engine sent stays one column, while the sides of a join, records
/// that hold those values, still spread.
///
/// See also:
/// - [`extend_columns`] for rows that arrive in batches.
pub fn columns_under(rows: &[Row], whole: &[Vec<Arc<str>>]) -> Vec<Column> {
    let mut columns = Vec::new();
    extend_columns(&mut columns, rows, 0, whole);
    columns
}

/// Extends `columns`, found in the first `counted` of `rows` with the same
/// `whole`, to the columns that [`columns_under`] finds in all of them.
///
/// A result whose rows arrive in batches has its columns after each batch for
/// the cost of reading that batch. A row before `counted` is read again only
/// for a column that a later row is the first to show.
///
/// It panics when `rows` holds fewer than `counted` rows.
pub fn extend_columns(
    columns: &mut Vec<Column>,
    rows: &[Row],
    counted: usize,
    whole: &[Vec<Arc<str>>],
) {
    let known = columns.len();
    let added = &rows[counted..];
    let mut found = Found {
        seen: columns.iter().map(|column| column.path.clone()).collect(),
        columns: mem::take(columns),
        whole: whole.iter().cloned().collect(),
    };
    for row in added {
        if held(&row.value).kind() == Kind::Record {
            found.record(&row.value, &mut Vec::new());
        } else {
            found.add(&[]);
        }
    }

    *columns = found.columns;
    for (at, column) in columns.iter_mut().enumerate() {
        let uncounted = if at < known { added } else { rows };
        for row in uncounted {
            column.kinds.add(cell(row, column).as_ref());
        }
    }
}

/// The columns of a result that holds no rows, whose rows would each be a
/// record with a value at each of `paths`, in the paths' order and with no
/// cell counted.
///
/// Each column stands where [`columns`] puts it for such a row and takes the
/// name it gives. So a path that repeats an earlier one adds no column, and one
/// of more names than a record spreads over gives the column of the record it
/// passes through there.
pub fn header_columns(paths: &[Vec<Arc<str>>]) -> Vec<Column> {
    let mut found = Found::default();
    for path in paths {
        found.add(&path[..path.len().min(MAX_DEPTH)]);
    }
    found.columns
}

/// The value of `column` in `row`, or `None` where the row's value has no
/// such path.
pub fn cell(row: &Row, column: &Column) -> Option<Value> {
    let mut value = row.value.clone();
    for segment in &column.path {
        value = value.field(segment)?;
    }
    Some(value)
}

/// The text a cell shows for `value`, a string in double quotes when `quote`
/// holds.
///
/// A scalar and a tagged value show their display text, a list its length,
/// such as `[2]`, and a record an ellipsis in braces.
///
/// A control char shows as its [`picture`], so a line break or an escape that
/// a value holds takes a visible cell of its own, as a line feed reads U+240A.
pub fn cell_text(value: &Value, quote: bool) -> String {
    let text = match value.kind() {
        Kind::List => format!("[{}]", value.len().unwrap_or_default()),
        Kind::Record => "{\u{2026}}".to_string(),
        Kind::String if quote => format!("\"{value}\""),
        _ => value.to_string(),
    };
    match text.contains(char::is_control) {
        true => text.chars().map(picture).collect(),
        false => text,
    }
}

/// The char a cell shows for `c`, a control char's picture and any other char
/// as it is.
///
/// A control char in a cell reaches the terminal as a control, so a line feed
/// moves the cursor and an escape starts a sequence mid-frame. Its picture
/// takes one cell instead. A C0 control and DEL take theirs from the Control
/// Pictures block. A C1 control has none, so it takes U+FFFD.
pub fn picture(c: char) -> char {
    match c {
        '\0'..='\u{1f}' => char::from_u32(0x2400 + u32::from(c)).unwrap_or('\u{fffd}'),
        '\u{7f}' => '\u{2421}',
        '\u{80}'..='\u{9f}' => '\u{fffd}',
        c => c,
    }
}

/// Whether `value` is a string in `column` where most cells hold another
/// kind, which a grid cell shows in quotes so its stray type reads at a
/// glance.
pub fn stray_string(value: &Value, column: &Column) -> bool {
    value.kind() == Kind::String && column.kinds.dominant() != Some(Kind::String)
}

/// The one-line reading of `value` that fits `width`, as runs that each draw in
/// the color of their role.
///
/// `width_of` gives the width of one char, from the text of that char alone.
/// A cell grid passes the cells a char takes, and a pixel grid, which places
/// one char an advance, a char count.
///
/// A record shows its first two fields, then an ellipsis before its closing
/// brace when more follow. A list shows its first three elements, then a count
/// of the rest such as `+2`. Inside either, a record reads as an ellipsis in
/// braces and a list as one in brackets. A record or a list read from a
/// document is the document's own text for it, so a JSON cell reads as stored,
/// unless a YAML alias copied it in, since the text there is the alias.
///
/// A preview wider than `width` keeps the chars that fit `width - 1` and ends
/// in an ellipsis, and a `width` of 0 gives no run. Touching runs of one role
/// are one run.
pub fn preview(value: &Value, width: usize, width_of: fn(&str) -> usize) -> Vec<PreviewRun> {
    if width == 0 {
        return Vec::new();
    }
    let mut full = Runs::with_room(width, width_of);
    full.value(value);
    if !full.cut {
        return full.runs;
    }

    let mut cut = Runs::with_room(width - 1, width_of);
    for run in &full.runs {
        cut.push(run.role, &run.text);
    }
    append(&mut cut.runs, PreviewRole::Mark, "\u{2026}");
    cut.runs
}

/// The rows of a tree over the first `limit` of `rows`, each row at depth 0
/// followed by the rows inside it while it is open, depth first.
///
/// The rows at depth 0 follow the shape [`tree_root`] gives `rows`. They are
/// the result rows of a [`TreeRoot::List`] or a [`TreeRoot::Stream`], and the
/// values of the one record of a [`TreeRoot::Record`], at paths such as `.a`.
///
/// A row at depth 0 is open unless `collapsed` holds its path, and a row
/// under one is open only while `expanded` holds its path. Neither is ever
/// open unless it opens, as [`TreeRow::expandable`] describes, and a closed
/// one has no rows under it. `columns` are the Path Columns of `rows`, which
/// give each row its [`TreeRow::column`].
///
/// See also:
/// - [`root_row`] for the row a tree draws above these.
pub fn tree_rows(
    rows: &[Row],
    columns: &[Column],
    collapsed: &HashSet<String>,
    expanded: &HashSet<String>,
    limit: usize,
) -> Vec<TreeRow> {
    let mut walk = Walk {
        columns: columns
            .iter()
            .enumerate()
            .map(|(index, column)| (column.path.as_slice(), index))
            .collect(),
        collapsed,
        expanded,
        keys: Some(Vec::new()),
        rows: Vec::new(),
    };
    match tree_root(rows) {
        TreeRoot::List => {
            for (record, row) in rows.iter().take(limit).enumerate() {
                let label = format!("[{record}]");
                walk.node(&row.value, label.clone(), label, 0, record);
            }
        },
        TreeRoot::Stream => {
            walk.keys = None;
            for (record, row) in rows.iter().take(limit).enumerate() {
                let path = format!("[{record}]");
                let at = walk.rows.len();
                walk.node(&row.value, DOCUMENT_LABEL.to_string(), path, 0, record);
                if let (Some(document), Some(origin)) = (walk.rows.get_mut(at), &row.origin) {
                    document.tag = Some(RowTag::Doc);
                    document.kind = document_kind(origin);
                }
            }
        },
        TreeRoot::Record => {
            if let Some(row) = rows.first().filter(|_| limit > 0) {
                walk.inside(&row.value, "", 0, 0);
            }
        },
    }
    walk.rows
}

/// The shape of what the root of a tree over `rows` holds.
///
/// A result whose first row is a document of a YAML stream is a
/// [`TreeRoot::Stream`]. A result of one row, read from a document whose one
/// record is the document's whole value, is a [`TreeRoot::Record`] when that
/// record opens. Any other result is a [`TreeRoot::List`], one record a query
/// kept out of many among them, since it keeps its `[n]` row.
pub fn tree_root(rows: &[Row]) -> TreeRoot {
    let Some(origin) = rows.first().and_then(|row| row.origin.as_ref()) else {
        return TreeRoot::List;
    };
    match origin.parent() {
        Some(parent) if parent.form() == Form::Documents => TreeRoot::Stream,
        None if rows.len() == 1 && origin.doc().record_count() == 1 && opens(&rows[0].value) => {
            TreeRoot::Record
        },
        _ => TreeRoot::List,
    }
}

/// The row a tree over `rows` draws above its rows at depth 0, or `None` for
/// a [`TreeRoot::Stream`], which draws none.
///
/// The row reads `$`, the path of the whole result, and is always open. Over
/// a [`TreeRoot::List`] it is typed as an array of the rows, with the
/// thousands of their count grouped, with no chip. Over a [`TreeRoot::Record`]
/// it is the record's row, typed and tagged as a row of the record would be,
/// and never recovered, since a document's root never is.
pub fn root_row(rows: &[Row]) -> Option<TreeRow> {
    let (tag, kind, value_kind) = match tree_root(rows) {
        TreeRoot::Stream => return None,
        TreeRoot::List => {
            let count = u64::try_from(rows.len()).unwrap_or(u64::MAX);
            (
                None,
                format!("array \u{b7} {}", thousands(count)),
                Kind::List,
            )
        },
        TreeRoot::Record => {
            let value = &rows[0].value;
            (row_tag(value), kind_text(value), value.kind())
        },
    };
    Some(TreeRow {
        depth: 0,
        label: "$".to_string(),
        tag,
        kind,
        value: String::new(),
        spans: Vec::new(),
        comment: None,
        note: None,
        path: String::new(),
        expandable: true,
        expanded: true,
        record: 0,
        column: None,
        value_kind,
        recovered: false,
    })
}

/// The `place`th of the values a tree opens `value` on, from 0, as
/// [`tree_rows`] walks them.
///
/// The values of a list are its elements, and those of any other value are
/// its fields, as for a tagged value over either. Answers `None` past the
/// last.
pub fn tree_child(value: &Value, place: usize) -> Option<Value> {
    if held(value).kind() == Kind::List {
        return value.children().into_iter().nth(place);
    }
    value
        .entries()
        .into_iter()
        .nth(place)
        .map(|(_, field)| field)
}

/// The keys of a result of `rows` rows, which `columns` reads, and how many
/// of them are uneven.
///
/// A column is uneven when some rows lack its key but not all do, or when its
/// values that are not null are of more than one type, as [`schema_note`]
/// tells types apart.
pub fn profile(columns: &[Column], rows: usize) -> Profile {
    let rows = u64::try_from(rows).unwrap_or(u64::MAX);
    let warnings = columns
        .iter()
        .filter(|column| {
            let kinds = &column.kinds;
            (kinds.missing > 0 && kinds.missing < rows) || of_many_types(kinds)
        })
        .count();
    Profile {
        keys: columns.len(),
        warnings,
    }
}

/// What a tree row of `value` under `column` says of the column's shape, in a
/// result of `rows` rows, or `None` when the value stands as most rows hold
/// it.
///
/// A key that some rows lack reads `only in 2 of 3`. Any other value that is
/// not null and is of another type than the column's usual one reads `type:
/// string here, number in 2 others`. Types read as [`TreeRow::kind`] writes
/// them, so the three number kinds are one type, and counts group their
/// thousands with commas.
pub fn schema_note(column: &Column, value: &Value, rows: usize) -> Option<String> {
    let (typed, text) = shape_note(column, value, rows)?;
    Some(if typed { format!("type: {text}") } else { text })
}

/// The count a size note gives for a container, such as `2 items` for a list
/// and `7 keys` for a record, or `None` for a node that is neither.
///
/// An empty container reads `empty array` or `empty object`, and counts
/// group their thousands with commas.
pub fn count_text(node: &NodeRef) -> Option<String> {
    let (one, many, empty) = match node.kind() {
        Kind::List => ("item", "items", "empty array"),
        Kind::Record => ("key", "keys", "empty object"),
        _ => return None,
    };
    match node.len()? {
        0 => Some(empty.to_string()),
        len => Some(counted(len, one, many)),
    }
}

/// The size text a tree draws beside a container's opening bracket, or
/// `None` for a node that is no container.
///
/// The root reads its type, a middle dot, and its count, such as `array` and
/// `3 objects`, and a root list whose elements are all records counts them
/// as objects. A default record that is not the root reads its path, a
/// middle dot, and its count, such as `$[0]` and `6 keys`. Any other
/// container reads its count alone, such as `2 items`. A record also counts
/// the keys at and under it that the reader respelled, as in `7 keys (2
/// recovered)`.
pub fn size_note(node: &NodeRef) -> Option<String> {
    let count = count_text(node)?;
    let mut note = if node.parent().is_none() {
        let count = match node.len() {
            Some(len) if len > 0 && node.kind() == Kind::List && all_records(node) => {
                counted(len, "object", "objects")
            },
            _ => count,
        };
        format!("{} \u{b7} {count}", type_name(node.kind()))
    } else if node.is_record() {
        format!("{} \u{b7} {count}", node.path())
    } else {
        count
    };

    if node.kind() == Kind::Record {
        let repaired = node.repaired_keys();
        if repaired > 0 {
            note.push_str(&format!(
                " ({} recovered)",
                thousands(u64::try_from(repaired).unwrap_or(u64::MAX))
            ));
        }
    }
    Some(note)
}

/// The note a tree draws beside an integer whose magnitude is above 2^53,
/// such as `18446744073709551615`, or `None` for any other node.
///
/// A reader that keeps numbers as doubles rounds such an integer, while the
/// node's text keeps it as typed. A number spelled with a fraction or an
/// exponent reads as a double anywhere, so only an integer spelling gets the
/// note. `Infinity` and `NaN` are no integers and get none.
pub fn number_note(node: &NodeRef) -> Option<&'static str> {
    let finite = match node.scalar()? {
        Scalar::Int(_) | Scalar::Decimal(_) => true,
        Scalar::Float(value) => value.is_finite(),
        _ => false,
    };
    if !finite || node.text().contains(['.', 'e', 'E']) {
        return None;
    }

    let value = Value::from(node.clone());
    let above = value.compare(&Value::Int(DOUBLE_EXACT)) == Some(Ordering::Greater)
        || value.compare(&Value::Int(-DOUBLE_EXACT)) == Some(Ordering::Less);
    above.then_some(LARGE_INTEGER)
}

/// The note a RON text view draws at the end of a node's line, which names
/// the Rust type the text spells, or `None` for a node with no such note.
///
/// A struct reads its name and its field count, as in `struct Theme · 6 fields`,
/// and a struct with no name reads as `struct · 1 field`. A map reads
/// `map · 2` and a list `list · 3`. `Some(v)` reads `Option::Some`, `None`
/// reads `Option::None`, and a variant reads `unit variant` or
/// `tuple variant`. A raw string reads `raw string: quotes inside, no escapes`.
///
/// A tuple reads its elements' types, as in `tuple (u8, f32)`. An integer
/// takes the first of `u8`, `u16`, `u32`, and `u64` that holds it, or of the
/// signed types for a negative one. A number with a fraction or an exponent
/// takes `f32` when an `f32` prints with the same digits, and else `f64`. A
/// bool, a char, and a string take `bool`, `char`, and `String`, and any other
/// element reads `_`, an integer past 64 bits, a byte string, and a range among
/// them.
///
/// The fields or values of a named struct or variant read no note, since the
/// note on its name covers them. A node of a document read from any other
/// format reads none.
pub fn type_note(node: &NodeRef) -> Option<String> {
    if node.doc().format() != Format::Ron || is_named_payload(node) {
        return None;
    }

    let len = node.len().unwrap_or_default();
    let count = thousands(u64::try_from(len).unwrap_or(u64::MAX));
    match (node.kind(), node.form()) {
        (Kind::Tagged, _) => tagged_note(node),
        (Kind::Record, Form::Map) => Some(format!("map \u{b7} {count}")),
        (Kind::Record, Form::Fields) => {
            Some(format!("struct \u{b7} {}", counted(len, "field", "fields")))
        },
        (Kind::List, Form::Tuple) => Some(format!("tuple ({})", element_types(node))),
        (Kind::List, _) => Some(format!("list \u{b7} {count}")),
        (_, Form::RawString) => Some(RAW_STRING.to_string()),
        (_, Form::OptionNone) => Some("Option::None".to_string()),
        _ => None,
    }
}

/// The schema notes of a document, each on its node, in the order of the
/// nodes in the text.
///
/// A text view draws them at the ends of the lines that hold their nodes. A
/// cell of the document's default records takes the note [`schema_note`]
/// gives it, though with no `type: ` before a note of the cell's type. A
/// list whose elements that are not null are of more than one type reads
/// `mixed types`, and an integer above 2^53 takes its [`number_note`]. A
/// node's cell note comes before its other note.
///
/// Each place of a RON tuple has a type of its own, so no tuple reads
/// `mixed types`.
///
/// The documents of a YAML stream can each hold something else, such as the
/// manifests of a deployment. So no note says how one differs from the others,
/// and [`tree_rows`] gives their rows none.
///
/// A copy that a YAML alias or merge key makes takes a note where it stands. The values
/// in it take none, since the text of the value that it copies has them. An entry that is
/// [`NodeRef::merged_in_place`] takes none either, since its original stands beside it.
///
/// The notes cost a pass over the document's records and one over its nodes.
pub fn doc_notes(doc: &Arc<Doc>) -> Vec<DocNote> {
    let mut notes = Vec::new();
    let root = doc.root();
    let stream = root.form() == Form::Documents;

    let rows: Vec<Row> = match stream {
        true => Vec::new(),
        false => Arc::new(DocRelation(Arc::clone(doc))).scan().collect(),
    };
    let record_columns = columns(&rows);
    for row in &rows {
        for column in &record_columns {
            let Some(value) = cell(row, column) else {
                continue;
            };
            let note = shape_note(column, &value, rows.len());
            if let (Some(node), Some((_, text))) = (value.origin(), note) {
                notes.push((
                    node.span().start,
                    DocNote {
                        node: node.id(),
                        text,
                    },
                ));
            }
        }
    }

    let mut stack = match stream {
        true => Vec::from_iter(root.first_child()),
        false => vec![root],
    };
    while let Some(node) = stack.pop() {
        let text = match node.kind() {
            _ if node.merged_in_place() => None,
            Kind::List if node.form() == Form::Tuple => None,
            Kind::List => holds_many_types(&node).then_some("mixed types"),
            _ => number_note(&node),
        };
        if let Some(text) = text {
            let note = DocNote {
                node: node.id(),
                text: text.to_string(),
            };
            notes.push((node.span().start, note));
        }
        stack.extend(node.next_sibling());
        if !node.aliased() {
            stack.extend(node.first_child());
        }
    }

    notes.sort_by_key(|(start, _)| *start);
    notes.into_iter().map(|(_, note)| note).collect()
}

/// The Kit text of `path`, which names the column at that path and reads back
/// as the path.
///
/// A segment that is no plain name goes in backticks, as does a first
/// segment that would read as a literal, `this`, `in`, or a built-in
/// function. A key holding a backtick or a line break cannot read back, since
/// a backtick name ends at either.
pub fn name(path: &[Arc<str>]) -> String {
    if path.is_empty() {
        return "this".to_string();
    }

    let reserved = is_reserved(&path[0], path.get(1).map(|segment| &**segment));

    let mut name = String::new();
    for (index, segment) in path.iter().enumerate() {
        if index > 0 {
            name.push('.');
        }
        if is_plain(segment) && !(index == 0 && reserved) {
            name.push_str(segment);
        } else {
            name.push('`');
            name.push_str(segment);
            name.push('`');
        }
    }
    name
}

/// `path` as the [`name`] of the column it reads spells it, so a column has one
/// text however a query writes it.
///
/// `alias` is the name that stands for the whole record, as `this` does. Either
/// drops out before a field, and a key stands in backticks only where the name
/// needs them. A path to an element of a list record starts with `this`, since a
/// Kit path cannot start with a `[`.
pub(crate) fn column_path(path: &ast::Path, alias: Option<&str>) -> ast::Path {
    let mut path = path.clone();
    if path.starts_at_alias(alias) {
        path.segments[0].kind = SegmentKind::This;
    }
    if let [first, second, ..] = path.segments.as_slice()
        && first.kind == SegmentKind::This
        && key(second).is_some()
    {
        path.segments.remove(0);
    }

    let key_at = |index: usize| path.segments.get(index).and_then(key);
    let reserved = key_at(0).is_some_and(|first| is_reserved(first, key_at(1)));
    for (index, segment) in path.segments.iter_mut().enumerate() {
        if let SegmentKind::Field(ident) = &mut segment.kind {
            ident.quoted = !is_plain(&ident.name) || (index == 0 && reserved);
        }
    }
    path
}

/// The key of the field that `segment` selects, or `None` when it selects
/// anything else.
fn key(segment: &ast::Segment) -> Option<&str> {
    match &segment.kind {
        SegmentKind::Field(ident) => Some(&ident.name),
        _ => None,
    }
}

/// Whether a path that starts with the key `first`, then `second`, reads as
/// something other than a field there, which puts `first` in backticks.
///
/// A literal, `this`, `in`, and a built-in function read so.
pub(crate) fn is_reserved(first: &str, second: Option<&str>) -> bool {
    RESERVED.contains(&first) || spells_function(first, second)
}

/// Whether Kit reads `segment` as a name without backticks, as it does
/// `[A-Za-z_][A-Za-z0-9_]*`.
pub(crate) fn is_plain(segment: &str) -> bool {
    let mut chars = segment.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Whether a path that starts with the key `first`, then `second`, reads as a
/// call of a built-in function, such as `count` or `text.lower`.
///
/// A name that spells a function always reads as the function, so the path of a
/// field there puts `first` in backticks.
fn spells_function(first: &str, second: Option<&str>) -> bool {
    reference::function(first).is_some()
        || second.is_some_and(|second| reference::function(&format!("{first}.{second}")).is_some())
}

/// The type a tree row reads for `value`, as [`TreeRow::kind`] describes.
pub fn kind_text(value: &Value) -> String {
    match value.origin().map(|node| (node.doc().format(), node)) {
        Some((Format::Ron, node)) => ron_kind(value, node),
        Some((Format::Yaml, node)) => yaml_kind(node),
        _ => json_kind(value),
    }
}

/// The Rust type a tree row reads for `value`, read from `node`, the RON
/// node that holds it.
///
/// A RON text declares no types, so the word comes from the parse alone. A
/// variant other than `Some` and `None` reads nothing, since the enum that
/// declares it stands in no RON text, and a struct with no name reads nothing
/// too.
fn ron_kind(value: &Value, node: &NodeRef) -> String {
    match (node.kind(), node.form()) {
        (Kind::Tagged, _) if node.tag() == Some("Some") => "Option".to_string(),
        (Kind::Tagged, _) if is_struct(value) => node.tag().unwrap_or_default().to_string(),
        (Kind::Null, Form::OptionNone) => "Option".to_string(),
        (Kind::Null, _) => "()".to_string(),
        (Kind::Record, Form::Map) => format!("map \u{b7} {}", grouped_len(node)),
        (Kind::List, Form::Tuple) => format!("({})", element_types(node)),
        (Kind::List, _) => format!("list \u{b7} {}", grouped_len(node)),
        (_, Form::Char) => "char".to_string(),
        (_, Form::Bytes) => "bytes".to_string(),
        (_, Form::Range) => "range".to_string(),
        (Kind::String | Kind::Date, _) => "string".to_string(),
        (Kind::Bool | Kind::Int | Kind::Float | Kind::Decimal, _) => scalar_type(node).to_string(),
        (Kind::Tagged | Kind::Record, _) => String::new(),
    }
}

/// The YAML word a tree row reads for the type of `node`, a YAML node.
///
/// A merge key reads `merge`, whatever its entry holds. YAML has no word for a
/// decimal, so an integer past 64 bits, a decimal with no places, reads `int`
/// and any other decimal `float`. The core schema reads no timestamp or tag, so
/// the words of those kinds stand for a reader of another schema.
fn yaml_kind(node: &NodeRef) -> String {
    match node.kind() {
        _ if node.form() == Form::Merge => "merge".to_string(),
        Kind::Record => format!("mapping \u{b7} {}", grouped_len(node)),
        Kind::List => format!("sequence \u{b7} {}", grouped_len(node)),
        Kind::Tagged => node.tag().unwrap_or_default().to_string(),
        Kind::String => "string".to_string(),
        Kind::Int => "int".to_string(),
        Kind::Decimal if matches!(node.scalar(), Some(Scalar::Decimal(value)) if value.scale() == 0) => {
            "int".to_string()
        },
        Kind::Float | Kind::Decimal => "float".to_string(),
        Kind::Bool => "bool".to_string(),
        Kind::Null => "null".to_string(),
        Kind::Date => "timestamp".to_string(),
    }
}

/// The JSON word a tree row reads for the type of `value`, which a value of
/// any format but RON and YAML reads, and a value no document holds.
fn json_kind(value: &Value) -> String {
    match value.kind() {
        Kind::Record => match value.len().unwrap_or_default() {
            1 => "object \u{b7} 1 key".to_string(),
            keys => format!("object \u{b7} {keys} keys"),
        },
        Kind::List => format!("array \u{b7} {}", value.len().unwrap_or_default()),
        Kind::Tagged => value.tag().unwrap_or_default().to_string(),
        kind => type_name(kind).to_string(),
    }
}

/// The count of the elements or fields of `node`, with its thousands
/// grouped.
fn grouped_len(node: &NodeRef) -> String {
    thousands(u64::try_from(node.len().unwrap_or_default()).unwrap_or(u64::MAX))
}

/// The place of `document` among its YAML stream's documents, as its tree
/// row's type reads it, such as `document 1 of 2`.
fn document_kind(document: &NodeRef) -> String {
    let count = document
        .parent()
        .and_then(|stream| stream.len())
        .unwrap_or_default();
    let place = u64::from(document.position()) + 1;
    format!(
        "document {} of {}",
        thousands(place),
        thousands(u64::try_from(count).unwrap_or(u64::MAX))
    )
}

/// The chip a tree row of `value` carries, as [`TreeRow::tag`] describes.
///
/// A document of a YAML stream holds no mark of its own, so the walk of the
/// stream tags its row instead.
fn row_tag(value: &Value) -> Option<RowTag> {
    let node = value.origin()?;
    let (kind, form) = (node.kind(), node.form());
    match node.doc().format() {
        Format::Ron if is_struct(value) => Some(RowTag::Struct),
        Format::Ron if kind == Kind::Tagged || form == Form::OptionNone => Some(RowTag::Enum),
        Format::Ron if kind == Kind::List && form == Form::Tuple => Some(RowTag::Tuple),
        Format::Yaml if matches!(form, Form::Merge | Form::Alias) && node.alias().is_some() => {
            Some(RowTag::Alias)
        },
        Format::Yaml if node.anchor().is_some() => Some(RowTag::Anchor),
        _ => None,
    }
}

/// The value a closed tree row reads for `value` and the inks of its parts,
/// as [`TreeRow::value`] and [`TreeRow::spans`] describe.
fn row_value(value: &Value) -> (String, Vec<ValueSpan>) {
    let Some(node) = value.origin() else {
        return (value_text(value), Vec::new());
    };
    let whole = |text: String, ink: Ink| {
        let spans = vec![ValueSpan {
            end: text.len(),
            ink,
        }];
        (text, spans)
    };
    if node.form() == Form::Merge {
        return whole(merge_text(node), Ink::Punct);
    }
    if is_struct(value) {
        return whole(value_text(value), Ink::Punct);
    }

    let spelled = node.doc().format() == Format::Ron
        && (value.kind() == Kind::Tagged || is_tuple(value) || node.form() == Form::OptionNone);
    if !spelled {
        return (value_text(value), Vec::new());
    }
    let (mut text, mut spans) = (String::new(), Vec::new());
    spell(value, &mut text, &mut spans);
    (text, spans)
}

/// What the closed tree row of `merge`, a YAML merge key, reads, its alias or what
/// its text holds.
///
/// A list reads each of its first [`PREVIEW`] elements as a merge key over that
/// alone, and then a count of the rest.
fn merge_text(merge: &NodeRef) -> String {
    let source = |node: &NodeRef| match node.alias() {
        Some(name) => format!("*{name}"),
        None => value_text(&Value::Node(node.clone())),
    };
    if merge.kind() != Kind::List {
        return source(merge);
    }

    let elements = merge.children();
    let mut parts: Vec<String> = elements.iter().take(PREVIEW).map(source).collect();
    if elements.len() > PREVIEW {
        parts.push(format!("+{}", elements.len() - PREVIEW));
    }
    format!("[{}]", parts.join(", "))
}

/// The value a closed tree row reads for `value`, as [`TreeRow::value`]
/// describes.
fn value_text(value: &Value) -> String {
    match value.kind() {
        _ if is_struct(value) => "(\u{2026})".to_string(),
        Kind::List if is_tuple(value) => list_preview(value, ("(", ")")),
        Kind::Record if value.len() == Some(0) => "{}".to_string(),
        Kind::Record => "{\u{2026}}".to_string(),
        Kind::List => list_preview(value, ("[", "]")),
        _ => cell_text(value, true),
    }
}

/// A closed list's first [`PREVIEW`] elements in `brackets`, then a count of
/// the rest, as [`spell_list`] reads them.
fn list_preview(list: &Value, brackets: (&str, &str)) -> String {
    let mut text = String::new();
    spell_list(list, brackets, &mut text, &mut Vec::new());
    text
}

/// Pushes onto `text` how a closed tree row of a RON document reads `value`,
/// and onto `spans` the ink of each part it pushes.
fn spell(value: &Value, text: &mut String, spans: &mut Vec<ValueSpan>) {
    if value
        .origin()
        .is_some_and(|node| node.form() == Form::OptionNone)
    {
        return push_part(text, spans, "None", Ink::Name);
    }

    match value.kind() {
        Kind::Tagged => spell_tagged(value, text, spans),
        Kind::List => {
            let brackets = match is_tuple(value) {
                true => ("(", ")"),
                false => ("[", "]"),
            };
            spell_list(value, brackets, text, spans);
        },
        Kind::String => push_part(text, spans, &cell_text(value, true), Ink::String),
        kind if kind.is_number() => push_part(text, spans, &value.to_string(), Ink::Number),
        _ => push_part(text, spans, &value.to_string(), Ink::Plain),
    }
}

/// Pushes the tag of `tagged`, then any payload it holds in parentheses, as
/// [`spell`] does.
///
/// A list payload reads every element, a record payload an ellipsis, and any
/// other payload reads as it does alone.
fn spell_tagged(tagged: &Value, text: &mut String, spans: &mut Vec<ValueSpan>) {
    push_part(text, spans, tagged.tag().unwrap_or_default(), Ink::Name);
    let Some(payload) = tagged.payload() else {
        return;
    };

    push_part(text, spans, "(", Ink::Punct);
    match payload.kind() {
        Kind::List => {
            for (index, element) in payload.children().iter().enumerate() {
                if index > 0 {
                    push_part(text, spans, ", ", Ink::Punct);
                }
                spell_element(element, text, spans);
            }
        },
        Kind::Record => push_part(text, spans, "\u{2026}", Ink::Punct),
        _ => spell(&payload, text, spans),
    }
    push_part(text, spans, ")", Ink::Punct);
}

/// Pushes the first [`PREVIEW`] elements of `list` between `open` and
/// `close`, then a count of the rest, as [`spell`] does.
///
/// The elements are read by index, so a long list is not copied to show a
/// few.
fn spell_list(
    list: &Value,
    (open, close): (&str, &str),
    text: &mut String,
    spans: &mut Vec<ValueSpan>,
) {
    push_part(text, spans, open, Ink::Punct);
    let len = list.len().unwrap_or_default();
    for index in 0..len.min(PREVIEW) {
        let Some(element) = i64::try_from(index).ok().and_then(|at| list.index(at)) else {
            break;
        };
        if index > 0 {
            push_part(text, spans, ", ", Ink::Punct);
        }
        spell_element(&element, text, spans);
    }

    if len > PREVIEW {
        push_part(text, spans, &format!(", +{}", len - PREVIEW), Ink::Punct);
    }
    push_part(text, spans, close, Ink::Punct);
}

/// Pushes `element` of a list as [`spell`] does, but a struct, a record, or a
/// list as an ellipsis in its brackets.
fn spell_element(element: &Value, text: &mut String, spans: &mut Vec<ValueSpan>) {
    let held = match element.kind() {
        _ if is_struct(element) => "(\u{2026})",
        Kind::Record => "{\u{2026}}",
        Kind::List => "[\u{2026}]",
        _ => return spell(element, text, spans),
    };
    push_part(text, spans, held, Ink::Punct);
}

/// Pushes `part` onto `text`, and onto `spans` the span in `ink` that ends
/// with it.
fn push_part(text: &mut String, spans: &mut Vec<ValueSpan>, part: &str, ink: Ink) {
    text.push_str(part);
    spans.push(ValueSpan {
        end: text.len(),
        ink,
    });
}

/// The comments that end the line of `value`'s node, as [`TreeRow::comment`]
/// reads them for a row that never opens.
fn line_comment(value: &Value) -> Option<String> {
    let node = value.origin().filter(|node| !node.aliased())?;
    let comments = node.doc().text().get(node.line_comments())?;

    let mut comment = String::new();
    for line in comments
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        if !comment.is_empty() {
            comment.push(' ');
        }
        comment.push_str(line);
    }
    (!comment.is_empty()).then_some(comment)
}

/// What the format of `value`'s node says of it, as [`TreeRow::note`]
/// reads it.
fn format_note(value: &Value) -> Option<String> {
    let node = value.origin()?;
    let parts = match node.doc().format() {
        Format::Ron => vec![
            is_variant_key(node).then(|| VARIANT_KEY.to_string()),
            variant_note(value, node),
        ],
        Format::Yaml => vec![alias_note(node)],
        _ => Vec::new(),
    };

    let parts: Vec<String> = parts.into_iter().flatten().collect();
    (!parts.is_empty()).then(|| parts.join(" \u{b7} "))
}

/// Whether `node` is the first entry of a RON map under a key that is an
/// enum variant.
///
/// The document keeps only the text of a key. Many literals start as a
/// variant's name does, such as `b'a'`, `r"a"`, and `inff32`, so the reader
/// tells which value the text spells.
fn is_variant_key(node: &NodeRef) -> bool {
    let first_of_map =
        node.position() == 0 && node.parent().is_some_and(|map| map.form() == Form::Map);
    if !first_of_map {
        return false;
    }

    let key = node
        .key_span()
        .and_then(|span| node.doc().text().get(span))
        .unwrap_or_default();
    let doc = ron::read("key", Arc::from(key));
    let value = doc.root();
    value.kind() == Kind::Tagged || value.form() == Form::OptionNone
}

/// The [`type_note`] of a RON node whose row's type column leaves it unsaid,
/// a variant that is no struct and no `Some(..)` or a raw string, and `None`
/// for any other node.
///
/// Such a variant's type column reads nothing, and a raw string's reads
/// `string`. Any other node's type note would repeat its type column, as a
/// struct's `Panel` or an option's `Option`.
fn variant_note(value: &Value, node: &NodeRef) -> Option<String> {
    let variant = node.kind() == Kind::Tagged && !is_struct(value) && node.tag() != Some("Some");
    if !variant && node.form() != Form::RawString {
        return None;
    }
    type_note(node)
}

/// What a YAML node owes to an alias or a merge key, as [`TreeRow::note`] words
/// it, or `None` for a node that neither reaches.
fn alias_note(node: &NodeRef) -> Option<String> {
    let through = || {
        node.alias()
            .map_or("<<".to_string(), |name| format!("*{name}"))
    };
    match node.form() {
        Form::Merge => Some(MERGED_BELOW.to_string()),
        Form::Merged | Form::Alias => Some(format!("from {}", through())),
        Form::Overrides => Some(format!("overrides {}", through())),
        _ => None,
    }
}

/// Whether the tree row of `value` opens, as [`TreeRow::expandable`]
/// describes.
fn opens(value: &Value) -> bool {
    let inner = held(value);
    match inner.kind() {
        Kind::Record => match inner.origin() {
            Some(node) => node.first_child().is_some(),
            None => inner.len() > Some(0),
        },
        Kind::List => inner.len() > Some(0) && !(is_tuple(value) && flat(&inner)),
        _ => false,
    }
}

/// Whether `value` is a struct.
///
/// A struct is a tagged value over a record, such as `Panel(radius: 2)`, or a
/// record its document writes as fields in parentheses, such as
/// `(radius: 2)`.
fn is_struct(value: &Value) -> bool {
    (value.kind() == Kind::Tagged && held(value).kind() == Kind::Record)
        || value
            .origin()
            .is_some_and(|node| node.form() == Form::Fields)
}

/// Whether `value` is a tuple.
///
/// A tuple is a tagged value over a list, such as `Drop(14, 32)`, or a list its
/// document writes in parentheses, such as `(3, 3)`.
fn is_tuple(value: &Value) -> bool {
    let inner = held(value);
    (value.kind() == Kind::Tagged && inner.kind() == Kind::List)
        || inner
            .origin()
            .is_some_and(|node| node.form() == Form::Tuple)
}

/// Whether every element of `list` is a scalar or a unit variant, so none of
/// them needs a row of its own.
fn flat(list: &Value) -> bool {
    list.children().iter().all(|element| {
        element.scalar().is_some()
            || (element.kind() == Kind::Tagged && element.payload().is_none())
    })
}

/// The fields of `record` with their names, in order, as [`is_field`] tells them.
///
/// A name that the record repeats is repeated here too.
pub(crate) fn fields(record: &Value) -> Vec<(Arc<str>, Value)> {
    let mut fields = record.entries();
    fields.retain(|(name, value)| is_field(name, value));
    fields
}

/// Whether `value`, the entry of a record under `name`, is a field.
///
/// The `<<` of a YAML merge key is none, since the entries it merged in stand
/// beside it in the record. It is one once a query gives it another name.
pub(crate) fn is_field(name: &str, value: &Value) -> bool {
    value
        .origin()
        .is_none_or(|node| node.form() != Form::Merge || node.key() != Some(name))
}

/// The innermost payload under `value`'s tags, or `value` itself when it has
/// none.
///
/// `Some(Panel(radius: 1))` holds the record `(radius: 1)`, so the tree reads
/// the option as the struct it wraps.
pub(crate) fn held(value: &Value) -> Value {
    let mut held = value.clone();
    while let Some(payload) = held.payload() {
        held = payload;
    }
    held
}

/// Appends `text` in `role` to `runs`, into the last run when it has the same
/// role, so touching runs of one role are one run.
fn append(runs: &mut Vec<PreviewRun>, role: PreviewRole, text: &str) {
    if text.is_empty() {
        return;
    }
    match runs.last_mut() {
        Some(last) if last.role == role => last.text.push_str(text),
        _ => runs.push(PreviewRun {
            text: text.to_string(),
            role,
        }),
    }
}

/// Appends `key` to the tree path `path` as a field, in backticks when it is
/// no plain name, so a key holding a dot reads apart from two keys.
fn push_key(path: &mut String, key: &str) {
    path.push('.');
    if is_plain(key) {
        path.push_str(key);
        return;
    }
    path.push('`');
    path.push_str(key);
    path.push('`');
}

/// The words of the note [`schema_note`] gives a cell, and whether the note
/// is of the cell's type, which a tree's note puts `type: ` before.
fn shape_note(column: &Column, value: &Value, rows: usize) -> Option<(bool, String)> {
    let kinds = &column.kinds;
    if kinds.missing > 0 {
        let rows = u64::try_from(rows).unwrap_or(u64::MAX);
        let present = rows.saturating_sub(kinds.missing);
        let text = format!("only in {} of {}", thousands(present), thousands(rows));
        return Some((false, text));
    }

    let kind = value.kind();
    if kind == Kind::Null {
        return None;
    }
    let usual = usual_type(kinds)?;
    if type_name(kind) == usual {
        return None;
    }
    let here = value.tag().unwrap_or(type_name(kind));
    let text = format!(
        "{here} here, {usual} in {} others",
        thousands(type_count(kinds, usual))
    );
    Some((true, text))
}

/// The type most of a column's cells that are not null hold, the earlier
/// [`Kind`] winning a tie, or `None` with no such cell.
fn usual_type(kinds: &KindCounts) -> Option<&'static str> {
    KINDS
        .into_iter()
        .filter(|&kind| kind != Kind::Null)
        .map(type_name)
        .filter(|&name| type_count(kinds, name) > 0)
        .min_by_key(|&name| Reverse(type_count(kinds, name)))
}

/// The count of a column's cells of the type `name`, over every kind of it.
fn type_count(kinds: &KindCounts, name: &str) -> u64 {
    KINDS
        .into_iter()
        .filter(|&kind| type_name(kind) == name)
        .map(|kind| kinds.count(kind))
        .sum()
}

/// Whether the elements of `list` that are not null hold more than one type,
/// told apart as a column's cells are.
fn holds_many_types(list: &NodeRef) -> bool {
    let mut kinds = KindCounts::default();
    for element in iter::successors(list.first_child(), NodeRef::next_sibling) {
        kinds.add(Some(&Value::Node(element)));
    }
    of_many_types(&kinds)
}

/// Whether a column's cells that are not null hold more than one type.
fn of_many_types(kinds: &KindCounts) -> bool {
    let mut present = KINDS
        .into_iter()
        .filter(|&kind| kind != Kind::Null && kinds.count(kind) > 0)
        .map(type_name);
    let first = present.next();
    present.any(|name| Some(name) != first)
}

/// `count` of `one` or of `many`, its thousands grouped, such as `1 item` or
/// `1,200 items`.
fn counted(count: usize, one: &str, many: &str) -> String {
    match count {
        1 => format!("1 {one}"),
        count => format!(
            "{} {many}",
            thousands(u64::try_from(count).unwrap_or(u64::MAX))
        ),
    }
}

/// Whether every element of `list` is a record.
fn all_records(list: &NodeRef) -> bool {
    iter::successors(list.first_child(), NodeRef::next_sibling)
        .all(|element| element.kind() == Kind::Record)
}

/// Whether `node` holds the fields or the values of a named struct or
/// variant, whose [`type_note`] the tagged node above it draws.
///
/// The value of `Some(v)` is a value of its own, so it is no such payload.
fn is_named_payload(node: &NodeRef) -> bool {
    node.parent()
        .is_some_and(|parent| parent.tag().is_some_and(|tag| tag != "Some"))
}

/// The [`type_note`] of a tagged node, `Option::Some` for `Some(v)` and else
/// what its payload makes it.
///
/// A bare `Some` holds no value, so it reads `unit variant` as any name with
/// no payload does.
fn tagged_note(node: &NodeRef) -> Option<String> {
    let tag = node.tag()?;
    let Some(payload) = node.payload() else {
        return Some("unit variant".to_string());
    };
    match (tag, payload.kind(), payload.form()) {
        ("Some", _, _) => Some("Option::Some".to_string()),
        (_, Kind::Record, _) => {
            let fields = counted(payload.len().unwrap_or_default(), "field", "fields");
            Some(format!("struct {tag} \u{b7} {fields}"))
        },
        (_, _, Form::Tuple) => Some("tuple variant".to_string()),
        _ => None,
    }
}

/// The Rust types of the elements of `tuple`, joined by `, `, as
/// [`type_note`] writes them.
fn element_types(tuple: &NodeRef) -> String {
    iter::successors(tuple.first_child(), NodeRef::next_sibling)
        .map(|element| scalar_type(&element))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The Rust type of `node` as a tuple element, the type of its number, its
/// bool, its char, or its string, and `_` for any other value, an integer past
/// 64 bits, a byte string, and a range among them.
fn scalar_type(node: &NodeRef) -> &'static str {
    match node.scalar() {
        Some(Scalar::Int(value)) => int_type(value),
        Some(Scalar::Float(value)) => float_type(value),
        Some(Scalar::Decimal(value)) if value.scale() > 0 => {
            float_type(value::nearest_double(value))
        },
        Some(Scalar::Bool(_)) => "bool",
        Some(Scalar::Str(_)) => match node.form() {
            Form::Char => "char",
            Form::Bytes | Form::Range => "_",
            _ => "String",
        },
        _ => "_",
    }
}

/// The first of `u8`, `u16`, `u32`, and `u64` that holds `value`, or of
/// `i8`, `i16`, `i32`, and `i64` for a negative one.
fn int_type(value: i64) -> &'static str {
    match value {
        _ if u8::try_from(value).is_ok() => "u8",
        _ if u16::try_from(value).is_ok() => "u16",
        _ if u32::try_from(value).is_ok() => "u32",
        0.. => "u64",
        _ if i8::try_from(value).is_ok() => "i8",
        _ if i16::try_from(value).is_ok() => "i16",
        _ if i32::try_from(value).is_ok() => "i32",
        _ => "i64",
    }
}

/// `f32` for a `value` that an `f32` prints with the same digits, and else
/// `f64`.
fn float_type(value: f64) -> &'static str {
    if (value as f32).to_string() == value.to_string() {
        "f32"
    } else {
        "f64"
    }
}

/// The name a tree gives the values of `kind`, `number` for the three number
/// kinds and the JSON names for the rest.
pub(crate) fn type_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Null => "null",
        Kind::Bool => "boolean",
        Kind::Int | Kind::Float | Kind::Decimal => "number",
        Kind::String => "string",
        Kind::Date => "date",
        Kind::List => "array",
        Kind::Record => "object",
        Kind::Tagged => "tagged",
    }
}

/// The [`type_name`] of `kind` after its article, such as `an array` or
/// `a number`.
pub(crate) fn a_type(kind: Kind) -> String {
    let name = type_name(kind);
    let article = if name.starts_with(['a', 'e', 'i', 'o', 'u']) {
        "an"
    } else {
        "a"
    };
    format!("{article} {name}")
}

/// `count` with its thousands grouped by commas, such as `12,000`.
pub(crate) fn thousands(count: u64) -> String {
    let digits = count.to_string();
    let mut text = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.char_indices() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::{
        Column, Ink, KINDS, KindCounts,
        PreviewRole::{self, Bool, Date, Key, Mark, Null, Number, Stored, Str},
        PreviewRun, Profile, RowTag, TreeRoot, TreeRow, cell, cell_text, column_path, columns,
        columns_under, doc_notes, extend_columns, header_columns, name, number_note, preview,
        profile, root_row, schema_note, size_note, tree_child, tree_root, tree_rows, type_note,
    };
    use crate::{
        doc::{
            Doc, NodeRef,
            csv::{self, CsvOptions},
            json::{self, Dialect},
            ron,
        },
        fixtures::{CI, FORMATS_RON, ORDERS, SALES, STOAT_JSON, THEME_RON},
        source::{DocRelation, Relation, Row},
        syntax::{
            ast::{ExprKind, SegmentKind},
            parser,
        },
        temporal::Temporal,
        value::{Kind, Record, Tagged, Value},
    };
    use rust_decimal::Decimal;
    use std::{collections::HashSet, iter, str::FromStr, sync::Arc};

    /// A RON theme that holds a struct, a tuple variant, a tuple of numbers, a
    /// tuple that holds a struct, and a unit variant.
    const THEME: &str = "Theme(panel: Panel(radius: 2, shadow: Drop(14, 32)), gutter: (3, 3), \
                         sides: (Panel(radius: 1), 2), none: Tucked)";

    fn scan(doc: Arc<Doc>) -> Vec<Row> {
        Arc::new(DocRelation(doc)).scan().collect()
    }

    fn csv_rows(text: &str) -> Vec<Row> {
        scan(
            csv::parse("sales.csv", Arc::from(text), CsvOptions::default())
                .expect("the CSV parses"),
        )
    }

    fn json_rows(text: &str) -> Vec<Row> {
        scan(json::read("orders.json", Arc::from(text), Dialect::Json))
    }

    fn ron_rows(text: &str) -> Vec<Row> {
        scan(ron::read("theme.ron", Arc::from(text)))
    }

    /// The column path of the expression `text` where `alias` stands for the record.
    fn column_text(text: &str, alias: Option<&str>) -> String {
        match parser::parse_expr(text).node.kind {
            ExprKind::Path(path) => column_path(&path, alias).to_string(),
            other => panic!("{text:?} reads as {other:?}"),
        }
    }

    fn names(columns: &[Column]) -> Vec<&str> {
        columns.iter().map(|column| column.name.as_str()).collect()
    }

    /// Each row's cell texts, `-` where a cell is missing.
    fn texts(rows: &[Row], columns: &[Column]) -> Vec<Vec<String>> {
        rows.iter()
            .map(|row| {
                columns
                    .iter()
                    .map(|column| {
                        cell(row, column)
                            .map_or_else(|| "-".to_string(), |value| cell_text(&value, false))
                    })
                    .collect()
            })
            .collect()
    }

    /// A column's kinds in brief, each present kind with its count, the
    /// missing count, the dominant kind, and the flags.
    fn tally(column: &Column) -> String {
        let kinds = &column.kinds;
        let counts: Vec<String> = KINDS
            .into_iter()
            .filter(|&kind| kinds.count(kind) > 0)
            .map(|kind| format!("{} {}", kind.name(), kinds.count(kind)))
            .collect();
        format!(
            "{}: {}, missing {} | {} mixed={} numeric={}",
            column.name,
            counts.join(", "),
            kinds.missing,
            kinds.dominant().map_or("none", Kind::name),
            kinds.mixed(),
            kinds.numeric(),
        )
    }

    /// A tree row in brief, its record and depth, then `-` when it is open and
    /// `+` when it is closed and opens, its label, type, value, path, and
    /// column.
    fn brief(row: &TreeRow) -> String {
        let mark = match (row.expandable, row.expanded) {
            (_, true) => '-',
            (true, false) => '+',
            (false, false) => ' ',
        };
        format!(
            "{} {} {mark} {} | {} | {} | {} {:?}",
            row.record, row.depth, row.label, row.kind, row.value, row.path, row.column
        )
    }

    /// The tree rows of the first `limit` orders of [`ORDERS`] in brief, with
    /// the paths `collapsed` and `expanded`.
    fn orders_tree(collapsed: &[&str], expanded: &[&str], limit: usize) -> Vec<String> {
        let rows = json_rows(ORDERS);
        let paths = |paths: &[&str]| -> HashSet<String> {
            paths.iter().map(|path| path.to_string()).collect()
        };
        tree_rows(
            &rows,
            &columns(&rows),
            &paths(collapsed),
            &paths(expanded),
            limit,
        )
        .iter()
        .map(brief)
        .collect()
    }

    /// The tree rows of the RON `text` with the paths `collapsed` closed.
    fn ron_tree(text: &str, collapsed: &[&str]) -> Vec<TreeRow> {
        let collapsed = collapsed.iter().map(|path| path.to_string()).collect();
        tree_rows(&ron_rows(text), &[], &collapsed, &HashSet::new(), 1)
    }

    /// The root row of a tree, typed `kind` over a value of `value_kind`.
    fn root(kind: &str, value_kind: Kind) -> TreeRow {
        TreeRow {
            depth: 0,
            label: "$".to_string(),
            tag: None,
            kind: kind.to_string(),
            value: String::new(),
            spans: Vec::new(),
            comment: None,
            note: None,
            path: String::new(),
            expandable: true,
            expanded: true,
            record: 0,
            column: None,
            value_kind,
            recovered: false,
        }
    }

    /// A tree row in brief as its mark and label, its value, and its path.
    ///
    /// The mark is `-` on an open row and `+` on a closed row that opens, and a
    /// row that never opens has none.
    fn marked(row: &TreeRow) -> String {
        let mark = match (row.expandable, row.expanded) {
            (_, true) => "- ",
            (true, false) => "+ ",
            (false, false) => "",
        };
        format!("{mark}{} | {} | {}", row.label, row.value, row.path)
    }

    /// Tree rows in brief as each value and the end and the ink of each of its
    /// spans.
    fn inked(rows: Vec<TreeRow>) -> Vec<(String, Vec<(usize, Ink)>)> {
        rows.into_iter()
            .map(|row| {
                let spans = row.spans.iter().map(|span| (span.end, span.ink)).collect();
                (row.value, spans)
            })
            .collect()
    }

    /// A row of [`inked`] that reads `value` in `spans`.
    fn inked_row(value: &str, spans: &[(usize, Ink)]) -> (String, Vec<(usize, Ink)>) {
        (value.to_string(), spans.to_vec())
    }

    /// Tree rows in brief as each label and comment.
    fn commented(rows: Vec<TreeRow>) -> Vec<(String, Option<String>)> {
        rows.into_iter()
            .map(|row| (row.label, row.comment))
            .collect()
    }

    /// A row of [`commented`] that reads `label` and `comment`.
    fn commented_row(label: &str, comment: Option<&str>) -> (String, Option<String>) {
        (label.to_string(), comment.map(String::from))
    }

    /// Tree rows in brief as each label and format note.
    fn noted(rows: Vec<TreeRow>) -> Vec<(String, Option<String>)> {
        rows.into_iter().map(|row| (row.label, row.note)).collect()
    }

    /// A row of [`noted`] that reads `label` and `note`.
    fn noted_row(label: &str, note: Option<&str>) -> (String, Option<String>) {
        (label.to_string(), note.map(String::from))
    }

    fn string(text: &str) -> Value {
        Value::Str(Arc::from(text))
    }

    fn list(elements: Vec<Value>) -> Value {
        Value::List(Arc::from(elements))
    }

    fn record(fields: Vec<(&str, Value)>) -> Value {
        let fields = fields
            .into_iter()
            .map(|(name, value)| (Arc::from(name), value))
            .collect();
        Value::Record(Arc::new(Record::new(fields)))
    }

    /// Rue's customer on board StructTable, a record of three strings.
    fn rue() -> Value {
        record(vec![
            ("name", string("Rue")),
            ("tier", string("gold")),
            ("since", string("2021")),
        ])
    }

    fn runs(parts: &[(PreviewRole, &str)]) -> Vec<PreviewRun> {
        parts
            .iter()
            .map(|&(role, text)| PreviewRun {
                text: text.to_string(),
                role,
            })
            .collect()
    }

    /// The width of `text` as a pixel grid measures it, one char an advance.
    fn chars(text: &str) -> usize {
        text.chars().count()
    }

    /// The width of `text` as a cell grid measures the chars these tests hold,
    /// a cell for an ASCII char, none for the combining acute U+0301, and two
    /// for a CJK one.
    fn cells(text: &str) -> usize {
        text.chars()
            .map(|ch| match ch {
                '\u{301}' => 0,
                ch if ch.is_ascii() => 1,
                _ => 2,
            })
            .sum()
    }

    #[test]
    fn a_table_keeps_its_header_order() {
        assert_eq!(
            names(&columns(&csv_rows(SALES))),
            [
                "order_id", "date", "region", "product", "qty", "revenue", "rep"
            ],
        );
    }

    #[test]
    fn nested_records_become_path_columns() {
        let columns = columns(&json_rows(ORDERS));
        let paths: Vec<Vec<&str>> = columns
            .iter()
            .map(|column| column.path.iter().map(|segment| &**segment).collect())
            .collect();

        assert_eq!(
            names(&columns),
            [
                "order_id",
                "status",
                "customer.name",
                "customer.tier",
                "items",
                "coupon",
                "total"
            ],
        );
        assert_eq!(
            paths,
            [
                vec!["order_id"],
                vec!["status"],
                vec!["customer", "name"],
                vec!["customer", "tier"],
                vec!["items"],
                vec!["coupon"],
                vec!["total"],
            ],
        );
    }

    #[test]
    fn records_flatten_four_levels_deep() {
        let rows = json_rows(r#"[{"a": {"b": {"c": {"d": {"e": 1}, "f": 2}}}, "g": {}}]"#);
        let columns = columns(&rows);

        assert_eq!(names(&columns), ["a.b.c.d", "a.b.c.f"]);
        assert_eq!(texts(&rows, &columns), [["{\u{2026}}", "2"]]);
    }

    fn path(keys: &[&str]) -> Vec<Arc<str>> {
        keys.iter().copied().map(Arc::from).collect()
    }

    /// A record at a path of `whole` is one column, and a record above one
    /// still spreads into its fields.
    #[test]
    fn a_whole_path_stays_one_column() {
        let top = columns_under(
            &json_rows(r#"[{"a": {"b": 1}, "c": {"d": 2}}]"#),
            &[path(&["a"])],
        );
        let under = columns_under(
            &json_rows(r#"[{"c": {"d": {"e": 1}}}]"#),
            &[path(&["c", "d"])],
        );

        assert_eq!(
            [names(&top), names(&under)],
            [vec!["a", "c.d"], vec!["c.d"]]
        );
    }

    #[test]
    fn a_key_seen_later_appends_a_column() {
        let rows = json_rows(r#"[{"a": 1}, {"b": {"c": 2}, "a": 3}, {"d": 4, "b": 5}]"#);
        let columns = columns(&rows);

        assert_eq!(names(&columns), ["a", "b.c", "d", "b"]);
        assert_eq!(
            texts(&rows, &columns),
            [
                ["1", "-", "-", "-"],
                ["3", "2", "-", "{\u{2026}}"],
                ["-", "-", "4", "5"]
            ],
        );
    }

    /// Rows taken one by one have the columns of one read. The empty record at
    /// `a` shows no column, yet it is a cell of the one that a later row shows.
    #[test]
    fn columns_extend_row_by_row() {
        let rows = json_rows(
            r#"[{"a": {}, "b": 1}, {"b": {"c": 2}}, 3, {"a": 4, "b": {"d": {"e": 5}}}, {"b": null}]"#,
        );
        let whole = [path(&["b", "d"])];
        let mut extended = Vec::new();
        for counted in 0..rows.len() {
            extend_columns(&mut extended, &rows[..=counted], counted, &whole);
        }

        assert_eq!(extended, columns_under(&rows, &whole));
    }

    #[test]
    fn names_read_back_as_their_paths() {
        let columns = columns(&json_rows(
            r#"[{"odd key": 1, "null": 2, "this": 3, "in": 4, "a": {"null": 5, "b-c": 6}, "": 7,
                 "_x9": 8, "9lives": 9, "count": 10, "text": {"lower": 11, "x": 12, "len": 13}}]"#,
        ));
        let read: Vec<Vec<String>> = columns
            .iter()
            .map(|column| {
                let parse = parser::parse_expr(&column.name);
                assert_eq!(parse.diagnostics, [], "{:?}", column.name);
                let ExprKind::Path(path) = parse.node.kind else {
                    panic!("{:?} reads as {:?}", column.name, parse.node);
                };
                path.segments
                    .iter()
                    .map(|segment| match &segment.kind {
                        SegmentKind::Field(ident) => ident.name.clone(),
                        other => panic!("{:?} reads {other:?}", column.name),
                    })
                    .collect()
            })
            .collect();
        let paths: Vec<Vec<String>> = columns
            .iter()
            .map(|column| column.path.iter().map(ToString::to_string).collect())
            .collect();

        assert_eq!(
            names(&columns),
            [
                "`odd key`",
                "`null`",
                "`this`",
                "`in`",
                "a.null",
                "a.`b-c`",
                "``",
                "_x9",
                "`9lives`",
                "`count`",
                "`text`.lower",
                "text.x",
                "text.len",
            ],
        );
        assert_eq!(read, paths);
    }

    /// A field has one text however a query spells it, the name of its column. A
    /// path to an element of a list record keeps its `this`, since no path starts
    /// with a `[`.
    #[test]
    fn a_column_path_has_one_spelling() {
        let spelled = |text: &str| column_text(text, None);

        assert_eq!(
            [
                "this.qty",
                "`qty`",
                "this.count",
                "this.text.lower",
                "this.text.len",
                "a.`in`",
                "this[0]",
                "this.items[0].`sku`",
                "@key",
            ]
            .map(spelled),
            [
                "qty",
                "qty",
                "`count`",
                "`text`.lower",
                "text.len",
                "a.in",
                "this[0]",
                "items[0].sku",
                "@key",
            ],
        );

        for keys in [
            &["odd key"][..],
            &["null"],
            &["this"],
            &["in"],
            &[""],
            &["9lives"],
            &["count", "x"],
            &["text", "lower"],
            &["a", "null", "b-c"],
        ] {
            let name = name(&keys.iter().copied().map(Arc::from).collect::<Vec<_>>());
            assert_eq!(
                [spelled(&name), spelled(&format!("this.{name}"))],
                [name.as_str(), name.as_str()],
            );
        }
    }

    /// The alias of a query's source reads the whole record, as `this` does. A
    /// first key in backticks is a field of that name, and so is a later key.
    #[test]
    fn a_column_path_reads_an_alias_as_this() {
        assert_eq!(
            [
                "s.qty",
                "s.count",
                "s.s",
                "s",
                "s[0].`sku`",
                "`s`.qty",
                "this.s",
                "sku.s",
            ]
            .map(|text| column_text(text, Some("s"))),
            [
                "qty",
                "`count`",
                "s",
                "this",
                "this[0].sku",
                "s.qty",
                "s",
                "sku.s",
            ],
        );
    }

    #[test]
    fn kinds_count_every_cell() {
        let orders = columns(&json_rows(ORDERS));
        let qty = columns(&csv_rows(SALES)).remove(4);
        let mixed = columns(&json_rows(
            r#"[{"n": null, "x": 1, "v": 1}, {"x": 1.5e0, "v": null}, {"v": null}]"#,
        ));

        assert_eq!(
            orders
                .iter()
                .chain([&qty])
                .chain(&mixed)
                .map(tally)
                .collect::<Vec<_>>(),
            [
                "order_id: int 3, missing 0 | int mixed=false numeric=true",
                "status: string 3, missing 0 | string mixed=false numeric=false",
                "customer.name: string 3, missing 0 | string mixed=false numeric=false",
                "customer.tier: string 3, missing 0 | string mixed=false numeric=false",
                "items: list 3, missing 0 | list mixed=false numeric=false",
                "coupon: null 1, string 1, missing 1 | string mixed=false numeric=false",
                "total: decimal 2, string 1, missing 0 | decimal mixed=true numeric=true",
                "qty: int 10, missing 0 | int mixed=false numeric=true",
                "n: null 1, missing 2 | null mixed=false numeric=false",
                "x: int 1, float 1, missing 1 | int mixed=true numeric=true",
                "v: null 2, int 1, missing 0 | int mixed=false numeric=true",
            ],
        );
    }

    #[test]
    fn a_column_with_no_present_cell_has_no_dominant_kind() {
        let mut kinds = KindCounts::default();
        kinds.add(None);

        assert_eq!(
            (
                kinds.dominant(),
                kinds.mixed(),
                kinds.numeric(),
                kinds.missing
            ),
            (None, false, false, 1),
        );
    }

    #[test]
    fn kinds_list_every_kind_in_declaration_order() {
        assert_eq!(
            KINDS.map(|kind| kind as usize),
            [0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
        );
    }

    /// A RON struct spreads into its fields as a record does, a struct nested
    /// in it too, while a tuple variant and a tuple are one column each.
    #[test]
    fn a_tagged_record_flattens_to_its_field_columns() {
        let rows = ron_rows(
            r#"Theme(name: "a", panel: Panel(radius: 2, shadow: Drop(14, 32)), gutter: (3, 3))"#,
        );
        let columns = columns(&rows);

        assert_eq!(
            names(&columns),
            ["name", "panel.radius", "panel.shadow", "gutter"],
        );
        assert_eq!(texts(&rows, &columns), [["a", "2", "Drop(14, 32)", "[2]"]],);
    }

    #[test]
    fn a_scalar_row_is_the_this_column() {
        let rows = json_rows(r#"[1, "a", {"x": 2}]"#);
        let columns = columns(&rows);

        assert_eq!(names(&columns), ["this", "x"]);
        assert_eq!(columns[0].path, Vec::<Arc<str>>::new());
        assert_eq!(
            texts(&rows, &columns),
            [["1", "-"], ["a", "-"], ["{\u{2026}}", "2"]],
        );
    }

    #[test]
    fn cells_show_lists_as_counts() {
        let rows = json_rows(ORDERS);
        let tagged = Value::Tagged(Arc::new(Tagged {
            tag: Arc::from("Drop"),
            payload: Some(Value::List(Arc::from([Value::Int(8), Value::Int(24)]))),
        }));
        let others = [
            tagged,
            Value::Null,
            Value::List(Arc::from([])),
            Value::Record(Arc::new(Record::new(Vec::new()))),
        ];

        assert_eq!(
            texts(&rows[..1], &columns(&rows)),
            [["10241", "paid", "Ada", "gold", "[2]", "ERM10", "52.00"]],
        );
        assert_eq!(
            others.map(|value| cell_text(&value, false)),
            ["Drop(8, 24)", "null", "[0]", "{\u{2026}}"],
        );
    }

    /// A cell shows each control char of a string as its picture, quoted or
    /// bare, and the chars beside each range as they are.
    #[test]
    fn cells_show_control_chars_as_pictures() {
        let value = string("a\0\t\n\r\u{1b}\u{1f} ~\u{7f}\u{80}\u{9f}\u{a0}");
        let shown =
            "a\u{2400}\u{2409}\u{240a}\u{240d}\u{241b}\u{241f} ~\u{2421}\u{fffd}\u{fffd}\u{a0}";

        assert_eq!(
            [cell_text(&value, false), cell_text(&value, true)],
            [shown.to_string(), format!("\"{shown}\"")],
        );
    }

    /// A header's paths give the columns that a row with a value at each of them
    /// gives, a repeated path adds no column, and no cell is counted. A path
    /// past the level where a record is one column stops there.
    #[test]
    fn header_columns_stand_where_rows_put_them() {
        let paths = [
            &["order_id"][..],
            &["odd key"],
            &["null"],
            &["b.c"],
            &["order_id"],
            &["b", "c"],
            &["b", "odd key", "d", "e"],
            &["f", "g", "h", "i", "j"],
            &["f", "g", "h", "i", "k"],
        ]
        .map(|path| {
            path.iter()
                .copied()
                .map(Arc::from)
                .collect::<Vec<Arc<str>>>()
        });
        let column = |name: &str, path: &[&str]| Column {
            name: name.to_string(),
            path: path.iter().copied().map(Arc::from).collect(),
            kinds: KindCounts::default(),
        };
        let columns = [
            column("order_id", &["order_id"]),
            column("`odd key`", &["odd key"]),
            column("`null`", &["null"]),
            column("`b.c`", &["b.c"]),
            column("b.c", &["b", "c"]),
            column("b.`odd key`.d.e", &["b", "odd key", "d", "e"]),
            column("f.g.h.i", &["f", "g", "h", "i"]),
        ];
        let row = json_rows(
            r#"[{"order_id": 1, "odd key": 1, "null": 1, "b.c": 1,
                 "b": {"c": 1, "odd key": {"d": {"e": 1}}},
                 "f": {"g": {"h": {"i": {"j": 1, "k": 1}}}}}]"#,
        );

        assert_eq!(header_columns(&paths), columns);
        assert_eq!(
            super::columns(&row)
                .iter()
                .map(|column| &column.name)
                .collect::<Vec<_>>(),
            columns
                .iter()
                .map(|column| &column.name)
                .collect::<Vec<_>>(),
        );
    }

    /// A result row opens on its fields, and a record or a list among them
    /// stays closed, a list reading its first elements.
    #[test]
    fn records_open_and_nested_containers_stay_closed() {
        assert_eq!(
            orders_tree(&[], &[], 3)[..8],
            [
                "0 0 - [0] | object \u{b7} 6 keys |  | [0] None",
                "0 1   order_id | number | 10241 | [0].order_id Some(0)",
                "0 1   status | string | \"paid\" | [0].status Some(1)",
                "0 1 + customer | object \u{b7} 2 keys | {\u{2026}} | [0].customer None",
                "0 1 + items | array \u{b7} 2 | [{\u{2026}}, {\u{2026}}] | [0].items Some(4)",
                "0 1   coupon | string | \"ERM10\" | [0].coupon Some(5)",
                "0 1   total | number | 52.00 | [0].total Some(6)",
                "1 0 - [1] | object \u{b7} 5 keys |  | [1] None",
            ],
        );
    }

    /// A path in `expanded` opens its record or list, and the rows inside a
    /// list are read by no Path Column.
    #[test]
    fn an_expanded_path_shows_its_children() {
        assert_eq!(
            orders_tree(&[], &["[0].customer", "[0].items", "[0].items[1]"], 1),
            [
                "0 0 - [0] | object \u{b7} 6 keys |  | [0] None",
                "0 1   order_id | number | 10241 | [0].order_id Some(0)",
                "0 1   status | string | \"paid\" | [0].status Some(1)",
                "0 1 - customer | object \u{b7} 2 keys |  | [0].customer None",
                "0 2   name | string | \"Ada\" | [0].customer.name Some(2)",
                "0 2   tier | string | \"gold\" | [0].customer.tier Some(3)",
                "0 1 - items | array \u{b7} 2 |  | [0].items Some(4)",
                "0 2 + [0] | object \u{b7} 2 keys | {\u{2026}} | [0].items[0] None",
                "0 2 - [1] | object \u{b7} 2 keys |  | [0].items[1] None",
                "0 3   sku | string | \"tee\" | [0].items[1].sku None",
                "0 3   qty | number | 1 | [0].items[1].qty None",
                "0 1   coupon | string | \"ERM10\" | [0].coupon Some(5)",
                "0 1   total | number | 52.00 | [0].total Some(6)",
            ],
        );
    }

    /// A result row in `collapsed` is one row, its record read in brief.
    #[test]
    fn a_collapsed_record_shows_one_row() {
        assert_eq!(
            orders_tree(&["[0]"], &[], 3)[..2],
            [
                "0 0 + [0] | object \u{b7} 6 keys | {\u{2026}} | [0] None",
                "1 0 - [1] | object \u{b7} 5 keys |  | [1] None",
            ],
        );
    }

    /// Each kind reads its type and value as the StructRaw board writes them,
    /// an empty record or list opens on nothing, and a key that is no plain
    /// name goes in backticks in its path.
    #[test]
    fn kinds_read_as_the_board_writes_them() {
        let drop = Value::Tagged(Arc::new(Tagged {
            tag: Arc::from("Drop"),
            payload: Some(list(vec![Value::Int(8)])),
        }));
        let value = record(vec![
            ("b", Value::Bool(true)),
            ("n", Value::Null),
            ("i", Value::Int(7)),
            ("f", Value::Float(1.5)),
            (
                "d",
                Value::Decimal(Decimal::from_str("52.00").expect("a decimal")),
            ),
            ("a key", Value::Str(Arc::from("x"))),
            (
                "t",
                Value::Temporal(Temporal::parse("2026-10-13").expect("a date")),
            ),
            ("g", drop),
            ("e", list(Vec::new())),
            ("r", record(Vec::new())),
            ("o", record(vec![("k", Value::Int(1))])),
            (
                "l",
                list(vec![
                    Value::Str(Arc::from("two")),
                    record(Vec::new()),
                    list(Vec::new()),
                    Value::Int(4),
                    Value::Int(5),
                ]),
            ),
        ]);
        let row = Row {
            value,
            origin: None,
            depth: None,
            parent: None,
            elements: Vec::new(),
            matches: Vec::new(),
            behind: None,
        };
        let read: Vec<String> = tree_rows(&[row], &[], &HashSet::new(), &HashSet::new(), 1)
            .iter()
            .map(|row| {
                format!(
                    "{} | {} | {} | {} | {}",
                    row.path,
                    row.kind,
                    row.value,
                    row.expandable,
                    row.value_kind.name()
                )
            })
            .collect();

        assert_eq!(
            read,
            [
                "[0] | object \u{b7} 12 keys |  | true | record",
                "[0].b | boolean | true | false | bool",
                "[0].n | null | null | false | null",
                "[0].i | number | 7 | false | int",
                "[0].f | number | 1.5 | false | float",
                "[0].d | number | 52.00 | false | decimal",
                "[0].`a key` | string | \"x\" | false | string",
                "[0].t | date | 2026-10-13 | false | date",
                "[0].g | Drop | Drop(8) | false | tagged",
                "[0].e | array \u{b7} 0 | [] | false | list",
                "[0].r | object \u{b7} 0 keys | {} | false | record",
                "[0].o | object \u{b7} 1 key | {\u{2026}} | true | record",
                "[0].l | array \u{b7} 5 | [\"two\", {\u{2026}}, [\u{2026}], +2] | true | list",
            ],
        );
    }

    /// A struct opens over its fields, and a tuple of plain values is a closed
    /// row that reads its elements in parentheses. A tuple that holds a struct
    /// opens.
    #[test]
    fn a_struct_opens_and_a_flat_tuple_is_a_leaf() {
        let read: Vec<String> = ron_tree(THEME, &[".sides"]).iter().map(marked).collect();

        assert_eq!(
            read,
            [
                "- panel |  | .panel",
                "radius | 2 | .panel.radius",
                "shadow | Drop(14, 32) | .panel.shadow",
                "gutter | (3, 3) | .gutter",
                "+ sides | ((\u{2026}), 2) | .sides",
                "none | Tucked | .none",
            ],
        );
    }

    /// A RON tree types each row by the Rust type its text spells, a struct by
    /// its name, a map and an option by what they are, a tuple by its
    /// elements, and a number by the first type that holds it. A variant
    /// other than `Some` and `None` reads nothing.
    #[test]
    fn ron_rows_read_the_types_the_parse_knows() {
        let rows = ron_rows(FORMATS_RON);
        let expanded = HashSet::from([".panels.Island", ".panels.Overlay"].map(String::from));
        let read: Vec<(String, String)> = tree_rows(&rows, &[], &HashSet::new(), &expanded, 1)
            .into_iter()
            .map(|row| (row.label, row.kind))
            .collect();
        let row = |label: &str, kind: &str| (label.to_string(), kind.to_string());

        assert_eq!(
            (root_row(&rows).map(|root| root.kind), read),
            (
                Some("Theme".to_string()),
                vec![
                    row("name", "string"),
                    row("panels", "map \u{b7} 2"),
                    row("Island", "Panel"),
                    row("radius", "u8"),
                    row("shadow", ""),
                    row("Overlay", "Panel"),
                    row("radius", "u8"),
                    row("shadow", ""),
                    row("accent", "Option"),
                    row("gutter", "(u8, u8)"),
                    row("dim", "f32"),
                ],
            ),
        );
    }

    /// A RON tree tags a struct's row `struct`, the root's too, a variant's
    /// `enum`, `Some(..)` among them, and a tuple's `tuple`. A map, a string,
    /// and a number carry no tag.
    #[test]
    fn ron_rows_carry_their_tags() {
        let rows = ron_rows(FORMATS_RON);
        let expanded = HashSet::from([".panels.Island", ".panels.Overlay"].map(String::from));
        let read: Vec<(String, Option<RowTag>)> =
            tree_rows(&rows, &[], &HashSet::new(), &expanded, 1)
                .into_iter()
                .map(|row| (row.label, row.tag))
                .collect();
        let row = |label: &str, tag: Option<RowTag>| (label.to_string(), tag);

        assert_eq!(
            (root_row(&rows).and_then(|root| root.tag), read),
            (
                Some(RowTag::Struct),
                vec![
                    row("name", None),
                    row("panels", None),
                    row("Island", Some(RowTag::Struct)),
                    row("radius", None),
                    row("shadow", Some(RowTag::Enum)),
                    row("Overlay", Some(RowTag::Struct)),
                    row("radius", None),
                    row("shadow", Some(RowTag::Enum)),
                    row("accent", Some(RowTag::Enum)),
                    row("gutter", Some(RowTag::Tuple)),
                    row("dim", None),
                ],
            ),
        );
    }

    /// A RON tree notes a map's first key that is an enum variant, a unit
    /// variant, and a tuple variant. A struct, `Some(..)`, the map's second
    /// key, and every other value read no note.
    #[test]
    fn ron_rows_carry_their_format_notes() {
        let rows = ron_rows(FORMATS_RON);
        let expanded = HashSet::from([".panels.Island", ".panels.Overlay"].map(String::from));

        assert_eq!(
            noted(tree_rows(&rows, &[], &HashSet::new(), &expanded, 1)),
            [
                noted_row("name", None),
                noted_row("panels", None),
                noted_row("Island", Some("key is an enum variant")),
                noted_row("radius", None),
                noted_row("shadow", Some("unit variant")),
                noted_row("Overlay", None),
                noted_row("radius", None),
                noted_row("shadow", Some("tuple variant")),
                noted_row("accent", None),
                noted_row("gutter", None),
                noted_row("dim", None),
            ],
        );
    }

    /// A map's first key that is a bare name reads as a variant, one that
    /// opens with `_` too, and a variant under it joins both notes with
    /// ` · `. A quoted key, a bool key, and a struct's first field read no
    /// key note, and a raw string reads its type note.
    #[test]
    fn ron_format_notes_join_and_pass_over_other_keys() {
        let text = "(units: {Tucked: Tucked, Drop: Tucked}, under: {_Hidden: 1}, \
                    named: {\"a\": Tucked}, flags: {true: r\"a\"})";
        let none = HashSet::new();

        assert_eq!(
            noted(tree_rows(&ron_rows(text), &[], &none, &none, 1)),
            [
                noted_row("units", None),
                noted_row("Tucked", Some("key is an enum variant \u{b7} unit variant")),
                noted_row("Drop", Some("unit variant")),
                noted_row("under", None),
                noted_row("_Hidden", Some("key is an enum variant")),
                noted_row("named", None),
                noted_row("a", Some("unit variant")),
                noted_row("flags", None),
                noted_row("true", Some("raw string: quotes inside, no escapes")),
            ],
        );
    }

    /// A map's first key that is a variant says so, whatever its name or its
    /// payload. Many literals start as a variant's name does.
    #[test]
    fn a_ron_key_is_noted_for_a_variant_alone() {
        let none = HashSet::new();
        let keys = [
            "Tucked",
            "r#type",
            "Drop(1, 2)",
            "None",
            "true",
            "inff32",
            "inf..",
            "r\"a\"",
            "b\"a\"",
            "br\"a\"",
            "b'a'",
            "1",
            "(1, 2)",
        ];

        let variants: Vec<&str> = keys
            .into_iter()
            .filter(|key| {
                let rows = ron_rows(&format!("{{{key}: 1}}"));
                noted(tree_rows(&rows, &[], &none, &none, 1))[0].1.is_some()
            })
            .collect();
        assert_eq!(variants, ["Tucked", "r#type", "Drop(1, 2)", "None"]);
    }

    /// A struct with no name carries `struct`, the root's too, and `None` and
    /// a tuple variant `enum`. A unit, a list, and a map carry no tag.
    #[test]
    fn ron_rows_tag_options_plain_structs_and_variants() {
        let text = "(none: None, drop: Drop(1, 2), plain: (a: 1), unit: (), list: [1], \
                    map: {\"k\": 1})";
        let read: Vec<(String, Option<RowTag>)> = ron_tree(text, &[".plain", ".list", ".map"])
            .into_iter()
            .map(|row| (row.label, row.tag))
            .collect();
        let row = |label: &str, tag: Option<RowTag>| (label.to_string(), tag);

        assert_eq!(
            (root_row(&ron_rows(text)).and_then(|root| root.tag), read),
            (
                Some(RowTag::Struct),
                vec![
                    row("none", Some(RowTag::Enum)),
                    row("drop", Some(RowTag::Enum)),
                    row("plain", Some(RowTag::Struct)),
                    row("unit", None),
                    row("list", None),
                    row("map", None),
                ],
            ),
        );
    }

    /// A RON variant spells its name apart from its payload's parentheses, and
    /// a tuple its parentheses and commas apart from its elements, each part
    /// in its ink. A string, a number, and an open row carry no span.
    #[test]
    fn a_variant_and_a_tuple_spell_their_parts_in_inks() {
        let expanded = HashSet::from([".panels.Island", ".panels.Overlay"].map(String::from));
        let rows = tree_rows(&ron_rows(FORMATS_RON), &[], &HashSet::new(), &expanded, 1);

        assert_eq!(
            inked(rows),
            [
                inked_row("\"ermine_night\"", &[]),
                inked_row("", &[]),
                inked_row("", &[]),
                inked_row("2", &[]),
                inked_row("Tucked", &[(6, Ink::Name)]),
                inked_row("", &[]),
                inked_row("2", &[]),
                inked_row(
                    "Drop(14, 32)",
                    &[
                        (4, Ink::Name),
                        (5, Ink::Punct),
                        (7, Ink::Number),
                        (9, Ink::Punct),
                        (11, Ink::Number),
                        (12, Ink::Punct),
                    ],
                ),
                inked_row(
                    "Some(\"#7fb0ff\")",
                    &[
                        (4, Ink::Name),
                        (5, Ink::Punct),
                        (14, Ink::String),
                        (15, Ink::Punct),
                    ],
                ),
                inked_row(
                    "(3, 3)",
                    &[
                        (1, Ink::Punct),
                        (2, Ink::Number),
                        (4, Ink::Punct),
                        (5, Ink::Number),
                        (6, Ink::Punct),
                    ],
                ),
                inked_row("0.36", &[]),
            ],
        );
    }

    /// A closed struct reads its ellipsis in punctuation, `None` its name, and
    /// a tuple of four its count of the rest in punctuation. A variant reads a
    /// list it holds as an ellipsis in brackets, and a bool reads plain. A
    /// plain list and a map carry no span, though `None` in a list reads its
    /// name.
    #[test]
    fn structs_options_and_held_values_spell_in_inks() {
        let text = "(none: None, panel: Panel(radius: 1), quad: (1, 2, 3, 4), \
                    shade: Drop(14, [1]), pair: (true, 1), list: [None, 1], map: {\"k\": 1})";
        let rows = ron_tree(text, &[".panel", ".shade", ".list", ".map"]);

        assert_eq!(
            inked(rows),
            [
                inked_row("None", &[(4, Ink::Name)]),
                inked_row("(\u{2026})", &[(5, Ink::Punct)]),
                inked_row(
                    "(1, 2, 3, +1)",
                    &[
                        (1, Ink::Punct),
                        (2, Ink::Number),
                        (4, Ink::Punct),
                        (5, Ink::Number),
                        (7, Ink::Punct),
                        (8, Ink::Number),
                        (12, Ink::Punct),
                        (13, Ink::Punct),
                    ],
                ),
                inked_row(
                    "Drop(14, [\u{2026}])",
                    &[
                        (4, Ink::Name),
                        (5, Ink::Punct),
                        (7, Ink::Number),
                        (9, Ink::Punct),
                        (14, Ink::Punct),
                        (15, Ink::Punct),
                    ],
                ),
                inked_row(
                    "(true, 1)",
                    &[
                        (1, Ink::Punct),
                        (5, Ink::Plain),
                        (7, Ink::Punct),
                        (8, Ink::Number),
                        (9, Ink::Punct),
                    ],
                ),
                inked_row("[None, 1]", &[]),
                inked_row("{\u{2026}}", &[]),
            ],
        );
    }

    /// A leaf row reads the comments that end its line, and a block comment
    /// over several lines reads on one line with a space for each run of line
    /// breaks. A closed struct reads none though its line ends in one, and a
    /// leaf whose line ends in none reads none.
    #[test]
    fn a_ron_line_comment_reads_on_its_leaf_row() {
        let text = "Theme(dim: 0.36, // quiet\n    name: \"a\",\n    \
                    pad: (1, 2), /* two\n\n       lines */\n    \
                    panel: Panel(radius: 1), // struct\n)";

        assert_eq!(
            commented(ron_tree(text, &[".panel"])),
            [
                commented_row("dim", Some("// quiet")),
                commented_row("name", None),
                commented_row("pad", Some("/* two lines */")),
                commented_row("panel", None),
            ],
        );
    }

    /// A JSONC field and a list's element read the `//` comment that ends
    /// their line, without the lines that it goes on over. An open list and its
    /// last element, whose line ends in its closer, read none.
    #[test]
    fn a_jsonc_line_comment_reads_on_its_leaf_row() {
        let text = "{\"a\": 1, // one\n    // more\n \"b\": [2, // two\n 3]}";
        let rows = scan(json::read(
            "settings.jsonc",
            Arc::from(text),
            Dialect::Jsonc,
        ));
        let none = HashSet::new();

        assert_eq!(
            commented(tree_rows(&rows, &[], &none, &none, 1)),
            [
                commented_row("a", Some("// one")),
                commented_row("b", None),
                commented_row("[0]", Some("// two")),
                commented_row("[1]", None),
            ],
        );
    }

    /// `None` reads `Option` and `()` itself, a list its count with its
    /// thousands grouped, an int the first type that holds it, a fraction
    /// `f64` where an `f32` would print other digits, and a unit variant and a
    /// struct with no name nothing.
    #[test]
    fn ron_rows_read_options_units_lists_and_widths() {
        let text = format!(
            "(none: None, unit: (), list: [{}], neg: -1, wide: 300, \
             real: 0.1234567891, flag: true, key: 'q', magic: b\"RIFF\", band: 0..5, \
             tucked: Tucked, plain: (a: 1))",
            ["0"; 1000].join(", "),
        );
        let read: Vec<(String, String)> = ron_tree(&text, &[".list", ".plain"])
            .into_iter()
            .map(|row| (row.label, row.kind))
            .collect();
        let row = |label: &str, kind: &str| (label.to_string(), kind.to_string());

        assert_eq!(
            read,
            [
                row("none", "Option"),
                row("unit", "()"),
                row("list", "list \u{b7} 1,000"),
                row("neg", "i8"),
                row("wide", "u16"),
                row("real", "f64"),
                row("flag", "bool"),
                row("key", "char"),
                row("magic", "bytes"),
                row("band", "range"),
                row("tucked", ""),
                row("plain", ""),
            ],
        );
    }

    #[test]
    fn a_closed_struct_reads_an_ellipsis_in_parentheses() {
        let panel = ron_tree(THEME, &[".panel"])
            .into_iter()
            .find(|row| row.path == ".panel")
            .map(|row| (row.expandable, row.expanded, row.value));

        assert_eq!(panel, Some((true, false, "(\u{2026})".to_string())));
    }

    /// A struct with no name reads as a named one does, and a struct under two
    /// tags opens and reads as the struct does. A tuple variant that holds a
    /// struct opens over its elements, and a unit variant in a tuple is a
    /// plain value.
    #[test]
    fn structs_and_tuples_read_alike_under_any_tags() {
        let read: Vec<String> = ron_tree(
            "T(plain: (radius: 1), pair: (Tucked, 1), wrapped: Some(Panel(radius: 1)), \
             shade: Drop(14, Panel(radius: 1)))",
            &[".plain", ".wrapped"],
        )
        .iter()
        .map(marked)
        .collect();

        assert_eq!(
            read,
            [
                "+ plain | (\u{2026}) | .plain",
                "pair | (Tucked, 1) | .pair",
                "+ wrapped | (\u{2026}) | .wrapped",
                "- shade |  | .shade",
                "[0] | 14 | .shade[0]",
                "+ [1] | (\u{2026}) | .shade[1]",
            ],
        );
    }

    /// A document whose one record is its root object is the tree's root row,
    /// typed as the object, and the object's fields are the rows at depth 0,
    /// at paths from the root and each read by its Path Column. A limit of no
    /// records walks none of them.
    #[test]
    fn a_lone_root_record_is_the_tree_root() {
        let rows = json_rows(r#"{"a": 1, "b": {"c": 2}}"#);
        let none = HashSet::new();
        let read: Vec<String> = tree_rows(&rows, &columns(&rows), &none, &none, 1)
            .iter()
            .map(brief)
            .collect();

        assert_eq!(
            (
                tree_root(&rows),
                root_row(&rows),
                read,
                tree_rows(&rows, &[], &none, &none, 0)
            ),
            (
                TreeRoot::Record,
                Some(root("object \u{b7} 2 keys", Kind::Record)),
                [
                    "0 0   a | number | 1 | .a Some(0)",
                    "0 0 - b | object \u{b7} 1 key |  | .b None",
                    "0 1   c | number | 2 | .b.c Some(1)",
                ]
                .map(String::from)
                .to_vec(),
                Vec::new(),
            ),
        );
    }

    /// A lone record that opens on nothing, an empty object or a scalar, keeps
    /// its `[0]` row under an array root, where its value still reads.
    #[test]
    fn a_lone_record_that_opens_on_nothing_keeps_its_row() {
        let read = |text: &str| {
            let rows = json_rows(text);
            let none = HashSet::new();
            let tree: Vec<String> = tree_rows(&rows, &[], &none, &none, 1)
                .iter()
                .map(brief)
                .collect();
            (tree_root(&rows), tree)
        };

        assert_eq!(
            [read("{}"), read("5")],
            [
                "0 0   [0] | object \u{b7} 0 keys | {} | [0] None",
                "0 0   [0] | number | 5 | [0] None",
            ]
            .map(|row| (TreeRoot::List, vec![row.to_string()])),
        );
    }

    /// Only a result of the one row a lone record gives roots the tree at the
    /// record. A result of more rows, as a query that repeats the record, and
    /// a row holding the root of a document of many records keep their array
    /// root, so the tree loses no row of the result.
    #[test]
    fn only_a_lone_record_of_its_document_roots_the_tree() {
        let lone = json_rows(r#"{"a": 1}"#);
        let twice = [lone[0].clone(), lone[0].clone()];
        let doc = json::read("orders.json", Arc::from(ORDERS), Dialect::Json);
        let whole = [Row {
            value: Value::Node(doc.root()),
            origin: Some(doc.root()),
            depth: None,
            parent: None,
            elements: Vec::new(),
            matches: Vec::new(),
            behind: None,
        }];

        assert_eq!(
            [tree_root(&lone), tree_root(&twice), tree_root(&whole)],
            [TreeRoot::Record, TreeRoot::List, TreeRoot::List],
        );
    }

    /// A root array's records keep their `[n]` rows under a root row typed as
    /// an array of them, its count's thousands grouped.
    #[test]
    fn a_root_array_keeps_its_record_rows() {
        let rows = json_rows(ORDERS);
        let many = json_rows(&format!("[{}]", vec!["1"; 1200].join(",")));

        assert_eq!(
            (
                tree_root(&rows),
                root_row(&rows),
                orders_tree(&[], &[], 3)[0].as_str(),
                root_row(&many).map(|row| row.kind),
            ),
            (
                TreeRoot::List,
                Some(root("array \u{b7} 3", Kind::List)),
                "0 0 - [0] | object \u{b7} 6 keys |  | [0] None",
                Some("array \u{b7} 1,200".to_string()),
            ),
        );
    }

    /// A RON struct at a document's root is the root row, typed by its name
    /// and tagged a struct, and its fields are the rows at depth 0.
    #[test]
    fn a_ron_struct_is_the_root_row() {
        let text = "Theme(name: \"a\", dim: 0.5)";
        let read: Vec<(String, String)> = ron_tree(text, &[])
            .into_iter()
            .map(|row| (row.label, row.path))
            .collect();

        assert_eq!(
            (root_row(&ron_rows(text)), read),
            (
                Some(TreeRow {
                    tag: Some(RowTag::Struct),
                    ..root("Theme", Kind::Tagged)
                }),
                [("name", ".name"), ("dim", ".dim")]
                    .map(|(label, path)| (label.to_string(), path.to_string()))
                    .to_vec(),
            ),
        );
    }

    /// A RON list at a document's root is its one record, so the root row is
    /// the list and its elements are the rows at depth 0, read by no Path
    /// Column.
    #[test]
    fn a_lone_root_list_opens_on_its_elements() {
        let rows = ron_rows("[1, (a: 2)]");
        let none = HashSet::new();
        let read: Vec<String> = tree_rows(&rows, &columns(&rows), &none, &none, 1)
            .iter()
            .map(brief)
            .collect();

        assert_eq!(
            (root_row(&rows), read),
            (
                Some(root("list \u{b7} 2", Kind::List)),
                [
                    "0 0   [0] | u8 | 1 | [0] None",
                    "0 0 - [1] |  |  | [1] None",
                    "0 1   a | u8 | 2 | [1].a None",
                ]
                .map(String::from)
                .to_vec(),
            ),
        );
    }

    /// [`tree_child`] steps into a tuple variant's elements through its tag
    /// and into a record's fields, and a place past the last steps to none.
    #[test]
    fn tree_child_steps_to_the_values_a_row_opens_on() {
        let shade = ron_rows("Drop(14, Panel(radius: 1))").remove(0).value;
        let record = json_rows(r#"{"a": 1, "b": 2}"#).remove(0).value;
        let text = |value: Option<Value>| value.map(|value| cell_text(&value, false));

        assert_eq!(
            [
                text(tree_child(&shade, 0)),
                text(tree_child(&shade, 2)),
                text(tree_child(&record, 1)),
                text(tree_child(&record, 2)),
            ],
            [Some("14".to_string()), None, Some("2".to_string()), None],
        );
    }

    /// A key some rows lack notes how many hold it, and a value of another type
    /// than its column's usual one notes both types, with counts grouped by
    /// thousands. A null notes no type, and neither does an int in a column of
    /// a decimal and a float.
    #[test]
    fn schema_notes_name_partial_keys_and_stray_types() {
        let rows = json_rows(ORDERS);
        let orders = columns(&rows);
        let mixed =
            json_rows(r#"[{"x": 1.5, "v": "a"}, {"x": 2, "v": null}, {"x": 25e-1, "v": "b"}]"#);
        let mixed_columns = columns(&mixed);
        let note = |rows: &[Row], columns: &[Column], row: usize, column: usize| {
            let value = cell(&rows[row], &columns[column]).expect("a present cell");
            schema_note(&columns[column], &value, rows.len())
        };
        let counted = |cells: &[(Option<Value>, usize)]| {
            let mut kinds = KindCounts::default();
            for (value, count) in cells {
                (0..*count).for_each(|_| kinds.add(value.as_ref()));
            }
            Column {
                name: "k".to_string(),
                path: vec![Arc::from("k")],
                kinds,
            }
        };
        let word = Value::Str(Arc::from("w"));
        let partial = counted(&[(Some(word.clone()), 1_034), (None, 118_966)]);
        let stray = counted(&[(Some(Value::Int(1)), 1_500), (Some(word.clone()), 1)]);
        let nulls = counted(&[(Some(Value::Null), 2), (Some(Value::Int(1)), 1)]);
        let drop = Value::Tagged(Arc::new(Tagged {
            tag: Arc::from("Drop"),
            payload: None,
        }));

        assert_eq!(
            [
                note(&rows, &orders, 0, 5),
                note(&rows, &orders, 2, 5),
                note(&rows, &orders, 1, 6),
                note(&rows, &orders, 0, 6),
                note(&rows, &orders, 0, 0),
                note(&mixed, &mixed_columns, 1, 0),
                note(&mixed, &mixed_columns, 1, 1),
                schema_note(&partial, &word, 120_000),
                schema_note(&stray, &word, 1_501),
                schema_note(&stray, &drop, 1_501),
                schema_note(&nulls, &Value::Int(1), 3),
            ],
            [
                Some("only in 2 of 3".to_string()),
                Some("only in 2 of 3".to_string()),
                Some("type: string here, number in 2 others".to_string()),
                None,
                None,
                None,
                None,
                Some("only in 1,034 of 120,000".to_string()),
                Some("type: string here, number in 1,500 others".to_string()),
                Some("type: Drop here, number in 1,500 others".to_string()),
                None,
            ],
        );
    }

    /// The profile counts a key per Path Column and warns of each column that
    /// some rows lack, though not all, or whose values are of more than one
    /// type, where nulls count as no type and the kinds of a number as one.
    #[test]
    fn the_profile_counts_keys_and_warnings() {
        let orders = json_rows(ORDERS);
        let numbers =
            json_rows(r#"[{"x": 1, "n": null}, {"x": 1.5, "n": 2}, {"x": 5e-1, "n": 3}]"#);
        let mut absent = header_columns(&[vec![Arc::from("gone")]]);
        (0..2).for_each(|_| absent[0].kinds.add(None));

        assert_eq!(
            [
                profile(&columns(&orders), orders.len()),
                profile(&columns(&numbers), numbers.len()),
                profile(&absent, 2),
            ],
            [
                Profile {
                    keys: 7,
                    warnings: 2
                },
                Profile {
                    keys: 2,
                    warnings: 0
                },
                Profile {
                    keys: 1,
                    warnings: 0
                },
            ],
        );
    }

    /// Only the first `limit` result rows are walked.
    #[test]
    fn the_limit_stops_the_walk() {
        let lengths = [0, 1, 9].map(|limit| orders_tree(&[], &[], limit).len());

        assert_eq!(
            (lengths, orders_tree(&[], &[], 1).pop()),
            (
                [0, 7, 20],
                Some("0 1   total | number | 52.00 | [0].total Some(6)".to_string())
            ),
        );
    }

    /// A record of three fields shows two, each after its name, then an
    /// ellipsis before its closing brace.
    #[test]
    fn a_record_previews_its_first_two_fields() {
        assert_eq!(
            preview(&rue(), 40, chars),
            runs(&[
                (Mark, "{"),
                (Key, "name"),
                (Mark, ": "),
                (Str, "\"Rue\""),
                (Mark, ", "),
                (Key, "tier"),
                (Mark, ": "),
                (Str, "\"gold\""),
                (Mark, ", \u{2026}}"),
            ]),
        );
    }

    /// A record of two fields shows both and closes with its brace alone.
    #[test]
    fn a_two_field_record_closes_with_no_ellipsis() {
        let item = record(vec![("sku", string("mat")), ("qty", Value::Int(1))]);

        assert_eq!(
            preview(&item, 40, chars),
            runs(&[
                (Mark, "{"),
                (Key, "sku"),
                (Mark, ": "),
                (Str, "\"mat\""),
                (Mark, ", "),
                (Key, "qty"),
                (Mark, ": "),
                (Number, "1"),
                (Mark, "}"),
            ]),
        );
    }

    /// A list of five strings shows three, then counts the two left out, and a
    /// list of three shows all three with no count.
    #[test]
    fn a_list_previews_three_elements_and_counts_the_rest() {
        let five = list(["a", "b", "c", "d", "e"].map(string).into());
        let three = list(["a", "b", "c"].map(string).into());
        let shown = runs(&[
            (Mark, "["),
            (Str, "\"a\""),
            (Mark, ", "),
            (Str, "\"b\""),
            (Mark, ", "),
            (Str, "\"c\""),
        ]);
        let ending = |mark| [shown.clone(), runs(&[(Mark, mark)])].concat();

        assert_eq!(
            (preview(&five, 40, chars), preview(&three, 40, chars)),
            (ending(", +2]"), ending("]")),
        );
    }

    /// A record inside a list reads as an ellipsis in braces, and the marks
    /// around it touch, so the list is one run.
    #[test]
    fn a_list_of_records_previews_each_as_braces() {
        assert_eq!(
            preview(&list(vec![rue(), rue()]), 40, chars),
            runs(&[(Mark, "[{\u{2026}}, {\u{2026}}]")]),
        );
    }

    /// A record read from a JSON document keeps the document's own text, as a
    /// DuckDB JSON cell stores it.
    #[test]
    fn a_document_record_previews_as_stored() {
        let rows = json_rows(r#"[{"meta": {"source":"web","coupon":null}}]"#);
        let meta = rows[0].value.field("meta").expect("the row holds meta");

        assert_eq!(
            preview(&meta, 40, chars),
            runs(&[(Stored, r#"{"source":"web","coupon":null}"#)]),
        );
    }

    /// A preview wider than its width, by as little as one char, keeps one
    /// char less than the width, the cut run keeping its role, and ends in an
    /// ellipsis. A preview exactly its width stays whole, and a width of 0
    /// gives no run.
    #[test]
    fn a_preview_past_its_width_ends_in_an_ellipsis() {
        let cut = runs(&[
            (Mark, "{"),
            (Key, "name"),
            (Mark, ": "),
            (Str, "\"Rue"),
            (Mark, "\u{2026}"),
        ]);
        let exact = preview(&string("abc"), 5, chars);
        let past = preview(&string("abcd"), 5, chars);

        assert_eq!(
            (
                preview(&rue(), 12, chars),
                exact,
                past,
                preview(&rue(), 0, chars)
            ),
            (
                cut,
                runs(&[(Str, "\"abc\"")]),
                runs(&[(Str, "\"abc"), (Mark, "\u{2026}")]),
                Vec::new()
            ),
        );
    }

    /// A wide char that misses the last cell of the width leaves a cell over,
    /// and the preview still ends in an ellipsis inside the width.
    #[test]
    fn a_wide_char_past_the_width_ends_the_preview_in_an_ellipsis() {
        assert_eq!(
            preview(&string("\u{6771}\u{4eac}\u{6771}"), 6, cells),
            runs(&[(Str, "\"\u{6771}\u{4eac}"), (Mark, "\u{2026}")]),
        );
    }

    /// A cut preview takes no char past its cut, not even a zero-width one
    /// that the room left over would hold.
    #[test]
    fn a_cut_preview_takes_no_zero_width_char_past_its_cut() {
        let fields = record(vec![("a", Value::Int(1)), ("\u{301}b", Value::Int(2))]);

        assert_eq!(
            preview(&fields, 7, cells),
            runs(&[
                (Mark, "{"),
                (Key, "a"),
                (Mark, ": "),
                (Number, "1"),
                (Mark, ",\u{2026}")
            ]),
        );
    }

    /// A scalar is one run whose role is its kind, a string in its double
    /// quotes.
    #[test]
    fn a_scalar_previews_as_one_run_of_its_kind() {
        let date = Value::Temporal(Temporal::parse("2026-10-13").expect("a date"));
        let scalars = [
            Value::Null,
            Value::Bool(true),
            Value::Int(3),
            string("a"),
            date,
        ];

        assert_eq!(
            scalars.map(|value| preview(&value, 20, chars)),
            [
                runs(&[(Null, "null")]),
                runs(&[(Bool, "true")]),
                runs(&[(Number, "3")]),
                runs(&[(Str, "\"a\"")]),
                runs(&[(Date, "2026-10-13")]),
            ],
        );
    }

    /// The node of the JSON `text` whose [`NodeRef::path`] is `path`.
    fn json_node(text: &str, path: &str) -> NodeRef {
        path_node(json::read("t.json", Arc::from(text), Dialect::Json), path)
    }

    /// The node of the RON `text` whose [`NodeRef::path`] is `path`, a tagged
    /// node rather than its payload.
    fn ron_node(text: &str, path: &str) -> NodeRef {
        path_node(ron::read("t.ron", Arc::from(text)), path)
    }

    /// The node of `doc` whose [`NodeRef::path`] is `path`.
    fn path_node(doc: Arc<Doc>, path: &str) -> NodeRef {
        let mut stack = vec![doc.root()];
        iter::from_fn(|| {
            let node = stack.pop()?;
            stack.extend(node.children());
            Some(node)
        })
        .find(|node| node.path() == path)
        .expect("a node at the path")
    }

    fn size_notes(nodes: &[(&str, &str)]) -> Vec<Option<String>> {
        nodes
            .iter()
            .map(|(text, path)| size_note(&json_node(text, path)))
            .collect()
    }

    /// The root reads its type before its count, a root list of records
    /// counting objects, and a default record reads its path before its
    /// count. Other containers count items and keys, one in the singular,
    /// none as empty, and thousands with commas. A root object of records
    /// counts keys, and an empty root list reads empty.
    #[test]
    fn sizes_read_as_the_boards_write_them() {
        let empties = r#"{"a": [], "b": {}}"#;
        let ones = r#"[{"a": [1], "b": {"c": 2}}]"#;
        let numbers = format!("[{}]", vec!["1"; 1200].join(", "));

        assert_eq!(
            size_notes(&[
                (ORDERS, "$"),
                (ORDERS, "$[0]"),
                (ORDERS, "$[0].items"),
                (ORDERS, "$[0].customer"),
                (empties, "$.a"),
                (empties, "$.b"),
                (numbers.as_str(), "$"),
                (ones, "$"),
                (ones, "$[0].a"),
                (ones, "$[0].b"),
                (ones, "$[0].a[0]"),
                (CI, "$"),
                ("[]", "$"),
            ]),
            [
                Some("array \u{b7} 3 objects"),
                Some("$[0] \u{b7} 6 keys"),
                Some("2 items"),
                Some("2 keys"),
                Some("empty array"),
                Some("empty object"),
                Some("array \u{b7} 1,200 items"),
                Some("array \u{b7} 1 object"),
                Some("1 item"),
                Some("1 key"),
                None,
                Some("object \u{b7} 2 keys"),
                Some("array \u{b7} empty array"),
            ]
            .map(|note| note.map(String::from)),
        );
    }

    /// The board file spells `theme` in single quotes and `wrap` with none. A
    /// record counts the respelled keys of its own subtree, its own key
    /// included, with thousands grouped, and a list over such records counts
    /// none.
    #[test]
    fn a_recovered_file_counts_its_respelled_keys() {
        let lines = r#"[{"a": 1}, {b: {c: 2}}]"#;
        let bare = format!(
            "{{{}}}",
            (0..1000)
                .map(|key| format!("k{key}: 1"))
                .collect::<Vec<_>>()
                .join(", ")
        );

        assert_eq!(
            size_notes(&[
                (STOAT_JSON, "$"),
                (lines, "$"),
                (lines, "$[0]"),
                (lines, "$[1]"),
                (lines, "$[1].b"),
                (bare.as_str(), "$"),
            ]),
            [
                "object \u{b7} 7 keys (2 recovered)",
                "array \u{b7} 2 objects",
                "$[0] \u{b7} 1 key",
                "$[1] \u{b7} 1 key (2 recovered)",
                "1 key (2 recovered)",
                "object \u{b7} 1,000 keys (1,000 recovered)",
            ]
            .map(|note| Some(note.to_string())),
        );
    }

    /// An integer past 2^53 on either side is flagged and keeps its digits,
    /// one too long for a decimal included. 2^53 itself, a float, a small
    /// integer, and `Infinity` are not.
    #[test]
    fn a_large_integer_is_flagged_and_kept_as_typed() {
        let text = r#"{"big": 18446744073709551615, "low": -9007199254740993,
            "long": 123456789012345678901234567890123, "edge": 9007199254740992,
            "mole": 6.022e23, "small": -42, "endless": Infinity}"#;
        let note = Some("above 2^53: shown as typed, never rounded");

        assert_eq!(
            (
                ["big", "low", "long", "edge", "mole", "small", "endless"]
                    .map(|key| number_note(&json_node(text, &format!("$.{key}")))),
                json_node(text, "$.big").text().to_string(),
            ),
            (
                [note, note, note, None, None, None, None],
                "18446744073709551615".to_string()
            ),
        );
    }

    /// The nodes of the board's theme read the notes of their Rust types, and
    /// a plain number reads none.
    #[test]
    fn ron_nodes_read_their_type_notes() {
        assert_eq!(
            [
                "$",
                "$.panels",
                "$.accent",
                "$.gutter",
                "$.banner",
                "$.panels.Island.shadow",
                "$.panels.Overlay.shadow",
                "$.dim",
            ]
            .map(|path| type_note(&ron_node(THEME_RON, path))),
            [
                Some("struct Theme \u{b7} 6 fields"),
                Some("map \u{b7} 2"),
                Some("Option::Some"),
                Some("tuple (u8, u8)"),
                Some("raw string: quotes inside, no escapes"),
                Some("unit variant"),
                Some("tuple variant"),
                None,
            ]
            .map(|note| note.map(String::from)),
        );
    }

    /// A struct with no name counts its fields, and the fields or values of a
    /// named struct or variant read no note, though the value of `Some` does.
    /// A tuple's elements read as the smallest Rust types that hold them, a
    /// list groups its count's thousands, and a JSON node reads no note.
    #[test]
    fn ron_type_notes_follow_the_values() {
        let text = "(named: Panel(a: 1), drop: Drop(1, 2), some: Some((b: 2)), bare: Some, \
                    none: None, list: [1, 2, 3], ints: (255, 256, 65536, 4294967296, -128, \
                    -129, -32769, -2147483649), rest: (0.5, 0.123456789, 5e-1, 2., true, 'c', \
                    \"s\", b\"c\", 0..5, None, 9223372036854775808))";
        let at = |path: &str| ron_node(text, path);
        let payload = |path: &str| at(path).payload().expect("a payload");
        let long = format!("[{}]", vec!["1"; 1000].join(", "));

        assert_eq!(
            [
                at("$"),
                at("$.named"),
                payload("$.named"),
                payload("$.drop"),
                payload("$.some"),
                at("$.bare"),
                at("$.none"),
                at("$.list"),
                at("$.ints"),
                at("$.rest"),
                ron_node(&long, "$"),
                json_node(r#"{"a": 1}"#, "$"),
            ]
            .map(|node| type_note(&node)),
            [
                Some("struct \u{b7} 8 fields"),
                Some("struct Panel \u{b7} 1 field"),
                None,
                None,
                Some("struct \u{b7} 1 field"),
                Some("unit variant"),
                Some("Option::None"),
                Some("list \u{b7} 3"),
                Some("tuple (u8, u16, u32, u64, i8, i16, i32, i64)"),
                Some("tuple (f32, f64, f32, f32, bool, char, String, _, _, _, _)"),
                Some("list \u{b7} 1,000"),
                None,
            ]
            .map(|note| note.map(String::from)),
        );
    }

    fn notes_of(text: &str) -> Vec<(String, String)> {
        notes_in(&json::read("t.json", Arc::from(text), Dialect::Json))
    }

    fn notes_in(doc: &Arc<Doc>) -> Vec<(String, String)> {
        doc_notes(doc)
            .into_iter()
            .map(|note| {
                let node = doc.get(note.node).expect("a noted node");
                (node.path(), note.text)
            })
            .collect()
    }

    fn pairs(notes: &[(&str, &str)]) -> Vec<(String, String)> {
        notes
            .iter()
            .map(|(path, text)| (path.to_string(), text.to_string()))
            .collect()
    }

    /// A cell's note sits on the cell's node, with no `type: ` before a note
    /// of its type, and a record that lacks the key holds no note.
    #[test]
    fn doc_notes_place_each_note_on_its_node() {
        assert_eq!(
            notes_of(ORDERS),
            pairs(&[
                ("$[0].coupon", "only in 2 of 3"),
                ("$[1].total", "string here, number in 2 others"),
                ("$[2].coupon", "only in 2 of 3"),
            ]),
        );
    }

    /// A list whose elements that are not null are of more than one type reads
    /// `mixed types`. Nulls and the kinds of a number make no second type.
    #[test]
    fn a_list_of_many_types_is_flagged() {
        assert_eq!(
            [
                r#"{"mixed": [1, "two", null, true]}"#,
                "[1, null, 2]",
                "[1, 2.5, 5e-1]"
            ]
            .map(notes_of),
            [pairs(&[("$.mixed", "mixed types")]), Vec::new(), Vec::new()],
        );
    }

    /// Each place of a tuple has a type of its own, and the elements of a RON
    /// list share one.
    #[test]
    fn a_tuple_of_many_types_reads_no_note() {
        let text = r#"(pair: (1, "x"), bind: Bind("q", 3), list: [1, "x"])"#;
        let doc = ron::read("t.ron", Arc::from(text));
        assert_eq!(notes_in(&doc), pairs(&[("$.list", "mixed types")]));
    }

    /// Notes come in the order of their nodes in the text, and a node's cell
    /// note comes before its note as a list or a number.
    #[test]
    fn notes_sort_by_their_nodes() {
        let text = r#"[{"id": 9007199254740993}, {"name": "x"}, {"id": 1, "tags": [1, "a"]}]"#;

        assert_eq!(
            notes_of(text),
            pairs(&[
                ("$[0].id", "only in 2 of 3"),
                ("$[0].id", "above 2^53: shown as typed, never rounded"),
                ("$[1].name", "only in 1 of 3"),
                ("$[2].id", "only in 2 of 3"),
                ("$[2].tags", "only in 1 of 3"),
                ("$[2].tags", "mixed types"),
            ]),
        );
    }
}
