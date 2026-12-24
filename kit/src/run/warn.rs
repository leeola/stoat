use super::Rows;
use crate::{
    diag::{Code, Diagnostic},
    edit,
    plan::{
        Bounds, Expr, Field, JoinCond, Op, PathExpr, Plan, PlanSource, PlanStep, Root, SegKind,
    },
    shape,
    source::Relation,
    span::Span,
};
use std::{cell::Cell, iter, mem, rc::Rc, sync::Arc, time::Duration};

/// The most records a source holds before a descent through all of them is
/// worth a warning.
const SIZABLE_RECORDS: u64 = 100_000;

/// The most bytes of text a source holds before a descent through all of it is
/// worth a warning, however few records hold them.
const SIZABLE_BYTES: u64 = 50_000_000;

/// The option that the fix of an unbounded `**` adds.
const BOUND: &str = "depth:1..3";

/// The time that a step takes before it is worth a warning.
const SLOW: Duration = Duration::from_secs(1);

/// The names that lead from a row to the whole record of the source that it
/// holds, or `None` once the rows hold parts of records, or few of them.
///
/// A row of the source is such a record itself, so no name leads to it. A `join`
/// puts it under the name of its left side.
type Whole = Option<Vec<Arc<str>>>;

/// The time that a run spends in each stage of its own plan's pipeline.
///
/// A stage pulls its rows through the stages before it, so its time holds theirs.
/// What a step takes itself is its stage's time less that of the stage before.
pub(super) struct Times {
    clock: fn() -> Duration,
    source: Rc<Cell<Duration>>,
    /// The span, the keyword and the time of the stage of each step that runs
    /// here, in step order.
    steps: Vec<(Span, &'static str, Rc<Cell<Duration>>)>,
    /// The time inside the run, which holds that of every stage and leaves out
    /// what its caller does between two events.
    run: Rc<Cell<Duration>>,
}

impl Times {
    pub(super) fn new(clock: fn() -> Duration) -> Times {
        Times {
            clock,
            source: Rc::default(),
            steps: Vec::new(),
            run: Rc::default(),
        }
    }

    /// `rows`, which the source gives, counting the time of each pull.
    pub(super) fn source<'a>(&self, rows: Rows<'a>) -> Rows<'a> {
        timed(rows, self.clock, Rc::clone(&self.source))
    }

    /// `rows`, which the stage of `step` gives, counting the time of each pull.
    pub(super) fn stage<'a>(&mut self, step: &PlanStep, rows: Rows<'a>) -> Rows<'a> {
        let spent = Rc::default();
        self.steps
            .push((step.span, keyword(&step.op), Rc::clone(&spent)));
        timed(rows, self.clock, spent)
    }

    /// Counts the run itself as the stage of `step`, the `set` that ends its plan.
    ///
    /// The run gathers the rows that reach a `set` and makes its edits, so the time
    /// that the stages leave of the run's is the time of the `set`.
    pub(super) fn set(&mut self, step: Span) {
        self.steps.push((step, "set", Rc::clone(&self.run)));
    }

    /// What `pull` answers, counting the time it takes as the run's.
    pub(super) fn run<T>(&self, pull: impl FnOnce() -> T) -> T {
        time(self.clock, &self.run, pull)
    }

    /// The [`slow_step`] of the run, once it has ended.
    pub(super) fn warning(&self) -> Option<Diagnostic> {
        let mut before = self.source.get();
        let steps: Vec<_> = self
            .steps
            .iter()
            .map(|(span, keyword, spent)| {
                let spent = spent.get();
                let took = spent.saturating_sub(mem::replace(&mut before, spent));
                (*span, *keyword, took)
            })
            .collect();
        slow_step(self.run.get(), &steps)
    }
}

