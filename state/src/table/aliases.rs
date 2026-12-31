//! The aliases of a YAML file that read another value once a `set` applies.
//!
//! An alias and a merge key read a value whose text stands at an anchor. A `set`
//! that writes there moves what each of them reads, on lines that none of its
//! edits touch, so the preview of the `set` notes those lines too.
//!
//! The writes alone do not tell what moves. The same `set` can give a mapping a
//! key of its own that hides a merged one, and a mapping that merges one anchor
//! can be the anchor of the next. So the edited text is read again, and each alias
//! is held against itself in the two.

use super::hosted;
use crate::data_yaml;
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    iter,
    sync::Arc,
};
use stoat_kit::{
    doc::{Doc, Form, Format, NodeRef},
    edit::TextEdit,
    mutate,
    value::{Kind, Scalar, Value},
};
use stoat_language::Language;

/// A value as the file holds it and as the edited text does, `None` where that
/// text lacks it.
type Pair = (Option<NodeRef>, Option<NodeRef>);

/// The aliases and the merge keys of `doc` that read another value once `edits`
/// go in, in the order of the text, each as the byte it starts at and a note on
/// what moves.
///
/// The note gives the path of the value below the alias and what it becomes, such
/// as `timeout moves to 40`, or `timeout goes missing` for a key that the anchor
/// loses. An alias whose whole value moves reads as its own key, or as its place
/// in a list. Where several values move, the note lists their paths alone, such
/// as `retries, timeout move`.
///
/// A key that a mapping has itself hides the merged one, so its merge key does not
/// read that one. A later merge key hides the keys of an earlier one as well, and a
/// record in the list of a merge key those of the records after it. An alias inside
/// the text that an edit replaces has no note.
///
/// `edits` are in range order and do not overlap, and `yaml` is the grammar `doc`
/// was read with. A document of another format has no alias.
///
/// Reads the edited text whole when `doc` holds an alias. The job that ran the
/// query calls it on the pool, away from the run loop.
pub(crate) fn moves(doc: &Arc<Doc>, edits: &[TextEdit], yaml: &Language) -> Vec<(usize, String)> {
    if doc.format() != Format::Yaml || edits.is_empty() {
        return Vec::new();
    }
    let read = aliases(doc);
    if read.is_empty() {
        return Vec::new();
    }

    let edited = data_yaml::read(doc.name(), edited(doc.text(), edits).into(), yaml);
    if edited.guessed().is_some() {
        return Vec::new();
    }
    let reads: HashMap<usize, NodeRef> = aliases(&edited)
        .into_iter()
        .map(|alias| (alias.span().start, alias))
        .collect();

    let mut moves = Vec::new();
    let mut edits = edits.iter().peekable();
    let (mut removed, mut added) = (0, 0);
    for alias in read {
        let at = alias.span().start;
        while let Some(edit) = edits.next_if(|edit| edit.range.end <= at) {
            removed += edit.range.len();
            added += edit.text.len();
        }

        let replaced = edits.peek().is_some_and(|edit| edit.range.start <= at);
        if !replaced
            && let Some(is) = reads.get(&(at + added - removed))
            && let Some(note) = note(&alias, is)
        {
            moves.push((at, note));
        }
    }
    moves
}

/// The value of each alias of `doc` and the `<<` entry of each merge key over one,
/// in the order of the text, each spanning its `*name`.
///
/// An alias that a copy brought in is not among them, since it stands in the text
/// of the anchor.
fn aliases(doc: &Arc<Doc>) -> Vec<NodeRef> {
    let mut found = Vec::new();
    let mut unread = vec![doc.root()];
    while let Some(node) = unread.pop() {
        // An alias that overrides a merged entry has the form of that, not of an
        // alias.
        match node.form() {
            Form::Merged => {},
            Form::Merge if node.kind() == Kind::Null => found.push(node),
            _ if node.aliased() => found.push(node),
            _ => unread.extend(node.children().into_iter().rev()),
        }
    }
    found
}

