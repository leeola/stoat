//! The words for what an `at` or a `flatten` takes from inside a file's
//! records.
//!
//! The text of a file shows a value that an `at` reached by the value's own
//! lines, which tell neither where the value stands in the file nor which
//! record holds it. A head over the lines reads both. The values that either
//! step reached count by the last name of its path, such as `3 items`.

use crate::{multi_buffer::LEAD_END, table::TableState};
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
    /// The word that counts `n` of the values that the query's last `at` or
    /// `flatten` reached, such as `items`, or `item` for one.
    ///
    /// The word is the last name of the step's path where that reads as a
    /// plural. Values under any other name, as `at **.sku` reaches, count as
    /// `values`. One of them counts as `value`, and so does one of a plural
    /// such as `entries`, which gives no singular by its `s` alone.
    pub(super) fn item_noun(&self, n: usize) -> String {
        let name = self
            .chips
            .iter()
            .rfind(|chip| chip.kind == ChipKind::Scope)
            .and_then(|chip| last_name(chip.label.strip_prefix(chip.keyword)?))
            .filter(|name| is_plural(name));

        let noun = match (n, name.as_deref()) {
            (1, name) => name.and_then(singular).unwrap_or("value"),
            (_, name) => name.unwrap_or("values"),
        };
        noun.to_owned()
    }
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
        editor_state::EditorId,
        table::{SourceFormat, TableSource, TableState},
        test_fixture::table::{ITEMS_JSON, ran},
    };
    use stoat_kit::{
        chip::{self, Layout},
        doc::json::{self, Dialect},
        syntax::parser,
    };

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

    /// The noun for two and the noun for one, each from the last `at` or
    /// `flatten` of a query.
    #[test]
    fn an_item_noun_is_the_paths_last_name() {
        let nouns = |query: &str| {
            let source = TableSource::File {
                buffer: BufferId::new(1),
                format: SourceFormat::Json,
            };
            let mut table = TableState::new(
                source,
                "orders.json".to_string(),
                None,
                EditorId::default(),
                BufferId::new(2),
            );
            table.chips = chip::chips(query, &parser::parse(query).node, Layout::Text);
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
}
