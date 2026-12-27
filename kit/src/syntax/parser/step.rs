use crate::{
    span::Span,
    syntax::{
        ast::{
            Expr, ExprKind, Ident, JoinOn, Let, Lit, Opt, Path, Query, Rows, Segment, SegmentKind,
            Source, SourceKind, Step, StepKind, Target, Tuple,
        },
        parser::{
            Parser,
            expr::{self, MAX_DEPTH},
        },
        token::{Token, TokenKind},
    },
};
use std::mem;

/// The words that start a step, one for each kind of chip.
pub(crate) const STEP_WORDS: [&str; 18] = [
    "at",
    "filter",
    "sort",
    "take",
    "select",
    "derive",
    "flatten",
    "distinct",
    "group",
    "aggregate",
    "join",
    "set",
    "unset",
    "rename",
    "delete",
    "insert",
    "upsert",
    "into",
];

/// The words the language keeps for steps it does not have yet.
const RESERVED_WORDS: [&str; 4] = ["window", "match", "follow", "outer"];

impl Parser<'_> {
    /// Reads `let` bindings, a source, and steps, each after the separators
    /// that end the one before it.
    ///
    /// The read ends at the end of the text, or inside a parenthesized query at
    /// the `)` that closes it.
    pub(super) fn query(&mut self) -> Query {
        self.skip_separators();
        let start = self.peek().span.start;
        let mut end = start;

        let mut lets = Vec::new();
        while self.at_word("let") {
            if let Some(binding) = self.binding() {
                end = binding.span.end;
                lets.push(binding);
            }
            self.end_step();
        }

        let mut from = None;
        if self.at_word("from") {
            end = self.bump().span.end;
            from = self.source();
            if let Some(source) = &from {
                end = source.span.end;
            }
            self.end_step();
        }

        let mut steps = Vec::new();
        while !self.at_query_end() {
            let step = self.step();
            end = step.span.end;
            steps.push(step);
            self.end_step();
        }

        Query {
            lets,
            from,
            steps,
            span: Span { start, end },
        }
    }

    /// Whether the next token is a `(` that opens a query, as it does when a
    /// step word, `from`, or `let` follows it.
    pub(super) fn opens_query(&self) -> bool {
        self.paren_word().is_some_and(starts_query)
    }

    /// Reads one step, its keyword, its options, and its argument.
    ///
    /// A path, a source, or a target that cannot be read leaves an `Error`
    /// step, since those nodes have no error form of their own.
    fn step(&mut self) -> Step {
        let token = self.peek();
        let word = self.text(token);
        if token.kind != TokenKind::Ident || !spells_step(word) {
            return self.error_step(token);
        }

        self.bump();
        let options = self.options();
        let kind = match word {
            "at" => self.path_arg().map_or(StepKind::Error, StepKind::At),
            "flatten" => self.path_arg().map_or(StepKind::Error, StepKind::Flatten),
            "filter" => {
                let compare_eq = mem::replace(&mut self.compare_eq, true);
                let test = self.expr();
                self.compare_eq = compare_eq;
                StepKind::Filter(test)
            },
            "take" => StepKind::Take(self.primary()),
            "sort" => StepKind::Sort(self.tuple()),
            "select" if self.eat(TokenKind::Bang) => StepKind::Exclude(self.tuple()),
            "select" => StepKind::Select(self.tuple()),
            "derive" => StepKind::Derive(self.tuple()),
            "distinct" => StepKind::Distinct(self.starts_expr().then(|| self.tuple())),
            "aggregate" => StepKind::Aggregate(self.tuple()),
            "set" => StepKind::Set(self.tuple()),
            "unset" => StepKind::Unset(self.tuple()),
            "rename" => StepKind::Rename(self.tuple()),
            "group" => self.group(),
            "join" => self.join(),
            "delete" => StepKind::Delete,
            "insert" => self.rows().map_or(StepKind::Error, StepKind::Insert),
            "upsert" => self.rows().map_or(StepKind::Error, StepKind::Upsert),
            // `into`, the one step word left.
            _ => self.target().map_or(StepKind::Error, StepKind::Into),
        };
        Step {
            kind,
            options,
            span: token.span.to(self.last()),
        }
    }

    /// Reads a step that starts with no step word, as an `Error` step whose
    /// diagnostic says what stands in its place.
    fn error_step(&mut self, token: Token) -> Step {
        let word = self.text(token);
        let message = match token.kind {
            TokenKind::Ident if word == "from" => {
                "`from` names the source, so it comes before every step".to_string()
            },
            TokenKind::Ident if word == "let" => {
                "`let` comes before the source and the steps".to_string()
            },
            TokenKind::Ident if RESERVED_WORDS.contains(&word) => {
                format!("`{word}` is reserved for a later step")
            },
            TokenKind::Ident => format!("`{word}` is not a step"),
            _ => "expected a step".to_string(),
        };

        self.bump();
        self.error(token.span, message);
        let end = self.recover().unwrap_or(token.span);
        Step {
            kind: StepKind::Error,
            options: Vec::new(),
            span: token.span.to(end),
        }
    }

    /// Ends a step at its separator, then skips the separators before the next
    /// one.
    ///
    /// A token left on the step's line gets a diagnostic, and the read skips to
    /// the next step, as [`Self::recover`] does.
    fn end_step(&mut self) {
        let token = self.peek();
        let ended =
            matches!(token.kind, TokenKind::Newline | TokenKind::Pipe) || self.at_query_end();
        if !ended {
            self.error(
                token.span,
                "expected a line break or `|` before the next step",
            );
            self.recover();
        }
        self.skip_separators();
    }

    /// Skips the rest of a step that cannot be read, and returns the span of
    /// the last token skipped.
    ///
    /// The skip stops before a separator outside the step's brackets and before
    /// the `)` that closes a parenthesized query, so the steps after it still
    /// read.
    fn recover(&mut self) -> Option<Span> {
        let mut depth = 0u32;
        let mut skipped = None;
        loop {
            let token = self.tokens[self.pos];
            let stop = match token.kind {
                TokenKind::Eof => true,
                TokenKind::Newline | TokenKind::Pipe => depth == 0,
                TokenKind::RParen => depth == 0 && self.nested > 0,
                _ => false,
            };
            if stop {
                return skipped;
            }

            match token.kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    depth = depth.saturating_sub(1)
                },
                _ => {},
            }
            if !matches!(token.kind, TokenKind::Comment | TokenKind::Newline) {
                skipped = Some(token.span);
            }
            self.pos += 1;
        }
    }

    /// Skips line breaks and `|`, which separate steps, and blank lines.
    fn skip_separators(&mut self) {
        while self.eat(TokenKind::Newline) || self.eat(TokenKind::Pipe) {}
    }

    /// Whether the next token is the plain name `word`.
    fn at_word(&self, word: &str) -> bool {
        let token = self.peek();
        token.kind == TokenKind::Ident && self.text(token) == word
    }

    /// Whether the next token ends the query being read.
    fn at_query_end(&self) -> bool {
        match self.peek().kind {
            TokenKind::Eof => true,
            TokenKind::RParen => self.nested > 0,
            _ => false,
        }
    }

    /// Reads `let name = (query)`, or records why it cannot.
    fn binding(&mut self) -> Option<Let> {
        let keyword = self.bump();
        let token = self.peek();
        if token.kind != TokenKind::Ident {
            self.error(token.span, "expected the name `let` binds");
            return None;
        }
        self.bump();
        let name = expr::ident(self.text(token), false, token.span);

        let token = self.peek();
        if !self.eat(TokenKind::Eq) {
            self.error(token.span, "expected `=` after the name");
            return None;
        }
        let token = self.peek();
        if token.kind != TokenKind::LParen {
            self.error(token.span, "expected `(` and the query to bind");
            return None;
        }

        let query = self.nested_query();
        Some(Let {
            name,
            query,
            span: keyword.span.to(self.last()),
        })
    }

    /// Reads a source, an optional `alias =`, a name, a file path, or a query
    /// in parentheses, and then the source's own options.
    ///
    /// A query source starts with `from` or `let`. Text that is no source gets
    /// a diagnostic, and the read answers `None`.
    fn source(&mut self) -> Option<Source> {
        let start = self.peek().span;
        let alias = if self.at(TokenKind::Ident) && self.nth(1).kind == TokenKind::Eq {
            let token = self.bump();
            self.bump();
            Some(expr::ident(self.text(token), false, token.span))
        } else {
            None
        };

        let token = self.peek();
        let kind = match token.kind {
            TokenKind::Ident => SourceKind::Name(self.dotted_name()),
            TokenKind::Str => SourceKind::File(self.quoted_path()?),
            TokenKind::LParen if self.opens_source_query() => {
                SourceKind::Query(Box::new(self.nested_query()))
            },
            _ => {
                self.error(
                    token.span,
                    "expected a source, which is a name, a file path in quotes, or a query in \
                     parentheses that starts with `from`",
                );
                return None;
            },
        };
        let options = self.options();
        Some(Source {
            alias,
            kind,
            options,
            span: start.to(self.last()),
        })
    }

    /// Whether the next token is a `(` that opens a query a source reads,
    /// which starts with `from` or `let`.
    fn opens_source_query(&self) -> bool {
        self.paren_word()
            .is_some_and(|word| word == "from" || word == "let")
    }

    /// The word after the `(` at the next token, past line breaks and
    /// comments.
    fn paren_word(&self) -> Option<&str> {
        if !self.at(TokenKind::LParen) {
            return None;
        }
        self.next_word(self.index(0))
    }

    /// Reads `(query)`, where line breaks separate steps as they do at the top
    /// level.
    pub(super) fn nested_query(&mut self) -> Query {
        let open = self.bump();
        if self.depth >= MAX_DEPTH {
            self.error(open.span, "this query nests too deeply");
            self.quiet += 1;
            self.skip_to(TokenKind::RParen);
            self.quiet -= 1;
            return empty_query(open.span.end);
        }

        let quiet = mem::replace(&mut self.quiet, 0);
        let compare_eq = mem::replace(&mut self.compare_eq, false);
        self.depth += 1;
        self.nested += 1;
        let query = self.query();
        self.nested -= 1;
        self.depth -= 1;
        self.close(open);
        self.quiet = quiet;
        self.compare_eq = compare_eq;
        query
    }

    /// Reads a name and each `.name` that touches it, such as `crm.shipments`.
    fn dotted_name(&mut self) -> Vec<Ident> {
        let first = self.bump();
        let mut names = vec![expr::ident(self.text(first), false, first.span)];
        while self.touching()
            && self.at(TokenKind::Dot)
            && self.nth(1).kind == TokenKind::Ident
            && self.peek().span.touches(self.nth(1).span)
        {
            self.bump();
            let name = self.bump();
            names.push(expr::ident(self.text(name), false, name.span));
        }
        names
    }

    /// Reads a file path in quotes, or `None` when an escape in it does not
    /// read, which the string's own diagnostic explains.
    fn quoted_path(&mut self) -> Option<String> {
        match self.string().kind {
            ExprKind::Lit(Lit::Str(path)) => Some(path),
            _ => None,
        }
    }

    /// Reads the `name:value` options at the next tokens.
    ///
    /// A value is a literal, a range, or a bare word, so it never takes in the
    /// argument that follows it, as in `at depth:1..5 **.timeout`, nor a
    /// join's condition in parentheses.
    fn options(&mut self) -> Vec<Opt> {
        let mut options = Vec::new();
        while self.at(TokenKind::Ident) && self.nth(1).kind == TokenKind::Colon {
            let name = self.bump();
            self.bump();
            let value = self.option_value();
            options.push(Opt {
                name: expr::ident(self.text(name), false, name.span),
                value,
                span: name.span.to(self.last()),
            });
        }
        options
    }

    /// Reads an option's value, with a diagnostic over one that is no literal,
    /// range, or bare word.
    fn option_value(&mut self) -> Expr {
        let value = self.primary();
        let stands = match &value.kind {
            ExprKind::Lit(_) | ExprKind::Range { .. } | ExprKind::Error => true,
            ExprKind::Path(path) => matches!(
                path.segments.as_slice(),
                [Segment { kind: SegmentKind::Field(word), .. }] if !word.quoted
            ),
            _ => false,
        };
        if stands {
            return value;
        }

        self.error(
            value.span,
            "an option's value is a literal, a range, or a bare word, never a call or an \
             operator expression",
        );
        Expr {
            kind: ExprKind::Error,
            span: value.span,
        }
    }

    /// Reads a path, or records that none stands at the next token.
    fn path_arg(&mut self) -> Option<Path> {
        let token = self.peek();
        let starts = matches!(
            token.kind,
            TokenKind::Ident
                | TokenKind::Quoted
                | TokenKind::Meta
                | TokenKind::StarStar
                | TokenKind::Dollar
                | TokenKind::DotDot
        );
        if !starts {
            self.error(token.span, "expected a path");
            return None;
        }
        match self.path().kind {
            ExprKind::Path(path) => Some(path),
            _ => None,
        }
    }

    /// Reads `{ items }`, or one item without braces.
    fn tuple(&mut self) -> Tuple {
        if !self.at(TokenKind::LBrace) {
            let item = self.item();
            return Tuple {
                span: item.span,
                items: vec![item],
                braced: false,
            };
        }

        let open = self.bump();
        let (items, close) = self.delimited(open, Self::item);
        Tuple {
            items,
            braced: true,
            span: open.span.to(close),
        }
    }

    /// Reads `group`'s items and the query in parentheses it runs on each
    /// group.
    fn group(&mut self) -> StepKind {
        let by = self.tuple();
        let pipeline = if self.at(TokenKind::LParen) {
            self.nested_query()
        } else {
            let token = self.peek();
            self.error(
                token.span,
                "expected `(` and the steps to run on each group",
            );
            empty_query(token.span.start)
        };
        StepKind::Group {
            by,
            pipeline: Box::new(pipeline),
        }
    }

    /// Reads `join`'s source and its condition in parentheses, which is `==`
    /// and a path for the same field on both sides, or an expression.
    fn join(&mut self) -> StepKind {
        let Some(source) = self.source() else {
            return StepKind::Error;
        };
        let token = self.peek();
        if token.kind != TokenKind::LParen {
            self.error(token.span, "expected `(` and the join condition");
            return StepKind::Error;
        }

        let open = self.bump();
        self.quiet += 1;
        let on = if self.eat(TokenKind::EqEq) {
            self.path_arg().map(JoinOn::Same)
        } else {
            Some(JoinOn::Expr(self.expr()))
        };
        self.close(open);
        self.quiet -= 1;
        on.map_or(StepKind::Error, |on| StepKind::Join { source, on })
    }

    /// Reads the records an `insert` or `upsert` adds, a record, a list, or a
    /// source.
    fn rows(&mut self) -> Option<Rows> {
        match self.peek().kind {
            TokenKind::LBrace => Some(Rows::Record(self.primary())),
            TokenKind::LBracket => Some(Rows::List(self.primary())),
            _ => self.source().map(Rows::Source),
        }
    }

    /// Reads where `into` writes, a dotted name or a file path in quotes.
    fn target(&mut self) -> Option<Target> {
        let token = self.peek();
        match token.kind {
            TokenKind::Ident => Some(Target::Name(self.dotted_name())),
            TokenKind::Str => self.quoted_path().map(Target::File),
            _ => {
                self.error(token.span, "expected a name or a file path in quotes");
                None
            },
        }
    }
}

