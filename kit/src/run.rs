//! Runs a plan as a stream of events that the caller pulls.
//!
//! The stream reads its source only as far as the caller pulls, a batch at a
//! time, and `take` stops its upstream once its last row is out, so a grid
//! reads no more of a slow source than it asks for. Rows are final once
//! sent. Dropping the stream cancels the run.

use crate::{
    diag::{Code, Diagnostic},
    eval::{self, Fold, Notes},
    plan::{
        Bounds, Builtin, Expr, Field, Op, PathExpr, Plan, PlanSource, PlanStep, Seg, SegKind,
        SortKey,
    },
    source::Row,
    span::Span,
    value::{Kind, Record, Value},
};
use std::{
    cell::{Cell, RefCell},
    cmp::Ordering,
    collections::{hash_map::Entry, HashMap},
    iter, mem,
    rc::Rc,
    sync::Arc,
};

/// The most rows one [`Event::Rows`] carries.
const BATCH: usize = 512;

/// A chain of stages that yields a run's rows, with the source innermost.
type Rows<'a> = Box<dyn Iterator<Item = Row> + 'a>;

/// One group's values of its keys, a missing value as `None`.
type GroupKey = Vec<Option<Value>>;

/// Each step's span and the notes its stages recorded, a nested source's
/// steps before the steps they feed.
type Ledger = Rc<RefCell<Vec<(Span, Notes)>>>;

/// What a run sends, in the order it sends it.
#[derive(Debug)]
pub enum Event {
    /// Result rows in result order. A batch is final, and no later event
    /// revises it.
    Rows(Vec<Row>),
    /// The end of a run that read its rows, with what it counted.
    Done(Summary),
    /// Why the plan cannot run, sent as the stream's only event.
    Error(Diagnostic),
}

/// What a finished run counted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Summary {
    /// The rows sent.
    pub rows: u64,
    /// The rows read from the source, fewer than its total when a `take`
    /// stopped early.
    pub scanned: u64,
    /// The source's row count, which the result's rows are a part of, when
    /// the source knows it without a scan.
    ///
    /// A run with an `at`, a `flatten`, a `group`, or an `aggregate` has none,
    /// since those steps make rows of their own that the count does not hold.
    pub total: Option<u64>,
    /// Why steps skipped rows or computed nulls, in step order.
    pub notes: Vec<Note>,
}

/// A reason a step skipped a row or gave a null, with the count of rows it
/// happened to.
///
/// A filter's note reads `skipped: ` and the reason, such as
/// `skipped: qty is a string`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    /// The span of the step that recorded the note, which marks its chip.
    pub step: Span,
    pub text: String,
    pub count: u64,
}

/// A running plan, as the [`Event`]s it sends in order.
///
/// It reads its source only as the caller pulls, and dropping it cancels the
/// run.
pub struct Run<'a> {
    plan: &'a Plan,
    stream: Stream<'a>,
    scanned: Rc<Cell<u64>>,
    notes: Ledger,
    sent: u64,
}

impl Run<'_> {
    /// What the run counted, taking its notes out in step order.
    fn summary(&self) -> Summary {
        let notes = self
            .notes
            .borrow_mut()
            .iter_mut()
            .flat_map(|(step, notes)| {
                let step = *step;
                notes
                    .drain()
                    .into_iter()
                    .map(move |(text, count)| Note { step, text, count })
            })
            .collect();
        Summary {
            rows: self.sent,
            scanned: self.scanned.get(),
            total: self.plan.relation().count().filter(|_| !remakes(self.plan)),
            notes,
        }
    }
}

impl Iterator for Run<'_> {
    type Item = Event;

    fn next(&mut self) -> Option<Event> {
        match mem::replace(&mut self.stream, Stream::Ended) {
            Stream::Refused(refusal) => Some(Event::Error(refusal)),
            Stream::Flowing(mut rows) => {
                let batch: Vec<Row> = rows.by_ref().take(BATCH).collect();
                if batch.is_empty() {
                    return Some(Event::Done(self.summary()));
                }

                self.stream = Stream::Flowing(rows);
                self.sent += batch.len() as u64;
                Some(Event::Rows(batch))
            },
            Stream::Ended => None,
        }
    }
}

/// How far a run has come.
enum Stream<'a> {
    /// The plan cannot run, for the reason the run's one event gives.
    Refused(Diagnostic),
    /// Rows may remain.
    Flowing(Rows<'a>),
    Ended,
}

/// The notes of one step, which its stage adds to once per row.
struct StepNotes {
    all: Ledger,
    step: usize,
    row: Notes,
}

impl StepNotes {
    /// The value of `expr` over `row`, holding the notes it records until the
    /// row ends.
    fn eval(&mut self, expr: &Expr, row: &Row) -> Option<Value> {
        eval::eval(expr, row, &mut self.row)
    }

    /// Each field with its value over `row`, a missing one left out, which
    /// ends the row.
    fn fields(&mut self, fields: &[Field], row: &Row) -> Vec<(Arc<str>, Value)> {
        let values = fields
            .iter()
            .filter_map(|field| Some((Arc::clone(&field.name), self.eval(&field.expr, row)?)))
            .collect();
        self.count_row("");
        values
    }

    /// Ends a row, counting each note it recorded once under the step, with
    /// `prefix` before the note's text.
    fn count_row(&mut self, prefix: &str) {
        let mut all = self.all.borrow_mut();
        for (mut text, _) in self.row.drain() {
            text.insert_str(0, prefix);
            all[self.step].1.add(text);
        }
    }

    /// Ends a row, dropping the notes it recorded.
    fn forget_row(&mut self) {
        self.row.drain();
    }

    /// Notes for another stage of the same step, such as a step a `group`
    /// runs over one of its groups.
    fn again(&self) -> StepNotes {
        StepNotes {
            all: Rc::clone(&self.all),
            step: self.step,
            row: Notes::default(),
        }
    }
}

/// Runs `plan` as a stream of events the caller pulls.
///
/// The rows come in batches of at most 512, in result order, and then one
/// [`Event::Done`]. A plan with a step the engine cannot run sends one
/// [`Event::Error`] instead, and reads nothing. The source is read from the
/// first pull on, and no faster than the caller pulls.
pub fn run(plan: &Plan) -> Run<'_> {
    let scanned = Rc::new(Cell::new(0));
    let notes = Rc::new(RefCell::new(Vec::new()));
    let stream = match refusal(plan) {
        Some(refusal) => Stream::Refused(refusal),
        None => Stream::Flowing(pipeline(plan, &scanned, &notes)),
    };
    Run {
        plan,
        stream,
        scanned,
        notes,
        sent: 0,
    }
}

