//! Edits that replace a value of a data file, or add, delete, or sort the
//! entries of its containers, in the style the file already has.
//!
//! A `set` of a field that a record lacks writes the field into the user's
//! own file. A new entry at another indent, a key in other quotes, or a line
//! break in a minified file would read as noise around the one change asked
//! for, so each new entry copies the record's last entry, the one it follows.
//!
//! A deletion takes the entry with its comments and one separator, and a
//! sort moves each entry with its comments and the spaces inside it. Either
//! changes a comma only where an entry moves into or out of the last place.
//!
//! A format is the one edit that does not keep the file's style. It rewrites
//! the whole file in the canonical [`layout`], and changes only the blank
//! space between tokens.

use crate::{
    doc::{Doc, Form, Format, NodeRef, after_bom, json, ron, token::TokenKind},
    edit::{self, TextEdit},
    shape,
    value::{Kind, Value},
};
use std::{borrow::Cow, cmp::Ordering, fmt::Write as _, iter, ops::Range, sync::Arc};

pub mod layout;

/// Which way a sort changed the comma after an entry it moved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommaChange {
    /// The entry left the last place and took a comma.
    Added,
    /// The entry took the last place and lost its comma.
    Dropped,
}

/// The edits of a sort, with the places where it changed an entry's comma.
///
/// A sort puts a comma after each slot that needs one, whichever entry moves
/// in, so the sorted text cannot tell which entry took a comma and which lost
/// one. An editor that notes those entries reads them here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reorder {
    /// The edits, in text order, which do not overlap.
    pub edits: Vec<TextEdit>,
    /// Each comma the sort changed, in text order, at the source offset of
    /// the first non-blank byte of the slot the entry moved into.
    ///
    /// Only the slots of the sorted node count. A container inside it can
    /// move with its entry, which leaves the source offsets of its own slots
    /// pointing elsewhere.
    pub commas: Vec<(usize, CommaChange)>,
}

/// Why a `set` can add no key to a record, in the words the user reads.
const NO_PLACE: &str = "the file has no place for a new key in this record";

/// Why a `set` can add no key of some name to a RON struct, in the words the user
/// reads.
const NO_NAME: &str =
    "a field of a RON struct has only letters, digits, `_`, `.`, `+` and `-` in its name";

/// Why a `set` can add no key below a text that ends a YAML file with no line
/// break, in the words the user reads.
const ENDS_IN_TEXT: &str = "a new key would add a line break to the text that ends the file";

/// The text around a record's last entry that a new entry copies.
struct Neighbor<'a> {
    /// The format of the file, which says what may stand right after a colon.
    format: Format,
    /// The blank space before the entry, or before the comments that stand in front of
    /// it on its line.
    ///
    /// The only entry of a record has no comma before it to copy from. Where it has
    /// no blank before it and one after its colon, this is one space.
    lead: &'a str,
    /// The entry's key as the text spells it, quotes included.
    key: &'a str,
    /// The blanks and tabs between the key and its colon, or nothing where
    /// anything else stands there.
    before: &'a str,
    /// The blank space right after the colon, one space for an entry with no
    /// colon or no value, whose own text can lack it.
    after: &'a str,
}

impl<'a> Neighbor<'a> {
    /// The neighbor that `last` makes in `text`, or `None` when the text
    /// spells it with no key.
    fn of(text: &'a str, last: &NodeRef) -> Option<Neighbor<'a>> {
        let key = last.key_span()?;
        let value = last.span();
        let start = last.line_head();
        let format = last.doc().format();
        let (before, after) = match last.colon().filter(|_| !value.is_empty()) {
            Some(colon) => {
                let gap = &text[key.end..colon.start];
                let blank = gap.bytes().all(|byte| matches!(byte, b' ' | b'\t'));
                (
                    if blank { gap } else { "" },
                    opening_blank(&text[colon.end..value.start]),
                )
            },
            None => ("", " "),
        };

        let lead = &text[blank_start(text, start)..start];
        let spaced = lead.is_empty() && !after.is_empty() && last.previous_sibling().is_none();
        Some(Neighbor {
            format,
            lead: if spaced { " " } else { lead },
            key: &text[key],
            before,
            after,
        })
    }

    /// Writes the entry of `key` and `value` to `out`, spaced as this neighbor
    /// is.
    ///
    /// A YAML key with no quotes takes a space after its colon even where the
    /// neighbor has none, since `c:6` reads as one word.
    fn write_entry(&self, out: &mut String, key: &str, value: &str) {
        let one_word =
            self.after.is_empty() && self.format == Format::Yaml && !key.starts_with(['"', '\'']);
        out.push_str(self.lead);
        out.push_str(key);
        out.push_str(&aligned(self.before, self.key, key));
        out.push(':');
        out.push_str(if one_word { " " } else { self.after });
        out.push_str(value);
    }
}

/// The edits that put `text` in place of the value of `node`.
///
/// Where the file spells the value with nothing, `text` alone could read as a
/// part of the key, as `b:6` does in YAML. So a key with no colon, such as the
/// `b` of the YAML `{a: 1, b}`, takes a colon and a space before `text`, and
/// any other such value of a YAML file takes a space.
///
/// YAML lets a list stand on the lines below its key in the key's own column,
/// and no other value. So where blank space alone stands between a YAML key's
/// colon and a value on a line below it, `text` goes up beside the key. A
/// comment, an anchor or a tag between the two keeps `text` on the value's line.
/// There it goes in two columns deeper in place of a list in the key's column.
///
/// A YAML value can have no text but an anchor, as in `b: &x`. The anchor stays
/// and `text` goes in behind it, so an alias of the anchor reads `text`. A tag
/// beside the anchor does not stay.
///
/// The edits are in text order and do not overlap, and the last one covers the
/// value's own text. Answers `None` for a value with no text in a YAML file that
/// follows no `:` or `-`, as after a key that a `?` opens on a line of its own.
pub fn replace_value(node: &NodeRef, text: &str) -> Option<Vec<TextEdit>> {
    let mut edits = Vec::with_capacity(2);
    let lead = match gap_below_key(node) {
        Some(range) => {
            edits.push(TextEdit {
                range,
                text: " ".to_string(),
            });
            ""
        },
        None => value_lead(node)?,
    };
    let anchor = lone_anchor(node)
        .map(|name| format!("&{name} "))
        .unwrap_or_default();

    edits.push(TextEdit {
        range: node.span(),
        text: format!("{lead}{anchor}{text}"),
    });
    Some(edits)
}

/// The name of the anchor in the text of `node`, a YAML value that has no other
/// text but perhaps a tag.
fn lone_anchor(node: &NodeRef) -> Option<&str> {
    if node.kind() != Kind::Null {
        return None;
    }

    let doc = node.doc();
    let mut marks = doc
        .tokens_in(node.span())
        .iter()
        .filter(|token| token.kind == TokenKind::TypeName)
        .map(|token| &doc.text()[token.span()]);
    marks.find(|mark| *mark == "&")?;
    marks.next()
}

/// The blank space between a YAML key's colon and its value `node`, when it
/// holds a line break and nothing else stands between the two.
fn gap_below_key(node: &NodeRef) -> Option<Range<usize>> {
    let doc = node.doc();
    let colon = node.colon().filter(|_| doc.format() == Format::Yaml)?;
    let gap = colon.end..node.span().start;
    let between = &doc.text()[gap.clone()];
    (between.trim().is_empty() && between.contains(['\n', '\r'])).then_some(gap)
}

/// What a new text for the value of `node` needs before it, or `None` when no
/// text there can read as the value.
fn value_lead(node: &NodeRef) -> Option<&'static str> {
    let span = node.span();
    if !span.is_empty() {
        return Some(match in_key_column(node) {
            true => "  ",
            false => "",
        });
    }

    if node.key_span().is_some() && node.colon().is_none() {
        // A key with no colon in a YAML block mapping is one a `?` opens, and a
        // colon after it on its line would make a mapping of the key.
        let bracketed = node
            .parent()
            .is_some_and(|parent| parent.open_bracket().is_some());
        return bracketed.then_some(": ");
    }
    if node.doc().format() != Format::Yaml {
        return Some("");
    }
    node.doc().text()[..span.start]
        .ends_with([':', '-'])
        .then_some(" ")
}

/// Whether `node` is a YAML list with no brackets that stands below its key in
/// the key's column.
///
/// That is the column of the mapping around the key, since an anchor or a `?`
/// can stand before the key itself.
fn in_key_column(node: &NodeRef) -> bool {
    let column = |node: &NodeRef| node.doc().column_at(node.span().start);
    node.kind() == Kind::List
        && node.open_bracket().is_none()
        && node.parent().is_some_and(|mapping| {
            mapping.kind() == Kind::Record && column(node) == column(&mapping)
        })
}