/// The `W-descent-scan` at the first step of `plan` with a `**` that reads the
/// whole source, when that source is sizable.
///
/// Such a `**` visits every value of every record, so over a sizable source the
/// run can read for long before its first row. A `depth:` bound, a `filter`, a
/// `take` of few records, and a field ahead of the `**` each leave it a part of
/// the source, and a step that is slow all the same gets a [`slow_step`].
///
/// An `at` step takes the bound as an option, which the fix writes. An
/// expression takes none, so a `**` in one has a fix with no edit.
///
/// It asks the source for its count and its size alone, and reads no row. The
/// right side of a join and a query after `in` read sources of their own, which
/// are not searched.
pub(super) fn descent(plan: &Plan) -> Option<Diagnostic> {
    let size = sizable(plan.relation().as_ref())?;
    let (step, is_at) = first_unbounded(plan, &mut Some(Vec::new()))?;

    let message = format!("unbounded ** reads every level of {size}");
    let edit = is_at.then(|| edit::insert(step.start as usize + "at".len(), format!(" {BOUND}")));
    Some(Diagnostic::new(Code::DescentScan, step, message).with_fix(format!("add {BOUND}"), edit))
}

/// How much `relation` holds, in the words of a warning, or `None` when it is
/// not sizable.
///
/// Its count of records decides first. The size of its text decides for a
/// source of few large records, and for one that knows no count without a scan.
fn sizable(relation: &dyn Relation) -> Option<String> {
    let records = relation.count().filter(|&count| count > SIZABLE_RECORDS);
    let bytes = relation.bytes().filter(|&bytes| bytes > SIZABLE_BYTES);
    records
        .map(|count| format!("{} records", shape::thousands(count)))
        .or_else(|| bytes.map(|bytes| format!("{} MB of text", bytes / 1_000_000)))
}

/// The first step whose `**` reads the whole source of `plan`, as [`unbounded`]
/// gives it, a nested source's steps before the plan's own.
///
/// `whole` leads to the records in the rows of the source, and then in those of
/// `plan`.
fn first_unbounded(plan: &Plan, whole: &mut Whole) -> Option<(Span, bool)> {
    let nested = match &plan.source {
        PlanSource::Plan(inner) => first_unbounded(inner, whole),
        PlanSource::Relation(_) => None,
    };
    nested.or_else(|| unbounded(&plan.steps, false, whole))
}

/// The span of the first of `steps` with a `**` that no `depth:` bounds and that
/// reads whole records of the source, and whether that step is an `at`.
///
/// `whole` leads to the records in the rows that reach the steps, and then in the
/// rows that the steps give. The steps inside a `group` count, each by its own
/// span, and `grouped` says that `steps` are such steps.
fn unbounded(steps: &[PlanStep], grouped: bool, whole: &mut Whole) -> Option<(Span, bool)> {
    for step in steps {
        let found = match &step.op {
            Op::At { path, bounds } => {
                let open = bounds.depth.1 == Bounds::UNBOUNDED.depth.1;
                (open && path_descends(path, whole)).then_some((step.span, true))
            },
            Op::Group { keys, steps } if !fields_descend(keys, whole) => {
                unbounded(steps, true, whole)
            },
            op => op_descends(op, whole).then_some((step.span, false)),
        };
        if found.is_some() {
            return found;
        }

        follow(whole, &step.op, grouped);
    }
    None
}

/// Moves `whole` from the rows that reach `op` to the rows that it gives.
///
/// A `take` in a `group` keeps rows of each group, and there can be as many
/// groups as records, so it leaves `whole` as it is. An `at` below a field gives
/// parts of records, and `@parent` is not followed back to the whole ones.
fn follow(whole: &mut Whole, op: &Op, grouped: bool) {
    match op {
        Op::Filter(_) => *whole = None,
        Op::Take { skip, count } if !grouped && skip + count <= SIZABLE_RECORDS => *whole = None,
        Op::At { path, .. } => *whole = reads_whole(path, whole).then(Vec::new),
        Op::Join { left, .. } => *whole = joined(left, whole),
        _ => {},
    }
}

/// The names that lead to a record at `whole` once it stands under `left`, the
/// name of a join's left side.
fn joined(left: &Arc<str>, whole: &Whole) -> Whole {
    let names = whole.as_ref()?;
    Some(iter::once(left).chain(names).cloned().collect())
}

