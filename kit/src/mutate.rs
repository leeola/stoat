//! The edits a mutation step makes to the text of the file its records came
//! from.
//!
//! A mutation never prints a file anew. Each write replaces the bytes of one
//! value, or adds keys to one record in the style of its last entry, so
//! comments, key order, quoting, indentation, and the spelling of every
//! untouched number stay as they were.

use crate::{
    diag::{Code, Diagnostic},
    doc::{
        Doc, Form, Format, NodeId, NodeRef, csv, json, ron,
        token::{self, TokenKind},
    },
    edit::TextEdit,
    eval::{self, Notes},
    plan::SetField,
    shape,
    source::{Element, Row},
    span::Span,
    style,
    value::{Kind, Record, Scalar, Value},
};
use forms::{Forms, Like};
use std::{
    cell::LazyCell,
    cmp::Reverse,
    collections::{HashMap, HashSet},
    fmt::{self, Write as _},
    iter,
    ops::Range,
    sync::Arc,
};

mod forms;

/// A change to one value of a file, or the keys it adds to one record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Write {
    /// The value written over, or the record that gains keys.
    pub node: NodeId,
    /// The path of `node`, as [`NodeRef::path`] gives it.
    pub path: String,
    /// The record the step's row came from, which holds the value.
    pub record: NodeId,
    /// The value's text before the write, or `None` for a value the write
    /// adds.
    pub was: Option<String>,
    /// How many values the write changes or adds.
    ///
    /// One that a field gives whole counts once, also a record or a list. A record
    /// that the write adds only to hold the values of longer paths does not count.
    pub values: usize,
    /// The edits that make the change, in range order.
    pub edits: Vec<TextEdit>,
}

/// A record that the selection of a mutation holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selected {
    pub node: NodeId,
    /// The path of the record, as [`NodeRef::path`] gives it, by which
    /// [`WriteSet::recheck`] finds the record in a later run of the query.
    pub path: String,
    /// The line the record starts on, from 1, which a refusal reports.
    pub line: u32,
}

/// What one run of a mutation would change in the text of one file.
///
/// It holds a write for each value that changes and for each record that
/// gains keys, and the run applies none of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteSet {
    /// The name of the file the writes are for.
    pub source: Arc<str>,
    /// The revision of the document the rows came from, or 0 for a set that no
    /// row reached.
    ///
    /// The ranges of the edits hold in the text of that revision alone, which a
    /// caller checks before it applies them.
    pub revision: u64,
    /// The records the step's rows came from, each once, in the order the rows
    /// reached the step. One that no write changes is there too.
    pub records: Vec<Selected>,
    /// The writes, in the order their rows reached the step.
    pub writes: Vec<Write>,
}

impl WriteSet {
    /// The `E-stale` at `step` that refuses this preview once `fresh`, the set of a
    /// later run of the query, holds another selection.
    ///
    /// The preview holds, and the answer is `None`, while both runs select the same
    /// records and write to the same paths of each over the same old texts. An edit
    /// elsewhere in the file changes neither.
    ///
    /// A record is known by its path alone. One that an edit moves to another place in
    /// its list counts as another record, and the one that takes its place as the same.
    ///
    /// The texts that the writes give are not compared. Those of `fresh` can differ where
    /// an edit changed a field that the mutation only reads. One that comes to equal the
    /// value in the file leaves `fresh` with no write there, which refuses the preview.
    ///
    /// The refusal tells the line of the first record that differs, as `fresh` read it. A
    /// record that `fresh` does not select has its line in the text of the preview.
    pub fn recheck(&self, fresh: &WriteSet, step: Span) -> Option<Diagnostic> {
        let (previewed, found) = (self.old_texts(), fresh.old_texts());
        let path = self
            .records
            .iter()
            .chain(&fresh.records)
            .map(|record| record.path.as_str())
            .find(|path| previewed.get(path) != found.get(path))?;
        let differs = fresh
            .records
            .iter()
            .chain(&self.records)
            .find(|record| record.path == path)?;

        Some(Diagnostic::new(
            Code::Stale,
            step,
            format!(
                "{} changed since the preview (line {} edited) \u{b7} nothing written",
                self.source, differs.line
            ),
        ))
    }

    /// The path and the old text of each write to a record, sorted, by the path of the
    /// record. A record that no write changes has none.
    fn old_texts(&self) -> HashMap<&str, Vec<(&str, Option<&str>)>> {
        let mut by_record: HashMap<NodeId, Vec<_>> = HashMap::new();
        for write in &self.writes {
            let text = (write.path.as_str(), write.was.as_deref());
            by_record.entry(write.record).or_default().push(text);
        }

        // Two records share a path where their holder has one key twice.
        let mut by_path: HashMap<&str, Vec<_>> = HashMap::new();
        for record in &self.records {
            let texts = by_record.remove(&record.node).unwrap_or_default();
            by_path.entry(&record.path).or_default().extend(texts);
        }
        for texts in by_path.values_mut() {
            texts.sort_unstable();
        }
        by_path
    }

    /// The edits of every write, in range order, which never overlap.
    ///
    /// Several edits can go in at one offset, where those of one write keep their
    /// order. A value with no text, the gap a reader leaves for a missing value,
    /// starts where the keys added after it do. A YAML mapping in block style
    /// takes each new key as an edit at its end, which can be the end of the one
    /// around it too. The edits of the inner node come first, as their text reads
    /// first.
    pub fn text_edits(&self) -> Vec<TextEdit> {
        let mut edits: Vec<(NodeId, &TextEdit)> = self
            .writes
            .iter()
            .flat_map(|write| write.edits.iter().map(|edit| (write.node, edit)))
            .collect();
        edits.sort_by_key(|(node, edit)| (edit.range.start, edit.range.end, Reverse(*node)));
        edits.into_iter().map(|(_, edit)| edit.clone()).collect()
    }
}

/// What a `set` gives a value that the file holds.
struct Given {
    value: Value,
    text: String,
    /// Whether the value stays as it is, by [`stays`].
    stays: bool,
    merges: Merges,
}

/// What a YAML merge key can read of a value, from the least to the most.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Merges {
    Nothing,
    /// A list of records, which a `<<` reads and which is no item of such a list.
    Records,
    Record,
}

impl Merges {
    fn of(value: &Value) -> Merges {
        let value = shape::held(value);
        let is_record = |value: &Value| shape::held(value).kind() == Kind::Record;
        match value.kind() {
            Kind::Record => Merges::Record,
            Kind::List if value.children().iter().all(is_record) => Merges::Records,
            _ => Merges::Nothing,
        }
    }
}

/// The keys a `set` adds to the records of a file.
#[derive(Default)]
struct Adds {
    /// The keys of each record that gains any, in the order the rows reach the
    /// records.
    records: Vec<Add>,
    /// The place of each such record in `records`.
    places: HashMap<NodeId, usize>,
}

/// The keys a `set` adds to one record of a file, which make one write.
struct Add {
    /// The record that gains the keys.
    parent: NodeRef,
    /// The place of the keys' write among the writes of the set.
    write: usize,
    /// The keys, in the order the rows reach them.
    entries: Vec<Entry>,
}

/// A key a `set` adds to a record.
struct Entry {
    key: Arc<str>,
    gain: Gain,
}

/// What a key that a record gains holds.
enum Gain {
    /// The value of a field whose path ends at the key.
    Value(Added),
    /// The keys that fields with longer paths give the record at the key, in the
    /// order the rows reach them.
    Keys(Vec<Entry>),
}

/// A value a `set` adds to a file.
struct Added {
    value: Value,
    /// The text that the record's new key would hold with this value alone, which
    /// another write of the value has to match.
    text: String,
    /// The entry of a YAML merge key that gives the record this value without the
    /// key, or `None` where the record lacks the value.
    merged: Option<NodeRef>,
}