/// The edits that add `entries`, each a key and its value's text, to the end
/// of `record` in the style of its last entry.
///
/// The last entry is the last one with a key in the record's own text. The
/// entries that a YAML merge key brings in have none there, so the new ones go
/// in after the merge key. The `: 2` of `{a: 1, : 2}` has none either and stays
/// behind the new ones.
///
/// A new key takes the quotes of the last key, or double quotes when the last
/// key is bare and the new one is no plain name. In YAML a name such as `no` takes
/// those too, since a loader can read it as a bool without them. A key that
/// overrides an entry of a YAML merge key takes the text that it has at the anchor.
///
/// A RON struct takes a new key as the name of a field, with an `r#` where RON asks
/// for one. The keys of a RON map are values of one type, so after a key that is no
/// string a new one goes in as it stands, where it is the text of a value too. Else
/// it is a string there, or a character after a character.
///
/// In brackets a new entry copies the blank space before the last entry, so it
/// lands on a line of its own at the same indent, or on the same line in a
/// minified record. The comments in front of the last entry on its line count as a
/// part of it there. A record with one entry and no blank before it shows no comma
/// to copy, so there the blank after the colon decides. `{"a": 1}` takes
/// `, "b": 2` and `{"a":1}` takes `,"b":2`.
///
/// A new entry copies the blank space around the last key's colon, with the spaces
/// before the colon resized so it stays in its column, or takes `: ` when the last
/// key has no value. In YAML a key with no quotes has a blank after its colon even
/// where the last entry has none, since `c:6` reads as one word.
///
/// A comment, a YAML tag or a YAML anchor between the last key and its value is
/// about that value alone, so no new entry copies it. A second anchor of one
/// name would also change what each later alias of it reads.
///
/// The comments about the last entry stay with it, the one on its line and the
/// lines below that it goes on over. When the last entry ends in a comma, so does
/// each new entry. Else a comma goes after the last entry's value and between the
/// new entries. In YAML a blank stands before the first of them where that value
/// is missing or a tag alone.
///
/// A record with no entries takes the new ones as `"key": value` joined by
/// `, `, in place of the blank space between its brackets. A comment there stays, and
/// the new entries go in behind it. Where the comment opens or ends a line, each of
/// them takes a line of its own.
///
/// A YAML mapping in block style has no brackets, so each new entry takes a line
/// of its own there, as `key: value` in the column of the mapping's first key.
/// The new lines go in below the last entry and the comments about it, and the
/// comments of the mapping itself end up below the new lines. The empty lines
/// under a block scalar such as `|+` are a part of its text, so the new lines go
/// in below them.
///
/// The edits are in text order and do not overlap, and no entries give no
/// edits. A mapping in block style takes one for each new entry, all at one
/// offset, since no comma there tells where an entry ends.
///
/// The error says why `record` takes no key, in words for the user. A node that
/// is no record takes none, and neither does a record whose entries all lack a
/// key. A RON struct takes no key that a field cannot have as its name, such as one
/// with a blank. A record needs brackets or the lines of block style, and a table's row
/// has neither, nor has the `a: 1` of the YAML list `[a: 1]`. A block scalar that
/// ends the file with no line break takes no line below it, since that would add
/// a line break to its text. Under `|-` or `>-` a text ends in none, so a new
/// line can follow.
///
/// See also:
/// - [`NodeRef::trailing_trivia`] for the comments that are about an entry.
pub fn insert_keys(
    record: &NodeRef,
    entries: &[(String, String)],
) -> Result<Vec<TextEdit>, &'static str> {
    insert_keys_like(record, entries, "")
}

/// The edits of [`insert_keys`], where a RON map with no entry spells each key as
/// [`ron_key`] does after `like`, the key of another map of its type.
pub(crate) fn insert_keys_like(
    record: &NodeRef,
    entries: &[(String, String)],
    like: &str,
) -> Result<Vec<TextEdit>, &'static str> {
    let open = record.open_bracket();
    if record.kind() != Kind::Record || (open.is_none() && !is_block(record)) {
        return Err(NO_PLACE);
    }
    if entries.is_empty() {
        return Ok(Vec::new());
    }

    if let (Some(open), None) = (&open, record.first_child()) {
        let end = record
            .close_bracket()
            .map_or(record.span().end, |close| close.start);
        return Ok(vec![first_entries(record, open.end..end, entries, like)]);
    }

    let last = iter::successors(record.first_child(), NodeRef::next_sibling)
        .filter(|entry| entry.key_span().is_some())
        .last()
        .ok_or(NO_PLACE)?;
    if open.is_none() {
        return insert_lines(record, &last, entries);
    }

    let text = record.doc().text();
    let neighbor = Neighbor::of(text, &last).ok_or(NO_PLACE)?;
    let mut inserted = String::new();
    for (index, (name, value)) in entries.iter().enumerate() {
        if index > 0 {
            inserted.push(',');
        }
        let key = new_key(record, &last, name)?;
        neighbor.write_entry(&mut inserted, &key, value);
    }

    let comma = comma_after(&last);
    let value_end = last.span().end;
    let at = insertion_point(&last, neighbor.lead);
    Ok(match last.separator() {
        Some(_) => vec![edit::insert(at, inserted + ",")],
        None if at == value_end => vec![edit::insert(at, format!("{comma}{inserted}"))],
        None => vec![
            edit::insert(value_end, comma.to_string()),
            edit::insert(at, inserted),
        ],
    })
}

/// The edit that puts `entries` into `record`, whose brackets hold `inside` and no
/// entry, with keys that a RON map spells as [`ron_key`] does after `like`.
///
/// The comments there stay, and the entries go in behind the last of them. They stay
/// on its line where no comment opens a line and no line break follows. Else each
/// entry takes a line of its own in [`first_column`].
///
/// In a record with no closing bracket a `/*` comment can lack its `*/` and would
/// swallow the entries, so they go in ahead of the comments there.
fn first_entries(
    record: &NodeRef,
    inside: Range<usize>,
    entries: &[(String, String)],
    like: &str,
) -> TextEdit {
    let doc = record.doc();
    let text = doc.text();
    let spelled = |lead: &str| plain(entries, doc.format(), like, lead);

    let comments = doc
        .tokens_in(inside.clone())
        .iter()
        .filter(|token| token.kind == TokenKind::Comment)
        .map(|token| token.span());
    let Some(last) = comments.clone().next_back() else {
        return TextEdit {
            range: inside,
            text: spelled(" "),
        };
    };

    let line_comment = !text[last.clone()].starts_with("/*");
    if record.close_bracket().is_none() && !line_comment {
        return edit::insert(inside.start, spelled(" "));
    }

    let breaks = doc.format().line_breaks();
    let blank = comments.rev().find_map(|comment| {
        let ahead = &text[inside.start..comment.start];
        let line_start = ahead.trim_end_matches([' ', '\t']);
        let opens_line = line_start.ends_with(breaks);
        opens_line.then(|| &ahead[line_start.len()..])
    });
    let rest = text[last.end..inside.end].trim_start_matches([' ', '\t']);
    let ends_line = line_comment || rest.starts_with(breaks) || rest.starts_with("\r\n");
    if blank.is_none() && !ends_line {
        return edit::insert(last.end, format!(" {}", spelled(" ")));
    }

    let at = match ends_line {
        true => inside.end - rest.len(),
        false => last.end,
    };
    // A break of another format, as a lone `\r` is in JSON, would leave the entries in
    // a `//` comment.
    let line_break = [&text[at..], text]
        .into_iter()
        .filter_map(first_break)
        .find(|found| found.ends_with(breaks))
        .unwrap_or("\n");
    let lead = format!("{line_break}{}", first_column(record, blank));
    edit::insert(at, format!("{lead}{}", spelled(&lead)))
}

/// The blank space that opens each line of the entries that go into `record`, which
/// has no entry to copy.
///
/// That is `comment`, the blank space in front of a comment in the record, where it
/// is deeper than the line on which the record starts. Else it is a step deeper than
/// that line. A step is as much as that line is deeper than the line of the nearest
/// container around the record that opens at another column, or two blanks where it is
/// no deeper.
fn first_column(record: &NodeRef, comment: Option<&str>) -> String {
    let holders = || iter::successors(record.parent(), NodeRef::parent);

    // A line that a quoted text of YAML runs on to can open left of the block that
    // holds the record, and the lines in brackets have to stand deeper than that.
    let own = opening_columns(record);
    let own = holders()
        .find(is_block)
        .map(|block| opening_columns(&block))
        .filter(|block| block.len() > own.len())
        .unwrap_or(own);

    let yaml = record.doc().format() == Format::Yaml;
    // YAML counts no tab as indentation.
    let deeper = |blank: &&str| blank.len() > own.len() && !(yaml && blank.contains('\t'));
    if let Some(blank) = comment.filter(deeper) {
        return blank.to_string();
    }

    let around = holders()
        .map(|holder| opening_columns(&holder))
        .find(|columns| *columns != own);
    let step = around.and_then(|around| own.strip_prefix(&around).map(str::to_string));
    own + step.as_deref().unwrap_or("  ")
}

/// The blank space that opens the line on which `node` starts.
///
/// The marks of YAML's block entries there, such as the dash of a list's item, count
/// as spaces, since what follows a mark stands in a block of its own.
fn opening_columns(node: &NodeRef) -> String {
    let doc = node.doc();
    let line = doc.line_before(node.span().start);
    let mut rest = line.trim_start_matches([' ', '\t']);
    while doc.format() == Format::Yaml
        && let Some(behind) = rest.strip_prefix(['-', '?', ':'])
        && behind.starts_with([' ', '\t'])
    {
        rest = behind.trim_start_matches([' ', '\t']);
    }
    line[..line.len() - rest.len()].replace(['-', '?', ':'], " ")
}

/// Whether `container` is a YAML mapping or list in block style, whose entries stand
/// on lines of their own.
///
/// The `a: 1` of the YAML list `[a: 1]` is a record with no bracket too, but it
/// stands between those of the list.
fn is_block(container: &NodeRef) -> bool {
    let bracketed = |parent: NodeRef| parent.open_bracket().is_some();
    container.doc().format() == Format::Yaml
        && container.open_bracket().is_none()
        && !container.parent().is_some_and(bracketed)
}

/// The edits of [`insert_keys`] for `record`, a YAML mapping in block style, whose
/// last entry with a key is `last`.
fn insert_lines(
    record: &NodeRef,
    last: &NodeRef,
    entries: &[(String, String)],
) -> Result<Vec<TextEdit>, &'static str> {
    let text = record.doc().text();
    let before = record.doc().line_before(record.span().start);
    if before.contains('\t') {
        return Err(NO_PLACE);
    }

    let at = line_end_below(last)?.max(last.trailing_trivia().end);
    let line_break = [&text[at..], text]
        .into_iter()
        .find_map(first_break)
        .unwrap_or("\n");
    let indent = " ".repeat(before.len());

    entries
        .iter()
        .map(|(name, value)| {
            let key = new_key(record, last, name)?;
            let line = format!("{line_break}{indent}{key}: {value}");
            Ok(edit::insert(at, line))
        })
        .collect()
}

/// The offset of the line end that new lines go in at below `last`, an entry of a
/// YAML mapping in block style.
///
/// That is the end of the line on which the entry ends, so a comment there stays
/// beside it. A block scalar after `|+` or `>+` holds the empty lines below it as
/// well, so the new lines go in below those.
///
/// Every such scalar but one after `|-` or `>-` ends in the line break of its last
/// line. Where the file ends with none, a line below would add it to the text.
fn line_end_below(last: &NodeRef) -> Result<usize, &'static str> {
    let text = last.doc().text();
    let end = last.entry_span().end;
    let (header, lines) = ending_scalar(last).unwrap_or_default();
    let Some(line) = text[end..].find(['\n', '\r']) else {
        return match lines && !header.contains('-') {
            true => Err(ENDS_IN_TEXT),
            false => Ok(text.len()),
        };
    };

    let at = end + line;
    if !header.contains('+') {
        return Ok(at);
    }
    let empty = opening_blank(&text[at..]).trim_end_matches([' ', '\t']);
    let last_break = if empty.ends_with("\r\n") { 2 } else { 1 };
    Ok(at + empty.len() - last_break)
}