/// Whether [`path_descends`] holds for a path that `op` itself reads, the steps
/// inside a `group` left out.
fn op_descends(op: &Op, whole: &Whole) -> bool {
    match op {
        Op::At { path, .. } => path_descends(path, whole),
        Op::Filter(clauses) => clauses.iter().any(|clause| descends(&clause.expr, whole)),
        Op::Sort(keys) => keys.iter().any(|key| descends(&key.expr, whole)),
        Op::Select(fields)
        | Op::Derive(fields)
        | Op::Aggregate(fields)
        | Op::Distinct(fields)
        | Op::Group { keys: fields, .. } => fields_descend(fields, whole),
        Op::Set { fields, .. } => fields.iter().any(|field| descends(&field.expr, whole)),
        Op::Join { left, on, .. } => match on {
            JoinCond::Keys(keys) => keys
                .iter()
                .any(|(left, right)| descends(left, whole) || descends(right, whole)),
            JoinCond::Expr(cond) => descends(cond, &joined(left, whole)),
        },
        Op::Take { .. }
        | Op::Exclude(_)
        | Op::Flatten(_)
        | Op::Into { .. }
        | Op::Unsupported(_) => false,
    }
}

fn fields_descend(fields: &[Field], whole: &Whole) -> bool {
    fields.iter().any(|field| descends(&field.expr, whole))
}

/// Whether [`path_descends`] holds for a path in `expr`, where nothing bounds a
/// `**`.
fn descends(expr: &Expr, whole: &Whole) -> bool {
    match expr {
        Expr::Const(_) => false,
        Expr::Path(path) => path_descends(path, whole),
        Expr::Call { args, .. } | Expr::List(args) | Expr::Format(args) => {
            args.iter().any(|arg| descends(arg, whole))
        },
        Expr::Aggregate { arg: inner, .. }
        | Expr::Lambda(inner)
        | Expr::Not(inner)
        | Expr::Neg(inner)
        | Expr::Member { value: inner, .. }
        | Expr::Match { subject: inner, .. } => descends(inner, whole),
        Expr::Binary {
            left: first,
            right: second,
            ..
        }
        | Expr::Range {
            low: first,
            high: second,
        } => descends(first, whole) || descends(second, whole),
        Expr::Record(fields) | Expr::Nested(fields) => fields_descend(fields, whole),
        Expr::Case(arms) => arms
            .iter()
            .any(|(when, then)| descends(when, whole) || descends(then, whole)),
    }
}

/// Whether `path` holds a `**` that reads whole records of the source, which
/// `whole` leads to.
fn path_descends(path: &PathExpr, whole: &Whole) -> bool {
    path.segments.iter().any(|segment| segment.descent) && reads_whole(path, whole)
}

/// Whether the value that `path` reads ahead of its first `**` is a whole record of
/// the source, or holds one, when `whole` leads to the records in the rows.
///
/// A field that does not lead to the record picks a part of it, and so does an
/// index. After a join, a path that starts with no side's name starts below one.
///
/// A path from `$` starts at the root of the document, whatever rows reach its
/// step. A lambda's parameter is an item of a list, which counts as a part of a
/// record.
fn reads_whole(path: &PathExpr, whole: &Whole) -> bool {
    let mut names = match (&path.root, whole.as_deref()) {
        (Root::Document, _) => [].iter(),
        (Root::Param(_), _) | (_, None) => return false,
        (Root::Sides { .. }, Some([_, names @ ..])) => names.iter(),
        (_, Some(names)) => names.iter(),
    };

    path.segments
        .iter()
        .take_while(|segment| !segment.descent)
        .all(|segment| match &segment.kind {
            SegKind::Field(name) => names.next() == Some(name),
            SegKind::Index(_) => false,
            SegKind::Spread | SegKind::Wildcard | SegKind::Meta(_) => true,
        })
}