impl Adds {
    /// Queues `added` as the value that `path` leads to from `parent`, which gains the
    /// first key of it. A value that comes again with the same text goes in once.
    ///
    /// Answers the keys from `parent` to the value that this write and a queued one
    /// clash over, or `None` when they clash over none. Two writes clash when they give
    /// one value two texts, and when one gives a value that holds the other's. The keys
    /// lead to the inner of those two.
    ///
    /// The first key of a record puts the write of all its keys, for a row that
    /// came from `record`, at the end of `writes`.
    fn push(
        &mut self,
        writes: &mut Vec<Write>,
        record: NodeId,
        parent: &NodeRef,
        path: &[Arc<str>],
        added: Added,
    ) -> Option<Vec<Arc<str>>> {
        let place = *self.places.entry(parent.id()).or_insert_with(|| {
            writes.push(Write {
                node: parent.id(),
                path: parent.path(),
                record,
                was: None,
                values: 0,
                edits: Vec::new(),
            });
            self.records.push(Add {
                parent: parent.clone(),
                write: writes.len() - 1,
                entries: Vec::new(),
            });
            self.records.len() - 1
        });
        self.records[place].push(path, added)
    }

    /// The keys that `record` gains, less those whose value it reads without them.
    fn gained(&self, record: NodeId) -> impl Iterator<Item = &str> {
        self.places
            .get(&record)
            .into_iter()
            .flat_map(|&place| &self.records[place].entries)
            .filter(|entry| entry.merged().is_none())
            .map(|entry| &*entry.key)
    }
}

impl Add {
    /// Queues `added` for this record, as [`Adds::push`] tells.
    fn push(&mut self, path: &[Arc<str>], added: Added) -> Option<Vec<Arc<str>>> {
        let (last, above) = path.split_last()?;

        let mut entries = &mut self.entries;
        for key in above {
            let known = entries.iter().position(|entry| entry.key == *key);
            let at = known.unwrap_or_else(|| {
                entries.push(Entry {
                    key: Arc::clone(key),
                    gain: Gain::Keys(Vec::new()),
                });
                entries.len() - 1
            });
            let Gain::Keys(keys) = &mut entries[at].gain else {
                return Some(path.to_vec());
            };
            entries = keys;
        }

        let Some(entry) = entries.iter_mut().find(|entry| entry.key == *last) else {
            entries.push(Entry {
                key: Arc::clone(last),
                gain: Gain::Value(added),
            });
            return None;
        };
        let Gain::Value(queued) = &mut entry.gain else {
            return Some([above, &entry.path()].concat());
        };

        // A merge brings in both entries of a record that holds one key twice, and a
        // loader reads the last. So neither tells what the record reads.
        queued.merged = None;
        (queued.text != added.text).then(|| path.to_vec())
    }

    /// The path of the first value the record gains when `written` covers the record,
    /// and so the value.
    fn overlapped(&self, written: &HashMap<NodeId, Given>) -> Option<String> {
        let entry = self.entries.first()?;
        covered(Some(self.parent.clone()), written).then(|| key_path(&self.parent, &entry.path()))
    }
}

impl Entry {
    /// The keys from this one down to the first value under it.
    fn path(&self) -> Vec<Arc<str>> {
        let down = iter::successors(Some(self), |entry| match &entry.gain {
            Gain::Value(_) => None,
            Gain::Keys(entries) => entries.first(),
        });
        down.map(|entry| Arc::clone(&entry.key)).collect()
    }

    /// The entry of a YAML merge key that gives the record the key's value without the
    /// key.
    fn merged(&self) -> Option<&NodeRef> {
        match &self.gain {
            Gain::Value(added) => added.merged.as_ref(),
            Gain::Keys(_) => None,
        }
    }
}

impl Gain {
    /// How many values the fields give at the key and below it.
    fn values(&self) -> usize {
        match self {
            Self::Value(_) => 1,
            Self::Keys(entries) => entries.iter().map(|entry| entry.gain.values()).sum(),
        }
    }

    /// The value at the key or below it, or `None` where there are several.
    fn lone(&self) -> Option<&Added> {
        match self {
            Self::Value(added) => Some(added),
            Self::Keys(entries) => match entries.as_slice() {
                [entry] => entry.gain.lone(),
                _ => None,
            },
        }
    }

    /// The value at the key, a record where fields give it keys.
    fn into_value(self) -> Value {
        match self {
            Self::Value(added) => added.value,
            Self::Keys(entries) => {
                let fields = entries
                    .into_iter()
                    .map(|entry| (entry.key, entry.gain.into_value()))
                    .collect();
                Value::Record(Arc::new(Record::new(fields)))
            },
        }
    }
}

/// `value` spelled as the text of a file in `format`, the text a write puts
/// in place of the value it replaces.
///
/// A value read from a file of the same format keeps its spelling, so
/// `59.00` stays `59.00` and a string keeps its escapes, unless the reader
/// had to guess at it. A value that a YAML alias or merge key brought in has its
/// spelling where the original stands. In JSON, a number read from any file keeps
/// its text when that text is a JSON number.
///
/// A list or a record keeps its spelling only where it stands in brackets of its
/// own. A row and the root of a table, the root of an NDJSON file, and a YAML block
/// have none, so their text is no value by itself.
///
/// The place decides what a YAML text means, so a value keeps its spelling
/// only where that reads as the value. A plain `x, y` is one value after a key
/// and two inside brackets, which `bracketed` says the text goes in. A text of
/// several lines reads by its indent and keeps its spelling nowhere. Nor does
/// a plain string that is one by its tag, as `on` in `!!str on`, nor a list or
/// a record with an alias or an anchor inside, which reads or gives a value
/// elsewhere in the file. Such a value is spelled as in JSON, and each key and
/// value inside it by this same rule.
///
/// JSON spells any other value on one line. A float is in its shortest
/// form, and one that is not finite is `null`. A decimal keeps its scale, and
/// a temporal is its text in a string. A tagged value is its payload, or its
/// tag in a string when it has none.
///
/// RON spells some values in its own way. A null is `None`, and a float that is
/// not finite is `inf`, `-inf`, or `NaN`. A tagged value is a struct or an enum
/// variant, such as `Drop(8, 24)` for a list payload and `Panel(radius: 2)` for a
/// record, unless its tag is a text that RON takes as no name. A record with no tag
/// is a map, a list is `[1, 2]`, and a text is `"a"`. A `set` gives them the form of a
/// struct, of a tuple, and of a char, bytes, or a range where the file has one.
///
/// A table spells null as an empty cell and any other value as its text,
/// quoted only when the cell needs quotes.
pub fn spell(value: &Value, format: Format, bracketed: bool) -> String {
    spell_like(value, &Like::default(), format, bracketed)
}

/// `value` spelled as the text that a write puts in place of `node`.
///
/// It is the text that [`spell`] gives for the format and the place of `node`, except
/// in a RON file. There it takes the form of `node` where it can, so a string of one
/// character over a char is a char, and a list over a tuple is a tuple.
///
/// See also:
/// - [`style::replace_value`] for the edits that put the text there.
pub fn spell_over(value: &Value, node: &NodeRef) -> String {
    let like = Like {
        there: Some(node.clone()),
        ..Like::default()
    };
    spell_like(
        value,
        &like,
        node.doc().format(),
        in_brackets(node.parent()),
    )
}

/// `value` as [`spell`] spells it, with each record, each list, and each string of a
/// RON file in the form that `like` tells.
fn spell_like(value: &Value, like: &Like<'_>, format: Format, bracketed: bool) -> String {
    let Format::Delimited(delimiter) = format else {
        let mut text = String::new();
        let _ = write_value(&mut text, value, like, format, bracketed);
        return text;
    };

    match kept_text(value, format, bracketed) {
        Some(text) => text.to_string(),
        None if value.kind() == Kind::Null => String::new(),
        None => csv::field(&value.to_string(), char::from(delimiter)).into_owned(),
    }
}

