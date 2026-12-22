use super::{GroupKey, Rows, StepNotes, record};
use crate::{plan::Field, source::Row};
use std::{collections::HashSet, iter, sync::Arc};

/// A stage that reads all of `rows` on its first pull, then yields one row per
/// distinct value of `keys`, in the order each value's first row came.
pub(super) fn distinct<'a>(rows: Rows<'a>, keys: &'a [Field], mut notes: StepNotes) -> Rows<'a> {
    let mut input = Some(rows);
    let mut output = Vec::new().into_iter();
    Box::new(iter::from_fn(move || {
        if let Some(rows) = input.take() {
            output = firsts(rows, keys, &mut notes).into_iter();
        }
        output.next()
    }))
}

/// One row per distinct value of `keys` among `rows`, a record of the keys
/// alone as the first row of the value has them, less the missing ones.
///
/// With no keys, a row's whole value is its key. A missing key is another value
/// than a null one. A row has no origin, since it stands for every row of its
/// value.
fn firsts(rows: impl Iterator<Item = Row>, keys: &[Field], notes: &mut StepNotes) -> Vec<Row> {
    let mut seen: HashSet<GroupKey> = HashSet::new();
    let mut kept = Vec::new();
    for row in rows {
        let key: GroupKey = if keys.is_empty() {
            vec![Some(row.value.clone())]
        } else {
            keys.iter()
                .map(|field| notes.eval(&field.expr, &row))
                .collect()
        };
        notes.count_row();
        if !seen.insert(key.clone()) {
            continue;
        }

        let value = if keys.is_empty() {
            row.value
        } else {
            let present = keys
                .iter()
                .zip(key)
                .filter_map(|(field, value)| Some((Arc::clone(&field.name), value?)));
            record(present.collect())
        };
        kept.push(Row {
            value,
            origin: None,
            depth: None,
            parent: None,
            matches: Vec::new(),
        });
    }
    kept
}
