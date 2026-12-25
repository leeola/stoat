//! The texts that a `set` writes in place of values, in the parts by which its
//! preview colors them.
//!
//! No document of the file holds a token of such a text before the `set` applies.
//! What a text spells depends on the format, as `'x'` is a char in RON and text
//! with no meaning in JSON, so the reader of the file's format tells the parts. It
//! reads every text of a run at once, as the elements of one list, since a `set`
//! can write a value in each record of a large file.

use super::hosted;
use crate::{
    data_yaml,
    display_map::{PreviewPart, PreviewText},
};
use std::{
    collections::{HashMap, HashSet},
    iter,
    sync::Arc,
};
use stoat_kit::{
    doc::{
        Doc, Format,
        json::{self, Dialect},
        ron,
        token::TokenKind,
    },
    mutate::WriteSet,
};
use stoat_language::Language;

/// The parts of each text that `write` draws in place of the text of `doc` it
/// replaces, by the text.
///
/// A text that `doc`'s format reads as no value on its own has none, and neither has
/// one with a line break or one of a table, whose cells hold no tokens. `yaml` is the
/// grammar that a YAML text reads by, without which it has none either.
///
/// The keys that a write adds to an empty record read as entries of a record.
///
/// Reads as much text as the writes hold. The job that ran the query calls it on the
/// pool, away from the run loop.
pub(crate) fn parts(
    doc: &Doc,
    write: &WriteSet,
    yaml: Option<&Language>,
) -> HashMap<Arc<str>, PreviewText> {
    let (first, next, close) = match doc.format() {
        Format::Json(_) | Format::Ron => ("[", ", ", "]"),
        Format::Yaml => ("- ", "\n- ", "\n"),
        Format::Delimited(_) => return HashMap::new(),
    };

    let mut list = String::new();
    let mut spans = Vec::new();
    let mut seen = HashSet::new();
    for write in &write.writes {
        let (open, end) = match write.was {
            Some(_) => ("", ""),
            None => ("{", "}"),
        };
        for edit in &write.edits {
            let text = edit.text.as_str();
            if !hosted::in_place(edit, doc.text()) || !seen.insert(text) {
                continue;
            }

            list.push_str(if list.is_empty() { first } else { next });
            list.push_str(open);
            let start = list.len();
            list.push_str(text);
            spans.push(start..list.len());
            list.push_str(end);
        }
    }
    if spans.is_empty() {
        return HashMap::new();
    }
    list.push_str(close);

    let (name, list) = (doc.name(), list.into());
    let list = match (doc.format(), yaml) {
        (Format::Json(Dialect::Ndjson), _) => json::read(name, list, Dialect::Json),
        (Format::Json(dialect), _) => json::read(name, list, dialect),
        (Format::Ron, _) => ron::read(name, list),
        (Format::Yaml, Some(yaml)) => data_yaml::read(name, list, yaml),
        (Format::Yaml, None) | (Format::Delimited(_), _) => return HashMap::new(),
    };

    let mut elements = list.root().children().into_iter().peekable();
    spans
        .into_iter()
        .filter_map(|span| {
            let mut held =
                iter::from_fn(|| elements.next_if(|element| element.span().start < span.end));
            let reads = held.next().is_some_and(|element| !element.recovered());
            let alone = held.count() == 0;
            if !reads || !alone {
                return None;
            }

            let text = &list.text()[span.clone()];
            let tokens = list.tokens_in(span.clone());
            let (_, later) = tokens.split_first()?;
            let ends = later
                .iter()
                .map(|token| token.start as usize - span.start)
                .chain([text.len()]);
            let mut from = 0;
            let runs = iter::zip(tokens, ends).map(|(token, end)| {
                let run = &text[from..end];
                from = end;
                (run, part(token.kind))
            });

            let drawn = PreviewText::new(runs);
            Some((Arc::clone(&drawn.text), drawn))
        })
        .collect()
}