/// The writes of `fields` into the record each of `rows` came from, a record
/// of the file `source`.
///
/// Every value reads the row as it reached the step, before any write, so
/// `set {a = b, b = a}` swaps the two. A missing value writes nothing, and so
/// does one that the file holds already, which is one spelled as the text there
/// or as a copy of the value there would be. A list of the very elements that the
/// file's list holds, each in its place, writes nothing either. One that loses,
/// gains, or moves an element is written on one line.
///
/// `note` takes each reason for which a value came out null as the fields read a
/// row, once per row however many values met it.
///
/// A field the record lacks goes in as a new key of the record its path
/// reaches, in the style of that record's last entry, with a new record for
/// each later key of the path. Fields whose paths share new keys share the new
/// records too. A RON struct takes the key in its parentheses, also when it has a
/// name or stands in a `Some`. The new keys of one record make one write. A path
/// through a value that is no record is `E-type`.
///
/// A record goes into a RON file as a struct or as a map, a list as a tuple or as a
/// list, and a string as `"a"`, a char, bytes, or a range, by the form of the value it
/// replaces. One that a map gains goes by the map's last value. Where that is null or
/// the key goes into a struct, the last of the other values at that place of the file's
/// types tells. An empty map spells its first key as another map of its type does.
///
/// A mapping lacks a key that a YAML merge key brings in, so the key goes in too
/// and overrides the merged entry. It does not where that entry holds the value
/// already, unless the step changes the value at the anchor or gives the key to a
/// merged record that wins over the anchored one.
///
/// After a `flatten`, a path through the list it took writes into the row's own
/// element, and a path beside that list into the record the rows share.
///
/// Writes of the same text to one value merge into one, so the rows a `flatten`
/// makes of one record can write that record's fields. Two different texts for
/// one value are `E-conflict`, and so are writes to a value and to one it holds.
/// A value whose text stays as it is counts as written, and a new key counts as
/// a value its record holds.
///
/// A row of a table file writes only the cells it holds, each named by one
/// key, so the table keeps its columns.
///
/// A row that came from no record of a file is `E-unsupported`. So is a field
/// of a table file's row that names no cell of the row, which would add a
/// column, and `this`, which would write the whole row. So is a value that
/// [`style::replace_value`] finds no place for, such as that of a YAML key a
/// `?` opens on a line of its own, and a new key that [`style::insert_keys`]
/// refuses. A write inside a value a YAML alias or merge key copied in is
/// `E-alias`, since the text spells that value only at its anchor. So is a write
/// to the alias itself, to the `<<` of a merge key, and to a merged entry with no
/// [`style::key_text`]. So are writes that take an anchor out of the file and
/// leave an alias that reads it. A merge key takes a record or a list of records,
/// so any other value in place of one that it reads is `E-type`. A value that
/// computes with a decimal and a float is `E-number-mix`. Each refusal marks
/// `step`.
///
/// A value that tests membership in a query that failed gives that failure, as
/// the query's own run words it.
pub(crate) fn write_set(
    source: &str,
    rows: &[Row],
    fields: &[SetField],
    step: Span,
    mut note: impl FnMut(String),
) -> Result<WriteSet, Diagnostic> {
    let mut writes = Vec::new();
    let mut hits = Vec::new();
    let mut spelled: HashMap<NodeId, Given> = HashMap::new();
    let mut adds = Adds::default();
    let mut clash: Option<String> = None;
    let mut notes = Notes::default();
    let doc = rows
        .first()
        .and_then(|row| row.origin.as_ref())
        .map(NodeRef::doc);
    let forms = LazyCell::new(|| doc.map(|doc| Forms::of(&doc.root())).unwrap_or_default());
    let ron = doc.is_some_and(|doc| doc.format() == Format::Ron);
    // Reading the forms walks the whole file, and of the scalars only a string goes by
    // them.
    let forms_for = |value: &Value, node: &NodeRef| {
        if !ron || !matches!(value.scalar(), None | Some(Scalar::Str(_))) {
            return None;
        }
        forms.at(node)
    };
    let spell_gain = |record: &NodeRef, key: &str, value: &Value| {
        let forms = forms_for(value, record);
        let like = Like {
            there: last_in_map(record),
            forms: forms.and_then(|forms| forms.entry(record.form(), key)),
        };
        let bracketed = in_brackets(Some(record.clone()));
        spell_like(value, &like, record.doc().format(), bracketed)
    };

    for row in rows {
        let Some(origin) = &row.origin else {
            return Err(Diagnostic::new(
                Code::Unsupported,
                step,
                "`set` writes only a record read from a file",
            ));
        };
        let format = origin.doc().format();
        let table = matches!(format, Format::Delimited(_));

        for field in fields {
            let Some(value) = eval::eval(&field.expr, row, &mut notes) else {
                continue;
            };
            if table && field.path.is_empty() {
                return Err(Diagnostic::new(
                    Code::Unsupported,
                    step,
                    "`set` writes a table's cells, not its rows",
                ));
            }
            let target = match reach(origin, row, field) {
                Ok(target) => target,
                Err(_) if table => {
                    return Err(Diagnostic::new(
                        Code::Unsupported,
                        step,
                        "`set` adds no column to a table",
                    ));
                },
                Err((parent, _)) if parent.aliased() => return Err(through_alias(step, &parent)),
                Err((parent, index)) if parent.kind() == Kind::Record => {
                    let path = &field.path[index..];
                    let alone = nested(value.clone(), &path[1..]);
                    let added = Added {
                        value,
                        text: spell_gain(&parent, &path[0], &alone),
                        merged: None,
                    };
                    if let Some(keys) = adds.push(&mut writes, origin.id(), &parent, path, added) {
                        clash.get_or_insert_with(|| key_path(&parent, &keys));
                    }
                    continue;
                },
                Err((node, index)) => return Err(no_field(step, &field.path, index, &node)),
            };
            let mapping = merging(&target);
            if mapping.is_none() && (target.aliased() || target.form() == Form::Merge) {
                return Err(through_alias(step, &target));
            }

            let bracketed = in_brackets(target.parent());
            let like = Like {
                there: Some(target.clone()),
                forms: forms_for(&value, &target),
            };
            let text = spell_like(&value, &like, format, bracketed);
            if let Some(earlier) = spelled.get(&target.id()) {
                if earlier.text != text {
                    clash.get_or_insert_with(|| target.path());
                }
                continue;
            }

            let given = Given {
                stays: stays(&target, &value, &text, bracketed),
                merges: Merges::of(&value),
                value: value.clone(),
                text,
            };
            if let Some(mapping) = mapping {
                let path = [Arc::from(target.key().unwrap_or_default())];
                let added = Added {
                    value,
                    text: given.text.clone(),
                    merged: given.stays.then(|| target.clone()),
                };
                let clashing = adds.push(&mut writes, origin.id(), &mapping, &path, added);
                if clashing.is_some() {
                    clash.get_or_insert_with(|| target.path());
                }
            } else if !given.stays {
                let edits = style::replace_value(&target, &given.text).ok_or_else(|| {
                    Diagnostic::new(
                        Code::Unsupported,
                        step,
                        "the file has no `:` or `-` for this value to follow",
                    )
                })?;
                writes.push(Write {
                    node: target.id(),
                    path: target.path(),
                    record: origin.id(),
                    was: Some(target.text().to_string()),
                    values: 1,
                    edits,
                });
            }
            spelled.insert(target.id(), given);
            hits.push(target);
        }

        for (text, _) in notes.drain() {
            note(text);
        }
    }

    if let Some(failure) = notes.take_failure() {
        return Err(failure);
    }
    if notes.take_mixed() {
        return Err(eval::number_mix(step));
    }
    // A failed query and a number mix each change a value, so either can be why
    // two texts for one value differ. The clash comes after both.
    if let Some(path) = clash {
        return Err(conflict(step, &path));
    }
    if let Some(hit) = hits.iter().find(|hit| covered(hit.parent(), &spelled)) {
        return Err(conflict(step, &hit.path()));
    }
    let neighbor = |record: &NodeRef| {
        if !ron || record.first_child().is_some() {
            return "";
        }
        let last = forms.at(record).and_then(Forms::last_entry);
        last.map_or("", style::spelled_key)
    };
    fill(&mut writes, adds, &spelled, spell_gain, neighbor, step)?;

    let lost = |doc| lost_anchor(doc, &writes, step).or_else(|| lost_record(doc, &spelled, step));
    if let Some(refusal) = doc.and_then(lost) {
        return Err(refusal);
    }
    Ok(WriteSet {
        source: Arc::from(source),
        revision: doc.map_or(0, |doc| doc.revision()),
        records: selected(rows),
        writes,
    })
}

