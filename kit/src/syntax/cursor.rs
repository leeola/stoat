//! What can be typed at a caret in a query, for completion.
//!
//! Completion offers steps where a step may start, sources after `from`,
//! fields in an expression, and an option's words after its colon. The
//! answer must hold on text that is half typed, so the tokens before the
//! caret decide most of it, a `{}` or a `[]` around it holds fields, and the
//! parser, which owns the bracket rules, decides where a step may start.

use crate::{
    reference,
    span::Span,
    syntax::{
        ast::{Expr, ExprKind, Item, JoinOn, Query, Rows, Source, SourceKind, StepKind},
        lexer, parser,
        token::{Token, TokenKind},
    },
};

/// What can be typed at a caret.
#[derive(Clone, Debug, PartialEq)]
pub enum Expect {
    /// Nothing completes here, as inside a string, a comment, or a number,
    /// or where a name is being made.
    Nothing,
    /// The start of a step, where `from` and `let` may also come while
    /// `source` is set.
    Step { source: bool },
    /// The source of the step `step`, such as the name after `from`.
    Source { step: &'static str },
    /// The first argument of the step `step`, where its options also go.
    Argument { step: &'static str },
    /// A place in an expression or a tuple, where fields, functions, and
    /// values go.
    Value,
    /// A path segment after a dot.
    ///
    /// `parent` is the plain dotted name that ends at the dot, which ends
    /// where the word starts, such as `text` in `text.lo`. A dotted function's
    /// name starts with it. A dot after an index, a call, a quoted name, or a
    /// `**` descent has none.
    Member { parent: Option<String> },
    /// The value of the option `option`, after its colon.
    OptionValue { option: String },
    /// The type an `as` casts to.
    CastType,
    /// A meta field's name, after its `@`.
    Meta,
}

/// What can be typed at a caret, and the part of a name already typed there.
#[derive(Clone, Debug, PartialEq)]
pub struct Cursor {
    pub expect: Expect,
    /// The typed part of the name at the caret, from its start to the caret,
    /// which a completion replaces. It is empty at the caret when no name is
    /// begun.
    pub word: Span,
}

/// What can be typed at byte `offset` of the query `text`.
///
/// An offset past the text reads as its end, and one inside a character as
/// that character's start, so any offset answers.
pub fn cursor(text: &str, offset: usize) -> Cursor {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let caret = Span::new(offset, offset);
    let tokens = lexer::lex(text);
    let under = tokens
        .iter()
        .copied()
        .find(|token| (token.span.start as usize) < offset && offset <= token.span.end as usize);

    if let Some(token) = under {
        let spelled = &text[token.span.range()];
        let shut = match token.kind {
            TokenKind::Comment
            | TokenKind::Str
            | TokenKind::FStr
            | TokenKind::Quoted
            | TokenKind::Int
            | TokenKind::Float
            | TokenKind::Decimal
            | TokenKind::Duration
            | TokenKind::Date => true,
            // Only an f-string left open is an error that starts with an `f`.
            TokenKind::Error => spelled.starts_with(['"', '\'', '`', 'f']),
            _ => false,
        };
        if shut {
            return Cursor {
                expect: Expect::Nothing,
                word: caret,
            };
        }
        match token.kind {
            TokenKind::Meta => {
                let word = Span::new(token.span.start as usize + 1, offset);
                return Cursor {
                    expect: Expect::Meta,
                    word,
                };
            },
            TokenKind::Error if spelled == "@" => {
                return Cursor {
                    expect: Expect::Meta,
                    word: caret,
                };
            },
            _ => {},
        }
    }

    let named = under.filter(|token| token.kind == TokenKind::Ident);
    let word = named.map_or(caret, |token| Span::new(token.span.start as usize, offset));
    Cursor {
        expect: expect(text, &tokens, named, word),
        word,
    }
}

/// What a caret at `word` expects, from the token just before it, from the
/// bracket it stands in, from the step head before it, then from a probe of
/// the parser.
fn expect(text: &str, tokens: &[Token], named: Option<Token>, word: Span) -> Expect {
    let prior: Vec<Token> = tokens
        .iter()
        .copied()
        .filter(|token| {
            token.span.end <= word.start
                && !matches!(token.kind, TokenKind::Comment | TokenKind::Eof)
        })
        .collect();
    if let Some(expect) = after(text, &prior, word) {
        return expect;
    }
    if in_fields(tokens, word.start) {
        return Expect::Value;
    }
    if let Some(expect) = step_head(text, &prior) {
        return expect;
    }
    step_probe(text, named, word)
}

/// What the token just before `word` asks for, a member after a dot that
/// touches it, an option's value after a colon that touches it and its name,
/// or a type after `as`.
fn after(text: &str, prior: &[Token], word: Span) -> Option<Expect> {
    let (&prev, rest) = prior.split_last()?;
    let touching = prev.span.end == word.start;
    match prev.kind {
        TokenKind::Dot if touching => Some(Expect::Member {
            parent: parent(text, rest, prev),
        }),
        TokenKind::Colon if touching => {
            let name = rest
                .last()
                .filter(|name| name.kind == TokenKind::Ident && name.span.end == prev.span.start)?;
            Some(Expect::OptionValue {
                option: text[name.span.range()].to_string(),
            })
        },
        TokenKind::Ident if &text[prev.span.range()] == "as" => Some(Expect::CastType),
        _ => None,
    }
}

/// The plain dotted name that ends at `dot`, names joined by touching dots,
/// with `before` the tokens ahead of the dot.
///
/// The name must start with a name. One that follows an index, a call, or a
/// quoted name, such as `a` in `x[0].a.`, is the tail of a longer path, and
/// so is one after a `**` descent. A sign or an opening bracket touching the
/// first name ends the name instead, as in `sort {-text.lo}`.
fn parent(text: &str, before: &[Token], dot: Token) -> Option<String> {
    let mut start = dot.span.start;
    let mut wants_name = true;
    for token in before.iter().rev() {
        if token.span.end != start {
            break;
        }
        match (wants_name, token.kind) {
            (true, TokenKind::Ident) | (false, TokenKind::Dot) => {
                start = token.span.start;
                wants_name = !wants_name;
            },
            _ => break,
        }
    }

    (!wants_name).then(|| text[start as usize..dot.span.start as usize].to_string())
}

/// What the caret expects at the first argument of a step, just after the
/// step's head.
///
/// A head is a step word where a step starts, then any number of options,
/// then a `name =` when the step reads a source or is a `let`. After any other
/// step a `name =` is an item of its tuple, such as `derive x =`, and an
/// expression follows it.
///
/// The source of `from`, `join`, `insert`, and `upsert` is its argument.
/// Nothing completes after `let` and `into`, where a name is being made or a
/// `(` comes.
fn step_head(text: &str, prior: &[Token]) -> Option<Expect> {
    let mut end = prior.len();
    let aliased =
        end >= 2 && prior[end - 1].kind == TokenKind::Eq && prior[end - 2].kind == TokenKind::Ident;
    if aliased {
        end -= 2;
    }
    while let Some(start) = option_run(prior, end) {
        end = start;
    }

    let keyword = prior[..end]
        .last()
        .filter(|token| token.kind == TokenKind::Ident)?;
    let doc = reference::step(&text[keyword.span.range()])?;
    let opens = end.checked_sub(2).map(|before| prior[before].kind);
    if !matches!(
        opens,
        None | Some(TokenKind::Newline | TokenKind::Pipe | TokenKind::LParen)
    ) {
        return None;
    }
    match doc.keyword {
        "from" | "join" | "insert" | "upsert" => Some(Expect::Source { step: doc.keyword }),
        "let" => Some(Expect::Nothing),
        _ if aliased => None,
        "into" => Some(Expect::Nothing),
        step => Some(Expect::Argument { step }),
    }
}

/// The start of the option that ends just before `end` in `prior`, a run of
/// tokens on one line each touching the next whose first two are a name and
/// a colon, such as `side:left`.
fn option_run(prior: &[Token], end: usize) -> Option<usize> {
    let mut start = end.checked_sub(1)?;
    if prior[start].kind == TokenKind::Newline {
        return None;
    }
    while start > 0
        && prior[start - 1].span.end == prior[start].span.start
        && prior[start - 1].kind != TokenKind::Newline
    {
        start -= 1;
    }
    (end - start >= 2
        && prior[start].kind == TokenKind::Ident
        && prior[start + 1].kind == TokenKind::Colon)
        .then_some(start)
}

/// Whether the caret at `at` stands inside a `{}` or a `[]` that closes after
/// it, where only fields and values go.
///
/// The parser reads a line break inside these brackets as blank space, so no
/// step starts there. The step head looks no further back than the line break
/// before its keyword, so a bracket that closes after the caret answers before
/// the step head and the probe are asked.
fn in_fields(tokens: &[Token], at: u32) -> bool {
    let mut open = Vec::new();
    let mut index = 0;
    while let Some(token) = tokens.get(index).filter(|token| token.span.end <= at) {
        match token.kind {
            TokenKind::LBrace | TokenKind::LBracket | TokenKind::LParen => open.push(token.kind),
            TokenKind::RBrace | TokenKind::RBracket | TokenKind::RParen => {
                open.pop();
            },
            _ => {},
        }
        index += 1;
    }
    if !matches!(open.last(), Some(TokenKind::LBrace | TokenKind::LBracket)) {
        return false;
    }

    let mut depth = 0usize;
    for token in &tokens[index..] {
        match token.kind {
            TokenKind::LBrace | TokenKind::LBracket | TokenKind::LParen => depth += 1,
            TokenKind::RBrace | TokenKind::RBracket | TokenKind::RParen if depth == 0 => {
                return true;
            },
            TokenKind::RBrace | TokenKind::RBracket | TokenKind::RParen => depth -= 1,
            _ => {},
        }
    }
    false
}

/// Whether a step may start at `word`, which a probe of the parser answers.
///
/// The probe puts the step word `delete` in the place of the name at the
/// caret, or in front of the caret with no name begun. A `(` opens a query
/// only when a step word follows it, `delete` takes no argument, and as an
/// operand it is only a field's name, so a step reads there only where one
/// may start. The probe's text before the word is the real text, so its
/// spans there match the real ones.
fn step_probe(text: &str, named: Option<Token>, word: Span) -> Expect {
    let probe = match named {
        Some(token) => format!(
            "{}delete{}",
            &text[..token.span.start as usize],
            &text[token.span.end as usize..]
        ),
        None => format!(
            "{}delete {}",
            &text[..word.start as usize],
            &text[word.start as usize..]
        ),
    };
    match step_at(&parser::parse(&probe).node, word.start, false) {
        Some(source) => Expect::Step { source },
        None => Expect::Value,
    }
}

/// Whether a source may still come before the step that starts at `at` in
/// `query` or a query nested in it, or [`None`] with no step there.
///
/// A source may come before the first step of a query with no `from`. A
/// `group`'s pipeline, which `grouped` marks, reads the group's records and
/// takes no source.
fn step_at(query: &Query, at: u32, grouped: bool) -> Option<bool> {
    for binding in &query.lets {
        if let Some(found) = step_at(&binding.query, at, false) {
            return Some(found);
        }
    }
    if let Some(found) = query
        .from
        .as_ref()
        .and_then(|source| source_step_at(source, at))
    {
        return Some(found);
    }
    for (index, step) in query.steps.iter().enumerate() {
        if step.span.start == at {
            return Some(index == 0 && query.from.is_none() && !grouped);
        }
        let found = match &step.kind {
            StepKind::Filter(expr)
            | StepKind::Take(expr)
            | StepKind::Insert(Rows::Record(expr) | Rows::List(expr))
            | StepKind::Upsert(Rows::Record(expr) | Rows::List(expr)) => expr_step_at(expr, at),
            StepKind::Sort(tuple)
            | StepKind::Select(tuple)
            | StepKind::Exclude(tuple)
            | StepKind::Derive(tuple)
            | StepKind::Distinct(Some(tuple))
            | StepKind::Aggregate(tuple)
            | StepKind::Set(tuple) => items_step_at(&tuple.items, at),
            StepKind::Group { by, pipeline } => {
                step_at(pipeline, at, true).or_else(|| items_step_at(&by.items, at))
            },
            StepKind::Join { source, on } => source_step_at(source, at).or_else(|| match on {
                JoinOn::Expr(expr) => expr_step_at(expr, at),
                JoinOn::Same(_) => None,
            }),
            StepKind::Insert(Rows::Source(source)) | StepKind::Upsert(Rows::Source(source)) => {
                source_step_at(source, at)
            },
            _ => None,
        };
        if found.is_some() {
            return found;
        }
    }
    None
}

/// [`step_at`] in the query `source` holds, when it holds one.
fn source_step_at(source: &Source, at: u32) -> Option<bool> {
    match &source.kind {
        SourceKind::Query(query) => step_at(query, at, false),
        _ => None,
    }
}

/// [`step_at`] in the queries `expr` holds, each the right side of an `in`.
fn expr_step_at(expr: &Expr, at: u32) -> Option<bool> {
    match &expr.kind {
        ExprKind::Query(query) => step_at(query, at, false),
        ExprKind::Binary { left, right, .. } => {
            expr_step_at(left, at).or_else(|| expr_step_at(right, at))
        },
        ExprKind::Unary { expr: inner, .. }
        | ExprKind::Lambda { body: inner, .. }
        | ExprKind::Paren(inner) => expr_step_at(inner, at),
        ExprKind::Call { args, .. } | ExprKind::List(args) => {
            args.iter().find_map(|arg| expr_step_at(arg, at))
        },
        ExprKind::Record(items) => items_step_at(items, at),
        ExprKind::Case(arms) => arms
            .iter()
            .find_map(|arm| expr_step_at(&arm.when, at).or_else(|| expr_step_at(&arm.then, at))),
        ExprKind::Lit(_)
        | ExprKind::Path(_)
        | ExprKind::Range { .. }
        | ExprKind::Format { .. }
        | ExprKind::Error => None,
    }
}

/// [`expr_step_at`] in the values of `items`.
fn items_step_at(items: &[Item], at: u32) -> Option<bool> {
    items.iter().find_map(|item| expr_step_at(&item.value, at))
}

#[cfg(test)]
mod tests {
    use super::{Expect, cursor};

    /// What `cursor` answers at the one `^` of `marked`, which the text does
    /// not keep, and the text of its word.
    fn probe(marked: &str) -> (Expect, String) {
        let offset = marked.find('^').expect("a caret");
        let text = marked.replace('^', "");
        let found = cursor(&text, offset);
        (found.expect, text[found.word.range()].to_string())
    }

    /// Each place of the table, as text with a `^` at the caret, with what it
    /// expects and its word.
    fn rows() -> Vec<(&'static str, Expect, &'static str)> {
        let step = |source| Expect::Step { source };
        let option = |option: &str| Expect::OptionValue {
            option: option.to_string(),
        };
        let member = |parent: Option<&str>| Expect::Member {
            parent: parent.map(str::to_string),
        };
        vec![
            ("^", step(true), ""),
            ("fil^", step(true), "fil"),
            ("fil^ter a", step(true), "fil"),
            ("from sales\n^", step(false), ""),
            ("from sales | ta^", step(false), "ta"),
            ("group rep (^)", step(false), ""),
            ("group rep (\nagg^\n)", step(false), "agg"),
            ("let top = (^)", step(true), ""),
            ("from ^", Expect::Source { step: "from" }, ""),
            ("join ^", Expect::Source { step: "join" }, ""),
            ("join side:left ^", Expect::Source { step: "join" }, ""),
            ("join r = ^", Expect::Source { step: "join" }, ""),
            ("let na^", Expect::Nothing, "na"),
            ("filter ^", Expect::Argument { step: "filter" }, ""),
            ("at de^", Expect::Argument { step: "at" }, "de"),
            ("set many:true ^", Expect::Argument { step: "set" }, ""),
            ("group rep (take ^)", Expect::Argument { step: "take" }, ""),
            ("filter qty > 3 && re^", Expect::Value, "re"),
            ("sort {-re^}", Expect::Value, "re"),
            ("derive {x = qty * ^}", Expect::Value, ""),
            ("filter (^", Expect::Value, ""),
            ("select {\na,\n^\n}", Expect::Value, ""),
            ("filter customer.ti^", member(Some("customer")), "ti"),
            ("filter customer.^", member(Some("customer")), ""),
            ("filter items[0].^", member(None), ""),
            ("at **.^", member(None), ""),
            ("join side:^", option("side"), ""),
            ("into mode:re^ x", option("mode"), "re"),
            ("derive {x = as ^}", Expect::CastType, ""),
            ("derive {x = as de^ total}", Expect::CastType, "de"),
            ("filter @^", Expect::Meta, ""),
            ("filter shadow.@ta^", Expect::Meta, "ta"),
            ("filter name == \"we^st\"", Expect::Nothing, ""),
            ("filter a # no^te", Expect::Nothing, ""),
            ("take 5^", Expect::Nothing, ""),
            ("select {`ru^ns-on`}", Expect::Nothing, ""),
            ("filter a == ^\"w\"", Expect::Value, ""),
            ("filter name == \"we^", Expect::Nothing, ""),
            ("filter a. ^", Expect::Value, ""),
            ("join side :^", Expect::Value, ""),
            ("set many:true\n^", step(false), ""),
            (
                "from crm.orders timeout:10seconds\nfilter ^",
                Expect::Argument { step: "filter" },
                "",
            ),
            ("from sales | take ^", Expect::Argument { step: "take" }, ""),
            ("select {filter ^}", Expect::Value, ""),
            ("insert ^", Expect::Source { step: "insert" }, ""),
            ("upsert key:id ^", Expect::Source { step: "upsert" }, ""),
            ("into ^", Expect::Nothing, ""),
            ("filter a in [\n^\n]", Expect::Value, ""),
            ("select {a,\nfil^", Expect::Value, "fil"),
            ("take 5\nso^", step(false), "so"),
            ("from (from a | ^)", step(false), ""),
            ("join r = (from b\n^) (r.id == id)", step(false), ""),
            ("upsert key:id (from c | ^)", step(false), ""),
            ("insert (from d | ^)", step(false), ""),
            ("from (let t = (from a)\n^)", step(true), ""),
            ("select {a,\n^b", Expect::Value, ""),
            ("select {a,\n^\nfilter (b)", Expect::Value, ""),
            ("select {\na,\nfilter ^\n}", Expect::Value, ""),
            ("select {filter ^", Expect::Value, ""),
            ("derive x = ^", Expect::Value, ""),
            ("let top = ^", Expect::Nothing, ""),
            ("join side: ^", Expect::Source { step: "join" }, ""),
            ("filter 1:^", Expect::Value, ""),
            ("filter customer.name ^", Expect::Value, ""),
            (
                "at depth:1..5 nested:false ^",
                Expect::Argument { step: "at" },
                "",
            ),
            ("filter a > 0.3^6f", Expect::Nothing, ""),
            ("filter a > 59.0^0", Expect::Nothing, ""),
            ("filter a > 10sec^onds", Expect::Nothing, ""),
            ("filter a > @2026-1^0-15", Expect::Nothing, ""),
            ("filter name == 'we^", Expect::Nothing, ""),
            ("filter x == f\"{a^}\"", Expect::Nothing, ""),
            ("filter x == f\"{a^", Expect::Nothing, ""),
            ("select {`ru^ns", Expect::Nothing, ""),
            ("select {\na = (b),\n^\n}", Expect::Value, ""),
            ("group rep (\nselect {a}\n^\n)", step(false), ""),
            ("filter a.b.^", member(Some("a.b")), ""),
            ("sort {-text.^}", member(Some("text")), ""),
            ("filter jobs.**.text.^", member(None), ""),
            ("filter x[0].a.^", member(None), ""),
            ("filter (a).^", member(None), ""),
            ("filter x .a.^", member(None), ""),
            ("filter x in (^", step(true), ""),
            ("filter x in (from r | se^", step(false), "se"),
            ("join r = reps (r.id in (from x | se^", step(false), "se"),
            ("filter a || !(b in (from r | ^))", step(false), ""),
            ("take (a in (from r | ^))", step(false), ""),
            ("sort a in (from r | ^) == b", step(false), ""),
            ("select [a in (from r | ^)]", step(false), ""),
            ("select !{a in (from r | ^)}", step(false), ""),
            ("derive {a = {b = c in (from r | ^)}}", step(false), ""),
            ("distinct {any a (b -> b in (from r | ^))}", step(false), ""),
            ("aggregate case [a => b in (from r | ^)]", step(false), ""),
            ("set {a = case [b in (from r | ^) => 1]}", step(false), ""),
            ("group {a in (from r | ^)} (take 1)", step(false), ""),
            ("group a (filter b in (from r | ^))", step(false), ""),
            ("insert {a = b in (from r | ^)}", step(false), ""),
            ("insert [{a = b in (from r | ^)}]", step(false), ""),
            ("upsert {a = b in (from r | ^)}", step(false), ""),
            ("upsert [{a = b in (from r | ^)}]", step(false), ""),
        ]
    }

    #[test]
    fn each_place_is_named() {
        let rows = rows();
        let found: Vec<(&str, Expect, String)> = rows
            .iter()
            .map(|(marked, _, _)| {
                let (expect, word) = probe(marked);
                (*marked, expect, word)
            })
            .collect();
        let wanted: Vec<(&str, Expect, String)> = rows
            .iter()
            .map(|(marked, expect, word)| (*marked, expect.clone(), word.to_string()))
            .collect();

        assert_eq!(found, wanted);
    }

    /// Any offset answers, past the text or inside a character, with a word
    /// that slices the text.
    #[test]
    fn no_offset_panics() {
        let texts: Vec<String> = rows()
            .iter()
            .map(|(marked, _, _)| marked.replace('^', ""))
            .chain(["filter name == \"caf\u{e9}\"".to_string()])
            .collect();
        let unsliceable: Vec<(String, usize)> = texts
            .iter()
            .flat_map(|text| {
                (0..=text.len() + 1)
                    .chain([usize::MAX])
                    .map(move |offset| (text, offset))
            })
            .filter(|(text, offset)| text.get(cursor(text, *offset).word.range()).is_none())
            .map(|(text, offset)| (text.clone(), offset))
            .collect();

        assert_eq!(unsliceable, Vec::<(String, usize)>::new());
    }
}