/// The header of the block scalar that ends `entry`, an entry of a YAML mapping,
/// such as `|+`, and whether the scalar has a line of text, or `None` for an entry
/// that ends in anything else.
///
/// The tokens tell, since the scalar can be a key that a `?` opens or stand deep
/// inside the value. A comment on a line below the header ends the scalar.
fn ending_scalar(entry: &NodeRef) -> Option<(&str, bool)> {
    let doc = entry.doc();
    let text = doc.text();
    let span = entry.entry_span();
    let tokens = doc.tokens_in(span.clone());
    let header = tokens
        .iter()
        .rfind(|token| token.kind == TokenKind::Punct)?
        .span();
    let has_break = |end: usize| text[header.end..end].contains(['\n', '\r']);

    let ended = tokens
        .last()
        .is_some_and(|last| last.kind == TokenKind::Comment && has_break(last.span().start));
    let scalar = text[header.clone()].starts_with(['|', '>']) && !ended;
    scalar.then(|| (&text[header.clone()], has_break(span.end)))
}

/// The first line break of `text`, `\r\n` as one.
fn first_break(text: &str) -> Option<&str> {
    let at = text.find(['\n', '\r'])?;
    let len = if text[at..].starts_with("\r\n") { 2 } else { 1 };
    Some(&text[at..at + len])
}

/// The text of the key `name` that `record` gains after `last`, its last entry
/// with a key, or why `record` can have no such key, in words for the user.
///
/// The record can read an entry of that name through a YAML merge key. A loader
/// reads the keys `80` and `"80"` as two, so the key overrides that entry only when
/// it is spelled as at the anchor. A text there that would end early between
/// brackets is that of a string, which quotes keep the same.
fn new_key(record: &NodeRef, last: &NodeRef, name: &str) -> Result<String, &'static str> {
    let bracketed = record.open_bracket().is_some();
    let merged = record.child(name);
    let at_anchor = merged
        .as_ref()
        .and_then(key_text)
        .filter(|text| scalar_alike(text, bracketed));
    if let Some(text) = at_anchor {
        return Ok(text.to_string());
    }

    let neighbor = spelled_key(last);
    match record.doc().format() {
        Format::Ron => ron_key(record.form(), neighbor, name).ok_or(NO_NAME),
        format => Ok(spell(neighbor, name, format)),
    }
}

/// The key of `entry` as the text spells it, empty for an entry that has none.
pub(crate) fn spelled_key(entry: &NodeRef) -> &str {
    let span = entry.key_span();
    span.map_or("", |span| &entry.doc().text()[span])
}

/// `name` spelled as a key of a RON record in `form`, after the key `neighbor`, or
/// `None` where no field of a struct can have the name.
///
/// The keys of a map are values of one type. A query reads a string key by its
/// content and any other by its text, so after a key that is no string `name` goes
/// in as it stands where it is the text of such a value too. Else it goes in as a
/// string, or as a character where the last key is one.
pub(crate) fn ron_key(form: Form, neighbor: &str, name: &str) -> Option<String> {
    if form == Form::Fields {
        return ron::name(name).map(Cow::into_owned);
    }

    let read_by_text = |key: &str| {
        let doc = ron::read("key", Arc::from(key));
        let root = doc.root();
        doc.error_count() == 0 && root.kind() != Kind::String && root.span() == (0..key.len())
    };
    if read_by_text(neighbor) && read_by_text(name) {
        return Some(name.to_string());
    }

    let character = neighbor.starts_with('\'') && name.chars().count() == 1;
    let quote = if character { '\'' } else { '"' };
    let mut key = String::with_capacity(name.len() + 2);
    let _ = ron::write_quoted(&mut key, name, quote);
    Some(key)
}

/// The text of the key of `entry`, an entry of a YAML mapping, when it is a single
/// scalar on one line.
///
/// The key of an entry that a merge key brought in has its text at the anchor.
///
/// A `?` can open a key that is a list or a record, and an anchor or a tag stands
/// inside the span of its key. The tokens tell, since no node holds a key.
pub(crate) fn key_text(entry: &NodeRef) -> Option<&str> {
    let merged = |node: &NodeRef| node.original().filter(|_| node.form() == Form::Merged);
    let span = iter::successors(Some(entry.clone()), merged)
        .last()?
        .key_span()?;

    let doc = entry.doc();
    let text = &doc.text()[span.clone()];
    let scalar = doc.tokens_in(span).iter().all(|token| {
        matches!(
            token.kind,
            TokenKind::Key
                | TokenKind::KeyQuote
                | TokenKind::Escape
                | TokenKind::Number
                | TokenKind::Literal
        )
    });
    (scalar && !text.contains(['\n', '\r'])).then_some(text)
}

/// Whether `text`, a YAML scalar on one line, reads as the same scalar wherever
/// a write puts it, inside brackets when `bracketed`.
///
/// Brackets around a plain scalar end it at a comma or a bracket. A loader of
/// YAML 1.1 ends it at a `?` there too, and refuses one that starts with `:`,
/// such as `:8080`. A scalar whose first word is `---` or `...` ends a document
/// where it starts a line.
///
/// A text that starts with `!`, `|`, or `>` is the tag or the header of a value
/// with no text of its own, and takes in what follows its place.
pub(crate) fn scalar_alike(text: &str, bracketed: bool) -> bool {
    match text.as_bytes()[0] {
        b'"' | b'\'' => true,
        b'!' | b'|' | b'>' => false,
        first => {
            let marker = matches!(text.split([' ', '\t']).next(), Some("---" | "..."));
            let splits = first == b':' || text.contains([',', '?', '[', ']', '{', '}']);
            !marker && !(bracketed && splits)
        },
    }
}

/// The comma that parts `last`, an entry that ends in none, from the entries
/// added after it.
///
/// A blank stands before it in a YAML file where the entry ends in a colon or a
/// tag. A loader of YAML 1.1 can refuse the comma of `{b:, c: 1}`, and it reads
/// the one of `{b: !t, c: 1}` as a part of the tag.
fn comma_after(last: &NodeRef) -> &'static str {
    let doc = last.doc();
    if doc.format() != Format::Yaml {
        return ",";
    }

    let token = doc.tokens_in(last.entry_span()).last();
    match token.map(|token| &doc.text()[token.span()]) {
        Some(mark) if mark == ":" || mark.starts_with('!') => " ,",
        _ => ",",
    }
}

/// The edits that delete `node`'s entry from its container.
///
/// The entry goes with the comments that travel with it and with one
/// separator. An entry with entries after it goes up to the next one's
/// chunk, so the next entry takes its line and its indent, and a comment
/// above the next entry stays with it.
///
/// Where the entry shares its line with something before it, such a comment
/// keeps a line of its own. Beside the entry before, it would read as a comment
/// about that one, and YAML takes no `#` right behind a bracket.
///
/// The last entry goes from the end of the chunk before it. When it had no
/// comma after it, the entry before it loses its comma too, so a container
/// that ended with no comma still does. That comma gives way to a space
/// when a comment follows it on its line, so the comment keeps its column.
///
/// Where the chunk before the last entry ends in a `//` or a `#` comment and
/// the closing bracket stands on the entry's own line, the comment would swallow
/// the bracket. There the bracket takes the entry's line and its indent.
///
/// An only entry takes everything between its container's brackets. In a
/// container that lacks a bracket, such as the list of an NDJSON file's
/// records, it takes its own chunk.
///
/// In a YAML file the mark of an entry goes with it, such as the dash of a
/// list's item, and so do its tag and its anchor. An alias of that anchor stays.
/// An entry of a block takes its whole lines, and an only one leaves `[]` or
/// `{}`, since a block with no entry reads as null.
///
/// The edits are in text order and do not overlap. Answers `None` for the
/// root, which no container holds, and for an entry that a YAML merge key brings
/// in, whose text stands at the anchor.
///
/// See also:
/// - [`NodeRef::chunk_span`] for the comments that travel with an entry.
pub fn delete_entry(node: &NodeRef) -> Option<Vec<TextEdit>> {
    let parent = node.parent().filter(|_| node.form() != Form::Merged)?;
    let doc = node.doc();
    let own = node.written_start()..node.chunk_span().end;
    if doc.format() == Format::Yaml && parent.open_bracket().is_none() {
        return Some(delete_from_block(node, &parent, own));
    }
    if let Some(next) = node.next_written() {
        return Some(vec![removal(up_to(own, &next))]);
    }

    let Some(previous) = node.previous_written() else {
        let range = match (parent.open_bracket(), parent.close_bracket()) {
            (Some(open), Some(close)) => open.end..close.start,
            _ => own,
        };
        return Some(vec![removal(range)]);
    };

    let mut edits = Vec::new();
    if node.separator().is_none() {
        edits.extend(drop_comma(&previous));
    }

    let before = previous.chunk_span().end;
    let swallows = ends_in_line_comment(&previous) && !doc.line_after(own.end).trim().is_empty();
    // A tag, an anchor or a `?` of a YAML entry stands in front of its chunk.
    let start = match doc.tokens_in(before..own.end).first() {
        Some(first) if swallows => first.start as usize,
        _ => before,
    };
    edits.push(removal(start..own.end));
    Some(edits)
}

/// The range that a deletion takes for an entry at `own` with `next` after it.
///
/// It ends where `next` starts, so `next` takes the entry's place. A comment above
/// `next` stays off a line that the entry shares with something before it.
fn up_to(own: Range<usize>, next: &NodeRef) -> Range<usize> {
    let doc = next.doc();
    let upto = next.written_start();
    let first = doc.tokens_in(upto..upto + 1).first();
    let commented = first.is_some_and(|token| token.kind == TokenKind::Comment);
    let shares_line = !doc.line_before(own.start).trim().is_empty();

    match commented && shares_line {
        true => doc.text()[..own.start].trim_end().len()..own.end,
        false => own.start..upto,
    }
}

