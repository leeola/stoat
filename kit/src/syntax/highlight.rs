//! The classes a Query Editor colors the tokens of a query by.
//!
//! A token's spelling alone cannot class it. Kit keeps no reserved words, so
//! `filter` is a step word at the start of a step and a field inside an
//! expression, and `in` tests membership between two sides and is a field
//! elsewhere. The tree decides the words whose place gives them a meaning,
//! and every other token takes the class of its kind.

use crate::{
    span::Span,
    syntax::{
        ast::{
            BinaryOp, Expr, ExprKind, Item, JoinOn, Lit, Opt, Path, Query, Rows, Segment,
            SegmentKind, Source, SourceKind, Step, StepKind, Tuple,
        },
        parser::{self, step},
        token::{Token, TokenKind},
    },
};

/// What a token of a query is, which decides its color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenClass {
    /// A word the language reads by its place, which is a step's word,
    /// `from`, `let`, the `in` of a membership test, or the `this` that
    /// starts a path.
    Keyword,
    /// A name in the path a call applies, such as `has` in `has tags "x"`.
    Function,
    /// The name of a `name:value` option, such as `side` in `side:left`.
    Option,
    /// A meta field, such as `@key`.
    Meta,
    /// A name the tree gives no other class, such as a field or a source.
    Field,
    String,
    /// A number, a duration, or a date.
    Number,
    /// `true`, `false`, or `null` where it stands as a literal.
    Constant,
    Comment,
    /// An operator, such as `==`, `&&`, or the `=` of an item.
    Operator,
    /// A bracket, a brace, or a parenthesis.
    Bracket,
    /// A separator, which is `,`, `:`, `.`, `..`, `**`, or `|`.
    Delimiter,
}

/// The class of each token of `text`, in text order, with no two spans
/// overlapping.
///
/// Text that does not parse still classes, since the parser keeps each node
/// it reads, so a half-typed query colors as far as it reads. A line break,
/// text that forms no token, and the end of the text take no class.
///
/// A `from` or `let` whose clause does not parse leaves no node of its own,
/// so its word takes the class of a name until the clause reads.
pub fn classify(text: &str) -> Vec<(Span, TokenClass)> {
    let (parse, tokens) = parser::parse_tokens(text);
    let mut walk = Walk {
        text,
        classes: tokens.iter().map(|token| kind_class(token.kind)).collect(),
        tokens: &tokens,
    };
    walk.query(&parse.node);

    tokens
        .iter()
        .zip(walk.classes)
        .filter_map(|(token, class)| Some((token.span, class?)))
        .collect()
}

/// A walk over a query's tree that classes each token whose place in the tree
/// decides its class.
///
/// `classes` holds one entry per token of `tokens`, each seeded with the
/// class of the token's kind.
struct Walk<'a> {
    text: &'a str,
    tokens: &'a [Token],
    classes: Vec<Option<TokenClass>>,
}