/// The records that `rows` came from, each at the first of its rows. The rows that a
/// `flatten` makes of one record share it.
fn selected(rows: &[Row]) -> Vec<Selected> {
    let mut seen = HashSet::new();
    rows.iter()
        .filter_map(|row| row.origin.as_ref())
        .filter(|origin| seen.insert(origin.id()))
        .map(|origin| Selected {
            node: origin.id(),
            path: origin.path(),
            line: origin.line(),
        })
        .collect()
}

/// Writes `value` on one line as [`spell_like`] spells it in a file in `format`,
/// inside brackets when `bracketed`.
fn write_value(
    out: &mut String,
    value: &Value,
    like: &Like<'_>,
    format: Format,
    bracketed: bool,
) -> fmt::Result {
    let ron = format == Format::Ron;
    let kept = kept_text(value, format, bracketed);
    if ron && let Some(Scalar::Str(text)) = value.scalar() {
        let kept = kept.zip(value.origin().map(NodeRef::form));
        return write_ron_string(out, text, kept, like.form(Kind::String));
    }
    if let Some(text) = kept {
        return out.write_str(text);
    }

    if let Some(scalar) = value.scalar() {
        return match scalar {
            Scalar::Null if ron => out.write_str("None"),
            Scalar::Null => out.write_str("null"),
            Scalar::Bool(truth) => write!(out, "{truth}"),
            Scalar::Int(int) => write!(out, "{int}"),
            Scalar::Float(float) if float.is_finite() => write!(out, "{float:?}"),
            Scalar::Float(float) if ron => write!(out, "{float}"),
            Scalar::Float(_) => out.write_str("null"),
            Scalar::Decimal(decimal) => write!(out, "{decimal}"),
            Scalar::Str(text) => write_string(out, text, format),
            Scalar::Temporal(temporal) => write!(out, "\"{temporal}\""),
        };
    }

    // An empty pair of parentheses reads as a unit, which is a null.
    let keeps = |form: Form| value.len() != Some(0) && like.form(value.kind()) == Some(form);

    match value.kind() {
        Kind::List if ron => write_ron_list(out, value, like, keeps(Form::Tuple)),
        Kind::Record if ron => {
            let fields = keeps(Form::Fields) && takes_fields(value);
            write_ron_record(out, value, like, fields)
        },
        Kind::List => {
            out.write_char('[')?;
            for (at, child) in value.children().iter().enumerate() {
                if at > 0 {
                    out.write_str(", ")?;
                }
                write_value(out, child, like, format, true)?;
            }
            out.write_char(']')
        },
        Kind::Record => {
            out.write_char('{')?;
            for (at, (name, child)) in own_entries(value).iter().enumerate() {
                if at > 0 {
                    out.write_str(", ")?;
                }
                match kept_key(name, child, format) {
                    Some(text) => out.write_str(text)?,
                    None => write_string(out, name, format)?,
                }
                out.write_str(": ")?;
                write_value(out, child, like, format, true)?;
            }
            out.write_char('}')
        },
        _ => {
            let tag = value.tag().unwrap_or_default();
            let name = if ron { ron::name(tag) } else { None };
            match (name, value.payload()) {
                (Some(name), payload) => {
                    write_variant(out, &name, payload.as_ref(), &like.payload(tag))
                },
                (None, Some(payload)) => write_value(out, &payload, like, format, bracketed),
                (None, None) => write_string(out, tag, format),
            }
        },
    }
}

/// Writes `text` as a string of a file in `format`.
fn write_string(out: &mut String, text: &str, format: Format) -> fmt::Result {
    match format {
        Format::Ron => ron::write_string(out, text),
        _ => json::write_string(out, text),
    }
}

/// Writes `text` into a RON file as a value in `form` is written there, a char, bytes, a
/// range, or a string.
///
/// A text of several characters is no char, and one that spells no range is no range, so
/// each goes in as a string. A loader refuses that there, as it does any value of a wrong
/// type.
///
/// `kept` is the text that spells the value elsewhere in such a file, and its form. It
/// goes in where it has the right form, and wherever no `form` tells.
fn write_ron_string(
    out: &mut String,
    text: &str,
    kept: Option<(&str, Form)>,
    form: Option<Form>,
) -> fmt::Result {
    let one = text.chars().nth(1).is_none() && !text.is_empty();
    let fitting = |form: Form| match form {
        Form::Char if one => Form::Char,
        Form::Bytes => Form::Bytes,
        Form::Range if ron::is_range(text) => Form::Range,
        _ => Form::Plain,
    };

    let form = form.map(fitting);
    let kept = kept.filter(|&(_, own)| form.is_none_or(|form| fitting(own) == form));
    if let Some((kept, _)) = kept {
        return out.write_str(kept);
    }

    match form {
        Some(Form::Char) => ron::write_quoted(out, text, '\''),
        Some(Form::Bytes) => {
            out.write_char('b')?;
            ron::write_string(out, text)
        },
        Some(Form::Range) => out.write_str(text),
        _ => ron::write_string(out, text),
    }
}

/// Writes `list` as a RON tuple when `tuple` and else in square brackets, each
/// element in the form that `like` tells for its place.
fn write_ron_list(out: &mut String, list: &Value, like: &Like<'_>, tuple: bool) -> fmt::Result {
    let (form, open, close) = if tuple {
        (Form::Tuple, '(', ')')
    } else {
        (Form::Plain, '[', ']')
    };
    let element = like.elements(form);

    out.write_char(open)?;
    for (at, child) in list.children().iter().enumerate() {
        if at > 0 {
            out.write_str(", ")?;
        }
        write_value(out, child, &element(at), Format::Ron, true)?;
    }
    out.write_char(close)
}

/// Writes `record` as the fields of a RON struct when `fields` and else as a map,
/// each value in the form that `like` tells for its key.
///
/// A record with `fields` is one that [`takes_fields`] holds for. In a map, a key is
/// spelled as the one that `like` tells.
fn write_ron_record(
    out: &mut String,
    record: &Value,
    like: &Like<'_>,
    fields: bool,
) -> fmt::Result {
    let (form, open, close) = if fields {
        (Form::Fields, '(', ')')
    } else {
        (Form::Map, '{', '}')
    };
    let entry = like.entries(form);
    let key_in_map = like.keys();

    out.write_char(open)?;
    for (at, (name, child)) in own_entries(record).iter().enumerate() {
        if at > 0 {
            out.write_str(", ")?;
        }

        let neighbor = key_in_map(name);
        let neighbor = neighbor.as_ref().map_or("", style::spelled_key);

        let key = style::ron_key(form, neighbor, name).unwrap_or_default();
        write!(out, "{key}: ")?;
        write_value(out, child, &entry(name), Format::Ron, true)?;
    }
    out.write_char(close)
}

/// Whether each key of `record` is a name that a field of a RON struct can have.
fn takes_fields(record: &Value) -> bool {
    let entries = own_entries(record);
    entries.iter().all(|(key, _)| ron::name(key).is_some())
}

/// Writes a value tagged `name` as the RON struct or enum variant that holds
/// `payload`, in the form that `like` tells for the payload.
///
/// `Some` holds one value and not the parts of a tuple, so it takes any payload whole.
/// Under any other name a list goes in as a tuple and a record as the fields of a
/// struct, each with the text it has in the file where that stands in parentheses. A
/// payload that can be neither is the one part of a tuple.
fn write_variant(
    out: &mut String,
    name: &str,
    payload: Option<&Value>,
    like: &Like<'_>,
) -> fmt::Result {
    out.write_str(name)?;
    let Some(payload) = payload else {
        return Ok(());
    };

    if name == "Some" {
        out.write_char('(')?;
        write_value(out, payload, like, Format::Ron, true)?;
        return out.write_char(')');
    }

    let kept = kept_text(payload, Format::Ron, true).filter(|text| text.starts_with('('));
    match (payload.kind(), kept) {
        (Kind::List | Kind::Record, Some(text)) => out.write_str(text),
        (Kind::List, _) => write_ron_list(out, payload, like, true),
        (Kind::Record, _) if takes_fields(payload) => write_ron_record(out, payload, like, true),
        _ => write_ron_list(out, &Value::List(Arc::from([payload.clone()])), like, true),
    }
}

