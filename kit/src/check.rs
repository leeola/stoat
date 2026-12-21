//! What a query's text earns alone, without the data its sources hold.
//!
//! A language server sees a query's text and not the sources it reads, which
//! belong to the editor session that runs the query. The text alone still
//! decides its syntax, an unknown function, a wrong argument, and a step out
//! of order, and those it can report as the query is typed.

use crate::{
    diag::{Diagnostic, Severity},
    plan,
    source::EmptyCatalog,
    syntax::parser,
};

/// The diagnostics the query `text` earns from its text alone, in text order.
///
/// These are the parse's, and, when none of them is an error, those a plan
/// refuses the query with while every source it reads exists and holds no
/// record. A syntax error holds the plan back, so a query is not blamed for
/// what a half-read tree seems to say.
pub fn check(text: &str) -> Vec<Diagnostic> {
    let parsed = parser::parse(text);
    let mut diagnostics = parsed.diagnostics;
    let erred = diagnostics
        .iter()
        .any(|diagnostic| diagnostic.code.severity() == Severity::Error);
    if !erred && let Err(refused) = plan::plan(&parsed.node, &EmptyCatalog) {
        diagnostics.extend(refused);
    }
    diagnostics.sort_by_key(|diagnostic| diagnostic.span.start);
    diagnostics
}

#[cfg(test)]
mod tests {
    use super::check;

    /// The code of each diagnostic [`check`] gives `text`, in its order.
    fn codes(text: &str) -> Vec<&'static str> {
        check(text)
            .iter()
            .map(|diagnostic| diagnostic.code.as_str())
            .collect()
    }

    /// Text whose sources the check cannot see reads clean, a source's
    /// options, a join's right side, and a `let` binding among them.
    #[test]
    fn text_that_reads_alone_is_clean() {
        let texts = [
            "",
            "# a note",
            "filter qty >= 3",
            "from crm.orders timeout:10seconds\njoin side:left r = \"reps.csv\" (rep == r.id)",
            "let top = (from sales | take 3)\nfrom top",
            "filter id in (from \"ids.csv\")",
        ];

        assert_eq!(texts.map(codes), [(); 6].map(|()| Vec::<&str>::new()));
    }

    #[test]
    fn what_the_text_decides_is_reported() {
        let cases = [
            ("filter a ==", "E-syntax"),
            ("filter frob x", "E-name"),
            ("take 0..3", "E-arg"),
            ("derive {s = sum qty}", "E-order"),
            ("derive {x = 1.5 + 2e0}", "E-number-mix"),
            ("filter a\ninsert {a = 1}", "E-insert-filter"),
        ];

        assert_eq!(
            cases.map(|(text, _)| codes(text)),
            cases.map(|(_, code)| vec![code]),
        );
    }

    #[test]
    fn a_syntax_error_holds_back_the_plan() {
        assert_eq!(codes("filter a ==\nfilter frob x"), ["E-syntax"]);
    }

    /// Each diagnostic starts and ends on the line of the step it concerns,
    /// and they come in the order of those lines.
    #[test]
    fn diagnostics_come_in_text_order() {
        let text = "filter frob a\ntake 0..3\nfilter grob b";
        let line = |at: usize| text[..at].matches('\n').count();
        let placed: Vec<(&str, usize, usize)> = check(text)
            .iter()
            .map(|diagnostic| {
                let span = diagnostic.span.range();
                (diagnostic.code.as_str(), line(span.start), line(span.end))
            })
            .collect();

        assert_eq!(
            placed,
            [("E-name", 0, 0), ("E-arg", 1, 1), ("E-name", 2, 2)],
        );
    }

    /// The plan refuses a step out of order only after it reads every step,
    /// and each refusal still takes its place in the text, before what the
    /// steps after it earn.
    #[test]
    fn refusals_found_after_the_steps_still_come_in_text_order() {
        assert_eq!(
            codes("filter a\ninsert {a = 1}\nfilter grob b"),
            ["E-insert-filter", "E-order", "E-name"],
        );
    }
}
