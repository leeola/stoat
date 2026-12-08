//! Edits that add entries to a record of a data file in the style the file
//! already has.
//!
//! A `set` of a field that a record lacks writes the field into the user's
//! own file. A new entry at another indent, a key in other quotes, or a line
//! break in a minified file would read as noise around the one change asked
//! for, so each new entry copies the record's last entry, the one it follows.

use crate::{
    doc::{NodeRef, json},
    edit::{self, TextEdit},
    shape,
    value::Kind,
};
use std::{borrow::Cow, iter};

/// The text around a record's last entry that a new entry copies.
struct Neighbor<'a> {
    /// The blank space before the entry.
    lead: &'a str,
    /// The entry's key as the text spells it, quotes included.
    key: &'a str,
    /// The text from the key to the value, such as `: `.
    between: &'a str,
}

impl<'a> Neighbor<'a> {
    /// The neighbor that `last` makes in `text`, or `None` when the text
    /// spells it with no key.
    fn of(text: &'a str, last: &NodeRef) -> Option<Neighbor<'a>> {
        let key = last.key_span()?;
        let start = last.entry_span().start;
        Some(Neighbor {
            lead: &text[blank_start(text, start)..start],
            key: &text[key.clone()],
            between: &text[key.end..last.span().start],
        })
    }

    /// Writes the entry of `name` and `value` to `out`, spelled as this
    /// neighbor is.
    fn write_entry(&self, out: &mut String, name: &str, value: &str) {
        let key = spell(self.key, name);
        out.push_str(self.lead);
        out.push_str(&key);
        out.push_str(&aligned(self.between, self.key, &key));
        out.push_str(value);
    }
}

/// The edits that add `entries`, each a key and its value's text, to the end
/// of `record` in the style of its last entry.
///
/// A new entry copies the blank space before the last entry, so it lands on
/// a line of its own at the same indent, or on the same line in a minified
/// record. It copies the text between the last key and its value, with the
/// spaces before a colon resized so the colon stays in its column. Its key
/// takes the quotes of the last key, or double quotes when the last key is
/// bare and the new one is no plain name.
///
/// A comment after the last entry stays on that entry's line. When the last
/// entry ends in a comma, so does each new entry. Else a comma goes after the
/// last entry's value and between the new entries.
///
/// A record with no entries takes the new ones as `"key": value` joined by
/// `, `, in place of anything between its brackets, a comment included.
///
/// The edits are in text order and do not overlap, and no entries give no
/// edits. Answers `None` for a node that is no record or that the text opens
/// with no bracket, such as a table's row.
pub fn insert_keys(record: &NodeRef, entries: &[(String, String)]) -> Option<Vec<TextEdit>> {
    if record.kind() != Kind::Record {
        return None;
    }
    let open = record.open_bracket()?;
    if entries.is_empty() {
        return Some(Vec::new());
    }

    let Some(last) = iter::successors(record.first_child(), NodeRef::next_sibling).last() else {
        let end = record
            .close_bracket()
            .map_or(record.span().end, |close| close.start);
        return Some(vec![TextEdit {
            range: open.end..end,
            text: plain(entries),
        }]);
    };

    let text = record.doc().text();
    let neighbor = Neighbor::of(text, &last)?;
    let mut inserted = String::new();
    for (index, (name, value)) in entries.iter().enumerate() {
        if index > 0 {
            inserted.push(',');
        }
        neighbor.write_entry(&mut inserted, name, value);
    }

    let value_end = last.span().end;
    let at = insertion_point(text, &last, neighbor.lead);
    Some(match last.separator() {
        Some(_) => vec![edit::insert(at, inserted + ",")],
        None if at == value_end => vec![edit::insert(at, format!(",{inserted}"))],
        None => vec![
            edit::insert(value_end, ",".to_string()),
            edit::insert(at, inserted),
        ],
    })
}

/// `entries` as `"key": value` joined by `, `, as a record with no entry to
/// copy takes them.
fn plain(entries: &[(String, String)]) -> String {
    let mut text = String::new();
    for (index, (name, value)) in entries.iter().enumerate() {
        if index > 0 {
            text.push_str(", ");
        }
        let _ = json::write_string(&mut text, name);
        text.push_str(": ");
        text.push_str(value);
    }
    text
}

/// The offset of `text` where new entries go in after `last`, a record's
/// last entry, which `lead` is the blank space before.
///
/// Entries on lines of their own go in at the end of `last`'s line, past any
/// comment there, so the comment stays with `last`. Entries that share its
/// line go in right after it, since a `//` comment would swallow them.
fn insertion_point(text: &str, last: &NodeRef, lead: &str) -> usize {
    let after = last.entry_span().end;
    if !lead.contains('\n') {
        return after;
    }
    line_end(text, after).unwrap_or(after)
}

/// The end of the line that offset `at` of `text` is on, before its line
/// break, or `None` when anything but blank space and comments stands
/// between them or no line break follows.
fn line_end(text: &str, mut at: usize) -> Option<usize> {
    loop {
        match text.as_bytes().get(at..)? {
            [b' ' | b'\t', ..] => at += 1,
            [b'\r', b'\n', ..] | [b'\n', ..] => return Some(at),
            [b'/', b'/', ..] => {
                let end = at + text[at..].find('\n')?;
                return Some(if text[..end].ends_with('\r') {
                    end - 1
                } else {
                    end
                });
            },
            [b'/', b'*', ..] => {
                let rest = &text[at + 2..];
                let line = &rest[..rest.find('\n').unwrap_or(rest.len())];
                at += 2 + line.find("*/")? + 2;
            },
            _ => return None,
        }
    }
}

/// The start of the run of blank space in `text` that ends at offset `end`.
fn blank_start(text: &str, end: usize) -> usize {
    text[..end].trim_end_matches([' ', '\t', '\n', '\r']).len()
}

/// `name` spelled as a key in the quotes of `neighbor`, the key of the entry
/// before it.
///
/// A bare neighbor leaves `name` bare only when it is a plain name, which
/// every dialect that takes bare keys reads as one.
fn spell(neighbor: &str, name: &str) -> String {
    let mut key = String::with_capacity(name.len() + 2);
    if neighbor.starts_with('\'') {
        let _ = json::write_quoted(&mut key, name, '\'');
    } else if neighbor.starts_with('"') || !shape::is_plain(name) {
        let _ = json::write_string(&mut key, name);
    } else {
        key.push_str(name);
    }
    key
}

/// `between`, the text from the key `key` to its value, for the key
/// `spelled` in its place, with the spaces before its colon resized so the
/// colon stays in its column.
///
/// The spaces stay at least one wide. A colon with no spaces before it, or
/// with other text before it, keeps `between` as it is.
fn aligned<'a>(between: &'a str, key: &str, spelled: &str) -> Cow<'a, str> {
    match between.find(':') {
        Some(colon) if colon > 0 && between[..colon].bytes().all(|byte| byte == b' ') => {
            let column = key.chars().count() + colon;
            let mut resized = " ".repeat(column.saturating_sub(spelled.chars().count()).max(1));
            resized.push_str(&between[colon..]);
            Cow::Owned(resized)
        },
        _ => Cow::Borrowed(between),
    }
}