/// The chain of stages that yields `plan`'s rows, a query nested as its
/// source running first.
///
/// The source is scanned on the first pull. Each step takes its slot of
/// `notes` as its stage is built, so a nested source's steps come first.
fn pipeline<'a>(plan: &'a Plan, scanned: &Rc<Cell<u64>>, notes: &Ledger) -> Rows<'a> {
    let source: Rows<'a> = match &plan.source {
        PlanSource::Relation(relation) => {
            let scanned = Rc::clone(scanned);
            Box::new(
                iter::once(Arc::clone(relation))
                    .flat_map(|relation| relation.scan())
                    .inspect(move |_| scanned.set(scanned.get() + 1)),
            )
        },
        PlanSource::Plan(inner) => pipeline(inner, scanned, notes),
    };

    plan.steps.iter().fold(source, |rows, plan_step| {
        let step = {
            let mut all = notes.borrow_mut();
            all.push((plan_step.span, Notes::default()));
            all.len() - 1
        };
        let step_notes = StepNotes {
            all: Rc::clone(notes),
            step,
            row: Notes::default(),
        };
        stage(rows, &plan_step.op, step_notes)
    })
}

/// The refusal of the first step of `plan` the engine cannot run, a query
/// nested as its source and a group's own steps included.
fn refusal(plan: &Plan) -> Option<Diagnostic> {
    let nested = match &plan.source {
        PlanSource::Plan(inner) => refusal(inner),
        PlanSource::Relation(_) => None,
    };
    nested.or_else(|| step_refusal(&plan.steps))
}

/// The refusal of the first step of `steps` the engine cannot run, a group's
/// own steps included.
fn step_refusal(steps: &[PlanStep]) -> Option<Diagnostic> {
    steps.iter().find_map(|step| match &step.op {
        // FIXME: The engine runs no mutation step and no into step.
        Op::Unsupported(keyword) => Some(Diagnostic::new(
            Code::Unsupported,
            step.span,
            format!("the engine does not run `{keyword}` steps"),
        )),
        Op::Group { steps, .. } => step_refusal(steps),
        _ => None,
    })
}

/// Whether a step of `plan`, or of a query nested as its source, makes rows
/// of its own, which the source's count does not hold.
fn remakes(plan: &Plan) -> bool {
    let nested = matches!(&plan.source, PlanSource::Plan(inner) if remakes(inner));
    nested
        || plan.steps.iter().any(|step| {
            matches!(
                step.op,
                Op::At { .. } | Op::Flatten(_) | Op::Group { .. } | Op::Aggregate(_)
            )
        })
}

/// `rows` passed through the stage that runs `op`, which records its notes in
/// `notes`.
fn stage<'a>(rows: Rows<'a>, op: &'a Op, mut notes: StepNotes) -> Rows<'a> {
    match op {
        Op::At { path, bounds } => Box::new(rows.flat_map(move |row| at(&row, path, *bounds))),
        Op::Filter(expr) => Box::new(rows.filter(move |row| {
            let keep = eval::truthy(notes.eval(expr, row).as_ref());
            if keep {
                notes.forget_row();
            } else {
                notes.count_row("skipped: ");
            }
            keep
        })),
        Op::Sort(keys) => sorted(rows, keys, notes),
        Op::Take { skip, count } => Box::new(rows.skip(whole(*skip)).take(whole(*count))),
        Op::Select(fields) => Box::new(rows.map(move |row| Row {
            value: record(notes.fields(fields, &row)),
            ..row
        })),
        Op::Derive(fields) => Box::new(rows.map(move |row| {
            let derived = notes.fields(fields, &row);
            derive(row, derived)
        })),
        Op::Flatten(path) => Box::new(rows.flat_map(move |row| flatten(row, path))),
        Op::Group { keys, steps } => grouped(rows, keys, steps, notes),
        Op::Aggregate(fields) => aggregated(rows, fields, notes),
        // `run` refuses a plan that holds such a step before it builds any
        // stage.
        Op::Unsupported(_) => rows,
    }
}

/// The rows `at` moves `row` to.
///
/// A path that fans out, as every path with a `..` does, gives each value it
/// reaches, with the level of the match it came through. A path that reaches
/// one value gives that value's children, a list's elements or a record's
/// values, so a scalar, a null, or a path that reaches nothing gives no row.
fn at(row: &Row, path: &PathExpr, bounds: Bounds) -> Vec<Row> {
    let mut reached = Vec::new();
    let fanned = eval::walk(
        row.value.clone(),
        &path.segments,
        bounds,
        None,
        &mut reached,
    );
    if !fanned {
        reached = reached.pop().map_or_else(Vec::new, |(value, _)| {
            value
                .children()
                .into_iter()
                .map(|child| (child, None))
                .collect()
        });
    }

    reached
        .into_iter()
        .map(|(value, depth)| Row {
            origin: value.origin().cloned(),
            value,
            depth,
        })
        .collect()
}

/// A stage that reads all of `rows` on its first pull, then yields them in
/// the order of `keys`.
fn sorted<'a>(rows: Rows<'a>, keys: &'a [SortKey], mut notes: StepNotes) -> Rows<'a> {
    let mut input = Some(rows);
    let mut output = Vec::new().into_iter();
    Box::new(iter::from_fn(move || {
        if let Some(rows) = input.take() {
            output = sort(rows, keys, &mut notes).into_iter();
        }
        output.next()
    }))
}

/// `rows` ordered by `keys`, stably, so rows with equal keys keep their
/// order.
fn sort(rows: impl Iterator<Item = Row>, keys: &[SortKey], notes: &mut StepNotes) -> Vec<Row> {
    let mut keyed: Vec<(Vec<Option<Value>>, Row)> = rows
        .map(|row| {
            let values = keys.iter().map(|key| notes.eval(&key.expr, &row)).collect();
            notes.count_row("");
            (values, row)
        })
        .collect();

    keyed.sort_by(|(a, _), (b, _)| {
        keys.iter()
            .zip(a.iter().zip(b))
            .map(|(key, (a, b))| key_order(a.as_ref(), b.as_ref(), key.descending))
            .find(|order| order.is_ne())
            .unwrap_or(Ordering::Equal)
    });
    keyed.into_iter().map(|(_, row)| row).collect()
}