/// The [`shape::fields`] of `record` that a write of it spells, each name once.
///
/// A name that the record repeats stands at its first place with the last of its
/// values, the one a field read gives. A `derive` of a field the record has makes
/// such a name, and some readers refuse a file that repeats a key.
pub(crate) fn own_entries(record: &Value) -> Vec<(Arc<str>, Value)> {
    let fields = shape::fields(record);
    let mut own: Vec<(Arc<str>, Value)> = Vec::with_capacity(fields.len());
    let mut places = HashMap::with_capacity(fields.len());
    for (name, value) in fields {
        let place = *places.entry(Arc::clone(&name)).or_insert(own.len());
        match own.get_mut(place) {
            Some((_, earlier)) => *earlier = value,
            None => own.push((name, value)),
        }
    }
    own
}

/// The text of the node `value` was read from, when a write into a file in
/// `format`, inside brackets when `bracketed`, copies that text as it stands.
///
/// A node of a file of the same format keeps its text, unless the reader had
/// to guess at it, or the text would not read as the same YAML value there. In
/// JSON, so does a number whose text is a JSON number, which every dialect
/// reads. A value that a YAML alias or merge key brought in has its text where the
/// original stands.
///
/// A list or a record needs its own brackets for that. The text of a table's row
/// is several cells, and that of the root of an NDJSON file several lines, so
/// neither is one value.
fn kept_text(value: &Value, format: Format, bracketed: bool) -> Option<&str> {
    let origin = value.origin()?;
    let node = iter::successors(Some(origin.clone()), NodeRef::original).last()?;
    let container = matches!(node.kind(), Kind::List | Kind::Record);
    let same = node.doc().format() == format
        && !node.faulty()
        && (!container || node.open_bracket().is_some())
        && (format != Format::Yaml || reads_alike(&node, bracketed));
    let number = matches!(format, Format::Json(_))
        && node.kind().is_number()
        && json::is_number(node.text());
    (same || number).then(|| &origin.doc().text()[node.span()])
}

/// Whether the text of `node`, a value of a YAML file, reads as the same value
/// wherever a write puts it, inside brackets when `bracketed`.
///
/// A `node` that is a list or a record stands in brackets of its own, as
/// [`kept_text`] asks first.
///
/// Only a text of one line does, since the lines of a longer one read by their
/// indent. An alias reads the anchor above its place, and the copy of an anchor
/// takes over the aliases below it, so a text with either does not. Nor does a
/// plain string that is one by its tag, since the text leaves the tag behind.
fn reads_alike(node: &NodeRef, bracketed: bool) -> bool {
    let text = node.text();
    if text.is_empty()
        || text.contains(['\n', '\r'])
        || reads_alias(node)
        || has_anchor_or_alias(node)
    {
        return false;
    }
    if matches!(node.kind(), Kind::List | Kind::Record) {
        return true;
    }

    let plain = node.kind() == Kind::String && !text.starts_with(['"', '\'']);
    !(plain && needs_tag(node)) && style::scalar_alike(text, bracketed)
}

/// The text a YAML file spells the key `name` of `child` with, when a copy into
/// a file in `format` reads as the same key inside brackets.
///
/// A value that the query put under another name has no such text. Of the keys in
/// the text, only one with a [`style::key_text`] reads alike.
fn kept_key<'a>(name: &str, child: &'a Value, format: Format) -> Option<&'a str> {
    let node = child.origin().filter(|node| node.key() == Some(name))?;
    if format != Format::Yaml || node.doc().format() != format {
        return None;
    }
    style::key_text(node).filter(|text| style::scalar_alike(text, true))
}

/// Whether `node`, or a value inside it, is a YAML alias or merge key.
fn reads_alias(node: &NodeRef) -> bool {
    matches!(node.form(), Form::Alias | Form::Merge) || node.children().iter().any(reads_alias)
}

/// Whether the text of `node`, a plain string, can read as another value without
/// the YAML tag before it, as `on` does without its `!!str`.
///
/// A loader finds a bool, a number or a date from the text alone, so the tag of
/// one goes without loss.
fn needs_tag(node: &NodeRef) -> bool {
    marks_before(node)
        .map(|mark| &node.doc().text()[mark])
        .find(|text| text.starts_with('!'))
        .is_some_and(|tag| !matches!(tag, "!!bool" | "!!float" | "!!int" | "!!timestamp"))
}

/// The tokens of the tag and the anchor that stand before the text of `node`, a
/// YAML value, from the last to the first, with any comment between them.
///
/// The tokens tell what no node does. A node holds no tag, and
/// [`NodeRef::anchor`] answers none for an entry that overrides a merged one.
fn marks_before(node: &NodeRef) -> impl Iterator<Item = Range<usize>> {
    node.doc()
        .tokens_in(0..node.span().start)
        .iter()
        .rev()
        .take_while(|token| matches!(token.kind, TokenKind::TypeName | TokenKind::Comment))
        .map(|token| token.span())
}

/// Whether a YAML anchor or alias stands in the text of `node`. Its tokens tell,
/// since no node holds the anchor of a key, nor an alias in the place of one.
fn has_anchor_or_alias(node: &NodeRef) -> bool {
    let doc = node.doc();
    doc.tokens_in(node.span())
        .iter()
        .filter(|token| token.kind == TokenKind::TypeName)
        .any(|token| doc.text()[token.span()].starts_with(['&', '*']))
}

/// The `E-alias` at `step` of `writes` that take an anchor out of the file `doc`
/// where an alias that they leave in place reads it. Only a YAML file has any.
///
/// [`token::aliases`] tells which anchor an alias reads. The text of an edit holds
/// no anchor, since [`spell`] copies none, but for the one that
/// [`style::replace_value`] keeps at its start.
fn lost_anchor(doc: &Arc<Doc>, writes: &[Write], step: Span) -> Option<Diagnostic> {
    if doc.format() != Format::Yaml {
        return None;
    }

    let mut replaced: Vec<&TextEdit> = writes
        .iter()
        .flat_map(|write| &write.edits)
        .filter(|edit| !edit.range.is_empty() && !edit.text.starts_with('&'))
        .collect();
    replaced.sort_unstable_by_key(|edit| edit.range.start);
    let gone = |at: usize| {
        let next = replaced.partition_point(|edit| edit.range.start <= at);
        replaced[..next]
            .last()
            .is_some_and(|edit| edit.range.contains(&at))
    };

    let tokens = doc.tokens_in(0..doc.text().len());
    let lost = token::aliases(doc.text(), tokens)
        .find(|alias| alias.anchor.is_some_and(gone) && !gone(alias.span.start))?;
    Some(Diagnostic::new(
        Code::Alias,
        step,
        format!(
            "`*{}` reads an anchor in a value that this `set` replaces",
            lost.name
        ),
    ))
}

/// The `E-type` at `step` of the values `written` where a merge key that they
/// leave in the file `doc` reads one and cannot merge it. Only a YAML file has any.
///
/// A merge key takes a record or a list of records, and each item of that list is
/// a record. One that merges nothing as it stands loses nothing.
fn lost_record(doc: &Arc<Doc>, written: &HashMap<NodeId, Given>, step: Span) -> Option<Diagnostic> {
    let lost = |node: &NodeRef, takes: Merges| {
        written
            .get(&node.id())
            .is_some_and(|given| given.merges < takes)
    };

    // A file can have many merge keys, and few steps write over a record or a list.
    let holds = |node: &NodeRef| matches!(node.kind(), Kind::List | Kind::Record);
    let mut targets = written.keys().filter_map(|&id| doc.get(id));
    if doc.format() != Format::Yaml
        || !targets.any(|node| holds(&node) && lost(&node, Merges::Record))
    {
        return None;
    }

    let reader = doc.merge_keys().find_map(|merge| {
        let value = merge
            .merged_value()
            .filter(|_| !replaced(&merge, written))?;
        if lost(&value, Merges::Records) {
            return Some(format!("`<<: *{}`", merge.alias().unwrap_or_default()));
        }
        if value.kind() != Kind::List || replaced(&value, written) {
            return None;
        }

        let item = value.children().into_iter().find(|item| {
            let record = item.original();
            lost(record.as_ref().unwrap_or(item), Merges::Record)
        })?;
        Some(match item.alias() {
            Some(name) => format!("`*{name}` in a `<<`"),
            None => "an item of a `<<`".to_string(),
        })
    })?;
    Some(Diagnostic::new(
        Code::Type,
        step,
        format!("{reader} takes a record, and this `set` puts another value there"),
    ))
}

