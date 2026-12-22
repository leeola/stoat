//! The way back from a regrouped record to the source records behind it.
//!
//! A `group` or a `distinct` makes one record of many, so the record it makes
//! has no origin in the source to open. The records behind it are the source
//! records whose keys hold its values, and a query can read those.

use crate::{
    edit,
    syntax::{
        ast::{ExprKind, StepKind},
        parser,
    },
    value::Value,
};

/// The query that reads the source records behind one record of the `group` or
/// `distinct` at `step` of `query`.
///
/// It is the text of `query` before that step, then a `filter` for each key on
/// a line of its own. A filter keeps the records whose key equals the value
/// that `keys` holds for it, or those that miss the key where that is `None`.
///
/// `step` counts from 0 and leaves the `from` out. `keys` holds the values in
/// the order of the step's keys, and a `distinct` that lists no field has the
/// whole record as its one key. Any other step has no key, so its text is the
/// query before it. A `step` past the last one gives `query` unchanged.
///
/// A key does not lead back where its value is one that [`edit::literal`] has
/// no spelling for.
pub fn back(query: &str, step: usize, keys: &[Option<Value>]) -> String {
    let parsed = parser::parse(query).node;
    let Some(step) = parsed.steps.get(step) else {
        return query.to_string();
    };

    let mut text = query[..step.span.start as usize]
        .trim_end_matches(|c: char| c.is_whitespace() || c == '|')
        .to_string();
    for (key, value) in key_texts(&step.kind).iter().zip(keys) {
        text.push('\n');
        text.push_str(&edit::filter_step(key, false, value.as_ref()));
    }
    text
}

/// The text of each key that a step tells records apart by.
///
/// Any key but a path stands in parentheses, since a comparison does not chain
/// with the `==` of a filter, and `missing` would read only a part of the key.
fn key_texts(kind: &StepKind) -> Vec<String> {
    let by = match kind {
        StepKind::Group { by, .. } | StepKind::Distinct(Some(by)) => by,
        StepKind::Distinct(None) => return vec!["this".to_string()],
        _ => return Vec::new(),
    };
    by.items
        .iter()
        .map(|item| match item.value.kind {
            ExprKind::Path(_) => item.value.to_string(),
            _ => format!("({})", item.value),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::back;
    use crate::{
        doc::json::{self, Dialect},
        fixtures::OneDoc,
        plan,
        run::{self, Event, RunOptions},
        syntax::parser,
        value::{Record, Value},
    };
    use std::sync::Arc;

    /// A filter reads each key's expression rather than its name, and tests
    /// whether a key with no value is missing. A step with no key gives the
    /// query before it, and a step past the last gives the whole query.
    #[test]
    fn back_filters_on_each_key() {
        let gold = || Some(Value::Str(Arc::from("gold")));
        let record = Value::Record(Arc::new(Record::new(vec![(Arc::from("a"), Value::Int(1))])));
        let tiers = "from \"orders.json\"\ngroup {customer.tier} (aggregate {n = count this})";
        let aliased = "from o | filter a > 1 | distinct {t = customer.tier, region}";
        let compared = "from o\ngroup {same = a == b} (take 1)";

        assert_eq!(
            [
                back(tiers, 0, &[gold()]),
                back(tiers, 0, &[None]),
                back(aliased, 1, &[gold(), Some(Value::Int(3))]),
                back("from o\ndistinct", 0, &[Some(record)]),
                back("from o\ntake 1", 4, &[]),
                back("from o | aggregate {n = count this}", 0, &[None]),
            ],
            [
                "from \"orders.json\"\nfilter customer.tier == \"gold\"",
                "from \"orders.json\"\nfilter missing customer.tier",
                "from o | filter a > 1\nfilter customer.tier == \"gold\"\nfilter region == 3",
                "from o\nfilter this == {a = 1}",
                "from o\ntake 1",
                "from o",
            ],
        );
        assert_eq!(
            [Some(Value::Bool(true)), None].map(|key| back(compared, 0, &[key])),
            [
                "from o\nfilter (a == b) == true",
                "from o\nfilter missing (a == b)",
            ],
        );
    }

    /// The query of each group's keys reads the records that the group holds,
    /// also where a key is null, missing, or an undetermined test, and where an
    /// expression is missing. Each `id` is a power of two, so a sum tells which
    /// records it adds up.
    #[test]
    fn back_reads_the_records_behind_each_group() {
        let orders = r#"[{"id": 1, "tier": "gold", "qty": 1}, {"id": 2, "tier": null, "qty": 2},
            {"id": 4, "qty": 2}, {"id": 8, "tier": "gold", "qty": 1.0},
            {"id": 16, "tier": "gold", "qty": 3}, {"id": 32}]"#;
        let docs = OneDoc(json::read("o", Arc::from(orders), Dialect::Json));
        let ran = |text: &str| -> Vec<Value> {
            let plan = plan::plan(&parser::parse(text).node, &docs).expect("the text plans");
            run::run(&plan, RunOptions::default())
                .flat_map(|event| match event {
                    Event::Rows(rows) => rows,
                    _ => Vec::new(),
                })
                .map(|row| row.value)
                .collect()
        };
        let ids = |rows: &[Value]| -> Vec<Option<Value>> {
            rows.iter().map(|row| row.field("ids")).collect()
        };

        let round_trip = |by: &str, names: &[&str]| {
            let query = format!("from o\ngroup {{{by}}} (aggregate {{ids = sum id}})");
            let groups = ran(&query);
            let behind = groups.iter().flat_map(|group| {
                let keys: Vec<_> = names.iter().map(|name| group.field(name)).collect();
                let text = back(&query, 0, &keys);
                ran(&format!("{text}\naggregate {{ids = sum id}}"))
            });
            [ids(&groups), ids(&behind.collect::<Vec<_>>())]
        };

        let tiers = [9, 2, 4, 16, 32].map(|sum| Some(Value::Int(sum)));
        let labels = [25, 38].map(|sum| Some(Value::Int(sum)));
        assert_eq!(
            [
                round_trip("tier, many = qty > 1", &["tier", "many"]),
                round_trip("label = tier ?? nick", &["label"]),
            ],
            [
                [tiers.to_vec(), tiers.to_vec()],
                [labels.to_vec(), labels.to_vec()],
            ],
        );
    }
}