/// The edits that take `node`, whose text is at `own`, out of `block`, a YAML block or
/// the documents of a file, with the lines it stands on.
fn delete_from_block(node: &NodeRef, block: &NodeRef, own: Range<usize>) -> Vec<TextEdit> {
    let previous = node.previous_written();
    // The next document can need the `...` and the directives above it. So one that
    // comes after another goes with what stands above it, and leaves what stands below.
    let upwards = previous.is_some() && block.form() == Form::Documents;
    let range = match (previous, node.next_written().filter(|_| !upwards)) {
        (None, None) => return emptied(block, own),
        (Some(previous), None) => behind(&previous, own.end),
        (_, Some(next)) => lines_up_to(own, &next),
    };
    vec![removal(range)]
}

/// The lines of an entry of a YAML block at `own` with `next` after it, up to those of
/// `next`.
///
/// The first entry of a block can open on the line of what holds the block, as the `a`
/// of `- a: 1` does. There `next` takes its place on the line.
///
/// The text below a `...` reads by itself. So a first document that ends in one goes
/// with everything above that text, its directives too, and leaves those of `next`.
/// Where no `...` ends it, its directives stay above the `---` of `next`.
fn lines_up_to(own: Range<usize>, next: &NodeRef) -> Range<usize> {
    let doc = next.doc();
    let text = doc.text();
    let range = match doc.tokens_in(own.end..next.written_start()).last() {
        Some(mark) => {
            let below = mark.end as usize;
            after_bom(text)..below + opening_blank(&text[below..]).len()
        },
        None => up_to(own, next),
    };

    let line_start = |at: usize| {
        let line = doc.line_before(at);
        line.trim().is_empty().then(|| at - line.len())
    };
    match line_start(range.start) {
        Some(start) => start..line_start(range.end).unwrap_or(range.end),
        None => range,
    }
}

/// The range that a deletion takes for the entry of a YAML block that ends at `end`,
/// from the end of `previous`, the entry before it.
///
/// Where `previous` ends in a block scalar, the entry goes with its whole lines, since
/// the scalar needs its line break. The scalar can have blank lines as its text too.
/// After `|+` or `>+` that is every one below it, so those above the entry stay. Those
/// below the entry go where the scalar would take them, which is after such a header
/// and where one has spaces, since any scalar takes a line of more spaces than its
/// indent.
fn behind(previous: &NodeRef, end: usize) -> Range<usize> {
    let doc = previous.doc();
    let text = doc.text();
    let above = previous.chunk_span().end;
    let scalar = ending_scalar(previous).filter(|_| previous.trailing_trivia().is_empty());
    let Some((header, _)) = scalar else {
        return above..end;
    };

    let next_line = |at: usize| {
        let end = at + doc.line_after(at).len();
        end + first_break(&text[end..]).map_or(0, str::len)
    };
    let last_break = |blank: &str| blank.rfind(['\n', '\r']).map_or(0, |at| at + 1);
    let keeps = header.contains('+');
    let start = match keeps {
        true => above + last_break(opening_blank(&text[above..])),
        false => next_line(above),
    };

    let end = next_line(end);
    let below = opening_blank(&text[end..]);
    let blank_lines = match end + below.len() == text.len() {
        true => below,
        false => &below[..last_break(below)],
    };
    match keeps || blank_lines.contains(' ') {
        true => start..end + blank_lines.len(),
        false => start..end,
    }
}

/// The edits that take `range`, the only entry of the YAML block `block`, and leave the
/// empty container in brackets.
///
/// The brackets go in behind what holds the block, in front of a comment there. They
/// take the entry's place where nothing holds the block, as in a document with no
/// `---`, and where the comment would swallow the rest of the entry's line. A pair in
/// the brackets of a list can have such a rest.
fn emptied(block: &NodeRef, range: Range<usize>) -> Vec<TextEdit> {
    let doc = block.doc();
    let brackets = match block.kind() {
        Kind::Record => "{}",
        _ => "[]",
    };

    let before = doc.tokens_in(0..range.start);
    let holder = before
        .iter()
        .rfind(|token| token.kind != TokenKind::Comment)
        .filter(|token| &doc.text()[token.span()] != "...");
    let ends_line = doc.line_after(range.end).trim().is_empty();
    match (holder, before.last()) {
        (Some(holder), Some(last)) if ends_line || holder.end == last.end => vec![
            edit::insert(holder.end as usize, format!(" {brackets}")),
            removal(last.end as usize..range.end),
        ],
        _ => vec![TextEdit {
            range,
            text: brackets.to_string(),
        }],
    }
}

/// The edits that sort the entries of `node` by key, and those of every
/// record inside it.
///
/// Each entry moves with its chunk, so it keeps the spaces before its colon
/// and its comments, while the blank space between entries stays in place.
/// Keys compare by their bytes, and entries with equal keys keep their
/// order.
///
/// Commas change only where the new order needs them. The entry that leaves
/// the last place takes a comma, and the entry that takes that place loses
/// its own, unless the container ends in a comma. A dropped comma gives way
/// to a space when a comment follows it on its line. An added comma takes
/// the place of a space when two or more stand before such a comment. Either
/// way the comment keeps its column.
///
/// A list keeps the order of its elements. So does a container the text
/// opens with no bracket, such as a table's row, which must stay under its
/// header. A YAML file keeps the order of every container, since an alias reads
/// the last anchor of its name above it.
///
/// The edits are in text order and do not overlap. A node already in order
/// gives none, and so does a scalar.
///
/// See also:
/// - [`NodeRef::chunk_span`] for the comments that move with an entry.
pub fn sort_keys(node: &NodeRef) -> Vec<TextEdit> {
    sorted_keys(node).edits
}

/// The sort of [`sort_keys`], with the places where it changed the comma
/// after an entry of `node`.
///
/// The records inside `node` change their commas by the same rules, but
/// their slots can move with them, so their changes go unreported.
pub fn sorted_keys(node: &NodeRef) -> Reorder {
    let mut sorted = Reorder::default();
    reorder(
        node,
        true,
        &|a, b| a.key().cmp(&b.key()),
        &mut sorted.edits,
        Some(&mut sorted.commas),
    );
    sorted
}

/// The edits that sort the elements of `list` by value.
///
/// Elements compare in the total order a query's `sort` step uses. Each
/// element moves with its comments, and commas change by the rules of
/// [`sort_keys`]. The insides of the elements stay as they are.
///
/// A node that is no list gives no edits, and neither does a list the text
/// opens with no bracket, such as an NDJSON file's records, or a list of a YAML
/// file, where an alias has to stay below its anchor.
///
/// See also:
/// - [`Value::sort_cmp`] for the order.
pub fn sort_values(list: &NodeRef) -> Vec<TextEdit> {
    sorted_values(list).edits
}

/// The sort of [`sort_values`], with the places where it changed the comma
/// after an element of `list`.
pub fn sorted_values(list: &NodeRef) -> Reorder {
    let mut sorted = Reorder::default();
    if list.kind() != Kind::List {
        return sorted;
    }

    let order = |a: &NodeRef, b: &NodeRef| Value::from(a.clone()).sort_cmp(&Value::from(b.clone()));
    reorder(
        list,
        false,
        &order,
        &mut sorted.edits,
        Some(&mut sorted.commas),
    );
    sorted
}

/// The edits that rewrite `doc`'s text in the canonical layout.
///
/// Only the blank space between tokens changes, so every token keeps its
/// bytes. A number and a string stay as typed, and a broken file formats
/// around its errors.
///
/// The edits are in text order and do not overlap, so a caller can apply
/// them as one change. A file already in the layout gives none, and so does
/// a table or a YAML file, which the layout does not cover.
///
/// See also:
/// - [`layout::gaps`] for the layout and the rules it follows.
pub fn format(doc: &Arc<Doc>) -> Vec<TextEdit> {
    let text = doc.text();
    layout::gaps(doc)
        .into_iter()
        .filter(|gap| gap.text != text[gap.span.clone()])
        .map(|gap| TextEdit {
            range: gap.span,
            text: gap.text,
        })
        .collect()
}

/// `entries` as `"key": value` joined by a comma and `lead`, as a record with no
/// entry to copy takes them in a file in `format`.
///
/// A RON file gets each key as [`ron_key`] spells it after `neighbor`.
fn plain(entries: &[(String, String)], format: Format, neighbor: &str, lead: &str) -> String {
    let mut text = String::new();
    for (index, (name, value)) in entries.iter().enumerate() {
        if index > 0 {
            text.push(',');
            text.push_str(lead);
        }
        if format == Format::Ron {
            text.push_str(&ron_key(Form::Map, neighbor, name).unwrap_or_default());
        } else {
            let _ = json::write_string(&mut text, name);
        }
        text.push_str(": ");
        text.push_str(value);
    }
    text
}

/// The offset where new entries go in after `last`, a record's last entry, whose
/// [`Neighbor::lead`] is `lead`.
///
/// Entries on lines of their own go in at the end of the line where the comments
/// about `last` end, so each comment stays with `last`.
///
/// Where a comment could swallow them, entries go in right after `last`. That is on
/// the line they share with it, which a `//` or a `#` comment can end, and at the
/// end of the text, where a `/*` comment can lack its `*/`.
fn insertion_point(last: &NodeRef, lead: &str) -> usize {
    let after = last.entry_span().end;
    if !lead.contains('\n') {
        return after;
    }

    let doc = last.doc();
    let below = last.trailing_trivia().end;
    if below == doc.text().len() {
        return after;
    }
    line_end(doc, below).unwrap_or(below)
}

/// The end of the line that offset `at` of `doc`'s text is on, before its line
/// break, or `None` when anything but blank space and comments stands before
/// it.
///
/// The tokens tell where a comment ends, since YAML and JSON5 end one at line
/// breaks other than `\n` too. One that opens with `/*` has to end on the line.
/// Where the text ends with no line break, only a line comment ends the line.
fn line_end(doc: &Doc, mut at: usize) -> Option<usize> {
    let text = doc.text();
    loop {
        match text.as_bytes().get(at..)? {
            [b' ' | b'\t', ..] => at += 1,
            [b'\r', b'\n', ..] | [b'\n', ..] => return Some(at),
            _ => {
                let token = doc.tokens_in(at..at + 1).first()?;
                if token.kind != TokenKind::Comment {
                    return None;
                }

                let comment = &text[token.span()];
                at = token.span().end;
                if !comment.starts_with("/*") {
                    return Some(at);
                }
                if comment.contains('\n') {
                    return None;
                }
            },
        }
    }
}