/// Whether a step that writes the values `written` replaces the text of `node`, as
/// that of the value itself or of one that holds it.
fn replaced(node: &NodeRef, written: &HashMap<NodeId, Given>) -> bool {
    iter::successors(Some(node.clone()), NodeRef::parent)
        .any(|node| written.get(&node.id()).is_some_and(|given| !given.stays))
}

/// Whether `node`, or a value that holds it, is a list or a record in
/// brackets.
fn in_brackets(node: Option<NodeRef>) -> bool {
    iter::successors(node, NodeRef::parent).any(|node| node.open_bracket().is_some())
}

/// Whether `target` holds `value` already, so that a write of it, spelled
/// `text` inside brackets when `bracketed`, would change nothing but the
/// spelling.
///
/// The text there can be one that no copy keeps, such as that of a YAML list
/// with a line for each element, so the text that a copy of the target takes
/// counts as well. It does not for a target the reader had to guess at, whose
/// text the write repairs. Nor does it for one with an alias inside, whose
/// anchor the same step can write, unless the value is the target itself or a
/// list of its very elements.
fn stays(target: &NodeRef, value: &Value, text: &str, bracketed: bool) -> bool {
    if text == target.text() || leaves(value, target) {
        return true;
    }

    let copy = Value::Node(target.clone());
    if target.recovered() || spell(&copy, target.doc().format(), bracketed) != text {
        return false;
    }

    let itself = value
        .origin()
        .is_some_and(|node| node.id() == target.id() && Arc::ptr_eq(node.doc(), target.doc()));
    itself || !reads_alias(target)
}

/// Whether `value` is a list of every element that `target` holds, each in its
/// place, so the text of `target` spells it as it stands.
///
/// The text of a target the reader had to guess at spells no value as it stands,
/// so this is false for one.
fn leaves(value: &Value, target: &NodeRef) -> bool {
    let Value::List(elements) = value else {
        return false;
    };

    target.kind() == Kind::List
        && target.len() == Some(elements.len())
        && !target.recovered()
        && elements
            .iter()
            .zip(target.children())
            .all(|(element, child)| element.origin() == Some(&child))
}

/// Whether one of `written`, the values a set gives a text, is `node` or holds
/// it, so its text takes the place of `node`.
///
/// Spans cannot tell, since a value with no text, such as that of a YAML key
/// with nothing after it, can stand right where the span of its record ends.
fn covered(node: Option<NodeRef>, written: &HashMap<NodeId, Given>) -> bool {
    iter::successors(node, NodeRef::parent).any(|node| written.contains_key(&node.id()))
}

/// Puts in the write of each of `adds` the edits that add the record's keys, and
/// takes a write that adds none out of `writes`.
///
/// A key goes in only where the record does not read its value without it. Keys
/// of a record that `written` covers are `E-conflict`, and keys that the record
/// has no place for are `E-unsupported`.
///
/// `spell` gives the text of a value that a new key of a record holds. `neighbor` gives
/// the text of a key that tells how a record with no entry spells its keys, which is
/// empty where the file has none.
fn fill<'a>(
    writes: &mut Vec<Write>,
    adds: Adds,
    written: &HashMap<NodeId, Given>,
    spell: impl Fn(&NodeRef, &str, &Value) -> String,
    neighbor: impl Fn(&NodeRef) -> &'a str,
    step: Span,
) -> Result<(), Diagnostic> {
    let kept: HashSet<NodeId> = adds
        .records
        .iter()
        .flat_map(|add| &add.entries)
        .filter_map(Entry::merged)
        .filter(|merged| keeps_value(merged, written, &adds))
        .map(NodeRef::id)
        .collect();
    let goes_in = |entry: &Entry| match entry.merged() {
        Some(merged) => !kept.contains(&merged.id()),
        None => true,
    };

    for mut add in adds.records {
        if let Some(path) = add.overlapped(written) {
            return Err(conflict(step, &path));
        }

        add.entries.retain(goes_in);
        let values = add.entries.iter().map(|entry| entry.gain.values()).sum();
        let entries: Vec<(String, String)> = add
            .entries
            .into_iter()
            .map(|Entry { key, gain }| {
                let text = match gain.lone() {
                    Some(added) => added.text.clone(),
                    None => spell(&add.parent, &key, &gain.into_value()),
                };
                (key.to_string(), text)
            })
            .collect();
        let edits = style::insert_keys_like(&add.parent, &entries, neighbor(&add.parent))
            .map_err(|reason| Diagnostic::new(Code::Unsupported, step, reason))?;

        let write = &mut writes[add.write];
        write.values = values;
        write.edits = edits;
    }
    writes.retain(|write| !write.edits.is_empty());
    Ok(())
}

/// Whether `entry`, which a YAML merge key brought in, keeps its value through a
/// step that writes the values `written` and gives records the keys `adds`.
///
/// The step can change the value at the anchor, a value that holds it, or one
/// inside it, and it can give the key to a record that wins over the anchored one. A
/// merge key can have brought the value into the anchored record in turn, and a list
/// of records can hold that record as an alias.
fn keeps_value(entry: &NodeRef, written: &HashMap<NodeId, Given>, adds: &Adds) -> bool {
    let mut source = entry.clone();
    let mut rivals = Vec::new();
    let stays = loop {
        let Some(original) = source.copy_of() else {
            break untouched(source, written, adds);
        };
        rivals.extend(stronger(&source, &original));

        if let Some(given) = written.get(&original.id()) {
            break given.stays;
        }
        if replaced(&original, written) {
            break false;
        }
        source = original;
    };
    stays && !any_gains(rivals, entry.key().unwrap_or_default(), written, adds)
}

/// Whether a step that writes the values `written` and gives records the keys `adds`
/// leaves `node` as it is, with each value inside it.
fn untouched(node: NodeRef, written: &HashMap<NodeId, Given>, adds: &Adds) -> bool {
    let mut unread = vec![node];
    while let Some(node) = unread.pop() {
        let changes = written.get(&node.id()).is_some_and(|given| !given.stays);
        if changes || adds.gained(node.id()).next().is_some() {
            return false;
        }
        unread.extend(node.children());
    }
    true
}

/// The records, and the lists of them, that win over the record of `original` in the
/// mapping that merges it in as `entry`.
///
/// None of them holds the key of `entry`, or the mapping would read it there. The
/// records of a later merge key win over those of an earlier one, and in one list a
/// record wins over those after it. A mapping that is a copy has none, since its
/// original tells.
fn stronger(entry: &NodeRef, original: &NodeRef) -> Vec<NodeRef> {
    let mapping = entry
        .parent()
        .filter(|mapping| entry.form() == Form::Merged && !mapping.aliased());
    let (Some(mapping), Some(record)) = (mapping, original.parent()) else {
        return Vec::new();
    };

    let list = record.parent().filter(|parent| parent.kind() == Kind::List);
    let parts = |value: NodeRef| match list.as_ref() == Some(&value) {
        true => value.children(),
        false => vec![value],
    };
    mapping
        .children()
        .iter()
        .rev()
        .filter_map(NodeRef::merged_value)
        .flat_map(parts)
        .take_while(|part| *part != record)
        .collect()
}

