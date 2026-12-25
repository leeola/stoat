use super::{Flow, GroupKey, Merged, Rows, StepNotes, buffered, record};
use crate::{
    plan::Field,
    source::{Behind, Row},
};
use std::{
    collections::{HashMap, hash_map::Entry},
    sync::Arc,
};

/// The rows a `distinct` has read, by their values of its keys.
#[derive(Default)]
struct Values {
    /// The place in `merged` of the rows of each value.
    index: HashMap<GroupKey, usize>,
    /// The rows of each value, in the order each one's first row came.
    merged: Vec<Merged>,
}

impl Values {
    /// Merges `row` with the rows of its value of `keys`.
    ///
    /// With no keys, a row's whole value is its key. A missing key is another
    /// value than a null one.
    fn add(&mut self, row: &Row, keys: &[Field], notes: &mut StepNotes) {
        let key: GroupKey = if keys.is_empty() {
            vec![Some(row.value.clone())]
        } else {
            keys.iter()
                .map(|field| notes.eval(&field.expr, row))
                .collect()
        };
        notes.count_row();

        let place = match self.index.entry(key) {
            Entry::Occupied(slot) => *slot.get(),
            Entry::Vacant(slot) => {
                self.merged.push(Merged::new(slot.key().clone()));
                *slot.insert(self.merged.len() - 1)
            },
        };
        self.merged[place].add(row);
    }
}

/// A stage that reads all of `rows`, then yields one row per distinct value of
/// `keys`, in the order each value's first row came.
pub(super) fn distinct<'a>(rows: Rows<'a>, keys: &'a [Field], notes: StepNotes) -> Rows<'a> {
    buffered(
        rows,
        (Values::default(), notes),
        move |(values, notes), row| values.add(&row, keys, notes),
        move |(values, _)| {
            let merged = values.merged.into_iter();
            Box::new(merged.map(move |rows| Flow::Row(row_of(keys, rows.behind()))))
        },
    )
}

/// The row that stands for the records `behind` it, which agree on `keys`.
///
/// It is a record of the keys alone, less the missing ones. With no keys, it is
/// the whole value of the records. The row has no origin, since it stands for
/// every row of its value.
fn row_of(keys: &[Field], behind: Arc<Behind>) -> Row {
    let value = match behind.keys.as_slice() {
        [Some(whole)] if keys.is_empty() => whole.clone(),
        key => {
            let present = keys
                .iter()
                .zip(key)
                .filter_map(|(field, value)| Some((Arc::clone(&field.name), value.clone()?)));
            record(present.collect())
        },
    };

    Row {
        value,
        origin: None,
        depth: None,
        parent: None,
        elements: Vec::new(),
        matches: Vec::new(),
        behind: Some(behind),
    }
}
