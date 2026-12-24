//! The words for what an `at` or a `flatten` takes from inside a file's
//! records.
//!
//! The text of a file shows a value that an `at` reached by the value's own
//! lines, which tell neither where the value stands in the file nor which
//! record holds it. A head over the lines reads both. The values that either
//! step reached count by the last name of its path, such as `3 items`, and the
//! records that hold them by the file's name, such as `3 orders`.

use crate::{cell_text, multi_buffer::LEAD_END, table::TableState};
use std::{collections::HashMap, sync::Arc};
use stoat_kit::{
    chip::ChipKind,
    doc::NodeId,
    source::Row,
    syntax::{
        ast::{ExprKind, SegmentKind},
        parser,
    },
    value::{Scalar, Value},
};

/// The head of each of `rows` that came from a node of a file, by that node.
///
/// A head reads the node's path. The id of the record that the last `at` read
/// follows after a [`LEAD_END`], as `order 10241` follows `$[0].items[1]`, so
/// the path draws as the lead of the id. A record with no id leaves the path
/// alone.
pub(crate) fn heads<'a>(rows: impl IntoIterator<Item = &'a Row>) -> HashMap<NodeId, Arc<str>> {
    rows.into_iter()
        .filter_map(|row| {
            let node = row.origin.as_ref()?;
            let path = node.path();
            let head = match row.parent.as_ref().and_then(id_of) {
                Some(id) => format!("{path}{LEAD_END}{id}"),
                None => path,
            };
            Some((node.id(), head.into()))
        })
        .collect()
}

/// The id of `record` in words, such as `order 10241` for an `order_id` of
/// 10241.
///
/// The first field with a scalar in it whose name ends in `_id` holds the id. A
/// null there tells no record apart, and `_id` alone gives no word to read
/// before the value.
fn id_of(record: &Value) -> Option<String> {
    record.entries().into_iter().find_map(|(name, value)| {
        let word = name.strip_suffix("_id").filter(|word| !word.is_empty())?;
        let known = value.scalar().is_some_and(|scalar| scalar != Scalar::Null);
        known.then(|| format!("{word} {value}"))
    })
}

impl TableState {
    /// The count `n` of the values that the query's last `at` or `flatten`
    /// reached, in words, such as `207 items`.
    ///
    /// See also:
    /// - [`Self::item_noun`] for the word alone.
    pub fn item_count(&self, n: usize) -> String {
        format!("{} {}", cell_text::grouped(n), self.item_noun(n))
    }

    /// The word that counts `n` of the values that the query's last `at` or
    /// `flatten` reached, such as `items`, or `item` for one.
    ///
    /// The word is the last name of the step's path where that reads as a
    /// plural. Values under any other name, as `at **.sku` reaches, count as
    /// `values`. One of them counts as `value`, and so does one of a plural
    /// such as `entries`, which gives no singular by its `s` alone.
    pub fn item_noun(&self, n: usize) -> String {
        let name = self
            .chips
            .iter()
            .rfind(|chip| chip.kind == ChipKind::Scope)
            .and_then(|chip| last_name(chip.label.strip_prefix(chip.keyword)?));
        noun(n, name.as_deref(), ["value", "values"])
    }

    /// The count `n` of the file's records that hold the values which the
    /// query's last `at` or `flatten` reached, in words, such as `196 orders`.
    ///
    /// The word is the file's name up to its first `.` where that reads as a
    /// plural, so the records of `orders.json` count as `orders`. The records
    /// of any other file count as `records`.
    ///
    /// The one record of a file that is a single record, such as an object that
    /// wraps all the orders, counts as a `record` too, since the file's name
    /// says what that record holds.
    pub fn parent_count(&self, n: u64) -> String {
        let n = usize::try_from(n).unwrap_or(usize::MAX);
        format!("{} {}", cell_text::grouped(n), self.parent_noun(n))
    }