impl Walk<'_> {
    fn query(&mut self, query: &Query) {
        for binding in &query.lets {
            self.mark(binding.span.start, TokenClass::Keyword);
            self.query(&binding.query);
        }
        if let Some(source) = &query.from {
            self.mark_from(source.span.start);
            self.source(source);
        }
        for step in &query.steps {
            self.step(step);
        }
    }

    fn source(&mut self, source: &Source) {
        if let SourceKind::Query(query) = &source.kind {
            self.query(query);
        }
        self.options(&source.options);
    }

    fn options(&mut self, options: &[Opt]) {
        for option in options {
            self.mark(option.name.span.start, TokenClass::Option);
            self.expr(&option.value);
        }
    }

    fn step(&mut self, step: &Step) {
        if let Some(index) = self.at(step.span.start) {
            self.keyword_if(index, step::spells_step);
        }
        self.options(&step.options);

        match &step.kind {
            StepKind::Filter(expr) | StepKind::Take(expr) => self.expr(expr),
            StepKind::Sort(tuple)
            | StepKind::Select(tuple)
            | StepKind::Exclude(tuple)
            | StepKind::Derive(tuple)
            | StepKind::Distinct(Some(tuple))
            | StepKind::Aggregate(tuple)
            | StepKind::Set(tuple)
            | StepKind::Unset(tuple)
            | StepKind::Rename(tuple) => self.tuple(tuple),
            StepKind::Group { by, pipeline } => {
                self.tuple(by);
                self.query(pipeline);
            },
            StepKind::Join { source, on } => {
                self.source(source);
                match on {
                    JoinOn::Expr(expr) => self.expr(expr),
                    JoinOn::Same(path) => self.path(path),
                }
            },
            StepKind::Insert(rows) | StepKind::Upsert(rows) => match rows {
                Rows::Record(expr) | Rows::List(expr) => self.expr(expr),
                Rows::Source(source) => self.source(source),
            },
            StepKind::At(path) | StepKind::Flatten(path) => self.path(path),
            StepKind::Distinct(None) | StepKind::Delete | StepKind::Into(_) | StepKind::Error => {},
        }
    }

    fn tuple(&mut self, tuple: &Tuple) {
        for item in &tuple.items {
            self.item(item);
        }
    }

    fn item(&mut self, item: &Item) {
        if let Some(name) = &item.name {
            self.path(name);
        }
        self.expr(&item.value);
    }

    fn expr(&mut self, expr: &Expr) {
        match &expr.kind {
            ExprKind::Lit(Lit::Null | Lit::Bool(_)) => {
                self.mark(expr.span.start, TokenClass::Constant)
            },
            ExprKind::Path(path) => self.path(path),
            ExprKind::Call { func, args } => {
                self.path(func);
                for segment in &func.segments {
                    if let SegmentKind::Field(name) = &segment.kind {
                        self.mark(name.span.start, TokenClass::Function);
                    }
                }
                for arg in args {
                    self.expr(arg);
                }
            },
            ExprKind::Lambda { body, .. }
            | ExprKind::Unary { expr: body, .. }
            | ExprKind::Paren(body) => self.expr(body),
            ExprKind::Binary { op, left, right } => {
                self.expr(left);
                if *op == BinaryOp::In {
                    self.mark_in(left.span.end, right.span.start);
                }
                self.expr(right);
            },
            ExprKind::Range { low, high } => {
                self.expr(low);
                self.expr(high);
            },
            ExprKind::List(elements) => {
                for element in elements {
                    self.expr(element);
                }
            },
            ExprKind::Record(items) => {
                for item in items {
                    self.item(item);
                }
            },
            ExprKind::Case(arms) => {
                self.mark(expr.span.start, TokenClass::Function);
                for arm in arms {
                    self.expr(&arm.when);
                    self.expr(&arm.then);
                }
            },
            ExprKind::Query(query) => self.query(query),
            ExprKind::Lit(_) | ExprKind::Format { .. } | ExprKind::Error => {},
        }
    }

    /// Class the `this` that starts `path` as a keyword.
    fn path(&mut self, path: &Path) {
        if let Some(Segment {
            kind: SegmentKind::This,
            span,
        }) = path.segments.first()
        {
            self.mark(span.start, TokenClass::Keyword);
        }
    }

    /// Class the token that starts at `offset` as `class`.
    fn mark(&mut self, offset: u32, class: TokenClass) {
        if let Some(index) = self.at(offset) {
            self.classes[index] = Some(class);
        }
    }

    /// Class the `from` of a source that starts at `offset` as a keyword.
    ///
    /// The tree keeps no node for the word, which is the token just before the
    /// source. A comment after `from` runs to the end of its line, and a source
    /// does not read past a line break, so nothing stands between the two.
    fn mark_from(&mut self, offset: u32) {
        let source = self
            .tokens
            .partition_point(|token| token.span.start < offset);
        if let Some(index) = source.checked_sub(1) {
            self.keyword_if(index, |word| word == "from");
        }
    }

    /// Class the `in` of a membership test as a keyword, the test's left side
    /// ending at `left` and its right side starting at `right`.
    ///
    /// The tree keeps no node for the word, which is the one name between the
    /// two sides.
    fn mark_in(&mut self, left: u32, right: u32) {
        let start = self.tokens.partition_point(|token| token.span.start < left);
        let end = self
            .tokens
            .partition_point(|token| token.span.start < right);
        if let Some(found) = self.tokens[start..end]
            .iter()
            .position(|token| token.kind == TokenKind::Ident)
        {
            self.keyword_if(start + found, |word| word == "in");
        }
    }

    /// Class the token at `index` as a keyword when it is a name that
    /// `is_word` accepts.
    fn keyword_if(&mut self, index: usize, is_word: impl Fn(&str) -> bool) {
        let token = self.tokens[index];
        if token.kind == TokenKind::Ident && is_word(&self.text[token.span.range()]) {
            self.classes[index] = Some(TokenClass::Keyword);
        }
    }

    /// The index of the token that starts at `offset`.
    fn at(&self, offset: u32) -> Option<usize> {
        let index = self
            .tokens
            .partition_point(|token| token.span.start < offset);
        (self.tokens.get(index)?.span.start == offset).then_some(index)
    }
}

