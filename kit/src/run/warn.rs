use crate::{
    diag::{Code, Diagnostic},
    edit,
    plan::{Bounds, Expr, Field, JoinCond, Op, PathExpr, Plan, PlanSource, PlanStep},
    shape,
    source::Relation,
    span::Span,
};

/// The most records a source holds before a descent through all of them is
/// worth a warning.
const SIZABLE_RECORDS: u64 = 100_000;

/// The most bytes of text a source holds before a descent through all of it is
/// worth a warning, however few records hold them.
const SIZABLE_BYTES: u64 = 50_000_000;

/// The option that the fix of an unbounded `**` adds.
const BOUND: &str = "depth:1..3";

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

#[cfg(test)]
mod tests {
    use crate::{
        edit::TextEdit,
        plan,
        run::{self, Event, RunOptions},
        source::{Catalog, Relation, Row, SourceError, SourceName, SourceOption},
        syntax::parser,
    };
    use std::{iter, sync::Arc};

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
}