/// `text` with each of `edits` in place, which are in range order and do not
/// overlap.
fn edited(text: &str, edits: &[TextEdit]) -> String {
    let mut edited = String::with_capacity(text.len());
    let mut from = 0;
    for edit in edits {
        edited.push_str(&text[from..edit.range.start]);
        edited.push_str(&edit.text);
        from = edit.range.end;
    }
    edited.push_str(&text[from..]);
    edited
}

/// The note on what moves between `was`, an alias or a merge key of the file, and
/// `is`, the same one in the edited text, or `None` when nothing does.
///
/// The value of a merge key, or of an alias in the list of one, is what the mapping
/// reads through it.
fn note(was: &NodeRef, is: &NodeRef) -> Option<String> {
    let (tops, read) = match [was, is].map(merged_into) {
        [Some(before), Some(after)] => {
            let mut entries = paired(&before, &after);
            entries.retain(|entry| read_through([was, is], entry));
            ([before, after], entries)
        },
        _ => {
            let whole = (Some(was.clone()), Some(is.clone()));
            ([was.clone(), is.clone()], vec![whole])
        },
    };

    let moved = differences(read);
    let paths: Vec<String> = moved
        .iter()
        .filter_map(|pair| match pair {
            (_, Some(is)) => Some(below(is, &tops[1])),
            (was, None) => was.as_ref().map(|was| below(was, &tops[0])),
        })
        .collect();
    match (moved.as_slice(), paths.as_slice()) {
        ([], _) => None,
        ([(_, Some(is))], [path]) => {
            let text = mutate::spell(&Value::Node(is.clone()), Format::Yaml, false);
            Some(format!("{path} moves to {}", hosted::cut(&text)))
        },
        ([(_, None)], [path]) => Some(format!("{path} goes missing")),
        _ => Some(format!("{} move", paths.join(", "))),
    }
}

/// The mapping that merges `alias`, which is a merge key or stands in the list of
/// one, or `None` for any other alias.
fn merged_into(alias: &NodeRef) -> Option<NodeRef> {
    let merge = match alias.form() {
        Form::Merge => alias.clone(),
        _ => alias.parent().filter(|list| list.kind() == Kind::List)?,
    };
    merge.parent().filter(|_| merge.form() == Form::Merge)
}

/// Whether a mapping that merges an alias reads `entry`, one of its keys in the two
/// texts, through that alias, which is one of `aliases` in each.
///
/// Where the texts read a key from two records, the one that wins over the other lost
/// or gained it, so the value moves through that one.
fn read_through(aliases: [&NodeRef; 2], (was, is): &Pair) -> bool {
    let merged = |entry: &NodeRef| entry.form() == Form::Merged;
    if !is.as_ref().or(was.as_ref()).is_some_and(merged) {
        return false;
    }

    let strongest = iter::zip(aliases, [was, is])
        .filter_map(|(alias, entry)| strength(entry.as_ref()?, alias))
        .max();
    strongest == Some(Ordering::Equal)
}

/// How the record that gives `entry`, a merged entry of a mapping, stands to the one
/// that `alias` reads there, greater when it wins over it.
///
/// The record of a later merge key wins over that of an earlier one, and of the records
/// in one list the first one wins.
fn strength(entry: &NodeRef, alias: &NodeRef) -> Option<Ordering> {
    // An entry stands at the end of the merge key that brings it in.
    let at = entry.span().start;
    if alias.form() == Form::Merge {
        return Some(at.cmp(&alias.span().end));
    }

    let place = entry.original()?.parent()?.position();
    let merge = at.cmp(&alias.parent()?.span().end);
    Some(merge.then(alias.position().cmp(&place)))
}

/// The values at or inside those of `read` that are not alike in the two texts, in
/// the order of `read`.
///
/// Two records differ by the values of their keys, and two lists of one length by
/// their elements. Any other two values that are not alike differ whole.
fn differences(mut read: Vec<Pair>) -> Vec<Pair> {
    read.reverse();
    let mut unread = read;
    let mut found = Vec::new();
    while let Some(pair) = unread.pop() {
        let (Some(was), Some(is)) = &pair else {
            found.push(pair);
            continue;
        };

        let inside: Vec<Pair> = match (was.kind(), is.kind()) {
            (Kind::Record, Kind::Record) => paired(was, is),
            (Kind::List, Kind::List) if was.len() == is.len() => {
                iter::zip(was.children(), is.children())
                    .map(|(was, is)| (Some(was), Some(is)))
                    .collect()
            },
            _ if alike(was, is) => Vec::new(),
            _ => {
                found.push(pair);
                continue;
            },
        };
        unread.extend(inside.into_iter().rev());
    }
    found
}