/// The order of two values of one sort key.
///
/// Values order by [`Value::sort_cmp`], reversed when descending. A missing or
/// null value sorts after every other in both directions.
fn key_order(a: Option<&Value>, b: Option<&Value>, descending: bool) -> Ordering {
    let present = |value: &&Value| value.kind() != Kind::Null;
    match (a.filter(present), b.filter(present)) {
        (Some(a), Some(b)) if descending => b.sort_cmp(a),
        (Some(a), Some(b)) => a.sort_cmp(b),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// `row` with `derived` after its fields, or a record of `this` and `derived`
/// when its value is no record.
fn derive(row: Row, derived: Vec<(Arc<str>, Value)>) -> Row {
    let Row {
        value,
        origin,
        depth,
    } = row;
    let mut fields = fields_of(value);
    fields.extend(derived);

    Row {
        value: record(fields),
        origin,
        depth,
    }
}

/// The rows `flatten` makes of `row`, one per element of the list at `path`,
/// each with its element in the list's place.
///
/// An empty list, a null, or a path that reaches nothing gives no row, and
/// any other value passes the row through.
fn flatten(row: Row, path: &PathExpr) -> Vec<Row> {
    let found = path
        .segments
        .iter()
        .try_fold(row.value.clone(), |value, seg| match &seg.kind {
            SegKind::Field(name) => value.field(name),
            _ => None,
        });
    let Some(found) = found else {
        return Vec::new();
    };

    match found.kind() {
        Kind::List => found
            .children()
            .into_iter()
            .map(|element| Row {
                value: replace(&row.value, &path.segments, element),
                origin: row.origin.clone(),
                depth: row.depth,
            })
            .collect(),
        Kind::Null => Vec::new(),
        _ => vec![row],
    }
}

/// `value` with the field `segments` lead to replaced by `element`, each
/// record on the way rebuilt from its entries.
///
/// A name a record holds twice is replaced at its last field, the one
/// [`Value::field`] reads.
fn replace(value: &Value, segments: &[Seg], element: Value) -> Value {
    let Some((seg, rest)) = segments.split_first() else {
        return element;
    };
    let mut fields = value.entries();
    let slot = match &seg.kind {
        SegKind::Field(name) => fields.iter().rposition(|(key, _)| key == name),
        _ => None,
    };
    if let Some(slot) = slot {
        fields[slot].1 = replace(&fields[slot].1, rest, element);
    }
    record(fields)
}

/// A stage that reads all of `rows` on its first pull, then runs `steps` over
/// each group of the rows that agree on `keys`, in the order each group's
/// first row came.
fn grouped<'a>(
    rows: Rows<'a>,
    keys: &'a [Field],
    steps: &'a [PlanStep],
    notes: StepNotes,
) -> Rows<'a> {
    let mut input = Some((rows, notes));
    let mut output: Rows<'a> = Box::new(iter::empty());
    Box::new(iter::from_fn(move || {
        if let Some((rows, mut notes)) = input.take() {
            let groups = gather(rows, keys, &mut notes);
            output = Box::new(groups.into_iter().flat_map(move |(key, members)| {
                let members: Rows<'a> = Box::new(members.into_iter());
                steps
                    .iter()
                    .fold(members, |rows, step| stage(rows, &step.op, notes.again()))
                    .map(move |row| keyed(keys, &key, row))
            }));
        }
        output.next()
    }))
}

/// `rows` gathered into groups by their values of `keys`, each group in the
/// order its first row came.
fn gather(
    rows: impl Iterator<Item = Row>,
    keys: &[Field],
    notes: &mut StepNotes,
) -> Vec<(GroupKey, Vec<Row>)> {
    let mut index: HashMap<GroupKey, usize> = HashMap::new();
    let mut groups: Vec<(GroupKey, Vec<Row>)> = Vec::new();
    for row in rows {
        let key: GroupKey = keys
            .iter()
            .map(|field| notes.eval(&field.expr, &row))
            .collect();
        notes.count_row("");

        match index.entry(key) {
            Entry::Occupied(slot) => groups[*slot.get()].1.push(row),
            Entry::Vacant(slot) => {
                groups.push((slot.key().clone(), vec![row]));
                slot.insert(groups.len() - 1);
            },
        }
    }
    groups
}

/// The row a group's steps gave, led by the fields of the group's `key`.
///
/// A key that is missing is left out, and a field of the row named as a key
/// gives way to the key. The row has no origin, since it stands for a group.
fn keyed(keys: &[Field], key: &[Option<Value>], row: Row) -> Row {
    let mut fields: Vec<(Arc<str>, Value)> = keys
        .iter()
        .zip(key)
        .filter_map(|(field, value)| Some((Arc::clone(&field.name), value.clone()?)))
        .collect();
    fields.extend(
        fields_of(row.value)
            .into_iter()
            .filter(|(name, _)| !keys.iter().any(|field| field.name == *name)),
    );

    Row {
        value: record(fields),
        origin: None,
        depth: None,
    }
}

/// A stage that reads all of `rows` on its first pull, then yields one row of
/// `fields` over all of them.
fn aggregated<'a>(rows: Rows<'a>, fields: &'a [Field], mut notes: StepNotes) -> Rows<'a> {
    let mut input = Some(rows);
    Box::new(iter::from_fn(move || {
        Some(aggregate(input.take()?, fields, &mut notes))
    }))
}

/// The one row of `fields` over every row of `rows`, with no origin.
///
/// Every fold of every field reads its argument at a row before the next row,
/// so a row's notes count once however many folds skip it. The rest of each
/// field then evaluates over the folds' values.
fn aggregate(rows: impl Iterator<Item = Row>, fields: &[Field], notes: &mut StepNotes) -> Row {
    let mut folds: Vec<(&Expr, Fold)> = Vec::new();
    for field in fields {
        folded(&field.expr, &mut |func, arg| {
            folds.push((arg, Fold::new(func)));
            Value::Null
        });
    }
    for row in rows {
        for (arg, fold) in &mut folds {
            let value = notes.eval(arg, &row);
            if let Some(reason) = fold.take(arg, value) {
                notes.row.add(format!("skipped: {reason}"));
            }
        }
        notes.count_row("");
    }

    let mut values = folds.into_iter().map(|(_, fold)| fold.finish());
    let no_record = Row {
        value: Value::Null,
        origin: None,
        depth: None,
    };
    let fields = fields
        .iter()
        .filter_map(|field| {
            let expr = folded(&field.expr, &mut |_, _| {
                values.next().unwrap_or(Value::Null)
            });
            let value = notes.eval(&expr, &no_record);
            notes.count_row("");
            Some((Arc::clone(&field.name), value?))
        })
        .collect();

    Row {
        value: record(fields),
        origin: None,
        depth: None,
    }
}

