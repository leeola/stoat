//! Runs a plan as a stream of events that the caller pulls.
//!
//! The stream reads its source only as far as the caller pulls, a batch at a
//! time, and `take` stops its upstream once its last row is out, so a grid
//! reads no more of a slow source than it asks for. Rows are final once
//! sent.
//!
//! Dropping the stream cancels the run. A scan that keeps no row still sends an
//! event for every 1,024 records it reads, so the caller gets the chance.

use crate::{
    diag::{Code, Diagnostic, Fix},
    doc::{Doc, NodeId, NodeRef},
    edit,
    eval::{self, Fold, Notes, Truth},
    export::{FileOutput, Writer},
    mutate::{self, WriteSet},
    plan::{
        Bounds, Builtin, Expr, Field, IntoMode, JoinCond, JoinSide, Op, PathExpr, Plan, PlanSource,
        PlanStep, Root, SetField, Sink, SortKey, TableName,
    },
    shape,
    source::{Behind, Element, Parent, Relation, Row, Scanned, SqlError, SqlRelation, SqlResult},
    span::Span,
    sql::{self, Compiled},
    value::{Kind, Record, Tagged, Value},
};
use std::{
    cell::{Cell, RefCell},
    cmp::Ordering,
    collections::{HashMap, HashSet, VecDeque, hash_map::Entry},
    iter, mem,
    rc::Rc,
    sync::Arc,
    time::Duration,
};
use warn::Times;

mod distinct;
mod filter;
mod warn;

/// The most rows one [`Event::Rows`] carries.
const BATCH: usize = 512;

/// A chain of stages that yields a run's rows and the ticks between them, with
/// the source innermost.
type Rows<'a> = Box<dyn Iterator<Item = Flow> + 'a>;

/// Puts the stage that runs one step behind the rows it is given.
///
/// A `group` calls the function of each of its steps once per group, and the
/// calls share what it holds, such as the right side of a join.
type Stage<'a> = Box<dyn Fn(Rows<'a>, StepNotes) -> Rows<'a> + 'a>;

/// One group's values of its keys, a missing value as `None`.
type GroupKey = Vec<Option<Value>>;

/// The notes of each step, a nested source's steps before the steps they feed.
type Ledger = Rc<RefCell<Vec<Tally>>>;

/// The first failure of a run, a source that did not read, a decimal that met a
/// float, a second match of a `join one:true`, a key of a `group` that would hide
/// another field, or the failure of a query after `in`, which ends the run.
type Fault = Rc<RefCell<Option<Diagnostic>>>;

/// What the run handed a SQL engine, which the statement of the plan's own
/// source stores once it has run.
type PushedSlot = Rc<RefCell<Option<Pushed>>>;

/// The rows that each step of a run's own plan has yielded, which
/// [`Summary::step_counts`] holds once the run ends.
type Counts = Rc<RefCell<Vec<Option<u64>>>>;

/// What a run sends, in the order it sends it.
#[derive(Debug)]
pub enum Event {
    /// What the run handed a SQL engine, sent once before the first rows when
    /// the plan's own source is a relation that the engine holds.
    Pushed(Pushed),
    /// Result rows in result order, at most 512, and fewer when a source has read
    /// [`TICK_RECORDS`] more records or the rows end. A batch is final, and no
    /// later event revises it.
    ///
    /// [`TICK_RECORDS`]: crate::source::TICK_RECORDS
    Rows(Vec<Row>),
    /// How far the run has come, sent when a source has read [`TICK_RECORDS`] more
    /// records and no row waits to go out.
    ///
    /// A caller that drops the run here stops a scan that may keep no row for long.
    ///
    /// [`TICK_RECORDS`]: crate::source::TICK_RECORDS
    Progress(Progress),
    /// A problem of the query that leaves its result standing.
    ///
    /// One that the plan shows, such as an unbounded `**` over a large source,
    /// comes before the first rows. One that the run's time shows, a slow step,
    /// comes last before [`Event::Done`].
    Warning(Diagnostic),
    /// The end of a run that read its rows, with what it counted and the
    /// write its query's `into` or `set` asks for.
    Done(Summary),
    /// Why the plan cannot run, sent as the stream's only event, or why a
    /// source did not read or a step could not compute, which ends the stream.
    Error(Diagnostic),
}

/// How much a run has read and matched so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Progress {
    /// The records read from the source.
    pub records: u64,
    /// The bytes of the source's text read, 0 for a source with no text.
    pub bytes: u64,
    /// The rows that reached the first step that holds them back, or the rows sent
    /// when no step does.
    ///
    /// A `sort`, a `distinct`, a `group`, an `aggregate`, and a `set` read every row
    /// before they give one, so the count of the rows sent would stay 0 while a long
    /// scan finds its matches. Only the query's own steps are looked at, so the rows
    /// that a nested source still sorts are not among these.
    ///
    /// Behind a step that the source's SQL statement ran, which has no count in
    /// [`Summary::step_counts`] either, these are the rows sent.
    pub matched: u64,
}

/// What a run reports beyond its rows, its notes, and its counts.
#[derive(Clone, Copy, Debug, Default)]
pub struct RunOptions {
    /// Whether each row carries the file values that made its filters true, in
    /// [`Row::matches`].
    ///
    /// The rest of what the run sends stays the same. To find every such value
    /// the run also judges the right side of a `||` whose left side is true and
    /// the elements of an `any` after its first true one, so it can run a query
    /// after `in` that a run without matches never reaches.
    pub matches: bool,
    /// A monotonic clock that the run times its steps with to find a slow one, or
    /// `None` to time nothing.
    ///
    /// The run reads it twice for each record that its source and each of its steps
    /// give, so a clock that is slow to read slows the run.
    pub clock: Option<fn() -> Duration>,
}

/// What a finished run counted, and the write its query's `into` or `set`
/// asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Summary {
    /// The rows sent.
    pub rows: u64,
    /// The rows read from the source, fewer than its total when a `take`
    /// stopped early.
    pub scanned: u64,
    /// The source's row count, which the result's rows are a part of.
    ///
    /// A source that knows no count without a scan has the count of the records
    /// read once the scan has reached its end, and none when a `take` ended it
    /// before. A table that a SQL engine holds has none, since its statement can
    /// leave records out.
    ///
    /// A run with an `at`, a `flatten`, a `distinct`, a `group`, an `aggregate`,
    /// or a `join` has none, since those steps make rows of their own that the
    /// count does not hold.
    pub total: Option<u64>,
    /// The rows that each step of the query left, in step order, and `None` for
    /// a step that the source's SQL statement ran, which counts no step apart.
    ///
    /// A step before a `take` counts only the rows that the `take` pulled
    /// through it, since the run reads no further. The steps of a nested query,
    /// such as a source or the right side of a `join`, have no entry, and
    /// neither have the steps inside a `group`.
    pub step_counts: Vec<Option<u64>>,
    /// The count of the distinct records that hold the rows the run sent, for a
    /// query with an `at` or a `flatten`, and `None` for any other.
    ///
    /// They are the default records of the rows' documents, which a query reads
    /// before any `at`, so two items of one order count one. A row with no
    /// origin adds none.
    pub parents: Option<u64>,
    /// Why steps skipped rows or computed nulls, in step order.
    pub notes: Vec<Note>,
    /// The write of a query that ends in `into` a table, which the run only
    /// previews and the caller applies once the run has ended whole.
    ///
    /// It is `None` for a query with no `into` a table.
    pub into: Option<PendingInto>,
    /// The file of a query that ends in `into` a file, which the run only previews
    /// and the caller writes once the run has ended whole.
    ///
    /// It is `None` for a query with no `into` a file.
    pub output: Option<Box<FileOutput>>,
    /// The edits of a query that ends in `set`, which the run only previews
    /// and the caller applies once the run has ended whole.
    ///
    /// It is `None` for a query with no `set`.
    pub write: Option<WriteSet>,
}

impl Summary {
    /// The summary with each record that its notes hold from a chunk of `text`
    /// replaced by the same node of `doc`, a whole document of that text.
    ///
    /// A note of the records that a filter skipped holds each of them, and with
    /// them the chunks of a run over a [`StreamRelation`]. The moved summary holds
    /// no chunk.
    ///
    /// See also:
    /// - [`source::moved_to`] for the rows, which takes the same text and document.
    ///
    /// [`StreamRelation`]: crate::source::stream::StreamRelation
    /// [`source::moved_to`]: crate::source::moved_to
    pub fn moved_to(mut self, text: &Arc<str>, doc: &Arc<Doc>) -> Summary {
        for origin in self.notes.iter_mut().flat_map(|note| &mut note.origins) {
            *origin = origin.moved_to(text, doc);
        }
        self
    }
}

/// A reason a step skipped a row or gave a null, with the count of rows it
/// happened to.
///
/// A filter's note counts the records it skipped because its condition was
/// undetermined. It reads `skipped: ` and the reason, such as `skipped: qty is
/// a string`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    /// The span of the step that recorded the note, which marks its chip.
    pub step: Span,
    pub kind: NoteKind,
    pub text: String,
    pub count: u64,
    /// The records the note counts, in the order the run met them, for a note
    /// of records that a filter dropped. Any other note has none.
    ///
    /// Each is the [`Row::origin`] of a dropped row, so a record stands here
    /// once for each row that `flatten` made of it. A row with no origin counts
    /// in the note and adds nothing here.
    pub origins: Vec<NodeRef>,
    /// The repair of the query that answers the note, when an obvious one
    /// exists.
    pub fix: Option<Fix>,
}

/// What a [`Note`] counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NoteKind {
    /// Rows that a filter skipped because a clause of it was undetermined.
    Skipped,
    /// Rows that a `path == null` clause of a filter was false for because the
    /// path is missing, which is not the same as null.
    MissingNull,
    /// Rows for which a step computed a null, or whose value a fold passed over.
    Other,
}

/// The file values that made one filter true for a row.
///
/// Those are the two sides of a comparison, the value that `~=` or `in` tests,
/// each element of a list that `has` or `in` finds equal, and the `true` of a
/// field that is a condition of its own. A `&&` has those of both sides, and a
/// `||` those of each side that is true. An `any` and an `all` have those of the
/// lambda for each element it holds for. A `!` has none, and neither has a value
/// that the query computes, since no file holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
    /// The index of the filter among the steps of the plan that holds it, which
    /// is the step of its chips for a filter of the query itself.
    ///
    /// A query nested as the source counts its own steps, so a filter of it can
    /// have the index of a filter of the query around it.
    pub step: usize,
    /// Each value once, in the order the filter tests them, and never none.
    pub hits: Vec<Hit>,
}

/// One file value that made a filter true.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub node: NodeRef,
    /// The levels below the start of the `**` that reached the value, as
    /// `@depth` counts them, or `None` for a value that no `**` reached.
    ///
    /// A field that a lambda reads of an element has none, though a `**` reached
    /// the element, and neither has an element of a list that the query makes,
    /// such as one that `keep` gives.
    pub depth: Option<u32>,
    /// The path of the query that reached the value, as its bytes of the query
    /// text, or `None` for a value that an expression other than a path gave, such
    /// as the side that `??` picks.
    ///
    /// An element that a `**` reached has the path of its list, also where a lambda
    /// reads it by its parameter, since that is the path its depth belongs to.
    pub path: Option<Span>,
}

/// A write to a database table that a query's last step, an `into`, asks
/// for.
///
/// A run reads and writes nothing for it. The rows the run sends are the
/// rows the write would put in the table. The caller applies the write as
/// the one `CREATE TABLE .. AS` of `select` when that is `Some` and its
/// database is the target's, and else writes the rows itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingInto {
    pub table: TableName,
    pub mode: IntoMode,
    /// The span of the `into` step, which marks an error the write meets.
    pub step: Span,
    /// The statement that makes the whole result in the database of the
    /// plan's source, when that source is a table a SQL engine holds and the
    /// statement ran every step.
    pub select: Option<IntoSelect>,
}

/// A statement that makes a query's whole result inside a SQL engine, so a
/// write to a table of the same database moves no row out of the engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntoSelect {
    /// The identity of the database that holds the table the statement
    /// reads, which a target table must share for the statement to make it.
    pub database: Arc<str>,
    /// One `SELECT` whose output columns are the result's top-level fields,
    /// by name.
    pub sql: String,
}

/// The statement a run handed a SQL engine for the plan's own source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pushed {
    pub sql: String,
    /// The count of the plan's leading steps that the statement ran.
    pub steps: usize,
    /// Whether the statement ran every step of the plan.
    pub whole: bool,
    /// The engine's type text of each value of a result row, by the field
    /// path the value stands at.
    pub types: Vec<(Vec<Arc<str>>, String)>,
}

/// A running plan, as the [`Event`]s it sends in order.
///
/// It reads its source only as the caller pulls, and dropping it cancels the
/// run.
pub struct Run<'a> {
    plan: &'a Plan,
    /// The events that go out before the stream is asked for the next one.
    queued: VecDeque<Event>,
    stream: Stream<'a>,
    scan: Scan,
    notes: Ledger,
    fault: Fault,
    pushed: PushedSlot,
    counts: Counts,
    /// The first batch, which waits while [`Event::Pushed`] goes out ahead of
    /// it.
    held: Option<Vec<Row>>,
    sent: u64,
    /// The default records that hold the rows sent, for a plan with an `at` or
    /// a `flatten`, each by its [`NodeRef::place`].
    ///
    /// The place keeps the records of two texts apart, which an `at` into a
    /// joined record can reach.
    parents: Option<HashSet<(usize, NodeId, u32)>>,
    /// The write the plan's last step asks for, which [`Event::Done`]
    /// carries.
    into: Option<PendingInto>,
    /// The file that the plan's last step, an `into`, writes, which takes the rows
    /// of each batch before the batch goes out.
    export: Option<Writer>,
    /// The edits of the plan's last step, a `set`, once it has read every
    /// row, which [`Event::Done`] carries.
    write: Option<WriteSet>,
    /// The time of each stage, for a run with a clock, until it ends.
    times: Option<Times>,
}

impl Run<'_> {
    /// How far the run has come, which a caller can read after any event.
    ///
    /// A run with rows to send when its source has read [`TICK_RECORDS`] more
    /// records sends them and no [`Event::Progress`], so a query that matches often
    /// may send no such event at all.
    ///
    /// [`TICK_RECORDS`]: crate::source::TICK_RECORDS
    pub fn progress(&self) -> Progress {
        Progress {
            records: self.scan.scanned.get(),
            bytes: self.scan.bytes.get(),
            matched: self.matched(),
        }
    }

    /// The count that [`Progress::matched`] holds.
    fn matched(&self) -> u64 {
        let holding = self.plan.steps.iter().position(|step| {
            matches!(
                step.op,
                Op::Sort(_)
                    | Op::Distinct(_)
                    | Op::Group { .. }
                    | Op::Aggregate(_)
                    | Op::Set { .. }
            )
        });

        match holding {
            Some(0) => self.scan.given.get(),
            Some(at) => self.counts.borrow()[at - 1].unwrap_or(self.sent),
            None => self.sent,
        }
    }

    /// The event that sends `batch`, or the [`Event::Done`] that ends the run
    /// when `batch` is empty.
    fn deliver(&mut self, batch: Vec<Row>) -> Event {
        if batch.is_empty() {
            self.stream = Stream::Ended;
            return Event::Done(self.summary());
        }

        self.sent += batch.len() as u64;
        if let Some(parents) = &mut self.parents {
            let records = batch.iter().filter_map(|row| {
                iter::successors(row.origin.clone(), NodeRef::parent).find(NodeRef::is_record)
            });
            parents.extend(records.map(|record| record.place()));
        }
        Event::Rows(batch)
    }

    /// What the run counted, taking its notes, its file and its edits out, the
    /// notes in step order.
    fn summary(&mut self) -> Summary {
        let scanned = self.scan.scanned.get();
        let read_whole = self.scan.exhausted.get().then_some(scanned);
        let notes = mem::take(&mut *self.notes.borrow_mut())
            .into_iter()
            .flat_map(|tally| tally.notes)
            .collect();
        Summary {
            rows: self.sent,
            scanned,
            total: self
                .plan
                .relation()
                .count()
                .or(read_whole)
                .filter(|_| !remakes(self.plan)),
            step_counts: self.counts.borrow().clone(),
            parents: self.parents.as_ref().map(|seen| seen.len() as u64),
            notes,
            into: self.into.clone(),
            output: self.export.take().map(|writer| Box::new(writer.finish())),
            write: self.write.take(),
        }
    }

    /// The next event, apart from the warning of a slow step, which
    /// [`Iterator::next`] puts ahead of [`Event::Done`].
    fn pull(&mut self) -> Option<Event> {
        if let Some(event) = self.queued.pop_front() {
            return Some(event);
        }
        if let Some(batch) = self.held.take() {
            return Some(self.deliver(batch));
        }

        match mem::replace(&mut self.stream, Stream::Ended) {
            Stream::Refused(refusal) => Some(Event::Error(refusal)),
            Stream::Flowing(mut rows) => {
                let mut batch = Vec::new();
                let ticked = until_tick(&mut rows, &mut batch, BATCH);
                // A fault ends the run in place of the batch it came in, so a
                // step that buffered the short input of a failed read sends
                // nothing.
                if let Some(fault) = self.fault.take() {
                    return Some(Event::Error(fault));
                }
                if let Some(writer) = &mut self.export
                    && let Err(refusal) = writer.push(&batch)
                {
                    return Some(Event::Error(refusal));
                }

                self.stream = Stream::Flowing(rows);
                if ticked && batch.is_empty() {
                    return Some(Event::Progress(self.progress()));
                }
                match self.pushed.take() {
                    Some(pushed) => {
                        self.held = Some(batch);
                        Some(Event::Pushed(pushed))
                    },
                    None => Some(self.deliver(batch)),
                }
            },
            Stream::Writing {
                mut rows,
                mut gathered,
                fields,
                many,
                many_at,
                expect,
                step,
            } => {
                let ticked = until_tick(&mut rows, &mut gathered, usize::MAX);
                if let Some(fault) = self.fault.take() {
                    return Some(Event::Error(fault));
                }
                if ticked {
                    self.stream = Stream::Writing {
                        rows,
                        gathered,
                        fields,
                        many,
                        many_at,
                        expect,
                        step,
                    };
                    return Some(Event::Progress(self.progress()));
                }

                let matched = gathered.len() as u64;
                if let Some(count) = expect
                    && matched != count
                {
                    return Some(Event::Error(Diagnostic::new(
                        Code::Expect,
                        step,
                        format!(
                            "{} matched, not the {} that expect:{count} requires",
                            shape::thousands(matched),
                            shape::thousands(count)
                        ),
                    )));
                }
                if matched > 1 && !many && expect.is_none() {
                    let edit = edit::set_option(step, "set", many_at, "many:true");
                    return Some(Event::Error(
                        Diagnostic::new(
                            Code::Multi,
                            step,
                            format!(
                                "{} records match \u{b7} narrow the filter or add many:true",
                                shape::thousands(matched)
                            ),
                        )
                        .with_fix("add many:true", Some(edit)),
                    ));
                }

                let source = self.plan.relation().name();
                let mut tally = Tally::new(step);
                let note = |text| tally.add(NoteKind::Other, text, None, || None);
                match mutate::write_set(source, &gathered, fields, step, note) {
                    Ok(write) => self.write = Some(write),
                    Err(refusal) => return Some(Event::Error(refusal)),
                }

                self.notes.borrow_mut().push(tally);
                if let Some(count) = self.counts.borrow_mut().last_mut() {
                    *count = Some(matched);
                }
                self.stream = Stream::Flowing(flow(gathered));
                self.pull()
            },
            Stream::Ended => None,
        }
    }
}

impl Iterator for Run<'_> {
    type Item = Event;

    fn next(&mut self) -> Option<Event> {
        let Some(times) = self.times.take() else {
            return self.pull();
        };

        let event = times.run(|| self.pull());
        if !matches!(event, Some(Event::Done(_))) {
            self.times = Some(times);
            return event;
        }

        match times.warning() {
            Some(warning) => {
                self.queued.extend(event);
                Some(Event::Warning(warning))
            },
            None => event,
        }
    }
}

/// How far a run has come.
enum Stream<'a> {
    /// The plan cannot run, for the reason the run's one event gives.
    Refused(Diagnostic),
    /// Rows may remain.
    Flowing(Rows<'a>),
    /// The rows that reach the plan's last step, a `set` of `fields`, which
    /// the step reads whole before any of them flows.
    Writing {
        rows: Rows<'a>,
        /// The rows read so far.
        gathered: Vec<Row>,
        fields: &'a [SetField],
        many: bool,
        /// The span of the option that sets `many`, which a refusal's fix rewrites.
        many_at: Option<Span>,
        expect: Option<u64>,
        step: Span,
    },
    Ended,
}

/// What a stage yields.
enum Flow {
    Row(Row),
    /// The source has read [`TICK_RECORDS`] more records.
    ///
    /// Every stage passes a tick on at once, also one that holds its rows back, so
    /// the run can report while it reads.
    ///
    /// [`TICK_RECORDS`]: crate::source::TICK_RECORDS
    Tick,
}

/// What the stage of a source counts, which the run's events report.
#[derive(Clone, Default)]
struct Scan {
    scanned: Rc<Cell<u64>>,
    /// The rows that the source of the run's own plan has given.
    ///
    /// A relation gives the records read from it, so it shares the count of
    /// `scanned`. A nested query counts apart, since its steps can drop a record or
    /// make several rows of one.
    given: Rc<Cell<u64>>,
    /// The bytes of the source's text read up to its last tick.
    bytes: Rc<Cell<u64>>,
    /// Whether the source gave its last record, which stays unset when a `take`
    /// ends the scan before.
    exhausted: Rc<Cell<bool>>,
}

impl Scan {
    /// The counts of a run whose own plan reads `source`.
    fn of(source: &PlanSource) -> Scan {
        let scan = Scan::default();
        match source {
            PlanSource::Relation(_) => Scan {
                given: Rc::clone(&scan.scanned),
                ..scan
            },
            PlanSource::Plan(_) => scan,
        }
    }
}

/// What the pipeline of a run's own plan reports, and the pipeline of a plan
/// nested in it does not.
struct Outer {
    pushed: PushedSlot,
    counts: Counts,
    /// The time of each stage, for a run with a clock.
    times: Option<Times>,
}

/// The notes counted under one step.
struct Tally {
    step: Span,
    /// The notes in the order each was first added.
    notes: Vec<Note>,
    /// The place in `notes` of the note of a kind and a text.
    ///
    /// The kind is part of the key because the steps of a `group` count under
    /// one step, where a filter and a fold can note the same text.
    index: HashMap<(NoteKind, String), usize>,
}

impl Tally {
    fn new(step: Span) -> Tally {
        Tally {
            step,
            notes: Vec::new(),
            index: HashMap::new(),
        }
    }

    /// Counts one more row under the note of `kind` that reads `text`, which
    /// holds the row's `origin` when there is one.
    ///
    /// The note keeps the fix of the first row it counts, so `fix` is asked for
    /// that row alone.
    fn add(
        &mut self,
        kind: NoteKind,
        text: String,
        origin: Option<&NodeRef>,
        fix: impl FnOnce() -> Option<Fix>,
    ) {
        let at = match self.index.entry((kind, text)) {
            Entry::Occupied(slot) => *slot.get(),
            Entry::Vacant(slot) => {
                self.notes.push(Note {
                    step: self.step,
                    kind,
                    text: slot.key().1.clone(),
                    count: 0,
                    origins: Vec::new(),
                    fix: fix(),
                });
                *slot.insert(self.notes.len() - 1)
            },
        };

        let note = &mut self.notes[at];
        note.count += 1;
        note.origins.extend(origin.cloned());
    }
}

/// The notes of one step, which its stage adds to once per row.
struct StepNotes {
    all: Ledger,
    /// The step's slot of `all`, which holds the steps of a nested source and of
    /// the plan around it in one list.
    step: usize,
    /// The step's index among the steps of its own plan.
    at: usize,
    row: Notes,
    /// The run's fault, where the step stores a decimal that met a float and the
    /// failure of a query after `in`, and a statement that a join's right side
    /// reads through stores its failure.
    fault: Fault,
    /// Whether a filter adds the values that made it true to each row it keeps.
    matches: bool,
}

impl StepNotes {
    /// The value of `expr` over `row`, holding the notes it records until the
    /// row ends.
    fn eval(&mut self, expr: &Expr, row: &Row) -> Option<Value> {
        eval::eval(expr, row, &mut self.row)
    }

    /// The truth of `expr` as a condition over `row`, holding the notes it
    /// records until the row ends.
    fn truth(&mut self, expr: &Expr, row: &Row) -> Truth {
        eval::truth(expr, row, &mut self.row)
    }

    /// The truth of `expr` as [`Self::truth`] gives it, with the file values
    /// that made it true.
    fn truth_with_hits(&mut self, expr: &Expr, row: &Row) -> (Truth, Vec<Hit>) {
        eval::truth_with_hits(expr, row, &mut self.row)
    }

    /// Each field with its value over `row`, a missing one left out, which
    /// ends the row.
    fn fields(&mut self, fields: &[Field], row: &Row) -> Vec<(Arc<str>, Value)> {
        let values = fields
            .iter()
            .filter_map(|field| Some((Arc::clone(&field.name), self.eval(&field.expr, row)?)))
            .collect();
        self.count_row();
        values
    }

    /// Ends a row, counting each note it recorded once under the step.
    fn count_row(&mut self) {
        self.refuse_faults();
        for (text, _) in self.row.drain() {
            self.tally(NoteKind::Other, text, None, || None);
        }
    }

    /// Counts one row under a note of the step, as [`Tally::add`] does.
    fn tally(
        &self,
        kind: NoteKind,
        text: String,
        origin: Option<&NodeRef>,
        fix: impl FnOnce() -> Option<Fix>,
    ) {
        self.all.borrow_mut()[self.step].add(kind, text, origin, fix);
    }

    /// Ends a row, dropping the notes it recorded.
    fn forget_row(&mut self) {
        self.refuse_faults();
        self.row.drain();
    }

    /// Ends the run when a query after `in` failed in the row, or at the step
    /// when a decimal met a float there, unless an earlier failure ends it.
    fn refuse_faults(&mut self) {
        if let Some(failure) = self.row.take_failure() {
            self.fault.borrow_mut().get_or_insert(failure);
        }
        if self.row.take_mixed() {
            self.refuse(eval::number_mix);
        }
    }

    /// Ends the run with what `failure` gives for the step's span, unless an
    /// earlier failure ends it.
    fn refuse(&self, failure: impl FnOnce(Span) -> Diagnostic) {
        let step = self.all.borrow()[self.step].step;
        self.fault.borrow_mut().get_or_insert_with(|| failure(step));
    }

    /// Notes for another stage of the same step, such as a step a `group`
    /// runs over one of its groups.
    fn again(&self) -> StepNotes {
        StepNotes {
            all: Rc::clone(&self.all),
            step: self.step,
            at: self.at,
            row: Notes::default(),
            fault: Rc::clone(&self.fault),
            matches: self.matches,
        }
    }
}

/// The right side of a join, which every group shares when the join stands
/// inside a `group`.
struct RightSide<'a> {
    /// The rows that no join stage has read yet, until they are read whole.
    unread: Option<Rows<'a>>,
    rows: Vec<Row>,
    /// The rows by their key values, for a join on keys.
    keyed: HashMap<Vec<Value>, Vec<usize>>,
}

impl<'a> RightSide<'a> {
    fn new(unread: Rows<'a>) -> RightSide<'a> {
        RightSide {
            unread: Some(unread),
            rows: Vec::new(),
            keyed: HashMap::new(),
        }
    }

    /// Reads the unread rows and indexes them by the keys of `on`, until their
    /// source ticks or they are read whole, answering whether it ticked.
    fn read(&mut self, on: &JoinCond, notes: &mut StepNotes) -> bool {
        let Some(unread) = &mut self.unread else {
            return false;
        };
        let first = self.rows.len();
        let ticked = until_tick(unread, &mut self.rows, usize::MAX);
        if !ticked {
            self.unread = None;
        }

        if let JoinCond::Keys(keys) = on {
            for (at, row) in self.rows.iter().enumerate().skip(first) {
                if let Some(key) = key_of(keys.iter().map(|(_, right)| right), row, notes) {
                    self.keyed.entry(key).or_default().push(at);
                }
            }
        }
        ticked
    }
}

/// What a join stage holds between pulls, the right side it reads and which of
/// its rows the left rows have matched.
///
/// A join inside a `group` has a stage for each group, so a right row that one
/// group matched is still left over for the others.
struct JoinState<'a> {
    right: Rc<RefCell<RightSide<'a>>>,
    matched: Vec<bool>,
    /// The left rows that matched nothing, for a join that keeps them.
    unmatched: Vec<Row>,
    names: (&'a Arc<str>, &'a Arc<str>),
    side: JoinSide,
    /// Whether a left row matches at most one right row, which keeps its
    /// origin.
    one: bool,
    on: &'a JoinCond,
    notes: StepNotes,
}

impl JoinState<'_> {
    /// Reads the right side until its source ticks or it is read whole, answering
    /// whether it ticked.
    ///
    /// The stage of another group can have read it whole already.
    fn read_right(&mut self) -> bool {
        let mut right = self.right.borrow_mut();
        let ticked = right.read(self.on, &mut self.notes);
        self.matched.resize(right.rows.len(), false);
        ticked
    }

    /// The pairs `row` makes with the right rows, in the right side's order.
    ///
    /// A one-match join gives the first alone, and a second one ends the run.
    fn probe(&mut self, row: Row) -> Vec<Row> {
        let right = self.right.borrow();
        let mut pairs = Vec::new();
        match self.on {
            JoinCond::Keys(keys) => {
                let ats = key_of(keys.iter().map(|(left, _)| left), &row, &mut self.notes)
                    .and_then(|key| right.keyed.get(&key))
                    .cloned()
                    .unwrap_or_default();
                for at in ats {
                    self.matched[at] = true;
                    let right = Some(&right.rows[at]);
                    pairs.push(pair(self.names, Some(&row), right, self.one));
                }
            },
            JoinCond::Expr(cond) => {
                for (at, right) in right.rows.iter().enumerate() {
                    let joined = pair(self.names, Some(&row), Some(right), self.one);
                    let truth = eval::pair_truth(cond, &joined, (&row, right), &mut self.notes.row);
                    self.notes.count_row();
                    if matches!(truth, Truth::True) {
                        self.matched[at] = true;
                        pairs.push(joined);
                    }
                }
            },
        }

        if self.one && pairs.len() > 1 {
            pairs.truncate(1);
            self.refuse_match(&row);
        }
        if pairs.is_empty() && matches!(self.side, JoinSide::Left | JoinSide::Full) {
            self.unmatched.push(row);
        }
        pairs
    }

    /// Ends the run for `row`, a left row of a one-match join that matches a
    /// second right row.
    fn refuse_match(&self, row: &Row) {
        self.notes.refuse(|step| {
            let record = match &row.origin {
                Some(origin) => format!("the record at `{}`", origin.path()),
                None => "a record".to_string(),
            };
            let message = format!(
                "{record} matches more than one record of `{}`, and `one:true` allows one",
                self.names.1
            );
            Diagnostic::new(Code::JoinMany, step, message)
        });
    }

    /// The rows that matched nothing that the join keeps, the left ones and
    /// then the right ones, each in its side's order.
    fn rest(&mut self) -> Vec<Row> {
        let mut rest: Vec<Row> = mem::take(&mut self.unmatched)
            .iter()
            .map(|row| pair(self.names, Some(row), None, self.one))
            .collect();
        if matches!(self.side, JoinSide::Right | JoinSide::Full) {
            let right = self.right.borrow();
            rest.extend(
                right
                    .rows
                    .iter()
                    .zip(&self.matched)
                    .filter(|(_, matched)| !**matched)
                    .map(|(row, _)| pair(self.names, None, Some(row), self.one)),
            );
        }
        rest
    }
}

/// The rows a `group` has read, by their values of its keys.
#[derive(Default)]
struct Groups {
    /// The place in `groups` of the group of each value.
    index: HashMap<GroupKey, usize>,
    /// The groups, in the order each one's first row came.
    groups: Vec<(GroupKey, Vec<Row>)>,
}

impl Groups {
    /// Puts `row` in the group of its values of `keys`.
    fn add(&mut self, row: Row, keys: &[Field], notes: &mut StepNotes) {
        let key: GroupKey = keys
            .iter()
            .map(|field| notes.eval(&field.expr, &row))
            .collect();
        notes.count_row();

        match self.index.entry(key) {
            Entry::Occupied(slot) => self.groups[*slot.get()].1.push(row),
            Entry::Vacant(slot) => {
                self.groups.push((slot.key().clone(), vec![row]));
                slot.insert(self.groups.len() - 1);
            },
        }
    }
}

/// The rows that a step merges into one, by the source records behind them.
#[derive(Default)]
struct Merged {
    /// The values of the step's keys that the rows agree on.
    keys: GroupKey,
    /// How many of the rows stand for one record.
    single: u64,
    /// What stands behind each other row.
    regrouped: Vec<Arc<Behind>>,
}

impl Merged {
    fn new(keys: GroupKey) -> Self {
        Self {
            keys,
            ..Self::default()
        }
    }

    fn add(&mut self, row: &Row) {
        match &row.behind {
            Some(behind) => self.regrouped.push(Arc::clone(behind)),
            None => self.single += 1,
        }
    }

    /// What stands behind the one row.
    fn behind(mut self) -> Arc<Behind> {
        // The rows that one group gave share what stands behind them, which counts once.
        self.regrouped.sort_unstable_by_key(Arc::as_ptr);
        self.regrouped.dedup_by(|a, b| Arc::ptr_eq(a, b));
        let regrouped: u64 = self.regrouped.iter().map(|behind| behind.count).sum();

        Arc::new(Behind {
            count: self.single + regrouped,
            keys: self.keys,
        })
    }
}