/// The `W-slow-step` at the one of `steps` that took over a second and over half of
/// `run`, the time of the whole run.
///
/// Each of `steps` has its span, its keyword and the time that it took itself.
fn slow_step(run: Duration, steps: &[(Span, &'static str, Duration)]) -> Option<Diagnostic> {
    let &(span, keyword, took) = steps
        .iter()
        .find(|(_, _, took)| *took > SLOW && *took * 2 > run)?;

    let share = (took.as_nanos() * 100).checked_div(run.as_nanos())?;
    let message = format!("{keyword} took {share}% of {:.1} s", run.as_secs_f64());
    Some(Diagnostic::new(Code::SlowStep, span, message))
}

/// The keyword that a step of `op` starts with.
fn keyword(op: &Op) -> &'static str {
    match op {
        Op::At { .. } => "at",
        Op::Filter(_) => "filter",
        Op::Sort(_) => "sort",
        Op::Take { .. } => "take",
        Op::Select(_) | Op::Exclude(_) => "select",
        Op::Derive(_) => "derive",
        Op::Flatten(_) => "flatten",
        Op::Group { .. } => "group",
        Op::Aggregate(_) => "aggregate",
        Op::Distinct(_) => "distinct",
        Op::Join { .. } => "join",
        Op::Set { .. } => "set",
        Op::Into { .. } => "into",
        Op::Unsupported(keyword) => keyword,
    }
}

/// `rows`, adding the time that each pull of them takes to `spent`.
fn timed<'a>(mut rows: Rows<'a>, clock: fn() -> Duration, spent: Rc<Cell<Duration>>) -> Rows<'a> {
    Box::new(iter::from_fn(move || time(clock, &spent, || rows.next())))
}

/// What `f` gives, adding the time that it takes to `spent`.
fn time<T>(clock: fn() -> Duration, spent: &Cell<Duration>, f: impl FnOnce() -> T) -> T {
    let start = clock();
    let given = f();
    spent.set(spent.get() + clock().saturating_sub(start));
    given
}

#[cfg(test)]
mod tests {
    use super::{keyword, slow_step};
    use crate::{
        diag::{Code, Diagnostic},
        edit::TextEdit,
        plan,
        run::{self, Event, RunOptions},
        source::{Catalog, Relation, Row, SourceError, SourceName, SourceOption},
        span::Span,
        syntax::parser,
    };
    use std::{iter, sync::Arc, time::Duration};

    /// A source that says it holds this much and has no row, and a catalog that
    /// answers it for every name.
    #[derive(Clone, Copy)]
    struct OfSize {
        records: Option<u64>,
        bytes: Option<u64>,
    }

    impl Relation for OfSize {
        fn name(&self) -> &str {
            "big"
        }

        fn count(&self) -> Option<u64> {
            self.records
        }

        fn scan(self: Arc<Self>) -> Box<dyn Iterator<Item = Row> + Send> {
            Box::new(iter::empty())
        }

        fn bytes(&self) -> Option<u64> {
            self.bytes
        }
    }

    impl Catalog for OfSize {
        fn implied(&self) -> Option<Arc<dyn Relation>> {
            Some(Arc::new(*self))
        }

        fn resolve(
            &self,
            _: SourceName<'_>,
            _: &[SourceOption],
        ) -> Result<Arc<dyn Relation>, SourceError> {
            Ok(Arc::new(*self))
        }
    }

    const MANY: OfSize = OfSize {
        records: Some(200_000),
        bytes: None,
    };

    /// The events of `query` run over `source`.
    fn events(query: &str, source: OfSize) -> Vec<Event> {
        let parse = parser::parse(query);
        assert_eq!(parse.diagnostics, [], "{query:?} should parse");
        let plan = plan::plan(&parse.node, &source).expect("the query plans");
        run::run(&plan, RunOptions::default()).collect()
    }

    #[test]
    fn an_unbounded_descent_over_a_sizable_source_warns() {
        let warned = |(query, records, bytes)| {
            let events = events(query, OfSize { records, bytes });
            let Some(Event::Warning(warning)) = events.first() else {
                return None;
            };
            let fix = warning.fix.clone().expect("a descent has a fix");
            Some((warning.message.clone(), fix.label, fix.edit))
        };
        let expected = |size: &str, bound_at: Option<usize>| {
            let edit = bound_at.map(|at| TextEdit {
                range: at..at,
                text: " depth:1..3".to_string(),
            });
            Some((
                format!("unbounded ** reads every level of {size}"),
                "add depth:1..3".to_string(),
                edit,
            ))
        };

        assert_eq!(
            [
                ("at **.sku", Some(200_000), None),
                ("filter any **.qty (q -> q > 1)", None, Some(60_000_000)),
                ("at depth:1..3 **.sku", Some(200_000), None),
                ("at **.sku", Some(100_000), Some(50_000_000)),
                ("at **.sku", Some(30_000), Some(60_000_000)),
                ("group {id} (at **.sku)", Some(200_000), None),
            ]
            .map(warned),
            [
                expected("200,000 records", Some(2)),
                expected("60 MB of text", None),
                None,
                None,
                expected("60 MB of text", Some(2)),
                expected("200,000 records", Some(14)),
            ],
        );
    }