/// `expr` with each fold in it replaced by the value `fold` gives it, in the
/// order the folds stand in `expr`.
fn folded<'e>(expr: &'e Expr, fold: &mut impl FnMut(Builtin, &'e Expr) -> Value) -> Expr {
    match expr {
        Expr::Aggregate { func, arg } => Expr::Const(fold(*func, arg)),
        Expr::Const(_) | Expr::Path(_) => expr.clone(),
        Expr::Call { func, args } => Expr::Call {
            func: *func,
            args: args.iter().map(|arg| folded(arg, fold)).collect(),
        },
        Expr::Lambda(body) => Expr::Lambda(Box::new(folded(body, fold))),
        Expr::Not(inner) => Expr::Not(Box::new(folded(inner, fold))),
        Expr::Neg(inner) => Expr::Neg(Box::new(folded(inner, fold))),
        Expr::Binary { op, left, right } => Expr::Binary {
            op: *op,
            left: Box::new(folded(left, fold)),
            right: Box::new(folded(right, fold)),
        },
        Expr::Match { subject, pattern } => Expr::Match {
            subject: Box::new(folded(subject, fold)),
            pattern: pattern.clone(),
        },
        Expr::Range { low, high } => Expr::Range {
            low: Box::new(folded(low, fold)),
            high: Box::new(folded(high, fold)),
        },
        Expr::List(elements) => Expr::List(
            elements
                .iter()
                .map(|element| folded(element, fold))
                .collect(),
        ),
        Expr::Record(fields) => Expr::Record(
            fields
                .iter()
                .map(|field| Field {
                    name: Arc::clone(&field.name),
                    expr: folded(&field.expr, fold),
                })
                .collect(),
        ),
    }
}

/// The fields of `value`, or one field `this` that holds it when it is no
/// record.
fn fields_of(value: Value) -> Vec<(Arc<str>, Value)> {
    if value.kind() == Kind::Record {
        value.entries()
    } else {
        vec![(Arc::from("this"), value)]
    }
}

fn record(fields: Vec<(Arc<str>, Value)>) -> Value {
    Value::Record(Arc::new(Record::new(fields)))
}