/// The entries of the records `was` and `is` by their keys, in the order of `was`,
/// and then those that only `is` holds.
///
/// Of a key that a record holds twice the last entry counts, as for a YAML loader.
/// The `<<` of a merge key is no entry.
fn paired(was: &NodeRef, is: &NodeRef) -> Vec<Pair> {
    let [was, is] = [was, is].map(|record| {
        let mut entries = record.entries();
        entries.retain(|(_, node)| node.form() != Form::Merge);
        entries
    });
    let [before, after] =
        [&was, &is].map(|entries| entries.iter().cloned().collect::<HashMap<_, _>>());

    let mut seen = HashSet::new();
    was.iter()
        .chain(&is)
        .filter(|(key, _)| seen.insert(key))
        .map(|(key, _)| (before.get(key).cloned(), after.get(key).cloned()))
        .collect()
}

/// Whether `was` and `is` are the same scalar, however each text spells it.
fn alike(was: &NodeRef, is: &NodeRef) -> bool {
    match (was.scalar(), is.scalar()) {
        (Some(Scalar::Float(was)), Some(Scalar::Float(is))) if was.is_nan() => is.is_nan(),
        (Some(was), Some(is)) => was == is,
        _ => false,
    }
}

/// The path of `node` below `top`, a value that holds it, or the last step of its
/// path when it is `top` itself.
pub(super) fn below(node: &NodeRef, top: &NodeRef) -> String {
    let from = match node.id() == top.id() {
        true => top.parent().map_or(0, |holder| holder.path().len()),
        false => top.path().len(),
    };
    let path = node.path();
    let below = &path[from..];
    below.strip_prefix('.').unwrap_or(below).to_string()
}

#[cfg(test)]
mod tests {
    use super::moves;
    use crate::{data_yaml, test_fixture::table::FORMATS_YAML};
    use stoat_kit::edit::TextEdit;
    use stoat_language::LanguageRegistry;

    /// A record, one that merges it, and one that merges that one in turn.
    const CHAIN: &str = "a: &a {t: 1}\nb: &b\n  <<: *a\n  u: 2\nc:\n  <<: *b\n";

    /// A scalar and a record with an alias of it, and aliases of both, one in a
    /// list. The record holds a `c` that hides the one before it.
    const NESTED: &str = "n: &n 1\nd: &d\n  k: *n\n  'a b': [2, {c: 1, c: 3}]\nl: [*n, 5]\ne: *d\n";

    /// What [`moves`] answers for the YAML `text` once the first place of each
    /// first text of `edits` holds the second, each alias by its line from 1.
    fn moved(text: &str, edits: &[(&str, &str)]) -> Vec<(u32, String)> {
        let yaml = data_yaml::grammar(&LanguageRegistry::deferred()).expect("the YAML grammar");
        let doc = data_yaml::read("t.yaml", text.into(), &yaml);
        let edits: Vec<TextEdit> = edits
            .iter()
            .map(|(from, to)| {
                let at = text.find(from).expect("the text of an edit");
                TextEdit {
                    range: at..at + from.len(),
                    text: to.to_string(),
                }
            })
            .collect();

        moves(&doc, &edits, &yaml)
            .into_iter()
            .map(|(at, note)| (doc.position(at).0, note))
            .collect()
    }

    fn noted(notes: &[(u32, &str)]) -> Vec<(u32, String)> {
        notes
            .iter()
            .map(|&(line, note)| (line, note.to_string()))
            .collect()
    }