    /// The text that the warning of `query` marks.
    fn marked(query: &str) -> Option<&str> {
        events(query, MANY)
            .into_iter()
            .find_map(|event| match event {
                Event::Warning(warning) => Some(&query[warning.span.range()]),
                _ => None,
            })
    }

    /// The `take` ends past the count that makes a source sizable, so the step
    /// behind it still reads the source whole.
    #[test]
    fn a_descent_is_found_wherever_it_stands_in_a_step() {
        for step in [
            "at **.sku",
            "at nested:false **.sku",
            "filter id > 1 && exists **.sku",
            "sort {id, -len **.sku}",
            "select {n = len **.sku}",
            "derive {n = len **.sku}",
            "distinct {n = len **.sku}",
            "aggregate {n = max (len **.sku)}",
            "group {n = len **.sku} (take 1)",
            "set {n = len **.sku}",
            "join r = big (==**.sku)",
            "join r = big (left.**.sku == r.id)",
            "join r = big (left.id == r.**.sku)",
            "join r = big (big.id == r.id || exists **.sku)",
            "derive {n = any **.sku (s -> s == 1)}",
            "derive {n = any items (i -> exists **.sku)}",
            "derive {n = !(exists **.sku)}",
            "derive {n = -(len **.sku)}",
            "derive {n = 1 + len **.sku}",
            "derive {n = len **.sku + 1}",
            "filter id in [1, len **.sku]",
            "filter (len **.sku) in (from big | select {id})",
            "derive {n = f\"{len **.sku}\" ~= \"x\"}",
            "derive {n = {m = len **.sku}}",
            "derive {n = case [exists **.sku => 1, true => 2]}",
            "derive {n = case [id == 1 => len **.sku, true => 2]}",
        ] {
            assert_eq!(marked(&format!("take 100001\n{step}")), Some(step));
        }
    }

    #[test]
    fn a_descent_into_a_part_of_the_source_gives_no_warning() {
        for query in [
            "filter tier == \"gold\"\nat **.sku",
            "filter tier == \"gold\"\nsort {id}\nderive {n = len **.sku}",
            "take 100000\nat **.sku",
            "take 99991..100000\nat **.sku",
            "at items.**.sku",
            "at items\nat **.sku",
            "filter exists items[*].**.sku",
            "filter exists $[0].**.sku",
            "derive {n = any items (i -> exists i.**.sku)}",
            "join r = big (==id)\nfilter exists items.**.sku",
            "join r = big (==id)\nat left.items.**.sku",
            "join r = big (==id)\nat $.left.**.sku",
            "let gold = (from big | filter tier == \"gold\")\nfrom gold\nat **.sku",
            "from (from big | take 10)\nat **.sku",
            "filter tier == \"gold\"\ngroup {n = len **.sku} (take 1)",
            "group {tier} (filter total > 5 | at **.sku)",
            "group {tier} (filter total > 5)\nat **.sku",
        ] {
            assert_eq!(marked(query), None, "{query:?} should give no warning");
        }
    }

    /// A `take` in a `group` keeps rows of each group, and there can be as many
    /// groups as records. A path from `$` starts at the root of the document,
    /// whatever rows reach its step.
    #[test]
    fn a_descent_that_no_step_narrows_is_marked() {
        assert_eq!(
            [
                "take 99991..100001\nat **.sku",
                "group {tier} (take 1)\nat **.sku",
                "select {id, items}\nat **.sku",
                "flatten items\nsort {len @parent.**.sku}",
                "at $[*].**.sku",
                "at this.*.**.sku",
                "filter tier == \"gold\"\nat $.**.sku",
                "filter tier == \"gold\"\nat $\nat **.sku",
                "at **.sku\nfilter total > 5",
            ]
            .map(marked),
            [
                Some("at **.sku"),
                Some("at **.sku"),
                Some("at **.sku"),
                Some("sort {len @parent.**.sku}"),
                Some("at $[*].**.sku"),
                Some("at this.*.**.sku"),
                Some("at $.**.sku"),
                Some("at **.sku"),
                Some("at **.sku"),
            ],
        );
    }