/// The part of a previewed value that a token of `kind` is.
fn part(kind: TokenKind) -> PreviewPart {
    match kind {
        TokenKind::Key | TokenKind::FieldName => PreviewPart::Key,
        TokenKind::KeyQuote => PreviewPart::KeyQuote,
        TokenKind::String => PreviewPart::String,
        TokenKind::StringQuote => PreviewPart::Quote,
        TokenKind::Escape => PreviewPart::Escape,
        TokenKind::Number => PreviewPart::Number,
        TokenKind::Literal | TokenKind::Error => PreviewPart::Literal,
        TokenKind::Punct => PreviewPart::Punct,
        TokenKind::TypeName => PreviewPart::TypeName,
        TokenKind::Comment => PreviewPart::Comment,
    }
}

#[cfg(test)]
mod tests {
    use super::parts;
    use crate::{
        data_yaml,
        display_map::{PreviewPart, PreviewText},
        table::{SourceFormat, read_doc},
    };
    use std::{iter, ops::Range};
    use stoat_kit::{
        edit::TextEdit,
        mutate::{Write, WriteSet},
    };
    use stoat_language::LanguageRegistry;

    /// A text and the part that each of its characters draws as, by the letter that
    /// [`drawn`] reads.
    type Case = (&'static str, &'static str);

    /// `text` with each character in the part of its letter in `kinds`, `k` for a
    /// key and `K` for its quotes, `s` for a string, `q` for its quotes and `e` for
    /// an escape, and for the others the first letter of their name.
    fn drawn((text, kinds): Case) -> PreviewText {
        assert_eq!(
            text.chars().count(),
            kinds.len(),
            "{text:?} should have a letter for each character",
        );
        let runs = iter::zip(text.char_indices(), kinds.chars()).map(|((at, c), kind)| {
            let part = match kind {
                'k' => PreviewPart::Key,
                'K' => PreviewPart::KeyQuote,
                's' => PreviewPart::String,
                'q' => PreviewPart::Quote,
                'e' => PreviewPart::Escape,
                'n' => PreviewPart::Number,
                'l' => PreviewPart::Literal,
                'p' => PreviewPart::Punct,
                't' => PreviewPart::TypeName,
                'c' => PreviewPart::Comment,
                _ => panic!("{kind} is no part"),
            };
            (&text[at..at + c.len_utf8()], part)
        });
        PreviewText::new(runs)
    }

    /// What [`parts`] answers for the text of each of `edits`, those of one write to
    /// `text`, a file of `format`. The write replaces a value, or for no `was` adds
    /// keys.
    fn found(
        format: SourceFormat,
        text: &str,
        was: Option<&str>,
        edits: &[(Range<usize>, &str)],
    ) -> Vec<Option<PreviewText>> {
        let yaml = data_yaml::grammar(&LanguageRegistry::deferred()).expect("the YAML grammar");
        let doc = read_doc("t", text.into(), format, Some(&yaml)).expect("the text reads");
        let root = doc.root().id();
        let write = Write {
            node: root,
            path: String::new(),
            record: root,
            was: was.map(str::to_string),
            values: 1,
            edits: edits
                .iter()
                .map(|(range, text)| TextEdit {
                    range: range.clone(),
                    text: text.to_string(),
                })
                .collect(),
        };
        let write = WriteSet {
            source: "t".into(),
            revision: doc.revision(),
            records: Vec::new(),
            writes: vec![write],
        };

        let found = parts(&doc, &write, Some(&yaml));
        edits
            .iter()
            .map(|&(_, text)| found.get(text).cloned())
            .collect()
    }

    /// What [`parts`] answers for each of `texts` where the one value of a file of
    /// `format` becomes it.
    fn told(format: SourceFormat, texts: &[&str]) -> Vec<Option<PreviewText>> {
        let edits: Vec<_> = texts.iter().map(|&text| (0..1, text)).collect();
        found(format, "7", Some("7"), &edits)
    }

    /// Checks that each text of `cases` reads as its parts where a value of a file
    /// of `format` becomes it.
    fn expect_parts(format: SourceFormat, cases: &[Case]) {
        let texts: Vec<&str> = cases.iter().map(|(text, _)| *text).collect();
        let expected: Vec<_> = cases.iter().map(|case| Some(drawn(*case))).collect();
        assert_eq!(told(format, &texts), expected, "{format:?}");
    }