/// The class a token of `kind` takes where the tree gives it none, or `None`
/// for a token nothing colors.
fn kind_class(kind: TokenKind) -> Option<TokenClass> {
    Some(match kind {
        TokenKind::Ident | TokenKind::Quoted | TokenKind::Dollar => TokenClass::Field,
        TokenKind::Meta => TokenClass::Meta,
        TokenKind::Str | TokenKind::FStr => TokenClass::String,
        TokenKind::Int
        | TokenKind::Float
        | TokenKind::Decimal
        | TokenKind::Duration
        | TokenKind::Date => TokenClass::Number,
        TokenKind::Comment => TokenClass::Comment,
        TokenKind::LBrace
        | TokenKind::RBrace
        | TokenKind::LParen
        | TokenKind::RParen
        | TokenKind::LBracket
        | TokenKind::RBracket => TokenClass::Bracket,
        TokenKind::Comma
        | TokenKind::Colon
        | TokenKind::Dot
        | TokenKind::DotDot
        | TokenKind::StarStar
        | TokenKind::Pipe => TokenClass::Delimiter,
        TokenKind::Eq
        | TokenKind::EqEq
        | TokenKind::NotEq
        | TokenKind::Lt
        | TokenKind::LtEq
        | TokenKind::Gt
        | TokenKind::GtEq
        | TokenKind::AndAnd
        | TokenKind::OrOr
        | TokenKind::Bang
        | TokenKind::Coalesce
        | TokenKind::Match
        | TokenKind::Concat
        | TokenKind::Plus
        | TokenKind::Minus
        | TokenKind::Star
        | TokenKind::Slash
        | TokenKind::Arrow
        | TokenKind::FatArrow => TokenClass::Operator,
        TokenKind::Newline | TokenKind::Error | TokenKind::Eof => return None,
    })
}

#[cfg(test)]
mod tests {
    use crate::syntax::highlight::{TokenClass, classify};

    /// Each classed token of `text`, as its text and its class.
    fn classes(text: &str) -> Vec<(&str, TokenClass)> {
        classify(text)
            .into_iter()
            .map(|(span, class)| (&text[span.range()], class))
            .collect()
    }

    /// The tokens of `text` whose class the tree decides, as their text and
    /// their class.
    fn placed(text: &str) -> Vec<(&str, TokenClass)> {
        classes(text)
            .into_iter()
            .filter(|(_, class)| {
                matches!(
                    class,
                    TokenClass::Keyword
                        | TokenClass::Function
                        | TokenClass::Option
                        | TokenClass::Constant
                )
            })
            .collect()
    }

    #[test]
    fn classes_follow_position_not_spelling() {
        assert_eq!(
            classes("filter filter in [1] && has tags \"x\" # c"),
            [
                ("filter", TokenClass::Keyword),
                ("filter", TokenClass::Field),
                ("in", TokenClass::Keyword),
                ("[", TokenClass::Bracket),
                ("1", TokenClass::Number),
                ("]", TokenClass::Bracket),
                ("&&", TokenClass::Operator),
                ("has", TokenClass::Function),
                ("tags", TokenClass::Field),
                ("\"x\"", TokenClass::String),
                ("# c", TokenClass::Comment),
            ],
        );
    }

