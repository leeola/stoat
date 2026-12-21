//! The hover text for the words of a query that Kit's reference documents.
//!
//! A language server answers a hover over a step's word, a function's name,
//! an option's name, or a meta field with the word's usage and its line in
//! [`reference`], so a reader learns a word where they read it.

use crate::{
    reference::{self, StepDoc},
    span::Span,
    syntax::highlight::{self, TokenClass},
};

/// The span of the word of `text` at `offset` that Kit's reference
/// documents, with the Markdown that explains it.
///
/// The word is the token whose span holds `offset`, or the one `offset` ends
/// when no token starts there, so a cursor just past a word still reads it.
/// A step's word answers with its step and the step's options, a function's
/// name with the whole dotted name, an option's name with its option, and a
/// meta field with its field. Any other token, and a word the reference does
/// not hold, answers [`None`].
pub fn hover(text: &str, offset: usize) -> Option<(Span, String)> {
    let items = highlight::classify(text);
    let at = items
        .iter()
        .position(|(span, _)| span.range().contains(&offset))
        .or_else(|| {
            items
                .iter()
                .position(|(span, _)| span.end as usize == offset)
        })?;
    let (span, class) = items[at];
    let word = &text[span.range()];
    match class {
        TokenClass::Keyword => reference::step(word).map(|doc| (span, step_markdown(doc))),
        TokenClass::Function => {
            let name = dotted(text, &items, at);
            reference::function(&text[name.range()])
                .map(|doc| (name, fenced(doc.usage, doc.summary)))
        },
        TokenClass::Option => {
            reference::option(word).map(|doc| (span, fenced(doc.usage, doc.summary)))
        },
        TokenClass::Meta => {
            let doc = reference::meta(word.strip_prefix('@')?)?;
            Some((span, fenced(word, doc.summary)))
        },
        _ => None,
    }
}

/// The span of the dotted function name that the function item at `at`
/// stands in, such as `text.lower` from either of its segments.
///
/// The parser joins a path's segments only through tokens that touch, so a
/// `.` between two function names always touches both.
fn dotted(text: &str, items: &[(Span, TokenClass)], at: usize) -> Span {
    let joined = |left: usize| {
        items
            .get(left + 2)
            .is_some_and(|(_, class)| *class == TokenClass::Function)
            && items[left].1 == TokenClass::Function
            && &text[items[left + 1].0.range()] == "."
    };

    let mut first = at;
    while first >= 2 && joined(first - 2) {
        first -= 2;
    }
    let mut last = at;
    while joined(last) {
        last += 2;
    }
    Span {
        start: items[first].0.start,
        end: items[last].0.end,
    }
}

/// The Markdown of a step, which lists the step's options after its usage and
/// its summary.
fn step_markdown(doc: &StepDoc) -> String {
    let mut markdown = fenced(doc.usage, doc.summary);
    if !doc.options.is_empty() {
        markdown.push_str("\n\nOptions:");
        for option in doc.options {
            markdown.push_str(&format!("\n- `{}` {}", option.usage, option.summary));
        }
    }
    markdown
}

/// The Markdown of one documented word, its usage in a fenced `kit` block, a
/// blank line, then its summary.
fn fenced(usage: &str, summary: &str) -> String {
    format!("```kit\n{usage}\n```\n\n{summary}")
}

#[cfg(test)]
mod tests {
    use super::hover;

    /// The spanned text and the Markdown of a hover over `marked` at its one
    /// `^`, which the text does not keep.
    fn at(marked: &str) -> Option<(String, String)> {
        let offset = marked.find('^').expect("a caret");
        let text = marked.replace('^', "");
        hover(&text, offset).map(|(span, markdown)| (text[span.range()].to_string(), markdown))
    }

    /// The spanned text and the Markdown a word with `usage` and `summary`
    /// hovers with.
    fn shown(spanned: &str, usage: &str, summary: &str) -> Option<(String, String)> {
        let markdown = format!("```kit\n{usage}\n```\n\n{summary}");
        Some((spanned.to_string(), markdown))
    }

    #[test]
    fn a_step_shows_its_usage_and_summary() {
        assert_eq!(
            at("fil^ter qty > 3"),
            shown(
                "filter",
                "filter expr",
                "keeps the records where the expression is true"
            ),
        );
    }

    /// An offset just past a word reads the word, unless another token starts
    /// there, as the `:` after an option's name does.
    #[test]
    fn an_offset_past_a_word_reads_it_unless_a_token_starts_there() {
        assert_eq!(
            [at("filter^ qty > 3"), at("join side^:left r = reps (==id)"),],
            [
                shown(
                    "filter",
                    "filter expr",
                    "keeps the records where the expression is true"
                ),
                None,
            ],
        );
    }

    #[test]
    fn a_step_lists_its_options() {
        let summary = "re-roots: the children of the path in each record become the records\n\n\
                       Options:\n\
                       - `depth:1..5` matches only this many levels down, and the walk stops at \
                       the bound\n\
                       - `nested:false` `false` stops the walk inside a node once it matches";

        assert_eq!(at("^at **.timeout"), shown("at", "at path", summary));
    }

    /// A dotted name reads whole from either segment, and a function whose
    /// argument calls another keeps its own name.
    #[test]
    fn a_dotted_function_is_one_name_from_either_segment() {
        let lower = shown("text.lower", "text.lower s", "`s` in lower case");

        assert_eq!(
            [
                at("derive {x = te^xt.lower name}"),
                at("derive {x = text.lo^wer name}"),
                at("filter h^as (len xs) 1"),
            ],
            [
                lower.clone(),
                lower,
                shown("has", "has xs v", "whether the list holds the value"),
            ],
        );
    }

    #[test]
    fn a_case_hovers_as_a_function() {
        assert_eq!(
            at("derive {x = ca^se [true => 1]}"),
            shown(
                "case",
                "case [qty > 1 => \"many\", true => \"one\"]",
                "the value of the first condition that is true, and null when none is"
            ),
        );
    }

    #[test]
    fn an_option_and_a_meta_field_explain_themselves() {
        assert_eq!(
            [
                at("join si^de:left r = reps (==id)"),
                at("filter @de^pth <= 2"),
            ],
            [
                shown(
                    "side",
                    "side:left",
                    "keeps the unmatched records of that side"
                ),
                shown(
                    "@depth",
                    "@depth",
                    "levels below the start of a `**` descent, from 1"
                ),
            ],
        );
    }

    #[test]
    fn a_field_spelled_like_a_step_has_no_hover() {
        assert_eq!(at("select {fil^ter}"), None);
    }

    /// An operator, a string, a field, the word `in`, and an offset past the
    /// text's end have no hover.
    #[test]
    fn nothing_else_hovers() {
        assert_eq!(
            (
                [
                    at("filter a ^== 1"),
                    at("filter a == \"w^est\""),
                    at("filter q^ty > 3"),
                    at("filter a i^n [1]"),
                ],
                hover("take 5", 9),
            ),
            ([None, None, None, None], None),
        );
    }
}