/// Whether one of `parts`, records that lack `key` and lists of such, has it after a
/// step that writes the values `written` and gives records the keys `adds`.
///
/// A record can gain the key itself, by a record that it merges, or with a new value
/// that takes its place or that of its list.
fn any_gains(
    mut parts: Vec<NodeRef>,
    key: &str,
    written: &HashMap<NodeId, Given>,
    adds: &Adds,
) -> bool {
    // Records can merge one another in far more ways than there are records.
    let mut seen = HashSet::new();
    while let Some(part) = parts.pop() {
        if !seen.insert(part.id()) {
            continue;
        }

        if let Some(given) = written.get(&part.id()).filter(|given| !given.stays) {
            if brings_key(&given.value, key) {
                return true;
            }
            continue;
        }
        if adds.gained(part.id()).any(|gained| gained == key) {
            return true;
        }

        match part.original() {
            Some(original) => parts.push(original),
            None if part.kind() == Kind::List => parts.extend(part.children()),
            None => parts.extend(part.children().iter().filter_map(NodeRef::merged_value)),
        }
    }
    false
}

/// Whether a merge key that reads `value` brings in `key`, from a record or from one in
/// a list.
fn brings_key(value: &Value, key: &str) -> bool {
    let value = shape::held(value);
    match value.kind() {
        Kind::Record => shape::fields(&value).iter().any(|(name, _)| **name == *key),
        Kind::List => value.children().iter().any(|item| brings_key(item, key)),
        _ => false,
    }
}

/// The mapping that merges `node` in, when a key of its own there can override
/// `node`, or `None` for a node that no merge key brought in.
///
/// A mapping that is a copy of an anchor's value takes no key. Nor does a key
/// override an entry with no [`style::key_text`], whose text at the anchor does not
/// tell the key on its own.
fn merging(node: &NodeRef) -> Option<NodeRef> {
    let mapping = node.parent().filter(|parent| !parent.aliased())?;
    (node.form() == Form::Merged && style::key_text(node).is_some()).then_some(mapping)
}

/// The node that `field` writes in `origin`, the record `row` came from, or else the
/// last node its path reaches and the index of the key that node lacks.
///
/// From a list that a `flatten` took, the path goes on to the element that `row` holds
/// in the list's place. That repeats while the element is a list that another `flatten`
/// took.
///
/// A tagged node that holds a record, as the RON struct `Theme(a: 1)` does, answers
/// the record inside all its tags, since that is what a new key goes into.
fn reach(origin: &NodeRef, row: &Row, field: &SetField) -> Result<NodeRef, (NodeRef, usize)> {
    let mut node = origin.clone();
    for (index, key) in field.path.iter().enumerate() {
        let Some(child) = node.child(key) else {
            return Err((held(&node, Kind::Record).unwrap_or(node), index));
        };
        node = child;

        let (above, below) = field.path.split_at(index + 1);
        while node.kind() == Kind::List
            && let Some(element) = flattened(&node, above, below, &row.elements)
        {
            node = element;
        }
    }
    Ok(node)
}

/// The element of `list` that a row holds in the list's place, or `None` when no
/// `flatten` took one. It is one of the row's `elements` or has one inside. The keys
/// `above` lead to `list`, and `below` go on to the field to write.
///
/// A row can hold fields of two elements, since a `select` of two fields over a list
/// gives a list of each, and a `flatten` of both pairs all their values. The element
/// whose path shares the most keys with the written path counts, since it has the field
/// to write. For a field beside both, the one taken first counts.
///
/// An element that other keys led to tells nothing of `list`, though it can stand inside
/// it. A `derive` can copy the list under another name, and the copy has its elements.
fn flattened(
    list: &NodeRef,
    above: &[Arc<str>],
    below: &[Arc<str>],
    elements: &[Element],
) -> Option<NodeRef> {
    elements
        .iter()
        .filter_map(|element| {
            let rest = element.path.strip_prefix(above)?;
            let shared = iter::zip(rest, below).take_while(|(a, b)| a == b).count();
            let node = iter::successors(Some(element.node.clone()), NodeRef::parent)
                .find(|node| node.parent().as_ref() == Some(list))?;
            Some((shared, node))
        })
        .min_by_key(|(shared, _)| Reverse(*shared))
        .map(|(_, node)| node)
}

/// The value of `kind` that `node` is or holds under its tags.
fn held(node: &NodeRef, kind: Kind) -> Option<NodeRef> {
    iter::successors(Some(node.clone()), NodeRef::payload).find(|held| held.kind() == kind)
}

/// The last value of `record` where that is a RON map, whose values have one type, so
/// it tells the form of a value that the map gains.
///
/// The fields of a struct have a type each, so none tells the form of another.
fn last_in_map(record: &NodeRef) -> Option<NodeRef> {
    if record.form() != Form::Map {
        return None;
    }
    record.children().pop()
}

/// `value` inside a record for each of `keys`, the first key outermost.
fn nested(value: Value, keys: &[Arc<str>]) -> Value {
    keys.iter().rev().fold(value, |inner, key| {
        Value::Record(Arc::new(Record::new(vec![(Arc::clone(key), inner)])))
    })
}

/// The `E-type` at `step` of the field `path`, whose first `index` keys
/// reach `node`, a value that is no record and so has no field
/// `path[index]`.
fn no_field(step: Span, path: &[Arc<str>], index: usize, node: &NodeRef) -> Diagnostic {
    Diagnostic::new(
        Code::Type,
        step,
        format!(
            "`{}` holds {}, which has no field `{}`",
            shape::name(&path[..index]),
            shape::a_type(node.kind()),
            path[index]
        ),
    )
}

/// The path [`NodeRef::path`] gives the value that `keys` lead to from `parent`,
/// which the file does not hold yet.
fn key_path(parent: &NodeRef, keys: &[Arc<str>]) -> String {
    keys.iter().fold(parent.path(), |path, key| {
        if shape::is_plain(key) {
            format!("{path}.{key}")
        } else {
            format!("{path}.`{key}`")
        }
    })
}

/// The `E-conflict` at `step` of two different writes that hit the value at
/// `path`.
fn conflict(step: Span, path: &str) -> Diagnostic {
    Diagnostic::new(
        Code::Conflict,
        step,
        format!("two different writes hit {path}"),
    )
}

/// The `E-alias` at `step` of a write to `node`, a value a YAML alias or
/// merge key copied in, or the `<<` of a merge key.
///
/// The words say which anchor holds the value, the one the copy's top reads
/// as its [`NodeRef::alias`]. No anchor holds a value in the text of a merge key.
fn through_alias(step: Span, node: &NodeRef) -> Diagnostic {
    let name = iter::successors(Some(node.clone()), NodeRef::parent).find_map(|node| {
        let name = match node.form() {
            // An entry that overrides a merged one reads the anchor of that as its alias.
            Form::Overrides if node.aliased() => node.text().strip_prefix('*'),
            Form::Overrides => None,
            _ => node.alias(),
        };
        name.map(str::to_string)
    });
    let message = match name {
        Some(name) => format!("this value comes through `*{name}`, so edit the anchor"),
        None => "this value comes through `<<`, so edit it there".to_string(),
    };
    Diagnostic::new(Code::Alias, step, message)
}

#[cfg(test)]
mod tests {
    use super::{Write, WriteSet, spell, spell_over};
    use crate::{
        doc::{
            Doc, Format,
            json::{self, Dialect},
            ron,
        },
        edit::TextEdit,
        temporal::Temporal,
        value::{Record, Tagged, Value},
    };
    use rust_decimal::Decimal;
    use std::sync::Arc;

    const JSON: Format = Format::Json(Dialect::Json);

    /// The elements of the JSON array `text`, read under `dialect`.
    fn elements(text: &str, dialect: Dialect) -> Vec<Value> {
        root_elements(&json::read("t.json", Arc::from(text), dialect))
    }

    fn root_elements(doc: &Arc<Doc>) -> Vec<Value> {
        doc.root().children().into_iter().map(Value::Node).collect()
    }

    fn text(text: &str) -> Value {
        Value::Str(Arc::from(text))
    }

    fn tagged(tag: &str, payload: Option<Value>) -> Value {
        Value::Tagged(Arc::new(Tagged {
            tag: Arc::from(tag),
            payload,
        }))
    }

