use super::Rows;
use crate::{
    diag::{Code, Diagnostic},
    edit,
    plan::{Bounds, Expr, Field, JoinCond, Op, PathExpr, Plan, PlanSource, PlanStep},
    shape,
    source::Relation,
    span::Span,
};
use std::{cell::Cell, iter, mem, rc::Rc, time::Duration};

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

/// The `W-descent-scan` at the first step of `plan` with a `**` that no
/// `depth:` bounds, when the source of `plan` is sizable.
///
/// Such a `**` visits every value below the place it starts at, so over a
/// sizable source the run can read for long before its first row. An `at` step
/// takes the bound as an option, which the fix writes. An expression takes none,
/// so a `**` in one has a fix with no edit.
///
/// It asks the source for its count and its size alone, and reads no row. The
/// right side of a join and a query after `in` read sources of their own, which
/// are not searched.
pub(super) fn descent(plan: &Plan) -> Option<Diagnostic> {
    let size = sizable(plan.relation().as_ref())?;
    let (step, is_at) = first_unbounded(plan)?;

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

/// The first step with an unbounded `**` that a run of `plan` reaches, as
/// [`unbounded`] gives it, a nested source's steps before the plan's own.
fn first_unbounded(plan: &Plan) -> Option<(Span, bool)> {
    let nested = match &plan.source {
        PlanSource::Plan(inner) => first_unbounded(inner),
        PlanSource::Relation(_) => None,
    };
    nested.or_else(|| unbounded(&plan.steps))
}

/// The span of the first of `steps` with a `**` that no `depth:` bounds, and
/// whether that step is an `at`.
///
/// The steps inside a `group` count, each by its own span.
fn unbounded(steps: &[PlanStep]) -> Option<(Span, bool)> {
    steps.iter().find_map(|step| match &step.op {
        Op::At { path, bounds } => {
            let open = bounds.depth.1 == Bounds::UNBOUNDED.depth.1;
            (open && path_descends(path)).then_some((step.span, true))
        },
        Op::Group { keys, steps } if !fields_descend(keys) => unbounded(steps),
        op => op_descends(op).then_some((step.span, false)),
    })
}

/// Whether a path or an expression that `op` itself reads holds a `**`, the
/// steps inside a `group` left out.
fn op_descends(op: &Op) -> bool {
    match op {
        Op::At { path, .. } | Op::Flatten(path) => path_descends(path),
        Op::Filter(clauses) => clauses.iter().any(|clause| descends(&clause.expr)),
        Op::Sort(keys) => keys.iter().any(|key| descends(&key.expr)),
        Op::Select(fields)
        | Op::Derive(fields)
        | Op::Aggregate(fields)
        | Op::Distinct(fields)
        | Op::Group { keys: fields, .. } => fields_descend(fields),
        Op::Set { fields, .. } => fields.iter().any(|field| descends(&field.expr)),
        Op::Join { on, .. } => match on {
            JoinCond::Keys(keys) => keys
                .iter()
                .any(|(left, right)| descends(left) || descends(right)),
            JoinCond::Expr(cond) => descends(cond),
        },
        Op::Take { .. } | Op::Exclude(_) | Op::Into { .. } | Op::Unsupported(_) => false,
    }
}

fn fields_descend(fields: &[Field]) -> bool {
    fields.iter().any(|field| descends(&field.expr))
}

/// Whether a path in `expr` holds a `**`, which nothing bounds in an expression.
fn descends(expr: &Expr) -> bool {
    match expr {
        Expr::Const(_) => false,
        Expr::Path(path) => path_descends(path),
        Expr::Call { args, .. } | Expr::List(args) | Expr::Format(args) => {
            args.iter().any(descends)
        },
        Expr::Aggregate { arg: inner, .. }
        | Expr::Lambda(inner)
        | Expr::Not(inner)
        | Expr::Neg(inner)
        | Expr::Member { value: inner, .. }
        | Expr::Match { subject: inner, .. } => descends(inner),
        Expr::Binary {
            left: first,
            right: second,
            ..
        }
        | Expr::Range {
            low: first,
            high: second,
        } => descends(first) || descends(second),
        Expr::Record(fields) | Expr::Nested(fields) => fields_descend(fields),
        Expr::Case(arms) => arms
            .iter()
            .any(|(when, then)| descends(when) || descends(then)),
    }
}

fn path_descends(path: &PathExpr) -> bool {
    path.segments.iter().any(|segment| segment.descent)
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

    #[test]
    fn a_descent_is_found_wherever_it_stands_in_a_step() {
        for step in [
            "at **.sku",
            "at nested:false **.sku",
            "at items.**.sku",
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
            "derive {n = any items (i -> exists i.**.sku)}",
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
            assert_eq!(marked(&format!("take 9\n{step}")), Some(step));
        }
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
            ]
            .map(marked),
            [
                Some("at **.a"),
                Some("at **.b"),
                Some("at **.a"),
                Some("at **.a"),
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