/// The start of the run of blank space in `text` that ends at offset `end`.
fn blank_start(text: &str, end: usize) -> usize {
    text[..end].trim_end_matches([' ', '\t', '\n', '\r']).len()
}

/// The run of blank space that `text` starts with.
fn opening_blank(text: &str) -> &str {
    let rest = text.trim_start_matches([' ', '\t', '\n', '\r']);
    &text[..text.len() - rest.len()]
}

/// `name` spelled as a key in the quotes of `neighbor`, the key of the entry
/// before it.
///
/// A bare neighbor leaves `name` bare only when it is a plain name, which
/// every dialect that takes bare keys reads as one. In a YAML file a name that
/// [`is_yaml_word`] holds for takes double quotes there.
///
/// Between single quotes YAML spells a quote as two and reads a `\` as it
/// stands. A name with a line break needs an escape, so in a YAML file it takes
/// double quotes there.
fn spell(neighbor: &str, name: &str, format: Format) -> String {
    let mut key = String::with_capacity(name.len() + 2);
    let quote = neighbor.chars().next().filter(|c| matches!(c, '"' | '\''));
    let bare = shape::is_plain(name) && !(format == Format::Yaml && is_yaml_word(name));
    let _ = match quote {
        Some('\'') if format != Format::Yaml => json::write_quoted(&mut key, name, '\''),
        Some('\'') if !name.contains(char::is_control) => {
            write!(key, "'{}'", name.replace('\'', "''"))
        },
        None if bare => key.write_str(name),
        _ => json::write_string(&mut key, name),
    };
    key
}

/// Whether a YAML loader can read `name` without quotes as a null or a bool, also
/// where it is a key.
///
/// YAML 1.1, which many loaders follow, counts `yes`, `no`, `on` and `off` as bools,
/// and some loaders take each word in any mix of case. It counts `y` and `n` too. Most
/// loaders read those two as text, but not all of them do.
fn is_yaml_word(name: &str) -> bool {
    ["null", "true", "false", "yes", "no", "on", "off", "y", "n"]
        .iter()
        .any(|word| name.eq_ignore_ascii_case(word))
}

/// `blank`, the blanks and tabs between the key `key` and its colon, for the
/// key `spelled` in its place, with spaces resized so the colon stays in its
/// column.
///
/// The spaces stay at least one wide. A colon with none before it stays right
/// after its key, and a tab keeps `blank` as it is.
fn aligned<'a>(blank: &'a str, key: &str, spelled: &str) -> Cow<'a, str> {
    if blank.is_empty() || blank.contains('\t') {
        return Cow::Borrowed(blank);
    }
    let column = key.chars().count() + blank.len();
    Cow::Owned(" ".repeat(column.saturating_sub(spelled.chars().count()).max(1)))
}

/// The edit that takes the comma after `entry`, or `None` for an entry with
/// no comma after it.
///
/// The comma gives way to one space when a comment follows it on its line,
/// so the comment keeps its column.
fn drop_comma(entry: &NodeRef) -> Option<TextEdit> {
    let comma = entry.separator()?;
    let text = match entry.line_comments().is_empty() {
        true => String::new(),
        false => " ".to_string(),
    };
    Some(TextEdit { range: comma, text })
}

/// The edit that deletes `range`.
fn removal(range: Range<usize>) -> TextEdit {
    TextEdit {
        range,
        text: String::new(),
    }
}

/// Adds to `out` the edits that sort the entries of `node` by `order`, and
/// with `deep` those of every container inside it, and to `commas` the
/// comma changes of `node`'s own slots.
///
/// Each slot, the chunk of the entry the source has there, takes the chunk
/// of the entry the order puts there, with that entry's own edits spliced
/// in and its comma fixed for the slot.
///
/// A container the text opens with no bracket keeps its order. A table's
/// row must stay under its header, and the entries of an NDJSON file take no
/// commas.
///
/// Every container of a YAML file keeps its order too. An alias reads the last
/// anchor of its name above it, so an entry that moves past another can read
/// another value or none.
fn reorder(
    node: &NodeRef,
    deep: bool,
    order: &dyn Fn(&NodeRef, &NodeRef) -> Ordering,
    out: &mut Vec<TextEdit>,
    mut commas: Option<&mut Vec<(usize, CommaChange)>>,
) {
    let children: Vec<NodeRef> =
        iter::successors(node.first_child(), NodeRef::next_sibling).collect();
    let local: Vec<Vec<TextEdit>> = children
        .iter()
        .map(|child| {
            let mut edits = Vec::new();
            if deep {
                reorder(child, deep, order, &mut edits, None);
            }
            edits
        })
        .collect();

    let mut sorted: Vec<usize> = (0..children.len()).collect();
    if node.open_bracket().is_some() && node.doc().format() != Format::Yaml {
        sorted.sort_by(|&a, &b| order(&children[a], &children[b]));
    }
    if sorted.is_sorted() {
        out.extend(local.into_iter().flatten());
        return;
    }

    let text = node.doc().text();
    let chunks: Vec<Range<usize>> = children.iter().map(NodeRef::chunk_span).collect();
    let trailing = children
        .last()
        .is_some_and(|last| last.separator().is_some());
    for (slot, &index) in sorted.iter().enumerate() {
        let comma = slot + 1 < children.len() || trailing;
        let change = comma_change(&children[index], comma);
        if let (Some(change), Some(commas)) = (change, commas.as_deref_mut()) {
            commas.push((chunks[slot].start, change));
        }

        let mut moved = piece(
            text,
            &children[index],
            &chunks[index],
            &local[index],
            change,
        );
        // A comment that runs to the end of its line would swallow the text
        // after its new slot, such as a closing bracket on the last line.
        if ends_in_line_comment(&children[index])
            && line_end(node.doc(), chunks[slot].end).is_none()
        {
            moved.push('\n');
        }
        if moved != text[chunks[slot].clone()] {
            out.push(TextEdit {
                range: chunks[slot].clone(),
                text: moved,
            });
        }
    }
}

/// How the comma after `entry` changes in a slot that takes a comma when
/// `comma` holds, or `None` when the entry already fits the slot.
fn comma_change(entry: &NodeRef, comma: bool) -> Option<CommaChange> {
    match (entry.separator().is_some(), comma) {
        (true, false) => Some(CommaChange::Dropped),
        (false, true) => Some(CommaChange::Added),
        _ => None,
    }
}

/// The text of `chunk`, the chunk of `entry`, with `edits` spliced in, and
/// the comma after the entry's value added or dropped by `change`.
fn piece(
    text: &str,
    entry: &NodeRef,
    chunk: &Range<usize>,
    edits: &[TextEdit],
    change: Option<CommaChange>,
) -> String {
    let fix = match change {
        Some(CommaChange::Dropped) => drop_comma(entry),
        Some(CommaChange::Added) => Some(add_comma(text, entry)),
        None => None,
    };

    let mut spliced = String::with_capacity(chunk.len() + 1);
    let mut at = chunk.start;
    for edit in edits.iter().chain(&fix) {
        spliced.push_str(&text[at..edit.range.start]);
        spliced.push_str(&edit.text);
        at = edit.range.end;
    }
    spliced.push_str(&text[at..chunk.end]);
    spliced
}

/// The edit that puts a comma after the value of `entry`, an entry with no
/// comma after it.
///
/// The comma takes the place of a space when two or more stand between the
/// value and a comment on its line, so the comment keeps its column.
fn add_comma(text: &str, entry: &NodeRef) -> TextEdit {
    let end = entry.span().end;
    let spaces = text[entry.line_comments()]
        .bytes()
        .take_while(|&byte| byte == b' ')
        .count();
    let range = match spaces >= 2 {
        true => end..end + 1,
        false => end..end,
    };
    TextEdit {
        range,
        text: ",".to_string(),
    }
}

/// Whether the chunk of `entry` ends in a comment that runs to the end of
/// its line, as `//` and `#` comments do.
fn ends_in_line_comment(entry: &NodeRef) -> bool {
    let doc = entry.doc();
    doc.tokens_in(entry.trailing_trivia())
        .last()
        .is_some_and(|comment| !doc.text()[comment.span()].starts_with("/*"))
}

#[cfg(test)]
mod tests {
    use super::{
        CommaChange, NO_NAME, NO_PLACE, Reorder, delete_entry, format, insert_keys, replace_value,
        sort_keys, sort_values, sorted_keys, sorted_values,
    };
    use crate::{
        doc::{
            Doc, DocBuilder, Format, NodeRef,
            csv::{self, CsvOptions},
            json::{self, Dialect},
            ron,
        },
        edit::{self, TextEdit},
        fixtures::{SETTINGS_JSONC, STOAT_JSON},
        value::Scalar,
    };
    use std::{iter, sync::Arc};

    /// The board's `settings.jsonc` with the keys of `$.editor` sorted, as
    /// the StructStyleEdits board draws it after the sort.
    const SORTED_SETTINGS: &str = r#"{
  // editor
  "editor": {
    "font_size"   : 13,
    "line_numbers": "relative",
    "tab_width"   : 4,
    "wrap"        : true    // soft wrap
  },