#[cfg(test)]
mod tests {
    use super::insert_keys;
    use crate::{
        doc::{
            csv::{self, CsvOptions},
            json::{self, Dialect},
        },
        edit::TextEdit,
    };
    use std::sync::Arc;

    #[test]
    fn a_minified_record_takes_a_minified_entry() {
        assert_eq!(inserted(r#"{"a":1}"#, &[("b", "2")]), r#"{"a":1,"b":2}"#);
    }

    #[test]
    fn an_entry_takes_its_neighbors_indent() {
        assert_eq!(
            inserted("{\n  \"a\": 1\n}", &[("b", "2")]),
            "{\n  \"a\": 1,\n  \"b\": 2\n}"
        );
    }

    /// Spaces before a colon resize to keep it in its column, at least one
    /// wide, and other text before it stays.
    #[test]
    fn an_entry_keeps_the_colon_column() {
        assert_eq!(
            [
                inserted("{\n  \"tab_width\"   : 4\n}", &[("font", "13")]),
                inserted("{\n  \"a\" : 1\n}", &[("long", "2")]),
                inserted("{\n  \"a\"\t: 1\n}", &[("long", "2")]),
            ],
            [
                "{\n  \"tab_width\"   : 4,\n  \"font\"        : 13\n}",
                "{\n  \"a\" : 1,\n  \"long\" : 2\n}",
                "{\n  \"a\"\t: 1,\n  \"long\"\t: 2\n}",
            ]
        );
    }

    #[test]
    fn a_trailing_comma_style_is_kept() {
        assert_eq!(
            inserted("{\n  \"a\": 1,\n}", &[("b", "2")]),
            "{\n  \"a\": 1,\n  \"b\": 2,\n}"
        );
    }

    /// A comment that ends the last entry's line stays there. One that runs
    /// past the line, or ends a line the entries share, follows them.
    #[test]
    fn a_trailing_comment_stays_on_its_line() {
        assert_eq!(
            [
                inserted("{\n  \"a\": 1 // one\n}", &[("b", "2")]),
                inserted("{\n  \"a\": 1, /* one */\n}", &[("b", "2")]),
                inserted("{\n  \"a\": 1 /* one\n  two */\n}", &[("b", "2")]),
                inserted("{\"a\": 1 // one\n}", &[("b", "2")]),
            ],
            [
                "{\n  \"a\": 1, // one\n  \"b\": 2\n}",
                "{\n  \"a\": 1, /* one */\n  \"b\": 2,\n}",
                "{\n  \"a\": 1,\n  \"b\": 2 /* one\n  two */\n}",
                "{\"a\": 1,\"b\": 2 // one\n}",
            ]
        );
    }

    /// An unclosed record takes the entries up to where it ends.
    #[test]
    fn an_empty_record_takes_the_entry_between_its_braces() {
        assert_eq!(
            [
                inserted("{}", &[("b", "2")]),
                inserted("{ \n }", &[("b", "2"), ("c", "3")]),
                inserted("{ ", &[("b", "2")]),
            ],
            [r#"{"b": 2}"#, r#"{"b": 2, "c": 3}"#, r#"{"b": 2"#]
        );
    }

    /// The comma after the last entry and the entries after it touch, so
    /// they make one edit.
    #[test]
    fn two_entries_share_one_comma_fix() {
        assert_eq!(
            edits("{\n  \"a\": 1\n}", &[("b", "2"), ("c", "3")]),
            Some(vec![TextEdit {
                range: 10..10,
                text: ",\n  \"b\": 2,\n  \"c\": 3".to_string(),
            }])
        );
    }

    /// A key takes the quotes of the key before it and their escapes, and a
    /// bare key leaves only a plain name bare.
    #[test]
    fn a_key_takes_its_neighbors_quotes() {
        assert_eq!(
            [
                inserted("{ 'a': 1 }", &[("it's", "2")]),
                inserted("{ a: 1 }", &[("b", "2"), ("two words", "3")]),
                inserted("{ \"a\": 1 }", &[("say \"hi\"", "2")]),
            ],
            [
                r#"{ 'a': 1, 'it\'s': 2 }"#,
                r#"{ a: 1, b: 2, "two words": 3 }"#,
                r#"{ "a": 1, "say \"hi\"": 2 }"#,
            ]
        );
    }

    /// New lines end as the file's lines do, past a comment of either kind.
    #[test]
    fn an_entry_keeps_crlf_line_ends() {
        assert_eq!(
            [
                inserted("{\r\n  \"a\": 1\r\n}", &[("b", "2")]),
                inserted("{\r\n  \"a\": 1 // one\r\n}", &[("b", "2")]),
                inserted("{\r\n  \"a\": 1 /* one */\r\n}", &[("b", "2")]),
            ],
            [
                "{\r\n  \"a\": 1,\r\n  \"b\": 2\r\n}",
                "{\r\n  \"a\": 1, // one\r\n  \"b\": 2\r\n}",
                "{\r\n  \"a\": 1, /* one */\r\n  \"b\": 2\r\n}",
            ]
        );
    }

    #[test]
    fn no_entries_make_no_edits() {
        assert_eq!(
            [edits("{ }", &[]), edits(r#"{"a": 1}"#, &[])],
            [Some(Vec::new()), Some(Vec::new())]
        );
    }

    /// A list takes no keys, and neither does a table's row, which no bracket
    /// opens, even when there are none to add.
    #[test]
    fn only_a_record_in_brackets_takes_keys() {
        let list = json::read("t.json", Arc::from("[]"), Dialect::Json5);
        let table =
            csv::parse("t.csv", Arc::from("a\n1\n"), CsvOptions::default()).expect("the csv reads");
        let row = table.record(0).expect("the table has a row");
        let entries = [("b".to_string(), "2".to_string())];
        assert_eq!(
            [
                insert_keys(&list.root(), &entries),
                insert_keys(&row, &entries),
                insert_keys(&row, &[]),
            ],
            [None, None, None]
        );
    }

    /// The edits that add `entries` to the root record of `text`, read as
    /// JSON5.
    fn edits(text: &str, entries: &[(&str, &str)]) -> Option<Vec<TextEdit>> {
        let doc = json::read("t.json", Arc::from(text), Dialect::Json5);
        let entries: Vec<(String, String)> = entries
            .iter()
            .map(|&(name, value)| (name.to_string(), value.to_string()))
            .collect();
        insert_keys(&doc.root(), &entries)
    }

    /// `text` with `entries` added to its root record.
    fn inserted(text: &str, entries: &[(&str, &str)]) -> String {
        let edits = edits(text, entries).expect("the root is a record in brackets");
        apply(text, &edits)
    }

    /// `text` with `edits` spliced in from the last to the first, so the
    /// ranges of the edits before each one still hold.
    fn apply(text: &str, edits: &[TextEdit]) -> String {
        let mut applied = text.to_string();
        for edit in edits.iter().rev() {
            applied.replace_range(edit.range.clone(), &edit.text);
        }
        applied
    }
}