    /// Both jobs merge the defaults. The first has a `timeout` of its own, which
    /// moves with no change of the merged one.
    #[test]
    fn a_merge_key_notes_what_moves_at_its_anchor() {
        let run = "    run: cargo clippy";
        let text = FORMATS_YAML.replace(run, &format!("    <<: *defaults\n{run}"));
        let (timeout, runs_on) = (("30", "40"), ("nixos", "mac"));

        assert_eq!(
            [&[timeout][..], &[runs_on], &[runs_on, timeout]].map(|edits| moved(&text, edits)),
            [
                noted(&[(10, "timeout moves to 40")]),
                noted(&[
                    (6, "`runs-on` moves to mac"),
                    (10, "`runs-on` moves to mac")
                ]),
                noted(&[
                    (6, "`runs-on` moves to mac"),
                    (10, "`runs-on`, timeout move")
                ]),
            ],
        );
    }

    /// The path of a value starts below the alias. An alias whose whole value
    /// moves reads as its own key or its place in a list.
    #[test]
    fn an_alias_notes_the_path_of_what_moves() {
        let list = "[2, {c: 1, c: 3}]";
        let long = "\"a value that runs on past the cut of a note\"";
        let cases = [
            (
                ("&n 1", "&n 5"),
                noted(&[
                    (3, "k moves to 5"),
                    (5, "[0] moves to 5"),
                    (6, "k moves to 5"),
                ]),
            ),
            (("3", "4"), noted(&[(6, "`a b`[1].c moves to 4")])),
            ((list, "7"), noted(&[(6, "`a b` moves to 7")])),
            ((list, "[2]"), noted(&[(6, "`a b` moves to [2]")])),
            (
                (list, "[4, {c: 5}]"),
                noted(&[(6, "`a b`[0], `a b`[1].c move")]),
            ),
            (
                (list, long),
                noted(&[(
                    6,
                    "`a b` moves to \"a value that runs on past the cut of a\u{2026}",
                )]),
            ),
        ];

        assert_eq!(
            cases.each_ref().map(|&(edit, _)| moved(NESTED, &[edit])),
            cases.map(|(_, notes)| notes),
        );
    }

    /// A key that `b` takes for its own hides the one it merges, and moves what
    /// `c` merges from `b`.
    #[test]
    fn a_merge_of_a_merge_moves_with_either() {
        let (anchor, own) = (("t: 1", "t: 5"), ("u: 2", "u: 2\n  t: 3"));

        assert_eq!(
            [&[anchor][..], &[own], &[anchor, own]].map(|edits| moved(CHAIN, edits)),
            [
                noted(&[(3, "t moves to 5"), (6, "t moves to 5")]),
                noted(&[(6, "t moves to 3")]),
                noted(&[(6, "t moves to 3")]),
            ],
        );
    }

    /// Each alias in the list of a merge key notes what the mapping reads through it.
    /// A key of the mapping's own hides one of any record, and a key of a record hides
    /// one of those after it. A record that loses or gains a key notes that.
    #[test]
    fn an_alias_in_a_merged_list_notes_what_moves_through_it() {
        let text = concat!(
            "a: &a {p: 1, q: 1}\nb: &b {q: 2, r: 2}\n",
            "c:\n  <<:\n    - *a\n    - *b\n  p: 0\n",
            "d: {<<: [{p: 4}, *b]}\n",
        );
        let moves = |from, to| moved(text, &[(from, to)]);

        assert_eq!(
            [
                moves("p: 1, q: 1", "p: 5, q: 1"),
                moves("q: 2, r: 2", "q: 5, r: 2"),
                moves("q: 2, r: 2", "q: 2, r: 5"),
                moves("p: 1, q: 1", "p: 1"),
                moves("p: 1, q: 1", "p: 1, q: 1, r: 5"),
            ],
            [
                noted(&[]),
                noted(&[(8, "q moves to 5")]),
                noted(&[(6, "r moves to 5"), (8, "r moves to 5")]),
                noted(&[(5, "q moves to 2")]),
                noted(&[(5, "r moves to 5")]),
            ],
        );
    }