/// Runs `plan` as a stream of events the caller pulls.
///
/// The rows come in batches of at most 512, in result order, and then one
/// [`Event::Done`]. A plan with a step the engine cannot run sends one
/// [`Event::Error`] instead, and reads nothing. The source is read from the
/// first pull on, and no faster than the caller pulls.
///
/// Each time a source has read [`TICK_RECORDS`] more records, the rows that wait
/// go out as a smaller batch, or an [`Event::Progress`] does when there are none.
/// So a caller hears from a run that sorts or drops many records, and can stop
/// it there. A source that fails to read ends the stream with an
/// [`Event::Error`] of [`Code::Source`] in place of the batch it failed in.
///
/// A `**` that no `depth:` bounds reads every level of the source, unless it stands
/// below a field, behind a `filter`, or behind a `take` that ends at 100,000 records
/// or fewer. Over a source of more than 100,000 records, or of more than 50 MB of
/// text, the first event is an [`Event::Warning`] of [`Code::DescentScan`] at the
/// first step with a `**` that reads it whole.
///
/// With a [`RunOptions::clock`], a run in which one step took over a second and
/// over half of the run's time sends an [`Event::Warning`] of [`Code::SlowStep`] at
/// that step, last before its [`Event::Done`]. The time between the caller's pulls
/// is not the run's. A nested source and a statement of a SQL engine are no step of
/// the run, however long they take.
///
/// A relation that a SQL engine holds is read through one statement, which
/// runs the leading steps the engine runs with Kit's meaning, and the steps
/// after them run here. When the plan's own source is such a relation, an
/// [`Event::Pushed`] comes before the first rows. The engine answers a statement
/// whole, so no event comes while it works.
///
/// A decimal that meets a float in arithmetic ends the stream the same way,
/// with an error of [`Code::NumberMix`] at the step where they met. So does a
/// left record that a `join one:true` matches twice, with an error of
/// [`Code::JoinMany`] at the join.
///
/// A record that a `group` keeps can hold a field with the name of a key that is
/// not that field, as an order with an `id` does under `group {customer.id}`. The
/// key would hide the field, so the record ends the stream the same way, with an
/// error of [`Code::NameCollision`] at the key.
///
/// A query after `in` runs whole at the first value tested against it, with no
/// event while it reads, and one that fails ends the stream with its own error.
/// The values it gives serve every row, and every other run of `plan` too, so a
/// run that is to read the query's sources afresh takes a plan of its own.
///
/// A query that ends in `into` runs as a preview of its write. It sends the
/// rows the steps before the `into` give and writes nothing. Its
/// [`Summary::into`] holds the write of a table for the caller to apply, and
/// its [`Summary::output`] the text of a file. An `into` anywhere but the
/// query's last step is a step the engine cannot run.
///
/// A row that a CSV file cannot hold ends the run with an [`Event::Error`] of
/// [`Code::Shape`] in place of its batch.
///
/// A query that ends in `set` reads every row before it sends one, and its
/// [`Summary::write`] holds the edits that would write the values into the
/// source's text. More than one row without `many:true` ends the run with
/// an [`Event::Error`] of [`Code::Multi`] in place of the rows. With `expect:N`
/// any count other than N ends it with [`Code::Expect`] instead, and N rows
/// need no `many:true`. A write the engine refuses ends the run with an error
/// of its own. A `set` anywhere but the query's last step is a step the engine
/// cannot run.
///
/// What `options` asks for comes beside the rows and changes none of them.
///
/// [`TICK_RECORDS`]: crate::source::TICK_RECORDS
pub fn run(plan: &Plan, options: RunOptions) -> Run<'_> {
    let scan = Scan::of(&plan.source);
    let notes = Rc::new(RefCell::new(Vec::new()));
    let fault = Rc::new(RefCell::new(None));
    let mut outer = Outer {
        pushed: Rc::new(RefCell::new(None)),
        counts: Rc::new(RefCell::new(vec![None; plan.steps.len()])),
        // A plan of no step has none that could be slow.
        times: options
            .clock
            .filter(|_| !plan.steps.is_empty())
            .map(Times::new),
    };
    let stream = match (outer_refusal(plan), plan.steps.split_last()) {
        (Some(refusal), _) => Stream::Refused(refusal),
        (
            None,
            Some((
                PlanStep {
                    op:
                        Op::Set {
                            fields,
                            many,
                            many_at,
                            expect,
                        },
                    span,
                },
                before,
            )),
        ) => Stream::Writing {
            rows: pipeline(
                &plan.source,
                before,
                &scan,
                &notes,
                &fault,
                Some(&mut outer),
                options.matches,
            ),
            gathered: Vec::new(),
            fields,
            many: *many,
            many_at: *many_at,
            expect: *expect,
            step: *span,
        },
        (None, _) => Stream::Flowing(pipeline(
            &plan.source,
            &plan.steps,
            &scan,
            &notes,
            &fault,
            Some(&mut outer),
            options.matches,
        )),
    };
    if let (Stream::Writing { step, .. }, Some(times)) = (&stream, &mut outer.times) {
        times.set(*step);
    }

    let warning = match stream {
        Stream::Refused(_) => None,
        _ => warn::descent(plan),
    };
    Run {
        plan,
        queued: warning.map(Event::Warning).into_iter().collect(),
        stream,
        scan,
        notes,
        fault,
        pushed: outer.pushed,
        counts: outer.counts,
        held: None,
        sent: 0,
        parents: scoped(plan).then(HashSet::new),
        into: pending(plan),
        export: exporting(plan),
        write: None,
        times: outer.times,
    }
}

/// The values at `field` of the rows that `plan` gives, or the failure that
/// ends its run.
///
/// It reads every row before it answers. A row whose value has no such field
/// adds none.
pub(crate) fn values(plan: &Plan, field: &[Arc<str>]) -> Result<HashSet<Value>, Diagnostic> {
    let mut values = HashSet::new();
    for event in run(plan, RunOptions::default()) {
        match event {
            Event::Rows(rows) => values.extend(rows.into_iter().filter_map(|row| {
                field
                    .iter()
                    .try_fold(row.value, |value, name| value.field(name))
            })),
            Event::Error(error) => return Err(error),
            Event::Pushed(_) | Event::Progress(_) | Event::Warning(_) | Event::Done(_) => {},
        }
    }
    Ok(values)
}

/// The write `plan` asks for when its last step is an `into` a table.
///
/// The statement of the plan's source is compiled here a second time, and
/// not taken from the pipeline, because the pipeline's slot for it empties
/// when [`Event::Pushed`] goes out, and a compile is pure.
fn pending(plan: &Plan) -> Option<PendingInto> {
    let last = plan.steps.last()?;
    let Op::Into {
        sink: Sink::Table(table),
        mode,
        ..
    } = &last.op
    else {
        return None;
    };

    let select = match &plan.source {
        PlanSource::Relation(relation) => relation.sql().and_then(|engine| {
            let compiled = sql::compile(engine.table(), &plan.steps);
            if compiled.steps != plan.steps.len() {
                return None;
            }
            sql::table_select(&compiled).map(|sql| IntoSelect {
                database: Arc::clone(&engine.table().database),
                sql,
            })
        }),
        PlanSource::Plan(_) => None,
    };

    Some(PendingInto {
        table: table.clone(),
        mode: *mode,
        step: last.span,
        select,
    })
}

/// The writer of the file `plan` asks for when its last step is an `into` a file.
fn exporting(plan: &Plan) -> Option<Writer> {
    let last = plan.steps.last()?;
    match &last.op {
        Op::Into {
            sink: Sink::File(path),
            mode,
            mode_at,
        } => Some(Writer::new(Arc::clone(path), *mode, *mode_at, last.span)),
        _ => None,
    }
}

/// The chain of stages that yields the rows of `steps` over `source`, a query
/// nested as the source running first.
///
/// The source is read on the first pull. A relation that a SQL engine holds
/// runs the leading steps the engine can run in its statement, and only the
/// steps after them become stages. Each step takes its slot of `notes` as its
/// stage is built, so a nested source's steps come first.
///
/// With `outer`, the statement stores there what the run handed the engine, and
/// each stage counts the rows it yields and, for a run with a clock, its time. The
/// rows of a nested source count in `scan` then.
///
/// With `matches`, each row carries the values that made the filters among the
/// steps and in the source true.
fn pipeline<'a>(
    source: &'a PlanSource,
    steps: &'a [PlanStep],
    scan: &Scan,
    notes: &Ledger,
    fault: &Fault,
    mut outer: Option<&mut Outer>,
    matches: bool,
) -> Rows<'a> {
    let sql_source = match source {
        PlanSource::Relation(relation) => relation.sql().map(|engine| (relation, engine)),
        PlanSource::Plan(_) => None,
    };
    let (rows, ran) = match sql_source {
        Some((relation, engine)) => {
            let compiled = sql::compile(engine.table(), steps);
            let ran = compiled.steps;
            let report = outer
                .as_deref()
                .map(|outer| (&outer.pushed, ran == steps.len()));
            let rows = sql_rows(relation.as_ref(), engine, compiled, scan, fault, report);
            (rows, ran)
        },
        None => (source_rows(source, scan, notes, fault, matches), 0),
    };
    let rows = match &outer {
        Some(Outer {
            times: Some(times), ..
        }) => times.source(rows),
        _ => rows,
    };

    let rows = match (&outer, source) {
        (Some(_), PlanSource::Plan(_)) => {
            let given = Rc::clone(&scan.given);
            Box::new(rows.inspect(move |item| {
                if let Flow::Row(_) = item {
                    given.set(given.get() + 1);
                }
            }))
        },
        _ => rows,
    };

    let rest = steps.iter().enumerate().skip(ran);
    rest.fold(rows, |rows, (at, plan_step)| {
        let step = {
            let mut all = notes.borrow_mut();
            all.push(Tally::new(plan_step.span));
            all.len() - 1
        };
        let step_notes = StepNotes {
            all: Rc::clone(notes),
            step,
            at,
            row: Notes::default(),
            fault: Rc::clone(fault),
            matches,
        };
        let rows = stage(&plan_step.op, &step_notes)(rows, step_notes);
        let Some(Outer { counts, times, .. }) = &mut outer else {
            return rows;
        };
        let rows = match times {
            Some(times) => times.stage(plan_step, rows),
            None => rows,
        };

        counts.borrow_mut()[at] = Some(0);
        let counts = Rc::clone(counts);
        Box::new(rows.inspect(move |item| {
            if let Flow::Row(_) = item {
                *counts.borrow_mut()[at].get_or_insert(0) += 1;
            }
        }))
    })
}

/// The rows `source` gives, through its own pipeline when it is a query and
/// through a statement of no step when a SQL engine holds it, counting what is
/// read from a relation in `scan`.
///
/// With `matches`, the rows of a query carry the values that made its filters
/// true.
fn source_rows<'a>(
    source: &'a PlanSource,
    scan: &Scan,
    notes: &Ledger,
    fault: &Fault,
    matches: bool,
) -> Rows<'a> {
    match source {
        PlanSource::Relation(relation) => match relation.sql() {
            Some(engine) => {
                let compiled = sql::compile(engine.table(), &[]);
                sql_rows(relation.as_ref(), engine, compiled, scan, fault, None)
            },
            None => stream_rows(relation, scan, fault),
        },
        PlanSource::Plan(inner) => pipeline(
            &inner.source,
            &inner.steps,
            scan,
            notes,
            fault,
            None,
            matches,
        ),
    }
}

/// The rows and the ticks of `relation`'s stream, which opens on the first pull,
/// with what it has read counted in `scan`.
///
/// A stream that fails stores its diagnostic in `fault` and gives no more rows.
fn stream_rows<'a>(relation: &'a Arc<dyn Relation>, scan: &Scan, fault: &Fault) -> Rows<'a> {
    let scan = scan.clone();
    let fault = Rc::clone(fault);
    let mut stream = None;
    Box::new(iter::from_fn(move || {
        let stream = stream.get_or_insert_with(|| Arc::clone(relation).stream().fuse());
        match stream.next() {
            Some(Scanned::Row(row)) => {
                scan.scanned.set(scan.scanned.get() + 1);
                Some(Flow::Row(row))
            },
            Some(Scanned::Tick(bytes)) => {
                scan.bytes.set(bytes);
                Some(Flow::Tick)
            },
            Some(Scanned::Failed(reason)) => {
                fault
                    .borrow_mut()
                    .get_or_insert(read_failure(relation.as_ref(), &reason));
                None
            },
            None => {
                scan.exhausted.set(true);
                None
            },
        }
    }))
}

/// The rows of `relation` that `compiled`, a statement over the table
/// `engine` holds, gives, each counted in `scan` as it is read.
///
/// The statement runs on the first pull. One that fails stores its
/// diagnostic in `fault` and gives no row. One that runs stores what the run
/// handed the engine in the slot of `report`, when there is one, whose flag
/// says whether the statement ran every step of the plan.
fn sql_rows<'a>(
    relation: &'a dyn Relation,
    engine: &'a dyn SqlRelation,
    compiled: Compiled,
    scan: &Scan,
    fault: &Fault,
    report: Option<(&PushedSlot, bool)>,
) -> Rows<'a> {
    let scanned = Rc::clone(&scan.scanned);
    let fault = Rc::clone(fault);
    let report = report.map(|(slot, whole)| (Rc::clone(slot), whole));
    Box::new(
        iter::once_with(move || {
            let rows = match engine.select(&compiled.sql) {
                Ok(result) => {
                    if let Some((slot, whole)) = report {
                        *slot.borrow_mut() = Some(pushed(&compiled, &result, whole));
                    }
                    result.rows
                },
                Err(error) => {
                    let reason = match &error {
                        SqlError::Failed(reason) => reason,
                        SqlError::Interrupted => "interrupted",
                    };
                    // The first failure of a run is the one it reports.
                    fault
                        .borrow_mut()
                        .get_or_insert(read_failure(relation, reason));
                    Vec::new()
                },
            };

            let shape = compiled.shape;
            rows.into_iter().map(move |cells| {
                scanned.set(scanned.get() + 1);
                // The shape of a row is a record, which reads whatever
                // fields it leaves out.
                let value = shape.read(&cells).unwrap_or(Value::Null);
                Flow::Row(Row {
                    value,
                    origin: None,
                    depth: None,
                    parent: None,
                    elements: Vec::new(),
                    matches: Vec::new(),
                    behind: None,
                })
            })
        })
        .flatten(),
    )
}

/// What the run handed the engine when `compiled` gave `result`.
fn pushed(compiled: &Compiled, result: &SqlResult, whole: bool) -> Pushed {
    let types = compiled
        .shape
        .leaves()
        .into_iter()
        .filter_map(|(path, column)| Some((path, result.types.get(column)?.clone())))
        .collect();
    Pushed {
        sql: compiled.sql.clone(),
        steps: compiled.steps,
        whole,
        types,
    }
}

/// The diagnostic of a read of `relation` that failed for `reason`.
///
/// Its span is empty, as that of a table's own document that does not read, so
/// the grid shows it and no query text is marked.
fn read_failure(relation: &dyn Relation, reason: &str) -> Diagnostic {
    let message = format!("{}: {reason}", relation.name());
    Diagnostic::new(Code::Source, Span::new(0, 0), message)
}

/// The refusal of `plan` as a run's own plan, whose last step alone may be
/// an `into` or a `set`.
///
/// An `into` that ends the plan is the write the caller applies once the run
/// ends, so the run previews the rows of the steps before it. A `set` that ends
/// the plan runs over the rows of the steps before it.
fn outer_refusal(plan: &Plan) -> Option<Diagnostic> {
    match plan.steps.split_last() {
        Some((last, before)) if matches!(last.op, Op::Into { .. } | Op::Set { .. }) => {
            source_refusal(&plan.source).or_else(|| step_refusal(before))
        },
        _ => refusal(plan),
    }
}

/// The refusal of the first step of `plan` the engine cannot run, a query
/// nested as its source and a group's own steps included.
///
/// It refuses an `into` wherever it stands, the form a nested query takes.
fn refusal(plan: &Plan) -> Option<Diagnostic> {
    source_refusal(&plan.source).or_else(|| step_refusal(&plan.steps))
}

fn source_refusal(source: &PlanSource) -> Option<Diagnostic> {
    match source {
        PlanSource::Plan(inner) => refusal(inner),
        PlanSource::Relation(_) => None,
    }
}

/// The refusal of the first step of `steps` the engine cannot run, a group's
/// own steps and a join's source included.
fn step_refusal(steps: &[PlanStep]) -> Option<Diagnostic> {
    steps.iter().find_map(|step| match &step.op {
        // FIXME: The engine runs no `unset`, `rename`, `delete`, `insert`, or
        // `upsert` step, and no `set` chained before another mutation.
        Op::Unsupported(keyword) => Some(Diagnostic::new(
            Code::Unsupported,
            step.span,
            format!("the engine does not run `{keyword}` steps"),
        )),
        Op::Set { .. } => Some(Diagnostic::new(
            Code::Unsupported,
            step.span,
            "the engine runs `set` only as a query's last step",
        )),
        Op::Into { .. } => Some(Diagnostic::new(
            Code::Unsupported,
            step.span,
            "the engine runs `into` only as a query's last step",
        )),
        Op::Group { steps, .. } => step_refusal(steps),
        Op::Join { right, .. } => source_refusal(right),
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
                Op::At { .. }
                    | Op::Flatten(_)
                    | Op::Distinct(_)
                    | Op::Group { .. }
                    | Op::Aggregate(_)
                    | Op::Join { .. }
            )
        })
}

/// Whether a step of `plan`, or of a query nested as its source, takes its rows
/// from inside the source's records, so that several can stand in one record.
fn scoped(plan: &Plan) -> bool {
    let nested = matches!(&plan.source, PlanSource::Plan(inner) if scoped(inner));
    nested
        || plan
            .steps
            .iter()
            .any(|step| matches!(step.op, Op::At { .. } | Op::Flatten(_)))
}

/// The stage that runs `op`, which counts under the notes it is called with.
///
/// A join's right side is made here and shared by the calls, so a query there
/// runs once for all the groups of a `group`. Its steps take their slots in the
/// ledger of `notes` ahead of the steps that follow the `group`.
fn stage<'a>(op: &'a Op, notes: &StepNotes) -> Stage<'a> {
    match op {
        Op::At { path, bounds } => {
            Box::new(move |rows, _| each(rows, move |row| at(&row, path, *bounds)))
        },
        Op::Filter(clauses) => Box::new(move |rows, mut notes| {
            Box::new(rows.filter_map(move |item| match item {
                Flow::Row(row) => filter::kept(row, clauses, &mut notes).map(Flow::Row),
                Flow::Tick => Some(Flow::Tick),
            }))
        }),
        Op::Sort(keys) => Box::new(move |rows, notes| sorted(rows, keys, notes)),
        Op::Take { skip, count } => Box::new(move |rows, _| taken(rows, *skip, *count)),
        Op::Select(fields) => Box::new(move |rows, mut notes| {
            mapped(rows, move |row| Row {
                value: record(notes.fields(fields, &row)),
                ..row
            })
        }),
        Op::Exclude(paths) => Box::new(move |rows, _| {
            mapped(rows, move |row| {
                let value = paths
                    .iter()
                    .fold(row.value.clone(), |value, path| without(&value, path));
                Row { value, ..row }
            })
        }),
        Op::Derive(fields) => Box::new(move |rows, mut notes| {
            mapped(rows, move |row| {
                let derived = notes.fields(fields, &row);
                derive(row, derived)
            })
        }),
        Op::Flatten(path) => Box::new(move |rows, _| each(rows, move |row| flatten(row, path))),
        Op::Distinct(keys) => Box::new(move |rows, notes| distinct::distinct(rows, keys, notes)),
        Op::Group {
            keys,
            steps,
            collisions,
        } => {
            let steps: Rc<[Stage<'a>]> = steps.iter().map(|step| stage(&step.op, notes)).collect();
            Box::new(move |rows, notes| grouped(rows, keys, Rc::clone(&steps), collisions, notes))
        },
        Op::Aggregate(fields) => Box::new(move |rows, notes| aggregated(rows, fields, notes)),
        Op::Join {
            right,
            left,
            right_name,
            side,
            one,
            on,
        } => {
            // A joined row has no matches, so the filters of its right side
            // need not collect any.
            let unread = source_rows(right, &Scan::default(), &notes.all, &notes.fault, false);
            let right = Rc::new(RefCell::new(RightSide::new(unread)));
            Box::new(move |rows, notes| {
                let right = Rc::clone(&right);
                joined(rows, right, (left, right_name), *side, *one, on, notes)
            })
        },
        // A run's last step alone may be an `into`, and the rows that reach it
        // are the rows its write would put in the table.
        Op::Into { .. } => Box::new(|rows, _| rows),
        // `run` sets a `set` that ends the plan aside before it builds the
        // stages. It refuses a plan with a `set` anywhere else, or with an
        // unsupported step, before it builds any stage.
        Op::Set { .. } | Op::Unsupported(_) => Box::new(|rows, _| rows),
    }
}

/// `rows` as a stage yields them, with no tick among them.
fn flow<'a>(rows: Vec<Row>) -> Rows<'a> {
    Box::new(rows.into_iter().map(Flow::Row))
}

/// Moves the next rows of `rows` into `batch` until it holds `most` or a tick
/// comes, answering whether one came.
fn until_tick(rows: &mut Rows<'_>, batch: &mut Vec<Row>, most: usize) -> bool {
    while batch.len() < most {
        match rows.next() {
            Some(Flow::Row(row)) => batch.push(row),
            Some(Flow::Tick) => return true,
            None => break,
        }
    }
    false
}

/// A stage that gives each row of `rows` as `f` makes it.
fn mapped<'a>(rows: Rows<'a>, mut f: impl FnMut(Row) -> Row + 'a) -> Rows<'a> {
    Box::new(rows.map(move |item| match item {
        Flow::Row(row) => Flow::Row(f(row)),
        Flow::Tick => Flow::Tick,
    }))
}

/// A stage that gives the rows `f` makes of each row of `rows`.
fn each<'a>(mut rows: Rows<'a>, mut f: impl FnMut(Row) -> Vec<Row> + 'a) -> Rows<'a> {
    let mut made = Vec::new().into_iter();
    Box::new(iter::from_fn(move || {
        loop {
            if let Some(row) = made.next() {
                return Some(Flow::Row(row));
            }
            match rows.next()? {
                Flow::Row(row) => made = f(row).into_iter(),
                Flow::Tick => return Some(Flow::Tick),
            }
        }
    }))
}

/// A stage that gives `count` of the rows of `rows` after the first `skip`.
///
/// It pulls nothing more once the last of them is out, which stops the stages
/// before it.
fn taken<'a>(mut rows: Rows<'a>, mut skip: u64, mut count: u64) -> Rows<'a> {
    Box::new(iter::from_fn(move || {
        while count > 0 {
            match rows.next()? {
                Flow::Row(_) if skip > 0 => skip -= 1,
                Flow::Row(row) => {
                    count -= 1;
                    return Some(Flow::Row(row));
                },
                Flow::Tick => return Some(Flow::Tick),
            }
        }
        None
    }))
}

/// A stage that reads all of `rows` before it gives a row, passing each tick on
/// as it reads.
///
/// `fill` takes each row into `state`, and `finish` gives the rows that the stage
/// makes of it.
fn buffered<'a, S: 'a>(
    rows: Rows<'a>,
    state: S,
    mut fill: impl FnMut(&mut S, Row) + 'a,
    finish: impl FnOnce(S) -> Rows<'a> + 'a,
) -> Rows<'a> {
    let mut input = Some((rows, state, finish));
    let mut output = flow(Vec::new());
    Box::new(iter::from_fn(move || {
        if let Some((rows, state, _)) = &mut input {
            for item in rows {
                match item {
                    Flow::Row(row) => fill(state, row),
                    Flow::Tick => return Some(Flow::Tick),
                }
            }
        }
        if let Some((_, state, finish)) = input.take() {
            output = finish(state);
        }
        output.next()
    }))
}

/// The rows `at` moves `row` to.
///
/// A path that fans out, as every path with a `**` does, gives each value it
/// reaches, with the level of the match it came through. A path that reaches
/// one value gives that value's children, a list's elements or a record's
/// values, so a scalar, a null, or a path that reaches nothing gives no row.
///
/// A path from `$` starts at the root of the row's document, so every row of
/// one document moves to the same rows, and a row no document holds to none.
///
/// Every row has the record of `row` as its parent, also one that a path from
/// `$` or a `**` reaches.
fn at(row: &Row, path: &PathExpr, bounds: Bounds) -> Vec<Row> {
    let start = match path.root {
        Root::Document => match eval::source_root(row) {
            Some(root) => root,
            None => return Vec::new(),
        },
        _ => row.value.clone(),
    };

    let mut reached = Vec::new();
    let fanned = eval::walk(start, &path.segments, bounds, None, &mut reached);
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
            parent: Some(Parent::from(row)),
            elements: Vec::new(),
            matches: Vec::new(),
            behind: None,
        })
        .collect()
}

/// A stage that reads all of `rows`, then yields them in the order of `keys`.
fn sorted<'a>(rows: Rows<'a>, keys: &'a [SortKey], notes: StepNotes) -> Rows<'a> {
    buffered(
        rows,
        (Vec::new(), notes),
        move |(keyed, notes), row| keyed.push((sort_key(keys, &row, notes), row)),
        move |(keyed, _)| flow(sort_keyed(keyed, keys)),
    )
}

/// The value of each of `keys` over `row`, whose notes count once however many
/// keys give one.
fn sort_key(keys: &[SortKey], row: &Row, notes: &mut StepNotes) -> Vec<Option<Value>> {
    let values = keys.iter().map(|key| notes.eval(&key.expr, row)).collect();
    notes.count_row();
    values
}

/// The rows of `keyed`, each beside its values of `keys`, ordered by them,
/// stably, so rows with equal keys keep their order.
fn sort_keyed(mut keyed: Vec<(Vec<Option<Value>>, Row)>, keys: &[SortKey]) -> Vec<Row> {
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
///
/// A named struct keeps its name.
fn derive(row: Row, derived: Vec<(Arc<str>, Value)>) -> Row {
    let Row {
        value,
        origin,
        depth,
        parent,
        elements,
        matches,
        behind,
    } = row;

    Row {
        value: with_fields(value, |fields| fields.extend(derived)),
        origin,
        depth,
        parent,
        elements,
        matches,
        behind,
    }
}

/// The rows `flatten` makes of `row`, one per element of the list at `path`,
/// each with its element in the list's place.
///
/// An empty list, a null, or a path that reaches nothing gives no row, and
/// any other value passes the row through. Each row has the record of `row` as
/// its parent, also one that passes through.
fn flatten(row: Row, path: &Arc<[Arc<str>]>) -> Vec<Row> {
    let found = path
        .iter()
        .try_fold(row.value.clone(), |value, key| value.field(key));
    let Some(found) = found else {
        return Vec::new();
    };

    match found.kind() {
        Kind::List => found
            .children()
            .into_iter()
            .map(|element| {
                let taken = element.origin().map(|node| Element {
                    path: Arc::clone(path),
                    node: node.clone(),
                });
                Row {
                    value: replace(&row.value, path, element),
                    origin: row.origin.clone(),
                    depth: row.depth,
                    parent: Some(Parent::from(&row)),
                    elements: row.elements.iter().cloned().chain(taken).collect(),
                    matches: row.matches.clone(),
                    behind: None,
                }
            })
            .collect(),
        Kind::Null => Vec::new(),
        _ => vec![Row {
            parent: Some(Parent::from(&row)),
            ..row
        }],
    }
}

/// `value` with the field at `path` replaced by `element`, each record on the
/// way rebuilt from its entries.
///
/// A name a record holds twice is replaced at its last field, the one
/// [`Value::field`] reads.
fn replace(value: &Value, path: &[Arc<str>], element: Value) -> Value {
    let Some((name, rest)) = path.split_first() else {
        return element;
    };
    let mut fields = value.entries();
    if let Some(slot) = fields.iter().rposition(|(key, _)| key == name) {
        fields[slot].1 = replace(&fields[slot].1, rest, element);
    }
    record(fields)
}

/// `value` with the field at `path` dropped, each record on the way rebuilt
/// from its entries.
///
/// A path of one name drops every field of the name. A longer one drops from
/// the last field of its first name, the one [`Value::field`] reads. A value
/// with no such field stays as it is, and a tagged value keeps its tag.
fn without(value: &Value, path: &[Arc<str>]) -> Value {
    let Some((name, rest)) = path.split_first() else {
        return value.clone();
    };
    if value.field(name).is_none() {
        return value.clone();
    }
    if let (Some(tag), Some(payload)) = (value.tag(), value.payload()) {
        return Value::Tagged(Arc::new(Tagged {
            tag: Arc::from(tag),
            payload: Some(without(&payload, path)),
        }));
    }

    let mut fields = value.entries();
    if rest.is_empty() {
        fields.retain(|(field, _)| field != name);
    } else if let Some(slot) = fields.iter().rposition(|(field, _)| field == name) {
        fields[slot].1 = without(&fields[slot].1, rest);
    }
    record(fields)
}

/// A stage that pairs each row of `left` with the rows of `right` that `on`
/// matches.
///
/// It reads `left` as pulled. It reads `right` whole once it has the first row of
/// `left`, unless another stage that shares `right` has done so.
///
/// The rows that matched nothing follow the pairs when `side` keeps them, the
/// left ones first. With `one`, a row of `left` that matches twice ends the
/// run.
fn joined<'a>(
    left: Rows<'a>,
    right: Rc<RefCell<RightSide<'a>>>,
    names: (&'a Arc<str>, &'a Arc<str>),
    side: JoinSide,
    one: bool,
    on: &'a JoinCond,
    notes: StepNotes,
) -> Rows<'a> {
    let state = Rc::new(RefCell::new(JoinState {
        right,
        matched: Vec::new(),
        unmatched: Vec::new(),
        names,
        side,
        one,
        on,
        notes,
    }));

    let mut input = Some(left.peekable());
    let mut output = flow(Vec::new());
    Box::new(iter::from_fn(move || {
        if let Some(left) = &mut input {
            // The left source opens first, so when neither side reads, its
            // failure is the one the run reports.
            let tick = left.next_if(|item| matches!(item, Flow::Tick));
            if tick.is_some() || state.borrow_mut().read_right() {
                return Some(Flow::Tick);
            }
        }
        if let Some(left) = input.take() {
            let pairs = {
                let state = Rc::clone(&state);
                each(Box::new(left), move |row| state.borrow_mut().probe(row))
            };
            let rest = {
                let state = Rc::clone(&state);
                iter::once_with(move || flow(state.borrow_mut().rest())).flatten()
            };
            output = Box::new(pairs.chain(rest));
        }
        output.next()
    }))
}

/// The values of `keys` over `row`, or `None` when one is missing or null,
/// which matches nothing.
fn key_of<'e>(
    keys: impl Iterator<Item = &'e Expr>,
    row: &Row,
    notes: &mut StepNotes,
) -> Option<Vec<Value>> {
    let key = keys
        .map(|expr| {
            notes
                .eval(expr, row)
                .filter(|value| value.kind() != Kind::Null)
        })
        .collect();
    notes.count_row();
    key
}

/// The joined row of a `left` and a `right` row, each under its side's name,
/// and one left out when it is absent.
///
/// The row of a join of `one` match has the origin and the elements of its
/// `left` row, so a mutation can write that record. Any other has none, and no
/// joined row has a parent.
fn pair(names: (&Arc<str>, &Arc<str>), left: Option<&Row>, right: Option<&Row>, one: bool) -> Row {
    let fields = [(names.0, left), (names.1, right)]
        .into_iter()
        .filter_map(|(name, row)| Some((Arc::clone(name), row?.value.clone())))
        .collect();
    let written = left.filter(|_| one);
    Row {
        value: record(fields),
        origin: written.and_then(|row| row.origin.clone()),
        depth: None,
        parent: None,
        elements: written.map_or_else(Vec::new, |row| row.elements.clone()),
        matches: Vec::new(),
        behind: None,
    }
}

/// A stage that reads all of `rows`, then runs `steps` over each group of the
/// rows that agree on `keys`, in the order each group's first row came.
///
/// `collisions` are those of the [`Op::Group`].
fn grouped<'a>(
    rows: Rows<'a>,
    keys: &'a [Field],
    steps: Rc<[Stage<'a>]>,
    collisions: &'a [Option<Diagnostic>],
    notes: StepNotes,
) -> Rows<'a> {
    buffered(
        rows,
        (Groups::default(), notes),
        move |(groups, notes), row| groups.add(row, keys, notes),
        move |(Groups { groups, .. }, notes)| {
            Box::new(groups.into_iter().flat_map(move |(key, members)| {
                let mut merged = Merged::new(key);
                for row in &members {
                    merged.add(row);
                }
                let behind = merged.behind();
                let fault = Rc::clone(&notes.fault);

                let rows = steps
                    .iter()
                    .fold(flow(members), |rows, step| step(rows, notes.again()));
                mapped(rows, move |row| {
                    refuse_collision(keys, collisions, &row, &fault);
                    keyed(keys, &behind, row)
                })
            }))
        },
    )
}

/// Ends the run at the first of `keys` that would hide another field of `row`, which
/// a group's steps gave, unless an earlier failure in `fault` ends it.
///
/// `collisions` has the error of each key, or `None` for one that hides nothing.
fn refuse_collision(keys: &[Field], collisions: &[Option<Diagnostic>], row: &Row, fault: &Fault) {
    let refusal = keys.iter().zip(collisions).find_map(|(key, collision)| {
        let collision = collision.as_ref()?;
        row.value.field(&key.name).is_some().then_some(collision)
    });
    if let Some(refusal) = refusal {
        fault.borrow_mut().get_or_insert_with(|| refusal.clone());
    }
}

/// The row a group's steps gave, led by the fields of the group's key.
///
/// A key that is missing is left out, and a field of the row named as a key
/// gives way to the key. That is the field the key reads, since
/// [`refuse_collision`] ends the run before a key hides any other.
///
/// The row has no origin, since it stands for a group. What is `behind` the
/// group takes the place of what one of its steps put behind the row.
fn keyed(keys: &[Field], behind: &Arc<Behind>, row: Row) -> Row {
    let lead = keys
        .iter()
        .zip(&behind.keys)
        .filter_map(|(field, value)| Some((Arc::clone(&field.name), value.clone()?)));

    Row {
        value: with_fields(row.value, |fields| {
            fields.retain(|(name, _)| !keys.iter().any(|field| field.name == *name));
            fields.splice(..0, lead);
        }),
        origin: None,
        depth: None,
        parent: None,
        elements: Vec::new(),
        matches: Vec::new(),
        behind: Some(Arc::clone(behind)),
    }
}