    /// The word that [`Self::parent_count`] counts `n` records by.
    fn parent_noun(&self, n: usize) -> String {
        let lone = self.query_facts().is_some_and(|facts| facts.lone);
        let name = self.name.split('.').next().filter(|_| !lone);
        noun(n, name, ["record", "records"])
    }
}

/// The word that counts `n` things of the kind that the plural `name` gives,
/// such as `items`, or `item` for one.
///
/// A `name` that reads as no plural gives way to `one` or `many`. A plural such
/// as `entries` gives way to `one` alone, since taking its `s` off leaves no
/// singular.
fn noun(n: usize, name: Option<&str>, [one, many]: [&str; 2]) -> String {
    let name = name.filter(|name| is_plural(name));
    let noun = match n {
        1 => name.and_then(singular).unwrap_or(one),
        _ => name.unwrap_or(many),
    };
    noun.to_owned()
}

/// The last name in `path`, a path in Kit's own spelling, or `None` for one
/// that ends in no name, such as `**`.
///
/// An index after the name picks among the values under that name, so it leaves
/// the name to count them.
fn last_name(path: &str) -> Option<String> {
    let ExprKind::Path(path) = parser::parse_expr(path).node.kind else {
        return None;
    };
    let last = path
        .segments
        .into_iter()
        .rfind(|segment| !matches!(segment.kind, SegmentKind::Index(_) | SegmentKind::Spread))?;
    match last.kind {
        SegmentKind::Field(ident) => Some(ident.name),
        _ => None,
    }
}

/// Whether `word` reads as an English plural in `s`, which a word such as
/// `status`, `address`, or `analysis` does not.
fn is_plural(word: &str) -> bool {
    word.len() > 1
        && word.bytes().all(|byte| byte.is_ascii_alphabetic())
        && word.ends_with('s')
        && !["ss", "us", "is"].iter().any(|end| word.ends_with(end))
}

/// The singular of `plural`, or `None` where it can take more than the final
/// `s` off, as it does for `entries` and `boxes`.
fn singular(plural: &str) -> Option<&str> {
    let longer = ["ies", "xes", "ses", "zes", "ches", "shes"];
    match longer.iter().any(|end| plural.ends_with(end)) {
        true => None,
        false => plural.strip_suffix('s'),
    }
}

#[cfg(test)]
mod tests {
    use super::heads;
    use crate::{
        buffer::BufferId,
        data_yaml,
        editor_state::EditorId,
        table::{SourceFormat, TableSource, TableState},
        test_fixture::table::{ITEMS_JSON, ran},
    };
    use std::sync::Arc;
    use stoat_kit::{
        chip::{self, Layout},
        doc::{
            Doc,
            json::{self, Dialect},
            ron,
        },
        syntax::parser,
    };
    use stoat_language::LanguageRegistry;

    /// The head of the row at `at` that `at items` gives over the JSON array
    /// `text`.
    fn item_head(text: &str, at: usize) -> String {
        let doc = json::read("orders.json", text.into(), Dialect::Json);
        let (rows, _) = ran(&doc, "at items");
        let mut heads = heads(&rows[at..=at]).into_values();
        heads.next().expect("a head").to_string()
    }

    /// A field with a word before its `_id` and a scalar in it tells the
    /// record. A list, a null, and an `_id` with no word before it do not.
    #[test]
    fn an_item_is_headed_by_its_path_and_its_parent() {
        let [idless, second_id] = [
            r#"[{"n": 1, "items": [{}]}]"#,
            r#"[{"_id": 1, "tag_id": [2], "cart_id": null, "user_id": "ada", "items": [{}]}]"#,
        ];

        assert_eq!(
            [
                item_head(ITEMS_JSON, 0),
                item_head(ITEMS_JSON, 1),
                item_head(idless, 0),
                item_head(second_id, 0),
            ],
            [
                "$[0].items[0]\u{1f}order 10241",
                "$[0].items[1]\u{1f}order 10241",
                "$[0].items[0]",
                "$[0].items[0]\u{1f}user ada",
            ],
        );
    }