    /// Each of two merge keys notes what the mapping reads through it. A later one hides a
    /// key of an earlier one, and notes a key that its record loses or gains, whatever
    /// place the key has in a list.
    #[test]
    fn each_of_two_merge_keys_notes_what_moves_through_it() {
        let text = concat!(
            "x: &x {a: 1, c: 1}\ny: &y {a: 2, b: 2}\n",
            "m:\n  <<: *x\n  <<: *y\n",
            "n:\n  <<: [*y, {c: 3}]\n  <<: *x\n",
        );
        let (x, y) = ("a: 1, c: 1", "a: 2, b: 2");
        let cases = [
            (x, "a: 5, c: 1", &[(8, "a moves to 5")][..]),
            (x, "a: 1, c: 5", &[(4, "c moves to 5"), (8, "c moves to 5")]),
            (x, "c: 1", &[(8, "a moves to 2")]),
            (x, "a: 1, c: 1, b: 5", &[(8, "b moves to 5")]),
            (y, "a: 5, b: 2", &[(5, "a moves to 5")]),
            (y, "a: 2, b: 5", &[(5, "b moves to 5"), (7, "b moves to 5")]),
            (y, "b: 2", &[(5, "a moves to 1")]),
            (y, "a: 2, b: 2, c: 5", &[(5, "c moves to 5")]),
        ];

        assert_eq!(
            cases.map(|(from, to, _)| moved(text, &[(from, to)])),
            cases.map(|(_, _, notes)| noted(notes)),
        );
    }

    /// An alias inside a record that a merge key holds notes its own value, as it does
    /// anywhere else.
    #[test]
    fn an_alias_in_the_text_of_a_merge_key_notes_its_own_value() {
        let text = "n: &n 1\na: &a {<<: {o: 0, p: *n}}\nb:\n  <<:\n    - q: *n\n    - <<: *a\n";
        assert_eq!(
            moved(text, &[("&n 1", "&n 5")]),
            noted(&[
                (2, "p moves to 5"),
                (5, "q moves to 5"),
                (6, "p moves to 5"),
            ]),
        );
    }

    /// An alias inside a merged value stands at the anchor alone. One that hides a
    /// merged entry stands in its own mapping.
    #[test]
    fn a_merged_value_holds_no_alias_of_its_own() {
        let text = "n: &n 1\na: &a {k: 2, l: [*n]}\nb: {<<: *a, k: *n}\n";
        assert_eq!(
            moved(text, &[("&n 1", "&n 5")]),
            noted(&[
                (2, "[0] moves to 5"),
                (3, "l[0] moves to 5"),
                (3, "k moves to 5"),
            ]),
        );
    }

    #[test]
    fn a_key_can_come_and_go_with_its_anchor() {
        let both = |note| noted(&[(3, note), (6, note)]);

        assert_eq!(
            ["{t: 1, v: 3}", "{}", "{v: 3}"].map(|record| moved(CHAIN, &[("{t: 1}", record)])),
            [
                both("v moves to 3"),
                both("t goes missing"),
                both("t, v move")
            ],
        );
    }

    /// An alias inside a value that an edit replaces is gone from the text. The one
    /// after it stands then at the byte where the other stood, and reads as itself.
    #[test]
    fn a_replaced_alias_notes_nothing() {
        let list = "[1, 2, *n]";
        assert_eq!(
            moved(
                &format!("n: &n 1\nm: {{a: {list}, b: *n}}\n"),
                &[("&n 1", "&n 5"), (list, "10")]
            ),
            noted(&[(2, "b moves to 5")]),
        );
    }

    /// A value spelled anew stays the value it is, one that equals nothing does too,
    /// and so does a merged value that its mapping takes for its own.
    #[test]
    fn a_value_that_stays_notes_nothing() {
        let text = "x: &x 0x1E\ny: &y .nan\nz: [*x, *y]\na: &a {t: 1}\nb: &b {<<: *a}\nc: *b\n";

        assert_eq!(
            [("0x1E", "30"), ("{<<: *a}", "{t: 1}")].map(|edit| moved(text, &[edit])),
            [const { Vec::new() }; 2],
        );
    }

    /// What the reader makes of a broken text is a guess, also where it stands
    /// above the fault.
    #[test]
    fn an_edited_text_that_does_not_read_notes_nothing() {
        assert_eq!(
            moved(
                "x: &x 1\ny: *x\nz: 2\n",
                &[("&x 1", "&x 5"), ("z: 2", "z: [")]
            ),
            [],
        );
    }
}