/// A stage that reads all of `rows`, then yields one row of `fields` over all of
/// them.
///
/// It holds no row, since each one goes into the folds as it is read.
fn aggregated<'a>(rows: Rows<'a>, fields: &'a [Field], notes: StepNotes) -> Rows<'a> {
    buffered(
        rows,
        (folds(fields), Merged::default(), notes),
        |(folds, merged, notes), row| {
            merged.add(&row);
            fold_row(folds, &row, notes);
        },
        move |(folds, merged, mut notes)| {
            let row = aggregate_row(folds, fields, merged.behind(), &mut notes);
            flow(vec![row])
        },
    )
}

/// Each fold of `fields` beside its argument, in the order [`folded`] visits
/// them.
fn folds(fields: &[Field]) -> Vec<(&Expr, Fold)> {
    let mut folds = Vec::new();
    for field in fields {
        folded(&field.expr, &mut |func, arg| {
            folds.push((arg, Fold::new(func)));
            Value::Null
        });
    }
    folds
}

/// Takes `row` into each of `folds`. Its notes count once, however many folds
/// skip it.
fn fold_row(folds: &mut [(&Expr, Fold)], row: &Row, notes: &mut StepNotes) {
    for (arg, fold) in folds {
        let value = notes.eval(arg, row);
        if let Some(reason) = fold.take(arg, value) {
            notes.row.add(format!("skipped: {reason}"));
        }
    }
    notes.count_row();
}

/// The one row of `fields` over what `folds` took of the records `behind` it,
/// with no origin.
///
/// The rest of each field evaluates over the values of its folds.
fn aggregate_row(
    folds: Vec<(&Expr, Fold)>,
    fields: &[Field],
    behind: Arc<Behind>,
    notes: &mut StepNotes,
) -> Row {
    let mut values = folds.into_iter().map(|(_, fold)| fold.finish());
    let no_record = Row {
        value: Value::Null,
        origin: None,
        depth: None,
        parent: None,
        elements: Vec::new(),
        matches: Vec::new(),
        behind: None,
    };
    let fields = fields
        .iter()
        .filter_map(|field| {
            let expr = folded(&field.expr, &mut |_, _| {
                values.next().unwrap_or(Value::Null)
            });
            let value = notes.eval(&expr, &no_record);
            notes.count_row();
            Some((Arc::clone(&field.name), value?))
        })
        .collect();

    Row {
        value: record(fields),
        origin: None,
        depth: None,
        parent: None,
        elements: Vec::new(),
        matches: Vec::new(),
        behind: Some(behind),
    }
}

