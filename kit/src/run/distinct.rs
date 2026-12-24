use super::{GroupKey, Rows, StepNotes, buffered, flow, record};
use crate::{plan::Field, source::Row};
use std::{collections::HashSet, sync::Arc};

/// A stage that reads all of `rows`, then yields one row per distinct value of
/// `keys`, in the order each value's first row came.
pub(super) fn distinct<'a>(rows: Rows<'a>, keys: &'a [Field], notes: StepNotes) -> Rows<'a> {
    buffered(
        rows,
        (HashSet::new(), Vec::new(), notes),
        move |(seen, kept, notes), row| kept.extend(first(row, keys, seen, notes)),
        |(_, kept, _)| flow(kept),
    )
}

/// The row that stands for the value of `keys` that `row` has, or `None` when
/// `seen` holds the value.
///
/// It is a record of the keys alone, less the missing ones. With no keys, a row's
/// whole value is its key. A missing key is another value than a null one. The
/// row has no origin, since it stands for every row of its value.
fn first(
    row: Row,
    keys: &[Field],
    seen: &mut HashSet<GroupKey>,
    notes: &mut StepNotes,
) -> Option<Row> {
    let key: GroupKey = if keys.is_empty() {
        vec![Some(row.value.clone())]
    } else {
        keys.iter()
            .map(|field| notes.eval(&field.expr, &row))
            .collect()
    };
    notes.count_row();
    if !seen.insert(key.clone()) {
        return None;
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
    Some(Row {
        value,
        origin: None,
        depth: None,
        parent: None,
        elements: Vec::new(),
        matches: Vec::new(),
    })
}