    /// The text of each of `values` in a file in `format`, one in which
    /// brackets around a text change nothing it means.
    fn spelled(values: &[Value], format: Format) -> Vec<String> {
        let texts = |bracketed| -> Vec<String> {
            values
                .iter()
                .map(|value| spell(value, format, bracketed))
                .collect()
        };

        assert_eq!(
            texts(true),
            texts(false),
            "brackets should change no text of {format:?}"
        );
        texts(false)
    }

    #[test]
    fn json_and_ron_spell_each_kind_on_one_line() {
        let record = Record::new(vec![
            (Arc::from("a b"), Value::Int(1)),
            (
                Arc::from("c"),
                Value::List(Arc::from([Value::Bool(true), Value::Null])),
            ),
        ]);
        let values = [
            Value::Null,
            Value::Bool(false),
            Value::Int(-7),
            Value::Float(59.0),
            Value::Float(f64::NAN),
            Value::Float(f64::INFINITY),
            Value::Decimal(Decimal::new(5900, 2)),
            text("say \"hi\" \\\n\r\t\u{1}"),
            Value::Temporal(Temporal::parse("2026-10-31").unwrap()),
            Value::Record(Arc::new(record)),
            tagged("Tucked", Some(Value::Int(3))),
            tagged("Tucked", None),
        ];

        assert_eq!(
            spelled(&values, JSON),
            [
                "null".to_string(),
                "false".to_string(),
                "-7".to_string(),
                "59.0".to_string(),
                "null".to_string(),
                "null".to_string(),
                "59.00".to_string(),
                format!(r#""say \"hi\" \\\n\r\t{u}0001""#, u = "\\u"),
                "\"2026-10-31\"".to_string(),
                r#"{"a b": 1, "c": [true, null]}"#.to_string(),
                "3".to_string(),
                "\"Tucked\"".to_string(),
            ]
        );
        assert_eq!(
            spelled(&values, Format::Ron),
            [
                "None",
                "false",
                "-7",
                "59.0",
                "NaN",
                "inf",
                "59.00",
                r#""say \"hi\" \\\n\r\t\u{1}""#,
                "\"2026-10-31\"",
                r#"{"a b": 1, "c": [true, None]}"#,
                "Tucked(3)",
                "Tucked",
            ]
        );
    }

    /// The parentheses of a variant are those of a tuple or of a struct's fields, so a
    /// payload that has them in the file keeps its text. `Some` holds one value, which
    /// can have parentheses of its own.
    #[test]
    fn a_ron_variant_holds_its_payload_in_parentheses() {
        let texts =
            r#"[(8,24), [8,24], (a:1), {"a": 1, "b-c": 2}, {"a b": 1}, (), [], Tucked, None]"#;
        let payloads = root_elements(&ron::read("t.ron", Arc::from(texts)));
        let under = |tag: &str| -> Vec<String> {
            let values: Vec<Value> = payloads
                .iter()
                .map(|payload| tagged(tag, Some(payload.clone())))
                .collect();
            spelled(&values, Format::Ron)
        };

        assert_eq!(
            under("Drop"),
            [
                "Drop(8,24)",
                "Drop(8, 24)",
                "Drop(a:1)",
                "Drop(a: 1, r#b-c: 2)",
                r#"Drop({"a b": 1})"#,
                "Drop(())",
                "Drop()",
                "Drop(Tucked)",
                "Drop(None)",
            ]
        );
        assert_eq!(
            under("Some"),
            [
                "Some((8,24))",
                "Some([8,24])",
                "Some((a:1))",
                r#"Some({"a": 1, "b-c": 2})"#,
                r#"Some({"a b": 1})"#,
                "Some(())",
                "Some([])",
                "Some(Tucked)",
                "Some(None)",
            ]
        );
    }

    #[test]
    fn a_ron_tag_that_is_no_name_goes_in_as_in_json() {
        let values = [
            tagged("drop-shadow", Some(Value::Int(1))),
            tagged("drop shadow", Some(Value::Int(1))),
            tagged("drop shadow", None),
        ];

        assert_eq!(
            spelled(&values, Format::Ron),
            ["r#drop-shadow(1)", "1", "\"drop shadow\""]
        );
    }

    /// A text that fits no char and no range goes in as a string there, and a value of
    /// another kind keeps the form it has on its own.
    #[test]
    fn a_value_takes_the_form_of_the_ron_value_it_goes_over() {
        let doc = ron::read("t.ron", Arc::from(r#"['b', b"x", 1..2, "s", 3, (1, 2)]"#));
        let over = |value: Value| -> Vec<String> {
            let places = root_elements(&doc);
            places
                .iter()
                .filter_map(Value::origin)
                .map(|node| spell_over(&value, node))
                .collect()
        };
        let pair = Value::List(Arc::from([Value::Int(8), Value::Int(24)]));

        assert_eq!(
            [over(text("c")), over(text("5..6")), over(pair)],
            [
                [r#"'c'"#, r#"b"c""#, r#""c""#, r#""c""#, r#""c""#, r#""c""#],
                [
                    r#""5..6""#,
                    r#"b"5..6""#,
                    "5..6",
                    r#""5..6""#,
                    r#""5..6""#,
                    r#""5..6""#
                ],
                [
                    "[8, 24]", "[8, 24]", "[8, 24]", "[8, 24]", "[8, 24]", "(8, 24)"
                ],
            ]
        );
    }

    #[test]
    fn a_value_keeps_its_spelling_only_in_its_own_format() {
        let json = elements(
            r#"[59.00, "a\tb", {"a":1,  "b":[1,2]}, +.5_0]"#,
            Dialect::Json,
        );
        let json5 = elements("[0x1F]", Dialect::Json5);

        assert_eq!(
            spelled(&json, JSON),
            ["59.00", r#""a\tb""#, r#"{"a":1,  "b":[1,2]}"#, "0.50"]
        );
        assert_eq!(
            spelled(&json, Format::Json(Dialect::Ndjson)),
            ["59.00", r#""a\tb""#, r#"{"a": 1, "b": [1, 2]}"#, "0.50"]
        );
        assert_eq!(spelled(&json5, Format::Json(Dialect::Json5)), ["0x1F"]);
        assert_eq!(spelled(&json5, JSON), ["31"]);
    }

    #[test]
    fn a_json_value_keeps_its_lines() {
        let lines = "{\n  \"a\": [1,\n    2]\n}";

        assert_eq!(
            spelled(&elements(&format!("[{lines}]"), Dialect::Json), JSON),
            [lines]
        );
    }

    /// A strict JSON file with a key in no quotes reads with a problem, which a copy
    /// of the record must not repeat.
    #[test]
    fn a_copy_of_a_broken_record_quotes_its_keys() {
        assert_eq!(
            spelled(&elements("[{a: 1, 'b': 2}]", Dialect::Json), JSON),
            [r#"{"a": 1, "b": 2}"#]
        );
    }

    #[test]
    fn a_table_quotes_a_cell_only_when_it_must() {
        let values = [Value::Null, text("tee, large"), text("bo"), Value::Int(4)];

        assert_eq!(
            spelled(&values, Format::Delimited(b',')),
            ["", "\"tee, large\"", "bo", "4"]
        );
        assert_eq!(spelled(&[text("a,b")], Format::Delimited(b'\t')), ["a,b"]);
        assert_eq!(
            spelled(&elements("[59.00]", Dialect::Json), Format::Delimited(b'.')),
            ["\"59.00\""]
        );
    }

    #[test]
    fn text_edits_come_in_range_order() {
        let id = json::read("t.json", Arc::from("1"), Dialect::Json)
            .root()
            .id();
        let edit = |start: usize| TextEdit {
            range: start..start + 1,
            text: start.to_string(),
        };
        let write = |starts: &[usize]| Write {
            node: id,
            path: String::new(),
            record: id,
            was: None,
            values: 1,
            edits: starts.iter().map(|&start| edit(start)).collect(),
        };
        let set = WriteSet {
            source: Arc::from("t.json"),
            revision: 0,
            records: Vec::new(),
            writes: vec![write(&[9]), write(&[2, 7]), write(&[4])],
        };

        assert_eq!(set.text_edits(), [edit(2), edit(4), edit(7), edit(9)]);
    }
}