/// `expr` with each fold in it replaced by the value `fold` gives it, in the
/// order the folds stand in `expr`.
fn folded<'e>(expr: &'e Expr, fold: &mut impl FnMut(Builtin, &'e Expr) -> Value) -> Expr {
    match expr {
        Expr::Aggregate { func, arg } => Expr::Const(fold(*func, arg)),
        // Only a `select` holds a nested record, and a `select` folds nothing.
        Expr::Const(_) | Expr::Path(_) | Expr::Nested(_) => expr.clone(),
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
        Expr::Member { value, members } => Expr::Member {
            value: Box::new(folded(value, fold)),
            members: Arc::clone(members),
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
        Expr::Case(arms) => Expr::Case(
            arms.iter()
                .map(|(when, then)| (folded(when, fold), folded(then, fold)))
                .collect(),
        ),
        Expr::Format(parts) => Expr::Format(parts.iter().map(|part| folded(part, fold)).collect()),
    }
}

/// `value` as the record that `change` makes of its fields.
///
/// A struct or a variant that holds a record keeps its tag, as it does under
/// [`without`]. Any other value that is no record has one field `this`, which
/// holds it.
fn with_fields(value: Value, change: impl FnOnce(&mut Vec<(Arc<str>, Value)>)) -> Value {
    if let (Some(tag), Some(payload)) = (value.tag(), value.payload())
        && shape::held(&payload).kind() == Kind::Record
    {
        return Value::Tagged(Arc::new(Tagged {
            tag: Arc::from(tag),
            payload: Some(with_fields(payload, change)),
        }));
    }

    let mut fields = match value.kind() {
        Kind::Record => value.entries(),
        _ => vec![(Arc::from("this"), value)],
    };
    change(&mut fields);
    record(fields)
}

fn record(fields: Vec<(Arc<str>, Value)>) -> Value {
    Value::Record(Arc::new(Record::new(fields)))
}

#[cfg(test)]
mod tests {
    use super::{
        Event, IntoSelect, Note, NoteKind, PendingInto, Progress, Pushed, RunOptions, Summary,
        record, run,
    };
    use crate::{
        diag::{Code, Diagnostic, Fix},
        doc::{
            Doc, DocBuilder, Format, NodeRef,
            csv::{self, CsvOptions},
            json::{self, Dialect},
            ron,
            token::TokenKind,
        },
        edit::{self, TextEdit},
        export,
        fixtures::{CI, ORDERS, OneDoc, REPS, SALES},
        mutate::{Selected, Write, WriteSet},
        plan::{self, IntoMode, Op, Plan, PlanSource, PlanStep, RowOrder, Sink, TableName},
        sink::{self, Schema},
        source::{
            self, Catalog, DocRelation, Relation, Row, SourceError, SourceName, SourceOption,
            SqlColumn, SqlError, SqlRelation, SqlResult, SqlTable, SqlType,
            stream::{StreamFormat, StreamRelation},
        },
        span::Span,
        syntax::parser,
        value::{Scalar, Value},
    };
    use std::{
        cell::Cell,
        collections::{HashMap, HashSet},
        iter,
        ops::Range,
        sync::{Arc, Mutex},
        thread,
        time::Duration,
    };

    thread_local! {
        /// The time that [`fake_clock`] reads.
        static NOW: Cell<Duration> = const { Cell::new(Duration::ZERO) };
    }

    /// The statement of no step over [`canned`]'s table.
    const READ_T: &str = "SELECT t0.\"id\" AS c0, t0.\"name\" AS c1 FROM \"main\".\"t\" AS t0";

    /// The refunds of two of [`ORDERS`], and one that holds no order's id.
    const REFUNDS: &str = r#"[{"order_id": 10242}, {"order_id": 10243}, {"order_id": null}]"#;

    /// Three records, two of which agree on `a` and two on `b`.
    const PAIRS: &str = "a,b\n1,1\n2,1\n1,2\n";

    /// The rate of each customer tier of [`ORDERS`].
    const TIERS: &str = r#"[{"tier": "gold", "rate": 1}, {"tier": "silver", "rate": 3}]"#;

    /// A `set` that writes the first and the last of [`ORDERS`].
    const PAID_SET: &str = "filter status == \"paid\"\nset many:true {status = \"shipped\"}";

    /// A catalog of documents by the name or the path a source writes, the
    /// first one implied.
    struct Docs(Vec<(&'static str, Arc<Doc>)>);

    impl Catalog for Docs {
        fn implied(&self) -> Option<Arc<dyn Relation>> {
            let (_, doc) = self.0.first()?;
            Some(Arc::new(DocRelation(Arc::clone(doc))))
        }

        fn resolve(
            &self,
            source: SourceName<'_>,
            _: &[SourceOption],
        ) -> Result<Arc<dyn Relation>, SourceError> {
            let name = match source {
                SourceName::Name(parts) => parts.join("."),
                SourceName::File(path) => path.to_string(),
            };
            let (_, doc) = self
                .0
                .iter()
                .find(|(known, _)| *known == name)
                .ok_or(SourceError::Unknown)?;
            Ok(Arc::new(DocRelation(Arc::clone(doc))))
        }
    }

    /// [`SALES`] as `sales` and [`REPS`] as `reps`.
    fn sales_and_reps() -> Docs {
        Docs(vec![("sales", csv_doc(SALES)), ("reps", csv_doc(REPS))])
    }

    /// [`ORDERS`] as `orders` and [`REFUNDS`] as `refunds.json`.
    fn refunds() -> Docs {
        Docs(vec![
            ("orders", json_doc(ORDERS)),
            ("refunds.json", json_doc(REFUNDS)),
        ])
    }

    /// [`ORDERS`] as `orders` and the JSON text `tiers` as `tiers`.
    fn orders_and_tiers(tiers: &str) -> Docs {
        Docs(vec![
            ("orders", json_doc(ORDERS)),
            ("tiers", json_doc(tiers)),
        ])
    }

    /// Orders 10241 through 10245 of [`SALES`] as `a`, and orders 10244
    /// through 10250 as `b`, each of `b`'s reps in capitals.
    fn overlapping_sales() -> Docs {
        let lines: Vec<&str> = SALES.lines().collect();
        let a = format!("{}\n", [&lines[..1], &lines[1..6]].concat().join("\n"));
        let b = format!("{}\n", [&lines[..1], &lines[4..]].concat().join("\n"));
        let b = b
            .lines()
            .map(|line| match line.rsplit_once(',') {
                Some((head, rep)) if !line.starts_with("order_id") => {
                    format!("{head},{}\n", rep.to_uppercase())
                },
                _ => format!("{line}\n"),
            })
            .collect::<String>();
        Docs(vec![("a", csv_doc(&a)), ("b", csv_doc(&b))])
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

    /// A relation of the record `{n = 10241}`, whose scan takes 2 s on
    /// [`fake_clock`].
    struct Slow;

    impl Relation for Slow {
        fn name(&self) -> &str {
            "slow"
        }

        fn count(&self) -> Option<u64> {
            None
        }

        fn scan(self: Arc<Self>) -> Box<dyn Iterator<Item = Row> + Send> {
            Box::new(iter::once_with(|| {
                pass(2);
                Row {
                    value: record(vec![(Arc::from("n"), Value::Int(10241))]),
                    origin: None,
                    depth: None,
                    parent: None,
                    elements: Vec::new(),
                    matches: Vec::new(),
                    behind: None,
                }
            }))
        }
    }

    /// A table of a SQL engine that answers every statement with `result`, 2 s
    /// later on [`fake_clock`], and keeps each statement it was asked.
    struct Canned {
        table: SqlTable,
        result: Result<SqlResult, SqlError>,
        asked: Mutex<Vec<String>>,
    }

    impl Relation for Canned {
        fn name(&self) -> &str {
            "db \u{203a} main.t"
        }

        fn count(&self) -> Option<u64> {
            None
        }

        fn scan(self: Arc<Self>) -> Box<dyn Iterator<Item = Row> + Send> {
            Box::new(iter::empty())
        }

        fn sql(&self) -> Option<&dyn SqlRelation> {
            Some(self)
        }
    }

    impl SqlRelation for Canned {
        fn table(&self) -> &SqlTable {
            &self.table
        }

        fn select(&self, sql: &str) -> Result<SqlResult, SqlError> {
            self.asked
                .lock()
                .expect("the statements")
                .push(sql.to_string());
            pass(2);
            self.result.clone()
        }
    }

    /// A catalog of relations by the name a source writes, the first one
    /// implied.
    struct Named(Vec<(&'static str, Arc<dyn Relation>)>);

    impl Catalog for Named {
        fn implied(&self) -> Option<Arc<dyn Relation>> {
            let (_, relation) = self.0.first()?;
            Some(Arc::clone(relation))
        }

        fn resolve(
            &self,
            source: SourceName<'_>,
            _: &[SourceOption],
        ) -> Result<Arc<dyn Relation>, SourceError> {
            let SourceName::Name(parts) = source else {
                return Err(SourceError::Unknown);
            };
            let (_, relation) = self
                .0
                .iter()
                .find(|(known, _)| *known == parts.join("."))
                .ok_or(SourceError::Unknown)?;
            Ok(Arc::clone(relation))
        }
    }

    fn csv_doc(text: &str) -> Arc<Doc> {
        csv::parse("sales.csv", Arc::from(text), CsvOptions::default()).expect("the CSV parses")
    }

    fn json_doc(text: &str) -> Arc<Doc> {
        json::read("orders.json", Arc::from(text), Dialect::Json)
    }

    /// A CSV document of one column `n` holding `0` through `count - 1`.
    fn numbers(count: usize) -> Arc<Doc> {
        csv_doc(&format!(
            "n\n{}",
            (0..count).map(|n| format!("{n}\n")).collect::<String>()
        ))
    }

    /// The records of the NDJSON text `text`, read while a run pulls them, as
    /// the relation `orders.ndjson`.
    fn ndjson_stream(text: impl Into<Arc<str>>) -> Arc<dyn Relation> {
        let format = StreamFormat::Json(Dialect::Ndjson);
        Arc::new(StreamRelation::new("orders.ndjson", text.into(), format))
    }

    /// The events of `text` run over `doc`.
    fn events(text: &str, doc: Arc<Doc>) -> Vec<Event> {
        events_in(text, &OneDoc(doc))
    }

    /// The events of `text` run over the sources `catalog` answers.
    fn events_in(text: &str, catalog: &dyn Catalog) -> Vec<Event> {
        events_with(text, catalog, RunOptions::default())
    }

    /// The events of `text` run under `options` over the sources `catalog`
    /// answers.
    fn events_with(text: &str, catalog: &dyn Catalog, options: RunOptions) -> Vec<Event> {
        let plan = plan::plan(&parser::parse(text).node, catalog).expect("the text plans");
        run(&plan, options).collect()
    }

    /// The rows that `text`, run over the sources `catalog` answers, has matched after
    /// each event of the run.
    fn matches_after_each_event(text: &str, catalog: &dyn Catalog) -> Vec<u64> {
        let plan = plan::plan(&parser::parse(text).node, catalog).expect("the text plans");
        let mut run = run(&plan, RunOptions::default());
        iter::from_fn(|| run.next().map(|_| run.progress().matched)).collect()
    }

    /// A clock that stands still until [`pass`] moves it.
    fn fake_clock() -> Duration {
        NOW.get()
    }

    fn pass(seconds: u64) {
        NOW.set(NOW.get() + Duration::from_secs(seconds));
    }

    /// The events of `text` run with `clock` over [`SALES`] as `sales`, [`Slow`] as
    /// `slow` and [`canned`]'s table as `t`, for a caller that takes 9 s over each.
    fn clocked(text: &str, clock: Option<fn() -> Duration>) -> Vec<Event> {
        let catalog = Named(vec![
            ("sales", Arc::new(DocRelation(csv_doc(SALES)))),
            ("slow", Arc::new(Slow)),
            ("t", canned(two_rows())),
        ]);
        let plan = plan::plan(&parser::parse(text).node, &catalog).expect("the text plans");
        let options = RunOptions {
            clock,
            ..RunOptions::default()
        };
        run(&plan, options).inspect(|_| pass(9)).collect()
    }

    /// The rows and the summary of `text` run over `doc`.
    fn ran(text: &str, doc: Arc<Doc>) -> (Vec<Row>, Summary) {
        ran_in(text, &OneDoc(doc))
    }

    /// The rows and the summary of `text` run over the sources `catalog`
    /// answers.
    fn ran_in(text: &str, catalog: &dyn Catalog) -> (Vec<Row>, Summary) {
        ran_with(text, catalog, RunOptions::default())
    }

    /// The rows and the summary of `text` run under `options` over the sources
    /// `catalog` answers.
    fn ran_with(text: &str, catalog: &dyn Catalog, options: RunOptions) -> (Vec<Row>, Summary) {
        let mut events = events_with(text, catalog, options);
        let Some(Event::Done(summary)) = events.pop() else {
            panic!("{text:?} ends without Done: {events:?}");
        };
        let rows = events
            .into_iter()
            .flat_map(|event| match event {
                Event::Rows(rows) => rows,
                Event::Progress(_) | Event::Warning(_) => Vec::new(),
                other => panic!("{other:?} before Done"),
            })
            .collect();
        (rows, summary)
    }

    /// The error of `text` run over `doc`, which must be the run's only
    /// event.
    fn refused(text: &str, doc: Arc<Doc>) -> Diagnostic {
        let events = events(text, doc);
        let [Event::Error(error)] = events.as_slice() else {
            panic!("{text:?} sends {events:?}");
        };
        error.clone()
    }

    /// The span of the last line of `text`, the step a query of a test ends
    /// in.
    fn last_line(text: &str) -> Span {
        let start = text.rfind('\n').map_or(0, |at| at + 1);
        Span::new(start, text.len())
    }

    /// [`ORDERS`] with the edits of the `set` that ends `text` applied.
    fn set_applied(text: &str) -> String {
        json_applied(ORDERS, text)
    }

    /// The JSON file `text` with the edits of the `set` that ends `query` applied.
    fn json_applied(text: &str, query: &str) -> String {
        let (_, summary) = ran(query, json_doc(text));
        applied(text, &summary.write.expect("the set writes"))
    }

    /// The text of each edit that the `set` ending `query` makes over the sources
    /// `catalog` answers, in file order.
    fn edit_texts(query: &str, catalog: &dyn Catalog) -> Vec<String> {
        let (_, summary) = ran_in(query, catalog);
        let edits = summary.write.expect("the set writes").text_edits();
        edits.into_iter().map(|edit| edit.text).collect()
    }

    /// The RON file `text` with the edits of the `set` that ends `query` applied.
    fn ron_applied(text: &str, query: &str) -> String {
        let (_, summary) = ran(query, ron::read("t.ron", Arc::from(text)));
        applied(text, &summary.write.expect("the set writes"))
    }

    /// `text` with the edits of `write` spliced in from the last to the
    /// first, so the ranges of the edits before each one still hold.
    fn applied(text: &str, write: &WriteSet) -> String {
        let mut edited = text.to_string();
        for edit in write.text_edits().iter().rev() {
            edited.replace_range(edit.range.clone(), &edit.text);
        }
        edited
    }

    /// The refusal of the preview that `query` gives over the first of `texts` once the
    /// file reads the second, or `None` while the preview holds.
    fn rechecked(query: &str, texts: [&str; 2]) -> Option<Diagnostic> {
        let [preview, fresh] = texts.map(|text| {
            let (_, summary) = ran(query, json_doc(text));
            summary.write.expect("the set writes")
        });
        preview.recheck(&fresh, last_line(query))
    }

    /// The refusal of a preview of `query` whose first changed record is on `line`.
    fn stale(query: &str, line: u32) -> Option<Diagnostic> {
        Some(Diagnostic::new(
            Code::Stale,
            last_line(query),
            format!(
                "orders.json changed since the preview (line {line} edited) \u{b7} nothing written"
            ),
        ))
    }

    /// Each event in brief, a batch by its row count.
    fn outline(events: &[Event]) -> Vec<String> {
        events
            .iter()
            .map(|event| match event {
                Event::Pushed(pushed) if pushed.whole => format!("pushed {} whole", pushed.steps),
                Event::Pushed(pushed) => format!("pushed {}", pushed.steps),
                Event::Rows(rows) => format!("rows {}", rows.len()),
                Event::Progress(progress) => format!("progress {}", progress.records),
                Event::Warning(warning) => format!("warning {}", warning.message),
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

    /// The count and the keys of the records behind each row of `text` run over
    /// [`PAIRS`], less the rows that have none behind them.
    fn behind(text: &str) -> Vec<(u64, Vec<String>)> {
        let shown = |key: &Option<Value>| {
            let key = key.as_ref();
            key.map_or_else(|| "-".to_string(), |key| key.to_string())
        };
        let (rows, _) = ran(text, csv_doc(PAIRS));
        rows.iter()
            .flat_map(|row| &row.behind)
            .map(|behind| (behind.count, behind.keys.iter().map(shown).collect()))
            .collect()
    }

    /// The rows of `text` run over [`ORDERS`], as [`matched_in`] shows them.
    fn matched(text: &str) -> Vec<String> {
        matched_in(text, &OneDoc(json_doc(ORDERS)))
    }

    /// Each row of `text` run with matches over the sources `catalog` answers, as
    /// the path of its origin and, for each of its matches, the step and the
    /// path of each hit.
    fn matched_in(text: &str, catalog: &dyn Catalog) -> Vec<String> {
        let options = RunOptions {
            matches: true,
            ..RunOptions::default()
        };
        let rows = events_with(text, catalog, options)
            .into_iter()
            .flat_map(|event| match event {
                Event::Rows(rows) => rows,
                _ => Vec::new(),
            });

        rows.map(|row| {
            let origin = row.origin.map_or("-".to_string(), |origin| origin.path());
            let matches = row.matches.iter().map(|found| {
                let hits: Vec<String> = found
                    .hits
                    .iter()
                    .map(|hit| match hit.depth {
                        Some(depth) => format!("{} @{depth}", hit.node.path()),
                        None => hit.node.path(),
                    })
                    .collect();
                format!(" | {} {}", found.step, hits.join(", "))
            });
            iter::once(origin).chain(matches).collect()
        })
        .collect()
    }

    /// The path of each value that made a filter of `text` true over the sources
    /// `catalog` answers, with the text of the query's own path that reached it.
    fn reached_in(text: &str, catalog: &dyn Catalog) -> Vec<String> {
        let options = RunOptions {
            matches: true,
            ..RunOptions::default()
        };
        let (rows, _) = ran_with(text, catalog, options);

        rows.iter()
            .flat_map(|row| &row.matches)
            .flat_map(|found| &found.hits)
            .map(|hit| match hit.path {
                Some(path) => format!("{} by {}", hit.node.path(), &text[path.range()]),
                None => hit.node.path(),
            })
            .collect()
    }

    /// A note on the step written `step` in `text`.
    fn note(text: &str, step: &str, note: &str, count: u64) -> Note {
        let start = text.find(step).expect("the step is in the text");
        Note {
            step: Span::new(start, start + step.len()),
            kind: NoteKind::Other,
            text: note.to_string(),
            count,
            origins: Vec::new(),
            fix: None,
        }
    }

    /// The [`note`] of a filter that skipped the records of `doc` at `skipped`.
    fn skip_note(text: &str, step: &str, reason: &str, doc: &Arc<Doc>, skipped: &[usize]) -> Note {
        Note {
            kind: NoteKind::Skipped,
            origins: skipped
                .iter()
                .map(|&at| doc.record(at).expect("a record"))
                .collect(),
            ..note(text, step, reason, skipped.len() as u64)
        }
    }

    /// The [`note`] of the one filter `text` whose null test of `coupon` dropped
    /// record 1 of `doc`, which has none, with the `edit` that adds it.
    fn coupon_note(text: &str, doc: &Arc<Doc>, edit: TextEdit) -> Note {
        Note {
            kind: NoteKind::MissingNull,
            fix: Some(Fix {
                label: "add it".to_string(),
                edit: Some(edit),
            }),
            ..skip_note(text, text, "coupon is missing", doc, &[1])
        }
    }

    /// `note` with the fix that writes `cast` over the path at `range`.
    fn cast_note(note: Note, range: Range<usize>, cast: &str) -> Note {
        Note {
            fix: Some(Fix {
                label: "compare as number".to_string(),
                edit: Some(TextEdit {
                    range,
                    text: cast.to_string(),
                }),
            }),
            ..note
        }
    }

    /// The table `t` of columns `id` and `name`, answering `result`.
    fn canned(result: Result<SqlResult, SqlError>) -> Arc<Canned> {
        let column = |name: &str, ty| SqlColumn {
            name: Arc::from(name),
            ty,
        };
        Arc::new(Canned {
            table: SqlTable {
                database: Arc::from("db"),
                schema: Arc::from("main"),
                name: Arc::from("t"),
                columns: vec![
                    column("id", SqlType::Int { wide: false }),
                    column("name", SqlType::Text),
                ],
                row_ids: true,
            },
            result,
            asked: Mutex::new(Vec::new()),
        })
    }

    /// Two rows of `t`, `a` with id 1 and `b` with id 2.
    fn two_rows() -> Result<SqlResult, SqlError> {
        Ok(SqlResult {
            types: vec!["INTEGER".to_string(), "VARCHAR".to_string()],
            rows: vec![
                vec![Value::Int(1), Value::Str(Arc::from("a"))],
                vec![Value::Int(2), Value::Str(Arc::from("b"))],
            ],
        })
    }

    /// The statements [`canned`] answering `result` was asked as `t`, and the
    /// events of `text` run over it, with `others` beside it.
    fn over_canned(
        text: &str,
        result: Result<SqlResult, SqlError>,
        others: Vec<(&'static str, Arc<dyn Relation>)>,
    ) -> (Vec<String>, Vec<Event>) {
        let t = canned(result);
        let relation: Arc<dyn Relation> = t.clone();
        let events = events_in(text, &Named([vec![("t", relation)], others].concat()));
        let asked = t.asked.lock().expect("the statements").clone();
        (asked, events)
    }

    /// What [`over_canned`] gives, as the statements asked, the outline of
    /// the events, and each row sent.
    fn read_through(
        text: &str,
        result: Result<SqlResult, SqlError>,
        others: Vec<(&'static str, Arc<dyn Relation>)>,
    ) -> [Vec<String>; 3] {
        let (asked, events) = over_canned(text, result, others);
        let rows: Vec<Row> = events
            .iter()
            .flat_map(|event| match event {
                Event::Rows(rows) => rows.clone(),
                _ => Vec::new(),
            })
            .collect();
        [asked, outline(&events), shown(&rows)]
    }

    /// The diagnostic of `text` run over [`canned`] failing with `error`, with
    /// `others` beside it, which must be the run's only event.
    fn only_error(
        text: &str,
        error: SqlError,
        others: Vec<(&'static str, Arc<dyn Relation>)>,
    ) -> Diagnostic {
        let (_, events) = over_canned(text, Err(error), others);
        let [Event::Error(diagnostic)] = events.as_slice() else {
            panic!("{text:?} sends {events:?}");
        };
        diagnostic.clone()
    }

    /// The summary of the [`Event::Done`] that ends `events`.
    fn done(events: &[Event]) -> &Summary {
        let Some(Event::Done(summary)) = events.last() else {
            panic!("the run ends without Done: {events:?}");
        };
        summary
    }

    /// The write of the [`Event::Done`] that ends `events`.
    fn written(events: &[Event]) -> Option<PendingInto> {
        done(events).into.clone()
    }

    /// A step of a plan built by hand.
    fn step(op: Op) -> PlanStep {
        PlanStep {
            op,
            span: Span::new(0, 6),
        }
    }

    /// A plan built by hand of `steps` over [`Unread`].
    fn unread(steps: Vec<PlanStep>) -> Plan {
        Plan {
            source: PlanSource::Relation(Arc::new(Unread)),
            steps,
            resolved: vec![],
            reads_root: false,
            order: RowOrder::Defined,
            derived: HashMap::new(),
        }
    }

    /// A plan built by hand of `steps` over the query `inner`.
    fn nested(inner: Plan, steps: Vec<PlanStep>) -> Plan {
        Plan {
            source: PlanSource::Plan(Box::new(inner)),
            steps,
            resolved: vec![],
            reads_root: false,
            order: RowOrder::Defined,
            derived: HashMap::new(),
        }
    }

    /// A `take` of the first row, built by hand.
    fn take() -> PlanStep {
        step(Op::Take { skip: 0, count: 1 })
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
                step_counts: vec![Some(3), Some(3)],
                parents: None,
                notes: vec![],
                into: None,
                output: None,
                write: None
            },
        );
    }

    #[test]
    fn a_false_side_decides_an_and_over_a_stray_cell() {
        let text = "filter qty >= 3 && date >= @2026-10-15";
        let stray = SALES.replace(",stoat tee,6,", ",stoat tee,n/a,");
        let (rows, summary) = ran(text, csv_doc(&stray));

        assert_eq!(column(&rows, "order_id"), ["10245", "10246", "10249"]);
        assert_eq!(summary.notes, []);
    }

    #[test]
    fn a_negated_filter_skips_what_the_filter_skips() {
        let doc = json_doc(ORDERS);
        let filtered = |text: &str| {
            let (rows, summary) = ran(text, Arc::clone(&doc));
            (column(&rows, "order_id"), summary.notes)
        };
        let kept = vec!["10241".to_string()];
        let total = |text: &str| skip_note(text, text, "skipped: total is a string", &doc, &[1]);

        let (negated, turned) = ("filter !(total > 60)", "filter total <= 60");
        let cast = cast_note(total(turned), 7..12, "(as float total)");
        assert_eq!(
            [negated, turned].map(filtered),
            [
                (kept.clone(), vec![total(negated)]),
                (kept.clone(), vec![cast]),
            ],
        );

        let coupon = "filter coupon > \"A\"";
        assert_eq!(
            filtered(coupon),
            (
                kept,
                vec![
                    skip_note(coupon, coupon, "skipped: coupon is missing", &doc, &[1]),
                    skip_note(coupon, coupon, "skipped: coupon is null", &doc, &[2]),
                ]
            ),
        );
    }

    /// The records of a note stand in the order the filter met them, each once
    /// for every row that a `flatten` made of it.
    #[test]
    fn a_skipped_note_holds_the_records_it_skipped() {
        let doc = json_doc(ORDERS);
        let coupon = "filter coupon > \"A\"";
        let gone = "sort {-order_id}\nflatten items\nfilter gone > 1";
        let [(kept, compared), (_, spread)] =
            [coupon, gone].map(|text| ran(text, Arc::clone(&doc)));

        assert_eq!(
            kept.iter()
                .map(|row| row.origin.clone())
                .collect::<Vec<_>>(),
            [doc.record(0)],
        );
        assert_eq!(
            [compared.notes, spread.notes],
            [
                vec![
                    skip_note(coupon, coupon, "skipped: coupon is missing", &doc, &[1]),
                    skip_note(coupon, coupon, "skipped: coupon is null", &doc, &[2]),
                ],
                vec![skip_note(
                    gone,
                    "filter gone > 1",
                    "skipped: gone is missing",
                    &doc,
                    &[2, 2, 2, 1, 0, 0]
                )],
            ],
        );
    }

    /// `==` is false for a missing side, so a null test drops the records that
    /// lack the path.
    #[test]
    fn a_null_test_counts_the_records_missing_the_path() {
        let doc = json_doc(ORDERS);
        for text in ["filter coupon == null", "filter null == coupon"] {
            let (rows, summary) = ran(text, Arc::clone(&doc));
            let edit = TextEdit {
                range: 7..21,
                text: "coupon == null || missing coupon".to_string(),
            };

            assert_eq!(column(&rows, "order_id"), ["10243"], "{text}");
            assert_eq!(summary.notes, [coupon_note(text, &doc, edit)], "{text}");
        }
    }

    /// `&&` binds tighter than the `||` of the fix.
    #[test]
    fn the_null_fix_wraps_a_clause_beside_others() {
        let doc = json_doc(ORDERS);
        let text = "filter status == \"refunded\" && coupon == null";
        let edit = TextEdit {
            range: 31..45,
            text: "(coupon == null || missing coupon)".to_string(),
        };
        let mut fixed = text.to_string();
        fixed.replace_range(edit.range.clone(), &edit.text);

        let found = [text, &fixed].map(|text| {
            let (rows, summary) = ran(text, Arc::clone(&doc));
            (column(&rows, "order_id"), summary.notes)
        });
        assert_eq!(
            found,
            [
                (vec![], vec![coupon_note(text, &doc, edit)]),
                (vec!["10242".to_string()], vec![]),
            ],
        );
    }

    #[test]
    fn a_record_dropped_for_another_reason_has_no_null_note() {
        for text in [
            "filter coupon == \"ERM10\"",
            "filter status == null",
            "filter gone == 1 && coupon == null",
            "filter (coupon == null || order_id > 0) && status == null",
        ] {
            assert_eq!(ran(text, json_doc(ORDERS)).1.notes, [], "{text}");
        }
    }

    #[test]
    fn a_number_compared_with_a_string_offers_a_cast() {
        let doc = json_doc(ORDERS);
        for (text, range, cast) in [
            ("filter total > 50", 7..12, "float"),
            ("filter -50 < this.total", 13..23, "float"),
            ("filter true && total >= 5e1", 15..20, "float"),
            ("filter total > 50.00", 7..12, "decimal"),
        ] {
            let path = &text[range.clone()];
            let reason = format!("skipped: {path} is a string");
            let cast = format!("(as {cast} {path})");
            let mut fixed = text.to_string();
            fixed.replace_range(range.clone(), &cast);
            let [(_, compared), (rows, summary)] =
                [text, &fixed].map(|text| ran(text, Arc::clone(&doc)));

            let skipped = skip_note(text, text, &reason, &doc, &[1]);
            assert_eq!(compared.notes, [cast_note(skipped, range, &cast)], "{text}");
            assert_eq!((rows.len(), summary.notes), (3, vec![]), "{fixed}");
        }
    }

    /// The fix answers the reason of the note. A cast of a string after `&&`
    /// does nothing for a list before it.
    #[test]
    fn a_skip_that_a_cast_does_not_repair_offers_none() {
        let doc = json_doc(r#"[{"xs": [1], "n": "2"}]"#);
        for (text, reason) in [
            ("filter xs > 1 && n > 1", "skipped: xs is a list"),
            ("filter n in 2", "skipped: int does not hold elements"),
        ] {
            let skipped = skip_note(text, text, reason, &doc, &[0]);
            assert_eq!(ran(text, Arc::clone(&doc)).1.notes, [skipped], "{text}");
        }
    }

    /// The row of an `aggregate` stands for no record, so the note that counts
    /// it holds none.
    #[test]
    fn a_skipped_row_with_no_record_still_counts() {
        let text = "aggregate {n = count this}\nfilter n > \"A\"";
        let step = "filter n > \"A\"";

        assert_eq!(
            ran(text, csv_doc(SALES)).1.notes,
            [Note {
                kind: NoteKind::Skipped,
                ..note(text, step, "skipped: n is an int", 1)
            }],
        );
    }

    #[test]
    fn a_per_value_note_holds_no_record() {
        let text = "derive {d = as int \"d\"}";

        assert_eq!(
            ran(text, csv_doc(SALES)).1.notes,
            [note(text, text, "cannot read \"d\" as int", 10)],
        );
    }

    /// The steps of a `group` count their notes under the `group`. Its filter
    /// and its `sum` can note the same text there, in two notes.
    #[test]
    fn a_filter_and_a_fold_of_a_group_note_one_text_apart() {
        let doc = json_doc(r#"[{"k": "a", "v": "x"}, {"k": "b", "v": "y"}]"#);
        let text = "group {k} (filter v > 1 || k == \"a\" | aggregate {s = sum v})";
        let reason = "skipped: v is a string";

        assert_eq!(
            ran(text, Arc::clone(&doc)).1.notes,
            [
                note(text, text, reason, 1),
                skip_note(text, text, reason, &doc, &[1]),
            ],
        );
    }

    #[test]
    fn a_date_literal_skips_a_string_that_is_no_date() {
        let text = "filter shipped_at >= @2026-12-01";
        let orders = r#"[
  {"id": 1, "shipped_at": "2026-12-02"},
  {"id": 2, "shipped_at": "2026-11-27"},
  {"id": 3, "shipped_at": "soon"},
  {"id": 4, "shipped_at": null}
]"#;
        let doc = json_doc(orders);
        let (rows, summary) = ran(text, Arc::clone(&doc));

        assert_eq!(column(&rows, "id"), ["1"]);
        assert_eq!(
            summary.notes,
            [
                skip_note(text, text, "skipped: shipped_at is not a date", &doc, &[2]),
                skip_note(text, text, "skipped: shipped_at is null", &doc, &[3]),
            ],
        );
    }

    #[test]
    fn a_filter_counts_a_skipped_row_once_and_a_kept_row_never() {
        let stray = csv_doc(&SALES.replace(",stoat tee,6,", ",stoat tee,n/a,"));
        let twice = "filter qty > 100 || qty < 0";
        let kept = "filter qty > 3 || region == \"west\"";

        assert_eq!(
            [twice, kept].map(|text| ran(text, Arc::clone(&stray)).1.notes),
            [
                vec![skip_note(
                    twice,
                    twice,
                    "skipped: qty is a string",
                    &stray,
                    &[0]
                )],
                vec![]
            ],
        );
    }

    /// The digits of a number equal the number, whichever kind the query and
    /// the file each read them as.
    #[test]
    fn a_number_filters_to_its_own_row() {
        for doc in [
            csv_doc("x\n0.4348462731271244\n"),
            json_doc("[{\"x\": 0.4348462731271244}]"),
        ] {
            let (rows, _) = ran("filter x == 0.4348462731271244", doc);
            assert_eq!(column(&rows, "x"), ["0.4348462731271244"]);
        }
    }

    /// The filter the editor writes for a file's number keeps the number's own
    /// row, also where Kit cannot read the digits the file spells it with.
    #[test]
    fn a_written_filter_keeps_a_numbers_own_row() {
        for digits in [
            "0.4348462731271244",
            "0.12345678901234567890123456789",
            "9223372036854775808",
            "-9223372036854775808",
            "10000000000000000000000000000",
        ] {
            for doc in [
                csv_doc(&format!("x\n{digits}\n")),
                json_doc(&format!("[{{\"x\": {digits}}}]")),
            ] {
                let (rows, _) = ran("take 1", Arc::clone(&doc));
                let step = edit::filter_step("x", false, rows[0].value.field("x").as_ref());

                let (kept, _) = ran(&step, doc);
                assert_eq!(column(&kept, "x"), [digits], "{step}");
            }
        }
    }

    /// The filter the editor writes for a tagged value calls the `tag` that
    /// builds it, and the one for a NaN or an infinity casts its name, so each
    /// keeps the value's own row and no other.
    #[test]
    fn a_written_filter_keeps_a_tagged_or_unbounded_value() {
        let cells = [
            ("Tucked", "tag \"Tucked\""),
            ("W(\"q\")", "tag \"W\" [\"q\"]"),
            ("Some(-1)", "tag \"Some\" (-1)"),
            (
                "Some(Drop(-1, 2.5))",
                "tag \"Some\" (tag \"Drop\" [-1, 2.5])",
            ),
            ("P(a: U)", "tag \"P\" {a = tag \"U\"}"),
            ("[U, Some(U)]", "[tag \"U\", tag \"Some\" (tag \"U\")]"),
            ("NaN", "as float \"NaN\""),
            ("inf", "as float \"inf\""),
            ("-inf", "as float \"-inf\""),
        ];
        let records = cells.map(|(cell, _)| format!("(s: {cell})")).join(", ");
        let doc = ron::read("t.ron", Arc::from(format!("T(rows: [{records}])")));
        let (rows, _) = ran("at rows", Arc::clone(&doc));
        let found: Vec<(String, Vec<String>)> = rows
            .iter()
            .map(|row| {
                let step = edit::filter_step("s", false, row.value.field("s").as_ref());
                let (kept, _) = ran(&format!("at rows\n{step}"), Arc::clone(&doc));
                (step, shown(&kept))
            })
            .collect();
        let expected: Vec<(String, Vec<String>)> = cells
            .iter()
            .zip(shown(&rows))
            .map(|((_, literal), row)| (format!("filter s == {literal}"), vec![row]))
            .collect();

        assert_eq!(found, expected);
    }

    #[test]
    fn a_filter_keeps_only_true() {
        let flags = json_doc(
            r#"[{"ok": true}, {"ok": false}, {"ok": "true"}, {"ok": null}, {}, {"ok": 1}]"#,
        );

        assert_eq!(
            ["filter ok", "filter case [true => ok]"]
                .map(|text| shown(&ran(text, Arc::clone(&flags)).0)),
            [["$[0] {ok = true}"], ["$[0] {ok = true}"]],
        );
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

    /// The editor runs a query on a thread that has 2 MiB of stack, and a thread that
    /// overflows its stack ends the process. The last query nests other queries down to
    /// their own limit around its chain.
    #[test]
    fn a_filter_at_the_operator_limit_fits_the_stack_of_a_run() {
        let any = vec!["qty == 9"; 1000].join(" || ");
        let queries = [
            format!("filter {any}"),
            format!("filter qty{} > 9000", " + qty".repeat(999)),
            format!(
                "filter (product{}) == \"den lamp\"",
                " | text.lower".repeat(499)
            ),
            format!(
                "filter {}{any}{}",
                "qty in (from sales | filter ".repeat(62),
                " | select {qty})".repeat(62)
            ),
        ];

        let rows = thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(move || queries.map(|text| ran(&text, csv_doc(SALES)).1.rows))
            .expect("a thread starts")
            .join()
            .expect("the queries run");
        assert_eq!(rows, [3, 4, 1, 3]);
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
                step_counts: vec![Some(2)],
                parents: None,
                notes: vec![],
                into: None,
                output: None,
                write: None
            },
        );
    }

    /// A step in front of a `take` counts the rows that the `take` pulled, and a
    /// `set` counts the records it reads.
    #[test]
    fn every_step_counts_the_records_it_left() {
        assert_eq!(
            [
                "filter region == \"west\"\nsort {-revenue}\ntake 2",
                "filter qty > 100\nsort {qty}",
                "filter order_id == 10244\nset {qty = 4}",
            ]
            .map(|text| ran(text, csv_doc(SALES)).1.step_counts),
            [
                vec![Some(3), Some(2), Some(2)],
                vec![Some(0), Some(0)],
                vec![Some(1), Some(1)],
            ],
        );
    }

    #[test]
    fn a_step_the_statement_ran_has_no_count() {
        let (_, events) = over_canned("take 2\nfilter name ~= \"b\"", two_rows(), vec![]);

        assert_eq!(done(&events).step_counts, [None, Some(1)]);
    }

    /// A statement can leave records out, so the rows it gives are no count of
    /// the source.
    #[test]
    fn a_table_read_through_a_statement_has_no_total() {
        let (_, events) = over_canned("filter name ~= \"b\"", two_rows(), vec![]);

        assert_eq!(done(&events).total, None);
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
                step_counts: vec![Some(2)],
                parents: None,
                notes: vec![],
                into: None,
                output: None,
                write: None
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
                    "$[0] {order_id = 10241, customer = {tier = gold}, n = 2}",
                    "$[1] {order_id = 10242, customer = {tier = silver}, n = 2}",
                    "$[2] {order_id = 10243, customer = {tier = gold}, n = 1}",
                ],
                [
                    "$[0] {order_id = 10241, customer = {tier = gold}}",
                    "$[1] {order_id = 10242, customer = {tier = silver}}",
                    "$[2] {order_id = 10243, customer = {tier = gold}}",
                ],
            ],
        );
    }

    /// The paths through one record share it at the place of the first, the
    /// source's alias stands in none of them, and later steps read the fields
    /// by their paths. A row with none of the fields has no such record, where
    /// a record that the query writes is empty.
    #[test]
    fn a_select_keeps_the_records_its_paths_read_through() {
        let doc = json_doc(
            r#"[{"id": 1, "who": {"name": "Ada", "at": {"zip": 9}}}, {"id": 2, "who": 5}, {"id": 3}]"#,
        );
        let found = [
            "select {who.name, id, who.at.zip}",
            "from o = orders\nselect {o.id, o.who.name}\nsort {-o.id}\nfilter exists o.who.name",
            "select {who.at.zip, z = {who.nope}, this.who.name}\nfilter who.at.zip == 9",
            "select {who.name, r = {n = who.name}}",
        ]
        .map(|text| shown(&ran(text, Arc::clone(&doc)).0));

        assert_eq!(
            found,
            [
                vec![
                    "$[0] {who = {name = Ada, at = {zip = 9}}, id = 1}",
                    "$[1] {id = 2}",
                    "$[2] {id = 3}",
                ],
                vec!["$[0] {id = 1, who = {name = Ada}}"],
                vec!["$[0] {who = {at = {zip = 9}, name = Ada}, z = {}}"],
                vec![
                    "$[0] {who = {name = Ada}, r = {n = Ada}}",
                    "$[1] {r = {}}",
                    "$[2] {r = {}}",
                ],
            ],
        );
    }

    /// A later step reads a column by the name that it has with no alias. The
    /// parameter of a lambda hides an alias of its name, and a record that the
    /// lambda makes keeps the parameter in its names, as it does with no alias.
    #[test]
    fn the_sources_alias_is_no_part_of_a_columns_name() {
        let doc = json_doc(
            r#"[{"n": 1, "tags": ["a", "b"], "items": [{"sku": "mug"}]}, {"n": 2, "tags": ["b"]}]"#,
        );
        let found = [
            "select {s.n, s.tags[0]}\nfilter `tags[0]` == \"a\"",
            "derive {s.tags[0]}\nselect {n, `tags[0]`}",
            "group {s.tags[0]} (aggregate {n = count this})\nfilter `tags[0]` == \"b\"",
            "select {r = {s.n, s.tags[0]}}",
            "select {r = map items (s -> {s.sku})}",
        ]
        .map(|steps| shown(&ran(&format!("from s = orders\n{steps}"), Arc::clone(&doc)).0));

        assert_eq!(
            found,
            [
                vec!["$[0] {n = 1, tags[0] = a}"],
                vec!["$[0] {n = 1, tags[0] = a}", "$[1] {n = 2, tags[0] = b}"],
                vec!["- {tags[0] = b, n = 1}"],
                vec![
                    "$[0] {r = {n = 1, tags[0] = a}}",
                    "$[1] {r = {n = 2, tags[0] = b}}",
                ],
                vec!["$[0] {r = [{s.sku = mug}]}", "$[1] {}"],
            ],
        );
    }

    #[test]
    fn select_without_drops_the_listed_fields() {
        let (rows, _) = ran(
            "select !{customer.tier, items, coupon, total}",
            json_doc(ORDERS),
        );

        assert_eq!(
            shown(&rows),
            [
                "$[0] {order_id = 10241, status = paid, customer = {name = Ada}}",
                "$[1] {order_id = 10242, status = refunded, customer = {name = Lin}}",
                "$[2] {order_id = 10243, status = paid, customer = {name = Kai}}",
            ],
        );
        assert_eq!(
            set_applied("select !{coupon}\nfilter order_id == 10241\nset {status = \"shipped\"}"),
            ORDERS.replacen("\"status\": \"paid\"", "\"status\": \"shipped\"", 1),
        );
    }

    /// One name drops every field that has it, and a longer path drops from the
    /// field its first name reads, the last of the name. A value with no such
    /// field stays as it is. A struct keeps its tag, and a row its depth and its
    /// parent.
    #[test]
    fn select_without_drops_what_a_path_reads() {
        let repeated =
            json_doc(r#"[{"a": 1, "b": {"c": 1}, "a": 2, "b": {"c": 2, "d": 3}}, {"b": [4]}, 5]"#);
        let theme = "Theme(top: Some(Panel(radius: 2, shadow: Tucked)), dim: 1)";
        let theme = ron::read("theme.ron", Arc::from(theme));
        let moved = "at **.test\nselect !{steps}\nselect {timeout, @depth, @parent.defaults}";

        assert_eq!(
            [
                ran("select !{a, b.c}", repeated),
                ran("select !{top.shadow, dim}", theme),
                ran(moved, json_doc(CI)),
            ]
            .map(|(rows, _)| shown(&rows)),
            [
                vec![
                    "$[0] {b = {c = 1}, b = {d = 3}}",
                    "$[1] {b = [4]}",
                    "$[2] 5",
                ],
                vec!["$ Theme {top = Some(Panel {radius = 2})}"],
                vec!["$.jobs.test {timeout = 45, @depth = 2, @parent.defaults = {timeout = 30}}"],
            ],
        );
    }

    /// Backticks only spell a key, so the field that a step makes from one has
    /// the key as its name, and a later step reads it by that name.
    #[test]
    fn a_field_in_backticks_is_named_by_its_key() {
        let doc = json_doc(r#"[{"unit price": 3, "a": 1}, {"unit price": 5, "a": 2}]"#);
        let found = [
            "select {`unit price`}\nfilter `unit price` > 3",
            "select {`net price` = a}\nsort {-`net price`}",
            "derive {`net price` = a}\nfilter `net price` == 1",
            "group {`unit price`} (aggregate {`all of it` = sum a})",
            "take 1\nselect {r = {`unit price`, `net price` = a}}",
        ]
        .map(|text| shown(&ran(text, Arc::clone(&doc)).0));

        assert_eq!(
            found,
            [
                vec!["$[1] {unit price = 5}"],
                vec!["$[1] {net price = 2}", "$[0] {net price = 1}"],
                vec!["$[0] {unit price = 3, a = 1, net price = 1}"],
                vec![
                    "- {unit price = 3, all of it = 1}",
                    "- {unit price = 5, all of it = 2}",
                ],
                vec!["$[0] {r = {unit price = 3, net price = 1}}"],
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

    /// A `derive` of a field that the record has repeats its name. DuckDB refuses a
    /// JSON file that repeats a key, and reads the first of its values in a JSON cell.
    /// A name in another case is another name.
    #[test]
    fn a_written_record_has_each_name_once() {
        let order = r#"[{"qty": 2, "id": 1}]"#;
        let doubled = "derive {qty = qty * 2, Qty = 5}";
        let copied = format!("{doubled}\nset {{copy = this}}");

        let (rows, _) = ran(doubled, json_doc(order));
        let cell = {
            let query = format!("{doubled}\nselect {{copy = this}}");
            let (rows, _) = ran(&query, json_doc(order));
            let mut schema = Schema::default();
            schema.add(&rows[0].value);
            let columns = schema.finish(Span::new(0, 0)).expect("a table holds it");
            sink::literal(rows[0].value.field("copy").as_ref(), &columns[0].ty)
        };

        assert_eq!(
            [
                export::json_output(&rows).text(),
                json_applied(order, &copied),
                ron_applied(
                    "Shop(orders: [Order(qty: 2, id: 1)])",
                    &format!("at orders\n{copied}"),
                ),
                cell,
            ],
            [
                "[\n  { \"qty\": 4, \"id\": 1, \"Qty\": 5 }\n]\n",
                r#"[{"qty": 2, "id": 1, "copy": {"qty": 4, "id": 1, "Qty": 5}}]"#,
                "Shop(orders: [Order(qty: 2, id: 1, copy: Order(qty: 4, id: 1, Qty: 5))])",
                r#"'{"qty":4,"id":1,"Qty":5}'"#,
            ],
        );
    }

    /// A named RON struct holds a record under its name, so a step that adds
    /// fields to it leaves the others where the later steps read them. A unit
    /// and a tuple hold no record and stand under `this`.
    #[test]
    fn a_derive_and_a_group_keep_the_fields_of_a_named_struct() {
        let found = |orders: &str, query: &str| {
            let text = format!("Shop(orders: [{orders}])");
            let doc = ron::read("shop.ron", Arc::from(text));
            let (rows, _) = ran(&format!("at orders\n{query}"), doc);
            rows.iter()
                .map(|row| row.value.to_string())
                .collect::<Vec<_>>()
        };
        let orders = "Order(id: 1, qty: 2), Some(Order(id: 2, qty: 5))";

        assert_eq!(
            [
                found(orders, "derive {big = qty > 2}\nfilter id == 2"),
                found(orders, "derive {t = 1}\naggregate {n = sum qty}"),
                found(orders, "group {qty} (take 1)"),
                found("Gold, Tin(3)", "derive {t = 1}"),
            ],
            [
                vec!["Some(Order {id = 2, qty = 5, big = true})"],
                vec!["{n = 7}"],
                vec!["Order {qty = 2, id = 1}", "Some(Order {qty = 5, id = 2})"],
                vec!["{this = Gold, t = 1}", "{this = Tin(3), t = 1}"],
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
                    step_counts: vec![Some(6)],
                    parents: Some(3),
                    notes: vec![],
                    into: None,
                    output: None,
                    write: None
                },
                0
            ),
        );
    }

    /// Two items of one order count one record, also from two batches, and the
    /// first records of two documents count two. A row that a `group` makes adds
    /// none, and a query that keeps to whole records has no count.
    #[test]
    fn scoped_rows_count_the_records_behind_them() {
        let orders = [
            "at items\nfilter qty >= 2",
            "at items\nfilter qty == 1",
            "flatten items\nfilter items.qty == 1",
            "from (from orders | at items)\nfilter qty == 1",
            "at items\ngroup {sku} (take 1)",
            "filter status == \"paid\"",
        ]
        .map(|text| ran(text, json_doc(ORDERS)).1.parents);
        let joined = "from s = sales | join r = reps (s.rep == r.id) | take 1 \
                      | derive {ids = [order_id, team]} | at this.ids";

        assert_eq!(
            (
                orders,
                ran_in(joined, &sales_and_reps()).1.parents,
                ran("flatten n", numbers(600)).1.parents,
            ),
            (
                [Some(3), Some(2), Some(2), Some(2), Some(0), None],
                Some(2),
                Some(600),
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

    /// A step that makes a row's record anew leaves the row its place in its file,
    /// which each field of a place reads. `@type` reads the record that the step
    /// made, and a value that a step computes has no place.
    #[test]
    fn a_row_keeps_its_place_when_a_step_makes_its_record() {
        let over = |doc: &str, text: &str| shown(&ran(text, json_doc(doc)).0);

        assert_eq!(
            [
                over(CI, "at jobs\nselect {timeout}\nfilter @key == \"lint\""),
                over(
                    CI,
                    "at jobs\n\
                     derive {n = {a = 1}}\n\
                     select {@key, @index, @path, @line, @file, n.@key, kind = @path.@type}",
                ),
                over(CI, "at jobs\nselect !{steps}\nselect {@key}"),
                over(CI, "at jobs.test\nderive {n = 1}\nselect {@key, @type}"),
                over(
                    ORDERS,
                    "filter order_id < 10243\nflatten items\nselect {@index, item = items.@index}",
                ),
                over(
                    ORDERS,
                    "from o = orders\njoin one:true r = orders (==order_id)\nselect {@index}",
                ),
            ],
            [
                vec!["$.jobs.lint {}"],
                vec![
                    "$.jobs.test {@key = test, @index = 0, @path = $.jobs.test, @line = 3, \
                     @file = orders.json, kind = string}",
                    "$.jobs.lint {@key = lint, @index = 1, @path = $.jobs.lint, @line = 3, \
                     @file = orders.json, kind = string}",
                ],
                vec!["$.jobs.test {@key = test}", "$.jobs.lint {@key = lint}"],
                vec![
                    "$.jobs.test.timeout {@key = timeout, @type = record}",
                    "$.jobs.test.steps {@key = steps, @type = record}",
                ],
                vec![
                    "$[0] {@index = 0, item = 0}",
                    "$[0] {@index = 0, item = 1}",
                    "$[1] {@index = 1, item = 0}",
                ],
                vec![
                    "$[0] {@index = 0}",
                    "$[1] {@index = 1}",
                    "$[2] {@index = 2}",
                ],
            ],
        );
    }

    /// A `distinct` with no field gives the record of the file itself, which stands
    /// for each one equal to it.
    #[test]
    fn a_row_of_several_records_has_no_place() {
        assert_eq!(
            [
                "distinct\nselect {@path}",
                "distinct {status}\nselect {@path}",
                "group {status} (take 1)\nselect {@path}",
                "aggregate {n = count this}\nselect {@path}",
                "from o = orders\njoin r = orders (==order_id)\nselect {@path}",
                "distinct\nat items\nselect {@parent.@path}\ntake 1",
            ]
            .map(|text| shown(&ran(text, json_doc(ORDERS)).0)),
            [
                vec!["- {}"; 3],
                vec!["- {}"; 2],
                vec!["- {}"; 2],
                vec!["- {}"],
                vec!["- {}"; 3],
                vec!["$[0].items[0] {}"],
            ],
        );
    }

    /// `at` from `$` walks the document each row came from, so both jobs move
    /// to its one `defaults`. A group's row came from none and moves to none.
    #[test]
    fn at_reads_from_the_document_root() {
        let keys = |text: &str| column(&ran(text, json_doc(CI)).0, "@key");

        assert_eq!(
            [
                keys("at jobs\nat $.defaults\nselect {@key}"),
                keys("group jobs (aggregate {n = count this})\nat $.jobs\nselect {@key}"),
            ],
            [vec!["timeout", "timeout"], vec![]],
        );
    }

    /// A path with a `**` gives the matches themselves, in document order,
    /// each with its path and the levels below the record it stands at.
    #[test]
    fn at_descent_yields_the_matches_with_depth() {
        let (rows, _) = ran("at **.timeout\nselect {@path, this, @depth}", json_doc(CI));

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

    /// `depth:` keeps the matches within its levels, and each `**` of a path
    /// takes the bound from its own start.
    #[test]
    fn depth_bounds_the_walk() {
        assert_eq!(
            [
                "at depth:2 **.timeout",
                "at depth:1..3 **.timeout",
                "at depth:3..6 **.timeout",
                "at depth:2 **.test.**.timeout",
                "at depth:2 **.meta.**.timeout",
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
                "at **.meta",
                "at nested:false **.meta",
                "at depth:2..3 nested:false **.meta",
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
        let deep = "at **.test\nflatten steps\nselect {@depth, steps.meta.timeout}";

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
                    "$[0] {order_id = 10241, items = {sku = mug, qty = 2}, customer = {name = Ada}}",
                    "$[0] {order_id = 10241, items = {sku = tee, qty = 1}, customer = {name = Ada}}",
                    "$[1] {order_id = 10242, items = {sku = lamp, qty = 2}, customer = {name = Lin}}",
                    "$[2] {order_id = 10243, items = {sku = mat, qty = 1}, customer = {name = Kai}}",
                    "$[2] {order_id = 10243, items = {sku = pen, qty = 4}, customer = {name = Kai}}",
                    "$[2] {order_id = 10243, items = {sku = mug, qty = 1}, customer = {name = Kai}}",
                ],
                vec![
                    "$[0] {id = 1, order = {no = 7, lines = 1}}",
                    "$[0] {id = 1, order = {no = 7, lines = 2}}",
                ],
                vec!["$[0] {t = [9], t = 1}", "$[0] {t = [9], t = 2}"],
                vec!["$.jobs.test {@depth = 2, steps = {meta = {timeout = 5}}}"],
            ],
        );
    }

    /// The parent is the record that the last `at` or `flatten` read, also for
    /// a row that `flatten` passes through. It stays with a row through the
    /// steps that keep one. A source's row has none, nor has a group's or a
    /// join's.
    #[test]
    fn rows_of_at_and_flatten_read_their_parent() {
        let ids = |text: &str| column(&ran(text, json_doc(ORDERS)).0, "id");
        let mixed =
            json_doc(r#"{"orders": [{"no": 7, "tags": ["a", "b"]}, {"no": 8, "tags": "c"}]}"#);
        let passed = "at orders\nflatten tags\nselect {no = @parent.no}";

        assert_eq!(
            [
                ids("at items\n\
                     filter sku == \"mug\" && @parent.customer.tier == \"gold\"\n\
                     select {id = @parent.order_id}"),
                ids("flatten items\nselect {id = @parent.order_id}"),
                ids("filter order_id == 10242\n\
                     flatten items\n\
                     at items\n\
                     select {id = @parent.items.sku}"),
                ids("at items\n\
                     derive {many = qty > 1}\n\
                     select {many}\n\
                     sort {-@parent.order_id}\n\
                     take 1\n\
                     select {id = @parent.order_id}"),
                column(&ran(passed, mixed).0, "no"),
                ids("filter exists @parent\nselect {id = order_id}"),
                ids("at items\ngroup {sku} (take 1)\nfilter exists @parent"),
                ids("from i = orders\n\
                     at items\n\
                     join side:left o = orders (i.sku == o.status)\n\
                     filter exists @parent"),
            ],
            [
                vec!["10241", "10243"],
                vec!["10241", "10241", "10242", "10243", "10243", "10243"],
                vec!["lamp", "lamp"],
                vec!["10243"],
                vec!["7", "7", "8"],
                vec![],
                vec![],
                vec![],
            ],
        );
    }

    /// The parent has the place of the row that the last `at` or `flatten` read,
    /// also where a step made the record of that row.
    #[test]
    fn a_parent_keeps_the_place_of_its_row() {
        assert_eq!(
            [
                "derive {n = 1}\nat items\nselect {id = @parent.@index}",
                "derive {n = 1}\nflatten items\nselect {id = @parent.@index}",
                "derive {n = 1}\nflatten status\nselect {id = @parent.@index}",
                "filter order_id == 10242\n\
                 flatten items\n\
                 at items\n\
                 select {id = @parent.@index}",
            ]
            .map(|text| column(&ran(text, json_doc(ORDERS)).0, "id")),
            [
                vec!["0", "0", "1", "2", "2", "2"],
                vec!["0", "0", "1", "2", "2", "2"],
                vec!["0", "1", "2"],
                vec!["1", "1"],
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
                step_counts: vec![Some(3)],
                parents: Some(2),
                notes: vec![],
                into: None,
                output: None,
                write: None
            },
        );
    }

    /// Each distinct combination of the listed fields gives a record of those
    /// fields alone, in the order the combinations first came, and a `distinct`
    /// with no field gives each distinct record once. A missing field differs
    /// from a null one. A record that stands for many has no origin, no depth,
    /// and no parent.
    #[test]
    fn distinct_keeps_the_first_record_of_each_value() {
        assert_eq!(
            [
                "distinct {customer.tier}",
                "distinct {coupon}",
                "at items\ndistinct\nselect {sku}",
                "at items\nselect {qty}\ndistinct",
                "at **.qty\ndistinct\nselect {n = this, @depth, id = @parent.order_id}",
            ]
            .map(|text| shown(&ran(text, json_doc(ORDERS)).0)),
            [
                vec!["- {tier = gold}", "- {tier = silver}"],
                vec!["- {coupon = ERM10}", "- {}", "- {coupon = null}"],
                vec![
                    "- {sku = mug}",
                    "- {sku = tee}",
                    "- {sku = lamp}",
                    "- {sku = mat}",
                    "- {sku = pen}",
                    "- {sku = mug}",
                ],
                vec!["- {qty = 2}", "- {qty = 1}", "- {qty = 4}"],
                vec!["- {n = 2}", "- {n = 1}", "- {n = 4}"],
            ],
        );

        let spellings = json_doc(r#"[{"v": 2.50}, {"v": 2.5}]"#);
        assert_eq!(
            ["distinct {v}", "distinct"].map(|text| shown(&ran(text, Arc::clone(&spellings)).0)),
            [["- {v = 2.50}"], ["- {v = 2.50}"]],
            "equal values should keep the first spelling"
        );
    }

    /// A later record may repeat the first, so a `take` after a `distinct` stops
    /// no scan. Each record read counts the notes of its fields once.
    #[test]
    fn distinct_reads_its_whole_input() {
        let step = "distinct {k = as int \"x\"}";
        let text = format!("{step}\ntake 1");
        let (rows, summary) = ran(&text, csv_doc(SALES));

        assert_eq!(shown(&rows), ["- {k = null}"]);
        assert_eq!(
            summary,
            Summary {
                rows: 1,
                scanned: 10,
                total: None,
                step_counts: vec![Some(1), Some(1)],
                parents: None,
                notes: vec![note(&text, step, "cannot read \"x\" as int", 10)],
                into: None,
                output: None,
                write: None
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
                step_counts: vec![Some(1)],
                parents: None,
                notes: vec![],
                into: None,
                output: None,
                write: None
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
                step_counts: vec![Some(4), Some(4)],
                parents: None,
                notes: vec![],
                into: None,
                output: None,
                write: None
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

    /// Every group joins one right side, so the query there runs once, and its
    /// notes stand once, before those of the steps after the `group`.
    #[test]
    fn a_join_in_a_group_reads_its_right_side_once() {
        let tiers = json_doc(r#"[{"tier": "gold", "rate": "1"}, {"tier": "silver", "rate": 3}]"#);
        let docs = Docs(vec![
            ("orders", json_doc(ORDERS)),
            ("tiers", Arc::clone(&tiers)),
        ]);
        let text = "from o = orders\n\
                    group {o.status} (\n\
                    join side:left t = (from tiers | filter rate + 1 > 0) (o.customer.tier == t.tier)\n\
                    aggregate {rate = sum t.rate}\n\
                    )\n\
                    derive {n = as int \"n\"}";
        let derive = "derive {n = as int \"n\"}";
        let reason = "skipped: rate is a string";
        let (rows, summary) = ran_in(text, &docs);

        assert_eq!(
            shown(&rows),
            [
                "- {status = paid, rate = 0, n = null}",
                "- {status = refunded, rate = 3, n = null}",
            ],
        );
        assert_eq!(
            summary.notes,
            [
                skip_note(text, "filter rate + 1 > 0", reason, &tiers, &[0]),
                note(text, derive, "cannot read \"n\" as int", 2),
            ],
        );
    }

    /// The groups of a `group` in a `group` share the right side too, and each
    /// leaves over the right rows that it did not match itself.
    #[test]
    fn nested_groups_share_a_right_side_and_not_its_matches() {
        let nums: Arc<dyn Relation> = Arc::new(DocRelation(numbers(3)));
        let text = "from nums\n\
                    filter n > 0\n\
                    group {big = n > 1} (group {n} (\n\
                    join side:right t (nums.n == t.id)\n\
                    select {t.id, pair = nums.n}\n\
                    ))";
        let [asked, _, rows] = read_through(text, two_rows(), vec![("nums", nums)]);

        assert_eq!(asked, [READ_T]);
        assert_eq!(
            rows,
            [
                "- {big = false, n = 1, t = {id = 1}, pair = 1}",
                "- {big = false, n = 1, t = {id = 2}}",
                "- {big = true, n = 2, t = {id = 2}, pair = 2}",
                "- {big = true, n = 2, t = {id = 1}}",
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

    /// A key has the last name of the path it reads, which another field of a kept
    /// record can have too. The fix gives the key every name of the path, and the
    /// rows then hold both fields. A key that is the record's own field hides
    /// nothing.
    #[test]
    fn a_group_key_named_as_a_kept_field_ends_the_run() {
        let doc = json_doc(
            r#"[{"id": 1, "customer": {"tier": "gold", "id": 7}, "total": 5},
                {"id": 2, "customer": {"tier": "gold", "id": 7}, "total": 9},
                {"id": 3, "customer": {"tier": "silver", "id": 8}, "total": 4}]"#,
        );
        assert_eq!(
            refused(
                "group {customer.id} (sort {-total} | take 1)",
                Arc::clone(&doc)
            ),
            Diagnostic::new(
                Code::NameCollision,
                Span::new(7, 18),
                "the key `customer.id` takes the name `id`, which a record of its group holds \
                 as a field \u{b7} name the key, such as `customer_id = customer.id`",
            )
            .with_fix(
                "name the key",
                Some(TextEdit {
                    range: 7..7,
                    text: "customer_id = ".to_string(),
                }),
            ),
        );

        let kept = |text: &str, name: &str| column(&ran(text, Arc::clone(&doc)).0, name);
        let named = "group {customer_id = customer.id} (sort {-total} | take 1)";
        assert_eq!(
            ["customer_id", "id", "total"].map(|name| kept(named, name)),
            [["7", "8"], ["2", "3"], ["9", "4"]],
        );
        assert_eq!(
            [
                kept("group {id} (take 1)", "id"),
                kept("group {id = id} (take 1)", "id"),
                kept("group {customer.tier} (take 1)", "tier"),
            ],
            [
                vec!["1", "2", "3"],
                vec!["1", "2", "3"],
                vec!["gold", "silver"]
            ],
        );
    }

    /// The reader has to choose the name of a key that has one of its own, that is
    /// computed, that reads a joined record, or whose names join to none that reads
    /// bare.
    #[test]
    fn a_group_key_with_no_obvious_name_has_no_fix() {
        for (records, text, key, name) in [
            (
                r#"[{"customer": {"id": 7}}]"#,
                "group {customer = customer.id} (take 1)",
                "customer = customer.id",
                "customer",
            ),
            (
                r#"[{"n": 1, "k": 2}]"#,
                "group {m = n, n = n + 1, k = n} (take 1)",
                "n = n + 1",
                "n",
            ),
            (
                r#"[{"a b": 1, "c": {"a b": 2}}]"#,
                "group {c.`a b`} (take 1)",
                "c.`a b`",
                "a b",
            ),
            (
                r#"[{"id": 1, "c": {"id": 2}}]"#,
                "join r = t (==id)\nderive {id = 3}\ngroup {c.id} (take 1)",
                "c.id",
                "id",
            ),
        ] {
            let start = text.find(key).expect("the text has the key");
            let message = format!(
                "the key `{key}` takes the name `{name}`, which a record of its group holds as \
                 a field \u{b7} give the key another name with `name = ...`"
            );
            assert_eq!(
                refused(text, json_doc(records)),
                Diagnostic::new(
                    Code::NameCollision,
                    Span::new(start, start + key.len()),
                    message
                ),
                "{text}"
            );
        }
    }

    /// A joined record holds what a `derive` adds beside its two sides, and a key of
    /// that name is the record's own field.
    #[test]
    fn a_group_key_that_reads_the_joined_records_own_field_runs() {
        let text = "from s = sales\njoin r = reps (s.rep == r.id)\nderive {name = r.name}\n\
                    group {name} (take 1)";

        assert_eq!(
            column(&ran_in(text, &sales_and_reps()).0, "name"),
            ["Ada", "Rue", "Mo", "Sol", "Lin", "Kai"],
        );
    }

    /// Operators and functions work over folds as over any value, and an
    /// operator's note counts once. An average is a decimal when every number
    /// it takes is one, and a float otherwise.
    #[test]
    fn average_and_arithmetic_combine() {
        let text = "aggregate {avg = sum revenue / count this, mean = average revenue, \
                    qty = average qty, big = max qty > 10, top = text.upper (max rep), \
                    line = f\"{count this} to {max rep}\", bad = max rep + 1, \
                    size = case [sum qty > 100 => min qty, count this > 3 => max qty]}";
        let (rows, summary) = ran(text, csv_doc(SALES));
        let mixed = "aggregate {m = average ((as decimal d) ?? v), n = average (as decimal d)}\n\
                     derive {t = m.@type, u = n.@type}";

        assert_eq!(
            [
                shown(&rows),
                shown(&ran(mixed, json_doc(r#"[{"v": 1}, {"d": "2.50"}]"#)).0),
            ],
            [
                [
                    "- {avg = 183.15, mean = 183.15, qty = 8.1, big = true, top = SOL, \
                     line = 10 to sol, bad = null, size = 11}",
                ],
                ["- {m = 1.75, n = 2.50, t = float, u = decimal}"],
            ],
        );
        assert_eq!(
            summary.notes,
            [note(text, text, "string and int do not compute", 1)],
        );
    }

    /// A fold over both kinds adds each decimal as its nearest double.
    #[test]
    fn a_fold_of_decimals_and_floats_is_a_float() {
        let both = json_doc(r#"[{"v": 0e0}, {"v": 0.4348462731271244}]"#);

        assert_eq!(
            shown(&ran("aggregate {s = sum v, m = average v}", both).0),
            ["- {s = 0.4348462731271244, m = 0.2174231365635622}"],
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

    /// The first value that `min` or `max` takes decides the kind of every
    /// other, with each kind of number the same, and a value of another kind is
    /// skipped for a reason. A row that both skip counts once.
    ///
    /// A temporal that does not compare with the one they hold is skipped as well.
    /// A length of zero compares with every other length.
    #[test]
    fn min_and_max_skip_a_value_of_another_kind() {
        let both = "aggregate {lo = min v, hi = max v}";
        let least = "aggregate {lo = min v}";
        let computed = "aggregate {hi = max (v ?? 0)}";
        let lengths =
            "aggregate {hi = max (case [v > 1 => 5days, v > 0 => 0days, true => 3months])}";
        let folded_in = |text: &str, doc| {
            let (rows, summary) = ran(text, doc);
            (shown(&rows).concat(), summary.notes)
        };
        let folded = |text: &str, records: &str| folded_in(text, json_doc(records));

        assert_eq!(
            [
                folded(both, r#"[{"v": 3}, {"v": "x"}, {"v": 1.5}, {"v": null}]"#),
                folded(least, r#"[{"v": "b"}, {"v": 2}, {"v": "a"}]"#),
                folded(computed, r#"[{"v": 1.5}, {"v": 2e0}, {"v": "x"}]"#),
                folded_in(both, csv_doc("v\n2026-12-04T10:00:00\n2026-12-05\n")),
                folded(lengths, r#"[{"v": 0}, {"v": 1}, {"v": 2}]"#),
            ],
            [
                (both, "- {lo = 1.5, hi = 3}", "skipped: v is a string"),
                (least, "- {lo = a}", "skipped: v is an int"),
                (computed, "- {hi = 2e0}", "skipped: string does not order"),
                (
                    both,
                    "- {lo = 2026-12-04T10:00:00, hi = 2026-12-04T10:00:00}",
                    "skipped: v is a date",
                ),
                (
                    lengths,
                    "- {hi = 3months}",
                    "skipped: fixed duration does not order",
                ),
            ]
            .map(|(text, row, reason)| (row.to_string(), vec![note(text, text, reason, 1)])),
        );
    }

    #[test]
    fn a_fold_notes_which_temporal_it_cannot_add() {
        let notes = |text: &str| ran(text, csv_doc("seen\n2026-12-05T10:00:00\n")).1.notes;
        let path = "aggregate {s = sum seen}";
        let computed = "aggregate {s = sum (seen ?? 0)}";

        assert_eq!(
            [path, computed].map(notes),
            [
                vec![note(path, path, "skipped: seen is a timestamp", 1)],
                vec![note(
                    computed,
                    computed,
                    "skipped: timestamp does not add",
                    1
                )],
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

    /// A `sort` moves the rows and a `select` drops their keys, so a row tells
    /// neither by its place nor by its value.
    #[test]
    fn a_regrouped_row_carries_its_source_count_and_keys() {
        let key = |text: &str| vec![text.to_string()];
        assert_eq!(
            [
                "group {a} (aggregate {n = count this})\nsort {-a}\nselect {n}",
                "distinct {a}",
                "select {a}\ndistinct",
                "aggregate {n = count this}",
                "group {a, b} (take 1)\ngroup {a} (take 1)",
                "group {z} (take 1)",
                "filter a == 1",
            ]
            .map(behind),
            [
                vec![(1, key("2")), (2, key("1"))],
                vec![(2, key("1")), (1, key("2"))],
                vec![(2, key("{a = 1}")), (1, key("{a = 2}"))],
                vec![(3, vec![])],
                vec![(2, key("1")), (1, key("2"))],
                vec![(3, key("-"))],
                vec![],
            ],
        );
    }

    /// The larger group gives one row of its two records, and then both, which a
    /// `sort` can part.
    #[test]
    fn a_step_counts_the_records_of_an_earlier_group_once() {
        let key = |text: &str| vec![text.to_string()];
        let by_key = vec![(2, key("1")), (1, key("2"))];
        let all = vec![(3, vec![])];

        for group in ["group {a} (take 1)", "group {a} (sort {b})"] {
            let counted = [
                "group {a} (take 1)",
                "distinct {a}",
                "aggregate {n = count this}",
                "sort {b}\naggregate {n = count this}",
            ]
            .map(|steps| behind(&format!("{group}\n{steps}")));
            assert_eq!(
                counted,
                [by_key.clone(), by_key.clone(), all.clone(), all.clone()],
                "{group}"
            );
        }
    }

    /// Each step of the first query gives one row for one. The last step of each
    /// other query makes rows of its own.
    #[test]
    fn a_row_keeps_the_records_behind_it_until_a_step_makes_another() {
        let counts = |steps: &str| -> Vec<Option<u64>> {
            let (rows, _) = ran(&format!("distinct {{a}}\n{steps}"), csv_doc(PAIRS));
            rows.iter()
                .map(|row| Some(row.behind.as_ref()?.count))
                .collect()
        };

        assert_eq!(
            [
                "derive {c = a}\nselect !{a}\nflatten c\nfilter c > 0\ntake 2",
                "derive {c = [a]}\nflatten c",
                "derive {c = [a]}\nat c",
                "join one:true r = (from sales | distinct {a}) (==a)",
            ]
            .map(counts),
            [
                vec![Some(2), Some(1)],
                vec![None, None],
                vec![None, None],
                vec![None, None],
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
                step_counts: vec![Some(2)],
                parents: None,
                notes: vec![],
                into: None,
                output: None,
                write: None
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
                    step_counts: vec![Some(2)],
                    parents: None,
                    notes: vec![],
                    into: None,
                    output: None,
                    write: None
                },
                Summary {
                    rows: 1,
                    scanned: 10,
                    total: None,
                    step_counts: vec![Some(1)],
                    parents: None,
                    notes: vec![],
                    into: None,
                    output: None,
                    write: None
                },
            ],
        );
    }

    /// The notes of a nested source's steps come before those of the steps it
    /// feeds, each under its own step.
    #[test]
    fn a_nested_source_counts_its_notes_first() {
        let text = "from (from sales | filter qty >= 0) | filter revenue >= 0";
        let stray = csv_doc(
            &SALES
                .replace(",stoat tee,6,", ",stoat tee,n/a,")
                .replace(",649.00,", ",n/a,"),
        );
        let (rows, summary) = ran(text, Arc::clone(&stray));

        assert_eq!(
            column(&rows, "order_id"),
            [
                "10242", "10243", "10244", "10245", "10247", "10248", "10249", "10250"
            ],
        );
        let skipped = |step, reason, at| skip_note(text, step, reason, &stray, &[at]);
        let qty = skipped("filter qty >= 0", "skipped: qty is a string", 0);
        let revenue = skipped("filter revenue >= 0", "skipped: revenue is a string", 5);
        assert_eq!(
            summary.notes,
            [
                cast_note(qty, 26..29, "(as float qty)"),
                cast_note(revenue, 45..52, "(as float revenue)"),
            ],
        );
    }

    /// A join on keys pairs each left row with the right rows whose keys
    /// equal its own, whichever side each key is written on.
    #[test]
    fn a_key_join_pairs_matching_rows() {
        let found = [
            "from s = sales | join r = reps (s.rep == r.id) | select {s.order_id, r.team}",
            "from s = sales | join r = reps (r.id == s.rep && s.region == r.team) \
             | select {s.order_id, r.team}",
        ]
        .map(|text| shown(&ran_in(text, &sales_and_reps()).0));

        assert_eq!(
            found,
            [
                vec![
                    "- {s = {order_id = 10241}, r = {team = north}}",
                    "- {s = {order_id = 10242}, r = {team = west}}",
                    "- {s = {order_id = 10243}, r = {team = south}}",
                    "- {s = {order_id = 10244}, r = {team = north}}",
                    "- {s = {order_id = 10245}, r = {team = west}}",
                    "- {s = {order_id = 10246}, r = {team = west}}",
                    "- {s = {order_id = 10247}, r = {team = north}}",
                    "- {s = {order_id = 10248}, r = {team = north}}",
                    "- {s = {order_id = 10249}, r = {team = west}}",
                    "- {s = {order_id = 10250}, r = {team = south}}",
                ],
                vec![
                    "- {s = {order_id = 10242}, r = {team = west}}",
                    "- {s = {order_id = 10243}, r = {team = south}}",
                    "- {s = {order_id = 10246}, r = {team = west}}",
                ],
            ],
        );
    }

    /// A join pairs two rows only where its condition is true, so a condition
    /// and its negation both pass over a row that leaves them undetermined.
    #[test]
    fn a_join_makes_no_pair_of_an_undetermined_condition() {
        let docs = Docs(vec![
            (
                "sales",
                json_doc(r#"[{"id": 1, "qty": 2}, {"id": 2, "qty": "n/a"}, {"id": 3, "qty": 9}]"#),
            ),
            ("reps", csv_doc("name\nada\n")),
        ]);
        let paired = |condition: &str| {
            let text =
                format!("from s = sales | join r = reps ({condition}) | select {{id = s.id}}");
            let (rows, summary) = ran_in(&text, &docs);
            let notes: Vec<(String, u64)> = summary
                .notes
                .into_iter()
                .map(|note| (note.text, note.count))
                .collect();
            (column(&rows, "id"), notes)
        };

        let stray = vec![("s.qty is a string".to_string(), 1)];
        assert_eq!(
            [paired("s.qty > 3"), paired("!(s.qty > 3)")],
            [
                (vec!["3".to_string()], stray.clone()),
                (vec!["1".to_string()], stray),
            ],
        );
    }

    /// `(==rep)` joins on the field both sides call `rep`, and each side goes
    /// by its source's name.
    #[test]
    fn the_same_field_shorthand_joins_on_it() {
        let docs = Docs(vec![
            ("sales", csv_doc(SALES)),
            ("reps", csv_doc(&REPS.replacen("id,", "rep,", 1))),
        ]);
        let text = "from sales | join reps (==rep) | select {sales.order_id, name = reps.name}";

        assert_eq!(
            column(&ran_in(text, &docs).0, "name"),
            [
                "Ada", "Rue", "Mo", "Ada", "Sol", "Rue", "Ada", "Lin", "Rue", "Kai"
            ],
        );
    }

    /// The alias of a source names the left side in a condition, so a field called the
    /// same is read behind it, and `(==field)` reads that field on both sides.
    #[test]
    fn a_join_key_reads_a_field_called_as_the_alias() {
        let docs = Docs(vec![
            ("nodes", json_doc(r#"[{"id": 1, "left": 2}, {"id": 2}]"#)),
            ("edges", json_doc(r#"[{"id": 7, "left": 2}]"#)),
        ]);
        let joined = |condition: &str| {
            let text = format!("from left = nodes | join e = edges ({condition})");
            shown(&ran_in(&text, &docs).0)
        };

        let pair = "- {left = {id = 1, left = 2}, e = {id = 7, left = 2}}";
        assert_eq!(
            ["left.left == e.left", "==left"].map(joined),
            [[pair], [pair]]
        );
    }

    #[test]
    fn spec_r3_joins_groups_and_sorts() {
        let text = "from s = sales\n\
                    join r = reps (s.rep == r.id)\n\
                    group {r.name, r.team} (\n\
                    aggregate {revenue = sum s.revenue, orders = count this}\n\
                    )\n\
                    sort {-revenue}";

        assert_eq!(
            shown(&ran_in(text, &sales_and_reps()).0),
            [
                "- {name = Rue, team = west, revenue = 901.00, orders = 3}",
                "- {name = Kai, team = south, revenue = 264.00, orders = 1}",
                "- {name = Ada, team = north, revenue = 254.50, orders = 3}",
                "- {name = Lin, team = north, revenue = 216.00, orders = 1}",
                "- {name = Sol, team = west, revenue = 140.00, orders = 1}",
                "- {name = Mo, team = south, revenue = 56.00, orders = 1}",
            ],
        );
    }

    /// A left join keeps each left row that matched nothing, with no right
    /// side, so a filter on the right side's key finds the rows only in the
    /// left.
    #[test]
    fn a_left_join_keeps_unmatched_rows_with_the_other_side_missing() {
        let last_month: String = SALES
            .lines()
            .take(8)
            .map(|line| format!("{line}\n"))
            .collect();
        let docs = Docs(vec![
            ("sales.csv", csv_doc(SALES)),
            ("sales_last_month.csv", csv_doc(&last_month)),
        ]);
        let text = "from s = \"sales.csv\"\n\
                    join side:left old = \"sales_last_month.csv\" (s.order_id == old.order_id)\n\
                    filter missing old.order_id\n\
                    select {s.order_id, old}";

        assert_eq!(
            shown(&ran_in(text, &docs).0),
            [
                "- {s = {order_id = 10248}}",
                "- {s = {order_id = 10249}}",
                "- {s = {order_id = 10250}}",
            ],
        );
    }

    /// A `side:` keeps the rows that matched nothing on the sides it covers,
    /// after the pairs, the left ones first, whether the condition is keys or
    /// an expression.
    #[test]
    fn a_full_join_keeps_both_sides() {
        let found = [
            "side:full b (==order_id)",
            "side:right b (==order_id)",
            "side:left b (==order_id)",
            "b (==order_id)",
            "side:full b (a.order_id == b.order_id && true)",
        ]
        .map(|join| {
            let text = format!("from a | join {join} | select {{x = a.order_id, y = b.order_id}}");
            shown(&ran_in(&text, &overlapping_sales()).0)
        });
        let pairs = ["- {x = 10244, y = 10244}", "- {x = 10245, y = 10245}"];
        let left = ["- {x = 10241}", "- {x = 10242}", "- {x = 10243}"];
        let right = [
            "- {y = 10246}",
            "- {y = 10247}",
            "- {y = 10248}",
            "- {y = 10249}",
            "- {y = 10250}",
        ];

        assert_eq!(
            found,
            [
                [&pairs[..], &left, &right].concat(),
                [&pairs[..], &right].concat(),
                [&pairs[..], &left].concat(),
                pairs.to_vec(),
                [&pairs[..], &left, &right].concat(),
            ],
        );
    }

    /// A `set` after a one-match join writes the left records with what either
    /// side holds, a record that `side:left` keeps with no match included.
    #[test]
    fn a_one_match_join_writes_its_left_side() {
        let written = |steps: &str| {
            let text = format!("from o = orders\njoin one:true {steps}");
            let (_, summary) = ran_in(&text, &orders_and_tiers(TIERS));
            applied(ORDERS, &summary.write.expect("the set writes"))
        };

        assert_eq!(
            [
                written(
                    "t = tiers (t.tier == o.customer.tier)\n\
                     filter t.rate == 1\n\
                     set many:true {o.coupon = \"GOLD\"}"
                ),
                written(
                    "side:left t = tiers (t.tier == o.customer.tier && t.rate > 1)\n\
                     set many:true {o.status = t.rate ?? \"open\"}"
                ),
            ],
            [
                ORDERS
                    .replace("\"coupon\": \"ERM10\"", "\"coupon\": \"GOLD\"")
                    .replace("\"coupon\": null", "\"coupon\": \"GOLD\""),
                ORDERS
                    .replace("\"status\": \"paid\"", "\"status\": \"open\"")
                    .replace("\"status\": \"refunded\"", "\"status\": 3"),
            ],
        );
    }

    #[test]
    fn a_set_after_at_writes_a_name_a_derive_made_above() {
        const NESTED: &str = r#"[{"id": 1, "items": [{"qty": 3}]}]"#;
        let (_, summary) = ran(
            "derive {qty = 1}\nat items\nset {qty = 2}",
            json_doc(NESTED),
        );

        assert_eq!(
            applied(NESTED, &summary.write.expect("the set writes")),
            r#"[{"id": 1, "items": [{"qty": 2}]}]"#,
        );
    }

    /// Each row of a one-match join has the origin of its left record, one that
    /// matched nothing included, and a row of any other join has none.
    #[test]
    fn a_one_match_join_keeps_the_left_origin() {
        let origins = |options: &str| -> Vec<Option<String>> {
            let text = format!(
                "from o = orders \
                 | join {options} t = tiers (t.tier == o.customer.tier && t.rate == 1)"
            );
            ran_in(&text, &orders_and_tiers(TIERS))
                .0
                .iter()
                .map(|row| row.origin.as_ref().map(|origin| origin.path()))
                .collect()
        };
        let at = |index: usize| Some(format!("$[{index}]"));

        assert_eq!(
            [
                "one:true",
                "one:true side:left",
                "one:false side:left",
                "side:left"
            ]
            .map(origins),
            [
                vec![at(0), at(2)],
                vec![at(0), at(2), at(1)],
                vec![None; 3],
                vec![None; 3],
            ],
        );
    }

    /// A left record that matches a second right record ends the run at the
    /// step of its one-match join, whether the condition is keys or an
    /// expression, unless an earlier failure ends it first.
    #[test]
    fn a_second_match_ends_a_one_match_join() {
        const GOLDS: &str = r#"[{"tier": "gold", "rate": 1}, {"tier": "gold", "rate": 2}]"#;
        const SILVERS: &str = r#"[{"tier": "gold"}, {"tier": "silver"}, {"tier": "silver"}]"#;
        let ended = |from: &str, join: &str, tiers: &str| {
            let text = format!("from {from}\n{join}\nfilter true");
            match events_in(&text, &orders_and_tiers(tiers)).pop() {
                Some(Event::Error(error)) => {
                    assert_eq!(&text[error.span.range()], join);
                    (error.code, error.message)
                },
                other => panic!("{text:?} ends with {other:?}"),
            }
        };
        let many = |record: &str| {
            let message =
                format!("{record} matches more than one record of `t`, and `one:true` allows one");
            (Code::JoinMany, message)
        };

        assert_eq!(
            [
                ended(
                    "o = orders",
                    "join one:true t = tiers (t.tier == o.customer.tier)",
                    GOLDS
                ),
                ended(
                    "o = orders",
                    "join one:true side:left t = tiers (t.tier == o.customer.tier && true)",
                    SILVERS
                ),
                ended(
                    "o = (from orders | distinct {tier = customer.tier})",
                    "join one:true t = tiers (==tier)",
                    GOLDS
                ),
                ended(
                    "o = orders",
                    "join one:true t = tiers (o.total * 1e0 > 0 || true)",
                    GOLDS
                ),
            ],
            [
                many("the record at `$[0]`"),
                many("the record at `$[1]`"),
                many("a record"),
                (
                    Code::NumberMix,
                    "a decimal and a float do not mix \u{b7} cast one side with as decimal or \
                     as float"
                        .to_string()
                ),
            ],
        );

        let taken = "from o = orders\njoin one:true t = tiers (t.tier == o.customer.tier)\ntake 1";
        assert_eq!(
            ran_in(taken, &orders_and_tiers(SILVERS)).0.len(),
            1,
            "a record that the run never reads should end nothing"
        );
    }

    /// A null key matches nothing, not even another null, so a left join
    /// keeps its row alone, whichever way the keys are written.
    #[test]
    fn a_null_key_matches_nothing() {
        let docs = Docs(vec![
            ("sales", csv_doc(&SALES.replace(",lin\n", ",\n"))),
            ("reps", csv_doc(&format!("{REPS},Nobody,east\n"))),
        ]);
        let found = [
            "s.rep == r.id",
            "r.id == s.rep",
            "s.rep == r.id && r.id == s.rep",
        ]
        .map(|on| {
            let text = format!(
                "from s = sales | join side:left r = reps ({on}) \
                 | filter s.order_id == 10248 | select {{s.order_id, r.name}}"
            );
            shown(&ran_in(&text, &docs).0)
        });

        assert_eq!(found, [["- {s = {order_id = 10248}}"]; 3]);
    }

    /// A condition that is no equality of keys runs on every pair, over the
    /// joined record.
    #[test]
    fn an_expression_condition_tests_every_pair() {
        let found = [
            "s.qty > 10 && r.team == \"west\"",
            "qty > 10 && team == \"west\"",
        ]
        .map(|on| {
            let text =
                format!("from s = sales | join r = reps ({on}) | select {{s.order_id, r.id}}");
            shown(&ran_in(&text, &sales_and_reps()).0)
        });
        let pairs = [
            "- {s = {order_id = 10246}, r = {id = rue}}",
            "- {s = {order_id = 10246}, r = {id = sol}}",
            "- {s = {order_id = 10250}, r = {id = rue}}",
            "- {s = {order_id = 10250}, r = {id = sol}}",
        ];

        assert_eq!(found, [pairs, pairs]);
    }

    /// A condition of any form reads the rows of both sides for what the joined
    /// record leaves out, such as a side's parent. A meta field or `$` with no
    /// side's name reads the left side's, and a lambda's parameter hides a side
    /// of its name. The joined row has no parent.
    #[test]
    fn a_join_condition_reads_the_rows_of_its_sides() {
        let skus = |text: &str| column(&ran(text, json_doc(ORDERS)).0, "sku");
        let paired = |on: &str| {
            skus(&format!(
                "from i = orders\nat items\njoin o = orders ({on})\nselect {{sku = i.sku}}"
            ))
        };
        let several = vec!["mug", "lamp", "pen"];

        assert_eq!(
            [
                paired("i.@parent.order_id == o.order_id && i.qty > 1"),
                paired("@parent.order_id == o.order_id && i.qty > 1"),
                paired("this.i.@parent.order_id == o.order_id && i.qty > 1"),
                skus(
                    "from o = orders\n\
                     join i = (from orders | at items) \
                     (i.@parent.order_id == o.order_id && i.qty > 1)\n\
                     select {sku = i.sku}"
                ),
                paired("$[1].order_id == o.order_id && i.qty > 1"),
                paired("@index == 0 && o.order_id == 10242"),
                paired("any o.items (i -> i.@index == 2) && i.@index == 1"),
                skus(
                    "from i = orders\n\
                     derive {n = 1}\n\
                     at items\n\
                     derive {n = 1}\n\
                     join o = (from orders | derive {n = 1}) \
                     (i.@parent.@index == o.@index && i.@index == 1)\n\
                     select {sku = i.sku}"
                ),
                skus(
                    "from s = orders\n\
                     at **.sku\n\
                     join o = orders (s.@depth == 3 && o.order_id == 10242)\n\
                     select {sku = s}"
                ),
                skus(
                    "from i = orders\n\
                     at items\n\
                     join o = orders (i.@parent.order_id == o.order_id && i.qty > 1)\n\
                     filter exists i.@parent || i.@index == 0\n\
                     select {sku = i.sku}"
                ),
                skus(
                    "from i = orders\n\
                     at items\n\
                     join o = orders (i.@parent.order_id == o.order_id)\n\
                     filter exists i.@parent"
                ),
            ],
            [
                several.clone(),
                several.clone(),
                several.clone(),
                several.clone(),
                several,
                vec!["mug", "lamp", "mat"],
                vec!["tee", "pen"],
                vec!["tee", "pen"],
                vec!["mug", "tee", "lamp", "mat", "pen", "mug"],
                vec!["mug", "lamp"],
                vec![],
            ],
        );
    }

    /// A path that starts with no side's name reads a field the joined record
    /// holds itself first, such as one a `derive` added, then the left side's
    /// field, then the right side's, with a `this` before the field or without.
    #[test]
    fn unqualified_paths_read_the_left_side_first() {
        let derived = |fields: &str| {
            let text = format!(
                "from s = sales | join r = reps (s.rep == r.id) \
                 | derive {{rep = text.upper rep}} | select {{{fields}}} | take 2"
            );
            shown(&ran_in(&text, &sales_and_reps()).0)
        };
        let full = "from a | join side:full b (==order_id) | select {order_id, rep}";
        let first_two = vec![
            "- {order_id = 10241, team = north, rep = ADA}",
            "- {order_id = 10242, team = west, rep = RUE}",
        ];

        assert_eq!(
            [
                derived("order_id, team, rep"),
                derived("order_id = this.order_id, team = this.team, rep = this.rep"),
                column(&ran_in(full, &overlapping_sales()).0, "rep"),
            ],
            [
                first_two.clone(),
                first_two,
                vec![
                    "ada", "sol", "ada", "rue", "mo", "RUE", "ADA", "LIN", "RUE", "KAI"
                ],
            ],
        );
    }

    /// An `at` reads the joined record itself, so `this` reaches a list that a
    /// `derive` added to it.
    #[test]
    fn a_step_after_a_join_moves_to_a_list_of_the_joined_record() {
        let text = "from s = sales | join r = reps (s.rep == r.id) | take 1 \
                    | derive {ids = [order_id, team]} | at this.ids";
        assert_eq!(
            shown(&ran_in(text, &sales_and_reps()).0),
            ["$[0].order_id 10241", "$[0].team north"]
        );
    }

    /// A joined row stands for two records, so it has no origin, and a run
    /// with a join has no total. The right side's reads are no part of the
    /// scan.
    #[test]
    fn joined_rows_have_no_origin() {
        let (rows, summary) = ran_in(
            "from s = sales | join r = reps (s.rep == r.id)",
            &sales_and_reps(),
        );

        assert_eq!(
            shown(&rows[..1]),
            [
                "- {s = {order_id = 10241, date = 2026-10-13, region = west, product = stoat tee, \
                 qty = 6, revenue = 144.00, rep = ada}, r = {id = ada, name = Ada, team = north}}"
            ],
        );
        assert_eq!(
            (
                rows.iter()
                    .filter(|row| row.origin.is_some() || row.depth.is_some())
                    .count(),
                summary
            ),
            (
                0,
                Summary {
                    rows: 10,
                    scanned: 10,
                    total: None,
                    step_counts: vec![Some(10)],
                    parents: None,
                    notes: vec![],
                    into: None,
                    output: None,
                    write: None
                }
            ),
        );
    }

    /// A null or a missing value is no member, also of values that hold a null.
    /// The run counts none of the rows the query reads and none of its notes.
    #[test]
    fn membership_in_a_query_keeps_matching_records() {
        let kept = |test: &str| {
            let (rows, summary) = ran_in(&format!("filter {test}"), &refunds());
            (column(&rows, "order_id"), summary.scanned, summary.notes)
        };
        let ids = |ids: &[&str]| (ids.iter().map(|id| id.to_string()).collect(), 3, vec![]);

        assert_eq!(
            [
                kept("order_id in (from \"refunds.json\" | select order_id)"),
                kept(
                    "order_id in (from \"refunds.json\" | select order_id | filter order_id > 10242)"
                ),
                kept("coupon in (from orders | select coupon)"),
                kept("!(coupon in (from orders | select coupon))"),
                kept("(coupon in (from orders | select coupon)) == false"),
            ],
            [
                ids(&["10242", "10243"]),
                ids(&["10243"]),
                ids(&["10241"]),
                ids(&["10242", "10243"]),
                ids(&["10242", "10243"]),
            ],
        );
    }

    #[test]
    fn membership_in_a_query_precedes_a_set() {
        let text = "filter order_id in (from \"refunds.json\" | select order_id)\n\
                    set many:true {status = \"refunded\"}";
        let (_, summary) = ran_in(text, &refunds());

        assert_eq!(
            applied(ORDERS, &summary.write.expect("the set writes")),
            ORDERS.replacen(
                "\"order_id\": 10243, \"status\": \"paid\"",
                "\"order_id\": 10243, \"status\": \"refunded\"",
                1,
            ),
        );
    }

    #[test]
    fn membership_reads_a_nested_field() {
        let text = "filter customer.tier in \
                    (from orders | filter status == \"refunded\" | select customer.tier)";
        let (rows, _) = ran_in(text, &refunds());

        assert_eq!(column(&rows, "order_id"), ["10242"]);
    }

    /// A date literal reads the strings the query gives as dates, and one that
    /// does not read is no member.
    #[test]
    fn membership_reads_a_string_beside_a_date_literal() {
        let days = json_doc(r#"[{"day": "2026-10-12"}, {"day": "soon"}]"#);
        let docs = Docs(vec![("orders", json_doc(ORDERS)), ("days.json", days)]);

        assert_eq!(
            ["@2026-10-12", "@2026-10-13", "\"2026-10-12\""].map(|day| {
                let text = format!("filter {day} in (from \"days.json\" | select day)");
                let (rows, summary) = ran_in(&text, &docs);
                (rows.len(), summary.notes)
            }),
            [(3, vec![]), (0, vec![]), (3, vec![])],
        );
    }

    /// The query is a scope of its own, so `v` in it is a field, and the
    /// lambda's `v` around it reads on after it.
    #[test]
    fn a_member_query_reads_no_parameter_around_it() {
        let text = "filter any [n] \
                    (v -> v in (from nums | select {v = n} | filter v > 1) && v < 3)";
        let (rows, _) = ran_in(text, &Docs(vec![("nums", numbers(5))]));

        assert_eq!(column(&rows, "n"), ["2"]);
    }

    /// The query reads no row around it, so its one run serves every row and
    /// every group.
    #[test]
    fn a_member_query_runs_once() {
        let read = "SELECT t0.\"id\" AS c0 FROM \"main\".\"t\" AS t0";
        let run = |text: &str| {
            let nums: Arc<dyn Relation> = Arc::new(DocRelation(numbers(4)));
            let [asked, _, rows] = read_through(text, two_rows(), vec![("nums", nums)]);
            (asked, rows)
        };
        let shown = |rows: &[&str]| {
            let rows = rows.iter().map(|row| row.to_string()).collect();
            (vec![read.to_string()], rows)
        };

        assert_eq!(
            [
                run("from nums\nfilter n in (from t | select id)"),
                run("from nums\ngroup {k = n > 1} (filter n in (from t | select id))"),
                run(
                    "from nums\ngroup {n} (aggregate {hit = (max n) in (from t | select id)})\n\
                     filter hit"
                ),
            ],
            [
                shown(&["$[1] {n = 1}", "$[2] {n = 2}"]),
                shown(&["- {k = false, n = 1}", "- {k = true, n = 2}"]),
                shown(&["- {n = 1, hit = true}", "- {n = 2, hit = true}"]),
            ],
        );
    }

    /// The first failure is the run's only event wherever the test stands, a
    /// `set`'s value included.
    #[test]
    fn a_failing_member_query_ends_the_run() {
        let failing = |error: &str| canned(Err(SqlError::Failed(error.to_string())));
        let sources = Named(vec![
            ("o", Arc::new(DocRelation(json_doc(ORDERS)))),
            ("t", failing("Binder Error: x")),
            ("u", failing("Binder Error: y")),
        ]);
        let expected = Diagnostic::new(
            Code::Source,
            Span::new(0, 0),
            "db \u{203a} main.t: Binder Error: x",
        );

        for text in [
            "filter order_id in (from t | select id)",
            "derive {hit = order_id in (from t | select id) || order_id in (from u | select id)}\n\
             filter order_id in (from u | select id)",
            "sort {order_id in (from t | select id)}",
            "group {hit = order_id in (from t | select id)} (take 1)",
            "aggregate {hit = (max order_id) in (from t | select id)}",
            "join o = o (order_id in (from t | select id))",
            "filter order_id == 10241\nset {status = order_id in (from t | select id)}",
            "filter order_id == 10241\nset {vip = order_id in (from t | select id), vip = 1}",
        ] {
            let events = events_in(text, &sources);
            let [Event::Error(error)] = events.as_slice() else {
                panic!("{text:?} sends {events:?}");
            };
            assert_eq!(*error, expected, "{text:?}");
        }
    }

    #[test]
    fn a_kept_row_carries_the_values_that_made_its_filter_true() {
        assert_eq!(
            [
                "filter customer.tier == \"gold\" && total > 60",
                "filter order_id > total",
                "filter total > 50 && total < 55",
            ]
            .map(matched),
            [
                vec!["$[2] | 0 $[2].customer.tier, $[2].total"],
                vec![
                    "$[0] | 0 $[0].order_id, $[0].total",
                    "$[2] | 0 $[2].order_id, $[2].total",
                ],
                vec!["$[0] | 0 $[0].total"],
            ],
        );
    }

    #[test]
    fn each_true_side_of_an_or_leaves_its_value() {
        assert_eq!(
            [
                "filter coupon == \"ERM10\" || customer.tier == \"gold\"",
                "filter (customer.tier == \"gold\" && total > 60) || coupon == \"ERM10\"",
                "filter total > 60 || customer.tier == \"silver\"",
            ]
            .map(matched),
            [
                [
                    "$[0] | 0 $[0].coupon, $[0].customer.tier",
                    "$[2] | 0 $[2].customer.tier",
                ],
                [
                    "$[0] | 0 $[0].coupon",
                    "$[2] | 0 $[2].customer.tier, $[2].total",
                ],
                ["$[1] | 0 $[1].customer.tier", "$[2] | 0 $[2].total"],
            ],
        );
    }

    #[test]
    fn a_negation_and_a_computed_value_leave_no_value() {
        assert_eq!(
            ["filter !(status == \"refunded\")", "filter len items > 2"].map(matched),
            [vec!["$[0]", "$[2]"], vec!["$[2]"]],
        );
    }

    #[test]
    fn a_match_and_a_membership_leave_the_tested_value() {
        let queried = "filter order_id in (from \"refunds.json\" | select order_id)";

        assert_eq!(
            [
                "filter customer.name ~= \"^A\"",
                "filter customer.tier in [\"silver\"]",
                "filter total in 50..60",
            ]
            .map(matched),
            [
                ["$[0] | 0 $[0].customer.name"],
                ["$[1] | 0 $[1].customer.tier"],
                ["$[0] | 0 $[0].total"],
            ],
        );
        assert_eq!(
            matched_in(queried, &refunds()),
            ["$[1] | 0 $[1].order_id", "$[2] | 0 $[2].order_id"],
        );
    }

    #[test]
    fn a_true_inequality_leaves_the_sides_it_read() {
        assert_eq!(
            [
                "filter status != \"paid\"",
                "filter coupon != \"ERM10\"",
                "filter coupon != status",
            ]
            .map(matched),
            [
                vec!["$[1] | 0 $[1].status"],
                vec!["$[1]", "$[2] | 0 $[2].coupon"],
                vec![
                    "$[0] | 0 $[0].coupon, $[0].status",
                    "$[1] | 0 $[1].status",
                    "$[2] | 0 $[2].coupon, $[2].status",
                ],
            ],
        );
    }

    #[test]
    fn a_has_leaves_each_equal_element() {
        let days = json_doc(r#"[{"days": ["2026-12-02", "2026-11-27", "2026-12-02"]}]"#);

        assert_eq!(
            matched("filter has items[*].sku \"mug\""),
            ["$[0] | 0 $[0].items[0].sku", "$[2] | 0 $[2].items[2].sku"],
        );
        assert_eq!(
            matched_in("filter has days @2026-12-02", &OneDoc(days)),
            ["$[0] | 0 $[0].days[0], $[0].days[2]"],
        );
    }

    /// A value on both sides stands once, where the left side reads it. A list
    /// that the query writes leaves the file values in it.
    #[test]
    fn an_in_leaves_each_equal_element_of_a_file_list() {
        let doc = json_doc(r#"[{"tags": ["a", "b", "a"]}]"#);

        assert_eq!(
            [
                "filter \"a\" in tags",
                "filter tags[1] in tags",
                "filter tags[2] in tags",
                "filter \"b\" in **",
                "filter tags[0] in [@2026-12-02, tags[2]]",
                "filter !(\"c\" in tags)",
            ]
            .map(|text| matched_in(text, &OneDoc(Arc::clone(&doc)))),
            [
                ["$[0] | 0 $[0].tags[0], $[0].tags[2]"],
                ["$[0] | 0 $[0].tags[1]"],
                ["$[0] | 0 $[0].tags[2], $[0].tags[0]"],
                ["$[0] | 0 $[0].tags[1] @2"],
                ["$[0] | 0 $[0].tags[0], $[0].tags[2]"],
                ["$[0]"],
            ],
        );
    }

    #[test]
    fn any_reads_every_element_and_all_leaves_each() {
        assert_eq!(
            matched("filter any items (i -> i.qty == 1)"),
            [
                "$[0] | 0 $[0].items[1].qty",
                "$[2] | 0 $[2].items[0].qty, $[2].items[2].qty",
            ],
        );
        assert_eq!(
            matched("filter all items (i -> i.qty >= 1)"),
            [
                "$[0] | 0 $[0].items[0].qty, $[0].items[1].qty",
                "$[1] | 0 $[1].items[0].qty",
                "$[2] | 0 $[2].items[0].qty, $[2].items[1].qty, $[2].items[2].qty",
            ],
        );
    }

    /// A `**` reaches the element that a lambda reads, and no field of it.
    #[test]
    fn a_value_reached_through_a_descent_carries_its_depth() {
        assert_eq!(
            [
                "filter has **.sku \"lamp\"",
                "filter any **.qty (q -> q >= 4)",
                "filter any **.qty (q -> q == 1)",
                "filter any **.items[*] (i -> i.sku == \"lamp\")",
            ]
            .map(matched),
            [
                vec!["$[1] | 0 $[1].items[0].sku @3"],
                vec!["$[2] | 0 $[2].items[1].qty @3"],
                vec![
                    "$[0] | 0 $[0].items[1].qty @3",
                    "$[2] | 0 $[2].items[0].qty @3, $[2].items[2].qty @3",
                ],
                vec!["$[1] | 0 $[1].items[0].sku"],
            ],
        );
    }

    /// The value stands where the filter tests it first, with the depth of the
    /// first `**` that reaches it.
    #[test]
    fn a_value_two_paths_reach_keeps_the_depth_of_the_descent() {
        assert_eq!(
            [
                "filter items[0].sku == \"lamp\" && order_id > 0 && has **.sku \"lamp\"",
                "filter has **.sku \"lamp\" && order_id > 0 && items[0].sku == \"lamp\"",
                "filter has items.**.sku \"lamp\" || any **.sku (s -> s == \"lamp\")",
            ]
            .map(matched),
            [
                ["$[1] | 0 $[1].items[0].sku @3, $[1].order_id"],
                ["$[1] | 0 $[1].items[0].sku @3, $[1].order_id"],
                ["$[1] | 0 $[1].items[0].sku @2"],
            ],
        );
    }

    #[test]
    fn a_hit_holds_the_path_that_reached_it() {
        assert_eq!(
            [
                "filter any items (i -> i.qty >= 4)",
                "filter any **.qty (q -> q >= 4)",
                "filter has items[*].sku \"lamp\"",
                "filter customer.tier in [\"silver\"]",
            ]
            .map(|text| reached_in(text, &OneDoc(json_doc(ORDERS)))),
            [
                ["$[2].items[1].qty by i.qty"],
                ["$[2].items[1].qty by **.qty"],
                ["$[1].items[0].sku by items[*].sku"],
                ["$[1].customer.tier by customer.tier"],
            ],
        );
    }

    /// An element of a list that the query writes has the path written there. No
    /// path alone gives the side that `??` picks.
    #[test]
    fn each_kind_of_test_leaves_the_path_of_the_side_it_read() {
        let doc = json_doc(r#"[{"id": 1, "paid": true, "word": "x", "tags": ["x", "y", "x"]}]"#);
        let docs = Docs(vec![("a", Arc::clone(&doc)), ("b", doc)]);

        assert_eq!(
            [
                "filter paid",
                "filter word == tags[0]",
                "filter id < 2",
                "filter 0 < id",
                "filter id in 1..2",
                "filter word ~= \"x\"",
                "filter id in (from b | select id)",
                "filter any tags (t -> t == \"y\")",
                "filter word in [\"z\", tags[2]]",
                "filter word in tags",
                "filter (gone ?? id) == 1",
                "from (from a | filter paid) | sort {id} | filter this.id == 1",
            ]
            .map(|text| reached_in(text, &docs)),
            [
                vec!["$[0].paid by paid"],
                vec!["$[0].word by word", "$[0].tags[0] by tags[0]"],
                vec!["$[0].id by id"],
                vec!["$[0].id by id"],
                vec!["$[0].id by id"],
                vec!["$[0].word by word"],
                vec!["$[0].id by id"],
                vec!["$[0].tags[1] by t"],
                vec!["$[0].word by word", "$[0].tags[2] by tags[2]"],
                vec![
                    "$[0].word by word",
                    "$[0].tags[0] by tags",
                    "$[0].tags[2] by tags",
                ],
                vec!["$[0].id"],
                vec!["$[0].paid by paid", "$[0].id by this.id"],
            ],
        );
    }

    /// The path and the depth of a value come from one `**`, the first that reaches
    /// it, and a field that a lambda reads of an element has the lambda's own path.
    #[test]
    fn a_value_with_a_depth_has_the_path_of_its_descent() {
        assert_eq!(
            [
                "filter items[0].sku == \"lamp\" && has **.sku \"lamp\"",
                "filter has **.sku \"lamp\" && items[0].sku == \"lamp\"",
                "filter has items.**.sku \"lamp\" || any **.sku (s -> s == \"lamp\")",
                "filter any **.sku (s -> items[0].sku == s && s == \"lamp\")",
                "filter \"lamp\" in **.sku",
                "filter any **.items[*] (i -> i.sku == \"lamp\")",
                "filter any items (i -> any i.** (v -> v == \"lamp\"))",
            ]
            .map(|text| reached_in(text, &OneDoc(json_doc(ORDERS)))),
            [
                ["$[1].items[0].sku by **.sku"],
                ["$[1].items[0].sku by **.sku"],
                ["$[1].items[0].sku by items.**.sku"],
                ["$[1].items[0].sku by **.sku"],
                ["$[1].items[0].sku by **.sku"],
                ["$[1].items[0].sku by i.sku"],
                ["$[1].items[0].sku by i.**"],
            ],
        );
    }

    /// A date literal reads the string as a date that no file holds, and the
    /// string itself is the value.
    #[test]
    fn a_true_field_and_a_string_read_as_a_date_leave_their_value() {
        let doc = json_doc(
            r#"[{"paid": true, "day": "2026-12-02"}, {"paid": false, "day": "2026-11-27"}]"#,
        );

        assert_eq!(
            ["filter paid", "filter day == @2026-12-02"]
                .map(|text| matched_in(text, &OneDoc(Arc::clone(&doc)))),
            [["$[0] | 0 $[0].paid"], ["$[0] | 0 $[0].day"]],
        );
    }

    #[test]
    fn a_test_read_as_a_value_leaves_no_value() {
        assert_eq!(
            matched("filter (status == \"paid\" && total > 60) == false"),
            ["$[0]", "$[1]"],
        );
    }

    #[test]
    fn each_filter_step_leaves_its_own_match_through_a_select() {
        assert_eq!(
            matched(
                "filter status == \"paid\" | sort {-total} | filter coupon == null \
                 | select {order_id}"
            ),
            ["$[2] | 0 $[2].status | 2 $[2].coupon"],
        );
    }

    /// A nested source counts its own steps, and the steps that a SQL engine ran
    /// count as the others do.
    #[test]
    fn a_match_has_the_index_of_its_filter_in_its_plan() {
        let gold = "from (from orders | filter customer.tier == \"gold\") | filter total > 60";
        let live = json_doc(r#"[{"id": 1, "live": true}, {"id": 2, "live": false}]"#);
        let joined = Named(vec![
            ("t", canned(two_rows())),
            ("tags", Arc::new(DocRelation(live))),
        ]);

        assert_eq!(
            [
                matched(gold),
                matched_in(
                    "from t | filter id > 0 | join tags (==id) | filter tags.live",
                    &joined,
                ),
            ],
            [
                ["$[2] | 0 $[2].customer.tier | 0 $[2].total"],
                ["- | 2 $[0].live"],
            ],
        );
    }

    #[test]
    fn a_row_keeps_its_matches_until_a_step_moves_off_its_record() {
        let silver = "filter customer.tier == \"silver\"";

        assert_eq!(
            [
                "derive {x = 1} | flatten items",
                "set {total = 1}",
                "at items",
                "join o = orders (==order_id)",
                "distinct {status}",
                "group {status} (take 1)",
            ]
            .map(|steps| matched(&format!("{silver} | {steps}"))),
            [
                ["$[1] | 0 $[1].customer.tier"],
                ["$[1] | 0 $[1].customer.tier"],
                ["$[1].items[0]"],
                ["-"],
                ["-"],
                ["-"],
            ],
        );
    }

    #[test]
    fn one_place_in_two_files_leaves_two_values() {
        let doc = || json_doc(r#"[{"id": 1, "qty": 5}]"#);
        let docs = Docs(vec![("a", doc()), ("b", doc())]);

        assert_eq!(
            matched_in("from a | join b (==id) | filter a.qty == b.qty", &docs),
            ["- | 1 $[0].qty, $[0].qty"],
        );
    }

    #[test]
    fn rows_carry_no_match_unless_asked() {
        let (rows, _) = ran("filter customer.tier == \"gold\"", json_doc(ORDERS));

        assert_eq!(
            rows.iter().map(|row| row.matches.len()).collect::<Vec<_>>(),
            [0, 0],
        );
    }

    #[test]
    fn a_descent_from_a_missing_field_is_skipped_with_matches_too() {
        let text = "filter has gone.**.sku \"lamp\"";
        let doc = json_doc(ORDERS);
        let events = events_with(
            text,
            &OneDoc(Arc::clone(&doc)),
            RunOptions {
                matches: true,
                ..RunOptions::default()
            },
        );

        let [Event::Done(summary)] = events.as_slice() else {
            panic!("{text:?} sends {events:?}");
        };
        assert_eq!(
            summary.notes,
            [skip_note(
                text,
                text,
                "skipped: gone.**.sku is missing",
                &doc,
                &[0, 1, 2]
            )],
        );
    }

    /// Only a run with matches judges the right side and the second element
    /// here, each of which adds a decimal to a float.
    #[test]
    fn a_run_answers_alike_with_and_without_matches() {
        let doc = json_doc(r#"[{"p": 1.5, "ps": [1, 2.5]}]"#);

        for text in [
            "filter p == 1.5 || p + 1e0 > 2",
            "filter any ps (p -> p + 0e0 > 0)",
        ] {
            assert_eq!(
                [false, true].map(|matches| {
                    outline(&events_with(
                        text,
                        &OneDoc(Arc::clone(&doc)),
                        RunOptions {
                            matches,
                            ..RunOptions::default()
                        },
                    ))
                }),
                [["rows 1", "done 1 of 1"]; 2],
                "{text}",
            );
        }
    }

    #[test]
    fn notes_follow_step_order_and_count_rows() {
        let text = "filter revenue > 0\n\
                    sort {as int \"s\"}\n\
                    derive {d = as int \"d\", e = as int \"d\"}\n\
                    select {f = as int \"f\"}";
        let stray = csv_doc(&SALES.replace(",649.00,", ",n/a,"));
        let (_, summary) = ran(text, Arc::clone(&stray));
        let skipped = skip_note(
            text,
            "filter revenue > 0",
            "skipped: revenue is a string",
            &stray,
            &[5],
        );

        assert_eq!(
            summary.notes,
            [
                cast_note(skipped, 7..14, "(as float revenue)"),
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
                vec![
                    "rows 512",
                    "rows 512",
                    "progress 1024",
                    "rows 1",
                    "done 1025 of 1025",
                ],
                vec!["rows 512", "rows 512", "progress 1024", "done 1024 of 1024"],
                vec!["done 0 of 10"],
            ],
        );
    }

    #[test]
    fn a_tick_sends_the_rows_kept_so_far() {
        assert_eq!(
            outline(&events("filter n > 2000", numbers(3000))),
            [
                "progress 1024",
                "rows 47",
                "rows 512",
                "rows 440",
                "done 999 of 3000"
            ],
            "a run should report between its rows",
        );
    }

    #[test]
    fn buffering_steps_pass_ticks_on() {
        assert_eq!(
            ["sort {-n}\ntake 1", "aggregate {c = count this}"]
                .map(|text| outline(&events(text, numbers(3000)))),
            [["progress 1024", "progress 2048", "rows 1", "done 1 of 3000"]; 2],
            "a run should report between its rows",
        );
    }

    /// The right side of a join is read whole after the first record of the left
    /// one, and once for all the groups of a `group`.
    #[test]
    fn every_step_passes_ticks_on() {
        let one_source = [
            "filter n >= 0",
            "take 2..9999",
            "select {n}",
            "select !{m}",
            "derive {m = n}",
            "at this",
            "flatten n",
            "sort {-n}",
            "distinct {n}",
            "group {n} (take 1)",
            "aggregate {c = count this}",
            "from (from nums | sort {-n})",
        ];
        let passed = |step: &str| outline(&events(&format!("{step}\nfilter false"), numbers(3000)));

        assert_eq!(
            one_source.map(passed),
            [["progress 1024", "progress 2048", "done 0 of 3000"]; 12],
            "a run should report between its rows",
        );
        assert_eq!(
            [
                passed("from l = nums\njoin r = nums (==n)"),
                passed("from l = nums\ngroup {small = l.n < 9} (join r = nums (==n))"),
            ],
            [
                [
                    "progress 1",
                    "progress 1",
                    "progress 1024",
                    "progress 2048",
                    "done 0 of 3000",
                ],
                [
                    "progress 1024",
                    "progress 2048",
                    "progress 3000",
                    "progress 3000",
                    "done 0 of 3000",
                ],
            ],
            "a join should report while it reads either side",
        );
    }

    /// The rows a step skips and counts, and the place a join finds a right row
    /// at, leave the ticks between them out.
    #[test]
    fn a_tick_is_no_row_to_a_step() {
        let ran_over = |text: &str| {
            let (rows, summary) = ran(text, numbers(3000));
            (shown(&rows), summary.step_counts)
        };

        assert_eq!(
            [
                ran_over("take 2001..2002"),
                ran_over("from l = nums\njoin r = nums (==n)\naggregate {c = count this}"),
            ],
            [
                (
                    vec!["$[2000] {n = 2000}", "$[2001] {n = 2001}"],
                    vec![Some(2)],
                ),
                (vec!["- {c = 3000}"], vec![Some(3000), Some(1)]),
            ]
            .map(|(rows, counts)| (rows.into_iter().map(str::to_string).collect(), counts)),
        );
    }

    #[test]
    fn progress_counts_what_the_run_read_and_sent() {
        let events = events("filter n < 2", numbers(3000));
        let [Event::Rows(_), Event::Progress(progress), Event::Done(_)] = events.as_slice() else {
            panic!("the run sends {events:?}");
        };

        let read = (0..2048).map(|n| format!("{n}\n").len()).sum::<usize>();
        assert_eq!(
            *progress,
            Progress {
                records: 2048,
                bytes: ("n\n".len() + read - 1) as u64,
                matched: 2,
            },
        );
    }

    /// Two of the four records stand before each tick of the source. The filter alone
    /// sends them there, and the `sort` holds them until the source ends.
    #[test]
    fn matches_count_the_rows_a_sort_holds() {
        let filter = "filter n == 0 || n == 512 || n == 1024 || n == 1536";
        let matches = |text: &str| matches_after_each_event(text, &OneDoc(numbers(2048)));

        assert_eq!(
            [matches(filter), matches(&format!("{filter} | sort {{-n}}"))],
            [vec![2, 4, 4], vec![2, 4, 4, 4]],
            "matched should count the rows a sort holds",
        );
    }

    /// A nested source counts by the rows it gives, which it holds back while it sorts.
    #[test]
    fn matches_count_the_rows_that_reach_the_first_holding_step() {
        let at_the_first_tick =
            |text: &str| matches_after_each_event(text, &OneDoc(numbers(2048)))[0];

        assert_eq!(
            [
                "sort {-n}",
                "filter n < 3 | distinct {n}",
                "filter n < 3 | group {n} (take 1)",
                "filter n < 3 | aggregate {c = count this}",
                "filter n < 3 | set many:true {n = 1}",
                "filter n < 3 | sort {-n} | aggregate {c = count this}",
                "from (from nums | filter n < 3) | sort {-n}",
                "from (from (from nums | filter n < 5) | filter n < 3) | sort {-n}",
                "from (from nums | sort {-n}) | filter n < 3",
            ]
            .map(at_the_first_tick),
            [1024, 3, 3, 3, 3, 3, 3, 3, 0],
            "matched should count the rows that reach the first holding step",
        );
    }

    /// The statement that runs the `take` counts no step apart, so what reaches the
    /// `sort` shows once it is sent.
    #[test]
    fn matches_behind_a_step_the_statement_ran_are_the_rows_sent() {
        let t: Arc<dyn Relation> = canned(two_rows());
        let catalog = Named(vec![("t", t)]);

        assert_eq!(
            matches_after_each_event("take 2 | sort {-id}", &catalog),
            [0, 2, 2],
        );
    }

    #[test]
    fn a_run_times_its_steps_with_the_clock_it_is_given() {
        let join = "from s = sales | join r = slow (s.order_id == r.n)";

        assert_eq!(
            [Some(fake_clock as fn() -> Duration), None]
                .map(|clock| outline(&clocked(join, clock))),
            [
                vec!["rows 1", "warning join took 100% of 2.0 s", "done 1 of 10"],
                vec!["rows 1", "done 1 of 10"],
            ],
        );
    }

    /// The time of a step leaves out that of the steps it pulls its rows through,
    /// and of the source, be it a relation, a nested query or a statement.
    #[test]
    fn a_slow_step_is_told_from_the_ones_around_it() {
        const SLOW: &str = "order_id in (from slow | select n)";
        let warned = |text: &str| {
            let text = text.replace("SLOW", SLOW);
            let events = clocked(&text, Some(fake_clock));
            events.into_iter().find_map(|event| match event {
                Event::Warning(warning) => {
                    let step = text[warning.span.range()].replace(SLOW, "SLOW");
                    Some((step, warning.message))
                },
                _ => None,
            })
        };
        let took = |step: &str| {
            let keyword = step.split(' ').next().unwrap_or_default();
            Some((step.to_string(), format!("{keyword} took 100% of 2.0 s")))
        };

        assert_eq!(
            [
                "from slow | filter n > 0 | sort {n}",
                "from (from slow | sort {n}) | take 1",
                "from t | take 2 | filter name ~= \"b\"",
                "filter SLOW | sort {qty} | take 1",
                "sort {qty} | derive {hit = SLOW} | take 1",
                "group {region} (filter SLOW) | take 1",
                "take 1 | set {rep = SLOW}",
                "sort {SLOW} | take 1 | set {rep = 1}",
            ]
            .map(warned),
            [
                None,
                None,
                None,
                took("filter SLOW"),
                took("derive {hit = SLOW}"),
                took("group {region} (filter SLOW)"),
                took("set {rep = SLOW}"),
                took("sort {SLOW}"),
            ],
        );
    }

    #[test]
    fn a_stream_totals_the_records_it_read_to_the_end() {
        let docs = Named(vec![(
            "orders",
            ndjson_stream("{\"n\": 1}\n{\"n\": 2}\n{\"n\": 3}\n"),
        )]);

        assert_eq!(
            ["", "take 2"].map(|text| {
                let (rows, summary) = ran_in(text, &docs);
                (rows.len(), summary.total)
            }),
            [(3, Some(3)), (2, None)],
        );
    }

    #[test]
    fn a_failed_chunk_ends_the_run_with_its_place() {
        let docs = Named(vec![("orders", ndjson_stream("{\"a\": 1}\n{\"a\": }\n"))]);

        assert_eq!(
            outline(&events_in("", &docs)),
            ["error orders.ndjson: line 2, column 7: missing value"],
        );
    }

    /// Each side of the join reads the text in chunks of its own.
    ///
    /// The `**` reaches the left side's `k` first, three levels down, and the lambda
    /// reads the right side's.
    #[test]
    fn a_stream_joined_with_itself_has_each_value_once() {
        let docs = Named(vec![(
            "orders",
            ndjson_stream("{\"k\": 1, \"l\": [{\"a\": 2}]}\n"),
        )]);
        let joined = |steps| format!("from o = orders | join r = orders (o.k == r.k) | {steps}");
        let matched = |steps| matched_in(&joined(steps), &docs);

        assert_eq!(ran_in(&joined("at **.a"), &docs).1.parents, Some(1));
        assert_eq!(
            [
                matched("filter o.k > 0 && r.k > 0"),
                matched("select {x = {y = o}, r} | filter any **.k (i -> r.k == 1)"),
            ],
            [["- | 1 $[0].k"], ["- | 2 $[0].k @3"]],
        );
    }

    /// The records at one index have one id in both readings, and stand on two lines.
    #[test]
    fn two_readings_of_a_text_keep_their_records_apart() {
        let text: Arc<str> = Arc::from("k\n1\n2\n");
        let read = |header| {
            let options = CsvOptions {
                header,
                ..CsvOptions::default()
            };
            let doc = csv::parse("k.csv", Arc::clone(&text), options).expect("the CSV parses");
            Arc::new(DocRelation(doc)) as Arc<dyn Relation>
        };
        let docs = Named(vec![("named", read(true)), ("plain", read(false))]);

        let query = "from n = named | join p = plain (n.@index == p.@index) | at **";
        assert_eq!(ran_in(query, &docs).1.parents, Some(4));
    }

    #[test]
    fn a_streamed_summary_moves_the_records_its_notes_hold() {
        let text: Arc<str> = Arc::from("{\"v\": \"x\"}\n{\"v\": 2}\n");
        let doc = json::read("orders.ndjson", Arc::clone(&text), Dialect::Ndjson);
        let docs = Named(vec![("orders", ndjson_stream(Arc::clone(&text)))]);

        let summary = ran_in("filter v > 1", &docs).1.moved_to(&text, &doc);
        let origins = summary.notes.iter().flat_map(|note| &note.origins);
        assert_eq!(
            origins
                .map(|node| (Arc::ptr_eq(node.doc(), &doc), node.span()))
                .collect::<Vec<_>>(),
            [(true, 0..10)],
        );
    }

    /// Between them, the rows of the queries hold nodes in their values, origins, parents, and
    /// matches, in the keys of the records behind them, and in each kind of value that a step
    /// computes.
    #[test]
    fn a_moved_run_is_the_run_over_the_whole_document() {
        fn nodes(value: &Value) -> Vec<NodeRef> {
            match value.origin() {
                Some(node) => vec![node.clone()],
                None => value.children().iter().flat_map(nodes).collect(),
            }
        }
        let text: Arc<str> = Arc::from(
            "{\"id\": 1, \"items\": [{\"qty\": 2, \"price\": 3}, {\"qty\": \"x\"}]}\n\
             {\"id\": 2, \"items\": [{\"qty\": \"y\"}, {\"qty\": 7}]}\n",
        );
        let doc = json::read("orders.ndjson", Arc::clone(&text), Dialect::Ndjson);
        let stream = Named(vec![("orders", ndjson_stream(Arc::clone(&text)))]);
        let whole = OneDoc(Arc::clone(&doc));
        let options = RunOptions {
            matches: true,
            ..RunOptions::default()
        };
        let held = |(rows, summary): (Vec<Row>, Summary)| {
            let rows = rows.into_iter().map(|row| {
                let value = (nodes(&row.value), row.value, row.depth);
                let parent = row
                    .parent
                    .map(|parent| (nodes(&parent.value), parent.value, parent.origin));
                let keys = row.behind.iter().flat_map(|behind| &behind.keys);
                let behind = (
                    keys.flatten().flat_map(nodes).collect::<Vec<_>>(),
                    row.behind,
                );
                (value, parent, row.origin, row.matches, behind)
            });
            (rows.collect::<Vec<_>>(), summary)
        };

        for query in [
            "at items | filter qty > 1 | filter price > 2 && qty < 9",
            "at **.qty",
            "derive {all = keep items (i -> true)} | filter id > 0 | flatten all",
            "select {t = tag \"T\" {a = [items, id]}, u = tag \"U\"}",
            "group {k = [items, id], z} (aggregate {n = count this}) | select {n}",
        ] {
            let (rows, summary) = ran_with(query, &stream, options);
            let moved = (
                source::moved_to(rows, &text, &doc),
                summary.moved_to(&text, &doc),
            );
            assert_eq!(
                held(moved),
                held(ran_with(query, &whole, options)),
                "{query}"
            );
        }
    }

    #[test]
    fn an_unsupported_step_is_the_only_event() {
        let found = [
            "delete",
            "take 1\ndelete",
            "group {region} (delete)",
            "from (from x | delete)",
            "let a = (from x | delete)\nfrom a",
            "join r = (from x | delete) (==a)",
        ]
        .map(|text| refused(text, json_doc(ORDERS)));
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
                refusal(18),
                refusal(19),
            ]
        );
    }

    /// The error marks the first step where the two met, whatever the rest of
    /// its condition decides, and comes ahead of a group's key that hides a field of
    /// the same record. The batches sent before it stay sent.
    #[test]
    fn a_decimal_field_against_a_float_ends_the_run() {
        let doc = json_doc(r#"[{"p": 1.5}, {"p": 2.5}]"#);
        let message = "a decimal and a float do not mix \u{b7} cast one side with as decimal or \
                       as float";
        for text in [
            "derive {q = p * 2e0}",
            "take 2\nfilter p + 1e0 > 2 || p == 1.5\ntake 1",
            "derive {q = p - 1e0}\nfilter p < 2e0",
            "group {p} (derive {q = p / 2e0})",
            "group {p = 1} (derive {q = p / 2e0})",
            "set many:true {p = p + 1e0}",
            "set many:true {p = p + 1e0, p = 1}",
            "set many:true {q = p + 1e0, q = 1}",
            "filter p + 1e0 > 2\nset expect:9 {p = 1}",
        ] {
            let step = text
                .lines()
                .find(|line| line.contains("e0"))
                .expect("a step has a float");
            let start = text.find(step).expect("the step is in the text");

            assert_eq!(
                refused(text, Arc::clone(&doc)),
                Diagnostic::new(
                    Code::NumberMix,
                    Span::new(start, start + step.len()),
                    message
                )
                .with_fix("cast one side", None),
                "{text}"
            );
        }

        let last = json_doc(&format!("[{}{{\"p\": 1.5}}]", "{\"p\": 1}, ".repeat(512)));
        assert_eq!(
            outline(&events("filter p + 0e0 > 0", last)),
            ["rows 512".to_string(), format!("error {message}")],
        );
    }

    #[test]
    fn a_decimal_field_orders_against_a_float() {
        let doc = json_doc(r#"[{"p": 1.5}, {"p": 2.5}]"#);

        assert_eq!(
            [
                "filter p > 2e0",
                "filter p <= 1.5e0",
                "filter p in 1e0..2",
                "filter 2e0 < p",
            ]
            .map(|text| column(&ran(text, Arc::clone(&doc)).0, "p")),
            [vec!["2.5"], vec!["1.5"], vec!["1.5"], vec!["2.5"]],
        );
    }

    #[test]
    fn a_set_over_many_records_needs_many() {
        let text = "filter status == \"paid\"\nset {status = \"shipped\"}";

        assert_eq!(
            refused(text, json_doc(ORDERS)),
            Diagnostic::new(
                Code::Multi,
                Span::new(24, 48),
                "2 records match \u{b7} narrow the filter or add many:true",
            )
            .with_fix(
                "add many:true",
                Some(TextEdit {
                    range: 27..27,
                    text: " many:true".to_string(),
                }),
            )
        );
        assert_eq!(
            outline(&events("set {n = 1}", numbers(1200))),
            [
                "progress 1024",
                "error 1,200 records match \u{b7} narrow the filter or add many:true",
            ],
        );
    }

    /// The last line of `text` with the edit that `refusal` offers written into it.
    fn fixed_step(text: &str, refusal: Diagnostic) -> String {
        let edit = refusal
            .fix
            .and_then(|fix| fix.edit)
            .expect("the refusal offers an edit");
        let mut fixed = text.to_string();
        fixed.replace_range(edit.range, &edit.text);
        fixed[last_line(&fixed).range()].to_string()
    }

    /// The last of two options of one name decides, so the fix takes the place of that
    /// one. In a step that holds none it goes right after the keyword.
    #[test]
    fn the_multi_fix_sets_the_option_that_decides() {
        let fixed = |options: &str| {
            let text = format!("filter status == \"paid\"\nset {options}{{status = \"shipped\"}}");
            fixed_step(&text, refused(&text, json_doc(ORDERS)))
        };

        assert_eq!(
            ["", "many:false ", "many:true many:false "].map(fixed),
            [
                "set many:true {status = \"shipped\"}",
                "set many:true {status = \"shipped\"}",
                "set many:true many:true {status = \"shipped\"}",
            ],
        );
    }

    #[test]
    fn the_mode_fix_sets_the_option_that_decides() {
        let fixed = |options: &str| {
            let text = format!("take 1\ninto {options}\"x.json\"");
            let output = ran(&text, json_doc(ORDERS)).1.output;
            let refusal = output.and_then(|output| output.needs_mode(true));
            fixed_step(&text, refusal.expect("a create over a file is refused"))
        };

        assert_eq!(
            ["", "mode:create ", "mode:replace mode:create "].map(fixed),
            [
                "into mode:replace \"x.json\"",
                "into mode:replace \"x.json\"",
                "into mode:replace mode:replace \"x.json\"",
            ],
        );
    }

    /// A count other than the one `expect` requires writes nothing, zero
    /// included. The count it requires writes with no `many:true`.
    #[test]
    fn expect_requires_its_count_of_records() {
        let text = |count: usize| {
            format!("filter status == \"paid\"\nset expect:{count} {{status = \"shipped\"}}")
        };

        assert_eq!(
            refused(&text(3), json_doc(ORDERS)),
            Diagnostic::new(
                Code::Expect,
                last_line(&text(3)),
                "2 matched, not the 3 that expect:3 requires",
            ),
        );
        assert_eq!(
            [
                refused(&text(0), json_doc(ORDERS)).message,
                refused("filter n < 0\nset expect:1200 {n = 1}", numbers(1)).message,
                refused("set expect:412 {n = 1}", numbers(1000)).message,
            ],
            [
                "2 matched, not the 0 that expect:0 requires",
                "0 matched, not the 1,200 that expect:1200 requires",
                "1,000 matched, not the 412 that expect:412 requires",
            ],
        );
        assert_eq!(
            set_applied(&text(2)),
            ORDERS.replace("\"paid\"", "\"shipped\""),
            "an exact count should write without many"
        );
    }

    /// Each edit replaces the bytes of one value and nothing else, and the
    /// rows the `set` reads are the rows it sends.
    #[test]
    fn a_set_yields_one_edit_per_changed_value() {
        let doc = json_doc(ORDERS);
        let (rows, summary) = ran(PAID_SET, Arc::clone(&doc));
        let (plain_rows, _) = ran("filter status == \"paid\"", Arc::clone(&doc));

        let selected = |index, line| Selected {
            node: doc.record(index).expect("the record").id(),
            path: format!("$[{index}]"),
            line,
        };
        let written = |index| {
            let record = doc.record(index).expect("the record");
            let status = record.child("status").expect("its status");
            Write {
                node: status.id(),
                path: format!("$[{index}].status"),
                record: record.id(),
                was: Some("\"paid\"".to_string()),
                values: 1,
                edits: vec![TextEdit {
                    range: status.span(),
                    text: "\"shipped\"".to_string(),
                }],
            }
        };
        let paid: Vec<TextEdit> = ORDERS
            .match_indices("\"paid\"")
            .map(|(at, paid)| TextEdit {
                range: at..at + paid.len(),
                text: "\"shipped\"".to_string(),
            })
            .collect();
        let write = summary.write.expect("the set writes");

        assert_eq!(shown(&rows), shown(&plain_rows));
        assert_eq!(
            write,
            WriteSet {
                source: Arc::from("orders.json"),
                revision: 0,
                records: vec![selected(0, 2), selected(2, 6)],
                writes: vec![written(0), written(2)],
            }
        );
        assert_eq!(write.text_edits(), paid);
    }

    /// Every value reads the record as it was, so two fields swap.
    #[test]
    fn a_set_reads_each_record_before_the_change() {
        let texts = |query: &str| edit_texts(query, &OneDoc(json_doc(ORDERS)));

        assert_eq!(
            texts("set many:true {total = order_id}"),
            ["10241", "10242", "10243"]
        );
        assert_eq!(
            texts("filter order_id == 10241\nset {status = coupon, coupon = status}"),
            ["\"ERM10\"", "\"paid\""]
        );
    }

    #[test]
    fn a_set_counts_a_record_it_cannot_compute_once() {
        let step = "set many:true {order_id = total + 1, coupon = total > 50, \
                    status = status > 1 || coupon > 1}";
        let text = format!("sort {{order_id}}\n{step}");

        assert_eq!(
            ran(&text, json_doc(ORDERS)).1.notes,
            [
                note(&text, step, "status is a string", 3),
                note(&text, step, "coupon is a string", 1),
                note(&text, step, "total is a string", 1),
            ],
        );
    }

    #[test]
    fn a_set_notes_its_own_step_after_a_joined_group() {
        let tiers = json_doc(r#"[{"tier": "gold", "rate": "1"}]"#);
        let docs = Docs(vec![
            ("orders", json_doc(ORDERS)),
            ("tiers", Arc::clone(&tiers)),
        ]);
        let text = "let t = (from tiers | group {tier} (\n\
                    join r = (from tiers | filter rate + 1 > 0) (==tier)\n\
                    ))\n\
                    from o = orders\n\
                    join one:true side:left t (t.tier == o.customer.tier)\n\
                    set many:true {o.status = o.total + 1}";

        assert_eq!(
            ran_in(text, &docs).1.notes,
            [
                skip_note(
                    text,
                    "filter rate + 1 > 0",
                    "skipped: rate is a string",
                    &tiers,
                    &[0]
                ),
                note(
                    text,
                    "set many:true {o.status = o.total + 1}",
                    "o.total is a string",
                    1
                ),
            ],
        );
    }

    #[test]
    fn a_set_reads_its_parent() {
        assert_eq!(
            set_applied("at items\nfilter sku == \"lamp\"\nset {sku = @parent.status}"),
            ORDERS.replacen("\"sku\": \"lamp\"", "\"sku\": \"refunded\"", 1),
        );
    }

    #[test]
    fn a_set_reads_the_place_of_a_derived_row() {
        let jobs = r#"{"jobs": {"test": {"timeout": 45}, "lint": {"timeout": 20}}}"#;
        assert_eq!(
            json_applied(
                jobs,
                "at jobs\nderive {n = 1}\nset many:true {timeout = @index}"
            ),
            r#"{"jobs": {"test": {"timeout": 0}, "lint": {"timeout": 1}}}"#,
        );
    }

    #[test]
    fn a_set_rewrites_a_list_of_plain_values() {
        let tagged =
            r#"[{"id": 1, "tags": ["gift", "rush", "gift"]}, {"id": 2, "tags": ["gift"]}]"#;
        let text = "filter id == 1\nset {tags = (remove tags \"gift\") ++ [\"wrapped\"]}";

        assert_eq!(
            edit_texts(text, &OneDoc(json_doc(tagged))),
            [r#"["rush", "wrapped"]"#]
        );
    }

    /// The text of a list spells the elements it holds, so a list of those same
    /// elements, each in its place, writes nothing.
    #[test]
    fn a_set_leaves_a_list_it_does_not_change() {
        let tagged = r#"[
            {"tags": ["a","b"]},
            {"tags": [
                "a",
                "b"
            ]},
            {"tags": ["a","gift"]},
            {"tags": [ ]}
        ]"#;
        let texts = |list: &str| {
            let query = format!("set many:true {{tags = {list}}}");
            edit_texts(&query, &OneDoc(json_doc(tagged)))
        };

        assert_eq!(
            [
                texts("remove tags \"gift\""),
                texts("keep tags (t -> t != \"gift\")"),
                texts("map tags (t -> t)"),
                texts("tags ++ []"),
            ],
            [vec![r#"["a"]"#], vec![r#"["a"]"#], vec![], vec![]],
        );
    }

    /// A list is written when an element of it moved, came in, or is an equal one
    /// from the same place of another file. So is an empty list in place of a value
    /// that is no list.
    #[test]
    fn a_set_writes_a_list_that_it_changes() {
        let docs = Docs(vec![
            ("a", json_doc(r#"[{"k": 1, "l": [1,2], "m": {}}]"#)),
            ("b", json_doc(r#"[{"k": 1, "l": [1.0,2], "m": {}}]"#)),
        ]);
        let texts = |field: &str| {
            let query = format!("from a\njoin one:true b (==k)\nset {{{field}}}");
            edit_texts(&query, &docs)
        };

        assert_eq!(
            [
                texts("a.l = [a.l[1], a.l[0]]"),
                texts("a.l = a.l ++ [3]"),
                texts("a.l = [b.l[0], a.l[1]]"),
                texts("a.m = []"),
            ],
            [["[2, 1]"], ["[1, 2, 3]"], ["[1.0, 2]"], ["[]"]],
        );
    }

    #[test]
    fn a_set_that_matches_nothing_writes_nothing() {
        let (rows, summary) = ran(
            "filter status == \"lost\"\nset {status = \"found\"}",
            json_doc(ORDERS),
        );

        assert_eq!(
            (rows.len(), summary.write),
            (
                0,
                Some(WriteSet {
                    source: Arc::from("orders.json"),
                    revision: 0,
                    records: Vec::new(),
                    writes: Vec::new(),
                })
            )
        );
    }

    /// The rows of a `flatten` share their record, and one that the `set` leaves as it
    /// is counts too.
    #[test]
    fn a_write_set_holds_each_selected_record_once() {
        let selected = |query: &str| -> Vec<(String, u32)> {
            let (_, summary) = ran(query, json_doc(ORDERS));
            let records = summary.write.expect("the set writes").records;
            records
                .into_iter()
                .map(|record| (record.path, record.line))
                .collect()
        };
        let at = |path: &str, line: u32| (path.to_string(), line);

        assert_eq!(
            [
                selected("flatten items\nset many:true {status = \"paid\"}"),
                selected("sort {-order_id}\ntake 2\nset many:true {vip = true}"),
                selected("at items\nfilter sku == \"lamp\"\nset {qty = 1}"),
            ],
            [
                vec![at("$[0]", 2), at("$[1]", 4), at("$[2]", 6)],
                vec![at("$[2]", 6), at("$[1]", 4)],
                vec![at("$[1].items[0]", 5)],
            ],
        );
    }

    /// An edit can move a selected record down, change a field that no write touches, and
    /// change the order in which the rows of one record reach the `set`.
    #[test]
    fn an_edit_elsewhere_leaves_a_preview_current() {
        let noted = ORDERS.replacen("\"refunded\"", "\"refunded\",\n   \"note\": \"late\"", 1);
        let by_sku = "flatten items\nsort {items.sku}\nset many:true {items.qty = 0}";

        assert_eq!(
            [
                rechecked(PAID_SET, [ORDERS, &format!(" {ORDERS}")]),
                rechecked(PAID_SET, [ORDERS, &noted]),
                rechecked(PAID_SET, [ORDERS, &ORDERS.replacen("52.00", "53.00", 1)]),
                rechecked(by_sku, [ORDERS, &ORDERS.replacen("\"mug\"", "\"zip\"", 1)]),
            ],
            [None, None, None, None],
            "an edit outside the selection should keep the preview",
        );
    }

    /// The refusal tells the record's line in the edited file. An edit can write the value
    /// that the `set` gives, or change one that it leaves as it is, or give the record a key
    /// that it adds. Two records share a path where their holder has the key twice.
    #[test]
    fn a_changed_old_value_makes_a_preview_stale() {
        let gold = "filter customer.tier == \"gold\"\nset many:true {status = \"shipped\"}";
        let kept = "filter customer.tier == \"gold\"\nset many:true {status = \"paid\"}";
        let added = "filter order_id == 10242\nset {coupon = \"X\"}";
        let twice = "at **.m\nset many:true {s = 9}";
        let held = format!("\n{}", ORDERS.replacen("\"paid\"", "\"held\"", 1));
        let shipped = ORDERS.replacen("\"paid\"", "\"shipped\"", 1);
        let keyed = ORDERS.replacen("\"59.00\"", "\"59.00\", \"coupon\": \"Y\"", 1);

        assert_eq!(
            [
                rechecked(gold, [ORDERS, &held]),
                rechecked(gold, [ORDERS, &ORDERS.replace("\"paid\"", "\"held\"")]),
                rechecked(gold, [ORDERS, &shipped]),
                rechecked(kept, [ORDERS, &held]),
                rechecked(added, [ORDERS, &keyed]),
                rechecked(
                    twice,
                    [
                        r#"[{"m": {"s": 1}, "m": {"s": 2}}]"#,
                        r#"[{"m": {"s": 3}, "m": {"s": 2}}]"#,
                    ]
                ),
            ],
            [
                stale(gold, 3),
                stale(gold, 2),
                stale(gold, 2),
                stale(kept, 3),
                stale(added, 4),
                stale(twice, 1),
            ],
        );
    }

    /// A record that a later run selects no more reads the line it had in the preview,
    /// also one that the `set` left as it was. The elements of a record that a `flatten`
    /// takes belong to the selection too.
    #[test]
    fn a_changed_selection_makes_a_preview_stale() {
        let lost = "filter status == \"lost\"\nset {status = \"found\"}";
        let kept = "filter customer.tier == \"gold\"\nset many:true {status = \"paid\"}";
        let mugs = "flatten items\nfilter items.sku == \"mug\"\nset many:true {items.qty = 0}";
        let open = ORDERS.replace("\"refunded\"", "\"lost\"");
        let held = ORDERS.replacen("\"paid\"", "\"held\"", 1);
        let lower = ORDERS.replacen("[\n", "[\n  {\"status\": \"open\"},\n", 1);
        let swapped = ORDERS
            .replace("\"mat\", \"qty\": 1", "\"mug\", \"qty\": 1")
            .replace("\"mug\", \"qty\": 1}],", "\"mat\", \"qty\": 1}],");

        assert_eq!(
            [
                rechecked(
                    PAID_SET,
                    [ORDERS, &ORDERS.replace("\"refunded\"", "\"paid\"")]
                ),
                rechecked(PAID_SET, [ORDERS, &format!("\n{held}")]),
                rechecked(PAID_SET, [ORDERS, &lower]),
                rechecked(
                    kept,
                    [ORDERS, &ORDERS.replacen("\"gold\"", "\"silver\"", 1)]
                ),
                rechecked(mugs, [ORDERS, &swapped]),
                rechecked(lost, [ORDERS, &format!("\n{open}")]),
                rechecked(lost, [ORDERS, &held]),
            ],
            [
                stale(PAID_SET, 4),
                stale(PAID_SET, 2),
                stale(PAID_SET, 2),
                stale(kept, 2),
                stale(mugs, 6),
                stale(lost, 5),
                None,
            ],
        );
    }

    /// A value whose text the reader had to repair is written even over
    /// itself, and so is a list of its own elements. Either leaves the repaired
    /// text in the file.
    #[test]
    fn a_set_writes_a_repaired_value_over_its_fault() {
        let text = r#"[{"a": [1 2], "b": [1, 2]}]"#;
        let written = |query: &str| {
            let (_, summary) = ran(query, json_doc(text));
            applied(text, &summary.write.expect("the set writes"))
        };
        let repaired = r#"[{"a": [1, 2], "b": [1, 2]}]"#;

        assert_eq!(
            ["set {a = a}", "set {a = a ++ []}", "set {a = b}"].map(written),
            [repaired; 3]
        );
    }

    /// A raw tab in a string is an error that leaves the value clear. A set
    /// still writes the string over it, even where the set gives the value
    /// that stands there, and a copy of the whole file holds no such error.
    #[test]
    fn a_set_writes_a_string_over_the_error_in_it() {
        let text = "[{\"a\": \"x\ty\", \"b\": \"x\\ty\"}]";
        let written = |query: &str| {
            let (_, summary) = ran(query, json_doc(text));
            applied(text, &summary.write.expect("the set writes"))
        };
        let repaired = r#"[{"a": "x\ty", "b": "x\ty"}]"#;
        let copied = "[{\"a\": \"x\ty\", \"b\": [{\"a\": \"x\\ty\", \"b\": \"x\\ty\"}]}]";

        assert_eq!(
            ["set {a = a}", "set {a = b}", "set {b = a}", "set {b = $}"].map(written),
            [repaired, repaired, text, copied]
        );
    }

    /// A row of a CSV file and the lines of an NDJSON file stand in no brackets,
    /// so their text spells no value. A set that copies the record of a row, one
    /// that a `join` found, or the whole file writes one value all the same.
    #[test]
    fn a_set_writes_a_copied_row_as_one_value() {
        let written = |query: &str, doc: Arc<Doc>| {
            let text = doc.text().to_string();
            let (_, summary) = ran(query, doc);
            applied(&text, &summary.write.expect("the set writes"))
        };

        let csv = |query| written(query, csv_doc("a,b\n1,\"x,y\"\n"));
        let lines = Arc::from("{\"a\": 1.50}\n{\"a\": 2}\n");
        let ndjson = json::read("orders.ndjson", lines, Dialect::Ndjson);

        assert_eq!(
            [
                csv("set {b = this}"),
                csv("join one:true c = other (==a)\nset {left.b = c}"),
                csv("set {b = $}"),
                written("filter a == 2\nset {b = $}", ndjson),
            ],
            [
                "a,b\n1,\"{a = 1, b = x,y}\"\n",
                "a,b\n1,\"{a = 1, b = x,y}\"\n",
                "a,b\n1,\"[{a = 1, b = x,y}]\"\n",
                "{\"a\": 1.50}\n{\"a\": 2, \"b\": [{\"a\": 1.50}, {\"a\": 2}]}\n",
            ]
        );
    }

    /// One record needs no option, and a value already spelled as the
    /// record spells it writes nothing.
    #[test]
    fn a_set_of_one_record_needs_no_option() {
        let text =
            "filter order_id == 10241\nset {status = \"paid\", total = 52.00, coupon = \"X\"}";
        let (rows, summary) = ran(text, json_doc(ORDERS));
        let at = ORDERS.find("\"ERM10\"").expect("the coupon");

        assert_eq!(column(&rows, "order_id"), ["10241"]);
        assert_eq!(
            summary.write.expect("the set writes").text_edits(),
            [TextEdit {
                range: at..at + 7,
                text: "\"X\"".to_string(),
            }]
        );
    }

    /// A field the record lacks goes in after the record's last entry,
    /// spelled as that entry is, as a write of no earlier text.
    #[test]
    fn a_set_writes_a_key_the_record_lacks() {
        let doc = json_doc(ORDERS);
        let (_, summary) = ran(
            "filter order_id == 10242\nset {coupon = \"X\"}",
            Arc::clone(&doc),
        );
        let record = doc.record(1).expect("the record").id();
        let at = ORDERS.find("\"59.00\"").expect("the total") + 7;
        let write = summary.write.expect("the set writes");

        assert_eq!(
            write.writes,
            [Write {
                node: record,
                path: "$[1]".to_string(),
                record,
                was: None,
                values: 1,
                edits: vec![TextEdit {
                    range: at..at,
                    text: ", \"coupon\": \"X\"".to_string(),
                }],
            }]
        );
        assert_eq!(
            applied(ORDERS, &write),
            ORDERS.replace(
                "\"total\": \"59.00\"}",
                "\"total\": \"59.00\", \"coupon\": \"X\"}"
            )
        );
    }

    /// Each key of the path after the last one the file holds becomes a new
    /// record, one inside the next, in the record the path reaches. Fields whose
    /// paths share such keys share their records.
    #[test]
    fn a_set_creates_missing_parent_records() {
        assert_eq!(
            [
                set_applied("filter order_id == 10242\nset {customer.address.city = \"Oslo\"}"),
                set_applied("filter order_id == 10242\nset {meta.source.kind = \"web\"}"),
                set_applied(
                    "filter order_id == 10242\n\
                     set {meta.source.kind = \"web\", meta.source.id = 7, meta.at = 1}"
                ),
                set_applied("filter order_id == 10242\nset {x.a = 1, y = 2, x.b.c = 3}"),
            ],
            [
                ORDERS.replace(
                    "\"tier\": \"silver\"}",
                    "\"tier\": \"silver\", \"address\": {\"city\": \"Oslo\"}}"
                ),
                ORDERS.replace(
                    "\"total\": \"59.00\"}",
                    "\"total\": \"59.00\", \"meta\": {\"source\": {\"kind\": \"web\"}}}"
                ),
                ORDERS.replace(
                    "\"total\": \"59.00\"}",
                    "\"total\": \"59.00\", \
                     \"meta\": {\"source\": {\"kind\": \"web\", \"id\": 7}, \"at\": 1}}"
                ),
                ORDERS.replace(
                    "\"total\": \"59.00\"}",
                    "\"total\": \"59.00\", \"x\": {\"a\": 1, \"b\": {\"c\": 3}}, \"y\": 2}"
                ),
            ]
        );
    }

    /// A struct's name stands before its fields, as does each tag around the struct,
    /// so a new field goes inside them all. A tuple has no field to add one beside.
    #[test]
    fn a_set_adds_a_field_to_a_named_ron_struct() {
        let doc = |text: &str| ron::read("t.ron", Arc::from(text));
        let halves = "flatten q\nset many:true {p.b = q}";
        let tuple = "set {p.b = 2}";

        assert_eq!(
            [
                ron_applied("Theme(a: 1)", "set {b = 2, a = 3}"),
                ron_applied("(p: Some(Panel(a: 1)))", "set {p.b = 2}"),
            ],
            ["Theme(a: 3, b: 2)", "(p: Some(Panel(a: 1, b: 2)))"]
        );
        assert_eq!(
            [
                refused(halves, doc("(p: P(a: 1), q: [1, 2])")).message,
                refused(tuple, doc("(p: Drop(1, 2))")).message,
            ],
            [
                "two different writes hit $.p.b",
                "`p` holds a tagged, which has no field `b`",
            ]
        );
    }

    /// A Kit record is a map and a struct alike, and a Kit list a list and a tuple. The
    /// value that a write replaces tells the two apart. The last value of a map or of a
    /// list tells it for one more, but no part of a tuple tells it for another, and
    /// neither does another variant's payload. Where the file does not tell, a record is
    /// a map. `()` reads as a null, so no empty value is written that way.
    #[test]
    fn a_ron_record_and_a_ron_list_keep_the_form_of_the_file() {
        assert_eq!(
            [
                ron_applied(
                    "(a: P(x: 1), b: (1, 2), c: {Island: (x: 1)}, d: [(1, 2)])",
                    "set {a = {x = 2}, b = [3, 4], c = {Toast = {x = 2}}, d = [[1, 2], [3, 4]]}",
                ),
                ron_applied(
                    "(a: ((1, 2), [3]), b: P((1, 2)), c: P((1, 2)), d: P(Some((1, 2))), e: (x: 1))",
                    "set {a = [[5, 6], [7]], b = tag \"P\" [[3, 4]], c = tag \"Q\" [[3, 4]], \
                     d = tag \"P\" (tag \"Some\" [3, 4]), e = tag \"no name\" {x = 2}}",
                ),
                ron_applied(
                    "{Island: P(x: (y: 1))}",
                    "set {Toast = tag \"P\" {x = {y = 2}}}",
                ),
                ron_applied("{\"a\": None, \"b\": (y: 1)}", "set {c = {y = 2}}"),
                ron_applied(
                    "(a: ((1, 2)), b: (1, 2), c: (x: 1), d: (x: 1))",
                    "set {a = [[3, 4], [5, 6]], b = [], c = {}, d = {x = 2, `f g` = 1}, e.f = 2}",
                ),
            ],
            [
                "(a: (x: 2), b: (3, 4), c: {Toast: (x: 2)}, d: [(1, 2), (3, 4)])",
                "(a: ((5, 6), [7]), b: P((3, 4)), c: Q([3, 4]), d: P(Some((3, 4))), e: (x: 2))",
                "{Island: P(x: (y: 1)), Toast: P(x: (y: 2))}",
                "{\"a\": None, \"b\": (y: 1), \"c\": (y: 2)}",
                "(a: ((3, 4), [5, 6]), b: [], c: {}, d: {\"x\": 2, \"f g\": 1}, e: {\"f\": 2})",
            ]
        );
    }

    /// A value that is null or not there has no form, so the others at its place of the
    /// file's types tell it, and an empty map spells its first key as they do. They tell
    /// it for a record that several fields make as well.
    #[test]
    fn a_ron_value_has_the_form_of_the_others_of_its_type() {
        assert_eq!(
            [
                ron_applied(
                    "(rows: [(id: 1, a: Some((x: 1)), b: (1, [(2, 3)]), c: P(x: 1)), \
                     (id: 2, a: None)])",
                    "at rows\nfilter id == 2\n\
                     set {a = tag \"Some\" {x = 2}, b = [3, [[4, 5]]], c = {x = 6}}",
                ),
                ron_applied(
                    "(rows: [P(p: ((v: (1, 2)), (v: 1))), P(p: ((v: None), (v: 1)))])",
                    "at rows\nat p\nfilter v == null\nset {v = [3, 4]}",
                ),
                ron_applied(
                    "{\"a\": Drop((1, 2), [3]), \"b\": Blur(4)}",
                    "set {b = tag \"Drop\" [[5, 6], [7]], c = [8, [9]]}",
                ),
                ron_applied(
                    "{\"a\": {1: (x: 1)}, \"b\": {}, \"c\": {}}",
                    "set {b = {`2` = {x = 3}}, c.`4` = {x = 5}}",
                ),
                ron_applied(
                    "(rows: [(id: 1, m: 'a', p: (c: 'a', n: 1)), (id: 2, m: 'b')])",
                    "at rows\nfilter id == 2\nset {p.c = m, p.n = 2, p.c = \"b\"}",
                ),
            ],
            [
                "(rows: [(id: 1, a: Some((x: 1)), b: (1, [(2, 3)]), c: P(x: 1)), \
                 (id: 2, a: Some((x: 2)), b: (3, [(4, 5)]), c: (x: 6))])",
                "(rows: [P(p: ((v: (1, 2)), (v: 1))), P(p: ((v: (3, 4)), (v: 1)))])",
                "{\"a\": Drop((1, 2), [3]), \"b\": Drop((5, 6), [7]), \"c\": (8, [9])}",
                "{\"a\": {1: (x: 1)}, \"b\": {2: (x: 3)}, \"c\": {4: (x: 5)}}",
                "(rows: [(id: 1, m: 'a', p: (c: 'a', n: 1)), (id: 2, m: 'b', p: (c: 'b', n: 2))])",
            ]
        );
    }

    /// A loader can take several forms at one place, so the value there tells before the
    /// last of its map or its list, and that before the rest of the file.
    #[test]
    fn the_nearest_ron_value_tells_the_form_before_the_others() {
        assert_eq!(
            [
                ron_applied(
                    "{\"a\": {\"h\": [1], \"k\": (1)}, \"b\": {\"k\": (1)}, \"c\": {\"k\": [1]}}",
                    "set {a = {h = [2], k = [3], j = [4]}, b.j = [5]}",
                ),
                ron_applied(
                    "[[P([1]), P((1))], [P([1])]]",
                    "set {this = [[tag \"P\" [[2]], tag \"P\" [[3]], tag \"P\" [[4]]]]}",
                ),
                ron_applied("(a: {1: 1, \"k\": 1})", "set {a = {`1` = 2}}"),
            ],
            [
                "{\"a\": {\"h\": [2], \"k\": (3), \"j\": (4)}, \"b\": {\"k\": (1), \"j\": (5)}, \
                 \"c\": {\"k\": [1]}}",
                "[[P([2]), P((3)), P((4))]]",
                "(a: {1: 2})",
            ]
        );
    }

    /// RON writes a text as a string, a char, bytes, or a range, and a loader takes only
    /// the one of its type. The value there tells which, or else the others at its place.
    #[test]
    fn a_ron_string_takes_the_quotes_of_its_place() {
        assert_eq!(
            [
                ron_applied(
                    r#"(c: 'a', s: "x", b: b"y", r: r"\d")"#,
                    "set {c = s, s = r, b = s, r = c, n = b}",
                ),
                ron_applied(
                    "(rows: [(id: 1, k: 'a', v: Some('b'), t: ('c', \"d\")), (id: 2, v: None)])",
                    "at rows\nfilter id == 2\nset {v = tag \"Some\" \"'\", t = [\"e\", \"f\"], k = \"g\"}",
                ),
                ron_applied(
                    "(w: 0..5, u: 0.., t: .., s: \"1..\")",
                    "set {w = \"1..=3\", u = s, t = \"x\", s = w, v = w}",
                ),
                ron_applied("(b: b\"x\", r: b'a'..b'z')", "set {b = r, r = b}"),
                ron_applied(
                    "{\"k\": ['a'], \"l\": [\"b\"]}",
                    "set {k = [\"c\", \"\", \"de\"], m = [\"f\"]}",
                ),
            ],
            [
                r#"(c: 'x', s: r"\d", b: b"x", r: "a", n: b"y")"#,
                "(rows: [(id: 1, k: 'a', v: Some('b'), t: ('c', \"d\")), \
                 (id: 2, v: Some('\\''), t: ('e', \"f\"), k: 'g')])",
                "(w: 1..=3, u: 1.., t: \"x\", s: \"0..5\", v: 0..5)",
                "(b: b\"b'a'..b'z'\", r: \"x\")",
                "{\"k\": ['c', \"\", \"de\"], \"l\": [\"b\"], \"m\": [\"f\"]}",
            ]
        );
    }

    #[test]
    fn a_set_replaces_each_ron_literal_whole() {
        assert_eq!(
            ron_applied(
                r##"(a: b'x', b: b"x", c: br#"x"y"#, d: b'0'..=b'9', e: inff32)"##,
                "set {a = 1, b = 2, c = 3, d = 4, e = 5}",
            ),
            "(a: 1, b: 2, c: 3, d: 4, e: 5)"
        );
    }

    /// A path through a value that is no record is a type error that tells
    /// how far the path reached and what it found there.
    #[test]
    fn a_set_through_a_scalar_is_a_type_error() {
        for (doc, text, message) in [
            (
                ORDERS,
                "filter order_id == 10242\nset {status.code = 1}",
                "`status` holds a string, which has no field `code`",
            ),
            (
                ORDERS,
                "filter order_id == 10242\nset {customer.name.first = \"L\"}",
                "`customer.name` holds a string, which has no field `first`",
            ),
            (
                ORDERS,
                "filter order_id == 10242\nset {items.sku = \"x\"}",
                "`items` holds an array, which has no field `sku`",
            ),
            (
                ORDERS,
                "filter order_id == 10242\nselect {items.sku}\nset {items.qty = 1}",
                "`items` holds an array, which has no field `qty`",
            ),
            (
                ORDERS,
                "filter order_id == 10242\nderive {first = items[0]}\nset {items.qty = 1}",
                "`items` holds an array, which has no field `qty`",
            ),
            (
                "[1]",
                "set {a = 1}",
                "`this` holds a number, which has no field `a`",
            ),
        ] {
            assert_eq!(
                refused(text, json_doc(doc)),
                Diagnostic::new(Code::Type, last_line(text), message),
                "{text:?}"
            );
        }
    }

    /// The rows a `flatten` makes of a record share it, and each holds one element where
    /// the record has the list.
    #[test]
    fn a_set_after_flatten_writes_the_element() {
        let written = |sku: &str, set: &str| {
            set_applied(&format!(
                "flatten items\nfilter items.sku == \"{sku}\"\n{set}"
            ))
        };

        assert_eq!(
            [
                written("mug", "set many:true {items.qty = 9}"),
                written("lamp", "set {items.gift = true}"),
                written("lamp", "set {items = 1}"),
                written("lamp", "set {items.qty = 3, status = \"open\"}"),
            ],
            [
                ORDERS
                    .replace("\"mug\", \"qty\": 2", "\"mug\", \"qty\": 9")
                    .replace("\"mug\", \"qty\": 1", "\"mug\", \"qty\": 9"),
                ORDERS.replace(
                    "\"lamp\", \"qty\": 2",
                    "\"lamp\", \"qty\": 2, \"gift\": true"
                ),
                ORDERS.replace("[{\"sku\": \"lamp\", \"qty\": 2}]", "[1]"),
                ORDERS
                    .replace("\"lamp\", \"qty\": 2", "\"lamp\", \"qty\": 3")
                    .replace("\"refunded\"", "\"open\""),
            ],
        );
    }

    /// A step after the `flatten` can leave out fields of the element or flatten a list
    /// in it. Whatever is left of the element tells which one the row holds.
    #[test]
    fn a_set_after_a_rebuilt_element_still_writes_it() {
        const ITEMS: &str = r#"[{"items": [{"p": {"a": 1}}, {"p": {"a": 2}, "t": [3, 4]}]}]"#;

        assert_eq!(
            [
                set_applied(
                    "flatten items\n\
                     select !{items.sku}\n\
                     filter items.qty == 2 && order_id == 10241\n\
                     set {items.qty = 9}"
                ),
                json_applied(
                    ITEMS,
                    "flatten items\n\
                     select {items.t.x, items.p.a}\n\
                     filter items.p.a == 2\n\
                     set {items.t = 0}",
                ),
                json_applied(
                    ITEMS,
                    "flatten items\n\
                     flatten items.t\n\
                     filter items.t == 4\n\
                     set {items.t = 0, items.p = 1}",
                ),
                ron_applied(
                    "(l: [P(a: 1, b: 2), P(a: 3, b: 4)])",
                    "flatten l\nselect !{l.a}\nfilter l.b == 4\nset {l.a = 0, l.c = 5}",
                ),
            ],
            [
                &ORDERS.replace("\"mug\", \"qty\": 2", "\"mug\", \"qty\": 9"),
                r#"[{"items": [{"p": {"a": 1}}, {"p": {"a": 2}, "t": 0}]}]"#,
                r#"[{"items": [{"p": {"a": 1}}, {"p": 1, "t": [3, 0]}]}]"#,
                "(l: [P(a: 1, b: 2), P(a: 0, b: 4, c: 5)])",
            ],
        );
    }

    /// A `select` after the `flatten` only hides the element, so a `set` still writes the
    /// one that the row holds.
    #[test]
    fn a_set_after_a_hidden_element_writes_it() {
        let written = |steps: &str| {
            set_applied(&format!(
                "flatten items\nfilter items.sku == \"tee\"\n{steps}"
            ))
        };

        assert_eq!(
            [
                written("select {order_id}\nset {items = 1}"),
                written("select {order_id}\nset {items.qty = 9}"),
                written("select !{items}\nset {items.gift = true}"),
                written("derive {n = 1}\nselect {n}\nset {items.qty = n + 4}"),
            ],
            [
                ORDERS.replace("{\"sku\": \"tee\", \"qty\": 1}", "1"),
                ORDERS.replace("\"tee\", \"qty\": 1", "\"tee\", \"qty\": 9"),
                ORDERS.replace("\"tee\", \"qty\": 1", "\"tee\", \"qty\": 1, \"gift\": true"),
                ORDERS.replace("\"tee\", \"qty\": 1", "\"tee\", \"qty\": 5"),
            ],
        );
    }

    /// A copy of a list holds the very elements of the list. A `flatten` of the copy leaves
    /// the list whole in the row, and one of both can take two elements of it.
    #[test]
    fn a_set_beside_a_flattened_copy_writes_the_list_itself() {
        let lamp = |copy: &str| {
            set_applied(&format!(
                "filter order_id == 10242\n{copy}\nflatten t\nset {{items = 1}}"
            ))
        };
        let both = |flattens: &str| {
            set_applied(&format!(
                "derive {{t = items}}\n{flattens}\n\
                 filter t.sku == \"mug\" && items.sku == \"tee\"\n\
                 select {{order_id}}\n\
                 set {{items = 1}}"
            ))
        };

        let whole = ORDERS.replace("[{\"sku\": \"lamp\", \"qty\": 2}]", "1");
        let tee = ORDERS.replace("{\"sku\": \"tee\", \"qty\": 1}", "1");
        assert_eq!(
            [
                lamp("derive {t = items}"),
                lamp("select {t = items}"),
                both("flatten t\nflatten items"),
                both("flatten items\nflatten t"),
            ],
            [whole.clone(), whole, tee.clone(), tee],
        );
    }

    /// Two fields read over a list pair up once each is flattened, so a row can show the
    /// `sku` of one element beside the `qty` of another.
    #[test]
    fn a_set_writes_the_element_its_own_value_came_from() {
        assert_eq!(
            set_applied(
                "select {order_id, items.sku, items.qty}\n\
                 flatten items.sku\n\
                 flatten items.qty\n\
                 filter order_id == 10241 && items.sku == \"mug\" && items.qty == 1\n\
                 set {items.qty = 9}"
            ),
            ORDERS.replace("\"tee\", \"qty\": 1", "\"tee\", \"qty\": 9"),
        );
    }

    /// The `select` hides the `qty` of one element beside the `sku` of another.
    #[test]
    fn a_set_of_a_hidden_field_writes_the_element_it_came_from() {
        let written = |flattens: &str| {
            set_applied(&format!(
                "select {{order_id, items.sku, items.qty}}\n{flattens}\n\
                 filter order_id == 10241 && items.sku == \"mug\" && items.qty == 1\n\
                 select {{items.sku}}\n\
                 set {{items.qty = 9}}"
            ))
        };

        let tee = ORDERS.replace("\"tee\", \"qty\": 1", "\"tee\", \"qty\": 9");
        assert_eq!(
            [
                written("flatten items.sku\nflatten items.qty"),
                written("flatten items.qty\nflatten items.sku"),
            ],
            [tee.clone(), tee],
        );
    }

    /// The row has `d` of the first element and `a` of the second. A path into `a` writes
    /// the second, and a path beside both the one that was flattened first.
    #[test]
    fn a_set_beside_a_flattened_field_writes_the_nearest_element() {
        let written = |fields: &str| {
            json_applied(
                r#"[{"l": [{"d": {"c": 1}, "a": {"b": 2}}, {"d": {"c": 3}, "a": {"b": 4}}]}]"#,
                &format!(
                    "select {{l.d.c, l.a.b}}\n\
                     flatten l.d.c\n\
                     flatten l.a.b\n\
                     filter l.d.c == 1 && l.a.b == 4\n\
                     set {{{fields}}}"
                ),
            )
        };

        assert_eq!(
            [written("l.a.c = 5"), written("l.e = 5")],
            [
                r#"[{"l": [{"d": {"c": 1}, "a": {"b": 2}}, {"d": {"c": 3}, "a": {"b": 4, "c": 5}}]}]"#,
                r#"[{"l": [{"d": {"c": 1}, "a": {"b": 2}, "e": 5}, {"d": {"c": 3}, "a": {"b": 4}}]}]"#,
            ],
        );
    }

    /// Each record that an `at` reaches is whole again, whatever a `flatten` before it took.
    #[test]
    fn a_set_after_an_at_writes_the_whole_list() {
        assert_eq!(
            set_applied(
                "flatten items\n\
                 at $\n\
                 filter order_id == 10242\n\
                 set many:true {items = 1}"
            ),
            ORDERS.replace("[{\"sku\": \"lamp\", \"qty\": 2}]", "1"),
        );
    }

    /// Each `flatten` of a list of lists goes one list further in, and one that finds no
    /// list changes nothing.
    #[test]
    fn a_set_after_two_flattens_writes_the_one_value() {
        const NESTED: &str = r#"[{"m": [[1, 2], [3]]}]"#;

        assert_eq!(
            [
                json_applied(NESTED, "flatten m\nfilter m[0] == 3\nset {m = 0}"),
                json_applied(NESTED, "flatten m\nflatten m\nfilter m == 2\nset {m = 0}"),
                json_applied(
                    NESTED,
                    "flatten m\nflatten m\nflatten m\nfilter m == 2\nset {m = 0}",
                ),
                json_applied(
                    r#"[{"m": [[{"x": 1, "y": 2}], [{"x": 3, "y": 4}]]}]"#,
                    "flatten m\nflatten m\nselect !{m.x}\nfilter m.y == 4\nset {m.x = 0}",
                ),
            ],
            [
                r#"[{"m": [[1, 2], 0]}]"#,
                r#"[{"m": [[1, 0], [3]]}]"#,
                r#"[{"m": [[1, 0], [3]]}]"#,
                r#"[{"m": [[{"x": 1, "y": 2}], [{"x": 0, "y": 4}]]}]"#,
            ],
        );
    }

    /// A joined row holds the record and its element under the left side's name. The right
    /// side can have the name of the flattened list.
    #[test]
    fn a_set_after_flatten_and_a_one_match_join_writes_the_element() {
        let query = "from o = orders\n\
                     flatten items\n\
                     join one:true items = tiers (items.tier == o.customer.tier)\n\
                     filter o.items.sku == \"lamp\"\n\
                     set {o.items.qty = items.rate}";
        let (_, summary) = ran_in(query, &orders_and_tiers(TIERS));

        assert_eq!(
            applied(ORDERS, &summary.write.expect("the set writes")),
            ORDERS.replace("\"lamp\", \"qty\": 2", "\"lamp\", \"qty\": 3"),
        );
    }

    /// A write to a YAML alias's copy, to a value inside it, or of a new key
    /// of it is refused, since the text spells the value only at its anchor,
    /// which a write still reaches.
    #[test]
    fn a_set_through_an_alias_is_refused() {
        let text = "a: &x {c: 1}\nb: *x\n";
        let mut builder = DocBuilder::new("t.yaml", Arc::from(text));
        builder.set_format(Format::Yaml);
        let root = builder.open_record(None, 0);
        builder.mark_record(root);
        let anchored = builder.open_record(Some("a"), 6);
        builder.anchor(anchored, "x");
        builder.scalar(Some("c"), 10..11, Scalar::Int(1));
        builder.close(12);
        builder.alias(Some("b"), 16..18, "x");
        builder.close(text.len());
        let doc = builder.finish();
        let queries = ["set {b = 2}", "set {b.c = 2}", "set {b.d = 2}"];
        let (_, anchor) = ran("set {a.c = 2}", Arc::clone(&doc));

        assert_eq!(
            queries.map(|query| refused(query, Arc::clone(&doc))),
            queries.map(|query| Diagnostic::new(
                Code::Alias,
                last_line(query),
                "this value comes through `*x`, so edit the anchor"
            )),
        );
        assert_eq!(
            anchor.write.map(|write| applied(text, &write)),
            Some("a: &x {c: 2}\nb: *x\n".to_string()),
        );
    }

    /// A key that a YAML merge key brings in is one the mapping lacks, so a `set`
    /// of it adds a key that overrides the merged entry. A `set` to the value the
    /// entry has writes nothing, also beside a key that goes in.
    #[test]
    fn a_set_overrides_a_merged_entry() {
        let text = "x: &x\n  a: 1\nm:\n  <<: *x\n  b: 2\n";
        let mut builder = DocBuilder::new("t.yaml", Arc::from(text));
        builder.set_format(Format::Yaml);
        let root = builder.open_record(None, 0);
        builder.mark_record(root);
        let anchored = builder.open_record(Some("x"), 8);
        builder.anchor(anchored, "x");
        builder.key_span(8..9);
        builder.scalar(Some("a"), 11..12, Scalar::Int(1));
        builder.close(12);
        let mapping = builder.open_record(Some("m"), 18);
        builder.key_span(18..20);
        builder.merge(22..24, "x", &HashSet::from(["b"]));
        builder.key_span(27..28);
        builder.scalar(Some("b"), 30..31, Scalar::Int(2));
        builder.close(31);
        builder.close(31);
        let doc = builder.finish();

        let gained = |text: &str| {
            vec![Write {
                node: mapping,
                path: "$.m".to_string(),
                record: root,
                was: None,
                values: 1,
                edits: vec![TextEdit {
                    range: 31..31,
                    text: text.to_string(),
                }],
            }]
        };
        let writes = |query: &str| {
            let (_, summary) = ran(query, Arc::clone(&doc));
            summary.write.expect("the set writes").writes
        };
        assert_eq!(
            [
                "set {m.a = 6}",
                "set {m.a = 6, m.a = 6, x.a = 1}",
                "set {m.a = 1, m.c = 3}",
                "set {m.a = 1, m.b = 2}",
            ]
            .map(writes),
            [
                gained("\n  a: 6"),
                gained("\n  a: 6"),
                gained("\n  c: 3"),
                vec![],
            ],
        );

        let conflicts = ["set {m.a = 6, m.a = 7}", "set {m = 6, m.a = 6}"];
        assert_eq!(
            conflicts.map(|query| refused(query, Arc::clone(&doc))),
            conflicts.map(|query| Diagnostic::new(
                Code::Conflict,
                last_line(query),
                "two different writes hit $.m.a"
            )),
        );
    }

    /// A `set` over a YAML value with no text keeps the new one apart from the
    /// key. A block key that a `?` opens has no colon for a value to follow, so
    /// it takes none.
    #[test]
    fn a_yaml_key_with_no_value_takes_one_after_its_colon() {
        let key_alone = |text: &str, key: usize| {
            let end = text.trim_end().len();
            let mut builder = DocBuilder::new("t.yaml", Arc::from(text));
            builder.set_format(Format::Yaml);
            let root = builder.open_record(None, 0);
            builder.mark_record(root);
            builder.key_span(key..key + 1);
            builder.scalar(Some("b"), end..end, Scalar::Null);
            builder.close(end);
            if let Some(colon) = text.find(':') {
                builder.token(TokenKind::Punct, colon..colon + 1);
            }
            builder.finish()
        };
        let query = "set {b = 6}";
        let (_, summary) = ran(query, key_alone("b:\n", 0));

        assert_eq!(
            applied("b:\n", &summary.write.expect("the set writes")),
            "b: 6\n"
        );
        assert_eq!(
            refused(query, key_alone("? b\n", 2)),
            Diagnostic::new(
                Code::Unsupported,
                last_line(query),
                "the file has no `:` or `-` for this value to follow",
            ),
        );
    }

    /// The new keys of one record make one write of one edit.
    #[test]
    fn two_new_keys_of_one_record_share_an_edit() {
        let doc = json_doc(ORDERS);
        let (_, summary) = ran(
            "filter order_id == 10242\nset {coupon = \"X\", vip = true}",
            Arc::clone(&doc),
        );
        let record = doc.record(1).expect("the record").id();
        let at = ORDERS.find("\"59.00\"").expect("the total") + 7;

        assert_eq!(
            summary.write.expect("the set writes").writes,
            [Write {
                node: record,
                path: "$[1]".to_string(),
                record,
                was: None,
                values: 2,
                edits: vec![TextEdit {
                    range: at..at,
                    text: ", \"coupon\": \"X\", \"vip\": true".to_string(),
                }],
            }]
        );
    }

    /// A value written over counts once, and a record that gains keys counts each
    /// value the fields give it. A record given whole is one value.
    #[test]
    fn a_write_counts_the_values_it_gives() {
        let (_, summary) = ran(
            "filter order_id == 10242\n\
             set {status = \"paid\", vip = true, meta.source = \"web\", meta.at = 1, \
             size = {w = 1, h = 2, d = 3}}",
            json_doc(ORDERS),
        );
        let write = summary.write.expect("the set writes");
        let counts: Vec<(&str, usize)> = write
            .writes
            .iter()
            .map(|write| (write.path.as_str(), write.values))
            .collect();

        assert_eq!(counts, [("$[1].status", 1), ("$[1]", 4)]);
    }

    /// A value the reader left a gap for reads before a key added after it,
    /// whichever the `set` writes first.
    #[test]
    fn a_gap_value_reads_before_a_key_added_after_it() {
        let text = "[{ \"status\": }]";
        let edited = |query: &str| {
            let (_, summary) = ran(query, json_doc(text));
            applied(text, &summary.write.expect("the set writes"))
        };

        assert_eq!(
            [
                edited("set {vip = true, status = 1}"),
                edited("set {status = 1, vip = true}"),
            ],
            [
                "[{ \"status\": 1, \"vip\": true}]",
                "[{ \"status\": 1, \"vip\": true}]",
            ]
        );
    }

    /// A record's new keys take their place among the writes where its row
    /// reached the step, as a write of the record that gains them, from the
    /// record of the row.
    #[test]
    fn new_keys_keep_their_rows_place_among_the_writes() {
        let doc = json_doc(ORDERS);
        let (_, summary) = ran(
            "filter status == \"paid\"\nset many:true {customer.rush = true, coupon = \"Y\"}",
            Arc::clone(&doc),
        );
        let record = |index| doc.record(index).expect("the record");
        let field = |index, name| record(index).child(name).expect("the field").id();

        assert_eq!(
            summary
                .write
                .expect("the set writes")
                .writes
                .iter()
                .map(|write| (write.node, write.record))
                .collect::<Vec<_>>(),
            [
                (field(0, "customer"), record(0).id()),
                (field(0, "coupon"), record(0).id()),
                (field(2, "customer"), record(2).id()),
                (field(2, "coupon"), record(2).id()),
            ]
        );
    }

    /// The rows a `flatten` makes of one record write each of its fields once,
    /// and so does a `set` that holds a field twice.
    #[test]
    fn identical_writes_to_one_value_merge() {
        let shipped = "flatten items\nset many:true {status = \"shipped\"}";

        assert_eq!(
            [
                shipped,
                "filter order_id == 10241\nset {status = \"x\", status = \"x\"}",
                "filter order_id == 10241\nset {status = \"paid\", status = \"paid\"}",
                "flatten items\nset many:true {vip = true}",
                "flatten items\nset many:true {meta.source = \"web\", meta.at = 1}",
            ]
            .map(set_applied),
            [
                ORDERS
                    .replace("\"paid\"", "\"shipped\"")
                    .replace("\"refunded\"", "\"shipped\""),
                ORDERS.replacen("\"paid\"", "\"x\"", 1),
                ORDERS.to_string(),
                set_applied("set many:true {vip = true}"),
                set_applied("set many:true {meta.source = \"web\", meta.at = 1}"),
            ],
            "identical writes should merge into one"
        );
        assert_eq!(
            ran(shipped, json_doc(ORDERS))
                .1
                .write
                .map(|set| set.writes.len()),
            Some(3),
            "a parent field should take one write per parent"
        );
    }

    /// Two different writes of one value conflict even when one leaves it as it
    /// is or the value is a gap the reader filled, and so do a write of a record
    /// and one of a value inside it, a gap at the record's end included. A new
    /// key is a value of its record, in whichever order the writes come, also where
    /// several new keys lead to it. The error tells the path of the inner value.
    #[test]
    fn two_writes_to_one_value_conflict() {
        for (doc, text, path) in [
            (
                ORDERS,
                "flatten items\nset many:true {status = items.sku}",
                "$[0].status",
            ),
            (
                ORDERS,
                "flatten items\nset many:true {vip = items.qty}",
                "$[0].vip",
            ),
            (
                ORDERS,
                "filter order_id == 10242\nset {coupon = \"X\", coupon = \"Y\"}",
                "$[1].coupon",
            ),
            (
                ORDERS,
                "filter order_id == 10242\nset {`rush hour` = 1, `rush hour` = 2}",
                "$[1].`rush hour`",
            ),
            (
                ORDERS,
                "filter order_id == 10242\nset {customer.vip = true, customer = 1}",
                "$[1].customer.vip",
            ),
            (
                "[{\"a\": {\"b\": {\"c\": 1}}}]",
                "set {a = 1, a.b.d = 2}",
                "$[0].a.b.d",
            ),
            (
                ORDERS,
                "filter order_id == 10241\nset {status = \"paid\", status = \"x\"}",
                "$[0].status",
            ),
            ("[{\"a\": [1,2]}]", "set {a = a ++ [], a = 1}", "$[0].a"),
            (
                "[{\"a\": {\"b\": [1,2]}}]",
                "set {a.b = a.b ++ [], a = 1}",
                "$[0].a.b",
            ),
            (
                ORDERS,
                "filter order_id == 10241\nset {customer = 1, customer.tier = 2}",
                "$[0].customer.tier",
            ),
            (
                ORDERS,
                "filter order_id == 10241\nset {x.a = 1, x.a = 2}",
                "$[0].x.a",
            ),
            (
                ORDERS,
                "filter order_id == 10241\nset {x.a = 1, x = {a = 1}}",
                "$[0].x.a",
            ),
            (
                ORDERS,
                "filter order_id == 10241\nset {x = {a = 1}, x.a = 1}",
                "$[0].x.a",
            ),
            (
                ORDERS,
                "filter order_id == 10241\nset {x.a = 1, x.a.b = 2}",
                "$[0].x.a.b",
            ),
            (
                ORDERS,
                "filter order_id == 10241\nset {x.`b c`.d = 1, x.e = 2, x = 3}",
                "$[0].x.`b c`.d",
            ),
            (
                ORDERS,
                "filter order_id == 10241\nset {customer = 1, customer.x.y = 2}",
                "$[0].customer.x.y",
            ),
            (
                "[{\"status\": }]",
                "set {status = 1, status = 2}",
                "$[0].status",
            ),
            ("[{\"a\": {\"b\": ", "set {a = 1, a.b = 2}", "$[0].a.b"),
            (
                "[{\"a\": {\"b\": {\"c\": 1}}}]",
                "set {a.b.c = 2, a = 1}",
                "$[0].a.b.c",
            ),
        ] {
            assert_eq!(
                refused(text, json_doc(doc)),
                Diagnostic::new(
                    Code::Conflict,
                    last_line(text),
                    format!("two different writes hit {path}"),
                ),
                "{text:?}"
            );
        }
    }

    /// A row of a table a SQL engine holds is a write the engine does not
    /// make.
    #[test]
    fn a_set_refuses_a_write_the_engine_cannot_make() {
        let sql = "from t\nset many:true {name = \"x\"}";
        let (_, events) = over_canned(sql, two_rows(), Vec::new());
        let [Event::Error(sql_error)] = events.as_slice() else {
            panic!("{sql:?} sends {events:?}");
        };

        assert_eq!(
            sql_error,
            &Diagnostic::new(
                Code::Unsupported,
                last_line(sql),
                "`set` writes only a record read from a file",
            ),
        );
    }

    /// A set over a table file replaces the bytes of the cells it writes and
    /// no others, and a decimal keeps its scale.
    #[test]
    fn a_set_writes_two_cells_and_nothing_else() {
        let (_, summary) = ran(
            "filter order_id == 10244\nset {qty = 4, revenue = 96.00}",
            csv_doc(SALES),
        );

        assert_eq!(
            applied(SALES, &summary.write.expect("the set writes")),
            SALES.replace(
                "10244,2026-10-03,south,stoat tee,2,48.00,ada",
                "10244,2026-10-03,south,stoat tee,4,96.00,ada",
            ),
        );
    }

    /// A cell takes quotes only when its value holds the delimiter or a
    /// quote, a quote inside them doubles, and null writes an empty cell.
    #[test]
    fn a_cell_is_quoted_only_when_it_must_be() {
        let written = |set: &str| {
            let query = format!("filter order_id == 10244\n{set}");
            edit_texts(&query, &OneDoc(csv_doc(SALES)))
        };

        assert_eq!(
            [
                written("set {product = \"tee, large\"}"),
                written("set {product = \"say \\\"hi\\\"\"}"),
                written("set {rep = \"bo\"}"),
                written("set {rep = null}"),
            ],
            [["\"tee, large\""], ["\"say \"\"hi\"\"\""], ["bo"], [""],],
        );
    }

    /// A field the row has no cell for and a path of more than one key would
    /// add a column to the table, and `this` would write its whole row.
    #[test]
    fn a_set_of_an_unknown_column_is_refused() {
        for (set, message) in [
            ("set {color = \"red\"}", "`set` adds no column to a table"),
            ("set {qty.n = 1}", "`set` adds no column to a table"),
            (
                "set {this = 1}",
                "`set` writes a table's cells, not its rows",
            ),
        ] {
            let text = format!("filter order_id == 10244\n{set}");

            assert_eq!(
                refused(&text, csv_doc(SALES)),
                Diagnostic::new(Code::Unsupported, last_line(&text), message),
                "{set:?}"
            );
        }
    }

    /// A read that fails ends a `set` with the failure in place of a write.
    #[test]
    fn a_failed_read_ends_a_set_with_its_failure() {
        assert_eq!(
            only_error(
                "set many:true {name = \"x\"}",
                SqlError::Interrupted,
                vec![]
            ),
            Diagnostic::new(
                Code::Source,
                Span::new(0, 0),
                "db \u{203a} main.t: interrupted"
            ),
        );
    }

    #[test]
    fn a_set_before_another_step_is_refused() {
        let found = [
            "set {status = \"x\"}\ndelete",
            "set {status = \"x\"}\nset {total = 1}",
            "set {status = \"x\"}\ninto out",
        ]
        .map(|text| refused(text, json_doc(ORDERS)));
        let refusal = Diagnostic::new(
            Code::Unsupported,
            Span::new(0, 18),
            "the engine runs `set` only as a query's last step",
        );

        assert_eq!(found, [refusal.clone(), refusal.clone(), refusal]);
    }

    /// A query that ends in `into` a table sends the rows of the query
    /// without its last line, and its summary holds the write.
    #[test]
    fn an_into_previews_the_rows_it_would_write() {
        let (rows, summary) = ran("filter qty > 9\ninto mode:replace main.big", csv_doc(SALES));
        let (plain_rows, plain) = ran("filter qty > 9", csv_doc(SALES));

        assert_eq!(shown(&rows), shown(&plain_rows));
        assert_eq!(
            column(&rows, "order_id"),
            ["10245", "10246", "10247", "10250"]
        );
        assert_eq!(
            summary,
            Summary {
                step_counts: vec![Some(4), Some(4)],
                into: Some(PendingInto {
                    table: TableName {
                        schema: Some("main".into()),
                        name: "big".into(),
                    },
                    mode: IntoMode::Replace,
                    step: Span::new(15, 41),
                    select: None,
                }),
                ..plain
            },
        );
    }

    #[test]
    fn a_query_with_no_into_has_no_pending_write() {
        assert_eq!(ran("take 1", csv_doc(SALES)).1.into, None);
    }

    /// A query that ends in `into` a file sends the rows it would write, and its
    /// summary holds the text of the file in the format of its extension.
    #[test]
    fn an_into_a_file_previews_its_text() {
        let text = |target: &str| {
            let query = format!("filter qty > 9\nselect {{order_id, qty}}\ninto \"{target}\"");
            ran(&query, csv_doc(SALES))
                .1
                .output
                .map(|output| output.text())
        };

        assert_eq!(
            [text("big.csv"), text("big.json"), text("big.ndjson")],
            [
                "order_id,qty\n10245,10\n10246,11\n10247,10\n10250,11\n",
                "[\n  \
                   { \"order_id\": 10245, \"qty\": 10 },\n  \
                   { \"order_id\": 10246, \"qty\": 11 },\n  \
                   { \"order_id\": 10247, \"qty\": 10 },\n  \
                   { \"order_id\": 10250, \"qty\": 11 }\n]\n",
                "{ \"order_id\": 10245, \"qty\": 10 }\n\
                 { \"order_id\": 10246, \"qty\": 11 }\n\
                 { \"order_id\": 10247, \"qty\": 10 }\n\
                 { \"order_id\": 10250, \"qty\": 11 }\n",
            ]
            .map(|text| Some(text.to_string())),
        );
        assert_eq!(
            column(
                &ran("filter qty > 9\ninto \"big.csv\"", csv_doc(SALES)).0,
                "order_id"
            ),
            ["10245", "10246", "10247", "10250"],
            "the preview should send the rows it writes"
        );
        assert_eq!(
            ["take 1", "into out"].map(|query| ran(query, csv_doc(SALES)).1.output),
            [None, None],
            "a query with no into a file should write none"
        );
    }

    /// The file holds each row once, however the run splits them into batches, be
    /// it at 512 rows, at a tick, or after the event of a statement.
    #[test]
    fn a_file_takes_every_batch_once() {
        let text = |events: &[Event]| done(events).output.as_ref().map(|output| output.text());
        let ticked = events("filter n >= 1000\ninto \"n.ndjson\"", numbers(1600));
        let (_, pushed) = over_canned("into \"t.csv\"", two_rows(), vec![]);

        assert_eq!(
            outline(&ticked),
            ["rows 24", "rows 512", "rows 64", "done 600 of 1600"]
        );
        assert_eq!(
            text(&ticked),
            Some(
                (1000..1600)
                    .map(|n| format!("{{ \"n\": {n} }}\n"))
                    .collect()
            )
        );
        assert_eq!(
            outline(&pushed),
            ["pushed 1 whole", "rows 2", "done 2 of 2"]
        );
        assert_eq!(text(&pushed), Some("id,name\n1,a\n2,b\n".to_string()));
    }

    #[test]
    fn a_csv_target_takes_flat_records() {
        let refusal = |query: &str, text: &str| {
            let refused = refused(query, json_doc(text));
            (refused.code, refused.message)
        };

        assert_eq!(
            [
                refusal("select {order_id, items}\ninto \"x.csv\"", ORDERS),
                refusal("into \"x.csv\"", "[{\"a\": 1}, {\"b\": 2}]"),
                refusal("into \"x.csv\"", "[1]"),
                refusal("into \"x.csv\"", "[[1]]"),
            ],
            [
                "`items` holds an array, which a CSV cell cannot hold",
                "`b` is not a column of the first record",
                "row 1 holds a number, and a CSV row holds a record",
                "row 1 holds an array, and a CSV row holds a record",
            ]
            .map(|message| (Code::Shape, message.to_string())),
        );
    }

    /// A row that the file cannot hold ends the run in place of its batch, marked
    /// at the `into` and counted from the first row of the run.
    #[test]
    fn a_later_row_that_does_not_fit_ends_the_run() {
        let text = format!("[{}7]", "{\"n\": 1}, ".repeat(600));
        let query = "take 700\ninto \"x.csv\"";
        let events = events(query, json_doc(&text));
        let [Event::Rows(rows), Event::Error(refusal)] = events.as_slice() else {
            panic!("the run sends {:?}", outline(&events));
        };

        assert_eq!(
            (rows.len(), refusal),
            (
                512,
                &Diagnostic::new(
                    Code::Shape,
                    last_line(query),
                    "row 601 holds a number, and a CSV row holds a record"
                )
            ),
        );
    }

    #[test]
    fn nothing_is_read_before_the_first_pull_or_for_a_refused_plan() {
        drop(run(&unread(vec![take()]), RunOptions::default()));
        drop(run(
            &nested(unread(vec![take()]), vec![take()]),
            RunOptions::default(),
        ));

        assert_eq!(
            [
                unread(vec![take(), step(Op::Unsupported("delete"))]),
                unread(vec![step(Op::Group {
                    keys: vec![],
                    steps: vec![take(), step(Op::Unsupported("delete"))],
                    collisions: vec![],
                })]),
                nested(unread(vec![step(Op::Unsupported("delete"))]), vec![take()]),
            ]
            .map(|plan| outline(&run(&plan, RunOptions::default()).collect::<Vec<_>>())),
            [["error the engine does not run `delete` steps"]; 3],
        );
    }

    /// An `into` that a plan built by hand holds anywhere but its own last
    /// step is refused, and one that ends the plan reads nothing until the
    /// first pull.
    #[test]
    fn an_into_that_is_not_the_last_step_is_refused() {
        let into = || {
            step(Op::Into {
                sink: Sink::Table(TableName {
                    schema: None,
                    name: "out".into(),
                }),
                mode: IntoMode::Create,
                mode_at: None,
            })
        };

        drop(run(&unread(vec![take(), into()]), RunOptions::default()));

        assert_eq!(
            [
                unread(vec![into(), take()]),
                unread(vec![step(Op::Group {
                    keys: vec![],
                    steps: vec![into()],
                    collisions: vec![],
                })]),
                nested(unread(vec![into()]), vec![take()]),
                nested(unread(vec![into()]), vec![into()]),
            ]
            .map(|plan| outline(&run(&plan, RunOptions::default()).collect::<Vec<_>>())),
            [["error the engine runs `into` only as a query's last step"]; 4],
        );
    }

    /// A statement that runs no step leaves every step to the engine here,
    /// and its [`Event::Pushed`] goes out before the first batch, an empty
    /// one too. A query nested as the source sends none.
    #[test]
    fn a_sql_relation_reads_through_its_statement() {
        let limited = format!("{READ_T} LIMIT 2 OFFSET 0");
        let found = [
            "filter name ~= \"b\"",
            "filter name ~= \"z\"",
            "from (from t | take 2) | filter name == \"b\"",
        ]
        .map(|text| read_through(text, two_rows(), vec![]));

        assert_eq!(
            found,
            [
                [
                    vec![READ_T],
                    vec!["pushed 0", "rows 1", "done 1 of 2"],
                    vec!["- {id = 2, name = b}"],
                ],
                [vec![READ_T], vec!["pushed 0", "done 0 of 2"], vec![]],
                [
                    vec![limited.as_str()],
                    vec!["rows 1", "done 1 of 2"],
                    vec!["- {id = 2, name = b}"],
                ],
            ],
        );
    }

    /// `take 2..3` asks the engine for the second and third rows. A second
    /// `take` runs here over the rows the first one's statement gave.
    #[test]
    fn a_take_over_a_sql_table_needs_a_sort_before_a_mutation() {
        let t: Arc<dyn Relation> = canned(two_rows());
        let catalog = Named(vec![("t", t)]);
        let codes = |text: &str| -> Vec<Code> {
            plan::plan(&parser::parse(text).node, &catalog)
                .err()
                .into_iter()
                .flatten()
                .map(|diagnostic| diagnostic.code)
                .collect()
        };

        assert_eq!(
            [
                "take 1\nset {name = \"x\"}",
                "sort {id}\ntake 1\nset {name = \"x\"}",
            ]
            .map(codes),
            [vec![Code::UnorderedTake], vec![]],
        );
    }

    #[test]
    fn take_compiles_to_limit_and_offset() {
        let ranged = format!("{READ_T} LIMIT 2 OFFSET 1");
        let twice = format!("{READ_T} LIMIT 2 OFFSET 0");
        let found =
            ["take 2..3", "take 2\ntake 1"].map(|text| read_through(text, two_rows(), vec![]));
        let (_, events) = over_canned("take 2..3", two_rows(), vec![]);
        let Some(Event::Pushed(pushed)) = events.first() else {
            panic!("no statement is sent first: {events:?}");
        };
        let typed = |name: &str, ty: &str| (vec![Arc::from(name)], ty.to_string());

        assert_eq!(
            found,
            [
                [
                    vec![ranged.as_str()],
                    vec!["pushed 1 whole", "rows 2", "done 2 of 2"],
                    vec!["- {id = 1, name = a}", "- {id = 2, name = b}"],
                ],
                [
                    vec![twice.as_str()],
                    vec!["pushed 1", "rows 1", "done 1 of 1"],
                    vec!["- {id = 1, name = a}"],
                ],
            ],
        );
        assert_eq!(
            pushed,
            &Pushed {
                sql: ranged,
                steps: 1,
                whole: true,
                types: vec![typed("id", "INTEGER"), typed("name", "VARCHAR")],
            },
        );
    }

    /// A query the engine runs whole, its `into` among the steps it ran,
    /// carries the statement that makes its result a table.
    #[test]
    fn a_pushed_into_carries_the_statement_that_makes_the_table() {
        let limited = format!("{READ_T} LIMIT 1 OFFSET 0");
        let (asked, events) = over_canned("take 1\ninto out", two_rows(), vec![]);

        assert_eq!(asked, [limited.as_str()]);
        assert_eq!(
            outline(&events),
            ["pushed 2 whole", "rows 2", "done 2 of 2"]
        );
        assert_eq!(
            written(&events),
            Some(PendingInto {
                table: TableName {
                    schema: None,
                    name: "out".into(),
                },
                mode: IntoMode::Create,
                step: Span::new(7, 15),
                select: Some(IntoSelect {
                    database: "db".into(),
                    sql: format!("SELECT c0 AS \"id\", c1 AS \"name\" FROM ({limited}) AS q"),
                }),
            }),
        );
    }

    /// A query whose first step the engine does not run has no statement
    /// that makes its result, and its rows come through the steps run here.
    #[test]
    fn a_partly_pushed_into_has_no_statement() {
        let (asked, events) = over_canned("flatten name\ninto out", two_rows(), vec![]);

        assert_eq!(asked, [READ_T]);
        assert_eq!(outline(&events), ["pushed 0", "rows 2", "done 2 of 2"]);
        assert_eq!(
            written(&events),
            Some(PendingInto {
                table: TableName {
                    schema: None,
                    name: "out".into(),
                },
                mode: IntoMode::Create,
                step: Span::new(13, 21),
                select: None,
            }),
        );
    }

    /// A statement that fails is the run's only event. When the right side of
    /// a join fails after it, the first failure is the one the run reports.
    #[test]
    fn a_failed_statement_is_the_runs_only_event() {
        let failed = |reason: &str| SqlError::Failed(reason.to_string());
        let right: Arc<dyn Relation> = canned(Err(failed("Binder Error: y")));
        let expected = Diagnostic {
            code: Code::Source,
            span: Span::new(0, 0),
            message: "db \u{203a} main.t: Binder Error: x".to_string(),
            fix: None,
        };

        assert_eq!(
            vec![
                only_error("", failed("Binder Error: x"), vec![]),
                only_error(
                    "from t | join side:right u (==id)",
                    failed("Binder Error: x"),
                    vec![("u", right)],
                ),
            ],
            vec![expected; 2],
        );
    }

    #[test]
    fn an_interrupted_statement_reads_as_interrupted() {
        assert_eq!(
            only_error("", SqlError::Interrupted, vec![]),
            Diagnostic::new(
                Code::Source,
                Span::new(0, 0),
                "db \u{203a} main.t: interrupted"
            ),
        );
    }

    /// An aggregate makes its row of no input at all, which the failed read
    /// ends the run ahead of.
    #[test]
    fn an_aggregate_over_a_failed_read_sends_no_row() {
        assert_eq!(
            only_error("aggregate {n = count this}", SqlError::Interrupted, vec![]),
            Diagnostic::new(
                Code::Source,
                Span::new(0, 0),
                "db \u{203a} main.t: interrupted"
            ),
        );
    }

    /// The right side of a join reads through a statement of no step, and the
    /// run sends no [`Event::Pushed`], since its own source is a file. The
    /// right side's rows are no part of the scan.
    #[test]
    fn a_join_reads_a_sql_right_side_through_its_statement() {
        let sales: Arc<dyn Relation> = Arc::new(DocRelation(csv_doc("id,qty\n2,5\n1,7\n3,9\n")));
        let text = "from s = sales | join t (s.id == t.id) | select {s.qty, t.name}";

        assert_eq!(
            read_through(text, two_rows(), vec![("sales", sales)]),
            [
                vec![READ_T],
                vec!["rows 2", "done 2 of 3"],
                vec![
                    "- {s = {qty = 5}, t = {name = b}}",
                    "- {s = {qty = 7}, t = {name = a}}",
                ],
            ],
        );
    }
}