    /// A table over the JSON file `name` with the chips of `query`.
    fn over(name: &str, query: &str) -> TableState {
        let source = TableSource::File {
            buffer: BufferId::new(1),
            format: SourceFormat::Json,
        };
        let mut table = TableState::new(
            source,
            name.to_string(),
            None,
            EditorId::default(),
            BufferId::new(2),
        );
        table.chips = chip::chips(query, &parser::parse(query).node, Layout::Text);
        table
    }

    /// The noun for two and the noun for one, each from the last `at` or
    /// `flatten` of a query.
    #[test]
    fn an_item_noun_is_the_paths_last_name() {
        let nouns = |query: &str| {
            let table = over("orders.json", query);
            [2, 1].map(|n| table.item_noun(n))
        };

        assert_eq!(
            [
                "at items",
                "at customer.items",
                "at **.sku",
                "at orders | flatten `items`[*].tags[0]",
                "at boxes",
                "at status",
                "at s",
                "at items.*",
                "at `line items`",
            ]
            .map(nouns),
            [
                ["items", "item"],
                ["items", "item"],
                ["values", "value"],
                ["tags", "tag"],
                ["boxes", "value"],
                ["values", "value"],
                ["values", "value"],
                ["values", "value"],
                ["values", "value"],
            ],
        );
    }

    /// The one record of a file that is a single record, such as an object
    /// around every order or a list at the root of a YAML or a RON file, takes
    /// no word from the file's name. The records in a list or a stream do.
    #[test]
    fn a_file_that_is_one_record_counts_it_as_a_record() {
        let one = |doc: Arc<Doc>| {
            let mut table = over("orders.json", "at items");
            let (rows, summary) = ran(&doc, "at items");
            (table.result.rows, table.result.summary) = (rows, Some(summary));
            (table.doc, table.ran) = (Some((0, doc)), Some((0, 0)));
            table.count_facts();
            table.parent_count(1)
        };
        let json = |text: &str, dialect| json::read("orders.json", text.into(), dialect);
        let grammar = data_yaml::grammar(&LanguageRegistry::deferred()).expect("YAML");
        let yaml = |text: &str| data_yaml::read("orders.yaml", text.into(), &grammar);

        assert_eq!(
            [
                one(json(r#"{"orders": []}"#, Dialect::Json)),
                one(yaml("- id: 1\n- id: 2\n")),
                one(ron::read("orders.ron", "[(id: 1), (id: 2)]".into())),
                one(json(r#"[{"id": 1}]"#, Dialect::Json)),
                one(json("{\"id\": 1}\n", Dialect::Ndjson)),
                one(yaml("id: 1\n---\nid: 2\n")),
            ],
            [
                "1 record", "1 record", "1 record", "1 order", "1 order", "1 order"
            ],
        );
    }

    /// The items count by their path's last name, and the records by the
    /// file's name where that reads as a plural.
    #[test]
    fn counts_word_the_items_and_their_parents() {
        let items = |n| over("orders.json", "at items").item_count(n);
        let parents = |name, n| over(name, "at items").parent_count(n);

        assert_eq!(
            [
                items(1),
                items(1200),
                parents("orders.json", 1),
                parents("orders.json", 196),
                parents("ci.json", 2),
                parents("status.json", 1),
                parents("status.json", 2),
                parents("boxes.json", 1),
                parents("boxes.json", 2),
                parents("orders.json.gz", 1200),
                parents("2026-orders.json", 2),
            ],
            [
                "1 item",
                "1,200 items",
                "1 order",
                "196 orders",
                "2 records",
                "1 record",
                "2 records",
                "1 record",
                "2 boxes",
                "1,200 orders",
                "2 records",
            ],
        );
    }
}