  "theme": "ermine_night"
}
"#;

    /// The StructStyleEdits board's minified object after `= f`.
    const FORMATTED: &str = r#"{
  "a": 1,
  "b": 2,
  "c": { "y": 9, "z": 0 }
}
"#;

    /// A text takes the place of a value's own on the line it has, a JSON key
    /// with no colon gains one, and an empty cell takes the text alone.
    #[test]
    fn a_new_text_brings_what_its_entry_lacks() {
        let in_json = |text: &str| {
            let doc = json::read("t.json", Arc::from(text), Dialect::Json);
            let value = doc.root().first_child().expect("the record has an entry");
            apply(text, &replace_value(&value, "6").expect("an edit"))
        };
        let table = "a,b\n1,\n";
        let cell = csv::parse("t.csv", Arc::from(table), CsvOptions::default())
            .expect("the csv reads")
            .record(0)
            .and_then(|row| row.child("b"))
            .expect("the row has the cell");

        assert_eq!(
            [
                in_json(r#"{"a": [1, 2]}"#),
                in_json("{\"a\":\n[1, 2]}"),
                in_json(r#"{"a":}"#),
                in_json(r#"{"a"}"#),
                apply(table, &replace_value(&cell, "6").expect("an edit")),
            ],
            [
                r#"{"a": 6}"#,
                "{\"a\":\n6}",
                r#"{"a":6}"#,
                r#"{"a": 6}"#,
                "a,b\n1,6\n"
            ]
        );
    }

    /// A field of a struct has a name. A key of a map is a value, and the last key
    /// tells whether that is a string, a character, or a value read by its text.
    #[test]
    fn a_ron_record_takes_a_key_of_its_own_kind() {
        let keyed = |text: &str, key: &str| {
            let doc = ron::read("t.ron", Arc::from(text));
            let edits = insert_keys(&doc.root(), &[(key.to_string(), "2".to_string())]);
            edits.map(|edits| apply(text, &edits))
        };

        assert_eq!(
            [
                keyed("(a: 1)", "line-height"),
                keyed("(a: 1)", "true"),
                keyed("(a: 1)", "a b"),
                keyed("{Island: 1}", "Toast"),
                keyed("{Island: 1}", "a b"),
                keyed("{Island: 1}", "Toast // b"),
                keyed("{Island: 1}", "(3"),
                keyed("{(1, 2): 1}", "(3, 4)"),
                keyed("{(1, 2,): 1}", "(3, 4,)"),
                keyed("{r\"a\": 1}", "b"),
                keyed("{'a': 1}", "'"),
                keyed("{'a': 1}", "bc"),
                keyed("{}", "\u{1b}"),
            ],
            [
                Ok("(a: 1, r#line-height: 2)"),
                Ok("(a: 1, r#true: 2)"),
                Err(NO_NAME),
                Ok("{Island: 1, Toast: 2}"),
                Ok("{Island: 1, \"a b\": 2}"),
                Ok("{Island: 1, \"Toast // b\": 2}"),
                Ok("{Island: 1, \"(3\": 2}"),
                Ok("{(1, 2): 1, (3, 4): 2}"),
                Ok("{(1, 2,): 1, (3, 4,): 2}"),
                Ok("{r\"a\": 1, \"b\": 2}"),
                Ok("{'a': 1, '\\'': 2}"),
                Ok("{'a': 1, \"bc\": 2}"),
                Ok("{\"\\u{1b}\": 2}"),
            ]
            .map(|text| text.map(str::to_string))
        );
    }

    /// A record's only entry has no comma before it, so the blank after its colon
    /// tells whether the commas of the new entries take one. A record of two entries
    /// shows it by the comma between them.
    #[test]
    fn a_minified_record_takes_a_minified_entry() {
        let cases = [
            (r#"{"a":1}"#, r#"{"a":1,"b":2,"c":3}"#),
            ("{a:1}", "{a:1,b:2,c:3}"),
            (r#"{"a":}"#, r#"{"a":, "b": 2, "c": 3}"#),
            (r#"{"a": 1}"#, r#"{"a": 1, "b": 2, "c": 3}"#),
            (r#"{"a":  1}"#, r#"{"a":  1, "b":  2, "c":  3}"#),
            (r#"{ "a": 1 }"#, r#"{ "a": 1, "b": 2, "c": 3 }"#),
            (r#"{/* a */"a": 1,}"#, r#"{/* a */"a": 1, "b": 2, "c": 3,}"#),
            (r#"{"a": 1,"z": 1}"#, r#"{"a": 1,"z": 1,"b": 2,"c": 3}"#),
        ];
        assert_eq!(
            cases.map(|(text, _)| inserted(text, &[("b", "2"), ("c", "3")])),
            cases.map(|(_, edited)| edited.to_string()),
        );
    }

    /// A new entry lines up with the comment in front of the last one. Entries that
    /// share a line go on sharing it.
    #[test]
    fn an_entry_starts_a_line_as_the_comment_before_its_neighbor_does() {
        let cases = [
            (
                "{\n  /* a */ \"a\": 1 // one\n}",
                "{\n  /* a */ \"a\": 1, // one\n  \"b\": 2\n}",
            ),
            (
                "{\n  /* a\n */ /* a */ \"a\": 1\n}",
                "{\n  /* a\n */ /* a */ \"a\": 1,\n  \"b\": 2\n}",
            ),
            (
                "{\n  /* a */ \"a\": 1\n    // on\n}",
                "{\n  /* a */ \"a\": 1,\n    // on\n  \"b\": 2\n}",
            ),
            (
                "{\n  \"z\": 0, /* a */ \"a\": 1\n}",
                "{\n  \"z\": 0, /* a */ \"a\": 1, \"b\": 2\n}",
            ),
            (
                "{\n  \"z\": 0\n  , \"a\": 1\n}",
                "{\n  \"z\": 0\n  , \"a\": 1, \"b\": 2\n}",
            ),
        ];
        assert_eq!(
            cases.map(|(text, _)| inserted(text, &[("b", "2")])),
            cases.map(|(_, edited)| edited.to_string()),
        );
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

    /// A new entry has a colon of its own and takes only the blank space around
    /// its neighbor's, so a comment there stays with the neighbor alone.
    #[test]
    fn an_entry_takes_only_blank_space_around_a_colon() {
        assert_eq!(
            [
                inserted("{\"a\" /* key */ : /* one */ 1}", &[("long", "2")]),
                inserted("{\n  \"a\": // one\n    1\n}", &[("b", "2")]),
                inserted("{\"a\" 1}", &[("b", "2")]),
            ],
            [
                "{\"a\" /* key */ : /* one */ 1, \"long\": 2}",
                "{\n  \"a\": // one\n    1,\n  \"b\": 2\n}",
                "{\"a\" 1, \"b\": 2}",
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

    /// A comment beside the last entry stays there, also where it runs past the
    /// line or the bracket closes on it. One that ends a line the entries share
    /// follows them, and so does one that nothing closes.
    #[test]
    fn a_trailing_comment_stays_on_its_line() {
        assert_eq!(
            [
                inserted("{\n  \"a\": 1 // one\n}", &[("b", "2")]),
                inserted("{\n  \"a\": 1, /* one */\n}", &[("b", "2")]),
                inserted("{\n  \"a\": 1 /* one */ }", &[("b", "2")]),
                inserted("{\n  \"a\": 1 /* one\n  two */\n}", &[("b", "2")]),
                inserted("{\n  \"a\": 1 /* one\n  two */ // three\n}", &[("b", "2")]),
                inserted("{\"a\": 1 // one\n}", &[("b", "2")]),
                inserted("{\n  \"a\": 1 /* one\n}", &[("b", "2")]),
            ],
            [
                "{\n  \"a\": 1, // one\n  \"b\": 2\n}",
                "{\n  \"a\": 1, /* one */\n  \"b\": 2,\n}",
                "{\n  \"a\": 1, /* one */\n  \"b\": 2 }",
                "{\n  \"a\": 1, /* one\n  two */\n  \"b\": 2\n}",
                "{\n  \"a\": 1, /* one\n  two */ // three\n  \"b\": 2\n}",
                "{\"a\": 1, \"b\": 2 // one\n}",
                "{\n  \"a\": 1,\n  \"b\": 2 /* one\n}",
            ]
        );
    }

    /// A block comment of RON holds others, and ends at its own `*/`.
    #[test]
    fn a_nested_comment_of_ron_stays_on_its_line() {
        let text = "(\n  a: 1 /* one /* two */ */\n)";
        let doc = ron::read("t.ron", Arc::from(text));
        let edits = insert_keys(&doc.root(), &[("b".to_string(), "2".to_string())]);
        assert_eq!(
            apply(text, &edits.expect("the root takes keys")),
            "(\n  a: 1, /* one /* two */ */\n  b: 2\n)"
        );
    }

    /// JSON5 ends a `//` comment at a lone `\r`, U+2028, and U+2029 too, so the
    /// bracket after one closes the record.
    #[test]
    fn a_json5_comment_ends_above_the_new_entry() {
        let breaks = ["\r", "\u{2028}", "\u{2029}"];
        assert_eq!(
            breaks.map(|end| inserted(&format!("{{\n  a: 1 // one{end}}}\n"), &[("b", "2")])),
            breaks.map(|end| format!("{{\n  a: 1, // one\n  b: 2{end}}}\n"))
        );
    }

    /// A comment that goes on over the lines below its entry stays with that entry
    /// when a key goes in after it, when the entry goes, and when it moves.
    #[test]
    fn a_comment_over_two_lines_stays_with_its_entry() {
        let text = "{\n  \"b\": 1, // b\n          // on\n  // end\n}";
        let pair = "{\n  \"b\": 1, // b\n          // on\n  \"a\": 2\n}";
        assert_eq!(
            [
                inserted(text, &[("c", "3")]),
                deleted(pair, |root| root.child("b")),
                keys_sorted(pair),
                keys_sorted("{\n  \"b\": 1,\n    // b\n  \"a\": 2  \n    // a\n}"),
            ],
            [
                "{\n  \"b\": 1, // b\n          // on\n  \"c\": 3,\n  // end\n}",
                "{\n  \"a\": 2\n}",
                "{\n  \"a\": 2,\n  \"b\": 1  // b\n          // on\n}",
                "{\n  \"a\": 2,  \n    // a\n  \"b\": 1\n    // b\n}",
            ]
        );

        let breaks = ["\n", "\r", "\u{2028}", "\u{2029}"];
        assert_eq!(
            breaks.map(|end| inserted(&format!("{{\n  a: 1{end}    // on{end}}}"), &[("b", "2")])),
            breaks.map(|end| format!("{{\n  a: 1,{end}    // on\n  b: 2{end}}}"))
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

    /// A comment in an empty record stays. The entries go in behind it on its line, or
    /// on lines of their own where it has its line to itself or runs to the end of it.
    #[test]
    fn a_comment_in_an_empty_record_stays_before_its_entries() {
        let cases = [
            ("{ /* a */ }", "{ /* a */ \"b\": 2, \"c\": 3 }"),
            ("{/* a\n */}", "{/* a\n */ \"b\": 2, \"c\": 3}"),
            ("{ // a\n}", "{ // a\n  \"b\": 2,\n  \"c\": 3\n}"),
            (
                "{\r\n\t// a\r\n}",
                "{\r\n\t// a\r\n\t\"b\": 2,\r\n\t\"c\": 3\r\n}",
            ),
            (
                "{\n  // a\n\n    /* b */ }",
                "{\n  // a\n\n    /* b */\n    \"b\": 2,\n    \"c\": 3 }",
            ),
            (
                "{\n    /* a */ /* b */  \n}",
                "{\n    /* a */ /* b */  \n    \"b\": 2,\n    \"c\": 3\n}",
            ),
            (
                "{ /* a\n */ /* b */\n}",
                "{ /* a\n */ /* b */\n  \"b\": 2,\n  \"c\": 3\n}",
            ),
            ("{\n// a\n}", "{\n// a\n  \"b\": 2,\n  \"c\": 3\n}"),
            ("{ // a", "{ // a\n  \"b\": 2,\n  \"c\": 3"),
            ("{ /* a", "{\"b\": 2, \"c\": 3 /* a"),
        ];
        assert_eq!(
            cases.map(|(text, _)| inserted(text, &[("b", "2"), ("c", "3")])),
            cases.map(|(_, after)| after),
        );
    }

    /// Entries on lines of their own stand as much deeper than their record's line as
    /// that stands deeper than the lines around it. Two blanks do where it does not.
    #[test]
    fn a_first_entry_takes_the_step_of_the_lines_around_its_record() {
        let cases = [
            (
                "{\n    \"a\": { // a\n    }\n}",
                "{\n    \"a\": { // a\n        \"b\": 2\n    }\n}",
            ),
            (
                "{\n\t\"a\": [{ // a\n\t}]\n}",
                "{\n\t\"a\": [{ // a\n\t\t\"b\": 2\n\t}]\n}",
            ),
            (
                "[\n  -1, { // a\n  }\n]",
                "[\n  -1, { // a\n    \"b\": 2\n  }\n]",
            ),
            (
                "{\n  \"a\"\n  : { // a\n  }\n}",
                "{\n  \"a\"\n  : { // a\n    \"b\": 2\n  }\n}",
            ),
            ("{ \"a\": { // a\n} }", "{ \"a\": { // a\n  \"b\": 2\n} }"),
            (
                "    {\n  \"a\": { // a\n  }\n}",
                "    {\n  \"a\": { // a\n    \"b\": 2\n  }\n}",
            ),
        ];
        let added = |text: &str| {
            let doc = json::read("t.json", Arc::from(text), Dialect::Json5);
            let inmost = iter::successors(Some(doc.root()), |node| node.children().pop()).last();
            let entries = [("b".to_string(), "2".to_string())];
            let edits = inmost.map(|record| insert_keys(&record, &entries));
            apply(text, &edits.expect("a record").expect("it takes a key"))
        };
        assert_eq!(
            cases.map(|(text, _)| added(text)),
            cases.map(|(_, after)| after)
        );
    }

    /// A lone `\r` is blank space in RON and ends no `//` comment, so a first entry
    /// takes a line of its own only at a `\n`.
    #[test]
    fn a_first_entry_of_ron_takes_no_lone_return_for_a_line_break() {
        let cases = [
            (
                "{\r  /* a /* b */ */\r}",
                "{\r  /* a /* b */ */ \"b\": 2\r}",
            ),
            ("{ /* a */\r\n}", "{ /* a */\r\n  \"b\": 2\r\n}"),
            ("{\r// a\r\n}", "{\r// a\r\n  \"b\": 2\r\n}"),
            ("{\r\n// a\r\r\n}", "{\r\n// a\r\n  \"b\": 2\r\r\n}"),
            ("{\r// a", "{\r// a\n  \"b\": 2"),
            ("{ /* a\r", "{\"b\": 2 /* a\r"),
        ];
        let added = |text: &str| {
            let doc = ron::read("t.ron", Arc::from(text));
            let edits = insert_keys(&doc.root(), &[("b".to_string(), "2".to_string())]);
            apply(text, &edits.expect("the root takes keys"))
        };
        assert_eq!(
            cases.map(|(text, _)| added(text)),
            cases.map(|(_, after)| after)
        );
    }

    /// The comma after the last entry and the entries after it touch, so
    /// they make one edit.
    #[test]
    fn two_entries_share_one_comma_fix() {
        assert_eq!(
            edits("{\n  \"a\": 1\n}", &[("b", "2"), ("c", "3")]),
            Ok(vec![TextEdit {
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
                inserted("{ a: 1 }", &[("b", "2"), ("null", "3"), ("two words", "4")]),
                inserted("{ \"a\": 1 }", &[("say \"hi\"", "2")]),
            ],
            [
                r#"{ 'a': 1, 'it\'s': 2 }"#,
                r#"{ a: 1, b: 2, null: 3, "two words": 4 }"#,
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
            [Ok(Vec::new()), Ok(Vec::new())]
        );
    }

    /// A list takes no keys, and neither does a table's row, which no bracket
    /// opens, even when there are none to add.
    #[test]
    fn a_list_and_a_tables_row_take_no_keys() {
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
            [Err(NO_PLACE), Err(NO_PLACE), Err(NO_PLACE)]
        );
    }

    /// YAML indents with blanks alone, so no line of them reaches the column of a
    /// key that a tab stands before.
    #[test]
    fn a_mapping_behind_a_tab_takes_no_keys() {
        let added = |text: &str| {
            let mut builder = DocBuilder::new("t.yaml", Arc::from(text));
            builder.set_format(Format::Yaml);
            builder.open_list(None, 0);
            builder.open_record(None, 2);
            builder.key_span(2..3);
            builder.scalar(Some("a"), 5..6, Scalar::Int(1));
            builder.close(6);
            builder.close(6);

            let record = builder.finish().root().at(0).expect("the mapping");
            insert_keys(&record, &[("b".to_string(), "2".to_string())])
        };
        assert_eq!(
            ["-\ta: 1", "- a: 1"].map(added),
            [
                Err(NO_PLACE),
                Ok(vec![edit::insert(6, "\n  b: 2".to_string())])
            ]
        );
    }

    #[test]
    fn a_middle_entry_goes_with_its_comma() {
        assert_eq!(
            deleted(r#"{"a":1,"b":2,"c":3}"#, |root| root.child("b")),
            r#"{"a":1,"c":3}"#
        );
    }

    /// The next entry takes the place of the deleted one. A comment above it or in front
    /// of it keeps its line where the deleted entry shares its own with something before.
    #[test]
    fn a_comment_above_the_next_entry_keeps_its_line() {
        let cases = [
            ("[1, 2,\n  3]", 1, "[1, 3]"),
            ("[1, 2,\n  // three\n  3]", 1, "[1,\n  // three\n  3]"),
            (
                "[1, 2, // two\n  // three\n  3]",
                1,
                "[1,\n  // three\n  3]",
            ),
            ("[1, 2,\n  /* three */ 3]", 1, "[1,\n  /* three */ 3]"),
            ("[1,\n  // two\n  2]", 0, "[\n  // two\n  2]"),
            (
                "[1,\n    2,\n  // three\n  3]",
                1,
                "[1,\n    // three\n  3]",
            ),
        ];
        assert_eq!(
            cases.map(|(text, at, _)| deleted(text, |root| root.at(at))),
            cases.map(|(_, _, left)| left.to_string()),
        );
    }

    /// The comma before a comment gives way to a space, so the comment keeps
    /// its column. What stands behind the entry on its line stays out of a `//`
    /// comment above it.
    #[test]
    fn the_last_entry_takes_the_comma_before_it() {
        let cases = [
            (r#"{"a":1,"b":2,"c":3}"#, r#"{"a":1,"b":2}"#),
            (
                "{\n  \"a\": 1, // one\n  \"b\": 2\n}",
                "{\n  \"a\": 1  // one\n}",
            ),
            ("[1, // one\n 2 /* two */]", "[1  // one\n ]"),
            ("[1, /* one */\n 2]", "[1  /* one */]"),
            ("[1, // one\n 2 \n]", "[1  // one \n]"),
            ("[1, // one\r 2\r]", "[1  // one\r]"),
            (
                "[1, // one\n 2 /* two\n */ /* three\n */]",
                "[1  // one\n  /* three\n */]",
            ),
        ];
        assert_eq!(
            cases.map(|(text, _)| deleted(text, |root| root.children().pop())),
            cases.map(|(_, left)| left.to_string()),
        );
    }

    /// A container that lacks a bracket, such as an NDJSON file's list of
    /// records, loses only the entry's chunk.
    #[test]
    fn an_only_entry_leaves_the_brackets() {
        let ndjson = json::read("t.ndjson", Arc::from("{\"a\":1}\n"), Dialect::Ndjson);
        let record = ndjson.root().at(0).expect("the file has a record");
        let edits = delete_entry(&record).expect("the record has a container");
        assert_eq!(
            [
                deleted("{\n  \"a\": 1\n}", |root| root.child("a")),
                apply(ndjson.text(), &edits),
            ],
            ["{}", "\n"]
        );
    }

    /// An entry takes the comment above it and the one after it on its line,
    /// and leaves the comment above the next entry.
    #[test]
    fn a_deleted_entry_takes_its_comments() {
        let wrap = "    \"wrap\"        : true,   // soft wrap\n";
        let pair = "{\n  \"a\": 1,\n  // about b\n  \"b\": 2 // two\n}";
        assert_eq!(
            [
                deleted(SETTINGS_JSONC, |root| root.child("editor")?.child("wrap")),
                deleted(SETTINGS_JSONC, |root| root.child("editor")),
                deleted(pair, |root| root.child("a")),
                deleted(pair, |root| root.child("b")),
            ],
            [
                SETTINGS_JSONC.replacen(wrap, "", 1),
                "{\n  \"theme\": \"ermine_night\"\n}\n".to_string(),
                "{\n  // about b\n  \"b\": 2 // two\n}".to_string(),
                "{\n  \"a\": 1\n}".to_string(),
            ]
        );
    }

    /// The comment stands in the entry's chunk with the comma below it, so both go.
    #[test]
    fn a_stray_comma_goes_with_the_entry_behind_it() {
        assert_eq!(deleted("[ // one\n , 1, 2]", |root| root.at(0)), "[ 2]");
    }

    #[test]
    fn a_trailing_comma_style_is_kept_on_delete() {
        assert_eq!(deleted("[1,\n 2,\n]", |root| root.at(-1)), "[1,\n]");
    }

    #[test]
    fn the_root_has_no_entry_to_delete() {
        let doc = json::read("t.json", Arc::from(r#"{"a":1}"#), Dialect::Json5);
        assert_eq!(delete_entry(&doc.root()), None);
    }

    /// Each entry of the board's `$.editor` keeps the spaces before its
    /// colon, and the comment keeps its column. Only lines 4 to 7 change, one
    /// edit a line.
    #[test]
    fn sorted_entries_keep_their_spacing_and_comments() {
        let doc = json::read("settings.jsonc", Arc::from(SETTINGS_JSONC), Dialect::Jsonc);
        let editor = doc.root().child("editor").expect("the board has an editor");
        let edits = sort_keys(&editor);
        assert_eq!(
            (apply(SETTINGS_JSONC, &edits).as_str(), edits.len()),
            (SORTED_SETTINGS, 4)
        );
    }

    /// The sort reaches a record inside the root.
    #[test]
    fn a_minified_file_sorts_minified() {
        assert_eq!(
            keys_sorted(r#"{"b":2,"a":1,"c":{"z":0,"y":9}}"#),
            r#"{"a":1,"b":2,"c":{"y":9,"z":0}}"#
        );
    }

    /// A scalar has no entries to sort.
    #[test]
    fn sorted_keys_yield_no_edit() {
        let settings = json::read("settings.jsonc", Arc::from(SORTED_SETTINGS), Dialect::Jsonc);
        let min = json::read(
            "min.json",
            Arc::from(r#"{"a":1,"b":2,"c":{"y":9,"z":0}}"#),
            Dialect::Json,
        );
        let scalar = min.root().child("a").expect("the record has a");
        assert_eq!(
            [
                sort_keys(&settings.root()),
                sort_keys(&min.root()),
                sort_keys(&scalar),
            ],
            [Vec::new(), Vec::new(), Vec::new()]
        );
    }

    #[test]
    fn an_entry_in_its_place_makes_no_edit() {
        let doc = json::read("t.json", Arc::from(r#"{"a":1,"c":3,"b":2}"#), Dialect::Json);
        assert_eq!(
            sort_keys(&doc.root()),
            [
                TextEdit {
                    range: 7..13,
                    text: r#""b":2,"#.to_string(),
                },
                TextEdit {
                    range: 13..18,
                    text: r#""c":3"#.to_string(),
                },
            ]
        );
    }

    #[test]
    fn a_comment_above_an_entry_moves_with_it() {
        assert_eq!(
            keys_sorted("{\n  // b\n  \"b\": 1,\n  \"a\": 2\n}"),
            "{\n  \"a\": 2,\n  // b\n  \"b\": 1\n}"
        );
    }

    #[test]
    fn a_trailing_comma_style_is_kept_on_sort() {
        assert_eq!(
            keys_sorted("{\n  \"b\": 1,\n  \"a\": 2,\n}"),
            "{\n  \"a\": 2,\n  \"b\": 1,\n}"
        );
    }

    /// A comma added after a value takes the place of one of two spaces
    /// before its comment, and goes in before a lone space.
    #[test]
    fn a_new_comma_keeps_a_comment_in_its_column() {
        assert_eq!(
            [
                keys_sorted("{\n  \"b\": 1,\n  \"a\": 2  // two\n}"),
                keys_sorted("{\n  \"b\": 1,\n  \"a\": 2 // two\n}"),
            ],
            [
                "{\n  \"a\": 2, // two\n  \"b\": 1\n}",
                "{\n  \"a\": 2, // two\n  \"b\": 1\n}",
            ]
        );
    }

    /// A `//` comment that moves before a closing bracket on its line takes
    /// a line break, and a `/* */` comment needs none.
    #[test]
    fn a_moved_line_comment_ends_its_line() {
        assert_eq!(
            [
                keys_sorted("{\"b\": 1, // one\n \"a\": 2}"),
                keys_sorted("{\"b\": 1, /* one */ \"a\": 2}"),
            ],
            [
                "{\"a\": 2,\n \"b\": 1  // one\n}",
                "{\"a\": 2, \"b\": 1  /* one */}",
            ]
        );
    }

    /// A table's row keeps its cells under its header, and an NDJSON file
    /// keeps the order of its records while each record sorts.
    #[test]
    fn only_a_container_in_brackets_sorts_its_entries() {
        let table = csv::parse("t.csv", Arc::from("b,a\n1,2\n"), CsvOptions::default())
            .expect("the csv reads");
        let row = table.record(0).expect("the table has a row");
        let lines = "{\"b\":1,\"a\":2}\n{\"d\":1,\"c\":2}\n";
        let ndjson = json::read("t.ndjson", Arc::from(lines), Dialect::Ndjson);
        assert_eq!(
            (sort_keys(&row), apply(lines, &sort_keys(&ndjson.root()))),
            (
                Vec::new(),
                "{\"a\":2,\"b\":1}\n{\"c\":2,\"d\":1}\n".to_string()
            )
        );
    }

    /// Lists compare element by element, and the inside of each element
    /// keeps its order.
    #[test]
    fn values_sort_by_the_total_order() {
        assert_eq!(
            [
                values_sorted(r#"[3, "b", 1, null, "a"]"#),
                values_sorted("[[2, 1], [0]]"),
            ],
            [r#"[1, 3, "a", "b", null]"#, "[[0], [2, 1]]"]
        );
    }

    #[test]
    fn a_broken_array_sorts_line_by_line() {
        assert_eq!(
            values_sorted("[\n  \"tee\", // shirt\n  \"mug\"\n]"),
            "[\n  \"mug\",\n  \"tee\"  // shirt\n]"
        );
    }

    #[test]
    fn sort_values_of_a_record_is_empty() {
        let doc = json::read("t.json", Arc::from(r#"{"a": 2, "b": 1}"#), Dialect::Json);
        assert_eq!(sort_values(&doc.root()), Vec::new());
    }

    /// `line_numbers` leaves the last place of the board's `$.editor` for
    /// line 5 and takes a comma there, and `wrap` takes the last place on
    /// line 7 and loses its own.
    #[test]
    fn a_sort_reports_the_comma_it_added_and_the_one_it_dropped() {
        let doc = json::read("settings.jsonc", Arc::from(SETTINGS_JSONC), Dialect::Jsonc);
        let editor = doc.root().child("editor").expect("the board has an editor");
        let sorted = sorted_keys(&editor);
        assert_eq!(
            (comma_lines(&doc, &sorted), sorted.edits),
            (
                vec![(5, CommaChange::Added), (7, CommaChange::Dropped)],
                sort_keys(&editor)
            )
        );
    }

    /// The root's last entry stays last, so its sort reports no comma. The
    /// record inside it trades a comma between its two entries, which goes
    /// unreported.
    #[test]
    fn a_minified_sort_changes_no_comma() {
        let doc = json::read(
            "min.json",
            Arc::from(r#"{"b":2,"a":1,"c":{"z":0,"y":9}}"#),
            Dialect::Json,
        );
        assert_eq!(sorted_keys(&doc.root()).commas, Vec::new());
    }

    /// `mug` leaves the last place for line 2 and takes a comma there, and
    /// `tee` takes the last place on line 3 and loses its own.
    #[test]
    fn sorted_values_reports_its_commas() {
        let text = "[\n  \"tee\", // shirt\n  \"mug\"\n]";
        let doc = json::read("t.json", Arc::from(text), Dialect::Json5);
        assert_eq!(
            comma_lines(&doc, &sorted_values(&doc.root())),
            [(2, CommaChange::Added), (3, CommaChange::Dropped)]
        );
    }

    #[test]
    fn a_minified_file_formats_to_the_boards_five_lines() {
        assert_eq!(formatted(r#"{"a":1,"b":2,"c":{"y":9,"z":0}}"#), FORMATTED);
    }

    #[test]
    fn a_formatted_file_formats_to_nothing() {
        let doc = json::read("t.json", Arc::from(FORMATTED), Dialect::Json);
        assert_eq!(format(&doc), Vec::new());
    }

    /// The error board's file breaks its list that ends in a comma over
    /// lines, and every token stays as written, the broken ones too.
    #[test]
    fn a_file_with_errors_keeps_every_token() {
        let doc = json::read("stoat.json", Arc::from(STOAT_JSON), Dialect::Json);
        let applied = apply(STOAT_JSON, &format(&doc));
        let blank_free = |text: &str| text.split_whitespace().collect::<String>();

        assert_eq!(blank_free(&applied), blank_free(STOAT_JSON));
        assert_eq!(
            applied,
            STOAT_JSON.replace(
                r#"["diff", "tables", "ron",]"#,
                "[\n    \"diff\",\n    \"tables\",\n    \"ron\",\n  ]"
            )
        );
    }

    /// `text`, read as JSON5, less the entry that `pick` finds from its root.
    fn deleted(text: &str, pick: impl FnOnce(NodeRef) -> Option<NodeRef>) -> String {
        let doc = json::read("t.json", Arc::from(text), Dialect::Json5);
        let entry = pick(doc.root()).expect("the text holds the entry");
        apply(
            text,
            &delete_entry(&entry).expect("the entry has a container"),
        )
    }

    /// `text`, read as JSON5, with the keys of its root sorted.
    fn keys_sorted(text: &str) -> String {
        let doc = json::read("t.json", Arc::from(text), Dialect::Json5);
        apply(text, &sort_keys(&doc.root()))
    }

    /// `text`, read as JSON5, with the elements of its root sorted.
    fn values_sorted(text: &str) -> String {
        let doc = json::read("t.json", Arc::from(text), Dialect::Json5);
        apply(text, &sort_values(&doc.root()))
    }

    /// `text`, read as JSON5, rewritten in the canonical layout.
    fn formatted(text: &str) -> String {
        let doc = json::read("t.json", Arc::from(text), Dialect::Json5);
        apply(text, &format(&doc))
    }

    /// The line of `doc` that each comma change of `sorted` stands on, with
    /// the change.
    fn comma_lines(doc: &Doc, sorted: &Reorder) -> Vec<(u32, CommaChange)> {
        sorted
            .commas
            .iter()
            .map(|&(at, change)| (doc.position(at).0, change))
            .collect()
    }

    /// The edits that add `entries` to the root record of `text`, read as
    /// JSON5.
    fn edits(text: &str, entries: &[(&str, &str)]) -> Result<Vec<TextEdit>, &'static str> {
        let doc = json::read("t.json", Arc::from(text), Dialect::Json5);
        let entries: Vec<(String, String)> = entries
            .iter()
            .map(|&(name, value)| (name.to_string(), value.to_string()))
            .collect();
        insert_keys(&doc.root(), &entries)
    }

    /// `text` with `entries` added to its root record.
    fn inserted(text: &str, entries: &[(&str, &str)]) -> String {
        let edits = edits(text, entries).expect("the root takes keys");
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