    /// The quote of a RON string takes the letters that open it, and a range is one
    /// number. A blank draws with the token before it.
    #[test]
    fn a_ron_text_has_the_parts_of_a_ron_file() {
        expect_parts(
            SourceFormat::Ron,
            &[
                ("'x'", "qsq"),
                ("b\"OK\"", "qqssq"),
                ("1..=3", "nnnnn"),
                ("..5", "nnn"),
                ("b'a'..b'z'", "nnnnnnnnnn"),
                ("-inf", "nnnn"),
                ("Some('c')", "ttttpqsqp"),
                ("None", "tttt"),
                ("(a: true, b: 'x')", "pkppllllppkppqsqp"),
                ("[1, /* two */ 2]", "pnppccccccccccnp"),
            ],
        );
    }

    /// A line of NDJSON holds one value and a list of its values holds many, so the
    /// texts of an NDJSON file read as JSON.
    #[test]
    fn a_json_text_has_the_parts_of_its_dialect() {
        for format in [SourceFormat::Json, SourceFormat::Ndjson] {
            expect_parts(
                format,
                &[
                    ("[1, \"x\"]", "pnppqsqp"),
                    ("\"q\\\"\"", "qseeq"),
                    ("{\"k\": null}", "pKkKppllllp"),
                    ("\"\u{e9}\"", "qsq"),
                ],
            );
        }
        expect_parts(
            SourceFormat::Jsonc,
            &[("[1, /* two */ 2,]", "pnppccccccccccnpp")],
        );
        expect_parts(
            SourceFormat::Json5,
            &[("{k: 'x', n: 0x1F}", "pkppqsqppkppnnnnp")],
        );
    }

    /// A plain text is a string where it spells nothing else, with a comma in it too.
    /// The blanks and the anchor that an edit puts before a value belong to the text
    /// it draws.
    #[test]
    fn a_yaml_text_has_the_parts_of_a_yaml_file() {
        expect_parts(
            SourceFormat::Yaml,
            &[
                ("open", "ssss"),
                ("null", "llll"),
                ("on hold", "sssssss"),
                ("x, y", "ssss"),
                ("2026-10-31", "ssssssssss"),
                ("[c, 1]", "psppnp"),
                ("{\"k\": 0.5}", "pKkKppnnnp"),
                ("  [2]", "pppnp"),
                ("&x 6", "tttn"),
            ],
        );
    }

    /// Keys go into an empty record as entries, which are no value on their own.
    #[test]
    fn a_text_of_added_keys_has_the_parts_of_entries() {
        let added = |format, case: Case| {
            found(format, "{ }", None, &[(1..2, case.0)]) == [Some(drawn(case))]
        };

        assert_eq!(
            [
                added(SourceFormat::Json, ("\"k\": 1, \"b\": 2", "KkKppnppKkKppn")),
                added(SourceFormat::Ron, ("\"k\": 'x'", "KkKppqsq")),
                added(SourceFormat::Yaml, ("\"k\": c", "KkKpps")),
            ],
            [true; 3],
        );
    }

    /// A text of two values, one that the reader has to guess at, one with nothing
    /// to read and one of two lines have no parts, and the texts beside them keep
    /// theirs.
    #[test]
    fn a_text_that_is_no_one_value_has_no_parts() {
        let number = Some(drawn(("5", "n")));
        let string = Some(drawn(("\"a\"", "qsq")));

        assert_eq!(
            told(
                SourceFormat::Json,
                &["5", "1, 2", "x", " ", "[1,\n2]", "\"a\""]
            ),
            [number.clone(), None, None, None, None, string.clone()],
        );
        assert_eq!(
            told(SourceFormat::Yaml, &["5", " ", "\"a\""]),
            [number, None, string],
        );
    }

    /// A text that goes in between two values, and one that a value over two lines
    /// becomes, stand in the preview in place of no text.
    #[test]
    fn a_text_that_the_preview_does_not_draw_has_no_parts() {
        let edits = [(0..6, "6"), (1..1, "5"), (1..2, "8")];

        assert_eq!(
            found(SourceFormat::Json, "[1,\n2]", Some("[1,\n2]"), &edits),
            [None, None, Some(drawn(("8", "n")))],
        );
    }

    /// The cells of a table hold no tokens.
    #[test]
    fn a_text_of_a_table_has_no_parts() {
        assert_eq!(told(SourceFormat::Csv, &["5"]), [None]);
    }
}