fn whole(count: u64) -> usize {
    usize::try_from(count).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::{run, Event, Note, Summary};
    use crate::{
        diag::{Code, Diagnostic},
        doc::{
            csv::{self, CsvOptions},
            json, Doc,
        },
        fixtures::{CI, ORDERS, SALES},
        plan::{self, Op, Plan, PlanSource, PlanStep},
        source::{Catalog, DocRelation, Relation, Row, SourceError, SourceName, SourceOption},
        span::Span,
        syntax::parser,
    };
    use std::sync::Arc;

    /// A catalog that answers every source, named, quoted, or implied, with
    /// one document.
    struct OneDoc(Arc<Doc>);

    impl Catalog for OneDoc {
        fn implied(&self) -> Option<Arc<dyn Relation>> {
            Some(Arc::new(DocRelation(Arc::clone(&self.0))))
        }

        fn resolve(
            &self,
            _: SourceName<'_>,
            _: &[SourceOption],
        ) -> Result<Arc<dyn Relation>, SourceError> {
            self.implied().ok_or(SourceError::Unknown)
        }
    }

    /// A relation that fails the test when it is scanned.
    struct Unread;

    impl Relation for Unread {
        fn name(&self) -> &str {
            "unread"
        }

        fn count(&self) -> Option<u64> {
            None
        }

        fn scan(self: Arc<Self>) -> Box<dyn Iterator<Item = Row> + Send> {
            panic!("the relation is scanned")
        }
    }

    fn csv_doc(text: &str) -> Arc<Doc> {
        csv::parse("sales.csv", Arc::from(text), CsvOptions::default()).expect("the CSV parses")
    }

    fn json_doc(text: &str) -> Arc<Doc> {
        json::parse("orders.json", Arc::from(text)).expect("the JSON parses")
    }

    /// A CSV document of one column `n` holding `0` through `count - 1`.
    fn numbers(count: usize) -> Arc<Doc> {
        csv_doc(&format!(
            "n\n{}",
            (0..count).map(|n| format!("{n}\n")).collect::<String>()
        ))
    }

    /// The events of `text` run over `doc`.
    fn events(text: &str, doc: Arc<Doc>) -> Vec<Event> {
        let plan = plan::plan(&parser::parse(text).node, &OneDoc(doc)).expect("the text plans");
        run(&plan).collect()
    }

    /// The rows and the summary of `text` run over `doc`.
    fn ran(text: &str, doc: Arc<Doc>) -> (Vec<Row>, Summary) {
        let mut events = events(text, doc);
        let Some(Event::Done(summary)) = events.pop() else {
            panic!("{text:?} ends without Done: {events:?}");
        };
        let rows = events
            .into_iter()
            .flat_map(|event| match event {
                Event::Rows(rows) => rows,
                other => panic!("{other:?} before Done"),
            })
            .collect();
        (rows, summary)
    }

    /// Each event in brief, a batch by its row count.
    fn outline(events: &[Event]) -> Vec<String> {
        events
            .iter()
            .map(|event| match event {
                Event::Rows(rows) => format!("rows {}", rows.len()),
                Event::Done(summary) => format!("done {} of {}", summary.rows, summary.scanned),
                Event::Error(error) => format!("error {}", error.message),
            })
            .collect()
    }

    /// The text of each row's `name`, or `-` where it is missing.
    fn column(rows: &[Row], name: &str) -> Vec<String> {
        rows.iter()
            .map(|row| {
                row.value
                    .field(name)
                    .map_or_else(|| "-".to_string(), |value| value.to_string())
            })
            .collect()
    }

    /// Each row as the path of its origin and its value.
    fn shown(rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|row| {
                let path = row
                    .origin
                    .as_ref()
                    .map_or_else(|| "-".to_string(), |origin| origin.path());
                format!("{path} {}", row.value)
            })
            .collect()
    }

    /// A note on the step written `step` in `text`.
    fn note(text: &str, step: &str, note: &str, count: u64) -> Note {
        let start = text.find(step).expect("the step is in the text");
        Note {
            step: Span::new(start, start + step.len()),
            text: note.to_string(),
            count,
        }
    }

    #[test]
    fn filter_and_sort_read_as_the_spec_does() {
        let (rows, summary) = ran("filter region == \"west\"\nsort {-revenue}", csv_doc(SALES));

        assert_eq!(column(&rows, "order_id"), ["10246", "10241", "10242"]);
        assert_eq!(
            summary,
            Summary {
                rows: 3,
                scanned: 10,
                total: Some(10),
                notes: vec![]
            },
        );
    }

    #[test]
    fn a_typed_comparison_skips_and_counts_a_stray_cell() {
        let text = "filter qty >= 3 && date >= @2026-10-15";
        let stray = SALES.replace(",stoat tee,6,", ",stoat tee,n/a,");
        let (rows, summary) = ran(text, csv_doc(&stray));

        assert_eq!(column(&rows, "order_id"), ["10245", "10246", "10249"]);
        assert_eq!(
            summary.notes,
            [note(text, text, "skipped: qty is a string", 1)]
        );
    }

    #[test]
    fn a_filter_counts_a_skipped_row_once_and_a_kept_row_never() {
        let stray = SALES.replace(",stoat tee,6,", ",stoat tee,n/a,");
        let twice = "filter qty > 100 || qty < 0";
        let kept = "filter qty > 3 || region == \"west\"";

        assert_eq!(
            [twice, kept].map(|text| ran(text, csv_doc(&stray)).1.notes),
            [
                vec![note(twice, twice, "skipped: qty is a string", 1)],
                vec![]
            ],
        );
    }

    #[test]
    fn a_filter_keeps_only_true() {
        let flags = json_doc(
            r#"[{"ok": true}, {"ok": false}, {"ok": "true"}, {"ok": null}, {}, {"ok": 1}]"#,
        );

        assert_eq!(shown(&ran("filter ok", flags).0), ["$[0] {ok = true}"]);
    }

    #[test]
    fn nested_fields_filter_json() {
        let text = "from \"orders.json\"\n\
                    filter status == \"paid\" && customer.tier in [\"gold\", \"silver\"]\n\
                    sort {-total}";

        assert_eq!(
            column(&ran(text, json_doc(ORDERS)).0, "order_id"),
            ["10243", "10241"]
        );
    }

    #[test]
    fn take_stops_its_upstream() {
        let (rows, summary) = ran("take 2", csv_doc(SALES));

        assert_eq!(column(&rows, "order_id"), ["10241", "10242"]);
        assert_eq!(
            summary,
            Summary {
                rows: 2,
                scanned: 2,
                total: Some(10),
                notes: vec![]
            },
        );
    }

    #[test]
    fn take_reads_a_range_from_one() {
        let (rows, summary) = ran("take 2..3", csv_doc(SALES));

        assert_eq!(column(&rows, "order_id"), ["10242", "10243"]);
        assert_eq!(
            summary,
            Summary {
                rows: 2,
                scanned: 3,
                total: Some(10),
                notes: vec![]
            },
        );
    }

    #[test]
    fn select_narrows_and_names() {
        let found = [
            "select {order_id, customer.tier, n = items[0].qty}",
            "select {order_id, customer.tier, n = qty}",
        ]
        .map(|text| shown(&ran(text, json_doc(ORDERS)).0));

        assert_eq!(
            found,
            [
                [
                    "$[0] {order_id = 10241, customer.tier = gold, n = 2}",
                    "$[1] {order_id = 10242, customer.tier = silver, n = 2}",
                    "$[2] {order_id = 10243, customer.tier = gold, n = 1}",
                ],
                [
                    "$[0] {order_id = 10241, customer.tier = gold}",
                    "$[1] {order_id = 10242, customer.tier = silver}",
                    "$[2] {order_id = 10243, customer.tier = gold}",
                ],
            ],
        );
    }

    #[test]
    fn derive_appends() {
        let found = [
            ran(
                "take 2\nderive {big = qty >= 9, qty = qty * 2, gone = nope}",
                csv_doc(SALES),
            ),
            ran("derive {d = this * 2}", json_doc("[1, 2]")),
        ]
        .map(|(rows, _)| shown(&rows));

        assert_eq!(
            found,
            [
                vec![
                    "$[0] {order_id = 10241, date = 2026-10-13, region = west, product = stoat tee, qty = 6, revenue = 144.00, rep = ada, big = false, qty = 12}",
                    "$[1] {order_id = 10242, date = 2026-10-12, region = west, product = ermine mug, qty = 9, revenue = 126.00, rep = rue, big = true, qty = 18}",
                ],
                vec!["$[0] {this = 1, d = 2}", "$[1] {this = 2, d = 4}"],
            ],
        );
    }

    #[test]
    fn sort_keeps_ties_in_source_order_and_nulls_last() {
        let blank = csv_doc(&SALES.replace(",den lamp,11,", ",den lamp,,"));
        let found = [
            ran("sort {qty}", Arc::clone(&blank)),
            ran("sort {-qty}", blank),
            ran("sort {coupon}", json_doc(ORDERS)),
            ran("sort {-coupon}", json_doc(ORDERS)),
            ran("sort {region, -revenue}", csv_doc(SALES)),
        ]
        .map(|(rows, _)| column(&rows, "order_id"));

        assert_eq!(
            found,
            [
                vec![
                    "10244", "10243", "10241", "10242", "10248", "10249", "10245", "10247",
                    "10250", "10246"
                ],
                vec![
                    "10250", "10245", "10247", "10242", "10248", "10249", "10241", "10243",
                    "10244", "10246"
                ],
                vec!["10241", "10242", "10243"],
                vec!["10241", "10242", "10243"],
                vec![
                    "10250", "10245", "10247", "10249", "10248", "10243", "10244", "10246",
                    "10241", "10242"
                ],
            ],
        );
    }

    /// A path that reaches one value gives its children as the records, with
    /// no depth, and a scalar, a null, or a missing value gives none. The
    /// source's count is no total for rows it does not hold.
    #[test]
    fn at_makes_children_the_records() {
        let (rows, summary) = ran("at items", json_doc(ORDERS));
        let depths: Vec<Option<u32>> = rows.iter().map(|row| row.depth).collect();

        assert_eq!(
            shown(&rows),
            [
                "$[0].items[0] {sku = mug, qty = 2}",
                "$[0].items[1] {sku = tee, qty = 1}",
                "$[1].items[0] {sku = lamp, qty = 2}",
                "$[2].items[0] {sku = mat, qty = 1}",
                "$[2].items[1] {sku = pen, qty = 4}",
                "$[2].items[2] {sku = mug, qty = 1}",
            ],
        );
        assert_eq!(
            (depths, summary, ran("at coupon", json_doc(ORDERS)).0.len()),
            (
                vec![None; 6],
                Summary {
                    rows: 6,
                    scanned: 3,
                    total: None,
                    notes: vec![]
                },
                0
            ),
        );
    }

    #[test]
    fn at_on_a_record_yields_its_entries_with_keys() {
        assert_eq!(
            column(&ran("at jobs\nselect {@key}", json_doc(CI)).0, "@key"),
            ["test", "lint"],
        );
    }

    /// A path with a `..` gives the matches themselves, in document order,
    /// each with its path and the levels below the record it stands at.
    #[test]
    fn at_descent_yields_the_matches_with_depth() {
        let (rows, _) = ran("at ..timeout\nselect {@path, this, @depth}", json_doc(CI));

        assert_eq!(
            ["@path", "this", "@depth"].map(|name| column(&rows, name)),
            [
                vec![
                    "$.defaults.timeout",
                    "$.jobs.test.timeout",
                    "$.jobs.test.steps[0].meta.timeout",
                ],
                vec!["30", "45", "5"],
                vec!["2", "3", "6"],
            ],
        );
    }

    /// `depth:` keeps the matches within its levels, and each `..` of a path
    /// takes the bound from its own start.
    #[test]
    fn depth_bounds_the_walk() {
        assert_eq!(
            [
                "at depth:2 ..timeout",
                "at depth:1..3 ..timeout",
                "at depth:3..6 ..timeout",
                "at depth:2 ..test..timeout",
                "at depth:2 ..meta..timeout",
            ]
            .map(|text| shown(&ran(text, json_doc(CI)).0)),
            [
                vec!["$.defaults.timeout 30"],
                vec!["$.defaults.timeout 30", "$.jobs.test.timeout 45"],
                vec![
                    "$.jobs.test.timeout 45",
                    "$.jobs.test.steps[0].meta.timeout 5"
                ],
                vec!["$.jobs.test.timeout 45"],
                vec![],
            ],
        );
    }

    /// `nested:false` looks no further inside a match it gives, and a node
    /// shallower than the bound gives no match, so it is looked inside.
    #[test]
    fn nested_false_stops_inside_a_match() {
        let doc = r#"{"meta": {"meta": {"v": 1}}, "b": {"meta": 2}}"#;

        assert_eq!(
            [
                "at ..meta",
                "at nested:false ..meta",
                "at depth:2..3 nested:false ..meta",
            ]
            .map(|text| shown(&ran(text, json_doc(doc)).0)),
            [
                vec![
                    "$.meta {meta = {v = 1}}",
                    "$.meta.meta {v = 1}",
                    "$.b.meta 2"
                ],
                vec!["$.meta {meta = {v = 1}}", "$.b.meta 2"],
                vec!["$.meta.meta {v = 1}", "$.b.meta 2"],
            ],
        );
    }

    /// Filters on either side of `at` pick the order and then its item.
    #[test]
    fn filter_after_at_reads_the_child() {
        let text = "from \"orders.json\"\n\
                    filter order_id == 10243\n\
                    at items\n\
                    filter sku == \"pen\"";

        assert_eq!(
            shown(&ran(text, json_doc(ORDERS)).0),
            ["$[2].items[1] {sku = pen, qty = 4}"],
        );
    }

    /// Each element takes its list's place in a copy of the record, which
    /// keeps the record's origin, depth, and other fields. A dotted path
    /// rebuilds each record on the way, and a repeated key is replaced where
    /// it is read.
    #[test]
    fn flatten_keeps_the_parent_beside_each_element() {
        let text = "from \"orders.json\"\n\
                    flatten items\n\
                    select {order_id, items.sku, items.qty, customer.name}";
        let nested = json_doc(r#"[{"id": 1, "order": {"no": 7, "lines": [1, 2]}}]"#);
        let repeated = json_doc(r#"[{"t": [9], "t": [1, 2]}]"#);
        let deep = "at ..test\nflatten steps\nselect {@depth, steps.meta.timeout}";

        assert_eq!(
            [
                ran(text, json_doc(ORDERS)),
                ran("flatten order.lines", nested),
                ran("flatten t", repeated),
                ran(deep, json_doc(CI)),
            ]
            .map(|(rows, _)| shown(&rows)),
            [
                vec![
                    "$[0] {order_id = 10241, items.sku = mug, items.qty = 2, customer.name = Ada}",
                    "$[0] {order_id = 10241, items.sku = tee, items.qty = 1, customer.name = Ada}",
                    "$[1] {order_id = 10242, items.sku = lamp, items.qty = 2, customer.name = Lin}",
                    "$[2] {order_id = 10243, items.sku = mat, items.qty = 1, customer.name = Kai}",
                    "$[2] {order_id = 10243, items.sku = pen, items.qty = 4, customer.name = Kai}",
                    "$[2] {order_id = 10243, items.sku = mug, items.qty = 1, customer.name = Kai}",
                ],
                vec![
                    "$[0] {id = 1, order = {no = 7, lines = 1}}",
                    "$[0] {id = 1, order = {no = 7, lines = 2}}",
                ],
                vec!["$[0] {t = [9], t = 1}", "$[0] {t = [9], t = 2}"],
                vec!["$.jobs.test {@depth = 2, steps.meta.timeout = 5}"],
            ],
        );
    }

    /// A record whose list is empty, null, or missing has no element to give
    /// a row, and one whose field holds no list passes through as it is.
    #[test]
    fn flatten_drops_an_empty_null_or_missing_list() {
        let tags = json_doc(
            r#"[{"id": 1, "tags": ["a", "b"]}, {"id": 2, "tags": []}, {"id": 3, "tags": null},
                {"id": 4}, {"id": 5, "tags": "c"}]"#,
        );

        let (rows, summary) = ran("flatten tags", tags);

        assert_eq!(
            shown(&rows),
            [
                "$[0] {id = 1, tags = a}",
                "$[0] {id = 1, tags = b}",
                "$[4] {id = 5, tags = c}",
            ],
        );
        assert_eq!(
            summary,
            Summary {
                rows: 3,
                scanned: 5,
                total: None,
                notes: vec![]
            },
        );
    }

    /// Each fold reads every row, `count this` counts them, and a fold passes
    /// over a missing or null value. The folds of no row give 0 for `sum` and
    /// `count` and null for the rest. The one row has no origin and no total
    /// beside it.
    #[test]
    fn aggregate_folds_the_whole_input() {
        let text = "aggregate {revenue = sum revenue, orders = count this, top = max qty, \
                    low = min rep}";
        let (rows, summary) = ran(text, csv_doc(SALES));
        let none = "filter qty > 100\n\
                    aggregate {s = sum revenue, n = count this, top = max qty, avg = average qty}";
        let coupons = "aggregate {coupons = count coupon, low = min coupon}";

        assert_eq!(
            [
                shown(&rows),
                shown(&ran(none, csv_doc(SALES)).0),
                shown(&ran(coupons, json_doc(ORDERS)).0),
            ],
            [
                ["- {revenue = 1831.50, orders = 10, top = 11, low = ada}"],
                ["- {s = 0, n = 0, top = null, avg = null}"],
                ["- {coupons = 1, low = ERM10}"],
            ],
        );
        assert_eq!(
            summary,
            Summary {
                rows: 1,
                scanned: 10,
                total: None,
                notes: vec![]
            },
        );
    }

    /// Each group gives the rows its steps make of its records, led by its
    /// keys, and a missing key is left out of its group's rows.
    #[test]
    fn group_runs_its_pipeline_per_key() {
        let text = "group {region} (aggregate {n = count this})\nsort {-n, region}";
        let (rows, summary) = ran(text, csv_doc(SALES));

        assert_eq!(
            summary,
            Summary {
                rows: 4,
                scanned: 10,
                total: None,
                notes: vec![]
            },
        );
        assert_eq!(
            [
                shown(&rows),
                shown(
                    &ran(
                        "group {coupon} (aggregate {n = count this})",
                        json_doc(ORDERS)
                    )
                    .0
                ),
            ],
            [
                vec![
                    "- {region = east, n = 3}",
                    "- {region = south, n = 3}",
                    "- {region = west, n = 3}",
                    "- {region = north, n = 1}",
                ],
                vec![
                    "- {coupon = ERM10, n = 1}",
                    "- {n = 1}",
                    "- {coupon = null, n = 1}"
                ],
            ],
        );
    }

    /// A filter after `group` reads the groups' rows, in the order each group
    /// first came.
    #[test]
    fn a_filter_after_group_filters_groups() {
        let text = "group {region} (aggregate {n = count this})\nfilter n >= 3";

        assert_eq!(
            column(&ran(text, csv_doc(SALES)).0, "region"),
            ["west", "south", "east"],
        );
    }

    /// Operators and functions work over folds as over any value, and an
    /// operator's note counts once. An average is a decimal when every number
    /// it takes is one, and a float otherwise.
    #[test]
    fn average_and_arithmetic_combine() {
        let text = "aggregate {avg = sum revenue / count this, mean = average revenue, \
                    qty = average qty, big = max qty > 10, top = text.upper (max rep), \
                    bad = max rep + 1}";
        let (rows, summary) = ran(text, csv_doc(SALES));
        let mixed = "aggregate {m = average ((as decimal d) ?? v), n = average (as decimal d)}\n\
                     derive {t = m.@type, u = n.@type}";

        assert_eq!(
            [
                shown(&rows),
                shown(&ran(mixed, json_doc(r#"[{"v": 1}, {"d": "2.50"}]"#)).0),
            ],
            [
                ["- {avg = 183.15, mean = 183.15, qty = 8.1, big = true, top = SOL, bad = null}"],
                ["- {m = 1.75, n = 2.50, t = float, u = decimal}"],
            ],
        );
        assert_eq!(
            summary.notes,
            [note(text, text, "string and int do not compute", 1)],
        );
    }

    /// A fold skips a value that is no number, and a row counts once under
    /// its step however many folds skip it. A group's folds count under the
    /// `group`.
    #[test]
    fn sum_skips_and_notes_a_stray_value() {
        let stray = json_doc(
            r#"[{"k": "a", "v": 1}, {"k": "a", "v": "x"}, {"k": "b", "v": "y"},
                {"k": "b", "v": 2}]"#,
        );
        let flat = "aggregate {s = sum v, m = average v}";
        let group = "group {k} (aggregate {s = sum v})";
        let grouped = format!("take 10\n{group}");
        let [(flat_rows, flat_summary), (grouped_rows, grouped_summary)] =
            [flat, &grouped].map(|text| ran(text, Arc::clone(&stray)));

        assert_eq!(
            [shown(&flat_rows), shown(&grouped_rows)],
            [
                vec!["- {s = 3, m = 1.5}"],
                vec!["- {k = a, s = 1}", "- {k = b, s = 2}"],
            ],
        );
        assert_eq!(
            [flat_summary.notes, grouped_summary.notes],
            [
                vec![note(flat, flat, "skipped: v is a string", 2)],
                vec![note(&grouped, group, "skipped: v is a string", 2)],
            ],
        );
    }

    /// A key that notes something counts its note once per row under the
    /// `group`, and rows whose keys are all null share one group.
    #[test]
    fn a_group_counts_its_key_notes_once_per_row() {
        let text = "group {k = as int \"x\"} (aggregate {n = count this})";
        let (rows, summary) = ran(text, csv_doc(SALES));

        assert_eq!(shown(&rows), ["- {k = null, n = 10}"]);
        assert_eq!(
            summary.notes,
            [note(text, text, "cannot read \"x\" as int", 10)],
        );
    }

    /// A group's rows stand for many records, so none has an origin. Each
    /// leads with its keys, and a field of the row named as a key gives way.
    #[test]
    fn grouped_rows_have_no_origin() {
        assert_eq!(
            shown(&ran("group {region} (take 1)", csv_doc(SALES)).0),
            [
                "- {region = west, order_id = 10241, date = 2026-10-13, product = stoat tee, qty = 6, revenue = 144.00, rep = ada}",
                "- {region = south, order_id = 10243, date = 2026-10-03, product = ermine mug, qty = 4, revenue = 56.00, rep = mo}",
                "- {region = east, order_id = 10245, date = 2026-10-31, product = ermine mug, qty = 10, revenue = 140.00, rep = sol}",
                "- {region = north, order_id = 10249, date = 2026-10-19, product = ermine mug, qty = 9, revenue = 126.00, rep = rue}",
            ],
        );
    }

    /// A `let` binds a pipeline whose rows feed the query that reads it by
    /// name, and the total stays the source's.
    #[test]
    fn a_let_binds_a_pipeline() {
        let text = "let west = (from sales | filter region == \"west\")\nfrom west | take 2";
        let (rows, summary) = ran(text, csv_doc(SALES));

        assert_eq!(column(&rows, "order_id"), ["10241", "10242"]);
        assert_eq!(
            summary,
            Summary {
                rows: 2,
                scanned: 2,
                total: Some(10),
                notes: vec![]
            },
        );
    }

    /// A query in parentheses runs first, and its rows feed the steps after
    /// it. One that makes rows of its own leaves the run no total.
    #[test]
    fn a_parenthesized_source_runs_first() {
        let text = "from (from sales | take 3) | filter qty > 5";
        let (rows, summary) = ran(text, csv_doc(SALES));
        let folded = "from (from sales | aggregate {n = count this}) | take 1";

        assert_eq!(column(&rows, "order_id"), ["10241", "10242"]);
        assert_eq!(
            [summary, ran(folded, csv_doc(SALES)).1],
            [
                Summary {
                    rows: 2,
                    scanned: 3,
                    total: Some(10),
                    notes: vec![]
                },
                Summary {
                    rows: 1,
                    scanned: 10,
                    total: None,
                    notes: vec![]
                },
            ],
        );
    }

    /// The notes of a nested source's steps come before those of the steps it
    /// feeds, each under its own step.
    #[test]
    fn a_nested_source_counts_its_notes_first() {
        let text = "from (from sales | filter qty >= 0) | filter revenue >= 0";
        let stray = SALES
            .replace(",stoat tee,6,", ",stoat tee,n/a,")
            .replace(",649.00,", ",n/a,");
        let (rows, summary) = ran(text, csv_doc(&stray));

        assert_eq!(
            column(&rows, "order_id"),
            ["10242", "10243", "10244", "10245", "10247", "10248", "10249", "10250"],
        );
        assert_eq!(
            summary.notes,
            [
                note(text, "filter qty >= 0", "skipped: qty is a string", 1),
                note(
                    text,
                    "filter revenue >= 0",
                    "skipped: revenue is a string",
                    1
                ),
            ],
        );
    }

    #[test]
    fn notes_follow_step_order_and_count_rows() {
        let text = "filter revenue > 0\n\
                    sort {as int \"s\"}\n\
                    derive {d = as int \"d\", e = as int \"d\"}\n\
                    select {f = as int \"f\"}";
        let (_, summary) = ran(text, csv_doc(&SALES.replace(",649.00,", ",n/a,")));

        assert_eq!(
            summary.notes,
            [
                note(
                    text,
                    "filter revenue > 0",
                    "skipped: revenue is a string",
                    1
                ),
                note(text, "sort {as int \"s\"}", "cannot read \"s\" as int", 9),
                note(
                    text,
                    "derive {d = as int \"d\", e = as int \"d\"}",
                    "cannot read \"d\" as int",
                    9
                ),
                note(
                    text,
                    "select {f = as int \"f\"}",
                    "cannot read \"f\" as int",
                    9
                ),
            ],
        );
    }

    #[test]
    fn rows_arrive_in_batches_of_512() {
        let found = [
            events("", numbers(1025)),
            events("", numbers(1024)),
            events("filter false", csv_doc(SALES)),
        ]
        .map(|events| outline(&events));

        assert_eq!(
            found,
            [
                vec!["rows 512", "rows 512", "rows 1", "done 1025 of 1025"],
                vec!["rows 512", "rows 512", "done 1024 of 1024"],
                vec!["done 0 of 10"],
            ],
        );
    }

    #[test]
    fn an_unsupported_step_is_the_only_event() {
        let found = [
            "delete",
            "take 1\ndelete",
            "group {region} (delete)",
            "from (from x | delete)",
            "let a = (from x | delete)\nfrom a",
        ]
        .map(|text| {
            let events = events(text, json_doc(ORDERS));
            let [Event::Error(error)] = events.as_slice() else {
                panic!("{text:?} sends {events:?}");
            };
            error.clone()
        });
        let refusal = |start| {
            Diagnostic::new(
                Code::Unsupported,
                Span::new(start, start + 6),
                "the engine does not run `delete` steps",
            )
        };

        assert_eq!(
            found,
            [
                refusal(0),
                refusal(7),
                refusal(16),
                refusal(15),
                refusal(18)
            ]
        );
    }

    #[test]
    fn nothing_is_read_before_the_first_pull_or_for_a_refused_plan() {
        let step = |op| PlanStep {
            op,
            span: Span::new(0, 6),
        };
        let unread = |steps| Plan {
            source: PlanSource::Relation(Arc::new(Unread)),
            steps,
            resolved: vec![],
        };
        let nested = |inner: Plan, steps| Plan {
            source: PlanSource::Plan(Box::new(inner)),
            steps,
            resolved: vec![],
        };
        let take = || step(Op::Take { skip: 0, count: 1 });

        drop(run(&unread(vec![take()])));
        drop(run(&nested(unread(vec![take()]), vec![take()])));

        assert_eq!(
            [
                unread(vec![take(), step(Op::Unsupported("delete"))]),
                unread(vec![step(Op::Group {
                    keys: vec![],
                    steps: vec![take(), step(Op::Unsupported("delete"))],
                })]),
                nested(unread(vec![step(Op::Unsupported("delete"))]), vec![take()]),
            ]
            .map(|plan| outline(&run(&plan).collect::<Vec<_>>())),
            [["error the engine does not run `delete` steps"]; 3],
        );
    }
}