/// Whether `word` starts a step.
pub(crate) fn spells_step(word: &str) -> bool {
    STEP_WORDS.contains(&word)
}

/// Whether `word`, first after a `(`, makes the parentheses hold a query, as
/// a step word, `from`, and `let` do.
pub(crate) fn starts_query(word: &str) -> bool {
    spells_step(word) || word == "from" || word == "let"
}

/// A query with no parts, which stands at `offset` for one that is missing.
fn empty_query(offset: u32) -> Query {
    Query {
        lets: Vec::new(),
        from: None,
        steps: Vec::new(),
        span: Span {
            start: offset,
            end: offset,
        },
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        diag::{Code, Diagnostic},
        edit::TextEdit,
        span::Span,
        syntax::{
            ast::{Query, Rows, StepKind},
            parser::parse,
        },
    };
    use std::ops::Range;

    /// Parses a text that must parse clean.
    fn clean(text: &str) -> Query {
        let parse = parse(text);
        assert!(
            parse.diagnostics.is_empty(),
            "{text:?}: {:?}",
            parse.diagnostics
        );
        parse.node
    }

    /// The code and the range of each of `diagnostics`.
    fn places(diagnostics: &[Diagnostic]) -> Vec<(Code, Range<usize>)> {
        diagnostics
            .iter()
            .map(|diagnostic| (diagnostic.code, diagnostic.span.range()))
            .collect()
    }

    /// The keyword of each step of `query`, `None` for an `Error` step.
    fn keywords(query: &Query) -> Vec<Option<&'static str>> {
        query.steps.iter().map(|step| step.kind.keyword()).collect()
    }

    #[test]
    fn each_step_prints_as_written() {
        for text in [
            "at jobs",
            "at depth:1..5 **.timeout",
            "at nested:false **.meta",
            "filter qty >= 3",
            "filter order_id in (from \"refunds.csv\" | select order_id)",
            "sort {-revenue, date}",
            "sort -revenue",
            "take 50",
            "take 5..10",
            "select {a, b.c}",
            "select {**.a, b}",
            "select {$.a, b}",
            "select !{meta, coupon}",
            "select !meta",
            "derive {x = a + 1}",
            "flatten items",
            "distinct {customer.tier}",
            "distinct tier",
            "distinct",
            "group {rep} (aggregate {total = sum revenue})",
            "group rep (aggregate {total = sum revenue})",
            "aggregate {n = count this}",
            "join r = reps (s.rep == r.id)",
            "join side:left old = \"x.csv\" (s.id == old.id)",
            "join reps (==rep_id)",
            "join s = (from crm.shipments | filter state == \"delivered\") (s.order == o.order_id)",
            "join s = (from crm.shipments | distinct | distinct) (s.order == o.order_id)",
            "set {qty = 4}",
            "set many:true {a = b, b = a}",
            "unset {coupon}",
            "rename {new = old}",
            "delete",
            "delete many:true",
            "insert {sku = \"mug\"}",
            "insert at:0 {sku = \"mug\"}",
            "insert [{a = 1}, {a = 2}]",
            "upsert key:order_id (from \"fix.csv\")",
            "into rev_by_rep",
            "into mode:replace \"items.csv\"",
        ] {
            assert_eq!(clean(text).to_string(), text);
        }
    }

    #[test]
    fn an_option_value_is_a_literal_a_range_or_a_bare_word() {
        for (text, range) in [
            ("set many:(true) {a = 1}", 9..15),
            ("upsert key:customer.id (from \"f.csv\")", 11..22),
            ("upsert key:@key (from \"f.csv\")", 11..15),
            ("insert at:[1] {a = 1}", 10..13),
            ("delete many:(x -> x)", 12..20),
            ("join side:`left` r = reps (==id)", 10..16),
            ("into mode:{replace} \"items.csv\"", 10..19),
            ("from \"sales.csv\" delimiter:f\"{x}\"", 27..33),
        ] {
            let read = parse(text);
            let tree = format!("{}<error>{}", &text[..range.start], &text[range.end..]);
            assert_eq!(
                (places(&read.diagnostics), read.node.to_string()),
                (vec![(Code::Syntax, range)], tree),
                "{text:?}"
            );
        }

        assert_eq!(
            [
                "at depth:1..5 nested:false **.timeout",
                "from crm.shipments timeout:10seconds",
                "into mode:replace \"items.csv\"",
                "join side:left r = reps (==id)",
                "join r = crm.reps page:next (==id)",
            ]
            .map(|text| parse(text).diagnostics),
            [(); 5].map(|()| vec![]),
            "a literal, range or bare word should stand as an option value"
        );

        assert_eq!(
            places(&parse("from \"sales.csv\" delimiter:\"\\q\"").diagnostics),
            [(Code::Syntax, 28..30)],
            "a value that does not read should give its own error alone"
        );
    }

    #[test]
    fn a_query_reads_lets_a_source_and_steps() {
        let query = clean(
            "let west = (from sales | filter region == \"west\")\n\
             from w = west timeout:10seconds\n\
             filter qty > 1 | take 5",
        );
        let source = query.from.as_ref().expect("a source");
        let options: Vec<String> = source.options.iter().map(ToString::to_string).collect();

        assert_eq!(
            (
                query.to_string(),
                source.alias.as_ref().map(|alias| alias.name.as_str()),
                options,
            ),
            (
                "let west = (from sales | filter region == \"west\")\n\
                 from w = west timeout:10seconds\n\
                 filter qty > 1\n\
                 take 5"
                    .to_string(),
                Some("w"),
                vec!["timeout:10seconds".to_string()],
            ),
        );
    }

    #[test]
    fn a_newline_inside_brackets_stays_in_its_step() {
        let insert = "from sales\n\
                      insert {order_id = 10303, date = @2026-11-03, region = \"west\",\n        \
                      product = \"den lamp\", qty = 1, revenue = 59.00, rep = \"rue\"}";
        let grouped = "from s = sales\n\
                       join r = reps (s.rep == r.id)\n\
                       group {r.name, r.team} (\n  \
                       aggregate {revenue = sum s.revenue, orders = count this}\n\
                       )\n\
                       sort {-revenue}\n\
                       into rev_by_rep";

        assert_eq!(keywords(&clean(insert)), [Some("insert")]);
        assert_eq!(
            keywords(&clean(grouped)),
            [Some("join"), Some("group"), Some("sort"), Some("into")]
        );
        assert_eq!(
            keywords(&clean("group rep (\n  aggregate {n = count this}\n)")),
            [Some("group")]
        );
        assert_eq!(
            keywords(&clean("join r = reps (r.team ==\n  group)\ntake 3")),
            [Some("join"), Some("take")]
        );
    }

    #[test]
    fn a_step_word_inside_braces_is_a_field() {
        assert_eq!(
            clean("select {\n  a,\n  filter\n}").to_string(),
            "select {a, filter}"
        );
    }

    #[test]
    fn an_unclosed_bracket_reads_the_lines_after_it_as_blank() {
        for (text, keyword, open) in [
            ("filter (a ==\nsort {-b}\nfrobnicate x\ntake 3", "filter", 7),
            ("filter (qty > 3\nsort {-qty}", "filter", 7),
            ("select {a = 1\ntake 3", "select", 7),
            ("filter a in [1, 2\ntake 3", "filter", 12),
            ("filter a[0\nsort b", "filter", 8),
        ] {
            let read = parse(text);
            let unclosed = Diagnostic::new(
                Code::Syntax,
                Span::new(open, open + 1),
                "this bracket is never closed",
            );
            assert_eq!(
                (keywords(&read.node), read.diagnostics),
                (vec![Some(keyword)], vec![unclosed]),
                "{text:?}"
            );
        }
    }

    #[test]
    fn recovery_skips_to_the_next_step() {
        for (text, steps) in [
            (
                "frobnicate x y # note\ntake 3",
                vec!["frobnicate x y", "take 3"],
            ),
            ("frobnicate x | take 3", vec!["frobnicate x", "take 3"]),
            (
                "frobnicate (x | y) | take 3",
                vec!["frobnicate (x | y)", "take 3"],
            ),
            ("frobnicate (x\ntake 3", vec!["frobnicate (x\ntake 3"]),
            ("take 3 4\nsort a", vec!["take 3", "sort a"]),
            (
                "group {a} (frobnicate x) | take 3",
                vec!["group {a} (frobnicate x)", "take 3"],
            ),
        ] {
            let spans: Vec<&str> = parse(text)
                .node
                .steps
                .iter()
                .map(|step| &text[step.span.range()])
                .collect();
            assert_eq!(spans, steps, "{text:?}");
        }
    }

    #[test]
    fn a_gap_after_a_dot_ends_a_source_name() {
        let parse = parse("from crm. shipments");
        let spans: Vec<_> = parse
            .diagnostics
            .iter()
            .map(|diagnostic| (diagnostic.span.start, diagnostic.span.end))
            .collect();
        let source = parse.node.from.expect("a source").to_string();

        assert_eq!((source, spans), ("crm".to_string(), vec![(8, 9)]));
    }

    #[test]
    fn insert_reads_a_record_a_list_or_a_source() {
        let rows: Vec<&str> = ["insert {a = 1}", "insert [{a = 1}]", "insert old"]
            .into_iter()
            .map(|text| match &clean(text).steps[0].kind {
                StepKind::Insert(Rows::Record(_)) => "record",
                StepKind::Insert(Rows::List(_)) => "list",
                StepKind::Insert(Rows::Source(_)) => "source",
                _ => "another step",
            })
            .collect();

        assert_eq!(rows, ["record", "list", "source"]);
    }

    #[test]
    fn a_broken_step_leaves_the_next_ones_readable() {
        let text = "filter a ==\nsort {-b}\nfrobnicate x\ntake 3";
        let parse = parse(text);
        let mut lines: Vec<usize> = parse
            .diagnostics
            .iter()
            .map(|diagnostic| text[..diagnostic.span.range().start].matches('\n').count() + 1)
            .collect();
        lines.dedup();

        assert_eq!(
            (keywords(&parse.node), lines),
            (
                vec![Some("filter"), Some("sort"), None, Some("take")],
                vec![1, 3]
            ),
        );
    }

    #[test]
    fn a_step_span_covers_its_text() {
        let text = "from sales\n\
                    filter qty >= 3\n\
                    sort {-revenue, date}\n\
                    group {rep} (aggregate {n = count this})\n\
                    take 10";
        let query = clean(text);
        let spans: Vec<&str> = query
            .steps
            .iter()
            .map(|step| &text[step.span.range()])
            .collect();

        assert_eq!(spans, text.lines().skip(1).collect::<Vec<_>>());
    }

    #[test]
    fn misplaced_words_are_named() {
        for (text, range, message) in [
            (
                "filter a\nfrom b",
                9..13,
                "`from` names the source, so it comes before every step",
            ),
            (
                "from a\nlet b = (from c)",
                7..10,
                "`let` comes before the source and the steps",
            ),
            ("window x", 0..6, "`window` is reserved for a later step"),
            ("frobnicate x", 0..10, "`frobnicate` is not a step"),
        ] {
            let found: Vec<_> = parse(text)
                .diagnostics
                .iter()
                .map(|diagnostic| {
                    (
                        diagnostic.code,
                        diagnostic.span.range(),
                        diagnostic.message.clone(),
                    )
                })
                .collect();
            assert_eq!(
                found,
                [(Code::Syntax, range, message.to_string())],
                "{text:?}"
            );
        }
    }

    #[test]
    fn an_assignment_in_a_filter_reads_as_a_comparison() {
        let read = parse("from \"orders.json\"\nfilter status = \"paid\"");
        let misplaced = |at: usize| {
            Diagnostic::new(
                Code::Syntax,
                Span::new(at, at + 1),
                "= only assigns inside { }; compare with ==",
            )
            .with_fix(
                "use ==",
                Some(TextEdit {
                    range: at..at + 1,
                    text: "==".to_string(),
                }),
            )
        };
        assert_eq!(
            (read.node.to_string(), read.diagnostics),
            (
                "from \"orders.json\"\nfilter status == \"paid\"".to_string(),
                vec![misplaced(33)],
            ),
        );
        assert_eq!(
            parse("filter a == f\"{b = 1}\"").diagnostics,
            [misplaced(17)],
            "a part of an f-string should read as its filter does"
        );

        for (text, tree, range) in [
            ("filter (a = 1)", "filter (a == 1)", 10..11),
            (
                "filter any items (i -> i.qty = 2)",
                "filter any items (i -> i.qty == 2)",
                29..30,
            ),
            ("filter a in [b = 1]", "filter a in [b == 1]", 15..16),
            (
                "filter a == {b = 1} && c = 2",
                "filter a == {b = 1} && c == 2",
                25..26,
            ),
            (
                "filter x in (from t) && c = 2",
                "filter x in (from t) && c == 2",
                26..27,
            ),
        ] {
            let read = parse(text);
            assert_eq!(
                (read.node.to_string(), places(&read.diagnostics)),
                (tree.to_string(), vec![(Code::Syntax, range)]),
                "{text:?}"
            );
        }

        assert_eq!(
            [
                "filter x == {a = 1}",
                "set {a = 1}",
                "filter x in (from t | set {a = 1})",
            ]
            .map(|text| places(&parse(text).diagnostics)),
            [vec![], vec![], vec![]],
            "a = inside braces should name a field"
        );
    }

    #[test]
    fn a_step_reads_a_dotted_descent_as_its_path() {
        let read = parse("at ..timeout\ntake 3");
        let refusal = Diagnostic::new(
            Code::Syntax,
            Span::new(3, 5),
            "a descent is written `**`, and `..` is only a range",
        )
        .with_fix(
            "write **",
            Some(TextEdit {
                range: 3..5,
                text: "**.".to_string(),
            }),
        );

        assert_eq!(
            (read.node.to_string(), read.diagnostics),
            ("at **.timeout\ntake 3".to_string(), vec![refusal]),
        );
    }

    #[test]
    fn a_paren_before_a_step_word_opens_no_expression() {
        let found: Vec<_> = parse("filter (take > 3)")
            .diagnostics
            .iter()
            .map(|diagnostic| {
                (
                    diagnostic.code,
                    diagnostic.span.range(),
                    diagnostic.fix.as_ref().map(|fix| fix.label.clone()),
                )
            })
            .collect();

        assert_eq!(
            found,
            [(
                Code::Syntax,
                7..8,
                Some("quote the name in backticks".to_string())
            )]
        );
        assert_eq!(
            clean("filter (`take` > 3)").to_string(),
            "filter (`take` > 3)"
        );
    }

    #[test]
    fn deep_queries_end_in_a_diagnostic() {
        let first = parse(&"from (".repeat(1000))
            .diagnostics
            .first()
            .map(|diagnostic| (diagnostic.code, diagnostic.span.range()));

        assert_eq!(first, Some((Code::Syntax, 773..774)));
    }

    #[test]
    fn each_step_chains_operators_up_to_the_limit() {
        let filter = |count: usize| format!("filter a{}", " && a".repeat(count));
        let steps = format!("{0}\n{0}", filter(1000));
        clean(&format!("{steps}\njoin s = (from b\n{steps}) (==id)"));

        let long = parse(&format!("{}\ntake 1", filter(1500)));
        assert_eq!(
            (keywords(&long.node), places(&long.diagnostics)),
            (
                vec![Some("filter"), Some("take")],
                vec![(Code::Syntax, 5009..5011)]
            ),
            "the step after a chain past the limit should read"
        );
    }
}