    #[test]
    fn an_f_string_classes_as_one_string() {
        assert_eq!(
            classes("filter x == f\"{a}-{b}\""),
            [
                ("filter", TokenClass::Keyword),
                ("x", TokenClass::Field),
                ("==", TokenClass::Operator),
                ("f\"{a}-{b}\"", TokenClass::String),
            ],
        );
    }

    #[test]
    fn an_option_name_is_an_option() {
        assert_eq!(
            classes("join side:left r = reps (==id)"),
            [
                ("join", TokenClass::Keyword),
                ("side", TokenClass::Option),
                (":", TokenClass::Delimiter),
                ("left", TokenClass::Field),
                ("r", TokenClass::Field),
                ("=", TokenClass::Operator),
                ("reps", TokenClass::Field),
                ("(", TokenClass::Bracket),
                ("==", TokenClass::Operator),
                ("id", TokenClass::Field),
                (")", TokenClass::Bracket),
            ],
        );
    }

    #[test]
    fn classes_cover_text_that_does_not_parse() {
        assert_eq!(
            classes("filter (a =="),
            [
                ("filter", TokenClass::Keyword),
                ("(", TokenClass::Bracket),
                ("a", TokenClass::Field),
                ("==", TokenClass::Operator),
            ],
        );
    }

    #[test]
    fn a_fat_arrow_is_an_operator() {
        assert_eq!(
            classes("a => 1"),
            [
                ("a", TokenClass::Field),
                ("=>", TokenClass::Operator),
                ("1", TokenClass::Number),
            ],
        );
    }

    #[test]
    fn a_case_word_is_a_function() {
        assert_eq!(
            placed("derive {s = case [a => 1]}"),
            [
                ("derive", TokenClass::Keyword),
                ("case", TokenClass::Function),
            ],
        );
    }

    /// A `this` is a keyword wherever a path can start, and the field `this` of
    /// `a` in `a.this` is not one.
    #[test]
    fn a_leading_this_is_a_keyword() {
        assert_eq!(
            placed(
                "at this.a\n\
                 flatten this.b\n\
                 join r = reps (==this.id)\n\
                 set {this.c = a.this}\n\
                 insert {this.d = this}\n\
                 filter len this > 0"
            ),
            [
                ("at", TokenClass::Keyword),
                ("this", TokenClass::Keyword),
                ("flatten", TokenClass::Keyword),
                ("this", TokenClass::Keyword),
                ("join", TokenClass::Keyword),
                ("this", TokenClass::Keyword),
                ("set", TokenClass::Keyword),
                ("this", TokenClass::Keyword),
                ("insert", TokenClass::Keyword),
                ("this", TokenClass::Keyword),
                ("this", TokenClass::Keyword),
                ("filter", TokenClass::Keyword),
                ("len", TokenClass::Function),
                ("this", TokenClass::Keyword),
            ],
        );
    }

    #[test]
    fn bindings_and_sources_start_with_keywords() {
        assert_eq!(
            classes("let w = (from sales)\nfrom w\nfilter @key != null && ok == true"),
            [
                ("let", TokenClass::Keyword),
                ("w", TokenClass::Field),
                ("=", TokenClass::Operator),
                ("(", TokenClass::Bracket),
                ("from", TokenClass::Keyword),
                ("sales", TokenClass::Field),
                (")", TokenClass::Bracket),
                ("from", TokenClass::Keyword),
                ("w", TokenClass::Field),
                ("filter", TokenClass::Keyword),
                ("@key", TokenClass::Meta),
                ("!=", TokenClass::Operator),
                ("null", TokenClass::Constant),
                ("&&", TokenClass::Operator),
                ("ok", TokenClass::Field),
                ("==", TokenClass::Operator),
                ("true", TokenClass::Constant),
            ],
        );
    }