    /// The left side's name leads to the same record that the row was before the
    /// join. A path with no side's name reads below the left side too.
    #[test]
    fn a_descent_below_the_left_side_of_a_join_is_marked() {
        assert_eq!(
            [
                "join r = big (left.id < r.id && exists left.**.sku)",
                "join r = big (==id)\nat left.**.sku",
                "join r = big (==id)\nat left\nat **.sku",
                "from big\njoin r = small (==id)\njoin s = other (left.big.**.sku == s.id)",
                "from big\njoin r = small (==id)\njoin s = other (==id)\nat left.big.**.sku",
                "from big\njoin r = small (==id)\njoin s = other (==id)\nfilter exists big.**.sku",
                "let pairs = (from big | join r = small (==id))\nfrom pairs\nat big.**.sku",
            ]
            .map(marked),
            [
                Some("join r = big (left.id < r.id && exists left.**.sku)"),
                Some("at left.**.sku"),
                Some("at **.sku"),
                Some("join s = other (left.big.**.sku == s.id)"),
                Some("at left.big.**.sku"),
                Some("filter exists big.**.sku"),
                Some("at big.**.sku"),
            ],
        );
    }

    /// A nested source runs before the steps that read it. A join's right side and
    /// a query after `in` read sources of their own.
    #[test]
    fn the_first_unbounded_descent_of_the_source_is_marked() {
        assert_eq!(
            [
                "at **.a\nat **.b",
                "at depth:1..3 **.a\nat **.b",
                "let a = (from big | at **.a)\nfrom a\nat **.b",
                "group {id} (take 1 | at **.a)\nat **.b",
                "join r = (from big | at **.a) (==id)",
                "filter id in (from big | at **.a | select {id})",
                "join r = big (==id)\nat r.**.a",
            ]
            .map(marked),
            [
                Some("at **.a"),
                Some("at **.b"),
                Some("at **.a"),
                Some("at **.a"),
                None,
                None,
                None,
            ],
        );
    }

    #[test]
    fn a_warning_comes_first_and_never_beside_a_refusal() {
        let sent = |query: &str| -> Vec<&'static str> {
            events(query, MANY)
                .iter()
                .map(|event| match event {
                    Event::Warning(_) => "warning",
                    Event::Done(_) => "done",
                    Event::Error(_) => "error",
                    _ => "other",
                })
                .collect()
        };

        assert_eq!(
            ["at **.a", "at **.a\ninto \"out.csv\""].map(sent),
            [vec!["warning", "done"], vec!["error"]],
        );
    }

    #[test]
    fn a_step_over_half_of_a_slow_run_is_named() {
        let (filter, sort) = (Span::new(0, 9), Span::new(10, 20));
        let named = |(run, filtered, sorted)| {
            let ms = Duration::from_millis;
            slow_step(
                ms(run),
                &[(filter, "filter", ms(filtered)), (sort, "sort", ms(sorted))],
            )
        };
        let warning =
            |message: &str| Some(Diagnostic::new(Code::SlowStep, sort, message.to_string()));

        assert_eq!(
            [
                (3000, 200, 2500),
                (1900, 0, 1001),
                (900, 0, 800),
                (2000, 900, 900),
                (1500, 100, 800),
                (1900, 100, 1000),
                (4000, 1500, 2000),
            ]
            .map(named),
            [
                warning("sort took 83% of 3.0 s"),
                warning("sort took 52% of 1.9 s"),
                None,
                None,
                None,
                None,
                None,
            ],
            "a step should take over 1 s and over half of the run",
        );
    }

    #[test]
    fn the_keyword_of_a_step_is_its_first_word() {
        for step in [
            "at items",
            "filter id > 1",
            "sort {id}",
            "take 1",
            "select {id}",
            "select !{id}",
            "derive {n = 1}",
            "flatten items",
            "distinct {id}",
            "group {id} (take 1)",
            "aggregate {n = count this}",
            "join r = big (==id)",
            "set {n = 1}",
            "into \"out.csv\"",
            "delete",
        ] {
            let plan = plan::plan(&parser::parse(step).node, &MANY).expect("the step plans");
            assert_eq!(step.split(' ').next(), Some(keyword(&plan.steps[0].op)));
        }
    }
}