    /// A step whose word does not read keeps its word's class as a name,
    /// while a step word whose argument does not read is still a keyword.
    #[test]
    fn a_word_that_is_no_step_is_no_keyword() {
        assert_eq!(
            classes("filtr qty\nat 1"),
            [
                ("filtr", TokenClass::Field),
                ("qty", TokenClass::Field),
                ("at", TokenClass::Keyword),
                ("1", TokenClass::Number),
            ],
        );
    }

    #[test]
    fn literals_names_and_separators_take_their_kinds_class() {
        let text = "take 1..2 | sort {@2026-10-31, 10seconds, 1.5f, 0.5, `odd key`.x, **.n, **, $}";
        assert_eq!(
            classes(text),
            [
                ("take", TokenClass::Keyword),
                ("1", TokenClass::Number),
                ("..", TokenClass::Delimiter),
                ("2", TokenClass::Number),
                ("|", TokenClass::Delimiter),
                ("sort", TokenClass::Keyword),
                ("{", TokenClass::Bracket),
                ("@2026-10-31", TokenClass::Number),
                (",", TokenClass::Delimiter),
                ("10seconds", TokenClass::Number),
                (",", TokenClass::Delimiter),
                ("1.5f", TokenClass::Number),
                (",", TokenClass::Delimiter),
                ("0.5", TokenClass::Number),
                (",", TokenClass::Delimiter),
                ("`odd key`", TokenClass::Field),
                (".", TokenClass::Delimiter),
                ("x", TokenClass::Field),
                (",", TokenClass::Delimiter),
                ("**", TokenClass::Delimiter),
                (".", TokenClass::Delimiter),
                ("n", TokenClass::Field),
                (",", TokenClass::Delimiter),
                ("**", TokenClass::Delimiter),
                (",", TokenClass::Delimiter),
                ("$", TokenClass::Field),
                ("}", TokenClass::Bracket),
            ],
        );
    }

    #[test]
    fn a_query_after_in_marks_its_steps() {
        assert_eq!(
            placed("filter a in (from r | select id)"),
            ["filter", "in", "from", "select"].map(|word| (word, TokenClass::Keyword)),
        );
    }

    #[test]
    fn placed_words_class_inside_every_kind_of_node() {
        let text = "derive {k = has a true, l = [true], r = {v = null}, f = (i -> i == false), n = !true}\n\
             group g (take 1)\n\
             join s = (from x o:true) (s.a in b)\n\
             insert {w = true}\n\
             upsert [null]\n\
             insert (from y)\n\
             set many:true {c = case [has a b => true]}\n\
             select !{len a}\n\
             distinct {len a}\n\
             distinct";

        assert_eq!(
            placed(text),
            [
                ("derive", TokenClass::Keyword),
                ("has", TokenClass::Function),
                ("true", TokenClass::Constant),
                ("true", TokenClass::Constant),
                ("null", TokenClass::Constant),
                ("false", TokenClass::Constant),
                ("true", TokenClass::Constant),
                ("group", TokenClass::Keyword),
                ("take", TokenClass::Keyword),
                ("join", TokenClass::Keyword),
                ("from", TokenClass::Keyword),
                ("o", TokenClass::Option),
                ("true", TokenClass::Constant),
                ("in", TokenClass::Keyword),
                ("insert", TokenClass::Keyword),
                ("true", TokenClass::Constant),
                ("upsert", TokenClass::Keyword),
                ("null", TokenClass::Constant),
                ("insert", TokenClass::Keyword),
                ("from", TokenClass::Keyword),
                ("set", TokenClass::Keyword),
                ("many", TokenClass::Option),
                ("true", TokenClass::Constant),
                ("case", TokenClass::Function),
                ("has", TokenClass::Function),
                ("true", TokenClass::Constant),
                ("select", TokenClass::Keyword),
                ("len", TokenClass::Function),
                ("distinct", TokenClass::Keyword),
                ("len", TokenClass::Function),
                ("distinct", TokenClass::Keyword),
            ],
        );
    }
}
